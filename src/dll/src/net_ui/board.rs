//! 画面に描く行をためておく盤（`Board`）と、描画の入口が盤を頂点にする`draw_board_in`。
//! ゲームのスレッドが行の文字と「どの行を出すか」のフラグを書き、描画の入口が毎フレーム読んで描く。
//!
//! 行の場所:
//! - メニュー: 画面の中央の枠
//! - 左上: 待ちや警告の行（`ROW_TL0`〜`ROW_TL4`）と、その下に続く知らせ（相手を待つ・観戦コード・新しいバージョン）
//! - 上の枠: 待っている間の1行、または名前の帯（左に1P、右に2P）
//! - 下の枠: 通信の状態の行

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use higanr_core::net_menu::{MENU_ROWS, STALL_ROWS, name_band_label_range};
use higanr_core::overlay::{AtlasSpec, MAX_TEXT_UTF8, Vertex, utf16_to_utf8};
use higanr_core::ui_layout::{self as lay, HUD_BAND_H, HUD_TEXT_MAX_W, HUD_X, HUD_Y, RowStyle};
use higanr_core::wire::Seat;

use crate::overlay::{TEXT_UNITS, TextBox};

// ---- 描く行の盤 ----

// 盤の行の番号（`ROW_*`）。0〜`MENU_ROWS - 1`はメニューの行。
/// 左上の行。警告のときは`ROW_TL2`〜`ROW_TL4`へ続く。
pub const ROW_TL0: usize = MENU_ROWS;
pub const ROW_TL1: usize = MENU_ROWS + 1;
/// 通信の状態の行（下の枠）。
pub const ROW_HUD: usize = MENU_ROWS + 2;
/// 待っている間の1行（ルームで待つ・接続コードで待つなど。`net_menu::corner_is_band`）。上の枠の左に通信の状態の行と同じ文字で描く。
pub const ROW_WAIT: usize = MENU_ROWS + 3;
/// 名前の帯（上の枠の左に1P、右に2P）。
pub const ROW_NAME_L: usize = MENU_ROWS + 4;
pub const ROW_NAME_R: usize = MENU_ROWS + 5;
/// 左上の警告の3〜5行目（`net_menu::STALL_ROWS`）。
pub const ROW_TL2: usize = MENU_ROWS + 6;
pub const ROW_TL3: usize = MENU_ROWS + 7;
pub const ROW_TL4: usize = MENU_ROWS + 8;
/// 相手を待つ知らせと観戦者の知らせの1行。左上の行の続きに描く。
pub const ROW_PEER_WAIT: usize = MENU_ROWS + 9;
/// 観戦コードの案内とCtrl+Cの結果の1行。左上の行の続きに描く。
pub const ROW_COPY: usize = MENU_ROWS + 10;
/// 新しいバージョンの知らせの2行（`net_menu::update_notice_lines`）。左上の行の続きに描く。
pub const ROW_UPD0: usize = MENU_ROWS + 11;
pub const ROW_UPD1: usize = MENU_ROWS + 12;
pub const BOARD_ROWS: usize = MENU_ROWS + 13;
// 盤の行を出すかどうかのフラグ（`SHOW_*`）。同じ名前の`ROW_*`の行に対応する。`SHOW_MENU`はメニューの行全部、`SHOW_NAMES`は名前の帯の左右両方。
pub const SHOW_MENU: u32 = 1;
pub const SHOW_TL0: u32 = 2;
pub const SHOW_TL1: u32 = 4;
pub const SHOW_HUD: u32 = 8;
pub const SHOW_WAIT: u32 = 16;
pub const SHOW_NAMES: u32 = 32;
pub const SHOW_TL2: u32 = 64;
pub const SHOW_TL3: u32 = 128;
pub const SHOW_TL4: u32 = 256;
pub const SHOW_PEER_WAIT: u32 = 512;
pub const SHOW_COPY: u32 = 1024;
pub const SHOW_UPD0: u32 = 2048;
pub const SHOW_UPD1: u32 = 4096;
pub(super) const SHOW_UPDATE: u32 = SHOW_UPD0 | SHOW_UPD1;
/// 左上の行のフラグと行の番号。上から順。
pub(super) const TL_ROWS: [(u32, usize); STALL_ROWS] = [
    (SHOW_TL0, ROW_TL0),
    (SHOW_TL1, ROW_TL1),
    (SHOW_TL2, ROW_TL2),
    (SHOW_TL3, ROW_TL3),
    (SHOW_TL4, ROW_TL4),
];
/// 対戦中の行のフラグ。`NetUi::hud`と`watch_hud`が決める。
pub(super) const SHOW_MATCH: u32 = SHOW_HUD | SHOW_NAMES;
/// メニューと左上の行を書き直すときに変えずに残すフラグ。それぞれ決める所が別にある:
/// - `SHOW_MATCH`: `hud`・`watch_hud`
/// - `SHOW_PEER_WAIT`: `peer_wait`・`watch_notice`
/// - `SHOW_COPY`: `copy_tick`
/// - `SHOW_UPDATE`: `update_tick`
pub(super) const SHOW_KEPT: u32 = SHOW_MATCH | SHOW_PEER_WAIT | SHOW_COPY | SHOW_UPDATE;
/// 左上の1行目の文字の位置（画素）。ゲームの上の枠の下から始める。
pub(super) const TL_X: u32 = 6;
pub(super) const TL_Y: u32 = 20;

