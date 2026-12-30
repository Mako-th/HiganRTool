//! 観戦者への送信が対戦のパケットを待たせないかを見る模型。帯域の細い上り1本を、対戦のINPUT（ホスト → 相手、1フレームに1通）と観戦者への送信が共有する。
//! 1. ホストと相手がINPUTを送り合い、時刻の返答（`rtt_probe::EchoClock`）で往復の時間を測る
//! 2. ホストは往復の要約を`SpectateHost::note_delay`へ渡す。往復が延びると観戦者への送信が減る
//! 3. 遅れて入った観戦者が追いつくまでの間に対戦のパケットが出口の列で待った時間を数える
//!
//! 出口（`Uplink`）はパケットを送った順に1通ずつ帯域の速さで出す。長さにはIPとUDPのヘッダ28 Bを足す。
//! 列に入るのは帯域の`buffer_ms`分まで。入りきらないパケットは捨てる。
//! 相手 → ホストの向きの帯域は制限しない。

use super::catchup::{Display, FF_FPS_HOST_CAP, Policy};
use super::*;
use higanr_core::rtt_probe::{DelayProbe, DelaySnapshot, EchoClock};
use higanr_core::spectate_pace::{FF_FPS_DEFAULT, join_updates};
use higanr_core::wire::Stamp;
use std::collections::VecDeque;

/// 対戦の相手のアドレス。
pub(super) const OPP: SocketAddr = SocketAddr::new(
    std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)),
    46_999,
);
/// IP（20 B）とUDP（8 B）のヘッダ。
const IP_UDP: usize = 28;
/// 対戦のINPUTを暗号化した長さ。入力ワード4個の場合（ヘッダ12 ＋ nonceのフィールド8 ＋ 本文21 ＋ ワード8 ＋ タグ16）。
const INPUT_BYTES: usize = 65;

pub(super) struct Uplink {
    bps: u64,
    limit: usize,
    /// 列にあるパケット。（出口を出終える時刻（µs）, 長さ）
    inq: VecDeque<(u64, usize)>,
    backlog: usize,
    free_at_us: u64,
    pub dropped: u64,
    pub duel_dropped: u64,
    /// 対戦のパケットごとの（列に入った時刻（ms）, 列で待った時間（µs））。自分が出口を通る時間は含まない。
    pub duel_waits: Vec<(u32, u32)>,
}

impl Uplink {
    pub(super) fn new(bps: u64, buffer_ms: u64) -> Uplink {
        Uplink {
            bps,
            limit: (bps / 8 * buffer_ms / 1_000) as usize,
            inq: VecDeque::new(),
            backlog: 0,
            free_at_us: 0,
            dropped: 0,
            duel_dropped: 0,
            duel_waits: Vec::new(),
        }
    }

    /// 時刻`now`（ms）に`len` Bのパケットを列に入れる。
    /// 戻り値: 出口を出終える時刻（ms。切り上げ）。列に入りきらなければ捨てて`None`
    pub(super) fn enqueue(&mut self, now: u32, to: SocketAddr, len: usize) -> Option<u32> {
        let now_us = u64::from(now) * 1_000;
        while let Some(&(t, n)) = self.inq.front() {
            if t > now_us {
                break;
            }
            self.inq.pop_front();
            self.backlog -= n;
        }
        let size = len + IP_UDP;
        if self.backlog + size > self.limit {
            self.dropped += 1;
            if to == OPP {
                self.duel_dropped += 1;
            }
            return None;
        }
        let start = now_us.max(self.free_at_us);
        let done = start + size as u64 * 8 * 1_000_000 / self.bps;
        self.free_at_us = done;
        self.inq.push_back((done, size));
        self.backlog += size;
        if to == OPP {
            self.duel_waits.push((now, (start - now_us) as u32));
        }
        Some(done.div_ceil(1_000) as u32)
    }
}

fn encode(st: Stamp) -> Vec<u8> {
    let mut b = vec![0u8; INPUT_BYTES];
    b[0] = b'D';
    b[1..3].copy_from_slice(&st.sent.to_le_bytes());
    if let Some((e, h)) = st.echo {
        b[3..5].copy_from_slice(&e.to_le_bytes());
        b[5] = h;
        b[6] = 1;
    }
    b
}

fn decode(b: &[u8]) -> Stamp {
    Stamp {
        sent: u16::from_le_bytes([b[1], b[2]]),
        echo: (b[6] == 1).then(|| (u16::from_le_bytes([b[3], b[4]]), b[5])),
    }
}

