//! ゲームのメモリの確保・解放の関数の入口（`th09_addr::ALLOC_SITES`）にinline detourを書くための部品。
//! 入口のアセンブリは`rollback_win.rs`にあり、このファイルの静的変数を読む。
//! `SiteDetourEnv`は入力のフックと共通の`detour::install_detour`を入口ごとに使うための包み。
#![forbid(unsafe_code)]

use core::sync::atomic::AtomicU32;
use std::time::{Duration, Instant};

use crate::detour::DetourEnv;
use crate::hook::{HookEnv, ThreadRef, WriteDone};
use crate::stub;
use crate::ticks::{CopyRow, SlotRead};

/// 入口の数（`th09_addr::ALLOC_SITES`の行の数と同じ）。
pub const SITE_COUNT: usize = 5;

/// ゲームのスレッドのID。入口は`fs:[0x24]`（今のスレッドのID）と比べてゲームのスレッドの呼び出しかどうかを見分ける。
/// inline detourを書く前に設定する。0のままだと全部がほかのスレッドの呼び出しとして扱われる。
pub static ALLOC_MAIN_TID: AtomicU32 = AtomicU32::new(0);
/// 入口ごとのトランポリンのアドレス。入口が元の関数へ進むときに飛ぶ。JMPを書く前に`SiteDetourEnv::set_trampoline`が設定する。
pub static ALLOC_TRAMPS: [AtomicU32; SITE_COUNT] = [const { AtomicU32::new(0) }; SITE_COUNT];

/// 入口の番号ごとにアセンブリのアドレスを答えてトランポリンのアドレスを受け取る。本物は`rollback_play`にある。
pub trait EntryHost {
    /// 入口`site`のアセンブリのアドレス。
    fn entry_address(&self, site: usize) -> u32;
    /// 入口`site`のトランポリンのアドレスを設定する（JMPを書く前）。
    fn set_trampoline(&mut self, site: usize, addr: u32);
}

/// 入口`site`に使う`DetourEnv`。`detour::install_detour`に渡す。
/// スレッドの停止・コードの読み書き・トランポリンのページは`inner`（本物）へそのまま渡す。入口とトランポリンのアドレスだけは`host`に聞く。
/// `set_original_target`などの入力のフックの静的変数を設定するメソッドは何もしない。渡すと設置済みの入力のフックを書き換えてしまう。
pub struct SiteDetourEnv<'a> {
    pub inner: &'a mut dyn DetourEnv,
    pub host: &'a mut dyn EntryHost,
    pub site: usize,
}

impl HookEnv for SiteDetourEnv<'_> {
    fn open_other_threads(&mut self) -> Result<Vec<ThreadRef>, u32> {
        self.inner.open_other_threads()
    }
    fn suspend(&mut self, t: ThreadRef) -> bool {
        self.inner.suspend(t)
    }
    fn resume(&mut self, t: ThreadRef) -> bool {
        self.inner.resume(t)
    }
    fn close(&mut self, t: ThreadRef) {
        self.inner.close(t)
    }
    fn eip(&mut self, t: ThreadRef) -> Option<u32> {
        self.inner.eip(t)
    }
    fn read_code(&mut self, addr: u32, buf: &mut [u8]) -> bool {
        self.inner.read_code(addr, buf)
    }
    fn write_code(&mut self, addr: u32, bytes: &[u8]) -> Result<WriteDone, u32> {
        self.inner.write_code(addr, bytes)
    }
    fn set_original_target(&mut self, _target: u32) {}
    fn set_window(&mut self, _addr: u32) {}
    fn set_copy_table(&mut self, _rows: &[CopyRow]) {}
    fn set_render_only_exit(&mut self, _addr: u32) {}
    fn entry_address(&self) -> u32 {
        self.host.entry_address(self.site)
    }
    fn match_entry_address(&self) -> u32 {
        self.host.entry_address(self.site)
    }
    fn set_match_original(&mut self, _target: u32) {}
    fn sleep_ms(&mut self, ms: u32) {
        self.inner.sleep_ms(ms)
    }
    fn now_ms(&self) -> u64 {
        self.inner.now_ms()
    }
    fn counter(&self) -> u32 {
        self.inner.counter()
    }
}

