//! メニューの文字の入力欄に共通の処理。確保しない。
//! 欄ごとの違いは型の引数で渡す。`N`は長さの上限、`K`は欄の種類（使える文字など）。
//! 決定したときの検証・前後の空白の扱い・`Debug`の出し方は欄ごとのファイル（`room_input` / `player_name` / `lan_addr`）にある。画面の文言はメニューが持つ。

use crate::room_input::{Edit, TextKey, classify_by, fold_unit};

/// 欄の種類。欄ごとに覚えておく状態があればこの型に持たせる（名前の欄なら文字を`?`に直したかどうか）。
pub trait FieldKind: Copy + Eq {
    /// 空の欄の状態。
    const EMPTY: Self;
    /// 欄に使える文字かどうか。1文字を1バイトで持つのでASCIIに限る。
    fn accepts(c: char) -> bool;
}

/// 貼り付けた文字のうち欄に入らなかったものがあるかどうか。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Trimmed {
    /// 長さの上限を超えて入らなかった文字があるかどうか。使えない文字は除いて数える。
    pub long: bool,
    /// 欄に使えない文字があるかどうか。
    pub unusable: bool,
}

/// 入力中の文字列。文字を消した位置は0に戻すので中身が同じなら`==`で等しくなる。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TextBuf<K, const N: usize> {
    buf: [u8; N],
    len: usize,
    pub(crate) kind: K,
}

impl<K: FieldKind, const N: usize> Default for TextBuf<K, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: FieldKind, const N: usize> TextBuf<K, N> {
    pub const fn new() -> Self {
        TextBuf {
            buf: [0; N],
            len: 0,
            kind: K::EMPTY,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_str(&self) -> &str {
        // 書き込むのは使える文字（ASCII）だけなので常に正しいUTF-8。
        core::str::from_utf8(self.buf.get(..self.len).unwrap_or(&[])).unwrap_or("")
    }

    /// 1文字足す。戻り値: 足したかどうか。使えない文字のときと長さが上限のときは足さない。
    pub fn push(&mut self, c: char) -> bool {
        if !K::accepts(c) {
            return false;
        }
        match self.buf.get_mut(self.len) {
            Some(slot) => {
                *slot = c as u8;
                self.len += 1;
                true
            }
            None => false,
        }
    }

    pub fn pop(&mut self) -> bool {
        if self.len == 0 {
            return false;
        }
        self.len -= 1;
        if let Some(slot) = self.buf.get_mut(self.len) {
            *slot = 0;
        }
        true
    }

    /// クリップボードの文字`text`から欄に入る分を作る。使える文字がないか、空白だけなら`None`。
    /// 使うのは前後の空白・改行・BOMを除いた最初の1行だけ。全角の英数字と記号は打ったときと同じく半角に直す（`fold_unit`）。
    pub fn from_pasted(text: &str) -> Option<(Self, Trimmed)> {
        let edge = |c: char| c.is_whitespace() || c == '\u{FEFF}';
        let line = text
            .trim_matches(edge)
            .split(['\r', '\n'])
            .next()
            .unwrap_or("")
            .trim_end_matches(edge);
        let mut b = Self::new();
        let mut trimmed = Trimmed::default();
        for c in line.chars() {
            match u16::try_from(c).ok().and_then(fold_unit) {
                Some(c) if K::accepts(c) => trimmed.long |= !b.push(c),
                _ => trimmed.unusable = true,
            }
        }
        (!b.as_str().trim().is_empty()).then_some((b, trimmed))
    }

    /// アトミック変数で受け渡すためにワードの配列に詰める。文字を4バイトずつ入れ、最後のワードに長さを入れる。
    /// `W`は`N / 4`の切り上げに1を足した数以上にする。
    pub(crate) fn pack<const W: usize>(&self) -> [u32; W] {
        let mut w = [0u32; W];
        for (d, chunk) in w.iter_mut().zip(self.buf.chunks(4)) {
            let mut b = [0u8; 4];
            for (x, s) in b.iter_mut().zip(chunk) {
                *x = *s;
            }
            *d = u32::from_le_bytes(b);
        }
        w[W - 1] = self.len as u32;
        w
    }

    /// `pack`の逆。ワードが壊れていてもパニックせず使えない文字の手前で切る。
    pub(crate) fn unpack<const W: usize>(w: &[u32; W]) -> Self {
        let len = (w[W - 1] as usize).min(N);
        let mut bytes = [0u8; N];
        for (chunk, word) in bytes.chunks_mut(4).zip(w) {
            for (d, s) in chunk.iter_mut().zip(word.to_le_bytes()) {
                *d = s;
            }
        }
        let mut b = Self::new();
        for &x in bytes.iter().take(len) {
            if !b.push(char::from(x)) {
                break;
            }
        }
        b
    }
}

/// 入力欄。ウィンドウから来た文字を受けて中身を編集する。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TextInput<B> {
    buf: B,
}

impl<K: FieldKind, const N: usize> TextInput<TextBuf<K, N>> {
    pub fn new(initial: TextBuf<K, N>) -> Self {
        TextInput { buf: initial }
    }

