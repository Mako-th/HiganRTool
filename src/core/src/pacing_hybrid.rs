//! フレームの待ち方`b-hybrid`の判断。寝るか譲るかと寝る長さを決める。`auto`の既定の待ち方（`[pacing] wait = passive`）。
//! 期限（次のフレームを始める時刻）の手前までタイマーで寝て最後の短い間は寝ずに待つ。
//! 寝ない`b-spin`は論理コア1つを使い続ける。期限の近くまで寝る`b`は入力から画面の差し替えまでが長くなるフレームがあった（実測。原因は推定）。
//! 期限の手前で起きておけば`b-spin`と同じ速さに戻る見込み（実機では測っていない）。
//!
//! 残りの時間による動き（r = 期限までの残り、spin = `hybrid_spin_us`）:
//! - r > spin + 余裕: 待機タイマーで寝る。長さは r − spin − 余裕（上限`hybrid_chunk_us`）
//! - r ≤ spin + 余裕: `Sleep(0)`でほかのスレッドへ譲る
//! - r ≤ spin: 時計（QPC）を読み続けて期限ちょうどに始める（`Pace::decide`の`Head::Spin`）
//!
//! 余裕（`Doze::margin`）はタイマーの寝過ごし（実際に寝た長さ − 頼んだ長さ）に備えて早めに起きる時間:
//! - 値は「寝過ごしの山 + `hybrid_guard_us`」。`hybrid_margin_us`を下限、`hybrid_margin_max_us`を上限にする
//! - 山は寝るたびに少し減る。もっと大きい寝過ごしがあればその値になる
//!
//! 寝過ごしが「余裕 + spin」以下なら期限に間に合う。超えたフレームは始まりが遅れる（`late`）。
//! 遅れが続いてもほかの待ち方へは切り替えない（iniの`wait`で指定した待ち方を保つ）。
#![forbid(unsafe_code)]

use crate::num_text::int_in;
use crate::pacing::{ticks_to_us_floor, us_to_ticks_ceil};

/// `hybrid_margin_us`（余裕の下限）の既定（µs）。`b`で測った寝過ごしの最大（約1.9 ms）を超える値にした。
pub const DEFAULT_MARGIN_US: u32 = 2_000;
/// `hybrid_margin_max_us`（余裕の上限）の既定（µs）。60 fpsの1フレームの約半分。これより大きいと寝る時間がほとんど残らない。
pub const MAX_MARGIN_US: u32 = 8_000;
/// iniで指定できる余裕の下限と上限の最大値（µs）。60 fpsの1フレームに近い。これ以上は寝る時間が残らない。
pub const MARGIN_LIMIT_US: u32 = 16_000;
/// 寝過ごしの山に足す上乗せの既定（µs）。
pub const GUARD_US: u32 = 250;
/// 寝過ごしの山の減り方の既定。寝るたびに`山 >> 10`（1/1024）だけ減らす。
/// 1フレームに10回前後寝るなら約1秒強で半分になる。1回だけの大きな寝過ごしは数秒で影響がなくなる（どちらも推定）。
/// 数秒ごとに引っかかるPCでは余裕が上限の近くに残り、処理の重さは下がりきらない。
pub const PEAK_DECAY_SHIFT: u32 = 10;
/// 1回に寝る長さの上限の既定（µs）。長く寝るとその間ウィンドウのメッセージを処理できない。
pub const CHUNK_US: u32 = 1_000;
/// 期限の直前に時計を読み続ける長さの既定（µs）。`b`と`b-spin`の`pacing::SPIN_US`と同じ。
pub const SPIN_US: u32 = 1_000;

/// b-hybridの数値（iniの`[pacing]`の`hybrid_*`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HybridParams {
    pub margin_us: u32,
    pub margin_max_us: u32,
    pub guard_us: u32,
    pub decay_shift: u32,
    pub chunk_us: u32,
    pub spin_us: u32,
}

