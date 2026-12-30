//! パッドの十字キーを足す処理（`pad_extra.rs`）のうちWin32とゲームのメモリに触る部分。デバイスは読むだけでOSへ入力を送るAPIは使わない。
//! - 入口（`pad_entry`）: 元の`0x0042B410`を呼び、戻り値に十字キーの方向を足す。ゲームのスレッドで走る
//! - デバイスの読み（`RealPadIo`）: ゲームが使っているDirectInputのデバイスの`GetDeviceState`かwinmmの`joyGetPosEx`
//! - 設置（`on_attach`）: `DllMain`から呼ぶ
//! - スレッド（`pad_thread`）: 1秒ごとにハットの有無を調べ直し、集計の行を本ログへ頼む
//!
//! `DllMain`の中で設置するのはゲームのコードがまだ動いていないため。ローダーはゲームを`CREATE_SUSPENDED`で作り、`LoadLibraryW`が戻るまで主スレッドを走らせない（`src/loader/src/launch.rs`）。
//! 後で別のスレッドから書くと`win.rs`の設置と互いのスレッドを止め合うおそれがある（`hook::run_attempts`は自分以外の全スレッドを止める）。

#[cfg(not(target_arch = "x86"))]
compile_error!(
    "pad_extra_win.rs は 32 ビット（i686）専用（ゲームの呼び出しの約束 fastcall と 32 ビットのアドレスを前提にしている）"
);

use core::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use higanr_core::ini;
use higanr_core::pad_dirs::{self, PadSettings, PovMode};
use windows_sys::Win32::Foundation::{CloseHandle, HMODULE};
use windows_sys::Win32::Media::Multimedia::{JOYCAPSW, JOYINFOEX, joyGetDevCapsW, joyGetPosEx};
use windows_sys::Win32::System::Threading::CreateThread;

use crate::hook_win::RealHook;
use crate::main_log;
use crate::menu_watch::MemRead;
use crate::menu_watch_win::OwnProcess;
use crate::net_config::{INI_FILE, locate};
use crate::pad_extra::{
    InstallReport, LogPlan, PadIo, PadState, attach_lines, counts_line, finish, install,
    settings_line,
};
use crate::th09_addr::{
    DI_GET_DEVICE_STATE_OFFSET, PAD_DEVICE_SLOT_1, PAD_DEVICE_SLOTS, PAD_READ_FN, PAD_SITES,
};
use crate::win::module_path;

/// 元の`0x0042B410`と入口の型。MSVCの`__fastcall`とRustの`extern "fastcall"`は同じ呼び出し規約。
/// ecx = サイド、edx = デバイス番号、スタックの1ワード = 今の入力のビット（この関数がORで足す元の値）。戻り値は足した後のビット。
/// スタックの1ワードは呼ばれた側が`ret 4`で戻す。呼び出し元4か所は`push %esi`の後でスタックを調整せず、4つの出口（`0x0042B497`など）は全部`ret 4`になっている。
pub type PadFn = unsafe extern "fastcall" fn(u32, u32, u32) -> u32;

/// `joyGetPosEx`の`dwFlags`。全部のフィールドを返させる。ゲームと同じ値（`0x0042B60F movl $0xff,-0x34(%ebp)`）。windows-sysに定数がないので自分で書く。
const JOY_RETURNALL: u32 = 0xFF;

/// 設定と集計。ゲームのスレッドと`pad_thread`が使う。
static STATE: PadState = PadState::new();

/// 書けたcallの数。0なら入口は呼ばれないので`pad_thread`はすぐ終わる。
static INSTALLED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// iniの`PovMode`。`attach_inner`から`pad_thread`へ渡す。0 = 無効、1 = 有効（既定）、2 = ハットの有無を調べない（`always`）
static MODE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// ゲームの4つのcallが呼ぶ入口。引数は元の`0x0042B410`と同じ。
pub extern "fastcall" fn pad_entry(seat: u32, dev: u32, acc: u32) -> u32 {
    // SAFETY: callがこの入口へ向くのは`on_attach`が`PAD_SITES`の全部の行（`pad_fn_head`と`pad_fn_ret`を含む）をth09.exeのバイト列と照合して一致した後だけ。
    // そのため`PAD_READ_FN`が指す場所に元の関数がある。
    let orig: PadFn = unsafe { core::mem::transmute::<usize, PadFn>(PAD_READ_FN as usize) };
    entry_with(&STATE, &RealPadIo, orig, seat, dev, acc)
}

/// 元の関数を呼んでから十字キーを足す。`finish`がパニックしたら元の戻り値を返す。パニックをゲームのコードへ伝えないため。
pub(crate) fn entry_with(
    state: &PadState,
    io: &dyn PadIo,
    orig: PadFn,
    seat: u32,
    dev: u32,
    acc: u32,
) -> u32 {
    // SAFETY: `orig`は元の`0x0042B410`（検査では同じ呼び出し規約の偽の関数）。引数は呼び出し元から受け取った値をそのまま渡す。
    let ret = unsafe { orig(seat, dev, acc) };
    catch_unwind(AssertUnwindSafe(|| finish(state, io, ret, dev))).unwrap_or(ret)
}

