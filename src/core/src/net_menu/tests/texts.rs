//! 固定の文の表の検査（文字の表・両言語・文の並び）。

use super::*;

#[test]
fn split_ask_lines_name_the_seat_and_the_key_with_the_count_in_both_languages_and_draw_in_the_glyph_table()
 {
    use crate::split_kb::Prompt;
    let glyphs = ui_glyphs();
    let names = ["Z", "X", "Shift", "↑", "↓", "←", "→"];
    for lang in [Lang::Ja, Lang::En] {
        let mut all = Vec::new();
        for (i, name) in names.iter().enumerate() {
            let i = i as u8;
            let (n1, p1) = split_ask_lines(Prompt::P1(i), lang);
            let (n2, p2) = split_ask_lines(Prompt::P2(i), lang);
            assert_eq!((n1, n2), (2, 2), "聞く間は 2 行");
            assert!(
                p1[0].0.contains("1P") && !p1[0].0.contains("2P"),
                "{lang:?}"
            );
            assert!(
                p2[0].0.contains("2P") && !p2[0].0.contains("1P"),
                "{lang:?}"
            );
            for line in [p1[0].0, p2[0].0] {
                assert!(line.contains(name), "{lang:?}: {line}");
                assert!(
                    line.contains(&format!("({}/7)", i + 1))
                        || line.contains(&format!("（{}/7）", i + 1)),
                    "{lang:?}: {line}"
                );
            }
            assert_eq!(p1[1], p2[1], "2 行目は 1P・2P で同じ");
            assert!(p1[1].0.contains("Esc"));
            all.push(p1[0].0);
            all.push(p2[0].0);
        }
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 14, "{lang:?}: 全部の段の文が違う");
        let (nr, rel) = split_ask_lines(Prompt::Release, lang);
        assert_eq!(nr, 1, "離す案内は 1 行");
        assert!(!all.contains(&rel[0].0));
        all.push(rel[0].0);
        all.push(split_ask_lines(Prompt::P1(0), lang).1[1].0);
        for text in all {
            assert!(
                text.chars().all(|c| glyphs.contains(&c)),
                "文字の表に無い文字: {text}"
            );
        }
    }
    assert_eq!(
        split_ask_lines(Prompt::P1(0), Lang::Ja).1[0].0,
        "1PのキーボードでZを押してください。（1/7）"
    );
    assert_eq!(
        split_ask_lines(Prompt::P2(6), Lang::Ja).1[0].0,
        "2Pのキーボードで→を押してください。（7/7）"
    );
    assert_eq!(
        split_ask_lines(Prompt::P1(2), Lang::En).1[0].0,
        "Press Shift on the 1P keyboard. (3/7)"
    );
    assert_eq!(
        split_ask_lines(Prompt::P1(0), Lang::Ja).1[1].0,
        "パッドのボタンかEscでキーボードを分けずに遊ぶ"
    );
    assert_eq!(
        split_ask_lines(Prompt::Release, Lang::Ja).1[0].0,
        "キーを離してください。"
    );
    // 範囲外の添字でも例外を出さない。
    assert_eq!(split_ask_lines(Prompt::P1(9), Lang::Ja).1[0].0, "");
}

#[test]
fn every_drawn_character_is_in_the_glyph_table() {
    for lang in Lang::ALL {
        every_drawn_character_is_in_the_glyph_table_in(lang);
    }
}

