//! マッチの中で観戦者がEscを押したときの一時停止。
//! 普段は手元のゲームのポーズ（処理は`0x00434740`、this = `0x004D66F8`）を開き、ポーズのメニューを観戦者の入力で動かす。
//! 開けないときは重ね描きの一時停止にする。記録を使わず、描画だけのフレームを続ける。
//!
//! ゲームのポーズを開けないとき:
//! - ホストが開いたポーズを再現している
//! - マッチ終了時のメニューが出ている
//! - 読み込み中か、ポーズの状態を読めない
//! - 前のワードにEscが入っている（押した瞬間を作れない）
//! - このマッチで一度ポーズが予想どおりに動かなかった（`pause_broken`）
//!
//! ゲームのポーズの間:
//! - 記録は使わない。GameManagerが走査を止める（`0x0041AC1E`）ので試合は進まない
//! - 合成の入力`[2]`だけを渡す。ポーズのメニューが読むのは`[2]+0x06`（押した瞬間のワード）だけ
//! - `[0]`・`[1]`には渡さない。入力の地点がpollを呼ばずに戻るので渡さなければ前の状態のまま残る。毎tick渡すとキーごとのリピートのカウンタがホストより進む
//!
//! 再開を決めるとメニューは状態3になり、`CLOSE_FRAMES`後に閉じる。試合も閉じたtickから進むのでそのtickに次の`Frame`を使う。
//! 閉じるtickのGameManagerは`[2]+0x06`のEscも見る。前のワードがホストと同じになるように状態3の間の`[2]`には最後の`Frame`の`p1|p2`を渡す。
#![forbid(unsafe_code)]

use higanr_core::input_model::MATCH_SEND_MASK;
use higanr_core::input_model::keys::ESC;
use higanr_core::return_flow::{CLOSE_FRAMES, PlayView, pause};
use higanr_core::wire::Seat;

use super::WatchPlay;
use crate::netplay::peer_wait::ESC_HOLD_MS;
use crate::netplay::{Action, Game};

/// マッチの外でEscを離した後に長押しの案内を残す時間（ms）。長押しの長さと同じ。
pub const ESC_HINT_KEEP_MS: u32 = ESC_HOLD_MS;

/// ゲームのポーズの間に手元の入力から`[2]`へ渡すビット。ネット対戦で送るワードと同じマスク。
/// 手元の入力（`Game::local_input`）は台本ならマスク済み、デバイスならpollの生のワード。生のワードには次のキーも入っているので落とす:
/// - Q（`pause::KEY_TO_TITLE`）: どの状態からでも「タイトルへ戻る」に移る（`0x004347AD`）
/// - P/Home（`0x0800`）: ゲームがスクリーンショットを撮る（`0x0042DBAA`）
/// - Enterなど
pub(super) const PAUSE_KEYS: u16 = MATCH_SEND_MASK;
const _: () = assert!(
    PAUSE_KEYS & pause::KEY_TO_TITLE == 0 && PAUSE_KEYS & 0x0800 == 0 && PAUSE_KEYS & ESC != 0
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LocalPause {
    Off,
    /// Escを渡した次のtick。ポーズが開いたかどうかを見る。
    Opening,
    /// ゲームのポーズが開いている。
    Open,
    /// ポーズが閉じるtick。次の`Frame`を使う。記録がなければ描画だけのフレームにして次のtickもこのまま。`prev2`は前のtickの`[2]`。
    Closing {
        prev2: u16,
    },
    /// 閉じるtickに`Frame`を使った。次のtickに閉じたかどうかを見る。
    /// `reopen`: その`Frame`の`[2]`にEscの押した瞬間があったかどうか。trueならホストのゲームもポーズを開いたので閉じた直後に開き直すのが正しい。
    Closed {
        reopen: bool,
    },
    /// 重ね描きの一時停止。描画だけのフレームを続け、記録を使わない。
    Overlay,
}

/// 一時停止の集計（本ログ用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PauseStats {
    /// ゲームのポーズを開いた回数と開いている間のtick（Escのtickは除く）。
    pub opened: u32,
    pub ticks: u64,
    /// ポーズが閉じるtickに次の`Frame`を使った回数。
    pub resumed: u32,
    /// 閉じた直後にホストと同じくポーズが開き直した回数。正しい動き。
    pub reopened: u32,
    /// 予想と違った回数: Escを渡したのにポーズが開かなかった。試合は最後のワードで1フレーム進んでしまった。
    pub open_slips: u32,
    /// 予想と違った回数: 閉じるtickに閉じなかった・その前に閉じた・開き直しがホストと合わない。
    pub close_slips: u32,
    /// ポーズの状態を読めなかった回数。閉じた後の確認のほかは描画だけのフレームにする。
    pub unreadable: u32,
    /// `pause_broken`のマッチでゲームのポーズの代わりに重ね描きの一時停止にした回数。
    pub fallbacks: u32,
    /// ポーズの「タイトルへ戻る」で観戦を終えた回数（0か1）。
    pub quits: u32,
    /// 重ね描きの一時停止の回数とその間のtick。
    pub overlays: u32,
    pub overlay_ticks: u64,
    /// マッチの外でEscを押した回数（押した瞬間を数える）。
    pub esc_outside: u32,
}

