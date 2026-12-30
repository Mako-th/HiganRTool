//! ゲームのスレッドの毎tickの処理。入力の入口が`script_on_tick`を、マッチの開始のフックが`match_start_on`を呼ぶ。
//!
//! `script_on_tick`の1 tick:
//! 1. rollbackのフックが呼んだ走査の中ならフックの指示どおりに入力を渡し、2〜4を飛ばす（`rb_tick`）
//! 2. 保存の画面を飛ばすビットの監視・リプレイの自動保存・開き終わったセッションの組み込みをする（`route`）
//! 3. 入力を決める。対戦（`net_tick`）・観戦（`watch_tick`）・ゲーム内のメニューだけ（`ui_only_tick`）・台本だけ（`script_tick`）のどれか1つ
//! 4. 台本の無敵・ライフ・ゲージを書く（`state_tick`）
//! 5. スクリーンショットのキーを見る（`shot_tick`）
//!
//! メモリの確保・ファイル・ロック待ちはしない。例外は人がメニューで選んだtickに別のスレッドを作るとき。パニックは2つの入口で受けてゲームへ出さない。

use core::sync::atomic::Ordering;
use std::panic::{AssertUnwindSafe, catch_unwind};

use higanr_core::script::{Engine, Status};

use super::game_io::{RealTickIo, load_addrs, real_io};
use super::lan::{lan_watch_poll, request_lan};
use super::net_close::{RELINK_GRACE, relink_teardown, watch_teardown};
use super::net_open::{poll_pending, request_spectate, spectate_asked};
use super::skip_save::{
    return_save_quit_tick, save_quit_tick, save_skip_abandon, save_skip_tick, watch_save_quit_tick,
};
use super::ui_tick::{game_ui, publish_ui_stats, ui_hud_tick, ui_only_tick};
use super::{
    ENGINE, FED, HAS_SCRIPT, KEEP_AFTER_SCRIPT, LINE, MATCH_FOREIGN, MATCH_NESTED, NET, NET_ON,
    NetSlot, RB_HELD, RB_STRAY, SCRIPT_ON, STATE, STATE_SLOTS, STEP, Slot, TICKS, TYPED_DROPPED,
    TYPED_PUSHED, UI_ON, WatchNetSlot, claim_game_tid, net_panicked, on_game_thread,
};
use crate::feeds::FEED_RING;
use crate::net_config::AfterScript;
use crate::net_game::{self, NetGame, ScriptStep};
use crate::net_udp;
use crate::net_ui::{self, LanAsk};
use crate::net_watch::{NET_FRAMES, NET_STATUS};
use crate::netplay::{self, Action, NetPlay};
use crate::scripted::{self, RunState, TickIo};
use crate::shot_win;
use crate::spectate_join;
use crate::spectate_watch::WATCH_STATUS;
use crate::state_ops::{self, Refuse, STATE_LOG};

#[cfg(test)]
use super::{FORCE_RET, MATCH_ON_CALLS, PANIC_NEXT};

fn publish(s: Status) {
    let (step, line) = match s {
        Status::Running { step } => (step as u32, 0),
        Status::Done => (STEP.load(Ordering::Relaxed), 0),
        Status::Aborted { step, line } => (step as u32, line),
    };
    STEP.store(step, Ordering::Relaxed);
    LINE.store(line, Ordering::Relaxed);
    STATE.store(RunState::of(s).code(), Ordering::Release);
}

