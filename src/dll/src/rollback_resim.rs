//! rollbackの進め直しの間の音と文字の扱いと、更新の走査の戻り値の分け方。ゲームのメモリの読み書きは`OutputMem`に任せる（本物は`rollback_win.rs`）。
//!
//! 普段のフレームでは更新の走査が追加した出力をdo_frameが使い切る。進め直しの更新では鳴らしも描きもしないので溜まる:
//! - SE・BGM: 走査の後に1フレームに1回だけ鳴らす（`0x42DCB5 call 0x43F1F0`）
//! - 文字の数: 描画の後に0へ戻す（`0x00431611 call 0x430220`）。戻さないと古い数字が重なって描かれ、256本を超えた分は捨てられる
//!
//! 進め直しの間の流れ:
//! 1. 始める前の出力を記録し（`capture_full`）、SEの待ち行列を空にする
//! 2. 1 tick更新するたびに追加されたSEを読んで仕分け（`sort_resim_se`）、待ち行列を空にする
//! 3. 終わったら出力を記録した値へ戻す（`restore_full`）
//! 4. 進め直しで初めて起きたSEだけを追加し直す（`flush_se`）。次のdo_frameが鳴らす
//!
//! 下の説明の語: 生きたtick = 画面に出る更新（`TickKind::Live`）、確定の回・予測の回 = 進め直しの更新（`TickKind::Confirmed`・`TickKind::Predicted`）。
//! ゲームのスレッドで動くので本ログの文を作る関数のほかは確保・ロック・パニックを使わない（`FullOutputs`は固定長）。
#![forbid(unsafe_code)]

use crate::th09_addr::{
    ASCII_COUNT, SE_ID_CUTIN, SE_ID_CUTIN_SPELL, SE_ID_HIT, SE_ID_LAST_LIFE, SND_BGM_QUEUE,
    SND_BGM_SLOT_BYTES, SND_BGM_SLOTS, SND_SE_COUNTS, SND_SE_IDS, SND_SE_MAX_COUNT,
    SND_SE_PAN_SLOT_BYTES, SND_SE_PANS, SND_SE_SLOTS, SOUND_MANAGER,
};

/// 更新の走査`0x42C700`（do_frameの`0x42DCA9`のcall）の戻り値のうち余分な更新をやめるもの。普通のマッチではノードの数（2以上）が返る。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanAbort {
    /// 1 = 3を返したノードで走査が止まった。場面の切替・読み込み・一時停止・描画だけのフレームで起きる。
    One,
    /// 0 = 4を返したノードで走査が止まった。do_frameは`0x430230`を呼んで1を返し、描画へ進まない。
    Zero,
    /// 負の値。ゲームが返すのは−1（5を返したノードで走査が止まった）。do_frameは`0x430230`を呼んで2を返し、描画へ進まない。
    Negative,
}

/// 観戦者の早送りとリプレイの高速再生が、余分な更新をやめる戻り値かどうかを見る。`None`なら続けてよい。
pub fn abort_of(ret: i32) -> Option<ScanAbort> {
    match ret {
        1 => Some(ScanAbort::One),
        0 => Some(ScanAbort::Zero),
        r if r < 0 => Some(ScanAbort::Negative),
        _ => None,
    }
}

pub const BGM_WORDS: usize = (SND_BGM_SLOT_BYTES * SND_BGM_SLOTS / 4) as usize;
const _: () = assert!(SND_BGM_SLOT_BYTES.is_multiple_of(4));

/// 読み書きしてよい範囲`[始まり, 終わり)`。順にSEのidと回数・BGMの待ち行列・文字の数。本物の読み書き（`rollback_win::RawOutputs`）はこの外を断る。
pub const OUTPUT_RANGES: [(u32, u32); 3] = [
    (
        SOUND_MANAGER + SND_SE_IDS,
        SOUND_MANAGER + SND_SE_COUNTS + SND_SE_SLOTS * 4,
    ),
    (
        SOUND_MANAGER + SND_BGM_QUEUE,
        SOUND_MANAGER + SND_BGM_QUEUE + SND_BGM_SLOT_BYTES * SND_BGM_SLOTS,
    ),
    (ASCII_COUNT, ASCII_COUNT + 4),
];

pub fn output_addr_allowed(addr: u32) -> bool {
    addr.is_multiple_of(4)
        && OUTPUT_RANGES
            .iter()
            .any(|&(s, e)| s <= addr && addr.checked_add(4).is_some_and(|x| x <= e))
}

/// 読むだけの範囲。SEのパン`[+0x680, +0x680 + 12 × 0x200)`。idと回数を空にすればパンは使われないので書かなくてよい。
pub const OUTPUT_READ_RANGES: [(u32, u32); 1] = [(
    SOUND_MANAGER + SND_SE_PANS,
    SOUND_MANAGER + SND_SE_PANS + SND_SE_SLOTS * SND_SE_PAN_SLOT_BYTES,
)];

pub fn output_addr_readable(addr: u32) -> bool {
    output_addr_allowed(addr)
        || (addr.is_multiple_of(4)
            && OUTPUT_READ_RANGES
                .iter()
                .any(|&(s, e)| s <= addr && addr.checked_add(4).is_some_and(|x| x <= e)))
}

pub trait OutputMem {
    fn read_u32(&mut self, addr: u32) -> Option<u32>;
    fn write_u32(&mut self, addr: u32, v: u32) -> bool;
}

// ---- 進め直しの前の出力を記録して、後で戻す ----
/// 進め直しの前の出力（固定長。約8.4 KB）。進め直しの更新は全部が余分な更新なのでその間の出力は全部捨ててこの値へ戻す。
#[derive(Clone, Copy)]
pub struct FullOutputs {
    pub se_ids: [u32; SND_SE_SLOTS as usize],
    pub se_counts: [u32; SND_SE_SLOTS as usize],
    pub bgm: [u32; BGM_WORDS],
    pub ascii_count: u32,
    /// 全部読めたかどうか。falseなら`restore_full`は何も書かない。
    pub valid: bool,
}

impl FullOutputs {
    pub const EMPTY: FullOutputs = FullOutputs {
        se_ids: [0; SND_SE_SLOTS as usize],
        se_counts: [0; SND_SE_SLOTS as usize],
        bgm: [0; BGM_WORDS],
        ascii_count: 0,
        valid: false,
    };
}

pub fn capture_full(mem: &mut dyn OutputMem, out: &mut FullOutputs) -> bool {
    out.valid = false;
    for i in 0..SND_SE_SLOTS as usize {
        let (Some(id), Some(n)) = (
            mem.read_u32(SOUND_MANAGER + SND_SE_IDS + i as u32 * 4),
            mem.read_u32(SOUND_MANAGER + SND_SE_COUNTS + i as u32 * 4),
        ) else {
            return false;
        };
        out.se_ids[i] = id;
        out.se_counts[i] = n;
    }
    for (i, w) in out.bgm.iter_mut().enumerate() {
        match mem.read_u32(SOUND_MANAGER + SND_BGM_QUEUE + i as u32 * 4) {
            Some(v) => *w = v,
            None => return false,
        }
    }
    let Some(count) = mem.read_u32(ASCII_COUNT) else {
        return false;
    };
    out.ascii_count = count;
    out.valid = true;
    true
}

pub fn restore_full(mem: &mut dyn OutputMem, saved: &FullOutputs) -> bool {
    if !saved.valid {
        return false;
    }
    let mut ok = true;
    for i in 0..SND_SE_SLOTS as usize {
        ok &= mem.write_u32(SOUND_MANAGER + SND_SE_IDS + i as u32 * 4, saved.se_ids[i]);
        ok &= mem.write_u32(
            SOUND_MANAGER + SND_SE_COUNTS + i as u32 * 4,
            saved.se_counts[i],
        );
    }
    for (i, &w) in saved.bgm.iter().enumerate() {
        ok &= mem.write_u32(SOUND_MANAGER + SND_BGM_QUEUE + i as u32 * 4, w);
    }
    ok &= mem.write_u32(ASCII_COUNT, saved.ascii_count);
    ok
}

// ---- 進め直しで初めて起きたSEを遅れて鳴らす ----
//
// 予測は相手の直前の入力の繰り返し。そのため相手の入力が変わって起きること（カットイン・被弾）は生きたtickでは起きず、進め直しの確定の回で初めて起きる。
// `restore_full`は進め直しの間のSEを全部捨てるのでそのままではこれらの音が一度も鳴らない。
// そこで鳴らしたSEのidをフレームごとに覚えておき、前後2フレームのどこでも鳴らしていないidだけを`restore_full`の後に追加し直す。
// 前後のフレームも見るのは予測と確定で起きるフレームが少しずれたときに二重に鳴らさないため。
/// 追えるSEのidの上限（`SeRing`の1フレーム分のビットの数）。これ以上のidは追加し直さずに数だけ数える。
/// ゲームのidは0x86未満のはず。`0x43E2F0`が`+0x408 + id × 4`へ書き、`+0x620`の手前まで0x218 Bしかないため。
pub const SE_ID_LIMIT: u32 = 192;
/// `SeRing`に残すフレームの数。
pub const SE_RING: usize = 32;
/// 同じ音とみなすフレームのずれ（前後）。
pub const SE_NEAR: u32 = 2;
// 巻き戻しの幅（N − F ≤ `MAX_AHEAD`）に前後`SE_NEAR`フレームを足してもリングの中で枠が重ならない。
const _: () = assert!(SE_RING > higanr_core::rollback::MAX_AHEAD as usize + 2 * SE_NEAR as usize);
/// 1回の進め直しで追加し直せるSEの数。
pub const SE_PENDING_CAP: usize = 32;

