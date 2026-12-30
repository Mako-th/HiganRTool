//! 観戦者の早送り。遅れて入った観戦者を小さな遅れまで追いつかせる。リプレイの高速再生も同じやり方で進める。
//!
//! 観戦者はマッチの途中で入るとそのマッチの始まりから再生する。普段の速さのままでは入るまでの時間の分だけずっと遅れる。
//! そこで記録が溜まっている間は1回の表示（do_frame）の中でゲームの更新（走査`0x0042C700`）を余分に回す。溜まった分が減ったら普段の速さに戻す。
//!
//! 1回の表示の流れ（`run_display`）。do_frameの走査のcall（`0x0042DCA9`）のラッパー（`rollback_win::rb_scan_entry`）から呼ばれる:
//! 1. 普段の走査を1回呼ぶ
//! 2. もう1回回してよいかを調べる（`WatchPlay::ff_more`）。回す数は`spectate_pace::Pace`が決め、1表示の回数と時間には上限がある
//! 3. 文字の数を最初の走査の前の値に戻してから走査を呼び、2へ戻る
//!
//! 余分な更新の扱い:
//! - 入力の地点（`0x0043112D`）では普段のtickと同じく`WatchPlay::on_input`が次の記録を使う
//! - `RESIM_TICK`を1にして`_ticks.csv`とペースの時刻の記録には入れない。入れると入力から画面の差し替えまでの計測が崩れる
//! - SEとBGMの待ち行列には触らない
//! - 回すのは次の記録がマッチのフレーム（`Frame`）の間だけ
//!
//! 観戦の早送りが動くのは観戦者のセッションがある実行（`Slot::Watch`）だけ。対戦（`Slot::Play`）は通らないので対戦の遅延は増えない。
//! 本物のゲームを呼ぶ側は`script_win/extra_scan.rs`にある。検査では偽のゲームを使う。
#![forbid(unsafe_code)]

use higanr_core::spectate_pace::REPLAY_MAX_EXTRA;
use higanr_core::wire::Record;

use super::WatchPlay;
use crate::netplay::Phase;
use crate::rollback_resim::abort_of;

/// 早送りを始める数・やめる数・1表示の余分の上限。観戦者の模型（coreの検査）と同じ値を使うのでcoreに置く。
pub use higanr_core::spectate_pace::{FF_ENTER_FRAMES, FF_EXIT_FRAMES, FF_MAX_EXTRA};
/// 1回の表示で余分な更新に使う時間の上限（µs）。60 Hzの1フレーム（16.7 ms）の約半分。越えたらその表示では打ち切る。
/// 描画とメッセージ処理を遅らせないため。遅いPCでは回数の上限より先にここで止まり、そのPCで進められる速さに落ちる。
pub const FF_BUDGET_US: u64 = 8_000;
/// リプレイの高速再生で余分な更新に使う時間の上限（µs）。1フレームの残りの4 ms強は描画と画面の差し替えに使う。
pub const REPLAY_BUDGET_US: u64 = 12_000;

/// 早送りの集計（本ログ用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FfStats {
    /// 走査のラッパーを通った表示の数。観戦者のtickが進むのに0のままなら早送りの経路が入っていない。
    pub begun: u64,
    /// 余分に回した表示の数と余分な更新の合計。
    pub displays: u64,
    pub extra_ticks: u64,
    /// 余分な更新に1表示で使った時間の最大（µs）。最初の走査の後から表示の終わりまでを測る。
    pub batch_max_us: u32,
    /// 早送りを始めた回数とやめた回数。
    pub episodes: u32,
    pub finished: u32,
    /// 最初に早送りを始めたときに溜まっていた記録の数。
    pub first_enter_backlog: Option<u32>,
    /// 早送りを始めてからやめるまでの実際の時間（ms）。順に最初の1回・最長・合計。
    pub first_ms: Option<u32>,
    pub max_ms: u32,
    pub total_ms: u64,
    /// 時間の上限で余分な更新を打ち切った回数。
    pub cutoffs: u32,
    /// 余分な更新の前の準備（`FfHost::drop_outputs`）に失敗した回数。その表示では余分に回すのをやめる。
    pub drop_fail: u32,
    pub active: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct FfState {
    active: bool,
    since_us: u64,
    /// 前に見た`stats.played`。直前の走査がマッチのフレームを使ったかどうかを調べる。
    seen_played: u64,
    /// この表示で余分に回した数。
    extra: u32,
    /// この表示で余分に回してよい数。表示の中で最初に聞かれたときに`Pace::extras`が決める。
    allow: u32,
    /// この表示で余分な更新を始めた時刻（µs）。
    t0_us: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    /// 早送りをしていないし、始めない。
    Idle,
    /// 追いついた。早送り中に溜まった記録が`FF_EXIT_FRAMES`以下になった。
    Leave,
    /// この表示で回してよい数まで回した。
    Max,
    /// この表示で使ってよい時間を使い切った。
    Cutoff,
    /// もう1回回す。
    Go,
}

