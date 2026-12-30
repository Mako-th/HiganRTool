//! 観戦者が受けた記録を受信スレッドからゲームのスレッドへ渡すリング。接続の状態と集計もアトミック変数で渡す。
//!
//! - 書くのは観戦者の受け取り（`recv.rs`）だけ。受信スレッドは2本あるが、ロックを取れた方だけが動かす。読むのはゲームのスレッドだけ
//! - 書く側は枠を`Relaxed`で書いてから書いた数を`Release`で進める。読む側は書いた数を`Acquire`で読んでから枠を読む（`spectate_ring`と同じ）
//! - 読む側は確保・ロック待ち・パニックしうる添字を使わない。確保は作るときの1回だけで観戦者のセッションを作るスレッドがする
//!
//! 1枠は10ワード:
//! - 0〜8: 記録（`spectate_ring::pack`の詰め方）。ワード0のbit 9は`FLAG_JUMP`、bit 10は`FLAG_TIMELESS`
//! - 9: 記録が使えるようになった時刻（µsの下位32 bit）。使うまでの時間を測るのに使う
#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use higanr_core::rtt_probe::elapsed;
use higanr_core::spectate::{AsmCounts, TreeCounts, WatcherCounts};
use higanr_core::wire::{ByeReason, Record};

use crate::net_ring::{ADDR_WORDS, decode_addr, encode_addr};
use crate::spectate_ring::{WORDS as REC_WORDS, pack, unpack};

/// 枠の数。約1時間ぶんで約8.8 MB（1枠40 B）。
/// 記録は1秒に約62。選択かマッチの1 tickに1つで約60、マッチの間は対戦の状態と照合が約1秒ごとに1つずつ加わる。
pub const FEED_LEN: usize = 220_000;
const CELL_WORDS: usize = REC_WORDS + 1;
const T_WORD: usize = REC_WORDS;
/// ワード0のbit 9。記録の番号が飛んだ（`reset`）後の最初の記録に付ける。
const FLAG_JUMP: u32 = 1 << 9;
/// ワード0のbit 10。再生に1 tickを使わない記録（名前・対戦の状態・照合。`Record::takes_time`）に付ける。読む側が`timed_read`に数えないために見る。
const FLAG_TIMELESS: u32 = 1 << 10;
const WC_LEN: usize = 14;
const AC_LEN: usize = 4;
const TREE_LEN: usize = 12;
const SIDE_LEN: usize = 12;
/// 受信スレッドの側で数える4つ: 照合のずれで元のホストへ戻らなかった数・UPnPの結果・知らせのJOINを送った数・送らなかった数。
const OWN_LEN: usize = 4;
/// 中継の集計のワード数。並びは`relay_words`。最初の7つは設定・作れなかった回数・epoch・親が元のホストか・直接だけか・断られたか・配信側があるか。
pub(crate) const RELAY_LEN: usize = 7 + TREE_LEN + SIDE_LEN + OWN_LEN;
/// u64のワードに値が入っているかどうかのビット。値は下位32 bit。0のワードと「値が0」を区別する。
const SOME: u64 = 1 << 32;
/// `WatchFeed::mismatch`のビット。そのマッチでゲームのポーズが崩れていたかどうか。
const MISMATCH_BROKEN: u64 = 1 << 33;

/// 中継の配信側の数。`SpectateHost::counts`のうち中継に関わるもの。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RelaySideCounts {
    /// 今の子の数。受け入れてJOINを待っている子は含まない。
    pub children: u64,
    pub pushed: u64,
    pub relay_jumps: u64,
    pub joined: u64,
    pub left: u64,
    pub silenced: u64,
    pub not_admitted: u64,
    pub packets_sent: u64,
    pub records_sent: u64,
    pub resends: u64,
    pub rehomes_sent: u64,
    /// 受け入れる子の候補へ送った穴あけ用パケットの数。
    pub punches_sent: u64,
}

