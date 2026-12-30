//! メニューの操作と行の並びの検査。

use super::status::MENU_LIMIT;
use super::*;

#[test]
fn opening_ignores_the_held_key_and_holds_the_game() {
    let mut m = Menu::new(ini());
    assert!(!m.is_active());
    assert!(
        !m.tick(&input(Z, quiet(), Conn::Waiting)).hold_game,
        "閉じている間は握らない"
    );
    m.open(Z);
    assert!(m.is_active());
    let out = m.tick(&input(Z, quiet(), Conn::Waiting));
    assert_eq!(
        out,
        TickOut {
            cmd: None,
            hold_game: true,
            answer: None,
            clip: None
        }
    );
    m.tick(&input(0, quiet(), Conn::Waiting));
    let out = m.tick(&input(Z, quiet(), Conn::Waiting));
    assert_eq!(out.cmd, Some(Cmd::Create));
}

#[test]
fn up_down_and_decide_choose_items() {
    let mut d = Driver::new();
    assert_eq!(d.m.cursor, 0);
    d.tap(DOWN);
    assert_eq!(d.m.cursor, 1);
    for _ in 0..6 {
        d.tap(DOWN);
    }
    assert_eq!(d.m.cursor, 7, "戻る");
    d.tap(DOWN);
    assert_eq!(d.m.cursor, 0, "下の端で折り返す");
    d.tap(UP);
    assert_eq!(d.m.cursor, 7, "上の端で折り返す");
    for _ in 0..6 {
        d.tap(UP);
    }
    assert_eq!(d.m.cursor, 1);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::Paste]);
    d.tap(UP);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::Paste, Cmd::Create]);
    d.tap(0x1000);
    assert_eq!(d.cmds.last(), Some(&Cmd::Create));
    assert!(!d.text().iter().any(|l| l.contains(T_CANCEL.ja)));
    d.note.state = CodeState::Offered;
    assert!(d.text().iter().any(|l| l.contains(T_CANCEL.ja)));
    for _ in 0..3 {
        d.tap(DOWN);
    }
    d.tap(Z);
    assert_eq!(d.cmds.last(), Some(&Cmd::Cancel));
    d.tap(DOWN);
    assert!(d.m.is_active());
    d.tap(Z);
    assert!(!d.m.is_active());
    for key in [X, ESC] {
        let mut d = Driver::new();
        d.tap(key);
        assert!(!d.m.is_active(), "key {key:#x}");
    }
}

#[test]
fn closing_feeds_zero_until_the_word_is_zero() {
    let mut m = Menu::new(ini());
    m.open(0);
    assert!(m.tick(&input(X, quiet(), Conn::Waiting)).hold_game);
    for _ in 0..10 {
        let out = m.tick(&input(X, quiet(), Conn::Waiting));
        assert!(out.hold_game && m.is_active(), "X を押している間は返さない");
    }
    let out = m.tick(&input(0, quiet(), Conn::Waiting));
    assert!(out.hold_game, "語が 0 になった tick も 0 を流す");
    assert!(!m.is_active());
    assert!(!m.tick(&input(0, quiet(), Conn::Waiting)).hold_game);
    let mut m = Menu::new(ini());
    m.open(0);
    m.tick(&input(X, quiet(), Conn::Waiting));
    let mut held = 1;
    while m.is_active() {
        held += 1;
        assert!(held < 1000, "上限で返らない");
        m.tick(&input(0x0010, quiet(), Conn::Waiting));
    }
    assert_eq!(
        held,
        CLOSE_MAX_TICKS + 2,
        "閉じ始めてから上限の tick 後に返す"
    );
}

#[test]
fn connecting_closes_the_menu_and_a_connected_menu_has_only_back() {
    let mut d = Driver::new();
    d.conn = Conn::Connected {
        seat: Seat::P1,
        host: false,
        shape: Some((Mode::Rollback, 1)),
        watch_off: false,
    };
    let out = d.m.tick(&input(Z, quiet(), d.conn));
    assert!(out.hold_game, "つながった tick もゲームへ返さない");
    assert_eq!(out.cmd, None, "つながった tick の決定は指示にしない");
    d.m.tick(&input(0, quiet(), d.conn));
    assert!(!d.m.is_active());
    let mut d2 = Driver::new();
    d2.conn = d.conn;
    let mut m = Menu::new(ini());
    m.open(0);
    let mut rows = MenuRows::new();
    m.render(d2.conn, &quiet(), 0, &mut rows);
    let texts: Vec<_> = rows.lines[..rows.len].iter().map(LineBuf::as_str).collect();
    assert!(texts.iter().any(|l| l.contains(T_BACK.ja)));
    assert!(
        !texts
            .iter()
            .any(|l| l.contains(T_CREATE.ja) || l.contains(T_PASTE.ja))
    );
    assert!(
        texts
            .iter()
            .any(|l| l.contains("接続しました。あなたは1Pです。"))
    );
    let mut m = Menu::new(ini());
    m.open(0);
    m.render(Conn::Ended, &quiet(), 0, &mut rows);
    let texts: Vec<_> = rows.lines[..rows.len].iter().map(LineBuf::as_str).collect();
    assert!(texts.iter().any(|l| l.contains(T_ENDED.ja)));
    assert!(texts.contains(&T_AGAIN.ja), "{texts:?}");
    assert!(!texts.contains(&T_RETRY.ja), "{texts:?}");
    assert!(!texts.iter().any(|l| l.contains(T_CREATE.ja)));
}

#[test]
fn ended_lines_say_connect_again_and_only_setup_failures_say_restart() {
    let mut out = [LineBuf::new(); 2];
    let mut st = [RowStyle::Normal; 2];
    for conn in [
        Conn::Ended,
        Conn::Finished,
        Conn::Unmatched(NoMatch::TimedOut),
        Conn::Unmatched(NoMatch::PeerHasNoGate),
        Conn::Unmatched(NoMatch::PeerLeft),
    ] {
        let n = corner_lines(conn, &quiet(), 0, None, Lang::Ja, &mut out, &mut st);
        assert_eq!(n, 2, "{conn:?}");
        assert_eq!(out[1].as_str(), T_AGAIN.ja, "{conn:?}");
        assert!(conn.is_end(), "{conn:?}");
    }
    assert!(Conn::OtherVersion { theirs: 0 }.is_end());
    for conn in [
        Conn::Waiting,
        Conn::Connected {
            seat: Seat::P1,
            host: false,
            shape: None,
            watch_off: false,
        },
        Conn::Found {
            seat: Seat::P1,
            shape: None,
            ready: false,
            left_secs: 1,
        },
    ] {
        assert!(!conn.is_end(), "{conn:?}");
    }
    let mut lines = [LineBuf::new(); STATUS_ROWS];
    let mut warn = [false; STATUS_ROWS];
    let note = |event| Note {
        event,
        paste_len: 77,
        ..quiet()
    };
    let k = event_lines(&note(Event::Ended), Lang::Ja, &mut lines, &mut warn);
    assert_eq!(lines[k - 1].as_str(), T_AGAIN.ja);
    let k = event_lines(&note(Event::Internal), Lang::Ja, &mut lines, &mut warn);
    assert_eq!(lines[k - 1].as_str(), T_RETRY.ja, "準備の失敗は起動し直し");
    let k = event_lines(&note(Event::Spent), Lang::Ja, &mut lines, &mut warn);
    let got: Vec<&str> = lines[..k].iter().map(LineBuf::as_str).collect();
    assert_eq!(
        got,
        [
            "貼り付けたコードの文字数 77 文字",
            T_SPENT.ja,
            T_EXPIRED_NEXT.ja
        ],
        "前のつながりのコードの断り"
    );
    assert!(warn[..k].iter().all(|w| *w));
}

#[test]
fn left_right_change_the_format_and_the_delay_only_on_their_rows() {
    use crate::delay_pick::DelayChoice::{Auto, Fixed};
    let mut d = Driver::new();
    d.tap(RIGHT);
    d.tap(LEFT);
    assert!(d.cmds.is_empty());
    let sel = d.m.shape();
    assert_eq!(
        (sel.mode, sel.delay, sel.touched),
        (Mode::Rollback, Fixed(1), false)
    );
    d.cursor_to(Item::Format);
    let t = d.text().join("\n");
    assert!(t.contains("同期方式　◀ rollback ▶"), "{t}");
    assert!(t.contains("ディレイ　◀ 1F ▶"), "{t}");
    d.tap(LEFT);
    assert!(d.cmds.is_empty(), "{:?}", d.cmds);
    d.tap(RIGHT);
    d.tap(RIGHT);
    assert_eq!(d.cmds, vec![Cmd::Shape(Pick::Delay, Fixed(1))]);
    assert!(d.text().join("\n").contains("同期方式　◀ delay ▶"));
    d.tap(LEFT);
    assert_eq!(d.cmds[1], Cmd::Shape(Pick::Rollback(1), Fixed(1)));
    d.cmds.clear();
    d.tap(DOWN);
    for _ in 0..4 {
        d.tap(LEFT);
    }
    assert_eq!(
        d.cmds,
        vec![
            Cmd::Shape(Pick::Rollback(0), Fixed(0)),
            Cmd::Shape(Pick::Rollback(1), Auto),
        ]
    );
    assert!(d.text().join("\n").contains("ディレイ　◀ auto ▶"));
    d.cmds.clear();
    for _ in 0..12 {
        d.tap(RIGHT);
    }
    let seen: Vec<(Pick, crate::delay_pick::DelayChoice)> = d
        .cmds
        .iter()
        .map(|c| match c {
            Cmd::Shape(p, c) => (*p, *c),
            other => panic!("{other:?}"),
        })
        .collect();
    let want: Vec<_> = (0..=8u8).map(|k| (Pick::Rollback(k), Fixed(k))).collect();
    assert_eq!(seen, want, "auto → 0 → … → 8");
    assert_eq!(d.m.shape().delay, Fixed(8));
    assert!(d.text().join("\n").contains("ディレイ　◀ 8F ▶"));
    d.cmds.clear();
    d.tap(UP);
    d.tap(RIGHT);
    d.tap(DOWN);
    d.tap(LEFT);
    assert_eq!(
        d.cmds,
        vec![
            Cmd::Shape(Pick::Delay, Fixed(8)),
            Cmd::Shape(Pick::Delay, Fixed(7))
        ]
    );
    assert!(d.m.shape().touched);
}

