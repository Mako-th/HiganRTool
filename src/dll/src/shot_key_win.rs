//! P・Homeで自分のPCだけにスクリーンショットを撮らせる仕組みのうち、キーとゲームのメモリに触る所。決まりは`shot_key.rs`の先頭にある。
//! 1. 毎tick（`on_tick`）: P・Homeを`GetAsyncKeyState`で読んで押した瞬間を覚える。ゲームのウィンドウが前面で文字の入力中でないときだけ読む。台本のある実行では読まない
//! 2. 画面の差し替え（Present）のラッパ`0x0042DB50`を呼ぶ直前（`shot_present_begin`）: 覚えた押下があれば`SHOT_WORD`の`SHOT_BIT`を立てる
//! 3. ゲームがラッパの中の`0x0042DBAA`でビットを見て自分の`snapshot\`にBMPを書く
//! 4. ラッパから戻った直後（`shot_present_end`）: 立てたビットだけを落とす
//!
//! DLLはファイルを書かず、ゲームのコードも書き換えない。書くのは2と4の1ワードだけ。OSへの入力の注入も前面の操作もしない。
//! 押したフレームはゲームがBMP（約0.9 MB）を書く分だけ長くなる（何ミリ秒かは測っていない）。
//! ゲームのスレッドで走るので確保も待ちもしない。

use core::sync::atomic::{AtomicU32, Ordering};
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::digit_keys::may_read;
use crate::pacing_win::PRESENT_ORIGINAL;
use crate::shot_key::{self, ShotKeys};

/// 仮想キーのPとHome（`VK_HOME`）。ゲームはどちらも`0x0800`に割り当てている。
const VK_P: u16 = 0x50;
const VK_HOME: u16 = 0x24;

/// `ShotKeys`を2ビットにしたもの。読み書きするのはゲームのスレッドだけ。
static STATE: AtomicU32 = AtomicU32::new(ShotKeys::new().to_bits());
/// `SHOT_BIT`を立てている間かどうか。1 = 立てた（ラッパから戻ったら落とす）。
static RAISED: AtomicU32 = AtomicU32::new(0);

#[cfg(test)]
static TEST_ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// 検査で使う偽のキー。-1 = 読んではいけない間、0 = 押していない、1 = 押している
#[cfg(test)]
static TEST_DOWN: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(-1);
#[cfg(test)]
static TEST_WORD: core::sync::atomic::AtomicU16 = core::sync::atomic::AtomicU16::new(0);
#[cfg(test)]
static TEST_ADDR: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// この仕組みを動かすかどうか。Presentのcallを差し替えられた実行だけtrue。差し替えられなかった実行では撮れないので何も書かない。
/// 検査では`TEST_ON`を立てた検査だけが動かす。ほかの検査も`PRESENT_ORIGINAL`を書き換えるため。
pub fn armed() -> bool {
    #[cfg(test)]
    if !TEST_ON.load(Ordering::SeqCst) {
        return false;
    }
    PRESENT_ORIGINAL.load(Ordering::Acquire) != 0
}

/// 状態を最初に戻す。パニックしたときに呼ぶ。
pub fn clear() {
    STATE.store(ShotKeys::new().to_bits(), Ordering::Relaxed);
}

/// P・Homeが今押されているかどうか。読んではいけない間は`None`。
/// ルーム名などを入力している間も読まない。打ったPで撮らないようにするため。前面かどうかの判断は数字キーと同じ`may_read`。
/// `active`: ゲームが持つ前面のフラグ`APP_ACTIVE`（読めなければ`None`）
fn read_down_with(
    active: impl FnOnce() -> Option<u32>,
    foreground: impl FnOnce() -> bool,
    text_input_open: impl FnOnce() -> bool,
    mut down: impl FnMut(u16) -> bool,
) -> Option<bool> {
    let on = active()? != 0;
    if !may_read(on, foreground) || text_input_open() {
        return None;
    }
    Some(down(VK_P) || down(VK_HOME))
}

#[cfg(not(test))]
fn read_down() -> Option<bool> {
    read_down_with(
        // フラグはth09.exeの .dataにあり、起動から終わりまで読めるので直に読む。
        || crate::rollback_play_win::read_fast(crate::th09_addr::APP_ACTIVE),
        crate::digit_keys_win::foreground_is_game,
        crate::text_input_win::gate_open,
        crate::digit_keys_win::key_down,
    )
}

#[cfg(test)]
fn read_down() -> Option<bool> {
    match TEST_DOWN.load(Ordering::SeqCst) {
        -1 => None,
        v => Some(v != 0),
    }
}

