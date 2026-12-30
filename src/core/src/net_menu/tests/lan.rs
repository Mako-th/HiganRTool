//! LANの項目とアドレスの行の検査。

use super::status::MENU_LIMIT;
use super::*;

// ---- LAN ----

fn lan_note(state: CodeState, event: Event) -> Note {
    Note {
        seq: 1,
        state,
        event,
        since: 1_000_000 - 42,
        lan_ips: {
            let mut a = [[0; 4]; LAN_IPS_MAX];
            a[0] = [192, 168, 0, 10];
            a[1] = [192, 168, 0, 20];
            a
        },
        lan_n: 2,
        lan_port: 17723,
        name: sanitize_name(b"peer", |_| true),
        ..Note::default()
    }
}

#[test]
fn the_lan_rows_send_the_host_order_at_once_and_ask_for_an_address_for_the_others() {
    let mut d = Driver::new();
    d.cursor_to(Item::LanHost);
    d.tap(Z);
    assert_eq!(d.cmds, vec![Cmd::LanHost]);
    assert!(!d.m.wants_text(), "ホストはアドレスを打たない");
    for (item, cmd_of, title) in [
        (
            Item::LanClient,
            (|a| Cmd::LanClient(a)) as fn(LanAddr) -> Cmd,
            "LAN ─ クライアント",
        ),
        (Item::LanWatch, |a| Cmd::LanWatch(a), "LAN ─ 観戦"),
    ] {
        let mut d = Driver::new();
        d.cursor_to(item);
        d.tap(Z);
        assert!(d.m.wants_text(), "{item:?}");
        assert_eq!(d.cmds, vec![], "入力を経ずに指示が出た");
        let t = d.text();
        assert_eq!(t[0], title, "{t:?}");
        assert_eq!(d.input_line(), "ホストのアドレス: |");
        assert_eq!(t.last().unwrap(), T_LAN_ADDR_KEYS.ja);
        // 空・形の誤り・使えないポート・LANの外のアドレスは断る。入力の画面に留まって理由を出す。
        let out = d.tick_text(0, ENTER);
        assert_eq!((out.cmd, d.m.wants_text()), (None, true));
        assert!(d.text().iter().any(|l| l == T_LAN_ADDR_EMPTY.ja));
        for (typed, why) in [
            ("192.168.0", T_LAN_ADDR_FORM.ja),
            ("192.168.0.2:0", T_LAN_ADDR_PORT.ja),
            ("8.8.8.8", T_LAN_ADDR_NOT_LAN.ja),
        ] {
            d.tick_text(0, "\u{8}".repeat(TEXT_PER_TICK).as_str());
            d.tick_text(0, typed);
            let out = d.tick_text(0, ENTER);
            assert_eq!(out.cmd, None, "{typed}");
            assert!(d.text().iter().any(|l| l == why), "{typed}: {:?}", d.text());
            assert!(d.m.wants_text());
        }
        // 使えない文字を打つと知らせを出す。次の文字を打つと断りは消える。
        d.tick_text(0, "x");
        assert!(d.text().iter().any(|l| l == T_LAN_ADDR_DROPPED.ja));
        d.tick_text(0, "\u{8}".repeat(TEXT_PER_TICK).as_str());
        // 1 tickに受ける文字は`TEXT_PER_TICK`単位までなので2回に分ける。
        d.tick_text(0, "192.168.0.2:1900");
        d.tick_text(0, "0");
        assert!(!d.text().iter().any(|l| l == T_LAN_ADDR_PORT.ja));
        let out = d.tick_text(0, ENTER);
        let want = cmd_of(LanAddr {
            ip: core::net::Ipv4Addr::new(192, 168, 0, 2),
            port: 19000,
        });
        assert_eq!(out.cmd, Some(want));
        assert!(!d.m.wants_text() && d.m.is_active());
        // 次に開いた入力の初めの値はいま決定したアドレスになる。
        d.idle(3);
        d.cursor_to(item);
        d.tap(Z);
        assert_eq!(d.input_line(), "ホストのアドレス: 192.168.0.2:19000|");
    }
}

#[test]
fn the_address_input_starts_from_the_remembered_address_and_esc_leaves_it_alone() {
    let mut d = Driver::new();
    d.m =
        Menu::new(ini()).with_lan_addr(crate::lan_addr::parse("10.0.0.5:19001").unwrap().to_buf());
    d.m.open(0);
    d.cursor_to(Item::LanClient);
    d.tap(Z);
    assert_eq!(d.input_line(), "ホストのアドレス: 10.0.0.5:19001|");
    d.tick_text(ESC, "");
    d.idle(3);
    assert_eq!(d.m.state, State::Open);
    assert_eq!(d.cmds, vec![]);
    let mut d = Driver::new();
    d.m = Menu::new(ini()).with_lan_addr(AddrBuf::new());
    d.m.open(0);
    d.cursor_to(Item::LanWatch);
    d.tap(Z);
    assert_eq!(
        d.input_line(),
        "ホストのアドレス: |",
        "決まりの外の値は空から"
    );
}