/// もう1回余分に回すかどうかを決める。
/// - `active`: 早送り中かどうか
/// - `backlog`: 使っていない記録の数
/// - `extra`: この表示でもう回した数
/// - `allow`: この表示で回してよい数（`Pace::extras`。早送りを始めるかどうかもそこで決まる）
/// - `elapsed_us`: この表示の余分な更新に使った時間
pub(super) fn decide(
    active: bool,
    backlog: u32,
    extra: u32,
    allow: u32,
    elapsed_us: u64,
) -> Verdict {
    if active && backlog <= FF_EXIT_FRAMES {
        return Verdict::Leave;
    }
    if extra >= allow.min(FF_MAX_EXTRA) {
        return if active || extra > 0 {
            Verdict::Max
        } else {
            Verdict::Idle
        };
    }
    if elapsed_us >= FF_BUDGET_US {
        return Verdict::Cutoff;
    }
    Verdict::Go
}

impl WatchPlay {
    /// 早送りの最大の速さ（1秒あたりの更新の数）。iniの`ff_fps`を`Pace`が範囲に収めた値。
    pub fn ff_fps(&self) -> u32 {
        self.pace.fps()
    }

    /// 表示の始まりに呼ぶ。前の表示の間に使えるようになった記録の数を`Pace`へ渡す。
    pub fn ff_begin(&mut self) {
        self.ff.seen_played = self.stats.played;
        self.ff.extra = 0;
        self.ff.allow = 0;
        self.stats.ff.begun = self.stats.ff.begun.saturating_add(1);
        let written = self.feed.timed_written();
        let arrived = written.wrapping_sub(std::mem::replace(&mut self.seen_written, written));
        self.pace.on_display(arrived);
    }

    /// 走査を1回呼んだ後に呼ぶ。戻り値: もう1回余分に回してよいかどうか。trueなら回す数に数えたので呼び手は必ず回す。回せなかったら`ff_drop_failed`を呼ぶ。
    pub fn ff_more(&mut self, now_us: u64) -> bool {
        let advanced = self.stats.played != self.ff.seen_played;
        self.ff.seen_played = self.stats.played;
        if self.phase != Phase::Lockstep || !self.started {
            self.ff_leave(now_us);
            return false;
        }
        if !advanced {
            // 直前の走査がマッチのフレームを使わなかった。記録を待ったか、場面が切り替わった。
            return false;
        }
        self.refill();
        if !matches!(self.head(), Some(Record::Frame { .. })) {
            // 次の記録がマッチのフレームでない。溜まった記録がないか、`Seg` / `End`の境目。
            self.ff_leave(now_us);
            return false;
        }
        let backlog = self.available();
        if self.ff.extra == 0 {
            self.ff.t0_us = now_us;
            self.ff.allow = self.pace.extras(backlog, self.cfg.margin_frames);
            if self.ff.active && !self.pace.is_active() {
                // 追いついたので`Pace`が早送りをやめた。
                self.ff_leave(now_us);
                return false;
            }
        }
        let elapsed = now_us.saturating_sub(self.ff.t0_us);
        match decide(
            self.ff.active,
            backlog,
            self.ff.extra,
            self.ff.allow,
            elapsed,
        ) {
            Verdict::Idle | Verdict::Max => false,
            Verdict::Leave => {
                self.ff_leave(now_us);
                false
            }
            Verdict::Cutoff => {
                self.stats.ff.cutoffs = self.stats.ff.cutoffs.saturating_add(1);
                false
            }
            Verdict::Go => {
                if !self.ff.active {
                    self.ff.active = true;
                    self.ff.since_us = now_us;
                    self.stats.ff.episodes = self.stats.ff.episodes.saturating_add(1);
                    self.stats.ff.first_enter_backlog.get_or_insert(backlog);
                }
                self.ff.extra += 1;
                true
            }
        }
    }

