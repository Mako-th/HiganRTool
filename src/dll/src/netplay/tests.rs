//! 1フレームごとの入力の処理（`NetPlay::on_input`）の検査。仮の時計と仮のネットワークで偽のゲーム2つを対戦させる。
//!
//! おもに次のことを見る:
//! - 両者が使った(seg, frame, 1P, 2P)の列が同じ。サイド・マッチの番号・読み込みの長さ・再戦に切り替わるtickが違っても変わらない
//! - その列が、手で組み立てた列（`expected`）とも同じ
//! - 描画だけのフレームの後にローカルの入力を読み直さない
//! - 止める地点で相手のSELECTを待つ
//! - CHECKのズレを見逃さない
//! - `on_input`が確保しない
use std::net::SocketAddr;

use higanr_core::handshake::{self, Name};
use higanr_core::link;
use higanr_core::wire::{ByeReason, Seat};

use super::fake::{FRAME_US, FakeGame, FakeNet, local_word};
use super::*;

const SID: u32 = 0x5EED_2001;
const SEED_A: u64 = 0xA;
const SEED_B: u64 = 0xB;

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

struct Side {
    np: NetPlay,
    g: FakeGame,
    net: FakeNet,
    closed: bool,
}

/// 対戦する2台。A = ホスト・2P・希望のディレイ2、B = ゲスト・1P・希望のディレイ3。始まりのディレイは3。
/// ホストが1Pとは限らないので、役割とサイドをわざと入れ違いにしてある。
fn pair(
    check: CheckSource,
    games: (FakeGame, FakeGame),
) -> (Side, Side, std::rc::Rc<std::cell::Cell<u64>>) {
    pair_lat(check, games, 2, 3)
}

/// `pair`の希望のディレイを選べる形。始まりのディレイは大きい方になる。
fn pair_lat(
    check: CheckSource,
    games: (FakeGame, FakeGame),
    lat_a: u8,
    lat_b: u8,
) -> (Side, Side, std::rc::Rc<std::cell::Cell<u64>>) {
    pair_picking(check, games, lat_a, lat_b, None)
}

/// `pair_lat`にホストの決め方の設定（A・Bの順）も渡せる形。`Setup::fake_up`は相手の上りの速度の見積もりの代わり。
fn pair_picking(
    check: CheckSource,
    games: (FakeGame, FakeGame),
    lat_a: u8,
    lat_b: u8,
    pick: Option<[higanr_core::host_pick::Setup; 2]>,
) -> (Side, Side, std::rc::Rc<std::cell::Cell<u64>>) {
    let (mut na, mut nb, clock) = FakeNet::pair(addr(1), addr(2), 2_000);
    let cfg = |k: usize| Config {
        check,
        wait_budget_us: WAIT_BUDGET_US,
        host_pick: pick.map(|p| p[k]),
        ..Config::default()
    };
    let lc = |peer: u16, nonce: u64, latency: u8, name: &str| link::Config {
        handshake: handshake::Config {
            session_id: SID,
            role_nonce: nonce,
            latency,
            name: Name::new(name),
            host_seat: Seat::P2,
        },
        secret: peer_sim::cli::DEFAULT_SECRET,
        peers: higanr_core::candidate::Candidates::from_addrs(&[addr(peer)]).unwrap(),
        key_seed: higanr_core::seal::KeySeed([0x4B; 32]),
    };
    let npa = NetPlay::new(lc(2, 0xF000, lat_a, "a"), cfg(0), &mut na);
    let npb = NetPlay::new(lc(1, 0x0001, lat_b, "b"), cfg(1), &mut nb);
    let (ga, gb) = games;
    (
        Side {
            np: npa,
            g: ga,
            net: na,
            closed: false,
        },
        Side {
            np: npb,
            g: gb,
            net: nb,
            closed: false,
        },
        clock,
    )
}

fn run(a: &mut Side, b: &mut Side, clock: &std::cell::Cell<u64>, max_ticks: u32) {
    let mut slot = clock.get();
    let mut after_end = 0;
    for _ in 0..max_ticks {
        if clock.get() < slot {
            clock.set(slot);
        }
        for s in [&mut *a, &mut *b] {
            s.g.do_frame(&mut s.np, &mut s.net);
            if s.g.done && !s.closed {
                s.np.close(ByeReason::Finished);
                s.closed = true;
            }
        }
        slot += FRAME_US;
        if a.np.phase() == Phase::Ended && b.np.phase() == Phase::Ended {
            after_end += 1;
            if after_end > 30 {
                return;
            }
        }
    }
    panic!(
        "{max_ticks} tick で終わらない: A {:?} {:?} / B {:?} {:?}",
        a.np.phase(),
        a.np.end(),
        b.np.phase(),
        b.np.end()
    );
}

/// 使われるはずの入力の列を手で組み立てる。`seed`の偽のゲームが何回目に読んだワードかで値が決まる。
/// - 各マッチの始まりの`delay`フレーム: 穴埋めの0
/// - それより後のフレームf: そのマッチのフレーム f − delay で取ったワード
///
/// 取るのは1フレームに1回。マッチの終わりの`delay`回分は使われないが、読んだ回数には入る。
fn expected(seed: u64, segs: u32, frames: u32, delay: u32) -> Vec<u16> {
    let mut v = Vec::new();
    for s in 0..segs {
        for f in 0..frames {
            v.push(if f < delay {
                0
            } else {
                local_word(seed, u64::from(s * frames + f - delay + 1))
            });
        }
    }
    v
}

fn games(frames: u32, segs: u32, sessions: u32) -> (FakeGame, FakeGame) {
    let mut ga = FakeGame::new(SEED_A, frames, segs, sessions);
    let mut gb = FakeGame::new(SEED_B, frames, segs, sessions);
    ga.menu_before_decide = 20;
    gb.menu_before_decide = 200;
    ga.load_first = 58;
    gb.load_first = 3;
    (ga, gb)
}

#[test]
fn the_vpn_mark_of_the_session_reaches_the_snapshot() {
    const F: u32 = 60;
    let (mut a, mut b, clock) = pair(CheckSource::Game, games(F, 1, 1));
    run(&mut a, &mut b, &clock, 20_000);
    let st = crate::net_watch::NetStatus::new();
    st.publish(&a.np, true);
    assert!(st.snapshot().vpn, "VPN の印が載らない");
    st.publish(&a.np, false);
    assert!(!st.snapshot().vpn, "VPN でない実行に印が残る");
}

#[test]
fn the_log_line_carries_the_input_counts_in_delay_mode() {
    const F: u32 = 60;
    let (mut a, mut b, clock) = pair(CheckSource::Game, games(F, 1, 1));
    run(&mut a, &mut b, &clock, 20_000);
    for s in [&a, &b] {
        let st = crate::net_watch::NetStatus::new();
        st.publish(&s.np, false);
        let snap = st.snapshot();
        let c = s.np.connected().unwrap().counts();
        assert!(c.input_accepted > 10, "検査が素通り: {c:?}");
        assert_eq!(u64::from(snap.input_accepted), c.input_accepted);
        assert_eq!(u64::from(snap.input_prev_seg), c.input_prev_seg);
        assert_eq!(u64::from(snap.input_other_seg), c.input_other_seg);
        assert_eq!(u64::from(snap.input_rejected), c.input_rejected);
        let want = format!("INPUT の受信ソケット: 受理 {} /", c.input_accepted);
        assert!(snap.text().contains(&want), "{}", snap.text());
    }
}

#[test]
fn the_snapshot_carries_the_stall_split_the_selection_counts_and_the_pong_count() {
    const F: u32 = 60;
    let (ga, mut gb) = games(F, 1, 1);
    gb.select_map = 2;
    let (mut a, mut b, clock) = pair(CheckSource::Game, (ga, gb));
    run(&mut a, &mut b, &clock, 20_000);
    for s in [&a, &b] {
        let st = crate::net_watch::NetStatus::new();
        st.publish(&s.np, false);
        let snap = st.snapshot();
        let stats = s.np.stats();
        assert_eq!(u64::from(snap.stalls), stats.stalls);
        assert_eq!(
            (
                u64::from(snap.stalls_sync),
                u64::from(snap.stalls_ahead),
                u64::from(snap.stalls_boundary),
                u64::from(snap.stalls_other),
                u64::from(snap.stalls_peer)
            ),
            (
                stats.stalls_sync,
                stats.stalls_ahead,
                stats.stalls_boundary,
                stats.stalls_other,
                stats.stalls_peer
            )
        );
        assert_eq!(
            (
                snap.selects_agreed,
                snap.select_diff_map,
                snap.select_diff_difficulty,
                snap.select_diff_digest
            ),
            (1, 1, 0, 0),
            "マップだけ食い違った 1 回の合意: {stats:?}"
        );
        let pongs =
            s.np.connected()
                .unwrap()
                .liveness()
                .counters()
                .pongs_received;
        assert!(pongs > 3, "検査が素通り: PONG {pongs}");
        assert_eq!(snap.rtt_pongs, pongs);
    }
    // 食い違ったマップはホストの値を採って続く（Aの値は1。Bの値は2）。
    let a_is_host = a.np.connected().unwrap().role() == higanr_core::selection::Role::Host;
    let want = if a_is_host { 1 } else { 2 };
    assert_eq!(
        (a.g.agreed[0].1.map, b.g.agreed[0].1.map),
        (want, want),
        "ホストの値を採っていない"
    );
}

#[test]
fn a_pair_plays_the_same_frames_through_rematch_and_back_to_menu() {
    const F: u32 = 90;
    let (mut a, mut b, clock) = pair(CheckSource::Game, games(F, 2, 2));
    b.net.delay_us = 30_000;
    run(&mut a, &mut b, &clock, 20_000);

    assert_eq!(a.g.recs, b.g.recs, "両者の列が違う");
    let segs: Vec<(u16, u32)> = a.g.recs.iter().map(|r| (r.seg, r.frame)).collect();
    let want: Vec<(u16, u32)> = (0..4u16)
        .flat_map(|s| (0..F).map(move |f| (s, f)))
        .collect();
    assert_eq!(segs, want, "seg とフレームの並びが違う");
    let d = a.np.connected().map(|c| c.lockstep().delay()).unwrap();
    assert_eq!(d, 3);
    // `pair`は`Config::default()`なのでdelay方式になる。rollback方式は`rollback_tests.rs`の検査が見る。
    for s in [&a, &b] {
        assert_eq!(s.np.agreed_mode(), Some((Mode::Delay, 3)));
    }
    let p1: Vec<u16> = a.g.recs.iter().map(|r| r.p1).collect();
    let p2: Vec<u16> = a.g.recs.iter().map(|r| r.p2).collect();
    assert_eq!(p1, expected(SEED_B, 4, F, 3), "1P（B）の列が参照と違う");
    assert_eq!(p2, expected(SEED_A, 4, F, 3), "2P（A）の列が参照と違う");
    for s in [&a, &b] {
        assert_eq!(s.g.local_reads, s.np.stats().local_reads);
        assert_eq!(s.g.local_reads, u64::from(4 * F), "読んだ回数");
        assert_eq!(s.g.match_starts, 4);
        assert_eq!(s.np.stats().segs_started, 4);
        assert_eq!(s.g.agreed.len(), 2);
        assert_eq!(s.g.charges.len(), 4);
        let c = s.np.connected().unwrap();
        assert!(
            c.counts().check_matches >= 4 * 3,
            "CHECK の一致 {}",
            c.counts().check_matches
        );
    }
    assert_eq!((a.g.seats_seen, b.g.seats_seen), (0b10, 0b01));
    let (sa, sb) = (a.g.select_chara, b.g.select_chara);
    assert_eq!(a.g.agreed[0].0, Seat::P1);
    assert_eq!(a.g.agreed[0].1.peer.chara, sb);
    assert_eq!(b.g.agreed[0].1.peer.chara, sa);
    assert_eq!(
        a.g.charges[0],
        (sb % 3, sa % 3),
        "A（2P）のチャージ型の並び"
    );
    assert_eq!(
        b.g.charges[0],
        (sb % 3, sa % 3),
        "B（1P）のチャージ型の並び"
    );
    assert!(a.np.stats().hold_frames > 100, "{:?}", a.np.stats());
    assert!(b.np.stats().stalls > 20, "{:?}", b.np.stats());
    // stallの内訳（delay方式は相手の入力待ちだけ）の和がstallの数と同じ。
    for s in [&a, &b] {
        let st = s.np.stats();
        assert_eq!(
            (st.stalls_split_sum(), st.stalls_peer),
            (st.stalls, st.stalls),
            "{st:?}"
        );
    }
    // リプレイの印に載せる通信の要約。止まった数は描画だけにしたフレームの数。delay方式に進め直しはないので0。
    let v = crate::replay_save::NetView::of(&b.np).expect("つながっていた接続");
    assert_eq!(v.totals.stalls, b.np.stats().stalls);
    assert_eq!((v.totals.rewinds, v.totals.resim_ticks), (0, 0));
    assert_eq!((v.match_no, v.rollback, v.rb_ready), (4, false, false));
    let ends = [a.np.end(), b.np.end()];
    assert!(
        ends.iter().all(|e| matches!(
            e,
            Some(End::Closed(ByeReason::Finished)) | Some(End::PeerBye(ByeReason::Finished))
        )),
        "{ends:?}"
    );
}

#[test]
fn losses_do_not_change_the_frames() {
    const F: u32 = 60;
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(F, 2, 1));
    run(&mut a, &mut b, &clock, 20_000);
    let clean = a.g.recs.clone();
    assert_eq!(clean.len(), (2 * F) as usize);

    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(F, 2, 1));
    a.net.drop_every = 5;
    b.net.drop_every = 7;
    run(&mut a, &mut b, &clock, 40_000);
    assert!(
        a.net.dropped > 20 && b.net.dropped > 20,
        "落としが効いていない"
    );
    assert_eq!(a.g.recs, b.g.recs);
    assert_eq!(a.g.recs, clean, "ロスで列が変わった");
    for s in [&a, &b] {
        assert_eq!(s.g.local_reads, u64::from(2 * F));
    }
}

/// 使ったフレームごとに、マッチの始まりの穴埋めかどうか。穴埋めの数は、そのマッチに入ったときのディレイ。
/// `timings`のディレイは使った後の値なので、入ったときのディレイには前のマッチの最後のフレームの値を使う。最初のマッチは`first`。
fn fill_frames(recs: &[FrameRec], timings: &[FrameTiming], first: u8) -> Vec<bool> {
    let mut d0 = first;
    let mut prev: Option<(u16, u8)> = None;
    recs.iter()
        .zip(timings)
        .map(|(r, t)| {
            if let Some((seg, d)) = prev
                && seg != r.seg
            {
                d0 = d;
            }
            prev = Some((r.seg, t.delay));
            r.frame < u32::from(d0)
        })
        .collect()
}

