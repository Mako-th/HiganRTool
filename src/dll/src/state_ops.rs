//! 台本の無敵・ライフ・ゲージをゲームのPlayerへ書く。検査用。台本がなければ何も書かない。
//! 書く時点は入力の地点（Playerの更新より前）。
//! - 無敵: `+0x1B78`（float）と`+0x1B7C`（int）。残りのtick数。毎tick両方に2を書く。intだけではゲームがfloatから作り直す
//! - ライフ: `+0xA8`（u32、0〜10）。1回だけ書く
//! - ゲージ: `+0x30388`（float、0〜400）。1回だけ書く
//!
//! 書かない条件:
//! - Playerへのポインタが0か読み込み中。Playerを作り直している途中なため
//! - 今のメモリのライフかゲージが範囲の外。そこはもうPlayerではないとみなし、別のデータを壊さないため
//! - ネットワークの実行。自分のゲームだけが変わって相手とずれるため。途中でネットワークが止まっても書かない
//!
//! 書けなかったライフとゲージは次のtickへ持ち越す。ネットワークの実行と、台本が終わるか中断した後は捨てる。
//! Playerはヒープにある。無効なアドレスでも例外を出さない`ReadProcessMemory`と`WriteProcessMemory`を使う。
//! ゲームのスレッドで走るので確保・ファイル・ロック待ち・`unwrap`は使わない。記録は`StateLog`に残して読み取りのスレッドで文にする。
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU32, Ordering};

use higanr_core::script::{Engine, GAUGE_SET_MAX, LIFE_SET_MAX, LIFE_SET_MIN, SetOnce, Status};

use crate::th09_addr::{
    GAUGE_MAX, INV_TIMER_VALUE, LIFE_MAX, LIFE_MIN, P1_PLAYER_PTR, P2_PLAYER_PTR, PLAYER_GAUGE,
    PLAYER_INV_TIMER_F, PLAYER_INV_TIMER_I, PLAYER_LIFE,
};

// 台本が受け付ける範囲（core）とゲームの範囲（`th09_addr`）が食い違えばビルドを止める。coreは花映塚のアドレスを知らないので同じ数を別に持つ。
const _: () = assert!(
    LIFE_SET_MIN == LIFE_MIN as u32
        && LIFE_SET_MAX == LIFE_MAX as u32
        && GAUGE_SET_MAX == GAUGE_MAX
);

pub const PLAYER_SLOTS: [u32; 2] = [P1_PLAYER_PTR, P2_PLAYER_PTR];

/// ゲームのメモリの読み書き。本物は`script_win::RealTickIo`。ゲームのスレッドで呼ぶのでどれも確保せずパニックもしない。
pub trait StateMem {
    /// 読み込み中かどうか（`[0x4A7EB4]`が0でない）。
    fn loading(&mut self) -> bool;
    /// 例外を出さない読み方で4バイト読む。読めなければ`None`。
    fn read_u32(&mut self, addr: u32) -> Option<u32>;
    /// 例外を出さない書き方で4バイト書く（リトルエンディアン）。戻り値: 書けたかどうか
    fn write_u32(&mut self, addr: u32, v: u32) -> bool;
}

/// 書かずに断る理由。値は記録にそのまま書く。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refuse {
    /// ネットワーク（lockstep）が動いている。自分のゲームのメモリにしか書けないので相手とずれて次のCHECKで値が合わなくなる。
    /// 相手が本物の花映塚でもpeer_sim（検査用の偽の対戦相手）でも書かない。
    Net = 1,
}

impl Refuse {
    fn text(code: u32) -> &'static str {
        match code {
            1 => "ネットワーク（lockstep）の実行。書けば自分のゲームだけが変わり、2 台の列がずれる",
            _ => "（知らない理由）",
        }
    }
}

/// 記録を残す件数の上限。越えた分は数えるだけ。
pub const LOG_EVENTS: usize = 64;

