//! 1回の表示の中でゲームの更新を余分に実行する部分。観戦者の早送りとリプレイの高速再生が使う。
//! 更新の走査を呼ぶcallを書き換えて包みを通し、包みのフックから走査を続けて呼ぶ。増えるのは更新だけで描画は1回のまま。

use core::sync::atomic::Ordering;
use std::panic::{AssertUnwindSafe, catch_unwind};

use super::NET_ON;
use super::rb_hooks::{rb_scan_handler, watch_slot_for_scan};
use crate::netplay;
use crate::spectate_watch::WatchPlay;

/// 余分な走査の間だけ`RESIM_TICK`を1にする。入力の入口（`stub::input_wait_entry`）がその回を`_ticks.csv`と時刻の記録に入れないようにする。
/// 途中で失敗しても`Drop`で0に戻る。
struct ExtraTick;

impl ExtraTick {
    fn new() -> Self {
        crate::rollback_play_win::RESIM_TICK.store(1, Ordering::Relaxed);
        ExtraTick
    }
}

impl Drop for ExtraTick {
    fn drop(&mut self) {
        crate::rollback_play_win::RESIM_TICK.store(0, Ordering::Relaxed);
    }
}

/// 観戦者の早送りが走査を呼ぶ側の本物。
struct RealFfHost {
    this: u32,
    /// 最初の走査の前の文字の数。余分な走査の前にこの値へ戻す。
    ascii0: Option<u32>,
}

impl crate::spectate_watch::FfHost for RealFfHost {
    fn scan(&mut self, extra: bool) -> i32 {
        let _extra = extra.then(ExtraTick::new);
        crate::rollback_win::call_scan(self.this)
    }

    fn with_wp<R>(&mut self, f: impl FnOnce(&mut WatchPlay, u64) -> R) -> Option<R> {
        let slot = watch_slot_for_scan()?;
        let now = netplay::Net::now_us(&mut slot.net);
        Some(f(&mut slot.wp, now))
    }

    fn begin(&mut self) {
        self.ascii0 = crate::rollback_win::ff_read_ascii();
    }

    fn drop_outputs(&mut self) -> bool {
        self.ascii0
            .is_some_and(crate::rollback_win::ff_drop_outputs)
    }

    fn boundary(&mut self) -> bool {
        // 余分な走査ごとに呼ぶので、システムコールを使わずに直に読む。
        crate::rollback_win::scene_request_pending_fast()
    }
}

/// 観戦者の早送り。走査の包みのフックが呼ぶ。使っていないマッチのフレームが溜まっている間は走査を余分に実行する（`spectate_watch::run_display`）。
/// 走査のcallを書いていないか観戦者のセッションがなければ`None`。包みが普段どおり1回呼ぶ。
/// 走査のcallはrollbackの設置か`arm_watch_scan`が書く。
/// 使うのは走査のcall・文字の数のフィールド・`RESIM_TICK`だけなので、rollbackの設置が済んでいなくても（`armed`）動く。
pub(super) fn watch_scan(this: u32) -> Option<i32> {
    if !crate::rollback_win::scan_hooked() {
        return None;
    }
    watch_slot_for_scan()?;
    let mut host = RealFfHost { this, ascii0: None };
    Some(crate::spectate_watch::run_display(&mut host))
}

/// リプレイの高速再生で余分な更新を実行してよいかどうか。対戦・観戦のセッションがなく、リプレイの再生中で、読み込み中でないときだけtrue。
/// 再生中かどうかは`state`（グローバル状態）の下位バイトで見る。`state`か`loading`が読めなければfalse。
fn replay_playing_of(net_on: bool, state: Option<u32>, loading: Option<u32>) -> bool {
    !net_on
        && state.is_some_and(|v| v & 0xFF == u32::from(higanr_core::pacing::REPLAY_PLAYING_STATE))
        && loading == Some(0)
}

/// ゲームのメモリの1ワードを直に読む（余分な更新ごとに呼ぶのでsyscallを避ける）。
#[cfg(not(test))]
fn game_word(addr: u32) -> Option<u32> {
    crate::rollback_play_win::read_fast(addr)
}

/// 検査が置いた値を返す（`u32::MAX`は読めなかったことにする）。検査のプロセスにはゲームのメモリがないため。
#[cfg(test)]
fn game_word(addr: u32) -> Option<u32> {
    let v = if addr == crate::th09_addr::GLOBAL_STATE {
        &tests::TEST_GAME_STATE
    } else {
        &tests::TEST_GAME_LOADING
    };
    Some(v.load(Ordering::SeqCst)).filter(|&v| v != u32::MAX)
}

// 下の3つは文字の数のフィールドの読み書きと場面の要求の読み取り。検査のプロセスにはゲームのメモリがないので検査では偽物に替える。
#[cfg(not(test))]
fn ascii_read() -> Option<u32> {
    crate::rollback_win::ff_read_ascii()
}

