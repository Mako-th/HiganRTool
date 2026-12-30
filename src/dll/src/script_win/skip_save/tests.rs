//! 保存の画面を飛ばす処理の検査。入力の入口から通す検査も含む。

use super::*;
use crate::net_udp;
use crate::script_win::net_open::{OPEN_BUSY, OPEN_STATE, PENDING};
use crate::script_win::tests::{
    FAKE_DATA, arm_menu_run, disarm_menu_run, fake_addrs, fake_match_screen, feed_fn_addr,
    hook_tick, local_fn_addr, pending_box, prepare_entry,
};
use crate::script_win::ui_tick::game_ui;
use crate::script_win::*;
use crate::spectate_watch::{WATCH_MARGIN_FRAMES, WatchConfig, WatchSlot};
use crate::stub::testkit::{AFTER, REAL_HOOK_TESTS, load};
use higanr_core::script::parse;

/// 偽のメモリ（`fake_mem`）に置くグローバル状態ワードのアドレス。本物と同じにする。違うと照合する命令に入っているアドレスと合わずに断られる。
const FAKE_STATE: u32 = crate::th09_addr::GLOBAL_STATE;

fn skip_reset() {
    SKIP_WATCH.store(0, Ordering::SeqCst);
    for a in [&SKIP_SET, &SKIP_ALREADY, &SKIP_CLEAR_RETRY]
        .into_iter()
        .chain(SKIP_REFUSED.iter())
        .chain(SKIP_CLEARED.iter())
    {
        a.store(0, Ordering::SeqCst);
    }
    SKIP_SITE_AT.store(SAVE_SKIP_SITE.addr, Ordering::SeqCst);
}

#[test]
fn save_skip_wiring_sets_checks_and_clears_through_own_memory() {
    let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let addrs_before = ADDRS[3].load(Ordering::SeqCst);
    ADDRS[3].store(FAKE_STATE, Ordering::SeqCst);
    fake_mem::enable();
    skip_reset();
    let good = SAVE_SKIP_SITE.expected;
    let mut bad = [0u8; 9];
    bad.copy_from_slice(good);
    bad[8] ^= 0x01;
    SKIP_SITE_AT.store(good.as_ptr() as usize as u32, Ordering::SeqCst);
    let word = || fake_mem::get(FAKE_STATE).unwrap();
    fake_mem::set(FAKE_STATE, 0x0001_0004);

    assert_eq!(save_skip_mark(false), Marked::Refused(SkipRefuse::NotSaved));
    assert_eq!(word(), 0x0001_0004);
    assert_eq!(watch_of(SKIP_WATCH.load(Ordering::SeqCst)), Watch::Idle);
    SKIP_SITE_AT.store(bad.as_ptr() as usize as u32, Ordering::SeqCst);
    assert_eq!(
        save_skip_mark(true),
        Marked::Refused(SkipRefuse::SiteMismatch)
    );
    assert_eq!(word(), 0x0001_0004, "照合が外れたのに書いた");
    SKIP_SITE_AT.store(good.as_ptr() as usize as u32, Ordering::SeqCst);
    for off in [1u32, 4] {
        let shifted = FAKE_STATE + off;
        ADDRS[3].store(shifted, Ordering::SeqCst);
        fake_mem::set(shifted, 0x0001_0004);
        assert_eq!(
            save_skip_mark(true),
            Marked::Refused(SkipRefuse::SiteTarget),
            "ずれ {off}"
        );
        assert_eq!(
            fake_mem::get(shifted),
            Some(0x0001_0004),
            "ずれ {off} のワードに書いた"
        );
        assert_eq!(watch_of(SKIP_WATCH.load(Ordering::SeqCst)), Watch::Idle);
    }
    ADDRS[3].store(FAKE_STATE, Ordering::SeqCst);
    assert_eq!(word(), 0x0001_0004);
    assert_eq!(save_skip_mark(true), Marked::Set);
    assert_eq!(word(), 0x0001_0004 | CONTINUED_BIT);
    save_skip_step(true, None);
    save_skip_step(false, Some(1));
    assert_eq!(word() & CONTINUED_BIT, CONTINUED_BIT, "15 より前に落とした");
    save_skip_step(false, Some(14));
    save_skip_step(false, Some(15));
    assert_eq!(word() & CONTINUED_BIT, CONTINUED_BIT);
    save_skip_step(false, Some(1));
    assert_eq!(word(), 0x0001_0004, "タイトルで落とさない");
    assert_eq!(watch_of(SKIP_WATCH.load(Ordering::SeqCst)), Watch::Idle);
    assert_eq!(save_skip_mark(true), Marked::Set);
    save_skip_step(false, None);
    save_skip_step(true, None);
    assert_eq!(word(), 0x0001_0004, "次のマッチで落とさない");
    assert_eq!(save_skip_mark(true), Marked::Set);
    save_skip_abandon();
    assert_eq!(word(), 0x0001_0004, "パニックで落とさない");
    fake_mem::set(FAKE_STATE, 0x0000_2004);
    assert_eq!(save_skip_mark(true), Marked::AlreadySet);
    for (m, s) in [(false, Some(14)), (false, Some(1)), (true, None)] {
        save_skip_step(m, s);
    }
    assert_eq!(word(), 0x0000_2004, "ゲームの印を落とした");
    let text = save_skip_text();
    for want in [
        "立てた 3 回",
        "もう立っていた 1 回",
        "このマッチの自動保存が保存関数を呼んでいない 1 回",
        "分岐のバイト列が期待と違う 1 回",
        "分岐が見るアドレス・ビットが書くワードと違う 2 回",
        "タイトル 1 回・次のマッチ 1 回",
    ] {
        assert!(text.contains(want), "{want}: {text}");
    }
    skip_reset();
    fake_mem::clear();
    ADDRS[3].store(addrs_before, Ordering::SeqCst);
}