/// 入力の入口（`stub.rs`）が`SCRIPT_ON`が0でないときに毎tick呼ぶ。`k`はtickの番号。
/// 戻り値:
/// - 0: 元の飛び先（poll_all）へ進み、ゲーム自身が入力を読む
/// - 1: poll_allを呼ばずに戻る。ゲームへ渡す入力はこのツールが決める
/// - 2: 描画だけのフレームにする。ネットワークの経路だけが返す
///
/// パニックを受けたら台本・ネットワーク・撮影を止めて0を返す。ゲームは自分で読む入力で続く。
pub extern "C" fn script_on_tick(k: u32) -> u32 {
    match catch_unwind(AssertUnwindSafe(|| tick_inner(k))) {
        Ok(r) => r,
        Err(_) => {
            SCRIPT_ON.store(0, Ordering::SeqCst);
            UI_ON.store(0, Ordering::SeqCst);
            net_panicked();
            // rollbackのフックが開いていたメモリの確保の向け先と監視を閉じる。ネットワークを止めた後はフックが動かず、開いたまま残る。
            crate::rollback_win::RB_REDIRECT.store(0, Ordering::SeqCst);
            crate::rollback_win::RB_WATCH.store(0, Ordering::SeqCst);
            shot_win::set_off();
            crate::shot_key_win::clear();
            // 入口が閉じると監視できないので保存の画面を飛ばすビットが1なら0に戻す。残すと新しく始める処理を通らずに画面15へ来たときに保存の画面が飛んでしまう。
            save_skip_abandon();
            STATE.store(RunState::Panicked.code(), Ordering::SeqCst);
            0
        }
    }
}

fn tick_inner(k: u32) -> u32 {
    let ret = tick_body(k);
    shot_tick(ret);
    ret
}

/// 自分のPCだけで撮るスクリーンショット（`shot_key_win`）のキーを毎tick読む。
/// 戻り値`ret`が0でないtickは、このツールが入力を渡したか描画だけのフレームなのでゲームはPキーを読まない。代わりにここで読む。
/// 0のtickはゲームが自分で読むので何もしない。どの経路の結果も`ret`に集まるので判断はここだけでよい。
/// 進め直しと観戦者の早送りの間は1フレームに何度も呼ばれるので読まない。
fn shot_tick(ret: u32) {
    if !crate::shot_key_win::armed() || crate::rollback_play_win::resim_active() {
        return;
    }
    crate::shot_key_win::on_tick(ret != 0, HAS_SCRIPT.load(Ordering::Relaxed) != 0);
}

fn tick_body(k: u32) -> u32 {
    if SCRIPT_ON.load(Ordering::Acquire) == 0 {
        return 0;
    }
    let Some(mut io) = real_io() else {
        SCRIPT_ON.store(0, Ordering::SeqCst);
        return 0;
    };
    #[cfg(test)]
    if PANIC_NEXT.swap(false, Ordering::SeqCst) {
        panic!("検査: 台本の中のパニック");
    }
    #[cfg(test)]
    {
        let r = FORCE_RET.swap(0, Ordering::SeqCst);
        if r != 0 {
            return r - 1;
        }
    }
    // rollbackのフックが走査を呼んでいる間はフックの指示（渡す入力ワードか描画だけ）に従う。
    // 台本・ネットワーク・自動保存・状態の操作には触らない。フックがセッションと台本を借りている（`RB_HELD`）。
    if let Some(r) = rb_tick(&mut io) {
        return r;
    }
    if RB_HELD.load(Ordering::Acquire) != 0 {
        // フックが借りているのに指示がない（来ない見込み）。0を返すと本物のキーボードの入力がrollbackのtickに入ってしまう。
        RB_STRAY.fetch_add(1, Ordering::Relaxed);
        return 1;
    }
    let r = route(&mut io, k);
    state_tick(&mut io, k);
    r
}

/// rollbackのフックの指示があれば入力を渡し、入口の戻り値を返す。指示がなければ`None`。
/// 自分の入力はここで読まない。フックが1フレームに1回だけ読んである。
/// 進め直しのtickは台本の時計（`TICKS`）に数えない。
fn rb_tick(io: &mut RealTickIo) -> Option<u32> {
    if !crate::rollback_play_win::armed() {
        return None;
    }
    let r = crate::rollback_play_win::input_hook(&mut |p1, p2, w2| {
        for (i, w) in [p1, p2, w2].into_iter().enumerate() {
            io.feed(i as u32, u32::from(w));
        }
    })?;
    if !crate::rollback_play_win::resim_active() {
        TICKS.fetch_add(1, Ordering::Relaxed);
    }
    Some(r)
}

