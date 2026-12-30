//! rollbackのうちゲームのコードから直接呼ばれる入口（アセンブリ）と、状態のコピーと書き戻し。いつ何をするかは`rollback_play.rs`、設置は`rollback_play_win.rs`。
//!
//! 入口:
//! - 確保と解放（`rb_malloc_entry`・`rb_new_entry`・`rb_free_entry`・`rb_calloc_entry`）: CRTのmalloc`0x47B151`・operator new`0x47B24E`・free`0x47B163`とcalloc（`CALLOC_SITES`）の先頭から飛んでくる
//! - 更新の走査（`rb_scan_entry`）: do_frameが走査を呼ぶcall`0x0042DCA9`の差し替え先。先にフック（`set_scan_handler`）に聞き、引き受けなければ元の走査を1回呼ぶ
//!
//! 確保は次を全部満たすときだけDLLの領域に向ける。まとめてコピーして書き戻せるようにするため。1つでも外れたら元のCRTで確保する:
//! - `RB_REDIRECT`が1
//! - ゲームのスレッド（`ALLOC_MAIN_TID`）
//! - 呼び出し元がゲームのコード（`GAME_CODE_START..GAME_CODE_END`）の中で`ROLLBACK_EXCLUDED_CALLERS`の外。確保のラッパーの中からの呼び出しはラッパーを呼んだ所で見る
//!
//! 解放はポインタが領域の中なら領域へ返す（別のスレッドからなら返さずに数えるだけ）。領域の外ならCRTへ渡す。
//! `RB_WATCH`が1の間（監視の間）は領域の外の確保と解放も記録し、書き戻しに要るブロックの解放はCRTへ渡さない（`RB_HOLD_FREES`）。
//! 書くのは自分のプロセスのメモリ（入口の地点とコピーした範囲の書き戻し）だけ。

#[cfg(not(target_arch = "x86"))]
compile_error!(
    "rollback_win.rs は 32 ビット（i686）専用（入口のアセンブリが fs:[0x24] と 32 ビットのアドレスを前提にしている）"
);

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};
use std::panic::{AssertUnwindSafe, catch_unwind};

use higanr_core::arena::{ArenaMem, ArenaState, STATE_WORDS};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_READWRITE, PAGE_WRITECOPY, VirtualAlloc, VirtualQuery,
};
use windows_sys::Win32::System::Performance::QueryPerformanceCounter;

use crate::alloc_sites::{ALLOC_MAIN_TID, ALLOC_TRAMPS, SITE_COUNT};
use crate::rollback_layout::{BornSet, Layout, MAX_REGIONS, RegionKind, STATE_BYTES};
use crate::rollback_play::{
    ArenaUse, OUTSIDE_BODIES_CAP, OUTSIDE_NODES_CAP, STRAY_REC_CAP, StrayRec, scene_pending_with,
};
use crate::rollback_resim::{self, OUTPUT_RANGES, OutputMem};
use crate::stub::TEB_THREAD_ID;
use crate::th09_addr::{
    ALLOC_WRAP_OUTER, ALLOC_WRAP_RET, ASCII_COUNT, GAME_CODE_END, GAME_CODE_START,
    ROLLBACK_EXCLUDED_CALLERS,
};

/// ゲームの確保をDLLの領域に向けるかどうか（1 = 向ける）。rollback方式でマッチを動かしている間だけ1。
pub static RB_REDIRECT: AtomicU32 = AtomicU32::new(0);
/// 監視の間かどうか（1 = 監視の間）。確定していないtickを走らせている間だけ1（`GameWindow::tick`）。
pub static RB_WATCH: AtomicU32 = AtomicU32::new(0);
/// DLLの領域の先頭と終わりのアドレス。領域を確保するまでは0。
pub static RB_BASE: AtomicU32 = AtomicU32::new(0);
pub static RB_END: AtomicU32 = AtomicU32::new(0);
/// 監視の間にゲームのスレッドがした確保のうちDLLの領域に向けなかった数。
pub static RB_OUT_ALLOCS: AtomicU32 = AtomicU32::new(0);
/// 監視の間の領域の外の解放のうち前からあるブロックの数。
pub static RB_OUT_FREES: AtomicU32 = AtomicU32::new(0);
/// 監視の間の領域の外の解放のうち監視の間に生まれたブロック（`OUT_BORN`にあるもの）の数。
pub static RB_OUT_FREES_BORN: AtomicU32 = AtomicU32::new(0);
/// `OUT_BORN`が満杯でアドレスを記録できなかった確保の数。
pub static RB_OUT_UNTRACKED: AtomicU32 = AtomicU32::new(0);
/// 監視の間にCRTで確保したブロックのアドレス。コピーと書き戻しのたびに空にする（`clear_out_born`）。ゲームのスレッドだけが触る。
static OUT_BORN: BornSet = BornSet::new();
/// 監視の間に前からある領域の外のブロックの解放をCRTへ渡さないかどうか（1 = 渡さない）。確定していないtickの間だけ1。
/// 確定していないtickは後で書き戻す。CRTへ渡すと書き戻す先のブロックがもうないことになる。本当に要る解放は確定の入力で進め直すときにもう一度起きる。
pub static RB_HOLD_FREES: AtomicU32 = AtomicU32::new(0);
/// CRTへ渡さなかった解放の数。
pub static RB_OUT_FREES_HELD: AtomicU32 = AtomicU32::new(0);
/// `HELD`が満杯でアドレスを記録できなかった数。
pub static RB_HELD_UNTRACKED: AtomicU32 = AtomicU32::new(0);
/// CRTへ渡さなかった解放のアドレス。コピーと書き戻しのたびに空にする。ゲームのスレッドだけが触る。
static HELD: BornSet = BornSet::new();
/// 書き戻し待ちかどうか（1 = コピーの後に確定していないtickを走らせ、まだ書き戻していない）。
/// この間に監視の外で起きた領域の外の解放を`RB_STRAY_FREES`に数える。書き戻す先のブロックやノードが本当に解放されていないかを実機で調べるため。
pub static RB_PENDING: AtomicU32 = AtomicU32::new(0);
pub static RB_STRAY_FREES: AtomicU32 = AtomicU32::new(0);
/// 領域の中のブロックを別のスレッドが解放しようとした数。領域へは返していない。
pub static RB_FOREIGN_FREES: AtomicU32 = AtomicU32::new(0);
/// 領域へ返せなかった解放の数（二重の解放やブロックの先頭でないポインタなど）。
pub static RB_BAD_FREES: AtomicU32 = AtomicU32::new(0);
/// 解放するブロックの中身を0にできなかった回数（範囲が領域を越えた）。空きなのに古い中身が残ったブロックができるので数える。
pub static RB_UNZEROED: AtomicU32 = AtomicU32::new(0);
/// 領域に入らずCRTへ回した確保の数。
pub static RB_ARENA_FULL: AtomicU32 = AtomicU32::new(0);
/// 領域の使った量（`top`）の最大（バイト）。書き戻しで`top`が戻っても下げない。書くのはゲームのスレッドだけ。
static RB_ARENA_TOP_MAX: AtomicU32 = AtomicU32::new(0);

// SAFETY（`#[unsafe(naked)]`。malloc・operator new・freeの3つの入口に共通）: 本体は`naked_asm!`だけ。関数の先頭に書いた`E9`から飛んでくる。`[esp]`が戻りアドレス、`[esp + 4]`がcdeclの引数1つ。
// - CRTへ素通しする経路: eax・ecx・edxをpush / popで戻し、espを入った時と同じにしてトランポリンへ`jmp`する。ebx・esi・edi・ebpには書かない。
// - 領域から割り当てた経路（malloc / new）と領域へ返した経路（free）: eaxに戻り値を書き込み、ecx・edxを戻して`ret`する。cdeclなので引数は呼んだ側が後始末する。元の関数もeax・ecx・edxを壊してよい。
//   フラグは戻さない（呼び出し規約で当てにされない。DFは変えない）。
// - 記録する経路（ゲームのスレッドで`rb_alloc`が0を返し、監視が1）: 大きさを積み直してトランポリンを`call`し、戻り値を`rb_out_alloc`に渡してからeaxに書き込んで`ret`する。
//   operator newが例外を投げるとSEHの鎖に載っていないこの入口の枠は飛び越され、例外を捕まえた側がスタックを戻す。
// - 呼ぶRustの関数はcdeclでebx・esi・edi・ebpを保つ。読むのは自分のスタック・TEB（`fs:[0x24]`）・DLLの静的変数だけ。
//   `[esp + … + ALLOC_WRAP_OUTER]`は確保のラッパーの中から呼ばれたときのラッパーの戻りアドレス。自分のスレッドのスタックの中なので読める。
// - ラベルは2から使う（0と1だけの名前は2進の数と紛れる）。
macro_rules! rb_alloc_entry {
    ($name:ident, $site:expr) => {
        /// 確保の入口（`ALLOC_SITES`の`$site`行）。Rustからは呼ばない（アドレスを取るだけ）。
        #[unsafe(naked)]
        pub extern "C" fn $name() {
            core::arch::naked_asm!(
                "cmp dword ptr [{redirect}], 0",
                "je 4f",
                "push eax",
                "push ecx",
                "push edx",
                // ここのespをEとする: [E+12] = 戻りアドレス、[E+16] = 大きさ、[E+12+OUTER] = ラッパーの戻りアドレス。
                "mov eax, dword ptr fs:[{teb_tid}]",
                "cmp eax, dword ptr [{main_tid}]",
                "jne 3f",
                "push dword ptr [esp + 16]",
                "push dword ptr [esp + 16 + {outer}]",
                "push dword ptr [esp + 20]",
                "call {rb_alloc}",
                "add esp, 12",
                "test eax, eax",
                "jz 7f",
                "pop edx",
                "pop ecx",
                "add esp, 4",
                "ret",
                "7:",
                // CRTへ回す確保（ゲームのスレッド）。監視の間は元の関数をトランポリンからcallし、確保したアドレスを記録してから返す。監視の外なら下の素通し。
                "cmp dword ptr [{watch}], 0",
                "je 3f",
                "pop edx",
                "pop ecx",
                "pop eax",
                // ここのespは入った時と同じ。大きさを積み直してcallすると元の関数から見た[esp]と[esp+4]は直接呼ばれたときと同じ形になる。
                "push dword ptr [esp + 4]",
                "call dword ptr [{tramps} + {toff}]",
                "add esp, 4",
                "push eax",
                "push eax",
                "call {rb_out_alloc}",
                "add esp, 4",
                "pop eax",
                "ret",
                "3:",
                "pop edx",
                "pop ecx",
                "pop eax",
                "4:",
                "jmp dword ptr [{tramps} + {toff}]",
                redirect = sym RB_REDIRECT,
                teb_tid = const TEB_THREAD_ID,
                main_tid = sym ALLOC_MAIN_TID,
                outer = const ALLOC_WRAP_OUTER,
                rb_alloc = sym rb_alloc,
                watch = sym RB_WATCH,
                rb_out_alloc = sym rb_out_alloc,
                tramps = sym ALLOC_TRAMPS,
                toff = const $site * 4,
            )
        }
    };
}

