//! DLLとpeer_simを同じプロセスのloopbackで対戦させる検査。接続 → 選択 → 試合（再戦も）→ BYEを通す。
//! DLLの側は本物の通信層（`net_udp`: ソケット・受信スレッド・リング・待機タイマー）と`NetPlay`を使い、ゲームだけを偽物（`FakeGame`）にする。
//!
//! 見ること:
//! - 使ったフレームの (seg, frame, 1P, 2P)の列とCHECK（入力の列のダイジェスト）がDLLとpeer_simで一致する
//! - 描画だけのフレームの後に自分の入力を読み直さない
//! - ゲームのスレッドの`on_input`が確保しない
//!
//! `peer_sim_follows_*`はマッチごとに長さの違う偽のゲームに、長さを知らないpeer_simを付いていかせる。
//! `peer_sim_menu_plan_walks_*`は選択の画面を持つ偽のゲーム（`menu_tests::MenuGame`）を使い、peer_simは台本で選択する。
//! 実時間で走る（1本10秒ほど）ので`#[ignore]`にした。全件の実行（`build.bat`）が`--ignored`で走らせる。
use std::net::{SocketAddr, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

use higanr_core::handshake::{self, Name};
use higanr_core::link;
use higanr_core::wire::{ByeReason, Seat};
use peer_sim::fault::FaultConfig;
use peer_sim::sim::{self, LatStep, SimConfig};

use super::fake::{FRAME_US, FakeGame};
use super::*;
use crate::net_udp;
use crate::spectate_testkit::{Behavior, Seen, attach, expected_selects, fold};

const SID: u32 = 0x5EED_3001;
const SEGS: u32 = 3;
const FRAMES: u32 = 120;
/// peer_simが付いていく検査のマッチの長さ。1回目の選択で2マッチ、メニューへ戻って2回目の選択で2マッチ。
const FOLLOW_LENGTHS: [u32; 4] = [150, 45, 200, 90];

struct Case {
    dll_is_host: bool,
    follow: bool,
    lengths: Vec<u32>,
    segs_per_session: u32,
    sessions: u32,
    /// DLLのディレイの切替の予定（DLLがホストのとき）。
    dll_lat_plan: Vec<(u64, u8)>,
    /// peer_simのディレイの切替の台本（peer_simがホストのとき）と、peer_simが送るパケットの壊し方。
    sim_lat: Vec<LatStep>,
    sim_fault: FaultConfig,
    /// peer_simがDLLの接続コードから接続するかどうか。DLLはiniに秘密の乱数を書かずに開き、OSの乱数と偽のSTUNでコードを作る（`net_udp::prepare_link`）。
    /// peer_simはそのコードからsession・秘密の乱数・候補を取る（peer_simの`--code`と同じ読み方）。
    via_code: bool,
    /// DLLの受信ソケットに接続する観戦者。空なら観戦のホストを設定しない。
    spectators: Vec<Behavior>,
    /// 数字キーでディレイを選ぶ期間 (始め, 終わり, 数字)。空でなければDLLの`Config::delay_pick`をtrueにする。
    /// DLLの使ったフレームの数がこの範囲の間だけCtrl+数字を押し続ける。押下は範囲の始まりの1回になる。
    pick_windows: Vec<(usize, usize, u8)>,
    /// 両者がホストを回線で決めるかどうか。`dll_is_host`の側の上りを速く見せる。role_nonceは逆にするので、nonceで決まればもう片方がホストになる。
    host_pick: bool,
}

/// 上りを速く見せる側と遅く見せる側の値（B/s）。
const FAT_UP: u32 = 10_000_000;
const THIN_UP: u32 = 100_000;

fn lo() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

/// `dll_is_host`ならDLLをホストにする（`host_pick`でなければrole_nonceで決まる）。役とサイドが違うように、ホストは2Pにする。
fn run(case: Case) -> Outcome {
    let dll_is_host = case.dll_is_host;
    let total: u32 = case.lengths.iter().sum();
    let segs = case.lengths.len() as u32;
    let psock = UdpSocket::bind(lo()).expect("loopback に bind できる");
    let paddr = psock.local_addr().unwrap();
    let (mut net, rx) = net_udp::open(lo(), &[paddr]).expect("通信層を開ける");
    assert!(
        net.high_resolution_wait(),
        "高分解能の待機タイマーが作れない"
    );
    let daddr = net.local_addr().unwrap();
    let (dll_nonce, sim_nonce) = if dll_is_host != case.host_pick {
        (0xF000, 0x0001)
    } else {
        (0x0001, 0xF000)
    };
    // 各台が使うのは相手の上りの値。ホストになる側を相手から速く見せる。
    let pick = |peer_is_host: bool| {
        case.host_pick.then_some(higanr_core::host_pick::Setup {
            nat: higanr_core::nat::NatMark::UNKNOWN,
            fake_up: Some(if peer_is_host { FAT_UP } else { THIN_UP }),
        })
    };
    let (dll_pick, sim_pick) = (pick(!dll_is_host), pick(dll_is_host));
    let dll_link = link::Config {
        handshake: handshake::Config {
            session_id: SID,
            role_nonce: dll_nonce,
            latency: 3,
            name: Name::new("dll"),
            host_seat: Seat::P2,
        },
        secret: peer_sim::cli::DEFAULT_SECRET,
        peers: higanr_core::candidate::Candidates::from_addrs(&[paddr]).unwrap(),
        key_seed: higanr_core::seal::KeySeed([0x4B; 32]),
    };
    let (dll_link, sim_peers, sim_secret) = if case.via_code {
        let stun = peer_sim::stun_fake::StunFake::spawn().unwrap();
        let ini = format!(
            "[netplay]\nenable = 1\nbind = 127.0.0.1:0\npeer = {paddr}\nsession = {SID}\ndelay = 3\nhost_seat = 2\nname = dll\nstun = {}\n",
            stun.addr()
        );
        let s = crate::net_config::from_text(&ini).unwrap().unwrap();
        assert_eq!(s.secret, None, "検査の前提: ini に秘密が無い");
        let (lc, note) = net_udp::prepare_link(&s, &mut net, dll_nonce).unwrap();
        assert_eq!(
            lc.handshake, dll_link.handshake,
            "ini の値がセッションへ届いていない"
        );
        assert!(
            note.contains(&format!(
                "見えた自分のアドレス {}",
                higanr_core::log_scrub::hide_addrs(&daddr.to_string())
            )),
            "{note}"
        );
        let text = note.rsplit(": ").next().unwrap_or("");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let code = higanr_core::code::read_initiator(text, now).expect("dll の接続コードが読める");
        assert_eq!(code.session_id, SID);
        assert_eq!(
            code.secret,
            Some(lc.secret),
            "コードの秘密と dll のセッションの秘密が違う"
        );
        assert_ne!(
            lc.secret,
            peer_sim::cli::DEFAULT_SECRET,
            "OS の乱数で引いていない"
        );
        let peers: Vec<SocketAddr> = code.candidates.as_slice().iter().map(|c| c.addr).collect();
        (
            lc,
            peers,
            code.secret.unwrap_or(peer_sim::cli::DEFAULT_SECRET),
        )
    } else {
        (dll_link, vec![daddr], peer_sim::cli::DEFAULT_SECRET)
    };
    assert_eq!(
        sim_peers.first(),
        Some(&daddr),
        "dll の受信ソケットが候補の先頭に無い"
    );

    let scfg = SimConfig {
        peer: daddr,
        extra_peers: sim_peers[1..].to_vec(),
        secret: sim_secret,
        stun: None,
        name: "sim".to_string(),
        session_id: SID,
        role_nonce: sim_nonce,
        latency: 2,
        host_seat: Seat::P2,
        seed: 0x51,
        follow: case.follow,
        word_mask: MATCH_SEND_MASK,
        life: 3,
        poll_ms: 1,
        segs: SEGS,
        frames_per_seg: FRAMES,
        load_ms: if case.follow { 0 } else { 300 },
        lat_script: case.sim_lat.clone(),
        fault: case.sim_fault,
        max_ms: 60_000,
    };
    let mut np = NetPlay::new(
        dll_link,
        Config {
            check: CheckSource::InputDigest,
            wait_budget_us: WAIT_BUDGET_US,
            lat_plan: LatPlan::new(&case.dll_lat_plan).expect("予定"),
            require_net_selection: false,
            delay_pick: !case.pick_windows.is_empty(),
            host_pick: dll_pick,
            ..Config::default()
        },
        &mut net,
    );
    let mut g = FakeGame::new(0xD11, FRAMES, case.segs_per_session, case.sessions);
    g.seg_frames = case.lengths.clone();
    g.menu_before_decide = 30;
    let observers = if case.spectators.is_empty() {
        Vec::new()
    } else {
        attach(&mut np, &rx, daddr, SID, &case.spectators)
    };
    // peer_simは接続できないまま10秒たつと終わるので、観戦者が揃ってから始める。
    let sim_thread = thread::spawn(move || {
        sim::run_opts(
            &scfg,
            psock,
            sim::RunOpts {
                host_pick: sim_pick,
                ..sim::RunOpts::default()
            },
        )
    });

    let t0 = Instant::now();
    let mut next = t0;
    let mut closed = false;
    let mut alloc = 0u64;
    let mut first_choice: Option<u8> = None;
    loop {
        let played = g.recs.len();
        g.digit_held = Some(
            case.pick_windows
                .iter()
                .find(|(s, e, _)| (*s..*e).contains(&played))
                .map_or(0, |w| (1u16 << w.2) | crate::digit_keys::CTRL_BIT),
        );
        g.begin();
        let before = crate::test_alloc::count();
        let a = np.on_input(&mut g, &mut net);
        alloc += crate::test_alloc::count() - before;
        g.after(a, &mut np);
        if first_choice.is_none() {
            first_choice = np.delay_pick().and_then(|p| p.chosen());
        }
        if g.done && !closed {
            np.close(ByeReason::Finished);
            closed = true;
        }
        if sim_thread.is_finished() {
            if closed {
                break;
            }
            panic!(
                "peer_sim が先に終わった: {:?} / dll {:?} {:?} / 受信 {:?} / 送り {:?}",
                sim_thread
                    .join()
                    .map(|r| r.map(|rep| peer_sim::record::summary(&rep))),
                np.phase(),
                np.stats(),
                rx.stop(),
                net.send_counts()
            );
        }
        assert!(
            t0.elapsed() < Duration::from_secs(40),
            "終わらない: {:?} {:?} {:?}",
            np.phase(),
            np.end(),
            np.stats()
        );
        next += Duration::from_micros(FRAME_US);
        if let Some(d) = next.checked_duration_since(Instant::now()) {
            thread::sleep(d);
        }
    }
    let rep = sim_thread
        .join()
        .expect("peer_sim のスレッドがパニックしない")
        .expect("peer_sim が走る");
    let spectated: Vec<(Behavior, Seen)> = observers
        .into_iter()
        .map(|o| {
            if o.behavior == Behavior::Normal {
                o.wait_end(Duration::from_secs(5));
            }
            (o.behavior, o.finish())
        })
        .collect();
    let snapshot = rx.spectate_snapshot();
    let rs = rx.stop();

    let role = match (dll_is_host, case.follow) {
        (true, false) => "dll=host",
        (false, false) => "dll=guest",
        (true, true) => "dll=host 付いていく形",
        (false, true) => "dll=guest 付いていく形",
    };
    assert!(
        matches!(rep.end, sim::End::Finished { peer_bye: true }),
        "{role}: peer_sim {:?}\n{}",
        rep.end,
        peer_sim::record::summary(&rep)
    );
    let theirs: Vec<FrameRec> = rep
        .recs
        .iter()
        .map(|r| FrameRec {
            seg: r.seg,
            frame: r.frame,
            p1: r.p1,
            p2: r.p2,
        })
        .collect();
    assert_eq!(theirs.len(), total as usize, "{role}");
    assert_eq!(g.recs, theirs, "{role}: dll と peer_sim の列が違う");
    let dll_delays: Vec<u8> = g.timings.iter().map(|t| t.delay).collect();
    let sim_delays: Vec<u8> = rep.recs.iter().map(|r| r.delay).collect();
    assert_eq!(dll_delays, sim_delays, "{role}: delay の列が違う");
    let switches = (!case.dll_lat_plan.is_empty() || !case.sim_lat.is_empty())
        .then(|| dll_delays.windows(2).filter(|w| w[0] != w[1]).count());
    if let Some(n) = switches {
        let planned = if dll_is_host {
            case.dll_lat_plan.len()
        } else {
            case.sim_lat.len()
        };
        assert_eq!(n, planned, "{role}: 切り替わった数");
        assert_eq!(np.stats().switches as usize, planned, "{role}");
        assert!(
            rep.lat_results.iter().all(|r| r.result.is_ok()),
            "{role}: {:?}",
            rep.lat_results
        );
    }
    if !case.pick_windows.is_empty() {
        let p = np.delay_pick().expect("選びを持っている");
        assert!(p.is_host(), "{role}");
        let r0 = first_choice.expect("最初の試合の始まりで初めの値が決まっていない");
        eprintln!(
            "{role}: 遅れの量の選び 初めの値 {r0} / RTT {:?} ms / {p:?}",
            np.connected().and_then(|c| c.liveness().rtt_ms())
        );
        assert!((1..=6).contains(&r0), "{role}: 推奨値 {r0}");
        assert_eq!((p.chosen(), p.digits()), (Some(2), 2), "{role}: {p:?}");
        let mut seen = vec![dll_delays[0]];
        for d in &dll_delays {
            if seen.last() != Some(d) {
                seen.push(*d);
            }
        }
        assert_eq!(
            seen.first(),
            Some(&3),
            "{role}: AGREE の 3 で始まらない {seen:?}"
        );
        if r0 != 3 {
            assert_eq!(seen.get(1), Some(&r0), "{role}: 推奨値へ移らない {seen:?}");
        }
        // 推奨値が5だと5を押しても値が変わらず見分けられない。押下の数は上の`digits`で見ている。
        if r0 != 5 {
            assert!(
                seen.contains(&5),
                "{role}: 1 つ目の押下の 5 へ移らない {seen:?}"
            );
        }
        assert_eq!(seen.last(), Some(&2), "{role}: {seen:?}");
    }
    let c = np.connected().expect("繋がった");
    let checks: u32 = case.lengths.iter().map(|&n| n.div_ceil(30)).sum();
    let dll_checks = if case.sim_fault == FaultConfig::default() {
        checks
    } else {
        checks / 2
    };
    assert!(
        c.counts().check_matches >= dll_checks && rep.check_matches >= checks,
        "{role}: CHECK の一致 dll {} / peer_sim {}",
        c.counts().check_matches,
        rep.check_matches
    );
    assert_eq!(g.local_reads, u64::from(total), "{role}: 読んだ回数");
    assert_eq!(np.stats().segs_started, segs);
    if case.follow {
        let rematches = (case.segs_per_session - 1) * case.sessions;
        assert_eq!(
            rep.follow,
            Some(sim::FollowCounts {
                next_seg: rematches,
                peer_selecting: case.sessions - 1,
                ignored: 0
            }),
            "{role}"
        );
        assert_eq!(g.agreed.len(), case.sessions as usize, "{role}: 選択の回数");
    }
    assert!(
        !g.agreed.is_empty() && g.agreed.iter().all(|(_, a)| a.peer.life == 3),
        "{role}: peer_sim の初期ライフが届かない: {:?}",
        g.agreed
    );
    assert!(
        matches!(
            np.end(),
            Some(End::Closed(ByeReason::Finished)) | Some(End::PeerBye(ByeReason::Finished))
        ),
        "{role}: {:?}",
        np.end()
    );
    assert_eq!(alloc, 0, "{role}: on_input が確保した");
    assert_eq!(rs.ring.dropped_full, 0);
    let hello = np.link_hello_sent();
    assert!(
        hello[0] >= 1 && hello[1..].iter().all(|&n| n == 0),
        "{role}: 送った HELLO {hello:?}"
    );
    assert!(u64::from(hello[0]) <= net.send_counts().0, "{role}");
    assert_eq!(np.link_peer_candidates(), [1, 0, 0, 0], "{role}");
    assert_eq!(rs.diag.send_errors, [0; 4], "{role}: 送りの誤り");
    assert!(
        !rs.diag.keep.installed,
        "{role}: loopback で聞き直しを置いた"
    );
    let dll_role = np.connected().expect("繋がった").role();
    assert_eq!(dll_role == Role::Host, dll_is_host, "{role}");
    let pick = np.connected().expect("繋がった").established().pick;
    if case.host_pick {
        assert!(
            pick.active && pick.basis == higanr_core::host_pick::Basis::Uplink,
            "{role}: {pick:?}"
        );
        assert_eq!(
            (pick.own_up, pick.peer_up),
            if dll_is_host {
                (FAT_UP, THIN_UP)
            } else {
                (THIN_UP, FAT_UP)
            },
            "{role}"
        );
    } else {
        assert!(!pick.active, "{role}: {pick:?}");
    }
    for (b, seen) in &spectated {
        if *b == Behavior::Normal {
            assert_normal_observer(role, seen, &mut g, dll_role, &theirs);
        }
    }
    eprintln!(
        "{role}: dll {:?} / 受信 {:?} / 送り {:?} / peer_sim stalls {} max_run {} / 観戦 {:?}",
        np.stats(),
        rs,
        net.send_counts(),
        rep.stalls,
        rep.max_stall_run,
        snapshot.map(|s| s.text())
    );
    Outcome {
        dll_stalls: np.stats().stalls,
        dll_max_stall_run: np.stats().max_stall_run,
        played: g.recs.clone(),
        delays: dll_delays,
        spectated,
        snapshot,
        checks: c.counts().check_matches,
    }
}

struct Outcome {
    /// DLLの側で一致したCHECKの数。
    checks: u32,
    dll_stalls: u64,
    dll_max_stall_run: u32,
    played: Vec<FrameRec>,
    delays: Vec<u8>,
    spectated: Vec<(Behavior, Seen)>,
    snapshot: Option<crate::spectate_host::Snapshot>,
}

/// 普通の観戦者が受けた記録を、DLLとpeer_simの使った列と全行比べる（再戦も含む）。
fn assert_normal_observer(
    role: &str,
    seen: &Seen,
    g: &mut FakeGame,
    dll_role: Role,
    peer_sim: &[FrameRec],
) {
    assert!(seen.joined, "{role}: 観戦者が入れていない");
    assert!(
        seen.recs
            .iter()
            .enumerate()
            .all(|(i, (idx, _))| *idx == i as u32),
        "{role}: 観戦者の通し番号が 0 から連続でない"
    );
    let recs: Vec<Record> = seen.recs.iter().map(|(_, r)| *r).collect();
    let f = fold(&recs);
    assert_eq!(recs.first(), Some(&Record::Seg { seg: 0 }), "{role}");
    assert_eq!(f.ends, vec![ByeReason::Finished], "{role}: 終わり");
    assert_eq!(
        recs.last(),
        Some(&Record::End(ByeReason::Finished)),
        "{role}"
    );
    assert_eq!(
        f.segs,
        (0..f.segs.len() as u16).collect::<Vec<_>>(),
        "{role}: seg の先頭が 1 ずつでない"
    );
    let dll: Vec<(u16, u32, u16, u16)> = g
        .recs
        .iter()
        .map(|r| (r.seg, r.frame, r.p1, r.p2))
        .collect();
    let sim: Vec<(u16, u32, u16, u16)> = peer_sim
        .iter()
        .map(|r| (r.seg, r.frame, r.p1, r.p2))
        .collect();
    assert!(!dll.is_empty());
    assert_eq!(f.frames, dll, "{role}: 観戦者の列と dll の列が違う");
    assert_eq!(f.frames, sim, "{role}: 観戦者の列と peer_sim の列が違う");
    let mut want = Vec::new();
    for (peer_seat, a) in g.agreed.clone() {
        let own_seat = if peer_seat == Seat::P1 {
            Seat::P2
        } else {
            Seat::P1
        };
        let own = g.own_select(own_seat, dll_role);
        want.extend(expected_selects(own_seat, own, &a));
    }
    let got: Vec<Record> = f
        .selects
        .iter()
        .map(|&(seat, sel)| Record::Select { seat, sel })
        .collect();
    assert_eq!(got, want, "{role}: SELECT の記録");
    assert!(!got.is_empty());
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn dll_as_host_plays_against_peer_sim() {
    run(fixed_case(true));
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn dll_as_guest_plays_against_peer_sim() {
    run(fixed_case(false));
}

/// DLLがOSの乱数で作った接続コード（秘密の乱数・session・STUNで見えた自分のアドレス）からpeer_simが接続できる。
#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn dll_initiates_with_an_os_secret_and_peer_sim_joins_by_its_code() {
    run(Case {
        via_code: true,
        ..fixed_case(true)
    });
}

/// 相手が15秒遅れて起動しても接続する。DLLの接続の手順は10秒で時間切れになるので、作り直して待ち続けることを見る。
/// peer_simのポートは起動するまで閉じておく。閉じたポートへ送るとICMPのport unreachableが`WSAECONNRESET`で返る。それで受信スレッドが止まらないことも見る。
/// 逆にDLLが遅れる場合は、peer_simに作り直しの処理がないので見ていない。
#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn peer_sim_waking_15_seconds_late_still_connects() {
    const LATE: Duration = Duration::from_secs(15);
    const FRAMES_LATE: u32 = 120;
    let paddr = UdpSocket::bind(lo())
        .expect("loopback に bind できる")
        .local_addr()
        .unwrap();
    let (mut net, rx) = net_udp::open(lo(), &[paddr]).expect("通信層を開ける");
    let daddr = net.local_addr().unwrap();
    let scfg = SimConfig {
        peer: daddr,
        extra_peers: vec![],
        secret: peer_sim::cli::DEFAULT_SECRET,
        stun: None,
        name: "sim".to_string(),
        session_id: SID,
        role_nonce: 0x0001,
        latency: 2,
        host_seat: Seat::P2,
        seed: 0x51,
        follow: false,
        word_mask: MATCH_SEND_MASK,
        life: 3,
        poll_ms: 1,
        segs: 1,
        frames_per_seg: FRAMES_LATE,
        load_ms: 300,
        lat_script: vec![],
        fault: FaultConfig::default(),
        max_ms: 60_000,
    };
    let sim_thread = thread::spawn(move || {
        thread::sleep(LATE);
        let psock = UdpSocket::bind(paddr).expect("同じ番号で開き直せる");
        sim::run(&scfg, psock)
    });
    let mut np = NetPlay::new(
        link::Config {
            handshake: handshake::Config {
                session_id: SID,
                role_nonce: 0xF000,
                latency: 2,
                name: Name::new("dll"),
                host_seat: Seat::P2,
            },
            secret: peer_sim::cli::DEFAULT_SECRET,
            peers: higanr_core::candidate::Candidates::from_addrs(&[paddr]).unwrap(),
            key_seed: higanr_core::seal::KeySeed([0x4B; 32]),
        },
        Config {
            check: CheckSource::InputDigest,
            wait_budget_us: WAIT_BUDGET_US,
            ..Config::default()
        },
        &mut net,
    );
    let mut g = FakeGame::new(0xD15, FRAMES_LATE, 1, 1);
    g.menu_before_decide = 30;
    let t0 = Instant::now();
    let mut next = t0;
    let mut closed = false;
    let mut connected_after: Option<Duration> = None;
    loop {
        g.do_frame(&mut np, &mut net);
        if connected_after.is_none() && np.connected().is_some() {
            connected_after = Some(t0.elapsed());
        }
        if g.done && !closed {
            np.close(ByeReason::Finished);
            closed = true;
        }
        if closed && sim_thread.is_finished() {
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "終わらない: {:?} {:?} {:?}",
            np.phase(),
            np.end(),
            np.stats()
        );
        next += Duration::from_micros(FRAME_US);
        if let Some(d) = next.checked_duration_since(Instant::now()) {
            thread::sleep(d);
        }
    }
    let rep = sim_thread
        .join()
        .expect("peer_sim のスレッドがパニックしない")
        .expect("peer_sim が走る");
    let rs = rx.stop();
    let summary = peer_sim::record::summary(&rep);
    assert!(
        matches!(rep.end, sim::End::Finished { peer_bye: true }),
        "peer_sim {:?}\n{summary}",
        rep.end
    );
    let at = connected_after.expect("繋がった");
    assert!(
        at >= LATE && at < LATE + Duration::from_secs(2),
        "繋がった時刻 {at:?}"
    );
    let st = np.stats();
    assert_eq!(st.hs_restarts, 1, "{st:?}");
    assert_eq!(
        st.hs_restart_last,
        Some((
            handshake::FailReason::NothingReceived,
            handshake::Restart::Fresh
        ))
    );
    let theirs: Vec<FrameRec> = rep
        .recs
        .iter()
        .map(|r| FrameRec {
            seg: r.seg,
            frame: r.frame,
            p1: r.p1,
            p2: r.p2,
        })
        .collect();
    assert_eq!(g.recs.len(), FRAMES_LATE as usize);
    assert_eq!(g.recs, theirs, "dll と peer_sim の列が違う\n{summary}");
    eprintln!("M2-5 遅れて起きる相手: {at:?} で繋がった / dll {st:?} / 受信 {rs:?}");
}

fn fixed_case(dll_is_host: bool) -> Case {
    Case {
        dll_is_host,
        follow: false,
        lengths: vec![FRAMES; SEGS as usize],
        segs_per_session: SEGS,
        sessions: 1,
        dll_lat_plan: vec![],
        sim_lat: vec![],
        sim_fault: FaultConfig::default(),
        via_code: false,
        spectators: vec![],
        pick_windows: vec![],
        host_pick: false,
    }
}

fn follow_case(dll_is_host: bool) -> Case {
    Case {
        dll_is_host,
        follow: true,
        lengths: FOLLOW_LENGTHS.to_vec(),
        segs_per_session: 2,
        sessions: 2,
        dll_lat_plan: vec![],
        sim_lat: vec![],
        sim_fault: FaultConfig::default(),
        via_code: false,
        spectators: vec![],
        pick_windows: vec![],
        host_pick: false,
    }
}

/// role_nonceではpeer_simがホストになる組み合わせでも、DLLの上りを速く見せるとDLLがホストになる。
#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn the_side_shown_fatter_hosts_against_peer_sim() {
    run(Case {
        host_pick: true,
        ..fixed_case(true)
    });
}