/// 到着時刻の枠は64フレームで一周し、フレームの番号はマッチごとに0から数え直す。
#[test]
fn a_margin_is_taken_only_from_the_arrival_of_the_same_match_and_frame() {
    let mut arrivals = [NO_ARRIVAL; ARRIVAL_SLOTS];
    arrivals[5] = Arrival {
        seg: 2,
        frame: 5,
        t_us: 1_000,
    };
    let mut unknown = 0;
    let mut at = |seg, frame| NetPlay::margin_us(&arrivals, seg, frame, 4_000, &mut unknown);
    assert_eq!(at(2, 5), Some(3_000));
    assert_eq!(at(3, 5), None, "次のマッチの同じ番号のフレーム");
    assert_eq!(
        at(2, 5 + ARRIVAL_SLOTS as u32),
        None,
        "一周した後のフレーム"
    );
    assert_eq!(unknown, 2);
}

fn delay_changes(timings: &[FrameTiming], first: u8) -> Vec<(usize, u8)> {
    let mut d = first;
    let mut out = Vec::new();
    for (i, t) in timings.iter().enumerate() {
        if t.delay != d {
            out.push((i, t.delay));
            d = t.delay;
        }
    }
    out
}

#[test]
fn the_host_plan_switches_latency_and_both_sides_agree() {
    const F: u32 = 200;
    for drop in [0u32, 7] {
        let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(F, 2, 1));
        a.np.cfg.lat_plan = LatPlan::new(&[(50, 6), (120, 1), (260, 4), (330, 2)]).unwrap();
        b.np.cfg.lat_plan = LatPlan::new(&[(10, 7)]).unwrap();
        a.net.drop_every = drop;
        b.net.drop_every = drop;
        run(&mut a, &mut b, &clock, 40_000);
        let ctx = format!("drop_every {drop}");
        assert_eq!(a.g.recs, b.g.recs, "{ctx}: 両者の列が違う");
        let want: Vec<(u16, u32)> = (0..2u16)
            .flat_map(|s| (0..F).map(move |f| (s, f)))
            .collect();
        let got: Vec<(u16, u32)> = a.g.recs.iter().map(|r| (r.seg, r.frame)).collect();
        assert_eq!(got, want, "{ctx}: seg とフレームの並び");
        let da: Vec<u8> = a.g.timings.iter().map(|t| t.delay).collect();
        let db: Vec<u8> = b.g.timings.iter().map(|t| t.delay).collect();
        assert_eq!(da, db, "{ctx}: 両者の delay の列が違う");
        let ch = delay_changes(&a.g.timings, 3);
        assert_eq!(
            ch.iter().map(|x| x.1).collect::<Vec<_>>(),
            vec![6, 1, 4, 2],
            "{ctx}: {ch:?}"
        );
        assert_eq!(ch[0].0, 53, "{ctx}: {ch:?}");
        let (sa, sb) = (a.np.stats(), b.np.stats());
        assert_eq!((sa.lat_requested, sa.lat_refused), (4, 0), "{ctx}: {sa:?}");
        assert_eq!((sb.lat_requested, sb.lat_refused), (0, 1), "{ctx}: {sb:?}");
        assert_eq!((sa.switches, sb.switches), (4, 4), "{ctx}");
        for (name, s) in [("A", &a), ("B", &b)] {
            let fill = fill_frames(&s.g.recs, &s.g.timings, 3);
            for ((r, t), f) in s.g.recs.iter().zip(&s.g.timings).zip(&fill) {
                assert_eq!(
                    t.margin_us.is_none(),
                    *f,
                    "{ctx} {name}: seg {} frame {} の余裕 {:?}（穴埋めか {f}）",
                    r.seg,
                    r.frame,
                    t.margin_us
                );
            }
            let fills = fill.iter().filter(|x| **x).count() as u64;
            assert_eq!(s.np.stats().margin_unknown, fills, "{ctx} {name}");
            assert!(
                s.g.timings
                    .iter()
                    .any(|t| t.margin_us.is_some_and(|m| m > 0)),
                "{ctx} {name}"
            );
            let st = s.np.stats();
            assert_eq!(
                st.wait_over_hist[0], st.wait_timeouts,
                "{ctx} {name}: {st:?}"
            );
            assert_eq!(st.wait_over_max_us, 0);
        }
        assert!(b.np.stats().wait_timeouts > 0, "{ctx}: {:?}", b.np.stats());
        assert!(b.g.timings.iter().any(|t| t.wait_us > 0), "{ctx}");
    }
}

#[test]
fn a_busy_switch_is_retried_on_later_frames() {
    const F: u32 = 150;
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(F, 1, 1));
    a.np.cfg.lat_plan = LatPlan::new(&[(50, 6), (51, 1)]).unwrap();
    run(&mut a, &mut b, &clock, 40_000);
    assert_eq!(a.g.recs, b.g.recs);
    let ch = delay_changes(&a.g.timings, 3);
    assert_eq!(
        ch.iter().map(|x| x.1).collect::<Vec<_>>(),
        vec![6, 1],
        "{ch:?}"
    );
    let s = a.np.stats();
    assert_eq!((s.lat_requested, s.lat_refused), (2, 0), "{s:?}");
    assert!(s.lat_busy > 0, "{s:?}");
    let db: Vec<u8> = b.g.timings.iter().map(|t| t.delay).collect();
    let da: Vec<u8> = a.g.timings.iter().map(|t| t.delay).collect();
    assert_eq!(da, db);
}

#[test]
fn wait_overshoot_goes_to_the_right_bucket() {
    let (mut a, _b, _clock) = pair(CheckSource::InputDigest, games(10, 1, 1));
    for over in [0u64, 249, 250, 499, 500, 999, 1_000, 1_999, 2_000, 40_000] {
        a.np.count_wait_over(over);
    }
    let s = a.np.stats();
    assert_eq!(s.wait_timeouts, 10);
    assert_eq!(s.wait_over_hist, [2, 2, 2, 2, 2]);
    assert_eq!(s.wait_over_max_us, 40_000);
}

#[test]
fn a_game_check_mismatch_ends_lockstep_on_both_sides() {
    const F: u32 = 120;
    let (ga, gb) = games(F, 1, 1);
    let (mut a, mut b, clock) = pair(CheckSource::Game, (ga, gb));
    a.g.corrupt_at = Some(40);
    run(&mut a, &mut b, &clock, 20_000);
    for (s, who) in [(&a, "A"), (&b, "B")] {
        match s.np.end() {
            Some(End::Desync { local, remote }) => {
                assert_eq!((local.seg, local.frame, remote.frame), (0, 60, 60), "{who}");
                assert_ne!(local.rng_state, remote.rng_state, "{who}");
            }
            e => panic!("{who}: {e:?}"),
        }
    }
    for s in [&a, &b] {
        let last = s.g.recs.last().map(|r| r.frame).unwrap_or(0);
        assert!((60..60 + 10).contains(&last), "最後に使ったフレーム {last}");
        assert!(!s.g.done);
    }
}

#[test]
fn a_desync_leaves_both_checks_in_the_status_and_the_summary() {
    use crate::net_watch::NetStatus;
    use crate::trial_summary::{self as ts, Facts, HostFacts, Mark, Stage};

    const F: u32 = 120;
    let (ga, gb) = games(F, 1, 1);
    let (mut a, mut b, clock) = pair(CheckSource::Game, (ga, gb));
    a.g.corrupt_at = Some(40);
    run(&mut a, &mut b, &clock, 20_000);
    for (who, s, other) in [("A", &a, &b), ("B", &b, &a)] {
        let st = NetStatus::new();
        st.publish(&s.np, false);
        let snap = st.snapshot();
        let (local, remote) = snap
            .desync
            .unwrap_or_else(|| panic!("{who}: ズレの値が無い"));
        let Some(End::Desync {
            local: l0,
            remote: r0,
        }) = s.np.end()
        else {
            panic!("{who}: {:?}", s.np.end());
        };
        assert_eq!((local, remote), (l0, r0), "{who}");
        assert_eq!((local.seg, local.frame), (0, 60), "{who}");
        assert_ne!(local.rng_state, remote.rng_state, "{who}");
        let Some(End::Desync { local: o_local, .. }) = other.np.end() else {
            panic!("{who}: 相手がズレていない");
        };
        assert_eq!(
            remote, o_local,
            "{who}: 相手の CHECK が、相手側の自分の CHECK と違う"
        );
        let line = snap.text();
        for want in [
            "CHECK のズレ:",
            &format!("seg {} frame {}", local.seg, local.frame),
            &format!("乱数の状態 0x{:04X}", local.rng_state),
            &format!("乱数の状態 0x{:04X}", remote.rng_state),
            &format!("抽選回数 {}", local.rng_count),
            &format!("1P ライフ {}", local.life_1p),
            &format!("2P ライフ {}", local.life_2p),
            "項目: 乱数の状態",
        ] {
            assert!(line.contains(want), "{who}: {want} が無い: {line}");
        }
        let facts = Facts {
            game: ts::installed_game_facts(),
            net: Some(snap),
            host: HostFacts::default(),
            pace_end: None,
            stage: Stage::Final,
        };
        let items = ts::judge(&facts);
        let sync = ts::item_named(&items, ts::N_SYNC);
        assert_eq!(sync.mark, Mark::Bad, "{who}: {}", sync.text);
        assert!(
            sync.text.starts_with("ズレ（マッチを止めた）"),
            "{who}: まとめの同期が「止めた」と言わない: {}",
            sync.text
        );
        assert!(
            sync.text.contains("2P ライフ") && sync.text.contains("抽選回数"),
            "{who}: {}",
            sync.text
        );
        assert_eq!(ts::item_named(&items, ts::N_END).mark, Mark::Bad, "{who}");
        assert_eq!(ts::item_named(&items, ts::N_LINK).mark, Mark::Ok, "{who}");
        assert_eq!(ts::item_named(&items, ts::N_MATCH).mark, Mark::Ok, "{who}");
        assert!(
            snap.connected && snap.path_kind == 1,
            "{who}: 経路は同じ PC の中（loopback = 1）: {snap:?}"
        );
        assert!(snap.connect_wait_ms < 5_000, "{who}: {snap:?}");
        eprintln!("ズレのまとめ {who}:\n{}", ts::render(&facts));
    }
    let (ga, gb) = games(F, 1, 1);
    let (mut a, mut b, clock) = pair(CheckSource::Game, (ga, gb));
    run(&mut a, &mut b, &clock, 20_000);
    let st = NetStatus::new();
    st.publish(&a.np, false);
    assert_eq!(st.snapshot().desync, None);
    assert!(st.snapshot().desync_line().is_none());
}

#[test]
fn link_up_is_told_once_per_side_when_the_handshake_completes_and_never_before() {
    let (ga, gb) = games(30, 1, 1);
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, (ga, gb));
    let mut connected_ticks = 0;
    for _ in 0..200 {
        clock.set(clock.get() + FRAME_US);
        a.g.do_frame(&mut a.np, &mut a.net);
        b.g.do_frame(&mut b.np, &mut b.net);
        for s in [&a, &b] {
            let want = u32::from(s.np.connected().is_some());
            assert_eq!(s.net.link_ups, want, "繋がった印と知らせが合わない");
        }
        if a.np.connected().is_some() && b.np.connected().is_some() {
            connected_ticks += 1;
        }
    }
    assert!(connected_ticks > 100, "繋がっていない: {connected_ticks}");
    assert_eq!((a.net.link_ups, b.net.link_ups), (1, 1));
}

#[test]
fn nothing_goes_out_before_the_stop_point_and_the_hold_feeds_zero() {
    let (mut ga, gb) = games(30, 1, 1);
    ga.menu_before_decide = 5;
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, (ga, gb));
    let mut saw_hold = 0;
    for _ in 0..150 {
        clock.set(clock.get() + FRAME_US);
        let act = a.g.do_frame(&mut a.np, &mut a.net);
        b.g.do_frame(&mut b.np, &mut b.net);
        if a.np.phase() == Phase::Holding {
            assert_eq!(act, Action::RenderOnly);
            assert_eq!(a.g.cur, 1, "止める地点で場面が切り替わった");
            saw_hold += 1;
        }
    }
    assert!(saw_hold > 100, "止める地点で待っていない: {saw_hold}");
    assert!(a.g.local > 0 && a.g.zero == 0 && a.g.recs.is_empty());
    assert_eq!(a.g.local_reads, 0, "lockstep の外でローカル入力を読んだ");
}

#[test]
fn a_remote_word_outside_the_send_mask_is_not_fed_but_ctrl_is() {
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(60, 1, 1));
    for _ in 0..600 {
        clock.set(clock.get() + FRAME_US);
        a.g.do_frame(&mut a.np, &mut a.net);
        b.g.do_frame(&mut b.np, &mut b.net);
        if a.np.phase() == Phase::Lockstep && a.g.recs.len() > 5 {
            break;
        }
    }
    assert_eq!(
        a.np.phase(),
        Phase::Lockstep,
        "試合に入らない（検査の前提）"
    );
    a.g.begin();
    let applied = Applied {
        frame: 999,
        local: 0x0002,
        remote: 0x1900 | 0x0041,
        switched_to: None,
    };
    let act = a.np.play(applied, &mut a.g, &mut a.net);
    match act {
        Action::Played(r) => assert_eq!((r.p1, r.p2), (0x0141, 0x0002)),
        other => panic!("{other:?}"),
    }
    a.g.after(act, &mut a.np);
}

/// Ctrl（`0x0100`）は両サイドのワードに残り、Enter（`0x1000`）は取り除かれる。自分で取ったワードでも相手から受けたワードでも同じ。
/// 片側だけで取り除くと両者のワードが食い違い、CHECKがずれて止まる。止まらないことも見る。
#[test]
fn ctrl_in_the_match_word_reaches_both_seats_on_both_sides_and_enter_does_not() {
    let (mut ga, mut gb) = games(60, 1, 1);
    ga.local_or = 0x1100;
    gb.local_or = 0x1100;
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, (ga, gb));
    run(&mut a, &mut b, &clock, 20_000);
    for (who, s) in [("A", &a), ("B", &b)] {
        let ctrl_frames =
            s.g.recs
                .iter()
                .filter(|r| r.p1 & 0x0100 != 0 && r.p2 & 0x0100 != 0)
                .count();
        assert!(
            ctrl_frames > 30,
            "{who}: Ctrl が両席に残った行 {ctrl_frames}"
        );
        for r in &s.g.recs {
            assert_eq!((r.p1 | r.p2) & 0x1000, 0, "{who}: Enter が残った {r:?}");
        }
        let st = crate::net_watch::NetStatus::new();
        st.publish(&s.np, false);
        assert_eq!(st.snapshot().desync, None, "{who}");
    }
}

/// rollbackの経路は`rollback_tests.rs`の`enter_reaches_both_sides_as_decide_only_from_the_side_whose_end_menu_or_pause_is_up`が見る。
#[test]
fn enter_reaches_both_sides_as_decide_only_from_the_side_that_is_paused() {
    use higanr_core::input_model::keys::{ENTER, Z};
    const F: u32 = 60;
    let (mut ga, mut gb) = games(F, 1, 1);
    ga.local_or = ENTER;
    gb.local_or = ENTER;
    ga.view = Some(higanr_core::end_pick::View {
        paused: true,
        ..Default::default()
    });
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, (ga, gb));
    run(&mut a, &mut b, &clock, 20_000);
    // Aは2P。始めの3フレームは取得したワードがない。
    let mut p2 = expected(SEED_A, 1, F, 3);
    p2.iter_mut().skip(3).for_each(|w| *w |= Z);
    let p1 = expected(SEED_B, 1, F, 3);
    for (who, s) in [("A", &a), ("B", &b)] {
        let got: (Vec<u16>, Vec<u16>) = s.g.recs.iter().map(|r| (r.p1, r.p2)).unzip();
        assert_eq!(got.0, p1, "{who}: 1P");
        assert_eq!(got.1, p2, "{who}: 2P");
    }
}