/// 1 tickに1回呼ぶ。中でパニックしたら状態を最初に戻す。
/// `held`: このtickでツールが入力を占有したかどうか（入力の入口の戻り値が0以外） / `scripted`: 台本のある実行かどうか
pub fn on_tick(held: bool, scripted: bool) {
    on_tick_with(held, scripted, read_down);
}

fn on_tick_with(held: bool, scripted: bool, read: impl FnOnce() -> Option<bool>) {
    let r = catch_unwind(AssertUnwindSafe(|| {
        let mut s = ShotKeys::from_bits(STATE.load(Ordering::Relaxed));
        let down = if scripted { None } else { read() };
        s.tick(down, held && !scripted);
        STATE.store(s.to_bits(), Ordering::Relaxed);
    }));
    if r.is_err() {
        clear();
    }
}

/// 検査用。`on`でこの仕組みを動かす。状態は最初に戻す。`script_win`の検査も使う。
#[cfg(test)]
pub(crate) fn test_enable(on: bool) {
    TEST_ON.store(on, Ordering::SeqCst);
    TEST_DOWN.store(-1, Ordering::SeqCst);
    STATE.store(ShotKeys::new().to_bits(), Ordering::SeqCst);
}

/// 検査用。偽のキーを設定する。`None`は読んではいけない間。
#[cfg(test)]
pub(crate) fn test_set_down(down: Option<bool>) {
    TEST_DOWN.store(down.map_or(-1, i32::from), Ordering::SeqCst);
}

/// 検査用。残している押下があるかどうか。
#[cfg(test)]
pub(crate) fn test_pending() -> bool {
    ShotKeys::from_bits(STATE.load(Ordering::SeqCst)).pending()
}

/// `SHOT_BIT`を立てるワードのアドレス。検査では検査用のワード（設定していなければ`None`で何もしない）。
#[cfg(not(test))]
fn word_addr() -> Option<usize> {
    Some(crate::th09_addr::SHOT_WORD as usize)
}

#[cfg(test)]
fn word_addr() -> Option<usize> {
    Some(TEST_ADDR.load(Ordering::SeqCst)).filter(|&a| a != 0)
}

fn read_word(addr: usize) -> u16 {
    // SAFETY: 製品の`addr`は`SHOT_WORD`。th09.exeの .dataの中で起動から終わりまでコミット済みで読み書きできる。偶数なのでu16の整列に合う。
    // ここへ来るのはPresentのcallを差し替えた実行のゲームのスレッドが押下を残しているときだけ。このワードを書くfeedとpollも同じスレッドで走る。
    // 検査では検査用のワード。
    unsafe { (addr as *const u16).read_volatile() }
}

fn write_word(addr: usize, v: u16) {
    // SAFETY: `read_word`と同じアドレス。書くのは2バイトだけ。ラッパの間だけの書き込みで、呼び手が戻る前に`lower`で戻す。
    unsafe { (addr as *mut u16).write_volatile(v) }
}

/// Presentのラッパを呼ぶ直前に`present_entry`が呼ぶ（`pace_present_begin`の後）。残している押下があれば消して`SHOT_BIT`を立てる。
/// 押下がないフレームはアトミック変数を1回読んで戻る。
pub extern "C" fn shot_present_begin() {
    let _ = catch_unwind(begin);
}

fn begin() {
    let mut s = ShotKeys::from_bits(STATE.load(Ordering::Relaxed));
    if !s.pending() {
        return;
    }
    let Some(addr) = word_addr() else {
        return;
    };
    s.take();
    STATE.store(s.to_bits(), Ordering::Relaxed);
    let Some(raised) = shot_key::raise(read_word(addr)) else {
        return;
    };
    // フラグを先に立てる。逆の順だとワードを書いた後にフラグを立て損ねたときに戻せなくなる。
    RAISED.store(1, Ordering::Relaxed);
    write_word(addr, raised);
}

/// Presentのラッパから戻った直後に`present_entry`が呼ぶ（`pace_present_end`の前）。立てたビットだけを落とす。
pub extern "C" fn shot_present_end() {
    let _ = catch_unwind(end);
}