/// role_nonceではDLLがホストになる組み合わせでも、peer_simの上りを速く見せるとpeer_simがホストになる。
#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn peer_sim_shown_fatter_hosts_against_the_dll() {
    run(Case {
        host_pick: true,
        ..fixed_case(false)
    });
}

/// ホストのDLLがdelay方式の試合中にCtrl+数字でディレイを変えても、使ったディレイの列と入力の列がゲストのpeer_simと一致する。
/// 送信はseedを固定した乱れで失わせたり遅らせたりする。押すのは1マッチ目のフレーム60〜71（5）と3マッチ目の25〜32（2）（マッチの長さは`FOLLOW_LENGTHS`）。
#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn peer_sim_follows_the_dll_host_digit_keys() {
    run(Case {
        pick_windows: vec![(60, 72, 5), (220, 228, 2)],
        sim_fault: FaultConfig {
            seed: 0x10_02,
            drop_pct: 5,
            delay_pct: 5,
            dup_pct: 5,
            delay_max_ms: 20,
            ..FaultConfig::default()
        },
        ..follow_case(true)
    });
}

/// ホストのDLLが予定どおりにディレイを切り替えても（増やす・減らす・次のマッチで増やす）、使ったディレイの列と入力の列がpeer_simと一致する。
/// 送信が乱れても止まらない。切替はマッチの終わりから離してある。
#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn peer_sim_follows_dll_host_latency_switches_under_seeded_losses() {
    run(Case {
        dll_lat_plan: vec![(60, 5), (170, 1), (260, 4)],
        sim_fault: FaultConfig {
            seed: 0x4D24,
            drop_pct: 10,
            delay_pct: 10,
            dup_pct: 5,
            delay_max_ms: 30,
            ..FaultConfig::default()
        },
        ..follow_case(true)
    });
}

