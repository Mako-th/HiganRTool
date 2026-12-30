//! フルスクリーンの起動時にデバイスが失われるとゲームが落ちるのを防ぐ。
//!
//! 花映塚は起動直後にリフレッシュレートを計測する（`0x42F1A0`）。
//! 計測はPresentが失敗するとResetの戻り値を見ずに次のBeginSceneへ進むのでデバイスが失われているとsystemのd3d8.dllの中でNULLを読んで落ちる。
//! そこでBeginSceneを呼ぶ所の14バイトを差し替え、先にTestCooperativeLevelでデバイスの状態を聞く。
//! - 正常: 元のとおりBeginSceneを呼ぶ
//! - 失われている: BeginSceneを呼ばずに計測の終わりの判定（`0x42F2A8`）へ抜ける。サンプルが足りないときの扱いはゲームに任せる
//!
//! 書くのはDllMainの中（`win::on_process_attach`）。
//! ローダーは`CREATE_SUSPENDED`で作ったゲームに`LoadLibraryW`を呼ばせてから主スレッドを動かすのでこのときはまだ誰も14バイトを実行していない。
//! ローダーロックの下なのでiniは読まない。
//! 14バイトが1つでも期待と違えば何も書かない。アドレスと期待するバイト列は`th09_addr.rs`の「起動の計測の守り」にある。
//! 差し替えた入口が走るのは計測の間（起動の約1秒）だけ。

#[cfg(not(target_arch = "x86"))]
compile_error!(
    "calib_guard_win.rs は 32 ビット（i686）専用（ゲームのアドレスと cdecl / stdcall の呼びを前提にしている）"
);

use core::sync::atomic::{AtomicBool, Ordering};
use std::panic::{AssertUnwindSafe, catch_unwind};

use higanr_core::patch;

use crate::hook_win::RealHook;
use crate::sites::SiteDef;
use crate::startup_patch::{self, CodeMem};
use crate::th09_addr::{
    CALIB_ABORT_TARGET, CALIB_GUARD_LEN, CALIB_GUARD_SITES, D3D8_BEGINSCENE_SLOT,
    D3D8_TESTCOOP_SLOT,
};
use crate::win::read_u32;

/// デバイス（IDirect3DDevice8）のCOMメソッド（TestCooperativeLevel / BeginScene）はstdcallで引数はthisだけ。
type DeviceFn = unsafe extern "system" fn(u32) -> i32;

/// 打ち切りの行を出したかどうか。本ログに出すのは1回だけにする。
static LOGGED: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    /// 検査用。この検査のスレッドが出した行。本ログの待ち行列は全部の検査で共有するので行の中身はここで見る。
    static TEST_LINES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}
/// 検査用。`[0x4B3108]`の代わりの置き場のアドレス。
#[cfg(test)]
static TEST_CELL: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

fn log(line: String) {
    let line = format!("起動の計測: {line}");
    #[cfg(test)]
    TEST_LINES.with(|l| l.borrow_mut().push(line.clone()));
    #[cfg(not(test))]
    crate::main_log::push(line);
}

fn log_detail(line: String) {
    let line = format!("起動の計測: {line}");
    #[cfg(test)]
    TEST_LINES.with(|l| l.borrow_mut().push(line.clone()));
    #[cfg(not(test))]
    crate::main_log::push_detail(line);
}

/// デバイスへのポインタの置き場のアドレス（製品では`[0x4B3108]`）。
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

/// 計測がBeginSceneを呼ぶ所を自前の入口へ差し替える。DllMainから呼ぶ（ローダーロックの下）。
/// 失敗してもDLLの読み込みは止めない。計測がゲームのままになるだけ。
pub fn install() {
    let site = CALIB_GUARD_SITES[0];
    let r = catch_unwind(AssertUnwindSafe(|| {
        // ほかのスレッドを止めずに書くので主スレッドが計測に入る前でなければ書けない。デバイスがもうあれば動いているゲームへの注入なので書かない。
        let mut env = RealHook::new();
        startup_patch::require_no_device(&mut env, device_cell())?;
        install_at(&mut env, &site, entry_address())
    }));
    match startup_patch::report(r, "計測は今のまま") {
        (true, line) => log_detail(line),
        (false, line) => log(line),
    }
}

fn entry_address() -> u32 {
    calib_guard_entry as *const () as usize as u32
}

