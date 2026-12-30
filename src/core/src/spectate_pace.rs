//! 観戦者の早送りの速さを表示1回ごとに決める。DLLの観戦者とcoreの模型（`tests/spectate_model.rs`）が使う。確保しない。
//!
//! 遅れて入った観戦者にはホストの記録が往復の時間ごとにまとまって届く。
//! たまった分だけを見て速さを決めると往復の長い回線では「最大の速さで使い切って止まる」を往復のたびに繰り返す。
//! そこで届く平均の速さに合わせて途切れずに進める:
//! - 取っておく数（`reserve`）: 余裕 ＋ 届く平均の速さ × 最近`PACE_WINDOW`表示で何も届かなかった最長の長さ
//! - 速さ: 届く平均の速さ ＋（たまった数 − 取っておく数）÷ `PACE_GAIN`。取っておく数より少ないときはさらに`PACE_SHORT_DAMP`で割る
//! - 最大の速さにするとき: たまった数が取っておく数を`FULL_SPEED_EXCESS`より多く越えたとき。まとまって届いていなければ少しでも越えたとき
//!
//! 使う記録がなくなって止まったら、たまるまで待ってから再開する（`REFILL_HOLD_DISPLAYS`まで）。1つ届くたびに使うとまたすぐ止まる。

/// 使っていない記録がこの数を越えたら早送りを始める。
/// 普段は余裕（3）前後。ホストの送信が1フレーム強ぶれても5を越えない。100 ms以上遅れたときだけ越える。
pub const FF_ENTER_FRAMES: u32 = 6;
/// 使っていない記録がこの数以下になったら早送りをやめる。
/// 余裕と同じ数なので、普段の速さに戻った後も記録を待たずに続けられる。
pub const FF_EXIT_FRAMES: u32 = 3;
/// 1表示で余分に進める更新の数の上限。最大の`FF_FPS_MAX`（1表示に100更新）から普段の1更新を引いた数。
/// 実際の上限はiniの`ff_fps`で決まる（`Pace::with_fps`）。遅いPCではDLLの時間の上限（`FF_BUDGET_US`）が先に効き、そのPCで進められる速さまで落ちる。
pub const FF_MAX_EXTRA: u32 = 99;
/// リプレイの高速再生で1表示に足す更新の数の上限。iniの`replay_skip_fps`の上限6000（1表示に100更新）から普段の1更新を引いた数。
pub const REPLAY_MAX_EXTRA: u32 = 99;
/// 1秒の表示の数。fpsを1表示あたりの更新の数に直すのに使う。
pub const FF_GRID_FPS: u32 = 60;
/// 観戦者の早送りの速さ（1秒あたりの更新の数。iniの`[spectate] ff_fps`）の範囲と既定。
/// 下限は2倍速、上限は`replay_skip_fps`と同じ。
pub const FF_FPS_MIN: u32 = 120;
pub const FF_FPS_MAX: u32 = 6_000;
pub const FF_FPS_DEFAULT: u32 = 480;
/// JOINに載せる早送りの速さ（1表示あたりの更新の数）の範囲と既定。
/// ホストの追いつきの送信の上限（`spectate_rate::watcher_cap_bps`）はこの値で決まる。上限の16は`ff_fps`の960に当たる。
pub const FF_UPDATES_MIN: u32 = 1;
pub const FF_UPDATES_MAX: u32 = 16;
pub const FF_UPDATES_DEFAULT: u32 = 8;

/// `ff_fps`をJOINに載せる1表示あたりの更新の数に直す。端数は切り上げて範囲に収める。
pub const fn join_updates(fps: u32) -> u8 {
    let n = fps.div_ceil(FF_GRID_FPS);
    let n = if n < FF_UPDATES_MIN {
        FF_UPDATES_MIN
    } else if n > FF_UPDATES_MAX {
        FF_UPDATES_MAX
    } else {
        n
    };
    n as u8
}
/// 届く速さと何も届かない長さを見る表示の数（60 Hzで約1.07秒）。往復1秒までの回線なら往復ごとのまとまりが1つは入る。
pub const PACE_WINDOW: usize = 64;
/// 取っておく数を越えた分を何表示で減らすか（約0.13秒）。
/// 小さいと速さが表示ごとに揺れる。大きいとたまった分がなかなか減らない。coreの模型で最も止まらなかった値。
pub const PACE_GAIN: u32 = 8;
/// たまった数が取っておく数より少ないときに速さを落とす幅を何分の1にするか。
/// 届く速さが最大の速さに近い短い往復で、まとまりの間の谷のたびに速さが落ちるのを防ぐ。
pub const PACE_SHORT_DAMP: u32 = 4;
/// 止まった後にたまるのを待つ表示の数の上限（1秒）。往復600 msの回線でもまとまりが1つ届く。
pub const REFILL_HOLD_DISPLAYS: u32 = 60;

