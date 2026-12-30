//! 走査のcallの書き込みと、観戦者の早送り・リプレイの高速再生の検査。

use core::sync::atomic::{AtomicU32, Ordering};

use super::*;
use crate::script_win::{NET_ON, RealScriptHost, install_wish, rb_scan_handler};
use crate::session::ScriptHost;
use crate::stub::testkit::REAL_HOOK_TESTS;

#[test]
fn the_scan_call_is_placed_for_a_watcher_run_at_startup_or_at_open_and_players_install_whatever_they_wish()
 {
    use crate::rollback_play::tests::play_code;
    let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let reset = || {
        crate::rollback_win::set_scan_original(0);
        crate::rollback_win::set_scan_handler(None);
    };
    reset();
    crate::rollback_win::TEST_OUTPUT_RANGES_OK.store(true, Ordering::SeqCst);
    let settings = |side: &str| {
        crate::net_config::from_text(&format!(
            "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = {side}\nmode = delay\n"
        ))
        .unwrap()
        .unwrap()
    };
    let mut host = RealScriptHost {
        dll_dir: None,
        run_path: None,
        exe_dir: None,
    };
    let forbidden = crate::th09_addr::FORBIDDEN;
    // 対戦の実行（offer・answer・game）はiniが`mode = delay`でもrollbackを設置する。観戦者の実行はiniの`mode`のまま。
    use higanr_core::wire::Mode as M;
    for side in ["offer", "answer", "game"] {
        assert_eq!(install_wish(&settings(side)), M::Rollback, "{side}");
    }
    assert_eq!(install_wish(&settings("spectate")), M::Delay);
    let rb_spectator = crate::net_config::from_text(
        "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = spectate\nmode = rollback\n",
    )
    .unwrap()
    .unwrap();
    assert_eq!(install_wish(&rb_spectator), M::Rollback);
    let mut f = play_code();
    let note = arm_watch_scan_at_open_with(&mut f);
    assert!(note.starts_with("走査の call を書いた"), "{note}");
    assert_eq!(f.writes.len(), 1, "{note}");
    assert!(crate::rollback_win::scan_hooked());
    assert!(crate::rollback_win::scan_handler_is_set());
    let note = arm_watch_scan_at_open_with(&mut f);
    assert!(note.contains("書いてある"), "{note}");
    assert_eq!(f.writes.len(), 1, "2 回目で書き足した");
    reset();
    let mut f = play_code();
    let mut out = Vec::new();
    host.arm_rollback(&settings("spectate"), &mut f, forbidden, &mut out);
    assert_eq!(
        f.writes.len(),
        1,
        "観戦者の実行で書かない: {}",
        String::from_utf8_lossy(&out)
    );
    assert!(crate::rollback_win::scan_hooked());
    assert!(crate::rollback_win::scan_handler_is_set());
    reset();
    crate::rollback_win::TEST_OUTPUT_RANGES_OK.store(false, Ordering::SeqCst);
    crate::rollback_win::TEST_OUTPUT_RANGES_NG.store(true, Ordering::SeqCst);
    let mut f = play_code();
    let note = arm_watch_scan_at_open_with(&mut f);
    crate::rollback_win::TEST_OUTPUT_RANGES_NG.store(false, Ordering::SeqCst);
    assert!(note.starts_with("走査の call を書けなかった"), "{note}");
    assert!(f.writes.is_empty(), "文字の数の欄の頁を確かめずに書いた");
    reset();
}

pub(crate) static TEST_GAME_STATE: AtomicU32 = AtomicU32::new(u32::MAX);
pub(crate) static TEST_GAME_LOADING: AtomicU32 = AtomicU32::new(u32::MAX);
static FAKE_SCAN_HITS: AtomicU32 = AtomicU32::new(0);
pub(crate) static TEST_PANIC_IN_BOUNDARY: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

extern "thiscall" fn fake_scan_original(_this: u32) -> i32 {
    FAKE_SCAN_HITS.fetch_add(1, Ordering::SeqCst);
    2
}

