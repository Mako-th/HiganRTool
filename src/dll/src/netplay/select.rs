//! `NetPlay`のうち、マッチの前の選択画面とマッチに入る直前の処理。
//! - `menu_tick`: 選択画面の1 tick。カーソルは両者の入力ワードで動かし、決定とキャンセルはSTEPで決まった順に入力する（`higanr_core::selection`）。キャラ選択の相手のカーソルだけは位置を書く
//! - `hold`: 止める地点の1 tick。ゲームがマッチへ移る要求を出したところで止め、両者のSELECTがそろったらその値をゲームに書いて読み込みへ進む
//!
//! ゲームのスレッドで走るので確保もパニックもしない。

use higanr_core::delay_pick::DelayPick;
use higanr_core::input_model::{MATCH_SEND_MASK, enter_as_decide};
use higanr_core::link::{Connected, FormatSwitch, SelExit};
use higanr_core::lockstep::{Role, by_seat};
use higanr_core::menu_model::{
    APPLY_CLEAR_BITS, KEY_CTRL, MAP_ITEM_RANDOM_ANY, Outcome, SCREEN_CHARA, SCREEN_DIFFICULTY,
    SCREEN_MAP, TRANSITION_BITS, map_select_byte, outcome_of,
};
use higanr_core::selection::Press;
use higanr_core::wire::{ByeReason, FormatValue, Record, Select, Step, StepKind};

use super::{
    Action, CursorWrite, Decisions, End, Game, MENU_HOLD_LIMIT, MENU_RETRY_TICKS, Net, NetPlay,
    Phase, Stats, StepRec, feed3, value_mode, write_cursor, write_plan_cursors,
};
use crate::net_portrait::Locked;
use crate::net_select::{self, MenuView};

/// 観戦者へ送った押下を覚えておく数の上限。超えた選択は再戦で送り直さない。
const SPEC_STEPS_MAX: usize = 32;

/// 観戦用。選択で観戦者へ送った押下と、同じtickの両サイドの入力ワード（`Record::Menu`）。
/// 再戦の`Seg`の後ろにもう一度送る。再戦の途中から入った観戦者を1戦目でなく再戦の頭から始めさせるため。
/// 再戦は乱数を引き継ぐので、送り直す`Select`のシードは切替のtickの値にする。
#[derive(Clone, Copy)]
pub(super) struct SpecSteps {
    /// 今の選択の分。
    cur: [Option<(Step, u16, u16)>; SPEC_STEPS_MAX],
    cur_len: usize,
    /// 今の選択が上限を超えたかどうか。
    cur_over: bool,
    /// 最後に終わった選択の分。再戦で送り直す。
    last: [Option<(Step, u16, u16)>; SPEC_STEPS_MAX],
    /// `last`の数。0なら送り直さない（押下のない選択か上限を超えた選択）。
    pub(super) last_len: usize,
}

impl SpecSteps {
    pub(super) const fn new() -> Self {
        Self {
            cur: [None; SPEC_STEPS_MAX],
            cur_len: 0,
            cur_over: false,
            last: [None; SPEC_STEPS_MAX],
            last_len: 0,
        }
    }

    fn note(&mut self, st: Step, m1: u16, m2: u16) {
        match self.cur.get_mut(self.cur_len) {
            Some(slot) => {
                *slot = Some((st, m1, m2));
                self.cur_len += 1;
            }
            None => self.cur_over = true,
        }
    }

    /// 選択が終わって`Select`を送ったときに呼ぶ。ここまでの押下を再戦で送り直す分にする。
    fn seal(&mut self) {
        self.last = self.cur;
        self.last_len = if self.cur_over { 0 } else { self.cur_len };
        self.cur_len = 0;
        self.cur_over = false;
    }

    pub(super) fn last(&self) -> impl Iterator<Item = (Step, u16, u16)> + '_ {
        self.last.iter().take(self.last_len).flatten().copied()
    }
}