/// 観戦者のUPnPの結果。割り当てるのは中継の配信側を持つ観戦者だけ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WatchUpnp {
    /// 頼んでいない。中継しない・ルームから観戦していない・scopeがinternetでない・iniの`upnp = off`・自分のIPv4がLANのアドレスでない、のどれか。
    #[default]
    NotAsked,
    /// 頼んで結果を待っている。
    Waiting,
    /// 割り当てて外側のアドレスを自分の候補に足した。
    Mapped,
    /// ルーターの外側のアドレスがSTUNで見えたアドレスと違う（二重NATの見込み）。割り当ては取り下げた。
    Behind,
    /// 外側のアドレスを比べられない。割り当ては取り下げた。
    Unchecked,
    /// 割り当てたが、自分の候補に空きがない。割り当ては取り下げた。
    NoRoom,
    /// 割り当てられなかった。ルーターが応じない・断られた・通信の誤り。
    Failed,
    /// 割り当てたが、中継の配信側を作れないまま接続した。割り当ては取り下げた。
    NoRelay,
}

impl WatchUpnp {
    fn code(self) -> u64 {
        match self {
            WatchUpnp::NotAsked => 0,
            WatchUpnp::Waiting => 1,
            WatchUpnp::Mapped => 2,
            WatchUpnp::Behind => 3,
            WatchUpnp::Unchecked => 4,
            WatchUpnp::NoRoom => 5,
            WatchUpnp::Failed => 6,
            WatchUpnp::NoRelay => 7,
        }
    }

    fn of(code: u64) -> WatchUpnp {
        match code {
            1 => WatchUpnp::Waiting,
            2 => WatchUpnp::Mapped,
            3 => WatchUpnp::Behind,
            4 => WatchUpnp::Unchecked,
            5 => WatchUpnp::NoRoom,
            6 => WatchUpnp::Failed,
            7 => WatchUpnp::NoRelay,
            _ => WatchUpnp::NotAsked,
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            WatchUpnp::NotAsked => "未実行",
            WatchUpnp::Waiting => "結果待ち",
            WatchUpnp::Mapped => "割り当て済み（候補に追加）",
            WatchUpnp::Behind => "外側のアドレスが STUN と不一致（取り下げ）",
            WatchUpnp::Unchecked => "外側のアドレスの突き合わせ不能（取り下げ）",
            WatchUpnp::NoRoom => "候補の空きなし（取り下げ）",
            WatchUpnp::Failed => "割り当て不能",
            WatchUpnp::NoRelay => "中継の配信側なし（取り下げ）",
        }
    }
}

/// 観戦者の中継の集計（本ログ用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RelayCounts {
    /// 中継する設定かどうか（iniの`[spectate] relay = 1`）。
    pub enabled: bool,
    /// 中継する設定なのに鍵の種を作れないかリングを確保できなくて中継しなかった回数。
    pub failed: u64,
    /// 親を替えるたびに1進む番号。
    pub epoch: u64,
    pub parent_is_home: bool,
    pub direct_only: bool,
    /// 一度接続した後に元のホストに満員で断られたかどうか。
    pub refused: bool,
    pub tree: TreeCounts,
    /// 子の観戦者へ記録を配信する側の数。持っていなければ`None`。
    pub side: Option<RelaySideCounts>,
    /// 照合がずれたときに親が中継役なのに元のホストへ戻らなかった数。ずれた記録を前の親が運んだか、そのマッチでポーズが崩れていたとき。
    pub mismatch_stays: u64,
    pub upnp: WatchUpnp,
    /// 接続した後に候補かネットワーク種別のフラグの変化を元のホストへ知らせたJOINの数。
    pub announces_sent: u64,
    /// 知らせを送らなかった回数。中継役になった後・親が中継役・元のホストのアドレスがない、のどれか。
    pub announces_skipped: u64,
}

pub(crate) fn relay_words(c: &RelayCounts) -> [u64; RELAY_LEN] {
    let TreeCounts {
        intros_taken,
        intros_ignored,
        admits_taken,
        admits_ignored,
        control_dropped,
        rehomes,
        unreached,
        parent_silent,
        measures_taken,
        measures_ignored,
        pairs_sent,
        mismatch_returns,
    } = c.tree;
    let RelaySideCounts {
        children,
        pushed,
        relay_jumps,
        joined,
        left,
        silenced,
        not_admitted,
        packets_sent,
        records_sent,
        resends,
        rehomes_sent,
        punches_sent,
    } = c.side.unwrap_or_default();
    [
        u64::from(c.enabled),
        c.failed,
        c.epoch,
        u64::from(c.parent_is_home),
        u64::from(c.direct_only),
        u64::from(c.refused),
        u64::from(c.side.is_some()),
        intros_taken,
        intros_ignored,
        admits_taken,
        admits_ignored,
        control_dropped,
        rehomes,
        unreached,
        parent_silent,
        measures_taken,
        measures_ignored,
        pairs_sent,
        mismatch_returns,
        children,
        pushed,
        relay_jumps,
        joined,
        left,
        silenced,
        not_admitted,
        packets_sent,
        records_sent,
        resends,
        rehomes_sent,
        punches_sent,
        c.mismatch_stays,
        c.upnp.code(),
        c.announces_sent,
        c.announces_skipped,
    ]
}

