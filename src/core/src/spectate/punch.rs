//! 穴あけ（NAT越え）の送信の予定。
//! 配信する側から観戦者の候補のアドレスへ小さいパケットを先に送る。自分のNATに通り道ができ、観戦者のJOINが届くようになる。

use std::net::SocketAddr;

use crate::candidate::{Candidates, MAX_CANDIDATES, same_endpoint};
use crate::link::Outlet;

// ============================ 穴あけ ============================

/// 穴あけのパケット。NATを通すためだけのもので受け取った側は捨てる。
/// 先頭が`HGRT`（`wire::MAGIC`）ではなくSTUNの形でもないのでほかのパケットと取り違えない。
pub const PUNCH_PACKET: [u8; 4] = *b"HGRp";
/// 穴あけを送る間隔（ms）。観戦者がJOINを送り直す間隔（250 ms）に近い値。NATの通り道が残る時間（UDPで普通は30秒以上）より十分短い。
pub const PUNCH_INTERVAL_MS: u32 = 200;
/// 1つの候補へ送る回数。最初の1通はすぐ送るので最後の1通は0.8秒後になる。
/// 観戦者は250 msごとにJOINを送るのでこの間に少なくとも3回は届く機会がある。
pub const PUNCH_ROUNDS: u8 = 5;

/// 観戦者の全部の候補へ[`PUNCH_INTERVAL_MS`]おきに[`PUNCH_ROUNDS`]回[`PUNCH_PACKET`]を送る予定。
/// 受信スレッドが周回ごとに[`PunchPlan::poll`]を呼ぶ。JOINが届いた候補は[`PunchPlan::stop_for`]で外す。確保しない。
#[derive(Debug, Clone, Copy)]
pub struct PunchPlan {
    /// 送る相手の候補。JOINが届いて止めたものと空きは`None`。
    targets: [Option<SocketAddr>; MAX_CANDIDATES],
    /// 送り終えた回数。
    round: u8,
    next_due: u32,
}

impl PunchPlan {
    pub fn new(cands: &Candidates, now: u32) -> Self {
        let mut targets = [None; MAX_CANDIDATES];
        for (t, c) in targets.iter_mut().zip(cands.as_slice()) {
            *t = Some(c.addr);
        }
        Self {
            targets,
            round: 0,
            next_due: now,
        }
    }

    /// 何も送らない予定。まだ相手が決まっていない枠の初期値に使う。
    pub fn none() -> Self {
        Self {
            targets: [None; MAX_CANDIDATES],
            round: PUNCH_ROUNDS,
            next_due: 0,
        }
    }

    /// 時刻になっていれば残っている候補の全部へ1通ずつ送る。戻り値は送った通数。
    /// 呼ばれるのが遅れても遅れた分をまとめて送らない。次に送るのは今から[`PUNCH_INTERVAL_MS`]後。
    pub fn poll<O: Outlet>(&mut self, now: u32, out: &mut O) -> usize {
        let reached = now.wrapping_sub(self.next_due) <= u32::MAX / 2;
        if self.round >= PUNCH_ROUNDS || !reached {
            return 0;
        }
        let mut sent = 0;
        for a in self.targets.iter().flatten() {
            out.send(*a, &PUNCH_PACKET);
            sent += 1;
        }
        self.round += 1;
        self.next_due = now.wrapping_add(PUNCH_INTERVAL_MS);
        sent
    }

    /// `from`からJOINが届いたのでその候補への穴あけを止める。
    /// 戻り値: 送っている途中の穴あけを止めたかどうか。全部の回数を送り終えた後ならfalse。
    pub fn stop_for(&mut self, from: SocketAddr) -> bool {
        let running = self.round < PUNCH_ROUNDS;
        let mut stopped = false;
        for t in self.targets.iter_mut() {
            if t.is_some_and(|a| same_endpoint(a, from)) {
                *t = None;
                stopped |= running;
            }
        }
        stopped
    }

    /// まだ送る候補の数。回数を送り終えていれば0。
    pub fn active(&self) -> usize {
        if self.round >= PUNCH_ROUNDS {
            return 0;
        }
        self.targets.iter().flatten().count()
    }

    /// もう送るものがないかどうか。
    pub fn is_done(&self) -> bool {
        self.active() == 0
    }

    pub fn rounds_sent(&self) -> u8 {
        self.round
    }
}