/// 被弾音とカットインの音をいつ鳴らすか。
/// - 被弾音（iniの`rollback_hit_se`）: `SE_ID_HIT`・`SE_ID_LAST_LIFE`
/// - カットインの音（iniの`rollback_cutin_se`）: `SE_ID_CUTIN`・`SE_ID_CUTIN_SPELL`
///
/// 予測で進めたtickで起きたことは確定すると起きなかったり位置がずれたりする。鳴らした音は取り消せないので確定するまで待つことができる。
/// delay方式には予測がないので効かない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SeTiming {
    /// 確定したtickの音だけをすぐ鳴らす。未確定のtickの音は鳴らさず、確定の回で起きたら遅れて鳴らす。
    #[default]
    Confirmed,
    /// 未確定の生きたtickの音もすぐ鳴らす。予測が外れても取り消せない。
    Live,
}

impl SeTiming {
    /// `key`は断るときの文に出すiniのキー。
    pub fn parse(key: &str, v: &str) -> Result<SeTiming, String> {
        match v {
            "confirmed" => Ok(SeTiming::Confirmed),
            "live" => Ok(SeTiming::Live),
            _ => Err(format!(
                "{key} の値 {v:?} は confirmed か live にしてください"
            )),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            SeTiming::Confirmed => "confirmed",
            SeTiming::Live => "live",
        }
    }
}

pub const fn is_hit_se(id: u32) -> bool {
    id == SE_ID_HIT || id == SE_ID_LAST_LIFE
}

pub const fn is_cutin_se(id: u32) -> bool {
    id == SE_ID_CUTIN || id == SE_ID_CUTIN_SPELL
}

/// 被弾音とカットインの音それぞれの鳴らし方。ほかのSEは設定によらず`Live`と同じに鳴らす。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SeHold {
    pub hit: SeTiming,
    pub cutin: SeTiming,
}

impl SeHold {
    /// 未確定のtickで起きた`id`を、鳴らさずに確定の回まで待たせるかどうか。
    pub const fn waits(self, id: u32) -> bool {
        (is_hit_se(id) && matches!(self.hit, SeTiming::Confirmed))
            || (is_cutin_se(id) && matches!(self.cutin, SeTiming::Confirmed))
    }

    pub const fn any_waits(self) -> bool {
        matches!(self.hit, SeTiming::Confirmed) || matches!(self.cutin, SeTiming::Confirmed)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeEvent {
    pub id: u32,
    pub pan: i32,
}

/// SEの待ち行列を読んだ結果。`ev`と`count`は先頭の`n`個だけが有効。
#[derive(Debug, Clone, Copy)]
pub struct SeQueue {
    pub n: usize,
    pub ev: [SeEvent; SND_SE_SLOTS as usize],
    /// 同じidが追加された回数。
    pub count: [u32; SND_SE_SLOTS as usize],
    /// 全部読めたかどうか。falseなら読めた所までが入っている。
    pub ok: bool,
}

impl SeQueue {
    pub const EMPTY: SeQueue = SeQueue {
        n: 0,
        ev: [SeEvent { id: 0, pan: 0 }; SND_SE_SLOTS as usize],
        count: [0; SND_SE_SLOTS as usize],
        ok: true,
    };

    pub fn events(&self) -> impl Iterator<Item = (SeEvent, u32)> + '_ {
        self.ev
            .iter()
            .zip(self.count.iter())
            .take(self.n)
            .map(|(e, c)| (*e, *c))
    }

    fn count_of(&self, id: u32) -> u32 {
        self.events()
            .find(|(e, _)| e.id == id)
            .map_or(0, |(_, c)| c)
    }

    fn push_slot(&mut self, e: SeEvent, count: u32) -> bool {
        match (self.ev.get_mut(self.n), self.count.get_mut(self.n)) {
            (Some(se), Some(sc)) => {
                *se = e;
                *sc = count;
                self.n += 1;
                true
            }
            _ => false,
        }
    }
}

/// SEの待ち行列を読む（書かない）。最初の空き枠（idが負）か12枠で止める。鳴らす`0x43F1F0`も最初の空き枠で止まるので読み落とさない。
/// パンは回数分の平均にする。ゲームも同じ平均（`sum / count`）で鳴らす。
pub fn read_se_queue(mem: &mut dyn OutputMem) -> SeQueue {
    let mut q = SeQueue::EMPTY;
    for slot in 0..SND_SE_SLOTS {
        let Some(id) = mem.read_u32(SOUND_MANAGER + SND_SE_IDS + slot * 4) else {
            q.ok = false;
            return q;
        };
        if (id as i32) < 0 {
            return q;
        }
        let Some(count) = mem.read_u32(SOUND_MANAGER + SND_SE_COUNTS + slot * 4) else {
            q.ok = false;
            return q;
        };
        let count = count.min(SND_SE_MAX_COUNT);
        let mut sum = 0i32;
        for k in 0..count {
            let addr = SOUND_MANAGER + SND_SE_PANS + slot * SND_SE_PAN_SLOT_BYTES + k * 4;
            let Some(p) = mem.read_u32(addr) else {
                q.ok = false;
                return q;
            };
            sum = sum.wrapping_add(p as i32);
        }
        let pan = i32::try_from(count)
            .ok()
            .and_then(|c| sum.checked_div(c))
            .unwrap_or(0);
        if let (Some(e), Some(c)) = (q.ev.get_mut(q.n), q.count.get_mut(q.n)) {
            *e = SeEvent { id, pan };
            *c = count;
            q.n += 1;
        }
    }
    q
}

pub fn clear_se_queue(mem: &mut dyn OutputMem) -> bool {
    let mut ok = true;
    for slot in 0..SND_SE_SLOTS {
        ok &= mem.write_u32(SOUND_MANAGER + SND_SE_IDS + slot * 4, u32::MAX);
        ok &= mem.write_u32(SOUND_MANAGER + SND_SE_COUNTS + slot * 4, 0);
    }
    ok
}

/// フレームごとのSEのidの集合。リングバッファでタグのフレーム番号が違う枠は空とみなす。
/// マッチが変わるとフレーム番号が0に戻るので前のマッチの分は`clear`で捨てる。
#[derive(Clone, Copy)]
struct SeRing {
    frame: [Option<u32>; SE_RING],
    bits: [[u64; 3]; SE_RING],
}

const _: () = assert!(SE_ID_LIMIT as usize <= 3 * 64);

impl SeRing {
    const EMPTY: SeRing = SeRing {
        frame: [None; SE_RING],
        bits: [[0; 3]; SE_RING],
    };

    fn slot(frame: u32) -> usize {
        frame as usize % SE_RING
    }

    fn add(&mut self, frame: u32, id: u32) -> bool {
        if id >= SE_ID_LIMIT {
            return false;
        }
        let s = Self::slot(frame);
        let (Some(tag), Some(bits)) = (self.frame.get_mut(s), self.bits.get_mut(s)) else {
            return false;
        };
        if *tag != Some(frame) {
            *tag = Some(frame);
            *bits = [0; 3];
        }
        if let Some(w) = bits.get_mut(id as usize / 64) {
            *w |= 1u64 << (id % 64);
        }
        true
    }

    fn has(&self, frame: u32, id: u32) -> bool {
        let s = Self::slot(frame);
        if self.frame.get(s).copied().flatten() != Some(frame) {
            return false;
        }
        self.bits
            .get(s)
            .and_then(|b| b.get(id as usize / 64))
            .is_some_and(|w| w & (1u64 << (id % 64)) != 0)
    }

    fn has_near(&self, frame: u32, id: u32, near: u32) -> bool {
        let from = frame.saturating_sub(near);
        let to = frame.saturating_add(near);
        (from..=to).any(|f| self.has(f, id))
    }

    /// 前後`near`フレームから`id`を近い順に探し、最初に見つけた1つを消す。
    /// 戻り値: 見つかったかどうか。
    fn take_near(&mut self, frame: u32, id: u32, near: u32) -> bool {
        for d in 0..=near {
            for f in [frame.saturating_sub(d), frame.saturating_add(d)] {
                if self.has(f, id) {
                    let s = Self::slot(f);
                    if let Some(w) = self
                        .bits
                        .get_mut(s)
                        .and_then(|b| b.get_mut(id as usize / 64))
                    {
                        *w &= !(1u64 << (id % 64));
                    }
                    return true;
                }
            }
        }
        false
    }
}

/// どのフレームでどのSEを鳴らしたかの記録と、確定の回と突き合わせる音の記録。
#[derive(Clone, Copy)]
pub struct SePlayed {
    /// 鳴らした（待ち行列に追加された）SE。
    sounded: SeRing,
    /// 未確定のtickで起きて、確定の回とまだ突き合わせていない音。確定するまで待たせた音と、`SeTiming::Live`で鳴らした被弾音が入る。
    /// 確定の回で同じ音が起きたら消す。消えずに残ったものが、確定では起きなかった音（幻）。
    held: SeRing,
}

impl SePlayed {
    pub const EMPTY: SePlayed = SePlayed {
        sounded: SeRing::EMPTY,
        held: SeRing::EMPTY,
    };

    pub fn clear(&mut self) {
        *self = SePlayed::EMPTY;
    }

    pub fn add(&mut self, frame: u32, id: u32) -> bool {
        self.sounded.add(frame, id)
    }

    pub fn has_near(&self, frame: u32, id: u32, near: u32) -> bool {
        self.sounded.has_near(frame, id, near)
    }

    fn hold(&mut self, frame: u32, id: u32) -> bool {
        self.held.add(frame, id)
    }

