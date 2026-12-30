//! 試合中の画面に出す行を作る。対戦者の通信の状態・観戦者の通信の状態・上の枠の名前の3つ。
//! 直近1秒の巻き戻しの長さを持つ`RewindWindow`もここにある。

use super::LineBuf;
use super::{
    T_FORMAT_DELAY, T_FORMAT_DELAY_ONLY, T_FORMAT_ROLLBACK, T_FRAMES_MARK, T_HUD_AUTO_MARK,
    T_HUD_DELAY, T_HUD_FORMAT_SEP, T_HUD_MS, T_HUD_PING, T_HUD_RECOMMEND_CLOSE,
    T_HUD_RECOMMEND_OPEN, T_HUD_REWIND, T_HUD_SEAT_1, T_HUD_SEAT_2, T_HUD_WATCH, T_HUD_WATCH_DELAY,
    T_HUD_WATCH_FF, T_HUD_WATCH_PING, T_HUD_WATCH_ROLLBACK,
};
use crate::lang::Lang;
use crate::wire::{Mode, Seat};

/// 対戦者の通信の状態の行（`hud_line`）に出す値。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HudView {
    /// 入力のディレイ（フレーム）。自分か相手がCtrl+数字で変えて決まった値。要求中の値があればそれ。
    pub latency: Option<u8>,
    pub rtt_ms: Option<u32>,
    /// ディレイの推奨値（`Connected::recommend_now`）。pingが測れていなければ`None`。
    pub recommend: Option<u8>,
    /// 直近約1秒でいちばん長い巻き戻し（フレーム数）。delay方式なら`None`。
    pub rewind: Option<u32>,
    /// ディレイがautoかどうか。ゲストは自分の要求中の値があればその値、なければホストの設定で決まる（`Connected::shown_auto`）。
    pub auto: bool,
    /// 行の先頭に出す同期方式。キャラセレクトとマップ選択の間だけ`Some`。マッチ中は`Rollback`の有無で見分けられるので出さない。
    pub format: Option<Mode>,
    /// rollbackへ切り替えられないかどうか（2人のどちらかがrollbackを使えない）。
    /// trueなら同期方式を「delay only」と書き、Ctrl+Tabが効かないことを示す。
    pub delay_only: bool,
}

/// 対戦者の通信の状態の行を作る。例: 「Delay 2F (3F)  Ping 33ms  Rollback 4」。括弧の中は推奨値。
/// - autoなら括弧の中は`A`。pingが測れていなくても出す
/// - 推奨値がなければ括弧ごと出さない
/// - pingが測れていなければ「Ping -」
/// - `rewind`が`None`なら`Rollback`を出さない
/// - `format`があれば先頭に付ける。例: 「rollback・Delay 2F (A)  Ping 33ms」
///
/// ゲームの文字ではなくGDIの文字で描く（`ui_layout::push_text_plain`）。
pub fn hud_line(line: &mut LineBuf, lang: Lang, h: &HudView) {
    line.clear();
    if let Some(m) = h.format {
        line.push_str(match (m, h.delay_only) {
            (Mode::Rollback, _) => T_FORMAT_ROLLBACK.get(lang),
            (Mode::Delay, false) => T_FORMAT_DELAY.get(lang),
            (Mode::Delay, true) => T_FORMAT_DELAY_ONLY.get(lang),
        })
        .push_str(T_HUD_FORMAT_SEP.get(lang));
    }
    line.push_str(T_HUD_DELAY.get(lang));
    line.push_char(' ');
    match h.latency {
        Some(d) => {
            line.push_u32(u32::from(d))
                .push_str(T_FRAMES_MARK.get(lang));
        }
        None => {
            line.push_char('-');
        }
    }
    if h.auto {
        line.push_str(T_HUD_RECOMMEND_OPEN.get(lang))
            .push_str(T_HUD_AUTO_MARK.get(lang))
            .push_str(T_HUD_RECOMMEND_CLOSE.get(lang));
    } else if let Some(r) = h.recommend {
        line.push_str(T_HUD_RECOMMEND_OPEN.get(lang))
            .push_u32(u32::from(r))
            .push_str(T_FRAMES_MARK.get(lang))
            .push_str(T_HUD_RECOMMEND_CLOSE.get(lang));
    }
    line.push_str(T_HUD_PING.get(lang));
    match h.rtt_ms {
        Some(r) => {
            line.push_u32(r).push_str(T_HUD_MS.get(lang));
        }
        None => {
            line.push_char('-');
        }
    }
    if let Some(r) = h.rewind {
        line.push_str(T_HUD_REWIND.get(lang)).push_u32(r);
    }
}

/// 対戦する2人の間の通信の状態。ホストが観戦者へ約1秒ごとに送る記録（`Stats`）の最新の値。
/// 項目の意味は`HudView`と同じ。`ping_ms`は測れていなければ`None`、`rollback`はdelay方式なら`None`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerStats {
    pub ping_ms: Option<u16>,
    pub latency: u8,
    pub rollback: Option<u8>,
}

impl PeerStats {
    pub fn from_record(ping_ms: u16, latency: u8, rollback: u8) -> PeerStats {
        PeerStats {
            ping_ms: (ping_ms != crate::wire::STATS_PING_UNKNOWN).then_some(ping_ms),
            latency,
            rollback: (rollback != crate::wire::STATS_ROLLBACK_NONE).then_some(rollback),
        }
    }
}

