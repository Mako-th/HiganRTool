//! 観戦の一覧とルーム名ごとの一覧の検査。

use super::status::MENU_LIMIT;
use super::*;

// ---------------- 観戦の「ランダムマッチ」の一覧の画面 ----------------

fn wrow(i: u8, p1: &str, p2: &str, watchers: u8, cap: u8) -> WatchRow {
    WatchRow {
        hash: [i; 8],
        p1: crate::watch_list::WatchName::parse(p1).unwrap(),
        p2: crate::watch_list::WatchName::parse(p2).unwrap(),
        mode: Mode::Rollback,
        delay: 1,
        watchers,
        cap,
    }
}

fn snap(status: ListStatus, rows: &[WatchRow]) -> Box<WatchSnapshot> {
    let mut s = Box::new(WatchSnapshot::EMPTY);
    s.set(status, rows);
    s
}

/// 観戦の「ランダムマッチ」を決定して一覧の画面を開いた状態。
struct ListDriver {
    m: Menu,
    w: Box<WatchSnapshot>,
    cmds: Vec<Cmd>,
    conn: Conn,
}

impl ListDriver {
    fn with(lang: Lang, w: Box<WatchSnapshot>) -> ListDriver {
        let mut m = Menu::new(ini())
            .with_room(RoomItem::On(RoomBuf::new()))
            .with_lang(lang);
        m.open(0);
        let mut d = ListDriver {
            m,
            w,
            cmds: Vec::new(),
            conn: Conn::Waiting,
        };
        // 対戦の3項目（ランダムマッチ・ルームマッチ・ルーム名）の下が観戦のランダムマッチ。
        for _ in 0..3 {
            d.tap(DOWN);
        }
        d.tap(Z);
        assert!(d.m.wants_watch_list(), "一覧の画面が開かない");
        d
    }

    fn new(rows: &[WatchRow]) -> ListDriver {
        ListDriver::with(Lang::Ja, snap(ListStatus::Ready, rows))
    }

    fn tap(&mut self, key: u16) -> TickOut {
        let down = self.m.tick_with(
            &input(key, quiet(), self.conn),
            &self.w,
            &LobbySnapshot::EMPTY,
        );
        self.cmds.extend(down.cmd);
        let up = self.m.tick_with(
            &input(0, quiet(), self.conn),
            &self.w,
            &LobbySnapshot::EMPTY,
        );
        self.cmds.extend(up.cmd);
        down
    }

    fn rows(&self) -> MenuRows {
        let mut r = MenuRows::new();
        self.m.render_with(
            self.conn,
            &quiet(),
            1_000_000,
            &mut r,
            &self.w,
            &LobbySnapshot::EMPTY,
        );
        r
    }

    fn text(&self) -> Vec<String> {
        let r = self.rows();
        r.lines[..r.len]
            .iter()
            .map(|l| l.as_str().to_string())
            .collect()
    }

    fn marked(&self) -> Vec<String> {
        self.text()
            .into_iter()
            .filter(|l| l.starts_with("> "))
            .collect()
    }
}

fn row_line(r: &WatchRow) -> String {
    let cut = |s: &str| s.chars().take(12).collect::<String>();
    format!(
        "{:<12} vs {:<12}  {:>5}",
        cut(r.p1.as_str()),
        cut(r.p2.as_str()),
        format!("{}/{}", r.watchers, r.cap)
    )
}

#[test]
fn the_watch_random_item_opens_the_list_without_a_command_and_back_leaves_it() {
    let mut d = ListDriver::new(&[wrow(1, "Alice", "Bob", 3, 10)]);
    assert_eq!(d.cmds, vec![], "一覧を開くだけでは指示を出さない");
    assert!(d.m.is_active() && d.m.is_open() && !d.m.wants_text());
    let t = d.text();
    assert_eq!(
        t[0],
        format!("{}{}{}", T_SPECTATE.ja, T_WATCH_DASH.ja, T_RANDOM.ja)
    );
    assert_eq!(*t.last().unwrap(), T_KEYS_WATCH.ja);
    // キャンセルすると元のメニューへ戻る。メニューは閉じず、カーソルは観戦の「ランダムマッチ」に残る。
    d.tap(X);
    assert!(!d.m.wants_watch_list() && d.m.is_active());
    assert_eq!(d.cmds, vec![]);
    let mut rows = MenuRows::new();
    d.m.render(Conn::Waiting, &quiet(), 0, &mut rows);
    let t: Vec<&str> = rows.lines[..rows.len].iter().map(LineBuf::as_str).collect();
    assert!(t.contains(&format!("> {}", T_RANDOM.ja).as_str()), "{t:?}");
    // 「もどる」の項目を決定しても元のメニューへ。
    let mut d = ListDriver::new(&[]);
    assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
    d.tap(Z);
    assert!(!d.m.wants_watch_list() && d.m.is_active());
    assert_eq!(d.cmds, vec![]);
}

#[test]
fn a_list_row_reads_names_versus_names_and_the_watcher_count() {
    let rows = [
        wrow(1, "Alice", "Bob", 3, 10),
        wrow(2, "Carol-12345678", "Dave", 0, 10),
        wrow(3, "Erin", "Frank", 10, 10),
    ];
    let d = ListDriver::new(&rows);
    let t = d.text();
    assert_eq!(t[1], format!("> {}", row_line(&rows[0])));
    // 名前は12文字まで。超えた分は切る。
    assert_eq!(t[2], format!("  {}", row_line(&rows[1])));
    assert!(t[2].starts_with("  Carol-123456 vs Dave"), "{:?}", t[2]);
    assert_eq!(t[3], format!("  {}", row_line(&rows[2])));
    assert!(t[3].ends_with("10/10") && t[1].ends_with(" 3/10"), "{t:?}");
    let r = d.rows();
    assert_eq!(
        r.styles[1..4],
        [RowStyle::Selected, RowStyle::Normal, RowStyle::Hint],
        "満員の行は灰色"
    );
}