pub struct RealPadIo;

impl PadIo for RealPadIo {
    fn slots(&self) -> [u32; 2] {
        let read = |addr: u32| -> u32 {
            // SAFETY: 読むのはth09.exeの .data（コミット済みで読み取り可能なページ）にある4バイトのワード。ここへ来るのは照合が通ったcallからだけ。
            // ゲームのスレッドが書くワードなのでvolatileで読む。
            unsafe { core::ptr::read_volatile(addr as usize as *const u32) }
        };
        [read(PAD_DEVICE_SLOTS), read(PAD_DEVICE_SLOT_1)]
    }

    fn dinput_pov0(&self, device: u32) -> Option<u32> {
        if device == 0 {
            return None;
        }
        // SAFETY: `device`は`slots`が返したIDirectInputDevice8へのポインタで0でない。
        // ゲームは直前に同じポインタでPollとGetDeviceStateを呼んでいる（`0x0042B453`・`0x0042B4BF`）。ゲームのスレッドは1本なのでまだ解放されていない。
        // `GetDeviceState`の位置`DI_GET_DEVICE_STATE_OFFSET`（`0x24`）はゲームが呼ぶ位置と同じ。
        unsafe { dinput_pov0_of(device as usize as *mut c_void) }
    }

    fn winmm_pov(&self, joy_id: u32) -> Option<u32> {
        winmm_pov_of(joy_id)
    }
}

/// IDirectInputDevice8::GetDeviceStateの型（COMはx86ではstdcall）。
type GetDeviceStateFn = unsafe extern "system" fn(*mut c_void, u32, *mut c_void) -> i32;

/// `DIJOYSTATE2`を受け取る領域。ゲームのスタックの領域と同じく4バイト揃え。
#[repr(C, align(4))]
struct Dij2([u8; pad_dirs::DIJOYSTATE2_LEN]);

/// # Safety
/// `device`は生きたIDirectInputDevice8へのポインタであること。
/// 先頭のワードは`GetDeviceState`を`DI_GET_DEVICE_STATE_OFFSET`に持つvtableへのポインタであること。
unsafe fn dinput_pov0_of(device: *mut c_void) -> Option<u32> {
    // SAFETY: 呼び出し元の約束どおり`device`の先頭のワードがvtableへのポインタ。
    let vtbl = unsafe { *(device as *const *const u8) };
    if vtbl.is_null() {
        return None;
    }
    // SAFETY: vtableは`GetDeviceState`の位置までの関数ポインタの表。
    let f = unsafe { *(vtbl.add(DI_GET_DEVICE_STATE_OFFSET as usize) as *const usize) };
    if f == 0 {
        return None;
    }
    // SAFETY: その位置のワードは`GetDeviceState`（COMの呼び出しの約束はstdcall。引数はthis・大きさ・書き先）。
    let get_state = unsafe { core::mem::transmute::<usize, GetDeviceStateFn>(f) };
    let mut st = Dij2([0; pad_dirs::DIJOYSTATE2_LEN]);
    // SAFETY: `st`は`DIJOYSTATE2`の大きさ（0x110）の書き込み可能な領域。その大きさを渡している（ゲームも`0x0042B4B9 push $0x110`）。
    let hr = unsafe {
        get_state(
            device,
            pad_dirs::DIJOYSTATE2_LEN as u32,
            st.0.as_mut_ptr().cast(),
        )
    };
    if hr < 0 {
        return None;
    }
    pad_dirs::dinput_pov0(&st.0)
}

/// `joyGetPosEx`に渡す構造体。`dwSize`（0x34）と`dwFlags`はゲームと同じ値（`0x0042B608 movl $0x34,-0x38(%ebp)`・`0x0042B60F movl $0xff,-0x34(%ebp)`）。
fn new_joyinfo() -> JOYINFOEX {
    JOYINFOEX {
        dwSize: core::mem::size_of::<JOYINFOEX>() as u32,
        dwFlags: JOY_RETURNALL,
        ..Default::default()
    }
}

/// winmmの`joyGetPosEx(joy_id)`の`dwPOV`。エラー（接続されていない）なら`None`。
fn winmm_pov_of(joy_id: u32) -> Option<u32> {
    let mut info = new_joyinfo();
    // SAFETY: `info`は`dwSize`を埋めたJOYINFOEXで書き込み可能。`joyGetPosEx`はwinmmの関数。引数は番号とこの構造体。
    let r = unsafe { joyGetPosEx(joy_id, &mut info) };
    (r == 0).then_some(info.dwPOV)
}

