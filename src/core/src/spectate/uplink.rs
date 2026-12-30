//! 対戦中に観戦者からホストへの上りの太さを測る。ホストが中継役を選ぶときに使う（`note_uplink`）。
//! 測るのは中継役が足りない間だけ。直接の観戦者を1人ずつ順に測る。
//! 1. ホストが1人にMEASUREを送る
//! 2. 受けた観戦者は1,200 BのPAIRを2通続けて送る。これを1ペアとして`PAIR_GAP_MS`ごとに`MEASURE_PAIRS`ペア送る
//! 3. ホストは2通の到着の間隔からペアごとの太さを出す（packet pair）。間隔は経路のいちばん細い所の太さで決まる
//! 4. 使えるペアの太さの中央値を見積もりにする
//!
//! 受信スレッドで走り、確保しない。
//! ホストの時刻の単位は`poll`がms、`on_pair`がµs。µsは2通の間隔を出すのにだけ使うのでmsと別の時計でよい。

use super::tree::before;
use super::*;
use crate::host_pick::MIN_WIDTH_US;
use crate::spectate_rate::{FULL_PPM, RELAY_MIN_BPS};
use crate::wire::SpectatePair;

/// 1回の測定で観戦者が送るペアの数。
pub const MEASURE_PAIRS: u8 = 10;
/// PAIR 1通の長さ（B。暗号化した全体）。長いほど2通の間隔が広がって測りやすいので経路のMTUを越えない上限にした。
pub const PAIR_LEN: usize = MAX_DATAGRAM;
/// 観戦者がペアを送る間隔（ms）。前のペアがまだ送り終わらないうちに次を送らないように空ける。
/// 細い回線でペアどうしが詰まってもペアの2通は続けて並ぶので間隔は変わらない。
pub const PAIR_GAP_MS: u32 = 100;
/// 最初のPAIRが来るまでホストがMEASUREを再送する間隔（ms）と送る回数の上限（最初の1通を含む）。
pub const MEASURE_RESEND_MS: u32 = 300;
pub const MEASURE_SENDS: u8 = 3;
/// MEASUREを送ってから測定を締めるまでの時間（ms）。
pub const MEASURE_CLOSE_MS: u32 = 2_000;
// 最後に再送したMEASUREで始めた観戦者も、締める前に全部のペアを送り終える。最後のペアが届くまでの時間も残る。
const _: () = assert!(
    (MEASURE_SENDS as u32 - 1) * MEASURE_RESEND_MS + (MEASURE_PAIRS as u32 - 1) * PAIR_GAP_MS
        < MEASURE_CLOSE_MS
);
/// 見積もりを出すのに要るペアの数の下限。使えるペアだけを数える。
pub const MEASURE_MIN_PAIRS: usize = 3;
/// 測れなかった観戦者をもう一度測るまでの時間（ms）と1人を測る回数の上限。観戦者も前の測定からこの時間が経たない測定は断る。
pub const MEASURE_RETRY_MS: u32 = 30_000;
pub const MEASURE_ROUNDS: u8 = 2;
/// 1ペアから出す太さの上限（B/s。約1.2 MB/s = 約9.6 Mbps）。2通の間隔を`MIN_WIDTH_US`とみなしたときの値。
/// これより太い観戦者どうしは比べられないが中継に要る太さは十分に越えている。
pub const PAIR_CAP: u32 = (PAIR_LEN as u64 * 1_000_000 / MIN_WIDTH_US) as u32;
const _: () = assert!(PAIR_CAP > RELAY_MIN_BPS);

/// 1ペアの2通が届いた時刻（µs）。
#[derive(Debug, Clone, Copy, Default)]
struct Arrival {
    first: Option<u64>,
    second: Option<u64>,
    /// 2通目が1通目より先に届いたかどうか。間隔が出せないので使わない。
    reversed: bool,
}

impl Arrival {
    /// このペアから出した太さ（B/s）。片方しか届いていないか順が逆なら`None`。
    fn bps(&self) -> Option<u32> {
        let (Some(f), Some(s)) = (self.first, self.second) else {
            return None;
        };
        if self.reversed {
            return None;
        }
        let width = s.checked_sub(f)?.max(MIN_WIDTH_US);
        Some((PAIR_LEN as u64 * 1_000_000 / width).clamp(1, u64::from(PAIR_CAP)) as u32)
    }
}

