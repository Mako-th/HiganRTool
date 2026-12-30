//! DllMainの中でゲームのコードを書き換えるときの共通の手順。
//! 1. ゲームがまだデバイスを作っていないことを調べる（`require_no_device`）
//! 2. 書く場所の命令を期待するバイト列と照合する（`verify_site`）
//! 3. 書いて読み直す（`write_checked`）
//! 4. 結果を本ログの1行にする（`report`）
//!
//! この時期はゲームの主スレッドがまだ走っていないのでほかのスレッドを止めずに書く。走り出した後の書き換えは`hook.rs`と`detour.rs`でする。
#![forbid(unsafe_code)]

use higanr_core::patch;

use crate::hook::{HookEnv, WriteDone};
use crate::sites::SiteDef;

/// 照合が合わなかったときに疑う相手の既定の文（`verify_site`の`culprit`）。
pub const OTHER_TOOL: &str = "このフック地点を書き換えるツールがあります";

/// 差し替えられなかった理由。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fail {
    /// ゲームのコードは元のまま。
    NotWritten(String),
    /// 書いたが読み直しが合わないか、元のバイト列に戻せなかった。書き換わっている可能性がある。
    Unverified(String),
}

impl Fail {
    #[cfg(test)]
    pub fn why(&self) -> &str {
        match self {
            Fail::NotWritten(why) | Fail::Unverified(why) => why,
        }
    }
}

impl From<String> for Fail {
    fn from(why: String) -> Fail {
        Fail::NotWritten(why)
    }
}

impl From<&str> for Fail {
    fn from(why: &str) -> Fail {
        Fail::NotWritten(why.to_string())
    }
}

/// 自分のプロセスのコードの読み書き。本物は`RealHook`。
pub trait CodeMem {
    /// 戻り値: 読めたかどうか
    fn read(&mut self, addr: u32, buf: &mut [u8]) -> bool;
    /// 失敗したら`GetLastError`の値を返す。
    fn write(&mut self, addr: u32, bytes: &[u8]) -> Result<WriteDone, u32>;
}

impl<T: HookEnv> CodeMem for T {
    fn read(&mut self, addr: u32, buf: &mut [u8]) -> bool {
        self.read_code(addr, buf)
    }
    fn write(&mut self, addr: u32, bytes: &[u8]) -> Result<WriteDone, u32> {
        self.write_code(addr, bytes)
    }
}

/// ゲームがまだデバイスを作っていないことを調べる。`device_cell`はデバイスへのポインタが入るアドレス。
/// 0でなければゲームはもう走り出しているので`Err`を返す。呼び手は書かない。
pub fn require_no_device(env: &mut dyn CodeMem, device_cell: u32) -> Result<(), String> {
    let mut cell = [0u8; 4];
    if !env.read(device_cell, &mut cell) {
        return Err(format!("{device_cell:#010X} が読み取り不能"));
    }
    if u32::from_le_bytes(cell) != 0 {
        return Err("デバイスが既に存在（ゲームの実行後の注入）".to_string());
    }
    Ok(())
}

/// `site`の命令が期待するバイト列と全部合うかを調べる。`culprit`は合わなかったときに疑う相手の文。
pub fn verify_site(env: &mut dyn CodeMem, site: &SiteDef, culprit: &str) -> Result<(), String> {
    let mut seen = vec![0u8; site.expected.len()];
    if !env.read(site.addr, &mut seen) {
        return Err(format!(
            "{:#010X} から {} バイトの読み取り不能（th09.exe のないプロセスの可能性）",
            site.addr,
            seen.len()
        ));
    }
    patch::verify(&seen, site.expected).map_err(|e| {
        format!(
            "{:#010X} の命令が期待と不一致（{e:?}）。別のバージョンの th09.exe か、{culprit}",
            site.addr
        )
    })
}

/// `at`へ`new`を書き、読み直して同じかを調べる。照合は呼び手が先に済ませる。
pub fn write_checked(env: &mut dyn CodeMem, at: u32, new: &[u8]) -> Result<WriteDone, Fail> {
    let done = env
        .write(at, new)
        .map_err(|code| format!("{at:#010X} へ書き込み不能（GetLastError = {code}）"))?;
    let mut back = vec![0u8; new.len()];
    if !env.read(at, &mut back) || back != new {
        return Err(Fail::Unverified(format!(
            "{at:#010X} へ書いた後の読み直しが不一致: {back:02X?}"
        )));
    }
    Ok(done)
}

/// `site`を照合し、全部合ったときだけその中の`at`へ`new`を書いて読み直す。
pub fn replace(
    env: &mut dyn CodeMem,
    site: &SiteDef,
    at: u32,
    new: &[u8],
    culprit: &str,
) -> Result<WriteDone, Fail> {
    let inside = at
        .checked_sub(site.addr)
        .is_some_and(|off| off as usize + new.len() <= site.expected.len());
    if !inside {
        return Err(format!("{at:#010X} が照合する範囲の外（表の誤り）").into());
    }
    verify_site(env, site, culprit)?;
    write_checked(env, at, new)
}

/// 成功の文の末尾に付ける括弧の中身。
pub fn done_text(done: &WriteDone) -> String {
    format!(
        "保護を戻せた: {}、命令キャッシュを流せた: {}",
        done.protect_restored, done.flushed
    )
}

