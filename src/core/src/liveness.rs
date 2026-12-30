//! 接続後の生存確認（PING・PONG）と終わりの通知（BYE）。
//!
//! - 生存確認: 両者が1秒ごとにPINGを送り、受けた側はPONGを返す。60秒何も届かなければ切れたとみなしてBYE(切断)を1回送る
//! - 自分から終える（`close`）: BYEを1回送る。その後もPINGは送る。相手のPINGにはPONGの代わりにBYEを返す。最初のBYEが失われても相手が60秒待たずに済む
//! - BYEを受けた: 返答しない。両者が終えているときに返すとBYEが往復し続けるため
//!
//! DLLではPONGだけは受信スレッドが返す（`pong.rs`）ので相手のゲームのスレッドが止まっても届き続けることがある。これには2つで備える:
//! - 受信スレッドは自分のゲームのスレッドの心拍が`HEARTBEAT_LIMIT_MS`以上古ければPONGを返さない（`heartbeat_fresh`）
//! - PONG以外が届いていない長さを別に測る（`quiet_ms`）。PONG以外はゲームのスレッドしか送らないので相手のゲームのスレッドが止まっている長さの目安になる
//!
//! 使い方: 接続したら`Liveness::new`で作り、届いた全部のパケットを`on_packet`へ渡す。`poll_send`は1〜4 msごとに呼ぶ。返ったものは相手へ送る。
//! ソケットも時計も持たない。時刻はu32のms。49日で0に戻るので差は`wrapping_sub`で取る。
//! ゲームのスレッドと受信スレッド（`heartbeat_fresh`）で呼ぶのでヒープもパニックしうる添字もunwrapも使わない。

use crate::handshake::due;
use crate::wire::{ByeReason, Message, Packet};

pub const PING_INTERVAL_MS: u32 = 1_000;

/// 相手から何も届かないときに切れたとみなすまでの時間（ms）。ちょうど60000 msで切れたとみなす。
/// フルスクリーンのゲームを最小化して接続コードを渡す人がいるので長めにした。その間は通信が途切れる。
/// 接続前の時間切れは別にある（`handshake::TIMEOUT_MS`）。
pub const SILENCE_LIMIT_MS: u32 = 60_000;

/// ゲームのスレッドの心拍がこの長さ以上古ければ受信スレッドはPONGを返さない（ms）。
/// ウィンドウのドラッグ・最小化・デバイスの喪失でゲームのスレッドが止まるのは正常なのでこれより短くしない。
/// `SILENCE_LIMIT_MS`と同じにした。自分のゲームのスレッドが同じ長さ止まると戻ったときに自分の側でも切れたとみなすため。
pub const HEARTBEAT_LIMIT_MS: u32 = SILENCE_LIMIT_MS;
const _: () = assert!(
    HEARTBEAT_LIMIT_MS >= 60_000,
    "最小化してコードを渡す間より短い"
);

/// ゲームのスレッドの心拍がまだ新しいかどうか。
/// `beat`: ゲームのスレッドが最後に書いた時刻（0 = まだ書いていない）
/// `now`: 受信スレッドが`beat`を読んだ後に同じ時計で取った時刻
/// `beat`が`now`より少し先になることもある。スレッドの間の読む順序の差なので新しいとみなす。
pub fn heartbeat_fresh(beat: u32, now: u32) -> bool {
    beat != 0
        && (now.wrapping_sub(beat) < HEARTBEAT_LIMIT_MS
            || beat.wrapping_sub(now) < HEARTBEAT_LIMIT_MS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Alive,
    /// 自分から終えた（`close`）。相手のPINGにはBYEを返す。
    Closing(ByeReason),
    /// 相手から60秒何も届かなかった。最後のBYE(切断)のほかは何も送らない。
    Dead,
}

/// 今送るもの。PINGとBYEは同時に出ることがあるのでフィールドを分けた。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Outbox {
    pub ping: Option<Message>,
    pub bye: Option<Message>,
}

/// ログ用の数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters {
    /// session_idが違うパケットの数。届いたことには数えない。
    pub wrong_session: u32,
    /// 送った覚えのない時刻（最初のPINGより前か未来）が入っていたPONGの数。往復の測定に使わない。
    pub bad_pong: u32,
    pub after_dead: u32,
    pub pings_sent: u32,
    pub pongs_received: u32,
}

