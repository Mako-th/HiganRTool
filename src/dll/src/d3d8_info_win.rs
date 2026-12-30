//! 読み込まれているd3d8.dllの場所・大きさ・バージョン情報を集める。クラッシュしたときにOSのd3d8.dllか差し替えられたものかを見分けるため。
//! 本ログの行の文は`higanr_core::d3d8_module`が作る。
//! 読み取りのスレッドで1回呼ぶ。version.dllのAPIはローダーロックの外で使うのでDllMainの中では呼ばない。
//! ファイルは読むだけで、ゲームのフォルダには何も書かない。

use core::ffi::c_void;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use higanr_core::d3d8_module::{self, D3d8Module, VersionFields};
use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::{GetSystemDirectoryW, GetWindowsDirectoryW};

use crate::win::module_path;

/// バージョン情報のブロックの上限（バイト）。壊れた値で大きな確保をしないため。
const MAX_VERSION_BLOCK: u32 = 1 << 20;

/// 翻訳の表で値が見つからないときに試す言語（上位16ビット）とコードページ（下位16ビット）。リソースを作るツールが最もよく書く組み合わせ。
/// 言語は`0409` = 米国英語、`0411` = 日本語、`0000` = 指定なし。コードページは`04B0` = Unicode、`04E4` = 1252
const FALLBACK_LANGS: [u32; 4] = [0x0409_04B0, 0x0409_04E4, 0x0411_04B0, 0x0000_04B0];

fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn path_wide_nul(p: &Path) -> Vec<u16> {
    OsStr::new(p)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// プロセスに読み込まれている`d3d8.dll`の情報。読み込まれていなければ`None`。
pub fn loaded_d3d8() -> Option<D3d8Module> {
    let name = wide_nul("d3d8.dll");
    // SAFETY: 0終わりのUTF-16の名前。読み込み済みのモジュールを取得するだけで参照カウントは増えない。
    let h = unsafe { GetModuleHandleW(name.as_ptr()) };
    (!h.is_null()).then(|| module_facts(h))
}

/// モジュール`h`の場所・大きさ・バージョン情報。取得できなかったフィールドは`None`。
fn module_facts(h: HMODULE) -> D3d8Module {
    let path = module_path(h);
    let game_dir = module_path(core::ptr::null_mut())
        .and_then(|e| e.parent().map(|d| d.display().to_string()));
    D3d8Module {
        path: path.as_ref().map(|p| p.display().to_string()),
        game_dir,
        system_dirs: system_dirs(),
        size: path
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len()),
        version: path.as_deref().map(version_fields).unwrap_or_default(),
    }
}

/// システムのフォルダの一覧。32ビットのプロセスから見えるもの（64ビットのWindowsではSysWOW64）に、Windowsのフォルダの下のSystem32とSysWOW64を足す。
/// Wineなどでは`GetSystemDirectoryW`の答えと読み込み元のパスの綴りが違うことがあるため。
fn system_dirs() -> Vec<String> {
    let mut v = Vec::new();
    if let Some(s) = fill_dir(|buf| {
        // SAFETY: 書き込み可能な`buf`の長さをそのまま渡す。
        unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) }
    }) {
        v.push(s);
    }
    if let Some(w) = fill_dir(|buf| {
        // SAFETY: 同上。
        unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) }
    }) {
        v.push(format!("{w}\\System32"));
        v.push(format!("{w}\\SysWOW64"));
    }
    v
}

/// フォルダのパスを返すWin32の関数を`call`で呼び、文字列にする。
/// `call`の戻り値: 0 = 失敗、バッファの長さ以下 = 書いた文字数、それより大きい = 必要な長さ
fn fill_dir(call: impl Fn(&mut [u16]) -> u32) -> Option<String> {
    let mut buf = vec![0u16; 260];
    let mut n = call(&mut buf) as usize;
    if n > buf.len() {
        buf = vec![0u16; n];
        n = call(&mut buf) as usize;
    }
    (n > 0 && n <= buf.len()).then(|| String::from_utf16_lossy(&buf[..n]))
}

/// ファイルのバージョン情報の4フィールド（読むだけ）。
fn version_fields(path: &Path) -> VersionFields {
    let Some(block) = read_version_block(path) else {
        return VersionFields::default();
    };
    let mut langs = translations(&block);
    langs.extend(FALLBACK_LANGS);
    let get = |name: &str| {
        langs.iter().find_map(|l| {
            query_string(&block, &format!("\\StringFileInfo\\{l:08x}\\{name}"))
                .filter(|s| !s.trim().is_empty())
        })
    };
    VersionFields {
        description: get("FileDescription"),
        product: get("ProductName"),
        version: get("FileVersion"),
        company: get("CompanyName"),
    }
}

fn read_version_block(path: &Path) -> Option<Vec<u8>> {
    let w = path_wide_nul(path);
    let mut handle = 0u32;
    // SAFETY: 0終わりのUTF-16のパスと書き込み可能なu32。ファイルを読むだけ。
    let size = unsafe { GetFileVersionInfoSizeW(w.as_ptr(), &mut handle) };
    if size == 0 || size > MAX_VERSION_BLOCK {
        return None;
    }
    let mut block = vec![0u8; size as usize];
    // SAFETY: `block`は`size`バイトの書き込み可能な領域（GetFileVersionInfoSizeWが答えた大きさ）。第2引数は予約で0。
    let ok = unsafe { GetFileVersionInfoW(w.as_ptr(), 0, size, block.as_mut_ptr().cast()) };
    (ok != 0).then_some(block)
}