fn every_drawn_character_is_in_the_glyph_table_in(lang: Lang) {
    let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    let known = |c: char| spec.slot_of(c).is_some();
    for tx in TEXTS {
        for t in [tx.ja, tx.en] {
            for c in t.chars() {
                assert!(known(c), "TEXTS の文字 {c:?} が文字の表に無い（{t}）");
            }
        }
    }
    for t in [
        T_HUD_DELAY.get(lang),
        T_HUD_PING.get(lang),
        T_HUD_MS.get(lang),
        T_HUD_REWIND.get(lang),
        T_HUD_RECOMMEND_OPEN.get(lang),
        T_HUD_RECOMMEND_CLOSE.get(lang),
        T_HUD_AUTO_MARK.get(lang),
        T_HUD_FORMAT_SEP.get(lang),
        T_FORMAT.get(lang),
        T_DELAY_ROW.get(lang),
        T_FORMAT_ROLLBACK.get(lang),
        T_FORMAT_DELAY.get(lang),
        T_DELAY_AUTO.get(lang),
        T_HUD_WATCH_PING.get(lang),
        T_HUD_WATCH_DELAY.get(lang),
        T_HUD_WATCH_ROLLBACK.get(lang),
        T_HUD_WATCH.get(lang),
        T_HUD_WATCH_FF.get(lang),
    ] {
        for c in t.chars() {
            assert!(known(c), "文字 {c:?}（{t}）");
        }
    }
    for (rtt, rewind) in [(Some(999), Some(255)), (None, None)] {
        let mut l = LineBuf::new();
        hud_line(
            &mut l,
            lang,
            &HudView {
                latency: Some(9),
                rtt_ms: rtt,
                recommend: rtt.map(|_| 9),
                rewind,
                ..HudView::default()
            },
        );
        for c in l.as_str().chars() {
            assert!(known(c), "試合中の行の文字 {c:?}（{}）", l.as_str());
        }
    }
    let conns = [
        Conn::Waiting,
        Conn::Ended,
        Conn::Finished,
        Conn::Connected {
            seat: Seat::P1,
            host: true,
            shape: Some((Mode::Rollback, 2)),
            watch_off: false,
        },
        Conn::Connected {
            seat: Seat::P2,
            host: false,
            shape: Some((Mode::Delay, 9)),
            watch_off: false,
        },
        Conn::Connected {
            host: true,
            seat: Seat::P2,
            shape: None,
            watch_off: false,
        },
        Conn::Found {
            seat: Seat::P1,
            shape: Some((Mode::Rollback, 1)),
            ready: false,
            left_secs: 599,
        },
        Conn::Found {
            seat: Seat::P2,
            shape: None,
            ready: true,
            left_secs: 0,
        },
        Conn::Unmatched(NoMatch::TimedOut),
        Conn::Unmatched(NoMatch::PeerHasNoGate),
        Conn::Unmatched(NoMatch::PeerLeft),
        Conn::OtherVersion { theirs: 255 },
        Conn::OtherBuild { theirs: 0 },
        Conn::OtherBuild { theirs: 20_261_008 },
        Conn::Desynced,
    ];
    let mut checked = 0usize;
    for (k, ev) in EVENTS.into_iter().enumerate() {
        for st in [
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
        ] {
            for conn in conns {
                for (shape, room) in [
                    (
                        Shape {
                            mode: Mode::Rollback,
                            delay: 1,
                        },
                        RoomItem::On(RoomBuf::from_name("Abc-_09").unwrap()),
                    ),
                    (
                        Shape {
                            mode: Mode::Delay,
                            delay: 0,
                        },
                        RoomItem::Off,
                    ),
                ] {
                    let mut note = made_note();
                    note.event = ev;
                    note.state = st;
                    note.paste_len = 12345;
                    note.name = sanitize_name("鬱abc".as_bytes(), known);
                    note.room = sanitize_room("鬱の部屋room", known);
                    note.room_why = RoomNameWhy::ALL[k % RoomNameWhy::ALL.len()];
                    note.retry_secs = 65_535;
                    note.since = 1_000_000 - 599;
                    let mut m = Menu::new(shape).with_room(room).with_lang(lang);
                    m.open(0);
                    let mut rows = MenuRows::new();
                    m.render(conn, &note, 1_000_000, &mut rows);
                    let mut corner = [LineBuf::new(); 2];
                    let mut cs = [RowStyle::Normal; 2];
                    let nc = corner_lines(conn, &note, 1_000_000, None, lang, &mut corner, &mut cs);
                    for l in rows.lines[..rows.len].iter().chain(&corner[..nc]) {
                        for c in l.as_str().chars() {
                            assert!(
                                known(c),
                                "文字 {c:?} が文字の表に無い（{:?}, {ev:?}, {st:?}, {conn:?}）",
                                l.as_str()
                            );
                            checked += 1;
                        }
                    }
                }
            }
        }
    }
    assert!(checked > 10_000, "文字を見た数 {checked}");
    assert!(spec.slot_of('鬱').is_none());
}