/// 描く行の盤。書くのはゲームのスレッドだけ。読むのは描画の入口（同じスレッド）と検査。
pub struct Board {
    rows: [TextBox; BOARD_ROWS],
    styles: [AtomicU32; BOARD_ROWS],
    show: AtomicU32,
    pub(super) menu_len: AtomicU32,
    /// 通信の状態の行を右下に置くかどうか。`NetUi::hud`が`status_side`と自分のサイドから決める。観戦者はいつも左下。
    hud_right: AtomicBool,
}

pub static BOARD: Board = Board::new();

impl Board {
    pub const fn new() -> Board {
        Board {
            rows: [const { TextBox::new() }; BOARD_ROWS],
            styles: [const { AtomicU32::new(0) }; BOARD_ROWS],
            show: AtomicU32::new(0),
            menu_len: AtomicU32::new(0),
            hud_right: AtomicBool::new(false),
        }
    }

    pub fn set_row(&self, i: usize, text: &str, style: RowStyle) {
        if let (Some(r), Some(s)) = (self.rows.get(i), self.styles.get(i)) {
            r.publish(text);
            s.store(style.code(), Ordering::Release);
        }
    }

    pub fn set_show(&self, bits: u32) {
        self.show.store(bits, Ordering::Release);
    }

    pub fn show(&self) -> u32 {
        self.show.load(Ordering::Acquire)
    }

    pub fn set_hud_right(&self, right: bool) {
        self.hud_right.store(right, Ordering::Release);
    }

    pub fn hud_right(&self) -> bool {
        self.hud_right.load(Ordering::Acquire)
    }

    pub fn set_menu_len(&self, n: usize) {
        self.menu_len.store(n as u32, Ordering::Release);
    }

    /// 行`i`をUTF-8で`out`へ読む。確保しない。範囲の外か4回読んでも書きかけなら`None`。呼び手はその行を描かない。
    pub(super) fn read_row<'a>(
        &self,
        i: usize,
        out: &'a mut [u8; MAX_TEXT_UTF8],
    ) -> Option<(&'a str, RowStyle)> {
        let r = self.rows.get(i)?;
        let mut units = [0u16; TEXT_UNITS];
        let len = (0..4).find_map(|_| r.read(&mut units))?;
        let n = utf16_to_utf8(units.get(..len).unwrap_or(&[]), out);
        let text = core::str::from_utf8(out.get(..n).unwrap_or(&[])).unwrap_or("");
        let style = RowStyle::from_code(self.styles.get(i)?.load(Ordering::Acquire));
        Some((text, style))
    }
}

/// 枠に描く帯の置き場所。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Band {
    /// 上の枠の左。待っている間の行。
    TopLeft,
    /// 下の枠の左。通信の状態の行。
    BottomLeft,
    /// 下の枠の右（右寄せ）。`status_side`で右にした通信の状態の行。
    BottomRight,
    /// 上の枠の左（1Pの名前）と右（2Pの名前。右寄せ）。
    NameLeft,
    NameRight,
}

/// `draw_board_in`を新しい配列で呼ぶ。
#[cfg(test)]
pub fn draw_board(
    board: &Board,
    spec: &AtlasSpec,
    screen_w: u32,
    screen_h: u32,
    emit: &mut dyn FnMut(&[Vertex]),
) -> usize {
    let mut verts = [Vertex::default(); higanr_core::overlay::MAX_VERTS_ALL];
    draw_board_in(&mut verts, board, spec, screen_w, screen_h, emit)
}