    /// 早送りの余分な更新の中かどうか。`ff_more`がtrueを返してから表示の終わりまで。
    pub(super) fn ff_in_extra(&self) -> bool {
        self.ff.extra > 0
    }

    /// `ff_more`がtrueを返した後に準備（`FfHost::drop_outputs`）に失敗して回せなかったときに呼ぶ。数えた1回を取り消す。
    pub fn ff_drop_failed(&mut self) {
        self.ff.extra = self.ff.extra.saturating_sub(1);
        self.stats.ff.drop_fail = self.stats.ff.drop_fail.saturating_add(1);
    }

    pub fn ff_end(&mut self, now_us: u64) {
        if self.ff.extra > 0 {
            let s = &mut self.stats.ff;
            s.displays = s.displays.saturating_add(1);
            s.extra_ticks = s.extra_ticks.saturating_add(u64::from(self.ff.extra));
            let used = now_us
                .saturating_sub(self.ff.t0_us)
                .min(u64::from(u32::MAX)) as u32;
            s.batch_max_us = s.batch_max_us.max(used);
        }
        self.ff.extra = 0;
        self.stats.ff.active = self.ff.active;
    }

    fn ff_leave(&mut self, now_us: u64) {
        self.pace.leave();
        if !self.ff.active {
            return;
        }
        self.ff.active = false;
        let ms = (now_us.saturating_sub(self.ff.since_us) / 1_000).min(u64::from(u32::MAX)) as u32;
        let s = &mut self.stats.ff;
        s.finished = s.finished.saturating_add(1);
        s.first_ms.get_or_insert(ms);
        s.max_ms = s.max_ms.max(ms);
        s.total_ms = s.total_ms.saturating_add(u64::from(ms));
    }
}

/// 早送りが呼ぶゲームの操作。本物は`script_win::extra_scan::RealFfHost`、検査では偽のゲーム。
/// 走査の中の入力の地点も観戦者のセッション（`WatchPlay`）を借りる。走査をまたいで持ち続けないように使うたびに`with_wp`で借りて返す。
pub trait FfHost {
    /// 走査（更新1 tick）を1回呼ぶ。戻り値はdo_frameへ返す値。`extra`: 余分な更新かどうか（trueなら`_ticks.csv`と時刻の記録に入れない）
    fn scan(&mut self, extra: bool) -> i32;
    /// 観戦者のセッションを借りて`f(セッション, 今の時刻µs)`を呼ぶ。セッションがなければ`None`。そのときは早送りをやめる。
    fn with_wp<R>(&mut self, f: impl FnOnce(&mut WatchPlay, u64) -> R) -> Option<R>;
    /// 最初の走査の前に呼ぶ。文字の数をバックアップする。
    fn begin(&mut self);
    /// 余分な更新の前に呼ぶ。文字の数をバックアップの値へ戻す。戻さないと文字が重なって描かれる。SEには触らない（本物は`rollback_win::ff_drop_outputs`）。戻り値: 戻せたかどうか。
    fn drop_outputs(&mut self) -> bool;
    /// 次の場面の要求が立っているかどうか。立っていたら余分な更新をやめる。
    fn boundary(&mut self) -> bool;
}

/// 1回の表示の走査。do_frameの走査のcallの代わりに呼ばれる。
/// 普段は走査を1回呼ぶだけ。マッチのフレームが溜まっている間は余分に呼ぶ。戻り値は最後の走査の値。
pub fn run_display<H: FfHost>(h: &mut H) -> i32 {
    if h.with_wp(|wp, _| wp.ff_begin()).is_none() {
        return h.scan(false);
    }
    h.begin();
    let mut ret = h.scan(false);
    loop {
        if abort_of(ret).is_some() || h.boundary() {
            break;
        }
        if !h.with_wp(|wp, now| wp.ff_more(now)).unwrap_or(false) {
            break;
        }
        if !h.drop_outputs() {
            let _ = h.with_wp(|wp, _| wp.ff_drop_failed());
            break;
        }
        ret = h.scan(true);
    }
    let _ = h.with_wp(|wp, now| wp.ff_end(now));
    ret
}