/// 台本の無敵・ライフ・ゲージの操作と文字の入力をする。どの経路のtickでも入口へ戻る前に1回呼ぶ（rollbackのフックが走査を呼んでいるtickを除く）。台本がないときと`SCRIPT_ON`が0のときは何もしない。
fn state_tick(io: &mut RealTickIo, k: u32) {
    // このtickの中で台本が終わって`SCRIPT_ON`が0になっていたら台本に触らない。0の間は読み取りのスレッドが`arm`で入れ替えることがある。
    // 1なら入れ替わらない。1から0にするのはゲームのスレッドだけなのでこの関数の間に0になることはない。
    if SCRIPT_ON.load(Ordering::Acquire) == 0 {
        return;
    }
    // SAFETY: `SCRIPT_ON`をAcquireで1と読んだので`arm`が設定した台本が見える。
    // ここはゲームのスレッドで、`route`の中の借用は終わっている。
    let Some(engine) = (unsafe { (*ENGINE.0.get()).as_mut() }) else {
        return;
    };
    let slots = [
        STATE_SLOTS[0].load(Ordering::Relaxed),
        STATE_SLOTS[1].load(Ordering::Relaxed),
    ];
    // ネットワークの実行では書かない。自分のゲームだけが変わって相手とずれるため。
    let refuse = (NET_ON.load(Ordering::Acquire) != 0).then_some(Refuse::Net);
    state_ops::apply(engine, io, slots, k, &STATE_LOG, refuse);
    // 台本の`type=`・`bs=`・`enter=`。ルーム名の入力欄に文字を足す。OSのキー入力は作らない。入力欄が閉じていれば入らない。メニューは次のtickに読む。
    if let Some(t) = engine.take_typed() {
        let n = t.unit_count();
        let pushed = crate::text_input_win::push_script((0..n).filter_map(|i| t.unit(i)));
        TYPED_PUSHED.fetch_add(pushed as u32, Ordering::Relaxed);
        TYPED_DROPPED.fetch_add(n.saturating_sub(pushed) as u32, Ordering::Relaxed);
    }
}

/// リプレイの自動保存に渡す対戦のセッションか観戦の情報。
/// 観戦では見ているマッチの1Pと2Pの名前を渡す。まだ受けていなければ`WaitingForNames`になり、その間は保存しない。
pub(super) fn save_view(slot: Option<&Slot>) -> (Option<&NetPlay>, crate::replay_save::Watching) {
    use crate::replay_save::Watching;
    match slot {
        Some(Slot::Play(s)) => (Some(&s.np), Watching::No),
        Some(Slot::Watch(s)) => (
            None,
            s.wp.names()
                .map_or(Watching::WaitingForNames, Watching::Names),
        ),
        None => (None, Watching::No),
    }
}

