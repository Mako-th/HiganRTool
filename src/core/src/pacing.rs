//! フレームのペースの計算。フレームの始まりで次のフレームを始めてよい時刻（期限）まで待つかどうかと待つ長さを決める。
//! 時計を読むのと実際に待つのはDLLの`pacing_win.rs`。時刻はQueryPerformanceCounter（QPC）の値で、1秒のカウント数がQPF。
//! - `Grid`・`Pace`: 期限の計算。期限は最初のフレームの時刻`base`から等間隔に並ぶ時刻（格子点）`G_j = base + floor(j × QPF ÷ fps)`
//! - `Screen`・`Phase`: 画面の形とフレームの進め方の選び方
//! - `game_frame_due`: ゲーム自身の時計がフレームを始める見込みかどうか
//! - `replay_speed`・`replay_extra_updates`: リプレイ再生の速さ
//! - `csv.rs`: 1フレームの記録と集計 / `ini.rs`: iniの読み取り
//!
//! 期限は毎回`base`から計算する。前の期限に1周期を足していくとQPFが60で割り切れないPC（例3,579,545 Hz）では切り捨てた端数が積もってずれる。
//! 花映塚自身はQPCの下位32ビットを単精度で割った時計に1/60を足していく。そのため周期が0.0166626秒などに丸められ、429.5秒ごと（QPFが10 MHzのとき）に折り返す。
//! 遅れたフレームは取り戻さない。次の期限は始めた時刻より後の最初の格子点にする。花映塚も同じで、期限が今より前の間1/60ずつ足す（`0x0042DC74`〜`0x0042DC8B`）。
//!
//! `fps`は検査を速く回すために変えられる。変えてもゲームの1フレームの中身は変わらない見込み。
//! ゲームの時計`0x0042CC90`を呼ぶのはdo_frameの始まり`0x0042DC44`と終わり`0x0042DD65`だけで、このツールは始まりの方を置き換える。
#![forbid(unsafe_code)]

mod csv;
mod ini;

use crate::input_model::keys;
pub use csv::{
    CORE_KINDS, CPU_SET_OFF_EFFICIENCY, CPU_SET_OFF_GROUP, CPU_SET_OFF_LOGICAL_INDEX,
    CPU_SET_OFF_SIZE, CPU_SET_OFF_TYPE, CPU_SET_TYPE_CPU_SET, CSV_HEADER, CoreKind, CpuClasses,
    Dist, FrameRow, GLIDE_COUNT_PPM, GlideTally, HybridTally, Preamble, Report, SERIES_CAP,
    Splitter, Summarizer, Summary, core_kind, csv_preamble, flat_cpu, parse_cpu_sets,
    parse_preamble, percentile, summarize_csv, us_text,
};
pub use ini::{
    DEFAULT_CYCLE_SECS, DEFAULT_MODE, MAX_CYCLE_SECS, MIN_CYCLE_SECS, Mode, PacingIni, SECTION,
    mode_from_ini, parse_cycle_phases, parse_cycle_secs, parse_fps,
};

/// 1秒あたりのフレーム数の既定（iniに`fps`がないとき）。花映塚の1フレームも1/60秒（`[0x490278]`）。
pub const DEFAULT_FPS: u64 = 60;
pub const MIN_FPS: u64 = 1;
/// iniの`fps`の上限。検査で使う240前後には足りる。
/// 期限まで1 ms（DLLの`pacing::SPIN_US`）を切ると寝ずにQPCを読み続けるので1000では1フレームの間ずっと読み続けることになる。
/// QPFより大きい値は`Grid::new`と`Pace::new`が断る。
pub const MAX_FPS: u64 = 1_000;

/// `qpf`と`fps`で格子点を作れるかどうか。1周期が1カウントより短いと格子点が重なる。
pub fn can_tick(qpf: u64, fps: u64) -> bool {
    fps >= MIN_FPS && qpf >= fps
}

/// 等間隔に並ぶ期限（格子点）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grid {
    base: u64,
    qpf: u64,
    fps: u64,
}

