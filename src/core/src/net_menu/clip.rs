//! 文字の入力欄のコピー（Ctrl+C）と貼り付け（Ctrl+V）。
//! 1. メニューが依頼（`ClipAsk`）を`TickOut`で返す
//! 2. 呼び手が別のスレッドでクリップボードを読み書きする。待たされることがあるのでゲームのスレッドではしない
//! 3. 呼び手が結果（`ClipDone`）を依頼の番号つきで`clip_done`へ渡す。待っている番号と違う結果は捨てる
//!
//! 欄とクリップボードの中身は本ログに書かない。そのため`ClipText`の`Debug`は中身を出さない。
//! ゲームのスレッドで走るので確保しない。

use super::note::LineBuf;
use super::texts::*;
use super::{Menu, State, TickOut};
use crate::lan_addr::{ADDR_MAX, AddrBuf, AddrInput};
use crate::lang::{Lang, Tx};
use crate::player_name::{NameBuf, NameInput, PLAYER_NAME_MAX};
use crate::room::ROOM_NAME_MAX;
use crate::room_input::{Edit, ROOM_BUF_WORDS, RoomBuf, RoomInput};
use crate::text_field::Trimmed;

/// 結果を待つtick数の上限（約5秒）。コピー元のアプリが固まっていると読み取りが終わらないことがある。
pub(super) const WAIT_TICKS: u32 = 300;
/// 同じキーがこのtick数より短い間隔で続いたら自動繰り返しとみなして依頼しない。
/// 自動繰り返しの最初の1回は間隔が長いので押したままにするともう1回依頼することがある。結果は変わらない。
pub(super) const REPEAT_TICKS: u32 = 10;

/// 入力欄の種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipField {
    Room,
    Name,
    Addr,
}

impl ClipField {
    fn max(self) -> usize {
        match self {
            ClipField::Room => ROOM_NAME_MAX,
            ClipField::Name => PLAYER_NAME_MAX,
            ClipField::Addr => ADDR_MAX,
        }
    }

    /// クリップボードの文字から欄に入る分を選ぶ。
    pub fn pasted(self, text: &str) -> ClipDone {
        let got = match self {
            ClipField::Room => RoomBuf::from_pasted(text).map(|(b, t)| (ClipText::Room(b), t)),
            ClipField::Name => NameBuf::from_pasted(text).map(|(b, t)| (ClipText::Name(b), t)),
            ClipField::Addr => AddrBuf::from_pasted(text).map(|(b, t)| (ClipText::Addr(b), t)),
        };
        got.map_or(ClipDone::Nothing, |(b, t)| ClipDone::Pasted(b, t))
    }
}

/// 欄の中身。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ClipText {
    Room(RoomBuf),
    Name(NameBuf),
    Addr(AddrBuf),
}

impl ClipText {
    pub fn as_str(&self) -> &str {
        match self {
            ClipText::Room(b) => b.as_str(),
            ClipText::Name(b) => b.as_str(),
            ClipText::Addr(b) => b.as_str(),
        }
    }
}