/// `joyGetDevCapsW`の`wCaps`。接続されていないか取得できなければ`None`。ゲームのスレッドでは呼ばない。
fn winmm_caps(joy_id: u32) -> Option<u32> {
    let mut caps = JOYCAPSW::default();
    // SAFETY: `caps`は書き込み可能なJOYCAPSW。その大きさを渡している。
    let r = unsafe {
        joyGetDevCapsW(
            joy_id as usize,
            &mut caps,
            core::mem::size_of::<JOYCAPSW>() as u32,
        )
    };
    (r == 0).then_some(caps.wCaps)
}

// ---- DllMainからの設置 ----

/// `DllMain`（`DLL_PROCESS_ATTACH`）から呼ぶ。iniを読み、無効でなければ4つのcallを入口へ向ける。無効でも`pad_thread`を作る。
/// パニックしたら本ログに1行残して戻る。それまでに書いたcallはそのまま働く。
pub fn on_attach(module: HMODULE) {
    let r = catch_unwind(AssertUnwindSafe(|| attach_inner(module)));
    if r.is_err() {
        push_summary(
            "pad: 設置の途中でパニックを受けました（書いた分は残る。入口は書いた分だけ働く）。",
        );
    }
}

/// 失敗と異常の行を本ログへ頼む。`DllMain`の中からも呼ぶのでここではファイルを開かず書かない。
fn push_summary(line: &str) {
    main_log::push(line);
}

/// 詳細なログにだけ書く行を頼む。
fn push_detail_summary(line: &str) {
    main_log::push_detail(line);
}

/// 設定と設置の結果の行を頼む。`problem`（iniの誤りか設置の失敗）なら簡潔なログにも残す。
fn push_setting_line(problem: bool, line: &str) {
    main_log::push_when(problem, line);
}

fn attach_inner(module: HMODULE) {
    let dll = module_path(module);
    let dll_dir = dll.as_deref().and_then(Path::parent).map(Path::to_path_buf);
    let (settings, source, ini_problem) = load_settings(dll_dir.as_deref());
    let settings_text = settings_line(settings.pov, &source);
    MODE.store(
        match settings.pov {
            PovMode::Off => 0,
            PovMode::Auto => 1,
            PovMode::Always => 2,
        },
        core::sync::atomic::Ordering::Release,
    );
    if settings.pov == PovMode::Off {
        push_setting_line(
            ini_problem,
            &format!("{settings_text}。何も書きません（ゲームの読みのまま）"),
        );
        start_thread(module);
        return;
    }
    if settings.pov == PovMode::Always {
        STATE.set_winmm_gate(0, true);
        STATE.set_winmm_gate(1, true);
    }
    // callを書いた瞬間から入口が呼ばれうるので先に有効にする。1つも書けなければ下で戻す。
    STATE.enable();
    let mut env = RealHook::new();
    let entry_fn: extern "fastcall" fn(u32, u32, u32) -> u32 = pad_entry;
    let entry = entry_fn as usize as u32;
    let report: InstallReport = install(&mut env, PAD_SITES, entry);
    INSTALLED.store(report.written as u32, core::sync::atomic::Ordering::Release);
    if report.written == 0 {
        STATE.disable();
    }
    // 全部書けてiniも読めたときは詳細なログだけに書く。書けなかったかiniに誤りがあれば簡潔なログにも残す。
    for l in &attach_lines(&settings_text, &report) {
        push_setting_line(ini_problem || !report.complete(), l);
    }
    if report.written > 0 && !report.complete() {
        push_summary(
            "pad: 一部の呼び出しだけ書けました（書けなかった呼び出しは今までどおり元の関数を呼ぶだけ）。",
        );
    }
    start_thread(module);
}

/// iniの`[pad]`を読む。iniがないとき・読めないとき・誤りがあるときは既定（有効）にする。
/// 戻り値: （設定, 設定の出どころか既定にした理由, iniを読めないか誤りがあるかどうか）。iniがないだけなら3つ目はfalse
fn load_settings(dll_dir: Option<&Path>) -> (PadSettings, String, bool) {
    let env_value = std::env::var_os(ini::PATH_ENV);
    load_settings_with(env_value.as_deref(), dll_dir)
}

/// `load_settings`の本体。検査が環境変数を変えずに済むよう値を引数で受け取る。
fn load_settings_with(
    env_value: Option<&std::ffi::OsStr>,
    dll_dir: Option<&Path>,
) -> (PadSettings, String, bool) {
    let loc = match locate(ini::PATH_ENV, env_value, dll_dir, INI_FILE) {
        Ok(l) => l,
        Err(e) => {
            return (
                PadSettings::default(),
                format!("ini の置き場が決まらない（{e}）ので既定"),
                true,
            );
        }
    };
    let ini = match crate::script_win::read_ini_cleaned(&loc, None) {
        Ok(Some(c)) => c,
        Ok(None) => {
            return (
                PadSettings::default(),
                format!("{} が無いので既定", loc.text()),
                false,
            );
        }
        Err(e) => {
            return (
                PadSettings::default(),
                format!("{e}。既定値を使います"),
                true,
            );
        }
    };
    let ignored: Vec<String> = ini
        .notes
        .iter()
        .filter(|n| n.section == pad_dirs::SECTION)
        .map(|n| n.log_text())
        .collect();
    match pad_dirs::settings_from_text(&ini.text) {
        Ok(s) if ignored.is_empty() => (s, loc.text(), false),
        Ok(s) => (s, format!("{}。{}", loc.text(), ignored.join("")), true),
        Err(e) => (
            PadSettings::default(),
            format!(
                "{} の [pad] 読み込み不能（{e}）。既定値を使います",
                loc.text()
            ),
            true,
        ),
    }
}