/// 書く14バイト: `call entry` / `test eax,eax` / `jnz abort` / `nop`。
/// rel32は次の命令からの相対なので`call`は`at + 5`、`jnz`は`at + 13`から数える。
fn guard_patch_to(at: u32, entry: u32, abort: u32) -> [u8; CALIB_GUARD_LEN] {
    let c = patch::call_rel32(at, entry);
    let rel = abort.wrapping_sub(at.wrapping_add(13)).to_le_bytes();
    [
        c[0], c[1], c[2], c[3], c[4], 0x85, 0xC0, 0x0F, 0x85, rel[0], rel[1], rel[2], rel[3], 0x90,
    ]
}

/// `site`の14バイトを照合し、全部合ったときだけ書く。書かなかったときは理由を`Err`で返す。
fn install_at(
    env: &mut dyn CodeMem,
    site: &SiteDef,
    entry: u32,
) -> Result<String, startup_patch::Fail> {
    let new = guard_patch_to(site.addr, entry, CALIB_ABORT_TARGET);
    let done = startup_patch::replace(env, site, site.addr, &new, startup_patch::OTHER_TOOL)?;
    Ok(format!(
        "{:#010X} の BeginScene の呼びを入口 {entry:#010X} への call に差し替えました（{}）",
        site.addr,
        startup_patch::done_text(&done)
    ))
}

/// 計測を打ち切る理由。
enum Lost {
    NoDevice,
    /// TestCooperativeLevelが返した失敗の値（`0x88760868` = DEVICELOST、`0x88760869` = DEVICENOTRESETなど）。
    Hr(i32),
}

/// 打ち切った理由を本ログに1回だけ出す。
/// ゲームの主スレッドで走り、ヒープの確保とキューのロックをする。計測の終わりの1回だけなので許す（ウィンドウの作成の失敗の行も同じ）。
/// パニックはここで受け、入口の戻り値を変えない。
fn note_lost(why: &Lost) {
    if LOGGED.swap(true, Ordering::Relaxed) {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        match why {
        Lost::NoDevice => log(
            "打ち切り: デバイスのポインタ（またはその vtable・メソッド）が 0。BeginScene を呼ばずに計測の終わりの判定へ進みます。".to_string(),
        ),
        Lost::Hr(hr) => log(format!(
            "打ち切り: デバイスが失われています（TestCooperativeLevel = {:#010X}）。BeginScene を呼ばずに計測の終わりの判定へ進みます。",
            *hr as u32
        )),
    }
    }));
}

/// 差し替えた`call`の入口（cdeclで引数なし）。
/// 戻り値: 0 = BeginSceneを呼んだ。ゲームはそのままEndSceneへ進む / 1 = 呼んでいない。計測の終わりの判定へ抜ける
/// 抜けた先はesi（取れたサンプルの数）を読む。cdeclの約束でebx・esi・edi・ebpは変わらないのでそのまま渡せる。
/// パニックしうるのはログだけで、`note_lost`が受ける。
extern "C" fn calib_guard_entry() -> u32 {
    // SAFETY: 置き場は`[0x4B3108]`（.data。読み取り可能）。値はゲームがデバイスを作った後はデバイスのアドレス。作る前と失敗の後は0。
    let dev = unsafe { read_u32(device_cell()) };
    if dev == 0 {
        note_lost(&Lost::NoDevice);
        return 1;
    }
    // SAFETY: 0でない値はゲーム自身がBeginSceneの呼びに使うデバイス。COMオブジェクトの先頭4バイトはvtableのアドレス。
    let vtbl = unsafe { read_u32(dev) };
    if vtbl == 0 {
        note_lost(&Lost::NoDevice);
        return 1;
    }
    // SAFETY: 生きたデバイスのvtableの中のスロット（TestCooperativeLevel `0x0C`・BeginScene `0x88`）。
    let (tcl, begin) = unsafe {
        (
            read_u32(vtbl.wrapping_add(D3D8_TESTCOOP_SLOT)),
            read_u32(vtbl.wrapping_add(D3D8_BEGINSCENE_SLOT)),
        )
    };
    if tcl == 0 || begin == 0 {
        note_lost(&Lost::NoDevice);
        return 1;
    }
    // SAFETY: `tcl`は0でないTestCooperativeLevel（ゲームのメインループ`0x0042E69A`が同じ呼びをする）。stdcall・引数はthisだけ。
    let hr = unsafe { core::mem::transmute::<usize, DeviceFn>(tcl as usize)(dev) };
    // 正の値も成功なので打ち切らない。計測がPresentの戻り値を見る`0x42F21F jge`と同じ。
    if hr < 0 {
        note_lost(&Lost::Hr(hr));
        return 1;
    }
    // SAFETY: `begin`は0でないBeginScene（元の呼び`0x0042F1E1`と同じ）。戻り値はゲームも読まない。
    unsafe { core::mem::transmute::<usize, DeviceFn>(begin as usize)(dev) };
    0
}

