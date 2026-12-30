//! 接続した後に対戦の成立を待つステートマシン。両者が「妖怪 対 妖怪」を選ぶと成立する。
//! 選んだことはREADY（type 20）で相手に知らせる。成立までは選択の同期・lockstep・CHECKを始めないので待つ間にほかのモードで遊べる。
//!
//! 使うのはゲーム内のメニューから接続する形（iniの`code_side = game`）だけ。`Link::set_match_gate`で有効にする。
//! ほかの形は接続した時点で成立したことにし、READYを1通も送らない。
//!
//! 決まり（「成立後の通信」はMENU・STEP_REQ・STEP・SELECT・INPUT・CHECK）:
//! - 選んだことは両者とも取り消せない。やめるときは接続を閉じる（BYE）
//! - READYの再送: 自分が選んだ後`READY_RESEND_MS`ごとに送る。成立しても相手から成立後の通信が届くまで続ける。すぐやめると自分のREADYを受け取れなかった相手だけが成立しないまま残る
//! - 時間切れ: 接続から`MATCH_WAIT_MS`たっても成立しなければ閉じる。成立した後は時間切れにならない
//! - ゲートのない相手: 成立後の通信が届いてから`NO_GATE_MS`たってもREADYが1通も届かなければ閉じる。待ち続けると相手だけが難易度の画面で止まる
//!
//! 閉じるときは`check_close`が理由を1回だけ返し、呼び手がBYE(取消)を送る。
//! 時刻はu32のms。値が一周しても差が正しくなるよう`wrapping_sub`で引く。確保しない。

use crate::handshake::due;
use crate::liveness::PING_INTERVAL_MS;

/// 接続してから成立を待つ長さ（ms）。10分。画面の文の分数もこの値から作る（`net_menu`）。
pub const MATCH_WAIT_MS: u32 = 10 * 60 * 1000;

/// READYを再送する間隔（ms）。生存確認（ping）と同じ。
pub const READY_RESEND_MS: u32 = PING_INTERVAL_MS;

/// 成立後の通信が届いてからREADYを待つ長さ（ms）。
/// 再送の間隔の3倍。相手がREADYを送っていれば1通目とその後の2回の再送が続けて失われない限り届く。
pub const NO_GATE_MS: u32 = 3 * READY_RESEND_MS;

/// 成立しないまま閉じた理由。画面に出す行と終わりの種類に使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoMatch {
    /// `MATCH_WAIT_MS`の間に成立しなかった。
    TimedOut,
    /// 相手がREADYを送らないまま成立後の通信を始めた。
    PeerHasNoGate,
    /// 成立の前に相手がBYE(取消)を送ってきた。`check_close`は返さない。呼び手（DLL）が使う。
    PeerLeft,
}

/// ログに出すREADYの数。`ready_dup`は届いたうちの2通目からの数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GateCounts {
    pub ready_sent: u32,
    pub ready_received: u32,
    pub ready_dup: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gate {
    /// 接続した時刻。時間切れをここから数える。
    since: u32,
    /// 自分が選んだかどうか。
    local: bool,
    /// 相手が選んだかどうか（READYが届いたかどうか）。
    peer: bool,
    /// 相手の成立後の通信が届いたかどうか。
    peer_post: bool,
    /// 相手の成立後の通信が最初に届いた時刻。`NO_GATE_MS`をここから数える。
    post_since: Option<u32>,
    /// 最後にREADYを送った時刻。
    last_sent: Option<u32>,
    /// 閉じた理由。閉じていなければ`None`。
    closed: Option<NoMatch>,
    counts: GateCounts,
}

impl Gate {
    pub fn new(now: u32) -> Gate {
        Gate {
            since: now,
            local: false,
            peer: false,
            peer_post: false,
            post_since: None,
            last_sent: None,
            closed: None,
            counts: GateCounts::default(),
        }
    }

    /// 自分が選んだことを記録する。戻り値: 初めてかどうか。trueなら呼び手はすぐ`poll_send`で1通目を送る。閉じた後は記録しない。
    pub fn set_local(&mut self) -> bool {
        if self.local || self.closed.is_some() {
            return false;
        }
        self.local = true;
        true
    }

    pub fn on_ready(&mut self) {
        self.counts.ready_received = self.counts.ready_received.saturating_add(1);
        if self.peer {
            self.counts.ready_dup = self.counts.ready_dup.saturating_add(1);
        }
        self.peer = true;
    }