/// `relay_words`のワードを元に戻す。並びは`relay_words`に合わせる。
pub(crate) fn relay_counts_of(w: [u64; RELAY_LEN]) -> RelayCounts {
    let [
        enabled,
        failed,
        epoch,
        parent_is_home,
        direct_only,
        refused,
        has_side,
        intros_taken,
        intros_ignored,
        admits_taken,
        admits_ignored,
        control_dropped,
        rehomes,
        unreached,
        parent_silent,
        measures_taken,
        measures_ignored,
        pairs_sent,
        mismatch_returns,
        children,
        pushed,
        relay_jumps,
        joined,
        left,
        silenced,
        not_admitted,
        packets_sent,
        records_sent,
        resends,
        rehomes_sent,
        punches_sent,
        mismatch_stays,
        upnp,
        announces_sent,
        announces_skipped,
    ] = w;
    RelayCounts {
        enabled: enabled != 0,
        failed,
        epoch,
        parent_is_home: parent_is_home != 0,
        direct_only: direct_only != 0,
        refused: refused != 0,
        tree: TreeCounts {
            intros_taken,
            intros_ignored,
            admits_taken,
            admits_ignored,
            control_dropped,
            rehomes,
            unreached,
            parent_silent,
            measures_taken,
            measures_ignored,
            pairs_sent,
            mismatch_returns,
        },
        side: (has_side != 0).then_some(RelaySideCounts {
            children,
            pushed,
            relay_jumps,
            joined,
            left,
            silenced,
            not_admitted,
            packets_sent,
            records_sent,
            resends,
            rehomes_sent,
            punches_sent,
        }),
        mismatch_stays,
        upnp: WatchUpnp::of(upnp),
        announces_sent,
        announces_skipped,
    }
}

/// リングから読んだ記録。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub rec: Record,
    /// 使えるようになった時刻（µsの下位32 bit）。
    pub t_us: u32,
    /// 記録の番号が飛んだ後の最初の記録かどうか。
    pub jump: bool,
}

pub struct WatchFeed {
    cells: Box<[[AtomicU32; CELL_WORDS]]>,
    written: AtomicU32,
    read: AtomicU32,
    /// `written` / `read`のうち、再生に1 tickを使う記録だけの数。書く側と読む側がそれぞれ数える。
    /// 溜まった数と1表示に届いた数はこちらで数える。名前・対戦の状態・照合を入れると実際の遅れより多く見える。
    timed_written: AtomicU32,
    timed_read: AtomicU32,
    /// 記録に戻せなかった枠の数。起きないはず。
    bad: AtomicU32,
    // ---- 受信スレッドが書く ----
    full: AtomicBool,
    broken: AtomicBool,
    has_watcher: AtomicBool,
    /// ホストの最初のSTREAMを受けたかどうか。`host`を書いた後にtrueにする。
    joined: AtomicBool,
    host: [AtomicU32; ADDR_WORDS],
    /// 時刻（ms）。上位32 bitが1なら値がある（`SOME`）。順に最後に何かを受けたとき・コードを受け取ったとき・接続したとき。
    last_heard: AtomicU64,
    code_at: AtomicU64,
    joined_at: AtomicU64,
    wc: [AtomicU64; WC_LEN],
    ac: [AtomicU64; AC_LEN],
    relay: [AtomicU64; RELAY_LEN],
    /// 一度接続した後に元のホストに満員で断られたかどうか。ゲームのスレッドは溜めた記録を使い切ってから観戦を終える。
    refused: AtomicBool,
    // ---- ゲームのスレッドが書く ----
    /// 照合がずれたことの受信スレッドへの連絡。`SOME` ＋ `MISMATCH_BROKEN` ＋ ずれた`Check`の記録の位置（下位32 bit）。受信スレッドが取ると0に戻る。
    mismatch: AtomicU64,
    /// 観戦を終えたかどうか。`bye`を書いた後にtrueにする。受信スレッドはBYEを送り、その後は何もしない。
    ended: AtomicBool,
    bye: AtomicU32,
}