#[test]
fn texts_name_buttons_not_keys_and_say_delay_not_okure() {
    for line in [T_KEYS.ja, T_KEYS_CONFIRM.ja] {
        assert!(
            line.contains("決定") && line.contains("キャンセル"),
            "{line}"
        );
        for key in [" Z ", " X ", " V ", "Z ", "X ", "Zキー", "Xキー", "Vキー"] {
            assert!(!line.contains(key), "{line} に {key:?}");
        }
    }
    for t in TEXTS.iter().map(|t| t.ja) {
        assert!(!t.contains("遅れ"), "「遅れ」は「delay」に替えた: {t}");
        assert!(!t.contains("フレーム"), "{t}");
    }
}

// ---- 言語（日本語・英語） ----

use crate::lang::is_japanese_char as is_japanese;

#[test]
fn a_new_menu_speaks_japanese_until_told_otherwise() {
    let m = Menu::new(ini());
    assert_eq!(m.lang(), Lang::Ja);
    assert_eq!(m.with_lang(Lang::En).lang(), Lang::En);
}

#[test]
fn english_menu_rows_are_english_and_japanese_rows_are_not() {
    let rows_in = |lang: Lang| {
        let mut d = full_menu_driver();
        d.m.lang = lang;
        let mut rows = d.text();
        d.cursor_to(Item::Name);
        rows.extend(d.text());
        rows
    };
    let en = rows_in(Lang::En);
    for want in [
        "Play".to_string(),
        "> Random match".to_string(),
        "  Room match".to_string(),
        "Watch".to_string(),
        "Connect code".to_string(),
        "  Create play code".to_string(),
        "  Paste play code".to_string(),
        "  Paste watch code".to_string(),
        "LAN".to_string(),
        "  Host".to_string(),
        "  Client".to_string(),
        "  Watch".to_string(),
        "  Settings  Alice".to_string(),
        "Settings".to_string(),
        format!("> {}Alice", lab(T_NAME, Lang::En)),
        "  Room name  (not set)".to_string(),
        format!("  {}◀ 1P ▶", lab(T_SEAT, Lang::En)),
        format!("  {}◀ rollback ▶", lab(T_FORMAT, Lang::En)),
        format!("  {}◀ 1F ▶", lab(T_DELAY_ROW, Lang::En)),
        format!("  {}◀ English ▶", lab(T_LANG, Lang::En)),
        "  Back".to_string(),
        T_KEYS.en.to_string(),
    ] {
        assert!(en.contains(&want), "{want:?} が無い: {en:?}");
    }
    assert!(
        en.iter().all(|l| !l.chars().any(is_japanese)),
        "英語の一覧に日本語: {en:?}"
    );
    assert_eq!(
        en.iter().filter(|l| *l == "  Room match").count(),
        2,
        "対戦と観戦の両方にルームマッチ: {en:?}"
    );
    let ja = rows_in(Lang::Ja);
    assert!(
        ja.contains(&format!("  {}◀ 日本語 ▶", lab(T_LANG, Lang::Ja))),
        "{ja:?}"
    );
    assert!(ja.contains(&format!("> {}", T_RANDOM.ja)), "{ja:?}");
    assert!(ja.contains(&format!("  {}", T_ROOM.ja)), "{ja:?}");
    assert_ne!(en, ja);
}

