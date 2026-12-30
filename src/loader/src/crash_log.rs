//! ローダーの段階ログ（`logs\loader_YYYYMMDD.log`）。起動の手順を1行ずつ残し、パニックと未処理の例外も書く。書けなくても起動は続ける。
//!
//! このツールをゲームのフォルダの中に置いた人のゲームのフォルダには何も作らない。そのためファイルをすぐには開かない。
//! 1. ゲームのフォルダが分かるまで行をメモリにためる
//! 2. 分かったら`StageLog::decide`で決める。ログのフォルダがゲームのフォルダの外ならファイルを開いてためた行を書く。中なら何も書かない
//!
//! 個人を特定できる文字は`Scrub`で伏せる。ゲームのパスは書かない。

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use higanr_core::lang::Lang;
use higanr_core::log_days::{is_expired as date_is_expired, parse_date8};
use higanr_core::log_scrub::Scrub;

pub use higanr_core::log_days::KEEP_LOG_DAYS;

pub const LOG_PREFIX: &str = "loader_";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalStamp {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
    pub millis: u16,
}

pub fn log_file_name(t: &LocalStamp) -> String {
    format!("{LOG_PREFIX}{:04}{:02}{:02}.log", t.year, t.month, t.day)
}

/// 消してよい古い段階ログかどうか。`loader_YYYYMMDD.log`の日付が今日から`keep_days`日より前ならtrue。
/// 名前の形が違うファイルは消さない。日付が今日より先のものも、時計を戻した場合があるので消さない。
pub fn is_expired(name: &str, today: &LocalStamp, keep_days: i64) -> bool {
    let Some(date) = name
        .strip_prefix(LOG_PREFIX)
        .and_then(|r| r.strip_suffix(".log"))
        .and_then(parse_date8)
    else {
        return false;
    };
    let today = (
        i64::from(today.year),
        i64::from(today.month),
        i64::from(today.day),
    );
    date_is_expired(today, date, keep_days)
}

/// `dir`の直下の古い段階ログを消す。戻り値は（消した数, 消せなかった数）。
pub fn prune(dir: &Path, today: &LocalStamp, keep_days: i64) -> (usize, usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let (mut removed, mut failed) = (0, 0);
    for e in entries.flatten() {
        let is_file = e.file_type().is_ok_and(|t| t.is_file());
        let expired = e
            .file_name()
            .to_str()
            .is_some_and(|n| is_expired(n, today, keep_days));
        if !(is_file && expired) {
            continue;
        }
        match std::fs::remove_file(e.path()) {
            Ok(()) => removed += 1,
            Err(_) => failed += 1,
        }
    }
    (removed, failed)
}

/// ファイルを開く前にためる行の上限。起動の手順は数十行なのでこれを超えるのは異常。超えた分は捨てて数だけ残す。
const MAX_PENDING: usize = 400;

/// ファイルを開く前にためた1行。`Header`は起動の区切りの行で、時刻も伏せ字も付けずに書く。
enum Pending {
    Header(String),
    Line(LocalStamp, String),
}

enum State {
    /// ゲームのフォルダが分かるのを待っている。ファイルもフォルダも作らない。`dropped`は上限を超えて捨てた行の数。
    Waiting {
        lines: Vec<Pending>,
        dropped: usize,
    },
    Writing(File),
    /// 書かない。値は理由（ゲームのフォルダの中か、開けなかった）。
    Silent(Decision),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Opened,
    /// ログのフォルダがゲームのフォルダの中なのでファイルを作らない。
    InGameFolder,
    /// フォルダを作れないかファイルを開けない。
    OpenFailed,
}

fn stamp_text(t: &LocalStamp) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03} ",
        t.hour, t.minute, t.second, t.millis
    )
}

/// 段階ログ。1行ごとにOSへ渡すので直後にプロセスが落ちても行が残る。ファイルを開けなかったときは何もしない。
pub struct StageLog {
    dir: PathBuf,
    state: State,
    scrub: Scrub,
    clock: fn() -> LocalStamp,
}