#[test]
fn closing_every_tick_closes_once_and_the_peer_ends() {
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(600, 1, 1));
    for _ in 0..600 {
        clock.set(clock.get() + FRAME_US);
        a.g.do_frame(&mut a.np, &mut a.net);
        b.g.do_frame(&mut b.np, &mut b.net);
        if a.np.phase() == Phase::Lockstep && a.g.recs.len() > 40 {
            break;
        }
    }
    assert_eq!(
        a.np.phase(),
        Phase::Lockstep,
        "試合に入らない（検査の前提）"
    );
    a.np.close(ByeReason::Finished);
    assert_eq!(a.np.end(), Some(End::Closed(ByeReason::Finished)));
    for _ in 0..300 {
        clock.set(clock.get() + FRAME_US);
        a.np.close(ByeReason::Cancelled);
        a.g.do_frame(&mut a.np, &mut a.net);
        b.g.do_frame(&mut b.np, &mut b.net);
        if b.np.phase() == Phase::Ended {
            break;
        }
    }
    assert_eq!(
        a.np.end(),
        Some(End::Closed(ByeReason::Finished)),
        "2 回目で書き換えた"
    );
    assert_eq!(b.np.end(), Some(End::PeerBye(ByeReason::Finished)));
    // Bは届いたAのワードを使い切ってからやめる。
    // Aは閉じる前にdelay（3）フレーム先まで送っているので、Bが使うフレームはAより最大3つ多い。
    let n = a.g.recs.len();
    assert!(n > 40);
    assert_eq!(
        b.g.recs.get(..n),
        Some(&a.g.recs[..]),
        "A の列が B の先頭と違う"
    );
    assert!(
        b.g.recs.len() - n <= 3,
        "B が {} フレーム先まで使った",
        b.g.recs.len() - n
    );
    let (mut c, _d, _clock) = pair(CheckSource::InputDigest, games(60, 1, 1));
    c.np.close(ByeReason::Cancelled);
    assert_eq!(c.np.end(), Some(End::Closed(ByeReason::Cancelled)));
    assert_eq!(c.np.phase(), Phase::Ended);
}

/// 両者を1フレームずつ交互に回す。`run`と違い、ゲームが終わっても接続を閉じない。
/// 戻り値: 「保存して終了」の要求（`take_save_quit`）を取ったtickごとに、その時点までに使ったフレームの数。A・Bの順。
fn run_until_menu(
    a: &mut Side,
    b: &mut Side,
    clock: &std::cell::Cell<u64>,
    max_ticks: u32,
) -> [Vec<usize>; 2] {
    let mut slot = clock.get();
    let mut taken: [Vec<usize>; 2] = [Vec::new(), Vec::new()];
    let mut after_done = 0;
    for _ in 0..max_ticks {
        if clock.get() < slot {
            clock.set(slot);
        }
        for (i, s) in [&mut *a, &mut *b].into_iter().enumerate() {
            s.g.do_frame(&mut s.np, &mut s.net);
            if s.np.take_save_quit() {
                taken[i].push(s.g.recs.len());
            }
        }
        slot += FRAME_US;
        if a.g.done && b.g.done && a.g.cur == SCENE_MENU && b.g.cur == SCENE_MENU {
            after_done += 1;
            if after_done > 120 {
                return taken;
            }
        }
    }
    panic!(
        "{max_ticks} tick で終わらない: A {:?} {:?} / B {:?} {:?}",
        a.np.phase(),
        a.np.end(),
        b.np.phase(),
        b.np.end()
    );
}

#[test]
fn save_and_quit_closes_both_and_asks_for_the_mark_once() {
    const F: u32 = 70;
    for slow_b in [false, true] {
        let (mut ga, mut gb) = games(F, 1, 1);
        ga.leave_req = REQ_SAVE_AND_QUIT;
        gb.leave_req = REQ_SAVE_AND_QUIT;
        let (mut a, mut b, clock) = pair(CheckSource::InputDigest, (ga, gb));
        if slow_b {
            b.net.delay_us = 30_000;
        }
        let taken = run_until_menu(&mut a, &mut b, &clock, 20_000);
        assert_eq!(
            taken,
            [vec![F as usize], vec![F as usize]],
            "slow_b {slow_b}: 両者が試合の全フレームを使った tick に 1 回ずつ"
        );
        assert_eq!(a.g.recs, b.g.recs, "slow_b {slow_b}");
        assert_eq!(a.g.recs.len(), F as usize);
        for s in [&mut a, &mut b] {
            assert_eq!(s.np.phase(), Phase::Ended, "slow_b {slow_b}");
            assert!(
                matches!(
                    s.np.end(),
                    Some(End::Closed(ByeReason::Finished) | End::PeerBye(ByeReason::Finished))
                ),
                "slow_b {slow_b}: {:?}",
                s.np.end()
            );
            assert_eq!(s.g.cur, SCENE_MENU);
            assert!(!s.np.take_save_quit(), "取った後にもう一度真");
        }
        for (s, o) in [(&a, &b), (&b, &a)] {
            let peer = s.np.connected().and_then(|c| c.liveness().peer_bye());
            assert_eq!(
                peer,
                Some(ByeReason::Finished),
                "slow_b {slow_b}: 相手 {:?} の BYE が届いていない",
                o.np.end()
            );
        }
    }
}

#[test]
fn save_and_quit_after_the_net_ended_does_not_ask() {
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(600, 1, 1));
    for _ in 0..2_000 {
        clock.set(clock.get() + FRAME_US);
        a.g.do_frame(&mut a.np, &mut a.net);
        b.g.do_frame(&mut b.np, &mut b.net);
        if a.g.recs.len() > 40 {
            break;
        }
    }
    assert_eq!(
        a.np.phase(),
        Phase::Lockstep,
        "試合に入らない（検査の前提）"
    );
    a.np.close(ByeReason::Cancelled);
    for _ in 0..300 {
        clock.set(clock.get() + FRAME_US);
        a.g.do_frame(&mut a.np, &mut a.net);
        b.g.do_frame(&mut b.np, &mut b.net);
        if b.np.phase() == Phase::Ended {
            break;
        }
    }
    for s in [&mut a, &mut b] {
        assert_eq!(s.np.phase(), Phase::Ended, "検査の前提");
        // 接続が終わった後のマッチ終了時のメニューで「保存して終了」を選んだことにする。偽のゲームはローカルの入力ではフレームを数えないので要求を直に書く。
        s.g.cur = SCENE_MATCH;
        s.g.next = REQ_SAVE_AND_QUIT;
        s.g.do_frame(&mut s.np, &mut s.net);
        assert!(!s.np.take_save_quit(), "ネットワークが終わった後に頼んだ");
        assert_eq!(s.g.cur, SCENE_MENU, "試合を出ていない（検査の前提）");
    }
}

#[test]
fn rematch_and_chara_change_neither_close_nor_ask() {
    const F: u32 = 50;
    let (ga, gb) = games(F, 2, 2);
    assert_eq!((ga.leave_req, gb.leave_req), (1, 1), "検査の前提");
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, (ga, gb));
    let taken = run_until_menu(&mut a, &mut b, &clock, 30_000);
    assert_eq!(taken, [Vec::<usize>::new(), Vec::new()]);
    assert_eq!(a.g.recs, b.g.recs);
    assert_eq!(a.g.recs.len(), (4 * F) as usize, "再戦と選び直しを通った");
    for s in [&a, &b] {
        assert_eq!(s.np.end(), None, "閉じた");
        assert_ne!(s.np.phase(), Phase::Ended);
    }
}

#[test]
fn a_select_out_of_range_ends_without_playing() {
    let (mut ga, gb) = games(30, 1, 1);
    let bad = BadValue {
        field: "キャラ",
        value: 99,
    };
    ga.reject_agreed = Some(bad);
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, (ga, gb));
    for _ in 0..600 {
        clock.set(clock.get() + FRAME_US);
        a.g.do_frame(&mut a.np, &mut a.net);
        b.g.do_frame(&mut b.np, &mut b.net);
        if a.np.phase() == Phase::Ended && b.np.phase() == Phase::Ended {
            break;
        }
    }
    assert_eq!(a.np.end(), Some(End::BadSelect(bad)));
    assert_eq!(b.np.end(), Some(End::PeerBye(ByeReason::Cancelled)));
    assert!(a.g.recs.is_empty() && a.g.agreed.is_empty() && a.g.charges.is_empty());
    assert!(b.g.recs.is_empty(), "相手だけ試合を進めた");
}

#[test]
fn on_input_never_allocates() {
    const F: u32 = 60;
    let (mut a, mut b, clock) = pair(CheckSource::Game, games(F, 2, 1));
    let mut used = 0u64;
    let mut slot = clock.get();
    for _ in 0..2_000 {
        if clock.get() < slot {
            clock.set(slot);
        }
        for s in [&mut a, &mut b] {
            s.g.begin();
            let before = crate::test_alloc::count();
            let act = s.np.on_input(&mut s.g, &mut s.net);
            used += crate::test_alloc::count() - before;
            s.g.after(act, &mut s.np);
        }
        slot += FRAME_US;
        if a.g.done && b.g.done {
            break;
        }
    }
    assert!(a.g.done && b.g.done, "終わらない");
    assert_eq!(
        a.g.recs.len(),
        (2 * F) as usize,
        "何も起きずに 0 回ではない"
    );
    assert_eq!(used, 0, "on_input が確保した");
}

// ---- Ctrl+数字でディレイを変える（決めるのはホスト） ----

/// Ctrl+数字を押し続ける期間。(始まり, 終わり, 数字, 押す台)の順。
/// 始まりと終わりはホストが使ったフレームの数。終わりのフレームは含まない。押す台は 0 = A（ホスト）、1 = B（ゲスト）。
const PICK_WINDOWS: [(usize, usize, u8, usize); 2] = [(100, 112, 4, 0), (460, 468, 2, 1)];

/// `run`と同じ回し方で、各tickの前に期間を設定する（両者とも、ホストの使ったフレームの数で決める）。
/// マッチの間は毎tick、画面に出す行の材料（`hud_facts`）も見る。期間の中で見たtickの数を数え、押している間を見ていることを最後に調べる。
/// `on_input`の確保も数える。戻り値は確保の数。
fn run_pick(a: &mut Side, b: &mut Side, clock: &std::cell::Cell<u64>, max_ticks: u32) -> u64 {
    let mut slot = clock.get();
    let mut after_end = 0;
    let mut used = 0u64;
    let mut marks_seen = 0u32;
    for _ in 0..max_ticks {
        if clock.get() < slot {
            clock.set(slot);
        }
        let played = a.g.recs.len();
        let win = PICK_WINDOWS
            .iter()
            .find(|(s, e, _, _)| (*s..*e).contains(&played));
        for (k, s) in [&mut *a, &mut *b].into_iter().enumerate() {
            s.g.digit_held = Some(
                win.filter(|w| w.3 == k)
                    .map_or(0, |w| (1u16 << w.2) | crate::digit_keys::CTRL_BIT),
            );
            s.g.begin();
            let before = crate::test_alloc::count();
            let act = s.np.on_input(&mut s.g, &mut s.net);
            used += crate::test_alloc::count() - before;
            s.g.after(act, &mut s.np);
            if s.g.done && !s.closed {
                s.np.close(ByeReason::Finished);
                s.closed = true;
            }
        }
        if a.np.cfg.delay_pick && a.np.phase() == Phase::Lockstep && b.np.phase() == Phase::Lockstep
        {
            let (ha, hb) = (a.np.hud_facts().unwrap(), b.np.hud_facts().unwrap());
            // 名前はHELLOで交換した値（Aは "a"、Bは "b"）。
            // 両者の画面で同じサイドに同じ名前が出る。サイドを取り違えると左右が入れ替わる。
            {
                use crate::net_ui::HudNames;
                let (sa, sb) = (
                    a.np.connected().unwrap().seat(),
                    b.np.connected().unwrap().seat(),
                );
                assert_ne!(sa, sb);
                let n = |s: &str| Name::new(s);
                assert_eq!(ha.names, Some(HudNames::of(sa, n("a"), n("b"))));
                assert_eq!(hb.names, Some(HudNames::of(sb, n("b"), n("a"))));
                assert_eq!(ha.names, hb.names, "両者の画面で同じ席に同じ名前");
                let seat_of_a = ha
                    .names
                    .map(|x| if x.p1 == n("a") { Seat::P1 } else { Seat::P2 });
                assert_eq!(seat_of_a, Some(sa), "A の名前が A の席に出ない");
            }
            // 推奨はそれぞれが測ったRTTから決まる（マッチの間は測れている）。
            // 画面に出す遅れはネットワーク側の目標。ただしまだネットワーク側へ渡していない値があればそれを出す（マッチの始まりの推奨値は最初の取得で渡す）。
            for (h, s) in [(ha, &*a), (hb, &*b)] {
                let c = s.np.connected().unwrap();
                let live = c.liveness();
                assert!(h.recommend.is_some() && h.rtt_ms == live.rtt_ms());
                assert_eq!(
                    h.recommend,
                    delay_pick::recommend_with_max(
                        higanr_core::wire::Mode::Delay,
                        live.rtt_median_us().map(|us| us / 1_000).or(live.rtt_ms()),
                        live.rtt_max_ms()
                    )
                );
                let want =
                    s.np.delay_pick()
                        .and_then(|p| p.pending())
                        .unwrap_or_else(|| c.shown_delay());
                assert_eq!(h.latency, Some(want), "played {played}");
            }
            marks_seen += u32::from(win.is_some());
        }
        slot += FRAME_US;
        if a.np.phase() == Phase::Ended && b.np.phase() == Phase::Ended {
            after_end += 1;
            if after_end > 30 {
                if a.np.cfg.delay_pick {
                    assert!(marks_seen > 10, "期間の中の印を見ていない（{marks_seen}）");
                }
                return used;
            }
        }
    }
    panic!("{max_ticks} tick で終わらない");
}