/// 測っている途中の観戦者1人分。
#[derive(Debug, Clone, Copy)]
struct Turn {
    slot: usize,
    addr: SocketAddr,
    nonce: u64,
    public: [u8; PUBLIC_LEN],
    turn: u16,
    started: u32,
    sends: u8,
    last_send: u32,
    /// PAIRを1通でも受けたかどうか。受けたらMEASUREは再送しない。
    heard: bool,
    arrivals: [Arrival; MEASURE_PAIRS as usize],
}

/// ホストの側の測定の状態。1人ずつ測るのでホストに1つだけ持つ。
pub(super) struct Meter {
    turn: Option<Turn>,
    last_turn: u16,
    fake: Option<u32>,
}

impl Meter {
    pub(super) fn new() -> Meter {
        Meter {
            turn: None,
            last_turn: 0,
            fake: None,
        }
    }
}

/// 中央値。偶数個なら小さい方を取り、太く見誤って中継役にするのを避ける。
fn median(vals: &mut [u32]) -> Option<u32> {
    vals.sort_unstable();
    let mid = vals.len().checked_sub(1)? / 2;
    vals.get(mid).copied()
}

impl SpectateHost {
    /// **検査のためだけ**: 使えるペアが2つ以上あれば測った値の代わりにこの値（B/s）を使う。
    /// loopbackではみんな同じ太さになるので実機のテストで片方を太く見せるときに使う。
    #[doc(hidden)]
    pub fn set_fake_uplink(&mut self, bps: Option<u32>) {
        self.meter.fake = bps;
    }

    /// `set_fake_uplink`で設定した値。
    #[doc(hidden)]
    pub fn fake_uplink(&self) -> Option<u32> {
        self.meter.fake
    }

    /// 送信元`addr`の観戦者の上りの見積もり（B/s）。0ならまだ測れていない。
    pub fn uplink_of(&self, addr: SocketAddr) -> Option<u32> {
        self.watching(addr).map(|w| w.uplink)
    }

    /// 今測っている観戦者の送信元。
    pub fn measuring(&self) -> Option<SocketAddr> {
        self.meter.turn.as_ref().map(|t| t.addr)
    }

    /// 測定のPAIRを1通受ける。`wire::peek_type`が`SpectatePair`のパケットを渡す。戻り値: 測定に使ったかどうか。
    /// `now_us`は受信スレッドがパケットを読んだ時刻（µs）。
    /// 測っている観戦者の送信元から来たものだけを開く。ほかは復号せずに捨てる。
    pub fn on_pair(&mut self, from: SocketAddr, bytes: &[u8], now_us: u64) -> bool {
        let Some((slot, nonce, public, turn)) = self
            .meter
            .turn
            .as_ref()
            .filter(|t| t.addr == from)
            .map(|t| (t.slot, t.nonce, t.public, t.turn))
        else {
            self.counts.pairs_dropped += 1;
            return false;
        };
        let keys = self
            .slots
            .get(slot)
            .and_then(Option::as_ref)
            .filter(|w| w.nonce == nonce && w.public == public)
            .map(|w| w.keys);
        let pair = keys.and_then(|k| {
            if wire::peek_session(bytes) != Some(self.session_id) {
                return None;
            }
            match wire::decode(&self.key, Some(&k.opener()), bytes) {
                Ok(p) => match p.msg {
                    Message::SpectatePair(x) if x.turn == turn => Some(x),
                    _ => None,
                },
                Err(_) => None,
            }
        });
        let arrival = pair.and_then(|p| {
            let t = self.meter.turn.as_mut()?;
            t.arrivals.get_mut(usize::from(p.pair)).map(|a| (a, p))
        });
        let Some((a, p)) = arrival else {
            self.counts.pairs_dropped += 1;
            return false;
        };
        // 同じPAIRが重複して届いたら最初の1通だけを使う。
        let fresh = if p.second {
            a.second.is_none()
        } else {
            a.first.is_none()
        };
        if !fresh {
            self.counts.pairs_dropped += 1;
            return false;
        }
        if p.second {
            a.second = Some(now_us);
        } else {
            a.reversed = a.second.is_some();
            a.first = Some(now_us);
        }
        if let Some(t) = self.meter.turn.as_mut() {
            t.heard = true;
        }
        self.counts.pairs += 1;
        true
    }