impl DetourEnv for SiteDetourEnv<'_> {
    fn alloc_trampoline(&mut self, len: usize) -> Result<u32, u32> {
        self.inner.alloc_trampoline(len)
    }
    fn write_and_seal_trampoline(&mut self, addr: u32, bytes: &[u8]) -> Result<(), u32> {
        self.inner.write_and_seal_trampoline(addr, bytes)
    }
    fn free_trampoline(&mut self, addr: u32) {
        self.inner.free_trampoline(addr)
    }
    fn set_trampoline(&mut self, addr: u32) {
        self.host.set_trampoline(self.site, addr)
    }
    fn detour_entry_address(&self) -> u32 {
        self.host.entry_address(self.site)
    }
}

/// ゲームのスレッドのIDを入力のフックが書いた最後のtickの記録から読む。
/// 記録がなければ`wait_ms`まで待つ。それでも見つからなければ`None`。
pub fn wait_game_thread_id(wait_ms: u64) -> Option<u32> {
    let t0 = Instant::now();
    loop {
        let next = stub::next_seq();
        if next > 0
            && let SlotRead::Record(s) = stub::read_slot(next.wrapping_sub(1))
            && s.rec.tid != 0
        {
            return Some(s.rec.tid);
        }
        if t0.elapsed() >= Duration::from_millis(wait_ms) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(dev_assets)]
    use crate::sites::hex_bytes;
    use crate::sites::{SiteDef, check_table};
    use crate::th09_addr::{ALLOC_SITES, FORBIDDEN, SITES};

    #[cfg(dev_assets)]
    const NOTE: &str = include_str!("../../../analysis/notes/th09_rollback_E1.md");

    #[test]
    fn alloc_sites_pass_the_table_checks_and_do_not_touch_sites() {
        assert_eq!(ALLOC_SITES.len(), SITE_COUNT);
        assert_eq!(check_table(ALLOC_SITES, FORBIDDEN), Ok(()));
        let mut both: Vec<SiteDef> = SITES.to_vec();
        both.extend_from_slice(ALLOC_SITES);
        assert_eq!(check_table(&both, FORBIDDEN), Ok(()));
        for d in ALLOC_SITES {
            assert!(
                matches!(d.kind, crate::sites::Use::Detour { .. }),
                "{} が detour の行でない",
                d.name
            );
        }
    }

    #[cfg(dev_assets)]
    #[test]
    fn alloc_sites_appear_in_the_note() {
        let start = NOTE.find("## 9. ").expect("ノートに §9 が無い");
        let sec = &NOTE[start..];
        for d in ALLOC_SITES {
            let crate::sites::Use::Detour { instr_lens } = d.kind else {
                panic!("{} が detour の行でない", d.name);
            };
            let line = sec
                .lines()
                .find(|l| l.starts_with(&format!("| `{}` ", d.name)))
                .unwrap_or_else(|| panic!("ノート §9 の表に {} の行が無い", d.name));
            let addr = format!("`0x{:08X}`", d.addr);
            let hex = format!("`{}`", hex_bytes(d.expected));
            let lens = format!(
                "[{}]",
                instr_lens
                    .iter()
                    .map(|l| l.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            );
            assert!(
                line.contains(&addr),
                "{}: 行に {addr} が無い: {line}",
                d.name
            );
            assert!(line.contains(&hex), "{}: 行に {hex} が無い: {line}", d.name);
            assert!(
                line.contains(&lens),
                "{}: 行に {lens} が無い: {line}",
                d.name
            );
        }
    }
}
