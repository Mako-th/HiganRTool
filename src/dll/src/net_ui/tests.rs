//! `NetUi`の検査（偽のゲームを使う）。

use super::board::{TL_X, TL_Y};
use super::*;
use core::sync::atomic::{AtomicU32, Ordering};
use higanr_core::lobby::{LobbyRoom, LobbyRow};
use higanr_core::lockstep::Role;
use higanr_core::match_gate::NoMatch;
use higanr_core::menu_model::DECIDE_BITS;
use higanr_core::net_menu::{
    CodeState, Event, T_AGAIN, T_SPECTATE_CODE_COPIED, T_SPECTATE_CODE_COPY_FAILED,
    T_SPECTATE_CODE_HINT, T_SPECTATE_CODE_HOST_ONLY, T_SPECTATE_CODE_PEER_OFF, T_SPECTATE_PEER_OFF,
};
use higanr_core::overlay::{AtlasSpec, MAX_TEXT_UTF8, Vertex};
use higanr_core::overlay::{blit_quads, ui_glyphs};
use higanr_core::selection::Agreed;
use higanr_core::ui_layout::{self as lay, HUD_BAND_H, HUD_Y};
use higanr_core::wire::{Mode, Select};

use crate::net_select::MenuView;
use crate::netplay::BadValue;

struct Fake {
    scenes: (u32, u32),
    view: Option<MenuView>,
    words: std::collections::VecDeque<u16>,
    im2: InputState,
    feeds: Vec<[u16; 3]>,
    cur_feed: [Option<u16>; 3],
    local_reads: u32,
    stashed: Option<u16>,
    stash_calls: u32,
    /// 2Pの機器の入力ワード（素のpollの[1]。`menu_words`の2本目）。3本目の[2]（合成）は1Pのワードとこれのビット和。
    dev1: u16,
    /// ウィンドウに届いた文字。`Game::typed`が古い順に渡す。
    /// 本物はゲートが閉じている間は貯めない。偽物は貯めておいてゲートが開いている間だけ渡す。
    typed: std::collections::VecDeque<u16>,
    gate_calls: Vec<bool>,
    gate_ok: bool,
    gate_open: bool,
    /// ゲートが閉じている間に`typed`が呼ばれた回数。閉じている間は呼ばない約束なので0のはず。
    typed_while_closed: u32,
    /// 観戦者のEscの読み取り（`peek_local_input`）が返すワード。`local_input`が使う`words`は減らない。
    esc_word: u16,
    /// 本物のキーの状態（`Game::digit_keys`）の代わり。`None`は読んではいけない間。
    keys: Option<u16>,
    /// `digit_keys`を呼ばれた回数。
    keys_reads: u32,
    /// 台本の実行かどうか（`Game::scripted_run`）。
    scripted: bool,
    /// 台本の`copy=1`が残っているかどうか（`Game::copy_script`）。1回読むとfalseに戻る。
    copy_script_next: bool,
    /// マッチ終了時のメニューが出ているかどうか（`Game::end_view`）。
    end_menu: bool,
    /// `end_view`を読まれた回数。
    end_reads: u32,
    /// `reset_select_kind`を呼ばれた回数。
    kind_resets: u32,
}

impl Fake {
    fn on_screen(screen: u32, cursor: u32) -> Fake {
        Fake {
            scenes: (SCENE_MENU, 0),
            view: Some(MenuView {
                screen,
                sub: 1,
                trans: 0,
                cursor,
                ..MenuView::default()
            }),
            words: Default::default(),
            im2: InputState::new(),
            feeds: Vec::new(),
            cur_feed: [None; 3],
            local_reads: 0,
            stashed: None,
            stash_calls: 0,
            dev1: 0,
            typed: Default::default(),
            gate_calls: Vec::new(),
            gate_ok: true,
            gate_open: false,
            typed_while_closed: 0,
            esc_word: 0,
            keys: None,
            keys_reads: 0,
            scripted: false,
            copy_script_next: false,
            end_menu: false,
            end_reads: 0,
            kind_resets: 0,
        }
    }

    fn on_match_screen(cursor: u32) -> Fake {
        Fake::on_screen(6, cursor)
    }

    /// ワード`w`を押して1 tick進める。
    /// ゲームへ`feed`したワードでInputManager[2]の模型も進める。次のtickで「押した瞬間」かどうかを前のfeedと比べて判定できるようにするため。
    fn step(&mut self, ui: &mut NetUi, f: &UiFacts, w: u16) -> UiOut {
        self.words.push_back(w);
        self.cur_feed = [None; 3];
        let a = ui.tick(self, f);
        self.words.clear();
        if let [Some(a0), Some(a1), Some(a2)] = self.cur_feed {
            self.feeds.push([a0, a1, a2]);
            self.im2.feed(a2);
        }
        a
    }

    fn last_feed(&self) -> Option<[u16; 3]> {
        self.feeds.last().copied()
    }

    fn step_net<N: Net>(
        &mut self,
        ui: &mut NetUi,
        np: &mut NetPlay,
        net: &mut N,
        w: u16,
    ) -> (Action, UiOut) {
        self.words.push_back(w);
        self.cur_feed = [None; 3];
        let r = net_input(Some(ui), self, np, net, 1_000_000);
        self.words.clear();
        if let [Some(a0), Some(a1), Some(a2)] = self.cur_feed {
            self.feeds.push([a0, a1, a2]);
            self.im2.feed(a2);
        }
        r
    }
}

impl Game for Fake {
    fn scenes(&mut self) -> (u32, u32) {
        self.scenes
    }
    fn local_input(&mut self, _seat: Seat) -> u16 {
        self.local_reads += 1;
        self.words.pop_front().unwrap_or(0)
    }
    fn menu_words(&mut self, seat: Seat) -> [u16; 3] {
        let w = self.local_input(seat);
        [w, self.dev1, w | self.dev1]
    }
    fn peek_local_input(&mut self) -> u16 {
        self.esc_word
    }
    fn digit_keys(&mut self) -> Option<u16> {
        self.keys_reads += 1;
        self.keys
    }
    fn scripted_run(&self) -> bool {
        self.scripted
    }
    fn copy_script(&mut self) -> bool {
        std::mem::take(&mut self.copy_script_next)
    }
    fn end_view(&mut self) -> higanr_core::end_pick::View {
        self.end_reads += 1;
        higanr_core::end_pick::View {
            shown: self.end_menu,
            ..Default::default()
        }
    }
    fn feed(&mut self, index: u32, word: u16) {
        if let Some(s) = self.cur_feed.get_mut(index as usize) {
            assert!(s.is_none(), "同じ tick に index {index} を 2 回 feed した");
            *s = Some(word);
        }
    }
    fn own_select(&mut self, _s: Seat, _r: Role) -> Select {
        unreachable!("UI は SELECT を作らない")
    }
    fn apply_agreed(&mut self, _p: Seat, _a: &Agreed) -> Result<(), BadValue> {
        unreachable!()
    }
    fn write_charge(&mut self, _p1: u8, _p2: u8) -> bool {
        unreachable!()
    }
    fn check_values(&mut self) -> (u16, u32, u8, u8) {
        unreachable!()
    }
    fn menu_view(&mut self) -> Option<MenuView> {
        self.view
    }
    fn reset_select_kind(&mut self) {
        self.kind_resets += 1;
    }
    fn input_state(&mut self, index: usize) -> InputState {
        assert_eq!(index, 2, "判定は InputManager[2]");
        self.im2
    }
    fn stash_local(&mut self, word: u16) {
        self.stash_calls += 1;
        self.stashed = Some(word);
    }
    fn text_gate(&mut self, open: bool) -> bool {
        self.gate_calls.push(open);
        if open {
            self.gate_open = self.gate_ok;
            self.gate_ok
        } else {
            self.gate_open = false;
            true
        }
    }
    fn typed(&mut self, out: &mut [u16]) -> usize {
        if !self.gate_open {
            self.typed_while_closed += 1;
            return 0;
        }
        let n = out.len().min(self.typed.len());
        for d in out.iter_mut().take(n) {
            *d = self.typed.pop_front().unwrap_or(0);
        }
        n
    }
}

pub(super) fn board() -> &'static Board {
    Box::leak(Box::new(Board::new()))
}

fn ini() -> Shape {
    Shape {
        mode: Mode::Rollback,
        delay: 1,
    }
}

fn facts() -> UiFacts {
    UiFacts {
        conn: Conn::Waiting,
        seat: Seat::P1,
        now: 1_000_000,
        net: NetPhase::Closed,
        stall: None,
    }
}

fn connected_facts() -> UiFacts {
    UiFacts {
        conn: Conn::Connected {
            seat: Seat::P1,
            host: false,
            shape: Some((Mode::Rollback, 1)),
            watch_off: false,
        },
        net: NetPhase::Open,
        ..facts()
    }
}

fn new_ui() -> (NetUi, Arc<UiLink>, &'static Board) {
    let link = Arc::new(UiLink::new());
    let b = board();
    (NetUi::new(ini(), Arc::clone(&link), b), link, b)
}

#[test]
fn title_mark_follows_scene_and_screen_every_tick() {
    use crate::overlay::title_mark_up;
    let (mut ui, _link, b) = new_ui();
    let mut g = Fake::on_screen(1, 0);
    g.step(&mut ui, &facts(), 0);
    assert!(title_mark_up(), "タイトル");
    g.scenes = (2, 2);
    g.step(&mut ui, &facts(), 0);
    assert!(!title_mark_up(), "場面2で画面番号が1のまま残っている");
    g.scenes = (SCENE_MENU, 0);
    g.step(&mut ui, &facts(), 0);
    assert!(title_mark_up());
    g.view = None;
    g.step(&mut ui, &facts(), 0);
    assert!(!title_mark_up(), "MainMenuが読めない");
    let mut g6 = Fake::on_match_screen(0);
    g6.step(&mut ui, &facts(), 0);
    assert!(!title_mark_up(), "画面6");
    b.set_show(SHOW_MENU);
    let mut g = Fake::on_screen(1, 0);
    g.step(&mut ui, &facts(), 0);
    assert!(!title_mark_up(), "盤が出ている間");
}

const Z: u16 = 0x0001;
const X: u16 = 0x0002;
const ESC: u16 = 0x0008;
const UP: u16 = 0x0010;
const DOWN: u16 = 0x0020;

fn row_text(b: &Board, i: usize) -> String {
    let mut buf = [0u8; MAX_TEXT_UTF8];
    b.read_row(i, &mut buf)
        .map(|(t, _)| t.to_string())
        .unwrap_or_default()
}

fn menu_rows(b: &Board) -> Vec<String> {
    let n = b.menu_len.load(Ordering::Acquire) as usize;
    (0..n).map(|i| row_text(b, i)).collect()
}

/// Match Modeに「妖怪 対 妖怪」（4）が残ったままStoryやExtraに入るとゲームが自分で取り消す。値を戻すのはその2画面だけ。
#[test]
fn the_leftover_yokai_kind_is_reset_only_on_story_and_extra() {
    for (screen, kind, resets) in [
        (2, 4, 1),
        (4, 4, 1),
        (2, 1, 0),
        (4, 0, 0),
        (1, 4, 0),
        (6, 4, 0),
        (7, 4, 0),
        (8, 4, 0),
    ] {
        let (mut ui, _link, _b) = new_ui();
        let mut g = Fake::on_screen(screen, 0);
        g.view.as_mut().unwrap().select_kind = kind;
        g.step(&mut ui, &facts(), 0);
        assert_eq!(g.kind_resets, resets, "screen {screen} kind {kind}");
    }
}

#[test]
fn the_yokai_decide_is_swallowed_and_other_screens_are_untouched() {
    let (mut ui, _link, _b) = new_ui();
    let mut g = Fake::on_match_screen(4);
    g.scenes = (2, 0);
    assert_eq!(g.step(&mut ui, &facts(), Z), UiOut::default());
    assert_eq!((g.local_reads, g.feeds.len()), (0, 0));
    g.scenes = (SCENE_MENU, SCENE_MATCH);
    g.view = None;
    assert_eq!(g.step(&mut ui, &facts(), Z), UiOut::default());
    assert_eq!(g.local_reads, 0);
    for screen in [1, 7, 8, 16] {
        let mut g = Fake::on_screen(screen, 4);
        assert_eq!(
            g.step(&mut ui, &facts(), Z),
            UiOut::default(),
            "screen {screen}"
        );
        assert_eq!(
            (g.local_reads, g.feeds.len(), g.stash_calls),
            (0, 0, 0),
            "screen {screen}"
        );
    }
    let mut g = Fake::on_match_screen(3);
    assert_eq!(g.step(&mut ui, &facts(), Z).action, Some(Action::Menu));
    assert_eq!(g.feeds, vec![[Z, 0, Z]]);
    assert!(!ui.menu_active());
    let mut g = Fake::on_match_screen(4);
    assert_eq!(g.step(&mut ui, &facts(), Z).action, Some(Action::Menu));
    assert_eq!(g.feeds, vec![[0, 0, 0]], "決定は漏れない");
    assert!(ui.menu_active());
    assert_eq!(ui.stats().intercepts, 1);
    assert_eq!(g.step(&mut ui, &facts(), Z).action, Some(Action::Menu));
    assert_eq!(g.feeds, vec![[0, 0, 0], [0, 0, 0]]);
}

#[test]
fn the_entry_uses_the_move_in_the_same_tick_and_the_input_manager_state() {
    let (mut ui, _link, _b) = new_ui();
    let mut g = Fake::on_match_screen(3);
    assert_eq!(
        g.step(&mut ui, &facts(), DOWN | Z).action,
        Some(Action::Menu)
    );
    assert_eq!(
        g.feeds,
        vec![[0, 0, 0]],
        "3 で下 + 決定は 4 への決定なので奪う"
    );
    assert!(ui.menu_active());
    // カーソル4でも前のtickのfeedがZなら押した瞬間ではないので奪わない。
    let (mut ui2, _l2, _b2) = new_ui();
    let mut g = Fake::on_match_screen(4);
    g.im2.feed(Z);
    g.step(&mut ui2, &facts(), Z);
    assert_eq!(g.feeds, vec![[Z, 0, Z]], "押しっぱなしは決定でない");
    assert!(!ui2.menu_active());
    let (mut ui3, _l3, _b3) = new_ui();
    let mut g = Fake::on_match_screen(4);
    ui3.auto = None;
    ui3.was_connected = true;
    g.step(&mut ui3, &connected_facts(), Z);
    assert_eq!(
        g.feeds,
        vec![[0, 0, 0]],
        "つながっていてもカーソル 4 の決定は漏らさない"
    );
    assert!(ui3.menu_active());
}

#[test]
fn menu_commands_reach_the_link_and_closing_feeds_zero_until_released() {
    let (mut ui, link, _b) = new_ui();
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    assert!(g.step(&mut ui, &facts(), Z).open_net);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(link.take_order(), Some(Order::Create));
    let opening = UiFacts {
        net: NetPhase::Opening,
        ..facts()
    };
    assert!(!g.step(&mut ui, &opening, Z).open_net);
    g.step(&mut ui, &opening, 0);
    assert_eq!(link.take_order(), Some(Order::Create));
    let before = g.feeds.len();
    for _ in 0..5 {
        assert_eq!(g.step(&mut ui, &facts(), X).action, Some(Action::Menu));
    }
    assert!(g.feeds[before..].iter().all(|f| *f == [0, 0, 0]));
    assert!(ui.menu_active(), "X を押している間は閉じ終わらない");
    assert_eq!(g.step(&mut ui, &facts(), 0).action, Some(Action::Menu));
    assert!(!ui.menu_active());
    assert_eq!(g.last_feed(), Some([0, 0, 0]));
    g.step(&mut ui, &facts(), 0x0004);
    assert_eq!(
        g.last_feed(),
        Some([0x0004, 0, 0x0004]),
        "返した後は語をそのまま"
    );
}

#[test]
fn only_the_first_create_or_paste_asks_to_open_the_net() {
    let (mut ui, link, _b) = new_ui();
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    g.step(&mut ui, &facts(), DOWN);
    g.step(&mut ui, &facts(), 0);
    let o = g.step(&mut ui, &facts(), Z);
    assert!(o.open_net, "ネットワークが開いていなければ貼るでも開く");
    assert_eq!(link.take_order(), Some(Order::Paste));
    g.step(&mut ui, &facts(), 0);
    let open = UiFacts {
        net: NetPhase::Open,
        ..facts()
    };
    let o = g.step(&mut ui, &open, Z);
    assert!(!o.open_net, "ネットワークが開いていれば頼まない");
    assert_eq!(link.take_order(), Some(Order::Paste));
}

/// 開いたメニューで「ランダムマッチ」から対戦の「ルームマッチ」まで下へ1つ動かす。
fn down_to_play(ui: &mut NetUi, g: &mut Fake) {
    g.step(ui, &facts(), DOWN);
    g.step(ui, &facts(), 0);
}

/// 開いたメニューで対戦の「ルームマッチ」から観戦の「ルームマッチ」まで下へ3つ動かす。間に「ルーム名」と観戦の「ランダムマッチ」がある。
fn down_to_watch(ui: &mut NetUi, g: &mut Fake) {
    for _ in 0..3 {
        g.step(ui, &facts(), DOWN);
        g.step(ui, &facts(), 0);
    }
}

/// 画面6でメニューを開いて対戦の「ルームマッチ」を決定してルーム名の入力を開く。決定のキーは離してある。
/// ルーム名が設定済みだと入力を経ずに始まるので空にしておく。
fn open_room_input() -> (NetUi, Arc<UiLink>, &'static Board, Fake) {
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b).with_room(RoomItem::On(RoomBuf::new()));
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    down_to_play(&mut ui, &mut g);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    (ui, link, b, g)
}

#[test]
fn the_room_item_reaches_the_watcher_and_its_wait_shows_on_every_scene() {
    let (mut ui, _link, b) = new_ui();
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    assert!(
        !menu_rows(b)
            .iter()
            .any(|l| l.contains("ルームマッチ") || l.contains("ランダムマッチ")),
        "ini に room_server が無いのに「ルームマッチ」「ランダムマッチ」が出た"
    );
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_room(RoomItem::On(RoomBuf::from_name("first").unwrap()));
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    let rows = menu_rows(b);
    assert_eq!(rows[0], "対戦", "{rows:?}");
    assert_eq!(rows[1], "> ランダムマッチ", "{rows:?}");
    assert_eq!(rows[2], "  ルームマッチ", "{rows:?}");
    assert_eq!(rows[3], "  ルーム名\u{3000}first", "{rows:?}");
    assert_eq!(rows[5], "観戦", "{rows:?}");
    assert_eq!(rows[6], "  ランダムマッチ");
    assert_eq!(rows[7], "  ルームマッチ");
    assert_eq!(rows[10], "  対戦コード作成");
    down_to_play(&mut ui, &mut g);
    assert_eq!(menu_rows(b)[2], "> ルームマッチ");
    let o = g.step(&mut ui, &facts(), Z);
    assert!(
        o.open_net,
        "決まった名で始める対戦の「ルームマッチ」がネットワークを開く頼みにならない"
    );
    assert_eq!(link.take_order(), Some(Order::Room));
    assert_eq!(link.room_name(), RoomBuf::from_name("first"));
    assert!(
        g.gate_calls.is_empty(),
        "名が決まっているのに入力のゲートを開けた"
    );
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b).with_room(RoomItem::On(RoomBuf::new()));
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    down_to_play(&mut ui, &mut g);
    assert_eq!(menu_rows(b)[2], "> ルームマッチ");
    let o = g.step(&mut ui, &facts(), Z);
    assert!(!o.open_net, "名を決める前にネットワークを開く頼みが出た");
    assert_eq!(link.take_order(), None, "入力を経ずに指示が出た");
    assert_eq!(menu_rows(b)[0], "ルームマッチ");
    assert_eq!(menu_rows(b)[2], "ルーム名: |");
    assert_eq!(g.gate_calls, vec![true], "入力に入ったのにゲートを開けない");
    g.step(&mut ui, &facts(), 0);
    g.typed.extend("first-2".encode_utf16().chain(Some(0x0D)));
    let o = g.step(&mut ui, &facts(), 0);
    assert!(
        o.open_net,
        "最初の対戦のルームマッチがネットワークを開く頼みにならない"
    );
    assert_eq!(link.take_order(), Some(Order::Room));
    assert_eq!(link.room_name(), RoomBuf::from_name("first-2"));
    assert_eq!(
        g.gate_calls,
        vec![true, false],
        "決めたのにゲートを閉じない"
    );
    g.step(&mut ui, &facts(), 0);
    link.publish(&Note {
        seq: 1,
        event: Event::RoomWaiting,
        state: CodeState::RoomWaiting,
        room: higanr_core::net_menu::sanitize_room("Synth", |_| true),
        since: 1_000_000 - 61,
        ..Note::default()
    });
    g.step(&mut ui, &facts(), X);
    g.step(&mut ui, &facts(), 0);
    assert!(!ui.menu_active());
    g.scenes = (2, 0);
    g.step(&mut ui, &facts(), 0);
    assert_ne!(b.show() & SHOW_WAIT, 0);
    assert_eq!(row_text(b, ROW_WAIT), "ルーム Synth で待機中 1:01");
    assert_eq!(b.show() & (SHOW_TL0 | SHOW_TL1), 0, "2 行目が出た");
}

#[test]
fn the_random_match_item_opens_the_net_and_reaches_the_watcher_without_a_room_name() {
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b).with_room(RoomItem::On(RoomBuf::new()));
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(menu_rows(b)[1], "> ランダムマッチ", "開いたときのカーソル");
    let o = g.step(&mut ui, &facts(), Z);
    assert!(
        o.open_net,
        "ランダムマッチがネットワークを開く頼みにならない"
    );
    assert!(!o.spectate_open);
    assert_eq!(link.take_order(), Some(Order::Random));
    assert_eq!(link.take_order(), None);
    assert_eq!(
        link.room_name(),
        None,
        "ランダムマッチがルーム名の入れ物に触った"
    );
    assert_eq!(link.spectate_name(), None);
    assert!(g.gate_calls.is_empty(), "ルーム名を打つゲートを開けた");
    assert!(!ui.menu.wants_text());
    g.step(&mut ui, &facts(), 0);
    // ネットワークが開いた後の待機中。左上の行にルーム名は入らない。メニューの「ランダムマッチ」は選び直せる。
    link.publish(&Note {
        seq: 1,
        event: Event::RoomWaiting,
        state: CodeState::RoomWaiting,
        random: true,
        since: 1_000_000 - 61,
        ..Note::default()
    });
    g.step(&mut ui, &facts(), 0);
    let rows = menu_rows(b);
    assert!(
        rows.contains(&"ランダムマッチで待機中 1:01".to_string()),
        "{rows:?}"
    );
    assert!(
        rows.contains(&"> ランダムマッチ  待機中 1:01".to_string()),
        "{rows:?}"
    );
    assert!(rows.iter().any(|r| r == "  待機をやめる"), "{rows:?}");
    let open = UiFacts {
        net: NetPhase::Open,
        ..facts()
    };
    let o = g.step(&mut ui, &open, Z);
    assert!(!o.open_net, "ネットワークが開いているのに頼んだ");
    assert_eq!(link.take_order(), Some(Order::Random), "待機中の選び直し");
    g.step(&mut ui, &open, 0);
    g.step(&mut ui, &open, X);
    g.step(&mut ui, &open, 0);
    assert!(!ui.menu_active());
    g.scenes = (2, 0);
    g.step(&mut ui, &open, 0);
    assert_ne!(b.show() & SHOW_WAIT, 0);
    assert_eq!(row_text(b, ROW_WAIT), "ランダムマッチで待機中 1:01");
    assert_eq!(b.show() & (SHOW_TL0 | SHOW_TL1), 0, "2 行目が出た");
    // ルームのサーバーがなければ項目そのものが出ない。
    let (mut ui, _link, b) = new_ui();
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    assert!(!menu_rows(b).iter().any(|r| r.contains("ランダムマッチ")));
}

pub(super) fn watch_row(
    i: u8,
    p1: &str,
    p2: &str,
    watchers: u8,
) -> higanr_core::watch_list::WatchRow {
    use higanr_core::watch_list::{WatchName, WatchRow};
    WatchRow {
        hash: [i; 8],
        p1: WatchName::parse(p1).unwrap(),
        p2: WatchName::parse(p2).unwrap(),
        mode: Mode::Rollback,
        delay: 1,
        watchers,
        cap: 10,
    }
}

#[test]
fn the_spectate_item_reaches_the_watcher_without_opening_the_net() {
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_room(RoomItem::On(RoomBuf::from_name("first").unwrap()));
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    let rows = menu_rows(b);
    assert_eq!(rows[2], "  ルームマッチ", "{rows:?}");
    assert_eq!(rows[3], "  ルーム名\u{3000}first", "{rows:?}");
    assert_eq!(rows[5], "観戦", "{rows:?}");
    assert_eq!(rows[6], "  ランダムマッチ", "{rows:?}");
    assert_eq!(rows[7], "  ルームマッチ", "{rows:?}");
    down_to_play(&mut ui, &mut g);
    down_to_watch(&mut ui, &mut g);
    let o = g.step(&mut ui, &facts(), Z);
    assert!(!o.open_net, "観戦の決定がネットワークを開く頼みになった");
    assert!(
        o.spectate_open,
        "決まった名で始める観戦の「ルームマッチ」が観戦者のネットワークを開く頼みにならない"
    );
    assert_eq!(link.take_order(), Some(Order::Spectate));
    assert_eq!(link.spectate_name(), RoomBuf::from_name("first"));
    assert_eq!(link.room_name(), None, "観戦の名が対戦の入れ物へ届いた");
    assert!(
        g.gate_calls.is_empty(),
        "名が決まっているのに入力のゲートを開けた"
    );
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b).with_room(RoomItem::On(RoomBuf::new()));
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    down_to_play(&mut ui, &mut g);
    down_to_watch(&mut ui, &mut g);
    let o = g.step(&mut ui, &facts(), Z);
    assert!(!o.open_net, "名を決める前にネットワークを開く頼みが出た");
    assert!(
        !o.spectate_open,
        "名を決める前に観戦者のネットワークを開く頼みが出た"
    );
    assert_eq!(link.take_order(), None, "入力を経ずに指示が出た");
    let rows = menu_rows(b);
    assert_eq!(
        (rows[0].as_str(), rows[2].as_str()),
        ("観戦", "ルーム名: |"),
        "{rows:?}"
    );
    assert_eq!(g.gate_calls, vec![true], "入力に入ったのにゲートを開けない");
    g.step(&mut ui, &facts(), 0);
    g.typed.extend("first-2".encode_utf16().chain(Some(0x0D)));
    let o = g.step(&mut ui, &facts(), 0);
    assert!(!o.open_net, "観戦の決定がネットワークを開く頼みになった");
    assert!(
        o.spectate_open,
        "観戦の決定が観戦者のネットワークを開く頼みにならない"
    );
    assert_eq!(link.take_order(), Some(Order::Spectate));
    assert_eq!(link.take_order(), None);
    assert_eq!(link.spectate_name(), RoomBuf::from_name("first-2"));
    assert_eq!(
        link.room_name(),
        None,
        "観戦の名が対戦のルームマッチの入れ物へ届いた"
    );
    assert_eq!(
        g.gate_calls,
        vec![true, false],
        "決めたのにゲートを閉じない"
    );
    g.step(&mut ui, &facts(), 0);
    link.publish(&Note {
        seq: 1,
        event: Event::RoomWaiting,
        state: CodeState::SpectateWaiting,
        room: higanr_core::net_menu::sanitize_room("Synth", |_| true),
        since: 1_000_000 - 61,
        ..Note::default()
    });
    g.step(&mut ui, &facts(), 0);
    let rows = menu_rows(b);
    assert_eq!(rows[0], "> 観戦をやめる", "{rows:?}");
    assert_eq!(rows[1], "", "項目が 2 つ以上並んだ: {rows:?}");
    assert!(
        rows.contains(&"観戦 Synth で待機中 1:01".to_string()),
        "{rows:?}"
    );
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(link.take_order(), Some(Order::SpectateCancel));
    assert_eq!(link.take_order(), None, "対戦者の取りやめの指示が出た");
    g.step(&mut ui, &facts(), X);
    g.step(&mut ui, &facts(), 0);
    assert!(!ui.menu_active());
    g.scenes = (2, 0);
    g.step(&mut ui, &facts(), 0);
    assert_ne!(b.show() & SHOW_WAIT, 0);
    assert_eq!(row_text(b, ROW_WAIT), "観戦 Synth で待機中 1:01");
    assert_eq!(b.show() & (SHOW_TL0 | SHOW_TL1), 0, "2 行目が出た");
    link.publish(&Note {
        seq: 2,
        event: Event::SpectateGaveUp,
        state: CodeState::SpectateIdle,
        ..Note::default()
    });
    g.step(&mut ui, &facts(), 0);
    assert_eq!(b.show() & SHOW_WAIT, 0, "待ちの行が残った");
    assert_eq!(
        row_text(b, ROW_TL0),
        "30分経ちましたが相手がルームに来ませんでした。"
    );
    assert_eq!(
        row_text(b, ROW_TL1),
        "ルーム名をチェックして、観戦の「ルームマッチ」を選び直してください。"
    );
}

#[test]
fn only_the_spectate_decision_asks_for_a_watcher_net_and_the_room_decision_for_a_player_net() {
    let (mut ui, link, _b, mut g) = open_room_input();
    let o = g.step(&mut ui, &facts(), 0);
    assert_eq!(
        (o.open_net, o.spectate_open),
        (false, false),
        "入力の間に頼んだ"
    );
    g.typed.extend("first".encode_utf16().chain(Some(0x0D)));
    let o = g.step(&mut ui, &facts(), 0);
    assert_eq!(
        (o.open_net, o.spectate_open),
        (true, false),
        "対戦の「ルームマッチ」は対戦者のネットワークを開く頼みだけ"
    );
    assert_eq!(link.take_order(), Some(Order::Room));
}

