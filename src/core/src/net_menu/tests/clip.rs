//! 入力欄のコピー（Ctrl+C）と貼り付け（Ctrl+V）の検査。

use super::super::clip::{REPEAT_TICKS, WAIT_TICKS};
use super::status::MENU_LIMIT;
use super::*;

const COPY: &str = "\u{3}";
const PASTE: &str = "\u{16}";

const FIELDS: [ClipField; 3] = [ClipField::Room, ClipField::Name, ClipField::Addr];

/// 中身が`old`の入力欄を開いたメニュー。LANのアドレスの欄は`10.0.0.5`から始まる。
fn open_field(field: ClipField) -> Driver {
    match field {
        ClipField::Room => Driver::open_room_set_input("old"),
        ClipField::Name => open_name_input("old"),
        ClipField::Addr => {
            let mut d = Driver::new();
            d.m = Menu::new(ini())
                .with_lan_addr(crate::lan_addr::parse("10.0.0.5").unwrap().to_buf());
            d.m.open(0);
            d.cursor_to(Item::LanClient);
            d.tap(Z);
            assert!(d.m.wants_text());
            d
        }
    }
}

fn has(d: &Driver, text: &str) -> bool {
    d.text().iter().any(|l| l == text)
}

impl Driver {
    /// 欄の中身（ラベルとカーソルの印を除く）。
    fn field_text(&self) -> String {
        let l = self.input_line();
        let (_, v) = l.split_once(": ").unwrap();
        v.strip_suffix('|').unwrap().to_string()
    }

    fn press(&mut self, key: &str) -> Option<ClipAsk> {
        self.idle(REPEAT_TICKS);
        self.tick_text(0, key).clip
    }

    /// Ctrl+Vを押してクリップボードの文字`text`の結果を渡す。
    fn paste(&mut self, text: &str) {
        let ask = self.press(PASTE).expect("貼り付けの頼みが出ない");
        let ClipJob::Paste(field) = ask.job else {
            panic!("{ask:?}");
        };
        self.m.clip_done(ask.id, field.pasted(text));
    }
}

#[test]
fn a_paste_replaces_each_field_and_the_result_is_decided_by_enter_only() {
    for (field, text, want) in [
        (ClipField::Room, " new.room \r\nx", "new.room"),
        (ClipField::Name, "ＡＢ c", "AB c"),
        (ClipField::Addr, "192.168.0.2:19000\n", "192.168.0.2:19000"),
    ] {
        let mut d = open_field(field);
        d.paste(text);
        assert_eq!(d.field_text(), want, "{field:?}");
        assert_eq!(d.text().len(), 5, "知らせが出た: {:?}", d.text());
        d.idle(3);
        assert_eq!(d.cmds, vec![], "{field:?}: 貼っただけで決定した");
        d.tick_text(0, "\u{8}");
        assert_eq!(d.field_text(), want[..want.len() - 1], "Backspace");
        d.paste(text);
        let out = d.tick_text(0, ENTER);
        let cmd = match field {
            ClipField::Room => Cmd::RoomSet(RoomBuf::from_name(want).unwrap()),
            ClipField::Name => Cmd::Name(NameBuf::from_name(want).unwrap()),
            ClipField::Addr => Cmd::LanClient(crate::lan_addr::parse(want).unwrap()),
        };
        assert_eq!(out.cmd, Some(cmd));
        assert!(!d.m.wants_text());
    }
}

#[test]
fn what_was_removed_is_told_in_one_line_with_the_limit_of_the_field() {
    let cases = [
        (32, ClipField::Room),
        (32, ClipField::Name),
        (21, ClipField::Addr),
    ];
    for (max, field) in cases {
        let long = format!("字数が{max}文字を超えているので後ろの字を削りました。");
        let both = format!("使えない文字と、{max}文字を超えた後ろの字を削りました。");
        let full = "1".repeat(max);
        for (text, notice) in [
            (full.clone(), None),
            (format!("{full}2"), Some(long.as_str())),
            (format!("あ{full}"), Some("使えない文字を削りました。")),
            (format!("あ{full}2"), Some(both.as_str())),
        ] {
            let mut d = open_field(field);
            d.paste(&text);
            assert_eq!(d.field_text(), full, "{field:?} {text}");
            let t = d.text();
            match notice {
                None => assert_eq!(t.len(), 5, "{t:?}"),
                Some(n) => assert_eq!((t.len(), t[3].as_str()), (6, n), "{t:?}"),
            }
            assert_eq!(
                d.rows().styles[3],
                if notice.is_some() {
                    RowStyle::Warn
                } else {
                    RowStyle::Normal
                }
            );
        }
    }
}

