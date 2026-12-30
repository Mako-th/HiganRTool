//! 古いリプレイのチャージ型を直すツール`HiganRTool_replay_fix.exe`の入口。処理は`higanrtool_replay_fix`と`higanr_core::replay_rewrite`にある。
//! コンソールは出さない。`--batch`ではウィンドウも出さず、結果を終了コードと`--log`のファイルで返す。
#![windows_subsystem = "windows"]

#[cfg(windows)]
mod win;

#[cfg(windows)]
fn main() {
    std::process::exit(win::main());
}

#[cfg(not(windows))]
fn main() {
    eprintln!("replay_fix runs on Windows only.");
    std::process::exit(2);
}