fn vpn_set_of(nets: &[(&str, u8)]) -> VpnSet {
    VpnSet::from_nets(
        nets.iter()
            .map(|(a, p)| crate::vpn_net::Net4::new(a.parse().unwrap(), *p).unwrap()),
    )
}

/// VPNのネットワークの外のアドレスを断る文は、VPNを設定していないときと同じ「LANのものではありません」。
/// `wants_lan_addr`がtrueになるのはアドレスの入力中だけ。ルーム名と名前の入力ではfalse。
#[test]
fn the_address_input_takes_a_vpn_address_only_inside_the_set_network() {
    for item in [Item::LanClient, Item::LanWatch] {
        let mut d = Driver::new();
        assert!(!d.m.wants_lan_addr());
        d.cursor_to(item);
        d.tap(Z);
        assert!(d.m.wants_lan_addr() && d.m.wants_text(), "{item:?}");
        let enter = |d: &mut Driver, typed: &str| {
            d.tick_text(0, "\u{8}".repeat(TEXT_PER_TICK).as_str());
            d.tick_text(0, typed);
            d.tick_text(0, ENTER)
        };
        // VPNのネットワークを設定する前はLANの外として断る。
        let out = enter(&mut d, "26.12.34.56");
        assert_eq!(out.cmd, None);
        assert!(d.text().iter().any(|l| l == T_LAN_ADDR_NOT_LAN.ja));
        d.m.set_vpn(vpn_set_of(&[("26.1.2.3", 8)]));
        for outside in ["27.0.0.1", "26.255.255.255", "26.0.0.0", "8.8.8.8"] {
            let out = enter(&mut d, outside);
            assert_eq!(out.cmd, None, "{outside}");
            assert!(
                d.text().iter().any(|l| l == T_LAN_ADDR_NOT_LAN.ja),
                "{outside}"
            );
            assert!(d.m.wants_lan_addr());
        }
        let out = enter(&mut d, "26.12.34.56:1900");
        let addr = LanAddr {
            ip: core::net::Ipv4Addr::new(26, 12, 34, 56),
            port: 1900,
        };
        let want = if item == Item::LanClient {
            Cmd::LanClient(addr)
        } else {
            Cmd::LanWatch(addr)
        };
        assert_eq!(out.cmd, Some(want), "{item:?}");
        assert!(!d.m.wants_lan_addr());
    }
    // 名前の入力はLANのアドレスの入力ではない。
    let d = open_name_input("Alice");
    assert!(d.m.wants_text() && !d.m.wants_lan_addr());
}

#[test]
fn the_lan_address_rows_name_the_vpn_tool_of_that_address_in_both_layouts_and_languages() {
    // アドレスの番号とツールの番号（1 = Radmin、2 = Hamachi、3 = ZeroTier）が一致しない並びにする。取り違えると表示が変わる。
    let tools = [
        None,
        Some(VpnTool::ZeroTier),
        Some(VpnTool::Radmin),
        Some(VpnTool::Hamachi),
        None,
    ];
    let mut note = lan_waiting_with(5);
    note.lan_tools[..5].copy_from_slice(&tools);
    assert_eq!(Note::from_words(&note.to_words()), note);
    for (lang, label) in [
        (
            Lang::Ja,
            ["", "（ZeroTier）", "（Radmin）", "（Hamachi）", ""],
        ),
        (Lang::En, ["", " (ZeroTier)", " (Radmin)", " (Hamachi)", ""]),
    ] {
        let mut d = name_driver("Alice");
        d.m.lang = lang;
        // 5つのときはスクロールの形。先頭の3つが見え、↓で残りが見える。
        d.note = note;
        let at = |n: usize| format!("192.168.0.{}:17723{}", n + 1, label[n]);
        let t = d.text();
        let from = t.iter().position(|l| l == T_LAN_WAITING.get(lang)).unwrap();
        for n in 0..3 {
            assert_eq!(t[from + 2 + n], format!("  {}", at(n)), "{lang:?} {n}");
        }
        // 3つ以下のときはスクロールしない形。
        let mut three = note;
        three.lan_n = 3;
        d.note = three;
        let t = d.text();
        let from = t.iter().position(|l| l == T_LAN_WAITING.get(lang)).unwrap();
        for n in 0..3 {
            assert_eq!(t[from + 1 + n], format!("  {}", at(n)), "{lang:?} {n}");
        }
        // 4番目のアドレス（Hamachi）が見えるまで下へ動かす。Noteのワードではツールを2 bitずつ持つ。
        d.note = note;
        for _ in 0..6 {
            d.tap(DOWN);
        }
        let shown = d.text();
        assert!(
            shown.iter().any(|l| *l == format!("> {}", at(3))),
            "{lang:?}: {shown:?}"
        );
    }
    // 全部のアドレスに別々のツールを載せてもワードへ変換して戻すと失われない（最後のアドレスまで）。
    let mut full = note;
    full.lan_n = LAN_IPS_MAX as u8;
    for (i, t) in full.lan_tools.iter_mut().enumerate() {
        *t = [
            None,
            Some(VpnTool::Radmin),
            Some(VpnTool::Hamachi),
            Some(VpnTool::ZeroTier),
        ][i % 4];
    }
    assert_eq!(Note::from_words(&full.to_words()), full);
    // ツールの番号のワードの全ビットが立っていれば全部ZeroTier、どのビットも立っていなければ全部「無し」になる。
    let mut w = full.to_words();
    w[W_LAN_TOOLS] = u32::MAX;
    assert!(
        Note::from_words(&w)
            .lan_tools
            .iter()
            .all(|t| *t == Some(VpnTool::ZeroTier))
    );
    w[W_LAN_TOOLS] = 0;
    assert!(Note::from_words(&w).lan_tools.iter().all(Option::is_none));
}