/// たまった数が取っておく数をこれより多く越えたら、まとまりの揺れではなく本当に遅れているとみなして最大の速さで減らす。
/// ホストが1回にまとめて送る記録の数に合わせた。送信ウィンドウの`spectate::SEND_WINDOW`とは別の値。
const FULL_SPEED_EXCESS: u32 = 64;

/// 速さと端数の単位。1,000 = 1表示に1更新（普段の速さ）。
const MILLI: u32 = 1_000;
/// 届く平均の速さがこれ以下（1表示に1.5記録）なら追いついていて1表示に1つずつ届いているとみなす。
const LIVE_RATE_MILLI: u32 = 1_500;
/// 続けて届いた何表示分を1つのまとまりとみなすか。
/// 往復の長い回線ではホストは観戦者のACKが1通返るたびに次を送る。そのため1つのまとまりが数表示に分かれて届く（模型の往復600 msでは16・16・32記録が3表示に分かれた）。
const BURST_SPAN: usize = 4;

#[derive(Debug, Clone, Copy)]
pub struct Pace {
    /// 表示ごとに使えるようになった記録の数（リングバッファ）。
    arrived: [u16; PACE_WINDOW],
    pos: usize,
    sum: u32,
    /// 最初の記録が届いてからの表示の数（`PACE_WINDOW`まで）。平均の分母。届く前の表示も数えると、入った直後の平均が下がる。
    seen: u32,
    /// 次の表示へ持ち越す更新の端数（`MILLI`単位）。
    credit: u32,
    active: bool,
    /// 止まった後に待った表示の数。待っていなければ`None`。
    refill: Option<u32>,
    /// 早送りの最大の速さ（1秒あたりの更新の数）。`FF_GRID_FPS`なら早送りしない。
    fps: u32,
    /// 1表示で余分に進める更新の数の上限。`fps`から決まる。0なら早送りしない。
    max_extra: u32,
}

impl Default for Pace {
    fn default() -> Self {
        Self::new()
    }
}

impl Pace {
    pub const fn new() -> Self {
        Self::with_fps(FF_FPS_DEFAULT)
    }

    /// 早送りの最大の速さ`fps`を決めて作る。`fps`は1秒あたりの更新の数で`FF_GRID_FPS`〜`FF_FPS_MAX`に収める。
    /// 端数は次の表示へ持ち越すので60で割り切れない`fps`でも平均はその速さになる。
    pub const fn with_fps(fps: u32) -> Self {
        let fps = if fps < FF_GRID_FPS {
            FF_GRID_FPS
        } else if fps > FF_FPS_MAX {
            FF_FPS_MAX
        } else {
            fps
        };
        Self {
            arrived: [0; PACE_WINDOW],
            pos: 0,
            sum: 0,
            seen: 0,
            credit: 0,
            active: false,
            refill: None,
            fps,
            max_extra: Self::top_milli_of(fps).div_ceil(MILLI) - 1,
        }
    }

    /// 早送りの最大の速さ（1秒あたりの更新の数）。
    pub const fn fps(&self) -> u32 {
        self.fps
    }

    /// `fps`を1表示あたりの更新の数に直した値（`MILLI`単位）。
    const fn top_milli_of(fps: u32) -> u32 {
        fps * MILLI / FF_GRID_FPS
    }

    /// 表示の始まりに呼ぶ。`arrived`は前の表示の間に使えるようになった記録の数（`Assembler`の連続の終わりが進んだ数）。
    pub fn on_display(&mut self, arrived: u32) {
        let a = arrived.min(u32::from(u16::MAX)) as u16;
        if self.seen > 0 || a > 0 {
            self.seen = (self.seen + 1).min(PACE_WINDOW as u32);
        }
        if let Some(slot) = self.arrived.get_mut(self.pos) {
            self.sum = self.sum - u32::from(*slot) + u32::from(a);
            *slot = a;
        }
        self.pos = (self.pos + 1) % PACE_WINDOW;
    }

    /// 届く平均の速さ（1表示あたりの記録の数。`MILLI`単位）。
    fn rate(&self) -> u32 {
        self.sum.saturating_mul(MILLI) / self.seen.max(1)
    }