// 記録の種類（ワード1の下位8 bit）と、値（ワード2）の意味。
// - `EV_INV`: 無敵にするサイドが変わった。値はbit0 = 1P、bit1 = 2P
// - `EV_INV_WRITTEN`: 無敵を初めて書けた。値は書いた値
// - `EV_LIFE`・`EV_GAUGE`: ライフかゲージを書いたか、書こうとして失敗した。値は書く値
// - `EV_DROP_LIFE`・`EV_DROP_GAUGE`: 書けないまま台本が終わったので捨てた。値は捨てた値
const EV_INV: u32 = 1;
const EV_INV_WRITTEN: u32 = 2;
const EV_LIFE: u32 = 3;
const EV_GAUGE: u32 = 4;
const EV_DROP_LIFE: u32 = 5;
const EV_DROP_GAUGE: u32 = 6;
/// 断った。値は`Refuse`の番号。1回の実行で1回だけ記録する。
const EV_REFUSED: u32 = 7;
/// 断ったのでライフかゲージを捨てた。値は捨てた値。
const EV_REFUSED_LIFE: u32 = 8;
const EV_REFUSED_GAUGE: u32 = 9;
/// 署名（`player_signature_ok`）が合わなかった。サイドごとに最初の1回だけ記録する。
/// 値は`LIFE`ならライフ、`GAUGE`ならゲージのfloatのビット、`READ`なら読めなかったアドレス。
const EV_SIG_LIFE: u32 = 10;
const EV_SIG_GAUGE: u32 = 11;
const EV_SIG_READ: u32 = 12;

/// 台本の操作の記録。ゲームのスレッドだけが書き、読み取りのスレッドが`text`で文にする。
/// 1件は3ワード: tickの番号、種類 | サイド << 8 | 書けたかどうか << 16、値
/// 書き手は中身を書いた後に件数を`Release`で進める。読み手は件数を`Acquire`で読んでから中身を読む。
pub struct StateLog {
    events: [[AtomicU32; 3]; LOG_EVENTS],
    n: AtomicU32,
    /// 前のtickに無敵にしていたサイド（bit0 = 1P、bit1 = 2P）。変わったときだけ記録するため。
    last_inv: AtomicU32,
    /// 無敵にしてからまだ1回も書けていないサイド（bit0 = 1P、bit1 = 2P）。最初に書けたtickを記録するため。
    inv_first: AtomicU32,
    // サイドごとに数えたtickの数。
    // `inv_written`: 無敵を書いた / `inv_skipped`: Playerがないか読み込み中で無敵を書かなかった / `inv_failed`: 無敵の書き込みに失敗した
    // `carried`: ライフかゲージを次のtickへ持ち越した / `sig_bad`: 署名が合わなかった
    inv_written: [AtomicU32; 2],
    inv_skipped: [AtomicU32; 2],
    inv_failed: [AtomicU32; 2],
    carried: [AtomicU32; 2],
    sig_bad: [AtomicU32; 2],
    /// 署名が合わなかったことをもう記録したサイド（bit0 = 1P、bit1 = 2P）。
    sig_logged: AtomicU32,
    /// 断った理由（`Refuse`の番号）。0 = 断っていない。一度断ったら`reset`まで0に戻さない。
    refused: AtomicU32,
    refused_logged: AtomicU32,
    /// 台本が無敵・ライフ・ゲージを書こうとしたのに断ったtickの数。
    refused_ticks: AtomicU32,
}

impl StateLog {
    pub const fn new() -> Self {
        StateLog {
            events: [const { [const { AtomicU32::new(0) }; 3] }; LOG_EVENTS],
            n: AtomicU32::new(0),
            last_inv: AtomicU32::new(0),
            inv_first: AtomicU32::new(0),
            inv_written: [const { AtomicU32::new(0) }; 2],
            inv_skipped: [const { AtomicU32::new(0) }; 2],
            inv_failed: [const { AtomicU32::new(0) }; 2],
            carried: [const { AtomicU32::new(0) }; 2],
            sig_bad: [const { AtomicU32::new(0) }; 2],
            sig_logged: AtomicU32::new(0),
            refused: AtomicU32::new(0),
            refused_logged: AtomicU32::new(0),
            refused_ticks: AtomicU32::new(0),
        }
    }

    pub fn reset(&self) {
        for e in &self.events {
            for w in e {
                w.store(0, Ordering::Relaxed);
            }
        }
        for a in [
            &self.n,
            &self.last_inv,
            &self.inv_first,
            &self.sig_logged,
            &self.refused,
            &self.refused_logged,
            &self.refused_ticks,
        ] {
            a.store(0, Ordering::Relaxed);
        }
        for arr in [
            &self.inv_written,
            &self.inv_skipped,
            &self.inv_failed,
            &self.carried,
            &self.sig_bad,
        ] {
            for a in arr {
                a.store(0, Ordering::Relaxed);
            }
        }
        self.n.store(0, Ordering::Release);
    }

    fn push(&self, k: u32, kind: u32, side: usize, ok: bool, value: u32) {
        let i = self.n.load(Ordering::Relaxed);
        if let Some(e) = self.events.get(i as usize) {
            e[0].store(k, Ordering::Relaxed);
            e[1].store(
                kind | (side as u32) << 8 | u32::from(ok) << 16,
                Ordering::Relaxed,
            );
            e[2].store(value, Ordering::Relaxed);
        }
        self.n.store(i.saturating_add(1), Ordering::Release);
    }