#[test]
fn eight_rows_show_and_the_rest_scroll_with_more_lines_above_and_below() {
    let rows: Vec<WatchRow> = (0..12)
        .map(|i| wrow(i + 1, &format!("P{i}"), &format!("Q{i}"), 0, 10))
        .collect();
    let mut d = ListDriver::new(&rows);
    let shown = |d: &ListDriver| -> Vec<String> {
        d.text()
            .into_iter()
            .filter(|l| l.contains(" vs "))
            .map(|l| l[2..].split_whitespace().next().unwrap().to_string())
            .collect()
    };
    assert_eq!(shown(&d), ["P0", "P1", "P2", "P3", "P4", "P5", "P6", "P7"]);
    let t = d.text();
    assert_eq!(
        t[0],
        format!("{}{}{}", T_SPECTATE.ja, T_WATCH_DASH.ja, T_RANDOM.ja)
    );
    assert_eq!(t[1], "", "先頭では上の行は空");
    assert_eq!(t[10], "  ▼ ほか 4 件", "{t:?}");
    let len_top = d.rows().len;
    // 8行目より下へ動かすと先頭の行が隠れ、上に ▲ が出る。
    for _ in 0..8 {
        d.tap(DOWN);
    }
    assert_eq!(shown(&d), ["P1", "P2", "P3", "P4", "P5", "P6", "P7", "P8"]);
    let t = d.text();
    assert_eq!(t[1], "  ▲ ほか 1 件");
    assert_eq!(t[10], "  ▼ ほか 3 件");
    assert_eq!(
        d.rows().len,
        len_top,
        "スクロールしても行数（枠の高さ）が変わらない"
    );
    // 一番下まで進むと「もどる」。最後の行が見える。
    for _ in 0..4 {
        d.tap(DOWN);
    }
    assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
    assert_eq!(shown(&d)[7], "P11");
    let t = d.text();
    assert_eq!(t[1], "  ▲ ほか 4 件");
    assert_eq!(t[10], "");
    // 「もどる」から下へ進むと先頭へ折り返し、先頭から上へ進むと「もどる」へ戻る。
    d.tap(DOWN);
    assert_eq!(d.marked(), [format!("> {}", row_line(&rows[0]))]);
    assert_eq!(shown(&d)[0], "P0");
    d.tap(UP);
    assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
    // 8行以下なら「ほか」の行は出ない。
    let d = ListDriver::new(&rows[..8]);
    let t = d.text();
    assert!(!t.iter().any(|l| l.contains("ほか")), "{t:?}");
    assert_eq!(d.rows().len, len_top - 2);
}

#[test]
fn deciding_a_row_sends_that_row_and_leaves_the_list() {
    let rows = [
        wrow(1, "Alice", "Bob", 3, 10),
        wrow(2, "Carol", "Dave", 0, 10),
    ];
    let mut d = ListDriver::new(&rows);
    d.tap(DOWN);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::SpectateListed(rows[1])]);
    assert!(!d.m.wants_watch_list() && d.m.is_active());
    let mut d = ListDriver::new(&rows);
    d.tap(Z);
    assert_eq!(
        d.cmds,
        vec![Cmd::SpectateListed(rows[0])],
        "最初に決めれば最初の行"
    );
}

#[test]
fn full_rows_are_greyed_skipped_and_never_chosen() {
    let rows = [
        wrow(1, "Full-A", "Full-B", 10, 10),
        wrow(2, "Open-A", "Open-B", 9, 10),
        wrow(3, "Full-C", "Full-D", 1, 1),
        wrow(4, "Open-C", "Open-D", 0, 10),
    ];
    let mut d = ListDriver::new(&rows);
    assert_eq!(
        d.marked(),
        [format!("> {}", row_line(&rows[1]))],
        "最初は選べる最初の行"
    );
    d.tap(DOWN);
    assert_eq!(
        d.marked(),
        [format!("> {}", row_line(&rows[3]))],
        "満員の行を飛ばす"
    );
    d.tap(DOWN);
    assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
    d.tap(DOWN);
    assert_eq!(
        d.marked(),
        [format!("> {}", row_line(&rows[1]))],
        "折り返しでも満員の先頭を飛ばす"
    );
    d.tap(UP);
    assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
    d.tap(UP);
    assert_eq!(d.marked(), [format!("> {}", row_line(&rows[3]))]);
    d.tap(UP);
    assert_eq!(
        d.marked(),
        [format!("> {}", row_line(&rows[1]))],
        "満員の行を飛ばして戻る"
    );
    assert_eq!(d.cmds, vec![]);
    // 全部満員ならカーソルは「もどる」にあり、決定すると一覧を出るだけ。
    let all_full = [wrow(1, "A", "B", 10, 10), wrow(2, "C", "D", 5, 5)];
    let mut d = ListDriver::new(&all_full);
    assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
    d.tap(DOWN);
    assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)], "動ける所が無い");
    d.tap(Z);
    assert_eq!(d.cmds, vec![], "満員の行を観戦する指示が出た");
    assert!(!d.m.wants_watch_list());
}

#[test]
fn a_row_that_fills_up_under_the_cursor_cannot_be_decided() {
    let rows = [
        wrow(1, "Alice", "Bob", 9, 10),
        wrow(2, "Carol", "Dave", 0, 10),
    ];
    let mut d = ListDriver::new(&rows);
    // 一度動かしたカーソルは行を覚える。その行が満員になっても動かない。
    d.tap(DOWN);
    d.tap(UP);
    assert_eq!(d.marked(), [format!("> {}", row_line(&rows[0]))]);
    let mut full = rows;
    full[0].watchers = 10;
    d.w.set(ListStatus::Ready, &full);
    assert_eq!(d.marked(), [format!("> {}", row_line(&full[0]))]);
    d.tap(Z);
    assert_eq!(d.cmds, vec![], "満員になった行を観戦する指示が出た");
    assert!(d.m.wants_watch_list(), "一覧を出てしまった");
    // 満員の行の上からも↓ で次の選べる行へ動ける。
    d.tap(DOWN);
    assert_eq!(d.marked(), [format!("> {}", row_line(&full[1]))]);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::SpectateListed(full[1])]);
}

#[test]
fn the_cursor_keeps_its_row_when_the_list_changes_and_never_slides_onto_another() {
    let rows = [
        wrow(1, "Alice", "Bob", 0, 10),
        wrow(2, "Carol", "Dave", 0, 10),
        wrow(3, "Erin", "Frank", 0, 10),
    ];
    let mut d = ListDriver::new(&rows);
    d.tap(DOWN);
    d.tap(DOWN);
    assert_eq!(d.marked(), [format!("> {}", row_line(&rows[2]))]);
    // 上の行が消えてもカーソルは同じ行（行の番号が2 → 1に変わる）。
    d.w.set(ListStatus::Ready, &rows[1..]);
    assert_eq!(d.marked(), [format!("> {}", row_line(&rows[2]))]);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::SpectateListed(rows[2])]);
    // 先頭に新しい行が割り込んでも同じ。
    let mut d = ListDriver::new(&rows);
    d.tap(DOWN);
    let fresh = wrow(9, "New", "One", 0, 10);
    d.w.set(ListStatus::Ready, &[fresh, rows[0], rows[1], rows[2]]);
    assert_eq!(d.marked(), [format!("> {}", row_line(&rows[1]))]);
    // 選択中の行が消えたら選べる最初の行へ戻る。別の行を指したままにするとカーソルの指す行が変わったことに気付けないため。
    d.w.set(ListStatus::Ready, &[fresh, rows[0], rows[2]]);
    assert_eq!(d.marked(), [format!("> {}", row_line(&fresh))]);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::SpectateListed(fresh)]);
    // 一度も動かしていない間は、最初に来た行ではなく選べる最初の行を指し続ける。
    let mut d = ListDriver::with(Lang::Ja, snap(ListStatus::Loading, &[]));
    assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
    d.w.set(ListStatus::Ready, &rows);
    assert_eq!(d.marked(), [format!("> {}", row_line(&rows[0]))]);
    // 「もどる」へ動かしたら一覧が変わっても「もどる」に留まる。
    d.tap(UP);
    assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
    d.w.set(ListStatus::Ready, &[fresh, rows[0]]);
    assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
}