// ---- ハットの有無を調べ直して集計の行を頼むスレッド ----

fn start_thread(module: HMODULE) {
    // SAFETY: `pad_thread`はLPTHREAD_START_ROUTINEの形。引数はこのDLLのハンドルでDLLは自分を解放しない。
    // スレッドの属性は既定。スレッドが動き出すのはローダーロックが外れてから。
    let h = unsafe {
        CreateThread(
            core::ptr::null(),
            0,
            Some(pad_thread),
            module as *const c_void,
            0,
            core::ptr::null_mut(),
        )
    };
    if h.is_null() {
        push_summary("pad: ハットの引き直しのスレッドの作成不能（winmm の処理フローは読まない）。");
        return;
    }
    // SAFETY: いま作ったスレッドのハンドル。閉じてもスレッドは止まらない。
    unsafe { CloseHandle(h) };
}

extern "system" fn pad_thread(_param: *mut c_void) -> u32 {
    let r = catch_unwind(AssertUnwindSafe(run_thread));
    if r.is_err() {
        crate::win::debug_out("HiganRTool: パッドのスレッドでパニックを受けた。スレッドを終える");
    }
    0
}

/// ハットの有無を調べ直す間隔（ミリ秒）。接続し直したパッドに気付ければよいので短くしない。
const REFRESH_MS: u64 = 1000;

/// ハットの有無を調べて`winmm_gate`を更新し、`wCaps`を返す。マッチ中は調べずに`last`を返し、`winmm_gate`も変えない。
/// `joyGetDevCapsW`が返るまでゲームのスレッドの`joyGetPosEx`も待たされるため。接続していないデバイスを調べるのに10 msほどかかるPCがある。
fn refresh(
    state: &PadState,
    mode: PovMode,
    in_match: bool,
    last: [Option<u32>; 2],
    caps_of: &mut dyn FnMut(u32) -> Option<u32>,
) -> [Option<u32>; 2] {
    if in_match {
        return last;
    }
    let caps = [caps_of(0), caps_of(1)];
    for (dev, c) in caps.iter().enumerate() {
        state.set_winmm_gate(dev, pad_dirs::winmm_may_read(mode, *c));
    }
    caps
}

/// マッチ中かどうか。読めないときはfalseにして調べ続ける。
fn in_match(read: &mut dyn FnMut(u32) -> Option<u32>) -> bool {
    crate::rollback_play::match_scene_with(read).unwrap_or(false)
}

/// 1秒ごとにハットの有無を調べ、`LogPlan`が決めた行を本ログへ頼む。
fn run_thread() {
    // 1つも書けなかった（無効を含む）なら調べるものがない。設置の結果は`attach_inner`が頼んである。
    if INSTALLED.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return;
    }
    let mode = match MODE.load(core::sync::atomic::Ordering::Acquire) {
        0 => PovMode::Off,
        2 => PovMode::Always,
        _ => PovMode::Auto,
    };
    let mut plan = LogPlan::default();
    let mut caps = [None; 2];
    loop {
        let playing = in_match(&mut |a| OwnProcess.u32_at(a));
        caps = refresh(&STATE, mode, playing, caps, &mut winmm_caps);
        let gate = [STATE.winmm_gate(0), STATE.winmm_gate(1)];
        let counts = STATE.counts();
        for l in plan.lines(caps, &counts, STATE.skipped(), gate) {
            // 読めなかったことがあるときは簡潔なログにも残す。
            if counts.failed > 0 {
                push_summary(&l);
            } else {
                push_detail_summary(&l);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(REFRESH_MS));
    }
}

/// 最後の集計を本ログへ頼む。`win.rs`の読み取りのスレッドが終わるときに呼ぶ。callを1つも書けなかった実行では頼まない。
pub fn push_final_counts() {
    if INSTALLED.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return;
    }
    let gate = [STATE.winmm_gate(0), STATE.winmm_gate(1)];
    let counts = STATE.counts();
    let line = counts_line("終わり", &counts, STATE.skipped(), gate);
    if counts.failed > 0 {
        push_summary(&line);
    } else {
        push_detail_summary(&line);
    }
}

#[cfg(test)]
mod tests {
    //! 本物のWin32を検査のプロセス自身に当てる（花映塚は使わない）。
    use core::cell::Cell;

