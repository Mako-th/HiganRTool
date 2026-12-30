//! ゲームの画面に重ねて出す文字と四角形の頂点を作る。D3D8は呼ばない。
//! 渡された左上の座標（画素）から四角形（`push_rect`）・1行の文字（`push_text`）・画面の中央のメニューの枠（`menu_box`）を作る。
//! `overlay::layout_line`は右下に1行を置くだけなのでほかの場所に出すものはここで作る。
//! 文字の幅と表にない文字を`?`にする決まりは`layout_line`と同じ（`overlay::resolve`）。
//!
//! ゲームのスレッドで毎フレーム呼ぶので確保もパニックもしない。頂点は呼び手の配列に書き、入らない分は書かない。
//! 呼び手はメニューを1行ずつ`DrawPrimitiveUP`で描く。1行は最大`MAX_TEXT`文字（`MAX_VERTS`頂点）なのでスタックの小さい配列で足りる。
//! デバイスの状態の保存と復元は全部の行で1回にまとめる（`overlay_win::draw_with_saved_state`）。
#![forbid(unsafe_code)]

use crate::overlay::{
    AtlasSpec, Face, MAX_TEXT, SMALL_CELL_H, Vertex, glyph_cells, glyph_quad, quad, resolve,
    resolve_plain, resolve_small, slot_uv,
};

/// 文字の幅と絵を決める関数。`overlay::resolve`のほかに、ゲームの文字を使わない`resolve_plain`と小さい文字の`resolve_small`がある。
type Resolver = fn(&AtlasSpec, char, Option<u32>) -> (u32, Face);

/// 右寄せの印。行の中のこの文字より後ろを右端に揃えて描く。印は描かず幅も持たない。効くのは最初の1つだけ。
/// 右端は、行全体を半角の枠の数（`glyph_cells`）で数え、1枠を空白の幅とした位置。
/// ゲームの文字は英数字が9画素・全角が14画素で全角が半角2つ分にならない。空白で詰めて右に寄せるとずれるのでこの印を使う。
/// 前の文字に重なるときは前の文字の直後から描く。
pub const ALIGN_RIGHT: char = '\u{1F}';

/// `ALIGN_RIGHT`のある行の(印より後ろを描き始めるx, 印より後ろの幅)。印がなければ`None`。
fn align_right_at(spec: &AtlasSpec, text: &str, by: Resolver) -> Option<(u32, u32)> {
    let fallback = spec.slot_of('?');
    let (mut cells, mut before, mut rest, mut seen) = (0u32, 0u32, 0u32, false);
    for c in text.chars().take(MAX_TEXT) {
        if c == ALIGN_RIGHT {
            seen = true;
            continue;
        }
        cells += glyph_cells(c);
        let w = by(spec, c, fallback).0;
        if seen {
            rest = rest.saturating_add(w);
        } else {
            before = before.saturating_add(w);
        }
    }
    let right = cells.saturating_mul(by(spec, ' ', fallback).0);
    seen.then(|| (right.saturating_sub(rest).max(before), rest))
}

/// 行の下地の余白（画素。`overlay::STYLE_DEFAULT.pad`と同じ）。
pub const PAD: u32 = 2;
/// 中央の枠の内側の余白（画素）。
pub const BOX_MARGIN: u32 = 10;
/// 枠線の太さ（画素）。
pub const BORDER: u32 = 2;
/// 画面から枠までの最小の余白。
pub const SCREEN_MARGIN: u32 = 4;

/// 画面を暗くする色（ARGB。黒の α 0xA0）。
pub const COLOR_DIM: u32 = 0xA000_0000;
/// 枠の下地・枠線。
pub const COLOR_BOX: u32 = 0xF010_1830;
pub const COLOR_BORDER: u32 = 0xFFB0_C0E0;
/// 文字の色: ふつう / 選択中の項目 / 見出し / 補足（キーの行） / 断り・失敗。
pub const COLOR_TEXT: u32 = 0xFFFF_FFFF;
pub const COLOR_SELECTED: u32 = 0xFFFF_E060;
pub const COLOR_TITLE: u32 = 0xFF90_D0FF;
pub const COLOR_HINT: u32 = 0xFFA0_A8B8;
pub const COLOR_WARN: u32 = 0xFFFF_A070;
/// 新しいバージョンの知らせの色（薄い赤）。
pub const COLOR_NOTICE: u32 = 0xFFFF_9090;
/// 左上の行と上下の枠の帯の下地（半透明の黒）。
pub const COLOR_LINE_BACK: u32 = 0x9000_0000;