#[test]
fn the_watcher_walks_screen_six_to_seven_only_while_it_receives_the_stream() {
    let (mut ui, _l, _b) = new_ui();
    let mut g = Fake::on_match_screen(2);
    g.step(&mut ui, &facts(), 0);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(g.feeds, vec![[0, 0, 0], [0, 0, 0]], "受ける前に押した");
    ui.set_watch_advance(true);
    let mut cursor = 2i32;
    let mut decided_at = None;
    let mut presses = Vec::new();
    for _ in 0..40 {
        g.view.as_mut().unwrap().cursor = cursor as u32;
        let before = g.im2;
        g.step(&mut ui, &facts(), 0);
        let w = g.last_feed().unwrap();
        presses.push(w[0]);
        let (pressed, repeat) = ui_entry::predicted_edges(&before, w[2]);
        cursor = ui_entry::cursor_after_move(cursor, pressed | repeat);
        if pressed & DECIDE_BITS != 0 {
            decided_at = Some(cursor);
            break;
        }
    }
    assert_eq!(decided_at, Some(0), "決定はカーソル 0 で（{presses:?}）");
    assert_eq!(ui.stats().auto_presses, 3, "上 2 回 + 決定 1 回");
    let mut g7 = Fake::on_screen(7, 0);
    let o = g7.step(&mut ui, &facts(), 0);
    assert_eq!(o.action, None);
    assert_eq!(g7.stash_calls, 0, "観戦者が語を預けた");
    let mut g6 = Fake::on_match_screen(2);
    ui.set_watch_advance(true);
    g6.step(&mut ui, &facts(), X);
    assert_eq!(ui.stats().confirms, 0, "観戦者の取消で確かめの枠が開いた");
    ui.after_watch_teardown();
    let before = ui.stats().auto_presses;
    let mut g6b = Fake::on_match_screen(3);
    for _ in 0..4 {
        g6b.step(&mut ui, &facts(), 0);
    }
    assert_eq!(ui.stats().auto_presses, before, "手放した後も前進した");
    assert_eq!(ui.stats().teardowns, 1);
}

#[test]
fn after_a_watcher_box_is_released_the_end_reason_stays_and_the_items_come_back() {
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_room(RoomItem::On(RoomBuf::from_name("first").unwrap()));
    let mut g = Fake::on_match_screen(2);
    link.publish(&Note {
        seq: 5,
        event: Event::SpectateEnded,
        state: CodeState::Idle,
        ..Note::default()
    });
    g.step(&mut ui, &facts(), 0);
    ui.after_watch_teardown();
    g.step(&mut ui, &facts(), 0);
    assert_eq!(
        row_text(b, ROW_TL0),
        "観戦を終えました。",
        "終わりの理由が消えた"
    );
    let mut g4 = Fake::on_match_screen(4);
    g4.step(&mut ui, &facts(), Z);
    g4.step(&mut ui, &facts(), 0);
    let rows = menu_rows(b);
    assert!(
        rows.iter().any(|r| r == "> ランダムマッチ")
            && rows.iter().any(|r| r == "  ルームマッチ")
            && rows.iter().any(|r| r == "観戦")
            && rows.iter().any(|r| r == "  対戦コード作成"),
        "{rows:?}"
    );
}

/// 観戦者の側の用意。本物の`WatchPlay`と相手のいない偽のネットワークを使う。
/// コードは渡してあるので`pump`が`Watcher`を作って観戦のホストへJOINを送り始める。
fn watch_rig() -> (
    crate::spectate_watch::WatchPlay,
    crate::netplay::fake::FakeNet,
) {
    use crate::spectate_watch::{WATCH_MARGIN_FRAMES, WatchConfig, WatchPlay, WatchSlot};
    use higanr_core::candidate::Candidates;
    use higanr_core::handshake::Name;
    use higanr_core::spectate::WatcherConfig;
    let a = std::net::SocketAddr::from(([127, 0, 0, 1], 41_201));
    let h = std::net::SocketAddr::from(([127, 0, 0, 1], 41_202));
    let (net, _other, _clock) = crate::netplay::fake::FakeNet::pair(a, h, 0);
    let slot = Arc::new(WatchSlot::new());
    slot.offer(WatcherConfig {
        session_id: 0x77,
        secret: higanr_core::auth::Secret([3; 16]),
        nonce: 1,
        name: Name::new("w"),
        host: Candidates::from_addrs(&[h]).unwrap(),
        host_public: higanr_core::seal::Ephemeral::from_seed(&higanr_core::seal::KeySeed(
            [0x77; 32],
        ))
        .public(),
        key_seed: higanr_core::seal::KeySeed([0x57; 32]),
    });
    let wp = WatchPlay::new(
        slot,
        WatchConfig {
            wait_budget_us: 16_000,
            margin_frames: WATCH_MARGIN_FRAMES,
            require_net_selection: true,
            ff_fps: higanr_core::spectate_pace::FF_FPS_DEFAULT,
        },
    );
    (wp, net)
}

#[test]
fn a_watcher_box_keeps_the_entry_check_and_keeps_tending_the_net_while_the_menu_holds() {
    use crate::netplay::Phase;
    let (mut ui, _l, b) = new_ui();
    let (mut wp, mut net) = watch_rig();
    let mut g = Fake::on_match_screen(4);
    g.words.push_back(Z);
    g.cur_feed = [None; 3];
    let (a, out) = watch_input(&mut ui, &mut g, &mut wp, &mut net, 1_000_000);
    assert_eq!(a, Action::Menu);
    assert_eq!(out.action, Some(Action::Menu));
    assert_eq!(
        [g.cur_feed[0], g.cur_feed[1], g.cur_feed[2]],
        [Some(0), Some(0), Some(0)],
        "決定が漏れた"
    );
    assert!(ui.menu_active(), "メニューが開いていない");
    assert_eq!(wp.phase(), Phase::Unconnected);
    let sent0 = net.sent;
    for _ in 0..30 {
        g.cur_feed = [None; 3];
        let (a, _) = watch_input(&mut ui, &mut g, &mut wp, &mut net, 1_000_000);
        assert_eq!(a, Action::Menu);
        net.wait(20_000);
    }
    assert!(
        net.sent > sent0,
        "メニューが握る tick にネットワークの手入れが止まった"
    );
    assert!(
        menu_rows(b).iter().any(|r| r.contains("コード作成")),
        "{:?}",
        menu_rows(b)
    );
    // 画面7ではメニューが入力を占有しない。接続する前は自分の入力を通す。
    // 開いているメニューは画面7でも占有するのでメニューを開いていないセッションで見る。
    let (mut ui, _l, _b) = new_ui();
    let mut g7 = Fake::on_screen(7, 0);
    g7.cur_feed = [None; 3];
    let (a, out) = watch_input(&mut ui, &mut g7, &mut wp, &mut net, 1_000_000);
    assert_eq!(out.action, None);
    assert_eq!(a, Action::Menu, "繋がる前の画面 7 は決定を落として通す");
}

#[test]
fn the_watch_input_path_feeds_the_match_bands_only_inside_a_match() {
    use crate::netplay::Phase;
    let (mut ui, _l, b) = new_ui();
    let (mut wp, mut net) = watch_rig();
    let mut g = Fake::on_screen(7, 0);
    wp.set_names_for_test("synth-one", "synth-two");
    wp.set_phase_for_test(Phase::Selecting);
    g.cur_feed = [None; 3];
    let _ = watch_input(&mut ui, &mut g, &mut wp, &mut net, 1_000_000);
    assert_eq!(b.show() & (SHOW_HUD | SHOW_NAMES), 0);
    wp.set_phase_for_test(Phase::Lockstep);
    g.cur_feed = [None; 3];
    let _ = watch_input(&mut ui, &mut g, &mut wp, &mut net, 1_000_000);
    assert_eq!(b.show() & (SHOW_HUD | SHOW_NAMES), SHOW_HUD | SHOW_NAMES);
    assert_eq!(row_text(b, ROW_NAME_L), "1P synth-one");
    assert_eq!(row_text(b, ROW_NAME_R), "synth-two 2P");
    assert!(row_text(b, ROW_HUD).starts_with("Watch delay "));
    wp.set_phase_for_test(Phase::Ended);
    g.cur_feed = [None; 3];
    let _ = watch_input(&mut ui, &mut g, &mut wp, &mut net, 1_000_000);
    assert_eq!(b.show() & (SHOW_HUD | SHOW_NAMES), 0);
    let (mut ui, _l, b) = new_ui();
    let (mut wp, mut net) = watch_rig();
    wp.set_phase_for_test(Phase::Lockstep);
    g.cur_feed = [None; 3];
    let _ = watch_input(&mut ui, &mut g, &mut wp, &mut net, 1_000_000);
    assert_eq!(b.show() & (SHOW_HUD | SHOW_NAMES), SHOW_HUD);
}

#[test]
fn a_watcher_leaves_by_holding_esc_for_three_seconds_on_screen_six_unless_the_menu_was_the_one_closing()
 {
    use crate::netplay::{Net, Phase};
    fn tick(
        ui: &mut NetUi,
        g: &mut Fake,
        wp: &mut crate::spectate_watch::WatchPlay,
        net: &mut crate::netplay::fake::FakeNet,
    ) -> (Action, UiOut) {
        g.cur_feed = [None; 3];
        // 1 tickごとに偽の時計を100 ms進める。届くパケットはないので時間だけが進む。
        net.wait(100_000);
        watch_input(ui, g, wp, net, 1_000_000)
    }
    let (mut ui, _l, b) = new_ui();
    let (mut wp, mut net) = watch_rig();
    wp.set_phase_for_test(Phase::Selecting);
    let mut g = Fake::on_match_screen(2);
    // Escを押したまま接続したときは一度離すまで長押しに数えない。
    g.esc_word = ESC;
    for _ in 0..40 {
        let _ = tick(&mut ui, &mut g, &mut wp, &mut net);
    }
    assert_eq!(wp.end(), None, "押しっぱなしで抜けた");
    g.esc_word = 0;
    let _ = tick(&mut ui, &mut g, &mut wp, &mut net);
    assert_eq!(b.show() & SHOW_PEER_WAIT, 0, "押す前に案内が出た");
    // 2.9秒で離すと観戦は終わらない。案内を出すのは押している間と離してから3秒の間。
    g.esc_word = ESC;
    for _ in 0..30 {
        let _ = tick(&mut ui, &mut g, &mut wp, &mut net);
        assert_eq!(row_text(b, ROW_PEER_WAIT), T_SPECTATE_ESC_HOLD.ja);
    }
    assert_eq!(b.show() & SHOW_PEER_WAIT, SHOW_PEER_WAIT);
    assert_eq!(wp.end(), None, "2.9 秒で抜けた");
    g.esc_word = 0;
    for _ in 0..30 {
        let _ = tick(&mut ui, &mut g, &mut wp, &mut net);
    }
    assert_eq!(
        b.show() & SHOW_PEER_WAIT,
        SHOW_PEER_WAIT,
        "離して 3 秒より前に消えた"
    );
    let _ = tick(&mut ui, &mut g, &mut wp, &mut net);
    assert_eq!(b.show() & SHOW_PEER_WAIT, 0, "離して 3 秒たっても残った");
    assert_eq!(wp.end(), None);
    // 3秒押し続けるとメニューが入力を占有しているtickでも観戦を終える。
    g.esc_word = ESC;
    for _ in 0..30 {
        let _ = tick(&mut ui, &mut g, &mut wp, &mut net);
        assert_eq!(wp.end(), None, "3 秒より前に抜けた");
    }
    let (a, out) = tick(&mut ui, &mut g, &mut wp, &mut net);
    assert_eq!(wp.end(), Some(crate::spectate_watch::WatchEnd::Quit));
    assert_eq!(b.show() & SHOW_PEER_WAIT, 0, "終えた後も案内が残った");
    // 画面6ではメニューが入力を占有する。自動の前進のtickでゲームへ渡るのはメニューの作る0・上・決定なのでこのtickのEscはゲームへ届かない。
    assert_eq!(out.action, Some(Action::Menu));
    assert_eq!(a, Action::Menu);
    g.words.push_back(ESC);
    let _ = tick(&mut ui, &mut g, &mut wp, &mut net);
    assert_ne!(
        g.cur_feed[0].unwrap_or(0) & ESC,
        0,
        "やめた後の Esc がゲームへ届かない"
    );

    // 観戦の「ルームマッチ」を決定したメニューは待っている間ずっと開いていて、ホストの流れを受け始めたtickに閉じる。
    // 開いたままだとメニューが入力を占有して自動の前進が走らず画面6に留まる。
    // 閉じる前のEscはメニューを閉じるだけで観戦は続く。
    let (mut ui, _l, _b) = new_ui();
    let (mut wp, mut net) = watch_rig();
    let mut g = Fake::on_match_screen(4);
    g.words.push_back(Z);
    let _ = tick(&mut ui, &mut g, &mut wp, &mut net);
    assert!(ui.menu_active());
    g.esc_word = 0;
    let _ = tick(&mut ui, &mut g, &mut wp, &mut net);
    g.esc_word = ESC;
    g.words.push_back(ESC);
    let _ = tick(&mut ui, &mut g, &mut wp, &mut net);
    assert_eq!(wp.end(), None, "メニューを閉じる Esc で観戦まで終わった");
    let (mut ui, _l, _b) = new_ui();
    let (mut wp, mut net) = watch_rig();
    let mut g = Fake::on_match_screen(4);
    g.words.push_back(Z);
    let _ = tick(&mut ui, &mut g, &mut wp, &mut net);
    assert!(ui.menu_active());
    g.esc_word = 0;
    wp.set_phase_for_test(Phase::Selecting);
    let presses0 = ui.stats().auto_presses;
    let _ = tick(&mut ui, &mut g, &mut wp, &mut net);
    assert!(
        !ui.menu_active(),
        "流れを受け始めてもメニューが閉じない（自動の前進が走らない）"
    );
    assert_eq!(
        ui.stats().auto_presses,
        presses0 + 1,
        "閉じた tick に自動の前進が押していない"
    );
    assert_eq!(wp.end(), None);

    let (mut ui, _l, _b) = new_ui();
    let (mut wp, mut net) = watch_rig();
    wp.set_phase_for_test(Phase::Selecting);
    let mut g = Fake::on_screen(7, 0);
    g.esc_word = 0;
    let _ = tick(&mut ui, &mut g, &mut wp, &mut net);
    g.esc_word = ESC;
    for _ in 0..30 {
        let (_, out) = tick(&mut ui, &mut g, &mut wp, &mut net);
        assert_eq!(out.action, None, "画面 7 でメニューが握った");
        assert_eq!(wp.end(), None, "画面 7 で 3 秒より前に抜けた");
    }
    let (a, out) = tick(&mut ui, &mut g, &mut wp, &mut net);
    assert_eq!(out.action, None, "画面 7 でメニューが握った");
    assert_eq!(a, Action::Local);
    assert_eq!(wp.end(), Some(crate::spectate_watch::WatchEnd::Quit));
}

#[test]
fn while_typing_the_game_gets_zeros_and_keys_are_letters() {
    let (mut ui, link, b, mut g) = open_room_input();
    assert_eq!(g.gate_calls, vec![true]);
    let fed_before = g.feeds.len();
    g.typed.extend("zx".encode_utf16());
    for w in [Z, X, DOWN, UP, 0x1000, Z | X] {
        g.step(&mut ui, &facts(), w);
    }
    assert_eq!(menu_rows(b)[2], "ルーム名: zx|");
    assert!(
        g.feeds[fed_before..].iter().all(|f| *f == [0, 0, 0]),
        "入力の間にゲームへ語が届いた: {:?}",
        &g.feeds[fed_before..]
    );
    assert_eq!(link.take_order(), None, "文字の z・x が指示になった");
    assert_eq!(g.gate_calls, vec![true], "文字の z・x で入力が閉じた");
    g.step(&mut ui, &facts(), ESC);
    assert_eq!(g.gate_calls, vec![true, false]);
    assert!(ui.menu_active() && !ui.menu.wants_text());
    let calls = g.typed_while_closed;
    g.typed.extend("late".encode_utf16());
    for _ in 0..5 {
        g.step(&mut ui, &facts(), 0);
    }
    assert_eq!(
        g.typed_while_closed, calls,
        "ゲートが閉じている間に文字を取りに行った"
    );
    assert_eq!(g.typed.len(), 4, "閉じている間の文字を取った");
    g.typed.clear();
    g.step(&mut ui, &facts(), Z);
    assert_eq!(g.gate_calls, vec![true, false, true]);
    assert_eq!(menu_rows(b)[2], "ルーム名: |", "やめた入力の文字が残った");
}

#[test]
fn when_the_gate_cannot_open_the_menu_says_so_and_esc_still_leaves() {
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b).with_room(RoomItem::On(RoomBuf::new()));
    let mut g = Fake::on_match_screen(4);
    g.gate_ok = false;
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    down_to_play(&mut ui, &mut g);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    assert!(ui.menu.wants_text());
    let rows = menu_rows(b);
    assert!(
        rows.iter()
            .any(|l| l == higanr_core::net_menu::T_ROOM_INPUT_NO_KEYS.ja),
        "{rows:?}"
    );
    g.typed.extend("abc".encode_utf16());
    g.step(&mut ui, &facts(), 0);
    assert_eq!(g.typed.len(), 3, "開けられなかったゲートから文字を取った");
    assert_eq!(
        g.typed_while_closed, 0,
        "開けられなかった（閉じている）ゲートへ文字を取りに行った"
    );
    assert_eq!(menu_rows(b)[2], "ルーム名: |");
    g.step(&mut ui, &facts(), ESC);
    assert!(!ui.menu.wants_text(), "Esc で戻れない");
    // ゲートを開けようとするのは入力1回につき1回。ウィンドウの探し直しは重いので毎tickはやらない。
    // 開けられなかったゲートは閉じる必要がないので記録には開けようとした呼び出しだけが並ぶ。
    assert_eq!(g.gate_calls, vec![true], "入力の間に毎 tick 開け直した");
    g.step(&mut ui, &facts(), 0);
    g.gate_ok = true;
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    assert!(ui.menu.wants_text());
    assert_eq!(g.gate_calls, vec![true, true], "次の入力で探し直さない");
    assert!(g.gate_open, "探し直してもゲートが開かない");
    let rows = menu_rows(b);
    assert!(
        !rows
            .iter()
            .any(|l| l == higanr_core::net_menu::T_ROOM_INPUT_NO_KEYS.ja),
        "開けたのに断りの行が残った: {rows:?}"
    );
}

#[test]
fn the_board_shows_the_menu_then_the_corner_line_after_closing() {
    let (mut ui, link, b) = new_ui();
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    assert_ne!(b.show() & SHOW_MENU, 0);
    assert_eq!(row_text(b, 0), "接続コード");
    assert!(row_text(b, 1).contains("対戦コード作成"));
    let opening = UiFacts {
        net: NetPhase::Opening,
        ..facts()
    };
    g.step(&mut ui, &opening, 0);
    assert!(
        menu_rows(b).iter().any(|l| l.contains("準備")),
        "{:?}",
        menu_rows(b)
    );
    link.publish(&Note {
        seq: 1,
        event: Event::Made,
        state: CodeState::Offered,
        code_len: 58,
        head: *b"AbCd",
        tail: *b"QrSt",
        since: 1_000_000 - 42,
        ..Note::default()
    });
    g.step(&mut ui, &facts(), 0);
    let all = menu_rows(b);
    assert!(all.iter().any(|l| l == "AbCd…QrSt（58 文字）"), "{all:?}");
    assert!(!all.iter().any(|l| l.contains("準備")), "開いた後は消える");
    g.step(&mut ui, &facts(), ESC);
    g.step(&mut ui, &facts(), 0);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(b.show() & SHOW_MENU, 0);
    assert_ne!(b.show() & SHOW_WAIT, 0);
    assert_eq!(row_text(b, ROW_WAIT), "接続コードで待機中 0:42 残り 29:18");
    assert_eq!(b.show() & (SHOW_TL0 | SHOW_TL1), 0, "2 行目が出た");
    g.scenes = (2, 0);
    g.step(&mut ui, &connected_facts(), 0);
    assert_eq!(b.show() & (SHOW_TL0 | SHOW_TL1 | SHOW_MENU | SHOW_WAIT), 0);
}

#[test]
fn nothing_is_drawn_or_requested_before_the_menu_is_used() {
    let (mut ui, link, b) = new_ui();
    let mut out = UiOut::default();
    for cursor in 0..4 {
        let mut g = Fake::on_match_screen(cursor);
        for w in [0, DOWN, 0, UP, 0, Z, 0] {
            let o = g.step(&mut ui, &facts(), w);
            out.open_net |= o.open_net;
            out.leave |= o.leave;
        }
    }
    assert!(!out.open_net && !out.leave);
    assert_eq!(b.show(), 0, "何も描かない");
    assert_eq!(link.take_order(), None);
    assert_eq!(ui.stats().opened, 0);
}

#[test]
fn after_connecting_it_walks_the_match_cursor_up_and_decides_at_zero_only() {
    let (mut ui, _l, _b) = new_ui();
    let mut g = Fake::on_match_screen(2);
    g.step(&mut ui, &facts(), 0);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(g.feeds, vec![[0, 0, 0], [0, 0, 0]]);
    let c = connected_facts();
    let mut cursor = 2i32;
    let mut decided_at = None;
    let mut presses = Vec::new();
    for _ in 0..40 {
        g.view.as_mut().unwrap().cursor = cursor as u32;
        let before = g.im2;
        g.step(&mut ui, &c, 0);
        let w = g.last_feed().unwrap();
        assert_eq!(w[1], 0);
        assert_eq!(w[0], w[2]);
        presses.push(w[0]);
        let (pressed, repeat) = ui_entry::predicted_edges(&before, w[2]);
        cursor = ui_entry::cursor_after_move(cursor, pressed | repeat);
        if pressed & DECIDE_BITS != 0 {
            decided_at = Some(cursor);
            break;
        }
    }
    assert_eq!(decided_at, Some(0), "決定はカーソル 0 で（{presses:?}）");
    assert_eq!(presses.iter().filter(|&&w| w & DECIDE_BITS != 0).count(), 1);
    assert_eq!(ui.stats().auto_presses, 3, "上 2 回 + 決定 1 回");
    let mut g7 = Fake::on_screen(7, 0);
    let o = g7.step(&mut ui, &c, 0);
    assert_eq!(o.action, None);
    assert_eq!(g7.stash_calls, 1);
    let mut g6 = Fake::on_match_screen(2);
    g6.step(&mut ui, &c, 0);
    assert_eq!(
        g6.feeds,
        vec![[0, 0, 0]],
        "前進が終わった後の画面 6 では人の語（0）のまま"
    );
    assert_eq!(ui.stats().auto_presses, 3, "増えていない");
}

#[test]
fn a_player_who_was_elsewhere_when_connected_is_not_moved_later() {
    let (mut ui, _l, _b) = new_ui();
    let c = connected_facts();
    let mut title = Fake::on_screen(1, 0);
    for _ in 0..(AUTO_MAX_TICKS * 2) {
        title.step(&mut ui, &c, 0);
    }
    let mut g6 = Fake::on_match_screen(2);
    for _ in 0..30 {
        g6.step(&mut ui, &c, 0);
    }
    assert!(
        g6.feeds.iter().all(|f| *f == [0, 0, 0]),
        "自分で操作していないのに押された: {:?}",
        g6.feeds
    );
    assert_eq!(ui.stats().auto_presses, 0);
    g6.step(&mut ui, &c, DOWN);
    assert_eq!(g6.last_feed(), Some([DOWN, 0, DOWN]));
}

#[test]
fn the_advance_gives_up_after_the_cap_when_the_cursor_never_moves() {
    let (mut ui, _l, _b) = new_ui();
    let c = connected_facts();
    let mut g = Fake::on_match_screen(2);
    let presses_at = |ui: &NetUi| ui.stats().auto_presses;
    let mut at_cap = None;
    for t in 0..(AUTO_MAX_TICKS + 40) {
        g.step(&mut ui, &c, 0);
        if t + 1 == AUTO_MAX_TICKS {
            at_cap = Some(presses_at(&ui));
        }
    }
    let at_cap = at_cap.unwrap();
    // 上を押すtickと離すtickが交互に来るので上限までに押した数は上限の半分ほどになる。
    assert!(
        at_cap > AUTO_MAX_TICKS / 4 && at_cap <= AUTO_MAX_TICKS / 2 + 1,
        "上限までの押下 {at_cap}"
    );
    assert_eq!(presses_at(&ui), at_cap, "上限の後も押している");
    g.step(&mut ui, &c, DOWN);
    assert_eq!(g.last_feed(), Some([DOWN, 0, DOWN]));
}

#[test]
fn the_second_players_pad_still_works_on_the_match_screen_and_cannot_leak() {
    let (mut ui, _l, _b) = new_ui();
    let mut g = Fake::on_match_screen(3);
    g.dev1 = DOWN;
    let o = g.step(&mut ui, &facts(), 0);
    assert_eq!(o.action, Some(Action::Menu));
    assert_eq!(g.feeds, vec![[0, DOWN, DOWN]]);
    g.dev1 = UP;
    g.step(&mut ui, &facts(), 0x0004);
    assert_eq!(g.last_feed(), Some([0x0004, UP, 0x0004 | UP]));
    // カーソル4で2Pのパッドが決定を押す。1Pのワードは0でもゲームが読む[2]に決定が立つので奪ってメニューを開く。
    let (mut ui, _l, _b) = new_ui();
    let mut g = Fake::on_match_screen(4);
    g.dev1 = Z;
    g.step(&mut ui, &facts(), 0);
    assert_eq!(g.feeds, vec![[0, 0, 0]], "2P のパッドの決定が漏れた");
    assert!(ui.menu_active());
    assert_eq!(ui.stats().intercepts, 1);
    let (mut ui, _l, _b) = new_ui();
    let mut g = Fake::on_match_screen(3);
    g.dev1 = DOWN | Z;
    g.step(&mut ui, &facts(), 0);
    assert_eq!(g.feeds, vec![[0, 0, 0]], "2P のパッドの 下 ＋ 決定が漏れた");
    let (mut ui, _l, _b) = new_ui();
    let mut g = Fake::on_match_screen(2);
    g.dev1 = Z;
    g.step(&mut ui, &facts(), 0);
    assert_eq!(g.feeds, vec![[0, Z, Z]]);
    assert!(!ui.menu_active());
}

#[test]
fn the_waiting_line_is_shown_on_every_scene_and_only_while_waiting() {
    let waiting_note = Note {
        seq: 1,
        event: Event::Made,
        state: CodeState::Offered,
        code_len: 58,
        head: *b"AbCd",
        tail: *b"QrSt",
        since: 1_000_000 - 42,
        ..Note::default()
    };
    let (mut ui, link, b) = new_ui();
    link.publish(&waiting_note);
    for (scenes, view) in [
        ((2u32, 0u32), true),
        ((SCENE_MENU, SCENE_MATCH), false),
        ((SCENE_MENU, 0), false),
    ] {
        let mut g = Fake::on_match_screen(0);
        g.scenes = scenes;
        if !view {
            g.view = None;
        }
        assert_eq!(g.step(&mut ui, &facts(), 0), UiOut::default());
        assert_ne!(b.show() & SHOW_WAIT, 0, "{scenes:?}: 待っている行が出ない");
        assert_eq!(row_text(b, ROW_WAIT), "接続コードで待機中 0:42 残り 29:18");
        assert_eq!(b.show() & (SHOW_MENU | SHOW_TL0 | SHOW_TL1), 0);
    }
    ui.hud(
        true,
        HudFacts {
            latency: Some(1),
            rtt_ms: Some(30),
            ..HudFacts::default()
        },
    );
    assert_eq!(b.show() & (SHOW_WAIT | SHOW_HUD), SHOW_WAIT | SHOW_HUD);
    const { assert!(TL_Y >= HUD_Y + HUD_BAND_H) };
    let mut g = Fake::on_match_screen(0);
    g.scenes = (2, 0);
    g.step(&mut ui, &connected_facts(), 0);
    assert_eq!(b.show() & (SHOW_TL0 | SHOW_TL1 | SHOW_WAIT), 0);
    assert_ne!(b.show() & SHOW_HUD, 0, "試合中の行は残る");
    let fin = UiFacts {
        conn: Conn::Finished,
        net: NetPhase::Open,
        ..facts()
    };
    g.step(&mut ui, &fin, 0);
    assert_eq!(b.show() & (SHOW_TL0 | SHOW_TL1), 0);
    let (mut ui2, _l2, b2) = new_ui();
    let mut g = Fake::on_match_screen(0);
    g.scenes = (2, 0);
    g.step(&mut ui2, &facts(), 0);
    assert_eq!(b2.show(), 0);
}

#[test]
fn a_cancel_before_the_difficulty_screen_asks_before_leaving() {
    let (mut ui, _l, b) = new_ui();
    let c = connected_facts();
    ui.was_connected = true;
    let mut g = Fake::on_match_screen(0);
    g.step(&mut ui, &c, 0);
    let o = g.step(&mut ui, &c, X);
    assert_eq!(o.action, Some(Action::Menu));
    assert_eq!(g.last_feed(), Some([0, 0, 0]), "取消はゲームへ通さない");
    assert!(ui.menu_active());
    assert_eq!(row_text(b, 0), "対戦から抜けますか？");
    g.step(&mut ui, &c, 0);
    let o = g.step(&mut ui, &c, Z);
    assert!(!o.leave);
    g.step(&mut ui, &c, 0);
    assert!(!ui.menu_active());
    let after_no: Vec<[u16; 3]> = g.feeds.clone();
    assert!(
        after_no.iter().all(|f| f[0] & CANCEL_BITS == 0),
        "取消は通っていない {after_no:?}"
    );
    g.step(&mut ui, &c, X);
    g.step(&mut ui, &c, 0);
    g.step(&mut ui, &c, UP);
    g.step(&mut ui, &c, 0);
    let o = g.step(&mut ui, &c, Z);
    assert!(o.leave, "はい: 対戦を終える");
    assert_eq!(ui.stats().leaves, 1);
    let fin = UiFacts {
        conn: Conn::Finished,
        net: NetPhase::Open,
        ..facts()
    };
    g.step(&mut ui, &fin, 0);
    let before = g.feeds.len();
    let o = g.step(&mut ui, &fin, 0);
    assert_eq!(o.action, Some(Action::Menu));
    assert_eq!(
        g.feeds[before..],
        [[KEY_CANCEL, 0, KEY_CANCEL]],
        "取消が 1 回通る"
    );
    g.step(&mut ui, &fin, 0);
    assert_eq!(g.last_feed(), Some([0, 0, 0]), "2 回目は通らない");
    let (mut ui2, _l2, _b2) = new_ui();
    let mut g = Fake::on_match_screen(0);
    g.step(&mut ui2, &facts(), 0);
    g.step(&mut ui2, &facts(), X);
    assert_eq!(g.last_feed(), Some([X, 0, X]));
    assert!(!ui2.menu_active());
}