impl Grid {
    pub fn new(base: u64, qpf: u64, fps: u64) -> Option<Grid> {
        can_tick(qpf, fps).then_some(Grid { base, qpf, fps })
    }

    pub fn base(&self) -> u64 {
        self.base
    }

    /// `j`番目の格子点。64ビットに収まらなければ`u64::MAX`。
    pub fn at(&self, j: u64) -> u64 {
        let off = (j as u128 * self.qpf as u128) / self.fps as u128;
        u64::try_from(off)
            .ok()
            .and_then(|o| self.base.checked_add(o))
            .unwrap_or(u64::MAX)
    }

    /// 格子点を全部`delta`カウントずらす。
    pub fn shifted(&self, delta: i64) -> Grid {
        let b = (self.base as i128 + delta as i128).clamp(0, u64::MAX as i128) as u64;
        Grid { base: b, ..*self }
    }

    /// `t`より後の最初の格子点の番号。
    pub fn first_after(&self, t: u64) -> u64 {
        if t < self.base {
            return 0;
        }
        // j0 = floor((t - base) × fps ÷ qpf) なので at(j0) <= t になる。
        // at(j0 + 1)は切り捨てでtちょうどになることがあるのでtを越えるまで進める（qpf >= fps なので多くても2回）。
        let j0 = ((t - self.base) as u128 * self.fps as u128 / self.qpf as u128) as u64;
        let mut j = j0.saturating_add(1);
        while self.at(j) <= t && j < u64::MAX {
            j += 1;
        }
        j
    }
}

/// フレームの始まりで何をするか（`Pace::decide`の答え）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Head {
    /// フレームを始める。`late`は期限を過ぎていたかどうか。
    Run { deadline: u64, late: bool },
    /// 期限が近い。寝ずにQPCを読み続けて待つ。
    Spin { deadline: u64 },
    /// `us`マイクロ秒寝てからもう一度聞く。
    Sleep { deadline: u64, us: u32 },
}

/// 次のフレームの期限を持つ。始まりに来るたびに`decide`で待ち方を聞き、フレームを始めたら`started`を呼ぶ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pace {
    qpf: u64,
    fps: u64,
    grid: Option<Grid>,
    /// 今待っている格子点の番号。
    next: u64,
    /// 期限が2周期より先だったので基点を今に取り直した回数（`deadline`）。
    rebased: u64,
    /// `nudge`で1カウントに満たなかった端数（100万分の1カウント単位）。
    nudge_rem: i32,
}

impl Pace {
    pub fn new(qpf: u64, fps: u64) -> Option<Pace> {
        can_tick(qpf, fps).then_some(Pace {
            qpf,
            fps,
            grid: None,
            next: 0,
            rebased: 0,
            nudge_rem: 0,
        })
    }

    pub fn qpf(&self) -> u64 {
        self.qpf
    }

    pub fn fps(&self) -> u64 {
        self.fps
    }

    pub fn grid(&self) -> Option<Grid> {
        self.grid
    }

    pub fn rebased(&self) -> u64 {
        self.rebased
    }

    /// これから後の期限を全部`周期 × ppm / 10^6`カウントずらす。毎フレーム呼べば1フレームの長さが`ppm`（100万分率。正 = 長くする）だけ変わる。
    /// 1カウントに満たない端数は次の呼び出しへ持ち越す。QPFが小さいPCで小さい`ppm`がいつも0に丸められるのを防ぐ。
    /// 戻り値: ずらしたカウント（符号つき）。最初のフレームの前は0
    pub fn nudge(&mut self, ppm: i32) -> i64 {
        let Some(g) = self.grid else {
            return 0;
        };
        let total = self.period_ceil() as i128 * i128::from(ppm) + i128::from(self.nudge_rem);
        let delta = (total / 1_000_000) as i64;
        self.nudge_rem = (total % 1_000_000) as i32;
        self.grid = Some(g.shifted(delta));
        delta
    }

    fn period_ceil(&self) -> u64 {
        self.qpf.div_ceil(self.fps)
    }