/// ホストのpeer_simが台本どおりにディレイを切り替えても、使ったディレイの列と入力の列がDLLと一致する。13通ごとに3通続けて失わせても止まらない。
#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn dll_guest_follows_peer_sim_host_latency_switches_under_fixed_losses() {
    run(Case {
        sim_lat: vec![
            LatStep {
                seg: 0,
                frame: 40,
                delay: 6,
            },
            LatStep {
                seg: 0,
                frame: 100,
                delay: 2,
            },
            LatStep {
                seg: 2,
                frame: 30,
                delay: 5,
            },
        ],
        sim_fault: FaultConfig {
            drop_every: 13,
            drop_run: 3,
            ..FaultConfig::default()
        },
        ..follow_case(false)
    });
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn peer_sim_follows_dll_as_host_through_rematch_and_menu() {
    run(follow_case(true));
}

#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn peer_sim_follows_dll_as_guest_through_rematch_and_menu() {
    run(follow_case(false));
}

/// DLLがホスト（2P）のとき、2人の観戦者が受けた記録がDLLとpeer_simの使った列と全行一致する。再戦と、メニューへ戻った後の選択も通す。
/// マッチの始まり・SELECT・終わりが欠けたり順番が変わったりしない。観戦のパケットが対戦のセッションへ渡ることもない。
#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn spectators_of_the_dll_host_see_the_same_match_as_the_dll_and_peer_sim() {
    let out = run(Case {
        spectators: vec![Behavior::Normal, Behavior::Normal],
        ..follow_case(true)
    });
    assert_eq!(out.spectated.len(), 2);
    let snap = out.snapshot.expect("観戦の集計");
    assert_eq!(snap.host.joined, 2, "{snap:?}");
    assert_eq!((snap.ring.gaps, snap.ring.dropped_full), (0, 0), "{snap:?}");
}

