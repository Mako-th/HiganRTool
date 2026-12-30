//! 設定ファイル`HiganRTool.ini`を読む。カテゴリ（`[名前]`）と`キー = 値`の行に分けるだけ。値の意味は使う側が決める。
//!
//! - 行の前後の空白・空の行・`;`か`#`で始まる行・先頭のBOMは無視する
//! - 最初のカテゴリより前の`キー = 値`は名前が空（`""`）のカテゴリに入る
//! - カテゴリの名前とキーはASCIIの大文字と小文字を区別しない。小文字にして持つ
//! - 値の後ろの「空白 + `;`」から行末まではコメント。前に空白のない`;`（`a;b`）は値の一部
//! - 誤りになるのは同じカテゴリに同じキーが2回・`=`のない行・空のキー・閉じない`[`。`parse`は最初の誤りで断る。`parse_lenient`は誤りの行だけ読み飛ばす
#![forbid(unsafe_code)]

use std::fmt;

/// 読むiniのパスを入れる環境変数。ローダーが`--ini`のときに起動するゲームの環境にだけ設定する。
/// DLLはこれがあればそのパスを、なければDLLのフォルダのiniを読む。同じPCで2つのゲームを起動するときに別々のiniを使うため。
pub const PATH_ENV: &str = "HIGANRTOOL_INI";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Ini {
    entries: Vec<Entry>,
    sections: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    section: String,
    key: String,
    value: String,
    line: usize,
}

/// 読めなかった理由（行の番号は1から）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IniError {
    /// `=`のない行。
    NoEquals { line: usize },
    /// `[`で始まり`]`で終わらない行、か名前が空。
    BadSection { line: usize },
    /// キーが空。
    EmptyKey { line: usize },
    /// 同じキーが2回。
    Duplicate {
        section: String,
        key: String,
        first: usize,
        line: usize,
    },
}

impl IniError {
    /// 誤りの行の番号（重複は2回目の行）。
    pub fn line(&self) -> usize {
        match self {
            IniError::NoEquals { line }
            | IniError::BadSection { line }
            | IniError::EmptyKey { line }
            | IniError::Duplicate { line, .. } => *line,
        }
    }
}

impl fmt::Display for IniError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IniError::NoEquals { line } => write!(f, "{line} 行目に = がありません"),
            IniError::BadSection { line } => {
                write!(
                    f,
                    "{line} 行目のカテゴリの記法が不適切です（[名前] の形ではありません）"
                )
            }
            IniError::EmptyKey { line } => write!(f, "{line} 行目のキーが空です"),
            IniError::Duplicate {
                section,
                key,
                first,
                line,
            } => write!(
                f,
                "[{section}] の {key} が {first} 行目と {line} 行目に重複しています"
            ),
        }
    }
}

impl Ini {
    /// 名前は大文字・小文字を区別しない。
    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        let (s, k) = (section.to_ascii_lowercase(), key.to_ascii_lowercase());
        self.entries
            .iter()
            .find(|e| e.section == s && e.key == k)
            .map(|e| e.value.as_str())
    }

    /// キーを書いた行の番号。
    pub fn line_of(&self, section: &str, key: &str) -> Option<usize> {
        let (s, k) = (section.to_ascii_lowercase(), key.to_ascii_lowercase());
        self.entries
            .iter()
            .find(|e| e.section == s && e.key == k)
            .map(|e| e.line)
    }

    pub fn has_section(&self, section: &str) -> bool {
        let s = section.to_ascii_lowercase();
        self.sections.contains(&s)
    }

    /// カテゴリの名前（小文字。初めて現れた順）。最初のカテゴリより前の`""`は含まない。
    pub fn sections(&self) -> &[String] {
        &self.sections
    }

    /// キーとそれを書いた行の番号（書いた順）。使う側が知らないキーを断るのに使う。
    pub fn keys(&self, section: &str) -> Vec<(&str, usize)> {
        let s = section.to_ascii_lowercase();
        self.entries
            .iter()
            .filter(|e| e.section == s)
            .map(|e| (e.key.as_str(), e.line))
            .collect()
    }
}

