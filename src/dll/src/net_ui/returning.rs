//! 対戦の後に接続が終わったら「妖怪 対 妖怪」まで戻す`NetUi`の部分。どのキーを押すかは`higanr_core::return_flow`が決める。
//! 1. `net_input`が`NetPlay::take_lost`から理由を受け取り、`on_lost`で始める
//! 2. `tick_inner`の先頭で毎tick`return_tick`を呼び、カーソルが「妖怪 対 妖怪」に着くまで場面を問わず進める。途中でネットワークを後始末しても続ける
//!
//! ゲームのメモリには書かない。入力ワードを作ってfeedするだけ。
//! 接続している試合のtickに増える処理は`ret`があるかどうかの比較だけ。

use higanr_core::input_model::InputState;
use higanr_core::return_flow::{self, Facts, Finish, Flow, Reads, Screen, Why};
use higanr_core::wire::Seat;

use super::{NetUi, UiFacts, UiOut, UiStats};
use crate::netplay::{Action, Game, REQ_SAVE_AND_QUIT, SCENE_MATCH};
use crate::scripted::SCENE_MENU;

// 判断は`Flow::step`がする。この下はゲームの状態を集めて渡し、返ってきたワードをfeedする。

/// `Flow`が人の入力とInputManagerを読むのに使う。必要なtickだけ読まれる。
struct FlowReads<'a, G: Game> {
    game: &'a mut G,
    seat: Seat,
}

impl<G: Game> Reads for FlowReads<'_, G> {
    fn raw(&mut self) -> u16 {
        // 一時停止と終わりのメニューが読むのは`[2]`のワード（キーボードと両方のパッドを合わせたもの）。
        self.game.menu_words(self.seat)[2]
    }
    fn im(&mut self, index: usize) -> InputState {
        self.game.input_state(index)
    }
}

impl NetUi {
    /// 対戦の後に「妖怪 対 妖怪」へ戻すようにする。`chime`は戻り始めに音を鳴らす処理。
    /// ゲームのスレッドから呼ぶので鳴らすのは別のスレッドにする。
    pub fn with_return_flow(mut self, chime: Option<fn()>) -> NetUi {
        self.ret_on = true;
        self.lost_chime = chime;
        self
    }

    /// 戻し始めたとき・着いたとき・途中でやめたときに呼ぶ処理を設定する。ゲームのスレッドから呼ぶので確保しないこと。
    pub fn with_return_log(mut self, log: Option<fn(&UiStats)>) -> NetUi {
        self.ret_log = log;
        self
    }

    fn log_return(&self) {
        if let Some(log) = self.ret_log {
            log(&self.stats);
        }
    }

    /// 対戦が成立した後に接続が終わったときに呼び、戻し始める。1回の接続で1回だけ（`NetPlay::take_lost`）。
    /// 確認の枠で自分から抜けたときは戻さない。キャンセルを受けたゲームが自分で画面6へ戻るため。相手が先に抜けていたときは戻す。
    pub fn on_lost(&mut self, why: Why) {
        let by_menu = core::mem::take(&mut self.left_by_menu);
        if !self.ret_on || (by_menu && why != Why::PeerLeft) {
            return;
        }
        self.ret = Some(Flow::new());
        self.lost = Some(why);
        // 開いている確認の枠と、その後にゲームへ渡すはずのキャンセルを捨てる。ここからは戻す処理が入力を占有する。
        self.menu.reset();
        self.auto = None;
        self.stats.returns = self.stats.returns.saturating_add(1);
        self.log_return();
        if why != Why::SelfCut
            && let Some(chime) = self.lost_chime
        {
            chime();
        }
    }

    #[cfg(test)]
    pub fn returning(&self) -> bool {
        self.ret.is_some()
    }

    /// 戻す処理を1 tick進める。入力を占有したら`Some`を返す。feedも済ませる（描画だけのフレームではfeedしない）。
    /// 人に任せるtick（保存の画面）とやめたtickは`None`を返し、呼び手はいつもの処理へ進む。
    pub(super) fn return_tick<G: Game>(&mut self, game: &mut G, f: &UiFacts) -> Option<UiOut> {
        if self.ret.is_none() && (self.menu.is_active() || f.conn.is_linked()) {
            self.lost = None;
        }
        let flow = self.ret.as_mut()?;
        let (cur, next) = game.scenes();
        let facts = Facts {
            in_match: cur == SCENE_MATCH && next == SCENE_MATCH,
            in_menu: cur == SCENE_MENU && next == SCENE_MENU,
            save_quit: cur == SCENE_MATCH && next == REQ_SAVE_AND_QUIT,
            play: if cur == SCENE_MATCH {
                game.play_view()
            } else {
                None
            },
            // 場面2への切替のtickはMainMenuが取り除かれうるので読まない（`Game::menu_view`）。
            menu: if cur == SCENE_MENU && next != SCENE_MATCH {
                game.menu_view().map(|v| Screen {
                    id: v.screen,
                    sub: v.sub,
                    trans: v.trans,
                    cursor: v.cursor as i32,
                    decided: v.decided,
                })
            } else {
                None
            },
        };
        let s = flow.step(
            &facts,
            &mut FlowReads {
                game: &mut *game,
                seat: f.seat,
            },
        );
        match s.finish {
            Some(Finish::Arrived) => {
                self.ret = None;
                self.stats.return_arrived = self.stats.return_arrived.saturating_add(1);
                self.log_return();
            }
            Some(Finish::GaveUp(why)) => {
                self.ret = None;
                self.stats.return_gave_up = self.stats.return_gave_up.saturating_add(1);
                self.stats.return_why = why.encode();
                self.log_return();
            }
            None => {}
        }
        let mut out = UiOut {
            save_quit: s.save_quit,
            ..UiOut::default()
        };
        match s.out {
            return_flow::Out::Pass => return None,
            return_flow::Out::Freeze => out.action = Some(Action::RenderOnly),
            return_flow::Out::Feed(w) => {
                for (i, x) in w.into_iter().enumerate() {
                    game.feed(i as u32, x);
                }
                out.action = Some(Action::Menu);
            }
        }
        self.publish_corner(f);
        Some(out)
    }
}
