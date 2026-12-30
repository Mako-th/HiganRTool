//! ローダーが使うWindowsのAPIの本物の呼び出し。
//! - `RealWin32`: ゲームの起動とDLLの注入
//! - `RealSingle`: 多重起動の確認
//! - `RealProbe`: DLLのimportがこのPCで解決できるかの確認
//! - `install_exception_filter`: 未処理の例外が起きた場所を1行残す
//! - ほか: クリップボード・時刻・Windowsのバージョンと言語・コンソール
//!
//! ローダーのunsafeはここと`folder_dialog.rs`にだけ書く。
//! 手順の判断はここに書かず`launch.rs`や`single.rs`に置く。検査はこのファイルを偽物に差し替えるのでここに書いた判断は検査されない。

// 標準ライブラリが乱数に使う`ProcessPrng`は遅延読み込みにしてある（`build.rs`の`/DELAYLOAD`）。その読み込みに失敗したときのフック。
// この関数がない古いWineでは普通のimportだとローダーが起動できないため。
higanr_prng_shim::install_delay_load_hook!();

use core::ffi::c_void;
use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::fs::File;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use windows_sys::Win32::Foundation::{
    CloseHandle, FreeLibrary, GetLastError, HANDLE, HMODULE, SYSTEMTIME, WAIT_FAILED,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS, FlushInstructionCache, ReadProcessMemory,
    SetUnhandledExceptionFilter, WriteProcessMemory,
};
// 自己検査だけが使う。
#[cfg(not(feature = "dist"))]
use windows_sys::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX, SetErrorMode,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, PAGE_PROTECTION_FLAGS,
    PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx, VirtualProtectEx,
};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
#[cfg(not(feature = "dist"))]
use windows_sys::Win32::System::Threading::GetExitCodeProcess;
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, CreateRemoteThread,
    GetExitCodeThread, PROCESS_INFORMATION, ResumeThread, STARTF_USESHOWWINDOW, STARTUPINFOW,
    TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE;

use crate::crash_log::{ExceptionFacts, LocalStamp, StackBuf, format_exception};
use crate::imports::{ImportName, ImportProbe, Presence};
use crate::win::{ErrorCode, Handle, ProcessInfo, Remote, Spawn, WaitResult, Win32};
use higanr_core::code_files::CF_UNICODETEXT;
use higanr_core::exception_names::ACCESS_VIOLATION;
use higanr_core::lang::Lang;
use higanr_module_at::module_at;

use crate::ui_lang::by_lang;

const ERROR_INVALID_PARAMETER: ErrorCode = 87;

fn last_error() -> ErrorCode {
    // SAFETY: 引数のない読み取りだけの関数で、どのスレッドから呼んでもよい。
    unsafe { GetLastError() }
}

fn h(handle: Handle) -> HANDLE {
    handle.0 as HANDLE
}

/// 終端0つきのUTF-16。途中に0があればNone。
fn wide_nul(s: &OsStr) -> Option<Vec<u16>> {
    let mut v: Vec<u16> = s.encode_wide().collect();
    if v.contains(&0) {
        return None;
    }
    v.push(0);
    Some(v)
}

/// 引数を`"`で囲んで`out`に足す。Cランタイムが元の引数に戻せるように末尾の`\`は2倍にする。
/// `"`か0を含む引数は断る（None）。
fn push_quoted(out: &mut Vec<u16>, arg: &OsStr) -> Option<()> {
    let w: Vec<u16> = arg.encode_wide().collect();
    if w.contains(&0) || w.contains(&(b'"' as u16)) {
        return None;
    }
    out.push(b'"' as u16);
    out.extend_from_slice(&w);
    let trailing = w.iter().rev().take_while(|&&c| c == b'\\' as u16).count();
    out.extend(std::iter::repeat_n(b'\\' as u16, trailing));
    out.push(b'"' as u16);
    Some(())
}

/// 子に渡すコマンドライン。引数がなければNone（`lpCommandLine`をNULLにする）。
/// NULLならWindowsは実行ファイルのパスを引用符なしで渡す。
/// Discordはコマンドラインの文字列で花映塚を見分ける。引用符なしで起動するほかのツールを使ってDiscordに登録した項目にも一致させるため。
/// 花映塚はコマンドラインの中身を使わない。
pub fn command_line_or_null(spawn: &Spawn) -> Result<Option<Vec<u16>>, ()> {
    if spawn.args.is_empty() {
        return Ok(None);
    }
    command_line(spawn).map(Some).ok_or(())
}

pub fn command_line(spawn: &Spawn) -> Option<Vec<u16>> {
    let mut out = Vec::new();
    push_quoted(&mut out, spawn.exe.as_os_str())?;
    for a in &spawn.args {
        out.push(b' ' as u16);
        push_quoted(&mut out, a)?;
    }
    out.push(0);
    Some(out)
}

/// 子の起動の指定。`no_activate`なら最初のウィンドウを前面に出さない（最初の`ShowWindow`の`nCmdShow`が`SW_SHOWNOACTIVATE`になる）。
/// 前面のアプリの子孫として起動したプロセスの最初のウィンドウにはWindowsが前面を渡す。そのままだと花映塚が作業中のアプリからキー入力を奪う。
/// 花映塚が起動の直後に自分で前面を取ることまでは防げない。
pub fn startup_info(no_activate: bool) -> STARTUPINFOW {
    let mut si = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    if no_activate {
        si.dwFlags |= STARTF_USESHOWWINDOW;
        si.wShowWindow = SW_SHOWNOACTIVATE as u16;
    }
    si
}

