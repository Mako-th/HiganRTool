//! 遅れて入った観戦者が追いつくまでの模型。ホスト（`SpectateHost`）と観戦者（`Display`）を、遅延とパケットロスのあるネットワークで接続する。
//! 観戦者は60 Hzの表示ごとに次の順で動く:
//! 1. 届いたパケットを受けてACKを返す
//! 2. 記録を1つ使う
//! 3. たまっている記録の数に応じて余分に使う（早送り）
//!
//! 重複の割合・追いつくまでの時間・ホストの送信量・観戦者の画面が止まった回数を数える。
//! ホストの`poll`はDLLの受信スレッドと同じく、パケットが届いたmsと16 msごと（対戦相手のINPUTの間隔）にだけ呼ぶ。

use super::*;
use higanr_core::spectate_pace::{
    FF_ENTER_FRAMES, FF_EXIT_FRAMES, FF_FPS_DEFAULT, FF_GRID_FPS, FF_UPDATES_MAX, Pace,
    join_updates,
};

/// 前の早送り（`Policy::Old`）が1表示で余分に使う記録の数の上限。
const OLD_MAX_EXTRA: u32 = 16;
/// 1表示で使った記録の数を数える度数表の長さ。前の早送りの17個と今の16倍の早送りまで入る。それより多く使った表示は数えない。
const HIST_LEN: usize = 18;
/// ホストの追いつきの送信の上限に当たる`ff_fps`。JOINに載せられる速さの最大。
pub(super) const FF_FPS_HOST_CAP: u32 = FF_UPDATES_MAX * FF_GRID_FPS;
/// 観戦者が使わずに残しておく記録の数。DLLの`WATCH_MARGIN_FRAMES`と同じ値。
const MARGIN: u32 = 3;
/// 最初の記録を使う前に、余裕がたまるのを待つ表示の数の上限。DLLの`START_HOLD_TICKS`と同じ値。
const START_HOLD: u32 = 30;
/// 追いついたとみなす遅れ（ms）。記録が積まれてから使うまでの時間が、片道の時間 ＋ この値以内なら追いついている。
const CAUGHT_UP_SLACK_MS: u32 = 250;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Policy {
    /// 前の早送り。比較用。たまった記録が6個を超えたら1表示に余分に16個まで使い、3個以下になったら普段の速さに戻る。画面が止まった後に余裕をためない。
    Old,
    /// 今の早送り（`spectate_pace::Pace`）。記録が届く速さに合わせる。画面が止まった後は余裕をためてから再開する。
    Pace,
}

pub(super) struct Display {
    policy: Policy,
    one_way: u32,
    t0: Option<u32>,
    n: u64,
    pace: Pace,
    old_active: bool,
    last_ack: Option<u32>,
    started: bool,
    start_hold: u32,
    frozen: bool,
    /// 動いていた画面が止まった回数。続けて止まった表示はまとめて1回と数える。
    pub freezes: u32,
    pub stall_displays: u64,
    pub refill_displays: u64,
    pub caught_up_at: Option<u32>,
    /// 追いつくまでの表示を、使った記録の数（添字。1が普段の速さ）ごとに数えた度数表。
    pub speed_hist: [u64; HIST_LEN],
}

impl Display {
    pub(super) fn new(policy: Policy, one_way: u32, ff_fps: u32) -> Display {
        Display {
            policy,
            one_way,
            t0: None,
            n: 0,
            pace: Pace::with_fps(ff_fps),
            old_active: false,
            last_ack: None,
            started: false,
            start_hold: 0,
            frozen: false,
            freezes: 0,
            stall_displays: 0,
            refill_displays: 0,
            caught_up_at: None,
            speed_hist: [0; HIST_LEN],
        }
    }

    fn freeze(&mut self) {
        if !self.frozen {
            self.freezes += 1;
        }
        self.frozen = true;
    }

    fn take(&mut self, w: &mut Watcher, got: &mut Vec<(u32, Record)>, k: u32) -> u32 {
        let mut used = 0;
        for _ in 0..k {
            match w.pop_indexed() {
                Some(r) => {
                    got.push(r);
                    used += 1;
                }
                None => break,
            }
        }
        used
    }

