//! 状況の文と左上の行の検査。

use super::*;
use crate::ui_layout::{BORDER, BOX_MARGIN, GAME_SCREEN_W, SCREEN_MARGIN};

/// 左上の行を置ける幅（画面の幅から左右の余白6画素ずつを引く）。
pub(super) const CORNER_LIMIT: u32 = GAME_SCREEN_W - 2 * 6;
/// メニューの行を置ける幅（枠の中）。
pub(super) const MENU_LIMIT: u32 = GAME_SCREEN_W - 2 * SCREEN_MARGIN - 2 * (BOX_MARGIN + BORDER);

#[test]
fn after_creating_the_menu_shows_the_code_edges_and_the_clock() {
    let mut d = Driver::new();
    d.note = made_note();
    let t = d.text();
    assert!(
        t.contains(&"クリップボードにコピーしました。相手に送ってください。".to_string()),
        "{t:?}"
    );
    assert!(t.contains(&"AbCd…QrSt（58 文字）".to_string()), "{t:?}");
    assert!(
        t.contains(&"待機時間 0:42　有効期限の残り 29:18".to_string()),
        "{t:?}"
    );
    assert!(
        t.iter().any(|l| l.contains(T_PASTE_REPLY.ja)),
        "貼るが返すコードの名前になる"
    );
    assert!(
        !t.iter()
            .any(|l| l.contains(T_PASTE.ja) && !l.contains(T_PASTE_REPLY.ja))
    );
    let mut n = made_note();
    n.state = CodeState::Replied;
    n.event = Event::ReplyMade;
    d.note = n;
    let t = d.text();
    assert!(
        t.iter()
            .any(|l| l.contains(T_PASTE.ja) && !l.contains("返す"))
    );
}

/// 観戦コードのイベントの文: ホスト側のコピーの結果は1行で断りの色にしない。クリップボードに書けないときと観戦者の失敗は断りの色の2行（理由と次にすること。項目の名前は「」で囲む）。
#[test]
fn the_watch_code_events_say_one_thing_and_the_next_step() {
    let lines = |ev: Event, lang: Lang| {
        let mut n = quiet();
        n.event = ev;
        let mut out = [LineBuf::new(); STATUS_ROWS];
        let mut w = [false; STATUS_ROWS];
        let k = event_lines(&n, lang, &mut out, &mut w);
        (
            out[..k]
                .iter()
                .map(|l| l.as_str().to_string())
                .collect::<Vec<_>>(),
            w[..k].to_vec(),
        )
    };
    assert_eq!(
        lines(Event::SpectateCodeCopied, Lang::Ja),
        (
            vec!["観戦コードをコピーしました。".to_string()],
            vec![false]
        )
    );
    assert_eq!(
        lines(Event::SpectateCodeHostOnly, Lang::Ja),
        (
            vec!["観戦コードはホストの画面でコピーできます。".to_string()],
            vec![false]
        )
    );
    assert_eq!(
        lines(Event::SpectateCodePeerOff, Lang::Ja),
        (
            vec!["相手が観戦を許可していないので、観戦コードは作成できません。".to_string()],
            vec![false]
        )
    );
    // 観戦者が断られたときの文。LANでもルームマッチでも同じ。対戦の2人のどちらが許可していないかは出さない。
    assert_eq!(
        lines(Event::WatchRefused, Lang::Ja),
        (
            vec![
                "この試合は観戦できません（2人のどちらかが観戦を許可していません）。".to_string(),
                "2人にHiganRTool.iniの[spectate]のenableを1にしてもらってください。".to_string()
            ],
            vec![true, true]
        )
    );
    assert_eq!(
        lines(Event::WatchRefused, Lang::En).0,
        [
            "This match cannot be watched (one player does not allow watching).",
            "Ask both players to set [spectate] enable to 1 in HiganRTool.ini."
        ]
    );
    assert_eq!(
        lines(Event::SpectateCodeNoLink, Lang::Ja).0,
        [
            "ホストに接続できませんでした。",
            "同じLANにいるか、ホストのポートが開いているかをチェックしてください。"
        ]
    );
    assert_eq!(
        lines(Event::SpectateCodeExpired, Lang::Ja).0,
        [
            "観戦コードの期限（30分）が切れています。",
            "ホストに新しい観戦コードをコピーしてもらってください。"
        ]
    );
    assert_eq!(
        lines(Event::SpectateCodeExpired, Lang::En).0[0],
        "The watch code has expired (30 min)."
    );
    const COPY_KEY: Tx = Tx {
        ja: "Ctrl+C",
        en: "Ctrl+C",
    };
    for (ev, item) in [
        (Event::SpectateCodeEmpty, T_SPECTATE_CODE_PASTE),
        (Event::SpectateCodeBroken, T_SPECTATE_CODE_PASTE),
        // ホストは観戦コードをCtrl+Cでコピーする。メニューに項目はないのでキーの名前を出す。
        (Event::SpectateCodeWrongKind, COPY_KEY),
        (Event::SpectateCodeClipWrite, COPY_KEY),
    ] {
        for lang in Lang::ALL {
            let (l, w) = lines(ev, lang);
            assert_eq!(l.len(), 2, "{ev:?}");
            assert!(w.iter().all(|x| *x), "{ev:?} が断りの色でない");
            assert!(l[1].contains(item.get(lang)), "{ev:?} {lang:?}: {l:?}");
        }
    }
    // 接続しに行った後の失敗だけを左上に残す。貼った直後の断りはメニューの中で読めるため。
    assert!(Event::SpectateCodeNoLink.is_room_trouble());
    assert!(Event::SpectateCodeExpired.is_room_trouble());
    assert!(!Event::SpectateCodeBroken.is_room_trouble());
    assert!(!Event::SpectateCodeCopied.is_room_trouble());
    // イベントの番号はアトミック変数で渡す。前からある番号と取り違えないように新しいイベントは末尾に足す。
    assert_eq!(Event::SpectateCodeCopied.code(), 46);
    assert_eq!(Event::from_code(52), Event::SpectateCodeExpired);
}