/// DLLがゲスト（1P）のときも観戦者の記録が一致する。ゲストのSTEPの経路でも記録を積み、サイドを取り違えないことを見る。
#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn spectators_of_the_dll_guest_see_the_same_match_as_the_dll_and_peer_sim() {
    run(Case {
        spectators: vec![Behavior::Normal],
        ..follow_case(false)
    });
}

/// 観戦者がいても対戦する側が遅くならない。観戦者が黙る・ACKを返さない・途中で消えるときも、DLLの使った列とディレイの列は観戦者なしと同じで、stallも増えない。
/// 観戦者なし・4人（普通・ACKなし・黙る・40記録で消える）・上限の10人（全員普通）で走らせて比べる。
/// 普通の観戦者は、ほかの観戦者がどうでも全部の記録を受ける（`run`の中の`assert_normal_observer`）。黙った観戦者へは再送する。
#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn spectators_do_not_change_the_dll_or_its_stalls() {
    let four = [
        Behavior::Normal,
        Behavior::NoAck,
        Behavior::Silent,
        Behavior::Vanish(40),
    ];
    let full = [Behavior::Normal; FULL_HOUSE];
    let [base, four, full] = interleaved_runs([&[], &four, &full]);
    assert_same_as_without_spectators("4 人", &base, &four);
    assert_same_as_without_spectators("10 人", &base, &full);
    for spec in &full {
        let snap = spec.snapshot.as_ref().expect("観戦の集計");
        assert_eq!(snap.host.joined, FULL_HOUSE as u64);
        assert_eq!(snap.host.refused_full, 0, "{snap:?}");
        assert_eq!((snap.ring.gaps, snap.ring.dropped_full), (0, 0), "{snap:?}");
    }
    for spec in four {
        for (b, seen) in &spec.spectated {
            match b {
                Behavior::Normal => {}
                // 送信のウィンドウちょうどで止まることは`spectate_host::tests`で見ている。
                // この検査のマッチはウィンドウより短い。長くしても、ウィンドウ分の記録が積まれる前に黙った観戦者として外される（`SILENT_MS`）。
                Behavior::NoAck => {
                    assert!(!seen.recs.is_empty(), "ACK を返さない観戦者が何も受けない")
                }
                Behavior::Silent => assert_eq!(seen.datagrams, 0),
                Behavior::Vanish(n) => assert!(seen.recs.len() >= *n),
            }
        }
        let snap = spec.snapshot.expect("観戦の集計");
        assert!(snap.host.resends > 0, "{snap:?}");
        assert_eq!(snap.host.joined, 4, "{snap:?}");
    }
}

