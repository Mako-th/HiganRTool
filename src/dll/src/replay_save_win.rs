//! リプレイの自動保存のうち、ゲームのメモリ・保存関数の呼び出し・Win32を扱う層。いつ保存するかの判断は`replay_save.rs`。
//! `HiganRTool.ini`の`[replay]`に`enable = 1`があるときだけ`arm`が有効にする。
//!
//! - ゲームのスレッド（`on_tick`）: 入力の処理から毎tick呼ばれる。状態（`DRIVER`）に触るのはこのスレッドだけなのでロックは必ず取れて待たない
//! - ゲームのメモリ（`RealSaveIo`）: 値を読み書きし、保存関数を呼ぶ。呼び出しはアセンブリのトランポリン`save_call`を通し、そこでゲームの見積もりの誤りを避ける
//! - 保管庫のスレッド（`arm`が作る）: 保存先のファイルを準備する。Win32の部分が`RealVaultOs`。保存関数と同じ`CreateFileA`でパスを開き、確保したファイルと同じかどうかを調べる

#[cfg(not(target_arch = "x86"))]
compile_error!(
    "replay_save_win.rs は 32 ビット（i686）専用（保存関数の呼び出しと 32 ビットのアドレスを前提にしている）"
);

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use higanr_core::ansi::Ansi;
use higanr_core::autosave::{self, ChargeSync, NAME_BUF};
use higanr_core::handshake::Name;
use higanr_core::log_scrub::{Scrub, ScrubWrite};
use higanr_core::replay::Timestamp;
use higanr_core::replay_playcheck::{HEADER_DATE_OFFSET, HEADER_FIELD_LEN, HEADER_NAME_OFFSET};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileA, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, GetFileInformationByHandle,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::menu_watch::MemRead;
use crate::menu_watch_win::OwnProcess;
use crate::names::{LocalTime, is_same_or_inside, side_file_name};
use crate::net_config::NetSettings;
use crate::netplay::NetPlay;
use crate::pacing_win;
use crate::replay_save::{
    CHAIN_LIMIT, CallOut, Driver, EstimateReal, Handoff, LOG_SUFFIX, NameEnv, NetView, Outcome,
    RNG_BYTES, STAGES, SaveIo, VaultOs, WORKER_PERIOD_MS, Watching, Worker, read_sides,
};
use crate::replay_watch::HeaderIdent;
use crate::th09_addr::{
    COMPLETED_ROUNDS, EXE_DIR, EXE_DIR_LEN, GAME_MODE, LOADING, MATCH_END_MENU, OPT_CHARGE,
    OPTIONS_COPY_PTR, P1_PLAYER_PTR, P1_STATS_PTR, P1_WINS, P2_PLAYER_PTR, P2_STATS_PTR, P2_WINS,
    REPLAY_HEADER_CHARGE, REPLAY_HEADER_PTR, REPLAY_HEADER_STAGE_FLAGS, REPLAY_MANAGER_PTR,
    REPLAY_MODE, REPLAY_NODE_NEXT, REPLAY_SAVE_FN, REPLAY_SAVE_FRAME_SHIFT, REPLAY_SAVE_SIG,
    REPLAY_STAGE_NODES, REPLAY_STAGE_STRIDE, RNG_ADDR, ROUND_FRAMES, ROUNDS_REQUIRED,
    SAVE_EST_BASE_SITE, SAVE_EST_FLAGS_EBP, SAVE_EST_PER_CHUNK, SAVE_EST_PER_STAGE, SUP_SCENE_CUR,
    SUP_SCENE_REQ, SUPERVISOR,
};
use crate::trial_summary::ReplayFacts;
use crate::win::{self, read_own_into, read_own_memory};
use higanr_core::replay_rounds::Boundary;

/// 自動保存が有効かどうか。`arm`がアドレスを保存して保管庫のスレッドを作った後に1にする。パニックを受けたら0に戻す。
pub static ARMED: AtomicU32 = AtomicU32::new(0);
pub static PANICKED: AtomicU32 = AtomicU32::new(0);
pub static HANDOFF: Handoff = Handoff::new();
/// ゲームのスレッドの状態。触るのはゲームのスレッドの`on_tick`だけ（`try_lock`で取れなければ何もしない）。
static DRIVER: Mutex<Driver> = Mutex::new(Driver::new());
/// QueryPerformanceFrequencyの値。`arm`が設定する。0なら所要時間は0と書く。
static QPC_FREQ: AtomicU64 = AtomicU64::new(0);
/// 今のマッチで保存関数を呼んだかどうか。`on_tick`が毎tick`Driver::saved_this_seg`からコピーする。ロックを取らずに読めるようにするため。
static SEG_SAVED: AtomicU32 = AtomicU32::new(0);

/// ゲームのスレッドが直接読むアドレス。`arm`が読み取れることを検証してから保存する。検査では自分の静的変数を指す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaveAddrs {
    pub supervisor: u32,
    pub menu_flag: u32,
    pub loading: u32,
    pub game_mode: u32,
    pub manager_ptr: u32,
    /// 1Pの勝ち数・2Pの勝ち数・勝ちに要る数。
    pub wins: [u32; 3],
    pub rng: u32,
    pub save_fn: u32,
    pub est_base_site: u32,
    /// 終わったラウンドの数と、今のラウンドが始まってからのフレーム数。
    pub completed_rounds: u32,
    pub round_frames: u32,
    /// 1P・2PのPlayerへのポインタと、スコアを持つブロックへのポインタが入っているアドレス。直接読むのはポインタだけ。先は例外を出さない読み方でたどる。
    pub players: [u32; 2],
    pub stats: [u32; 2],
    /// ゲームのオプションのコピーへのポインタが入っているアドレス。コピーの`+0xB4` / `+0xB5`が今のマッチの1P / 2Pのチャージ型。
    /// 直接読むのはポインタだけ。先は例外を出さない読み方でたどる。
    pub options_copy: u32,
}

const ADDR_WORDS: usize = 18;
static ADDRS: [AtomicU32; ADDR_WORDS] = [const { AtomicU32::new(0) }; ADDR_WORDS];

impl SaveAddrs {
    pub fn th09() -> SaveAddrs {
        SaveAddrs {
            supervisor: SUPERVISOR,
            menu_flag: MATCH_END_MENU,
            loading: LOADING,
            game_mode: GAME_MODE,
            manager_ptr: REPLAY_MANAGER_PTR,
            wins: [P1_WINS, P2_WINS, ROUNDS_REQUIRED],
            rng: RNG_ADDR,
            save_fn: REPLAY_SAVE_FN,
            est_base_site: SAVE_EST_BASE_SITE,
            completed_rounds: COMPLETED_ROUNDS,
            round_frames: ROUND_FRAMES,
            players: [P1_PLAYER_PTR, P2_PLAYER_PTR],
            stats: [P1_STATS_PTR, P2_STATS_PTR],
            options_copy: OPTIONS_COPY_PTR,
        }
    }

    pub fn direct_ranges(&self) -> [(u32, u32); 18] {
        [
            (self.supervisor.wrapping_add(SUP_SCENE_CUR), 4),
            (self.supervisor.wrapping_add(SUP_SCENE_REQ), 4),
            (self.menu_flag, 1),
            (self.loading, 4),
            (self.game_mode, 4),
            (self.manager_ptr, 4),
            (self.wins[0], 4),
            (self.wins[1], 4),
            (self.wins[2], 4),
            (self.rng, RNG_BYTES as u32),
            (self.est_base_site, 5),
            (self.completed_rounds, 4),
            (self.round_frames, 4),
            (self.players[0], 4),
            (self.players[1], 4),
            (self.stats[0], 4),
            (self.stats[1], 4),
            (self.options_copy, 4),
        ]
    }

    /// 直接読むアドレスが全部読み取れるかを検証する。
    pub fn check_readable(&self) -> Result<(), String> {
        for (addr, len) in self.direct_ranges() {
            if read_own_memory(addr, len as usize).is_none() {
                return Err(format!(
                    "直接読むアドレス 0x{addr:08X}（{len} バイト）が読み取り不能"
                ));
            }
        }
        Ok(())
    }

    fn words(&self) -> [u32; ADDR_WORDS] {
        [
            self.supervisor,
            self.menu_flag,
            self.loading,
            self.game_mode,
            self.manager_ptr,
            self.wins[0],
            self.wins[1],
            self.wins[2],
            self.rng,
            self.save_fn,
            self.est_base_site,
            self.completed_rounds,
            self.round_frames,
            self.players[0],
            self.players[1],
            self.stats[0],
            self.stats[1],
            self.options_copy,
        ]
    }

    fn store(&self) {
        for (a, v) in ADDRS.iter().zip(self.words()) {
            a.store(v, Ordering::SeqCst);
        }
    }

    fn load() -> SaveAddrs {
        Self::from_words(core::array::from_fn(|i| ADDRS[i].load(Ordering::Acquire)))
    }

    /// `words`の逆。
    fn from_words(w: [u32; ADDR_WORDS]) -> SaveAddrs {
        SaveAddrs {
            supervisor: w[0],
            menu_flag: w[1],
            loading: w[2],
            game_mode: w[3],
            manager_ptr: w[4],
            wins: [w[5], w[6], w[7]],
            rng: w[8],
            save_fn: w[9],
            est_base_site: w[10],
            completed_rounds: w[11],
            round_frames: w[12],
            players: [w[13], w[14]],
            stats: [w[15], w[16]],
            options_copy: w[17],
        }
    }
}

pub fn armed() -> bool {
    ARMED.load(Ordering::Acquire) != 0
}

/// 自動保存の数（試験のまとめの「自動保存」の行。有効にしていなければ全部0）。
pub fn facts() -> ReplayFacts {
    let o = HANDOFF.outcome_counts();
    ReplayFacts {
        attempts: HANDOFF.attempts(),
        saved: o[Outcome::Saved as usize],
        not_called: o[Outcome::NotCalled as usize],
        empty_file: o[Outcome::EmptyFile as usize],
        mark_failed: o[Outcome::MarkFailed as usize],
        prep_failed: o[Outcome::PrepFailed as usize],
        panicked: PANICKED.load(Ordering::Relaxed) != 0,
    }
}

/// 入力の処理からゲームのスレッドで毎tick呼ばれる。
/// `np`: ネットワークが動いているときのセッション / `watching`: 観戦者かどうかと、観戦しているマッチの2人の名前
pub fn on_tick(np: Option<&NetPlay>, watching: Watching) {
    with_driver(|d, io| {
        d.tick_watching(&HANDOFF, io, np.and_then(NetView::of), watching);
        SEG_SAVED.store(u32::from(d.saved_this_seg()), Ordering::Relaxed);
    });
}