#[test]
fn the_digit_keys_of_both_sides_switch_both_sides_at_the_same_frame() {
    const F: u32 = 400;
    for pick_on in [true, false] {
        let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(F, 2, 1));
        for s in [&mut a, &mut b] {
            s.np.cfg.delay_pick = pick_on;
        }
        let used = run_pick(&mut a, &mut b, &clock, 40_000);
        let ctx = format!("pick_on {pick_on}");
        assert_eq!(used, 0, "{ctx}: on_input が確保した");
        assert_eq!(a.g.recs, b.g.recs, "{ctx}: 両者の列が違う");
        let want: Vec<(u16, u32)> = (0..2u16)
            .flat_map(|s| (0..F).map(move |f| (s, f)))
            .collect();
        let got: Vec<(u16, u32)> = a.g.recs.iter().map(|r| (r.seg, r.frame)).collect();
        assert_eq!(got, want, "{ctx}: seg とフレームの並び");
        let da: Vec<u8> = a.g.timings.iter().map(|t| t.delay).collect();
        let db: Vec<u8> = b.g.timings.iter().map(|t| t.delay).collect();
        assert_eq!(
            da, db,
            "{ctx}: 両者の delay の列が違う（違うフレームで切り替えた）"
        );
        let ch = delay_changes(&a.g.timings, 3);
        if pick_on {
            assert_eq!(
                ch.iter().map(|x| x.1).collect::<Vec<_>>(),
                vec![1, 4, 2],
                "{ch:?}"
            );
            assert_eq!(ch[0].0, 3, "{ch:?}");
            let (pa, pb) = (a.np.delay_pick().unwrap(), b.np.delay_pick().unwrap());
            assert!(pa.is_host() && !pb.is_host());
            assert_eq!((pa.chosen(), pa.digits()), (Some(4), 1), "{pa:?}");
            assert_eq!((pb.chosen(), pb.digits()), (Some(2), 1), "{pb:?}");
            let (sa, sb) = (a.np.stats(), b.np.stats());
            assert_eq!(
                (sa.delay_presses, sb.delay_presses),
                (1, 0),
                "{sa:?} {sb:?}"
            );
            assert_eq!(
                (sa.lat_requested, sb.lat_requested),
                (0, 0),
                "予定の経路を使った"
            );
            let (la, lb) = (
                a.np.connected().unwrap().lockstep().stats(),
                b.np.connected().unwrap().lockstep().stats(),
            );
            assert_eq!(la.want_bound, 3, "{la:?}");
            assert_eq!((lb.wish_sent, la.wish_taken), (1, 1), "{la:?} {lb:?}");
            assert_eq!((sa.switches, sb.switches), (3, 3));
        } else {
            assert!(ch.is_empty(), "{ch:?}");
            assert_eq!(
                (a.np.stats().digit_presses, b.np.stats().digit_presses),
                (0, 0),
                "選びを持たない実行で数字キーを読んだ"
            );
            assert!(a.np.delay_pick().is_none() && b.np.delay_pick().is_none());
        }
    }
}

/// ← → はゲームの入力のまま両者に届き、ディレイは変えない。偽のゲームのワードは ← → を含む疑似乱数。
#[test]
fn arrow_keys_reach_the_game_as_they_are_and_never_change_the_delay() {
    use higanr_core::input_model::keys;
    const F: u32 = 300;
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(F, 1, 1));
    for s in [&mut a, &mut b] {
        s.np.cfg.delay_pick = true;
        s.g.digit_held = Some(0);
    }
    run(&mut a, &mut b, &clock, 20_000);
    let arrows = keys::LEFT | keys::RIGHT;
    let seen = |s: &Side| {
        s.g.recs
            .iter()
            .filter(|r| (r.p1 | r.p2) & arrows != 0)
            .count()
    };
    assert!(
        seen(&a) > 100 && seen(&b) > 100,
        "← → が語に残っていない（{} / {}）",
        seen(&a),
        seen(&b)
    );
    assert_eq!(a.g.recs, b.g.recs, "両者の列が違う");
    let ch = delay_changes(&a.g.timings, 3);
    assert!(
        ch.len() <= 1,
        "試合の始まりの推奨値のほかに遅れが替わった: {ch:?}"
    );
    assert_eq!(
        (a.np.stats().digit_presses, b.np.stats().digit_presses),
        (0, 0)
    );
}

#[test]
fn digit_keys_set_the_delay_in_the_match_and_in_the_selection_for_both_sides() {
    const F: u32 = 300;
    const K: fn(u8) -> u16 = |d| (1 << d) | crate::digit_keys::CTRL_BIT;
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(F, 1, 3));
    for s in [&mut a, &mut b] {
        s.np.cfg.delay_pick = true;
    }
    let mut sel_ticks = [0u32; 3];
    let mut rec_at_press = None;
    let mut seg_last: Vec<(u8, u8)> = Vec::new();
    let mut mid_checks: Vec<(&str, u8, u8)> = Vec::new();
    let mut slot = clock.get();
    for _ in 0..60_000u32 {
        if clock.get() < slot {
            clock.set(slot);
        }
        let played = a.g.recs.len() as u32;
        let seg_idx = (played / F).min(2) as usize;
        let in_sel = a.np.phase() == Phase::Selecting;
        if in_sel {
            sel_ticks[seg_idx] += 1;
        }
        let in_seg = a.np.phase() == Phase::Lockstep && b.np.phase() == Phase::Lockstep;
        let at = |lo: u32| (lo..lo + 3).contains(&played);
        let (mut ha, mut hb) = (Some(0u16), Some(0u16));
        if in_sel && (5..8).contains(&sel_ticks[0]) && seg_idx == 0 {
            ha = Some(K(5)); // 最初の選択の間: ホストが5
        }
        if in_seg && seg_idx == 0 && at(100) {
            hb = Some(K(2)); // マッチの途中: ゲストが2（要求）
        }
        if in_seg && seg_idx == 0 && at(200) {
            ha = Some(K(9)); // マッチの途中: ホストがauto
            rec_at_press.get_or_insert_with(|| a.np.connected().unwrap().recommend_now());
        }
        if in_sel && seg_idx == 1 && (5..8).contains(&sel_ticks[1]) && played == F {
            hb = Some(K(7)); // 2回目の選択の間: ゲストが7（要求。autoのフラグを解除する）
        }
        if in_sel && seg_idx == 2 && (5..8).contains(&sel_ticks[2]) && played == 2 * F {
            ha = Some(K(4)); // 3回目の選択の間: ホストが4
        }
        // 3マッチ目: 読み取れない間に押したキーは、そのまま押し続けても効かない。
        if in_seg && seg_idx == 2 {
            let p = played - 2 * F;
            if (50..55).contains(&p) {
                hb = Some(0);
            } else if (55..60).contains(&p) {
                hb = None; // 前面でない間に1が押された
            } else if (60..75).contains(&p) {
                hb = Some(K(1)); // 戻っても押しっぱなし → 押下ではない
            } else if (80..85).contains(&p) {
                hb = Some(1 << 6); // Ctrlなしの6 → 効かない
            }
            if (150..153).contains(&p) {
                hb = Some(K(1)); // 離して押し直した → 効く
            }
        }
        a.g.digit_held = ha;
        b.g.digit_held = hb;
        for s in [&mut a, &mut b] {
            s.g.do_frame(&mut s.np, &mut s.net);
            if s.g.done && !s.closed {
                s.np.close(ByeReason::Finished);
                s.closed = true;
            }
        }
        let now = a.g.timings.len() as u32;
        let lock = |s: &Side| s.np.connected().map(|c| c.lockstep().delay()).unwrap_or(0);
        if in_seg && seg_idx == 0 && now == 60 && mid_checks.is_empty() {
            mid_checks.push(("選択の間のホストの 5", lock(&a), lock(&b)));
        }
        if in_seg && seg_idx == 2 && now == 2 * F + 100 && mid_checks.len() == 1 {
            mid_checks.push(("読めない間をまたぐ押しっぱなし", lock(&a), lock(&b)));
        }
        if now > 0 && now.is_multiple_of(F) && seg_last.len() < (now / F) as usize {
            let last = a.g.timings.last().map(|t| t.delay).unwrap_or(0);
            let lastb = b.g.timings.last().map(|t| t.delay).unwrap_or(0);
            seg_last.push((last, lastb));
        }
        slot += FRAME_US;
        if a.np.phase() == Phase::Ended && b.np.phase() == Phase::Ended {
            break;
        }
    }
    let rec = rec_at_press
        .flatten()
        .expect("推奨値が測れている（検査の前提）");
    assert!(
        rec != 2 && rec != 5 && rec < 8,
        "検査の前提: 推奨値が他の押下の値と区別できる（{rec}）"
    );
    assert_eq!(
        seg_last,
        vec![(rec, rec), (7, 7), (1, 1)],
        "seg の最後の D: seg 0 は auto の推奨値（5 → 2 → auto）、seg 1 は選択の間のゲストの 7（auto の旗が降りる）、seg 2 は選択の間のホストの 4 → \
         読めない間をまたぐ押しっぱなしは無視 → 押し直しの 1"
    );
    assert_eq!(
        mid_checks,
        vec![
            ("選択の間のホストの 5", 5, 5),
            ("読めない間をまたぐ押しっぱなし", 4, 4)
        ],
        "選択の間のホストの 5 が最初の試合の始まりの推奨値（`begin_match`）で上書きされた、選択の間のホストの 4 が seg 2 の先頭に効かない、\
         または読めない間をまたぐ押しっぱなしが押下になった"
    );
    let (reads, presses) = (a.g.digit_reads, a.np.stats().digit_presses);
    a.g.digit_held = Some(K(3));
    a.np.digit_tick(&mut a.g);
    a.g.digit_held = Some(0);
    a.np.digit_tick(&mut a.g);
    a.g.digit_held = Some(K(3));
    a.np.digit_tick(&mut a.g);
    assert_eq!(
        (a.g.digit_reads, a.np.stats().digit_presses),
        (reads, presses),
        "ネットワークが終わった後に数字キーを読んだ"
    );
    let (sa, sb) = (a.np.stats(), b.np.stats());
    assert_eq!(
        (
            sa.digit_presses,
            sa.digit_unchanged,
            sb.digit_presses,
            sb.digit_unchanged
        ),
        (3, 0, 3, 0),
        "押下の数（ホスト 5・auto・4、ゲスト 2・7・1）"
    );
}

/// ホスト（A）で、本物の数字キーと台本の数字キーのどちらがディレイを変えるかを調べるための1回分。
/// - `real_keys`: Aが本物の数字3をマッチの5〜14 tick目に押す。最初のtickから押すと、読み取れない間からの押し続けとみなされて効かないため
/// - `scripted`: 台本の実行にする。Aがマッチに入った最初のtickに台本が数字5を1回押す
///
/// 戻り値: Aが使ったフレームごとのディレイ、Aの押下の数（`digit_presses`）、Aが`digit_keys`を読んだ回数。
fn run_with_real_digit_keys(scripted: bool, real_keys: bool) -> (Vec<u8>, u32, u64) {
    const F: u32 = 300;
    const K3: u16 = (1 << 3) | crate::digit_keys::CTRL_BIT;
    const K5: u16 = 1 << 5;
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(F, 1, 2));
    for s in [&mut a, &mut b] {
        s.np.cfg.delay_pick = true;
    }
    a.g.scripted = scripted;
    let mut slot = clock.get();
    let mut script_sent = false;
    let mut lock_ticks = 0u32;
    for _ in 0..60_000u32 {
        if clock.get() < slot {
            clock.set(slot);
        }
        a.g.digit_held = if !real_keys {
            None
        } else if (5..15).contains(&lock_ticks) {
            Some(K3)
        } else {
            Some(0)
        };
        if a.np.phase() == Phase::Lockstep {
            lock_ticks += 1;
        }
        if scripted && !script_sent && a.np.phase() == Phase::Lockstep {
            a.g.script_press = Some(K5);
            script_sent = true;
        }
        for s in [&mut a, &mut b] {
            s.g.do_frame(&mut s.np, &mut s.net);
            if s.g.done && !s.closed {
                s.np.close(ByeReason::Finished);
                s.closed = true;
            }
        }
        slot += FRAME_US;
        if a.np.phase() == Phase::Ended && b.np.phase() == Phase::Ended {
            break;
        }
    }
    let delays = a.g.timings.iter().map(|t| t.delay).collect();
    (delays, a.np.stats().digit_presses, a.g.digit_reads)
}

#[test]
fn a_scripted_run_never_reads_the_real_digit_keys() {
    let (d_keys, presses_keys, reads_keys) = run_with_real_digit_keys(true, true);
    let (d_none, presses_none, reads_none) = run_with_real_digit_keys(true, false);
    assert_eq!(reads_keys, 0, "台本の実行で本物のキーを読んだ");
    assert_eq!(
        reads_none, 0,
        "台本の実行で本物のキーを読んだ（押していない形）"
    );
    assert_eq!(
        presses_none, 1,
        "検査の前提: 台本の段の押下（数字 5）が 1 回効く"
    );
    assert_eq!(
        presses_keys, presses_none,
        "台本の実行で本物のキーの押下が増えた"
    );
    assert_eq!(d_keys, d_none, "台本の実行で本物のキーが D を替えた");
    let (d_plain, presses_plain, reads_plain) = run_with_real_digit_keys(false, true);
    assert!(reads_plain > 0, "台本の無い実行で本物のキーを読まない");
    assert_eq!(
        presses_plain, 1,
        "台本の無い実行で、押した瞬間の本物の数字 3 が効かない"
    );
    assert_ne!(
        d_plain, d_none,
        "台本の無い実行で本物のキーが D を替えない（読まれていない）"
    );
}

#[test]
fn the_plan_wins_over_the_pick_and_the_connected_line_shows_the_role_and_the_live_value() {
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(200, 1, 1));
    a.np.cfg.lat_plan = LatPlan::new(&[(50, 6)]).unwrap();
    for s in [&mut a, &mut b] {
        s.np.cfg.delay_pick = true;
    }
    let mut seen_live = false;
    let mut slot = clock.get();
    for _ in 0..40_000 {
        if clock.get() < slot {
            clock.set(slot);
        }
        for s in [&mut a, &mut b] {
            s.g.do_frame(&mut s.np, &mut s.net);
            if s.g.done && !s.closed {
                s.np.close(ByeReason::Finished);
                s.closed = true;
            }
        }
        slot += FRAME_US;
        if a.np.phase() == Phase::Lockstep && b.np.phase() == Phase::Lockstep {
            let (ca, _) = a.np.ui_conn(0);
            let (cb, _) = b.np.ui_conn(0);
            let ls = a.np.connected().unwrap().lockstep();
            let live = ls.delay();
            // 画面に出すのはネットワーク側の目標（`Connected::shown_delay`）。切替が決まってから使うまでの数フレームは新しい値を先に出す。
            // そのため今のディレイか、まだ使っていない切替の値のどちらかと同じならよい。
            // 接続時の取り決め（AGREE）の値のまま変わらない不具合は下の`seen_live`で見つける。
            let shown = [Some(live), ls.pending_switch().map(|sw| sw.delay)];
            assert!(
                shown.iter().flatten().any(|&d| ca
                    == Conn::Connected {
                        seat: Seat::P2,
                        host: true,
                        shape: Some((higanr_core::wire::Mode::Delay, d)),
                        watch_off: false,
                    }),
                "{ca:?} / 今 {live} / 使う前の切替 {:?}",
                ls.pending_switch()
            );
            assert!(matches!(
                cb,
                Conn::Connected {
                    host: false,
                    seat: Seat::P1,
                    ..
                }
            ));
            seen_live |= live == 6;
        }
        if a.g.done && b.g.done && a.np.phase() == Phase::Ended && b.np.phase() == Phase::Ended {
            break;
        }
    }
    assert!(seen_live, "切り替えた後の値をつながった行で見ていない");
    assert!(a.np.delay_pick().is_none(), "予定のある実行で選びを作った");
    let ch = delay_changes(&a.g.timings, 3);
    assert_eq!(
        ch.iter().map(|x| x.1).collect::<Vec<_>>(),
        vec![6],
        "{ch:?}"
    );
}

