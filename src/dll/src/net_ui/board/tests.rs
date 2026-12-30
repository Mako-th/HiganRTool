//! 盤の描画の検査。

use super::*;
use crate::net_ui::tests::{board, spec};
use higanr_core::overlay::{blit_quads, ui_glyphs};

#[test]
fn draw_board_stacks_rows_by_their_own_heights_so_gaps_are_shorter_than_a_row() {
    let s = spec();
    let (sw, sh) = (640u32, 480u32);
    let row_h = lay::row_height(&s);
    let rows = [
        ("対戦", RowStyle::Title),
        ("", RowStyle::GapSmall),
        ("> a", RowStyle::Selected),
        ("", RowStyle::GapMedium),
        ("b", RowStyle::Normal),
        ("c", RowStyle::Normal),
    ];
    let b = board();
    for (i, (text, style)) in rows.iter().enumerate() {
        b.set_row(i, text, *style);
    }
    b.set_menu_len(rows.len());
    b.set_show(SHOW_MENU);
    let mut batches: Vec<Vec<Vertex>> = Vec::new();
    draw_board(b, &s, sw, sh, &mut |v| batches.push(v.to_vec()));
    let styles: Vec<RowStyle> = rows.iter().map(|r| r.1).collect();
    let total = lay::rows_height(&s, &styles);
    assert_eq!(total, 4 * row_h + row_h / 3 + row_h / 2);
    let bx = lay::menu_box(sw, sh, total, 0);
    let border: Vec<f32> = batches[0][6..12].iter().map(|v| v.y).collect();
    let span = border.iter().cloned().fold(f32::MIN, f32::max)
        - border.iter().cloned().fold(f32::MAX, f32::min);
    assert_eq!(span, bx.h as f32, "枠の高さが行の高さの合計");
    // まとまりの0番目は枠の下地。1番目からは文字のある行が上から1行ずつ: 見出し・a・b・c。
    let top = |k: usize| batches[1 + k].iter().map(|v| v.y).fold(f32::MAX, f32::min);
    let at = |k: usize| top(k) - top(0);
    assert_eq!(at(1), (row_h + row_h / 3) as f32, "小さな隙間の分");
    assert_eq!(
        at(2),
        (2 * row_h + row_h / 3 + row_h / 2) as f32,
        "中くらいの隙間の分"
    );
    assert_eq!(
        at(3),
        (3 * row_h + row_h / 3 + row_h / 2) as f32,
        "隙間でない行は 1 行分"
    );
}

#[test]
fn draw_board_puts_the_menu_in_the_middle_and_the_lines_at_the_corners() {
    let s = spec();
    let (sw, sh) = (640u32, 480u32);
    let texels = vec![0xFFFF_FFFFu32; s.texel_count()];
    let b = board();
    let mut n = 0;
    assert_eq!(draw_board(b, &s, sw, sh, &mut |_| n += 1), 0);
    assert_eq!(n, 0);
    b.set_row(0, "接続コード", RowStyle::Title);
    b.set_row(1, "", RowStyle::Normal);
    b.set_row(2, "> 戻る", RowStyle::Selected);
    b.set_menu_len(3);
    b.set_show(SHOW_MENU);
    let mut canvas = vec![200u8; (sw * sh * 3) as usize];
    let mut batches = Vec::new();
    let got = draw_board(b, &s, sw, sh, &mut |v| {
        batches.push(v.to_vec());
        blit_quads(v, &texels, s.tex_w, s.tex_h, &mut canvas, sw, sh, 0, 0);
    });
    assert_eq!(got, 3);
    let px = |x: u32, y: u32| {
        let i = ((y * sw + x) * 3) as usize;
        [canvas[i], canvas[i + 1], canvas[i + 2]]
    };
    assert!(px(2, 2).iter().all(|&c| c < 100), "枠の外は暗い");
    let row_h = lay::row_height(&s);
    let w = lay::text_width(&s, "> 戻る").max(lay::text_width(&s, "接続コード"));
    let bx = lay::menu_box(sw, sh, 3 * row_h, w);
    assert_eq!(bx.x, (sw - bx.w) / 2);
    assert_eq!(px(bx.x, bx.y + bx.h / 2), [0xB0, 0xC0, 0xE0], "枠線");
    assert!(px(bx.x - 1, bx.y + bx.h / 2)[0] < 100);
    let _ = row_h;
    b.set_show(SHOW_TL0 | SHOW_HUD);
    b.set_row(ROW_TL0, "abc", RowStyle::Normal);
    b.set_row(ROW_HUD, "xy", RowStyle::Normal);
    let mut canvas = vec![0u8; (sw * sh * 3) as usize];
    let got = draw_board(b, &s, sw, sh, &mut |v| {
        blit_quads(v, &texels, s.tex_w, s.tex_h, &mut canvas, sw, sh, 0, 0);
    });
    assert_eq!(got, 2);
    let px = |x: u32, y: u32| {
        let i = ((y * sw + x) * 3) as usize;
        [canvas[i], canvas[i + 1], canvas[i + 2]]
    };
    assert_eq!(px(TL_X, TL_Y), [255, 255, 255]);
    assert_eq!(px(TL_X, TL_Y - lay::PAD - 1), [0, 0, 0]);
    // 通信の状態の行は下の枠の左に出る。帯は y = 465〜479、文字は x = `HUD_EDGE_X`・y = 466 から。
    // 下地は半透明の黒で背景と見分けがつかないので文字の白で見る。上の枠には何も描かない。
    let top = lay::hud_bottom_y(sh);
    assert_eq!(top, 465);
    assert_eq!(px(lay::HUD_EDGE_X, top + HUD_Y), [255, 255, 255]);
    assert_eq!(
        px(lay::HUD_EDGE_X, top + HUD_Y + 13),
        [255, 255, 255],
        "文字の枠は高さ 14（画面の最後の行 479 まで）"
    );
    assert_eq!(
        px(lay::HUD_EDGE_X, top - 1),
        [0, 0, 0],
        "帯の上には何も描かない"
    );
    assert_eq!(
        px(HUD_X, HUD_Y),
        [0, 0, 0],
        "上の枠の左（今までの試合中の行の置き場）には何も描かない"
    );
}

