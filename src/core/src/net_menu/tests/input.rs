//! ルーム名とプレイヤー名の入力の検査。

use super::status::MENU_LIMIT;
use super::*;

#[test]
fn room_input_starts_from_the_initial_value_and_decides_with_enter() {
    let mut d = Driver::open_room_input();
    let t = d.text();
    assert_eq!(t[0], T_ROOM.ja, "{t:?}");
    assert_eq!(d.input_line(), "ルーム名: |", "{t:?}");
    assert_eq!(t.last().unwrap(), T_ROOM_INPUT_KEYS.ja);
    d.tick_text(0, "2");
    d.tick_text(0, "ＡＢ-.あ/;`");
    assert_eq!(d.input_line(), "ルーム名: 2AB-.|");
    d.tick_text(0, "\u{8}\u{8}\u{8}\u{8}");
    assert_eq!(d.input_line(), "ルーム名: 2|");
    let out = d.tick_text(0, &format!("x{ENTER}"));
    let want = RoomBuf::from_name("2x").unwrap();
    assert_eq!(out.cmd, Some(Cmd::Room(want)));
    assert!(out.hold_game, "決めた tick にゲームへ入力を返した");
    assert!(!d.m.wants_text(), "決めても入力が閉じない");
    assert!(d.m.is_active());
    d.idle(3);
    d.cursor_to(Item::RoomName);
    d.tap(Z);
    assert!(d.m.wants_text());
    assert_eq!(d.text()[0], T_ROOM_NAME.ja);
    assert_eq!(d.input_line(), "ルーム名: 2x|");
    let mut d = Driver::open_room_set_input("last-room");
    let t = d.text();
    assert_eq!(t[0], T_ROOM_NAME.ja, "{t:?}");
    assert_eq!(d.input_line(), "ルーム名: last-room|", "{t:?}");
    assert_eq!(t.last().unwrap(), T_ROOM_INPUT_KEYS.ja);
    d.tick_text(0, "ＡＢ-.あ/");
    assert_eq!(d.input_line(), "ルーム名: last-roomAB-.|");
}

#[test]
fn room_input_ignores_z_and_x_as_keys_and_esc_leaves_it() {
    let mut d = Driver::open_room_input();
    for w in [Z, X, UP, DOWN, LEFT, RIGHT, Z | X] {
        d.tick_text(w, "");
        d.tick_text(0, "");
    }
    d.tick_text(Z, "zZ");
    d.tick_text(X, "xX");
    assert!(d.m.wants_text(), "Z・X・方向で入力が閉じた");
    assert_eq!(d.input_line(), "ルーム名: zZxX|");
    assert_eq!(d.cmds, vec![], "指示が出た");
    let out = d.tick_text(ESC, "");
    assert!(out.hold_game && out.cmd.is_none());
    assert!(!d.m.wants_text() && d.m.is_active());
    d.tick_text(ESC, "");
    d.tick_text(ESC, "");
    assert!(d.m.is_active(), "Esc の押しっぱなしでメニューごと閉じた");
    d.idle(2);
    d.tap(Z);
    assert!(d.m.wants_text());
    assert_eq!(d.input_line(), "ルーム名: |", "やめた入力の文字が残った");
    d.tap(ESC);
    assert!(!d.m.wants_text() && d.m.is_active());
    d.idle(2);
    d.tap(ESC);
    assert!(!d.m.is_active(), "一覧の Esc がメニューを閉じない");
}

