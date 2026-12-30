//! 更新した後に利用者のiniを新しい雛形（配布用の`HiganRTool.ini`）の形に作り直す。増えたキーと説明を足し、利用者が変えた値は残す。
//! 文字列を作るだけでファイルは触らない。
//!
//! 今のiniに書かれているキーごとに上から順に決める（カテゴリとキーの大文字・小文字は区別しない）:
//! 1. 値が前に配布したini（`OLD_TEMPLATES`）と同じ: 利用者は変えていないとみなして雛形の行のままにする。値を移すと新しいバージョンで既定値を変えても古い値が残り続けるため
//! 2. 名前を替えたキー（`RENAMED`）: 新しいキーと値に読み替えて3へ進む
//! 3. 雛形に同じキーの行がある: その行に値を書く。コメントアウトされた行（`; key = v`）なら`;`を外す
//! 4. 雛形にない: そのカテゴリの最後のキーの後ろに足す。カテゴリもなければ末尾にカテゴリごと足す
//!
//! - 雛形でヘッダごとコメントアウトされたカテゴリ（`; [window]`）は、今のiniにそのカテゴリのキーがあればヘッダの`;`も外す
//! - 説明のコメントと改行は雛形のものになる。今のiniにあったコメントは残らない
//! - 1で比べる値は`ini`で読んだ形（前後の空白と行末のコメントを除く）。大文字・小文字は区別する。古い雛形でコメントアウトされていた行は比べない
//! - 値が正しいかどうかは見ない
//! - 今のiniに読めない行があるか、作ったiniを読み直して値が合わなければ`Upgraded::is_safe`がfalseになる。呼び手はiniを書き換えない

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashSet};

use crate::ini::{
    self, Ini, LineKind, classify, eol_of, header_name, key_of, name_ok, strip_comment,
};

/// これまでに配布したバージョンの配布用ini。利用者が値を変えたかどうかを見分けるのに使う。
/// 新しいバージョンを配布するときはそのバージョンの`scripts/dist/HiganRTool.ini`を`ini_templates/`へコピーしてここに1行足す。
pub const OLD_TEMPLATES: [&str; 9] = [
    include_str!("ini_templates/v1.0.0.ini"),
    include_str!("ini_templates/v1.1.0.ini"),
    include_str!("ini_templates/v1.1.1.ini"),
    include_str!("ini_templates/v1.2.0.ini"),
    include_str!("ini_templates/v1.2.1.ini"),
    include_str!("ini_templates/v1.2.2.ini"),
    include_str!("ini_templates/v1.3.0.ini"),
    include_str!("ini_templates/v1.3.1.ini"),
    include_str!("ini_templates/v1.3.2.ini"),
];

/// 名前を替えたキー: (カテゴリ, 古いキー, 新しいキー, 値の読み替えの表)。表にない値はそのまま移す（読めない値ならDLLがその行を使わない）。
/// 今のiniに新しいキーもあれば新しいキーの値を使い、古いキーは捨てる。
pub type Renamed = (
    &'static str,
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

/// `ff_max`（1回の表示で進める更新の数n）は`ff_fps`（1秒あたりの更新の数）の60 × nに読み替える。`ff_fps`の下限は120なのでn = 1も120にする。
pub const RENAMED: [Renamed; 2] = [
    (
        "pacing",
        "auto_window",
        "wait",
        &[("b-hybrid", "passive"), ("b-spin", "active")],
    ),
    (
        "spectate",
        "ff_max",
        "ff_fps",
        &[
            ("1", "120"),
            ("2", "120"),
            ("3", "180"),
            ("4", "240"),
            ("5", "300"),
            ("6", "360"),
            ("7", "420"),
            ("8", "480"),
            ("9", "540"),
            ("10", "600"),
            ("11", "660"),
            ("12", "720"),
            ("13", "780"),
            ("14", "840"),
            ("15", "900"),
            ("16", "960"),
        ],
    ),
];

/// 名前を替えたキーなら新しいキーと値に読み替える。ほかはそのまま返す。
fn renamed(entry: (String, String, String)) -> (String, String, String) {
    let (section, key, value) = entry;
    match RENAMED
        .iter()
        .find(|(s, old, _, _)| *s == section && *old == key)
    {
        Some((_, _, new, values)) => {
            let v = values
                .iter()
                .find(|(o, _)| *o == value)
                .map_or(value.clone(), |(_, n)| n.to_string());
            (section, new.to_string(), v)
        }
        None => (section, key, value),
    }
}

/// 画面に出すためのキーの名前（カテゴリもキーも小文字）。値にはプレイヤー名やゲームのパスが入りうるので持たない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRef {
    pub section: String,
    pub key: String,
}