#[test]
fn an_empty_loading_and_failed_list_say_so_and_offer_only_back() {
    for (status, text, style) in [
        (ListStatus::Ready, T_WATCH_EMPTY, RowStyle::Hint),
        (ListStatus::Loading, T_WATCH_LOADING, RowStyle::Hint),
        (ListStatus::Failed, T_WATCH_FAILED, RowStyle::Warn),
    ] {
        for lang in Lang::ALL {
            let d = ListDriver::with(lang, snap(status, &[]));
            let t = d.text();
            assert_eq!(t[1], format!("  {}", text.get(lang)), "{status:?} {lang:?}");
            assert_eq!(d.rows().styles[1], style);
            assert_eq!(d.marked(), [format!("> {}", T_BACK.get(lang))]);
            assert_eq!(*t.last().unwrap(), T_KEYS_WATCH.get(lang));
        }
    }
    // 空の一覧で ↑↓ しても「もどる」のまま。決定すると出る。
    let mut d = ListDriver::new(&[]);
    d.tap(DOWN);
    d.tap(UP);
    assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
    d.tap(Z);
    assert!(!d.m.wants_watch_list());
    assert_eq!(d.cmds, vec![]);
}

#[test]
fn the_english_list_screen_uses_the_english_texts() {
    let rows: Vec<WatchRow> = (0..10)
        .map(|i| wrow(i + 1, "Alice", "Bob", 1, 10))
        .collect();
    let d = ListDriver::with(Lang::En, snap(ListStatus::Ready, &rows));
    let t = d.text();
    assert_eq!(t[0], "Watch ─ Random match");
    assert!(t.contains(&"  ▼ 2 more".to_string()), "{t:?}");
    assert_eq!(
        *t.last().unwrap(),
        "↑↓ Move   Confirm: Watch   Cancel: Back"
    );
    assert!(d.marked()[0].starts_with("> Alice"));
    let e = ListDriver::with(Lang::En, snap(ListStatus::Ready, &[]));
    assert_eq!(e.text()[1], "  There are no random matches to watch");
}

#[test]
fn the_list_screen_ends_when_the_link_is_made_and_a_hundred_rows_scroll_to_the_end() {
    let rows = [wrow(1, "Alice", "Bob", 0, 10)];
    let mut d = ListDriver::new(&rows);
    d.conn = connected();
    d.tap(Z);
    assert_eq!(d.cmds, vec![], "つながった後に観戦の指示が出た");
    assert!(!d.m.wants_watch_list());
    let many: Vec<WatchRow> = (0..100)
        .map(|i| wrow(i + 1, "Alice", "Bob", i % 10, 10))
        .collect();
    let mut d = ListDriver::new(&many);
    // 満員の行はない（観戦者数は0/10〜9/10の繰り返しで、満員は10/10だけ）。全部の行をたどって「もどる」へ進む。
    let selectable = many.iter().filter(|r| !r.is_full()).count();
    for _ in 0..selectable {
        d.tap(DOWN);
        assert_eq!(d.marked().len(), 1);
    }
    assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
    d.tap(DOWN);
    assert_eq!(d.marked(), [format!("> {}", row_line(&many[0]))]);
}

#[test]
fn every_list_screen_row_fits_the_box_and_the_screen() {
    let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    let game = game_font_spec("");
    let limit = MENU_LIMIT;
    let longest = "W".repeat(32);
    let rows: Vec<WatchRow> = (0..40)
        .map(|i| wrow(i + 1, &longest, &longest, 10, 10))
        .collect();
    let mut tallest = 0;
    for lang in Lang::ALL {
        for (status, list) in [
            (ListStatus::Ready, &rows[..]),
            (ListStatus::Ready, &rows[..3]),
            (ListStatus::Ready, &rows[..0]),
            (ListStatus::Loading, &rows[..0]),
            (ListStatus::Failed, &rows[..0]),
        ] {
            let mut d = ListDriver::with(lang, snap(status, list));
            for step in 0..6 {
                let r = d.rows();
                assert!(r.len <= MENU_ROWS);
                tallest = tallest.max(crate::ui_layout::rows_height(&spec, &r.styles[..r.len]));
                for l in &r.lines[..r.len] {
                    assert!(l.as_str().chars().count() <= crate::overlay::MAX_TEXT);
                    for s in [&spec, &game] {
                        let w = crate::ui_layout::text_width(s, l.as_str());
                        assert!(
                            w <= limit,
                            "{lang:?} {step}: {w} 画素 > {limit}: {}",
                            l.as_str()
                        );
                    }
                }
                d.tap(DOWN);
            }
        }
    }
    let h = tallest + 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
    assert!(
        h <= 480 - 2 * crate::ui_layout::SCREEN_MARGIN,
        "枠の高さ {h} 画素"
    );
}

// ---------------- ルーム名ごとの一覧の画面 ----------------

use crate::lobby::{PlayRow, WaitRow};
use crate::watch_list::WatchName;

fn lroom(i: u8) -> LobbyRoom {
    LobbyRoom::parse(&format!("r.{:030x}", u128::from(i))).unwrap()
}

fn wait_row(i: u8, name: &str) -> LobbyRow {
    LobbyRow::Wait(WaitRow {
        name: WatchName::parse(name).unwrap(),
        room: lroom(i),
    })
}

fn play_row(i: u8, p1: &str, p2: &str, watchers: u8, cap: u8, watch: bool) -> LobbyRow {
    LobbyRow::Play(PlayRow {
        row: wrow(i, p1, p2, watchers, cap),
        watch,
    })
}

fn lsnap(status: ListStatus, rows: &[LobbyRow]) -> Box<LobbySnapshot> {
    let mut s = Box::new(LobbySnapshot::EMPTY);
    s.set(status, rows);
    s
}

/// 待機中の行の本文（名前を12枠に詰め、`T_LOBBY_WAITING`を35枠の右端へ寄せる）。
fn wait_line(name: &str, lang: Lang) -> String {
    let st = T_LOBBY_WAITING.get(lang);
    let pad = 35 - 12 - cells_of(st) as usize;
    format!("{name:<12}{}{ALIGN_RIGHT}{st}", " ".repeat(pad))
}

/// 観戦を許可していないペアの行の本文（観戦者数の代わりに`T_LOBBY_NO_WATCH`）。
fn nowatch_line(p1: &str, p2: &str, lang: Lang) -> String {
    format!("{p1:<12} vs {p2:<12} {}", T_LOBBY_NO_WATCH.get(lang))
}

