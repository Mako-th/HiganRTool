//! 起動しようとしているth09.exeがもう動いているかどうかを調べるための計算。同じパスのth09.exeを同じゲームとみなす。
//! プロセスの一覧と名前つきミューテックスはローダーの`single`が扱う。
//! 8.3形式の短い名前は展開しないので呼び出し側が`canonicalize`した絶対パスを渡す。

/// パスを比べるための形にする。区切り・`.`と`..`・`\\?\`の接頭辞をそろえ、小文字にする（NTFSは大文字小文字を区別しない）。
/// 例: `\\?\C:\a` → `c:\a`、`\\?\UNC\s\x` → `\\s\x`
pub fn normalize_path(path: &str) -> String {
    let s = path.replace('/', "\\");
    let (unc, rest) = if let Some(r) = s.strip_prefix("\\\\?\\UNC\\") {
        (true, r)
    } else if let Some(r) = s.strip_prefix("\\\\?\\") {
        (false, r)
    } else if let Some(r) = s.strip_prefix("\\\\") {
        (true, r)
    } else {
        (false, s.as_str())
    };
    let mut parts: Vec<&str> = Vec::new();
    for c in rest.split('\\') {
        match c {
            "" | "." => {}
            // ドライブ名（先頭の要素）より上へは戻らない。
            ".." => {
                if parts.len() > 1 {
                    parts.pop();
                }
            }
            c => parts.push(c),
        }
    }
    let joined = parts.join("\\");
    let out = if unc { format!("\\\\{joined}") } else { joined };
    out.to_lowercase()
}

pub fn same_path(a: &str, b: &str) -> bool {
    normalize_path(a) == normalize_path(b)
}

/// パスの最後の要素（ファイル名）。区切りは`\`と`/`。
pub fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// プロセスの一覧（pidと実行ファイル名）から`target`と同じ名前のもののpidを返す。自分は除く。
/// 先に名前で絞るのは全プロセスのフルパスを調べずに済ませるため。権限がなくて調べられないものもある。
pub fn same_name_pids(procs: &[(u32, String)], target: &str, own_pid: u32) -> Vec<u32> {
    let want = file_name(target).to_lowercase();
    procs
        .iter()
        .filter(|(pid, name)| *pid != own_pid && name.to_lowercase() == want)
        .map(|(pid, _)| *pid)
        .collect()
}

/// 花映塚が起動時に作る二重起動防止のミューテックスの名前（`0x0042D909 push $0x490244`のCreateMutexA）。
/// 永夜抄も同じ名前を使う。このミューテックスがあれば花映塚か永夜抄が動いている。
pub const GAME_MUTEX: &str = "Touhou 08 App";

/// 2つのローダーが同時に走ったときに確認から起動までを1つずつ順にするためのミューテックスの名前。
/// ゲームのパスごとに違う名前になるので別のフォルダにある検査用のコピーは並べて起動できる。
/// `Local\`はWindowsのセッションごとに別になる接頭辞。名前にはほかに`\`を使えないのでパスはFNV-1aの64ビットにする。
pub fn lock_name(target: &str) -> String {
    let mut h = crate::digest::FNV_BASIS;
    for b in normalize_path(target).bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(crate::digest::FNV_PRIME);
    }
    format!("Local\\HiganRTool_Launch_{h:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = r"C:\Games\Touhou\th09.exe";

    #[test]
    fn paths_compare_without_case_separator_or_prefix_differences() {
        assert!(same_path(A, r"c:\games\TOUHOU\TH09.EXE"));
        assert!(same_path(A, r"\\?\C:\Games\Touhou\th09.exe"));
        assert!(same_path(A, "C:/Games/Touhou/th09.exe"));
        assert!(same_path(A, r"C:\Games\\Touhou\.\th09.exe"));
        assert!(same_path(A, r"C:\Games\Other\..\Touhou\th09.exe"));
        assert!(same_path(
            r"\\?\UNC\srv\share\th09.exe",
            r"\\SRV\Share\th09.exe"
        ));
    }

    #[test]
    fn different_folders_or_names_are_different_games() {
        assert!(!same_path(A, r"C:\Games\Touhou_b\th09.exe"));
        assert!(!same_path(A, r"C:\Games\Touhou\th09b.exe"));
        assert!(!same_path(A, r"D:\Games\Touhou\th09.exe"));
        // 先頭の区切りの数が違うだけのUNCとドライブは別物。
        assert!(!same_path(r"\\srv\th09.exe", r"srv\th09.exe"));
    }

    #[test]
    fn dot_dot_does_not_climb_above_the_drive() {
        assert_eq!(normalize_path(r"C:\..\..\a"), r"c:\a");
    }

    #[test]
    fn only_same_named_other_processes_are_candidates() {
        let procs = vec![
            (10, "TH09.exe".to_string()),
            (11, "th09.exe".to_string()),
            (12, "th09b.exe".to_string()),
            (13, "explorer.exe".to_string()),
        ];
        assert_eq!(same_name_pids(&procs, A, 99), vec![10, 11]);
        // 自分のpidは除く。
        assert_eq!(same_name_pids(&procs, A, 10), vec![11]);
        assert!(same_name_pids(&[], A, 1).is_empty());
        assert_eq!(file_name(A), "th09.exe");
        assert_eq!(file_name("th09.exe"), "th09.exe");
    }

    #[test]
    fn lock_name_follows_the_game_path_only() {
        let n = lock_name(A);
        assert_eq!(n, lock_name(r"\\?\c:\GAMES\touhou\TH09.exe"));
        assert_ne!(n, lock_name(r"C:\Games\Touhou_b\th09.exe"));
        assert!(n.starts_with("Local\\HiganRTool_Launch_"));
        // 名前に区切りの`\`は1つだけ（`Local\`の後ろ）。
        assert_eq!(n.matches('\\').count(), 1, "{n}");
    }
}