#[cfg(test)]
mod tests {
    //! 組み上がりの検査（花映塚は使わない）。
    //! 偽のCOM（vtableを持つ静的な偽のデバイス）に入口を向け、書き換えた機械語を実際に呼んで抜け先・esi・スタックまで見る。
    use super::*;
    use crate::stub::testkit::{AFTER, REAL_HOOK_TESTS, call_with_regs, load};
    use crate::test_code::fake_d3d::{BAD_ARGS, N_TCL, assert_callee_saved, note_this};
    use crate::test_code::{Page, fake_d3d, hook_holding, refuses_every_changed_byte};
    use core::sync::atomic::AtomicU32;

    const DEVICELOST: i32 = 0x8876_0868_u32 as i32;
    const DEVICENOTRESET: i32 = 0x8876_0869_u32 as i32;

    static N_BEGIN: AtomicU32 = AtomicU32::new(0);

    extern "system" fn fake_begin(this: u32) -> i32 {
        N_BEGIN.fetch_add(1, Ordering::SeqCst);
        note_this(this);
        0
    }

    /// 偽のデバイスを用意する（呼び出しの数・直前の行・一度だけのフラグも戻す）。
    fn setup(hr: i32, device: bool) {
        let begin = (D3D8_BEGINSCENE_SLOT, fake_begin as *const () as usize);
        TEST_CELL.store(fake_d3d::setup(hr, device, &[begin]), Ordering::SeqCst);
        N_BEGIN.store(0, Ordering::SeqCst);
        LOGGED.store(false, Ordering::SeqCst);
        TEST_LINES.with(|l| l.borrow_mut().clear());
    }

    fn lines() -> Vec<String> {
        TEST_LINES.with(|l| l.borrow().clone())
    }