    /// 相手の成立後の通信が届いた。相手はもう成立しているのでREADYの再送をやめる。
    /// 相手が選んだことにはしない。ここで選んだことにするとREADYを送らない相手とも成立してしまう。
    pub fn on_post(&mut self, now: u32) {
        self.peer_post = true;
        if self.post_since.is_none() {
            self.post_since = Some(now);
        }
    }

    pub fn local(&self) -> bool {
        self.local
    }

    pub fn peer(&self) -> bool {
        self.peer
    }

    pub fn matched(&self) -> bool {
        self.local && self.peer
    }

    pub fn expired(&self) -> bool {
        self.closed == Some(NoMatch::TimedOut)
    }

    pub fn closed(&self) -> Option<NoMatch> {
        self.closed
    }

    /// 今READYを送るかどうか。trueを返したら送ったものとして数える。
    /// 送るのは自分が選んだ後、相手の成立後の通信が届くまで。1通目はすぐ送り、その後は`READY_RESEND_MS`ごとに送る。
    /// 閉じた後は送らない。
    pub fn poll_send(&mut self, now: u32) -> bool {
        if !self.local || self.peer_post || self.closed.is_some() {
            return false;
        }
        let send = due(self.last_sent, now, READY_RESEND_MS);
        if send {
            self.last_sent = Some(now);
            self.counts.ready_sent = self.counts.ready_sent.saturating_add(1);
        }
        send
    }

    /// 閉じるときが来たら理由を1回だけ返す。成立した後は返さない。
    /// 時間切れと重なったらゲートのない相手の方を返す。原因がより具体的なため。
    pub fn check_close(&mut self, now: u32) -> Option<NoMatch> {
        if self.closed.is_some() || self.matched() {
            return None;
        }
        let no_gate = !self.peer
            && self
                .post_since
                .is_some_and(|t| now.wrapping_sub(t) >= NO_GATE_MS);
        let why = if no_gate {
            NoMatch::PeerHasNoGate
        } else if now.wrapping_sub(self.since) >= MATCH_WAIT_MS {
            NoMatch::TimedOut
        } else {
            return None;
        };
        self.closed = Some(why);
        Some(why)
    }

    /// 時間切れまでの残り（ms）。成立した後と閉じた後は0。
    pub fn left_ms(&self, now: u32) -> u32 {
        if self.matched() || self.closed.is_some() {
            return 0;
        }
        MATCH_WAIT_MS.saturating_sub(now.wrapping_sub(self.since))
    }