/// 往復の中央値と最大を取るPONGの数。1秒に1回なので直近の約8秒になる。
pub const RTT_WINDOW: usize = 8;
/// 中央値と最大を出すのに要るPONGの数。1〜2個では外れ値を除けない。
pub const RTT_MEDIAN_MIN: usize = 3;

/// 往復（ms）の中央値。偶数個なら真ん中の2つの平均（端数は切り捨て）。`RTT_MEDIAN_MIN`個に満たなければNone。
pub fn median_ms(samples: &[u32]) -> Option<u32> {
    if samples.len() < RTT_MEDIAN_MIN {
        return None;
    }
    let mut v = [0u32; RTT_WINDOW];
    let n = samples.len().min(RTT_WINDOW);
    v.get_mut(..n)?
        .copy_from_slice(samples.get(samples.len() - n..)?);
    let v = v.get_mut(..n)?;
    v.sort_unstable();
    let (lo, hi) = (*v.get((n - 1) / 2)?, *v.get(n / 2)?);
    Some(((u64::from(lo) + u64::from(hi)) / 2) as u32)
}

/// 往復（ms）の最大。`RTT_MEDIAN_MIN`個に満たなければNone。1〜2個ではたまたま小さかっただけかもしれず安定した回線の目安にならない。
pub fn max_ms(samples: &[u32]) -> Option<u32> {
    if samples.len() < RTT_MEDIAN_MIN {
        return None;
    }
    let n = samples.len().min(RTT_WINDOW);
    samples.get(samples.len() - n..)?.iter().copied().max()
}

#[derive(Debug, Clone)]
pub struct Liveness {
    session_id: u32,
    state: State,
    /// 最後に何か届いた時刻。session_idが同じものだけを数える。
    last_heard: u32,
    /// PONG以外のパケットが最後に届いた時刻。相手のゲームのスレッドが最後に動いていた目安になる。
    last_active: u32,
    ping_sent: Option<u32>,
    /// 最初にPINGを送った時刻。PONGの時刻がこれより前なら送った覚えのないもの。
    first_ping: Option<u32>,
    bye_due: Option<ByeReason>,
    rtt: Option<u32>,
    /// 直近のPONGの往復（ms）のリングバッファ（`rtt_hist`）と今までに測った数（`rtt_n`）。
    rtt_hist: [u32; RTT_WINDOW],
    rtt_n: u32,
    peer_bye: Option<ByeReason>,
    counters: Counters,
}

