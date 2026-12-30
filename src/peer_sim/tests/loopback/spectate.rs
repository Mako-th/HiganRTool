//! 観戦の検査。peer_simのホスト（観戦者へ配信する）・ゲスト・観戦者を3本のスレッドで動かし、loopbackの本物のUDPで接続する。
//!
//! 見ること:
//! - 観戦者が受けたマッチの入力の列が対戦する2人の列と全部一致する。ホストと観戦者の間の送信を両方向とも壊しても同じ
//! - 両サイドのSELECT・選択の押下・マッチの始まり・終わりが、対戦する2人の値と順番に一致する
//! - 途中から入った観戦者は、最後に選択をしたマッチの始まり（`Seg`）から受ける。その後にそのマッチの選択の押下とSELECTが続く。最初のマッチなら記録の先頭（`Seg(0)`）から受ける
//! - 観戦者が応答しなくなっても対戦する2人の列は変わらず、stallも増えず、終わりも遅れない
//! - ゲストは観戦者へ記録を送らない

use std::net::{SocketAddr, UdpSocket};
use std::thread;

use higanr_core::auth::Secret;
use higanr_core::wire::{ByeReason, Seat, StepKind};
use peer_sim::compare_spectate;
use peer_sim::fault::FaultConfig;
use peer_sim::record;
use peer_sim::sim::{self, End, Rec, Report, SimConfig};
use peer_sim::spectate_host::SpectateHostOpts;
use peer_sim::watch::{self, WEvent, WFrame, WatchConfig, WatchEnd, WatchReport};

use super::{FRAMES, SEED_A, SEED_B, SEGS, assert_pair_ok, baseline, configs, random_fault};

/// 観戦用のコードのsessionと秘密の乱数。対戦の値（`0x5EED_0001`と`cli::DEFAULT_SECRET`）とは変える。
const SPEC_SESSION: u32 = 0x5EC7_0002;
const SPEC_SECRET: Secret = Secret(*b"spectate-loop-01");

struct Trio {
    a: Report,
    b: Report,
    w: WatchReport,
}

fn watch_cfg(host: SocketAddr) -> WatchConfig {
    WatchConfig {
        host: vec![host],
        session_id: SPEC_SESSION,
        secret: SPEC_SECRET,
        // 観戦用のコードを使わないので配信する側の公開鍵は秘密の乱数とsessionから計算する。
        host_public: peer_sim::keys::spectate_host_public(&SPEC_SECRET, SPEC_SESSION),
        name: "watcher".to_string(),
        nonce: 0x57A7_C4E2,
        fault: FaultConfig::default(),
        start_after_ms: 0,
        silent_end_ms: 3_000,
        max_ms: 60_000,
    }
}

/// ホストA・ゲストB・観戦者を走らせる。
/// `spec_fault`はホストから観戦者への送信、`edit`で変える`WatchConfig::fault`は観戦者からホストへの送信に使う。
/// `spectate_on_guest`: 観戦者へ配信する設定をホストAでなくゲストBに付けるかどうか。ゲストが何も送らないことの検査に使う
fn run_trio(
    fa: FaultConfig,
    fb: FaultConfig,
    spec_fault: FaultConfig,
    edit: impl FnOnce(&mut WatchConfig),
    spectate_on_guest: bool,
) -> Trio {
    run_trio_with(fa, fb, spec_fault, edit, spectate_on_guest, |_, _| {})
}