rb_alloc_entry!(rb_malloc_entry, SITE_MALLOC);
rb_alloc_entry!(rb_new_entry, SITE_NEW);

/// 解放の入口（`ALLOC_SITES`の`SITE_FREE`行）。Rustからは呼ばない（アドレスを取るだけ）。
#[unsafe(naked)]
pub extern "C" fn rb_free_entry() {
    core::arch::naked_asm!(
        "push eax",
        "push ecx",
        "push edx",
        "mov eax, dword ptr [esp + 16]",
        "cmp eax, dword ptr [{base}]",
        "jb 5f",
        "cmp eax, dword ptr [{end}]",
        "jae 5f",
        "xor ecx, ecx",
        "mov edx, dword ptr fs:[{teb_tid}]",
        "cmp edx, dword ptr [{main_tid}]",
        "jne 2f",
        "mov ecx, 1",
        "2:",
        "push ecx",
        "push eax",
        "call {rb_free}",
        "add esp, 8",
        "pop edx",
        "pop ecx",
        "pop eax",
        "ret",
        "5:",
        "cmp dword ptr [{watch}], 0",
        "jne 7f",
        // 監視の外でも書き戻し待ち（`RB_PENDING`）ならゲームのスレッドのNULLでない解放を記録してからCRTへ渡す。
        "cmp dword ptr [{pending}], 0",
        "jne 8f",
        // 書き戻し待ちでなくてもコピーのときに記録したScreenEffectの本体があれば本体の解放かどうかだけを調べる（数えない）。
        "cmp dword ptr [{body_n}], 0",
        "je 6f",
        "test eax, eax",
        "jz 6f",
        "mov edx, dword ptr fs:[{teb_tid}]",
        "cmp edx, dword ptr [{main_tid}]",
        "jne 6f",
        "push eax",
        "call {body_free}",
        "add esp, 4",
        "jmp 6f",
        "8:",
        "test eax, eax",
        "jz 6f",
        "mov edx, dword ptr fs:[{teb_tid}]",
        "cmp edx, dword ptr [{main_tid}]",
        "jne 6f",
        // 診断のために誰が何を解放したかを記録する。rb_stray_free(ptr, 呼び手の戻りアドレス)。cdecl。eax・ecx・edxは壊れるが6で戻す。
        "push dword ptr [esp + 12]",
        "push eax",
        "call {stray}",
        "add esp, 8",
        "jmp 6f",
        "7:",
        "test eax, eax",
        "jz 6f",
        "mov edx, dword ptr fs:[{teb_tid}]",
        "cmp edx, dword ptr [{main_tid}]",
        "jne 6f",
        // 監視の間に生まれたブロックか前からあるブロックかを分けて数える。eax・ecx・edxは下で戻す。
        "push eax",
        "call {rb_out_free}",
        "add esp, 4",
        // 1が返ったらCRTへ渡さずに呼び手へ戻る（`RB_HOLD_FREES`）。
        "test eax, eax",
        "jz 6f",
        "pop edx",
        "pop ecx",
        "pop eax",
        "ret",
        "6:",
        "pop edx",
        "pop ecx",
        "pop eax",
        "jmp dword ptr [{tramps} + {toff}]",
        base = sym RB_BASE,
        end = sym RB_END,
        teb_tid = const TEB_THREAD_ID,
        main_tid = sym ALLOC_MAIN_TID,
        rb_free = sym rb_free,
        watch = sym RB_WATCH,
        pending = sym RB_PENDING,
        stray = sym rb_stray_free,
        body_n = sym STRAY_BODY_N,
        body_free = sym rb_body_free,
        rb_out_free = sym rb_out_free,
        tramps = sym ALLOC_TRAMPS,
        toff = const SITE_FREE * 4,
    )
}

/// `ALLOC_SITES`の行の番号（0 = 確保のラッパー、1 = 解放のラッパー、2 = malloc、3 = operator new、4 = free）。`rollback_play::SITE_*`と同じ番号。
const SITE_MALLOC: usize = crate::rollback_play::SITE_MALLOC;
const SITE_NEW: usize = crate::rollback_play::SITE_NEW;
const SITE_FREE: usize = crate::rollback_play::SITE_FREE;
const _: () = assert!(SITE_COUNT == 5 && SITE_MALLOC == 2 && SITE_NEW == 3 && SITE_FREE == 4);

// ---- callocの監視（`th09_addr::CALLOC_SITES`）----
/// callocの入口のトランポリンのアドレス。`install_detour`がJMPを書く前に設定する。0の間はこの入口へ飛んでくるJMPはない。
pub static RB_CALLOC_TRAMP: AtomicU32 = AtomicU32::new(0);
/// 監視の間にゲームのスレッドがcallocの入口を通った数（`RB_OUT_ALLOCS`にも数える）。入口を通ったことを検査が見る。
#[cfg(test)]
pub static RB_OUT_CALLOCS: AtomicU32 = AtomicU32::new(0);

// SAFETY（`#[unsafe(naked)]`）: calloc `0x0047DE66`の先頭に書いた`E9`から飛んでくる。`[esp]`が戻りアドレス、`[esp + 4]`が個数、`[esp + 8]`が大きさ（cdecl）。
// - 素通しの経路（監視の外・別のスレッド）: espとeax・ecx・edxを入った時と同じにしてトランポリンへ`jmp`する。トランポリンに移した2命令は即値のpush。
// - 監視の経路（`RB_WATCH`が1でゲームのスレッド）: 引数を積み直してトランポリンを`call`し、戻り値を`rb_out_calloc`に渡してからeaxに書き込んで`ret`する。
//   ecx・edxは元の関数と`rb_out_calloc`が壊したまま。どちらもcdeclなのでebx・esi・edi・ebpは保つ。
// - 読むのは自分のスタック・TEB・DLLの静的変数だけ。ラベルは4だけ。
/// callocの入口。監視の間の確保を記録するだけでDLLの領域へは向けない（呼び出し元の8か所がどれも`GAME_CODE_END`の外なため）。Rustからは呼ばない（アドレスを取るだけ）。
#[unsafe(naked)]
pub extern "C" fn rb_calloc_entry() {
    core::arch::naked_asm!(
        "cmp dword ptr [{watch}], 0",
        "je 4f",
        "push eax",
        "mov eax, dword ptr fs:[{teb_tid}]",
        "cmp eax, dword ptr [{main_tid}]",
        "pop eax",
        "jne 4f",
        // ここのespは入った時と同じ。大きさ（[esp+8]）を先に積み、個数（積んだ後の[esp+8] = 元の[esp+4]）を後に積む。
        "push dword ptr [esp + 8]",
        "push dword ptr [esp + 8]",
        "call dword ptr [{tramp}]",
        "add esp, 8",
        "push eax",
        "push eax",
        "call {rb_out_calloc}",
        "add esp, 4",
        "pop eax",
        "ret",
        "4:",
        "jmp dword ptr [{tramp}]",
        watch = sym RB_WATCH,
        teb_tid = const TEB_THREAD_ID,
        main_tid = sym ALLOC_MAIN_TID,
        tramp = sym RB_CALLOC_TRAMP,
        rb_out_calloc = sym rb_out_calloc,
    )
}

extern "C" fn rb_out_calloc(ptr: u32) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        RB_OUT_ALLOCS.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        RB_OUT_CALLOCS.fetch_add(1, Ordering::Relaxed);
        if !OUT_BORN.add(ptr) {
            RB_OUT_UNTRACKED.fetch_add(1, Ordering::Relaxed);
        }
    }));
}

pub(crate) fn out_born_len() -> u32 {
    OUT_BORN.len() as u32
}

pub(crate) fn clear_out_born() {
    OUT_BORN.clear();
}

pub(crate) fn arena_top() -> u32 {
    // SAFETY: `ARENA`はゲームのスレッドだけが触る（`GameCell`のSyncの注）。読むだけで参照はこの式の中で終わる。
    unsafe { (*ARENA.0.get()).as_ref() }.map_or(0, |a| a.state.top)
}

/// 領域の使用量と失敗の数。読み取りのスレッドから呼ぶので`ARENA`の中身には触らない。
pub(crate) fn arena_use() -> ArenaUse {
    let l = |a: &AtomicU32| a.load(Ordering::Relaxed);
    ArenaUse {
        top_max: l(&RB_ARENA_TOP_MAX),
        size: l(&RB_END).saturating_sub(l(&RB_BASE)),
        full: l(&RB_ARENA_FULL),
        foreign_frees: l(&RB_FOREIGN_FREES),
        bad_frees: l(&RB_BAD_FREES),
        unzeroed: l(&RB_UNZEROED),
    }
}

pub(crate) fn in_arena(addr: u32) -> bool {
    (RB_BASE.load(Ordering::Relaxed)..RB_END.load(Ordering::Relaxed)).contains(&addr)
}

/// DLLの領域を確保する。読み取りのスレッドで1回だけ使える。
/// 戻り値: 領域の先頭のアドレス。確保できないときとすでに確保してあるときは`None`。
pub(crate) fn place_play_arena(bytes: u32) -> Option<u32> {
    if RB_BASE.load(Ordering::SeqCst) != 0 {
        return None;
    }
    let base = virtual_alloc(bytes)?;
    // SAFETY: 設定するのは読み取りのスレッドの1回だけ。まだ`RB_BASE`が0で入口のdetourも書いていないのでゲームのスレッドは`ARENA`に触らない。
    unsafe {
        *ARENA.0.get() = Some(Arena {
            state: ArenaState::new(),
            mem: RawMem { base, len: bytes },
        });
    }
    RB_BASE.store(base, Ordering::SeqCst);
    RB_END.store(base + bytes, Ordering::SeqCst);
    Some(base)
}

/// 新しい領域を予約してコミットする（`VirtualAlloc`。0で埋まっている）。
pub(crate) fn alloc_pages(bytes: u32) -> Option<u32> {
    virtual_alloc(bytes)
}

