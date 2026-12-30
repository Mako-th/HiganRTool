//! フルスクリーンで垂直同期を取るかどうかをiniの`[pacing] vsync`で決める。
//! ゲームは「垂直同期を取らない」の設定を次の2か所で関数`0x42ED50`から読む。この`call`を自前の入口へ向け、iniから決めた答え（`Vsync::vsync_off`）を返す:
//! - `0x42FB4D`: 起動時の設定の読み込み
//! - `0x42F2AD`: 起動時の計測の終わりの判定
//!
//! 設定そのもの（`[0x4B3550]`）には書かない。ゲームが`th09.cfg`に書き出す値はcustom.exeで選んだまま変わらない。
//! アドレスと期待バイト列は`th09_addr.rs`の「フルスクリーンの垂直同期」にある。2か所のどちらかが違えば1バイトも書かない。
//!
//! 呼ばれる順:
//! 1. `install`: DllMainの中で`call`を書き換える（`win::on_process_attach`）。主スレッドはまだ設定の読み込みに来ていない
//! 2. `vsync_answer_entry`: 起動の途中で主スレッドが`0x42FB4D`から最初に呼ぶ。iniはこのとき1回だけ読む。DllMainの中はローダーロックの下なので読まない

#[cfg(not(target_arch = "x86"))]
compile_error!(
    "vsync_answer_win.rs は 32 ビット（i686）専用（ゲームのアドレスと cdecl の呼びを前提にしている）"
);

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use higanr_core::pacing::{self as pace, Vsync};
use higanr_core::patch;
use windows_sys::Win32::Foundation::HMODULE;

use crate::hook_win::RealHook;
use crate::script_win::RealScriptHost;
use crate::session::ScriptHost;
use crate::sites::SiteDef;
use crate::startup_patch::{self, CodeMem, Fail};
use crate::th09_addr::{
    D3D8_DEVICE_PTR, VSYNC_ANSWER_CALL_AT, VSYNC_ANSWER_SITES, VSYNC_FLAG_FN, VSYNC_OFF_BIT,
};

static MODULE: AtomicUsize = AtomicUsize::new(0);
/// iniの`[pacing] vsync`。入口が最初に呼ばれたときに1回だけ読む。
static SETTING: OnceLock<Vsync> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_LINES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    static TEST_SETTING: std::cell::Cell<Option<Vsync>> = const { std::cell::Cell::new(None) };
}
#[cfg(test)]
static TEST_WORD: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

fn emit(line: String, detail_only: bool) {
    let line = format!("垂直同期: {line}");
    #[cfg(test)]
    {
        let _ = detail_only;
        TEST_LINES.with(|l| l.borrow_mut().push(line));
    }
    #[cfg(not(test))]
    if detail_only {
        crate::main_log::push_detail(line);
    } else {
        crate::main_log::push(line);
    }
}

/// 2か所の`call 0x42ed50`を自前の入口へ向ける。**DllMainから呼ぶ**。失敗してもDLLの読み込みは続け、custom.exeの設定のまま動かす。
pub fn install(module: HMODULE) {
    MODULE.store(module as usize, Ordering::Relaxed);
    let r = catch_unwind(AssertUnwindSafe(|| {
        // ほかのスレッドを止めずに書くので主スレッドがここを走る前でなければ書かない。デバイスがまだないことで見分ける。
        // `0x42F2AD`は起動時だけでなくデバイスを作り直すたびに走る。
        let mut env = RealHook::new();
        startup_patch::require_no_device(&mut env, D3D8_DEVICE_PTR)?;
        install_at(&mut env, VSYNC_ANSWER_SITES, entry_address())
    }));
    let kept = "[pacing] vsync は効かず custom.exe の設定のまま";
    let (ok, line) = startup_patch::report(r, kept);
    emit(line, ok);
}

fn entry_address() -> u32 {
    vsync_answer_entry as *const () as usize as u32
}

