//! フレームの進め方（iniの`[pacing]`）。ゲーム自身の待ちの代わりに60 fpsで待ち、入力から画面の差し替え（Present）までの時刻を記録する。
//! 時計・タイマー・スレッドなどのWin32の呼び出しは`PacingHost`と`PaceClock`の先（`pacing_win.rs`）にある。
//!
//! 進め方（iniの`mode`）:
//! - `auto`（既定）: ウィンドウモードと垂直同期を取らないフルスクリーンではこのツールが待つ。ほかはゲーム自身に任せる
//! - `game`: いつもゲーム自身に任せる。先頭のフックも入れない
//! - `b-hybrid`・`b-spin`・`b`: 画面の形によらず下の待ち方で待つ
//! - `cycle`: 比べるための測定用。`game`・`b`・`b-spin`を`cycle_secs`ごとに入れ替える
//!
//! このツールの待ち方。フレームの先頭で、次のフレームを始める時刻（期限）まで待つ:
//! - `b-hybrid`: 期限の手前までタイマーで寝る。最後の1 msは時計を読み続ける。処理が軽い。`auto`の既定（`wait = passive`）
//! - `b-spin`: 寝ない。`Sleep(0)`でほかのスレッドへ譲りながら待つ。`auto`で`wait = active`のとき
//! - `b`: 1 msずつ寝る。最後の1 msは時計を読み続ける
//!
//! 動く場所:
//! - 設置（`install`）: 読み取りのスレッド。フック地点を全部照合し、1つでも違えば何も書かない。ほかのツールが書き換えていることがあるため
//! - 先頭（`Pacer::head`）: ゲームのスレッド。期限まで遠ければ最大1 ms待って「まだ」を返す。ゲームはウィンドウのメッセージを処理してまた先頭に来る。期限が来たら「始める」を返す
//! - 記録（`PACE_RING`）: 1フレームに1枠。ゲームのスレッドが書き、書き出しのスレッドが100 msごとに読む
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicI32, AtomicI64, AtomicU32, AtomicU64, Ordering, fence};
use std::io::Write;

use higanr_core::pacing::{
    self as pace, CpuClasses, Cycle, FrameRow, Head, Mode, Pace, PacingIni, Phase, Preamble,
    ReplayFrames, ReplayRead, ReplaySpeed, Report, Screen, Splitter,
};
use higanr_core::pacing_hybrid::{Doze, HybridParams, Wait};

use crate::hook::{self, HookEnv};
use crate::log_mode::detail_out;
use crate::sites::{SiteDef, hex_bytes};
use crate::th09_addr::{
    GLOBAL_STATE, IM_CUR, INPUT_MANAGERS, OPTION_WINDOWED, PACING_EARLY_EXIT_SITE,
    PACING_HEAD_SITE, PACING_RESUME_SITE, PACING_SITES, PRESENT_SITE, WINDOW_ADDR, WINDOW_SPAN,
};
use crate::trial_summary::PaceEnd;

/// 期限の前に時計を読み続ける長さ（µs）。タイマーで起きるのがこれより遅れるとフレームが遅れて始まる。
pub const SPIN_US: u64 = 1_000;
/// 1回に寝る長さの上限（µs）。長く寝るとその間ウィンドウのメッセージを処理できない。
pub const CHUNK_US: u32 = 1_000;
/// 記録のCSVの名前の末尾。本ログの隣に書く。`.gz`で終わるのでgzipで圧縮する。
pub const CSV_SUFFIX: &str = "_pacing.csv.gz";
pub const WRITER_POLL_MS: u64 = 100;
/// 書き出しのスレッドを止めるまでの秒数（12時間）。`finish`が呼ばれずに終わってもスレッドが残り続けないようにする。
/// 人が遊ぶ時間に上限はないので長くした。集計に使うメモリは増え続けない（`SERIES_CAP`）。
pub const WRITER_THREAD_MAX_SECONDS: u64 = 12 * 60 * 60;
/// 開発用でCSVに書く秒数。台本の実行の上限より60秒長い。
pub const WRITER_CSV_MAX_SECONDS_DEV: u64 = crate::observe::SCRIPT_MAX_SECONDS as u64 + 60;
/// 配布バージョンでCSVに書く秒数（11分）。遊んだ時間だけ書くとファイルが大きくなりすぎるため。この後も集計は続ける。
pub const WRITER_CSV_MAX_SECONDS_DIST: u64 = 600 + 60;

/// 書き出しをいつまで続けるか。
/// `csv_seconds`: CSVに書く秒数 / `thread_seconds`: スレッドを動かして集計を続ける秒数
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriterLimits {
    pub csv_seconds: u64,
    pub thread_seconds: u64,
    /// 集計するかどうか。集計の表は詳細なログにだけ書くので、簡潔なログでは行の数だけ数える。
    pub summarize: bool,
}

/// `dist`: 配布バージョンかどうか。引数で受けるのは開発用のビルドの検査で両方の値を見るため。
pub const fn writer_limits(dist: bool) -> WriterLimits {
    WriterLimits {
        csv_seconds: if dist {
            WRITER_CSV_MAX_SECONDS_DIST
        } else {
            WRITER_CSV_MAX_SECONDS_DEV
        },
        thread_seconds: WRITER_THREAD_MAX_SECONDS,
        summarize: true,
    }
}

// 先頭のフック（`pacing_win::pacing_head_entry`）への答え。
// 0 = ゲーム自身の待ちに任せる、1 = フレームを始める、2 = まだ始めない（ゲームのメッセージループへ戻る）
pub const HEAD_FALLBACK: u32 = 0;
pub const HEAD_RUN: u32 = 1;
pub const HEAD_NOT_YET: u32 = 2;

/// 入力の地点の入口（`stub::input_wait_entry`）が時刻を記録するかどうか。0 = しない、1 = する。
/// 1にするのは`install`がPresentのcallを書いた後だけ。1フレームの記録はPresentの後に閉じるため。
/// 0の間に入口で増える命令は`cmp`と`je`の2つだけ。
pub static INPUT_STAMP_ON: AtomicU32 = AtomicU32::new(0);

// ---- リプレイの高速再生 ----
// 垂直同期を取るフルスクリーンでは画面を速く更新できないので1回の表示の中でゲームの更新を余分に進める。
// 更新を余分に進めるには「更新の走査」（1回で更新を1つ進めるゲームの関数）のcallをフックする。フックは最初に要るときに書く。
/// フックを書く要求の状態。0 = 要求なし、1 = 要求あり（書き出しのスレッドが書く）、2 = 試した（書けなくても二度と試さない）
const ARM_IDLE: u32 = 0;
const ARM_REQUESTED: u32 = 1;
const ARM_TRIED: u32 = 2;

/// 余分に進めた更新の集計。Skipを離すたびに本ログへ1行書いて0に戻す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayExtraStats {
    /// 余分な更新をした表示の数。
    pub displays: u32,
    /// 余分に進めた更新の数。
    pub ran: u32,
    /// 時間の上限で打ち切った表示の数。
    pub cutoffs: u32,
    /// 余分な更新に使った時間（µs）の合計。
    pub used_us: u64,
    /// 1表示の余分な更新に使った時間（µs）の最大。
    pub max_us: u32,
}

impl ReplayExtraStats {
    /// 本ログの詳細の行。1表示あたりの更新は最初の1回を含む。
    pub fn line(&self) -> String {
        let per = f64::from(self.ran) / f64::from(self.displays.max(1)) + 1.0;
        let each = self.used_us / u64::from(self.ran.max(1));
        format!(
            "ペース: リプレイの高速再生 {} 表示で余分な更新 {} 回（1 表示あたりの更新 平均 {per:.2}、時間の上限で打ち切り {} 回、余分な更新 1 回あたり 平均 {each} µs、1 表示の余分な更新の時間 最大 {} µs）",
            self.displays, self.ran, self.cutoffs, self.max_us
        )
    }
}

/// 高速再生の受け渡し。フレームの先頭と更新の走査（どちらもゲームのスレッド）と書き出しのスレッドが使う。
/// ゲームのスレッドで使うので確保しない。待たない。
pub struct ReplayExtraCell {
    planned: AtomicU32,
    /// フックを書く要求の状態（`ARM_IDLE`など）。
    arm: AtomicU32,
    displays: AtomicU32,
    ran: AtomicU32,
    cutoffs: AtomicU32,
    used_us: AtomicU64,
    max_us: AtomicU32,
    /// `disable`を呼んだかどうか（0か1）。
    disabled: AtomicU32,
}

pub static REPLAY_EXTRA: ReplayExtraCell = ReplayExtraCell {
    planned: AtomicU32::new(0),
    arm: AtomicU32::new(ARM_IDLE),
    displays: AtomicU32::new(0),
    ran: AtomicU32::new(0),
    cutoffs: AtomicU32::new(0),
    used_us: AtomicU64::new(0),
    max_us: AtomicU32::new(0),
    disabled: AtomicU32::new(0),
};

impl ReplayExtraCell {
    /// 次の表示で余分に進める更新の数。フレームの先頭がフレームごとに決める。
    pub fn planned(&self) -> u32 {
        self.planned.load(Ordering::Relaxed)
    }

    /// `disable`の後は`n`によらず0にする。
    pub fn set_planned(&self, n: u32) {
        let n = if self.disabled.load(Ordering::Relaxed) != 0 {
            0
        } else {
            n
        };
        self.planned.store(n, Ordering::Relaxed);
    }

    /// 余分な更新の処理でパニックが起きたときに呼ぶ。以後は余分な更新をしない。
    pub fn disable(&self) {
        self.disabled.store(1, Ordering::Relaxed);
        self.planned.store(0, Ordering::Relaxed);
    }

    /// 更新の走査のcallをフックするよう要求する（ゲームのスレッド）。要求済みのときと試した後は何もしない。
    pub fn request_arm(&self) {
        let _ =
            self.arm
                .compare_exchange(ARM_IDLE, ARM_REQUESTED, Ordering::AcqRel, Ordering::Relaxed);
    }

