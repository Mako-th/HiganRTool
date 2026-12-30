//! 試合中の帯の行の検査。

use super::*;

#[test]
fn the_match_line_has_latency_ping_recommend_and_rollback() {
    let mut l = LineBuf::new();
    let v = |latency, rtt_ms, recommend, rewind| HudView {
        latency,
        rtt_ms,
        recommend,
        rewind,
        ..HudView::default()
    };
    hud_line(&mut l, Lang::Ja, &v(Some(1), Some(33), Some(0), Some(3)));
    assert_eq!(l.as_str(), "Delay 1F (0F)  Ping 33ms  Rollback 3");
    hud_line(&mut l, Lang::Ja, &v(Some(3), Some(16), Some(1), None));
    assert_eq!(l.as_str(), "Delay 3F (1F)  Ping 16ms");
    hud_line(&mut l, Lang::Ja, &v(Some(1), Some(120), Some(4), None));
    assert_eq!(l.as_str(), "Delay 1F (4F)  Ping 120ms");
    hud_line(&mut l, Lang::Ja, &v(Some(2), None, None, None));
    assert_eq!(
        l.as_str(),
        "Delay 2F  Ping -",
        "測れていない間は括弧を出さない"
    );
    hud_line(&mut l, Lang::Ja, &v(None, None, None, Some(0)));
    assert_eq!(l.as_str(), "Delay -  Ping -  Rollback 0");
    assert!(!l.as_str().contains('*'), "印が戻った");
}

#[test]
fn auto_shows_a_in_the_parentheses_and_the_select_row_starts_with_the_format() {
    let mut l = LineBuf::new();
    let mut line = |v: HudView| {
        hud_line(&mut l, Lang::Ja, &v);
        l.as_str().to_string()
    };
    let base = HudView {
        latency: Some(2),
        rtt_ms: Some(33),
        recommend: Some(2),
        ..HudView::default()
    };
    let auto = HudView { auto: true, ..base };
    assert_eq!(line(base), "Delay 2F (2F)  Ping 33ms");
    assert_eq!(line(auto), "Delay 2F (A)  Ping 33ms");
    assert_eq!(
        line(HudView {
            rewind: Some(1),
            ..auto
        }),
        "Delay 2F (A)  Ping 33ms  Rollback 1"
    );
    assert_eq!(
        line(HudView {
            latency: Some(1),
            rtt_ms: None,
            recommend: None,
            rewind: Some(0),
            ..auto
        }),
        "Delay 1F (A)  Ping -  Rollback 0",
        "推奨値が無くても auto の印は出る"
    );
    assert_eq!(
        line(HudView {
            latency: Some(3),
            ..base
        }),
        "Delay 3F (2F)  Ping 33ms"
    );
    assert_eq!(
        line(auto).len() + 1,
        line(base).len(),
        "(A) は (2F) より 1 文字短い"
    );
    assert_eq!(
        line(HudView {
            format: Some(Mode::Rollback),
            ..auto
        }),
        "rollback・Delay 2F (A)  Ping 33ms"
    );
    assert_eq!(
        line(HudView {
            format: Some(Mode::Delay),
            ..base
        }),
        "delay・Delay 2F (2F)  Ping 33ms"
    );
    assert_eq!(
        line(HudView {
            format: Some(Mode::Delay),
            delay_only: true,
            ..base
        }),
        "delay only・Delay 2F (2F)  Ping 33ms"
    );
    assert_eq!(
        line(HudView {
            format: Some(Mode::Rollback),
            delay_only: true,
            ..auto
        }),
        "rollback・Delay 2F (A)  Ping 33ms",
        "rollback で走っている組は替えられる組"
    );
    assert_eq!(
        line(HudView {
            delay_only: true,
            ..base
        }),
        "Delay 2F (2F)  Ping 33ms",
        "試合中の行に形式の語は付かない"
    );
}