#[test]
fn the_difficulty_screen_hands_words_to_the_net_menu_except_a_cancel() {
    let (mut ui, _l, _b) = new_ui();
    let c = connected_facts();
    ui.was_connected = true;
    let mut g = Fake::on_screen(7, 0);
    let o = g.step(&mut ui, &c, DOWN);
    assert_eq!((o.action, g.stashed, g.local_reads), (None, Some(DOWN), 1));
    g.step(&mut ui, &c, 0);
    g.stashed = None;
    let o = g.step(&mut ui, &c, X);
    assert_eq!(o.action, Some(Action::Menu));
    assert_eq!(g.last_feed(), Some([0, 0, 0]));
    assert_eq!(g.stashed, None, "取消の語はネットの選択へ渡さない");
    assert!(ui.menu_active());
    for screen in [8, 16] {
        let (mut ui, _l, _b) = new_ui();
        ui.was_connected = true;
        let mut g = Fake::on_screen(screen, 0);
        let o = g.step(&mut ui, &c, X);
        assert_eq!(
            (o.action, g.local_reads, g.stash_calls),
            (None, 0, 0),
            "screen {screen}"
        );
    }
}

#[test]
fn the_drawn_texts_use_delay_and_button_names() {
    let (mut ui, _l, b) = new_ui();
    let c = connected_facts();
    let mut g = Fake::on_screen(1, 0);
    g.step(&mut ui, &c, 0);
    assert_eq!(
        row_text(b, ROW_TL0),
        "接続しました。あなたは1Pです。（rollback・delay 1）"
    );
    assert_eq!(
        b.show() & SHOW_TL1,
        0,
        "つながった行の下に次にすることは出さない"
    );
    let mut g = Fake::on_match_screen(4);
    let (mut ui, _l, b) = new_ui();
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    open_settings(&mut g, &mut ui, b);
    let rows = menu_rows(b);
    assert!(
        rows.iter()
            .any(|l| l.contains("同期方式\u{3000}◀ rollback ▶")),
        "{rows:?}"
    );
    assert!(
        rows.iter().any(|l| l.contains("ディレイ\u{3000}◀ 1F ▶")),
        "{rows:?}"
    );
    assert!(
        rows.last()
            .is_some_and(|l| l.contains("決定") && l.contains("キャンセル"))
    );
}

#[test]
fn the_match_line_follows_the_frames() {
    let (mut ui, _l, b) = new_ui();
    assert_eq!(b.show() & SHOW_HUD, 0);
    let h = |rewound| HudFacts {
        latency: Some(1),
        rtt_ms: Some(33),
        rewound,
        recommend: Some(0),
        names: None,
        ..HudFacts::default()
    };
    ui.hud(true, h(Some(0)));
    assert_ne!(b.show() & SHOW_HUD, 0);
    assert_eq!(row_text(b, ROW_HUD), "Delay 1F (0F)  Ping 33ms  Rollback 0");
    ui.hud(true, h(Some(4)));
    ui.hud(true, h(Some(0)));
    assert_eq!(row_text(b, ROW_HUD), "Delay 1F (0F)  Ping 33ms  Rollback 4");
    for _ in 0..60 {
        ui.hud(true, h(Some(1)));
    }
    assert_eq!(row_text(b, ROW_HUD), "Delay 1F (0F)  Ping 33ms  Rollback 1");
    ui.hud(true, h(None));
    assert_eq!(row_text(b, ROW_HUD), "Delay 1F (0F)  Ping 33ms");
    assert!(!row_text(b, ROW_HUD).contains('*'));
    ui.hud(false, h(None));
    assert_eq!(b.show() & SHOW_HUD, 0);
}

#[test]
fn the_hud_shows_a_for_auto_and_the_select_row_starts_with_the_format() {
    let (mut ui, _l, b) = new_ui();
    let names = HudNames::of(Seat::P1, Name::new("own"), Name::new("peer"));
    let h = HudFacts {
        latency: Some(2),
        rtt_ms: Some(33),
        recommend: Some(2),
        names: Some(names),
        ..HudFacts::default()
    };
    ui.hud(true, h);
    assert_eq!(row_text(b, ROW_HUD), "Delay 2F (2F)  Ping 33ms");
    ui.hud(true, HudFacts { auto: true, ..h });
    assert_eq!(row_text(b, ROW_HUD), "Delay 2F (A)  Ping 33ms");
    ui.hud(
        true,
        HudFacts {
            latency: Some(3),
            ..h
        },
    );
    assert_eq!(row_text(b, ROW_HUD), "Delay 3F (2F)  Ping 33ms");
    ui.hud(
        true,
        HudFacts {
            auto: true,
            format: Some(Mode::Rollback),
            ..h
        },
    );
    assert_eq!(row_text(b, ROW_HUD), "rollback・Delay 2F (A)  Ping 33ms");
    assert_eq!(b.show() & (SHOW_HUD | SHOW_NAMES), SHOW_HUD | SHOW_NAMES);
    assert_eq!(row_text(b, ROW_NAME_L), "1P own");
    assert_eq!(row_text(b, ROW_NAME_R), "peer 2P");
    ui.hud(
        true,
        HudFacts {
            format: Some(Mode::Delay),
            ..h
        },
    );
    assert_eq!(row_text(b, ROW_HUD), "delay・Delay 2F (2F)  Ping 33ms");
    ui.hud(true, h);
    assert_eq!(row_text(b, ROW_HUD), "Delay 2F (2F)  Ping 33ms");
    ui.hud(false, HudFacts::default());
    assert_eq!(b.show() & (SHOW_HUD | SHOW_NAMES), 0);
}

#[test]
fn select_screen_and_settings_rows_render_to_preview_images() {
    use crate::overlay_win::{FONT_FACES, FONT_HEIGHT, FONT_SCALE, gdi_atlas};
    const W: u32 = 640;
    const H: u32 = 480;
    let atlas = gdi_atlas(&FONT_FACES, FONT_HEIGHT, FONT_SCALE).expect("GDI の文字の表");
    let gradient: Vec<u8> = (0..W * H)
        .flat_map(|i| {
            let (x, y) = (i % W, i / W);
            [(40 + x * 180 / W) as u8, (60 + y * 120 / H) as u8, 110]
        })
        .collect();
    let load = |var: &str| -> Option<Vec<u8>> {
        let path = std::env::var_os(var)?;
        let mut r = png::Decoder::new(std::io::Cursor::new(std::fs::read(path).ok()?))
            .read_info()
            .ok()?;
        let mut buf = vec![0u8; r.output_buffer_size()?];
        let info = r.next_frame(&mut buf).ok()?;
        (info.width == W
            && info.height == H
            && info.color_type == png::ColorType::Rgb
            && info.bit_depth == png::BitDepth::Eight)
            .then_some(buf)
    };
    let bg_select = load("HIGANR_PREVIEW_BG_SELECT").unwrap_or_else(|| gradient.clone());
    let bg_menu = load("HIGANR_PREVIEW_BG_MENU").unwrap_or_else(|| gradient.clone());
    let out_dir = std::env::var_os("HIGANR_PREVIEW_DIR").map(std::path::PathBuf::from);
    let stamp = format!(
        "{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let shot = |b: &Board, bg: &[u8], kind: &str| {
        let mut sheet = bg.to_vec();
        let mut quads = 0usize;
        draw_board(b, &atlas.spec, W, H, &mut |v| {
            quads += blit_quads(
                v,
                &atlas.texels,
                atlas.spec.tex_w,
                atlas.spec.tex_h,
                &mut sheet,
                W,
                H,
                0,
                0,
            );
        });
        assert!(quads > 0 && sheet != bg, "{kind}: 何も描かれていない");
        if let Some(dir) = &out_dir {
            std::fs::create_dir_all(dir).expect("プレビューのフォルダ");
            let path = dir.join(format!("u4_{kind}_{stamp}.png"));
            assert!(!path.exists(), "既存のファイルを上書きしない");
            let big = higanr_core::overlay::upscale_rgb(&sheet, W, H, 2);
            let png = higanr_core::shot::encode_png(W * 2, H * 2, &big).expect("PNG に符号化");
            std::fs::write(&path, png).expect("PNG を書く");
            println!("PNG: {}", path.display());
        }
    };
    let names = HudNames::of(Seat::P1, Name::new("Reimu-fan"), Name::new("Marisa-fan"));
    let facts_with = |latency, recommend, auto, format| HudFacts {
        latency: Some(latency),
        rtt_ms: Some(33),
        recommend,
        auto,
        format,
        names: Some(names),
        ..HudFacts::default()
    };
    // キャラセレクト（画面8）でホスト・ディレイはauto。名前の帯（上の左右）と左下の行を出す。左上の接続の行は出さない。
    let (mut ui, _l, b) = new_ui();
    let c = UiFacts {
        conn: Conn::Connected {
            seat: Seat::P1,
            host: true,
            shape: Some((Mode::Rollback, 2)),
            watch_off: false,
        },
        net: NetPhase::Open,
        ..facts()
    };
    let mut g = Fake::on_screen(8, 0);
    g.step(&mut ui, &c, 0);
    ui.hud(true, facts_with(2, Some(2), true, Some(Mode::Rollback)));
    assert_eq!(row_text(b, ROW_HUD), "rollback・Delay 2F (A)  Ping 33ms");
    assert_eq!(row_text(b, ROW_NAME_L), "1P Reimu-fan");
    assert_eq!(row_text(b, ROW_NAME_R), "Marisa-fan 2P");
    assert_eq!(
        b.show() & (SHOW_TL0 | SHOW_TL1),
        0,
        "キャラセレクトに左上の接続の行が出た（画面 8 から先は出さない）"
    );
    shot(b, &bg_select, "select_host_auto");
    let (mut ui, _l, b) = new_ui();
    let mut g = Fake::on_screen(8, 0);
    g.step(&mut ui, &c, 0);
    ui.hud(true, facts_with(3, Some(2), false, Some(Mode::Delay)));
    assert_eq!(row_text(b, ROW_HUD), "delay・Delay 3F (2F)  Ping 33ms");
    shot(b, &bg_select, "select_guest_manual");
    let (mut ui, _l, b) = new_ui();
    ui.hud(
        true,
        HudFacts {
            rewound: Some(1),
            ..facts_with(2, Some(2), true, None)
        },
    );
    assert_eq!(row_text(b, ROW_HUD), "Delay 2F (A)  Ping 33ms  Rollback 1");
    shot(b, &bg_select, "match_auto");
    let (mut ui, _l, b) = new_ui();
    let mut g = Fake::on_match_screen(4);
    let f = facts();
    g.step(&mut ui, &f, Z);
    g.step(&mut ui, &f, 0);
    open_settings(&mut g, &mut ui, b);
    let rows = menu_rows(b);
    assert!(
        rows.iter().any(|l| l == "> 同期方式\u{3000}◀ rollback ▶"),
        "{rows:?}"
    );
    assert!(
        rows.iter().any(|l| l == "  ディレイ\u{3000}◀ 1F ▶"),
        "{rows:?}"
    );
    shot(b, &bg_menu, "menu_cursor_on_format");
}

#[test]
fn update_notice_rows_render_to_preview_images() {
    use crate::overlay_win::{FONT_FACES, FONT_HEIGHT, FONT_SCALE, gdi_atlas};
    use higanr_core::overlay::Vertex;
    const W: u32 = 640;
    const H: u32 = 480;
    const COLORS: [(&str, u32); 3] = [
        ("green", 0xFF80_E0A0),
        ("red", 0xFFFF_5050),
        ("pink", 0xFFFF_9090),
    ];
    assert_eq!(
        COLORS[2].1,
        lay::COLOR_NOTICE,
        "既定の色の見本が定数とずれた"
    );
    let atlas = gdi_atlas(&FONT_FACES, FONT_HEIGHT, FONT_SCALE).expect("GDI の文字の表");
    let gradient: Vec<u8> = (0..W * H)
        .flat_map(|i| {
            let (x, y) = (i % W, i / W);
            [(40 + x * 180 / W) as u8, (60 + y * 120 / H) as u8, 110]
        })
        .collect();
    let load = |var: &str| -> Option<Vec<u8>> {
        let path = std::env::var_os(var)?;
        let mut r = png::Decoder::new(std::io::Cursor::new(std::fs::read(path).ok()?))
            .read_info()
            .ok()?;
        let mut buf = vec![0u8; r.output_buffer_size()?];
        let info = r.next_frame(&mut buf).ok()?;
        (info.width == W
            && info.height == H
            && info.color_type == png::ColorType::Rgb
            && info.bit_depth == png::BitDepth::Eight)
            .then_some(buf)
    };
    let bg_menu = load("HIGANR_PREVIEW_BG_MENU").unwrap_or_else(|| gradient.clone());
    let bg_end = load("HIGANR_PREVIEW_BG_END").unwrap_or_else(|| gradient.clone());
    let out_dir = std::env::var_os("HIGANR_PREVIEW_DIR").map(std::path::PathBuf::from);
    let stamp = format!(
        "{}_{}",
        higanr_core::log_days::utc_stamp(std::time::SystemTime::now()),
        std::process::id()
    );
    let write = |name: &str, w: u32, h: u32, rgb: &[u8]| {
        if let Some(dir) = &out_dir {
            std::fs::create_dir_all(dir).expect("プレビューのフォルダ");
            let path = dir.join(format!("update_notice_{name}_{stamp}.png"));
            assert!(!path.exists(), "既存のファイルを上書きしない");
            let big = higanr_core::overlay::upscale_rgb(rgb, w, h, 2);
            let png = higanr_core::shot::encode_png(w * 2, h * 2, &big).expect("PNG に符号化");
            std::fs::write(&path, png).expect("PNG を書く");
            println!("PNG: {}", path.display());
        }
    };
    // 色だけ差し替えて描く。戻り値: （絵, 知らせの文字のyの上端, 下端）
    let render = |b: &Board, bg: &[u8], color: u32| {
        let mut sheet = bg.to_vec();
        let (mut replaced, mut y0, mut y1) = (0usize, f32::MAX, f32::MIN);
        draw_board(b, &atlas.spec, W, H, &mut |v| {
            let mut v: Vec<Vertex> = v.to_vec();
            for p in &mut v {
                if p.color == lay::COLOR_NOTICE {
                    p.color = color;
                    replaced += 1;
                    y0 = y0.min(p.y);
                    y1 = y1.max(p.y);
                }
            }
            blit_quads(
                &v,
                &atlas.texels,
                atlas.spec.tex_w,
                atlas.spec.tex_h,
                &mut sheet,
                W,
                H,
                0,
                0,
            );
        });
        assert!(replaced > 0 && sheet != bg, "知らせの頂点が描かれていない");
        (sheet, y0, y1)
    };
    let scene = |kind: &str, b: &Board, bg: &[u8]| {
        let mut strips: Vec<u8> = Vec::new();
        let mut strip_h = 0;
        for (name, color) in COLORS {
            let (sheet, y0, y1) = render(b, bg, color);
            write(&format!("{kind}_{name}"), W, H, &sheet);
            // 色を比べるための絵。知らせの上下に30画素ずつ足した帯を3色分縦に並べる。
            let top = (y0 as i64 - 30).clamp(0, H as i64 - 1) as u32;
            let bottom = ((y1 as i64 + 30).clamp(1, H as i64) as u32).max(top + 1);
            strip_h = bottom - top;
            strips.extend_from_slice(&sheet[(top * W * 3) as usize..(bottom * W * 3) as usize]);
        }
        write(&format!("{kind}_compare"), W, strip_h * 3, &strips);
    };
    // 場面 (a): ネット対戦メニューの一番下。
    let (mut ui, b) = update_ui(BUILD);
    news_is_out(Found::Newer(higanr_core::update_notice::Version::new(
        1, 2, 2,
    )));
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), 0);
    open_the_menu(&mut g, &mut ui, &facts());
    g.step(&mut ui, &facts(), 0);
    let rows = menu_rows(b);
    let n = rows.len();
    assert_eq!(
        rows[n - 2],
        "新しいバージョンがリリースされています（v1.2.2）"
    );
    assert_eq!(row_style(b, n - 1), RowStyle::Notice);
    scene("menu", b, &bg_menu);
    // 場面 (b): 接続中のマッチ終了時のメニュー。名前の帯もある。
    let (mut ui, b) = update_ui(BUILD);
    let mut g = Fake::on_screen(8, 0);
    g.scenes = (SCENE_MATCH, 0);
    g.end_menu = true;
    g.step(&mut ui, &linked(true), 0);
    let names = HudNames::of(Seat::P1, Name::new("Reimu-fan"), Name::new("Marisa-fan"));
    ui.hud(
        true,
        HudFacts {
            latency: Some(2),
            rtt_ms: Some(33),
            recommend: Some(2),
            names: Some(names),
            ..HudFacts::default()
        },
    );
    assert_eq!(b.show() & SHOW_UPDATE, SHOW_UPDATE);
    assert_eq!(b.show() & SHOW_NAMES, SHOW_NAMES);
    assert_eq!(
        row_text(b, ROW_UPD0),
        "新しいバージョンがリリースされています（v1.2.2）"
    );
    scene("end", b, &bg_end);
}

#[test]
fn the_connected_line_stops_at_the_difficulty_screen_and_other_lines_stay() {
    const CONNECTED: &str = "接続しました。あなたは1Pです。（rollback・delay 1）";
    let c = connected_facts();
    let shown = |b: &Board| b.show() & (SHOW_TL0 | SHOW_TL1) != 0;
    for screen in [6, 7] {
        let (mut ui, _l, b) = new_ui();
        let mut g = Fake::on_screen(screen, 0);
        g.step(&mut ui, &c, 0);
        assert_eq!(row_text(b, ROW_TL0), CONNECTED, "画面 {screen} で出ない");
    }
    let (mut ui, _l, b) = new_ui();
    let mut g7 = Fake::on_screen(7, 0);
    g7.step(&mut ui, &c, 0);
    assert_eq!(row_text(b, ROW_TL0), CONNECTED, "画面 7 で出ない");
    let mut g8 = Fake::on_screen(8, 0);
    g8.step(&mut ui, &c, 0);
    assert!(!shown(b), "画面 7 から 8 へ移っても左上の行が残った");
    let (mut ui, _l, b) = new_ui();
    let mut g16 = Fake::on_screen(16, 0);
    g16.step(&mut ui, &c, 0);
    assert!(!shown(b), "画面 16 で左上の行が出た");
    let (mut ui, _l, b) = new_ui();
    let mut g7 = Fake::on_screen(7, 0);
    g7.step(&mut ui, &c, 0);
    assert!(shown(b), "画面 7 で出ていない（前提）");
    let mut m = Fake::on_match_screen(0);
    m.scenes = (2, 0);
    m.step(&mut ui, &c, 0);
    assert!(!shown(b), "試合の場面に左上の行が残った");
    let mut g8 = Fake::on_screen(8, 0);
    g8.step(&mut ui, &c, 0);
    assert!(!shown(b), "試合から戻った画面 8 で左上の行が出た");
    let (mut ui, _l, b) = new_ui();
    let mut g8 = Fake::on_screen(8, 0);
    g8.step(&mut ui, &found_facts(false), 0);
    assert!(
        row_text(b, ROW_TL0).starts_with("相手が見つかりました"),
        "{}",
        row_text(b, ROW_TL0)
    );
    let (mut ui, link, b) = new_ui();
    link.publish(&Note {
        seq: 1,
        event: Event::RoomWaiting,
        state: CodeState::SpectateWaiting,
        room: higanr_core::net_menu::sanitize_room("Synth", |_| true),
        since: 1_000_000 - 61,
        ..Note::default()
    });
    let mut g8 = Fake::on_screen(8, 0);
    g8.step(&mut ui, &facts(), 0);
    assert_ne!(b.show() & SHOW_WAIT, 0, "観戦者の待ちの行が画面 8 で消えた");
}

pub(super) fn spec() -> AtlasSpec {
    AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap()
}

#[test]
fn leaving_the_menu_scene_closes_the_menu() {
    let (mut ui, _l, b) = new_ui();
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    assert!(ui.menu_active());
    g.scenes = (2, 0);
    assert_eq!(g.step(&mut ui, &facts(), 0), UiOut::default());
    assert!(!ui.menu_active());
    assert_eq!(b.show() & SHOW_MENU, 0);
    let mut g = Fake::on_match_screen(4);
    let (mut ui, _l, _b) = new_ui();
    g.step(&mut ui, &facts(), Z);
    assert!(ui.menu_active());
    g.view.as_mut().unwrap().screen = 1;
    assert_eq!(g.step(&mut ui, &facts(), 0), UiOut::default());
    assert!(!ui.menu_active());
}

fn code_play_config() -> crate::netplay::Config {
    crate::netplay::Config {
        check: crate::netplay::CheckSource::InputDigest,
        require_net_selection: true,
        ..crate::netplay::Config::default()
    }
}

fn pair_link_cfg(peer_port: u16, nonce: u64) -> higanr_core::link::Config {
    higanr_core::link::Config::single(
        higanr_core::handshake::Config {
            session_id: 9,
            role_nonce: nonce,
            latency: 2,
            name: higanr_core::handshake::Name::new("t"),
            host_seat: Seat::P1,
        },
        higanr_core::auth::Secret([5; 16]),
        std::net::SocketAddr::from(([127, 0, 0, 1], peer_port)),
        higanr_core::seal::KeySeed([0x4B; 32]),
    )
}

#[test]
fn pasting_while_the_menu_holds_screen_six_connects_and_closes_the_menu() {
    use crate::netplay::fake::{FRAME_US, FakeNet};
    use crate::netplay::{LinkSlot, Phase};
    let (a, b) = (
        std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
        std::net::SocketAddr::from(([127, 0, 0, 1], 2)),
    );
    let (mut na, mut nb, clock) = FakeNet::pair(a, b, 1_000);
    let (slot_a, slot_b) = (Arc::new(LinkSlot::new()), Arc::new(LinkSlot::new()));
    let cfg = code_play_config();
    let mut np_a = NetPlay::with_code_slot(Arc::clone(&slot_a), cfg, &mut na);
    let mut np_b = NetPlay::with_code_slot(Arc::clone(&slot_b), cfg, &mut nb);
    let (mut ui, _link, _board) = new_ui();
    let mut g = Fake::on_match_screen(4);
    let mut at = clock.get();
    let mut tick = |g: &mut Fake,
                    ui: &mut NetUi,
                    np_a: &mut NetPlay,
                    np_b: &mut NetPlay,
                    w: u16|
     -> (Action, UiOut) {
        clock.set(clock.get().max(at));
        let r = g.step_net(ui, np_a, &mut na, w);
        clock.set(clock.get().max(at + FRAME_US / 2));
        np_b.tend(&mut nb);
        at += FRAME_US;
        r
    };
    let (act, _) = tick(&mut g, &mut ui, &mut np_a, &mut np_b, Z);
    assert_eq!(act, Action::Menu);
    assert!(ui.menu_active());
    assert_eq!(g.feeds, vec![[0, 0, 0]]);
    slot_a.offer(pair_link_cfg(2, 0xF000));
    slot_b.offer(pair_link_cfg(1, 1));
    let mut connected_at = None;
    for t in 0..250u32 {
        let (act, _) = tick(&mut g, &mut ui, &mut np_a, &mut np_b, 0);
        assert_eq!(
            act,
            Action::Menu,
            "tick {t}: 画面 6 でメニューが握っていない tick がある"
        );
        if connected_at.is_none() && matches!(np_a.ui_conn(0).0, Conn::Connected { .. }) {
            connected_at = Some(t);
        }
        if connected_at.is_some_and(|c| t >= c + 6) {
            break;
        }
    }
    let c = connected_at.expect("貼った後、画面 6 のメニューを開いたままでつながらない");
    assert_eq!(np_a.phase(), Phase::Selecting, "手入れが繋がりを見ていない");
    assert!(slot_a.is_connected(), "見張りへ繋がったと知らせていない");
    assert!(
        !ui.menu_active(),
        "つながった後（{c} tick 目）もメニューが閉じない"
    );
    assert!(g.feeds.len() > 6);
    // 画面7（難易度。ネット対戦の選択の画面）でキャンセルすると確認の枠が出る。枠の間は毎tickメニューが入力を占有する。
    // このとき場面ごとの判断（`dispatch`の`menu_tick`）まで呼ぶと同じtickにfeedが2回になる。偽のゲームの`feed`はそれをassertで見つける。
    g.view = Some(MenuView {
        screen: 7,
        sub: 1,
        trans: 0,
        cursor: 0,
        ..MenuView::default()
    });
    let (act, _) = tick(&mut g, &mut ui, &mut np_a, &mut np_b, X);
    assert_eq!(act, Action::Menu, "画面 7 の取消を握っていない");
    assert!(ui.menu_active(), "確かめの枠が開かない");
    assert_eq!(g.last_feed(), Some([0, 0, 0]));
    for _ in 0..5 {
        let (act, _) = tick(&mut g, &mut ui, &mut np_a, &mut np_b, 0);
        assert_eq!(act, Action::Menu, "確かめの枠の間は握り続ける");
        assert_eq!(g.last_feed(), Some([0, 0, 0]));
    }
    assert!(ui.menu_active());
}

/// 接続できないときの左上の警告（最大5行）がどの文になるかをネットワーク種別の組み合わせごとにセッションを動かして検証する。
/// 表の列: 自分のポートが宛先ごとに変わるか（`None` = 不明）, 自分のUPnP, 相手のコードのフラグ（`None` = 読んでいない）, 出る行
#[test]
fn a_timed_out_handshake_turns_the_corner_into_warn_rows_chosen_by_the_nat_marks_until_it_connects()
{
    use crate::netplay::LinkSlot;
    use crate::netplay::fake::FakeNet;
    use higanr_core::nat::{NatMark, Symmetry};
    const F1: &[&str] = &[
        "接続失敗：",
        "不明な原因で相手からのUDPパケットが届きません。",
        "iniをdetail=1にして再度試し、zipにしたlogsフォルダを添えて開発者に伝えてください。",
        "（README「接続できないとき」1）",
    ];
    const F2: &[&str] = &[
        "接続失敗：",
        "相手がシンメトリックNATであり、こちらはUPnPが使用不可です。",
        "ルーターのUPnPをオンにするか、ポート開放してください。",
        "（README「接続できないとき」2）",
    ];
    const F3: &[&str] = &[
        "接続失敗：",
        "こちらがシンメトリックNATです。",
        "相手側のポート開放が必要です。",
        "相手もシンメトリックNATなら通信できません。",
        "（README「接続できないとき」3）",
    ];
    const F4: &[&str] = &[
        "接続不可：",
        "こちらも相手もシンメトリックNATのため、直接接続できません。",
        "（README「接続できないとき」4）",
    ];
    let mark = |symmetry, upnp| Some(NatMark { symmetry, upnp });
    let read = |b: &Board, i: usize| {
        let mut buf = [0u8; MAX_TEXT_UTF8];
        b.read_row(i, &mut buf).map(|(t, s)| (t.to_string(), s))
    };
    let rows = [
        (SHOW_TL0, ROW_TL0),
        (SHOW_TL1, ROW_TL1),
        (SHOW_TL2, ROW_TL2),
        (SHOW_TL3, ROW_TL3),
        (SHOW_TL4, ROW_TL4),
    ];
    let all_rows = SHOW_TL0 | SHOW_TL1 | SHOW_TL2 | SHOW_TL3 | SHOW_TL4;
    type Case = (Option<bool>, bool, Option<NatMark>, &'static [&'static str]);
    let cases: [Case; 8] = [
        (None, false, None, F1),
        (Some(false), false, mark(Symmetry::No, false), F1),
        (Some(true), false, None, F3),
        (Some(true), false, mark(Symmetry::No, false), F3),
        (Some(false), false, mark(Symmetry::Yes, false), F2),
        (Some(false), true, mark(Symmetry::Yes, false), F1),
        (Some(true), true, mark(Symmetry::Yes, false), F1),
        (Some(true), false, mark(Symmetry::Yes, false), F4),
    ];
    for (varies, upnp, peer, want) in cases {
        let tag = format!("自分 varies={varies:?} upnp={upnp} / 相手 {peer:?}");
        let early = want == F4;
        let (a, b) = (
            std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            std::net::SocketAddr::from(([127, 0, 0, 1], 2)),
        );
        let (mut na, mut nb, clock) = FakeNet::pair(a, b, 1_000);
        na.varies = varies;
        na.upnp = upnp;
        let (slot_a, slot_b) = (Arc::new(LinkSlot::new()), Arc::new(LinkSlot::new()));
        let cfg = code_play_config();
        let mut np_a = NetPlay::with_code_slot(Arc::clone(&slot_a), cfg, &mut na);
        let mut np_b = NetPlay::with_code_slot(Arc::clone(&slot_b), cfg, &mut nb);
        let (mut ui, link, board) = new_ui();
        let (head, tail) = Note::edges_of("AbCdEfGh");
        link.publish(&Note {
            seq: 1,
            event: higanr_core::net_menu::Event::Made,
            state: higanr_core::net_menu::CodeState::Linking,
            code_len: 8,
            head,
            tail,
            since: 1_000_000 - 42,
            ..Note::default()
        });
        let mut g = Fake::on_screen(7, 0);
        slot_a.set_peer_nat(peer);
        slot_a.offer(pair_link_cfg(2, 0xF000));
        let step = |g: &mut Fake, ui: &mut NetUi, np: &mut NetPlay, na: &mut FakeNet, us: u64| {
            clock.set(clock.get() + us);
            g.step_net(ui, np, na, 0)
        };
        for _ in 0..50 {
            step(&mut g, &mut ui, &mut np_a, &mut na, 100_000);
        }
        assert_eq!(np_a.restarts().count, 0, "{tag}: 5 秒で作り直した");
        if early {
            // 両方が直接接続できない型と分かったので作り直しを待たずに出す。接続の手順は止めない（セッションは動き続ける）。
            assert_eq!(board.show() & SHOW_WAIT, 0, "{tag}");
            assert_eq!(
                board.show() & all_rows,
                SHOW_TL0 | SHOW_TL1 | SHOW_TL2,
                "{tag}"
            );
            assert_eq!(
                read(board, ROW_TL0).map(|r| r.0).as_deref(),
                Some(F4[0]),
                "{tag}"
            );
        } else {
            assert_ne!(board.show() & SHOW_WAIT, 0, "{tag}");
            assert_eq!(board.show() & all_rows, 0, "{tag}");
            assert_eq!(
                read(board, ROW_WAIT),
                Some((
                    "接続コードで待機中 0:42 残り 29:18".to_string(),
                    RowStyle::Normal
                )),
                "{tag}"
            );
        }
        let mut t = 0;
        while np_a.restarts().count == 0 && t < 300 {
            step(&mut g, &mut ui, &mut np_a, &mut na, 100_000);
            t += 1;
        }
        assert_eq!(np_a.restarts().count, 1, "{tag}: 作り直さない");
        step(&mut g, &mut ui, &mut np_a, &mut na, 100_000);
        assert_eq!(board.show() & SHOW_WAIT, 0, "{tag}: 帯の 1 行が残った");
        let want_mask = rows.iter().take(want.len()).fold(0, |m, (bit, _)| m | bit);
        assert_eq!(board.show() & all_rows, want_mask, "{tag}");
        for (i, w) in want.iter().enumerate() {
            assert_eq!(
                read(board, rows[i].1),
                Some((w.to_string(), RowStyle::Warn)),
                "{tag}: {} 行目",
                i + 1
            );
        }
        slot_b.offer(pair_link_cfg(1, 1));
        let mut connected = false;
        for _ in 0..600 {
            step(&mut g, &mut ui, &mut np_a, &mut na, FRAME_US_FOR_TEST);
            np_b.tend(&mut nb);
            if matches!(np_a.ui_conn(0).0, Conn::Connected { .. }) {
                connected = true;
                break;
            }
        }
        assert!(connected, "{tag}: 相手が動き出してもつながらない");
        step(&mut g, &mut ui, &mut np_a, &mut na, FRAME_US_FOR_TEST);
        let (t0, s0) = read(board, ROW_TL0).unwrap_or_default();
        assert!(t0.starts_with("接続しました"), "{tag}: {t0}");
        assert_eq!(s0, RowStyle::Normal, "{tag}");
        assert_eq!(
            board.show() & (SHOW_TL1 | SHOW_TL2 | SHOW_TL3 | SHOW_TL4),
            0,
            "{tag}: 警告の続きの行が残った"
        );
        assert_eq!(board.show() & SHOW_WAIT, 0);
    }
    // 待つのを取りやめた後（監視の処理の状態は`Idle`）は古い接続の失敗の情報（`Some(stall)`）が残っていても何も出さない。
    let (mut ui, link, board) = new_ui();
    link.publish(&Note {
        seq: 1,
        state: higanr_core::net_menu::CodeState::Idle,
        event: higanr_core::net_menu::Event::Cancelled,
        since: 1_000_000 - 42,
        ..Note::default()
    });
    let mut g = Fake::on_screen(7, 0);
    let stale = UiFacts {
        stall: Some(higanr_core::net_menu::Stall {
            why: higanr_core::net_menu::StallWhy::NothingReceived,
            fail: higanr_core::nat::FailKind::BothSymmetric,
        }),
        ..facts()
    };
    g.step(&mut ui, &stale, 0);
    assert_eq!(
        board.show() & (SHOW_WAIT | all_rows),
        0,
        "取りやめた後にも左上の行が残った"
    );
}