    /// 前の早送りが今の表示で余分に使う記録の数。たまった記録が`FF_EXIT_FRAMES`個に減るまでで、`OLD_MAX_EXTRA`個を超えない。
    fn old_extras(&mut self, backlog: u32) -> u32 {
        if !self.old_active && backlog <= FF_ENTER_FRAMES {
            return 0;
        }
        if backlog <= FF_EXIT_FRAMES {
            self.old_active = false;
            return 0;
        }
        let n = OLD_MAX_EXTRA.min(backlog - FF_EXIT_FRAMES);
        self.old_active = backlog - n > FF_EXIT_FRAMES;
        n
    }

    pub(super) fn step(
        &mut self,
        now: u32,
        w: &mut Watcher,
        inbox: &mut Vec<(SocketAddr, Vec<u8>)>,
        got: &mut Vec<(u32, Record)>,
        push_at: &[u32],
        tx: &mut Tx<'_>,
    ) {
        let t0 = *self.t0.get_or_insert(now);
        if now < t0 + (self.n * 50 / 3) as u32 {
            return;
        }
        self.n += 1;
        for (from, bytes) in std::mem::take(inbox) {
            w.on_datagram(from, &bytes, now, tx);
        }
        w.poll(now, tx);
        let ack = w.ack();
        let arrived = self.last_ack.map_or(0, |a| ack.saturating_sub(a));
        self.last_ack = Some(ack);
        self.pace.on_display(arrived);
        let avail = w.pending() as u32;
        if !self.started {
            if avail == 0 {
                return;
            }
            if avail < MARGIN && self.start_hold < START_HOLD {
                self.start_hold += 1;
                return;
            }
            self.started = true;
        }
        let mut used = 0;
        let play = match self.policy {
            Policy::Pace => self.pace.may_play(avail, MARGIN),
            Policy::Old => true,
        };
        if !play {
            self.refill_displays += 1;
            self.freeze();
        } else if avail == 0 {
            self.stall_displays += 1;
            self.freeze();
            self.old_active = false;
            if self.policy == Policy::Pace {
                self.pace.on_stall();
            }
        } else {
            used = self.take(w, got, 1);
            self.frozen = false;
            let backlog = w.pending() as u32;
            let extra = match self.policy {
                Policy::Pace => self.pace.extras(backlog, MARGIN),
                Policy::Old => self.old_extras(backlog),
            };
            used += self.take(w, got, extra);
        }
        if self.caught_up_at.is_none() {
            if let Some(h) = self.speed_hist.get_mut(used as usize) {
                *h += 1;
            }
            if let Some(&(idx, _)) = got.last()
                && now.saturating_sub(push_at[idx as usize]) <= self.one_way + CAUGHT_UP_SLACK_MS
            {
                self.caught_up_at = Some(now);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Case {
    pub rtt: u32,
    pub loss: u64,
    /// 観戦者が入る時刻（試合の頭からの秒数）。
    pub late_s: u32,
    pub watchers: u16,
    pub policy: Policy,
    /// 観戦者の早送りの速さ（毎秒の更新の数。iniの`ff_fps`）。`Old`は1表示17回で固定。
    pub ff_fps: u32,
    pub seed: u64,
    /// 追いつかないときに打ち切るまでの秒数（入ってから数える）。
    pub limit_s: u32,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Outcome {
    /// 観戦者が受けた記録のうち重複していた数（全員の合計）。
    pub dup: u64,
    pub received: u64,
    /// 最も遅い観戦者が、入ってから追いつくまでの時間（ms）。1人でも追いつかなければ`None`。
    pub catchup_ms: Option<u32>,
    pub host_packets: u64,
    pub host_resent_records: u64,
    /// ホストが送ったバイト数の1秒ごとの最大（入ってから後）。
    pub peak_bps: u64,
    /// ホストの`poll` 1回で送った通数の最大（受信スレッドの1周の仕事の目安）。
    pub max_poll_pkts: u64,
    pub freezes: u32,
    pub stall_displays: u64,
    pub refill_displays: u64,
    /// 追いつくまでの表示を、使った記録の数（添字）ごとに数えた度数表（全員の合計）。
    pub hist: [u64; HIST_LEN],
}

pub(super) fn run(c: Case) -> Outcome {
    let one_way = c.rtt / 2;
    let mut rng = Rng(c.seed ^ 0xCA7C);
    let frames = u64::from(c.late_s + c.limit_s + 5) * 63;
    let script = make_script(&mut rng, 1, frames);
    let mut sim = Sim::new(
        Net::new(c.seed, one_way.max(1), 4, c.loss, 0),
        SpectateHost::with_capacity(host_cfg(), 65_536),
        script,
    );
    sim.host_poll_every = 16;
    let start = c.late_s * 1_000;
    for n in 1..=c.watchers {
        sim.add_watcher(n, start, 0, ASM_CAP);
        let w = sim.watchers.last_mut().expect("足した");
        // DLLの観戦者と同じく早送りの速さをJOINに載せる。ホストはこの速さから追いつきの送信の上限を決める。
        w.w.set_ff_max(u32::from(join_updates(c.ff_fps)));
        w.display = Some(Box::new(Display::new(c.policy, one_way, c.ff_fps)));
    }
    let end = start + c.limit_s * 1_000;
    let mut done_at: Option<u32> = None;
    while sim.now < end {
        sim.tick();
        if done_at.is_none()
            && sim
                .watchers
                .iter()
                .all(|w| w.display.as_ref().is_some_and(|d| d.caught_up_at.is_some()))
        {
            done_at = Some(sim.now);
        }
        // 追いついた直後に画面が止まるのも数えるため3秒続ける。
        if done_at.is_some_and(|t| sim.now >= t + 3_000) {
            break;
        }
    }
    let mut o = Outcome::default();
    let mut hist = [0u64; HIST_LEN];
    o.catchup_ms = Some(0);
    for w in &sim.watchers {
        // 観戦者が使った記録はホストが積んだ記録と先頭から一致する。追いつく前に打ち切ったときも使った所までを見る。
        assert!(!w.got.is_empty(), "{c:?}: 1 つも使っていない");
        for (k, (idx, rec)) in w.got.iter().enumerate() {
            assert_eq!(*idx as usize, k, "{c:?}: 番号が連続でない");
            assert_eq!(*rec, sim.log[k], "{c:?}: 番号 {k} の記録が違う");
        }
        let a = w.w.assembler_counts();
        o.dup += a.dup;
        o.received += a.dup + a.stored;
        let d = w.display.as_ref().expect("表示の観戦者");
        o.freezes += d.freezes;
        o.stall_displays += d.stall_displays;
        o.refill_displays += d.refill_displays;
        for (h, x) in hist.iter_mut().zip(d.speed_hist) {
            *h += x;
        }
        o.catchup_ms = o
            .catchup_ms
            .zip(d.caught_up_at)
            .map(|(m, t)| m.max(t - start));
    }
    let c_host = sim.host.counts();
    o.host_packets = c_host.packets_sent;
    o.host_resent_records = c_host.records_resent;
    o.max_poll_pkts = sim.max_poll_pkts;
    o.peak_bps = sim
        .net
        .host_sec
        .iter()
        .skip(c.late_s as usize)
        .copied()
        .max()
        .unwrap_or(0);
    o.hist = hist;
    o
}

/// 乱数の種ごとの結果を1行にまとめたもの。数は合計、追いつくまでの時間は種ごとの値、B/sは最大。
struct Row {
    runs: u32,
    dup: u64,
    received: u64,
    catchup: Vec<Option<u32>>,
    packets: u64,
    resent: u64,
    peak_bps: u64,
    max_poll_pkts: u64,
    freezes: u32,
    stall_displays: u64,
    refill_displays: u64,
    hist: [u64; HIST_LEN],
}

pub(super) const MEASURE_SEEDS: [u64; 3] = [0x5EED_C47C, 0x0BAD_F00D, 0x1357_9BDF];

fn measure(c: Case) -> Row {
    let mut r = Row {
        runs: 0,
        dup: 0,
        received: 0,
        catchup: Vec::new(),
        packets: 0,
        resent: 0,
        peak_bps: 0,
        max_poll_pkts: 0,
        freezes: 0,
        stall_displays: 0,
        refill_displays: 0,
        hist: [0; HIST_LEN],
    };
    for seed in MEASURE_SEEDS {
        let o = run(Case { seed, ..c });
        r.runs += 1;
        r.dup += o.dup;
        r.received += o.received;
        r.catchup.push(o.catchup_ms);
        r.packets += o.host_packets;
        r.resent += o.host_resent_records;
        r.peak_bps = r.peak_bps.max(o.peak_bps);
        r.max_poll_pkts = r.max_poll_pkts.max(o.max_poll_pkts);
        r.freezes += o.freezes;
        r.stall_displays += o.stall_displays;
        r.refill_displays += o.refill_displays;
        for (h, x) in r.hist.iter_mut().zip(o.hist) {
            *h += x;
        }
    }
    r
}

fn row(c: Case, r: &Row) -> String {
    let done: Vec<u32> = r.catchup.iter().flatten().copied().collect();
    let catchup = if done.len() == r.catchup.len() {
        let mean = done.iter().map(|&m| f64::from(m)).sum::<f64>() / done.len() as f64;
        let worst = done.iter().copied().max().unwrap_or(0);
        format!(
            "{:.1} s（最長 {:.1} s）",
            mean / 1000.0,
            f64::from(worst) / 1000.0
        )
    } else {
        format!(
            "{}/{} 回が {} s で追いつかない",
            r.catchup.len() - done.len(),
            r.catchup.len(),
            c.limit_s
        )
    };
    let displays: u64 = r.hist.iter().sum();
    let used: u64 = r.hist.iter().enumerate().map(|(k, n)| k as u64 * n).sum();
    let fast: u64 = r.hist.iter().skip(9).sum();
    format!(
        "| {} | {}% | {} × {} | {:.2}% ({}/{}) | {} | {} | {} | {} | {} | {} | {}+{} | {:.2} | {:.1}% ({}/{}) |",
        c.rtt,
        c.loss,
        c.watchers,
        r.runs,
        r.dup as f64 * 100.0 / r.received.max(1) as f64,
        r.dup,
        r.received,
        catchup,
        r.packets / u64::from(r.runs),
        r.resent / u64::from(r.runs),
        r.peak_bps,
        r.max_poll_pkts,
        r.freezes,
        r.stall_displays,
        r.refill_displays,
        used as f64 / displays.max(1) as f64,
        fast as f64 * 100.0 / displays.max(1) as f64,
        fast,
        displays,
    )
}

/// 往復（30 / 300 / 600 ms）とパケットロス（0 / 2 %）を変えて、135秒遅れて入った観戦者の追いつき方を表にする（標準エラー）。
/// 1行は乱数の種3つの合計。追いつくまでの時間は平均と最長、通数と送り直した記録は1回あたり。
/// ホストを変えた前後を比べるときは変える前の`spectate.rs`でも実行して表を並べる。
#[test]
#[ignore = "手で回す測り（release で数秒）。表を標準エラーに出す"]
fn measure_a_late_spectators_catchup_by_round_trip_and_loss() {
    eprintln!(
        "| 往復 ms | 落とす | 観戦者 × 種 | 重複の割合（重複/受けた記録） | 追いつくまで | ホストの通数（1 回あたり） | 送り直した記録（1 回あたり） | ホストの B/s の最大 | poll 1 回の通数の最大 | 止まり（回） | 止まった表示＋待った表示 | 追いつくまでの平均の速さ | 余分 8 回以上の表示 |"
    );
    for policy in [Policy::Old, Policy::Pace] {
        eprintln!("観戦者の早送り: {policy:?}");
        for (rtt, loss, watchers) in [
            (30, 0, 1),
            (30, 2, 1),
            (300, 0, 1),
            (300, 2, 1),
            (600, 0, 1),
            (600, 2, 1),
            (30, 0, 10),
            (300, 0, 10),
        ] {
            let c = Case {
                rtt,
                loss,
                late_s: 135,
                watchers,
                policy,
                ff_fps: FF_FPS_DEFAULT,
                seed: 0,
                limit_s: 400,
            };
            let r = measure(c);
            eprintln!("{}", row(c, &r));
        }
    }
}

/// 往復300 msで遅れて入った観戦者。届く途中の記録は送り直されず（重複はほぼ0）、記録が往復ごとにまとまって届いてもそのたびに画面が止まることはない。
#[test]
fn a_late_spectator_on_a_300ms_line_gets_few_duplicates_and_does_not_freeze() {
    let c = Case {
        rtt: 300,
        loss: 0,
        late_s: 60,
        watchers: 1,
        policy: Policy::Pace,
        ff_fps: FF_FPS_DEFAULT,
        seed: 0,
        limit_s: 120,
    };
    let pace = measure(c);
    eprintln!("{}", row(c, &pace));
    assert!(pace.catchup.iter().all(Option::is_some), "追いつかない");
    assert!(
        pace.dup * 100 <= pace.received * 3,
        "受けた {} 記録のうち重複 {}",
        pace.received,
        pace.dup
    );
    assert!(
        pace.freezes <= pace.runs,
        "止まり {}（種 {} 回）",
        pace.freezes,
        pace.runs
    );
}

/// 往復600 msでは記録が届く速さがウィンドウ ÷ 往復（1表示に約14個）で決まり、早送りの最大（`ff_fps` 960なら16個）より遅い。
/// `Pace`は届く速さに合わせるので記録を使い切って往復のたびに止まることがない。
/// 同じ回線で前の早送り（たまったら最大の速さで使う）と比べ、止まる回数が1桁以上少ないことを見る。
#[test]
fn on_a_window_limited_600ms_line_pace_freezes_far_less_than_the_old_fast_forward() {
    let case = |policy| Case {
        rtt: 600,
        loss: 0,
        late_s: 135,
        watchers: 1,
        policy,
        ff_fps: FF_FPS_HOST_CAP,
        seed: 0,
        limit_s: 120,
    };
    let pace = measure(case(Policy::Pace));
    let old = measure(case(Policy::Old));
    eprintln!(
        "{}\n{}",
        row(case(Policy::Pace), &pace),
        row(case(Policy::Old), &old)
    );
    assert!(pace.catchup.iter().all(Option::is_some), "追いつかない");
    assert!(
        old.freezes >= 30,
        "旧の早送りが止まらない（この検査の狙いが外れた）: {}",
        old.freezes
    );
    assert!(
        pace.freezes * 10 <= old.freezes,
        "止まり {}（旧の早送り {}）",
        pace.freezes,
        old.freezes
    );
}

impl Row {
    /// 追いつくまでの表示1回あたりに使った記録の数の平均（1 = 普段の速さ）。
    fn mean_speed(&self) -> f64 {
        let displays: u64 = self.hist.iter().sum();
        let used: u64 = self
            .hist
            .iter()
            .enumerate()
            .map(|(k, n)| k as u64 * n)
            .sum();
        used as f64 / displays.max(1) as f64
    }
}

/// 往復30 msなら早送りの最大の速さ（1表示に`ff_fps` ÷ 60個）で追いつく。
/// 追いついている間もホストは1表示に約1個積むので遅れはその分を引いた速さで縮む。その計算の時間に2割と0.5秒の余裕を足した値を上限にする。
/// ホストの追いつきの送信は16倍の速さまでなのでそれより速い`ff_fps`も16倍として計算する。
#[test]
fn a_late_spectator_on_a_30ms_line_catches_up_at_the_top_speed_of_ff_fps() {
    let late_s = 30;
    for ff_fps in [FF_FPS_DEFAULT, 500, FF_FPS_HOST_CAP, 6_000] {
        let c = Case {
            rtt: 30,
            loss: 0,
            late_s,
            watchers: 1,
            policy: Policy::Pace,
            ff_fps,
            seed: 0,
            limit_s: 60,
        };
        let r = measure(c);
        eprintln!("ff_fps {ff_fps}: {}", row(c, &r));
        let lag_records = f64::from(late_s) * 1000.0 / 16.0;
        let top = f64::from(ff_fps.min(FF_FPS_HOST_CAP)) / f64::from(FF_GRID_FPS);
        let ideal_ms = lag_records / (top - 1.0) * 1000.0 / 60.0;
        for m in &r.catchup {
            let m = f64::from(m.expect("追いつかない"));
            assert!(
                m <= ideal_ms * 1.2 + 500.0,
                "ff_fps {ff_fps}: 追いつくまで {m} ms（最大の速さで {ideal_ms:.0} ms）"
            );
        }
    }
}

/// 往復290 msで30秒遅れて入っても既定の`ff_fps` 480（8倍）で平均7倍以上の速さが出る。平均は追いつくまでの1表示あたりに使った記録の数。
/// ホストが先に送れる記録が64個だと、往復ごとに送信が止まって約3.7倍（64個 ÷ 0.29秒）しか出ない。
/// 最初のACKが返るまで1往復待つので待たない場合の7.5倍よりわずかに低い。
#[test]
fn a_30s_late_spectator_on_a_290ms_line_averages_7x_or_more_at_ff_fps_480() {
    assert_eq!(FF_FPS_DEFAULT, 480, "この検査の前提は既定の 480");
    let c = Case {
        rtt: 290,
        loss: 0,
        late_s: 30,
        watchers: 1,
        policy: Policy::Pace,
        ff_fps: FF_FPS_DEFAULT,
        seed: 0,
        limit_s: 60,
    };
    let r = measure(c);
    eprintln!("{}", row(c, &r));
    assert!(r.catchup.iter().all(Option::is_some), "追いつかない");
    let mean = r.mean_speed();
    assert!(mean >= 7.0, "平均 {mean:.2} 倍（種 {} 回）", r.runs);
}