/// 上の枠の左に出す「待機中」の行の文字の枠の左上（画素）。`HUD_Y`と帯の高さ`HUD_BAND_H`は試合中の帯にも使う。
/// 下地は文字の左右に`PAD`ずつ広げ、y = 0 から`HUD_BAND_H`の高さ。
pub const HUD_X: u32 = 6;
pub const HUD_Y: u32 = 1;
pub const HUD_BAND_H: u32 = 15;
/// ゲームの真ん中のタイマー（「00:03」）の文字の左端（x）。実機の画面の画像3枚で測った値。ゲームのコードからは取得していない。
pub const TIMER_LEFT: u32 = 299;
/// 上の枠の左に出す行と名前の帯の下地の右端の上限（このxは含まない）。
/// 文字の終わり（`HUD_X + HUD_TEXT_MAX_W` = 288）からタイマーまで11画素空く。ゲームの英数字1文字の送り（`overlay::GAME_ADVANCE` = 9）より広い。
/// 狭いと行の最後の数字がタイマーの数字とつながって読める。
pub const HUD_RIGHT: u32 = 290;
const _: () = assert!(
    HUD_RIGHT - PAD + crate::overlay::GAME_ADVANCE < TIMER_LEFT,
    "行の文字の終わりとタイマーの間に、英数字 1 文字ぶんより広い隙間を置く"
);
/// 上の枠の左の行に使える文字の幅（画素）。越える文字は描く側（`push_text_plain`の`max_w`）が落とす。
/// この行はGDIの文字（半角7画素）で描く（`text_width_plain`）。
pub const HUD_TEXT_MAX_W: u32 = HUD_RIGHT - HUD_X - PAD;

/// 帯の文字（GDIの文字）の半角の幅（画素）。`overlay_win`が文字の高さ14の半分を切り上げて作る。
pub const HUD_CELL_W: u32 = 7;

/// 試合中の帯（上の名前と下の通信の状態）の文字から画面の端までの間（画素）。
/// 下地は文字の左右に`PAD`ずつ広げるので画面の端に接する。
pub const HUD_EDGE_X: u32 = PAD;

/// 名前の帯に使える文字の幅（画素）。上の枠の左に「1P 名前」、右に「名前 2P」（右寄せ）を出す。
/// 左右とも中央のタイマーに届かない幅にする。
pub const HUD_NAME_MAX_W: u32 = HUD_RIGHT - HUD_EDGE_X - PAD;
/// 名前に使える枠の数（半角1枠、全角2枠）。ラベル「1P 」「 2P」の3枠を引いた残り。
/// 名前はHELLOで32バイトまでなのでふつうは切れない。
pub const HUD_NAME_CELLS: u32 = HUD_NAME_MAX_W / HUD_CELL_W - 3;
const _: () = assert!(HUD_NAME_CELLS >= 32, "半角 32 文字の名前は切らずに収まる");

/// 下の枠の帯の上端（y）。帯は画面の下端までの高さ`HUD_BAND_H`。文字の枠の上端はこの`HUD_Y`下。
pub fn hud_bottom_y(screen_h: u32) -> u32 {
    screen_h.saturating_sub(HUD_BAND_H)
}
/// 下の枠の中央に出るゲームのfps表示（「60.00fps」）の文字の左端（x）。実機の画面の画像1枚で測った値。
pub const FPS_LEFT: u32 = 284;
/// 左下の通信の状態の行の下地の右端の上限（このxは含まない）。fpsの文字まで半角1文字分空ける。
/// 実際に出る一番長い行（39文字 = 273画素）がちょうど収まる。
pub const HUD_BOTTOM_RIGHT: u32 = FPS_LEFT - HUD_CELL_W;
/// 左下の通信の状態の行に使える文字の幅（画素）。越える文字は描く側（`push_text_plain`の`max_w`）が落とす。
pub const HUD_BOTTOM_TEXT_MAX_W: u32 = HUD_BOTTOM_RIGHT - HUD_EDGE_X - PAD;