    use super::*;
    use crate::pad_extra::PadState;
    use crate::test_dir::temp_dir;
    use higanr_core::pad_dirs::{DIR_LEFT, DIR_UP};

    #[test]
    fn winmm_structs_match_the_games_layout() {
        assert_eq!(core::mem::size_of::<JOYINFOEX>(), 0x34);
        assert_eq!(core::mem::offset_of!(JOYINFOEX, dwPOV), 0x28);
        assert_eq!(core::mem::offset_of!(JOYINFOEX, dwButtons), 0x20);
        use windows_sys::Win32::Media::Multimedia as mm;
        let all = mm::JOY_RETURNX
            | mm::JOY_RETURNY
            | mm::JOY_RETURNZ
            | mm::JOY_RETURNR
            | mm::JOY_RETURNU
            | mm::JOY_RETURNV
            | mm::JOY_RETURNPOV
            | mm::JOY_RETURNBUTTONS;
        assert_eq!(JOY_RETURNALL, all as u32);
        let info = new_joyinfo();
        assert_eq!((info.dwSize, info.dwFlags), (0x34, 0xFF));
        assert_eq!(JOY_RETURNALL, 0xFF);
        assert_eq!(mm::JOYCAPS_HASPOV, pad_dirs::JOYCAPS_HASPOV);
    }

    #[test]
    fn real_winmm_calls_do_not_crash_and_agree_with_each_other() {
        for id in [0u32, 1, 7] {
            let pos = winmm_pov_of(id);
            let caps = winmm_caps(id);
            if pos.is_some() {
                assert!(caps.is_some(), "{id} 番: 位置は取れたのに caps が引けない");
            }
        }
    }

    #[test]
    fn a_match_keeps_the_last_answer_without_asking_winmm() {
        let hat = Some(pad_dirs::JOYCAPS_HASPOV);
        let s = PadState::new();
        let asked = Cell::new(0u32);
        let step = |playing: bool, last, now: [Option<u32>; 2]| {
            let caps = refresh(&s, PovMode::Auto, playing, last, &mut |id| {
                asked.set(asked.get() + 1);
                now[id as usize]
            });
            (caps, [s.winmm_gate(0), s.winmm_gate(1)], asked.take())
        };
        let menu = step(false, [None; 2], [hat, None]);
        assert_eq!(menu, ([hat, None], [true, false], 2));
        // 試合中に0番が抜けて1番が挿されても前回のまま。
        let playing = step(true, menu.0, [None, hat]);
        assert_eq!(playing, ([hat, None], [true, false], 0));
        let after = step(false, playing.0, [None, hat]);
        assert_eq!(after, ([None, hat], [false, true], 2));
    }

    #[test]
    fn asking_stops_only_while_the_match_scene_is_running() {
        use crate::rollback_play::SUP_FIELDS;
        for (cur, req, want) in [
            (Some(2), Some(2), true),
            (Some(2), Some(1), false),
            (Some(1), Some(2), false),
            (Some(1), Some(1), false),
            (None, Some(2), false),
            (Some(2), None, false),
        ] {
            let got = in_match(&mut |a| if a == SUP_FIELDS[0] { cur } else { req });
            assert_eq!(got, want, "{cur:?} {req:?}");
        }
    }

    // ---- 偽のCOMのデバイス ----

    thread_local! {
        static LAST_SIZE: Cell<u32> = const { Cell::new(0) };
        static POV: Cell<u32> = const { Cell::new(0xFFFF_FFFF) };
        static HR: Cell<i32> = const { Cell::new(0) };
    }

    unsafe extern "system" fn fake_get_device_state(
        _this: *mut c_void,
        cb: u32,
        data: *mut c_void,
    ) -> i32 {
        LAST_SIZE.with(|c| c.set(cb));
        if HR.with(Cell::get) < 0 {
            return HR.with(Cell::get);
        }
        // SAFETY: 呼び出し元（`dinput_pov0_of`）が`cb`バイトの書き込み可能な領域を渡している。
        let buf = unsafe { core::slice::from_raw_parts_mut(data.cast::<u8>(), cb as usize) };
        buf.fill(0);
        buf[0x20..0x24].copy_from_slice(&POV.with(Cell::get).to_le_bytes());
        buf[0x1C..0x20].copy_from_slice(&9000u32.to_le_bytes());
        buf[0x24..0x28].copy_from_slice(&27_000u32.to_le_bytes());
        0
    }

    /// 偽のIDirectInputDevice8: 先頭のワードがvtable。vtableの`0x24`番目（バイト）にGetDeviceStateを書き込む。
    #[repr(C)]
    struct FakeDevice {
        vtbl: *const [usize; 10],
    }