/// このtickの入力を決める経路を選んで進める。戻り値は`script_on_tick`と同じ。
fn route(io: &mut RealTickIo, k: u32) -> u32 {
    // SAFETY: `SCRIPT_ON`をAcquireで1と読んだので（`tick_body`）`arm`が設定した台本が見える。以後はゲームのスレッドだけが触る。
    // 入力の入口を呼ぶゲームのスレッドは1本（実機で確認）。
    let engine = unsafe { (*ENGINE.0.get()).as_mut() };
    // 観戦者の早送りで余分に回しているtickは台本の時計に数えない（`rb_tick`の進め直しと同じ）。
    if !crate::rollback_play_win::resim_active() {
        TICKS.fetch_add(1, Ordering::Relaxed);
    }
    // セッションを手放した後やネットワークの外でも監視を続けるので経路を分ける前に呼ぶ。
    save_skip_tick(io);
    // マッチの終わりのリプレイの自動保存。セッションはリプレイに付ける印とフォルダの名前のために読むだけ。
    if crate::replay_save_win::armed() {
        let (np, watching) = if NET_ON.load(Ordering::Acquire) != 0 {
            // SAFETY: `NET_ON`をAcquireで1と読んだので`arm_net`が組み込んだセッションが見える。触るのはゲームのスレッドだけ。
            // この参照は`on_tick`から戻ると使い終わる。
            save_view(unsafe { (*NET.0.get()).as_ref() })
        } else {
            (None, crate::replay_save::Watching::No)
        };
        crate::replay_save_win::on_tick(np, watching);
    }
    // リプレイを再生しているかどうかの監視。自動保存の設定によらない。再生中でなければ場面の2ワードを読むだけで戻る。
    crate::replay_watch_win::on_tick();
    // 別のスレッドがネットワークを開き終えていたらセッションを組み込む。
    // 組み込んだtickもそのまま下のネットワークの経路に進む。このtickだけゲームに入力を読ませると押したままの決定キーで画面6のカーソル4が決定され、ゲームに内蔵のネット対戦が始まってしまう。
    if UI_ON.load(Ordering::Acquire) != 0 && NET_ON.load(Ordering::Acquire) == 0 {
        poll_pending();
    }
    if NET_ON.load(Ordering::Acquire) != 0 {
        // SAFETY: `NET_ON`をAcquireで1と読んだので`arm_net`か`arm_watch`が組み込んだセッションが見える。以後はゲームのスレッドだけが触る。
        match unsafe { (*NET.0.get()).as_mut() } {
            Some(Slot::Play(slot)) => {
                let (mut relink, mut spectate, mut lan) = (false, false, None);
                let r = net_tick(slot, engine, io, k, &mut relink, &mut spectate, &mut lan);
                if relink {
                    // 接続が終わってマッチの外に戻った（ゲーム内のメニューの実行だけ）。セッションを手放し、次のtickからメニューだけの経路にする。
                    // このtickの戻り値は`net_tick`が決めたまま返す。
                    relink_teardown();
                }
                if spectate {
                    // 相手を待っているだけのときに「ルームで観戦」が選ばれた。このセッションを手放してから観戦者のネットワークを開く。
                    request_spectate();
                }
                if let Some(ask) = lan {
                    // 相手を待っているだけのときにLANの項目が選ばれた。LANの運び手（接続コードを相手とやり取りするスレッド）を作り、このセッションを手放す。
                    request_lan(ask);
                }
                lan_watch_poll();
                return r;
            }
            Some(Slot::Watch(slot)) => {
                let (r, follow) = watch_tick(slot, engine, io, k);
                if follow.release {
                    // 観戦が終わってマッチの外に戻った。セッションを手放し、メニューを元の項目に戻す。
                    watch_teardown();
                }
                if follow.spectate {
                    request_spectate();
                }
                if let Some(ask) = follow.lan {
                    request_lan(ask);
                }
                lan_watch_poll();
                return r;
            }
            None => {}
        }
    }
    // ゲーム内のメニューの実行で、ネットワークをまだ開いていない。
    if UI_ON.load(Ordering::Acquire) != 0 {
        return ui_only_tick(engine, io, k);
    }
    let Some(engine) = engine else {
        SCRIPT_ON.store(0, Ordering::SeqCst);
        return 0;
    };
    // 自動保存が有効なら台本が終わっても`SCRIPT_ON`を1のままにする。台本の後に終わったマッチも保存するため。
    // 台本の後は0を返し、ゲームが自分で入力を読む。
    script_tick(engine, io, k, crate::replay_save_win::armed())
}