/// リプレイの高速再生が呼ぶゲームの操作。本物は`script_win::extra_scan::RealReplayFf`、検査では偽のゲーム。観戦者のセッションは使わない。
pub trait ReplayFfHost {
    /// 走査（更新1 tick）を1回呼ぶ。戻り値はdo_frameへ返す値。`extra`: 余分な更新かどうか
    fn scan(&mut self, extra: bool) -> i32;
    /// 最初の走査の前に呼ぶ。文字の数をバックアップする。戻り値: できたかどうか。できなければその表示では余分に回さない。
    fn begin(&mut self) -> bool;
    /// 余分な更新の前に呼ぶ。文字の数をバックアップの値へ戻す。戻り値: 戻せたかどうか。
    fn drop_outputs(&mut self) -> bool;
    /// 次の場面の要求が立っているかどうか。
    fn boundary(&mut self) -> bool;
    /// 余分に回してよいかどうか。リプレイの再生中で対戦・観戦のセッションがなく、読み込み中でないこと。余分な更新のたびに聞く。
    fn playing(&mut self) -> bool;
    /// 今の時刻（µs）。
    fn now_us(&mut self) -> u64;
    /// 表示ごとの集計を足す。`ran`: 余分に回した数 / `cutoff`: 時間の上限で打ち切ったかどうか / `used_us`: 余分な更新に使った時間（µs）
    fn note(&mut self, ran: u32, cutoff: bool, used_us: u32);
}

/// リプレイの高速再生の1回の表示。普段の走査の後に最大`planned`回まで余分に回す。戻り値は最後の走査の値。
/// 走査が打ち切りの値を返したとき・場面の要求が立ったとき・再生中でなくなったときはそこでやめる。
pub fn run_replay_display<H: ReplayFfHost>(h: &mut H, planned: u32) -> i32 {
    let allow = planned.min(REPLAY_MAX_EXTRA);
    if allow == 0 || !h.playing() || !h.begin() {
        return h.scan(false);
    }
    let mut ret = h.scan(false);
    let t0 = h.now_us();
    let (mut ran, mut cutoff) = (0, false);
    while ran < allow {
        if abort_of(ret).is_some() || h.boundary() || !h.playing() {
            break;
        }
        if h.now_us().saturating_sub(t0) >= REPLAY_BUDGET_US {
            cutoff = true;
            break;
        }
        if !h.drop_outputs() {
            break;
        }
        ret = h.scan(true);
        ran += 1;
    }
    let used = h.now_us().saturating_sub(t0);
    h.note(ran, cutoff, u32::try_from(used).unwrap_or(u32::MAX));
    ret
}

#[cfg(test)]
mod tests {
    //! 早送りの判断（`decide`）と`run_display`が余分に回さない場合の検査。
    //! 記録が多く溜まったときの全体の動きは`netplay/watch_tests.rs`で見る。
    use std::sync::Arc;

    use super::*;
    use crate::spectate_watch::{WatchConfig, WatchSlot};
    use higanr_core::spectate_pace::{FF_FPS_DEFAULT, FF_FPS_MAX, FF_GRID_FPS};

    fn wp() -> WatchPlay {
        wp_with(FF_FPS_DEFAULT)
    }

    fn wp_with(ff_fps: u32) -> WatchPlay {
        WatchPlay::new(
            Arc::new(WatchSlot::new()),
            WatchConfig {
                wait_budget_us: 16_000,
                margin_frames: 3,
                require_net_selection: false,
                ff_fps,
            },
        )
    }