#[test]
fn room_input_refuses_empty_enter_and_skips_the_opening_enter() {
    const ENTER_WORD: u16 = 0x1000;
    let has_empty_line = |d: &Driver| d.text().iter().any(|l| l.contains(T_ROOM_INPUT_EMPTY.ja));
    let mut d = Driver::new();
    d.m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
    d.m.open(0);
    d.cursor_to(Item::Room);
    d.tick_text(ENTER_WORD, "");
    assert!(d.m.wants_text(), "入力が開かない");
    for _ in 0..30 {
        let out = d.tick_text(ENTER_WORD, "\r\r\r");
        assert_eq!(out.cmd, None, "押している間に決まった");
    }
    assert!(d.m.wants_text());
    assert!(!has_empty_line(&d), "押している間の Enter に断りを出した");
    assert_eq!(d.input_line(), "ルーム名: |");
    let out = d.tick_text(0, ENTER);
    assert_eq!(out.cmd, None, "離した tick の文字で決まった");
    assert!(!has_empty_line(&d), "離した tick の Enter に断りを出した");
    d.tick_text(0, "kept");
    let out = d.tick_text(0, ENTER);
    assert_eq!(
        out.cmd,
        Some(Cmd::Room(RoomBuf::from_name("kept").unwrap()))
    );
    d.idle(3);
    d.cursor_to(Item::RoomName);
    d.tap(Z);
    assert_eq!(d.input_line(), "ルーム名: kept|");
    d.tick_text(0, "\u{8}\u{8}\u{8}\u{8}\u{8}");
    assert_eq!(d.input_line(), "ルーム名: |");
    let out = d.tick_text(0, ENTER);
    assert_eq!(out.cmd, None, "空の名で決まった");
    assert!(d.m.wants_text(), "断った後は入力に留まる");
    let t = d.text();
    assert!(t.iter().any(|l| l == T_ROOM_INPUT_EMPTY.ja), "{t:?}");
    d.tick_text(0, "a");
    let t = d.text();
    assert!(!t.iter().any(|l| l == T_ROOM_INPUT_EMPTY.ja), "{t:?}");
    assert_eq!(d.input_line(), "ルーム名: a|");
    d.tick_text(ESC, "");
    d.idle(3);
    d.tick_text(ENTER_WORD, "");
    assert!(d.m.wants_text(), "開き直せない");
    let out = d.tick_text(ENTER_WORD, ENTER);
    assert_eq!(out.cmd, None, "前の入力の「離した」を持ち越した");
    assert!(d.m.wants_text());
}

#[test]
fn room_input_says_why_a_character_was_dropped_and_clears_it_on_the_next_input() {
    let has = |d: &Driver, s: &str| d.text().iter().any(|l| l == s);
    let mut d = Driver::open_room_input();
    assert!(!has(&d, T_ROOM_INPUT_DROPPED.ja), "打つ前から出ている");
    for dropped in ["ｱ", "あ", "/", ";", "`"] {
        d.tick_text(0, dropped);
        assert!(has(&d, T_ROOM_INPUT_DROPPED.ja), "{dropped:?}");
        assert_eq!(d.input_line(), "ルーム名: |", "捨てた文字が名前に入った");
        d.tick_text(0, "a");
        assert!(!has(&d, T_ROOM_INPUT_DROPPED.ja), "使える文字で消えない");
        d.tick_text(0, "\u{8}");
    }
    d.tick_text(0, "ｱ");
    d.tick_text(0, "\u{8}");
    assert!(!has(&d, T_ROOM_INPUT_DROPPED.ja), "Backspace で消えない");
    d.tick_text(0, "ｱ");
    d.tick_text(0, ENTER);
    assert!(!has(&d, T_ROOM_INPUT_DROPPED.ja), "Enter で消えない");
    assert!(has(&d, T_ROOM_INPUT_EMPTY.ja));
    d.tick_text(0, "\u{1B}\t");
    assert!(!has(&d, T_ROOM_INPUT_DROPPED.ja));
    d.tick_text(0, "ｱa");
    assert!(!has(&d, T_ROOM_INPUT_DROPPED.ja));
    d.tick_text(0, "bｱ");
    assert!(has(&d, T_ROOM_INPUT_DROPPED.ja));
    assert_eq!(d.input_line(), "ルーム名: ab|");
    d.tick_text(ESC, "");
    d.idle(3);
    d.tap(Z);
    assert!(!has(&d, T_ROOM_INPUT_DROPPED.ja), "開き直しても残った");
    d.m.set_text_available(false);
    assert!(has(&d, T_ROOM_INPUT_NO_KEYS.ja));
    assert!(has(&d, T_ROOM_INPUT_NO_KEYS_NEXT.ja));
    assert!(
        T_ROOM_INPUT_NO_KEYS_NEXT.ja.contains("Esc")
            && T_ROOM_INPUT_NO_KEYS_NEXT.ja.contains("接続コード")
    );
}

