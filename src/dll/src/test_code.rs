//! 複数のモジュールの検査が使う部品。
//! - `RawCode`・`MapCode`: ゲームのコードの代わりになる`hook::HookEnv`
//! - `hook_holding`・`refuses_every_changed_byte`: 期待バイト列が1バイトでも違えば書かないことを見る
//! - `Page`: 実行できるメモリのページ
//! - `fake_d3d`: 偽のD3D8のデバイス

use crate::hook::tests::FakeHook;
use crate::hook::{HookEnv, ThreadRef, WriteDone};
use crate::sites::SiteDef;
use crate::ticks::CopyRow;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
};

/// 本物のメモリを読み書きする`HookEnv`。
/// `base`から`span`バイトは検査が確保した読み書き実行可能な領域。範囲の外を触ったら検査の誤りとして失敗させる。
pub struct RawCode {
    pub base: u32,
    pub span: u32,
}

impl HookEnv for RawCode {
    fn open_other_threads(&mut self) -> Result<Vec<ThreadRef>, u32> {
        Ok(Vec::new())
    }
    fn suspend(&mut self, _t: ThreadRef) -> bool {
        true
    }
    fn resume(&mut self, _t: ThreadRef) -> bool {
        true
    }
    fn close(&mut self, _t: ThreadRef) {}
    fn eip(&mut self, _t: ThreadRef) -> Option<u32> {
        None
    }
    fn read_code(&mut self, addr: u32, buf: &mut [u8]) -> bool {
        assert!(addr >= self.base && addr + buf.len() as u32 <= self.base + self.span);
        // SAFETY: 範囲は検査が確保した領域の中（上のassert）。
        unsafe {
            core::ptr::copy_nonoverlapping(addr as usize as *const u8, buf.as_mut_ptr(), buf.len())
        };
        true
    }
    fn write_code(&mut self, addr: u32, bytes: &[u8]) -> Result<WriteDone, u32> {
        assert!(addr >= self.base && addr + bytes.len() as u32 <= self.base + self.span);
        // SAFETY: 範囲は検査が確保した読み書き実行可能な領域の中（上のassert）。
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as usize as *mut u8, bytes.len())
        };
        Ok(WriteDone {
            protect_restored: true,
            flushed: true,
        })
    }
    fn set_original_target(&mut self, _target: u32) {}
    fn set_window(&mut self, _addr: u32) {}
    fn set_copy_table(&mut self, _rows: &[CopyRow]) {}
    fn set_render_only_exit(&mut self, _addr: u32) {}
    fn entry_address(&self) -> u32 {
        0
    }
    fn match_entry_address(&self) -> u32 {
        0
    }
    fn set_match_original(&mut self, _target: u32) {}
    fn sleep_ms(&mut self, _ms: u32) {}
    fn now_ms(&self) -> u64 {
        0
    }
    fn counter(&self) -> u32 {
        0
    }
}

/// アドレスごとに1バイトを持つ偽のコード。置いたバイトだけ読み書きできる。書けるのは全部のスレッドを止めている間だけ。
/// 入力の入口の静的変数か開始のフックを触る呼び出しはパニックにする。
pub(crate) struct MapCode {
    pub mem: BTreeMap<u32, u8>,
    pub writes: Vec<(u32, Vec<u8>)>,
    /// このアドレスを含む書き込みを失敗させる。書く前の照合は通り、書き込みだけが失敗する場合を作る。
    pub fail_write_at: Option<u32>,
    /// 書き込みごとの、書いた時点の`setup`の値。静的変数を設定した後に書いたかどうかを見る。
    pub setup_at_write: Vec<u32>,
    /// 入口の静的変数を設定した回数。検査の側が増やす。
    pub setup: Rc<Cell<u32>>,
    pub next_tramp: u32,
    entry: u32,
    threads: usize,
    stopped: usize,
}

impl MapCode {
    pub(crate) fn new<'a>(
        rows: impl IntoIterator<Item = &'a SiteDef>,
        threads: usize,
        entry: u32,
    ) -> MapCode {
        let mut code = MapCode {
            mem: BTreeMap::new(),
            writes: Vec::new(),
            fail_write_at: None,
            setup_at_write: Vec::new(),
            setup: Default::default(),
            next_tramp: 0x0090_0000,
            entry,
            threads,
            stopped: 0,
        };
        for d in rows {
            code.put(d.addr, d.expected);
        }
        code
    }

    pub(crate) fn put(&mut self, addr: u32, bytes: &[u8]) {
        for (i, b) in bytes.iter().enumerate() {
            self.mem.insert(addr + i as u32, *b);
        }
    }

    pub(crate) fn bytes(&self, addr: u32, len: usize) -> Vec<u8> {
        (0..len as u32).map(|i| self.mem[&(addr + i)]).collect()
    }

    pub(crate) fn all_resumed(&self) -> bool {
        self.stopped == 0
    }
}