/// fps表示の文字の右端（x）。`FPS_LEFT`と同じ画像で測った値。
pub const FPS_RIGHT: u32 = 352;
/// 右下に出すときの下地の左端の下限。fpsの文字まで半角1文字分空ける。
pub const HUD_BOTTOM_LEFT_MIN: u32 = FPS_RIGHT + HUD_CELL_W;

/// 通信の状態の行に使える文字の幅（画素）。`right`は右下に出すかどうか。
/// 右下では画面の幅が狭いほど短くし、下地がfps表示に重ならないようにする。上限は左下と同じ。
pub const fn hud_bottom_cap(screen_w: u32, right: bool) -> u32 {
    if !right {
        return HUD_BOTTOM_TEXT_MAX_W;
    }
    let room = screen_w.saturating_sub(HUD_EDGE_X + PAD + HUD_BOTTOM_LEFT_MIN);
    if room < HUD_BOTTOM_TEXT_MAX_W {
        room
    } else {
        HUD_BOTTOM_TEXT_MAX_W
    }
}
/// ゲームの画面の幅（画素）。fps表示の位置はこの幅で測った。
pub const GAME_SCREEN_W: u32 = 640;
const _: () = assert!(
    hud_bottom_cap(GAME_SCREEN_W, true) == HUD_BOTTOM_TEXT_MAX_W,
    "右下でも左下と同じ最長の行が収まる"
);