#[test]
fn the_longest_labelled_lan_address_row_fits_the_box() {
    let spec = game_font_spec("");
    let limit = MENU_LIMIT;
    for lang in Lang::ALL {
        let mut note = lan_waiting_with(LAN_IPS_MAX);
        note.lan_ips = [[255; 4]; LAN_IPS_MAX];
        note.lan_port = u16::MAX;
        note.lan_tools = [Some(VpnTool::ZeroTier); LAN_IPS_MAX];
        let mut d = name_driver("Alice");
        d.m.lang = lang;
        d.note = note;
        let mut labelled = 0;
        for _ in 0..(3 + LAN_IPS_MAX) {
            let r = d.rows();
            let h = crate::ui_layout::rows_height(&spec, &r.styles[..r.len]);
            assert!(
                h + 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER) <= 480,
                "{lang:?}: 枠の高さ {h}"
            );
            for l in r.lines[..r.len].iter().map(LineBuf::as_str) {
                let w = crate::ui_layout::text_width(&spec, l);
                assert!(w <= limit, "{lang:?}: 「{l}」 {w} 画素 > {limit}");
                if l.contains("255.255.255.255:65535") {
                    assert!(l.ends_with(T_LAN_VPN_ZEROTIER.get(lang)), "{l}");
                    labelled += 1;
                }
            }
            d.tap(DOWN);
        }
        assert!(labelled > 0, "{lang:?}: ツール付きの行を測っていない");
    }
}

#[test]
fn lan_states_show_only_settings_cancel_and_back_with_the_addresses_in_the_status() {
    let waiting = lan_note(CodeState::LanWaiting, Event::None);
    let mut d = name_driver("Alice");
    d.note = waiting;
    assert_eq!(
        items_of(&d.m, Conn::Waiting, CodeState::LanWaiting),
        [Item::Settings, Item::Cancel, Item::Back]
    );
    assert_eq!(
        items_of(&d.m, Conn::Waiting, CodeState::LanLinking),
        [Item::Settings, Item::Cancel, Item::Back]
    );
    let t = d.text();
    let from = t
        .iter()
        .position(|l| l == T_LAN_WAITING.ja)
        .expect("説明の行");
    assert_eq!(t[from + 1], "  192.168.0.10:17723");
    assert_eq!(t[from + 2], "  192.168.0.20:17723");
    assert_eq!(t[from + 3], "", "アドレスは 2 つだけ");
    // 待っている間は「ホスト」の項目が出ないので待機中の印も付かない。左上は帯の1行。
    let mut o = [LineBuf::new(); 2];
    let mut st = [RowStyle::Normal; 2];
    let n = corner_lines(
        Conn::Waiting,
        &waiting,
        1_000_000,
        None,
        Lang::Ja,
        &mut o,
        &mut st,
    );
    assert_eq!((n, o[0].as_str()), (1, "LANで待機中 0:42"));
    assert!(corner_is_band(Conn::Waiting, &waiting, None));
    // 接続の途中の左上は帯でなく2行。
    let linking = lan_note(CodeState::LanLinking, Event::LanPeer);
    let n = corner_lines(
        Conn::Waiting,
        &linking,
        1_000_000,
        None,
        Lang::Ja,
        &mut o,
        &mut st,
    );
    assert_eq!(
        (n, o[0].as_str(), o[1].as_str()),
        (2, "相手と接続しています。", "接続するまでお待ちください。")
    );
    assert!(!corner_is_band(Conn::Waiting, &linking, None));
    // 状況の行には分かっていれば相手の名前を入れる。
    d.note = linking;
    let t = d.text();
    assert!(
        t.contains(&"相手「peer」に接続しています。".to_string()),
        "{t:?}"
    );
    d.note = lan_note(CodeState::LanLinking, Event::LanPeer);
    d.note.name = [0; NAME_UNITS];
    assert!(d.text().contains(&T_LAN_LINKING.ja.to_string()));
    // 英語。
    d.m.lang = Lang::En;
    d.note = waiting;
    assert!(d.text().contains(&"  192.168.0.10:17723".to_string()));
    assert!(d.text().iter().any(|l| l == T_LAN_WAITING.en));
}