pub struct RealWin32;

impl Win32 for RealWin32 {
    fn read_file(&mut self, path: &Path) -> Result<Vec<u8>, String> {
        std::fs::read(path).map_err(|e| e.to_string())
    }

    fn load_library_w_address(&mut self) -> Result<usize, ErrorCode> {
        let name = wide_nul(OsStr::new("kernel32.dll")).ok_or(ERROR_INVALID_PARAMETER)?;
        // SAFETY: `name`は終端0つきで生きている。kernel32.dllは常に載っているので参照を増やさないGetModuleHandleWで足りる。
        let module = unsafe { GetModuleHandleW(name.as_ptr()) };
        if module.is_null() {
            return Err(last_error());
        }
        // SAFETY: `module`は有効なHMODULE、名前は終端0つきのASCII。
        let proc = unsafe { GetProcAddress(module, c"LoadLibraryW".as_ptr().cast()) };
        match proc {
            Some(f) => Ok(f as usize),
            None => Err(last_error()),
        }
    }

    fn create_process_suspended(&mut self, spawn: &Spawn) -> Result<ProcessInfo, ErrorCode> {
        let app = wide_nul(spawn.exe.as_os_str()).ok_or(ERROR_INVALID_PARAMETER)?;
        let mut cmd = command_line_or_null(spawn).map_err(|()| ERROR_INVALID_PARAMETER)?;
        let cwd = wide_nul(spawn.cwd.as_os_str()).ok_or(ERROR_INVALID_PARAMETER)?;
        // 足す変数がなければNULLを渡して親の環境を継がせる。あれば親の環境に重ねたブロックを渡す。
        let env_block = if spawn.env.is_empty() {
            None
        } else {
            Some(
                crate::env_block::build(std::env::vars_os(), &spawn.env)
                    .ok_or(ERROR_INVALID_PARAMETER)?,
            )
        };
        let flags = CREATE_SUSPENDED
            | if env_block.is_some() {
                CREATE_UNICODE_ENVIRONMENT
            } else {
                0
            };
        let env_ptr: *const c_void = env_block
            .as_ref()
            .map_or(ptr::null(), |b| b.as_ptr().cast());
        let si = startup_info(spawn.no_activate);
        let mut pi = PROCESS_INFORMATION::default();
        let cmd_ptr = cmd.as_mut().map_or(ptr::null_mut(), |c| c.as_mut_ptr());
        // SAFETY: 文字列は終端0つきで生きている。lpCommandLineは書き換えられうるので自分の`Vec`かNULLを渡す。
        // ハンドルは継承させない。環境はnullか、生きている`env_block`（CREATE_UNICODE_ENVIRONMENTを立てた）。
        let ok = unsafe {
            CreateProcessW(
                app.as_ptr(),
                cmd_ptr,
                ptr::null(),
                ptr::null(),
                0,
                flags,
                env_ptr,
                cwd.as_ptr(),
                &si,
                &mut pi,
            )
        };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(ProcessInfo {
            process: Handle(pi.hProcess as usize),
            thread: Handle(pi.hThread as usize),
            pid: pi.dwProcessId,
        })
    }