    fn take_held_near(&mut self, frame: u32, id: u32, near: u32) -> bool {
        self.held.take_near(frame, id, near)
    }
}

/// 進め直しの後に追加し直すSEと、それが起きたフレーム。
#[derive(Clone, Copy)]
pub struct SePending {
    n: usize,
    ev: [(SeEvent, u32); SE_PENDING_CAP],
    /// この進め直しで更新した一番新しいフレーム。遅れ（`top + 1 − frame`）を測るのに使う。
    top: u32,
}

impl SePending {
    pub const EMPTY: SePending = SePending {
        n: 0,
        ev: [(SeEvent { id: 0, pan: 0 }, 0); SE_PENDING_CAP],
        top: 0,
    };

    pub fn clear(&mut self) {
        self.n = 0;
        self.top = 0;
    }

    fn push(&mut self, e: SeEvent, frame: u32) -> bool {
        match self.ev.get_mut(self.n) {
            Some(slot) => {
                *slot = (e, frame);
                self.n += 1;
                true
            }
            None => false,
        }
    }
}

/// 本ログに出すSEの数。1つのtickの1つのidを1と数える（同じtickに何回追加されても1）。
/// `cutin`はカットイン（0xE）、`spell`はスペルカードのカットイン（0x35）だけの数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeStats {
    /// 生きたtickで鳴らした数。確定まで待たせた音は含めない。
    pub live_ids: u32,
    pub live_cutin: u32,
    pub live_spell: u32,
    /// 進め直しのtickで起きた数。確定まで待たせる音は予測の回では数えずに確定の回で数える。
    pub resim_ids: u32,
    /// 進め直しで初めて起きた（前後2フレームのどこでも鳴らしていなかった）数。
    pub new_ids: u32,
    pub new_cutin: u32,
    pub new_spell: u32,
    /// 前後2フレームで鳴らしてあったので追加し直さなかった数。
    pub suppressed: u32,
    /// 進め直しの後に追加し直した数。
    pub replayed: u32,
    pub replayed_cutin: u32,
    pub replayed_spell: u32,
    /// 追加し直したSEの遅れ（フレーム）の合計と最大。
    pub late_sum: u64,
    pub late_max: u32,
    /// ゲームの関数の先頭のバイト列が合わず、追加できなかった数。
    pub refused: u32,
    /// `SePending`に入りきらなかったか、出力を元へ戻せなかったので捨てた数。
    pub dropped: u32,
    /// 待ち行列を読めなかったか、空にできなかった回数。
    pub unreadable: u32,
    /// idが`SE_ID_LIMIT`以上で覚えられなかった数。
    pub untracked: u32,
    pub hit_mode: SeTiming,
    pub cutin_mode: SeTiming,
    /// カットインの音（0xE・0x35）のうち確定まで待たせた数と、確定の回で同じ音が見つかった数。
    pub cutin_waited: u32,
    pub cutin_matched: u32,
    /// カットインの音だけの遅れ（`late_sum` / `late_max`と同じ数え方）。
    pub cutin_late_sum: u64,
    pub cutin_late_max: u32,
    /// 被弾音のうち未確定の生きたtickで起きて確定まで待たせた数。`SeTiming::Confirmed`のときだけ増える。
    pub hit_waited: u32,
    /// そのうち確定の回の前後2フレームで同じ音が見つかった数。待たせた数との差が、確定では起きなかった被弾音（幻）。
    pub hit_matched: u32,
    /// 追加し直した被弾音の数（`replayed`の内訳）。待たせた音に対応しない分は予測では起きず確定の回で初めて起きた被弾。
    pub replayed_hit: u32,
    /// 予測のうちに鳴らした被弾音の数。`SeTiming::Live`のときだけ増える。
    /// 未確定の生きたtickで起きた分と、進め直しの予測の回で初めて起きた分を数える。`SePending`に入りきらなかった分は鳴らないので数えない。
    pub hit_live_sounded: u32,
    /// そのうち確定の回の前後2フレームで同じ音が見つかった数。鳴らした数との差が、鳴ったのに確定では起きなかった被弾音（幻）。
    pub hit_live_matched: u32,
}

/// 生きたtick`frame`で追加されたSEを、鳴らしたものとして覚える。`pre`は走査の前、`post`は走査の後の待ち行列。
/// 走査の前からあった分（直前の進め直しが追加し直したSE）は含めない。
pub fn note_live_se(
    played: &mut SePlayed,
    stats: &mut SeStats,
    frame: u32,
    pre: &SeQueue,
    post: &SeQueue,
) {
    if !post.ok {
        stats.unreadable = stats.unreadable.saturating_add(1);
    }
    // 走査の前を読めなかったら後の分を全部このtickのものとみなす。
    let before = if pre.ok { *pre } else { SeQueue::EMPTY };
    for (e, c) in post.events() {
        if c > before.count_of(e.id) {
            stats.live_ids = stats.live_ids.saturating_add(1);
            match e.id {
                SE_ID_CUTIN => stats.live_cutin = stats.live_cutin.saturating_add(1),
                SE_ID_CUTIN_SPELL => stats.live_spell = stats.live_spell.saturating_add(1),
                _ => {}
            }
            if !played.add(frame, e.id) {
                stats.untracked = stats.untracked.saturating_add(1);
            }
        }
    }
}

/// 未確定の生きたtick`frame`で追加されたSEのうち`hold.waits`のidを鳴らさずに確定の回まで待たせる。
/// 待たせた音は`played`の`held`に覚える。鳴らした記録（`sounded`）には入れない。走査の前からあった分は待たせない。
/// 戻り値: 待たせる音を除いた待ち行列。呼び手はゲームの待ち行列をこの内容に書き直す。待たせる音がないときと読めなかったときは`None`。
pub fn hold_se(
    played: &mut SePlayed,
    stats: &mut SeStats,
    frame: u32,
    pre: &SeQueue,
    post: &SeQueue,
    hold: SeHold,
) -> Option<SeQueue> {
    if !pre.ok || !post.ok {
        return None;
    }
    let mut rest = SeQueue::EMPTY;
    let (mut held_hit, mut held_cutin) = (0u32, 0u32);
    for (e, c) in post.events() {
        let before = pre.count_of(e.id);
        let (keep, pan) = if hold.waits(e.id) && c > before {
            // 確定の回との突き合わせはidごとなので何回追加されても1と数える。
            if is_hit_se(e.id) {
                held_hit = held_hit.saturating_add(1);
            } else {
                held_cutin = held_cutin.saturating_add(1);
            }
            if !played.hold(frame, e.id) {
                stats.untracked = stats.untracked.saturating_add(1);
            }
            // 残すのは走査の前からあった分だけなのでパンも走査の前の値にする。
            let pan = pre
                .events()
                .find(|(p, _)| p.id == e.id)
                .map_or(e.pan, |(p, _)| p.pan);
            (before, pan)
        } else {
            (c, e.pan)
        };
        if keep > 0 {
            rest.push_slot(SeEvent { id: e.id, pan }, keep);
        }
    }
    if held_hit == 0 && held_cutin == 0 {
        return None;
    }
    stats.hit_waited = stats.hit_waited.saturating_add(held_hit);
    stats.cutin_waited = stats.cutin_waited.saturating_add(held_cutin);
    Some(rest)
}

/// `SeTiming::Live`のとき未確定の生きたtickで鳴らした被弾音を`played`の`held`に覚える。待ち行列は変えない。
/// 後で`sort_resim_se`が確定の回と突き合わせ、鳴ったのに確定では起きなかった被弾音を数えられるようにする。
pub fn note_live_hit(
    played: &mut SePlayed,
    stats: &mut SeStats,
    frame: u32,
    pre: &SeQueue,
    post: &SeQueue,
) {
    if !pre.ok || !post.ok {
        return;
    }
    for (e, c) in post.events() {
        if is_hit_se(e.id) && c > pre.count_of(e.id) {
            if played.hold(frame, e.id) {
                stats.hit_live_sounded = stats.hit_live_sounded.saturating_add(1);
            } else {
                stats.untracked = stats.untracked.saturating_add(1);
            }
        }
    }
}

/// 進め直しのtick`frame`で追加されたSEを、追加し直すものと捨てるものに分ける。`q`は待ち行列を空にする前に読んだもの。`confirmed`は確定の回かどうか。
/// - 前後2フレームのどこかで鳴らしたidは捨てる。鳴らしていないidは`pending`に入れ、鳴らしたものとして覚える
/// - `hold.waits`のidは予測の回では鳴らさず覚えもしない。確定の回で分ける
/// - 確定の回の被弾音とカットインの音は前後2フレームで待たせた（または鳴らした）音があれば突き合わせ済みにする。待たせた音はずれて見つからなくても確定の回の1回だけ鳴る
/// - `hold.hit`が`Live`なら予測の回で初めて起きて`pending`に入った被弾音を`held`にも覚える
pub fn sort_resim_se(
    played: &mut SePlayed,
    pending: &mut SePending,
    stats: &mut SeStats,
    frame: u32,
    q: &SeQueue,
    hold: SeHold,
    confirmed: bool,
) {
    if !q.ok {
        stats.unreadable = stats.unreadable.saturating_add(1);
    }
    pending.top = pending.top.max(frame);
    for (e, _) in q.events() {
        // 確定の回で数えるので予測の回では`resim_ids`にも足さない。
        if hold.waits(e.id) && !confirmed {
            continue;
        }
        stats.resim_ids = stats.resim_ids.saturating_add(1);
        if e.id >= SE_ID_LIMIT {
            stats.untracked = stats.untracked.saturating_add(1);
            continue;
        }
        if confirmed
            && (is_hit_se(e.id) || is_cutin_se(e.id))
            && played.take_held_near(frame, e.id, SE_NEAR)
        {
            if !is_hit_se(e.id) {
                stats.cutin_matched = stats.cutin_matched.saturating_add(1);
            } else if hold.hit == SeTiming::Live {
                stats.hit_live_matched = stats.hit_live_matched.saturating_add(1);
            } else {
                stats.hit_matched = stats.hit_matched.saturating_add(1);
            }
        }
        if played.has_near(frame, e.id, SE_NEAR) {
            stats.suppressed = stats.suppressed.saturating_add(1);
            continue;
        }
        played.add(frame, e.id);
        stats.new_ids = stats.new_ids.saturating_add(1);
        match e.id {
            SE_ID_CUTIN => stats.new_cutin = stats.new_cutin.saturating_add(1),
            SE_ID_CUTIN_SPELL => stats.new_spell = stats.new_spell.saturating_add(1),
            _ => {}
        }
        // `pending`に入った音は後で追加し直して鳴らすので数える。入らなかった音は鳴らないので確定の回と突き合わせる記録にも入れない。
        if !pending.push(e, frame) {
            stats.dropped = stats.dropped.saturating_add(1);
        } else if hold.hit == SeTiming::Live && !confirmed && is_hit_se(e.id) {
            if played.hold(frame, e.id) {
                stats.hit_live_sounded = stats.hit_live_sounded.saturating_add(1);
            } else {
                stats.untracked = stats.untracked.saturating_add(1);
            }
        }
    }
}

