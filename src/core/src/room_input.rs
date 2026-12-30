//! ゲーム内のメニューでルーム名をキーボードから打つ入力欄。文字の受け方・編集・初期値だけを持つ。
//! ウィンドウから文字（`WM_CHAR`）を受けるのはDLLの`text_input_win`。決定した名前は`ini_save`がiniの`room`に書く。次に入力するときの初期値になる。
//!
//! 受けるキー:
//! - `RoomName::accepts_char`の文字: 32文字（`ROOM_NAME_MAX`）まで。全角の`！`〜`～`は半角に直して受ける
//! - Backspace・Ctrl+Backspace: 1文字消す
//! - Enter: 決定する。前後の空白を除いて`RoomName::parse`で検証する。空や`w.`で始まる名前などは断られ、メニューが理由を出して入力を続ける
//! - Ctrl+C・Ctrl+V: コピーと貼り付け
//!
//! ヒープを確保しない。ルーム名は本ログに書かないので`RoomBuf`の`Debug`も中身を書かない。

use crate::room::{ROOM_NAME_MAX, RoomName, RoomNameError};
use crate::text_field::{FieldKind, TextBuf, TextInput};

/// 以前のバージョンがルーム名を保存していたファイルの名前。接続コードと同じフォルダにある。DLLが起動時に中身をiniの`room`へ移して消す。
pub const ROOM_LAST_FILE: &str = "room_last.txt";

/// `WM_CHAR`で届く制御文字。`UNIT_DELETE`はCtrl+Backspace、`UNIT_COPY`はCtrl+C、`UNIT_PASTE`はCtrl+Vで届く。
pub const UNIT_BACKSPACE: u16 = 0x08;
pub const UNIT_DELETE: u16 = 0x7F;
pub const UNIT_ENTER: u16 = 0x0D;
pub const UNIT_LINE_FEED: u16 = 0x0A;
pub const UNIT_COPY: u16 = 0x03;
pub const UNIT_PASTE: u16 = 0x16;

/// ルーム名の欄の種類。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RoomKind;

impl FieldKind for RoomKind {
    const EMPTY: Self = RoomKind;
    fn accepts(c: char) -> bool {
        RoomName::accepts_char(c)
    }
}

pub type RoomBuf = TextBuf<RoomKind, ROOM_NAME_MAX>;

/// `RoomBuf`をアトミック変数で渡すときのワードの数。文字を4バイトずつ入れ、最後の1ワードに長さを入れる。
pub const ROOM_BUF_WORDS: usize = ROOM_NAME_MAX / 4 + 1;
const _: () = assert!(ROOM_NAME_MAX.is_multiple_of(4));

impl core::fmt::Debug for RoomBuf {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("RoomBuf(<ルーム名は記録しない>)")
    }
}

impl RoomBuf {
    /// 名前の前後の空白を除いて作る。`RoomName::parse`が断る名前なら`None`。
    pub fn from_name(s: &str) -> Option<RoomBuf> {
        let name = RoomName::parse(s).ok()?;
        let mut b = RoomBuf::new();
        for c in name.as_str().chars() {
            if !b.push(c) {
                return None;
            }
        }
        Some(b)
    }

    pub fn parse(&self) -> Result<RoomName, RoomNameError> {
        RoomName::parse(self.as_str())
    }

    /// 監視の処理のスレッドへアトミック変数で渡すためにワードの列にする（`net_ui::RoomNameBox`）。
    pub fn to_words(&self) -> [u32; ROOM_BUF_WORDS] {
        self.pack()
    }

    /// `to_words`の逆。文字として受けない値・長すぎる長さは受けるところまでで切る。
    pub fn from_words(w: &[u32; ROOM_BUF_WORDS]) -> RoomBuf {
        Self::unpack(w)
    }
}

