//! iniの`[pacing]`の読み取りの検査。

use super::*;

#[test]
fn mode_from_ini_reads_only_the_pacing_section() {
    let m = |t: &str| mode_from_ini(&crate::ini::parse(t).unwrap());
    let game = PacingIni {
        mode: Mode::Game,
        fps: DEFAULT_FPS,
        cycle_secs: DEFAULT_CYCLE_SECS,
        ..PacingIni::DEFAULT
    };
    let b = |fps| PacingIni {
        mode: Mode::B,
        fps,
        cycle_secs: DEFAULT_CYCLE_SECS,
        ..PacingIni::DEFAULT
    };
    assert_eq!(m("[PACING]\nmode = B\n"), Ok(b(DEFAULT_FPS)));
    assert_eq!(m("[pacing]\nmode = game\n"), Ok(game));
    assert_eq!(m("[pacing]\nmode = GAME\n"), Ok(game));
    assert!(
        m("[pacing]\nmode = passive\n")
            .unwrap_err()
            .contains("game / b / b-spin / b-hybrid / cycle / auto のどれか")
    );
    assert!(
        m("[pacing]\nmdoe = b\n")
            .unwrap_err()
            .contains("の記法が不適切です")
    );
    assert_eq!(m("[pacing]\nmode = b\nfps = 240\n"), Ok(b(240)));
    assert_eq!(m("[pacing]\nFPS = 240\nmode = b\n"), Ok(b(240)));
    assert_eq!(m("[pacing]\nmode = b\nfps = 1\n"), Ok(b(1)));
    assert_eq!(m("[pacing]\nmode = b\nfps = 1000\n"), Ok(b(1_000)));
    assert_eq!(m("[pacing]\nmode = b\nfps = 60\n"), Ok(b(60)));
    for bad in [
        "0",
        "1001",
        "-1",
        "+240",
        "240.0",
        "abc",
        "",
        "99999999999999999999",
    ] {
        let e = m(&format!("[pacing]\nmode = b\nfps = {bad}\n")).unwrap_err();
        assert!(e.contains("1〜1000 の整数"), "{bad:?}: {e}");
    }
    for text in [
        "[pacing]\nmode = game\nfps = 240\n",
        "[pacing]\nmode = game\nfps = 1\n",
        "[pacing]\nfps = 1000\nmode = game\n",
    ] {
        let e = m(text).unwrap_err();
        assert!(
            e.contains("mode = b / b-spin / b-hybrid のときだけ有効です"),
            "{text:?}: {e}"
        );
    }
    assert_eq!(m("[pacing]\nmode = game\nfps = 60\n"), Ok(game));
    assert_eq!(parse_fps(" 240 "), Ok(240));
}

#[test]
fn absent_section_or_mode_is_auto_at_60() {
    let m = |t: &str| mode_from_ini(&crate::ini::parse(t).unwrap());
    let with = |mode, fps| PacingIni {
        mode,
        fps,
        cycle_secs: DEFAULT_CYCLE_SECS,
        ..PacingIni::DEFAULT
    };
    assert_eq!(DEFAULT_MODE, Mode::Auto);
    assert_eq!(PacingIni::DEFAULT, with(Mode::Auto, 60));
    for text in [
        "",
        "; 注だけ\n",
        "[netplay]\nenable = 1\n",
        "[pacing]\n",
        "[pacing]\nfps = 60\n",
        "[pacing]\nmode = auto\n",
        "[pacing]\nmode = AUTO\nfps = 60\n",
    ] {
        assert_eq!(m(text), Ok(PacingIni::DEFAULT), "{text:?}");
    }
    for (text, want) in [
        ("[pacing]\nmode = game\n", with(Mode::Game, 60)),
        ("[pacing]\nmode = b\n", with(Mode::B, 60)),
        (
            "[pacing]\nmode = b-spin\nfps = 240\n",
            with(Mode::BSpin, 240),
        ),
    ] {
        assert_eq!(m(text), Ok(want), "{text:?}");
    }
    for text in ["[pacing]\nfps = 240\n", "[pacing]\nmode = auto\nfps = 1\n"] {
        let e = m(text).unwrap_err();
        assert!(
            e.contains("mode = b / b-spin / b-hybrid のときだけ有効です"),
            "{text:?}: {e}"
        );
    }
    let e = m("[pacing]\ncycle_secs = 30\n").unwrap_err();
    assert!(e.contains("mode = cycle のときだけ書けます"), "{e}");
    assert!(
        m("[pacing]\nmdoe = game\n")
            .unwrap_err()
            .contains("の記法が不適切です")
    );
    assert!(
        m("[pacing]\nfps = 0\n")
            .unwrap_err()
            .contains("1〜1000 の整数")
    );
}

