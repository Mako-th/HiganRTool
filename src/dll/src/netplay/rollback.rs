//! rollback方式のマッチを進める。delay方式の`lockstep_tick`の代わりに`NetPlay`の入力と通信でrollbackのステートマシン（`Rollback`）を動かす。
//! フックからの呼び出しは`script_win/rb_hooks.rs`にある。
//!
//! 1フレームの流れ:
//! 1. do_frameが更新の走査を呼ぶ直前（`0x0042DCA9`）のフックが[`NetPlay::rollback_scan`]を呼ぶ
//!    - 受信と生存確認 → 自分の入力の取得と送信 → 入力の地点の順に進める。待っている間に相手の入力が届いたら巻き戻しと進め直しもここでする
//!    - 走査を呼んで更新を1回するか描画だけのフレームにする。呼び終えたら[`RbScan::Ran`]、呼んでいなければ[`RbScan::Pass`]を返す
//! 2. 画面の差し替え（Present）の後のフックが[`NetPlay::rollback_post_present`]を呼ぶ
//!    - 受信してから、状態をコピーするか届いた入力で進め直す
//!
//! 1と2はどちらも最後に、確定した入力だけを観戦・記録・CHECKへ渡す（[`NetPlay::rb_drain`]）。予測の入力は渡さない。
//!
//! マッチの終わり:
//! 1. 場面の境目が確定すると`rollback_scan`は`Pass`を返し、走査は普段どおり1回呼ばれる
//! 2. 走査の中の`on_input`が再戦か退出の要求を見て`leave_seg`でマッチを出る。このとき`rb_epoch`が進む
//! 3. 次の`rollback_scan`が`rb_epoch`の差を見て`PlayState::begin_seg`を呼ぶ
//!
//! delay方式では[`NetPlay::rollback_ready`]がfalseになり、走査は普段どおり呼ばれる。
//! 遅延: rollback方式で入力からPresentまでの間に足すのは走査のフック1段と受信処理（ほかの短い読みは`rollback_play.rs`の先頭）。相手の入力を待つ時間の上限はdelay方式と同じ（`wait_budget_us`）。
#![forbid(unsafe_code)]

use higanr_core::rollback::{After, GlideParams, SYNC_HEAD_FRAMES, Step, Wait, Window};

use super::*;
use crate::pacing::glide;
use crate::rollback_play::{self, Machine, PlayMem, PlayState, PostFrame, ScanFrame};

/// `rollback_scan`の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RbScan {
    /// 走査を呼び終えた（更新1回か描画だけのフレーム）。フックは`ret`をdo_frameへ返す。
    Ran { ret: i32 },
    /// 走査を呼んでいない。フックは走査を普段どおり1回呼ぶ。delay方式・場面の境目・マッチをやめた後・ネット対戦の外で返す。
    Pass,
}

/// rollbackを続けられずにマッチをやめた理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RbAbort {
    CoreFault,
    ScanBroken,
    PostBroken,
    /// フックが走査を呼ばなかったtickに、再戦でも退出でもないのに`lockstep_tick`が呼ばれた。delay方式の処理を重ねると予測で進めた分と食い違う。
    Stray,
}

impl RbAbort {
    pub fn text(self) -> &'static str {
        match self {
            RbAbort::CoreFault => "状態機械の内部の食い違い",
            RbAbort::ScanBroken => "走査の包みのフックで窓の食い違い",
            RbAbort::PostBroken => "Present の後のフックで窓の食い違い",
            RbAbort::Stray => "フックが走査を呼ばなかった tick に入力の地点が今までの経路へ来た",
        }
    }
}

/// `rollback_play`の手順に渡す[`Machine`]の実装。`rollback_scan`を1回呼ぶ間だけ使う。
struct NpMachine<'a, G: Game, N: Net> {
    np: &'a mut NetPlay,
    game: &'a mut G,
    net: &'a mut N,
    /// 相手からの入力やDを待ち始めた時刻（µs）。待っていなければNone。
    wait_start: Option<u64>,
    /// 待ちの予算を使い切ったかどうか。
    timed_out: bool,
}