#[test]
fn a_failed_or_empty_paste_keeps_the_field_and_says_so() {
    for field in FIELDS {
        for (done, notice) in [
            (field.pasted("部屋"), "貼り付けられる文字がありません。"),
            (field.pasted(" \r\n"), "貼り付けられる文字がありません。"),
            (ClipDone::ReadFailed, "クリップボードが読み込めません。"),
        ] {
            let mut d = open_field(field);
            let before = d.field_text();
            assert!(!before.is_empty());
            let ask = d.press(PASTE).unwrap();
            d.m.clip_done(ask.id, done);
            assert_eq!(d.field_text(), before, "{field:?}");
            assert!(has(&d, notice), "{:?}", d.text());
        }
    }
}

#[test]
fn the_notice_goes_away_on_the_next_input_or_a_clean_paste() {
    let long = "a".repeat(33);
    for next in ["b", "\u{8}", ENTER, "\t", COPY] {
        let mut d = open_field(ClipField::Room);
        d.paste(&long);
        assert_eq!(d.text().len(), 6);
        d.press(next);
        assert!(!has(
            &d,
            "字数が32文字を超えているので後ろの字を削りました。"
        ));
    }
    let mut d = open_field(ClipField::Room);
    d.paste(&long);
    d.paste("abc");
    assert_eq!(d.text().len(), 5, "{:?}", d.text());
    // 使えない文字を打った知らせも貼り付けで消える。
    d.tick_text(0, "あ");
    assert!(has(&d, T_ROOM_INPUT_DROPPED.ja));
    d.paste("abc");
    assert_eq!(d.text().len(), 5, "{:?}", d.text());
}

#[test]
fn a_paste_clears_the_error_of_the_last_enter_in_every_field() {
    for (field, bad, error) in [
        (ClipField::Room, "w.x", T_ROOM_NAME_RESERVED),
        (ClipField::Name, "", T_NAME_INPUT_EMPTY),
        (ClipField::Addr, "1.2", T_LAN_ADDR_FORM),
    ] {
        let mut d = open_field(field);
        d.tick_text(0, &"\u{8}".repeat(TEXT_PER_TICK));
        d.tick_text(0, bad);
        d.tick_text(0, ENTER);
        assert!(has(&d, error.ja), "{field:?}: {:?}", d.text());
        // 貼り付けられなかったときは中身が変わらないのでエラーを残す。
        d.paste("部屋");
        assert!(has(&d, error.ja), "{field:?}: {:?}", d.text());
        d.paste("10.0.0.9");
        assert!(!has(&d, error.ja), "{field:?}: {:?}", d.text());
    }
}

#[test]
fn a_result_for_a_closed_or_another_field_is_thrown_away() {
    let mut d = open_field(ClipField::Room);
    let old = d.press(PASTE).unwrap();
    let late = ClipField::Room.pasted("late");
    d.tick_text(ESC, "");
    assert_eq!(d.m.clip_waiting(), None, "閉じても待っている");
    d.m.clip_done(old.id, late);
    d.idle(3);
    d.tap(Z);
    d.m.clip_done(old.id, late);
    assert_eq!(d.field_text(), "old", "開き直した欄に入った");
    let new = d.press(PASTE).unwrap();
    assert_ne!(new.id, old.id);
    d.m.clip_done(old.id, late);
    assert_eq!(d.field_text(), "old", "古い番号の結果が入った");
    d.m.clip_done(new.id, ClipField::Room.pasted("new"));
    assert_eq!(d.field_text(), "new");
    d.m.clip_done(new.id, late);
    assert_eq!(d.field_text(), "new", "同じ結果を 2 回受けた");
}

#[test]
fn one_press_asks_once_and_the_next_waits_for_the_result() {
    let mut d = open_field(ClipField::Room);
    let first = d.tick_text(0, "\u{16}\u{16}").clip.unwrap();
    d.idle(REPEAT_TICKS);
    assert_eq!(d.press(PASTE), None, "結果を待つ間に頼んだ");
    assert_eq!(d.press(COPY), None, "結果を待つ間に頼んだ");
    d.m.clip_done(first.id, ClipField::Room.pasted("one"));
    // 押したままの自動繰り返しでは2回目を頼まない。
    assert!(d.press(PASTE).is_some());
    d.m.clip_done(first.id + 1, ClipField::Room.pasted("two"));
    for _ in 0..30 {
        d.tick_text(0, "");
        assert_eq!(d.tick_text(0, PASTE).clip, None, "自動繰り返しで頼んだ");
    }
    d.paste("three");
    assert_eq!(d.field_text(), "three", "離して押し直しても効かない");
}