    /// 新しく測り始めてよいかどうか。元のホストで中継役（なれる人を含む）が`RELAYS`人に足りず、観戦の送信を絞っていないとき。
    /// 絞っているのは対戦の往復が延びているとき。測定の1,200 Bのパケットを対戦のパケットの前に並ばせない。
    fn may_measure(&self) -> bool {
        if self.tree.is_relay() || self.throttle.level_ppm() < FULL_PPM || self.throttle.paused() {
            return false;
        }
        let relays = self
            .reps()
            .filter(|(_, w)| w.relay_role || Self::fit_for_relay(w))
            .count();
        relays < RELAYS
    }

    /// 次に測る観戦者。次の全部を満たす人のうち枠の順で最初の人:
    /// - ACKを返していて中継を許可している
    /// - ほかの観戦者からの通信が届く種類のネットワークにいる
    /// - まだ中継役でなく、「紹介しないで」とも言っていない。言っている人はPAIRを送らないので測っても無駄になる
    /// - 上りがまだ分からず、測った回数が`MEASURE_ROUNDS`より少ない。2回目は前に測れなかったときから`MEASURE_RETRY_MS`後
    fn measure_candidate(&self, now: u32) -> Option<usize> {
        self.reps()
            .find(|(_, w)| {
                w.acked
                    && w.tree.relay_public.is_some()
                    && w.tree.nat.reachable() == Some(true)
                    && !w.relay_role
                    && !w.relay.no_intro
                    && w.uplink == 0
                    && w.measure_rounds < MEASURE_ROUNDS
                    && (w.measure_rounds == 0 || !before(now, w.measure_after))
            })
            .map(|(i, _)| i)
    }

    /// `poll`の中の測定の処理。測っている人がいれば続きをする。いなければ次の人を始める。
    pub(super) fn measure_poll<O: Outlet>(&mut self, now: u32, out: &mut O) {
        if self.meter.turn.is_some() {
            self.tend_turn(now, out);
            return;
        }
        if !self.may_measure() {
            return;
        }
        let Some(i) = self.measure_candidate(now) else {
            return;
        };
        let Some(w) = self.slots.get_mut(i).and_then(Option::as_mut) else {
            return;
        };
        let turn = match self.meter.last_turn.wrapping_add(1) {
            0 => 1,
            n => n,
        };
        self.meter.last_turn = turn;
        w.measure_rounds += 1;
        emit_sealed(
            &w.keys,
            Sender::SpectateHost,
            &self.seq,
            self.session_id,
            w.addr,
            &Message::SpectateMeasure { turn },
            out,
        );
        self.meter.turn = Some(Turn {
            slot: i,
            addr: w.addr,
            nonce: w.nonce,
            public: w.public,
            turn,
            started: now,
            sends: 1,
            last_send: now,
            heard: false,
            arrivals: [Arrival::default(); MEASURE_PAIRS as usize],
        });
        self.counts.measures += 1;
    }