#[test]
fn the_held_decide_key_types_nothing_until_it_is_released() {
    for (item, line) in [
        (Item::Room, "ルーム名: "),
        (Item::LanClient, T_LAN_ADDR_LABEL.ja),
    ] {
        let mut d = Driver::new();
        d.m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
        d.m.open(0);
        d.cursor_to(item);
        d.tick_text(Z, "");
        assert!(d.m.wants_text(), "{item:?}: 入力が開かない");
        for _ in 0..30 {
            d.tick_text(Z, "z1");
        }
        d.tick_text(0, "z1");
        assert_eq!(d.input_line(), format!("{line}|"), "{item:?}");
        d.tick_text(0, "1");
        // 打ち始めた後は決定のキーを押したままでも文字を受け取る。
        d.tick_text(Z, "2");
        assert_eq!(d.input_line(), format!("{line}12|"), "{item:?}");
    }
}

#[test]
fn a_late_enter_word_does_not_reopen_the_input() {
    let mut d = Driver::open_room_input();
    d.tick_text(0, "abc");
    let out = d.tick_text(0, ENTER);
    assert!(out.cmd.is_some());
    let want = RoomBuf::from_name("abc").unwrap();
    assert_eq!(d.cmds, vec![Cmd::Room(want)]);
    d.tick_text(0x1000, "");
    d.tick_text(0x1000, "");
    assert!(
        !d.m.wants_text(),
        "遅れて届いた Enter の語で入力が開き直った"
    );
    assert_eq!(
        d.cmds,
        vec![Cmd::Room(want)],
        "遅れて届いた Enter の語で「ルームマッチ」を決め直した"
    );
    d.tick_text(0, "");
    d.tick_text(Z, "");
    assert_eq!(
        d.cmds,
        vec![Cmd::Room(want), Cmd::Room(want)],
        "語が離れた後の決定が効かない"
    );
}

#[test]
fn room_input_closes_with_the_menu_and_holds_the_game() {
    let mut d = Driver::open_room_input();
    assert!(d.tick_text(0, "x").hold_game);
    let mut m = d.m;
    m.reset();
    assert!(!m.wants_text() && !m.is_active());
    let mut d = Driver::open_room_input();
    d.conn = Conn::Found {
        seat: Seat::P1,
        shape: None,
        ready: false,
        left_secs: 100,
    };
    let out = d.tick_text(0, "");
    assert!(out.hold_game);
    assert!(!d.m.wants_text(), "つながっても入力が残った");
    let mut d = Driver::new();
    d.m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
    d.m.open(0);
    let out = d.tick_text(0, "abc\r");
    assert_eq!((out.cmd, d.m.wants_text()), (None, false));
}

#[test]
fn room_input_rows_use_only_known_glyphs_and_fit() {
    for lang in Lang::ALL {
        room_input_rows_use_only_known_glyphs_and_fit_in(lang);
    }
}