#[test]
fn a_too_long_band_is_cut_before_the_timer_and_the_fps_text() {
    // coreの幅の検査は文字の高さ14（半角7・全角14）で数えている。実物の高さを変えたらcoreの検査の表も合わせること。
    const { assert!(crate::overlay_win::FONT_HEIGHT == 14) };
    let s = spec();
    let long = "Delay* 9 (9)  Ping 4294967295ms  Rollback 255  ".repeat(3);
    for (row, bit, right_limit, max_w) in [
        (
            ROW_HUD,
            SHOW_HUD,
            lay::HUD_BOTTOM_RIGHT,
            lay::HUD_BOTTOM_TEXT_MAX_W,
        ),
        (ROW_WAIT, SHOW_WAIT, lay::HUD_RIGHT, HUD_TEXT_MAX_W),
        (ROW_NAME_L, SHOW_NAMES, lay::HUD_RIGHT, lay::HUD_NAME_MAX_W),
    ] {
        let b = board();
        b.set_row(row, &long, RowStyle::Normal);
        b.set_show(bit);
        let mut right = 0f32;
        let mut quads = 0usize;
        let got = draw_board(b, &s, 640, 480, &mut |v| {
            quads += v.len() / 6;
            for p in v {
                right = right.max(p.x);
            }
        });
        assert_eq!(got, 1, "行 {row}");
        assert!(
            right <= right_limit as f32,
            "行 {row}: 右端 {right} が {right_limit}"
        );
        let fit: String = {
            let mut w = 0;
            long.chars()
                .take_while(|&c| {
                    w += lay::text_width_plain(&s, &c.to_string());
                    w <= max_w
                })
                .collect()
        };
        let drawn = fit.chars().filter(|&c| c != ' ').count();
        assert!(drawn > 20, "{fit}");
        assert_eq!(quads, 1 + drawn, "行 {row}: {fit}");
    }
    let b = board();
    b.set_row(ROW_NAME_R, &long, RowStyle::Normal);
    b.set_show(SHOW_NAMES);
    let (mut left, mut right) = (f32::MAX, 0f32);
    let got = draw_board(b, &s, 640, 480, &mut |v| {
        for p in v {
            left = left.min(p.x);
            right = right.max(p.x);
        }
    });
    assert_eq!(got, 1);
    assert!(left >= (640 - lay::HUD_RIGHT) as f32 - 0.5, "左端 {left}");
    assert!(right <= 640.0, "右端 {right}");
}

