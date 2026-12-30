//! アドレスを含むモジュール（exeかDLL）のファイル名と、モジュールの先頭からの位置（RVA）を調べる。ローダーとDLLが例外の記録に使う。
//! 先頭は`VirtualQuery`の`AllocationBase`、名前は`NtQueryVirtualMemory`が返すパスの最後の部分から取る。
//!
//! 例外で壊れたプロセスの中で走るので次の2つを守る:
//! - ヒープを確保しない
//! - `GetModuleFileNameW`を使わない。ローダーロックを取ることがあり、ロックを持つ別のスレッドがこのスレッドを待っていると止まる

use core::ffi::c_void;

use windows_sys::Wdk::Storage::FileSystem::NtQueryVirtualMemory;
use windows_sys::Win32::System::Memory::{MEM_IMAGE, MEMORY_BASIC_INFORMATION, VirtualQuery};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Module<'a> {
    /// ファイル名。フォルダはユーザー名を含むことがあるので入れない。取得できなければ`?`。
    pub name: &'a str,
    pub rva: u32,
}

/// `NtQueryVirtualMemory`が`MemoryMappedFilenameInformation`で書く形。先頭の3つがUNICODE_STRINGで、文字列はその直後に続く。`length`の単位はバイト。
#[repr(C)]
struct SectionName {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
    path: [u16; 300],
}

/// `MEMORY_INFORMATION_CLASS::MemoryMappedFilenameInformation`（winternl.h / ntifs.hの列挙の3番目）。
const MEMORY_MAPPED_FILENAME_INFORMATION: i32 = 2;

/// `addr`を含むモジュールを返す。モジュールの外なら`None`。名前は`name`に書き込み、入りきらなければ文字の境目で切る。
pub fn module_at(addr: usize, name: &mut [u8]) -> Option<Module<'_>> {
    let mut info = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: アドレスの領域を調べるだけ（`addr`を読み書きしない）。`info`は書き込み可能なMEMORY_BASIC_INFORMATIONで、その大きさを渡す。
    let got = unsafe {
        VirtualQuery(
            addr as *const c_void,
            &mut info,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if got == 0 || info.Type != MEM_IMAGE || info.AllocationBase.is_null() {
        return None;
    }
    let rva = addr.wrapping_sub(info.AllocationBase as usize) as u32;
    let mut section = SectionName {
        length: 0,
        maximum_length: 0,
        buffer: core::ptr::null_mut(),
        path: [0; 300],
    };
    // SAFETY: 自分のプロセス（疑似ハンドル）の`addr`のマッピングのパスを`section`に書かせるだけ。渡す大きさは`section`の大きさそのもの。
    let status = unsafe {
        NtQueryVirtualMemory(
            GetCurrentProcess(),
            addr as *const c_void,
            MEMORY_MAPPED_FILENAME_INFORMATION,
            (&mut section as *mut SectionName).cast(),
            size_of::<SectionName>(),
            core::ptr::null_mut(),
        )
    };
    let chars = usize::from(section.length) / 2;
    let len = if status >= 0 {
        file_name(section.path.get(..chars).unwrap_or(&[]), name)
    } else {
        0
    };
    let name = match name.get(..len).map(core::str::from_utf8) {
        Some(Ok(n)) if !n.is_empty() => n,
        _ => "?",
    };
    Some(Module { name, rva })
}

/// パス（UTF-16）の最後の部分（ファイル名）をUTF-8で`out`に書く。入りきらなければ文字の境目で切る。戻り値: 書いたバイト数
/// 不正なUTF-16は置き換え文字にする。
fn file_name(wide: &[u16], out: &mut [u8]) -> usize {
    let start = wide
        .iter()
        .rposition(|&c| c == u16::from(b'\\') || c == u16::from(b'/'))
        .map_or(0, |i| i + 1);
    let mut len = 0;
    for c in char::decode_utf16(wide.iter().skip(start).copied()) {
        let c = c.unwrap_or(char::REPLACEMENT_CHARACTER);
        let mut tmp = [0u8; 4];
        let enc = c.encode_utf8(&mut tmp).as_bytes();
        let Some(dst) = out.get_mut(len..len + enc.len()) else {
            break;
        };
        dst.copy_from_slice(enc);
        len += enc.len();
    }
    len
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;

    #[test]
    fn names_the_module_and_the_offset_inside_it() {
        let mut name = [0u8; 96];
        let at = names_the_module_and_the_offset_inside_it as *const () as usize;
        let m = module_at(at, &mut name).expect("自分の実行ファイル");
        let exe = std::env::current_exe().unwrap();
        assert_eq!(m.name, exe.file_name().unwrap().to_string_lossy());
        // SAFETY: 引数NULLは自分の実行ファイルの読み込み先頭を返すだけ。
        let base = unsafe { GetModuleHandleW(core::ptr::null()) } as usize;
        assert_eq!(m.rva as usize, at - base);

        let sys = GetCurrentThreadId as *const () as usize;
        let mut name = [0u8; 96];
        let m = module_at(sys, &mut name).expect("システムのDLL");
        assert!(m.name.to_ascii_lowercase().ends_with(".dll"), "{}", m.name);
        assert!(m.rva > 0);

        let on_stack = 0u32;
        let mut name = [0u8; 96];
        assert_eq!(module_at(&on_stack as *const u32 as usize, &mut name), None);
        assert_eq!(module_at(0x10, &mut name), None);
    }

    #[test]
    fn a_name_that_does_not_fit_is_a_question_mark() {
        let at = names_the_module_and_the_offset_inside_it as *const () as usize;
        assert_eq!(module_at(at, &mut []).unwrap().name, "?");
    }

    #[test]
    fn file_name_drops_folders_and_cuts_on_char_boundaries() {
        let wide: Vec<u16> = format!("C:{0}Users{0}someone{0}ゲーム{0}HiganRTool.dll", '\\')
            .encode_utf16()
            .collect();
        let mut out = [0u8; 64];
        let n = file_name(&wide, &mut out);
        assert_eq!(&out[..n], b"HiganRTool.dll");

        let wide: Vec<u16> = "x/彼岸.dll".encode_utf16().collect();
        let mut out = [0u8; 4];
        let n = file_name(&wide, &mut out);
        assert_eq!(&out[..n], "彼".as_bytes(), "2 文字目は入らないので落とす");

        let n = file_name(&[0xD800, u16::from(b'a')], &mut [0u8; 8]);
        assert_eq!(n, 4, "孤立したサロゲートは置き換え文字（3 バイト）");
        assert_eq!(file_name(&[], &mut [0u8; 8]), 0);
    }
}