/// 盤の行を頂点にして1まとまりずつ`emit`へ渡す。呼び手はまとまりごとに`DrawPrimitiveUP`で描く。戻り値はまとまりの数。
/// 出す行がなければ何も読まずに0を返す。確保もパニックもしない。
/// `verts`は頂点を組む作業用の配列。中身は問わない。呼び手が使い回せば毎フレームの0埋めが要らない。
pub fn draw_board_in(
    verts: &mut [Vertex; higanr_core::overlay::MAX_VERTS_ALL],
    board: &Board,
    spec: &AtlasSpec,
    screen_w: u32,
    screen_h: u32,
    emit: &mut dyn FnMut(&[Vertex]),
) -> usize {
    let show = board.show();
    if show == 0 {
        return 0;
    }
    let mut batches = 0usize;
    let row_h = lay::row_height(spec);
    if show & SHOW_MENU != 0 {
        let n = (board.menu_len.load(Ordering::Acquire) as usize).min(MENU_ROWS);
        let mut bufs = [[0u8; MAX_TEXT_UTF8]; MENU_ROWS];
        let mut rows: [Option<(usize, usize, RowStyle)>; MENU_ROWS] = [None; MENU_ROWS];
        let mut widest = 0u32;
        // 各行の上端（1行目の上端からの画素）。隙間の行は低いので高さを足していく。読み取れない行は1行分空ける。
        let mut tops = [0u32; MENU_ROWS];
        let mut total = 0u32;
        for (i, buf) in bufs.iter_mut().enumerate().take(n) {
            tops[i] = total;
            let mut height = row_h;
            if let Some((text, style)) = board.read_row(i, buf) {
                widest = widest.max(lay::text_width(spec, text));
                rows[i] = Some((text.len(), i, style));
                height = style.height(row_h);
            }
            total = total.saturating_add(height);
        }
        let b = lay::menu_box(screen_w, screen_h, total, widest);
        let k = lay::push_menu_back(verts, spec, screen_w, screen_h, &b);
        if k > 0 {
            emit(&verts[..k]);
            batches += 1;
        }
        for (i, row) in rows.iter().enumerate().take(n) {
            let Some((len, _, style)) = *row else {
                continue;
            };
            let Some(text) = bufs
                .get(i)
                .and_then(|bf| bf.get(..len))
                .and_then(|bytes| core::str::from_utf8(bytes).ok())
            else {
                continue;
            };
            if text.is_empty() {
                continue;
            }
            let y = b.text_y + tops[i] + lay::PAD;
            let (at, _) =
                lay::push_text(verts, 0, spec, (b.text_x, y), text, style.color(), b.text_w);
            if at > 0 {
                emit(&verts[..at]);
                batches += 1;
            }
        }
    }
    let mut buf = [0u8; MAX_TEXT_UTF8];
    // 出ている行だけを上から詰めて描く。
    let mut next_line = 0u32;
    for (bit, row) in TL_ROWS.into_iter().chain([
        (SHOW_PEER_WAIT, ROW_PEER_WAIT),
        (SHOW_COPY, ROW_COPY),
        (SHOW_UPD0, ROW_UPD0),
        (SHOW_UPD1, ROW_UPD1),
    ]) {
        if show & bit == 0 {
            continue;
        }
        let line = next_line;
        next_line += 1;
        let Some((text, style)) = board.read_row(row, &mut buf) else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        let max_w = screen_w.saturating_sub(2 * TL_X);
        let w = lay::text_width(spec, text).min(max_w);
        let y = TL_Y + line * row_h;
        let back = lay::push_rect(
            verts,
            0,
            spec,
            (TL_X - lay::PAD, y - lay::PAD, w + 2 * lay::PAD, row_h),
            lay::COLOR_LINE_BACK,
        );
        let (at, _) = lay::push_text(verts, back, spec, (TL_X, y), text, style.color(), max_w);
        if at > 0 {
            emit(&verts[..at]);
            batches += 1;
        }
    }
    // 上の枠と下の枠の帯。下地の半透明の黒と文字を1まとまりで描く。
    // 文字はゲームの文字（9画素送り）では幅が足りないので半角7画素のGDIの文字で描く（`push_text_plain`）。
    // 中央のタイマーとfpsの表示に重ならないよう長い行は手前で切る。
    //
    // 待っている間の行は名前の帯と同じ場所なので対戦中の行が出ている間は出さない。
    // 待ちと接続は同時にならないが、重なって両方読めなくなるより対戦中の行を優先する。
    let hud_band = if board.hud_right() {
        Band::BottomRight
    } else {
        Band::BottomLeft
    };
    for (bit, row, band) in [
        (SHOW_WAIT, ROW_WAIT, Band::TopLeft),
        (SHOW_HUD, ROW_HUD, hud_band),
        (SHOW_NAMES, ROW_NAME_L, Band::NameLeft),
        (SHOW_NAMES, ROW_NAME_R, Band::NameRight),
    ] {
        if show & bit == 0 || (bit == SHOW_WAIT && show & SHOW_MATCH != 0) {
            continue;
        }
        let Some((text, style)) = board.read_row(row, &mut buf) else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        // `edge_x`: 左寄せの文字の左端 / `y`: 帯の上端 / `cap`: 文字を描ける幅の上限
        let (edge_x, y, cap) = match band {
            Band::TopLeft => (HUD_X, 0, HUD_TEXT_MAX_W),
            Band::BottomLeft | Band::BottomRight => (
                lay::HUD_EDGE_X,
                lay::hud_bottom_y(screen_h),
                lay::hud_bottom_cap(screen_w, band == Band::BottomRight),
            ),
            Band::NameLeft | Band::NameRight => (lay::HUD_EDGE_X, 0, lay::HUD_NAME_MAX_W),
        };
        let max_w = cap.min(screen_w.saturating_sub(2 * edge_x));
        // 小さい文字の行（観戦者の通信の状態の行）は文字の幅と描き方が違う。
        let small = style == RowStyle::Small;
        let w = if small {
            lay::text_width_small(spec, text)
        } else {
            lay::text_width_plain(spec, text)
        }
        .min(max_w);
        let x = if matches!(band, Band::NameRight | Band::BottomRight) {
            lay::hud_right_text_x(screen_w, w)
        } else {
            edge_x
        };
        // 名前の帯は「1P」「2P」だけサイドの色にする。
        let accent = match band {
            Band::NameLeft => name_band_label_range(Seat::P1, text).map(|r| (r, SEAT_COLOR_1P)),
            Band::NameRight => name_band_label_range(Seat::P2, text).map(|r| (r, SEAT_COLOR_2P)),
            _ => None,
        };
        let back = lay::push_rect(
            verts,
            0,
            spec,
            (x.saturating_sub(lay::PAD), y, w + 2 * lay::PAD, HUD_BAND_H),
            lay::COLOR_LINE_BACK,
        );
        let at = if small {
            lay::push_text_small(
                verts,
                back,
                spec,
                (x, lay::small_text_y(spec, y)),
                text,
                style.color(),
                max_w,
            )
            .0
        } else {
            push_banded(
                verts,
                back,
                spec,
                (x, y + HUD_Y),
                text,
                (style.color(), accent),
                max_w,
            )
        };
        if at > 0 {
            emit(&verts[..at]);
            batches += 1;
        }
    }
    batches
}