#[test]
fn replay_playing_needs_no_session_the_replay_state_and_no_loading() {
    let state = u32::from(higanr_core::pacing::REPLAY_PLAYING_STATE);
    assert!(replay_playing_of(false, Some(state), Some(0)));
    // 上位バイトは見ない（グローバル状態のビットのワード）。
    assert!(replay_playing_of(false, Some(0x1200 | state), Some(0)));
    assert!(
        !replay_playing_of(true, Some(state), Some(0)),
        "セッション中"
    );
    for other in [0x00, 0x04, 0x0E, 0x08, 0x8C] {
        assert!(
            !replay_playing_of(false, Some(other), Some(0)),
            "{other:#x}"
        );
    }
    assert!(
        !replay_playing_of(false, Some(state), Some(1)),
        "読み込み中"
    );
    assert!(!replay_playing_of(false, None, Some(0)), "状態が読めない");
    assert!(
        !replay_playing_of(false, Some(state), None),
        "読み込みが読めない"
    );
}

#[test]
fn the_replay_scan_hook_stays_out_of_the_way_unless_planned_hooked_and_session_free() {
    let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let extra = &crate::pacing::REPLAY_EXTRA;
    extra.reset_for_test();
    crate::rollback_win::set_scan_original(0);
    FAKE_SCAN_HITS.store(0, Ordering::SeqCst);
    TEST_GAME_STATE.store(u32::MAX, Ordering::SeqCst);
    TEST_GAME_LOADING.store(u32::MAX, Ordering::SeqCst);
    // 走査のcallを書いていなければ予定があっても何もしない。
    extra.set_planned(3);
    assert_eq!(replay_scan(7), None, "書いていないのに走査を呼んだ");
    crate::rollback_win::set_scan_original(fake_scan_original as *const () as usize as u32);
    // 予定が0なら素通り（対戦のゲームスレッドが通る道に足すのはこの1回の読みだけ）。
    extra.set_planned(0);
    assert_eq!(replay_scan(7), None);
    assert_eq!(rb_scan_handler(7), None, "ハンドラ経由でも素通り");
    assert_eq!(FAKE_SCAN_HITS.load(Ordering::SeqCst), 0);
    // 予定があっても再生中と読めなければ走査は1回だけ（余分に回さない）。
    extra.set_planned(3);
    assert_eq!(replay_scan(7), Some(2));
    assert_eq!(rb_scan_handler(7), Some(2), "ハンドラが断った");
    assert_eq!(FAKE_SCAN_HITS.load(Ordering::SeqCst), 2, "1 表示 1 回");
    assert!(!crate::rollback_play_win::resim_active(), "印が残った");
    // 対戦・観戦のセッションがあるときは予定があっても触らない。
    NET_ON.store(1, Ordering::SeqCst);
    assert_eq!(replay_scan(7), None);
    assert_eq!(rb_scan_handler(7), None);
    NET_ON.store(0, Ordering::SeqCst);
    assert_eq!(FAKE_SCAN_HITS.load(Ordering::SeqCst), 2);
    extra.reset_for_test();
    crate::rollback_win::set_scan_original(0);
}