    #[test]
    fn dinput_read_calls_get_device_state_with_the_games_size_and_reads_pov0() {
        assert_eq!(DI_GET_DEVICE_STATE_OFFSET, 0x24);
        let mut vt = [0usize; 10];
        vt[(DI_GET_DEVICE_STATE_OFFSET / 4) as usize] = fake_get_device_state as *const () as usize;
        for (i, v) in vt.iter_mut().enumerate() {
            if i != 9 {
                *v = 0xDEAD_0000 + i;
            }
        }
        let dev = FakeDevice { vtbl: &vt };
        let p = &dev as *const FakeDevice as u32;
        POV.with(|c| c.set(13_500));
        HR.with(|c| c.set(0));
        assert_eq!(RealPadIo.dinput_pov0(p), Some(13_500));
        assert_eq!(LAST_SIZE.with(Cell::get), 0x110);
        HR.with(|c| c.set(-2_147_024_883)); // DIERR_NOTACQUIRED相当（負）
        assert_eq!(RealPadIo.dinput_pov0(p), None);
        HR.with(|c| c.set(0));
        assert_eq!(RealPadIo.dinput_pov0(0), None);
        let broken = FakeDevice {
            vtbl: core::ptr::null(),
        };
        assert_eq!(
            RealPadIo.dinput_pov0(&broken as *const FakeDevice as u32),
            None
        );
    }

    /// 偽の元の関数（`0x0042B410`の代わり）。引数をそれぞれ戻り値の別々のビットにコピーする。ecx = サイド、edx = デバイス、スタックの1ワード。
    unsafe extern "fastcall" fn fake_orig(seat: u32, dev: u32, acc: u32) -> u32 {
        acc | (seat << 8) | (dev << 12)
    }

    struct PovIo(Option<u32>);
    impl PadIo for PovIo {
        fn slots(&self) -> [u32; 2] {
            [1, 0] // winmmの経路
        }
        fn dinput_pov0(&self, _device: u32) -> Option<u32> {
            None
        }
        fn winmm_pov(&self, _joy_id: u32) -> Option<u32> {
            self.0
        }
    }

    struct PanicIo;
    impl PadIo for PanicIo {
        fn slots(&self) -> [u32; 2] {
            panic!("偽物: 読みの中のパニック")
        }
        fn dinput_pov0(&self, _device: u32) -> Option<u32> {
            None
        }
        fn winmm_pov(&self, _joy_id: u32) -> Option<u32> {
            None
        }
    }

    #[test]
    fn entry_calls_the_original_with_the_same_arguments_and_then_adds_the_hat() {
        let s = PadState::new();
        s.enable();
        s.set_winmm_gate(1, true);
        let r = entry_with(&s, &PovIo(Some(27_000)), fake_orig, 1, 1, 0x0003);
        assert_eq!(r, 0x0003 | (1 << 8) | (1 << 12) | DIR_LEFT);
        let r = entry_with(&s, &PovIo(Some(0xFFFF)), fake_orig, 1, 1, 0x0003);
        assert_eq!(r, 0x0003 | (1 << 8) | (1 << 12));
        let r = entry_with(&s, &PovIo(None), fake_orig, 0, 1, 0x0001);
        assert_eq!(r, 0x0001 | (1 << 12));
        s.disable();
        let r = entry_with(&s, &PovIo(Some(0)), fake_orig, 0, 1, 0x0001);
        assert_eq!(r, 0x0001 | (1 << 12));
        s.enable();
        let r = entry_with(&s, &PanicIo, fake_orig, 1, 0, 0x0010);
        assert_eq!(r, 0x0010 | (1 << 8));
        assert_ne!(r & DIR_UP, 0, "元のビット（0x10）は残る");
    }

    #[test]
    fn entry_with_has_the_games_fastcall_shape() {
        let f: PadFn = fake_orig;
        // SAFETY: 偽の元の関数（上）。約束は`PadFn`。
        let r = unsafe { f(2, 1, 0x00F0) };
        assert_eq!(r, 0x00F0 | (2 << 8) | (1 << 12));
    }

    // ---- 機械語の呼び出し元と呼び先の間に本物のrel32の書き換えで入口をはさむ ----