#[test]
fn the_language_row_flips_the_language_and_asks_to_remember_it_once() {
    let mut d = Driver::new();
    d.cursor_to(Item::Lang);
    assert_eq!(d.m.lang(), Lang::Ja);
    d.tap(RIGHT);
    assert_eq!(d.cmds, vec![Cmd::Lang(Lang::En)], "1 回押して 1 回");
    assert_eq!(d.m.lang(), Lang::En);
    let t = d.text();
    assert!(
        t.contains(&format!("> {}◀ English ▶", lab8(T_LANG, Lang::En))),
        "{t:?}"
    );
    assert!(
        t.contains(&T_KEYS.en.to_string()),
        "その tick から英語: {t:?}"
    );
    d.tap(LEFT);
    assert_eq!(d.cmds, vec![Cmd::Lang(Lang::En), Cmd::Lang(Lang::Ja)]);
    assert_eq!(d.m.lang(), Lang::Ja);
    let t = d.text();
    assert!(
        t.contains(&format!("> {}◀ 日本語 ▶", lab8(T_LANG, Lang::Ja))),
        "{t:?}"
    );
    // 押しっぱなしでは繰り返さない（押した瞬間だけ）。
    let mut m = Menu::new(ini());
    m.open(0);
    let mut held = 0;
    for _ in 0..5 {
        held += usize::from(m.tick(&input(DOWN, quiet(), Conn::Waiting)).cmd.is_some());
    }
    assert_eq!(held, 0);
    // 他の行の ← → は言語に触らない。
    let mut d = Driver::new();
    d.cursor_to(Item::Delay);
    d.tap(RIGHT);
    assert_eq!(d.m.lang(), Lang::Ja);
    assert!(
        d.cmds.iter().all(|c| !matches!(c, Cmd::Lang(_))),
        "{:?}",
        d.cmds
    );
}

#[test]
fn every_text_has_an_english_that_is_not_a_leftover_japanese() {
    // 日本語に残る語: ゲームの項目の名前（訳さない）と言語の行の自分の名前。
    let allowed = ["妖怪", "対", "日本語"];
    let mut empty_ja = Vec::new();
    for tx in TEXTS {
        if tx.ja.is_empty() {
            empty_ja.push(tx.en);
        }
        assert!(!tx.en.is_empty(), "英語が空: {tx:?}");
        let mut rest = tx.en.to_string();
        for a in allowed {
            rest = rest.replace(a, "");
        }
        assert!(
            !rest.chars().any(is_japanese),
            "英語に日本語が残っている: {:?}",
            tx.en
        );
    }
    // 語順の違いで英語にだけ前に置く文字があるものが2つある。その2つだけは日本語が空。
    assert_eq!(
        empty_ja,
        [T_ROOM_BUSY_NEXT_OPEN.en, T_SPECTATE_GAVE_UP_OPEN.en]
    );
    let same: Vec<_> = TEXTS
        .iter()
        .filter(|t| t.ja == t.en && t.ja.chars().any(is_japanese))
        .collect();
    assert_eq!(
        same.len(),
        1,
        "同じ文字が両方にある日本語の文は言語の行の値だけ: {same:?}"
    );
}