impl<G: Game, N: Net> Machine for NpMachine<'_, G, N> {
    fn mode(&self) -> Mode {
        self.np.link.connected().map_or(Mode::Delay, |c| c.mode())
    }

    /// マッチの始まりのD（`Rollback::seg_delay`）。取った入力がない始まりのフレームの判定（`is_prefill`）に使う。
    /// マッチの途中でDが増えていると、今のDでは取った入力のあるフレームまで入力0とみなしてしまう。
    fn delay(&self) -> u8 {
        self.np
            .link
            .connected()
            .and_then(|c| c.rollback())
            .map_or(0, |r| r.seg_delay())
    }

    fn remote_next(&self) -> u32 {
        self.np
            .link
            .connected()
            .and_then(|c| c.rollback())
            .map_or(0, |r| r.remote_next())
    }

    fn scene_ended(&self) -> bool {
        self.np
            .link
            .connected()
            .and_then(|c| c.rollback())
            .is_some_and(|r| r.scene_ended())
    }

    fn captured(&self) -> bool {
        self.np.link.connected().is_none_or(|c| c.captured())
    }

    fn capture(&mut self) -> Result<(), CaptureError> {
        let now = ms(self.net.now_us());
        // Ctrl+数字などのキーは入力を取る前に1回読む。
        self.np.digit_tick(&mut *self.game);
        let Some(c) = self.np.link.connected_mut() else {
            return Err(CaptureError::Full);
        };
        if c.captured() {
            return Err(CaptureError::AlreadyCaptured);
        }
        // ゲストはこのマッチのDをホストのINPUTで知るまで自分の入力を読まない。読んで持ち越すと数フレーム前の入力を使うことになる。台本も進めない。
        // その間は入力ワードが0個のINPUTを再送して待つ。
        if !c.delay_known() {
            c.wait_delay(now, &mut *self.net);
            return Err(CaptureError::NoDelay);
        }
        self.np.capture_local(&mut *self.game, &mut *self.net, now)
    }

    fn input_point<W: Window>(&mut self, w: &mut W) -> Step {
        let now = ms(self.net.now_us());
        match self
            .np
            .link
            .connected_mut()
            .and_then(|c| c.rollback_input_point(w, now, &mut *self.net))
        {
            Some(step) => step,
            None => Step::Wait(Wait::Fault),
        }
    }

    fn wait(&mut self, _why: Wait) -> bool {
        // 待つ理由かどうかは`rollback_play`の側が先に見ている（`retry_after_wait`）。ここで見るのはネットワークの側の条件だけ。
        if self.np.phase != Phase::Lockstep {
            return false;
        }
        let now = self.net.now_us();
        let start = *self.wait_start.get_or_insert(now);
        let deadline = start.saturating_add(u64::from(self.np.cfg.wait_budget_us));
        if now >= deadline {
            self.timed_out = true;
            return false;
        }
        self.np.wait_step(&mut *self.net, now, deadline);
        self.np.phase == Phase::Lockstep
    }
}

impl NetPlay {
    /// マッチをrollbackのステートマシンで進めている間かどうか。`Phase::Lockstep`で同期方式がrollbackのときだけtrue。
    pub fn rollback_ready(&self) -> bool {
        self.phase == Phase::Lockstep
            && self
                .link
                .connected()
                .is_some_and(|c| c.rollback().is_some())
    }

    /// rollbackのステートマシンのカウンタ（接続の合計）。rollbackの接続でなければ`None`。
    pub fn rollback_core_stats(&self) -> Option<higanr_core::rollback::Stats> {
        self.link
            .connected()
            .and_then(|c| c.rollback())
            .map(|r| r.stats())
    }

    /// 前に呼んだ後にマッチを出ていたら、状態のコピーとアドレスの表を捨てる。
    fn rb_sync_seg(&mut self, st: &mut PlayState) {
        if !self.rb_bound {
            // この接続の最初の呼び出し。`PlayState`は静的なので前の接続の食い違いのフラグが残っていることがある。
            // `rb_epoch`は`NetPlay`ごとに0から数えるので差を見ても新しい接続と分からない。
            st.begin_conn();
            self.rb_bound = true;
            self.rb_seen = self.rb_epoch;
        } else if self.rb_seen != self.rb_epoch {
            st.begin_seg();
            self.rb_seen = self.rb_epoch;
        }
        if let Some(c) = self.link.connected() {
            st.set_end_seg(c.seg());
        }
    }

    /// rollbackを続けられないのでマッチをやめる。相手へBYE(取消)を送り、その後は自分の入力で続ける。
    /// 最初の1回だけ、理由とそれまでに確定したフレームの数を残す。
    pub(super) fn rb_abort(&mut self, why: RbAbort) {
        self.stats.rb_aborts = self.stats.rb_aborts.saturating_add(1);
        if self.rb_abort_first.is_none() {
            self.rb_abort_first = Some((why, self.stats.played));
        }
        self.close(ByeReason::Cancelled);
    }