#[test]
fn the_match_hands_the_input_round_trip_to_the_net_without_the_peers_hold() {
    // 仮のネットワークは片道2 ms。相手が次のフレームまで持っていた時間を引いた往復は4 ms前後になる（ミリ秒の切り捨てで ±1）。
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(120, 1, 1));
    run(&mut a, &mut b, &clock, 4_000);
    for s in [&a, &b] {
        let d = s.net.delay_last.expect("往復の要約を渡していない");
        assert!(s.net.delay_notes > 100, "渡した回数 {}", s.net.delay_notes);
        assert!(d.queue_ms <= 2, "詰まっていないのに延びた: {d:?}");
        // 仮のネットワークのPONGは相手の定期処理まで返らない。INPUTの時刻から求めた往復でないとこの範囲に入らない。
        assert!((3..=5).contains(&d.base_ms), "ふだんの往復 {d:?}");
    }
}

/// 観戦者への送信の処理に渡す自分の上りの速度は、接続時に相手が測った値。ホストの決め方を使わない接続では0（分からない）。
#[test]
fn the_match_hands_the_own_uplink_measured_by_the_peer_to_the_net() {
    use higanr_core::host_pick::Setup;
    let setup = |up| Setup {
        fake_up: Some(up),
        ..Setup::new(higanr_core::nat::NatMark::UNKNOWN)
    };
    let pick = Some([setup(111_000), setup(222_000)]);
    let (mut a, mut b, clock) =
        pair_picking(CheckSource::InputDigest, games(120, 1, 1), 2, 3, pick);
    run(&mut a, &mut b, &clock, 4_000);
    assert_eq!(a.net.host_uplink_last, 222_000, "A の上りは B が測った値");
    assert_eq!(b.net.host_uplink_last, 111_000, "B の上りは A が測った値");
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(120, 1, 1));
    a.net.host_uplink_last = 1;
    run(&mut a, &mut b, &clock, 4_000);
    assert_eq!(a.net.host_uplink_last, 0, "測らない接続で値を渡した");
}

#[test]
fn the_ping_is_the_round_trip_even_when_the_pump_is_late() {
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(30, 1, 1));
    let rtt = |s: &Side| s.np.connected().and_then(|c| c.liveness().rtt_ms());
    let counters = |s: &Side| {
        s.np.connected()
            .map(|c| c.liveness().counters())
            .unwrap_or_default()
    };
    for _ in 0..3_000 {
        clock.set(clock.get() + 1_000);
        a.np.tend(&mut a.net);
        b.np.tend(&mut b.net);
        if rtt(&a).is_some() && rtt(&b).is_some() {
            break;
        }
    }
    for s in [&a, &b] {
        let r = rtt(s).expect("往復が測れていない（検査の前提）");
        assert!((4..=5).contains(&r), "1 ms ごとに手入れした往復 {r} ms");
    }
    let before = counters(&a).pings_sent;
    for _ in 0..2_000 {
        if counters(&a).pings_sent != before {
            break;
        }
        clock.set(clock.get() + 1_000);
        a.np.tend(&mut a.net);
        b.np.tend(&mut b.net);
    }
    assert_eq!(counters(&a).pings_sent, before + 1, "次の PING が出ない");
    let pongs = counters(&a).pongs_received;
    for _ in 0..20 {
        clock.set(clock.get() + 1_000);
        b.np.tend(&mut b.net);
    }
    a.np.tend(&mut a.net);
    assert_eq!(counters(&a).pongs_received, pongs + 1, "PONG を 1 通受けた");
    let r = rtt(&a).unwrap();
    assert!(
        (4..=5).contains(&r),
        "手入れが 20 ms 遅れた側の往復 {r} ms（遅れが足されている）"
    );
}

// ---- フレームの始まりの待ち（相手の入力ワードを待つ。`NetPlay::head_wait`）----

/// 始まりの待ちの結果ごとの回数（1台分）。
#[derive(Debug, Default)]
struct HeadTally {
    off: u32,
    ready: u32,
    arrived: u32,
    capped: u32,
    ended: u32,
    /// 始まりの待ちの中で起きた確保と解放の回数。0のはず。
    allocs: u64,
}

/// `run`と同じ回し方で、各tickの最初に始まりの待ちを呼ぶ（本物のdo_frameの先頭と同じ順）。
/// 呼ぶたびに時計の進みが結果と合うかを見る。`Off`・`Ready`は0、`Arrived(w)`は`w`、`Capped(w)`は上限ちょうど。
/// 戻り値: 渡した2台それぞれの結果の回数。
fn head_run(
    a: &mut Side,
    b: &mut Side,
    clock: &std::cell::Cell<u64>,
    max_ticks: u32,
) -> [HeadTally; 2] {
    let mut tally = [HeadTally::default(), HeadTally::default()];
    let mut slot = clock.get();
    let mut after_end = 0;
    for _ in 0..max_ticks {
        if clock.get() < slot {
            clock.set(slot);
        }
        for (s, t) in [&mut *a, &mut *b].into_iter().zip(tally.iter_mut()) {
            let cap = s.np.cfg.head_wait_cap_us;
            let (c0, n0) = (clock.get(), crate::test_alloc::count());
            let r = s.np.head_wait(&mut s.net);
            t.allocs += crate::test_alloc::count() - n0;
            let dt = clock.get() - c0;
            match r {
                HeadWait::Off => {
                    t.off += 1;
                    assert_eq!(dt, 0, "待たない形で時計が進んだ");
                }
                HeadWait::Ready => {
                    t.ready += 1;
                    assert_eq!(dt, 0, "もう届いているのに時計が進んだ");
                }
                HeadWait::Arrived(w) => {
                    t.arrived += 1;
                    assert_eq!(u64::from(w), dt, "届くまでの時間と時計の進みが違う");
                    assert!(w > 0 && w < cap, "上限の中で届いたはず: {w} / {cap}");
                }
                HeadWait::Capped(w) => {
                    t.capped += 1;
                    assert_eq!((u64::from(w), dt), (u64::from(cap), u64::from(cap)));
                }
                HeadWait::Ended(_) => t.ended += 1,
            }
            s.g.do_frame(&mut s.np, &mut s.net);
            if s.g.done && !s.closed {
                s.np.close(ByeReason::Finished);
                s.closed = true;
            }
        }
        slot += FRAME_US;
        if a.np.phase() == Phase::Ended && b.np.phase() == Phase::Ended {
            after_end += 1;
            if after_end > 30 {
                return tally;
            }
        }
    }
    panic!("{max_ticks} tick で終わらない");
}

/// B → Aの片道の遅れ。Aだけが毎フレーム3 ms待ち、Bは待たない形を作る。使うときはBを先に回し、A → Bは速いままにする。
///
/// 5フレーム + 3 msにした理由:
/// - ディレイ3でA → Bが速いと、BはAの2フレーム先で釣り合う
/// - Aがフレームfで使うワードは、Bがフレーム f − 3 で送ったもの。時刻にするとAより5フレーム前になる
/// - 片道がその5フレームより3 ms長いので、Aのフレームが始まって3 ms後に届く
///
/// 2台は1本のスレッドで順に回すので、先に回す側の送る時刻は後に回す側の待ちに影響されない。
/// Aを先に回したり両方向を遅らせたりすると、待ちが毎フレーム積み上がって上限に当たる（仮のネットワークの作りのせい）。
const LATE_ONE_WAY_US: u64 = 5 * FRAME_US + 3_000;

#[test]
fn head_wait_moves_the_wait_before_the_input_and_never_changes_the_frames() {
    const F: u32 = 120;
    let run_with = |cap: u32| {
        let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(F, 1, 1));
        b.net.delay_us = LATE_ONE_WAY_US;
        for s in [&mut a, &mut b] {
            s.np.cfg.head_wait_cap_us = cap;
        }
        let [tb, ta] = head_run(&mut b, &mut a, &clock, 20_000);
        (a, b, [ta, tb])
    };
    let (a0, b0, t0) = run_with(0);
    let (a1, b1, t1) = run_with(HEAD_WAIT_CAP_US);
    assert_eq!(a0.g.recs.len(), F as usize);
    assert_eq!(a0.g.recs, b0.g.recs);
    assert_eq!(a1.g.recs, b1.g.recs);
    assert_eq!(
        a1.g.recs, a0.g.recs,
        "先頭の待ちで確定した入力の列が変わった"
    );
    let p1: Vec<u16> = a1.g.recs.iter().map(|r| r.p1).collect();
    let p2: Vec<u16> = a1.g.recs.iter().map(|r| r.p2).collect();
    assert_eq!(p1, expected(SEED_B, 1, F, 3));
    assert_eq!(p2, expected(SEED_A, 1, F, 3));
    let sum = |s: &Side, f: fn(&FrameTiming) -> u32| -> u64 {
        s.g.timings.iter().map(|t| u64::from(f(t))).sum()
    };
    let (wait_us, head_us) = (
        |t: &FrameTiming| t.wait_us,
        |t: &FrameTiming| t.head_wait_us,
    );
    for (s, t) in [(&a0, &t0[0]), (&b0, &t0[1])] {
        assert_eq!(
            (t.arrived, t.capped, t.ready, t.ended),
            (0, 0, 0, 0),
            "{t:?}"
        );
        assert_eq!(s.np.stats().head_waits, 0);
        assert_eq!(sum(s, head_us), 0);
    }
    assert!(
        sum(&a0, wait_us) > 40 * 1_000,
        "切った実行で A の入力の後の待ちが起きていない（検査が素通り）: {} µs",
        sum(&a0, wait_us)
    );
    let (st, t) = (a1.np.stats(), &t1[0]);
    assert!(t.arrived > 40, "先頭で待たない: {t:?}");
    assert_eq!((t.capped, t.ended), (0, 0), "{t:?}");
    assert_eq!(st.head_waits, u64::from(t.arrived), "{st:?}");
    assert_eq!(st.head_wait_caps, 0);
    assert_eq!(
        st.head_wait_us_total,
        sum(&a1, head_us),
        "数えと欄の合計が違う（待った tick を使わずに捨てていない前提）"
    );
    assert!(sum(&a1, head_us) > 40 * 1_000, "{} µs", sum(&a1, head_us));
    assert!(
        sum(&a1, wait_us) * 4 < sum(&a1, head_us),
        "待ちが先頭へ移っていない: 先頭 {} µs / 入力の後 {} µs",
        sum(&a1, head_us),
        sum(&a1, wait_us)
    );
    assert_eq!(t.allocs, 0, "先頭の待ちが確保した");
    let (before, after) = (sum(&a0, wait_us), sum(&a1, head_us) + sum(&a1, wait_us));
    eprintln!(
        "A（{F} フレーム）: 切った実行の入力の後の待ち {before} µs / 入れた実行の先頭の待ち {} µs + 入力の後の待ち {} µs（先頭で待った {} 回）",
        sum(&a1, head_us),
        sum(&a1, wait_us),
        t.arrived
    );
    assert!(
        after * 2 > before && after < before * 2,
        "待ちの合計が変わりすぎ: 切った実行 {before} µs / 入れた実行 {after} µs"
    );
    let (on_log, off_log) = (
        crate::net_watch::NetStatus::new(),
        crate::net_watch::NetStatus::new(),
    );
    on_log.publish(&a1.np, false);
    off_log.publish(&a0.np, false);
    let want = format!(
        "先頭で待つ: 有効（上限 {HEAD_WAIT_CAP_US} µs。ウィンドウ（b-spin / b）は格子の後、フルスクリーン（ゲーム自身の時計）はゲームがフレームを始める見込みの回だけ。rollback のモードでは待たない）/ 先頭で待った回 {} / 合計 {} µs / 上限に当たった回 0",
        st.head_waits, st.head_wait_us_total
    );
    assert!(
        on_log.timing_text().contains(&want),
        "{}",
        on_log.timing_text()
    );
    assert!(
        off_log.timing_text().contains("先頭で待つ: 無効"),
        "{}",
        off_log.timing_text()
    );
    // 待たなくてよいBは、始まりの待ちを有効にしても遅くならない。
    // 待つことがあるのはマッチの最初の1回だけ。先に始まったBが、読み込みで遅れているAの最初のワードを待つ。
    // 上限で戻った後は描画だけのフレームになるので、重ねて待たない。
    let tb = &t1[1];
    assert_eq!((tb.arrived, tb.ended), (0, 0), "{tb:?}");
    assert!(
        tb.capped <= 1,
        "B が先頭で何度も待った（上限に当たり続けた）: {tb:?}"
    );
    assert_eq!(
        sum(&b1, head_us),
        0,
        "B の使ったフレームに先頭の待ちが付いた"
    );
    assert!(
        tb.allocs == 0 && tb.ready > 40,
        "B は届いている形で走った: {tb:?}"
    );
}

/// マッチの途中まで進めた2台。ディレイは両方とも`lat`。Aの次のtickが始まる手前で返す。
/// 戻り値: (A, B, 時計, 次のtickの始まりの時刻)。
fn mid_match(lat: u8) -> (Side, Side, std::rc::Rc<std::cell::Cell<u64>>, u64) {
    let (mut a, mut b, clock) = pair_lat(CheckSource::InputDigest, games(1_000, 1, 1), lat, lat);
    let mut slot = clock.get();
    for _ in 0..5_000 {
        if clock.get() < slot {
            clock.set(slot);
        }
        for s in [&mut a, &mut b] {
            s.g.do_frame(&mut s.np, &mut s.net);
        }
        slot += FRAME_US;
        if a.g.recs.len() >= 20 && b.g.recs.len() >= 20 {
            break;
        }
    }
    assert!(a.g.recs.len() >= 20, "試合の中へ入れない");
    assert!(a.np.phase() == Phase::Lockstep && b.np.phase() == Phase::Lockstep);
    if clock.get() < slot {
        clock.set(slot);
    }
    (a, b, clock, slot)
}