#[test]
fn save_quit_tick_marks_only_when_the_autosave_ran() {
    let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let addrs_before = ADDRS[3].load(Ordering::SeqCst);
    ADDRS[3].store(FAKE_STATE, Ordering::SeqCst);
    fake_mem::enable();
    skip_reset();
    SKIP_SITE_AT.store(
        SAVE_SKIP_SITE.expected.as_ptr() as usize as u32,
        Ordering::SeqCst,
    );
    let peer = std::net::SocketAddr::from(([127, 0, 0, 1], 9));
    let (mut net, _th) =
        net_udp::open(std::net::SocketAddr::from(([127, 0, 0, 1], 0)), &[peer]).unwrap();
    let cfg = higanr_core::link::Config::single(
        higanr_core::handshake::Config {
            session_id: 1,
            role_nonce: 1,
            latency: 2,
            name: higanr_core::handshake::Name::new("t"),
            host_seat: higanr_core::wire::Seat::P1,
        },
        higanr_core::auth::Secret([1; 16]),
        peer,
        higanr_core::seal::KeySeed([0x4B; 32]),
    );
    let mut np = NetPlay::new(cfg, netplay::Config::default(), &mut net);
    let word = || fake_mem::get(FAKE_STATE).unwrap();
    let not_saved = SkipRefuse::ALL
        .iter()
        .position(|&r| r == SkipRefuse::NotSaved)
        .unwrap();
    fake_mem::set(FAKE_STATE, 0x0001_0004);

    crate::replay_save_win::set_seg_saved_for_test(true, true);
    save_quit_tick(&mut np);
    assert_eq!(word(), 0x0001_0004, "頼みが無いのに立てた");
    assert_eq!(SKIP_SET.load(Ordering::SeqCst), 0);
    assert_eq!(SKIP_REFUSED[not_saved].load(Ordering::SeqCst), 0);
    for (armed, saved) in [(false, false), (false, true), (true, false)] {
        crate::replay_save_win::set_seg_saved_for_test(armed, saved);
        assert!(!crate::replay_save_win::saved_this_seg(), "検査の前提");
        np.set_save_quit();
        save_quit_tick(&mut np);
        assert_eq!(
            word(),
            0x0001_0004,
            "入っている {armed}・呼んだ {saved} で立てた"
        );
        assert_eq!(watch_of(SKIP_WATCH.load(Ordering::SeqCst)), Watch::Idle);
    }
    assert_eq!(
        SKIP_REFUSED[not_saved].load(Ordering::SeqCst),
        3,
        "呼んでいないマッチの頼みを数えていない（配線が `mark` へ届いていない）"
    );
    crate::replay_save_win::set_seg_saved_for_test(true, true);
    np.set_save_quit();
    save_quit_tick(&mut np);
    assert_eq!(
        word(),
        0x0001_0004 | CONTINUED_BIT,
        "呼んだマッチで立てない"
    );
    assert_eq!(SKIP_SET.load(Ordering::SeqCst), 1);
    assert_eq!(watch_of(SKIP_WATCH.load(Ordering::SeqCst)), Watch::Leaving);
    save_quit_tick(&mut np);
    assert_eq!(
        SKIP_SET.load(Ordering::SeqCst),
        1,
        "1 回の頼みで 2 回立てた"
    );

    crate::replay_save_win::set_seg_saved_for_test(false, false);
    skip_reset();
    fake_mem::clear();
    ADDRS[3].store(addrs_before, Ordering::SeqCst);
}