#[test]
fn a_paste_shows_how_many_characters_arrived_and_why_it_was_refused() {
    let mut d = Driver::new();
    let mut n = quiet();
    n.event = Event::Short;
    n.paste_len = 7;
    d.note = n;
    let t = d.text();
    assert!(
        t.contains(&"貼り付けたコードの文字数 7 文字".to_string()),
        "{t:?}"
    );
    assert!(t.iter().any(|l| l.contains("短すぎます")), "{t:?}");
    let mut troubles = 0;
    for ev in EVENTS {
        let mut n = quiet();
        n.event = ev;
        n.paste_len = 100;
        let mut out = [LineBuf::new(); STATUS_ROWS];
        let mut w = [false; STATUS_ROWS];
        let k = event_lines(&n, Lang::Ja, &mut out, &mut w);
        if ev.is_trouble() {
            troubles += 1;
            assert!(k >= 2, "{ev:?} の文が {k} 行");
            assert!(w[..k].iter().all(|x| *x), "{ev:?} が断りの色でない");
        }
        if ev == Event::None {
            assert_eq!(k, 0);
        }
    }
    // 断り・失敗のイベント（`is_trouble`）の数。足したら`EVENTS`と合わせて直す。
    assert_eq!(
        troubles, 50,
        "断り・失敗の出来事の数（増減したら文を見直す）"
    );
    let name = sanitize_name("テスト名".as_bytes(), |c| c != '名');
    let mut n = quiet();
    n.event = Event::ReplyMade;
    n.state = CodeState::Replied;
    n.paste_len = 100;
    n.name = name;
    d.note = n;
    let t = d.text();
    assert!(
        t.contains(&"相手「テスト?」のコードを読みました。".to_string()),
        "{t:?}"
    );
    assert!(t.contains(&"貼り付けたコードの文字数 100 文字".to_string()));
}