#[test]
fn left_right_change_the_seat_wish_only_on_its_row_and_only_while_idle() {
    let d = Driver::new();
    assert!(!d.text().iter().any(|l| l.contains("サイド　")));
    assert_eq!(d.m.seat(), None);
    let mut d = Driver::new();
    d.m = Menu::new(ini()).with_seat(SeatWish::P1);
    d.m.open(0);
    d.tap(RIGHT);
    d.cursor_to(Item::Seat);
    let t = d.text().join("\n");
    assert!(
        t.contains(&format!("{}◀ 1P ▶", lab8(T_SEAT, Lang::Ja))),
        "{t}"
    );
    d.cursor_to(Item::Format);
    d.tap(LEFT);
    assert!(d.cmds.iter().all(|c| !matches!(c, Cmd::Seat(_))));
    assert_eq!(d.m.seat(), Some(SeatWish::P1));
    d.cmds.clear();
    d.tap(UP);
    for _ in 0..3 {
        d.tap(RIGHT);
    }
    assert_eq!(
        d.cmds,
        vec![Cmd::Seat(SeatWish::P2), Cmd::Seat(SeatWish::Any)]
    );
    let t = d.text().join("\n");
    assert!(
        t.contains(&format!("{}◀ おまかせ ▶", lab8(T_SEAT, Lang::Ja))),
        "{t}"
    );
    for _ in 0..4 {
        d.tap(LEFT);
    }
    assert_eq!(
        d.cmds[2..],
        [Cmd::Seat(SeatWish::P2), Cmd::Seat(SeatWish::P1)]
    );
    assert_eq!(d.m.seat(), Some(SeatWish::P1));
    d.note.state = CodeState::Offered;
    assert!(
        !d.text().iter().any(|l| l.contains("サイド　")),
        "{:?}",
        d.text()
    );
    assert_eq!(d.m.seat(), Some(SeatWish::P1));
    d.note.state = CodeState::Idle;
    assert!(d.text().iter().any(|l| l.contains("サイド　")));
}

#[test]
fn the_rows_start_from_the_ini_shape() {
    use crate::delay_pick::DelayChoice::{Auto, Fixed};
    let rows_of = |shape: Shape| {
        let mut m = Menu::new(shape);
        m.open(0);
        let mut d = Driver::new();
        d.m = m;
        d.cursor_to(Item::Format);
        d.text()
    };
    for (shape, fmt, delay) in [
        (
            Shape {
                mode: Mode::Delay,
                delay: 1,
            },
            "同期方式　◀ delay ▶",
            "ディレイ　◀ 1F ▶",
        ),
        (
            Shape {
                mode: Mode::Rollback,
                delay: 5,
            },
            "同期方式　◀ rollback ▶",
            "ディレイ　◀ 5F ▶",
        ),
        (
            Shape {
                mode: Mode::Rollback,
                delay: 0,
            },
            "同期方式　◀ rollback ▶",
            "ディレイ　◀ 0F ▶",
        ),
        (
            Shape {
                mode: Mode::Rollback,
                delay: 9,
            },
            "同期方式　◀ rollback ▶",
            "ディレイ　◀ 8F ▶",
        ),
    ] {
        let t = rows_of(shape);
        assert!(t.iter().any(|l| l.contains(fmt)), "{fmt}: {t:?}");
        assert!(t.iter().any(|l| l.contains(delay)), "{delay}: {t:?}");
    }
    let at_delay_row = |shape: Shape, key: u16| {
        let mut d = Driver::new();
        d.m = Menu::new(shape);
        d.m.open(0);
        d.cursor_to(Item::Delay);
        d.tap(key);
        d.cmds
    };
    let rb5 = Shape {
        mode: Mode::Rollback,
        delay: 5,
    };
    assert_eq!(
        at_delay_row(rb5, LEFT),
        vec![Cmd::Shape(Pick::Rollback(4), Fixed(4))]
    );
    assert_eq!(
        at_delay_row(rb5, RIGHT),
        vec![Cmd::Shape(Pick::Rollback(6), Fixed(6))]
    );
    let mut d = Driver::new();
    d.m = Menu::new(rb5).with_start_auto(true);
    d.m.open(0);
    d.cursor_to(Item::Format);
    assert!(d.text().iter().any(|l| l.contains("ディレイ　◀ auto ▶")));
    assert!(d.cmds.is_empty() && !d.m.shape().touched);
    d.tap(RIGHT);
    assert_eq!(
        d.cmds,
        vec![Cmd::Shape(Pick::Delay, Auto)],
        "auto のまま形式だけ変える"
    );
    d.tap(LEFT);
    assert_eq!(d.cmds[1], Cmd::Shape(Pick::Rollback(5), Auto));
}

#[test]
fn every_menu_row_fits_the_box_and_the_screen() {
    let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    let known = |c: char| spec.slot_of(c).is_some();
    let mut widest = 0;
    let mut tallest = 0;
    let mut tallest_px = 0;
    let mut widest_corner = 0;
    let game = game_font_spec("");
    let mut widest_game = [0u32; 2];
    for lang in Lang::ALL {
        for ev in EVENTS {
            for st in ALL_STATES {
                for (room, with_name) in [
                    (RoomItem::Off, None),
                    (RoomItem::On(RoomBuf::new()), None),
                    (RoomItem::On(RoomBuf::new()), Some("W".repeat(32))),
                    (
                        RoomItem::On(RoomBuf::from_name(&"W".repeat(32)).unwrap()),
                        Some("W".repeat(32)),
                    ),
                    (
                        RoomItem::On(RoomBuf::new()),
                        Some(crate::player_name::DEFAULT_NAME.to_string()),
                    ),
                ] {
                    for opening in [false, true] {
                        let mut note = made_note();
                        note.event = ev;
                        note.state = st;
                        note.paste_len = 4_294_967_295;
                        note.code_len = 304;
                        note.name = sanitize_name(&[b'W'; 32], known);
                        note.room = sanitize_room(&"部".repeat(40), known);
                        note.retry_secs = u16::MAX;
                        // LANのホストの待機でアドレスの行をいちばん長くする。数は上限にする（3つを超える分はスクロール）。
                        note.lan_ips = [[255; 4]; LAN_IPS_MAX];
                        note.lan_n = LAN_IPS_MAX as u8;
                        note.lan_port = u16::MAX;
                        note.since = 1_000_000u32.wrapping_sub(86_399 * 100);
                        let mut m = Menu::new(ini())
                            .with_room(room)
                            .with_lang(lang)
                            .with_ini_notice(worst_ini_notice());
                        if let Some(name) = &with_name {
                            m = m
                                .with_player_name(NameBuf::lossy(name))
                                .with_seat(SeatWish::Any);
                        }
                        m.open(0);
                        m.set_opening(opening);
                        let mut rows = MenuRows::new();
                        m.render(Conn::Waiting, &note, 1_000_000, &mut rows);
                        assert!(rows.len <= MENU_ROWS);
                        tallest = tallest.max(rows.len);
                        tallest_px = tallest_px.max(crate::ui_layout::rows_height(
                            &spec,
                            &rows.styles[..rows.len],
                        ));
                        assert_eq!(
                            rows.lines[rows.len - 1].as_str(),
                            T_KEYS.get(lang),
                            "{lang:?} {ev:?} {st:?}"
                        );
                        assert_eq!(
                            rows.lines[rows.len - 2].as_str(),
                            "",
                            "{ev:?} {st:?}: 行が `MENU_ROWS` を越えて最後の行を潰した"
                        );
                        for l in &rows.lines[..rows.len] {
                            assert!(l.as_str().chars().count() <= crate::overlay::MAX_TEXT);
                            widest = widest.max(crate::ui_layout::text_width(&spec, l.as_str()));
                            let g = &mut widest_game[lang.index()];
                            *g = (*g).max(crate::ui_layout::text_width(&game, l.as_str()));
                        }
                        let mut corner = [LineBuf::new(); 2];
                        let mut cs = [RowStyle::Normal; 2];
                        let nc = corner_lines(
                            Conn::Waiting,
                            &note,
                            1_000_000,
                            None,
                            lang,
                            &mut corner,
                            &mut cs,
                        );
                        for l in &corner[..nc] {
                            widest_corner =
                                widest_corner.max(crate::ui_layout::text_width(&spec, l.as_str()));
                        }
                    }
                }
            }
        }
    }
    let limit = MENU_LIMIT;
    assert!(widest <= limit, "いちばん広い行 {widest} 画素 > {limit}");
    // 実機では英数字をゲームの文字（1文字9画素）で描くのでその幅でも枠に収める。
    for lang in Lang::ALL {
        let g = widest_game[lang.index()];
        assert!(
            g > 0 && g <= limit,
            "{lang:?}: ゲームの文字でいちばん広い行 {g} 画素 > {limit}"
        );
    }
    assert!(
        widest_corner <= limit,
        "いちばん広い左上の行 {widest_corner} 画素 > {limit}"
    );
    assert_eq!(tallest, MENU_ROWS, "行が全部埋まる組が無い");
    let h = tallest_px + 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
    assert!(
        h <= 480 - 2 * crate::ui_layout::SCREEN_MARGIN,
        "枠の高さ {h} 画素"
    );
}

