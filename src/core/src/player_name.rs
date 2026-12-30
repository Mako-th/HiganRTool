//! プレイヤー名（ゲーム内メニューの「名前」）に使える文字の決まりと編集。
//! 名前は接続するときにHELLOで相手へ送る（`handshake::Name`。UTF-8で32バイトまで）。元の値はiniの`name`。
//! - メニューで打つ名前: 半角の0x20〜0x7Eのうち`` ` `` `;` `/` 以外で32文字まで。ルーム名と同じ文字
//! - iniの`name`: 文字は調べない。任意のUTF-8を32バイトで切る。メニューで打てない文字があれば打ち直すときに空から始める
//!
//! 文字の受け取りとiniの書き換えはDLLがする。`NameBuf`は確保しない。

use crate::room::RoomName;
use crate::text_field::{FieldKind, TextBuf, TextInput};
use crate::wire::NAME_MAX;

/// 名前の長さの上限（バイト）。HELLOのnameのフィールド（`wire::NAME_MAX`）と同じ。
pub const PLAYER_NAME_MAX: usize = NAME_MAX;

/// 以前のバージョンが名前を保存していたファイル。接続コードと同じフォルダにある。
/// 起動時にDLLの`ini_save::migrate_legacy`がiniの`name`へ移して消す。
pub const PLAYER_NAME_FILE: &str = "player_name.txt";

/// `NameBuf`をu32の列に詰めたときの長さ。文字を4バイトずつ詰め、最後に文字数の1ワードを置く。
pub const NAME_BUF_WORDS: usize = PLAYER_NAME_MAX / 4 + 1;
const _: () = assert!(PLAYER_NAME_MAX.is_multiple_of(4));

/// 初期設定の名前（配布するiniの`name`の値）。この名前のままの間メニューは「設定」でプレイヤー名を設定するよう案内する。
pub const DEFAULT_NAME: &str = "HiganRTool";

/// 名前に打てる文字かどうか。ルーム名と同じ。
pub fn accepts_char(c: char) -> bool {
    RoomName::accepts_char(c)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameWhy {
    Empty,
    BadChar,
}

/// 名前の入力欄。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct NameKind {
    /// `lossy`が打てない文字を`?`に直したかどうか。`?`も打てる文字なので文字を見ても区別できない。
    replaced: bool,
}

impl FieldKind for NameKind {
    const EMPTY: Self = NameKind { replaced: false };
    fn accepts(c: char) -> bool {
        accepts_char(c)
    }
}

/// 入力中の名前（ASCII）。
pub type NameBuf = TextBuf<NameKind, PLAYER_NAME_MAX>;

impl core::fmt::Debug for NameBuf {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NameBuf")
            .field("text", &self.as_str())
            .field("replaced", &self.kind.replaced)
            .finish()
    }
}

impl NameBuf {
    /// 前後の空白を除いた名前を作る。空・長すぎる・打てない文字があるときは`None`。
    pub fn from_name(s: &str) -> Option<NameBuf> {
        let t = s.trim_matches(' ');
        if t.is_empty() {
            return None;
        }
        let mut b = NameBuf::new();
        for c in t.chars() {
            if !b.push(c) {
                return None;
            }
        }
        Some(b)
    }

    /// 表示用の名前を作る。打てない文字は`?`にし、`PLAYER_NAME_MAX`文字で切る。
    pub fn lossy(s: &str) -> NameBuf {
        let mut b = NameBuf::new();
        for c in s.trim_matches(' ').chars().take(PLAYER_NAME_MAX) {
            let shown = if accepts_char(c) {
                c
            } else {
                b.kind.replaced = true;
                '?'
            };
            b.push(shown);
        }
        b
    }

    /// 既定の名前（`DEFAULT_NAME`）のままかどうか。
    pub fn is_default(&self) -> bool {
        self.as_str() == DEFAULT_NAME
    }

    /// 今の名前の続きから編集できるかどうか。`lossy`が`?`に直した名前はfalse。メニューで打ち直すときは空から始める。
    pub fn is_editable(&self) -> bool {
        !self.kind.replaced
    }

    pub fn parse(&self) -> Result<NameBuf, NameWhy> {
        if !self.is_editable() {
            return Err(NameWhy::BadChar);
        }
        NameBuf::from_name(self.as_str()).ok_or(NameWhy::Empty)
    }

    /// u32の列に詰める。アトミック変数で別のスレッド（監視の処理・ソケットを開くスレッド）へ渡すため。
    pub fn to_words(&self) -> [u32; NAME_BUF_WORDS] {
        self.pack()
    }

    /// `to_words`の逆。壊れた値なら読める所までで切る。パニックしない。
    pub fn from_words(w: &[u32; NAME_BUF_WORDS]) -> NameBuf {
        Self::unpack(w)
    }
}

pub type NameInput = TextInput<NameBuf>;

#[cfg(test)]
impl NameInput {
    const BACKSPACE: u16 = crate::room_input::UNIT_BACKSPACE;
}