#[test]
fn mode_from_ini_reads_b_spin_and_cycle() {
    let m = |t: &str| mode_from_ini(&crate::ini::parse(t).unwrap());
    let ini = |mode, fps, cycle_secs| {
        Ok(PacingIni {
            mode,
            fps,
            cycle_secs,
            ..PacingIni::DEFAULT
        })
    };
    assert_eq!(m("[pacing]\nmode = b-spin\n"), ini(Mode::BSpin, 60, 30));
    assert_eq!(
        m("[pacing]\nmode = B-SPIN\nfps = 240\n"),
        ini(Mode::BSpin, 240, 30)
    );
    assert_eq!(m("[pacing]\nmode = cycle\n"), ini(Mode::Cycle, 60, 30));
    assert_eq!(DEFAULT_CYCLE_SECS, 30);
    for (v, want) in [("1", 1u64), ("3600", 3_600), (" 45 ", 45)] {
        assert_eq!(
            m(&format!("[pacing]\nmode = cycle\ncycle_secs = {v}\n")),
            ini(Mode::Cycle, 60, want),
            "{v:?}"
        );
    }
    for bad in ["0", "3601", "+30", "30.0", "", "-1"] {
        let e = m(&format!("[pacing]\nmode = cycle\ncycle_secs = {bad}\n")).unwrap_err();
        assert!(e.contains("1〜3600 の整数"), "{bad:?}: {e}");
    }
    for text in [
        "[pacing]\nmode = b\ncycle_secs = 30\n",
        "[pacing]\nmode = b-spin\ncycle_secs = 30\n",
        "[pacing]\ncycle_secs = 30\n",
    ] {
        let e = m(text).unwrap_err();
        assert!(
            e.contains("mode = cycle のときだけ書けます"),
            "{text:?}: {e}"
        );
    }
    let e = m("[pacing]\nmode = cycle\nfps = 240\n").unwrap_err();
    assert!(e.contains("mode = cycle はゲーム自身の 60 fps"), "{e}");
    assert_eq!(
        m("[pacing]\nmode = cycle\nfps = 60\n"),
        ini(Mode::Cycle, 60, 30)
    );
    for mode in [Mode::Game, Mode::B, Mode::BSpin, Mode::Cycle, Mode::Auto] {
        assert_eq!(Mode::from_name(mode.name()), Some(mode));
    }
    assert_eq!(Mode::from_name("bspin"), None);
    assert!(!Mode::Game.uses_head());
    assert!(Mode::B.uses_head() && Mode::BSpin.uses_head() && Mode::Cycle.uses_head());
    assert!(Mode::Auto.uses_head());
    assert_eq!(Mode::Cycle.fixed_phase(), None);
    assert_eq!(Mode::Auto.fixed_phase(), None);
    assert_eq!(Mode::BSpin.fixed_phase(), Some(Phase::BSpin));
    for &p in CyclePhases::DEFAULT.as_slice() {
        assert_eq!(Phase::from_code(p.code()), Some(p));
        assert_eq!(Phase::from_name(p.name()), Some(p));
    }
    assert_eq!(Phase::from_code(0), None);
}

