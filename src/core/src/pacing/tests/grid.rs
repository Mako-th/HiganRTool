//! 格子・フレームの方式・リプレイの速さの検査。

use super::*;

#[test]
fn game_frame_due_covers_every_frame_the_game_starts_and_is_not_early() {
    for divisor in [10_000_000u32, 3_579_545, 14_318_180, 24_000_000] {
        let early = game_due_early_ticks(divisor);
        let mut misses_without_early = 0u32;
        for start_s in [1.0f64, 100.0, 200.0, 215.0, 240.0, 255.0, 300.0, 428.0] {
            let mut d = f64::from(start_s as f32);
            for _ in 0..40 {
                d = next_deadline(d);
                let center = d * f64::from(divisor);
                if center + f64::from(early) * 2.0 >= 4_294_967_295.0 {
                    break;
                }
                let lo = (center as i64 - i64::from(early) * 2).max(0) as u32;
                let hi = (center as i64 + i64::from(early) * 2) as u32;
                let mut first_run = None;
                let mut first_due = None;
                for l in lo..=hi {
                    let runs = game_runs(l, divisor, d);
                    let due = game_frame_due(l, divisor, d.to_bits(), early);
                    assert!(
                        !runs || due,
                        "取りこぼし: divisor {divisor} 期限 {d} qpc {l}"
                    );
                    if runs && !game_frame_due(l, divisor, d.to_bits(), 0) {
                        misses_without_early += 1;
                    }
                    if runs && first_run.is_none() {
                        first_run = Some(l);
                    }
                    if due && first_due.is_none() {
                        first_due = Some(l);
                    }
                }
                let (run, due) = (first_run.unwrap(), first_due.unwrap());
                assert!(due <= run, "divisor {divisor} 期限 {d}");
                assert!(
                    run - due <= early + early / 2,
                    "早すぎる: divisor {divisor} 期限 {d} 始める {run} 真 {due}"
                );
            }
        }
        if divisor == 10_000_000 {
            assert!(
                misses_without_early > 0,
                "早めが 0 でも取りこぼさない —— 検査が 2^31 を越えた QPC を通っていない"
            );
        }
    }
}

#[test]
fn game_frame_due_edges() {
    let f = 10_000_000u32;
    let d = 300.0f64.to_bits();
    assert!(!game_frame_due(3_000_000_000, f, d, 0));
    assert!(game_frame_due(3_000_000_001, f, d, 0));
    assert!(!game_frame_due(3_000_000_000 - 2_000, f, d, 2_000));
    assert!(game_frame_due(3_000_000_000 - 1_999, f, d, 2_000));
    assert_eq!(game_due_early_ticks(f), 2_000);
    assert!(!game_frame_due(3_000_000_001, 0, d, 0));
    assert!(!game_frame_due(u32::MAX, f, (-1.0f64).to_bits(), 0));
    assert!(!game_frame_due(u32::MAX, f, (-0.0f64).to_bits(), 0));
    assert!(!game_frame_due(u32::MAX, f, f64::NAN.to_bits(), 0));
    assert!(!game_frame_due(u32::MAX, f, f64::INFINITY.to_bits(), 0));
    assert!(game_frame_due(1, f, 0.0f64.to_bits(), 0));
    assert!(!game_frame_due(0, f, 0.0f64.to_bits(), 0));
    assert!(game_frame_due(1, f, f64::from_bits(1).to_bits(), 0));
    assert!(!game_frame_due(100_000, f, 429.0f64.to_bits(), 2_000));
    assert!(!game_frame_due(
        u32::MAX,
        u32::MAX,
        (2.0f64).powi(60).to_bits(),
        u32::MAX
    ));
}

