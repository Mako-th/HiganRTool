//! 本ログを開いていない所から本ログへ行を頼むキュー。
//! 本ログを書くのは読み取りのスレッド（`win.rs`）だけ。`DllMain`の中やほかのスレッドで出た行もここを通して同じファイルに書く。`logs\`の中のファイルを増やさないため。
//!
//! - 頼む側（`push`・`push_detail`・`push_when`）: メモリに積むだけで、ファイルを開かず書き込みも待たない。行の頭に出どころ（`ウィンドウ:`・`pad:`など）を付ける
//! - 書き手: 本ログを`wrap`で包む。包んだ`Draining`は行の先頭から書き始めるたびに積んである行を先に書く
//! - 終わり: 書き手が最後に`drain_now`を呼ぶ。ゲームのプロセスが先に終わるとその間に積んだ行は残らない
//!
//! `writeln!`は1行を何度かに分けて書く。行の途中に割り込まないよう直前に書いたバイトが改行かどうかで行の先頭を見分ける。
//! 包みの下の`ScrubWrite`が1行を1回の書き込みにまとめる。書いている途中でローダーが読んでも行が切れにくい。

#![forbid(unsafe_code)]

use std::io::{self, Write};
use std::sync::Mutex;

/// 積んでおける行の数。書き手が先に終わっても頼む側は動き続けるので上限を設ける。溢れた行は捨てて数え、次に書き出すときにその数を1行で書く。
pub const MAX_QUEUED_LINES: usize = 64;

struct Inner {
    /// （詳細だけの行かどうか, 行）。
    lines: Vec<(bool, String)>,
    /// 上限で捨てた行の数。書き出すと0に戻す。
    dropped: usize,
}

/// 頼まれた行のキュー。製品で使うのは`QUEUE`だけ。検査は自前のものを作る。
pub struct LineQueue {
    limit: usize,
    inner: Mutex<Inner>,
}

impl LineQueue {
    pub const fn new() -> Self {
        Self::with_limit(MAX_QUEUED_LINES)
    }

    const fn with_limit(limit: usize) -> Self {
        LineQueue {
            limit,
            inner: Mutex::new(Inner {
                lines: Vec::new(),
                dropped: 0,
            }),
        }
    }

    pub fn push(&self, line: impl Into<String>) {
        self.push_as(false, line.into());
    }

    /// 詳細のときだけ書く行を頼む。`DllMain`の中では簡潔か詳細かがまだ決まっていないので書き出すときに`log_mode::detail()`で選ぶ。
    pub fn push_detail(&self, line: impl Into<String>) {
        self.push_as(true, line.into());
    }

    /// `problem`なら簡潔にも書く行、そうでなければ詳細だけの行。
    pub fn push_when(&self, problem: bool, line: impl Into<String>) {
        self.push_as(!problem, line.into());
    }

    fn push_as(&self, detail_only: bool, line: String) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.lines.len() >= self.limit {
            g.dropped += 1;
        } else {
            g.lines.push((detail_only, line));
        }
    }

    /// 積んである行を頼まれた順に`out`へ書く。書けなかった行は戻さない。頼む側を待たせないようロックは取り出す間だけ持つ。
    pub fn drain_into(&self, out: &mut dyn Write) {
        let (lines, dropped) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (std::mem::take(&mut g.lines), std::mem::take(&mut g.dropped))
        };
        let detail = crate::log_mode::detail();
        for (detail_only, l) in &lines {
            if detail || !detail_only {
                let _ = writeln!(out, "{l}");
            }
        }
        if dropped > 0 {
            let _ = writeln!(
                out,
                "本ログへ一度に書き込む行が多すぎます、{dropped} 行を捨てました（上限 {} 行）。",
                self.limit
            );
        }
    }

    #[cfg(test)]
    pub fn peek(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lines
            .iter()
            .map(|(_, l)| l.clone())
            .collect()
    }

    /// 簡潔のログにも書かれる行（詳細だけの行を除く）。
    #[cfg(test)]
    pub fn peek_brief(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lines
            .iter()
            .filter(|(detail_only, _)| !detail_only)
            .map(|(_, l)| l.clone())
            .collect()
    }
}

impl Default for LineQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// 検査では全部の検査が1つのキューに積むので大きくする。
const SHARED_LIMIT: usize = if cfg!(test) { 4096 } else { MAX_QUEUED_LINES };

static QUEUE: LineQueue = LineQueue::with_limit(SHARED_LIMIT);

/// 本ログへ1行頼む。どのスレッドからでも`DllMain`の中からでも呼べる。
pub fn push(line: impl Into<String>) {
    QUEUE.push(line);
}

/// 詳細のときだけ書く行を頼む。
pub fn push_detail(line: impl Into<String>) {
    QUEUE.push_detail(line);
}