    /// 今待っているフレームの期限。最初の呼び出しでは基点を`now`にするので`now`がそのまま期限になる。
    /// 期限が`now`より2周期より先なら基点を`now`に取り直す。QPCは戻らないので実装の誤りか時計の異常のときだけだが、待ち続けて止まらないようにする。
    pub fn deadline(&mut self, now: u64) -> u64 {
        let grid = match self.grid {
            Some(g) => g,
            None => {
                let g = Grid {
                    base: now,
                    qpf: self.qpf,
                    fps: self.fps,
                };
                self.grid = Some(g);
                self.next = 0;
                g
            }
        };
        let d = grid.at(self.next);
        if d > now.saturating_add(2 * self.period_ceil()) {
            self.grid = Some(Grid {
                base: now,
                qpf: self.qpf,
                fps: self.fps,
            });
            self.next = 0;
            self.rebased += 1;
            return now;
        }
        d
    }

    /// フレームの始まりで呼ぶ。`spin`は期限の直前に寝ずにQPCを読み続ける幅（カウント）、`chunk_us`は1回に寝る長さの上限（µs）。
    /// 寝る長さは「残り − `spin`」（µsに切り捨て）。ただし1 µs以上`chunk_us`以下にする。
    pub fn decide(&mut self, now: u64, spin: u64, chunk_us: u32) -> Head {
        let deadline = self.deadline(now);
        if now >= deadline {
            return Head::Run {
                deadline,
                late: now > deadline,
            };
        }
        let rest = deadline - now;
        if rest <= spin {
            return Head::Spin { deadline };
        }
        let us = ticks_to_us_floor(rest - spin, self.qpf)
            .min(chunk_us as u64)
            .max(1) as u32;
        Head::Sleep { deadline, us }
    }

    /// フレームを`start`に始めたことを知らせる。次の期限は`start`より後の最初の格子点になる。
    /// 戻り値: 飛ばした格子点の数
    pub fn started(&mut self, start: u64) -> u64 {
        let Some(grid) = self.grid else {
            return 0;
        };
        let j = grid.first_after(start);
        let skipped = j.saturating_sub(self.next.saturating_add(1));
        self.next = j.max(self.next.saturating_add(1));
        skipped
    }
}

pub fn ticks_to_us_floor(ticks: u64, qpf: u64) -> u64 {
    if qpf == 0 {
        return 0;
    }
    (ticks as u128 * 1_000_000 / qpf as u128).min(u64::MAX as u128) as u64
}

pub fn us_to_ticks_ceil(us: u64, qpf: u64) -> u64 {
    (us as u128 * qpf as u128)
        .div_ceil(1_000_000)
        .min(u64::MAX as u128) as u64
}

/// 画面の形。`mode = auto`でフレームの進め方を決めるのに使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Windowed,
    Fullscreen,
    /// フルスクリーンで、デバイスのPresentationIntervalがIMMEDIATE（垂直同期を取らない）。
    FullscreenImmediate,
    /// 読めなかった。
    Unknown,
}

/// D3DPRESENT_INTERVAL_IMMEDIATE。
pub const PRESENT_INTERVAL_IMMEDIATE: u32 = 0x8000_0000;

/// フルスクリーンが垂直同期を取るかどうかをデバイスのPresentationIntervalの値で見分ける。
/// DLLが読むのはゲームが持つpresent parametersのコピー（`0x004B3450`）の`+0x30`。CreateDeviceの後に`0x0042E089`の`rep movsl`が13ワードを書き、Resetにも同じコピーを渡す。
/// ゲームはフルスクリーンのとき`[0x4B30CC]`か`[0x4B36AC]`が0でなければIMMEDIATE（`0x0042DE4A`）、どちらも0なら1（`0x0042DE74`）を使う。IMMEDIATEで作れなければ1で作り直す（`0x0042DFE4`）。
pub fn fullscreen_screen(interval: u32) -> Screen {
    if interval == PRESENT_INTERVAL_IMMEDIATE {
        Screen::FullscreenImmediate
    } else {
        Screen::Fullscreen
    }
}