#[test]
fn enter_does_not_decide_the_text_that_a_pending_paste_will_replace() {
    let mut d = open_field(ClipField::Room);
    let ask = d.tick_text(0, "\u{16}\r").clip.unwrap();
    d.tick_text(0, ENTER);
    assert_eq!(d.cmds, vec![]);
    assert!(d.m.wants_text());
    d.m.clip_done(ask.id, ClipField::Room.pasted("new"));
    d.tick_text(0, ENTER);
    assert_eq!(
        d.cmds,
        vec![Cmd::RoomSet(RoomBuf::from_name("new").unwrap())]
    );
    // コピーは中身を変えないので決定を待たせない。
    let mut d = open_field(ClipField::Room);
    assert!(d.press(COPY).is_some());
    d.tick_text(0, ENTER);
    assert_eq!(d.cmds.len(), 1);
}

#[test]
fn a_result_that_never_comes_ends_as_a_failure() {
    for (key, notice) in [
        (PASTE, "クリップボードが読み込めません。"),
        (COPY, "クリップボードにコピーできませんでした。"),
    ] {
        let mut d = open_field(ClipField::Name);
        d.press(key).unwrap();
        d.idle(WAIT_TICKS - 1);
        assert!(d.m.clip_waiting().is_some() && !has(&d, notice));
        d.idle(1);
        assert!(d.m.clip_waiting().is_none() && has(&d, notice));
        assert_eq!(d.field_text(), "old");
        assert!(d.press(key).is_some(), "次の頼みが出ない");
    }
}

#[test]
fn a_copy_takes_the_whole_field_and_an_empty_field_asks_nothing() {
    for (field, typed, want) in [
        (ClipField::Room, " a ", "old a "),
        (ClipField::Name, ".x", "old.x"),
        (ClipField::Addr, ":1", "10.0.0.5:1"),
    ] {
        let mut d = open_field(field);
        d.tick_text(0, typed);
        let ask = d.press(COPY).unwrap();
        let ClipJob::Copy(text) = ask.job else {
            panic!("{ask:?}");
        };
        assert_eq!(text.as_str(), want);
        d.m.clip_done(ask.id, ClipDone::Copied);
        assert_eq!((d.field_text().as_str(), d.text().len()), (want, 5));
        let ask = d.press(COPY).unwrap();
        d.m.clip_done(ask.id, ClipDone::CopyFailed);
        assert!(has(&d, "クリップボードにコピーできませんでした。"));
        d.tick_text(0, &"\u{8}".repeat(TEXT_PER_TICK));
        assert_eq!(d.field_text(), "");
        assert_eq!(d.press(COPY), None, "空の欄をコピーした");
        assert!(d.press(PASTE).is_some(), "空のコピーの後に待ちが残った");
    }
}

#[test]
fn a_result_survives_the_words_between_threads() {
    let long = format!("あ{}", "7".repeat(40));
    let mut all = vec![
        ClipDone::Copied,
        ClipDone::CopyFailed,
        ClipDone::ReadFailed,
        ClipDone::Nothing,
    ];
    for field in FIELDS {
        for text in ["1", "あ12", "1234567890123456789012345678901234", &long] {
            all.push(field.pasted(text));
        }
    }
    for done in all {
        assert_eq!(ClipDone::from_words(&done.to_words()), Some(done));
    }
    assert_eq!(ClipDone::from_words(&[0; CLIP_WORDS]), None);
    assert!(ClipDone::from_words(&[u32::MAX; CLIP_WORDS]).is_none());
}

#[test]
fn the_field_text_is_not_in_the_debug_output() {
    for field in FIELDS {
        let mut d = open_field(field);
        d.paste("10987");
        let ask = d.press(COPY).unwrap();
        let shown = format!("{ask:?} {:?}", field.pasted("10987"));
        assert!(!shown.contains("10987"), "{shown}");
        assert!(shown.contains("Copy") && shown.contains("Pasted"));
    }
}

#[test]
fn every_notice_fits_the_screen_in_every_field_and_language() {
    let spec = game_font_spec("");
    let limit = MENU_LIMIT;
    let mut seen = 0;
    for lang in Lang::ALL {
        for field in FIELDS {
            for notice in EditNotice::ALL {
                let mut d = open_field(field);
                d.m.lang = lang;
                d.m.edit_notice = Some(notice);
                let row = d.text()[3].clone();
                assert!(!row.is_empty());
                assert!(row.chars().all(|c| spec.slot_of(c).is_some()), "{row}");
                let w = crate::ui_layout::text_width(&spec, &row);
                assert!(w <= limit, "{row}: {w} 画素 > {limit}");
                seen += 1;
            }
        }
    }
    assert_eq!(seen, 42);
}