impl StageLog {
    /// まだファイルにもフォルダにも触らない。`decide`を呼ぶまでの行はメモリにためる。
    pub fn new(dir: &Path, clock: fn() -> LocalStamp, scrub: Scrub) -> StageLog {
        StageLog {
            dir: dir.to_path_buf(),
            state: State::Waiting {
                lines: Vec::new(),
                dropped: 0,
            },
            scrub,
            clock,
        }
    }

    /// ログを書くかどうかを決める。`inside_game_folder`はログのフォルダがゲームのフォルダの中かどうか。
    /// 外ならフォルダとファイルを作ってためた行を書く。中なら以後も何も書かない。決めた後に呼んでも結果は変わらない。
    pub fn decide(&mut self, inside_game_folder: bool) -> Decision {
        if !self.is_waiting() {
            return self.decision();
        }
        let State::Waiting { lines, dropped } =
            std::mem::replace(&mut self.state, State::Silent(Decision::OpenFailed))
        else {
            return Decision::OpenFailed;
        };
        if inside_game_folder {
            self.state = State::Silent(Decision::InGameFolder);
            return Decision::InGameFolder;
        }
        let _ = std::fs::create_dir_all(&self.dir);
        let Ok(file) = OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.dir.join(log_file_name(&(self.clock)())))
        else {
            return Decision::OpenFailed;
        };
        self.state = State::Writing(file);
        for l in lines {
            match l {
                Pending::Header(h) => self.write_raw(&h),
                Pending::Line(t, text) => {
                    let line = format!("{}{}", stamp_text(&t), self.scrub.line(&text));
                    self.write_raw(&line);
                }
            }
        }
        if dropped > 0 {
            self.line(&format!(
                "開く前に貯めきれなかった行を {dropped} 行捨てた（上限 {MAX_PENDING} 行）"
            ));
        }
        Decision::Opened
    }

    fn decision(&self) -> Decision {
        match &self.state {
            State::Writing(_) => Decision::Opened,
            State::Silent(d) => *d,
            State::Waiting { .. } => Decision::OpenFailed,
        }
    }

    #[cfg(test)]
    pub fn is_open(&self) -> bool {
        matches!(self.state, State::Writing(_))
    }

    /// ゲームのフォルダが分かるのを待っていて行をためている間かどうか。
    pub fn is_waiting(&self) -> bool {
        matches!(self.state, State::Waiting { .. })
    }

    /// これより後の行で`path`で始まる文字列を`label`に置き換える。ためた行も書き出すときに置き換わる。
    pub fn hide_dir(&mut self, path: &str, label: &str) {
        self.scrub = std::mem::take(&mut self.scrub).dir(path, label);
    }

    /// 同じファイルを指す別のハンドル。未処理の例外のフィルターが書くのに使う。開いていなければ`None`。
    pub fn clone_file(&self) -> Option<File> {
        match &self.state {
            State::Writing(f) => f.try_clone().ok(),
            _ => None,
        }
    }

    /// 起動の区切りの行を書く。同じ日の起動は同じファイルに続くのでどこからが今回かを見分けるため。
    pub fn begin_run(&mut self, pid: u32) {
        let t = (self.clock)();
        let head = format!(
            "==== 起動 pid {pid} / {:04}-{:02}-{:02} {:02}:{:02}:{:02} ====",
            t.year, t.month, t.day, t.hour, t.minute, t.second
        );
        match &mut self.state {
            State::Waiting { lines, .. } => lines.push(Pending::Header(head)),
            State::Writing(_) => self.write_raw(&head),
            State::Silent(_) => {}
        }
    }

    pub fn line(&mut self, text: &str) {
        let t = (self.clock)();
        for l in text.lines() {
            match &mut self.state {
                State::Waiting { lines, dropped } => {
                    if lines.len() < MAX_PENDING {
                        lines.push(Pending::Line(t, l.to_string()));
                    } else {
                        *dropped += 1;
                    }
                }
                State::Writing(_) => {
                    let line = format!("{}{}", stamp_text(&t), self.scrub.line(l));
                    self.write_raw(&line);
                }
                State::Silent(_) => {}
            }
        }
    }

    fn write_raw(&mut self, line: &str) {
        let State::Writing(f) = &mut self.state else {
            return;
        };
        // 1行を1回の書き込みにする（2つ起動しても行の途中で混ざらない）。
        let mut bytes = Vec::with_capacity(line.len() + 2);
        bytes.extend_from_slice(line.as_bytes());
        bytes.extend_from_slice(b"\r\n");
        let _ = f.write_all(&bytes);
        let _ = f.flush();
    }
}

