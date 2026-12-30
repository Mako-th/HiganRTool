//! 同じ対戦を保存した2〜3台のリプレイの印（`HGRT`）からラウンドの記録（長さ・勝者・ライフ・C2+C3・ボス・リバーサル・スコア）を並べて比べるツール。
//! a・bはrollbackの2台、cは素の花映塚と同じ経路で進む観戦者。a = b ≠ c ならrollbackの状態が素の花映塚と違う。比べ方は`higanr_core::replay_mark_cmp`。
//! リプレイは読むだけ。プレイヤー名と日付は出さない（ファイル名だけ）。
//!
//! 使い方: `replay_mark_cmp [--since <UNIX 秒>] [--skip-abort] [--inputs] <a> <b> [<c>]`
//! - `<a>` `<b>` `<c>`: その台のリプレイ（`.rpy`）1本か、フォルダ（中のフォルダもたどって`.rpy`を全部集める）。台ごとに印のstartの順に並べ、同じ番目どうしを同じマッチとして比べる
//! - `--since`: startがこのUNIX秒より前の印を除く。印が読めないリプレイも理由を標準エラーに出して除く（`--since`がなければ断る）。startのない印があれば断る
//! - `--skip-abort`: 1Pから見た結果がabortのリプレイ（途中で終わったマッチ）を除く
//! - `--inputs`: リプレイの入力ワードも台どうしで比べる
//!
//! 終了コード:
//! - 0: 全部の台に同じ本数があり、全部のマッチが全部の台で一致した
//! - 1: 違いか本数の差がある。またはラウンドの記録が0件のリプレイがある
//! - 2: 使い方の誤りか読めないファイル
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use higanr_core::replay::{MAX_REPLAY_FILE, MatchResult};
use higanr_core::replay_mark_cmp::{self as cmp, Device, Entry};

const USAGE: &str = "使い方:\n  replay_mark_cmp [--since <UNIX 秒>] [--skip-abort] [--inputs] <a> <b> [<c>]\n  各引数はリプレイ（.rpy）1 本かフォルダ";

/// 1台あたりに集めるリプレイの上限。フォルダの指定を間違えたときに保管庫の全部を読まないため。
const MAX_FILES: usize = 400;
/// フォルダをたどる深さの上限。保管庫は「相手の名前のフォルダ」の1階層。
const MAX_DEPTH: usize = 4;

#[derive(Debug, Default)]
struct Args {
    since: Option<u64>,
    inputs: bool,
    skip_abort: bool,
    paths: Vec<String>,
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = args.iter();
    while let Some(x) = it.next() {
        match x.as_str() {
            "--since" => {
                let v = it.next().ok_or("--since に値が要る")?;
                a.since = Some(v.parse().map_err(|_| "--since は UNIX 秒（10 進）")?);
            }
            "--inputs" => a.inputs = true,
            "--skip-abort" => a.skip_abort = true,
            s if s.starts_with("--") => return Err(format!("知らない引数 {s}")),
            s => a.paths.push(s.to_string()),
        }
    }
    if !(2..=3).contains(&a.paths.len()) {
        return Err(format!(
            "台は 2 つか 3 つ（a b [c]）。{} 個渡された",
            a.paths.len()
        ));
    }
    Ok(a)
}

fn collect(path: &Path, depth: usize, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let meta =
        std::fs::metadata(path).map_err(|e| format!("{} を読めない: {e}", path.display()))?;
    if meta.is_file() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    if depth > MAX_DEPTH {
        return Err(format!(
            "{} は深すぎる（{MAX_DEPTH} 段まで）",
            path.display()
        ));
    }
    let mut names: Vec<PathBuf> = std::fs::read_dir(path)
        .map_err(|e| format!("{} を開けない: {e}", path.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    names.sort();
    for p in names {
        let is_dir = std::fs::metadata(&p).is_ok_and(|m| m.is_dir());
        if is_dir {
            collect(&p, depth + 1, out)?;
        } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("rpy")) {
            out.push(p);
        }
        if out.len() > MAX_FILES {
            return Err(format!(
                "リプレイが {MAX_FILES} 本を超えた（指定が広すぎる）"
            ));
        }
    }
    Ok(())
}

fn load(label: &str, path: &str, a: &Args) -> Result<Device, String> {
    let mut files = Vec::new();
    collect(Path::new(path), 0, &mut files)?;
    if files.is_empty() {
        return Err(format!("{label}: {path} にリプレイ（.rpy）が無い"));
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut skipped_abort = 0usize;
    for f in &files {
        let meta = std::fs::metadata(f).map_err(|e| format!("{} を読めない: {e}", f.display()))?;
        if meta.len() > MAX_REPLAY_FILE {
            return Err(format!("{} が大きすぎる（{} B）", f.display(), meta.len()));
        }
        let bytes = std::fs::read(f).map_err(|e| format!("{} を読めない: {e}", f.display()))?;
        let name = f
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let e = match cmp::entry_from_bytes(&name, &bytes, a.inputs) {
            Ok(e) => e,
            // 前に実行したときのリプレイ（印が古いかない）が残っていても今回の分だけを比べられるように除いて続ける。除いたことは標準エラーに出す。
            Err(why) if a.since.is_some() => {
                eprintln!("{label}: 読めないので除いた — {why}");
                continue;
            }
            Err(why) => return Err(format!("{label}: {why}")),
        };
        if let Some(since) = a.since {
            match e.start_utc {
                None => {
                    return Err(format!(
                        "{label}: {name} の印に start が無いので --since で絞れない"
                    ));
                }
                Some(t) if t < since => continue,
                Some(_) => {}
            }
        }
        if a.skip_abort && e.p1_result == MatchResult::Abort {
            skipped_abort += 1;
            continue;
        }
        entries.push(e);
    }
    if skipped_abort > 0 {
        eprintln!("{label}: abort のリプレイ {skipped_abort} 本を除いた");
    }
    cmp::sort_entries(&mut entries);
    Ok(Device {
        label: label.to_string(),
        entries,
    })
}

fn run(args: &[String]) -> Result<bool, String> {
    let a = parse_args(args)?;
    let labels = ["a", "b", "c"];
    let mut devs = Vec::new();
    for (label, path) in labels.iter().zip(&a.paths) {
        devs.push(load(label, path, &a)?);
    }
    let r = cmp::report(&devs, a.inputs);
    print!("{}", r.text);
    Ok(r.all_equal)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("{e}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
