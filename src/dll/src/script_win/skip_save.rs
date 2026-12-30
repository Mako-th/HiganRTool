//! 「リプレイを保存して終了」の後にゲーム自身の保存の画面を飛ばす処理のうち、ゲームのメモリに触る部分。仕組みと判断は`higanr_core::save_skip`にある。
//!
//! グローバル状態ワードのbit13（`CONTINUED_BIT`）を1にすると、ゲームは保存の画面（画面15）の最初のフレームでタイトルへ移る。1にするのは次のとき:
//! - 対戦（`save_quit_tick`）: 「保存して終了」で接続が終わり、このマッチを自動保存している
//! - 接続が終わった後の戻り道（`return_save_quit_tick`）: 同じ選択でマッチを出て、このマッチを自動保存している
//! - 観戦者（`watch_save_quit_tick`）: 観戦者のゲームが同じ選択でマッチを出た。ふつうは対戦のホストの操作に従ったもの。自動保存をしたかどうかは見ない
//!
//! どの場合もゲームの分岐`SAVE_SKIP_SITE`の9バイトが期待と違えば何も書かない。いつもの保存の画面が出る。
//! 1にしたビットは、画面14か15を通ってタイトルに着いたときか次に場面2へ入ったときに0に戻す（`save_skip_tick`）。
//! ゲームのスレッドで読み書きするのでメモリの確保もロック待ちもしない。

use core::sync::atomic::{AtomicU32, Ordering};

use higanr_core::save_skip::{
    self, Clear, Marked, Refuse as SkipRefuse, Side as SkipSide, SkipMem, Watch,
};

#[cfg(test)]
use super::game_io::fake_mem;
use super::game_io::{RealTickIo, load_addrs, write_own_u32};
use crate::menu_watch::MemRead;
use crate::menu_watch_win::OwnProcess;
use crate::net_ui::UiOut;
use crate::netplay::{self, NetPlay};
use crate::scripted::{self, TickIo};
use crate::spectate_watch::WatchPlay;
use crate::th09_addr::{CONTINUED_BIT, MENU_SCREEN_ID, SAVE_SKIP_SITE, SUP_SCENE_CUR};

// ---- ビットの監視とカウンタ ----

/// ビットを0に戻すまでの監視の状態（`watch_code`の値。0 = 監視していない）。読み書きするのはゲームのスレッドだけ。
static SKIP_WATCH: AtomicU32 = AtomicU32::new(0);
/// 照合する分岐のアドレス。検査は自分の配列に向ける。
static SKIP_SITE_AT: AtomicU32 = AtomicU32::new(SAVE_SKIP_SITE.addr);
// 本ログの「ネットワークの外」に書くカウンタ。ゲームのスレッドが数え、読み取りのスレッドが読む。
// SET: ビットを1にした / ALREADY: 元から1だった / REFUSED: 書かずに断った（理由は`SkipRefuse::ALL`の順）
// CLEARED: 0に戻した（[0] = タイトルに着いた、[1] = 次のマッチに入った） / CLEAR_RETRY: 0に戻せず次のtickに回した
static SKIP_SET: AtomicU32 = AtomicU32::new(0);
static SKIP_ALREADY: AtomicU32 = AtomicU32::new(0);
static SKIP_REFUSED: [AtomicU32; SkipRefuse::ALL.len()] =
    [const { AtomicU32::new(0) }; SkipRefuse::ALL.len()];
static SKIP_CLEARED: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];
static SKIP_CLEAR_RETRY: AtomicU32 = AtomicU32::new(0);

fn watch_code(w: Watch) -> u32 {
    match w {
        Watch::Idle => 0,
        Watch::Leaving => 1,
        Watch::Away => 2,
        Watch::Passed => 3,
    }
}

fn watch_of(c: u32) -> Watch {
    match c {
        1 => Watch::Leaving,
        2 => Watch::Away,
        3 => Watch::Passed,
        _ => Watch::Idle,
    }
}