    fn virtual_alloc(&mut self, process: Handle, size: usize) -> Result<Remote, ErrorCode> {
        // SAFETY: 相手のプロセスに領域を作るだけ。`process`は閉じていない全権のハンドル。
        let p = unsafe {
            VirtualAllocEx(
                h(process),
                ptr::null(),
                size,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        if p.is_null() {
            return Err(last_error());
        }
        Ok(Remote(p as usize))
    }

    fn write_memory(&mut self, process: Handle, at: Remote, data: &[u8]) -> Result<(), ErrorCode> {
        let mut written = 0usize;
        // SAFETY: 読むのは`data`、書くのは相手の`at`（`data.len()`以上を確保した領域）。
        let ok = unsafe {
            WriteProcessMemory(
                h(process),
                at.0 as *const c_void,
                data.as_ptr().cast(),
                data.len(),
                &mut written,
            )
        };
        if ok == 0 {
            return Err(last_error());
        }
        if written != data.len() {
            // 一部しか書き込めなかった。途中で切れたパスのDLLを読ませないよう失敗にする。
            return Err(ERROR_INVALID_PARAMETER);
        }
        Ok(())
    }

    fn read_memory(
        &mut self,
        process: Handle,
        at: usize,
        len: usize,
    ) -> Result<Vec<u8>, ErrorCode> {
        let mut buf = vec![0u8; len];
        let mut read = 0usize;
        // SAFETY: 書くのは`buf`（`len`バイト）、読むのは相手の`at`（読み取れなければ失敗を返すだけ）。
        let ok = unsafe {
            ReadProcessMemory(
                h(process),
                at as *const c_void,
                buf.as_mut_ptr().cast(),
                len,
                &mut read,
            )
        };
        if ok == 0 {
            return Err(last_error());
        }
        if read != len {
            return Err(ERROR_INVALID_PARAMETER);
        }
        Ok(buf)
    }

    fn patch_code(&mut self, process: Handle, at: usize, data: &[u8]) -> Result<(), ErrorCode> {
        let mut old: PAGE_PROTECTION_FLAGS = 0;
        // SAFETY: 相手の`at`から`data.len()`バイトの保護を変えるだけ。
        let ok = unsafe {
            VirtualProtectEx(
                h(process),
                at as *const c_void,
                data.len(),
                PAGE_EXECUTE_READWRITE,
                &mut old,
            )
        };
        if ok == 0 {
            return Err(last_error());
        }
        let mut written = 0usize;
        // SAFETY: 読むのは`data`、書くのは相手の`at`（上で書き込み可能にした）。
        let wrote = unsafe {
            WriteProcessMemory(
                h(process),
                at as *const c_void,
                data.as_ptr().cast(),
                data.len(),
                &mut written,
            )
        };
        let write_err = if wrote == 0 {
            Some(last_error())
        } else if written != data.len() {
            Some(ERROR_INVALID_PARAMETER)
        } else {
            None
        };
        let mut back: PAGE_PROTECTION_FLAGS = 0;
        // SAFETY: 上と同じ範囲の保護を戻すだけ。
        let restored = unsafe {
            VirtualProtectEx(h(process), at as *const c_void, data.len(), old, &mut back)
        };
        if let Some(e) = write_err {
            return Err(e);
        }
        if restored == 0 {
            return Err(last_error());
        }
        // SAFETY: 相手のプロセスの命令キャッシュをフラッシュするだけ（書いた範囲）。
        let flushed = unsafe { FlushInstructionCache(h(process), at as *const c_void, data.len()) };
        if flushed == 0 {
            return Err(last_error());
        }
        Ok(())
    }

    fn create_remote_thread(
        &mut self,
        process: Handle,
        start: usize,
        param: Remote,
    ) -> Result<Handle, ErrorCode> {
        if start == 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        // SAFETY: `start`は0でないアドレス（kernel32のLoadLibraryW）で、呼ぶのは相手のプロセスの中だけ。
        // 32bitではusizeと関数ポインタは同じ大きさ。
        let routine: unsafe extern "system" fn(*mut c_void) -> u32 =
            unsafe { core::mem::transmute::<usize, _>(start) };
        // SAFETY: `process`は閉じていない全権のハンドル。引数は相手の中のアドレスで、こちらでは参照しない。
        let t = unsafe {
            CreateRemoteThread(
                h(process),
                ptr::null(),
                0,
                Some(routine),
                param.0 as *const c_void,
                0,
                ptr::null_mut(),
            )
        };
        if t.is_null() {
            return Err(last_error());
        }
        Ok(Handle(t as usize))
    }

    fn wait(&mut self, handle: Handle, timeout_ms: u32) -> WaitResult {
        // SAFETY: `handle`は閉じていないハンドル（スレッドかプロセス）。待つだけで何も書かない。
        let r = unsafe { WaitForSingleObject(h(handle), timeout_ms) };
        match r {
            WAIT_OBJECT_0 => WaitResult::Signaled,
            WAIT_TIMEOUT => WaitResult::TimedOut,
            WAIT_FAILED => WaitResult::Failed(last_error()),
            // WAIT_ABANDONEDはミューテックスにしか返らない。
            other => WaitResult::Failed(other),
        }
    }

    fn thread_exit_code(&mut self, thread: Handle) -> Result<u32, ErrorCode> {
        let mut code = 0u32;
        // SAFETY: `thread`は閉じていないスレッドのハンドル。`code`は呼び出しの間生きている。
        let ok = unsafe { GetExitCodeThread(h(thread), &mut code) };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(code)
    }

    fn virtual_free(&mut self, process: Handle, at: Remote) -> Result<(), ErrorCode> {
        // SAFETY: `at`はvirtual_allocが返した領域の先頭（MEM_RELEASEでは大きさに0）。相手のメモリだけに触る。
        let ok = unsafe { VirtualFreeEx(h(process), at.0 as *mut c_void, 0, MEM_RELEASE) };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(())
    }

    fn resume_thread(&mut self, thread: Handle) -> Result<u32, ErrorCode> {
        // SAFETY: `thread`はCreateProcessWが返した主スレッドのハンドル（閉じていない）。
        let r = unsafe { ResumeThread(h(thread)) };
        if r == u32::MAX {
            return Err(last_error());
        }
        Ok(r)
    }

    fn terminate_process(&mut self, process: Handle, exit_code: u32) -> Result<(), ErrorCode> {
        // SAFETY: `process`はこのローダーが作ったプロセスのハンドル（他人のプロセスは殺さない）。
        let ok = unsafe { TerminateProcess(h(process), exit_code) };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(())
    }

    fn close_handle(&mut self, handle: Handle) -> Result<(), ErrorCode> {
        // SAFETY: `handle`はこのローダーが開いたハンドルで、閉じるのはこの1回だけ。
        let ok = unsafe { CloseHandle(h(handle)) };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(())
    }
}

#[cfg(not(feature = "dist"))]
impl RealWin32 {
    /// 自己検査がターゲットの終了コードを読む。起動の手順では使わないので`Win32`トレイトには入れない。
    pub fn process_exit_code(&mut self, process: Handle) -> Result<u32, ErrorCode> {
        let mut code = 0u32;
        // SAFETY: `process`は閉じていないプロセスのハンドル。`code`は呼び出しの間生きている。
        let ok = unsafe { GetExitCodeProcess(h(process), &mut code) };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(code)
    }
}

/// 自己検査用。読み込めないDLLを読ませたときにOSのエラーのウィンドウで止まらないようにする。
/// 設定は子プロセスにも引き継がれる。本番では呼ばない。
#[cfg(not(feature = "dist"))]
pub fn quiet_error_mode() {
    // SAFETY: 自分のプロセスの設定を1つ変えるだけ。戻り値（前の設定）は使わない。
    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX);
    }
}