    pub fn rb_aborts(&self) -> u32 {
        self.stats.rb_aborts
    }

    #[cfg(test)]
    pub fn rb_glide_last(&self) -> i32 {
        self.rb_glide_last
    }

    /// 最初にマッチをやめた理由と、それまでに確定したフレームの数。
    pub fn rb_abort_first(&self) -> Option<(RbAbort, u64)> {
        self.rb_abort_first
    }

    /// do_frameが更新の走査を呼ぶ直前（`0x0042DCA9`）のフックから呼ぶ。
    /// `game`: 自分の入力を読むゲーム / `sink`: 確定した1フレームごとの記録を受け取る関数
    pub fn rollback_scan<G: Game, N: Net>(
        &mut self,
        game: &mut G,
        net: &mut N,
        st: &mut PlayState,
        mem: &mut dyn PlayMem,
        sink: &mut dyn FnMut(&FrameRec, &FrameTiming),
    ) -> RbScan {
        if !self.rollback_ready() {
            // delay方式・マッチの外・マッチをやめた後。ゲームの確保をDLLの領域へ向けたままなら元に戻す。
            st.set_redirect(mem, false);
            return RbScan::Pass;
        }
        self.rb_sync_seg(st);
        // `Ran`を返すtickは走査の中の入力の地点が`on_input`を通らない。`on_input`がする受信などをここでする。
        self.stats.ticks = self.stats.ticks.saturating_add(1);
        self.pump(net);
        self.watch_end();
        self.sync_pong(net);
        if !self.rollback_ready() {
            st.set_redirect(mem, false);
            return RbScan::Pass;
        }
        let (out, timed_out, waited_us) = {
            let mut m = NpMachine {
                np: &mut *self,
                game,
                net: &mut *net,
                wait_start: None,
                timed_out: false,
            };
            let out = rollback_play::scan_point_with(&mut m, st, mem);
            let waited = m.wait_start.map_or(0, |s| m.net.now_us().saturating_sub(s));
            (out, m.timed_out, waited.min(u64::from(u32::MAX)) as u32)
        };
        self.rb_drain(net, st, waited_us, sink);
        // 時刻合わせで変えるフレームの長さ（ppm）を次のフレームの待ちへ渡す。1フレームに1回。
        // 効くのはこのツールがフレームの間隔を決めるときだけ。ゲーム自身が待つ区間（フルスクリーン）では先頭のフックが捨てる。
        if let Some(c) = self.link.connected_mut() {
            let ppm = c.rollback_glide_ppm(&GlideParams::DEFAULT, glide().frame_us());
            let open = c.rollback().is_some_and(|r| r.glide_on());
            glide().request(ppm);
            glide().note_request(ppm, c.frame() >= SYNC_HEAD_FRAMES, open);
            self.rb_glide_last = ppm;
        }
        match out {
            ScanFrame::Ran { ret, step } => {
                match step {
                    Step::Wait(Wait::Fault) => {
                        st.set_redirect(mem, false);
                        self.rb_abort(RbAbort::CoreFault);
                    }
                    Step::Wait(why) => {
                        self.note_stall();
                        let kind = match why {
                            Wait::Sync => &mut self.stats.stalls_sync,
                            Wait::Ahead => &mut self.stats.stalls_ahead,
                            Wait::Boundary => &mut self.stats.stalls_boundary,
                            Wait::NotCaptured | Wait::Fault => &mut self.stats.stalls_other,
                        };
                        *kind = kind.saturating_add(1);
                        if timed_out && self.peer_finished {
                            self.finish(End::PeerBye(ByeReason::Finished));
                        }
                    }
                    _ => self.stall_run = 0,
                }
                RbScan::Ran { ret }
            }
            // 境目が確定した。走査を普段どおり呼ぶと`on_input`が再戦か退出の要求を見てマッチを出る。
            ScanFrame::SceneEnd => RbScan::Pass,
            ScanFrame::Broken(_) => {
                st.set_redirect(mem, false);
                self.rb_abort(RbAbort::ScanBroken);
                RbScan::Pass
            }
        }
    }