    /// 使わずに取っておく記録の数。`margin`（余裕）＋ 届く平均の速さ × 何も届かなかった最長の長さ。
    /// まとまって届く間は次のまとまりが来るまで平均の速さで進んでもなくならない数になる。1表示に1つずつ届く間は余裕だけになる。
    /// 上限は1つのまとまりの大きさ（続く`BURST_SPAN`表示に届いた数の最大）。長く止まった後にまとまりが1回だけ届いたときに、それより多く待たないため。
    pub fn reserve(&self, margin: u32) -> u32 {
        let (mut run, mut gap) = (0u32, 0u32);
        let (mut span, mut burst) = (0u32, 0u32);
        let n = (self.seen as usize).min(PACE_WINDOW);
        for age in 0..n {
            let at = |age: usize| {
                let i = (self.pos + PACE_WINDOW - 1 - age) % PACE_WINDOW;
                self.arrived.get(i).copied().map_or(0, u32::from)
            };
            let a = at(age);
            if a == 0 {
                run += 1;
                gap = gap.max(run);
            } else {
                run = 0;
            }
            span += a;
            if age >= BURST_SPAN {
                span -= at(age - BURST_SPAN);
            }
            burst = burst.max(span);
        }
        let need = self.rate().saturating_mul(gap) / MILLI;
        margin.saturating_add(need.min(burst))
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// 早送りをやめる。
    pub fn leave(&mut self) {
        self.active = false;
        self.credit = 0;
    }

    /// この表示で余分に進める更新の数。`backlog`はこの表示の普段の1更新に使った後に残っている記録の数。
    /// 早送りは`backlog`が`FF_ENTER_FRAMES`を越えたら始め、`FF_EXIT_FRAMES`以下になったらやめる。`FF_EXIT_FRAMES`より少なくはしない。
    pub fn extras(&mut self, backlog: u32, margin: u32) -> u32 {
        if self.max_extra == 0 {
            self.leave();
            return 0;
        }
        if self.active {
            if backlog <= FF_EXIT_FRAMES {
                self.leave();
                return 0;
            }
        } else if backlog > FF_ENTER_FRAMES {
            self.active = true;
        } else {
            return 0;
        }
        let rate = self.rate();
        let excess = i64::from(backlog) - i64::from(self.reserve(margin));
        let gain = if excess < 0 {
            PACE_GAIN * PACE_SHORT_DAMP
        } else {
            PACE_GAIN
        };
        let top = i64::from(Self::top_milli_of(self.fps));
        // 最大の速さにする2つの場合。どちらも越えた分が遅れになっている。
        // 1. 取っておく数を`FULL_SPEED_EXCESS`より多く越えた。まとまりの揺れだけではこれほど越えない
        // 2. まとまって届いていない（`live`）のに越えている。追いつく直前とホストが止まった後に起きる
        let live = rate <= LIVE_RATE_MILLI;
        let speed = if excess > i64::from(FULL_SPEED_EXCESS) || (live && excess > 0) {
            top
        } else {
            i64::from(rate) + excess * i64::from(MILLI) / i64::from(gain)
        };
        let speed = speed.clamp(i64::from(MILLI), top) as u32;
        self.credit = self.credit.saturating_add(speed - MILLI);
        let n = (self.credit / MILLI)
            .min(self.max_extra)
            .min(backlog - FF_EXIT_FRAMES);
        self.credit -= n * MILLI;
        // 上限で進めなかった分は捨てる。残すと後でまとめて進めてしまう。
        self.credit = self.credit.min(MILLI - 1);
        n
    }

    /// マッチの途中で使う記録がなくなったときに呼ぶ。早送りをやめ、たまるまで待つ。
    pub fn on_stall(&mut self) {
        self.leave();
        self.refill.get_or_insert(0);
    }

    /// この表示で記録を使ってよいかどうか。止まった後はたまるまで（最大`REFILL_HOLD_DISPLAYS`表示）falseを返す。その間は描画だけのフレームになる。
    /// 待つ数: まとまって届いている間は`reserve(margin)`、1表示に1つずつ届いている間は`margin`だけ。
    /// 後者で`reserve`を使うと、ホストの一時停止や届かなかったパケットを待って止まった時間の分までさらに待つことになる。
    pub fn may_play(&mut self, backlog: u32, margin: u32) -> bool {
        let Some(n) = self.refill else {
            return true;
        };
        let target = if self.rate() > LIVE_RATE_MILLI {
            self.reserve(margin)
        } else {
            margin
        };
        if backlog < target && n < REFILL_HOLD_DISPLAYS {
            self.refill = Some(n + 1);
            return false;
        }
        self.refill = None;
        true
    }

    /// 新しいマッチの始まりに呼ぶ。前のマッチの早送りと止まった後の待ちを持ち越さない。
    pub fn reset_seg(&mut self) {
        self.leave();
        self.refill = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fed(per_display: &[u32]) -> Pace {
        let mut p = Pace::new();
        for &a in per_display {
            p.on_display(a);
        }
        p
    }

    #[test]
    fn the_reserve_covers_the_longest_silence_at_the_mean_rate() {
        // 19表示ごとに64記録が届く。最後の64表示には3回届くので平均は3記録。
        // 何も届かない最長は18表示。取っておく数 = 余裕3 ＋ 3 × 18 = 57。
        let mut p = Pace::new();
        for d in 0..(19 * 8) {
            p.on_display(if d % 19 == 0 { 64 } else { 0 });
        }
        assert_eq!(p.rate(), 3 * MILLI);
        assert_eq!(p.reserve(3), 57);
        // 普段の観戦（1表示に1つ）では何も届かない表示がないので余裕だけになる。
        assert_eq!(fed(&[1; PACE_WINDOW]).reserve(3), 3);
        // まとまって届くのが終わって1表示に1つになっても、まとまりの間の空きが見る範囲（64表示）を出るまでは多く取っておく。
        // 見る範囲にはまとまり1回の64記録・1つずつの40表示・最長15表示の空きがある。
        let mut p = Pace::new();
        for d in 0..64 {
            p.on_display(if d % 16 == 0 { 64 } else { 0 });
        }
        for _ in 0..40 {
            p.on_display(1);
        }
        assert_eq!(p.reserve(3), 3 + (64 + 40) * 15 / 64);
        for _ in 0..24 {
            p.on_display(1);
        }
        assert_eq!(p.reserve(3), 3, "空きが窓を出たら余裕だけ");
        // 40表示止まった後に30記録がまとまって届いた。平均 × 空きは33になるが、まとまりの大きさの30までしか取っておかない。
        let mut p = fed(&[1; PACE_WINDOW]);
        for _ in 0..40 {
            p.on_display(0);
        }
        p.on_display(30);
        assert_eq!(p.reserve(3), 3 + 30);
        // 最初に届く前の表示は数えない。
        let mut p = Pace::new();
        for _ in 0..30 {
            p.on_display(0);
        }
        p.on_display(64);
        assert_eq!(p.rate(), 64 * MILLI);
    }

    #[test]
    fn a_small_backlog_does_not_enter_and_the_exit_threshold_holds() {
        let mut p = Pace::new();
        assert_eq!(p.extras(FF_ENTER_FRAMES, 3), 0);
        assert!(!p.is_active());
        // 早送りを始めても`FF_EXIT_FRAMES`より少なくはしない。
        let mut p = fed(&[1; PACE_WINDOW]);
        let n = p.extras(FF_ENTER_FRAMES + 1, 3);
        assert!(p.is_active());
        assert!(n <= FF_ENTER_FRAMES + 1 - FF_EXIT_FRAMES);
        assert_eq!(p.extras(FF_EXIT_FRAMES, 3), 0);
        assert!(!p.is_active());
    }

    #[test]
    fn bursts_of_a_long_round_trip_are_played_at_their_mean_speed_without_running_dry() {
        // 往復300 msの回線での追いつき。19表示ごとに64記録が届く（平均3.4倍）。
        let mut p = Pace::new();
        let mut backlog = 0u32;
        let (mut stalls, mut extras_max, mut played) = (0, 0, 0u64);
        for d in 0..1_900u32 {
            let arrived = if d % 19 == 0 { 64 } else { 0 };
            backlog += arrived;
            p.on_display(arrived);
            if !p.may_play(backlog, 3) {
                continue;
            }
            if backlog == 0 {
                stalls += 1;
                p.on_stall();
                continue;
            }
            backlog -= 1;
            let n = p.extras(backlog, 3);
            backlog -= n;
            // 平均が落ち着くまでの400表示は見ない。
            if d >= 400 {
                played += 1 + u64::from(n);
                extras_max = extras_max.max(n);
                assert!(backlog > 0, "表示 {d} で溜まりが尽きた");
            }
        }
        assert!(stalls <= 2, "止まった回数 {stalls}");
        assert!(extras_max <= 8, "1 表示の余分の最大 {extras_max}");
        let mean = played as f64 / 1_500.0;
        assert!((3.0..3.8).contains(&mean), "平均の速さ {mean:.2}");
    }

    #[test]
    fn a_fast_line_runs_at_the_cap_set_by_ff_fps_and_no_faster() {
        for fps in [120, FF_FPS_DEFAULT, 960, FF_FPS_MAX] {
            let mut p = Pace::with_fps(fps);
            for _ in 0..PACE_WINDOW {
                p.on_display(64);
            }
            let cap = fps / FF_GRID_FPS - 1;
            assert_eq!(p.extras(1_000, 3), cap, "fps={fps}");
            assert_eq!(p.extras(1_000, 3), cap, "上限の端数を貯めない: {fps}");
        }
        let mut p = fed(&[64; PACE_WINDOW]);
        assert_eq!(p.extras(1_000, 3), FF_FPS_DEFAULT / FF_GRID_FPS - 1);
        assert_eq!(Pace::with_fps(0).max_extra, 0, "範囲の下は余分なし");
        let top = Pace::with_fps(u32::MAX);
        assert_eq!((top.fps(), top.max_extra), (FF_FPS_MAX, FF_MAX_EXTRA));
    }

    #[test]
    fn a_fraction_of_the_cap_is_carried_to_the_next_display() {
        // 500 fpsは1表示に8.33更新。60表示の余分は 500 − 60 = 440（端数の切り捨てで1少ないことがある）。
        let mut p = Pace::with_fps(500);
        for _ in 0..PACE_WINDOW {
            p.on_display(64);
        }
        let ns: Vec<u32> = (0..60).map(|_| p.extras(10_000, 3)).collect();
        let total = ns.iter().sum::<u32>();
        assert!((439..=440).contains(&total), "{ns:?}");
        assert_eq!((ns.iter().min(), ns.iter().max()), (Some(&7), Some(&8)));
        // たまった数が少なければ`FF_EXIT_FRAMES`までしか進めない。
        let mut p = Pace::with_fps(500);
        for _ in 0..PACE_WINDOW {
            p.on_display(64);
        }
        assert_eq!(
            p.extras(FF_ENTER_FRAMES + 1, 3),
            FF_ENTER_FRAMES + 1 - FF_EXIT_FRAMES
        );
    }

    #[test]
    fn ff_fps_at_the_grid_never_enters_fast_forward() {
        let mut p = Pace::with_fps(FF_GRID_FPS);
        assert_eq!(p.extras(10_000, 3), 0);
        assert!(!p.is_active());
    }

    #[test]
    fn the_join_carries_the_updates_per_display_rounded_up_and_capped() {
        let got = [1, 60, 61, 120, 121, 480, 960, 961, FF_FPS_MAX].map(join_updates);
        assert_eq!(got, [1, 1, 2, 2, 3, 8, 16, 16, 16]);
        assert_eq!(u32::from(join_updates(FF_FPS_DEFAULT)), FF_UPDATES_DEFAULT);
    }

    #[test]
    fn after_a_stall_it_waits_for_the_reserve_or_the_hold_limit() {
        let mut p = fed(&[1; PACE_WINDOW]);
        assert!(p.may_play(0, 3), "止まる前は待たない");
        p.on_stall();
        assert!(!p.may_play(2, 3));
        assert!(p.may_play(3, 3), "余裕まで戻った");
        assert!(p.refill.is_none());
        p.on_stall();
        for _ in 0..REFILL_HOLD_DISPLAYS {
            assert!(!p.may_play(1, 3));
        }
        assert!(p.may_play(1, 3), "待ちの上限で使い始める");
    }

    #[test]
    fn after_a_stall_a_catching_up_spectator_refills_the_reserve_and_a_live_one_only_the_margin() {
        // まとまって届いている間は取っておく数（57）まで待つ。
        let mut p = Pace::new();
        for d in 0..(19 * 8) {
            p.on_display(if d % 19 == 0 { 64 } else { 0 });
        }
        p.on_stall();
        assert!(!p.may_play(56, 3));
        assert!(p.may_play(57, 3));
        // 1表示に1つずつ届いていてホストが40表示止まったときは余裕だけ待つ。
        let mut p = fed(&[1; PACE_WINDOW]);
        for _ in 0..40 {
            p.on_display(0);
        }
        p.on_display(1);
        p.on_stall();
        assert!(p.reserve(3) > 3, "止まった長さは取っておく数には入る");
        assert!(!p.may_play(2, 3));
        assert!(p.may_play(3, 3));
    }
}