#[test]
fn the_update_notice_text_names_the_version_or_says_only_that_one_is_out() {
    let lines = |found: Found, lang: Lang| {
        let mut out = [LineBuf::new(); UPDATE_NOTICE_LINES];
        let n = update_notice_lines(found, lang, &mut out);
        (n, out[0].as_str().to_string(), out[1].as_str().to_string())
    };
    let v = Found::Newer(Version::new(1, 2, 3));
    assert_eq!(
        lines(v, Lang::Ja),
        (
            2,
            "新しいバージョンがリリースされています（v1.2.3）".to_string(),
            "更新する場合は開いている花映塚を閉じ、HiganRTool.exeから起動しなおしてください。"
                .to_string()
        )
    );
    assert_eq!(
        lines(v, Lang::En),
        (
            2,
            "A new version has been released (v1.2.3)".to_string(),
            "To update, close the game and restart it from HiganRTool.exe.".to_string()
        )
    );
    let big = Found::Newer(Version::new(1023, 0, 17));
    assert_eq!(
        lines(big, Lang::En).1,
        "A new version has been released (v1023.0.17)"
    );
    let none = Found::Newer(None);
    assert_eq!(
        lines(none, Lang::Ja).1,
        "新しいバージョンがリリースされています"
    );
    assert_eq!(lines(none, Lang::En).1, "A new version has been released");
    assert_eq!(lines(none, Lang::En).0, 2);
    assert_eq!(
        lines(Found::None, Lang::Ja),
        (0, String::new(), String::new())
    );
}

fn update_probe_note(st: CodeState, ev: Event) -> Note {
    let known = |c: char| ui_glyphs().contains(&c);
    let mut note = made_note();
    note.event = ev;
    note.state = st;
    note.paste_len = 4_294_967_295;
    note.code_len = 304;
    note.name = sanitize_name(&[b'W'; 32], known);
    note.room = sanitize_room(&"部".repeat(40), known);
    note.retry_secs = u16::MAX;
    note.lan_ips = [[255; 4]; LAN_IPS_MAX];
    note.lan_n = LAN_IPS_MAX as u8;
    note.lan_port = u16::MAX;
    note.since = 1_000_000u32.wrapping_sub(86_399 * 100);
    note
}

/// `events`と言語・状態・開いている途中かどうかの全部の組み合わせで更新の知らせの行を見る。
/// 戻り値: (知らせを足した回数, メニューが満杯で足さなかった回数, いちばん高いメニューの行の高さの合計（画素）)
fn check_update_notice_rows(events: &[Event]) -> (u32, u32, u32) {
    let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    let game = game_font_spec("");
    let limit = MENU_LIMIT;
    let found = Found::Newer(Version::new(1023, 1023, 1023));
    let (mut shown, mut left_out, mut tallest_px) = (0u32, 0u32, 0u32);
    for lang in Lang::ALL {
        let mut want = [LineBuf::new(); UPDATE_NOTICE_LINES];
        update_notice_lines(found, lang, &mut want);
        for &ev in events {
            for st in ALL_STATES {
                for opening in [false, true] {
                    let note = update_probe_note(st, ev);
                    let mut m = Menu::new(ini())
                        .with_lang(lang)
                        .with_room(RoomItem::On(RoomBuf::new()))
                        .with_ini_notice(worst_ini_notice())
                        .with_player_name(NameBuf::lossy(&"W".repeat(32)))
                        .with_seat(SeatWish::Any);
                    m.open(0);
                    m.set_opening(opening);
                    let mut plain = MenuRows::new();
                    m.render(Conn::Waiting, &note, 1_000_000, &mut plain);
                    m.set_update(found);
                    let mut rows = MenuRows::new();
                    m.render(Conn::Waiting, &note, 1_000_000, &mut rows);
                    assert!(rows.len <= MENU_ROWS, "{ev:?} {st:?}");
                    if plain.len + 1 + UPDATE_NOTICE_LINES <= MENU_ROWS {
                        shown += 1;
                        assert_eq!(rows.len, plain.len + 1 + UPDATE_NOTICE_LINES);
                        assert_eq!(
                            rows.lines[plain.len - 1].as_str(),
                            T_KEYS.get(lang),
                            "知らせはキーの行の下"
                        );
                        assert_eq!(rows.styles[plain.len], RowStyle::GapMedium);
                        for (i, w) in want.iter().enumerate() {
                            assert_eq!(rows.lines[plain.len + 1 + i], *w);
                            assert_eq!(rows.styles[plain.len + 1 + i], RowStyle::Notice);
                        }
                    } else {
                        left_out += 1;
                        assert_eq!(rows.len, plain.len, "{ev:?} {st:?}: 満杯なのに足した");
                        assert!(plain.len + 1 + UPDATE_NOTICE_LINES > MENU_ROWS);
                    }
                    tallest_px = tallest_px.max(crate::ui_layout::rows_height(
                        &spec,
                        &rows.styles[..rows.len],
                    ));
                    for l in &rows.lines[..rows.len] {
                        for s in [&spec, &game] {
                            let w = crate::ui_layout::text_width(s, l.as_str());
                            assert!(w <= limit, "{lang:?}: {w} 画素 > {limit}: {}", l.as_str());
                        }
                    }
                }
            }
        }
    }
    (shown, left_out, tallest_px)
}

#[test]
fn the_update_notice_sits_under_the_keys_row_and_is_left_out_when_the_menu_is_full() {
    // 組み合わせどうしは独立しているので8スレッドに分ける。1スレッドでは時間がかかりすぎるため。
    let parts: Vec<(u32, u32, u32)> = std::thread::scope(|sc| {
        let hs: Vec<_> = EVENTS
            .chunks(EVENTS.len().div_ceil(8))
            .map(|events| sc.spawn(|| check_update_notice_rows(events)))
            .collect();
        hs.into_iter()
            .map(|h| h.join().expect("組の検査が落ちた（上のパニックの文）"))
            .collect()
    });
    let shown: u32 = parts.iter().map(|p| p.0).sum();
    let left_out: u32 = parts.iter().map(|p| p.1).sum();
    let tallest_px = parts.iter().map(|p| p.2).max().unwrap_or(0);
    assert_eq!(
        (shown + left_out) as usize,
        Lang::ALL.len() * EVENTS.len() * ALL_STATES.len() * 2,
        "見ていない組がある"
    );
    assert!(
        shown > 0 && left_out > 0,
        "足した {shown} 回・見送った {left_out} 回"
    );
    let h = tallest_px + 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
    assert!(
        h <= 480 - 2 * crate::ui_layout::SCREEN_MARGIN,
        "枠の高さ {h} 画素"
    );
}

#[test]
fn the_update_notice_is_not_drawn_on_the_sub_screens() {
    let found = Found::Newer(Version::new(1, 2, 3));
    let note = made_note();
    let mut m = Menu::new(ini()).with_player_name(NameBuf::lossy("Name"));
    m.set_update(found);
    m.open(0);
    let mut r = MenuRows::new();
    m.render(Conn::Waiting, &note, 1_000_000, &mut r);
    assert!(
        r.styles[..r.len].contains(&RowStyle::Notice),
        "入口のメニューに出ない"
    );
    m.open_confirm(0);
    m.render(Conn::Waiting, &note, 1_000_000, &mut r);
    assert!(
        !r.styles[..r.len].contains(&RowStyle::Notice),
        "確認の枠に出た"
    );
}

struct ConfirmDriver {
    m: Menu,
    answers: Vec<Answer>,
    conn: Conn,
}

impl ConfirmDriver {
    fn new() -> ConfirmDriver {
        let mut m = Menu::new(ini());
        m.open_confirm(0);
        ConfirmDriver {
            m,
            answers: Vec::new(),
            conn: connected(),
        }
    }

    fn tap(&mut self, key: u16) {
        for w in [key, 0] {
            let out = self.m.tick(&input(w, quiet(), self.conn));
            assert!(out.hold_game, "確かめの枠の間はゲームの入力を握る");
            assert_eq!(out.cmd, None);
            self.answers.extend(out.answer);
        }
    }

    fn text(&self) -> Vec<String> {
        let mut r = MenuRows::new();
        self.m.render(self.conn, &quiet(), 0, &mut r);
        r.lines[..r.len]
            .iter()
            .map(|l| l.as_str().to_string())
            .collect()
    }
}

#[test]
fn the_leave_confirmation_defaults_to_no_and_passes_a_cancel_only_after_yes() {
    let mut d = ConfirmDriver::new();
    assert!(d.m.is_active() && d.m.is_confirm());
    let t = d.text();
    assert_eq!(t[0], "対戦から抜けますか？", "{t:?}");
    assert!(
        t.contains(&"  はい".to_string()) && t.contains(&"> いいえ".to_string()),
        "{t:?}"
    );
    assert_eq!(t.last().map(String::as_str), Some(T_KEYS_CONFIRM.ja));
    let mut held = ConfirmDriver::new();
    held.m.open_confirm(Z);
    let out = held.m.tick(&input(Z, quiet(), held.conn));
    assert_eq!(out.answer, None);
    d.tap(Z);
    assert_eq!(d.answers, vec![Answer::Stay]);
    assert!(!d.m.is_active() && !d.m.take_pending_cancel());
    for key in [X, ESC] {
        let mut d = ConfirmDriver::new();
        d.tap(key);
        assert_eq!(d.answers, vec![Answer::Stay], "key {key:#x}");
        assert!(!d.m.take_pending_cancel());
    }
    let mut d = ConfirmDriver::new();
    d.tap(UP);
    assert!(d.text().contains(&"> はい".to_string()));
    d.tap(Z);
    assert_eq!(d.answers, vec![Answer::Leave]);
    assert!(!d.m.is_active(), "語が 0 になった tick で閉じ終わる");
    assert!(d.m.take_pending_cancel());
    assert!(!d.m.take_pending_cancel(), "取消は 1 回だけ");
    let mut d = ConfirmDriver::new();
    d.tap(DOWN);
    assert!(d.text().contains(&"> はい".to_string()));
    d.tap(DOWN);
    assert!(d.text().contains(&"> いいえ".to_string()));
    let mut d = ConfirmDriver::new();
    d.tap(UP);
    d.tap(0x1000);
    assert_eq!(d.answers, vec![Answer::Leave]);
}