/// ウィンドウから来たUTF-16の1単位を半角の文字にする。全角の`！`〜`～`（U+FF01〜U+FF5E）は半角（0x21〜0x7E）に直す。ほかは`None`。
/// 絵文字は2単位に割れて届くがどちらも`None`になる。
/// 欄に使える文字かどうかはここでは見ない（`RoomName::accepts_char`）。
pub fn fold_unit(unit: u16) -> Option<char> {
    match unit {
        0x20..=0x7E => Some(char::from(unit as u8)),
        0xFF01..=0xFF5E => Some(char::from((unit - 0xFEE0) as u8)),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextKey {
    Char(char),
    Backspace,
    Enter,
    /// 欄に使えない文字。ルーム名なら半角カナ・日本語・`` ` `` `;` `/`・全角の空白・絵文字の割れた単位。画面に案内を出すために`Ignore`と分ける。
    Rejected,
    /// Ctrl+C（欄の中身をクリップボードへコピーする）。
    Copy,
    /// Ctrl+V（欄の中身をクリップボードの文字で置き換える）。
    Paste,
    Ignore,
}

pub fn classify(unit: u16) -> TextKey {
    classify_by(unit, RoomKind::accepts)
}

/// `classify`と同じ。受ける文字だけを`accepts`で変えられる。
/// ほかの入力欄（`text_field`）も制御文字と全角の扱いをそろえるためにこれを使う。
pub fn classify_by(unit: u16, accepts: fn(char) -> bool) -> TextKey {
    match unit {
        UNIT_BACKSPACE | UNIT_DELETE => TextKey::Backspace,
        UNIT_ENTER | UNIT_LINE_FEED => TextKey::Enter,
        UNIT_COPY => TextKey::Copy,
        UNIT_PASTE => TextKey::Paste,
        0..0x20 => TextKey::Ignore,
        u => match fold_unit(u) {
            Some(c) if accepts(c) => TextKey::Char(c),
            _ => TextKey::Rejected,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edit {
    Nothing,
    /// 使えない文字が打たれたので捨てた（呼び出し元が使えない文字の案内を出す）。
    Rejected,
    Changed,
    Enter,
    /// `Copy`と`Paste`は欄の中身を変えない。クリップボードの読み書きは呼び出し元が頼む。
    Copy,
    Paste,
}

pub type RoomInput = TextInput<RoomBuf>;

/// 入力欄の初期値。iniの`room`がないときと、ルーム名に使えない値のときは空にする。
pub fn initial(ini: Option<&str>) -> RoomBuf {
    initial_from(ini).0
}

/// 初期値をどこから取ったか。本ログにはこれだけを書き、ルーム名は書かない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitialFrom {
    Ini,
    Empty,
}

pub fn initial_from(ini: Option<&str>) -> (RoomBuf, InitialFrom) {
    match ini.and_then(RoomBuf::from_name) {
        Some(b) => (b, InitialFrom::Ini),
        None => (RoomBuf::new(), InitialFrom::Empty),
    }
}

/// 以前のバージョンのファイル（`ROOM_LAST_FILE`）の中身からルーム名を読む。先頭のBOMと前後の空白を除き、最初の1行だけを見る。
/// ルーム名に使えない値なら`None`。
pub fn parse_last(text: &str) -> Option<RoomBuf> {
    let first = text.trim_start_matches('\u{FEFF}').lines().next()?;
    RoomBuf::from_name(first.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str) -> RoomInput {
        let mut i = RoomInput::default();
        for u in text.encode_utf16() {
            i.feed(u);
        }
        i
    }

    #[test]
    fn full_width_alphanumerics_fold_to_ascii_and_the_rest_is_dropped() {
        assert_eq!(
            typed("ＡＢＣａｂｃ０９－＿＠").text().as_str(),
            "ABCabc09-_@"
        );
        assert_eq!(typed("Synth-Room_7").text().as_str(), "Synth-Room_7");
        assert_eq!(typed("a@b").text().as_str(), "a@b");
        for kept in [" ", ".", "\\", "?", "#", "\"", "！", "．"] {
            let want = match kept {
                "！" => "a!b".to_string(),
                "．" => "a.b".to_string(),
                k => format!("a{k}b"),
            };
            assert_eq!(
                typed(&format!("a{kept}b")).text().as_str(),
                want,
                "{kept:?}"
            );
        }
        for dropped in ["/", ";", "`", "／", "；", "　", "部", "あ", "ｱ", "😀"] {
            let got = typed(&format!("a{dropped}b"));
            assert_eq!(got.text().as_str(), "ab", "{dropped:?}");
        }
        assert_eq!(typed("ab").text().as_str(), "ab");
        assert_eq!(typed("a\u{7F}xb").text().as_str(), "xb");
        // 範囲の境目: 全角の`！`（FF01）の手前（FF00）と`～`（FF5E）の後ろ（FF5F）は直さない。
        assert_eq!(fold_unit(0xFF00), None);
        assert_eq!(fold_unit(0xFF5F), None);
        assert_eq!(fold_unit(0xFF01), Some('!'));
        assert_eq!(fold_unit(0xFF5E), Some('~'));
    }

    #[test]
    fn the_input_filter_is_the_same_gate_as_room_name_parse() {
        let mut accepted = 0usize;
        for u in 0..=u16::MAX {
            if let TextKey::Char(c) = classify(u) {
                accepted += 1;
                // 1文字だけの名は空白（空と同じ）と`.`（`.`の名）で断られるので、前に1文字置く。
                assert!(
                    RoomName::parse(&format!("x{c}")).is_ok(),
                    "入力は受けるが parse は断る: {u:#06x}"
                );
            }
        }
        // 母数が0のまま通らないように数で縛る（半角92 ＋ 全角91。`` ` `` `;` `/` を除く）。
        assert_eq!(accepted, 92 + 91);
        for c in (0u8..=0x7F).map(char::from) {
            let parse_ok = RoomName::parse(&format!("x{c}")).is_ok();
            let input_ok = matches!(classify(u16::from(c as u8)), TextKey::Char(x) if x == c);
            assert_eq!(parse_ok, input_ok, "{c:?}");
        }
    }

    #[test]
    fn the_buffer_stops_at_32_and_backspace_enter_work() {
        let mut i = typed(&"a".repeat(32));
        assert_eq!(i.text().len(), 32);
        assert_eq!(i.feed(u16::from(b'b')), Edit::Nothing, "33 文字目を受けた");
        assert_eq!(i.text().len(), 32);
        assert_eq!(i.feed(UNIT_BACKSPACE), Edit::Changed);
        assert_eq!(i.text().len(), 31);
        assert_eq!(i.feed(u16::from(b'b')), Edit::Changed, "消した後に入らない");
        assert_eq!(i.text().as_str(), format!("{}b", "a".repeat(31)));
        let mut e = RoomInput::default();
        assert_eq!(e.feed(UNIT_BACKSPACE), Edit::Nothing);
        assert_eq!(e.feed(UNIT_ENTER), Edit::Enter);
        assert_eq!(e.feed(UNIT_LINE_FEED), Edit::Enter);
        assert!(e.text().is_empty(), "Enter が文字を変えた");
        let mut s = RoomInput::new(RoomBuf::from_name("last-room").unwrap());
        assert_eq!(s.feed(u16::from(b'2')), Edit::Changed);
        s.feed(UNIT_BACKSPACE);
        s.feed(UNIT_BACKSPACE);
        assert_eq!(s.text().as_str(), "last-roo");
        for u in [0x1B, 0x09, 0x01] {
            assert_eq!(s.feed(u), Edit::Nothing, "{u:#x}");
        }
    }

    #[test]
    fn unusable_typed_characters_are_reported_but_control_keys_are_not() {
        let mut i = RoomInput::new(RoomBuf::from_name("ab").unwrap());
        for dropped in [
            'ｱ', 'ﾝ', '部', 'あ', '／', '；', '　', '/', ';', '`', '\u{80}',
        ] {
            let mut b = [0u16; 2];
            let u = dropped.encode_utf16(&mut b)[0];
            assert_eq!(i.feed(u), Edit::Rejected, "{dropped:?}");
        }
        for u in "😀".encode_utf16() {
            assert_eq!(i.feed(u), Edit::Rejected, "{u:#06x}");
        }
        assert_eq!(i.text().as_str(), "ab", "捨てた文字が名前に入った");
        assert_eq!(i.feed(u16::from(b'c')), Edit::Changed);
        assert_eq!(i.feed(0xFF21), Edit::Changed, "全角の A");
        assert_eq!(i.feed(UNIT_BACKSPACE), Edit::Changed);
        assert_eq!(i.feed(UNIT_ENTER), Edit::Enter);
        for u in (0u16..0x20).filter(|u| ![0x03, 0x08, 0x0A, 0x0D, 0x16].contains(u)) {
            assert_eq!(i.feed(u), Edit::Nothing, "{u:#x}");
        }
        assert_eq!(i.feed(0x03), Edit::Copy, "Ctrl+C");
        assert_eq!(i.feed(0x16), Edit::Paste, "Ctrl+V");
        assert_eq!(i.text().as_str(), "abc", "Ctrl+C・Ctrl+V が文字を変えた");
        assert_eq!(i.feed(0x7F), Edit::Changed, "0x7F は Backspace");
    }

    #[test]
    fn deciding_uses_the_room_name_gate() {
        assert_eq!(RoomBuf::new().parse().unwrap_err(), RoomNameError::Empty);
        assert!(typed("Synth-Room_7").text().parse().is_ok());
        assert_eq!(
            typed("Synth-Room_7").text().parse().unwrap().as_str(),
            "Synth-Room_7"
        );
        // `.`だけの名は入力が受けるが決定できない。iniや覚えたファイルから来ても`from_name`が断る。
        assert_eq!(RoomBuf::from_name("."), None);
        assert_eq!(RoomBuf::from_name(".."), None);
        assert_eq!(RoomBuf::from_name(""), None);
        assert_eq!(RoomBuf::from_name("   "), None);
        assert_eq!(RoomBuf::from_name("部屋"), None);
        for bad in ["a;b", "a`b", "a/b", "w.x", "Q.x", " w.x"] {
            assert_eq!(RoomBuf::from_name(bad), None, "{bad:?}");
        }
        assert_eq!(RoomBuf::from_name("a b").unwrap().as_str(), "a b");
        assert_eq!(RoomBuf::from_name("a.b").unwrap().as_str(), "a.b");
        // 前後の空白は除いて持つ（iniに書く名にも空白が残らない）。
        assert_eq!(RoomBuf::from_name("  a b ").unwrap().as_str(), "a b");
        assert_eq!(typed("  a b ").text().parse().unwrap().as_str(), "a b");
        assert_eq!(
            typed("w.x").text().parse(),
            Err(RoomNameError::ReservedPrefix)
        );
        assert_eq!(RoomBuf::from_name(&"a".repeat(33)), None);
        assert_eq!(
            RoomBuf::from_name(&"a".repeat(32)).unwrap().as_str(),
            "a".repeat(32)
        );
    }

    #[test]
    fn the_initial_value_is_the_ini_room_or_empty() {
        assert_eq!(initial(Some("from-ini")).as_str(), "from-ini");
        for bad in [
            None,
            Some(""),
            Some("花 映塚"),
            Some("bad;name"),
            Some("w.room"),
            Some(".."),
        ] {
            assert_eq!(initial(bad).as_str(), "", "{bad:?}");
            assert_eq!(initial_from(bad).1, InitialFrom::Empty, "{bad:?}");
        }
        assert_eq!(initial(Some("good name.1")).as_str(), "good name.1");
        assert_eq!(initial_from(Some("x")).1, InitialFrom::Ini);
    }

    #[test]
    fn the_old_remembered_file_is_read_and_a_broken_one_is_ignored() {
        let name = RoomBuf::from_name("Room_9-x").unwrap();
        assert_eq!(parse_last("Room_9-x\n"), Some(name));
        assert_eq!(parse_last("\u{FEFF}Room_9-x\r\n"), Some(name));
        assert_eq!(parse_last("  Room_9-x  \n"), Some(name));
        assert_eq!(parse_last("Room_9-x"), Some(name));
        for bad in ["", "\n", "   \n", "a;b\n", "部屋\n", "..\n", "\nRoom_9-x\n"] {
            assert_eq!(parse_last(bad), None, "{bad:?}");
        }
        assert_eq!(parse_last("a b\n").unwrap().as_str(), "a b");
    }

    #[test]
    fn words_round_trip_and_garbage_words_are_cut() {
        for n in [0usize, 1, 3, 4, 5, 31, 32] {
            let name = RoomBuf::from_name(&"Ab1-_".repeat(7)[..n]).unwrap_or_default();
            assert_eq!(name.len(), n);
            assert_eq!(RoomBuf::from_words(&name.to_words()), name, "{n}");
        }
        let mut w = [0xFFFF_FFFFu32; ROOM_BUF_WORDS];
        assert!(
            RoomBuf::from_words(&w).is_empty(),
            "文字でないバイトを入れた"
        );
        w[0] = u32::from_le_bytes(*b"ab\0c");
        w[ROOM_BUF_WORDS - 1] = 4;
        assert_eq!(
            RoomBuf::from_words(&w).as_str(),
            "ab",
            "文字でないバイトで切る"
        );
        let secret = RoomBuf::from_name("secret-room").unwrap();
        assert!(!format!("{secret:?}").contains("secret"));
        assert!(!format!("{:?}", RoomInput::new(secret)).contains("secret"));
    }
}