/// コンソールウィンドウを使っているプロセスの数。取れなければNone。
/// 1 = ショートカットなどから起動してこのexeだけ、2以上 = コマンドプロンプトや検査のツールから起動した
pub fn console_process_count() -> Option<u32> {
    use windows_sys::Win32::System::Console::GetConsoleProcessList;
    let mut ids = [0u32; 4];
    // SAFETY: `ids`は長さ4の書き込み可能な配列で、その長さを渡す（戻り値は配列より多くても数は正しい）。
    let n = unsafe { GetConsoleProcessList(ids.as_mut_ptr(), ids.len() as u32) };
    (n != 0).then_some(n)
}

/// 多重起動の確認（`single`）で使う本物。ほかのプロセスについては一覧とパスを読むだけ。
pub struct RealSingle;

impl crate::single::Host for RealSingle {
    fn lock(&mut self, name: &str) -> crate::single::Lock {
        use crate::single::Lock;
        use windows_sys::Win32::Foundation::WAIT_ABANDONED;
        use windows_sys::Win32::System::Threading::CreateMutexW;
        let Some(wide) = wide_nul(OsStr::new(name)) else {
            return Lock::Failed(ERROR_INVALID_PARAMETER);
        };
        // SAFETY: `wide`は終端0つきで生きている。属性は既定（NULL）、最初は誰も持たない。
        let m = unsafe { CreateMutexW(ptr::null(), 0, wide.as_ptr()) };
        if m.is_null() {
            return Lock::Failed(last_error());
        }
        // SAFETY: `m`は上で作った有効なミューテックスのハンドル。待たずに取るだけ。
        match unsafe { WaitForSingleObject(m, 0) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Lock::Held(m as usize),
            other => {
                let e = if other == WAIT_FAILED {
                    last_error()
                } else {
                    0
                };
                // SAFETY: 取れなかったので`m`は閉じて捨てる（1回だけ）。
                unsafe { CloseHandle(m) };
                if other == WAIT_TIMEOUT {
                    Lock::Busy
                } else {
                    Lock::Failed(e)
                }
            }
        }
    }

    fn unlock(&mut self, token: usize) {
        use windows_sys::Win32::System::Threading::ReleaseMutex;
        let m = token as HANDLE;
        // SAFETY: `token`は`lock`が返した、同じスレッドで取ったミューテックス。放して閉じるのは1回だけ。
        unsafe {
            ReleaseMutex(m);
            CloseHandle(m);
        }
    }

    fn processes(&mut self) -> Result<Vec<(u32, String)>, ErrorCode> {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        };
        // SAFETY: 引数は定数だけ。失敗はINVALID_HANDLE_VALUE。
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snap == INVALID_HANDLE_VALUE {
            return Err(last_error());
        }
        // SAFETY: 0で埋めた構造体で足りる（dwSizeは下で設定する）。
        let mut entry: PROCESSENTRY32W = unsafe { core::mem::zeroed() };
        entry.dwSize = core::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut out = Vec::new();
        // SAFETY: `snap`は有効なスナップショット、`entry`はdwSizeを設定した書き込み可能な構造体。
        let mut more = unsafe { Process32FirstW(snap, &mut entry) } != 0;
        while more {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            out.push((
                entry.th32ProcessID,
                String::from_utf16_lossy(&entry.szExeFile[..len]),
            ));
            // SAFETY: 同上。
            more = unsafe { Process32NextW(snap, &mut entry) } != 0;
        }
        // SAFETY: 上で作った`snap`を閉じる（1回だけ）。
        unsafe { CloseHandle(snap) };
        Ok(out)
    }

    fn image_path(&mut self, pid: u32) -> Option<String> {
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
        };
        // SAFETY: 制限つきの情報だけを求めて開く。開けなければNULL。
        let p = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if p.is_null() {
            return None;
        }
        // パスの長さの上限（32767文字）に終端の0を足した分。
        let mut buf = vec![0u16; 32_768];
        let mut len = buf.len() as u32;
        // SAFETY: `p`は有効なプロセスのハンドル。`buf`は`len`文字を書き込める。0はWin32形式のパス。
        let ok = unsafe { QueryFullProcessImageNameW(p, 0, buf.as_mut_ptr(), &mut len) };
        // SAFETY: 上で開いた`p`を閉じる（1回だけ）。
        unsafe { CloseHandle(p) };
        (ok != 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }

    fn mutex_exists(&mut self, name: &str) -> bool {
        use windows_sys::Win32::System::Threading::OpenMutexW;
        // 標準のアクセス権のSYNCHRONIZE（待てるだけ）。
        const SYNCHRONIZE: u32 = 0x0010_0000;
        let Some(wide) = wide_nul(OsStr::new(name)) else {
            return false;
        };
        // SAFETY: `wide`は終端0つきで生きている。開くだけで、作らない・取らない。
        let m = unsafe { OpenMutexW(SYNCHRONIZE, 0, wide.as_ptr()) };
        if m.is_null() {
            return false;
        }
        // SAFETY: 上で開いた`m`を閉じる（1回だけ）。
        unsafe { CloseHandle(m) };
        true
    }
}