#[test]
fn cancelling_a_stalled_wait_does_not_leave_a_false_warning_for_the_next_wait() {
    use crate::netplay::LinkSlot;
    use crate::netplay::fake::FakeNet;
    use higanr_core::candidate::Candidates;
    use higanr_core::net_menu::{CodeState, Event};
    for (linking, fresh, ev) in [
        (CodeState::Linking, CodeState::Offered, Event::Made),
        (
            CodeState::RoomLinking,
            CodeState::RoomWaiting,
            Event::RoomPeer,
        ),
    ] {
        let (a, b) = (
            std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            std::net::SocketAddr::from(([127, 0, 0, 1], 2)),
        );
        let (mut na, _nb, clock) = FakeNet::pair(a, b, 1_000);
        let slot_a = Arc::new(LinkSlot::new());
        let mut np_a = NetPlay::with_code_slot(Arc::clone(&slot_a), code_play_config(), &mut na);
        let (mut ui, link, board) = new_ui();
        let note = |state: CodeState, event: Event, seq: u32| Note {
            seq,
            event,
            state,
            since: 1_000_000 - 42,
            ..Note::default()
        };
        link.publish(&note(linking, ev, 1));
        let mut g = Fake::on_screen(7, 0);
        slot_a.offer(pair_link_cfg(2, 0xF000));
        let step = |g: &mut Fake, ui: &mut NetUi, np: &mut NetPlay, na: &mut FakeNet, us: u64| {
            clock.set(clock.get() + us);
            g.step_net(ui, np, na, 0)
        };
        let mut t = 0;
        while np_a.restarts().count == 0 && t < 300 {
            step(&mut g, &mut ui, &mut np_a, &mut na, 100_000);
            t += 1;
        }
        assert_eq!(np_a.restarts().count, 1, "{linking:?}: 作り直さない");
        step(&mut g, &mut ui, &mut np_a, &mut na, 100_000);
        assert_eq!(
            board.show() & (SHOW_TL0 | SHOW_TL1),
            SHOW_TL0 | SHOW_TL1,
            "{linking:?}: 取りやめる前の 2 行が出ない"
        );
        link.publish(&note(CodeState::Idle, Event::Cancelled, 2));
        slot_a.offer(higanr_core::link::Config {
            peers: Candidates::EMPTY,
            ..pair_link_cfg(2, 0xF001)
        });
        for _ in 0..250 {
            step(&mut g, &mut ui, &mut np_a, &mut na, 100_000);
        }
        assert_eq!(
            np_a.restarts().count,
            0,
            "{linking:?}: 候補の無いセッションの作り直しが数えられる"
        );
        link.publish(&Note {
            since: 1_000_000,
            ..note(fresh, ev, 3)
        });
        for _ in 0..3 {
            step(&mut g, &mut ui, &mut np_a, &mut na, 100_000);
        }
        assert_ne!(board.show() & SHOW_WAIT, 0, "{fresh:?}: 帯の 1 行が出ない");
        assert_eq!(
            board.show() & (SHOW_TL0 | SHOW_TL1),
            0,
            "{fresh:?}: 偽の警告の 2 行が出た"
        );
    }
}

const FRAME_US_FOR_TEST: u64 = crate::netplay::fake::FRAME_US;

// ================= 対戦の成立（READY）=================

fn found_facts(ready: bool) -> UiFacts {
    UiFacts {
        conn: Conn::Found {
            seat: Seat::P1,
            shape: Some((Mode::Rollback, 1)),
            ready,
            left_secs: 599,
        },
        net: NetPhase::Open,
        ..facts()
    }
}

#[test]
fn the_side_with_the_menu_open_when_found_has_chosen_and_waits() {
    let (mut ui, _l, b) = new_ui();
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    assert!(ui.menu_active());
    let o = g.step(&mut ui, &found_facts(false), 0);
    assert!(o.ready, "メニューを開いていた側は選んだ");
    assert_eq!(ui.stats().readies, 1);
    let o = g.step(&mut ui, &found_facts(true), 0);
    assert!(!o.ready, "2 度頼まない");
    assert!(!ui.menu_active(), "メニューは閉じる");
    let before = g.feeds.len();
    for w in [DOWN, 0, UP, 0, Z, 0, 0x0004, 0] {
        let o = g.step(&mut ui, &found_facts(true), w);
        assert_eq!(o.action, Some(Action::Menu));
        assert!(!o.ready);
    }
    assert!(
        g.feeds[before..].iter().all(|f| *f == [0, 0, 0]),
        "待っている間に語が流れた: {:?}",
        &g.feeds[before..]
    );
    assert_eq!(ui.stats().readies, 1);
    assert_eq!(
        row_text(b, ROW_TL0),
        "相手が「妖怪 対 妖怪」を選ぶのを待っています（閉じるまで 9:59）"
    );
    g.step(&mut ui, &found_facts(true), X);
    assert!(ui.menu_active());
    assert_eq!(row_text(b, 0), "対戦から抜けますか？");
    g.step(&mut ui, &found_facts(true), 0);
    g.step(&mut ui, &found_facts(true), UP);
    g.step(&mut ui, &found_facts(true), 0);
    let o = g.step(&mut ui, &found_facts(true), Z);
    assert!(o.leave, "はい: 抜ける");
}

#[test]
fn a_side_elsewhere_when_found_keeps_playing_until_it_chooses() {
    let (mut ui, _l, b) = new_ui();
    let mut title = Fake::on_screen(1, 0);
    let o = title.step(&mut ui, &found_facts(false), 0);
    assert!(!o.ready, "別の画面にいた側は選んでいない");
    assert_eq!(
        row_text(b, ROW_TL0),
        "相手が見つかりました（閉じるまで 9:59）"
    );
    assert_eq!(row_text(b, ROW_TL1), "「妖怪 対 妖怪」を選んでください。");
    let mut story = Fake::on_match_screen(0);
    story.scenes = (2, 0);
    assert_eq!(
        story.step(&mut ui, &found_facts(false), Z),
        UiOut::default()
    );
    assert_ne!(b.show() & SHOW_TL0, 0);
    assert_eq!((story.local_reads, story.feeds.len()), (0, 0));
    for screen in [7, 8, 16] {
        let mut g = Fake::on_screen(screen, 0);
        for w in [Z, 0, X, 0] {
            let o = g.step(&mut ui, &found_facts(false), w);
            assert_eq!(o, UiOut::default(), "screen {screen}");
        }
        assert_eq!(
            (g.local_reads, g.stash_calls, g.feeds.len()),
            (0, 0, 0),
            "screen {screen}"
        );
    }
    let mut g = Fake::on_match_screen(0);
    g.step(&mut ui, &found_facts(false), Z);
    g.step(&mut ui, &found_facts(false), 0);
    g.step(&mut ui, &found_facts(false), X);
    assert_eq!(g.feeds, vec![[Z, 0, Z], [0, 0, 0], [X, 0, X]]);
    assert!(
        !ui.menu_active(),
        "取消で確かめの枠を出さない（まだ選んでいない）"
    );
    assert_eq!(ui.stats().readies, 0);
    let mut g = Fake::on_match_screen(4);
    let o = g.step(&mut ui, &found_facts(false), Z);
    assert!(o.ready);
    assert_eq!(g.feeds, vec![[0, 0, 0]], "決定が漏れた");
    assert!(!ui.menu_active());
    assert_eq!((ui.stats().readies, ui.stats().opened), (1, 0));
}

#[test]
fn the_found_moment_with_the_menu_closed_does_not_choose() {
    let (mut ui, _l, _b) = new_ui();
    let mut g = Fake::on_match_screen(2);
    g.step(&mut ui, &facts(), 0);
    let o = g.step(&mut ui, &found_facts(false), 0);
    assert!(!o.ready);
    assert_eq!(ui.stats().readies, 0);
}

#[test]
fn the_unmatched_reason_is_shown_on_every_scene() {
    for (why, want) in [
        (
            NoMatch::TimedOut,
            "対戦が始まらないまま10分たったので、接続を閉じました。",
        ),
        (
            NoMatch::PeerHasNoGate,
            "相手のHiganRToolが古いか、ゲーム内のメニューを使っていないので接続を閉じました。",
        ),
        (
            NoMatch::PeerLeft,
            "相手が対戦を始めないまま抜けたので、接続を閉じました。",
        ),
    ] {
        let unmatched = UiFacts {
            conn: Conn::Unmatched(why),
            net: NetPhase::Open,
            ..facts()
        };
        for scenes in [(2u32, 0u32), (SCENE_MENU, 0)] {
            let (mut ui, _l, b) = new_ui();
            let mut g = Fake::on_screen(1, 0);
            g.scenes = scenes;
            g.step(&mut ui, &unmatched, 0);
            assert_ne!(b.show() & SHOW_TL0, 0, "{why:?} {scenes:?}");
            assert_eq!(row_text(b, ROW_TL0), want, "{why:?} {scenes:?}");
            assert_eq!(row_text(b, ROW_TL1), T_AGAIN.ja, "{why:?} {scenes:?}");
        }
    }
}

#[test]
fn a_closing_reason_in_a_match_goes_away_after_thirty_seconds_and_comes_back_after_it() {
    let at = |now: u64| UiFacts {
        conn: Conn::Unmatched(NoMatch::PeerLeft),
        net: NetPhase::Open,
        now,
        ..facts()
    };
    let rows = SHOW_TL0 | SHOW_TL1;
    let (mut ui, _l, b) = new_ui();
    let mut g = Fake::on_screen(1, 0);
    g.scenes = (SCENE_MATCH, 0);
    let t0 = 1_000_000;
    g.step(&mut ui, &at(t0), 0);
    assert_eq!(b.show() & rows, rows);
    g.step(&mut ui, &at(t0 + MATCH_WARN_SECS - 1), 0);
    assert_eq!(b.show() & rows, rows, "30秒より前に消えた");
    g.step(&mut ui, &at(t0 + MATCH_WARN_SECS), 0);
    assert_eq!(b.show() & rows, 0, "30秒たっても消えない");
    g.scenes = (SCENE_MENU, 0);
    g.step(&mut ui, &at(t0 + 100), 0);
    assert_eq!(b.show() & rows, rows, "試合を出ても出ない");
    assert_eq!(
        row_text(b, ROW_TL0),
        "相手が対戦を始めないまま抜けたので、接続を閉じました。"
    );
    // 次の試合の始まりでまた30秒出す。
    g.scenes = (SCENE_MATCH, 0);
    g.step(&mut ui, &at(t0 + 200), 0);
    assert_eq!(b.show() & rows, rows, "次の試合の頭で出ない");
    g.step(&mut ui, &at(t0 + 200 + MATCH_WARN_SECS), 0);
    assert_eq!(b.show() & rows, 0);
}

#[test]
fn the_cannot_connect_block_in_a_match_goes_away_after_thirty_seconds() {
    use higanr_core::net_menu::{CodeState, Event, Stall, StallWhy};
    let (mut ui, link, b) = new_ui();
    link.publish(&Note {
        seq: 1,
        state: CodeState::RoomLinking,
        event: Event::RoomPeer,
        since: 1_000_000 - 42,
        ..Note::default()
    });
    let at = |now: u64| UiFacts {
        stall: Some(Stall {
            why: StallWhy::NothingReceived,
            fail: higanr_core::nat::FailKind::BothSymmetric,
        }),
        net: NetPhase::Open,
        now,
        ..facts()
    };
    let mut g = Fake::on_screen(1, 0);
    g.scenes = (SCENE_MATCH, 0);
    let t0 = 1_000_000;
    g.step(&mut ui, &at(t0), 0);
    assert_ne!(b.show() & SHOW_TL0, 0, "警告が出ていない");
    assert_eq!(row_style(b, ROW_TL0), RowStyle::Warn);
    g.step(&mut ui, &at(t0 + MATCH_WARN_SECS - 1), 0);
    assert_ne!(b.show() & SHOW_TL0, 0, "30秒より前に消えた");
    g.step(&mut ui, &at(t0 + MATCH_WARN_SECS), 0);
    let all = TL_ROWS.iter().fold(0, |m, (bit, _)| m | bit);
    assert_eq!(b.show() & (all | SHOW_WAIT), 0, "30秒たっても消えない");
}

#[test]
fn the_desync_lines_and_the_waiting_line_stay_in_a_match_past_thirty_seconds() {
    let desynced = |now: u64| UiFacts {
        conn: Conn::Desynced,
        net: NetPhase::Open,
        now,
        ..facts()
    };
    let (mut ui, _l, b) = new_ui();
    let mut g = Fake::on_screen(1, 0);
    g.scenes = (SCENE_MATCH, 0);
    let t0 = 1_000_000;
    for t in [t0, t0 + MATCH_WARN_SECS, t0 + 10 * MATCH_WARN_SECS] {
        g.step(&mut ui, &desynced(t), 0);
        assert_ne!(b.show() & SHOW_TL0, 0, "同期ズレの行が {t} で消えた");
    }
    // ルームで待つ間の1行（警告ではない）も残す。
    let (mut ui, link, b) = new_ui();
    link.publish(&Note {
        seq: 1,
        state: higanr_core::net_menu::CodeState::RoomWaiting,
        since: 1_000_000 - 42,
        ..Note::default()
    });
    let mut g = Fake::on_screen(1, 0);
    g.scenes = (SCENE_MATCH, 0);
    for t in [t0, t0 + 10 * MATCH_WARN_SECS] {
        let f = UiFacts {
            net: NetPhase::Open,
            now: t,
            ..facts()
        };
        g.step(&mut ui, &f, 0);
        assert_ne!(b.show() & SHOW_WAIT, 0, "待つ間の行が {t} で消えた");
    }
}

#[test]
fn the_other_version_line_is_shown_on_every_scene() {
    let other = UiFacts {
        conn: Conn::OtherVersion { theirs: 0 },
        net: NetPhase::Open,
        ..facts()
    };
    let want = format!(
        "相手とHiganRToolのバージョンが違います（自分 {}・相手 0）。",
        higanr_core::wire::PROTO_VER
    );
    for scenes in [(2u32, 0u32), (SCENE_MENU, 0)] {
        let (mut ui, _l, b) = new_ui();
        let mut g = Fake::on_screen(1, 0);
        g.scenes = scenes;
        g.step(&mut ui, &other, 0);
        assert_ne!(b.show() & SHOW_TL0, 0, "{scenes:?}");
        assert_eq!(row_text(b, ROW_TL0), want, "{scenes:?}");
        assert_eq!(
            row_text(b, ROW_TL1),
            "相手と同じzipのHiganRToolを使ってください。",
            "{scenes:?}"
        );
    }
}

/// 2台をつないで動かす検査の用意（偽のネットワーク・偽のゲーム・メニュー）。
/// AはMatchの画面で入口のメニューを開いて待つ側。Bは別の画面にいる側。
struct Rig {
    na: crate::netplay::fake::FakeNet,
    nb: crate::netplay::fake::FakeNet,
    clock: std::rc::Rc<std::cell::Cell<u64>>,
    np_a: NetPlay,
    np_b: NetPlay,
    ui_a: NetUi,
    ui_b: NetUi,
    ga: Fake,
    gb: Fake,
    slot_a: Arc<crate::netplay::LinkSlot>,
    slot_b: Arc<crate::netplay::LinkSlot>,
}

type RigOut = (Action, UiOut, Action, UiOut);

impl Rig {
    fn new(gate: bool, ga: Fake, gb: Fake) -> Rig {
        Rig::new_sides(gate, gate, ga, gb)
    }

    /// ゲート（両者が「妖怪 対 妖怪」を選ぶまで対戦を始めない仕組み）の有無を台ごとに決める。
    /// ゲートのない台は古いバージョンの`code_side = game`か同じバージョンの`offer` / `answer`の相手にあたる。
    fn new_sides(gate_a: bool, gate_b: bool, ga: Fake, gb: Fake) -> Rig {
        use crate::netplay::fake::FakeNet;
        let (a, b) = (
            std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            std::net::SocketAddr::from(([127, 0, 0, 1], 2)),
        );
        let (mut na, mut nb, clock) = FakeNet::pair(a, b, 1_000);
        let (slot_a, slot_b) = (
            Arc::new(crate::netplay::LinkSlot::new()),
            Arc::new(crate::netplay::LinkSlot::new()),
        );
        let cfg = |gate| crate::netplay::Config {
            match_gate: gate,
            ..code_play_config()
        };
        let np_a = NetPlay::with_code_slot(Arc::clone(&slot_a), cfg(gate_a), &mut na);
        let np_b = NetPlay::with_code_slot(Arc::clone(&slot_b), cfg(gate_b), &mut nb);
        let (ui_a, _la, _ba) = new_ui();
        let (ui_b, _lb, _bb) = new_ui();
        Rig {
            na,
            nb,
            clock,
            np_a,
            np_b,
            ui_a,
            ui_b,
            ga,
            gb,
            slot_a,
            slot_b,
        }
    }

    fn tick_by(&mut self, wa: u16, wb: u16, step_us: u64) -> RigOut {
        let (aa, oa) = self
            .ga
            .step_net(&mut self.ui_a, &mut self.np_a, &mut self.na, wa);
        let (ab, ob) = self
            .gb
            .step_net(&mut self.ui_b, &mut self.np_b, &mut self.nb, wb);
        self.clock.set(self.clock.get() + step_us);
        (aa, oa, ab, ob)
    }

    fn tick(&mut self, wa: u16, wb: u16) -> RigOut {
        self.tick_by(wa, wb, crate::netplay::fake::FRAME_US)
    }

    fn link_up(&mut self) -> u32 {
        self.slot_a.offer(pair_link_cfg(2, 0xF000));
        self.slot_b.offer(pair_link_cfg(1, 1));
        for t in 0..250u32 {
            self.tick(0, 0);
            if self.np_a.connected().is_some() && self.np_b.connected().is_some() {
                return t;
            }
        }
        panic!("つながらない");
    }

    /// 成立の前に送ってはいけないメッセージを両者が送った数。
    /// 数えるtype: 3 = INPUT、4 = CHECK、11 = SELECT、16 = MENU、17 = STEP_REQ、18 = STEP
    fn post_match_sent(&self) -> u32 {
        [3usize, 4, 11, 16, 17, 18]
            .iter()
            .map(|&t| self.na.types[t] + self.nb.types[t])
            .sum()
    }
}

const TYPE_READY: usize = 20;
const TYPE_BYE: usize = 15;

#[test]
fn the_match_starts_only_when_both_choose_and_nothing_else_crosses_before() {
    let mut r = Rig::new(true, Fake::on_match_screen(4), Fake::on_screen(7, 0));
    let (_, _, ab, _) = r.tick(Z, Z);
    assert_eq!(
        ab,
        Action::Local,
        "つながる前のローカルの画面 7 をネットワークが握った"
    );
    r.tick(0, 0);
    assert!(r.ui_a.menu_active());
    r.link_up();
    assert_eq!(r.ui_a.stats().readies, 1, "メニューを開いていた A は選んだ");
    assert_eq!(r.np_a.phase(), crate::netplay::Phase::Unconnected);
    assert!(matches!(
        r.np_a.ui_conn(0).0,
        Conn::Found { ready: true, .. }
    ));
    r.tick(DOWN, 0);
    r.tick(0, 0);
    assert_eq!(
        r.ga.feeds[r.ga.feeds.len() - 2..],
        [[0, 0, 0], [0, 0, 0]],
        "選んで待つ A の Match の画面に語が流れた"
    );
    let reads_before = r.gb.local_reads;
    for i in 0..300u32 {
        let w = if i % 2 == 0 { Z } else { 0 };
        let (_, oa, ab, ob) = r.tick(0, w);
        assert_eq!(
            ab,
            Action::Local,
            "tick {i}: B の画面 7 をネットワークが握った"
        );
        assert!(!ob.ready && !oa.ready);
    }
    assert!(r.gb.feeds.is_empty(), "B のゲームへ feed した");
    assert_eq!(r.gb.local_reads, reads_before, "B の語を読んだ");
    assert_eq!(r.np_a.phase(), crate::netplay::Phase::Unconnected);
    assert_eq!(r.np_b.phase(), crate::netplay::Phase::Unconnected);
    assert_eq!(r.post_match_sent(), 0, "成立の前に選択・試合の通信を送った");
    assert!(
        r.na.types[TYPE_READY] >= 5,
        "A の READY {}",
        r.na.types[TYPE_READY]
    );
    assert_eq!(
        r.nb.types[TYPE_READY], 0,
        "選んでいない B が READY を送った"
    );
    assert!(matches!(
        r.np_b.ui_conn(0).0,
        Conn::Found { ready: false, .. }
    ));
    let st = crate::net_watch::NetStatus::new();
    st.publish(&r.np_a, false);
    let line = st.snapshot().gate_line().expect("ゲートの行が無い");
    assert!(
        line.starts_with("対戦の成立: 自分 選んだ / 相手 まだ / READY 送った "),
        "{line}"
    );
    r.gb.view = Some(MenuView {
        screen: 6,
        sub: 1,
        trans: 0,
        cursor: 4,
        ..MenuView::default()
    });
    let (_, _, _, ob) = r.tick(0, Z);
    assert!(ob.ready);
    assert!(
        r.nb.types[TYPE_READY] >= 1,
        "選んだ tick に READY を出していない"
    );
    for _ in 0..5 {
        r.tick(0, 0);
    }
    assert_eq!(r.np_a.phase(), crate::netplay::Phase::Selecting);
    assert_eq!(r.np_b.phase(), crate::netplay::Phase::Selecting);
    assert!(r.ui_a.stats().auto_presses > 0 && r.ui_b.stats().auto_presses > 0);
    // 成立した後も相手の成立後の通信が来るまではREADYを送り直す。重複のREADYを受けても自動の前進を2回始めない。
    for _ in 0..200 {
        r.tick(0, 0);
    }
    let dup = r
        .np_b
        .connected()
        .and_then(|c| c.match_gate())
        .map(|g| g.counts().ready_dup)
        .unwrap();
    assert!(dup >= 1, "重複の READY が届いていない（検査の前提）");
    assert_eq!(
        (r.ui_a.stats().auto_starts, r.ui_b.stats().auto_starts),
        (1, 1)
    );
    // 上の「成立の前は送らない」の0がこの模型に送る経路がないせいでないことを見る。
    // 成立の後に両者の偽のゲームを難易度の画面（7）へ進めると選択の同期のMENUが送られ始める。
    assert_eq!(r.post_match_sent(), 0, "画面を動かす前（検査の前提）");
    for g in [&mut r.ga, &mut r.gb] {
        g.view = Some(MenuView {
            screen: 7,
            sub: 1,
            trans: 0,
            cursor: 0,
            ..MenuView::default()
        });
    }
    for _ in 0..6 {
        r.tick(0, 0);
    }
    assert!(
        r.na.types[16] > 0 && r.nb.types[16] > 0,
        "成立の後に画面 7 へ来ても MENU を送らない（A {}・B {}）",
        r.na.types[16],
        r.nb.types[16]
    );
    assert!(r.post_match_sent() > 0);
    for _ in 0..300 {
        r.tick(0, 0);
    }
    assert_eq!(r.np_a.end(), None);
    assert_eq!(r.np_b.end(), None);
    for np in [&r.np_a, &r.np_b] {
        assert_eq!(np.connected().unwrap().match_gate().unwrap().closed(), None);
    }
}

#[test]
fn an_unmatched_connection_closes_after_ten_minutes_and_says_why() {
    let mut r = Rig::new(true, Fake::on_match_screen(4), Fake::on_screen(1, 0));
    r.tick(Z, 0);
    r.tick(0, 0);
    r.link_up();
    let t0 = r.clock.get();
    let left = |np: &NetPlay| {
        np.connected()
            .and_then(|c| c.match_gate())
            .map(|g| g.left_ms((t0 / 1_000) as u32))
            .unwrap()
    };
    assert!(
        left(&r.np_b) < left(&r.np_a),
        "B の時計が先に始まっている（検査の前提）"
    );
    let wait_us = u64::from(higanr_core::match_gate::MATCH_WAIT_MS) * 1_000;
    let ended = |r: &Rig| {
        r.np_a.phase() == crate::netplay::Phase::Ended
            || r.np_b.phase() == crate::netplay::Phase::Ended
    };
    let mut ended_at = None;
    for _ in 0..10_000 {
        let step = if r.clock.get() - t0 + 2_000_000 < wait_us {
            500_000
        } else {
            1_000
        };
        r.tick_by(0, 0, step);
        if ended(&r) {
            ended_at = Some(r.clock.get() - t0);
            break;
        }
    }
    let at = ended_at.expect("10 分を過ぎても閉じない");
    // 起点の`t0`は`link_up`が返った後の時刻。ゲートの時計はセッションが接続した時刻から進むので`t0`より1〜2 tick早い。
    // 1 msずつ進めるとその差（2フレーム以内）だけ10分より早く閉じたように見える。
    assert!(
        at + 2 * crate::netplay::fake::FRAME_US >= wait_us && at <= wait_us + 1_000_000,
        "閉じたのは {} ms",
        at / 1_000
    );
    assert_eq!(
        r.np_b.end(),
        Some(crate::netplay::End::Unmatched(NoMatch::TimedOut)),
        "先に切れるのは B"
    );
    assert_eq!(r.np_b.ui_conn(0).0, Conn::Unmatched(NoMatch::TimedOut));
    assert!(r.nb.types[TYPE_BYE] >= 1, "BYE を送っていない");
    assert_eq!(r.post_match_sent(), 0);
    // AはBのBYE（取消）で終わる。成立の前なので「相手が閉じた」になり遊んだ後の「接続が終わりました。」とは別の終わり方になる。
    for _ in 0..10 {
        r.tick(0, 0);
    }
    assert_eq!(
        r.np_a.end(),
        Some(crate::netplay::End::Unmatched(NoMatch::PeerLeft))
    );
    assert_eq!(r.np_a.ui_conn(0).0, Conn::Unmatched(NoMatch::PeerLeft));
    assert_eq!(
        crate::net_watch::end_code(r.np_a.end()),
        (10, ByeReason::Cancelled as u32)
    );
    assert_eq!(crate::net_watch::end_code(r.np_b.end()), (8, 0));
    r.ga.view = Some(MenuView {
        screen: 1,
        sub: 1,
        trans: 0,
        cursor: 0,
        ..MenuView::default()
    });
    r.tick(0, 0);
    let row = |ui: &NetUi| {
        let mut buf = [0u8; MAX_TEXT_UTF8];
        ui.board
            .read_row(ROW_TL0, &mut buf)
            .map(|(t, _)| t.to_string())
    };
    assert_eq!(
        row(&r.ui_a).as_deref(),
        Some("相手が対戦を始めないまま抜けたので、接続を閉じました。")
    );
    assert_eq!(
        row(&r.ui_b).as_deref(),
        Some("対戦が始まらないまま10分たったので、接続を閉じました。")
    );
    for _ in 0..3 {
        r.tick_by(0, 0, 1_000_000);
    }
    let now_ms = (r.clock.get() / 1_000) as u32;
    for np in [&r.np_a, &r.np_b] {
        assert!(np.relink_due(now_ms, (SCENE_MENU, 0), crate::netplay::RELINK_GRACE_MS));
    }
}