impl HybridParams {
    pub const DEFAULT: HybridParams = HybridParams {
        margin_us: DEFAULT_MARGIN_US,
        margin_max_us: MAX_MARGIN_US,
        guard_us: GUARD_US,
        decay_shift: PEAK_DECAY_SHIFT,
        chunk_us: CHUNK_US,
        spin_us: SPIN_US,
    };

    /// iniのキーに値を設定する。`HYBRID_KEYS`の範囲の外なら`Err`。戻り値: `HYBRID_KEYS`にあるキーかどうか
    pub fn set(&mut self, key: &str, value: &str) -> Result<bool, String> {
        let Some(k) = HYBRID_KEYS.iter().find(|k| k.name == key) else {
            return Ok(false);
        };
        let n = int_in(value.trim(), k.min..=k.max).ok_or_else(|| {
            format!(
                "{} の値 {value:?} は {}〜{} の整数にしてください（{}。既定 {}）",
                k.name, k.min, k.max, k.unit, k.default
            )
        })?;
        *(k.field)(self) = n;
        Ok(true)
    }

    /// 値どうしの決まり（下限 ≤ 上限）。`set`を全部終えてから呼ぶ。
    pub fn check(&self) -> Result<(), String> {
        if self.margin_us > self.margin_max_us {
            return Err(format!(
                "hybrid_margin_us = {} が hybrid_margin_max_us = {} より大きいです（下限 ≤ 上限）",
                self.margin_us, self.margin_max_us
            ));
        }
        Ok(())
    }

    /// 本ログの1行の中身（既定と違う値には ★ を付ける）。
    pub fn text(&self) -> String {
        HYBRID_KEYS
            .iter()
            .map(|k| {
                let v = *(k.field)(&mut self.clone());
                let mark = if v == k.default { "" } else { "★" };
                format!("{mark}{} = {v}", k.name)
            })
            .collect::<Vec<_>>()
            .join("、")
    }
}

pub struct HybridKey {
    pub name: &'static str,
    pub min: u32,
    pub max: u32,
    pub default: u32,
    pub unit: &'static str,
    field: fn(&mut HybridParams) -> &mut u32,
}

/// b-hybridのiniのキー（名前・範囲・既定）。
pub const HYBRID_KEYS: [HybridKey; 6] = [
    HybridKey {
        name: "hybrid_margin_us",
        min: 0,
        max: MARGIN_LIMIT_US,
        default: DEFAULT_MARGIN_US,
        unit: "µs",
        field: |p| &mut p.margin_us,
    },
    HybridKey {
        name: "hybrid_margin_max_us",
        min: 0,
        max: MARGIN_LIMIT_US,
        default: MAX_MARGIN_US,
        unit: "µs",
        field: |p| &mut p.margin_max_us,
    },
    HybridKey {
        name: "hybrid_guard_us",
        min: 0,
        max: 5_000,
        default: GUARD_US,
        unit: "µs",
        field: |p| &mut p.guard_us,
    },
    HybridKey {
        name: "hybrid_decay_shift",
        min: 1,
        max: 20,
        default: PEAK_DECAY_SHIFT,
        unit: "寝るたびに 1/2^N",
        field: |p| &mut p.decay_shift,
    },
    HybridKey {
        name: "hybrid_chunk_us",
        min: 100,
        max: 4_000,
        default: CHUNK_US,
        unit: "µs",
        field: |p| &mut p.chunk_us,
    },
    HybridKey {
        name: "hybrid_spin_us",
        min: 100,
        max: 4_000,
        default: SPIN_US,
        unit: "µs",
        field: |p| &mut p.spin_us,
    },
];

/// 寝るか譲るか。期限まで遠いとき（`Pace::decide`が`Head::Sleep`を返したとき）に`Doze::choose`が決める。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    Sleep { us: u32 },
    Yield,
}

