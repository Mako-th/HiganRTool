//! 観戦の項目・入力・失敗の文の検査。

use super::status::CORNER_LIMIT;
use super::*;

#[test]
fn the_spectate_item_follows_the_wait_state() {
    let on = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
    let off = Menu::new(ini());
    let w = Conn::Waiting;
    for st in ALL_STATES {
        let its = items_of(&off, w, st);
        assert!(
            !its.contains(&Item::Spectate)
                && !its.contains(&Item::SpectateRandom)
                && !its.contains(&Item::Room)
                && !its.contains(&Item::Random),
            "{st:?}: {its:?}"
        );
        // 観戦コードの入力はサーバーを使わないのでサーバーがなくても出る。出るのは何も待っていない間だけ。
        assert_eq!(
            its.contains(&Item::SpectateCode),
            matches!(st, CodeState::Idle | CodeState::SpectateIdle),
            "{st:?}: {its:?}"
        );
    }
    assert_eq!(
        items_of(&off, w, CodeState::Idle),
        [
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
    assert_eq!(
        items_of(&on, w, CodeState::Idle),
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
    for st in [
        CodeState::Offered,
        CodeState::Replied,
        CodeState::Linking,
        CodeState::RoomJoining,
        CodeState::RoomWaiting,
        CodeState::RoomLinking,
    ] {
        assert_eq!(
            items_of(&on, w, st),
            [
                Item::Random,
                Item::Room,
                Item::Create,
                Item::Paste,
                Item::Settings,
                Item::Cancel,
                Item::Back
            ],
            "{st:?}"
        );
    }
    for st in [
        CodeState::SpectateJoining,
        CodeState::SpectateWaiting,
        CodeState::SpectateLinking,
    ] {
        assert_eq!(items_of(&on, w, st), [Item::SpectateCancel], "{st:?}");
        assert_eq!(items_of(&off, w, st), [Item::SpectateCancel], "{st:?}");
    }
    assert_eq!(
        items_of(&on, w, CodeState::SpectateIdle),
        [
            Item::SpectateRandom,
            Item::Spectate,
            Item::SpectateCode,
            Item::LanWatch,
            Item::Back
        ]
    );
    assert_eq!(
        items_of(&off, w, CodeState::SpectateIdle),
        [Item::SpectateCode, Item::LanWatch, Item::Back]
    );
    for st in ALL_STATES {
        let its = items_of(&on, w, st);
        assert_eq!(
            its.contains(&Item::LanHost) && its.contains(&Item::LanClient),
            st == CodeState::Idle,
            "ホストとクライアントは何も待っていない間だけ: {st:?}"
        );
        assert_eq!(
            its.contains(&Item::LanWatch),
            matches!(st, CodeState::Idle | CodeState::SpectateIdle),
            "LAN の観戦は待っていない間と観戦者の待ちの後だけ: {st:?}"
        );
    }
    for st in ALL_STATES {
        if !matches!(st, CodeState::Idle | CodeState::SpectateIdle) {
            assert!(
                !items_of(&on, w, st).contains(&Item::SpectateCode),
                "{st:?}"
            );
        }
    }
    for st in ALL_STATES {
        assert_eq!(items_of(&on, connected(), st), [Item::Back], "{st:?}");
    }
    for st in ALL_STATES {
        assert!(items_of(&on, w, st).len() <= ITEMS_MAX, "{st:?}");
    }
    let mut d = Driver::new();
    d.m = on;
    d.m.open(0);
    d.note = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
    let t = d.text();
    assert_eq!(t[0], format!("> {}", T_SPECTATE_CANCEL.ja), "{t:?}");
    for gone in [
        T_CREATE.ja,
        T_PASTE.ja,
        T_FORMAT.ja,
        T_DELAY_ROW.ja,
        T_RANDOM.ja,
        T_ROOM.ja,
        T_ROOM_NAME.ja,
        T_CANCEL.ja,
    ] {
        assert!(!t.iter().any(|l| l.contains(gone)), "{gone}: {t:?}");
    }
    for heading in [
        T_GROUP_PLAY.ja,
        T_GROUP_WATCH.ja,
        T_GROUP_CODE.ja,
        T_GROUP_SETTINGS.ja,
    ] {
        assert!(!t.iter().any(|l| l == heading), "{heading}: {t:?}");
    }
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::SpectateCancel]);
    d.tap(DOWN);
    d.tap(UP);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::SpectateCancel, Cmd::SpectateCancel]);
}