/// 値の後ろのコメント（空白 + `;` から行末まで）を除く。
pub fn strip_comment(v: &str) -> &str {
    let mut prev_space = true;
    for (i, c) in v.char_indices() {
        if c == ';' && prev_space {
            return v[..i].trim_end();
        }
        prev_space = c.is_whitespace();
    }
    v
}

/// 1行の種類。iniを書き換える側（`ini_edit`・`ini_upgrade`）も同じ分け方を使う。
pub(crate) enum LineKind<'a> {
    /// 空の行かコメントの行。
    Blank,
    /// 正しい`[名前]`の行。名前は小文字。
    Header(String),
    /// `[`で始まるが閉じないか名前が空の行。
    BadHeader,
    /// `キー = 値`。キーは小文字。値は`=`より後ろそのまま。
    Key(String, &'a str),
    NoEquals,
    EmptyKey,
}

pub(crate) fn classify(line: &str) -> LineKind<'_> {
    let t = line.trim();
    if t.is_empty() || t.starts_with(';') || t.starts_with('#') {
        return LineKind::Blank;
    }
    if t.starts_with('[') {
        return header_name(t).map_or(LineKind::BadHeader, LineKind::Header);
    }
    let Some((_, value)) = t.split_once('=') else {
        return LineKind::NoEquals;
    };
    key_of(t).map_or(LineKind::EmptyKey, |k| LineKind::Key(k, value))
}

/// `[名前]`の名前（小文字）。形が違うか名前が空なら`None`。`t`は前後の空白を除いた行。
pub(crate) fn header_name(t: &str) -> Option<String> {
    t.strip_prefix('[')?
        .strip_suffix(']')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_ascii_lowercase)
}

/// 最初の`=`より前のキー（小文字）。`=`がないかキーが空なら`None`。
pub(crate) fn key_of(t: &str) -> Option<String> {
    let (k, _) = t.split_once('=')?;
    let k = k.trim();
    (!k.is_empty()).then(|| k.to_ascii_lowercase())
}

/// 書き足してよいカテゴリとキーの名前の形かどうか。
pub(crate) fn name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 最初の改行の形。改行がなければCRLF。
pub(crate) fn eol_of(text: &[u8]) -> &'static str {
    match text.iter().position(|&b| b == b'\n') {
        Some(i) if i > 0 && text[i - 1] == b'\r' => "\r\n",
        Some(_) => "\n",
        None => "\r\n",
    }
}

/// 読み飛ばした行とその行があったカテゴリ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub error: IniError,
    pub section: String,
}

/// `parse_lenient`の結果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Lenient {
    pub ini: Ini,
    pub skipped: Vec<Skipped>,
    /// 使わなかった行の番号（昇順）。`skipped`の行のほかに、読めない`[`の行から次の`[名前]`までの行も入る。
    pub dropped: Vec<usize>,
}

/// 誤りの行だけ読み飛ばして読む。読めない`[`の下の行は前のカテゴリに混ざらないように次の`[名前]`まで捨てる。
pub fn parse_lenient(text: &str) -> Lenient {
    let body = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut out = Lenient::default();
    let mut section = String::new();
    let mut lost = false;
    for (i, raw) in body.lines().enumerate() {
        let line = i + 1;
        let (key, v) = match classify(raw) {
            LineKind::Blank => continue,
            LineKind::Header(name) => {
                lost = false;
                section = name;
                if !out.ini.sections.contains(&section) {
                    out.ini.sections.push(section.clone());
                }
                continue;
            }
            LineKind::BadHeader => {
                lost = true;
                out.skip(&section, IniError::BadSection { line });
                continue;
            }
            _ if lost => {
                out.dropped.push(line);
                continue;
            }
            LineKind::NoEquals => {
                out.skip(&section, IniError::NoEquals { line });
                continue;
            }
            LineKind::EmptyKey => {
                out.skip(&section, IniError::EmptyKey { line });
                continue;
            }
            LineKind::Key(key, v) => (key, v),
        };
        let first = out
            .ini
            .entries
            .iter()
            .find(|e| e.section == section && e.key == key)
            .map(|e| e.line);
        if let Some(first) = first {
            let error = IniError::Duplicate {
                section: section.clone(),
                key,
                first,
                line,
            };
            out.skip(&section, error);
            continue;
        }
        out.ini.entries.push(Entry {
            section: section.clone(),
            key,
            value: strip_comment(v.trim()).to_string(),
            line,
        });
    }
    out
}