    /// 要求を受け取り、状態を「試した」にする（書き出しのスレッド）。戻り値: 要求があったかどうか
    pub fn take_arm_request(&self) -> bool {
        self.arm
            .compare_exchange(
                ARM_REQUESTED,
                ARM_TRIED,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    /// 受け取った要求を書かずに戻す。対戦か観戦のセッションがあって書けないときに呼ぶ。後でまた要求できる。
    pub fn cancel_arm(&self) {
        let _ = self
            .arm
            .compare_exchange(ARM_TRIED, ARM_IDLE, Ordering::AcqRel, Ordering::Relaxed);
    }

    /// 1回の表示の更新が終わったときに呼ぶ（ゲームのスレッド）。
    /// `ran`: 余分に進めた数 / `cutoff`: 時間の上限で打ち切ったかどうか / `used_us`: その表示の余分な更新に使った時間
    pub fn note_display(&self, ran: u32, cutoff: bool, used_us: u32) {
        if ran == 0 && !cutoff {
            return;
        }
        if ran != 0 {
            self.displays.fetch_add(1, Ordering::Relaxed);
            self.ran.fetch_add(ran, Ordering::Relaxed);
            self.used_us
                .fetch_add(u64::from(used_us), Ordering::Relaxed);
        }
        self.max_us.fetch_max(used_us, Ordering::Relaxed);
        if cutoff {
            self.cutoffs.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 集計を取り出して0に戻す（書き出しのスレッドと`finish`）。余分な更新も打ち切りもなければ`None`。
    pub fn take_stats(&self) -> Option<ReplayExtraStats> {
        let s = ReplayExtraStats {
            displays: self.displays.swap(0, Ordering::Relaxed),
            ran: self.ran.swap(0, Ordering::Relaxed),
            cutoffs: self.cutoffs.swap(0, Ordering::Relaxed),
            used_us: self.used_us.swap(0, Ordering::Relaxed),
            max_us: self.max_us.swap(0, Ordering::Relaxed),
        };
        (s.displays != 0 || s.cutoffs != 0).then_some(s)
    }

    #[cfg(test)]
    pub fn reset_for_test(&self) {
        self.disabled.store(0, Ordering::SeqCst);
        self.planned.store(0, Ordering::SeqCst);
        self.arm.store(ARM_IDLE, Ordering::SeqCst);
        let _ = self.take_stats();
    }

    #[cfg(test)]
    pub fn arm_state_for_test(&self) -> u32 {
        self.arm.load(Ordering::SeqCst)
    }
}

/// Skipを離した後に集計を本ログの詳細に書く。書き出しのスレッドが100 msごとに呼ぶ。押している間は書かずに溜める。
pub fn drain_replay_extra(mut push: impl FnMut(String)) {
    if REPLAY_EXTRA.planned() == 0
        && let Some(s) = REPLAY_EXTRA.take_stats()
    {
        push(s.line());
    }
}

/// 開発用の切り替え（iniの`[pacing_dev]`の`replay_extra = 1`）が有効かどうか。配布バージョン（`dist`）では常にfalse。iniを読めないときと書式の誤りがあるときもfalse。
/// trueならこのツールが待つフレームでもSkipの間は余分な更新で速くする。実機で垂直同期を取るフルスクリーンにできない環境でもこの処理を試すため。
pub fn dev_replay_extra(read: Result<Option<String>, String>, dist: bool) -> bool {
    if dist {
        return false;
    }
    let Ok(Some(text)) = read else {
        return false;
    };
    higanr_core::ini::parse(&text)
        .ok()
        .and_then(|ini| {
            ini.get("pacing_dev", "replay_extra")
                .map(|v| v.trim() == "1")
        })
        .unwrap_or(false)
}

// ---- 時刻合わせ（1フレームの長さの調整）----
// rollbackでは2台の進み具合をそろえるために1フレームの長さを少し変える。入力の地点で要求を決め、次のフレームの先頭が期限をずらす。
/// 本ログで「長さを変えた」と数える最小の要求（ppm）。`pacing_sum`も同じ値で数える。
pub const GLIDE_COUNT_PPM: u32 = pace::GLIDE_COUNT_PPM;
const GLIDE_DEFAULT_FRAME_US: u32 = 1_000_000 / pace::DEFAULT_FPS as u32;

/// 時刻合わせの要求をrollbackからフレームの先頭へ渡す。本ログに書く集計も持つ。
/// 要求を書くのも読むのもゲームのスレッドだけなので順序は`Relaxed`で足りる。確保しない。待たない。
pub struct GlideCell {
    /// 次のフレームで使う要求（ppm）。正 = フレームを長くする。先頭が読むと0に戻る。
    req: AtomicI32,
    /// 1フレームの長さ（µs）。0 = 未設定。
    frame_us: AtomicU32,
    // ここから下は集計。`max_abs_steady`までは出した要求、その後は先頭が期限をずらした結果。
    req_frames: AtomicU32,
    /// `req_frames`のうち往復の時間が調整してよい範囲だった数（`Rollback::glide_on`）。
    gate_open: AtomicU32,
    sum_ppm: AtomicI64,
    /// マッチの始まりの`SYNC_HEAD_FRAMES`フレームを除いた要求の最大（ppmの絶対値）。
    max_abs_steady: AtomicU32,
    nonzero: AtomicU32,
    /// `nonzero`のうち`GLIDE_COUNT_PPM`以上の数。
    counted: AtomicU32,
    max_abs_ppm: AtomicU32,
    /// 期限をずらした量（QPCのカウント）。`abs_ticks`は絶対値の合計、`net_ticks`は符号つきの合計。
    abs_ticks: AtomicU64,
    net_ticks: AtomicI64,
}

impl GlideCell {
    const fn new() -> GlideCell {
        GlideCell {
            req: AtomicI32::new(0),
            frame_us: AtomicU32::new(0),
            req_frames: AtomicU32::new(0),
            gate_open: AtomicU32::new(0),
            sum_ppm: AtomicI64::new(0),
            max_abs_steady: AtomicU32::new(0),
            nonzero: AtomicU32::new(0),
            counted: AtomicU32::new(0),
            max_abs_ppm: AtomicU32::new(0),
            abs_ticks: AtomicU64::new(0),
            net_ticks: AtomicI64::new(0),
        }
    }

    pub fn request(&self, ppm: i32) {
        self.req.store(ppm, Ordering::Relaxed);
    }

    /// `steady`: マッチの始まりの`SYNC_HEAD_FRAMES`フレームを過ぎたかどうか / `open`: 往復の時間が調整してよい範囲かどうか
    pub fn note_request(&self, ppm: i32, steady: bool, open: bool) {
        self.req_frames.fetch_add(1, Ordering::Relaxed);
        if open {
            self.gate_open.fetch_add(1, Ordering::Relaxed);
        }
        self.sum_ppm.fetch_add(i64::from(ppm), Ordering::Relaxed);
        if steady {
            self.max_abs_steady
                .fetch_max(ppm.unsigned_abs(), Ordering::Relaxed);
        }
    }

    fn take(&self) -> i32 {
        self.req.swap(0, Ordering::Relaxed)
    }

    pub fn frame_us(&self) -> u32 {
        match self.frame_us.load(Ordering::Relaxed) {
            0 => GLIDE_DEFAULT_FRAME_US,
            us => us,
        }
    }

    fn set_frame_us(&self, us: u32) {
        self.frame_us.store(us, Ordering::Relaxed);
    }

    pub fn reset(&self) {
        self.req.store(0, Ordering::Relaxed);
        self.req_frames.store(0, Ordering::Relaxed);
        self.gate_open.store(0, Ordering::Relaxed);
        self.sum_ppm.store(0, Ordering::Relaxed);
        self.max_abs_steady.store(0, Ordering::Relaxed);
        self.nonzero.store(0, Ordering::Relaxed);
        self.counted.store(0, Ordering::Relaxed);
        self.max_abs_ppm.store(0, Ordering::Relaxed);
        self.abs_ticks.store(0, Ordering::Relaxed);
        self.net_ticks.store(0, Ordering::Relaxed);
    }

    fn note_applied(&self, ppm: i32, ticks: i64) {
        if ppm == 0 {
            return;
        }
        self.nonzero.fetch_add(1, Ordering::Relaxed);
        let a = ppm.unsigned_abs();
        if a >= GLIDE_COUNT_PPM {
            self.counted.fetch_add(1, Ordering::Relaxed);
        }
        self.max_abs_ppm.fetch_max(a, Ordering::Relaxed);
        self.abs_ticks
            .fetch_add(ticks.unsigned_abs(), Ordering::Relaxed);
        self.net_ticks.fetch_add(ticks, Ordering::Relaxed);
    }

    pub fn line(&self, qpf: u64) -> String {
        let max = self.max_abs_ppm.load(Ordering::Relaxed);
        let abs_us = pace::ticks_to_us_floor(self.abs_ticks.load(Ordering::Relaxed), qpf);
        let net = self.net_ticks.load(Ordering::Relaxed);
        let net_us = pace::ticks_to_us_floor(net.unsigned_abs(), qpf) as i64 * net.signum();
        let req = self.req_frames.load(Ordering::Relaxed);
        let open = self.gate_open.load(Ordering::Relaxed);
        let mean = self.sum_ppm.load(Ordering::Relaxed) as f64 / f64::from(req.max(1));
        format!(
            "ペース: 格子の寄せ（rollback の時刻合わせ。正 = 伸ばす）: 要求 {req} 枠のうち往復の判定が開いていた {open} 枠（{:.1}%）・要求の平均 {mean:+.0} ppm・seg の先頭 {} フレーム以降の要求の最大 {} ppm。先頭が適用した枠のうち 寄せた枠 {} 回（寄せ幅 {} ppm 以上。寄せ幅が 0 でなかった枠は {} 回）・寄せ幅の最大 {} ppm（1 枠 {} µs）・寄せた量の絶対値の合計 {:.1} ms・正味 {:+.1} ms",
            100.0 * f64::from(open) / f64::from(req.max(1)),
            higanr_core::rollback::SYNC_HEAD_FRAMES,
            self.max_abs_steady.load(Ordering::Relaxed),
            self.counted.load(Ordering::Relaxed),
            GLIDE_COUNT_PPM,
            self.nonzero.load(Ordering::Relaxed),
            max,
            u64::from(max) * u64::from(self.frame_us()) / 1_000_000,
            abs_us as f64 / 1_000.0,
            net_us as f64 / 1_000.0
        )
    }
}

/// 時刻合わせの受け渡し。使うときは`glide()`を通す。
#[cfg(not(test))]
static GLIDE: GlideCell = GlideCell::new();

/// 時刻合わせの受け渡し。書くのは`NetPlay::rollback_scan`、読むのは`Pacer::head`。どちらもゲームのスレッドで走る。
/// 検査ではスレッドごとに分ける。cargo testは検査を並列に走らせるので別の検査の要求で期限がずれることがあるため。
#[cfg(not(test))]
pub fn glide() -> &'static GlideCell {
    &GLIDE
}

#[cfg(test)]
pub fn glide() -> &'static GlideCell {
    thread_local! {
        static T_GLIDE: &'static GlideCell = Box::leak(Box::new(GlideCell::new()));
    }
    T_GLIDE.with(|g| *g)
}

/// リングバッファの枠の数。60 fpsで約68秒ぶん。100 msごとに読むので書き出しのスレッドが1分ほど止まらない限り失わない。
pub const PACE_RING_LEN: u32 = 4_096;
const PACE_RING_MASK: u32 = PACE_RING_LEN - 1;
const _: () = assert!(PACE_RING_LEN.is_power_of_two());
/// 1枠のワード（u32）の数。128バイト。空きはない。
const SLOT_WORDS: usize = 32;

// 枠の中のワードの位置。意味は`FrameRow`の同じ名前のフィールドにある。
// 時刻（QPC）とサイクル数は64ビットなので2ワード使う（下位が先）。
/// 枠の番号 + 1。0 = まだ読めない（書いている途中か未使用）。
const W_TICKET: usize = 0;
const W_FRAME: usize = 1;
const W_FLAGS: usize = 2;
const W_HEAD_CALLS: usize = 3;
const W_SLEEPS: usize = 4;
const W_SKIPPED: usize = 5;
const W_INPUTS: usize = 6;
const W_SUP_FRAME: usize = 7;
const W_DEADLINE: usize = 8;
const W_FIRST_HEAD: usize = 10;
const W_START: usize = 12;
const W_INPUT: usize = 14;
const W_PRESENT_BEGIN: usize = 16;
const W_PRESENT_END: usize = 18;
const W_PHASE: usize = 20;
// CPUの番号は「論理CPUの番号（`flat_cpu`） + 1」。0 = 記録なし。
const W_HEAD_CPU: usize = 21;
const W_INPUT_CPU: usize = 22;
const W_PRESENT_CPU: usize = 23;
const W_INPUT_CYCLES: usize = 24;
const W_PRESENT_CYCLES: usize = 26;
// 時刻合わせのワード。どちらも符号つき32ビット。`REQ`は要求（ppm）、`MOVED`は期限をずらした量（QPCのカウント）。
const W_GLIDE_REQ: usize = 28;
const W_GLIDE_MOVED: usize = 29;
// b-hybridのワード。どちらもフレームの中の最大。余裕はµs（0 = 寝るか譲るかを決めていない）、寝過ごしはµs + 1（0 = 寝ていない）。
const W_HYBRID_MARGIN: usize = 30;
const W_OVERSLEEP: usize = 31;
const W_USED: usize = 32;
const _: () = assert!(W_USED <= SLOT_WORDS);

// `W_FLAGS`のビット。
const F_PACED: u32 = 1;
const F_LATE: u32 = 2;
const F_REBASED: u32 = 4;

#[repr(C, align(64))]
pub struct PaceSlot {
    w: [AtomicU32; SLOT_WORDS],
}

/// フレーム数を溜める枠の数。リプレイ再生を出るのは人の操作で、読む側は100 msごとに空にするのであふれない。
const REPLAY_SLOTS: usize = 4;

/// リプレイ再生を出るたびに速さごとのフレーム数を本ログへ書くスレッドに渡す。書くのはゲームのスレッドだけ、読むスレッドも1本だけ。
/// ゲームのスレッドでは確保しない。待たない。
pub struct ReplayFramesHandoff {
    /// 書いた回数。`taken`は読み終えた回数。どちらも`REPLAY_SLOTS`で割った余りが枠の番号になる。
    written: AtomicU32,
    taken: AtomicU32,
    slots: [[AtomicU32; 3]; REPLAY_SLOTS],
}

impl ReplayFramesHandoff {
    const fn new() -> Self {
        ReplayFramesHandoff {
            written: AtomicU32::new(0),
            taken: AtomicU32::new(0),
            slots: [const { [const { AtomicU32::new(0) }; 3] }; REPLAY_SLOTS],
        }
    }

    /// 枠に書いてから`written`を`Release`で進める。読む側が書きかけの枠を読まないようにするため。
    pub fn publish(&self, f: &ReplayFrames) {
        let n = self.written.load(Ordering::Relaxed);
        let slot = &self.slots[n as usize % REPLAY_SLOTS];
        for (a, v) in slot.iter().zip([f.normal, f.skip, f.slow]) {
            a.store(v, Ordering::Relaxed);
        }
        self.written.store(n.wrapping_add(1), Ordering::Release);
    }

    /// 書かれた分を古い順に`f`へ渡す。同時に呼ぶスレッドは1本だけにする。戻り値: 上書きされて読めなかった数
    pub fn drain(&self, mut f: impl FnMut(ReplayFrames)) -> u32 {
        let mut lost = 0u32;
        let w = self.written.load(Ordering::Acquire);
        let mut read = self.taken.load(Ordering::Relaxed);
        // 残り1枠は書く側が次に使うので読んでいる途中で書き換わることがある。そのため新しい`REPLAY_SLOTS - 1`回分だけを読む。
        let keep = REPLAY_SLOTS as u32 - 1;
        if w.wrapping_sub(read) > keep {
            lost += w.wrapping_sub(read) - keep;
            read = w.wrapping_sub(keep);
        }
        while read != w {
            let s = &self.slots[read as usize % REPLAY_SLOTS];
            let v: [u32; 3] = core::array::from_fn(|i| s[i].load(Ordering::Relaxed));
            fence(Ordering::Acquire);
            let overrun =
                self.written.load(Ordering::Relaxed).wrapping_sub(read) >= REPLAY_SLOTS as u32;
            read = read.wrapping_add(1);
            if overrun {
                lost += 1;
            } else {
                f(ReplayFrames {
                    normal: v[0],
                    skip: v[1],
                    slow: v[2],
                });
            }
        }
        self.taken.store(read, Ordering::Relaxed);
        lost
    }

    fn reset(&self) {
        self.written.store(0, Ordering::Relaxed);
        self.taken.store(0, Ordering::Relaxed);
    }
}

/// フレームごとの記録のリングバッファ。書くのはゲームのスレッドだけ（フレームの先頭・入力の地点・Presentの前後）。
pub struct PaceRing {
    slots: [PaceSlot; PACE_RING_LEN as usize],
    /// 今書いているフレームの番号。書き終えたフレームの数でもある。
    cur: AtomicU32,
    replay_frames: ReplayFramesHandoff,
}

pub static PACE_RING: PaceRing = PaceRing {
    slots: [const {
        PaceSlot {
            w: [const { AtomicU32::new(0) }; SLOT_WORDS],
        }
    }; PACE_RING_LEN as usize],
    cur: AtomicU32::new(0),
    replay_frames: ReplayFramesHandoff::new(),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaceRead {
    Row(FrameRow),
    NotYet,
    /// 周回で上書きされた、または上書きの途中。
    Lapped,
}

impl PaceRing {
    fn slot(&self, n: u32) -> &PaceSlot {
        &self.slots[(n & PACE_RING_MASK) as usize]
    }

    fn cur_slot(&self) -> &PaceSlot {
        self.slot(self.cur.load(Ordering::Relaxed))
    }

    fn put64(s: &PaceSlot, i: usize, v: u64) {
        s.w[i].store(v as u32, Ordering::Relaxed);
        s.w[i + 1].store((v >> 32) as u32, Ordering::Relaxed);
    }

    fn get64(w: &[u32; SLOT_WORDS], i: usize) -> u64 {
        w[i] as u64 | (w[i + 1] as u64) << 32
    }

    fn bump(s: &PaceSlot, i: usize) {
        let v = s.w[i].load(Ordering::Relaxed);
        s.w[i].store(v.wrapping_add(1), Ordering::Relaxed);
    }

    pub fn completed(&self) -> u32 {
        self.cur.load(Ordering::Acquire)
    }

    pub fn on_phase(&self, phase: Phase) {
        self.cur_slot().w[W_PHASE].store(phase.code(), Ordering::Relaxed);
    }

    /// 時刻合わせの要求と期限を実際にずらした量を書く。要求が0でないときだけ呼ぶ。
    /// ゲームに任せるフレームでは1フレームに何度も先頭へ来る。2回目からは要求が0なので書くと最初に読んだ要求が消える。
    pub fn on_glide(&self, req_ppm: i32, moved_ticks: i64) {
        let s = self.cur_slot();
        s.w[W_GLIDE_REQ].store(req_ppm as u32, Ordering::Relaxed);
        let m = moved_ticks.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        s.w[W_GLIDE_MOVED].store(m as u32, Ordering::Relaxed);
    }

    pub fn on_head_cpu(&self, cpu: u32) {
        self.cur_slot().w[W_HEAD_CPU].store(cpu.wrapping_add(1), Ordering::Relaxed);
    }

    pub fn on_head_pass(&self, now: u64) {
        let s = self.cur_slot();
        if s.w[W_HEAD_CALLS].load(Ordering::Relaxed) == 0 {
            Self::put64(s, W_FIRST_HEAD, now);
        }
        Self::bump(s, W_HEAD_CALLS);
    }

    pub fn on_head(&self, now: u64, deadline: u64) {
        let s = self.cur_slot();
        if s.w[W_HEAD_CALLS].load(Ordering::Relaxed) == 0 {
            Self::put64(s, W_FIRST_HEAD, now);
        }
        Self::bump(s, W_HEAD_CALLS);
        Self::put64(s, W_DEADLINE, deadline);
        let f = s.w[W_FLAGS].load(Ordering::Relaxed);
        s.w[W_FLAGS].store(f | F_PACED, Ordering::Relaxed);
    }

    pub fn on_sleep(&self) {
        Self::bump(self.cur_slot(), W_SLEEPS);
    }

    /// `b-hybrid`が寝るか譲るかを決めたときの余裕（µs）。フレームの中の最大を残す。
    pub fn on_hybrid_margin(&self, us: u32) {
        let w = &self.cur_slot().w[W_HYBRID_MARGIN];
        if us > w.load(Ordering::Relaxed) {
            w.store(us, Ordering::Relaxed);
        }
    }

    /// `b-hybrid`が寝過ごした時間（µs）。フレームの中の最大を残す。
    pub fn on_oversleep(&self, us: u32) {
        let w = &self.cur_slot().w[W_OVERSLEEP];
        let v = us.saturating_add(1);
        if v > w.load(Ordering::Relaxed) {
            w.store(v, Ordering::Relaxed);
        }
    }

    pub fn on_start(&self, start: u64, late: bool, rebased: bool, skipped: u64) {
        let s = self.cur_slot();
        Self::put64(s, W_START, start);
        let mut f = s.w[W_FLAGS].load(Ordering::Relaxed);
        if late {
            f |= F_LATE;
        }
        if rebased {
            f |= F_REBASED;
        }
        s.w[W_FLAGS].store(f, Ordering::Relaxed);
        s.w[W_SKIPPED].store(skipped.min(u32::MAX as u64) as u32, Ordering::Relaxed);
    }

    /// 今のフレームを始めた時刻（QPC）。0 = 始めていない。Presentの後から次に始めるまでの間とゲームに任せるフレームでは0。
    /// 書く側と同じゲームのスレッドから読む。
    pub fn current_start(&self) -> u64 {
        let s = self.cur_slot();
        u64::from(s.w[W_START].load(Ordering::Relaxed))
            | u64::from(s.w[W_START + 1].load(Ordering::Relaxed)) << 32
    }

    pub fn on_input(&self, now: u64, sup_frame: u32, cpu: u32, cycles: u64) {
        let s = self.cur_slot();
        if s.w[W_INPUTS].load(Ordering::Relaxed) == 0 {
            Self::put64(s, W_INPUT, now);
            s.w[W_SUP_FRAME].store(sup_frame, Ordering::Relaxed);
            s.w[W_INPUT_CPU].store(cpu.wrapping_add(1), Ordering::Relaxed);
            Self::put64(s, W_INPUT_CYCLES, cycles);
        }
        Self::bump(s, W_INPUTS);
    }

    pub fn on_present_begin(&self, now: u64, cpu: u32, cycles: u64) {
        let s = self.cur_slot();
        Self::put64(s, W_PRESENT_BEGIN, now);
        s.w[W_PRESENT_CPU].store(cpu.wrapping_add(1), Ordering::Relaxed);
        Self::put64(s, W_PRESENT_CYCLES, cycles);
    }

    /// Presentから戻ったときに呼ぶ。今の枠を読めるようにし、次の枠を空にする。
    /// 今の枠は中身を書き終えてから`W_TICKET`を書く。次の枠は`W_TICKET`を0にしてから中身を消す。どちらも読む側が書きかけの枠を正しい記録とみなさないようにするため。
    pub fn on_present_end(&self, now: u64) {
        let n = self.cur.load(Ordering::Relaxed);
        let s = self.slot(n);
        Self::put64(s, W_PRESENT_END, now);
        s.w[W_TICKET].store(n.wrapping_add(1), Ordering::Release);
        let next = n.wrapping_add(1);
        let t = self.slot(next);
        t.w[W_TICKET].store(0, Ordering::Relaxed);
        fence(Ordering::Release);
        for (i, w) in t.w.iter().enumerate().take(W_USED).skip(1) {
            w.store(if i == W_FRAME { next } else { 0 }, Ordering::Relaxed);
        }
        self.cur.store(next, Ordering::Release);
    }

    /// `n`番のフレームを読む。中身を読む前と後に`W_TICKET`を見て途中で上書きされていないかを調べる。
    pub fn read(&self, n: u32) -> PaceRead {
        let s = self.slot(n);
        let want = n.wrapping_add(1);
        let t1 = s.w[W_TICKET].load(Ordering::Acquire);
        if t1 != want {
            return if n >= self.completed() {
                PaceRead::NotYet
            } else {
                PaceRead::Lapped
            };
        }
        let mut w = [0u32; SLOT_WORDS];
        for (x, a) in w.iter_mut().zip(s.w.iter()) {
            *x = a.load(Ordering::Relaxed);
        }
        fence(Ordering::Acquire);
        if s.w[W_TICKET].load(Ordering::Relaxed) != want {
            return PaceRead::Lapped;
        }
        let f = w[W_FLAGS];
        let cpu = |i: usize| w[i].checked_sub(1);
        PaceRead::Row(FrameRow {
            frame: w[W_FRAME],
            paced: f & F_PACED != 0,
            deadline: Self::get64(&w, W_DEADLINE),
            first_head: Self::get64(&w, W_FIRST_HEAD),
            head_calls: w[W_HEAD_CALLS],
            sleeps: w[W_SLEEPS],
            start: Self::get64(&w, W_START),
            late: f & F_LATE != 0,
            rebased: f & F_REBASED != 0,
            skipped: w[W_SKIPPED],
            inputs: w[W_INPUTS],
            sup_frame: w[W_SUP_FRAME],
            input: Self::get64(&w, W_INPUT),
            present_begin: Self::get64(&w, W_PRESENT_BEGIN),
            present_end: Self::get64(&w, W_PRESENT_END),
            phase: Phase::from_code(w[W_PHASE]),
            head_cpu: cpu(W_HEAD_CPU),
            input_cpu: cpu(W_INPUT_CPU),
            present_cpu: cpu(W_PRESENT_CPU),
            head_eff: None,
            input_eff: None,
            present_eff: None,
            input_cycles: Self::get64(&w, W_INPUT_CYCLES),
            present_cycles: Self::get64(&w, W_PRESENT_CYCLES),
            glide_req_ppm: w[W_GLIDE_REQ] as i32,
            glide_moved: i64::from(w[W_GLIDE_MOVED] as i32),
            hybrid_margin_us: w[W_HYBRID_MARGIN],
            oversleep_us: w[W_OVERSLEEP].checked_sub(1),
        })
    }

    pub fn reset(&self) {
        for s in &self.slots {
            for w in &s.w {
                w.store(0, Ordering::Relaxed);
            }
        }
        self.cur.store(0, Ordering::Release);
        self.replay_frames.reset();
    }

    pub fn replay_frames(&self) -> &ReplayFramesHandoff {
        &self.replay_frames
    }
}

pub trait PaceClock {
    fn now(&mut self) -> u64;
    fn sleep_us(&mut self, us: u32);
    fn yield_now(&mut self);
    fn cpu(&mut self) -> u32;
    /// 画面の形。`mode = auto`のときフレームごとに1回だけ読む。設置時に読めないと分かったアドレスは読まずに`Screen::Unknown`を返す。
    fn screen(&mut self) -> Screen;
    /// リプレイ再生の速さを決める値。フレームごとに1回だけ読む。設置時に読めないと分かったアドレスは読まずに`None`を返す。
    fn replay_read(&mut self) -> Option<ReplayRead>;
}

/// 時計を読み続けるループの回数の上限。時計が進まなくなってもループから抜けるため。
const SPIN_GUARD: u32 = 20_000_000;

/// リプレイ再生中の速さ（iniの`replay_skip_fps`と`replay_slow_fps`）。
struct ReplayPace {
    /// 速さを変えるかどうか（`Mode::paces_replay`）。`game`と`cycle`では変えない。
    on: bool,
    /// 通常 / Skip / Slowの順のfps。
    fps: [u64; 3],
    /// 今の期限の間隔がどの速さのものか。
    speed: ReplaySpeed,
    /// 前のフレームがリプレイ再生中だったかどうか。再生を出たときにフレーム数を渡すために持つ。
    inside: bool,
    frames: ReplayFrames,
    /// `dev_replay_extra`の値。
    dev_extra: bool,
    /// `replay_extra_updates`で割り切れなかった分。
    carry: u64,
    /// 余分な更新で速くしているフレームかどうか。このとき期限の間隔は通常のままなので`speed`は`Normal`になる。
    extra: bool,
}

impl ReplayPace {
    fn index(s: ReplaySpeed) -> usize {
        match s {
            ReplaySpeed::Normal => 0,
            ReplaySpeed::Skip => 1,
            ReplaySpeed::Slow => 2,
        }
    }
}

/// フレームの進め方を決めてフレームの先頭で期限まで待つ。
/// 期限は1/fps秒おきに並ぶ時刻（格子）。フレームが遅れても並びは変えず、次に来る期限から元のペースに戻る。
pub struct Pacer {
    pace: Pace,
    /// まだ期限を決めていない`pace`。ゲームに任せた後で期限を取り直すときに使う。
    fresh: Pace,
    /// `SPIN_US`をQPCのカウントにした値。`b-hybrid`は`doze`の値を使う。
    spin: u64,
    cycle: Option<Cycle>,
    auto: bool,
    /// `auto`で待つときの待ち方（iniの`wait`）。
    wait: Phase,
    /// `auto`でも`cycle`でもないときの進め方。
    fixed: Phase,
    /// 今のフレームの進め方。`frame`はそのフレームの番号。
    phase: Phase,
    frame: Option<u32>,
    /// `b-hybrid`の寝る長さと余裕（iniの`hybrid_*`）。
    doze: Doze,
    replay: ReplayPace,
}

impl Pacer {
    /// `mode = game`のときとQPFより大きいfpsを刻もうとしたときは`None`。
    pub fn new(qpf: u64, cfg: &PacingIni) -> Option<Pacer> {
        let pace = Pace::new(qpf, cfg.fps)?;
        let (phase, cycle, auto) = match cfg.mode {
            Mode::Game => return None,
            Mode::B => (Phase::B, None, false),
            Mode::BSpin => (Phase::BSpin, None, false),
            Mode::BHybrid => (Phase::BHybrid, None, false),
            Mode::Cycle => {
                let c = Cycle::with_phases(qpf, cfg.cycle_secs, cfg.cycle_phases)?;
                (c.phase(), Some(c), false)
            }
            Mode::Auto => (Phase::Game, None, true),
        };
        glide().reset();
        glide().set_frame_us((1_000_000 / cfg.fps.max(1)) as u32);
        let usable = |f: u64| if pace::can_tick(qpf, f) { f } else { cfg.fps };
        Some(Pacer {
            fresh: pace.clone(),
            pace,
            spin: pace::us_to_ticks_ceil(SPIN_US, qpf),
            cycle,
            auto,
            wait: cfg.wait.phase(),
            fixed: phase,
            phase,
            frame: None,
            doze: Doze::with_params(qpf, &cfg.hybrid),
            replay: ReplayPace {
                on: cfg.mode.paces_replay(),
                // QPFより大きいfpsは刻めないので通常のfpsにする。
                fps: [
                    cfg.fps,
                    usable(cfg.replay_skip_fps),
                    usable(cfg.replay_slow_fps),
                ],
                speed: ReplaySpeed::Normal,
                inside: false,
                frames: ReplayFrames::default(),
                dev_extra: false,
                carry: 0,
                extra: false,
            },
        })
    }

    /// `dev_replay_extra`の値を設定する。設置時に1回だけ呼ぶ。配布バージョンでは呼ばない。
    pub fn set_dev_replay_extra(&mut self, on: bool) {
        self.replay.dev_extra = on;
    }

    #[cfg(test)]
    pub fn pace(&self) -> &Pace {
        &self.pace
    }

    /// フレームで最初に先頭へ来たときに進め方を決めて枠に書く。画面の形もここでだけ読み、フレームの途中では変えない。
    /// ゲームに任せるフレームから移るときは期限を今から取り直す。任せた間に過ぎた期限が何百もあり、取り直さないと最初のフレームが大きく遅れたと記録される。
    /// `b`から`b-spin`のようにこのツールが待つ進め方どうしで替わるときは期限を引き継ぐ。
    /// 戻り値: フレームで最初に来たかどうか
    fn phase_for_frame(&mut self, now: u64, clock: &mut dyn PaceClock, ring: &PaceRing) -> bool {
        let n = ring.completed();
        if self.frame == Some(n) {
            return false;
        }
        self.frame = Some(n);
        let prev = self.phase;
        if let Some(c) = self.cycle.as_mut() {
            self.phase = c.at_frame(now).0;
        } else if self.auto {
            self.phase = pace::auto_phase_with(clock.screen(), self.wait);
        } else {
            self.phase = self.fixed;
        }
        self.replay_for_frame(clock, ring);
        if prev == Phase::Game && self.phase != Phase::Game {
            self.pace = self.fresh.clone();
        }
        ring.on_phase(self.phase);
        true
    }

    /// SkipとSlowの間に実際に使うfps。刻めない値は通常のfpsに置き換えてある。
    pub fn replay_fps(&self) -> (u64, u64) {
        (self.replay.fps[1], self.replay.fps[2])
    }

    /// リプレイ再生の速さを読み、変わったフレームで期限の間隔を変えて今から取り直す。フレームで最初に先頭へ来たときに1回だけ呼ぶ。
    ///
    /// 垂直同期を取るフルスクリーン（`Phase::Game`）ではPresentが垂直同期を待つので期限を早めても速くならない。そのため次のようにする。
    /// - Skip: 期限は通常のままで1回の表示の中でゲームの更新を余分に進める（`REPLAY_EXTRA`）
    /// - Slow: 押している間だけゲームに任せず、このツールが待つ
    fn replay_for_frame(&mut self, clock: &mut dyn PaceClock, ring: &PaceRing) {
        if !self.replay.on {
            return;
        }
        let seen = clock
            .replay_read()
            .and_then(|r| pace::replay_speed(r.global_state, r.cur, r.net_session));
        let Some(mut speed) = seen else {
            self.leave_replay(ring);
            return;
        };
        self.replay.inside = true;
        let mut extra = false;
        if self.phase == Phase::Game {
            if speed == ReplaySpeed::Slow {
                self.phase = self.wait;
            } else {
                extra = speed == ReplaySpeed::Skip;
                speed = ReplaySpeed::Normal;
            }
        } else if self.replay.dev_extra && speed == ReplaySpeed::Skip {
            extra = true;
            speed = ReplaySpeed::Normal;
        }
        self.plan_extra(extra);
        // 余分な更新で速くしたフレームもSkipに数える。
        self.replay
            .frames
            .add(if extra { ReplaySpeed::Skip } else { speed });
        self.set_speed(speed);
    }

    /// 次の表示で余分に進める更新の数を決める。余分に進めるなら更新の走査のcallのフックも要求する。
    fn plan_extra(&mut self, extra: bool) {
        self.replay.extra = extra;
        if !extra {
            self.replay.carry = 0;
            REPLAY_EXTRA.set_planned(0);
            return;
        }
        let n = pace::replay_extra_updates(
            self.replay.fps[1],
            self.replay.fps[0],
            &mut self.replay.carry,
        );
        REPLAY_EXTRA.set_planned(n);
        if self.replay.fps[1] > self.replay.fps[0] {
            REPLAY_EXTRA.request_arm();
        }
    }

    fn set_speed(&mut self, speed: ReplaySpeed) {
        if speed == self.replay.speed {
            return;
        }
        let fps = self.replay.fps[ReplayPace::index(speed)];
        let Some(p) = Pace::new(self.pace.qpf(), fps) else {
            return;
        };
        self.fresh = p.clone();
        self.pace = p;
        self.replay.speed = speed;
    }

    /// リプレイ再生中でないフレームで呼ぶ。再生を出た最初のフレームなら速さを通常に戻し、その再生のフレーム数を本ログへ渡す。
    fn leave_replay(&mut self, ring: &PaceRing) {
        self.plan_extra(false);
        self.set_speed(ReplaySpeed::Normal);
        if !self.replay.inside {
            return;
        }
        self.replay.inside = false;
        let frames = core::mem::take(&mut self.replay.frames);
        if !frames.is_empty() {
            ring.replay_frames().publish(&frames);
        }
    }

    /// フレームの先頭に来るたびに呼ぶ。結果を枠に書く。
    /// 戻り値: `HEAD_RUN`・`HEAD_NOT_YET`（寝るか譲った後）・`HEAD_FALLBACK`（ゲームに任せるフレーム）
    pub fn head(&mut self, clock: &mut dyn PaceClock, ring: &PaceRing) -> u32 {
        let now = clock.now();
        let first = self.phase_for_frame(now, clock, ring);
        if self.phase == Phase::Game {
            // ゲームは期限の前なら`Sleep(0)`してdo_frameから0を返し、また先頭へ来る。どの回でフレームを始めるかはここでは分からない。そのため論理CPUは来るたびに書き直して最後の値を残す。
            ring.on_head_pass(now);
            ring.on_head_cpu(clock.cpu());
            // 期限を持たないフレームではずらせないので要求を捨てる。残すと後で待つフレームに古い要求が効く。
            let dropped = glide().take();
            if dropped != 0 {
                ring.on_glide(dropped, 0);
            }
            return HEAD_FALLBACK;
        }
        // 時刻合わせ: 前のフレームの入力の地点が決めた分だけこのフレームの期限をずらす。変わるのは期限だけで入力を読む順は変わらない。
        // 期限を決める`decide`より前にフレームで最初に来たときに1回だけずらす。寝て戻るたびにずらすとその回数だけずれる。
        if first {
            let ppm = glide().take();
            // 期限がまだないフレーム（フルスクリーンからウィンドウモードへ移った最初のフレームなど）はずらせない。要求だけを枠に書く。
            let mut moved = 0;
            if ppm != 0 && self.pace.grid().is_some() {
                moved = self.pace.nudge(ppm);
                glide().note_applied(ppm, moved);
            }
            if ppm != 0 {
                ring.on_glide(ppm, moved);
            }
        }
        let rebased0 = self.pace.rebased();
        // 期限の直前に時計を読み続ける幅。`b-hybrid`だけiniで変えられる（`hybrid_spin_us`）。
        let spin = if self.phase == Phase::BHybrid {
            self.doze.spin()
        } else {
            self.spin
        };
        let decision = self.pace.decide(now, spin, CHUNK_US);
        let rebased = self.pace.rebased() != rebased0;
        match decision {
            Head::Sleep { deadline, us } => {
                ring.on_head(now, deadline);
                match self.phase {
                    Phase::BSpin => clock.yield_now(),
                    Phase::BHybrid => {
                        // `rest`は時計を読み続ける幅を除いた残り。`Head::Sleep`が来るのは残りがその幅より大きいときなので0にならない。
                        ring.on_hybrid_margin(self.doze.margin_us());
                        let rest = deadline.saturating_sub(now).saturating_sub(spin);
                        match self.doze.choose(rest) {
                            Wait::Sleep { us } => {
                                ring.on_sleep();
                                clock.sleep_us(us);
                                let over = self.doze.woke(us, clock.now().saturating_sub(now));
                                ring.on_oversleep(self.over_us(over));
                            }
                            Wait::Yield => clock.yield_now(),
                        }
                    }
                    // 来るのは`b`だけ（`Game`は上で返している）。寝過ごしは測らない。測ると時計を読む回数が増える。
                    Phase::B | Phase::Game => {
                        ring.on_sleep();
                        clock.sleep_us(us);
                    }
                }
                HEAD_NOT_YET
            }
            Head::Spin { deadline } => {
                ring.on_head(now, deadline);
                let mut t = clock.now();
                let mut guard = 0u32;
                while t < deadline && guard < SPIN_GUARD {
                    core::hint::spin_loop();
                    t = clock.now();
                    guard += 1;
                }
                self.start(t, false, rebased, clock, ring)
            }
            Head::Run { deadline, late } => {
                ring.on_head(now, deadline);
                self.start(now, late, rebased, clock, ring)
            }
        }
    }

    fn over_us(&self, over: u64) -> u32 {
        pace::ticks_to_us_floor(over, self.pace.qpf()).min(u64::from(u32::MAX)) as u32
    }

    #[cfg(test)]
    pub fn doze(&self) -> &Doze {
        &self.doze
    }

    fn start(
        &mut self,
        start: u64,
        late: bool,
        rebased: bool,
        clock: &mut dyn PaceClock,
        ring: &PaceRing,
    ) -> u32 {
        let skipped = self.pace.started(start);
        ring.on_start(start, late, rebased, skipped);
        ring.on_head_cpu(clock.cpu());
        HEAD_RUN
    }
}

/// 書き出しのスレッドの結果。
#[derive(Debug, Clone)]
pub struct WriterTally {
    /// 読んだフレームの数。
    pub rows: u64,
    /// 読む前に上書きされたフレームの数。
    pub lost: u64,
    pub write_failed: bool,
    pub limits: WriterLimits,
    /// `rows`のうち`limits.csv_seconds`を過ぎたのでCSVに書かなかった数。
    pub csv_capped: u64,
    pub report: Report,
}

/// リングバッファを`WRITER_POLL_MS`ごとに読み、`out`に1フレーム1行のCSVを書いて集計する。書き出しのスレッドで走る。
/// `stop`がtrueを返すか`limits.thread_seconds`が過ぎたら残りを読み切ってから返す。
/// `fps`: 集計の基準にするペース / `classes`: 論理CPUごとの効率クラス（設置時に1回だけ読んだ表）
#[allow(clippy::too_many_arguments)] // 呼ぶのは書き出しのスレッドの入口だけなので引数をまとめる型を作らない
pub fn writer_loop(
    ring: &PaceRing,
    pre: &Preamble,
    fps: u64,
    classes: &CpuClasses,
    out: &mut dyn Write,
    stop: &dyn Fn() -> bool,
    sleep_ms: &mut dyn FnMut(u64),
    limits: WriterLimits,
) -> WriterTally {
    let qpf = pre.qpf;
    let csv_polls = limits.csv_seconds * 1_000 / WRITER_POLL_MS;
    let max_polls = limits.thread_seconds * 1_000 / WRITER_POLL_MS;
    let mut sum = Splitter::new(qpf, fps, &pre.eff_classes, pre.mode.fixed_phase());
    // 1行目は実行の条件（`# qpf=… mode=… eff_classes=… cycle_secs=…`）。後から集計する`pacing_sum`が読む。2行目は列の名前。
    let mut ok = writeln!(out, "{}", pace::csv_preamble(pre))
        .and_then(|_| writeln!(out, "{}", pace::CSV_HEADER))
        .is_ok();
    let (mut rows, mut lost, mut csv_capped) = (0u64, 0u64, 0u64);
    let mut next = 0u32;
    let mut prev: Option<FrameRow> = None;
    // `mode = game`では先頭をフックしないので枠に進め方が入っていない。
    let fill_phase = (pre.mode == Mode::Game).then_some(Phase::Game);
    // CSVに書く秒数を過ぎてもリングバッファは止めるまで読み続ける。
    let mut drain = |ok: &mut bool, sum: &mut Splitter, write_csv: bool| {
        let upto = ring.completed();
        while next != upto {
            match ring.read(next) {
                PaceRead::Row(mut r) => {
                    r.head_eff = r.head_cpu.and_then(|c| classes.class_of(c));
                    r.input_eff = r.input_cpu.and_then(|c| classes.class_of(c));
                    r.present_eff = r.present_cpu.and_then(|c| classes.class_of(c));
                    r.phase = r.phase.or(fill_phase);
                    if !write_csv {
                        csv_capped += 1;
                    } else if *ok {
                        *ok = writeln!(out, "{}", r.csv_line(prev.as_ref(), qpf)).is_ok();
                    }
                    if limits.summarize {
                        sum.push(&r);
                    }
                    prev = Some(r);
                    rows += 1;
                }
                PaceRead::Lapped => lost += 1,
                PaceRead::NotYet => break,
            }
            next = next.wrapping_add(1);
        }
        if write_csv && *ok {
            *ok = out.flush().is_ok();
        }
    };
    let mut polls = 0u64;
    while !stop() && polls < max_polls {
        drain(&mut ok, &mut sum, polls < csv_polls);
        sleep_ms(WRITER_POLL_MS);
        polls += 1;
    }
    drain(&mut ok, &mut sum, polls < csv_polls);
    WriterTally {
        rows,
        lost,
        write_failed: !ok,
        limits,
        csv_capped,
        report: sum.finish(),
    }
}

#[derive(Debug, Clone)]
pub struct WriterEnd {
    pub file: String,
    pub tally: WriterTally,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
/// 先頭のフックの状態を使えずゲームに任せた回数。進め方が`game`のフレームは数えない。
pub struct PaceCounters {
    /// フックの中で受けたパニックの数。
    pub fallbacks: u32,
    pub panics: u32,
}

/// `install`と`finish`が使うWin32の処理。本物は`pacing_win::RealPacingHost`。
pub trait PacingHost {
    fn read_ini(&mut self) -> Result<Option<String>, String>;
    fn qpf(&self) -> u64;
    fn head_entry(&self) -> u32;
    fn present_entry(&self) -> u32;
    /// 先頭のフックが使う状態（`Pacer`・待機タイマー・読むアドレス）を用意する。`Err`なら先頭のcallは書かない。
    /// `screen_flag`: 画面の形のアドレス（`OPTION_WINDOWED`）。`mode = auto`で読めるとき以外は0。0なら読まずに`Screen::Unknown`とみなす
    /// `window`: ウィンドウの構造体のアドレス（`WINDOW_ADDR`）。ゲームに任せるフレームでこの回にフレームが始まるかを見る。読めないときは0。0ならそのフレームでは相手の入力を先頭で待たない
    /// 戻り値: 本ログに書く説明
    fn arm_pacer(
        &mut self,
        qpf: u64,
        cfg: &PacingIni,
        screen_flag: u32,
        window: u32,
    ) -> Result<String, String>;
    /// リプレイ再生の速さを決めるアドレスを設定する。`arm_pacer`が成功し、設置時に両方のアドレスを読めたときだけ呼ぶ。呼ばなければ速さは変わらない。
    /// `_state`: グローバル状態（1バイト） / `_cur`: 1Pの入力ワード（2バイト）
    /// 戻り値: 実際に使うSkipとSlowのfps（`Pacer::replay_fps`）。先頭のフックが使う状態に触れなければ`None`
    fn arm_replay_speed(&mut self, _state: u32, _cur: u32) -> Option<(u64, u64)> {
        None
    }
    /// `dev_replay_extra`がtrueのときだけ`arm_replay_speed`が成功した後に呼ぶ。
    fn arm_replay_extra_dev(&mut self) {}
    fn cpu_classes(&mut self) -> Result<CpuClasses, String>;
    /// 記録のリングバッファを空にして書き出しのスレッドを作る。`fps`は集計の基準にするペース。戻り値: 開いたCSVの名前
    fn start_writer(
        &mut self,
        pre: Preamble,
        fps: u64,
        classes: CpuClasses,
    ) -> Result<String, String>;
    /// 書き出しのスレッドを止めて結果を受け取る。作っていなければ`None`。
    fn stop_writer(&mut self) -> Option<Result<WriterEnd, String>>;
    fn set_present_original(&mut self, original: u32);
    /// 先頭の入口が使う飛び先を設定して入口を有効にする。先頭のcallを書く前に呼ぶ。
    fn set_head_targets(&mut self, original: u32, resume: u32, early_exit: u32);
    /// 入力の地点の時刻の記録を始める（`INPUT_STAMP_ON`）。
    fn start_stamps(&mut self);
    fn counters(&self) -> PaceCounters;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Installed {
    /// 何もフックしていない。
    Nothing,
    /// 時刻の記録だけ。待つのはゲーム自身。
    Stamps,
    /// 先頭もフックした。
    Paced,
}

fn row(name: &str) -> Option<&'static SiteDef> {
    PACING_SITES.iter().find(|d| d.name == name)
}

fn verify_row(env: &mut dyn HookEnv, d: &SiteDef) -> Result<(), String> {
    let mut buf = vec![0u8; d.expected.len()];
    if !env.read_code(d.addr, &mut buf) {
        return Err(format!(
            "フック地点 {} 0x{:08X} が読み取り不能",
            d.name, d.addr
        ));
    }
    if buf != d.expected {
        return Err(format!(
            "フック地点 {} 0x{:08X} が不一致 実際 = {} / 期待 = {}",
            d.name,
            d.addr,
            hex_bytes(&buf),
            hex_bytes(d.expected)
        ));
    }
    Ok(())
}

/// 画面の形のアドレスを読めるかどうかを調べ、読めなければ0を返す。
/// 読んだ値は本ログに書くだけで進め方は決めない。設置は花映塚が設定を読み込むより前に走ることがあり、そのときの0はフルスクリーンとは限らない。
fn checked_screen_flag(env: &mut dyn HookEnv, out: &mut dyn Write) -> u32 {
    let mut b = [0u8; 1];
    if !env.read_code(OPTION_WINDOWED, &mut b) {
        let _ = writeln!(
            out,
            "ペース: 画面の形 0x{OPTION_WINDOWED:08X} を読めません。auto は全フレームをゲーム自身の待ちの処理フローへ任せます（game と同じ）。"
        );
        return 0;
    }
    let _ = writeln!(
        detail_out(out),
        "ペース: 画面の形 0x{OPTION_WINDOWED:08X}（設定の +0xB1）は読み取り可能。設置時の値 {}（起動の途中なら設定を読む前の 0 のことがあります。形はフレームごとに読み直します）",
        b[0]
    );
    OPTION_WINDOWED
}

/// ウィンドウの構造体を読めるかどうかを調べ、読めなければ0を返す。ゲームに任せるフレームで先頭が時計の分母`+0x14`と期限`+0x3C`を読むため。
/// 設置時はまだ値が入っていないことがあるので中の値は見ない。
fn checked_window(env: &mut dyn HookEnv, out: &mut dyn Write) -> u32 {
    let mut b = [0u8; WINDOW_SPAN as usize];
    if !env.read_code(WINDOW_ADDR, &mut b) {
        let _ = writeln!(
            out,
            "ペース: ウィンドウの構造体 0x{WINDOW_ADDR:08X} を読めません。ゲーム自身の時計の処理フロー（フルスクリーン）ではフレームの最初に相手の入力ワードを待ちません。"
        );
        return 0;
    }
    WINDOW_ADDR
}

/// リプレイ再生の速さを決める2つのアドレス（グローバル状態の1バイトと1Pの入力ワードの2バイト）を読めるかどうかを調べる。読めなければ`None`を返し、速さは変えない。
/// 設置時はまだ値が入っていないので中の値は見ない。
fn checked_replay_addrs(env: &mut dyn HookEnv, out: &mut dyn Write) -> Option<(u32, u32)> {
    let cur = INPUT_MANAGERS[0] + IM_CUR;
    let (mut state_b, mut cur_b) = ([0u8; 1], [0u8; 2]);
    if !env.read_code(GLOBAL_STATE, &mut state_b) || !env.read_code(cur, &mut cur_b) {
        let _ = writeln!(
            out,
            "ペース: リプレイ再生の速さの判定に使うアドレス 0x{GLOBAL_STATE:08X} / 0x{cur:08X} が読み取り不能。リプレイ再生の速さの変更は無効です。"
        );
        return None;
    }
    Some((GLOBAL_STATE, cur))
}

/// iniの`[pacing]`を読む。戻り値: （設定, 既定の`mode`にした理由）。`mode`が書いてあれば理由は`None`
/// iniがないとき・`[pacing]`がないとき・`mode`がないときは既定（`pace::DEFAULT_MODE`）にする。
/// iniを読めないときと`[pacing]`に誤りがあるときは`Err`にして何もフックしない。誤った設定に気付かないまま既定で動くのを防ぐ。
fn cfg_from_ini(
    read: Result<Option<String>, String>,
) -> Result<(PacingIni, Option<String>), String> {
    let text = match read {
        Ok(Some(t)) => t,
        Ok(None) => {
            return Ok((
                PacingIni::DEFAULT,
                Some("HiganRTool.ini が無い".to_string()),
            ));
        }
        Err(why) => return Err(format!("HiganRTool.ini 読み込み不能（{why}）")),
    };
    let bad = |e: String| format!("ini の [{}] 読み込み不能（{e}）", pace::SECTION);
    let ini = higanr_core::ini::parse(&text).map_err(|e| bad(e.to_string()))?;
    let cfg = pace::mode_from_ini(&ini).map_err(bad)?;
    let why = if !ini.has_section(pace::SECTION) {
        Some(format!("ini に [{}] が無い", pace::SECTION))
    } else if ini.get(pace::SECTION, "mode").is_none() {
        Some(format!("[{}] に mode が無い", pace::SECTION))
    } else {
        None
    };
    Ok((cfg, why))
}

/// 設置の結果。試験のまとめの「フレームのペース」の行に使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaceInstall {
    pub installed: Installed,
    /// iniが求めた`mode`。
    pub requested: Option<Mode>,
    /// 実際に動いている`mode`。
    pub used: Option<Mode>,
}

/// フック地点を全部照合してから書き出しのスレッドを作り、Presentのcall、先頭のcallの順に書く。
/// 先頭の用意か書き込みに失敗したら時刻の記録だけで動く（`Installed::Stamps`）。
pub fn install(
    env: &mut dyn HookEnv,
    host: &mut dyn PacingHost,
    out: &mut dyn Write,
) -> PaceInstall {
    let mut modes = (None, None);
    let installed = install_modes(env, host, out, &mut modes);
    let used = match installed {
        Installed::Nothing => None,
        Installed::Stamps => Some(Mode::Game),
        Installed::Paced => modes.1,
    };
    PaceInstall {
        installed,
        requested: modes.0,
        used,
    }
}

/// `install`の本体。`modes`に（iniが求めた`mode`, 先頭の用意ができたかを見て決めた`mode`）を書く。決まる前に止まれば`None`のまま。
fn install_modes(
    env: &mut dyn HookEnv,
    host: &mut dyn PacingHost,
    out: &mut dyn Write,
    modes: &mut (Option<Mode>, Option<Mode>),
) -> Installed {
    let read = host.read_ini();
    let dev_extra = dev_replay_extra(read.clone(), cfg!(feature = "dist"));
    let cfg = match cfg_from_ini(read) {
        Ok((c, None)) => c,
        Ok((c, Some(why))) => {
            // 既定の`mode`で動いていることとその理由を本ログに残す。
            let _ = writeln!(
                detail_out(out),
                "ペース: {why}ので既定の mode = {}（{} fps）で設置します。ゲーム自身の待ちのままにするなら [{}] に mode = game と書いてください",
                c.mode.name(),
                c.fps,
                pace::SECTION
            );
            c
        }
        Err(e) => {
            let _ = writeln!(out, "ペース: {e}。触りません。");
            return Installed::Nothing;
        }
    };
    let PacingIni {
        mode,
        fps,
        cycle_secs,
        cycle_phases,
        wait,
        vsync: _,
        replay_skip_fps: _,
        replay_slow_fps: _,
        hybrid,
    } = cfg;
    modes.0 = Some(mode);
    let qpf = host.qpf();
    if !pace::can_tick(qpf, fps) {
        let _ = writeln!(
            out,
            "ペース: QPF {qpf} Hz では {fps} fps を刻めません。触りません。"
        );
        return Installed::Nothing;
    }
    let names: &[&str] = match mode {
        Mode::Game => &[PRESENT_SITE],
        Mode::B | Mode::BSpin | Mode::BHybrid | Mode::Cycle | Mode::Auto => &[
            crate::th09_addr::PACING_ENTRY_SITE,
            PACING_HEAD_SITE,
            crate::th09_addr::PACING_SKIPPED_SITE,
            PACING_RESUME_SITE,
            PACING_EARLY_EXIT_SITE,
            PRESENT_SITE,
        ],
    };
    let mut defs = Vec::new();
    for n in names {
        match row(n) {
            Some(d) => defs.push(d),
            None => {
                let _ = writeln!(out, "ペース: 表に {n} の行が無いので触りません。");
                return Installed::Nothing;
            }
        }
    }
    let mut bad = Vec::new();
    for d in &defs {
        if let Err(why) = verify_row(env, d) {
            bad.push(why);
        }
    }
    if !bad.is_empty() {
        let _ = writeln!(
            out,
            "ペース: mode = {} のフック地点 {} 行のうち {} 行が合わないので 1 バイトも書きません。ゲーム自身の待ちのまま動きます（ほかのツールが先に書き換えている見込み）: {}",
            mode.name(),
            defs.len(),
            bad.len(),
            bad.join(" / ")
        );
        return Installed::Nothing;
    }
    let _ = writeln!(
        detail_out(out),
        "ペース: mode = {}、フック地点 {} 行を照合して全部一致（{}）、QPF {qpf} Hz",
        mode.name(),
        defs.len(),
        defs.iter().map(|d| d.name).collect::<Vec<_>>().join(" / ")
    );
    let classes = match host.cpu_classes() {
        Ok(c) if !c.is_empty() => {
            let _ = writeln!(
                detail_out(out),
                "ペース: 効率クラス（GetSystemCpuSetInformation）: {}。大きい方を性能コアとして数えます",
                c.describe()
            );
            c
        }
        Ok(_) => {
            let _ = writeln!(
                detail_out(out),
                "ペース: 効率クラスの表が 0 件です。コアの種類の列は空にします"
            );
            CpuClasses::default()
        }
        Err(why) => {
            let _ = writeln!(
                out,
                "ペース: 効率クラス読み取り不能（{why}）。コアの種類の列は空にします。"
            );
            CpuClasses::default()
        }
    };
    let mut paced = mode.uses_head();
    if paced {
        let screen_flag = if mode == Mode::Auto {
            checked_screen_flag(env, out)
        } else {
            0
        };
        let window = if matches!(mode, Mode::Auto | Mode::Cycle) {
            checked_window(env, out)
        } else {
            0
        };
        match host.arm_pacer(qpf, &cfg, screen_flag, window) {
            Ok(desc) => {
                let _ = writeln!(
                    detail_out(out),
                    "ペース: 先頭の待ちを用意しました（{desc}）"
                );
                if mode.paces_replay()
                    && let Some((state, cur)) = checked_replay_addrs(env, out)
                    && let Some((skip, slow)) = host.arm_replay_speed(state, cur)
                {
                    let _ = writeln!(
                        detail_out(out),
                        "ペース: リプレイ再生の高速 {skip} fps・低速 {slow} fps（Skip・Slow を押している間）"
                    );
                    if dev_extra {
                        host.arm_replay_extra_dev();
                        let _ = writeln!(
                            detail_out(out),
                            "ペース: 開発用の切り替え（[pacing_dev] replay_extra）が有効です。格子の道でも Skip で 1 表示の更新を増やします。"
                        );
                    }
                }
            }
            Err(why) => {
                let _ = writeln!(
                    out,
                    "ペース: フレームの最初の待ちの用意不可（{why}）。{} は書かず時刻のフックだけ付けます。",
                    mode.name()
                );
                paced = false;
            }
        }
    }
    let used_mode = if paced { mode } else { Mode::Game };
    modes.1 = Some(used_mode);
    // 先頭をフックしないときはゲーム自身の60 fpsになる。iniの`fps`は効かない。
    let used_fps = if paced { fps } else { pace::DEFAULT_FPS };
    let pre = Preamble {
        qpf,
        mode: used_mode,
        eff_classes: classes.distinct(),
        cycle_secs: (used_mode == Mode::Cycle).then_some(cycle_secs),
    };
    match host.start_writer(pre, used_fps, classes) {
        Ok(name) => {
            let _ = writeln!(
                detail_out(out),
                "ペース: 1 フレーム 1 行を {name} へ書きます（{} ms ごと）",
                WRITER_POLL_MS
            );
        }
        Err(why) => {
            let _ = writeln!(
                out,
                "ペース: 書き出しのスレッドの作成不能（{why}）。何も書きません。"
            );
            return Installed::Nothing;
        }
    }
    let Some(pdef) = row(PRESENT_SITE) else {
        return Installed::Nothing;
    };
    let entry = host.present_entry();
    let r = hook::install_call_hook_at(env, pdef, entry, &mut |_, original| {
        host.set_present_original(original);
    });
    hook::write_report(out, pdef, &r);
    if !r.written() {
        let _ = writeln!(
            out,
            "ペース: Present の call が書けませんでした。時刻のフックもペースも付けません。"
        );
        return Installed::Nothing;
    }
    host.start_stamps();
    let _ = writeln!(
        detail_out(out),
        "ペース: 時刻のフックを開きました（入力の入口と Present の前後の QPC）"
    );
    if !paced {
        return Installed::Stamps;
    }
    let (Some(hdef), Some(resume), Some(early)) = (
        row(PACING_HEAD_SITE),
        row(PACING_RESUME_SITE),
        row(PACING_EARLY_EXIT_SITE),
    ) else {
        return Installed::Stamps;
    };
    let (resume, early) = (resume.addr, early.addr);
    let entry = host.head_entry();
    let r = hook::install_call_hook_at(env, hdef, entry, &mut |_, original| {
        host.set_head_targets(original, resume, early);
    });
    hook::write_report(out, hdef, &r);
    if !r.written() {
        let _ = writeln!(
            out,
            "ペース: フレームの最初の call を書けませんでした。ゲーム自身のペースのままです（時刻のフックは付いています）。"
        );
        return Installed::Stamps;
    }
    let _ = writeln!(
        detail_out(out),
        "ペース: B を設置しました（期限は QPC の整数で {fps}.000 fps、1 回に最大 {CHUNK_US} µs 寝てメッセージループへ戻し、残り {SPIN_US} µs からは QPC を読み続けます。開始時は fldcw 0x{:04X}。着地 0x{resume:08X} / まだ 0x{early:08X}）",
        crate::th09_addr::GAME_FPU_CW
    );
    match mode {
        Mode::BSpin => {
            let _ = writeln!(
                detail_out(out),
                "ペース: 形は b-spin（B と同じ格子で、残り {SPIN_US} µs より前は寝ずに Sleep(0) で譲ってメッセージループへ戻します。論理コア 1 つを実行し続けます）"
            );
        }
        Mode::BHybrid => {
            let _ = writeln!(
                detail_out(out),
                "ペース: 形は b-hybrid（{}）",
                hybrid_text(&hybrid)
            );
        }
        Mode::Auto => {
            let how = if wait.phase() == Phase::BHybrid {
                format!("b-hybrid —— {}", hybrid_text(&hybrid))
            } else {
                format!("b-spin —— 残り {SPIN_US} µs より前は寝ずに Sleep(0) で譲る")
            };
            let _ = writeln!(
                detail_out(out),
                "ペース: 形は auto（フレームの最初の先頭のフックで画面の形を読み、ウィンドウと垂直同期を取らないフルスクリーンなら wait = {}（{how}）。垂直同期を取るフルスクリーン・読めないときは先頭の入口が元の call 先（ゲーム自身の時計と垂直同期）の処理フローへ任せます。ゲーム自身の処理フローから移るときは格子を設定し直します）",
                wait.name()
            );
        }
        Mode::Cycle => {
            let first = cycle_phases.as_slice()[0].name();
            let _ = writeln!(
                detail_out(out),
                "ペース: 形は cycle（{cycle_secs} 秒ごとに {} → {first} … と入れ替えます。game の区間は先頭の入口が元の call 先（ゲーム自身の時計）の処理フローへ任せます。game から b へ移るときは格子を設定し直します。切り分け用）",
                cycle_phases.text()
            );
            if cycle_phases.as_slice().contains(&Phase::BHybrid) {
                let _ = writeln!(
                    detail_out(out),
                    "ペース: cycle の b-hybrid の区間は {}",
                    hybrid_text(&hybrid)
                );
            }
        }
        Mode::B | Mode::Game => {}
    }
    if fps != pace::DEFAULT_FPS {
        // ゲームの速さが変わる検査用の設定なので普段の対戦で誤って使ったときに分かるよう簡潔なログにも残す。
        let _ = writeln!(
            out,
            "ペース: ★検査用: fps = {fps}（ゲームが {fps}/{} 倍で進む。普段の対戦では使わない）。",
            pace::DEFAULT_FPS
        );
    }
    Installed::Paced
}

fn hybrid_text(p: &HybridParams) -> String {
    format!(
        "B と同じ格子で、残りが {} µs + 余裕より多い間は待機タイマーで 1 回最大 {} µs 寝てメッセージループへ戻し、余裕の間は寝ずに Sleep(0) で譲り、最後の {} µs は QPC を読み続ける。余裕は {} µs から、寝過ごしの山 + {} µs まで広げる（上限 {} µs。山は寝るたびに 1/2^{} 減る）。数値は ini の [pacing] の hybrid_*（★ は既定と違う値）: {}",
        p.spin_us,
        p.chunk_us,
        p.spin_us,
        p.margin_us,
        p.guard_us,
        p.margin_max_us,
        p.decay_shift,
        p.text()
    )
}

/// リプレイ再生のフレーム数と高速再生の集計のうちまだ本ログに書いていない分を`out`に書く。書き出しのスレッドが止まった後に呼ぶ。
fn drain_replay_frames(out: &mut dyn Write) {
    PACE_RING.replay_frames().drain(|f| {
        let _ = writeln!(out, "{}", f.line());
    });
    // Skipを押したまま終わった分。
    if let Some(s) = REPLAY_EXTRA.take_stats() {
        let _ = writeln!(out, "{}", s.line());
    }
}

/// 書き出しのスレッドを止め、集計を本ログに書く。`session::run`が計測の後に呼ぶ。
/// 戻り値: 試験のまとめに使う数。書き出しのスレッドがないときと結果を受け取れなかったときは`None`
pub fn finish(host: &mut dyn PacingHost, out: &mut dyn Write) -> Option<PaceEnd> {
    let end = host.stop_writer()?;
    let c = host.counters();
    match end {
        Err(why) => {
            let _ = writeln!(out, "ペース: 書き出しの終わりを受け取れません（{why}）。");
            None
        }
        Ok(e) => {
            // 集計は詳細なログにだけ書く。パニックか書き出しの失敗があったときは簡潔なログにも残す。
            let out: &mut dyn Write = if c.panics > 0 || e.tally.write_failed {
                out
            } else {
                &mut detail_out(out)
            };
            let _ = writeln!(
                out,
                "==== ペース ====\nペース: {} に {} 行（周回で読めなかった {} 件{}）。フレームの最初にゲーム自身の処理フローへ任せた {} 回、パニック {} 回",
                e.file,
                e.tally.rows.saturating_sub(e.tally.csv_capped),
                e.tally.lost,
                if e.tally.write_failed {
                    "。途中から書けなくなった"
                } else {
                    ""
                },
                c.fallbacks,
                c.panics
            );
            // 簡潔なログでは集計していないので表を書かない。
            if !e.tally.limits.summarize {
                let _ = writeln!(
                    out,
                    "ペース: 集計は詳細なログのときだけ作ります（読んだ行は {} 行）。",
                    e.tally.rows
                );
            } else {
                if e.tally.csv_capped > 0 {
                    let _ = writeln!(
                        out,
                        "ペース: 書き出しを始めて {} 秒の後は CSV に書かず、その後の {} 行は集計にだけ入れました（上の集計は {} 行すべて）。",
                        e.tally.limits.csv_seconds, e.tally.csv_capped, e.tally.rows
                    );
                }
                for l in e.tally.report.lines() {
                    let _ = writeln!(out, "{l}");
                }
            }
            let _ = writeln!(out, "{}", glide().line(host.qpf()));
            drain_replay_frames(&mut detail_out(out));
            Some(PaceEnd {
                rows: e.tally.rows,
                lost: e.tally.lost,
                fallbacks: c.fallbacks,
                panics: c.panics,
                write_failed: e.tally.write_failed,
            })
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::sites::Use;
    use crate::stub::testkit::REAL_HOOK_TESTS;
    use crate::test_code::MapCode;
    use crate::th09_addr::{PACING_ENTRY_SITE, PACING_SKIPPED_SITE};
    use higanr_core::pacing::WaitMode;
    use higanr_core::patch;

    pub(crate) fn lock() -> std::sync::MutexGuard<'static, ()> {
        REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `PACING_SITES`の期待バイト列と`install`が読めるかを調べるアドレスを置いた偽のコード。画面の形は1（ウィンドウ）。
    pub(crate) fn original_code() -> MapCode {
        let mut code = MapCode::new(PACING_SITES, 1, 0x1000_0000);
        code.put(OPTION_WINDOWED, &[1]);
        code.put(GLOBAL_STATE, &[0]);
        code.put(INPUT_MANAGERS[0] + IM_CUR, &[0; 2]);
        code.put(WINDOW_ADDR, &[0; WINDOW_SPAN as usize]);
        code
    }

    pub(crate) const HEAD_ENTRY: u32 = 0x1000_5000;
    pub(crate) const PRESENT_ENTRY: u32 = 0x1000_6000;

    #[derive(Default)]
    pub(crate) struct FakeHost {
        pub ini: Option<String>,
        pub read_fail: bool,
        pub qpf: u64,
        pub arm_fail: bool,
        pub writer_fail: bool,
        pub writer_capped: u64,
        pub writer_extra_rows: u32,
        /// 簡潔なログの書き出しの終わり（CSVの行は0・集計なし）を返す。
        pub writer_brief: bool,
        pub panics: u32,
        pub events: Vec<String>,
        pub present_original: Option<u32>,
        pub head_targets: Option<(u32, u32, u32)>,
        pub stamps: bool,
        pub writer_mode: Option<Mode>,
        pub armed_fps: Option<u64>,
        pub writer_fps: Option<u64>,
        pub armed: Option<PacingIni>,
        pub armed_screen_flag: Option<u32>,
        pub armed_window: Option<u32>,
        pub armed_replay: Option<(u32, u32)>,
        /// `arm_replay_speed`が返す（高速・低速）のfps。`None`なら読んだiniの値。
        pub replay_fps: Option<(u64, u64)>,
        /// `arm_replay_speed`が`None`を返すかどうか。
        pub replay_box_fail: bool,
        /// `arm_replay_extra_dev`が呼ばれたかどうか。
        pub dev_extra_armed: bool,
        pub writer_pre: Option<Preamble>,
        pub writer_classes: Option<CpuClasses>,
        pub classes: Option<CpuClasses>,
        pub setup: std::rc::Rc<core::cell::Cell<u32>>,
    }

    pub(crate) fn hybrid() -> CpuClasses {
        CpuClasses::from_pairs(vec![(0, 1), (1, 1), (2, 1), (3, 1), (4, 0), (5, 0)])
    }

    impl FakeHost {
        pub(crate) fn with_ini(ini: &str) -> FakeHost {
            FakeHost {
                ini: Some(ini.to_string()),
                qpf: 10_000_000,
                classes: Some(hybrid()),
                ..Default::default()
            }
        }
    }

    impl PacingHost for FakeHost {
        fn read_ini(&mut self) -> Result<Option<String>, String> {
            self.events.push("read_ini".into());
            if self.read_fail {
                return Err("合成の失敗".into());
            }
            Ok(self.ini.clone())
        }
        fn qpf(&self) -> u64 {
            self.qpf
        }
        fn head_entry(&self) -> u32 {
            HEAD_ENTRY
        }
        fn present_entry(&self) -> u32 {
            PRESENT_ENTRY
        }
        fn arm_pacer(
            &mut self,
            _qpf: u64,
            cfg: &PacingIni,
            screen_flag: u32,
            window: u32,
        ) -> Result<String, String> {
            self.events.push("arm_pacer".into());
            if self.arm_fail {
                return Err("合成の失敗".into());
            }
            self.armed_fps = Some(cfg.fps);
            self.armed = Some(*cfg);
            self.armed_screen_flag = Some(screen_flag);
            self.armed_window = Some(window);
            Ok("合成のタイマー".into())
        }
        fn arm_replay_extra_dev(&mut self) {
            self.dev_extra_armed = true;
        }
        fn arm_replay_speed(&mut self, state: u32, cur: u32) -> Option<(u64, u64)> {
            self.events.push("arm_replay_speed".into());
            self.armed_replay = Some((state, cur));
            if self.replay_box_fail {
                return None;
            }
            self.replay_fps
                .or(self.armed.map(|c| (c.replay_skip_fps, c.replay_slow_fps)))
        }
        fn cpu_classes(&mut self) -> Result<CpuClasses, String> {
            self.events.push("cpu_classes".into());
            self.classes.clone().ok_or("合成: 表が無い".to_string())
        }
        fn start_writer(
            &mut self,
            pre: Preamble,
            fps: u64,
            classes: CpuClasses,
        ) -> Result<String, String> {
            self.events.push("start_writer".into());
            if self.writer_fail {
                return Err("合成の失敗".into());
            }
            self.writer_mode = Some(pre.mode);
            self.writer_fps = Some(fps);
            self.writer_pre = Some(pre);
            self.writer_classes = Some(classes);
            Ok("synthetic_pacing.csv".into())
        }
        fn stop_writer(&mut self) -> Option<Result<WriterEnd, String>> {
            self.events.push("stop_writer".into());
            let pre = self.writer_pre.clone()?;
            let mut s = Splitter::new(
                self.qpf,
                self.writer_fps.unwrap_or(pace::DEFAULT_FPS),
                &pre.eff_classes,
                pre.mode.fixed_phase(),
            );
            let rows = 1 + u64::from(self.writer_extra_rows) + self.writer_capped;
            let (limits, csv_capped) = if self.writer_brief {
                let limits = WriterLimits {
                    csv_seconds: 0,
                    summarize: false,
                    ..writer_limits(false)
                };
                (limits, rows)
            } else {
                s.push(&FrameRow {
                    frame: 0,
                    present_begin: 5,
                    present_end: 6,
                    ..Default::default()
                });
                for f in 1..=self.writer_extra_rows {
                    s.push(&FrameRow {
                        frame: f,
                        present_begin: 5 + u64::from(f) * 166_667,
                        present_end: 6 + u64::from(f) * 166_667,
                        ..Default::default()
                    });
                }
                (writer_limits(false), self.writer_capped)
            };
            Some(Ok(WriterEnd {
                file: "synthetic_pacing.csv".into(),
                tally: WriterTally {
                    rows,
                    lost: 0,
                    write_failed: false,
                    limits,
                    csv_capped,
                    report: s.finish(),
                },
            }))
        }
        fn set_present_original(&mut self, original: u32) {
            self.events.push("set_present_original".into());
            self.present_original = Some(original);
            self.setup.set(self.setup.get() + 1);
        }
        fn set_head_targets(&mut self, original: u32, resume: u32, early_exit: u32) {
            self.events.push("set_head_targets".into());
            self.head_targets = Some((original, resume, early_exit));
            self.setup.set(self.setup.get() + 1);
        }
        fn start_stamps(&mut self) {
            self.events.push("start_stamps".into());
            self.stamps = true;
        }
        fn counters(&self) -> PaceCounters {
            PaceCounters {
                fallbacks: 0,
                panics: self.panics,
            }
        }
    }

    fn site(name: &str) -> &'static SiteDef {
        row(name).unwrap()
    }

    fn run(code: &mut MapCode, host: &mut FakeHost) -> (Installed, String) {
        code.setup = std::rc::Rc::clone(&host.setup);
        let mut out = Vec::new();
        let r = install(code, host, &mut out).installed;
        (r, String::from_utf8(out).unwrap())
    }

    const INI_GAME: &str = "[pacing]\nmode = game\n";
    const INI_B: &str = "[netplay]\nenable = 0\n[pacing]\nmode = b\n";

    #[test]
    fn game_mode_writes_only_the_present_call() {
        let mut code = original_code();
        let mut host = FakeHost::with_ini(INI_GAME);
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Stamps, "{log}");
        let p = site(PRESENT_SITE);
        assert_eq!(code.writes.len(), 1, "{log}");
        assert_eq!(code.writes[0].0, p.addr + 1, "rel32 の位置");
        let back: [u8; 5] = (0..5)
            .map(|i| code.mem[&(p.addr + i)])
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        assert_eq!(patch::call_target(p.addr, &back), Some(PRESENT_ENTRY));
        assert_eq!(host.present_original, Some(0x0042_DB50));
        assert_eq!(code.setup_at_write, vec![1], "元の飛び先を置く前に書いた");
        assert_eq!(
            host.events,
            vec![
                "read_ini",
                "cpu_classes",
                "start_writer",
                "set_present_original",
                "start_stamps"
            ]
        );
        assert_eq!(host.writer_mode, Some(Mode::Game));
        assert_eq!(
            host.writer_pre,
            Some(Preamble {
                qpf: 10_000_000,
                mode: Mode::Game,
                eff_classes: vec![0, 1],
                cycle_secs: None,
            })
        );
        assert_eq!(host.writer_classes, Some(hybrid()));
        assert!(
            log.contains("ペース: 効率クラス（GetSystemCpuSetInformation）: 論理 CPU 6 個: class 0 が 2 個 / class 1 が 4 個"),
            "{log}"
        );
        assert!(host.head_targets.is_none());
        let h = site(PACING_HEAD_SITE);
        let now: Vec<u8> = (0..5).map(|i| code.mem[&(h.addr + i)]).collect();
        assert_eq!(now, h.expected);
    }

    #[test]
    fn b_mode_writes_present_then_head() {
        let mut code = original_code();
        let mut host = FakeHost::with_ini(INI_B);
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Paced, "{log}");
        let (p, h) = (site(PRESENT_SITE), site(PACING_HEAD_SITE));
        assert_eq!(
            code.writes.iter().map(|w| w.0).collect::<Vec<_>>(),
            vec![p.addr + 1, h.addr + 1]
        );
        assert_eq!(code.setup_at_write, vec![1, 2]);
        let back: [u8; 5] = (0..5)
            .map(|i| code.mem[&(h.addr + i)])
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        assert_eq!(patch::call_target(h.addr, &back), Some(HEAD_ENTRY));
        assert_eq!(
            host.head_targets,
            Some((0x0042_CC90, 0x0042_DC8D, 0x0042_DD81))
        );
        assert_eq!(host.writer_mode, Some(Mode::B));
        assert_eq!(
            host.events,
            vec![
                "read_ini",
                "cpu_classes",
                "arm_pacer",
                "arm_replay_speed",
                "start_writer",
                "set_present_original",
                "start_stamps",
                "set_head_targets"
            ]
        );
        assert!(log.contains("地点 6 行を照合して全部一致"), "{log}");
        assert!(log.contains("ペース: B を設置しました"), "{log}");
        assert_eq!((host.armed_fps, host.writer_fps), (Some(60), Some(60)));
        assert!(log.contains("QPC の整数で 60.000 fps"), "{log}");
        assert!(!log.contains("★検査用"), "{log}");
    }

    const INI_B_240: &str = "[pacing]\nmode = b\nfps = 240\n";

    #[test]
    fn b_mode_passes_the_ini_fps_and_marks_the_log() {
        let mut code = original_code();
        let mut host = FakeHost::with_ini(INI_B_240);
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Paced, "{log}");
        assert_eq!((host.armed_fps, host.writer_fps), (Some(240), Some(240)));
        assert!(log.contains("QPC の整数で 240.000 fps"), "{log}");
        assert!(
            log.contains("ペース: ★検査用: fps = 240（ゲームが 240/60 倍で進む。"),
            "{log}"
        );
        let mut out = Vec::new();
        finish(&mut host, &mut out);
        let fin = String::from_utf8(out).unwrap();
        assert!(fin.contains("ペース 240 fps"), "{fin}");
        for (qpf, want) in [(239u64, Installed::Nothing), (240, Installed::Paced)] {
            let mut code = original_code();
            let mut host = FakeHost {
                qpf,
                ..FakeHost::with_ini(INI_B_240)
            };
            let (r, log) = run(&mut code, &mut host);
            assert_eq!(r, want, "qpf {qpf}: {log}");
            if want == Installed::Nothing {
                assert!(code.writes.is_empty());
                assert!(
                    log.contains("QPF 239 Hz では 240 fps を刻めません"),
                    "{log}"
                );
                assert_eq!(host.events, vec!["read_ini"]);
            }
        }
        let mut code = original_code();
        let mut host = FakeHost {
            arm_fail: true,
            ..FakeHost::with_ini(INI_B_240)
        };
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Stamps, "{log}");
        assert_eq!(
            (host.writer_mode, host.writer_fps),
            (Some(Mode::Game), Some(60))
        );
        assert!(!log.contains("★検査用"), "{log}");
        let mut code = original_code();
        let mut host = FakeHost::with_ini("[pacing]\nmode = game\nfps = 240\n");
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Nothing, "{log}");
        assert!(code.writes.is_empty());
        assert!(
            log.contains("mode = b / b-spin / b-hybrid のときだけ有効です"),
            "{log}"
        );
    }

    /// ほかのツールが先頭のcallを書き換えていたら`b`では何も書かず書き出しのスレッドも作らない。`game`ではPresentだけをフックする。
    /// 書き換えた形は実際に出るもの（callだけの5バイトと後ろのjmpまでの8バイト）。
    #[test]
    fn a_head_rewritten_by_another_tool_writes_nothing() {
        let h = site(PACING_HEAD_SITE).addr;
        let mut call_jmp_a = patch::call_rel32(h, 0x6201_CC80).to_vec();
        call_jmp_a.extend_from_slice(&[0xEB, 0x42, 0x90]);
        let mut call_jmp_b = patch::call_rel32(h, 0x6000_40B0).to_vec();
        call_jmp_b.extend_from_slice(&[0xEB, 0x42, 0x90]);
        // 飛び先は合成のアドレス。形（E8 rel32の5バイト）だけ実物。
        let call_only = patch::call_rel32(h, 0x6000_3F00).to_vec();
        let mut n = 0;
        for (label, bytes) in [
            ("8バイトの形 1", call_jmp_a),
            ("8バイトの形 2", call_jmp_b),
            ("5バイトの形", call_only),
        ] {
            let mut code = original_code();
            code.put(h, &bytes);
            let mut host = FakeHost::with_ini(INI_B);
            let (r, log) = run(&mut code, &mut host);
            assert_eq!(r, Installed::Nothing, "{label}: {log}");
            assert!(code.writes.is_empty(), "{label}: 書いた");
            assert!(
                !host.events.contains(&"start_writer".to_string()),
                "{label}"
            );
            assert!(log.contains("1 バイトも書きません"), "{label}: {log}");
            assert!(log.contains(PACING_HEAD_SITE), "{label}: {log}");
            let mut code = original_code();
            code.put(h, &bytes);
            let mut host = FakeHost::with_ini(INI_GAME);
            let (r, log) = run(&mut code, &mut host);
            assert_eq!(r, Installed::Stamps, "{label}: {log}");
            assert_eq!(code.writes.len(), 1);
            n += 1;
        }
        assert_eq!(n, 3);
        let mut code = original_code();
        let mut host = FakeHost::with_ini(INI_B);
        assert_eq!(run(&mut code, &mut host).0, Installed::Paced);
    }

    #[test]
    fn any_mismatching_row_refuses_the_whole_mode() {
        for name in [
            PACING_ENTRY_SITE,
            PACING_SKIPPED_SITE,
            PACING_RESUME_SITE,
            PACING_EARLY_EXIT_SITE,
            PRESENT_SITE,
        ] {
            let d = site(name);
            let last = d.addr + d.expected.len() as u32 - 1;
            let mut code = original_code();
            code.mem
                .insert(last, d.expected[d.expected.len() - 1] ^ 0x01);
            let mut host = FakeHost::with_ini(INI_B);
            let (r, log) = run(&mut code, &mut host);
            assert_eq!(r, Installed::Nothing, "{name}: {log}");
            assert!(code.writes.is_empty(), "{name}");
            let mut code = original_code();
            code.mem.remove(&last);
            let mut host = FakeHost::with_ini(INI_B);
            let (r, log) = run(&mut code, &mut host);
            assert_eq!(r, Installed::Nothing, "{name}: {log}");
            assert!(log.contains("が読み取り不能"), "{name}: {log}");
        }
        let d = site(PRESENT_SITE);
        let mut code = original_code();
        code.mem.insert(d.addr + 2, 0x00);
        let mut host = FakeHost::with_ini(INI_GAME);
        assert_eq!(run(&mut code, &mut host).0, Installed::Nothing);
        assert!(code.writes.is_empty());
    }

    #[test]
    fn install_reports_requested_and_used_modes() {
        let go = |ini: &str, arm_fail: bool, bad_head: bool| {
            let mut code = original_code();
            if bad_head {
                let h = site(PACING_HEAD_SITE).addr;
                code.put(h, &patch::call_rel32(h, 0x6000_3F00));
            }
            let mut host = FakeHost {
                arm_fail,
                ..FakeHost::with_ini(ini)
            };
            code.setup = std::rc::Rc::clone(&host.setup);
            install(&mut code, &mut host, &mut Vec::new())
        };
        let r = go(INI_GAME, false, false);
        assert_eq!(
            (r.installed, r.requested, r.used),
            (Installed::Stamps, Some(Mode::Game), Some(Mode::Game))
        );
        let r = go(INI_B, false, false);
        assert_eq!(
            (r.installed, r.requested, r.used),
            (Installed::Paced, Some(Mode::B), Some(Mode::B))
        );
        let r = go(INI_B, true, false);
        assert_eq!(
            (r.installed, r.requested, r.used),
            (Installed::Stamps, Some(Mode::B), Some(Mode::Game))
        );
        let r = go(INI_B, false, true);
        assert_eq!(
            (r.installed, r.requested, r.used),
            (Installed::Nothing, Some(Mode::B), None)
        );
        let mut code = original_code();
        code.fail_write_at = Some(site(PACING_HEAD_SITE).addr + 1);
        let mut host = FakeHost::with_ini(INI_B);
        code.setup = std::rc::Rc::clone(&host.setup);
        let r = install(&mut code, &mut host, &mut Vec::new());
        assert_eq!(
            (r.installed, r.requested, r.used),
            (Installed::Stamps, Some(Mode::B), Some(Mode::Game)),
            "先頭の書き込みを断られた"
        );
        let mut code = original_code();
        let mut host = FakeHost {
            read_fail: true,
            ..FakeHost::with_ini(INI_B)
        };
        let r = install(&mut code, &mut host, &mut Vec::new());
        assert_eq!(
            (r.installed, r.requested, r.used),
            (Installed::Nothing, None, None)
        );
    }

    #[test]
    fn missing_pieces_degrade_or_refuse() {
        let mut code = original_code();
        let mut host = FakeHost {
            arm_fail: true,
            ..FakeHost::with_ini(INI_B)
        };
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Stamps, "{log}");
        assert_eq!(code.writes.len(), 1);
        assert_eq!(host.writer_mode, Some(Mode::Game));
        assert!(log.contains("b は書かず時刻のフックだけ付けます"), "{log}");
        let mut code = original_code();
        let mut host = FakeHost {
            writer_fail: true,
            ..FakeHost::with_ini(INI_B)
        };
        assert_eq!(run(&mut code, &mut host).0, Installed::Nothing);
        assert!(code.writes.is_empty());
        for (ini, read_fail, qpf, want) in [
            (
                None,
                true,
                10_000_000,
                "HiganRTool.ini 読み込み不能（合成の失敗）",
            ),
            (
                Some("[pacing]\nmode = c\n"),
                false,
                10_000_000,
                "game / b / b-spin / b-hybrid / cycle / auto のどれか",
            ),
            (
                Some("[pacing]\nmdoe = b-spin\n"),
                false,
                10_000_000,
                "の記法が不適切です",
            ),
            (Some("[pacing]\nmode = b\n"), false, 59, "刻めません"),
            (Some("[netplay]\nenable = 0\n"), false, 59, "刻めません"),
        ] {
            let mut code = original_code();
            let mut host = FakeHost {
                ini: ini.map(str::to_string),
                read_fail,
                qpf,
                ..Default::default()
            };
            let (r, log) = run(&mut code, &mut host);
            assert_eq!(r, Installed::Nothing, "{want}: {log}");
            assert!(code.writes.is_empty());
            assert!(log.contains(want), "{want}: {log}");
            assert_eq!(host.events, vec!["read_ini"], "{want}");
        }
    }

    #[test]
    fn defaults_to_auto_without_the_section_or_the_mode() {
        let (p, h) = (site(PRESENT_SITE), site(PACING_HEAD_SITE));
        let default_line = "で既定の mode = auto（60 fps）で設置します";
        for (ini, why) in [
            (None, "ペース: HiganRTool.ini が無いの"),
            (
                Some("[netplay]\nenable = 0\n"),
                "ペース: ini に [pacing] が無いの",
            ),
            (Some("[pacing]\n"), "ペース: [pacing] に mode が無いの"),
            (
                Some("[pacing]\nfps = 60\n"),
                "ペース: [pacing] に mode が無いの",
            ),
        ] {
            let mut code = original_code();
            let mut host = FakeHost {
                ini: ini.map(str::to_string),
                ..FakeHost::with_ini("")
            };
            let (r, log) = run(&mut code, &mut host);
            assert_eq!(r, Installed::Paced, "{ini:?}: {log}");
            assert!(
                log.contains(&format!("{why}{default_line}")),
                "{ini:?}: {log}"
            );
            assert_eq!(
                code.writes.iter().map(|w| w.0).collect::<Vec<_>>(),
                vec![p.addr + 1, h.addr + 1],
                "{ini:?}"
            );
            let back: [u8; 5] = (0..5)
                .map(|i| code.mem[&(h.addr + i)])
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            assert_eq!(patch::call_target(h.addr, &back), Some(HEAD_ENTRY));
            assert_eq!(host.armed, Some(PacingIni::DEFAULT), "{ini:?}");
            assert_eq!(host.armed.map(|c| (c.mode, c.fps)), Some((Mode::Auto, 60)));
            assert_eq!(host.armed_screen_flag, Some(OPTION_WINDOWED), "{ini:?}");
            assert_eq!(host.armed_window, Some(WINDOW_ADDR), "{ini:?}");
            assert_eq!(
                (host.writer_mode, host.writer_fps),
                (Some(Mode::Auto), Some(60))
            );
            assert!(
                log.contains("ペース: 形は auto（フレームの最初の先頭のフックで画面の形を読み、ウィンドウと垂直同期を取らないフルスクリーンなら wait = passive"),
                "{log}"
            );
            assert!(
                log.contains(
                    "ペース: 画面の形 0x004B3539（設定の +0xB1）は読み取り可能。設置時の値 1"
                ),
                "{log}"
            );
            assert!(!log.contains("★検査用"), "{log}");
        }
        let mut code = original_code();
        let mut host = FakeHost::with_ini("[pacing]\nmode = auto\n");
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Paced, "{log}");
        assert_eq!(host.armed, Some(PacingIni::DEFAULT));
        assert_eq!(host.armed_screen_flag, Some(OPTION_WINDOWED));
        assert!(!log.contains(default_line), "{log}");
        let mut code = original_code();
        code.mem.remove(&OPTION_WINDOWED);
        let mut host = FakeHost::with_ini("");
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Paced, "{log}");
        assert_eq!(host.armed_screen_flag, Some(0));
        assert!(
            log.contains("ペース: 画面の形 0x004B3539 を読めません。auto は全フレームをゲーム自身の待ちの処理フローへ任せます"),
            "{log}"
        );
        let mut code = original_code();
        code.mem.remove(&(WINDOW_ADDR + WINDOW_SPAN - 1));
        let mut host = FakeHost::with_ini("");
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Paced, "{log}");
        assert_eq!(host.armed_window, Some(0));
        assert_eq!(host.armed_screen_flag, Some(OPTION_WINDOWED));
        assert!(
            log.contains("ペース: ウィンドウの構造体 0x004B30B0 を読めません。ゲーム自身の時計の処理フロー（フルスクリーン）ではフレームの最初に相手の入力ワードを待ちません"),
            "{log}"
        );
        for (ini, mode, window) in [
            ("[pacing]\nmode = b\n", Mode::B, 0),
            ("[pacing]\nmode = b-spin\n", Mode::BSpin, 0),
            ("[pacing]\nmode = cycle\n", Mode::Cycle, WINDOW_ADDR),
        ] {
            let mut code = original_code();
            let mut host = FakeHost::with_ini(ini);
            let (r, log) = run(&mut code, &mut host);
            assert_eq!(r, Installed::Paced, "{ini:?}: {log}");
            assert_eq!(host.armed.map(|c| c.mode), Some(mode), "{ini:?}");
            assert_eq!(host.armed_screen_flag, Some(0), "{ini:?}");
            assert_eq!(host.armed_window, Some(window), "{ini:?}");
            assert_eq!(host.writer_mode, Some(mode), "{ini:?}");
            assert!(!log.contains("画面の形"), "{ini:?}: {log}");
            assert!(!log.contains(default_line), "{ini:?}: {log}");
        }
        let mut code = original_code();
        let mut host = FakeHost::with_ini("[netplay]\nenable = 0\n[pacing]\nmode = game\n");
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Stamps, "{log}");
        assert_eq!(
            code.writes.iter().map(|w| w.0).collect::<Vec<_>>(),
            vec![p.addr + 1]
        );
        let now: Vec<u8> = (0..5).map(|i| code.mem[&(h.addr + i)]).collect();
        assert_eq!(now, h.expected);
        assert!(host.armed.is_none() && host.head_targets.is_none());
        assert!(!log.contains(default_line), "{log}");
        let fpu = patch::call_rel32(h.addr, 0x6000_3F00).to_vec();
        for (label, at, bytes) in [
            ("頭", h.addr, fpu),
            ("Present", p.addr + 4, vec![p.expected[4] ^ 0x01]),
        ] {
            for ini in [None, Some("[pacing]\n")] {
                let mut code = original_code();
                code.put(at, &bytes);
                let mut host = FakeHost {
                    ini: ini.map(str::to_string),
                    ..FakeHost::with_ini("")
                };
                let (r, log) = run(&mut code, &mut host);
                assert_eq!(r, Installed::Nothing, "{label} {ini:?}: {log}");
                assert!(code.writes.is_empty(), "{label} {ini:?}: 書いた");
                assert_eq!(host.events, vec!["read_ini"], "{label} {ini:?}");
                assert!(
                    log.contains("ペース: mode = auto のフック地点 6 行のうち 1 行が合わないので 1 バイトも書きません。ゲーム自身の待ちのまま動きます"),
                    "{label} {ini:?}: {log}"
                );
            }
        }
    }

    #[test]
    fn finish_writes_the_summary_only_after_a_writer() {
        let mut host = FakeHost::with_ini(INI_GAME);
        let mut out = Vec::new();
        finish(&mut host, &mut out);
        assert!(out.is_empty());
        let mut code = original_code();
        let _ = run(&mut code, &mut host);
        let mut out = Vec::new();
        finish(&mut host, &mut out);
        let log = String::from_utf8(out).unwrap();
        assert!(log.contains("==== ペース ===="), "{log}");
        assert!(log.contains("synthetic_pacing.csv に 1 行"), "{log}");
        assert!(log.contains("ペースの集計: フレーム 1 件"), "{log}");
        assert!(
            !log.contains("集計にだけ入れました"),
            "上限の後の行が無いのに注が出た:\n{log}"
        );
    }

    #[test]
    fn finish_says_the_rows_after_the_csv_limit_were_summarized_only() {
        let mut host = FakeHost {
            writer_capped: 5,
            ..FakeHost::with_ini(INI_GAME)
        };
        let mut code = original_code();
        let _ = run(&mut code, &mut host);
        let mut out = Vec::new();
        finish(&mut host, &mut out);
        let log = String::from_utf8(out).unwrap();
        assert!(log.contains("synthetic_pacing.csv に 1 行"), "{log}");
        assert!(
            log.contains(
                "書き出しを始めて 1260 秒の後は CSV に書かず、その後の 5 行は集計にだけ入れました（上の集計は 6 行すべて）。"
            ),
            "{log}"
        );
    }

    #[test]
    fn brief_finish_with_a_panic_writes_one_line_instead_of_an_empty_summary() {
        let go = |panics: u32| {
            let mut host = FakeHost {
                panics,
                writer_brief: true,
                writer_extra_rows: 2,
                ..FakeHost::with_ini(INI_GAME)
            };
            let mut code = original_code();
            let _ = run(&mut code, &mut host);
            let mut out = Vec::new();
            let end = crate::log_mode::with_detail(false, || finish(&mut host, &mut out));
            (String::from_utf8(out).unwrap(), end.unwrap())
        };
        let (log, end) = go(1);
        assert!(
            log.contains("synthetic_pacing.csv に 0 行（周回で読めなかった 0 件）"),
            "{log}"
        );
        assert!(log.contains("パニック 1 回"), "{log}");
        assert!(
            log.contains("ペース: 集計は詳細なログのときだけ作ります（読んだ行は 3 行）。"),
            "{log}"
        );
        assert!(!log.contains("ペースの集計"), "空の表を書いた:\n{log}");
        assert!(!log.contains("集計にだけ入れました"), "{log}");
        assert_eq!((end.rows, end.panics), (3, 1));
        let (quiet, end) = go(0);
        assert!(quiet.is_empty(), "{quiet}");
        assert_eq!(end.rows, 3);
    }

    #[test]
    fn current_start_is_the_start_of_the_frame_in_progress() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        assert_eq!(ring.current_start(), 0, "始める前");
        ring.on_start(0x1_2345_6789, false, false, 0);
        assert_eq!(ring.current_start(), 0x1_2345_6789, "上位32ビットも読む");
        ring.on_present_begin(0x1_2345_9999, 0, 0);
        assert_eq!(
            ring.current_start(),
            0x1_2345_6789,
            "Presentの前は変わらない"
        );
        ring.on_present_end(0x1_2345_9999);
        assert_eq!(ring.current_start(), 0, "次のフレームが始まるまで0");
        ring.on_start(0x1_2346_0000, false, false, 0);
        assert_eq!(ring.current_start(), 0x1_2346_0000);
        ring.reset();
    }

    #[test]
    fn ring_keeps_one_frame_per_present() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        assert_eq!(ring.read(0), PaceRead::NotYet);
        ring.on_phase(Phase::B);
        ring.on_head(100, 500);
        ring.on_sleep();
        ring.on_head(300, 500);
        ring.on_start(501, false, false, 0);
        ring.on_head_cpu(0);
        ring.on_glide(-7_654, -1_275);
        ring.on_hybrid_margin(2_000);
        ring.on_hybrid_margin(1_800);
        ring.on_oversleep(0);
        ring.on_oversleep(350);
        ring.on_oversleep(120);
        ring.on_input(600, 42, 5, 7_000);
        ring.on_input(650, 43, 3, 7_500);
        ring.on_present_begin(900, 2, 9_000);
        assert_eq!(ring.read(0), PaceRead::NotYet, "札の前に読めた");
        ring.on_present_end(950);
        ring.on_present_begin(2_000, 1, 0);
        ring.on_present_end(2_100);
        assert_eq!(ring.completed(), 2);
        let PaceRead::Row(r0) = ring.read(0) else {
            panic!("0 が読めない")
        };
        assert_eq!(
            r0,
            FrameRow {
                frame: 0,
                paced: true,
                deadline: 500,
                first_head: 100,
                head_calls: 2,
                sleeps: 1,
                start: 501,
                late: false,
                rebased: false,
                skipped: 0,
                inputs: 2,
                sup_frame: 42,
                input: 600,
                present_begin: 900,
                present_end: 950,
                phase: Some(Phase::B),
                head_cpu: Some(0),
                input_cpu: Some(5),
                present_cpu: Some(2),
                head_eff: None,
                input_eff: None,
                present_eff: None,
                input_cycles: 7_000,
                present_cycles: 9_000,
                glide_req_ppm: -7_654,
                glide_moved: -1_275,
                hybrid_margin_us: 2_000,
                oversleep_us: Some(350),
            }
        );
        let PaceRead::Row(r1) = ring.read(1) else {
            panic!("1 が読めない")
        };
        assert_eq!(
            r1,
            FrameRow {
                frame: 1,
                present_begin: 2_000,
                present_end: 2_100,
                present_cpu: Some(1),
                ..Default::default()
            }
        );
        assert_eq!(ring.read(2), PaceRead::NotYet);
        ring.reset();
    }

    #[test]
    fn ring_reports_lapped_frames() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        for i in 0..(PACE_RING_LEN + 5) {
            if i < PACE_RING_LEN {
                ring.on_input(i as u64 * 10, i, 3, 77);
                ring.on_head(i as u64 * 10, i as u64 * 10);
                ring.on_phase(Phase::BSpin);
                ring.on_head_cpu(4);
                ring.on_glide(9_000, 1_500);
                ring.on_hybrid_margin(2_000);
                ring.on_oversleep(400);
                ring.on_present_begin(i as u64 * 10 + 1, 5, 88);
            } else {
                ring.on_present_begin(i as u64 * 10 + 1, 0, 0);
            }
            ring.on_present_end(i as u64 * 10 + 2);
        }
        assert_eq!(ring.read(0), PaceRead::Lapped);
        assert_eq!(ring.read(4), PaceRead::Lapped);
        assert_eq!(ring.read(5), PaceRead::Lapped);
        assert!(matches!(ring.read(6), PaceRead::Row(r) if r.frame == 6 && r.present_begin == 61));
        let last = PACE_RING_LEN + 4;
        let PaceRead::Row(r) = ring.read(last) else {
            panic!("最後のフレームが読めない")
        };
        assert_eq!(r.frame, last);
        assert_eq!(
            (
                r.inputs,
                r.input,
                r.sup_frame,
                r.paced,
                r.deadline,
                r.head_calls
            ),
            (0, 0, 0, false, 0, 0),
            "前の周の値が残った: {r:?}"
        );
        assert_eq!(
            (r.phase, r.head_cpu, r.input_cpu, r.input_cycles),
            (None, None, None, 0),
            "足した語に前の周の値が残った: {r:?}"
        );
        assert_eq!(
            (r.hybrid_margin_us, r.oversleep_us),
            (0, None),
            "b-hybrid の 2 語に前の周の値が残った: {r:?}"
        );
        assert_eq!(
            (r.glide_req_ppm, r.glide_moved),
            (0, 0),
            "寄せの語に前の周の値が残った: {r:?}"
        );
        ring.reset();
    }

    #[test]
    fn writer_loop_with_zero_csv_seconds_only_tallies() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        for i in 0..5u64 {
            ring.on_input(1_000_000 + i * 166_667, i as u32, 1, 500_000_000 + i);
            ring.on_present_begin(1_030_000 + i * 166_667, 4, 511_100_000 + i);
            ring.on_present_end(1_031_000 + i * 166_667);
        }
        let mut buf = Vec::new();
        let pre = Preamble {
            eff_classes: hybrid().distinct(),
            ..Preamble::new(10_000_000, Mode::Game)
        };
        let t = writer_loop(
            ring,
            &pre,
            pace::DEFAULT_FPS,
            &hybrid(),
            &mut buf,
            &|| true,
            &mut |_| {},
            WriterLimits {
                csv_seconds: 0,
                thread_seconds: 10,
                summarize: true,
            },
        );
        let text = String::from_utf8(buf).unwrap();
        assert_eq!(text.lines().count(), 2, "見出しの 2 行だけ: {text}");
        assert_eq!((t.rows, t.csv_capped), (5, 5));
        assert_eq!(t.report.all.rows, 5);
    }

    #[test]
    fn writer_loop_without_summarize_counts_the_same_rows_but_keeps_none() {
        let _g = lock();
        let ring = &PACE_RING;
        let frames = u64::from(PACE_RING_LEN) + 3;
        let frame = |i: u64| {
            ring.on_present_begin(i * 166_667 + 1, 0, 0);
            ring.on_present_end(i * 166_667 + 2);
        };
        let go = |summarize: bool| {
            ring.reset();
            (0..frames).for_each(frame);
            let sleeps = core::cell::Cell::new(0u64);
            let t = writer_loop(
                ring,
                &Preamble::new(10_000_000, Mode::B),
                60,
                &CpuClasses::default(),
                &mut std::io::sink(),
                &|| sleeps.get() >= 3,
                &mut |_| {
                    frame(frames + sleeps.get());
                    sleeps.set(sleeps.get() + 1);
                },
                WriterLimits {
                    csv_seconds: 0,
                    thread_seconds: 10,
                    summarize,
                },
            );
            (t, sleeps.get())
        };
        let (detail, detail_sleeps) = go(true);
        let (brief, brief_sleeps) = go(false);
        assert_eq!(detail.report.all.rows as u64, detail.rows);
        assert_eq!(brief.report.all.rows, 0, "集計にためた");
        assert!(brief.report.by_phase.is_empty() && brief.report.by_core.is_empty());
        assert_eq!((brief.rows, brief.lost), (u64::from(PACE_RING_LEN) + 2, 4));
        assert_eq!(
            (brief.rows, brief.lost, brief.csv_capped),
            (detail.rows, detail.lost, detail.csv_capped)
        );
        assert_eq!((brief_sleeps, detail_sleeps), (3, 3));
        ring.reset();
    }

    #[test]
    fn writer_loop_writes_every_completed_frame() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let qpf = 10_000_000;
        for i in 0..5u64 {
            if i == 2 {
                ring.on_glide(-10_000, -1_667);
            }
            ring.on_input(1_000_000 + i * 166_667, i as u32, 1, 500_000_000 + i);
            ring.on_present_begin(1_030_000 + i * 166_667, 4, 511_100_000 + i);
            ring.on_present_end(1_031_000 + i * 166_667);
        }
        let mut buf = Vec::new();
        let polls = core::cell::Cell::new(0u32);
        let mut sleeps = Vec::new();
        let pre = Preamble {
            eff_classes: hybrid().distinct(),
            ..Preamble::new(qpf, Mode::Game)
        };
        let t = writer_loop(
            ring,
            &pre,
            pace::DEFAULT_FPS,
            &hybrid(),
            &mut buf,
            &|| polls.get() >= 1,
            &mut |ms| {
                sleeps.push(ms);
                polls.set(polls.get() + 1);
                for i in 5..7u64 {
                    ring.on_present_begin(1_030_000 + i * 166_667, 9, 0);
                    ring.on_present_end(1_031_000 + i * 166_667);
                }
            },
            WriterLimits {
                csv_seconds: 10,
                thread_seconds: 10,
                summarize: true,
            },
        );
        let text = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "# qpf=10000000 mode=game eff_classes=0,1");
        assert_eq!(lines[1], pace::CSV_HEADER);
        assert_eq!(lines.len(), 2 + 7, "{text}");
        assert_eq!((t.rows, t.lost, t.write_failed), (7, 0, false));
        assert_eq!(sleeps, vec![WRITER_POLL_MS]);
        let all = &t.report.all;
        assert_eq!(all.rows, 7);
        assert_eq!(all.no_input, 2);
        assert_eq!(all.input_to_present.unwrap().p50, 30_000);
        assert!(
            lines[2].ends_with(",game,,,1,1,4,0,500000000,511100000,11100000,3700,0,0.0,0,,"),
            "{}",
            lines[2]
        );
        assert!(
            lines[4].ends_with(",3700,-10000,-166.7,0,,1"),
            "{}",
            lines[4]
        );
        assert!(lines[3].ends_with(",3700,0,0.0,0,,1"), "{}", lines[3]);
        assert!(lines[5].ends_with(",3700,0,0.0,0,,1"), "{}", lines[5]);
        assert!(lines[8].contains(",game,,,,,9,,"), "{}", lines[8]);
        assert_eq!(
            lines[8].split(',').count(),
            pace::CSV_HEADER.split(',').count()
        );
        assert_eq!(all.kinds, [0, 0, 5, 0, 2]);
        assert_eq!(t.report.phase(Phase::Game).unwrap().rows, 7);
        let back: Vec<FrameRow> = lines
            .iter()
            .filter_map(|l| FrameRow::parse_csv(l).ok().flatten())
            .collect();
        assert_eq!(back.len(), 7);
        assert_eq!(back[6].frame, 6);
        assert_eq!((back[2].glide_req_ppm, back[2].glide_moved), (-10_000, 0));
        let back_at: Vec<FrameRow> = lines
            .iter()
            .filter_map(|l| FrameRow::parse_csv_at(l, qpf).ok().flatten())
            .collect();
        assert_eq!(
            (back_at[2].glide_req_ppm, back_at[2].glide_moved),
            (-10_000, -1_667)
        );
        assert_eq!(all.glide.nonzero, 1, "集計に寄せの要求が届いていない");
        ring.reset();
        for i in 0..(PACE_RING_LEN + 3) as u64 {
            ring.on_present_begin(i * 10 + 1, 0, 0);
            ring.on_present_end(i * 10 + 2);
        }
        let t = writer_loop(
            ring,
            &Preamble::new(qpf, Mode::B),
            240,
            &CpuClasses::default(),
            &mut Vec::new(),
            &|| true,
            &mut |_| {},
            WriterLimits {
                csv_seconds: 1_260,
                thread_seconds: 0,
                summarize: true,
            },
        );
        assert_eq!((t.rows, t.lost), (PACE_RING_LEN as u64 - 1, 4));
        assert_eq!(t.rows + t.lost, (PACE_RING_LEN + 3) as u64);
        assert_eq!(t.report.all.target_fps, 240);
        ring.reset();
    }

    /// 偽の時計（10 MHz。1 µs = 10カウント）。`now`を読むと`step`、寝ると頼んだ長さ + `overshoot`、譲ると5 µs進む。
    struct FakeClock {
        now: u64,
        step: u64,
        slept: Vec<u32>,
        yields: u32,
        cpu: u32,
        overshoot: u64,
        screen: Screen,
        screen_reads: u32,
        replay: Option<ReplayRead>,
        replay_reads: u32,
    }

    impl FakeClock {
        fn at(now: u64, step: u64) -> FakeClock {
            FakeClock {
                now,
                step,
                slept: Vec::new(),
                yields: 0,
                cpu: 3,
                overshoot: 700,
                screen: Screen::Unknown,
                screen_reads: 0,
                replay: None,
                replay_reads: 0,
            }
        }
    }

    impl PaceClock for FakeClock {
        fn now(&mut self) -> u64 {
            let t = self.now;
            self.now += self.step;
            t
        }
        fn sleep_us(&mut self, us: u32) {
            self.slept.push(us);
            self.now += us as u64 * 10 + self.overshoot; // 起床の遅れ（既定70 µs）
        }
        fn yield_now(&mut self) {
            self.yields += 1;
            self.now += 50;
        }
        fn cpu(&mut self) -> u32 {
            self.cpu
        }
        fn screen(&mut self) -> Screen {
            self.screen_reads += 1;
            self.screen
        }
        fn replay_read(&mut self) -> Option<ReplayRead> {
            self.replay_reads += 1;
            self.replay
        }
    }

    fn cfg(mode: Mode) -> PacingIni {
        PacingIni {
            mode,
            fps: pace::DEFAULT_FPS,
            cycle_secs: pace::DEFAULT_CYCLE_SECS,
            ..PacingIni::DEFAULT
        }
    }

    #[test]
    fn head_sleeps_in_chunks_and_starts_at_the_deadline() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let qpf = 10_000_000;
        let mut p = Pacer::new(qpf, &cfg(Mode::B)).unwrap();
        let mut c = FakeClock::at(1_000_000, 3);
        assert_eq!(p.head(&mut c, ring), HEAD_RUN);
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
        let d1 = p.pace().grid().unwrap().at(1);
        c.now += 50_000;
        let mut codes = Vec::new();
        loop {
            let r = p.head(&mut c, ring);
            codes.push(r);
            if r == HEAD_RUN {
                break;
            }
            assert!(codes.len() < 100, "始まらない");
        }
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
        assert!(codes[..codes.len() - 1].iter().all(|&r| r == HEAD_NOT_YET));
        assert!(
            c.slept.iter().all(|us| (1..=CHUNK_US).contains(us)),
            "{:?}",
            c.slept
        );
        let PaceRead::Row(r) = ring.read(1) else {
            panic!()
        };
        assert_eq!(r.deadline, d1);
        assert!(r.start >= d1, "期限の前に始めた");
        assert!(
            r.start - d1 < 10,
            "回し読みの後の遅れ {} カウント",
            r.start - d1
        );
        assert_eq!(r.head_calls as usize, codes.len());
        assert_eq!(r.sleeps as usize, c.slept.len());
        assert_eq!(r.sleeps, 10, "{:?}", c.slept);
        assert_eq!(codes.len(), 11);
        assert!(!r.late && r.paced);
        c.now = p.pace().grid().unwrap().at(2) + 100_000;
        let slept = c.slept.len();
        assert_eq!(p.head(&mut c, ring), HEAD_RUN);
        assert_eq!(c.slept.len(), slept, "遅れているのに寝た");
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
        let PaceRead::Row(r) = ring.read(2) else {
            panic!()
        };
        assert!(r.late && r.head_calls == 1 && r.sleeps == 0);
        ring.reset();
    }

    #[test]
    fn glide_request_moves_the_deadline_once_per_frame_before_the_decision() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let qpf = 10_000_000;
        let mut p = Pacer::new(qpf, &cfg(Mode::B)).unwrap();
        assert_eq!(glide().frame_us(), 16_666, "ペースから決まる 1 周期（µs）");
        let mut c = FakeClock::at(1_000_000, 3);
        assert_eq!(p.head(&mut c, ring), HEAD_RUN);
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
        let before = p.pace().grid().unwrap().at(1);
        glide().request(10_000);
        c.now += 50_000;
        let mut heads = 0;
        loop {
            heads += 1;
            if p.head(&mut c, ring) == HEAD_RUN {
                break;
            }
        }
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
        assert!(heads >= 5, "寝て戻る先頭が複数ある実行でない: {heads}");
        let PaceRead::Row(r) = ring.read(1) else {
            panic!()
        };
        assert_eq!(
            r.deadline,
            before + 1_666,
            "期限が 1 回だけ 1,666 カウント遅れる"
        );
        assert!(!r.late, "寄せで遅れて始めた扱いになった");
        assert_eq!(
            (r.glide_req_ppm, r.glide_moved),
            (10_000, 1_666),
            "枠 1 の寄せの記録"
        );
        let PaceRead::Row(r0) = ring.read(0) else {
            panic!()
        };
        assert_eq!(
            (r0.glide_req_ppm, r0.glide_moved),
            (0, 0),
            "要求の無い枠 0 に値が載った"
        );
        assert_eq!(glide().take(), 0, "読んだ要求が残っている");
        let d2 = p.pace().grid().unwrap().at(2);
        c.now += 50_000;
        while p.head(&mut c, ring) != HEAD_RUN {}
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
        let PaceRead::Row(r) = ring.read(2) else {
            panic!()
        };
        assert_eq!(r.deadline, d2, "要求が無いのに期限が動いた");
        assert_eq!(
            (r.glide_req_ppm, r.glide_moved),
            (0, 0),
            "要求が無い枠に前の枠の値が持ち越された"
        );
        glide().request(-4_000);
        let d3 = p.pace().grid().unwrap().at(3);
        c.now += 50_000;
        while p.head(&mut c, ring) != HEAD_RUN {}
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
        let PaceRead::Row(r) = ring.read(3) else {
            panic!()
        };
        assert_eq!(
            r.deadline,
            d3 - 665,
            "-4,000 ppm = 666.67 カウントに、前の端数 +0.67 を足して 0 へ丸めた 665 カウント早める"
        );
        assert_eq!(
            (r.glide_req_ppm, r.glide_moved),
            (-4_000, -665),
            "負の要求と動かした量が符号つきで載る"
        );
        let l = glide().line(qpf);
        assert!(l.contains("寄せた枠 2 回"), "{l}");
        assert!(l.contains("寄せ幅の最大 10000 ppm"), "{l}");
        assert!(
            l.contains("絶対値の合計 0.2 ms") && l.contains("正味 +0.1 ms"),
            "{l}"
        );
        ring.reset();
    }

    #[test]
    fn glide_request_is_dropped_in_the_game_phase_not_kept_for_later() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let qpf = 10_000_000;
        let mut p = Pacer::new(qpf, &cfg(Mode::Auto)).unwrap();
        let mut c = FakeClock::at(1_000_000, 3);
        c.screen = Screen::Fullscreen;
        glide().request(8_000);
        assert_eq!(p.head(&mut c, ring), HEAD_FALLBACK);
        assert_eq!(glide().take(), 0, "ゲーム自身の区間で要求を溜めた");
        assert!(
            p.pace().grid().is_none(),
            "格子を持たない区間で格子ができた"
        );
        let l = glide().line(qpf);
        assert!(l.contains("寄せた枠 0 回"), "{l}");
        ring.on_present_begin(c.now() + 10, 0, 0);
        ring.on_present_end(c.now() + 20);
        let PaceRead::Row(r) = ring.read(0) else {
            panic!()
        };
        assert_eq!(
            (r.glide_req_ppm, r.glide_moved),
            (8_000, 0),
            "ゲーム自身の区間で捨てた要求の記録"
        );
        c.screen = Screen::Windowed;
        glide().request(8_000);
        assert_ne!(
            p.head(&mut c, ring),
            HEAD_FALLBACK,
            "ウィンドウモードの区間へ移っていない"
        );
        let l = glide().line(qpf);
        assert!(l.contains("寄せ幅が 0 でなかった枠は 0 回"), "{l}");
        ring.on_present_begin(c.now() + 30, 0, 0);
        ring.on_present_end(c.now() + 40);
        let PaceRead::Row(r) = ring.read(1) else {
            panic!()
        };
        assert_eq!(
            (r.glide_req_ppm, r.glide_moved),
            (8_000, 0),
            "格子が無い枠の記録"
        );
        ring.reset();
    }

    /// 1フレームを進める。どのフレームも作業2 msの後に入力とPresentを記録する。
    /// ゲームに任せるフレーム（`HEAD_FALLBACK`）では先頭が待たないのでこの関数が時計を1/60秒まで進める。
    fn run_one(p: &mut Pacer, c: &mut FakeClock, ring: &PaceRing, n: u32) {
        let mut calls = 0;
        let code = loop {
            let r = p.head(c, ring);
            calls += 1;
            assert!(calls < 100_000, "{n}: 始まらない");
            if r != HEAD_NOT_YET {
                break r;
            }
        };
        c.now += 20_000;
        ring.on_input(c.now, n, c.cpu, 1_000 + n as u64);
        ring.on_present_begin(c.now + 3_000, c.cpu, 2_000 + n as u64);
        ring.on_present_end(c.now + 3_500);
        if code == HEAD_FALLBACK {
            c.now += 166_667 - 20_000;
        }
    }

    fn run_frames(p: &mut Pacer, c: &mut FakeClock, ring: &PaceRing, frames: u32) -> Vec<FrameRow> {
        for n in 0..frames {
            run_one(p, c, ring, n);
        }
        (0..frames)
            .map(|n| match ring.read(n) {
                PaceRead::Row(r) => r,
                other => panic!("{n}: {other:?}"),
            })
            .collect()
    }

    #[test]
    fn cycle_pacer_switches_phases_at_frame_boundaries() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let qpf = 10_000_000;
        let mut p = Pacer::new(
            qpf,
            &PacingIni {
                cycle_secs: 1,
                ..cfg(Mode::Cycle)
            },
        )
        .unwrap();
        let mut c = FakeClock::at(1_000_000_000, 3);
        c.cpu = 7;
        let rows = run_frames(&mut p, &mut c, ring, 300);
        let mut blocks: Vec<(Phase, usize, usize)> = Vec::new();
        for (i, r) in rows.iter().enumerate() {
            let ph = r.phase.expect("札が無い");
            match blocks.last_mut() {
                Some(b) if b.0 == ph => b.2 = i,
                _ => blocks.push((ph, i, i)),
            }
        }
        let order: Vec<Phase> = blocks.iter().map(|b| b.0).collect();
        assert_eq!(
            &order[..5],
            &[Phase::Game, Phase::B, Phase::BSpin, Phase::Game, Phase::B],
            "{blocks:?}"
        );
        for b in &blocks[..4] {
            let len = b.2 - b.1 + 1;
            assert!((58..=62).contains(&len), "区間の長さ {len}: {blocks:?}");
        }
        let (b0, bs0) = (blocks[1].1, blocks[2].1);
        for r in &rows[..b0] {
            assert!(
                !r.paced && r.sleeps == 0 && r.head_calls == 1,
                "game: {r:?}"
            );
            assert_eq!(r.head_cpu, Some(7));
        }
        for i in [b0, blocks[4].1] {
            let first_b = &rows[i];
            assert!(first_b.paced && !first_b.late, "{i}: {first_b:?}");
            assert_eq!(first_b.skipped, 0, "{i}: 格子を置き直していない");
            assert_eq!(first_b.start, first_b.deadline, "{i}");
        }
        for r in &rows[b0 + 1..bs0] {
            assert!(r.paced && r.sleeps > 0 && !r.late, "b: {r:?}");
            assert_eq!(r.head_cpu, Some(7));
        }
        let (last_b, first_bs) = (&rows[bs0 - 1], &rows[bs0]);
        let step = first_bs.deadline - last_b.deadline;
        assert!(
            step == 166_666 || step == 166_667,
            "b → b-spin で格子が変わった: {step}"
        );
        for r in &rows[bs0..blocks[2].2 + 1] {
            assert!(
                r.paced && r.sleeps == 0 && r.head_calls > 1,
                "b-spin: {r:?}"
            );
        }
        assert!(c.yields > 0);
        for r in &rows[blocks[3].1..blocks[3].2 + 1] {
            assert!(!r.paced, "{r:?}");
        }
        ring.reset();
    }

    #[test]
    fn cycle_phase_does_not_change_inside_a_frame() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let qpf = 10_000_000;
        let mut p = Pacer::new(
            qpf,
            &PacingIni {
                cycle_secs: 1,
                ..cfg(Mode::Cycle)
            },
        )
        .unwrap();
        let mut c = FakeClock::at(0, 3);
        let rows = run_frames(&mut p, &mut c, ring, 62);
        let b0 = rows.iter().position(|r| r.phase == Some(Phase::B)).unwrap();
        let boundary = rows[b0].first_head + qpf;
        let mut n = rows.len() as u32;
        while p.pace().clone().deadline(c.now) < boundary {
            run_one(&mut p, &mut c, ring, n);
            n += 1;
            assert!(n < 200, "期限が境目に届かない");
        }
        assert_eq!(p.pace().clone().deadline(c.now), boundary);
        c.now = boundary - 15_000;
        c.overshoot = 30_000;
        let mut codes = Vec::new();
        loop {
            let r = p.head(&mut c, ring);
            codes.push(r);
            if r == HEAD_RUN {
                break;
            }
            assert!(codes.len() < 1_000);
        }
        c.overshoot = 700;
        assert_eq!(codes, vec![HEAD_NOT_YET, HEAD_RUN]);
        assert!(c.now > boundary, "区間の境目をまたいでいない");
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
        let PaceRead::Row(r) = ring.read(n) else {
            panic!()
        };
        assert_eq!(r.phase, Some(Phase::B), "{r:?}");
        assert!(r.sleeps == 1 && r.late, "{r:?}");
        assert_eq!(c.yields, 0);
        let _ = p.head(&mut c, ring);
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
        let PaceRead::Row(r) = ring.read(n + 1) else {
            panic!()
        };
        assert_eq!(r.phase, Some(Phase::BSpin));
        ring.reset();
    }

    #[test]
    fn auto_pacer_follows_the_screen_each_frame() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let spin = PacingIni {
            wait: WaitMode::Active,
            ..cfg(Mode::Auto)
        };
        let mut p = Pacer::new(10_000_000, &spin).unwrap();
        let mut c = FakeClock::at(1_000_000_000, 3);
        let read = |n: u32| match ring.read(n) {
            PaceRead::Row(r) => r,
            other => panic!("{n}: {other:?}"),
        };
        let plan = |n: u32| match n {
            0..30 => Screen::Fullscreen,
            30..40 => Screen::Unknown,
            40..100 => Screen::Windowed,
            _ => Screen::Fullscreen,
        };
        let mut heads_in_windowed = 0u32;
        for n in 0..110 {
            c.screen = plan(n);
            let before = c.screen_reads;
            run_one(&mut p, &mut c, ring, n);
            assert_eq!(c.screen_reads - before, 1, "{n}: 1 フレームに 1 回だけ読む");
            let r = read(n);
            heads_in_windowed += if plan(n) == Screen::Windowed {
                r.head_calls
            } else {
                0
            };
        }
        for n in (0..40).chain(100..110) {
            let r = read(n);
            assert_eq!(r.phase, Some(Phase::Game), "{n}: {r:?}");
            assert!(!r.paced && r.sleeps == 0 && r.head_calls == 1, "{n}: {r:?}");
        }
        let first = read(40);
        assert_eq!(first.phase, Some(Phase::BSpin), "{first:?}");
        assert!(
            first.paced && !first.late && first.skipped == 0,
            "{first:?}"
        );
        assert_eq!(first.start, first.deadline);
        for n in 41..100 {
            let r = read(n);
            assert_eq!(r.phase, Some(Phase::BSpin), "{n}: {r:?}");
            assert!(
                r.paced && r.sleeps == 0 && r.head_calls > 1 && !r.late,
                "{n}: {r:?}"
            );
        }
        assert!(
            c.slept.is_empty(),
            "ウィンドウモードで待機タイマーを使った: {:?}",
            c.slept
        );
        assert!(c.yields > 0 && heads_in_windowed > 60);
        ring.reset();
    }

    #[test]
    fn b_spin_and_cycle_write_the_head_and_tell_the_writer() {
        for (ini, mode, secs, line) in [
            (
                "[pacing]\nmode = b-spin\n",
                Mode::BSpin,
                None,
                "ペース: 形は b-spin（B と同じ格子で",
            ),
            (
                "[pacing]\nmode = cycle\ncycle_secs = 45\n",
                Mode::Cycle,
                Some(45u64),
                "ペース: 形は cycle（45 秒ごとに game → b → b-spin → game",
            ),
        ] {
            let mut code = original_code();
            let mut host = FakeHost::with_ini(ini);
            let (r, log) = run(&mut code, &mut host);
            assert_eq!(r, Installed::Paced, "{log}");
            let (p, h) = (site(PRESENT_SITE), site(PACING_HEAD_SITE));
            assert_eq!(
                code.writes.iter().map(|w| w.0).collect::<Vec<_>>(),
                vec![p.addr + 1, h.addr + 1]
            );
            assert!(log.contains("地点 6 行を照合して全部一致"), "{log}");
            assert_eq!(host.armed.map(|c| c.mode), Some(mode));
            assert_eq!(
                host.armed.map(|c| c.cycle_secs),
                Some(secs.unwrap_or(pace::DEFAULT_CYCLE_SECS))
            );
            let pre = host.writer_pre.clone().unwrap();
            assert_eq!((pre.mode, pre.cycle_secs), (mode, secs));
            assert_eq!(pre.eff_classes, vec![0, 1]);
            assert!(log.contains(line), "{log}");
            let mut code = original_code();
            let mut host = FakeHost {
                arm_fail: true,
                ..FakeHost::with_ini(ini)
            };
            let (r, log) = run(&mut code, &mut host);
            assert_eq!(r, Installed::Stamps, "{log}");
            let pre = host.writer_pre.clone().unwrap();
            assert_eq!((pre.mode, pre.cycle_secs), (Mode::Game, None));
            assert!(!log.contains("ペース: 形は"), "{log}");
        }
    }

    /// b-hybridの先頭（偽の時計。寝過ごしは既定の70 µs）。
    #[test]
    fn b_hybrid_head_sleeps_then_yields_then_spins() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let qpf = 10_000_000;
        let mut p = Pacer::new(qpf, &cfg(Mode::BHybrid)).unwrap();
        let margin = p.doze().margin();
        assert_eq!(
            p.doze().margin_us(),
            higanr_core::pacing_hybrid::DEFAULT_MARGIN_US
        );
        let mut c = FakeClock::at(1_000_000, 3);
        assert_eq!(p.head(&mut c, ring), HEAD_RUN);
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
        let d1 = p.pace().grid().unwrap().at(1);
        c.now += 50_000;
        let mut wakes = Vec::new();
        loop {
            let slept = c.slept.len();
            let r = p.head(&mut c, ring);
            if c.slept.len() > slept {
                wakes.push(c.now);
            }
            if r == HEAD_RUN {
                break;
            }
            assert_eq!(r, HEAD_NOT_YET);
            assert!(wakes.len() < 100 && c.yields < 10_000, "始まらない");
        }
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
        let PaceRead::Row(r) = ring.read(1) else {
            panic!()
        };
        assert_eq!(r.phase, Some(Phase::BHybrid), "{r:?}");
        assert_eq!(r.deadline, d1);
        assert!(r.start >= d1 && r.start - d1 < 10, "{r:?}");
        assert!(!r.late && r.paced, "{r:?}");
        assert!((7..=9).contains(&c.slept.len()), "{:?}", c.slept);
        assert!(
            c.slept.iter().all(|us| (1..=CHUNK_US).contains(us)),
            "{:?}",
            c.slept
        );
        assert_eq!(r.sleeps as usize, c.slept.len());
        let last = *wakes.last().unwrap();
        assert!(
            last + margin <= d1 - p.spin + 1_000,
            "期限の {} カウント前まで寝た",
            d1 - last
        );
        assert!(c.yields > 100, "余裕の間に譲っていない: {}", c.yields);
        assert_eq!(r.hybrid_margin_us, 2_000);
        assert!(
            matches!(r.oversleep_us, Some(70..=71)),
            "{:?}",
            r.oversleep_us
        );
        c.now = p.pace().grid().unwrap().at(2) - 116_000;
        c.overshoot = 150_000;
        while p.head(&mut c, ring) != HEAD_RUN {}
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
        let PaceRead::Row(r) = ring.read(2) else {
            panic!()
        };
        assert!(r.late && r.sleeps == 1, "{r:?}");
        assert!(matches!(r.oversleep_us, Some(15_000..=15_001)), "{r:?}");
        assert_eq!(
            p.doze().margin_us(),
            higanr_core::pacing_hybrid::MAX_MARGIN_US
        );
        c.overshoot = 700;
        let g = p.pace().grid().unwrap();
        c.now = g.at(g.first_after(r.start)) - 116_000;
        while p.head(&mut c, ring) != HEAD_RUN {}
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
        let PaceRead::Row(r) = ring.read(3) else {
            panic!()
        };
        assert!(!r.late && r.sleeps > 0, "{r:?}");
        assert_eq!(r.hybrid_margin_us, 8_000, "{r:?}");
        c.now += 400_000;
        assert_eq!(p.head(&mut c, ring), HEAD_RUN);
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
        let PaceRead::Row(r) = ring.read(4) else {
            panic!()
        };
        assert!(r.late && r.sleeps == 0, "{r:?}");
        assert_eq!((r.hybrid_margin_us, r.oversleep_us), (0, None), "{r:?}");
        ring.reset();
    }

    #[test]
    fn late_frames_do_not_change_the_chosen_wait() {
        let _g = lock();
        let ring = &PACE_RING;
        for (mode, wait, want) in [
            (Mode::Auto, WaitMode::Passive, Phase::BHybrid),
            (Mode::Auto, WaitMode::Active, Phase::BSpin),
            (Mode::BHybrid, WaitMode::Passive, Phase::BHybrid),
        ] {
            ring.reset();
            let cfg = PacingIni { wait, ..cfg(mode) };
            let mut p = Pacer::new(10_000_000, &cfg).unwrap();
            let mut c = FakeClock::at(1_000_000_000, 3);
            c.screen = Screen::Windowed;
            c.overshoot = 150_000;
            let mut late = 0;
            for n in 0..200 {
                run_one(&mut p, &mut c, ring, n);
                let PaceRead::Row(r) = ring.read(n) else {
                    panic!("{n}")
                };
                assert_eq!(r.phase, Some(want), "{mode:?} {wait:?} {n}: {r:?}");
                late += u32::from(r.late && r.sleeps > 0);
            }
            // 寝る待ち方では遅れが続いている（検査が空振りでないこと）。
            if want == Phase::BHybrid {
                assert!(late > 100, "{mode:?}: {late}");
            } else {
                assert_eq!(late, 0, "{mode:?}");
            }
        }
        ring.reset();
    }

    #[test]
    fn auto_wait_and_cycle_phases_select_b_hybrid() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let auto = PacingIni {
            wait: WaitMode::Passive,
            ..cfg(Mode::Auto)
        };
        let mut p = Pacer::new(10_000_000, &auto).unwrap();
        let mut c = FakeClock::at(1_000_000_000, 3);
        // ウィンドウ20 → 垂直同期を取るフルスクリーン10 → 取らないフルスクリーン20フレーム。
        let screen_at = |n: u32| match n {
            0..20 => Screen::Windowed,
            20..30 => Screen::Fullscreen,
            _ => Screen::FullscreenImmediate,
        };
        for n in 0..50 {
            c.screen = screen_at(n);
            run_one(&mut p, &mut c, ring, n);
        }
        for n in 0..50 {
            let PaceRead::Row(r) = ring.read(n) else {
                panic!("{n}")
            };
            let want = if screen_at(n) == Screen::Fullscreen {
                Phase::Game
            } else {
                Phase::BHybrid
            };
            assert_eq!(r.phase, Some(want), "{n}: {r:?}");
            if (1..20).contains(&n) || (31..50).contains(&n) {
                assert!(r.sleeps > 0 && r.hybrid_margin_us > 0, "{n}: {r:?}");
            }
        }
        ring.reset();
        let cyc = PacingIni {
            cycle_secs: 1,
            cycle_phases: pace::CyclePhases::new(&[Phase::BSpin, Phase::BHybrid]).unwrap(),
            ..cfg(Mode::Cycle)
        };
        let mut p = Pacer::new(10_000_000, &cyc).unwrap();
        let mut c = FakeClock::at(1_000_000_000, 3);
        let rows = run_frames(&mut p, &mut c, ring, 150);
        let phases: Vec<Phase> = rows.iter().map(|r| r.phase.unwrap()).collect();
        assert_eq!(phases[0], Phase::BSpin);
        assert!(phases.contains(&Phase::BHybrid), "{phases:?}");
        assert!(!phases.contains(&Phase::Game) && !phases.contains(&Phase::B));
        for (n, r) in rows.iter().enumerate().skip(1) {
            match r.phase.unwrap() {
                Phase::BSpin => assert!(r.sleeps == 0 && r.hybrid_margin_us == 0, "{n}: {r:?}"),
                _ => assert!(r.sleeps > 0, "{n}: {r:?}"),
            }
        }
        ring.reset();
    }

    #[test]
    fn b_hybrid_forms_write_the_head_and_tell_the_margin() {
        for (ini, mode, line) in [
            (
                "[pacing]\nmode = b-hybrid\nhybrid_margin_us = 3000\n",
                Mode::BHybrid,
                "ペース: 形は b-hybrid（B と同じ格子で、残りが 1000 µs + 余裕より多い間は待機タイマーで 1 回最大 1000 µs 寝て",
            ),
            (
                "[pacing]\nwait = passive\nhybrid_margin_us = 3000\n",
                Mode::Auto,
                "ペース: 形は auto（フレームの最初の先頭のフックで画面の形を読み、ウィンドウと垂直同期を取らないフルスクリーンなら wait = passive（b-hybrid —— B と同じ格子で",
            ),
            (
                "[pacing]\nmode = cycle\ncycle_phases = b-spin, b-hybrid\nhybrid_margin_us = 3000\n",
                Mode::Cycle,
                "ペース: 形は cycle（30 秒ごとに b-spin → b-hybrid → b-spin … と入れ替えます。",
            ),
        ] {
            let mut code = original_code();
            let mut host = FakeHost::with_ini(ini);
            let (r, log) = run(&mut code, &mut host);
            assert_eq!(r, Installed::Paced, "{log}");
            assert!(log.contains("地点 6 行を照合して全部一致"), "{log}");
            let armed = host.armed.unwrap();
            assert_eq!(
                (armed.mode, armed.hybrid.margin_us),
                (mode, 3_000),
                "{ini:?}"
            );
            assert!(armed.uses_hybrid(), "{ini:?}");
            assert_eq!(host.writer_pre.clone().unwrap().mode, mode);
            assert!(log.contains(line), "{log}");
            assert!(
                log.contains(
                    "余裕は 3000 µs から、寝過ごしの山 + 250 µs まで広げる（上限 8000 µs。山は寝るたびに 1/2^10 減る）。数値は ini の [pacing] の hybrid_*"
                ),
                "{log}"
            );
        }
        let mut code = original_code();
        let mut host = FakeHost::with_ini(
            "[pacing]\nmode = b-hybrid\nhybrid_spin_us = 1500\nhybrid_chunk_us = 500\n",
        );
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Paced, "{log}");
        let h = host.armed.unwrap().hybrid;
        assert_eq!((h.spin_us, h.chunk_us, h.margin_us), (1_500, 500, 2_000));
        for want in [
            "残りが 1500 µs + 余裕より多い間は待機タイマーで 1 回最大 500 µs 寝て",
            "最後の 1500 µs は QPC を読み続ける",
            "★hybrid_chunk_us = 500、★hybrid_spin_us = 1500",
            "hybrid_margin_us = 2000、",
        ] {
            assert!(log.contains(want), "{want}: {log}");
        }
        let mut code = original_code();
        let mut host = FakeHost::with_ini("");
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Paced, "{log}");
        assert_eq!(host.armed.unwrap().wait, WaitMode::Passive);
        assert!(host.armed.unwrap().uses_hybrid());
        assert!(
            log.contains("フルスクリーンなら wait = passive（b-hybrid —— "),
            "{log}"
        );
        let mut code = original_code();
        let mut host = FakeHost::with_ini("[pacing]\nwait = active\n");
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Paced, "{log}");
        assert_eq!(host.armed.unwrap().wait, WaitMode::Active);
        assert!(
            log.contains(
                "フルスクリーンなら wait = active（b-spin —— 残り 1000 µs より前は寝ずに Sleep(0) で譲る）"
            ),
            "{log}"
        );
        assert!(!log.contains("b-hybrid"), "{log}");
    }

    #[test]
    fn missing_cpu_classes_only_empty_the_core_columns() {
        for (classes, want) in [
            (None, "ペース: 効率クラス読み取り不能（合成: 表が無い）"),
            (
                Some(CpuClasses::default()),
                "ペース: 効率クラスの表が 0 件です",
            ),
        ] {
            let mut code = original_code();
            let mut host = FakeHost {
                classes,
                ..FakeHost::with_ini(INI_B)
            };
            let (r, log) = run(&mut code, &mut host);
            assert_eq!(r, Installed::Paced, "{log}");
            assert!(log.contains(want), "{log}");
            assert_eq!(
                host.writer_pre.clone().unwrap().eff_classes,
                Vec::<u8>::new()
            );
            assert_eq!(host.writer_classes, Some(CpuClasses::default()));
        }
    }

    #[test]
    fn call_rows_are_head_and_present_only() {
        let calls: Vec<&str> = PACING_SITES
            .iter()
            .filter(|d| matches!(d.kind, Use::CallRel32 { .. }))
            .map(|d| d.name)
            .collect();
        assert_eq!(calls, vec![PACING_HEAD_SITE, PRESENT_SITE]);
    }

    struct SpyHost(std::rc::Rc<core::cell::RefCell<Vec<&'static str>>>);

    impl PacingHost for SpyHost {
        fn read_ini(&mut self) -> Result<Option<String>, String> {
            self.0.borrow_mut().push("read_ini");
            Ok(None)
        }
        fn qpf(&self) -> u64 {
            10_000_000
        }
        fn head_entry(&self) -> u32 {
            HEAD_ENTRY
        }
        fn present_entry(&self) -> u32 {
            PRESENT_ENTRY
        }
        fn arm_pacer(
            &mut self,
            _qpf: u64,
            _cfg: &PacingIni,
            _flag: u32,
            _w: u32,
        ) -> Result<String, String> {
            unreachable!()
        }
        fn cpu_classes(&mut self) -> Result<CpuClasses, String> {
            unreachable!()
        }
        fn start_writer(
            &mut self,
            _pre: Preamble,
            _fps: u64,
            _classes: CpuClasses,
        ) -> Result<String, String> {
            unreachable!()
        }
        fn stop_writer(&mut self) -> Option<Result<WriterEnd, String>> {
            self.0.borrow_mut().push("stop_writer");
            None
        }
        fn set_present_original(&mut self, _original: u32) {}
        fn set_head_targets(&mut self, _o: u32, _r: u32, _e: u32) {}
        fn start_stamps(&mut self) {}
        fn counters(&self) -> PaceCounters {
            PaceCounters::default()
        }
    }

    struct PacingOnlyScript(std::rc::Rc<core::cell::RefCell<Vec<&'static str>>>);

    impl crate::session::ScriptHost for PacingOnlyScript {
        fn read_script(&mut self) -> Result<Option<Vec<u8>>, String> {
            Ok(None)
        }
        fn move_script(&mut self) -> Result<String, String> {
            unreachable!()
        }
        fn prepare_shots(&mut self) -> Result<(), String> {
            unreachable!()
        }
        fn arm(&mut self, _s: higanr_core::script::Script, _f: u32, _l: u32) -> Result<(), String> {
            unreachable!()
        }
        fn shots_on(&mut self) {}
        fn start(&mut self) -> Result<(), String> {
            unreachable!()
        }
        fn pacing_host(&mut self) -> Option<Box<dyn PacingHost>> {
            self.0.borrow_mut().push("pacing_host");
            Some(Box::new(SpyHost(std::rc::Rc::clone(&self.0))))
        }
    }

    #[test]
    fn session_opens_the_pacing_host_after_the_hooks_and_finishes_it() {
        use crate::hook::tests::FakeHook;
        use crate::observe::tests::FakeRecord;
        use crate::probe::tests::Fake;
        use crate::th09_addr::{FORBIDDEN, HOOK_SITE, IMAGE_BASE, SITES, WINDOW_ADDR};
        for installs in [true, false] {
            let events = std::rc::Rc::new(core::cell::RefCell::new(Vec::new()));
            let mut env = Fake::all_match();
            if !installs {
                env.ident = crate::probe::IdentOutcome::Unreadable("合成".to_string());
            }
            let def = SITES.iter().find(|d| d.name == HOOK_SITE).unwrap();
            let mut h = FakeHook::new(2);
            h.mem_base = def.addr;
            h.mem[..5].copy_from_slice(def.expected);
            let mut rec = FakeRecord::new(Vec::new(), 0);
            let mut script = PacingOnlyScript(std::rc::Rc::clone(&events));
            let mut out = Vec::new();
            let end = crate::session::run(
                &mut env,
                &mut h,
                &mut rec,
                &mut script,
                SITES,
                FORBIDDEN,
                IMAGE_BASE,
                crate::session::Sites {
                    hook_site: HOOK_SITE,
                    draw_site: "draw_before_endscene",
                    exit_site: "render_only_exit",
                },
                WINDOW_ADDR,
                &crate::ticks::COPY_TABLE,
                2,
                &mut out,
            );
            let log = String::from_utf8(out).unwrap();
            if installs {
                assert_eq!(end, crate::session::End::Installed, "{log}");
                assert_eq!(
                    *events.borrow(),
                    vec!["pacing_host", "read_ini", "stop_writer"],
                    "{log}"
                );
                let hook_at = log
                    .find("フックの設置: 書きました")
                    .expect("フックを書いた行");
                let pace_at = log
                    .find("ペース: HiganRTool.ini が無い")
                    .expect("ペースの行");
                let summary_at = log.find("計測の集計").expect("計測の行");
                assert!(hook_at < pace_at && pace_at < summary_at, "{log}");
                let block = &log[log.rfind("==== 試験のまとめ ====\n").expect("まとめ")..];
                assert!(
                    block.contains("× フレームのペース: ペースのフックを入れなかった"),
                    "{block}"
                );
            } else {
                assert_eq!(end, crate::session::End::NotInstalled);
                assert!(events.borrow().is_empty(), "{:?}", events.borrow());
            }
        }
    }

    #[test]
    fn writer_limits_csv_is_660_seconds_in_the_dist_build_and_the_thread_outlives_it() {
        assert_eq!(
            writer_limits(true),
            WriterLimits {
                csv_seconds: 660,
                thread_seconds: 43_200,
                summarize: true,
            }
        );
        assert_eq!(
            writer_limits(false),
            WriterLimits {
                csv_seconds: 1_260,
                thread_seconds: 43_200,
                summarize: true,
            }
        );
        assert_eq!(
            WRITER_CSV_MAX_SECONDS_DEV,
            u64::from(crate::observe::SCRIPT_MAX_SECONDS) + 60
        );
        assert_eq!(WRITER_THREAD_MAX_SECONDS, 12 * 60 * 60);
        for dist in [false, true] {
            let l = writer_limits(dist);
            assert!(l.thread_seconds > l.csv_seconds, "{l:?}");
        }
    }

    #[test]
    fn writer_loop_keeps_summarizing_after_the_csv_limit() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let mut buf = Vec::new();
        let made = core::cell::Cell::new(0u64);
        let t = writer_loop(
            ring,
            &Preamble::new(10_000_000, Mode::B),
            240,
            &CpuClasses::default(),
            &mut buf,
            &|| made.get() >= 1_000,
            &mut |_| {
                let i = made.get();
                ring.on_present_begin(1_000 + i * 1_000, 0, 0);
                ring.on_present_end(1_500 + i * 1_000);
                made.set(i + 1);
            },
            WriterLimits {
                csv_seconds: 1,
                thread_seconds: 3,
                summarize: true,
            },
        );
        assert_eq!(
            made.get(),
            30,
            "ループの上限（3 秒 = 30 回）で止まらなかった"
        );
        assert_eq!((t.rows, t.csv_capped, t.lost), (30, 21, 0));
        assert_eq!(t.report.all.rows, 30, "集計が CSV の上限の後で止まった");
        let text = String::from_utf8(buf).unwrap();
        assert_eq!(
            text.lines().count(),
            2 + 9,
            "CSV の上限の後も行を書いた:\n{text}"
        );
        assert!(!t.write_failed);
        ring.reset();
    }

    #[test]
    fn writer_loop_stops_at_the_thread_limit_without_a_stop() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let reads = core::cell::Cell::new(0u32);
        let _t = writer_loop(
            ring,
            &Preamble::new(10_000_000, Mode::B),
            240,
            &CpuClasses::default(),
            &mut Vec::new(),
            &|| reads.get() >= 1_000,
            &mut |_| reads.set(reads.get() + 1),
            WriterLimits {
                csv_seconds: 1,
                thread_seconds: 1,
                summarize: true,
            },
        );
        assert_eq!(reads.get(), 10, "スレッドの上限で止まらなかった");
        ring.reset();
    }

    #[test]
    fn writer_loop_keeps_summarizing_past_the_script_length_until_stopped() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let made = core::cell::Cell::new(0u64);
        let t = writer_loop(
            ring,
            &Preamble::new(10_000_000, Mode::B),
            240,
            &CpuClasses::default(),
            &mut std::io::sink(),
            &|| made.get() >= 13_000,
            &mut |_| {
                let i = made.get();
                ring.on_present_begin(1_000 + i * 1_000, 0, 0);
                ring.on_present_end(1_500 + i * 1_000);
                made.set(i + 1);
            },
            writer_limits(false),
        );
        assert_eq!(made.get(), 13_000, "止める旗の前に読むのをやめた");
        assert_eq!((t.rows, t.lost), (13_000, 0));
        assert_eq!(t.report.all.rows, 13_000, "1260 秒で集計が止まった");
        assert_eq!(t.csv_capped, 401);
        ring.reset();
    }

    #[test]
    fn writer_loop_safety_net_is_twelve_hours_without_a_stop() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let reads = core::cell::Cell::new(0u64);
        let _t = writer_loop(
            ring,
            &Preamble::new(10_000_000, Mode::B),
            240,
            &CpuClasses::default(),
            &mut std::io::sink(),
            &|| reads.get() >= 10_000_000,
            &mut |_| reads.set(reads.get() + 1),
            writer_limits(cfg!(feature = "dist")),
        );
        assert_eq!(
            reads.get(),
            12 * 60 * 60 * 10,
            "12 時間の安全網で止まらなかった"
        );
        ring.reset();
    }

    #[test]
    fn writer_loop_report_says_when_the_quantiles_are_approximate() {
        use higanr_core::pacing::SERIES_CAP;
        let _g = lock();
        let ring = &PACE_RING;
        for (frames, thinned) in [
            (SERIES_CAP as u64 / 2, false),
            (SERIES_CAP as u64 + 5_000, true),
        ] {
            ring.reset();
            let made = core::cell::Cell::new(0u64);
            let t = writer_loop(
                ring,
                &Preamble::new(10_000_000, Mode::B),
                60,
                &CpuClasses::default(),
                &mut std::io::sink(),
                &|| made.get() >= frames,
                &mut |_| {
                    for _ in 0..1_000 {
                        let i = made.get();
                        ring.on_present_begin(1_000 + i * 166_667, 0, 0);
                        ring.on_present_end(1_500 + i * 166_667);
                        made.set(i + 1);
                    }
                },
                writer_limits(false),
            );
            assert_eq!((t.rows, t.lost), (made.get(), 0));
            assert_eq!(t.report.all.rows as u64, made.get());
            let text = t.report.lines().join("\n");
            assert_eq!(text.contains("分位数は近似"), thinned, "{text}");
            assert_eq!(!t.report.all.thinned.is_empty(), thinned);
        }
        ring.reset();
    }

    #[test]
    fn finish_writes_the_approximation_line_only_when_a_column_was_thinned() {
        let go = |extra: u32| {
            let mut host = FakeHost {
                writer_extra_rows: extra,
                ..FakeHost::with_ini(INI_GAME)
            };
            let mut code = original_code();
            let _ = run(&mut code, &mut host);
            let mut out = Vec::new();
            finish(&mut host, &mut out);
            String::from_utf8(out).unwrap()
        };
        let log = go(higanr_core::pacing::SERIES_CAP as u32 + 10);
        assert!(log.contains("  分位数は近似: 列が上限 "), "{log}");
        assert!(
            log.contains("件数・最小・最大・平均・長い周期の数は全件で正確"),
            "{log}"
        );
        let log = go(100);
        assert!(!log.contains("分位数は近似"), "{log}");
    }

    #[test]
    fn pacing_gz_round_trips_and_shrinks_for_a_realistic_shape() {
        use higanr_core::gzlog::{self, GzLogWriter};
        let qpf = 10_000_000u64;
        let mut x: u32 = 0x0BAD_5EED;
        let mut rnd = move || {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            x >> 8
        };
        let pre = Preamble::new(qpf, Mode::BHybrid);
        let mut plain = format!("{}\n{}\n", pace::csv_preamble(&pre), pace::CSV_HEADER);
        let mut gz = GzLogWriter::new(Vec::new());
        gz.write_all(plain.as_bytes()).unwrap();
        let (mut prev, mut cycles) = (None::<FrameRow>, 40_000_000_000u64);
        let frames = 10 * 60 * 60u32;
        for f in 0..frames {
            let deadline = 5_000_000_000 + u64::from(f) * 166_667;
            let first_head = deadline - 100_000 + u64::from(rnd() % 20_000);
            let start = deadline + u64::from(rnd() % 400);
            let input = start + 20_000 + u64::from(rnd() % 3_000);
            let begin = input + 60_000 + u64::from(rnd() % 8_000);
            let present_cycles = cycles + 30_000_000 + u64::from(rnd() % 4_000_000);
            let r = FrameRow {
                frame: f,
                paced: true,
                deadline,
                first_head,
                head_calls: 1 + rnd() % 3,
                sleeps: rnd() % 2,
                start,
                late: rnd() % 200 == 0,
                inputs: 1,
                sup_frame: 1_000 + f,
                input,
                present_begin: begin,
                present_end: begin + 1_500 + u64::from(rnd() % 600),
                phase: Some(Phase::BHybrid),
                head_cpu: Some(rnd() % 4),
                input_cpu: Some(rnd() % 4),
                present_cpu: Some(rnd() % 4),
                head_eff: Some(1),
                input_eff: Some(1),
                present_eff: Some(1),
                input_cycles: cycles + 12_000_000 + u64::from(rnd() % 1_000_000),
                present_cycles,
                hybrid_margin_us: 500 + rnd() % 900,
                oversleep_us: (rnd() % 2 == 0).then(|| rnd() % 300),
                ..Default::default()
            };
            cycles = present_cycles;
            let line = r.csv_line(prev.as_ref(), qpf);
            plain.push_str(&line);
            plain.push('\n');
            gz.write_all(line.as_bytes()).unwrap();
            gz.write_all(b"\n").unwrap();
            prev = Some(r);
        }
        let bytes = gz.finish().unwrap();
        let back = gzlog::text_from_bytes(bytes.clone()).unwrap();
        assert!(!back.cut);
        assert!(back.text == plain, "gzip を伸ばした行が平文と違う");
        let r = bytes.len() as f64 / plain.len() as f64;
        eprintln!(
            "合成 _pacing.csv（10 分 {frames} 行）: 平文 {} B → gzip {} B（{:.1}%）",
            plain.len(),
            bytes.len(),
            r * 100.0
        );
        assert!(r < 0.5, "{r}");
    }

    // ---- リプレイ再生の速さ ----

    const PLAYING: u8 = pace::REPLAY_PLAYING_STATE;
    const CTRL: u16 = higanr_core::input_model::keys::CTRL;
    const SHIFT: u16 = higanr_core::input_model::keys::SHIFT;

    fn rd(global_state: u8, cur: u16, net_session: bool) -> Option<ReplayRead> {
        Some(ReplayRead {
            global_state,
            cur,
            net_session,
        })
    }

    /// 1フレーム: 先頭が「始める」を返すまで繰り返し、Presentの前後を記録する。
    fn replay_frame(p: &mut Pacer, c: &mut FakeClock, ring: &PaceRing) {
        let mut n = 0;
        while p.head(c, ring) != HEAD_RUN {
            n += 1;
            assert!(n < 100_000, "始まらない");
        }
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
    }

    fn published(ring: &PaceRing) -> Vec<ReplayFrames> {
        let mut v = Vec::new();
        assert_eq!(ring.replay_frames().drain(|f| v.push(f)), 0);
        v
    }

    fn frames(normal: u32, skip: u32, slow: u32) -> ReplayFrames {
        ReplayFrames { normal, skip, slow }
    }

    #[test]
    fn replay_speed_follows_the_buttons_and_regrids_only_when_it_changes() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let mut p = Pacer::new(10_000_000, &cfg(Mode::B)).unwrap();
        let mut c = FakeClock::at(1_000_000, 3);
        // 再生中でない状態（生の試合0x04・タイトルのデモ0x0E）では押していても60のまま。
        let script = [
            (rd(0x04, CTRL, false), 60),
            (rd(0x0E, SHIFT, false), 60),
            (rd(PLAYING, 0, false), 60),
            (rd(PLAYING, CTRL, false), 240),
            (rd(PLAYING, CTRL, false), 240),
            (rd(PLAYING, CTRL | SHIFT, false), 240),
            (rd(PLAYING, 0, false), 60),
            (rd(PLAYING, SHIFT, false), 30),
            (rd(PLAYING, SHIFT, false), 30),
            (rd(PLAYING, 0, false), 60),
            (rd(PLAYING, CTRL, false), 240),
            (rd(PLAYING, SHIFT, false), 30),
            (rd(0x04, 0, false), 60),
            (rd(0x04, CTRL, false), 60),
        ];
        let mut prev: Option<(u64, u64)> = None;
        for (i, (r, fps)) in script.into_iter().enumerate() {
            c.replay = r;
            replay_frame(&mut p, &mut c, ring);
            let base = p.pace().grid().unwrap().base();
            assert_eq!(p.pace().fps(), fps, "frame {i}");
            let PaceRead::Row(row) = ring.read(i as u32) else {
                panic!("frame {i}")
            };
            if let Some((pfps, pbase)) = prev {
                if pfps != fps {
                    assert_ne!(
                        base, pbase,
                        "frame {i}: 速さが変わったのに基点を置き直さない"
                    );
                    assert_eq!(
                        (row.deadline, row.late),
                        (row.first_head, false),
                        "frame {i}: 置き直したフレームは今から始める"
                    );
                } else {
                    assert_eq!(base, pbase, "frame {i}: 変わらないのに基点を置き直した");
                    assert!(row.deadline > row.first_head, "frame {i}");
                }
            }
            prev = Some((fps, base));
        }
        // 再生中だった10フレーム（i = 2〜11）。通常 i = 2・6・9、高速 i = 3・4・5・10、低速 i = 7・8・11。
        assert_eq!(published(ring), vec![frames(3, 4, 3)]);
        ring.reset();
    }

    #[test]
    fn a_6000_fps_grid_that_fell_far_behind_does_not_catch_up_after_the_skip_is_released() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let mut p = Pacer::new(10_000_000, &extra_cfg(Mode::B, 6_000)).unwrap();
        let mut c = FakeClock::at(1_000_000, 3);
        c.replay = rd(PLAYING, CTRL, false);
        for _ in 0..40 {
            replay_frame(&mut p, &mut c, ring);
            // 描画が追いつかず、1フレームが50 ms（格子の300周期分）かかる。
            c.now += 500_000;
        }
        assert_eq!(p.pace().fps(), 6_000);
        let late = (0..40)
            .filter(|&n| matches!(ring.read(n), PaceRead::Row(r) if r.late))
            .count();
        assert!(late >= 30, "遅れていない: {late}");
        // 離したら基点を置き直し、離したフレームから通常の周期で進む（遅れの分を取り戻して60を越えない）。
        c.replay = rd(PLAYING, 0, false);
        let t0 = c.now;
        for _ in 0..61 {
            replay_frame(&mut p, &mut c, ring);
        }
        assert_eq!(p.pace().fps(), 60);
        let used = c.now - t0;
        assert!(used >= 60 * 166_666 * 99 / 100, "取り戻して走った: {used}");
        for n in 40..101 {
            let PaceRead::Row(r) = ring.read(n) else {
                panic!("{n}")
            };
            if n > 40 {
                assert!(!r.late && r.skipped == 0, "{n}: {r:?}");
            }
        }
        ring.reset();
    }

    #[test]
    fn replay_speed_is_left_alone_during_a_net_session() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let mut p = Pacer::new(10_000_000, &cfg(Mode::BSpin)).unwrap();
        let mut c = FakeClock::at(1_000_000, 3);
        for (r, fps) in [
            (rd(PLAYING, CTRL, true), 60),
            (rd(PLAYING, SHIFT, true), 60),
            (rd(PLAYING, CTRL, false), 240),
            (rd(PLAYING, CTRL, true), 60),
            (rd(PLAYING, CTRL, true), 60),
        ] {
            c.replay = r;
            replay_frame(&mut p, &mut c, ring);
            assert_eq!(p.pace().fps(), fps);
        }
        assert_eq!(
            published(ring),
            vec![frames(0, 1, 0)],
            "対戦の最中のフレームは数えない"
        );
        ring.reset();
    }

    #[test]
    fn replay_speed_is_not_read_where_the_pacer_does_not_own_the_pace() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        assert!(Pacer::new(10_000_000, &cfg(Mode::Game)).is_none());
        let mut p = Pacer::new(10_000_000, &cfg(Mode::Cycle)).unwrap();
        let mut c = FakeClock::at(1_000_000, 3);
        c.replay = rd(PLAYING, CTRL, false);
        p.head(&mut c, ring);
        assert_eq!(c.replay_reads, 0);
        assert_eq!(p.pace().fps(), 60);
        for mode in [Mode::Auto, Mode::B, Mode::BSpin, Mode::BHybrid] {
            let mut p = Pacer::new(10_000_000, &cfg(mode)).unwrap();
            let mut c = FakeClock::at(1_000_000, 3);
            c.screen = Screen::Windowed;
            c.replay = rd(PLAYING, SHIFT, false);
            replay_frame(&mut p, &mut c, ring);
            assert_eq!((c.replay_reads, p.pace().fps()), (1, 30), "{mode:?}");
            ring.reset();
        }
        ring.reset();
    }

    #[test]
    fn replay_speed_without_a_readable_game_stays_normal() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let mut p = Pacer::new(10_000_000, &cfg(Mode::B)).unwrap();
        let mut c = FakeClock::at(1_000_000, 3);
        c.replay = None;
        for _ in 0..3 {
            replay_frame(&mut p, &mut c, ring);
        }
        assert_eq!((c.replay_reads, p.pace().fps()), (3, 60));
        assert_eq!(published(ring), vec![]);
        ring.reset();
    }

    #[test]
    fn replay_slow_works_under_vsync_fullscreen_but_skip_does_not() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let mut p = Pacer::new(10_000_000, &cfg(Mode::Auto)).unwrap();
        let mut c = FakeClock::at(1_000_000, 3);
        c.screen = Screen::Fullscreen;
        let game_frame = |p: &mut Pacer, c: &mut FakeClock| {
            assert_eq!(p.head(c, ring), HEAD_FALLBACK);
            ring.on_present_begin(c.now, 0, 0);
            ring.on_present_end(c.now + 1);
        };
        c.replay = rd(PLAYING, 0, false);
        game_frame(&mut p, &mut c);
        c.replay = rd(PLAYING, CTRL, false);
        game_frame(&mut p, &mut c);
        assert_eq!(p.pace().fps(), 60, "垂直同期ありで高速にした");
        c.replay = rd(PLAYING, SHIFT, false);
        replay_frame(&mut p, &mut c, ring);
        assert_eq!(p.pace().fps(), 30);
        replay_frame(&mut p, &mut c, ring);
        let PaceRead::Row(row) = ring.read(2) else {
            panic!()
        };
        assert_eq!((row.phase, row.paced), (Some(Phase::BHybrid), true));
        c.replay = rd(PLAYING, 0, false);
        game_frame(&mut p, &mut c);
        assert_eq!(p.pace().fps(), 60, "離したら通常に戻す");
        let PaceRead::Row(row) = ring.read(4) else {
            panic!()
        };
        assert_eq!(row.phase, Some(Phase::Game));
        // 再生を出る。更新を増やして作ったSkipの1フレームは高速に数える。
        c.replay = rd(0x04, 0, false);
        game_frame(&mut p, &mut c);
        assert_eq!(published(ring), vec![frames(2, 1, 2)]);
        // 垂直同期なしのウィンドウでは高速も効く。
        c.screen = Screen::Windowed;
        c.replay = rd(PLAYING, CTRL, false);
        replay_frame(&mut p, &mut c, ring);
        assert_eq!(p.pace().fps(), 240);
        REPLAY_EXTRA.reset_for_test();
        ring.reset();
    }

    #[test]
    fn a_replay_fps_the_clock_cannot_tick_leaves_the_pace_unchanged() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        let qpf = 500;
        let cfg = PacingIni {
            replay_skip_fps: 1_000,
            replay_slow_fps: 30,
            ..cfg(Mode::B)
        };
        let mut p = Pacer::new(qpf, &cfg).unwrap();
        assert_eq!(
            p.replay_fps(),
            (60, 30),
            "刻めない値は通常のfpsに置き換える"
        );
        let mut c = FakeClock::at(1_000_000, 1);
        c.overshoot = 0;
        for (r, fps) in [
            (rd(PLAYING, CTRL, false), 60),
            (rd(PLAYING, SHIFT, false), 30),
        ] {
            c.replay = r;
            replay_frame(&mut p, &mut c, ring);
            assert_eq!(p.pace().fps(), fps);
        }
        ring.reset();
    }

    #[test]
    fn replay_frames_handoff_keeps_order_and_counts_what_it_lost() {
        let h = ReplayFramesHandoff::new();
        let mut got = Vec::new();
        assert_eq!(h.drain(|f| got.push(f)), 0);
        assert!(got.is_empty());
        for i in 1..=2 {
            h.publish(&frames(i, i + 10, i + 20));
        }
        assert_eq!(h.drain(|f| got.push(f)), 0);
        assert_eq!(got, vec![frames(1, 11, 21), frames(2, 12, 22)]);
        got.clear();
        assert_eq!(h.drain(|f| got.push(f)), 0, "読んだ分は二度渡さない");
        assert!(got.is_empty());
        for i in 1..=6 {
            h.publish(&frames(i, 0, 0));
        }
        assert_eq!(h.drain(|f| got.push(f)), 3, "追い越された分");
        assert_eq!(got, vec![frames(4, 0, 0), frames(5, 0, 0), frames(6, 0, 0)]);
        h.reset();
        h.publish(&frames(9, 9, 9));
        got.clear();
        assert_eq!(h.drain(|f| got.push(f)), 0);
        assert_eq!(got, vec![frames(9, 9, 9)]);
    }

    #[test]
    fn install_arms_the_replay_speed_only_where_the_pacer_owns_the_pace() {
        let state_cur = (GLOBAL_STATE, INPUT_MANAGERS[0] + IM_CUR);
        for (ini, want) in [
            (INI_B, Some(state_cur)),
            ("", Some(state_cur)),
            ("[pacing]\nmode = auto\n", Some(state_cur)),
            ("[pacing]\nmode = b-hybrid\n", Some(state_cur)),
            (INI_GAME, None),
            ("[pacing]\nmode = cycle\n", None),
        ] {
            let mut code = original_code();
            let mut host = FakeHost::with_ini(ini);
            let (r, log) = run(&mut code, &mut host);
            assert!(r != Installed::Nothing, "{ini:?}: {log}");
            assert_eq!(host.armed_replay, want, "{ini:?}");
            if want.is_some() {
                let ev = &host.events;
                let at = ev.iter().position(|e| e == "arm_pacer").unwrap();
                assert_eq!(ev[at + 1], "arm_replay_speed", "{ini:?}: {ev:?}");
                assert!(
                    log.contains(
                        "ペース: リプレイ再生の高速 240 fps・低速 30 fps（Skip・Slow を押している間）"
                    ),
                    "{ini:?}: {log}"
                );
            }
        }
        let mut code = original_code();
        let mut host =
            FakeHost::with_ini("[pacing]\nmode = b\nreplay_skip_fps = 500\nreplay_slow_fps = 20\n");
        let (_, log) = run(&mut code, &mut host);
        assert_eq!(
            host.armed.map(|c| (c.replay_skip_fps, c.replay_slow_fps)),
            Some((500, 20))
        );
        assert!(
            log.contains("リプレイ再生の高速 500 fps・低速 20 fps（Skip・Slow を押している間）"),
            "{log}"
        );
        // 本ログに出すのは実際に使う値。iniの値ではない。
        let mut code = original_code();
        let mut host = FakeHost {
            replay_fps: Some((60, 20)),
            ..FakeHost::with_ini(
                "[pacing]\nmode = b\nreplay_skip_fps = 500\nreplay_slow_fps = 20\n",
            )
        };
        let (_, log) = run(&mut code, &mut host);
        assert!(
            log.contains("リプレイ再生の高速 60 fps・低速 20 fps（"),
            "{log}"
        );
        assert!(!log.contains("高速 500 fps"), "{log}");
        // 先頭のフックが使う状態に触れなかったときは行を出さない。
        let mut code = original_code();
        let mut host = FakeHost {
            replay_box_fail: true,
            ..FakeHost::with_ini(INI_B)
        };
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Paced, "{log}");
        assert!(!log.contains("リプレイ再生の高速"), "{log}");
        // アドレスが読めなければ速さを変えず、読めなかったと本ログに残す（簡潔にも）。
        for missing in [GLOBAL_STATE, INPUT_MANAGERS[0] + IM_CUR + 1] {
            let mut code = original_code();
            code.mem.remove(&missing);
            let mut host = FakeHost::with_ini(INI_B);
            let (r, log) = crate::log_mode::with_detail(false, || run(&mut code, &mut host));
            assert_eq!(r, Installed::Paced, "{log}");
            assert_eq!(host.armed_replay, None, "{missing:#X}");
            assert!(
                log.contains(
                    "ペース: リプレイ再生の速さの判定に使うアドレス 0x004A7EC4 / 0x004ACE18 が読み取り不能。リプレイ再生の速さの変更は無効です。"
                ),
                "{log}"
            );
        }
        // 値に誤りがあれば何もフックしない。
        let mut code = original_code();
        let mut host = FakeHost::with_ini("[pacing]\nreplay_skip_fps = 0\n");
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Nothing, "{log}");
        assert!(log.contains("replay_skip_fps の値"), "{log}");
    }

    // ---- リプレイの高速再生（余分な更新）----

    fn extra_cfg(mode: Mode, skip_fps: u64) -> PacingIni {
        PacingIni {
            replay_skip_fps: skip_fps,
            ..cfg(mode)
        }
    }

    /// 垂直同期を取るフルスクリーンの1フレーム。
    fn vsync_frame(p: &mut Pacer, c: &mut FakeClock, ring: &PaceRing, r: Option<ReplayRead>) {
        c.screen = Screen::Fullscreen;
        c.replay = r;
        assert_eq!(p.head(c, ring), HEAD_FALLBACK);
        ring.on_present_begin(c.now, 0, 0);
        ring.on_present_end(c.now + 1);
    }

    #[test]
    fn skip_under_vsync_fullscreen_plans_extra_updates_and_asks_for_the_hook_once() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        REPLAY_EXTRA.reset_for_test();
        let mut p = Pacer::new(10_000_000, &extra_cfg(Mode::Auto, 240)).unwrap();
        let mut c = FakeClock::at(1_000_000, 3);
        vsync_frame(&mut p, &mut c, ring, rd(PLAYING, 0, false));
        assert_eq!(
            (REPLAY_EXTRA.planned(), REPLAY_EXTRA.arm_state_for_test()),
            (0, 0),
            "押していないのに要求した"
        );
        vsync_frame(&mut p, &mut c, ring, rd(PLAYING, CTRL, false));
        // 期限の間隔は通常のままで更新を3回足す（1回の表示で4回 = 240 / 60）。
        assert_eq!(p.pace().fps(), 60);
        assert_eq!(REPLAY_EXTRA.planned(), 3);
        assert_eq!(REPLAY_EXTRA.arm_state_for_test(), 1);
        vsync_frame(&mut p, &mut c, ring, rd(PLAYING, CTRL | SHIFT, false));
        assert_eq!(REPLAY_EXTRA.planned(), 3, "Skip と Slow が両方なら Skip");
        // 離したら0。要求は受け取られるまで残り、受け取れるのは1回だけ。
        vsync_frame(&mut p, &mut c, ring, rd(PLAYING, 0, false));
        assert_eq!(REPLAY_EXTRA.planned(), 0, "離しても余分が残る");
        assert!(REPLAY_EXTRA.take_arm_request());
        assert!(!REPLAY_EXTRA.take_arm_request());
        vsync_frame(&mut p, &mut c, ring, rd(PLAYING, CTRL, false));
        assert_eq!(REPLAY_EXTRA.planned(), 3);
        assert!(
            !REPLAY_EXTRA.take_arm_request(),
            "試した後にもう一度要求した（1プロセスで1回だけ）"
        );
        // Slowはこのツールが待つので余分な更新をしない。
        c.screen = Screen::Fullscreen;
        c.replay = rd(PLAYING, SHIFT, false);
        replay_frame(&mut p, &mut c, ring);
        assert_eq!(REPLAY_EXTRA.planned(), 0);
        // 再生を出たときと対戦のセッションがあるときは0。
        vsync_frame(&mut p, &mut c, ring, rd(PLAYING, CTRL, false));
        assert_eq!(REPLAY_EXTRA.planned(), 3);
        vsync_frame(&mut p, &mut c, ring, rd(PLAYING, CTRL, true));
        assert_eq!(REPLAY_EXTRA.planned(), 0, "対戦のセッション中に足した");
        vsync_frame(&mut p, &mut c, ring, rd(PLAYING, CTRL, false));
        vsync_frame(&mut p, &mut c, ring, rd(0x04, CTRL, false));
        assert_eq!(REPLAY_EXTRA.planned(), 0, "再生を出ても残った");
        vsync_frame(&mut p, &mut c, ring, None);
        assert_eq!(REPLAY_EXTRA.planned(), 0);
        REPLAY_EXTRA.reset_for_test();
        ring.reset();
    }

    #[test]
    fn skip_fps_6000_under_vsync_fullscreen_plans_99_extra_updates_every_display() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        REPLAY_EXTRA.reset_for_test();
        let mut p = Pacer::new(10_000_000, &extra_cfg(Mode::Auto, 6_000)).unwrap();
        let mut c = FakeClock::at(1_000_000, 3);
        for _ in 0..3 {
            vsync_frame(&mut p, &mut c, ring, rd(PLAYING, CTRL, false));
            assert_eq!(REPLAY_EXTRA.planned(), 99);
        }
        assert_eq!(p.pace().fps(), 60);
        REPLAY_EXTRA.reset_for_test();
        ring.reset();
    }

    #[test]
    fn extra_updates_are_not_planned_where_they_do_not_apply() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        REPLAY_EXTRA.reset_for_test();
        // このツールが待つフレームは開発用の切り替えがなければfpsを上げる。余分な更新も要求もしない。
        let mut p = Pacer::new(10_000_000, &extra_cfg(Mode::B, 240)).unwrap();
        let mut c = FakeClock::at(1_000_000, 3);
        c.replay = rd(PLAYING, CTRL, false);
        replay_frame(&mut p, &mut c, ring);
        assert_eq!(p.pace().fps(), 240);
        assert_eq!(
            (REPLAY_EXTRA.planned(), REPLAY_EXTRA.arm_state_for_test()),
            (0, 0)
        );
        // Skipのfpsが通常以下ならフルスクリーンでも余分な更新も要求もしない。
        for skip in [60, 30] {
            let mut p = Pacer::new(10_000_000, &extra_cfg(Mode::Auto, skip)).unwrap();
            let mut c = FakeClock::at(1_000_000, 3);
            vsync_frame(&mut p, &mut c, ring, rd(PLAYING, CTRL, false));
            assert_eq!(
                (REPLAY_EXTRA.planned(), REPLAY_EXTRA.arm_state_for_test()),
                (0, 0),
                "skip {skip}"
            );
        }
        // 刻めないfpsは通常のfpsに置き換わるので余分な更新をしない。
        let mut p = Pacer::new(500, &extra_cfg(Mode::Auto, 1_000)).unwrap();
        let mut c = FakeClock::at(1_000_000, 1);
        vsync_frame(&mut p, &mut c, ring, rd(PLAYING, CTRL, false));
        assert_eq!(REPLAY_EXTRA.planned(), 0);
        // リプレイの速さを変えない`cycle`では読みもしない。
        let mut p = Pacer::new(10_000_000, &extra_cfg(Mode::Cycle, 240)).unwrap();
        let mut c = FakeClock::at(1_000_000, 3);
        c.replay = rd(PLAYING, CTRL, false);
        p.head(&mut c, ring);
        assert_eq!(REPLAY_EXTRA.planned(), 0);
        REPLAY_EXTRA.reset_for_test();
        ring.reset();
    }

    #[test]
    fn the_dev_switch_makes_the_grid_path_plan_extra_updates_instead_of_a_faster_grid() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        REPLAY_EXTRA.reset_for_test();
        let mut p = Pacer::new(10_000_000, &extra_cfg(Mode::BHybrid, 240)).unwrap();
        p.set_dev_replay_extra(true);
        let mut c = FakeClock::at(1_000_000, 3);
        c.replay = rd(PLAYING, CTRL, false);
        replay_frame(&mut p, &mut c, ring);
        assert_eq!(p.pace().fps(), 60, "格子を上げた");
        assert_eq!(REPLAY_EXTRA.planned(), 3);
        assert_eq!(REPLAY_EXTRA.arm_state_for_test(), 1);
        // 開発用の切り替えがあってもSlowは期限の間隔を広げる。離せば60に戻る。
        c.replay = rd(PLAYING, SHIFT, false);
        replay_frame(&mut p, &mut c, ring);
        assert_eq!((p.pace().fps(), REPLAY_EXTRA.planned()), (30, 0));
        c.replay = rd(PLAYING, CTRL, false);
        replay_frame(&mut p, &mut c, ring);
        c.replay = rd(PLAYING, 0, false);
        replay_frame(&mut p, &mut c, ring);
        assert_eq!((p.pace().fps(), REPLAY_EXTRA.planned()), (60, 0));
        // 切り替えがなければ同じ入力でfpsを上げて余分な更新はしない。
        p.set_dev_replay_extra(false);
        c.replay = rd(PLAYING, CTRL, false);
        replay_frame(&mut p, &mut c, ring);
        assert_eq!((p.pace().fps(), REPLAY_EXTRA.planned()), (240, 0));
        // 余分な更新で速くしたフレームもSkipに数える（3 = 余分な更新の2 + fpsを上げた1）。
        c.replay = rd(0x04, 0, false);
        replay_frame(&mut p, &mut c, ring);
        assert_eq!(published(ring), vec![frames(1, 3, 1)]);
        REPLAY_EXTRA.reset_for_test();
        ring.reset();
    }

    #[test]
    fn a_skip_ratio_that_does_not_divide_carries_the_remainder_across_displays() {
        let _g = lock();
        let ring = &PACE_RING;
        ring.reset();
        REPLAY_EXTRA.reset_for_test();
        let mut p = Pacer::new(10_000_000, &extra_cfg(Mode::Auto, 100)).unwrap();
        let mut c = FakeClock::at(1_000_000, 3);
        let mut seen = Vec::new();
        // 5表示で離す。割り切れなかった分が20残っている。
        for _ in 0..5 {
            vsync_frame(&mut p, &mut c, ring, rd(PLAYING, CTRL, false));
            seen.push(REPLAY_EXTRA.planned());
        }
        assert_eq!(seen, vec![0, 1, 1, 0, 1]);
        // 離すと残りを捨てるので次に押したときは最初から（0, 1, 1）。捨てなければ最初が1になる。
        vsync_frame(&mut p, &mut c, ring, rd(PLAYING, 0, false));
        let mut again = Vec::new();
        for _ in 0..3 {
            vsync_frame(&mut p, &mut c, ring, rd(PLAYING, CTRL, false));
            again.push(REPLAY_EXTRA.planned());
        }
        assert_eq!(again, vec![0, 1, 1]);
        REPLAY_EXTRA.reset_for_test();
        ring.reset();
    }

    #[test]
    fn the_dev_switch_is_read_only_in_a_dev_build_and_only_from_the_pacing_dev_section() {
        let ini = |t: &str| Ok(Some(t.to_string()));
        let on = "[pacing_dev]\nreplay_extra = 1\n";
        assert!(dev_replay_extra(ini(on), false));
        // 配布バージョンでは同じiniでも効かない。
        assert!(!dev_replay_extra(ini(on), true));
        for off in [
            "",
            "[pacing]\nmode = auto\n",
            "[pacing_dev]\nreplay_extra = 0\n",
            "[pacing_dev]\nreplay_extra = on\n",
            "[pacing]\nreplay_extra = 1\n",
            "[pacing_dev]\nother = 1\n",
            "[[[",
        ] {
            assert!(!dev_replay_extra(ini(off), false), "{off:?}");
        }
        assert!(!dev_replay_extra(Ok(None), false));
        assert!(!dev_replay_extra(Err("読めない".into()), false));
    }

    #[test]
    fn install_hands_the_dev_switch_to_the_pacer_only_when_asked_and_not_in_a_dist_build() {
        let dev_ini = "[pacing]\nmode = auto\n[pacing_dev]\nreplay_extra = 1\n";
        let mut code = original_code();
        let mut host = FakeHost::with_ini(dev_ini);
        let (r, log) = run(&mut code, &mut host);
        assert_eq!(r, Installed::Paced, "{log}");
        assert_eq!(
            host.dev_extra_armed,
            !cfg!(feature = "dist"),
            "開発用の切り替えの受け渡し: {log}"
        );
        // 切り替えがないiniでは呼ばない。
        let mut code = original_code();
        let mut host = FakeHost::with_ini("[pacing]\nmode = auto\n");
        let (_, log) = run(&mut code, &mut host);
        assert!(!host.dev_extra_armed, "{log}");
        assert!(!log.contains("開発用の切り替え"), "{log}");
        // リプレイの速さを変えない`game`では呼ばない。
        let mut code = original_code();
        let mut host =
            FakeHost::with_ini("[pacing]\nmode = game\n[pacing_dev]\nreplay_extra = 1\n");
        let (_, _) = run(&mut code, &mut host);
        assert!(!host.dev_extra_armed);
    }

    #[test]
    fn extra_stats_print_one_line_after_the_skip_is_released() {
        let _g = lock();
        REPLAY_EXTRA.reset_for_test();
        let mut lines = Vec::new();
        drain_replay_extra(|l| lines.push(l));
        assert!(lines.is_empty(), "回していないのに行を出した");
        REPLAY_EXTRA.note_display(3, false, 300);
        REPLAY_EXTRA.note_display(3, false, 360);
        REPLAY_EXTRA.note_display(1, true, 12_000);
        REPLAY_EXTRA.note_display(0, true, 12_050);
        // 余分な更新も打ち切りもない表示は数えない。
        REPLAY_EXTRA.note_display(0, false, 99_999);
        // 押している間は書かずに溜める。
        REPLAY_EXTRA.set_planned(3);
        drain_replay_extra(|l| lines.push(l));
        assert!(lines.is_empty(), "押している途中で行を出した");
        REPLAY_EXTRA.set_planned(0);
        drain_replay_extra(|l| lines.push(l));
        assert_eq!(
            lines,
            vec![
                "ペース: リプレイの高速再生 3 表示で余分な更新 7 回（1 表示あたりの更新 平均 3.33、時間の上限で打ち切り 2 回、余分な更新 1 回あたり 平均 1808 µs、1 表示の余分な更新の時間 最大 12050 µs）"
                    .to_string()
            ]
        );
        // 同じ集計を二度書かない。
        lines.clear();
        drain_replay_extra(|l| lines.push(l));
        assert!(lines.is_empty());
        // 受け取った要求を戻せば後でまた要求できる。
        REPLAY_EXTRA.request_arm();
        assert!(REPLAY_EXTRA.take_arm_request());
        REPLAY_EXTRA.cancel_arm();
        REPLAY_EXTRA.request_arm();
        assert!(REPLAY_EXTRA.take_arm_request());
        REPLAY_EXTRA.reset_for_test();
    }
}