    pub fn text(&self) -> &TextBuf<K, N> {
        &self.buf
    }

    pub fn feed(&mut self, unit: u16) -> Edit {
        let changed = match classify_by(unit, K::accepts) {
            TextKey::Char(c) => self.buf.push(c),
            TextKey::Backspace => self.buf.pop(),
            TextKey::Enter => return Edit::Enter,
            TextKey::Rejected => return Edit::Rejected,
            TextKey::Copy => return Edit::Copy,
            TextKey::Paste => return Edit::Paste,
            TextKey::Ignore => false,
        };
        if changed {
            Edit::Changed
        } else {
            Edit::Nothing
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Trimmed;
    use crate::lan_addr::AddrBuf;
    use crate::player_name::NameBuf;
    use crate::room_input::RoomBuf;

    #[test]
    fn a_deleted_character_leaves_no_trace_in_the_value() {
        let mut typed = RoomBuf::new();
        assert!(typed.push('a') && typed.push('b') && typed.pop());
        let mut clean = RoomBuf::new();
        assert!(clean.push('a'));
        assert_eq!(typed, clean);
        assert_eq!(typed.to_words(), clean.to_words());
    }

    const CLEAN: Trimmed = Trimmed {
        long: false,
        unusable: false,
    };
    const LONG: Trimmed = Trimmed {
        long: true,
        ..CLEAN
    };
    const UNUSABLE: Trimmed = Trimmed {
        unusable: true,
        ..CLEAN
    };
    const BOTH: Trimmed = Trimmed {
        long: true,
        unusable: true,
    };

    #[test]
    fn a_paste_takes_the_first_line_folds_it_and_skips_what_the_field_refuses() {
        let a32 = "a".repeat(32);
        let a33 = "a".repeat(33);
        let mixed = format!("{}あ/{}", "a".repeat(16), "a".repeat(16));
        let emoji = format!("{a32}😀");
        for (text, want) in [
            ("abc", Some(("abc", CLEAN))),
            ("  a b \t", Some(("a b", CLEAN))),
            ("\u{FEFF}\u{3000}abc\u{3000}\r\n", Some(("abc", CLEAN))),
            ("\r\n\n abc", Some(("abc", CLEAN))),
            // 2行目から後ろは削ったことに数えない。
            ("abc \u{3000}\r\nあ", Some(("abc", CLEAN))),
            ("abc\rdef", Some(("abc", CLEAN))),
            ("Ａｂ＿９", Some(("Ab_9", CLEAN))),
            ("a\tb", Some(("ab", UNUSABLE))),
            ("a\u{3000}b", Some(("ab", UNUSABLE))),
            ("a😀b／；", Some(("ab", UNUSABLE))),
            (&a32, Some((&a32, CLEAN))),
            (&a33, Some((&a32, LONG))),
            (&mixed, Some((&a32, UNUSABLE))),
            (&emoji, Some((&a32, UNUSABLE))),
            (&format!("{mixed}b"), Some((&a32, BOTH))),
            ("", None),
            (" \r\n\u{FEFF}", None),
            ("部屋😀/", None),
            ("部屋 名", None),
        ] {
            let room = RoomBuf::from_pasted(text);
            assert_eq!(
                room.as_ref().map(|(b, t)| (b.as_str(), *t)),
                want,
                "{text:?}"
            );
            let name = NameBuf::from_pasted(text);
            assert_eq!(
                name.as_ref().map(|(b, t)| (b.as_str(), *t)),
                want,
                "{text:?}"
            );
        }
        for (text, want) in [
            ("１９２．１６８．０．２：１", Some(("192.168.0.2:1", CLEAN))),
            ("host 10.0.0.5", Some(("10.0.0.5", UNUSABLE))),
            (
                "255.255.255.255:65535",
                Some(("255.255.255.255:65535", CLEAN)),
            ),
            (
                "255.255.255.255:655351",
                Some(("255.255.255.255:65535", LONG)),
            ),
            ("abc", None),
        ] {
            let addr = AddrBuf::from_pasted(text);
            assert_eq!(
                addr.as_ref().map(|(b, t)| (b.as_str(), *t)),
                want,
                "{text:?}"
            );
        }
    }
}