#[test]
fn the_watch_line_has_peer_stats_and_delay() {
    let mut l = LineBuf::new();
    let line = |l: &mut LineBuf, stats, delay_frames, fast_forward| {
        watch_hud_line(
            l,
            Lang::Ja,
            &WatchHudView {
                stats,
                delay_frames,
                fast_forward,
            },
        );
        l.as_str().to_string()
    };
    let st = |p, lat, rb| Some(PeerStats::from_record(p, lat, rb));
    assert_eq!(
        line(&mut l, st(14, 1, 2), 3, false),
        "Ping 14ms Delay 1F Rollback 2 Watch delay 3"
    );
    assert_eq!(
        line(&mut l, st(14, 1, 0), 3, false),
        "Ping 14ms Delay 1F Rollback 0 Watch delay 3"
    );
    assert_eq!(
        line(
            &mut l,
            st(14, 3, crate::wire::STATS_ROLLBACK_NONE),
            3,
            false
        ),
        "Ping 14ms Delay 3F Watch delay 3"
    );
    assert_eq!(
        line(&mut l, st(crate::wire::STATS_PING_UNKNOWN, 1, 2), 3, false),
        "Ping - Delay 1F Rollback 2 Watch delay 3"
    );
    assert_eq!(line(&mut l, None, 3, false), "Watch delay 3");
    assert_eq!(line(&mut l, None, 41, true), "Watch delay 41 >>");
    assert_eq!(
        line(&mut l, st(14, 1, 2), 41, true),
        "Ping 14ms Delay 1F Rollback 2 Watch delay 41 >>"
    );
    assert_eq!(
        line(&mut l, st(60_000, 255, 254), u32::MAX, false),
        "Ping 999ms Delay 99F Rollback 99 Watch delay 99"
    );
}

#[test]
fn the_watch_line_fits_the_bottom_band_in_the_small_font() {
    use crate::overlay::{SMALL_CELL_W, small_key};
    use crate::ui_layout::{HUD_BOTTOM_TEXT_MAX_W, text_width_plain, text_width_small};
    let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    let mut longest = (0, String::new());
    let mut l = LineBuf::new();
    for (lang, stats) in Lang::ALL.into_iter().flat_map(|lang| {
        [
            None,
            Some(PeerStats::from_record(999, 99, 99)),
            Some(PeerStats::from_record(65_534, 255, 254)),
            Some(PeerStats::from_record(
                1,
                0,
                crate::wire::STATS_ROLLBACK_NONE,
            )),
        ]
        .map(|s| (lang, s))
    }) {
        for delay_frames in [0, 9, 99, u32::MAX] {
            for fast_forward in [false, true] {
                watch_hud_line(
                    &mut l,
                    lang,
                    &WatchHudView {
                        stats,
                        delay_frames,
                        fast_forward,
                    },
                );
                let s = l.as_str();
                assert!(s.is_ascii() && !s.contains("  "), "{s}");
                assert!(
                    s.chars()
                        .all(|c| c == ' ' || small_key(c).and_then(|k| spec.slot_of(k)).is_some()),
                    "文字の表に小さい文字が無い: {s}"
                );
                let w = text_width_small(&spec, s);
                assert_eq!(w, s.chars().count() as u32 * SMALL_CELL_W, "{s}");
                assert!(w <= HUD_BOTTOM_TEXT_MAX_W, "「{s}」{w} 画素");
                if w > longest.0 {
                    longest = (w, s.to_string());
                }
            }
        }
    }
    assert_eq!(
        longest.1,
        "Ping 999ms Delay 99F Rollback 99 Watch delay 99 >>"
    );
    assert_eq!(longest.0, 50 * SMALL_CELL_W);
    watch_hud_line(
        &mut l,
        Lang::Ja,
        &WatchHudView {
            stats: Some(PeerStats::from_record(14, 1, 2)),
            delay_frames: 3,
            fast_forward: false,
        },
    );
    assert_eq!(l.as_str().len(), 43);
    assert!(text_width_plain(&spec, l.as_str()) > HUD_BOTTOM_TEXT_MAX_W);
}