/// ホストと相手のINPUTの送り合い（60 Hz）。相手の送信は`opp_phase` msずらす。
pub(super) struct Duel {
    host: EchoClock,
    opp: EchoClock,
    probe: DelayProbe,
    host_frame: u64,
    opp_frame: u64,
    opp_phase: u32,
    /// 往復の時間を観戦者への送信へ渡すかどうか。falseは往復が延びても送信を減らさない場合と比べるときに使う。
    feed: bool,
}

impl Duel {
    pub(super) fn new(feed: bool) -> Duel {
        Duel {
            host: EchoClock::new(),
            opp: EchoClock::new(),
            probe: DelayProbe::new(),
            host_frame: 0,
            opp_frame: 0,
            opp_phase: 7,
            feed,
        }
    }

    pub(super) fn owns(&self, p: &InFlight) -> bool {
        p.to == OPP || p.from == OPP
    }

    pub(super) fn on_packet(&mut self, p: &InFlight, now: u32) {
        let st = decode(&p.bytes);
        if p.to == OPP {
            self.opp.on_receive(&st, now);
        } else {
            let e = self.host.on_receive(&st, now);
            self.probe.sample_input(now, e);
        }
    }

    pub(super) fn send_due(&mut self, now: u32, net: &mut Net) {
        while u64::from(now) >= self.host_frame * 50 / 3 {
            net.send(now, HOST, OPP, &encode(self.host.stamp(now)));
            self.host_frame += 1;
        }
        while u64::from(now) >= self.opp_frame * 50 / 3 + u64::from(self.opp_phase) {
            net.send(now, OPP, HOST, &encode(self.opp.stamp(now)));
            self.opp_frame += 1;
        }
    }