struct RawMem {
    base: u32,
    len: u32,
}

impl ArenaMem for RawMem {
    fn len(&self) -> u32 {
        self.len
    }
    fn read(&self, off: u32) -> u32 {
        // SAFETY: `off`はアロケータが渡す`len`未満の4の倍数。`[base, base + len)`は`place_play_arena`がVirtualAllocで確保した領域で、プロセスが終わるまで返さない。
        unsafe { ((self.base + off) as usize as *const u32).read() }
    }
    fn write(&mut self, off: u32, v: u32) {
        // SAFETY: `read`と同じ。
        unsafe { ((self.base + off) as usize as *mut u32).write(v) }
    }
    fn zero(&mut self, off: u32, len: u32) {
        // 解放のたびにブロックの中身（676 B〜8 KiB）を埋めるのでワードごとの`write`でなく1回のmemsetにする。範囲が領域を越えるなら何も書かずに数える。
        if off.checked_add(len).is_none_or(|e| e > self.len) {
            RB_UNZEROED.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // SAFETY: `[base + off, base + off + len)`は上で検証したとおり領域の中。u8の書きなので境界の制約はない。領域は`place_play_arena`がVirtualAllocで確保し、プロセスが終わるまで返さない。
        unsafe { core::ptr::write_bytes((self.base + off) as usize as *mut u8, 0, len as usize) }
    }
}

struct Arena {
    state: ArenaState,
    mem: RawMem,
}

/// ゲームのスレッドだけが触る変数。設置のときに読み取りのスレッドが1回だけ設定し、その後は入口と入力の地点だけが触る。
pub(crate) struct GameCell<T>(pub(crate) UnsafeCell<Option<T>>);
// SAFETY: 中身に触るのは設定するときの1回とその後のゲームのスレッドだけ。ゲームのスレッドは1本（実測）。別のスレッドの解放は中身に触らず数えるだけ。
unsafe impl<T> Sync for GameCell<T> {}

static ARENA: GameCell<Arena> = GameCell(UnsafeCell::new(None));

/// 確保の本当の呼び出し元。`ret`はmallocなどの戻りアドレス、`outer`はその`ALLOC_WRAP_OUTER`バイト先のワード。
/// 確保のラッパーの中からの呼び出しなら`outer`にラッパーの戻りアドレスが入っている。
fn caller_of(ret: u32, outer: u32) -> u32 {
    if ret == ALLOC_WRAP_RET { outer } else { ret }
}

pub fn redirectable(ret: u32, outer: u32) -> bool {
    let caller = caller_of(ret, outer);
    (GAME_CODE_START..GAME_CODE_END).contains(&caller)
        && !ROLLBACK_EXCLUDED_CALLERS
            .iter()
            .any(|c| (c.start..c.end).contains(&caller))
}

/// 確保の入口から呼ぶ（ゲームのスレッドで`RB_REDIRECT`が1のときだけ）。
/// 戻り値: 領域から割り当てたアドレス。0なら入口がCRTで確保する。
extern "C" fn rb_alloc(ret: u32, outer: u32, size: u32) -> u32 {
    catch_unwind(AssertUnwindSafe(|| alloc_inner(ret, outer, size))).unwrap_or(0)
}

fn alloc_inner(ret: u32, outer: u32, size: u32) -> u32 {
    if !redirectable(ret, outer) {
        if RB_WATCH.load(Ordering::Relaxed) != 0 {
            RB_OUT_ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        return 0;
    }
    // SAFETY: ゲームのスレッド（入口が検証した）。`RB_REDIRECT`が1になるのは`ARENA`を設定した後だけ。
    let Some(a) = (unsafe { (*ARENA.0.get()).as_mut() }) else {
        return 0;
    };
    // ブロックの先頭に呼び出し元を書く。メモリを見て誰の確保かを見分けるためで読むコードはない。
    match a
        .state
        .alloc_tagged(&mut a.mem, size, caller_of(ret, outer))
    {
        Some(off) => {
            // 書くのは1スレッドだけなので`fetch_max`は要らない。
            if a.state.top > RB_ARENA_TOP_MAX.load(Ordering::Relaxed) {
                RB_ARENA_TOP_MAX.store(a.state.top, Ordering::Relaxed);
            }
            a.mem.base + off
        }
        None => {
            RB_ARENA_FULL.fetch_add(1, Ordering::Relaxed);
            0
        }
    }
}

extern "C" fn rb_free(ptr: u32, main: u32) {
    let _ = catch_unwind(AssertUnwindSafe(|| free_inner(ptr, main)));
}

fn free_inner(ptr: u32, main: u32) {
    if main == 0 {
        RB_FOREIGN_FREES.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // SAFETY: ゲームのスレッド（入口が検証した）。ポインタが領域の中なら`ARENA`は設定されている。
    let Some(a) = (unsafe { (*ARENA.0.get()).as_mut() }) else {
        RB_BAD_FREES.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let off = ptr - a.mem.base;
    if a.state.free(&mut a.mem, off).is_err() {
        RB_BAD_FREES.fetch_add(1, Ordering::Relaxed);
    }
}

extern "C" fn rb_out_alloc(ptr: u32) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !OUT_BORN.add(ptr) {
            RB_OUT_UNTRACKED.fetch_add(1, Ordering::Relaxed);
        }
    }));
}

/// 解放の入口から呼ぶ（ゲームのスレッドで監視の間の領域の外のNULLでないブロック）。
/// 戻り値: 1 = CRTへ渡さずに戻る、0 = CRTへ渡す
extern "C" fn rb_out_free(ptr: u32) -> u32 {
    catch_unwind(AssertUnwindSafe(|| {
        if OUT_BORN.take(ptr) {
            RB_OUT_FREES_BORN.fetch_add(1, Ordering::Relaxed);
            return 0;
        }
        RB_OUT_FREES.fetch_add(1, Ordering::Relaxed);
        if RB_HOLD_FREES.load(Ordering::Relaxed) == 0 {
            return 0;
        }
        RB_OUT_FREES_HELD.fetch_add(1, Ordering::Relaxed);
        if !HELD.add(ptr) {
            RB_HELD_UNTRACKED.fetch_add(1, Ordering::Relaxed);
        }
        1
    }))
    .unwrap_or(0)
}

/// 書き戻し待ちの間に監視の外で起きた解放の記録（診断）。残すのは最初の`STRAY_REC_CAP`件で総数は`RB_STRAY_FREES`。
/// 1件の並びは呼び手の戻りアドレス・ポインタ・種類のビット（`StrayRec`）・コピーのフレーム。ゲームのスレッドだけが書き、読み取りのスレッドが読む。
static STRAY_REC: [[AtomicU32; 4]; STRAY_REC_CAP] =
    [const { [const { AtomicU32::new(0) }; 4] }; STRAY_REC_CAP];
// 解放されたブロックが何かを見分ける表。コピーのたびに`set_stray_refs`が作り直す。
/// コピーしたフレーム（この前までが確定している）。
static STRAY_FRAME: AtomicU32 = AtomicU32::new(0);
/// コピーの範囲の外にあるノードの数とアドレス。
static STRAY_NODE_N: AtomicU32 = AtomicU32::new(0);
static STRAY_NODES: [AtomicU32; OUTSIDE_NODES_CAP] =
    [const { AtomicU32::new(0) }; OUTSIDE_NODES_CAP];
/// コピーの表に載っているブロックの数とアドレス。
static STRAY_BLOCK_N: AtomicU32 = AtomicU32::new(0);
static STRAY_BLOCKS: [AtomicU32; MAX_REGIONS] = [const { AtomicU32::new(0) }; MAX_REGIONS];
/// コピーのときに記録したScreenEffectの本体の数とアドレス。
static STRAY_BODY_N: AtomicU32 = AtomicU32::new(0);
static STRAY_BODIES: [AtomicU32; OUTSIDE_BODIES_CAP] =
    [const { AtomicU32::new(0) }; OUTSIDE_BODIES_CAP];
/// コピーの後に監視の外で解放がCRTへ渡った本体（ビットi = `STRAY_BODIES[i]`）。コピーのたびに0にする。
static STRAY_BODY_HIT: AtomicU32 = AtomicU32::new(0);
// `STRAY_BODY_HIT`は32ビットなので本体は32個まで。
const _: () = assert!(OUTSIDE_BODIES_CAP <= 32);

/// 解放されたブロックが何かを見分ける表を作り直す。コピーのたびに呼ぶ。表に入りきらない分は捨てる。
/// `nodes`: 範囲の外のノード / `blocks`: コピーの表のブロック / `bodies`: ScreenEffectの本体（解放の印も消す）
pub(crate) fn set_stray_refs(frame: u32, nodes: &[u32], blocks: &[u32], bodies: &[u32]) {
    STRAY_BODY_HIT.store(0, Ordering::Relaxed);
    let nb = bodies.len().min(STRAY_BODIES.len());
    for (slot, v) in STRAY_BODIES.iter().zip(bodies) {
        slot.store(*v, Ordering::Relaxed);
    }
    STRAY_BODY_N.store(nb as u32, Ordering::Relaxed);
    STRAY_FRAME.store(frame, Ordering::Relaxed);
    let n = nodes.len().min(STRAY_NODES.len());
    for (slot, v) in STRAY_NODES.iter().zip(nodes) {
        slot.store(*v, Ordering::Relaxed);
    }
    STRAY_NODE_N.store(n as u32, Ordering::Relaxed);
    let b = blocks.len().min(STRAY_BLOCKS.len());
    for (slot, v) in STRAY_BLOCKS.iter().zip(blocks) {
        slot.store(*v, Ordering::Relaxed);
    }
    STRAY_BLOCK_N.store(b as u32, Ordering::Relaxed);
}

fn in_table(table: &[AtomicU32], n: &AtomicU32, ptr: u32) -> bool {
    let n = (n.load(Ordering::Relaxed) as usize).min(table.len());
    table[..n].iter().any(|a| a.load(Ordering::Relaxed) == ptr)
}

fn mark_body_freed(ptr: u32) -> bool {
    let n = (STRAY_BODY_N.load(Ordering::Relaxed) as usize).min(STRAY_BODIES.len());
    let Some(i) = STRAY_BODIES
        .iter()
        .take(n)
        .position(|a| a.load(Ordering::Relaxed) == ptr)
    else {
        return false;
    };
    STRAY_BODY_HIT.fetch_or(1 << i, Ordering::Relaxed);
    true
}