/// 右寄せの行の文字の左端（x）。`w`は文字の幅。文字の右端は画面の右端から`HUD_EDGE_X`内側になる。
pub fn hud_right_text_x(screen_w: u32, w: u32) -> u32 {
    screen_w.saturating_sub(HUD_EDGE_X.saturating_add(w))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RowStyle {
    #[default]
    Normal = 0,
    Selected = 1,
    Title = 2,
    Hint = 3,
    Warn = 4,
    /// 新しいバージョンの知らせ（`COLOR_NOTICE`）。
    Notice = 9,
    /// 小さい文字（`overlay::SMALL_CELL_H`）の行。色は`Normal`と同じ。観戦者の左下の通信の状態の行だけに使う。
    Small = 5,
    /// 文字のない隙間の行。高さはふつうの行の1/3と1/2。
    GapSmall = 6,
    GapMedium = 7,
}

impl RowStyle {
    const ALL: [RowStyle; 9] = [
        RowStyle::Normal,
        RowStyle::Selected,
        RowStyle::Title,
        RowStyle::Hint,
        RowStyle::Warn,
        RowStyle::Notice,
        RowStyle::Small,
        RowStyle::GapSmall,
        RowStyle::GapMedium,
    ];

    /// アトミック変数のワードに詰める番号。
    pub fn code(self) -> u32 {
        self as u32
    }

    pub fn from_code(c: u32) -> RowStyle {
        RowStyle::ALL
            .into_iter()
            .find(|s| s.code() == c)
            .unwrap_or_default()
    }

    pub fn color(self) -> u32 {
        match self {
            RowStyle::Normal | RowStyle::Small | RowStyle::GapSmall | RowStyle::GapMedium => {
                COLOR_TEXT
            }
            RowStyle::Selected => COLOR_SELECTED,
            RowStyle::Title => COLOR_TITLE,
            RowStyle::Hint => COLOR_HINT,
            RowStyle::Warn => COLOR_WARN,
            RowStyle::Notice => COLOR_NOTICE,
        }
    }

    /// 行の高さ（画素）。`row_h`は文字の行の高さ（`row_height`）。
    pub fn height(self, row_h: u32) -> u32 {
        match self {
            RowStyle::GapSmall => row_h / 3,
            RowStyle::GapMedium => row_h / 2,
            _ => row_h,
        }
    }
}

pub fn row_height(spec: &AtlasSpec) -> u32 {
    spec.cell_h + 2 * PAD
}

/// 並んだ行の高さの合計（画素）。メニューの枠の高さになる。前の行までを渡せば次の行の上端の位置になる。
pub fn rows_height(spec: &AtlasSpec, styles: &[RowStyle]) -> u32 {
    let row_h = row_height(spec);
    styles.iter().map(|s| s.height(row_h)).sum()
}

/// 1行の幅（画素）。`push_text`が描く幅と同じで、表にない文字は`?`の幅、`MAX_TEXT`文字より後ろは数えない。
pub fn text_width(spec: &AtlasSpec, text: &str) -> u32 {
    width_by(spec, text, resolve)
}

/// 小さい文字で描く行の幅（`overlay::resolve_small`）。観戦者の左下の行に使う。
pub fn text_width_small(spec: &AtlasSpec, text: &str) -> u32 {
    width_by(spec, text, resolve_small)
}

/// 小さい文字を帯の縦の真ん中に描くときのy。`push_text_small`に渡す。`band_y`は帯の上端。
/// 小さい文字の絵は高さ`cell_h`の枠の下端に揃う（`Face::Game`）ので絵の下端から枠の高さを引く。
pub fn small_text_y(spec: &AtlasSpec, band_y: u32) -> u32 {
    (band_y + HUD_BAND_H.div_ceil(2) + SMALL_CELL_H.div_ceil(2)).saturating_sub(spec.cell_h)
}

/// ゲームの文字を使わない`text_width`。`push_text_plain`が描く幅と同じで、英数字もGDIの文字の幅で数える。
pub fn text_width_plain(spec: &AtlasSpec, text: &str) -> u32 {
    width_by(spec, text, resolve_plain)
}

fn width_by(spec: &AtlasSpec, text: &str, by: Resolver) -> u32 {
    if let Some((x, rest)) = align_right_at(spec, text, by) {
        return x.saturating_add(rest);
    }
    let fallback = spec.slot_of('?');
    text.chars()
        .take(MAX_TEXT)
        .map(|c| by(spec, c, fallback).0)
        .fold(0u32, u32::saturating_add)
}

/// 四角形1つを`out[at..]`へ書く。左上`(x, y)`・幅`w`・高さ`h`（画素）。戻り値は次に書く位置。入らなければ`at`のまま。
pub fn push_rect(
    out: &mut [Vertex],
    at: usize,
    spec: &AtlasSpec,
    (x, y, w, h): (u32, u32, u32, u32),
    color: u32,
) -> usize {
    if w == 0 || h == 0 {
        return at;
    }
    let px = [
        x as f32,
        y as f32,
        x.saturating_add(w) as f32,
        y.saturating_add(h) as f32,
    ];
    if quad(out, at, px, slot_uv(spec, spec.solid_slot()), color) {
        at + 6
    } else {
        at
    }
}

/// 1行の文字を`out[at..]`へ書く。`pos`は文字の枠の左上。
/// 幅が`max_w`を越える文字・`MAX_TEXT`文字を越える文字・`out`に入らない文字は落とす。
/// 戻り値は(次に書く位置, 描いた幅)。下地は書かないので呼び手が`push_rect`で書く。
pub fn push_text(
    out: &mut [Vertex],
    at: usize,
    spec: &AtlasSpec,
    pos: (u32, u32),
    text: &str,
    color: u32,
    max_w: u32,
) -> (usize, u32) {
    push_by(out, at, spec, pos, text, color, max_w, resolve)
}

/// ゲームの文字を使わない`push_text`。
/// 英数字もGDIの文字（高さ`cell_h`・半角`cell_w`）で描き、空白も同じ幅で進む（`overlay::resolve_plain`）。
/// 拡大縮小はしない。補間しないで描くので縮めると文字が崩れる。
pub fn push_text_plain(
    out: &mut [Vertex],
    at: usize,
    spec: &AtlasSpec,
    pos: (u32, u32),
    text: &str,
    color: u32,
    max_w: u32,
) -> (usize, u32) {
    push_by(out, at, spec, pos, text, color, max_w, resolve_plain)
}

/// 小さい文字の`push_text_plain`。観戦者の左下の行に使う。`pos`のyは`small_text_y`で求める。
pub fn push_text_small(
    out: &mut [Vertex],
    at: usize,
    spec: &AtlasSpec,
    pos: (u32, u32),
    text: &str,
    color: u32,
    max_w: u32,
) -> (usize, u32) {
    push_by(out, at, spec, pos, text, color, max_w, resolve_small)
}

// 引数が8つになるのは`push_text`の7つに文字の決め方を足したため。
#[allow(clippy::too_many_arguments)]
fn push_by(
    out: &mut [Vertex],
    at: usize,
    spec: &AtlasSpec,
    (x, y): (u32, u32),
    text: &str,
    color: u32,
    max_w: u32,
    by: Resolver,
) -> (usize, u32) {
    let fallback = spec.slot_of('?');
    let align = align_right_at(spec, text, by);
    let mut aligned = false;
    let mut at = at;
    let mut used = 0u32;
    for c in text.chars().take(MAX_TEXT) {
        if c == ALIGN_RIGHT {
            if let (Some((x, _)), false) = (align, aligned) {
                used = x;
                aligned = true;
            }
            continue;
        }
        let (w, face) = by(spec, c, fallback);
        if used.saturating_add(w) > max_w {
            break;
        }
        let gx = x.saturating_add(used) as f32;
        let placed = glyph_quad(spec, face, gx, y, w);
        if let Some((px, uv)) = placed {
            if !quad(out, at, px, uv, color) {
                break;
            }
            at += 6;
        }
        used += w;
    }
    (at, used)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuBox {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    /// 1行目の文字の枠の左上。行`i`の枠の上端は`text_y`に前の行までの高さ（`RowStyle::height`）を足した所。
    pub text_x: u32,
    pub text_y: u32,
    /// 使える文字の幅。越える文字は`push_text`が落とす。
    pub text_w: u32,
}

/// メニューの枠を画面の中央に置く。`rows_h`は行の高さの合計（`rows_height`）、`max_text_w`は一番広い行の幅。
/// 画面に入りきらなければ余白（`SCREEN_MARGIN`）を残して縮める。入らない文字は`text_w`で切れる。
pub fn menu_box(screen_w: u32, screen_h: u32, rows_h: u32, max_text_w: u32) -> MenuBox {
    let want_w = max_text_w.saturating_add(2 * (BOX_MARGIN + BORDER));
    let want_h = rows_h.saturating_add(2 * (BOX_MARGIN + BORDER));
    let w = want_w.min(screen_w.saturating_sub(2 * SCREEN_MARGIN));
    let h = want_h.min(screen_h.saturating_sub(2 * SCREEN_MARGIN));
    let x = screen_w.saturating_sub(w) / 2;
    let y = screen_h.saturating_sub(h) / 2;
    MenuBox {
        x,
        y,
        w,
        h,
        text_x: x + BOX_MARGIN + BORDER,
        text_y: y + BOX_MARGIN + BORDER,
        text_w: w.saturating_sub(2 * (BOX_MARGIN + BORDER)),
    }
}

/// メニューの後ろの四角形を`out`の先頭から書く。画面を暗くする四角・枠線・枠の下地の3つ。戻り値は書いた頂点の数（`MENU_BACK_VERTS`）。
pub fn push_menu_back(
    out: &mut [Vertex],
    spec: &AtlasSpec,
    screen_w: u32,
    screen_h: u32,
    b: &MenuBox,
) -> usize {
    let mut at = push_rect(out, 0, spec, (0, 0, screen_w, screen_h), COLOR_DIM);
    at = push_rect(out, at, spec, (b.x, b.y, b.w, b.h), COLOR_BORDER);
    push_rect(
        out,
        at,
        spec,
        (
            b.x + BORDER,
            b.y + BORDER,
            b.w.saturating_sub(2 * BORDER),
            b.h.saturating_sub(2 * BORDER),
        ),
        COLOR_BOX,
    )
}

/// `push_menu_back`が書く頂点の数（四角3つ）。
pub const MENU_BACK_VERTS: usize = 18;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::{blit_quads, ui_glyphs};

    fn spec() -> AtlasSpec {
        AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap()
    }

    /// 全面が不透明な白のテクスチャ（頂点の色がそのまま画素の色になる）。
    fn white(spec: &AtlasSpec) -> Vec<u32> {
        vec![0xFFFF_FFFF; spec.texel_count()]
    }

    fn pixel(canvas: &[u8], w: u32, x: u32, y: u32) -> [u8; 3] {
        let i = (y as usize * w as usize + x as usize) * 3;
        [canvas[i], canvas[i + 1], canvas[i + 2]]
    }

    #[test]
    fn align_right_ends_the_rest_at_the_cell_column_and_draws_no_mark() {
        use crate::overlay::{GAME_ADVANCE, GameGlyphSrc, apply_game_font, texels};
        let base = AtlasSpec::fit_game(7, 14, &ui_glyphs()).unwrap();
        let t = texels(&base, &vec![0; base.texel_count()]).unwrap();
        let px = vec![0xFFFF_FFFFu32; 13 * 12];
        let gs: Vec<GameGlyphSrc> = ['A', 'B']
            .iter()
            .map(|&c| GameGlyphSrc {
                c,
                w: 13,
                h: 12,
                pixels: &px,
                quad_w: 13,
                quad_h: 12,
            })
            .collect();
        let (game, _) = apply_game_font(&base, &t, &gs, GAME_ADVANCE).unwrap();
        let m = ALIGN_RIGHT;
        // 7枠（AB・空白・◀◀）の右端は7 × 9。◀◀は28画素なので35から描く（印がなければ27から）。
        let line = format!("AB {m}◀◀");
        let mut out = [Vertex::default(); 64];
        let (at, used) = push_text(&mut out, 0, &game, (100, 50), &line, 0xFFFF_FFFF, 400);
        assert_eq!((at, used), (24, 63), "印は四角形を作らない");
        assert_eq!(text_width(&game, &line), 63);
        assert_eq!(out[2 * 6].x + 0.5, 135.0, "◀ の左端");
        assert_eq!(
            text_width(&game, "AB ◀◀"),
            55,
            "印が無いと右端が8画素足りない"
        );
        // GDIの文字（全角 = 半角2つ）では印の有無で位置が変わらない。
        let plain = spec();
        assert_eq!(text_width(&plain, &line), text_width(&plain, "AB ◀◀"));
        let (_, used) = push_text(&mut out, 0, &plain, (0, 0), &line, 0xFFFF_FFFF, 400);
        assert_eq!(used, 49);
        // 2つ目の印は効かない: 右端は4枠 × 9、Bは最初の印が決めた13から続けて描く。
        assert_eq!(text_width(&game, &format!("A{m}B{m}◀")), 36);
    }

    #[test]
    fn menu_text_centers_a_game_glyph_wider_than_the_advance_on_its_cell() {
        use crate::overlay::{GAME_ADVANCE, GameGlyphSrc, apply_game_font, texels};
        let base = AtlasSpec::fit_game(7, 14, &ui_glyphs()).unwrap();
        let t = texels(&base, &vec![0; base.texel_count()]).unwrap();
        let px = vec![0xFFFF_FFFFu32; 13 * 12];
        let gs: Vec<GameGlyphSrc> = ['A', 'B']
            .iter()
            .map(|&c| GameGlyphSrc {
                c,
                w: 13,
                h: 12,
                pixels: &px,
                quad_w: 13,
                quad_h: 12,
            })
            .collect();
        let (s, _) = apply_game_font(&base, &t, &gs, GAME_ADVANCE).unwrap();
        let mut out = [Vertex::default(); 64];
        let (at, used) = push_text(&mut out, 0, &s, (100, 50), "AB◀", 0xFFFF_FFFF, 400);
        assert_eq!((at, used), (18, 9 + 9 + 14));
        let left = |q: usize| out[q * 6].x + 0.5;
        assert_eq!(
            left(0),
            98.0,
            "絵 13 画素の真ん中を枠 100..109 の真ん中に（2 画素左から）"
        );
        assert_eq!(left(1), 107.0);
        assert_eq!(left(2), 118.0, "GDI の文字は枠の左端のまま");
    }

    #[test]
    fn widths_follow_the_glyph_cells_and_the_question_mark_fallback() {
        let s = spec();
        assert_eq!(text_width(&s, ""), 0);
        assert_eq!(text_width(&s, "ab"), 14, "半角 2 文字 = 7 × 2");
        assert_eq!(text_width(&s, "接続"), 28, "全角 2 文字 = 14 × 2");
        assert_eq!(text_width(&s, "接続 ab"), 28 + 7 + 14);
        // 表にない文字（`鬱`）は`?`（半角1枠）で数える。描く文字と同じ。
        assert!(s.slot_of('鬱').is_none() && s.slot_of('?').is_some());
        assert_eq!(text_width(&s, "鬱"), 7, "描く文字（`?`）の 1 枠で進む");
        let long: String = "a".repeat(MAX_TEXT + 50);
        assert_eq!(text_width(&s, &long), 7 * MAX_TEXT as u32);
    }

    #[test]
    fn a_rect_lands_exactly_and_never_overflows() {
        let s = spec();
        let mut out = [Vertex::default(); 12];
        assert_eq!(push_rect(&mut out, 0, &s, (10, 20, 30, 40), 0xFF11_2233), 6);
        // 画素の端の座標（0.5引く）。
        assert_eq!((out[0].x, out[0].y), (9.5, 19.5));
        assert_eq!((out[5].x, out[5].y), (39.5, 59.5));
        assert_eq!(out[0].color, 0xFF11_2233);
        assert_eq!(
            push_rect(&mut out, 6, &s, (0, 0, 0, 5), 1),
            6,
            "幅 0 は書かない"
        );
        assert_eq!(
            push_rect(&mut out, 6, &s, (0, 0, 5, 0), 1),
            6,
            "高さ 0 は書かない"
        );
        assert_eq!(push_rect(&mut out, 6, &s, (0, 0, 5, 5), 1), 12);
        assert_eq!(push_rect(&mut out, 12, &s, (0, 0, 5, 5), 1), 12, "入らない");
        let mut tiny = [Vertex::default(); 5];
        assert_eq!(push_rect(&mut tiny, 0, &s, (0, 0, 5, 5), 1), 0);
    }

    #[test]
    fn text_is_placed_from_the_top_left_and_cut_by_width_and_capacity() {
        let s = spec();
        let mut out = [Vertex::default(); 64];
        let (at, w) = push_text(&mut out, 0, &s, (100, 50), "a b", 0xFFFF_FFFF, 1000);
        assert_eq!((at, w), (12, 21), "空白は四角を書かずに 1 枠進む");
        assert_eq!(out[0].x, 99.5);
        assert_eq!(out[0].y, 49.5);
        assert_eq!(out[6].x, 113.5);
        assert_eq!(w, text_width(&s, "a b"));
        let (at, w) = push_text(&mut out, 0, &s, (0, 0), "接続接", 1, 30);
        assert_eq!((at, w), (12, 28));
        let mut tiny = [Vertex::default(); 6];
        let (at, w) = push_text(&mut tiny, 0, &s, (0, 0), "abc", 1, 1000);
        assert_eq!((at, w), (6, 7));
    }

    #[test]
    fn the_menu_box_is_centered_and_clamped_to_the_screen() {
        let b = menu_box(640, 480, 10 * 18, 300);
        assert_eq!(b.w, 300 + 2 * 12);
        assert_eq!(b.h, 10 * 18 + 2 * 12);
        assert_eq!((b.x, b.y), ((640 - b.w) / 2, (480 - b.h) / 2));
        assert_eq!((b.text_x, b.text_y), (b.x + 12, b.y + 12));
        assert_eq!(b.text_w, 300);
        let wide = menu_box(640, 480, 40 * 18, 5000);
        assert_eq!(wide.w, 640 - 8);
        assert_eq!(wide.h, 480 - 8);
        assert_eq!((wide.x, wide.y), (4, 4));
        assert!(wide.text_w <= wide.w);
        let small = menu_box(10, 10, 3 * 18, 100);
        assert!(small.x + small.w <= 10 && small.y + small.h <= 10);
    }

    #[test]
    fn the_menu_back_dims_the_screen_and_draws_a_bordered_box() {
        let s = spec();
        let texels = white(&s);
        let (sw, sh) = (160u32, 120u32);
        let b = menu_box(sw, sh, 3 * 18, 60);
        let mut out = [Vertex::default(); MENU_BACK_VERTS];
        assert_eq!(push_menu_back(&mut out, &s, sw, sh, &b), MENU_BACK_VERTS);
        let mut canvas = vec![200u8; (sw * sh * 3) as usize];
        let drawn = blit_quads(&out, &texels, s.tex_w, s.tex_h, &mut canvas, sw, sh, 0, 0);
        assert_eq!(drawn, 3, "四角形 3 つ");
        let corner = pixel(&canvas, sw, 0, 0);
        assert!(corner.iter().all(|&c| c < 100), "{corner:?}");
        let edge = pixel(&canvas, sw, b.x, b.y + b.h / 2);
        assert_eq!(edge, [0xB0, 0xC0, 0xE0]);
        let inner = pixel(&canvas, sw, b.x + b.w / 2, b.y + b.h / 2);
        assert!(inner[0] < 0x30 && inner[2] > 0x20, "{inner:?}");
    }

    #[test]
    fn the_right_bottom_row_keeps_clear_of_the_fps_text() {
        assert_eq!(hud_bottom_cap(640, false), HUD_BOTTOM_TEXT_MAX_W);
        assert_eq!(hud_bottom_cap(640, true), HUD_BOTTOM_TEXT_MAX_W);
        assert_eq!(hud_bottom_cap(1280, true), HUD_BOTTOM_TEXT_MAX_W);
        // 狭い画面では右寄せの下地の左端がfpsに届かない幅まで縮める。
        for sw in [300u32, 400, 500, 600, 640] {
            let w = hud_bottom_cap(sw, true);
            let left = hud_right_text_x(sw, w).saturating_sub(PAD);
            assert!(left >= HUD_BOTTOM_LEFT_MIN || w == 0, "{sw}: {left}");
        }
        assert_eq!(hud_bottom_cap(10, true), 0, "入らない画面では 0");
        // 右下の行の下地は画面の右端に接する（名前の帯の右と同じ寄せ方）。
        let w = 100;
        assert_eq!(hud_right_text_x(640, w) + w + HUD_EDGE_X, 640);
    }

    #[test]
    fn gaps_are_a_third_and_a_half_of_a_row_and_add_up() {
        let s = spec();
        let row_h = row_height(&s);
        assert_eq!(row_h, 18);
        assert_eq!(RowStyle::GapSmall.height(row_h), 6);
        assert_eq!(RowStyle::GapMedium.height(row_h), 9);
        assert_eq!(RowStyle::Title.height(row_h), 18);
        let styles = [
            RowStyle::Title,
            RowStyle::GapSmall,
            RowStyle::GapMedium,
            RowStyle::Normal,
        ];
        assert_eq!(rows_height(&s, &styles), 18 + 6 + 9 + 18);
        assert_eq!(rows_height(&s, &[]), 0);
    }

    #[test]
    fn row_styles_round_trip_and_have_distinct_colors() {
        let all = [
            RowStyle::Normal,
            RowStyle::Selected,
            RowStyle::Title,
            RowStyle::Hint,
            RowStyle::Warn,
            RowStyle::Notice,
        ];
        for st in all {
            assert_eq!(RowStyle::from_code(st.code()), st);
        }
        assert_eq!(RowStyle::from_code(99), RowStyle::Normal);
        for st in [RowStyle::Small, RowStyle::GapSmall, RowStyle::GapMedium] {
            assert_eq!(RowStyle::from_code(st.code()), st);
        }
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a.color(), b.color());
            }
        }
    }
}