/// 左上の1行に出す観戦者の知らせ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchNotice {
    /// 次のキャラ選択から映る（`WatchPlay::awaiting_select`）。
    NextSelect,
    /// 重ね描きの一時停止。
    Paused,
    /// マッチの外でEscを押した。3秒の長押しで観戦をやめることを案内する。
    EscHold,
}

impl WatchPlay {
    /// マッチの中のtickで一時停止を扱う。`Some`ならこのtickは記録を使わずその値を返す。`None`なら`match_frame`へ進んで記録を使う。
    pub(super) fn pause_tick<G: Game>(&mut self, game: &mut G, esc: bool) -> Option<Action> {
        if let LocalPause::Closed { reopen } = self.pause {
            self.check_closed(game, reopen);
        }
        match self.pause {
            LocalPause::Off => esc.then(|| self.open_pause(game)),
            LocalPause::Overlay => {
                self.mark_used();
                if esc {
                    self.pause = LocalPause::Off;
                    return None;
                }
                self.stats.pause.overlay_ticks = self.stats.pause.overlay_ticks.saturating_add(1);
                Some(Action::RenderOnly)
            }
            LocalPause::Opening | LocalPause::Open | LocalPause::Closing { .. } => {
                self.game_pause(game)
            }
            LocalPause::Closed { .. } => None,
        }
    }

    /// `match_frame`の後に呼ぶ。ポーズが閉じるtickに`Frame`を使えたら次のtickに閉じたかどうかを見る。
    pub(super) fn after_close(&mut self, a: Action) {
        if let (LocalPause::Closing { prev2 }, Action::Played(r)) = (self.pause, a) {
            self.pause = LocalPause::Closed {
                reopen: (r.p1 | r.p2) & ESC & !prev2 != 0,
            };
            self.stats.pause.resumed = self.stats.pause.resumed.saturating_add(1);
        }
    }

    /// Escを押したtick。記録は使わない。ゲームのポーズを開けるなら`[2]`に最後のワードとEscを渡す。開けなければ重ね描きの一時停止にする。
    fn open_pause<G: Game>(&mut self, game: &mut G) -> Action {
        self.mark_used();
        let (p1, p2) = self.last_words;
        // GameManagerがポーズを開くのはポーズ・終わりのメニュー・読み込みのどれでもなく`[2]+0x06 & 8`のとき（`0x0041AB4E`〜`0x0041AB7B`）。
        // `+0x06`は押した瞬間なので前のワードにEscが入っていると開けない。
        let can = game
            .play_view()
            .is_some_and(|v| !v.loading && !v.paused && !v.end_menu)
            && (p1 | p2) & ESC == 0;
        if !can || self.pause_broken {
            if can {
                self.stats.pause.fallbacks = self.stats.pause.fallbacks.saturating_add(1);
            }
            self.pause = LocalPause::Overlay;
            let s = &mut self.stats.pause;
            s.overlays = s.overlays.saturating_add(1);
            s.overlay_ticks = s.overlay_ticks.saturating_add(1);
            return Action::RenderOnly;
        }
        game.feed(2, p1 | p2 | ESC);
        self.pause = LocalPause::Opening;
        self.stats.pause.opened = self.stats.pause.opened.saturating_add(1);
        Action::Zero
    }