fn opt_ms(v: u64) -> Option<u32> {
    (v & SOME != 0).then_some(v as u32)
}

fn wc_words(c: &WatcherCounts) -> [u64; WC_LEN] {
    let WatcherCounts {
        joins_sent,
        acks_sent,
        streams,
        foreign,
        not_hgrt,
        not_hgrt_v6,
        wrong_session,
        bad_tag,
        undecodable,
        other_version,
        unexpected,
        byes,
        no_keys,
        learned_host,
    } = *c;
    [
        joins_sent,
        acks_sent,
        streams,
        foreign,
        not_hgrt,
        not_hgrt_v6,
        wrong_session,
        bad_tag,
        undecodable,
        other_version,
        unexpected,
        byes,
        no_keys,
        learned_host,
    ]
}

fn wc_of(w: [u64; WC_LEN]) -> WatcherCounts {
    let [
        joins_sent,
        acks_sent,
        streams,
        foreign,
        not_hgrt,
        not_hgrt_v6,
        wrong_session,
        bad_tag,
        undecodable,
        other_version,
        unexpected,
        byes,
        no_keys,
        learned_host,
    ] = w;
    WatcherCounts {
        joins_sent,
        acks_sent,
        streams,
        foreign,
        not_hgrt,
        not_hgrt_v6,
        wrong_session,
        bad_tag,
        undecodable,
        other_version,
        unexpected,
        byes,
        no_keys,
        learned_host,
    }
}

fn bye_code(r: Option<ByeReason>) -> u32 {
    r.map_or(0, |r| r as u32)
}

impl WatchFeed {
    /// 枠の数を指定して作る。0なら1にする。確保するのはここだけ。確保できなければ`None`。
    pub fn try_with_len(len: usize) -> Option<Self> {
        let n = len.max(1);
        let mut cells = Vec::new();
        cells.try_reserve_exact(n).ok()?;
        cells.extend((0..n).map(|_| [const { AtomicU32::new(0) }; CELL_WORDS]));
        Some(Self {
            cells: cells.into_boxed_slice(),
            written: AtomicU32::new(0),
            read: AtomicU32::new(0),
            timed_written: AtomicU32::new(0),
            timed_read: AtomicU32::new(0),
            bad: AtomicU32::new(0),
            full: AtomicBool::new(false),
            broken: AtomicBool::new(false),
            has_watcher: AtomicBool::new(false),
            joined: AtomicBool::new(false),
            host: [const { AtomicU32::new(0) }; ADDR_WORDS],
            last_heard: AtomicU64::new(0),
            code_at: AtomicU64::new(0),
            joined_at: AtomicU64::new(0),
            wc: [const { AtomicU64::new(0) }; WC_LEN],
            ac: [const { AtomicU64::new(0) }; AC_LEN],
            relay: [const { AtomicU64::new(0) }; RELAY_LEN],
            refused: AtomicBool::new(false),
            mismatch: AtomicU64::new(0),
            ended: AtomicBool::new(false),
            bye: AtomicU32::new(0),
        })
    }

    #[cfg(test)]
    pub fn with_len(len: usize) -> Self {
        Self::try_with_len(len).expect("検査の大きさなら確保できる")
    }

    // ---------------- 書き手（受信スレッド） ----------------

    pub(super) fn has_room(&self) -> bool {
        let w = self.written.load(Ordering::Relaxed);
        let r = self.read.load(Ordering::Acquire);
        (w.wrapping_sub(r) as usize) < self.cells.len()
    }

    /// 記録を1つ書く。戻り値: 書けたかどうか。満杯なら書かない。
    pub(super) fn push(&self, rec: &Record, jump: bool, t_us: u32) -> bool {
        if !self.has_room() {
            return false;
        }
        let w = self.written.load(Ordering::Relaxed);
        let Some(cell) = self.cells.get(w as usize % self.cells.len()) else {
            return false;
        };
        let (mut words, used) = pack(rec);
        if jump {
            words[0] |= FLAG_JUMP;
        }
        let timeless = !rec.takes_time();
        if timeless {
            words[0] |= FLAG_TIMELESS;
        }
        for (dst, v) in cell.iter().zip(words).take(used) {
            dst.store(v, Ordering::Relaxed);
        }
        if let Some(t) = cell.get(T_WORD) {
            t.store(t_us, Ordering::Relaxed);
        }
        if !timeless {
            // 読む側はこの数を`written`と組み合わせて使わない。先に進んで見えても減ることはないので困らない。
            let n = self.timed_written.load(Ordering::Relaxed);
            self.timed_written
                .store(n.wrapping_add(1), Ordering::Release);
        }
        self.written.store(w.wrapping_add(1), Ordering::Release);
        true
    }