#[test]
fn head_wait_waits_only_for_a_missing_word_up_to_the_cap_once_per_tick() {
    let (mut a, mut b, clock, slot) = mid_match(2);
    for s in [&mut a, &mut b] {
        s.np.cfg.head_wait_cap_us = HEAD_WAIT_CAP_US;
    }
    let t0 = clock.get();
    let reads0 = a.g.local_reads;
    assert_eq!(a.np.head_wait(&mut a.net), HeadWait::Ready);
    assert_eq!(clock.get(), t0, "届いているのに時計が進んだ");
    assert_eq!(a.np.stats().head_waits, 0);
    assert_eq!(a.g.local_reads, reads0, "先頭は自分の入力を取らない");
    let cap = u64::from(HEAD_WAIT_CAP_US);
    let mut stalled_at = None;
    let mut at = slot;
    for i in 0..10 {
        clock.set(clock.get().max(at));
        let before = clock.get();
        let r = a.np.head_wait(&mut a.net);
        let act = {
            a.g.begin();
            let act = a.np.on_input(&mut a.g, &mut a.net);
            a.g.after(act, &mut a.np);
            act
        };
        if matches!(r, HeadWait::Capped(_)) {
            assert_eq!(r, HeadWait::Capped(HEAD_WAIT_CAP_US));
            assert!(clock.get() - before >= cap, "上限より短い");
            assert_eq!(
                act,
                Action::RenderOnly,
                "上限の後は入力の地点の待ちに任せる"
            );
            assert_eq!(a.np.stats().head_wait_caps, 1);
            assert_eq!(a.np.stats().head_waits, 1);
            stalled_at = Some(i);
            break;
        }
        assert!(
            matches!(r, HeadWait::Ready),
            "B を止めている間、語が残っている tick は待たない: {r:?}（{i} tick 目）"
        );
        at += FRAME_US;
    }
    let stalled_at = stalled_at.expect("B を止めても A が待たなかった（検査が待つ形にならない）");
    assert!(
        stalled_at >= 1,
        "最初の tick から待った（先の語が残っていない）"
    );
    let t1 = clock.get();
    assert_eq!(a.np.head_wait(&mut a.net), HeadWait::Off);
    assert_eq!(clock.get(), t1, "描画だけのフレームの後の先頭で待った");
    assert_eq!(a.np.stall_run, 1, "A が止まっていない（検査の前提）");
    a.np.stall_run = 0;
    a.np.cfg.head_wait_cap_us = 0;
    let t2 = clock.get();
    assert_eq!(a.np.head_wait(&mut a.net), HeadWait::Off);
    assert_eq!(clock.get(), t2, "上限 0 なのに待った");
    a.np.cfg.head_wait_cap_us = HEAD_WAIT_CAP_US;
    assert_eq!(
        a.np.head_wait(&mut a.net),
        HeadWait::Capped(HEAD_WAIT_CAP_US)
    );
    assert_eq!(clock.get(), t2 + cap);
    assert_eq!(
        a.np.head_wait(&mut a.net),
        HeadWait::Off,
        "同じ tick で 2 回待った"
    );
}

/// Bを止めてAだけを回し、Aが次に要るBのワードがない状態（`remote_ready`がfalse）まで進める。その間は始まりの待ちを無効にする。
/// 最後のtickは待ち切れずに描画だけのフレームになっていることがあるので、`stall_run`を0に戻して返す。
///
/// `switch`: (何tick回した後に要求するか, 要求するディレイ)。
/// 切替を使い始めるのは、要求したtickのフレーム + 前のディレイ。Aがそこまで進まずに止まるように、Bのワードの残りがそれより少なくなってから要求する。
///
/// 戻り値: 次のtickの始まりの時刻。
fn stall_a_alone(
    a: &mut Side,
    clock: &std::cell::Cell<u64>,
    mut at: u64,
    switch: Option<(u32, u8)>,
) -> u64 {
    let cap = a.np.cfg.head_wait_cap_us;
    a.np.cfg.head_wait_cap_us = 0;
    let mut missing = false;
    for i in 0..10 {
        if let Some((after, target)) = switch
            && i == after
        {
            a.np.link
                .connected_mut()
                .expect("繋がっている")
                .request_delay(target)
                .expect("A はホスト");
        }
        clock.set(clock.get().max(at));
        a.g.begin();
        let act = a.np.on_input(&mut a.g, &mut a.net);
        a.g.after(act, &mut a.np);
        at += FRAME_US;
        if a.np
            .link
            .connected()
            .is_some_and(|c| !c.lockstep().remote_ready())
        {
            missing = true;
            break;
        }
    }
    assert!(missing, "B を止めても A の要る語が尽きない（検査の前提）");
    a.np.stall_run = 0;
    a.np.cfg.head_wait_cap_us = cap;
    clock.set(clock.get().max(at));
    clock.get() + FRAME_US
}

#[test]
fn head_wait_is_subtracted_from_the_input_budget_so_the_render_only_frame_is_not_later() {
    let run = |cap: u32| {
        let (mut a, _b, clock, slot) = mid_match(2);
        stall_a_alone(&mut a, &clock, slot, None);
        a.np.cfg.head_wait_cap_us = cap;
        let t0 = clock.get();
        let r = a.np.head_wait(&mut a.net);
        a.g.begin();
        let act = a.np.on_input(&mut a.g, &mut a.net);
        a.g.after(act, &mut a.np);
        (r, act, clock.get() - t0, a.np.stats().head_wait_caps)
    };
    let (r0, act0, d0, caps0) = run(0);
    let (r1, act1, d1, caps1) = run(HEAD_WAIT_CAP_US);
    assert_eq!((r0, caps0), (HeadWait::Off, 0));
    assert_eq!(
        (r1, caps1),
        (HeadWait::Capped(HEAD_WAIT_CAP_US), 1),
        "先頭で上限まで待つ形になっていない（検査が素通り）"
    );
    assert_eq!((act0, act1), (Action::RenderOnly, Action::RenderOnly));
    assert_eq!(
        d0,
        u64::from(WAIT_BUDGET_US),
        "切った実行の待ちが予算と違う"
    );
    assert_eq!(
        d1, d0,
        "先頭で待った分を予算から引いていない（描画だけのフレームへ進むのが遅れる）"
    );
}

#[test]
fn head_wait_ends_when_the_peer_finishes_or_the_net_ends_during_the_wait() {
    for (reason, ends_phase) in [(ByeReason::Finished, false), (ByeReason::Cancelled, true)] {
        for in_wait in [false, true] {
            let (mut a, mut b, clock, slot) = mid_match(2);
            stall_a_alone(&mut a, &clock, slot, None);
            a.np.cfg.head_wait_cap_us = HEAD_WAIT_CAP_US;
            b.np.close(reason);
            b.np.tend(&mut b.net);
            if !in_wait {
                clock.set(clock.get() + 2_500);
            }
            let (t0, waits0) = (clock.get(), a.np.stats().head_waits);
            let r = a.np.head_wait(&mut a.net);
            let dt = clock.get() - t0;
            let ctx = format!("{reason:?} / 待つ間に届く = {in_wait}");
            if in_wait {
                assert_eq!(r, HeadWait::Ended(2_000), "{ctx}");
                assert_eq!(dt, 2_000, "{ctx}");
                assert_eq!(a.np.stats().head_waits, waits0 + 1, "{ctx}");
                assert_eq!(a.np.stats().head_wait_caps, 0, "{ctx}");
                assert_eq!(a.np.head_wait_pending_us, 2_000, "{ctx}");
            } else {
                assert_eq!(r, HeadWait::Ended(0), "{ctx}");
                assert_eq!(dt, 0, "{ctx}: 届いているのに待った");
                assert_eq!(a.np.stats().head_waits, waits0, "{ctx}");
                assert_eq!(a.np.head_wait_pending_us, 0, "{ctx}");
            }
            assert_eq!(
                a.np.phase() == Phase::Ended,
                ends_phase,
                "{ctx}: 終わりの種類（ネットワークが終わったか・相手の終了を覚えただけか）"
            );
            for _ in 0..3 {
                a.g.begin();
                let act = a.np.on_input(&mut a.g, &mut a.net);
                a.g.after(act, &mut a.np);
            }
            assert_eq!(a.np.phase(), Phase::Ended, "{ctx}: 終わらない");
            assert_eq!(a.np.end(), Some(End::PeerBye(reason)), "{ctx}");
        }
    }
}

#[test]
fn head_wait_is_off_while_a_switch_to_delay_zero_is_pending() {
    let run = |target: u8| {
        let (mut a, _b, clock, slot) = mid_match(2);
        stall_a_alone(&mut a, &clock, slot, Some((2, target)));
        a.np.cfg.head_wait_cap_us = HEAD_WAIT_CAP_US;
        let pending =
            a.np.link
                .connected()
                .and_then(|c| c.lockstep().pending_switch())
                .map(|sw| sw.delay);
        let t0 = clock.get();
        let r = a.np.head_wait(&mut a.net);
        (pending, r, clock.get() - t0)
    };
    let (p0, r0, d0) = run(0);
    assert_eq!(p0, Some(0), "切替が控えに無い（検査の前提）");
    assert_eq!(r0, HeadWait::Off, "0 への切替を控えているのに待った");
    assert_eq!(d0, 0);
    let (p3, r3, d3) = run(3);
    assert_eq!(p3, Some(3), "切替が控えに無い（検査の前提）");
    assert_eq!(
        r3,
        HeadWait::Capped(HEAD_WAIT_CAP_US),
        "対照: 先が 0 でない切替では待つ形のまま"
    );
    assert_eq!(d3, u64::from(HEAD_WAIT_CAP_US));
}

#[test]
fn head_wait_never_waits_at_delay_zero_or_outside_lockstep() {
    const F: u32 = 80;
    let run_with = |cap: u32| {
        let (mut a, mut b, clock) = pair_lat(CheckSource::InputDigest, games(F, 1, 1), 0, 0);
        a.net.delay_us = LATE_ONE_WAY_US;
        b.net.delay_us = LATE_ONE_WAY_US;
        for s in [&mut a, &mut b] {
            s.np.cfg.head_wait_cap_us = cap;
        }
        let t = head_run(&mut a, &mut b, &clock, 20_000);
        (a, b, t)
    };
    let (a0, _b0, _t0) = run_with(0);
    let (a1, b1, t1) = run_with(HEAD_WAIT_CAP_US);
    assert_eq!(
        a0.np.agreed_mode(),
        Some((Mode::Delay, 0)),
        "検査の前提: 遅れ 0"
    );
    assert_eq!(a1.g.recs.len(), F as usize);
    assert_eq!(a1.g.recs, a0.g.recs, "遅れ 0 で先頭の待ちが列を変えた");
    assert_eq!(a1.g.recs, b1.g.recs);
    for (s, t) in [(&a1, &t1[0]), (&b1, &t1[1])] {
        assert_eq!(
            (t.arrived, t.capped, t.ready, t.ended),
            (0, 0, 0, 0),
            "遅れ 0 で待った / 待つ形と見た: {t:?}"
        );
        assert!(t.off > F, "先頭の待ちを呼んでいない");
        assert_eq!(s.np.stats().head_waits, 0);
        assert!(s.g.timings.iter().all(|t| t.head_wait_us == 0));
    }
}

#[test]
fn head_wait_is_off_before_the_match() {
    let (mut a, b, clock) = pair(CheckSource::InputDigest, games(30, 1, 1));
    a.np.cfg.head_wait_cap_us = HEAD_WAIT_CAP_US;
    assert_eq!(a.np.phase(), Phase::Unconnected);
    let t0 = clock.get();
    assert_eq!(a.np.head_wait(&mut a.net), HeadWait::Off);
    assert_eq!(clock.get(), t0);
    assert_eq!(b.np.phase(), Phase::Unconnected);
}

// ---- 同期ズレでマッチを止める ----

fn tick_both(a: &mut Side, b: &mut Side, clock: &std::cell::Cell<u64>) -> (Action, Action) {
    clock.set(clock.get() + FRAME_US);
    let ra = a.g.do_frame(&mut a.np, &mut a.net);
    let rb = b.g.do_frame(&mut b.np, &mut b.net);
    (ra, rb)
}

fn stopped_pair() -> (Side, Side, std::rc::Rc<std::cell::Cell<u64>>) {
    let (ga, gb) = games(300, 1, 1);
    let (mut a, mut b, clock) = pair(CheckSource::Game, (ga, gb));
    a.g.corrupt_at = Some(40);
    for k in 0..5_000 {
        tick_both(&mut a, &mut b, &clock);
        if a.np.is_stopped() && b.np.is_stopped() {
            return (a, b, clock);
        }
        assert!(k < 4_999, "止まらない: {:?} / {:?}", a.np.end(), b.np.end());
    }
    unreachable!()
}

#[test]
fn a_check_mismatch_stops_the_match_on_both_sides_and_the_game_stays_frozen() {
    let (mut a, mut b, clock) = stopped_pair();
    for (who, s) in [("A", &a), ("B", &b)] {
        assert_eq!(s.np.phase(), Phase::Ended, "{who}");
        assert_eq!(s.np.ui_conn(0).0, Conn::Desynced, "{who}");
        assert!(s.np.stop_flags() & 1 != 0, "{who}: 止めた印が無い");
    }
    let found = [&a, &b]
        .iter()
        .filter(|s| matches!(s.np.end(), Some(End::Desync { .. })))
        .count();
    assert!(found >= 1, "{:?} / {:?}", a.np.end(), b.np.end());
    let frozen = |s: &Side| (s.g.rng, s.g.recs.len(), s.g.local, s.g.zero);
    let (fa, fb) = (frozen(&a), frozen(&b));
    let (ra, rb) = (a.g.render_only, b.g.render_only);
    let (ta, tb) = (a.np.stats().stop_ticks, b.np.stats().stop_ticks);
    for _ in 0..120 {
        let (xa, xb) = tick_both(&mut a, &mut b, &clock);
        assert_eq!((xa, xb), (Action::RenderOnly, Action::RenderOnly));
    }
    assert_eq!(
        (frozen(&a), frozen(&b)),
        (fa, fb),
        "止めた後にゲームが動いた"
    );
    for (who, s) in [("A", &a), ("B", &b)] {
        assert!(
            !s.np.relink_due(10_000_000, (SCENE_MENU, 0), 0),
            "{who}: 止めている間に片づけた"
        );
    }
    assert_eq!(
        (a.g.render_only - ra, b.g.render_only - rb),
        (120, 120),
        "描画だけのフレームの数"
    );
    assert_eq!(
        (a.np.stats().stop_ticks - ta, b.np.stats().stop_ticks - tb),
        (120, 120),
        "本ログの「止めた間の描画だけのフレーム」が合わない"
    );
    assert_eq!(a.np.stats().stop_played, a.np.stats().played);
    let st = crate::net_watch::NetStatus::new();
    st.publish(&a.np, false);
    let snap = st.snapshot();
    let line = snap.stop_line().expect("止めた行が無い");
    assert!(
        line.contains("マッチを止めました")
            && line.contains("delay 方式")
            && line.contains("まだ止めている"),
        "{line}"
    );
    assert!(
        snap.text().contains("マッチを止めました"),
        "{}",
        snap.text()
    );
}