/// OSのUIの言語（`GetUserDefaultUILanguage`。LANGID）。画面の言語の既定に使う。
pub fn user_ui_langid() -> u16 {
    // SAFETY: 引数のない読み取りだけの関数で、どのスレッドから呼んでもよい。
    unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() }
}

fn api_error(name: &str, code: ErrorCode, lang: Lang) -> String {
    by_lang!(lang, ja: "{name}、GetLastError {code}", en: "{name}, GetLastError {code}")
}

/// `OpenClipboard`を試す回数。他のアプリが一瞬開いていると断られるため。
const CLIPBOARD_TRIES: u32 = 5;
const CLIPBOARD_GAP_MS: u64 = 20;

/// `text`をクリップボードへコピーする。失敗したら理由を返す。
/// 使っている人のクリップボードを書き換えるので検査からは呼ばない（`code_relay::Host`の偽物に差し替える）。
///
/// クリップボードはNULLのウィンドウで開く。
/// Windowsの文書には「EmptyClipboardすると持ち主がNULLになりSetClipboardDataが失敗する」とあるが実物では検証していない。
pub fn set_clipboard_text(text: &str, lang: Lang) -> Result<(), String> {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
    };

    if text.contains('\0') {
        return Err(match lang {
            Lang::Ja => "文字の途中に0があります",
            Lang::En => "the text contains a NUL character",
        }
        .to_string());
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let mut opened = false;
    for i in 0..CLIPBOARD_TRIES {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(CLIPBOARD_GAP_MS));
        }
        // SAFETY: NULLのウィンドウ（呼び出しスレッドがクリップボードを開く側になる）。何も読み書きしない。
        if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
            opened = true;
            break;
        }
    }
    if !opened {
        return Err(api_error("OpenClipboard", last_error(), lang));
    }
    let result = (|| {
        // SAFETY: 上で開いたクリップボードを、このスレッドから空にするだけ。
        if unsafe { EmptyClipboard() } == 0 {
            return Err(api_error("EmptyClipboard", last_error(), lang));
        }
        let bytes = wide.len() * std::mem::size_of::<u16>();
        // SAFETY: 動かせるグローバルメモリを`bytes`だけ確保する。失敗ならNULLが返るので下でチェックする。
        let mem = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) };
        if mem.is_null() {
            return Err(api_error("GlobalAlloc", last_error(), lang));
        }
        // SAFETY: `mem`は上で確保した閉じていないハンドル。ロックを掛けてアドレスを得る。
        let p = unsafe { GlobalLock(mem) }.cast::<u16>();
        if p.is_null() {
            let e = last_error();
            // SAFETY: `mem`はまだクリップボードに渡していないのでこちらが返す。
            unsafe { GlobalFree(mem) };
            return Err(api_error("GlobalLock", e, lang));
        }
        // SAFETY: `p`は`wide.len()`個のu16を確保した領域の先頭で、`wide`と重ならない。書き終えたらロックを解除する。
        unsafe {
            ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
            GlobalUnlock(mem);
        }
        // SAFETY: 空にしたクリップボードへロックを解除したメモリを渡す。成功すれば所有者はシステムに移る。
        if unsafe { SetClipboardData(CF_UNICODETEXT, mem) }.is_null() {
            let e = last_error();
            // SAFETY: 渡せなかったので所有者はこちらのまま。返す。
            unsafe { GlobalFree(mem) };
            return Err(api_error("SetClipboardData", e, lang));
        }
        Ok(())
    })();
    // SAFETY: 上で開いたクリップボードを閉じる（成功でも失敗でも1回だけ）。
    unsafe { CloseClipboard() };
    result
}

#[cfg(not(feature = "dist"))]
pub fn module_loaded(path: &Path) -> bool {
    let Some(name) = wide_nul(path.as_os_str()) else {
        return false;
    };
    // SAFETY: `name`は終端0つきで生きている。参照を増やさずに取得するだけ。
    let m = unsafe { GetModuleHandleW(name.as_ptr()) };
    !m.is_null()
}

/// ローカルの時刻（段階ログの行頭とファイル名）。
pub fn local_stamp() -> LocalStamp {
    let mut st = SYSTEMTIME::default();
    // SAFETY: `st`はGetLocalTimeが書くSYSTEMTIMEそのもの。
    unsafe { GetLocalTime(&mut st) };
    LocalStamp {
        year: st.wYear,
        month: st.wMonth,
        day: st.wDay,
        hour: st.wHour,
        minute: st.wMinute,
        second: st.wSecond,
        millis: st.wMilliseconds,
    }
}

/// `RtlGetVersion`のOSVERSIONINFOW。`GetVersionExW`はマニフェストに対応を書いていないとWindows 8.1以降でも6.2を返すので使わない。
#[repr(C)]
struct OsVersionInfo {
    size: u32,
    major: u32,
    minor: u32,
    build: u32,
    platform: u32,
    csd: [u16; 128],
}