/// コピーのときに記録したScreenEffectの本体`ptr`が、コピーの後に監視の外でCRTへ解放を渡されたかどうか。
/// 表にないアドレスは解放されていないと言い切れないのでtrue（呼び手は書き戻さない）。
pub(crate) fn body_freed(ptr: u32) -> bool {
    let n = (STRAY_BODY_N.load(Ordering::Relaxed) as usize).min(STRAY_BODIES.len());
    match STRAY_BODIES
        .iter()
        .take(n)
        .position(|a| a.load(Ordering::Relaxed) == ptr)
    {
        Some(i) => STRAY_BODY_HIT.load(Ordering::Relaxed) & (1 << i) != 0,
        None => true,
    }
}

/// 解放の入口から呼ぶ（監視の外で書き戻し待ちでもなく、本体の表が空でないとき）。記録した本体の解放なら印を付ける。数えない。
extern "C" fn rb_body_free(ptr: u32) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        mark_body_freed(ptr);
    }));
}

/// ScreenEffectの本体の表を空にする。rollbackでマッチを動かさなくなったときに呼ぶ。空にしないとマッチの外の解放も毎回`rb_body_free`を通る。
pub(crate) fn clear_stray_bodies() {
    STRAY_BODY_N.store(0, Ordering::Relaxed);
    STRAY_BODY_HIT.store(0, Ordering::Relaxed);
}

/// 解放の入口から呼ぶ（監視の外で書き戻し待ちのとき）。解放を数え、最初の`STRAY_REC_CAP`件は呼び手とポインタの種類も記録する。確保も待ちもしない。
extern "C" fn rb_stray_free(ptr: u32, ret: u32) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let is_body = mark_body_freed(ptr);
        let i = RB_STRAY_FREES.load(Ordering::Relaxed) as usize;
        if i < STRAY_REC_CAP {
            let mut flags = 0;
            if is_body {
                flags |= StrayRec::BODY;
            }
            if in_table(&STRAY_NODES, &STRAY_NODE_N, ptr) {
                flags |= StrayRec::NODE;
            }
            if freed_held(ptr) {
                flags |= StrayRec::HELD;
            }
            if in_table(&STRAY_BLOCKS, &STRAY_BLOCK_N, ptr) {
                flags |= StrayRec::BLOCK;
            }
            let r = &STRAY_REC[i];
            r[0].store(ret, Ordering::Relaxed);
            r[1].store(ptr, Ordering::Relaxed);
            r[2].store(flags, Ordering::Relaxed);
            r[3].store(STRAY_FRAME.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        RB_STRAY_FREES.fetch_add(1, Ordering::Release);
    }));
}

pub(crate) fn stray_recs() -> ([StrayRec; STRAY_REC_CAP], usize) {
    let n = (RB_STRAY_FREES.load(Ordering::Acquire) as usize).min(STRAY_REC_CAP);
    let mut out = [StrayRec::default(); STRAY_REC_CAP];
    for (o, r) in out.iter_mut().zip(STRAY_REC.iter()).take(n) {
        *o = StrayRec {
            ret: r[0].load(Ordering::Relaxed),
            ptr: r[1].load(Ordering::Relaxed),
            flags: r[2].load(Ordering::Relaxed),
            frame: r[3].load(Ordering::Relaxed),
        };
    }
    (out, n)
}

pub(crate) fn freed_held(ptr: u32) -> bool {
    HELD.contains(ptr)
}

pub(crate) fn clear_held() {
    HELD.clear();
}

pub(crate) fn qpc() -> u64 {
    let mut v: i64 = 0;
    // SAFETY: 書く先は自分の変数。
    unsafe { QueryPerformanceCounter(&mut v) };
    v as u64
}

pub(crate) fn is_rw(addr: u32, len: u32) -> bool {
    if len == 0 {
        return true;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut p = addr;
    while p < end {
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: 自分のプロセスのアドレスを問い合わせるだけ。書く先は自分の構造体でその大きさを渡す。
        let n = unsafe {
            VirtualQuery(
                p as usize as *const core::ffi::c_void,
                &mut mbi,
                core::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if n == 0 || mbi.State != MEM_COMMIT {
            return false;
        }
        let prot = mbi.Protect & 0xFF;
        if prot != PAGE_READWRITE
            && prot != PAGE_EXECUTE_READWRITE
            && prot != PAGE_WRITECOPY
            && prot != PAGE_EXECUTE_WRITECOPY
        {
            return false;
        }
        let next = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize) as u32;
        if next <= p {
            return false;
        }
        p = next;
    }
    true
}

/// `l`の範囲とアロケータの状態をバッファ`buf`へコピーする。
/// `l`は書き込み可能なページだと検証した表、`buf`は`l.buffer_bytes()`バイト以上のコピーのバッファであること。
pub(crate) fn save_regions(l: &Layout, buf: u32) {
    // SAFETY: `ARENA`はゲームのスレッドだけが触る（`GameCell`のSyncの注）。確保の入口も同じスレッドなのでこの参照と重ならない（コピーしている間はゲームは動かない）。
    let Some(a) = (unsafe { (*ARENA.0.get()).as_mut() }) else {
        return;
    };
    for r in l.regions() {
        let dst = (buf + r.buf_off) as usize as *mut u8;
        match r.kind {
            RegionKind::ArenaState => {
                let w = a.state.to_words();
                // SAFETY: 書く先の`[buf_off, buf_off + cap)`は呼び手が確保したコピーのバッファの中（cap = STATE_BYTES）。元はスタックなので重ならない。
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        w.as_ptr().cast::<u8>(),
                        dst,
                        STATE_BYTES as usize,
                    )
                };
            }
            _ => {
                let n = r.len.min(r.cap) as usize;
                // コピーしないVMの配列は長さもアドレスも0。0バイトでもヌルポインタは渡さない。
                if n == 0 {
                    continue;
                }
                // SAFETY: 元の`[addr, addr + len)`は`fill_layout`が書き込み可能なページだと検証した範囲か、DLLの領域の`[base, base + top)`。先はバッファの中（len ≤ cap）。ゲームは動かない。
                unsafe { core::ptr::copy_nonoverlapping(r.addr as usize as *const u8, dst, n) };
            }
        }
    }
}

/// バッファ`buf`から範囲とアロケータの状態を書き戻す。`l`はコピーしたときの表。呼び手はアドレスが変わっていないことを検証してから呼ぶ。
/// DLLの領域はコピーしたときの`top`までを戻し、そこから今の`top`までは割り当てていない所に戻るので0にする。
pub(crate) fn restore_regions(l: &Layout, buf: u32) {
    // SAFETY: `save_regions`と同じ。
    let Some(a) = (unsafe { (*ARENA.0.get()).as_mut() }) else {
        return;
    };
    let cur_top = a.state.top;
    let mut state_words: Option<[u32; STATE_WORDS]> = None;
    for r in l.regions() {
        let src = (buf + r.buf_off) as usize as *const u8;
        match r.kind {
            RegionKind::ArenaState => {
                let mut w = [0u32; STATE_WORDS];
                // SAFETY: バッファの中のSTATE_BYTESバイトをスタックの配列へコピーするだけ。
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        src,
                        w.as_mut_ptr().cast::<u8>(),
                        STATE_BYTES as usize,
                    )
                };
                state_words = Some(w);
            }
            RegionKind::Arena => {
                let n = r.len.min(r.cap);
                // SAFETY: 先はDLLの領域の`[base, base + n)`（nはコピーしたときのtopで領域の長さ以下）。元はバッファの中。
                unsafe {
                    core::ptr::copy_nonoverlapping(src, r.addr as usize as *mut u8, n as usize)
                };
                if cur_top > n {
                    // SAFETY: `[base + n, base + cur_top)`は領域の中（cur_top ≤ 領域の長さ）。
                    unsafe {
                        core::ptr::write_bytes(
                            (r.addr + n) as usize as *mut u8,
                            0,
                            (cur_top - n) as usize,
                        )
                    };
                }
            }
            _ => {
                let n = r.len.min(r.cap) as usize;
                if n == 0 {
                    continue;
                }
                // SAFETY: 先は`fill_layout`が書き込み可能なページだと検証した範囲。アドレスと長さはコピーしたときと同じ（呼び手がアドレスの変わっていないことを検証してから呼ぶ）。元はバッファの中。ゲームは動いていない。
                unsafe { core::ptr::copy_nonoverlapping(src, r.addr as usize as *mut u8, n) };
            }
        }
    }
    if let Some(w) = state_words {
        a.state = ArenaState::from_words(&w);
    }
}

// ---- 走査の入口 ----

/// 元の走査（`0x0042C700`）のアドレス。0 = 走査のcallをまだ書き換えていない。callを書き換える前に`install_call_hook_at`の`prepare`が設定する。
static SCAN_ORIGINAL: AtomicU32 = AtomicU32::new(0);

// SAFETY（`#[unsafe(naked)]`）: `0x0042DCA9`の`call 0x42c700`の差し替え先。入った時は ecx = 更新のリストのレジストリ`0x4ACFC8`（thiscallのthis）でスタックの引数はない。元の走査も`ret`で戻る。
// ecxを積んでRustの`rb_scan_wrapper`（cdecl、引数1つ、戻り値eax）を呼び、`add esp, 4`で後始末して`ret`する。
// ebx・esi・edi・ebpとespはcdeclの決まりで保たれる（do_frameは esi = ウィンドウ とediを走査をまたいで使う）。
// eax・ecx・edxは壊れてよい（呼ぶ側は戻り値のeaxだけを読み、ecxは`0x0042DCAE`で設定し直す）。
// DFは`cld`で0。x87のスタックはcallの境目で空。制御ワードは変えない。読むのは自分のスタックだけ。
/// 走査のcall（`0x0042DCA9`）の差し替え先。Rustからは呼ばない（アドレスを取るだけ）。
#[unsafe(naked)]
pub extern "C" fn rb_scan_entry() {
    core::arch::naked_asm!(
        "push ecx",
        "cld",
        "call {wrapper}",
        "add esp, 4",
        "ret",
        wrapper = sym rb_scan_wrapper,
    )
}

fn call_original(this: u32) -> i32 {
    let f = SCAN_ORIGINAL.load(Ordering::Relaxed);
    // SAFETY: `f`は元の走査`0x0042C700`（thiscall）。この入口へ向くcallを書く前に設定されるので呼ばれるときは0でない。
    let f: unsafe extern "thiscall" fn(u32) -> i32 = unsafe { core::mem::transmute(f as usize) };
    // SAFETY: 上と同じ。走査の中はゲームのコードなのでRustのパニックは出てこない。
    unsafe { f(this) }
}