#[test]
fn grid_is_exact_over_a_day_for_any_frequency() {
    for fps in FPSES {
        for qpf in QPFS {
            let g = Grid::new(123_456_789, qpf, fps).unwrap();
            for k in [1u64, 60, 3_600, 86_400, 86_400 * 30] {
                assert_eq!(
                    g.at(fps * k) - g.base(),
                    k * qpf,
                    "fps {fps} qpf {qpf} k {k}"
                );
            }
            let lo = qpf / fps;
            let hi = qpf.div_ceil(fps);
            for j in (0..10_000u64).chain(5_184_000..5_184_100) {
                let d = g.at(j + 1) - g.at(j);
                assert!(d == lo || d == hi, "fps {fps} qpf {qpf} j {j}: {d}");
            }
        }
    }
    for fps in FPSES {
        assert!(Grid::new(0, fps - 1, fps).is_none(), "fps {fps}");
        assert!(Pace::new(fps - 1, fps).is_none(), "fps {fps}");
        assert!(Grid::new(0, fps, fps).is_some(), "fps {fps}");
    }
    assert!(Grid::new(0, 10_000_000, 0).is_none());
    assert!(Pace::new(10_000_000, 0).is_none());
}

#[test]
fn one_second_holds_exactly_fps_grid_points() {
    for fps in FPSES {
        for qpf in QPFS {
            let g = Grid::new(5_000, qpf, fps).unwrap();
            let end = g.base() + qpf;
            assert!(g.at(fps - 1) < end, "fps {fps} qpf {qpf}");
            assert_eq!(g.at(fps), end, "fps {fps} qpf {qpf}");
            assert_eq!(g.first_after(end - 1), fps, "fps {fps} qpf {qpf}");
            let p = Pace::new(qpf, fps).unwrap();
            assert_eq!(p.fps(), fps);
        }
    }
}

#[test]
fn first_after_is_strictly_after() {
    for fps in FPSES {
        for qpf in QPFS {
            let g = Grid::new(1_000, qpf, fps).unwrap();
            assert_eq!(g.first_after(0), 0);
            assert_eq!(g.first_after(999), 0);
            assert_eq!(g.first_after(1_000), 1);
            for j in [1u64, 2, 59, 60, 61, 239, 240, 241, 1_000_003] {
                let p = g.at(j);
                assert_eq!(g.first_after(p), j + 1, "fps {fps} qpf {qpf} j {j}");
                assert_eq!(g.first_after(p - 1), j, "fps {fps} qpf {qpf} j {j}");
                assert!(g.at(g.first_after(p + 1)) > p + 1);
            }
        }
    }
}

#[test]
fn nudge_shifts_the_whole_grid_by_period_times_ppm() {
    let qpf = 10_000_000u64;
    let mut p = Pace::new(qpf, 60).unwrap();
    assert_eq!(p.nudge(5_000), 0, "格子が無い間は動かさない");
    p.deadline(1_000_000);
    let g0 = p.grid().unwrap();
    assert_eq!(p.nudge(1_000), 166);
    let g1 = p.grid().unwrap();
    for j in [0u64, 1, 59, 60, 1_000_003] {
        assert_eq!(
            g1.at(j),
            g0.at(j) + 166,
            "j {j}: 全部の格子点が同じ量だけ遅れる"
        );
    }
    assert_eq!(g1.at(60) - g1.at(0), qpf, "1 秒 60 点の間隔は変わらない");
    assert_eq!(p.nudge(1_000), 167);
    let before = p.grid().unwrap().at(5);
    assert_eq!(p.nudge(-10_000), -1_666);
    assert_eq!(p.grid().unwrap().at(5), before - 1_666);
    let mut q = Pace::new(qpf, 60).unwrap();
    q.deadline(1_000_000);
    let b0 = q.grid().unwrap().base();
    let sum: i64 = (0..6_000).map(|_| q.nudge(1)).sum();
    assert_eq!(sum, 1_000);
    assert_eq!(q.grid().unwrap().base(), b0 + 1_000);
    let mut z = Pace::new(qpf, 60).unwrap();
    z.deadline(100);
    z.nudge(-1_000_000);
    assert_eq!(z.grid().unwrap().base(), 0);
}

