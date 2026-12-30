//! ローダーが使うファイルとフォルダの場所を決める。
//! ツールのフォルダがゲームのフォルダの中にあるかどうかもここで判定する。中ならログも更新も受け渡しのファイルも書かない。

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::game_pick;

pub const INI_FILE: &str = "HiganRTool.ini";
/// ログのフォルダの名前。DLLの`win::open_log`と同じ値にする。
pub const LOGS_DIR: &str = "logs";

/// DLLが読むiniの場所。DLLの`net_config::locate`と同じ順で探す。
/// 1. `flag`（`--ini`）
/// 2. `inherited`（親のプロセスから継いだ環境変数）
/// 3. DLLのフォルダの`HiganRTool.ini`
///
/// 環境変数が空か相対パスならNone。このときDLLはネットワークの準備をしない。
pub fn ini_location(
    flag: Option<&Path>,
    inherited: Option<&OsStr>,
    dll_dir: &Path,
) -> Option<PathBuf> {
    if let Some(f) = flag {
        return Some(f.to_path_buf());
    }
    match inherited {
        Some(v) => {
            let p = PathBuf::from(v);
            (!v.is_empty() && p.is_absolute()).then_some(p)
        }
        None => Some(dll_dir.join(INI_FILE)),
    }
}

fn normalize(p: &Path) -> String {
    let mut s = p.to_string_lossy().replace('/', "\\").to_lowercase();
    while s.ends_with('\\') {
        s.pop();
    }
    s
}

pub fn is_same_or_inside(dir: &Path, root: &Path) -> bool {
    let d = normalize(dir);
    let r = normalize(root);
    if r.is_empty() {
        return false;
    }
    d == r || (d.starts_with(&r) && d[r.len()..].starts_with('\\'))
}

/// ツールのフォルダに`th09.exe`があるか、ツールのフォルダがゲームのフォルダと同じかその下にあるかどうか。
pub fn tool_is_in_game(tool_dir: &Path, game_dir: &Path) -> bool {
    in_game_folder(tool_dir) || is_inside_game(tool_dir, game_dir)
}

/// `dir`に`th09.exe`があるかどうか。あれば更新の置き換えも後始末もしない。
fn in_game_folder(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|rd| {
        rd.flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(game_pick::GAME_EXE)
        })
    })
}

/// `tool_dir`が`game_dir`と同じかその下かどうか。
/// 渡されたままのパスと、`..`やジャンクションや8.3形式の短い名前を解決したパスの両方で比べ、片方でも当てはまれば中とみなす。
/// 間違えてゲームのフォルダに書くより、ログを書かない方がよいため。
fn is_inside_game(tool_dir: &Path, game_dir: &Path) -> bool {
    is_same_or_inside(tool_dir, game_dir)
        || is_same_or_inside(&resolved(tool_dir), &resolved(game_dir))
}

/// 存在する所までを`canonicalize`で解決し、存在しない残りはそのまま足す。
/// `canonicalize`が付ける`\\?\`は外す。付いたままだと普通のパスと比べられない。
fn resolved(p: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(p) {
        return strip_verbatim(c);
    }
    match (p.parent(), p.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => resolved(parent).join(name),
        _ => p.to_path_buf(),
    }
}

fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => p,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::temp_dir;

    #[test]
    fn ini_is_located_like_the_dll() {
        let dll = Path::new(r"C:\tool\bin");
        let flag = Path::new(r"C:\s\two_host.ini");
        assert_eq!(
            ini_location(Some(flag), Some(OsStr::new(r"C:\x\y.ini")), dll),
            Some(flag.to_path_buf())
        );
        assert_eq!(
            ini_location(None, Some(OsStr::new(r"C:\x\y.ini")), dll),
            Some(PathBuf::from(r"C:\x\y.ini"))
        );
        assert_eq!(
            ini_location(None, None, dll),
            Some(PathBuf::from(r"C:\tool\bin\HiganRTool.ini"))
        );
        assert_eq!(ini_location(None, Some(OsStr::new("")), dll), None);
        assert_eq!(
            ini_location(None, Some(OsStr::new(r"rel\y.ini")), dll),
            None
        );
    }

    #[test]
    fn a_path_that_climbs_back_into_the_game_folder_is_inside() {
        let root = temp_dir("climb");
        let game = root.join("game");
        let sub = game.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        let tricky = root.join("other").join("..").join("game").join("sub");
        assert!(is_inside_game(&tricky, &game));
        let upper = PathBuf::from(sub.to_string_lossy().to_uppercase());
        assert!(is_inside_game(&upper, &game));
        assert!(!is_inside_game(&root.join("other"), &game));
        assert!(!is_inside_game(&root.join("game2").join("x"), &game));
        // ゲームのフォルダがない（まだ存在しない）ときも綴りが中なら中。
        assert!(is_inside_game(
            &root.join("nogame").join("logs"),
            &root.join("nogame")
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn in_game_folder_is_known_from_the_exe_in_the_folder() {
        let root = temp_dir("in_game_rule");
        let sub = root.join("Game").join("tools");
        std::fs::create_dir_all(&sub).expect("フォルダ");
        assert!(!in_game_folder(&sub), "th09.exe が無い");
        std::fs::write(sub.join("Th09.Exe"), "x").expect("大文字小文字違い");
        assert!(in_game_folder(&sub), "exe のフォルダの th09.exe");
        std::fs::remove_dir_all(&root).expect("後片づけ");
    }

    #[test]
    fn a_tool_folder_is_in_the_game_by_either_rule() {
        let root = temp_dir("either");
        let (game, tool) = (root.join("game"), root.join("tool"));
        std::fs::create_dir_all(game.join("sub")).unwrap();
        std::fs::create_dir_all(&tool).unwrap();
        assert!(!tool_is_in_game(&tool, &game));
        assert!(tool_is_in_game(&game.join("sub"), &game), "下の階層");
        std::fs::write(tool.join("th09.exe"), "x").unwrap();
        assert!(tool_is_in_game(&tool, &game), "th09.exe が同居");
        let _ = std::fs::remove_dir_all(&root);
    }
}