#[test]
fn a_peer_desync_bye_stops_this_side_too_and_the_spectators_get_the_end() {
    let (ga, gb) = games(300, 1, 1);
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, (ga, gb));
    let ring = std::sync::Arc::new(crate::spectate_ring::SpectateRing::with_len(1 << 16));
    a.np.set_spectate(std::sync::Arc::clone(&ring));
    for k in 0..2_000 {
        tick_both(&mut a, &mut b, &clock);
        if a.g.recs.len() >= 10 && b.g.recs.len() >= 10 {
            break;
        }
        assert!(k < 1_999, "試合に入らない");
    }
    assert_eq!(
        (a.np.phase(), b.np.phase()),
        (Phase::Lockstep, Phase::Lockstep)
    );
    let chk = |rng_state| Check {
        seg: 0,
        frame: 30,
        rng_state,
        rng_count: 7,
        life_1p: 10,
        life_2p: 10,
    };
    a.np.desync(chk(1), chk(2));
    for _ in 0..60 {
        tick_both(&mut a, &mut b, &clock);
    }
    assert_eq!(
        b.np.end(),
        Some(End::PeerBye(ByeReason::Desync)),
        "相手へ BYE(同期ズレ) が届いていない"
    );
    assert!(b.np.is_stopped() && a.np.is_stopped());
    assert_eq!(a.np.stop_flags(), 1, "見つけた側に bit2 が付いた");
    assert_eq!(b.np.stop_flags(), 1 | 4, "知らされた側に bit2 が付かない");
    assert_eq!(b.np.ui_conn(0).0, Conn::Desynced);
    let (ra, rb) = (a.g.render_only, b.g.render_only);
    for _ in 0..30 {
        let (xa, xb) = tick_both(&mut a, &mut b, &clock);
        assert_eq!((xa, xb), (Action::RenderOnly, Action::RenderOnly));
    }
    assert_eq!((a.g.render_only - ra, b.g.render_only - rb), (30, 30));
    let mut last = None;
    while let Some(p) = ring.pop() {
        last = Some(p.rec);
    }
    assert_eq!(last, Some(Record::End(ByeReason::Desync)));
    let st = crate::net_watch::NetStatus::new();
    st.publish(&b.np, false);
    let line = st.snapshot().stop_line().unwrap();
    assert!(line.contains("相手の BYE(同期ズレ) を受けた"), "{line}");
}

#[test]
fn esc_returns_a_stopped_match_to_local_only_after_the_key_was_seen_up() {
    let (ga, gb) = games(300, 1, 1);
    let (mut a, mut b, clock) = pair(CheckSource::Game, (ga, gb));
    a.g.corrupt_at = Some(40);
    a.g.esc_down = true;
    for k in 0..5_000 {
        tick_both(&mut a, &mut b, &clock);
        if a.np.is_stopped() && b.np.is_stopped() {
            break;
        }
        assert!(k < 4_999);
    }
    let local0 = a.g.local;
    for _ in 0..10 {
        let (xa, _) = tick_both(&mut a, &mut b, &clock);
        assert_eq!(xa, Action::RenderOnly, "押したまま止まった瞬間に戻った");
    }
    assert_eq!(a.g.local, local0);
    a.g.esc_down = false;
    for _ in 0..3 {
        let (xa, _) = tick_both(&mut a, &mut b, &clock);
        assert_eq!(xa, Action::RenderOnly, "Esc を離しただけで戻った");
    }
    assert!(a.np.is_stopped());
    a.g.esc_down = true;
    let (xa, xb) = tick_both(&mut a, &mut b, &clock);
    assert_eq!((xa, xb), (Action::Local, Action::RenderOnly));
    assert!(!a.np.is_stopped());
    assert_eq!(a.np.stop_flags() & 3, 3, "戻った印");
    assert_eq!(a.np.ui_conn(0).0, Conn::Finished);
    assert!(b.np.is_stopped(), "相手の側まで戻った");
    for _ in 0..5 {
        let (xa, _) = tick_both(&mut a, &mut b, &clock);
        assert_eq!(xa, Action::Local, "戻った後に止め直した");
    }
    assert!(a.np.relink_due(10_000_000, (SCENE_MENU, 0), 0));
    assert!(!b.np.relink_due(10_000_000, (SCENE_MENU, 0), 0));
    let st = crate::net_watch::NetStatus::new();
    st.publish(&a.np, false);
    let line = st.snapshot().stop_line().unwrap();
    assert!(line.contains("Esc で戻った"), "{line}");
}

#[test]
fn a_desync_outside_the_match_does_not_stop_anything() {
    let (ga, gb) = games(300, 1, 1);
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, (ga, gb));
    for k in 0..2_000 {
        tick_both(&mut a, &mut b, &clock);
        if a.np.phase() == Phase::Selecting {
            break;
        }
        assert!(k < 1_999, "選択に入らない");
    }
    let chk = Check {
        seg: 0,
        frame: 0,
        rng_state: 1,
        rng_count: 0,
        life_1p: 10,
        life_2p: 10,
    };
    a.np.desync(chk, chk);
    assert!(!a.np.is_stopped());
    assert_eq!(a.np.stop_flags(), 0);
    assert_eq!(a.np.ui_conn(0).0, Conn::Finished);
    let (xa, _) = tick_both(&mut a, &mut b, &clock);
    assert_eq!(xa, Action::Local);
}

#[test]
fn a_stop_seen_inside_the_input_wait_returns_render_only_in_the_same_tick() {
    let (mut a, mut b, clock, slot) = mid_match(2);
    stall_a_alone(&mut a, &clock, slot, None);
    let chk = Check {
        seg: 0,
        frame: 30,
        rng_state: 1,
        rng_count: 0,
        life_1p: 10,
        life_2p: 10,
    };
    b.np.desync(chk, chk);
    b.np.tend(&mut b.net);
    let frames = a.g.recs.len();
    a.g.begin();
    let act = a.np.on_input(&mut a.g, &mut a.net);
    assert_eq!(act, Action::RenderOnly, "待ちの最中に止めた tick の返し");
    assert!(a.np.is_stopped());
    assert_eq!(a.np.end(), Some(End::PeerBye(ByeReason::Desync)));
    a.g.after(act, &mut a.np);
    assert_eq!(
        a.g.recs.len(),
        frames,
        "止めた tick にゲームが 1 フレーム進んだ"
    );
}

#[test]
fn the_offered_seat_reaches_the_link() {
    use higanr_core::seat_pick::SeatAsk;
    use higanr_core::wire::{Arrival, SeatWish};
    let lc = || link::Config {
        handshake: handshake::Config {
            session_id: SID,
            role_nonce: 0xF000,
            latency: 2,
            name: Name::new("a"),
            host_seat: Seat::P2,
        },
        secret: peer_sim::cli::DEFAULT_SECRET,
        peers: higanr_core::candidate::Candidates::from_addrs(&[addr(2)]).unwrap(),
        key_seed: higanr_core::seal::KeySeed([0x4B; 32]),
    };
    let ask = SeatAsk {
        wish: SeatWish::Any,
        arrival: Arrival::Second,
    };
    let with = NetPlay::build_link(lc(), &Config::default(), None, Some(ask), 0);
    assert_eq!(with.seat_ask(), ask, "添えた希望がセッションへ渡る");
    let without = NetPlay::build_link(lc(), &Config::default(), None, None, 0);
    assert_eq!(
        without.seat_ask(),
        SeatAsk::plain(Seat::P2),
        "添えなければ ini の host_seat"
    );
}

// ---- 相手を待ち続けたとき（知らせ・Esc・時間切れ・止める地点の時間切れ） ----

/// Aは1フレーム進め、Bは定期処理（受信・PING・PONG）だけをする。Bは、生きているのにマッチを進めない相手になる。
fn tick_a_while_b_only_tends(a: &mut Side, b: &mut Side, clock: &std::cell::Cell<u64>) -> Action {
    clock.set(clock.get() + FRAME_US);
    let act = a.g.do_frame(&mut a.np, &mut a.net);
    b.np.tend(&mut b.net);
    act
}

#[test]
fn a_peer_that_stays_alive_but_sends_no_input_is_cut_after_the_limit_with_a_notice_first() {
    let (mut a, mut b, clock, _) = mid_match(2);
    let mut stall_at_ms = None;
    let mut shown_at_run = None;
    // 接続が切れるまでのtickの数は時計の進み方（1 tickでFRAME_US以上）で変わる。そのため上限はFRAME_USで割った数に余白を足して決める。
    let max_ticks = u64::from(peer_wait::LIMIT_MS) * 1_000 / FRAME_US + 2_000;
    for _ in 0..max_ticks {
        let before = clock.get();
        let act = tick_a_while_b_only_tends(&mut a, &mut b, &clock);
        if a.np.phase() == Phase::Ended {
            let waited = (clock.get() / 1_000) - stall_at_ms.expect("止まらないまま切れた");
            assert!(
                (u64::from(peer_wait::LIMIT_MS)..u64::from(peer_wait::LIMIT_MS) + 50)
                    .contains(&waited),
                "待った {waited} ms で切れた（前の tick は {} ms）",
                (before / 1_000) - stall_at_ms.unwrap()
            );
            break;
        }
        if act == Action::RenderOnly && stall_at_ms.is_none() {
            stall_at_ms = Some(clock.get() / 1_000);
        }
        if a.np.peer_wait_shown() && shown_at_run.is_none() {
            shown_at_run = Some(a.np.stall_run);
        }
    }
    assert_eq!(
        shown_at_run,
        Some(peer_wait::NOTICE_TICKS),
        "知らせの出た時"
    );
    assert_eq!(
        a.np.end(),
        Some(End::Closed(ByeReason::Disconnected)),
        "相手の生存（PING）が届いているのに沈黙で切れた"
    );
    assert_eq!(a.np.stats().peer_wait_cuts, 1);
    assert!(!a.np.peer_wait_shown(), "切った後も知らせが残った");
    for _ in 0..10 {
        tick_a_while_b_only_tends(&mut a, &mut b, &clock);
    }
    assert_eq!(b.np.end(), Some(End::PeerBye(ByeReason::Disconnected)));
}

#[test]
fn esc_cuts_only_while_the_notice_is_shown_and_after_it_was_seen_up() {
    let (mut a, mut b, clock, _) = mid_match(2);
    for _ in 0..1_000 {
        tick_a_while_b_only_tends(&mut a, &mut b, &clock);
        if a.np.stall_run == 60 {
            a.g.esc_down = true;
        }
        if a.np.peer_wait_shown() {
            break;
        }
    }
    assert!(a.np.peer_wait_shown(), "知らせが出ない");
    assert!(a.g.esc_down, "検査の前提: 押したまま知らせが出た");
    for _ in 0..5 {
        assert_eq!(
            tick_a_while_b_only_tends(&mut a, &mut b, &clock),
            Action::RenderOnly
        );
    }
    assert_eq!(a.np.end(), None, "押したままの Esc で切った");
    a.g.esc_down = false;
    tick_a_while_b_only_tends(&mut a, &mut b, &clock);
    assert_eq!(a.np.end(), None, "離しただけで切った");
    a.g.esc_down = true;
    let pressed_ms = clock.get() / 1_000;
    let max_ticks = u64::from(peer_wait::ESC_HOLD_MS) * 1_000 / FRAME_US + 600;
    let mut held_ms = None;
    for _ in 0..max_ticks {
        let act = tick_a_while_b_only_tends(&mut a, &mut b, &clock);
        assert_eq!(
            act,
            Action::RenderOnly,
            "Esc を押している間はそのまま描画だけ"
        );
        if a.np.end().is_some() {
            held_ms = Some(clock.get() / 1_000 - pressed_ms);
            break;
        }
    }
    let held_ms = held_ms.expect("押し続けても切れない");
    // 画面の文が「3秒長押し」と言うので、3秒は定数からでなく文から決める。
    assert!(
        higanr_core::net_menu::T_PEER_WAIT
            .ja
            .contains("Escを3秒長押し")
    );
    assert!(
        (3_000..3_050).contains(&held_ms),
        "Esc を {held_ms} ms 押して切れた"
    );
    assert_eq!(a.np.end(), Some(End::Closed(ByeReason::Cancelled)));
    assert_eq!(a.np.stats().peer_wait_esc, 1);
    assert_eq!(
        tick_a_while_b_only_tends(&mut a, &mut b, &clock),
        Action::Local,
        "切った後はローカルの入力（Esc がゲームへ届く）"
    );
    for _ in 0..10 {
        tick_a_while_b_only_tends(&mut a, &mut b, &clock);
    }
    assert_eq!(b.np.end(), Some(End::PeerBye(ByeReason::Cancelled)));
}

#[test]
fn the_notice_goes_away_and_nothing_is_cut_when_the_peer_comes_back() {
    let (mut a, mut b, clock, _) = mid_match(2);
    // Bを丸ごと止める。何も送らず、届いたものは捨てる（受信のリングバッファがあふれた形）。知らせが出るまでの時間は、沈黙で切れる60秒より短い。
    let mut buf = [0u8; MAX_DATAGRAM];
    for _ in 0..1_000 {
        clock.set(clock.get() + FRAME_US);
        a.g.do_frame(&mut a.np, &mut a.net);
        while b.net.recv(&mut buf).is_some() {}
        if a.np.peer_wait_shown() {
            break;
        }
    }
    assert!(a.np.peer_wait_shown(), "知らせが出ない");
    for _ in 0..30 {
        tick_both(&mut a, &mut b, &clock);
    }
    assert!(!a.np.peer_wait_shown(), "相手が戻っても知らせが残った");
    assert_eq!((a.np.end(), b.np.end()), (None, None));
    assert_eq!(a.np.phase(), Phase::Lockstep);
}

#[test]
fn the_stop_point_closes_at_the_peer_wait_limit_even_when_the_peer_is_alive() {
    let (mut ga, mut gb) = games(300, 1, 1);
    ga.menu_before_decide = 20;
    gb.menu_before_decide = u32::MAX;
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, (ga, gb));
    // 1 tick 10 msで回す。止める地点の待ちはtickの数でなく時間（`peer_wait::LIMIT_MS`）で切れる。
    const TICK_US: u64 = 10_000;
    let limit_ticks = u64::from(peer_wait::LIMIT_MS) * 1_000 / TICK_US;
    let mut shown_at = None;
    let mut ended_at = None;
    for k in 0..limit_ticks + 1_000 {
        clock.set(clock.get() + TICK_US);
        a.g.do_frame(&mut a.np, &mut a.net);
        b.g.do_frame(&mut b.np, &mut b.net);
        if a.np.peer_wait_shown() && shown_at.is_none() {
            shown_at = Some(a.np.stats().hold_frames);
        }
        if a.np.phase() == Phase::Ended {
            ended_at = Some(k);
            break;
        }
    }
    assert!(ended_at.is_some(), "止める地点が閉じない");
    assert_eq!(
        shown_at,
        Some(u64::from(peer_wait::NOTICE_TICKS)),
        "知らせの出た時"
    );
    assert_eq!(a.np.end(), Some(End::Closed(ByeReason::Disconnected)));
    let held = a.np.stats().hold_frames;
    assert!(
        (limit_ticks..limit_ticks + 5).contains(&held),
        "閉じたフレーム {held}（見込み {limit_ticks}）"
    );
    assert_eq!(a.np.stats().peer_wait_cuts, 1);
    for _ in 0..10 {
        clock.set(clock.get() + TICK_US);
        a.g.do_frame(&mut a.np, &mut a.net);
        b.g.do_frame(&mut b.np, &mut b.net);
    }
    assert_eq!(b.np.end(), Some(End::PeerBye(ByeReason::Disconnected)));
}

// ---- 1回に取り出すパケットの上限 ----

/// 取り出すたびに次が届くネットワーク。
struct EndlessNet {
    given: usize,
}

impl Outlet for EndlessNet {
    fn send(&mut self, _to: SocketAddr, _bytes: &[u8]) {}
}

impl Net for EndlessNet {
    fn now_us(&mut self) -> u64 {
        0
    }
    fn recv(&mut self, _buf: &mut [u8; MAX_DATAGRAM]) -> Option<(SocketAddr, usize, u64)> {
        self.given += 1;
        assert!(self.given <= 100_000, "取り出しが終わらない");
        Some((SocketAddr::from(([127, 0, 0, 1], 9)), 4, 0))
    }
    fn wait(&mut self, _us: u32) -> bool {
        true
    }
}

