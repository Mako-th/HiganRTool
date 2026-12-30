//! `net_menu`の検査で共通に使う定数と補助。検査の本体は`tests/`の下。

use super::ini_notice::Tag;
use super::note::{EVENTS, W_LAN, W_LAN_TOOLS, push_name, push_units};
use super::status::{
    event_lines, fail_block, found_line, push_span, room_band_cells, spectate_band_cells,
};
use super::*;
use crate::code::DEFAULT_TTL_SECS;
use crate::handshake::FailReason;
use crate::link::Restarts;
use crate::lobby::LobbyRow;
use crate::nat::FailKind;
use crate::overlay::{AtlasSpec, ui_glyphs};
use crate::spectate_room::{JOINER_GIVE_UP_MS, JoinerFailure, JoinerPhase};
use crate::ui_layout::ALIGN_RIGHT;
use crate::update_notice::Version;
use crate::vpn_net::VpnTool;
use crate::watch_list::ListStatus;
use crate::wire::PROTO_VER;

const Z: u16 = 0x0001;
const X: u16 = 0x0002;
const ESC: u16 = 0x0008;
const UP: u16 = 0x0010;
const DOWN: u16 = 0x0020;
const LEFT: u16 = 0x0040;
const RIGHT: u16 = 0x0080;

fn ini() -> Shape {
    Shape {
        mode: Mode::Rollback,
        delay: 1,
    }
}

fn input(word: u16, note: Note, conn: Conn) -> TickIn {
    TickIn {
        word,
        note,
        conn,
        text: TextIn::NONE,
    }
}

fn quiet() -> Note {
    Note::default()
}

/// 設定の「ラベル　値」の行のラベルの部分。値の始まりはいちばん長い「プレイヤー名」にそろう。
fn lab(label: Tx, lang: Lang) -> String {
    let mut l = LineBuf::new();
    push_label(&mut l, lang, label, cells_of(T_NAME.get(lang)));
    l.as_str().to_string()
}

/// 「プレイヤー名」の行がないときの`lab`。いちばん長いのは「同期方式」になる。
fn lab8(label: Tx, lang: Lang) -> String {
    let mut l = LineBuf::new();
    push_label(&mut l, lang, label, cells_of(T_FORMAT.get(lang)));
    l.as_str().to_string()
}

struct Driver {
    m: Menu,
    note: Note,
    conn: Conn,
    cmds: Vec<Cmd>,
}

impl Driver {
    fn new() -> Driver {
        let mut m = Menu::new(ini());
        m.open(0);
        Driver {
            m,
            note: quiet(),
            conn: Conn::Waiting,
            cmds: Vec::new(),
        }
    }

    fn tap(&mut self, key: u16) -> TickOut {
        let down = self.m.tick(&input(key, self.note, self.conn));
        self.cmds.extend(down.cmd);
        let up = self.m.tick(&input(0, self.note, self.conn));
        self.cmds.extend(up.cmd);
        down
    }

    fn rows(&self) -> MenuRows {
        let mut r = MenuRows::new();
        self.m.render(self.conn, &self.note, 1_000_000, &mut r);
        r
    }

    fn text(&self) -> Vec<String> {
        let r = self.rows();
        r.lines[..r.len]
            .iter()
            .map(|l| l.as_str().to_string())
            .collect()
    }
}

fn made_note() -> Note {
    let (head, tail) = Note::edges_of("AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_AbCdEfGhIjKlMnOpQrSt");
    Note {
        seq: 1,
        event: Event::Made,
        state: CodeState::Offered,
        code_len: 58,
        head,
        tail,
        since: 1_000_000 - 42,
        ..Note::default()
    }
}