/// 実物と同じ手順でゲームの文字（`!`〜`~`。`` ` ``を除く）を入れた文字の表。ゲームの文字は8 × 12の塗りつぶしで代用する。
fn game_font_spec() -> AtlasSpec {
    use higanr_core::overlay::{GAME_ADVANCE, GameGlyphSrc, apply_game_font, texels};
    let glyphs = ui_glyphs();
    let base = AtlasSpec::fit_game(7, 14, &glyphs).unwrap();
    let t = texels(&base, &vec![0u8; base.texel_count()]).unwrap();
    let px = vec![0xFFFF_FFFFu32; 8 * 12];
    let srcs: Vec<GameGlyphSrc> = (0x21u8..=0x7E)
        .filter(|&c| c != b'`')
        .map(|c| GameGlyphSrc {
            c: c as char,
            w: 8,
            h: 12,
            pixels: &px,
            quad_w: 8,
            quad_h: 12,
        })
        .collect();
    apply_game_font(&base, &t, &srcs, GAME_ADVANCE).unwrap().0
}

#[test]
fn the_waiting_line_is_drawn_like_the_match_line_and_never_over_it() {
    use higanr_core::overlay::GAME_ADVANCE;
    let s = game_font_spec();
    let text = "abcd";
    let b = board();
    b.set_row(ROW_WAIT, text, RowStyle::Normal);
    b.set_row(ROW_HUD, text, RowStyle::Normal);
    b.set_row(ROW_TL0, text, RowStyle::Normal);
    let batch = |show: u32| -> Vec<Vec<Vertex>> {
        b.set_show(show);
        let mut batches: Vec<Vec<Vertex>> = Vec::new();
        draw_board(b, &s, 640, 480, &mut |v| batches.push(v.to_vec()));
        batches
    };
    let hud = batch(SHOW_HUD);
    let wait = batch(SHOW_WAIT);
    assert_eq!((hud.len(), wait.len()), (1, 1));
    // 2つの行は置き場所だけが違う。頂点の座標の差が全部同じで色と文字の位置（u・v）も同じことを見る。
    let (dx, dy) = (hud[0][0].x - wait[0][0].x, hud[0][0].y - wait[0][0].y);
    assert_eq!(
        (dx, dy),
        (
            lay::HUD_EDGE_X as f32 - HUD_X as f32,
            lay::hud_bottom_y(480) as f32
        )
    );
    assert_eq!(hud[0].len(), wait[0].len());
    for (h, w) in hud[0].iter().zip(&wait[0]) {
        assert_eq!(
            (h.x - w.x, h.y - w.y, h.color, h.u, h.v),
            (dx, dy, w.color, w.u, w.v),
            "待っている行が試合中の行と同じ描き方でない"
        );
    }
    let lefts = |v: &[Vertex]| -> Vec<f32> { (1..v.len() / 6).map(|q| v[q * 6].x + 0.5).collect() };
    let step: Vec<f32> = lefts(&wait[0]).windows(2).map(|w| w[1] - w[0]).collect();
    assert_eq!(
        step, [7.0; 3],
        "ゲームの文字（{GAME_ADVANCE} 画素送り）で描いた"
    );
    // 両方のフラグが立っていれば通信の状態の行だけを描く。
    assert_eq!(batch(SHOW_HUD | SHOW_WAIT), hud);
    assert_eq!(
        batch(SHOW_NAMES | SHOW_WAIT),
        Vec::<Vec<Vertex>>::new(),
        "名前の帯の行が空なら何も描かず、待っている行も出さない"
    );
    assert_eq!(batch(SHOW_TL0).len(), 1, "左上の行は別の置き場");
    assert_ne!(batch(SHOW_TL0), hud);
    b.set_row(ROW_WAIT, &"abcdefghij".repeat(10), RowStyle::Normal);
    let mut right = 0f32;
    b.set_show(SHOW_WAIT);
    draw_board(b, &s, 640, 480, &mut |v| {
        for p in v {
            right = right.max(p.x);
        }
    });
    assert!(right <= lay::HUD_RIGHT as f32, "右端 {right}");
}