fn run_trio_with(
    fa: FaultConfig,
    fb: FaultConfig,
    spec_fault: FaultConfig,
    edit: impl FnOnce(&mut WatchConfig),
    spectate_on_guest: bool,
    cfg_edit: impl FnOnce(&mut SimConfig, &mut SimConfig),
) -> Trio {
    let (mut ca, mut cb, sa, sb) = configs(fa, fb);
    cfg_edit(&mut ca, &mut cb);
    let spec_sock = UdpSocket::bind("127.0.0.1:0").expect("loopback に bind できる");
    let host_addr = spec_sock.local_addr().unwrap();
    let opts = SpectateHostOpts {
        sock: spec_sock,
        session_id: SPEC_SESSION,
        secret: SPEC_SECRET,
        // 観戦者（`watch_cfg`）が公開鍵を計算で求めるので固定の種を使う。
        key_seed: peer_sim::keys::spectate_host_seed(&SPEC_SECRET, SPEC_SESSION),
        fault: spec_fault,
    };
    let mut wc = watch_cfg(host_addr);
    edit(&mut wc);
    let wsock = UdpSocket::bind("127.0.0.1:0").expect("loopback に bind できる");
    let (opts_a, opts_b) = if spectate_on_guest {
        (None, Some(opts))
    } else {
        (Some(opts), None)
    };
    let ta = thread::spawn(move || {
        let o = sim::RunOpts {
            spectate: opts_a.as_ref(),
            ..sim::RunOpts::default()
        };
        sim::run_opts(&ca, sa, o)
    });
    let tb = thread::spawn(move || {
        let o = sim::RunOpts {
            spectate: opts_b.as_ref(),
            ..sim::RunOpts::default()
        };
        sim::run_opts(&cb, sb, o)
    });
    let tw = thread::spawn(move || watch::run(&wc, wsock, higanr_core::guard::Scope::Loopback));
    let a = ta.join().expect("A がパニックしない").expect("A が走る");
    let b = tb.join().expect("B がパニックしない").expect("B が走る");
    let w = tw
        .join()
        .expect("観戦者がパニックしない")
        .expect("観戦者が走る");
    Trio { a, b, w }
}

fn rows(recs: &[Rec]) -> Vec<WFrame> {
    recs.iter()
        .map(|r| WFrame {
            seg: r.seg,
            frame: r.frame,
            p1: r.p1,
            p2: r.p2,
        })
        .collect()
}

/// 観戦者の列が対戦する2人の列と全部同じことを調べる。違えば長さと最初に違う行だけを出す。
fn assert_same_frames(got: &[WFrame], want: &[WFrame], tag: &str) {
    if got == want {
        return;
    }
    let at = got.iter().zip(want).position(|(g, w)| g != w);
    panic!(
        "{tag}: 観戦者 {} 行 / 対戦者 {} 行 / 最初の食い違い {at:?}: 観戦者 {:?} / 対戦者 {:?}",
        got.len(),
        want.len(),
        at.and_then(|i| got.get(i)),
        at.and_then(|i| want.get(i)),
    );
}

/// マッチの入力以外の記録の種類の並び。MENUは数が実行ごとに変わるので除く。
fn kinds(w: &WatchReport) -> Vec<String> {
    w.events
        .iter()
        .filter(|(_, e)| !matches!(e, WEvent::Menu { .. }))
        .map(|(_, e)| match e {
            WEvent::Seg(s) => format!("seg{s}"),
            WEvent::Select { seat, .. } => {
                format!("select{}", if *seat == Seat::P1 { 1 } else { 2 })
            }
            WEvent::Step(_) => "step".to_string(),
            WEvent::Name { seat, name } => {
                format!(
                    "name{}={}",
                    if *seat == Seat::P1 { 1 } else { 2 },
                    name.as_str()
                )
            }
            WEvent::End(r) => format!("end{r:?}"),
            WEvent::Menu { .. } => unreachable!(),
        })
        .collect()
}