/// 全部の行を照合し、全部合ったときだけ各行の`call`の5バイトを書く。書いた後に読み直して検証する。
fn install_at(
    env: &mut dyn CodeMem,
    sites: &[SiteDef],
    entry: u32,
) -> Result<String, startup_patch::Fail> {
    for s in sites {
        startup_patch::verify_site(env, s, startup_patch::OTHER_TOOL)?;
    }
    let mut done_all = true;
    for (i, &at) in VSYNC_ANSWER_CALL_AT[..sites.len()].iter().enumerate() {
        let failed = match startup_patch::write_checked(env, at, &patch::call_rel32(at, entry)) {
            Ok(done) => {
                done_all &= done.protect_restored && done.flushed;
                None
            }
            Err(why) => Some(why),
        };
        if let Some(why) = failed {
            // 片方だけ書き換わった状態を残さないよう前の行を元のバイト列に戻す。
            let mut undone = true;
            for (p, &pat) in sites[..i].iter().zip(&VSYNC_ANSWER_CALL_AT) {
                let off = (pat - p.addr) as usize;
                undone &= env.write(pat, &p.expected[off..off + 5]).is_ok();
            }
            let text = |w: &str| format!("{w}（前の行は元に戻しました: {undone}）");
            return Err(match &why {
                Fail::NotWritten(w) if undone => Fail::NotWritten(text(w)),
                Fail::NotWritten(w) | Fail::Unverified(w) => Fail::Unverified(text(w)),
            });
        }
    }
    Ok(format!(
        "{} の call {VSYNC_FLAG_FN:#010X} を入口 {entry:#010X} への call に差し替えました（保護を戻せて命令キャッシュを流せた: {done_all}）",
        VSYNC_ANSWER_CALL_AT[..sites.len()]
            .iter()
            .map(|a| format!("{a:#010X}"))
            .collect::<Vec<_>>()
            .join("・")
    ))
}

fn setting() -> Vsync {
    #[cfg(test)]
    if let Some(f) = TEST_SETTING.with(std::cell::Cell::get) {
        return f;
    }
    *SETTING.get_or_init(load_setting)
}

fn load_setting() -> Vsync {
    let module = MODULE.load(Ordering::Relaxed) as HMODULE;
    let mut host = RealScriptHost::at_startup(module);
    setting_of(host.read_net_ini())
}

/// `read`はiniを読んだ結果。読めないときと値が正しくないときは既定の値で動かして本ログに書く。iniがないときは何も書かない。
fn setting_of(read: Result<Option<String>, String>) -> Vsync {
    let fallback = |why: String| {
        let f = pace::DEFAULT_VSYNC;
        emit(format!("{why}。既定の {} で動かします。", f.name()), false);
        f
    };
    let text = match read {
        Ok(Some(t)) => t,
        Ok(None) => return pace::DEFAULT_VSYNC,
        Err(why) => return fallback(format!("ini 読み込み不能（{why}）")),
    };
    // `text`は読めない行を除いた本文。除いた行のことはペースの側が本ログに書く。
    match higanr_core::ini::parse(&text).map_err(|e| e.to_string()) {
        Ok(ini) => match pace::mode_from_ini(&ini) {
            Ok(c) => c.vsync,
            Err(e) => fallback(e),
        },
        Err(e) => fallback(format!("ini の書き方が違います（{e}）")),
    }
}

fn saved_word_addr() -> u32 {
    #[cfg(test)]
    {
        &TEST_WORD as *const _ as usize as u32
    }
    #[cfg(not(test))]
    {
        crate::th09_addr::VSYNC_OFF_WORD
    }
}

/// 答えを本ログに書いたかどうか。1回の起動で1回だけ書く。custom.exeの設定と同じ答えなら詳細なログにだけ書く。
static LOGGED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn note_answer(f: Vsync, saved: bool, answer: bool) {
    if LOGGED.swap(true, Ordering::Relaxed) {
        return;
    }
    let word = |b: bool| if b { "取らない" } else { "取る" };
    emit(
        format!(
            "[pacing] vsync = {}。custom.exe の保存値は「{}」、ゲームへの答えは「{}」",
            f.name(),
            word(saved),
            word(answer)
        ),
        answer == saved,
    );
}