#[test]
fn the_watch_code_row_decides_to_watch_by_code_with_or_without_a_room_server() {
    for room in [RoomItem::Off, RoomItem::On(RoomBuf::new())] {
        let mut d = Driver::new();
        d.m = Menu::new(ini()).with_room(room);
        d.m.open(0);
        d.cursor_to(Item::SpectateCode);
        let t = d.text();
        assert!(
            t.contains(&format!("> {}", T_SPECTATE_CODE_PASTE.ja)),
            "{t:?}"
        );
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::SpectateCode], "{room:?}");
        assert!(!d.m.wants_text(), "観戦コードはルーム名を打たない");
    }
    // 観戦の「ルームマッチ」を決定しても観戦コードの指示は出ない。
    let mut d = Driver::new();
    d.m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::from_name("abc").unwrap()));
    d.m.open(0);
    d.cursor_to(Item::Spectate);
    d.tap(Z);
    assert!(!d.cmds.contains(&Cmd::SpectateCode), "{:?}", d.cmds);
}

#[test]
fn the_copy_notices_are_one_line_each_fit_the_top_left_and_only_results_have_one() {
    let game = game_font_spec("");
    // 左上の行は画面の幅から左右の余白（6画素。`net_ui`の`TL_X`）を引いた幅に収める。
    let limit = CORNER_LIMIT;
    for lang in Lang::ALL {
        let hint = copy_hint(lang);
        assert!(hint.contains("Ctrl+C"), "{hint}");
        assert!(crate::ui_layout::text_width(&game, hint) <= limit, "{hint}");
        for ev in EVENTS {
            let n = copy_notice(ev, lang);
            assert_eq!(n.is_some(), ev.is_copy_result(), "{ev:?}");
            if let Some((text, _)) = n {
                let w = crate::ui_layout::text_width(&game, text);
                assert!(w <= limit, "{lang:?} {ev:?}: {w} 画素 > {limit}");
                assert!(!text.is_empty() && !text.contains('\n'));
            }
        }
        assert_eq!(
            copy_notice(Event::SpectateCodeCopied, lang).map(|n| n.1),
            Some(RowStyle::Normal)
        );
        assert_eq!(
            copy_notice(Event::SpectateCodeHostOnly, lang).map(|n| n.1),
            Some(RowStyle::Normal)
        );
        let (failed, style) = copy_notice(Event::SpectateCodeClipWrite, lang).unwrap();
        assert_eq!(style, RowStyle::Warn);
        assert!(failed.contains("Ctrl+C"), "やり直す手段を言う: {failed}");
        let off = watch_off_hint(lang);
        assert!(crate::ui_layout::text_width(&game, off) <= limit, "{off}");
    }
    assert_eq!(copy_hint(Lang::Ja), "Ctrl+Cで観戦コードをコピーできます。");
    assert_eq!(copy_hint(Lang::En), "Press Ctrl+C to copy the watch code.");
    assert_eq!(
        watch_off_hint(Lang::Ja),
        "相手が観戦を許可していないので、この試合は観戦できません。"
    );
    assert_eq!(
        watch_off_hint(Lang::En),
        "Your opponent does not allow watching this match."
    );
    for (lang, want) in [
        (
            Lang::Ja,
            "相手が観戦を許可していないので、観戦コードは作成できません。",
        ),
        (
            Lang::En,
            "Your opponent does not allow watching, so no watch code was made.",
        ),
    ] {
        assert_eq!(
            copy_notice(Event::SpectateCodePeerOff, lang),
            Some((want, RowStyle::Normal))
        );
    }
}

#[test]
fn no_text_names_a_copy_menu_row_because_copying_is_the_ctrl_c_key() {
    // 観戦コードはキーでコピーする。メニューにない項目の名前「観戦コードをコピー」を画面の文に残さない。
    for tx in TEXTS {
        for lang in Lang::ALL {
            let t = tx.get(lang);
            assert!(!t.contains("観戦コードをコピー」"), "{t}");
            assert!(!t.contains("Copy watch code"), "{t}");
        }
    }
}