#[test]
fn every_match_line_fits_before_the_timer() {
    use crate::frame::MAX_DELAY;
    use crate::overlay::MAX_TEXT;
    use crate::ui_layout::{HUD_TEXT_MAX_W, HUD_X, TIMER_LEFT, text_width, text_width_plain};
    let game = game_font_spec("");
    assert_eq!(
        text_width(&game, "a "),
        18,
        "英数字と空白は 9 画素（ゲームの文字）"
    );
    assert_eq!(
        text_width_plain(&game, "a "),
        14,
        "この行は 7 画素（GDI の文字）。空白も 7"
    );
    let plain = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    const { assert!(HUD_X + HUD_TEXT_MAX_W < TIMER_LEFT) };
    let mut l = LineBuf::new();
    let mut checked = 0u32;
    let mut widest = (0u32, String::new());
    for (lang, rewind) in Lang::ALL
        .into_iter()
        .flat_map(|lang| [None, Some(0), Some(99), Some(255)].map(|r| (lang, r)))
    {
        for rtt in [None, Some(0), Some(9), Some(99), Some(999), Some(9_999u32)] {
            for (latency, auto) in [
                (None, false),
                (Some(0), false),
                (Some(MAX_DELAY), false),
                (Some(MAX_DELAY), true),
            ] {
                hud_line(
                    &mut l,
                    lang,
                    &HudView {
                        latency,
                        rtt_ms: rtt,
                        recommend: rtt.map(|_| MAX_DELAY),
                        rewind,
                        auto,
                        ..HudView::default()
                    },
                );
                let s = l.as_str();
                assert!(s.chars().count() <= MAX_TEXT, "{s}");
                assert!(s.is_ascii(), "全角が混ざった: {s}");
                assert!(!s.contains("   "), "区切りが 3 つ空き以上: {s}");
                for spec in [&game, &plain] {
                    let w = text_width_plain(spec, s);
                    assert!(
                        w <= HUD_TEXT_MAX_W,
                        "「{s}」が {w} 画素（上限 {HUD_TEXT_MAX_W}）"
                    );
                    if w > widest.0 {
                        widest = (w, s.to_string());
                    }
                }
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 2 * 4 * 6 * 4, "言語 × 戻し × RTT × 遅れ");
    println!(
        "いちばん広い試合中の行: 「{}」 {} 画素 / 上限 {HUD_TEXT_MAX_W}",
        widest.1, widest.0
    );
    assert!(
        text_width(&game, &widest.1) > HUD_TEXT_MAX_W,
        "{}",
        widest.1
    );
}

#[test]
fn the_match_line_is_drawn_in_gdi_glyphs_seven_pixels_apart() {
    use crate::overlay::{GAME_ADVANCE, Vertex};
    use crate::ui_layout::{push_text, push_text_plain};
    let game = game_font_spec("");
    let mut l = LineBuf::new();
    hud_line(
        &mut l,
        Lang::Ja,
        &HudView {
            latency: Some(3),
            rtt_ms: Some(16),
            recommend: Some(1),
            rewind: None,
            ..HudView::default()
        },
    );
    let text = l.as_str();
    let mut out = [Vertex::default(); 6 * 64];
    let (x0, y0) = (6u32, 1u32);
    let rects = |out: &[Vertex], n: usize| -> Vec<(f32, f32, f32)> {
        (0..n / 6)
            .map(|q| {
                let (tl, bl) = (out[q * 6], out[q * 6 + 2]);
                (tl.x + 0.5, tl.y + 0.5, bl.y + 0.5)
            })
            .collect()
    };
    let glyphs: Vec<(usize, char)> = text
        .chars()
        .enumerate()
        .filter(|&(_, c)| c != ' ')
        .collect();
    let (n, used) = push_text_plain(&mut out, 0, &game, (x0, y0), text, 0xFFFF_FFFF, 1000);
    let quads = rects(&out, n);
    assert_eq!(quads.len(), glyphs.len(), "空白は四角を置かない: {text}");
    for (&(x, top, bottom), &(i, c)) in quads.iter().zip(&glyphs) {
        assert_eq!(x, (x0 + 7 * i as u32) as f32, "{c:?}（{i} 文字目）の左端");
        assert_eq!(
            (top, bottom),
            (y0 as f32, (y0 + 14) as f32),
            "{c:?} の高さ（枠 14）"
        );
    }
    assert_eq!(used, 7 * text.chars().count() as u32);
    let (n, used) = push_text(&mut out, 0, &game, (x0, y0), text, 0xFFFF_FFFF, 1000);
    let quads = rects(&out, n);
    assert_eq!(quads.len(), glyphs.len());
    for (&(x, top, bottom), &(i, c)) in quads.iter().zip(&glyphs) {
        assert_eq!(
            x,
            (x0 + GAME_ADVANCE * i as u32) as f32,
            "{c:?}（{i} 文字目）の左端"
        );
        assert_eq!(bottom - top, 12.0, "{c:?} はゲームの文字の高さ");
    }
    assert_eq!(used, GAME_ADVANCE * text.chars().count() as u32);
}

#[test]
fn the_rewind_window_is_the_max_of_the_last_sixty_frames() {
    let mut w = RewindWindow::new();
    assert_eq!(w.max(), 0);
    w.push(5);
    w.push(2);
    w.push(0);
    assert_eq!(w.max(), 5, "合計でも直近でもなく最大");
    for _ in 0..(REWIND_WINDOW - 3) {
        w.push(1);
    }
    assert_eq!(w.max(), 5, "ちょうど 60 フレーム前の値はまだ入っている");
    w.push(1);
    assert_eq!(w.max(), 2, "61 フレーム前の 5 は出ていき、次は 2");
    w.push(1);
    w.push(1);
    assert_eq!(w.max(), 1);
    w.push(100_000);
    assert_eq!(w.max(), 255);
}

#[test]
fn name_bands_put_the_seat_label_on_the_outer_side_and_never_pass_the_timer() {
    use crate::overlay::glyph_cells;
    use crate::ui_layout::{HUD_CELL_W, HUD_NAME_CELLS, HUD_NAME_MAX_W, text_width_plain};
    let mut l = LineBuf::new();
    name_band_line(&mut l, Lang::Ja, Seat::P1, b"Alice");
    assert_eq!(l.as_str(), "1P Alice");
    name_band_line(&mut l, Lang::Ja, Seat::P2, b"Bob x");
    assert_eq!(l.as_str(), "Bob x 2P");
    name_band_line(&mut l, Lang::Ja, Seat::P2, b"a\nb\x07");
    assert_eq!(l.as_str(), "a?b? 2P", "制御文字は ? にする");
    name_band_line(&mut l, Lang::Ja, Seat::P1, &[0xFF, 0xFE]);
    assert_eq!(l.as_str(), "1P ");
    let long = "あ".repeat(60);
    for seat in [Seat::P1, Seat::P2] {
        name_band_line(&mut l, Lang::Ja, seat, long.as_bytes());
        let s = l.as_str();
        let label = if seat == Seat::P1 { "1P " } else { " 2P" };
        assert!(
            s.starts_with(label) || s.ends_with(label),
            "ラベルが切れた: {s}"
        );
        let name: String = s.replace(label, "");
        assert!(name.chars().all(|c| c == 'あ'));
        let cells: u32 = name.chars().map(glyph_cells).sum();
        assert!(cells <= HUD_NAME_CELLS, "{cells}");
        assert!(cells + 2 > HUD_NAME_CELLS, "切りすぎ: {cells} 枠");
    }
    let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    assert_eq!(spec.cell_w, HUD_CELL_W, "文字の枠の幅が定数とずれた");
    let mut widest = 0;
    let names = [
        "W".repeat(32),
        "あ".repeat(10),
        "é".repeat(16),
        "ｱ".repeat(10),
        "a".repeat(32),
        "😀".repeat(8),
    ];
    for n in &names {
        assert!(n.len() <= crate::wire::NAME_MAX, "{n}");
        for seat in [Seat::P1, Seat::P2] {
            name_band_line(&mut l, Lang::Ja, seat, n.as_bytes());
            let w = text_width_plain(&spec, l.as_str());
            assert!(w <= HUD_NAME_MAX_W, "{} が {w} 画素", l.as_str());
            widest = widest.max(w);
        }
    }
    // 幅を測れていることの確認。いちばん広いのは半角32文字の名前（「1P 」と合わせて35文字 × 7画素 = 245画素）。
    assert_eq!(widest, 35 * 7);
}

#[test]
fn the_seat_label_range_is_exactly_the_two_label_characters_at_the_outer_end() {
    assert_eq!(
        T_HUD_SEAT_1.ja, T_HUD_SEAT_1.en,
        "語が日英で違うと範囲がずれる"
    );
    assert_eq!(T_HUD_SEAT_2.ja, T_HUD_SEAT_2.en);
    let mut l = LineBuf::new();
    let long = "あ".repeat(60);
    let mut n = 0;
    for lang in Lang::ALL {
        for (seat, label) in [(Seat::P1, "1P"), (Seat::P2, "2P")] {
            for name in ["Alice", "", "1P 2P", "2P", long.as_str()] {
                name_band_line(&mut l, lang, seat, name.as_bytes());
                let line = l.as_str();
                let r = name_band_label_range(seat, line).unwrap();
                assert_eq!(&line[r.clone()], label, "{line}");
                match seat {
                    Seat::P1 => assert_eq!(r.start, 0),
                    Seat::P2 => assert_eq!(r.end, line.len()),
                }
                n += 1;
            }
        }
    }
    assert_eq!(n, 2 * 2 * 5);
    assert_eq!(name_band_label_range(Seat::P1, "Alice 2P"), None);
    assert_eq!(name_band_label_range(Seat::P2, "1P Alice"), None);
    assert_eq!(name_band_label_range(Seat::P1, ""), None);
    assert_eq!(name_band_label_range(Seat::P2, "P"), None);
}

#[test]
fn the_status_line_at_the_bottom_stops_before_the_fps_text() {
    for lang in Lang::ALL {
        the_status_line_at_the_bottom_stops_before_the_fps_text_in(lang);
    }
}

fn the_status_line_at_the_bottom_stops_before_the_fps_text_in(lang: Lang) {
    use crate::frame::MAX_DELAY;
    use crate::ui_layout::{
        FPS_LEFT, FPS_RIGHT, GAME_SCREEN_W, HUD_BOTTOM_LEFT_MIN, HUD_BOTTOM_RIGHT,
        HUD_BOTTOM_TEXT_MAX_W, HUD_CELL_W, HUD_EDGE_X, HUD_TEXT_MAX_W, PAD, hud_bottom_cap,
        hud_right_text_x, text_width_plain,
    };
    const { assert!(HUD_BOTTOM_RIGHT + HUD_CELL_W <= FPS_LEFT) };
    const { assert!(HUD_BOTTOM_TEXT_MAX_W < HUD_TEXT_MAX_W) };
    assert_eq!(HUD_EDGE_X + HUD_BOTTOM_TEXT_MAX_W + PAD, HUD_BOTTOM_RIGHT);
    let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
    let mut l = LineBuf::new();
    let mut widest = (0u32, String::new());
    let mut checked = 0u32;
    for rewind in [None, Some(0), Some(9), Some(99)] {
        for rtt in [None, Some(0), Some(9), Some(99), Some(999u32)] {
            for (latency, auto) in [
                (None, false),
                (Some(0), false),
                (Some(MAX_DELAY), false),
                (Some(MAX_DELAY), true),
            ] {
                hud_line(
                    &mut l,
                    lang,
                    &HudView {
                        latency,
                        rtt_ms: rtt,
                        recommend: rtt.map(|_| MAX_DELAY),
                        rewind,
                        auto,
                        ..HudView::default()
                    },
                );
                let w = text_width_plain(&spec, l.as_str());
                assert!(
                    w <= HUD_BOTTOM_TEXT_MAX_W,
                    "「{}」が {w} 画素（下の帯の上限 {HUD_BOTTOM_TEXT_MAX_W}）",
                    l.as_str()
                );
                if w > widest.0 {
                    widest = (w, l.as_str().to_string());
                }
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 4 * 5 * 4);
    println!(
        "いちばん広い下の帯の行: 「{}」 {} 画素 / 上限 {HUD_BOTTOM_TEXT_MAX_W}",
        widest.1, widest.0
    );
    let mut widest_select = (0u32, String::new());
    for format in [Mode::Rollback, Mode::Delay] {
        for rtt in [None, Some(0), Some(9), Some(99), Some(999u32), Some(9_999)] {
            for latency in [None, Some(0), Some(8)] {
                for auto in [false, true] {
                    hud_line(
                        &mut l,
                        lang,
                        &HudView {
                            latency,
                            rtt_ms: rtt,
                            recommend: rtt.map(|_| 8),
                            auto,
                            format: Some(format),
                            ..HudView::default()
                        },
                    );
                    let w = text_width_plain(&spec, l.as_str());
                    assert!(
                        w <= HUD_BOTTOM_TEXT_MAX_W,
                        "「{}」が {w} 画素（下の帯の上限 {HUD_BOTTOM_TEXT_MAX_W}）",
                        l.as_str()
                    );
                    if w > widest_select.0 {
                        widest_select = (w, l.as_str().to_string());
                    }
                }
            }
        }
    }
    println!(
        "いちばん広いキャラセレクトの行: 「{}」 {} 画素 / 上限 {HUD_BOTTOM_TEXT_MAX_W}",
        widest_select.1, widest_select.0
    );
    hud_line(
        &mut l,
        lang,
        &HudView {
            latency: Some(MAX_DELAY),
            rtt_ms: Some(9_999),
            recommend: Some(MAX_DELAY),
            rewind: Some(255),
            ..HudView::default()
        },
    );
    assert!(text_width_plain(&spec, l.as_str()) > HUD_BOTTOM_TEXT_MAX_W);
    // 右下に右寄せで置いてもいちばん広い行の下地の左端がゲームのfps表示に重ならない。
    for w in [widest.0, widest_select.0] {
        let left = hud_right_text_x(GAME_SCREEN_W, w).saturating_sub(PAD);
        assert!(w > 0 && w <= hud_bottom_cap(GAME_SCREEN_W, true));
        assert!(
            left >= HUD_BOTTOM_LEFT_MIN,
            "右下の下地の左端 {left} が fps（右の縁 {FPS_RIGHT}）に近すぎる"
        );
    }
}