/// ルーム名「abc」の「ルームマッチ」（対戦か観戦）を決定して一覧の画面を開いた状態。最初の一覧は読み込み中。
struct LobbyDriver {
    m: Menu,
    l: Box<LobbySnapshot>,
    cmds: Vec<Cmd>,
    conn: Conn,
}

impl LobbyDriver {
    fn open(kind: LobbyKind, lang: Lang) -> LobbyDriver {
        let m = Menu::new(ini())
            .with_room(RoomItem::On(abc()))
            .with_lang(lang)
            .with_lobby(true);
        let mut d = LobbyDriver {
            m,
            l: lsnap(ListStatus::Loading, &[]),
            cmds: Vec::new(),
            conn: Conn::Waiting,
        };
        d.m.open(0);
        // 項目はランダムマッチ・ルームマッチ・ルーム名・観戦のランダムマッチ・観戦のルームマッチの順。
        let downs = if kind == LobbyKind::Play { 1 } else { 4 };
        for _ in 0..downs {
            d.tap(DOWN);
        }
        d.tap(Z);
        assert_eq!(
            d.m.wants_lobby(),
            Some((abc(), kind)),
            "一覧の画面が開かない"
        );
        assert_eq!(d.cmds, vec![], "一覧を待つ間は指示を出さない");
        d
    }

    /// 一覧を届けて1 tick進める。
    fn with(kind: LobbyKind, lang: Lang, rows: &[LobbyRow]) -> LobbyDriver {
        let mut d = LobbyDriver::open(kind, lang);
        d.feed(ListStatus::Ready, rows);
        d
    }

    fn feed(&mut self, status: ListStatus, rows: &[LobbyRow]) {
        self.l.set(status, rows);
        self.tap(0);
    }

    fn tap(&mut self, key: u16) {
        for w in [key, 0] {
            let out = self.m.tick_with(
                &input(w, quiet(), self.conn),
                &WatchSnapshot::EMPTY,
                &self.l,
            );
            assert!(out.hold_game);
            self.cmds.extend(out.cmd);
        }
    }

    fn rows(&self) -> MenuRows {
        let mut r = MenuRows::new();
        self.m.render_with(
            self.conn,
            &quiet(),
            1_000_000,
            &mut r,
            &WatchSnapshot::EMPTY,
            &self.l,
        );
        r
    }

    fn text(&self) -> Vec<String> {
        let r = self.rows();
        r.lines[..r.len]
            .iter()
            .map(|l| l.as_str().to_string())
            .collect()
    }

    fn marked(&self) -> Vec<String> {
        self.text()
            .into_iter()
            .filter(|l| l.starts_with("> "))
            .collect()
    }

    fn at_back(&self) -> Vec<String> {
        vec![format!("> {}", T_BACK.ja)]
    }
}

#[test]
fn a_play_lobby_with_an_empty_first_list_creates_without_showing_the_screen() {
    let mut d = LobbyDriver::open(LobbyKind::Play, Lang::Ja);
    let t = d.text();
    assert_eq!(t[0], format!("{}{}abc", T_ROOM.ja, T_WATCH_DASH.ja));
    assert_eq!(t[1], format!("  {}", T_WATCH_LOADING.ja));
    d.tap(0);
    assert_eq!(d.cmds, vec![], "一覧が届く前に作った");
    d.l.set(ListStatus::Ready, &[]);
    // 空の一覧が届いたtickでルームを作る。画面の行を作る前に抜けるので「対戦を募集する」の画面は出ない。
    let out =
        d.m.tick_with(&input(0, quiet(), d.conn), &WatchSnapshot::EMPTY, &d.l);
    assert_eq!(out.cmd, Some(Cmd::LobbyCreate(abc())));
    assert!(d.m.wants_lobby().is_none() && d.m.is_open() && d.m.is_active());
    d.tap(0);
    d.tap(0);
    assert_eq!(
        d.cmds,
        vec![],
        "作った後に一覧の画面が戻った・指示が重なった"
    );
    assert!(d.m.wants_lobby().is_none());
}

#[test]
fn a_failed_or_loading_first_list_never_creates_and_offers_only_back() {
    for (status, text, style) in [
        (ListStatus::Loading, T_WATCH_LOADING, RowStyle::Hint),
        (ListStatus::Failed, T_WATCH_FAILED, RowStyle::Warn),
    ] {
        for kind in [LobbyKind::Play, LobbyKind::Watch] {
            for lang in Lang::ALL {
                let mut d = LobbyDriver::open(kind, lang);
                // 古い行が残っていても読み込み中・失敗の間は出さない。
                d.feed(
                    status,
                    &[wait_row(1, "Alice"), play_row(2, "A", "B", 0, 10, true)],
                );
                let t = d.text();
                assert_eq!(t[1], format!("  {}", text.get(lang)), "{status:?} {kind:?}");
                assert_eq!(d.rows().styles[1], style);
                assert_eq!(d.marked(), [format!("> {}", T_BACK.get(lang))]);
                assert_eq!(t.len(), 6, "{t:?}");
                assert_eq!(*t.last().unwrap(), T_KEYS_LOBBY_BACK.get(lang));
                assert!(!t.iter().any(|l| l.contains(T_LOBBY_CREATE.get(lang))));
                d.tap(Z);
                assert_eq!(d.cmds, vec![]);
                assert!(d.m.wants_lobby().is_none(), "もどるで出ない");
            }
        }
    }
}

/// 「待機中」の右端を観戦者数の右端にそろえる。ゲームの文字は英数字9画素・全角14画素なので空白で詰めるだけでは左にずれる。
/// 「観戦不可」は列に収まらず空白1つで続ける行なので右端へ寄せる印（`ALIGN_RIGHT`）を入れない。入れると右へ押し出される。
#[test]
fn lobby_waiting_ends_where_the_watcher_count_ends() {
    let game = game_font_spec("");
    let plain = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    let rows = [
        wait_row(1, "Alice"),
        play_row(2, "P1", "P2", 3, 10, true),
        play_row(3, "P3", "P4", 0, 10, false),
    ];
    let mut measured = 0;
    for lang in Lang::ALL {
        let t = LobbyDriver::with(LobbyKind::Play, lang, &rows).text();
        assert!(t[1].contains(ALIGN_RIGHT), "{lang:?}: {t:?}");
        assert!(
            t[3].contains(T_LOBBY_NO_WATCH.get(lang)) && !t[3].contains(ALIGN_RIGHT),
            "{lang:?}: {t:?}"
        );
        for spec in [&game, &plain] {
            let w = |l: &str| crate::ui_layout::text_width(spec, l);
            assert_eq!(w(&t[1]), w(&t[2]), "{lang:?}: {t:?}");
            measured += 1;
        }
    }
    assert_eq!(measured, 2 * Lang::ALL.len());
}