fn run_on_time(qpf: u64, fps: u64, frames: u64, jitter: impl Fn(u64) -> u64) -> Pace {
    let mut p = Pace::new(qpf, fps).unwrap();
    let mut now = 5_000_000_000u64;
    for n in 0..frames {
        let d = p.deadline(now);
        if n > 0 {
            assert_eq!(
                d,
                p.grid().unwrap().at(n),
                "qpf {qpf}: {n} 番目の期限が格子点でない"
            );
        }
        now = now.max(d) + jitter(n);
        assert_eq!(p.started(now), 0, "qpf {qpf}: {n} 番目で格子点を飛ばした");
        now += 1;
    }
    p
}

#[test]
fn an_hour_on_time_stays_on_the_grid() {
    for (fps, secs) in [(DEFAULT_FPS, 3_600u64), (240, 600)] {
        for qpf in QPFS {
            let jit = qpf / fps / 4;
            let mut p = run_on_time(qpf, fps, fps * secs, |n| (n * 7_919) % jit.max(1));
            let base = p.grid().unwrap().base();
            let d = p.deadline(base + secs * qpf - 1);
            assert_eq!(d - base, secs * qpf, "fps {fps} qpf {qpf}");
            assert_eq!(p.rebased(), 0);
        }
    }
}

#[test]
fn late_frames_keep_the_grid_and_do_not_catch_up() {
    for qpf in QPFS {
        let mut p = Pace::new(qpf, DEFAULT_FPS).unwrap();
        let base = 77_000u64;
        assert_eq!(
            p.decide(base, 0, 1_000),
            Head::Run {
                deadline: base,
                late: false
            }
        );
        assert_eq!(p.started(base), 0);
        let g = p.grid().unwrap();
        let half = (g.at(2) - g.at(1)) / 2;
        let now = g.at(1) + half;
        assert_eq!(
            p.decide(now, 0, 1_000),
            Head::Run {
                deadline: g.at(1),
                late: true
            }
        );
        assert_eq!(p.started(now), 0);
        assert_eq!(p.deadline(now), g.at(2));
        let now = g.at(2) + (g.at(5) - g.at(2)) + (g.at(6) - g.at(5)) / 5;
        assert!(matches!(
            p.decide(now, 0, 1_000),
            Head::Run { late: true, .. }
        ));
        assert_eq!(p.started(now), 3);
        let next = p.deadline(now);
        assert_eq!(next, g.at(6), "qpf {qpf}");
        assert!(next > now, "取り戻す（過ぎた期限を返す）");
        assert_eq!(p.grid().unwrap().base(), base, "基点を置き直した");
    }
}

#[test]
fn decide_sleeps_in_chunks_then_spins_then_runs() {
    let qpf = 10_000_000; // 1 µs = 10カウント
    let mut p = Pace::new(qpf, DEFAULT_FPS).unwrap();
    p.decide(0, 0, 1_000);
    p.started(0);
    let d = p.deadline(1); // 166,666カウント
    assert_eq!(d, 166_666);
    let spin = 10_000; // 1 ms
    assert_eq!(
        p.decide(1, spin, 1_000),
        Head::Sleep {
            deadline: d,
            us: 1_000
        }
    );
    assert_eq!(
        p.decide(d - 15_000, spin, 1_000),
        Head::Sleep {
            deadline: d,
            us: 500
        }
    );
    assert_eq!(
        p.decide(d - spin - 5, spin, 1_000),
        Head::Sleep { deadline: d, us: 1 }
    );
    assert_eq!(p.decide(d - spin, spin, 1_000), Head::Spin { deadline: d });
    assert_eq!(p.decide(d - 1, spin, 1_000), Head::Spin { deadline: d });
    assert_eq!(
        p.decide(d, spin, 1_000),
        Head::Run {
            deadline: d,
            late: false
        }
    );
    assert_eq!(
        p.decide(1, spin, 100_000),
        Head::Sleep {
            deadline: d,
            us: 15_666
        }
    );
    let mut p = Pace::new(qpf, 240).unwrap();
    p.decide(0, 0, 1_000);
    p.started(0);
    assert_eq!(p.deadline(1), 41_666);
    assert_eq!(
        p.decide(1, spin, 100_000),
        Head::Sleep {
            deadline: 41_666,
            us: 3_166
        }
    );
}

