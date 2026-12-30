//! iniファイルの読み込みと上書きしない移動。

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

/// `read_ini_raw`の本文だけを返す検査用の関数。
#[cfg(test)]
pub(crate) fn read_ini_at(
    loc: &crate::net_config::Located,
    fallback: Option<&str>,
) -> Result<Option<String>, String> {
    Ok(read_ini_raw(loc, fallback)?.map(|(text, _)| text))
}

/// iniを読む。戻り値は本文と、Shift_JISとして読んだかどうか（UTF-8でなかったとき）。
/// DLLのフォルダのiniがなければ`fallback`を返す。`fallback`も`None`なら`Ok(None)`（ネットワークなしで動く）。
/// ローダーが渡したiniがないのは渡し方の誤りなので、ネットワークなしとみなさずエラーにする。
/// `fallback`: 利用者へ配布するバージョンで既定のiniを書き出せなかったときに代わりに使う中身
fn read_ini_raw(
    loc: &crate::net_config::Located,
    fallback: Option<&str>,
) -> Result<Option<(String, bool)>, String> {
    let path = &loc.path;
    match std::fs::read(path) {
        Ok(b) => decode_ini(b)
            .map(Some)
            .map_err(|why| format!("{} {why}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && loc.from_env.is_none() => {
            Ok(fallback.map(|t| (t.to_string(), false)))
        }
        Err(e) => Err(format!("{} 読み込み不能: {e}", path.display())),
    }
}

/// iniを読み、誤りの行を空行にした本文とその注を返す（`ini_lenient::clean`）。
/// Shift_JISとして読んだときは先頭にその注を足す。
pub(crate) fn read_ini_cleaned(
    loc: &crate::net_config::Located,
    fallback: Option<&str>,
) -> Result<Option<higanr_core::ini_lenient::Cleaned>, String> {
    Ok(read_ini_raw(loc, fallback)?.map(|(text, sjis)| {
        let mut c = higanr_core::ini_lenient::clean(&text);
        if sjis {
            c.notes
                .insert(0, higanr_core::ini_lenient::IniNote::encoding());
        }
        c
    }))
}

/// UTF-8のiniはそのまま読む。そうでなければShift_JIS（CP932）として読む。どちらでもなければ断る。
fn decode_ini(bytes: Vec<u8>) -> Result<(String, bool), String> {
    match String::from_utf8(bytes) {
        Ok(s) => Ok((s, false)),
        Err(e) => higanr_core::ini_store::decode(e.as_bytes())
            .map(|s| (s, true))
            .ok_or_else(|| "が UTF-8 でも Shift_JIS でもありません".to_string()),
    }
}

fn wide(p: &Path) -> Vec<u16> {
    OsStr::new(p)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// `from`を`to`へ移す。`to`が既にあれば移さない。エラーの値は`GetLastError`。
/// フラグ0の`MoveFileExW`は上書きせず、別のドライブへのコピーもしない。`std::fs::rename`は上書きのフラグで呼ぶので使わない。
pub(crate) fn move_no_replace(from: &Path, to: &Path) -> Result<(), u32> {
    let (f, t) = (wide(from), wide(to));
    // SAFETY: どちらも0で終わるUTF-16の列で呼び出しの間生きている。フラグは0。
    let ok = unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), 0) };
    if ok == 0 {
        // SAFETY: 引数のない呼び出し。直前のMoveFileExWの結果を指す。
        return Err(unsafe { GetLastError() });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script_win::tests::temp_dir;

    #[test]
    fn ini_missing_is_none_only_for_the_dll_folder() {
        use crate::net_config::Located;
        let d = temp_dir("ini_at");
        let at = |name: &str, env: Option<&'static str>| Located {
            path: d.join(name),
            from_env: env,
        };
        assert_eq!(read_ini_at(&at("HiganRTool.ini", None), None), Ok(None));
        let e = read_ini_at(&at("two_host.ini", Some("HIGANRTOOL_INI")), None).unwrap_err();
        assert!(e.contains("two_host.ini"), "{e}");
        std::fs::write(d.join("two_host.ini"), "[netplay]\nenable = 0\n").unwrap();
        assert_eq!(
            read_ini_at(&at("two_host.ini", Some("HIGANRTOOL_INI")), None),
            Ok(Some("[netplay]\nenable = 0\n".to_string()))
        );
        std::fs::write(d.join("bad.ini"), [0xFFu8, 0xFE]).unwrap();
        assert!(read_ini_at(&at("bad.ini", None), None).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 検査用: 文字列をShift_JIS（CP932）のバイト列にする。表せない文字があればNone。
    fn to_cp932(text: &str) -> Option<Vec<u8>> {
        use windows_sys::Win32::Globalization::{WC_NO_BEST_FIT_CHARS, WideCharToMultiByte};
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut out = vec![0u8; wide.len() * 2 + 4];
        let mut used_default = 0i32;
        // SAFETY: 入力は`wide.len()`個のu16。出力先は`out.len()`バイト書き込み可能。既定の文字はNULL（使われたかどうかだけ`used_default`で見る）。
        let n = unsafe {
            WideCharToMultiByte(
                932,
                WC_NO_BEST_FIT_CHARS,
                wide.as_ptr(),
                wide.len() as i32,
                out.as_mut_ptr(),
                out.len() as i32,
                core::ptr::null(),
                &mut used_default,
            )
        };
        if n <= 0 || used_default != 0 {
            return None;
        }
        out.truncate(n as usize);
        Some(out)
    }

    #[test]
    fn a_shift_jis_ini_is_read_again_as_shift_jis_and_noted_once() {
        use crate::net_config::Located;
        use higanr_core::ini_lenient::NoteKind;
        let d = temp_dir("sjis");
        let at = |name: &str| Located {
            path: d.join(name),
            from_env: None,
        };
        // 利用者へ配布するiniの「〜」（U+301C）はShift_JISにない（全角チルダU+FF5Eが同じ区点）ので検査用に直してから符号化する。
        let dist = include_str!("../../../../scripts/dist/HiganRTool.ini")
            .replace("\r\n", "\n")
            .replace('\u{301C}', "\u{FF5E}")
            .replace(
                "name = HiganRTool",
                "name = 日本語のなまえ ; 名前のコメント",
            );
        let bytes = to_cp932(&dist).expect("Shift_JIS にできる文字だけ");
        assert!(String::from_utf8(bytes.clone()).is_err(), "UTF-8 ではない");
        std::fs::write(d.join("sjis.ini"), &bytes).unwrap();
        let c = read_ini_cleaned(&at("sjis.ini"), None).unwrap().unwrap();
        assert_eq!(c.text, dist, "日本語のコメントと値が読み戻せる");
        assert_eq!(
            c.notes.iter().map(|n| n.kind).collect::<Vec<_>>(),
            vec![NoteKind::Encoding]
        );
        let s = crate::net_config::from_text(&c.text).unwrap().unwrap();
        assert_eq!(
            s.name,
            crate::net_config::DEFAULT_NAME,
            "日本語の名前は使えない文字なので既定"
        );
        assert_eq!(s.ini_notes, vec![], "ネットワークの設定側の注は無い");
        // UTF-8の同じ内容は読み直さず、注もない。
        std::fs::write(d.join("utf8.ini"), dist.as_bytes()).unwrap();
        let c = read_ini_cleaned(&at("utf8.ini"), None).unwrap().unwrap();
        assert_eq!((c.text.as_str(), c.notes.len()), (dist.as_str(), 0));
        // どちらの文字コードでもないバイト列は断る。
        std::fs::write(d.join("bad.ini"), [0x80u8, 0x80, 0xFF]).unwrap();
        let e = read_ini_cleaned(&at("bad.ini"), None).unwrap_err();
        assert!(e.contains("bad.ini") && e.contains("Shift_JIS"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