#[cfg(not(test))]
fn ascii_restore(v: u32) -> bool {
    crate::rollback_win::ff_drop_outputs(v)
}

#[cfg(not(test))]
fn scene_pending() -> bool {
    crate::rollback_win::scene_request_pending_fast()
}

#[cfg(test)]
fn ascii_read() -> Option<u32> {
    Some(0)
}

#[cfg(test)]
fn ascii_restore(_v: u32) -> bool {
    true
}

#[cfg(test)]
fn scene_pending() -> bool {
    assert!(
        !tests::TEST_PANIC_IN_BOUNDARY.swap(false, Ordering::SeqCst),
        "検査: 余分な更新の途中のパニック"
    );
    false
}

/// リプレイの高速再生が走査を呼ぶ側の本物。観戦者の早送りと違ってセッションは使わない。
struct RealReplayFf {
    this: u32,
    /// 最初の走査の前の文字の数。余分な走査の前にこの値へ戻す。
    ascii0: Option<u32>,
    /// 最初の走査の戻り値。途中でパニックを受けたときに、更新を1回余分に実行せずにこの値を返す。
    first_ret: Option<i32>,
}

impl crate::spectate_watch::ReplayFfHost for RealReplayFf {
    fn scan(&mut self, extra: bool) -> i32 {
        let _extra = extra.then(ExtraTick::new);
        let r = crate::rollback_win::call_scan(self.this);
        if !extra {
            self.first_ret = Some(r);
        }
        r
    }

    fn begin(&mut self) -> bool {
        self.ascii0 = ascii_read();
        self.ascii0.is_some()
    }

    fn drop_outputs(&mut self) -> bool {
        self.ascii0.is_some_and(ascii_restore)
    }

    fn boundary(&mut self) -> bool {
        scene_pending()
    }

    fn playing(&mut self) -> bool {
        replay_playing_of(
            NET_ON.load(Ordering::Acquire) != 0,
            game_word(crate::th09_addr::GLOBAL_STATE),
            game_word(crate::th09_addr::LOADING),
        )
    }

    fn now_us(&mut self) -> u64 {
        let qpf = crate::pacing_win::qpf().max(1);
        higanr_core::pacing::ticks_to_us_floor(crate::pacing_win::qpc(), qpf)
    }

    fn note(&mut self, ran: u32, cutoff: bool, used_us: u32) {
        crate::pacing::REPLAY_EXTRA.note_display(ran, cutoff, used_us);
    }
}

/// リプレイの高速再生。走査の包みのフックが呼ぶ。ペースの判断が公開した数（`REPLAY_EXTRA`）だけ更新を余分に実行する。
/// 数が0（Skipを離しているか再生中でない）のとき、対戦・観戦のセッションがあるとき、走査のcallを書いていないときは`None`。包みが普段どおり1回呼ぶ。
/// 対戦の経路では数が0なので、増えるのはアトミック変数の読み1回だけ。
///
/// パニックはここで受ける。包みに届くと`SCAN_HANDLER`が外れ、以後のrollbackの対戦が包みを通らなくなるため。
/// 受けたら高速再生だけを止め、最初の走査を呼んでいればその戻り値を返す。呼んでいなければ包みが普通の1回を呼ぶ。
pub(super) fn replay_scan(this: u32) -> Option<i32> {
    let planned = crate::pacing::REPLAY_EXTRA.planned();
    if planned == 0 || NET_ON.load(Ordering::Acquire) != 0 || !crate::rollback_win::scan_hooked() {
        return None;
    }
    let mut host = RealReplayFf {
        this,
        ascii0: None,
        first_ret: None,
    };
    match catch_unwind(AssertUnwindSafe(|| {
        crate::spectate_watch::run_replay_display(&mut host, planned)
    })) {
        Ok(r) => Some(r),
        Err(_) => {
            crate::pacing::REPLAY_EXTRA.disable();
            crate::main_log::push(
                "ペース: リプレイの高速再生の処理でパニックを受けたので、以後は無効にします。",
            );
            host.first_ret
        }
    }
}

/// 走査のcallが書かれているのに包みのフックが未設定なら設定する。rollbackの設置が一部だけ書けた実行などで起きる。戻り値: 設定したかどうか
fn ensure_scan_handler() -> bool {
    if crate::rollback_win::scan_hooked() && !crate::rollback_win::scan_handler_is_set() {
        crate::rollback_win::set_scan_handler(Some(rb_scan_handler));
        return true;
    }
    false
}

/// リプレイの高速再生から要求があれば走査のcallを書く。書き出しのスレッドが100 msごとに呼ぶ。要求がなければアトミック変数を1回読んで戻る。
/// 試すのは1プロセスで1回だけ。書けなくても再試行しない。
/// 対戦のセッションがあるときは書かずに要求を戻す。後でまた要求できる。
pub fn replay_scan_service() {
    if !crate::pacing::REPLAY_EXTRA.take_arm_request() {
        return;
    }
    if NET_ON.load(Ordering::Acquire) != 0 {
        crate::pacing::REPLAY_EXTRA.cancel_arm();
        return;
    }
    for (concise, l) in replay_scan_arm_with(&mut crate::hook_win::RealHook::new()) {
        if concise {
            crate::main_log::push(l);
        } else {
            crate::main_log::push_detail(l);
        }
    }
}