/// 余裕の見積もりを持ち、寝るか譲るかを決める。使うのはゲームのスレッドだけ。確保しない。
/// 時間の単位は名前に`_us`が付くものがµs、付かないものがQPCのカウント。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Doze {
    /// QPCの1秒あたりのカウント数。
    qpf: u64,
    params: HybridParams,
    /// iniの余裕の下限・上乗せ・上限。
    base: u64,
    guard: u64,
    max: u64,
    /// 期限の直前に時計を読み続ける長さ。
    spin: u64,
    /// 寝過ごしの山（`max`以下）。
    peak: u64,
    /// 今の余裕。山が変わるとき（作ったときと`woke`）にだけ計算し直す。
    /// 32bitではu128の割り算が関数呼び出しになるのでフレームの始まりのたびには計算しない。
    margin: u64,
    margin_us: u32,
}

impl Doze {
    /// 余裕の下限だけを指定する。ほかは既定値。
    pub fn new(qpf: u64, margin_us: u32) -> Doze {
        Doze::with_params(
            qpf,
            &HybridParams {
                margin_us,
                margin_max_us: margin_us.max(MAX_MARGIN_US),
                ..HybridParams::DEFAULT
            },
        )
    }

    pub fn with_params(qpf: u64, p: &HybridParams) -> Doze {
        let base = us_to_ticks_ceil(u64::from(p.margin_us), qpf);
        let mut d = Doze {
            qpf,
            params: *p,
            base,
            guard: us_to_ticks_ceil(u64::from(p.guard_us), qpf),
            max: base.max(us_to_ticks_ceil(u64::from(p.margin_max_us), qpf)),
            spin: us_to_ticks_ceil(u64::from(p.spin_us), qpf),
            peak: 0,
            margin: 0,
            margin_us: 0,
        };
        d.refresh();
        d
    }

    fn refresh(&mut self) {
        self.margin = self
            .base
            .max(self.peak.saturating_add(self.guard))
            .min(self.max);
        self.margin_us = ticks_to_us_floor(self.margin, self.qpf).min(u64::from(u32::MAX)) as u32;
    }

    pub fn spin(&self) -> u64 {
        self.spin
    }

    pub fn margin(&self) -> u64 {
        self.margin
    }

    /// 今の余裕（µsに切り捨て）。CSVの`hybrid_margin_us`の列になる。
    pub fn margin_us(&self) -> u32 {
        self.margin_us
    }

    /// 寝るか譲るかを決める。`rest`は「期限 − 今 − `spin`」（カウント）。
    /// 寝る長さはµsに切り捨てるのでいつも「寝る長さ + 余裕 ≤ `rest`」になる。切り捨てて0になったら譲る。
    pub fn choose(&self, rest: u64) -> Wait {
        let m = self.margin;
        if rest <= m {
            return Wait::Yield;
        }
        match ticks_to_us_floor(rest - m, self.qpf).min(u64::from(self.params.chunk_us)) {
            0 => Wait::Yield,
            us => Wait::Sleep { us: us as u32 },
        }
    }