#[test]
fn an_ended_connection_is_torn_down_outside_the_match_and_the_menu_connects_again() {
    use crate::netplay::{Phase, RELINK_GRACE_MS};
    let mut r = Rig::new(true, Fake::on_match_screen(4), Fake::on_match_screen(4));
    r.tick(Z, Z);
    r.tick(0, 0);
    r.link_up();
    for _ in 0..10 {
        r.tick(0, 0);
    }
    assert_eq!(r.np_b.phase(), Phase::Selecting, "検査の前提: 成立した");
    let session = r.np_b.code_state().session;
    assert_eq!(session, 9, "検査の前提: `pair_link_cfg` の session");
    let now_ms = |r: &Rig| (r.clock.get() / 1_000) as u32;
    assert!(
        !r.np_b.relink_due(now_ms(&r), (SCENE_MENU, 0), 0),
        "つながっているセッションを片づけてよいと言った"
    );
    assert_eq!(r.np_b.spent_session(), Some(9));
    r.np_a.close(ByeReason::Cancelled);
    for _ in 0..5 {
        r.tick(0, 0);
    }
    assert_eq!(
        r.np_b.end(),
        Some(crate::netplay::End::PeerBye(ByeReason::Cancelled))
    );
    let ended_at = now_ms(&r);
    assert!(
        !r.np_b
            .relink_due(ended_at, (SCENE_MENU, 0), RELINK_GRACE_MS),
        "BYE を届け直す待ちの間に片づけてよいと言った"
    );
    while now_ms(&r) < ended_at + RELINK_GRACE_MS + 50 {
        r.tick_by(0, 0, 100_000);
    }
    let t = now_ms(&r);
    assert!(
        !r.np_b.relink_due(t, (2, 0), RELINK_GRACE_MS),
        "試合の中で片づけてよいと言った"
    );
    assert!(
        !r.np_b.relink_due(t, (SCENE_MENU, 2), RELINK_GRACE_MS),
        "試合へ移る tick に片づけてよいと言った"
    );
    assert!(r.np_b.relink_due(t, (SCENE_MENU, 0), RELINK_GRACE_MS));
    let link_b = Arc::clone(r.ui_b.link());
    link_b.publish(&Note {
        seq: 41,
        event: Event::PeerRead,
        state: CodeState::Linking,
        ..Note::default()
    });
    r.tick(0, 0);
    link_b.send(Cmd::Paste);
    let last = r.np_b.ui_conn(0).0;
    assert_eq!(last, Conn::Finished);
    r.ui_b.after_teardown(last);
    let mark = link_b.order_mark();
    assert_eq!(r.ui_b.stats().teardowns, 1);
    let mut g = Fake::on_screen(1, 0);
    let b = r.ui_b.board;
    g.step(&mut r.ui_b, &facts(), 0);
    assert_eq!(row_text(b, ROW_TL0), "接続が終わりました。");
    assert_eq!(row_text(b, ROW_TL1), T_AGAIN.ja);
    let mut m = Fake::on_match_screen(4);
    m.step(&mut r.ui_b, &facts(), Z);
    m.step(&mut r.ui_b, &facts(), 0);
    assert!(r.ui_b.menu_active());
    let rows = menu_rows(b);
    assert!(rows.iter().any(|l| l.contains("コード作成")), "{rows:?}");
    assert!(
        !rows
            .iter()
            .any(|l| l.contains("待機をやめる") || l.contains("返答コード入力")),
        "前の見張りの状態でメニューを描いた: {rows:?}"
    );
    assert!(
        !rows.iter().any(|l| l.contains("接続しています")),
        "{rows:?}"
    );
    let o = m.step(&mut r.ui_b, &facts(), Z);
    assert!(
        o.open_net,
        "片づけた後の「作る」がネットワークを開く頼みにならない"
    );
    link_b.reset_for_next_watcher(mark);
    assert_eq!(link_b.take_order(), Some(Order::Create));
    assert_eq!(link_b.take_order(), None);
    let n = link_b.note().unwrap();
    assert_eq!(
        (n.event, n.state, n.seq),
        (Event::None, CodeState::Idle, 42)
    );
    m.step(&mut r.ui_b, &facts(), X);
    for _ in 0..3 {
        m.step(&mut r.ui_b, &facts(), 0);
    }
    assert!(!r.ui_b.menu_active());
    g.step(&mut r.ui_b, &facts(), 0);
    assert_eq!(b.show() & (SHOW_TL0 | SHOW_TL1), 0, "終わりの行が残った");
}

#[test]
fn a_gateless_peer_is_closed_three_seconds_after_its_first_menu_and_says_why() {
    let mut r = Rig::new_sides(true, false, Fake::on_match_screen(4), Fake::on_screen(7, 0));
    r.tick(Z, 0);
    r.tick(0, 0);
    r.link_up();
    assert!(
        r.np_b.connected().unwrap().match_gate().is_none(),
        "B はゲートなし"
    );
    // 始まりはBがMENUの1通目を送ったtickの始まりの時刻、終わりはAが閉じたtickの終わりの時刻を使う。
    // どちらも実際の間隔より長くなる向きなので測った差は3秒を下回らない。
    let mut first_menu_at = None;
    let mut a_ended_at = None;
    for _ in 0..600 {
        let before = r.clock.get();
        r.tick(0, 0);
        if first_menu_at.is_none() && r.nb.types[16] > 0 {
            first_menu_at = Some(before);
        }
        if a_ended_at.is_none() && r.np_a.phase() == crate::netplay::Phase::Ended {
            a_ended_at = Some(r.clock.get());
        }
        if a_ended_at.is_some() && r.np_b.phase() == crate::netplay::Phase::Ended {
            break;
        }
    }
    let menu = first_menu_at.expect("ゲートの無い B が MENU を送らない（検査の前提）");
    let ended = a_ended_at.expect("ゲートの無い相手の MENU を受けても A が閉じない");
    let no_gate_us = u64::from(higanr_core::match_gate::NO_GATE_MS) * 1_000;
    let took = ended - menu;
    assert!(
        took >= no_gate_us && took <= no_gate_us + 3 * crate::netplay::fake::FRAME_US,
        "B の MENU の 1 通目から {} ms で閉じた",
        took / 1_000
    );
    assert_eq!(
        r.np_a.end(),
        Some(crate::netplay::End::Unmatched(NoMatch::PeerHasNoGate))
    );
    assert_eq!(r.np_a.ui_conn(0).0, Conn::Unmatched(NoMatch::PeerHasNoGate));
    assert_eq!(crate::net_watch::end_code(r.np_a.end()), (9, 0));
    assert!(r.na.types[TYPE_BYE] >= 1, "BYE を送っていない");
    assert_eq!(
        [3usize, 4, 11, 16, 17, 18]
            .iter()
            .map(|&t| r.na.types[t])
            .sum::<u32>(),
        0,
        "A が成立後の通信を送った"
    );
    assert_eq!(
        r.np_b.end(),
        Some(crate::netplay::End::PeerBye(ByeReason::Cancelled))
    );
    assert_eq!(r.np_b.ui_conn(0).0, Conn::Finished);
    r.ga.view = Some(MenuView {
        screen: 1,
        sub: 1,
        trans: 0,
        cursor: 0,
        ..MenuView::default()
    });
    r.tick(0, 0);
    let row = |i| {
        let mut buf = [0u8; MAX_TEXT_UTF8];
        r.ui_a
            .board
            .read_row(i, &mut buf)
            .map(|(t, _)| t.to_string())
    };
    assert_eq!(
        row(ROW_TL0).as_deref(),
        Some("相手のHiganRToolが古いか、ゲーム内のメニューを使っていないので接続を閉じました。")
    );
    assert_eq!(row(ROW_TL1).as_deref(), Some(T_AGAIN.ja));
    let st = crate::net_watch::NetStatus::new();
    st.publish(&r.np_a, false);
    let line = st.snapshot().gate_line().expect("ゲートの行が無い");
    assert!(line.contains("相手にゲートが無いので閉じた"), "{line}");
    assert!(line.contains("受けた 0 通"), "{line}");
}

#[test]
fn a_cancel_after_the_match_is_still_a_peer_bye() {
    let mut r = Rig::new(true, Fake::on_match_screen(4), Fake::on_match_screen(4));
    r.tick(Z, 0);
    r.tick(0, 0);
    r.link_up();
    r.tick(0, Z);
    for _ in 0..5 {
        r.tick(0, 0);
    }
    assert!(r.np_a.connected().unwrap().matched());
    assert_eq!(r.np_a.phase(), crate::netplay::Phase::Selecting);
    r.np_b.close(ByeReason::Cancelled);
    for _ in 0..10 {
        r.tick(0, 0);
    }
    assert_eq!(
        r.np_a.end(),
        Some(crate::netplay::End::PeerBye(ByeReason::Cancelled))
    );
    assert_eq!(r.np_a.ui_conn(0).0, Conn::Finished);
    assert_eq!(crate::net_watch::end_code(r.np_a.end()), (2, 4));
}

#[test]
fn without_the_gate_the_code_path_is_unchanged() {
    let mut r = Rig::new(false, Fake::on_match_screen(4), Fake::on_screen(7, 0));
    let (_, _, ab, _) = r.tick(Z, Z);
    assert_eq!(
        ab,
        Action::Menu,
        "ゲートの無い実行は、つながる前の画面 7 の決定を落とす"
    );
    assert_eq!(r.gb.last_feed(), Some([0, 0, 0]), "決定を落とした語");
    r.tick(0, 0);
    r.gb.view = Some(MenuView {
        screen: 6,
        sub: 1,
        trans: 0,
        cursor: 0,
        ..MenuView::default()
    });
    r.link_up();
    r.tick(0, 0);
    assert_eq!(r.np_a.phase(), crate::netplay::Phase::Selecting);
    assert_eq!(r.np_b.phase(), crate::netplay::Phase::Selecting);
    assert!(matches!(r.np_a.ui_conn(0).0, Conn::Connected { .. }));
    for _ in 0..300 {
        r.tick(0, 0);
    }
    assert_eq!(r.na.types[TYPE_READY] + r.nb.types[TYPE_READY], 0);
    assert!(r.np_a.connected().unwrap().match_gate().is_none());
}

/// 確保の検査に使う偽のゲーム。固定の配列だけを使うので確保しない（`Fake`は記録に`Vec`を使う）。
struct Quiet {
    screen: u32,
    cursor: u32,
    word: u16,
    im2: InputState,
    fed: [u16; 3],
    typed: [u16; 8],
    typed_n: usize,
    gate: bool,
}

impl Game for Quiet {
    fn scenes(&mut self) -> (u32, u32) {
        (SCENE_MENU, 0)
    }
    fn text_gate(&mut self, open: bool) -> bool {
        self.gate = open;
        true
    }
    fn typed(&mut self, out: &mut [u16]) -> usize {
        let n = if self.gate {
            self.typed_n.min(out.len())
        } else {
            0
        };
        for (d, s) in out.iter_mut().zip(self.typed.iter()).take(n) {
            *d = *s;
        }
        self.typed_n = 0;
        n
    }
    fn local_input(&mut self, _seat: Seat) -> u16 {
        self.word
    }
    fn feed(&mut self, index: u32, word: u16) {
        if let Some(f) = self.fed.get_mut(index as usize) {
            *f = word;
        }
        if index == 2 {
            self.im2.feed(word);
        }
    }
    fn own_select(&mut self, _s: Seat, _r: Role) -> Select {
        unreachable!()
    }
    fn apply_agreed(&mut self, _p: Seat, _a: &Agreed) -> Result<(), BadValue> {
        unreachable!()
    }
    fn write_charge(&mut self, _p1: u8, _p2: u8) -> bool {
        unreachable!()
    }
    fn check_values(&mut self) -> (u16, u32, u8, u8) {
        unreachable!()
    }
    fn menu_view(&mut self) -> Option<MenuView> {
        Some(MenuView {
            screen: self.screen,
            sub: 1,
            trans: 0,
            cursor: self.cursor,
            ..MenuView::default()
        })
    }
    fn input_state(&mut self, _index: usize) -> InputState {
        self.im2
    }
}

#[test]
fn the_game_thread_path_does_not_allocate() {
    let (mut ui, link, b) = new_ui();
    let s = spec();
    let mut g = Quiet {
        screen: 6,
        cursor: 4,
        word: 0,
        im2: InputState::new(),
        fed: [0; 3],
        typed: [0; 8],
        typed_n: 0,
        gate: false,
    };
    let notes = [
        Note::default(),
        Note {
            seq: 1,
            event: Event::Made,
            state: CodeState::Offered,
            code_len: 58,
            head: *b"AbCd",
            tail: *b"QrSt",
            since: 1_000_000 - 42,
            ..Note::default()
        },
        Note {
            seq: 2,
            event: Event::Broken,
            state: CodeState::Offered,
            paste_len: 80,
            ..Note::default()
        },
    ];
    let wait = facts();
    let conn = connected_facts();
    let found_no = found_facts(false);
    let found_yes = found_facts(true);
    let unmatched = UiFacts {
        conn: Conn::Unmatched(NoMatch::TimedOut),
        net: NetPhase::Open,
        ..facts()
    };
    let no_gate = UiFacts {
        conn: Conn::Unmatched(NoMatch::PeerHasNoGate),
        ..unmatched
    };
    let peer_left = UiFacts {
        conn: Conn::Unmatched(NoMatch::PeerLeft),
        ..unmatched
    };
    let other_ver = UiFacts {
        conn: Conn::OtherVersion { theirs: 0 },
        ..unmatched
    };
    let mut draws = 0usize;
    // 1巡分の操作。1周目で静的変数の初期化などを済ませて2周目の確保の数を見る。
    let tick =
        |ui: &mut NetUi, g: &mut Quiet, f: &UiFacts, screen: u32, cursor: u32, words: &[u16]| {
            g.screen = screen;
            g.cursor = cursor;
            for (i, &w) in words.iter().enumerate() {
                g.word = w;
                link.publish(&notes[i % notes.len()]);
                let _ = ui.tick(g, f);
            }
        };
    for round in 0..2 {
        let before = crate::test_alloc::count();
        tick(
            &mut ui,
            &mut g,
            &wait,
            6,
            4,
            &[Z, 0, Z, 0, DOWN, 0, Z, 0, DOWN, 0, 0x0080, 0, X, 0, 0],
        );
        ui.auto = None;
        ui.was_connected = false;
        for c in [4, 4, 3, 3, 2, 2, 1, 1, 0, 0] {
            tick(&mut ui, &mut g, &conn, 6, c, &[0, 0]);
        }
        ui.auto = None;
        ui.was_connected = true;
        tick(&mut ui, &mut g, &conn, 6, 0, &[X, 0, UP, 0, Z, 0, 0, 0]);
        tick(&mut ui, &mut g, &conn, 7, 0, &[DOWN, 0, X, 0, Z, 0, 0]);
        ui.was_found = false;
        tick(&mut ui, &mut g, &found_no, 6, 4, &[0, Z, 0]);
        tick(
            &mut ui,
            &mut g,
            &found_yes,
            6,
            4,
            &[0, DOWN, 0, X, 0, Z, 0, 0],
        );
        tick(&mut ui, &mut g, &found_no, 1, 0, &[0, 0]);
        tick(&mut ui, &mut g, &unmatched, 1, 0, &[0, 0]);
        tick(&mut ui, &mut g, &no_gate, 1, 0, &[0, 0]);
        tick(&mut ui, &mut g, &peer_left, 1, 0, &[0, 0]);
        tick(&mut ui, &mut g, &other_ver, 1, 0, &[0, 0]);
        for r in 0..6u32 {
            ui.hud(
                true,
                HudFacts {
                    latency: Some(1),
                    rtt_ms: Some(30 + r),
                    rewound: (r % 2 == 1).then_some(r % 4),
                    recommend: Some(1),
                    auto: r % 3 == 0,
                    format: (r % 2 == 0).then_some(Mode::Rollback),
                    delay_only: r % 4 == 0,
                    names: Some(HudNames::of(
                        [Seat::P1, Seat::P2][(r / 2) as usize % 2],
                        Name::new("synth-self"),
                        Name::new("synth-peer"),
                    )),
                    ..HudFacts::default()
                },
            );
            draws += draw_board(b, &s, 640, 480, &mut |v| {
                assert!(v.len() % 6 == 0);
            });
        }
        ui.hud(false, HudFacts::default());
        tick(&mut ui, &mut g, &wait, 6, 4, &[Z, 0, 0]);
        draws += draw_board(b, &s, 640, 480, &mut |v| {
            assert!(v.len() % 6 == 0);
        });
        tick(&mut ui, &mut g, &wait, 6, 0, &[X, 0, 0]);
        let after = crate::test_alloc::count();
        if round == 1 {
            assert_eq!(after, before, "ゲームのスレッドの経路で確保した");
        }
    }
    assert!(draws >= 20, "盤を描く経路を通っていない（{draws}）");
    let st = ui.stats();
    assert!(
        st.opened > 0
            && st.orders_sent > 0
            && st.confirms > 0
            && st.auto_presses > 0
            && st.readies > 0,
        "経路を通っていない {st:?}"
    );
}

#[test]
fn the_room_input_path_does_not_allocate() {
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_room(RoomItem::On(RoomBuf::from_name("init-name").unwrap()));
    let s = spec();
    let mut g = Quiet {
        screen: 6,
        cursor: 4,
        word: 0,
        im2: InputState::new(),
        fed: [0; 3],
        typed: [0; 8],
        typed_n: 0,
        gate: false,
    };
    let f = facts();
    let put = |g: &mut Quiet, text: &str| {
        for (d, u) in g.typed.iter_mut().zip(text.encode_utf16()) {
            *d = u;
        }
        g.typed_n = text.encode_utf16().count().min(8);
    };
    let mut draws = 0usize;
    for round in 0..2 {
        let before = crate::test_alloc::count();
        // メニューを開いて「ルーム名」を決定して入力へ入る。決定のキーを離すまでの間に来たEnterの文字は読み捨てられる。
        // ルーム名が設定済みだと「ルームマッチ」は入力を経ずに始まるので入力へは「ルーム名」から入る。
        for w in [Z, 0, DOWN, 0, DOWN, 0, Z, 0, 0, 0, 0, 0, 0, 0, 0] {
            g.word = w;
            let _ = ui.tick(&mut g, &f);
        }
        put(&mut g, "ＡＢc-_\u{8}.あ");
        for w in [0, 0] {
            g.word = w;
            let _ = ui.tick(&mut g, &f);
        }
        put(&mut g, "\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}");
        let _ = ui.tick(&mut g, &f);
        put(&mut g, "\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\r");
        let _ = ui.tick(&mut g, &f);
        draws += draw_board(b, &s, 640, 480, &mut |v| {
            assert!(v.len() % 6 == 0);
        });
        put(&mut g, "room-1\r");
        let _ = ui.tick(&mut g, &f);
        for w in [0, 0, Z, 0, 0, 0, 0, 0, 0, 0, 0, ESC, 0, 0] {
            g.word = w;
            let _ = ui.tick(&mut g, &f);
        }
        draws += draw_board(b, &s, 640, 480, &mut |v| {
            assert!(v.len() % 6 == 0);
        });
        for w in [UP, 0, Z, 0, 0] {
            g.word = w;
            let _ = ui.tick(&mut g, &f);
        }
        for w in [X, 0, 0] {
            g.word = w;
            let _ = ui.tick(&mut g, &f);
        }
        let after = crate::test_alloc::count();
        if round == 1 {
            assert_eq!(after, before, "ルーム名の入力の経路で確保した");
        }
    }
    assert!(draws >= 2);
    assert_eq!(
        link.room_name(),
        RoomBuf::from_name("room-1"),
        "決めた名が入れ物に届いていない"
    );
    assert_eq!(link.take_order(), Some(Order::Room));
}

/// 設定で決定したルーム名の記録。本物は別のスレッドがiniへ書く（`ini_save::save_room`）。
static SAVED_ROOMS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn record_saved_room(n: RoomBuf) {
    SAVED_ROOMS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(n.as_str().to_string());
}

#[test]
fn deciding_the_room_name_setting_asks_to_remember_it_without_an_order() {
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_room(RoomItem::On(RoomBuf::from_name("init-name").unwrap()))
        .with_room_saver(Some(record_saved_room));
    SAVED_ROOMS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    let mut g = Quiet {
        screen: 6,
        cursor: 4,
        word: 0,
        im2: InputState::new(),
        fed: [0; 3],
        typed: [0; 8],
        typed_n: 0,
        gate: false,
    };
    let f = facts();
    let put = |g: &mut Quiet, text: &str| {
        for (d, u) in g.typed.iter_mut().zip(text.encode_utf16()) {
            *d = u;
        }
        g.typed_n = text.encode_utf16().count().min(8);
    };
    let saved = || {
        SAVED_ROOMS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    };
    for w in [Z, 0, DOWN, 0, DOWN, 0, Z, 0, 0, 0, 0, 0, 0, 0, 0] {
        g.word = w;
        let _ = ui.tick(&mut g, &f);
    }
    assert!(saved().is_empty(), "決める前に覚える仕事が呼ばれた");
    put(&mut g, "\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}");
    let _ = ui.tick(&mut g, &f);
    put(&mut g, "\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\r");
    let _ = ui.tick(&mut g, &f);
    assert!(saved().is_empty(), "空の名で覚える仕事が呼ばれた");
    put(&mut g, "room-1\r");
    let _ = ui.tick(&mut g, &f);
    assert_eq!(saved(), vec!["room-1".to_string()]);
    for w in [0, 0, Z, 0, 0, 0, 0, 0, 0, 0, 0, ESC, 0, 0] {
        g.word = w;
        let _ = ui.tick(&mut g, &f);
    }
    assert_eq!(saved().len(), 1, "Esc でやめて覚える仕事が呼ばれた");
    assert_eq!(
        link.take_order(),
        None,
        "覚える指示が指示のリングバッファへ入った"
    );
    assert_eq!(ui.stats().orders_sent, 0);
}

#[test]
fn spectate_screens_render_to_preview_images() {
    use crate::overlay_win::{FONT_FACES, FONT_HEIGHT, FONT_SCALE, gdi_atlas};
    const W: u32 = 640;
    const H: u32 = 480;
    let atlas = gdi_atlas(&FONT_FACES, FONT_HEIGHT, FONT_SCALE).expect("GDI の文字の表");
    let bg: Vec<u8> = (0..W * H)
        .flat_map(|i| {
            let (x, y) = (i % W, i / W);
            [(40 + x * 180 / W) as u8, (60 + y * 120 / H) as u8, 110]
        })
        .collect();
    let out_dir = std::env::var_os("HIGANR_PREVIEW_DIR").map(std::path::PathBuf::from);
    let stamp = format!(
        "{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let mut shown: Vec<&str> = Vec::new();
    let mut shot = |b: &Board, kind: &'static str| {
        let mut sheet = bg.clone();
        let mut quads = 0usize;
        draw_board(b, &atlas.spec, W, H, &mut |v| {
            quads += blit_quads(
                v,
                &atlas.texels,
                atlas.spec.tex_w,
                atlas.spec.tex_h,
                &mut sheet,
                W,
                H,
                0,
                0,
            );
        });
        assert!(quads > 0 && sheet != bg, "{kind}: 何も描かれていない");
        if let Some(dir) = &out_dir {
            std::fs::create_dir_all(dir).expect("プレビューのフォルダ");
            let path = dir.join(format!("c1_{kind}_{stamp}.png"));
            assert!(!path.exists(), "既存のファイルを上書きしない");
            let big = higanr_core::overlay::upscale_rgb(&sheet, W, H, 2);
            let png = higanr_core::shot::encode_png(W * 2, H * 2, &big).expect("PNG に符号化");
            std::fs::write(&path, png).expect("PNG を書く");
            println!("PNG: {}", path.display());
        }
        shown.push(kind);
    };
    let link = Arc::new(UiLink::new());
    let b = board();
    // ルーム名は未設定で始める。設定済みだと観戦の「ルームマッチ」が入力を経ずに始まって入力の画面が撮れない。
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b).with_room(RoomItem::On(RoomBuf::new()));
    let mut g = Fake::on_match_screen(4);
    let f = facts();
    let note = |seq: u32, state: CodeState, event: Event| Note {
        seq,
        event,
        state,
        room: higanr_core::net_menu::sanitize_room("my-room", |_| true),
        name: higanr_core::net_menu::sanitize_name(b"peer", |_| true),
        since: 1_000_000 - 552,
        ..Note::default()
    };
    g.step(&mut ui, &f, Z);
    g.step(&mut ui, &f, 0);
    assert!(menu_rows(b).iter().any(|l| l == "観戦"));
    shot(b, "1_list");
    // 観戦の「ランダムマッチ」: 一覧（満員の行・8行を越えるスクロール）と空の一覧。
    for _ in 0..3 {
        g.step(&mut ui, &f, DOWN);
        g.step(&mut ui, &f, 0);
    }
    g.step(&mut ui, &f, Z);
    g.step(&mut ui, &f, 0);
    assert!(ui.menu.wants_watch_list());
    let names = [
        "Alice", "Carol", "Player", "Erin", "Grace", "Ivan", "Mallory", "Olivia", "Quinn", "Sybil",
        "Trent", "Victor",
    ];
    let rows: Vec<higanr_core::watch_list::WatchRow> = names
        .iter()
        .enumerate()
        .map(|(i, n)| watch_row(i as u8 + 1, n, "Bob", if i == 2 { 10 } else { i as u8 % 5 }))
        .collect();
    link.publish_watch_list(higanr_core::watch_list::ListStatus::Ready, &rows);
    g.step(&mut ui, &f, 0);
    g.step(&mut ui, &f, 0);
    assert_eq!(menu_rows(b)[0], "観戦 ─ ランダムマッチ");
    shot(b, "1b_watch_list");
    link.publish_watch_list(higanr_core::watch_list::ListStatus::Ready, &[]);
    g.step(&mut ui, &f, 0);
    g.step(&mut ui, &f, 0);
    assert!(
        menu_rows(b)
            .iter()
            .any(|l| l == "  いま観戦できるランダムマッチはありません。")
    );
    shot(b, "1c_watch_empty");
    g.step(&mut ui, &f, X);
    g.step(&mut ui, &f, 0);
    assert!(!ui.menu.wants_watch_list() && ui.menu_active());
    // 観戦のランダムマッチの次は観戦の「ルームマッチ」。
    g.step(&mut ui, &f, DOWN);
    g.step(&mut ui, &f, 0);
    g.step(&mut ui, &f, Z);
    g.step(&mut ui, &f, 0);
    assert_eq!(menu_rows(b)[0], "観戦");
    shot(b, "2_input");
    g.typed.extend("my-room".encode_utf16().chain(Some(0x0D)));
    g.step(&mut ui, &f, 0);
    assert_eq!(link.take_order(), Some(Order::Spectate));
    link.publish(&note(1, CodeState::SpectateWaiting, Event::RoomWaiting));
    g.step(&mut ui, &f, 0);
    g.step(&mut ui, &f, 0);
    assert_eq!(menu_rows(b)[0], "> 観戦をやめる");
    shot(b, "3_menu_waiting");
    g.step(&mut ui, &f, X);
    g.step(&mut ui, &f, 0);
    g.scenes = (2, 0);
    g.step(&mut ui, &f, 0);
    assert_ne!(b.show() & SHOW_WAIT, 0);
    shot(b, "4_band_waiting");
    link.publish(&note(2, CodeState::SpectateLinking, Event::SpectatePeer));
    g.step(&mut ui, &f, 0);
    assert_eq!(row_text(b, ROW_TL0), "相手「peer」に接続しています。");
    shot(b, "5_corner_linking");
    link.publish(&note(
        3,
        CodeState::SpectateIdle,
        Event::SpectateUnresponsive,
    ));
    g.step(&mut ui, &f, 0);
    assert_eq!(row_text(b, ROW_TL0), "サーバーが応答しません。");
    shot(b, "6_corner_failure");
    g.scenes = (SCENE_MENU, 0);
    g.step(&mut ui, &f, Z);
    g.step(&mut ui, &f, 0);
    // 開き直したときのカーソルは前回決定した観戦の「ルームマッチ」。
    let rows = menu_rows(b);
    assert_eq!(rows[1], "  ランダムマッチ", "{rows:?}");
    assert_eq!(rows[2], "> ルームマッチ", "{rows:?}");
    assert_eq!(rows[5], "  観戦コード入力", "{rows:?}");
    shot(b, "7_menu_failure");
    assert_eq!(
        shown,
        [
            "1_list",
            "1b_watch_list",
            "1c_watch_empty",
            "2_input",
            "3_menu_waiting",
            "4_band_waiting",
            "5_corner_linking",
            "6_corner_failure",
            "7_menu_failure"
        ]
    );
}

#[test]
fn the_spectate_path_does_not_allocate() {
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_room(RoomItem::On(RoomBuf::from_name("init-name").unwrap()));
    let s = spec();
    let mut g = Quiet {
        screen: 6,
        cursor: 4,
        word: 0,
        im2: InputState::new(),
        fed: [0; 3],
        typed: [0; 8],
        typed_n: 0,
        gate: false,
    };
    let f = facts();
    let put = |g: &mut Quiet, text: &str| {
        for (d, u) in g.typed.iter_mut().zip(text.encode_utf16()) {
            *d = u;
        }
        g.typed_n = text.encode_utf16().count().min(8);
    };
    let note = |seq: u32, state: CodeState, event: Event| Note {
        seq,
        event,
        state,
        room: higanr_core::net_menu::sanitize_room("Watch-room", |_| true),
        name: higanr_core::net_menu::sanitize_name(b"peer", |_| true),
        peer_ver: 7,
        since: 1_000_000 - 61,
        ..Note::default()
    };
    let mut draws = 0usize;
    let mut seq = 10u32;
    for round in 0..2 {
        let before = crate::test_alloc::count();
        // メニューを開く → 「ルーム名」を決定して入力へ → 打ってEnter → 下の観戦の「ルームマッチ」を決定する。
        // ルーム名が設定済みになるので「ルームマッチ」は入力を経ずにその名前で始まる。
        // 前の周の終わりの状態のままだと項目が観戦者のものになるので何も待っていない状態から始める。
        seq += 1;
        link.publish(&note(seq, CodeState::Idle, Event::None));
        // 2回目に開いたときのカーソルは前回決定した観戦の「ルームマッチ」なので「ルーム名」へは上へ動かす。
        let to_name = if round == 0 { DOWN } else { UP };
        for w in [Z, 0, to_name, 0, to_name, 0, Z, 0, 0, 0, 0, 0, 0, 0, 0] {
            g.word = w;
            let _ = ui.tick(&mut g, &f);
        }
        put(&mut g, "ＡＢc-_.あ");
        let _ = ui.tick(&mut g, &f);
        for _ in 0..4 {
            put(&mut g, "\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}");
            let _ = ui.tick(&mut g, &f);
        }
        put(&mut g, "spec-1\r");
        let _ = ui.tick(&mut g, &f);
        for w in [0, DOWN, 0, DOWN, 0, Z, 0] {
            g.word = w;
            let _ = ui.tick(&mut g, &f);
        }
        for st in [
            (CodeState::SpectateJoining, Event::RoomJoining),
            (CodeState::SpectateWaiting, Event::RoomWaiting),
            (CodeState::SpectateLinking, Event::SpectatePeer),
        ] {
            seq += 1;
            link.publish(&note(seq, st.0, st.1));
            for w in [0, 0, 0] {
                g.word = w;
                let _ = ui.tick(&mut g, &f);
            }
            draws += draw_board(b, &s, 640, 480, &mut |v| {
                assert!(v.len() % 6 == 0);
            });
        }
        for w in [Z, 0, 0] {
            g.word = w;
            let _ = ui.tick(&mut g, &f);
        }
        for ev in [
            Event::SpectateUnresponsive,
            Event::SpectateRefused,
            Event::SpectateBadCode,
            Event::SpectateOtherVersion,
            Event::SpectateGaveUp,
            Event::SpectateNoLink,
            Event::SpectateEnded,
            Event::SpectateCancelled,
            Event::SpectateFullEnded,
            Event::SpectateFull,
            Event::SpectateCodeFull,
        ] {
            seq += 1;
            link.publish(&note(seq, CodeState::SpectateIdle, ev));
            for w in [0, 0] {
                g.word = w;
                let _ = ui.tick(&mut g, &f);
            }
            draws += draw_board(b, &s, 640, 480, &mut |v| {
                assert!(v.len() % 6 == 0);
            });
        }
        for w in [X, 0, 0, 0] {
            g.word = w;
            let _ = ui.tick(&mut g, &f);
        }
        draws += draw_board(b, &s, 640, 480, &mut |v| {
            assert!(v.len() % 6 == 0);
        });
        let after = crate::test_alloc::count();
        if round == 1 {
            assert_eq!(after, before, "観戦のルームマッチの経路で確保した");
        }
    }
    assert!(draws >= 20, "盤を描く経路を通っていない（{draws}）");
    let mut orders = Vec::new();
    while let Some(o) = link.take_order() {
        orders.push(o);
    }
    assert_eq!(
        orders,
        [
            Order::Spectate,
            Order::SpectateCancel,
            Order::Spectate,
            Order::SpectateCancel
        ],
        "指示の経路を通っていない"
    );
    assert_eq!(
        link.spectate_name(),
        RoomBuf::from_name("spec-1"),
        "決めた名が観戦の入れ物に届いていない"
    );
    assert_eq!(link.room_name(), None);
}

