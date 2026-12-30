//! リプレイの印に書くマッチの記録を試合中に集める。集めるのはラウンドごとの結果と通信の様子。
//! 1. 試合中（ゲームのスレッド）: 毎tickのpingとラウンドが終わったtickの値を`MatchLog`にためる
//! 2. 保存時（ゲームのスレッド）: `MatchSummary`（固定長のコピー）にして保管庫のスレッドへ渡す
//! 3. 印を作るとき（保管庫のスレッド）: `MatchSummary::detail`でラウンドごとの数と勝者を計算する
//!
//! ゲームのカウンタはマッチを通して増え続ける。1では累計のまま持ち、3で前のラウンドとの差を取る。
//! ゲームのスレッドで使う部分は確保もパニックもしない。
//!
//! rollbackでは確定したtickの後だけ`RoundLog::observe`を呼ぶこと。予測のtickで終わったラウンドは巻き戻しで消えることがあるため。
//! 消えたラウンドを記録していた場合は、ラウンドの数が減ったときに捨てる。同じラウンドが終わり直したら上書きする。
#![forbid(unsafe_code)]

use crate::replay_detail::{CommSummary, MatchDetail, RoundRec, SyncKind, Winner};

/// 記録するラウンドの上限。超えた分は数だけ数える。
/// ゲームのMatchは2本先取（`0x0041AFBA`）なので最大3ラウンド。ほかのツールで本数を変えても4本先取まで記録できる。
pub const MAX_ROUNDS: usize = 7;
/// pingの度数表の長さ。1 msごとに数え、最後の枠は255 ms以上をまとめる。
pub const PING_BUCKETS: usize = 256;

/// ラウンドが終わったtickの片方のサイドの値。ライフとスコアはその時点の値、カウンタはマッチを通した累計。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SideSnap {
    pub life: u32,
    /// C2とC3を撃った数（Playerの`spell_attacks`）。
    pub c23: u32,
    /// ボスアタックの数（`boss_attacks`）。
    pub boss: u32,
    /// リバーサルの数（`boss_reversals`）。ボスアタックの数にも含まれる。
    pub rev: u32,
    /// ゲーム内部のスコア。画面に出る値はこの10倍。
    pub score: u32,
}

/// ラウンドが終わったtick（境目）の値。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Boundary {
    /// ラウンドの経過フレーム（ゲームの`round_frames`）。終わった後の演出の間も増えるので境目のtickで読む。
    pub frames: u32,
    /// 1P・2Pの勝ち数。このラウンドの勝者の分も増えた後の値。
    pub wins: [u32; 2],
    /// 1P・2Pの値。読めなかったサイドは`None`。
    pub side: [Option<SideSnap>; 2],
}

/// 終わったラウンドの境目の値を順に並べる。`slots[0]`が1ラウンド目。
#[derive(Debug, Clone, Copy)]
pub struct RoundLog {
    slots: [Option<Boundary>; MAX_ROUNDS],
    /// 最後に見た`completed_rounds`（終わったラウンドの数）。
    seen: u32,
}

impl Default for RoundLog {
    fn default() -> Self {
        Self::new()
    }
}

impl RoundLog {
    pub const fn new() -> Self {
        RoundLog {
            slots: [None; MAX_ROUNDS],
            seen: 0,
        }
    }

    /// マッチの始まりに空にする。`completed`は今の`completed_rounds`（ふつう0）。
    pub fn start_at(&mut self, completed: u32) {
        *self = RoundLog::new();
        self.seen = completed;
    }

    /// 毎tick呼ぶ。`completed`は今の`completed_rounds`。`read`は今のtickの値を境目として読む処理。
    /// - 増えた: ラウンドが終わったtick。`read`を呼び、そのラウンドの枠に入れる。もう入っていれば上書きする
    /// - 減った: 巻き戻しで境目が消えたか次のマッチに入った。その数より後ろの枠を捨てる
    /// - 同じ: 何もしない。ほとんどのtickはこの比較1回だけで終わる
    pub fn observe(&mut self, completed: u32, read: impl FnOnce() -> Boundary) {
        use core::cmp::Ordering;
        match completed.cmp(&self.seen) {
            Ordering::Equal => {}
            Ordering::Greater => {
                let b = read();
                // ここではcompletedは1以上。
                let idx = usize::try_from(completed - 1).unwrap_or(usize::MAX);
                if let Some(slot) = self.slots.get_mut(idx) {
                    *slot = Some(b);
                }
                self.seen = completed;
            }
            Ordering::Less => {
                for (i, slot) in self.slots.iter_mut().enumerate() {
                    if u32::try_from(i).map_or(true, |i| i >= completed) {
                        *slot = None;
                    }
                }
                self.seen = completed;
            }
        }
    }