    pub fn counts(&self) -> GateCounts {
        self.counts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_both_choosing_matches() {
        for (l, p, want) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, true, true),
        ] {
            let mut g = Gate::new(100);
            if p {
                g.on_ready();
            }
            if l {
                g.set_local();
            }
            assert_eq!(g.matched(), want, "local {l} peer {p}");
            let mut g = Gate::new(100);
            if l {
                g.set_local();
            }
            if p {
                g.on_ready();
            }
            assert_eq!(g.matched(), want, "（逆の順）local {l} peer {p}");
        }
    }

    #[test]
    fn the_flags_are_monotonic_and_duplicates_change_nothing() {
        let mut g = Gate::new(0);
        assert!(g.set_local());
        assert!(!g.set_local(), "2 回目は初めてでない");
        assert!(g.local());
        g.on_ready();
        g.on_ready();
        g.on_ready();
        assert!(g.peer() && g.matched());
        assert_eq!(g.counts().ready_received, 3);
        assert_eq!(g.counts().ready_dup, 2);
    }

    #[test]
    fn ready_is_sent_at_once_then_resent_until_the_peer_moves_on() {
        let mut g = Gate::new(0);
        for t in [0, 500, 5_000] {
            assert!(!g.poll_send(t), "選ぶ前は送らない（{t} ms）");
        }
        g.set_local();
        assert!(g.poll_send(7_000), "選んだ瞬間に 1 通目");
        assert!(!g.poll_send(7_000));
        assert!(!g.poll_send(7_000 + READY_RESEND_MS - 1), "間隔の手前");
        assert!(
            g.poll_send(7_000 + READY_RESEND_MS),
            "間隔ちょうどで送り直す"
        );
        g.on_ready();
        assert!(g.matched());
        assert!(g.poll_send(7_000 + 2 * READY_RESEND_MS));
        g.on_post(7_000 + 2 * READY_RESEND_MS);
        assert!(!g.poll_send(7_000 + 3 * READY_RESEND_MS));
        assert!(!g.poll_send(7_000 + 30 * READY_RESEND_MS));
        assert_eq!(g.counts().ready_sent, 3);
    }

    #[test]
    fn the_wait_expires_once_at_ten_minutes_unless_matched() {
        assert_eq!(MATCH_WAIT_MS, 600_000, "10 分（メインが決めた値）");
        for since in [5u32, u32::MAX - 100_000] {
            let mut g = Gate::new(since);
            g.set_local();
            assert_eq!(g.check_close(since.wrapping_add(MATCH_WAIT_MS - 1)), None);
            assert_eq!(g.left_ms(since.wrapping_add(MATCH_WAIT_MS - 1)), 1);
            assert_eq!(
                g.check_close(since.wrapping_add(MATCH_WAIT_MS)),
                Some(NoMatch::TimedOut),
                "since {since}"
            );
            assert_eq!(
                g.check_close(since.wrapping_add(MATCH_WAIT_MS + 1)),
                None,
                "2 回目は言わない"
            );
            assert!(g.expired());
            assert_eq!(g.closed(), Some(NoMatch::TimedOut));
            assert!(!g.poll_send(since.wrapping_add(MATCH_WAIT_MS + 5_000)));
            g.on_ready();
            assert!(!g.set_local());
            assert_eq!(g.left_ms(since.wrapping_add(MATCH_WAIT_MS)), 0);
        }
        let mut g = Gate::new(0);
        g.set_local();
        g.on_ready();
        assert_eq!(g.check_close(MATCH_WAIT_MS * 3), None);
        assert!(!g.expired());
        let mut g = Gate::new(0);
        assert_eq!(g.left_ms(60_000), MATCH_WAIT_MS - 60_000);
        assert_eq!(g.check_close(MATCH_WAIT_MS), Some(NoMatch::TimedOut));
    }

    #[test]
    fn a_peer_sending_post_match_traffic_without_ready_is_closed_after_three_seconds() {
        assert_eq!(NO_GATE_MS, 3_000, "送り直しの 3 倍（メインが決めた目安）");
        for (since, local) in [(5u32, true), (u32::MAX - 1_000, false)] {
            let mut g = Gate::new(since);
            if local {
                g.set_local();
                assert!(g.poll_send(since));
            }
            let first = since.wrapping_add(40_000);
            g.on_post(first);
            for k in 1..NO_GATE_MS / 16 {
                g.on_post(first.wrapping_add(k * 16));
            }
            assert_eq!(g.check_close(first.wrapping_add(NO_GATE_MS - 1)), None);
            assert!(g.left_ms(first.wrapping_add(NO_GATE_MS - 1)) > 0);
            assert_eq!(
                g.check_close(first.wrapping_add(NO_GATE_MS)),
                Some(NoMatch::PeerHasNoGate),
                "since {since} local {local}"
            );
            assert_eq!(g.check_close(first.wrapping_add(NO_GATE_MS + 1)), None);
            assert_eq!(g.closed(), Some(NoMatch::PeerHasNoGate));
            assert!(!g.expired(), "時間切れと取り違えた");
            assert!(!g.matched());
            assert!(!g.poll_send(first.wrapping_add(NO_GATE_MS + 5_000)));
            assert_eq!(g.left_ms(first.wrapping_add(NO_GATE_MS)), 0);
            if !local {
                assert!(!g.set_local(), "閉じた後は選べない");
            }
        }
    }

    #[test]
    fn a_peer_whose_ready_arrives_late_or_was_seen_is_not_closed_as_gateless() {
        let mut g = Gate::new(0);
        g.set_local();
        g.on_post(10_000);
        assert_eq!(g.check_close(10_000 + 2 * READY_RESEND_MS - 1), None);
        g.on_ready();
        assert!(g.matched());
        assert_eq!(g.check_close(10_000 + 10 * NO_GATE_MS), None);
        assert_eq!(g.closed(), None);
        // READYを1通でも受けていれば成立後の通信が届いてもゲートのない相手とはみなさない。
        let mut g = Gate::new(0);
        g.on_ready();
        g.on_post(1_000);
        assert_eq!(g.check_close(1_000 + 10 * NO_GATE_MS), None);
        assert!(!g.matched());
        let mut g = Gate::new(0);
        g.set_local();
        assert_eq!(g.check_close(NO_GATE_MS * 2), None);
    }
}