impl NetPlay {
    /// 選択画面の1 tick。今の場面が1（メニュー）で次の要求が2（マッチ）でないtickに呼ぶ。選択画面でなければ`Local`を返す。
    pub(super) fn menu_tick<G: Game, N: Net>(&mut self, game: &mut G, net: &mut N) -> Action {
        let view = game.menu_view().filter(net_select::in_selection);
        self.hud_screen = view.map_or(0, |v| u8::try_from(v.screen).unwrap_or(0));
        let Some(c) = self.link.connected_mut() else {
            return Action::Local;
        };
        let Some(v) = view else {
            self.menu_retry = None;
            if self.menu_net && c.selection().is_active() {
                c.leave_selection();
                self.stats.menu_lost = self.stats.menu_lost.saturating_add(1);
            }
            self.menu_net = false;
            return Action::Local;
        };
        let seat = c.seat();
        let role = c.role();
        let entering = !c.selection().is_active();
        if entering {
            c.enter_selection();
            self.menu_net = true;
            self.decisions = Decisions::default();
            self.map_decided = false;
            self.menu_hold_run = 0;
            self.menu_retry = None;
        }
        // 選択画面の入力ワードにも試合と同じマスクを使う。Ctrl（キャラとマップの「ランダム」）は残り、自分のゲームにも相手にも届く。
        // Ctrl+数字やCtrl+TabのCtrlも同じ。
        let raw = enter_as_decide(game.local_input(seat)) & MATCH_SEND_MASK;
        let pressed = if entering { 0 } else { raw & !self.menu_prev };
        self.menu_prev = raw;
        let my = net_select::seat_index(seat);
        // 難易度とマップの画面では、ホストが送る合わせ（`StepKind::Align`）でゲストのカーソルをホストの値にそろえる。
        // 合わせが届くまでゲストは動かず押下も要求しない。相手が来る前の動きは捨てられるので、動くとカーソルの値だけが食い違う。ホストは止めない。
        // キャラ選択には合わせがない。相手のカーソルは下の`peer_sync`が位置で書く。
        let screen8 = u8::try_from(v.screen).unwrap_or(0);
        let mute = role == Role::Guest && !c.selection().is_aligned(screen8);
        let mut press = net_select::local_press(&v, raw, pressed, my);
        // 同期方式の切り替え（Ctrl+Tab）。キャラ選択で両者がrollbackに対応しているときだけ、今と反対の同期方式にする押下を作る。
        // 同じtickに決定かキャンセルがあればTabは捨てる。ゲストの押下は同期方式だけの要求で、Dとautoはホストが決める。
        if std::mem::take(&mut self.tab_edge) {
            if screen8 == SCREEN_CHARA && c.rollback_able() && press.is_none() {
                press = Some(Press {
                    kind: StepKind::Format,
                    value: FormatValue::request(c.mode().other()),
                    screen: screen8,
                });
                self.stats.format_asked = self.stats.format_asked.saturating_add(1);
            } else {
                self.stats.tab_ignored = self.stats.tab_ignored.saturating_add(1);
            }
        }
        let mut retried: Option<u32> = None;
        // 前に捨てられた押下（`menu_retry`）をゲームが読む状態になったtickに押し直す。
        // 新しい押下がある・期限が切れた・画面が変わった・同期方式がもう望みどおりのときは押し直しをやめる。
        match (press, self.menu_retry) {
            (Some(_), _) | (None, None) => self.menu_retry = None,
            (None, Some((p, left))) => {
                if left == 0
                    || u32::from(p.screen) != v.screen
                    || (p.kind == StepKind::Format && value_mode(p.value) == c.mode())
                {
                    self.menu_retry = None;
                } else if !mute && net_select::reads(&v, p.kind, p.value) {
                    press = Some(net_select::repress(&v, p, my));
                    retried = Some(left);
                    self.menu_retry = None;
                    self.stats.menu_retries = self.stats.menu_retries.saturating_add(1);
                } else {
                    self.menu_retry = Some((p, left - 1));
                }
            }
        }
        // 合わせを待つゲストの押下は、合わせの後に押し直す。
        if mute && let Some(p) = press.take() {
            self.menu_retry = Some((p, MENU_RETRY_TICKS));
        }
        // 同期方式の切り替えに載せるDとautoは実際に出すtickの値にする。押し直しを待つ間にCtrl+数字で変えたDも反映するため。
        if role == Role::Host
            && let Some(p) = press
            && p.kind == StepKind::Format
        {
            press = Some(Press {
                value: c.format_value_for(value_mode(p.value)).pack(),
                ..p
            });
        }
        // 相手が来ていてこの画面の合わせがまだなら、ホストは自分の押下より先に合わせを出す。このtickの押下は捨てられて押し直しになる。
        let human = press;
        let local = if mute {
            raw & !TRANSITION_BITS & !APPLY_CLEAR_BITS
        } else {
            raw & !TRANSITION_BITS
        };
        let align = if role == Role::Host
            && c.selection().align_due(screen8)
            && net_select::can_align_now(&v, local)
        {
            net_select::align_press(&v)
        } else {
            None
        };
        let pending = c.selection().next_apply();
        // ホスト: ゲストが要求した同期方式の切り替えに自分のDとautoを加えて、自分の押下として出す。`Selection`は要求のvalueをそのままSTEPにするので、ここで置き換える。
        // ホストの押下が先にあれば要求は`step`が合わずに捨てられる。ゲストは自分のSTEPが届くと要求をやめる。
        let guest_fmt = match (role, pending) {
            (Role::Host, Some(st)) if st.kind == StepKind::Format => Some(Press {
                kind: StepKind::Format,
                value: c.format_value_for(value_mode(st.value)).pack(),
                screen: st.screen,
            }),
            _ => None,
        };
        let fmt_from_peer = guest_fmt.is_some() && align.is_none() && human.is_none();
        let press = align.or(human).or(guest_fmt);
        // 届いた押下をゲームが読めないtick（画面に入る演出の間など）は次のtickへ持ち越す。続きすぎたら両者の画面が分かれたとみなしてやめる。
        let ready_ok = pending.is_some_and(|st| net_select::reads_step(&v, &st));
        if pending.is_some() && !ready_ok {
            self.menu_hold_run = self.menu_hold_run.saturating_add(1);
            self.stats.menu_held = self.stats.menu_held.saturating_add(1);
            if self.menu_hold_run > MENU_HOLD_LIMIT
                && let Some(st) = pending
            {
                c.close(ByeReason::Cancelled);
                self.finish(End::MenuStuck(st));
                return Action::Local;
            }
        } else {
            self.menu_hold_run = 0;
        }
        let my_request = c.selection().pending_press();
        let (own_screen, own_cursor) = net_select::own_cursor(&v, my);
        c.set_menu_cursor(own_screen, own_cursor);
        let fo = c.selection_frame(local, press, ready_ok, net, |fo| match fo.apply {
            Some(st) if outcome_of(st.screen, st.kind) != Outcome::Stay => SelExit::Leave,
            _ => SelExit::Stay,
        });
        // 観戦者へは相手の入力ワードをそのまま送る。観戦者のゲームは両サイドを入力ワードで動かす。
        // 自分のゲームへ渡す分は、キャラ選択ではカーソルを動かす方向と「ランダム」を除く。相手のカーソルは位置で書く（`peer_sync`）。
        let remote_rec = if mute {
            fo.remote & MATCH_SEND_MASK & !APPLY_CLEAR_BITS
        } else {
            fo.remote & MATCH_SEND_MASK
        };
        let remote = net_select::peer_word(v.screen, remote_rec);
        if remote_rec & KEY_CTRL != 0 {
            self.stats.menu_peer_random = self.stats.menu_peer_random.saturating_add(1);
        }
        let sync = if fo.apply.is_none() {
            net_select::peer_sync(&v, my, || c.take_peer_cursor())
        } else {
            None
        };
        // 自分の押下が入らずに捨てられたかどうか。捨てられた押下は後で押し直す。
        // ホスト: 前のSTEPがまだ届いていない・相手が来ていない・同じtickに合わせを出した
        // ゲスト: 要求していた押下（このtickの分を含む）の代わりにホストの別の押下が入った
        let same = |p: &Press, st: &Step| {
            p.kind == st.kind && p.value == st.value && p.screen == st.screen
        };
        let lost = match role {
            Role::Host => human.filter(|p| !fo.apply.is_some_and(|st| same(p, &st))),
            Role::Guest => match fo.apply {
                Some(st) => press
                    .or(my_request)
                    .filter(|p| !my_request.is_some_and(|m| same(&m, &st)) && !same(p, &st)),
                None => None,
            },
        };
        if let Some(p) = lost {
            let left = retried.map_or(MENU_RETRY_TICKS, |l| l.saturating_sub(1));
            self.menu_retry = (left > 0).then_some((p, left));
        }
        let mut spec_step = None;
        let words = match fo.apply {
            None => net_select::normal_words(seat, local, remote),
            Some(st) => {
                let is_align = st.kind == StepKind::Align;
                let plan = if is_align {
                    net_select::align_plan(&v, &st, seat, local, remote, role == Role::Guest)
                } else {
                    net_select::apply_plan(&v, &st, seat, local, remote)
                };
                let is_fmt = st.kind == StepKind::Format;
                // 自分が求めた押下かどうか。
                let own = match role {
                    Role::Host => press.is_some() && !(is_fmt && fmt_from_peer),
                    Role::Guest if is_fmt => my_request.is_some_and(|p| {
                        p.kind == StepKind::Format && value_mode(p.value) == value_mode(st.value)
                    }),
                    Role::Guest => my_request.is_some_and(|p| {
                        p.kind == st.kind && p.value == st.value && p.screen == st.screen
                    }),
                };
                if is_fmt {
                    // 同期方式を切り替える。両者が同じSTEPを同じ順で適用する。ゲームには何も入力しない。
                    Self::apply_format(c, &mut self.pick, &mut self.stats, &st, !own);
                    // 望みの同期方式になったので同期方式の押し直しはやめる。切り替えに追い越された決定とキャンセルの押し直しは残す。
                    if self
                        .menu_retry
                        .is_some_and(|(p, _)| p.kind == StepKind::Format)
                    {
                        self.menu_retry = None;
                    }
                }
                match plan.cursor {
                    Some(_) => self.write_plan(game, &v, &plan),
                    None if st.kind == StepKind::Decide || (is_align && role == Role::Guest) => {
                        self.stats.menu_align_miss = self.stats.menu_align_miss.saturating_add(1);
                    }
                    None => {}
                }
                self.steps.push(StepRec { step: st, own });
                if !is_fmt {
                    // 観戦者へ押下を送る。このtickの`Record::Menu`（下）より先に送る。
                    // 同期方式の切り替えは送らない。観戦者のゲームは同期方式によらず入力ワードの列だけで動くので、送ると押下として入ってしまう。
                    Self::spec_to(&self.spec, Record::Step(st));
                    spec_step = Some(st);
                }
                self.stats.menu_applied = self.stats.menu_applied.saturating_add(1);
                if st.kind == StepKind::Decide {
                    match st.screen {
                        SCREEN_DIFFICULTY => self.decisions.difficulty = Some(st.value & 3),
                        SCREEN_MAP => self.decisions.map_item = Some(st.value & 0x0F),
                        _ => {}
                    }
                }
                match outcome_of(st.screen, st.kind) {
                    Outcome::MapDecided => self.map_decided = true,
                    Outcome::LeftToMode => self.menu_net = false,
                    Outcome::Stay => {}
                }
                plan.words
            }
        };
        if let Some(s) = sync {
            self.write_peer_cursor(game, &v, s);
        }
        let [p1, p2, p3] = words;
        game.feed(0, p1);
        game.feed(1, p2);
        game.feed(2, p3);
        let (m1, m2) = by_seat(seat, local, remote_rec);
        Self::spec_to(&self.spec, Record::Menu { p1: m1, p2: m2 });
        if let Some(st) = spec_step {
            self.spec_steps.note(st, m1, m2);
        }
        self.stats.menu_frames = self.stats.menu_frames.saturating_add(1);
        Action::Menu
    }