impl core::fmt::Debug for ClipText {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("ClipText(<中身は記録しない>)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipJob {
    /// 中身の全部をクリップボードへコピーする。
    Copy(ClipText),
    /// クリップボードを読んでこの欄に入る分を選ぶ（`ClipField::pasted`）。
    Paste(ClipField),
}

impl ClipJob {
    /// 依頼を実行できなかったときの結果。
    pub fn failed(self) -> ClipDone {
        match self {
            ClipJob::Copy(_) => ClipDone::CopyFailed,
            ClipJob::Paste(_) => ClipDone::ReadFailed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipAsk {
    pub id: u32,
    pub job: ClipJob,
}

/// 依頼の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipDone {
    Copied,
    CopyFailed,
    ReadFailed,
    /// 貼り付けられる文字がない。
    Nothing,
    Pasted(ClipText, Trimmed),
}

/// 欄の中身のワード数。いちばん長いルーム名の欄に合わせる。
const TEXT_WORDS: usize = ROOM_BUF_WORDS;
const _: () = assert!(PLAYER_NAME_MAX <= ROOM_NAME_MAX && ADDR_MAX <= ROOM_NAME_MAX);

/// `to_words`の長さ。
/// [0] = 種類（bit0〜7）と、貼り付けで削ったもの（bit8 = 長すぎた分、bit9 = 使えない文字）
/// [1]〜 = 欄の中身
pub const CLIP_WORDS: usize = 1 + TEXT_WORDS;

const W_LONG: u32 = 1 << 8;
const W_UNUSABLE: u32 = 1 << 9;

impl ClipDone {
    /// 別のスレッドからアトミック変数で渡せるようにワードに詰める。
    pub fn to_words(self) -> [u32; CLIP_WORDS] {
        let (head, text) = match self {
            ClipDone::Copied => (1, [0; TEXT_WORDS]),
            ClipDone::CopyFailed => (2, [0; TEXT_WORDS]),
            ClipDone::ReadFailed => (3, [0; TEXT_WORDS]),
            ClipDone::Nothing => (4, [0; TEXT_WORDS]),
            ClipDone::Pasted(text, t) => {
                let (kind, words) = match text {
                    ClipText::Room(b) => (5, b.pack()),
                    ClipText::Name(b) => (6, b.pack()),
                    ClipText::Addr(b) => (7, b.pack()),
                };
                let long = if t.long { W_LONG } else { 0 };
                let unusable = if t.unusable { W_UNUSABLE } else { 0 };
                (kind | long | unusable, words)
            }
        };
        let mut w = [0; CLIP_WORDS];
        w[0] = head;
        w[1..].copy_from_slice(&text);
        w
    }

    /// `to_words`の逆。知らない種類なら`None`。
    pub fn from_words(w: &[u32; CLIP_WORDS]) -> Option<ClipDone> {
        let mut text = [0; TEXT_WORDS];
        text.copy_from_slice(&w[1..]);
        let text = match w[0] & 0xFF {
            1 => return Some(ClipDone::Copied),
            2 => return Some(ClipDone::CopyFailed),
            3 => return Some(ClipDone::ReadFailed),
            4 => return Some(ClipDone::Nothing),
            5 => ClipText::Room(RoomBuf::unpack(&text)),
            6 => ClipText::Name(NameBuf::unpack(&text)),
            7 => ClipText::Addr(AddrBuf::unpack(&text)),
            _ => return None,
        };
        let trimmed = Trimmed {
            long: w[0] & W_LONG != 0,
            unusable: w[0] & W_UNUSABLE != 0,
        };
        Some(ClipDone::Pasted(text, trimmed))
    }
}

/// 入力の画面に出す1行の知らせ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EditNotice {
    /// 打った文字が使えないので捨てた。
    Typed,
    PastedLong,
    PastedUnusable,
    PastedBoth,
    PasteNothing,
    ReadFailed,
    CopyFailed,
}

impl EditNotice {
    #[cfg(test)]
    pub(super) const ALL: [EditNotice; 7] = [
        EditNotice::Typed,
        EditNotice::PastedLong,
        EditNotice::PastedUnusable,
        EditNotice::PastedBoth,
        EditNotice::PasteNothing,
        EditNotice::ReadFailed,
        EditNotice::CopyFailed,
    ];

    fn of_trimmed(t: Trimmed) -> Option<EditNotice> {
        match (t.long, t.unusable) {
            (true, true) => Some(EditNotice::PastedBoth),
            (true, false) => Some(EditNotice::PastedLong),
            (false, true) => Some(EditNotice::PastedUnusable),
            (false, false) => None,
        }
    }