    fn bump(a: &AtomicU32) {
        a.store(
            a.load(Ordering::Relaxed).saturating_add(1),
            Ordering::Relaxed,
        );
    }

    pub fn count(&self) -> u32 {
        self.n.load(Ordering::Acquire)
    }

    /// `i`件目の記録。中身は（tick, 種類, サイド, 書けたかどうか, 値）。
    fn event(&self, i: usize) -> Option<(u32, u32, usize, bool, u32)> {
        let e = self.events.get(i)?;
        let w1 = e[1].load(Ordering::Relaxed);
        Some((
            e[0].load(Ordering::Relaxed),
            w1 & 0xFF,
            ((w1 >> 8) & 0xFF) as usize,
            (w1 >> 16) & 1 != 0,
            e[2].load(Ordering::Relaxed),
        ))
    }

    /// 本ログの文。読み取りのスレッドで呼ぶ。何も起きていなければ1行。
    pub fn text(&self) -> String {
        let n = self.count();
        let side = |s: usize| if s == 0 { "1P" } else { "2P" };
        let inv_name = |v: u32| match v & 3 {
            0 => "なし",
            1 => "1P",
            2 => "2P",
            _ => "1P+2P",
        };
        let counts = |arr: &[AtomicU32; 2]| {
            format!(
                "1P {} / 2P {}",
                arr[0].load(Ordering::Relaxed),
                arr[1].load(Ordering::Relaxed)
            )
        };
        let refused_ticks = self.refused_ticks.load(Ordering::Relaxed);
        let quiet = n == 0
            && refused_ticks == 0
            && [
                &self.inv_written,
                &self.inv_skipped,
                &self.inv_failed,
                &self.carried,
                &self.sig_bad,
            ]
            .iter()
            .all(|arr| arr.iter().all(|a| a.load(Ordering::Relaxed) == 0));
        if quiet {
            return "台本の状態の操作: なし".to_string();
        }
        let mut out = format!(
            "台本の状態の操作: 記録 {n} 件（{LOG_EVENTS} 件より先は数えただけ）。無敵を書いた tick {}、\
             Player が無い・読み込み中で書かなかった tick {}、署名が合わず書かなかった tick {}、\
             書き込みに失敗した tick {}、1 回だけの値を持ち越した tick {}、断って書かなかった tick {refused_ticks}",
            counts(&self.inv_written),
            counts(&self.inv_skipped),
            counts(&self.sig_bad),
            counts(&self.inv_failed),
            counts(&self.carried),
        );
        for i in 0..(n as usize).min(LOG_EVENTS) {
            let Some((k, kind, s, ok, v)) = self.event(i) else {
                break;
            };
            let what = match kind {
                EV_INV => format!("無敵の側が {} になった", inv_name(v)),
                EV_INV_WRITTEN => format!(
                    "{} の無敵を初めて書いた（+0x{PLAYER_INV_TIMER_F:X} = {v}.0 / +0x{PLAYER_INV_TIMER_I:X} = {v}）",
                    side(s)
                ),
                EV_LIFE | EV_GAUGE => format!(
                    "{} の{}（+0x{:X}）に {v} を{}",
                    side(s),
                    if kind == EV_LIFE {
                        "ライフ"
                    } else {
                        "ゲージ"
                    },
                    if kind == EV_LIFE {
                        PLAYER_LIFE
                    } else {
                        PLAYER_GAUGE
                    },
                    if ok {
                        "書いた"
                    } else {
                        "書こうとして失敗した"
                    }
                ),
                EV_DROP_LIFE | EV_DROP_GAUGE => format!(
                    "{} の{} {v} を書けないまま台本が終わったので捨てた",
                    side(s),
                    if kind == EV_DROP_LIFE {
                        "ライフ"
                    } else {
                        "ゲージ"
                    }
                ),
                EV_REFUSED => format!(
                    "状態の操作を書かずに断った（{}）。この実行の間は書かない",
                    Refuse::text(v)
                ),
                EV_REFUSED_LIFE | EV_REFUSED_GAUGE => format!(
                    "{} の{} {v} を、断ったので書かずに捨てた",
                    side(s),
                    if kind == EV_REFUSED_LIFE {
                        "ライフ"
                    } else {
                        "ゲージ"
                    }
                ),
                EV_SIG_LIFE => format!(
                    "{} の Player のライフ（+0x{PLAYER_LIFE:X}）が {v} で 0〜{LIFE_MAX} の外。署名が合わないので、\
                     その側には何も書かない（以後も合わなければ数えるだけ）",
                    side(s)
                ),
                EV_SIG_GAUGE => format!(
                    "{} の Player のゲージ（+0x{PLAYER_GAUGE:X}）が {}（0x{v:08X}）で 0〜{GAUGE_MAX} の外。署名が合わない\
                     ので、その側には何も書かない（以後も合わなければ数えるだけ）",
                    side(s),
                    f32::from_bits(v)
                ),
                EV_SIG_READ => format!(
                    "{} の Player の署名の欄 0x{v:08X} が読めない。その側には何も書かない（以後も読めなければ数えるだけ）",
                    side(s)
                ),
                _ => format!("（知らない記録 {kind}）"),
            };
            out.push_str(&format!("\n  tick {k}: {what}"));
        }
        out
    }
}