/// パケットが途切れずに届いてもゲームのスレッドは決まった数で戻る。
#[test]
fn a_pump_stops_after_a_fixed_number_of_packets() {
    let mut np = fresh_np();
    let mut net = EndlessNet { given: 0 };
    np.pump(&mut net);
    assert_eq!(net.given, PUMP_MAX);
}

// ---- 対戦の後に接続が終わったときの戻り道の理由（`NetPlay::take_lost`）----

fn fresh_np() -> NetPlay {
    let (a, _b, _clock) = pair(CheckSource::InputDigest, games(60, 1, 1));
    a.np
}

#[test]
fn take_lost_names_the_cause_once_and_only_after_the_match_was_made() {
    use higanr_core::return_flow::Why;
    let stuck = Step {
        step: 1,
        kind: StepKind::Decide,
        value: 0,
        screen: 8,
    };
    let bad = BadValue {
        field: "キャラ",
        value: 99,
    };
    let local = Check {
        seg: 0,
        frame: 0,
        rng_state: 0,
        rng_count: 0,
        life_1p: 0,
        life_2p: 0,
    };
    for (phase, end, esc, want) in [
        (
            Phase::Lockstep,
            End::PeerBye(ByeReason::Finished),
            0,
            Some(Why::PeerLeft),
        ),
        (
            Phase::Selecting,
            End::PeerBye(ByeReason::Cancelled),
            0,
            Some(Why::PeerLeft),
        ),
        (
            Phase::Loading,
            End::PeerBye(ByeReason::Disconnected),
            0,
            Some(Why::Lost),
        ),
        (Phase::Holding, End::Dead, 0, Some(Why::Lost)),
        (
            Phase::Lockstep,
            End::Closed(ByeReason::Disconnected),
            0,
            Some(Why::Lost),
        ),
        (
            Phase::Lockstep,
            End::Closed(ByeReason::Cancelled),
            0,
            Some(Why::Lost),
        ),
        (
            Phase::Lockstep,
            End::Closed(ByeReason::Cancelled),
            1,
            Some(Why::SelfCut),
        ),
        (Phase::Selecting, End::MenuStuck(stuck), 0, Some(Why::Lost)),
        (Phase::Holding, End::BadSelect(bad), 0, Some(Why::Lost)),
        // 戻さない: 台本の終わりのBYE(終了)・同期ズレ（止めてEscを待つ）・成立の前。
        (Phase::Lockstep, End::Closed(ByeReason::Finished), 0, None),
        (Phase::Lockstep, End::PeerBye(ByeReason::Desync), 0, None),
        (
            Phase::Lockstep,
            End::Desync {
                local,
                remote: local,
            },
            0,
            None,
        ),
        (Phase::Selecting, End::PeerBye(ByeReason::Desync), 0, None),
        (
            Phase::Unconnected,
            End::PeerBye(ByeReason::Cancelled),
            0,
            None,
        ),
        (Phase::Unconnected, End::Dead, 0, None),
    ] {
        let mut np = fresh_np();
        np.phase = phase;
        np.stats.peer_wait_esc = esc;
        np.finish(end);
        assert_eq!(np.take_lost(), want, "{phase:?} {end:?} Esc {esc}");
        assert_eq!(np.take_lost(), None, "{phase:?} {end:?}: 2 回目");
    }
    // 終わった後の2度目の終わりで理由を作り直さない。
    let mut np = fresh_np();
    np.phase = Phase::Lockstep;
    np.finish(End::Dead);
    assert_eq!(np.take_lost(), Some(Why::Lost));
    np.finish(End::PeerBye(ByeReason::Cancelled));
    assert_eq!(np.take_lost(), None);
}

#[test]
fn save_and_quit_and_a_desync_stop_give_no_reason_to_return() {
    use higanr_core::return_flow::Why;
    const F: u32 = 70;
    let (mut ga, mut gb) = games(F, 1, 1);
    ga.leave_req = REQ_SAVE_AND_QUIT;
    gb.leave_req = REQ_SAVE_AND_QUIT;
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, (ga, gb));
    run_until_menu(&mut a, &mut b, &clock, 20_000);
    for s in [&mut a, &mut b] {
        assert_eq!(s.np.phase(), Phase::Ended, "検査の前提");
        assert_eq!(
            s.np.take_lost(),
            None,
            "{:?}: 自分の保存して終了で戻す",
            s.np.end()
        );
    }
    let (mut a, mut b, _clock) = stopped_pair();
    for s in [&mut a, &mut b] {
        assert_eq!(s.np.take_lost(), None, "同期ズレで戻す");
    }
    // 試合の途中で相手が抜けた: 抜けた側は自分から閉じたBYE(取消)。残った側は相手のBYE。
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, games(600, 1, 1));
    for _ in 0..2_000 {
        tick_both(&mut a, &mut b, &clock);
        if a.g.recs.len() > 40 {
            break;
        }
    }
    assert_eq!(a.np.phase(), Phase::Lockstep, "検査の前提");
    a.np.close(ByeReason::Cancelled);
    for _ in 0..300 {
        tick_both(&mut a, &mut b, &clock);
        if b.np.phase() == Phase::Ended {
            break;
        }
    }
    assert_eq!(b.np.take_lost(), Some(Why::PeerLeft));
    assert_eq!(a.np.take_lost(), Some(Why::Lost));
}

// ---- マッチの終わりの選択（`higanr_core::end_pick`）----

const HELD_X: u16 = higanr_core::input_model::keys::X;

/// 終わりのメニューを出す偽のゲームのペア（どちらもsegごとに`frames`を使ってからメニューを出し、`menus`回閉じたら終える）。
/// `held`は2人が押し続けるキー。Xを押し続けると取り消しが起きず、2人の確定で決まる項目も出る。0なら乱数のXで取り消しが起きる。
fn end_menu_games(seeds: (u64, u64), held: u16, frames: u32, menus: u32) -> (FakeGame, FakeGame) {
    let mut ga = FakeGame::new(seeds.0, frames, 1, 1);
    let mut gb = FakeGame::new(seeds.1, frames, 1, 1);
    ga.menu_before_decide = 20;
    gb.menu_before_decide = 200;
    for g in [&mut ga, &mut gb] {
        g.end_menu = true;
        g.end_menus = menus;
        g.local_or = held;
    }
    (ga, gb)
}

/// 決定済みの項目の通知だけ（seg, 項目, frame）。
fn decided(notes: &[(u16, end_pick::Note, u32)]) -> Vec<(u16, u8, u32)> {
    notes
        .iter()
        .filter_map(|&(seg, n, f)| match n {
            end_pick::Note::Decided(item) => Some((seg, item, f)),
            end_pick::Note::Confirmed { .. } => None,
        })
        .collect()
}

#[test]
fn both_sides_close_the_end_menu_with_the_same_item_at_the_same_frame() {
    const F: u32 = 40;
    let mut items_seen = [false; 3];
    for (i, (seeds, held)) in [
        ((SEED_A, SEED_B), HELD_X),
        ((0x51, 0x52), HELD_X),
        ((0x77, 0x78), HELD_X),
        ((SEED_A, SEED_B), 0),
        ((0x51, 0x52), 0),
    ]
    .into_iter()
    .enumerate()
    {
        let (mut a, mut b, clock) =
            pair(CheckSource::InputDigest, end_menu_games(seeds, held, F, 8));
        b.net.delay_us = 30_000;
        run(&mut a, &mut b, &clock, 60_000);
        let ctx = format!("組 {i}");
        assert!(!a.g.end_reqs.is_empty(), "{ctx}: メニューが閉じていない");
        assert_eq!(a.g.end_reqs, b.g.end_reqs, "{ctx}: 次の要求とそのフレーム");
        assert_eq!(a.g.recs, b.g.recs, "{ctx}");
        assert_eq!(a.g.end_notes, b.g.end_notes, "{ctx}: 本ログへの知らせ");
        let d = decided(&a.g.end_notes);
        assert_eq!(
            d.len(),
            a.g.end_notes.len(),
            "{ctx}: 影の動作でないのに席の確定を知らせた"
        );
        assert_eq!(d.len(), a.g.end_reqs.len(), "{ctx}");
        for (&(seg, item, at), &(rseg, last, req)) in d.iter().zip(&a.g.end_reqs) {
            assert_eq!((seg, [10, 1, 6][usize::from(item)]), (rseg, req), "{ctx}");
            assert!(
                at >= F && at < last,
                "{ctx}: 決めたフレーム {at} がメニューの間（{F}〜{last}）にない"
            );
            items_seen[usize::from(item)] = true;
        }
        // 仮のカーソルの音は2人の動きで鳴るので、2台で同じ数。
        assert_eq!(a.g.end_se, b.g.end_se, "{ctx}");
        assert!(a.g.end_se > 0, "{ctx}: カーソルの音が鳴っていない");
        for s in [&a, &b] {
            // マッチを出たら縁取りを消す（最後に渡したのは何もない表示）。
            assert_eq!(s.g.end_shows.last(), Some(&end_pick::Show::NONE), "{ctx}");
            assert!(
                s.g.end_shows
                    .iter()
                    .any(|sh| matches!(sh.paint, end_pick::Paint::Decided(_))),
                "{ctx}: 決定の後の点滅を出していない"
            );
        }
    }
    assert!(
        items_seen.iter().filter(|&&s| s).count() >= 2,
        "標本の決まった項目が偏っている: {items_seen:?}"
    );
}

#[test]
fn in_shadow_the_merged_word_goes_in_and_only_the_notes_come_out() {
    const F: u32 = 40;
    let (mut ga, mut gb) = end_menu_games((SEED_A, SEED_B), HELD_X, F, 3);
    ga.end_shadow = true;
    gb.end_shadow = true;
    let (mut a, mut b, clock) = pair(CheckSource::InputDigest, (ga, gb));
    run(&mut a, &mut b, &clock, 60_000);
    for s in [&a, &b] {
        assert!(
            s.g.end_shows.iter().all(|sh| *sh == end_pick::Show::NONE),
            "影の動作で縁取りを出した"
        );
        assert_eq!(s.g.end_se, 0, "影の動作でカーソルの音を積んだ");
        assert!(!s.g.end_reqs.is_empty());
        assert!(
            s.g.end_notes
                .iter()
                .any(|n| matches!(n.1, end_pick::Note::Confirmed { .. })),
            "影の動作の席ごとの確定を知らせていない"
        );
    }
    assert_eq!(a.g.end_notes, b.g.end_notes);
    assert_eq!(a.g.end_reqs, b.g.end_reqs);
}

/// 観戦者のゲーム（終わりのメニューのモックつき）。記録のワードだけで動く。
struct EndWatchGame {
    menu: end_pick::model::EndMenu,
    im2: InputState,
    fed: [Option<u16>; 3],
    next: u32,
    open_after: u32,
    played: u32,
    closes: Vec<(u32, u32)>,
    notes: Vec<(u16, end_pick::Note, u32)>,
}

impl Game for EndWatchGame {
    fn scenes(&mut self) -> (u32, u32) {
        (SCENE_MATCH, self.next)
    }
    fn local_input(&mut self, _seat: Seat) -> u16 {
        0
    }
    fn feed(&mut self, index: u32, word: u16) {
        let f = &mut self.fed[index as usize];
        assert!(f.is_none(), "同じ tick に index {index} を 2 回 feed した");
        *f = Some(word);
    }
    fn own_select(&mut self, _seat: Seat, _role: Role) -> Select {
        unreachable!()
    }
    fn apply_agreed(&mut self, _p: Seat, _a: &Agreed) -> Result<(), BadValue> {
        Ok(())
    }
    fn write_charge(&mut self, _p1: u8, _p2: u8) -> bool {
        true
    }
    fn check_values(&mut self) -> (u16, u32, u8, u8) {
        (0, 0, 10, 10)
    }
    fn end_view(&mut self) -> end_pick::View {
        end_pick::View {
            shown: self.menu.shown,
            paused: false,
            state: self.menu.state,
            frames: self.menu.frames,
        }
    }
    fn end_note(&mut self, seg: u16, note: end_pick::Note, frame: u32) {
        self.notes.push((seg, note, frame));
    }
}

#[test]
fn a_watcher_closes_the_end_menu_with_the_players_item_at_the_same_frame() {
    use crate::spectate_watch::{WATCH_MARGIN_FRAMES, WatchConfig, WatchPlay, WatchSlot};
    const F: u32 = 40;
    let mut checked = 0;
    for (seeds, held) in [
        ((SEED_A, SEED_B), HELD_X),
        ((0x51, 0x52), HELD_X),
        ((0x77, 0x78), HELD_X),
        ((SEED_A, SEED_B), 0),
    ] {
        let (mut a, mut b, clock) =
            pair(CheckSource::InputDigest, end_menu_games(seeds, held, F, 8));
        run(&mut a, &mut b, &clock, 60_000);
        for &(seg, last, req) in &a.g.end_reqs {
            let (mut nw, _peer, _clock) = FakeNet::pair(addr(41), addr(42), 0);
            let mut wp = WatchPlay::with_feed_len(
                std::sync::Arc::new(WatchSlot::new()),
                WatchConfig {
                    wait_budget_us: 0,
                    margin_frames: WATCH_MARGIN_FRAMES,
                    require_net_selection: true,
                    ff_fps: higanr_core::spectate_pace::FF_FPS_DEFAULT,
                },
                1 << 14,
            );
            wp.set_phase_for_test(Phase::Lockstep);
            assert!(wp.push_for_test(&Record::Seg { seg }));
            for r in a.g.recs.iter().filter(|r| r.seg == seg) {
                assert!(wp.push_for_test(&Record::Frame {
                    frame: r.frame,
                    p1: r.p1,
                    p2: r.p2,
                }));
            }
            let mut g = EndWatchGame {
                menu: Default::default(),
                im2: InputState::new(),
                fed: [None; 3],
                next: 0,
                open_after: F,
                played: 0,
                closes: Vec::new(),
                notes: Vec::new(),
            };
            for _ in 0..2_000 {
                g.fed = [None; 3];
                let act = wp.on_input(&mut g, &mut nw);
                if let Some(w) = g.fed[2] {
                    g.im2.feed(w);
                }
                if let Action::Played(r) = act {
                    g.played += 1;
                    if let Some(item) = g.menu.frame(g.im2.pressed) {
                        let q = [10, 1, 6][usize::from(item)];
                        g.closes.push((r.frame, q));
                        g.next = q;
                        break;
                    }
                    if !g.menu.shown && g.played == g.open_after {
                        g.menu = end_pick::model::EndMenu::open(g.menu.frames);
                    }
                }
            }
            assert_eq!(g.closes, vec![(last, req)], "seg {seg}: 観戦者の次の要求");
            let want: Vec<(u16, end_pick::Note, u32)> =
                a.g.end_notes
                    .iter()
                    .copied()
                    .filter(|n| n.0 == seg)
                    .collect();
            assert_eq!(g.notes, want, "seg {seg}: 観戦者の本ログへの知らせ");
            checked += 1;
        }
    }
    assert!(checked >= 3, "標本の seg が少ない: {checked}");
}