/// 設定のブロック`0x004B3488`の`+0xB1`（= `0x004B3539`）の1バイトから画面の形を決める。0 = フルスクリーン（ゲームの既定。`0x0041A8EE`）、1 = ウィンドウ。
///
/// ゲームがこの値を使う所:
/// - デバイスを作る関数`0x0042DD90`: `0x0042DDC2`で読む。0でなければ`0x0042DE94`へ飛び、`0x0042DEA1`でWindowedを1、SwapEffectを3（COPY）にする。0ならWindowedは0のままで、`[0x4B30CC]`も`[0x4B36AC]`も0ならリフレッシュを60、PresentationIntervalを1にする
/// - オプションの画面: 0と1を切り替える（`0x00427A0D`〜`0x00427A1F`と`0x00427C5D`〜`0x00427C6E`）
/// - 設定の読み込みの検査`0x0042F84B`: 2以上を断る
///
/// ゲームの分岐では0以外が全部ウィンドウになる。それでも2以上を`Unknown`（ゲーム自身に任せる）にするのはゲームでは起きない値なので正しく読めていないとみるため。
pub fn screen_from_flag(b: u8) -> Screen {
    match b {
        0 => Screen::Fullscreen,
        1 => Screen::Windowed,
        _ => Screen::Unknown,
    }
}

/// `mode = auto`のフレームの進め方。ウィンドウと垂直同期を取らないフルスクリーンでは`wait`の待ち方で待つ。ほかはゲーム自身の待ちと垂直同期に任せる。
pub fn auto_phase_with(s: Screen, wait: Phase) -> Phase {
    match s {
        Screen::Windowed | Screen::FullscreenImmediate => wait,
        Screen::Fullscreen | Screen::Unknown => Phase::Game,
    }
}

/// `mode = auto`でこのツールが待つときの待ち方（iniの`wait`）。`b`は寝ることで遅れるので選べない。
/// フレームの遅れが続いても途中で別の待ち方に変えない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitMode {
    /// `Phase::BHybrid`で待つ。
    Passive,
    /// `Phase::BSpin`で待つ。
    Active,
}

/// iniに`wait`がないときの待ち方。`b-hybrid`は`b-spin`より処理が軽い。入力から画面の差し替え（Present）の直前までの時間は中央値で少し長い。
pub const DEFAULT_WAIT: WaitMode = WaitMode::Passive;

impl WaitMode {
    pub const ALL: [WaitMode; 2] = [WaitMode::Passive, WaitMode::Active];

    pub fn name(self) -> &'static str {
        match self {
            WaitMode::Passive => "passive",
            WaitMode::Active => "active",
        }
    }

    pub fn from_name(s: &str) -> Option<WaitMode> {
        Self::ALL.into_iter().find(|w| w.name() == s)
    }

    pub fn phase(self) -> Phase {
        match self {
            WaitMode::Passive => Phase::BHybrid,
            WaitMode::Active => Phase::BSpin,
        }
    }
}

/// 垂直同期を取るかどうか（iniの`[pacing] vsync`）。ゲームがcustom.exeの設定を聞いたときにこのツールが代わりに答える。
/// ゲームは「垂直同期を取らない」の設定（Supervisor `+0x450` = `[0x4B3550]`のbit `0x20`）を関数`0x0042ED50`で読む。答えを替えるのは次の2か所:
/// - 起動時の設定の読み込み（`0x0042FB4D`）: 「取らない」なら`[0x4B36AC]`を1にして計測を飛ばし、フルスクリーンをIMMEDIATEで作る
/// - 計測の終わりの判定（`0x0042F2AD`）: 「取らない」なら計測の結果を見ない
///
/// 保存されている設定（`th09.cfg`）は変えない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vsync {
    /// custom.exeの設定のまま。
    Game,
    /// 垂直同期を取ると答える。計測とその結果の判定はゲーム自身のまま。
    On,
    /// 垂直同期を取らないと答える。
    Off,
}

pub const DEFAULT_VSYNC: Vsync = Vsync::Off;

impl Vsync {
    pub const ALL: [Vsync; 3] = [Vsync::Game, Vsync::On, Vsync::Off];

