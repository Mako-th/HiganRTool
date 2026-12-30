//! 止まったときの案内の検査。

use super::status::CORNER_LIMIT;
use super::*;

fn restarts(count: u32, why: FailReason) -> Restarts {
    Restarts {
        count,
        last: Some((why, crate::handshake::Restart::Fresh)),
    }
}

fn stall_of(why: StallWhy, fail: FailKind) -> Stall {
    Stall { why, fail }
}

const ALL_FAILS: [FailKind; 4] = [
    FailKind::Unknown,
    FailKind::PeerSymmetricNoUpnp,
    FailKind::OwnSymmetric,
    FailKind::BothSymmetric,
];

/// 接続できなかったときの日本語の文。行の区切りも文字も決まった文面のとおりに書く。最後の行にREADMEの項の番号が入る。
fn want_fail_ja(fail: FailKind) -> Vec<&'static str> {
    match fail {
        FailKind::Unknown => vec![
            "接続失敗：",
            "不明な原因で相手からのUDPパケットが届きません。",
            "iniをdetail=1にして再度試し、zipにしたlogsフォルダを添えて開発者に伝えてください。",
            "（README「接続できないとき」1）",
        ],
        FailKind::PeerSymmetricNoUpnp => vec![
            "接続失敗：",
            "相手がシンメトリックNATであり、こちらはUPnPが使用不可です。",
            "ルーターのUPnPをオンにするか、ポート開放してください。",
            "（README「接続できないとき」2）",
        ],
        FailKind::OwnSymmetric => vec![
            "接続失敗：",
            "こちらがシンメトリックNATです。",
            "相手側のポート開放が必要です。",
            "相手もシンメトリックNATなら通信できません。",
            "（README「接続できないとき」3）",
        ],
        FailKind::BothSymmetric => vec![
            "接続不可：",
            "こちらも相手もシンメトリックNATのため、直接接続できません。",
            "（README「接続できないとき」4）",
        ],
    }
}

fn want_fail_en(fail: FailKind) -> Vec<&'static str> {
    match fail {
        FailKind::Unknown => vec![
            "Connection failed:",
            "UDP packets from the opponent do not arrive (unknown cause).",
            "Set detail=1 in the ini, retry and post zipped logs to GitHub Issues.",
            "(README \"When you cannot connect\" 1)",
        ],
        FailKind::PeerSymmetricNoUpnp => vec![
            "Connection failed:",
            "The opponent is on a symmetric NAT and UPnP is unavailable here.",
            "Turn on UPnP on your router, or open a port.",
            "(README \"When you cannot connect\" 2)",
        ],
        FailKind::OwnSymmetric => vec![
            "Connection failed:",
            "Your network is a symmetric NAT.",
            "The opponent needs to open a port.",
            "If the opponent is also on a symmetric NAT, you cannot connect.",
            "(README \"When you cannot connect\" 3)",
        ],
        FailKind::BothSymmetric => vec![
            "Cannot connect:",
            "Both sides are symmetric NATs, so a direct connection is impossible.",
            "(README \"When you cannot connect\" 4)",
        ],
    }
}

/// `stall_block`を呼んで、出た行を取り出す。
fn block(
    note: &Note,
    stall: Option<Stall>,
    lang: Lang,
) -> (usize, [LineBuf; STALL_ROWS], [RowStyle; STALL_ROWS]) {
    let mut out = [LineBuf::new(); STALL_ROWS];
    let mut sty = [RowStyle::Normal; STALL_ROWS];
    let n = stall_block(
        Conn::Waiting,
        note,
        1_000_000,
        stall,
        lang,
        &mut out,
        &mut sty,
    );
    (n, out, sty)
}

#[test]
fn a_stall_needs_one_restart_and_maps_each_reason() {
    use crate::handshake::Restart;
    assert_eq!(
        Stall::from_restarts(Restarts::default(), FailKind::Unknown),
        None,
        "作り直し 0 回"
    );
    assert_eq!(
        Stall::from_restarts(
            Restarts {
                count: 0,
                last: Some((FailReason::NoHandshake, Restart::Fresh)),
            },
            FailKind::Unknown
        ),
        None,
        "count が 0 なら last があっても出さない"
    );
    assert_eq!(
        Stall::from_restarts(
            Restarts {
                count: 1,
                last: None
            },
            FailKind::Unknown
        ),
        None,
        "理由が無ければ出さない（count だけでは出さない）"
    );
    for (why, want) in [
        (FailReason::NothingReceived, StallWhy::NothingReceived),
        (FailReason::SameNonce, StallWhy::NothingReceived),
        (FailReason::NoHandshake, StallWhy::NoHandshake),
    ] {
        for count in [1, 2, 30] {
            for fail in ALL_FAILS {
                assert_eq!(
                    Stall::from_restarts(restarts(count, why), fail),
                    Some(stall_of(want, fail)),
                    "{why:?} {count} 回 {fail:?}"
                );
            }
        }
    }
    assert_eq!(
        Stall::from_restarts(
            Restarts {
                count: 1,
                last: Some((FailReason::NoHandshake, Restart::Resume)),
            },
            FailKind::Unknown
        ),
        Some(stall_of(StallWhy::NoHandshake, FailKind::Unknown)),
        "Resume の作り直しも Fresh と同じに変換する"
    );
    assert_eq!(
        Stall::from_restarts(
            restarts(1, FailReason::OtherVersion { theirs: 1 }),
            FailKind::Unknown
        ),
        None,
        "バージョン違いは今の Conn::OtherVersion の行のまま"
    );
}