/// `10.0.19045`の形のWindowsのバージョン。ntdllの`RtlGetVersion`が取得できなければ`不明`。
pub fn os_version() -> String {
    let Some(name) = wide_nul(OsStr::new("ntdll.dll")) else {
        return "不明".to_string();
    };
    // SAFETY: `name`は終端0つきで生きている。ntdll.dllは全プロセスに載っているので参照を増やさない関数で足りる。
    let ntdll = unsafe { GetModuleHandleW(name.as_ptr()) };
    if ntdll.is_null() {
        return "不明".to_string();
    }
    // SAFETY: `ntdll`は有効なHMODULE、名前は終端0つきのASCII。
    let Some(f) = (unsafe { GetProcAddress(ntdll, c"RtlGetVersion".as_ptr().cast()) }) else {
        return "不明".to_string();
    };
    type RtlGetVersion = unsafe extern "system" fn(*mut OsVersionInfo) -> i32;
    // SAFETY: RtlGetVersionはOSVERSIONINFOWを1つ受ける関数で、32bitでは関数のアドレスと同じ大きさの型に直せる。
    let f: RtlGetVersion = unsafe { core::mem::transmute(f) };
    let mut info = OsVersionInfo {
        size: size_of::<OsVersionInfo>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform: 0,
        csd: [0; 128],
    };
    // SAFETY: `info`は`size`を正しく書いたOSVERSIONINFOWと同じ並びで、呼び出しの間生きている。
    let status = unsafe { f(&mut info) };
    if status != 0 {
        return "不明".to_string();
    }
    format!("{}.{}.{}", info.major, info.minor, info.build)
}

/// Wine / Protonの上かどうか（DLLの`win::wine_version`と同じ判定）。
pub use higanr_prng_shim::is_wine;

const ERROR_MOD_NOT_FOUND: ErrorCode = 126;

/// importの関数がこのPCにあるかを調べる本物。DLLをこのプロセスに実際に読み込んで関数を探す。読み込んだDLLは最後に解放する。
#[derive(Default)]
pub struct RealProbe {
    /// DLLの名前（小文字）ごとに、読み込んだアドレスか失敗のコードを持つ。同じDLLは1回だけ読み込む。
    loaded: HashMap<String, Result<usize, ErrorCode>>,
}