#[test]
fn corner_lines_show_waiting_and_connected() {
    let mut out = [LineBuf::new(); 2];
    let mut st = [RowStyle::Normal; 2];
    assert_eq!(
        corner_lines(
            Conn::Waiting,
            &quiet(),
            0,
            None,
            Lang::Ja,
            &mut out,
            &mut st
        ),
        0
    );
    let n = corner_lines(
        Conn::Waiting,
        &made_note(),
        1_000_000,
        None,
        Lang::Ja,
        &mut out,
        &mut st,
    );
    assert_eq!(
        n, 1,
        "待っている間は 1 行だけ（次にすることの 2 行目は出さない）"
    );
    assert_eq!(out[0].as_str(), "接続コードで待機中 0:42 残り 29:18");
    assert!(out[1].is_empty());
    assert!(corner_is_band(Conn::Waiting, &made_note(), None));
    let conn = Conn::Connected {
        seat: Seat::P1,
        host: true,
        shape: Some((Mode::Rollback, 1)),
        watch_off: false,
    };
    let n = corner_lines(conn, &quiet(), 0, None, Lang::Ja, &mut out, &mut st);
    assert_eq!(n, 1);
    assert_eq!(
        out[0].as_str(),
        "接続しました。あなたは1P（ホスト）です。（rollback・delay 1）"
    );
    assert!(out[1].is_empty());
    let conn2 = Conn::Connected {
        seat: Seat::P2,
        host: false,
        shape: Some((Mode::Delay, 3)),
        watch_off: false,
    };
    corner_lines(conn2, &quiet(), 0, None, Lang::Ja, &mut out, &mut st);
    assert_eq!(
        out[0].as_str(),
        "接続しました。あなたは2Pです。（delay方式・delay 3）"
    );
    let conn3 = Conn::Connected {
        seat: Seat::P2,
        host: true,
        shape: Some((Mode::Delay, 2)),
        watch_off: false,
    };
    corner_lines(conn3, &quiet(), 0, None, Lang::Ja, &mut out, &mut st);
    assert_eq!(
        out[0].as_str(),
        "接続しました。あなたは2P（ホスト）です。（delay方式・delay 2）"
    );
    let n = corner_lines(Conn::Ended, &quiet(), 0, None, Lang::Ja, &mut out, &mut st);
    assert_eq!(n, 2);
    assert_eq!(st[0], RowStyle::Warn);
}

#[test]
fn corner_lines_show_found_ready_and_unmatched() {
    let mut out = [LineBuf::new(); 2];
    let mut st = [RowStyle::Normal; 2];
    let found = |ready, left_secs| Conn::Found {
        seat: Seat::P2,
        shape: Some((Mode::Rollback, 1)),
        ready,
        left_secs,
    };
    let n = corner_lines(
        found(false, 599),
        &made_note(),
        0,
        None,
        Lang::Ja,
        &mut out,
        &mut st,
    );
    assert_eq!(n, 2);
    assert_eq!(out[0].as_str(), "相手が見つかりました（閉じるまで 9:59）");
    assert_eq!(out[1].as_str(), "「妖怪 対 妖怪」を選んでください。");
    assert_eq!(st, [RowStyle::Normal, RowStyle::Hint]);
    corner_lines(
        found(true, 61),
        &quiet(),
        0,
        None,
        Lang::Ja,
        &mut out,
        &mut st,
    );
    assert_eq!(
        out[0].as_str(),
        "相手が「妖怪 対 妖怪」を選ぶのを待っています（閉じるまで 1:01）"
    );
    assert_eq!(out[1].as_str(), "やめるときはキャンセルで抜けてください。");
    let n = corner_lines(
        Conn::Unmatched(NoMatch::TimedOut),
        &quiet(),
        0,
        None,
        Lang::Ja,
        &mut out,
        &mut st,
    );
    assert_eq!(n, 2);
    assert_eq!(
        out[0].as_str(),
        "対戦が始まらないまま10分たったので、接続を閉じました。"
    );
    assert_eq!(out[1].as_str(), T_AGAIN.ja);
    assert_eq!(st, [RowStyle::Warn, RowStyle::Warn]);
    let mut m = Menu::new(ini());
    m.open(0);
    let mut rows = MenuRows::new();
    m.render(found(false, 5), &quiet(), 0, &mut rows);
    assert!(
        rows.lines[..rows.len]
            .iter()
            .any(|l| l.as_str() == "相手が見つかりました（閉じるまで 0:05）"),
        "{:?}",
        &rows.lines[..rows.len]
    );
}

#[test]
fn each_unmatched_reason_has_its_own_line_and_fits() {
    for lang in Lang::ALL {
        each_unmatched_reason_has_its_own_line_and_fits_in(lang);
    }
}