#[test]
fn the_match_row_alone_is_drawn_in_gdi_glyphs_on_a_game_font_table() {
    use higanr_core::overlay::GAME_ADVANCE;
    let s = game_font_spec();
    let b = board();
    b.set_row(ROW_TL0, "abcd", RowStyle::Normal);
    b.set_row(ROW_HUD, "abcd", RowStyle::Normal);
    b.set_show(SHOW_TL0 | SHOW_HUD);
    let mut batches: Vec<Vec<Vertex>> = Vec::new();
    let got = draw_board(b, &s, 640, 480, &mut |v| batches.push(v.to_vec()));
    assert_eq!(got, 2);
    let lefts = |v: &[Vertex]| -> Vec<f32> { (1..v.len() / 6).map(|q| v[q * 6].x + 0.5).collect() };
    let back_w = |v: &[Vertex]| v[1].x - v[0].x;
    let (tl, hud) = (&batches[0], &batches[1]);
    let step = |xs: Vec<f32>| -> Vec<f32> { xs.windows(2).map(|w| w[1] - w[0]).collect() };
    assert_eq!(step(lefts(hud)), [7.0; 3], "試合中の行は 7 画素送り");
    assert_eq!(back_w(hud), (4 * 7 + 2 * lay::PAD) as f32, "下地は文字の幅");
    assert_eq!(
        step(lefts(tl)),
        [GAME_ADVANCE as f32; 3],
        "左上の行はゲームの文字のまま"
    );
}

#[test]
fn the_small_status_line_stays_left_of_the_fps_and_inside_its_band() {
    let s = spec();
    let (sw, sh) = (640u32, 480u32);
    // 小さい文字の枠（左上の5 × 10）だけを不透明にした文字の表。ふつうの文字の描き方をすると透明で何も出ない。
    let mut texels = vec![0u32; s.texel_count()];
    for c in higanr_core::overlay::ASCII
        .iter()
        .filter_map(|&c| higanr_core::overlay::small_key(c))
    {
        let (ox, oy) = s.cell_origin(s.slot_of(c).unwrap());
        for y in oy..oy + higanr_core::overlay::SMALL_CELL_H {
            for x in ox..ox + higanr_core::overlay::SMALL_CELL_W {
                texels[(y * s.tex_w + x) as usize] = 0xFFFF_FFFF;
            }
        }
    }
    let longest = "Ping 999ms Delay 99F Rollback 99 Watch delay 99 >>";
    let ink = |style: RowStyle, text: &str| {
        let b = board();
        b.set_row(ROW_HUD, text, style);
        b.set_show(SHOW_HUD);
        let mut canvas = vec![0u8; (sw * sh * 3) as usize];
        draw_board(b, &s, sw, sh, &mut |v| {
            blit_quads(v, &texels, s.tex_w, s.tex_h, &mut canvas, sw, sh, 0, 0);
        });
        let mut r: Option<(u32, u32, u32, u32)> = None;
        for y in 0..sh {
            for x in 0..sw {
                let i = ((y * sw + x) * 3) as usize;
                if canvas[i] == 255 {
                    r = Some(match r {
                        None => (x, y, x, y),
                        Some((a, b, c, d)) => (a.min(x), b.min(y), c.max(x), d.max(y)),
                    });
                }
            }
        }
        r
    };
    let (x0, y0, x1, y1) = ink(RowStyle::Small, longest).expect("墨が出ない");
    let band_top = sh - HUD_BAND_H;
    assert!(
        (lay::HUD_EDGE_X..lay::HUD_EDGE_X + 5).contains(&x0),
        "左端 {x0}"
    );
    // 最後の文字（`>`）とfpsの文字（x = 284）の間に半角1文字分の隙間が残る（`HUD_BOTTOM_RIGHT` = 277）。
    assert!(x1 < lay::HUD_BOTTOM_RIGHT, "右端 {x1} が fps に近すぎる");
    assert!(
        x1 + 1 >= lay::HUD_EDGE_X + 50 * 5,
        "最長の行が途中で切れた（右端 {x1}）"
    );
    assert!(
        y0 >= band_top && y1 < sh - 1,
        "墨の y {y0}..{y1}（帯 {band_top}..{sh}）"
    );
    assert!(
        y1 - y0 < higanr_core::overlay::SMALL_CELL_H,
        "墨が文字の高さを越える"
    );
    assert_eq!(ink(RowStyle::Normal, "Ping 14ms"), None);
}

use higanr_core::end_outline::{RGB_1P, RGB_2P};

fn rgb_of(c: u32) -> [u8; 3] {
    [(c >> 16) as u8, (c >> 8) as u8, c as u8]
}