#[test]
fn a_spectate_cancel_returns_to_the_old_items_or_keeps_the_watcher_items() {
    let mut d = Driver::new();
    d.m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
    d.m.open(0);
    d.note = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::SpectateCancel]);
    d.note = spectate_note(CodeState::Idle, Event::SpectateCancelled);
    let t = d.text();
    assert_eq!(t[0], T_GROUP_PLAY.ja, "{t:?}");
    assert_eq!(t[1], format!("> {}", T_RANDOM.ja), "{t:?}");
    assert!(t.iter().any(|l| l.contains(T_CREATE.ja)), "{t:?}");
    assert!(t.contains(&T_SPECTATE_CANCELLED.ja.to_string()), "{t:?}");
    assert_eq!(corner(&d.note).0, 0, "取りやめた行が左上に残った");
    d.note = spectate_note(CodeState::SpectateIdle, Event::SpectateCancelled);
    let t = d.text();
    assert_eq!(t[0], T_GROUP_WATCH.ja, "{t:?}");
    assert_eq!(t[1], format!("> {}", T_RANDOM.ja), "{t:?}");
    assert_eq!(t[2], format!("  {}", T_ROOM.ja), "{t:?}");
    assert!(!t.iter().any(|l| l.contains(T_CREATE.ja)), "{t:?}");
    d.m.cursor = 5;
    let t = d.text();
    assert_eq!(
        t.iter().filter(|l| l.starts_with("> ")).collect::<Vec<_>>(),
        [&format!("> {}", T_BACK.ja)]
    );
    d.tap(Z);
    assert!(!d.m.wants_text() && !d.m.is_active(), "戻るで閉じない");
    assert_eq!(d.cmds, vec![Cmd::SpectateCancel], "決定が別の指示になった");
    d.m.open(0);
    d.cursor_to(Item::Spectate);
    d.tap(Z);
    assert!(d.m.wants_text());
    assert_eq!(d.m.edit_for, EditFor::Spectate);
}

/// ルーム名が空のメニューで観戦の「ルームマッチ」を決定して入力を開く。
fn open_spectate_input() -> Driver {
    let mut d = Driver::new();
    d.m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
    d.m.open(0);
    d.cursor_to(Item::Spectate);
    d.tap(Z);
    assert!(d.m.wants_text(), "観戦の入力が開かない");
    assert_eq!(d.m.edit_for, EditFor::Spectate);
    d
}

#[test]
fn spectate_input_is_the_room_input_with_its_own_title_and_command() {
    let mut d = open_spectate_input();
    let t = d.text();
    assert_eq!(t[0], T_SPECTATE.ja, "{t:?}");
    assert_eq!(d.input_line(), "ルーム名: |");
    assert_eq!(t.last().unwrap(), T_ROOM_INPUT_KEYS.ja);
    let w = Driver::open_room_input();
    assert_eq!(w.text()[0], T_ROOM.ja);
    assert_eq!(w.input_line(), d.input_line(), "初めの値が違う");
    d.tick_text(0, "last-room");
    assert_eq!(d.input_line(), "ルーム名: last-room|");
    d.tick_text(0, "\u{8}".repeat(TEXT_PER_TICK).as_str());
    let out = d.tick_text(0, ENTER);
    assert_eq!((out.cmd, d.m.wants_text()), (None, true));
    assert!(d.text().iter().any(|l| l == T_ROOM_INPUT_EMPTY.ja));
    d.tick_text(0, "ＡＢ-あ");
    assert_eq!(d.input_line(), "ルーム名: AB-|");
    let mut e = open_spectate_input();
    e.tick_text(0, "keep");
    e.tick_text(ESC, "");
    assert_eq!(
        (e.cmds.len(), e.m.wants_text(), e.m.is_active()),
        (0, false, true)
    );
    let out = d.tick_text(0, &format!("x{ENTER}"));
    let want = RoomBuf::from_name("AB-x").unwrap();
    assert_eq!(out.cmd, Some(Cmd::Spectate(want)));
    assert!(out.hold_game && !d.m.wants_text());
    d.idle(3);
    d.cursor_to(Item::Room);
    d.cmds.clear();
    d.tap(Z);
    assert!(!d.m.wants_text());
    assert_eq!(d.cmds, vec![Cmd::Room(want)]);
    d.idle(2);
    d.cursor_to(Item::RoomName);
    d.tap(Z);
    assert_eq!(d.m.edit_for, EditFor::RoomSet);
    assert_eq!(d.text()[0], T_ROOM_NAME.ja);
    assert_eq!(d.input_line(), "ルーム名: AB-x|");
}