#[test]
fn watch_save_quit_tick_marks_for_a_watcher_even_without_an_autosave() {
    let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let addrs_before = ADDRS[3].load(Ordering::SeqCst);
    ADDRS[3].store(FAKE_STATE, Ordering::SeqCst);
    fake_mem::enable();
    skip_reset();
    SKIP_SITE_AT.store(
        SAVE_SKIP_SITE.expected.as_ptr() as usize as u32,
        Ordering::SeqCst,
    );
    let mut wp = WatchPlay::new(
        Arc::new(WatchSlot::new()),
        WatchConfig {
            wait_budget_us: 16_000,
            margin_frames: WATCH_MARGIN_FRAMES,
            require_net_selection: true,
            ff_fps: higanr_core::spectate_pace::FF_FPS_DEFAULT,
        },
    );
    let word = || fake_mem::get(FAKE_STATE).unwrap();
    fake_mem::set(FAKE_STATE, 0x0001_0004);

    crate::replay_save_win::set_seg_saved_for_test(false, false);
    watch_save_quit_tick(&mut wp);
    assert_eq!(word(), 0x0001_0004, "頼みが無いのに立てた");
    assert_eq!(SKIP_SET.load(Ordering::SeqCst), 0);
    let mut bad = [0u8; 9];
    bad.copy_from_slice(SAVE_SKIP_SITE.expected);
    bad[8] ^= 0x01;
    SKIP_SITE_AT.store(bad.as_ptr() as usize as u32, Ordering::SeqCst);
    wp.set_save_quit_for_test();
    watch_save_quit_tick(&mut wp);
    assert_eq!(word(), 0x0001_0004, "照合が外れたのに書いた");
    SKIP_SITE_AT.store(
        SAVE_SKIP_SITE.expected.as_ptr() as usize as u32,
        Ordering::SeqCst,
    );
    assert!(!crate::replay_save_win::saved_this_seg(), "検査の前提");
    wp.set_save_quit_for_test();
    watch_save_quit_tick(&mut wp);
    assert_eq!(
        word(),
        0x0001_0004 | CONTINUED_BIT,
        "自動保存の無い観戦者で立てない"
    );
    assert_eq!(SKIP_SET.load(Ordering::SeqCst), 1);
    assert_eq!(watch_of(SKIP_WATCH.load(Ordering::SeqCst)), Watch::Leaving);
    watch_save_quit_tick(&mut wp);
    assert_eq!(
        SKIP_SET.load(Ordering::SeqCst),
        1,
        "1 回の頼みで 2 回立てた"
    );

    skip_reset();
    fake_mem::clear();
    ADDRS[3].store(addrs_before, Ordering::SeqCst);
}

#[test]
fn the_return_flows_save_quit_marks_only_when_the_autosave_ran() {
    let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let addrs_before = ADDRS[3].load(Ordering::SeqCst);
    ADDRS[3].store(FAKE_STATE, Ordering::SeqCst);
    fake_mem::enable();
    skip_reset();
    SKIP_SITE_AT.store(
        SAVE_SKIP_SITE.expected.as_ptr() as usize as u32,
        Ordering::SeqCst,
    );
    let word = || fake_mem::get(FAKE_STATE).unwrap();
    fake_mem::set(FAKE_STATE, 0x0001_0004);
    let asked = UiOut {
        save_quit: true,
        ..UiOut::default()
    };
    crate::replay_save_win::set_seg_saved_for_test(true, true);
    return_save_quit_tick(&UiOut::default());
    assert_eq!(word(), 0x0001_0004, "戻り道が見ていないのに立てた");
    crate::replay_save_win::set_seg_saved_for_test(true, false);
    return_save_quit_tick(&asked);
    assert_eq!(word(), 0x0001_0004, "自動保存が呼んでいないマッチで立てた");
    crate::replay_save_win::set_seg_saved_for_test(true, true);
    return_save_quit_tick(&asked);
    assert_eq!(word(), 0x0001_0004 | CONTINUED_BIT);
    assert_eq!(watch_of(SKIP_WATCH.load(Ordering::SeqCst)), Watch::Leaving);

    crate::replay_save_win::set_seg_saved_for_test(false, false);
    skip_reset();
    fake_mem::clear();
    ADDRS[3].store(addrs_before, Ordering::SeqCst);
}

