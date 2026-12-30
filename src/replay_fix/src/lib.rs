//! 古いリプレイのチャージ型を直すツール（`HiganRTool_replay_fix.exe`）のうちWin32に依存しない部分。Linuxでも`cargo test`できるように分けている。
//! - `model`: 画面の状態と出力先の決め方
//! - `text`: 画面の文
//! - `scan`: リプレイの一覧
//! - `work`: リプレイの読み書き
//! - `cli`: 引数と`--batch`
//!
//! ウィンドウは`main.rs`側の`win`（Windowsだけ）にある。リプレイの中身の書き換えは`higanr_core::replay_rewrite`。
#![forbid(unsafe_code)]

pub mod cli;
pub mod model;
pub mod scan;
pub mod text;
pub mod work;