#[test]
fn the_replay_scan_call_is_written_only_on_request_and_never_during_a_session() {
    use crate::rollback_play::tests::play_code;
    let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let reset = || {
        crate::rollback_win::set_scan_original(0);
        crate::rollback_win::set_scan_handler(None);
        crate::pacing::REPLAY_EXTRA.reset_for_test();
        NET_ON.store(0, Ordering::SeqCst);
    };
    reset();
    // 要求がなければ何もしない。
    replay_scan_service();
    assert!(!crate::rollback_win::scan_hooked());
    // 対戦のセッションが立っているときは要求を受けても書かず、要求を戻す（後でまた要求できる）。
    crate::pacing::REPLAY_EXTRA.request_arm();
    NET_ON.store(1, Ordering::SeqCst);
    replay_scan_service();
    NET_ON.store(0, Ordering::SeqCst);
    assert!(!crate::rollback_win::scan_hooked(), "セッション中に書いた");
    assert!(!crate::rollback_win::scan_handler_is_set());
    assert_eq!(crate::pacing::REPLAY_EXTRA.arm_state_for_test(), 0);
    // 書く手順（偽の命令の表）: 1回書いて走査の包みのフックも設定する。2回目は書き足さない。
    crate::rollback_win::TEST_OUTPUT_RANGES_OK.store(true, Ordering::SeqCst);
    let mut f = play_code();
    let lines = replay_scan_arm_with(&mut f);
    assert_eq!(f.writes.len(), 1, "{lines:?}");
    assert!(crate::rollback_win::scan_hooked());
    assert!(crate::rollback_win::scan_handler_is_set());
    assert_eq!(
        lines[0],
        (
            true,
            "ペース: リプレイの高速再生のために、ゲームの更新の呼び出しを 1 か所書き換えました。"
                .to_string()
        )
    );
    let lines = replay_scan_arm_with(&mut f);
    assert_eq!(f.writes.len(), 1, "2 回目で書き足した");
    assert_eq!(
        lines,
        vec![(
            false,
            "ペース: リプレイの高速再生は、書き換え済みのゲームの更新の呼び出しを使います。"
                .to_string()
        )]
    );
    // 期待バイト列が合わなければ1バイトも書かず、簡潔にも1行残す。
    reset();
    let mut f = play_code();
    f.mem.insert(crate::th09_addr::RESIM_SITES[0].addr, 0x90);
    let lines = replay_scan_arm_with(&mut f);
    assert!(f.writes.is_empty(), "不一致なのに書いた");
    assert!(!crate::rollback_win::scan_hooked());
    assert!(!crate::rollback_win::scan_handler_is_set());
    assert_eq!(lines.len(), 2);
    assert_eq!(
        lines[0],
        (
            true,
            "ペース: ゲームの更新の呼び出しの書き換え不能（不一致）。垂直同期を取るフルスクリーンでのリプレイの高速再生は無効です。"
                .to_string()
        )
    );
    assert!(!lines[1].0, "詳細は簡潔に出さない");
    // 文字の数のフィールドが読み書きできないページなら書かない。
    reset();
    crate::rollback_win::TEST_OUTPUT_RANGES_OK.store(false, Ordering::SeqCst);
    crate::rollback_win::TEST_OUTPUT_RANGES_NG.store(true, Ordering::SeqCst);
    let mut f = play_code();
    let lines = replay_scan_arm_with(&mut f);
    crate::rollback_win::TEST_OUTPUT_RANGES_NG.store(false, Ordering::SeqCst);
    assert!(f.writes.is_empty());
    assert!(
        lines[0]
            .1
            .contains("書き換え不能（文字の数のフィールドが書き込み不能）"),
        "{lines:?}"
    );
    reset();
}

#[test]
fn an_already_written_scan_call_gets_its_handler_and_a_failed_write_leaves_nothing_behind() {
    use crate::rollback_play::tests::play_code;
    let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let reset = || {
        crate::rollback_win::set_scan_original(0);
        crate::rollback_win::set_scan_handler(None);
        crate::rollback_win::TEST_OUTPUT_RANGES_OK.store(false, Ordering::SeqCst);
    };
    reset();
    crate::rollback_win::TEST_OUTPUT_RANGES_OK.store(true, Ordering::SeqCst);
    // 走査のcallは書いてあるのにフックがない（rollbackの設置が一部だけ書けた実行など）。
    // 高速再生の経路もルームで観戦の経路も、書かずにフックだけ設定する。
    crate::rollback_win::set_scan_original(fake_scan_original as *const () as usize as u32);
    assert!(!crate::rollback_win::scan_handler_is_set());
    let mut f = play_code();
    let lines = replay_scan_arm_with(&mut f);
    assert!(f.writes.is_empty(), "書いてあるのに書いた");
    assert!(
        crate::rollback_win::scan_handler_is_set(),
        "フックが未設定のまま「使います」と出した: {lines:?}"
    );
    assert_eq!(lines.len(), 1);
    crate::rollback_win::set_scan_handler(None);
    let note = arm_watch_scan_at_open_with(&mut f);
    assert!(note.contains("書いてある"), "{note}");
    assert!(f.writes.is_empty());
    assert!(
        crate::rollback_win::scan_handler_is_set(),
        "ルームで観戦の経路がフックを設定しない"
    );
    // 書き込みに失敗したら、書く前に設定した元の飛び先を戻す（書いたと見えない）。フックも設定しない。
    for via_open in [false, true] {
        reset();
        crate::rollback_win::TEST_OUTPUT_RANGES_OK.store(true, Ordering::SeqCst);
        let mut f = play_code();
        f.fail_write_at = Some(crate::th09_addr::RESIM_SITES[0].addr + 1);
        if via_open {
            let note = arm_watch_scan_at_open_with(&mut f);
            assert!(note.starts_with("走査の call を書けなかった"), "{note}");
        } else {
            let lines = replay_scan_arm_with(&mut f);
            assert!(lines[0].0 && lines[0].1.contains("書き換え不能（書き込み不能）"));
        }
        assert!(f.writes.is_empty());
        assert!(
            !crate::rollback_win::scan_hooked(),
            "書けなかったのに書いたと見える (open {via_open})"
        );
        assert!(!crate::rollback_win::scan_handler_is_set());
    }
    reset();
}