/// 台本の1 tick。1Pと2Pの両方の入力を台本が決める。`keep_open`は台本が終わっても`SCRIPT_ON`を1のままにするかどうか。
pub(super) fn script_tick(
    engine: &mut Engine,
    io: &mut RealTickIo,
    k: u32,
    keep_open: bool,
) -> u32 {
    if !matches!(engine.status(), Status::Running { .. }) {
        return 0;
    }
    let stepped = scripted::advance(engine, io, &load_addrs());
    script_commit(io, k, &stepped, keep_open, true)
}

/// 1 tick進めた台本の結果をゲームへ渡し、入口の戻り値を返す。
/// `place_shot`は撮影の要求を出すかどうか。観戦者の経路は進めたときに`publish_script_step`で出しているのでfalseにする。
pub(super) fn script_commit(
    io: &mut RealTickIo,
    k: u32,
    stepped: &scripted::Stepped,
    keep_open: bool,
    place_shot: bool,
) -> u32 {
    let out = scripted::commit(io, &load_addrs(), k, stepped);
    if place_shot && out.shot != 0 {
        shot_win::place_request(out.shot, out.step, k);
    }
    if let Some(r) = &out.record {
        FEED_RING.push(r);
        FED.fetch_add(1, Ordering::Relaxed);
    }
    publish(out.status);
    if out.stop && !keep_open {
        SCRIPT_ON.store(0, Ordering::Release);
    }
    out.ret
}

/// `NetGame`が台本を1 tick進めていたら、撮影の要求を出し、進み具合を読み取りのスレッドに見せる。
pub(super) fn publish_script_step(step: Option<ScriptStep>, k: u32) {
    let Some(s) = step else {
        return;
    };
    if s.shot != 0 {
        shot_win::place_request(s.shot, s.step, k);
    }
    publish(s.status);
}

/// 台本が終わっていたら相手へBYEを送って接続を閉じる。2回目からは何もしない。
/// 台本がない実行では閉じない。`after_script = keep`で最後まで進んだときも閉じず、人の入力で続ける。
pub(super) fn close_after_script(np: &mut NetPlay, script: Option<Status>) {
    let after = if KEEP_AFTER_SCRIPT.load(Ordering::Relaxed) != 0 {
        AfterScript::Keep
    } else {
        AfterScript::Bye
    };
    if let Some(r) = script.and_then(|s| net_game::script_end_bye(s, after)) {
        np.close(r);
    }
}

/// 対戦の1 tick。戻り値は入口の戻り値。後ろの3つの引数は`route`がセッションの借用を終えた後ですることを返す。
/// - `relink`: 接続が終わっていてセッションを手放してよいかどうか（`NetPlay::relink_due`。ゲーム内のメニューの実行だけ）
/// - `spectate`: 「ルームで観戦」が選ばれたかどうか
/// - `lan`: 選ばれたLANの項目
fn net_tick(
    slot: &mut NetSlot,
    mut engine: Option<&mut Engine>,
    io: &mut RealTickIo,
    k: u32,
    relink: &mut bool,
    spectate: &mut bool,
    lan: &mut Option<LanAsk>,
) -> u32 {
    claim_game_tid();
    let (action, step) = {
        let mut game = NetGame::new(io, engine.as_deref_mut(), load_addrs());
        // ゲーム内のメニューは画面6で入力を占有する。接続した後の画面7ではキャンセルのときに占有する。
        // 占有するtickでも受信などの定期処理は先にする（`net_input`）。
        let ui = game_ui();
        let menu_run = ui.is_some();
        let now = if menu_run { net_udp::now_unix() } else { 0 };
        let (a, out) = net_ui::net_input(ui, &mut game, &mut slot.np, &mut slot.net, now);
        // メニューが入力を占有したtickは`dispatch`を通らない。マッチ終了時の選択の縁取りをここでも消す。
        slot.np.end_leave(&mut game);
        return_save_quit_tick(&out);
        *spectate = spectate_asked(&out);
        *lan = out.lan;
        if (out.action.is_some() || out.leave)
            && let Some(ui) = game_ui()
        {
            publish_ui_stats(ui);
        }
        // 場面を読むのはネットワークが終わった後だけ。接続している間は何も足さないのでマッチ中の遅延は増えない。
        if menu_run && slot.np.phase() == netplay::Phase::Ended {
            let scenes = netplay::Game::scenes(&mut game);
            let now_ms = (netplay::Net::now_us(&mut slot.net) / 1_000) as u32;
            *relink = slot
                .np
                .relink_due(now_ms, scenes, RELINK_GRACE.load(Ordering::Relaxed));
        }
        (a, game.script_step)
    };
    save_quit_tick(&mut slot.np);
    ui_hud_tick(&mut slot.np);
    close_after_script(&mut slot.np, engine.as_deref().map(Engine::status));
    NET_STATUS.publish(&slot.np, slot.net.is_vpn());
    publish_script_step(step, k);
    if let Action::Played(r) = action {
        NET_FRAMES.push(&r, &slot.np.last_timing());
    }
    // 2（描画だけのフレーム）を返してよい。出口のアドレスが設定されていることは`arm_net`が調べてある。出口が0だと入口は戻りアドレスを書き換えない。
    match net_game::entry_return(action) {
        Some(ret) => ret,
        None => match engine {
            Some(e) => script_tick(e, io, k, true),
            None => 0,
        },
    }
}