    /// ebx / esi / edi / ebp / espが変わらないことも見る。
    #[test]
    fn entry_calls_begin_scene_only_when_the_device_is_ok() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entry_address();
        // (名前, TestCooperativeLevelの戻り, デバイスはあるか, 戻り値, TCLの回数, BeginSceneの回数)
        let cases = [
            ("正常", 0, true, 0u32, 1u32, 1u32),
            ("成功の正の値", 1, true, 0, 1, 1),
            ("DEVICELOST", DEVICELOST, true, 1, 1, 0),
            ("DEVICENOTRESET", DEVICENOTRESET, true, 1, 1, 0),
            ("デバイスが 0", 0, false, 1, 0, 0),
        ];
        for (label, hr, device, ret, tcl, begin) in cases {
            setup(hr, device);
            call_with_regs(entry);
            assert_eq!(load(&AFTER)[0], ret, "{label}: 戻り値");
            assert_eq!(N_TCL.load(Ordering::SeqCst), tcl, "{label}: TCL の回数");
            assert_eq!(
                N_BEGIN.load(Ordering::SeqCst),
                begin,
                "{label}: BeginScene の回数"
            );
            assert_eq!(BAD_ARGS.load(Ordering::SeqCst), 0, "{label}: this が違う");
            assert_callee_saved(label);
        }
    }

    #[test]
    fn lost_device_logs_one_line_with_the_hresult() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entry_address();
        setup(0, true);
        call_with_regs(entry);
        assert!(lines().is_empty(), "正常なのに行が出た: {:?}", lines());
        setup(DEVICELOST, true);
        call_with_regs(entry);
        call_with_regs(entry);
        let l = lines();
        assert_eq!(l.len(), 1, "{l:?}");
        assert!(l[0].contains("0x88760868"), "{l:?}");
        setup(0, false);
        call_with_regs(entry);
        let l = lines();
        assert_eq!(l.len(), 1, "{l:?}");
        assert!(l[0].contains("が 0"), "{l:?}");
    }

    #[test]
    fn patch_bytes_encode_the_call_and_the_jump() {
        let at = CALIB_GUARD_SITES[0].addr;
        let entry = 0x1234_5678;
        let p = guard_patch_to(at, entry, CALIB_ABORT_TARGET);
        assert_eq!(p.len(), 14);
        let call: [u8; 5] = p[..5].try_into().unwrap();
        assert_eq!(patch::call_target(at, &call), Some(entry), "call の飛び先");
        assert_eq!(&p[5..9], &[0x85, 0xC0, 0x0F, 0x85], "test eax,eax / jnz");
        let rel = i32::from_le_bytes(p[9..13].try_into().unwrap());
        let jnz_end = at + 13;
        assert_eq!(
            jnz_end.wrapping_add(rel as u32),
            CALIB_ABORT_TARGET,
            "jnz の飛び先"
        );
        assert_eq!(rel, 0xC2, "ノートの計算 0x42F2A8 - 0x42F1E6");
        assert_eq!(p[13], 0x90);
        assert_eq!(at + 14, 0x0042_F1E7, "次の命令");
    }

    #[test]
    fn install_writes_only_when_all_14_bytes_match() {
        let site = CALIB_GUARD_SITES[0];
        let entry = 0x1000_2000;
        refuses_every_changed_byte(&site, |f| install_at(f, &site, entry));
        let mut f = hook_holding(&site);
        let msg = install_at(&mut f, &site, entry).expect("全部合えば書く");
        assert!(msg.contains("差し替えました"), "{msg}");
        assert_eq!(f.writes, 1);
        assert_eq!(f.written_at, Some(site.addr));
        assert_eq!(
            f.mem[..CALIB_GUARD_LEN],
            guard_patch_to(site.addr, entry, CALIB_ABORT_TARGET)
        );
        let mut nowhere = hook_holding(&site);
        nowhere.mem_base = 0x10;
        assert!(install_at(&mut nowhere, &site, entry).is_err());
        assert_eq!(nowhere.writes, 0);
        let mut failing = hook_holding(&site);
        failing.write_fail = Some(5);
        assert!(install_at(&mut failing, &site, entry).is_err());
    }

    /// ゲームの`0x42F1D9`の前後の形（esi = サンプルの数）を真似る。
    #[test]
    fn patched_code_falls_through_or_jumps_and_keeps_esi() {
        const ESI: u32 = 0xE5E5_E5E5;
        const FALL: u32 = 100;
        const ABORT: u32 = 200;
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let page = Page::new();
        let at_off = 6usize; // push esi (1) + mov esi, imm32 (5)
        let at = page.addr() + at_off as u32;
        let abort_off = at_off + CALIB_GUARD_LEN + 5 + 2;
        let mut code: Vec<u8> = vec![0x56, 0xBE];
        code.extend_from_slice(&ESI.to_le_bytes());
        code.extend_from_slice(&guard_patch_to(
            at,
            entry_address(),
            page.addr() + abort_off as u32,
        ));
        code.push(0xB8); // mov eax, FALL
        code.extend_from_slice(&FALL.to_le_bytes());
        code.extend_from_slice(&[0xEB, 0x05]); // jmp done（抜け先のmov eaxを飛ばす）
        assert_eq!(code.len(), abort_off);
        code.push(0xB8); // abort: mov eax, ABORT
        code.extend_from_slice(&ABORT.to_le_bytes());
        code.extend_from_slice(&[0x81, 0xF6]); // done: xor esi, ESI（壊れていなければ0）
        code.extend_from_slice(&ESI.to_le_bytes());
        code.extend_from_slice(&[0x09, 0xF0, 0x5E, 0xC3]); // or eax, esi / pop esi / ret
        page.put(0, &code);
        let run = || {
            // SAFETY: 上で書いた機械語（cdeclの引数なし関数と同じ形で、戻り値はeax）。esiは入口で保存して出口で戻す。
            let f: extern "C" fn() -> u32 = unsafe { core::mem::transmute(page.ptr()) };
            f()
        };
        setup(0, true);
        assert_eq!(run(), FALL, "正常: 次の命令へ落ちて esi が保たれる");
        assert_eq!(N_BEGIN.load(Ordering::SeqCst), 1);
        setup(DEVICELOST, true);
        assert_eq!(run(), ABORT, "失われている: 抜け先へ飛んで esi が保たれる");
        assert_eq!(N_BEGIN.load(Ordering::SeqCst), 0);
        setup(0, false);
        assert_eq!(run(), ABORT, "デバイスが 0: 抜け先へ");
    }
}