/// `problem`（失敗・誤り）なら簡潔にも書く行、そうでなければ詳細だけの行を頼む。
pub fn push_when(problem: bool, line: impl Into<String>) {
    QUEUE.push_when(problem, line);
}

pub fn wrap<W: Write>(inner: W) -> Draining<'static, W> {
    Draining::new(inner, &QUEUE)
}

#[cfg(test)]
pub fn peek() -> Vec<String> {
    QUEUE.peek()
}

#[cfg(test)]
pub fn peek_brief() -> Vec<String> {
    QUEUE.peek_brief()
}

/// 本ログの包み。行の先頭から書き始めるたびにキューに積んである行を先に書く。
pub struct Draining<'a, W: Write> {
    inner: W,
    queue: &'a LineQueue,
    /// 今が行の先頭かどうか。まだ何も書いていないか、直前に書いたバイトが改行なら真。
    at_line_start: bool,
}

impl<'a, W: Write> Draining<'a, W> {
    pub fn new(inner: W, queue: &'a LineQueue) -> Self {
        Draining {
            inner,
            queue,
            at_line_start: true,
        }
    }

    /// 行の先頭ならキューの行を書く。行の途中なら何もしない。書き手が終わるときにも呼ぶ。
    pub fn drain_now(&mut self) {
        if self.at_line_start {
            self.queue.drain_into(&mut self.inner);
        }
    }
}