#[test]
fn a_far_deadline_is_rebased_instead_of_waited() {
    let qpf = 10_000_000;
    let mut p = Pace::new(qpf, DEFAULT_FPS).unwrap();
    p.decide(1_000_000_000, 0, 1_000);
    p.started(1_000_000_000);
    let now = 1_000_000_000 - qpf;
    assert_eq!(
        p.decide(now, 0, 1_000),
        Head::Run {
            deadline: now,
            late: false
        }
    );
    assert_eq!(p.rebased(), 1);
    assert_eq!(p.grid().unwrap().base(), now);
    let mut p = Pace::new(qpf, DEFAULT_FPS).unwrap();
    p.decide(0, 0, 1_000);
    p.started(0);
    assert_eq!(
        p.started(333_333),
        1,
        "2 番目の格子点ちょうどに始めた → 次は 3 番目"
    );
    assert_eq!(p.deadline(166_666), 500_000);
    assert_eq!(p.rebased(), 0);
    assert_eq!(p.deadline(166_665), 166_665);
    assert_eq!(p.rebased(), 1);
    let mut p = Pace::new(qpf, 240).unwrap();
    p.decide(0, 0, 1_000);
    p.started(0);
    assert_eq!(p.started(83_333), 1);
    assert_eq!(p.deadline(41_666), 125_000);
    assert_eq!(p.rebased(), 0);
    assert_eq!(p.deadline(41_665), 41_665);
    assert_eq!(p.rebased(), 1);
}

#[test]
fn auto_reads_the_screen_flag() {
    assert_eq!(screen_from_flag(0), Screen::Fullscreen);
    assert_eq!(screen_from_flag(1), Screen::Windowed);
    for b in [2u8, 3, 0x80, 0xFF] {
        assert_eq!(screen_from_flag(b), Screen::Unknown, "{b}");
    }
    let auto = |s| auto_phase_with(s, DEFAULT_WAIT.phase());
    assert_eq!(auto(Screen::Windowed), Phase::BHybrid);
    assert_eq!(auto(Screen::FullscreenImmediate), Phase::BHybrid);
    assert_eq!(auto(Screen::Fullscreen), Phase::Game);
    assert_eq!(auto(Screen::Unknown), Phase::Game);
    let grid: Vec<u8> = (0..=255u8)
        .filter(|&b| auto(screen_from_flag(b)) != Phase::Game)
        .collect();
    assert_eq!(grid, vec![1]);
    assert_eq!(
        fullscreen_screen(PRESENT_INTERVAL_IMMEDIATE),
        Screen::FullscreenImmediate
    );
    for v in [0u32, 1, 2, 4, 8, 0x7FFF_FFFF, 0x8000_0001, u32::MAX] {
        assert_eq!(fullscreen_screen(v), Screen::Fullscreen, "{v:#X}");
    }
    let pre = Preamble::new(10_000_000, Mode::Auto);
    assert_eq!(csv_preamble(&pre), "# qpf=10000000 mode=auto");
    assert_eq!(parse_preamble(&csv_preamble(&pre)), Some(pre));
}