impl Liveness {
    pub fn new(session_id: u32, now: u32) -> Self {
        Self {
            session_id,
            state: State::Alive,
            last_heard: now,
            last_active: now,
            ping_sent: None,
            first_ping: None,
            bye_due: None,
            rtt: None,
            rtt_hist: [0; RTT_WINDOW],
            rtt_n: 0,
            peer_bye: None,
            counters: Counters::default(),
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn rtt_ms(&self) -> Option<u32> {
        self.rtt
    }

    /// 今までに往復を測った数。増えていれば`rtt_ms`は新しい値になっている。
    pub fn rtt_count(&self) -> u32 {
        self.rtt_n
    }

    /// 直近のPONGの往復の中央値（µs）。推奨値の計算とフレームの長さを調整するかどうかの判定（`rollback::GlideParams`）に使う。
    /// 最後の1回の値だと揺れるネットワークで判定が毎秒変わる。
    /// 平均だと相手が読み込みで1回止まっただけで大きくなって約8秒の間調整が止まる。
    pub fn rtt_median_us(&self) -> Option<u32> {
        let n = (self.rtt_n as usize).min(RTT_WINDOW);
        let hist = self.rtt_hist.get(..n)?;
        median_ms(hist).map(|ms| ms.saturating_mul(1_000))
    }

    /// 直近のPONGの往復の最大（ms）。推奨値を0にしてよいほど回線が安定しているかどうかを見るのに使う。
    pub fn rtt_max_ms(&self) -> Option<u32> {
        let n = (self.rtt_n as usize).min(RTT_WINDOW);
        max_ms(self.rtt_hist.get(..n)?)
    }

    pub fn peer_bye(&self) -> Option<ByeReason> {
        self.peer_bye
    }

    pub fn counters(&self) -> Counters {
        self.counters
    }

    pub fn silence_ms(&self, now: u32) -> u32 {
        now.wrapping_sub(self.last_heard)
    }

    /// PONG以外が届いていない長さ（ms）。相手の受信スレッドがPONGを返し続けていても相手のゲームのスレッドが止まれば伸びる。
    pub fn quiet_ms(&self, now: u32) -> u32 {
        now.wrapping_sub(self.last_active)
    }

    /// 60秒何も届いていなければ切れたとみなす。`on_packet`と`poll_send`の始めに呼ぶ。
    /// BYE(切断)を送るのは`Alive`だったときだけ。自分から終えた後なら送らない。
    fn check_silence(&mut self, now: u32) {
        if self.state == State::Dead || self.silence_ms(now) < SILENCE_LIMIT_MS {
            return;
        }
        self.bye_due = match self.state {
            State::Alive => Some(ByeReason::Disconnected),
            _ => None,
        };
        self.state = State::Dead;
    }

    /// 受けたパケットを種類を問わず全部渡す。戻り値（PONGかBYE）は相手へすぐ送る。
    pub fn on_packet(&mut self, pkt: &Packet, now: u32) -> Option<Message> {
        self.on_packet_at(pkt, now, now)
    }

    /// `on_packet`と同じ。`rx`: 受信スレッドが受けた時刻（`now`以前）
    /// PONGの往復だけを`rx`で測る。`now`で測ると受けてからここへ渡るまでの時間（最大1フレーム）が往復に足される。
    pub fn on_packet_at(&mut self, pkt: &Packet, now: u32, rx: u32) -> Option<Message> {
        self.check_silence(now);
        if self.state == State::Dead {
            self.counters.after_dead = self.counters.after_dead.saturating_add(1);
            return None;
        }
        if pkt.session_id != self.session_id {
            self.counters.wrong_session = self.counters.wrong_session.saturating_add(1);
            return None;
        }
        self.last_heard = now;
        if !matches!(pkt.msg, Message::Pong { .. }) {
            self.last_active = now;
        }
        match pkt.msg {
            Message::Bye(r) => {
                if self.peer_bye.is_none() {
                    self.peer_bye = Some(r);
                }
                None
            }
            Message::Ping { send_time } => match self.state {
                // 終えた後はBYEを返す。最初のBYEが失われていても相手に伝わる。
                State::Closing(r) => Some(Message::Bye(r)),
                _ => Some(Message::Pong { send_time }),
            },
            Message::Pong { send_time } => {
                self.on_pong(send_time, rx);
                None
            }
            _ => None,
        }
    }

    fn on_pong(&mut self, send_time: u32, rx: u32) {
        // 最初のPINGから今までの間にない時刻は送った覚えがないので使わない。
        let valid = self
            .first_ping
            .is_some_and(|f| rx.wrapping_sub(send_time) <= rx.wrapping_sub(f));
        if !valid {
            self.counters.bad_pong = self.counters.bad_pong.saturating_add(1);
            return;
        }
        self.counters.pongs_received = self.counters.pongs_received.saturating_add(1);
        let rtt = rx.wrapping_sub(send_time);
        self.rtt = Some(rtt);
        if let Some(slot) = self.rtt_hist.get_mut(self.rtt_n as usize % RTT_WINDOW) {
            *slot = rtt;
        }
        self.rtt_n = self.rtt_n.saturating_add(1);
    }

    /// 自分から終える。BYEは次の`poll_send`で出る。`Alive`のときだけ効く。
    pub fn close(&mut self, reason: ByeReason) {
        if self.state == State::Alive {
            self.state = State::Closing(reason);
            self.bye_due = Some(reason);
        }
    }

    /// 今送るものを返す。切れたとみなした後はBYE(切断)を1回返すだけ。
    pub fn poll_send(&mut self, now: u32) -> Outbox {
        self.check_silence(now);
        let mut out = Outbox {
            ping: None,
            bye: self.bye_due.take().map(Message::Bye),
        };
        if self.state != State::Dead && due(self.ping_sent, now, PING_INTERVAL_MS) {
            out.ping = Some(Message::Ping { send_time: now });
            self.ping_sent = Some(now);
            if self.first_ping.is_none() {
                self.first_ping = Some(now);
            }
            self.counters.pings_sent = self.counters.pings_sent.saturating_add(1);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SID: u32 = 0x1234_5678;

    fn pkt(session_id: u32, msg: Message) -> Packet {
        Packet { session_id, msg }
    }

    fn ping(t: u32) -> Packet {
        pkt(SID, Message::Ping { send_time: t })
    }

    fn ping_times(l: &mut Liveness, from: u32, until: u32) -> Vec<u32> {
        (from..=until)
            .filter(|&t| l.poll_send(t).ping.is_some())
            .collect()
    }

    #[test]
    fn pings_once_per_second_from_the_start() {
        let mut l = Liveness::new(SID, 100);
        let mut got = ping_times(&mut l, 100, 2_099);
        l.on_packet(&ping(0), 2_100);
        got.extend(ping_times(&mut l, 2_100, 3_100));
        assert_eq!(got, vec![100, 1_100, 2_100, 3_100]);
        assert_eq!(l.counters().pings_sent, 4);
    }

    #[test]
    fn ping_is_answered_with_pong_carrying_the_same_time() {
        let mut l = Liveness::new(SID, 0);
        assert_eq!(
            l.on_packet(&ping(777_777), 5),
            Some(Message::Pong { send_time: 777_777 })
        );
    }

    #[test]
    fn pong_gives_rtt() {
        let mut l = Liveness::new(SID, 1_000);
        assert_eq!(l.rtt_ms(), None);
        let p = l.poll_send(1_000).ping;
        assert_eq!(p, Some(Message::Ping { send_time: 1_000 }));
        l.on_packet(&pkt(SID, Message::Pong { send_time: 1_000 }), 1_037);
        assert_eq!(l.rtt_ms(), Some(37));
        assert!(l.poll_send(2_000).ping.is_some());
        l.on_packet(&pkt(SID, Message::Pong { send_time: 2_000 }), 2_005);
        assert_eq!(l.rtt_ms(), Some(5));
        assert_eq!(l.counters().pongs_received, 2);
    }

    #[test]
    fn rtt_median_ignores_outliers_and_needs_three_pongs() {
        assert_eq!(median_ms(&[]), None);
        assert_eq!(median_ms(&[20, 20]), None, "2 個では出さない");
        assert_eq!(median_ms(&[30, 10, 20]), Some(20));
        assert_eq!(
            median_ms(&[10, 30, 20, 40]),
            Some(25),
            "偶数個は真ん中 2 つの平均"
        );
        assert_eq!(median_ms(&[24, 24, 300, 24, 24]), Some(24), "外れ値");
        // 同じ5個の平均は79 ms。1回の外れ値でこれだけ大きくなる。
        assert_eq!((24 * 4 + 300) / 5, 79);
        let mut l = Liveness::new(SID, 1_000);
        assert_eq!(l.rtt_median_us(), None);
        let mut t = 1_000;
        let pong = |l: &mut Liveness, t: &mut u32, rtt: u32| {
            assert!(l.poll_send(*t).ping.is_some());
            l.on_packet(&pkt(SID, Message::Pong { send_time: *t }), *t + rtt);
            *t += 1_000;
        };
        pong(&mut l, &mut t, 24);
        pong(&mut l, &mut t, 24);
        assert_eq!(l.rtt_median_us(), None, "2 個では出さない");
        pong(&mut l, &mut t, 300);
        assert_eq!(
            l.rtt_median_us(),
            Some(24_000),
            "3 個目の外れ値で動かない・µs"
        );
        for _ in 0..8 {
            pong(&mut l, &mut t, 40);
        }
        assert_eq!(l.rtt_median_us(), Some(40_000), "直近 8 個だけで決まる");
        assert_eq!(l.rtt_ms(), Some(40), "最後の 1 回は今までどおり");
    }

    #[test]
    fn rtt_max_needs_three_pongs_and_forgets_the_oldest_after_eight() {
        assert_eq!(max_ms(&[]), None);
        assert_eq!(max_ms(&[300, 20]), None, "2 個では出さない");
        assert_eq!(max_ms(&[5, 300, 20]), Some(300));
        let mut l = Liveness::new(SID, 1_000);
        let mut t = 1_000;
        let mut pong = |l: &mut Liveness, rtt: u32| {
            assert!(l.poll_send(t).ping.is_some());
            l.on_packet(&pkt(SID, Message::Pong { send_time: t }), t + rtt);
            t += 1_000;
        };
        pong(&mut l, 300);
        pong(&mut l, 4);
        assert_eq!(l.rtt_max_ms(), None, "2 個では出さない");
        pong(&mut l, 5);
        assert_eq!(l.rtt_max_ms(), Some(300));
        assert_eq!(l.rtt_median_us(), Some(5_000), "中央値は外れ値で動かない");
        for _ in 0..5 {
            pong(&mut l, 6);
        }
        assert_eq!(l.rtt_max_ms(), Some(300), "8 個目までは窓に残る");
        pong(&mut l, 6);
        assert_eq!(l.rtt_max_ms(), Some(6), "窓から外れた 300 は数えない");
    }

    #[test]
    fn pong_with_unknown_time_is_not_rtt() {
        let mut l = Liveness::new(SID, 1_000);
        l.on_packet(&pkt(SID, Message::Pong { send_time: 1_000 }), 1_000);
        assert_eq!(l.rtt_ms(), None);
        assert!(l.poll_send(1_000).ping.is_some());
        l.on_packet(&pkt(SID, Message::Pong { send_time: 999 }), 1_010);
        l.on_packet(&pkt(SID, Message::Pong { send_time: 1_500 }), 1_010);
        assert_eq!(l.rtt_ms(), None);
        assert_eq!(l.counters().bad_pong, 3);
        l.on_packet(&pkt(SID, Message::Pong { send_time: 1_000 }), 1_010);
        assert_eq!(l.rtt_ms(), Some(10));
    }

    #[test]
    fn pong_rtt_uses_the_receive_time_not_the_hand_over_time() {
        let mut l = Liveness::new(SID, 1_000);
        assert!(l.poll_send(1_000).ping.is_some());
        l.on_packet_at(&pkt(SID, Message::Pong { send_time: 1_000 }), 1_019, 1_003);
        assert_eq!(l.rtt_ms(), Some(3));
        assert!(l.poll_send(2_000).ping.is_some());
        l.on_packet(&pkt(SID, Message::Pong { send_time: 2_000 }), 2_017);
        assert_eq!(l.rtt_ms(), Some(17));
        for (now, rx) in [(2_020, 2_003), (2_050, 2_003)] {
            l.on_packet_at(&pkt(SID, Message::Pong { send_time: 2_000 }), now, rx);
            assert_eq!(l.rtt_ms(), Some(3), "渡した時刻 {now}");
        }
        // 何も届いていない長さは渡した時刻から数える。最後に渡したのは2050（受けたのは2003）なので61999ではまだ生きていて62050で切れる。
        l.poll_send(61_999);
        assert_eq!(l.state(), State::Alive);
        l.poll_send(62_050);
        assert_eq!(l.state(), State::Dead);
        // 受けた時刻より後に送ったことになるPONGは渡した時刻がその後でも往復の測定に使わない。
        let mut l = Liveness::new(SID, 1_000);
        assert!(l.poll_send(1_000).ping.is_some());
        l.on_packet_at(&pkt(SID, Message::Pong { send_time: 1_010 }), 1_020, 1_005);
        assert_eq!((l.rtt_ms(), l.counters().bad_pong), (None, 1));
    }

    #[test]
    fn silence_of_exactly_sixty_seconds_is_a_disconnect() {
        assert_eq!(SILENCE_LIMIT_MS, 60_000);
        let mut l = Liveness::new(SID, 0);
        l.poll_send(0);
        l.on_packet(&ping(0), 500);
        // 10秒では切れない。最小化して接続コードを渡す時間がある。
        assert_eq!(l.poll_send(10_500).bye, None);
        assert_eq!(l.poll_send(60_499).bye, None, "59 秒 999 では切れない");
        assert_eq!(l.state(), State::Alive);
        let o = l.poll_send(60_500);
        assert_eq!(o.bye, Some(Message::Bye(ByeReason::Disconnected)));
        assert_eq!(o.ping, None, "切れた後は PING も出さない");
        assert_eq!(l.state(), State::Dead);
        for t in [60_501, 61_500, 90_000] {
            assert_eq!(l.poll_send(t), Outbox::default());
        }
    }

    #[test]
    fn any_same_session_message_counts_as_heard() {
        let mut l = Liveness::new(SID, 0);
        l.on_packet(
            &pkt(
                SID,
                Message::Agree {
                    host_seat: crate::wire::Seat::P1,
                    delay: 2,
                    mode: crate::wire::Mode::Delay,
                    pick: crate::host_pick::Pick::NONE,
                },
            ),
            9_000,
        );
        assert_eq!(l.poll_send(68_999).bye, None);
        assert_eq!(
            l.poll_send(69_000).bye,
            Some(Message::Bye(ByeReason::Disconnected))
        );
    }

    #[test]
    fn packet_at_the_boundary_does_not_revive() {
        // 60000 msちょうどに届いたパケットより先に時間切れを見る（`handshake.rs`と同じ順）。
        let mut l = Liveness::new(SID, 0);
        assert_eq!(l.on_packet(&ping(1), 60_000), None);
        assert_eq!(l.state(), State::Dead);
        assert_eq!(l.counters().after_dead, 1);
        assert_eq!(
            l.poll_send(60_000).bye,
            Some(Message::Bye(ByeReason::Disconnected))
        );
    }

    #[test]
    fn wrong_session_is_not_heard() {
        let mut l = Liveness::new(SID, 0);
        for t in (1_000..SILENCE_LIMIT_MS).step_by(1_000) {
            assert_eq!(
                l.on_packet(&pkt(SID ^ 1, Message::Ping { send_time: t }), t),
                None
            );
        }
        assert_eq!(l.counters().wrong_session, 59);
        assert_eq!(l.poll_send(59_999).bye, None);
        assert_eq!(
            l.poll_send(60_000).bye,
            Some(Message::Bye(ByeReason::Disconnected))
        );
        let mut m = Liveness::new(SID, 0);
        for t in (1_000..SILENCE_LIMIT_MS).step_by(1_000) {
            m.on_packet(&ping(t), t);
        }
        assert_eq!(m.poll_send(60_000).bye, None);
        assert_eq!(m.state(), State::Alive);
    }

    #[test]
    fn close_sends_one_bye_then_answers_pings_with_bye() {
        let mut l = Liveness::new(SID, 0);
        assert!(l.poll_send(0).ping.is_some());
        l.close(ByeReason::Finished);
        assert_eq!(l.state(), State::Closing(ByeReason::Finished));
        let o = l.poll_send(10);
        assert_eq!(o.bye, Some(Message::Bye(ByeReason::Finished)));
        assert_eq!(l.poll_send(11).bye, None, "BYE は close ごとに 1 通");
        assert_eq!(
            l.on_packet(&ping(5), 20),
            Some(Message::Bye(ByeReason::Finished))
        );
        assert_eq!(
            l.on_packet(&pkt(SID, Message::Bye(ByeReason::Finished)), 30),
            None
        );
        assert_eq!(l.peer_bye(), Some(ByeReason::Finished));
        assert!(l.poll_send(1_000).ping.is_some());
        l.close(ByeReason::Desync);
        assert_eq!(l.state(), State::Closing(ByeReason::Finished));
        assert_eq!(l.poll_send(1_001).bye, None);
    }

    #[test]
    fn closed_side_goes_dead_without_a_second_bye() {
        let mut l = Liveness::new(SID, 0);
        l.close(ByeReason::Finished);
        assert_eq!(l.poll_send(0).bye, Some(Message::Bye(ByeReason::Finished)));
        assert_eq!(l.poll_send(60_000).bye, None);
        assert_eq!(l.state(), State::Dead);
        l.close(ByeReason::Cancelled);
        assert_eq!(l.poll_send(60_001), Outbox::default());
    }

    #[test]
    fn peer_bye_keeps_the_first_reason_and_stays_alive() {
        let mut l = Liveness::new(SID, 0);
        l.on_packet(&pkt(SID, Message::Bye(ByeReason::Finished)), 10);
        l.on_packet(&pkt(SID, Message::Bye(ByeReason::Desync)), 20);
        assert_eq!(l.peer_bye(), Some(ByeReason::Finished));
        assert_eq!(l.state(), State::Alive);
        assert_eq!(
            l.on_packet(&ping(3), 30),
            Some(Message::Pong { send_time: 3 })
        );
    }

    #[test]
    fn when_pongs_stop_the_side_that_only_pings_dies_sixty_seconds_after_the_last_pong() {
        // 相手のゲームのスレッドは止まっている。受信スレッドがPONGを返すだけでPINGもINPUTも来ない。
        let mut l = Liveness::new(SID, 0);
        let mut last_pong = 0;
        for t in (0..=6_000).step_by(1_000) {
            assert!(l.poll_send(t).ping.is_some(), "{t}");
            l.on_packet(&pkt(SID, Message::Pong { send_time: t }), t + 20);
            last_pong = t + 20;
        }
        // 相手の受信スレッドが古い心拍を見てPONGをやめた後もこちらはPINGを送り続ける。
        for t in (7_000..last_pong + SILENCE_LIMIT_MS).step_by(1_000) {
            assert!(l.poll_send(t).ping.is_some(), "{t}");
        }
        assert_eq!(l.poll_send(last_pong + SILENCE_LIMIT_MS - 1).bye, None);
        assert_eq!(l.state(), State::Alive);
        assert_eq!(
            l.poll_send(last_pong + SILENCE_LIMIT_MS).bye,
            Some(Message::Bye(ByeReason::Disconnected))
        );
        assert_eq!(l.state(), State::Dead);
    }

    #[test]
    fn pongs_alone_keep_the_link_alive_but_not_the_quiet_time() {
        let mut l = Liveness::new(SID, 0);
        l.on_packet(&ping(1), 500);
        assert_eq!(l.quiet_ms(500), 0);
        for t in (1_000..=30_000).step_by(1_000) {
            assert!(l.poll_send(t).ping.is_some());
            l.on_packet(&pkt(SID, Message::Pong { send_time: t }), t + 10);
        }
        assert_eq!(l.state(), State::Alive, "PONG が届く間は切れない");
        assert_eq!(l.quiet_ms(30_010), 29_510, "PONG で静かな時間が戻った");
        assert_eq!(l.silence_ms(30_010), 0);
        // PONG以外が1通届けば0に戻る。session_idの違うものは数えない。
        l.on_packet(&pkt(SID ^ 1, Message::Ping { send_time: 2 }), 30_100);
        assert_eq!(l.quiet_ms(30_100), 29_600);
        l.on_packet(&pkt(SID, Message::Bye(ByeReason::Finished)), 30_200);
        assert_eq!(l.quiet_ms(30_300), 100);
    }

    #[test]
    fn the_heartbeat_is_fresh_only_within_the_limit_and_never_before_the_first_beat() {
        assert!(!heartbeat_fresh(0, 0), "まだ書いていない");
        assert!(!heartbeat_fresh(0, 5), "まだ書いていない");
        assert!(heartbeat_fresh(1_000, 1_000));
        assert!(heartbeat_fresh(1_000, 1_000 + HEARTBEAT_LIMIT_MS - 1));
        assert!(!heartbeat_fresh(1_000, 1_000 + HEARTBEAT_LIMIT_MS));
        assert!(!heartbeat_fresh(1_000, 1_000 + 3_600_000));
        // 書いた時刻が読んだ側の時刻より少し先になった場合。
        assert!(heartbeat_fresh(1_005, 1_000));
        // 時計の折り返しをまたいでも同じ。
        let b = u32::MAX - 100;
        assert!(heartbeat_fresh(b, b.wrapping_add(HEARTBEAT_LIMIT_MS - 1)));
        assert!(!heartbeat_fresh(b, b.wrapping_add(HEARTBEAT_LIMIT_MS)));
    }

    #[test]
    fn clock_wraparound_does_not_disconnect() {
        let start = u32::MAX - 3_000;
        let mut l = Liveness::new(SID, start);
        l.on_packet(&ping(0), start.wrapping_add(5_000));
        assert_eq!(l.poll_send(start.wrapping_add(64_999)).bye, None);
        assert_eq!(l.state(), State::Alive);
        assert_eq!(
            l.poll_send(start.wrapping_add(65_000)).bye,
            Some(Message::Bye(ByeReason::Disconnected))
        );
    }
}