    #[test]
    fn the_verdict_follows_the_allowance_the_exit_threshold_and_two_caps() {
        // 早送りでなく、この表示の許しも0（入る閾値は`Pace`が見る）。
        assert_eq!(decide(false, 50, 0, 0, 0), Verdict::Idle);
        assert_eq!(decide(false, 50, 0, 3, 0), Verdict::Go);
        // 許した数まで回したらその表示はおしまい。早送り中で許しが0（端数を貯めている表示）も同じ。
        assert_eq!(decide(true, 50, 2, 3, 0), Verdict::Go);
        assert_eq!(decide(true, 50, 3, 3, 0), Verdict::Max);
        assert_eq!(decide(true, 50, 0, 0, 0), Verdict::Max);
        // 上限の数（許しが上限を越えても）。
        assert_eq!(decide(true, 50, FF_MAX_EXTRA - 1, 200, 0), Verdict::Go);
        assert_eq!(decide(true, 50, FF_MAX_EXTRA, 200, 0), Verdict::Max);
        // 戻る閾値が先。
        for b in 0..=FF_EXIT_FRAMES {
            assert_eq!(decide(true, b, 0, 5, 0), Verdict::Leave, "溜まり {b}");
        }
        assert_eq!(
            decide(true, FF_EXIT_FRAMES, FF_MAX_EXTRA, 200, 0),
            Verdict::Leave
        );
        assert_eq!(decide(true, FF_EXIT_FRAMES + 1, 0, 5, 0), Verdict::Go);
        // 時間の上限。
        assert_eq!(decide(true, 50, 1, 5, FF_BUDGET_US - 1), Verdict::Go);
        assert_eq!(decide(true, 50, 1, 5, FF_BUDGET_US), Verdict::Cutoff);
        const { assert!(FF_EXIT_FRAMES < FF_ENTER_FRAMES) };
    }

    struct Stub {
        wp: WatchPlay,
        has_box: bool,
        scans: Vec<bool>,
        ret: i32,
        boundary: bool,
        /// 走査のたびに「マッチのフレームを1つ使った」ことにする。
        bump: bool,
        begun: u32,
        drops: u32,
        now: u64,
        /// 走査1回ごとに進む時計（µs）。
        cost_us: u64,
        drop_ok: bool,
    }

    impl Stub {
        fn new() -> Stub {
            Stub {
                wp: wp(),
                has_box: true,
                scans: Vec::new(),
                ret: 2,
                boundary: false,
                bump: false,
                begun: 0,
                drops: 0,
                now: 0,
                cost_us: 0,
                drop_ok: true,
            }
        }

        fn in_match(backlog: u32) -> Stub {
            Stub::in_match_with(backlog, FF_FPS_DEFAULT)
        }

        fn in_match_with(backlog: u32, ff_fps: u32) -> Stub {
            let mut s = Stub::new();
            s.wp = wp_with(ff_fps);
            s.wp.set_phase_for_test(Phase::Lockstep);
            s.wp.started = true;
            s.wp.look[0] = Some((
                0,
                Record::Frame {
                    frame: 0,
                    p1: 0,
                    p2: 0,
                },
            ));
            s.wp.test_backlog = Some(backlog);
            s.bump = true;
            s
        }
    }

    impl FfHost for Stub {
        fn scan(&mut self, extra: bool) -> i32 {
            self.scans.push(extra);
            if self.bump {
                self.wp.stats.played += 1;
            }
            self.now += self.cost_us;
            self.ret
        }
        fn with_wp<R>(&mut self, f: impl FnOnce(&mut WatchPlay, u64) -> R) -> Option<R> {
            self.has_box.then(|| f(&mut self.wp, self.now))
        }
        fn begin(&mut self) {
            self.begun += 1;
        }
        fn drop_outputs(&mut self) -> bool {
            self.drops += 1;
            self.drop_ok
        }
        fn boundary(&mut self) -> bool {
            self.boundary
        }
    }

    #[test]
    fn a_display_without_a_backlog_runs_exactly_one_scan() {
        let mut s = Stub::new();
        s.has_box = false;
        assert_eq!(run_display(&mut s), 2);
        assert_eq!(s.scans, vec![false]);
        assert_eq!(s.begun, 0, "セッションが無いのに手続きを始めた");
        for phase in [
            Phase::Unconnected,
            Phase::Selecting,
            Phase::Holding,
            Phase::Loading,
            Phase::Ended,
        ] {
            let mut s = Stub::new();
            s.wp.set_phase_for_test(phase);
            assert_eq!(run_display(&mut s), 2);
            assert_eq!(s.scans, vec![false], "{phase:?}");
            assert_eq!((s.drops, s.begun), (0, 1));
            assert_eq!(s.wp.stats().ff.begun, 1, "{phase:?}");
            assert_eq!(s.wp.stats().ff.displays, 0, "{phase:?}");
        }
        let mut s = Stub::new();
        s.wp.set_phase_for_test(Phase::Lockstep);
        s.wp.started = true;
        s.wp.stats.played = 5;
        s.bump = true;
        assert_eq!(run_display(&mut s), 2);
        assert_eq!(s.scans, vec![false], "溜まりが無いのに余分に回した");
        assert_eq!(s.wp.stats().ff.displays, 0);
        // 打ち切りの値（0・1・負）・場面の要求が立っているときは`ff_more`にも聞かずに止める。
        // 1は描画だけのフレームか場面の切替のときの値。一時停止の間も1。
        for ret in [0, 1, -1] {
            let mut s = Stub::new();
            s.ret = ret;
            assert_eq!(run_display(&mut s), ret);
            assert_eq!(s.scans, vec![false]);
        }
        let mut s = Stub::new();
        s.boundary = true;
        assert_eq!(run_display(&mut s), 2);
        assert_eq!(s.scans, vec![false]);
        assert_eq!(s.wp.stats().ff.begun, 1);
    }