/// 観戦者の上限（`MAX_SPECTATORS`）と同じ人数。上限が下がると全員は入れなくなって検査が失敗する。
const FULL_HOUSE: usize = 10;

/// 再戦と次の選択を通しても、上限の10人全員の記録が対戦する側と全行一致する。
#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn ten_spectators_see_the_same_match_through_a_rematch_and_the_menu() {
    let full = run(Case {
        spectators: vec![Behavior::Normal; FULL_HOUSE],
        ..follow_case(true)
    });
    assert_eq!(full.spectated.len(), FULL_HOUSE);
}

/// 観戦者の組み合わせ`sets`を順に走らせるのを3回繰り返す。PCの負荷の波がどの組み合わせにも同じように当たるように、組み合わせごとにまとめて走らせない。
fn interleaved_runs<const N: usize>(sets: [&[Behavior]; N]) -> [Vec<Outcome>; N] {
    let mut out = [const { Vec::new() }; N];
    for _ in 0..3 {
        for (runs, spectators) in out.iter_mut().zip(sets) {
            runs.push(run(Case {
                spectators: spectators.to_vec(),
                ..fixed_case(true)
            }));
        }
    }
    out
}

/// DLLの使った列とディレイの列が観戦者なしの実行`base`と同じで、stallも増えていないことを見る。
fn assert_same_as_without_spectators(label: &str, base: &[Outcome], with: &[Outcome]) {
    for o in base.iter().chain(with) {
        assert_eq!(o.played, base[0].played, "dll の使った列が観戦者で変わった");
        assert_eq!(o.delays, base[0].delays, "delay の列が観戦者で変わった");
    }
    let checks: Vec<u32> = base.iter().chain(with).map(|o| o.checks).collect();
    eprintln!("観戦者 {label}: CHECK の一致（dll 側。観戦者なし 3 走行・あり 3 走行）: {checks:?}");
    let stalls = |v: &[Outcome]| {
        v.iter()
            .map(|o| (o.dll_stalls, u64::from(o.dll_max_stall_run)))
            .collect::<Vec<_>>()
    };
    assert_no_added_stalls(&stalls(base), &stalls(with));
}

/// stallの（回数, 最長の連続）を中央値で比べる。
/// PCの負荷で増えるのは一部の実行だけで、観戦者を待つ不具合なら全部の実行で増えると想定している。
/// そのため、ときどきしか増えない不具合は見つけられない。
pub(super) fn assert_no_added_stalls(base: &[(u64, u64)], with: &[(u64, u64)]) {
    let median = |v: &[(u64, u64)], f: fn(&(u64, u64)) -> u64| {
        let mut x: Vec<u64> = v.iter().map(f).collect();
        x.sort_unstable();
        x[x.len() / 2]
    };
    eprintln!("stall（回数, 最長の連続）: 観戦者なし {base:?} / 観戦者あり {with:?}");
    let (bm, br) = (median(base, |s| s.0), median(base, |s| s.1));
    let (wm, wr) = (median(with, |s| s.0), median(with, |s| s.1));
    assert!(
        wm <= bm + STALL_JITTER && wr <= br + STALL_JITTER,
        "観戦者ありで stall が増えた（中央値）: {wm} 回（最長 {wr}）> {bm} 回（最長 {br}）+ {STALL_JITTER}"
    );
}

#[test]
fn stalls_are_compared_by_the_median_of_the_runs() {
    let base = [(24, 15); 3];
    let judge = |with: [(u64, u64); 3]| {
        std::panic::catch_unwind(|| assert_no_added_stalls(&base, &with)).is_ok()
    };
    assert!(
        judge([(24, 15), (128, 40), (36, 27)]),
        "跳ねた1走行で落ちた"
    );
    assert!(!judge([(37, 15), (24, 15), (40, 15)]), "回数が増えた");
    assert!(!judge([(24, 28), (24, 15), (24, 28)]), "最長の連続が伸びた");
}

/// stallの回数の揺らぎとして許す幅。観戦者の有無によらず、実行ごとに最大11回の差が出る（実測）。
/// 観戦者をゲームのスレッドが待つ不具合ならフレームごとにstallが出て数百回増えるので、12でも見分けられる。
const STALL_JITTER: u64 = 12;

/// 選択の画面を持つ偽のゲーム（DLLがホスト・1P）と、台本で選択するpeer_sim（ゲスト・2P）が2回選択して対戦する。次が両者で一致することを見る:
/// - 画面を移る押下の列。ゲストの要求（キャラの決定・マップ −2）も含む
/// - 止める地点でマップ −2を置き換えた結果
/// - マッチから戻った2回目の選択（キャラ選択から始まる）
/// - 2人が同じキャラを選んだときの色
/// - 使った入力の列
#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn peer_sim_menu_plan_walks_the_selection_with_the_dll() {
    menu_plan_walk(false);
}

/// 上の検査を観戦者付きで走らせる。観戦者が受けた押下・入力ワード・選択のtickの数・SELECTがDLLの値と全部一致する。
#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn a_spectator_sees_the_selection_presses_and_match_of_the_menu_plan_walk() {
    menu_plan_walk(true);
}