#[test]
fn the_watch_input_path_does_not_allocate() {
    use crate::netplay::Phase;
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_room(RoomItem::On(RoomBuf::from_name("init-name").unwrap()));
    let (mut wp, mut net) = watch_rig();
    let mut g = Quiet {
        screen: 6,
        cursor: 4,
        word: 0,
        im2: InputState::new(),
        fed: [0; 3],
        typed: [0; 8],
        typed_n: 0,
        gate: false,
    };
    let note = |seq: u32, state: CodeState, event: Event| Note {
        seq,
        event,
        state,
        room: higanr_core::net_menu::sanitize_room("Watch-room", |_| true),
        name: higanr_core::net_menu::sanitize_name(b"peer", |_| true),
        since: 1_000_000 - 61,
        ..Note::default()
    };
    let mut seq = 10u32;
    let _ = watch_input(&mut ui, &mut g, &mut wp, &mut net, 1_000_000);
    for round in 0..2 {
        let before = crate::test_alloc::count();
        wp.set_phase_for_test(Phase::Unconnected);
        g.screen = 6;
        g.cursor = 4;
        for w in [Z, 0, 0] {
            g.word = w;
            let _ = watch_input(&mut ui, &mut g, &mut wp, &mut net, 1_000_000);
        }
        for st in [
            (CodeState::SpectateJoining, Event::RoomJoining),
            (CodeState::SpectateWaiting, Event::RoomWaiting),
            (CodeState::SpectateLinking, Event::SpectatePeer),
        ] {
            seq += 1;
            link.publish(&note(seq, st.0, st.1));
            for w in [0, 0, 0] {
                g.word = w;
                let _ = watch_input(&mut ui, &mut g, &mut wp, &mut net, 1_000_000);
            }
        }
        for w in [X, 0, 0, 0] {
            g.word = w;
            let _ = watch_input(&mut ui, &mut g, &mut wp, &mut net, 1_000_000);
        }
        wp.set_phase_for_test(Phase::Selecting);
        g.cursor = 2;
        for _ in 0..40 {
            g.word = 0;
            let _ = watch_input(&mut ui, &mut g, &mut wp, &mut net, 1_000_000);
        }
        g.screen = 7;
        g.cursor = 0;
        for _ in 0..20 {
            g.word = 0;
            let _ = watch_input(&mut ui, &mut g, &mut wp, &mut net, 1_000_000);
        }
        seq += 1;
        link.publish(&note(seq, CodeState::Idle, Event::SpectateEnded));
        for _ in 0..4 {
            g.word = 0;
            let _ = watch_input(&mut ui, &mut g, &mut wp, &mut net, 1_000_000);
        }
        ui.after_watch_teardown();
        let after = crate::test_alloc::count();
        if round == 1 {
            assert_eq!(after, before, "観戦者の入れ物の入力の経路で確保した");
        }
    }
    assert!(
        ui.stats().auto_presses > 0,
        "自動の前進の経路を通っていない"
    );
    assert!(ui.stats().opened > 0, "入口の判定の経路を通っていない");
}

#[test]
fn a_desynced_match_shows_two_warning_lines_stays_frozen_and_esc_clears_them() {
    use crate::netplay::fake::{FRAME_US, FakeGame, FakeNet};
    use crate::netplay::{CheckSource, Phase};
    let (mut na, mut nb, clock) = FakeNet::pair(
        std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
        std::net::SocketAddr::from(([127, 0, 0, 1], 2)),
        2_000,
    );
    let cfg = crate::netplay::Config {
        check: CheckSource::Game,
        ..crate::netplay::Config::default()
    };
    let mut np_a = NetPlay::new(pair_link_cfg(2, 0xF000), cfg, &mut na);
    let mut np_b = NetPlay::new(pair_link_cfg(1, 1), cfg, &mut nb);
    let (mut ui_a, _la, board_a) = new_ui();
    let (mut ui_b, _lb, board_b) = new_ui();
    let mk = |seed| {
        let mut g = FakeGame::new(seed, 300, 1, 1);
        g.menu_before_decide = 20;
        g.load_first = 3;
        g
    };
    let (mut ga, mut gb) = (mk(0xA), mk(0xB));
    ga.corrupt_at = Some(40);
    let views = std::cell::Cell::new([None::<bool>; 2]);
    let mut step = |ga: &mut FakeGame, gb: &mut FakeGame| {
        clock.set(clock.get() + FRAME_US);
        let mut acts = [Action::Local; 2];
        ga.begin();
        let (a, _) = net_input(Some(&mut ui_a), ga, &mut np_a, &mut na, 1_000_000);
        ga.after(a, &mut np_a);
        acts[0] = a;
        gb.begin();
        let (b, _) = net_input(Some(&mut ui_b), gb, &mut np_b, &mut nb, 1_000_000);
        gb.after(b, &mut np_b);
        acts[1] = b;
        views.set([&np_a, &np_b].map(|np| crate::replay_save::NetView::of(np).map(|v| v.desynced)));
        (
            acts,
            np_a.is_stopped(),
            np_b.is_stopped(),
            [np_a.phase(), np_b.phase()],
        )
    };
    let mut k = 0;
    loop {
        let (_, sa, sb, _) = step(&mut ga, &mut gb);
        // 自動保存へ渡す値にも止めたマッチの印が立つ。止める前は立たない。止めたマッチは保存しない。
        assert_eq!(
            views.get()[0].unwrap_or(false),
            sa,
            "A の印が止めた状態と食い違う"
        );
        assert_eq!(
            views.get()[1].unwrap_or(false),
            sb,
            "B の印が止めた状態と食い違う"
        );
        if sa && sb {
            break;
        }
        k += 1;
        assert!(k < 5_000, "止まらない");
    }
    assert_eq!(views.get(), [Some(true), Some(true)]);
    let mut phases = [Phase::Unconnected; 2];
    for _ in 0..5 {
        phases = step(&mut ga, &mut gb).3;
    }
    let want = [
        "同期がずれたため、試合を終了しました。",
        "zipにしたlogsフォルダを添えて、開発者に伝えてください（Escでメニューへ）。",
    ];
    for (who, b) in [("A", board_a), ("B", board_b)] {
        assert_eq!(
            b.show() & (SHOW_TL0 | SHOW_TL1),
            SHOW_TL0 | SHOW_TL1,
            "{who}"
        );
        assert_eq!(row_text(b, ROW_TL0), want[0], "{who}");
        assert_eq!(row_text(b, ROW_TL1), want[1], "{who}");
        for row in [ROW_TL0, ROW_TL1] {
            let mut buf = [0u8; MAX_TEXT_UTF8];
            let style = b.read_row(row, &mut buf).map(|(_, s)| s);
            assert_eq!(style, Some(RowStyle::Warn), "{who}: 警告の色でない");
        }
    }
    assert_eq!(phases, [Phase::Ended, Phase::Ended]);
    let frozen = |g: &FakeGame| (g.rng, g.recs.len(), g.local);
    let (fa, fb) = (frozen(&ga), frozen(&gb));
    let before = crate::test_alloc::count();
    for _ in 0..60 {
        let (acts, _, _, _) = step(&mut ga, &mut gb);
        assert_eq!(acts, [Action::RenderOnly, Action::RenderOnly]);
    }
    let after = crate::test_alloc::count();
    assert_eq!(
        (frozen(&ga), frozen(&gb)),
        (fa, fb),
        "止めた後にゲームが動いた"
    );
    assert_eq!(after, before, "止めている間の入力の経路が確保した");
    ga.esc_down = false;
    step(&mut ga, &mut gb);
    ga.esc_down = true;
    let (acts, _, sb, _) = step(&mut ga, &mut gb);
    assert_eq!(acts, [Action::Local, Action::RenderOnly]);
    assert!(sb);
    step(&mut ga, &mut gb);
    assert_eq!(
        views.get()[0],
        Some(true),
        "Esc で戻った後に止めた試合の印が消えた（最後まで遊んだ試合を保存してしまう）"
    );
    assert_eq!(
        board_a.show() & (SHOW_TL0 | SHOW_TL1),
        0,
        "戻った後も 2 行が残る"
    );
    assert_eq!(
        board_b.show() & (SHOW_TL0 | SHOW_TL1),
        SHOW_TL0 | SHOW_TL1,
        "止めたままの B の 2 行が消えた"
    );
}

// ---- 観戦コードのコピー（Ctrl+C） ----

use crate::digit_keys::{C_BIT as K_C, CTRL_BIT as K_CTRL, MOD_BIT as K_MOD};

fn linked(host: bool) -> UiFacts {
    UiFacts {
        conn: Conn::Connected {
            seat: Seat::P1,
            host,
            shape: Some((Mode::Rollback, 1)),
            watch_off: false,
        },
        net: NetPhase::Open,
        ..facts()
    }
}

/// 本物のキーの読み取りを`keys`にして1 tick回す。
fn tick_keys(g: &mut Fake, ui: &mut NetUi, f: &UiFacts, keys: Option<u16>) {
    g.keys = keys;
    g.step(ui, f, 0);
}

fn orders(link: &UiLink) -> Vec<Order> {
    std::iter::from_fn(|| link.take_order()).collect()
}

fn row_style(b: &Board, i: usize) -> RowStyle {
    let mut buf = [0u8; MAX_TEXT_UTF8];
    b.read_row(i, &mut buf).map(|(_, s)| s).unwrap()
}

/// 押した瞬間に監視の処理へ1回だけ頼む。押しっぱなしでは繰り返さない。
/// ホストでもゲストでも、相手が見つかった間でも接続した後でも、メニューの場面でもマッチの場面でも同じ。
#[test]
fn ctrl_c_asks_the_watcher_once_per_press_while_linked() {
    for (name, f, scene) in [
        ("ホスト・メニューの場面", linked(true), (SCENE_MENU, 0)),
        ("ホスト・マッチの場面", linked(true), (SCENE_MATCH, 0)),
        ("ゲスト", linked(false), (SCENE_MENU, 0)),
        ("見つかった", found_facts(false), (SCENE_MENU, 0)),
    ] {
        let (mut ui, link, _b) = new_ui();
        let mut g = Fake::on_screen(8, 0);
        g.scenes = scene;
        tick_keys(&mut g, &mut ui, &f, Some(0));
        tick_keys(&mut g, &mut ui, &f, Some(K_CTRL));
        tick_keys(&mut g, &mut ui, &f, Some(0));
        tick_keys(&mut g, &mut ui, &f, Some(K_C));
        tick_keys(&mut g, &mut ui, &f, Some(0));
        assert_eq!(orders(&link), [], "{name}: Ctrl だけ・C だけで頼んだ");
        tick_keys(&mut g, &mut ui, &f, Some(K_C | K_CTRL));
        assert_eq!(orders(&link), [Order::SpectateCopy], "{name}");
        for _ in 0..30 {
            tick_keys(&mut g, &mut ui, &f, Some(K_C | K_CTRL));
        }
        assert_eq!(orders(&link), [], "{name}: 押しっぱなしで繰り返した");
        tick_keys(&mut g, &mut ui, &f, Some(K_CTRL));
        tick_keys(&mut g, &mut ui, &f, Some(K_C | K_CTRL));
        assert_eq!(orders(&link), [Order::SpectateCopy], "{name}: 押し直し");
        assert_eq!(ui.stats().copy_asks, 2, "{name}");
    }
}

/// 接続する前はキーを読まない。接続した後も次の押下では頼まない:
/// - 接続する前から押したままのキー
/// - 読めない間に押されたキー
/// - AltやWinと一緒のキー
/// - 台本の実行での本物のキー
#[test]
fn ctrl_c_is_ignored_before_the_link_after_a_gap_with_alt_and_in_a_scripted_run() {
    let (mut ui, link, _b) = new_ui();
    let mut g = Fake::on_screen(8, 0);
    for _ in 0..5 {
        tick_keys(&mut g, &mut ui, &facts(), Some(K_C | K_CTRL));
    }
    assert_eq!(g.keys_reads, 0, "つながる前にキーを読んだ");
    let f = linked(true);
    tick_keys(&mut g, &mut ui, &f, Some(K_C | K_CTRL));
    assert_eq!(orders(&link), [], "押したままつながって頼んだ");
    tick_keys(&mut g, &mut ui, &f, Some(0));
    tick_keys(&mut g, &mut ui, &f, None);
    tick_keys(&mut g, &mut ui, &f, Some(K_C | K_CTRL));
    assert_eq!(orders(&link), [], "読めない間から押していたキーで頼んだ");
    tick_keys(&mut g, &mut ui, &f, Some(0));
    tick_keys(&mut g, &mut ui, &f, Some(K_C | K_CTRL | K_MOD));
    tick_keys(&mut g, &mut ui, &f, Some(K_C | K_CTRL));
    assert_eq!(orders(&link), [], "Alt・Win と一緒の C で頼んだ");
    tick_keys(&mut g, &mut ui, &f, Some(0));
    tick_keys(&mut g, &mut ui, &f, Some(K_C | K_CTRL));
    assert_eq!(orders(&link), [Order::SpectateCopy]);
    // 台本の実行は本物のキーを読まない。
    let (mut ui, link, _b) = new_ui();
    let mut g = Fake::on_screen(8, 0);
    g.scripted = true;
    for k in [0, K_C | K_CTRL, 0, K_C | K_CTRL] {
        tick_keys(&mut g, &mut ui, &f, Some(k));
    }
    assert_eq!((g.keys_reads, orders(&link)), (0, vec![]));
}

#[test]
fn a_scripted_copy_press_asks_once_and_only_while_linked_in_a_scripted_run() {
    let f = linked(true);
    let (mut ui, link, _b) = new_ui();
    let mut g = Fake::on_screen(8, 0);
    g.scripted = true;
    g.copy_script_next = true;
    tick_keys(&mut g, &mut ui, &f, None);
    assert_eq!(orders(&link), [Order::SpectateCopy]);
    assert_eq!(g.keys_reads, 0, "台本の実行で本物のキーを読んだ");
    tick_keys(&mut g, &mut ui, &f, None);
    assert_eq!(orders(&link), [], "1 回の押下が 2 回の頼みになった");
    // 接続する前は台本の押下を取り出さずに残しておく。
    g.copy_script_next = true;
    tick_keys(&mut g, &mut ui, &facts(), None);
    assert_eq!(orders(&link), [], "つながる前に頼んだ");
    assert!(g.copy_script_next, "つながる前に押下を取り出した");
    // 台本でない実行は`copy_script`を見ない。
    g.scripted = false;
    tick_keys(&mut g, &mut ui, &f, Some(0));
    assert_eq!(orders(&link), [], "台本の無い実行で台本の押下を使った");
    assert_eq!(ui.stats().copy_asks, 1);
}

/// 頼んだ後に来た結果だけを左上の知らせの行に数秒間出す。メニューの場面でもマッチの場面でも同じ。
#[test]
fn the_copy_result_shows_for_a_few_seconds_after_asking_on_every_scene() {
    for scene in [(SCENE_MENU, 0), (SCENE_MATCH, 0)] {
        for (ev, text, style) in [
            (
                Event::SpectateCodeCopied,
                T_SPECTATE_CODE_COPIED.ja,
                RowStyle::Normal,
            ),
            (
                Event::SpectateCodeHostOnly,
                T_SPECTATE_CODE_HOST_ONLY.ja,
                RowStyle::Normal,
            ),
            (
                Event::SpectateCodeClipWrite,
                T_SPECTATE_CODE_COPY_FAILED.ja,
                RowStyle::Warn,
            ),
        ] {
            let (mut ui, link, b) = new_ui();
            let f = linked(true);
            let mut g = Fake::on_screen(8, 0);
            g.scenes = scene;
            let note = |seq| Note {
                seq,
                event: ev,
                ..Note::default()
            };
            // 頼んでいないのに来ていたイベントは出さない。
            link.publish(&note(5));
            tick_keys(&mut g, &mut ui, &f, Some(0));
            tick_keys(&mut g, &mut ui, &f, Some(0));
            assert_eq!(b.show() & SHOW_COPY, 0, "{ev:?}: 頼んでいないのに出た");
            tick_keys(&mut g, &mut ui, &f, Some(K_C | K_CTRL));
            tick_keys(&mut g, &mut ui, &f, Some(0));
            assert_eq!(b.show() & SHOW_COPY, 0, "{ev:?}: 結果が来る前に出た");
            link.publish(&note(6));
            tick_keys(&mut g, &mut ui, &f, Some(0));
            assert_eq!(b.show() & SHOW_COPY, SHOW_COPY, "{ev:?} {scene:?}");
            assert_eq!(row_text(b, ROW_COPY), text, "{ev:?}");
            assert_eq!(row_style(b, ROW_COPY), style, "{ev:?}");
            let at = |secs| UiFacts {
                now: f.now + secs,
                ..f
            };
            tick_keys(&mut g, &mut ui, &at(COPY_NOTICE_SECS - 1), Some(0));
            assert_eq!(b.show() & SHOW_COPY, SHOW_COPY, "{ev:?}: 消えるのが早い");
            tick_keys(&mut g, &mut ui, &at(COPY_NOTICE_SECS), Some(0));
            assert_eq!(b.show() & SHOW_COPY, 0, "{ev:?}: 消えない");
        }
    }
}

/// rollbackのマッチの間は`NetUi::tick`が呼ばれず毎フレーム`copy_tick`だけが呼ばれる。それだけでも依頼と結果の知らせが動く。
#[test]
fn copy_tick_alone_asks_and_shows_the_result() {
    let (mut ui, link, b) = new_ui();
    let mut g = Fake::on_screen(8, 0);
    g.scenes = (SCENE_MATCH, 0);
    let conn = linked(false).conn;
    let now = 1_000_000;
    g.keys = Some(0);
    ui.copy_tick(&mut g, conn, now);
    g.keys = Some(K_C | K_CTRL);
    ui.copy_tick(&mut g, conn, now);
    assert_eq!(orders(&link), [Order::SpectateCopy]);
    link.publish(&Note {
        seq: 1,
        event: Event::SpectateCodeHostOnly,
        ..Note::default()
    });
    ui.copy_tick(&mut g, conn, now + 1);
    assert_eq!(row_text(b, ROW_COPY), T_SPECTATE_CODE_HOST_ONLY.ja);
    ui.copy_tick(&mut g, Conn::Waiting, now + 2);
    assert_eq!(b.show() & SHOW_COPY, 0, "つながりが終わった後も残った");
}

/// 案内を出すのは次の条件が全部そろったときだけ:
/// - 対戦のホスト
/// - iniの`[spectate] enable`が1
/// - 接続したことを知らせる行が出ている間（画面7まで）
#[test]
fn the_hint_shows_only_to_a_host_with_spectating_on_while_the_connected_line_shows() {
    let build = |on: bool| {
        let link = Arc::new(UiLink::new());
        let b = board();
        let ui = NetUi::new(ini(), Arc::clone(&link), b).with_spectate_hint(on);
        (ui, link, b)
    };
    for screen in [6, 7] {
        let (mut ui, _l, b) = build(true);
        let mut g = Fake::on_screen(screen, 0);
        g.step(&mut ui, &linked(true), 0);
        assert_eq!(b.show() & SHOW_COPY, SHOW_COPY, "画面 {screen}");
        assert_eq!(row_text(b, ROW_COPY), T_SPECTATE_CODE_HINT.ja);
        assert_eq!(row_style(b, ROW_COPY), RowStyle::Hint);
        assert_eq!(
            row_text(b, ROW_TL0).chars().next(),
            Some('接'),
            "案内は「つながりました」の行の続き"
        );
    }
    let hidden = |name: &str, on: bool, f: &UiFacts, screen: u32| {
        let (mut ui, _l, b) = build(on);
        let mut g = Fake::on_screen(screen, 0);
        g.step(&mut ui, f, 0);
        assert_eq!(b.show() & SHOW_COPY, 0, "{name}");
    };
    hidden("ゲストに出た", true, &linked(false), 7);
    hidden("観戦を切ったホストに出た", false, &linked(true), 7);
    hidden(
        "つながった行が消える画面 8 に残った",
        true,
        &linked(true),
        8,
    );
    hidden("つながる前に出た", true, &facts(), 7);
    hidden("見つかった間に出た", true, &found_facts(false), 7);
    // 英語。
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_spectate_hint(true)
        .with_lang(Lang::En, None);
    let mut g = Fake::on_screen(7, 0);
    g.step(&mut ui, &linked(true), 0);
    assert_eq!(row_text(b, ROW_COPY), T_SPECTATE_CODE_HINT.en);
    // 結果が出ている間は案内の代わりに結果を出して結果が消えたら案内に戻る。画面8へ進めば案内も消える。
    g.keys = Some(0);
    g.step(&mut ui, &linked(true), 0);
    g.keys = Some(K_C | K_CTRL);
    g.step(&mut ui, &linked(true), 0);
    link.publish(&Note {
        seq: 3,
        event: Event::SpectateCodeCopied,
        ..Note::default()
    });
    g.keys = Some(0);
    g.step(&mut ui, &linked(true), 0);
    assert_eq!(row_text(b, ROW_COPY), T_SPECTATE_CODE_COPIED.en);
    let later = UiFacts {
        now: 1_000_000 + COPY_NOTICE_SECS,
        ..linked(true)
    };
    g.step(&mut ui, &later, 0);
    assert_eq!(row_text(b, ROW_COPY), T_SPECTATE_CODE_HINT.en);
    g.view = Some(MenuView {
        screen: 8,
        sub: 1,
        ..MenuView::default()
    });
    g.step(&mut ui, &later, 0);
    assert_eq!(b.show() & SHOW_COPY, 0);
}

#[test]
fn a_player_whose_opponent_refuses_watching_sees_that_instead_of_the_copy_hint() {
    let off = |host: bool| UiFacts {
        conn: Conn::Connected {
            seat: Seat::P1,
            host,
            shape: Some((Mode::Rollback, 1)),
            watch_off: true,
        },
        net: NetPhase::Open,
        ..facts()
    };
    for host in [true, false] {
        let link = Arc::new(UiLink::new());
        let b = board();
        let mut ui = NetUi::new(ini(), Arc::clone(&link), b).with_spectate_hint(true);
        let mut g = Fake::on_screen(7, 0);
        g.step(&mut ui, &off(host), 0);
        assert_eq!(b.show() & SHOW_COPY, SHOW_COPY, "ホスト {host}");
        assert_eq!(
            row_text(b, ROW_COPY),
            T_SPECTATE_PEER_OFF.ja,
            "ホスト {host}"
        );
        assert_eq!(row_style(b, ROW_COPY), RowStyle::Hint);
        // Ctrl+Cの結果は左上の知らせに出る。
        g.keys = Some(0);
        g.step(&mut ui, &off(host), 0);
        g.keys = Some(K_C | K_CTRL);
        g.step(&mut ui, &off(host), 0);
        link.publish(&Note {
            seq: 5,
            event: Event::SpectateCodePeerOff,
            ..Note::default()
        });
        g.keys = Some(0);
        g.step(&mut ui, &off(host), 0);
        assert_eq!(
            row_text(b, ROW_COPY),
            T_SPECTATE_CODE_PEER_OFF.ja,
            "ホスト {host}"
        );
    }
    // 自分が許可していなければ何も出さない。
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b).with_spectate_hint(false);
    let mut g = Fake::on_screen(7, 0);
    g.step(&mut ui, &off(true), 0);
    assert_eq!(b.show() & SHOW_COPY, 0);
}

/// 後始末（再接続）で案内も結果も待ちも消える。知らせの行は盤に描かれる。
#[test]
fn the_copy_row_is_cleared_on_teardown_and_drawn_on_the_board() {
    let (mut ui, link, b) = new_ui();
    let mut g = Fake::on_screen(8, 0);
    let f = linked(true);
    tick_keys(&mut g, &mut ui, &f, Some(0));
    tick_keys(&mut g, &mut ui, &f, Some(K_C | K_CTRL));
    link.publish(&Note {
        seq: 1,
        event: Event::SpectateCodeCopied,
        ..Note::default()
    });
    tick_keys(&mut g, &mut ui, &f, Some(0));
    assert_eq!(b.show() & SHOW_COPY, SHOW_COPY);
    let s = spec();
    assert_eq!(
        draw_board(b, &s, 640, 480, &mut |v| assert!(v.len() % 6 == 0)),
        1
    );
    ui.after_teardown(Conn::Finished);
    assert_eq!(b.show() & SHOW_COPY, 0);
    assert_eq!(draw_board(b, &s, 640, 480, &mut |_| {}), 0);
    // 後始末の後に前の依頼の結果が来ても出さない。
    link.publish(&Note {
        seq: 2,
        event: Event::SpectateCodeCopied,
        ..Note::default()
    });
    tick_keys(&mut g, &mut ui, &facts(), Some(0));
    assert_eq!(b.show() & SHOW_COPY, 0);
}

// ---- 新しいバージョンの知らせ ----

thread_local! {
    static ASKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static FOUND_RAW: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn fake_ask() {
    ASKS.with(|a| a.set(a.get() + 1));
}

fn fake_found() -> u32 {
    FOUND_RAW.with(std::cell::Cell::get)
}

fn asks() -> u32 {
    ASKS.with(std::cell::Cell::get)
}

fn news_is_out(f: Found) {
    FOUND_RAW.with(|c| c.set(f.to_raw()));
}

fn the_news() -> Found {
    Found::Newer(higanr_core::update_notice::Version::new(1, 2, 3))
}

const BUILD: u32 = 7;

fn update_ui(build: u32) -> (NetUi, &'static Board) {
    let b = board();
    let ui = NetUi::new(ini(), Arc::new(UiLink::new()), b).with_update_check(
        Some(UpdateHooks {
            ask: fake_ask,
            found: fake_found,
        }),
        build,
    );
    (ui, b)
}

fn at(f: &UiFacts, secs: u64) -> UiFacts {
    UiFacts {
        now: f.now + secs,
        ..*f
    }
}

/// 「妖怪 対 妖怪」の決定でメニューを開く（画面6・カーソル4で決定を押して離す）。
fn open_the_menu(g: &mut Fake, ui: &mut NetUi, f: &UiFacts) {
    g.step(ui, f, Z);
    g.step(ui, f, 0);
    assert!(ui.menu_active(), "メニューが開かない");
}

#[test]
fn opening_the_menu_asks_but_not_again_within_ten_minutes() {
    let (mut ui, _b) = update_ui(BUILD);
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(asks(), 0, "開く前に頼んだ");
    open_the_menu(&mut g, &mut ui, &facts());
    assert_eq!(asks(), 1);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(asks(), 1, "開いている間に毎 tick 頼んだ");
    // 閉じて10分より前に開き直しても取りに行かない。
    ui.menu.reset();
    open_the_menu(&mut g, &mut ui, &at(&facts(), 599));
    assert_eq!(asks(), 1, "10 分より前の開き直しで頼んだ");
    ui.menu.reset();
    g.step(&mut ui, &at(&facts(), 600), 0);
    open_the_menu(&mut g, &mut ui, &at(&facts(), 600));
    assert_eq!(asks(), 2, "10 分たったのに頼まない");
}

#[test]
fn a_dev_build_or_no_hooks_never_ask_nor_read_the_end_menu() {
    let (mut ui, _b) = update_ui(0);
    let mut g = Fake::on_match_screen(4);
    g.end_menu = true;
    open_the_menu(&mut g, &mut ui, &facts());
    for f in [linked(true), at(&linked(true), 100_000)] {
        g.step(&mut ui, &f, 0);
    }
    assert_eq!((asks(), g.end_reads), (0, 0));
    let b = board();
    let mut bare = NetUi::new(ini(), Arc::new(UiLink::new()), b);
    let mut g2 = Fake::on_match_screen(4);
    open_the_menu(&mut g2, &mut bare, &facts());
    g2.step(&mut bare, &linked(true), 0);
    assert_eq!((asks(), g2.end_reads), (0, 0), "設定が無いのに動いた");
}

#[test]
fn a_connection_asks_once_and_the_end_menu_waits_thirty_minutes() {
    let (mut ui, _b) = update_ui(BUILD);
    let mut g = Fake::on_screen(8, 0);
    g.scenes = (SCENE_MATCH, 0);
    let f = linked(true);
    g.step(&mut ui, &facts(), 0);
    g.step(&mut ui, &f, 0);
    assert_eq!(asks(), 1, "接続が成立したときに頼まない");
    g.step(&mut ui, &f, 0);
    assert_eq!(asks(), 1);
    // マッチ終了時のメニューで取りに行くのは前の確認から30分たってから。
    g.end_menu = true;
    g.step(&mut ui, &at(&f, 1799), 0);
    assert_eq!(asks(), 1, "30 分より前に頼んだ");
    g.end_menu = false;
    g.step(&mut ui, &at(&f, 1800), 0);
    g.end_menu = true;
    g.step(&mut ui, &at(&f, 1800), 0);
    assert_eq!(asks(), 2, "30 分たったのに頼まない");
    g.step(&mut ui, &at(&f, 1801), 0);
    assert_eq!(asks(), 2, "出ている間に毎 tick 頼んだ");
}

#[test]
fn the_end_menu_does_nothing_without_a_connection() {
    let (mut ui, b) = update_ui(BUILD);
    news_is_out(the_news());
    let mut g = Fake::on_screen(8, 0);
    g.scenes = (SCENE_MATCH, 0);
    g.end_menu = true;
    for f in [facts(), found_facts(false)] {
        g.step(&mut ui, &f, 0);
        assert_eq!(b.show() & SHOW_UPDATE, 0, "接続していないのに出た");
    }
    assert_eq!(g.end_reads, 0, "接続していないのに読んだ");
}

#[test]
fn once_found_it_stops_asking_and_shows_on_the_end_menu_only_when_connected() {
    let (mut ui, b) = update_ui(BUILD);
    let mut g = Fake::on_screen(8, 0);
    g.scenes = (SCENE_MATCH, 0);
    let f = linked(true);
    g.step(&mut ui, &f, 0);
    assert_eq!(asks(), 1);
    news_is_out(the_news());
    // 試合中（マッチ終了時のメニューが出ていない）は出さない。
    g.step(&mut ui, &f, 0);
    assert_eq!(b.show() & SHOW_UPDATE, 0, "試合中に出た");
    g.end_menu = true;
    g.step(&mut ui, &f, 0);
    assert_eq!(b.show() & SHOW_UPDATE, SHOW_UPDATE);
    assert_eq!(
        row_text(b, ROW_UPD0),
        "新しいバージョンがリリースされています（v1.2.3）"
    );
    assert_eq!(
        row_text(b, ROW_UPD1),
        "更新する場合は開いている花映塚を閉じ、HiganRTool.exeから起動しなおしてください。"
    );
    assert_eq!(row_style(b, ROW_UPD0), RowStyle::Notice);
    assert_eq!(row_style(b, ROW_UPD1), RowStyle::Notice);
    // 見つかった後は時間がたってもマッチ終了時のメニューが新しく出ても取りに行かない。
    for k in 1..4u64 {
        g.end_menu = false;
        g.step(&mut ui, &at(&f, k * 100_000), 0);
        g.end_menu = true;
        g.step(&mut ui, &at(&f, k * 100_000), 0);
    }
    assert_eq!(asks(), 1, "見つかった後に頼んだ");
    assert_eq!(b.show() & SHOW_UPDATE, SHOW_UPDATE);
    // マッチ終了時のメニューが消えれば左上の行も消える。
    g.end_menu = false;
    g.step(&mut ui, &f, 0);
    assert_eq!(
        b.show() & SHOW_UPDATE,
        0,
        "終わりのメニューが消えても残った"
    );
    // 接続が終わればマッチ終了時のメニューが出ていても出さない。
    g.end_menu = true;
    g.step(&mut ui, &f, 0);
    assert_eq!(b.show() & SHOW_UPDATE, SHOW_UPDATE);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(b.show() & SHOW_UPDATE, 0, "接続が終わった後も残った");
}

#[test]
fn the_notice_is_in_english_and_without_a_version_when_the_display_is_unreadable() {
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::new(UiLink::new()), b)
        .with_lang(Lang::En, None)
        .with_update_check(
            Some(UpdateHooks {
                ask: fake_ask,
                found: fake_found,
            }),
            BUILD,
        );
    news_is_out(Found::Newer(None));
    let mut g = Fake::on_screen(8, 0);
    g.scenes = (SCENE_MATCH, 0);
    g.end_menu = true;
    g.step(&mut ui, &linked(true), 0);
    assert_eq!(row_text(b, ROW_UPD0), "A new version has been released");
    assert_eq!(
        row_text(b, ROW_UPD1),
        "To update, close the game and restart it from HiganRTool.exe."
    );
}