    /// 上限を超えて記録できなかったラウンドの数。巻き戻しでラウンドの数が減ればこの値も減る。
    pub fn dropped(&self) -> u32 {
        self.seen.saturating_sub(MAX_ROUNDS as u32)
    }

    /// 1ラウンド目から順に返す。記録が抜けたラウンドがあればその手前まで。
    pub fn boundaries(&self) -> impl Iterator<Item = &Boundary> {
        self.slots.iter().map_while(Option::as_ref)
    }

    pub fn seen(&self) -> u32 {
        self.seen
    }
}

/// pingのサンプルの度数表。サンプルを全部持たずに中央値と最大値を出す。
#[derive(Debug, Clone, Copy)]
pub struct CommTally {
    hist: [u32; PING_BUCKETS],
    samples: u32,
    max: u32,
}

impl Default for CommTally {
    fn default() -> Self {
        Self::new()
    }
}

impl CommTally {
    pub const fn new() -> Self {
        CommTally {
            hist: [0; PING_BUCKETS],
            samples: 0,
            max: 0,
        }
    }

    pub fn sample(&mut self, ms: u32) {
        let b = usize::try_from(ms).map_or(PING_BUCKETS - 1, |m| m.min(PING_BUCKETS - 1));
        if let Some(c) = self.hist.get_mut(b) {
            *c = c.saturating_add(1);
        }
        self.samples = self.samples.saturating_add(1);
        self.max = self.max.max(ms);
    }

    pub fn samples(&self) -> u32 {
        self.samples
    }

    pub fn max(&self) -> Option<u32> {
        (self.samples > 0).then_some(self.max)
    }

    /// 中央値（ms）。偶数個なら真ん中の2つの小さい方。255 ms以上は255になる。サンプルがなければ`None`。
    pub fn median(&self) -> Option<u32> {
        if self.samples == 0 {
            return None;
        }
        let want = self.samples.div_ceil(2);
        let mut acc = 0u32;
        for (ms, c) in self.hist.iter().enumerate() {
            acc = acc.saturating_add(*c);
            if acc >= want {
                return u32::try_from(ms).ok();
            }
        }
        // ここに来るのはサンプルの数が`u32`の上限に達したときだけ。
        Some(self.max)
    }
}

/// 通信の累計（接続してからの合計）。マッチの分は`MatchLog::start`のときの値との差で出す。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NetTotals {
    /// 相手の入力を待って止まった数。数え方は同期方式で違うので比べられない。
    /// delay方式: 描画だけにしたフレームの数 / rollback: 入力の地点で待った回数（1フレームに何度も数えうる）
    pub stalls: u64,
    /// 進め直しの回数。
    pub rewinds: u64,
    /// 進め直しで余分に進めたtickの数。
    pub resim_ticks: u64,
}

/// 毎tick受け取る通信の状態。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NetSample {
    /// 今の同期方式がrollbackかどうか。
    pub rollback: bool,
    /// この接続の何マッチ目か（1から）。
    /// マッチの最初のtickでは前のマッチの番号のまま。番号が進むのはその後のマッチ開始のフックなので毎tick受け取って上書きする。
    pub match_no: u32,
    pub totals: NetTotals,
}

/// 通信の記録。`base`は最初に受け取った累計、`last`は最後に受け取った累計。
#[derive(Debug, Clone, Copy)]
struct NetPart {
    rollback: bool,
    match_no: u32,
    base: NetTotals,
    last: NetTotals,
}

impl NetPart {
    fn from_first(s: NetSample) -> NetPart {
        NetPart {
            rollback: s.rollback,
            match_no: s.match_no,
            base: s.totals,
            last: s.totals,
        }
    }
}

/// 1マッチ分の記録。
#[derive(Debug, Clone, Copy)]
pub struct MatchLog {
    started: bool,
    start_utc: u64,
    net: Option<NetPart>,
    rounds: RoundLog,
    ping: CommTally,
}

impl Default for MatchLog {
    fn default() -> Self {
        Self::new()
    }
}

impl MatchLog {
    pub const fn new() -> Self {
        MatchLog {
            started: false,
            start_utc: 0,
            net: None,
            rounds: RoundLog::new(),
            ping: CommTally::new(),
        }
    }

