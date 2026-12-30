//! 接続コードの受け渡しに使うファイルの名前と置き場。
//! dllの`net_code`とローダーの`code_relay`が両方ともこの定義を使う。食い違うとローダーは誰も読まない所へ書くことになる。
//!
//! 置き場はDLLのフォルダの`code\`。iniの`code_dir`で変えられる。
//! - `my_code.txt`: 自分のコード。dllが書く。接続したら消す
//! - `peer_code.txt`: 相手のコード。人かローダーが書く。dllは読むだけ
//! - `status.txt`: 今の状態。dllが書く。ローダーがウィンドウの「状態」の行に出す
//! - `mode.txt`: ローダーのウィンドウで選んだ同期方式。ローダーが書いてdllが読む。対象のゲームのpidが入っている
//! - `clip_out.txt`・`clip_in.txt`: クリップボードの代わり（開発用の`clipboard = file`のとき）。dllはコピーする文字を`clip_out.txt`へ書き、貼る文字を`clip_in.txt`から読む
//!
//! 書き直すときは一時的な名前（`<名前>.tmp`）に書いてから置き換える。読む側が書きかけを見ないようにするため。
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::time::Duration;

/// 置き場の既定（DLLのフォルダから）。
pub const CODE_DIR: &str = "code";
pub const MY_CODE_FILE: &str = "my_code.txt";
pub const PEER_CODE_FILE: &str = "peer_code.txt";
pub const STATUS_FILE: &str = "status.txt";
/// `peer_code.txt`を置き換える前の一時的な名前（ローダー用）。`tmp_name(PEER_CODE_FILE)`と同じ値にする。
pub const PEER_TMP_FILE: &str = "peer_code.txt.tmp";
/// 中の`pid`がこのプロセスと違えばdllは使わない。
pub const MODE_FILE: &str = "mode.txt";
/// `tmp_name(MODE_FILE)`と同じ値にする。
pub const MODE_TMP_FILE: &str = "mode.txt.tmp";

pub const CLIP_OUT_FILE: &str = "clip_out.txt";
pub const CLIP_IN_FILE: &str = "clip_in.txt";
/// クリップボードの形式`CF_UNICODETEXT`（0で終わるUTF-16。`winuser.h`の値）。windows-sysの定義を使うにはOleのfeatureが要るのでここに書く。
pub const CF_UNICODETEXT: u32 = 13;

/// ローダーとDLLが相手のファイルを読む間隔。人が貼ってからDLLが接続し始めるまでの待ちの上限になる。
pub const POLL: Duration = Duration::from_millis(250);

/// 読むファイルの上限（B）。いちばん長いコードは354文字でBOMと空行を足しても1 KBに届かない。越えた分は読まない。
pub const MAX_FILE_BYTES: u64 = 4096;

pub fn tmp_name(name: &str) -> String {
    format!("{name}.tmp")
}

/// 相手の名前を含む1行をファイルやコンソールへ出す前に制御文字（ESC・改行・NULなど）・行の区切り・文字の向きを変える文字を`?`にする。
/// 名前は相手が決めるのでそのまま出すと`status.txt`の行を増やしたりコンソールの画面を操作したりできてしまう。
pub fn plain_line(s: &str) -> String {
    s.chars()
        .map(|c| {
            let hostile = c.is_control()
                || matches!(
                    c,
                    '\u{2028}'
                        | '\u{2029}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                );
            if hostile { '?' } else { c }
        })
        .collect()
}

/// 接続コードの置き場。`setting`はiniの`code_dir`（なければ`code`）。相対パスは`dll_dir`からの位置。`dll_dir`が分からず相対パスなら`None`。
pub fn code_dir(dll_dir: Option<&Path>, setting: Option<&str>) -> Option<PathBuf> {
    match dll_dir {
        Some(d) => Some(code_dir_under(d, setting)),
        None => {
            let p = Path::new(setting.unwrap_or(CODE_DIR));
            p.is_absolute().then(|| p.to_path_buf())
        }
    }
}

/// `dll_dir`が必ず分かるローダー用。
pub fn code_dir_under(dll_dir: &Path, setting: Option<&str>) -> PathBuf {
    let p = Path::new(setting.unwrap_or(CODE_DIR));
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        dll_dir.join(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_names_are_fixed_and_do_not_collide() {
        assert_eq!(
            [CODE_DIR, MY_CODE_FILE, PEER_CODE_FILE, STATUS_FILE],
            ["code", "my_code.txt", "peer_code.txt", "status.txt"]
        );
        assert_eq!(tmp_name(PEER_CODE_FILE), PEER_TMP_FILE);
        assert_eq!((MODE_FILE, MODE_TMP_FILE), ("mode.txt", "mode.txt.tmp"));
        assert_eq!(tmp_name(MODE_FILE), MODE_TMP_FILE);
        assert_eq!(
            (CLIP_OUT_FILE, CLIP_IN_FILE),
            ("clip_out.txt", "clip_in.txt")
        );
        let names = [
            MY_CODE_FILE.to_string(),
            PEER_CODE_FILE.to_string(),
            STATUS_FILE.to_string(),
            MODE_FILE.to_string(),
            tmp_name(MY_CODE_FILE),
            tmp_name(STATUS_FILE),
            PEER_TMP_FILE.to_string(),
            MODE_TMP_FILE.to_string(),
            CLIP_OUT_FILE.to_string(),
            CLIP_IN_FILE.to_string(),
            tmp_name(CLIP_OUT_FILE),
        ];
        for (i, a) in names.iter().enumerate() {
            for b in &names[i + 1..] {
                assert_ne!(a, b);
            }
        }
        assert_eq!(POLL, Duration::from_millis(250));
        assert_eq!(MAX_FILE_BYTES, 4096);
    }

    #[test]
    fn plain_line_replaces_control_and_direction_characters_only() {
        assert_eq!(plain_line("Bob\u{1b}[2J\r\nX\0y\u{85}"), "Bob?[2J??X?y?");
        assert_eq!(
            plain_line("a\u{2028}b\u{202E}c\u{2067}d\u{200F}e"),
            "a?b?c?d?e"
        );
        // 普通の名前（日本語・空白・記号・絵文字）は変えない。
        assert_eq!(plain_line("ほげ 太郎_1 (x) 😀"), "ほげ 太郎_1 (x) 😀");
    }

    #[test]
    fn code_dir_is_under_the_dll_folder_unless_absolute() {
        let dll = Path::new(r"C:\tool\bin");
        for (setting, want) in [
            (None, r"C:\tool\bin\code"),
            (Some("code_b"), r"C:\tool\bin\code_b"),
            (Some(r"D:\x\codes"), r"D:\x\codes"),
        ] {
            assert_eq!(code_dir(Some(dll), setting), Some(PathBuf::from(want)));
            assert_eq!(code_dir_under(dll, setting), PathBuf::from(want));
        }
        assert_eq!(code_dir(None, None), None);
        assert_eq!(code_dir(None, Some("code_b")), None);
        assert_eq!(
            code_dir(None, Some(r"D:\x\codes")),
            Some(PathBuf::from(r"D:\x\codes"))
        );
    }
}