fn menu_plan_walk(spectate: bool) {
    use super::menu_tests::{CHARA_TABLE, MenuGame, act};
    use higanr_core::input_model::keys::{RIGHT, UP, Z};
    use higanr_core::menu_model::chara_value;
    use higanr_core::wire::{Step, StepKind};

    let psock = UdpSocket::bind(lo()).expect("loopback に bind できる");
    let paddr = psock.local_addr().unwrap();
    let (mut net, rx) = net_udp::open(lo(), &[paddr]).expect("通信層を開ける");
    let daddr = net.local_addr().unwrap();
    let plan = peer_sim::menu_plan::parse(concat!(
        "screen=8 wait=40 word=RIGHT\n",
        "screen=8 wait=60 press=decide cursor=4\n",
        "screen=16 wait=20 press=decide value=15\n",
        "screen=8 wait=40 press=decide cursor=2\n",
    ))
    .expect("台本が読める");
    let scfg = SimConfig {
        peer: daddr,
        extra_peers: vec![],
        secret: peer_sim::cli::DEFAULT_SECRET,
        stun: None,
        name: "sim".to_string(),
        session_id: SID,
        role_nonce: 0x0001,
        latency: 2,
        host_seat: Seat::P1,
        seed: 0x51,
        follow: true,
        word_mask: MATCH_SEND_MASK,
        life: 3,
        poll_ms: 1,
        segs: 1,
        frames_per_seg: 1,
        load_ms: 0,
        lat_script: vec![],
        fault: FaultConfig::default(),
        max_ms: 60_000,
    };
    let mut np = NetPlay::new(
        link::Config {
            handshake: handshake::Config {
                session_id: SID,
                role_nonce: 0xF000,
                latency: 2,
                name: Name::new("dll"),
                host_seat: Seat::P1,
            },
            secret: peer_sim::cli::DEFAULT_SECRET,
            peers: higanr_core::candidate::Candidates::from_addrs(&[paddr]).unwrap(),
            key_seed: higanr_core::seal::KeySeed([0x4B; 32]),
        },
        Config {
            check: CheckSource::InputDigest,
            wait_budget_us: WAIT_BUDGET_US,
            ..Config::default()
        },
        &mut net,
    );
    let plan_a = vec![
        act(0, 6, 30, Z, 1),
        act(0, 7, 12, Z, 1),
        act(0, 8, 12, RIGHT, 1),
        act(0, 8, 3, Z, 1),
        act(1, 8, 9, Z, 1),
        act(1, 16, 12, UP, 1),
        act(1, 16, 3, Z, 1),
    ];
    let mut g = MenuGame::new(0, plan_a, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]);
    g.max_matches = 2;
    g.match_frames = 90;
    let observers = if spectate {
        attach(&mut np, &rx, daddr, SID, &[Behavior::Normal])
    } else {
        Vec::new()
    };
    // peer_simは接続できないまま10秒たつと終わるので、観戦者が揃ってから始める。
    let sim_thread = thread::spawn(move || sim::run_with_menu(&scfg, psock, Some(&plan)));

    let t0 = Instant::now();
    let mut next = t0;
    let mut closed = false;
    loop {
        g.tick(&mut np, &mut net);
        if !closed && g.matches >= 2 && g.cur == 1 && g.screen == 8 && g.plan_done() {
            np.close(ByeReason::Finished);
            closed = true;
        }
        if sim_thread.is_finished() {
            if closed {
                break;
            }
            panic!(
                "peer_sim が先に終わった: {:?} / dll {:?} {:?} / 画面 {:?}",
                sim_thread
                    .join()
                    .map(|r| r.map(|rep| peer_sim::record::summary(&rep))),
                np.phase(),
                np.stats(),
                g.screens
            );
        }
        assert!(
            t0.elapsed() < Duration::from_secs(40),
            "終わらない: {:?} {:?} {:?} 画面 {:?}",
            np.phase(),
            np.end(),
            np.stats(),
            g.screens
        );
        next += Duration::from_micros(FRAME_US);
        if let Some(d) = next.checked_duration_since(Instant::now()) {
            thread::sleep(d);
        }
    }
    let rep = sim_thread
        .join()
        .expect("peer_sim のスレッドがパニックしない")
        .expect("peer_sim が走る");
    let spectated: Vec<Seen> = observers
        .into_iter()
        .map(|o| {
            o.wait_end(Duration::from_secs(5));
            o.finish()
        })
        .collect();
    let rs = rx.stop();
    let summary = peer_sim::record::summary(&rep);
    assert!(
        matches!(rep.end, sim::End::Finished { peer_bye: true }),
        "peer_sim {:?}\n{summary}",
        rep.end
    );
    let st = |step: u16, kind: StepKind, value: u8, screen: u8| Step {
        step,
        kind,
        value,
        screen,
    };
    let d = StepKind::Decide;
    let al = StepKind::Align;
    // キャラ選択（8）では合わせを出さない。相手のサイドのカーソルはMENUで届いた位置に書く。
    let expected = vec![
        st(0, al, 1, 7),
        st(1, d, 1, 7),
        st(2, d, chara_value(0, false, 4), 8),
        st(3, d, chara_value(1, false, 4), 8),
        st(4, al, 14, 16),
        st(5, d, 15, 16),
        st(6, d, chara_value(0, false, 4), 8),
        st(7, d, chara_value(1, false, 2), 8),
        st(8, al, 14, 16),
        st(9, d, 13, 16),
    ];
    let dll_steps: Vec<Step> = np.step_log().iter().map(|r| r.step).collect();
    assert_eq!(dll_steps, expected, "dll の入った押下\n{summary}");
    assert_eq!(rep.presses, expected, "peer_sim の入った押下\n{summary}");
    assert_eq!(g.ignored_presses, 0, "偽のゲームが読まなかった押下");
    assert_eq!(g.agreed.len(), 2, "{summary}");
    let (a0, a1) = (g.agreed[0], g.agreed[1]);
    assert_eq!((a0.difficulty, a0.map), (1, 10));
    assert_eq!(
        (a0.peer.chara, a0.peer.color, a0.peer.life),
        (CHARA_TABLE[4], 1, 3)
    );
    assert_eq!(g.decided_chars[0], [CHARA_TABLE[4], CHARA_TABLE[4]]);
    assert_eq!((a1.difficulty, a1.map), (1, 13));
    assert_eq!((a1.peer.chara, a1.peer.color), (CHARA_TABLE[2], 0));
    assert_eq!(g.decided_maps, vec![-2, 13], "ゲームが決めたマップ");
    let last = rep.agreed.expect("peer_sim の揃った値");
    assert_eq!(
        (last.map, last.difficulty, last.peer.chara),
        (13, 1, CHARA_TABLE[4]),
        "{summary}"
    );
    let model = rep
        .menu
        .as_ref()
        .and_then(|m| m.model)
        .expect("peer_sim の模型");
    assert_eq!(
        (model.screen(), model.decided(0), model.decided(1)),
        (8, None, None),
        "{summary}"
    );
    assert_eq!(
        rep.follow,
        Some(sim::FollowCounts {
            next_seg: 0,
            peer_selecting: 2,
            ignored: 0
        }),
        "{summary}"
    );
    let theirs: Vec<(u16, u32, u16, u16)> = rep
        .recs
        .iter()
        .map(|r| (r.seg, r.frame, r.p1, r.p2))
        .collect();
    assert_eq!(g.played, theirs, "dll と peer_sim の試合の列");
    assert_eq!(g.played.len(), 2 * 90);
    assert_eq!(g.on_input_allocs, 0, "on_input が確保した");
    assert_eq!(rs.ring.dropped_full, 0);
    for seen in &spectated {
        let recs: Vec<Record> = seen.recs.iter().map(|(_, r)| *r).collect();
        let f = fold(&recs);
        assert!(
            seen.recs
                .iter()
                .enumerate()
                .all(|(k, (idx, _))| *idx == k as u32),
            "観戦者の通し番号が連続でない"
        );
        assert_eq!(f.steps, expected, "観戦者の押下の列");
        assert_eq!(f.frames, g.played, "観戦者の試合の列");
        assert_eq!(
            f.menus.len() as u64,
            np.stats().menu_frames,
            "選択の tick の数"
        );
        assert_eq!(f.segs, vec![0, 1, 2], "seg の先頭");
        assert_eq!(f.ends, vec![ByeReason::Finished]);
        for (k, r) in recs.iter().enumerate() {
            if matches!(r, Record::Step(_)) {
                assert!(
                    matches!(recs.get(k + 1), Some(Record::Menu { .. })),
                    "Step の次が Menu でない"
                );
            }
        }
        assert_eq!(f.selects.len(), 4);
        for (pair, a) in f.selects.chunks(2).zip(&g.agreed) {
            assert_eq!((pair[0].0, pair[1].0), (Seat::P1, Seat::P2));
            for (_, s) in pair {
                assert_eq!((s.map, s.difficulty), (a.map, a.difficulty));
                assert_eq!(s.rng_seed, a.rng_seed);
            }
            assert_eq!(
                (pair[1].1.chara, pair[1].1.color, pair[1].1.life),
                (a.peer.chara, a.peer.color, a.peer.life)
            );
        }
        let (own, agreed) = np.selects();
        let n = f.selects.len();
        let last: Vec<Record> = f.selects[n - 2..]
            .iter()
            .map(|&(seat, sel)| Record::Select { seat, sel })
            .collect();
        assert_eq!(
            last,
            expected_selects(Seat::P1, own.unwrap(), &agreed.unwrap()),
            "最後の SELECT"
        );
    }
    eprintln!(
        "M2-3 loopback: dll {:?} / peer_sim の押下 {} 個",
        np.stats(),
        rep.presses.len()
    );
}

