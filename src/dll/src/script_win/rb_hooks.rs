//! フレームの中の3か所でセッションに処理をさせるフック。どれもゲームのスレッドで走る。
//! - フレームの先頭（`head_wait_hook`）: delay方式のとき、自分の入力を読む前に相手の入力ワードを待つ
//! - 更新の走査のラッパー（`rb_scan_handler`）: do_frameが`0x0042DCA9`で呼ぶ走査（登録された更新の関数を順に呼ぶ関数）の代わりに呼ばれる。rollbackのマッチを1フレーム進める。観戦者の早送りとリプレイの高速再生もここを通る
//! - Presentの後（`rb_post_present`）: rollbackの状態のコピーと進め直し
//!
//! rollbackのフックは走査の中からもう一度このツールに入ってくる（入力の入口と開始のフック）。同じセッションを二重に借りないように`RB_HELD`で知らせる。

use core::sync::atomic::Ordering;

use higanr_core::script::Engine;

use super::extra_scan::{replay_scan, watch_scan};
use super::game_io::{load_addrs, real_io};
use super::log_text::abort_code;
use super::tick::{close_after_script, publish_script_step};
use super::ui_tick::{game_ui, ui_hud_tick};
use super::{
    ENGINE, NET, NET_ON, NetSlot, RB_ABORT_FIRST, RB_ABORT_FRAME, RB_ABORTS, RB_BYPASS, RB_FRAMES,
    RB_HELD, Slot, WatchNetSlot, claim_game_tid, on_game_thread,
};
use crate::net_game::NetGame;
use crate::net_udp;
use crate::net_watch::{NET_FRAMES, NET_STATUS};
use crate::netplay;
use crate::stub;

/// 新しくマッチをやめていたらやめた経路と回数を本ログ用の変数へコピーする。rollbackのカウンタもここでコピーする。
/// やめた後はフックがカウンタをコピーしなくなる。ここでコピーしないと本ログの値がやめる前のまま残る。
fn rb_note_abort(np: &netplay::NetPlay) {
    let n = np.rb_aborts();
    if n == RB_ABORTS.load(Ordering::Relaxed) {
        return;
    }
    if let Some((why, frame)) = np.rb_abort_first() {
        RB_ABORT_FRAME.store(frame.min(u64::from(u32::MAX)) as u32, Ordering::Relaxed);
        RB_ABORT_FIRST.store(abort_code(why), Ordering::Relaxed);
    }
    RB_ABORTS.store(n, Ordering::Relaxed);
    crate::rollback_play_win::publish_summary(np.rollback_core_stats());
}

// ---- rollbackのフック（走査のラッパーとPresentの後）----

/// 生きている間`RB_HELD`を1にする。1の間は走査の中から来た入力の入口と開始のフックがセッションと台本に触らない。
struct HeldGuard;

impl HeldGuard {
    fn new() -> Self {
        RB_HELD.store(1, Ordering::SeqCst);
        HeldGuard
    }
}

impl Drop for HeldGuard {
    fn drop(&mut self) {
        RB_HELD.store(0, Ordering::SeqCst);
    }
}

/// 対戦のセッションを借りる。
/// ネットワークが動いていない・観戦者・rollbackのフックを全部書けていない・ゲームのスレッドでないのどれかなら`None`。
fn rb_slot() -> Option<&'static mut NetSlot> {
    if NET_ON.load(Ordering::Acquire) == 0 || !crate::rollback_play_win::armed() {
        return None;
    }
    if !claim_game_tid() {
        return None;
    }
    // SAFETY: `NET_ON`をAcquireで1と読んだので`arm_net`が組み込んだセッションが見える。触るのはゲームのスレッドだけ。
    // 呼び手は走査のラッパーとPresentの後のフック。順に呼ばれ、入れ子にならない。
    // 走査の中から来る入力の入口と開始のフックは`RB_HELD`が1の間はセッションに触らない。
    match unsafe { (*NET.0.get()).as_mut() } {
        Some(Slot::Play(s)) => Some(&mut **s),
        Some(Slot::Watch(_)) | None => None,
    }
}