    /// ゲームのポーズが開いている間の1 tick。読んだ状態とカウンタは前のtickの終わりの値。
    fn game_pause<G: Game>(&mut self, game: &mut G) -> Option<Action> {
        self.mark_used();
        let view = game.play_view();
        if self.pause == LocalPause::Opening {
            match view {
                Some(v) if v.paused => self.pause = LocalPause::Open,
                Some(_) => {
                    self.stats.pause.open_slips = self.stats.pause.open_slips.saturating_add(1);
                    self.slip(LocalPause::Off);
                    return None;
                }
                None => return Some(self.unreadable()),
            }
        }
        let menu = match view {
            Some(PlayView {
                paused: true,
                pause: Some(m),
                ..
            }) => m,
            Some(PlayView { paused: false, .. }) => {
                // 閉じるtickより前に閉じた。試合が最後のワードで進んでしまった。
                self.stats.pause.close_slips = self.stats.pause.close_slips.saturating_add(1);
                self.slip(LocalPause::Off);
                return None;
            }
            _ => return Some(self.unreadable()),
        };
        self.stats.pause.ticks = self.stats.pause.ticks.saturating_add(1);
        let (p1, p2) = self.last_words;
        let w2 = match menu.state {
            pause::LEAVING => {
                // 「タイトルへ戻る」の「はい」が決まった。観戦を終える。`finish`が`leaving`をtrueにするのでこの後のEscで再開へ戻ることはない。
                self.stats.pause.quits = self.stats.pause.quits.saturating_add(1);
                self.quit_by_esc();
                self.pause = LocalPause::Off;
                return Some(self.leaving_tick(game));
            }
            pause::RESUMING if menu.frames >= CLOSE_FRAMES => {
                self.pause = LocalPause::Closing { prev2: p1 | p2 };
                return None;
            }
            pause::RESUMING => p1 | p2,
            _ => game.local_input(Seat::P1) & PAUSE_KEYS,
        };
        game.feed(2, w2);
        Some(Action::Zero)
    }

    /// 閉じるtickの次にポーズが閉じたかどうかを見る。`reopen`なら開き直していれば正しい。
    fn check_closed<G: Game>(&mut self, game: &mut G, reopen: bool) {
        self.pause = LocalPause::Off;
        let ok = match game.play_view() {
            Some(PlayView { paused: false, .. }) => !reopen,
            Some(PlayView {
                paused: true,
                pause: Some(m),
                ..
            }) if m.state == pause::INIT => {
                if reopen {
                    self.stats.pause.reopened = self.stats.pause.reopened.saturating_add(1);
                }
                reopen
            }
            Some(_) => {
                // 閉じなかった。使った`Frame`は試合に入らないまま失われた。ポーズの処理は続ける。
                self.pause = LocalPause::Open;
                false
            }
            None => {
                self.stats.pause.unreadable = self.stats.pause.unreadable.saturating_add(1);
                true
            }
        };
        if !ok {
            self.stats.pause.close_slips = self.stats.pause.close_slips.saturating_add(1);
            self.pause_broken = true;
        }
    }

    /// ポーズが予想どおりに動かなかった。このマッチの残りはゲームのポーズを開かない。`begin_seg`で元に戻る。
    fn slip(&mut self, next: LocalPause) {
        self.pause_broken = true;
        self.pause = next;
    }

    fn unreadable(&mut self) -> Action {
        self.stats.pause.unreadable = self.stats.pause.unreadable.saturating_add(1);
        Action::RenderOnly
    }

    /// マッチの中で観戦を終えた後（`leaving`）の1 tick。場面がマッチを出るまで呼ばれ、ゲームをタイトルへ戻す。
    /// 手元のキーボードで試合が進まないようにこのツールが作った`[2]`だけを渡す:
    /// - ポーズが閉じている: Escで開く
    /// - ポーズが開いている: Qで「タイトルへ戻る」（状態8）に移す。20 tick後に次の要求が1（メニュー）になる
    /// - 状態8とポーズの項目を作っている状態0: 何も押さない。状態8でEscを押すと再開へ戻る（`0x0043474B`）
    /// - 終わりのメニューが出ている・読み込み中・状態を読めない: 手元の入力からEscとQを落として渡す。メニューは観戦者が選ぶ
    ///
    /// EscとQは押した瞬間を作るために1 tickおきに押す。
    pub(super) fn leaving_tick<G: Game>(&mut self, game: &mut G) -> Action {
        let w2 = match game.play_view() {
            Some(PlayView {
                paused: true,
                pause: Some(m),
                ..
            }) if m.state == pause::LEAVING || m.state == pause::INIT => 0,
            Some(PlayView { paused: true, .. }) => self.leave_press(pause::KEY_TO_TITLE),
            Some(PlayView {
                loading: false,
                end_menu: false,
                ..
            }) => self.leave_press(ESC),
            _ => game.local_input(Seat::P1) & PAUSE_KEYS & !ESC,
        };
        game.feed(2, w2);
        Action::Zero
    }

    fn leave_press(&mut self, key: u16) -> u16 {
        self.leave_pulse = !self.leave_pulse;
        if self.leave_pulse { key } else { 0 }
    }
}
