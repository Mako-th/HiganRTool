//! デバイスが失われている間ゲームのメインループを10 msずつ寝させる。
//!
//! フルスクリーンで前面を失うとD3D8のデバイスが失われる。その間ゲームはウィンドウのメッセージがなければTestCooperativeLevelを呼んですぐループの先頭へ戻り、論理コア1つを使い続ける。
//! そこでメインループのTestCooperativeLevelの呼び出し（`0x42E692`からの11バイト）を自前の入口への`call`に差し替える。
//! 入口は同じ呼び出しをし、失敗なら10 ms寝てから同じ値を返す。デバイスが正常なときの動きは元と同じ。
//!
//! 書くのは`DllMain`の中（`win::on_process_attach`）。ゲームの主スレッドがまだメインループに来ていないのでほかのスレッドを止めずに書ける。
//! 11バイトのうち1バイトでも期待と違えば何も書かない。iniは読まない。
//! アドレスと期待バイト列は`th09_addr.rs`の`LOST_SLEEP_SITES`。

#[cfg(not(target_arch = "x86"))]
compile_error!(
    "lost_sleep_win.rs は 32 ビット（i686）専用（ゲームのアドレスと cdecl / stdcall の呼びを前提にしている）"
);

use core::sync::atomic::{AtomicBool, Ordering};
use std::panic::{AssertUnwindSafe, catch_unwind};

use higanr_core::patch;

use crate::hook_win::RealHook;
use crate::sites::SiteDef;
use crate::startup_patch::{self, CodeMem};
use crate::th09_addr::{D3D8_TESTCOOP_SLOT, LOST_SLEEP_LEN, LOST_SLEEP_SITES};
use crate::win::read_u32;

/// デバイスが失われている間に1回寝る長さ（ms）。
pub const LOST_SLEEP_MS: u32 = 10;
/// D3DERR_DEVICELOST。デバイスのポインタが0のときに返す。ゲームは失敗とみなしてループの先頭へ戻る。
const DEVICELOST: i32 = 0x8876_0868_u32 as i32;

type DeviceFn = unsafe extern "system" fn(u32) -> i32;

/// デバイスが失われたことを本ログに書いたかどうか。書くのは1回の起動に1行だけ。
static LOGGED: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    static TEST_LINES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}
#[cfg(test)]
static TEST_CELL: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
#[cfg(test)]
static TEST_SLEPT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

fn log(line: String) {
    let line = format!("デバイスの喪失: {line}");
    #[cfg(test)]
    TEST_LINES.with(|l| l.borrow_mut().push(line.clone()));
    #[cfg(not(test))]
    crate::main_log::push(line);
}

fn log_detail(line: String) {
    let line = format!("デバイスの喪失: {line}");
    #[cfg(test)]
    TEST_LINES.with(|l| l.borrow_mut().push(line.clone()));
    #[cfg(not(test))]
    crate::main_log::push_detail(line);
}

fn device_cell() -> u32 {
    #[cfg(test)]
    {
        TEST_CELL.load(Ordering::SeqCst)
    }
    #[cfg(not(test))]
    {
        crate::th09_addr::D3D8_DEVICE_PTR
    }
}

fn sleep_lost() {
    #[cfg(test)]
    TEST_SLEPT.fetch_add(1, Ordering::SeqCst);
    #[cfg(not(test))]
    // SAFETY: 引数はmsの長さだけ。ゲームの主スレッドがデバイスの戻りを待つ間に寝る。
    unsafe {
        windows_sys::Win32::System::Threading::Sleep(LOST_SLEEP_MS)
    };
}

/// メインループのTestCooperativeLevelの呼び出しを自前の入口へ向ける。`DllMain`から呼ぶ（ローダーロックの下）。失敗してもDLLの読み込みは止めない。
pub fn install() {
    let site = LOST_SLEEP_SITES[0];
    let r = catch_unwind(AssertUnwindSafe(|| {
        // ほかのスレッドを止めずに11バイトを書く。デバイスがもうあれば主スレッドがメインループに来ているかもしれないので書かない。
        let mut env = RealHook::new();
        startup_patch::require_no_device(&mut env, device_cell())?;
        install_at(&mut env, &site, entry_address())
    }));
    match startup_patch::report(r, "失われている間もゲームは寝ずに回る") {
        (true, line) => log_detail(line),
        (false, line) => log(line),
    }
}