/// 走査の入口が先に呼ぶフック（`ScanHandler`のアドレス）。0 = 未設定。
static SCAN_HANDLER: AtomicU32 = AtomicU32::new(0);

/// 走査の入口が先に呼ぶフックの型。ゲームのスレッドで呼ばれる。`this`は更新のリストのレジストリ。
/// `Some(ret)`はフックが走査を呼び終えたという意味で`ret`をそのままdo_frameへ返す。`None`なら入口が元の走査を1回呼ぶ。
pub type ScanHandler = fn(this: u32) -> Option<i32>;

/// フックを設定する。`None`で外す。
pub fn set_scan_handler(h: Option<ScanHandler>) {
    SCAN_HANDLER.store(h.map_or(0, |f| f as usize as u32), Ordering::Release);
}

pub(crate) fn scan_handler_is_set() -> bool {
    SCAN_HANDLER.load(Ordering::Acquire) != 0
}

/// 元の走査を1回呼ぶ。走査のcallを書き換える前は呼べないので先に`scan_hooked`を見る。
pub(crate) fn call_scan(this: u32) -> i32 {
    call_original(this)
}

pub(crate) fn scan_hooked() -> bool {
    SCAN_ORIGINAL.load(Ordering::Acquire) != 0
}

/// 元の走査のアドレスを設定する。設置が走査のcallを書き換える前に呼ぶ。
pub(crate) fn set_scan_original(addr: u32) {
    SCAN_ORIGINAL.store(addr, Ordering::SeqCst);
}

pub(crate) fn scan_entry_address() -> u32 {
    rb_scan_entry as *const () as usize as u32
}

extern "C" fn rb_scan_wrapper(this: u32) -> i32 {
    let h = SCAN_HANDLER.load(Ordering::Acquire);
    if h != 0 {
        // SAFETY: `h`は`set_scan_handler`が保存した`ScanHandler`のアドレスで0でない。関数のアドレスと整数は32ビットで同じ大きさ。
        let f: ScanHandler = unsafe { core::mem::transmute::<usize, ScanHandler>(h as usize) };
        match catch_unwind(AssertUnwindSafe(|| f(this))) {
            Ok(Some(r)) => return r,
            Ok(None) => {}
            Err(_) => {
                // フックが走査を呼び終えていたかは分からない。呼び直すと同じフレームで2回更新しうるので呼ばずに1（描画へ進む値）を返す。
                SCAN_HANDLER.store(0, Ordering::SeqCst);
                RB_REDIRECT.store(0, Ordering::SeqCst);
                // フックを外したまま対戦を続けると相手だけが先へ進む。ネットワークを閉じて相手にBYEを送る。
                crate::script_win::net_panicked();
                return 1;
            }
        }
    }
    call_original(this)
}

/// 次の場面の要求が立っているかどうか。余分な更新のたびに見るのでシステムコールを使わない`read_fast`で読む。
pub(crate) fn scene_request_pending_fast() -> bool {
    scene_pending_with(&mut crate::rollback_play_win::read_fast)
}

/// 描画を待っている文字の数を読む。余分な更新をする前に取っておく。読めなければ`None`（その表示では余分に更新しない）。
pub(crate) fn ff_read_ascii() -> Option<u32> {
    RawOutputs.read_u32(ASCII_COUNT)
}

/// 文字の数を`ascii0`へ戻す。余分な更新の前に呼ぶ。戻さないと描画しない更新の分だけ文字が溜まる。
/// SEとBGMの待ち行列は触らない（余分な更新の音も、ゲームが追加したとおりに待ち行列に残る）。
/// 戻り値: 書き込めたかどうか。
pub(crate) fn ff_drop_outputs(ascii0: u32) -> bool {
    RawOutputs.write_u32(ASCII_COUNT, ascii0)
}

/// SE・BGM・文字の数の読み書き。`OUTPUT_RANGES`の外は断る。その3つの範囲が書き込み可能なページなことは設置が`output_ranges_rw`で検証した。
struct RawOutputs;

impl OutputMem for RawOutputs {
    fn read_u32(&mut self, addr: u32) -> Option<u32> {
        if !rollback_resim::output_addr_allowed(addr) {
            return None;
        }
        // SAFETY: `addr`は`OUTPUT_RANGES`の中の4バイト境界のワード。設置が`output_ranges_rw`で読み書き可能なページだと検証した。ゲームのスレッドで呼び、ゲームは動いていない（入力の地点か走査の間）。
        Some(unsafe { (addr as usize as *const u32).read() })
    }
    fn write_u32(&mut self, addr: u32, v: u32) -> bool {
        if !rollback_resim::output_addr_allowed(addr) {
            return false;
        }
        // SAFETY: `read_u32`と同じ。
        unsafe { (addr as usize as *mut u32).write(v) };
        true
    }
}

/// 検査用: `output_ranges_rw`にページを見ずにtrueを返させる。
#[cfg(test)]
pub(crate) static TEST_OUTPUT_RANGES_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
/// 検査用: `output_ranges_rw`にページを見ずにfalseを返させる。検査のプロセスでは同じアドレスがたまたま書き込み可能なことがあるため。
#[cfg(test)]
pub(crate) static TEST_OUTPUT_RANGES_NG: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

pub(crate) fn output_ranges_rw() -> bool {
    // 検査のプロセスにはth09.exeの .dataのページがないので設置の配線を通す検査では結果を上の変数で決める。
    #[cfg(test)]
    if TEST_OUTPUT_RANGES_NG.load(Ordering::SeqCst) {
        return false;
    }
    #[cfg(test)]
    if TEST_OUTPUT_RANGES_OK.load(Ordering::SeqCst) {
        return true;
    }
    OUTPUT_RANGES.iter().all(|&(s, e)| is_rw(s, e - s))
}

/// 確保と解放の入口のアセンブリのアドレス。`site`が`SITE_MALLOC`・`SITE_NEW`・`SITE_FREE`・`SITE_CALLOC`のどれでもなければ`None`。
pub(crate) fn rb_entry_address(site: usize) -> Option<u32> {
    let f: extern "C" fn() = match site {
        SITE_MALLOC => rb_malloc_entry,
        SITE_NEW => rb_new_entry,
        SITE_FREE => rb_free_entry,
        crate::rollback_play::SITE_CALLOC => rb_calloc_entry,
        _ => return None,
    };
    Some(f as *const () as usize as u32)
}

pub(crate) fn set_rb_trampoline(site: usize, addr: u32) {
    if site == crate::rollback_play::SITE_CALLOC {
        RB_CALLOC_TRAMP.store(addr, Ordering::SeqCst);
    } else if let Some(t) = ALLOC_TRAMPS.get(site) {
        t.store(addr, Ordering::SeqCst);
    }
}