    /// 検査だけ: 記録に戻せない枠（種類が0）を1つ書く。
    #[cfg(test)]
    pub(super) fn push_unreadable_for_test(&self) {
        assert!(self.push(&Record::Seg { seg: 0 }, false, 0));
        let w = self.written.load(Ordering::Relaxed).wrapping_sub(1);
        if let Some(c) = self.cells.get(w as usize % self.cells.len()) {
            c[0].store(0, Ordering::Relaxed);
        }
    }

    pub(super) fn mark_full(&self) {
        self.full.store(true, Ordering::Release);
    }

    pub(crate) fn mark_broken(&self) {
        self.broken.store(true, Ordering::Release);
    }

    pub(super) fn set_code_at(&self, now_ms: u32) {
        self.has_watcher.store(true, Ordering::Release);
        self.code_at
            .store(SOME | u64::from(now_ms), Ordering::Relaxed);
    }

    pub(super) fn set_joined(&self, host: SocketAddr, now_ms: u32) {
        for (dst, v) in self.host.iter().zip(encode_addr(host)) {
            dst.store(v, Ordering::Relaxed);
        }
        self.joined_at
            .store(SOME | u64::from(now_ms), Ordering::Relaxed);
        self.joined.store(true, Ordering::Release);
    }

    pub(super) fn set_heard(&self, at_ms: Option<u32>) {
        if let Some(t) = at_ms {
            self.last_heard
                .store(SOME | u64::from(t), Ordering::Release);
        }
    }

    pub(super) fn publish_counts(&self, wc: &WatcherCounts, ac: &AsmCounts) {
        for (dst, v) in self.wc.iter().zip(wc_words(wc)) {
            dst.store(v, Ordering::Relaxed);
        }
        let AsmCounts {
            stored,
            dup,
            beyond,
            jumps,
        } = *ac;
        for (dst, v) in self.ac.iter().zip([stored, dup, beyond, jumps]) {
            dst.store(v, Ordering::Relaxed);
        }
    }

    pub(super) fn publish_relay(&self, c: &RelayCounts) {
        for (dst, v) in self.relay.iter().zip(relay_words(c)) {
            dst.store(v, Ordering::Relaxed);
        }
    }

    /// 元のホストに断られた状態かどうかをゲームのスレッドへ渡す。受信スレッドが周回ごとに書く。入り直せたらfalseに戻る。
    pub(super) fn set_refused(&self, on: bool) {
        self.refused.store(on, Ordering::Release);
    }

    /// これまでに書いた数。リングの中の位置として使う。書く側だけが呼ぶ。
    pub(super) fn written_pos(&self) -> u32 {
        self.written.load(Ordering::Relaxed)
    }

    /// 照合がずれた連絡を取り出す。戻り値は（ずれた記録の位置, ポーズが崩れていたかどうか）。
    pub(super) fn take_mismatch(&self) -> Option<(u32, bool)> {
        let v = self.mismatch.swap(0, Ordering::Acquire);
        (v & SOME != 0).then_some((v as u32, v & MISMATCH_BROKEN != 0))
    }

    /// ゲームのスレッドが観戦を終えていれば`Some`。中身は受信スレッドが親へ送るBYE（送らないなら`None`）。
    pub(super) fn end_request(&self) -> Option<Option<ByeReason>> {
        self.ended
            .load(Ordering::Acquire)
            .then(|| ByeReason::from_u32(self.bye.load(Ordering::Relaxed)))
    }

    // ---------------- 読み手（ゲームのスレッド） ----------------

    /// 検査だけ: 読んでいない記録の数。1 tickを使わない記録も含む。
    #[cfg(test)]
    pub fn len(&self) -> u32 {
        let r = self.read.load(Ordering::Relaxed);
        self.written.load(Ordering::Acquire).wrapping_sub(r)
    }