impl HookEnv for MapCode {
    fn open_other_threads(&mut self) -> Result<Vec<ThreadRef>, u32> {
        Ok((1..=self.threads).map(ThreadRef).collect())
    }
    fn suspend(&mut self, _t: ThreadRef) -> bool {
        self.stopped += 1;
        true
    }
    fn resume(&mut self, _t: ThreadRef) -> bool {
        self.stopped = self.stopped.saturating_sub(1);
        true
    }
    fn close(&mut self, _t: ThreadRef) {}
    fn eip(&mut self, _t: ThreadRef) -> Option<u32> {
        Some(0x7000_0000)
    }
    fn read_code(&mut self, addr: u32, buf: &mut [u8]) -> bool {
        for (i, b) in buf.iter_mut().enumerate() {
            match self.mem.get(&(addr + i as u32)) {
                Some(&v) => *b = v,
                None => return false,
            }
        }
        true
    }
    fn write_code(&mut self, addr: u32, bytes: &[u8]) -> Result<WriteDone, u32> {
        assert_eq!(self.stopped, self.threads, "止めていない間に書いた");
        let range = addr..addr + bytes.len() as u32;
        if self.fail_write_at.is_some_and(|a| range.contains(&a)) {
            return Err(5);
        }
        for (a, &b) in range.zip(bytes) {
            *self.mem.get_mut(&a).expect("置いていないアドレスに書いた") = b;
        }
        self.writes.push((addr, bytes.to_vec()));
        self.setup_at_write.push(self.setup.get());
        Ok(WriteDone {
            protect_restored: true,
            flushed: true,
        })
    }
    fn set_original_target(&mut self, _target: u32) {
        panic!("入力のフックの元の飛び先を触った");
    }
    fn set_window(&mut self, _addr: u32) {
        panic!("ウィンドウを触った");
    }
    fn set_copy_table(&mut self, _rows: &[CopyRow]) {
        panic!("コピーの表を触った");
    }
    fn set_render_only_exit(&mut self, _addr: u32) {
        panic!("出口を触った");
    }
    fn entry_address(&self) -> u32 {
        self.entry
    }
    fn match_entry_address(&self) -> u32 {
        self.entry + 0x1000
    }
    fn set_match_original(&mut self, _target: u32) {
        panic!("開始のフックを触った");
    }
    fn sleep_ms(&mut self, _ms: u32) {}
    fn now_ms(&self) -> u64 {
        0
    }
    fn counter(&self) -> u32 {
        0
    }
}

/// `site`の期待バイト列を先頭に置いた偽物。止めるスレッドは0本。
pub(crate) fn hook_holding(site: &SiteDef) -> FakeHook {
    let mut f = FakeHook::new(0);
    f.mem_base = site.addr;
    f.mem[..site.expected.len()].copy_from_slice(site.expected);
    f
}

/// `site`のどの1バイトが違っても、`install`が失敗して1バイトも書かないことを見る。
pub(crate) fn refuses_every_changed_byte<T>(
    site: &SiteDef,
    install: impl Fn(&mut FakeHook) -> Result<T, crate::startup_patch::Fail>,
) {
    for i in 0..site.expected.len() {
        let mut f = hook_holding(site);
        f.mem[i] ^= 0xFF;
        let before = f.mem;
        assert!(install(&mut f).is_err(), "バイト {i} が違うのに書いた");
        assert_eq!(f.writes, 0, "バイト {i}");
        assert_eq!(f.mem, before, "バイト {i} が違うのに中身が変わった");
    }
}

/// 実行できる4096バイトのページ。
pub(crate) struct Page(*mut u8);

