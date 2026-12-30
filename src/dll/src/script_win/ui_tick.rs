//! ゲーム内のメニューの毎tickの処理（ゲームのスレッド）。
//! - `ui_only_tick`: ネットワークを開いていないときの1 tick。メニュー・キーボード2台の分け方・台本の順に入力を決める
//! - `ui_hud_tick`: 対戦のセッションがあるときのマッチ中の左上の行

use core::sync::atomic::Ordering;

use higanr_core::net_menu::Conn;
use higanr_core::script::{Engine, Status};
use higanr_core::wire::Seat;

use super::game_io::{RealTickIo, load_addrs};
use super::lan::{lan_watch_poll, request_lan};
use super::net_open::{
    OPEN_BUSY, OPEN_REOPEN, OPEN_STATE, net_opening, request_open, request_spectate, spectate_asked,
};
use super::skip_save::return_save_quit_tick;
use super::tick::{publish_script_step, script_commit, script_tick};
use super::{NET_ON, UI, UI_ON, UI_STATS};
use crate::net_game::{self, NetGame};
use crate::net_udp;
use crate::net_ui::{HudFacts, NetPhase, NetUi, UiFacts, UiOut};
use crate::netplay::NetPlay;
use crate::scripted::{self, TickIo};

/// メニューを借りる。使わない実行では`None`。借りた参照は同じtickの中で使い終えること。
pub(super) fn game_ui() -> Option<&'static mut NetUi> {
    if UI_ON.load(Ordering::Acquire) == 0 {
        return None;
    }
    // SAFETY: `UI_ON`をAcquireで1と読んだので`arm_game_ui`が設定したメニューが見える。
    // 触るのはゲームのスレッドだけ。呼び手は借りた参照をこのtickの中で使い終える。
    unsafe { (*UI.0.get()).as_mut() }
}

/// メニューのカウンタをアトミック変数へコピーする。読み取りのスレッドが本ログに書く。
pub(super) fn publish_ui_stats(ui: &NetUi) {
    let st = ui.stats();
    for (a, v) in UI_STATS.iter().zip([
        st.held_ticks,
        st.opened,
        st.intercepts,
        st.orders_sent,
        st.auto_presses,
        st.confirms,
        st.leaves,
    ]) {
        a.store(v, Ordering::Relaxed);
    }
}

/// セッションがないときのメニューの1 tick。`UiOut::action`が`Some`ならメニューが入力を占有し、ゲームへ渡す入力も済ませてある。
/// ネットワークを開く項目が選ばれたら別のスレッドに頼む。
fn ui_only_step(game: &mut NetGame<'_>) -> UiOut {
    let Some(ui) = game_ui() else {
        return UiOut::default();
    };
    // 後始末の間は「閉じている」と見せる。項目を選べるようにするため。選ばれたら後始末に続けて開く（`OPEN_REOPEN`）。
    let net = match OPEN_STATE.load(Ordering::Relaxed) {
        OPEN_BUSY | OPEN_REOPEN => NetPhase::Opening,
        _ => NetPhase::Closed,
    };
    let f = UiFacts {
        conn: Conn::Waiting,
        seat: Seat::P1,
        now: net_udp::now_unix(),
        net,
        // 接続の手順のやり直しはセッションがあるときだけ起きる。
        stall: None,
    };
    let out = ui.tick(game, &f);
    return_save_quit_tick(&out);
    if out.action.is_some() || out.open_net {
        publish_ui_stats(ui);
    }
    if out.open_net {
        request_open();
    }
    if spectate_asked(&out) {
        request_spectate();
    }
    if let Some(ask) = out.lan {
        request_lan(ask);
    }
    lan_watch_poll();
    out
}

/// マッチ中の左上の行と相手を待っている知らせを更新する。
/// `hud_facts`は前に呼んだときとの差（進め直しの数）を取るので呼ぶたびに中の値が変わる。メニューを使わない実行では呼ばない。余分な処理を足さないため。
pub(super) fn ui_hud_tick(np: &mut NetPlay) {
    let Some(ui) = game_ui() else {
        return;
    };
    match np.hud_facts() {
        Some(h) => ui.hud(true, h),
        None => ui.hud(false, HudFacts::default()),
    }
    ui.peer_wait(np.peer_wait_shown());
}

/// セッションがないときの1 tick。戻り値は`script_on_tick`と同じ。
/// メニューが入力を占有しなければ、分けているキーボード2台の入力か台本の入力を渡す。どちらもなければ0を返してゲームに読ませる。
/// 画面6ではメニューが必ず入力を占有する。カーソル4の決定がゲームに届いて内蔵のネット対戦が始まることはない。
/// セッションを組み込んだtickはここへ来ない。`route`がネットワークの経路に回す。
pub(super) fn ui_only_tick(mut engine: Option<&mut Engine>, io: &mut RealTickIo, k: u32) -> u32 {
    if NET_ON.load(Ordering::Acquire) != 0 {
        // 来ない見込み（`route`が`NET_ON`を見てから呼ぶ）。
        // 来てもゲームに入力を読ませない。画面6のカーソル4の決定が届きうるのでInputManager 3本に0を渡して戻る。
        for i in 0..3 {
            io.feed(i, 0);
        }
        return 1;
    }
    let (out, step) = {
        let mut game = NetGame::new(io, engine.as_deref_mut(), load_addrs());
        let out = ui_only_step(&mut game);
        (out, game.script_step)
    };
    publish_script_step(step, k);
    match out.action.and_then(net_game::entry_return) {
        Some(ret) => ret,
        None => {
            if let Some(ret) = split_keyboards_tick(&mut engine, io, k) {
                return ret;
            }
            match engine {
                Some(e) => script_tick(e, io, k, true),
                None => 0,
            }
        }
    }
}

/// ローカルの「人間 対 人間」で2台のキーボードを1Pと2Pに分ける。戻り値: 入力を占有したら入口の戻り値、しなければ`None`
/// 台本が動いていれば1 tick進め、`kbd=`の偽の押下をキーの表に書く。分けている間は台本の入力の代わりに2台の入力を渡す。
/// 台本の実行では本物のキーボードを登録も読みもしない。
fn split_keyboards_tick(
    engine: &mut Option<&mut Engine>,
    io: &mut RealTickIo,
    k: u32,
) -> Option<u32> {
    let ui = game_ui()?;
    if !ui.split_on() {
        return None;
    }
    if engine.is_none() {
        crate::split_kb_win::ensure_registered();
    }
    let mut stepped = None;
    if let Some(e) = engine.as_deref_mut()
        && matches!(e.status(), Status::Running { .. })
    {
        let s = scripted::advance(e, io, &load_addrs());
        if let Some(raw) = e.take_raw() {
            crate::split_kb_win::inject(&raw);
        }
        stepped = Some(s);
    }
    let act = {
        let mut game = NetGame::new(io, engine.as_deref_mut(), load_addrs());
        ui.split_step(&mut game, &crate::split_kb_win::TABLE, net_opening())
    };
    let (w1, w2) = match act {
        higanr_core::split_kb::Act::Pass => {
            return stepped.map(|s| script_commit(io, k, &s, true, true));
        }
        higanr_core::split_kb::Act::Hold(_) => (0, 0),
        higanr_core::split_kb::Act::Feed { w1, w2 } => (w1, w2),
    };
    match stepped {
        Some(mut s) => {
            s.out.feed = Some((w1, w2));
            Some(script_commit(io, k, &s, true, true))
        }
        None => {
            for (i, w) in [w1, w2, w1 | w2].into_iter().enumerate() {
                io.feed(i as u32, u32::from(w));
            }
            Some(1)
        }
    }
}