impl KeyRef {
    /// 画面に出す形。`[section] key`か、名前のないカテゴリなら`key`だけ。
    pub fn shown(&self) -> String {
        if self.section.is_empty() {
            self.key.clone()
        } else {
            format!("[{}] {}", self.section, self.key)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upgraded {
    /// 新しいiniの全文（BOMなし）。
    pub text: String,
    /// 雛形のキーの行に値を移したキー（今のiniに書かれていた順）。
    pub kept: Vec<KeyRef>,
    /// 雛形になかったのでカテゴリの後ろか末尾に足したキー。
    pub carried: Vec<KeyRef>,
    /// 値が古い既定値のままだったので移さなかったキー。
    pub defaulted: Vec<KeyRef>,
    /// 新しい名前のキーが違う値で書かれていたので捨てた古い名前のキー（`RENAMED`）。
    pub superseded: Vec<KeyRef>,
    /// 今のiniの読めない行の番号（1から）。
    pub unreadable: Vec<usize>,
    /// 作ったiniを読み直すと値が合わないキー。
    pub lost: Vec<KeyRef>,
}

impl Upgraded {
    /// 今のiniを`text`に置き換えてよいかどうか。
    pub fn is_safe(&self) -> bool {
        self.unreadable.is_empty() && self.lost.is_empty()
    }
}

enum Kind {
    /// `[名前]`の行。
    Header,
    /// コメントアウトされたヘッダ（`; [window]`）。雛形に同じ名前の本物のヘッダがあれば`Other`にする。
    CommentedHeader,
    Key(String),
    /// コメントアウトされたキーの行（`; key = v`）。
    CommentedKey(String),
    Other,
}

struct Line {
    text: String,
    kind: Kind,
    /// この行が属するカテゴリ。ヘッダの行とその下の行はそのヘッダのカテゴリに数える。コメントアウトされたヘッダでも同じ。
    section: String,
}

fn template_lines(template: &str) -> Vec<Line> {
    let texts: Vec<&str> = template.lines().collect();
    let real: HashSet<String> = texts.iter().filter_map(|l| header_name(l.trim())).collect();
    let mut section = String::new();
    let mut out = Vec::new();
    for text in texts {
        let t = text.trim();
        let commented_header = t
            .strip_prefix(';')
            .and_then(|r| header_name(r.trim()))
            .filter(|n| !real.contains(n));
        let kind = match classify(t) {
            LineKind::Header(name) => {
                section = name;
                Kind::Header
            }
            LineKind::Blank => match commented_header {
                Some(name) => {
                    section = name;
                    Kind::CommentedHeader
                }
                None => t
                    .strip_prefix(';')
                    .and_then(|r| r.trim_start().split_once('='))
                    .map(|(k, _)| k.trim())
                    .filter(|k| name_ok(k))
                    .map_or(Kind::Other, |k| Kind::CommentedKey(k.to_ascii_lowercase())),
            },
            // `[`で始まる壊れた行も`=`があればキーの行に数える。
            _ => key_of(t).map_or(Kind::Other, Kind::Key),
        };
        out.push(Line {
            text: text.to_string(),
            kind,
            section: section.clone(),
        });
    }
    out
}

/// `key = 値 ; コメント`の値を`value`に替える。キーの書き方と後ろのコメントは残す。
fn with_value(line: &str, value: &str) -> String {
    let Some(eq) = line.find('=') else {
        return line.to_string();
    };
    let rest = line[eq + 1..].trim();
    let now = strip_comment(rest);
    if now == value {
        return line.to_string();
    }
    let comment = rest[now.len()..].trim();
    let mut out = line[..=eq].to_string();
    for part in [value, comment] {
        if !part.is_empty() {
            out.push(' ');
            out.push_str(part);
        }
    }
    out
}

fn key_line(key: &str, value: &str) -> String {
    with_value(&format!("{key} ="), value)
}

fn find_line(lines: &[Line], section: &str, key: &str, commented: bool) -> Option<usize> {
    lines.iter().position(|l| {
        l.section == section
            && match &l.kind {
                Kind::Key(k) => !commented && k == key,
                Kind::CommentedKey(k) => commented && k == key,
                _ => false,
            }
    })
}

/// 雛形にないキーを足す位置。返した行の後ろに足す。
/// カテゴリの最後のキーの行。キーがなければヘッダの行。名前のないカテゴリでは最初のヘッダより前の最後の空でない行。
fn anchor(lines: &[Line], section: &str) -> Option<usize> {
    lines.iter().rposition(|l| {
        l.section == section
            && if section.is_empty() {
                !l.text.trim().is_empty()
            } else {
                !matches!(l.kind, Kind::Other | Kind::CommentedHeader)
            }
    })
}

/// iniの中身を(カテゴリ, キー, 値)で書かれた順に並べる。名前のないカテゴリが先頭。
fn entries_of(ini: &Ini) -> Vec<(String, String, String)> {
    let mut entries = Vec::new();
    for section in std::iter::once("").chain(ini.sections().iter().map(String::as_str)) {
        for (key, _) in ini.keys(section) {
            let value = ini.get(section, key).unwrap_or_default();
            entries.push((section.to_string(), key.to_string(), value.to_string()));
        }
    }
    entries
}

/// `key = 値 ; コメント`の行の値。`ini`で読んだときと同じ形。
fn line_value(line: &str) -> &str {
    line.split_once('=')
        .map_or("", |(_, rest)| strip_comment(rest.trim()))
}

/// `template`の形に`user`（今のiniの全文）の値を移す。古い雛形とは比べない。
pub fn upgrade(template: &str, user: &str) -> Upgraded {
    upgrade_over(template, user, &[])
}

/// `upgrade`にこれまでに配布したini（`OLD_TEMPLATES`）との比較を足したもの。更新で使うのはこちら。
pub fn upgrade_known(template: &str, user: &str) -> Upgraded {
    upgrade_over(template, user, &OLD_TEMPLATES)
}

/// `old_templates`のどれかと同じ値のキーは移さずに`defaulted`へ入れる。
/// 新しい雛形の値も同じなら結果は変わらないので普通に移す（`kept`）。
pub fn upgrade_over(template: &str, user: &str, old_templates: &[&str]) -> Upgraded {
    let lenient = ini::parse_lenient(user);
    let old_defaults: HashSet<(String, String, String)> = old_templates
        .iter()
        .flat_map(|t| entries_of(&ini::parse_lenient(t).ini))
        .collect();

    let mut lines = template_lines(template);
    let mut defaulted = Vec::new();
    let mut superseded = Vec::new();
    let mut entries: Vec<(String, String, String)> = Vec::new();
    let all = entries_of(&lenient.ini);
    for entry in all.iter().cloned() {
        let same_in_new = find_line(&lines, &entry.0, &entry.1, false)
            .is_some_and(|i| line_value(&lines[i].text) == entry.2);
        if old_defaults.contains(&entry) && !same_in_new {
            defaulted.push(KeyRef {
                section: entry.0,
                key: entry.1,
            });
            continue;
        }
        let old_key = entry.1.clone();
        let entry = renamed(entry);
        if old_key != entry.1
            && let Some(new) = all.iter().find(|e| e.0 == entry.0 && e.1 == entry.1)
        {
            if new.2 != entry.2 {
                superseded.push(KeyRef {
                    section: entry.0,
                    key: old_key,
                });
            }
            continue;
        }
        entries.push(entry);
    }

    // カテゴリのヘッダがコメントアウトされていて今のiniにそのカテゴリのキーがあればヘッダの`;`を外す。
    for line in &mut lines {
        if matches!(line.kind, Kind::CommentedHeader) && entries.iter().any(|e| e.0 == line.section)
        {
            line.text = line.text.trim().trim_start_matches(';').trim().to_string();
            line.kind = Kind::Header;
        }
    }

    let (mut kept, mut carried) = (Vec::new(), Vec::new());
    let mut after: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let mut top: Vec<String> = Vec::new();
    let mut new_sections: Vec<(String, Vec<String>)> = Vec::new();
    for (section, key, value) in &entries {
        let who = KeyRef {
            section: section.clone(),
            key: key.clone(),
        };
        if let Some(i) = find_line(&lines, section, key, false) {
            lines[i].text = with_value(&lines[i].text, value);
            kept.push(who);
        } else if let Some(i) = find_line(&lines, section, key, true) {
            let uncommented = lines[i]
                .text
                .trim_start()
                .trim_start_matches(';')
                .trim_start();
            lines[i].text = with_value(uncommented, value);
            lines[i].kind = Kind::Key(key.clone());
            kept.push(who);
        } else {
            let text = key_line(key, value);
            match anchor(&lines, section) {
                Some(i) => after.entry(i).or_default().push(text),
                None if section.is_empty() => top.push(text),
                None => match new_sections.iter_mut().find(|(s, _)| s == section) {
                    Some((_, v)) => v.push(text),
                    None => new_sections.push((section.clone(), vec![text])),
                },
            }
            carried.push(who);
        }
    }

    let mut out: Vec<String> = Vec::new();
    if !top.is_empty() {
        out.append(&mut top);
        out.push(String::new());
    }
    for (i, line) in lines.iter().enumerate() {
        out.push(line.text.clone());
        if let Some(extra) = after.get(&i) {
            out.extend(extra.iter().cloned());
        }
    }
    let appended = !new_sections.is_empty();
    for (name, texts) in new_sections {
        if out.last().is_some_and(|l| !l.trim().is_empty()) {
            out.push(String::new());
        }
        out.push(format!("[{name}]"));
        out.extend(texts);
    }
    let eol = eol_of(template.as_bytes());
    let mut text = out.join(eol);
    if !out.is_empty() && (appended || template.ends_with('\n')) {
        text.push_str(eol);
    }

    let back = ini::parse_lenient(&text).ini;
    let lost = entries
        .iter()
        .filter(|(s, k, v)| back.get(s, k) != Some(v.as_str()))
        .map(|(s, k, _)| KeyRef {
            section: s.clone(),
            key: k.clone(),
        })
        .collect();
    Upgraded {
        text,
        kept,
        carried,
        defaulted,
        superseded,
        unreadable: lenient.dropped,
        lost,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = "\
; 説明
; 2 行目

[netplay]
; --- 通信 ---
enable = 1
upnp = on
; room =
; mode = rollback
delay = auto

[pacing]
mode = auto

; ウィンドウ。使うときは [window] と使う行の ; を外す
; [window]
; 大きさ
; width = 1280
; height = 960

[ui]
lang = auto
";

    fn lines(s: &str) -> Vec<&str> {
        s.lines().collect()
    }

    fn who(section: &str, key: &str) -> KeyRef {
        KeyRef {
            section: section.into(),
            key: key.into(),
        }
    }

    #[test]
    fn the_users_values_replace_the_template_values_in_place() {
        let user = "[netplay]\nenable = 0\ndelay = 4\n[ui]\nlang = en\n";
        let r = upgrade(T, user);
        assert!(r.is_safe(), "{r:?}");
        let got = ini::parse(&r.text).unwrap();
        assert_eq!(got.get("netplay", "enable"), Some("0"));
        assert_eq!(got.get("netplay", "delay"), Some("4"));
        assert_eq!(got.get("ui", "lang"), Some("en"));
        // 触っていないキーは雛形のまま。順序も説明も雛形のまま。
        assert_eq!(got.get("netplay", "upnp"), Some("on"));
        assert_eq!(got.get("pacing", "mode"), Some("auto"));
        assert_eq!(
            lines(&r.text),
            lines(
                &T.replace("enable = 1", "enable = 0")
                    .replace("delay = auto", "delay = 4")
                    .replace("lang = auto", "lang = en")
            )
        );
        assert_eq!(
            r.kept,
            vec![
                who("netplay", "enable"),
                who("netplay", "delay"),
                who("ui", "lang")
            ]
        );
        assert!(r.carried.is_empty());
    }

    #[test]
    fn a_commented_template_line_becomes_a_real_line_with_the_users_value() {
        let r = upgrade(T, "[netplay]\nroom = my-room\nmode = delay\n");
        assert!(r.is_safe(), "{r:?}");
        assert!(r.text.contains("\nroom = my-room\n"), "{}", r.text);
        assert!(r.text.contains("\nmode = delay\n"), "{}", r.text);
        assert!(!r.text.contains("; room ="), "{}", r.text);
        assert!(!r.text.contains("; mode = rollback"), "{}", r.text);
        // [pacing]のmodeとは別。
        assert!(r.text.contains("[pacing]\nmode = auto\n"), "{}", r.text);
        assert_eq!(r.kept, vec![who("netplay", "room"), who("netplay", "mode")]);
    }

    #[test]
    fn keys_the_template_does_not_have_are_kept_at_the_end_of_their_section() {
        let user =
            "[netplay]\nold_key = x\nenable = 1\n[mine]\nfoo = bar\nbaz = 1\n[ui]\nextra = 2\n";
        let r = upgrade(T, user);
        assert!(r.is_safe(), "{r:?}");
        let got = ini::parse(&r.text).unwrap();
        assert_eq!(got.get("netplay", "old_key"), Some("x"));
        assert_eq!(got.get("ui", "extra"), Some("2"));
        assert_eq!(got.get("mine", "foo"), Some("bar"));
        assert_eq!(got.get("mine", "baz"), Some("1"));
        // カテゴリの最後のキーの行（コメントアウトされた行を除く）の後ろ。
        assert!(r.text.contains("delay = auto\nold_key = x\n"), "{}", r.text);
        assert!(r.text.contains("lang = auto\nextra = 2\n"), "{}", r.text);
        // 雛形にないカテゴリは末尾にカテゴリごと。
        assert!(
            r.text.ends_with("\n\n[mine]\nfoo = bar\nbaz = 1\n"),
            "{}",
            r.text
        );
        assert_eq!(
            r.carried,
            vec![
                who("netplay", "old_key"),
                who("mine", "foo"),
                who("mine", "baz"),
                who("ui", "extra")
            ]
        );
    }

    #[test]
    fn a_section_commented_out_in_the_template_is_opened_when_the_user_has_it() {
        let r = upgrade(T, "[window]\nwidth = 1500\n");
        assert!(r.is_safe(), "{r:?}");
        assert!(
            r.text
                .contains("\n[window]\n; 大きさ\nwidth = 1500\n; height = 960\n"),
            "{}",
            r.text
        );
        assert!(!r.text.contains("; [window]"), "{}", r.text);
        assert_eq!(
            ini::parse(&r.text).unwrap().get("window", "width"),
            Some("1500")
        );
        assert_eq!(r.kept, vec![who("window", "width")]);

        // 利用者が持っていなければコメントアウトのまま。
        let r = upgrade(T, "[ui]\nlang = ja\n");
        assert!(r.text.contains("\n; [window]\n"), "{}", r.text);
        assert!(!ini::parse(&r.text).unwrap().has_section("window"));

        // 雛形にないキーだけでもカテゴリを開く。そのカテゴリの最後の行の後ろへ足す。
        let r = upgrade(T, "[window]\nfoo = 1\n");
        assert!(r.is_safe(), "{r:?}");
        assert!(
            r.text
                .contains("\n[window]\n; 大きさ\n; width = 1280\n; height = 960\nfoo = 1\n"),
            "{}",
            r.text
        );
        assert_eq!(r.carried, vec![who("window", "foo")]);
        // ほかのカテゴリのキーがコメントアウトされたカテゴリの下へ入らない。
        let r = upgrade(T, "[window]\nwidth = 1\n[ui]\nextra = 2\n");
        let got = ini::parse(&r.text).unwrap();
        assert_eq!(got.get("ui", "extra"), Some("2"));
        assert_eq!(got.get("window", "extra"), None);
    }

    #[test]
    fn upgrading_a_file_made_from_the_template_gives_the_template_back() {
        let r = upgrade(T, T);
        assert_eq!(r.text, T);
        assert!(r.carried.is_empty() && r.is_safe(), "{r:?}");
        assert_eq!(r.kept.len(), 5);
        let r = upgrade(&T.replace('\n', "\r\n"), &T.replace('\n', "\r\n"));
        assert_eq!(r.text, T.replace('\n', "\r\n"));
    }

    #[test]
    fn an_empty_or_comment_only_ini_becomes_the_template() {
        for user in ["", "\n\n", "; 注だけ\n; もう 1 行\n", "\u{FEFF}"] {
            let r = upgrade(T, user);
            assert_eq!(r.text, T, "{user:?}");
            assert!(r.kept.is_empty() && r.carried.is_empty() && r.is_safe());
        }
    }

    // 改行が雛形とそろわないと古いメモ帳で1行に潰れる。
    #[test]
    fn line_endings_follow_the_template() {
        let crlf = T.replace('\n', "\r\n");
        let user = "[netplay]\nenable = 0\nold = 1\n[mine]\nx = 1\n";
        for (tpl, eol) in [(T.to_string(), "\n"), (crlf, "\r\n")] {
            let r = upgrade(&tpl, user);
            let bare_lf = r.text.matches('\n').count();
            assert_eq!(r.text.matches(eol).count(), bare_lf, "{eol:?}");
            assert!(r.text.ends_with(eol));
        }
        // 利用者のiniがCRLFでもLFでも結果は雛形の改行。
        let r = upgrade(T, "[netplay]\r\nenable = 0\r\n");
        assert!(!r.text.contains('\r'), "{:?}", r.text);
    }

    #[test]
    fn names_are_matched_without_case_and_values_keep_theirs() {
        let r = upgrade(T, "[NetPlay]\nENABLE = 0\nName = Aa Bb\n[UI]\nLang = En\n");
        assert!(r.is_safe(), "{r:?}");
        let got = ini::parse(&r.text).unwrap();
        assert_eq!(got.get("netplay", "enable"), Some("0"));
        assert_eq!(got.get("ui", "lang"), Some("En"));
        assert_eq!(got.get("netplay", "name"), Some("Aa Bb"));
        assert!(r.text.contains("\nenable = 0\n"), "{}", r.text);
    }

    #[test]
    fn odd_values_survive() {
        let user = "[netplay]\nenable =\ndelay = a;b=c\nupnp = 花映塚 ; 注\n[mine]\ng = C:\\x y\\th09.exe\n";
        let r = upgrade(T, user);
        assert!(r.is_safe(), "{r:?}");
        let got = ini::parse(&r.text).unwrap();
        assert_eq!(got.get("netplay", "enable"), Some(""));
        assert_eq!(got.get("netplay", "delay"), Some("a;b=c"));
        assert_eq!(got.get("netplay", "upnp"), Some("花映塚"));
        assert_eq!(got.get("mine", "g"), Some("C:\\x y\\th09.exe"));
        // 利用者の注は残らない。
        assert!(!r.text.contains("花映塚 ;"), "{}", r.text);
    }

    #[test]
    fn a_comment_after_a_template_value_stays() {
        let tpl = "[a]\nk = 1 ; 既定\nj=2\n; z = 3 ; 説明\n";
        let r = upgrade(tpl, "[a]\nk = 9\nj = 2\nz = 4\n");
        assert_eq!(r.text, "[a]\nk = 9 ; 既定\nj=2\nz = 4 ; 説明\n");
        assert!(r.is_safe());
    }

    #[test]
    fn an_ini_with_unreadable_lines_is_not_safe_to_replace() {
        let r = upgrade(T, "[netplay]\nenable = 0\nthis line has no equals\n");
        assert_eq!(r.unreadable, vec![3]);
        assert!(!r.is_safe());
        let r = upgrade(T, "[netplay]\nenable = 0\nenable = 1\n");
        assert_eq!(r.unreadable, vec![3], "同じキーが 2 回");
        assert!(!r.is_safe());
        let r = upgrade(T, "[netplay\nenable = 0\n[ui]\nlang = ja\n");
        assert_eq!(r.unreadable, vec![1, 2], "読めない見出しと、その下の行");
        assert!(!r.is_safe());
        // 値は読めた分だけ移っている（書くかどうかは呼ぶ側が決める）。
        assert_eq!(ini::parse(&r.text).unwrap().get("ui", "lang"), Some("ja"));
    }

    #[test]
    fn a_result_that_does_not_read_back_is_not_safe() {
        // 雛形の読めないヘッダの下にキーがあると書いても読まれない。
        let broken = "[a]\n[b\nk = 1\n";
        let r = upgrade(broken, "[a]\nk = 7\n");
        assert_eq!(r.lost, vec![who("a", "k")], "{r:?}");
        assert!(!r.is_safe());
    }

    const OLD: &str = "[a]\nk = 1\nj = 2\nm = x\n; c = 5\n[b]\nz = 5\n[w]\nwidth = 1\n";
    const NEW: &str = "[a]\nk = 9\nj = 2\n; m = y\nc = 6\n[b]\nz = 6\n; [w]\n; width = 2\n";

    fn over(user: &str) -> Upgraded {
        upgrade_over(NEW, user, &[OLD])
    }

    #[test]
    fn a_value_equal_to_the_old_template_takes_the_new_templates_value() {
        let r = over("[a]\nk = 1\nj = 2\nm = x\nq = 7\n[b]\nz = 5\n");
        assert!(r.is_safe(), "{r:?}");
        assert_eq!(
            r.text,
            "[a]\nk = 9\nj = 2\n; m = y\nc = 6\nq = 7\n[b]\nz = 6\n; [w]\n; width = 2\n"
        );
        // kとzは新しい雛形の値になる。mは新しい雛形でコメントアウトされているのでそのまま。jは新旧とも2なので普通に移した扱い。
        assert_eq!(
            r.defaulted,
            vec![who("a", "k"), who("a", "m"), who("b", "z")]
        );
        assert_eq!(r.kept, vec![who("a", "j")]);
        assert_eq!(r.carried, vec![who("a", "q")]);
    }

    #[test]
    fn a_changed_value_or_a_key_the_old_template_lacks_is_kept() {
        let r = over("[a]\nk = 3\nm = z\nnew = 1\n[b]\nz = 50\n");
        assert!(r.is_safe(), "{r:?}");
        let got = ini::parse(&r.text).unwrap();
        assert_eq!(got.get("a", "k"), Some("3"));
        assert_eq!(got.get("a", "m"), Some("z"));
        assert_eq!(got.get("b", "z"), Some("50"));
        assert_eq!(got.get("a", "new"), Some("1"));
        assert!(r.defaulted.is_empty(), "{r:?}");
        // 古い雛形にないcは新しい雛形の値6と違えば利用者の値。
        let r = over("[a]\nc = 5\n");
        assert_eq!(ini::parse(&r.text).unwrap().get("a", "c"), Some("5"));
        assert!(r.defaulted.is_empty(), "{r:?}");
    }

    #[test]
    fn a_commented_line_of_the_old_template_is_not_a_default() {
        let r = over("[a]\nc = 5\n");
        assert_eq!(r.kept, vec![who("a", "c")]);
        assert!(r.defaulted.is_empty(), "{r:?}");
    }

    // 値の大文字・小文字を区別する。区別しないと利用者が変えた値を既定値とみなして消してしまう。
    #[test]
    fn values_are_compared_in_the_form_the_ini_reader_returns() {
        let r = over("[A]\nK =   1   ; 自分の注\n");
        assert_eq!(r.defaulted, vec![who("a", "k")], "{r:?}");
        assert_eq!(ini::parse(&r.text).unwrap().get("a", "k"), Some("9"));
        let old = "[a]\nu = on\n";
        let r = upgrade_over("[a]\nu = off\n", "[a]\nu = ON\n", &[old]);
        assert_eq!(r.kept, vec![who("a", "u")], "{r:?}");
        assert_eq!(ini::parse(&r.text).unwrap().get("a", "u"), Some("ON"));
        let r = upgrade_over("[a]\nu = off\n", "[a]\nu = on\n", &[old]);
        assert_eq!(r.defaulted, vec![who("a", "u")], "{r:?}");
    }

    #[test]
    fn a_commented_section_stays_commented_when_all_its_values_are_old_defaults() {
        let r = over("[w]\nwidth = 1\n");
        assert_eq!(r.defaulted, vec![who("w", "width")]);
        assert!(r.text.contains("\n; [w]\n; width = 2\n"), "{}", r.text);
        assert!(!ini::parse(&r.text).unwrap().has_section("w"));
        let r = over("[w]\nwidth = 3\n");
        assert!(r.text.contains("\n[w]\nwidth = 3\n"), "{}", r.text);
    }

    #[test]
    fn upgrade_without_old_templates_moves_every_value() {
        let r = upgrade(NEW, "[a]\nk = 1\n");
        assert!(r.defaulted.is_empty(), "{r:?}");
        assert_eq!(ini::parse(&r.text).unwrap().get("a", "k"), Some("1"));
        let r = over("[a]\nk = 1\n");
        assert!(r.is_safe() && r.lost.is_empty(), "{r:?}");
    }

    #[test]
    fn every_shipped_ini_upgrades_to_the_current_shipped_ini() {
        let v100 = OLD_TEMPLATES[0];
        let dist = crate::ini_store::dist_ini_text();
        for old in OLD_TEMPLATES {
            let r = upgrade_known(&dist, old);
            assert!(r.is_safe(), "{r:?}");
            assert_eq!(r.text, dist);
            assert!(r.carried.is_empty(), "{r:?}");
            assert!(!r.kept.is_empty(), "{r:?}");
        }
        // 新しいバージョンが既定値を変えたとする。v1.0.0のままの値は新しい値になる。
        let changed = dist.replace("\r\nupnp = on\r\n", "\r\nupnp = off\r\n");
        assert_ne!(changed, dist);
        let r = upgrade_known(&changed, v100);
        assert_eq!(r.text, changed);
        assert_eq!(r.defaulted, vec![who("netplay", "upnp")], "{r:?}");
        // 利用者が変えた値はv1.0.0から引き継いでも残る。
        let r = upgrade_known(&changed, &v100.replace("\nupnp = on\n", "\nupnp = yes\n"));
        assert_eq!(
            ini::parse(&r.text).unwrap().get("netplay", "upnp"),
            Some("yes")
        );
        assert!(r.defaulted.is_empty(), "{r:?}");
    }

    // リプレイ再生の速さの2キー: 古いiniには行がないので足され、利用者が書いた値は残る。
    #[test]
    fn the_replay_fps_keys_are_added_to_older_inis_and_keep_a_users_values() {
        let dist = crate::ini_store::dist_ini_text();
        assert!(dist.contains("\nreplay_skip_fps = 240"), "配る ini");
        assert!(dist.contains("\nreplay_slow_fps = 30"), "配る ini");
        // 行の上のコメントの範囲が実際に読む範囲（skipだけ上限が違う）と合っている。
        let lf = dist.replace("\r\n", "\n");
        assert!(
            lf.contains(": 1〜6000（fps。既定240）\nreplay_skip_fps"),
            "配る ini の skip の範囲"
        );
        assert!(
            lf.contains(": 1〜1000（fps。既定30）\nreplay_slow_fps"),
            "配る ini の slow の範囲"
        );
        for (i, old) in OLD_TEMPLATES.iter().enumerate() {
            let r = upgrade_known(&dist, old);
            let got = ini::parse(&r.text).unwrap();
            assert_eq!(got.get("pacing", "replay_skip_fps"), Some("240"), "{i}");
            assert_eq!(got.get("pacing", "replay_slow_fps"), Some("30"), "{i}");
        }
        // v1.2.1の雛形に行がないことを先に見る。あると下は足されたことの検査にならない。
        assert!(!OLD_TEMPLATES[4].contains("replay_skip_fps"));
        let user =
            OLD_TEMPLATES[4].replace("\nvsync = off\n", "\nvsync = on\nreplay_slow_fps = 45\n");
        assert_ne!(user, OLD_TEMPLATES[4]);
        let r = upgrade_known(&dist, &user);
        assert!(r.is_safe(), "{r:?}");
        let got = ini::parse(&r.text).unwrap();
        assert_eq!(got.get("pacing", "replay_slow_fps"), Some("45"));
        assert_eq!(got.get("pacing", "replay_skip_fps"), Some("240"));
        assert_eq!(got.get("pacing", "vsync"), Some("on"));
    }

    // 新しいキーも書いてあるときは古いキーの値で上書きしない。読み替えた行は雛形の`wait`の行に入る。
    #[test]
    fn auto_window_is_carried_over_as_wait() {
        let dist = crate::ini_store::dist_ini_text();
        let v111 = OLD_TEMPLATES[2];
        assert!(
            v111.contains("\n; auto_window = b-hybrid\n"),
            "v1.1.1 の配る ini"
        );
        for (old, new) in [
            ("b-hybrid", "passive"),
            ("b-spin", "active"),
            ("bogus", "bogus"),
        ] {
            let user = v111.replace(
                "\n; auto_window = b-hybrid\n",
                &format!("\nauto_window = {old}\n"),
            );
            let r = upgrade_known(&dist, &user);
            assert!(r.is_safe(), "{r:?}");
            let got = ini::parse(&r.text).unwrap();
            assert_eq!(got.get("pacing", "wait"), Some(new), "{old}");
            assert_eq!(got.get("pacing", "auto_window"), None, "{old}");
            assert!(r.kept.contains(&who("pacing", "wait")), "{r:?}");
            assert!(r.carried.is_empty(), "{r:?}");
        }
        let both = "[pacing]\nauto_window = b-spin\nwait = passive\n";
        let r = upgrade_known(&dist, both);
        assert_eq!(r.superseded, vec![who("pacing", "auto_window")], "{r:?}");
        // 読み替えた値が同じなら失うものはないので知らせない。
        let same = "[pacing]\nauto_window = b-spin\nwait = active\n";
        let s = upgrade_known(&dist, same);
        assert!(s.superseded.is_empty(), "{s:?}");
        let got = ini::parse(&r.text).unwrap();
        assert_eq!(got.get("pacing", "wait"), Some("passive"));
        assert_eq!(got.get("pacing", "auto_window"), None);
        let both = "[pacing]\nwait = passive\nauto_window = b-spin\n";
        let got = ini::parse(&upgrade_known(&dist, both).text).unwrap();
        assert_eq!(got.get("pacing", "wait"), Some("passive"), "順番に依らない");
    }

    // 変えた`ff_max`はfpsに読み替える（60 × n。120を割る値は120）。既定の8は移さず雛形の480になる。
    #[test]
    fn ff_max_is_carried_over_as_ff_fps() {
        let dist = crate::ini_store::dist_ini_text();
        let v122 = OLD_TEMPLATES[5];
        assert!(v122.contains("\nff_max = 8\n"), "v1.2.2 の配る ini");
        for (old, new) in [("1", "120"), ("3", "180"), ("12", "720"), ("16", "960")] {
            let user = v122.replace("\nff_max = 8\n", &format!("\nff_max = {old}\n"));
            let r = upgrade_known(&dist, &user);
            assert!(r.is_safe(), "{r:?}");
            let got = ini::parse(&r.text).unwrap();
            assert_eq!(got.get("spectate", "ff_fps"), Some(new), "{old}");
            assert_eq!(got.get("spectate", "ff_max"), None, "{old}");
            assert!(r.carried.is_empty(), "{r:?}");
        }
        let r = upgrade_known(&dist, v122);
        let got = ini::parse(&r.text).unwrap();
        assert_eq!(got.get("spectate", "ff_fps"), Some("480"));
        assert_eq!(r.text, dist);
        let both = "[spectate]\nff_max = 4\nff_fps = 600\n";
        let got = ini::parse(&upgrade_known(&dist, both).text).unwrap();
        assert_eq!(got.get("spectate", "ff_fps"), Some("600"));
    }

    #[test]
    fn every_old_template_file_is_listed() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ini_templates");
        let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
            .collect();
        let mut listed: Vec<String> = OLD_TEMPLATES.iter().map(|t| t.to_string()).collect();
        on_disk.sort();
        listed.sort();
        assert!(!listed.is_empty());
        assert_eq!(on_disk, listed);
        for t in OLD_TEMPLATES {
            assert!(ini::parse_lenient(t).dropped.is_empty(), "雛形に読めない行");
        }
    }

    #[test]
    fn keys_before_any_section_are_kept_before_the_first_section() {
        let r = upgrade(T, "top = 1\n[ui]\nlang = ja\n");
        assert!(r.is_safe(), "{r:?}");
        assert_eq!(ini::parse(&r.text).unwrap().get("", "top"), Some("1"));
        assert!(
            r.text.contains("; 2 行目\ntop = 1\n\n[netplay]"),
            "{}",
            r.text
        );
        assert_eq!(r.carried, vec![who("", "top")]);
        // 雛形の最初がヘッダならヘッダの前に追加して空行を挟む。
        let r = upgrade("[a]\nk = 1\n", "top = 1\n");
        assert_eq!(r.text, "top = 1\n\n[a]\nk = 1\n");
        assert!(r.is_safe());
    }

    #[test]
    fn a_template_without_a_final_newline_gets_one_only_when_something_is_appended() {
        let r = upgrade("[a]\nk = 1", "[a]\nk = 2\n");
        assert_eq!(r.text, "[a]\nk = 2");
        let r = upgrade("[a]\nk = 1", "[b]\nx = 2\n");
        assert_eq!(r.text, "[a]\nk = 1\n\n[b]\nx = 2\n");
    }

    #[test]
    fn rewrite_writes_through_a_temp_file_and_leaves_an_unchanged_ini_alone() {
        use crate::ini_store;
        let dir = std::env::temp_dir().join(format!("higanr_ini_upgrade_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("HiganRTool.ini");
        // iniがなければ作らない。
        assert!(ini_store::rewrite(&p, |_| Some("x".into())).is_err());
        assert!(!p.exists());
        // Shift_JISのiniは値を読んでUTF-8で書く。
        let sjis = encoding_rs::SHIFT_JIS
            .encode("[netplay]\nname = 花映塚\nenable = 0\n")
            .0
            .into_owned();
        std::fs::write(&p, &sjis).unwrap();
        let wrote = ini_store::rewrite(&p, |old| Some(upgrade(T, old).text)).unwrap();
        assert!(wrote);
        let now = std::fs::read_to_string(&p).unwrap();
        let got = ini::parse(&now).unwrap();
        assert_eq!(got.get("netplay", "name"), Some("花映塚"));
        assert_eq!(got.get("netplay", "enable"), Some("0"));
        // 同じ中身なら書かない。
        assert_eq!(
            ini_store::rewrite(&p, |old| Some(old.to_string())),
            Ok(false)
        );
        assert_eq!(ini_store::rewrite(&p, |_| None), Ok(false));
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, vec![std::ffi::OsString::from("HiganRTool.ini")]);
        // 読めない中身は書かない。
        std::fs::write(&p, b"\xFF\xFE[a]").unwrap();
        assert!(ini_store::rewrite(&p, |_| Some("x".into())).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), b"\xFF\xFE[a]");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_shipped_template_is_a_fixed_point_and_takes_a_users_values() {
        let shipped = crate::ini_store::dist_ini_text();
        let same = upgrade(&shipped, &shipped);
        assert_eq!(same.text, shipped);
        assert!(same.is_safe() && same.carried.is_empty(), "{same:?}");
        assert!(!same.kept.is_empty());
        let empty = upgrade(&shipped, "");
        assert_eq!(empty.text, shipped);
        // 利用者が全部の値を変えたiniを配布用iniの形に移しても全部残る。
        let mine = ini::parse_lenient(&shipped).ini;
        let mut user = String::new();
        for s in std::iter::once("").chain(mine.sections().iter().map(String::as_str)) {
            if !s.is_empty() {
                user.push_str(&format!("[{s}]\n"));
            }
            for (k, _) in mine.keys(s) {
                user.push_str(&format!("{k} = u_{s}_{k}\n"));
            }
        }
        let r = upgrade(&shipped, &user);
        assert!(r.is_safe() && r.carried.is_empty(), "{r:?}");
        let got = ini::parse_lenient(&r.text).ini;
        for s in std::iter::once("").chain(mine.sections().iter().map(String::as_str)) {
            for (k, _) in mine.keys(s) {
                assert_eq!(
                    got.get(s, k),
                    Some(format!("u_{s}_{k}").as_str()),
                    "{s} {k}"
                );
            }
        }
    }
}