/// `replay_scan_service`の中身。`env`はほかのスレッドを止めてコードを書く環境。
/// 書く手順と照合は観戦者の早送りと同じ（`arm_scan_call`）。バイト列が合わなければ1バイトも書かない。
/// 書いた後と、すでに書いてあったのに包みのフックが未設定のときはフックを設定する。
/// 戻り値: 本ログの行。(簡潔なログにも出すかどうか, 文)
fn replay_scan_arm_with(env: &mut dyn crate::hook::HookEnv) -> Vec<(bool, String)> {
    let mut out: Vec<u8> = Vec::new();
    let result =
        crate::rollback_play_win::arm_scan_call(env, crate::th09_addr::FORBIDDEN, &mut out);
    let detail = String::from_utf8_lossy(&out)
        .lines()
        .collect::<Vec<_>>()
        .join(" / ");
    match result {
        Ok(true) => {
            crate::rollback_win::set_scan_handler(Some(rb_scan_handler));
            vec![
                (
                    true,
                    "ペース: リプレイの高速再生のために、ゲームの更新の呼び出しを 1 か所書き換えました。"
                        .to_string(),
                ),
                (
                    false,
                    format!("ペース: ゲームの更新の呼び出しの書き換え: {detail}"),
                ),
            ]
        }
        Ok(false) => {
            ensure_scan_handler();
            vec![(
                false,
                "ペース: リプレイの高速再生は、書き換え済みのゲームの更新の呼び出しを使います。"
                    .to_string(),
            )]
        }
        Err(why) => vec![
            (
                true,
                format!(
                    "ペース: ゲームの更新の呼び出しの書き換え不能（{}）。垂直同期を取るフルスクリーンでのリプレイの高速再生は無効です。",
                    why.noun()
                ),
            ),
            (
                false,
                format!("ペース: ゲームの更新の呼び出しの書き換えの詳細: {detail}"),
            ),
        ],
    }
}

/// 観戦者の早送りのために走査のcallを書き、包みのフックを設定する。観戦者のネットワークを開くときに呼ぶ。
/// 観戦者がどの同期方式のマッチを見るかは接続するまで分からない。早送りは方式に依らないのでいつも書く。
/// 走査のcallを書くのはほかにrollbackの設置とリプレイの高速再生（再生中にSkipを押したとき。`replay_scan_service`）。
/// 観戦者は巻き戻さないのでPresentの後のフックは設定しない。
/// 戻り値: 走査のcallが書かれているかどうか。前から書いてあったときもtrue
pub fn arm_watch_scan(
    hook_env: &mut dyn crate::hook::HookEnv,
    forbidden: &[higanr_core::patch::AddrRange],
    out: &mut dyn std::io::Write,
) -> bool {
    let ok = crate::rollback_play_win::arm_watch_scan(hook_env, forbidden, out);
    if ok {
        // フックが呼ばれるのは走査のcallを書いた後だけ。観戦者のセッションがない間は何もしない（`watch_scan`が`None`）。
        crate::rollback_win::set_scan_handler(Some(rb_scan_handler));
    }
    ok
}

/// メニューの「ルームで観戦」で観戦者のネットワークを開くときの`arm_watch_scan`。開くスレッドで呼ぶ。戻り値は本ログの1行。
/// 書くのは`RealHook`。呼んだスレッド以外を止め、ゲームの60 Hzのスレッドが`0x0042DCA9`の命令の途中でない瞬間に5バイトの命令のrel32を書き換えて再開する。
/// 止めるのはメニューの間の1回だけでマッチの中では止めない。
pub(super) fn arm_watch_scan_at_open() -> String {
    arm_watch_scan_at_open_with(&mut crate::hook_win::RealHook::new())
}

/// `arm_watch_scan_at_open`の中身。`env`はほかのスレッドを止めてコードを書く環境で、検査は偽の命令の表を渡す。
fn arm_watch_scan_at_open_with(env: &mut dyn crate::hook::HookEnv) -> String {
    if crate::rollback_win::scan_hooked() {
        // rollbackの設置が一部だけ書けた実行ではフックが未設定のままなのでここで設定する。
        ensure_scan_handler();
        return "走査の call は書いてある（早送りが効く）".to_string();
    }
    let mut out: Vec<u8> = Vec::new();
    let ok = arm_watch_scan(env, crate::th09_addr::FORBIDDEN, &mut out);
    let detail = String::from_utf8_lossy(&out)
        .lines()
        .collect::<Vec<_>>()
        .join(" / ");
    format!(
        "走査の call を{}（{detail}）",
        if ok {
            "書いた"
        } else {
            "書けなかった"
        }
    )
}

#[cfg(test)]
mod tests;