/// 先頭のフックが使う対戦のセッションを借りる。
/// ネットワークが動いていない・観戦者・rollbackのフックが借りている・ゲームのスレッドでないのどれかなら`None`。
/// 検査がこの条件だけを見られるように`head_wait_hook`から分けてある。
pub(super) fn head_wait_slot() -> Option<&'static mut NetSlot> {
    if NET_ON.load(Ordering::Acquire) == 0 || RB_HELD.load(Ordering::Acquire) != 0 {
        return None;
    }
    if !on_game_thread() {
        return None;
    }
    // SAFETY: `NET_ON`をAcquireで1と読んだので`arm_net`が組み込んだセッションが見える。触るのはゲームのスレッドだけ。
    // 先頭のフックはdo_frameの最初に走る。入力の入口・走査のラッパー・開始のフックの外なのでほかの借用と重ならない。
    match unsafe { (*NET.0.get()).as_mut() } {
        Some(Slot::Play(s)) => Some(&mut **s),
        Some(Slot::Watch(_)) | None => None,
    }
}

/// フレームの先頭のフック（`pacing_win::set_head_wait`で設定する）。delay方式のマッチでこのtickに要る相手の入力ワードが届くまで待つ（`NetPlay::head_wait`）。
/// 自分の入力を読む前に待つ。
///
/// `pace_head`（do_frameの先頭`0x0042DC44`の入口）が呼ぶのは次のときだけ:
/// - このツールがフレームの間隔を決めていて次のフレームを始める時刻まで待ち終えたとき
/// - フルスクリーンなどでゲーム自身の時計に任せていて、ゲームがその回にフレームを始める見込みのとき
pub fn head_wait_hook() {
    if let Some(slot) = head_wait_slot() {
        let _ = slot.np.head_wait(&mut slot.net);
    }
}

/// 先頭のフックを設定する。`NET_ON`が0の間は`head_wait_hook`が何もしないので`NET_ON`を1にする前でも後でもよい。
pub(super) fn install_head_wait() {
    crate::pacing_win::set_head_wait(Some(head_wait_hook));
}

/// 観戦者のセッションを借りる（走査のラッパー用）。観戦者のセッションがない・ネットワークが動いていない・ゲームのスレッドでないのどれかなら`None`。
/// 走査を呼ぶ前に使い終えること。走査の中の入力の入口（`watch_tick`）が同じセッションを借りる。
pub(super) fn watch_slot_for_scan() -> Option<&'static mut WatchNetSlot> {
    if NET_ON.load(Ordering::Acquire) == 0 {
        return None;
    }
    if !on_game_thread() {
        return None;
    }
    // SAFETY: `NET_ON`をAcquireで1と読んだので`arm_watch`か`install_slot`が組み込んだセッションが見える。触るのはゲームのスレッドだけ。
    // 呼び手はこの参照を走査を呼ぶ前に手放す。
    match unsafe { (*NET.0.get()).as_mut() } {
        Some(Slot::Watch(s)) => Some(&mut **s),
        Some(Slot::Play(_)) | None => None,
    }
}