/// 後始末が済んだ後のメニューだけの経路（入口 → `ui_only_tick`）でも戻り道がマッチを止め、「保存して終了」を見たtickに保存の画面を飛ばそうとする。
#[test]
fn the_menu_only_path_freezes_the_match_and_marks_the_save_skip_for_the_return_flow() {
    use crate::th09_addr::{
        LOADING, MATCH_END_MENU, PAUSE, SUP_SCENE_CUR, SUP_SCENE_REQ, SUPERVISOR,
    };
    let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    prepare_entry(3);
    fake_match_screen(0);
    arm_menu_run([0, 0, 0]);
    let board: &'static crate::net_ui::Board = Box::leak(Box::new(crate::net_ui::Board::new()));
    let ini = Shape {
        mode: higanr_core::wire::Mode::Rollback,
        delay: 1,
    };
    // SAFETY: 検査は`REAL_HOOK_TESTS`の下で1本ずつ。ゲームのスレッドの入口はこの後の`hook_tick`からしか来ない。
    unsafe {
        *UI.0.get() = Some(NetUi::new(ini, Arc::new(UiLink::new()), board).with_return_flow(None))
    };
    game_ui()
        .expect("メニュー")
        .on_lost(higanr_core::return_flow::Why::PeerLeft);
    for (a, v) in [
        (SUPERVISOR + SUP_SCENE_CUR, 2),
        (SUPERVISOR + SUP_SCENE_REQ, 2),
        (LOADING, 0),
        (PAUSE, 0),
        (MATCH_END_MENU, 0),
    ] {
        fake_mem::set(a, v);
    }
    for t in 0..higanr_core::return_flow::HOLD_TICKS {
        let (feeds, hits) = hook_tick();
        assert!(
            feeds.is_empty() && hits == 0,
            "tick {t}: 入力止めの間に feed した・poll へ任せた"
        );
        // 描画だけのフレームの出口（`fake_exit`）を通るとeaxが3になる。
        assert_eq!(
            load(&AFTER)[0],
            3,
            "tick {t}: マッチを描画だけのフレームで止めていない"
        );
    }
    // 飛ばそうとしたかどうかは、自動保存をしていないマッチとして断った回数で見る。この断りはメモリに触る前に出る。
    // 実際に飛ばす判断は`the_return_flows_save_quit_marks_only_when_the_autosave_ran`で見る。
    skip_reset();
    crate::replay_save_win::set_seg_saved_for_test(false, false);
    let not_saved = SkipRefuse::ALL
        .iter()
        .position(|&r| r == SkipRefuse::NotSaved)
        .unwrap();
    hook_tick();
    assert_eq!(
        SKIP_REFUSED[not_saved].load(Ordering::SeqCst),
        0,
        "切替の前に頼んだ"
    );
    fake_mem::set(SUPERVISOR + SUP_SCENE_REQ, netplay::REQ_SAVE_AND_QUIT);
    hook_tick();
    assert_eq!(
        SKIP_REFUSED[not_saved].load(Ordering::SeqCst),
        1,
        "戻り道の「保存して終了」で保存の画面を飛ばす印を頼んでいない"
    );

    skip_reset();
    disarm_menu_run();
}