#[test]
fn english_sentences_put_names_and_numbers_in_english_order() {
    let en = |ev: Event, f: &dyn Fn(&mut Note)| {
        let mut n = room_note(CodeState::Idle, ev);
        n.name = sanitize_name(b"Bob", |_| true);
        f(&mut n);
        event_strings(Lang::En, &n)
    };
    assert_eq!(
        en(Event::RoomPeer, &|_| {}),
        [
            "Opponent \"Bob\" joined the room.",
            "Connecting. Please wait."
        ]
    );
    assert_eq!(
        en(Event::ReplyMade, &|n| n.paste_len = 7),
        [
            "Pasted code: 7 chars",
            "Read the code from \"Bob\".",
            "Copied the reply code. Send it to your opponent."
        ]
    );
    assert_eq!(
        en(Event::PeerRead, &|n| n.paste_len = 7)[1],
        "Read the code from \"Bob\" (reply)."
    );
    assert_eq!(
        en(Event::RoomBusy, &|n| n.retry_secs = 5),
        [
            "The server is busy.",
            "Wait about 5 seconds, then choose \"Room match\" again."
        ]
    );
    assert_eq!(
        en(Event::SpectateGaveUp, &|_| {}),
        [
            "No player came to the room in 30 min.",
            "Check the room name and choose \"Room match\" under Watch again."
        ]
    );
    assert_eq!(
        en(Event::RoomNameBad, &|n| n.room_why = RoomNameWhy::Long)[0],
        format!(
            "The room name is too long (max {} chars).",
            crate::room::ROOM_NAME_MAX
        )
    );
    assert_eq!(
        en(Event::GaveUp, &|_| {})[0],
        "Stopped waiting (waited 30:00)."
    );
    assert_eq!(
        en(Event::Expired, &|n| n.paste_len = 3)[1],
        "The opponent's code has expired (30 min)."
    );
    let mut line = LineBuf::new();
    connected_line(
        &mut line,
        Lang::En,
        Seat::P1,
        true,
        Some((Mode::Rollback, 2)),
    );
    assert_eq!(
        line.as_str(),
        "Connected. You are 1P (host). (rollback, delay 2)"
    );
    connected_line(&mut line, Lang::En, Seat::P2, false, Some((Mode::Delay, 1)));
    assert_eq!(
        line.as_str(),
        "Connected. You are 2P. (delay mode, delay 1)"
    );
    found_line(&mut line, Lang::En, false, 599);
    assert_eq!(line.as_str(), "Opponent found (closes in 9:59)");
    other_build_line(&mut line, Lang::En, 404_000 << 8, 0);
    assert!(line.as_str().ends_with(", them dev)."), "{}", line.as_str());
    // 日時が同じで下位8ビットの識別だけ違うときは日時を並べない。
    other_build_line(&mut line, Lang::En, 404_000 << 8, (404_000 << 8) | 1);
    assert_eq!(line.as_str(), "Your files differ from the opponent's.");
    other_build_line(
        &mut line,
        Lang::Ja,
        (404_000 << 8) | 0x6a,
        (404_000 << 8) | 0xf5,
    );
    assert_eq!(line.as_str(), "相手とファイルの中身が違います。");
    assert_eq!(
        other_build_text((404_000 << 8) | 0x6a, (404_000 << 8) | 0xf5),
        "相手とファイルの中身が違います。相手と同じzipのHiganRToolを使ってください。"
    );
    other_build_line(&mut line, Lang::Ja, 404_000 << 8, 404_001 << 8);
    assert!(
        line.as_str()
            .starts_with("相手とバージョンが違います（自分 "),
        "{}",
        line.as_str()
    );
    hud_line(
        &mut line,
        Lang::En,
        &HudView {
            latency: Some(2),
            format: Some(Mode::Delay),
            delay_only: true,
            ..HudView::default()
        },
    );
    assert_eq!(line.as_str(), "delay only, Delay 2F  Ping -");
}

#[test]
fn the_name_is_never_cut_shorter_than_a_room_name_in_either_language() {
    for lang in Lang::ALL {
        assert!(room_band_cells(lang) >= ROOM_UNITS as u32, "{lang:?}");
        assert!(spectate_band_cells(lang) >= ROOM_UNITS as u32, "{lang:?}");
    }
    assert_eq!(room_band_cells(Lang::Ja), 16);
    assert_eq!(spectate_band_cells(Lang::Ja), 20);
    assert_eq!(spectate_band_cells(Lang::En), 19);
    for (i, t) in [("a", 1), ("あ", 2), ("Room ", 5), (" で待機中", 9)] {
        assert_eq!(cells_of(i), t, "{i}");
    }
}

/// 名前に打てる`@`はGDIの文字の表にもゲームの文字の表にも入っている。入力の画面の行は`?`にならずに収まる。
#[test]
fn the_at_sign_is_drawn_in_both_glyph_tables() {
    let plain = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    let game = game_font_spec("");
    assert!(plain.slot_of('@').is_some());
    assert!(game.slot_of('@').is_some() && game.game_glyph('@').is_some());
    for spec in [&plain, &game] {
        assert_eq!(
            crate::ui_layout::text_width(spec, "a@b"),
            crate::ui_layout::text_width(spec, "aab"),
            "@ が別の幅で描かれる"
        );
    }
    let mut d = Driver::open_room_input();
    d.tick_text(0, "a@b");
    assert_eq!(d.input_line(), "ルーム名: a@b|");
}
