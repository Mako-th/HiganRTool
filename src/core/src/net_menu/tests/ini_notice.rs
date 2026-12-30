//! iniの読めない行の知らせの検査。

use super::status::MENU_LIMIT;
use super::*;

fn notice_text(notes: &[crate::ini_lenient::IniNote], lang: Lang) -> Vec<String> {
    let mut m = Menu::new(ini())
        .with_lang(lang)
        .with_ini_notice(IniNotice::from_notes(notes));
    m.open(0);
    let mut r = MenuRows::new();
    m.render(Conn::Waiting, &Note::default(), 1_000_000, &mut r);
    let at = r.lines[..r.len]
        .iter()
        .position(|l| l.as_str().contains("HiganRTool.ini"));
    let Some(at) = at else { return Vec::new() };
    r.lines[at..r.len]
        .iter()
        .take_while(|l| !l.is_empty())
        .map(|l| l.as_str().trim_end().to_string())
        .collect()
}

#[test]
fn the_ini_notice_names_the_line_when_one_is_dropped_and_counts_when_many() {
    let one = [ini_note(12, "netplay", "upnp")];
    assert_eq!(
        notice_text(&one, Lang::Ja),
        [
            "HiganRTool.iniの12行目（[netplay]のupnp）を読み込めません。",
            "読み込めなかった部分は既定の設定で動かしています。"
        ]
    );
    assert_eq!(
        notice_text(&one, Lang::En),
        [
            "HiganRTool.ini line 12 ([netplay] upnp) is invalid.",
            "The default is used for that part."
        ]
    );
    let no_key = [ini_note(3, "pad", "")];
    assert_eq!(
        notice_text(&no_key, Lang::Ja)[0],
        "HiganRTool.iniの3行目（[pad]）を読み込めません。"
    );
    // カテゴリやキーの名前が空か使えない文字を含むときはその名前を出さない。
    for (sec, key) in [
        ("", ""),
        ("", "upnp"),
        ("netplay", "ＵＰＮＰ"),
        ("netplay", "Up-NP"),
    ] {
        let text = notice_text(&[ini_note(7, sec, key)], Lang::Ja);
        let want = if sec.is_empty() {
            "HiganRTool.iniの7行目を読み込めません。"
        } else {
            "HiganRTool.iniの7行目（[netplay]）を読み込めません。"
        };
        assert_eq!(text[0], want, "{sec:?} {key:?}");
    }
    let many = [
        ini_note(3, "netplay", "upnp"),
        ini_note(9, "pad", "pov"),
        ini_note(11, "ui", "lang"),
    ];
    assert_eq!(
        notice_text(&many, Lang::Ja),
        [
            "HiganRTool.iniの3か所を読み込めません。",
            "読み込めなかった部分は既定の設定で動かしています（詳細はログを確認してください）。"
        ]
    );
    assert_eq!(
        notice_text(&many, Lang::En)[0],
        "Could not read 3 places in HiganRTool.ini."
    );
}

#[test]
fn the_one_place_ini_notice_ends_its_first_line_like_the_many_places_one() {
    let close = T_INI_MANY_B.ja.split_once("か所").unwrap().1;
    assert_eq!(close, "を読み込めません。");
    // 最後の1つは行の番号が分からないとき（`T_INI_PART`）。
    for (line, sec, key) in [
        (12, "netplay", "upnp"),
        (3, "pad", ""),
        (7, "", ""),
        (0, "", ""),
    ] {
        let first = &notice_text(&[ini_note(line, sec, key)], Lang::Ja)[0];
        assert!(first.ends_with(close), "{first}");
        assert!(!first.ends_with("行目を"), "{first}");
    }
}

#[test]
fn the_ini_notice_drops_the_key_when_section_and_key_together_are_too_long() {
    let sec = "a".repeat(IniNotice::TAGS_MAX - Tag::MAX);
    let key = "b".repeat(Tag::MAX);
    let kept = notice_text(&[ini_note(5, &sec, &key)], Lang::Ja);
    assert!(kept[0].contains(&format!("[{sec}]の{key}")), "{kept:?}");
    let name = "a".repeat(Tag::MAX);
    let dropped = notice_text(&[ini_note(5, &name, &key)], Lang::Ja);
    assert_eq!(
        dropped[0],
        format!("HiganRTool.iniの5行目（[{name}]）を読み込めません。")
    );
}

#[test]
fn the_ini_notice_for_a_shift_jis_file_is_one_line_and_yields_to_dropped_lines() {
    let sjis = [crate::ini_lenient::IniNote::encoding()];
    assert_eq!(
        notice_text(&sjis, Lang::Ja),
        ["HiganRTool.iniはUTF-8でないので、Shift_JISとして読みました。"]
    );
    let both = [
        crate::ini_lenient::IniNote::encoding(),
        ini_note(5, "netplay", "ipv6"),
    ];
    assert_eq!(notice_text(&both, Lang::Ja).len(), 2);
    assert_eq!(
        notice_text(&both, Lang::Ja)[0],
        "HiganRTool.iniの5行目（[netplay]のipv6）を読み込めません。"
    );
    assert_eq!(IniNotice::from_notes(&[]), None);
    assert!(notice_text(&[], Lang::Ja).is_empty());
}

#[test]
fn the_ini_notice_gives_way_to_any_other_status_line() {
    let mut m =
        Menu::new(ini()).with_ini_notice(IniNotice::from_notes(&[ini_note(2, "netplay", "upnp")]));
    m.open(0);
    let note = Note {
        event: Event::Empty,
        ..Note::default()
    };
    let mut r = MenuRows::new();
    m.render(Conn::Waiting, &note, 1_000_000, &mut r);
    assert!(
        r.lines[..r.len]
            .iter()
            .all(|l| !l.as_str().contains("HiganRTool.ini")),
        "状況の行があるのに注が出た"
    );
    let mut r = MenuRows::new();
    m.render(Conn::Ended, &Note::default(), 1_000_000, &mut r);
    assert!(
        r.lines[..r.len]
            .iter()
            .all(|l| !l.as_str().contains("HiganRTool.ini"))
    );
}

#[test]
fn the_longest_ini_notices_fit_the_box_in_both_fonts() {
    let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    let game = game_font_spec("");
    let limit = MENU_LIMIT;
    let name = "a".repeat(Tag::MAX);
    let sec = "a".repeat(IniNotice::TAGS_MAX - Tag::MAX);
    let big = IniNotice::LINE_MAX;
    let worst = [
        vec![ini_note(big, &sec, &name)],
        // カテゴリとキーが合わせて上限を超えるときはキーを出さないので幅に収まる。
        vec![ini_note(big, &name, &name)],
        (0..3).map(|_| ini_note(big, &name, &name)).collect(),
        vec![crate::ini_lenient::IniNote::encoding()],
    ];
    for notes in &worst {
        for lang in Lang::ALL {
            let text = notice_text(notes, lang);
            assert!(!text.is_empty());
            for l in &text {
                for font in [&spec, &game] {
                    let w = crate::ui_layout::text_width(font, l);
                    assert!(w <= limit, "{lang:?} {l}: {w} 画素 > {limit}");
                }
                assert!(l.chars().all(|c| spec.slot_of(c).is_some()), "{l}");
            }
        }
    }
}
