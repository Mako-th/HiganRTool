//! 接続したときの知らせ（音とタスクバー点滅。前面は奪わない）のWin32の層。
//!
//! 接続コードの監視スレッド（`net_code`の`higanr-code`）が接続を見た1回だけ`connected`を呼ぶ（ゲームのスレッドでは呼ばない）。
//! ゲームのウィンドウが前面に無ければ`FlashWindowEx`で点滅させる。`higanr_core::chime`の合成音は`PlaySoundW`で鳴らす（約0.9秒。鳴り終わるまで待つ）。
//! 試合の後に接続が切れた知らせ（`lost`）は音だけ（`chime_lost`。約0.3秒）。ゲームのスレッドが作った短いスレッドが鳴らす。他のプロセスのウィンドウには触らない。
//! 2つの音の音量はiniの`[ui] chime_volume`（`set_volume`）。0なら鳴らさない。

use core::ffi::c_void;
use core::sync::atomic::{AtomicU8, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_MEMORY, SND_NODEFAULT, SND_SYNC};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FLASHW_TIMERNOFG, FLASHW_TRAY, FLASHWINFO, FlashWindowEx, GW_OWNER,
    GetForegroundWindow, GetWindow, GetWindowThreadProcessId, IsWindowVisible,
};
use windows_sys::core::BOOL;

struct Search {
    pid: u32,
    found: HWND,
}

unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam`は`game_window`が渡した`&mut Search`で、`EnumWindows`の中で同期に呼ばれる間は生きている。
    let s = unsafe { &mut *(lparam as *mut Search) };
    let mut pid = 0u32;
    // SAFETY: `hwnd`は`EnumWindows`が渡したウィンドウ。`pid`は書き込み可能なu32。ウィンドウが消えていても0が返るだけ。
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    if pid != s.pid {
        return 1;
    }
    // SAFETY: 読むだけの問い合わせ。ウィンドウが消えていれば0 / NULLが返るだけ。
    let visible = unsafe { IsWindowVisible(hwnd) } != 0;
    // SAFETY: 同上。
    let owned = !unsafe { GetWindow(hwnd, GW_OWNER) }.is_null();
    if visible && !owned {
        s.found = hwnd;
        return 0;
    }
    1
}

/// 自分のプロセスの見えていて所有者の無い一番上のウィンドウ（花映塚ではゲームのウィンドウ）。無ければNone。`text_input_win`も同じウィンドウを探す。
pub(crate) fn game_window() -> Option<HWND> {
    let mut s = Search {
        // SAFETY: 引数の無い問い合わせ。
        pid: unsafe { GetCurrentProcessId() },
        found: core::ptr::null_mut(),
    };
    // SAFETY: `visit`は署名どおりのコールバックで、`s`はこの呼び出しの間だけ生きている。途中で止めても戻り値は見ない（`found`で決める）。
    unsafe { EnumWindows(Some(visit), &mut s as *mut Search as LPARAM) };
    (!s.found.is_null()).then_some(s.found)
}

/// タスクバーのボタンだけを前面に来るまで点滅させる。タイトルバーと枠（`FLASHW_CAPTION`）は点滅させない。
/// 枠の点滅はアクティブの行き来に見える。パッドで遊ぶと前面に来ないまま点滅し続ける。
const FLASH_FLAGS: u32 = FLASHW_TRAY | FLASHW_TIMERNOFG;

/// タスクバーを点滅させる（前面に来るまで）。前面にあれば点滅しない。本ログへの1句を返す。
fn flash() -> &'static str {
    let Some(hwnd) = game_window() else {
        return "ゲームのウィンドウが見つからないので点滅しなかった";
    };
    // SAFETY: 読むだけの問い合わせ。
    if unsafe { GetForegroundWindow() } == hwnd {
        return "ゲームのウィンドウは前面にあるので点滅しなかった";
    }
    let info = FLASHWINFO {
        cbSize: size_of::<FLASHWINFO>() as u32,
        hwnd,
        dwFlags: FLASH_FLAGS,
        uCount: 0,
        dwTimeout: 0,
    };
    // SAFETY: `info`は大きさを設定したFLASHWINFO。戻り値は「前に点滅していたか」で失敗を示す値ではない。前面は変えない。
    unsafe { FlashWindowEx(&info) };
    "ゲームのウィンドウを点滅させた（前面に来たら止まる）"
}

/// 知らせの音の音量（0〜100）。ini読み込み時に1回書く。読むのは音を鳴らすスレッド。
static VOLUME: AtomicU8 = AtomicU8::new(higanr_core::chime_volume::DEFAULT);

/// iniの`[ui] chime_volume`を反映し、反映した値を返す（本ログに出す）。
pub fn set_volume(v: u8) -> u8 {
    VOLUME.store(v, Ordering::Relaxed);
    v
}

fn volume() -> u8 {
    VOLUME.load(Ordering::Relaxed)
}

fn chime() -> &'static str {
    let v = volume();
    if v == 0 {
        "音なし（chime_volume = 0）"
    } else if play(&higanr_core::chime::connected_wav(v)) {
        "音を鳴らした"
    } else {
        "音を鳴らせなかった（PlaySoundW が 0 を返した）"
    }
}

/// 合成したWAVを鳴り終わるまで鳴らす（呼んだスレッドが待つ）。鳴らせなければfalse。
fn play(wav: &[u8]) -> bool {
    // SAFETY: `SND_MEMORY`なので1つ目の引数はWAVの先頭（`SND_SYNC`で戻るのは鳴り終わった後なので`wav`は生きている）。
    // `SND_NODEFAULT`なので読めなくても既定の音は鳴らさない。
    let r = unsafe {
        PlaySoundW(
            wav.as_ptr().cast::<u16>(),
            core::ptr::null_mut::<c_void>(),
            SND_MEMORY | SND_SYNC | SND_NODEFAULT,
        )
    };
    r != 0
}

/// 接続が切れた知らせの音。鳴り終わるまで待つのでゲームのスレッドでは呼ばない。鳴らせなければfalse（音量0で鳴らさないときはtrue）。
// 検査のビルドでは呼び出し元（`script_win::play_lost_chime`）が音を鳴らさずに数えるだけなので呼ばれない。
#[cfg_attr(test, allow(dead_code))]
pub fn lost() -> bool {
    let v = volume();
    v == 0 || play(&higanr_core::chime_lost::lost_wav(v))
}

/// 接続した知らせ（点滅 → 音）。本ログの「ネットワークの外」の行へ足す文を返す。監視スレッドから1回だけ呼ぶ。
pub fn connected() -> String {
    let f = flash();
    let c = chime();
    format!("知らせ: {f} / {c}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_without_windows_finds_none() {
        assert_eq!(game_window(), None);
    }

    #[test]
    fn only_the_taskbar_flashes_until_the_window_comes_to_the_front() {
        use windows_sys::Win32::UI::WindowsAndMessaging::FLASHW_CAPTION;
        assert_eq!(FLASH_FLAGS & FLASHW_CAPTION, 0);
        assert_ne!(FLASH_FLAGS & FLASHW_TRAY, 0);
        assert_ne!(FLASH_FLAGS & FLASHW_TIMERNOFG, 0);
    }
}