/// 進め直しの後に`pending`のSEを起きた順に追加し直す。`restore_full`で出力を戻した後に呼ぶ。
/// `push`はSEを1つ追加する関数。戻り値は追加できたかどうか。
pub fn flush_se(
    pending: &mut SePending,
    stats: &mut SeStats,
    push: &mut dyn FnMut(SeEvent) -> bool,
) {
    for (e, frame) in pending.ev.iter().take(pending.n) {
        if !push(*e) {
            stats.refused = stats.refused.saturating_add(1);
            continue;
        }
        stats.replayed = stats.replayed.saturating_add(1);
        if is_hit_se(e.id) {
            stats.replayed_hit = stats.replayed_hit.saturating_add(1);
        }
        match e.id {
            SE_ID_CUTIN => stats.replayed_cutin = stats.replayed_cutin.saturating_add(1),
            SE_ID_CUTIN_SPELL => stats.replayed_spell = stats.replayed_spell.saturating_add(1),
            _ => {}
        }
        let late = pending.top.saturating_add(1).saturating_sub(*frame);
        stats.late_sum = stats.late_sum.saturating_add(u64::from(late));
        stats.late_max = stats.late_max.max(late);
        if is_cutin_se(e.id) {
            stats.cutin_late_sum = stats.cutin_late_sum.saturating_add(u64::from(late));
            stats.cutin_late_max = stats.cutin_late_max.max(late);
        }
    }
    pending.clear();
}

/// `pending`のSEを鳴らさずに捨てる。出力を元へ戻せず、待ち行列の中身が分からないときに使う。
pub fn drop_pending_se(pending: &mut SePending, stats: &mut SeStats) {
    stats.dropped = stats
        .dropped
        .saturating_add(u32::try_from(pending.n).unwrap_or(u32::MAX));
    pending.clear();
}

/// アドレス`base`からのバイト列が`head`と同じかどうか。
pub fn code_head_matches(base: u32, head: &[u8], read: &mut dyn FnMut(u32) -> Option<u32>) -> bool {
    head.chunks(4).enumerate().all(|(i, want)| {
        let at = base.wrapping_add(i as u32 * 4);
        read(at).is_some_and(|w| w.to_le_bytes().iter().zip(want).all(|(a, b)| a == b))
    })
}

pub fn se_summary_line(s: &SeStats) -> String {
    let mean = if s.replayed == 0 {
        "—".to_string()
    } else {
        format!("{:.2}", s.late_sum as f64 / f64::from(s.replayed))
    };
    let replayed_cutins = s.replayed_cutin.saturating_add(s.replayed_spell);
    let cutin_mean = if replayed_cutins == 0 {
        "—".to_string()
    } else {
        format!(
            "{:.2}",
            s.cutin_late_sum as f64 / f64::from(replayed_cutins)
        )
    };
    let live_phantom = if s.hit_mode == SeTiming::Live {
        format!(
            "。live の被弾音（予測のうちに鳴らした）: 鳴らした {}・うち確定の回で見つかった {}・見つからなかった幻の被弾音（鳴ったのに確定では起きなかった。走り終わりの未確定の分を含む） {}",
            s.hit_live_sounded,
            s.hit_live_matched,
            s.hit_live_sounded.saturating_sub(s.hit_live_matched)
        )
    } else {
        String::new()
    };
    format!(
        "巻き戻し（製品の処理フロー）: SE 生きた tick で積まれた {}（カットイン 0xE {} / スペルカード 0x35 {}）・進め直しの tick で積まれた {}（うち前後 2 フレームのどこにも無く初めて出た {}（カットイン 0xE {} / スペルカード 0x35 {}）・前後 2 フレームの中で抑えた {}・追えない id {}）。遅れて積み直した {}（カットイン 0xE {} / スペルカード 0x35 {}。遅れ N − 出来事のフレーム 平均 {} / 最大 {}）・頭のバイト列が合わず積まなかった {}・捨てた {}・読めなかった {}。鳴ったカットイン（生きた tick ＋ 遅れて積み直した）0xE {} / スペルカード 0x35 {}。カットインの音（0xE・0x35。rollback_cutin_se = {}）: 確定まで待った {}・うち確定の回で見つかった {}・見つからず鳴らさなかった（確定では起きなかった。走り終わりの未確定の分を含む） {}・遅れて積み直したカットインの遅れ 平均 {} / 最大 {}。被弾音（id 4・0x30。rollback_hit_se = {}）: 確定まで待った {}・うち確定の回で見つかった {}・見つからず鳴らさなかった（確定では起きなかった。走り終わりの未確定の分を含む） {}・遅れて積み直した {}{}",
        s.live_ids,
        s.live_cutin,
        s.live_spell,
        s.resim_ids,
        s.new_ids,
        s.new_cutin,
        s.new_spell,
        s.suppressed,
        s.untracked,
        s.replayed,
        s.replayed_cutin,
        s.replayed_spell,
        mean,
        s.late_max,
        s.refused,
        s.dropped,
        s.unreadable,
        s.live_cutin.saturating_add(s.replayed_cutin),
        s.live_spell.saturating_add(s.replayed_spell),
        s.cutin_mode.name(),
        s.cutin_waited,
        s.cutin_matched,
        s.cutin_waited.saturating_sub(s.cutin_matched),
        cutin_mean,
        s.cutin_late_max,
        s.hit_mode.name(),
        s.hit_waited,
        s.hit_matched,
        s.hit_waited.saturating_sub(s.hit_matched),
        s.replayed_hit,
        live_phantom
    )
}

/// rollbackが見る走査の戻り値の分け方。早送り用の`abort_of`と違い、1は普通の更新として扱う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanRet {
    Normal,
    /// 1（3を返したノードで走査が止まった）。
    /// 一時停止の間はGameManager（優先度2）が3を返すので止まっているtickもここに入る。
    /// 入力の地点（優先度0）はその前に走っているので普通のtickとして進め直せる。
    Stopped,
    /// 0か負の値（4か5を返したノードで走査が止まった）。do_frameは`0x430230`を呼び、描画へ進まない。異常として扱い、そのtickは予測に使わない。
    Abnormal,
}