impl Default for StateLog {
    fn default() -> Self {
        Self::new()
    }
}

pub static STATE_LOG: StateLog = StateLog::new();

/// まだ書いていないライフとゲージを捨て、捨てたことを記録する。
fn drop_pending(engine: &mut Engine, log: &StateLog, k: u32, life_kind: u32, gauge_kind: u32) {
    let d = engine.discard_pending();
    for side in 0..2 {
        if let Some(v) = d.life[side] {
            log.push(k, life_kind, side, false, u32::from(v));
        }
        if let Some(v) = d.gauge[side] {
            log.push(k, gauge_kind, side, false, u32::from(v));
        }
    }
}

/// `p`が本当にPlayerを指しているかどうか。ライフとゲージの値がゲームの取りうる範囲にあるか（署名）で見分ける。
/// 合わなければサイドごとに最初の1回だけ記録する。
/// ゲージの範囲0〜400の根拠: 溜める関数は400.0で止める。ゲームが直接書く定数は0 / 100.0（`0x0041CABF`・`0x0041E522`・`0x0041EF72`）と、減らす関数`0x0041F310`の下限の1.0（`0x0041F32B`）。
/// この範囲が間違っていても書かなくなるだけ。
fn player_signature_ok(
    mem: &mut dyn StateMem,
    p: u32,
    side: usize,
    k: u32,
    log: &StateLog,
) -> bool {
    let life_at = p.wrapping_add(PLAYER_LIFE);
    let gauge_at = p.wrapping_add(PLAYER_GAUGE);
    let bad = match (mem.read_u32(life_at), mem.read_u32(gauge_at)) {
        (None, _) => Some((EV_SIG_READ, life_at)),
        (_, None) => Some((EV_SIG_READ, gauge_at)),
        // ライフは0〜10。負けた後は0になるので書く値の下限`LIFE_MIN`と違って0も認める。
        (Some(life), _) if life > u32::from(LIFE_MAX) => Some((EV_SIG_LIFE, life)),
        // ゲージは0〜400。NaNと無限大は範囲の比較で外れる。
        (_, Some(g)) if !(0.0..=GAUGE_MAX as f32).contains(&f32::from_bits(g)) => {
            Some((EV_SIG_GAUGE, g))
        }
        _ => None,
    };
    let Some((kind, value)) = bad else {
        return true;
    };
    StateLog::bump(&log.sig_bad[side]);
    let bit = 1u32 << side;
    let logged = log.sig_logged.load(Ordering::Relaxed);
    if logged & bit == 0 {
        log.push(k, kind, side, false, value);
        log.sig_logged.store(logged | bit, Ordering::Relaxed);
    }
    false
}