/// 自動保存が有効なら`DRIVER`を取って`f`を呼ぶ（ゲームのスレッド用）。無効ならアトミック変数を1つ読むだけで戻る。
/// `f`のパニックは外へ出さず自動保存だけを止める。台本とネットワークは続ける。
fn with_driver(f: impl FnOnce(&mut Driver, &mut RealSaveIo)) {
    if ARMED.load(Ordering::Acquire) == 0 {
        return;
    }
    let r = catch_unwind(AssertUnwindSafe(|| {
        let Ok(mut d) = DRIVER.try_lock() else {
            return;
        };
        let mut io = RealSaveIo {
            a: SaveAddrs::load(),
        };
        f(&mut d, &mut io);
    }));
    if r.is_err() {
        SEG_SAVED.store(0, Ordering::Relaxed);
        stop_after_panic();
    }
}

fn stop_after_panic() {
    ARMED.store(0, Ordering::SeqCst);
    PANICKED.store(1, Ordering::SeqCst);
}

#[cfg(test)]
thread_local! {
    /// 検査の入口: このスレッドで`on_confirmed_tick`が呼ばれた回数（`GameWindow::tick`の配線を見る。検査はスレッドごとに走る）。
    static CONFIRMED_HOOK_CALLS: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn confirmed_hook_calls() -> u32 {
    CONFIRMED_HOOK_CALLS.with(core::cell::Cell::get)
}

/// rollbackで確定したtickの直後に`GameWindow::tick`がゲームのスレッドで呼ぶ。ラウンドの境目の値をそのtickの状態のまま読む。
/// `on_tick`が終わった後にしか呼ばれないので`DRIVER`のロックは取れる。
pub fn on_confirmed_tick() {
    #[cfg(test)]
    CONFIRMED_HOOK_CALLS.with(|c| c.set(c.get() + 1));
    with_driver(|d, io| d.note_confirmed_tick(io));
}

/// 今のマッチで自動保存が保存関数を呼んだかどうか。
/// 自動保存が無効なとき・パニックで止めた後・準備が間に合わないなどの理由で呼ばなかったときはfalse。
/// 同じtickの`on_tick`より後に読む。
pub fn saved_this_seg() -> bool {
    ARMED.load(Ordering::Acquire) != 0 && SEG_SAVED.load(Ordering::Relaxed) != 0
}

/// 検査の入口: `ARMED`と`SEG_SAVED`を直接設定する。`REAL_HOOK_TESTS`のロックを持つ間だけ呼び、戻すときは両方false。
#[cfg(test)]
pub(crate) fn set_seg_saved_for_test(armed: bool, saved: bool) {
    SEG_SAVED.store(u32::from(saved), Ordering::SeqCst);
    ARMED.store(u32::from(armed), Ordering::SeqCst);
}

/// `[addr, addr + N)`を1バイトずつ直接読む。
/// 渡してよいのは、`arm`が読み取れることを検証した`SaveAddrs::direct_ranges`の範囲（th09.exeの .dataと .text）と、保存関数の先頭の12バイトだけ。
fn rd<const N: usize>(addr: u32) -> [u8; N] {
    core::array::from_fn(|i| {
        // SAFETY: 呼び出し元が`arm`が検証した範囲のアドレスだけを渡す。volatileはゲームのスレッドが書き換えるフィールドの読みをコンパイラにまとめさせないため。
        unsafe { core::ptr::read_volatile((addr as usize + i) as *const u8) }
    })
}

fn rd_u32(addr: u32) -> u32 {
    u32::from_le_bytes(rd::<4>(addr))
}

fn to_timestamp(t: LocalTime) -> Timestamp {
    let b = |v: u16| u8::try_from(v).unwrap_or(u8::MAX);
    Timestamp {
        year: t.year,
        month: b(t.month),
        day: b(t.day),
        hour: b(t.hour),
        minute: b(t.minute),
        second: b(t.second),
    }
}

fn qpc_now_us() -> u64 {
    higanr_core::pacing::ticks_to_us_floor(pacing_win::qpc(), QPC_FREQ.load(Ordering::Relaxed))
}

pub struct RealSaveIo {
    pub a: SaveAddrs,
}

impl SaveIo for RealSaveIo {
    fn scenes(&mut self) -> (u32, u32) {
        (
            rd_u32(self.a.supervisor.wrapping_add(SUP_SCENE_CUR)),
            rd_u32(self.a.supervisor.wrapping_add(SUP_SCENE_REQ)),
        )
    }
    fn menu_flag(&mut self) -> u8 {
        rd::<1>(self.a.menu_flag)[0]
    }
    fn loading(&mut self) -> u32 {
        rd_u32(self.a.loading)
    }
    fn game_mode(&mut self) -> u32 {
        rd_u32(self.a.game_mode)
    }
    fn replay_manager(&mut self) -> u32 {
        rd_u32(self.a.manager_ptr)
    }
    fn replay_mode(&mut self, rm: u32) -> Option<u32> {
        OwnProcess.u32_at(rm.checked_add(REPLAY_MODE)?)
    }
    fn replay_ident(&mut self, rm: u32) -> Option<HeaderIdent> {
        let hdr = OwnProcess.u32_at(rm.checked_add(REPLAY_HEADER_PTR)?)?;
        if hdr == 0 {
            return None;
        }
        // 確保しない・例外を出さない読み方だけを使う（ゲームのスレッド）。
        let mut id = HeaderIdent {
            date: [0; HEADER_FIELD_LEN],
            name: [0; HEADER_FIELD_LEN],
        };
        let date_at = hdr.checked_add(HEADER_DATE_OFFSET as u32)?;
        let name_at = hdr.checked_add(HEADER_NAME_OFFSET as u32)?;
        (read_own_into(date_at, &mut id.date) && read_own_into(name_at, &mut id.name)).then_some(id)
    }
    fn signature_ok(&mut self) -> bool {
        rd::<12>(self.a.save_fn) == REPLAY_SAVE_SIG
    }
    fn estimate_real(&mut self, rm: u32) -> Option<EstimateReal> {
        let site = rd::<5>(self.a.est_base_site);
        if site[0] != 0xB9 {
            return None;
        }
        let base = u32::from_le_bytes([site[1], site[2], site[3], site[4]]);
        let mut m = OwnProcess;
        let hdr = m.u32_at(rm.checked_add(REPLAY_HEADER_PTR)?)?;
        if hdr == 0 {
            return None;
        }
        let mut flags = [0u32; STAGES];
        for i in 0..STAGES as u32 {
            let at = hdr.checked_add(REPLAY_HEADER_STAGE_FLAGS + 4 * i)?;
            flags[i as usize] = m.u32_at(at)?;
        }
        let chunks = count_chunks(&mut m, rm)?;
        Some(EstimateReal {
            base,
            flags,
            chunks,
        })
    }
    fn wins(&mut self) -> [u32; 3] {
        self.a.wins.map(rd_u32)
    }
    fn read_rng(&mut self) -> [u8; RNG_BYTES] {
        rd::<RNG_BYTES>(self.a.rng)
    }
    fn write_rng(&mut self, v: &[u8; RNG_BYTES]) {
        for (i, b) in v.iter().enumerate() {
            // SAFETY: `[rng, rng + 12)`は`arm`が読み取り可能と検証したth09.exeの .data（乱数の状態と抽選回数 —— `th09_addr::RNG_ADDR`）。
            // 書くのは同じスレッドが直前に読んだ値だけ（保存が行った3回の抽選をなかったことにする）。
            unsafe { core::ptr::write_volatile((self.a.rng as usize + i) as *mut u8, *b) };
        }
    }
    fn local_time(&mut self) -> Timestamp {
        to_timestamp(win::local_time())
    }
    fn now_us(&mut self) -> u64 {
        qpc_now_us()
    }
    fn unix_secs(&mut self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }
    fn completed_rounds(&mut self) -> u32 {
        rd_u32(self.a.completed_rounds)
    }
    fn read_boundary(&mut self) -> Boundary {
        Boundary {
            frames: rd_u32(self.a.round_frames),
            wins: [rd_u32(self.a.wins[0]), rd_u32(self.a.wins[1])],
            side: read_sides(&mut OwnProcess, self.a.players, self.a.stats),
        }
    }
    fn sync_header_charge(&mut self, rm: u32) -> ChargeSync {
        let mut m = OwnProcess;
        let copy = m.u32_at(self.a.options_copy);
        let header = rm
            .checked_add(REPLAY_HEADER_PTR)
            .and_then(|at| m.u32_at(at));
        // 確保しない読み書きだけを使う（ゲームのスレッド）。
        autosave::sync_header_charge(
            copy,
            header,
            OPT_CHARGE,
            REPLAY_HEADER_CHARGE,
            |at| {
                let mut b = [0u8; 1];
                read_own_into(at, &mut b).then_some(b[0])
            },
            write_own_u8,
        )
    }
    fn call_save(
        &mut self,
        rm: u32,
        path_addr: u32,
        name: &[u8; NAME_BUF],
        est: &EstimateReal,
        need: u32,
    ) -> CallOut {
        let mut seen = [0u32; STAGES];
        let mut written = [0u32; STAGES];
        let mut game_est = 0u32;
        // SAFETY: `save_call`の約束を満たす。
        // `save_fn`は`arm`の照合とこのtickの`signature_ok`で、先頭の12バイトが花映塚の保存関数と同じと検証したアドレス。
        // `rm`は`[0x4A7E64]`の0でない値で、`+0x114`が0（記録の側）のReplayManager（場面2の読み込み中でないtick。読み込みのスレッドは触っていない）。
        // `path_addr`は`Handoff`のパスのバッファ（NULで終わるANSI。この呼び出しの間の所有者はゲームのスレッド）。
        // `name`はNULで終わる8文字。
        // `seen`・`written`・`game_est`はこのスタックの書き込み可能なバッファ。`est.flags`と`est.chunks`は読み取り可能な10ワード。
        // トランポリンが書くのは自分のスタックのespより下の40バイトだけ。
        // ゲームのスレッドから呼ぶ（ゲーム自身の保存も同じスレッド）。
        let called = unsafe {
            save_call(
                self.a.save_fn,
                rm,
                path_addr,
                name.as_ptr() as usize as u32,
                seen.as_mut_ptr() as usize as u32,
                est.flags.as_ptr() as usize as u32,
                written.as_mut_ptr() as usize as u32,
                est.chunks.as_ptr() as usize as u32,
                est.base,
                need,
                &mut game_est as *mut u32 as usize as u32,
            )
        };
        CallOut {
            called: called != 0,
            seen,
            written,
            game_est,
        }
    }
}

/// 面ごとのチャンクの数。先頭のチャンクはReplayManager（`rm`）の中に埋め込まれているので使っていない面でも1になる。その次からはポインタをたどる（`0x00420CB0`〜`0x00420CBF`）。
/// 読み取れないか`CHAIN_LIMIT`を超えたら`None`。確保しないのでゲームのスレッドで使える。
pub(crate) fn count_chunks<M: MemRead>(m: &mut M, rm: u32) -> Option<[u32; STAGES]> {
    let mut chunks = [0u32; STAGES];
    for (i, slot) in chunks.iter_mut().enumerate() {
        let head = rm.checked_add(REPLAY_STAGE_NODES + REPLAY_STAGE_STRIDE * i as u32)?;
        let mut n = 1u32;
        let mut p = m.u32_at(head.checked_add(REPLAY_NODE_NEXT)?)?;
        while p != 0 {
            n += 1;
            if n > CHAIN_LIMIT {
                return None;
            }
            p = m.u32_at(p.checked_add(REPLAY_NODE_NEXT)?)?;
        }
        *slot = n;
    }
    Some(chunks)
}

/// 自分のプロセスのメモリへ1バイト書く。確保されていないアドレスや書き込めないアドレスでも例外を出さない。戻り値: 書けたかどうか。
fn write_own_u8(addr: u32, v: u8) -> bool {
    let mut n: usize = 0;
    // SAFETY: 自分のプロセスの擬似ハンドルと書き込み先のアドレス・書き込み元（スタックの`v`）・長さ1・書き込んだバイト数の格納先を渡すだけ。
    // アドレスが確保されていない・書き込めないならOSが失敗を返す。
    let ok = unsafe {
        WriteProcessMemory(
            GetCurrentProcess(),
            addr as usize as *const core::ffi::c_void,
            &v as *const u8 as *const core::ffi::c_void,
            1,
            &mut n,
        )
    };
    ok != 0 && n == 1
}

/// 保存関数を呼ぶ`call`の時点のespから、見積もりのループが読む10ワードの始まりまでのバイト数（0x200）。
const SNAP_BELOW: u32 = REPLAY_SAVE_FRAME_SHIFT + SAVE_EST_FLAGS_EBP;

// SAFETY（`#[unsafe(naked)]`）: cdeclの関数。引数は11個（`[esp+4]`〜`[esp+44]`）、戻り値はeax。ebx・esi・edi・ebpはpushして最後にpopで戻す。
//
// 手順（名前を積んだ直後のespをEとする）:
// ① `E − 0x200`からの10ワードを、書き換える前に`before`へコピーする
// ② そこへ、面を使ったかどうかの本当の印`flags`（ヘッダ`[this+8]`の`+0x20`の10ワード）を書く
// ③ 読み戻して`after`へコピーする
// ④ `after`からゲームと同じ見積もりを計算して`est_out`へ書く。`need`より小さければ名前を下ろして0を返し、保存関数は呼ばない
// ⑤ 保存関数を呼ぶ。ecx = this、edx = path、`[esp]` = 名前（fastcall）。名前は保存関数が`ret $0x4`で下ろす
//
// ②で見積もりが正しくなる理由:
// - 保存関数の先頭の`push ebp; mov ebp,esp`の後は ebp = E − 8。見積もりのループが読む`-0x1F8(%ebp,%esi,4)`（`0x00420CA0`）は`E − 0x200 + 4i`（i = 0〜9）と同じアドレスになる
// - 保存関数の先頭から`0x00420CA0`までにそこへ書く命令はない
// - ループは印が0かどうかしか見ない（`0x00420CA7 test %eax,%eax`）
// - 確保の後にゲームはヘッダを同じ場所へコピーしてから使う（`0x00420CEB`）。書いた値は同じ値で上書きされるので後に残らない
//
// スタックを壊さない理由:
// - 書くのはこのスレッドのスタックの、espより0x200〜0x1DCバイト下の40バイトだけ。ゲームのメモリにもコードにも書かない
// - espより下は保存関数のフレームになる所で、呼び出し元の値はない。1ページ（4 KiB）の内側なのでスタックのガードページも越えない
// - 割り込みはユーザーモードのスタックを使わず、この間にシステムコールもない
// - ②から`call`までの間にpushも関数の呼び出しもしない。すると書いた10ワードの位置がEからずれるか、呼んだ関数のフレームで壊れる
//
// 保存関数はebx・esi・edi・ebpを保つ（`0x00420C69`・`0x00420C7F`〜`0x00420C80`のpushと`0x0042112B`〜`0x00421132`のpop。早い出口`0x0042112D`はebx・esiに触らない）。
// DFは呼ぶ側のRustの決まりで0。
/// ゲームの保存関数を見積もりの誤りを避けて呼ぶトランポリン。
/// ゲームは作業領域の大きさを見積もるときにまだ値の入っていないローカル変数を「面を使ったかどうか」の印として読む。
/// その場所に本当の印を書いてから呼ぶと必要な大きさが確保される。
/// 戻り値: 1 = 呼んだ、0 = 見積もりが`need`より小さいので呼ばなかった。
/// 使ってよいのは`RealSaveIo::call_save`・`menu_save_win`・検査だけ。
#[allow(clippy::too_many_arguments)]
// 引数の並びは素のアセンブリの`[ebp + 8]`〜`[ebp + 48]`と1対1（構造体にするとアドレスの計算が増える）
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn save_call(
    _func: u32,
    _this: u32,
    _path: u32,
    _name: u32,
    _before: u32,
    _flags: u32,
    _after: u32,
    _chunks: u32,
    _base: u32,
    _need: u32,
    _est_out: u32,
) -> u32 {
    core::arch::naked_asm!(
        "push ebp",
        "mov ebp, esp",
        "push ebx",
        "push esi",
        "push edi",
        "push dword ptr [ebp + 20]",
        // esp = E。① 書く前の10ワードをコピーする。
        "mov edi, dword ptr [ebp + 24]",
        "xor ecx, ecx",
        "6:",
        "mov ebx, dword ptr [esp + ecx*4 - {b}]",
        "mov dword ptr [edi + ecx*4], ebx",
        "inc ecx",
        "cmp ecx, {stages}",
        "jl 6b",
        // ② 本当の印を、ゲームのループが読む場所へ書く。
        "mov esi, dword ptr [ebp + 28]",
        "xor ecx, ecx",
        "7:",
        "mov ebx, dword ptr [esi + ecx*4]",
        "mov dword ptr [esp + ecx*4 - {b}], ebx",
        "inc ecx",
        "cmp ecx, {stages}",
        "jl 7b",
        // ③ 書いた10ワードを読み戻す（ここからcallまでpushも呼び出しもない）。
        "mov edi, dword ptr [ebp + 32]",
        "xor ecx, ecx",
        "8:",
        "mov ebx, dword ptr [esp + ecx*4 - {b}]",
        "mov dword ptr [edi + ecx*4], ebx",
        "inc ecx",
        "cmp ecx, {stages}",
        "jl 8b",
        // ④ ゲームの見積もり（eax）= 初期値 ＋ 読み戻した印が0でない面の0x60 ＋ 0x54D9 × チャンクの数。
        "mov esi, dword ptr [ebp + 36]",
        "mov eax, dword ptr [ebp + 40]",
        "xor ecx, ecx",
        "2:",
        "cmp dword ptr [edi + ecx*4], 0",
        "je 3f",
        "add eax, {per_stage}",
        "mov edx, dword ptr [esi + ecx*4]",
        "imul edx, edx, {per_chunk}",
        "add eax, edx",
        "3:",
        "inc ecx",
        "cmp ecx, {stages}",
        "jl 2b",
        "mov edx, dword ptr [ebp + 48]",
        "mov dword ptr [edx], eax",
        "cmp eax, dword ptr [ebp + 44]",
        "jb 4f",
        "mov eax, dword ptr [ebp + 8]",
        "mov ecx, dword ptr [ebp + 12]",
        "mov edx, dword ptr [ebp + 16]",
        "call eax",
        "mov eax, 1",
        "jmp 5f",
        "4:",
        // 呼ばない: 積んだ名前を下ろす。
        "add esp, 4",
        "xor eax, eax",
        "5:",
        "pop edi",
        "pop esi",
        "pop ebx",
        "pop ebp",
        "ret",
        b = const SNAP_BELOW,
        per_stage = const SAVE_EST_PER_STAGE,
        per_chunk = const SAVE_EST_PER_CHUNK,
        stages = const STAGES,
    )
}

// ---- 保管庫のスレッドのWin32のインターフェース ----

fn file_id(h: HANDLE) -> Result<(u32, u32, u32), String> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `h`は呼び出しの間開いているファイルのハンドル。`info`は書き込み可能な構造体そのもの。
    let ok = unsafe { GetFileInformationByHandle(h, &mut info) };
    if ok == 0 {
        // SAFETY: 引数のない呼び出し。直前の呼び出しの結果を指す。
        let code = unsafe { GetLastError() };
        return Err(format!("GetFileInformationByHandle が失敗（{code}）"));
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

/// `path`のファイルの識別子（ボリュームの番号とファイルの番号）。属性を読む権利だけで開くので中身には触らない。
/// VirtualStoreへの差し替えが有効なら差し替え先のファイルの識別子になる。
fn file_id_of_path(path: &Path) -> Result<(u32, u32, u32), String> {
    use std::os::windows::fs::OpenOptionsExt;
    let f = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)
        .map_err(|e| format!("開けません（{e}）"))?;
    file_id(f.as_raw_handle() as HANDLE)
}

/// 保存関数と同じ`CreateFileA`で`ansi`（NULなしのANSIのパス）を開いたときに`file`と同じファイルになるかどうか。
/// ボリュームの番号とファイルの番号で比べる。属性を読むためだけに開く。
pub fn same_file_ansi(ansi: &[u8], file: &File) -> Result<bool, String> {
    if ansi.contains(&0) {
        return Err("パスに NUL が含まれています".to_string());
    }
    let mut z = ansi.to_vec();
    z.push(0);
    // SAFETY: `z`はNULで終わるバイト列で呼び出しの間生きている。属性を読む権利だけを指定し、共有は全部許し、既にあるファイルだけを開く。
    // 返ったハンドルは下で閉じる。
    let h = unsafe {
        CreateFileA(
            z.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            core::ptr::null(),
            OPEN_EXISTING,
            0,
            core::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        // SAFETY: 引数のない呼び出し。直前のCreateFileAの結果を指す。
        let code = unsafe { GetLastError() };
        return Err(format!("CreateFileA で開けません（GetLastError = {code}）"));
    }
    let a = file_id(h);
    // SAFETY: 上で開いた、まだ閉じていないハンドル。
    unsafe { CloseHandle(h) };
    let b = file_id(file.as_raw_handle() as HANDLE)?;
    Ok(a? == b)
}

/// 確保したファイルを更新時刻を書くためだけに開く。指定する権利は`FILE_WRITE_ATTRIBUTES`だけ。
/// データを読み書きする権利のないハンドルは共有の判定に数えられない。
/// そのためゲームの保存が同時に`CreateFileA(GENERIC_WRITE, 共有 0, CREATE_ALWAYS)`で開いても断られない。
fn open_attributes_only(file: &Path) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(file)
}

pub struct RealVaultOs;

impl VaultOs for RealVaultOs {
    fn ansi(&self) -> &dyn Ansi {
        &win::AcpAnsi
    }
    fn exe_dir_box(&mut self) -> Option<Vec<u8>> {
        read_own_memory(EXE_DIR, EXE_DIR_LEN as usize)
    }
    fn same_file_ansi(&mut self, ansi: &[u8], file: &File) -> Result<bool, String> {
        same_file_ansi(ansi, file)
    }
    fn file_id(&mut self, path: &Path) -> Result<(u32, u32, u32), String> {
        file_id_of_path(path)
    }
    fn now(&mut self) -> Timestamp {
        to_timestamp(win::local_time())
    }
    fn touch(&mut self, file: &Path) -> Result<(), String> {
        let f = open_attributes_only(file).map_err(|e| format!("開けない: {e}"))?;
        f.set_modified(std::time::SystemTime::now())
            .map_err(|e| format!("更新時刻を書けない: {e}"))
    }
}

// ---- 有効にする（読み取りのスレッド） ----

/// リプレイの名前の長さの上限を決めるのに使う環境を読む。Wineの判定は`ntdll`から関数を取得するので保管庫のスレッドで呼ぶ。
fn name_env_from_os() -> NameEnv {
    let var = |k: &str| {
        std::env::var_os(k)
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    // Windowsが書き込みを差し替えるのはProgram Files（32ビット側と64ビット側）とWindowsのフォルダの下。
    let protected_roots = [
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "SystemRoot",
    ]
    .iter()
    .map(|k| var(k))
    .filter(|v| !v.is_empty())
    .collect();
    NameEnv {
        wine: win::wine_version().is_some(),
        protected_roots,
        local_app_data: var("LOCALAPPDATA"),
    }
}

/// 保管庫のスレッドのログの書き込み先。詳細なログでなければファイルを作らずに捨てる。
/// 詳細なログでもユーザー名・ゲームのフォルダ・IPアドレスは伏せて書く。
fn open_worker_log(
    detail: bool,
    dir: &Path,
    name: &str,
    exe: &Path,
) -> Result<Box<dyn Write + Send>, String> {
    if !detail {
        return Ok(Box::new(std::io::sink()));
    }
    let f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(name))
        .map_err(|e| format!("{name} を開けない: {e}"))?;
    Ok(Box::new(ScrubWrite::new(
        f,
        Scrub::new().dir(&exe.to_string_lossy(), "<ゲーム>"),
    )))
}

/// `HiganRTool.ini`の本文`ini_text`の`[replay]`に`enable = 1`があれば自動保存を有効にする。台本の分岐を開く前に呼ぶ。
/// 1. 保存関数の署名と、直接読むアドレスを検証する
/// 2. 保管庫のスレッドのログを開く
/// 3. 保管庫のスレッドを作り、`ARMED`を1にする
///
/// 戻り値: 有効にしたら本ログ用の1行、設定になければ`None`。
pub fn arm(
    ini_text: Option<&str>,
    net: Option<&NetSettings>,
    run_path: Option<&Path>,
    exe_dir: Option<&Path>,
) -> Result<Option<String>, String> {
    let Some(text) = ini_text else {
        return Ok(None);
    };
    let ini = higanr_core::ini::parse(text).map_err(|e| e.to_string())?;
    let Some(settings) = autosave::settings_from_ini(&ini)? else {
        return Ok(None);
    };
    if ARMED.load(Ordering::SeqCst) != 0 {
        return Err("設置済み".to_string());
    }
    let sig = read_own_memory(REPLAY_SAVE_FN, REPLAY_SAVE_SIG.len()).ok_or(format!(
        "保存関数 0x{REPLAY_SAVE_FN:08X} の先頭が読み取り不能"
    ))?;
    if sig != REPLAY_SAVE_SIG {
        return Err(format!(
            "保存関数 0x{REPLAY_SAVE_FN:08X} の先頭が署名と不一致（{:02X?}）なので呼びません",
            sig
        ));
    }
    let a = SaveAddrs::th09();
    a.check_readable()?;
    let log = run_path.ok_or("本ログの場所が未決定")?;
    let dir = log.parent().ok_or("本ログのフォルダが不明")?;
    let exe = exe_dir.ok_or("exe のフォルダが不明")?;
    if is_same_or_inside(&dir.to_string_lossy(), &exe.to_string_lossy()) {
        return Err(format!(
            "{} が exe のフォルダの中なので書きません",
            dir.display()
        ));
    }
    let name = side_file_name(
        &log.file_name()
            .ok_or("本ログの名前が不明")?
            .to_string_lossy(),
        LOG_SUFFIX,
    );
    let detail = crate::log_mode::detail();
    let mut file = open_worker_log(detail, dir, &name, exe)?;
    let self_name = net.map_or(String::new(), |s| Name::new(&s.name).as_str().to_string());
    let _ = writeln!(
        file,
        "M5b の自動保存（区切り方 {:?}）。保存関数 0x{REPLAY_SAVE_FN:08X} の署名が一致",
        settings.split,
    );
    QPC_FREQ.store(pacing_win::qpf(), Ordering::SeqCst);
    a.store();
    // ネットワークを組み込んだ実行では接続している間にだけ名前を確保する（`Worker::may_reserve`）。
    let mut worker = Worker::new(settings.split, self_name, net.is_some(), file)
        .with_problem_sink(Box::new(crate::main_log::push))
        .with_name_template(&settings.name);
    std::thread::Builder::new()
        .name("higanrtool-replay".to_string())
        .spawn(move || {
            let mut os = RealVaultOs;
            worker.name_env = name_env_from_os();
            let r = catch_unwind(AssertUnwindSafe(|| {
                loop {
                    worker.step(&HANDOFF, &mut os);
                    std::thread::sleep(Duration::from_millis(WORKER_PERIOD_MS));
                }
            }));
            if r.is_err() {
                stop_after_panic();
                win::debug_out("HiganRTool: 保管庫のスレッドでパニックを受けた。自動保存を止める");
            }
        })
        .map_err(|e| format!("保管庫のスレッドの作成不能: {e}"))?;
    ARMED.store(1, Ordering::Release);
    Ok(Some(if detail {
        format!(
            "設置しました（区切り方 {:?}。保管庫のスレッドのログは {name}）",
            settings.split
        )
    } else {
        format!(
            "設置しました（区切り方 {:?}。保管庫のスレッドのログは書きません）",
            settings.split
        )
    }))
}

#[cfg(test)]
mod tests {
    //! 本物のトランポリンと`RealSaveIo`を、偽の保存関数（先頭の12バイトを花映塚と同じにした素のアセンブリ）と偽のゲームのメモリで通す。
    use super::*;
    use crate::replay_save::{
        Attempt, ST_EMPTY, ST_READY, ST_USED, Skip, game_estimate, need_bound,
    };
    use crate::th09_addr::{GAME_MODE_MATCH, SAVE_EST_BASE};
    use core::sync::atomic::AtomicU8;

    /// 偽の保存関数と偽のゲームは1セットしかないので、1本ずつ走らせる。
    static SERIAL: Mutex<()> = Mutex::new(());

    static HITS: AtomicU32 = AtomicU32::new(0);
    static SEEN_THIS: AtomicU32 = AtomicU32::new(0);
    static SEEN_PATH: AtomicU32 = AtomicU32::new(0);
    static SEEN_NAME: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
    static SEEN_FLAGS: [AtomicU32; STAGES] = [const { AtomicU32::new(0) }; STAGES];
    static FAKE_RNG: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
    /// 偽の保存関数が呼ばれた時点のヘッダの`+0x190` / `+0x191`（下位2バイト）。
    static SEEN_CHARGE: AtomicU32 = AtomicU32::new(u32::MAX);
    /// 1のときだけ、偽の保存関数が`this`をReplayManagerとしてヘッダを読む（トランポリンの検査の`this`は適当な値）。
    static PROBE_HEADER: AtomicU32 = AtomicU32::new(0);

    // SAFETY（`#[unsafe(naked)]`）: 花映塚の保存関数の真似。
    // 先頭の12バイトは署名と同じ（`.byte`で書くのは、アセンブラが`mov ebp,esp`を別のバイト列にしうるため）。
    // 呼ばれた回数・this・path・名前・ゲームの見積もりのループが読む10ワードを検査の静的変数へコピーし、偽の乱数をかき混ぜ、`ret 4`で戻る（本物と同じく名前を後始末する）。
    // ebx・esiには触らない。書くのは検査の静的変数と自分のフレームだけ。
    #[unsafe(naked)]
    extern "C" fn fake_save() {
        core::arch::naked_asm!(
            ".byte 0x55, 0x8B, 0xEC, 0x81, 0xEC, 0x18, 0x06, 0x00, 0x00, 0x57, 0x8B, 0xF9",
            "lock inc dword ptr [{hits}]",
            "mov dword ptr [{this}], edi",
            "mov dword ptr [{path}], edx",
            "mov eax, dword ptr [ebp + 8]",
            "mov ecx, dword ptr [eax]",
            "mov dword ptr [{name}], ecx",
            "mov ecx, dword ptr [eax + 4]",
            "mov dword ptr [{name} + 4], ecx",
            "mov ecx, dword ptr [eax + 8]",
            "mov dword ptr [{name} + 8], ecx",
            "mov ecx, dword ptr [ebp - {f}]",
            "mov dword ptr [{flags}], ecx",
            "mov ecx, dword ptr [ebp - {f} + 4]",
            "mov dword ptr [{flags} + 4], ecx",
            "mov ecx, dword ptr [ebp - {f} + 8]",
            "mov dword ptr [{flags} + 8], ecx",
            "mov ecx, dword ptr [ebp - {f} + 12]",
            "mov dword ptr [{flags} + 12], ecx",
            "mov ecx, dword ptr [ebp - {f} + 16]",
            "mov dword ptr [{flags} + 16], ecx",
            "mov ecx, dword ptr [ebp - {f} + 20]",
            "mov dword ptr [{flags} + 20], ecx",
            "mov ecx, dword ptr [ebp - {f} + 24]",
            "mov dword ptr [{flags} + 24], ecx",
            "mov ecx, dword ptr [ebp - {f} + 28]",
            "mov dword ptr [{flags} + 28], ecx",
            "mov ecx, dword ptr [ebp - {f} + 32]",
            "mov dword ptr [{flags} + 32], ecx",
            "mov ecx, dword ptr [ebp - {f} + 36]",
            "mov dword ptr [{flags} + 36], ecx",
            "cmp dword ptr [{probe}], 0",
            "je 2f",
            "mov eax, dword ptr [edi + {hdr}]",
            "movzx ecx, word ptr [eax + {charge}]",
            "mov dword ptr [{seen_charge}], ecx",
            "2:",
            "xor dword ptr [{rng}], 0x5A5A",
            "add dword ptr [{rng} + 4], 3",
            "pop edi",
            "mov esp, ebp",
            "pop ebp",
            "ret 4",
            hits = sym HITS,
            this = sym SEEN_THIS,
            path = sym SEEN_PATH,
            name = sym SEEN_NAME,
            flags = sym SEEN_FLAGS,
            rng = sym FAKE_RNG,
            seen_charge = sym SEEN_CHARGE,
            probe = sym PROBE_HEADER,
            hdr = const REPLAY_HEADER_PTR,
            charge = const REPLAY_HEADER_CHARGE,
            f = const SAVE_EST_FLAGS_EBP,
        )
    }

    // SAFETY（`#[unsafe(naked)]`）: 先頭の12バイトの最後の1バイトだけが違う偽物。
    // 呼ばれたら数える（署名が合わないのに呼んだことが分かる）。本体は`fake_save`と同じ形。
    #[unsafe(naked)]
    extern "C" fn wrong_save() {
        core::arch::naked_asm!(
            ".byte 0x55, 0x8B, 0xEC, 0x81, 0xEC, 0x18, 0x06, 0x00, 0x00, 0x57, 0x8B, 0xF8",
            "lock inc dword ptr [{hits}]",
            "pop edi",
            "mov esp, ebp",
            "pop ebp",
            "ret 4",
            hits = sym HITS,
        )
    }

    fn addr_of_fn(f: extern "C" fn()) -> u32 {
        f as *const () as usize as u32
    }

    const HARNESS_ARGS: u32 = 11 * 4;
    const HARNESS_BELOW: u32 = HARNESS_ARGS + 4 + 4 + 12 + 4 + SNAP_BELOW;
    const TABLE_WORDS: usize = 11 + STAGES;

    // SAFETY（`#[unsafe(naked)]`）: cdecl（引数1つ = 21ワードの表のアドレス）。呼ぶ側が保つレジスタをpush / popで戻す。
    // トランポリンを呼ぶ前に、`E − 0x200`からの10ワードへパターンを書く。
    // パターンは本物のゲームで「呼び出し元のスタックの残り」に当たる値。
    // そこはトランポリンが積む所より下なので、保存関数を呼ぶ前に上書きされない。
    // 引数を積んで`save_call`を呼び、後始末して戻り値をそのまま返す。
    #[unsafe(naked)]
    unsafe extern "C" fn harness(_table: u32) -> u32 {
        core::arch::naked_asm!(
            "push ebp",
            "mov ebp, esp",
            "push ebx",
            "push esi",
            "push edi",
            "mov esi, dword ptr [ebp + 8]",
            "xor ecx, ecx",
            "2:",
            "mov eax, dword ptr [esi + ecx*4 + {pat}]",
            "mov dword ptr [esp + ecx*4 - {g}], eax",
            "inc ecx",
            "cmp ecx, {stages}",
            "jl 2b",
            "push dword ptr [esi + 40]",
            "push dword ptr [esi + 36]",
            "push dword ptr [esi + 32]",
            "push dword ptr [esi + 28]",
            "push dword ptr [esi + 24]",
            "push dword ptr [esi + 20]",
            "push dword ptr [esi + 16]",
            "push dword ptr [esi + 12]",
            "push dword ptr [esi + 8]",
            "push dword ptr [esi + 4]",
            "push dword ptr [esi]",
            "call {call}",
            "add esp, {args}",
            "pop edi",
            "pop esi",
            "pop ebx",
            "pop ebp",
            "ret",
            g = const HARNESS_BELOW,
            args = const HARNESS_ARGS,
            pat = const HARNESS_ARGS,
            stages = const STAGES,
            call = sym save_call,
        )
    }

    struct Run {
        ret: u32,
        before: [u32; STAGES],
        after: [u32; STAGES],
        est: u32,
    }

    /// `pattern`: 呼び出し元のスタックの残りの代わりの値 / `real`: 面を使ったかどうかの本当の印
    fn run_harness(
        func: u32,
        pattern: [u32; STAGES],
        real: [u32; STAGES],
        chunks: [u32; STAGES],
        base: u32,
        need: u32,
    ) -> Run {
        PROBE_HEADER.store(0, Ordering::SeqCst);
        let name: [u8; NAME_BUF] = *b"12:34:56\0\0\0\0";
        let path = b"C:\\x\0";
        let mut before = [0xFFFF_FFFFu32; STAGES];
        let mut after = [0xEEEE_EEEEu32; STAGES];
        let mut est = 0u32;
        let mut t = [0u32; TABLE_WORDS];
        t[0] = func;
        t[1] = 0x00AB_CDE0;
        t[2] = path.as_ptr() as usize as u32;
        t[3] = name.as_ptr() as usize as u32;
        t[4] = before.as_mut_ptr() as usize as u32;
        t[5] = real.as_ptr() as usize as u32;
        t[6] = after.as_mut_ptr() as usize as u32;
        t[7] = chunks.as_ptr() as usize as u32;
        t[8] = base;
        t[9] = need;
        t[10] = &mut est as *mut u32 as usize as u32;
        t[11..].copy_from_slice(&pattern);
        // SAFETY: 表の21ワードは上で埋めた。関数は`fake_save`か`wrong_save`（先頭の12バイトの後で釣り合わせて`ret 4`）。
        // 名前・パス・パターン・フラグ・チャンクのバッファはこの関数のスタックにあり、呼び出しの間生きている。
        let ret = unsafe { harness(t.as_ptr() as usize as u32) };
        Run {
            ret,
            before,
            after,
            est,
        }
    }

    fn flags_seen() -> [u32; STAGES] {
        core::array::from_fn(|i| SEEN_FLAGS[i].load(Ordering::SeqCst))
    }

    /// 本当の印のサンプル。ワードごとに違う値にして0の面も混ぜる。0の面を数えると見積もりが変わるので分かる。
    fn real_sample() -> [u32; STAGES] {
        let mut r: [u32; STAGES] = core::array::from_fn(|i| 0x0BB4_7000 + i as u32 * 0x44);
        r[1] = 0;
        r[4] = 0;
        r
    }

    struct MapMem(std::collections::BTreeMap<u32, u32>);

    impl MemRead for MapMem {
        fn u32_at(&mut self, addr: u32) -> Option<u32> {
            self.0.get(&addr).copied()
        }
    }

    #[test]
    fn count_chunks_walks_each_stage_chain_and_refuses_unreadable_or_endless_ones() {
        const RM: u32 = 0x1000;
        let next_of = |head: u32| head + REPLAY_NODE_NEXT;
        let head = |i: u32| RM + REPLAY_STAGE_NODES + REPLAY_STAGE_STRIDE * i;
        let mut m = MapMem((0..STAGES as u32).map(|i| (next_of(head(i)), 0)).collect());
        assert_eq!(count_chunks(&mut m, RM), Some([1; STAGES]));
        m.0.insert(next_of(head(3)), 0x9000);
        m.0.insert(next_of(0x9000), 0xA000);
        m.0.insert(next_of(0xA000), 0);
        let mut want = [1; STAGES];
        want[3] = 3;
        assert_eq!(count_chunks(&mut m, RM), Some(want));
        // 連鎖の途中が読み取れない。
        m.0.insert(next_of(0xA000), 0xB000);
        assert_eq!(count_chunks(&mut m, RM), None);
        // 終わらない連鎖。
        m.0.insert(next_of(0xA000), 0xA000);
        assert_eq!(count_chunks(&mut m, RM), None);
        // 先頭のチャンクが読み取れない。
        m.0.remove(&next_of(head(9)));
        m.0.insert(next_of(0xA000), 0);
        assert_eq!(count_chunks(&mut m, RM), None);
    }

    #[test]
    fn save_call_writes_the_real_flags_where_the_game_loop_reads() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let pattern: [u32; STAGES] = core::array::from_fn(|i| 0x5100_0000 + i as u32 * 0x111);
        let real = real_sample();
        let mut chunks = [1u32; STAGES];
        chunks[9] = 7;
        chunks[2] = 3;
        let h0 = HITS.load(Ordering::SeqCst);
        let r = run_harness(
            addr_of_fn(fake_save),
            pattern,
            real,
            chunks,
            SAVE_EST_BASE,
            0,
        );
        assert_eq!(r.ret, 1);
        assert_eq!(HITS.load(Ordering::SeqCst), h0 + 1);
        assert_eq!(
            r.before, pattern,
            "書く前の 10 語が呼び手のスタックの残りでない"
        );
        assert_eq!(r.after, real, "読み戻した 10 語が本当の印でない");
        assert_eq!(
            flags_seen(),
            real,
            "偽の保存関数が -0x1F8(%ebp) から読んだ 10 語が本当の印でない"
        );
        assert_eq!(r.est, game_estimate(SAVE_EST_BASE, &real, &chunks));
        assert_eq!(SEEN_THIS.load(Ordering::SeqCst), 0x00AB_CDE0);
        let name: Vec<u8> = SEEN_NAME
            .iter()
            .flat_map(|a| a.load(Ordering::SeqCst).to_le_bytes())
            .collect();
        assert_eq!(&name, b"12:34:56\0\0\0\0");
    }

    #[test]
    fn save_call_saves_long_matches_and_keeps_the_guard() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut real = [0u32; STAGES];
        real[9] = 0x0BB4_79F8;
        let mut chunks = [1u32; STAGES];
        chunks[9] = 4;
        let need = need_bound(&real, &chunks);
        assert_eq!(need, 0x1EC + 0x60 + 4 * 0x54D9);
        for base in [SAVE_EST_BASE, 0x801EC] {
            let h0 = HITS.load(Ordering::SeqCst);
            let r = run_harness(addr_of_fn(fake_save), [0; STAGES], real, chunks, base, need);
            assert_eq!(r.ret, 1, "0x{base:X}: 塊 4 つの試合を呼ばない");
            assert_eq!(HITS.load(Ordering::SeqCst), h0 + 1);
            assert_eq!(r.before, [0; STAGES]);
            assert_eq!(r.after, real);
            assert_eq!(r.est, base + 0x60 + 4 * 0x54D9);
            assert_eq!(flags_seen(), real);
        }
        let h0 = HITS.load(Ordering::SeqCst);
        let r = run_harness(
            addr_of_fn(fake_save),
            [0; STAGES],
            real,
            chunks,
            0x100,
            need,
        );
        assert_eq!(r.ret, 0);
        assert_eq!(HITS.load(Ordering::SeqCst), h0, "足りないのに呼んだ");
        assert_eq!(r.est, 0x100 + 0x60 + 4 * 0x54D9);
        assert_eq!(r.after, real, "呼ばないときも書いた 10 語を読み戻す");
        let r = run_harness(
            addr_of_fn(fake_save),
            [7; STAGES],
            [0; STAGES],
            chunks,
            SAVE_EST_BASE,
            0x1EC,
        );
        assert_eq!(r.ret, 1);
        assert_eq!(r.est, SAVE_EST_BASE);
        assert_eq!(r.before, [7; STAGES]);
        assert_eq!(r.after, [0; STAGES]);
    }

    #[repr(C, align(16))]
    struct Words<const N: usize>([AtomicU32; N]);
    static SUP: Words<{ 0x600 / 4 }> = Words([const { AtomicU32::new(0) }; 0x600 / 4]);
    /// menu, loading, game_mode, manager_ptr, p1 wins, p2 wins, required, completed_rounds, round_frames, 1P / 2PのPlayerのポインタ、1P / 2Pのstatsのポインタ
    static GLOBALS: Words<14> = Words([const { AtomicU32::new(0) }; 14]);
    /// 偽の設定のコピー（`+0xB5`まで）。`GLOBALS`の13番目がこれを指すポインタのフィールド。
    static OPT_COPY: Words<{ 0xC0 / 4 }> = Words([const { AtomicU32::new(0) }; 0xC0 / 4]);
    static MENU_BYTE: AtomicU8 = AtomicU8::new(0);
    /// 偽のReplayManager（+0x114まで）と偽のヘッダ（+0x48まで）と面9の次のチャンク（2つ。長いマッチの検査では3つ）。
    static RM: Words<{ 0x120 / 4 }> = Words([const { AtomicU32::new(0) }; 0x120 / 4]);
    static HDR: Words<{ 0x1F0 / 4 }> = Words([const { AtomicU32::new(0) }; 0x1F0 / 4]);
    static NODES: Words<{ 0x80 / 4 }> = Words([const { AtomicU32::new(0) }; 0x80 / 4]);
    static BASE_SITE: [AtomicU8; 8] = [const { AtomicU8::new(0) }; 8];
    /// 偽のPlayer（`+0xB8`まで）とスコアを持つブロック（`+0x04`まで）。
    static PLAYER_1: Words<{ 0x100 / 4 }> = Words([const { AtomicU32::new(0) }; 0x100 / 4]);
    static PLAYER_2: Words<{ 0x100 / 4 }> = Words([const { AtomicU32::new(0) }; 0x100 / 4]);
    static STATS_1: Words<4> = Words([const { AtomicU32::new(0) }; 4]);
    static STATS_2: Words<4> = Words([const { AtomicU32::new(0) }; 4]);

    fn a32<const N: usize>(w: &'static Words<N>, i: usize) -> u32 {
        &w.0[i] as *const AtomicU32 as usize as u32
    }

    fn fake_addrs(save_fn: u32) -> SaveAddrs {
        SaveAddrs {
            supervisor: &SUP as *const _ as usize as u32,
            menu_flag: &MENU_BYTE as *const AtomicU8 as usize as u32,
            loading: a32(&GLOBALS, 1),
            game_mode: a32(&GLOBALS, 2),
            manager_ptr: a32(&GLOBALS, 3),
            wins: [a32(&GLOBALS, 4), a32(&GLOBALS, 5), a32(&GLOBALS, 6)],
            rng: &FAKE_RNG as *const _ as usize as u32,
            save_fn,
            est_base_site: &BASE_SITE as *const _ as usize as u32,
            completed_rounds: a32(&GLOBALS, 7),
            round_frames: a32(&GLOBALS, 8),
            players: [a32(&GLOBALS, 9), a32(&GLOBALS, 10)],
            stats: [a32(&GLOBALS, 11), a32(&GLOBALS, 12)],
            options_copy: a32(&GLOBALS, 13),
        }
    }

    /// 偽の設定のコピーのチャージ型（1P・2P）と、偽のヘッダの`+0x190` / `+0x191`（下位2バイト）。
    fn set_copy_charge(p1: u8, p2: u8) {
        let w = u32::from(p1) | u32::from(p2) << 8;
        OPT_COPY.0[(OPT_CHARGE / 4) as usize].store(w << ((OPT_CHARGE % 4) * 8), Ordering::SeqCst);
    }

    fn header_charge() -> [u8; 2] {
        let w = HDR.0[(REPLAY_HEADER_CHARGE / 4) as usize].load(Ordering::SeqCst);
        let sh = (REPLAY_HEADER_CHARGE % 4) * 8;
        [(w >> sh) as u8, (w >> (sh + 8)) as u8]
    }

    fn setup_fake_game() {
        SUP.0[(SUP_SCENE_CUR / 4) as usize].store(2, Ordering::SeqCst);
        SUP.0[(SUP_SCENE_REQ / 4) as usize].store(2, Ordering::SeqCst);
        MENU_BYTE.store(1, Ordering::SeqCst);
        GLOBALS.0[1].store(0, Ordering::SeqCst);
        GLOBALS.0[2].store(GAME_MODE_MATCH, Ordering::SeqCst);
        let rm = &RM as *const _ as usize as u32;
        GLOBALS.0[3].store(rm, Ordering::SeqCst);
        GLOBALS.0[4].store(0, Ordering::SeqCst);
        GLOBALS.0[5].store(2, Ordering::SeqCst);
        GLOBALS.0[6].store(2, Ordering::SeqCst);
        for w in RM.0.iter() {
            w.store(0, Ordering::SeqCst);
        }
        RM.0[(REPLAY_HEADER_PTR / 4) as usize]
            .store(&HDR as *const _ as usize as u32, Ordering::SeqCst);
        RM.0[(REPLAY_MODE / 4) as usize].store(0, Ordering::SeqCst);
        let head9 = (REPLAY_STAGE_NODES + REPLAY_STAGE_STRIDE * 9 + REPLAY_NODE_NEXT) / 4;
        RM.0[head9 as usize].store(a32(&NODES, 0), Ordering::SeqCst);
        NODES.0[(REPLAY_NODE_NEXT / 4) as usize].store(a32(&NODES, 8), Ordering::SeqCst);
        NODES.0[(8 * 4 + REPLAY_NODE_NEXT) as usize / 4].store(0, Ordering::SeqCst);
        for w in HDR.0.iter() {
            w.store(0, Ordering::SeqCst);
        }
        HDR.0[(REPLAY_HEADER_STAGE_FLAGS / 4 + 9) as usize].store(0x1EC, Ordering::SeqCst);
        for (a, b) in BASE_SITE.iter().zip([0xB9u8, 0xEC, 0x01, 0x01, 0x00]) {
            a.store(b, Ordering::SeqCst);
        }
        GLOBALS.0[13].store(a32(&OPT_COPY, 0), Ordering::SeqCst);
        for w in OPT_COPY.0.iter() {
            w.store(0, Ordering::SeqCst);
        }
        // ヘッダの値は手元のcfgの値（0 / 0）。生きた試合の値は1 / 0。
        set_copy_charge(1, 0);
        SEEN_CHARGE.store(u32::MAX, Ordering::SeqCst);
        PROBE_HEADER.store(1, Ordering::SeqCst);
        FAKE_RNG[0].store(0x0000_BEEF, Ordering::SeqCst);
        FAKE_RNG[1].store(17, Ordering::SeqCst);
        FAKE_RNG[2].store(0x1234_5678, Ordering::SeqCst);
        GLOBALS.0[7].store(0, Ordering::SeqCst);
        GLOBALS.0[8].store(0, Ordering::SeqCst);
        for (cell, block) in [
            (9, a32(&PLAYER_1, 0)),
            (10, a32(&PLAYER_2, 0)),
            (11, a32(&STATS_1, 0)),
            (12, a32(&STATS_2, 0)),
        ] {
            GLOBALS.0[cell].store(block, Ordering::SeqCst);
        }
        for w in PLAYER_1
            .0
            .iter()
            .chain(&PLAYER_2.0)
            .chain(&STATS_1.0)
            .chain(&STATS_2.0)
        {
            w.store(0, Ordering::SeqCst);
        }
    }

    fn rng_now() -> [u32; 3] {
        core::array::from_fn(|i| FAKE_RNG[i].load(Ordering::SeqCst))
    }

    fn ready(h: &Handoff) {
        assert_eq!(h.state(), ST_EMPTY);
        crate::replay_save::tests::ready(h);
    }

    #[test]
    fn real_io_saves_once_and_restores_the_rng() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        setup_fake_game();
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut io = RealSaveIo {
            a: fake_addrs(addr_of_fn(fake_save)),
        };
        let before = rng_now();
        let h0 = HITS.load(Ordering::SeqCst);
        let mut out = Vec::new();
        for _ in 0..(crate::replay_save::MENU_SETTLE_TICKS + 20) {
            if let Some(a) = d.tick(&h, &mut io, None) {
                out.push(a);
            }
        }
        assert_eq!(out, vec![Attempt::Recorded]);
        assert_eq!(HITS.load(Ordering::SeqCst), h0 + 1);
        assert_eq!(rng_now(), before, "乱数を書き戻していない");
        assert_eq!(h.state(), ST_USED);
        let r = h.read_record().unwrap();
        assert!(r.called && r.rng_restored);
        assert_ne!(r.rng[1], r.rng[0], "偽の保存関数がかき混ぜた値が記録に無い");
        assert_eq!(r.written, flags_seen());
        assert_eq!(r.written, r.real);
        assert_eq!(r.chunks, [1, 1, 1, 1, 1, 1, 1, 1, 1, 3]);
        assert_eq!(r.real[9], 0x1EC);
        assert_eq!(r.base, SAVE_EST_BASE);
        assert_eq!(r.game_est, SAVE_EST_BASE + 0x60 + 3 * 0x54D9);
        assert_eq!(r.manager, &RM as *const _ as usize as u32);
        assert_eq!(SEEN_THIS.load(Ordering::SeqCst), r.manager);
        assert_eq!(SEEN_PATH.load(Ordering::SeqCst), h.path_addr());
        assert_eq!(r.wins, [0, 2, 2]);
        assert!(r.duration_us < 10_000_000);
        // ヘッダは保存関数が呼ばれた時点で設定のコピーの値（1P = 1 / 2P = 0）になっている。
        assert_eq!(r.charge, ChargeSync::Written { p1: 1, p2: 0 });
        assert_eq!(
            SEEN_CHARGE.load(Ordering::SeqCst),
            1,
            "呼ぶ前に直していない"
        );
        assert_eq!(header_charge(), [1, 0]);
    }

    #[test]
    fn real_io_copies_the_charge_into_the_header_seat_for_seat_and_refuses_bad_pointers() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        setup_fake_game();
        let rm = &RM as *const _ as usize as u32;
        let mut io = RealSaveIo {
            a: fake_addrs(addr_of_fn(fake_save)),
        };
        // 2Pだけチャージ型。
        set_copy_charge(0, 1);
        assert_eq!(
            io.sync_header_charge(rm),
            ChargeSync::Written { p1: 0, p2: 1 }
        );
        assert_eq!(header_charge(), [0, 1]);
        // 1Pだけ。隣のフィールド（+0x18F / +0x192）には触らない。
        HDR.0[(REPLAY_HEADER_CHARGE / 4) as usize].store(0xAABB_CCDD, Ordering::SeqCst);
        HDR.0[(REPLAY_HEADER_CHARGE / 4 + 1) as usize].store(0x1122_3344, Ordering::SeqCst);
        set_copy_charge(1, 0);
        assert_eq!(
            io.sync_header_charge(rm),
            ChargeSync::Written { p1: 1, p2: 0 }
        );
        let w0 = HDR.0[(REPLAY_HEADER_CHARGE / 4) as usize].load(Ordering::SeqCst);
        let sh = (REPLAY_HEADER_CHARGE % 4) * 8;
        let mut want = 0xAABB_CCDDu32;
        want = (want & !(0xFFFF << sh)) | (1 << sh);
        assert_eq!(w0, want, "2 バイトだけ書く");
        assert_eq!(
            HDR.0[(REPLAY_HEADER_CHARGE / 4 + 1) as usize].load(Ordering::SeqCst),
            0x1122_3344
        );
        // 不正なポインタでは書かない（例外を出さない）。
        HDR.0[(REPLAY_HEADER_CHARGE / 4) as usize].store(0, Ordering::SeqCst);
        let good = a32(&OPT_COPY, 0);
        for (cell, cell_value, rm_arg, want) in [
            // コピーのポインタのフィールドが読み取れない・値が0・値が読み取れない場所を指す
            (0x10, good, rm, ChargeSync::NoCopy),
            (a32(&GLOBALS, 13), 0, rm, ChargeSync::NoCopy),
            (a32(&GLOBALS, 13), 0x10, rm, ChargeSync::CopyUnreadable),
            // ReplayManagerが0か読み取れない場所
            (a32(&GLOBALS, 13), good, 0, ChargeSync::NoHeader),
            (a32(&GLOBALS, 13), good, 0x10, ChargeSync::NoHeader),
        ] {
            GLOBALS.0[13].store(cell_value, Ordering::SeqCst);
            let mut io = RealSaveIo {
                a: SaveAddrs {
                    options_copy: cell,
                    ..fake_addrs(addr_of_fn(fake_save))
                },
            };
            assert_eq!(
                io.sync_header_charge(rm_arg),
                want,
                "{cell:#x} {cell_value:#x} {rm_arg:#x}"
            );
            assert_eq!(header_charge(), [0, 0], "書いてはいけない");
        }
        // ヘッダのポインタが0のReplayManager。
        GLOBALS.0[13].store(a32(&OPT_COPY, 0), Ordering::SeqCst);
        RM.0[(REPLAY_HEADER_PTR / 4) as usize].store(0, Ordering::SeqCst);
        assert_eq!(io.sync_header_charge(rm), ChargeSync::NoHeader);
        // ヘッダが読み取れない場所を指す。
        RM.0[(REPLAY_HEADER_PTR / 4) as usize].store(0x10, Ordering::SeqCst);
        assert_eq!(io.sync_header_charge(rm), ChargeSync::WriteFailed);
    }

    #[test]
    fn real_io_reads_the_header_date_and_name_from_their_offsets_and_refuses_bad_pointers() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        setup_fake_game();
        let rm = &RM as *const _ as usize as u32;
        let mut io = RealSaveIo {
            a: fake_addrs(addr_of_fn(fake_save)),
        };
        let put = |off: usize, bytes: &[u8]| {
            for (i, b) in bytes.iter().enumerate() {
                let at = off + i;
                let sh = (at % 4) * 8;
                let w = &HDR.0[at / 4];
                let old = w.load(Ordering::SeqCst);
                w.store(
                    (old & !(0xFF << sh)) | (u32::from(*b) << sh),
                    Ordering::SeqCst,
                );
            }
        };
        put(HEADER_DATE_OFFSET, b"26/10/14\0");
        put(HEADER_NAME_OFFSET, b"12:34:56\0");
        assert_eq!(
            io.replay_ident(rm),
            Some(HeaderIdent {
                date: *b"26/10/14\0",
                name: *b"12:34:56\0",
            })
        );
        // 隣のフィールド（日付の直前のワード・名前の直後の難易度）は読まない。
        put(HEADER_DATE_OFFSET - 1, b"Z");
        put(HEADER_NAME_OFFSET + HEADER_FIELD_LEN, b"Q");
        let got = io.replay_ident(rm).unwrap();
        assert_eq!(&got.date, b"26/10/14\0");
        assert_eq!(&got.name, b"12:34:56\0");
        RM.0[(REPLAY_HEADER_PTR / 4) as usize].store(0, Ordering::SeqCst);
        assert_eq!(io.replay_ident(rm), None, "見出しが 0");
        RM.0[(REPLAY_HEADER_PTR / 4) as usize].store(0x10, Ordering::SeqCst);
        assert_eq!(io.replay_ident(rm), None, "見出しが読めない場所");
        assert_eq!(io.replay_ident(0), None, "ReplayManager が 0");
        assert_eq!(io.replay_ident(0x10), None, "ReplayManager が読めない場所");
    }

    #[test]
    fn real_io_saves_a_four_chunk_match() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        for site in [
            [0xB9u8, 0xEC, 0x01, 0x01, 0x00],
            [0xB9u8, 0xEC, 0x01, 0x08, 0x00],
        ] {
            setup_fake_game();
            NODES.0[(8 * 4 + REPLAY_NODE_NEXT) as usize / 4]
                .store(a32(&NODES, 16), Ordering::SeqCst);
            NODES.0[(16 * 4 + REPLAY_NODE_NEXT) as usize / 4].store(0, Ordering::SeqCst);
            for (a, b) in BASE_SITE.iter().zip(site) {
                a.store(b, Ordering::SeqCst);
            }
            let base = u32::from_le_bytes([site[1], site[2], site[3], site[4]]);
            let h = Handoff::new();
            ready(&h);
            let mut d = Driver::new();
            let mut io = RealSaveIo {
                a: fake_addrs(addr_of_fn(fake_save)),
            };
            let h0 = HITS.load(Ordering::SeqCst);
            let mut out = Vec::new();
            for _ in 0..(crate::replay_save::MENU_SETTLE_TICKS + 5) {
                if let Some(a) = d.tick(&h, &mut io, None) {
                    out.push(a);
                }
            }
            assert_eq!(out, vec![Attempt::Recorded]);
            assert_eq!(HITS.load(Ordering::SeqCst), h0 + 1, "0x{base:X}: 呼ばない");
            let r = h.read_record().unwrap();
            assert!(r.called);
            assert_eq!(r.chunks[9], 4);
            assert_eq!(r.need, 0x1EC + 0x60 + 4 * 0x54D9);
            assert_eq!(r.base, base);
            assert_eq!(r.game_est, base + 0x60 + 4 * 0x54D9);
            assert_eq!(r.written, r.real);
            assert_eq!(flags_seen(), r.real);
        }
    }

    #[test]
    fn real_io_refuses_wrong_signature_and_playback() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        type Break = fn();
        let cases: [(u32, Break, Skip); 3] = [
            (addr_of_fn(wrong_save), || {}, Skip::Signature),
            (
                addr_of_fn(fake_save),
                || RM.0[(REPLAY_MODE / 4) as usize].store(1, Ordering::SeqCst),
                Skip::Playback,
            ),
            (
                addr_of_fn(fake_save),
                || BASE_SITE[0].store(0xB8, Ordering::SeqCst),
                Skip::EstimateUnreadable,
            ),
        ];
        for (f, brk, want) in cases {
            setup_fake_game();
            brk();
            let h = Handoff::new();
            ready(&h);
            let mut d = Driver::new();
            let mut io = RealSaveIo { a: fake_addrs(f) };
            let h0 = HITS.load(Ordering::SeqCst);
            let before = rng_now();
            let mut out = Vec::new();
            for _ in 0..(crate::replay_save::MENU_SETTLE_TICKS + 5) {
                if let Some(a) = d.tick(&h, &mut io, None) {
                    out.push(a);
                }
            }
            assert_eq!(out, vec![Attempt::Skipped(want)], "{want:?}");
            assert_eq!(HITS.load(Ordering::SeqCst), h0, "{want:?}: 呼んだ");
            assert_eq!(h.state(), ST_READY, "{want:?}");
            assert_eq!(rng_now(), before, "{want:?}");
        }
    }

    #[test]
    fn same_file_ansi_compares_identity() {
        let d = crate::replay_save::tests::temp_dir("identity");
        let a = d.join("a.rpy");
        let b = d.join("b.rpy");
        let fa = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&a)
            .unwrap();
        std::fs::write(&b, b"x").unwrap();
        let ansi = |p: &Path| p.to_str().unwrap().as_bytes().to_vec();
        assert_eq!(same_file_ansi(&ansi(&a), &fa), Ok(true));
        assert_eq!(same_file_ansi(&ansi(&b), &fa), Ok(false));
        assert!(same_file_ansi(&ansi(&d.join("none.rpy")), &fa).is_err());
        drop(fa);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn touch_handle_does_not_block_the_games_create_always() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = crate::replay_save::tests::temp_dir("touch_real");
        let f = d.join("th9_ud0001.rpy");
        std::fs::write(&f, b"").unwrap();
        crate::replay_save::tests::set_age(&f, 3600);
        RealVaultOs.touch(&f).unwrap();
        let m = std::fs::metadata(&f).unwrap();
        assert_eq!(m.len(), 0);
        let age = std::time::SystemTime::now()
            .duration_since(m.modified().unwrap())
            .unwrap_or_default();
        assert!(age.as_secs() < 60, "新しくなっていない（{age:?}）");
        let held = open_attributes_only(&f).unwrap();
        let game = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .open(&f);
        assert!(game.is_ok(), "ゲームの開き方が断られた: {game:?}");
        game.unwrap().write_all(b"T9RP").unwrap();
        drop(held);
        assert_eq!(std::fs::read(&f).unwrap(), b"T9RP");
        assert!(RealVaultOs.touch(&d.join("none.rpy")).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn script_tick_drives_the_saver_and_keeps_the_gate_open() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let _h = crate::stub::testkit::REAL_HOOK_TESTS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        use crate::script_win::{self as sw, tests as swt};
        let run = |armed: bool| -> (u32, u32) {
            sw::stop();
            crate::shot_win::set_off();
            crate::stub::testkit::set_fake(1, 3, 3, 1.0, 2.0);
            for a in swt::FAKE_DATA.iter() {
                a.store(0, Ordering::SeqCst);
            }
            sw::arm(
                higanr_core::script::parse("scene=3 wait=1 p1=Z hold=2\n").unwrap(),
                swt::fake_addrs(),
                swt::feed_fn_addr(),
                swt::local_fn_addr(),
            )
            .expect("arm");
            sw::start().expect("start");
            setup_fake_game();
            fake_addrs(addr_of_fn(fake_save)).store();
            ARMED.store(u32::from(armed), Ordering::SeqCst);
            let r0 = HANDOFF.skip_counts().1[Skip::NotReady as usize];
            for k in 0..30 {
                sw::script_on_tick(k);
            }
            let on = sw::SCRIPT_ON.load(Ordering::SeqCst);
            let retries = HANDOFF.skip_counts().1[Skip::NotReady as usize] - r0;
            ARMED.store(0, Ordering::SeqCst);
            sw::stop();
            assert_eq!(
                sw::progress().state,
                crate::scripted::RunState::Done,
                "台本が終わっていない"
            );
            (on, retries)
        };
        let (on, retries) = run(true);
        assert_eq!(on, 1, "自動保存が入っているのに分かれ道を閉じた");
        assert!(retries > 0, "script_on_tick から on_tick が呼ばれていない");
        let (on, retries) = run(false);
        assert_eq!(on, 0, "入っていないのに分かれ道を閉じない");
        assert_eq!(retries, 0);
    }

    #[test]
    fn the_worker_log_is_not_created_when_brief_and_hides_the_game_folder_and_addresses_when_detailed()
     {
        let dir = crate::test_dir::temp_dir("worker_log");
        // 公開用の走査が拾わないよう、ユーザーのフォルダのパスは組み立てて作る。
        let home = format!("C:{0}Users{0}alice", '\\');
        let game = format!("{home}\\Games\\th09");
        let exe = Path::new(&game);
        let mut w = open_worker_log(false, &dir, "a_replay.log", exe).unwrap();
        writeln!(w, "簡潔のときは捨てる").unwrap();
        drop(w);
        assert!(
            !dir.join("a_replay.log").exists(),
            "簡潔なのにファイルを作った"
        );
        let mut w = open_worker_log(true, &dir, "b_replay.log", exe).unwrap();
        writeln!(
            w,
            "準備: {game}\\Replay_HiganRTool\\x を開けない 198.51.100.9:40000"
        )
        .unwrap();
        drop(w);
        let text = std::fs::read_to_string(dir.join("b_replay.log")).unwrap();
        assert_eq!(
            text,
            "準備: <ゲーム>\\Replay_HiganRTool\\x を開けない 外:40000\n"
        );
        assert!(
            open_worker_log(true, &dir, "b_replay.log", exe).is_err(),
            "上書きしない"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_io_reads_the_round_boundary_from_the_games_memory_and_survives_bad_pointers() {
        use crate::th09_addr::{
            PLAYER_BOSS_ATTACKS, PLAYER_BOSS_REVERSALS, PLAYER_LIFE, PLAYER_SPELL_ATTACKS,
            STATS_SCORE,
        };
        use higanr_core::replay_rounds::SideSnap;
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        setup_fake_game();
        let mut io = RealSaveIo {
            a: fake_addrs(addr_of_fn(fake_save)),
        };
        assert_eq!(io.completed_rounds(), 0);
        GLOBALS.0[7].store(2, Ordering::SeqCst);
        GLOBALS.0[8].store(3599, Ordering::SeqCst);
        GLOBALS.0[4].store(1, Ordering::SeqCst);
        GLOBALS.0[5].store(1, Ordering::SeqCst);
        for (block, base) in [(&PLAYER_1, 4u32), (&PLAYER_2, 9)] {
            for (off, v) in [
                (PLAYER_LIFE, base),
                (PLAYER_SPELL_ATTACKS, base + 1),
                (PLAYER_BOSS_ATTACKS, base + 2),
                (PLAYER_BOSS_REVERSALS, base + 3),
            ] {
                block.0[(off / 4) as usize].store(v, Ordering::SeqCst);
            }
        }
        STATS_1.0[(STATS_SCORE / 4) as usize].store(1234, Ordering::SeqCst);
        STATS_2.0[(STATS_SCORE / 4) as usize].store(5678, Ordering::SeqCst);
        assert_eq!(io.completed_rounds(), 2);
        let b = io.read_boundary();
        let side = |life, c23, boss, rev, score| {
            Some(SideSnap {
                life,
                c23,
                boss,
                rev,
                score,
            })
        };
        assert_eq!(b.frames, 3599);
        assert_eq!(b.wins, [1, 1]);
        assert_eq!(b.side, [side(4, 5, 6, 7, 1234), side(9, 10, 11, 12, 5678)]);
        // 2PのPlayerが後始末済み（ポインタ0）で、1Pのスコアのブロックのポインタが読み取れないアドレスのとき: それぞれのサイドだけが読み取れない。例外は出ない。
        GLOBALS.0[10].store(0, Ordering::SeqCst);
        GLOBALS.0[11].store(0x10, Ordering::SeqCst);
        let b = io.read_boundary();
        assert_eq!(b.side, [None, None]);
        assert_eq!((b.frames, b.wins), (3599, [1, 1]));
        GLOBALS.0[11].store(a32(&STATS_1, 0), Ordering::SeqCst);
        assert_eq!(io.read_boundary().side[0], side(4, 5, 6, 7, 1234));
        // 不正な時計やUTCでない値ではなく、今の時刻（2023年以後）が返る。
        assert!(io.unix_secs() > 1_700_000_000);
    }

    #[test]
    fn the_addresses_for_the_round_log_are_the_ones_found_in_the_disassembly() {
        use crate::th09_addr::{
            PLAYER_BOSS_ATTACKS, PLAYER_BOSS_REVERSALS, PLAYER_SPELL_ATTACKS, STATS_SCORE,
        };
        let a = SaveAddrs::th09();
        // 値は逆アセンブルの命令の即値（`0x00415D81 incl 0x4a7e90`、`0x0041B069 mov $0x4a7dac,%esi`など）。名前では参照できないので値で書く。
        assert_eq!(a.completed_rounds, 0x004A_7E90);
        assert_eq!(a.round_frames, 0x004A_7E40);
        assert_eq!(a.players, [0x004A_7D94, 0x004A_7DCC]);
        assert_eq!(a.stats, [0x004A_7DAC, 0x004A_7DE4]);
        assert_eq!(a.players[1] - a.players[0], 0x38, "陣の間隔");
        assert_eq!(a.stats[1] - a.stats[0], 0x38, "陣の間隔");
        assert_eq!(
            (
                PLAYER_SPELL_ATTACKS,
                PLAYER_BOSS_ATTACKS,
                PLAYER_BOSS_REVERSALS,
                STATS_SCORE
            ),
            (0xB0, 0xB4, 0xB8, 0x04)
        );
        // 起動時に読めることを検証する範囲に新しいフィールドが全部入っている（入っていないと検証していない場所を直接読むことになる）。
        let ranges = a.direct_ranges();
        for addr in [
            a.completed_rounds,
            a.round_frames,
            a.players[0],
            a.players[1],
            a.stats[0],
            a.stats[1],
            a.options_copy,
        ] {
            assert!(ranges.contains(&(addr, 4)), "0x{addr:08X}");
        }
        // 設定のコピーのポインタのフィールドとチャージ型の位置は、ゲーム側の名前と同じ値（`net_game::write_charge`が生きた試合で書く先）。
        assert_eq!(a.options_copy, 0x004A_7E78);
        assert_eq!(OPT_CHARGE, 0xB4);
        // ヘッダの位置は、リプレイを書き換える側（core）の位置`+0x190`と同じ。
        assert_eq!(
            REPLAY_HEADER_CHARGE as usize,
            higanr_core::replay_rewrite::CHARGE_OFFSET
        );
        assert_eq!(REPLAY_HEADER_CHARGE, 0x190);
        // ワードへのコピーと戻しでフィールドが入れ替わらない（全部違う値で検証する）。
        let distinct = SaveAddrs {
            supervisor: 1,
            menu_flag: 2,
            loading: 3,
            game_mode: 4,
            manager_ptr: 5,
            wins: [6, 7, 8],
            rng: 9,
            save_fn: 10,
            est_base_site: 11,
            completed_rounds: 12,
            round_frames: 13,
            players: [14, 15],
            stats: [16, 17],
            options_copy: 18,
        };
        assert_eq!(SaveAddrs::from_words(distinct.words()), distinct);
        let mut seen = distinct.words().to_vec();
        seen.sort_unstable();
        assert_eq!(seen, (1..=18).collect::<Vec<u32>>());
    }

    #[test]
    fn the_confirmed_tick_hook_does_nothing_when_the_saver_is_off() {
        // 有効にしていない実行（`ARMED` = 0）で呼んでもゲームのメモリに触らず、パニックもしない。
        // 他の検査が`ARMED`を立てている間に当たっても、マッチが始まっていない記録は読まずに戻る。
        on_confirmed_tick();
    }

    #[test]
    fn a_panic_on_the_game_thread_stops_the_saver() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let _h = crate::stub::testkit::REAL_HOOK_TESTS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let state = || [&ARMED, &SEG_SAVED, &PANICKED].map(|a| a.load(Ordering::SeqCst));
        let before = PANICKED.swap(0, Ordering::SeqCst);
        set_seg_saved_for_test(false, true);
        with_driver(|_, _| panic!("検査: 有効でないのに呼んだ"));
        assert_eq!(state(), [0, 1, 0]);
        set_seg_saved_for_test(true, true);
        with_driver(|_, _| {});
        assert_eq!(state(), [1, 1, 0]);
        with_driver(|_, _| panic!("検査: 自動保存の中のパニック"));
        assert_eq!(state(), [0, 0, 1]);
        DRIVER.clear_poison();
        PANICKED.store(before, Ordering::SeqCst);
    }

    #[test]
    fn an_unreadable_direct_address_is_named() {
        let mut a = fake_addrs(0);
        assert_eq!(a.check_readable(), Ok(()));
        a.menu_flag = 1;
        assert_eq!(
            a.check_readable(),
            Err("直接読むアドレス 0x00000001（1 バイト）が読み取り不能".to_string())
        );
    }

    #[test]
    fn arm_is_off_by_default_and_checks_the_signature() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(arm(None, None, None, None), Ok(None));
        assert_eq!(
            arm(Some("[netplay]\nenable = 1\n"), None, None, None),
            Ok(None)
        );
        assert_eq!(
            arm(Some("[replay]\nenable = 0\n"), None, None, None),
            Ok(None)
        );
        assert!(arm(Some("[replay]\nenable = 1\nlayout = x\n"), None, None, None).is_err());
        let e = arm(Some("[replay]\nenable = 1\n"), None, None, None).unwrap_err();
        assert!(e.contains("保存関数"), "{e}");
        assert_eq!(ARMED.load(Ordering::SeqCst), 0);
        assert!(!armed());
    }
}
