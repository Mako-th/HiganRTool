//! `pacing`の検査が共に使う定数と補助（検査の本体は`tests/`の下）。

use super::csv::Series;
use super::*;

const QPFS: [u64; 6] = [
    10_000_000,
    3_579_545,
    14_318_180,
    2_148_437,
    24_000_000,
    2_999_999_987,
];

const FPSES: [u64; 4] = [MIN_FPS, DEFAULT_FPS, 240, MAX_FPS];

/// 花映塚の時計が今を期限より後とみるかどうかを単精度の丸めまで同じ計算で求める。
/// ゲームはQPCの下位32ビットを`fildl`で符号つきに読み、負なら2^32を足す。足したときと割ったときに単精度に丸まる。
fn game_runs(qpc_low: u32, divisor: u32, deadline: f64) -> bool {
    let l = if qpc_low >= 1 << 31 {
        f64::from(qpc_low as f32)
    } else {
        f64::from(qpc_low)
    };
    let now = f64::from((l / f64::from(divisor)) as f32);
    now > deadline
}

fn next_deadline(d: f64) -> f64 {
    f64::from((d + 1.0 / 60.0) as f32)
}

mod csv;
mod grid;
mod ini;