#[test]
fn the_confirmation_closes_without_an_answer_when_the_link_is_gone() {
    let mut d = ConfirmDriver::new();
    d.conn = Conn::Finished;
    let out = d.m.tick(&input(Z, quiet(), d.conn));
    assert_eq!(out.answer, None);
    assert!(out.hold_game, "閉じ終わるまで 0 を流す");
    d.m.tick(&input(0, quiet(), d.conn));
    assert!(!d.m.is_active());
    assert!(!d.m.take_pending_cancel());
    let mut d = ConfirmDriver::new();
    d.tap(UP);
    d.m.tick(&input(Z, quiet(), d.conn));
    d.m.reset();
    assert!(!d.m.take_pending_cancel());
}

#[test]
fn the_opening_line_shows_only_while_the_net_is_opening() {
    let mut m = Menu::new(ini());
    m.open(0);
    let mut rows = MenuRows::new();
    m.render(Conn::Waiting, &quiet(), 0, &mut rows);
    let plain: Vec<String> = rows.lines[..rows.len]
        .iter()
        .map(|l| l.as_str().to_string())
        .collect();
    assert!(!plain.iter().any(|l| l.contains("準備")), "{plain:?}");
    m.set_opening(true);
    m.render(Conn::Waiting, &quiet(), 0, &mut rows);
    let t: Vec<String> = rows.lines[..rows.len]
        .iter()
        .map(|l| l.as_str().to_string())
        .collect();
    assert!(t.contains(&T_OPENING.ja.to_string()), "{t:?}");
    assert!(t.iter().any(|l| l.contains(T_CREATE.ja)) && t.iter().any(|l| l.contains(T_PASTE.ja)));
    m.set_opening(false);
    m.render(Conn::Waiting, &quiet(), 0, &mut rows);
    let t2: Vec<String> = rows.lines[..rows.len]
        .iter()
        .map(|l| l.as_str().to_string())
        .collect();
    assert_eq!(t2, plain);
}

#[test]
fn the_room_item_shows_only_with_a_room_server_and_sits_above_create() {
    let off = Menu::new(ini());
    let mut m = off;
    m.open(0);
    let t = texts_of(&m, &quiet());
    assert!(
        !t.iter()
            .any(|l| l.trim_start_matches(['>', ' ']) == T_ROOM.ja),
        "{t:?}"
    );
    assert!(!t.iter().any(|l| l == T_GROUP_PLAY.ja), "{t:?}");
    assert_eq!(t[0], T_GROUP_CODE.ja, "{t:?}");
    assert_eq!(t[1], format!("> {}", T_CREATE.ja), "{t:?}");
    let mut d = Driver::new();
    d.m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
    d.m.open(0);
    let t = d.text();
    assert_eq!(t[0], T_GROUP_PLAY.ja, "{t:?}");
    assert_eq!(t[1], format!("> {}", T_RANDOM.ja), "{t:?}");
    assert_eq!(
        t[2],
        format!("  {}", T_ROOM.ja),
        "ランダムマッチとルームマッチの間は詰める"
    );
    assert!(t[3].starts_with(&format!("  {}", T_ROOM_NAME.ja)), "{t:?}");
    assert_eq!(t[4], "");
    assert_eq!(t[5], T_GROUP_WATCH.ja, "{t:?}");
    assert_eq!(
        t[6],
        format!("  {}", T_RANDOM.ja),
        "観戦の先頭はランダムマッチ"
    );
    assert_eq!(t[7], format!("  {}", T_ROOM.ja), "観戦の中のルームマッチ");
    assert_eq!(t[8], "");
    assert_eq!(t[9], T_GROUP_CODE.ja, "{t:?}");
    assert_eq!(t[10], format!("  {}", T_CREATE.ja), "{t:?}");
    d.cursor_to(Item::Room);
    d.tap(Z);
    assert_eq!(d.cmds, vec![], "入力を経ずに指示が出た");
    assert!(d.m.wants_text(), "入力の状態にならない");
    d.tap(ESC);
    assert!(!d.m.wants_text() && d.m.is_active());
    for _ in 0..4 {
        d.tap(DOWN);
    }
    d.tap(Z);
    assert_eq!(d.cmds.last(), Some(&Cmd::Create));
    for _ in 0..4 {
        d.tap(UP);
    }
    assert_eq!(d.m.cursor, 1, "ランダムマッチの下はルームマッチ");
    d.tap(UP);
    assert_eq!(d.m.cursor, 0, "先頭はランダムマッチ");
    d.tap(UP);
    assert_eq!(d.m.cursor, 12, "上の端で折り返して戻る");
    d.note.state = CodeState::RoomWaiting;
    let t = d.text();
    assert!(t.iter().any(|l| l.contains(T_CANCEL.ja)), "{t:?}");
    assert_eq!(t[1], format!("  {}", T_RANDOM.ja), "待ちの間も選び直せる");
    d.cursor_to(Item::Random);
    for _ in 0..7 {
        d.tap(DOWN);
    }
    assert_eq!(d.m.cursor, 0, "7 つで 1 周");
    for _ in 0..5 {
        d.tap(DOWN);
    }
    d.tap(Z);
    assert_eq!(d.cmds.last(), Some(&Cmd::Cancel));
    let mut m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
    m.open(0);
    let mut rows = MenuRows::new();
    m.render(connected(), &quiet(), 0, &mut rows);
    assert!(
        !rows.lines[..rows.len]
            .iter()
            .any(|l| l.as_str().contains(T_ROOM.ja))
    );
}

#[test]
fn group_headings_come_once_before_their_first_item_and_the_cursor_never_rests_on_them() {
    let d = full_menu_driver();
    assert_eq!(
        d.text(),
        [
            T_GROUP_PLAY.ja.to_string(),
            format!("> {}", T_RANDOM.ja),
            format!("  {}", T_ROOM.ja),
            format!("  {}　{}", T_ROOM_NAME.ja, T_ROOM_UNSET.ja),
            String::new(),
            T_GROUP_WATCH.ja.to_string(),
            format!("  {}", T_RANDOM.ja),
            format!("  {}", T_ROOM.ja),
            String::new(),
            T_GROUP_CODE.ja.to_string(),
            format!("  {}", T_CREATE.ja),
            format!("  {}", T_PASTE.ja),
            format!("  {}", T_SPECTATE_CODE_PASTE.ja),
            String::new(),
            T_GROUP_LAN.ja.to_string(),
            format!("  {}", T_LAN_HOST.ja),
            format!("  {}", T_LAN_CLIENT.ja),
            format!("  {}", T_LAN_WATCH.ja),
            String::new(),
            format!("  {}　Alice", T_GROUP_SETTINGS.ja),
            format!("  {}", T_BACK.ja),
            String::new(),
            T_KEYS.ja.to_string(),
        ]
    );
    let styles: Vec<RowStyle> = d.rows().styles[..d.rows().len].to_vec();
    assert_eq!(
        styles[..18],
        [
            RowStyle::Title,
            RowStyle::Selected,
            RowStyle::Normal,
            RowStyle::Normal,
            RowStyle::GapMedium,
            RowStyle::Title,
            RowStyle::Normal,
            RowStyle::Normal,
            RowStyle::GapMedium,
            RowStyle::Title,
            RowStyle::Normal,
            RowStyle::Normal,
            RowStyle::Normal,
            RowStyle::GapMedium,
            RowStyle::Title,
            RowStyle::Normal,
            RowStyle::Normal,
            RowStyle::Normal,
        ]
    );
    assert_eq!(
        styles[18],
        RowStyle::GapSmall,
        "設定の前は小さい隙間（中くらいだと枠が画面の高さを越える）"
    );
    let r = d.rows();
    let styles: Vec<(&str, RowStyle)> = r.lines[..r.len]
        .iter()
        .zip(&r.styles[..r.len])
        .filter(|(l, _)| {
            [
                T_GROUP_PLAY.ja,
                T_GROUP_WATCH.ja,
                T_GROUP_CODE.ja,
                T_GROUP_LAN.ja,
            ]
            .contains(&l.as_str())
        })
        .map(|(l, s)| (l.as_str(), *s))
        .collect();
    assert_eq!(
        styles,
        [
            (T_GROUP_PLAY.ja, RowStyle::Title),
            (T_GROUP_WATCH.ja, RowStyle::Title),
            (T_GROUP_CODE.ja, RowStyle::Title),
            (T_GROUP_LAN.ja, RowStyle::Title)
        ]
    );
    let mut m = Menu::new(ini());
    m.open(0);
    assert_eq!(
        texts_of(&m, &quiet())[..12],
        [
            T_GROUP_CODE.ja.to_string(),
            format!("> {}", T_CREATE.ja),
            format!("  {}", T_PASTE.ja),
            // サーバーがなくても観戦コードとLANの行は出る。開いたときのカーソルは接続コードの先頭の項目にある。
            format!("  {}", T_SPECTATE_CODE_PASTE.ja),
            String::new(),
            T_GROUP_LAN.ja.to_string(),
            format!("  {}", T_LAN_HOST.ja),
            format!("  {}", T_LAN_CLIENT.ja),
            format!("  {}", T_LAN_WATCH.ja),
            String::new(),
            format!("  {}", T_GROUP_SETTINGS.ja),
            format!("  {}", T_BACK.ja),
        ]
    );
    let mut d = full_menu_driver();
    d.note.state = CodeState::RoomWaiting;
    d.note.since = 1_000_000 - 42;
    let t = d.text();
    assert_eq!(
        t[..11],
        [
            T_GROUP_PLAY.ja.to_string(),
            format!("> {}", T_RANDOM.ja),
            format!("  {}{}0:42", T_ROOM.ja, T_WAITING_MARK.ja),
            String::new(),
            T_GROUP_CODE.ja.to_string(),
            format!("  {}", T_CREATE.ja),
            format!("  {}", T_PASTE.ja),
            String::new(),
            format!("  {}　Alice", T_GROUP_SETTINGS.ja),
            format!("  {}", T_CANCEL.ja),
            format!("  {}", T_BACK.ja),
        ],
        "{t:?}"
    );
    let mut d = full_menu_driver();
    d.note.state = CodeState::SpectateIdle;
    assert_eq!(
        d.text()[..11],
        [
            T_GROUP_WATCH.ja.to_string(),
            format!("> {}", T_RANDOM.ja),
            format!("  {}", T_ROOM.ja),
            String::new(),
            T_GROUP_CODE.ja.to_string(),
            format!("  {}", T_SPECTATE_CODE_PASTE.ja),
            String::new(),
            T_GROUP_LAN.ja.to_string(),
            format!("  {}", T_LAN_WATCH.ja),
            String::new(),
            format!("  {}", T_BACK.ja),
        ]
    );
    let mut d = full_menu_driver();
    d.conn = connected();
    assert_eq!(d.text()[0], format!("> {}", T_BACK.ja));
    let mut d = full_menu_driver();
    d.note = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
    assert_eq!(d.text()[0], format!("> {}", T_SPECTATE_CANCEL.ja));
    let mut m = Menu::new(ini());
    m.open(0);
    let note = spectate_note(CodeState::SpectateIdle, Event::None);
    assert_eq!(
        texts_of(&m, &note)[..7],
        [
            T_GROUP_CODE.ja.to_string(),
            format!("> {}", T_SPECTATE_CODE_PASTE.ja),
            String::new(),
            T_GROUP_LAN.ja.to_string(),
            format!("  {}", T_LAN_WATCH.ja),
            String::new(),
            format!("  {}", T_BACK.ja),
        ]
    );
    let mut d = full_menu_driver();
    let (items, n) = d.m.items(d.conn, d.note.state);
    assert_eq!(n, 13, "{:?}", &items[..n]);
    for i in 0..2 * n {
        let r = d.rows();
        let marked: Vec<&str> = r.lines[..r.len]
            .iter()
            .map(LineBuf::as_str)
            .filter(|l| l.starts_with("> "))
            .collect();
        assert_eq!(marked.len(), 1, "{i} 回目: {marked:?}");
        let selected: Vec<RowStyle> = r.styles[..r.len]
            .iter()
            .copied()
            .filter(|s| *s == RowStyle::Selected)
            .collect();
        assert_eq!(selected.len(), 1, "{i} 回目");
        for (l, s) in r.lines[..r.len].iter().zip(&r.styles[..r.len]) {
            if *s == RowStyle::Title {
                assert!(!l.as_str().starts_with("> "), "見出しに印: {}", l.as_str());
            }
        }
        let at = d.m.settled_cursor(&d.m.items(d.conn, d.note.state));
        assert_eq!(
            at,
            i % n,
            "{i} 回目: 見出しや隙間の行を数えて動いた（開いたときは「ランダムマッチ」から）"
        );
        d.tap(DOWN);
    }
    assert_eq!(d.m.cursor, 0, "2 周して戻る");
    d.tap(UP);
    assert_eq!(d.m.cursor, n - 1);
    assert!(d.text().contains(&format!("> {}", T_BACK.ja)));
}