#[test]
fn the_notice_goes_under_the_menu_while_it_is_open_and_not_in_the_corner() {
    let (mut ui, b) = update_ui(BUILD);
    news_is_out(the_news());
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), 0);
    open_the_menu(&mut g, &mut ui, &facts());
    g.step(&mut ui, &facts(), 0);
    let rows = menu_rows(b);
    let n = rows.len();
    assert_eq!(
        rows[n - 2],
        "新しいバージョンがリリースされています（v1.2.3）"
    );
    assert_eq!(
        rows[n - 1],
        "更新する場合は開いている花映塚を閉じ、HiganRTool.exeから起動しなおしてください。"
    );
    assert_eq!(row_style(b, n - 1), RowStyle::Notice);
    assert_eq!(b.show() & SHOW_UPDATE, 0, "メニューの間に左上へも出た");
    // 接続していてマッチ終了時のメニューが出ていてもネット対戦メニューが開いている間は左上に出さない。
    let f = linked(true);
    g.end_menu = true;
    g.step(&mut ui, &f, 0);
    assert_eq!(b.show() & SHOW_UPDATE, 0);
}

#[test]
fn the_notice_rows_are_drawn_after_the_other_corner_rows() {
    let (mut ui, b) = update_ui(BUILD);
    news_is_out(the_news());
    let mut g = Fake::on_screen(8, 0);
    g.scenes = (SCENE_MATCH, 0);
    g.end_menu = true;
    g.step(&mut ui, &linked(true), 0);
    let notice_bits = b.show() & SHOW_UPDATE;
    assert_eq!(notice_bits, SHOW_UPDATE);
    let s = spec();
    // 描いたまとまりごとの (左端, 右端, 上端, 下端)。
    let extents = |show: u32| {
        b.set_show(show);
        let mut out = Vec::new();
        draw_board(b, &s, 640, 480, &mut |v| {
            assert!(v.len() % 6 == 0);
            let f = |pick: fn(&Vertex) -> f32, init: f32, step: fn(f32, f32) -> f32| {
                v.iter().map(pick).fold(init, step)
            };
            out.push((
                f(|p| p.x, f32::MAX, f32::min),
                f(|p| p.x, f32::MIN, f32::max),
                f(|p| p.y, f32::MAX, f32::min),
                f(|p| p.y, f32::MIN, f32::max),
            ));
        });
        out
    };
    let only = extents(notice_bits);
    assert_eq!(only.len(), 2, "知らせだけなら 2 行ぶんのまとまり");
    assert!(only[0].2 < only[1].2, "{only:?}");
    // 左上の行の置き場（上の枠の下）から始まる。
    assert!(
        only[0].2 >= (TL_Y as f32) - 1.0 - lay::PAD as f32,
        "{only:?}"
    );

    // 観戦コードの知らせ（左上の続き）と名前の帯を同時に出す。知らせの行はそれらより下。
    b.set_row(ROW_COPY, "copy", RowStyle::Hint);
    b.set_row(ROW_NAME_L, "1P ab", RowStyle::Normal);
    b.set_row(ROW_NAME_R, "cd 2P", RowStyle::Normal);
    let copy_alone = extents(SHOW_COPY);
    assert_eq!(copy_alone.len(), 1);
    let all = extents(notice_bits | SHOW_COPY | SHOW_NAMES);
    assert_eq!(
        all.len(),
        5,
        "観戦コードの知らせ 1 ＋ 知らせ 2 ＋ 名前の帯 2"
    );
    let width = |e: &(f32, f32, f32, f32)| e.1 - e.0;
    let copy: Vec<_> = all
        .iter()
        .filter(|e| width(e) == width(&copy_alone[0]))
        .collect();
    assert_eq!(
        copy.len(),
        1,
        "観戦コードの知らせのまとまりが見つからない: {all:?}"
    );
    let bands: Vec<_> = all.iter().filter(|e| e.2 < 1.0).collect();
    assert_eq!(bands.len(), 2, "名前の帯は上の枠の高さ: {all:?}");
    let bands_bottom = bands.iter().map(|e| e.3).fold(f32::MIN, f32::max);
    let notice: Vec<_> = all
        .iter()
        .filter(|e| e.2 >= 1.0 && width(e) != width(&copy_alone[0]))
        .collect();
    assert_eq!(notice.len(), 2, "{all:?}");
    for n in &notice {
        assert!(n.2 > copy[0].2, "知らせが観戦コードの知らせより上: {all:?}");
        assert!(n.2 >= bands_bottom, "知らせが名前の帯と重なる: {all:?}");
    }
}

// ---- 入力欄のコピー（Ctrl+C）と貼り付け（Ctrl+V） ----

use higanr_core::net_menu::{ClipField, ClipJob};
use std::cell::{Cell, RefCell};

thread_local! {
    // コピーと貼り付けの偽の仕事。スレッドは作らず、検査が`CLIP_DONE`に結果を置くとその時点で届く。
    // CLIP_ASKS = 受けた依頼、CLIP_DONE = 依頼の番号と結果、CLIP_TAKES = 結果を読みに来た回数
    static CLIP_ASKS: RefCell<Vec<ClipAsk>> = const { RefCell::new(Vec::new()) };
    static CLIP_DONE: Cell<Option<(u32, ClipDone)>> = const { Cell::new(None) };
    static CLIP_TAKES: Cell<u32> = const { Cell::new(0) };
}

fn clip_ask(a: ClipAsk) -> bool {
    CLIP_ASKS.with_borrow_mut(|v| v.push(a));
    true
}

fn clip_take(id: u32) -> Option<ClipDone> {
    CLIP_TAKES.set(CLIP_TAKES.get() + 1);
    CLIP_DONE.get().filter(|d| d.0 == id).map(|d| d.1)
}

fn clip_asks() -> Vec<ClipAsk> {
    CLIP_ASKS.take()
}

const CLIP_HOOKS: ClipHooks = ClipHooks {
    ask: clip_ask,
    take: clip_take,
};

/// 「ルーム名」の欄を開く（初めの中身は`old`）。
fn open_clip_field(hooks: Option<ClipHooks>) -> (NetUi, Arc<UiLink>, &'static Board, Fake) {
    clip_asks();
    CLIP_DONE.set(None);
    CLIP_TAKES.set(0);
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_room(RoomItem::On(RoomBuf::from_name("old").unwrap()))
        .with_player_name(NameBuf::lossy("nick"), None)
        .with_clip_hooks(hooks);
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    cursor_to(&mut g, &mut ui, b, "ルーム名");
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(menu_rows(b)[2], "ルーム名: old|");
    (ui, link, b, g)
}

/// キーの文字`unit`を届ける。自動繰り返しとみなされないように前の押下から間を空ける。
fn press_clip(g: &mut Fake, ui: &mut NetUi, unit: u16) {
    for _ in 0..15 {
        g.step(ui, &facts(), 0);
    }
    g.typed.push_back(unit);
    g.step(ui, &facts(), 0);
}

#[test]
fn ctrl_v_asks_once_and_the_result_lands_in_the_field() {
    let (mut ui, link, b, mut g) = open_clip_field(Some(CLIP_HOOKS));
    assert_eq!(CLIP_TAKES.get(), 0, "頼む前に結果を読んだ");
    press_clip(&mut g, &mut ui, 0x16);
    press_clip(&mut g, &mut ui, 0x16);
    let asks = clip_asks();
    assert_eq!(asks.len(), 1, "結果を待つ間に頼み直した: {asks:?}");
    assert_eq!(asks[0].job, ClipJob::Paste(ClipField::Room));
    assert_eq!(menu_rows(b)[2], "ルーム名: old|");
    CLIP_DONE.set(Some((asks[0].id, ClipField::Room.pasted(&"n".repeat(33)))));
    g.step(&mut ui, &facts(), 0);
    let rows = menu_rows(b);
    assert_eq!(rows[2], format!("ルーム名: {}|", "n".repeat(32)));
    assert_eq!(
        rows[3],
        "字数が32文字を超えているので後ろの字を削りました。"
    );
    let takes = CLIP_TAKES.get();
    g.step(&mut ui, &facts(), 0);
    assert_eq!(CLIP_TAKES.get(), takes, "待っていないのに結果を読んだ");
    // 次の貼り付けは前の結果を使わず自分の結果を待つ。
    press_clip(&mut g, &mut ui, 0x16);
    let next = clip_asks()[0];
    g.typed.push_back(0x08);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(menu_rows(b)[2], format!("ルーム名: {}|", "n".repeat(31)));
    CLIP_DONE.set(Some((next.id, ClipField::Room.pasted("second"))));
    g.step(&mut ui, &facts(), 0);
    assert_eq!(menu_rows(b)[2], "ルーム名: second|");
    assert_eq!(link.take_order(), None);
}

#[test]
fn a_paste_result_after_the_field_closed_goes_nowhere() {
    let (mut ui, link, b, mut g) = open_clip_field(Some(CLIP_HOOKS));
    press_clip(&mut g, &mut ui, 0x16);
    let old = clip_asks()[0];
    g.step(&mut ui, &facts(), ESC);
    CLIP_DONE.set(Some((old.id, ClipField::Room.pasted("late"))));
    let takes = CLIP_TAKES.get();
    for _ in 0..3 {
        g.step(&mut ui, &facts(), 0);
    }
    assert_eq!(CLIP_TAKES.get(), takes, "閉じた後に結果を読んだ");
    // 別の欄（プレイヤー名）。
    open_settings(&mut g, &mut ui, b);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(menu_rows(b)[2], "プレイヤー名: nick|");
    press_clip(&mut g, &mut ui, 0x16);
    for _ in 0..3 {
        g.step(&mut ui, &facts(), 0);
    }
    assert_eq!(
        menu_rows(b)[2],
        "プレイヤー名: nick|",
        "前の欄の結果が入った"
    );
    let ask = clip_asks()[0];
    assert_eq!(ask.job, ClipJob::Paste(ClipField::Name));
    CLIP_DONE.set(Some((ask.id, ClipField::Name.pasted("new-nick"))));
    g.step(&mut ui, &facts(), 0);
    assert_eq!(menu_rows(b)[2], "プレイヤー名: new-nick|");
    assert_eq!(link.take_order(), None);
}

#[test]
fn ctrl_c_in_a_field_copies_the_field_and_never_the_watch_code() {
    let (mut ui, link, b, mut g) = open_clip_field(Some(CLIP_HOOKS));
    // 本物のキーも押したままにする。観戦コードのコピーが読むのは本物のキー。
    g.keys = Some(K_C | K_CTRL);
    g.typed.extend("er".encode_utf16());
    press_clip(&mut g, &mut ui, 0x03);
    let ask = clip_asks()[0];
    let ClipJob::Copy(text) = ask.job else {
        panic!("{ask:?}");
    };
    assert_eq!(text.as_str(), "older");
    assert_eq!((g.keys_reads, orders(&link)), (0, vec![]));
    assert_eq!(menu_rows(b)[2], "ルーム名: older|");
    // 押したまま接続しても観戦コードを頼まない。
    g.typed.push_back(0x03);
    g.step(&mut ui, &linked(true), 0);
    assert!(!ui.menu.wants_text());
    g.step(&mut ui, &linked(true), 0);
    assert_eq!(orders(&link), []);
    assert_eq!(clip_asks(), [], "接続で閉じる欄から頼んだ");
}

#[test]
fn a_clip_request_that_cannot_start_fails_at_once() {
    let refuse = ClipHooks {
        ask: |_| false,
        take: clip_take,
    };
    for hooks in [Some(refuse), None] {
        let (mut ui, _link, b, mut g) = open_clip_field(hooks);
        for (unit, notice) in [
            (0x16, higanr_core::net_menu::T_UNREADABLE),
            (0x03, higanr_core::net_menu::T_CLIP_WRITE),
        ] {
            press_clip(&mut g, &mut ui, unit);
            let rows = menu_rows(b);
            assert_eq!(
                (rows[2].as_str(), rows[3].as_str()),
                ("ルーム名: old|", notice.ja)
            );
            assert_eq!(ui.menu.clip_waiting(), None, "待ちが残った");
        }
    }
}

static QUIET_ID: AtomicU32 = AtomicU32::new(0);

fn quiet_ask(a: ClipAsk) -> bool {
    QUIET_ID.store(a.id, Ordering::SeqCst);
    true
}

fn quiet_take(id: u32) -> Option<ClipDone> {
    (QUIET_ID.load(Ordering::SeqCst) == id).then(|| ClipField::Room.pasted("あnew"))
}

#[test]
fn the_clip_path_of_the_menu_does_not_allocate() {
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::new(UiLink::new()), b)
        .with_room(RoomItem::On(RoomBuf::from_name("old").unwrap()))
        .with_clip_hooks(Some(ClipHooks {
            ask: quiet_ask,
            take: quiet_take,
        }));
    let mut g = Quiet {
        screen: 6,
        cursor: 4,
        word: 0,
        im2: InputState::new(),
        fed: [0; 3],
        typed: [0; 8],
        typed_n: 0,
        gate: false,
    };
    let f = facts();
    for w in [Z, 0, DOWN, 0, DOWN, 0, Z, 0, 0] {
        g.word = w;
        let _ = ui.tick(&mut g, &f);
    }
    assert!(ui.menu.wants_text());
    let before = crate::test_alloc::count();
    for unit in [0x16, 0x03, 0x16] {
        (g.typed[0], g.typed_n) = (unit, 1);
        for _ in 0..15 {
            let _ = ui.tick(&mut g, &f);
        }
    }
    let after = crate::test_alloc::count();
    assert_eq!(after, before, "コピーと貼り付けの経路で確保した");
    assert_eq!(QUIET_ID.load(Ordering::SeqCst), 3, "頼みが 3 回出ていない");
    assert_eq!(menu_rows(b)[2], "ルーム名: new|");
}

// ---- プレイヤー名 ----

/// 覚えさせたプレイヤー名の記録。本物は別のスレッドがiniへ書く（`ini_save::save_name`）。
static SAVED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn record_saved(n: NameBuf) {
    SAVED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(n.as_str().to_string());
}

static LAN_SAVED: std::sync::Mutex<Vec<LanAddr>> = std::sync::Mutex::new(Vec::new());

fn record_lan(a: LanAddr) {
    LAN_SAVED.lock().unwrap_or_else(|e| e.into_inner()).push(a);
}

#[test]
fn the_lan_items_ask_the_caller_directly_and_remember_the_typed_address() {
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b).with_lan_addr(
        higanr_core::lan_addr::parse("10.0.0.5").unwrap().to_buf(),
        Some(record_lan),
    );
    LAN_SAVED.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    // ホスト: 入力を経ずに呼び手へ届く。
    cursor_to(&mut g, &mut ui, b, "ホスト");
    let o = g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(o.lan, Some(LanAsk::Host));
    assert!(
        !o.open_net && !o.spectate_open,
        "LAN は自分でネットワークを開く"
    );
    assert_eq!(link.take_order(), None, "見張りへの指示にしてはいけない");
    assert_eq!(ui.stats().orders_sent, 0);
    // クライアント: 入力の初めの値は前回のアドレス。打ち足して決定すると呼び手へ届いてiniにも書かせる。
    cursor_to(&mut g, &mut ui, b, "クライアント");
    let o = g.step(&mut ui, &facts(), Z);
    assert_eq!(o.lan, None, "入力を経ずに頼みが出た");
    g.step(&mut ui, &facts(), 0);
    assert_eq!(menu_rows(b)[0], "LAN ─ クライアント");
    assert_eq!(menu_rows(b)[2], "ホストのアドレス: 10.0.0.5|");
    g.typed.extend(":19000".encode_utf16().chain(Some(0x0D)));
    let o = g.step(&mut ui, &facts(), 0);
    let want = LanAddr {
        ip: std::net::Ipv4Addr::new(10, 0, 0, 5),
        port: 19000,
    };
    assert_eq!(o.lan, Some(LanAsk::Client(want)));
    assert_eq!(*LAN_SAVED.lock().unwrap(), vec![want]);
    assert_eq!(link.take_order(), None);
    // 観戦: 入力の初めの値はいま決定したアドレス。
    g.step(&mut ui, &facts(), 0);
    g.step(&mut ui, &facts(), 0);
    cursor_to(&mut g, &mut ui, b, "観戦");
    // 入口のメニューには「観戦」の見出しの下の行もあるのでLANの中の「観戦」まで動かす。
    let rows = menu_rows(b);
    let lan_at = rows.iter().position(|r| r == "LAN").unwrap();
    while !menu_rows(b).iter().skip(lan_at).any(|r| r == "> 観戦") {
        g.step(&mut ui, &facts(), DOWN);
        g.step(&mut ui, &facts(), 0);
    }
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(menu_rows(b)[0], "LAN ─ 観戦");
    assert_eq!(menu_rows(b)[2], "ホストのアドレス: 10.0.0.5:19000|");
    // 「:19000」の6文字を消して、ポートを省いた形にする。
    g.typed
        .extend("\u{8}".repeat(6).encode_utf16().chain(Some(0x0D)));
    let o = g.step(&mut ui, &facts(), 0);
    assert_eq!(
        o.lan,
        Some(LanAsk::Watch(LanAddr {
            ip: std::net::Ipv4Addr::new(10, 0, 0, 5),
            port: 17723
        }))
    );
}

static VPN_SCANS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn count_vpn_scan() {
    VPN_SCANS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

fn radmin_set() -> VpnSet {
    VpnSet::from_nets([
        higanr_core::vpn_net::Net4::new(std::net::Ipv4Addr::new(26, 0, 0, 1), 8).unwrap(),
    ])
}

#[test]
fn the_lan_address_input_asks_for_the_vpn_networks_once_per_entry_and_takes_a_vpn_address() {
    use std::sync::atomic::Ordering;
    let enter_client = |ui: &mut NetUi, g: &mut Fake, b| {
        cursor_to(g, ui, b, "クライアント");
        g.step(ui, &facts(), Z);
        g.step(ui, &facts(), 0);
        assert_eq!(menu_rows(b)[0], "LAN ─ クライアント");
    };
    let typed_vpn = |g: &mut Fake| {
        g.typed
            .extend("26.12.34.56".encode_utf16().chain(Some(0x0D)));
    };
    let hooks = VpnHooks {
        scan: count_vpn_scan,
        read: radmin_set,
    };
    // VPNのネットワークを調べる仕事（`VpnHooks`）があるとき。
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::new(UiLink::new()), b).with_vpn_hooks(Some(hooks));
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    let before = VPN_SCANS.load(Ordering::SeqCst);
    enter_client(&mut ui, &mut g, b);
    for _ in 0..5 {
        g.step(&mut ui, &facts(), 0);
    }
    assert_eq!(
        VPN_SCANS.load(Ordering::SeqCst) - before,
        1,
        "入った 1 回だけ頼む"
    );
    typed_vpn(&mut g);
    let o = g.step(&mut ui, &facts(), 0);
    assert_eq!(
        o.lan,
        Some(LanAsk::Client(LanAddr {
            ip: std::net::Ipv4Addr::new(26, 12, 34, 56),
            port: 17723
        }))
    );
    // 入力を出て入り直すともう1回頼む。
    for _ in 0..3 {
        g.step(&mut ui, &facts(), 0);
    }
    enter_client(&mut ui, &mut g, b);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(VPN_SCANS.load(Ordering::SeqCst) - before, 2);
    // 仕事がないときは同じアドレスを断って理由を出す。
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::new(UiLink::new()), b);
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    enter_client(&mut ui, &mut g, b);
    typed_vpn(&mut g);
    let o = g.step(&mut ui, &facts(), 0);
    assert_eq!(o.lan, None);
    assert!(
        menu_rows(b)
            .iter()
            .any(|r| r == higanr_core::net_menu::T_LAN_ADDR_NOT_LAN.ja),
        "{:?}",
        menu_rows(b)
    );
}

#[test]
fn deciding_a_player_name_reaches_the_link_and_asks_to_remember_it() {
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_player_name(NameBuf::lossy("Alice-synth"), Some(record_saved));
    SAVED.lock().unwrap_or_else(|e| e.into_inner()).clear();
    assert_eq!(link.player_name(), None, "決める前から名前が読める");
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    let rows = menu_rows(b);
    assert!(
        rows.contains(&"  設定\u{3000}Alice-synth".to_string()),
        "入口のメニューの「設定」の行に今の名前が出ない: {rows:?}"
    );
    open_settings(&mut g, &mut ui, b);
    let rows = menu_rows(b);
    assert_eq!(rows[0], "設定", "{rows:?}");
    assert_eq!(rows[1], "> プレイヤー名\u{3000}Alice-synth", "{rows:?}");
    let o = g.step(&mut ui, &facts(), Z);
    assert!(!o.open_net, "名前の入力がネットワークを開く頼みになった");
    assert_eq!(link.player_name(), None, "入力を経ずに名前が決まった");
    assert_eq!(menu_rows(b)[2], "プレイヤー名: Alice-synth|");
    assert_eq!(g.gate_calls, vec![true], "入力に入ったのにゲートを開けない");
    g.step(&mut ui, &facts(), 0);
    g.step(&mut ui, &facts(), ESC);
    g.step(&mut ui, &facts(), 0);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(link.player_name(), None);
    assert!(SAVED.lock().unwrap().is_empty(), "やめたのに覚えた");
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    g.typed.extend(
        std::iter::repeat_n(0x08u16, 11)
            .chain("Bob_synth_".encode_utf16())
            .chain(Some(0x0D)),
    );
    let mut opened = false;
    for _ in 0..2 {
        opened |= g.step(&mut ui, &facts(), 0).open_net;
    }
    assert!(!opened);
    assert_eq!(
        link.take_order(),
        None,
        "名前が指示のリングバッファへ入った"
    );
    assert_eq!(link.player_name(), NameBuf::from_name("Bob_synth_"));
    assert_eq!(
        *SAVED.lock().unwrap(),
        vec!["Bob_synth_".to_string()],
        "覚える仕事が決めた名前で 1 回だけ呼ばれない"
    );
    assert_eq!(ui.stats().orders_sent, 0, "名前は指示に数えない");
    assert_eq!(
        g.gate_calls,
        vec![true, false, true, false],
        "やめた・決めたときにゲートを閉じない"
    );
    g.step(&mut ui, &facts(), 0);
    assert_eq!(
        menu_rows(b)[1],
        "> プレイヤー名\u{3000}Bob_synth_",
        "決めた後は設定の画面に戻る: {:?}",
        menu_rows(b)
    );
    let (mut ui2, _l, b2) = new_ui();
    let mut g2 = Fake::on_match_screen(4);
    g2.step(&mut ui2, &facts(), Z);
    assert!(!menu_rows(b2).iter().any(|l| l.contains("プレイヤー名")));
}

// ---- 画面の言語 ----

/// 言語をiniへ書く仕事の記録。本物は`script_win::save_ui_lang`。
static LANG_SAVED: std::sync::Mutex<Vec<Lang>> = std::sync::Mutex::new(Vec::new());

fn record_lang(l: Lang) {
    LANG_SAVED.lock().unwrap_or_else(|e| e.into_inner()).push(l);
}

#[test]
fn the_language_row_redraws_the_menu_and_asks_to_remember_it_once_per_change() {
    const LEFT: u16 = 0x0040;
    const RIGHT: u16 = 0x0080;
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b).with_lang(Lang::Ja, Some(record_lang));
    LANG_SAVED.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    open_settings(&mut g, &mut ui, b);
    let rows = menu_rows(b);
    assert!(
        rows.contains(&"  言語\u{3000}\u{3000}\u{3000}◀ 日本語 ▶".to_string()),
        "{rows:?}"
    );
    for _ in 0..2 {
        g.step(&mut ui, &facts(), DOWN);
        g.step(&mut ui, &facts(), 0);
    }
    g.step(&mut ui, &facts(), RIGHT);
    let rows = menu_rows(b);
    assert!(
        rows.contains(&"> Language  ◀ English ▶".to_string()),
        "{rows:?}"
    );
    assert_eq!(
        rows.last().map(String::as_str),
        Some(higanr_core::net_menu::T_KEYS.en),
        "その tick から英語"
    );
    g.step(&mut ui, &facts(), 0);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(
        *LANG_SAVED.lock().unwrap(),
        vec![Lang::En],
        "覚える仕事が替えた回に 1 回だけ呼ばれない"
    );
    assert_eq!(ui.stats().orders_sent, 0, "言語は指示に数えない");
    assert_eq!(
        link.take_order(),
        None,
        "言語が指示のリングバッファへ入った"
    );
    g.step(&mut ui, &facts(), LEFT);
    assert!(menu_rows(b).contains(&"> 言語\u{3000}\u{3000}\u{3000}◀ 日本語 ▶".to_string()));
    assert_eq!(*LANG_SAVED.lock().unwrap(), vec![Lang::En, Lang::Ja]);
}

// ---- 同期方式・ディレイ・サイド ----

static SHAPE_SAVED: std::sync::Mutex<Vec<(Pick, DelayChoice)>> = std::sync::Mutex::new(Vec::new());
static SEAT_SAVED: std::sync::Mutex<Vec<SeatWish>> = std::sync::Mutex::new(Vec::new());

fn record_shape(p: Pick, d: DelayChoice) {
    SHAPE_SAVED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((p, d));
}

fn record_seat(w: SeatWish) {
    SEAT_SAVED.lock().unwrap_or_else(|e| e.into_inner()).push(w);
}

/// 開いている入口のメニューで「設定」を決定して設定の画面を開く。
fn open_settings(g: &mut Fake, ui: &mut NetUi, b: &'static Board) {
    cursor_to(g, ui, b, "設定");
    g.step(ui, &facts(), Z);
    g.step(ui, &facts(), 0);
}

/// カーソルを`label`の行まで下げる（設定の画面の行は 名前 → サイド → 同期方式 → ディレイ → 言語 の順）。
fn cursor_to(g: &mut Fake, ui: &mut NetUi, b: &'static Board, label: &str) {
    for _ in 0..16 {
        if menu_rows(b)
            .iter()
            .any(|r| r.starts_with(&format!("> {label}")))
        {
            return;
        }
        g.step(ui, &facts(), DOWN);
        g.step(ui, &facts(), 0);
    }
    panic!("{label} の行に着かない: {:?}", menu_rows(b));
}

#[test]
fn changing_the_side_the_netcode_or_the_delay_asks_to_write_the_ini_once_per_change() {
    const LEFT: u16 = 0x0040;
    const RIGHT: u16 = 0x0080;
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_seat(SeatWish::Any)
        .with_shape_saver(Some(record_shape))
        .with_seat_saver(Some(record_seat));
    SHAPE_SAVED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    SEAT_SAVED.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    open_settings(&mut g, &mut ui, b);
    cursor_to(&mut g, &mut ui, b, "サイド");
    g.step(&mut ui, &facts(), LEFT);
    g.step(&mut ui, &facts(), 0);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(*SEAT_SAVED.lock().unwrap(), vec![SeatWish::P2]);
    g.step(&mut ui, &facts(), RIGHT);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(
        *SEAT_SAVED.lock().unwrap(),
        vec![SeatWish::P2, SeatWish::Any]
    );
    assert!(SHAPE_SAVED.lock().unwrap().is_empty(), "サイドで形を頼んだ");
    cursor_to(&mut g, &mut ui, b, "同期方式");
    g.step(&mut ui, &facts(), RIGHT);
    g.step(&mut ui, &facts(), 0);
    g.step(&mut ui, &facts(), 0);
    {
        let saved = SHAPE_SAVED.lock().unwrap();
        assert_eq!(saved.len(), 1, "替えた回に 1 回だけ頼まない: {saved:?}");
        assert_eq!(saved[0].0, Pick::Delay);
    }
    cursor_to(&mut g, &mut ui, b, "ディレイ");
    g.step(&mut ui, &facts(), RIGHT);
    g.step(&mut ui, &facts(), 0);
    {
        let saved = SHAPE_SAVED.lock().unwrap();
        assert_eq!(saved.len(), 2, "{saved:?}");
        assert_eq!(saved[1].0, Pick::Delay);
        assert!(
            matches!(saved[1].1, DelayChoice::Fixed(_)),
            "ディレイが固定の値にならない: {saved:?}"
        );
        assert_ne!(saved[1].1, saved[0].1, "ディレイを替えたのに値が同じ");
    }
    g.step(&mut ui, &facts(), 0);
    assert_eq!(
        SHAPE_SAVED.lock().unwrap().len(),
        2,
        "替えない tick で頼んだ"
    );
    assert_eq!(SEAT_SAVED.lock().unwrap().len(), 2);
}