    /// 測っている途中の処理。
    /// - その観戦者が抜けた: 結果を捨てる
    /// - 全部のペアがそろったか`MEASURE_CLOSE_MS`経った: 締めて見積もりを出す
    /// - まだPAIRが1通も来ない: MEASUREを再送する
    fn tend_turn<O: Outlet>(&mut self, now: u32, out: &mut O) {
        let Some(t) = self.meter.turn else {
            return;
        };
        let Some(keys) = self
            .slots
            .get(t.slot)
            .and_then(Option::as_ref)
            .filter(|w| w.addr == t.addr && w.nonce == t.nonce && w.public == t.public)
            .map(|w| w.keys)
        else {
            self.meter.turn = None;
            self.counts.uplinks_unmeasured += 1;
            return;
        };
        let complete = t
            .arrivals
            .iter()
            .all(|a| a.first.is_some() && a.second.is_some());
        if complete || elapsed(now, t.started) >= MEASURE_CLOSE_MS {
            let mut vals = [0u32; MEASURE_PAIRS as usize];
            let mut n = 0;
            for v in t.arrivals.iter().filter_map(Arrival::bps) {
                if let Some(slot) = vals.get_mut(n) {
                    *slot = v;
                    n += 1;
                }
            }
            let est = match self.meter.fake {
                Some(v) if n >= 2 => Some(v),
                _ if n >= MEASURE_MIN_PAIRS => vals.get_mut(..n).and_then(median),
                _ => None,
            };
            self.meter.turn = None;
            match est {
                Some(v) => {
                    self.note_uplink(t.addr, v.max(1));
                    self.counts.uplinks_measured += 1;
                }
                None => {
                    if let Some(w) = self.slots.get_mut(t.slot).and_then(Option::as_mut) {
                        w.measure_after = now.wrapping_add(MEASURE_RETRY_MS);
                    }
                    self.counts.uplinks_unmeasured += 1;
                }
            }
            return;
        }
        if !t.heard && t.sends < MEASURE_SENDS && elapsed(now, t.last_send) >= MEASURE_RESEND_MS {
            emit_sealed(
                &keys,
                Sender::SpectateHost,
                &self.seq,
                self.session_id,
                t.addr,
                &Message::SpectateMeasure { turn: t.turn },
                out,
            );
            if let Some(t) = self.meter.turn.as_mut() {
                t.sends += 1;
                t.last_send = now;
            }
            self.counts.measure_resends += 1;
        }
    }
}

// ============================ 観戦者 ============================

/// 観戦者の側の測定の状態。
#[derive(Debug, Clone, Copy)]
pub(super) struct WatchMeter {
    /// 最後に始めた測定の番号。0はまだない。同じ番号のMEASUREは再送なので無視する。
    turn: u16,
    /// 最後の測定を始めた時刻。
    taken: Option<u32>,
    sent: u8,
    next_at: u32,
    active: bool,
}

impl WatchMeter {
    pub(super) fn new() -> WatchMeter {
        WatchMeter {
            turn: 0,
            taken: None,
            sent: 0,
            next_at: 0,
            active: false,
        }
    }
}

impl Watcher {
    /// 元のホストからのMEASUREを受けて測定を始める。測ってよいとき（`measurable`）だけ。
    /// 前の測定から`MEASURE_RETRY_MS`経っていなければ断る。
    /// 小さなMEASURE 1通で24,000 Bを送ることになるので改造したホストに続けて送らされないようにする。
    pub(super) fn on_measure(&mut self, turn: u16, now: u32) {
        if turn == self.meter.turn {
            return;
        }
        let soon = self
            .meter
            .taken
            .is_some_and(|t| elapsed(now, t) < MEASURE_RETRY_MS);
        if soon || !self.measurable() {
            self.tree.counts.measures_ignored += 1;
            return;
        }
        self.meter = WatchMeter {
            turn,
            taken: Some(now),
            sent: 0,
            next_at: now,
            active: true,
        };
        self.tree.counts.measures_taken += 1;
    }

    /// `poll`の中の測定の処理。測定の間は`PAIR_GAP_MS`ごとに元のホストへ1ペア（続けて2通）を送る。
    /// 呼ばれるのが遅れても1回に1ペアだけ送る。
    /// 途中で測れなくなったらやめる（子ができた・親を替えた）。
    pub(super) fn send_pairs<O: Outlet>(&mut self, now: u32, out: &mut O) {
        let m = self.meter;
        if !m.active || before(now, m.next_at) {
            return;
        }
        let (Some(to), Some(keys)) = (self.host_addr, self.keys) else {
            self.meter.active = false;
            return;
        };
        if !self.measurable() {
            self.meter.active = false;
            return;
        }
        for second in [false, true] {
            let p = SpectatePair {
                turn: m.turn,
                pair: m.sent,
                second,
            };
            emit_sealed(
                &keys,
                Sender::Spectator,
                &self.seq,
                self.session_id,
                to,
                &Message::SpectatePair(p),
                out,
            );
        }
        self.tree.counts.pairs_sent += 2;
        let sent = m.sent + 1;
        self.meter = WatchMeter {
            sent,
            next_at: now.wrapping_add(PAIR_GAP_MS),
            active: sent < MEASURE_PAIRS,
            ..m
        };
    }
}