fn virtual_alloc(bytes: u32) -> Option<u32> {
    // SAFETY: 新しい領域を予約してコミットするだけ（読み書き可能なページ。0で埋まっている）。
    let p = unsafe {
        VirtualAlloc(
            core::ptr::null(),
            bytes as usize,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    };
    (!p.is_null()).then_some(p as usize as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_only_game_code_outside_the_excluded_ranges() {
        let inside = GAME_CODE_START + 0x100;
        assert!(redirectable(inside, 0));
        assert!(
            redirectable(ALLOC_WRAP_RET, inside),
            "包みの中からは包みの呼び出し元で見る"
        );
        assert!(!redirectable(ALLOC_WRAP_RET, GAME_CODE_END + 0x10));
        assert!(
            !redirectable(GAME_CODE_END, 0),
            "ゲームのコードの外（D3DX など）"
        );
        assert!(!redirectable(GAME_CODE_START - 1, 0));
        for c in ROLLBACK_EXCLUDED_CALLERS {
            assert!(!redirectable(c.start, 0), "{}", c.why);
            assert!(!redirectable(ALLOC_WRAP_RET, c.end - 1), "{}", c.why);
        }
    }

    fn panicking_scan_handler(_this: u32) -> Option<i32> {
        panic!("検査: 走査のフックのパニック");
    }

    #[test]
    fn a_panicking_scan_handler_is_dropped_closes_the_net_and_asks_for_a_bye() {
        use crate::script_win::{NET_ON, NET_PANICKED, PANIC_BYES};
        use crate::stub::testkit::REAL_HOOK_TESTS;
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        NET_PANICKED.store(0, Ordering::SeqCst);
        NET_ON.store(1, Ordering::SeqCst);
        set_scan_handler(Some(panicking_scan_handler));
        let b0 = PANIC_BYES.load(Ordering::SeqCst);
        assert_eq!(rb_scan_wrapper(0), 1, "走査を呼び直さず 1 を返す");
        assert!(!scan_handler_is_set(), "フックを外さない");
        assert_eq!(NET_ON.load(Ordering::SeqCst), 0, "ネットワークを閉じない");
        assert_eq!(NET_PANICKED.load(Ordering::SeqCst), 1);
        assert_eq!(PANIC_BYES.load(Ordering::SeqCst), b0 + 1, "BYE を頼まない");
        NET_PANICKED.store(0, Ordering::SeqCst);
    }

    static SEEN_ECX: AtomicU32 = AtomicU32::new(0);
    static SCAN_CALLS: AtomicU32 = AtomicU32::new(0);

    // SAFETY（`#[unsafe(naked)]`）: 元の走査の代わり（検査だけ）。入った時のecxを書き、回数を1つ足し、eaxに0x1234を書き込み、ecx・edxを壊して`ret`する。
    #[unsafe(naked)]
    extern "C" fn fake_scan() {
        core::arch::naked_asm!(
            "mov dword ptr [{seen}], ecx",
            "inc dword ptr [{calls}]",
            "mov eax, 0x1234",
            "xor ecx, ecx",
            "xor edx, edx",
            "ret",
            seen = sym SEEN_ECX,
            calls = sym SCAN_CALLS,
        )
    }

    #[test]
    fn scan_entry_is_transparent_without_a_handler() {
        use crate::stub::testkit::{
            AFTER, PRE_ESP, REAL_HOOK_TESTS, REG_EAX, REG_EBP, REG_EBX, REG_ECX, REG_EDI,
            call_with_regs, fake_this_addr,
        };
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        SCAN_ORIGINAL.store(fake_scan as *const () as usize as u32, Ordering::SeqCst);
        SEEN_ECX.store(0, Ordering::SeqCst);
        SCAN_CALLS.store(0, Ordering::SeqCst);
        call_with_regs(rb_scan_entry as *const () as usize as u32);
        let after = |i: usize| AFTER[i].load(Ordering::SeqCst);
        assert_eq!(after(0), 0x1234, "元の走査の戻り値");
        assert_eq!(SEEN_ECX.load(Ordering::SeqCst), REG_ECX, "this");
        assert_eq!(SCAN_CALLS.load(Ordering::SeqCst), 1, "元の走査の回数");
        assert_eq!(after(3), REG_EBX);
        assert_eq!(after(4), fake_this_addr());
        assert_eq!(after(5), REG_EDI);
        assert_eq!(after(6), REG_EBP);
        assert_eq!(after(7), PRE_ESP.load(Ordering::SeqCst), "esp");
        assert_ne!(after(0), REG_EAX);
        SCAN_ORIGINAL.store(0, Ordering::SeqCst);
    }

    static HANDLER_THIS: AtomicU32 = AtomicU32::new(0);
    static HANDLER_HITS: AtomicU32 = AtomicU32::new(0);

    fn handler_takes(this: u32) -> Option<i32> {
        HANDLER_THIS.store(this, Ordering::SeqCst);
        HANDLER_HITS.fetch_add(1, Ordering::SeqCst);
        Some(0x77)
    }

    fn handler_passes(this: u32) -> Option<i32> {
        HANDLER_THIS.store(this, Ordering::SeqCst);
        HANDLER_HITS.fetch_add(1, Ordering::SeqCst);
        None
    }

    #[test]
    fn scan_entry_asks_the_play_handler_first() {
        use crate::stub::testkit::{AFTER, REAL_HOOK_TESTS, REG_ECX, call_with_regs};
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        SCAN_ORIGINAL.store(fake_scan as *const () as usize as u32, Ordering::SeqCst);
        HANDLER_HITS.store(0, Ordering::SeqCst);
        let entry = rb_scan_entry as *const () as usize as u32;

        set_scan_handler(Some(handler_takes));
        SEEN_ECX.store(0, Ordering::SeqCst);
        call_with_regs(entry);
        assert_eq!(AFTER[0].load(Ordering::SeqCst), 0x77, "差し替え先の戻り値");
        assert_eq!(
            SEEN_ECX.load(Ordering::SeqCst),
            0,
            "差し替え先が引き受けたのに元の走査も呼んだ"
        );
        assert_eq!(
            HANDLER_THIS.load(Ordering::SeqCst),
            REG_ECX,
            "差し替え先に this を渡していない"
        );

        set_scan_handler(Some(handler_passes));
        SCAN_CALLS.store(0, Ordering::SeqCst);
        call_with_regs(entry);
        assert_eq!(AFTER[0].load(Ordering::SeqCst), 0x1234, "元の走査の戻り値");
        assert_eq!(
            SEEN_ECX.load(Ordering::SeqCst),
            REG_ECX,
            "差し替え先が断ったのに元の走査を呼ばない"
        );
        assert_eq!(SCAN_CALLS.load(Ordering::SeqCst), 1, "元の走査の回数");

        set_scan_handler(None);
        call_with_regs(entry);
        assert_eq!(
            HANDLER_HITS.load(Ordering::SeqCst),
            2,
            "外した差し替え先に聞いた"
        );
        SCAN_ORIGINAL.store(0, Ordering::SeqCst);
    }

    static FAKE_FREE_LAST: AtomicU32 = AtomicU32::new(0);
    static FAKE_FREE_HITS: AtomicU32 = AtomicU32::new(0);

    extern "C" fn fake_free(ptr: u32) {
        FAKE_FREE_LAST.store(ptr, Ordering::SeqCst);
        FAKE_FREE_HITS.fetch_add(1, Ordering::SeqCst);
    }

    // SAFETY（`#[unsafe(naked)]`。検査だけ）: cdeclの関数（引数1つ）。受けた1つを積み直して解放の入口を呼び（ゲームの`call 0x47b163`と同じ形）、後始末して戻る。ebx・esi・edi・ebpは入口も`fake_free`も保つ（cdecl）。
    #[unsafe(naked)]
    extern "C" fn call_free_entry(_ptr: u32) {
        core::arch::naked_asm!(
            "push dword ptr [esp + 4]",
            "call {entry}",
            "add esp, 4",
            "ret",
            entry = sym rb_free_entry,
        )
    }

    #[test]
    fn free_entry_holds_only_old_outside_blocks_while_predicting() {
        use crate::stub::testkit::REAL_HOOK_TESTS;
        use windows_sys::Win32::System::Threading::GetCurrentThreadId;
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let saved = (
            RB_WATCH.load(Ordering::SeqCst),
            RB_HOLD_FREES.load(Ordering::SeqCst),
            ALLOC_MAIN_TID.load(Ordering::SeqCst),
            ALLOC_TRAMPS[SITE_FREE].load(Ordering::SeqCst),
            RB_BASE.load(Ordering::SeqCst),
            RB_END.load(Ordering::SeqCst),
        );
        ALLOC_TRAMPS[SITE_FREE].store(fake_free as *const () as usize as u32, Ordering::SeqCst);
        RB_BASE.store(0, Ordering::SeqCst);
        RB_END.store(0, Ordering::SeqCst);
        OUT_BORN.clear();
        HELD.clear();
        // SAFETY: 引数のない呼び出し。
        let me = unsafe { GetCurrentThreadId() };
        ALLOC_MAIN_TID.store(me, Ordering::SeqCst);
        let hits = || FAKE_FREE_HITS.load(Ordering::SeqCst);

        RB_WATCH.store(0, Ordering::SeqCst);
        RB_HOLD_FREES.store(1, Ordering::SeqCst);
        let h = hits();
        call_free_entry(0x0BAB_0FD8);
        assert_eq!(hits(), h + 1, "見張りの外で止めた");
        assert_eq!(FAKE_FREE_LAST.load(Ordering::SeqCst), 0x0BAB_0FD8);

        RB_WATCH.store(1, Ordering::SeqCst);
        RB_HOLD_FREES.store(0, Ordering::SeqCst);
        let (h, old) = (hits(), RB_OUT_FREES.load(Ordering::SeqCst));
        call_free_entry(0x0BAB_1050);
        assert_eq!(hits(), h + 1, "旗 0 で止めた");
        assert_eq!(RB_OUT_FREES.load(Ordering::SeqCst), old + 1);
        assert!(!freed_held(0x0BAB_1050));

        RB_HOLD_FREES.store(1, Ordering::SeqCst);
        let (h, held) = (hits(), RB_OUT_FREES_HELD.load(Ordering::SeqCst));
        call_free_entry(0x0BAB_2000);
        assert_eq!(hits(), h, "前からある塊を CRT へ渡した");
        assert_eq!(
            RB_OUT_FREES_HELD.load(Ordering::SeqCst),
            held + 1,
            "数えない"
        );
        assert!(freed_held(0x0BAB_2000), "記録しない");

        assert!(OUT_BORN.add(0x0BAB_3000));
        let h = hits();
        call_free_entry(0x0BAB_3000);
        assert_eq!(hits(), h + 1, "生まれた塊の解放を止めた");
        assert!(!freed_held(0x0BAB_3000));

        let h = hits();
        call_free_entry(0);
        assert_eq!(hits(), h + 1);

        clear_held();
        assert!(!freed_held(0x0BAB_2000), "記録が残った");

        let saved_pending = RB_PENDING.load(Ordering::SeqCst);
        RB_WATCH.store(0, Ordering::SeqCst);
        RB_PENDING.store(1, Ordering::SeqCst);
        let (h, stray) = (hits(), RB_STRAY_FREES.load(Ordering::SeqCst));
        call_free_entry(0x0BAB_4000);
        assert_eq!(hits(), h + 1, "書き戻し待ちの見張りの外で止めた");
        assert_eq!(RB_STRAY_FREES.load(Ordering::SeqCst), stray + 1, "数えない");
        assert!(!freed_held(0x0BAB_4000));
        RB_PENDING.store(0, Ordering::SeqCst);
        call_free_entry(0x0BAB_4000);
        assert_eq!(
            RB_STRAY_FREES.load(Ordering::SeqCst),
            stray + 1,
            "待ちでないのに数えた"
        );

        let saved_count = RB_STRAY_FREES.swap(0, Ordering::SeqCst);
        set_stray_refs(
            77,
            &[0x0BAB_4000],
            &[0x0BAB_5000],
            &[0x0BAB_9000, 0x0BAB_A000],
        );
        assert!(!body_freed(0x0BAB_9000), "解放の前に印が立っている");
        HELD.clear();
        assert!(HELD.add(0x0BAB_6000));
        RB_PENDING.store(1, Ordering::SeqCst);
        for p in [0x0BAB_4000, 0x0BAB_5000, 0x0BAB_6000, 0x0BAB_9000] {
            call_free_entry(p);
        }
        for _ in 0..12 {
            call_free_entry(0x0BAB_7000);
        }
        call_free_entry(0x0BAB_8000);
        RB_PENDING.store(0, Ordering::SeqCst);
        assert_eq!(RB_STRAY_FREES.load(Ordering::SeqCst), 17, "数えない");
        let (recs, n) = stray_recs();
        assert_eq!(n, STRAY_REC_CAP, "記録の数が上限でない");
        let entry = call_free_entry as *const () as usize as u32;
        for r in &recs[..n] {
            assert!(
                r.ret > entry && r.ret < entry + 32,
                "戻りアドレスが違う: {:#X}",
                r.ret
            );
            assert_eq!(r.frame, 77);
        }
        let by = |p: u32| recs[..n].iter().find(|r| r.ptr == p).copied();
        assert_eq!(by(0x0BAB_4000).map(|r| r.flags), Some(StrayRec::NODE));
        assert_eq!(by(0x0BAB_5000).map(|r| r.flags), Some(StrayRec::BLOCK));
        assert_eq!(by(0x0BAB_6000).map(|r| r.flags), Some(StrayRec::HELD));
        assert_eq!(by(0x0BAB_7000).map(|r| r.flags), Some(0));
        assert!(by(0x0BAB_8000).is_none(), "17 件目を記録した");
        assert_eq!(by(0x0BAB_9000).map(|r| r.flags), Some(StrayRec::BODY));
        assert!(body_freed(0x0BAB_9000), "解放が渡った本体に印が無い");
        assert!(!body_freed(0x0BAB_A000), "解放していない本体に印が立った");
        assert!(
            body_freed(0x0BAB_B000),
            "記録した覚えの無いアドレスを解放されていないと見なした"
        );
        RB_PENDING.store(1, Ordering::SeqCst);
        call_free_entry(0x0BAB_A000);
        RB_PENDING.store(0, Ordering::SeqCst);
        assert!(
            body_freed(0x0BAB_A000),
            "上限を越えた後の解放で印が立たない"
        );
        set_stray_refs(78, &[], &[], &[0x0BAB_9000, 0x0BAB_A000]);
        assert!(
            !body_freed(0x0BAB_9000) && !body_freed(0x0BAB_A000),
            "コピーし直しで印が消えない"
        );
        let n_before = RB_STRAY_FREES.load(Ordering::SeqCst);
        call_free_entry(0x0BAB_9000);
        call_free_entry(0x0BAB_C000);
        assert!(
            body_freed(0x0BAB_9000),
            "書き戻し待ちの前の解放で印が立たない"
        );
        assert!(!body_freed(0x0BAB_A000), "解放していない本体に印が立った");
        assert_eq!(
            RB_STRAY_FREES.load(Ordering::SeqCst),
            n_before,
            "書き戻し待ちの前の解放を数えた"
        );
        clear_stray_bodies();
        assert_eq!(STRAY_BODY_N.load(Ordering::SeqCst), 0, "表が空にならない");
        HELD.clear();
        set_stray_refs(0, &[], &[], &[]);
        RB_STRAY_FREES.store(saved_count, Ordering::SeqCst);
        RB_PENDING.store(saved_pending, Ordering::SeqCst);

        RB_WATCH.store(saved.0, Ordering::SeqCst);
        RB_HOLD_FREES.store(saved.1, Ordering::SeqCst);
        ALLOC_MAIN_TID.store(saved.2, Ordering::SeqCst);
        ALLOC_TRAMPS[SITE_FREE].store(saved.3, Ordering::SeqCst);
        RB_BASE.store(saved.4, Ordering::SeqCst);
        RB_END.store(saved.5, Ordering::SeqCst);
        OUT_BORN.clear();
    }

    static FAKE_CALLOC_ARGS: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];
    static FAKE_CALLOC_HITS: AtomicU32 = AtomicU32::new(0);

    extern "C" fn fake_calloc(num: u32, size: u32) -> u32 {
        FAKE_CALLOC_ARGS[0].store(num, Ordering::SeqCst);
        FAKE_CALLOC_ARGS[1].store(size, Ordering::SeqCst);
        FAKE_CALLOC_HITS.fetch_add(1, Ordering::SeqCst);
        0x0BAD_0000 + num * size
    }

    // SAFETY（`#[unsafe(naked)]`。検査だけ）: cdeclの関数（引数2つ）。受けた2つを積み直してcallocの入口を呼び、後始末して戻る。
    #[unsafe(naked)]
    extern "C" fn call_calloc_entry(_num: u32, _size: u32) -> u32 {
        core::arch::naked_asm!(
            "push dword ptr [esp + 8]",
            "push dword ptr [esp + 8]",
            "call {entry}",
            "add esp, 8",
            "ret",
            entry = sym rb_calloc_entry,
        )
    }

    #[test]
    fn calloc_entry_counts_only_on_the_game_thread_while_watching() {
        use crate::stub::testkit::REAL_HOOK_TESTS;
        use windows_sys::Win32::System::Threading::GetCurrentThreadId;
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let saved = (
            RB_WATCH.load(Ordering::SeqCst),
            ALLOC_MAIN_TID.load(Ordering::SeqCst),
            RB_CALLOC_TRAMP.load(Ordering::SeqCst),
        );
        RB_CALLOC_TRAMP.store(fake_calloc as *const () as usize as u32, Ordering::SeqCst);
        OUT_BORN.clear();
        // SAFETY: 引数のない呼び出し。
        let me = unsafe { GetCurrentThreadId() };
        let counts = || {
            (
                RB_OUT_ALLOCS.load(Ordering::SeqCst),
                RB_OUT_CALLOCS.load(Ordering::SeqCst),
            )
        };

        RB_WATCH.store(0, Ordering::SeqCst);
        ALLOC_MAIN_TID.store(me, Ordering::SeqCst);
        let c0 = counts();
        assert_eq!(call_calloc_entry(3, 5), 0x0BAD_0000 + 15);
        assert_eq!(
            (
                FAKE_CALLOC_ARGS[0].load(Ordering::SeqCst),
                FAKE_CALLOC_ARGS[1].load(Ordering::SeqCst)
            ),
            (3, 5)
        );
        assert_eq!(counts(), c0, "見張りの外で数えた");
        assert_eq!(OUT_BORN.len(), 0);

        RB_WATCH.store(1, Ordering::SeqCst);
        let hits = FAKE_CALLOC_HITS.load(Ordering::SeqCst);
        let p = call_calloc_entry(4, 6);
        assert_eq!(p, 0x0BAD_0000 + 24, "戻り値を替えた");
        assert_eq!(
            (
                FAKE_CALLOC_ARGS[0].load(Ordering::SeqCst),
                FAKE_CALLOC_ARGS[1].load(Ordering::SeqCst)
            ),
            (4, 6),
            "個数と大きさの並び"
        );
        assert_eq!(
            FAKE_CALLOC_HITS.load(Ordering::SeqCst),
            hits + 1,
            "元の calloc を 1 回だけ呼ぶ"
        );
        assert_eq!(counts(), (c0.0 + 1, c0.1 + 1), "見張りの間に数えない");
        assert!(OUT_BORN.take(p), "アドレスを記録していない");

        ALLOC_MAIN_TID.store(me.wrapping_add(1), Ordering::SeqCst);
        let c1 = counts();
        assert_eq!(call_calloc_entry(2, 2), 0x0BAD_0000 + 4);
        assert_eq!(counts(), c1, "別のスレッドで数えた");
        assert_eq!(OUT_BORN.len(), 0);

        RB_WATCH.store(saved.0, Ordering::SeqCst);
        ALLOC_MAIN_TID.store(saved.1, Ordering::SeqCst);
        RB_CALLOC_TRAMP.store(saved.2, Ordering::SeqCst);
    }

    struct RbEntries;

    impl crate::alloc_sites::EntryHost for RbEntries {
        fn entry_address(&self, site: usize) -> u32 {
            rb_entry_address(site).expect("入口がある")
        }
        fn set_trampoline(&mut self, site: usize, addr: u32) {
            set_rb_trampoline(site, addr);
        }
    }

    static NEW_MODE: AtomicU32 = AtomicU32::new(0x1234_5678);

    #[inline(never)]
    fn call_cdecl(addr: u32, a: u32, b: u32) -> u32 {
        // SAFETY: 下の検査が書いた合成の関数（cdecl。引数は多くて2つ・戻り値u32）。detourの後も同じ働き。
        let f: extern "C" fn(u32, u32) -> u32 = unsafe { core::mem::transmute(addr as usize) };
        f(a, b)
    }

    #[test]
    fn the_entries_keep_the_stolen_instructions_working_through_a_real_detour() {
        use crate::alloc_sites::SiteDetourEnv;
        use crate::hook_win::RealHook;
        use crate::rollback_play::SITE_CALLOC;
        use crate::sites::SiteDef;
        use crate::stub::testkit::REAL_HOOK_TESTS;
        use crate::th09_addr::{ALLOC_SITES, CALLOC_SITES};
        use windows_sys::Win32::System::Memory::{
            MEM_RELEASE, PAGE_EXECUTE_READ, VirtualFree, VirtualProtect,
        };
        use windows_sys::Win32::System::Threading::GetCurrentThreadId;
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let statics = [
            &RB_REDIRECT,
            &RB_WATCH,
            &RB_HOLD_FREES,
            &RB_PENDING,
            &RB_BASE,
            &RB_END,
            &ALLOC_MAIN_TID,
            &RB_CALLOC_TRAMP,
            &ALLOC_TRAMPS[SITE_MALLOC],
            &ALLOC_TRAMPS[SITE_NEW],
            &ALLOC_TRAMPS[SITE_FREE],
        ];
        let saved = statics.map(|s| s.swap(0, Ordering::SeqCst));

        // トランポリンに移す命令は表の行と同じ形にする。残りは積んだ値を戻り値にして戻る。mallocの絶対アドレスだけは検査の変数に替える。
        let mut head = ALLOC_SITES[SITE_MALLOC].expected.to_vec();
        head[2..6].copy_from_slice(&(NEW_MODE.as_ptr() as usize as u32).to_le_bytes());
        let one: &[u8] = &[0x58, 0xC3]; // pop eax; ret
        let two: &[u8] = &[0x58, 0x59, 0xC3]; // pop eax; pop ecx; ret
        type Row<'a> = (usize, &'a SiteDef, Vec<u8>, &'a [u8], u32);
        let rows: [Row; 4] = [
            (
                SITE_MALLOC,
                &ALLOC_SITES[SITE_MALLOC],
                head,
                one,
                0x1234_5678,
            ),
            (
                SITE_NEW,
                &ALLOC_SITES[SITE_NEW],
                ALLOC_SITES[SITE_NEW].expected.to_vec(),
                two,
                35,
            ),
            (
                SITE_FREE,
                &ALLOC_SITES[SITE_FREE],
                ALLOC_SITES[SITE_FREE].expected.to_vec(),
                two,
                0x0049_53F0,
            ),
            (
                SITE_CALLOC,
                &CALLOC_SITES[0],
                CALLOC_SITES[0].expected.to_vec(),
                two,
                0x0049_5640,
            ),
        ];
        let page = alloc_pages(4096).expect("検査のページ");
        let at = |i: usize| page + i as u32 * 0x40;
        for (i, (_, _, head, tail, _)) in rows.iter().enumerate() {
            for (k, &b) in head.iter().chain(tail.iter()).enumerate() {
                // SAFETY: いま確保した読み書きのできるページの中。
                unsafe { ((at(i) as usize + k) as *mut u8).write_volatile(b) };
            }
        }
        let mut old = 0;
        // SAFETY: いま確保したページの保護を変えるだけ。
        let ok =
            unsafe { VirtualProtect(page as usize as *const _, 4096, PAGE_EXECUTE_READ, &mut old) };
        assert_ne!(ok, 0);

        let draw = crate::draw::DRAW_TRAMPOLINE.load(Ordering::SeqCst);
        for (i, (site, def, head, _, want)) in rows.iter().enumerate() {
            assert_eq!(call_cdecl(at(i), 35, 1), *want, "{}: detour の前", def.name);
            let local = SiteDef {
                name: def.name,
                addr: at(i),
                expected: Box::leak(head.clone().into_boxed_slice()),
                kind: def.kind,
                source: "検査の領域",
            };
            let mut real = RealHook::new();
            let mut env = SiteDetourEnv {
                inner: &mut real,
                host: &mut RbEntries,
                site: *site,
            };
            let r = crate::detour::install_detour(&mut env, &local, &[]);
            assert!(r.written(), "{}: {r:?}", def.name);
        }
        assert_eq!(
            crate::draw::DRAW_TRAMPOLINE.load(Ordering::SeqCst),
            draw,
            "描画の入口のトランポリンを書き換えた"
        );
        let tramps = [
            ALLOC_TRAMPS[SITE_MALLOC].load(Ordering::SeqCst),
            ALLOC_TRAMPS[SITE_NEW].load(Ordering::SeqCst),
            ALLOC_TRAMPS[SITE_FREE].load(Ordering::SeqCst),
            RB_CALLOC_TRAMP.load(Ordering::SeqCst),
        ];
        assert!(tramps.iter().all(|&t| t != 0), "{tramps:X?}");

        // SAFETY: 引数のない呼び出し。
        let me = unsafe { GetCurrentThreadId() };
        let counts = || {
            (
                RB_OUT_ALLOCS.load(Ordering::SeqCst),
                RB_OUT_FREES_BORN.load(Ordering::SeqCst),
            )
        };
        // 素通し → 向け先と監視を有効にした別のスレッド → 同じくゲームのスレッド（ここはゲームのコードでないのでCRTへ回る）。
        for (on, tid, counted) in [(0, me, 0), (1, me.wrapping_add(1), 0), (1, me, 1)] {
            RB_REDIRECT.store(on, Ordering::SeqCst);
            RB_WATCH.store(on, Ordering::SeqCst);
            ALLOC_MAIN_TID.store(tid, Ordering::SeqCst);
            OUT_BORN.clear();
            let c0 = counts();
            for (i, (_, def, _, _, want)) in rows.iter().enumerate() {
                assert_eq!(
                    call_cdecl(at(i), 35, 1),
                    *want,
                    "{}: 向け先 {on}・ゲームのスレッド {}",
                    def.name,
                    tid == me
                );
            }
            let c1 = counts();
            assert_eq!(
                (c1.0 - c0.0, c1.1 - c0.1),
                (3 * counted, counted),
                "確保 3 回と、op_new が返した 35 の解放の数え"
            );
            for p in [0x1234_5678, 0x0049_5640] {
                assert_eq!(OUT_BORN.contains(p), counted == 1, "{p:#x} の記録");
            }
        }

        OUT_BORN.clear();
        for (s, v) in statics.iter().zip(saved) {
            s.store(v, Ordering::SeqCst);
        }
        for a in tramps.into_iter().chain([page]) {
            // SAFETY: この検査が確保したページを1回ずつ返す。飛んでくる命令はこのページの中だけで、以後は呼ばない。
            unsafe { VirtualFree(a as usize as *mut _, 0, MEM_RELEASE) };
        }
    }

    #[test]
    fn arena_use_follows_the_highest_top_the_full_allocs_and_the_foreign_frees() {
        use crate::stub::testkit::REAL_HOOK_TESTS;
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        const BYTES: u32 = 64 << 10;
        let ret = GAME_CODE_START + 0x100;
        let u0 = arena_use();
        place_play_arena(BYTES).expect("領域を設定できる");
        assert_eq!(arena_use().size, BYTES);

        let first = rb_alloc(ret, 0, 1000);
        assert!(in_arena(first));
        let one = arena_use().top_max;
        assert_eq!(one, arena_top(), "確保で進まない");
        let second = rb_alloc(ret, 0, 5000);
        assert!(in_arena(second));
        let two = arena_use().top_max;
        assert!(two > one, "2回目の確保で進まない");
        assert_eq!(two, arena_top());

        // 書き戻しと同じ形で`top`を戻す。
        // SAFETY: 領域を設定したのはこの検査。ロックの中なのでほかのスレッドは触らない。
        unsafe { (*ARENA.0.get()).as_mut() }.expect("ある").state = ArenaState::new();
        assert!(in_arena(rb_alloc(ret, 0, 16)));
        assert!(arena_top() < two);
        assert_eq!(arena_use().top_max, two, "書き戻しで最大が下がった");

        assert_eq!(rb_alloc(ret, 0, BYTES), 0, "入らない確保を割り当てた");
        rb_free(first, 0);
        rb_free(second, 0);
        let u = arena_use();
        assert_eq!(u.full, u0.full + 1);
        assert_eq!(u.foreign_frees, u0.foreign_frees + 2);
        assert_eq!(u.top_max, two, "断った確保で進んだ");

        // SAFETY: 上と同じ。
        unsafe { *ARENA.0.get() = None };
        RB_BASE.store(0, Ordering::SeqCst);
        RB_END.store(0, Ordering::SeqCst);
        RB_ARENA_TOP_MAX.store(u0.top_max, Ordering::SeqCst);
    }

    #[test]
    fn arena_use_carries_the_refused_and_the_unzeroed_frees() {
        use crate::stub::testkit::REAL_HOOK_TESTS;
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        const BYTES: u32 = 64 << 10;
        let u0 = arena_use();
        let base = place_play_arena(BYTES).expect("領域を設定できる");
        rb_free(base + 0x100, 1);
        {
            // SAFETY: 領域を設定したのはこの検査。ロックの中なのでほかのスレッドは触らない。
            let a = unsafe { (*ARENA.0.get()).as_mut() }.expect("ある");
            a.mem.zero(BYTES - 8, 16);
            a.mem.zero(BYTES - 8, 16);
        }
        let u = arena_use();
        assert_eq!(u.bad_frees, u0.bad_frees + 1);
        // `RawMem::zero`の検査が同時に数えうるので下限だけを見る。
        assert!(u.unzeroed >= u0.unzeroed + 2);

        // SAFETY: 上と同じ。
        unsafe { *ARENA.0.get() = None };
        RB_BASE.store(0, Ordering::SeqCst);
        RB_END.store(0, Ordering::SeqCst);
    }

    #[test]
    fn rw_check_accepts_heap_and_refuses_code_and_holes() {
        let v = vec![0u8; 3 * 4096];
        assert!(is_rw(v.as_ptr() as usize as u32, v.len() as u32));
        let f: fn() = redirect_only_game_code_outside_the_excluded_ranges;
        let code = f as *const () as usize as u32;
        assert!(!is_rw(code, 16), "コードの頁は書けない");
        assert!(!is_rw(0x0000_1000, 16), "確保していないアドレス");
        assert!(is_rw(0, 0));
    }

    #[test]
    fn raw_arena_free_zeroes_without_allocating() {
        const GUARD: u32 = 0xA5A5_A5A5;
        let mut backing = vec![GUARD; 16 + (1 << 14) + 16];
        let base = backing[16..].as_mut_ptr() as usize as u32;
        for w in &mut backing[16..16 + (1 << 14)] {
            *w = 0;
        }
        let mut mem = RawMem { base, len: 1 << 16 };
        let mut st = ArenaState::new();
        let sizes = [676u32, 40, 7224, 100, 676, 3000, 16, 1024];
        let mut live: Vec<(u32, u32)> = Vec::with_capacity(sizes.len());
        let a0 = crate::test_alloc::count();
        for round in 0..200u32 {
            for &n in &sizes {
                let p = st.alloc_tagged(&mut mem, n, 0x0040_CB17).expect("入る");
                for off in (p..p + higanr_core::arena::class_bytes(
                    higanr_core::arena::class_of(n).expect("サイズクラスがある"),
                ))
                    .step_by(4)
                {
                    mem.write(off, 0xDEAD_0000 | round);
                }
                live.push((p, n));
            }
            for (p, _) in live.drain(..) {
                st.free(&mut mem, p).expect("解放できる");
            }
        }
        let a1 = crate::test_alloc::count();
        assert_eq!(
            a1, a0,
            "ゲームのスレッドの経路（確保・解放）でヒープを確保した"
        );
        assert_eq!(st.live_blocks, 0);
        let mut at = 0u32;
        while at < st.top {
            let c = mem.read(at + 4) as usize;
            let payload = higanr_core::arena::class_bytes(c);
            for off in (at + higanr_core::arena::HEADER..at + higanr_core::arena::HEADER + payload)
                .step_by(4)
            {
                assert_eq!(
                    mem.read(off),
                    0,
                    "空きの塊 {at:#x} の +{} が残っている",
                    off - at
                );
            }
            assert_eq!(
                st.free(&mut mem, at + higanr_core::arena::HEADER),
                Err(higanr_core::arena::FreeError::NotInUse),
                "使っている塊 {at:#x} が残っている"
            );
            at += higanr_core::arena::HEADER + payload;
        }
        assert_eq!(at, st.top, "塊の並びが top で終わらない");
        assert!(
            backing[..16].iter().all(|&w| w == GUARD),
            "領域の前を書いた"
        );
        assert!(
            backing[16 + (1 << 14)..].iter().all(|&w| w == GUARD),
            "領域の後を書いた"
        );
        mem.write(mem.len - 4, 0x1111);
        let unz = RB_UNZEROED.load(Ordering::Relaxed);
        mem.zero(mem.len - 8, 16);
        assert_eq!(mem.read(mem.len - 4), 0x1111, "領域を越える範囲を書いた");
        assert!(
            RB_UNZEROED.load(Ordering::Relaxed) > unz,
            "範囲外の zero を数えていない"
        );
        let tight = st.top;
        for w in &mut backing[16..] {
            *w = GUARD;
        }
        for w in &mut backing[16..16 + (tight / 4) as usize] {
            *w = 0;
        }
        let mut mem = RawMem { base, len: tight };
        let mut st = ArenaState::new();
        let ps: Vec<u32> = sizes
            .iter()
            .map(|&n| st.alloc_tagged(&mut mem, n, 1).expect("入る"))
            .collect();
        assert_eq!(st.top, tight, "前提: 同じ確保の列は同じ大きさになる");
        for p in ps {
            st.free(&mut mem, p).expect("解放できる");
        }
        assert!(
            backing[16 + (tight / 4) as usize..]
                .iter()
                .all(|&w| w == GUARD),
            "領域の終わりの先を書いた"
        );
    }
}