/// 全部のマッチを先頭から観戦した実行を調べる。送信を壊した実行でも同じ条件にする。
fn assert_full_watch(t: &Trio, tag: &str) {
    let (a, b, w) = (&t.a, &t.b, &t.w);
    assert_pair_ok(a, b, tag);
    assert_eq!(
        w.end,
        WatchEnd::HostEnded(ByeReason::Finished),
        "{tag}: {}",
        watch::summary(w)
    );
    assert!(w.joined, "{tag}");
    assert_eq!(w.frames_without_seg, 0, "{tag}");
    assert_eq!(w.jumps, 0, "{tag}: 頭から観戦したのに番号が飛んだ");
    assert_eq!(w.frames.len(), (SEGS * FRAMES) as usize, "{tag}");
    assert_same_frames(&w.frames, &rows(&a.recs), &format!("{tag}: ホストの列"));
    assert_same_frames(&w.frames, &rows(&b.recs), &format!("{tag}: ゲストの列"));
    let watch_rows = compare_spectate::parse_watch_frames(&watch::frames_csv(w)).unwrap();
    for (who, r) in [("A", a), ("B", b)] {
        let player = compare_spectate::parse_player(&record::log_text(r, "test")).unwrap();
        let o = compare_spectate::compare(&watch_rows, &player);
        assert!(
            o.ok && o.offset == Some(0) && o.tail_left == Some(0),
            "{tag} {who}: {o:?}"
        );
    }
    // `Seg`の後に名前・押下・SELECTが続く。再戦のseg 1には押下とSELECTがない（DLLは直前の選択の分を送り直す）。
    // 最後のマッチを出るときも次の`Seg`（seg 2）を積むのでその後に終わりが続く。
    assert_eq!(
        kinds(w),
        [
            "seg0",
            "name1=sim-b",
            "name2=sim-a",
            "step",
            "select1",
            "select2",
            "seg1",
            "name1=sim-b",
            "name2=sim-a",
            "seg2",
            "name1=sim-b",
            "name2=sim-a",
            "endFinished"
        ],
        "{tag}"
    );
    let steps: Vec<_> = w
        .events
        .iter()
        .filter_map(|(_, e)| match e {
            WEvent::Step(s) => Some(*s),
            _ => None,
        })
        .collect();
    assert_eq!(steps, a.presses, "{tag}: 押下が違う");
    assert_eq!(steps.len(), 1);
    let at = w
        .events
        .iter()
        .position(|(_, e)| matches!(e, WEvent::Step(_)))
        .unwrap();
    assert!(
        matches!(w.events[at + 1].1, WEvent::Menu { .. }),
        "{tag}: 押下の次が同じフレームの MENU でない"
    );
    assert_eq!(steps[0].kind, StepKind::Decide);
    let sels: Vec<_> = w
        .events
        .iter()
        .filter_map(|(_, e)| match e {
            WEvent::Select { seat, sel } => Some((*seat, *sel)),
            _ => None,
        })
        .collect();
    let (s1, s2) = (sels[0].1, sels[1].1);
    assert_eq!((sels[0].0, sels[1].0), (Seat::P1, Seat::P2), "{tag}");
    assert_eq!(u64::from(s1.chara), SEED_B % 16, "{tag}: 1P はゲスト B");
    assert_eq!(u64::from(s2.chara), SEED_A % 16, "{tag}: 2P はホスト A");
    assert_eq!((s1.life, s2.life), (10, 10), "{tag}");
    assert_eq!(
        (s1.map, s1.difficulty, s1.rng_seed, s1.cpu_1p, s1.cpu_2p),
        (s2.map, s2.difficulty, s2.rng_seed, s2.cpu_1p, s2.cpu_2p),
        "{tag}: 共通の欄が両席で同じ"
    );
    assert_eq!(s1.rng_seed, SEED_A as u16, "{tag}: シードはホストの値");
    assert_eq!(s1.match_no, s2.match_no);
    assert!(
        w.events
            .iter()
            .any(|(_, e)| matches!(e, WEvent::Menu { .. })),
        "{tag}: MENU の語が無い"
    );
    let sp = a
        .spectate
        .as_ref()
        .expect("ホストに観戦の受信ソケットの報告");
    assert!(sp.active, "{tag}");
    assert_eq!(w.records as usize, w.frames.len() + w.events.len(), "{tag}");
    assert_eq!(
        u64::from(sp.tail),
        u64::from(w.records),
        "{tag}: 積んだ数と取り出した数"
    );
    assert_eq!(sp.counts.pushed, u64::from(w.records), "{tag}");
    assert_eq!(
        (sp.counts.overflows, sp.counts.push_dropped),
        (0, 0),
        "{tag}"
    );
    assert_eq!(sp.counts.joined, 1, "{tag}");
    assert!(b.spectate.is_none(), "{tag}");
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn spectator_sees_both_players_words_lossless() {
    let t = run_trio(
        FaultConfig::default(),
        FaultConfig::default(),
        FaultConfig::default(),
        |_| {},
        false,
    );
    assert_full_watch(&t, "ロス無し");
    // ロスがないのでホストの再送はほとんど起きない。PCの負荷でスレッドが遅れて数回出ることがあるので40まで許す。
    // ホストが観戦者のACKを正しく読めていないと、ウィンドウが埋まる1秒の間だけで100回を超える。
    // 観戦者のBYEを受けてホストが枠を外したことも見る。
    let sp = t.a.spectate.as_ref().unwrap();
    assert!(sp.counts.resends <= 40, "{sp:?}");
    assert_eq!(sp.counts.left, 1, "{sp:?}");
    assert!(sp.spectators.is_empty(), "{sp:?}");
    assert_eq!(
        t.a.recs,
        baseline().0.recs,
        "観戦者がいても対戦者の列は同じ"
    );
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn spectator_survives_fixed_loss_both_ways() {
    let spec = FaultConfig {
        drop_every: 5,
        drop_run: 2,
        ..FaultConfig::default()
    };
    let t = run_trio(
        FaultConfig::default(),
        FaultConfig::default(),
        spec,
        |c| {
            c.fault = FaultConfig {
                drop_every: 4,
                drop_run: 1,
                ..FaultConfig::default()
            }
        },
        false,
    );
    assert_full_watch(&t, "観戦者の決め打ちのロス");
    let sp = t.a.spectate.as_ref().unwrap();
    assert!(
        sp.faults.dropped > 0 && t.w.faults.dropped > 0,
        "{sp:?} {:?}",
        t.w.faults
    );
    assert!(
        sp.counts.resends > 0,
        "落としたのに送り直していない: {sp:?}"
    );
    assert_eq!(t.a.recs, baseline().0.recs);
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn spectator_survives_random_fault_both_ways() {
    let t = run_trio(
        FaultConfig::default(),
        FaultConfig::default(),
        random_fault(41),
        |c| c.fault = random_fault(42),
        false,
    );
    assert_full_watch(&t, "観戦者の乱れ seed 41/42");
    let sp = t.a.spectate.as_ref().unwrap();
    let f = sp.faults;
    assert!(f.dropped > 0 && f.delayed > 0 && f.dupped > 0, "{f:?}");
    assert_eq!(t.a.recs, baseline().0.recs);
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn late_join_in_a_rematch_starts_at_the_last_select_seg() {
    let t = run_trio(
        FaultConfig::default(),
        FaultConfig::default(),
        FaultConfig::default(),
        |c| c.start_after_ms = 4_000,
        false,
    );
    // 再戦（seg 1）の途中で入っても最後に選択をしたseg 0の先頭から全部受ける。
    assert_full_watch(&t, "再戦の途中の JOIN");
    let sp = t.a.spectate.as_ref().unwrap();
    assert_eq!(sp.counts.joined, 1);
    assert_eq!(t.a.recs, baseline().0.recs);
}

/// 両者の読み込みの長さを揃える。
/// `configs`の長さ（A 30 ms・B 250 ms）では先に終えた側のstallの数が実行ごとに変わる。観戦者がstallを増やさないかを見る検査では比べられない。
fn equal_load(a: &mut SimConfig, b: &mut SimConfig) {
    a.load_ms = 100;
    b.load_ms = 100;
}

/// 両者の読み込みを揃え、1マッチの長さを`frames`にする。
fn equal_load_with(frames: u32) -> impl Fn(&mut SimConfig, &mut SimConfig) {
    move |a, b| {
        equal_load(a, b);
        a.frames_per_seg = frames;
        b.frames_per_seg = frames;
    }
}

fn run_pair_with(edit: impl Fn(&mut SimConfig, &mut SimConfig)) -> (Report, Report) {
    let (mut ca, mut cb, sa, sb) = configs(FaultConfig::default(), FaultConfig::default());
    edit(&mut ca, &mut cb);
    let ta = thread::spawn(move || sim::run(&ca, sa));
    let tb = thread::spawn(move || sim::run(&cb, sb));
    (
        ta.join().expect("A がパニックしない").expect("A が走る"),
        tb.join().expect("B がパニックしない").expect("B が走る"),
    )
}

/// 観戦者がいない実行と比べてstallが増えてもよい数（フレーム）。
/// 読み込みを揃えてもマッチに入る時刻のずれでstallの数は実行ごとに変わる（観戦者なしどうしで0〜13）。その約2倍にした。
/// 観戦の処理が対戦を遅らせる不具合を入れると差は数倍になるので見つかる。実行ごとの差に隠れる小さな遅れは見つからない。
const STALL_SLACK: u32 = 30;

/// 応答しなくなる観戦者の検査の1マッチの長さ。
/// マッチの入力だけでホストの送信ウィンドウ（512記録）を越える長さにし、送信がウィンドウで止まることを見る。
/// 512は`SEND_WINDOW`を使わずに書く。定数が間違っていても検査が通ってしまうのを防ぐ。
const SILENT_FRAMES: u32 = 360;
const SILENT_WINDOW: usize = 512;

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn silent_spectator_does_not_change_the_players() {
    let t = run_trio_with(
        FaultConfig::default(),
        FaultConfig::default(),
        FaultConfig::default(),
        |c| {
            c.fault = FaultConfig {
                drop_after: 3,
                ..FaultConfig::default()
            };
            c.max_ms = 9_000;
        },
        false,
        equal_load_with(SILENT_FRAMES),
    );
    let (a, b) = (&t.a, &t.b);
    let total = (SEGS * SILENT_FRAMES) as usize;
    assert!(total > SILENT_WINDOW + 200);
    for (r, who) in [(a, "A"), (b, "B")] {
        assert_eq!(r.end, End::Finished { peer_bye: true }, "{who}");
        assert_eq!(r.recs.len(), total, "{who}");
    }
    assert_eq!(a.recs, b.recs, "両者の列が食い違う");
    let base = run_pair_with(equal_load_with(SILENT_FRAMES));
    assert_eq!(a.recs, base.0.recs, "観戦者が黙ったら対戦者の列が変わった");
    assert_eq!(b.recs, base.1.recs);
    eprintln!(
        "stall（合計, 最大連続）: 黙った観戦者つき A {:?} B {:?} / 観戦者なし A {:?} B {:?}",
        (a.stalls, a.max_stall_run),
        (b.stalls, b.max_stall_run),
        (base.0.stalls, base.0.max_stall_run),
        (base.1.stalls, base.1.max_stall_run)
    );
    for (who, with, without) in [("A", a, &base.0), ("B", b, &base.1)] {
        assert!(
            with.stalls <= without.stalls + STALL_SLACK,
            "{who}: 観戦者が黙ったら stall が増えた（{} → {}）",
            without.stalls,
            with.stalls
        );
    }
    assert_eq!(a.end, End::Finished { peer_bye: true });
    let sp = a.spectate.as_ref().unwrap();
    eprintln!(
        "黙った観戦者: 受けたマッチの語 {} 行 / ホストの送り {:?}",
        t.w.frames.len(),
        sp.counts
    );
    // マッチは約12秒。応答しなくなってから10秒（`SILENT_MS`）でホストが枠を外す。それまでは再送を続け、外した後は送らない。
    assert_eq!(sp.counts.silenced, 1, "{sp:?}");
    assert!(sp.spectators.is_empty(), "{sp:?}");
    assert!(sp.counts.resends > 0, "{sp:?}");
    // 4 msごとに再送し続けると10秒で2,500通になる。
    // 応答しない観戦者へは、先頭の1通分だけを間隔を倍に延ばしながら（上限250 ms）再送する。
    assert!(
        sp.counts.resends < 400,
        "送り直しの間隔が伸びていない: {sp:?}"
    );
    // 待つ上限（`DRAIN_MS` = 1秒）に余裕を足した値。`SILENT_WINDOW`と同じ理由で定数を使わない。
    assert!(sp.drain_ms <= 1_300, "{sp:?}");
    // ホストはウィンドウを越えて送らないので観戦者が受けるのはウィンドウの中の記録だけ。
    let fresh = sp.counts.records_sent - sp.counts.records_resent;
    assert!(fresh <= SILENT_WINDOW as u64 + 32, "{sp:?}");
    assert!(
        t.w.frames.len() < SILENT_WINDOW,
        "黙った観戦者がウィンドウを越えて受けた: {} 行",
        t.w.frames.len()
    );
    assert_eq!(t.w.end, WatchEnd::Deadline, "{}", watch::summary(&t.w));
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn late_join_in_the_first_seg_starts_at_the_ring_head() {
    let t = run_trio(
        FaultConfig::default(),
        FaultConfig::default(),
        FaultConfig::default(),
        |c| c.start_after_ms = 1_500,
        false,
    );
    let (a, b, w) = (&t.a, &t.b, &t.w);
    assert_pair_ok(a, b, "最初の seg の途中の JOIN");
    assert_eq!(
        w.end,
        WatchEnd::HostEnded(ByeReason::Finished),
        "{}",
        watch::summary(w)
    );
    assert_eq!(
        kinds(w),
        [
            "seg0",
            "name1=sim-b",
            "name2=sim-a",
            "step",
            "select1",
            "select2",
            "seg1",
            "name1=sim-b",
            "name2=sim-a",
            "seg2",
            "name1=sim-b",
            "name2=sim-a",
            "endFinished"
        ]
    );
    assert_eq!(w.frames.len(), (SEGS * FRAMES) as usize);
    assert_same_frames(&w.frames, &rows(&a.recs), "最初の seg の途中の JOIN");
    let steps: Vec<_> = w
        .events
        .iter()
        .filter_map(|(_, e)| match e {
            WEvent::Step(s) => Some(*s),
            _ => None,
        })
        .collect();
    assert_eq!(steps, a.presses);
    let selects = w
        .events
        .iter()
        .filter(|(_, e)| matches!(e, WEvent::Select { .. }))
        .count();
    assert_eq!(selects, 2, "両席の SELECT");
    assert_eq!(
        w.events.first().map(|(idx, _)| *idx),
        Some(0),
        "最初の記録の番号が 0 でない"
    );
    assert_eq!(a.spectate.as_ref().unwrap().counts.joined, 1);
    assert_eq!(a.recs, baseline().0.recs);
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn a_guest_run_streams_nothing() {
    let t = run_trio(
        FaultConfig::default(),
        FaultConfig::default(),
        FaultConfig::default(),
        |c| c.silent_end_ms = 2_500,
        true,
    );
    assert_pair_ok(&t.a, &t.b, "ゲストの観戦の受信ソケット");
    let sp = t.b.spectate.as_ref().expect("ゲストにも報告の欄はある");
    assert!(!sp.active, "{sp:?}");
    assert_eq!((sp.counts.pushed, sp.tail), (0, 0), "{sp:?}");
    assert!(t.a.spectate.is_none());
    assert!(t.w.joined, "{}", watch::summary(&t.w));
    assert_eq!((t.w.records, t.w.frames.len()), (0, 0));
    assert_eq!(t.w.end, WatchEnd::HostSilent, "{}", watch::summary(&t.w));
}

// ================= 観戦者を中継越しに接続する（`--rewrite-spectate-code`と`--shape`） =================
//
// 本物の花映塚の観戦者は、観戦用のコードの候補（ホストの受信ソケット）へ直接JOINを送る。
// 中継を通すには、候補を中継のポートに書き換えたコードを渡す。
// 中継のA（`--a`）がホストの配信のソケット、B（`--b`）が観戦者のソケット。観戦者の宛先は中継のB向けのポート（`--via-b`）になる。

/// ホストと観戦者の間の中継の1方向の壊し方。A→BはSTREAM（記録）、B→AはJOINとACK。
fn spectator_relay_faults(seed: u64, drop_pct: u8, jitter_ms: u32) -> FaultConfig {
    FaultConfig {
        seed,
        one_way_ms: 30,
        drop_pct,
        jitter_ms,
        ..FaultConfig::default()
    }
}

#[derive(Clone, Copy)]
enum Aim {
    /// B向けのポート（`--via-b`）。観戦者（B）からのパケットが運ばれる。正しい宛先。
    ViaB,
    /// A向けのポート（`--via-a`）。中継はA（ホスト）からのパケットだけを受けるので観戦者のものは送信元違いとして捨てる。
    ViaA,
}

/// ホスト・ゲスト・観戦者を走らせ、観戦者だけを中継越しにする。`aim`は書き換えたコードの候補にする中継のポート。
/// 観戦者の宛先は、`spectate_code::rewrite`で書き換えたコードを`code::read_spectate`で読んで取る（DLLと同じ経路）。
fn run_trio_via_relay(
    a2b: FaultConfig,
    b2a: FaultConfig,
    aim: Aim,
    edit: impl FnOnce(&mut WatchConfig),
) -> (Trio, peer_sim::shape::Report) {
    use peer_sim::shape;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (ca, cb, sa, sb) = configs(FaultConfig::default(), FaultConfig::default());
    let spec_sock = UdpSocket::bind("127.0.0.1:0").expect("loopback に bind できる");
    let host_addr = spec_sock.local_addr().unwrap();
    let wsock = UdpSocket::bind("127.0.0.1:0").expect("loopback に bind できる");
    let va = UdpSocket::bind("127.0.0.1:0").expect("loopback に bind できる");
    let vb = UdpSocket::bind("127.0.0.1:0").expect("loopback に bind できる");
    let args = shape::Args {
        a: host_addr,
        b: wsock.local_addr().unwrap(),
        via_a: va.local_addr().unwrap(),
        via_b: vb.local_addr().unwrap(),
        a2b,
        b2a,
        max_sec: 120,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // 配信する側の種は実行ごとに新しく作る。観戦者は公開鍵をコードから読む。
    let host_seed = peer_sim::keys::fresh_seed();
    let cli_spec = peer_sim::cli::SpectateCli {
        bind: host_addr,
        session_id: SPEC_SESSION,
        secret: SPEC_SECRET,
        key_seed: host_seed,
    };
    let original = peer_sim::cli::spectate_code(&cli_spec, "host", now).expect("コードが書ける");
    let target = match aim {
        Aim::ViaB => args.via_b,
        Aim::ViaA => args.via_a,
    };
    let rewritten = peer_sim::spectate_code::rewrite(
        &original,
        target,
        higanr_core::guard::Scope::Loopback,
        now,
    )
    .expect("書き換えられる");
    let sc = higanr_core::code::read_spectate(&rewritten.text, now).expect("観戦者の読みで読める");
    let c = sc.code;
    let mut wc = watch_cfg(host_addr);
    wc.host_public = sc.host_public;
    wc.host = c.candidates.as_slice().iter().map(|x| x.addr).collect();
    wc.session_id = c.session_id;
    wc.secret = c.secret.expect("観戦用のコードは秘密を持つ");
    assert_eq!(wc.host, vec![target], "観戦者の宛先は書き換えた 1 つだけ");
    edit(&mut wc);

    let opts = SpectateHostOpts {
        sock: spec_sock,
        session_id: SPEC_SESSION,
        secret: SPEC_SECRET,
        key_seed: host_seed,
        fault: FaultConfig::default(),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let st = Arc::clone(&stop);
    let relay = thread::spawn(move || {
        shape::run_with_sockets(&args, va, vb, &st, &mut |_| {}).expect("中継が走る")
    });
    let ta = thread::spawn(move || {
        let o = sim::RunOpts {
            spectate: Some(&opts),
            ..sim::RunOpts::default()
        };
        sim::run_opts(&ca, sa, o)
    });
    let tb = thread::spawn(move || sim::run(&cb, sb));
    let tw = thread::spawn(move || watch::run(&wc, wsock, higanr_core::guard::Scope::Loopback));
    let a = ta.join().expect("A がパニックしない").expect("A が走る");
    let b = tb.join().expect("B がパニックしない").expect("B が走る");
    let w = tw
        .join()
        .expect("観戦者がパニックしない")
        .expect("観戦者が走る");
    stop.store(true, Ordering::Relaxed);
    let rr = relay.join().expect("中継がパニックしない");
    (Trio { a, b, w }, rr)
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn spectator_through_a_relay_with_a_rewritten_code_sees_the_same_words() {
    let (t, rr) = run_trio_via_relay(
        spectator_relay_faults(51, 12, 60),
        spectator_relay_faults(52, 8, 40),
        Aim::ViaB,
        |_| {},
    );
    assert_full_watch(&t, "観戦者を中継越しに（書き換えたコード）");
    let sp = t.a.spectate.as_ref().unwrap();
    assert_eq!(sp.faults.dropped, 0, "{sp:?}");
    for (c, dir) in [
        (&rr.a2b, "A→B（ホスト→観戦者）"),
        (&rr.b2a, "B→A（観戦者→ホスト）"),
    ] {
        assert!(c.received > 50, "{dir}: {c:?}");
        assert!(
            c.dropped > 0 && c.jittered > 0,
            "{dir}: 乱れが効いていない {c:?}"
        );
        assert_eq!((c.foreign, c.send_errors), (0, 0), "{dir}: {c:?}");
    }
    // 中継が落としたSTREAMをホストが再送したこと。
    assert!(
        sp.counts.resends > 0,
        "中継が落としたのに送り直していない: {sp:?} {:?}",
        rr.a2b
    );
    // 中継はSTREAMの中身を変えない（タグの誤りも読めないものもない）。
    let wc = t.w.counts;
    assert_eq!(
        (wc.bad_tag, wc.undecodable, wc.foreign, wc.wrong_session),
        (0, 0, 0, 0),
        "{wc:?}"
    );
    assert_eq!(
        sp.counts.bad_tag + sp.counts.undecodable + sp.counts.unknown_spectator,
        0,
        "{sp:?}"
    );
    eprintln!(
        "観戦者の中継越し: ホストの送り直し {}・観戦者が捨てた重複 {}・{}",
        sp.counts.resends,
        t.w.asm.dup,
        peer_sim::shape::line(rr.elapsed_ms, &rr.a2b, &rr.b2a)
    );
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn a_code_aimed_at_the_hosts_side_of_the_relay_never_joins() {
    let (t, rr) = run_trio_via_relay(
        spectator_relay_faults(53, 0, 0),
        spectator_relay_faults(54, 0, 0),
        Aim::ViaA,
        |c| c.max_ms = 6_000,
    );
    assert_pair_ok(&t.a, &t.b, "観戦者が繋がらなくても対戦は通る");
    assert!(!t.w.joined, "{}", watch::summary(&t.w));
    assert_eq!(t.w.end, WatchEnd::Deadline, "{}", watch::summary(&t.w));
    let sp = t.a.spectate.as_ref().unwrap();
    assert_eq!(sp.counts.joined, 0, "{sp:?}");
    assert!(
        rr.a2b.foreign > 0 && rr.a2b.received == 0,
        "JOIN が送り元違いとして捨てられていない: {:?}",
        rr.a2b
    );
    assert_eq!((rr.b2a.received, rr.b2a.foreign), (0, 0), "{:?}", rr.b2a);
}