/// 「1P」「2P」の色。マッチ終了時のメニューの縁取りと同じ色を不透明にしたもの。
const SEAT_COLOR_1P: u32 = 0xFF00_0000 | higanr_core::end_outline::RGB_1P;
const SEAT_COLOR_2P: u32 = 0xFF00_0000 | higanr_core::end_outline::RGB_2P;

/// 帯の文字`text`を左端`x`・上端`y`から`out[at..]`へ書く。戻り値は次に書く位置。
/// `accent`は色を変える範囲（バイト）とその色。範囲が文字の境目に合わなければ全部を`color`で書く。
/// 幅の合計が`max_w`を越えたらそこで切る。
fn push_banded(
    out: &mut [Vertex],
    at: usize,
    spec: &AtlasSpec,
    (x, y): (u32, u32),
    text: &str,
    (color, accent): (u32, Option<(core::ops::Range<usize>, u32)>),
    max_w: u32,
) -> usize {
    let (lo, hi, accent_color) = match accent {
        Some((r, c))
            if r.start <= r.end
                && text.is_char_boundary(r.start)
                && text.is_char_boundary(r.end) =>
        {
            (r.start, r.end, c)
        }
        _ => (0, 0, color),
    };
    let mut at = at;
    let mut used = 0u32;
    for (part, c) in [
        (text.get(..lo), color),
        (text.get(lo..hi), accent_color),
        (text.get(hi..), color),
    ] {
        let Some(part) = part.filter(|p| !p.is_empty()) else {
            continue;
        };
        let (next, w) = lay::push_text_plain(
            out,
            at,
            spec,
            (x.saturating_add(used), y),
            part,
            c,
            max_w.saturating_sub(used),
        );
        at = next;
        used = used.saturating_add(w);
        if w < lay::text_width_plain(spec, part) {
            break;
        }
    }
    at
}

#[cfg(test)]
mod tests;