fn event_text(ev: Event, f: impl Fn(&mut Note)) -> Vec<(String, bool)> {
    let mut n = spectate_note(CodeState::SpectateIdle, ev);
    n.room = sanitize_room("secretroom", |_| true);
    f(&mut n);
    let mut out = [LineBuf::new(); STATUS_ROWS];
    let mut w = [false; STATUS_ROWS];
    let k = event_lines(&n, Lang::Ja, &mut out, &mut w);
    (0..k)
        .map(|i| (out[i].as_str().to_string(), w[i]))
        .collect()
}

#[test]
fn each_spectate_failure_has_the_decided_two_lines() {
    let none = |_: &mut Note| {};
    let tx = |v: Vec<(String, bool)>| v.into_iter().map(|(l, _)| l).collect::<Vec<_>>();
    assert_eq!(
        tx(event_text(Event::SpectateUnresponsive, none)),
        [
            "サーバーが応答しません。",
            "時間をおいて観戦の「ルームマッチ」を選び直してください。"
        ]
    );
    assert_eq!(
        tx(event_text(Event::SpectateRefused, none)),
        [
            "サーバーがこのルーム名を受け付けませんでした。",
            "別のルーム名で観戦の「ルームマッチ」を選び直してください。"
        ]
    );
    assert_eq!(
        tx(event_text(Event::SpectateBadCode, none)),
        [
            "相手から届いたコードを読めませんでした。",
            "観戦の「ルームマッチ」を選び直してください。"
        ]
    );
    for theirs in [0u8, 8] {
        let got = tx(event_text(Event::SpectateOtherVersion, |n| {
            n.peer_ver = theirs
        }));
        assert_eq!(got.len(), 2);
        assert_eq!(
            got.concat(),
            other_version_text(PROTO_VER, theirs),
            "バージョン違いの文が既存と違う"
        );
        assert!(got[0].contains(&format!("相手 {theirs}")), "{got:?}");
    }
    assert_eq!(JOINER_GIVE_UP_MS, 30 * 60 * 1000);
    assert_eq!(
        tx(event_text(Event::SpectateGaveUp, none)),
        [
            "30分経ちましたが相手がルームに来ませんでした。",
            "ルーム名をチェックして、観戦の「ルームマッチ」を選び直してください。"
        ]
    );
    assert_eq!(
        tx(event_text(Event::SpectateNoLink, none)),
        [
            "相手と接続できませんでした。",
            "zipにしたlogsフォルダを添えて、開発者に伝えてください。"
        ]
    );
    for ev in [
        Event::SpectateUnresponsive,
        Event::SpectateRefused,
        Event::SpectateBadCode,
        Event::SpectateOtherVersion,
        Event::SpectateGaveUp,
        Event::SpectateNoLink,
    ] {
        let v = event_text(ev, none);
        assert!(ev.is_trouble() && ev.is_room_trouble(), "{ev:?}");
        assert_eq!(v.len(), 2, "{ev:?}");
        assert!(v.iter().all(|(l, warn)| *warn && !l.contains("secretroom")));
        if !matches!(ev, Event::SpectateOtherVersion | Event::SpectateNoLink) {
            assert!(
                v[1].0.contains("観戦の「ルームマッチ」"),
                "{ev:?}: {}",
                v[1].0
            );
            assert!(!v[1].0.contains("「対戦」"), "{ev:?}: {}", v[1].0);
        }
    }
    assert_eq!(
        event_text(Event::SpectateEnded, none),
        [("観戦を終えました。".to_string(), false)]
    );
    assert_eq!(
        event_text(Event::SpectateCancelled, none),
        [("観戦をやめました。".to_string(), false)]
    );
    assert_eq!(
        event_text(Event::SpectatePeer, none),
        [("相手「peer」に接続しています。".to_string(), false)]
    );
    assert_eq!(
        event_text(Event::RoomJoining, none),
        [("ルームのサーバーに接続しています。".to_string(), false)]
    );
}