    #[test]
    fn a_large_backlog_runs_extra_scans_up_to_the_caps_and_stops_at_every_guard() {
        // 溜まりが多い: 1表示 = 最初の走査 ＋ 余分（`ff_fps` ÷ 60 − 1）回。余分の前に必ず`drop_outputs`を呼ぶ。
        for ff_fps in [FF_FPS_DEFAULT, 960, FF_FPS_MAX] {
            let extra = ff_fps / FF_GRID_FPS - 1;
            let mut s = Stub::in_match_with(200, ff_fps);
            assert_eq!(run_display(&mut s), 2);
            let mut want = vec![false];
            want.extend(std::iter::repeat_n(true, extra as usize));
            assert_eq!(s.scans, want, "ff_fps {ff_fps}");
            assert_eq!(s.drops, extra);
            let ff = s.wp.stats().ff;
            assert_eq!(
                (ff.begun, ff.displays, ff.extra_ticks, ff.episodes),
                (1, 1, u64::from(extra), 1)
            );
            assert_eq!((ff.first_enter_backlog, ff.active), (Some(200), true));
        }
        // ff_fpsが格子と同じ60なら余分に回さない（溜まりが多くても早送りに入らない）。
        let mut s = Stub::in_match_with(50, FF_GRID_FPS);
        assert_eq!(run_display(&mut s), 2);
        assert_eq!(s.scans, vec![false]);
        assert_eq!(s.wp.stats().ff.episodes, 0);
        for (name, mutate) in [
            (
                "直前の走査が試合のフレームを使わない",
                (|s: &mut Stub| s.bump = false) as fn(&mut Stub),
            ),
            ("先頭が Seg", |s: &mut Stub| {
                s.wp.look[0] = Some((0, Record::Seg { seg: 1 }));
            }),
            ("先頭が無い", |s: &mut Stub| s.wp.look[0] = None),
            (
                "走査が 1 を返す（描画だけのフレーム・場面の切替。一時停止の間も 1）",
                |s| s.ret = 1,
            ),
            ("走査が 0 を返す", |s| s.ret = 0),
            ("場面の要求が立っている", |s| s.boundary = true),
            ("試合の 1 フレーム目の前", |s| {
                s.wp.started = false
            }),
            ("試合の外", |s| {
                s.wp.set_phase_for_test(Phase::Selecting)
            }),
        ] {
            let mut s = Stub::in_match(50);
            mutate(&mut s);
            run_display(&mut s);
            assert_eq!(s.scans, vec![false], "{name}");
            assert_eq!(s.wp.stats().ff.extra_ticks, 0, "{name}");
        }
        // `drop_outputs`に失敗したらその余分は回さず数える（その表示の早送りはやめる）。
        let mut s = Stub::in_match(50);
        s.drop_ok = false;
        run_display(&mut s);
        let ff = s.wp.stats().ff;
        assert_eq!(s.scans, vec![false]);
        assert_eq!((ff.drop_fail, ff.extra_ticks, ff.displays), (1, 0, 0));
        // 時間の上限: 走査1回が5 msなら余分2回（10 ms）で上限の8 msを越えて打ち切る。
        let mut s = Stub::in_match(50);
        s.cost_us = 5_000;
        run_display(&mut s);
        let ff = s.wp.stats().ff;
        assert_eq!(s.scans, vec![false, true, true], "{ff:?}");
        assert_eq!((ff.cutoffs, ff.extra_ticks), (1, 2));
        assert_eq!(ff.batch_max_us, 10_000);
    }