/// `watch_tick`の後に`route`がすること。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct WatchFollow {
    /// セッションを手放すかどうか。観戦が終わってマッチの外に戻り、ルームのスレッドが最後の状態を書き終えたらtrue。
    release: bool,
    /// 「ルームで観戦」が選ばれたかどうか。
    spectate: bool,
    /// 選ばれたLANの項目。
    lan: Option<LanAsk>,
}

/// 観戦者の1 tick。
///
/// 台本: タイトルから画面7へ入る決定までを押す。その後はホストから届く記録がゲームを動かす。
/// - 接続している間も1 tickに1回進める（`WatchPlay`がEscを読むときに進む）。台本の入力はゲームへ渡さず、Escだけを「観戦をやめる」に使う
/// - 接続する前など、観戦者自身の入力で進むtickでは`net_tick`と同じように使う
/// - 台本が終わっても接続は閉じない
///
/// ゲーム内のメニューの実行ではメニューも毎tick動かす（`watch_input`）。画面6のカーソル4の決定を奪う処理・接続を待つ間の項目・左上の行・接続した後に画面7まで自動で進める処理が要る。
/// 止めるとその決定でゲームに内蔵のネット対戦が始まり、入力の入口が呼ばれなくなる。
fn watch_tick(
    slot: &mut WatchNetSlot,
    mut engine: Option<&mut Engine>,
    io: &mut RealTickIo,
    k: u32,
) -> (u32, WatchFollow) {
    claim_game_tid();
    let mut follow = WatchFollow::default();
    let (action, step, peeked) = {
        let mut game = NetGame::new(io, engine.as_deref_mut(), load_addrs());
        let a = match game_ui() {
            Some(ui) => {
                let (a, out) = net_ui::watch_input(
                    ui,
                    &mut game,
                    &mut slot.wp,
                    &mut slot.net,
                    net_udp::now_unix(),
                );
                follow.spectate = spectate_asked(&out);
                follow.lan = out.lan;
                slot.wp.end_leave(&mut game);
                if out.action.is_some() {
                    publish_ui_stats(ui);
                }
                // 終わったセッションはマッチの外（メニューの場面）に戻ってから手放す。
                // 観戦中は場面を読まない。観戦中のtickに足すのはアトミック変数1つの読みだけ。
                if slot.wp.is_ended() && spectate_join::finished() {
                    let (cur, next) = netplay::Game::scenes(&mut game);
                    follow.release = cur == scripted::SCENE_MENU && next != netplay::SCENE_MATCH;
                }
                a
            }
            None => slot.wp.on_input(&mut game, &mut slot.net),
        };
        (a, game.script_step, game.peeked)
    };
    watch_save_quit_tick(&mut slot.wp);
    WATCH_STATUS.publish(&slot.wp);
    NET_STATUS.publish_watch(&slot.wp, slot.net.is_vpn());
    publish_script_step(step, k);
    // 観戦者の画面の撮影を頼む。台本の操作は画面6で終わるので画面7以降は台本に頼らずここで頼む。
    // 頼むのは接続の段階か画面が変わったときと、マッチ中の一定の間隔。撮るのは描画の入口。
    let (phase, screen) = (slot.wp.phase(), slot.wp.menu_screen());
    let reason = slot.shots.tick(phase, screen);
    if reason != 0 {
        shot_win::place_request(
            reason,
            crate::spectate_watch::shot_step_code(phase, screen),
            k,
        );
    }
    if let Action::Played(r) = action {
        NET_FRAMES.push(&r, &slot.wp.last_timing());
    }
    (watch_return(action, engine, io, k, peeked), follow)
}