#[test]
fn settings_run_name_seat_then_shape_on_their_own_screen() {
    let screen = |m: &Menu, state: CodeState| {
        let mut m = *m;
        m.state = State::Settings;
        items_of(&m, Conn::Waiting, state)
    };
    let full = full_menu_driver().m;
    assert_eq!(
        items_of(&full, Conn::Waiting, CodeState::Idle),
        [
            Item::Random,
            Item::Room,
            Item::RoomName,
            Item::SpectateRandom,
            Item::Spectate,
            Item::Create,
            Item::Paste,
            Item::SpectateCode,
            Item::LanHost,
            Item::LanClient,
            Item::LanWatch,
            Item::Settings,
            Item::Back
        ]
    );
    assert!(items_of(&full, Conn::Waiting, CodeState::Idle).len() <= ITEMS_MAX);
    assert_eq!(
        screen(&full, CodeState::Idle),
        [
            Item::Name,
            Item::Seat,
            Item::Format,
            Item::Delay,
            Item::Lang,
            Item::Back
        ]
    );
    for (name, room, seat) in (0..8).map(|b| (b & 1 != 0, b & 2 != 0, b & 4 != 0)) {
        let mut m = Menu::new(ini());
        if name {
            m = m.with_player_name(NameBuf::lossy("Alice"));
        }
        if room {
            m = m.with_room(RoomItem::On(RoomBuf::new()));
        }
        if seat {
            m = m.with_seat(SeatWish::P1);
        }
        let want: Vec<Item> = [
            (name, Item::Name),
            (seat, Item::Seat),
            (true, Item::Format),
            (true, Item::Delay),
            (true, Item::Lang),
            (true, Item::Back),
        ]
        .into_iter()
        .filter(|(on, _)| *on)
        .map(|(_, i)| i)
        .collect();
        assert_eq!(screen(&m, CodeState::Idle), want, "{name} {room} {seat}");
        assert_eq!(
            items_of(&m, Conn::Waiting, CodeState::Idle).contains(&Item::RoomName),
            room,
            "ルーム名の行は入口のメニューに出る: {name} {room} {seat}"
        );
    }
    for st in [
        CodeState::Offered,
        CodeState::RoomWaiting,
        CodeState::Linking,
    ] {
        assert_eq!(
            screen(&full, st),
            [Item::Format, Item::Delay, Item::Lang, Item::Back],
            "待ちの間も設定の画面は開け、形は変えられる: {st:?}"
        );
    }
    let mut opening = full_menu_driver();
    opening.m.set_opening(true);
    assert_eq!(
        screen(&opening.m, CodeState::Idle),
        [Item::Format, Item::Delay, Item::Lang, Item::Back]
    );
    let t = full_menu_driver().text();
    let pos = |label: &str| {
        t.iter()
            .position(|l| l.trim_start_matches(['>', ' ']).starts_with(label))
            .unwrap_or_else(|| panic!("{label} の行が無い: {t:?}"))
    };
    assert!(pos(T_ROOM.ja) < pos(T_ROOM_NAME.ja), "{t:?}");
    let mut d = full_menu_driver();
    d.cursor_to(Item::Name);
    let t = d.text();
    let pos = |label: &str| {
        t.iter()
            .position(|l| l.trim_start_matches(['>', ' ']).starts_with(label))
            .unwrap_or_else(|| panic!("{label} の行が無い: {t:?}"))
    };
    assert!(pos(T_NAME.ja) < pos(T_SEAT.ja), "{t:?}");
    assert!(pos(T_SEAT.ja) < pos(T_FORMAT.ja), "{t:?}");
    assert!(pos(T_FORMAT.ja) < pos(T_DELAY_ROW.ja), "{t:?}");
    assert!(pos(T_DELAY_ROW.ja) < pos(T_LANG.ja), "{t:?}");
    assert!(pos(T_GROUP_SETTINGS.ja) < pos(T_NAME.ja), "{t:?}");
}

#[test]
fn a_decided_room_name_starts_without_the_input_and_an_empty_one_opens_it() {
    let abc = RoomBuf::from_name("abc").unwrap();
    let with_name = |name: RoomBuf| {
        let mut d = Driver::new();
        d.m = Menu::new(ini()).with_room(RoomItem::On(name));
        d.m.open(0);
        d.cursor_to(Item::Room);
        d
    };
    let mut d = with_name(abc);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::Room(abc)]);
    assert!(!d.m.wants_text(), "決まった名なのに入力が開いた");
    assert!(d.m.is_active(), "メニューが閉じた");
    d.cursor_to(Item::Spectate);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::Room(abc), Cmd::Spectate(abc)]);
    assert!(!d.m.wants_text(), "決まった名なのに観戦の入力が開いた");
    let mut d = with_name(RoomBuf::new());
    d.tap(Z);
    assert_eq!(d.cmds, vec![], "空の名で指示が出た");
    assert!(d.m.wants_text(), "空なのに入力が開かない");
    assert_eq!(d.m.edit_for, EditFor::Wait);
    d.tick_text(ESC, "");
    d.idle(2);
    assert!(!d.m.wants_text() && d.m.is_active());
    d.cursor_to(Item::Spectate);
    d.tap(Z);
    assert_eq!(d.cmds, vec![], "空の名で観戦の指示が出た");
    assert!(d.m.wants_text(), "空なのに観戦の入力が開かない");
    assert_eq!(d.m.edit_for, EditFor::Spectate);
    d.tick_text(0, "xyz");
    let out = d.tick_text(0, ENTER);
    let xyz = RoomBuf::from_name("xyz").unwrap();
    assert_eq!(out.cmd, Some(Cmd::Spectate(xyz)));
    d.idle(3);
    d.tap(Z);
    assert!(!d.m.wants_text());
    assert_eq!(d.cmds.last(), Some(&Cmd::Spectate(xyz)));
    assert_eq!(d.cmds.len(), 2, "{:?}", d.cmds);
}