#[test]
fn a_play_lobby_lists_rows_then_create_then_back_and_each_decision_sends_its_command() {
    let rows = [
        wait_row(1, "Alice"),
        play_row(2, "P1", "P2", 3, 10, true),
        wait_row(3, "Bob"),
    ];
    let d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
    let t = d.text();
    assert_eq!(t.len(), 9, "{t:?}");
    assert_eq!(t[0], format!("{}{}abc", T_ROOM.ja, T_WATCH_DASH.ja));
    assert_eq!(t[1], format!("> {}", wait_line("Alice", Lang::Ja)));
    assert_eq!(t[2], format!("  {}", row_line(&wrow(2, "P1", "P2", 3, 10))));
    assert_eq!(t[3], format!("  {}", wait_line("Bob", Lang::Ja)));
    assert_eq!(t[4], "", "行と「対戦を募集する」の間は空ける");
    assert_eq!(t[5], format!("  {}", T_LOBBY_CREATE.ja));
    assert_eq!(
        t[6],
        format!("  {}", T_BACK.ja),
        "「対戦を募集する」と「もどる」は続ける"
    );
    assert_eq!(t[8], T_KEYS_LOBBY_JOIN.ja);
    // 待機中の行 → LobbyJoin。
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::LobbyJoin(abc(), lroom(1))]);
    assert!(d.m.wants_lobby().is_none() && d.m.is_open());
    // 試合中の行 → SpectateListed。
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
    d.tap(DOWN);
    d.tap(Z);
    assert_eq!(
        d.cmds,
        vec![Cmd::SpectateListed(wrow(2, "P1", "P2", 3, 10))]
    );
    assert!(d.m.wants_lobby().is_none());
    // 「対戦を募集する」 → LobbyCreate（打ったルーム名つき）。
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
    for _ in 0..3 {
        d.tap(DOWN);
    }
    assert_eq!(d.marked(), [format!("> {}", T_LOBBY_CREATE.ja)]);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::LobbyCreate(abc())]);
    assert!(d.m.wants_lobby().is_none() && d.m.is_open());
    // 「もどる」とキャンセルは指示を出さずに入口のメニューへ。
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
    for _ in 0..4 {
        d.tap(DOWN);
    }
    assert_eq!(d.marked(), d.at_back());
    d.tap(Z);
    assert_eq!(d.cmds, vec![]);
    assert!(d.m.wants_lobby().is_none() && d.m.is_active());
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
    d.tap(X);
    assert_eq!(d.cmds, vec![]);
    assert!(d.m.wants_lobby().is_none() && d.m.is_active());
}

#[test]
fn a_play_lobby_greys_full_and_unwatchable_matches_and_the_key_line_follows_the_cursor() {
    let rows = [
        wait_row(1, "Alice"),
        play_row(2, "Full-A", "Full-B", 10, 10, true),
        play_row(3, "No-A", "No-B", 0, 10, false),
        play_row(4, "Open-A", "Open-B", 2, 10, true),
    ];
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
    let t = d.text();
    assert_eq!(
        t[3],
        format!("  {}", nowatch_line("No-A", "No-B", Lang::Ja))
    );
    let r = d.rows();
    assert_eq!(
        r.styles[1..7],
        [
            RowStyle::Selected,
            RowStyle::Hint,
            RowStyle::Hint,
            RowStyle::Normal,
            RowStyle::GapMedium,
            RowStyle::Normal
        ]
    );
    assert_eq!(*t.last().unwrap(), T_KEYS_LOBBY_JOIN.ja);
    // 灰色の2行を飛ばす。キーの案内の行は試合中の行 → 「対戦を募集する」 → 「もどる」の順に替わる。
    d.tap(DOWN);
    assert_eq!(
        d.marked(),
        [format!(
            "> {}",
            row_line(&wrow(4, "Open-A", "Open-B", 2, 10))
        )]
    );
    assert_eq!(*d.text().last().unwrap(), T_KEYS_WATCH.ja);
    d.tap(DOWN);
    assert_eq!(d.marked(), [format!("> {}", T_LOBBY_CREATE.ja)]);
    assert_eq!(*d.text().last().unwrap(), T_KEYS_LOBBY_CREATE.ja);
    d.tap(DOWN);
    assert_eq!(d.marked(), d.at_back());
    assert_eq!(*d.text().last().unwrap(), T_KEYS_LOBBY_BACK.ja);
    d.tap(DOWN);
    assert_eq!(d.marked(), [format!("> {}", wait_line("Alice", Lang::Ja))]);
    d.tap(UP);
    assert_eq!(d.marked(), d.at_back(), "↑ も灰色を飛ばして折り返す");
    d.tap(UP);
    d.tap(UP);
    d.tap(UP);
    assert_eq!(d.marked(), [format!("> {}", wait_line("Alice", Lang::Ja))]);
    assert_eq!(d.cmds, vec![]);
    // 英語。
    let e = LobbyDriver::with(LobbyKind::Play, Lang::En, &rows);
    let t = e.text();
    assert_eq!(t[0], "Room match ─ abc");
    assert_eq!(t[1], format!("> {}", wait_line("Alice", Lang::En)));
    assert!(t[1].ends_with("Waiting"), "{t:?}");
    assert_eq!(
        t[3],
        format!("  {}", nowatch_line("No-A", "No-B", Lang::En))
    );
    assert!(t[3].ends_with("No watching"), "{t:?}");
    assert_eq!(t[6], "  Host a match");
    assert_eq!(*t.last().unwrap(), "↑↓ Move   Confirm: Play   Cancel: Back");
}

#[test]
fn the_row_of_the_room_i_am_waiting_in_is_grey_with_my_name_and_cannot_be_joined() {
    let rows = [
        wait_row(1, "Me"),
        wait_row(2, "Bob"),
        play_row(3, "Open-A", "Open-B", 2, 10, true),
    ];
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
    d.m.set_own_lobby(Some(lroom(1)));
    d.tap(0);
    let t = d.text();
    assert_eq!(t[1], format!("  {}", wait_line("Me", Lang::Ja)));
    let r = d.rows();
    assert_eq!(
        r.styles[1..4],
        [RowStyle::Hint, RowStyle::Selected, RowStyle::Normal],
        "自分の行は灰色・カーソルは次の待機中の行"
    );
    // ↓ も ↑ も自分の行へ止まらない。
    let bob = format!("> {}", wait_line("Bob", Lang::Ja));
    for _ in 0..3 {
        d.tap(DOWN);
    }
    assert_eq!(d.marked(), d.at_back());
    d.tap(DOWN);
    assert_eq!(d.marked(), [bob], "もどるの次は Bob（自分の行を飛ばす）");
    d.tap(UP);
    assert_eq!(d.marked(), d.at_back(), "↑ も自分の行を飛ばす");
    d.tap(DOWN);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::LobbyJoin(abc(), lroom(2))]);

    // カーソルが自分の行に残っているときは決定しても指示を出さず一覧の画面に留まる。
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows[..2]);
    // 一度動かしたカーソルは行の中身で覚えるので自分の行だと分かった後も残る。
    d.tap(DOWN);
    d.tap(UP);
    assert_eq!(
        d.marked(),
        [format!("> {}", wait_line("Me", Lang::Ja))],
        "前提: 自分の行にカーソルがある"
    );
    d.m.set_own_lobby(Some(lroom(1)));
    d.tap(Z);
    assert_eq!(d.cmds, vec![]);
    assert!(d.m.wants_lobby().is_some());

    // 自分の行だけならカーソルは「対戦を募集する」から始まる。
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows[..1]);
    d.m.set_own_lobby(Some(lroom(1)));
    d.tap(0);
    assert_eq!(d.marked(), [format!("> {}", T_LOBBY_CREATE.ja)]);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::LobbyCreate(abc())]);
}