/// 観戦者の入口の戻り値を決める。`peeked`はEscを読むためにこのtickで進めた台本の結果。
/// - 記録がゲームを動かすtick（`Local`以外）: 台本が進んでいてもその入力はゲームへ渡さない
/// - `Local`で台本を進めてある: その結果をゲームへ渡す。もう一度は進めない
/// - `Local`で台本を進めていない（接続する前と終わった後）: ここで進める
pub(super) fn watch_return(
    action: Action,
    engine: Option<&mut Engine>,
    io: &mut RealTickIo,
    k: u32,
    peeked: Option<scripted::Stepped>,
) -> u32 {
    match net_game::entry_return(action) {
        Some(ret) => ret,
        None => match (engine, peeked) {
            (Some(_), Some(s)) => script_commit(io, k, &s, true, false),
            (Some(e), None) => script_tick(e, io, k, true),
            (None, _) => 0,
        },
    }
}

/// マッチの開始のフック（`stub::match_start_entry`）が`NET_ON`が0でないときに呼ぶ。
/// パニックは受けて外へ出さず、ネットワークを止める。入力は台本だけで続く。
pub extern "C" fn match_start_on() {
    #[cfg(test)]
    MATCH_ON_CALLS.fetch_add(1, Ordering::SeqCst);
    let r = catch_unwind(AssertUnwindSafe(|| {
        if NET_ON.load(Ordering::Acquire) == 0 {
            return;
        }
        if RB_HELD.load(Ordering::Acquire) != 0 {
            // rollbackのフックが呼んだ走査の中から来た（来ない見込み）。フックがセッションを借りているので触らない。
            MATCH_NESTED.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if !on_game_thread() {
            // ゲームのスレッドではないか、入力の入口をまだ一度も通っていない。セッションに触らない。
            MATCH_FOREIGN.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let Some(mut io) = real_io() else {
            return;
        };
        // SAFETY: `NET_ON`をAcquireで1と読み、ここはゲームのスレッド（`GAME_TID`と同じ）。
        // 入力の入口の中から呼ばれることはない。開始のフックはGameManagerの更新の中、入力の入口はSupervisorのon_tickの始まりで走る。
        match unsafe { (*NET.0.get()).as_mut() } {
            Some(Slot::Play(slot)) => {
                let mut game = NetGame::new(&mut io, None, load_addrs());
                slot.np.on_match_start(&mut game);
                NET_STATUS.publish(&slot.np, slot.net.is_vpn());
            }
            Some(Slot::Watch(slot)) => {
                let mut game = NetGame::new(&mut io, None, load_addrs());
                slot.wp.on_match_start(&mut game);
                WATCH_STATUS.publish(&slot.wp);
                NET_STATUS.publish_watch(&slot.wp, slot.net.is_vpn());
            }
            None => {}
        }
    }));
    if r.is_err() {
        net_panicked();
    }
}
