//! ツールの画面の言語（日本語・英語）を決める。
//! iniの`[ui] lang`が`ja`か`en`ならその言語、`auto`ならOSの表示言語に従う（`resolve`）。
//! iniの読み書きとOSの言語の取得はDLLとローダーがする。
//! ログ（本ログ・CSV）の言語は切り替えない。

use crate::ini::Ini;

/// 言語に合う方の書式で`format!`する。語順が違う文は引数の順番も変えられるように両方の書式を書く。
#[macro_export]
macro_rules! by_lang {
    ($lang:expr, ja: $ja:literal, en: $en:literal $(, $($arg:tt)*)?) => {
        match $lang {
            $crate::lang::Lang::Ja => format!($ja $(, $($arg)*)?),
            $crate::lang::Lang::En => format!($en $(, $($arg)*)?),
        }
    };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Lang {
    #[default]
    Ja,
    En,
}

impl Lang {
    pub const ALL: [Lang; 2] = [Lang::Ja, Lang::En];

    /// iniなどのファイルに書く形。
    pub const fn word(self) -> &'static str {
        match self {
            Lang::Ja => "ja",
            Lang::En => "en",
        }
    }

    pub fn from_word(s: &str) -> Option<Lang> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("ja") {
            Some(Lang::Ja)
        } else if s.eq_ignore_ascii_case("en") {
            Some(Lang::En)
        } else {
            None
        }
    }

    /// WindowsのLANGID（`GetUserDefaultUILanguage`の戻り値）から決める。下位10ビット（主言語）が日本語（`LANG_JAPANESE` = 0x11）なら日本語、ほかは英語。
    pub const fn from_langid(id: u16) -> Lang {
        if id & 0x3FF == 0x11 {
            Lang::Ja
        } else {
            Lang::En
        }
    }

    /// メニューで ← → を押したときの次の言語。
    pub const fn next(self) -> Lang {
        match self {
            Lang::Ja => Lang::En,
            Lang::En => Lang::Ja,
        }
    }

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn from_index(i: u8) -> Lang {
        if i == 1 { Lang::En } else { Lang::Ja }
    }
}

/// iniの`[ui] lang`の値。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LangSetting {
    /// OSの表示言語に従う（既定）。
    #[default]
    Auto,
    Fixed(Lang),
}

pub const SECTION: &str = "ui";
/// `[ui]`に書けるキー。`status_side`と`chime_volume`の値はそれぞれのモジュールの`from_ini`が見る。
const KEYS: [&str; 3] = ["lang", crate::status_side::KEY, crate::chime_volume::KEY];

/// `[ui] lang`を読む。カテゴリか`lang`がなければ`Auto`。知らないキーと`auto` / `ja` / `en`以外の値は誤りにする。
pub fn setting_in_ini(ini: &Ini) -> Result<LangSetting, String> {
    if !ini.has_section(SECTION) {
        return Ok(LangSetting::Auto);
    }
    for (k, line) in ini.keys(SECTION) {
        if !KEYS.contains(&k) {
            return Err(format!(
                "[{SECTION}] の {line} 行目のキー {k:?} の記法が不適切です（使用可能なキー: {}）",
                KEYS.join(" / ")
            ));
        }
    }
    match ini.get(SECTION, "lang") {
        None => Ok(LangSetting::Auto),
        Some(v) if v.trim().eq_ignore_ascii_case("auto") => Ok(LangSetting::Auto),
        Some(v) => Lang::from_word(v).map(LangSetting::Fixed).ok_or_else(|| {
            format!("[{SECTION}] lang の値 {v:?} は auto / ja / en のどれかにしてください")
        }),
    }
}

/// 実際に使う言語。
pub fn resolve(ini: LangSetting, os_langid: u16) -> Lang {
    match ini {
        LangSetting::Fixed(l) => l,
        LangSetting::Auto => Lang::from_langid(os_langid),
    }
}

/// 日本語の文字（かな・カナ・漢字・全角の記号と空白）かどうか。英語の文に日本語が混ざっていないかの検査に使う。
pub fn is_japanese_char(c: char) -> bool {
    matches!(c, '\u{3000}'..='\u{30FF}' | '\u{4E00}'..='\u{9FFF}' | '\u{FF00}'..='\u{FFEF}')
}

pub fn has_japanese(s: &str) -> bool {
    s.chars().any(is_japanese_char)
}

/// 同じ文の日本語と英語。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tx {
    pub ja: &'static str,
    pub en: &'static str,
}