static LOG: Mutex<Option<StageLog>> = Mutex::new(None);

pub fn install(log: StageLog) {
    *LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(log);
}

/// 1行書く。ファイルを開く前ならためる。`install`の前とゲームのフォルダの中のときは捨てる。
pub fn stage(text: &str) {
    if let Some(l) = LOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        l.line(text);
    }
}

pub fn hide_dir(path: &str, label: &str) {
    if let Some(l) = LOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        l.hide_dir(path, label);
    }
}

/// ゲームのフォルダが分かるのを待っているかどうか。
pub fn is_waiting() -> bool {
    LOG.lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(StageLog::is_waiting)
}

/// `StageLog::decide`を呼ぶ。`install`の前なら`OpenFailed`。
pub fn decide(inside_game_folder: bool) -> Decision {
    LOG.lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .map_or(Decision::OpenFailed, |l| l.decide(inside_game_folder))
}

/// 開いたログと同じファイルを指す別のハンドル。
pub fn clone_file() -> Option<File> {
    LOG.lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(StageLog::clone_file)
}

/// パニックのフックから1行書く。ログのロックを取れなければあきらめる。書いている途中のスレッドがパニックした場合は待っても取れないため。
fn stage_try(text: &str) {
    if let Ok(mut g) = LOG.try_lock()
        && let Some(l) = g.as_mut()
    {
        l.line(text);
    }
}

static ENGLISH: AtomicBool = AtomicBool::new(false);

pub fn set_lang(lang: Lang) {
    ENGLISH.store(lang == Lang::En, Ordering::Relaxed);
}

pub fn lang() -> Lang {
    if ENGLISH.load(Ordering::Relaxed) {
        Lang::En
    } else {
        Lang::Ja
    }
}

// ---- パニック ----

pub fn panic_text(thread: &str, message: &str, location: Option<(&str, u32, u32)>) -> String {
    match location {
        Some((file, line, col)) => {
            format!("パニック（スレッド {thread}）: {message} @ {file}:{line}:{col}")
        }
        None => format!("パニック（スレッド {thread}）: {message}"),
    }
}