#[test]
fn b_hybrid_is_the_default_wait_of_auto() {
    assert_eq!(DEFAULT_MODE, Mode::Auto);
    assert_eq!(PacingIni::DEFAULT.wait, WaitMode::Passive);
    assert_eq!(
        auto_phase_with(Screen::Windowed, DEFAULT_WAIT.phase()),
        Phase::BHybrid
    );
    for s in [Screen::Windowed, Screen::FullscreenImmediate] {
        assert_eq!(auto_phase_with(s, Phase::BSpin), Phase::BSpin);
    }
    for s in [Screen::Fullscreen, Screen::Unknown] {
        assert_eq!(auto_phase_with(s, Phase::BHybrid), Phase::Game);
        assert_eq!(auto_phase_with(s, Phase::BSpin), Phase::Game);
    }
    assert!(PacingIni::DEFAULT.uses_hybrid());
    assert_eq!(
        WaitMode::ALL.map(|w| (w.name(), w.phase())),
        [("passive", Phase::BHybrid), ("active", Phase::BSpin)]
    );
    assert_eq!(
        ALL_PHASES.map(Phase::code),
        [1, 2, 3, 4],
        "既存の方式の値は変えない"
    );
    for p in ALL_PHASES {
        assert_eq!(Phase::from_name(p.name()), Some(p));
        assert_eq!(Phase::from_code(p.code()), Some(p));
    }
    assert_eq!(Phase::from_code(0), None);
    assert_eq!(Mode::from_name("B-Hybrid"), Some(Mode::BHybrid));
    assert_eq!(Mode::BHybrid.fixed_phase(), Some(Phase::BHybrid));
    assert!(Mode::BHybrid.uses_head());
    assert_eq!(
        CyclePhases::DEFAULT.as_slice(),
        [Phase::Game, Phase::B, Phase::BSpin]
    );
}

