//! ゲームのメニューから保存したリプレイのパスを読み、印を足してよいファイルかどうかを決める。
//!
//! ゲームが保存関数`0x00420C60`を呼ぶのは2か所。渡すパスはexeのフォルダからの相対パスになる:
//! - 保存の画面（`0x004297F1`）: `replay/th9_%.2d.rpy`（書式は`0x0048FA84`）。番号は 枠 + 1（枠は25個）
//! - 内蔵のネット対戦の自動保存（`0x00429BF6`）: `./replay/th9_udn%.3d.rpy`（書式は`0x0048FA68`）。番号は1から数えて空いている最初の番号。1000個とも埋まっていると1000（`0x00429B8D`〜`0x00429BC0`）
//!
//! 印を足すのはこの2つの形のファイルだけ。`..`・絶対パス・別のフォルダは断る。
#![forbid(unsafe_code)]

/// 保存の画面の枠の数（`0x00426DAB`の`cmp $0x19`）。保管庫の`vault::PACK50_HALF`もこの値を使う。
pub const SLOTS: u8 = 25;
/// 内蔵のネット対戦の自動保存の番号の上限（`0x00429BBA cmp $0x3e8,%edi`）。
pub const UDN_MAX: u16 = 1000;
/// ファイルの更新時刻が保存の始まりよりこれだけ前でも今回書かれたものとみなす（ミリ秒）。
/// FATの更新時刻は2秒単位に切り捨てられる。時計の粗さの分も足して3秒にした。
pub const MTIME_SLACK_MS: u64 = 3000;

/// 保存関数に渡されたパスの種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuSavePath {
    /// 保存の画面の枠（1〜25）。
    Slot(u8),
    /// 内蔵のネット対戦の自動保存の番号（1〜1000）。
    Udn(u16),
}

/// 保存の画面の枠`n`（1〜25）のファイル名（書式`th9_%.2d.rpy`、`0x0048FA84`の`replay/`の後ろ）。
pub fn slot_file_name(n: u16) -> String {
    format!("th9_{n:02}.rpy")
}

impl MenuSavePath {
    /// exeのフォルダからの相対パス（`/`区切り。先頭の`./`は付けない）。
    pub fn relative(&self) -> String {
        match self {
            MenuSavePath::Slot(n) => format!("replay/{}", slot_file_name(u16::from(*n))),
            MenuSavePath::Udn(n) => format!("replay/th9_udn{n:03}.rpy"),
        }
    }
}