/// 台本の操作を1 tick分書く。入力の地点で台本を進めた後に毎tick呼ぶ。
/// `slots`: Playerへのポインタが入っているアドレス（1P, 2P） / `k`: 記録に残すtickの番号
/// `refuse`: このtickに断る理由。ネットワークが動いていれば`Some`
pub fn apply(
    engine: &mut Engine,
    mem: &mut dyn StateMem,
    slots: [u32; 2],
    k: u32,
    log: &StateLog,
    refuse: Option<Refuse>,
) {
    // 断る理由は台本がまだ何も書こうとしていないtickでも覚える。ネットワークが途中で止まってもこの実行では書き始めないため。
    if let Some(r) = refuse {
        let _ = log
            .refused
            .compare_exchange(0, r as u32, Ordering::Relaxed, Ordering::Relaxed);
    }
    let inv = engine.inv();
    let last = log.last_inv.load(Ordering::Relaxed);
    if u32::from(inv) != last {
        log.push(k, EV_INV, 0, true, u32::from(inv));
        log.last_inv.store(u32::from(inv), Ordering::Relaxed);
        log.inv_first
            .store(u32::from(inv) & !last, Ordering::Relaxed);
    }
    if !matches!(engine.status(), Status::Running { .. }) {
        drop_pending(engine, log, k, EV_DROP_LIFE, EV_DROP_GAUGE);
        return;
    }
    let pending = engine.pending();
    let wants = |side: usize| {
        inv & (1 << side) != 0 || pending.life[side].is_some() || pending.gauge[side].is_some()
    };
    if !wants(0) && !wants(1) {
        return;
    }
    let refused = log.refused.load(Ordering::Relaxed);
    if refused != 0 {
        // 断った実行ではゲームのメモリを読みも書きもしない。ライフとゲージはこの実行ではもう書けないので捨てる。
        if log.refused_logged.swap(1, Ordering::Relaxed) == 0 {
            log.push(k, EV_REFUSED, 0, false, refused);
        }
        StateLog::bump(&log.refused_ticks);
        drop_pending(engine, log, k, EV_REFUSED_LIFE, EV_REFUSED_GAUGE);
        return;
    }
    // 書いてよいPlayerを集める。読み込み中ならどちらも書かない。書くもののないサイドは読まない。署名が合わないサイドも書かない。
    let loading = mem.loading();
    let mut players = [None; 2];
    let mut sig_bad = [false; 2];
    if !loading {
        for (side, slot) in slots.into_iter().enumerate() {
            if !wants(side) {
                continue;
            }
            let Some(p) = mem.read_u32(slot).filter(|&p| p != 0) else {
                continue;
            };
            if player_signature_ok(mem, p, side, k, log) {
                players[side] = Some(p);
            } else {
                sig_bad[side] = true;
            }
        }
    }
    for (side, p) in players.into_iter().enumerate() {
        if inv & (1 << side) == 0 {
            continue;
        }
        let Some(p) = p else {
            if !sig_bad[side] {
                StateLog::bump(&log.inv_skipped[side]);
            }
            continue;
        };
        // intだけを書いても毎tickの減算`0x0042F490`がfloatから作り直すので両方に書く。
        let f = mem.write_u32(
            p.wrapping_add(PLAYER_INV_TIMER_F),
            (INV_TIMER_VALUE as f32).to_bits(),
        );
        let i = mem.write_u32(p.wrapping_add(PLAYER_INV_TIMER_I), INV_TIMER_VALUE);
        if f && i {
            StateLog::bump(&log.inv_written[side]);
            let bit = 1u32 << side;
            let first = log.inv_first.load(Ordering::Relaxed);
            if first & bit != 0 {
                log.push(k, EV_INV_WRITTEN, side, true, INV_TIMER_VALUE);
                log.inv_first.store(first & !bit, Ordering::Relaxed);
            }
        } else {
            StateLog::bump(&log.inv_failed[side]);
        }
    }
    let writable = players.map(|p| p.is_some());
    for (side, ok) in writable.into_iter().enumerate() {
        if !ok && (pending.life[side].is_some() || pending.gauge[side].is_some()) {
            StateLog::bump(&log.carried[side]);
        }
    }
    let s: SetOnce = engine.take_pending(writable);
    for (side, p) in players.into_iter().enumerate() {
        let Some(p) = p else {
            continue;
        };
        if let Some(v) = s.life[side] {
            let ok = mem.write_u32(p.wrapping_add(PLAYER_LIFE), u32::from(v));
            log.push(k, EV_LIFE, side, ok, u32::from(v));
        }
        if let Some(v) = s.gauge[side] {
            let ok = mem.write_u32(p.wrapping_add(PLAYER_GAUGE), f32::from(v).to_bits());
            log.push(k, EV_GAUGE, side, ok, u32::from(v));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use higanr_core::script::{Obs, parse};
    use std::collections::HashMap;

    const SLOTS: [u32; 2] = [0x0010_0000, 0x0010_0004];
    const P1: u32 = 0x0200_0000;
    const P2: u32 = 0x0300_0000;

    /// 偽のゲームのメモリ: 読み取り可能なアドレスの値と書いた順（アドレス, 値）。`fail_writes`なら書き込みを失敗させる。
    #[derive(Default)]
    struct FakeMem {
        loading: bool,
        mem: HashMap<u32, u32>,
        writes: Vec<(u32, u32)>,
        reads: u32,
        fail_writes: bool,
    }

    impl FakeMem {
        /// `p1`・`p2`をPlayerへのポインタとして置く。
        /// 偽のPlayer `P1`・`P2`のライフとゲージはサイドごとに違う範囲内の値にする。境目の0と400.0も使う。
        fn with_players(p1: u32, p2: u32) -> Self {
            let mut m = FakeMem::default();
            m.mem.insert(SLOTS[0], p1);
            m.mem.insert(SLOTS[1], p2);
            m.mem.insert(P1 + PLAYER_LIFE, 10);
            m.mem.insert(P1 + PLAYER_GAUGE, 0.0f32.to_bits());
            m.mem.insert(P2 + PLAYER_LIFE, 0);
            m.mem.insert(P2 + PLAYER_GAUGE, 400.0f32.to_bits());
            m
        }
    }

    impl StateMem for FakeMem {
        fn loading(&mut self) -> bool {
            self.loading
        }
        fn read_u32(&mut self, addr: u32) -> Option<u32> {
            self.reads += 1;
            self.mem.get(&addr).copied()
        }
        fn write_u32(&mut self, addr: u32, v: u32) -> bool {
            if self.fail_writes {
                return false;
            }
            self.writes.push((addr, v));
            true
        }
    }

    fn obs() -> Obs {
        Obs {
            scene: 2,
            screen: None,
            cursor: None,
            sub: None,
            trans: None,
            pause: false,
            loading: false,
            demo: false,
            end_menu: false,
            menu_flag: false,
            talk: None,
        }
    }

    fn tick(e: &mut Engine, m: &mut FakeMem, k: u32, log: &StateLog) {
        tick_refusing(e, m, k, log, None);
    }

    fn tick_refusing(
        e: &mut Engine,
        m: &mut FakeMem,
        k: u32,
        log: &StateLog,
        refuse: Option<Refuse>,
    ) {
        e.step(&obs());
        apply(e, m, SLOTS, k, log, refuse);
    }

    fn inv_writes(p: u32) -> Vec<(u32, u32)> {
        vec![
            (p + PLAYER_INV_TIMER_F, 2.0f32.to_bits()),
            (p + PLAYER_INV_TIMER_I, 2),
        ]
    }

    #[test]
    fn inv_writes_both_fields_every_tick_until_the_script_ends() {
        let log = StateLog::new();
        let mut e = Engine::new(parse("wait=1 inv=p2\nwait=3\n").unwrap());
        let mut m = FakeMem::with_players(P1, P2);
        for k in 0..4 {
            m.writes.clear();
            tick(&mut e, &mut m, k, &log);
            assert_eq!(m.writes, inv_writes(P2), "tick {k}");
        }
        m.writes.clear();
        tick(&mut e, &mut m, 4, &log);
        assert_eq!(e.status(), Status::Done);
        assert!(m.writes.is_empty(), "{:?}", m.writes);
        assert_eq!(log.inv_written[1].load(Ordering::Relaxed), 4);
        assert_eq!(log.inv_written[0].load(Ordering::Relaxed), 0);
        let ev: Vec<_> = (0..log.count() as usize)
            .map(|i| log.event(i).unwrap())
            .collect();
        assert_eq!(
            ev,
            vec![
                (0, EV_INV, 0, true, 2),
                (0, EV_INV_WRITTEN, 1, true, 2),
                (4, EV_INV, 0, true, 0),
            ]
        );
    }

    #[test]
    fn nothing_is_written_while_the_player_is_missing_or_loading() {
        let log = StateLog::new();
        let mut e = Engine::new(parse("wait=1 inv=p1+p2 life1=1 gauge2=400\nwait=100\n").unwrap());
        let mut m = FakeMem::with_players(0, P2);
        m.loading = true;
        tick(&mut e, &mut m, 0, &log);
        assert!(m.writes.is_empty(), "読み込み中に書いた: {:?}", m.writes);
        assert_eq!(m.reads, 0, "読み込み中に Player をたどった");
        m.loading = false;
        tick(&mut e, &mut m, 1, &log);
        let mut want = inv_writes(P2);
        want.push((P2 + PLAYER_GAUGE, 400.0f32.to_bits()));
        assert_eq!(m.writes, want);
        assert_eq!(
            e.pending().life,
            [Some(1), None],
            "1P の分を持ち越していない"
        );
        m.mem.insert(SLOTS[0], P1);
        m.writes.clear();
        tick(&mut e, &mut m, 2, &log);
        let mut want = inv_writes(P1);
        want.extend(inv_writes(P2));
        want.push((P1 + PLAYER_LIFE, 1));
        assert_eq!(m.writes, want);
        m.writes.clear();
        tick(&mut e, &mut m, 3, &log);
        let mut want = inv_writes(P1);
        want.extend(inv_writes(P2));
        assert_eq!(m.writes, want);
        assert_eq!(log.inv_skipped[0].load(Ordering::Relaxed), 2);
        assert_eq!(log.inv_skipped[1].load(Ordering::Relaxed), 1);
        assert_eq!(log.carried[0].load(Ordering::Relaxed), 2);
        assert_eq!(log.carried[1].load(Ordering::Relaxed), 1);
        let text = log.text();
        assert!(
            text.contains("tick 2: 1P のライフ（+0xA8）に 1 を書いた"),
            "{text}"
        );
        assert!(
            text.contains("tick 1: 2P のゲージ（+0x30388）に 400 を書いた"),
            "{text}"
        );
    }

    #[test]
    fn one_shot_values_are_written_once_and_dropped_when_the_script_ends() {
        let log = StateLog::new();
        let mut e = Engine::new(parse("wait=1 gauge1=250 life2=4\n").unwrap());
        let mut m = FakeMem::with_players(P1, 0);
        tick(&mut e, &mut m, 7, &log);
        assert_eq!(m.writes, vec![(P1 + PLAYER_GAUGE, 250.0f32.to_bits())]);
        m.writes.clear();
        tick(&mut e, &mut m, 8, &log);
        assert!(m.writes.is_empty());
        m.mem.insert(SLOTS[1], P2);
        tick(&mut e, &mut m, 9, &log);
        assert!(m.writes.is_empty(), "終わった後に書いた: {:?}", m.writes);
        let text = log.text();
        assert!(
            text.contains("tick 8: 2P のライフ 4 を書けないまま台本が終わったので捨てた"),
            "{text}"
        );
        assert!(
            text.contains("tick 7: 1P のゲージ（+0x30388）に 250 を書いた"),
            "{text}"
        );
    }

    #[test]
    fn a_script_without_state_ops_touches_nothing() {
        let log = StateLog::new();
        let mut e = Engine::new(parse("wait=2 p1=Z\nwait=1\n").unwrap());
        let mut m = FakeMem::with_players(P1, P2);
        for k in 0..6 {
            tick(&mut e, &mut m, k, &log);
        }
        assert_eq!((m.reads, m.writes.len()), (0, 0));
        assert_eq!(log.text(), "台本の状態の操作: なし");
    }

    #[test]
    fn write_failures_are_counted_and_the_log_is_bounded() {
        let log = StateLog::new();
        let mut e = Engine::new(parse("wait=1 inv=p1 life1=2\nwait=10\n").unwrap());
        let mut m = FakeMem::with_players(P1, P2);
        m.fail_writes = true;
        tick(&mut e, &mut m, 0, &log);
        assert_eq!(log.inv_failed[0].load(Ordering::Relaxed), 1);
        assert_eq!(log.inv_written[0].load(Ordering::Relaxed), 0);
        assert!(
            log.text()
                .contains("1P のライフ（+0xA8）に 2 を書こうとして失敗した")
        );
        for i in 0..(LOG_EVENTS as u32 + 10) {
            log.push(100 + i, EV_INV, 0, true, 1);
        }
        assert_eq!(log.count(), LOG_EVENTS as u32 + 10 + 2);
        let lines = log.text().lines().count();
        assert_eq!(lines, 1 + LOG_EVENTS, "記録の行は上限まで");
        log.reset();
        assert_eq!(log.text(), "台本の状態の操作: なし");
    }

    #[test]
    fn net_runs_refuse_and_stay_refused() {
        const SCRIPT: &str = "wait=1 inv=p1 life2=3\nwait=3\n";
        let log = StateLog::new();
        let mut e = Engine::new(parse(SCRIPT).unwrap());
        let mut m = FakeMem::with_players(P1, P2);
        tick(&mut e, &mut m, 0, &log);
        let mut want = inv_writes(P1);
        want.push((P2 + PLAYER_LIFE, 3));
        assert_eq!(m.writes, want);

        let log = StateLog::new();
        let mut e = Engine::new(parse(SCRIPT).unwrap());
        let mut m = FakeMem::with_players(P1, P2);
        tick_refusing(&mut e, &mut m, 0, &log, Some(Refuse::Net));
        for k in 1..3 {
            tick_refusing(&mut e, &mut m, k, &log, None);
        }
        assert_eq!((m.reads, m.writes.len()), (0, 0));
        assert!(e.pending().is_empty(), "1 回だけの値が残った");
        assert_eq!(log.refused_ticks.load(Ordering::Relaxed), 3);
        let text = log.text();
        assert!(
            text.contains("tick 0: 状態の操作を書かずに断った（ネットワーク（lockstep）の実行"),
            "{text}"
        );
        assert!(
            text.contains("tick 0: 2P のライフ 3 を、断ったので書かずに捨てた"),
            "{text}"
        );
        assert_eq!(text.matches("書かずに断った").count(), 1, "{text}");
    }

    #[test]
    fn refusal_is_remembered_before_the_state_op_step_arrives() {
        let log = StateLog::new();
        let mut e = Engine::new(parse("wait=2\nwait=1 inv=p1+p2\nwait=3\n").unwrap());
        let mut m = FakeMem::with_players(P1, P2);
        tick_refusing(&mut e, &mut m, 0, &log, Some(Refuse::Net));
        assert_eq!(
            log.text(),
            "台本の状態の操作: なし",
            "使う段階の前に記録した"
        );
        for k in 1..5 {
            tick_refusing(&mut e, &mut m, k, &log, None);
        }
        assert_eq!((m.reads, m.writes.len()), (0, 0));
        assert!(log.text().contains("tick 2: 状態の操作を書かずに断った"));

        let quiet = StateLog::new();
        let mut e = Engine::new(parse("wait=2 p1=Z\nwait=1\n").unwrap());
        for k in 0..5 {
            tick_refusing(&mut e, &mut m, k, &quiet, Some(Refuse::Net));
        }
        assert_eq!(quiet.text(), "台本の状態の操作: なし");
    }

    #[test]
    fn a_player_with_a_bad_signature_is_not_written() {
        let cases: [(&str, u32, Option<u32>, &str); 7] = [
            ("life 11", PLAYER_LIFE, Some(11), "ライフ（+0xA8）が 11"),
            (
                "life -1",
                PLAYER_LIFE,
                Some(u32::MAX),
                "ライフ（+0xA8）が 4294967295",
            ),
            (
                "gauge 400.5",
                PLAYER_GAUGE,
                Some(400.5f32.to_bits()),
                "ゲージ（+0x30388）が 400.5",
            ),
            (
                "gauge -1",
                PLAYER_GAUGE,
                Some((-1.0f32).to_bits()),
                "ゲージ（+0x30388）が -1",
            ),
            (
                "gauge NaN",
                PLAYER_GAUGE,
                Some(f32::NAN.to_bits()),
                "ゲージ（+0x30388）が NaN",
            ),
            (
                "gauge inf",
                PLAYER_GAUGE,
                Some(f32::INFINITY.to_bits()),
                "ゲージ（+0x30388）が inf",
            ),
            (
                "gauge unreadable",
                PLAYER_GAUGE,
                None,
                "署名の欄 0x02030388 が読めない",
            ),
        ];
        for (name, off, bad, msg) in cases {
            let log = StateLog::new();
            let mut e = Engine::new(parse("wait=1 inv=p1+p2 life1=2 gauge1=5\nwait=10\n").unwrap());
            let mut m = FakeMem::with_players(P1, P2);
            let good = m.mem[&(P1 + off)];
            match bad {
                Some(v) => m.mem.insert(P1 + off, v),
                None => m.mem.remove(&(P1 + off)),
            };
            tick(&mut e, &mut m, 0, &log);
            tick(&mut e, &mut m, 1, &log);
            let mut want = inv_writes(P2);
            want.extend(inv_writes(P2));
            assert_eq!(m.writes, want, "{name}");
            assert_eq!(
                e.pending().life,
                [Some(2), None],
                "{name}: 持ち越していない"
            );
            assert_eq!(
                e.pending().gauge,
                [Some(5), None],
                "{name}: 持ち越していない"
            );
            assert_eq!(log.sig_bad[0].load(Ordering::Relaxed), 2, "{name}");
            assert_eq!(log.inv_skipped[0].load(Ordering::Relaxed), 0, "{name}");
            assert_eq!(log.carried[0].load(Ordering::Relaxed), 2, "{name}");
            let text = log.text();
            assert!(
                text.contains(&format!("tick 0: 1P の Player の{msg}")),
                "{name}: {text}"
            );
            assert_eq!(
                text.matches("署名").count(),
                2,
                "{name}: 毎 tick 記録した: {text}"
            );
            m.mem.insert(P1 + off, good);
            m.writes.clear();
            tick(&mut e, &mut m, 2, &log);
            let mut want = inv_writes(P1);
            want.extend(inv_writes(P2));
            want.push((P1 + PLAYER_LIFE, 2));
            want.push((P1 + PLAYER_GAUGE, 5.0f32.to_bits()));
            assert_eq!(m.writes, want, "{name}");
        }
    }
}