#[test]
fn deciding_the_room_name_setting_only_asks_to_remember_it_and_the_next_start_uses_it() {
    let row = |d: &Driver, name: &str| {
        d.text()
            .iter()
            .any(|l| l.trim_start_matches(['>', ' ']) == format!("{}　{name}", T_ROOM_NAME.ja))
    };
    let mut d = Driver::open_room_set_input("");
    assert_eq!(d.text()[0], T_ROOM_NAME.ja);
    d.tick_text(0, "my-room");
    let out = d.tick_text(0, ENTER);
    let mine = RoomBuf::from_name("my-room").unwrap();
    assert_eq!(
        out.cmd,
        Some(Cmd::RoomSet(mine)),
        "設定の Enter の指示が違う"
    );
    assert_eq!(d.cmds, vec![Cmd::RoomSet(mine)]);
    assert!(
        !d.m.wants_text() && d.m.is_active(),
        "決めても入力が閉じない"
    );
    d.idle(2);
    assert!(row(&d, "my-room"), "{:?}", d.text());
    d.cursor_to(Item::Room);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::RoomSet(mine), Cmd::Room(mine)]);
    d.cursor_to(Item::Spectate);
    d.tap(Z);
    assert_eq!(
        d.cmds,
        vec![Cmd::RoomSet(mine), Cmd::Room(mine), Cmd::Spectate(mine)]
    );
    assert!(!d.m.wants_text());
    d.cursor_to(Item::RoomName);
    d.tap(Z);
    assert_eq!(d.input_line(), "ルーム名: my-room|");
    d.tick_text(0, "\u{8}".repeat(7).as_str());
    d.tick_text(0, "new");
    let out = d.tick_text(0, ENTER);
    let new = RoomBuf::from_name("new").unwrap();
    assert_eq!(out.cmd, Some(Cmd::RoomSet(new)));
    d.idle(2);
    assert!(row(&d, "new") && !row(&d, "my-room"), "{:?}", d.text());
    d.cursor_to(Item::Room);
    d.tap(Z);
    assert_eq!(d.cmds.last(), Some(&Cmd::Room(new)));
    assert_eq!(d.cmds.len(), 5, "{:?}", d.cmds);
    d.cursor_to(Item::RoomName);
    d.tap(Z);
    d.tick_text(0, "zzz");
    d.tick_text(ESC, "");
    d.idle(3);
    assert!(!d.m.wants_text() && d.m.is_active());
    assert!(row(&d, "new"), "{:?}", d.text());
    assert_eq!(d.cmds.len(), 5, "Esc で指示が出た");
    d.tap(Z);
    d.tick_text(0, "\u{8}".repeat(3).as_str());
    let out = d.tick_text(0, ENTER);
    assert_eq!(out.cmd, None);
    assert!(d.m.wants_text(), "空の名で入力が閉じた");
    assert!(d.text().iter().any(|l| l == T_ROOM_INPUT_EMPTY.ja));
}

#[test]
fn the_two_rows_use_the_hud_wording() {
    let value = |d: &Driver, label: Tx| {
        let want = format!("{}◀ ", lab8(label, Lang::Ja));
        d.text()
            .iter()
            .find_map(|l| {
                l.trim_start_matches(['>', ' '])
                    .strip_prefix(&want)
                    .and_then(|v| v.strip_suffix(" ▶"))
                    .map(str::to_string)
            })
            .unwrap_or_else(|| panic!("{} の行が無い: {:?}", label.ja, d.text()))
    };
    for (mode, delay, fmt, dl) in [
        (Mode::Rollback, 0u8, T_FORMAT_ROLLBACK.ja, "0F"),
        (Mode::Rollback, 5, T_FORMAT_ROLLBACK.ja, "5F"),
        (Mode::Delay, 1, T_FORMAT_DELAY.ja, "1F"),
    ] {
        let mut d = Driver::new();
        d.m = Menu::new(Shape { mode, delay });
        d.m.open(0);
        d.cursor_to(Item::Format);
        assert_eq!(value(&d, T_FORMAT), fmt, "{mode:?}");
        assert_eq!(value(&d, T_DELAY_ROW), dl, "{mode:?}");
    }
    assert_eq!(
        (T_FORMAT_ROLLBACK.ja, T_FORMAT_DELAY.ja),
        ("rollback", "delay")
    );
    let mut d = Driver::new();
    d.cursor_to(Item::Delay);
    let mut seen = vec![value(&d, T_DELAY_ROW)];
    for key in [LEFT, LEFT, LEFT, RIGHT] {
        d.tap(key);
        seen.push(value(&d, T_DELAY_ROW));
    }
    assert_eq!(seen, ["1F", "0F", "auto", "auto", "0F"]);
    let t = d.text().join("\n");
    for old in ["通信方式", "Rollback（", "Delay", "delay 方式"] {
        assert!(!t.contains(old), "{old}: {t}");
    }
}

/// 既定の名前（`DEFAULT_NAME`）のままのメニュー。
fn default_name_driver() -> Driver {
    name_driver(crate::player_name::DEFAULT_NAME)
}

fn hint_shown(d: &Driver) -> bool {
    d.text().iter().any(|l| l == T_NAME_FIRST.ja)
}

#[test]
fn the_name_hint_shows_only_while_the_name_is_the_default_and_nothing_else_is_said() {
    let d = default_name_driver();
    assert!(hint_shown(&d), "{:?}", d.text());
    let r = d.rows();
    let at = r.lines[..r.len]
        .iter()
        .position(|l| l.as_str() == T_NAME_FIRST.ja)
        .unwrap();
    assert_eq!(r.styles[at], RowStyle::Normal);
    assert_eq!(r.lines[at - 1].as_str(), "", "案内の前は隙間");
    assert!(!hint_shown(&name_driver("Alice")), "決めた名前で案内が出た");
    // 名前の項目を持たないメニューには名前を設定する場所がないので出さない。
    assert!(!hint_shown(&Driver::new()));
    // 状況の行（イベント・準備中・接続した後）があればそちらを優先する。
    let mut d = default_name_driver();
    d.note.event = Event::Empty;
    assert!(!hint_shown(&d));
    let mut d = default_name_driver();
    d.m.set_opening(true);
    assert!(!hint_shown(&d));
    let mut d = default_name_driver();
    d.conn = connected();
    assert!(!hint_shown(&d));
    // 設定の画面の中では案内しない。名前を設定すると消える。
    let mut d = default_name_driver();
    d.cursor_to(Item::Name);
    assert!(!hint_shown(&d));
    d.tap(Z);
    d.tick_text(0, "\u{8}".repeat(TEXT_PER_TICK).as_str());
    d.tick_text(0, "Neo");
    d.tick_text(0, ENTER);
    d.idle(3);
    d.tap(X);
    assert!(!hint_shown(&d), "名前を決めたのに案内が残る");
    assert_eq!(d.m.name, Some(NameBuf::from_name("Neo").unwrap()));
}

#[test]
fn only_the_first_open_of_a_default_named_menu_rests_on_settings() {
    let mut d = default_name_driver();
    let at = |d: &Driver| {
        let (v, n) = d.m.items(d.conn, d.note.state);
        v[d.m.settled_cursor(&(v, n))]
    };
    assert_eq!(at(&d), Item::Settings, "最初に開いたとき");
    let t = d.text();
    assert!(
        t.iter()
            .any(|l| l.starts_with("> ") && l.contains(T_GROUP_SETTINGS.ja)),
        "{t:?}"
    );
    d.tap(DOWN);
    assert_eq!(at(&d), Item::Back);
    d.tap(X);
    d.idle(3);
    d.m.open(0);
    assert_eq!(at(&d), Item::Create, "2 回目は先頭");
    // 名前が既定でなければ最初に開いたときも先頭。
    let d = name_driver("Alice");
    let (v, n) = d.m.items(d.conn, d.note.state);
    assert_eq!(v[d.m.settled_cursor(&(v, n))], Item::Create);
    // 名前の項目を持たないメニューも先頭。
    let d = Driver::new();
    let (v, n) = d.m.items(d.conn, d.note.state);
    assert_eq!(v[d.m.settled_cursor(&(v, n))], Item::Create);
    // 最初に開いたときに「設定」の項目がなければ（接続した後）先頭のまま。次に開くときも先頭。
    let mut m = Menu::new(ini()).with_player_name(NameBuf::lossy(crate::player_name::DEFAULT_NAME));
    m.open(0);
    let (v, n) = m.items(connected(), CodeState::Idle);
    assert_eq!(v[m.settled_cursor(&(v, n))], Item::Back);
}

#[test]
fn the_settings_screen_opens_under_the_entry_menu_and_cancel_goes_back_one_level() {
    let mut d = name_driver("Alice");
    d.cursor_to(Item::Settings);
    d.tap(Z);
    assert_eq!(d.m.state, State::Settings);
    assert!(d.m.is_open() && d.m.is_active() && !d.m.wants_text());
    assert_eq!(d.text()[0], T_GROUP_SETTINGS.ja);
    // 先頭の項目から。
    assert!(d.text()[1].starts_with("> "), "{:?}", d.text());
    // キャンセルすると入口のメニューへ戻り「設定」の行にカーソルが残る。
    d.tap(X);
    assert_eq!(d.m.state, State::Open);
    assert!(
        d.text()
            .iter()
            .any(|l| l.starts_with("> ") && l.contains(T_GROUP_SETTINGS.ja))
    );
    // 入口のメニューでキャンセルを押すと閉じる。
    d.tap(X);
    assert!(!d.m.is_active());
    // 「もどる」も同じく1つ上へ。
    let mut d = name_driver("Alice");
    d.cursor_to(Item::Format);
    d.cursor_to(Item::Back);
    d.tap(Z);
    assert_eq!((d.m.state, d.m.is_active()), (State::Open, true));
    assert!(
        d.text()
            .iter()
            .any(|l| l.starts_with("> ") && l.contains(T_GROUP_SETTINGS.ja))
    );
    // 設定の画面を開いたまま入口のメニューをもう一度開くと入口のメニューから始まる。
    let mut d = name_driver("Alice");
    d.cursor_to(Item::Format);
    d.m.open(0);
    assert_eq!(d.m.state, State::Open);
}