impl Lenient {
    fn skip(&mut self, section: &str, error: IniError) {
        self.dropped.push(error.line());
        self.skipped.push(Skipped {
            error,
            section: section.to_string(),
        });
    }
}

pub fn parse(text: &str) -> Result<Ini, IniError> {
    let r = parse_lenient(text);
    match r.skipped.into_iter().next() {
        Some(s) => Err(s.error),
        None => Ok(r.ini),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_sections_keys_and_values() {
        let text = "\u{FEFF}top = 1\n; 注\n# 注\n\n[NetPlay]\n  Peer = 127.0.0.1:7001  \nname= a=b \n[other]\npeer = x\n";
        let ini = parse(text).unwrap();
        assert_eq!(ini.get("", "top"), Some("1"));
        assert_eq!(ini.get("netplay", "peer"), Some("127.0.0.1:7001"));
        assert_eq!(ini.get("NETPLAY", "PEER"), Some("127.0.0.1:7001"));
        assert_eq!(ini.get("netplay", "name"), Some("a=b"));
        assert_eq!(ini.get("other", "peer"), Some("x"));
        assert_eq!(ini.get("other", "name"), None);
        assert!(ini.has_section("netplay") && ini.has_section("Other"));
        assert!(!ini.has_section("missing"));
        assert_eq!(ini.keys("netplay"), vec![("peer", 6), ("name", 7)]);
    }

    #[test]
    fn refuses_bad_lines_with_line_numbers() {
        assert_eq!(
            parse("[a]\nfoo\n").unwrap_err(),
            IniError::NoEquals { line: 2 }
        );
        assert_eq!(
            parse("\n[a\n").unwrap_err(),
            IniError::BadSection { line: 2 }
        );
        assert_eq!(
            parse("[ ]\n").unwrap_err(),
            IniError::BadSection { line: 1 }
        );
        assert_eq!(parse(" = 1\n").unwrap_err(), IniError::EmptyKey { line: 1 });
        assert_eq!(
            parse("[a]\nk=1\n[b]\nk=2\n[A]\nK=3\n").unwrap_err(),
            IniError::Duplicate {
                section: "a".into(),
                key: "k".into(),
                first: 2,
                line: 6
            }
        );
    }

    #[test]
    fn a_comment_after_a_value_needs_a_space_before_the_semicolon() {
        let ini = parse("k = 2 ; x\nj = a;b\nm = ; none\nn = 1\t; tab\nname = a;b ; c\n").unwrap();
        assert_eq!(ini.get("", "k"), Some("2"));
        assert_eq!(ini.get("", "j"), Some("a;b"));
        assert_eq!(ini.get("", "m"), Some(""));
        assert_eq!(ini.get("", "n"), Some("1"));
        assert_eq!(ini.get("", "name"), Some("a;b"));
    }

    #[test]
    fn lenient_parse_skips_only_the_bad_lines() {
        let text = "[a]\nk = 1\nfoo\n = 2\nk = 3\nj = 4\n[b\nx = 5\n[c]\ny = 6\n";
        let r = parse_lenient(text);
        assert_eq!(
            r.skipped.iter().map(|s| s.error.line()).collect::<Vec<_>>(),
            vec![3, 4, 5, 7]
        );
        assert_eq!(r.skipped[0].section, "a");
        assert_eq!(r.dropped, vec![3, 4, 5, 7, 8]);
        assert_eq!(r.ini.get("a", "k"), Some("1"), "重複は最初の行を採る");
        assert_eq!(r.ini.get("a", "j"), Some("4"));
        assert_eq!(
            r.ini.get("a", "x"),
            None,
            "読めない見出しの下は前の節に入れない"
        );
        assert_eq!(r.ini.get("b", "x"), None);
        assert_eq!(r.ini.get("c", "y"), Some("6"));
        assert_eq!(r.ini.line_of("c", "Y"), Some(10));
        assert_eq!(parse(text).unwrap_err(), IniError::NoEquals { line: 3 });
    }
}