    /// 検査だけ: これまでに書いた数。1 tickを使わない記録も含む。
    #[cfg(test)]
    pub fn written(&self) -> u32 {
        self.written.load(Ordering::Acquire)
    }

    /// 次の記録を読む。位置は進めない。進めるのは`advance`。
    pub fn peek(&self) -> Option<Entry> {
        loop {
            let r = self.read.load(Ordering::Relaxed);
            if self.written.load(Ordering::Acquire) == r {
                return None;
            }
            let cell = self.cells.get(r as usize % self.cells.len())?;
            let mut words = [0u32; REC_WORDS];
            for (dst, src) in words.iter_mut().zip(cell.iter()) {
                *dst = src.load(Ordering::Relaxed);
            }
            let t_us = cell.get(T_WORD).map_or(0, |a| a.load(Ordering::Relaxed));
            match unpack(&words) {
                Some(rec) => {
                    return Some(Entry {
                        rec,
                        t_us,
                        jump: words[0] & FLAG_JUMP != 0,
                    });
                }
                None => {
                    self.bad.fetch_add(1, Ordering::Relaxed);
                    self.advance();
                }
            }
        }
    }

    /// 次に`peek`で読む記録の位置。`written_pos`と同じ数え方。読む側だけが呼ぶ。
    pub fn read_pos(&self) -> u32 {
        self.read.load(Ordering::Relaxed)
    }

    /// 照合がずれたことを受信スレッドへ知らせる。前の連絡がまだ取られていなければ上書きする。
    /// `pos`: ずれた`Check`の記録の位置（`read_pos`） / `broken`: そのマッチでポーズが崩れていたかどうか
    /// 親が中継役でその記録が今の親から来ていれば受信スレッドは元のホストへ直接戻る。
    pub fn request_mismatch(&self, pos: u32, broken: bool) {
        let v = SOME | if broken { MISMATCH_BROKEN } else { 0 } | u64::from(pos);
        self.mismatch.store(v, Ordering::Release);
    }

    /// `peek`で読んだ記録を使い終えた。枠を空ける。
    pub fn advance(&self) {
        let r = self.read.load(Ordering::Relaxed);
        if self.written.load(Ordering::Acquire) != r {
            let timed = self
                .cells
                .get(r as usize % self.cells.len())
                .is_some_and(|c| c[0].load(Ordering::Relaxed) & FLAG_TIMELESS == 0);
            if timed {
                let n = self.timed_read.load(Ordering::Relaxed);
                self.timed_read.store(n.wrapping_add(1), Ordering::Relaxed);
            }
            self.read.store(r.wrapping_add(1), Ordering::Release);
        }
    }

    /// これまでに書いた、1 tickを使う記録の数。1表示の間に届いた数を差で求める。
    pub fn timed_written(&self) -> u32 {
        self.timed_written.load(Ordering::Acquire)
    }

    /// まだ読んでいない、1 tickを使う記録の数。
    pub fn timed_len(&self) -> u32 {
        let n = self
            .timed_written()
            .wrapping_sub(self.timed_read.load(Ordering::Relaxed));
        n.min(self.cells.len() as u32)
    }

    pub fn is_full(&self) -> bool {
        self.full.load(Ordering::Acquire)
    }

    pub fn is_broken(&self) -> bool {
        self.broken.load(Ordering::Acquire)
    }

    pub fn is_joined(&self) -> bool {
        self.joined.load(Ordering::Acquire)
    }

    pub fn host_addr(&self) -> Option<SocketAddr> {
        if !self.is_joined() {
            return None;
        }
        let mut w = [0u32; ADDR_WORDS];
        for (dst, src) in w.iter_mut().zip(self.host.iter()) {
            *dst = src.load(Ordering::Relaxed);
        }
        Some(decode_addr(&w))
    }

    /// 最後に何かを受けてからの時間（ms）。何も受けていなければ`None`。
    pub fn silent_ms(&self, now_ms: u32) -> Option<u32> {
        // 受信スレッドが書いた時刻は`now_ms`より少し後のことがある。そのときは`elapsed`が0にする。
        opt_ms(self.last_heard.load(Ordering::Acquire)).map(|t| elapsed(now_ms, t))
    }