/// ゲームの文字（ascii.anm）を使うときの文字の表。英数字と空白は`GAME_ADVANCE`（9画素）ずつ進む。`extra`は表に足す文字。
/// 文字の絵の大きさは文字送りに影響しないので絵は仮の8×12の一色にした。
fn game_font_spec(extra: &str) -> AtlasSpec {
    use crate::overlay::{GAME_ADVANCE, GameGlyphSrc, apply_game_font, texels};
    let mut glyphs = ui_glyphs();
    glyphs.extend(extra.chars());
    glyphs.sort_unstable();
    glyphs.dedup();
    let base = AtlasSpec::fit_game(7, 14, &glyphs).unwrap();
    let t = texels(&base, &vec![0u8; base.texel_count()]).unwrap();
    let px = vec![0xFFFF_FFFFu32; 8 * 12];
    let srcs: Vec<GameGlyphSrc> = (0x21u8..=0x7E)
        .filter(|&b| b != b'`')
        .map(|b| GameGlyphSrc {
            c: b as char,
            w: 8,
            h: 12,
            pixels: &px,
            quad_w: 8,
            quad_h: 12,
        })
        .collect();
    apply_game_font(&base, &t, &srcs, GAME_ADVANCE).unwrap().0
}

fn ini_note(line: usize, section: &str, key: &str) -> crate::ini_lenient::IniNote {
    crate::ini_lenient::IniNote::ignored(line, section, key, "理由".to_string())
}

/// 1か所の注意でいちばん長くなるもの。行の番号が5桁で、カテゴリとキーが合わせて上限の長さ。
fn worst_ini_notice() -> Option<IniNotice> {
    let sec = "a".repeat(IniNotice::TAGS_MAX - Tag::MAX);
    let key = "a".repeat(Tag::MAX);
    IniNotice::from_notes(&[ini_note(IniNotice::LINE_MAX, &sec, &key)])
}

fn connected() -> Conn {
    Conn::Connected {
        seat: Seat::P2,
        host: false,
        shape: Some((Mode::Rollback, 1)),
        watch_off: false,
    }
}

fn texts_of(m: &Menu, note: &Note) -> Vec<String> {
    let mut r = MenuRows::new();
    m.render(Conn::Waiting, note, 1_000_000, &mut r);
    r.lines[..r.len]
        .iter()
        .map(|l| l.as_str().to_string())
        .collect()
}

/// 項目がいちばん多いメニュー。何も待っていないときで、プレイヤー名・サイド・ルーム名（空）が全部ある。
fn full_menu_driver() -> Driver {
    let mut d = Driver::new();
    d.m = Menu::new(ini())
        .with_room(RoomItem::On(RoomBuf::new()))
        .with_player_name(NameBuf::lossy("Alice"))
        .with_seat(SeatWish::P1);
    d.m.open(0);
    d
}

/// `CodeState`の全部（番号0〜12）。
const ALL_STATES: [CodeState; 13] = [
    CodeState::Idle,
    CodeState::Offered,
    CodeState::Replied,
    CodeState::Linking,
    CodeState::RoomJoining,
    CodeState::RoomWaiting,
    CodeState::RoomLinking,
    CodeState::SpectateJoining,
    CodeState::SpectateWaiting,
    CodeState::SpectateLinking,
    CodeState::SpectateIdle,
    CodeState::LanWaiting,
    CodeState::LanLinking,
];

fn spectate_note(state: CodeState, event: Event) -> Note {
    Note {
        seq: 1,
        event,
        state,
        room: sanitize_room("abc", |_| true),
        name: sanitize_name(b"peer", |_| true),
        since: 1_000_000 - 552,
        ..Note::default()
    }
}

fn items_of(m: &Menu, conn: Conn, state: CodeState) -> Vec<Item> {
    let (v, n) = m.items(conn, state);
    v[..n].to_vec()
}

fn text_of(s: &str) -> TextIn {
    let mut t = TextIn::NONE;
    for (d, u) in t.units.iter_mut().zip(s.encode_utf16()) {
        *d = u;
        t.len += 1;
    }
    t
}

const ENTER: &str = "\r";

impl Driver {
    fn tick_text(&mut self, word: u16, typed: &str) -> TickOut {
        let out = self.m.tick(&TickIn {
            text: text_of(typed),
            ..input(word, self.note, self.conn)
        });
        self.cmds.extend(out.cmd);
        out
    }