fn room_input_rows_use_only_known_glyphs_and_fit_in(lang: Lang) {
    let spec = game_font_spec("");
    let limit = MENU_LIMIT;
    let mut widest = 0;
    let mut tallest = 0;
    for why in RoomNameWhy::ALL {
        for unavailable in [false, true] {
            let mut d = Driver::open_room_set_input(&"W".repeat(32));
            d.m.lang = lang;
            d.m.set_text_available(!unavailable);
            d.m.edit_err = Some(why);
            d.m.edit_notice = Some(EditNotice::Typed);
            let t = d.text();
            assert_eq!(t.last().unwrap(), T_ROOM_INPUT_KEYS.get(lang));
            let mut r = MenuRows::new();
            d.m.render(d.conn, &d.note, 1_000_000, &mut r);
            tallest = tallest.max(r.len);
            assert!(r.len <= MENU_ROWS);
            for l in &r.lines[..r.len] {
                for c in l.as_str().chars() {
                    assert!(spec.slot_of(c).is_some(), "文字 {c:?} が文字の表に無い");
                }
                widest = widest.max(crate::ui_layout::text_width(&spec, l.as_str()));
            }
        }
    }
    assert!(
        widest <= limit,
        "{lang:?}: いちばん広い行 {widest} 画素 > {limit}"
    );
    // 断りの行が4つ出る組み合わせを測れていることの確認。出ていなければ上の幅と高さの検査に意味がない。
    assert_eq!(tallest, 9, "見出し・空き・入力・断り 4・空き・キー");
    let mut d = Driver::new();
    d.m.lang = lang;
    for l in &d.text() {
        for key in ["Enter", "Esc", "Backspace"] {
            assert!(!l.contains(key), "一覧の行にキー名 {key}: {l}");
        }
    }
    assert!(!T_KEYS.get(lang).contains("Enter") && !T_KEYS_CONFIRM.get(lang).contains("Enter"));
}

#[test]
fn the_name_item_shows_only_while_nothing_is_pending_and_leads_the_settings_screen() {
    let mut off = Driver::new();
    off.cursor_to(Item::Format);
    assert!(
        !off.text().iter().any(|l| l.contains(T_NAME.ja)),
        "{:?}",
        off.text()
    );
    let mut d = name_driver("Alice-2");
    let t = d.text();
    assert_eq!(
        t[0..12],
        [
            T_GROUP_CODE.ja.to_string(),
            format!("> {}", T_CREATE.ja),
            format!("  {}", T_PASTE.ja),
            format!("  {}", T_SPECTATE_CODE_PASTE.ja),
            String::new(),
            T_GROUP_LAN.ja.to_string(),
            format!("  {}", T_LAN_HOST.ja),
            format!("  {}", T_LAN_CLIENT.ja),
            format!("  {}", T_LAN_WATCH.ja),
            String::new(),
            format!("  {}　Alice-2", T_GROUP_SETTINGS.ja),
            format!("  {}", T_BACK.ja),
        ],
        "{t:?}"
    );
    d.cursor_to(Item::Name);
    let t = d.text();
    assert_eq!(
        t[0..7],
        [
            T_GROUP_SETTINGS.ja.to_string(),
            format!("> {}Alice-2", lab(T_NAME, Lang::Ja)),
            format!("  {}◀ rollback ▶", lab(T_FORMAT, Lang::Ja)),
            format!("  {}◀ 1F ▶", lab(T_DELAY_ROW, Lang::Ja)),
            format!("  {}◀ 日本語 ▶", lab(T_LANG, Lang::Ja)),
            String::new(),
            format!("  {}", T_BACK.ja),
        ],
        "{t:?}"
    );
    d.tap(Z);
    assert!(d.m.wants_text());
    assert_eq!(d.cmds, vec![], "入力を経ずに指示が出た");
    for st in ALL_STATES {
        if st == CodeState::Idle {
            continue;
        }
        let mut d = name_driver("Alice");
        d.m.state = State::Settings;
        d.note.state = st;
        assert!(
            !d.text().iter().any(|l| l.contains(T_NAME.ja)),
            "{st:?} で名前の項目が出た"
        );
    }
    let mut d = name_driver("Alice");
    d.m.state = State::Settings;
    d.m.set_opening(true);
    assert!(
        !d.text().iter().any(|l| l.contains(T_NAME.ja)),
        "準備中に出た"
    );
    let mut d = name_driver("Alice");
    d.m.state = State::Settings;
    d.conn = connected();
    assert!(
        !d.text().iter().any(|l| l.contains(T_NAME.ja)),
        "つながった後に出た"
    );
    let mut d = name_driver("Alice");
    d.cursor_to(Item::Format);
    d.note.state = CodeState::Offered;
    d.note.state = CodeState::Idle;
    assert!(d.text().iter().any(|l| l.contains(T_NAME.ja)));
}