fn end() {
    if RAISED.load(Ordering::Relaxed) == 0 {
        return;
    }
    RAISED.store(0, Ordering::Relaxed);
    let Some(addr) = word_addr() else {
        return;
    };
    write_word(addr, shot_key::lower(read_word(addr)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pacing::PACE_RING;
    use crate::pacing::tests::lock;
    use crate::pacing_win::{present_entry, set_after_present};
    use crate::stub::testkit::call_with_regs;
    use std::cell::Cell;

    static SEEN_WORD: AtomicU32 = AtomicU32::new(0);
    static WRAPPER_OR: AtomicU32 = AtomicU32::new(0);
    static WRAPPER_CALLS: AtomicU32 = AtomicU32::new(0);

    /// ゲームのラッパの代わり。呼ばれたときのワードを覚え、`WRAPPER_OR`のビットを足す。ラッパの間にほかのビットが変わった場合を作るため。
    extern "C" fn fake_present() {
        WRAPPER_CALLS.fetch_add(1, Ordering::SeqCst);
        SEEN_WORD.store(
            u32::from(TEST_WORD.load(Ordering::SeqCst)),
            Ordering::SeqCst,
        );
        TEST_WORD.fetch_or(WRAPPER_OR.load(Ordering::SeqCst) as u16, Ordering::SeqCst);
    }

    /// 検査の用意。呼び手が`lock()`を持っていること。`pending`は残している押下があるかどうか。
    fn setup(word: u16, pending: bool) {
        PACE_RING.reset();
        set_after_present(None);
        PRESENT_ORIGINAL.store(fake_present as *const () as usize as u32, Ordering::SeqCst);
        TEST_ADDR.store(TEST_WORD.as_ptr() as usize, Ordering::SeqCst);
        TEST_WORD.store(word, Ordering::SeqCst);
        WRAPPER_OR.store(0, Ordering::SeqCst);
        RAISED.store(0, Ordering::SeqCst);
        let s = if pending {
            let mut s = ShotKeys::new();
            s.tick(Some(false), true);
            s.tick(Some(true), true);
            s
        } else {
            ShotKeys::new()
        };
        assert_eq!(s.pending(), pending);
        STATE.store(s.to_bits(), Ordering::SeqCst);
    }

    /// Presentの入口を1回通す。戻り値は（ラッパが見たワード, 戻った後のワード）。
    fn present() -> (u16, u16) {
        call_with_regs(present_entry as *const () as usize as u32);
        (
            SEEN_WORD.load(Ordering::SeqCst) as u16,
            TEST_WORD.load(Ordering::SeqCst),
        )
    }

    fn teardown() {
        PACE_RING.reset();
        STATE.store(ShotKeys::new().to_bits(), Ordering::SeqCst);
        TEST_ADDR.store(0, Ordering::SeqCst);
    }

    #[test]
    fn the_bit_is_up_only_while_the_present_wrapper_runs_and_other_bits_are_untouched() {
        let _g = lock();
        setup(0x1234, true);
        let (seen, after) = present();
        assert_eq!(seen, 0x1A34, "ラッパの間に 0x0800 が立っていない");
        assert_eq!(after, 0x1234, "戻った後にほかのビットまで元の値でない");
        assert_eq!(RAISED.load(Ordering::SeqCst), 0);
        // すべてのビットが立っていても落とすのは0x0800だけ。
        setup(0x77FF, true);
        assert_eq!(present(), (0x7FFF, 0x77FF));
        teardown();
    }

    #[test]
    fn nothing_is_written_when_no_press_is_pending() {
        let _g = lock();
        setup(0x1234, false);
        let before = TEST_WORD.load(Ordering::SeqCst);
        assert_eq!(present(), (before, before), "押下が無いのに立てた");
        teardown();
    }

    #[test]
    fn one_press_makes_one_shot_not_one_per_frame() {
        let _g = lock();
        setup(0x0001, true);
        assert_eq!(present().0 & 0x0800, 0x0800, "最初の Present で立たない");
        for n in 0..3 {
            assert_eq!(
                present().0 & 0x0800,
                0,
                "押下 1 回で {} 枚目が立った",
                n + 2
            );
        }
        teardown();
    }

    #[test]
    fn only_the_bit_we_raised_is_dropped_even_if_the_game_changes_other_bits_meanwhile() {
        let _g = lock();
        setup(0x1234, true);
        WRAPPER_OR.store(0x0001, Ordering::SeqCst);
        let (seen, after) = present();
        assert_eq!(seen, 0x1A34);
        assert_eq!(
            after, 0x1235,
            "ラッパの間に変わったビットまで巻き戻した（保存値を書き戻した）か、落とし損ねた"
        );
        teardown();
    }

    #[test]
    fn a_word_that_already_has_the_bit_is_left_as_it_was() {
        let _g = lock();
        setup(0x1A34, true);
        let (seen, after) = present();
        assert_eq!(
            (seen, after),
            (0x1A34, 0x1A34),
            "ゲーム自身が立てたビットを落とした"
        );
        assert_eq!(RAISED.load(Ordering::SeqCst), 0);
        teardown();
    }

    #[test]
    fn the_wrapper_is_called_exactly_once_and_the_press_survives_skipped_frames() {
        let _g = lock();
        setup(0x0002, false);
        // 押したtickの後にPresentが来ないtickが3回続いても押下は残る。来たPresentで1回だけ立つ。
        on_tick_with(true, false, || Some(false));
        on_tick_with(true, false, || Some(true));
        for _ in 0..3 {
            on_tick_with(true, false, || Some(true));
        }
        let c0 = WRAPPER_CALLS.load(Ordering::SeqCst);
        let (seen, after) = present();
        assert_eq!((seen, after), (0x0802, 0x0002));
        assert_eq!(
            WRAPPER_CALLS.load(Ordering::SeqCst),
            c0 + 1,
            "ラッパを 1 回"
        );
        assert_eq!(present().0, 0x0002);
        teardown();
    }

    #[test]
    fn a_tool_less_tick_after_the_press_drops_it_so_the_game_does_not_shoot_twice() {
        let _g = lock();
        setup(0x0002, false);
        on_tick_with(true, false, || Some(false));
        on_tick_with(true, false, || Some(true));
        on_tick_with(false, false, || Some(true));
        assert_eq!(
            present(),
            (0x0002, 0x0002),
            "握っていない tick の後に撮った"
        );
        // ツールが入力を占有していない間に押したキーは、占有するtickになっても押下でない。
        on_tick_with(false, false, || Some(false));
        on_tick_with(false, false, || Some(true));
        on_tick_with(true, false, || Some(true));
        assert_eq!(present(), (0x0002, 0x0002), "握っていない間の押下を撮った");
        teardown();
    }

    #[test]
    fn a_scripted_run_never_reads_the_keys_or_shoots() {
        let _g = lock();
        setup(0x0002, false);
        let asked = Cell::new(0);
        let read = || {
            asked.set(asked.get() + 1);
            Some(true)
        };
        on_tick_with(true, true, || {
            asked.set(asked.get() + 1);
            Some(false)
        });
        on_tick_with(true, true, read);
        assert_eq!(asked.get(), 0, "台本の実行で本物のキーを読んだ");
        assert_eq!(present(), (0x0002, 0x0002));
        // 台本のない実行は読む（対照）。
        on_tick_with(true, false, || {
            asked.set(asked.get() + 1);
            Some(false)
        });
        assert_eq!(asked.get(), 1);
        teardown();
    }

    #[test]
    fn a_panic_while_reading_resets_the_state_and_does_not_escape() {
        let _g = lock();
        setup(0x0002, true);
        on_tick_with(true, false, || panic!("検査: キーの読みのパニック"));
        assert_eq!(
            ShotKeys::from_bits(STATE.load(Ordering::SeqCst)),
            ShotKeys::new()
        );
        assert_eq!(present(), (0x0002, 0x0002));
        teardown();
    }

    #[test]
    fn keys_are_asked_only_when_the_game_window_is_in_front_and_not_typing() {
        let q = Cell::new(0);
        let key = |down: &'static [u16]| {
            let q = &q;
            move |vk: u16| {
                q.set(q.get() + 1);
                down.contains(&vk)
            }
        };
        let some = |v: u32| move || Some(v);
        // フラグが読めない・フラグが0・別のアプリが前面・文字の入力中のどれでもキーを読まない。
        assert_eq!(
            read_down_with(|| None, || true, || false, key(&[VK_P])),
            None
        );
        assert_eq!(
            read_down_with(some(0), || true, || false, key(&[VK_P])),
            None
        );
        assert_eq!(
            read_down_with(some(1), || false, || false, key(&[VK_P])),
            None
        );
        assert_eq!(
            read_down_with(some(1), || true, || true, key(&[VK_P])),
            None
        );
        assert_eq!(q.get(), 0, "読んではいけない間にキーを聞いた");
        // フラグが0なら前面のウィンドウも調べない。
        assert_eq!(
            read_down_with(some(0), || panic!("前面を聞いた"), || false, key(&[])),
            None
        );
        // 読める間はPかHomeを読む。Pが押されていれば読む回数は1回、どちらも押されていなければ2回で済む。
        assert_eq!(
            read_down_with(some(1), || true, || false, key(&[VK_P])),
            Some(true)
        );
        assert_eq!(q.get(), 1);
        assert_eq!(
            read_down_with(some(1), || true, || false, key(&[VK_HOME])),
            Some(true)
        );
        assert_eq!(q.get(), 3);
        assert_eq!(
            read_down_with(some(1), || true, || false, key(&[0x51])),
            Some(false)
        );
        assert_eq!(q.get(), 5, "押下が無い tick のキーの問い合わせは 2 回");
        assert_eq!((VK_P, VK_HOME), (u16::from(b'P'), 0x24));
    }
}