/// 観戦者が満員のときの文は接続する前と後で違う。
/// - 接続した後: 1行。断りの色にしない
/// - 接続する前: 理由と次にすること。ルームでも観戦コードでも同じ形
#[test]
fn a_full_host_is_told_apart_before_and_after_joining() {
    let none = |_: &mut Note| {};
    let tx = |v: Vec<(String, bool)>| v.into_iter().map(|(l, _)| l).collect::<Vec<_>>();
    assert_eq!(
        event_text(Event::SpectateFullEnded, none),
        [(
            "観戦者が満員になったため、観戦を終了しました。".to_string(),
            false
        )]
    );
    assert!(!Event::SpectateFullEnded.is_trouble());
    assert!(Event::SpectateFullEnded.is_room_trouble());
    assert_eq!(
        tx(event_text(Event::SpectateFull, none)),
        [
            "観戦者が満員のため、観戦できませんでした。",
            "時間をおいて観戦の「ルームマッチ」を選び直してください。"
        ]
    );
    assert_eq!(
        tx(event_text(Event::SpectateCodeFull, none)),
        [
            "観戦者が満員のため、観戦できませんでした。",
            "時間をおいて「観戦コード入力」を選び直してください。"
        ]
    );
    for ev in [Event::SpectateFull, Event::SpectateCodeFull] {
        assert!(ev.is_trouble() && ev.is_room_trouble(), "{ev:?}");
        assert!(event_text(ev, none).iter().all(|(_, warn)| *warn), "{ev:?}");
    }
    for (ev, first) in [
        (
            Event::SpectateFullEnded,
            "The spectator slots became full, so watching ended.",
        ),
        (
            Event::SpectateFull,
            "The spectator slots are full, so you could not watch.",
        ),
        (
            Event::SpectateCodeFull,
            "The spectator slots are full, so you could not watch.",
        ),
    ] {
        let mut n = spectate_note(CodeState::SpectateIdle, ev);
        n.room = sanitize_room("abc", |_| true);
        let mut out = [LineBuf::new(); STATUS_ROWS];
        let mut w = [false; STATUS_ROWS];
        let k = event_lines(&n, Lang::En, &mut out, &mut w);
        assert!(k >= 1, "{ev:?}");
        assert_eq!(out[0].as_str(), first, "{ev:?}");
    }
    for ev in [
        Event::SpectateFullEnded,
        Event::SpectateFull,
        Event::SpectateCodeFull,
    ] {
        assert_eq!(Event::from_code(ev.code()), ev);
    }
}

