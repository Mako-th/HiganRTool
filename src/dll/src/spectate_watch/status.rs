//! 観戦者の集計`WatchStatus`。本ログに出す。
//! ゲームのスレッドが`publish`で書き、読み取りのスレッドが`text`で文にする。
//! ロックを使わないように値を1つずつアトミック変数に置く。そのため1つの文に前後のtickの値が混ざることがある。

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use higanr_core::spectate_pace::{FF_FPS_MAX, FF_FPS_MIN};
use higanr_core::wire::{CheckKind, WatchCheck};

use super::{
    FF_BUDGET_US, FF_ENTER_FRAMES, FF_EXIT_FRAMES, MARGIN_BOUNDS_US, WatchEnd, WatchPlay,
    WatchUpnp, feed,
};
use crate::net_watch::phase_code;

// ---------------------------------------------------------------- 集計の置き場（ゲームのスレッド → 読み取りのスレッド）

pub struct WatchStatus {
    /// 添字は下の`S_`で始まる定数。
    w: [AtomicU32; WORDS],
    /// 中継の集計。並びは`feed::relay_words`と同じ。`Watcher`を受信スレッドが取るまでは全部0。
    relay: [AtomicU64; feed::RELAY_LEN],
}

// `w`の添字。何を数えた値かは`publish`で入れている元のフィールドの説明にある。
// `S_PHASE`の値は`PHASES`、`S_END`の値は`ENDS`の添字。
const S_ON: usize = 0;
const S_PHASE: usize = 1;
const S_END: usize = 2;
pub(super) const S_END_DETAIL: usize = 3;
const S_TICKS: usize = 4;
const S_PLAYED: usize = 5;
const S_ZERO: usize = 6;
const S_STALLS: usize = 7;
const S_MAX_STALL: usize = 8;
const S_START_HOLD: usize = 9;
const S_HOLD: usize = 10;
const S_MENU_FRAMES: usize = 11;
const S_MENU_APPLIED: usize = 12;
const S_MENU_HELD: usize = 13;
const S_ALIGN_MISS: usize = 14;
const S_SEGS: usize = 15;
const S_MATCHES: usize = 16;
const S_SELECTS: usize = 17;
const S_ORPHAN: usize = 18;
const S_STRAY: usize = 19;
const S_GAPS: usize = 20;
const S_CHARGE_FAIL: usize = 21;
const S_MARGIN_HIST: usize = 22; // 6ワード
const S_MARGIN_MAX: usize = 28;
const S_MARGIN_SUM_LO: usize = 30;
const S_MARGIN_SUM_HI: usize = 31;
const S_BACKLOG_MAX: usize = 32;
const S_JUMPS: usize = 33;
const S_JOIN_WAIT: usize = 34; // NO_VALUE = まだ
const S_STREAMS: usize = 35;
const S_ACKS: usize = 36;
const S_JOINS: usize = 37;
const S_FOREIGN: usize = 38;
const S_BAD_TAG: usize = 39;
const S_ASM_STORED: usize = 40;
const S_ASM_DUP: usize = 41;
const S_ASM_BEYOND: usize = 42;
const S_ASM_JUMPS: usize = 43;
const S_PORTRAIT: usize = 44; // 2ワード
const S_UNDECODABLE: usize = 46;
const S_WRONG_SESSION: usize = 47;
const S_MENU_WALKED: usize = 48;
// 早送り（`spectate_watch/ff.rs`）。
const S_FF_BEGUN: usize = 49;
const S_FF_DISPLAYS: usize = 50;
const S_FF_EXTRA: usize = 51;
const S_FF_BATCH_MAX: usize = 52;
const S_FF_EPISODES: usize = 53;
const S_FF_FINISHED: usize = 54;
const S_FF_ENTER_BACKLOG: usize = 55; // NO_VALUE = まだ
const S_FF_FIRST_MS: usize = 56; // NO_VALUE = まだ
const S_FF_MAX_MS: usize = 57;
const S_FF_TOTAL_MS: usize = 58;
const S_FF_CUTOFFS: usize = 59;
const S_FF_DROP_FAIL: usize = 60;
const S_FF_ACTIVE: usize = 61;
// 遅れて入った観戦者が選択画面で追いつくために捨てた`Menu`の記録の数（`catch_up_menus`）。
const S_MENU_SKIPPED: usize = 62;
// マッチの途中で止まった後に溜まりが戻るのを待った描画だけのフレームの数。
const S_REFILL: usize = 63;
// `S_NOT_HGRT`: HGRTで始まらないパケットを受けた数。ホストの穴あけ用パケットがこれにあたる
// `S_NOT_HGRT_V6`: そのうちIPv6から来た数
// `S_VIA`: 接続した経路。0 = まだ、1 = IPv4、2 = IPv6
const S_NOT_HGRT: usize = 64;
const S_NOT_HGRT_V6: usize = 65;
const S_VIA: usize = 66;
// 早送りの最大の速さ（1秒の更新の数。iniの`ff_fps`）。
const S_FF_FPS: usize = 67;
// 受け渡しのリングバッファで読み取れなかった枠の数。正常なら0。
const S_FEED_BAD: usize = 68;
// マッチの中の一時停止（`spectate_watch/pause.rs`）。
const S_PAUSE_OPENED: usize = 69;
const S_PAUSE_TICKS: usize = 70;
const S_PAUSE_RESUMED: usize = 71;
const S_PAUSE_REOPENED: usize = 72;
const S_PAUSE_OPEN_SLIPS: usize = 73;
const S_PAUSE_CLOSE_SLIPS: usize = 74;
const S_PAUSE_UNREADABLE: usize = 75;
const S_PAUSE_QUITS: usize = 76;
const S_OVERLAYS: usize = 77;
const S_OVERLAY_TICKS: usize = 78;
const S_ESC_OUTSIDE: usize = 79;
// ホストの照合の記録（`Record::Check`）と自分の値を比べた結果。`S_CHECK_FIRST`からの8ワードは最初のずれ:
// - [0]: 値の種類（`CheckKind`）+ 1。0 = まだずれていない
// - [1]: frame
// - [2]〜[4]: ホストの乱数の状態・抽選回数・ライフ（1P | 2P << 8）
// - [5]〜[7]: 自分の値。並びは[2]〜[4]と同じ
// 種類が`InputDigest`なら乱数の状態と抽選回数の所に入力のダイジェストが入る。
const S_CHECK_OK: usize = 80;
const S_CHECK_BAD: usize = 81;
const S_CHECK_FIRST: usize = 82;
// ゲームのポーズが予定どおりに開閉しなかったマッチで代わりに重ね描きの一時停止にした回数。
const S_PAUSE_FALLBACKS: usize = 90;
const WORDS: usize = 91;
const NO_VALUE: u32 = u32::MAX;

