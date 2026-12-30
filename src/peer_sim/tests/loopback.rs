//! peer_sim同士を対戦させる検査。同じプロセスの2本のスレッドで動かし、loopbackの本物のUDPで接続する。
//! 送信は壊さない・決まった間隔で落とす・乱数（固定のseed）で落とす・遅らせる・重ねるの組み合わせで走らせる。
//!
//! 見ること:
//! - 両者が接続 → 選択 → マッチ → BYE(終了)まで進む
//! - 両者の (seg, frame, 1P, 2P, delay)の列が一致し、壊さない実行の列とも一致する
//! - 列の先頭（各マッチで最初のディレイの切替を使うまで）が、`sim::word`から検査の側で計算した列と一致する。両者が同じ間違いをすると上の比較では見つからないため
//! - ディレイの切替の要求が全部受け入れられる
//! - 送信の壊し方が実際に効いている（落とした・遅らせた・重ねた数が0でない）
//! - 選択の台本（`menu_*`）: 両者に適用された押下の列が手で書いた列と一致し、SELECTがモデルの値になる。モデルに合わない押下ではBYE(取消)でやめる

use std::net::UdpSocket;
use std::sync::OnceLock;
use std::thread;
use std::time::Instant;

use higanr_core::auth::AuthKey;
use higanr_core::handshake::{self, FailReason, ModeWish, Name};
use higanr_core::link::{self, Link, Outlet};
use higanr_core::lockstep::Role;
use higanr_core::menu_model;
use higanr_core::selection::Press;
use higanr_core::stun::QueryState;
use higanr_core::wire::Mode;
use higanr_core::wire::{self, ByeReason, MAX_DATAGRAM, Message, Seat, StepKind};
use peer_sim::cli;
use peer_sim::fault::FaultConfig;
use peer_sim::menu_plan;
use peer_sim::sim::{self, End, LatStep, Rec, Report, SimConfig, SimError};
use peer_sim::stun_fake::StunFake;

// 観戦の検査。`build.bat`が走らせる`--test loopback --ignored`に含めるため、このファイルの子モジュールにする。
// `tests/`の直下に別のファイルで置くと`build.bat`に足すまで走らない。
#[path = "loopback/spectate.rs"]
mod spectate;

const SEGS: u32 = 2;
const FRAMES: u32 = 150;
const SEED_A: u64 = 0xA11CE;
const SEED_B: u64 = 0xB0B;

/// Aの設定とBの設定。A = ホストで2P、B = ゲストで1P。役とサイドを逆にしてあるので1Pと2Pを取り違えると見つかる。
/// 希望するディレイはAが2でBが3。大きい方の3で始まる。
fn configs(fa: FaultConfig, fb: FaultConfig) -> (SimConfig, SimConfig, UdpSocket, UdpSocket) {
    let sa = UdpSocket::bind("127.0.0.1:0").expect("loopback に bind できる");
    let sb = UdpSocket::bind("127.0.0.1:0").expect("loopback に bind できる");
    let base = SimConfig {
        peer: sb.local_addr().unwrap(),
        extra_peers: vec![],
        secret: cli::DEFAULT_SECRET,
        stun: None,
        name: "sim-a".to_string(),
        session_id: 0x5EED_0001,
        role_nonce: 0xF000_0000_0000_0001,
        latency: 2,
        host_seat: Seat::P2,
        seed: SEED_A,
        follow: false,
        word_mask: 0xFFFF,
        life: 10,
        poll_ms: 1,
        segs: SEGS,
        frames_per_seg: FRAMES,
        // 読み込みの長さを両者で変える。先に終えた側のINPUTを相手が読み込み中に受ける形になる。
        load_ms: 30,
        // seg 0で3 → 5に増やし、seg 1で5 → 1に減らす。5が次のマッチへ引き継がれる形も通る。
        lat_script: vec![
            LatStep {
                seg: 0,
                frame: 40,
                delay: 5,
            },
            LatStep {
                seg: 1,
                frame: 60,
                delay: 1,
            },
        ],
        fault: fa,
        max_ms: 90_000,
    };
    let b = SimConfig {
        peer: sa.local_addr().unwrap(),
        name: "sim-b".to_string(),
        role_nonce: 0x0000_0000_0000_0002,
        latency: 3,
        host_seat: Seat::P1,
        seed: SEED_B,
        load_ms: 250,
        fault: fb,
        ..base.clone()
    };
    (base, b, sa, sb)
}

fn run_pair(fa: FaultConfig, fb: FaultConfig) -> (Report, Report) {
    let (ca, cb, sa, sb) = configs(fa, fb);
    let ta = thread::spawn(move || sim::run(&ca, sa));
    let tb = thread::spawn(move || sim::run(&cb, sb));
    let ra = ta
        .join()
        .expect("A のスレッドがパニックしない")
        .expect("A が走る");
    let rb = tb
        .join()
        .expect("B のスレッドがパニックしない")
        .expect("B が走る");
    (ra, rb)
}

/// 両者が最後まで終え、入力の列が一致し、ディレイの切替が全部受け入れられたことを調べる。
fn assert_pair_ok(ra: &Report, rb: &Report, tag: &str) {
    for (r, who) in [(ra, "A"), (rb, "B")] {
        assert!(
            matches!(r.end, End::Finished { .. }),
            "{tag} {who}: {:?}\n{}",
            r.end,
            peer_sim::record::summary(r)
        );
        assert_eq!(r.recs.len(), (SEGS * FRAMES) as usize, "{tag} {who}");
        assert_eq!(r.delay_start, Some(3), "{tag} {who}: 希望の大きい方");
    }
    assert_eq!(ra.role, Some(Role::Host), "{tag}");
    assert_eq!(rb.role, Some(Role::Guest), "{tag}");
    assert_eq!(
        (ra.seat, rb.seat),
        (Some(Seat::P2), Some(Seat::P1)),
        "{tag}"
    );
    assert_eq!(
        (ra.peer_name.as_str(), rb.peer_name.as_str()),
        ("sim-b", "sim-a")
    );
    assert_eq!(ra.recs, rb.recs, "{tag}: 両者の列が食い違う");
    assert_eq!(ra.lat_results.len(), 2, "{tag}");
    assert!(
        ra.lat_results.iter().all(|l| l.result.is_ok()),
        "{tag}: {:?}",
        ra.lat_results
    );
    let last0 = ra.recs.iter().rfind(|r| r.seg == 0).unwrap();
    let last1 = ra.recs.last().unwrap();
    assert_eq!((last0.delay, last1.delay), (5, 1), "{tag}");
    for r in [ra, rb] {
        assert_eq!(
            r.lockstep.unwrap().conflicts,
            0,
            "{tag}: 同じフレームに違う語"
        );
    }
}

/// `sim::word`から計算した列と、各マッチの最初の切替を使うフレームまでを比べる。戻り値は比べたフレームの数。
/// ディレイがdの間、フレームfで使うのはフレームf − dで取ったワード（f < d なら両者とも0）。
/// 切替を使うフレーム（記録の`delay`が変わる行）のワードも古いdのときに取ったものなのでそこまで同じ式で比べられる。
fn check_reference(recs: &[Rec]) -> usize {
    let mut checked = 0;
    let mut start = 3u8;
    for seg in 0..SEGS as u16 {
        let rows: Vec<&Rec> = recs.iter().filter(|r| r.seg == seg).collect();
        let d = u32::from(start);
        for r in &rows {
            let (host, guest) = if r.frame < d {
                (0, 0)
            } else {
                (
                    sim::word(SEED_A, seg, r.frame - d),
                    sim::word(SEED_B, seg, r.frame - d),
                )
            };
            assert_eq!((r.p1, r.p2), (guest, host), "seg {seg} frame {}", r.frame);
            checked += 1;
            if r.delay != start {
                break;
            }
        }
        start = rows.last().map_or(start, |r| r.delay);
    }
    checked
}