fn each_unmatched_reason_has_its_own_line_and_fits_in(lang: Lang) {
    let spec = game_font_spec("");
    let limit = MENU_LIMIT;
    let mut seen = Vec::new();
    for (why, ja, en) in [
        (
            NoMatch::TimedOut,
            "対戦が始まらないまま10分たったので、接続を閉じました。",
            "No match started for 10 min, so the connection was closed.",
        ),
        (
            NoMatch::PeerHasNoGate,
            "相手のHiganRToolが古いか、ゲーム内のメニューを使っていないので接続を閉じました。",
            "Closed: the opponent's HiganRTool is old or not in the game menu.",
        ),
        (
            NoMatch::PeerLeft,
            "相手が対戦を始めないまま抜けたので、接続を閉じました。",
            "The opponent closed the connection before starting.",
        ),
    ] {
        let want = match lang {
            Lang::Ja => ja,
            Lang::En => en,
        };
        let mut out = [LineBuf::new(); 2];
        let mut st = [RowStyle::Normal; 2];
        let n = corner_lines(
            Conn::Unmatched(why),
            &quiet(),
            0,
            None,
            lang,
            &mut out,
            &mut st,
        );
        assert_eq!(n, 2, "{why:?}");
        assert_eq!(out[0].as_str(), want, "{why:?}");
        assert_eq!(out[1].as_str(), T_AGAIN.get(lang), "{why:?}");
        assert_eq!(st, [RowStyle::Warn, RowStyle::Warn], "{why:?}");
        for l in &out {
            let w = crate::ui_layout::text_width(&spec, l.as_str());
            assert!(w <= limit, "{why:?}: {w} 画素 > {limit}（{}）", l.as_str());
            assert!(l.as_str().chars().count() <= crate::overlay::MAX_TEXT);
            for bad in ["READY", "code_side", "offer", "answer", " Z", " X"] {
                assert!(!l.as_str().contains(bad), "{why:?}: {bad}");
            }
        }
        let mut m = Menu::new(ini()).with_lang(lang);
        m.open(0);
        let mut rows = MenuRows::new();
        m.render(Conn::Unmatched(why), &quiet(), 0, &mut rows);
        let lines: Vec<&str> = rows.lines[..rows.len].iter().map(|l| l.as_str()).collect();
        assert!(
            lines.contains(&want) && lines.contains(&T_AGAIN.get(lang)),
            "{lines:?}"
        );
        seen.push(out[0].as_str().to_string());
    }
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 3, "理由の行が重なった");
}

#[test]
fn the_span_matches_the_code_text() {
    for secs in [0u64, 1, 59, 60, 61, 119, 120, 600, 1800, 3599, 3600] {
        let mut l = LineBuf::new();
        push_span(&mut l, Lang::Ja, secs);
        assert_eq!(l.as_str(), crate::code::span_text(secs), "{secs} 秒");
    }
}

#[test]
fn the_menu_treats_found_as_linked() {
    let found = Conn::Found {
        seat: Seat::P1,
        shape: None,
        ready: true,
        left_secs: 100,
    };
    let mut m = Menu::new(ini());
    m.open(0);
    assert!(m.is_open());
    let o = m.tick(&input(0, quiet(), found));
    assert!(o.hold_game);
    assert!(!m.is_open(), "見つかったら閉じ始める");
    m.tick(&input(0, quiet(), found));
    assert!(!m.is_active());
    m.open_confirm(0);
    m.tick(&input(0, quiet(), found));
    assert!(m.is_confirm(), "答える前に閉じない");
    m.tick(&input(UP, quiet(), found));
    m.tick(&input(0, quiet(), found));
    let o = m.tick(&input(Z, quiet(), found));
    assert_eq!(o.answer, Some(Answer::Leave));
    let mut m = Menu::new(ini());
    m.open_confirm(0);
    m.tick(&input(0, quiet(), Conn::Unmatched(NoMatch::TimedOut)));
    assert!(!m.is_confirm());
}

#[test]
fn the_desync_lines_are_the_two_warning_lines_the_user_asked_for() {
    for lang in Lang::ALL {
        the_desync_lines_are_the_two_warning_lines_the_user_asked_for_in(lang);
    }
}

fn the_desync_lines_are_the_two_warning_lines_the_user_asked_for_in(lang: Lang) {
    let spec = game_font_spec("");
    let limit = CORNER_LIMIT;
    let mut out = [LineBuf::new(); 2];
    let mut st = [RowStyle::Normal; 2];
    let n = corner_lines(Conn::Desynced, &quiet(), 0, None, lang, &mut out, &mut st);
    assert_eq!(n, 2);
    let (first, second) = match lang {
        Lang::Ja => (
            "同期がずれたため、試合を終了しました。",
            "zipにしたlogsフォルダを添えて、開発者に伝えてください（Escでメニューへ）。",
        ),
        Lang::En => (
            "Desync detected. This match was stopped.",
            "Post the logs folder as a zip to GitHub Issues (Esc: menu).",
        ),
    };
    assert_eq!(out[0].as_str(), first);
    assert_eq!(out[1].as_str(), second);
    assert_eq!(st, [RowStyle::Warn, RowStyle::Warn]);
    for l in &out {
        let w = crate::ui_layout::text_width(&spec, l.as_str());
        assert!(w <= limit, "{w} 画素 > {limit}（{}）", l.as_str());
    }
    assert!(!corner_is_band(Conn::Desynced, &quiet(), None));
    assert!(!Conn::Desynced.is_end());
    assert!(!Conn::Desynced.is_linked());
    let mut m = Menu::new(ini()).with_lang(lang);
    m.open(0);
    let mut rows = MenuRows::new();
    m.render(Conn::Desynced, &quiet(), 0, &mut rows);
    let texts: Vec<_> = rows.lines[..rows.len].iter().map(LineBuf::as_str).collect();
    assert!(texts.contains(&first), "{texts:?}");
    assert!(texts.contains(&second), "{texts:?}");
}