fn entry_address() -> u32 {
    lost_sleep_entry as *const () as usize as u32
}

/// 書く11バイト。`call entry`（5バイト）と`nop`6つ。
fn patch_to(at: u32, entry: u32) -> [u8; LOST_SLEEP_LEN] {
    let c = patch::call_rel32(at, entry);
    [
        c[0], c[1], c[2], c[3], c[4], 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
    ]
}

fn install_at(
    env: &mut dyn CodeMem,
    site: &SiteDef,
    entry: u32,
) -> Result<String, startup_patch::Fail> {
    let new = patch_to(site.addr, entry);
    let done = startup_patch::replace(env, site, site.addr, &new, startup_patch::OTHER_TOOL)?;
    Ok(format!(
        "{:#010X} の TestCooperativeLevel の呼びを入口 {entry:#010X} への call に差し替えました（{}）",
        site.addr,
        startup_patch::done_text(&done)
    ))
}

/// デバイスが失われたことを1回だけ本ログに書く。パニックは外へ出さない。
/// 呼ぶのはゲームの主スレッドだが、デバイスが失われている間はフレームが進まないので遅れの心配はない。
fn note_lost(hr: i32) {
    if LOGGED.swap(true, Ordering::Relaxed) {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        log_detail(format!(
            "TestCooperativeLevel = {:#010X}。戻るまで {LOST_SLEEP_MS} ms ずつ寝ます（この行は 1 起動に 1 回）",
            hr as u32
        ))
    }));
}

/// 差し替えた`call`の飛び先（cdecl・引数なし）。TestCooperativeLevelの戻り値をそのまま返す。ゲームは`0x42E69D test %eax,%eax`から続ける。
/// ebx・esi・edi・ebpはcdeclの決まりで保たれる。ecx・edxは変わってもよい。ゲームは`0x42E69D`以降で代入し直してから読む。
extern "C" fn lost_sleep_entry() -> i32 {
    // SAFETY: 置き場は`[0x4B3108]`（.data。読み取り可能）。メインループではゲームがデバイスを作った後。
    let dev = unsafe { read_u32(device_cell()) };
    let vtbl = if dev == 0 {
        0
    } else {
        // SAFETY: 0でない値はゲーム自身がTestCooperativeLevelの呼び出しに使うデバイス。先頭4バイトはvtableのアドレス。
        unsafe { read_u32(dev) }
    };
    let tcl = if vtbl == 0 {
        0
    } else {
        // SAFETY: 生きたデバイスのvtableの中のスロット（`+0x0C`）。
        unsafe { read_u32(vtbl.wrapping_add(D3D8_TESTCOOP_SLOT)) }
    };
    if tcl == 0 {
        sleep_lost();
        return DEVICELOST;
    }
    // SAFETY: `tcl`は0でないTestCooperativeLevel（元の呼び出し`0x0042E69A`と同じ）。stdcall・引数はthisだけ。
    let hr = unsafe { core::mem::transmute::<usize, DeviceFn>(tcl as usize)(dev) };
    if hr < 0 {
        note_lost(hr);
        sleep_lost();
    }
    hr
}

#[cfg(test)]
mod tests {
    //! 花映塚は使わない。偽のデバイスに入口を向け、書き換えた機械語を実際に呼ぶ。
    use super::*;
    use crate::stub::testkit::{AFTER, REAL_HOOK_TESTS, call_with_regs, load};
    use crate::test_code::fake_d3d::{BAD_ARGS, N_TCL, assert_callee_saved};
    use crate::test_code::{Page, fake_d3d, hook_holding, refuses_every_changed_byte};

    const DEVICENOTRESET: i32 = 0x8876_0869_u32 as i32;

    fn setup(hr: i32, device: bool) {
        TEST_CELL.store(fake_d3d::setup(hr, device, &[]), Ordering::SeqCst);
        TEST_SLEPT.store(0, Ordering::SeqCst);
        LOGGED.store(false, Ordering::SeqCst);
        TEST_LINES.with(|l| l.borrow_mut().clear());
    }

    fn lines() -> Vec<String> {
        TEST_LINES.with(|l| l.borrow().clone())
    }