/// DLLがゲスト（1P）でpeer_simがホスト（2P）のとき、DLLの押下（難易度・キャラ・マップ）が要求としてホストに届いて入る。
/// 入った押下の列・揃った値・入力の列が両者で一致する。
/// マップには具体的な値だけを使う。peer_simのホストはゲストの選んだ −2を置き換えないため。
#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn the_dll_as_guest_walks_the_selection_with_a_host_peer_sim() {
    use super::menu_tests::{MenuGame, act};
    use higanr_core::input_model::keys::{RIGHT, UP, Z};
    use higanr_core::wire::Step;

    let psock = UdpSocket::bind(lo()).expect("loopback に bind できる");
    let paddr = psock.local_addr().unwrap();
    let (mut net, rx) = net_udp::open(lo(), &[paddr]).expect("通信層を開ける");
    let daddr = net.local_addr().unwrap();
    let plan = peer_sim::menu_plan::parse(concat!(
        "screen=8 wait=40 word=RIGHT\n",
        "screen=8 wait=60 press=decide cursor=4\n",
        "screen=16 wait=20 press=decide value=12\n",
        "screen=8 wait=40 press=decide cursor=2\n",
    ))
    .expect("台本が読める");
    let scfg = SimConfig {
        peer: daddr,
        extra_peers: vec![],
        secret: peer_sim::cli::DEFAULT_SECRET,
        stun: None,
        name: "sim".to_string(),
        session_id: SID,
        role_nonce: 0xF000,
        latency: 2,
        host_seat: Seat::P2,
        seed: 0x51,
        follow: true,
        word_mask: MATCH_SEND_MASK,
        life: 3,
        poll_ms: 1,
        segs: 1,
        frames_per_seg: 1,
        load_ms: 0,
        lat_script: vec![],
        fault: FaultConfig::default(),
        max_ms: 60_000,
    };
    let sim_thread = thread::spawn(move || sim::run_with_menu(&scfg, psock, Some(&plan)));
    let mut np = NetPlay::new(
        link::Config {
            handshake: handshake::Config {
                session_id: SID,
                role_nonce: 0x0001,
                latency: 2,
                name: Name::new("dll"),
                host_seat: Seat::P1,
            },
            secret: peer_sim::cli::DEFAULT_SECRET,
            peers: higanr_core::candidate::Candidates::from_addrs(&[paddr]).unwrap(),
            key_seed: higanr_core::seal::KeySeed([0x4B; 32]),
        },
        Config {
            check: CheckSource::InputDigest,
            wait_budget_us: WAIT_BUDGET_US,
            ..Config::default()
        },
        &mut net,
    );
    let plan_a = vec![
        act(0, 6, 30, Z, 1),
        act(0, 7, 12, Z, 1),
        act(0, 8, 12, RIGHT, 1),
        act(0, 8, 3, Z, 1),
        act(1, 8, 9, Z, 1),
        act(1, 16, 12, UP, 1),
        act(1, 16, 3, Z, 1),
    ];
    let mut g = MenuGame::new(0, plan_a, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]);
    g.max_matches = 2;
    g.match_frames = 90;
    let t0 = Instant::now();
    let mut next = t0;
    let mut closed = false;
    loop {
        g.tick(&mut np, &mut net);
        if !closed && g.matches >= 2 && g.cur == 1 && g.screen == 8 && g.plan_done() {
            np.close(ByeReason::Finished);
            closed = true;
        }
        if closed && sim_thread.is_finished() {
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(40),
            "終わらない: {:?} {:?} {:?} 画面 {:?}",
            np.phase(),
            np.end(),
            np.stats(),
            g.screens
        );
        next += Duration::from_micros(FRAME_US);
        if let Some(d) = next.checked_duration_since(Instant::now()) {
            thread::sleep(d);
        }
    }
    let rep = sim_thread
        .join()
        .expect("peer_sim のスレッドがパニックしない")
        .expect("peer_sim が走る");
    let rs = rx.stop();
    let summary = peer_sim::record::summary(&rep);
    assert!(
        matches!(rep.end, sim::End::Finished { peer_bye: true }),
        "peer_sim {:?}\n{summary}",
        rep.end
    );
    assert_eq!(np.connected().map(|c| c.role()), Some(Role::Guest));
    let dll_steps: Vec<Step> = np.step_log().iter().map(|r| r.step).collect();
    assert_eq!(dll_steps, rep.presses, "両者の入った押下\n{summary}");
    let real = dll_steps
        .iter()
        .filter(|s| s.kind != StepKind::Align)
        .count();
    // 合わせは難易度とマップの画面に入るたびに出る（全部で3回）。キャラ選択では出ない。
    assert_eq!((real, dll_steps.len() - real), (7, 3), "{dll_steps:?}");
    assert_eq!(
        np.step_log().iter().filter(|r| r.own).count(),
        4,
        "{dll_steps:?}"
    );
    assert_eq!(g.agreed.len(), 2, "{summary}");
    assert_eq!((g.agreed[0].map, g.agreed[1].map), (12, 13), "{summary}");
    assert_eq!(g.decided_maps, vec![12, 13], "ゲームが決めたマップ");
    let theirs: Vec<(u16, u32, u16, u16)> = rep
        .recs
        .iter()
        .map(|r| (r.seg, r.frame, r.p1, r.p2))
        .collect();
    assert_eq!(g.played, theirs, "dll と peer_sim の試合の列");
    assert_eq!(g.played.len(), 2 * 90);
    assert_eq!(g.on_input_allocs, 0, "on_input が確保した");
    assert_eq!(rs.ring.dropped_full, 0);
}