    pub(super) fn snapshot(&self) -> Option<DelaySnapshot> {
        if self.feed {
            self.probe.snapshot()
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct BwCase {
    /// 上りの帯域（bit/s）と列の長さ（帯域の何ms分か）。
    pub bps: u64,
    pub buffer_ms: u64,
    pub rtt: u32,
    /// `live`: 試合の始めからいて追いついている観戦者の数 / `late`: `late_s`秒遅れて入る観戦者の数
    pub live: u16,
    pub late: u16,
    pub late_s: u32,
    pub ff_fps: u32,
    /// `Some`なら全体の上限をこの値（B/s）に固定する。観戦者ごとの上限も往復の延びによる引き下げもしない。比較用。
    pub fixed: Option<u32>,
    /// 往復の時間を観戦者への送信へ渡すかどうか。
    pub feed: bool,
    pub seed: u64,
    pub limit_s: u32,
    /// ホストが測った自分の上り（B/s）。0 = 測れていない、`None` = 出口の帯域と同じ値。
    pub measured: Option<u32>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct BwOutcome {
    /// 対戦のパケットが列で待った時間（µs。小さい順）。
    /// 数えるのは観戦者が遅れて入ってから追いつくまで（追いつかなければ打ち切りまで）。遅れて入る観戦者がいなければ2秒後から終わりまで。
    pub waits: Vec<u32>,
    /// 観戦者が遅れて入る前の5秒に対戦のパケットが列で待った時間の最大（µs）。比べる基準。
    pub before_max: u32,
    pub duel_dropped: u64,
    pub dropped: u64,
    pub catchup_ms: Option<u32>,
    pub cuts: u64,
    pub pauses: u64,
    pub resumes: u64,
    /// 観戦者への送信を最初に止めた時刻（ms）と、それまでに送信量を半分にした回数。
    pub first_pause: Option<(u32, u64)>,
}

impl BwOutcome {
    pub(super) fn max(&self) -> u32 {
        self.waits.last().copied().unwrap_or(0)
    }

    pub(super) fn pct(&self, p: usize) -> u32 {
        if self.waits.is_empty() {
            return 0;
        }
        let i = (self.waits.len() * p / 100).min(self.waits.len() - 1);
        self.waits[i]
    }
}

pub(super) fn run_bw(c: BwCase) -> BwOutcome {
    let one_way = (c.rtt / 2).max(1);
    let mut rng = Rng(c.seed ^ 0xB4D0);
    let frames = u64::from(c.late_s + c.limit_s + 5) * 63;
    let script = make_script(&mut rng, 1, frames);
    let mut sim = Sim::new(
        Net::new(c.seed, one_way, 2, 0, 0),
        SpectateHost::with_capacity(host_cfg(), 65_536),
        script,
    );
    sim.host_poll_every = 16;
    sim.net.uplink = Some(Uplink::new(c.bps, c.buffer_ms));
    sim.host
        .note_host_uplink(c.measured.unwrap_or((c.bps / 8) as u32));
    if let Some(b) = c.fixed {
        sim.host.use_fixed_rate(b);
    }
    sim.duel = Some(Box::new(Duel::new(c.feed)));
    let start = c.late_s * 1_000;
    for n in 1..=c.live + c.late {
        let at = if n <= c.live { 0 } else { start };
        sim.add_watcher(n, at, 0, ASM_CAP);
        let w = sim.watchers.last_mut().expect("足した");
        w.w.set_ff_max(u32::from(join_updates(c.ff_fps)));
        w.display = Some(Box::new(Display::new(Policy::Pace, one_way, c.ff_fps)));
    }
    let end = start + c.limit_s * 1_000;
    let mut done_at: Option<u32> = None;
    let mut first_pause = None;
    while sim.now < end {
        sim.tick();
        if first_pause.is_none() {
            let t = sim.host.throttle_counts();
            if t.pauses > 0 {
                first_pause = Some((sim.now, t.cuts));
            }
        }
        if done_at.is_none()
            && c.late > 0
            && sim.now > start
            && sim
                .watchers
                .iter()
                .skip(usize::from(c.live))
                .all(|w| w.display.as_ref().is_some_and(|d| d.caught_up_at.is_some()))
        {
            done_at = Some(sim.now);
        }
        if done_at.is_some_and(|t| sim.now >= t + 3_000) {
            break;
        }
    }
    // 観戦者が使った記録はホストが積んだ記録と先頭から一致する。
    for w in &sim.watchers {
        for (k, (idx, rec)) in w.got.iter().enumerate() {
            assert_eq!(*idx as usize, k, "{c:?}: 番号が連続でない");
            assert_eq!(*rec, sim.log[k], "{c:?}: 番号 {k} の記録が違う");
        }
    }
    let up = sim.net.uplink.as_ref().expect("出口");
    // 遅れて入る観戦者がいなければ最初の2秒を除く。往復の時間の基準がまだ決まっていないため。
    let (from, stop) = if c.late > 0 {
        (start, done_at.unwrap_or(end))
    } else {
        (2_000, end)
    };
    let mut waits: Vec<u32> = up
        .duel_waits
        .iter()
        .filter(|(t, _)| (from..stop).contains(t))
        .map(|&(_, w)| w)
        .collect();
    waits.sort_unstable();
    let before_max = up
        .duel_waits
        .iter()
        .filter(|(t, _)| (start.saturating_sub(5_000)..start).contains(t))
        .map(|&(_, w)| w)
        .max()
        .unwrap_or(0);
    let tc = sim.host.throttle_counts();
    let late_caught: Option<u32> = sim
        .watchers
        .iter()
        .skip(usize::from(c.live))
        .map(|w| w.display.as_ref().and_then(|d| d.caught_up_at))
        .try_fold(0u32, |m, t| t.map(|t| m.max(t - start)));
    BwOutcome {
        waits,
        before_max,
        duel_dropped: up.duel_dropped,
        dropped: up.dropped,
        catchup_ms: late_caught,
        cuts: tc.cuts,
        pauses: tc.pauses,
        resumes: tc.resumes,
        first_pause,
    }
}

fn line(label: &str, c: &BwCase, o: &BwOutcome) -> String {
    format!(
        "| {label} | {} kbps | {} ms | 追いついている {} 人 + 遅れて入る {} 人（ff_fps {}） | {} | {:.1} / {:.1} / {:.1} ms | {:.1} ms | {} / {} | {} | {}・{}・{} |",
        c.bps / 1_000,
        c.rtt,
        c.live,
        c.late,
        c.ff_fps,
        o.waits.len(),
        f64::from(o.max()) / 1_000.0,
        f64::from(o.pct(99)) / 1_000.0,
        f64::from(o.pct(50)) / 1_000.0,
        f64::from(o.before_max) / 1_000.0,
        o.duel_dropped,
        o.dropped,
        o.catchup_ms.map_or_else(
            || format!("{} s で追いつかない", c.limit_s),
            |m| format!("{:.1} s", f64::from(m) / 1_000.0)
        ),
        o.cuts,
        o.pauses,
        o.resumes,
    )
}

fn case(bps: u64, live: u16, late: u16, ff_fps: u32) -> BwCase {
    BwCase {
        bps,
        buffer_ms: 250,
        rtt: 30,
        live,
        late,
        late_s: 30,
        ff_fps,
        fixed: None,
        feed: true,
        seed: 0x5EED_B4D0,
        limit_s: 120,
        measured: None,
    }
}

/// 比べる相手。往復の時間を渡さず上りも十分に太いとみなすので追いつきの送信が上限のまま減らない。
fn blind_of(c: BwCase) -> BwCase {
    BwCase {
        feed: false,
        measured: Some(u32::MAX),
        ..c
    }
}

/// 観戦者が追いつくまでの間、対戦のパケットが出口の列で待ってよい時間の上限（ms）。
/// ホストは往復の延びが`TARGET_MS`を超えると観戦者への送信を減らす。待ちがこれより長くなるのは減らした効果が出るまでの間だけのはず。
const DUEL_WAIT_MAX_MS: u32 = higanr_core::spectate_rate::TARGET_MS;

/// 上り1 Mbpsと0.5 Mbpsで観戦者が30秒遅れて入る。入り方は2通り:
/// - 追いついている1人がいる所へ1人入る。早送りは既定と最大
/// - 最大の早送りの2人が入る。全体の上限いっぱいになる
///
/// 追いつくまでの間、対戦のパケットは`DUEL_WAIT_MAX_MS`より長く待たず、1通も捨てられない。
#[test]
fn a_late_spectator_catching_up_on_a_thin_uplink_keeps_the_match_flow_wait_under_the_target() {
    let ff_top = FF_FPS_HOST_CAP;
    for bps in [1_000_000, 500_000] {
        for (live, late, ff) in [(1, 1, FF_FPS_DEFAULT), (1, 1, ff_top), (0, 2, ff_top)] {
            let c = case(bps, live, late, ff);
            let o = run_bw(c);
            eprintln!("{}", line("新", &c, &o));
            assert!(
                o.waits.len() > 100,
                "{c:?}: 追いつく間の対戦の便が少ない（{}）",
                o.waits.len()
            );
            assert!(o.catchup_ms.is_some(), "{c:?}: 追いつかない");
            assert_eq!(o.duel_dropped, 0, "{c:?}: 対戦の便が落ちた");
            assert!(
                o.max() <= DUEL_WAIT_MAX_MS * 1_000,
                "{c:?}: 対戦の便が列で最大 {} µs 待った（p99 {} µs）",
                o.max(),
                o.pct(99)
            );
        }
    }
}

/// 追いついている観戦者10人への送信だけで上り0.25 Mbpsが詰まる場合。1人に1秒60通で、ヘッダ込みで約4.7 KB/s。
/// 減らせる追いつきの送信がないのでホストは半分に減らす段階を飛ばしてすぐに送信を止める。
/// 往復の時間を渡さない場合より対戦のパケットの待ちも捨てられる数も減る。
#[test]
fn when_live_spectators_alone_fill_the_uplink_the_host_pauses_them_and_the_match_flow_recovers() {
    let c = BwCase {
        late: 0,
        late_s: 10,
        limit_s: 20,
        ..case(250_000, 10, 0, FF_FPS_DEFAULT)
    };
    let adaptive = run_bw(c);
    let blind = run_bw(blind_of(c));
    eprintln!(
        "{}\n{}\n最初に止めた時刻と、それまでに半分にした回数: {:?}",
        line("新", &c, &adaptive),
        line("往復を渡さない", &c, &blind),
        adaptive.first_pause
    );
    let (paused_at, cuts_before) = adaptive.first_pause.expect("止めていない");
    assert_eq!(
        cuts_before, 0,
        "追いつきの送りが無いのに半分にしてから止めた"
    );
    // 2秒の集計を待たず、直近の数個の延びが`SURGE_MS`を超えた時点で止める。
    assert!(paused_at <= 1_000, "止めるのが遅い: {paused_at} ms");
    assert!(adaptive.resumes > 0, "止めた送りを戻していない");
    assert!(
        blind.pct(50) > 100_000,
        "往復を渡さない形で詰まらない（この検査の狙いが外れた）: p50 {} µs",
        blind.pct(50)
    );
    assert!(
        adaptive.pct(99) <= BW_LIVE_P99_MAX_MS * 1_000,
        "止めても待ちが下がらない: p99 {} µs（渡さない形 {} µs）",
        adaptive.pct(99),
        blind.pct(99)
    );
    assert!(
        adaptive.duel_dropped * 10 < blind.duel_dropped,
        "止めても対戦の便が落ちる: {}（渡さない形 {}）",
        adaptive.duel_dropped,
        blind.duel_dropped
    );
}

/// 上の検査（`when_live_spectators_alone_fill_…`）の待ちのp99の上限（ms）。模型の結果の189 msに余裕を足した。往復の時間を渡さない場合は246 msになる。
const BW_LIVE_P99_MAX_MS: u32 = 210;

/// 観戦者の上限の合計（27,880 B/s）が上り（0.2 Mbps = 25,000 B/s）を超える場合。最大の早送りの2人が遅れて入る。
/// ホストは上りの1/4から送り始めて増やしていき、直近の往復が延びたら増やすのをやめる。2秒の集計でも延びが目安を超えたら半分にする。
/// 往復の時間を渡さない場合より対戦のパケットの待ち（最大とp99）が短く、観戦者も追いつく。
#[test]
fn when_the_caps_exceed_the_uplink_the_host_stops_raising_and_the_match_flow_waits_less_than_without_it()
 {
    let c = case(200_000, 0, 2, FF_FPS_HOST_CAP);
    let adaptive = run_bw(c);
    let blind = run_bw(blind_of(c));
    eprintln!(
        "{}\n{}",
        line("新", &c, &adaptive),
        line("往復を渡さない", &c, &blind)
    );
    assert!(adaptive.catchup_ms.is_some(), "追いつかない");
    assert!(
        blind.pct(99) > adaptive.pct(99) && blind.max() > adaptive.max(),
        "往復を渡さない形より待ちが小さくない: 最大 {} / p99 {} µs（渡さない形 {} / {} µs）",
        adaptive.max(),
        adaptive.pct(99),
        blind.max(),
        blind.pct(99)
    );
    assert!(
        adaptive.max() <= BW_THIN_MAX_MS * 1_000,
        "対戦の便が列で最大 {} µs 待った",
        adaptive.max()
    );
}

/// 上の検査（`when_the_caps_exceed_the_uplink_…`）の待ちの最大の上限（ms）。模型の結果の65 msに2割ほどの余裕を足した。往復の時間を渡さない場合は243 msになる。
const BW_THIN_MAX_MS: u32 = 80;

/// 追いついている観戦者への送信は全体の上限に数えない。
/// そのため追いついている8人（1人に約3 KB/s）がいても遅れて入った1人は自分の上限の速さで追いつく。上りは十分に太くしてある。
#[test]
fn live_spectators_do_not_use_up_the_total_cap_of_a_late_one() {
    let c = case(100_000_000, 8, 1, FF_FPS_DEFAULT);
    let o = run_bw(c);
    eprintln!("{}", line("新", &c, &o));
    let ms = o.catchup_ms.expect("追いつかない");
    // `ff_fps` 480の1人だけなら約4.5秒で追いつく（30秒の遅れを8倍で詰める）。その値に余裕を足した。
    assert!(ms <= 7_000, "追いつくまで {ms} ms");
}

/// 対戦のパケットが列で待つ時間の表を標準エラーに出す。
/// 「旧」の行は全体の上限を64,000 B/sに固定した送信。観戦者ごとの上限も往復の延びによる引き下げもない。
#[test]
#[ignore = "手で回す測り。表を標準エラーに出す"]
fn measure_the_match_flow_wait_on_thin_uplinks_new_and_old() {
    eprintln!(
        "| 形 | 上り | 往復 | 観戦者 | 対戦の便の数 | 列で待った 最大 / p99 / p50 | 入る前の最大 | 落ちた対戦の便 / 落ちた便 | 追いつくまで | 下げ・止め・戻し |"
    );
    for bps in [1_000_000, 500_000, 200_000] {
        for (live, late, ff) in [
            (1, 1, FF_FPS_DEFAULT),
            (1, 1, FF_FPS_HOST_CAP),
            (0, 2, FF_FPS_HOST_CAP),
        ] {
            let c = case(bps, live, late, ff);
            let new = run_bw(c);
            eprintln!("{}", line("新", &c, &new));
            let old = BwCase {
                fixed: Some(higanr_core::spectate_rate::FIXED_COMPARE_BPS),
                feed: false,
                ..c
            };
            let o = run_bw(old);
            eprintln!("{}", line("旧", &old, &o));
        }
    }
}