impl RealProbe {
    fn load(dll: &str) -> Result<usize, ErrorCode> {
        let name = wide_nul(OsStr::new(dll)).ok_or(ERROR_INVALID_PARAMETER)?;
        // SAFETY: `name`は終端0つきで生きている。探す場所をSystem32だけにして同じ名前の別のDLLを拾わない。
        let m =
            unsafe { LoadLibraryExW(name.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if m.is_null() {
            return Err(last_error());
        }
        Ok(m as usize)
    }
}

impl ImportProbe for RealProbe {
    fn probe(&mut self, dll: &str, name: &ImportName) -> Presence {
        let lib = *self
            .loaded
            .entry(dll.to_ascii_lowercase())
            .or_insert_with(|| Self::load(dll));
        let module = match lib {
            Ok(m) => m as HMODULE,
            Err(ERROR_MOD_NOT_FOUND) => return Presence::NoDll,
            Err(e) => return Presence::LoadFailed(e),
        };
        let proc = match name {
            ImportName::Name(n) => {
                let Ok(c) = CString::new(n.as_bytes()) else {
                    return Presence::NoFunction;
                };
                // SAFETY: `module`は`load`が返した読み込み済みのDLL、`c`は終端0つきで生きている。
                unsafe { GetProcAddress(module, c.as_ptr().cast()) }
            }
            // SAFETY: 序数での引き当て（下位16ビットだけを持つ値をポインタの形で渡す決まり）。
            ImportName::Ordinal(o) => unsafe {
                GetProcAddress(module, usize::from(*o) as *const u8)
            },
        };
        if proc.is_some() {
            Presence::Found
        } else {
            Presence::NoFunction
        }
    }
}

impl Drop for RealProbe {
    fn drop(&mut self) {
        for m in self.loaded.values().filter_map(|r| r.as_ref().ok()) {
            // SAFETY: `load`が1回だけ読んだDLLを、DLLごとに1回だけ手放す。
            unsafe { FreeLibrary(*m as HMODULE) };
        }
    }
}

// ---- 未処理の例外 ----

/// 本番が`install_exception_filter`に渡す値。1行書いた後はOSの普通の異常終了の扱い（報告のウィンドウ・イベントログ）に任せる。
pub const EXCEPTION_PASS_ON: i32 = EXCEPTION_CONTINUE_SEARCH;

static EXCEPTION_FILE: OnceLock<File> = OnceLock::new();
static EXCEPTION_VERDICT: AtomicI32 = AtomicI32::new(EXCEPTION_CONTINUE_SEARCH);
static FILTER_INSTALLED: AtomicBool = AtomicBool::new(false);

/// 未処理の例外（アクセス違反など）が起きた場所を1行書くフィルターを登録する。登録するのは最初の1回だけ。
/// `verdict`: 書いた後にOSへ返す値。本番は`EXCEPTION_PASS_ON`
///
/// `attach_exception_file`を呼ぶまでは標準エラーに書く。ゲームのフォルダの外だと分かるまでログのファイルを作らないため。
pub fn install_exception_filter(verdict: i32) {
    EXCEPTION_VERDICT.store(verdict, Ordering::Relaxed);
    if FILTER_INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    // SAFETY: `exception_filter`は`LPTOP_LEVEL_EXCEPTION_FILTER`の形で、プロセスが終わるまで有効な関数。戻り値（前のフィルター）は使わない。
    unsafe { SetUnhandledExceptionFilter(Some(exception_filter)) };
}

/// 以降の未処理の例外の行を`file`へ書く。最初に渡した1つだけが有効。
pub fn attach_exception_file(file: File) {
    let _ = EXCEPTION_FILE.set(file);
}

unsafe extern "system" fn exception_filter(info: *const EXCEPTION_POINTERS) -> i32 {
    // SAFETY: OSが渡す例外の情報で、この呼び出しの間は有効。
    unsafe {
        match EXCEPTION_FILE.get() {
            Some(file) => write_exception(file, info),
            None => write_exception(std::io::stderr(), info),
        }
    }
    EXCEPTION_VERDICT.load(Ordering::Relaxed)
}

/// 例外のコード・アドレス・モジュール+RVAを1行書く。
/// 壊れたプロセスの中で走るのでメモリを確保しない。使うのはスタックの固定長の領域だけ。
///
/// # Safety
/// `info`はnullか、`ExceptionRecord`がnullか有効な`EXCEPTION_RECORD`を指す`EXCEPTION_POINTERS`。
unsafe fn write_exception(mut file: impl std::io::Write, info: *const EXCEPTION_POINTERS) {
    // SAFETY: 呼び出し側の約束（nullか有効）。
    let Some(info) = (unsafe { info.as_ref() }) else {
        return;
    };
    // SAFETY: 同上。
    let Some(rec) = (unsafe { info.ExceptionRecord.as_ref() }) else {
        return;
    };
    let address = rec.ExceptionAddress as usize;
    let code = rec.ExceptionCode as u32;
    let mut name = [0u8; 260];
    let module = module_at(address, &mut name);
    let access = (code == ACCESS_VIOLATION && rec.NumberParameters >= 2)
        .then(|| (rec.ExceptionInformation[0], rec.ExceptionInformation[1]));
    let mut line = StackBuf::<512>::new();
    let _ = format_exception(
        &mut line,
        &ExceptionFacts {
            code,
            address,
            module: module.map(|m| (m.name, m.rva)),
            access,
        },
    );
    let _ = file.write_all(line.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::temp_dir;
    use std::ffi::OsString;
    use std::path::PathBuf;

    fn spawn(exe: &str, args: &[&str]) -> Spawn {
        Spawn {
            exe: PathBuf::from(exe),
            args: args.iter().map(OsString::from).collect(),
            cwd: PathBuf::from("C:\\"),
            env: Vec::new(),
            no_activate: false,
        }
    }

    fn s(v: &[u16]) -> String {
        String::from_utf16(&v[..v.len() - 1]).unwrap()
    }

    #[test]
    fn command_line_quotes_each_argument() {
        let c = command_line(&spawn(
            "C:\\a b\\x.exe",
            &["--selftest-target", "C:\\d e\\"],
        ))
        .unwrap();
        assert_eq!(*c.last().unwrap(), 0);
        assert_eq!(
            s(&c),
            "\"C:\\a b\\x.exe\" \"--selftest-target\" \"C:\\d e\\\\\""
        );
        let c = command_line(&spawn("C:\\x.exe", &[])).unwrap();
        assert_eq!(s(&c), "\"C:\\x.exe\"");
    }

    #[test]
    fn startup_info_hides_activation_only_when_asked() {
        let quiet = startup_info(true);
        assert_eq!(quiet.dwFlags & 0x0000_0001, 0x0000_0001);
        assert_eq!(quiet.wShowWindow, 4);
        let normal = startup_info(false);
        assert_eq!(normal.dwFlags, 0);
        assert_eq!(normal.wShowWindow, 0);
        for si in [&quiet, &normal] {
            assert_eq!(si.cb as usize, size_of::<STARTUPINFOW>());
        }
    }

    #[test]
    fn command_line_rejects_quote_and_nul() {
        assert!(command_line(&spawn("C:\\x.exe", &["a\"b"])).is_none());
        assert!(command_line(&spawn("C:\\x.exe", &["a\0b"])).is_none());
    }

    #[test]
    fn a_launch_without_args_passes_a_null_command_line() {
        assert_eq!(
            command_line_or_null(&spawn("C:\\Program Files (x86)\\x\\th09.exe", &[])),
            Ok(None)
        );
        let with = command_line_or_null(&spawn("C:\\x.exe", &["a b"]))
            .unwrap()
            .unwrap();
        assert_eq!(Some(with), command_line(&spawn("C:\\x.exe", &["a b"])));
        assert_eq!(
            command_line_or_null(&spawn("C:\\x.exe", &["a\"b"])),
            Err(())
        );
    }

    #[test]
    fn os_version_and_local_time_are_read() {
        let v = os_version();
        let parts: Vec<u32> = v.split('.').filter_map(|p| p.parse().ok()).collect();
        assert!(parts.len() == 3 && parts[0] >= 6, "{v}");
        let t = local_stamp();
        assert!(t.year >= 2024 && (1..=12).contains(&t.month) && (1..=31).contains(&t.day));
        assert!(t.hour < 24 && t.minute < 60 && t.second < 61 && t.millis < 1000);
    }

    #[test]
    fn the_probe_tells_a_present_function_from_a_missing_one() {
        let mut p = RealProbe::default();
        let name = |s: &str| ImportName::Name(s.to_string());
        assert_eq!(
            p.probe("KERNEL32.dll", &name("CreateFileW")),
            Presence::Found
        );
        assert_eq!(
            p.probe("kernel32.dll", &name("HigaNoSuchFunctionXyz")),
            Presence::NoFunction
        );
        assert_eq!(
            p.probe("kernel32.dll", &ImportName::Ordinal(0xFFFF)),
            Presence::NoFunction
        );
        assert_eq!(
            p.probe("higan_no_such_dll_xyz.dll", &name("F")),
            Presence::NoDll
        );
    }

    #[test]
    fn every_import_of_this_running_exe_is_found() {
        let me = std::env::current_exe().unwrap();
        let bytes = std::fs::read(me).unwrap();
        let imports = crate::imports::read_imports(&bytes).expect("この exe の import 表");
        assert!(imports.len() > 20, "{} 件しか読めていない", imports.len());
        let report = crate::imports::check(&bytes, &mut RealProbe::default()).unwrap();
        assert_eq!(report.checked, imports.len());
        assert!(report.missing.is_empty(), "{:?}", report.missing);
        assert!(report.unchecked.is_empty(), "{:?}", report.unchecked);
    }

    // ビルドしたDLLのimportがこのPCで全部解決できるかどうか。`build.bat`の後に`--ignored`で走らせる。
    // DLLの場所は環境変数`HIGANR_IMPORT_CHECK_DLL`。なければ`build\bin`の`HiganRTool.dll`。
    #[test]
    #[ignore = "組み上がった DLL を読むので、build.bat の後に --ignored で走らせる"]
    fn every_import_of_the_built_dll_is_found_here() {
        let path = std::env::var_os("HIGANR_IMPORT_CHECK_DLL")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../build/bin/HiganRTool.dll")
            });
        let bytes = std::fs::read(&path).expect("DLL が読める");
        let report = crate::imports::check(&bytes, &mut RealProbe::default()).unwrap();
        println!("{} 件を引いた: {report:?}", report.checked);
        assert!(
            report.checked > 100,
            "{} 件しか読めていない",
            report.checked
        );
        assert!(report.missing.is_empty(), "{:?}", report.missing);
        assert!(report.unchecked.is_empty(), "{:?}", report.unchecked);
    }

    #[test]
    fn write_exception_writes_one_line_with_module_and_rva() {
        use windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_RECORD;
        let dir = temp_dir("exc");
        let path = dir.join("e.log");
        let file = File::create(&path).unwrap();
        let mut rec = EXCEPTION_RECORD {
            ExceptionCode: 0xC000_0005u32 as i32,
            ExceptionAddress: local_stamp as *const () as *mut c_void,
            NumberParameters: 2,
            ..Default::default()
        };
        rec.ExceptionInformation[0] = 1;
        rec.ExceptionInformation[1] = 0x10;
        let info = EXCEPTION_POINTERS {
            ExceptionRecord: &mut rec,
            ContextRecord: ptr::null_mut(),
        };
        // SAFETY: `info`は有効なEXCEPTION_RECORDを指す。
        unsafe { write_exception(&file, &info) };
        // nullの情報は何も書かず例外を出さない。
        // SAFETY: nullは許される入力。
        unsafe { write_exception(&file, ptr::null()) };
        let text = std::fs::read_to_string(&path).unwrap();
        let me = std::env::current_exe().unwrap();
        let want = me.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            text.starts_with("未処理の例外: コード 0xC0000005（アクセス違反）アドレス 0x")
                && text.contains(&format!(" = {want}+0x"))
                && text.ends_with(" / 書き 0x00000010\n")
                && text.lines().count() == 1,
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    const CHILD_ENV: &str = "HIGANR_TEST_EXCEPTION_LOG";

    // 親の検査（下）が別プロセスとして起動する。単独で走らせても何もしない。
    #[test]
    #[ignore = "親の検査が別プロセスで起こす（落ちるため）"]
    fn exception_filter_child() {
        use windows_sys::Win32::System::Diagnostics::Debug::{
            EXCEPTION_EXECUTE_HANDLER, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode,
        };
        let Some(path) = std::env::var_os(CHILD_ENV) else {
            return;
        };
        // SAFETY: 自分のプロセスのエラー表示の設定を変えるだけ（検査が落ちたときの報告のウィンドウを出さない）。
        unsafe { SetErrorMode(SEM_NOGPFAULTERRORBOX | SEM_FAILCRITICALERRORS) };
        install_exception_filter(EXCEPTION_EXECUTE_HANDLER);
        // "-" はファイルを渡さない場合（標準エラーに書かれるはず）。
        if path != "-" {
            let file = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(path)
                .unwrap();
            attach_exception_file(file);
        }
        // SAFETY: わざと先頭の64 KBの中（必ず未割り当て）へ書いて未処理のアクセス違反を起こす。
        unsafe { (0x10 as *mut u32).write_volatile(1) };
    }

    #[test]
    fn the_exception_filter_logs_a_real_access_violation() {
        let dir = temp_dir("av");
        let log = dir.join("crash.log");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "real::tests::exception_filter_child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, &log)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0xC000_0005u32 as i32),
            "子はアクセス違反で終わるはず: {:?} {}",
            out.status,
            String::from_utf8_lossy(&out.stdout)
        );
        let text = std::fs::read_to_string(&log).expect("フィルターがログを書いたはず");
        let me = std::env::current_exe().unwrap();
        let want = me.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            text.contains("0xC0000005（アクセス違反）")
                && text.contains(&format!(" = {want}+0x"))
                && text.contains(" / 書き 0x00000010"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_a_log_file_the_filter_writes_to_the_screen_only() {
        let dir = temp_dir("av_screen");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .current_dir(&dir)
            .args([
                "--exact",
                "real::tests::exception_filter_child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, "-")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0xC000_0005u32 as i32));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("未処理の例外: コード 0xC0000005（アクセス違反）")
                && err.contains(" / 書き 0x00000010"),
            "{err}"
        );
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "ファイルを作った"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
