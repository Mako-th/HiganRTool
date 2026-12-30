//! `HiganRTool.ini`に読めない行があったことをメニューの下に知らせる文を作る。

use super::LineBuf;
use super::{
    T_INI_DEFAULT, T_INI_DEFAULT_MANY, T_INI_KEY_SEP, T_INI_LINE_A, T_INI_LINE_B, T_INI_MANY_A,
    T_INI_MANY_B, T_INI_PART, T_INI_SJIS, T_INI_UNREADABLE, T_INI_WHERE_A, T_INI_WHERE_B,
    T_INI_WHERE_C,
};
use crate::lang::Lang;

/// iniのカテゴリかキーの名前。小文字の英数字と`_`だけの`MAX`文字までの名前を持つ。それ以外の名前は空にして画面に出さない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Tag {
    buf: [u8; Tag::MAX],
    len: u8,
}

impl Tag {
    pub(super) const MAX: usize = 15;

    fn of(s: &str) -> Tag {
        let mut t = Tag {
            buf: [0; Tag::MAX],
            len: 0,
        };
        let ok = s.len() <= Tag::MAX
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if ok && let Some(dst) = t.buf.get_mut(..s.len()) {
            dst.copy_from_slice(s.as_bytes());
            t.len = s.len() as u8;
        }
        t
    }

    fn as_str(&self) -> &str {
        self.buf
            .get(..usize::from(self.len))
            .and_then(|b| core::str::from_utf8(b).ok())
            .unwrap_or("")
    }
}

/// `HiganRTool.ini`の読めない行を捨てて既定値で動かしていることの要約。行の番号と名前を出すのは最初の1か所だけ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IniNotice {
    /// 捨てた行の数。Shift_JISとして読み直したことは数えない。
    lines: u32,
    /// 最初に捨てた行の番号・カテゴリ・キー。`lines`が1のときだけ画面に出す。番号は1から数え、分からなければ0。
    line: u32,
    section: Tag,
    key: Tag,
    /// UTF-8でなかったのでShift_JISとして読み直したかどうか。
    sjis: bool,
}

impl IniNotice {
    /// 画面に出す行の番号の上限。5桁に収める。
    pub(super) const LINE_MAX: usize = 99_999;

    /// カテゴリとキーを合わせた文字数の上限。超えるときはキーを出さない。
    /// 2つとも15文字だと文がメニューの枠の幅を超えるため。配布するiniのカテゴリとキーは全部この上限に収まる。
    pub(super) const TAGS_MAX: usize = 23;

    /// 知らせることがなければ`None`。
    pub fn from_notes(notes: &[crate::ini_lenient::IniNote]) -> Option<IniNotice> {
        use crate::ini_lenient::NoteKind;
        let mut ignored = notes.iter().filter(|n| n.kind == NoteKind::Ignored);
        let first = ignored.next();
        let lines = u32::from(first.is_some()) + u32::try_from(ignored.count()).unwrap_or(u32::MAX);
        let sjis = notes.iter().any(|n| n.kind == NoteKind::Encoding);
        if lines == 0 && !sjis {
            return None;
        }
        let section = Tag::of(first.map_or("", |n| n.section.as_str()));
        let mut key = Tag::of(first.map_or("", |n| n.key.as_str()));
        if usize::from(section.len) + usize::from(key.len) > Self::TAGS_MAX {
            key = Tag::of("");
        }
        Some(IniNotice {
            lines,
            line: first.map_or(0, |n| {
                u32::try_from(n.line.min(Self::LINE_MAX)).unwrap_or(0)
            }),
            section,
            key,
            sjis,
        })
    }

    /// 知らせの文を`out`に書く（最大2行）。戻り値は行数。
    pub(super) fn lines(&self, lang: Lang, out: &mut [LineBuf]) -> usize {
        let [a, b, ..] = out else { return 0 };
        a.clear();
        match (self.lines, self.line) {
            (0, _) => {
                a.push_str(T_INI_SJIS.get(lang));
                return 1;
            }
            (1, 1..) => {
                a.push_str(T_INI_LINE_A.get(lang))
                    .push_u32(self.line)
                    .push_str(T_INI_LINE_B.get(lang));
                let (sec, key) = (self.section.as_str(), self.key.as_str());
                if !sec.is_empty() {
                    a.push_str(T_INI_WHERE_A.get(lang))
                        .push_str(sec)
                        .push_str(T_INI_WHERE_B.get(lang));
                    if !key.is_empty() {
                        a.push_str(T_INI_KEY_SEP.get(lang)).push_str(key);
                    }
                    a.push_str(T_INI_WHERE_C.get(lang));
                }
                a.push_str(T_INI_UNREADABLE.get(lang));
            }
            (1, _) => {
                a.push_str(T_INI_PART.get(lang));
            }
            (n, _) => {
                a.push_str(T_INI_MANY_A.get(lang))
                    .push_u32(n)
                    .push_str(T_INI_MANY_B.get(lang));
            }
        }
        b.clear().push_str(if self.lines == 1 {
            T_INI_DEFAULT.get(lang)
        } else {
            T_INI_DEFAULT_MANY.get(lang)
        });
        2
    }
}