#[test]
fn the_spectate_corner_lines_follow_the_state() {
    let waiting = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
    let (n, l, st) = corner(&waiting);
    assert_eq!(
        (n, l[0].as_str(), l[1].as_str()),
        (1, "観戦 abc で待機中 9:12", "")
    );
    assert_eq!(st[0], RowStyle::Normal);
    assert!(corner_is_band(Conn::Waiting, &waiting, None));
    let joining = spectate_note(CodeState::SpectateJoining, Event::RoomJoining);
    let (n, l, _) = corner(&joining);
    assert_eq!(
        (n, l[0].as_str(), l[1].as_str()),
        (
            2,
            "ルームのサーバーに接続しています。",
            "接続するまでお待ちください。"
        )
    );
    assert!(!corner_is_band(Conn::Waiting, &joining, None));
    let by_code = spectate_note(CodeState::SpectateJoining, Event::None);
    let (n, l, _) = corner(&by_code);
    assert_eq!((n, l[0].as_str()), (2, "ホストに接続しています。"));
    let linking = spectate_note(CodeState::SpectateLinking, Event::SpectatePeer);
    let (n, l, st) = corner(&linking);
    assert_eq!(
        (n, l[0].as_str(), l[1].as_str()),
        (1, "相手「peer」に接続しています。", "")
    );
    assert_eq!(st[0], RowStyle::Normal);
    assert!(!corner_is_band(Conn::Waiting, &linking, None));
    for st in ALL_STATES {
        let band = matches!(
            st,
            CodeState::RoomWaiting
                | CodeState::SpectateWaiting
                | CodeState::LanWaiting
                | CodeState::Offered
                | CodeState::Replied
                | CodeState::Linking
        );
        assert_eq!(
            corner_is_band(Conn::Waiting, &spectate_note(st, Event::None), None),
            band,
            "{st:?}"
        );
    }
    for (ago, want) in [
        (0u32, "0:00"),
        (601, "10:01"),
        (1_799, "29:59"),
        (86_400 * 3, "99:59"),
    ] {
        let mut n = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
        n.since = 1_000_000u32.wrapping_sub(ago);
        assert_eq!(
            corner(&n).1[0],
            format!("観戦 abc で待機中 {want}"),
            "{ago} 秒前"
        );
    }
    for st in [CodeState::Idle, CodeState::SpectateIdle] {
        let (n, l, s) = corner(&spectate_note(st, Event::SpectateGaveUp));
        assert_eq!(
            (n, l[0].as_str(), l[1].as_str(), s),
            (
                2,
                "30分経ちましたが相手がルームに来ませんでした。",
                "ルーム名をチェックして、観戦の「ルームマッチ」を選び直してください。",
                [RowStyle::Warn, RowStyle::Warn]
            ),
            "{st:?}"
        );
        let (n, l, s) = corner(&spectate_note(st, Event::SpectateEnded));
        assert_eq!(
            (n, l[0].as_str(), s[0]),
            (1, "観戦を終えました。", RowStyle::Normal),
            "{st:?}"
        );
        assert_eq!(
            corner(&spectate_note(st, Event::SpectateCancelled)).0,
            0,
            "{st:?}"
        );
        assert_eq!(corner(&spectate_note(st, Event::None)).0, 0, "{st:?}");
    }
    let stall = Some(Stall {
        why: StallWhy::NothingReceived,
        fail: FailKind::Unknown,
    });
    let mut out = [LineBuf::new(); 2];
    let mut sty = [RowStyle::Normal; 2];
    let mut blk = [LineBuf::new(); STALL_ROWS];
    let mut bsty = [RowStyle::Normal; STALL_ROWS];
    for st in [
        CodeState::SpectateJoining,
        CodeState::SpectateWaiting,
        CodeState::SpectateLinking,
    ] {
        let note = spectate_note(st, Event::None);
        assert_eq!(
            corner_is_band(Conn::Waiting, &note, None),
            st == CodeState::SpectateWaiting
        );
        corner_lines(
            Conn::Waiting,
            &note,
            1_000_000,
            stall,
            Lang::Ja,
            &mut out,
            &mut sty,
        );
        assert!(
            !out[0].as_str().contains("接続失敗"),
            "{st:?}: {}",
            out[0].as_str()
        );
        let k = stall_block(
            Conn::Waiting,
            &note,
            1_000_000,
            stall,
            Lang::Ja,
            &mut blk,
            &mut bsty,
        );
        assert_eq!(k, 0, "{st:?}: 観戦者に対戦者の警告は出ない");
    }
    let note = spectate_note(CodeState::RoomLinking, Event::RoomPeer);
    let n = corner_lines(
        Conn::Waiting,
        &note,
        1_000_000,
        stall,
        Lang::Ja,
        &mut out,
        &mut sty,
    );
    assert_eq!(n, 0, "警告の場面の左上は stall_block が決める");
    let k = stall_block(
        Conn::Waiting,
        &note,
        1_000_000,
        stall,
        Lang::Ja,
        &mut blk,
        &mut bsty,
    );
    assert_eq!(k, 4);
    assert_eq!(blk[0].as_str(), "接続失敗：");
}

#[test]
fn the_spectate_waiting_line_fits_the_match_line_width() {
    for lang in Lang::ALL {
        the_spectate_waiting_line_fits_the_match_line_width_in(lang);
    }
}