#[test]
fn the_name_bands_sit_at_both_top_corners_and_the_status_line_at_the_bottom_left() {
    let s = spec();
    let (sw, sh) = (640u32, 480u32);
    let texels = vec![0xFFFF_FFFFu32; s.texel_count()];
    let b = board();
    b.set_row(ROW_NAME_L, "1P ab", RowStyle::Normal);
    b.set_row(ROW_NAME_R, "cd 2P", RowStyle::Normal);
    b.set_row(ROW_HUD, "xy", RowStyle::Normal);
    b.set_show(SHOW_NAMES);
    let mut canvas = vec![0u8; (sw * sh * 3) as usize];
    let got = draw_board(b, &s, sw, sh, &mut |v| {
        blit_quads(v, &texels, s.tex_w, s.tex_h, &mut canvas, sw, sh, 0, 0);
    });
    assert_eq!(got, 2, "名前の旗だけなら名前の帯 2 つ");
    let px = |x: u32, y: u32| {
        let i = ((y * sw + x) * 3) as usize;
        [canvas[i], canvas[i + 1], canvas[i + 2]]
    };
    let white = [255, 255, 255];
    let (red, blue) = (rgb_of(RGB_1P), rgb_of(RGB_2P));
    let w_left = lay::text_width_plain(&s, "1P ab");
    let w_right = lay::text_width_plain(&s, "cd 2P");
    let w_label = lay::text_width_plain(&s, "1P");
    assert_eq!(px(lay::HUD_EDGE_X, HUD_Y), red, "1P の語は赤");
    assert_eq!(px(lay::HUD_EDGE_X + w_label - 1, HUD_Y), red);
    assert_eq!(
        px(lay::HUD_EDGE_X + w_label + 7, HUD_Y),
        white,
        "名前の文字は白のまま"
    );
    assert_eq!(
        px(lay::HUD_EDGE_X + w_left - 1, HUD_Y),
        white,
        "左の帯の最後の文字"
    );
    assert_eq!(
        px(lay::HUD_EDGE_X + w_left, HUD_Y),
        [0, 0, 0],
        "左の帯の文字が長い"
    );
    let right_end = sw - lay::HUD_EDGE_X;
    assert_eq!(
        px(right_end - 1, HUD_Y),
        blue,
        "右の帯の最後の文字が右端でない（2P の語は青）"
    );
    assert_eq!(px(right_end, HUD_Y), [0, 0, 0]);
    assert_eq!(
        px(right_end - lay::text_width_plain(&s, "2P"), HUD_Y),
        blue,
        "2P の語の最初の文字"
    );
    assert_eq!(
        px(right_end - lay::text_width_plain(&s, "2P") - 1, HUD_Y),
        [0, 0, 0],
        "名前と語の間の空白"
    );
    assert_eq!(px(right_end - w_right, HUD_Y), white, "右の帯の最初の文字");
    assert_eq!(px(right_end - w_right - 1, HUD_Y), [0, 0, 0]);
    assert_eq!(
        px(lay::HUD_EDGE_X, lay::hud_bottom_y(sh) + HUD_Y),
        [0, 0, 0]
    );
    b.set_show(SHOW_NAMES | SHOW_HUD);
    let mut n = 0;
    let mut canvas = vec![0u8; (sw * sh * 3) as usize];
    draw_board(b, &s, sw, sh, &mut |v| {
        n += 1;
        blit_quads(v, &texels, s.tex_w, s.tex_h, &mut canvas, sw, sh, 0, 0);
    });
    assert_eq!(n, 3);
    let i = ((((lay::hud_bottom_y(sh) + HUD_Y) * sw) + lay::HUD_EDGE_X) * 3) as usize;
    assert_eq!(&canvas[i..i + 3], &white);
}

/// 全部白の文字の表で`b`を描き、`y >= from_y`の白い画素を囲む矩形`(x0, y0, x1, y1)`を返す。
fn white_ink(b: &Board, from_y: u32) -> Option<(u32, u32, u32, u32)> {
    let s = spec();
    let (sw, sh) = (640u32, 480u32);
    let texels = vec![0xFFFF_FFFFu32; s.texel_count()];
    let mut canvas = vec![0u8; (sw * sh * 3) as usize];
    draw_board(b, &s, sw, sh, &mut |v| {
        blit_quads(v, &texels, s.tex_w, s.tex_h, &mut canvas, sw, sh, 0, 0);
    });
    let mut r: Option<(u32, u32, u32, u32)> = None;
    for y in from_y..sh {
        for x in 0..sw {
            if canvas[((y * sw + x) * 3) as usize] == 255 {
                r = Some(match r {
                    None => (x, y, x, y),
                    Some((a, b, c, d)) => (a.min(x), b.min(y), c.max(x), d.max(y)),
                });
            }
        }
    }
    r
}