#[test]
fn a_ui_started_in_english_draws_the_corner_and_the_match_rows_in_english() {
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), link, b).with_lang(Lang::En, None);
    let mut g = Fake::on_screen(1, 0);
    g.scenes = (2, 0);
    let unmatched = UiFacts {
        conn: Conn::Unmatched(NoMatch::PeerLeft),
        net: NetPhase::Open,
        ..facts()
    };
    g.step(&mut ui, &unmatched, 0);
    assert_eq!(
        row_text(b, ROW_TL0),
        "The opponent closed the connection before starting."
    );
    assert_eq!(row_text(b, ROW_TL1), T_AGAIN.en);
    ui.hud(
        true,
        HudFacts {
            format: Some(Mode::Delay),
            delay_only: true,
            ..hud_with(None)
        },
    );
    assert_eq!(row_text(b, ROW_HUD), "delay only, Delay 1F (0F)  Ping 33ms");
    let (mut ja, _l, bj) = new_ui();
    ja.hud(
        true,
        HudFacts {
            format: Some(Mode::Delay),
            delay_only: true,
            ..hud_with(None)
        },
    );
    assert_eq!(
        row_text(bj, ROW_HUD),
        "delay only・Delay 1F (0F)  Ping 33ms"
    );
}

fn names_of(seat: Seat) -> HudNames {
    HudNames::of(seat, Name::new("synth-own"), Name::new("synth-peer"))
}

fn hud_with(names: Option<HudNames>) -> HudFacts {
    HudFacts {
        latency: Some(1),
        rtt_ms: Some(33),
        rewound: None,
        recommend: Some(0),
        names,
        ..HudFacts::default()
    }
}

#[test]
fn the_name_bands_follow_the_seats_and_go_away_with_the_match() {
    let (mut ui, _l, b) = new_ui();
    assert_eq!(b.show() & SHOW_NAMES, 0, "対戦の前から名前が出ている");
    ui.hud(true, hud_with(Some(names_of(Seat::P1))));
    assert_eq!(b.show() & (SHOW_HUD | SHOW_NAMES), SHOW_HUD | SHOW_NAMES);
    assert_eq!(row_text(b, ROW_NAME_L), "1P synth-own");
    assert_eq!(row_text(b, ROW_NAME_R), "synth-peer 2P");
    ui.hud(true, hud_with(Some(names_of(Seat::P2))));
    assert_eq!(row_text(b, ROW_NAME_L), "1P synth-peer");
    assert_eq!(row_text(b, ROW_NAME_R), "synth-own 2P");
    ui.publish_corner(&facts());
    assert_eq!(b.show() & (SHOW_HUD | SHOW_NAMES), SHOW_HUD | SHOW_NAMES);
    ui.publish_menu(&facts());
    assert_eq!(b.show() & (SHOW_HUD | SHOW_NAMES), SHOW_HUD | SHOW_NAMES);
    ui.hud(false, HudFacts::default());
    assert_eq!(b.show() & (SHOW_HUD | SHOW_NAMES), 0);
    ui.hud(true, hud_with(Some(names_of(Seat::P2))));
    assert_eq!(b.show() & SHOW_NAMES, SHOW_NAMES);
    assert_eq!(row_text(b, ROW_NAME_L), "1P synth-peer");
    ui.hud(true, hud_with(None));
    assert_eq!(b.show() & (SHOW_HUD | SHOW_NAMES), SHOW_HUD);
    let weird = HudNames {
        p1: Name::new("a\nb"),
        p2: Name::new(&"W".repeat(40)),
    };
    ui.hud(true, hud_with(Some(weird)));
    assert_eq!(row_text(b, ROW_NAME_L), "1P a?b");
    assert!(row_text(b, ROW_NAME_R).ends_with(" 2P"));
}

#[test]
fn the_next_select_notice_is_shown_while_waiting_and_cleared_by_the_watch_teardown() {
    let (mut ui, _l, b) = new_ui();
    ui.watch_select_wait(true);
    assert_eq!(b.show() & SHOW_PEER_WAIT, SHOW_PEER_WAIT);
    assert_eq!(row_text(b, ROW_PEER_WAIT), T_SPECTATE_NEXT_SELECT.ja);
    ui.watch_select_wait(false);
    assert_eq!(b.show() & SHOW_PEER_WAIT, 0, "待ちが解けても残った");
    ui.watch_select_wait(true);
    ui.after_watch_teardown();
    assert_eq!(b.show() & SHOW_PEER_WAIT, 0, "観戦を手放した後も残った");
}

#[test]
fn the_watch_notice_switches_its_text_and_clears() {
    let (mut ui, _l, b) = new_ui();
    for (n, want) in [
        (WatchNotice::Paused, T_SPECTATE_PAUSED.ja),
        (WatchNotice::EscHold, T_SPECTATE_ESC_HOLD.ja),
        (WatchNotice::NextSelect, T_SPECTATE_NEXT_SELECT.ja),
    ] {
        ui.watch_notice(Some(n));
        assert_eq!(b.show() & SHOW_PEER_WAIT, SHOW_PEER_WAIT, "{n:?}");
        assert_eq!(row_text(b, ROW_PEER_WAIT), want, "{n:?}: 文が替わらない");
    }
    ui.watch_notice(None);
    assert_eq!(b.show() & SHOW_PEER_WAIT, 0, "消えない");
    ui.watch_notice(Some(WatchNotice::Paused));
    assert_eq!(row_text(b, ROW_PEER_WAIT), T_SPECTATE_PAUSED.ja);
    ui.after_watch_teardown();
    assert_eq!(b.show() & SHOW_PEER_WAIT, 0, "観戦を手放した後も残った");
}

#[test]
fn the_peer_wait_line_survives_the_other_updates_and_is_drawn_under_the_corner_lines() {
    let (mut ui, _l, b) = new_ui();
    ui.peer_wait(false);
    assert_eq!(b.show() & SHOW_PEER_WAIT, 0);
    ui.hud(true, hud_with(Some(names_of(Seat::P1))));
    ui.peer_wait(true);
    assert_eq!(row_text(b, ROW_PEER_WAIT), T_PEER_WAIT.ja);
    // ほかの更新（マッチの場面のtick・左上の行・メニュー・マッチ中の行を消す更新）はどれも知らせを消さない。
    let mut g = Fake::on_screen(6, 0);
    g.scenes = (SCENE_MATCH, 0);
    g.view = None;
    g.step(&mut ui, &connected_facts(), 0);
    ui.publish_corner(&facts());
    ui.publish_menu(&facts());
    ui.hud(false, HudFacts::default());
    assert_eq!(
        b.show() & SHOW_PEER_WAIT,
        SHOW_PEER_WAIT,
        "ほかの更新で消えた"
    );
    assert_eq!(b.show() & SHOW_MENU, SHOW_MENU, "メニューの旗の確かめ");
    ui.peer_wait(true);
    ui.peer_wait(false);
    assert_eq!(b.show() & SHOW_PEER_WAIT, 0, "待ちが解けても残った");
    ui.peer_wait(true);
    ui.after_teardown(Conn::Finished);
    assert_eq!(b.show() & SHOW_PEER_WAIT, 0, "片づけた後も残った");

    // 描く位置は左上の行の続き。左上の行がなければ1行目。
    let s = spec();
    let (sw, sh) = (640u32, 480u32);
    let texels = vec![0xFFFF_FFFFu32; s.texel_count()];
    let row_h = lay::row_height(&s);
    let b = board();
    b.set_row(ROW_TL0, "abc", RowStyle::Normal);
    b.set_row(ROW_PEER_WAIT, "xyz", RowStyle::Normal);
    let lit = |show: u32| {
        b.set_show(show);
        let mut canvas = vec![0u8; (sw * sh * 3) as usize];
        draw_board(b, &s, sw, sh, &mut |v| {
            blit_quads(v, &texels, s.tex_w, s.tex_h, &mut canvas, sw, sh, 0, 0);
        });
        let px = |y: u32| canvas[((y * sw + TL_X) * 3) as usize];
        (px(TL_Y), px(TL_Y + row_h))
    };
    assert_eq!(
        lit(SHOW_PEER_WAIT).0,
        255,
        "左上の行が無いのに 1 行目に描かない"
    );
    assert_eq!(lit(SHOW_PEER_WAIT).1, 0);
    assert_eq!(
        lit(SHOW_TL0 | SHOW_PEER_WAIT),
        (255, 255),
        "左上の行の続きに描かない"
    );
    assert_eq!(lit(SHOW_TL0), (255, 0));
}

#[test]
fn the_watchers_name_bands_and_status_line_are_the_players_look_and_go_away() {
    let (mut ui, _l, b) = new_ui();
    let facts = |names, delay_frames, fast_forward| WatchHudFacts {
        names,
        stats: None,
        delay_frames,
        fast_forward,
    };
    let row_style = |b: &Board, i: usize| {
        let mut buf = [0u8; MAX_TEXT_UTF8];
        b.read_row(i, &mut buf).map(|(_, s)| s)
    };
    let n = Some(HudNames {
        p1: Name::new("synth-one"),
        p2: Name::new("synth-two"),
    });
    ui.watch_hud(true, facts(n, 3, false));
    assert_eq!(b.show() & (SHOW_HUD | SHOW_NAMES), SHOW_HUD | SHOW_NAMES);
    assert_eq!(row_text(b, ROW_NAME_L), "1P synth-one");
    assert_eq!(row_text(b, ROW_NAME_R), "synth-two 2P");
    assert_eq!(row_text(b, ROW_HUD), "Watch delay 3");
    assert_eq!(row_style(b, ROW_HUD), Some(RowStyle::Small));
    assert_eq!(row_style(b, ROW_NAME_L), Some(RowStyle::Normal));
    ui.watch_hud(true, facts(n, 41, true));
    assert_eq!(row_text(b, ROW_HUD), "Watch delay 41 >>");
    ui.watch_hud(true, facts(n, 2, false));
    assert_eq!(row_text(b, ROW_HUD), "Watch delay 2", "印が残った");
    let with_stats = |ping, latency, rollback| WatchHudFacts {
        names: n,
        stats: Some(PeerStats::from_record(ping, latency, rollback)),
        delay_frames: 3,
        fast_forward: false,
    };
    ui.watch_hud(true, with_stats(14, 1, 2));
    assert_eq!(
        row_text(b, ROW_HUD),
        "Ping 14ms Delay 1F Rollback 2 Watch delay 3"
    );
    ui.watch_hud(true, with_stats(15, 1, 0));
    assert_eq!(
        row_text(b, ROW_HUD),
        "Ping 15ms Delay 1F Rollback 0 Watch delay 3"
    );
    ui.watch_hud(true, facts(None, 2, false));
    assert_eq!(b.show() & (SHOW_HUD | SHOW_NAMES), SHOW_HUD);
    ui.watch_hud(true, facts(n, 2, false));
    ui.watch_hud(false, WatchHudFacts::default());
    assert_eq!(b.show() & (SHOW_HUD | SHOW_NAMES), 0);
    ui.watch_hud(true, facts(n, 2, false));
    ui.after_watch_teardown();
    assert_eq!(b.show() & (SHOW_HUD | SHOW_NAMES), 0);
    ui.hud(true, hud_with(Some(names_of(Seat::P1))));
    assert!(row_text(b, ROW_HUD).starts_with("Delay"));
    assert_eq!(row_style(b, ROW_HUD), Some(RowStyle::Normal));
    ui.watch_hud(true, facts(n, 5, false));
    assert_eq!(row_text(b, ROW_HUD), "Watch delay 5");
    assert_eq!(row_style(b, ROW_HUD), Some(RowStyle::Small));
}

#[test]
fn the_status_side_setting_picks_the_side_from_the_own_seat_and_watchers_stay_left() {
    let hud = |seat| HudFacts {
        latency: Some(1),
        seat,
        ..HudFacts::default()
    };
    let mut checked = 0;
    for side in StatusSide::ALL {
        for seat in [Some(Seat::P1), Some(Seat::P2), None] {
            let (ui, _l, b) = new_ui();
            let mut ui = ui.with_status_side(side);
            assert!(!b.hud_right());
            ui.hud(true, hud(seat));
            assert_eq!(
                b.hud_right(),
                side.on_right(seat.unwrap_or(Seat::P1)),
                "{side:?} {seat:?}"
            );
            checked += 1;
            // 観戦者の画面では設定によらず左下に出す。
            ui.watch_hud(true, WatchHudFacts::default());
            assert!(!b.hud_right(), "{side:?}: 観戦者の行が右に出た");
            // 次の試合では設定の側に戻る。試合の外で行を消しても置き場所は変えない。
            ui.hud(true, hud(seat));
            ui.hud(false, HudFacts::default());
            assert_eq!(b.hud_right(), side.on_right(seat.unwrap_or(Seat::P1)));
        }
    }
    assert_eq!(checked, 12);
}
// ---------------- 観戦の「ランダムマッチ」の一覧 ----------------

static FEED_CALLS: AtomicU32 = AtomicU32::new(0);
static FEED_ON: AtomicU32 = AtomicU32::new(0);

fn feed_probe(on: bool) -> bool {
    FEED_CALLS.fetch_add(1, Ordering::SeqCst);
    FEED_ON.store(u32::from(on), Ordering::SeqCst);
    true
}

fn feed_probe_fails(_on: bool) -> bool {
    false
}

#[test]
fn a_watch_feed_that_cannot_start_shows_failed_without_writing_the_box() {
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_room(RoomItem::On(RoomBuf::from_name("abc").unwrap()))
        .with_watch_feed(Some(feed_probe_fails));
    let mut g = Fake::on_match_screen(4);
    let v = link.watch_list_version();
    for w in [Z, 0, DOWN, 0, DOWN, 0, DOWN, 0, Z, 0, 0, 0] {
        g.step(&mut ui, &facts(), w);
    }
    assert!(ui.menu.wants_watch_list());
    assert_eq!(
        ui.watch.status,
        higanr_core::watch_list::ListStatus::Failed,
        "取得できなかったにしない"
    );
    assert_eq!(
        link.watch_list_version(),
        v,
        "ゲームのスレッドがバッファに書いた"
    );
}

#[test]
fn the_watch_list_path_does_not_allocate_opens_the_feed_once_per_visit_and_picks_a_row() {
    use higanr_core::watch_list::ListStatus;
    FEED_CALLS.store(0, Ordering::SeqCst);
    FEED_ON.store(0, Ordering::SeqCst);
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_room(RoomItem::On(RoomBuf::from_name("init-name").unwrap()))
        .with_watch_feed(Some(feed_probe));
    let s = spec();
    let mut g = Quiet {
        screen: 6,
        cursor: 4,
        word: 0,
        im2: InputState::new(),
        fed: [0; 3],
        typed: [0; 8],
        typed_n: 0,
        gate: false,
    };
    let f = facts();
    let rows: Vec<_> = (0..30u8)
        .map(|i| {
            watch_row(
                i + 1,
                &format!("P{i}"),
                "Bob",
                if i == 1 { 10 } else { i % 5 },
            )
        })
        .collect();
    let tick = |ui: &mut NetUi, g: &mut Quiet, words: &[u16]| {
        for &w in words {
            g.word = w;
            let _ = ui.tick(g, &f);
        }
    };
    // メニューを開いて観戦の「ランダムマッチ」（上から3つ下）を決定する。
    tick(&mut ui, &mut g, &[Z, 0, DOWN, 0, DOWN, 0, DOWN, 0, Z, 0]);
    assert!(ui.menu.wants_watch_list());
    assert_eq!(
        (
            FEED_CALLS.load(Ordering::SeqCst),
            FEED_ON.load(Ordering::SeqCst)
        ),
        (1, 1),
        "一覧の画面に入ったのに接続を開けない（1 回だけ）"
    );
    link.publish_watch_list(ListStatus::Ready, &rows);
    let mut draws = 0usize;
    let mut allocs = 0u64;
    for round in 0..2 {
        let before = crate::test_alloc::count();
        // 下へ何度も動かし（満員の行は飛ばす）、次に上へ動かしながら描く。
        // 下へ動かす間は接続のスレッドの代わりに毎回一覧を書き直して画面に読み直させる。書く処理は確保しない。
        for w in std::iter::repeat_n([DOWN, 0], 40).flatten() {
            link.publish_watch_list(ListStatus::Ready, &rows);
            g.word = w;
            let _ = ui.tick(&mut g, &f);
        }
        for w in std::iter::repeat_n([UP, 0], 10).flatten() {
            g.word = w;
            let _ = ui.tick(&mut g, &f);
            draws += draw_board(b, &s, 640, 480, &mut |v| {
                assert!(v.len() % 6 == 0);
            });
        }
        if round == 1 {
            allocs = crate::test_alloc::count() - before;
        }
    }
    assert_eq!(allocs, 0, "一覧の画面の経路で確保した");
    assert!(draws >= 20, "盤を描く経路を通っていない（{draws}）");
    assert_eq!(
        FEED_CALLS.load(Ordering::SeqCst),
        1,
        "画面の中で接続を開け直した"
    );
    // 行を決定するとその行の指示が出て一覧の画面を出る（一覧の接続も閉じる）。満員の2行目は飛ばされる。
    let shown = menu_rows(b);
    let marked: Vec<&String> = shown.iter().filter(|l| l.starts_with("> ")).collect();
    assert_eq!(marked.len(), 1, "{shown:?}");
    let o = {
        g.word = Z;
        ui.tick(&mut g, &f)
    };
    assert!(
        o.spectate_open,
        "行を決めても観戦者のネットワークを開く頼みが出ない"
    );
    assert!(!o.open_net);
    assert_eq!(link.take_order(), Some(Order::Spectate));
    let pick = link.spectate_pick().expect("選んだ行");
    assert!(!pick.is_full(), "満員の行を選んだ");
    assert!(rows.contains(&pick));
    assert_eq!(
        (
            FEED_CALLS.load(Ordering::SeqCst),
            FEED_ON.load(Ordering::SeqCst)
        ),
        (2, 0),
        "行を選んだ後に接続を閉じない"
    );
    assert!(!ui.menu.wants_watch_list());
}

#[test]
fn leaving_the_watch_list_by_cancel_closes_the_feed_and_forgets_the_rows() {
    use higanr_core::watch_list::ListStatus;
    FEED_CALLS.store(0, Ordering::SeqCst);
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_room(RoomItem::On(RoomBuf::new()))
        .with_watch_feed(Some(feed_probe));
    let mut g = Fake::on_match_screen(4);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    for _ in 0..3 {
        g.step(&mut ui, &facts(), DOWN);
        g.step(&mut ui, &facts(), 0);
    }
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    assert!(ui.menu.wants_watch_list());
    // 取得中は「取得しています」だけを出す。サーバーから一覧が届くと行が出る。
    let t = menu_rows(b);
    assert!(
        t.iter().any(|l| l.contains("一覧を取得しています。")),
        "{t:?}"
    );
    link.publish_watch_list(ListStatus::Ready, &[watch_row(1, "Alice", "Bob", 3)]);
    g.step(&mut ui, &facts(), 0);
    assert!(
        menu_rows(b)
            .iter()
            .any(|l| l.contains("Alice") && l.contains("3/10"))
    );
    // キャンセルすると接続を閉じる。次に開いたときは前の行を見せず取得中から始める。
    g.step(&mut ui, &facts(), X);
    g.step(&mut ui, &facts(), 0);
    assert!(!ui.menu.wants_watch_list() && ui.menu_active());
    assert_eq!(FEED_CALLS.load(Ordering::SeqCst), 2);
    g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    assert!(ui.menu.wants_watch_list());
    assert_eq!(FEED_CALLS.load(Ordering::SeqCst), 3);
    let t = menu_rows(b);
    assert!(
        !t.iter().any(|l| l.contains("Alice")),
        "前の行が残った: {t:?}"
    );
    assert!(
        t.iter().any(|l| l.contains("一覧を取得しています。")),
        "{t:?}"
    );
    // 前に書いた一覧がバッファに残っていても使わない。読むのは開き直した後に書かれたものだけ。
    g.step(&mut ui, &facts(), 0);
    assert!(!menu_rows(b).iter().any(|l| l.contains("Alice")));
}

// ---------------- ルーム名ごとの一覧 ----------------

pub(super) fn lobby_wait(i: u8, name: &str) -> LobbyRow {
    use higanr_core::lobby::WaitRow;
    use higanr_core::watch_list::WatchName;
    let room = LobbyRoom::parse(&format!("r.{:030x}", i)).unwrap();
    LobbyRow::Wait(WaitRow {
        name: WatchName::parse(name).unwrap(),
        room,
    })
}

static LOBBY_LOG: std::sync::Mutex<Vec<Option<String>>> = std::sync::Mutex::new(Vec::new());

fn lobby_probe(req: Option<(RoomBuf, u32)>) -> bool {
    LOBBY_LOG
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(req.map(|(n, _)| n.as_str().to_string()));
    true
}

/// 一覧の接続を開けられない仕事。設定がないときとスレッドを作れないときにあたる。
fn lobby_probe_fails(req: Option<(RoomBuf, u32)>) -> bool {
    req.is_none()
}

/// 一覧の接続のスレッドの代わりに今の世代で一覧を書く。
fn feed_list(link: &UiLink, rows: &[LobbyRow]) {
    assert!(link.publish_lobby_list(link.lobby_generation(), ListStatus::Ready, rows));
}

fn lobby_log() -> Vec<Option<String>> {
    LOBBY_LOG.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// 対戦の「ルームマッチ」（上から1つ下）を決定してルーム名ごとの一覧の画面に入る。
fn enter_lobby(ui: &mut NetUi, g: &mut Fake, open: bool) {
    if open {
        g.step(ui, &facts(), Z);
        g.step(ui, &facts(), 0);
        g.step(ui, &facts(), DOWN);
        g.step(ui, &facts(), 0);
    }
    g.step(ui, &facts(), Z);
    g.step(ui, &facts(), 0);
}

/// 一覧の接続の開け閉め・画面が持つ一覧のコピーを取得中に戻すこと・一覧へ戻す知らせを続けて見る。
/// `LOBBY_LOG`はほかの検査と共有になるので使う検査はこれだけにする。
#[test]
fn the_lobby_feed_follows_the_screen_and_a_stale_list_never_creates_a_room() {
    LOBBY_LOG.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_room(RoomItem::On(RoomBuf::from_name("abc").unwrap()))
        .with_lobby(Some(lobby_probe));
    let mut g = Fake::on_match_screen(4);
    enter_lobby(&mut ui, &mut g, true);
    assert!(ui.menu.wants_lobby().is_some());
    assert_eq!(lobby_log(), [Some("abc".to_string())], "入ったのに開けない");
    assert_eq!(link.take_order(), None, "一覧を待つ間に指示を出した");
    feed_list(&link, &[lobby_wait(1, "Alice")]);
    g.step(&mut ui, &facts(), 0);
    assert!(menu_rows(b).iter().any(|l| l.contains("Alice")));
    // キャンセルで閉じる。
    let first_gen = link.lobby_generation();
    g.step(&mut ui, &facts(), X);
    g.step(&mut ui, &facts(), 0);
    assert!(ui.menu.wants_lobby().is_none());
    assert_eq!(lobby_log().last(), Some(&None), "出たのに閉じない");
    // 開き直す前にバッファに残った空の一覧（前の接続が書いたもの）ではルームを作らない。
    feed_list(&link, &[]);
    enter_lobby(&mut ui, &mut g, false);
    assert!(ui.menu.wants_lobby().is_some());
    // 止めた古いスレッドが世代の確認を通った後に空の一覧を書き終えることがある。開き直した後に届いてもルームを作らない。
    assert!(link.lobby_list.publish(
        first_gen,
        &AtomicU32::new(first_gen),
        ListStatus::Ready,
        &[]
    ));
    for _ in 0..5 {
        g.step(&mut ui, &facts(), 0);
    }
    assert_eq!(link.take_order(), None, "古い空の一覧で作った");
    let t = menu_rows(b);
    assert!(
        !t.iter().any(|l| l.contains("Alice")),
        "前の行が残った: {t:?}"
    );
    // 開き直した後に書かれた空の一覧なら画面を出さずにルームを作る。ネットワークも開く。
    feed_list(&link, &[]);
    let o = g.step(&mut ui, &facts(), 0);
    assert_eq!(link.take_order(), Some(Order::LobbyCreate));
    assert!(o.open_net, "作るのにネットワークを開かない");
    g.step(&mut ui, &facts(), 0);
    assert!(ui.menu.wants_lobby().is_none());
    assert_eq!(lobby_log().last(), Some(&None));
    let opened = lobby_log().iter().filter(|e| e.is_some()).count();
    assert_eq!(opened, 2);

    // 待機中の行を選んで入れなかったらその知らせで一覧へ戻る。一覧は取得中から始まり、メニューは開いたまま。
    enter_lobby(&mut ui, &mut g, false);
    feed_list(&link, &[lobby_wait(1, "Alice")]);
    g.step(&mut ui, &facts(), 0);
    let o = g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(link.take_order(), Some(Order::LobbyJoin));
    assert!(o.open_net, "入るのにネットワークを開かない");
    assert!(ui.menu.wants_lobby().is_none());
    link.publish(&Note {
        seq: 41,
        event: Event::LobbyGone,
        ..Note::default()
    });
    g.step(&mut ui, &facts(), 0);
    assert!(ui.menu.wants_lobby().is_some(), "一覧へ戻らない");
    assert_eq!(lobby_log().last(), Some(&Some("abc".to_string())));
    let t = menu_rows(b);
    assert!(
        t.iter()
            .any(|l| l.contains("選んだ相手はもう待機していません。")),
        "{t:?}"
    );
    assert!(
        !t.iter().any(|l| l.contains("Alice")),
        "戻ったときに前の行が残った: {t:?}"
    );
    // 戻った後は空の一覧でもルームを作らない。作るかどうかは人が選ぶ。
    feed_list(&link, &[]);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(link.take_order(), None, "戻った後に作った");
    // 同じ知らせで2回は戻らない。
    g.step(&mut ui, &facts(), X);
    g.step(&mut ui, &facts(), 0);
    g.step(&mut ui, &facts(), 0);
    assert!(ui.menu.wants_lobby().is_none(), "同じ知らせでまた戻った");
}

#[test]
fn a_lobby_feed_that_cannot_start_shows_failed_without_writing_the_box() {
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_room(RoomItem::On(RoomBuf::from_name("abc").unwrap()))
        .with_lobby(Some(lobby_probe_fails));
    let mut g = Fake::on_match_screen(4);
    let v = link.lobby_list_version();
    enter_lobby(&mut ui, &mut g, true);
    assert!(ui.menu.wants_lobby().is_some());
    assert_eq!(
        ui.lobby.status,
        ListStatus::Failed,
        "取得できなかったにしない"
    );
    assert_eq!(
        link.lobby_list_version(),
        v,
        "ゲームのスレッドがバッファに書いた"
    );
    for _ in 0..3 {
        g.step(&mut ui, &facts(), 0);
    }
    assert_eq!(ui.lobby.status, ListStatus::Failed);
    assert_eq!(link.take_order(), None, "取得できなかった一覧で作った");
}

fn lobby_probe_quiet(_req: Option<(RoomBuf, u32)>) -> bool {
    true
}

/// 一覧の画面の行のうちカーソルが指す行の文。
fn marked_row(b: &Board) -> String {
    menu_rows(b)
        .into_iter()
        .find(|l| l.starts_with("> "))
        .unwrap_or_default()
}

#[test]
fn the_menu_greys_the_row_of_the_room_the_watcher_is_waiting_in() {
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_room(RoomItem::On(RoomBuf::from_name("abc").unwrap()))
        .with_lobby(Some(lobby_probe_quiet));
    let mut g = Fake::on_match_screen(4);
    enter_lobby(&mut ui, &mut g, true);
    feed_list(&link, &[lobby_wait(1, "Me"), lobby_wait(2, "Bob")]);
    g.step(&mut ui, &facts(), 0);
    assert!(marked_row(b).contains("Me"), "前提: 自分の行が先頭");
    // 監視の処理が自分の待っているルームを書くと次のtickで自分の行を飛ばす。
    let LobbyRow::Wait(me) = lobby_wait(1, "Me") else {
        unreachable!()
    };
    link.set_own_lobby(Some(&me.room));
    g.step(&mut ui, &facts(), 0);
    let t = menu_rows(b);
    assert!(
        t.iter().any(|l| l.contains("Me")),
        "自分の名前は残る: {t:?}"
    );
    assert!(marked_row(b).contains("Bob"), "{t:?}");
    // 待ちが終わると自分の行も選べるようになる。
    link.set_own_lobby(None);
    g.step(&mut ui, &facts(), 0);
    assert!(marked_row(b).contains("Me"));
    // 決定で選ぶのは自分の行でなく次の待機中の行。
    link.set_own_lobby(Some(&me.room));
    g.step(&mut ui, &facts(), 0);
    let o = g.step(&mut ui, &facts(), Z);
    g.step(&mut ui, &facts(), 0);
    assert_eq!(link.take_order(), Some(Order::LobbyJoin));
    assert!(o.open_net);
    let LobbyRow::Wait(bob) = lobby_wait(2, "Bob") else {
        unreachable!()
    };
    assert_eq!(link.lobby_pick(), Some(bob.room), "自分の行へ入ろうとした");
}

#[test]
fn without_with_lobby_the_room_match_still_sends_a_room_order() {
    let link = Arc::new(UiLink::new());
    let b = board();
    let mut ui = NetUi::new(ini(), Arc::clone(&link), b)
        .with_room(RoomItem::On(RoomBuf::from_name("abc").unwrap()));
    let mut g = Fake::on_match_screen(4);
    enter_lobby(&mut ui, &mut g, true);
    assert!(ui.menu.wants_lobby().is_none());
    assert_eq!(link.take_order(), Some(Order::Room));
}