    /// キャラ選択で相手のサイドのカーソルを相手の位置に書き、立ち絵も変える。手元で未解放のキャラでも変える。
    /// 相手がカーソルを動かしたときは、ゲームと同じカーソルの音も鳴らす。
    /// ゲームへ入力を渡す前（入力の地点）に呼ぶ。
    fn write_peer_cursor<G: Game>(&mut self, game: &mut G, v: &MenuView, s: net_select::PeerSync) {
        let (off, val) = s.cursor;
        let w = write_cursor(game, v, off, val, Some(s.portrait), Locked::Allow);
        self.count_cursor_write(w);
        if !matches!(w, CursorWrite::Wrote(_)) {
            return;
        }
        self.stats.menu_peer_writes = self.stats.menu_peer_writes.saturating_add(1);
        if s.sound {
            if game.cursor_se() {
                self.stats.menu_cursor_se = self.stats.menu_cursor_se.saturating_add(1);
            } else {
                self.stats.menu_cursor_se_failed =
                    self.stats.menu_cursor_se_failed.saturating_add(1);
            }
        }
    }

    /// 同期方式を切り替えるSTEPを適用する。通信の側（`Connected::switch_format`）とディレイの選択（`DelayPick::switch_mode`）を変える。
    /// 両者が同じSTEPを同じ順で適用するので、マッチの最初のINPUTより前に同じ値でそろう。
    /// 読み取れないvalueとこのペアで切り替えられないSTEPは、何も変えずに数える。
    /// `by_peer`: 相手が求めた切り替えかどうか
    fn apply_format(
        c: &mut Connected,
        pick: &mut Option<DelayPick>,
        stats: &mut Stats,
        st: &Step,
        by_peer: bool,
    ) {
        let Some(v) = FormatValue::unpack(st.value) else {
            stats.format_bad = stats.format_bad.saturating_add(1);
            return;
        };
        match c.switch_format(v, by_peer) {
            FormatSwitch::Refused => {
                stats.format_refused = stats.format_refused.saturating_add(1);
            }
            FormatSwitch::Changed { .. } | FormatSwitch::Reset => {
                stats.format_steps = stats.format_steps.saturating_add(1);
                if let Some(p) = pick.as_mut() {
                    p.switch_mode(v.mode);
                }
            }
        }
    }