impl Page {
    pub(crate) fn new() -> Page {
        // SAFETY: 新しいページを1つ確保するだけ（アドレスはOSが選ぶ）。
        let p = unsafe {
            VirtualAlloc(
                core::ptr::null(),
                4096,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            )
        };
        assert!(!p.is_null(), "VirtualAlloc");
        Page(p.cast())
    }
    pub(crate) fn ptr(&self) -> *mut u8 {
        self.0
    }
    pub(crate) fn addr(&self) -> u32 {
        self.0 as usize as u32
    }
    pub(crate) fn put(&self, at: usize, b: &[u8]) {
        // SAFETY: 確保した4096バイトのページの中（呼び出し元が at + len <= 4096 を守る）。
        unsafe { core::ptr::copy_nonoverlapping(b.as_ptr(), self.0.add(at), b.len()) };
    }
    pub(crate) fn get(&self, at: usize, len: usize) -> Vec<u8> {
        // SAFETY: 同上。
        unsafe { core::slice::from_raw_parts(self.0.add(at), len).to_vec() }
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        // SAFETY: `new`で確保したページを確保した側が解放する。
        unsafe { VirtualFree(self.0.cast(), 0, MEM_RELEASE) };
    }
}

/// 偽のD3D8のデバイス（COMオブジェクトとvtable）。静的変数は1組しかないので、使う検査は`REAL_HOOK_TESTS`を取って走る。
pub(crate) mod fake_d3d {
    use crate::stub::testkit::{AFTER, PRE_ESP, REG_EBP, REG_EBX, REG_EDI, fake_this_addr, load};
    use crate::th09_addr::D3D8_TESTCOOP_SLOT;
    use core::sync::atomic::{AtomicU32, Ordering};

    #[repr(C)]
    struct Obj(AtomicU32);
    static DEVICE: Obj = Obj(AtomicU32::new(0));
    static VTBL: [AtomicU32; 64] = [const { AtomicU32::new(0) }; 64];
    /// ゲームが持つデバイスのポインタ`[0x4B3108]`の代わり。偽のデバイスのアドレスか0。
    static DEVICE_PTR: AtomicU32 = AtomicU32::new(0);
    static TCL_HR: AtomicU32 = AtomicU32::new(0);
    pub(crate) static N_TCL: AtomicU32 = AtomicU32::new(0);
    pub(crate) static BAD_ARGS: AtomicU32 = AtomicU32::new(0);

    fn addr_of<T>(x: &'static T) -> u32 {
        x as *const T as usize as u32
    }

    /// メソッドの`this`が偽のデバイスでなければ`BAD_ARGS`に数える。
    pub(crate) fn note_this(this: u32) {
        if this != addr_of(&DEVICE) {
            BAD_ARGS.fetch_add(1, Ordering::SeqCst);
        }
    }

    extern "system" fn test_cooperative_level(this: u32) -> i32 {
        N_TCL.fetch_add(1, Ordering::SeqCst);
        note_this(this);
        TCL_HR.load(Ordering::SeqCst) as i32
    }

    /// vtableにTestCooperativeLevel（戻り値は`hr`）と`methods`（スロットと関数）を置き、呼び出しの数を0に戻す。
    /// `device`: デバイスがあるかどうか。falseならポインタを0にする
    /// 戻り値: `[0x4B3108]`の代わりのアドレス
    pub(crate) fn setup(hr: i32, device: bool, methods: &[(u32, usize)]) -> u32 {
        for w in VTBL.iter() {
            w.store(0, Ordering::SeqCst);
        }
        let tcl = (
            D3D8_TESTCOOP_SLOT,
            test_cooperative_level as *const () as usize,
        );
        for &(slot, f) in core::iter::once(&tcl).chain(methods) {
            VTBL[(slot / 4) as usize].store(f as u32, Ordering::SeqCst);
        }
        DEVICE.0.store(addr_of(&VTBL), Ordering::SeqCst);
        DEVICE_PTR.store(if device { addr_of(&DEVICE) } else { 0 }, Ordering::SeqCst);
        TCL_HR.store(hr as u32, Ordering::SeqCst);
        N_TCL.store(0, Ordering::SeqCst);
        BAD_ARGS.store(0, Ordering::SeqCst);
        addr_of(&DEVICE_PTR)
    }

    /// `call_with_regs`の後でebx・esi・edi・ebp・espが変わっていないことを見る。
    pub(crate) fn assert_callee_saved(label: &str) {
        let a = load(&AFTER);
        assert_eq!(a[3], REG_EBX, "{label}: ebx");
        assert_eq!(a[4], fake_this_addr(), "{label}: esi");
        assert_eq!(a[5], REG_EDI, "{label}: edi");
        assert_eq!(a[6], REG_EBP, "{label}: ebp");
        assert_eq!(a[7], PRE_ESP.load(Ordering::SeqCst), "{label}: esp");
    }
}