#[test]
fn only_both_symmetric_is_predicted_before_any_restart() {
    for fail in ALL_FAILS {
        let want = (fail == FailKind::BothSymmetric)
            .then_some(stall_of(StallWhy::Predicted, FailKind::BothSymmetric));
        assert_eq!(Stall::predicted(fail), want, "{fail:?}");
    }
}

#[test]
fn a_stalled_wait_shows_the_chosen_text_for_each_kind_and_route() {
    let code = made_note();
    let room = room_note(CodeState::RoomLinking, Event::RoomPeer);
    let mut checked = 0;
    for (lang, want_of) in [
        (Lang::Ja, want_fail_ja as fn(FailKind) -> Vec<&'static str>),
        (Lang::En, want_fail_en),
    ] {
        for note in [
            Note {
                state: CodeState::Replied,
                ..code
            },
            Note {
                state: CodeState::Linking,
                ..code
            },
            room,
        ] {
            for fail in ALL_FAILS {
                // 相手から1通も届かないときと接続できないと予告するときはネットワーク種別で選んだ文を出す。
                // 相手から届いているとき（NoHandshake）もネットワーク種別が分かっていれば同じ文。
                let mut whys = vec![StallWhy::NothingReceived, StallWhy::NoHandshake];
                if fail == FailKind::BothSymmetric {
                    whys.push(StallWhy::Predicted);
                }
                for why in whys {
                    if why == StallWhy::NoHandshake && fail == FailKind::Unknown {
                        continue; // この組み合わせは別の3行。下の検査で見る
                    }
                    let st = stall_of(why, fail);
                    let (n, out, sty) = block(&note, Some(st), lang);
                    let want = want_of(fail);
                    assert_eq!(n, want.len(), "{lang:?} {:?} {st:?}", note.state);
                    for (i, w) in want.iter().enumerate() {
                        assert_eq!(out[i].as_str(), *w, "{lang:?} {:?} {st:?}", note.state);
                    }
                    for l in &out[n..] {
                        assert_eq!(l.as_str(), "", "余った行は空");
                    }
                    assert!(sty[..n].iter().all(|s| *s == RowStyle::Warn));
                    assert!(!corner_is_band(Conn::Waiting, &note, Some(st)));
                    checked += 1;
                }
            }
        }
    }
    assert_eq!(checked, 2 * 3 * (1 + 2 + 2 + 3));
}

#[test]
fn the_japanese_texts_are_the_decided_wording() {
    // 製品の文（`fail_block`）の行を「／」でつなぎ、決まった4通りの文と比べる。
    let joined = |f: FailKind| {
        let mut out = [LineBuf::new(); STALL_ROWS];
        let n = fail_block(&mut out, Lang::Ja, f);
        out[..n]
            .iter()
            .map(LineBuf::as_str)
            .collect::<Vec<_>>()
            .join("／")
    };
    assert_eq!(
        joined(FailKind::Unknown),
        "接続失敗：／不明な原因で相手からのUDPパケットが届きません。／iniをdetail=1にして再度試し、zipにしたlogsフォルダを添えて開発者に伝えてください。／（README「接続できないとき」1）"
    );
    assert_eq!(
        joined(FailKind::PeerSymmetricNoUpnp),
        "接続失敗：／相手がシンメトリックNATであり、こちらはUPnPが使用不可です。／ルーターのUPnPをオンにするか、ポート開放してください。／（README「接続できないとき」2）"
    );
    assert_eq!(
        joined(FailKind::OwnSymmetric),
        "接続失敗：／こちらがシンメトリックNATです。／相手側のポート開放が必要です。／相手もシンメトリックNATなら通信できません。／（README「接続できないとき」3）"
    );
    assert_eq!(
        joined(FailKind::BothSymmetric),
        "接続不可：／こちらも相手もシンメトリックNATのため、直接接続できません。／（README「接続できないとき」4）"
    );
}

#[test]
fn handshake_stalls_with_no_known_cause_show_three_lines() {
    let code = made_note();
    let room = room_note(CodeState::RoomLinking, Event::RoomPeer);
    const CODE_NEXT: &str = "2人とも待機をやめ、片方が新しいコードを作って、すぐ送ってください。";
    const ROOM_NEXT: &str = "待機をやめ、「接続コード」の「対戦コード作成」に切り替えてください。";
    const NO_HS: &str = "相手からパケットは届いていますが、接続できません（待機時間 ";
    const REF: &str = "（README「接続できないとき」5）";
    let st = Some(stall_of(StallWhy::NoHandshake, FailKind::Unknown));
    for state in [CodeState::Replied, CodeState::Linking] {
        let n = Note { state, ..code };
        let (k, out, sty) = block(&n, st, Lang::Ja);
        assert_eq!(k, 3, "{state:?}");
        assert_eq!(out[0].as_str(), format!("{NO_HS}0:42・残り 29:18）"));
        assert_eq!(out[1].as_str(), CODE_NEXT);
        assert_eq!(out[2].as_str(), REF);
        assert_eq!(sty[..3], [RowStyle::Warn; 3]);
        assert!(out[3..].iter().all(|l| l.as_str().is_empty()));
        assert!(!corner_is_band(Conn::Waiting, &n, st));
    }
    let (k, out, _) = block(&room, st, Lang::Ja);
    assert_eq!(k, 3);
    assert_eq!(out[0].as_str(), format!("{NO_HS}9:12）"));
    assert!(
        !out[0].as_str().contains("残り"),
        "ルームの経路に残りは無い"
    );
    assert_eq!(out[1].as_str(), ROOM_NEXT);
    assert_eq!(out[2].as_str(), REF);
    let (_, out, _) = block(&room, st, Lang::En);
    assert_eq!(out[2].as_str(), "(README \"When you cannot connect\" 5)");
    let random = Note {
        random: true,
        ..room
    };
    let (_, out, _) = block(&random, st, Lang::Ja);
    assert_eq!(
        out[1].as_str(),
        "待機をやめ、「ランダムマッチ」を選び直してください。"
    );
    // 待った時間と残り時間の両方を出す。
    let n = Note {
        state: CodeState::Linking,
        since: 1_000_000 - 600,
        ..code
    };
    let (_, out, _) = block(&n, st, Lang::Ja);
    assert_eq!(out[0].as_str(), format!("{NO_HS}10:00・残り 20:00）"));
    // いちばん長い時計の組み合わせでも左上の行の幅（`CORNER_LIMIT`）に収まる。
    let game = game_font_spec("");
    let n = Note {
        state: CodeState::Linking,
        since: 1_000_000 - 86_399,
        ..code
    };
    for lang in Lang::ALL {
        let (k, out, _) = block(&n, st, lang);
        for l in &out[..k] {
            let w = crate::ui_layout::text_width(&game, l.as_str());
            assert!(w <= CORNER_LIMIT, "{lang:?}: 「{}」{w} 画素", l.as_str());
        }
    }
}

#[test]
fn the_stall_block_stays_out_of_the_way_while_offering_or_room_waiting() {
    let st = Some(stall_of(StallWhy::NothingReceived, FailKind::OwnSymmetric));
    for note in [
        made_note(),
        room_note(CodeState::RoomWaiting, Event::RoomPeer),
    ] {
        let (k, _, _) = block(&note, st, Lang::Ja);
        assert_eq!(k, 0, "{:?}", note.state);
        let mut a = [LineBuf::new(); 2];
        let mut sa = [RowStyle::Normal; 2];
        let mut b = [LineBuf::new(); 2];
        let mut sb = [RowStyle::Normal; 2];
        let ka = corner_lines(
            Conn::Waiting,
            &note,
            1_000_000,
            st,
            Lang::Ja,
            &mut a,
            &mut sa,
        );
        let kb = corner_lines(
            Conn::Waiting,
            &note,
            1_000_000,
            None,
            Lang::Ja,
            &mut b,
            &mut sb,
        );
        assert_eq!(ka, 1, "{:?}", note.state);
        assert_eq!((ka, a, sa), (kb, b, sb), "{:?}", note.state);
        assert!(corner_is_band(Conn::Waiting, &note, st), "{:?}", note.state);
    }
}

#[test]
fn cancelling_tells_how_to_wait_again_on_the_same_route() {
    for (ev, item) in [
        (Event::Cancelled, T_CREATE),
        (Event::RoomCancelled, T_ROOM),
        (Event::RandomCancelled, T_RANDOM),
    ] {
        for lang in [Lang::Ja, Lang::En] {
            let n = Note {
                state: CodeState::Idle,
                event: ev,
                ..made_note()
            };
            let mut out: [LineBuf; 4] = Default::default();
            let mut warn = [false; 4];
            assert_eq!(event_lines(&n, lang, &mut out, &mut warn), 2, "{ev:?}");
            assert_eq!(out[0].as_str(), T_CANCELLED.get(lang));
            assert!(out[1].as_str().contains(item.get(lang)), "{ev:?}");
            assert!(!ev.is_trouble() && !ev.is_room_trouble());
        }
    }
}

#[test]
fn the_stall_block_goes_away_when_the_wait_ends() {
    let st = Some(stall_of(StallWhy::NothingReceived, FailKind::Unknown));
    let mut out = [LineBuf::new(); 2];
    let mut sty = [RowStyle::Normal; 2];
    for state in [CodeState::Idle, CodeState::RoomJoining] {
        let n = Note {
            state,
            event: Event::Cancelled,
            ..made_note()
        };
        assert_eq!(block(&n, st, Lang::Ja).0, 0, "{state:?}");
        let k = corner_lines(
            Conn::Waiting,
            &n,
            1_000_000,
            st,
            Lang::Ja,
            &mut out,
            &mut sty,
        );
        let want = corner_lines(
            Conn::Waiting,
            &n,
            1_000_000,
            None,
            Lang::Ja,
            &mut out,
            &mut sty,
        );
        assert_eq!(k, want, "{state:?}");
        assert!(!corner_is_band(Conn::Waiting, &n, st), "{state:?}");
    }
    let n = Note {
        state: CodeState::Linking,
        ..made_note()
    };
    for conn in [
        Conn::Connected {
            seat: Seat::P1,
            host: true,
            shape: Some((Mode::Rollback, 1)),
            watch_off: false,
        },
        Conn::Found {
            seat: Seat::P2,
            shape: None,
            ready: false,
            left_secs: 599,
        },
        Conn::Ended,
        Conn::Finished,
        Conn::OtherVersion { theirs: 1 },
    ] {
        let mut b = [LineBuf::new(); STALL_ROWS];
        let mut bs = [RowStyle::Normal; STALL_ROWS];
        assert_eq!(
            stall_block(conn, &n, 1_000_000, st, Lang::Ja, &mut b, &mut bs),
            0,
            "{conn:?}"
        );
        let with = corner_lines(conn, &n, 1_000_000, st, Lang::Ja, &mut out, &mut sty);
        let first = (out[0], out[1], sty);
        let without = corner_lines(conn, &n, 1_000_000, None, Lang::Ja, &mut out, &mut sty);
        assert_eq!(with, without, "{conn:?}");
        assert_eq!(first, (out[0], out[1], sty), "{conn:?}");
        assert!(!corner_is_band(conn, &n, st), "{conn:?}");
    }
}

#[test]
fn the_stall_block_fits_the_screen_and_uses_known_glyphs() {
    let game = game_font_spec("");
    let glyphs = ui_glyphs();
    // 左上の行はゲームの文字で描く（`net_ui::draw_board`）。画面の幅から左右の余白を引いた幅に収める。
    let limit = CORNER_LIMIT;
    let mut checked = 0u32;
    let mut widest = (0u32, String::new());
    for lang in Lang::ALL {
        for (state, ago) in [
            (CodeState::Linking, 86_399),
            (CodeState::Replied, 0),
            (CodeState::RoomLinking, 1_000_000),
        ] {
            for why in [StallWhy::NothingReceived, StallWhy::NoHandshake] {
                for fail in ALL_FAILS {
                    let mut note = made_note();
                    note.state = state;
                    note.since = 1_000_000u32.wrapping_sub(ago);
                    let (n, out, _) = block(&note, Some(stall_of(why, fail)), lang);
                    assert!((3..=STALL_ROWS).contains(&n), "{n}");
                    for l in &out[..n] {
                        let s = l.as_str();
                        let w = crate::ui_layout::text_width(&game, s);
                        if w > widest.0 {
                            widest = (w, s.to_string());
                        }
                        assert!(w <= limit, "{lang:?}: 「{s}」{w} 画素 > {limit}");
                        assert!(s.len() + 4 <= LINE_BYTES, "{lang:?}: 「{s}」");
                        assert!(s.chars().count() <= crate::overlay::MAX_TEXT, "{s}");
                        for c in s.chars() {
                            assert!(glyphs.contains(&c), "文字の表に無い文字 {c:?}（{s}）");
                        }
                        checked += 1;
                    }
                }
            }
        }
    }
    assert!(checked > 100, "{checked}");
    assert!(widest.0 > 0, "{widest:?}");
}