    /// 新しいマッチに入ったときに前のマッチの記録を捨てる。
    pub fn begin_seg(&mut self) {
        *self = MatchLog::new();
    }

    /// 記録を始めたかどうか。`start`を呼ぶまではpingもラウンドも記録しない。
    pub fn is_started(&self) -> bool {
        self.started
    }

    /// 読み込みが終わった最初のtickに1回呼ぶ。
    /// `utc`: マッチの開始時刻（UNIX秒） / `completed`: 今の`completed_rounds`（ふつう0） / `net`: ネット対戦なら今の通信の状態。累計の差を取る基準になる
    pub fn start(&mut self, utc: u64, completed: u32, net: Option<NetSample>) {
        *self = MatchLog::new();
        self.started = true;
        self.start_utc = utc;
        self.rounds.start_at(completed);
        self.net = net.map(NetPart::from_first);
    }

    /// 毎tick呼ぶ。`ping_ms`は最後に測った往復の時間。`net`はネット対戦のときだけ渡す。
    pub fn sample(&mut self, ping_ms: Option<u32>, net: Option<NetSample>) {
        if !self.started {
            return;
        }
        if let Some(p) = ping_ms {
            self.ping.sample(p);
        }
        if let Some(s) = net {
            match self.net.as_mut() {
                Some(n) => {
                    n.rollback = s.rollback;
                    n.match_no = s.match_no;
                    n.last = s.totals;
                }
                None => self.net = Some(NetPart::from_first(s)),
            }
        }
    }

    /// ラウンドが終わったかどうかを調べて記録する（`RoundLog::observe`）。`start`の前は何もしない。
    pub fn observe_rounds(&mut self, completed: u32, read: impl FnOnce() -> Boundary) {
        if self.started {
            self.rounds.observe(completed, read);
        }
    }

    pub fn rounds(&self) -> &RoundLog {
        &self.rounds
    }