    #[test]
    fn the_enter_and_exit_thresholds_work_across_displays() {
        let mut s = Stub::in_match(FF_ENTER_FRAMES + 1);
        s.now = 1_000_000;
        run_display(&mut s);
        assert_eq!(s.wp.stats().ff.episodes, 1);
        assert!(s.wp.stats().ff.active);
        s.now = 1_100_000;
        s.scans.clear();
        s.wp.test_backlog = Some(FF_ENTER_FRAMES - 1);
        run_display(&mut s);
        assert!(s.scans.len() > 1, "早送り中なのに入る閾値以下で止めた");
        assert_eq!(s.wp.stats().ff.episodes, 1, "入り直した");
        s.now = 1_250_000;
        s.scans.clear();
        s.wp.test_backlog = Some(FF_EXIT_FRAMES);
        run_display(&mut s);
        let ff = s.wp.stats().ff;
        assert_eq!(s.scans, vec![false]);
        assert!(!ff.active);
        assert_eq!((ff.finished, ff.first_ms, ff.max_ms), (1, Some(250), 250));
        assert_eq!(ff.total_ms, 250);
        // 戻った後: 入る閾値以下では入り直さない。越えたら入り直す（2回目は最初の1回の値を変えない）。
        s.now = 2_000_000;
        s.scans.clear();
        s.wp.test_backlog = Some(FF_ENTER_FRAMES);
        run_display(&mut s);
        assert_eq!(s.scans, vec![false]);
        assert_eq!(s.wp.stats().ff.episodes, 1);
        s.now = 2_100_000;
        s.wp.test_backlog = Some(FF_ENTER_FRAMES + 1);
        run_display(&mut s);
        assert_eq!(s.wp.stats().ff.episodes, 2);
        // マッチの外へ出たら戻る（2回目400 ms）。最初の1回は250 msのまま。
        s.now = 2_500_000;
        s.wp.set_phase_for_test(Phase::Selecting);
        run_display(&mut s);
        let ff = s.wp.stats().ff;
        assert!(!ff.active);
        assert_eq!(
            (ff.finished, ff.first_ms, ff.max_ms, ff.total_ms),
            (2, Some(250), 400, 650)
        );
    }
}

#[cfg(test)]
mod replay_tests {
    //! リプレイの高速再生の1表示（`run_replay_display`）の検査。偽のゲームで回す数・止める条件・時間の上限を見る。
    use super::*;

    struct Stub {
        scans: Vec<bool>,
        ret: i32,
        begin_ok: bool,
        drop_ok: bool,
        boundary: bool,
        /// 何回目の`playing`の問いから偽にするか（`None`なら常に真）。
        stop_playing_at: Option<u32>,
        playing_calls: u32,
        now: u64,
        cost_us: u64,
        begins: u32,
        drops: u32,
        noted: Vec<(u32, bool)>,
        used: Vec<u32>,
    }

    impl Stub {
        fn new() -> Stub {
            Stub {
                scans: Vec::new(),
                ret: 2,
                begin_ok: true,
                drop_ok: true,
                boundary: false,
                stop_playing_at: None,
                playing_calls: 0,
                now: 0,
                cost_us: 0,
                begins: 0,
                drops: 0,
                noted: Vec::new(),
                used: Vec::new(),
            }
        }
    }

    impl ReplayFfHost for Stub {
        fn scan(&mut self, extra: bool) -> i32 {
            self.scans.push(extra);
            self.now += self.cost_us;
            self.ret
        }
        fn begin(&mut self) -> bool {
            self.begins += 1;
            self.begin_ok
        }
        fn drop_outputs(&mut self) -> bool {
            self.drops += 1;
            self.drop_ok
        }
        fn boundary(&mut self) -> bool {
            self.boundary
        }
        fn playing(&mut self) -> bool {
            self.playing_calls += 1;
            self.stop_playing_at.is_none_or(|n| self.playing_calls < n)
        }
        fn now_us(&mut self) -> u64 {
            self.now
        }
        fn note(&mut self, ran: u32, cutoff: bool, used_us: u32) {
            self.noted.push((ran, cutoff));
            self.used.push(used_us);
        }
    }

