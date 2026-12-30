//! Ctrl+数字・Ctrl+Tab・Ctrl+Cに使うキーの状態を`GetAsyncKeyState`で読む。数字は上段だけ。
//! 押した瞬間を取り出すのは`digit_keys.rs`、読んでよいかを決めるのは`net_game::NetGame::digit_keys`。
//!
//! - 状態を読むだけ。入力の注入も前面のウィンドウの変更もしない
//! - ゲームの入力の関数が使う`GetKeyboardState`とは別の経路
//! - IMEが開いていてもキーそのものの状態が返る（公開資料の仕様。実機では未検証）
//! - ゲームのスレッドで1 tickに1回読む。確保しない。問い合わせは12回で、どれかが押されているtickだけ最大4回増える

use crate::digit_keys::{ALL_HELD, C_BIT, CTRL_BIT, MOD_BIT, TAB_BIT};

/// 検査用の偽のキー。-1 = 読んではいけない間（`held`が`None`）、0以上 = 押されているキーの集合
#[cfg(test)]
static TEST_HELD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(test)]
pub(crate) fn test_set_held(h: Option<u16>) {
    TEST_HELD.store(h.map_or(-1, i32::from), std::sync::atomic::Ordering::SeqCst);
}

/// 検査用の偽の前面: 既定は「ゲームのウィンドウが前面」。
#[cfg(test)]
static TEST_FOREGROUND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

#[cfg(test)]
pub(crate) fn test_set_foreground(mine: bool) {
    TEST_FOREGROUND.store(mine, std::sync::atomic::Ordering::SeqCst);
}

/// Windowsの前面のウィンドウがこのゲームのものかどうか。前面のウィンドウがないときもfalse。読むだけで前面は変えない。
/// ウィンドウのハンドルでなく所有者のプロセスIDで比べる。ハンドルを得る方法は毎tickには使えないため:
/// - `notify_win::game_window`: `EnumWindows`で全部のウィンドウを走査するので重い
/// - `text_input_win`の差し替えたウィンドウ: 最初の文字の入力までない
///
/// ゲームの主ウィンドウは1つなので同じプロセスのウィンドウが前面ならゲームが前面とみなす。
#[cfg(not(test))]
pub fn foreground_is_game() -> bool {
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };
    // SAFETY: 引数のない読み取りの問い合わせ。前面のウィンドウが消えていればNULLが返るだけ。
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_null() {
        return false;
    }
    let mut pid = 0u32;
    // SAFETY: `fg`は今取ったウィンドウ（消えていても0が返るだけ）。`pid`は書き込み可能なu32。
    let tid = unsafe { GetWindowThreadProcessId(fg, &mut pid) };
    // SAFETY: 引数のない問い合わせ。
    tid != 0 && pid == unsafe { GetCurrentProcessId() }
}

#[cfg(test)]
pub fn foreground_is_game() -> bool {
    TEST_FOREGROUND.load(std::sync::atomic::Ordering::SeqCst)
}

/// 仮想キーC（文字キーの仮想キーコードは大文字のASCII）。
const VK_C: u16 = 0x43;

/// 仮想キーが今押されているかどうか（`shot_key_win`のP・Homeの読みも使う）。
#[cfg(not(test))]
pub(crate) fn key_down(vk: u16) -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    // SAFETY: 引数は仮想キーコードだけの読み取りの問い合わせ。ポインタも所有権も渡さず、状態を変えない。
    let s = unsafe { GetAsyncKeyState(i32::from(vk)) };
    // 最上位ビットが「今押されている」。
    s < 0
}

/// 今押されているキーの集合を作る。bitの並びは`digit_keys.rs`の`TAB_BIT`など。
/// CtrlとAlt・Winは数字・Tab・Cのどれかが押されているときだけ読む。ふだんの問い合わせを減らすため。
/// Alt・Winも読むのは、Alt+Tabのようにほかの用途で押したキーを後で除くため。
/// `down`: 仮想キーが今押されているかどうかを返す関数（本物は`key_down`）
fn held_with(mut down: impl FnMut(u16) -> bool) -> u16 {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_TAB,
    };
    let mut set = 0u16;
    for d in 0..10u16 {
        if down(0x30 + d) {
            set |= 1 << d;
        }
    }
    if down(VK_TAB) {
        set |= TAB_BIT;
    }
    if down(VK_C) {
        set |= C_BIT;
    }
    if set != 0 {
        if down(VK_CONTROL) {
            set |= CTRL_BIT;
        }
        if [VK_MENU, VK_LWIN, VK_RWIN].into_iter().any(down) {
            set |= MOD_BIT;
        }
    }
    set & ALL_HELD
}

/// 今押されているキーの集合。ルーム名などの文字の入力を受けている間は`None`。打った文字を操作と取り違えないため。
#[cfg(not(test))]
pub fn held() -> Option<u16> {
    if crate::text_input_win::gate_open() {
        return None;
    }
    Some(held_with(key_down))
}

#[cfg(test)]
pub fn held() -> Option<u16> {
    let v = TEST_HELD.load(std::sync::atomic::Ordering::SeqCst);
    u16::try_from(v).ok().map(|h| h & ALL_HELD)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const VK_CTRL: u16 = 0x11;
    const VK_ALT: u16 = 0x12;

    /// 押されている仮想キーが`pressed`の読み。戻りは（集合, 問い合わせの数）。
    fn read(pressed: &[u16]) -> (u16, usize) {
        let asked = Cell::new(0);
        let set = held_with(|vk| {
            asked.set(asked.get() + 1);
            pressed.contains(&vk)
        });
        (set, asked.get())
    }

    #[test]
    fn c_is_read_as_a_key_and_ctrl_alt_are_asked_only_when_a_key_is_down() {
        assert_eq!(VK_C, u16::from(b'C'));
        assert_eq!(read(&[]), (0, 12), "数字 10 ＋ Tab ＋ C だけ問い合わせる");
        assert_eq!(read(&[VK_CTRL]), (0, 12), "Ctrl だけでは何も押していない");
        assert_eq!(
            read(&[VK_C]),
            (C_BIT, 16),
            "Ctrl・Alt・左右の Win を足して聞く"
        );
        assert_eq!(read(&[VK_C, VK_CTRL]), (C_BIT | CTRL_BIT, 16));
        assert_eq!(
            read(&[VK_C, VK_CTRL, VK_ALT]),
            (C_BIT | CTRL_BIT | MOD_BIT, 14)
        );
        assert_eq!(read(&[0x35, VK_CTRL]), (1 << 5 | CTRL_BIT, 16));
        assert_eq!(read(&[0x09, VK_CTRL]), (TAB_BIT | CTRL_BIT, 16));
        assert_eq!(read(&[0x30, 0x39]).0, 1 | 1 << 9, "数字の両端");
    }
}