/// `n`個のアドレス（192.168.0.1〜）を待機で並べるNote。
fn lan_waiting_with(n: usize) -> Note {
    let mut note = lan_note(CodeState::LanWaiting, Event::None);
    for i in 0..n {
        note.lan_ips[i] = [192, 168, 0, i as u8 + 1];
    }
    note.lan_n = n as u8;
    note
}

/// 待機の説明の下の5行（上の行・アドレス3行・下の行）。スクロールの形のときに使う。
fn lan_block(d: &Driver) -> Vec<String> {
    let t = d.text();
    let from = t
        .iter()
        .position(|l| l == T_LAN_WAITING.ja)
        .expect("説明の行");
    t[from + 1..from + 6].to_vec()
}

#[test]
fn more_than_three_lan_addresses_scroll_like_the_watch_list() {
    let mut d = name_driver("Alice");
    d.note = lan_waiting_with(5);
    assert_eq!(
        lan_block(&d),
        [
            "",
            "  192.168.0.1:17723",
            "  192.168.0.2:17723",
            "  192.168.0.3:17723",
            "  ▼ ほか 2 件"
        ]
    );
    // 項目（設定・待機をやめる・もどる）を回りきるとカーソルがアドレスの行に入る。
    for _ in 0..3 {
        d.tap(DOWN);
    }
    assert_eq!(lan_block(&d)[1], "> 192.168.0.1:17723");
    for _ in 0..3 {
        d.tap(DOWN);
    }
    assert_eq!(
        lan_block(&d),
        [
            "  ▲ ほか 1 件",
            "  192.168.0.2:17723",
            "  192.168.0.3:17723",
            "> 192.168.0.4:17723",
            "  ▼ ほか 1 件"
        ]
    );
    d.tap(DOWN);
    assert_eq!(
        lan_block(&d),
        [
            "  ▲ ほか 2 件",
            "  192.168.0.3:17723",
            "  192.168.0.4:17723",
            "> 192.168.0.5:17723",
            ""
        ]
    );
    // 最後の次は項目の先頭へ戻り、↑で最後のアドレスへ戻る。
    d.tap(DOWN);
    assert!(
        d.text()
            .iter()
            .any(|l| l.starts_with("> ") && l.contains("設定"))
    );
    assert_eq!(
        lan_block(&d)[3],
        "  192.168.0.5:17723",
        "選びが項目へ移った"
    );
    d.tap(UP);
    assert_eq!(lan_block(&d)[3], "> 192.168.0.5:17723");
    assert!(
        !d.text()
            .iter()
            .any(|l| l.starts_with("> ") && l.contains("設定"))
    );
    for _ in 0..4 {
        d.tap(UP);
    }
    assert_eq!(lan_block(&d)[1], "> 192.168.0.1:17723");
    assert_eq!(lan_block(&d)[0], "", "先頭では上の行は空");
    d.tap(UP);
    assert!(
        d.text()
            .iter()
            .any(|l| l.starts_with("> ") && l.contains("もどる"))
    );
}