#[test]
fn cycle_switches_in_order_after_the_length() {
    let qpf = 10_000_000u64;
    let len = qpf * 30;
    let new = |qpf, secs| Cycle::with_phases(qpf, secs, CyclePhases::DEFAULT);
    let mut c = new(qpf, 30).unwrap();
    let t0 = 123_456_789u64;
    assert_eq!(c.at_frame(t0), (Phase::Game, false));
    assert_eq!(c.at_frame(t0 + len - 1), (Phase::Game, false));
    assert_eq!(c.at_frame(t0 + len), (Phase::B, true));
    let t1 = t0 + len;
    assert_eq!(c.at_frame(t1 + len - 1), (Phase::B, false));
    let t2 = t1 + 3 * len;
    assert_eq!(c.at_frame(t2), (Phase::BSpin, true));
    assert_eq!(c.at_frame(t2 + len), (Phase::Game, true));
    assert_eq!(c.phase(), Phase::Game);
    assert!(new(qpf, 0).is_none());
    assert!(new(0, 30).is_none());
    assert!(new(u64::MAX, 2).is_none());
}

#[test]
fn replay_speed_follows_the_play_state_and_the_buttons() {
    use ReplaySpeed::{Normal, Skip, Slow};
    let z = keys::Z;
    for (cur, want) in [
        (0, Normal),
        (z, Normal),
        (keys::CTRL, Skip),
        (keys::CTRL | z, Skip),
        (keys::SHIFT, Slow),
        (keys::SHIFT | keys::LEFT, Slow),
        (keys::CTRL | keys::SHIFT, Skip),
    ] {
        assert_eq!(
            replay_speed(REPLAY_PLAYING_STATE, cur, false),
            Some(want),
            "{cur:#06x}"
        );
    }
    // 再生中でなければ押していても何もしない（タイトルのデモ0x0E・生の試合0x04・その他）。
    for state in [0x00u8, 0x04, 0x08, 0x0A, 0x0D, 0x0E, 0x1C, 0x8C, 0xFF] {
        for cur in [0, keys::CTRL, keys::SHIFT, keys::CTRL | keys::SHIFT] {
            assert_eq!(replay_speed(state, cur, false), None, "{state:#04x}");
        }
    }
    // 対戦・観戦のセッション中は再生中の値でも変えない。
    for cur in [0, keys::CTRL, keys::SHIFT] {
        assert_eq!(replay_speed(REPLAY_PLAYING_STATE, cur, true), None);
    }
    assert_eq!(REPLAY_PLAYING_STATE, 0x0C);
}

#[test]
fn extra_updates_average_the_skip_ratio_and_stay_within_the_cap() {
    let run = |skip: u64, grid: u64, n: usize| -> Vec<u32> {
        let mut carry = 0;
        (0..n)
            .map(|_| replay_extra_updates(skip, grid, &mut carry))
            .collect()
    };
    // 割り切れる: 240 / 60は毎回4回の更新（足すのは3）。
    assert_eq!(run(240, 60, 4), vec![3, 3, 3, 3]);
    // 割り切れない: 100 / 60 = 1.67倍。更新の合計は1, 2, 2の繰り返し（足すのは0, 1, 1）。
    assert_eq!(run(100, 60, 6), vec![0, 1, 1, 0, 1, 1]);
    let long = run(100, 60, 600);
    assert_eq!(long.iter().map(|&e| u64::from(e) + 1).sum::<u64>(), 1000);
    // 通常以下の速さは足さない。
    assert_eq!(run(60, 60, 3), vec![0, 0, 0]);
    assert_eq!(run(30, 60, 4), vec![0, 0, 0, 0]);
    // 上限は観戦者の早送り（16）と別。skip_fps 6000 / 格子 60 = 100 更新がちょうど入る。
    let cap = crate::spectate_pace::REPLAY_MAX_EXTRA;
    assert_eq!(cap, 99);
    assert_eq!(
        cap + 1,
        (MAX_REPLAY_SKIP_FPS / DEFAULT_FPS) as u32,
        "上限と skip の上限の関係"
    );
    assert!(run(MAX_REPLAY_SKIP_FPS, 60, 60).iter().all(|&e| e <= cap));
    assert_eq!(run(1000, 60, 1), vec![15]);
    assert_eq!(run(5000, 60, 1), vec![82]);
    assert_eq!(run(MAX_REPLAY_SKIP_FPS, 60, 2), vec![cap, cap]);
    assert_eq!(run(MAX_REPLAY_SKIP_FPS, 30, 1), vec![cap]);
    // 持ち越しは毎回grid_fps未満に戻る（溜まり続けない）。
    let mut carry = 0;
    for _ in 0..1000 {
        replay_extra_updates(MAX_REPLAY_SKIP_FPS, 7, &mut carry);
        assert!(carry < 7);
    }
    assert_eq!(replay_extra_updates(240, 0, &mut carry), 0);
}