fn the_spectate_waiting_line_fits_the_match_line_width_in(lang: Lang) {
    use crate::ui_layout::{HUD_TEXT_MAX_W, text_width_plain};
    let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    let known = |c: char| spec.slot_of(c).is_some();
    let mut widest = (0u32, String::new());
    for room in [
        "W".repeat(ROOM_UNITS),
        "部".repeat(ROOM_UNITS),
        "a".to_string(),
    ] {
        for ago in [0u32, 59, 1_799, 86_399, 7 * 86_400 + 1, i32::MAX as u32] {
            let mut n = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
            n.room = sanitize_room(&room, known);
            n.since = 1_000_000u32.wrapping_sub(ago);
            let l = corner_in(lang, &n).1[0].clone();
            assert!(l.chars().all(known), "{l}");
            let w = text_width_plain(&spec, &l);
            assert!(w <= HUD_TEXT_MAX_W, "「{l}」 {w} 画素 > {HUD_TEXT_MAX_W}");
            if w > widest.0 {
                widest = (w, l);
            }
        }
    }
    std::eprintln!(
        "いちばん広い観戦の待機中の行({lang:?}): 「{}」 {} 画素 / 上限 {HUD_TEXT_MAX_W}",
        widest.1,
        widest.0
    );
    // 全角の名前は2枠ずつ切るので半角1枠分まで余ることがある。
    assert!(widest.0 + 2 * 7 > HUD_TEXT_MAX_W, "{widest:?}");
    let open = T_SPECTATE_OPEN.get(lang);
    let close = T_ROOM_WAITING_CLOSE.get(lang);
    let starts = |n: &Note, name: &str| {
        let l = corner_in(lang, n).1[0].clone();
        assert!(l.starts_with(&format!("{open}{name}{close}")), "{l}");
    };
    let mut n = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
    n.room = sanitize_room("abcdefghijklmnop", known);
    starts(&n, "abcdefghijklmnop");
    n.room = sanitize_room("abcdefghijklmnopq", known);
    starts(&n, "abcdefghijklmno…");
    n.room = sanitize_room(&"部".repeat(ROOM_UNITS), known);
    let kept = match lang {
        Lang::Ja => 9,
        Lang::En => 8,
    };
    starts(&n, &format!("{}…", "部".repeat(kept)));
    let mut m = Menu::new(ini()).with_lang(lang);
    m.open(0);
    let mut rows = MenuRows::new();
    m.render(Conn::Waiting, &n, 1_000_000, &mut rows);
    let all: Vec<&str> = rows.lines[..rows.len].iter().map(LineBuf::as_str).collect();
    let full = format!("{open}{}{close} 9:12", "部".repeat(ROOM_UNITS));
    assert!(all.contains(&full.as_str()), "{all:?}");
}