type Hook = Box<dyn Fn(&PanicHookInfo<'_>) + Sync + Send + 'static>;

/// パニックのフックを作る。パニックの文と場所を`sink`に渡し、元のフック（`default`）を呼ぶ。
/// メインスレッドのパニックならその後で`hold`を呼んで待つ。ウィンドウが消える前に読めるようにするため。ほかのスレッドのパニックでは呼び出し元が動き続けるので待たない。
pub fn panic_hook(default: Hook, sink: fn(&str), hold: fn()) -> Hook {
    Box::new(move |info| {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("（文なし）");
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("（名前なし）");
        let location = info.location().map(|l| (l.file(), l.line(), l.column()));
        sink(&panic_text(name, message, location));
        default(info);
        if name == "main" {
            hold();
        }
    })
}

/// パニックのフックを登録する。文は段階ログに書き、メインスレッドなら`hold`で待つ。
pub fn install_panic_hook(hold: fn()) {
    let default = std::panic::take_hook();
    std::panic::set_hook(panic_hook(default, stage_try, hold));
}

// ---- 未処理例外 ----

/// 固定長の書き込み先。例外のフィルターの中でメモリを確保しないために使う。入りきらない分は捨てる。
pub struct StackBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> StackBuf<N> {
    pub const fn new() -> Self {
        StackBuf {
            buf: [0; N],
            len: 0,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl<const N: usize> Default for StackBuf<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> fmt::Write for StackBuf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // 文字の途中で切らない。切るとログの日本語の文が壊れる。
        let mut n = s.len().min(N - self.len);
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

pub struct ExceptionFacts<'a> {
    pub code: u32,
    pub address: usize,
    /// 例外の場所を含むモジュールのファイル名とそこからのRVA。分からなければ`None`。
    pub module: Option<(&'a str, u32)>,
    /// アクセス違反のときの（種類, 触ったアドレス）。種類は 0 = 読み、1 = 書き、8 = 実行。
    pub access: Option<(usize, usize)>,
}

fn exception_name(code: u32) -> &'static str {
    higanr_core::exception_names::name(code).unwrap_or("")
}

/// 未処理の例外の1行を書く。`out`が固定長（`StackBuf`）ならメモリを確保しない。
pub fn format_exception(out: &mut impl fmt::Write, f: &ExceptionFacts<'_>) -> fmt::Result {
    write!(
        out,
        "未処理の例外: コード 0x{:08X}（{}）アドレス 0x{:08X} = ",
        f.code,
        exception_name(f.code),
        f.address
    )?;
    match f.module {
        Some((name, rva)) => write!(out, "{name}+0x{rva:X}")?,
        None => out.write_str("(モジュール不明)")?,
    }
    if let Some((kind, at)) = f.access {
        let kind = match kind {
            0 => "読み",
            1 => "書き",
            8 => "実行",
            _ => "?",
        };
        write!(out, " / {kind} 0x{at:08X}")?;
    }
    out.write_char('\n')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::temp_dir;
    use std::sync::atomic::AtomicU32;

    fn stamp(y: u16, m: u16, d: u16) -> LocalStamp {
        LocalStamp {
            year: y,
            month: m,
            day: d,
            hour: 3,
            minute: 55,
            second: 1,
            millis: 12,
        }
    }

    fn fixed_clock() -> LocalStamp {
        stamp(2026, 10, 14)
    }

    /// ログのフォルダがゲームのフォルダの外と分かった後の状態にして返す。
    fn opened(dir: &Path, scrub: Scrub) -> StageLog {
        let mut log = StageLog::new(dir, fixed_clock, scrub);
        assert_eq!(log.decide(false), Decision::Opened);
        log
    }

    fn read(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("loader_20261014.log")).unwrap()
    }

    #[test]
    fn the_log_is_named_by_day_and_only_old_loader_logs_are_pruned() {
        assert_eq!(log_file_name(&stamp(2026, 1, 9)), "loader_20260109.log");
        let today = stamp(2026, 10, 14);
        // 3日前は残し、4日前から消す。月をまたいでも日数で数える。
        assert!(!is_expired("loader_20261011.log", &today, KEEP_LOG_DAYS));
        assert!(is_expired("loader_20261010.log", &today, KEEP_LOG_DAYS));
        assert!(is_expired("loader_20260930.log", &today, KEEP_LOG_DAYS));
        assert!(!is_expired("loader_20261015.log", &today, KEEP_LOG_DAYS));
        for n in [
            "dll_20200101.log",
            "loader_2020.log",
            "loader_20261310.log",
            "loader_20200101.txt",
            "loader_2020010a.log",
        ] {
            assert!(!is_expired(n, &today, KEEP_LOG_DAYS), "{n}");
        }
        let d = temp_dir("prune");
        for n in [
            "loader_20200101.log",
            "loader_20261014.log",
            "dll_20200101.log",
            "notes.txt",
        ] {
            std::fs::write(d.join(n), "x").unwrap();
        }
        std::fs::create_dir(d.join("loader_20190101.log")).unwrap();
        assert_eq!(prune(&d, &today, KEEP_LOG_DAYS), (1, 0));
        let mut left: Vec<String> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "dll_20200101.log",
                "loader_20190101.log",
                "loader_20261014.log",
                "notes.txt"
            ]
        );
        assert_eq!(prune(&d.join("無い"), &today, KEEP_LOG_DAYS), (0, 0));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn lines_are_appended_in_order_with_a_time_and_a_run_header() {
        let d = temp_dir("lines");
        let mut log = opened(&d, Scrub::new());
        log.begin_run(4321);
        log.line("一つ目");
        log.line("二つ目\n三つ目");
        // 同じ日の次の起動は同じファイルに続く。
        let mut again = opened(&d, Scrub::new());
        again.begin_run(77);
        again.line("次の起動");
        assert_eq!(
            read(&d),
            "==== 起動 pid 4321 / 2026-10-14 03:55:01 ====\r\n\
             03:55:01.012 一つ目\r\n\
             03:55:01.012 二つ目\r\n\
             03:55:01.012 三つ目\r\n\
             ==== 起動 pid 77 / 2026-10-14 03:55:01 ====\r\n\
             03:55:01.012 次の起動\r\n"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_line_is_on_disk_before_line_returns() {
        let d = temp_dir("flush");
        let mut log = opened(&d, Scrub::new());
        log.line("CreateProcessW を呼ぶ");
        // 開いたままのログを別のハンドルで読む（落ちる直前の行が残っているか）。
        assert!(read(&d).ends_with("CreateProcessW を呼ぶ\r\n"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn personal_text_is_hidden_before_it_reaches_the_file() {
        let d = temp_dir("scrub");
        let tool = r"E:\Games\Tool";
        let mut log = opened(&d, Scrub::new().dir(tool, "<tool>"));
        log.line(&format!(
            "読めない: E:{0}Games{0}Tool{0}HiganRTool.dll と C:{0}Users{0}Taro{0}Desktop{0}x.exe",
            '\\'
        ));
        log.line("接続先 203.0.113.9:7000");
        let text = read(&d);
        assert!(text.contains("<tool>\\HiganRTool.dll"), "{text}");
        assert!(!text.contains("E:\\Games"), "{text}");
        assert!(!text.contains("Taro"), "{text}");
        assert!(!text.contains("203.0.113.9"), "{text}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_directory_hidden_later_is_hidden_from_then_on() {
        let d = temp_dir("hide_later");
        let mut log = opened(&d, Scrub::new());
        log.line(r"前: F:\Games\Th09\th09.exe");
        log.hide_dir(r"F:\Games\Th09", "<ゲーム>");
        log.line(r"後: F:\Games\Th09\th09.exe");
        let text = read(&d);
        assert!(text.contains(r"前: F:\Games\Th09\th09.exe"), "{text}");
        assert!(text.contains(r"後: <ゲーム>\th09.exe"), "{text}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_log_that_cannot_be_opened_is_silent() {
        let d = temp_dir("blocked");
        // フォルダの場所にファイルがあって開けない。
        let blocker = d.join("logs");
        std::fs::write(&blocker, "x").unwrap();
        let mut log = StageLog::new(&blocker, fixed_clock, Scrub::new());
        log.line("開く前");
        assert_eq!(log.decide(false), Decision::OpenFailed);
        assert!(!log.is_open());
        assert!(log.clone_file().is_none());
        log.begin_run(1);
        log.line("書けない");
        assert_eq!(
            log.decide(false),
            Decision::OpenFailed,
            "決めた結果は変わらない"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    fn tree(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                out.push(e.path().strip_prefix(dir).unwrap().display().to_string());
                if e.path().is_dir() {
                    stack.push(e.path());
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn nothing_is_created_while_the_game_folder_is_unknown() {
        let tool = temp_dir("waiting");
        let mut log = StageLog::new(&tool.join("logs"), fixed_clock, Scrub::new());
        log.begin_run(5);
        log.line("更新の確認を始める");
        assert!(log.is_waiting() && !log.is_open());
        assert!(log.clone_file().is_none());
        assert!(tree(&tool).is_empty(), "{:?}", tree(&tool));
        let _ = std::fs::remove_dir_all(&tool);
    }

    /// 貯めた行の書き出し・先頭の区切りの行・伏せ字も見る。ゲームのフォルダは合成の一時フォルダ。
    #[test]
    fn the_log_is_created_only_outside_the_game_folder() {
        let root = temp_dir("placement");
        let game = root.join("game");
        let cases = [
            ("game", false),
            ("game/tools", false),
            ("game/tools/deeper", false),
            // 名前の頭だけ同じ別のフォルダ・兄弟のフォルダ・ゲームの親は外。
            ("game2", true),
            ("other", true),
            (".", true),
        ];
        for (rel, outside) in cases {
            let tool = root.join(rel);
            std::fs::create_dir_all(&tool).unwrap();
            std::fs::create_dir_all(&game).unwrap();
            let before = tree(&game);
            let secret = format!(r"X:\Secret\{}\th09.exe", rel.replace('/', "_"));
            let mut log = StageLog::new(&tool.join("logs"), fixed_clock, Scrub::new());
            log.begin_run(9);
            log.line(&format!("ゲーム {secret}"));
            log.hide_dir(&format!(r"X:\Secret\{}", rel.replace('/', "_")), "<ゲーム>");
            let inside = crate::paths::tool_is_in_game(&tool, &game);
            assert_eq!(inside, !outside, "{rel}");
            let expect = if outside {
                Decision::Opened
            } else {
                Decision::InGameFolder
            };
            assert_eq!(log.decide(inside), expect, "{rel}");
            log.line("決めた後の行");
            let file = tool.join("logs").join("loader_20261014.log");
            if outside {
                let text = std::fs::read_to_string(&file).unwrap();
                assert!(
                    text.starts_with("==== 起動 pid 9 / "),
                    "{rel}: 区切りの行が先頭にない\n{text}"
                );
                let (a, b) = (
                    text.find("<ゲーム>\\th09.exe").unwrap(),
                    text.find("決めた後の行").unwrap(),
                );
                assert!(a < b, "{rel}: 貯めた行が先に出ない\n{text}");
                assert!(
                    !text.contains("Secret"),
                    "{rel}: 貯めた行に伏せ字が効いていない\n{text}"
                );
            } else {
                assert!(
                    !tool.join("logs").exists(),
                    "{rel}: ゲームのフォルダの中に logs を作った"
                );
                assert!(log.clone_file().is_none());
            }
            assert_eq!(
                tree(&game),
                before,
                "{rel}: ゲームのフォルダの中身が変わった"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_waiting_lines_have_a_limit_and_the_overflow_is_reported() {
        let d = temp_dir("overflow");
        let mut log = StageLog::new(&d, fixed_clock, Scrub::new());
        for i in 0..MAX_PENDING + 7 {
            log.line(&format!("行 {i}"));
        }
        assert_eq!(log.decide(false), Decision::Opened);
        let text = read(&d);
        assert!(
            text.contains(&format!("行 {}\r\n", MAX_PENDING - 1)),
            "{text}"
        );
        assert!(!text.contains(&format!("行 {MAX_PENDING}\r\n")), "{text}");
        assert!(text.contains("7 行捨てた"), "{text}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_cloned_handle_appends_to_the_same_file() {
        let d = temp_dir("clone");
        let mut log = opened(&d, Scrub::new());
        log.line("先");
        let mut other = log.clone_file().expect("開いている");
        other.write_all(b"filter line\n").unwrap();
        log.line("後");
        let text = read(&d);
        let (a, b, c) = (
            text.find("先").unwrap(),
            text.find("filter line").unwrap(),
            text.find("後").unwrap(),
        );
        assert!(a < b && b < c, "{text}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn panic_text_names_thread_message_and_place() {
        assert_eq!(
            panic_text("main", "boom", Some(("src\\main.rs", 12, 5))),
            "パニック（スレッド main）: boom @ src\\main.rs:12:5"
        );
        assert_eq!(
            panic_text("t", "boom", None),
            "パニック（スレッド t）: boom"
        );
    }

    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static HOLDS: AtomicU32 = AtomicU32::new(0);
    static DEFAULTS: AtomicU32 = AtomicU32::new(0);

    fn record(s: &str) {
        SEEN.lock().unwrap().push(s.to_string());
    }

    fn held() {
        HOLDS.fetch_add(1, Ordering::SeqCst);
    }

    // パニックのフックは全体で1つなのでこのテストだけが差し替える。元のフックは戻す。
    #[test]
    fn the_panic_hook_logs_the_message_and_place_and_waits_only_on_the_main_thread() {
        let before = std::panic::take_hook();
        // このテストが作るスレッドの分だけ数える。並んで走る他の検査がパニックしても数えないため。
        let default: Hook = Box::new(|_| {
            let t = std::thread::current();
            if matches!(t.name(), Some("worker" | "main")) {
                DEFAULTS.fetch_add(1, Ordering::SeqCst);
            }
        });
        std::panic::set_hook(panic_hook(default, record, held));
        let run = |name: &str, body: fn()| {
            let t = std::thread::Builder::new()
                .name(name.to_string())
                .spawn(body)
                .unwrap();
            assert!(t.join().is_err());
        };
        run("worker", || panic!("literal"));
        run("main", || panic!("formatted {}", 7));
        let _ = std::panic::take_hook();
        std::panic::set_hook(before);

        let seen: Vec<String> = SEEN
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.contains("スレッド worker）") || s.contains("スレッド main）"))
            .cloned()
            .collect();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(
            seen[0].starts_with("パニック（スレッド worker）: literal @ ")
                && seen[0].contains("crash_log.rs:"),
            "{}",
            seen[0]
        );
        assert!(
            seen[1].starts_with("パニック（スレッド main）: formatted 7 @ "),
            "{}",
            seen[1]
        );
        assert_eq!(HOLDS.load(Ordering::SeqCst), 1, "待ったのは主スレッドだけ");
        assert_eq!(DEFAULTS.load(Ordering::SeqCst), 2, "元のフックも呼ぶ");
    }

    #[test]
    fn exception_line_has_code_module_rva_and_access() {
        let mut b = StackBuf::<256>::new();
        format_exception(
            &mut b,
            &ExceptionFacts {
                code: 0xC000_0005,
                address: 0x0040_1234,
                module: Some(("HiganRTool.exe", 0x1234)),
                access: Some((1, 0)),
            },
        )
        .unwrap();
        assert_eq!(
            std::str::from_utf8(b.as_bytes()).unwrap(),
            "未処理の例外: コード 0xC0000005（アクセス違反）アドレス 0x00401234 = HiganRTool.exe+0x1234 / 書き 0x00000000\n"
        );
        let mut b = StackBuf::<256>::new();
        format_exception(
            &mut b,
            &ExceptionFacts {
                code: 0xE06D_7363,
                address: 0x7700_0000,
                module: None,
                access: None,
            },
        )
        .unwrap();
        let s = std::str::from_utf8(b.as_bytes()).unwrap();
        assert!(
            s.contains("0xE06D7363（）") && s.contains("(モジュール不明)"),
            "{s}"
        );
    }

    #[test]
    fn exception_names_come_from_the_table_the_dll_log_also_uses() {
        use higanr_core::exception_names::{BREAKPOINT, fatal_name};
        for code in [
            0xC000_0005u32,
            0xC000_0094,
            0xC000_00FD,
            0xC000_0374,
            0xC000_0409,
        ] {
            let want = fatal_name(code).expect("共有の表にある");
            assert_eq!(exception_name(code), want, "{code:08X}");
        }
        assert_eq!(exception_name(BREAKPOINT), "ブレークポイント");
        assert_eq!(exception_name(0xE06D_7363), "");
    }

    #[test]
    fn the_stack_buffer_drops_the_overflow_without_failing() {
        use std::fmt::Write as _;
        let mut b = StackBuf::<8>::new();
        assert!(write!(b, "0123456789").is_ok());
        assert_eq!(b.as_bytes(), b"01234567");
        assert!(write!(b, "x").is_ok());
        assert_eq!(b.as_bytes(), b"01234567");
        let mut j = StackBuf::<8>::new();
        write!(j, "ab例外例外").unwrap();
        assert_eq!(
            std::str::from_utf8(j.as_bytes()),
            Ok("ab例外"),
            "文字の途中で切った"
        );
    }
}