fn baseline() -> &'static (Report, Report) {
    static B: OnceLock<(Report, Report)> = OnceLock::new();
    B.get_or_init(|| run_pair(FaultConfig::default(), FaultConfig::default()))
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn lossless_pair_finishes_and_matches_reference() {
    let (ra, rb) = baseline();
    assert_pair_ok(ra, rb, "ロス無し");
    let n = check_reference(&ra.recs);
    // seg 0はフレーム43（40 + 3）まで、seg 1はフレーム65（60 + 5）まで。
    assert_eq!(n, 44 + 66, "参照と比べた数");
    for (r, who) in [(ra, "A"), (rb, "B")] {
        // CHECKは1マッチにつきフレーム0・30・60・90・120の5回。2マッチで10回。
        // 読み込みの短い側が次のマッチのフレーム0のCHECKを送ったとき、相手がまだ前のマッチの最後にいることがある。相手はそれを次のマッチの値として取っておく（`check.rs`）ので数は減らない。
        assert_eq!(r.check_matches, 10, "{who}");
        assert_eq!(r.check_dropped, 0, "{who}");
        assert_eq!(r.end, End::Finished { peer_bye: true }, "{who}");
        assert_eq!(r.faults.dropped + r.faults.delayed + r.faults.dupped, 0);
        assert_eq!(
            r.arrival_to_apply_us.len(),
            (SEGS * FRAMES) as usize - 3 - 5,
            "{who}"
        );
        assert!(r.rtt_ms.is_some(), "{who}: PONG が返っていない");
        let c = r.counts.recv;
        assert_eq!(
            (
                c.bad_tag,
                c.decode_errors,
                c.wrong_session,
                c.foreign,
                c.self_bounce
            ),
            (0, 0, 0, 0, 0),
            "{who}: {c:?}"
        );
    }
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn fixed_loss_pattern_matches_lossless_run() {
    let fa = FaultConfig {
        drop_every: 7,
        drop_run: 3,
        ..FaultConfig::default()
    };
    let fb = FaultConfig {
        drop_every: 5,
        drop_run: 1,
        ..FaultConfig::default()
    };
    let (ra, rb) = run_pair(fa, fb);
    assert_pair_ok(&ra, &rb, "決め打ち");
    assert_eq!(ra.recs, baseline().0.recs, "ロス無しの走行と食い違う");
    assert!(
        ra.faults.dropped > 0 && rb.faults.dropped > 0,
        "落としていない"
    );
}

fn random_fault(seed: u64) -> FaultConfig {
    FaultConfig {
        seed,
        drop_pct: 15,
        delay_pct: 10,
        dup_pct: 5,
        delay_max_ms: 40,
        ..FaultConfig::default()
    }
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn random_loss_seed_1_matches_lossless_run() {
    let (ra, rb) = run_pair(random_fault(1), random_fault(1001));
    assert_pair_ok(&ra, &rb, "乱れ seed 1");
    assert_eq!(ra.recs, baseline().0.recs, "ロス無しの走行と食い違う");
    for r in [&ra, &rb] {
        let f = r.faults;
        assert!(f.dropped > 0 && f.delayed > 0 && f.dupped > 0, "{f:?}");
    }
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn random_loss_seed_2_matches_lossless_run() {
    let (ra, rb) = run_pair(random_fault(2), random_fault(2002));
    assert_pair_ok(&ra, &rb, "乱れ seed 2");
    assert_eq!(ra.recs, baseline().0.recs, "ロス無しの走行と食い違う");
}

/// 相手に付いていく側（`follow`）と、決まったフレーム数でマッチを終える側（先に進む側）を接続する。
/// 先に進む側のディレイは切り替えない。減らす切替をマッチの終わりの近くですると付いていく側が先に進みすぎるため（`sim.rs`の`follow_play`）。
fn run_follow(follower_is_host: bool, ff: FaultConfig, poll_ms: u32) -> (Report, Report) {
    let (mut lead, mut fol, sl, sf) = configs(FaultConfig::default(), ff);
    fol.poll_ms = poll_ms;
    lead.load_ms = 0;
    lead.lat_script.clear();
    lead.segs = 3;
    lead.frames_per_seg = 97;
    fol.follow = true;
    fol.lat_script.clear();
    fol.load_ms = 0;
    fol.segs = 1;
    fol.frames_per_seg = 5;
    if follower_is_host {
        std::mem::swap(&mut lead.role_nonce, &mut fol.role_nonce);
    }
    let tl = thread::spawn(move || sim::run(&lead, sl));
    let tf = thread::spawn(move || sim::run(&fol, sf));
    let rl = tl.join().expect("パニックしない").expect("走る");
    let rf = tf.join().expect("パニックしない").expect("走る");
    (rl, rf)
}

/// `follower_sends_drop`: 付いていく側の送信を落とす実行かどうか。
/// trueのときは付いていく側のBYE(終了)が全部失われることがある。最初の1通の後、先に進む側のPINGへの返答でも`LINGER_MS`の間に2〜3回送るがそれも落ちうる。
/// そのとき先に進む側は60秒待って`Finished { peer_bye: false }`で終わる。付いていく側は相手のBYEを受けてから終えるのでいつも`peer_bye: true`。
fn assert_follow_ok(rl: &Report, rf: &Report, tag: &str, follower_sends_drop: bool) {
    let sum = |r: &Report| peer_sim::record::summary(r);
    assert_eq!(
        rf.end,
        End::Finished { peer_bye: true },
        "{tag} 付\n{}",
        sum(rf)
    );
    if follower_sends_drop {
        assert!(
            matches!(rl.end, End::Finished { .. }),
            "{tag} 先\n{}",
            sum(rl)
        );
    } else {
        assert_eq!(
            rl.end,
            End::Finished { peer_bye: true },
            "{tag} 先\n{}",
            sum(rl)
        );
    }
    assert_eq!(rl.recs.len(), 3 * 97, "{tag}");
    assert_eq!(
        rf.recs, rl.recs,
        "{tag}: 付いていく側の列が先に立つ側と違う"
    );
    assert_eq!(
        rf.follow,
        Some(sim::FollowCounts {
            next_seg: 2,
            peer_selecting: 0,
            ignored: 0
        }),
        "{tag}"
    );
    assert_eq!(rl.follow, None);
    assert_eq!(rf.check_matches, 12, "{tag}");
    assert_eq!(rf.lockstep.unwrap().conflicts, 0, "{tag}");
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn follower_ends_each_seg_where_the_leader_does() {
    let (rl, rf) = run_follow(false, FaultConfig::default(), 20);
    assert_follow_ok(&rl, &rf, "付いていく側がゲスト・受信をまとめる", false);
    assert_eq!(rf.role, Some(Role::Guest));
    let burst = FaultConfig {
        drop_every: 11,
        drop_run: 6,
        ..FaultConfig::default()
    };
    let (rl, rf) = run_follow(true, burst, 1);
    assert_follow_ok(&rl, &rf, "付いていく側がホスト・送りを続けて落とす", true);
    assert_eq!(rf.role, Some(Role::Host));
    assert!(rf.faults.dropped > 100, "{:?}", rf.faults);
}

/// 先に進む側（DLLの代わり）と付いていく側（実機の検証でのpeer_simの役）をディレイ2で接続し、付いていく側の送信だけを`one_way_ms`遅らせる。
/// 先に進む側のstallは、付いていく側の入力が枠に間に合わなかった数になる。
fn run_lagging_follower(one_way_ms: u32) -> (Report, Report) {
    let (mut lead, mut fol, sl, sf) = configs(
        FaultConfig::default(),
        FaultConfig {
            one_way_ms,
            ..FaultConfig::default()
        },
    );
    for c in [&mut lead, &mut fol] {
        c.latency = 2;
        c.load_ms = 0;
        c.lat_script.clear();
    }
    lead.segs = 1;
    lead.frames_per_seg = LAG_FRAMES;
    fol.follow = true;
    fol.segs = 1;
    fol.frames_per_seg = 5;
    let tl = thread::spawn(move || sim::run(&lead, sl));
    let tf = thread::spawn(move || sim::run(&fol, sf));
    let rl = tl.join().expect("パニックしない").expect("走る");
    let rf = tf.join().expect("パニックしない").expect("走る");
    (rl, rf)
}

const LAG_FRAMES: u32 = 180;

/// 両者が最後まで終え、入力の列が一致し、両者のRTTが片道の遅れ`n` msを含むことを調べる。
fn assert_lag_ok(rl: &Report, rf: &Report, n: u32) {
    let sum = |r: &Report| peer_sim::record::summary(r);
    for (r, who) in [(rl, "先"), (rf, "付")] {
        assert_eq!(
            r.end,
            End::Finished { peer_bye: true },
            "{n} ms {who}\n{}",
            sum(r)
        );
        assert_eq!(r.delay_start, Some(2), "{n} ms {who}");
        // 遅れるのは付いていく側の送信だけなのでどちらから測ってもRTTには片道の遅れが1回だけ入る。
        // 上の余裕の60 msは、1 msごとの受信と送信の間隔とほかのビルドが走るときの遅れの分。
        // 両方向に遅れる不具合（RTTが2倍）は120 msの実行で見つかる（240 msは上限の180 msを越える）。
        let rtt = r.rtt_ms.expect("PONG が返った");
        assert!((n..=n + 60).contains(&rtt), "{n} ms {who}: RTT {rtt} ms");
    }
    assert_eq!(rl.one_way_ms, 0);
    assert_eq!(rf.one_way_ms, n);
    assert_eq!(rl.recs.len(), LAG_FRAMES as usize, "{n} ms");
    assert_eq!(rf.recs, rl.recs, "{n} ms: 列が食い違う");
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn one_way_delay_beyond_the_delay_window_stalls_the_leader() {
    // 20 ms: 付いていく側の入力は枠に間に合う。stallはスレッドの起床が遅れた分だけなので180フレームのうち30まで許す。
    // 120 msの側は4分の1（45）以上を求めるので両者は重ならない。
    let (rl, rf) = run_lagging_follower(20);
    assert_lag_ok(&rl, &rf, 20);
    assert!(
        rl.stalls <= 30,
        "20 ms で stall {}\n{}",
        rl.stalls,
        peer_sim::record::summary(&rl)
    );
    // 120 ms: 4フレーム（ディレイ2 + 2）進むごとに120 ms以上かかるので半分以上の枠がstallする。下限は余裕を見て4分の1。
    let (rl, rf) = run_lagging_follower(120);
    assert_lag_ok(&rl, &rf, 120);
    assert!(
        rl.stalls >= LAG_FRAMES / 4,
        "120 ms で stall {}\n{}",
        rl.stalls,
        peer_sim::record::summary(&rl)
    );
    eprintln!(
        "一定の遅れ 120 ms: 先に立つ側の stall {} 回（{} フレームのうち。最大連続 {}）",
        rl.stalls, LAG_FRAMES, rl.max_stall_run
    );
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn pair_at_240_fps_plays_on_the_faster_frame() {
    const FRAMES_240: u32 = 480;
    let (mut ca, mut cb, sa, sb) = configs(FaultConfig::default(), FaultConfig::default());
    for c in [&mut ca, &mut cb] {
        c.segs = 1;
        c.frames_per_seg = FRAMES_240;
        c.load_ms = 0;
        c.lat_script.clear();
    }
    let opts = sim::RunOpts {
        fps: 240,
        ..sim::RunOpts::default()
    };
    let ta = thread::spawn(move || sim::run_opts(&ca, sa, opts));
    let tb = thread::spawn(move || sim::run_opts(&cb, sb, opts));
    let ra = ta.join().expect("パニックしない").expect("走る");
    let rb = tb.join().expect("パニックしない").expect("走る");
    for (r, who) in [(&ra, "A"), (&rb, "B")] {
        let s = peer_sim::record::summary(r);
        assert_eq!(r.end, End::Finished { peer_bye: true }, "{who}\n{s}");
        assert_eq!(r.fps, 240);
        assert!(s.contains("★検査用: ペース 240 fps"), "{s}");
        // 経過 = 接続と選択（数十ms）+ マッチ + 終わりの待ち（`LINGER_MS`）。
        // マッチの480フレームは240 fpsなら2秒、60 fpsなら8秒。stallがあると延びる。
        let play_ms = r.elapsed_ms.saturating_sub(sim::LINGER_MS);
        assert!(
            (2_000..6_000).contains(&play_ms),
            "{who}: 経過 {} ms（終わりの待ちを除いて {play_ms} ms）\n{s}",
            r.elapsed_ms
        );
    }
    assert_eq!(ra.recs.len(), FRAMES_240 as usize);
    assert_eq!(ra.recs, rb.recs, "列が食い違う");
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn run_refuses_non_loopback_peer_before_sending() {
    let (mut ca, _, sa, _sb) = configs(FaultConfig::default(), FaultConfig::default());
    // 範囲の外のアドレスなら理由に範囲の名前が入る（`run`の範囲はloopback）。宛先に使えないアドレスなら「どのネットワークの範囲でも」と出る。
    for (p, why) in [
        ("192.0.2.1:9", "scope = loopback"),
        ("[::ffff:127.0.0.1]:9", "どのネットワークの範囲でも"),
        ("0.0.0.0:9", "どのネットワークの範囲でも"),
    ] {
        ca.peer = p.parse().unwrap();
        let s = sa.try_clone().unwrap();
        match sim::run(&ca, s) {
            Err(SimError::Refused(e)) => assert!(e.contains(why), "{p}: {e}"),
            other => panic!("{p}: 断らなかった: {:?}", other.map(|r| r.end)),
        }
    }
    // 対照: 宛先だけをloopbackにすると断らない。相手がいないので接続はできない。実行が始まることだけを見る。
    ca.peer = "127.0.0.1:9".parse().unwrap();
    ca.max_ms = 50;
    let r = sim::run(&ca, sa).expect("loopback の宛先は断らない");
    assert_eq!(r.end, End::Deadline);
    assert!(r.counts.sends > 0, "走り出して HELLO を送った");
    assert!(!r.deadline_bye);
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn peer_going_silent_after_connecting_ends_with_disconnect() {
    // Bの送信を120通の後から全部落とす。接続と選択は数十通で済むのでマッチの途中になる。
    let fb = FaultConfig {
        drop_after: 120,
        ..FaultConfig::default()
    };
    let (ra, rb) = run_pair(FaultConfig::default(), fb);
    assert_eq!(ra.end, End::Dead, "{}", peer_sim::record::summary(&ra));
    assert_eq!(
        rb.end,
        End::PeerBye(ByeReason::Disconnected),
        "{}",
        peer_sim::record::summary(&rb)
    );
    assert!(
        ra.role.is_some() && !ra.recs.is_empty(),
        "試合に入る前に黙った（検査の前提が崩れた）"
    );
    assert!(ra.recs.len() < (SEGS * FRAMES) as usize);
    assert!(
        ra.elapsed_ms >= higanr_core::liveness::SILENCE_LIMIT_MS,
        "{}",
        ra.elapsed_ms
    );
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn a_peer_of_another_version_is_refused_on_both_sides() {
    let fb = FaultConfig {
        claim_ver: Some(0),
        ..FaultConfig::default()
    };
    let (ra, rb) = run_pair(FaultConfig::default(), fb);
    let now = wire::PROTO_VER;
    assert_eq!(
        ra.end,
        End::HandshakeFailed(FailReason::OtherVersion { theirs: 0 }),
        "{}",
        peer_sim::record::summary(&ra)
    );
    assert_eq!(
        rb.end,
        End::HandshakeFailed(FailReason::OtherVersion { theirs: now }),
        "{}",
        peer_sim::record::summary(&rb)
    );
    for r in [&ra, &rb] {
        assert!(r.role.is_none() && r.recs.is_empty(), "繋がった");
        assert!(
            r.elapsed_ms < handshake::TIMEOUT_MS / 2,
            "時間切れを待った: {} ms",
            r.elapsed_ms
        );
    }
    let sa = peer_sim::record::summary(&ra);
    let sb = peer_sim::record::summary(&rb);
    assert!(sa.contains(&format!("（自分 {now}・相手 0）")), "{sa}");
    assert!(sb.contains(&format!("（自分 0・相手 {now}）")), "{sb}");
    assert!(sa.contains("同じzip"), "{sa}");
    eprintln!(
        "A（{} ms）: {sa}
B（{} ms）: {sb}",
        ra.elapsed_ms, rb.elapsed_ms
    );
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn unanswered_peer_times_out_in_handshake() {
    // Bの送信を全部落とす。Aには1通も届かない（`NothingReceived`）。
    // BにはAのHELLOが届くが、返答が落ちるので接続できない（`NoHandshake`）。
    let fb = FaultConfig {
        drop_pct: 100,
        ..FaultConfig::default()
    };
    let (ra, rb) = run_pair(FaultConfig::default(), fb);
    assert_eq!(ra.end, End::HandshakeFailed(FailReason::NothingReceived));
    assert_eq!(rb.end, End::HandshakeFailed(FailReason::NoHandshake));
    assert!(
        (10_000..12_000).contains(&ra.elapsed_ms),
        "{}",
        ra.elapsed_ms
    );
    for r in [&ra, &rb] {
        assert_eq!((r.retry_window_ms, r.restarts.count), (None, 0));
    }
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn wait_window_keeps_the_handshake_until_a_late_peer_starts() {
    let (mut ca, mut cb, sa, sb) = configs(FaultConfig::default(), FaultConfig::default());
    for c in [&mut ca, &mut cb] {
        c.segs = 1;
        c.frames_per_seg = 60;
        c.load_ms = 0;
        c.lat_script.clear();
        c.max_ms = 40_000;
    }
    let b_addr = sb.local_addr().unwrap();
    drop(sb);
    let opts = sim::RunOpts {
        wait_ms: Some(15_000),
        ..sim::RunOpts::default()
    };
    let ta = thread::spawn(move || sim::run_opts(&ca, sa, opts));
    thread::sleep(std::time::Duration::from_millis(11_000));
    let sb = UdpSocket::bind(b_addr).expect("B のソケットを同じアドレスで開き直せる");
    let tb = thread::spawn(move || sim::run(&cb, sb));
    let ra = ta.join().expect("パニックしない").expect("走る");
    let rb = tb.join().expect("パニックしない").expect("走る");
    let sum = |r: &Report| peer_sim::record::summary(r);
    for (r, who) in [(&ra, "A"), (&rb, "B")] {
        assert_eq!(r.end, End::Finished { peer_bye: true }, "{who}\n{}", sum(r));
    }
    assert_eq!(ra.retry_window_ms, Some(15_000));
    assert_eq!(
        ra.restarts,
        link::Restarts {
            count: 1,
            last: Some((FailReason::NothingReceived, handshake::Restart::Fresh))
        },
        "{}",
        sum(&ra)
    );
    assert!(sum(&ra).contains("作り直した 1 回"), "{}", sum(&ra));
    assert!(ra.elapsed_ms >= 11_000, "{}", ra.elapsed_ms);
    assert_eq!((rb.retry_window_ms, rb.restarts.count), (None, 0));
    assert_eq!(ra.recs.len(), 60);
    assert_eq!(ra.recs, rb.recs, "列が食い違う");
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn deadline_sends_one_finished_bye_and_the_follower_closes() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    let (mut ca, mut cb, sa, sb) = configs(FaultConfig::default(), FaultConfig::default());
    let (a_addr, b_addr) = (sa.local_addr().unwrap(), sb.local_addr().unwrap());
    let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
    let r_addr = relay.local_addr().unwrap();
    for c in [&mut ca, &mut cb] {
        c.peer = r_addr;
        c.load_ms = 0;
        c.lat_script.clear();
    }
    ca.segs = 1;
    ca.frames_per_seg = 100_000;
    ca.max_ms = 3_000;
    cb.follow = true;
    cb.segs = 1;
    cb.frames_per_seg = 5;
    cb.max_ms = 20_000;
    let stop = Arc::new(AtomicBool::new(false));
    // BYEは暗号化されているので中継からは理由が読めない。ヘッダの平文の種類（15 = BYE）で数だけを数える。
    // 理由はBが相手のBYE(終了)を受けて閉じたことで見る。
    let byes: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let relay_thread = {
        let (stop, byes) = (stop.clone(), byes.clone());
        thread::spawn(move || {
            // 時間切れつきの受信は、時間切れと同時に届いた1通を失う。待たずに読む。
            relay.set_nonblocking(true).unwrap();
            let mut buf = [0u8; 2048];
            while !stop.load(Ordering::Relaxed) {
                let Ok((n, from)) = relay.recv_from(&mut buf) else {
                    thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                };
                let bytes = &buf[..n];
                let to = if from == a_addr {
                    if bytes.len() > wire::HEADER_LEN
                        && bytes.starts_with(&wire::MAGIC)
                        && bytes[5] == 15
                    {
                        byes.lock().unwrap().push(bytes[5]);
                    }
                    b_addr
                } else if from == b_addr {
                    a_addr
                } else {
                    continue;
                };
                let _ = relay.send_to(bytes, to);
            }
        })
    };
    let ta = thread::spawn(move || sim::run(&ca, sa));
    let tb = thread::spawn(move || sim::run(&cb, sb));
    let ra = ta.join().expect("パニックしない").expect("走る");
    let rb = tb.join().expect("パニックしない").expect("走る");
    stop.store(true, Ordering::Relaxed);
    relay_thread.join().unwrap();
    let sum = |r: &Report| peer_sim::record::summary(r);

    assert_eq!(ra.end, End::Deadline, "{}", sum(&ra));
    assert!(ra.deadline_bye, "{}", sum(&ra));
    assert!(
        sum(&ra).contains("BYE(終了) を 1 通出して終えた"),
        "{}",
        sum(&ra)
    );
    assert!(
        !ra.recs.is_empty(),
        "試合に入る前に打ち切った（検査の前提が崩れた）"
    );
    assert_eq!(byes.lock().unwrap().len(), 1, "A が出した BYE の数");
    // Bが相手のBYE(終了)を受けて閉じたこと。BYEが届かなければ60秒待って`Dead`になる。
    assert_eq!(rb.end, End::Finished { peer_bye: true }, "{}", sum(&rb));
    assert!(rb.elapsed_ms < 9_000, "{}\n{}", rb.elapsed_ms, sum(&rb));
    // 打ち切った時点でどこまで届いていたかで長さが違うので短い方の長さまでを比べる。
    let n = ra.recs.len().min(rb.recs.len());
    assert!(n > 0);
    assert_eq!(ra.recs[..n], rb.recs[..n], "列が食い違う");
}

// ================= fault matrix =================

/// 攻撃者が送る不正なパケットの1グループ。`key`は本物の鍵で、本物のパケットを途中で書き換えた形を作るためだけに使う。
/// 返すのは (宛先, 攻撃者のポートから送るか（falseは候補にないポートから）, バイト列)。
fn poison_set(
    key: &AuthKey,
    sid: u32,
    a: std::net::SocketAddr,
    b: std::net::SocketAddr,
) -> Vec<(std::net::SocketAddr, bool, Vec<u8>)> {
    // 攻撃者は接続コードの秘密の乱数を知っているが、使い捨ての鍵（向きごとの鍵）は知らないとする。
    // HMACのタグを付けるHELLOは本物を作れるのでそれを途中で書き換えたものを送る。
    // 暗号化するPINGは適当な鍵で暗号化したものを送る。
    let mut buf = [0u8; MAX_DATAGRAM];
    let hello = Message::Hello(wire::Hello {
        proto_ver: wire::PROTO_VER,
        latency: 1,
        name_len: 0,
        mode: wire::Mode::Delay,
        can_rollback: false,
        listable: false,
        role_nonce: 0x0A77_AC4E,
        name: [0; wire::NAME_MAX],
        seat_wish: wire::SeatWish::P1,
        arrival: wire::Arrival::Unknown,
        build: higanr_core::update::wire_build(),
        public: [0x77; 32],
        host_pick: false,
        nat: higanr_core::nat::NatMark::UNKNOWN,
        rollback_delay: 0,
    });
    let n = wire::encode(key, sid, &hello, &mut buf);
    let good_hello = buf[..n].to_vec();
    let mut flipped = good_hello.clone();
    flipped[wire::HEADER_LEN + 1] ^= 0x04;
    let truncated = good_hello[..n - 1].to_vec();
    let guess = higanr_core::seal::DirKeys::from_raw([0xA7; 32], [0xA7; 32]);
    let seq = higanr_core::seal::Seq::new();
    let mut sealed = |sid: u32| {
        let ping = Message::Ping { send_time: 42 };
        let sealer = guess.sealer(higanr_core::seal::Sender::Link);
        let n = wire::seal(&sealer, &seq, sid, &ping, &mut buf).expect("封じられる");
        buf[..n].to_vec()
    };
    let other_key = sealed(sid);
    let old = sid ^ 0x0001_0000;
    let old_session = sealed(old);
    let good = sealed(sid);
    vec![
        (a, true, flipped),
        (a, true, truncated),
        (a, true, other_key),
        (a, true, old_session),
        (a, false, good.clone()),
        (b, false, good),
    ]
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn fault_matrix_over_loopback_drops_poisons_and_matches_lossless_run() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    let (mut ca, mut cb, sa, sb) = configs(FaultConfig::default(), FaultConfig::default());
    let a_addr = sa.local_addr().unwrap();
    let b_addr = sb.local_addr().unwrap();
    let atk = UdpSocket::bind("127.0.0.1:0").unwrap();
    let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
    let atk_addr = atk.local_addr().unwrap();
    let stun = StunFake::spawn().unwrap();
    ca.peer = atk_addr;
    ca.extra_peers = vec![a_addr, b_addr];
    ca.stun = Some(stun.addr());
    cb.stun = Some(stun.addr());
    let sid = ca.session_id;

    let stop = Arc::new(AtomicBool::new(false));
    let sent = Arc::new(AtomicU32::new(0));
    let hellos_at_atk = Arc::new(AtomicU32::new(0));
    let attacker = {
        let (stop, sent, hellos) = (stop.clone(), sent.clone(), hellos_at_atk.clone());
        thread::spawn(move || {
            let key = AuthKey::derive(&cli::DEFAULT_SECRET, sid);
            atk.set_nonblocking(true).unwrap();
            let mut rb = [0u8; 2048];
            while !stop.load(Ordering::Relaxed) {
                for (to, from_atk, bytes) in poison_set(&key, sid, a_addr, b_addr) {
                    let s = if from_atk { &atk } else { &stranger };
                    if s.send_to(&bytes, to).is_ok() {
                        sent.fetch_add(1, Ordering::Relaxed);
                    }
                }
                while let Ok((n, _)) = atk.recv_from(&mut rb) {
                    if n > 0 {
                        hellos.fetch_add(1, Ordering::Relaxed);
                    }
                }
                thread::sleep(std::time::Duration::from_millis(5));
            }
        })
    };
    let ta = thread::spawn(move || sim::run(&ca, sa));
    let tb = thread::spawn(move || sim::run(&cb, sb));
    let ra = ta.join().expect("A がパニックしない").expect("A が走る");
    let rb = tb.join().expect("B がパニックしない").expect("B が走る");
    stop.store(true, Ordering::Relaxed);
    attacker.join().unwrap();

    assert_pair_ok(&ra, &rb, "fault matrix");
    assert_eq!(ra.recs, baseline().0.recs, "ロス無しの走行と食い違う");
    assert_eq!(ra.path, Some(b_addr), "相手でない候補を経路に採った");
    assert_eq!(rb.path, Some(a_addr));
    assert_eq!(
        ra.stun,
        Some(QueryState::Done(a_addr)),
        "STUN で自分のアドレスが取れない"
    );
    assert_eq!(rb.stun, Some(QueryState::Done(b_addr)));
    assert!(stun.answered() >= 2, "偽の応答役が答えていない");
    assert!(
        hellos_at_atk.load(Ordering::Relaxed) > 0,
        "全部の候補へ HELLO を送っていない"
    );
    let rounds = u64::from(sent.load(Ordering::Relaxed)) / 6;
    assert!(
        rounds >= 100,
        "毒を送った回数 {rounds}（効く期間が狭すぎる）"
    );
    let (a, b) = (ra.counts.recv, rb.counts.recv);
    println!(
        "fault matrix: 毒 {rounds} 組 / 攻撃者のアドレスに届いた HELLO {} / A {a:?} / B {b:?}",
        hellos_at_atk.load(Ordering::Relaxed)
    );
    // 実行が終わった後に届いた分は数えられないので送ったグループの半分以上を下限にする。
    // 種類ごとに正しい所で数えたことも見る（改ざんを`decode_errors`に数えていないなど）。
    assert!(
        a.bad_tag >= 3 * rounds / 2,
        "A の bad_tag {a:?}（{rounds} 組）"
    );
    assert!(a.wrong_session >= rounds / 2, "A の wrong_session {a:?}");
    assert!(a.foreign >= rounds / 2, "A の foreign {a:?}");
    assert!(b.foreign >= rounds / 2, "B の foreign {b:?}");
    assert!(a.self_bounce >= 1, "A の跳ね返り {a:?}");
    assert_eq!(a.decode_errors + b.decode_errors, 0, "{a:?} {b:?}");
    assert_eq!(
        (b.bad_tag, b.wrong_session, b.self_bounce),
        (0, 0, 0),
        "{b:?}"
    );
    assert_eq!(
        ra.handshake.wrong_session + ra.handshake.stale_nonce,
        0,
        "{:?}",
        ra.handshake
    );
    assert_eq!(ra.counts.send_refused + rb.counts.send_refused, 0);
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn a_peer_behind_a_moved_port_connects_by_learning_the_source() {
    for wrong_side_is_a in [true, false] {
        let tag = if wrong_side_is_a {
            "外れたのは A（ホスト）"
        } else {
            "外れたのは B（ゲスト）"
        };
        let (mut ca, mut cb, sa, sb) = configs(FaultConfig::default(), FaultConfig::default());
        let a_addr = sa.local_addr().unwrap();
        let b_addr = sb.local_addr().unwrap();
        let stale = UdpSocket::bind("127.0.0.1:0").unwrap();
        let stale_addr = stale.local_addr().unwrap();
        if wrong_side_is_a {
            ca.peer = stale_addr;
        } else {
            cb.peer = stale_addr;
        }
        let ta = thread::spawn(move || sim::run(&ca, sa));
        let tb = thread::spawn(move || sim::run(&cb, sb));
        let ra = ta.join().expect("A がパニックしない").expect("A が走る");
        let rb = tb.join().expect("B がパニックしない").expect("B が走る");
        assert_pair_ok(&ra, &rb, tag);
        assert_eq!(
            ra.recs,
            baseline().0.recs,
            "{tag}: ロス無しの走行と食い違う"
        );
        let (wrong, wrong_report, right_report, want) = if wrong_side_is_a {
            ("A", &ra, &rb, b_addr)
        } else {
            ("B", &rb, &ra, a_addr)
        };
        assert_eq!(
            wrong_report.path,
            Some(want),
            "{tag}: 経路が学んだ送り元でない"
        );
        let c = wrong_report.counts.recv;
        assert_eq!((c.learned, c.learn_refused), (1, 0), "{tag}: {wrong} {c:?}");
        assert_eq!(
            right_report.counts.recv.learned, 0,
            "{tag}: コードどおりの側が学んだ"
        );
        drop(stale);
    }
}

// ================= 選択の台本（`--menu`） =================
//
// A = ホストで1P、B = ゲストで2P。DLLがホスト、peer_simがゲストの実機の検証と同じ形。
// 両者とも台本で選択する。画面は7（難易度）→ 6（選択の外）→ 7 → 8（キャラ）→ 16（マップ）と進み、その後マッチに入る。

const MENU_HOST: &str = "\
screen=7 press=cancel                    # step 1: 難易度の画面の取消で選択の外へ（両者とも）
screen=8 word=RIGHT+X hold=5             # X は画面を移るビットなので落ち、RIGHT（0x80）だけが届く
screen=8 wait=40 press=decide cursor=2   # step 4: 1P が決める
screen=8 wait=10 press=cancel            # step 5: 決めた 1P の取り消し
screen=8 press=decide cursor=7 shift=1   # step 6: 1P が決め直す
screen=16 press=decide value=15          # step 9: マップ −2
";

const MENU_GUEST: &str = "\
screen=6 enter                           # 自分から次の選択に入る（ホストは Recv::PeerSelecting で付いてくる）
screen=7 press=decide value=3            # step 3: 入った直後はホストがまだ来ていないので捨てられ、30 フレーム後に押し直す
screen=8 word=0x44 hold=5                # LEFT+SHIFT
screen=8 wait=180 press=decide cursor=9  # step 7: 2P が決める（ホストの step 6 より十分後）
";

/// 両者に適用されるはずの押下の列 (step, kind, value, screen)。
/// キャラの画面のvalueは bit0 = サイド、bit1 = Shift、bit2〜5 = カーソル。プロトコルの決まりから手で書いた。
/// 合わせ（`Align`）のvalueは難易度ではカーソル、マップでは一覧の値。ホストのpeer_simは`menu_plan::SIM_ALIGN_*`を出す。
/// 難易度とマップの画面では、入るたびに最初の押下より先に合わせが1つ入る。選択の外から入り直したときも同じ。キャラの画面（8）にはない。
fn menu_expected_presses() -> Vec<(u16, StepKind, u8, u8)> {
    use StepKind::{Align as A, Cancel as C, Decide as D};
    vec![
        (0, A, 2, 7),
        (1, C, 0, 7),
        (2, A, 2, 7),
        (3, D, 3, 7),
        (4, D, 0x08, 8), // 1P・カーソル2
        (5, C, 0x00, 8), // 1Pのキャンセル（カーソル0）
        (6, D, 0x1E, 8), // 1P・Shift・カーソル7
        (7, D, 0x25, 8), // 2P・カーソル9
        (8, A, 14, 16),
        (9, D, 15, 16),
    ]
}

const MENU_SEGS: u32 = 1;
const MENU_FRAMES: u32 = 120;

fn run_menu_pair(fa: FaultConfig, fb: FaultConfig) -> (Report, Report) {
    let (mut ca, mut cb, sa, sb) = configs(fa, fb);
    for c in [&mut ca, &mut cb] {
        c.host_seat = Seat::P1;
        c.lat_script.clear();
        c.segs = MENU_SEGS;
        c.frames_per_seg = MENU_FRAMES;
        c.load_ms = 0;
        // BYEが全部失われた側は60秒待って終わるので打ち切りはそれより長くする。
        c.max_ms = 90_000;
    }
    // 初期ライフを変えて、相手のSELECTの値が正しいサイドに届いたかを見分ける。
    cb.life = 3;
    let pa = menu_plan::parse(MENU_HOST).expect("ホストの台本が読める");
    let pb = menu_plan::parse(MENU_GUEST).expect("ゲストの台本が読める");
    let ta = thread::spawn(move || sim::run_with_menu(&ca, sa, Some(&pa)));
    let tb = thread::spawn(move || sim::run_with_menu(&cb, sb, Some(&pb)));
    let ra = ta.join().expect("パニックしない").expect("A が走る");
    let rb = tb.join().expect("パニックしない").expect("B が走る");
    (ra, rb)
}

fn menu_baseline() -> &'static (Report, Report) {
    static B: OnceLock<(Report, Report)> = OnceLock::new();
    B.get_or_init(|| run_menu_pair(FaultConfig::default(), FaultConfig::default()))
}

/// `lossy`: 送信を落とす実行かどうか。trueなら、BYEが全部失われて片側だけが受信の途絶で終わるのは許す（両側ともは許さない）。
fn assert_menu_ok(ra: &Report, rb: &Report, tag: &str, lossy: bool) {
    assert!(
        [ra, rb]
            .iter()
            .any(|r| matches!(r.end, End::Finished { peer_bye: true })),
        "{tag}: 両側とも相手のBYEを受けずに終わった: {:?} / {:?}",
        ra.end,
        rb.end
    );
    for (r, who) in [(ra, "A"), (rb, "B")] {
        assert!(
            matches!(r.end, End::Finished { peer_bye } if peer_bye || lossy),
            "{tag} {who}: {:?}\n{}",
            r.end,
            peer_sim::record::summary(r)
        );
    }
    assert_eq!((ra.role, rb.role), (Some(Role::Host), Some(Role::Guest)));
    assert_eq!((ra.seat, rb.seat), (Some(Seat::P1), Some(Seat::P2)));
    let got: Vec<(u16, StepKind, u8, u8)> = ra
        .presses
        .iter()
        .map(|s| (s.step, s.kind, s.value, s.screen))
        .collect();
    assert_eq!(got, menu_expected_presses(), "{tag}");
    assert_eq!(ra.presses, rb.presses, "{tag}: 両者の押下の列が違う");

    // キャラはカーソルの位置からゲームのキャラの表で調べた値（カーソル7 → 0x0E、カーソル9 → 0x07）。違うキャラなので色はShiftのまま。
    let aa = ra.agreed.expect("A の SELECT が揃った");
    let ab = rb.agreed.expect("B の SELECT が揃った");
    for ag in [&aa, &ab] {
        assert_eq!((ag.difficulty, ag.map), (3, 0xFE), "{tag}");
        assert_eq!(ag.rng_seed, SEED_A as u16, "{tag}: シードはホスト（A）の値");
        assert!(
            !ag.mismatch.map && !ag.mismatch.difficulty,
            "{tag}: {:?}",
            ag.mismatch
        );
    }
    assert_eq!(
        (aa.peer.chara, aa.peer.color, aa.peer.life),
        (0x07, 0, 3),
        "{tag}"
    );
    assert_eq!(
        (ab.peer.chara, ab.peer.color, ab.peer.life),
        (0x0E, 1, 10),
        "{tag}"
    );
    assert_eq!((ab.peer.map, ab.peer.difficulty), (0xFE, 3), "{tag}");

    let ma = ra.menu.as_ref().expect("A の台本の記録");
    let mb = rb.menu.as_ref().expect("B の台本の記録");
    assert_eq!((ma.done, ma.items), (6, 6), "{tag}");
    assert_eq!((mb.done, mb.items), (4, 4), "{tag}");
    assert_eq!((ma.left_to_mode, mb.left_to_mode), (1, 1), "{tag}");
    assert_eq!((ma.selections, mb.selections), (2, 2), "{tag}");
    // ゲストは画面の合わせが届いてから要求するのでホストがその画面に来る前の要求が捨てられることはない。
    // それでもゲストの押し直しの数は調べない。PCの負荷が高いとホストの押下が同じstepを先に取り、ゲストの要求が捨てられることがあるため（重なればホストを採る）。
    // 押し直しの動きは`menu_plan`の検査が見る。
    assert_eq!(ma.retries, 0, "{tag}: ホストは押し直しを数えない");
    for m in [ma, mb] {
        let md = m.model.expect("模型");
        assert_eq!(
            (md.screen(), md.difficulty(), md.map_item()),
            (16, Some(3), Some(15)),
            "{tag}"
        );
        assert_eq!(
            md.decided(0).map(|d| (d.chara, d.color)),
            Some((0x0E, 1)),
            "{tag}"
        );
        assert_eq!(
            md.decided(1).map(|d| (d.chara, d.color)),
            Some((0x07, 0)),
            "{tag}"
        );
    }
    // 台本の`word=`で出したMENUのワードが、1Pが最初に決定する前（step 4の間）に相手へ届いていること。画面を移るビットは落ちている。
    assert!(
        ma.remote_words.contains(&(4, 0x44)),
        "{tag}: {:?}",
        ma.remote_words
    );
    assert!(
        mb.remote_words.contains(&(4, 0x80)),
        "{tag}: {:?}",
        mb.remote_words
    );
    for (_, w) in ma.remote_words.iter().chain(&mb.remote_words) {
        assert_eq!(
            w & 0x100B,
            0,
            "{tag}: 画面を移るビットが MENU のワードに乗った"
        );
    }

    assert_eq!(ra.recs.len(), (MENU_SEGS * MENU_FRAMES) as usize, "{tag}");
    assert_eq!(ra.recs, rb.recs, "{tag}: 試合の列が違う");
    for r in [ra, rb] {
        assert!(r.check_matches > 0, "{tag}");
        assert_eq!(r.lockstep.unwrap().conflicts, 0, "{tag}");
    }
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn menu_plans_walk_7_8_16_and_play() {
    let (ra, rb) = menu_baseline();
    assert_menu_ok(ra, rb, "ロス無し", false);
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn menu_plans_under_random_loss_match_lossless_run() {
    let (ra, rb) = run_menu_pair(random_fault(3), random_fault(3003));
    assert_menu_ok(&ra, &rb, "乱れ seed 3", true);
    let (ba, _) = menu_baseline();
    assert_eq!(ra.presses, ba.presses, "ロス無しの走行と押下の列が違う");
    assert_eq!(ra.agreed, ba.agreed, "ロス無しの走行と揃った値が違う");
    assert_eq!(ra.recs, ba.recs, "ロス無しの走行と試合の列が違う");
    for r in [&ra, &rb] {
        let f = r.faults;
        assert!(f.dropped > 0 && f.delayed > 0 && f.dupped > 0, "{f:?}");
    }
}

struct Direct<'a> {
    sock: &'a UdpSocket,
    peer: std::net::SocketAddr,
}

impl Outlet for Direct<'_> {
    fn send(&mut self, to: std::net::SocketAddr, bytes: &[u8]) {
        assert_eq!(to, self.peer, "候補は 1 つなのに別の宛先へ送った");
        let _ = self.sock.send_to(bytes, to);
    }
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn menu_mismatched_screen_ends_with_cancel_bye() {
    for (screen, diverges) in [(8u8, true), (7u8, false)] {
        let (ca, mut cb, sa, sb) = configs(FaultConfig::default(), FaultConfig::default());
        cb.max_ms = 8_000;
        let pb = menu_plan::parse("screen=8 word=LEFT hold=1\n").unwrap();
        let tb = thread::spawn(move || sim::run_with_menu(&cb, sb, Some(&pb)));

        let guest_addr = ca.peer;
        sa.set_nonblocking(true).unwrap();
        let t0 = Instant::now();
        let now = || t0.elapsed().as_millis() as u32;
        let mut lk = Link::new(
            link::Config::single(
                handshake::Config {
                    session_id: 0x5EED_0001,
                    role_nonce: u64::MAX,
                    latency: 2,
                    name: Name::new("fake-host"),
                    host_seat: Seat::P1,
                },
                cli::DEFAULT_SECRET,
                guest_addr,
                peer_sim::keys::fresh_seed(),
            ),
            now(),
        );
        let mut buf = [0u8; 2048];
        let mut entered = false;
        let mut pressed = false;
        let mut next_frame = 0u32;
        let mut peer_bye = None;
        while now() < 6_000 {
            let n = now();
            let mut out = Direct {
                sock: &sa,
                peer: guest_addr,
            };
            while let Ok((len, from)) = sa.recv_from(&mut buf) {
                lk.on_datagram(from, &buf[..len], n, &mut out);
            }
            lk.poll(n, &mut out);
            if let Some(c) = lk.connected_mut() {
                if !entered {
                    c.enter_selection();
                    entered = true;
                }
                peer_bye = c.liveness().peer_bye();
                if peer_bye.is_some() {
                    break;
                }
                if n >= next_frame {
                    next_frame = n + 16;
                    let press = (!pressed && c.selection().peer_present()).then_some(Press {
                        kind: StepKind::Decide,
                        value: 1,
                        screen,
                    });
                    let fo = c.selection_frame(0, press, true, &mut out, |_| link::SelExit::Stay);
                    pressed |= fo.apply.is_some();
                }
            }
            thread::sleep(std::time::Duration::from_millis(1));
        }
        let rb = tb.join().expect("パニックしない").expect("走る");
        let md = rb.menu.as_ref().and_then(|m| m.model).expect("模型");
        if diverges {
            assert!(
                matches!(
                    rb.end,
                    End::MenuDiverged {
                        mismatch: menu_model::Mismatch::Screen { model: 7, step: 8 },
                        ..
                    }
                ),
                "{}",
                peer_sim::record::summary(&rb)
            );
            assert_eq!(
                peer_bye,
                Some(ByeReason::Cancelled),
                "偽のホストが BYE(取消) を受けた"
            );
            assert_eq!(md.screen(), 7);
        } else {
            assert!(pressed);
            assert_eq!(md.screen(), 8, "{}", peer_sim::record::summary(&rb));
            assert!(!matches!(rb.end, End::MenuDiverged { .. }), "{:?}", rb.end);
        }
    }
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn jittered_one_way_delay_keeps_both_sequences_equal() {
    let jf = |seed| FaultConfig {
        seed,
        one_way_ms: 30,
        jitter_ms: 40,
        ..FaultConfig::default()
    };
    let (ra, rb) = run_pair(jf(11), jf(1011));
    assert_pair_ok(&ra, &rb, "揺らぎ");
    assert_eq!(ra.recs, baseline().0.recs, "ロス無しの走行と食い違う");
    for (r, who) in [(&ra, "A"), (&rb, "B")] {
        assert_eq!(
            r.check_matches,
            10,
            "{who}\n{}",
            peer_sim::record::summary(r)
        );
        assert_eq!(r.check_dropped, 0, "{who}");
        assert_eq!(r.one_way_ms, 30, "{who}");
        assert_eq!(r.faults.dropped + r.faults.delayed + r.faults.dupped, 0);
        assert!(
            r.faults.jittered * 10 > r.faults.decided * 9,
            "{who}: 揺らぎを足した送り {} / 運命を決めた送り {}",
            r.faults.jittered,
            r.faults.decided
        );
        eprintln!(
            "揺らぎ 30+0〜40 ms {who}: stall {} 回（{} フレームのうち。最大連続 {}）、RTT {:?} ms",
            r.stalls,
            SEGS * FRAMES,
            r.max_stall_run,
            r.rtt_ms
        );
    }
}

// ================= 遅延とロスを作る中継（`--shape`） =================
//
// 本物の花映塚2台の間に挟む中継をpeer_sim 2つの間に挟んで試す。
// peer_simの送信は壊さない。中継だけが、向きごとに別の乱数で落とす・遅らせる・重ねる。
// 両者の宛先は中継のポート（`via_a`・`via_b`）になる。

fn relay_faults(seed: u64) -> FaultConfig {
    FaultConfig {
        seed,
        one_way_ms: 20,
        drop_pct: 2,
        jitter_ms: 30,
        ..FaultConfig::default()
    }
}

fn run_pair_via_relay(
    a2b: FaultConfig,
    b2a: FaultConfig,
) -> (Report, Report, peer_sim::shape::Report) {
    use peer_sim::shape;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (mut ca, mut cb, sa, sb) = configs(FaultConfig::default(), FaultConfig::default());
    let va = UdpSocket::bind("127.0.0.1:0").expect("loopback に bind できる");
    let vb = UdpSocket::bind("127.0.0.1:0").expect("loopback に bind できる");
    let args = shape::Args {
        a: sa.local_addr().unwrap(),
        b: sb.local_addr().unwrap(),
        via_a: va.local_addr().unwrap(),
        via_b: vb.local_addr().unwrap(),
        a2b,
        b2a,
        max_sec: 120,
    };
    // Aは中継のA向けのポートへ、BはB向けのポートへ送る（DLLのiniの`peer`と同じ向き）。
    ca.peer = args.via_a;
    cb.peer = args.via_b;
    let stop = Arc::new(AtomicBool::new(false));
    let st = Arc::clone(&stop);
    let relay = thread::spawn(move || {
        shape::run_with_sockets(&args, va, vb, &st, &mut |_| {}).expect("中継が走る")
    });
    let ta = thread::spawn(move || sim::run(&ca, sa));
    let tb = thread::spawn(move || sim::run(&cb, sb));
    let ra = ta.join().expect("A がパニックしない").expect("A が走る");
    let rb = tb.join().expect("B がパニックしない").expect("B が走る");
    stop.store(true, Ordering::Relaxed);
    let rr = relay.join().expect("中継がパニックしない");
    (ra, rb, rr)
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn relay_with_lag_and_loss_keeps_lockstep_and_checks_equal() {
    let (ra, rb, rr) = run_pair_via_relay(relay_faults(11), relay_faults(12));
    assert_pair_ok(&ra, &rb, "中継越し");
    assert_eq!(ra.recs, baseline().0.recs, "ロス無しの走行と食い違う");
    for (r, who) in [(&ra, "A"), (&rb, "B")] {
        assert!(
            r.check_matches > 0,
            "{who}: CHECK が 1 度も比べられていない"
        );
        let c = r.counts.recv;
        assert_eq!(
            c.foreign, 0,
            "{who}: 相手のアドレス以外から受けた（中継のポートが相手のはず）"
        );
        assert_eq!(
            c.bad_tag + c.decode_errors,
            0,
            "{who}: 中継が中身を変えた {c:?}"
        );
    }
    for (c, dir) in [(&rr.a2b, "A→B"), (&rr.b2a, "B→A")] {
        assert!(c.received > 200, "{dir}: 受けた {}", c.received);
        assert!(
            c.dropped > 0 && c.jittered * 10 > c.received * 8,
            "{dir}: 乱れが効いていない {c:?}"
        );
        assert_eq!((c.foreign, c.send_errors), (0, 0), "{dir}: {c:?}");
        // 中継が送った数は「受けた − 落とした + 重ねた」を越えない。
        // 止めたときに遅らせている途中だったパケットの分だけ少ないことがある。
        let expect = c.received - c.dropped + c.dupped;
        assert!(
            c.emitted <= expect && expect - c.emitted <= 15,
            "{dir}: 出した数が合わない（期待 {expect}）{c:?}"
        );
    }
    // 中継が受けた数は両者が送った数とほぼ同じ。止める直前に届いた分を読み切らないので少しだけ少ないことがある。
    for (got, sent, who) in [
        (rr.a2b.received, ra.counts.sends, "A"),
        (rr.b2a.received, rb.counts.sends, "B"),
    ] {
        assert!(
            got <= sent && sent - got <= 10,
            "{who} の送り {sent} 通に対し、中継が受けたのは {got} 通"
        );
    }
    for (r, who) in [(&ra, "A"), (&rb, "B")] {
        assert!(
            r.rtt_ms.expect("PONG が返った") >= 40,
            "{who}: RTT {:?}",
            r.rtt_ms
        );
    }
    eprintln!("{}", peer_sim::shape::line(rr.elapsed_ms, &rr.a2b, &rr.b2a));
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn relay_dropping_only_b_to_a_leaves_a_deaf_and_b_unanswered() {
    let b2a = FaultConfig {
        drop_pct: 100,
        ..FaultConfig::default()
    };
    let (ra, rb, rr) = run_pair_via_relay(FaultConfig::default(), b2a);
    assert_eq!(ra.end, End::HandshakeFailed(FailReason::NothingReceived));
    assert_eq!(rb.end, End::HandshakeFailed(FailReason::NoHandshake));
    let (x, y) = (rr.a2b, rr.b2a);
    assert!(
        x.received > 0 && x.dropped == 0 && x.emitted == x.received,
        "{x:?}"
    );
    assert!(
        y.received > 0 && y.dropped == y.received && y.emitted == 0,
        "{y:?}"
    );
}

// ================= rollback（`--mode rollback`） =================
//
// rollbackに決まった2つのpeer_simを、遅れとロスのある中継（`--shape`）越しに接続する。
// ディレイの切替の台本は使わない（rollbackでは使えない）。
// 確定した入力の列は、同じディレイのdelay方式の列と同じになるはず。

fn run_mode_pair_via_relay(
    a2b: FaultConfig,
    b2a: FaultConfig,
    wa: ModeWish,
    wb: ModeWish,
) -> (Report, Report, peer_sim::shape::Report) {
    run_mode_pair_via_relay_sync(a2b, b2a, wa, wb, true)
}

fn run_mode_pair_via_relay_sync(
    a2b: FaultConfig,
    b2a: FaultConfig,
    wa: ModeWish,
    wb: ModeWish,
    time_sync: bool,
) -> (Report, Report, peer_sim::shape::Report) {
    use peer_sim::shape;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (mut ca, mut cb, sa, sb) = configs(FaultConfig::default(), FaultConfig::default());
    ca.lat_script.clear();
    cb.lat_script.clear();
    let va = UdpSocket::bind("127.0.0.1:0").expect("loopback に bind できる");
    let vb = UdpSocket::bind("127.0.0.1:0").expect("loopback に bind できる");
    let args = shape::Args {
        a: sa.local_addr().unwrap(),
        b: sb.local_addr().unwrap(),
        via_a: va.local_addr().unwrap(),
        via_b: vb.local_addr().unwrap(),
        a2b,
        b2a,
        max_sec: 120,
    };
    ca.peer = args.via_a;
    cb.peer = args.via_b;
    let stop = Arc::new(AtomicBool::new(false));
    let st = Arc::clone(&stop);
    let relay = thread::spawn(move || {
        shape::run_with_sockets(&args, va, vb, &st, &mut |_| {}).expect("中継が走る")
    });
    let opts = |mode| sim::RunOpts {
        mode,
        time_sync,
        ..sim::RunOpts::default()
    };
    let (oa, ob) = (opts(wa), opts(wb));
    let ta = thread::spawn(move || sim::run_opts(&ca, sa, oa));
    let tb = thread::spawn(move || sim::run_opts(&cb, sb, ob));
    let ra = ta.join().expect("A がパニックしない").expect("A が走る");
    let rb = tb.join().expect("B がパニックしない").expect("B が走る");
    stop.store(true, Ordering::Relaxed);
    let rr = relay.join().expect("中継がパニックしない");
    (ra, rb, rr)
}

/// 記録の全部の行を、ディレイがずっと`d`のときの列（`sim::word`から計算する）と比べる。ホスト（A）は2P、ゲスト（B）は1P。
/// フレームfで使うのはフレームf − dで取ったワード（f < d なら0）。
fn assert_fixed_delay_reference(recs: &[Rec], d: u8, tag: &str) {
    let d32 = u32::from(d);
    let mut n = 0;
    for seg in 0..SEGS as u16 {
        let rows: Vec<&Rec> = recs.iter().filter(|r| r.seg == seg).collect();
        assert_eq!(rows.len(), FRAMES as usize, "{tag}: seg {seg} の行数");
        for (i, r) in rows.iter().enumerate() {
            assert_eq!(r.frame, i as u32, "{tag}: seg {seg} のフレームの並び");
            let (host, guest) = if r.frame < d32 {
                (0, 0)
            } else {
                (
                    sim::word(SEED_A, seg, r.frame - d32),
                    sim::word(SEED_B, seg, r.frame - d32),
                )
            };
            assert_eq!(
                (r.p1, r.p2),
                (guest, host),
                "{tag}: seg {seg} frame {}",
                r.frame
            );
            assert_eq!(r.delay, d, "{tag}: 記録の delay の欄");
            n += 1;
        }
    }
    assert_eq!(n, (SEGS * FRAMES) as usize, "{tag}");
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn rollback_pair_over_a_jittering_relay_confirms_the_same_rows() {
    // 片道20 ms + パケットごとに0〜30 msの揺らぎ + 2 %のロス（`relay_faults`）。
    // 片道がディレイの1フレーム（17 ms）より長いので相手の入力はたいてい間に合わず予測で進む。
    let (ra, rb, rr) = run_mode_pair_via_relay(
        relay_faults(21),
        relay_faults(22),
        ModeWish::rollback(1),
        ModeWish::rollback(4),
    );
    for (r, who) in [(&ra, "A"), (&rb, "B")] {
        assert!(
            matches!(r.end, End::Finished { .. }),
            "{who}: {:?}\n{}",
            r.end,
            peer_sim::record::summary(r)
        );
        assert_eq!(r.mode, Some(Mode::Rollback), "{who}");
        assert_eq!(r.delay_start, Some(1), "{who}: D はホスト（A）の値");
        assert!(
            r.check_matches > 0,
            "{who}: CHECK が 1 度も比べられていない"
        );
        let s = r.rollback.expect("rollback の数");
        assert_eq!(s.faults, 0, "{who}: {s:?}");
        assert!(s.max_ahead_seen <= 8, "{who}: N − F が R を越えた {s:?}");
        eprintln!(
            "rollback 中継越し {who}: stall {} 回（{} フレームのうち）/ {s:?}",
            r.stalls,
            SEGS * FRAMES
        );
    }
    // 予測と進め直しが少なくとも片方で起きたこと。遅れが効いていないと0のままになる。
    // 両方では起きないことがある。Aは読み込みが短く先にマッチに入り、上限Rまで先に進んだまま止まっては進む。そのためBにはAの入力がいつも先に届く。
    // 時刻合わせで進み具合が揃った後も、片道がディレイより長いので予測は残る。
    let (sa, sb) = (ra.rollback.unwrap(), rb.rollback.unwrap());
    assert!(
        sa.live_predicted + sb.live_predicted > 0
            && sa.resims + sb.resims > 0
            && sa.resim_confirmed_ticks + sb.resim_confirmed_ticks > 0,
        "予測と進め直しが起きていない A {sa:?} / B {sb:?}"
    );
    assert_eq!(ra.role, Some(Role::Host));
    assert_eq!(ra.recs, rb.recs, "両者の確定の列が食い違う");
    assert_fixed_delay_reference(&ra.recs, 1, "rollback");
    for (c, dir) in [(&rr.a2b, "A→B"), (&rr.b2a, "B→A")] {
        assert!(
            c.dropped > 0 && c.jittered * 10 > c.received * 8,
            "{dir}: 乱れが効いていない {c:?}"
        );
    }
    eprintln!("{}", peer_sim::shape::line(rr.elapsed_ms, &rr.a2b, &rr.b2a));
}

fn predicted_share(s: &higanr_core::rollback::Stats) -> (u32, u32) {
    (
        s.live_predicted,
        s.live_confirmed + s.live_unconfirmed_real + s.live_predicted,
    )
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn rollback_time_sync_lowers_the_early_starters_prediction_over_loopback() {
    let mut share = Vec::new();
    for sync in [false, true] {
        let (ra, rb, _) = run_mode_pair_via_relay_sync(
            FaultConfig::default(),
            FaultConfig::default(),
            ModeWish::rollback(1),
            ModeWish::rollback(1),
            sync,
        );
        for (r, who) in [(&ra, "A"), (&rb, "B")] {
            assert!(
                matches!(r.end, End::Finished { .. }),
                "sync={sync} {who}: {:?}\n{}",
                r.end,
                peer_sim::record::summary(r)
            );
            assert_eq!(r.mode, Some(Mode::Rollback), "{who}");
            assert!(r.check_matches > 0, "sync={sync} {who}");
        }
        assert_eq!(ra.recs, rb.recs, "sync={sync}: 両者の確定の列が食い違う");
        assert_fixed_delay_reference(&ra.recs, 1, "rollback 時刻合わせ");
        let (sa, sb) = (ra.rollback.unwrap(), rb.rollback.unwrap());
        assert_eq!((sa.faults, sb.faults), (0, 0));
        let (pa, na) = predicted_share(&sa);
        let (pb, nb) = predicted_share(&sb);
        eprintln!(
            "sync={sync}: A(先) 予測 {pa} / 入力の地点の更新 {na}・進め直しの予測の更新 {}・時刻合わせの待ち {}・stall {} / B(後ろ) 予測 {pb} / {nb}・待ち {}・stall {}",
            sa.resim_predicted_ticks, sa.waits_sync, ra.stalls, sb.waits_sync, rb.stalls
        );
        if sync {
            assert!(sa.waits_sync > 0, "先の側が待っていない {sa:?}");
        } else {
            assert_eq!((sa.waits_sync, sb.waits_sync), (0, 0));
        }
        share.push((pa, na, sa.resim_predicted_ticks));
    }
    let ((p0, n0, r0), (p1, n1, r1)) = (share[0], share[1]);
    assert!(
        u64::from(p1) * u64::from(n0) < u64::from(p0) * u64::from(n1),
        "予測の割合が減っていない: なし {p0} / {n0}、あり {p1} / {n1}"
    );
    assert!(
        r1 < r0,
        "予測の進め直しの更新が減っていない: なし {r0}、あり {r1}"
    );
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn one_rollback_wish_is_enough_whichever_side_it_comes_from() {
    // Dはホスト（A）の値。delay方式を望んだホストも自分のDを名乗っている。
    let host_default = ModeWish::DELAY.rollback_delay;
    for (wa, wb, d) in [
        (ModeWish::rollback(2), ModeWish::DELAY, 2),
        (ModeWish::DELAY, ModeWish::rollback(4), host_default),
    ] {
        let (ra, rb, _) =
            run_mode_pair_via_relay(FaultConfig::default(), FaultConfig::default(), wa, wb);
        for (r, who) in [(&ra, "A"), (&rb, "B")] {
            assert!(matches!(r.end, End::Finished { .. }), "{who}: {:?}", r.end);
            assert_eq!(r.mode, Some(Mode::Rollback), "{who}");
            assert_eq!(r.delay_start, Some(d), "{who}: D はホスト（A）の値");
            assert_eq!(r.rollback.expect("rollback の数").faults, 0, "{who}");
        }
        assert_eq!(ra.recs, rb.recs);
        assert_fixed_delay_reference(&ra.recs, d, "片方だけの rollback");
    }
}

// ================= 相手に付いていくrollback（`--follow --mode rollback`） =================
//
// マッチの長さを決める側（`--frames`。DLLの代わり）と付いていく側（`--follow`。実機の検証でのpeer_simの役）を、両者ともrollbackで接続する。
// 壊すのは付いていく側の送信だけ。delay方式の付いていく検査も同じ。

struct RbFollow {
    /// 付いていく側をホストにするかどうか。
    follower_is_host: bool,
    lead_frames: u32,
    /// 決める側のマッチの前の待ち（ms）。長いほど、最後の入力が届いてから次のマッチのINPUTが届くまでの間が空く。
    lead_load_ms: u32,
    ff: FaultConfig,
}

const RB_FOLLOW_SEGS: u32 = 3;

fn run_rollback_follow(o: &RbFollow) -> (Report, Report) {
    let (mut lead, mut fol, sl, sf) = configs(FaultConfig::default(), o.ff);
    lead.load_ms = o.lead_load_ms;
    lead.lat_script.clear();
    lead.segs = RB_FOLLOW_SEGS;
    lead.frames_per_seg = o.lead_frames;
    fol.follow = true;
    fol.lat_script.clear();
    fol.load_ms = 0;
    fol.segs = 1;
    fol.frames_per_seg = 5;
    if o.follower_is_host {
        std::mem::swap(&mut lead.role_nonce, &mut fol.role_nonce);
    }
    // 決める側は時刻合わせを切り、上限Rまで先に進ませる。マッチの最後のフレームが予測の更新になる。
    // この形でないと、決める側が最後のフレームで待っている間に次のフレームの入力を取る不具合を見逃す。
    let lead_opts = sim::RunOpts {
        mode: ModeWish::rollback(1),
        time_sync: false,
        ..sim::RunOpts::default()
    };
    let fol_opts = sim::RunOpts {
        mode: ModeWish::rollback(1),
        ..sim::RunOpts::default()
    };
    let tl = thread::spawn(move || sim::run_opts(&lead, sl, lead_opts));
    let tf = thread::spawn(move || sim::run_opts(&fol, sf, fol_opts));
    let rl = tl.join().expect("パニックしない").expect("走る");
    let rf = tf.join().expect("パニックしない").expect("走る");
    (rl, rf)
}

/// 両者が最後まで終え、確定した列が一致し、`sim::word`から計算した列（ディレイ1）とも一致することを調べる。付いていく側が次のマッチのINPUTで2回進んだことも調べる。
/// 決める側が最後のフレームを予測で更新して待ったかどうかはここでは調べない。決める側のスレッドが遅れるとその形にならない実行があるので`run_rb_follow_until_shape`が走らせ直して調べる。
fn assert_rb_follow_ok(
    rl: &Report,
    rf: &Report,
    o: &RbFollow,
    tag: &str,
) -> higanr_core::rollback::Stats {
    let sum = |r: &Report| peer_sim::record::summary(r);
    for (r, who) in [(rl, "決"), (rf, "付")] {
        assert!(
            matches!(r.end, End::Finished { .. }),
            "{tag} {who}: {:?}\n決める側の行 {} 付いていく側の行 {}\n付いていく側\n{}",
            r.end,
            rl.recs.len(),
            rf.recs.len(),
            sum(rf)
        );
        assert_eq!(r.mode, Some(Mode::Rollback), "{tag} {who}");
        assert_eq!(r.delay_start, Some(1), "{tag} {who}: D はホストの値");
        assert_eq!(r.rollback.expect("rollback の数").faults, 0, "{tag} {who}");
    }
    assert_eq!(
        rf.end,
        End::Finished { peer_bye: true },
        "{tag}\n{}",
        sum(rf)
    );
    let frames = o.lead_frames;
    assert_eq!(
        rl.recs.len(),
        (RB_FOLLOW_SEGS * frames) as usize,
        "{tag} 決める側の行数"
    );
    assert_eq!(rf.recs, rl.recs, "{tag}: 付いていく側の列が決める側と違う");
    for seg in 0..RB_FOLLOW_SEGS as u16 {
        let rows: Vec<&Rec> = rf.recs.iter().filter(|r| r.seg == seg).collect();
        assert_eq!(rows.len(), frames as usize, "{tag}: seg {seg} の行数");
        for (i, r) in rows.iter().enumerate() {
            assert_eq!(r.frame, i as u32, "{tag}: seg {seg} のフレームの並び");
            let (host, guest) = if r.frame < 1 {
                (0, 0)
            } else {
                (
                    sim::word(SEED_A, seg, r.frame - 1),
                    sim::word(SEED_B, seg, r.frame - 1),
                )
            };
            assert_eq!(
                (r.p1, r.p2, r.delay),
                (guest, host, 1),
                "{tag}: seg {seg} frame {}",
                r.frame
            );
        }
    }
    assert_eq!(
        rf.follow,
        Some(sim::FollowCounts {
            next_seg: 2,
            peer_selecting: 0,
            ignored: 0
        }),
        "{tag}"
    );
    assert_eq!(rl.follow, None);
    // CHECKはマッチごとに30フレームおき。付いていく側は確定した列から作るので全部一致する。
    // 数を調べるのは付いていく側だけ。決める側は、遅れて届く最後のCHECKを待たずに終えることがある。
    assert_eq!(
        rf.check_matches,
        RB_FOLLOW_SEGS * frames.div_ceil(30),
        "{tag}: CHECK の比べた数"
    );
    let (sl, sf) = (rl.rollback.unwrap(), rf.rollback.unwrap());
    assert_eq!(
        (sf.live_predicted, sf.resims, sf.live_unconfirmed_real),
        (0, 0, 0),
        "{tag}: 付いていく側が予測した {sf:?}"
    );
    eprintln!(
        "{tag}: 決める側 hold {} / 予測 {} / 進め直し {} / stall {}、付いていく側の送り {:?}",
        sl.holds_set, sl.live_predicted, sl.resims, rl.stalls, rf.faults
    );
    sl
}

const RB_FOLLOW_ATTEMPTS: u32 = 3;

/// 決める側が全部のマッチの最後のフレームを予測で更新して待つ形（`holds_ended >= RB_FOLLOW_SEGS`）になるまで、最大`RB_FOLLOW_ATTEMPTS`回走らせる。
/// `assert_rb_follow_ok`と`extra`は毎回調べる。最後までその形にならなければ、各回の`holds_*`を出して失敗にする。
fn run_rb_follow_until_shape(o: &RbFollow, tag: &str, extra: impl Fn(&Report, &Report)) {
    let mut seen: Vec<String> = Vec::new();
    for attempt in 1..=RB_FOLLOW_ATTEMPTS {
        let (rl, rf) = run_rollback_follow(o);
        let sl = assert_rb_follow_ok(&rl, &rf, o, tag);
        extra(&rl, &rf);
        if sl.holds_ended >= RB_FOLLOW_SEGS {
            return;
        }
        seen.push(format!(
            "{attempt} 回目: holds_set {} / holds_ended {} / holds_released {} / holds_rearmed {}  {sl:?}",
            sl.holds_set, sl.holds_ended, sl.holds_released, sl.holds_rearmed
        ));
    }
    panic!(
        "{tag}: 決める側が全部の seg の最後のフレームを予測で更新して待つ形（holds_ended >= {RB_FOLLOW_SEGS}）に {RB_FOLLOW_ATTEMPTS} 回走っても\
         ならなかった（この検査が見たい形が足りない）\n{}",
        seen.join("\n")
    );
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn rollback_follower_ends_each_seg_where_the_leader_does() {
    // 付いていく側の送信を片道40 ms遅らせる。決める側は相手の入力を待たずに先へ進み、マッチの最後を予測で更新する。
    let slow = FaultConfig {
        one_way_ms: 40,
        ..FaultConfig::default()
    };
    for (follower_is_host, lead_frames, lead_load_ms, tag) in [
        (false, 97, 0, "決める側がホスト・97 フレーム・読み込み 0"),
        (
            false,
            151,
            30,
            "決める側がホスト・151 フレーム・読み込み 30",
        ),
        (true, 97, 0, "付いていく側がホスト・97 フレーム"),
    ] {
        let o = RbFollow {
            follower_is_host,
            lead_frames,
            lead_load_ms,
            ff: slow,
        };
        run_rb_follow_until_shape(&o, tag, |_rl, rf| {
            assert_eq!(
                rf.role,
                Some(if follower_is_host {
                    Role::Host
                } else {
                    Role::Guest
                }),
                "{tag}"
            );
        });
    }
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn rollback_follower_survives_a_jittering_lossy_send() {
    let ff = FaultConfig {
        seed: 31,
        one_way_ms: 30,
        jitter_ms: 20,
        drop_pct: 15,
        ..FaultConfig::default()
    };
    let o = RbFollow {
        follower_is_host: false,
        lead_frames: 121,
        lead_load_ms: 30,
        ff,
    };
    run_rb_follow_until_shape(&o, "揺れ・落とし", |_rl, rf| {
        assert!(
            rf.faults.dropped > 0 && rf.faults.jittered > 0,
            "乱れが効いていない {:?}",
            rf.faults
        );
    });
}