fn wait_until(at: Instant) {
    while let Some(d) = at.checked_duration_since(Instant::now()) {
        if d > Duration::from_millis(2) {
            thread::sleep(d - Duration::from_millis(1));
        } else {
            std::hint::spin_loop();
        }
    }
}

struct HeadRun {
    recs: Vec<FrameRec>,
    timings: Vec<FrameTiming>,
    stats: Stats,
}

/// DLLが相手の入力ワードを待つ予算と、フレームの始まりで待つ上限（µs）。
/// 本物の値（1フレーム）だと、PCの負荷で1回遅れただけで描画だけのフレームが出る。すると2台のずれ方が変わって、待ちの起きない形になってしまう。
const HEAD_RUN_BUDGET_US: u32 = 200_000;

fn two_dll_run(head_wait: bool, phase_us: u64, frames: u32) -> [HeadRun; 2] {
    let (s1, s2) = (
        UdpSocket::bind(lo()).unwrap(),
        UdpSocket::bind(lo()).unwrap(),
    );
    let (pa, pb) = (s1.local_addr().unwrap(), s2.local_addr().unwrap());
    drop((s1, s2));
    // 2台のフレームは同じ基準の時刻から数える。スレッドを作る時間や通信層を開く時間が2台のずれに混ざらないようにする。
    let base = Instant::now() + Duration::from_millis(200);
    let spawn = |me: SocketAddr, peer: SocketAddr, nonce: u64, start_us: u64, seed: u64| {
        thread::spawn(move || {
            let (mut net, rx) = net_udp::open(me, &[peer]).expect("通信層を開ける");
            let lc = link::Config {
                handshake: handshake::Config {
                    session_id: SID,
                    role_nonce: nonce,
                    latency: 1,
                    name: Name::new("d"),
                    host_seat: Seat::P2,
                },
                secret: peer_sim::cli::DEFAULT_SECRET,
                peers: higanr_core::candidate::Candidates::from_addrs(&[peer]).unwrap(),
                key_seed: higanr_core::seal::KeySeed([0x4B; 32]),
            };
            let mut np = NetPlay::new(
                lc,
                Config {
                    check: CheckSource::InputDigest,
                    wait_budget_us: HEAD_RUN_BUDGET_US,
                    head_wait_cap_us: if head_wait { HEAD_RUN_BUDGET_US } else { 0 },
                    ..Config::default()
                },
                &mut net,
            );
            let mut g = FakeGame::new(seed, frames, 1, 1);
            g.menu_before_decide = 30;
            let t0 = base + Duration::from_micros(start_us);
            wait_until(t0);
            let mut next = t0;
            let (mut closed, mut after_end) = (false, 0u32);
            loop {
                np.head_wait(&mut net);
                g.begin();
                let a = np.on_input(&mut g, &mut net);
                g.after(a, &mut np);
                if g.done && !closed {
                    np.close(ByeReason::Finished);
                    closed = true;
                }
                if np.phase() == Phase::Ended {
                    after_end += 1;
                    if after_end > 40 {
                        break;
                    }
                }
                assert!(
                    t0.elapsed() < Duration::from_secs(40),
                    "終わらない: {:?} {:?} {:?}",
                    np.phase(),
                    np.end(),
                    np.stats()
                );
                next += Duration::from_micros(FRAME_US);
                wait_until(next);
            }
            rx.stop();
            HeadRun {
                recs: g.recs.clone(),
                timings: g.timings.clone(),
                stats: np.stats(),
            }
        })
    };
    let a = spawn(pa, pb, 0xF000, 0, 0xA);
    let b = spawn(pb, pa, 0x0001, phase_us, 0xB);
    [
        a.join().expect("A のスレッドがパニックしない"),
        b.join().expect("B のスレッドがパニックしない"),
    ]
}

/// 2つのDLLを本物のUDPで対戦させ、フレームの始まりで待つ設定（`head_wait`）の有無を比べる。
/// - 使った入力の列は変わらず、両者で一致する
/// - 先に進んでいる側の待ちが入力の後からフレームの始まりへ移る
/// - 待たなくてよい側は始まりでも待たない
///
/// Bのフレームの始まりをAより1フレームと8 ms遅らせ、ディレイを1にする。これで片方が毎フレーム8 ms前後待つ。
/// 待つのがAかBかは選択の同期で決まるので、`head_wait`なしの実行で待った側を調べて使う。
#[test]
#[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
fn head_wait_moves_the_leading_dlls_wait_before_its_input_over_real_udp() {
    const F: u32 = 120;
    let phase_us = FRAME_US + 8_000;
    let off = two_dll_run(false, phase_us, F);
    let on = two_dll_run(true, phase_us, F);
    for r in off.iter().chain(on.iter()) {
        assert_eq!(r.recs.len(), F as usize, "{:?}", r.stats);
        assert_eq!(
            r.stats.stalls, 0,
            "止まりが起きた（待ちの形が変わる）: {:?}",
            r.stats
        );
    }
    assert_eq!(off[0].recs, off[1].recs, "切った実行で両者の列が違う");
    assert_eq!(on[0].recs, on[1].recs, "入れた実行で両者の列が違う");
    assert_eq!(
        on[0].recs, off[0].recs,
        "先頭の待ちで確定した入力の列が変わった"
    );
    let sum = |r: &HeadRun, f: fn(&FrameTiming) -> u32| -> u64 {
        r.timings.iter().map(|t| u64::from(f(t))).sum()
    };
    let wait = |t: &FrameTiming| t.wait_us;
    let head = |t: &FrameTiming| t.head_wait_us;
    let lead = usize::from(sum(&off[1], wait) > sum(&off[0], wait));
    let rest = 1 - lead;
    let (w0l, w0r) = (sum(&off[lead], wait), sum(&off[rest], wait));
    let names = ["A", "B"];
    eprintln!(
        "切った実行: 待った側 {} の入力の後の待ち {w0l} µs（{F} フレーム）/ もう一方 {w0r} µs / 先頭 {} {}",
        names[lead],
        sum(&off[0], head),
        sum(&off[1], head)
    );
    assert!(
        w0l > 120 * 3_000,
        "切った実行で待ちが起きていない（検査が待ちの起きる形でない）: {w0l} µs / {w0r} µs"
    );
    assert!(
        w0r * 4 < w0l,
        "両者が待っている（位相の差が 1 方向でない）: {w0l} / {w0r}"
    );
    assert_eq!(sum(&off[0], head) + sum(&off[1], head), 0);
    assert_eq!(off[0].stats.head_waits + off[1].stats.head_waits, 0);
    let (h1l, w1l, h1r, w1r) = (
        sum(&on[lead], head),
        sum(&on[lead], wait),
        sum(&on[rest], head),
        sum(&on[rest], wait),
    );
    eprintln!(
        "入れた実行: {} の先頭の待ち {h1l} µs + 入力の後の待ち {w1l} µs（先頭で待った {} 回・上限に当たった {} 回）/ もう一方の先頭 {h1r} µs + 入力の後 {w1r} µs",
        names[lead], on[lead].stats.head_waits, on[lead].stats.head_wait_caps
    );
    assert!(
        h1l * 2 > w0l,
        "待った側の待ちが先頭へ移っていない: 先頭 {h1l} / 切った実行の入力の後 {w0l}"
    );
    assert!(w1l * 4 < w0l, "入力の後の待ちが減っていない: {w1l} / {w0l}");
    assert!(
        h1r * 10 < h1l,
        "待たなくてよい側が先頭で待った: {h1r} / {h1l}"
    );
    assert_eq!(on[lead].stats.head_wait_caps, 0, "上限に当たり続けた");
}