#[test]
fn name_input_starts_from_the_current_name_and_decides_with_enter() {
    let mut d = open_name_input("Alice");
    let t = d.text();
    assert_eq!(t[0], T_NAME.ja, "{t:?}");
    assert_eq!(d.input_line(), "プレイヤー名: Alice|", "{t:?}");
    assert_eq!(t.last().unwrap(), T_NAME_INPUT_KEYS.ja);
    d.tick_text(0, "_ 2");
    d.tick_text(0, "ＡＢ-.あ/;`");
    assert_eq!(
        d.input_line(),
        "プレイヤー名: Alice_ 2AB-.|",
        "間の空白と . は入り、あ / ; ` は入らない"
    );
    d.tick_text(0, "\u{8}\u{8}\u{8}\u{8}");
    assert_eq!(d.input_line(), "プレイヤー名: Alice_ 2|");
    let out = d.tick_text(0, &format!("x{ENTER}"));
    let want = NameBuf::from_name("Alice_ 2x").unwrap();
    assert_eq!(out.cmd, Some(Cmd::Name(want)));
    assert!(out.hold_game);
    assert!(!d.m.wants_text(), "決めても入力が閉じない");
    assert!(d.m.is_active());
    d.idle(3);
    assert!(
        d.text()
            .iter()
            .any(|l| l == &format!("> {}Alice_ 2x", lab(T_NAME, Lang::Ja))),
        "{:?}",
        d.text()
    );
    d.tap(Z);
    assert!(d.m.wants_text());
    assert_eq!(d.input_line(), "プレイヤー名: Alice_ 2x|");
}

#[test]
fn name_input_refuses_empty_says_why_a_character_was_dropped_and_esc_keeps_the_old_name() {
    let has = |d: &Driver, s: &str| d.text().iter().any(|l| l == s);
    let mut d = open_name_input("Bob");
    for w in [Z, X, UP, DOWN, LEFT, RIGHT] {
        d.tick_text(w, "");
        d.tick_text(0, "");
    }
    assert!(d.m.wants_text());
    assert_eq!(d.cmds, vec![], "指示が出た");
    d.tick_text(0, "\u{8}\u{8}\u{8}");
    assert_eq!(d.input_line(), "プレイヤー名: |");
    let out = d.tick_text(0, ENTER);
    assert_eq!(out.cmd, None, "空の名前で決まった");
    assert!(d.m.wants_text(), "断った後は入力に留まる");
    assert!(has(&d, T_NAME_INPUT_EMPTY.ja));
    d.tick_text(0, " ");
    assert_eq!(d.input_line(), "プレイヤー名:  |", "空白は打てる");
    let out = d.tick_text(0, ENTER);
    assert_eq!(out.cmd, None, "空白だけの名前で決まった");
    assert!(has(&d, T_NAME_INPUT_EMPTY.ja));
    d.tick_text(0, "\u{8}a");
    assert!(
        !has(&d, T_NAME_INPUT_EMPTY.ja),
        "文字を打っても断りが消えない"
    );
    for dropped in ["ｱ", "あ", "/", ";", "`"] {
        d.tick_text(0, dropped);
        assert!(has(&d, T_NAME_INPUT_DROPPED.ja), "{dropped:?}");
        d.tick_text(0, "b");
        assert!(!has(&d, T_NAME_INPUT_DROPPED.ja));
        d.tick_text(0, "\u{8}");
    }
    d.tick_text(0, "\u{1B}\t");
    assert!(!has(&d, T_NAME_INPUT_DROPPED.ja));
    assert_eq!(d.input_line(), "プレイヤー名: a|");
    let out = d.tick_text(ESC, "");
    assert!(out.hold_game && out.cmd.is_none());
    assert!(!d.m.wants_text() && d.m.is_active());
    d.idle(3);
    assert!(
        d.text()
            .iter()
            .any(|l| l == &format!("> {}Bob", lab(T_NAME, Lang::Ja)))
    );
    assert_eq!(d.cmds, vec![]);
    const ENTER_WORD: u16 = 0x1000;
    d.tick_text(ENTER_WORD, "");
    assert!(d.m.wants_text());
    let out = d.tick_text(ENTER_WORD, "\r\r");
    assert_eq!(out.cmd, None, "押している間に決まった");
    d.m.set_text_available(false);
    assert!(has(&d, T_ROOM_INPUT_NO_KEYS.ja));
    assert!(has(&d, T_NAME_INPUT_NO_KEYS_NEXT.ja));
}