    /// 知らせの文を`line`へ足す。`typed`は使えない文字を打ったときの文（欄ごとに違う）。
    pub(super) fn push_to(self, line: &mut LineBuf, lang: Lang, field: ClipField, typed: Tx) {
        let (text, limited) = match self {
            EditNotice::Typed => (typed, None),
            EditNotice::PastedUnusable => (T_PASTE_UNUSABLE, None),
            EditNotice::PasteNothing => (T_PASTE_NOTHING, None),
            EditNotice::ReadFailed => (T_UNREADABLE, None),
            EditNotice::CopyFailed => (T_CLIP_WRITE, None),
            EditNotice::PastedLong => (T_PASTE_LONG_OPEN, Some(T_PASTE_LONG_CLOSE)),
            EditNotice::PastedBoth => (T_PASTE_BOTH_OPEN, Some(T_PASTE_BOTH_CLOSE)),
        };
        line.push_str(text.get(lang));
        if let Some(close) = limited {
            line.push_u32(field.max() as u32).push_str(close.get(lang));
        }
    }
}

/// 結果を待っている依頼。
#[derive(Debug, Clone, Copy)]
pub(super) struct ClipWait {
    ask: ClipAsk,
    /// 失敗とみなすまでの残りのtick数。
    left: u32,
}

impl Menu {
    /// 結果を待っている依頼の番号。`None`なら呼び手は結果を読まなくてよい。
    pub fn clip_waiting(&self) -> Option<u32> {
        if self.state != State::RoomName {
            return None;
        }
        self.clip_wait.map(|w| w.ask.id)
    }

    /// 依頼の結果を渡す。番号が待っているものと違えば捨てる。欄を閉じた後や別の欄を開いた後に届いた結果を入れないため。
    pub fn clip_done(&mut self, id: u32, done: ClipDone) {
        if self.clip_waiting() != Some(id) {
            return;
        }
        self.clip_wait = None;
        self.edit_notice = match done {
            ClipDone::Copied => return,
            ClipDone::CopyFailed => Some(EditNotice::CopyFailed),
            ClipDone::ReadFailed => Some(EditNotice::ReadFailed),
            ClipDone::Nothing => Some(EditNotice::PasteNothing),
            ClipDone::Pasted(text, trimmed) => {
                match text {
                    ClipText::Room(b) => self.edit = RoomInput::new(b),
                    ClipText::Name(b) => self.name_edit = NameInput::new(b),
                    ClipText::Addr(b) => self.addr_edit = AddrInput::new(b),
                }
                self.clear_edit_errors();
                EditNotice::of_trimmed(trimmed)
            }
        };
    }

    pub(super) fn paste_pending(&self) -> bool {
        self.clip_wait
            .is_some_and(|w| matches!(w.ask.job, ClipJob::Paste(_)))
    }

    /// 入力の画面の間は毎tick呼ぶ。上限まで待っても結果が来なければ失敗にする。
    pub(super) fn clip_tick(&mut self) {
        self.clip_key = match self.clip_key {
            Some((k, n)) if n > 1 => Some((k, n - 1)),
            _ => None,
        };
        if let Some(w) = &mut self.clip_wait {
            w.left = w.left.saturating_sub(1);
            if w.left == 0 {
                let ask = w.ask;
                self.clip_done(ask.id, ask.job.failed());
            }
        }
    }

    /// `key`（`Edit::Copy`か`Edit::Paste`）の依頼を`out`に載せる。
    /// 前の結果を待っている間は依頼しない。コピーが終わる前に貼り付けるとクリップボードの古い中身を読むことがある。
    pub(super) fn ask_clip(&mut self, key: Edit, out: &mut TickOut) {
        let last = self.clip_key.replace((key, REPEAT_TICKS));
        if last.is_some_and(|(k, _)| k == key) || self.clip_wait.is_some() {
            return;
        }
        let field = self.edit_for.field();
        let job = if key == Edit::Paste {
            ClipJob::Paste(field)
        } else {
            self.edit_notice = None;
            let text = match field {
                ClipField::Room => ClipText::Room(*self.edit.text()),
                ClipField::Name => ClipText::Name(*self.name_edit.text()),
                ClipField::Addr => ClipText::Addr(*self.addr_edit.text()),
            };
            // 空の欄をコピーしてクリップボードを空にしない。
            if text.as_str().is_empty() {
                return;
            }
            ClipJob::Copy(text)
        };
        self.clip_id = self.clip_id.wrapping_add(1);
        let ask = ClipAsk {
            id: self.clip_id,
            job,
        };
        self.clip_wait = Some(ClipWait {
            ask,
            left: WAIT_TICKS,
        });
        out.clip = Some(ask);
    }
}