/// 観戦者の通信の状態の行（`watch_hud_line`）に出す値。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WatchHudView {
    /// 対戦する2人の間の状態。まだ受け取っていなければ`None`。
    pub stats: Option<PeerStats>,
    /// 受け取ってまだ使っていないマッチのフレームの数（直近の期間の最大）。行の「Watch delay」に出す。
    pub delay_frames: u32,
    /// 早送りの最中かどうか。
    pub fast_forward: bool,
}

/// 観戦者の行に出す値の上限。`WATCH_PING_MAX`はping（ms）、`WATCH_COUNT_MAX`はそのほか。桁が増えて行が枠からはみ出すのを防ぐ。
pub const WATCH_PING_MAX: u32 = 999;
pub const WATCH_COUNT_MAX: u32 = 99;

/// 観戦者の通信の状態の行を作る。例: 「Ping 14ms Delay 1F Rollback 2 Watch delay 3」
/// - `stats`を受け取るまでは「Watch delay 3」だけ
/// - pingが測れていなければ「Ping -」
/// - delay方式のマッチでは`Rollback`を出さない
/// - 早送りの間は末尾に「 >>」を付ける
///
/// ふつうの文字では幅に収まらないので小さい文字で描く（`ui_layout::push_text_small`）。
pub fn watch_hud_line(line: &mut LineBuf, lang: Lang, h: &WatchHudView) {
    line.clear();
    if let Some(s) = h.stats {
        line.push_str(T_HUD_WATCH_PING.get(lang));
        match s.ping_ms {
            Some(p) => {
                line.push_u32(u32::from(p).min(WATCH_PING_MAX))
                    .push_str(T_HUD_MS.get(lang));
            }
            None => {
                line.push_char('-');
            }
        }
        line.push_str(T_HUD_WATCH_DELAY.get(lang))
            .push_u32(u32::from(s.latency).min(WATCH_COUNT_MAX))
            .push_str(T_FRAMES_MARK.get(lang));
        if let Some(r) = s.rollback {
            line.push_str(T_HUD_WATCH_ROLLBACK.get(lang))
                .push_u32(u32::from(r).min(WATCH_COUNT_MAX));
        }
        line.push_str(T_HUD_WATCH.get(lang));
    } else {
        // `T_HUD_WATCH`の先頭の空白は前半との区切りなので前半がなければ落とす。
        line.push_str(T_HUD_WATCH.get(lang).trim_start());
    }
    line.push_u32(h.delay_frames.min(WATCH_COUNT_MAX));
    if h.fast_forward {
        line.push_str(T_HUD_WATCH_FF.get(lang));
    }
}
/// 試合中の上の枠に出す名前の1行を作る。1Pは左に「1P 名前」、2Pは右寄せで「名前 2P」。
/// `name`はHELLOで交換した名前（UTF-8で32バイトまで）。制御文字は`?`にする。
/// 名前は`HUD_NAME_CELLS`枠（半角1・全角2）で切る。切るのは名前だけにして「1P」「2P」は必ず残す。
/// 文字の表にない全角の文字は1枠の`?`で描かれる。数えるときは2枠なので幅を多めに見積もることになり、はみ出さない。
pub fn name_band_line(line: &mut LineBuf, lang: Lang, seat: Seat, name: &[u8]) {
    line.clear();
    let label = match seat {
        Seat::P1 => T_HUD_SEAT_1.get(lang),
        Seat::P2 => T_HUD_SEAT_2.get(lang),
    };
    if seat == Seat::P1 {
        line.push_str(label).push_char(' ');
    }
    let mut cells = 0u32;
    for c in core::str::from_utf8(name).unwrap_or("").chars() {
        let c = if c.is_control() { '?' } else { c };
        cells += crate::overlay::glyph_cells(c);
        if cells > crate::ui_layout::HUD_NAME_CELLS {
            break;
        }
        line.push_char(c);
    }
    if seat == Seat::P2 {
        line.push_char(' ').push_str(label);
    }
}

/// `name_band_line`が作った行の中の「1P」「2P」のバイトの範囲。描く側がこの2文字だけ色を変えるのに使う。
/// 「1P」「2P」は日本語と英語で同じなので言語は受け取らない（同じかどうかは検査が見る）。
pub fn name_band_label_range(seat: Seat, line: &str) -> Option<core::ops::Range<usize>> {
    match seat {
        Seat::P1 => line
            .starts_with(T_HUD_SEAT_1.ja)
            .then(|| 0..T_HUD_SEAT_1.ja.len()),
        Seat::P2 => line
            .ends_with(T_HUD_SEAT_2.ja)
            .then(|| line.len() - T_HUD_SEAT_2.ja.len()..line.len()),
    }
}

/// `RewindWindow`が覚えるフレーム数（約1秒）。
pub const REWIND_WINDOW: usize = 60;

/// 直近`REWIND_WINDOW`フレームの巻き戻しの長さ。1フレームごとにそのフレームで進め直した更新の数を`push`する。`max`が画面の`Rollback`の値になる。
#[derive(Debug, Clone, Copy)]
pub struct RewindWindow {
    ring: [u8; REWIND_WINDOW],
    next: usize,
}

impl Default for RewindWindow {
    fn default() -> Self {
        RewindWindow::new()
    }
}

impl RewindWindow {
    pub const fn new() -> RewindWindow {
        RewindWindow {
            ring: [0; REWIND_WINDOW],
            next: 0,
        }
    }

    pub fn push(&mut self, frames: u32) {
        if let Some(s) = self.ring.get_mut(self.next) {
            *s = u8::try_from(frames).unwrap_or(u8::MAX);
        }
        self.next = (self.next + 1) % REWIND_WINDOW;
    }

    pub fn max(&self) -> u32 {
        self.ring.iter().copied().max().map_or(0, u32::from)
    }
}