    #[test]
    fn a_display_runs_the_planned_extra_updates_after_the_first_scan() {
        let mut s = Stub::new();
        assert_eq!(run_replay_display(&mut s, 3), 2);
        assert_eq!(s.scans, vec![false, true, true, true]);
        assert_eq!((s.begins, s.drops), (1, 3));
        assert_eq!(s.noted, vec![(3, false)]);
    }

    #[test]
    fn nothing_extra_runs_when_not_planned_or_not_in_a_replay() {
        // 予定が0なら状態も読まずに1回だけ。
        let mut s = Stub::new();
        run_replay_display(&mut s, 0);
        assert_eq!(
            (s.scans.clone(), s.begins, s.playing_calls),
            (vec![false], 0, 0)
        );
        assert!(s.noted.is_empty());
        // 再生中でない（対戦のセッションが立っている・読み込み中・再生を出た）なら走査は1回だけ。文字の数にも触らない。
        let mut s = Stub::new();
        s.stop_playing_at = Some(1);
        run_replay_display(&mut s, 3);
        assert_eq!((s.scans.clone(), s.begins, s.drops), (vec![false], 0, 0));
        // 文字の数をバックアップできない。
        let mut s = Stub::new();
        s.begin_ok = false;
        run_replay_display(&mut s, 3);
        assert_eq!((s.scans.clone(), s.drops), (vec![false], 0));
    }

    #[test]
    fn extra_updates_stop_at_every_guard() {
        // 打ち切りの値（0・1・負）と場面の要求は観戦者の早送りと同じ。
        for ret in [0, 1, -1] {
            let mut s = Stub::new();
            s.ret = ret;
            assert_eq!(run_replay_display(&mut s, 3), ret);
            assert_eq!(s.scans, vec![false], "ret {ret}");
            assert_eq!(s.noted, vec![(0, false)]);
        }
        let mut s = Stub::new();
        s.boundary = true;
        run_replay_display(&mut s, 3);
        assert_eq!(s.scans, vec![false]);
        // 途中で再生中でなくなったらそこで止める（最初の問いと1回目の余分の前の問いは真、2回目の余分の前から偽）。
        let mut s = Stub::new();
        s.stop_playing_at = Some(3);
        run_replay_display(&mut s, 5);
        assert_eq!(s.scans, vec![false, true]);
        assert_eq!(s.noted, vec![(1, false)]);
        // 文字の数を戻せなければ余分を回さない。
        let mut s = Stub::new();
        s.drop_ok = false;
        run_replay_display(&mut s, 3);
        assert_eq!(s.scans, vec![false]);
    }

    #[test]
    fn the_count_and_the_time_of_one_display_are_capped() {
        // 予定が多くてもリプレイ用の上限（99）まで。
        let mut s = Stub::new();
        run_replay_display(&mut s, 1_000);
        assert_eq!(s.scans.len() as u32, 1 + REPLAY_MAX_EXTRA);
        assert_eq!(REPLAY_MAX_EXTRA, FF_MAX_EXTRA);
        assert_eq!(s.noted, vec![(REPLAY_MAX_EXTRA, false)]);
        // 走査1回が5 msなら最初の走査の後から数えて12 msに届く前の3回で止まる（観戦者の早送りの8 msなら2回）。
        let mut s = Stub::new();
        s.cost_us = 5_000;
        run_replay_display(&mut s, 10);
        assert_eq!(s.scans, vec![false, true, true, true]);
        assert_eq!(s.noted, vec![(3, true)]);
        assert_eq!(s.used, vec![15_000]);
        assert!(s.used[0] >= REPLAY_BUDGET_US as u32);
        assert_eq!((FF_BUDGET_US, REPLAY_BUDGET_US), (8_000, 12_000));
    }

    #[test]
    fn the_time_used_by_the_extra_updates_is_reported() {
        // 走査1回300 µsで3回なら900 µs（最初の走査の分は含まない）。
        let mut s = Stub::new();
        s.cost_us = 300;
        run_replay_display(&mut s, 3);
        assert_eq!(
            (s.noted.clone(), s.used.clone()),
            (vec![(3, false)], vec![900])
        );
        // 余分を回さない表示も時間は0で積む（最初の走査だけ）。
        let mut s = Stub::new();
        s.cost_us = 300;
        s.ret = 0;
        run_replay_display(&mut s, 3);
        assert_eq!(
            (s.noted.clone(), s.used.clone()),
            (vec![(0, false)], vec![0])
        );
    }
}