#[test]
fn the_joiner_status_maps_to_the_menu_state_and_failure_lines() {
    use crate::code::CodeError;
    use crate::room::{Failure, Role, Why};
    use crate::spectate_room::{JOINER_RETRY_MS, Joiner, JoinerAction};
    let t0 = 1_000_000u64;
    let st = |j: &Joiner, now| spectate_state_of(&j.status(now));
    let mut j = Joiner::new(t0);
    assert_eq!(st(&j, t0), CodeState::SpectateJoining, "始まり");
    assert_eq!(j.poll(t0), Some(JoinerAction::Connect));
    assert_eq!(st(&j, t0), CodeState::SpectateJoining, "つなぐ途中");
    assert_eq!(j.on_joined(t0, Role::Offer), Some(JoinerAction::Close));
    assert_eq!(st(&j, t0), CodeState::SpectateWaiting);
    let t1 = t0 + JOINER_RETRY_MS;
    assert_eq!(j.poll(t1), Some(JoinerAction::Connect));
    assert_eq!(st(&j, t1), CodeState::SpectateWaiting);
    j.on_failed(t1, Failure::RoomFull);
    assert_eq!(
        st(&j, t1),
        CodeState::SpectateWaiting,
        "配る側が来る前の観戦用のルームの断り（409 room_full）も待機中"
    );
    let t1 = t1 + JOINER_RETRY_MS;
    assert_eq!(j.poll(t1), Some(JoinerAction::Connect));
    assert_eq!(j.on_joined(t1, Role::Answer), None);
    assert_eq!(st(&j, t1), CodeState::SpectateJoining);
    assert_eq!(
        j.on_peer_code("x".into()),
        Some(JoinerAction::SpectateCode("x".into()))
    );
    j.on_answer_sent();
    assert_eq!(st(&j, t1), CodeState::SpectateLinking);
    j.on_done();
    assert_eq!(st(&j, t1), CodeState::SpectateLinking);
    let mut k = Joiner::new(t0);
    k.poll(t0);
    k.on_failed(t0, Failure::Unresponsive(Why::NoAnswer));
    assert_eq!(st(&k, t0), CodeState::SpectateIdle);
    let mut s = Joiner::new(t0);
    s.poll(t0);
    s.stop();
    assert_eq!(st(&s, t0), CodeState::SpectateIdle);
    for (f, want) in [
        (
            JoinerFailure::Unresponsive(Why::NoAnswer),
            (Event::SpectateUnresponsive, 0, 0),
        ),
        (
            JoinerFailure::Unresponsive(Why::NoRoom),
            (Event::SpectateUnresponsive, 0, 0),
        ),
        (JoinerFailure::BadRoomName, (Event::SpectateRefused, 0, 0)),
        (
            JoinerFailure::CodeUnreadable(CodeError::BadVersion(8)),
            (Event::SpectateOtherVersion, 8, 0),
        ),
        (
            JoinerFailure::CodeUnreadable(CodeError::OtherBuild { theirs: 403_920 }),
            (Event::SpectateOtherBuild, 0, 403_920),
        ),
        (
            JoinerFailure::CodeUnreadable(CodeError::BadTag),
            (Event::SpectateBadCode, 0, 0),
        ),
        (
            JoinerFailure::CodeUnreadable(CodeError::Expired { expires: 1, now: 2 }),
            (Event::SpectateBadCode, 0, 0),
        ),
        (JoinerFailure::ReplyNotSent, (Event::SpectateNoLink, 0, 0)),
        (JoinerFailure::GaveUp, (Event::SpectateGaveUp, 0, 0)),
        (JoinerFailure::Refused, (Event::WatchRefused, 0, 0)),
    ] {
        assert_eq!(spectate_failure_event(f), want, "{f:?}");
    }
    let mut g = Joiner::new(t0);
    g.poll(t0);
    let give_up = g.status(t0).give_up_at;
    assert_eq!(give_up - t0, 30 * 60 * 1000);
    assert_eq!(g.poll(give_up), Some(JoinerAction::Close));
    let JoinerPhase::Failed(f) = g.status(give_up).phase else {
        unreachable!("30 分で諦めていない: {:?}", g.status(give_up));
    };
    assert_eq!(st(&g, give_up), CodeState::SpectateIdle);
    let (ev, ver, _) = spectate_failure_event(f);
    let mut note = spectate_note(CodeState::SpectateIdle, ev);
    note.peer_ver = ver;
    let (n, l, s) = corner(&note);
    assert_eq!(
        (n, l[0].as_str(), s),
        (
            2,
            "30分経ちましたが相手がルームに来ませんでした。",
            [RowStyle::Warn; 2]
        )
    );
}

#[test]
fn spectate_states_round_trip_through_the_note_box() {
    for (i, st) in ALL_STATES.into_iter().enumerate() {
        assert_eq!(st.code() as usize, i, "番号が並びと違う: {st:?}");
        assert_eq!(CodeState::from_code(st.code()), st);
    }
    assert_eq!(CodeState::from_code(13), CodeState::Idle, "知らない番号");
    for st in ALL_STATES {
        let spectate = (7..=10).contains(&st.code());
        assert_eq!(st.is_spectate(), spectate, "{st:?}");
        assert_eq!(
            st.is_spectate_busy(),
            (7..=9).contains(&st.code()),
            "{st:?}"
        );
        if spectate {
            assert!(st.is_room(), "{st:?}");
        }
    }
    assert!(!CodeState::Offered.is_room() && !CodeState::Idle.is_room());
    for st in ALL_STATES.into_iter().filter(|s| s.is_spectate()) {
        let mut m = Menu::new(ini());
        m.open(0);
        let mut n = made_note();
        n.state = st;
        n.event = Event::None;
        let t = texts_of(&m, &n);
        assert!(
            !t.iter().any(|l| l.contains("有効期限") || l.contains("…")),
            "{st:?}: {t:?}"
        );
    }
    for (ev, ver) in [(Event::SpectateOtherVersion, 7u8), (Event::SpectatePeer, 0)] {
        let n = Note {
            seq: 4,
            event: ev,
            state: CodeState::SpectateLinking,
            peer_ver: ver,
            since: 0xCAFE_F00D,
            room: sanitize_room("部屋XYZ", |_| true),
            name: sanitize_name(b"peerpeer", |_| true),
            ..made_note()
        };
        assert_eq!(Note::from_words(&n.to_words()), n);
    }
}
