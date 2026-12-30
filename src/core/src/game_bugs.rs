//! 花映塚の不具合のうち直すかどうかを利用者が選べるものの設定（iniの`[bugs]`）。
//! 直す処理はdllにある（`lyrica_color_win.rs`）。
#![forbid(unsafe_code)]

use crate::ini::Ini;

pub const SECTION: &str = "bugs";
/// リリカの2PカラーでStoryかExtraの9面に入ると花映塚が終了する不具合を直すかどうか。
pub const LYRICA_KEY: &str = "lyrica_2p_color";

/// `[bugs] lyrica_2p_color`を読む。カテゴリかキーがなければ直す。
/// 知らないキーと`0`・`1`以外の値は断る。綴りの誤りで無効にしたつもりが有効のままになるのを防ぐ。
pub fn lyrica_from_ini(ini: &Ini) -> Result<bool, String> {
    for (k, line) in ini.keys(SECTION) {
        if k != LYRICA_KEY {
            return Err(format!(
                "[{SECTION}] の {line} 行目のキー {k:?} の記法が不適切です（使用可能なキー: {LYRICA_KEY}）"
            ));
        }
    }
    match ini.get(SECTION, LYRICA_KEY) {
        None | Some("1") => Ok(true),
        Some("0") => Ok(false),
        Some(v) => Err(format!(
            "[{SECTION}] {LYRICA_KEY} の値 {v:?} は 0 か 1 にしてください"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ini;

    #[test]
    fn the_fix_is_on_unless_the_ini_says_zero_and_typos_are_refused() {
        let read = |t: &str| lyrica_from_ini(&ini::parse(t).unwrap());
        for on in ["", "[bugs]\n", "[bugs]\nlyrica_2p_color = 1\n"] {
            assert_eq!(read(on), Ok(true), "{on:?}");
        }
        assert_eq!(read("[bugs]\nlyrica_2p_color = 0\n"), Ok(false));
        for bad in ["2", "off", ""] {
            let e = read(&format!("[bugs]\nlyrica_2p_color = {bad}\n")).unwrap_err();
            assert!(e.contains(LYRICA_KEY), "{bad:?}: {e}");
        }
        let e = read("[bugs]\nlyrica_2p_colour = 0\n").unwrap_err();
        assert!(
            e.contains("2 行目") && e.contains("lyrica_2p_colour"),
            "{e}"
        );
    }
}