#[test]
fn the_settings_screen_opens_while_waiting_and_changes_the_shape() {
    for st in [
        CodeState::Offered,
        CodeState::RoomWaiting,
        CodeState::Linking,
    ] {
        let mut d = name_driver("Alice");
        d.note.state = st;
        d.cursor_to(Item::Settings);
        d.tap(Z);
        assert_eq!(d.m.state, State::Settings, "{st:?}");
        let t = d.text().join("\n");
        assert!(
            !t.contains(T_NAME.ja) && t.contains(T_FORMAT.ja),
            "{st:?}: {t}"
        );
        d.cursor_to(Item::Format);
        d.tap(RIGHT);
        assert_eq!(
            d.cmds,
            vec![Cmd::Shape(
                Pick::Delay,
                crate::delay_pick::DelayChoice::Fixed(1)
            )],
            "{st:?}"
        );
    }
}

#[test]
fn leaving_the_name_input_returns_to_the_settings_screen() {
    let mut d = open_name_input("Alice");
    d.tick_text(ESC, "");
    d.idle(3);
    assert_eq!(d.m.state, State::Settings);
    let mut d = open_name_input("Alice");
    d.tick_text(0, "x");
    d.tick_text(0, ENTER);
    d.idle(3);
    assert_eq!(d.m.state, State::Settings);
    // ルーム名の入力は入口のメニューへ戻る。
    let mut d = Driver::open_room_input();
    d.tick_text(ESC, "");
    d.idle(3);
    assert_eq!(d.m.state, State::Open);
}

/// 値が始まる位置（画素）。「◀」のある行は◀の手前まで、名前の行は`value`の手前までの幅。
fn value_x(spec: &AtlasSpec, row: &str, value: &str) -> Option<u32> {
    let at = row.find('◀').or_else(|| row.find(value))?;
    Some(crate::ui_layout::text_width(spec, &row[..at]))
}

#[test]
fn values_start_at_the_same_x_within_a_heading() {
    let plain = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    let game = game_font_spec("");
    let mut measured = 0;
    for lang in Lang::ALL {
        let mut d = full_menu_driver();
        d.m.lang = lang;
        d.cursor_to(Item::Name);
        let t = d.text();
        let from = t
            .iter()
            .position(|l| l == T_GROUP_SETTINGS.get(lang))
            .unwrap();
        let rows: Vec<&String> = t[from + 1..].iter().take_while(|l| !l.is_empty()).collect();
        assert_eq!(rows.len(), 5, "{lang:?}: {t:?}");
        for spec in [&plain, &game] {
            let xs: Vec<u32> = rows
                .iter()
                .map(|r| value_x(spec, r, "Alice").unwrap())
                .collect();
            measured += xs.len();
            assert!(
                xs.iter().all(|&x| x == xs[0]),
                "{lang:?}: 値の始まりが揃わない {xs:?} {rows:?}"
            );
        }
    }
    assert_eq!(measured, 20);
}

#[test]
fn items_without_a_heading_are_set_apart_by_one_blank_row_only_when_something_is_above() {
    let blank_before = |d: &Driver, item: &str| {
        let t = d.text();
        let at = t
            .iter()
            .position(|l| l.trim_start_matches(['>', ' ']).starts_with(item))
            .unwrap();
        (at > 0).then(|| t[at - 1].is_empty())
    };
    let d = full_menu_driver();
    assert_eq!(blank_before(&d, T_GROUP_SETTINGS.ja), Some(true));
    assert_eq!(
        blank_before(&d, T_BACK.ja),
        Some(false),
        "設定ともどるの間には空行を置かない"
    );
    let mut d = full_menu_driver();
    d.note.state = CodeState::RoomWaiting;
    assert_eq!(blank_before(&d, T_GROUP_SETTINGS.ja), Some(true));
    assert_eq!(
        blank_before(&d, T_CANCEL.ja),
        Some(false),
        "設定とやめるの間には空行を置かない"
    );
    assert_eq!(
        blank_before(&d, T_BACK.ja),
        Some(false),
        "やめるともどるの間には空行を置かない"
    );
    let mut d = full_menu_driver();
    d.conn = connected();
    assert_eq!(blank_before(&d, T_BACK.ja), None, "もどるだけの形");
    let mut d = full_menu_driver();
    d.note = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
    assert_eq!(blank_before(&d, T_SPECTATE_CANCEL.ja), None);
    let mut d = full_menu_driver();
    d.note = spectate_note(CodeState::SpectateIdle, Event::None);
    assert_eq!(blank_before(&d, T_BACK.ja), Some(true));
}

#[test]
fn the_menu_opens_on_random_match_right_under_the_play_heading() {
    let mut d = full_menu_driver();
    let t = d.text();
    assert_eq!(t[0], T_GROUP_PLAY.ja, "先頭は対戦の見出し");
    assert_eq!(t[1], format!("> {}", T_RANDOM.ja), "開いたときのカーソル");
    let r = d.rows();
    assert_eq!(r.styles[0], RowStyle::Title);
    assert_eq!(r.styles[1], RowStyle::Selected);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::Random], "ランダムマッチを決めた指示");
    assert!(!d.m.wants_text(), "ランダムマッチはルーム名を打たない");
    assert!(d.m.is_active());
    d.tap(DOWN);
    d.tap(DOWN);
    let t = d.text();
    assert!(t[3].starts_with(&format!("> {}", T_ROOM_NAME.ja)), "{t:?}");
    d.tap(Z);
    assert!(d.m.wants_text());
    assert_eq!(d.m.edit_for, EditFor::RoomSet);
    let mut d = Driver::new();
    assert_eq!(
        d.text()[1],
        format!("> {}", T_CREATE.ja),
        "ルームサーバー無し"
    );
    d.m.open(0);
    d.tap(UP);
    assert_eq!(d.m.cursor, d.m.items(d.conn, d.note.state).1 - 1);
}

/// 待機中の印が付いた項目の行。先頭のカーソルと時計も含めて行の文を丸ごと返す。
fn rows_with_waiting_mark(d: &Driver, lang: Lang) -> Vec<String> {
    d.text()
        .into_iter()
        .filter(|l| {
            (l.starts_with("> ") || l.starts_with("  ")) && l.contains(T_WAITING_MARK.get(lang))
        })
        .collect()
}

#[test]
fn the_waiting_mark_sits_on_the_row_that_started_the_wait_with_the_corner_clock() {
    // (状態, `random`, 印の付く行)。印の時計は待った時間（552秒 = 9:12）で、左上の行と同じ値。
    for (state, random, row) in [
        (CodeState::RoomJoining, true, T_RANDOM),
        (CodeState::RoomWaiting, true, T_RANDOM),
        (CodeState::RoomLinking, true, T_RANDOM),
        (CodeState::RoomJoining, false, T_ROOM),
        (CodeState::RoomWaiting, false, T_ROOM),
        (CodeState::RoomLinking, false, T_ROOM),
        (CodeState::Offered, false, T_CREATE),
        (CodeState::Linking, false, T_CREATE),
        (CodeState::Replied, false, T_PASTE),
    ] {
        for lang in Lang::ALL {
            let mut d = full_menu_driver();
            d.m = d.m.with_lang(lang);
            d.note = room_note(state, Event::None);
            d.note.random = random;
            let got: Vec<String> = rows_with_waiting_mark(&d, lang)
                .iter()
                .map(|l| l.trim_start_matches(['>', ' ']).to_string())
                .collect();
            let want = format!("{}{}9:12", row.get(lang), T_WAITING_MARK.get(lang));
            assert_eq!(got, [want], "{state:?} {random} {lang:?}");
        }
    }
    // 待っていない・観戦の待ち・接続した後は、どの行にも付かない。
    for state in [
        CodeState::Idle,
        CodeState::SpectateJoining,
        CodeState::SpectateWaiting,
        CodeState::SpectateLinking,
        CodeState::SpectateIdle,
    ] {
        let mut d = full_menu_driver();
        d.note = room_note(state, Event::None);
        assert_eq!(rows_with_waiting_mark(&d, Lang::Ja), Vec::<String>::new());
    }
    let mut d = full_menu_driver();
    d.note = room_note(CodeState::RoomWaiting, Event::None);
    d.conn = connected();
    assert_eq!(rows_with_waiting_mark(&d, Lang::Ja), Vec::<String>::new());
    // 日本語の見本。
    let mut d = full_menu_driver();
    d.note = room_note(CodeState::Offered, Event::None);
    assert!(
        d.text()
            .contains(&"  対戦コード作成  待機中 9:12".to_string()),
        "{:?}",
        d.text()
    );
}

#[test]
fn waiting_hides_the_watch_rows_and_the_paste_row_turns_into_the_reply_row_while_offered() {
    for state in [
        CodeState::RoomWaiting,
        CodeState::Offered,
        CodeState::Linking,
    ] {
        let mut d = full_menu_driver();
        d.note = room_note(state, Event::None);
        let t = d.text();
        assert!(
            !t.contains(&T_GROUP_WATCH.ja.to_string()),
            "{state:?}: {t:?}"
        );
        assert_eq!(
            t.iter()
                .filter(|l| l.starts_with("  ") && l.trim_start().starts_with(T_ROOM.ja))
                .count(),
            1,
            "{state:?}: 観戦のルームマッチが待ちの間に出た: {t:?}"
        );
    }
    for (state, reply) in [
        (CodeState::Idle, false),
        (CodeState::Offered, true),
        (CodeState::Linking, true),
        (CodeState::Replied, false),
    ] {
        let mut d = full_menu_driver();
        d.note = room_note(state, Event::None);
        let t = d.text();
        assert_eq!(
            t.contains(&format!("  {}", T_PASTE_REPLY.ja)),
            reply,
            "{state:?}: {t:?}"
        );
        assert_eq!(
            t.iter().any(|l| l.trim_start().starts_with(T_PASTE.ja)),
            !reply,
            "{state:?}: {t:?}"
        );
    }
}

