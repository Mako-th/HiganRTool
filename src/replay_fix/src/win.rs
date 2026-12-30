//! Windowsだけの部分。引数を読み、ウィンドウを開くか`--batch`を実行する。ファイルを選ぶ標準のダイアログもこの下にある。

mod dialogs;
mod ui;

use std::ffi::OsString;
use std::path::Path;

use higanr_core::lang::Lang;
use higanrtool_replay_fix::cli::{self, Command, EXIT_USAGE};
use higanrtool_replay_fix::text::Text;
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

fn os_lang() -> Lang {
    // SAFETY: 引数のない読み取りだけの関数。
    Lang::from_langid(unsafe { GetUserDefaultUILanguage() })
}

/// Win32へ渡す終端0つきのUTF-16。
fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn message_box(text: &str, caption: &str) {
    let (t, c) = (wide_nul(text), wide_nul(caption));
    // SAFETY: 2つの文字列とも終端0つきで呼びの間生きている。親のウィンドウはなし（null）。
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            t.as_ptr(),
            c.as_ptr(),
            MB_OK | MB_ICONERROR,
        )
    };
}

fn write_log(path: &Path, text: &str) {
    // `--batch`にはウィンドウがなく失敗を知らせる先がない。書けなくても終了コードは正しく返す。
    let _ = std::fs::write(path, text);
}

/// 終了コードを返す。
pub fn main() -> i32 {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match cli::parse(args) {
        Ok(Command::Gui { paths, lang }) => {
            let lang = lang.unwrap_or_else(os_lang);
            match ui::run(lang, &paths) {
                Ok(()) => 0,
                Err(e) => {
                    message_box(&e, Text(lang).title());
                    1
                }
            }
        }
        Ok(Command::Batch {
            pair,
            paths,
            log,
            lang,
        }) => {
            let (code, text) = cli::run_batch(pair, &paths, lang.unwrap_or_else(os_lang));
            if let Some(log) = log {
                write_log(&log, &text);
            }
            code
        }
        Err(e) => {
            let lang = os_lang();
            let t = Text(lang);
            let head = if e.0.is_empty() {
                String::new()
            } else {
                format!("{}\n\n", e.0)
            };
            message_box(&format!("{head}{}", t.usage()), t.title());
            EXIT_USAGE
        }
    }
}