/// `catch_unwind`で受けた書き換えの結果を本ログの1行にする。`kept`は書かなかったときにゲームがどう動くかの文。
/// 戻り値は（差し替えたかどうか, 行）。差し替えた行は詳細なログだけに書く。
pub fn report(r: std::thread::Result<Result<String, Fail>>, kept: &str) -> (bool, String) {
    match r {
        Ok(Ok(s)) => (true, format!("設置: {s}")),
        Ok(Err(Fail::NotWritten(why))) => (false, format!("設置: 非差し替え（{kept}）: {why}")),
        Ok(Err(Fail::Unverified(why))) => (
            false,
            format!("設置: 書き込み後の検証に失敗（書き換わっている可能性があります）: {why}"),
        ),
        Err(_) => (
            false,
            "設置: パニックを受けました（書いたかどうかは分からない）。".to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::th09_addr::LOST_SLEEP_SITES;

    /// 1つの範囲だけが読み書きできるメモリ。`garble`なら書いた最後のバイトが化ける。
    struct Mem {
        base: u32,
        bytes: Vec<u8>,
        writes: usize,
        fail: Option<u32>,
        garble: bool,
    }
    impl Mem {
        fn new(base: u32, bytes: &[u8]) -> Mem {
            Mem {
                base,
                bytes: bytes.to_vec(),
                writes: 0,
                fail: None,
                garble: false,
            }
        }
    }
    impl CodeMem for Mem {
        fn read(&mut self, addr: u32, buf: &mut [u8]) -> bool {
            let Some(o) = addr.checked_sub(self.base).map(|o| o as usize) else {
                return false;
            };
            let Some(s) = self.bytes.get(o..o + buf.len()) else {
                return false;
            };
            buf.copy_from_slice(s);
            true
        }
        fn write(&mut self, addr: u32, bytes: &[u8]) -> Result<WriteDone, u32> {
            if let Some(code) = self.fail {
                return Err(code);
            }
            let o = (addr - self.base) as usize;
            self.bytes[o..o + bytes.len()].copy_from_slice(bytes);
            if self.garble {
                self.bytes[o + bytes.len() - 1] ^= 0xFF;
            }
            self.writes += 1;
            Ok(WriteDone {
                protect_restored: true,
                flushed: false,
            })
        }
    }

    #[test]
    fn a_device_or_an_unreadable_cell_refuses() {
        let at = 0x1000;
        assert_eq!(require_no_device(&mut Mem::new(at, &[0; 4]), at), Ok(()));
        for i in 0..4 {
            let mut cell = [0u8; 4];
            cell[i] = 1;
            let e = require_no_device(&mut Mem::new(at, &cell), at).unwrap_err();
            assert!(e.contains("デバイスが既に存在"), "{i}: {e}");
        }
        let e = require_no_device(&mut Mem::new(at, &[0; 3]), at).unwrap_err();
        assert_eq!(e, "0x00001000 が読み取り不能");
    }

    #[test]
    fn replace_writes_inside_the_site_only_after_every_byte_matches() {
        let site = LOST_SLEEP_SITES[0];
        let n = site.expected.len();
        let new = [0x11u8, 0x22];
        for i in 0..n {
            let mut m = Mem::new(site.addr, site.expected);
            m.bytes[i] ^= 0xFF;
            let e = replace(&mut m, &site, site.addr, &new, "疑う相手").unwrap_err();
            assert!(
                e.why().ends_with("別のバージョンの th09.exe か、疑う相手"),
                "{e:?}"
            );
            assert_eq!(m.writes, 0, "バイト {i}");
        }
        // 範囲の最後の2バイトは書ける。1バイトでもはみ出せば照合が合っていても書かない。
        let last = site.addr + n as u32 - 2;
        let mut m = Mem::new(site.addr, site.expected);
        let done = replace(&mut m, &site, last, &new, OTHER_TOOL).expect("範囲の中");
        assert_eq!(
            done_text(&done),
            "保護を戻せた: true、命令キャッシュを流せた: false"
        );
        assert_eq!(&m.bytes[..n - 2], &site.expected[..n - 2]);
        assert_eq!(&m.bytes[n - 2..], &new);
        for at in [last + 1, site.addr - 1] {
            let mut m = Mem::new(site.addr, site.expected);
            assert!(replace(&mut m, &site, at, &new, OTHER_TOOL).is_err());
            assert_eq!(m.writes, 0, "{at:#X}");
        }
    }

    #[test]
    fn a_failed_write_and_a_bad_readback_are_told_apart() {
        let site = LOST_SLEEP_SITES[0];
        let mut m = Mem::new(site.addr, site.expected);
        m.fail = Some(5);
        let e = write_checked(&mut m, site.addr, &[0x11, 0x22]).unwrap_err();
        assert!(
            matches!(&e, Fail::NotWritten(w) if w.ends_with("へ書き込み不能（GetLastError = 5）")),
            "{e:?}"
        );
        let mut m = Mem::new(site.addr, site.expected);
        m.garble = true;
        let e = write_checked(&mut m, site.addr, &[0x11, 0x22]).unwrap_err();
        assert!(
            matches!(&e, Fail::Unverified(w) if w.ends_with("へ書いた後の読み直しが不一致: [11, DD]")),
            "{e:?}"
        );
    }

    #[test]
    fn only_a_replacement_reports_success() {
        assert_eq!(
            report(Ok(Ok("書いた".into())), "今のまま"),
            (true, "設置: 書いた".to_string())
        );
        assert_eq!(
            report(Ok(Err("理由".into())), "今のまま"),
            (false, "設置: 非差し替え（今のまま）: 理由".to_string())
        );
        let (ok, line) = report(Ok(Err(Fail::Unverified("理由".into()))), "今のまま");
        assert!(
            !ok && !line.contains("非差し替え")
                && !line.contains("今のまま")
                && line.ends_with(": 理由"),
            "{line}"
        );
        let (ok, line) = report(Err(Box::new("x")), "今のまま");
        assert!(!ok && line.contains("パニック"), "{line}");
    }
}
