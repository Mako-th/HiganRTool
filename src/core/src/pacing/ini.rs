//! iniの`[pacing]`を読む。

use super::{
    CyclePhases, DEFAULT_FPS, DEFAULT_REPLAY_SKIP_FPS, DEFAULT_REPLAY_SLOW_FPS, DEFAULT_VSYNC,
    DEFAULT_WAIT, MAX_FPS, MAX_REPLAY_SKIP_FPS, MIN_FPS, Phase, Vsync, WaitMode,
};
use crate::ini::Ini;
use crate::num_text::int_in;
use crate::pacing_hybrid::{HYBRID_KEYS, HybridParams};
use std::ops::RangeInclusive;

pub const SECTION: &str = "pacing";
/// `[pacing]`に書けるキー。これと`pacing_hybrid::HYBRID_KEYS`のほかは誤りにする。綴りを間違えたまま既定の設定で動いてしまうのを防ぐ。
const KEYS: [&str; 8] = [
    "mode",
    "fps",
    "cycle_secs",
    "cycle_phases",
    "wait",
    "vsync",
    "replay_skip_fps",
    "replay_slow_fps",
];

/// `mode = cycle`の1区間の秒数の既定。6分のマッチなら3つの進め方が4区間ずつ入る。
pub const DEFAULT_CYCLE_SECS: u64 = 30;
/// `cycle_secs`の範囲。1区間が短すぎると進め方を替えた直後のフレームばかりになる。上限はDLLの計測の上限（`observe::SCRIPT_MAX_SECONDS`）の3倍。
pub const MIN_CYCLE_SECS: u64 = 1;
pub const MAX_CYCLE_SECS: u64 = 3_600;

/// `mode`を書かないときとiniや`[pacing]`がないときの進め方。
/// - ウィンドウと垂直同期を取らないフルスクリーンで`b`を使わないのは寝ることで遅れるため。`b`は入力からPresentの直前までの時間の99%点が`game`より約500 µs長かった。`b-spin`は`game`と同じだったが、論理コア1つを使い続ける（元の花映塚も同じ）
/// - 垂直同期を取るフルスクリーンをゲームに任せるのはPresentが垂直同期を待つため。60 fpsの期限でも待つと走査線と干渉する見込み
pub const DEFAULT_MODE: Mode = Mode::Auto;

/// iniの`mode`。`Game`・`B`・`BSpin`・`BHybrid`の待ち方は`Phase`と同じ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Game,
    B,
    BSpin,
    /// 測定用。`cycle_secs`ごとに進め方を入れ替える。並びの既定はgame → b → b-spinで、`cycle_phases`で変えられる。
    Cycle,
    BHybrid,
    /// フレームごとに画面の形（`Screen`）を読む。ウィンドウと垂直同期を取らないフルスクリーンでは`wait`の待ち方で待つ。垂直同期を取るフルスクリーンと読めないときはゲーム自身の時計に任せる。
    /// DLLの設置（`install`）のときに1回だけ読むのでは足りない。花映塚が設定を読み込む（WinMainの`0x0042E4D0`）より前に設置が走ることがあり、そのときの値は0（フルスクリーン）に見えるため。
    Auto,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Game => "game",
            Mode::B => "b",
            Mode::BSpin => "b-spin",
            Mode::Cycle => "cycle",
            Mode::Auto => "auto",
            Mode::BHybrid => "b-hybrid",
        }
    }

    pub fn from_name(s: &str) -> Option<Mode> {
        [
            Mode::Game,
            Mode::B,
            Mode::BSpin,
            Mode::Cycle,
            Mode::Auto,
            Mode::BHybrid,
        ]
        .into_iter()
        .find(|m| m.name().eq_ignore_ascii_case(s))
    }

    /// DLLがゲームのフレームの始まり（`0x0042DC44`）をフックするかどうか。`auto`はゲームに任せるフレームでもフックしたままにしてフックの中からゲーム自身の時計へ任せる。
    pub fn uses_head(self) -> bool {
        self != Mode::Game
    }

    /// リプレイ再生の速さ（`replay_skip_fps`と`replay_slow_fps`）を変えられるかどうか。このツールが期限を決める`mode`だけが変えられる。`game`と測定用の`cycle`では変えない。
    pub fn paces_replay(self) -> bool {
        matches!(self, Mode::Auto | Mode::B | Mode::BSpin | Mode::BHybrid)
    }

    /// いつも同じ進め方ならそれを返す。区間やフレームごとに変わる`cycle`と`auto`は`None`。
    pub fn fixed_phase(self) -> Option<Phase> {
        match self {
            Mode::Game => Some(Phase::Game),
            Mode::B => Some(Phase::B),
            Mode::BSpin => Some(Phase::BSpin),
            Mode::BHybrid => Some(Phase::BHybrid),
            Mode::Cycle | Mode::Auto => None,
        }
    }
}