#[test]
fn replay_frames_count_each_speed_and_print_one_line() {
    let mut f = ReplayFrames::default();
    assert!(f.is_empty());
    for s in [
        ReplaySpeed::Normal,
        ReplaySpeed::Normal,
        ReplaySpeed::Skip,
        ReplaySpeed::Slow,
        ReplaySpeed::Slow,
        ReplaySpeed::Slow,
    ] {
        f.add(s);
    }
    assert!(!f.is_empty());
    assert_eq!(
        f.line(),
        "ペース: リプレイ再生のフレーム数 通常 2 / 高速 1 / 低速 3"
    );
    f.skip = u32::MAX;
    f.add(ReplaySpeed::Skip);
    assert_eq!(f.skip, u32::MAX);
}

#[test]
fn vsync_overrides_only_the_answer_to_vsync_off() {
    let m = |t: &str| mode_from_ini(&crate::ini::parse(t).unwrap());
    assert_eq!(PacingIni::DEFAULT.vsync, Vsync::Off);
    assert_eq!(m("[pacing]\n").unwrap().vsync, Vsync::Off);
    for f in Vsync::ALL {
        let c = m(&format!("[pacing]\nvsync = {}\n", f.name())).unwrap();
        assert_eq!(c.vsync, f);
        assert_eq!(c.mode, Mode::Auto);
    }
    for v in [
        "On",
        "OFF",
        "vsync",
        "immediate",
        "fullscreen",
        "1",
        "0",
        "",
    ] {
        let e = m(&format!("[pacing]\nvsync = {v}\n")).unwrap_err();
        assert!(e.contains("vsync の値"), "{v:?}: {e}");
    }
    let table = Vsync::ALL.map(|f| (f.vsync_off(false), f.vsync_off(true)));
    assert_eq!(table, [(false, true), (false, false), (true, true)]);
}

#[test]
fn cycle_follows_the_given_phases() {
    let qpf = 1_000;
    let two = CyclePhases::new(&[Phase::BSpin, Phase::BHybrid]).unwrap();
    let mut c = Cycle::with_phases(qpf, 2, two).unwrap();
    let mut seen = Vec::new();
    for t in (0..12_000).step_by(500) {
        let (p, switched) = c.at_frame(t);
        if switched || seen.is_empty() {
            seen.push(p);
        }
    }
    assert_eq!(
        seen,
        [
            Phase::BSpin,
            Phase::BHybrid,
            Phase::BSpin,
            Phase::BHybrid,
            Phase::BSpin,
            Phase::BHybrid
        ]
    );
    let mut d = Cycle::with_phases(qpf, 1, CyclePhases::DEFAULT).unwrap();
    let mut seen = vec![d.at_frame(0).0];
    for t in (1_000..4_000).step_by(1_000) {
        seen.push(d.at_frame(t).0);
    }
    assert_eq!(seen, [Phase::Game, Phase::B, Phase::BSpin, Phase::Game]);
    assert!(CyclePhases::new(&[Phase::BSpin]).is_none());
    assert!(CyclePhases::new(&[Phase::B, Phase::B]).is_none());
}