#[test]
fn without_a_room_of_mine_in_the_list_every_waiting_row_stays_selectable() {
    let rows = [wait_row(1, "Alice"), wait_row(2, "Bob")];
    for own in [None, Some(lroom(9))] {
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
        d.m.set_own_lobby(own);
        d.tap(0);
        let r = d.rows();
        assert_eq!(r.styles[1..3], [RowStyle::Selected, RowStyle::Normal]);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::LobbyJoin(abc(), lroom(1))], "{own:?}");
    }
}

#[test]
fn a_watch_lobby_has_no_create_and_skips_waiting_unwatchable_and_full_rows() {
    let rows = [
        wait_row(1, "Alice"),
        wait_row(2, "Bob"),
        play_row(3, "Open-A", "Open-B", 2, 10, true),
        play_row(4, "Full-A", "Full-B", 10, 10, true),
        play_row(5, "No-A", "No-B", 0, 10, false),
        play_row(6, "Open-C", "Open-D", 0, 10, true),
    ];
    let mut d = LobbyDriver::with(LobbyKind::Watch, Lang::Ja, &rows);
    let t = d.text();
    assert_eq!(
        t[0],
        format!(
            "{}{}{}{}abc",
            T_SPECTATE.ja, T_WATCH_DASH.ja, T_ROOM.ja, T_WATCH_DASH.ja
        )
    );
    assert_eq!(
        t[1],
        format!("  {}", wait_line("Alice", Lang::Ja)),
        "待機中の行は出す"
    );
    assert!(!t.iter().any(|l| l.contains(T_LOBBY_CREATE.ja)), "{t:?}");
    let r = d.rows();
    assert_eq!(
        r.styles[1..7],
        [
            RowStyle::Hint,
            RowStyle::Hint,
            RowStyle::Selected,
            RowStyle::Hint,
            RowStyle::Hint,
            RowStyle::Normal
        ],
        "待機中・満員・観戦不可は灰色。選べる最初の行にカーソル"
    );
    assert_eq!(
        d.marked(),
        [format!(
            "> {}",
            row_line(&wrow(3, "Open-A", "Open-B", 2, 10))
        )]
    );
    d.tap(DOWN);
    assert_eq!(
        d.marked(),
        [format!(
            "> {}",
            row_line(&wrow(6, "Open-C", "Open-D", 0, 10))
        )]
    );
    d.tap(DOWN);
    assert_eq!(d.marked(), d.at_back());
    d.tap(DOWN);
    assert_eq!(
        d.marked(),
        [format!(
            "> {}",
            row_line(&wrow(3, "Open-A", "Open-B", 2, 10))
        )],
        "折り返しで待機中の行に止まらない"
    );
    d.tap(UP);
    assert_eq!(d.marked(), d.at_back());
    assert_eq!(d.cmds, vec![]);
    d.tap(UP);
    d.tap(Z);
    assert_eq!(
        d.cmds,
        vec![Cmd::SpectateListed(wrow(6, "Open-C", "Open-D", 0, 10))]
    );
    // 選べる試合中の行がない（全部満員か観戦不可）ならカーソルは「もどる」にある。決定しても観戦しない。
    let only_grey = [
        wait_row(1, "Alice"),
        play_row(4, "Full-A", "Full-B", 10, 10, true),
        play_row(5, "No-A", "No-B", 0, 10, false),
    ];
    let mut d = LobbyDriver::with(LobbyKind::Watch, Lang::Ja, &only_grey);
    assert_eq!(d.marked(), d.at_back());
    d.tap(Z);
    assert_eq!(d.cmds, vec![]);
    assert!(d.m.wants_lobby().is_none());
}

#[test]
fn a_watch_lobby_without_a_match_says_so_hides_waiting_rows_and_never_creates() {
    for lang in Lang::ALL {
        for rows in [vec![], vec![wait_row(1, "Alice"), wait_row(2, "Bob")]] {
            let mut d = LobbyDriver::with(LobbyKind::Watch, lang, &rows);
            let t = d.text();
            let msg = format!(
                "  {}abc{}",
                T_LOBBY_NONE_OPEN.get(lang),
                T_LOBBY_NONE_CLOSE.get(lang)
            );
            assert_eq!(t[1], msg, "{lang:?} {}", rows.len());
            assert_eq!(d.rows().styles[1], RowStyle::Hint);
            assert_eq!(t.len(), 6, "待機中の行を出さない: {t:?}");
            assert_eq!(d.marked(), [format!("> {}", T_BACK.get(lang))]);
            d.tap(0);
            assert_eq!(d.cmds, vec![], "ルームを作った");
            assert!(d.m.wants_lobby().is_some());
            // 試合中のペアが現れたら待機中の行も一緒に出す。
            let mut with_play = rows.clone();
            with_play.push(play_row(3, "Open-A", "Open-B", 0, 10, true));
            d.feed(ListStatus::Ready, &with_play);
            let t = d.text();
            assert!(!t.iter().any(|l| l.contains(&msg[2..])), "{t:?}");
            assert!(t.iter().any(|l| l.contains("Open-A")), "{t:?}");
            d.tap(DOWN);
            d.tap(DOWN);
            d.tap(Z);
            assert_eq!(
                d.cmds,
                vec![Cmd::SpectateListed(wrow(3, "Open-A", "Open-B", 0, 10))]
            );
        }
    }
    let d = LobbyDriver::with(LobbyKind::Watch, Lang::En, &[]);
    assert_eq!(
        d.text()[1],
        "  No matches are being played in room \"abc\"."
    );
}