impl WatchStatus {
    pub const fn new() -> Self {
        WatchStatus {
            w: [const { AtomicU32::new(0) }; WORDS],
            relay: [const { AtomicU64::new(0) }; feed::RELAY_LEN],
        }
    }

    /// 全部の値を`new`と同じに戻す。観戦を始めるときに呼ぶ。
    /// `publish`は今の観戦にない値（照合の最初のずれなど）を書かないので戻さないと前の観戦の値が残る。
    /// ゲームのスレッドから呼ぶのでアトミック変数への書き込みだけにする。
    pub fn reset(&self) {
        for a in &self.w {
            a.store(0, Ordering::Relaxed);
        }
        for a in &self.relay {
            a.store(0, Ordering::Relaxed);
        }
    }

    /// 全部の値を`v`にする。前の観戦の値が残った状態を作るため。
    #[cfg(test)]
    pub(crate) fn fill_for_test(&self, v: u32) {
        for a in &self.w {
            a.store(v, Ordering::Relaxed);
        }
        for a in &self.relay {
            a.store(u64::from(v), Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    fn words_for_test(&self) -> (Vec<u32>, Vec<u64>) {
        (
            self.w.iter().map(|a| a.load(Ordering::Relaxed)).collect(),
            self.relay
                .iter()
                .map(|a| a.load(Ordering::Relaxed))
                .collect(),
        )
    }

    /// 今の観戦の値を書く。ゲームのスレッドから呼ぶので確保もロックもしない。
    pub fn publish(&self, wp: &WatchPlay) {
        let s = wp.stats();
        let c = |v: u64| v.min(u64::from(u32::MAX)) as u32;
        let (end, mut detail) = end_code(wp.end());
        if wp.end() == Some(WatchEnd::Quit) && s.pause.quits > 0 {
            detail = QUIT_BY_PAUSE;
        }
        let set = |i: usize, v: u32| {
            if let Some(a) = self.w.get(i) {
                a.store(v, Ordering::Relaxed);
            }
        };
        set(S_ON, 1);
        set(S_PHASE, phase_code(wp.phase()));
        set(S_END, end);
        set(S_END_DETAIL, detail);
        set(S_TICKS, c(s.ticks));
        set(S_PLAYED, c(s.played));
        set(S_ZERO, c(s.zero_ticks));
        set(S_STALLS, c(s.stalls));
        set(S_MAX_STALL, s.max_stall_run);
        set(S_REFILL, c(s.refill_ticks));
        set(S_START_HOLD, c(s.start_hold_ticks));
        set(S_HOLD, c(s.hold_frames));
        set(S_MENU_FRAMES, c(s.menu_frames));
        set(S_MENU_APPLIED, s.menu_applied);
        set(S_MENU_HELD, c(s.menu_held));
        set(S_MENU_WALKED, s.menu_walked);
        set(S_MENU_SKIPPED, c(s.menu_skipped));
        set(S_ALIGN_MISS, s.menu_align_miss);
        set(S_SEGS, s.segs);
        set(S_MATCHES, s.matches_started);
        set(S_SELECTS, s.selects);
        set(S_ORPHAN, c(s.orphan_frames));
        set(S_STRAY, c(s.stray_records));
        set(S_GAPS, c(s.frame_gaps));
        set(S_CHARGE_FAIL, s.charge_write_failures);
        for (i, h) in s.margin_hist.iter().enumerate() {
            set(S_MARGIN_HIST + i, c(*h));
        }
        set(S_MARGIN_MAX, s.margin_max_us);
        set(S_MARGIN_SUM_LO, s.margin_sum_us as u32);
        set(S_MARGIN_SUM_HI, (s.margin_sum_us >> 32) as u32);
        set(S_BACKLOG_MAX, s.backlog_max);
        set(S_JUMPS, s.jumps);
        set(S_JOIN_WAIT, s.join_wait_ms.unwrap_or(NO_VALUE));
        set(S_FF_BEGUN, c(s.ff.begun));
        set(S_FF_DISPLAYS, c(s.ff.displays));
        set(S_FF_EXTRA, c(s.ff.extra_ticks));
        set(S_FF_BATCH_MAX, s.ff.batch_max_us);
        set(S_FF_EPISODES, s.ff.episodes);
        set(S_FF_FINISHED, s.ff.finished);
        set(
            S_FF_ENTER_BACKLOG,
            s.ff.first_enter_backlog.unwrap_or(NO_VALUE),
        );
        set(S_FF_FIRST_MS, s.ff.first_ms.unwrap_or(NO_VALUE));
        set(S_FF_MAX_MS, s.ff.max_ms);
        set(S_FF_TOTAL_MS, c(s.ff.total_ms));
        set(S_FF_CUTOFFS, s.ff.cutoffs);
        set(S_FF_DROP_FAIL, s.ff.drop_fail);
        set(S_FF_ACTIVE, u32::from(s.ff.active));
        set(S_FF_FPS, wp.ff_fps());
        set(S_FEED_BAD, wp.feed().bad());
        let p = s.pause;
        set(S_PAUSE_OPENED, p.opened);
        set(S_PAUSE_TICKS, c(p.ticks));
        set(S_PAUSE_RESUMED, p.resumed);
        set(S_PAUSE_REOPENED, p.reopened);
        set(S_PAUSE_OPEN_SLIPS, p.open_slips);
        set(S_PAUSE_CLOSE_SLIPS, p.close_slips);
        set(S_PAUSE_UNREADABLE, p.unreadable);
        set(S_PAUSE_QUITS, p.quits);
        set(S_OVERLAYS, p.overlays);
        set(S_OVERLAY_TICKS, c(p.overlay_ticks));
        set(S_ESC_OUTSIDE, p.esc_outside);
        set(S_PAUSE_FALLBACKS, p.fallbacks);
        set(S_CHECK_OK, s.checks_matched);
        set(S_CHECK_BAD, s.checks_mismatched);
        if let Some((kind, h, o)) = s.first_mismatch {
            let lives = |w: &WatchCheck| u32::from(w.life_1p) | u32::from(w.life_2p) << 8;
            let words = [
                kind as u32 + 1,
                h.frame,
                u32::from(h.rng_state),
                h.rng_count,
                lives(&h),
                u32::from(o.rng_state),
                o.rng_count,
                lives(&o),
            ];
            for (i, v) in words.into_iter().enumerate() {
                set(S_CHECK_FIRST + i, v);
            }
        }
        set(S_PORTRAIT, s.menu_portrait_called);
        set(S_PORTRAIT + 1, s.menu_portrait_refused);
        if let Some(wc) = wp.watcher_counts() {
            set(S_STREAMS, c(wc.streams));
            set(S_ACKS, c(wc.acks_sent));
            set(S_JOINS, c(wc.joins_sent));
            set(S_FOREIGN, c(wc.foreign));
            set(S_BAD_TAG, c(wc.bad_tag));
            set(S_UNDECODABLE, c(wc.undecodable));
            set(S_WRONG_SESSION, c(wc.wrong_session));
            set(S_NOT_HGRT, c(wc.not_hgrt));
            set(S_NOT_HGRT_V6, c(wc.not_hgrt_v6));
        }
        set(
            S_VIA,
            wp.host_addr()
                .map_or(0, |a| if a.is_ipv6() { 2 } else { 1 }),
        );
        if let Some(ac) = wp.assembler_counts() {
            set(S_ASM_STORED, c(ac.stored));
            set(S_ASM_DUP, c(ac.dup));
            set(S_ASM_BEYOND, c(ac.beyond));
            set(S_ASM_JUMPS, c(ac.jumps));
        }
        if let Some(w) = wp.feed().relay_raw() {
            for (dst, v) in self.relay.iter().zip(w) {
                dst.store(v, Ordering::Relaxed);
            }
        }
    }

    /// 中継の行。
    fn relay_text(&self) -> String {
        let mut w = [0u64; feed::RELAY_LEN];
        for (dst, src) in w.iter_mut().zip(self.relay.iter()) {
            *dst = src.load(Ordering::Relaxed);
        }
        let c = feed::relay_counts_of(w);
        let t = c.tree;
        let setting = match (c.enabled, c.side.is_some()) {
            (false, _) => "無効（ini の relay = 0）",
            (true, true) => "有効",
            (true, false) => "有効・配信側の作成不能",
        };
        let side = match c.side {
            None => String::new(),
            Some(s) => format!(
                " / 配信側: いまの子 {}・受け入れた子 {}（BYE で抜けた {}・応答が無く外した {}・依頼のない JOIN {}）・積んだ記録 {}（自分の飛びで積み直した {}）・送った便 {}（記録 {}・送り直し {}）・子へ送った付け替え指示 {}・子の候補へ送った穴あけパケット {}",
                s.children,
                s.joined,
                s.left,
                s.silenced,
                s.not_admitted,
                s.pushed,
                s.relay_jumps,
                s.packets_sent,
                s.records_sent,
                s.resends,
                s.rehomes_sent,
                s.punches_sent,
            ),
        };
        // 照合のずれは起きたとき、UPnPは頼んだか候補を知らせようとしたときだけ書く。
        let mut more = String::new();
        if t.mismatch_returns + c.mismatch_stays > 0 {
            more.push_str(&format!(
                " / 照合のずれで中継役の下から戻った {}・戻らなかった {}",
                t.mismatch_returns, c.mismatch_stays
            ));
        }
        if c.upnp != WatchUpnp::NotAsked || c.announces_sent + c.announces_skipped > 0 {
            more.push_str(&format!(
                " / UPnP: {} / ホストへ知らせの JOIN 送った {}・送らなかった {}",
                c.upnp.text(),
                c.announces_sent,
                c.announces_skipped
            ));
        }
        format!(
            "観戦者の中継: {setting}（作成不能 {}） / 親の付け替え回数 {}・いまの親 {}・振り分けられた中継役に届かず直接接続だけに戻った {}・一度接続した後にホストに拒否された {} / ホストからの振り分け 受けた {}・受けなかった {} / ホストからの受け入れ依頼 受けた {}・受けなかった {} / 元のホストの鍵で開けなかった振り分け・依頼 {} / 中継役から受けた付け替え指示 {} / 振り分け後に中継役の流れが来ず戻った {}・中継役の流れが途切れて戻った {} / 上り回線速度の測定 ホストの依頼で始めた {}・受けなかった {}・ホストへ送った測定パケット {}{more}{side}",
            c.failed,
            c.epoch,
            if c.parent_is_home {
                "元のホスト"
            } else {
                "中継役"
            },
            if c.direct_only { "はい" } else { "いいえ" },
            if c.refused { "はい" } else { "いいえ" },
            t.intros_taken,
            t.intros_ignored,
            t.admits_taken,
            t.admits_ignored,
            t.control_dropped,
            t.rehomes,
            t.unreached,
            t.parent_silent,
            t.measures_taken,
            t.measures_ignored,
            t.pairs_sent,
        )
    }

    pub fn published(&self) -> bool {
        self.get(S_ON) != 0
    }

    pub(super) fn get(&self, i: usize) -> u32 {
        self.w.get(i).map_or(0, |a| a.load(Ordering::Relaxed))
    }

    pub fn text(&self) -> String {
        if !self.published() {
            return String::new();
        }
        let g = |i: usize| self.get(i);
        let n = g(S_PLAYED);
        let margin_n: u64 = (0..6).map(|i| u64::from(g(S_MARGIN_HIST + i))).sum();
        let sum = u64::from(g(S_MARGIN_SUM_LO)) | u64::from(g(S_MARGIN_SUM_HI)) << 32;
        let mean = sum.checked_div(margin_n).unwrap_or(0);
        let b = MARGIN_BOUNDS_US;
        let join = match g(S_JOIN_WAIT) {
            NO_VALUE => "まだ".to_string(),
            v => format!("{v} ms"),
        };
        let via = match g(S_VIA) {
            1 => "IPv4",
            2 => "IPv6",
            _ => "まだ",
        };
        let main = format!(
            "観戦者: 段階 {} / 終わり {}（{}） / tick {} / 使ったマッチのフレーム {} / 0 を feed {} / 入力ワードが届かず描画だけのフレーム {} 回（最長の連続 {}） / 止まった後に溜まりが戻るのを待った描画だけのフレーム {} / マッチの始めに余裕を待った描画だけのフレーム {} / 止める地点で待った {} / 選択のフレーム {}（入れた押下 {}・持ち越したフレーム {}・カーソルを書けなかった {}・立ち絵を追わせた {}・追わせなかった {}・遅れて入って画面 7 から 8 へ自分で押した決定 {}・遅れて入って追いつくために捨てた選択のワード {}） / 消費した seg の先頭 {}・受けた SELECT {}・始まったマッチ {} / 使えなかった記録（選択の画面の先頭のマッチのワード {}・種類違い {}）・番号が続かなかったフレーム {}・チャージ型を書けなかった {}\n\
             観戦者の受け: 接続するまで {join}（経路 {via}） / 受けた STREAM {}（送った JOIN {}・ACK {}） / 組み立て（入れた {}・重複 {}・バッファの範囲外 {}・飛び {}）・消費後の飛び {} / 捨てたもの（候補に無い送り元 {}・別の session {}・タグ {}・読めない {}） / ホストの穴あけパケット（HGRT で始まらない便）{}（うち IPv6 {}） / 受け渡しのリングバッファの読み取り不能枠 {}\n\
             観戦者の遅れ: 記録が届いてから使うまで（余裕）{} µs 未満 {} / {} 未満 {} / {} 未満 {} / {} 未満 {} / {} 未満 {} / それ以上 {}（平均 {mean} µs・最大 {} µs） / 使う直前に溜まっていた記録の最大 {}（使ったフレーム {n}）",
            PHASES.get(g(S_PHASE) as usize).copied().unwrap_or("?"),
            ENDS.get(g(S_END) as usize).copied().unwrap_or("?"),
            g(S_END_DETAIL),
            g(S_TICKS),
            n,
            g(S_ZERO),
            g(S_STALLS),
            g(S_MAX_STALL),
            g(S_REFILL),
            g(S_START_HOLD),
            g(S_HOLD),
            g(S_MENU_FRAMES),
            g(S_MENU_APPLIED),
            g(S_MENU_HELD),
            g(S_ALIGN_MISS),
            g(S_PORTRAIT),
            g(S_PORTRAIT + 1),
            g(S_MENU_WALKED),
            g(S_MENU_SKIPPED),
            g(S_SEGS),
            g(S_SELECTS),
            g(S_MATCHES),
            g(S_ORPHAN),
            g(S_STRAY),
            g(S_GAPS),
            g(S_CHARGE_FAIL),
            g(S_STREAMS),
            g(S_JOINS),
            g(S_ACKS),
            g(S_ASM_STORED),
            g(S_ASM_DUP),
            g(S_ASM_BEYOND),
            g(S_ASM_JUMPS),
            g(S_JUMPS),
            g(S_FOREIGN),
            g(S_WRONG_SESSION),
            g(S_BAD_TAG),
            g(S_UNDECODABLE),
            g(S_NOT_HGRT),
            g(S_NOT_HGRT_V6),
            g(S_FEED_BAD),
            b[0],
            g(S_MARGIN_HIST),
            b[1],
            g(S_MARGIN_HIST + 1),
            b[2],
            g(S_MARGIN_HIST + 2),
            b[3],
            g(S_MARGIN_HIST + 3),
            b[4],
            g(S_MARGIN_HIST + 4),
            g(S_MARGIN_HIST + 5),
            g(S_MARGIN_MAX),
            g(S_BACKLOG_MAX),
        );
        format!(
            "{main}\n{}\n{}\n{}",
            self.ff_text(),
            self.pause_text(),
            self.relay_text()
        )
    }

    /// 一時停止と照合の行。
    fn pause_text(&self) -> String {
        let g = |i: usize| self.get(i);
        let first = match g(S_CHECK_FIRST) {
            0 => String::new(),
            k => {
                let f = |i: usize| g(S_CHECK_FIRST + i);
                let lives = |v: u32| format!("{}・{}", v & 0xFF, v >> 8 & 0xFF);
                format!(
                    "（最初のずれ: 作り方 {} / frame {} / ホスト 乱数 0x{:04X}・回数 {}・ライフ {} / 自分 乱数 0x{:04X}・回数 {}・ライフ {}）",
                    if k == CheckKind::Game as u32 + 1 {
                        "ゲームの値"
                    } else {
                        "入力のダイジェスト"
                    },
                    f(1),
                    f(2),
                    f(3),
                    lives(f(4)),
                    f(5),
                    f(6),
                    lives(f(7)),
                )
            }
        };
        format!(
            "観戦者の一時停止: ゲームのポーズ {} 回（{} tick・閉じる tick に次の frame を使った {}・閉じた直後にホストのポーズが開いた {}・タイトルへ戻るで終了 {}） / 異常（Esc の tick に開かなかった {}・閉じる tick の外れ {}・状態の取得不能 {} tick・異常の後にオーバーレイにした {}） / オーバーレイの一時停止 {} 回（{} tick） / マッチの外の Esc の押下 {}\n\
             観戦者の照合: 一致 {} 回 / ずれ {} 回{first}",
            g(S_PAUSE_OPENED),
            g(S_PAUSE_TICKS),
            g(S_PAUSE_RESUMED),
            g(S_PAUSE_REOPENED),
            g(S_PAUSE_QUITS),
            g(S_PAUSE_OPEN_SLIPS),
            g(S_PAUSE_CLOSE_SLIPS),
            g(S_PAUSE_UNREADABLE),
            g(S_PAUSE_FALLBACKS),
            g(S_OVERLAYS),
            g(S_OVERLAY_TICKS),
            g(S_ESC_OUTSIDE),
            g(S_CHECK_OK),
            g(S_CHECK_BAD),
        )
    }

    /// 早送りの行。どの設定で動いたかが本ログだけで分かるように閾値と上限も書く。
    fn ff_text(&self) -> String {
        let g = |i: usize| self.get(i);
        let secs = |ms: u32| format!("{:.1} 秒", f64::from(ms) / 1_000.0);
        let first = match g(S_FF_FIRST_MS) {
            NO_VALUE => "まだ".to_string(),
            ms => format!("{ms} ms（{}）", secs(ms)),
        };
        let fps = g(S_FF_FPS);
        let enter = match g(S_FF_ENTER_BACKLOG) {
            NO_VALUE => "なし".to_string(),
            n => format!("{n} フレーム"),
        };
        format!(
            "観戦者の早送り: 設定（溜まりが {FF_ENTER_FRAMES} フレームを越えたら入り {FF_EXIT_FRAMES} 以下で戻る・最大の速さ {fps} fps（ini の ff_fps。{FF_FPS_MIN}〜{FF_FPS_MAX}）・余分に使う時間の上限 {FF_BUDGET_US} µs） / 早送り用フックを通った表示 {}（0 のまま観戦者の tick が進むなら早送りの処理フローが無い） / 早送りした表示 {}（余分に回した更新 {}・1 表示の余分の時間の最大 {} µs） / 追いつくまで（入ってから戻るまで）最初の 1 回 {first}・入った回数 {}（戻った回数 {}・最初に入ったときの溜まり {enter}）・最長 {} ms・合計 {} ms / いま早送り中 {} / 時間の上限で打ち切った {} / SE・文字の数を整え不能で早送りをやめた {}",
            g(S_FF_BEGUN),
            g(S_FF_DISPLAYS),
            g(S_FF_EXTRA),
            g(S_FF_BATCH_MAX),
            g(S_FF_EPISODES),
            g(S_FF_FINISHED),
            g(S_FF_MAX_MS),
            g(S_FF_TOTAL_MS),
            if g(S_FF_ACTIVE) != 0 {
                "はい"
            } else {
                "いいえ"
            },
            g(S_FF_CUTOFFS),
            g(S_FF_DROP_FAIL),
        )
    }
}

impl Default for WatchStatus {
    fn default() -> Self {
        Self::new()
    }
}

pub static WATCH_STATUS: WatchStatus = WatchStatus::new();

/// `phase_code`の値ごとの名前。
const PHASES: [&str; 6] = [
    "コードか返事を待つ",
    "選択",
    "止める地点",
    "読み込み",
    "マッチ",
    "終えた",
];

/// `end_code`の1つ目の値ごとの名前。
pub(super) const ENDS: [&str; 11] = [
    "未終了",
    "ホストの終了（終わりの記録を受信）",
    "ホストの沈黙（溜めた記録を使い切った後）",
    "使えるコードの貼り付けなし",
    "記録の SELECT が範囲外",
    "押下の持ち越し超過（画面がホストと不一致）",
    "止める地点の SELECT 不揃い",
    "マッチの途中でホストの流れが切断",
    "自分で抜けた（詳細 0: Esc の 3 秒長押し／詳細 1: ポーズのタイトルへ戻る）",
    "手元に溜めたマッチの記録が上限（約 1 時間分）に到達",
    "観戦者の受信処理が停止（内部の不具合）",
];

/// `Quit`の詳細の値。ゲームのポーズの「タイトルへ戻る」で終えた。0ならEscの長押しで終えた。
pub(super) const QUIT_BY_PAUSE: u32 = 1;

/// 観戦が終わった理由を本ログ用の（番号, 詳細）にする。
/// 詳細は`HostEnded`ならBYEの理由、`BadSelect`なら範囲の外だった値、`Stuck`なら渡せなかった操作の通し番号。ほかは0。
/// `Quit`の詳細もここでは0にする。`publish`がポーズから終えたかを見て`QUIT_BY_PAUSE`に替える。
pub fn end_code(e: Option<WatchEnd>) -> (u32, u32) {
    match e {
        None => (0, 0),
        Some(WatchEnd::HostEnded(r)) => (1, r as u32),
        Some(WatchEnd::HostSilent) => (2, 0),
        Some(WatchEnd::GaveUp) => (3, 0),
        Some(WatchEnd::BadSelect(b)) => (4, b.value as u32),
        Some(WatchEnd::Stuck(st)) => (5, u32::from(st.step)),
        Some(WatchEnd::HoldTimeout) => (6, 0),
        Some(WatchEnd::Lost) => (7, 0),
        Some(WatchEnd::Quit) => (8, 0),
        Some(WatchEnd::BufferFull) => (9, 0),
        Some(WatchEnd::Broken) => (10, 0),
    }
}

#[cfg(test)]
mod status_tests {
    use super::WatchStatus;

    #[test]
    fn reset_puts_every_word_back_to_the_value_of_new() {
        let s = WatchStatus::new();
        s.fill_for_test(7);
        s.reset();
        assert_eq!(s.words_for_test(), WatchStatus::new().words_for_test());
    }
}