    /// 受信スレッドが`Watcher`を受け取ってからホストの最初のSTREAMを受けるまでの時間（ms）。
    pub fn join_wait_ms(&self) -> Option<u32> {
        let code = opt_ms(self.code_at.load(Ordering::Relaxed))?;
        let joined = self
            .is_joined()
            .then(|| opt_ms(self.joined_at.load(Ordering::Relaxed)))??;
        Some(elapsed(joined, code))
    }

    pub fn counts(&self) -> Option<WatcherCounts> {
        if !self.has_watcher.load(Ordering::Acquire) {
            return None;
        }
        let mut w = [0u64; WC_LEN];
        for (dst, src) in w.iter_mut().zip(self.wc.iter()) {
            *dst = src.load(Ordering::Relaxed);
        }
        Some(wc_of(w))
    }

    pub fn asm_counts(&self) -> Option<AsmCounts> {
        if !self.has_watcher.load(Ordering::Acquire) {
            return None;
        }
        let l = |i: usize| self.ac.get(i).map_or(0, |a| a.load(Ordering::Relaxed));
        Some(AsmCounts {
            stored: l(0),
            dup: l(1),
            beyond: l(2),
            jumps: l(3),
        })
    }

    /// 中継の集計のワード。並びは`relay_words`。
    pub(super) fn relay_raw(&self) -> Option<[u64; RELAY_LEN]> {
        if !self.has_watcher.load(Ordering::Acquire) {
            return None;
        }
        let mut w = [0u64; RELAY_LEN];
        for (dst, src) in w.iter_mut().zip(self.relay.iter()) {
            *dst = src.load(Ordering::Relaxed);
        }
        Some(w)
    }

    #[cfg(test)]
    pub fn relay_counts(&self) -> Option<RelayCounts> {
        self.relay_raw().map(relay_counts_of)
    }

    pub fn is_refused(&self) -> bool {
        self.refused.load(Ordering::Acquire)
    }

    /// 記録に戻せなかった枠の数。起きないはず。本ログに出す。
    pub fn bad(&self) -> u32 {
        self.bad.load(Ordering::Relaxed)
    }