#[test]
fn the_status_line_on_the_right_is_right_aligned_and_never_reaches_the_fps_text() {
    let s = spec();
    let top = lay::hud_bottom_y(480);
    let b = board();
    b.set_row(ROW_HUD, "xy", RowStyle::Normal);
    b.set_show(SHOW_HUD);
    assert_eq!(
        white_ink(b, top).map(|r| r.0),
        Some(lay::HUD_EDGE_X),
        "既定は左下"
    );
    b.set_hud_right(true);
    let w = lay::text_width_plain(&s, "xy");
    let (x0, y0, x1, y1) = white_ink(b, top).expect("右下に出ない");
    assert_eq!(
        (x0, x1),
        (640 - lay::HUD_EDGE_X - w, 640 - lay::HUD_EDGE_X - 1),
        "右端から HUD_EDGE_X あけて右寄せ"
    );
    assert_eq!((y0, y1), (top + HUD_Y, top + HUD_Y + 13));
    // 上限いっぱいの長い行でもfpsの文字（x = 284〜351）に重ならない。
    let longest = "Delay* 9 (9)  Ping 4294967295ms  Rollback 255  ".repeat(3);
    for right in [false, true] {
        b.set_row(ROW_HUD, &longest, RowStyle::Normal);
        b.set_hud_right(right);
        let (x0, _, x1, _) = white_ink(b, top).unwrap();
        let (lo, hi) = if right {
            (lay::HUD_BOTTOM_LEFT_MIN, 640 - lay::HUD_EDGE_X)
        } else {
            (lay::HUD_EDGE_X, lay::HUD_BOTTOM_RIGHT)
        };
        assert!(
            x0 >= lo && x1 < hi,
            "right={right}: 墨 {x0}..{x1} が {lo}..{hi} の外"
        );
        assert!(
            x1 < lay::FPS_LEFT || x0 > lay::FPS_RIGHT,
            "right={right}: 墨 {x0}..{x1} が fps（{}..{}）に重なる",
            lay::FPS_LEFT,
            lay::FPS_RIGHT
        );
        assert!(
            x1 - x0 + 1 >= 200,
            "right={right}: 長い行が途中で切れすぎ（{x0}..{x1}）"
        );
    }
}

#[test]
fn a_banded_text_colors_only_the_accent_range_and_is_cut_by_the_total_width() {
    let s = spec();
    let (base, hot) = (0xFFFF_FFFFu32, SEAT_COLOR_1P);
    let mut out = [Vertex::default(); 120];
    let colors =
        |out: &[Vertex], n: usize| -> Vec<u32> { (0..n / 6).map(|q| out[q * 6].color).collect() };
    // 「1P」の2文字だけが赤。空白は四角を作らない。
    let n = push_banded(
        &mut out,
        0,
        &s,
        (2, 1),
        "1P ab",
        (base, Some((0..2, hot))),
        1000,
    );
    assert_eq!(colors(&out, n), vec![hot, hot, base, base]);
    // 色を変える範囲が末尾にある場合（2Pの帯）。
    let n = push_banded(
        &mut out,
        0,
        &s,
        (2, 1),
        "ab 2P",
        (base, Some((3..5, hot))),
        1000,
    );
    assert_eq!(colors(&out, n), vec![base, base, hot, hot]);
    // 幅21は3文字分。「1P」と空白で終わり、名前は描かない。
    let n = push_banded(
        &mut out,
        0,
        &s,
        (2, 1),
        "1P ab",
        (base, Some((0..2, hot))),
        21,
    );
    assert_eq!(colors(&out, n), vec![hot, hot]);
    // 途中で切れたら残った幅に後ろの文字を詰めて描かない。
    let n = push_banded(
        &mut out,
        0,
        &s,
        (2, 1),
        "ab 2P",
        (base, Some((3..5, hot))),
        20,
    );
    assert_eq!(colors(&out, n), vec![base, base]);
    // 範囲が文字の境目に合わないか逆向きなら色を変えない。
    let reversed = core::ops::Range { start: 2, end: 1 };
    for bad in [1..2, reversed, 0..9] {
        let n = push_banded(
            &mut out,
            0,
            &s,
            (2, 1),
            "あb",
            (base, Some((bad, hot))),
            1000,
        );
        assert_eq!(colors(&out, n), vec![base, base]);
    }
    let n = push_banded(&mut out, 0, &s, (2, 1), "ab", (base, None), 1000);
    assert_eq!(colors(&out, n), vec![base, base]);
}
