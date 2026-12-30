//! `LineBuf`と`Note`の検査。

use super::*;

#[test]
fn a_note_round_trips_through_words() {
    let mut n = made_note();
    n.name = sanitize_name(b"Abc", |_| true);
    n.paste_len = 99;
    n.event = Event::Expired;
    let back = Note::from_words(&n.to_words());
    assert_eq!(back, n);
    let mut w = n.to_words();
    w[1] = 0xFFFF;
    let odd = Note::from_words(&w);
    assert_eq!((odd.event, odd.state), (Event::None, CodeState::Idle));
    let (h, t) = Note::edges_of("ab");
    assert_eq!((&h, &t), (b"ab  ", b"ab  "));
    let (h, t) = Note::edges_of("");
    assert_eq!((&h, &t), (b"    ", b"    "));
    for (i, e) in EVENTS.iter().enumerate() {
        assert_eq!(Event::from_code(e.code()), *e);
        assert_eq!(e.code() as usize, i);
    }
}

#[test]
fn names_are_cut_to_known_glyphs() {
    let known = |c: char| c.is_ascii() || c == 'あ';
    let show = |raw: &[u8]| {
        let mut l = LineBuf::new();
        push_name(&mut l, &sanitize_name(raw, known));
        l.as_str().to_string()
    };
    assert_eq!(show("Abc".as_bytes()), "Abc");
    assert_eq!(show("あaい".as_bytes()), "あa?");
    assert_eq!(show("😀x".as_bytes()), "?x");
    assert_eq!(show(b"a\x07b"), "a?b");
    assert_eq!(show(&[0xFF, b'a']), "?a", "UTF-8 でない");
    assert_eq!(show(b""), "");
    assert_eq!(show(&[b'z'; 32]).chars().count(), NAME_UNITS);
}

#[test]
fn the_line_buffer_never_overflows_or_splits_a_character() {
    let mut l = LineBuf::new();
    for _ in 0..200 {
        l.push_str("あ");
    }
    assert!(l.as_str().chars().all(|c| c == 'あ'));
    assert_eq!(l.as_str().len() % 3, 0);
    assert!(l.as_str().len() <= LINE_BYTES);
    let mut l = LineBuf::new();
    l.push_u32(0)
        .push_char(' ')
        .push_u32(4_294_967_295)
        .push_char(' ');
    l.push_clock(0)
        .push_char(' ')
        .push_clock(59)
        .push_char(' ')
        .push_clock(61)
        .push_char(' ')
        .push_clock(1789);
    assert_eq!(l.as_str(), "0 4294967295 0:00 0:59 1:01 29:49");
}