    use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    use crate::sites::{SiteDef, Use};
    use crate::test_code::RawCode;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
    };

    static T_STATE: PadState = PadState::new();
    static T_ORIG: AtomicUsize = AtomicUsize::new(0);
    static T_POV: AtomicU32 = AtomicU32::new(0xFFFF);

    struct TestIo;
    impl PadIo for TestIo {
        fn slots(&self) -> [u32; 2] {
            [1, 0]
        }
        fn dinput_pov0(&self, _device: u32) -> Option<u32> {
            None
        }
        fn winmm_pov(&self, _joy_id: u32) -> Option<u32> {
            Some(T_POV.load(Ordering::SeqCst))
        }
    }

    /// 検査の入口（`pad_entry`と同じ形。呼び先は機械語で書いた偽の元の関数）。
    extern "fastcall" fn test_entry(seat: u32, dev: u32, acc: u32) -> u32 {
        // SAFETY: `T_ORIG`は検査が書いた機械語の偽の元の関数（fastcall・スタック1個・`ret 4`）のアドレス。
        let orig = unsafe { core::mem::transmute::<usize, PadFn>(T_ORIG.load(Ordering::SeqCst)) };
        entry_with(&T_STATE, &TestIo, orig, seat, dev, acc)
    }

    #[test]
    fn patched_call_site_reaches_the_entry_with_the_games_calling_convention() {
        // SAFETY: 読み書き実行可能な0x1000バイトを確保する（解放は最後）。
        let mem = unsafe {
            VirtualAlloc(
                core::ptr::null(),
                0x1000,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            )
        } as usize;
        assert_ne!(mem, 0);
        let base = mem as u32;
        let callee = base + 0x100;
        // 偽の`0x0042B410`: eax = [esp+4] | (ecx << 8) | (edx << 12); ret 4。
        let callee_code: [u8; 20] = [
            0x8B, 0x44, 0x24, 0x04, // mov eax,[esp+4]
            0xC1, 0xE1, 0x08, // shl ecx,8
            0x09, 0xC8, // or eax,ecx
            0xC1, 0xE2, 0x0C, // shl edx,12
            0x09, 0xD0, // or eax,edx
            0xC2, 0x04, 0x00, // ret 4
            0x90, 0x90, 0x90,
        ];
        // 呼び出し元。ゲームと同じ形で呼び、戻った後にスタックの高さが元と違えばeaxを`0x0BAD0000`にする。
        let acc: u32 = 0x0000_1303;
        let seat: u32 = 1;
        let dev: u32 = 1;
        let call_at = base + 18;
        let rel = callee.wrapping_sub(call_at + 5);
        let mut caller: Vec<u8> = vec![0x53, 0x89, 0xE3, 0x68];
        caller.extend_from_slice(&acc.to_le_bytes());
        caller.push(0xB9);
        caller.extend_from_slice(&seat.to_le_bytes());
        caller.push(0xBA);
        caller.extend_from_slice(&dev.to_le_bytes());
        assert_eq!(caller.len() as u32, 18);
        caller.push(0xE8);
        caller.extend_from_slice(&rel.to_le_bytes());
        caller.extend_from_slice(&[
            0x39, 0xE3, // cmp ebx,esp
            0x74, 0x07, // je +7
            0x89, 0xDC, // mov esp,ebx
            0xB8, 0x00, 0x00, 0xAD, 0x0B, // mov eax,0x0BAD0000
            0x5B, // pop ebx
            0xC3, // ret
        ]);
        // SAFETY: どちらも確保した0x1000バイトの中（先頭と +0x100）。
        unsafe {
            core::ptr::copy_nonoverlapping(caller.as_ptr(), mem as *mut u8, caller.len());
            core::ptr::copy_nonoverlapping(
                callee_code.as_ptr(),
                (mem + 0x100) as *mut u8,
                callee_code.len(),
            );
        }
        let run = || -> u32 {
            // SAFETY: 先頭は上で書いた呼び出し元（cdeclで呼べる。ebxを保ちeaxに戻す）。
            let f = unsafe { core::mem::transmute::<usize, extern "C" fn() -> u32>(mem) };
            f()
        };
        let plain = acc | (seat << 8) | (dev << 12);
        assert_eq!(
            run(),
            plain,
            "書き換える前の呼び出し元と呼び先が合っていない"
        );

        // 本物の`install`の書き方でrel32を入口へ向ける。行は検査用の合成（アドレスは確保した領域）。
        let want: &'static [u8] = Box::leak(
            {
                let mut v = vec![0xE8];
                v.extend_from_slice(&rel.to_le_bytes());
                v
            }
            .into_boxed_slice(),
        );
        let rows = [SiteDef {
            name: "test_call",
            addr: call_at,
            expected: want,
            kind: Use::CallRel32 {
                original_target: callee,
            },
            source: "合成",
        }];
        T_ORIG.store(callee as usize, Ordering::SeqCst);
        T_STATE.enable();
        T_STATE.set_winmm_gate(1, true);
        let entry_fn: extern "fastcall" fn(u32, u32, u32) -> u32 = test_entry;
        let entry = entry_fn as usize as u32;
        let report = crate::pad_extra::install(&mut RawCode { base, span: 0x200 }, &rows, entry);
        assert!(report.complete(), "{:?}", report.lines);

        T_POV.store(27_000, Ordering::SeqCst);
        assert_eq!(run(), plain | DIR_LEFT, "入口が方向を足していない");
        T_POV.store(0, Ordering::SeqCst);
        assert_eq!(run(), plain | DIR_UP);
        T_POV.store(0xFFFF, Ordering::SeqCst);
        assert_eq!(run(), plain);
        T_STATE.disable();
        T_POV.store(27_000, Ordering::SeqCst);
        assert_eq!(run(), plain);
        // SAFETY: 上で確保した領域を1回だけ解放する。
        unsafe { VirtualFree(mem as *mut c_void, 0, MEM_RELEASE) };
    }

    #[test]
    fn a_foreign_process_is_refused_with_the_real_reader_and_nothing_is_written() {
        let mut env = RealHook::new();
        let entry_fn: extern "fastcall" fn(u32, u32, u32) -> u32 = test_entry;
        let r = crate::pad_extra::install(&mut env, PAD_SITES, entry_fn as usize as u32);
        assert_eq!(r.written, 0, "{:?}", r.lines);
        assert!(!r.complete());
        assert!(
            r.lines
                .iter()
                .any(|l| l.contains("1 バイトも書いていません")),
            "{:?}",
            r.lines
        );
        assert!(
            r.lines
                .iter()
                .any(|l| l.contains("不一致") || l.contains("読めない")),
            "{:?}",
            r.lines
        );
        assert!(r.verified < r.rows);
    }

    #[test]
    fn the_final_counts_line_reaches_the_main_log_queue_only_when_installed() {
        use core::sync::atomic::Ordering::SeqCst;
        let marker = |l: &String| l.starts_with("pad: 数え（終わり）");
        INSTALLED.store(0, SeqCst);
        push_final_counts();
        assert!(!crate::main_log::peek().iter().any(marker));
        INSTALLED.store(4, SeqCst);
        push_final_counts();
        INSTALLED.store(0, SeqCst);
        assert_eq!(
            crate::main_log::peek().iter().filter(|l| marker(l)).count(),
            1
        );
    }

    #[test]
    fn settings_come_from_the_ini_next_to_the_dll_or_the_env_path() {
        let d = temp_dir("a");
        let (s, why, problem) = load_settings_with(None, Some(&d));
        assert_eq!(s, PadSettings::default());
        assert!(
            why.contains("無い") && !problem,
            "ini が無いだけは誤りでない: {why}"
        );
        std::fs::write(d.join(INI_FILE), "[pad]\npov = 0\n").unwrap();
        assert_eq!(load_settings_with(None, Some(&d)).0.pov, PovMode::Off);
        std::fs::write(d.join(INI_FILE), "[pad]\npov = maybe\n").unwrap();
        let (s, why, problem) = load_settings_with(None, Some(&d));
        assert_eq!(s, PadSettings::default());
        assert!(why.contains("maybe") && problem, "{why}");
        let other = d.join("other.ini");
        std::fs::write(&other, "[pad]\npov = always\n").unwrap();
        assert_eq!(
            load_settings_with(Some(other.as_os_str()), Some(&d)).0.pov,
            PovMode::Always
        );
        let (s, why, problem) = load_settings_with(Some(std::ffi::OsStr::new("rel.ini")), Some(&d));
        assert_eq!(s, PadSettings::default());
        assert!(why.contains("絶対パス") && problem, "{why}");
        // ほかの行に誤りがあってもShift_JISで保存されていても`[pad]`は捨てない。
        for other in ["broken line\n", "[window]\nsize = ???\n"] {
            std::fs::write(d.join(INI_FILE), format!("{other}[pad]\npov = 0\n")).unwrap();
            let (s, why, problem) = load_settings_with(None, Some(&d));
            assert_eq!((s.pov, problem), (PovMode::Off, false), "{other:?}: {why}");
        }
        let mut sjis = b"; \x90\xdd\x92\xe8\n".to_vec();
        sjis.extend_from_slice(b"[pad]\npov = 0\n");
        std::fs::write(d.join(INI_FILE), sjis).unwrap();
        let (s, why, problem) = load_settings_with(None, Some(&d));
        assert_eq!((s.pov, problem), (PovMode::Off, false), "{why}");
        // 読み取れて有効なときも誤りではない。
        std::fs::write(d.join(INI_FILE), "[pad]\npov = 1\n").unwrap();
        assert!(!load_settings_with(None, Some(&d)).2);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// iniに誤りがあると設定の行が簡潔なログにも残る。呼び出しの形をソースの文字で調べる。
    #[test]
    fn an_ini_problem_reaches_every_setup_line_as_a_brief_line() {
        let src = include_str!("pad_extra_win.rs");
        let body = src.split("#[cfg(test)]").next().unwrap();
        assert!(
            body.contains("let (settings, source, ini_problem) = load_settings("),
            "ini の誤りを受けていない"
        );
        assert!(body.contains("push_setting_line(ini_problem || !report.complete(), l)"));
        assert!(body.contains("push_setting_line(\n            ini_problem,"));
    }

    #[test]
    fn the_distributed_ini_has_a_pad_section_that_parses_to_the_default() {
        let dist = include_str!("../../../scripts/dist/HiganRTool.ini");
        assert!(dist.contains("[pad]"));
        assert_eq!(
            pad_dirs::settings_from_text(dist),
            Ok(PadSettings { pov: PovMode::Auto })
        );
        assert!(crate::net_config::from_text(dist).is_ok());
    }
}