#[test]
fn the_lan_address_rows_decide_nothing_and_three_or_fewer_do_not_scroll() {
    let mut d = name_driver("Alice");
    d.note = lan_waiting_with(4);
    for _ in 0..3 {
        d.tap(DOWN);
    }
    assert_eq!(lan_block(&d)[1], "> 192.168.0.1:17723");
    let before = d.text();
    for key in [Z, LEFT, RIGHT] {
        d.tap(key);
    }
    assert_eq!(d.cmds, vec![], "アドレスの行で何も決まらない");
    assert!(d.m.is_open() && !d.m.wants_watch_list());
    assert_eq!(d.text(), before, "画面が変わらない");
    // 3つ以下: 説明・アドレスだけで、↓は項目の中を回る。
    for n in [1, 2, 3] {
        let mut d = name_driver("Alice");
        d.note = lan_waiting_with(n);
        for _ in 0..4 {
            d.tap(DOWN);
        }
        assert_eq!(d.m.lan_row, None, "{n}");
        assert_eq!(d.m.cursor, 1, "{n}: 3 つの項目を回って 2 つ目");
        let t = d.text();
        assert!(
            !t.iter().any(|l| l.contains('▲') || l.contains('▼')),
            "{n}: {t:?}"
        );
        let from = t.iter().position(|l| l == T_LAN_WAITING.ja).unwrap();
        assert_eq!(t[from + 1 + n], "", "{n}: アドレスは {n} 行");
    }
}

#[test]
fn eight_lan_addresses_fit_the_box() {
    let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    let mut note = lan_waiting_with(LAN_IPS_MAX);
    note.lan_ips = [[255; 4]; LAN_IPS_MAX];
    note.lan_port = u16::MAX;
    let mut d = name_driver("Alice");
    d.note = note;
    for _ in 0..(3 + LAN_IPS_MAX) {
        let r = d.rows();
        assert_eq!(r.lines[r.len - 1].as_str(), T_KEYS.ja);
        let h = crate::ui_layout::rows_height(&spec, &r.styles[..r.len]);
        assert!(
            h + 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER) <= 480,
            "枠の高さ {h}"
        );
        d.tap(DOWN);
    }
}

#[test]
fn every_lan_event_has_a_reason_and_a_next_step_and_survives_the_note_box() {
    let all = [
        Event::LanPeer,
        Event::LanNoAddress,
        Event::LanPortBusy,
        Event::LanNoHost,
        Event::LanBusy,
        Event::LanNoMatch,
        Event::WatchRefused,
        Event::LanNoLink,
        Event::LanCancelled,
    ];
    let mut troubles = 0;
    for ev in all {
        assert_eq!(Event::from_code(ev.code()), ev, "{ev:?}");
        let n = lan_note(CodeState::Idle, ev);
        let mut out = [LineBuf::new(); STATUS_ROWS];
        let mut w = [false; STATUS_ROWS];
        let k = event_lines(&n, Lang::Ja, &mut out, &mut w);
        assert_eq!(k, 2, "{ev:?}");
        assert_eq!(w[0], ev.is_trouble(), "{ev:?}");
        if ev.is_trouble() {
            troubles += 1;
            // 待っている間にメニューを閉じていても左上に理由が残る。
            assert!(ev.is_room_trouble(), "{ev:?}");
        }
    }
    assert_eq!(troubles, 7);
    assert!(!Event::LanPeer.is_trouble() && !Event::LanCancelled.is_trouble());
    // 使えなかったポートの番号を文に入れる。
    let mut n = lan_note(CodeState::Idle, Event::LanPortBusy);
    n.lan_port = 19000;
    let mut out = [LineBuf::new(); STATUS_ROWS];
    let mut w = [false; STATUS_ROWS];
    event_lines(&n, Lang::Ja, &mut out, &mut w);
    assert_eq!(
        out[0].as_str(),
        "ポート19000を使えません（ほかのプログラムが使用しています）。"
    );
    // アドレスの並びはワードへ変換して戻しても失われない。
    let a = lan_note(CodeState::LanWaiting, Event::None);
    assert_eq!(Note::from_words(&a.to_words()), a);
    let mut three = a;
    three.lan_ips[..3].copy_from_slice(&[[10, 0, 0, 1], [172, 16, 5, 6], [169, 254, 1, 2]]);
    three.lan_n = 3;
    three.lan_port = 65535;
    assert_eq!(Note::from_words(&three.to_words()), three);
    let mut full = three;
    for (i, ip) in full.lan_ips.iter_mut().enumerate() {
        *ip = [10, 1, i as u8, 200 + i as u8];
    }
    full.lan_n = LAN_IPS_MAX as u8;
    assert_eq!(
        Note::from_words(&full.to_words()),
        full,
        "最後のアドレスまで落ちない"
    );
    // アドレスの数が壊れて上限を超えていたら上限にする。
    let mut w = three.to_words();
    w[W_LAN] = 200 | (17723 << 8);
    assert_eq!(usize::from(Note::from_words(&w).lan_n), LAN_IPS_MAX);
}