#[test]
fn a_name_with_unusable_characters_is_shown_with_question_marks_and_edited_from_empty() {
    let mut d = open_name_input("テスト");
    assert_eq!(d.input_line(), "プレイヤー名: |", "{:?}", d.text());
    d.tick_text(0, "Neo");
    let out = d.tick_text(0, ENTER);
    assert_eq!(out.cmd, Some(Cmd::Name(NameBuf::from_name("Neo").unwrap())));
    let mut d = name_driver("テスト");
    assert!(
        d.text()
            .iter()
            .any(|l| l == &format!("  {}　???", T_GROUP_SETTINGS.ja)),
        "{:?}",
        d.text()
    );
    d.cursor_to(Item::Format);
    assert!(
        d.text()
            .iter()
            .any(|l| l == &format!("  {}???", lab(T_NAME, Lang::Ja))),
        "{:?}",
        d.text()
    );
}

#[test]
fn name_input_rows_use_only_known_glyphs_and_fit() {
    for lang in Lang::ALL {
        name_input_rows_use_only_known_glyphs_and_fit_in(lang);
    }
}

fn name_input_rows_use_only_known_glyphs_and_fit_in(lang: Lang) {
    let spec = game_font_spec("");
    let limit = MENU_LIMIT;
    let mut widest = 0;
    let mut tallest = 0;
    for unavailable in [false, true] {
        let mut d = open_name_input(&"W".repeat(32));
        d.m.lang = lang;
        d.m.set_text_available(!unavailable);
        d.m.name_err = Some(NameWhy::Empty);
        d.m.edit_notice = Some(EditNotice::Typed);
        let mut r = MenuRows::new();
        d.m.render(d.conn, &d.note, 1_000_000, &mut r);
        tallest = tallest.max(r.len);
        assert!(r.len <= MENU_ROWS);
        assert_eq!(r.lines[r.len - 1].as_str(), T_NAME_INPUT_KEYS.get(lang));
        for l in &r.lines[..r.len] {
            for c in l.as_str().chars() {
                assert!(spec.slot_of(c).is_some(), "文字 {c:?} が文字の表に無い");
            }
            widest = widest.max(crate::ui_layout::text_width(&spec, l.as_str()));
        }
    }
    assert!(widest <= limit, "いちばん広い行 {widest} 画素 > {limit}");
    assert_eq!(tallest, 9, "見出し・空き・入力・断り 4・空き・キー");
    let mut d = name_driver(&"W".repeat(32));
    d.m.lang = lang;
    for screen in 0..2 {
        if screen == 1 {
            d.cursor_to(Item::Name);
        }
        let rows = d.text();
        assert!(rows.iter().any(|l| l.contains(&"W".repeat(32))), "{rows:?}");
        for l in rows {
            assert!(crate::ui_layout::text_width(&spec, &l) <= limit, "{l}");
            for key in ["Enter", "Esc", "Backspace"] {
                assert!(!l.contains(key), "一覧の行にキー名 {key}: {l}");
            }
        }
    }
}