    /// 観戦を終えたことを受信スレッドに知らせる。`bye`があれば受信スレッドがホストへ1通送る。2回目からは何もしない。
    pub fn end(&self, bye: Option<ByeReason>) {
        if self.ended.load(Ordering::Relaxed) {
            return;
        }
        self.bye.store(bye_code(bye), Ordering::Relaxed);
        self.ended.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use higanr_core::wire::Seat;

    fn frame(n: u32) -> Record {
        Record::Frame {
            frame: n,
            p1: n as u16,
            p2: 0x8000 | n as u16,
        }
    }

    #[test]
    fn records_times_and_the_jump_mark_come_back_in_order_and_a_full_feed_refuses() {
        let f = WatchFeed::with_len(4);
        let name = Record::name(Seat::P2, &[b'q'; 32]);
        assert!(f.push(&name, true, 7));
        assert!(f.push(&frame(1), false, u32::MAX));
        assert!(f.push(&frame(2), false, 9));
        assert!(f.push(&Record::name(Seat::P1, b"a"), false, 10));
        assert!(!f.has_room());
        assert!(!f.push(&frame(3), false, 11), "満杯なのに書いた");
        assert_eq!(f.len(), 4);
        let want = [
            (name, 7, true),
            (frame(1), u32::MAX, false),
            (frame(2), 9, false),
            (Record::name(Seat::P1, b"a"), 10, false),
        ];
        for (rec, t_us, jump) in want {
            let e = f.peek().expect("読める");
            assert_eq!(f.peek(), Some(e), "peek で進んだ");
            assert_eq!(e, Entry { rec, t_us, jump });
            f.advance();
        }
        assert_eq!(f.peek(), None);
        f.advance();
        assert_eq!(f.len(), 0, "空のときの advance で進んだ");
        // 長い名前を入れた枠に短い記録を書いても前の中身が混ざらない。
        assert!(f.push(&frame(4), false, 1));
        assert_eq!(f.peek().map(|e| e.rec), Some(frame(4)));
        assert_eq!((f.written(), f.bad()), (5, 0));
    }

    #[test]
    fn names_stats_and_checks_are_left_out_of_the_timed_counts() {
        let f = WatchFeed::with_len(16);
        let check = Record::Check {
            kind: higanr_core::wire::CheckKind::Game,
            check: higanr_core::wire::WatchCheck {
                frame: 60,
                rng_state: 1,
                rng_count: 2,
                life_1p: 3,
                life_2p: 4,
            },
        };
        let recs = [
            frame(0),
            Record::stats(Some(9), 1, None),
            check,
            Record::name(Seat::P1, b"n"),
            frame(1),
        ];
        for r in &recs {
            assert!(f.push(r, false, 0));
        }
        assert_eq!((f.len(), f.timed_len(), f.timed_written()), (5, 2, 2));
        let mut timed_left = Vec::new();
        for r in &recs {
            assert_eq!(
                f.peek().map(|e| e.rec),
                Some(*r),
                "印の bit で中身が変わった"
            );
            f.advance();
            timed_left.push(f.timed_len());
        }
        assert_eq!(timed_left, vec![1, 1, 1, 1, 0]);
        assert_eq!(f.timed_written(), 2, "読んでも書いた数は減らない");
    }

    #[test]
    fn the_production_feed_holds_about_an_hour_in_under_9_mb() {
        // 1秒に60記録（マッチのワードか選択のワード）と約1秒ごとの対戦の状態1記録・照合1記録。
        let secs = FEED_LEN / 62;
        assert!((3_500..=3_700).contains(&secs), "{secs} 秒");
        let bytes = FEED_LEN * std::mem::size_of::<[AtomicU32; CELL_WORDS]>();
        assert!(bytes <= 9_000_000, "{bytes} B");
    }

    #[test]
    fn a_feed_too_large_to_reserve_is_refused_instead_of_aborting() {
        assert!(WatchFeed::try_with_len(usize::MAX / 64).is_none());
        assert!(WatchFeed::try_with_len(8).is_some());
    }

    #[test]
    fn the_reader_never_allocates() {
        let f = WatchFeed::with_len(64);
        assert!(f.push(&frame(0), false, 0));
        let _ = f.peek();
        f.advance();
        let before = crate::test_alloc::count();
        for n in 0..200u32 {
            f.push(&frame(n), n == 3, n);
            let _ = f.peek();
            f.advance();
            let _ = (f.len(), f.is_joined(), f.host_addr(), f.silent_ms(n));
            let _ = (f.counts(), f.asm_counts(), f.join_wait_ms());
        }
        f.end(Some(ByeReason::Cancelled));
        assert_eq!(crate::test_alloc::count() - before, 0, "受け渡しで確保した");
    }

    #[test]
    fn the_states_cross_with_their_values() {
        let f = WatchFeed::with_len(1);
        assert_eq!(
            (f.counts(), f.asm_counts(), f.host_addr()),
            (None, None, None)
        );
        assert_eq!(
            (f.silent_ms(5), f.join_wait_ms(), f.end_request()),
            (None, None, None)
        );
        f.set_code_at(100);
        f.set_heard(Some(u32::MAX - 5));
        assert_eq!(f.silent_ms(10), Some(16), "折り返しをまたぐ沈黙");
        f.set_heard(Some(200));
        assert_eq!(f.silent_ms(150), Some(0), "後に書かれた時刻");
        let host = "[2001:db8::1]:47001".parse().unwrap();
        f.set_joined(host, 350);
        assert_eq!((f.host_addr(), f.join_wait_ms()), (Some(host), Some(250)));
        let wc = WatcherCounts {
            joins_sent: 1,
            acks_sent: 2,
            streams: 3,
            foreign: 4,
            not_hgrt: 5,
            not_hgrt_v6: 6,
            wrong_session: 7,
            bad_tag: 8,
            undecodable: 9,
            other_version: 10,
            unexpected: 11,
            byes: 12,
            no_keys: 13,
            learned_host: u64::MAX,
        };
        let ac = AsmCounts {
            stored: 21,
            dup: 22,
            beyond: 23,
            jumps: 24,
        };
        f.publish_counts(&wc, &ac);
        assert_eq!((f.counts(), f.asm_counts()), (Some(wc), Some(ac)));
        f.end(Some(ByeReason::Cancelled));
        f.end(None);
        assert_eq!(
            f.end_request(),
            Some(Some(ByeReason::Cancelled)),
            "2 回目で上書きした"
        );
        let g = WatchFeed::with_len(1);
        g.end(None);
        assert_eq!(g.end_request(), Some(None));
    }
}