#[test]
fn the_other_version_lines_name_both_versions_everywhere() {
    for lang in Lang::ALL {
        the_other_version_lines_name_both_versions_everywhere_in(lang);
    }
}

fn the_other_version_lines_name_both_versions_everywhere_in(lang: Lang) {
    let spec = game_font_spec("");
    let limit = MENU_LIMIT;
    for theirs in [0u8, 8] {
        assert_ne!(theirs, PROTO_VER);
        let (want, next) = match lang {
            Lang::Ja => (
                format!(
                    "相手とHiganRToolのバージョンが違います（自分 {PROTO_VER}・相手 {theirs}）。"
                ),
                "相手と同じzipのHiganRToolを使ってください。",
            ),
            Lang::En => (
                format!(
                    "HiganRTool version differs from the opponent (you {PROTO_VER}, them {theirs})."
                ),
                "Use the same HiganRTool zip as your opponent.",
            ),
        };
        let conn = Conn::OtherVersion { theirs };
        assert!(!conn.is_linked());
        let mut out = [LineBuf::new(); 2];
        let mut st = [RowStyle::Normal; 2];
        let n = corner_lines(conn, &quiet(), 0, None, lang, &mut out, &mut st);
        assert_eq!(
            (n, out[0].as_str(), out[1].as_str()),
            (2, want.as_str(), next)
        );
        assert_eq!(st, [RowStyle::Warn, RowStyle::Warn]);
        for l in &out {
            let w = crate::ui_layout::text_width(&spec, l.as_str());
            assert!(w <= limit, "{w} 画素 > {limit}（{}）", l.as_str());
            for bad in ["proto_", "PROTO", "HELLO", "READY", " Z", " X"] {
                assert!(!l.as_str().contains(bad), "{bad}");
            }
        }
        let mut m = Menu::new(ini()).with_lang(lang);
        m.open(0);
        let mut rows = MenuRows::new();
        m.render(conn, &quiet(), 0, &mut rows);
        let lines: Vec<&str> = rows.lines[..rows.len].iter().map(|l| l.as_str()).collect();
        assert!(
            lines.contains(&want.as_str()) && lines.contains(&next),
            "{lines:?}"
        );
        let mut note = made_note();
        note.event = Event::OtherVersion;
        note.peer_ver = theirs;
        let note = Note::from_words(&note.to_words());
        assert_eq!(
            note.peer_ver, theirs,
            "状態の入れ物の往復で相手のバージョンが落ちた"
        );
        let mut m = Menu::new(ini()).with_lang(lang);
        m.open(0);
        let mut rows = MenuRows::new();
        m.render(Conn::Waiting, &note, 1_000_000, &mut rows);
        let lines: Vec<&str> = rows.lines[..rows.len].iter().map(|l| l.as_str()).collect();
        assert!(
            lines.contains(&want.as_str()) && lines.contains(&next),
            "{lines:?}"
        );
        assert_eq!(
            other_version_text_in(lang, PROTO_VER, theirs),
            format!("{want}{next}")
        );
        if lang == Lang::Ja {
            assert_eq!(
                other_version_text(PROTO_VER, theirs),
                format!("{want}{next}")
            );
        }
    }
}

#[test]
fn times_clamp_a_clock_that_went_backwards() {
    let n = Note {
        since: 5_000,
        ..Note::default()
    };
    assert_eq!(times(&n, 5_042), (42, DEFAULT_TTL_SECS - 42));
    assert_eq!(
        times(&n, 5_000 + DEFAULT_TTL_SECS + 10),
        (DEFAULT_TTL_SECS + 10, 0)
    );
    assert_eq!(times(&n, 100), (0, DEFAULT_TTL_SECS), "時計が戻った");
}