/// `cycle_phases`を読む。`game, b, b-spin`のように進め方の名前をカンマで区切る。大文字と小文字は区別する。
pub fn parse_cycle_phases(v: &str) -> Result<CyclePhases, String> {
    let names: Vec<&str> = v.split(',').map(str::trim).collect();
    let mut phases = Vec::with_capacity(names.len());
    for n in &names {
        phases.push(Phase::from_name(n).ok_or(format!(
            "cycle_phases の {n:?} は game / b / b-spin / b-hybrid のどれでもありません"
        ))?);
    }
    CyclePhases::new(&phases).ok_or(format!(
        "cycle_phases の値 {v:?} は 2〜4 個の重複しない方式にしてください（例 b-spin, b-hybrid）"
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacingIni {
    pub mode: Mode,
    /// 1秒あたりのフレーム数。`game`・`cycle`・`auto`では必ず`DEFAULT_FPS`（ほかの値は`mode_from_ini`が断る）。
    pub fps: u64,
    pub cycle_secs: u64,
    pub cycle_phases: CyclePhases,
    /// `auto`でこのツールが待つときの待ち方。ほかの`mode`では使わない。
    pub wait: WaitMode,
    pub vsync: Vsync,
    /// リプレイ再生中にSkipを押している間のfps。
    pub replay_skip_fps: u64,
    /// リプレイ再生中にSlowを押している間のfps。
    pub replay_slow_fps: u64,
    pub hybrid: HybridParams,
}

impl PacingIni {
    /// `[pacing]`がないときの値。DLLもiniがないときにこれを使う。
    pub const DEFAULT: PacingIni = PacingIni {
        mode: DEFAULT_MODE,
        fps: DEFAULT_FPS,
        cycle_secs: DEFAULT_CYCLE_SECS,
        cycle_phases: CyclePhases::DEFAULT,
        wait: DEFAULT_WAIT,
        vsync: DEFAULT_VSYNC,
        replay_skip_fps: DEFAULT_REPLAY_SKIP_FPS,
        replay_slow_fps: DEFAULT_REPLAY_SLOW_FPS,
        hybrid: HybridParams::DEFAULT,
    };

    /// `b-hybrid`で待つフレームがありうるかどうか。
    pub fn uses_hybrid(&self) -> bool {
        match self.mode {
            Mode::BHybrid => true,
            Mode::Auto => self.wait.phase() == Phase::BHybrid,
            Mode::Cycle => self.cycle_phases.as_slice().contains(&Phase::BHybrid),
            Mode::Game | Mode::B | Mode::BSpin => false,
        }
    }
}

/// `fps`を読む。`pacing_sum --fps`も同じ読み方をする。
pub fn parse_fps(v: &str) -> Result<u64, String> {
    parse_ranged("fps", DEFAULT_FPS, MIN_FPS..=MAX_FPS, v)
}

/// 10進の整数を読む。読めないか`range`の外ならキーの名前・範囲・既定を書いた理由を返す。
fn parse_ranged(
    key: &str,
    default: u64,
    range: RangeInclusive<u64>,
    v: &str,
) -> Result<u64, String> {
    let (min, max) = (*range.start(), *range.end());
    int_in(v.trim(), range).ok_or_else(|| {
        format!("{key} の値 {v:?} は {min}〜{max} の整数にしてください（既定 {default}）")
    })
}

pub fn parse_cycle_secs(v: &str) -> Result<u64, String> {
    let range = MIN_CYCLE_SECS..=MAX_CYCLE_SECS;
    parse_ranged("cycle_secs", DEFAULT_CYCLE_SECS, range, v)
}

/// `[pacing]`を読む。カテゴリがなければ`PacingIni::DEFAULT`。
/// 次のキーは効かない`mode`に書いたら誤りにする。書いたのに効かないまま動くのを防ぐ。
/// - `fps`: `b`・`b-spin`・`b-hybrid`だけ。ほかはゲーム自身のペース（60 fps）のフレームを含むので60以外を断る
/// - `cycle_secs`・`cycle_phases`: `cycle`だけ
/// - `hybrid_*`: `b-hybrid`のフレームがありうるとき（`PacingIni::uses_hybrid`）だけ
///
/// `wait`・`vsync`・`replay_skip_fps`・`replay_slow_fps`はどの`mode`でも書ける。配布するiniに行があるので利用者が`mode`だけを書き換えても断らないようにする。
/// `wait`が効くのは`auto`だけ。`replay_*`が効くのは`auto`・`b`・`b-spin`・`b-hybrid`のリプレイ再生中だけ（`Mode::paces_replay`）。
pub fn mode_from_ini(ini: &Ini) -> Result<PacingIni, String> {
    if !ini.has_section(SECTION) {
        return Ok(PacingIni::DEFAULT);
    }
    for (k, line) in ini.keys(SECTION) {
        if !KEYS.contains(&k) && !HYBRID_KEYS.iter().any(|h| h.name == k) {
            let all: Vec<&str> = KEYS
                .iter()
                .copied()
                .chain(HYBRID_KEYS.iter().map(|h| h.name))
                .collect();
            return Err(format!(
                "[{SECTION}] の {line} 行目のキー {k:?} の記法が不適切です（使用可能なキー: {}）",
                all.join(" / ")
            ));
        }
    }
    let mode = match ini.get(SECTION, "mode") {
        None => DEFAULT_MODE,
        Some(v) => Mode::from_name(v).ok_or(format!(
            "[{SECTION}] の mode の値 {v:?} は game / b / b-spin / b-hybrid / cycle / auto のどれかにしてください"
        ))?,
    };
    let fps = match ini.get(SECTION, "fps") {
        None => DEFAULT_FPS,
        Some(v) => parse_fps(v).map_err(|e| format!("[{SECTION}] の {e}"))?,
    };
    if matches!(mode, Mode::Game | Mode::Cycle | Mode::Auto) && fps != DEFAULT_FPS {
        return Err(format!(
            "[{SECTION}] の fps = {fps} は mode = b / b-spin / b-hybrid のときだけ有効です（mode = {} はゲーム自身の {DEFAULT_FPS} fps の区間を含みます）",
            mode.name()
        ));
    }
    let only_for = |key: &str, ok: bool, want: &str| -> Result<(), String> {
        if ini.get(SECTION, key).is_some() && !ok {
            return Err(format!(
                "[{SECTION}] の {key} は {want} のときだけ書けます（mode = {}）",
                mode.name()
            ));
        }
        Ok(())
    };
    only_for("cycle_secs", mode == Mode::Cycle, "mode = cycle")?;
    only_for("cycle_phases", mode == Mode::Cycle, "mode = cycle")?;
    let cycle_secs = match ini.get(SECTION, "cycle_secs") {
        None => DEFAULT_CYCLE_SECS,
        Some(v) => parse_cycle_secs(v).map_err(|e| format!("[{SECTION}] の {e}"))?,
    };
    let cycle_phases = match ini.get(SECTION, "cycle_phases") {
        None => CyclePhases::DEFAULT,
        Some(v) => parse_cycle_phases(v).map_err(|e| format!("[{SECTION}] の {e}"))?,
    };
    let wait = match ini.get(SECTION, "wait") {
        None => DEFAULT_WAIT,
        Some(v) => WaitMode::from_name(v.trim()).ok_or(format!(
            "[{SECTION}] の wait の値 {v:?} は passive / active のどちらかにしてください"
        ))?,
    };
    let vsync = match ini.get(SECTION, "vsync") {
        None => DEFAULT_VSYNC,
        Some(v) => Vsync::from_name(v.trim()).ok_or(format!(
            "[{SECTION}] の vsync の値 {v:?} は game / on / off のどれかにしてください"
        ))?,
    };
    let replay_skip_fps = match ini.get(SECTION, "replay_skip_fps") {
        None => DEFAULT_REPLAY_SKIP_FPS,
        Some(v) => parse_ranged(
            "replay_skip_fps",
            DEFAULT_REPLAY_SKIP_FPS,
            MIN_FPS..=MAX_REPLAY_SKIP_FPS,
            v,
        )
        .map_err(|e| format!("[{SECTION}] の {e}"))?,
    };
    let replay_slow_fps = match ini.get(SECTION, "replay_slow_fps") {
        None => DEFAULT_REPLAY_SLOW_FPS,
        Some(v) => parse_ranged(
            "replay_slow_fps",
            DEFAULT_REPLAY_SLOW_FPS,
            MIN_FPS..=MAX_FPS,
            v,
        )
        .map_err(|e| format!("[{SECTION}] の {e}"))?,
    };
    let mut cfg = PacingIni {
        mode,
        fps,
        cycle_secs,
        cycle_phases,
        wait,
        vsync,
        replay_skip_fps,
        replay_slow_fps,
        hybrid: HybridParams::DEFAULT,
    };
    for k in &HYBRID_KEYS {
        only_for(
            k.name,
            cfg.uses_hybrid(),
            "b-hybrid のフレームがある形（mode = b-hybrid、mode = auto で wait = passive、mode = cycle で cycle_phases に b-hybrid）",
        )?;
        if let Some(v) = ini.get(SECTION, k.name) {
            cfg.hybrid
                .set(k.name, v)
                .map_err(|e| format!("[{SECTION}] の {e}"))?;
        }
    }
    cfg.hybrid
        .check()
        .map_err(|e| format!("[{SECTION}] の {e}"))?;
    Ok(cfg)
}