#[test]
fn the_lobby_cursor_follows_the_row_content_when_the_list_changes() {
    let (w1, p2, w3, p4) = (
        wait_row(1, "Alice"),
        play_row(2, "P1", "P2", 0, 10, true),
        wait_row(3, "Bob"),
        play_row(4, "P3", "P4", 0, 10, true),
    );
    let line = |r: &LobbyRow| match r {
        LobbyRow::Wait(w) => wait_line(w.name.as_str(), Lang::Ja),
        LobbyRow::Play(p) => row_line(&p.row),
    };
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &[w1, p2, w3, p4]);
    d.tap(DOWN);
    d.tap(DOWN);
    assert_eq!(d.marked(), [format!("> {}", line(&w3))]);
    // 上の行が消えても同じ待機中の行（番号は2 → 1）。
    d.feed(ListStatus::Ready, &[p2, w3, p4]);
    assert_eq!(d.marked(), [format!("> {}", line(&w3))]);
    // 先頭に新しい行が割り込んでも同じ。
    let fresh = wait_row(9, "New");
    d.feed(ListStatus::Ready, &[fresh, p2, w3, p4]);
    assert_eq!(d.marked(), [format!("> {}", line(&w3))]);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::LobbyJoin(abc(), lroom(3))]);
    // 試合中の行も中身で覚える。
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &[w1, p2, w3, p4]);
    d.tap(DOWN);
    assert_eq!(d.marked(), [format!("> {}", line(&p2))]);
    d.feed(ListStatus::Ready, &[fresh, w1, p2, w3, p4]);
    assert_eq!(d.marked(), [format!("> {}", line(&p2))]);
    // 選んでいた行が消えたら別の行を指したままにせず選べる最初の行へ戻る。
    d.feed(ListStatus::Ready, &[fresh, w1, w3, p4]);
    assert_eq!(d.marked(), [format!("> {}", line(&fresh))]);
    // 動かしていない間は選べる最初の行を指し続ける。
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &[w1]);
    d.feed(ListStatus::Ready, &[fresh, w1]);
    assert_eq!(d.marked(), [format!("> {}", line(&fresh))]);
    // 「対戦を募集する」「もどる」に動かしたら一覧が変わってもそこに留まる。
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &[w1, p2]);
    d.tap(UP);
    assert_eq!(d.marked(), d.at_back());
    d.feed(ListStatus::Ready, &[fresh, w1, p2]);
    assert_eq!(d.marked(), d.at_back());
    d.tap(UP);
    assert_eq!(d.marked(), [format!("> {}", T_LOBBY_CREATE.ja)]);
    d.feed(ListStatus::Ready, &[fresh, w1, p2, w3]);
    assert_eq!(d.marked(), [format!("> {}", T_LOBBY_CREATE.ja)]);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::LobbyCreate(abc())]);
}

#[test]
fn a_row_that_fills_up_under_the_lobby_cursor_cannot_be_decided() {
    let ok = play_row(2, "Open-A", "Open-B", 9, 10, true);
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &[wait_row(1, "Alice"), ok]);
    d.tap(DOWN);
    let full = play_row(2, "Open-A", "Open-B", 10, 10, true);
    d.feed(ListStatus::Ready, &[wait_row(1, "Alice"), full]);
    d.tap(Z);
    assert_eq!(d.cmds, vec![], "満員になった行を観戦する指示が出た");
    assert!(d.m.wants_lobby().is_some());
}

#[test]
fn returning_to_the_lobby_shows_a_warning_until_the_cursor_moves_or_the_screen_ends() {
    let rows = [wait_row(1, "Alice"), wait_row(3, "Bob")];
    let gone = format!("  {}", T_LOBBY_GONE.ja);
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::LobbyJoin(abc(), lroom(1))]);
    assert!(d.m.wants_lobby().is_none());
    d.m.return_to_lobby();
    assert_eq!(
        d.m.wants_lobby(),
        Some((abc(), LobbyKind::Play)),
        "ルーム名を覚えている"
    );
    let t = d.text();
    assert_eq!(t[0], format!("{}{}abc", T_ROOM.ja, T_WATCH_DASH.ja));
    assert_eq!(t[1], gone);
    assert_eq!(d.rows().styles[1], RowStyle::Warn);
    // 警告の行は何もしなければ残る。
    d.tap(0);
    assert_eq!(d.text()[1], gone);
    // 戻った後に一覧が空になってもルームを作らず一覧を見せる。
    d.feed(ListStatus::Ready, &[]);
    assert_eq!(d.cmds.len(), 1, "戻った後に作った");
    assert!(d.text().contains(&format!("> {}", T_LOBBY_CREATE.ja)));
    d.feed(ListStatus::Ready, &rows);
    // カーソルを動かすと警告は消える。
    d.tap(DOWN);
    assert_ne!(d.text()[1], gone);
    assert_eq!(d.text().len(), 8, "{:?}", d.text());
    // 画面を出ても警告は消える。次に戻ったときは新しい警告を出す。
    d.m.return_to_lobby();
    assert!(!d.m.lobby_gone, "一覧の画面にいる間は何も変えない");
    d.tap(X);
    assert!(!d.m.lobby_gone && d.m.wants_lobby().is_none());
    // 英語。
    let mut e = LobbyDriver::with(LobbyKind::Play, Lang::En, &rows);
    e.tap(Z);
    e.m.return_to_lobby();
    assert_eq!(e.text()[1], "  That player is no longer waiting.");
}

#[test]
fn return_to_lobby_does_nothing_outside_the_open_menu_after_a_lobby_entry() {
    let mut m = Menu::new(ini()).with_lobby(true);
    m.return_to_lobby();
    assert!(
        m.wants_lobby().is_none() && !m.is_active(),
        "閉じているメニューを開いた"
    );
    m.open(0);
    m.return_to_lobby();
    assert!(
        m.wants_lobby().is_none(),
        "一覧に入っていないのに画面が出た"
    );
    // 一覧を使わない設定では何もしない。
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &[wait_row(1, "Alice")]);
    d.tap(Z);
    d.m = d.m.with_lobby(false);
    d.m.return_to_lobby();
    assert!(d.m.wants_lobby().is_none());
}

#[test]
fn a_lobby_of_twenty_rows_scrolls_eight_at_a_time_with_more_lines_above_and_below() {
    let rows: Vec<LobbyRow> = (0..20)
        .map(|i| {
            if i % 2 == 0 {
                wait_row(i + 1, &format!("W{i}"))
            } else {
                play_row(i + 1, &format!("P{i}"), "Q", 0, 10, true)
            }
        })
        .collect();
    assert_eq!(rows.len(), crate::lobby::LOBBY_ROWS_MAX);
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
    let first_name = |t: &[String]| t[2][2..].split_whitespace().next().unwrap().to_string();
    let t = d.text();
    assert_eq!(t[1], "", "先頭では上の行は空");
    assert_eq!(first_name(&t), "W0");
    assert_eq!(t[10], "  ▼ ほか 12 件", "{t:?}");
    let len = d.rows().len;
    for _ in 0..8 {
        d.tap(DOWN);
    }
    let t = d.text();
    assert_eq!(first_name(&t), "P1");
    assert_eq!(t[1], "  ▲ ほか 1 件");
    assert_eq!(t[10], "  ▼ ほか 11 件");
    assert_eq!(d.rows().len, len, "スクロールしても枠の高さが変わらない");
    // 最後の行を越えて「対戦を募集する」へ。最後の行が見える。
    for _ in 0..12 {
        d.tap(DOWN);
    }
    assert_eq!(d.marked(), [format!("> {}", T_LOBBY_CREATE.ja)]);
    let t = d.text();
    assert_eq!(t[1], "  ▲ ほか 12 件");
    assert_eq!(t[10], "");
    assert!(t[9].contains("Q"), "最後の行が見える: {t:?}");
    d.tap(DOWN);
    assert_eq!(d.marked(), d.at_back());
    d.tap(DOWN);
    assert_eq!(d.marked(), [format!("> {}", wait_line("W0", Lang::Ja))]);
    assert_eq!(d.text()[1], "");
    // 8行以下なら「ほか」の行は出ない。
    let d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows[..8]);
    assert!(!d.text().iter().any(|l| l.contains("ほか")));
    assert_eq!(d.rows().len, len - 2);
    // 英語。
    let mut e = LobbyDriver::with(LobbyKind::Play, Lang::En, &rows);
    assert_eq!(e.text()[10], "  ▼ 12 more");
    e.tap(UP);
    e.tap(UP);
    assert_eq!(e.text()[1], "  ▲ 12 more");
}