/// 数字だけの文字列（`min_width`桁以上4桁まで）を数にする。`+`・空白・数字以外が混ざれば`None`。桁数がちょうど合うかは呼び手が見る。
fn digits(s: &str, min_width: usize) -> Option<u16> {
    if s.len() < min_width || s.len() > 4 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// 保存関数に渡されたパスを2つの形のどちらかとして読む。形が違えば`None`。
/// `path`はNULを含まないANSIのバイト列。2つの形はASCIIだけなのでコードページによらず読める。
/// 読めたパスは`relative()`で同じ文字列に戻る（先頭の`./`を除く）。そのため`..`や別のフォルダは通らない。
pub fn parse_save_path(path: &[u8]) -> Option<MenuSavePath> {
    let s = core::str::from_utf8(path).ok()?;
    if let Some(num) = s
        .strip_prefix("./replay/th9_udn")
        .and_then(|r| r.strip_suffix(".rpy"))
    {
        let n = digits(num, 3)?;
        // `%.3d`は3桁未満を0で埋める。余分な0（0001）は作らない。
        return ((1..=UDN_MAX).contains(&n) && (n >= 1000 || num.len() == 3))
            .then_some(MenuSavePath::Udn(n));
    }
    let num = s
        .strip_prefix("replay/th9_")
        .and_then(|r| r.strip_suffix(".rpy"))?;
    let n = digits(num, 2)?;
    (num.len() == 2 && (1..=u16::from(SLOTS)).contains(&n)).then_some(MenuSavePath::Slot(n as u8))
}

/// ファイルが今回の保存で書かれたものかどうか。どちらの時刻もUNIX時刻のミリ秒。
/// 保存に失敗すると前に保存した古いファイルが残っていることがある。そのファイルに印を足さないために調べる。
pub fn written_since(mtime_ms: u64, started_ms: u64) -> bool {
    mtime_ms.saturating_add(MTIME_SLACK_MS) >= started_ms
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_games_forms_are_read() {
        assert_eq!(
            parse_save_path(b"replay/th9_01.rpy"),
            Some(MenuSavePath::Slot(1))
        );
        assert_eq!(
            parse_save_path(b"replay/th9_25.rpy"),
            Some(MenuSavePath::Slot(25))
        );
        assert_eq!(
            parse_save_path(b"./replay/th9_udn001.rpy"),
            Some(MenuSavePath::Udn(1))
        );
        assert_eq!(
            parse_save_path(b"./replay/th9_udn999.rpy"),
            Some(MenuSavePath::Udn(999))
        );
        assert_eq!(
            parse_save_path(b"./replay/th9_udn1000.rpy"),
            Some(MenuSavePath::Udn(1000))
        );
    }

    #[test]
    fn the_games_own_format_strings_make_paths_that_are_read() {
        // ゲームの書式と同じ形のパスを作り、読んだ結果が食い違わないかを見る。
        for n in 1..=SLOTS {
            let p = format!("replay/th9_{n:02}.rpy");
            let r = parse_save_path(p.as_bytes()).unwrap();
            assert_eq!(r, MenuSavePath::Slot(n));
            assert_eq!(r.relative(), p);
        }
        for n in 1..=UDN_MAX {
            let p = format!("./replay/th9_udn{n:03}.rpy");
            let r = parse_save_path(p.as_bytes()).unwrap();
            assert_eq!(r, MenuSavePath::Udn(n));
            assert_eq!(format!("./{}", r.relative()), p);
        }
    }

    #[test]
    fn other_shapes_are_refused() {
        for bad in [
            &b""[..],
            b"replay/th9_00.rpy",
            b"replay/th9_26.rpy",
            b"replay/th9_1.rpy",
            b"replay/th9_001.rpy",
            b"replay/th9_+1.rpy",
            b"replay/th9_ 1.rpy",
            b"./replay/th9_01.rpy",
            b"replay/th9_udn001.rpy",
            b"./replay/th9_udn000.rpy",
            b"./replay/th9_udn01.rpy",
            b"./replay/th9_udn0001.rpy",
            b"./replay/th9_udn1001.rpy",
            b"./replay/th9_udn10000.rpy",
            b"../replay/th9_01.rpy",
            b"replay/../th9_01.rpy",
            b"replay\\th9_01.rpy",
            b"/replay/th9_01.rpy",
            b"C:/replay/th9_01.rpy",
            b"replay/th9_01.rpy ",
            b"replay/th9_01.rpy\0",
            b"replay/th9_01.RPY",
            b"Replay/th9_01.rpy",
            b"other/th9_01.rpy",
            b"replay/th9_01.rpyx",
            b"\x83\x8a/th9_01.rpy",
            b"\xB6\xAB/replay/th9_01.rpy",
            b"replay/\xB6\xAB/th9_01.rpy",
        ] {
            assert_eq!(
                parse_save_path(bad),
                None,
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn an_old_file_does_not_count_as_this_save() {
        let start = 1_000_000_000_000u64;
        assert!(written_since(start, start));
        assert!(written_since(start + 5_000, start));
        // FATの2秒刻みで切り捨てた時刻（最大2秒前）に粗い時計の分が加わっても通る。
        assert!(written_since(start - 2_000, start));
        assert!(written_since(start - 2_999, start));
        assert!(written_since(start - MTIME_SLACK_MS, start));
        assert!(!written_since(start - MTIME_SLACK_MS - 1, start));
        assert!(!written_since(0, start));
        assert!(written_since(u64::MAX, u64::MAX));
    }
}
