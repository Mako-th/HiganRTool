//! 自動保存したリプレイが素の花映塚で元の試合どおりに再生されたかを検証するツール。
//! リプレイの印（`HGRT`）のラウンドの記録（`r1`〜）と、DLLが再生中に同じtickで読んでログに書いた値（`再生の照合:`の行）を項目ごとに比べる。比べ方は`higanr_core::replay_playcheck`。
//! ファイルは読むだけ。プレイヤー名と日付は出さない（ファイル名だけ）。
//!
//! 使い方: `replay_playcheck <リプレイ.rpy> <ログ>`
//! `<ログ>`はDLLの本ログ（`dll_*.log`）。再生の行が複数あれば次の順で選び、どれで選んだかを出す:
//! 1. ヘッダ（日付・名前）が合う行
//! 2. ヘッダで見分けられなければラウンドの長さが合う行
//! 3. どちらもなければ最後の行
//!
//! 終了コード: 0 = 全部一致、1 = 違いあり、2 = 使い方の誤りか読めないファイルか比べる材料がない。
#![forbid(unsafe_code)]

use std::process::ExitCode;

use higanr_core::replay::MAX_REPLAY_FILE;
use higanr_core::replay_playcheck as pc;

const USAGE: &str = "使い方:\n  replay_playcheck <リプレイ.rpy> <ログ>";

/// これより大きいログは読まない。指定を間違えたときにメモリを使い切らないため。
const MAX_LOG: u64 = 256 << 20;

fn read(path: &str, max: u64) -> Result<Vec<u8>, String> {
    let len = std::fs::metadata(path)
        .map_err(|e| format!("{path} を開けない: {e}"))?
        .len();
    if len > max {
        return Err(format!("{path} が大きすぎる（{len} バイト）"));
    }
    std::fs::read(path).map_err(|e| format!("{path} を読めない: {e}"))
}

fn run(args: &[String]) -> Result<bool, String> {
    let [rpy, log] = args else {
        return Err(USAGE.to_string());
    };
    let bytes = read(rpy, MAX_REPLAY_FILE)?;
    let name = std::path::Path::new(rpy)
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let r = pc::ref_from_bytes(&name, &bytes)?;
    let log_bytes = read(log, MAX_LOG)?;
    let report = pc::run(&r, &String::from_utf8_lossy(&log_bytes))?;
    print!("{}", report.text);
    Ok(report.equal)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(2)
        }
    }
}