    pub fn name(self) -> &'static str {
        match self {
            Vsync::Game => "game",
            Vsync::On => "on",
            Vsync::Off => "off",
        }
    }

    pub fn from_name(s: &str) -> Option<Vsync> {
        Vsync::ALL.into_iter().find(|f| f.name() == s)
    }

    /// ゲームが聞く「垂直同期を取らないか」への答え。`saved`はcustom.exeの設定（bit `0x20`が1かどうか）。
    pub fn vsync_off(self, saved: bool) -> bool {
        match self {
            Vsync::Game => saved,
            Vsync::On => false,
            Vsync::Off => true,
        }
    }
}

/// `game_frame_due`がゲームの判断より早めにtrueになる幅（µs）。
/// 単精度の丸め（時刻の側で最大約15 µs、2^31を越えたQPCの側で約13 µs）と、このツールがQPCを読んでからゲームが読むまでの間を足しても余る大きさにした。
/// 早めた分は始まりで待ち始めるのが期限より最大この幅だけ前になるだけ。入力の読みがゲームの期限より前になることはない。
pub const GAME_DUE_EARLY_US: u32 = 200;

/// `GAME_DUE_EARLY_US`をカウントに直した値。`divisor`はQPFの下位32ビット。
pub fn game_due_early_ticks(divisor: u32) -> u32 {
    (u64::from(divisor) * u64::from(GAME_DUE_EARLY_US) / 1_000_000) as u32
}

/// ゲーム自身の時計に任せるフレーム（フルスクリーンと`cycle`の`game`の区間）で始まりのこの1回がフレームを始める見込みかどうか。
/// delay方式では相手の入力をフレームの始まりで待つ。その待ちをゲームがフレームを始める直前の1回でだけするために使う。
/// `qpc_low`: QPCの下位32ビット / `divisor`: QPFの下位32ビット（`[0x4B30C4]`） / `deadline_bits`: ゲームの期限（doubleのビット列）
///
/// ゲームの判断:
/// - 時計`0x0042CC90`は`qpc_low ÷ divisor`を単精度に丸める（制御ワード`0x007F`）
/// - do_frameは今が期限`+0x3C`を越えていれば始める。以下なら`Sleep(0)`して戻る（`0x0042DC59` `fcoml 0x3c(%esi)` → `0x0042DC64` `jne 0x42dd77`）
/// - 今が前の時刻`+0x34`より小さければ（時計の折り返し）、期限を今に書き換える（`0x0042DC56`）。この回は始めない
///
/// ここでは丸める前の`qpc_low ÷ divisor`が「期限 − `early_ticks`」を越えたかどうかを見る。
/// `early_ticks`を丸めの誤差と読む時刻の差より大きくしておけばゲームが始める回では必ずtrueになる。
/// 早すぎるtrueは出るが、そこで待っても同じtickで2度は待たない（`NetPlay::head_wait`）。
/// 折り返しの直後はfalseになり、ゲームが期限を書き換えた次の回でtrueになる。
/// `divisor`が0（timeGetTimeを使う経路）のときと、期限が負・NaN・無限のときはfalse（待たない）。
/// ゲームのスレッドで呼ぶのでx87のレジスタに触らないよう整数だけで計算する。
pub fn game_frame_due(qpc_low: u32, divisor: u32, deadline_bits: u64, early_ticks: u32) -> bool {
    if divisor == 0 {
        return false;
    }
    let exp = ((deadline_bits >> 52) & 0x7FF) as i32;
    let frac = deadline_bits & ((1u64 << 52) - 1);
    if deadline_bits >> 63 != 0 {
        return false;
    }
    if exp == 0x7FF {
        return false;
    }
    // 期限 = mant × 2^e。両辺に`divisor`を掛け、qpc_low + early_ticks > 期限 × divisor を整数で比べる。
    let (mant, e) = if exp == 0 {
        (frac, 1 - 1075)
    } else {
        (frac | (1u64 << 52), exp - 1075)
    };
    let lhs = u128::from(qpc_low) + u128::from(early_ticks);
    let rhs = u128::from(mant) * u128::from(divisor);
    if e >= 0 {
        return e < 40 && lhs > rhs << e;
    }
    let s = -e;
    // 右辺は1より小さい。下の左シフトが128ビットを越えるのもここで防ぐ。
    if s >= 94 {
        return lhs > 0;
    }
    (lhs << s) > rhs
}