impl<W: Write> Write for Draining<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.at_line_start {
            self.queue.drain_into(&mut self.inner);
        }
        let n = self.inner.write(buf)?;
        if n > 0 {
            self.at_line_start = buf[n - 1] == b'\n';
        }
        Ok(n)
    }

    /// 行の先頭ならキューの行も書く。簡潔なログには1秒ごとの行がないので次の書き込みまで待たせると頼まれた行がなかなか出ない。
    fn flush(&mut self) -> io::Result<()> {
        self.drain_now();
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(v: Vec<u8>) -> String {
        String::from_utf8(v).unwrap()
    }

    #[test]
    fn lines_queued_before_the_log_exists_come_first() {
        let q = LineQueue::new();
        q.push("ウィンドウ: 設置: 差し替えた");
        q.push("pad: 設置 4/4 地点");
        let mut log = Draining::new(Vec::new(), &q);
        writeln!(log, "本ログの最初の行").unwrap();
        assert_eq!(
            text(log.inner),
            "ウィンドウ: 設置: 差し替えた\npad: 設置 4/4 地点\n本ログの最初の行\n"
        );
    }

    #[test]
    fn lines_queued_after_the_log_is_open_are_written_at_the_next_write() {
        let q = LineQueue::new();
        let mut log = Draining::new(Vec::new(), &q);
        writeln!(log, "A").unwrap();
        q.push("後から 1");
        q.push("後から 2");
        writeln!(log, "B").unwrap();
        writeln!(log, "C").unwrap();
        q.push("後から 3");
        log.drain_now();
        assert_eq!(text(log.inner), "A\n後から 1\n後から 2\nB\nC\n後から 3\n");
    }

    #[test]
    fn flush_writes_the_queued_lines_when_at_a_line_start() {
        let q = LineQueue::new();
        let mut log = Draining::new(Vec::new(), &q);
        writeln!(log, "A").unwrap();
        q.push("頼まれた行");
        log.flush().unwrap();
        assert_eq!(text(log.inner.clone()), "A\n頼まれた行\n");
        write!(log, "途中").unwrap();
        q.push("行の途中では書かない");
        log.flush().unwrap();
        assert_eq!(text(log.inner.clone()), "A\n頼まれた行\n途中");
    }

    #[test]
    fn a_queued_line_never_splits_a_log_line() {
        let q = LineQueue::new();
        let mut log = Draining::new(Vec::new(), &q);
        write!(log, "前半").unwrap();
        q.push("割り込み");
        log.drain_now(); // 行の途中なので何も書かない
        writeln!(log, "後半").unwrap();
        writeln!(log, "次").unwrap();
        assert_eq!(text(log.inner), "前半後半\n割り込み\n次\n");
    }

    #[test]
    fn the_queue_is_capped_and_says_how_many_it_dropped() {
        let q = LineQueue::new();
        for i in 0..MAX_QUEUED_LINES + 3 {
            q.push(format!("行 {i}"));
        }
        assert_eq!(q.peek().len(), MAX_QUEUED_LINES);
        let mut out = Vec::new();
        q.drain_into(&mut out);
        let t = text(out);
        assert_eq!(t.lines().count(), MAX_QUEUED_LINES + 1);
        assert!(t.contains("3 行を捨てました"), "{t}");
        assert!(q.peek().is_empty(), "流した行を残している");
    }

    #[test]
    fn detail_only_lines_are_dropped_in_brief_but_the_rest_stay() {
        for (detail, want) in [(true, "詳細\n異常\n"), (false, "異常\n")] {
            let q = LineQueue::new();
            q.push_detail("詳細");
            q.push("異常");
            let mut out = Vec::new();
            crate::log_mode::with_detail(detail, || q.drain_into(&mut out));
            assert_eq!(text(out), want, "detail = {detail}");
            assert!(q.peek().is_empty());
        }
    }

    #[test]
    fn push_when_routes_problems_to_brief_and_the_rest_to_detail_only() {
        for (detail, want) in [(true, "問題\nうまくいった\n"), (false, "問題\n")] {
            let q = LineQueue::new();
            q.push_when(true, "問題");
            q.push_when(false, "うまくいった");
            let mut out = Vec::new();
            crate::log_mode::with_detail(detail, || q.drain_into(&mut out));
            assert_eq!(text(out), want, "detail = {detail}");
        }
    }

    #[test]
    fn a_real_log_file_gets_the_lines_and_no_other_file_appears() {
        let dir = crate::test_dir::temp_dir("main_log");
        let path = dir.join("dll_test.log");
        let q = LineQueue::new();
        q.push("ウィンドウ: 前に積んだ");
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let mut log = Draining::new(f, &q);
        writeln!(log, "本ログ").unwrap();
        q.push("pad: 後から");
        log.drain_now();
        drop(log);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "ウィンドウ: 前に積んだ\n本ログ\npad: 後から\n"
        );
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec!["dll_test.log".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_probe_thread_wraps_the_main_log_before_the_session_and_drains_at_the_end() {
        let src = include_str!("win.rs");
        let body = src.split("#[cfg(test)]").next().unwrap();
        let pos = |needle: &str| {
            let hits: Vec<_> = body.match_indices(needle).collect();
            assert_eq!(hits.len(), 1, "{needle} が {} 回", hits.len());
            hits[0].0
        };
        let header = pos("higanr_core::log_names::run_header(");
        let header_write = pos("file.write_all(header.as_bytes())");
        let wrap = pos("crate::main_log::wrap(ScrubWrite::new(");
        let run = pos("session::run(");
        let final_counts = pos("crate::pad_extra_win::push_final_counts()");
        let drain = pos("file.drain_now()");
        assert!(
            header < header_write
                && header_write < wrap
                && wrap < run
                && run < final_counts
                && final_counts < drain,
            "並びが違う: header {header} / write {header_write} / wrap {wrap} / run {run} / final {final_counts} / drain {drain}"
        );
    }

    /// 本ログの行が伏せる処理を通ってファイルへ行くことも見る。
    #[test]
    fn the_mode_is_decided_from_the_ini_and_the_build_default_before_the_first_line() {
        let src = include_str!("win.rs");
        let body = src.split("#[cfg(test)]").next().unwrap();
        let pos = |needle: &str| {
            let hits: Vec<_> = body.match_indices(needle).collect();
            assert_eq!(hits.len(), 1, "{needle} が {} 回", hits.len());
            hits[0].0
        };
        let scrub = pos("crate::main_log::wrap(ScrubWrite::new(");
        let choose = pos("higanr_core::log_cfg::choose(");
        let default = pos("crate::log_mode::default_detail(cfg!(feature = \"dist\"))");
        let set = pos("crate::log_mode::set_detail(choice.detail)");
        let first_line = pos("mode_line(choice.detail)");
        let session = pos("session::run(");
        assert!(
            scrub < choose && choose < default && default < set && set < first_line,
            "並びが違う"
        );
        assert!(first_line < session, "モードの行はセッションの前");
        assert!(
            body.contains("script.read_net_ini()"),
            "ini は他の設定と同じ入口で読む"
        );
        // 読み取りのスレッドがパニックで止まった行は簡潔にも残す。
        let panic_arm = body
            .split("Err(p) => writeln!(")
            .nth(1)
            .expect("パニックの腕");
        assert!(
            panic_arm.trim_start().starts_with("file,"),
            "パニックの行を詳細だけにしない"
        );
    }

    #[test]
    fn window_and_pad_do_not_open_side_log_files() {
        for (name, src) in [
            ("window_win.rs", include_str!("window_win.rs")),
            ("pad_extra_win.rs", include_str!("pad_extra_win.rs")),
            ("pad_extra.rs", include_str!("pad_extra.rs")),
        ] {
            let body = src.split("#[cfg(test)]").next().unwrap();
            for (i, line) in body.lines().enumerate() {
                let code = line.trim_start();
                if code.starts_with("//") {
                    continue;
                }
                for banned in [
                    "OpenOptions",
                    "File::create",
                    "side_file_name",
                    "_window.log",
                    "_pad.log",
                ] {
                    assert!(
                        !code.contains(banned),
                        "{name}:{} に {banned}: {code}",
                        i + 1
                    );
                }
            }
        }
    }
}