/// `save_skip`に渡すゲームのメモリ。`state`はグローバル状態ワードのアドレス。
/// 読めないアドレスでも例外を出さない`ReadProcessMemory`で読む。書くのは`write_own_u32`。
/// 検査では状態ワードの読み書きを`fake_mem`の表に向ける。
struct SkipOwn {
    state: u32,
}

impl SkipMem for SkipOwn {
    fn read_site(&mut self, out: &mut [u8]) -> bool {
        crate::win::read_own_into(SKIP_SITE_AT.load(Ordering::Relaxed), out)
    }
    fn read_state(&mut self) -> Option<u32> {
        #[cfg(test)]
        if let Some(v) = fake_mem::get(self.state) {
            return Some(v);
        }
        OwnProcess.u32_at(self.state)
    }
    fn write_state(&mut self, v: u32) -> bool {
        #[cfg(test)]
        if fake_mem::on() {
            fake_mem::set(self.state, v);
            return true;
        }
        write_own_u32(self.state, v)
    }
}

fn skip_own() -> SkipOwn {
    SkipOwn {
        state: load_addrs().global_state,
    }
}

/// ビットを1にし、結果を数えて監視を始める。「保存して終了」でマッチを出たtickに1回呼ぶ。`saved`は保存の画面を飛ばしてよいかどうか（`may_skip`の戻り値）。
fn save_skip_mark(saved: bool) -> Marked {
    let mut own = skip_own();
    // 書くワードのアドレスも渡す。`mark`は照合する命令に入っているアドレスがこのワードを指していなければ書かずに断る。
    let at = own.state;
    let m = save_skip::mark(&mut own, saved, SAVE_SKIP_SITE.expected, at, CONTINUED_BIT);
    match m {
        Marked::Set => {
            SKIP_SET.fetch_add(1, Ordering::Relaxed);
        }
        Marked::AlreadySet => {
            SKIP_ALREADY.fetch_add(1, Ordering::Relaxed);
        }
        Marked::Refused(r) => {
            if let Some(i) = SkipRefuse::ALL.iter().position(|&x| x == r) {
                SKIP_REFUSED[i].fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    SKIP_WATCH.store(watch_code(Watch::after(m)), Ordering::Relaxed);
    m
}

/// 対戦の1 tick（`net_tick`）。「リプレイを保存して終了」で接続が終わったtickなら保存の画面を飛ばす。このマッチを自動保存していないときは飛ばさない。リプレイが1本も残らなくなるため。
/// 自動保存の`on_tick`が済んだ後に呼ぶ（`route`が先に呼んでいる）。
pub(super) fn save_quit_tick(np: &mut NetPlay) {
    if np.take_save_quit() {
        save_skip_mark(save_skip::may_skip(
            SkipSide::Player,
            crate::replay_save_win::saved_this_seg(),
        ));
    }
}

/// 接続が終わった後の戻り道（`return_flow`）の1 tick。マッチ終了時のメニューの「リプレイを保存して終了」でマッチを出るのを見たtickなら`save_quit_tick`と同じ判断で保存の画面を飛ばす。
/// セッションが残っている経路（`net_tick`）と、後始末した後のメニューだけの経路の両方から呼ぶ。
pub(super) fn return_save_quit_tick(out: &UiOut) {
    if out.save_quit {
        save_skip_mark(save_skip::may_skip(
            SkipSide::Player,
            crate::replay_save_win::saved_this_seg(),
        ));
    }
}

/// 観戦者の1 tick（`watch_tick`）。観戦者のゲームが「リプレイを保存して終了」でマッチを出たtickなら保存の画面を飛ばす。ふつうは対戦のホストの操作に従ってこの選択になる。
/// 対戦と違い自動保存をしたかどうかによらず飛ばす（`may_skip`）。
pub(super) fn watch_save_quit_tick(wp: &mut WatchPlay) {
    if wp.take_save_quit() {
        save_skip_mark(save_skip::may_skip(
            SkipSide::Watcher,
            crate::replay_save_win::saved_this_seg(),
        ));
    }
}

/// ビットを0に戻すときが来たかどうかを見る。入力の入口の始まりで毎tick呼ぶ（`route`）。監視していなければアトミック変数を1つ読むだけで戻る。
pub(super) fn save_skip_tick(io: &mut RealTickIo) {
    if watch_of(SKIP_WATCH.load(Ordering::Relaxed)) == Watch::Idle {
        return;
    }
    let a = load_addrs();
    let scene = TickIo::data_u32(io, a.supervisor.wrapping_add(SUP_SCENE_CUR));
    // MainMenuのポインタは解放された後も0に戻らない。無効なアドレスでも例外を出さない読み方でたどる（`scripted::read_obs`と同じ）。
    let screen = if scene == scripted::SCENE_MENU {
        io.safe_u32(a.main_menu_ptr)
            .filter(|&p| p != 0)
            .and_then(|p| p.checked_add(MENU_SCREEN_ID))
            .and_then(|at| io.safe_u32(at))
    } else {
        None
    };
    save_skip_step(scene == netplay::SCENE_MATCH, screen);
}

fn save_skip_step(in_match: bool, screen: Option<u32>) {
    let (next, why) = watch_of(SKIP_WATCH.load(Ordering::Relaxed)).step(in_match, screen);
    let Some(why) = why else {
        SKIP_WATCH.store(watch_code(next), Ordering::Relaxed);
        return;
    };
    if save_skip::clear(&mut skip_own(), CONTINUED_BIT) {
        SKIP_WATCH.store(watch_code(Watch::Idle), Ordering::Relaxed);
        let i = match why {
            Clear::Title => 0,
            Clear::MatchAgain => 1,
        };
        SKIP_CLEARED[i].fetch_add(1, Ordering::Relaxed);
    } else {
        // 読めないか書けなかった（来ない見込み）。監視を続けて次のtickにやり直す。
        SKIP_WATCH.store(watch_code(next), Ordering::Relaxed);
        SKIP_CLEAR_RETRY.fetch_add(1, Ordering::Relaxed);
    }
}

/// 1にしたビットが残っていれば0に戻す。入力の入口でパニックを受けたとき（`script_on_tick`）に呼ぶ。この後は入口が動かず監視を続けられない。
pub(super) fn save_skip_abandon() {
    if watch_of(SKIP_WATCH.swap(0, Ordering::Relaxed)) != Watch::Idle {
        let _ = save_skip::clear(&mut skip_own(), CONTINUED_BIT);
    }
}

/// 本ログの「ネットワークの外」に書く1行。一度も試みていなければ空。
pub(super) fn save_skip_text() -> String {
    let l = |a: &AtomicU32| a.load(Ordering::Relaxed);
    let set = l(&SKIP_SET);
    let already = l(&SKIP_ALREADY);
    let refused: Vec<String> = SkipRefuse::ALL
        .iter()
        .zip(SKIP_REFUSED.iter())
        .filter(|(_, n)| l(n) != 0)
        .map(|(r, n)| format!("{} {} 回", r.text(), l(n)))
        .collect();
    if set == 0 && already == 0 && refused.is_empty() {
        return String::new();
    }
    format!(
        "\n保存して終了（保存の画面を飛ばす印）: 立てた {set} 回 / もう立っていた {already} 回 / 立てなかった {} / 落とした（タイトル {} 回・次のマッチ {} 回）/ 落とせず次の tick へ {} 回 / いま監視中 {}",
        if refused.is_empty() {
            "0 回".to_string()
        } else {
            refused.join("・")
        },
        l(&SKIP_CLEARED[0]),
        l(&SKIP_CLEARED[1]),
        l(&SKIP_CLEAR_RETRY),
        if watch_of(l(&SKIP_WATCH)) == Watch::Idle {
            "いいえ"
        } else {
            "はい"
        },
    )
}

#[cfg(test)]
mod tests;