/// 1フレームの進め方。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Phase {
    /// ゲーム自身の時計に任せる。
    Game,
    /// このツールが期限まで待つ。1 msずつ寝て、最後の1 msはQPCを読み続ける。
    B,
    /// 期限は`B`と同じ。寝ずに`Sleep(0)`でほかのスレッドへ譲りながら待つ。ゲーム自身の待ち方（`0x0042DD7B`）と同じ形。
    BSpin,
    /// 期限は`B`と同じ。期限の手前まで高分解能の待機タイマーで寝て処理を軽くする。その後は`Sleep(0)`で譲り、最後の1 msはQPCを読み続ける（`crate::pacing_hybrid`）。
    BHybrid,
}

pub const ALL_PHASES: [Phase; 4] = [Phase::Game, Phase::B, Phase::BSpin, Phase::BHybrid];

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Game => "game",
            Phase::B => "b",
            Phase::BSpin => "b-spin",
            Phase::BHybrid => "b-hybrid",
        }
    }

    pub fn from_name(s: &str) -> Option<Phase> {
        ALL_PHASES.into_iter().find(|p| p.name() == s)
    }

    /// DLLの記録のリングバッファに書く番号。0は「記録なし」。
    pub fn code(self) -> u32 {
        match self {
            Phase::Game => 1,
            Phase::B => 2,
            Phase::BSpin => 3,
            Phase::BHybrid => 4,
        }
    }

    pub fn from_code(c: u32) -> Option<Phase> {
        ALL_PHASES.into_iter().find(|p| p.code() == c)
    }
}

/// `mode = cycle`で入れ替える進め方の並び（重複なしの2〜4個）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CyclePhases {
    list: [Phase; 4],
    len: usize,
}

impl CyclePhases {
    pub const DEFAULT: CyclePhases = CyclePhases {
        list: [Phase::Game, Phase::B, Phase::BSpin, Phase::BSpin],
        len: 3,
    };

    pub fn new(phases: &[Phase]) -> Option<CyclePhases> {
        if !(2..=4).contains(&phases.len()) {
            return None;
        }
        for (i, p) in phases.iter().enumerate() {
            if phases[..i].contains(p) {
                return None;
            }
        }
        let mut list = [phases[0]; 4];
        list[..phases.len()].copy_from_slice(phases);
        Some(CyclePhases {
            list,
            len: phases.len(),
        })
    }

    pub fn as_slice(&self) -> &[Phase] {
        &self.list[..self.len]
    }

    pub fn text(&self) -> String {
        self.as_slice()
            .iter()
            .map(|p| p.name())
            .collect::<Vec<_>>()
            .join(" → ")
    }
}

/// `mode = cycle`で今の進め方を決める時計。ゲームのスレッドのフレームの始まりだけが触る。確保しない。
/// 進め方が変わるのはフレームの始まりだけなので1フレームの途中では変わらない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cycle {
    /// 1区間の長さ（カウント）。
    len: u64,
    phases: CyclePhases,
    idx: usize,
    /// 今の区間が始まった時刻。最初のフレームまでは`None`。
    since: Option<u64>,
}

impl Cycle {
    pub fn with_phases(qpf: u64, secs: u64, phases: CyclePhases) -> Option<Cycle> {
        let len = qpf.checked_mul(secs).filter(|&l| l > 0)?;
        Some(Cycle {
            len,
            phases,
            idx: 0,
            since: None,
        })
    }

    pub fn phase(&self) -> Phase {
        self.phases.as_slice()[self.idx]
    }