/// 上と同じことを、終わったセッションがまだ残っている経路（入口 → `net_tick` → `net_input`）で見る。
#[test]
fn the_net_path_also_marks_the_save_skip_for_the_return_flow() {
    use crate::th09_addr::{
        LOADING, MATCH_END_MENU, PAUSE, SUP_SCENE_CUR, SUP_SCENE_REQ, SUPERVISOR,
    };
    let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    prepare_entry(3);
    fake_match_screen(0);
    arm_menu_run([0, 0, 0]);
    let board: &'static crate::net_ui::Board = Box::leak(Box::new(crate::net_ui::Board::new()));
    let ini = Shape {
        mode: higanr_core::wire::Mode::Rollback,
        delay: 1,
    };
    // SAFETY: 検査は`REAL_HOOK_TESTS`の下で1本ずつ。ゲームのスレッドの入口はこの後の`hook_tick`からしか来ない。
    unsafe {
        *UI.0.get() = Some(NetUi::new(ini, Arc::new(UiLink::new()), board).with_return_flow(None))
    };
    OPEN_STATE.store(OPEN_BUSY, Ordering::SeqCst);
    *PENDING.lock().unwrap() = Some(Ok(pending_box()));
    hook_tick();
    assert_eq!(
        NET_ON.load(Ordering::SeqCst),
        1,
        "検査の前提: セッションを置いた"
    );
    // SAFETY: 同上（入口の外。セッションに触るのはこの検査だけ）。
    match unsafe { (*NET.0.get()).as_mut() } {
        Some(Slot::Play(s)) => s.np.close(higanr_core::wire::ByeReason::Disconnected),
        _ => panic!("対戦者のセッションが無い"),
    }
    game_ui()
        .expect("メニュー")
        .on_lost(higanr_core::return_flow::Why::Lost);
    for (a, v) in [
        (SUPERVISOR + SUP_SCENE_CUR, 2),
        (SUPERVISOR + SUP_SCENE_REQ, 2),
        (LOADING, 0),
        (PAUSE, 0),
        (MATCH_END_MENU, 0),
    ] {
        fake_mem::set(a, v);
    }
    for _ in 0..higanr_core::return_flow::HOLD_TICKS {
        hook_tick();
    }
    skip_reset();
    crate::replay_save_win::set_seg_saved_for_test(false, false);
    let not_saved = SkipRefuse::ALL
        .iter()
        .position(|&r| r == SkipRefuse::NotSaved)
        .unwrap();
    fake_mem::set(SUPERVISOR + SUP_SCENE_REQ, netplay::REQ_SAVE_AND_QUIT);
    hook_tick();
    assert_eq!(
        NET_ON.load(Ordering::SeqCst),
        1,
        "検査の前提: ネットワークの経路のまま"
    );
    assert_eq!(
        SKIP_REFUSED[not_saved].load(Ordering::SeqCst),
        1,
        "ネットワークの経路で戻り道の「保存して終了」の印を頼んでいない"
    );

    skip_reset();
    disarm_menu_run();
}

#[test]
fn save_skip_is_watched_at_the_entry_and_dropped_on_panic() {
    let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    prepare_entry(2);
    arm(
        parse("scene=2 wait=100 p1=Z\n").unwrap(),
        fake_addrs(),
        feed_fn_addr(),
        local_fn_addr(),
    )
    .unwrap();
    start().unwrap();
    skip_reset();
    let st = &FAKE_DATA[2];
    st.store(0x0001_2004, Ordering::SeqCst);
    SKIP_WATCH.store(watch_code(Watch::Away), Ordering::SeqCst);
    script_on_tick(0);
    assert_eq!(
        st.load(Ordering::SeqCst),
        0x0001_0004,
        "入口の頭で落とさない"
    );
    assert_eq!(watch_of(SKIP_WATCH.load(Ordering::SeqCst)), Watch::Idle);
    st.store(0x0000_2004, Ordering::SeqCst);
    script_on_tick(1);
    assert_eq!(st.load(Ordering::SeqCst), 0x0000_2004);
    st.store(0x0001_2004, Ordering::SeqCst);
    SKIP_WATCH.store(watch_code(Watch::Passed), Ordering::SeqCst);
    PANIC_NEXT.store(true, Ordering::SeqCst);
    assert_eq!(script_on_tick(2), 0);
    assert_eq!(SCRIPT_ON.load(Ordering::SeqCst), 0, "検査の前提");
    assert_eq!(
        st.load(Ordering::SeqCst),
        0x0001_0004,
        "パニックで落とさない"
    );
    stop();
    skip_reset();
}