#[test]
fn a_closed_menu_opens_on_random_match_again_after_the_cursor_moved() {
    let mut d = full_menu_driver();
    d.cursor_to(Item::Lang);
    d.tap(ESC);
    assert!(
        d.m.is_active(),
        "設定の画面のキャンセルは入口のメニューへ戻る"
    );
    d.tap(ESC);
    d.idle(3);
    assert!(!d.m.is_active());
    d.m.open(0);
    let t = d.text();
    assert_eq!(t[1], format!("> {}", T_RANDOM.ja), "{t:?}");
}

/// 開いた直後のカーソルが指す項目。
fn landing(d: &Driver) -> Item {
    let (v, n) = d.m.items(d.conn, d.note.state);
    v[d.m.settled_cursor(&(v, n))]
}

#[test]
fn a_reopened_menu_puts_the_cursor_on_the_link_item_decided_last() {
    for item in [
        Item::Random,
        Item::Room,
        Item::SpectateRandom,
        Item::Spectate,
        Item::Create,
        Item::Paste,
        Item::SpectateCode,
        Item::LanHost,
        Item::LanClient,
        Item::LanWatch,
    ] {
        let mut d = full_menu_driver();
        d.cursor_to(item);
        d.tap(Z);
        // 接続が終わってメニューへ戻るときと同じ閉じ方。
        d.m.reset();
        d.m.open(0);
        assert_eq!(landing(&d), item);
    }
}

#[test]
fn deciding_an_item_that_starts_no_link_does_not_move_where_the_menu_opens() {
    for item in [Item::RoomName, Item::Settings, Item::Back] {
        let mut d = full_menu_driver();
        d.cursor_to(item);
        d.tap(Z);
        d.m.reset();
        d.m.open(0);
        assert_eq!(landing(&d), Item::Random, "{item:?}");
        // 接続の項目を決定した後もほかの項目の決定では変わらない。
        d.cursor_to(Item::Room);
        d.tap(Z);
        d.m.reset();
        d.m.open(0);
        d.cursor_to(item);
        d.tap(Z);
        d.m.reset();
        d.m.open(0);
        assert_eq!(landing(&d), Item::Room, "{item:?}");
    }
}

#[test]
fn a_reopened_menu_opens_on_the_top_when_the_item_decided_last_is_not_listed() {
    let mut d = full_menu_driver();
    d.cursor_to(Item::SpectateRandom);
    d.tap(Z);
    d.m.reset();
    // 待機中は観戦の項目が並ばない。
    d.note.state = CodeState::Offered;
    d.m.open(0);
    assert_eq!(landing(&d), Item::Random);
    let mut d = full_menu_driver();
    d.cursor_to(Item::Room);
    d.tap(Z);
    d.m.reset();
    d.m.open(0);
    d.cursor_to(Item::Settings);
    d.tap(Z);
    assert_eq!(landing(&d), Item::Name, "設定の画面は先頭から");
}

#[test]
fn the_cursor_stays_on_the_same_item_when_the_room_name_row_comes_and_goes() {
    // 待っている間も出る項目では、ルーム名・観戦・名前・サイドの行が出入りしてもカーソルは同じ項目に残る。
    for start in [
        Item::Random,
        Item::Room,
        Item::Create,
        Item::Paste,
        Item::Format,
        Item::Delay,
        Item::Lang,
        Item::Back,
    ] {
        let mut d = full_menu_driver();
        d.cursor_to(start);
        let at = |d: &Driver| {
            let (v, n) = d.m.items(d.conn, d.note.state);
            v[d.m.settled_cursor(&(v, n))]
        };
        assert_eq!(at(&d), start);
        d.note.state = CodeState::Offered;
        d.tap(0);
        assert_eq!(at(&d), start, "{start:?}: 行が消えても同じ項目");
        d.note.state = CodeState::Idle;
        d.tap(0);
        assert_eq!(at(&d), start, "{start:?}: 行が戻っても同じ項目");
    }
}

#[test]
fn random_match_items_are_shown_with_the_room_server_only_and_chosen_while_waiting() {
    for st in [
        CodeState::RoomJoining,
        CodeState::RoomWaiting,
        CodeState::RoomLinking,
    ] {
        let mut d = full_menu_driver();
        d.note.state = st;
        d.note.random = true;
        let t = d.text();
        assert!(t.iter().any(|l| l.contains(T_RANDOM.ja)), "{st:?}: {t:?}");
        d.cursor_to(Item::Random);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::Random], "{st:?}");
    }
    let mut m = Menu::new(ini());
    m.open(0);
    let t = texts_of(&m, &quiet());
    assert!(!t.iter().any(|l| l.contains(T_RANDOM.ja)), "{t:?}");
    let mut d = Driver::new();
    d.tap(Z);
    assert_eq!(
        d.cmds,
        vec![Cmd::Create],
        "ルームサーバー無しの先頭はコード作成"
    );
}

#[test]
fn the_random_waiting_lines_never_show_a_room_name_and_name_the_random_match() {
    for lang in Lang::ALL {
        let mut note = room_note(CodeState::RoomWaiting, Event::RoomWaiting);
        note.random = true;
        note.room = [0; ROOM_UNITS];
        note.since = 1_000_000 - 83;
        let mut out = [LineBuf::new(); 2];
        let mut st = [RowStyle::Normal; 2];
        let n = corner_lines(
            Conn::Waiting,
            &note,
            1_000_000,
            None,
            lang,
            &mut out,
            &mut st,
        );
        assert_eq!(n, 1);
        assert_eq!(
            out[0].as_str(),
            format!("{} 1:23", T_RANDOM_WAITING.get(lang))
        );
        assert!(corner_is_band(Conn::Waiting, &note, None));
        let mut rows = MenuRows::new();
        let mut m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
        m.lang = lang;
        m.open(0);
        m.render(Conn::Waiting, &note, 1_000_000, &mut rows);
        let t: Vec<&str> = rows.lines[..rows.len].iter().map(LineBuf::as_str).collect();
        assert!(
            t.contains(&format!("{} 1:23", T_RANDOM_WAITING.get(lang)).as_str()),
            "{t:?}"
        );
        assert!(t.contains(&T_NEXT_RANDOM_WAITING.get(lang)), "{t:?}");
        assert!(!t.contains(&T_NEXT_ROOM_WAITING.get(lang)), "{t:?}");
        // 同じ状態で`random`だけをfalseにするとルームの待機としてルーム名の行になる。
        note.random = false;
        note.room = sanitize_room("abc", |_| true);
        let room_line = corner_text(&note, lang);
        assert!(room_line.contains("abc"), "{room_line}");
        assert!(!room_line.contains(T_RANDOM_WAITING.get(lang)));
    }
}

fn corner_text(note: &Note, lang: Lang) -> String {
    let mut out = [LineBuf::new(); 2];
    let mut st = [RowStyle::Normal; 2];
    corner_lines(
        Conn::Waiting,
        note,
        1_000_000,
        None,
        lang,
        &mut out,
        &mut st,
    );
    out[0].as_str().to_string()
}

#[test]
fn random_failures_say_to_choose_random_match_again_and_never_the_room_words() {
    for lang in Lang::ALL {
        for ev in [
            Event::RoomBusy,
            Event::RoomInUse,
            Event::RoomRefused,
            Event::RoomExpired,
            Event::RoomPeerLeft,
            Event::RoomBadCode,
        ] {
            let mut n = room_note(CodeState::Idle, ev);
            n.retry_secs = 45;
            n.random = false;
            let plain = event_strings(lang, &n);
            n.random = true;
            let random = event_strings(lang, &n);
            assert_eq!(plain.len(), 2, "{ev:?}");
            assert_eq!(random.len(), 2, "{ev:?}");
            assert_eq!(plain[0], random[0], "{ev:?}: 1 行目は同じ");
            assert_ne!(plain[1], random[1], "{ev:?}: 次にすることが替わる");
            assert!(random[1].contains(T_RANDOM.get(lang)), "{ev:?}: {random:?}");
            assert!(
                !random[1].contains("「ルームマッチ」"),
                "{ev:?}: {random:?}"
            );
            if ev == Event::RoomBusy {
                assert!(random[1].contains("45"), "{random:?}");
            }
        }
        let mut n = room_note(CodeState::RoomLinking, Event::RoomPeer);
        n.name = sanitize_name(b"Bob", |_| true);
        n.random = true;
        let peer = event_strings(lang, &n);
        assert!(
            peer[0].contains("Bob") && peer[0].contains("Bob"),
            "{peer:?}"
        );
        assert!(!peer[0].contains(T_ROOM_PEER_CLOSE.get(lang)), "{peer:?}");
        let want = match lang {
            Lang::Ja => "相手が見つかりました「Bob」",
            Lang::En => "Opponent found: \"Bob\"",
        };
        assert_eq!(peer[0], want);
        assert_eq!(corner_text(&n, lang), T_RANDOM_LINKING.get(lang));
        n.random = false;
        assert_eq!(corner_text(&n, lang), T_ROOM_LINKING.get(lang));
    }
}

#[test]
fn the_random_flag_round_trips_through_the_note_box_and_is_off_by_default() {
    assert!(!Note::default().random);
    let mut n = Note {
        random: true,
        event: Event::RoomWaiting,
        state: CodeState::RoomWaiting,
        peer_ver: 200,
        ..Note::default()
    };
    assert_eq!(Note::from_words(&n.to_words()), n);
    n.random = false;
    assert!(!Note::from_words(&n.to_words()).random);
}