/// 走査のラッパーのフック（`rollback_win::set_scan_handler`で設定する）。do_frameが走査を呼ぶたびに走査の代わりに呼ばれる。
/// rollbackのマッチの間は次のことをする:
/// 1. 自分の入力ワードを取って相手へ送る
/// 2. このフレームを更新するか待つかを決める。待つ間に相手の入力が届けば巻き戻して進め直すこともある
/// 3. 更新1回か描画だけのフレームのために走査を呼ぶ
///
/// 戻り値: `Some(ret)`なら走査はここで呼んだ。ラッパーは`ret`をdo_frameへ返す。
/// `None`ならラッパーが走査を普段どおり1回呼ぶ（delay方式・場面の境目・マッチをやめた後・ネットワークの外）。
pub fn rb_scan_handler(this: u32) -> Option<i32> {
    let Some(slot) = rb_slot() else {
        // 対戦のセッションがない。観戦者なら遅れを取り戻す早送り、どちらでもなければリプレイの高速再生をする。することがなければ`None`になる。
        return watch_scan(this).or_else(|| replay_scan(this));
    };
    // 前のフレームのPresentの後でマッチをやめていることがある。やめると下の`active`がfalseになり、終わりにあるカウンタのコピーを通らない。
    rb_note_abort(&slot.np);
    let Some(mut io) = real_io() else {
        if slot.np.rollback_ready() {
            RB_BYPASS.fetch_add(1, Ordering::Relaxed);
        }
        return None;
    };
    // SAFETY: `rb_slot`が`NET_ON`を見ていて、ここはゲームのスレッド。`SCRIPT_ON`が1の間、台本に触るのはゲームのスレッドだけ。
    // 走査の中の入力の入口は`RB_HELD`が1の間は台本に触らない。
    let mut engine = unsafe { (*ENGINE.0.get()).as_mut() };
    let _held = HeldGuard::new();
    let active = slot.np.rollback_ready();
    if active && crate::replay_save_win::armed() {
        // マッチの終わりのリプレイの自動保存。
        // delay方式では走査の中の入力の入口が毎tick呼ぶ。rollbackでは入口がセッションに触れないのでここで1フレームに1回呼ぶ。
        crate::replay_save_win::on_tick(Some(&slot.np), crate::replay_save::Watching::No);
    }
    // これから呼ぶ走査の中で入力の入口が取るtickの番号。台本の撮影の要求に付ける。
    let k = stub::next_seq();
    let mut script_step = None;
    let out = crate::rollback_play_win::with_play(|st, mem| {
        let mut game = NetGame::new(&mut io, engine.as_deref_mut(), load_addrs());
        let r = slot
            .np
            .rollback_scan(&mut game, &mut slot.net, st, mem, &mut |rec, t| {
                NET_FRAMES.push(rec, t);
            });
        if matches!(r, netplay::RbScan::Ran { .. }) {
            // rollbackのフレームは`dispatch`と`NetUi::tick`を通らない。そこで毎tickしている処理をここでする。
            // 相手を待っている間の知らせと切断。
            slot.np.peer_wait_tick(&mut game, &mut slot.net);
            // 観戦コードのコピー（Ctrl+C）のキーの読みと知らせ。
            if let Some(ui) = game_ui() {
                let (conn, _) = slot.np.ui_conn(0);
                let now = net_udp::now_unix();
                ui.copy_tick(&mut game, conn, now);
                // 新しいバージョンの知らせ。
                ui.update_tick(&mut game, conn, now);
            }
        }
        script_step = game.script_step;
        r
    });
    let Some(out) = out else {
        if active {
            RB_BYPASS.fetch_add(1, Ordering::Relaxed);
        }
        return None;
    };
    rb_note_abort(&slot.np);
    if active {
        close_after_script(&mut slot.np, engine.as_deref().map(Engine::status));
        NET_STATUS.publish(&slot.np, slot.net.is_vpn());
        ui_hud_tick(&mut slot.np);
        publish_script_step(script_step, k);
        let n = RB_FRAMES.fetch_add(1, Ordering::Relaxed);
        if n.is_multiple_of(64) || out == netplay::RbScan::Pass {
            crate::rollback_play_win::publish_summary(slot.np.rollback_core_stats());
        }
    }
    match out {
        netplay::RbScan::Ran { ret } => Some(ret),
        netplay::RbScan::Pass => None,
    }
}

/// Presentの後のフック（`pacing_win::set_after_present`で設定する）。rollbackのマッチの間だけ状態をコピーするか、届いた入力ワードで進め直して確定の前線を進める。
/// 進め直しはゲームの更新を何度も呼ぶのでx87の制御ワードをゲームの値にする（`with_game_fpu`）。値が違うと2台の計算結果がずれる。
pub fn rb_post_present() {
    let Some(slot) = rb_slot() else {
        return;
    };
    if !slot.np.rollback_ready() {
        return;
    }
    let _held = HeldGuard::new();
    let _ = crate::rollback_play_win::with_play(|st, mem| {
        crate::rollback_play_win::with_game_fpu(|| {
            slot.np
                .rollback_post_present(&mut slot.net, st, mem, &mut |rec, t| {
                    NET_FRAMES.push(rec, t);
                })
        })
    });
    rb_note_abort(&slot.np);
}

/// 走査のラッパーのフックとPresentの後のフックを設定する。`arm_rollback`が書き換えを全部済ませた後に1回呼ぶ。`NET_ON`が1になるまではどちらも対戦の処理をしない。
pub(super) fn install_rollback_wiring() {
    crate::rollback_win::set_scan_handler(Some(rb_scan_handler));
    crate::pacing_win::set_after_present(Some(rb_post_present));
}