    fn idle(&mut self, n: u32) {
        for _ in 0..n {
            self.tick_text(0, "");
        }
    }

    /// 対戦の「ルームマッチ」を決定してルーム名の入力を開く。ルーム名が決まっていると入力を開かずに始まるので空にしておく。
    fn open_room_input() -> Driver {
        let mut d = Driver::new();
        d.m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
        d.m.open(0);
        d.cursor_to(Item::Room);
        d.tap(Z);
        assert!(d.m.wants_text(), "入力が開かない");
        assert_eq!(d.m.edit_for, EditFor::Wait);
        d
    }

    /// 項目へカーソルを動かす。「設定」の画面の項目なら先に「設定」を開く。
    fn cursor_to(&mut self, item: Item) {
        let in_settings = matches!(
            item,
            Item::Name | Item::Seat | Item::Format | Item::Delay | Item::Lang
        );
        if in_settings && !matches!(self.m.state, State::Settings | State::RoomName) {
            self.cursor_to(Item::Settings);
            self.tap(Z);
            assert_eq!(self.m.state, State::Settings, "設定の画面が開かない");
        }
        for _ in 0..ITEMS_MAX {
            let (v, n) = self.m.items(self.conn, self.note.state);
            if v[..n].get(self.m.settled_cursor(&(v, n))) == Some(&item) {
                return;
            }
            self.tap(DOWN);
        }
        panic!("{item:?} へ動けない");
    }

    fn open_room_set_input(initial: &str) -> Driver {
        let mut d = Driver::new();
        d.m = Menu::new(ini()).with_room(RoomItem::On(
            RoomBuf::from_name(initial).unwrap_or_default(),
        ));
        d.m.open(0);
        d.cursor_to(Item::RoomName);
        d.tap(Z);
        assert!(d.m.wants_text(), "ルーム名の入力が開かない");
        assert_eq!(d.m.edit_for, EditFor::RoomSet);
        d
    }

    fn input_line(&self) -> String {
        self.text()[2].clone()
    }
}

fn room_note(state: CodeState, event: Event) -> Note {
    Note {
        seq: 1,
        event,
        state,
        room: sanitize_room("abc", |_| true),
        since: 1_000_000 - 552,
        ..Note::default()
    }
}

fn corner(note: &Note) -> (usize, [String; 2], [RowStyle; 2]) {
    corner_in(Lang::Ja, note)
}

fn corner_in(lang: Lang, note: &Note) -> (usize, [String; 2], [RowStyle; 2]) {
    let mut out = [LineBuf::new(); 2];
    let mut st = [RowStyle::Normal; 2];
    let n = corner_lines(
        Conn::Waiting,
        note,
        1_000_000,
        None,
        lang,
        &mut out,
        &mut st,
    );
    (
        n,
        [out[0].as_str().to_string(), out[1].as_str().to_string()],
        st,
    )
}

/// 「プレイヤー名」の項目があるメニュー（ルームサーバーなし）。`now`は今の名前。
fn name_driver(now: &str) -> Driver {
    let mut d = Driver::new();
    d.m = Menu::new(ini()).with_player_name(NameBuf::lossy(now));
    d.m.open(0);
    d
}

fn open_name_input(now: &str) -> Driver {
    let mut d = name_driver(now);
    d.cursor_to(Item::Name);
    d.tap(Z);
    assert!(d.m.wants_text(), "名前の入力が開かない");
    d
}

fn event_strings(lang: Lang, note: &Note) -> Vec<String> {
    let mut out = [LineBuf::new(); STATUS_ROWS];
    let mut warn = [false; STATUS_ROWS];
    let n = event_lines(note, lang, &mut out, &mut warn);
    out[..n].iter().map(|l| l.as_str().to_string()).collect()
}

fn abc() -> RoomBuf {
    RoomBuf::from_name("abc").unwrap()
}

mod clip;
mod hud;
mod ini_notice;
mod input;
mod lan;
mod lists;
mod menu;
mod note;
mod room;
mod spectate;
mod stall;
mod status;
mod texts;