#[test]
fn b_hybrid_keys_are_read_only_where_they_work() {
    use crate::pacing_hybrid::{DEFAULT_MARGIN_US, HYBRID_KEYS, HybridParams};
    let m = |t: &str| mode_from_ini(&crate::ini::parse(t).unwrap());
    let ok = |t: &str| m(t).unwrap_or_else(|e| panic!("{t:?}: {e}"));
    let err = |t: &str, want: &str| {
        let e = m(t).unwrap_err();
        assert!(e.contains(want), "{t:?}: {e}");
    };
    let c = ok("[pacing]\nmode = b-hybrid\n");
    assert_eq!((c.mode, c.fps), (Mode::BHybrid, 60));
    assert_eq!(c.hybrid, HybridParams::DEFAULT);
    assert_eq!(c.hybrid.margin_us, DEFAULT_MARGIN_US);
    assert!(c.uses_hybrid());
    let c = ok("[pacing]\nmode = b-hybrid\nfps = 240\nhybrid_margin_us = 3000\n");
    assert_eq!((c.fps, c.hybrid.margin_us), (240, 3_000));
    let c = ok(
        "[pacing]\nmode = b-hybrid\nhybrid_margin_us = 1500\nhybrid_margin_max_us = 6000\nhybrid_guard_us = 400\nhybrid_decay_shift = 8\nhybrid_chunk_us = 500\nhybrid_spin_us = 1200\n",
    );
    assert_eq!(
        c.hybrid,
        HybridParams {
            margin_us: 1_500,
            margin_max_us: 6_000,
            guard_us: 400,
            decay_shift: 8,
            chunk_us: 500,
            spin_us: 1_200,
        }
    );
    assert_eq!(
        c.hybrid.text(),
        "★hybrid_margin_us = 1500、★hybrid_margin_max_us = 6000、★hybrid_guard_us = 400、★hybrid_decay_shift = 8、★hybrid_chunk_us = 500、★hybrid_spin_us = 1200"
    );
    assert!(!HybridParams::DEFAULT.text().contains('★'));
    for k in &HYBRID_KEYS {
        let other = match k.name {
            "hybrid_margin_us" => "hybrid_margin_max_us = 16000\n",
            "hybrid_margin_max_us" => "hybrid_margin_us = 0\n",
            _ => "",
        };
        for v in [k.min, k.max] {
            let c = ok(&format!(
                "[pacing]\nmode = b-hybrid\n{other}{} = {v}\n",
                k.name
            ));
            let mut want = c.hybrid;
            assert_eq!(want.set(k.name, &v.to_string()), Ok(true));
            assert_eq!(c.hybrid, want, "{} = {v}", k.name);
        }
        let mut bad = vec![
            "".to_string(),
            "+1".to_string(),
            "1.0".to_string(),
            "x".to_string(),
        ];
        if k.min > 0 {
            bad.push((k.min - 1).to_string());
        }
        bad.push((u64::from(k.max) + 1).to_string());
        for v in bad {
            err(
                &format!("[pacing]\nmode = b-hybrid\n{} = {v}\n", k.name),
                &format!("{} の値", k.name),
            );
        }
    }
    err(
        "[pacing]\nmode = b-hybrid\nhybrid_margin_us = 9000\n",
        "hybrid_margin_us = 9000 が hybrid_margin_max_us = 8000 より大きい",
    );
    let c = ok("[pacing]\nwait = passive\n");
    assert_eq!((c.mode, c.wait), (Mode::Auto, WaitMode::Passive));
    assert!(c.uses_hybrid());
    let c = ok("[pacing]\nmode = auto\nwait = passive\nhybrid_margin_us = 4000\n");
    assert_eq!(c.hybrid.margin_us, 4_000);
    assert_eq!(
        ok("[pacing]\nhybrid_margin_us = 4000\n").hybrid.margin_us,
        4_000
    );
    let c = ok("[pacing]\nwait = active\n");
    assert_eq!(c.wait, WaitMode::Active);
    assert!(!c.uses_hybrid());
    for v in [
        "b", "game", "PASSIVE", "auto", "hybrid", "spin", "b-hybrid", "b-spin", "",
    ] {
        err(&format!("[pacing]\nwait = {v}\n"), "wait の値");
    }
    // waitとvsyncは、どのmodeでも書ける（auto以外ではwaitは効かない）。
    for mode in ["game", "b", "b-spin", "b-hybrid", "cycle", "auto"] {
        let c = ok(&format!(
            "[pacing]\nmode = {mode}\nwait = active\nvsync = off\n"
        ));
        assert_eq!((c.wait, c.vsync), (WaitMode::Active, Vsync::Off));
    }
    assert!(!ok("[pacing]\nmode = game\nwait = passive\n").uses_hybrid());
    let c = ok("[pacing]\nmode = cycle\ncycle_phases = b-spin, b-hybrid\n");
    assert_eq!(c.cycle_phases.as_slice(), &[Phase::BSpin, Phase::BHybrid]);
    assert!(c.uses_hybrid());
    let c = ok(
        "[pacing]\nmode = cycle\ncycle_secs = 20\ncycle_phases = game,b-hybrid,b-spin\nhybrid_margin_us = 1500\n",
    );
    assert_eq!(c.cycle_phases.text(), "game → b-hybrid → b-spin");
    assert_eq!((c.cycle_secs, c.hybrid.margin_us), (20, 1_500));
    for v in [
        "b-spin",
        "b-spin,b-spin",
        "b-spin,x",
        "",
        "game,b,b-spin,b-hybrid,game",
    ] {
        err(
            &format!("[pacing]\nmode = cycle\ncycle_phases = {v}\n"),
            "cycle_phases の",
        );
    }
    for k in &HYBRID_KEYS {
        for head in [
            "[pacing]\nmode = b-spin\n",
            "[pacing]\nwait = active\n",
            "[pacing]\nmode = game\nwait = passive\n",
            "[pacing]\nmode = cycle\n",
        ] {
            err(
                &format!("{head}{} = {}\n", k.name, k.default),
                &format!("{} は b-hybrid のフレームがある形", k.name),
            );
        }
    }
    for (t, want) in [
        (
            "[pacing]\nauto_window = b-hybrid\n",
            "キー \"auto_window\" の記法が不適切です",
        ),
        (
            "[pacing]\nmode = b\ncycle_phases = b, b-spin\n",
            "cycle_phases は mode = cycle のときだけ書けます",
        ),
        (
            "[pacing]\nmode = b-hybrid\ncycle_secs = 30\n",
            "cycle_secs は mode = cycle のときだけ書けます",
        ),
        (
            "[pacing]\nwait = passive\nfps = 240\n",
            "mode = b / b-spin / b-hybrid のときだけ有効です",
        ),
    ] {
        err(t, want);
    }
    err(
        "[pacing]\nmode = b-hybrid\nhybrid_margin = 2000\n",
        "の記法が不適切です（使用可能なキー: mode / fps / cycle_secs / cycle_phases / wait / vsync / replay_skip_fps / replay_slow_fps / hybrid_margin_us /",
    );
}