impl Tx {
    pub const fn get(self, lang: Lang) -> &'static str {
        match lang {
            Lang::Ja => self.ja,
            Lang::En => self.en,
        }
    }

    /// 両方の言語の文。画面に描ける文字の表を作るときに使う。
    pub const fn both(self) -> [&'static str; 2] {
        [self.ja, self.en]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ini;

    #[test]
    fn langid_japanese_primary_is_ja_and_others_are_en() {
        assert_eq!(Lang::from_langid(0x0411), Lang::Ja);
        assert_eq!(Lang::from_langid(0x0409), Lang::En);
        assert_eq!(Lang::from_langid(0x0809), Lang::En);
        assert_eq!(Lang::from_langid(0x0804), Lang::En);
        assert_eq!(Lang::from_langid(0), Lang::En);
    }

    #[test]
    fn ini_beats_os_and_auto_follows_os() {
        let ja_os = 0x0411;
        let en_os = 0x0409;
        assert_eq!(resolve(LangSetting::Auto, ja_os), Lang::Ja);
        assert_eq!(resolve(LangSetting::Auto, en_os), Lang::En);
        assert_eq!(resolve(LangSetting::Fixed(Lang::En), ja_os), Lang::En);
        assert_eq!(resolve(LangSetting::Fixed(Lang::Ja), en_os), Lang::Ja);
    }

    fn setting(text: &str) -> Result<LangSetting, String> {
        setting_in_ini(&ini::parse(text).unwrap())
    }

    #[test]
    fn ini_reads_auto_ja_en_and_defaults_to_auto() {
        assert_eq!(setting(""), Ok(LangSetting::Auto));
        assert_eq!(setting("[ui]\n"), Ok(LangSetting::Auto));
        assert_eq!(setting("[ui]\nlang = auto\n"), Ok(LangSetting::Auto));
        assert_eq!(
            setting("[ui]\nlang = ja\n"),
            Ok(LangSetting::Fixed(Lang::Ja))
        );
        assert_eq!(
            setting("[ui]\nlang = EN\n"),
            Ok(LangSetting::Fixed(Lang::En))
        );
    }

    #[test]
    fn ini_refuses_unknown_key_and_value() {
        assert!(setting("[ui]\nlanguage = en\n").is_err());
        assert!(setting("[ui]\nlang = english\n").is_err());
        assert!(setting("[ui]\nlang = \n").is_err());
    }

    #[test]
    fn the_status_side_key_is_known_and_does_not_change_the_language() {
        assert_eq!(
            setting("[ui]\nlang = en\nstatus_side = self\n"),
            Ok(LangSetting::Fixed(Lang::En))
        );
        assert_eq!(setting("[ui]\nstatus_side = 2p\n"), Ok(LangSetting::Auto));
        assert!(setting("[ui]\nstatus_sides = 2p\n").is_err());
    }

    #[test]
    fn has_japanese_sees_kana_kanji_fullwidth_and_the_marks() {
        for s in [
            "あ",
            "ア",
            "漢",
            "ー",
            "、",
            "。",
            "「",
            "」",
            "（",
            "）",
            "〜",
            "\u{3000}",
            "Ａ",
            "x 日本語 y",
        ] {
            assert!(has_japanese(s), "{s:?}");
        }
        for s in [
            "",
            "English only.",
            "(ascii) \"quote\" ~ - ->",
            "ß é ü ←→↑↓",
        ] {
            assert!(!has_japanese(s), "{s:?}");
        }
    }

    #[test]
    fn next_cycles_through_both() {
        assert_eq!(Lang::Ja.next(), Lang::En);
        assert_eq!(Lang::En.next(), Lang::Ja);
        for l in Lang::ALL {
            assert_eq!(Lang::from_index(l.index() as u8), l);
        }
    }

    #[test]
    fn all_lists_each_language_once() {
        assert_eq!(Lang::ALL.len(), 2);
        assert!(Lang::ALL.contains(&Lang::Ja) && Lang::ALL.contains(&Lang::En));
        for (i, l) in Lang::ALL.iter().enumerate() {
            assert_eq!(l.index(), i);
        }
    }

    #[test]
    fn both_lists_each_language_once() {
        let t = Tx {
            ja: "あ", en: "ß"
        };
        assert_eq!(t.both(), ["あ", "ß"]);
        for l in Lang::ALL {
            assert!(t.both().contains(&t.get(l)));
        }
    }

    #[test]
    fn tx_picks_by_lang() {
        let t = Tx {
            ja: "はい",
            en: "Yes",
        };
        assert_eq!(t.get(Lang::Ja), "はい");
        assert_eq!(t.get(Lang::En), "Yes");
    }
}
