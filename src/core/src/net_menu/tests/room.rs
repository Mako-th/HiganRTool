//! ルームマッチの左上の行の検査。

use super::*;

#[test]
fn room_corner_lines_show_the_room_the_time_waited_and_the_failure() {
    let waiting = room_note(CodeState::RoomWaiting, Event::RoomWaiting);
    let (n, l, st) = corner(&waiting);
    assert_eq!(n, 1);
    assert_eq!(l[0], "ルーム abc で待機中 9:12");
    assert!(!l[0].contains("残り"), "待った時間のはずが残りを出した");
    assert_eq!(l[1], "", "2 行目が出た");
    assert_eq!(st[0], RowStyle::Normal);
    assert!(corner_is_band(Conn::Waiting, &waiting, None));
    for (state, event) in [
        (CodeState::RoomJoining, Event::RoomJoining),
        (CodeState::RoomLinking, Event::RoomPeer),
        (CodeState::Idle, Event::RoomExpired),
        (CodeState::Idle, Event::None),
    ] {
        assert!(
            !corner_is_band(Conn::Waiting, &room_note(state, event), None),
            "{state:?}"
        );
    }
    for st in [CodeState::Offered, CodeState::Replied, CodeState::Linking] {
        assert!(corner_is_band(
            Conn::Waiting,
            &room_note(st, Event::Made),
            None
        ));
    }
    assert!(!corner_is_band(Conn::Ended, &waiting, None));
    for (ago, want) in [(0u32, "0:00"), (601, "10:01"), (3 * 86_400 + 61, "4321:01")] {
        let mut n = room_note(CodeState::RoomWaiting, Event::RoomWaiting);
        n.since = 1_000_000u32.wrapping_sub(ago);
        assert_eq!(
            corner(&n).1[0],
            format!("ルーム abc で待機中 {want}"),
            "{ago} 秒前から"
        );
    }
    let mut late = room_note(CodeState::RoomWaiting, Event::RoomWaiting);
    late.since = 1_000_000 + 5;
    assert_eq!(corner(&late).1[0], "ルーム abc で待機中 0:00");
    let (n, l, _) = corner(&room_note(CodeState::RoomJoining, Event::RoomJoining));
    assert_eq!(
        (n, l[0].as_str(), l[1].as_str()),
        (2, T_ROOM_JOINING.ja, T_NEXT_LINKING.ja)
    );
    let (n, l, _) = corner(&room_note(CodeState::RoomLinking, Event::RoomPeer));
    assert_eq!(
        (n, l[0].as_str(), l[1].as_str()),
        (2, T_ROOM_LINKING.ja, T_NEXT_LINKING.ja)
    );
    for st in [
        CodeState::RoomJoining,
        CodeState::RoomWaiting,
        CodeState::RoomLinking,
    ] {
        let (_, l, _) = corner(&room_note(st, Event::None));
        assert!(!l[0].contains("接続コードで"), "{st:?}: {}", l[0]);
    }
    let (n, l, st) = corner(&room_note(CodeState::Idle, Event::RoomExpired));
    assert_eq!(
        (n, l[0].as_str(), l[1].as_str()),
        (
            2,
            "ルームの期限が切れました。",
            "「ルームマッチ」を選び直してください。"
        )
    );
    assert_eq!(st, [RowStyle::Warn, RowStyle::Warn]);
    assert_eq!(corner(&room_note(CodeState::Idle, Event::Broken)).0, 0);
}

#[test]
fn every_waiting_band_line_fits_the_match_line_width() {
    for lang in Lang::ALL {
        every_waiting_band_line_fits_the_match_line_width_in(lang);
    }
}