#[test]
fn replay_fps_keys_have_defaults_and_the_fps_range() {
    let m = |t: &str| mode_from_ini(&crate::ini::parse(t).unwrap());
    let c = m("[pacing]\nmode = auto\n").unwrap();
    assert_eq!((c.replay_skip_fps, c.replay_slow_fps), (240, 30));
    assert_eq!(
        (
            PacingIni::DEFAULT.replay_skip_fps,
            PacingIni::DEFAULT.replay_slow_fps
        ),
        (DEFAULT_REPLAY_SKIP_FPS, DEFAULT_REPLAY_SLOW_FPS)
    );
    // どのmodeでも書ける（配布するiniの行を手で替えても断らない）。fpsと違い60以外でも断らない。
    for mode in ["game", "b", "b-spin", "b-hybrid", "cycle", "auto"] {
        let c = m(&format!(
            "[pacing]\nmode = {mode}\nreplay_skip_fps = 500\nreplay_slow_fps = 20\n"
        ))
        .unwrap();
        assert_eq!((c.replay_skip_fps, c.replay_slow_fps), (500, 20), "{mode}");
    }
    // skipだけ上限が6000。slowは対戦のfpsと同じ1000。
    let c = m("[pacing]\nreplay_skip_fps = 6000\nreplay_slow_fps = 1000\n").unwrap();
    assert_eq!(
        (c.replay_skip_fps, c.replay_slow_fps),
        (MAX_REPLAY_SKIP_FPS, MAX_FPS)
    );
    assert_eq!(MAX_REPLAY_SKIP_FPS, 6_000);
    let c = m("[pacing]\nreplay_skip_fps = 1\nreplay_slow_fps = 1\n").unwrap();
    assert_eq!((c.replay_skip_fps, c.replay_slow_fps), (MIN_FPS, MIN_FPS));
    for (key, max, over) in [
        ("replay_skip_fps", 6000, "6001"),
        ("replay_slow_fps", 1000, "1001"),
    ] {
        for v in ["", "0", over, "-1", "+5", "1.5", "x"] {
            let e = m(&format!("[pacing]\n{key} = {v}\n")).unwrap_err();
            assert!(e.contains(&format!("{key} の値")), "{key} = {v:?}: {e}");
            assert!(
                e.contains(&format!("1〜{max} の整数")),
                "{key} = {v:?}: {e}"
            );
        }
    }
    assert!(m("[pacing]\nreplay_slow_fps = 1500\n").is_err());
    // 片方だけ書いてもほかの値に影響しない。
    let c = m("[pacing]\nreplay_slow_fps = 45\n").unwrap();
    assert_eq!((c.replay_skip_fps, c.replay_slow_fps), (240, 45));
}

#[test]
fn only_the_forms_that_own_the_grid_change_the_replay_speed() {
    for (m, want) in [
        (Mode::Game, false),
        (Mode::B, true),
        (Mode::BSpin, true),
        (Mode::BHybrid, true),
        (Mode::Cycle, false),
        (Mode::Auto, true),
    ] {
        assert_eq!(m.paces_replay(), want, "{m:?}");
    }
}