    /// ebx / esi / edi / ebp / espが変わらないことも見る。
    #[test]
    fn entry_sleeps_only_when_the_device_is_lost_and_passes_the_hresult() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entry_address();
        // (名前, TestCooperativeLevelの戻り, デバイスはあるか, 戻り値, TCLの回数, 寝た回数)
        let cases = [
            ("正常", 0, true, 0i32, 1u32, 0u32),
            ("成功の正の値", 1, true, 1, 1, 0),
            ("DEVICELOST", DEVICELOST, true, DEVICELOST, 1, 1),
            ("DEVICENOTRESET", DEVICENOTRESET, true, DEVICENOTRESET, 1, 1),
            ("デバイスが 0", 0, false, DEVICELOST, 0, 1),
        ];
        for (label, hr, device, ret, tcl, slept) in cases {
            setup(hr, device);
            call_with_regs(entry);
            let a = load(&AFTER);
            assert_eq!(a[0] as i32, ret, "{label}: 戻り値");
            assert_eq!(N_TCL.load(Ordering::SeqCst), tcl, "{label}: TCL の回数");
            assert_eq!(
                TEST_SLEPT.load(Ordering::SeqCst),
                slept,
                "{label}: 寝た回数"
            );
            assert_eq!(BAD_ARGS.load(Ordering::SeqCst), 0, "{label}: this が違う");
            assert_callee_saved(label);
        }
    }

    #[test]
    fn lost_device_logs_one_line() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entry_address();
        setup(0, true);
        call_with_regs(entry);
        assert!(lines().is_empty(), "{:?}", lines());
        setup(DEVICELOST, true);
        call_with_regs(entry);
        call_with_regs(entry);
        let l = lines();
        assert_eq!(l.len(), 1, "{l:?}");
        assert!(l[0].contains("0x88760868"), "{l:?}");
        assert_eq!(TEST_SLEPT.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn patch_bytes_are_one_call_and_six_nops() {
        let at = LOST_SLEEP_SITES[0].addr;
        let entry = 0x1234_5678;
        let p = patch_to(at, entry);
        let call: [u8; 5] = p[..5].try_into().unwrap();
        assert_eq!(patch::call_target(at, &call), Some(entry));
        assert_eq!(&p[5..], &[0x90; 6]);
        assert_eq!(
            at + LOST_SLEEP_LEN as u32,
            0x0042_E69D,
            "次の命令は test eax,eax"
        );
    }

    #[test]
    fn install_writes_only_when_all_11_bytes_match() {
        let site = LOST_SLEEP_SITES[0];
        let entry = 0x1000_2000;
        refuses_every_changed_byte(&site, |f| install_at(f, &site, entry));
        let mut f = hook_holding(&site);
        let msg = install_at(&mut f, &site, entry).expect("全部合えば書く");
        assert!(msg.contains("差し替えました"), "{msg}");
        assert_eq!(f.writes, 1);
        assert_eq!(f.mem[..LOST_SLEEP_LEN], patch_to(site.addr, entry));
        let mut failing = hook_holding(&site);
        failing.write_fail = Some(5);
        assert!(install_at(&mut failing, &site, entry).is_err());
    }

    #[test]
    fn patched_code_hands_the_hresult_to_the_next_test() {
        const ESI: u32 = 0xE5E5_E5E5;
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let page = Page::new();
        let base = page.addr();
        let at = base + 6;
        let mut code: Vec<u8> = vec![0x56, 0xBE];
        code.extend_from_slice(&ESI.to_le_bytes());
        code.extend_from_slice(&patch_to(at, entry_address()));
        code.extend_from_slice(&[0x81, 0xFE]); // cmp esi, ESI
        code.extend_from_slice(&ESI.to_le_bytes());
        code.extend_from_slice(&[0x74, 0x05]); // je ok
        code.push(0xB8); // mov eax, 0xBAD
        code.extend_from_slice(&0xBADu32.to_le_bytes());
        code.extend_from_slice(&[0x5E, 0xC3]); // ok: pop esi / ret
        page.put(0, &code);
        let run = || {
            // SAFETY: 上で書いた機械語（cdeclの引数なし関数の形。戻り値はeax）。
            let f: extern "C" fn() -> i32 = unsafe { core::mem::transmute(page.ptr()) };
            f()
        };
        setup(0, true);
        assert_eq!(run(), 0);
        setup(DEVICELOST, true);
        assert_eq!(run(), DEVICELOST);
        assert_eq!(TEST_SLEPT.load(Ordering::SeqCst), 1);
    }
}