    /// 寝た後に呼び、寝過ごしを山に反映する。`us`は頼んだ長さ（µs）、`slept`は実際に経ったカウント。戻り値: 寝過ごし（カウント）
    /// `slept`にはフレームの始まりの処理に入ってから寝るまでの時間も入るので寝過ごしは0まで下がりきらない。
    pub fn woke(&mut self, us: u32, slept: u64) -> u64 {
        let over = slept.saturating_sub(us_to_ticks_ceil(u64::from(us), self.qpf));
        // 最低でも1カウントは減らす。`>>`だけだと山が2^Nカウント未満で減らなくなり、QPFの小さいPCで余裕が既定へ戻りきらない。
        let decayed = self
            .peak
            .saturating_sub((self.peak >> self.params.decay_shift).max(1));
        self.peak = decayed.max(over.min(self.max));
        self.refresh();
        over
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pacing::{Head, Pace};

    const QPF: u64 = 10_000_000;
    const QPFS: [u64; 4] = [10_000_000, 3_579_545, 14_318_180, 2_148_437];
    const SPIN_US: u64 = 1_000;
    const CHUNK_US: u32 = 1_000;
    const MIN_MARGIN_US: u32 = 500;

    /// 合成の時計: `sleep(us)`は`us + over(n)` µs進む（nは寝た回数）。
    struct Sim {
        qpf: u64,
        now: u64,
        yield_us: u64,
        head_us: u64,
        work_us: u64,
        over: Box<dyn Fn(u64) -> u64>,
        sleeps: u64,
    }

    #[derive(Debug, Default)]
    struct Frame {
        start: u64,
        deadline: u64,
        late: bool,
        sleeps: u32,
        yields: u32,
        /// 期限の何カウント前から寝ずにいたか（寝なかったら0）。
        awake_before: u64,
        max_sleep_us: u32,
    }

    impl Sim {
        fn new(qpf: u64, over: impl Fn(u64) -> u64 + 'static) -> Sim {
            Sim {
                qpf,
                now: 1_000 * qpf,
                yield_us: 5,
                head_us: 2,
                work_us: 3_000,
                over: Box::new(over),
                sleeps: 0,
            }
        }

        fn adv_us(&mut self, us: u64) {
            self.now += us_to_ticks_ceil(us, self.qpf);
        }

        /// `dll::pacing::Pacer::head`のb-hybridの経路を真似てフレームを1つ始めるまで回す。
        fn frame(&mut self, pace: &mut Pace, doze: &mut Doze) -> Frame {
            let spin = doze.spin();
            let mut f = Frame::default();
            let mut last_wake = None;
            for _ in 0..1_000_000 {
                let now = self.now;
                match pace.decide(now, spin, CHUNK_US) {
                    Head::Sleep { deadline, .. } => {
                        f.deadline = deadline;
                        match doze.choose(deadline - now - spin) {
                            Wait::Sleep { us } => {
                                let over = (self.over)(self.sleeps);
                                self.sleeps += 1;
                                self.adv_us(u64::from(us) + over);
                                doze.woke(us, self.now - now);
                                f.sleeps += 1;
                                f.max_sleep_us = f.max_sleep_us.max(us);
                                last_wake = Some(self.now);
                            }
                            Wait::Yield => {
                                self.adv_us(self.yield_us);
                                f.yields += 1;
                            }
                        }
                        self.adv_us(self.head_us);
                    }
                    Head::Spin { deadline } => {
                        f.deadline = deadline;
                        self.now = deadline;
                        break;
                    }
                    Head::Run { deadline, late } => {
                        f.deadline = deadline;
                        f.late = late;
                        break;
                    }
                }
            }
            f.start = self.now;
            f.awake_before = last_wake.map_or(0, |w| f.deadline.saturating_sub(w));
            pace.started(f.start);
            self.adv_us(self.work_us);
            f
        }
    }

    #[test]
    fn sleep_never_plans_past_the_margin() {
        for qpf in QPFS {
            let d = Doze::new(qpf, DEFAULT_MARGIN_US);
            let m = d.margin();
            assert_eq!(m, us_to_ticks_ceil(u64::from(DEFAULT_MARGIN_US), qpf));
            let us_ticks = |us: u32| u64::from(us) * qpf / 1_000_000;
            for rest in (1..m + us_to_ticks_ceil(5_000, qpf)).step_by(7) {
                match d.choose(rest) {
                    Wait::Sleep { us } => {
                        assert!((1..=CHUNK_US).contains(&us), "qpf {qpf} rest {rest}: {us}");
                        assert!(us_ticks(us) + m <= rest, "qpf {qpf} rest {rest}: {us}");
                        assert!(rest > m);
                    }
                    Wait::Yield => assert!(
                        ticks_to_us_floor(rest.saturating_sub(m), qpf) == 0,
                        "qpf {qpf} rest {rest}: 寝られるのに譲った"
                    ),
                }
            }
        }
    }

    #[test]
    fn within_the_margin_every_frame_starts_on_the_deadline() {
        for qpf in QPFS {
            // 寝過ごしは0〜1,900 µsを回す（bの実測の最大に近い値まで）。
            let mut sim = Sim::new(qpf, |n| (n * 397) % 1_900);
            let mut pace = Pace::new(qpf, 60).unwrap();
            let mut doze = Doze::new(qpf, DEFAULT_MARGIN_US);
            for i in 0..300 {
                let f = sim.frame(&mut pace, &mut doze);
                if i == 0 {
                    continue; // 最初のフレームの始まりは期限 = いま（格子の基点）。
                }
                assert!(!f.late, "qpf {qpf} frame {i}: {f:?}");
                assert_eq!(f.start, f.deadline, "qpf {qpf} frame {i}: {f:?}");
                assert!(f.sleeps >= 3, "qpf {qpf} frame {i}: 寝ていない {f:?}");
                assert!(
                    f.awake_before >= us_to_ticks_ceil(SPIN_US, qpf),
                    "qpf {qpf} frame {i}: {f:?}"
                );
            }
            // 寝過ごしの山（最大1,899 µs）+ 上乗せで余裕は2,149 µsまで上がる。上限は越えない。
            assert!(doze.margin_us() <= MAX_MARGIN_US);
        }
    }

    #[test]
    fn oversleep_past_the_deadline_is_late_then_the_margin_grows() {
        for qpf in QPFS {
            // 最初の1回の眠りだけ14 ms寝過ごす（期限を越える）。その後は0。
            let mut sim = Sim::new(qpf, |n| if n == 0 { 14_000 } else { 0 });
            let mut pace = Pace::new(qpf, 60).unwrap();
            let mut doze = Doze::new(qpf, DEFAULT_MARGIN_US);
            let _ = sim.frame(&mut pace, &mut doze);
            let f1 = sim.frame(&mut pace, &mut doze);
            assert!(f1.late, "qpf {qpf}: {f1:?}");
            assert!(f1.start > f1.deadline, "qpf {qpf}: {f1:?}");
            assert_eq!(f1.sleeps, 1, "qpf {qpf}: {f1:?}");
            assert_eq!(doze.margin_us(), MAX_MARGIN_US, "qpf {qpf}");
            for i in 0..30 {
                let f = sim.frame(&mut pace, &mut doze);
                assert!(
                    !f.late && f.start == f.deadline,
                    "qpf {qpf} frame {i}: {f:?}"
                );
            }
            for _ in 0..3_000 {
                let _ = sim.frame(&mut pace, &mut doze);
            }
            assert_eq!(doze.margin_us(), DEFAULT_MARGIN_US, "qpf {qpf}");
        }
    }

    #[test]
    fn oversleep_past_the_margin_but_within_the_spin_is_not_late() {
        // 眠りは毎回2.5 ms寝過ごす。1回目は余裕2 msを越える。以後は余裕2.75 msの中。
        let mut sim = Sim::new(QPF, |_| 2_500);
        let mut pace = Pace::new(QPF, 60).unwrap();
        let mut doze = Doze::new(QPF, DEFAULT_MARGIN_US);
        let _ = sim.frame(&mut pace, &mut doze);
        let f = sim.frame(&mut pace, &mut doze);
        assert!(!f.late && f.start == f.deadline, "{f:?}");
        assert_eq!(doze.margin_us(), 2_500 + GUARD_US);
    }

    #[test]
    fn a_stall_raises_the_margin_only_up_to_the_cap() {
        let mut d = Doze::new(QPF, MIN_MARGIN_US);
        assert_eq!(d.margin_us(), MIN_MARGIN_US);
        // 47 msの引っかかり（実測で見た大きさ）。
        let over = d.woke(1_000, us_to_ticks_ceil(48_000, QPF));
        assert_eq!(over, us_to_ticks_ceil(47_000, QPF));
        assert_eq!(d.margin_us(), MAX_MARGIN_US);
        assert_eq!(
            d.choose(us_to_ticks_ceil(15_666, QPF)),
            Wait::Sleep { us: 1_000 }
        );
        assert_eq!(d.choose(us_to_ticks_ceil(8_000, QPF)), Wait::Yield);
        for _ in 0..20_000 {
            d.woke(1_000, us_to_ticks_ceil(1_000, QPF));
        }
        assert_eq!(d.margin_us(), MIN_MARGIN_US);
        // iniの余裕が上限より大きくてもコンストラクタは受ける。余裕はその値になる。
        let big = Doze::new(QPF, 12_000);
        assert_eq!(big.margin_us(), 12_000);
        // QPFの小さいPCでも下限まで戻る（山が1,024カウント未満で減らなくならない）。
        for qpf in QPFS {
            let mut d = Doze::new(qpf, MIN_MARGIN_US);
            d.woke(1_000, us_to_ticks_ceil(48_000, qpf));
            assert_eq!(d.margin_us(), MAX_MARGIN_US, "qpf {qpf}");
            for _ in 0..20_000 {
                d.woke(1_000, us_to_ticks_ceil(1_000, qpf));
            }
            assert_eq!(d.margin_us(), MIN_MARGIN_US, "qpf {qpf}");
        }
    }

    #[test]
    fn waking_early_is_not_negative_oversleep() {
        let mut d = Doze::new(QPF, DEFAULT_MARGIN_US);
        d.woke(1_000, us_to_ticks_ceil(3_000, QPF));
        let m = d.margin();
        assert_eq!(d.woke(1_000, 0), 0);
        assert!(d.margin() <= m && d.margin() >= m - (m >> PEAK_DECAY_SHIFT) - 1);
    }

    #[test]
    fn repeated_late_frames_do_not_stop_the_sleep() {
        for qpf in QPFS {
            let mut sim = Sim::new(qpf, |_| 14_000);
            let mut pace = Pace::new(qpf, 60).unwrap();
            let mut doze = Doze::with_params(qpf, &HybridParams::DEFAULT);
            // 遅れた枠の後はフレームの始まりへ来るのが遅くなる。そのため余裕の中に入って寝ない枠も混ざる。
            let late = (0..100)
                .map(|_| sim.frame(&mut pace, &mut doze))
                .filter(|f| f.late && f.sleeps > 0)
                .count();
            assert!(late >= 50, "qpf {qpf}: {late}");
        }
    }

    #[test]
    fn ini_numbers_shape_the_wait() {
        for qpf in QPFS {
            let p = HybridParams {
                margin_us: 1_000,
                margin_max_us: 3_000,
                guard_us: 100,
                chunk_us: 400,
                spin_us: 2_500,
                ..HybridParams::DEFAULT
            };
            let mut sim = Sim::new(qpf, |n| (n * 131) % 600);
            let mut pace = Pace::new(qpf, 60).unwrap();
            let mut doze = Doze::with_params(qpf, &p);
            assert_eq!(doze.spin(), us_to_ticks_ceil(2_500, qpf));
            let _ = sim.frame(&mut pace, &mut doze);
            for i in 0..100 {
                let before = sim.sleeps;
                let f = sim.frame(&mut pace, &mut doze);
                assert!(!f.late && f.start == f.deadline, "qpf {qpf} {i}: {f:?}");
                assert!(
                    f.sleeps >= 10 && f.max_sleep_us <= 400,
                    "qpf {qpf} {i}: {f:?}"
                );
                assert!(sim.sleeps - before == u64::from(f.sleeps));
                assert!(
                    f.awake_before >= us_to_ticks_ceil(2_500 + 1_000 - 600, qpf),
                    "qpf {qpf} {i}: {f:?}"
                );
            }
            assert_eq!(doze.margin_us(), 1_000, "qpf {qpf}");
            doze.woke(400, us_to_ticks_ceil(20_000, qpf));
            assert_eq!(doze.margin_us(), 3_000, "qpf {qpf}");
            assert_eq!(
                doze.choose(us_to_ticks_ceil(10_000, qpf)),
                Wait::Sleep { us: 400 }
            );
        }
        let p = HybridParams {
            margin_us: 0,
            guard_us: 300,
            ..HybridParams::DEFAULT
        };
        let mut d = Doze::with_params(QPF, &p);
        assert_eq!(d.margin_us(), 300);
        d.woke(1_000, us_to_ticks_ceil(1_500, QPF));
        assert_eq!(d.margin_us(), 800);
    }
}