pub fn scan_ret_class(ret: i32) -> ScanRet {
    match ret {
        r if r >= 2 => ScanRet::Normal,
        1 => ScanRet::Stopped,
        _ => ScanRet::Abnormal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abort_values_are_classified() {
        assert_eq!(abort_of(1), Some(ScanAbort::One));
        assert_eq!(abort_of(0), Some(ScanAbort::Zero));
        assert_eq!(abort_of(-1), Some(ScanAbort::Negative));
        assert_eq!(abort_of(i32::MIN), Some(ScanAbort::Negative));
        assert_eq!(abort_of(2), None);
        assert_eq!(abort_of(i32::MAX), None);
    }

    struct FakeMem {
        w: std::collections::HashMap<u32, u32>,
        deny_write: Option<u32>,
        deny_read: Option<u32>,
        writes: u32,
    }

    impl FakeMem {
        fn new() -> Self {
            FakeMem {
                w: std::collections::HashMap::new(),
                deny_write: None,
                deny_read: None,
                writes: 0,
            }
        }
        fn get(&self, a: u32) -> u32 {
            self.w.get(&a).copied().unwrap_or(0)
        }
    }

    impl OutputMem for FakeMem {
        fn read_u32(&mut self, addr: u32) -> Option<u32> {
            assert!(output_addr_allowed(addr), "範囲の外を読んだ: {addr:08X}");
            (self.deny_read != Some(addr)).then(|| self.get(addr))
        }
        fn write_u32(&mut self, addr: u32, v: u32) -> bool {
            assert!(output_addr_allowed(addr), "範囲の外へ書いた: {addr:08X}");
            self.writes += 1;
            if self.deny_write == Some(addr) {
                return false;
            }
            self.w.insert(addr, v);
            true
        }
    }

    fn before() -> FakeMem {
        let mut m = FakeMem::new();
        m.w.insert(ASCII_COUNT, 3);
        let bgm = SOUND_MANAGER + SND_BGM_QUEUE;
        m.w.insert(bgm, 0x11);
        m.w.insert(bgm + 8, 0x22);
        m.w.insert(bgm + SND_BGM_SLOT_BYTES, 0x33);
        m.w.insert(bgm + SND_BGM_SLOT_BYTES * SND_BGM_SLOTS - 4, 0x44);
        for i in 0..SND_SE_SLOTS {
            m.w.insert(SOUND_MANAGER + SND_SE_IDS + i * 4, u32::MAX);
        }
        m.w.insert(SOUND_MANAGER + SND_SE_IDS, 5);
        m.w.insert(SOUND_MANAGER + SND_SE_COUNTS, 1);
        m
    }

    fn dirty(m: &mut FakeMem) {
        for i in 0..SND_SE_SLOTS {
            m.w.insert(SOUND_MANAGER + SND_SE_IDS + i * 4, 3 + i);
            m.w.insert(SOUND_MANAGER + SND_SE_COUNTS + i * 4, 2);
        }
        let bgm = SOUND_MANAGER + SND_BGM_QUEUE;
        m.w.insert(bgm, 0x99);
        m.w.insert(bgm + SND_BGM_SLOT_BYTES * SND_BGM_SLOTS - 4, 0x98);
        m.w.insert(ASCII_COUNT, 40);
    }

    #[test]
    fn full_outputs_return_every_field_to_the_value_before() {
        let mut m = before();
        let mut saved = FullOutputs::EMPTY;
        assert!(capture_full(&mut m, &mut saved));
        let want: Vec<u32> = (0..SND_SE_SLOTS)
            .flat_map(|i| {
                [
                    m.get(SOUND_MANAGER + SND_SE_IDS + i * 4),
                    m.get(SOUND_MANAGER + SND_SE_COUNTS + i * 4),
                ]
            })
            .collect();
        dirty(&mut m);
        let pan = SOUND_MANAGER + 0x680;
        m.w.insert(pan, 0x77);
        m.w.insert(SOUND_MANAGER + 0x408, 0x66);
        m.writes = 0;
        assert!(restore_full(&mut m, &saved));
        let got: Vec<u32> = (0..SND_SE_SLOTS)
            .flat_map(|i| {
                [
                    m.get(SOUND_MANAGER + SND_SE_IDS + i * 4),
                    m.get(SOUND_MANAGER + SND_SE_COUNTS + i * 4),
                ]
            })
            .collect();
        assert_eq!(got, want, "SE の id と回数");
        assert_eq!(
            m.get(SOUND_MANAGER + SND_SE_IDS),
            5,
            "進め直しの前に積まれていた SE"
        );
        let bgm = SOUND_MANAGER + SND_BGM_QUEUE;
        assert_eq!(m.get(bgm), 0x11);
        assert_eq!(m.get(bgm + 8), 0x22);
        assert_eq!(m.get(bgm + SND_BGM_SLOT_BYTES), 0x33);
        assert_eq!(m.get(bgm + SND_BGM_SLOT_BYTES * SND_BGM_SLOTS - 4), 0x44);
        assert_eq!(m.get(ASCII_COUNT), 3);
        assert_eq!((m.get(pan), m.get(SOUND_MANAGER + 0x408)), (0x77, 0x66));
        assert_eq!(m.writes, SND_SE_SLOTS * 2 + BGM_WORDS as u32 + 1);
    }

    #[test]
    fn full_outputs_that_were_not_all_read_are_not_put_back_and_a_failed_write_is_reported() {
        let bgm = SOUND_MANAGER + SND_BGM_QUEUE;
        for bad in [
            SOUND_MANAGER + SND_SE_IDS,
            SOUND_MANAGER + SND_SE_COUNTS + 11 * 4,
            bgm,
            bgm + 4 * 2076,
            ASCII_COUNT,
        ] {
            let mut m = before();
            m.deny_read = Some(bad);
            let mut s = FullOutputs::EMPTY;
            s.valid = true;
            assert!(!capture_full(&mut m, &mut s), "{bad:08X}");
            assert!(!restore_full(&mut m, &s), "{bad:08X}");
            assert_eq!(m.writes, 0, "{bad:08X}");
        }
        let mut saved = FullOutputs::EMPTY;
        assert!(capture_full(&mut before(), &mut saved));
        for bad in [
            SOUND_MANAGER + SND_SE_IDS + 4,
            SOUND_MANAGER + SND_SE_COUNTS,
            bgm + 4 * 2000,
            ASCII_COUNT,
        ] {
            let mut m = before();
            m.deny_write = Some(bad);
            assert!(!restore_full(&mut m, &saved), "{bad:08X}");
        }
    }

    #[test]
    fn scan_returns_are_classified_the_m8_way() {
        assert_eq!(scan_ret_class(2), ScanRet::Normal);
        assert_eq!(scan_ret_class(40), ScanRet::Normal);
        assert_eq!(scan_ret_class(i32::MAX), ScanRet::Normal);
        assert_eq!(scan_ret_class(1), ScanRet::Stopped);
        assert_eq!(scan_ret_class(0), ScanRet::Abnormal);
        assert_eq!(scan_ret_class(-1), ScanRet::Abnormal);
        assert_eq!(scan_ret_class(i32::MIN), ScanRet::Abnormal);
    }

    #[test]
    fn only_the_named_ranges_may_be_touched() {
        for (s, e) in OUTPUT_RANGES {
            assert!(output_addr_allowed(s), "{s:08X}");
            assert!(output_addr_allowed(e - 4), "{e:08X}");
            assert!(!output_addr_allowed(e), "{e:08X} の 1 語先");
            assert!(!output_addr_allowed(s - 4), "{s:08X} の 1 語前");
            assert!(!output_addr_allowed(s + 1), "境界に揃わない");
        }
        assert!(!output_addr_allowed(SOUND_MANAGER + 0x680), "パンの欄");
        assert!(!output_addr_allowed(SOUND_MANAGER + 0x408), "+0x408");
        assert!(!output_addr_allowed(u32::MAX - 3), "32 ビットの端");
        let words: Vec<u32> = OUTPUT_RANGES.iter().map(|&(s, e)| (e - s) / 4).collect();
        assert_eq!(words, [24, 2077, 1]);
    }

    struct SeMem(std::collections::HashMap<u32, u32>);

    impl SeMem {
        fn empty() -> Self {
            let mut m = SeMem(std::collections::HashMap::new());
            for i in 0..SND_SE_SLOTS {
                m.0.insert(SOUND_MANAGER + SND_SE_IDS + i * 4, u32::MAX);
                m.0.insert(SOUND_MANAGER + SND_SE_COUNTS + i * 4, 0);
            }
            m
        }
        fn put(&mut self, slot: u32, id: u32, pans: &[i32]) {
            self.0.insert(SOUND_MANAGER + SND_SE_IDS + slot * 4, id);
            self.0
                .insert(SOUND_MANAGER + SND_SE_COUNTS + slot * 4, pans.len() as u32);
            for (k, p) in pans.iter().enumerate() {
                self.0.insert(
                    SOUND_MANAGER + SND_SE_PANS + slot * SND_SE_PAN_SLOT_BYTES + k as u32 * 4,
                    *p as u32,
                );
            }
        }
    }

    impl OutputMem for SeMem {
        fn read_u32(&mut self, addr: u32) -> Option<u32> {
            assert!(output_addr_readable(addr), "読んでよい範囲の外: {addr:08X}");
            Some(self.0.get(&addr).copied().unwrap_or(0))
        }
        fn write_u32(&mut self, addr: u32, v: u32) -> bool {
            assert!(output_addr_allowed(addr), "書いてよい範囲の外: {addr:08X}");
            self.0.insert(addr, v);
            true
        }
    }

    fn q_of(ids: &[u32]) -> SeQueue {
        let mut q = SeQueue::EMPTY;
        for (i, &id) in ids.iter().enumerate() {
            q.ev[i] = SeEvent { id, pan: 0 };
            q.count[i] = 1;
            q.n += 1;
        }
        q
    }

    impl SeHold {
        const LIVE: SeHold = SeHold {
            hit: SeTiming::Live,
            cutin: SeTiming::Live,
        };
    }

    /// 被弾音だけを待たせる。カットインの音は今までどおり（live）にする。
    fn hit_only(hit: SeTiming) -> SeHold {
        SeHold {
            hit,
            cutin: SeTiming::Live,
        }
    }

    fn cutin_only(cutin: SeTiming) -> SeHold {
        SeHold {
            hit: SeTiming::Live,
            cutin,
        }
    }

    #[test]
    fn the_se_queue_is_read_like_the_game_plays_it_and_cleared() {
        let mut m = SeMem::empty();
        m.put(0, 0x0E, &[-10, 30, 4]); // 平均8
        m.put(1, 0x35, &[7]);
        m.put(3, 0x22, &[1]); // 枠2が空きなので読まない
        let q = read_se_queue(&mut m);
        assert!(q.ok);
        assert_eq!(q.n, 2);
        let got: Vec<(u32, i32, u32)> = q.events().map(|(e, c)| (e.id, e.pan, c)).collect();
        assert_eq!(got, vec![(0x0E, 8, 3), (0x35, 7, 1)]);
        let mut m2 = SeMem::empty();
        m2.put(0, 5, &[-4, -3]);
        assert_eq!(read_se_queue(&mut m2).ev[0].pan, -3);
        let mut m3 = SeMem::empty();
        m3.put(0, 9, &[]);
        let q3 = read_se_queue(&mut m3);
        assert_eq!((q3.n, q3.ev[0].pan), (1, 0));
        m.0.insert(SOUND_MANAGER + 0x408, 0x66);
        let pan0 = SOUND_MANAGER + SND_SE_PANS;
        assert!(clear_se_queue(&mut m));
        assert_eq!(read_se_queue(&mut m).n, 0);
        for i in 0..SND_SE_SLOTS {
            assert_eq!(m.0[&(SOUND_MANAGER + SND_SE_IDS + i * 4)], u32::MAX);
            assert_eq!(m.0[&(SOUND_MANAGER + SND_SE_COUNTS + i * 4)], 0);
        }
        assert_eq!(m.0[&(SOUND_MANAGER + 0x408)], 0x66);
        assert_eq!(m.0[&pan0] as i32, -10, "パンの欄は触らない");
    }

    #[test]
    fn the_pan_area_is_readable_but_not_writable() {
        let (s, e) = OUTPUT_READ_RANGES[0];
        assert_eq!(s, SOUND_MANAGER + 0x680);
        assert_eq!(e - s, 12 * 0x200);
        assert!(output_addr_readable(s) && output_addr_readable(e - 4));
        assert!(!output_addr_readable(e), "終わりの 1 語先");
        assert!(!output_addr_readable(s + 1), "境界に揃わない");
        assert!(!output_addr_readable(SOUND_MANAGER + 0x408), "+0x408");
        assert!(
            !output_addr_allowed(s) && !output_addr_allowed(e - 4),
            "書けてはいけない"
        );
        for (a, _) in OUTPUT_RANGES {
            assert!(output_addr_readable(a));
        }
        assert_eq!(SOUND_MANAGER + SND_SE_COUNTS + SND_SE_SLOTS * 4, s);
    }

    #[test]
    fn the_played_ring_matches_a_two_frame_window_and_forgets_stale_frames() {
        let mut p = SePlayed::EMPTY;
        assert!(p.add(10, 0x35));
        for f in 8..=12 {
            assert!(p.has_near(f, 0x35, SE_NEAR), "{f}");
        }
        for f in [7, 13, 0, 100] {
            assert!(!p.has_near(f, 0x35, SE_NEAR), "{f}");
        }
        assert!(!p.has_near(10, 0x36, SE_NEAR), "別の id");
        assert!(p.has_near(10, 0x35, 0) && !p.has_near(11, 0x35, 0));
        assert!(p.add(42, 0x01));
        assert!(!p.has_near(10, 0x35, 0), "古い記録が残っている");
        assert!(p.has_near(42, 0x01, 0));
        assert!(!p.has_near(10, 0x01, 0));
        let mut p = SePlayed::EMPTY;
        p.add(0, 7);
        assert!(
            p.has_near(0, 7, SE_NEAR) && p.has_near(2, 7, SE_NEAR) && !p.has_near(3, 7, SE_NEAR)
        );
        assert!(!p.add(5, SE_ID_LIMIT));
        assert!(!p.has_near(5, SE_ID_LIMIT, SE_NEAR));
        assert!(p.add(5, SE_ID_LIMIT - 1) && p.has_near(5, SE_ID_LIMIT - 1, 0));
        p.clear();
        assert!(!p.has_near(0, 7, SE_NEAR));
    }

    #[test]
    fn sorting_a_resim_tick_adds_only_new_ids_and_counts_them_by_id() {
        let mut played = SePlayed::EMPTY;
        let mut pending = SePending::EMPTY;
        let mut s = SeStats::default();
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            20,
            &q_of(&[0x0E, 0x35, 0x10]),
            SeHold::LIVE,
            true,
        );
        assert_eq!(
            (s.resim_ids, s.new_ids, s.new_cutin, s.new_spell),
            (3, 3, 1, 1)
        );
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            21,
            &q_of(&[0x0E]),
            SeHold::LIVE,
            true,
        );
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            22,
            &q_of(&[0x0E]),
            SeHold::LIVE,
            true,
        );
        assert_eq!((s.suppressed, s.new_ids), (2, 3));
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            23,
            &q_of(&[0x0E]),
            SeHold::LIVE,
            true,
        );
        assert_eq!((s.suppressed, s.new_ids, s.new_cutin), (2, 4, 2));
        let mut order = Vec::new();
        flush_se(&mut pending, &mut s, &mut |e| {
            order.push(e.id);
            true
        });
        assert_eq!(order, vec![0x0E, 0x35, 0x10, 0x0E]);
        assert_eq!((s.replayed, s.replayed_cutin, s.replayed_spell), (4, 2, 1));
        assert_eq!(s.refused, 0);
        assert_eq!((s.late_max, s.late_sum), (4, 4 + 4 + 4 + 1));
        flush_se(&mut pending, &mut s, &mut |_| {
            panic!("空のはずの列から積んだ")
        });
        let mut pending = SePending::EMPTY;
        let mut s = SeStats::default();
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            90,
            &q_of(&[0x01]),
            SeHold::LIVE,
            true,
        );
        flush_se(&mut pending, &mut s, &mut |_| false);
        assert_eq!((s.refused, s.replayed), (1, 0));
        let mut s = SeStats::default();
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            91,
            &q_of(&[SE_ID_LIMIT]),
            SeHold::LIVE,
            true,
        );
        assert_eq!((s.untracked, s.new_ids), (1, 0));
        assert!(pending.n == 0);
        let mut played = SePlayed::EMPTY;
        let mut pending = SePending::EMPTY;
        let mut s = SeStats::default();
        for i in 0..40u32 {
            sort_resim_se(
                &mut played,
                &mut pending,
                &mut s,
                100 + i * 10,
                &q_of(&[0x0E]),
                SeHold::LIVE,
                true,
            );
        }
        assert_eq!((s.new_ids, s.dropped), (40, 8));
        drop_pending_se(&mut pending, &mut s);
        assert_eq!(s.dropped, 8 + SE_PENDING_CAP as u32);
        assert_eq!(pending.n, 0);
    }

    #[test]
    fn a_predicted_live_hit_the_full_pending_list_refuses_is_not_counted() {
        let mut played = SePlayed::EMPTY;
        let mut pending = SePending::EMPTY;
        let mut s = SeStats::default();
        for i in 0..SE_PENDING_CAP as u32 {
            assert!(pending.push(SeEvent { id: 0x0E, pan: 0 }, 100 + i * 10));
        }
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            200,
            &q_of(&[SE_ID_HIT]),
            SeHold::LIVE,
            false,
        );
        assert_eq!(
            (s.dropped, s.hit_live_sounded, s.untracked),
            (1, 0, 0),
            "積めなかった被弾音を数えた: {s:?}"
        );
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            200,
            &q_of(&[SE_ID_HIT]),
            SeHold::LIVE,
            true,
        );
        assert_eq!(s.hit_live_matched, 0, "積めなかった分に対応が付いた: {s:?}");
        let mut played = SePlayed::EMPTY;
        let mut pending = SePending::EMPTY;
        let mut s = SeStats::default();
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            200,
            &q_of(&[SE_ID_HIT]),
            SeHold::LIVE,
            false,
        );
        assert_eq!((s.dropped, s.hit_live_sounded), (0, 1), "{s:?}");
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            200,
            &q_of(&[SE_ID_HIT]),
            SeHold::LIVE,
            true,
        );
        assert_eq!((s.hit_live_matched, s.hit_live_sounded), (1, 1), "{s:?}");
    }

    #[test]
    fn live_se_counts_only_what_the_scan_added() {
        let mut played = SePlayed::EMPTY;
        let mut s = SeStats::default();
        note_live_se(&mut played, &mut s, 30, &q_of(&[7]), &q_of(&[7]));
        assert_eq!(s.live_ids, 0);
        assert!(!played.has_near(30, 7, 0));
        let mut post = q_of(&[7, 9]);
        post.count[0] = 2;
        note_live_se(&mut played, &mut s, 31, &q_of(&[7]), &post);
        assert_eq!(s.live_ids, 2);
        assert!(played.has_near(31, 7, 0) && played.has_near(31, 9, 0));
        let mut pre = q_of(&[7]);
        pre.ok = false;
        note_live_se(&mut played, &mut s, 40, &pre, &q_of(&[7]));
        assert_eq!(s.live_ids, 3);
        let mut s2 = SeStats::default();
        let mut p2 = SePlayed::EMPTY;
        note_live_se(
            &mut p2,
            &mut s2,
            3,
            &SeQueue::EMPTY,
            &q_of(&[SE_ID_CUTIN, SE_ID_CUTIN_SPELL, 0x10]),
        );
        assert_eq!((s2.live_ids, s2.live_cutin, s2.live_spell), (3, 1, 1));
        let mut post = q_of(&[4]);
        post.ok = false;
        note_live_se(&mut played, &mut s, 50, &SeQueue::EMPTY, &post);
        assert_eq!((s.unreadable, s.live_ids), (1, 4));
    }

    #[test]
    fn the_code_head_check_refuses_a_single_different_byte() {
        use crate::th09_addr::{SE_PUSH_FN, SE_PUSH_HEAD};
        let mem_of = |code: &[u8]| {
            let code = code.to_vec();
            move |a: u32| -> Option<u32> {
                let i = a.checked_sub(SE_PUSH_FN)? as usize;
                (i < code.len()).then(|| {
                    let mut w = [0u8; 4];
                    for (k, b) in w.iter_mut().enumerate() {
                        *b = code.get(i + k).copied().unwrap_or(0xCC);
                    }
                    u32::from_le_bytes(w)
                })
            }
        };
        let mut ok = mem_of(&SE_PUSH_HEAD);
        assert!(code_head_matches(SE_PUSH_FN, &SE_PUSH_HEAD, &mut ok));
        for i in 0..SE_PUSH_HEAD.len() {
            let mut bad = SE_PUSH_HEAD;
            bad[i] ^= 0x01;
            let mut r = mem_of(&bad);
            assert!(
                !code_head_matches(SE_PUSH_FN, &SE_PUSH_HEAD, &mut r),
                "{i} バイト目が違うのに合うと言った"
            );
        }
        let mut short = mem_of(&SE_PUSH_HEAD[..8]);
        assert!(!code_head_matches(SE_PUSH_FN, &SE_PUSH_HEAD, &mut short));
        assert_eq!(SE_PUSH_HEAD.len(), 25);
        assert_eq!(SE_PUSH_HEAD[0], 0x55, "push %ebp");
    }

    #[test]
    fn the_se_summary_names_every_count() {
        let l = se_summary_line(&SeStats::default());
        assert!(
            l.contains("遅れ N − 出来事のフレーム 平均 — / 最大 0"),
            "{l}"
        );
        assert!(
            l.contains("遅れて積み直したカットインの遅れ 平均 — / 最大 0"),
            "{l}"
        );
        let s = SeStats {
            live_ids: 11,
            live_cutin: 8,
            live_spell: 3,
            resim_ids: 22,
            new_ids: 5,
            new_cutin: 2,
            new_spell: 1,
            suppressed: 15,
            replayed: 4,
            replayed_cutin: 2,
            replayed_spell: 1,
            late_sum: 12,
            late_max: 6,
            refused: 1,
            dropped: 3,
            unreadable: 7,
            untracked: 9,
            hit_mode: SeTiming::Confirmed,
            cutin_mode: SeTiming::Live,
            cutin_waited: 4,
            cutin_matched: 1,
            cutin_late_sum: 7,
            cutin_late_max: 5,
            hit_waited: 8,
            hit_matched: 5,
            replayed_hit: 6,
            hit_live_sounded: 3,
            hit_live_matched: 2,
        };
        let l = se_summary_line(&s);
        for want in [
            "生きた tick で積まれた 11（カットイン 0xE 8 / スペルカード 0x35 3）",
            "鳴ったカットイン（生きた tick ＋ 遅れて積み直した）0xE 10 / スペルカード 0x35 4",
            "進め直しの tick で積まれた 22",
            "初めて出た 5（カットイン 0xE 2 / スペルカード 0x35 1）",
            "抑えた 15",
            "追えない id 9",
            "遅れて積み直した 4（カットイン 0xE 2 / スペルカード 0x35 1。遅れ N − 出来事のフレーム 平均 3.00 / 最大 6）",
            "積まなかった 1",
            "捨てた 3",
            "読めなかった 7",
            "カットインの音（0xE・0x35。rollback_cutin_se = live）: 確定まで待った 4・うち確定の回で見つかった 1・見つからず鳴らさなかった（確定では起きなかった。走り終わりの未確定の分を含む） 3・遅れて積み直したカットインの遅れ 平均 2.33 / 最大 5。被弾音（",
            "被弾音（id 4・0x30。rollback_hit_se = confirmed）: 確定まで待った 8・うち確定の回で見つかった 5・見つからず鳴らさなかった（確定では起きなかった。走り終わりの未確定の分を含む） 3・遅れて積み直した 6",
        ] {
            assert!(l.contains(want), "{want} が無い: {l}");
        }
        assert!(
            l.ends_with("遅れて積み直した 6"),
            "confirmed の行の末尾が変わった: {l}"
        );
        let live = SeStats {
            hit_mode: SeTiming::Live,
            ..s
        };
        let l = se_summary_line(&live);
        assert!(
            l.ends_with("鳴らした 3・うち確定の回で見つかった 2・見つからなかった幻の被弾音（鳴ったのに確定では起きなかった。走り終わりの未確定の分を含む） 1"),
            "{l}"
        );
    }

    #[test]
    fn the_hit_se_ids_and_the_ini_spellings_are_exact() {
        for id in 0..SE_ID_LIMIT {
            assert_eq!(is_hit_se(id), id == 4 || id == 0x30, "{id:#X}");
        }
        assert_eq!(SeTiming::default(), SeTiming::Confirmed);
        assert_eq!(SeTiming::parse("k", "confirmed"), Ok(SeTiming::Confirmed));
        assert_eq!(SeTiming::parse("k", "live"), Ok(SeTiming::Live));
        for bad in ["", "Live", "CONFIRMED", "on", "0", "confirmed "] {
            let e = SeTiming::parse("rollback_cutin_se", bad).unwrap_err();
            assert!(e.starts_with("rollback_cutin_se の値"), "{bad:?}: {e}");
        }
        assert_eq!(SeTiming::Confirmed.name(), "confirmed");
        assert_eq!(SeTiming::Live.name(), "live");
    }

    #[test]
    fn the_held_ring_takes_the_nearest_within_two_frames_and_is_separate_from_sounded() {
        let mut p = SePlayed::EMPTY;
        assert!(p.hold(10, 4) && p.hold(12, 4));
        assert!(!p.has_near(10, 4, 0), "待たせただけで鳴った記録に入った");
        assert!(!p.take_held_near(15, 4, SE_NEAR), "5 フレーム離れて消えた");
        assert!(!p.take_held_near(10, 0x30, SE_NEAR), "別の id が消えた");
        assert!(p.take_held_near(11, 4, SE_NEAR));
        assert!(p.take_held_near(11, 4, SE_NEAR));
        assert!(!p.take_held_near(11, 4, SE_NEAR), "3 つ目が消えた");
        for (f, ok) in [(8, true), (12, true), (7, false), (13, false)] {
            let mut p = SePlayed::EMPTY;
            p.hold(10, 4);
            assert_eq!(p.take_held_near(f, 4, SE_NEAR), ok, "{f}");
        }
        let mut p = SePlayed::EMPTY;
        p.hold(10, 4);
        p.hold(13, 4);
        assert!(p.take_held_near(12, 4, SE_NEAR));
        assert!(!p.take_held_near(13, 4, 0), "近い方が残った");
        assert!(p.take_held_near(10, 4, 0), "遠い方が消えた");
        let mut p = SePlayed::EMPTY;
        p.hold(10, 4);
        p.clear();
        assert!(!p.take_held_near(10, 4, SE_NEAR));
        assert!(!p.hold(1, SE_ID_LIMIT), "追えない id を足せた");
    }

    #[test]
    fn a_hit_queued_twice_in_one_tick_leaves_nothing_unmatched() {
        let mut played = SePlayed::EMPTY;
        let mut pending = SePending::EMPTY;
        let mut s = SeStats::default();
        let mut post = q_of(&[SE_ID_HIT]);
        post.count[0] = 2;
        let hold = hit_only(SeTiming::Confirmed);
        let rest = hold_se(&mut played, &mut s, 50, &SeQueue::EMPTY, &post, hold).expect("抜く");
        assert_eq!(rest.n, 0, "待たせた音が待ち行列に残った");
        sort_resim_se(&mut played, &mut pending, &mut s, 50, &post, hold, true);
        assert_eq!((s.hit_waited, s.hit_matched), (1, 1), "{s:?}");
        let l = se_summary_line(&s);
        assert!(
            l.contains("確定まで待った 1・うち確定の回で見つかった 1・見つからず鳴らさなかった（確定では起きなかった。走り終わりの未確定の分を含む） 0・"),
            "{l}"
        );
    }

    #[test]
    fn holding_hits_subtracts_only_what_the_scan_added() {
        let mut played = SePlayed::EMPTY;
        let mut s = SeStats::default();
        let mut pre = q_of(&[7, 4]);
        pre.ev[0].pan = -5;
        pre.ev[1].pan = 33;
        let mut post = q_of(&[7, 4, SE_ID_LAST_LIFE, SE_ID_CUTIN]);
        post.ev[0].pan = -5;
        post.ev[1].pan = 11;
        post.count[1] = 3;
        let a0 = crate::test_alloc::count();
        let rest = hold_se(
            &mut played,
            &mut s,
            50,
            &pre,
            &post,
            hit_only(SeTiming::Confirmed),
        )
        .expect("抜く");
        assert_eq!(crate::test_alloc::count(), a0, "被弾音を抜く関数が確保した");
        let got: Vec<(u32, i32, u32)> = rest.events().map(|(e, c)| (e.id, e.pan, c)).collect();
        assert_eq!(
            got,
            vec![(7, -5, 1), (4, 33, 1), (SE_ID_CUTIN, 0, 1)],
            "前からあった分とほかの SE だけが残る"
        );
        assert_eq!(s.hit_waited, 2, "idごとに1（4は2回分でも1）");
        assert!(!played.has_near(50, 4, 0) && !played.has_near(50, 0x30, 0));
        assert!(played.take_held_near(50, 4, 0) && played.take_held_near(50, 0x30, 0));
        let mut fresh = SePlayed::EMPTY;
        for (pre, post) in [
            (q_of(&[7]), q_of(&[7, SE_ID_CUTIN])),
            (q_of(&[4]), q_of(&[4])),
            (SeQueue::EMPTY, SeQueue::EMPTY),
        ] {
            let mut s = SeStats::default();
            assert!(
                hold_se(
                    &mut fresh,
                    &mut s,
                    1,
                    &pre,
                    &post,
                    hit_only(SeTiming::Confirmed)
                )
                .is_none()
            );
            assert_eq!(s, SeStats::default());
        }
        let mut bad = q_of(&[4]);
        bad.ok = false;
        let mut s = SeStats::default();
        assert!(
            hold_se(
                &mut fresh,
                &mut s,
                1,
                &SeQueue::EMPTY,
                &bad,
                hit_only(SeTiming::Confirmed)
            )
            .is_none()
        );
        assert!(
            hold_se(
                &mut fresh,
                &mut s,
                1,
                &bad,
                &q_of(&[4]),
                hit_only(SeTiming::Confirmed)
            )
            .is_none()
        );
        assert_eq!(s.hit_waited, 0);
    }

    #[test]
    fn noting_a_live_hit_counts_only_what_the_scan_added() {
        let mut played = SePlayed::EMPTY;
        let mut s = SeStats::default();
        let pre = q_of(&[7, 4]);
        let post = q_of(&[7, 4, SE_ID_LAST_LIFE, SE_ID_CUTIN]);
        let a0 = crate::test_alloc::count();
        note_live_hit(&mut played, &mut s, 50, &pre, &post);
        assert_eq!(crate::test_alloc::count(), a0, "確保した");
        assert_eq!(s.hit_live_sounded, 1, "0x30 だけが走査の増やした被弾音");
        assert!(
            !played.has_near(50, SE_ID_LAST_LIFE, 0),
            "鳴った記録に足した"
        );
        assert!(played.take_held_near(50, SE_ID_LAST_LIFE, 0));
        assert!(!played.take_held_near(50, 4, 0), "前からあった 4 を覚えた");
        assert_eq!(s.hit_waited, 0, "confirmed 側の数に入った");
        let mut bad = q_of(&[4]);
        bad.ok = false;
        let mut s = SeStats::default();
        note_live_hit(&mut played, &mut s, 51, &SeQueue::EMPTY, &bad);
        note_live_hit(&mut played, &mut s, 51, &bad, &q_of(&[4]));
        assert_eq!(s, SeStats::default());
    }

    #[test]
    fn sorting_waits_only_for_hit_ids_in_predicted_resim_ticks() {
        let mut played = SePlayed::EMPTY;
        let mut pending = SePending::EMPTY;
        let mut s = SeStats::default();
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            20,
            &q_of(&[SE_ID_HIT, SE_ID_LAST_LIFE, SE_ID_CUTIN, 0x10]),
            hit_only(SeTiming::Confirmed),
            false,
        );
        assert_eq!((s.resim_ids, s.new_ids, s.suppressed), (2, 2, 0));
        assert_eq!(pending.n, 2);
        assert!(!played.has_near(20, SE_ID_HIT, SE_NEAR), "記録に足した");
        assert!(played.hold(22, SE_ID_HIT));
        let q = q_of(&[SE_ID_HIT]);
        let a0 = crate::test_alloc::count();
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            20,
            &q,
            hit_only(SeTiming::Confirmed),
            true,
        );
        assert_eq!(crate::test_alloc::count(), a0, "仕分けが確保した");
        assert_eq!((s.hit_matched, s.new_ids, s.resim_ids), (1, 3, 3));
        assert_eq!(pending.n, 3);
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            21,
            &q_of(&[SE_ID_HIT]),
            hit_only(SeTiming::Confirmed),
            true,
        );
        assert_eq!((s.hit_matched, s.suppressed, s.new_ids), (1, 1, 3));
        let mut played = SePlayed::EMPTY;
        let mut pending = SePending::EMPTY;
        let mut s = SeStats::default();
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            20,
            &q_of(&[SE_ID_HIT]),
            SeHold::LIVE,
            false,
        );
        assert_eq!((s.new_ids, s.hit_matched, pending.n), (1, 0, 1));
        let mut order = Vec::new();
        flush_se(&mut pending, &mut s, &mut |e| {
            order.push(e.id);
            true
        });
        assert_eq!((order, s.replayed, s.replayed_hit), (vec![SE_ID_HIT], 1, 1));
    }

    #[test]
    fn the_cutin_ids_and_the_two_timings_pick_the_waiting_ids_independently() {
        for id in 0..SE_ID_LIMIT {
            assert_eq!(is_cutin_se(id), id == 0x0E || id == 0x35, "{id:#X}");
        }
        assert_eq!(SeHold::default().hit, SeTiming::Confirmed);
        assert_eq!(SeHold::default().cutin, SeTiming::Confirmed);
        for hit in [SeTiming::Confirmed, SeTiming::Live] {
            for cutin in [SeTiming::Confirmed, SeTiming::Live] {
                let h = SeHold { hit, cutin };
                for id in 0..SE_ID_LIMIT {
                    let want = (is_hit_se(id) && hit == SeTiming::Confirmed)
                        || (is_cutin_se(id) && cutin == SeTiming::Confirmed);
                    assert_eq!(h.waits(id), want, "{h:?} {id:#X}");
                }
                assert_eq!(
                    h.any_waits(),
                    hit == SeTiming::Confirmed || cutin == SeTiming::Confirmed
                );
            }
        }
        assert!(!SeHold::LIVE.any_waits());
    }

    #[test]
    fn holding_cutins_leaves_hits_and_the_other_se_and_counts_apart() {
        let mut played = SePlayed::EMPTY;
        let mut s = SeStats::default();
        let mut pre = q_of(&[7, SE_ID_CUTIN]);
        pre.ev[0].pan = -5;
        pre.ev[1].pan = 33;
        let mut post = q_of(&[
            7,
            SE_ID_CUTIN,
            SE_ID_HIT,
            SE_ID_CUTIN_SPELL,
            SE_ID_LAST_LIFE,
        ]);
        post.ev[0].pan = -5;
        post.count[1] = 3;
        post.ev[2].pan = 9;
        let a0 = crate::test_alloc::count();
        let rest = hold_se(
            &mut played,
            &mut s,
            50,
            &pre,
            &post,
            cutin_only(SeTiming::Confirmed),
        )
        .expect("抜く");
        assert_eq!(crate::test_alloc::count(), a0, "音を抜く関数が確保した");
        let got: Vec<(u32, i32, u32)> = rest.events().map(|(e, c)| (e.id, e.pan, c)).collect();
        assert_eq!(
            got,
            vec![
                (7, -5, 1),
                (SE_ID_CUTIN, 33, 1),
                (SE_ID_HIT, 9, 1),
                (SE_ID_LAST_LIFE, 0, 1)
            ],
            "前からあったカットイン・被弾音・ほかの SE が残る"
        );
        assert_eq!(
            (s.cutin_waited, s.hit_waited),
            (2, 0),
            "カットインは枠（id × tick）ごとに 1: 0xE が 2 回でも 1"
        );
        assert!(!played.has_near(50, SE_ID_CUTIN, 0) && !played.has_near(50, SE_ID_CUTIN_SPELL, 0));
        assert!(
            played.take_held_near(50, SE_ID_CUTIN, 0)
                && played.take_held_near(50, SE_ID_CUTIN_SPELL, 0)
        );
        assert!(!played.take_held_near(50, SE_ID_HIT, 0), "被弾音を待たせた");
        let mut fresh = SePlayed::EMPTY;
        let mut s = SeStats::default();
        let rest = hold_se(
            &mut fresh,
            &mut s,
            50,
            &pre,
            &post,
            hit_only(SeTiming::Confirmed),
        )
        .expect("抜く");
        assert_eq!((s.cutin_waited, s.hit_waited), (0, 2));
        assert!(rest.events().any(|(e, c)| e.id == SE_ID_CUTIN && c == 3));
        let mut fresh = SePlayed::EMPTY;
        let mut s = SeStats::default();
        assert!(hold_se(&mut fresh, &mut s, 1, &pre, &post, SeHold::LIVE).is_none());
        let (same, same_post) = (q_of(&[SE_ID_CUTIN]), q_of(&[SE_ID_CUTIN]));
        assert!(
            hold_se(&mut fresh, &mut s, 1, &same, &same_post, SeHold::default()).is_none(),
            "走査が足していない"
        );
        assert_eq!(s, SeStats::default());
    }

    #[test]
    fn flushing_adds_the_lateness_of_the_replayed_cutins_apart_from_the_others() {
        let mut played = SePlayed::EMPTY;
        let mut pending = SePending::EMPTY;
        let mut s = SeStats::default();
        for (frame, id) in [
            (20, SE_ID_CUTIN),
            (21, SE_ID_HIT),
            (22, 0x10),
            (23, SE_ID_CUTIN_SPELL),
        ] {
            sort_resim_se(
                &mut played,
                &mut pending,
                &mut s,
                frame,
                &q_of(&[id]),
                SeHold::LIVE,
                true,
            );
        }
        flush_se(&mut pending, &mut s, &mut |_| true);
        assert_eq!(
            (s.cutin_late_sum, s.cutin_late_max),
            (4 + 1, 4),
            "0xE は 20 → 24 で 4、0x35 は 1: {s:?}"
        );
        assert_eq!((s.late_sum, s.late_max), (4 + 3 + 2 + 1, 4), "{s:?}");
        let mut pending = SePending::EMPTY;
        let mut s = SeStats::default();
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            90,
            &q_of(&[SE_ID_CUTIN]),
            SeHold::LIVE,
            true,
        );
        flush_se(&mut pending, &mut s, &mut |_| false);
        assert_eq!(
            (s.cutin_late_sum, s.cutin_late_max, s.refused),
            (0, 0, 1),
            "断られた分の遅れを足した"
        );
    }

    #[test]
    fn sorting_waits_for_cutins_in_predicted_resim_ticks_when_they_wait() {
        let q = q_of(&[SE_ID_CUTIN, SE_ID_CUTIN_SPELL, SE_ID_HIT, 0x10]);
        let mut played = SePlayed::EMPTY;
        let mut pending = SePending::EMPTY;
        let mut s = SeStats::default();
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            20,
            &q,
            cutin_only(SeTiming::Confirmed),
            false,
        );
        assert_eq!((s.resim_ids, s.new_ids, pending.n), (2, 2, 2), "{s:?}");
        assert!(!played.has_near(20, SE_ID_CUTIN, SE_NEAR), "記録に足した");
        assert!(played.hold(22, SE_ID_CUTIN));
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            20,
            &q_of(&[SE_ID_CUTIN]),
            cutin_only(SeTiming::Confirmed),
            true,
        );
        assert_eq!(
            (
                s.cutin_matched,
                s.hit_matched,
                s.hit_live_matched,
                pending.n
            ),
            (1, 0, 0, 3),
            "{s:?}"
        );
        let mut played = SePlayed::EMPTY;
        let mut pending = SePending::EMPTY;
        let mut s = SeStats::default();
        sort_resim_se(
            &mut played,
            &mut pending,
            &mut s,
            20,
            &q,
            cutin_only(SeTiming::Live),
            false,
        );
        assert_eq!((s.new_ids, s.new_cutin, s.new_spell), (4, 1, 1), "{s:?}");
        assert_eq!(pending.n, 4, "live は予測の回でも積む");
        let mut order = Vec::new();
        flush_se(&mut pending, &mut s, &mut |e| {
            order.push(e.id);
            true
        });
        assert_eq!(order, vec![SE_ID_CUTIN, SE_ID_CUTIN_SPELL, SE_ID_HIT, 0x10]);
    }
}