#[test]
fn the_lobby_screen_ends_when_the_link_is_made() {
    let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &[wait_row(1, "Alice")]);
    d.conn = connected();
    d.tap(Z);
    assert_eq!(d.cmds, vec![], "つながった後に指示が出た");
    assert!(d.m.wants_lobby().is_none());
}

#[test]
fn without_with_lobby_the_room_decision_sends_the_old_commands_immediately() {
    // 設定済みのルーム名（iniの`room`）で決定する。
    for (downs, want) in [(1, Cmd::Room(abc())), (4, Cmd::Spectate(abc()))] {
        // ↓の回数は先頭から数えるのでメニューは毎回作り直す。
        let mut m = Menu::new(ini()).with_room(RoomItem::On(abc()));
        m.open(0);
        let mut cmds = Vec::new();
        for key in std::iter::repeat_n(DOWN, downs).chain([Z]) {
            for w in [key, 0] {
                cmds.extend(m.tick(&input(w, quiet(), Conn::Waiting)).cmd);
            }
        }
        assert_eq!(cmds.last(), Some(&want));
        assert!(m.wants_lobby().is_none());
    }
    // 入力で決定する。
    let mut d = Driver::open_room_input();
    d.idle(2);
    let out = d.tick_text(0, &format!("abc{ENTER}"));
    assert_eq!(out.cmd, Some(Cmd::Room(abc())));
    assert!(d.m.wants_lobby().is_none());
}

#[test]
fn a_typed_room_name_opens_the_lobby_and_the_held_enter_does_not_decide_a_row() {
    for (kind, for_) in [
        (LobbyKind::Play, EditFor::Wait),
        (LobbyKind::Watch, EditFor::Spectate),
    ] {
        let mut d = Driver::new();
        d.m = Menu::new(ini())
            .with_room(RoomItem::On(RoomBuf::new()))
            .with_lobby(true);
        d.m.open(0);
        d.cursor_to(if for_ == EditFor::Wait {
            Item::Room
        } else {
            Item::Spectate
        });
        d.tap(Z);
        assert!(d.m.wants_text());
        d.idle(2);
        let out = d.tick_text(0, &format!("abc{ENTER}"));
        assert_eq!(out.cmd, None, "一覧を使うときは決定がすぐ指示にならない");
        assert_eq!(d.m.wants_lobby(), Some((abc(), kind)));
        assert!(out.hold_game);
        // Enterを押したままの入力ワードが遅れて立っても、最初の項目「もどる」を決定しない。
        let w = LobbySnapshot::EMPTY;
        for _ in 0..3 {
            let o =
                d.m.tick_with(&input(Z, quiet(), Conn::Waiting), &WatchSnapshot::EMPTY, &w);
            assert_eq!(o.cmd, None);
            assert!(
                d.m.wants_lobby().is_some(),
                "{kind:?}: 押したままのEnterで一覧を出た"
            );
        }
        // 離した後は一覧を操作できる。
        d.m.tick_with(&input(0, quiet(), Conn::Waiting), &WatchSnapshot::EMPTY, &w);
        d.m.tick_with(&input(X, quiet(), Conn::Waiting), &WatchSnapshot::EMPTY, &w);
        assert!(d.m.wants_lobby().is_none() && d.m.is_active());
        // 次の入力は前に打った名前で始まる。名前は一覧を使うかどうかによらず覚える。
        d.idle(2);
        d.cursor_to(Item::RoomName);
        d.tap(Z);
        assert_eq!(d.input_line(), "ルーム名: abc|");
    }
}

#[test]
fn every_lobby_screen_row_fits_the_box_and_the_screen() {
    let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    let game = game_font_spec("");
    let limit = MENU_LIMIT;
    let longest = "W".repeat(32);
    let rows: Vec<LobbyRow> = (0..crate::lobby::LOBBY_ROWS_MAX as u8)
        .map(|i| match i % 3 {
            0 => wait_row(i + 1, &longest),
            1 => play_row(i + 1, &longest, &longest, 10, 10, true),
            _ => play_row(i + 1, &longest, &longest, 0, 10, false),
        })
        .collect();
    let long_room = RoomBuf::from_name(&"W".repeat(32)).unwrap();
    let mut tallest = 0;
    for lang in Lang::ALL {
        for kind in [LobbyKind::Play, LobbyKind::Watch] {
            for (status, list) in [
                (ListStatus::Ready, &rows[..]),
                (ListStatus::Ready, &rows[..3]),
                (ListStatus::Ready, &rows[..0]),
                (ListStatus::Loading, &rows[..0]),
                (ListStatus::Failed, &rows[..0]),
            ] {
                for warn in [false, true] {
                    let mut d = LobbyDriver::open(kind, lang);
                    d.m.lobby_name = long_room;
                    d.feed(status, list);
                    if warn {
                        d.m.lobby_gone = true;
                    }
                    for step in 0..8 {
                        let r = d.rows();
                        assert!(r.len <= MENU_ROWS);
                        tallest =
                            tallest.max(crate::ui_layout::rows_height(&spec, &r.styles[..r.len]));
                        for l in &r.lines[..r.len] {
                            assert!(l.as_str().chars().count() <= crate::overlay::MAX_TEXT);
                            for s in [&spec, &game] {
                                let w = crate::ui_layout::text_width(s, l.as_str());
                                assert!(
                                    w <= limit,
                                    "{lang:?} {kind:?} {step}: {w} 画素 > {limit}: {}",
                                    l.as_str()
                                );
                            }
                        }
                        d.tap(DOWN);
                    }
                }
            }
        }
    }
    let h = tallest + 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
    assert!(
        h <= 480 - 2 * crate::ui_layout::SCREEN_MARGIN,
        "枠の高さ {h} 画素"
    );
}