#[test]
fn corner_lines_fit_the_screen_in_both_languages() {
    let game = game_font_spec("");
    let plain = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    let limit = CORNER_LIMIT;
    let menu_limit = MENU_LIMIT;
    let mut checked = 0u32;
    let conns = [
        Conn::Waiting,
        Conn::Ended,
        Conn::Finished,
        Conn::Connected {
            seat: Seat::P2,
            host: true,
            shape: Some((Mode::Rollback, 8)),
            watch_off: false,
        },
        Conn::Connected {
            seat: Seat::P2,
            host: true,
            shape: Some((Mode::Delay, 8)),
            watch_off: false,
        },
        Conn::Found {
            seat: Seat::P2,
            shape: None,
            ready: true,
            left_secs: 599,
        },
        Conn::Found {
            seat: Seat::P1,
            shape: None,
            ready: false,
            left_secs: 599,
        },
        Conn::Unmatched(NoMatch::TimedOut),
        Conn::Unmatched(NoMatch::PeerHasNoGate),
        Conn::Unmatched(NoMatch::PeerLeft),
        Conn::OtherVersion { theirs: 255 },
        Conn::OtherBuild {
            theirs: 404_000 << 8,
        },
        Conn::OtherBuild { theirs: 0 },
        Conn::Desynced,
    ];
    for lang in Lang::ALL {
        // 配布するバージョンでは自分も相手も日付と時刻（20261008-2100の形）を出す。いちばん長い組み合わせの幅を直接測る。
        let mut line = LineBuf::new();
        for (mine, theirs) in [
            (404_000 << 8, 405_000 << 8),
            (404_000 << 8, (404_000 << 8) | 1),
            (404_000 << 8, 0),
            (0, 404_000 << 8),
        ] {
            other_build_line(&mut line, lang, mine, theirs);
            let w = crate::ui_layout::text_width(&game, line.as_str());
            assert!(
                w <= limit,
                "{lang:?}: 「{}」{w} 画素 > {limit}",
                line.as_str()
            );
        }
        for conn in conns {
            for (ev, st) in EVENTS.into_iter().flat_map(|e| ALL_STATES.map(|s| (e, s))) {
                let mut note = made_note();
                note.event = ev;
                note.state = st;
                note.name = sanitize_name(&[b'W'; 32], |_| true);
                note.room = sanitize_room(&"W".repeat(40), |_| true);
                note.retry_secs = u16::MAX;
                note.since = 1_000_000 - 86_399;
                let mut out = [LineBuf::new(); 2];
                let mut sty = [RowStyle::Normal; 2];
                let n = corner_lines(conn, &note, 1_000_000, None, lang, &mut out, &mut sty);
                let mut m = Menu::new(ini()).with_lang(lang);
                m.open(0);
                let mut rows = MenuRows::new();
                m.render(conn, &note, 1_000_000, &mut rows);
                for l in &rows.lines[..rows.len] {
                    // 行が`LINE_BYTES`のバッファに収まらず途中で切れていないかを見る。切れるのは満杯のときだけ。
                    assert!(
                        l.as_str().len() + 4 <= LINE_BYTES,
                        "{lang:?}: 「{}」",
                        l.as_str()
                    );
                    let w = crate::ui_layout::text_width(&game, l.as_str());
                    assert!(
                        w <= menu_limit,
                        "{lang:?} {conn:?} {ev:?}: メニューの「{}」{w} 画素 > {menu_limit}",
                        l.as_str()
                    );
                    checked += 1;
                }
                let band = corner_is_band(conn, &note, None);
                for l in &out[..n] {
                    let s = l.as_str();
                    assert!(s.len() + 4 <= LINE_BYTES, "{lang:?}: 「{s}」");
                    if band {
                        let w = crate::ui_layout::text_width_plain(&plain, s);
                        assert!(
                            w <= crate::ui_layout::HUD_TEXT_MAX_W,
                            "{lang:?} 帯の行「{s}」{w} 画素"
                        );
                    } else {
                        let w = crate::ui_layout::text_width(&game, s);
                        assert!(
                            w <= limit,
                            "{lang:?} {conn:?} {ev:?}: 「{s}」{w} 画素 > {limit}"
                        );
                    }
                    checked += 1;
                }
            }
        }
    }
    assert!(checked > 2_000, "見た行 {checked}");
}