    fn write_plan<G: Game>(&mut self, game: &mut G, v: &MenuView, plan: &net_select::ApplyPlan) {
        if let Some(w) = write_plan_cursors(game, v, plan) {
            self.count_cursor_write(w);
        }
    }

    fn count_cursor_write(&mut self, w: CursorWrite) {
        let s = &mut self.stats;
        w.count(
            &mut s.menu_align_miss,
            &mut s.menu_portrait_called,
            &mut s.menu_portrait_refused,
        );
    }

    /// 止める地点の1 tick。今の場面が1（メニュー）で次の要求が2（マッチ）になってから呼ぶ。
    /// 1. 自分の選択をSELECTで送る
    /// 2. 相手のSELECTが届くまで描画だけのフレームにして待つ
    /// 3. そろったら決まった値をゲームに書いて読み込みへ進む。相手の値が範囲の外なら書かずにやめる
    pub(super) fn hold<G: Game, N: Net>(&mut self, game: &mut G, net: &mut N) -> Action {
        feed3(game, 0, 0);
        let Some(c) = self.link.connected_mut() else {
            return Action::RenderOnly;
        };
        if !self.sel_left && self.map_decided {
            let (seat, role) = (c.seat(), c.role());
            let mut s = game.own_select(seat, role);
            if let Some(d) = self.decisions.difficulty {
                s.difficulty = d;
            }
            self.random_map = self.decisions.map_item == Some(MAP_ITEM_RANDOM_ANY);
            if let Some(m) = self.decisions.map_item {
                // 「解放済みから1つ」はホストがここで1つのマップに決める。
                s.map = if role == Role::Host && m == MAP_ITEM_RANDOM_ANY {
                    net_select::pick_any_map(&game.map_list(), s.rng_seed)
                } else {
                    map_select_byte(m)
                };
            }
            c.set_local_select(&s);
            self.sel_left = true;
            self.own_charge = s.charge;
            self.own_select = Some(s);
        }
        if !self.sel_left {
            // 選択画面を通らずに来た。検査の偽のゲームなど、選択画面を持たない相手のための経路。本物は`require_net_selection`がtrueなのでここへ来ない。
            if !self.sel_entered {
                c.enter_selection();
                self.sel_entered = true;
            }
            let (seat, role) = (c.seat(), c.role());
            let press = (role == Role::Host && c.selection().peer_present()).then_some(Press {
                kind: StepKind::Decide,
                value: 0,
                screen: 0,
            });
            let mut own: Option<Select> = None;
            c.selection_frame(0, press, true, net, |fo| {
                if fo.apply.is_some() {
                    let s = game.own_select(seat, role);
                    own = Some(s);
                    SelExit::Decided(s)
                } else {
                    SelExit::Stay
                }
            });
            if let Some(s) = own {
                self.sel_left = true;
                self.own_charge = s.charge;
                self.own_select = Some(s);
            }
        }
        let agreed = c
            .selection()
            .selects_ready()
            .then(|| c.selection().agreed())
            .flatten();
        let Some(a) = agreed else {
            self.stats.hold_frames = self.stats.hold_frames.saturating_add(1);
            self.hold_run = self.hold_run.saturating_add(1);
            return Action::RenderOnly;
        };
        self.hold_run = 0;
        if let Err(bad) = game.apply_agreed(c.seat().other(), &a) {
            c.close(ByeReason::Cancelled);
            self.finish(End::BadSelect(bad));
            self.stats.zero_ticks = self.stats.zero_ticks.saturating_add(1);
            return Action::Zero;
        }
        Self::spec_selects(&self.spec, c.seat(), self.own_select, &a);
        self.spec_steps.seal();
        self.peer_charge = a.peer.charge;
        self.count_agreed(&a);
        self.agreed = Some(a);
        self.sel_entered = false;
        self.sel_left = false;
        self.map_decided = false;
        self.menu_net = false;
        self.leave_seg();
        self.phase = Phase::Loading;
        self.stats.zero_ticks = self.stats.zero_ticks.saturating_add(1);
        Action::Zero
    }
}