#[test]
fn extra_updates_run_in_a_replay_and_a_panic_stops_only_the_replay_speed() {
    let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let extra = &crate::pacing::REPLAY_EXTRA;
    extra.reset_for_test();
    crate::rollback_win::set_scan_original(fake_scan_original as *const () as usize as u32);
    crate::rollback_win::set_scan_handler(Some(rb_scan_handler));
    let state = u32::from(higanr_core::pacing::REPLAY_PLAYING_STATE);
    TEST_GAME_STATE.store(state, Ordering::SeqCst);
    TEST_GAME_LOADING.store(0, Ordering::SeqCst);
    FAKE_SCAN_HITS.store(0, Ordering::SeqCst);
    // 再生中で予定が3なら1回の表示で走査を4回呼ぶ。余分な3回は`RESIM_TICK`が1になり、終わると0に戻る。
    extra.set_planned(3);
    assert_eq!(rb_scan_handler(7), Some(2));
    assert_eq!(FAKE_SCAN_HITS.load(Ordering::SeqCst), 4);
    assert!(!crate::rollback_play_win::resim_active(), "印が残った");
    assert_eq!(
        extra.take_stats().map(|s| (s.displays, s.ran)),
        Some((1, 3))
    );
    // 読み込み中は1回だけ。
    TEST_GAME_LOADING.store(1, Ordering::SeqCst);
    FAKE_SCAN_HITS.store(0, Ordering::SeqCst);
    assert_eq!(rb_scan_handler(7), Some(2));
    assert_eq!(FAKE_SCAN_HITS.load(Ordering::SeqCst), 1);
    TEST_GAME_LOADING.store(0, Ordering::SeqCst);
    // 余分な更新の途中でパニックしてもここで受ける。最初の走査の戻り値を返し、高速再生だけを止める。
    // 包みまで届くとフックが外れて以後のrollbackの対戦が包みを通らなくなるので、フックは残っていること。
    FAKE_SCAN_HITS.store(0, Ordering::SeqCst);
    TEST_PANIC_IN_BOUNDARY.store(true, Ordering::SeqCst);
    extra.set_planned(3);
    assert_eq!(rb_scan_handler(7), Some(2), "パニックを受けて戻り値を返す");
    assert_eq!(
        FAKE_SCAN_HITS.load(Ordering::SeqCst),
        1,
        "更新を余分に回した"
    );
    assert!(!crate::rollback_play_win::resim_active(), "印が残った");
    assert_eq!(extra.planned(), 0, "止めていない");
    extra.set_planned(3);
    assert_eq!(extra.planned(), 0, "止めた後に予定を立てられる");
    assert!(crate::rollback_win::scan_handler_is_set(), "フックが外れた");
    assert_eq!(rb_scan_handler(7), None, "止めた後も走査を呼ぶ");
    TEST_GAME_STATE.store(u32::MAX, Ordering::SeqCst);
    TEST_GAME_LOADING.store(u32::MAX, Ordering::SeqCst);
    extra.reset_for_test();
    crate::rollback_win::set_scan_original(0);
    crate::rollback_win::set_scan_handler(None);
}