/// `0x42ED50`の代わりに呼ばれる入口（cdecl、引数なし）。戻り値: 1 = 垂直同期を取らない、0 = 取る
/// 元の関数はecxでSupervisorのthisを受け取る。どちらの呼び出し元でも`0x4B3100`なのでecxは使わずに決まったアドレスを読む。
/// レジスタ: ebx・esi・edi・ebpはcdeclの約束で保たれる。ecxとedxは呼び出し元が後で読まない。FPUには触らない。
/// iniの読み込みとログは最初の1回だけ。パニックしたらcustom.exeの設定のまま答える。
extern "C" fn vsync_answer_entry() -> u32 {
    // SAFETY: `[0x4B3550]`はSupervisorの中の4バイト（.data。読み取り可能）。元の関数も同じワードを読む。
    let word = unsafe { core::ptr::read_volatile(saved_word_addr() as usize as *const u32) };
    let saved = word & VSYNC_OFF_BIT != 0;
    let r = catch_unwind(AssertUnwindSafe(|| {
        let f = setting();
        let answer = f.vsync_off(saved);
        note_answer(f, saved, answer);
        answer
    }));
    u32::from(r.unwrap_or(saved))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hook::WriteDone;
    use crate::stub::testkit::{
        AFTER, PRE_ESP, REAL_HOOK_TESTS, REG_EBP, REG_EBX, REG_EDI, call_with_regs, fake_this_addr,
        load,
    };

    fn lines() -> Vec<String> {
        TEST_LINES.with(|l| l.borrow().clone())
    }

    /// 答えの表はgame=保存値・on=0・off=1。bit 0x20以外を見ない。ebx / esi / edi / ebp / espを変えない。
    #[test]
    fn entry_answers_by_the_setting_and_never_writes_the_saved_word() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entry_address();
        for f in Vsync::ALL {
            for word in [0u32, 0x20, 0x24, 0x04, 0xFFFF_FFDF, u32::MAX] {
                TEST_SETTING.with(|s| s.set(Some(f)));
                TEST_WORD.store(word, Ordering::SeqCst);
                call_with_regs(entry);
                let a = load(&AFTER);
                let want = match f {
                    Vsync::Game => u32::from(word & 0x20 != 0),
                    Vsync::On => 0,
                    Vsync::Off => 1,
                };
                assert_eq!(a[0], want, "{} / {word:#X}", f.name());
                assert_eq!(TEST_WORD.load(Ordering::SeqCst), word, "保存値を書いた");
                assert_eq!(a[3], REG_EBX);
                assert_eq!(a[4], fake_this_addr());
                assert_eq!(a[5], REG_EDI);
                assert_eq!(a[6], REG_EBP);
                assert_eq!(a[7], PRE_ESP.load(Ordering::SeqCst));
            }
        }
        TEST_SETTING.with(|s| s.set(None));
    }

    #[test]
    fn the_answer_is_logged_once() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        LOGGED.store(false, Ordering::SeqCst);
        TEST_LINES.with(|l| l.borrow_mut().clear());
        TEST_SETTING.with(|s| s.set(Some(Vsync::On)));
        TEST_WORD.store(0x24, Ordering::SeqCst);
        call_with_regs(entry_address());
        call_with_regs(entry_address());
        let l = lines();
        assert_eq!(l.len(), 1, "{l:?}");
        assert!(
            l[0].contains("vsync = on")
                && l[0].contains("保存値は「取らない」")
                && l[0].contains("答えは「取る」"),
            "{l:?}"
        );
        TEST_SETTING.with(|s| s.set(None));
    }

    #[test]
    fn a_setting_that_cannot_be_used_says_the_default_it_runs_with() {
        let clear = || TEST_LINES.with(|l| l.borrow_mut().clear());
        clear();
        assert_eq!(setting_of(Ok(None)), pace::DEFAULT_VSYNC);
        let on = "[pacing]\nvsync = on\n".to_string();
        assert_eq!(setting_of(Ok(Some(on))), Vsync::On);
        assert!(lines().is_empty(), "{:?}", lines());
        let want = format!("。既定の {} で動かします。", pace::DEFAULT_VSYNC.name());
        for read in [
            Err("合成の失敗".to_string()),
            Ok(Some("[pacing]\nvsync = 1\n".to_string())),
            Ok(Some("[pacing\n".to_string())),
        ] {
            clear();
            assert_eq!(setting_of(read.clone()), pace::DEFAULT_VSYNC, "{read:?}");
            let l = lines();
            assert_eq!(l.len(), 1, "{l:?}");
            assert!(
                l[0].ends_with(&want) && !l[0].contains("custom.exe"),
                "{l:?}"
            );
        }
    }

    #[test]
    fn install_writes_both_calls_only_when_both_rows_match() {
        struct Mem {
            base: u32,
            mem: Vec<u8>,
            writes: usize,
            fail_at: Option<u32>,
        }
        impl CodeMem for Mem {
            fn read(&mut self, addr: u32, buf: &mut [u8]) -> bool {
                let Some(o) = addr.checked_sub(self.base).map(|o| o as usize) else {
                    return false;
                };
                match self.mem.get(o..o + buf.len()) {
                    Some(s) => {
                        buf.copy_from_slice(s);
                        true
                    }
                    None => false,
                }
            }
            fn write(&mut self, addr: u32, bytes: &[u8]) -> Result<WriteDone, u32> {
                if self.fail_at == Some(addr) {
                    return Err(5);
                }
                let o = (addr - self.base) as usize;
                self.mem[o..o + bytes.len()].copy_from_slice(bytes);
                self.writes += 1;
                Ok(WriteDone {
                    protect_restored: true,
                    flushed: true,
                })
            }
        }
        let lo = VSYNC_ANSWER_SITES.iter().map(|s| s.addr).min().unwrap();
        let hi = VSYNC_ANSWER_SITES
            .iter()
            .map(|s| s.addr + s.expected.len() as u32)
            .max()
            .unwrap();
        let fresh = || {
            let mut f = Mem {
                base: lo,
                mem: vec![0xCC; (hi - lo) as usize],
                writes: 0,
                fail_at: None,
            };
            for s in VSYNC_ANSWER_SITES {
                let o = (s.addr - lo) as usize;
                f.mem[o..o + s.expected.len()].copy_from_slice(s.expected);
            }
            f
        };
        let entry = 0x1000_2000;
        for s in VSYNC_ANSWER_SITES {
            for i in 0..s.expected.len() {
                let mut f = fresh();
                f.mem[(s.addr - lo) as usize + i] ^= 0xFF;
                let before = f.mem.clone();
                assert!(
                    install_at(&mut f, VSYNC_ANSWER_SITES, entry).is_err(),
                    "{} {i}",
                    s.name
                );
                assert_eq!(f.writes, 0, "{} {i}", s.name);
                assert_eq!(f.mem, before);
            }
        }
        let mut f = fresh();
        let before = f.mem.clone();
        let msg = install_at(&mut f, VSYNC_ANSWER_SITES, entry).expect("全部合えば書く");
        assert!(msg.contains("差し替えました"), "{msg}");
        assert_eq!(f.writes, 2);
        let mut changed = Vec::new();
        for (i, (a, b)) in before.iter().zip(f.mem.iter()).enumerate() {
            if a != b {
                changed.push(lo + i as u32);
            }
        }
        for at in VSYNC_ANSWER_CALL_AT {
            let o = (at - lo) as usize;
            let call: [u8; 5] = f.mem[o..o + 5].try_into().unwrap();
            assert_eq!(patch::call_target(at, &call), Some(entry));
        }
        assert!(
            changed.iter().all(|a| VSYNC_ANSWER_CALL_AT
                .iter()
                .any(|c| (*c + 1..*c + 5).contains(a))),
            "call の rel32 の外を書いた: {changed:X?}"
        );
        // 2か所目の書き込みが失敗したら1か所目も元のバイト列に戻す。
        let mut f = fresh();
        f.fail_at = Some(VSYNC_ANSWER_CALL_AT[1]);
        let before = f.mem.clone();
        let e = install_at(&mut f, VSYNC_ANSWER_SITES, entry).unwrap_err();
        assert!(
            matches!(&e, Fail::NotWritten(w) if w.contains("前の行は元に戻しました: true")),
            "{e:?}"
        );
        assert_eq!(f.mem, before);
    }
}