/// 以前のバージョンが保存したファイル（`PLAYER_NAME_FILE`）から名前を読む。見るのは最初の1行だけ。
/// 日本語の名前も読む。`PLAYER_NAME_MAX`バイトを超える分は文字の境目で切る。
/// 空の行と制御文字を含む行は`None`。
pub fn parse_file(text: &str) -> Option<String> {
    let first = text.trim_start_matches('\u{FEFF}').lines().next()?.trim();
    if first.is_empty() || first.chars().any(char::is_control) {
        return None;
    }
    let mut end = 0;
    for (i, c) in first.char_indices() {
        let e = i + c.len_utf8();
        if e > PLAYER_NAME_MAX {
            break;
        }
        end = e;
    }
    let cut = first.get(..end)?.trim();
    (!cut.is_empty()).then(|| cut.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room_input::{Edit, UNIT_ENTER, UNIT_LINE_FEED};

    /// ルーム名の表との一致に加えて名前の仕様（0x20〜0x7Eのうち`` ` `` `;` `/` 以外）そのものも見る。
    #[test]
    fn the_name_chars_are_the_room_name_chars() {
        for u in 0..0x3100u32 {
            let c = char::from_u32(u).unwrap();
            assert_eq!(accepts_char(c), RoomName::accepts_char(c), "{u:#x}");
        }
        assert!(
            ['a', 'Z', '0', '-', '_', '@', '.', ' ', '"', '\\']
                .into_iter()
                .all(accepts_char)
        );
        assert!(
            ['`', ';', '/', 'あ', 'Ａ']
                .into_iter()
                .all(|c| !accepts_char(c))
        );
    }

    fn typed(text: &str) -> NameInput {
        let mut i = NameInput::default();
        for u in text.encode_utf16() {
            i.feed(u);
        }
        i
    }

    #[test]
    fn the_accepted_characters_are_printable_ascii_except_backtick_semicolon_and_slash() {
        assert_eq!(typed("Synth-Name_7").text().as_str(), "Synth-Name_7");
        assert_eq!(typed("a@b").text().as_str(), "a@b");
        assert_eq!(typed("ＡＢ０９－＿＠").text().as_str(), "AB09-_@");
        assert_eq!(
            typed("ＡＢ．／；").text().as_str(),
            "AB.",
            "全角は半角に直してから見る"
        );
        for kept in [" ", ".", "\\", ":", "?", "#", "\"", "<", "'"] {
            let got = typed(&format!("a{kept}b"));
            assert_eq!(got.text().as_str(), format!("a{kept}b"), "{kept:?}");
        }
        for dropped in ["/", ";", "`", "あ", "部", "ｱ", "　", "😀"] {
            let got = typed(&format!("a{dropped}b"));
            assert_eq!(got.text().as_str(), "ab", "{dropped:?}");
        }
        let mut i = NameInput::default();
        assert_eq!(i.feed(u16::from(b'/')), Edit::Rejected);
        assert_eq!(i.feed(u16::from(b';')), Edit::Rejected);
        assert_eq!(i.feed(u16::from(b'`')), Edit::Rejected);
        assert_eq!(i.feed(u16::from(b'.')), Edit::Changed);
        assert_eq!(i.feed(u16::from(b' ')), Edit::Changed, "間の空白は受ける");
        assert_eq!(i.feed(u16::from(b'-')), Edit::Changed);
        assert_eq!(i.feed(u16::from(b'_')), Edit::Changed);
        assert_eq!(i.feed(u16::from(b'@')), Edit::Changed);
        assert_eq!(i.feed(0x1B), Edit::Nothing, "Esc は文字ではない");
        assert_eq!(i.feed(UNIT_ENTER), Edit::Enter);
        assert_eq!(i.feed(UNIT_LINE_FEED), Edit::Enter);
        let mut accepted = 0usize;
        for u in 0..=u16::MAX {
            let mut x = NameInput::default();
            let got = x.feed(u) == Edit::Changed && !x.text().is_empty();
            let folded = crate::room_input::fold_unit(u).is_some_and(accepts_char)
                && !matches!(u, 0..0x20 | 0x7F);
            assert_eq!(got, folded, "{u:#06x}");
            accepted += usize::from(got);
        }
        // 半角92（0x20〜0x7Eの95から`` ` `` `;` `/` を除く）＋ 全角 91（`！`〜`～` の94から同じ3つ。全角の空白は直さず受けない）。
        assert_eq!(accepted, 92 + 91);
    }

    #[test]
    fn the_buffer_stops_at_the_hello_limit_and_backspace_works() {
        assert_eq!(PLAYER_NAME_MAX, NAME_MAX);
        let mut i = typed(&"a".repeat(PLAYER_NAME_MAX));
        assert_eq!(i.text().len(), PLAYER_NAME_MAX);
        assert_eq!(i.feed(u16::from(b'b')), Edit::Nothing);
        assert_eq!(i.feed(NameInput::BACKSPACE), Edit::Changed);
        assert_eq!(i.feed(u16::from(b'b')), Edit::Changed);
        assert_eq!(i.text().as_str(), format!("{}b", "a".repeat(31)));
        let mut e = NameInput::default();
        assert_eq!(e.feed(NameInput::BACKSPACE), Edit::Nothing);
        let mut s = NameInput::new(NameBuf::from_name("Alice").unwrap());
        s.feed(NameInput::BACKSPACE);
        assert_eq!(s.text().as_str(), "Alic");
    }

    #[test]
    fn deciding_trims_the_ends_and_refuses_empty_and_unusable_names() {
        let parse = |s: &str| NameBuf::lossy(s).parse();
        assert_eq!(parse("  Bob  ").unwrap().as_str(), "Bob");
        assert_eq!(parse("a  b").unwrap().as_str(), "a  b", "間の空白は残す");
        assert_eq!(parse("a-b_c").unwrap().as_str(), "a-b_c");
        assert_eq!(parse(""), Err(NameWhy::Empty));
        assert_eq!(parse("   "), Err(NameWhy::Empty));
        assert_eq!(parse("テスト"), Err(NameWhy::BadChar));
        assert_eq!(parse("a.b").unwrap().as_str(), "a.b");
        assert_eq!(parse("a;b"), Err(NameWhy::BadChar));
        // 前後の空白を除くのは`parse`と`from_name`（iniから来た文字列の入口）。`push`は打った空白をそのまま足す。
        let mut raw = NameBuf::new();
        for c in "  x ".chars() {
            raw.push(c);
        }
        assert_eq!(raw.as_str(), "  x ");
        assert_eq!(raw.parse().unwrap().as_str(), "x");
        assert_eq!(NameBuf::from_name("  y ").unwrap().as_str(), "y");
        assert_eq!(NameBuf::from_name("a b").unwrap().as_str(), "a b");
        assert_eq!(NameBuf::from_name("a.b").unwrap().as_str(), "a.b");
        for bad in ["a;b", "a`b", "a/b"] {
            assert_eq!(NameBuf::from_name(bad), None, "{bad:?}");
        }
        assert_eq!(NameBuf::from_name(&"a".repeat(33)), None);
    }

    #[test]
    fn a_name_from_ini_is_shown_lossily_and_only_a_clean_one_is_editable() {
        let jp = NameBuf::lossy("テスト");
        assert_eq!(jp.as_str(), "???");
        assert!(!jp.is_editable());
        let ok = NameBuf::lossy("Alice-2_b");
        assert_eq!(ok.as_str(), "Alice-2_b");
        assert!(ok.is_editable());
        let sp = NameBuf::lossy("Alice 2.0");
        assert_eq!(sp.as_str(), "Alice 2.0");
        assert!(sp.is_editable());
        let bad = NameBuf::lossy("A;b`c/d");
        assert_eq!(bad.as_str(), "A?b?c?d");
        assert!(!bad.is_editable());
        let long = NameBuf::lossy(&"あ".repeat(40));
        assert_eq!(long.len(), PLAYER_NAME_MAX);
        assert_eq!(NameBuf::lossy("  Bob ").as_str(), "Bob");
    }

    #[test]
    fn words_round_trip_and_broken_words_do_not_panic() {
        let n = NameBuf::from_name("Round-Trip_1x").unwrap();
        assert_eq!(NameBuf::from_words(&n.to_words()), n);
        let mut w = [0xFFFF_FFFFu32; NAME_BUF_WORDS];
        let b = NameBuf::from_words(&w);
        assert!(b.is_empty(), "受けない値の語から名前ができた");
        w[NAME_BUF_WORDS - 1] = u32::MAX;
        let _ = NameBuf::from_words(&w);
        let a = NameBuf::from_name(&"a".repeat(PLAYER_NAME_MAX)).unwrap();
        assert_eq!(NameBuf::from_words(&a.to_words()).len(), PLAYER_NAME_MAX);
    }

    #[test]
    fn the_name_file_is_read_leniently_but_never_longer_than_hello() {
        assert_eq!(parse_file("Alice\n").as_deref(), Some("Alice"));
        assert_eq!(
            parse_file("\u{FEFF}  Bob \r\nsecond\n").as_deref(),
            Some("Bob")
        );
        assert_eq!(parse_file("テスト\n").as_deref(), Some("テスト"));
        for bad in ["", "\n", "   \n", "a\u{7}b\n", "\n\nabc\n"] {
            assert_eq!(parse_file(bad), None, "{bad:?}");
        }
        // 日本語1文字 = 3バイトの途中で切らない。
        let cut = parse_file(&"あ".repeat(11)).unwrap();
        assert_eq!(cut.len(), 30);
        assert!(cut.len() <= PLAYER_NAME_MAX);
        assert_eq!(parse_file(&"a".repeat(32)).unwrap().len(), 32);
        assert_eq!(parse_file(&"a".repeat(40)).unwrap().len(), 32);
    }
}