    /// フレームの最初の始まりで呼ぶ。今の区間が`len`カウント以上続いていれば次の進め方に替え、区間の始まりを`now`にする。遅れて替えても次の区間は短くしない。
    /// 戻り値: （このフレームの進め方、替えたかどうか）
    pub fn at_frame(&mut self, now: u64) -> (Phase, bool) {
        let Some(since) = self.since else {
            self.since = Some(now);
            return (self.phase(), false);
        };
        if now.saturating_sub(since) >= self.len {
            self.idx = (self.idx + 1) % self.phases.as_slice().len();
            self.since = Some(now);
            return (self.phase(), true);
        }
        (self.phase(), false)
    }
}

/// リプレイ再生中にSkipとSlowを押している間のfpsの既定（iniの`replay_skip_fps`と`replay_slow_fps`）。
pub const DEFAULT_REPLAY_SKIP_FPS: u64 = 240;
pub const DEFAULT_REPLAY_SLOW_FPS: u64 = 30;
pub const MAX_REPLAY_SKIP_FPS: u64 = 6_000;
/// リプレイを再生しているときのグローバル状態`0x004A7EC4`の下位バイト。タイトルのデモは`0x0E`、試合中は`0x04`。
pub const REPLAY_PLAYING_STATE: u8 = 0x0C;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaySpeed {
    Normal,
    /// Skipのボタン（キーボードはCtrl）を押している間。
    Skip,
    /// Slowのボタン（キーボードはShift）を押している間。
    Slow,
}

/// 再生の速さを決めるためにゲームから読んだ値。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayRead {
    pub global_state: u8,
    /// 1Pの入力ワード（`INPUT_MANAGERS[0] + IM_CUR`）。
    pub cur: u16,
    /// 対戦か観戦のセッションがあるかどうか。
    pub net_session: bool,
}

/// 再生の速さ。リプレイを再生していないときと対戦・観戦のセッションがあるときは`None`。SkipとSlowを両方押していれば`Skip`。
pub fn replay_speed(global_state: u8, cur: u16, net_session: bool) -> Option<ReplaySpeed> {
    if net_session || global_state != REPLAY_PLAYING_STATE {
        return None;
    }
    Some(if cur & keys::CTRL != 0 {
        ReplaySpeed::Skip
    } else if cur & keys::SHIFT != 0 {
        ReplaySpeed::Slow
    } else {
        ReplaySpeed::Normal
    })
}

/// Skipを押している間1回の表示の中で余分に進めるゲームの更新の数。
/// 表示は`grid_fps`のままにし、ゲームの更新だけを平均で`skip_fps ÷ grid_fps`倍にする。割り切れない分は`carry`に残して次の表示へ回す。`carry`は呼び手が持ち続ける。
/// 上限は`REPLAY_MAX_EXTRA`（観戦者の早送りの上限とは別の値）。`skip_fps`が`grid_fps`以下なら0。
pub fn replay_extra_updates(skip_fps: u64, grid_fps: u64, carry: &mut u64) -> u32 {
    if grid_fps == 0 {
        return 0;
    }
    *carry = carry.saturating_add(skip_fps);
    let total = *carry / grid_fps;
    *carry %= grid_fps;
    total
        .saturating_sub(1)
        .min(u64::from(crate::spectate_pace::REPLAY_MAX_EXTRA)) as u32
}

/// 1回のリプレイ再生で、速さごとに進めたフレームの数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReplayFrames {
    pub normal: u32,
    pub skip: u32,
    pub slow: u32,
}

impl ReplayFrames {
    pub fn add(&mut self, s: ReplaySpeed) {
        let n = match s {
            ReplaySpeed::Normal => &mut self.normal,
            ReplaySpeed::Skip => &mut self.skip,
            ReplaySpeed::Slow => &mut self.slow,
        };
        *n = n.saturating_add(1);
    }

    pub fn is_empty(&self) -> bool {
        *self == ReplayFrames::default()
    }

    /// 本ログの詳細の行。
    pub fn line(&self) -> String {
        format!(
            "ペース: リプレイ再生のフレーム数 通常 {} / 高速 {} / 低速 {}",
            self.normal, self.skip, self.slow
        )
    }
}

#[cfg(test)]
mod tests;