/// `VerQueryValueW`の答え（先頭のアドレス, 長さ）。答えが`block`の外を指していたら`None`。
/// 長さの単位は聞くものによって違う。文字列は文字数、翻訳の表はバイト数。
fn query(block: &[u8], sub: &str) -> Option<(usize, u32)> {
    let w = wide_nul(sub);
    let mut ptr: *mut c_void = core::ptr::null_mut();
    let mut len = 0u32;
    // SAFETY: `block`はGetFileVersionInfoWが埋めたブロック。呼び出しの間生きている。名前は0終わりのUTF-16。
    // 答えのポインタは`block`の中を指す（下で範囲をチェックしてから読む）。
    let ok = unsafe { VerQueryValueW(block.as_ptr().cast(), w.as_ptr(), &mut ptr, &mut len) };
    let start = ptr as usize;
    let base = block.as_ptr() as usize;
    (ok != 0 && !ptr.is_null() && len != 0 && start >= base && start < base + block.len())
        .then_some((start, len))
}

/// 文字列の値（`\StringFileInfo\<言語とコードページ>\<名前>`）。
fn query_string(block: &[u8], sub: &str) -> Option<String> {
    let (start, len) = query(block, sub)?;
    let end = block.as_ptr() as usize + block.len();
    // 長さが範囲を越えていればブロックの終わりで切る。読むのは最初の0の手前まで。
    let avail = (end - start) / 2;
    let n = (len as usize).min(avail);
    let units: Vec<u16> = (0..n)
        .map(|i| {
            // SAFETY: `start + 2 * i + 2 <= end`を上の`avail`でチェックした（`block`の中）。アラインされていなくてもよい読み取り。
            unsafe { ((start + 2 * i) as *const u16).read_unaligned() }
        })
        .take_while(|&u| u != 0)
        .collect();
    Some(String::from_utf16_lossy(&units))
}

/// 翻訳の表（値がどの言語とコードページで入っているか）を読む。8組まで。
/// 戻り値は上位16ビットが言語、下位16ビットがコードページ。`StringFileInfo`の枝の名前と同じ並びにそろえてある。
fn translations(block: &[u8]) -> Vec<u32> {
    let Some((start, bytes)) = query(block, "\\VarFileInfo\\Translation") else {
        return Vec::new();
    };
    let end = block.as_ptr() as usize + block.len();
    let n = ((bytes as usize).min(end - start) / 4).min(8);
    (0..n)
        .map(|i| {
            // SAFETY: `start + 4 * i + 4 <= end`を上の`min`でチェックした（`block`の中）。アラインされていなくてもよい読み取り。
            let v = unsafe { ((start + 4 * i) as *const u32).read_unaligned() };
            // 表の値は下位16ビットが言語で上位16ビットがコードページ。枝の名前は言語 → コードページの順。
            v.rotate_right(16)
        })
        .collect()
}

/// 本ログに書く1行。パニックしてもこの後の起動の手順が止まらないようにここで受けて1行にする。
pub fn d3d8_line() -> String {
    std::panic::catch_unwind(|| d3d8_module::line(loaded_d3d8().as_ref()))
        .unwrap_or_else(|_| "d3d8.dllの情報: 取得不能（パニック）".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kernel32() -> HMODULE {
        let name = wide_nul("kernel32.dll");
        // SAFETY: 0終わりのUTF-16の名前。kernel32は全プロセスに読み込み済み。
        unsafe { GetModuleHandleW(name.as_ptr()) }
    }

    /// kernel32はWindowsにもWineにもあり、FileVersionとCompanyNameを持つ。
    #[test]
    fn version_fields_of_a_real_system_dll_are_read() {
        let p = module_path(kernel32()).expect("kernel32 のパス");
        let v = version_fields(&p);
        assert!(
            v.version.as_deref().is_some_and(|s| s.contains('.')),
            "{v:?}"
        );
        assert!(v.company.as_deref().is_some_and(|s| !s.is_empty()), "{v:?}");
    }

    /// 言語とコードページを取り違えても予備の組み合わせで値は読めてしまう。そのため表そのものを見る。
    #[test]
    fn translation_table_is_language_then_code_page() {
        let p = module_path(kernel32()).expect("kernel32 のパス");
        let block = read_version_block(&p).expect("バージョン情報のブロック");
        let t = translations(&block);
        assert!(!t.is_empty(), "翻訳の表が空");
        assert!(
            t.iter()
                .all(|v| matches!(v & 0xFFFF, 0 | 0x03A4 | 0x04B0 | 0x04E4)),
            "下位 16 ビットがコードページになっていない: {t:08x?}"
        );
    }

    #[test]
    fn a_system_dll_is_placed_in_the_system_folder() {
        let m = module_facts(kernel32());
        let line = d3d8_module::line(Some(&m));
        assert!(line.contains("システムフォルダ"), "{line}");
        assert!(m.size.is_some_and(|s| s > 0), "{m:?}");
    }

    #[test]
    fn a_dll_that_is_not_loaded_is_reported_as_such() {
        let name = wide_nul("d3d8.dll");
        // SAFETY: 0終わりのUTF-16の名前。読み込み済みかを調べるだけ。
        let loaded = unsafe { !GetModuleHandleW(name.as_ptr()).is_null() };
        if !loaded {
            assert_eq!(loaded_d3d8(), None);
            assert!(d3d8_line().contains("読み込まれていません"));
        }
    }

    #[test]
    fn a_missing_file_gives_empty_fields_not_a_panic() {
        let v = version_fields(Path::new("Z:\\no\\such\\dir\\none.dll"));
        assert_eq!(v, VersionFields::default());
    }
}