    /// 画面の差し替え（Present）の後に呼ぶ。状態をコピーするか、届いた相手の入力で確定の前線を進める。rollbackで進めている間でなければ`None`。
    pub fn rollback_post_present<N: Net>(
        &mut self,
        net: &mut N,
        st: &mut PlayState,
        mem: &mut dyn PlayMem,
        sink: &mut dyn FnMut(&FrameRec, &FrameTiming),
    ) -> Option<PostFrame> {
        if !self.rollback_ready() {
            return None;
        }
        // 描画の間に届いた入力を先に受信する。受信しないと進め直しが次のフレームまで遅れる。
        self.pump(net);
        self.watch_end();
        if !self.rollback_ready() {
            st.set_redirect(mem, false);
            return None;
        }
        self.rb_sync_seg(st);
        let hint = self
            .link
            .connected()
            .and_then(|c| c.rollback())
            .map(|r| (r.remote_next(), r.seg_delay()))?;
        let c = self.link.connected_mut()?;
        let r = rollback_play::post_present_with(hint, st, mem, &mut |w| {
            c.rollback_post_present(w).unwrap_or(After::Nothing)
        });
        self.rb_drain(net, st, 0, sink);
        if let PostFrame::Broken(_) = r {
            st.set_redirect(mem, false);
            self.rb_abort(RbAbort::PostBroken);
        }
        Some(r)
    }

    /// 確定した入力(frame, p1, p2)を古い順に観戦のリングバッファ・CHECK・`sink`・カウンタへ渡す。`PlayState`は予測の入力を溜めないので混ざらない。
    /// CHECKの作り方はdelay方式と同じ:
    /// - `CheckSource::InputDigest`: そのフレームまでの確定した入力のダイジェスト
    /// - `CheckSource::Game`: 確定したtickの始まりに読んだゲームの値
    ///
    /// `waited_us`: この呼び出しで相手の入力を待った時間
    fn rb_drain<N: Net>(
        &mut self,
        net: &mut N,
        st: &mut PlayState,
        waited_us: u32,
        sink: &mut dyn FnMut(&FrameRec, &FrameTiming),
    ) {
        let now_us = net.now_us();
        let NetPlay {
            link,
            cfg,
            digest,
            spec_digest,
            stats,
            spec,
            arrivals,
            timing,
            #[cfg(test)]
            sent_checks,
            ..
        } = &mut *self;
        let Some(c) = link.connected_mut() else {
            st.drain_confirmed(&mut |_, _, _| {});
            st.drain_checks(&mut |_| {});
            return;
        };
        let seg = c.seg();
        // 記録に付けるDは渡す時点の値。マッチの途中でDを変えた直後の数行は、前のDで取った入力にも新しいDが付くことがある。
        let delay = c.cur_delay();
        let source = cfg.check;
        let mut mismatch = None;
        st.drain_confirmed(&mut |frame, p1, p2| {
            if source == CheckSource::InputDigest {
                *digest = input_digest_push(*digest, p1, p2);
            }
            NetPlay::spec_digest_push(spec, spec_digest, frame, p1, p2);
            NetPlay::spec_to(spec, Record::Frame { frame, p1, p2 });
            stats.played = stats.played.saturating_add(1);
            let t = FrameTiming {
                delay,
                margin_us: NetPlay::margin_us(
                    arrivals,
                    seg,
                    frame,
                    now_us,
                    &mut stats.margin_unknown,
                ),
                wait_us: waited_us,
                // rollbackはフレームの始まりの待ち（`head_wait`）をしない。
                head_wait_us: 0,
            };
            *timing = t;
            sink(&FrameRec { seg, frame, p1, p2 }, &t);
            if source == CheckSource::InputDigest && is_check_frame(frame) {
                let chk = check_from_input_digest(seg, frame, *digest);
                #[cfg(test)]
                sent_checks.push(chk);
                let bad = NetPlay::send_check(c, spec, source, chk, *spec_digest, net);
                mismatch = mismatch.or(bad);
            }
        });
        st.drain_checks(&mut |chk| {
            // `InputDigest`のCHECKは上で送ったのでゲームの値は使わない。
            if source == CheckSource::Game {
                // 確定したtickの始まりの値。予測で進めた状態の値ではない。観戦の照合にも同じ値を使う。
                #[cfg(test)]
                sent_checks.push(*chk);
                let bad = NetPlay::send_check(c, spec, source, *chk, 0, net);
                mismatch = mismatch.or(bad);
            }
        });
        if let Some((local, remote)) = mismatch {
            self.desync(local, remote);
        }
    }
}