fn every_waiting_band_line_fits_the_match_line_width_in(lang: Lang) {
    use crate::ui_layout::{HUD_TEXT_MAX_W, text_width_plain};
    let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    let known = |c: char| spec.slot_of(c).is_some();
    let widest_room = "W".repeat(ROOM_UNITS);
    let wide_room = "部".repeat(ROOM_UNITS);
    let mut widest = (0u32, String::new());
    for room in [widest_room.as_str(), wide_room.as_str(), "a"] {
        for ago in [0u32, 59, 3_599, 86_399, 7 * 86_400 + 1, i32::MAX as u32] {
            let mut n = room_note(CodeState::RoomWaiting, Event::RoomWaiting);
            n.room = sanitize_room(room, known);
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
    for ago in [0u32, 1_799, 86_399, 86_400] {
        let mut n = made_note();
        n.since = 1_000_000u32.wrapping_sub(ago);
        for st in [CodeState::Offered, CodeState::Replied, CodeState::Linking] {
            n.state = st;
            let l = corner_in(lang, &n).1[0].clone();
            let w = text_width_plain(&spec, &l);
            assert!(w <= HUD_TEXT_MAX_W, "「{l}」 {w} 画素");
            if w > widest.0 {
                widest = (w, l);
            }
        }
    }
    std::eprintln!(
        "いちばん広い待機中の行({lang:?}): 「{}」 {} 画素 / 上限 {HUD_TEXT_MAX_W}",
        widest.1,
        widest.0
    );
    assert!(widest.0 + 3 * 7 > HUD_TEXT_MAX_W, "{widest:?}");
    let open = T_ROOM_OPEN.get(lang);
    let close = T_ROOM_WAITING_CLOSE.get(lang);
    let mut n = room_note(CodeState::RoomWaiting, Event::RoomWaiting);
    n.room = sanitize_room(&widest_room, known);
    assert!(corner_in(lang, &n).1[0].starts_with(&format!("{open}{widest_room}{close}")));
    n.room = sanitize_room(&wide_room, known);
    let l = corner_in(lang, &n).1[0].clone();
    let keep = ((room_band_cells(lang) - 1) / 2) as usize;
    assert!(
        l.starts_with(&format!("{open}{}…", "部".repeat(keep))),
        "{l}"
    );
    let mut m = Menu::new(ini()).with_lang(lang);
    m.open(0);
    let mut rows = MenuRows::new();
    m.render(Conn::Waiting, &n, 1_000_000, &mut rows);
    let all: Vec<&str> = rows.lines[..rows.len].iter().map(LineBuf::as_str).collect();
    let full = format!("{open}{}{close} 9:12", "部".repeat(ROOM_UNITS));
    assert!(all.contains(&full.as_str()), "{all:?}");
}

#[test]
fn each_room_failure_has_its_own_line_and_one_next_step() {
    let lines = |ev: Event, f: &dyn Fn(&mut Note)| {
        let mut n = room_note(CodeState::Idle, ev);
        f(&mut n);
        let mut out = [LineBuf::new(); STATUS_ROWS];
        let mut w = [false; STATUS_ROWS];
        let k = event_lines(&n, Lang::Ja, &mut out, &mut w);
        assert!(w[..k].iter().all(|x| *x), "{ev:?} の色");
        out[..k]
            .iter()
            .map(|l| l.as_str().to_string())
            .collect::<Vec<_>>()
    };
    let none = |_: &mut Note| {};
    assert_eq!(
        lines(Event::RoomUnresponsive, &none),
        [
            "サーバーが応答しません。",
            "「対戦コード作成」か「対戦コード入力」で接続してください。"
        ]
    );
    assert_eq!(
        lines(Event::RoomBusy, &|n| n.retry_secs = 60),
        [
            "サーバーが混み合っています。",
            "60秒ほど待ってから、「ルームマッチ」を選び直してください。"
        ]
    );
    assert_eq!(
        lines(Event::RoomBusy, &|n| n.retry_secs = 7)[1],
        "7秒ほど待ってから、「ルームマッチ」を選び直してください。"
    );
    assert_eq!(
        lines(Event::RoomInUse, &none),
        [
            "このルーム名は使用されています。",
            "別のルーム名で「ルームマッチ」を選び直してください。"
        ]
    );
    assert_eq!(
        lines(Event::RoomRefused, &none),
        [
            "サーバーがこのルーム名を受け付けませんでした。",
            "別のルーム名で「ルームマッチ」を選び直してください。"
        ]
    );
    assert_eq!(
        lines(Event::LobbyFull, &none),
        [
            "このルーム名ではこれ以上作成できません。",
            "別のルーム名で「ルームマッチ」を選び直してください。"
        ]
    );
    // 一覧へ戻すときの知らせ。一覧の画面が警告の行を出すので断りの扱いにはしない。
    let n = Note {
        event: Event::LobbyGone,
        ..Note::default()
    };
    let mut out = [LineBuf::new(); STATUS_ROWS];
    let mut w = [false; STATUS_ROWS];
    let k = event_lines(&n, Lang::Ja, &mut out, &mut w);
    assert_eq!(
        (k, out[0].as_str()),
        (1, "選んだ相手はもう待機していません。")
    );
    for ev in [Event::LobbyFull, Event::LobbyGone] {
        assert_eq!(Event::from_code(ev.code()), ev);
    }
    assert!(Event::LobbyFull.is_room_trouble(), "左上に残らない");
    assert!(
        !Event::LobbyGone.is_room_trouble() && !Event::LobbyGone.is_trouble(),
        "一覧へ戻した後も左上に残る"
    );
    assert_eq!(
        lines(Event::RoomPeerLeft, &none),
        [
            "ルームの相手が途中で抜けました。",
            "「ルームマッチ」を選び直してください。"
        ]
    );
    assert_eq!(
        lines(Event::RoomBadCode, &none)[0],
        "ルームの相手から届いたコードを読めませんでした。"
    );
    // 名前の断りと違いルーム名を変えずに選び直す。
    for ev in [Event::RoomExpired, Event::RoomBadCode] {
        assert_eq!(
            lines(ev, &none)[1],
            "「ルームマッチ」を選び直してください。",
            "{ev:?}"
        );
    }
    for (why, want) in [
        (RoomNameWhy::Empty, "ルーム名が空です。"),
        (RoomNameWhy::Long, "ルーム名が長すぎます（32文字まで）。"),
        (
            RoomNameWhy::BadChar,
            "ルーム名に使えない文字（改行や / など）があります。",
        ),
        (RoomNameWhy::Dot, "ルーム名を「.」や「..」にはできません。"),
        (
            RoomNameWhy::NotAscii,
            "ルーム名に「`」「;」「/」は使えません。",
        ),
        (
            RoomNameWhy::Reserved,
            "「w.」「q.」「r.」で始まるルーム名は使えません。",
        ),
    ] {
        let got = lines(Event::RoomNameBad, &|n| n.room_why = why);
        assert_eq!(
            got,
            [
                want,
                "ルーム名を直して、「ルームマッチ」を選び直してください。"
            ],
            "{why:?}"
        );
        assert!(!got.concat().contains("abc"), "ルーム名を出した");
        let mut l = LineBuf::new();
        room_name_why_line(&mut l, Lang::Ja, why);
        assert_eq!(l.as_str(), want);
    }
    for gone in ["クリップボード", "HiganRTool.ini", "起動し直"] {
        for ev in [Event::RoomInUse, Event::RoomRefused, Event::RoomNameBad] {
            assert!(!lines(ev, &none).concat().contains(gone), "{ev:?} {gone}");
        }
    }
    assert_eq!(crate::room::ROOM_NAME_MAX, 32, "上の文の 32 の出どころ");
    use crate::room::RoomNameError as E;
    for (e, want) in [
        (E::Empty, RoomNameWhy::Empty),
        (E::Blank, RoomNameWhy::Empty),
        (E::TooManyBytes { bytes: 129 }, RoomNameWhy::Long),
        (E::TooLong { len: 33 }, RoomNameWhy::Long),
        (E::BadChar { pos: 0 }, RoomNameWhy::BadChar),
        (E::DotName, RoomNameWhy::Dot),
        (E::NotAscii { pos: 0 }, RoomNameWhy::NotAscii),
        (E::ReservedPrefix, RoomNameWhy::Reserved),
    ] {
        assert_eq!(RoomNameWhy::of(e), want, "{e:?}");
    }
}

#[test]
fn room_fields_round_trip_and_long_names_are_cut() {
    for why in [
        RoomNameWhy::Dot,
        RoomNameWhy::NotAscii,
        RoomNameWhy::Reserved,
    ] {
        let n = Note {
            seq: 9,
            event: Event::RoomBusy,
            state: CodeState::RoomWaiting,
            since: 0xDEAD_BEEF,
            retry_secs: 0xABCD,
            room_why: why,
            room: sanitize_room("部屋XYZ", |_| true),
            name: sanitize_name(b"peer", |_| true),
            ..made_note()
        };
        assert_eq!(Note::from_words(&n.to_words()), n);
    }
    for st in [
        CodeState::RoomJoining,
        CodeState::RoomWaiting,
        CodeState::RoomLinking,
    ] {
        assert_eq!(CodeState::from_code(st.code()), st);
        assert!(st.is_room());
    }
    assert!(!CodeState::Offered.is_room());
    let show = |raw: &str| {
        let mut l = LineBuf::new();
        push_units(&mut l, &sanitize_room(raw, |c| c.is_ascii() || c == '部'));
        l.as_str().to_string()
    };
    assert_eq!(show("abc"), "abc");
    assert_eq!(show("部屋a"), "部?a");
    assert_eq!(
        show(&"x".repeat(16)),
        "x".repeat(16),
        "ちょうど 16 文字は切らない"
    );
    assert_eq!(show(&"x".repeat(17)), format!("{}…", "x".repeat(15)));
    assert_eq!(show("a\u{7}b"), "a?b");
}