    pub fn summary(&self) -> MatchSummary {
        let mut rounds = [None; MAX_ROUNDS];
        for (dst, src) in rounds.iter_mut().zip(self.rounds.boundaries()) {
            *dst = Some(*src);
        }
        let clamp = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
        MatchSummary {
            start_utc: self.started.then_some(self.start_utc),
            net: self.net.map(|n| NetSummary {
                rollback: n.rollback,
                match_no: n.match_no,
                ping: self.ping.median().zip(self.ping.max()),
                stalls: clamp(n.last.stalls.saturating_sub(n.base.stalls)),
                rewinds: clamp(n.last.rewinds.saturating_sub(n.base.rewinds)),
                resim_ticks: clamp(n.last.resim_ticks.saturating_sub(n.base.resim_ticks)),
            }),
            rounds,
            rounds_dropped: self.rounds.dropped(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetSummary {
    pub rollback: bool,
    pub match_no: u32,
    /// （中央値, 最大）ms。サンプルがなければ`None`。
    pub ping: Option<(u32, u32)>,
    pub stalls: u32,
    pub rewinds: u32,
    pub resim_ticks: u32,
}

/// マッチの記録の固定長のコピー。保存時にゲームのスレッドから保管庫のスレッドへ渡す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchSummary {
    pub start_utc: Option<u64>,
    /// ネット対戦のときだけ。ひとりのときと観戦者は`None`。
    pub net: Option<NetSummary>,
    /// `[0]`が1ラウンド目。記録が抜けたラウンドがあればその手前まで。
    pub rounds: [Option<Boundary>; MAX_ROUNDS],
    /// 上限を超えて記録できなかったラウンドの数。
    pub rounds_dropped: u32,
}

impl MatchSummary {
    pub const EMPTY: MatchSummary = MatchSummary {
        start_utc: None,
        net: None,
        rounds: [None; MAX_ROUNDS],
        rounds_dropped: 0,
    };

    /// リプレイの印に書く形にする。`build`はこのツールのビルド番号（`update::BUILD_NUMBER`）。
    pub fn detail(&self, build: u32) -> MatchDetail {
        let bs: Vec<Boundary> = self.rounds.iter().map_while(|b| *b).collect();
        MatchDetail {
            sync: self.net.map(|n| {
                if n.rollback {
                    SyncKind::Rollback
                } else {
                    SyncKind::Delay
                }
            }),
            build: Some(build),
            start_utc: self.start_utc,
            match_no: self.net.map(|n| n.match_no),
            comm: self.net.map(|n| CommSummary {
                ping_median_ms: n.ping.map(|p| p.0),
                ping_max_ms: n.ping.map(|p| p.1),
                stalls: n.stalls,
                rewinds: n.rewinds,
                resim_ticks: n.resim_ticks,
            }),
            rounds: round_records(&bs),
            rounds_dropped: self.rounds_dropped,
            charge: None,
        }
    }
}

/// 境目の値からラウンドごとの記録を作る。
/// - 勝者: 前の境目より勝ち数が増えたサイド。片方に決まらなければ`Unknown`
/// - カウンタ: 前の境目との差。前の境目でそのサイドが読めていなければ`None`
/// - ライフとスコア: 境目の値のまま（スコアは10倍して画面の値にする）
pub fn round_records(bs: &[Boundary]) -> Vec<RoundRec> {
    let mut out = Vec::with_capacity(bs.len());
    for (k, b) in bs.iter().enumerate() {
        let prev = k.checked_sub(1).and_then(|p| bs.get(p));
        let prev_wins = prev.map_or([0, 0], |p| p.wins);
        let winner = match (b.wins[0] > prev_wins[0], b.wins[1] > prev_wins[1]) {
            (true, false) => Winner::P1,
            (false, true) => Winner::P2,
            _ => Winner::Unknown,
        };
        // 1ラウンド目の前の累計は0。Playerはマッチの始まりに作られ、カウンタは0から始まる。
        let before = |i: usize| -> Option<SideSnap> {
            match prev {
                None => Some(SideSnap::default()),
                Some(p) => p.side[i],
            }
        };
        let diff = |i: usize, pick: fn(&SideSnap) -> u32| -> Option<u32> {
            let cur = pick(&b.side[i]?);
            let was = pick(&before(i)?);
            // 累計が減っていればPlayerが作り直されている。0から数え直した値なので差を取らずに使う。
            Some(if cur >= was { cur - was } else { cur })
        };
        let at = |i: usize, pick: fn(&SideSnap) -> u32| b.side[i].as_ref().map(pick);
        out.push(RoundRec {
            frames: b.frames,
            winner,
            life: [at(0, |s| s.life), at(1, |s| s.life)],
            c23: [diff(0, |s| s.c23), diff(1, |s| s.c23)],
            boss: [diff(0, |s| s.boss), diff(1, |s| s.boss)],
            rev: [diff(0, |s| s.rev), diff(1, |s| s.rev)],
            score: [
                at(0, |s| s.score).map(|v| u64::from(v) * SCORE_FACTOR),
                at(1, |s| s.score).map(|v| u64::from(v) * SCORE_FACTOR),
            ],
        });
    }
    out
}

/// ゲーム内部のスコアを画面に出る値にする倍率。
pub const SCORE_FACTOR: u64 = 10;

// ---- `MatchSummary`とワードの列の変換。スレッドの間はアトミック変数の列（`Handoff`）で渡すため ----
// 並び: 先頭の10ワード、続けて1ラウンドごとに16ワード（あるかどうか・フレーム・勝ち数2つ・サイドごとに6ワード）。

const SIDE_WORDS: usize = 6;
const BOUNDARY_WORDS: usize = 4 + 2 * SIDE_WORDS;
const SUMMARY_HEAD_WORDS: usize = 10;
pub const SUMMARY_WORDS: usize = SUMMARY_HEAD_WORDS + MAX_ROUNDS * BOUNDARY_WORDS;

// 先頭のワードのフラグ。開始時刻・通信の記録・pingがあるかどうかと、同期方式がrollbackかどうか。
const F_START: u32 = 1;
const F_NET: u32 = 1 << 1;
const F_ROLLBACK: u32 = 1 << 2;
const F_PING: u32 = 1 << 3;

impl MatchSummary {
    pub fn to_words(&self) -> [u32; SUMMARY_WORDS] {
        let mut w = [0u32; SUMMARY_WORDS];
        let n = self.net;
        let flag = |on: bool, bit: u32| if on { bit } else { 0 };
        w[0] = flag(self.start_utc.is_some(), F_START)
            | flag(n.is_some(), F_NET)
            | flag(n.is_some_and(|n| n.rollback), F_ROLLBACK)
            | flag(n.is_some_and(|n| n.ping.is_some()), F_PING);
        let t = self.start_utc.unwrap_or(0);
        w[1] = t as u32;
        w[2] = (t >> 32) as u32;
        if let Some(n) = n {
            w[3] = n.match_no;
            let (med, max) = n.ping.unwrap_or((0, 0));
            w[4] = med;
            w[5] = max;
            w[6] = n.stalls;
            w[7] = n.rewinds;
            w[8] = n.resim_ticks;
        }
        w[9] = self.rounds_dropped;
        for (i, b) in self.rounds.iter().enumerate() {
            let Some(b) = b else { continue };
            let o = SUMMARY_HEAD_WORDS + i * BOUNDARY_WORDS;
            w[o] = 1;
            w[o + 1] = b.frames;
            w[o + 2] = b.wins[0];
            w[o + 3] = b.wins[1];
            for (s, snap) in b.side.iter().enumerate() {
                let Some(snap) = snap else { continue };
                let p = o + 4 + s * SIDE_WORDS;
                w[p] = 1;
                w[p + 1] = snap.life;
                w[p + 2] = snap.c23;
                w[p + 3] = snap.boss;
                w[p + 4] = snap.rev;
                w[p + 5] = snap.score;
            }
        }
        w
    }

    pub fn from_words(w: &[u32; SUMMARY_WORDS]) -> MatchSummary {
        let f = w[0];
        let net = (f & F_NET != 0).then(|| NetSummary {
            rollback: f & F_ROLLBACK != 0,
            match_no: w[3],
            ping: (f & F_PING != 0).then_some((w[4], w[5])),
            stalls: w[6],
            rewinds: w[7],
            resim_ticks: w[8],
        });
        let mut rounds = [None; MAX_ROUNDS];
        for (i, slot) in rounds.iter_mut().enumerate() {
            let o = SUMMARY_HEAD_WORDS + i * BOUNDARY_WORDS;
            if w[o] == 0 {
                continue;
            }
            let side = |s: usize| {
                let p = o + 4 + s * SIDE_WORDS;
                (w[p] != 0).then(|| SideSnap {
                    life: w[p + 1],
                    c23: w[p + 2],
                    boss: w[p + 3],
                    rev: w[p + 4],
                    score: w[p + 5],
                })
            };
            *slot = Some(Boundary {
                frames: w[o + 1],
                wins: [w[o + 2], w[o + 3]],
                side: [side(0), side(1)],
            });
        }
        MatchSummary {
            start_utc: (f & F_START != 0).then(|| u64::from(w[1]) | u64::from(w[2]) << 32),
            net,
            rounds,
            rounds_dropped: w[9],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(life: u32, c23: u32, boss: u32, rev: u32, score: u32) -> Option<SideSnap> {
        Some(SideSnap {
            life,
            c23,
            boss,
            rev,
            score,
        })
    }

    /// 偽のゲーム。1 tickごとに`round_frames`が進む。
    /// ラウンドが終わった後も`round_frames`とカウンタは動き続ける（本物は結果の演出の間に約189フレーム進む）。
    struct FakeGame {
        tick: u32,
        frames: u32,
        completed: u32,
        wins: [u32; 2],
        c23: [u32; 2],
        life: [u32; 2],
    }

    impl FakeGame {
        fn new() -> Self {
            FakeGame {
                tick: 0,
                frames: 0,
                completed: 0,
                wins: [0; 2],
                c23: [0; 2],
                life: [10; 2],
            }
        }

        fn boundary(&self) -> Boundary {
            Boundary {
                frames: self.frames,
                wins: self.wins,
                side: [
                    snap(self.life[0], self.c23[0], 0, 0, 100),
                    snap(self.life[1], self.c23[1], 0, 0, 50),
                ],
            }
        }

        /// 1 tick進める。`winner`があればこのtickでラウンドが終わる。
        fn step(&mut self, winner: Option<usize>) {
            self.tick += 1;
            self.frames += 1;
            if let Some(w) = winner {
                self.completed += 1;
                self.wins[w] += 1;
                self.life[1 - w] = 0;
            } else if self.completed > 0 {
                // 境目の後に動くカウンタ。
                self.c23[0] += 1;
            }
        }
    }

    #[test]
    fn reads_the_value_of_the_tick_where_the_count_rose_and_not_a_later_one() {
        let mut g = FakeGame::new();
        let mut log = RoundLog::new();
        let mut reads = 0;
        for t in 0..30 {
            g.step((t == 9).then_some(0));
            let b = g.boundary();
            let c = g.completed;
            log.observe(c, || {
                reads += 1;
                b
            });
        }
        assert_eq!(reads, 1, "増えたときの 1 回だけ読む");
        let got: Vec<_> = log.boundaries().collect();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].frames, 10, "境目の tick（10 tick 目）の値");
        assert_eq!(
            got[0].side[0].unwrap().c23,
            0,
            "後の tick のカウンタではない"
        );
        assert_eq!(got[0].wins, [1, 0]);
    }

    #[test]
    fn equal_and_flat_counts_cost_no_read() {
        let mut log = RoundLog::new();
        for _ in 0..1000 {
            log.observe(0, || panic!("読まない"));
        }
        log.observe(1, Boundary::default);
        for _ in 0..1000 {
            log.observe(1, || panic!("読まない"));
        }
        assert_eq!(log.boundaries().count(), 1);
    }

    #[test]
    fn counters_are_differences_of_cumulative_values_and_winners_follow_the_wins() {
        let b =
            |frames, wins, s0: (u32, u32, u32, u32, u32), s1: (u32, u32, u32, u32, u32)| Boundary {
                frames,
                wins,
                side: [
                    snap(s0.0, s0.1, s0.2, s0.3, s0.4),
                    snap(s1.0, s1.1, s1.2, s1.3, s1.4),
                ],
            };
        let bs = [
            b(3000, [1, 0], (4, 2, 1, 0, 1000), (0, 1, 0, 0, 800)),
            b(2400, [1, 1], (0, 5, 3, 1, 2500), (6, 1, 2, 1, 1900)),
            b(1800, [2, 1], (2, 6, 3, 1, 3100), (0, 4, 2, 1, 2000)),
        ];
        let r = round_records(&bs);
        assert_eq!(r.len(), 3);
        assert_eq!(
            [r[0].winner, r[1].winner, r[2].winner],
            [Winner::P1, Winner::P2, Winner::P1]
        );
        // 1ラウンド目は累計そのまま、2ラウンド目以降は差。
        assert_eq!(r[0].c23, [Some(2), Some(1)]);
        assert_eq!(r[1].c23, [Some(3), Some(0)]);
        assert_eq!(r[2].c23, [Some(1), Some(3)]);
        assert_eq!(r[1].boss, [Some(2), Some(2)]);
        assert_eq!(r[2].boss, [Some(0), Some(0)]);
        assert_eq!(r[1].rev, [Some(1), Some(1)]);
        assert_eq!(r[2].rev, [Some(0), Some(0)]);
        // ライフとスコアは境目の値のまま（スコアは画面の値 = 内部 × 10）。
        assert_eq!(r[1].life, [Some(0), Some(6)]);
        assert_eq!(r[2].score, [Some(31_000), Some(20_000)]);
        assert_eq!([r[0].frames, r[2].frames], [3000, 1800]);
    }

    #[test]
    fn a_missing_previous_side_makes_the_difference_unknown_but_not_the_rest() {
        let full = Boundary {
            frames: 100,
            wins: [1, 0],
            side: [snap(1, 2, 0, 0, 5), snap(2, 3, 0, 0, 6)],
        };
        let cur = Boundary {
            frames: 200,
            wins: [2, 0],
            side: [snap(3, 4, 0, 0, 7), snap(4, 5, 0, 0, 8)],
        };
        let prev_gap = Boundary {
            side: [None, snap(2, 3, 0, 0, 6)],
            ..full
        };
        let r = round_records(&[prev_gap, cur]);
        assert_eq!(
            r[0].c23,
            [None, Some(3)],
            "1 ラウンド目の 1P は席が読めていない"
        );
        assert_eq!(r[1].c23, [None, Some(2)], "前が読めない席の差は不明");
        assert_eq!(r[1].life, [Some(3), Some(4)], "ライフは境目の値で出る");
    }

    #[test]
    fn a_counter_that_went_down_is_taken_as_this_rounds_value() {
        let a = Boundary {
            wins: [1, 0],
            side: [snap(1, 5, 4, 2, 0), snap(1, 0, 0, 0, 0)],
            ..Boundary::default()
        };
        let b = Boundary {
            wins: [1, 1],
            side: [snap(1, 2, 1, 0, 0), snap(1, 0, 0, 0, 0)],
            ..Boundary::default()
        };
        let r = round_records(&[a, b]);
        assert_eq!(r[1].c23, [Some(2), Some(0)]);
        assert_eq!(r[1].boss, [Some(1), Some(0)]);
        assert_eq!(r[1].rev, [Some(0), Some(0)]);
    }

    #[test]
    fn the_winner_is_unknown_unless_exactly_one_win_count_rose() {
        let mk = |wins| Boundary {
            wins,
            ..Boundary::default()
        };
        assert_eq!(round_records(&[mk([0, 0])])[0].winner, Winner::Unknown);
        assert_eq!(round_records(&[mk([1, 1])])[0].winner, Winner::Unknown);
        assert_eq!(round_records(&[mk([0, 1])])[0].winner, Winner::P2);
        assert_eq!(round_records(&[mk([1, 0])])[0].winner, Winner::P1);
    }

    #[test]
    fn a_rolled_back_boundary_is_dropped_and_a_replayed_one_overwrites() {
        let mut log = RoundLog::new();
        let at = |f| Boundary {
            frames: f,
            ..Boundary::default()
        };
        log.observe(1, || at(100));
        log.observe(2, || at(200));
        assert_eq!(log.boundaries().count(), 2);
        // 予測のtickで終わった2ラウンド目が巻き戻しで消えた。
        log.observe(1, || panic!("減ったときは読まない"));
        assert_eq!(
            log.boundaries().map(|b| b.frames).collect::<Vec<_>>(),
            [100]
        );
        // 確定した入力で進め直したら2ラウンド目は別のtickで終わった。
        log.observe(2, || at(205));
        assert_eq!(
            log.boundaries().map(|b| b.frames).collect::<Vec<_>>(),
            [100, 205]
        );
        // 1ラウンド目の終わりも巻き戻しで消えた。
        log.observe(0, || panic!("読まない"));
        assert_eq!(log.boundaries().count(), 0);
        assert_eq!(log.seen(), 0);
    }

    #[test]
    fn rounds_beyond_the_cap_are_counted_and_the_count_follows_a_rollback() {
        let mut log = RoundLog::new();
        for c in 1..=(MAX_ROUNDS as u32 + 2) {
            log.observe(c, || Boundary {
                frames: c,
                ..Boundary::default()
            });
        }
        assert_eq!(log.boundaries().count(), MAX_ROUNDS);
        assert_eq!(log.dropped(), 2);
        log.observe(MAX_ROUNDS as u32 + 1, || panic!("読まない"));
        assert_eq!(log.dropped(), 1);
        log.observe(MAX_ROUNDS as u32 - 1, || panic!("読まない"));
        assert_eq!(log.dropped(), 0);
        assert_eq!(log.boundaries().count(), MAX_ROUNDS - 1);
    }

    #[test]
    fn a_jump_over_a_round_leaves_a_gap_and_only_the_prefix_is_used() {
        let mut log = RoundLog::new();
        log.observe(3, Boundary::default);
        assert_eq!(log.boundaries().count(), 0, "1・2 ラウンド目が無い");
        // 数が戻ってから1ラウンド目が終われば普通に積まれる。
        log.observe(0, Boundary::default);
        log.observe(1, Boundary::default);
        assert_eq!(log.boundaries().count(), 1);
    }

    #[test]
    fn start_at_forgets_the_previous_match() {
        let mut log = RoundLog::new();
        log.observe(2, Boundary::default);
        log.start_at(0);
        assert_eq!((log.boundaries().count(), log.seen()), (0, 0));
        // 前のマッチの値が残っていても始まりの値から数える。
        log.start_at(3);
        log.observe(3, || panic!("読まない"));
        log.observe(4, Boundary::default);
        assert_eq!(log.boundaries().count(), 0, "4 ラウンド目の枠だけ");
    }

    #[test]
    fn ping_median_and_max() {
        let mut t = CommTally::new();
        assert_eq!((t.median(), t.max()), (None, None));
        for ms in [30, 20, 100, 25, 40] {
            t.sample(ms);
        }
        assert_eq!(t.median(), Some(30));
        assert_eq!(t.max(), Some(100));
        // 偶数個は下の側。
        t.sample(10);
        assert_eq!(t.median(), Some(25));
        // 大きい値は目盛りの端にまとめるが最大はそのまま。
        let mut big = CommTally::new();
        big.sample(5);
        big.sample(900);
        big.sample(1200);
        assert_eq!(big.median(), Some(255));
        assert_eq!(big.max(), Some(1200));
        let mut one = CommTally::new();
        one.sample(0);
        assert_eq!((one.median(), one.max()), (Some(0), Some(0)));
    }

    #[test]
    fn a_match_log_only_counts_after_start_and_uses_differences_of_the_totals() {
        let mut m = MatchLog::new();
        m.sample(Some(500), None);
        m.observe_rounds(1, || panic!("始まる前は読まない"));
        assert_eq!(m.summary().net, None);
        assert_eq!(m.summary().start_utc, None);
        m.start(
            1_790_000_000,
            0,
            Some(NetSample {
                rollback: false,
                match_no: 1,
                totals: NetTotals {
                    stalls: 10,
                    rewinds: 100,
                    resim_ticks: 400,
                },
            }),
        );
        // 最初のtickはマッチ開始のフックより前。番号と同期方式は後のtickの値で上書きされる。
        for p in [20, 40, 30] {
            m.sample(
                Some(p),
                Some(NetSample {
                    rollback: true,
                    match_no: 2,
                    totals: NetTotals {
                        stalls: 13,
                        rewinds: 112,
                        resim_ticks: 450,
                    },
                }),
            );
        }
        m.observe_rounds(1, || Boundary {
            frames: 77,
            ..Boundary::default()
        });
        let s = m.summary();
        assert_eq!(s.start_utc, Some(1_790_000_000));
        assert_eq!(
            s.net,
            Some(NetSummary {
                rollback: true,
                match_no: 2,
                ping: Some((30, 40)),
                stalls: 3,
                rewinds: 12,
                resim_ticks: 50
            })
        );
        assert_eq!(s.rounds[0].unwrap().frames, 77);
        // 接続が作り直されて累計が減っても負の値にはしない。
        m.sample(
            None,
            Some(NetSample {
                rollback: true,
                match_no: 2,
                totals: NetTotals {
                    stalls: 1,
                    rewinds: 0,
                    resim_ticks: 0,
                },
            }),
        );
        let n = m.summary().net.unwrap();
        assert_eq!((n.stalls, n.rewinds, n.resim_ticks), (0, 0, 0));
        m.begin_seg();
        assert!(!m.is_started());
        assert_eq!(m.summary(), MatchSummary::EMPTY);
    }

    #[test]
    fn a_match_without_a_net_box_has_no_net_part() {
        let mut m = MatchLog::new();
        m.start(5, 0, None);
        m.sample(Some(40), None);
        let s = m.summary();
        assert_eq!(s.net, None);
        let d = s.detail(9);
        assert_eq!((d.sync, d.match_no, d.comm), (None, None, None));
        assert_eq!((d.build, d.start_utc), (Some(9), Some(5)));
    }

    #[test]
    fn words_round_trip_every_shape() {
        let mut full = MatchSummary::EMPTY;
        full.start_utc = Some(0x1_2345_6789);
        full.net = Some(NetSummary {
            rollback: false,
            match_no: 7,
            ping: Some((31, 90)),
            stalls: 1,
            rewinds: 2,
            resim_ticks: 3,
        });
        full.rounds_dropped = 4;
        for i in 0..MAX_ROUNDS {
            full.rounds[i] = Some(Boundary {
                frames: 100 + i as u32,
                wins: [i as u32, 1],
                side: [
                    snap(i as u32, 2, 3, 4, 5),
                    if i % 2 == 0 {
                        None
                    } else {
                        snap(9, 8, 7, 6, 5)
                    },
                ],
            });
        }
        for s in [
            MatchSummary::EMPTY,
            full,
            MatchSummary {
                net: Some(NetSummary {
                    rollback: true,
                    ping: None,
                    ..full.net.unwrap()
                }),
                rounds: {
                    let mut r = [None; MAX_ROUNDS];
                    r[0] = full.rounds[0];
                    r
                },
                ..full
            },
        ] {
            assert_eq!(MatchSummary::from_words(&s.to_words()), s);
        }
    }

    #[test]
    fn the_detail_of_a_three_round_match_is_small() {
        let mut m = MatchLog::new();
        m.start(
            1_790_000_000,
            0,
            Some(NetSample {
                rollback: true,
                match_no: 12,
                totals: NetTotals::default(),
            }),
        );
        let mut g = FakeGame::new();
        for (i, w) in [0usize, 1, 0].into_iter().enumerate() {
            for _ in 0..1800 {
                g.step(None);
                m.sample(Some(30), None);
            }
            g.step(Some(w));
            let b = g.boundary();
            let c = g.completed;
            m.observe_rounds(c, || b);
            assert_eq!(m.rounds().boundaries().count(), i + 1);
        }
        let d = m.summary().detail(403_920);
        assert_eq!(d.rounds.len(), 3);
        assert_eq!(
            d.rounds.iter().map(|r| r.winner).collect::<Vec<_>>(),
            [Winner::P1, Winner::P2, Winner::P1]
        );
        let bytes: usize = d
            .fields()
            .iter()
            .map(|(k, v)| 1 + k.len() + 1 + v.len())
            .sum();
        assert!(bytes < 260, "3 ラウンドで {bytes} バイト");
    }
}
