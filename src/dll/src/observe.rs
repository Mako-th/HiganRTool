//! フックを設置した後の計測。ゲームのスレッドがリングバッファに残した記録を読み、CSVと本ログに書く。
//! 読み取りのスレッドで走る。ゲームのスレッドではないので待ってもファイルに書いてもよい。
//!
//! 間隔ごとの仕事（`run_len`）:
//! - 100 msごと: tick・描画・台本の入力などの記録をリングバッファから読む
//! - 1秒ごと: 読んだ分をファイルへ追記する。入口を通った回数とネットワークの節目を本ログに書く
//! - 60秒ごと: 始めからここまでの集計を本ログに書く
//!
//! 利用者がゲームを閉じるとこのスレッドもプロセスごと消え、終わりの処理は走らない。そのため途中で何度も書いて残す。
//!
//! 全部の記録をメモリに貯めない。持つのは集計に使う1件の先頭（`Record`）と次の追記までの1秒分だけ。
//! 記録の時刻はTSC（CPUのカウンタ）。周波数は始めの1秒で測ったQueryPerformanceCounterとのペアから決める。集計のたびに始めから今までのペアで求めた値とのずれをppmで書く。
//! Win32の呼び出しは`RecordEnv`の先（`record_win::RealRecord`）にある。時計・待ち・入口を通った回数は`HookEnv`。
#![forbid(unsafe_code)]

use std::io::Write;

use crate::copies::{
    self, CHANGES_HEADER, change_rows, change_words, csv_columns, row_text, snap_header,
};
use crate::draw::{DRAWS_HEADER, DrawCsv, DrawRead, DrawRecord};
use crate::feeds::FeedRead;
use crate::hook::HookEnv;
use crate::log_mode::detail_out;
use crate::menu_watch::TickStats;
use crate::net_watch::{NetFrameRing, NetSnapshot};
use crate::ring_read::{self, RingRead};
use crate::script_watch::ScriptWatch;
use crate::scripted::Progress;
use crate::shots::{ShotCounters, ShotHead};
use crate::th09_addr::{WINDOW_ADDR, WINDOW_CLOCK_DIVISOR};
use crate::ticks::{
    CSV_HEADER, Collected, CopyRow, RING_LEN, SlotRead, Snap, TickCsv, summarize, tsc_frequency,
    write_summary,
};
use crate::trial_summary::{self, Facts, GameFacts, HostFacts, PaceEnd, Stage};

/// 台本もネットワークもない実行の計測の長さ（秒）。
pub const FIXED_SECONDS: u32 = 180;
/// 集計を本ログへ書く間隔（秒）。
pub const SUMMARY_EVERY: u32 = 60;
/// リングバッファを読む間隔（ms）。リングバッファは4096件で60 fpsの約68秒分あるので読む前の上書きは起きない見込み。
pub const POLL_MS: u32 = 100;
pub const POLLS_PER_SECOND: u32 = 1000 / POLL_MS;

// 書き出すファイルの名前の終わり。本ログの名前の先頭の後に付ける。
// - `_ticks.csv`: tickごとの記録
// - `_changes.csv`: コピーしたゲームのメモリのうち前のtickから変わったワード
// - `_snap.bin`: tickごとの記録の生のバイト（1件1024バイト）
// - `_menu.csv`: メニューとライフの値。変わったときだけ書く
// - `_draws.csv`: 描画ごとの記録
pub const TICKS_SUFFIX: &str = "_ticks.csv";
pub const CHANGES_SUFFIX: &str = "_changes.csv";
pub const SNAP_SUFFIX: &str = "_snap.bin";
pub const MENU_SUFFIX: &str = "_menu.csv";
pub const DRAWS_SUFFIX: &str = "_draws.csv";

/// 観戦者のセッションについて本ログに書く文（`RecordEnv::watch_log`）。
/// 観戦者の実行は計測が終わる前にゲームが閉じられ、閉じるときに書く機会もない（`write_link_end`）。そのため途中で書いて残す。
/// ルーム名・アドレス・接続コードは含まない。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchLog {
    /// 前に取り出した後に終わった観戦の番号と本文。
    pub ended: Vec<(u32, String)>,
    /// 今のルームの数の行と観戦者の集計。観戦者のセッションがなければ`None`。
    pub live: Option<String>,
}

/// 観戦の終わりの節と途中経過を本ログに書く。`k`は計測を始めてからの秒数。
/// 終わりの節は取り出したときに1回だけ書く。途中経過は`interim`がtrueのとき（`SUMMARY_EVERY`秒ごと）に書く。
fn write_watch_log(out: &mut dyn Write, k: u32, log: &WatchLog, interim: bool) {
    for (n, body) in &log.ended {
        let _ = writeln!(
            out,
            "==== {n} 回目の観戦の終わり（観戦者として。{k} 秒の時点。計測は続ける） ===="
        );
        // 受信の数の行（`受信 …`）は詳細なログだけに書く。終わりの理由とルームの数の行は簡潔なログにも残す。
        for l in body.lines() {
            if l.starts_with("受信 ") {
                let _ = writeln!(detail_out(out), "{l}");
            } else {
                let _ = writeln!(out, "{l}");
            }
        }
    }
    if let (true, Some(live)) = (interim, &log.live) {
        let _ = writeln!(
            detail_out(out),
            "---- 観戦の途中経過（{k} 秒の時点までの合計） ----\n{live}"
        );
    }
}

/// 計測が読む値と書き込み先。本物は`record_win::RealRecord`。
pub trait RecordEnv {
    /// tickのリングバッファに次に書かれる番号。
    fn next_seq(&self) -> u32;
    /// 番号`seq`の記録を読む。中身の前と後でタグを読むので書きかけと上書き済みが分かる。
    fn read_slot(&self, seq: u32) -> SlotRead;
    /// TSCとQueryPerformanceCounterを続けて読んだペア（TSCはQPCの前後で2回読んだ中点）。
    fn tsc_qpc(&mut self) -> (u64, i64);
    fn qpc_frequency(&self) -> i64;
    /// TSCがいつも同じ速さで進むCPUかどうか（invariant TSC。CPUIDの`0x80000007`のEDX bit 8）。CPUIDにその番号がなければ`None`。
    fn invariant_tsc(&self) -> Option<bool>;
    /// ゲームの時計の分母（`[0x4B30C4]` = ウィンドウ`+0x14`）。QPCの周波数の下位32ビット。0ならゲームはtimeGetTimeで時刻を測る。読めなければ`None`。
    fn game_clock_divisor(&mut self) -> Option<u32>;
    fn copy_table(&self) -> Vec<CopyRow>;
    /// 書き出すファイルを開く。名前は本ログの名前の先頭 ＋ `suffix`。同じ名前のファイルがあれば上書きせずに失敗する。
    /// 戻り値: 表示用の名前と書き込み先
    fn open_output(&mut self, suffix: &str) -> Result<(String, Box<dyn Write>), String>;
    /// メニューとライフの値を読むスレッドを作る。スレッドは`_menu.csv`へ自分で追記する。戻り値: 表示用のファイル名
    fn start_menu(&mut self) -> Result<String, String>;
    fn menu_stats(&mut self) -> Option<TickStats>;
    fn stop_menu(&mut self) -> Option<TickStats>;

    // ---- 描画のリングバッファ。既定は「何もしない」。
    fn draw_next_seq(&self) -> u32 {
        0
    }
    fn read_draw_slot(&self, _seq: u32) -> DrawRead {
        DrawRead::NotYet
    }
    fn draw_calls(&self) -> u32 {
        0
    }
    /// 文字の描画が止まったことを書く本ログの行。止まった後の最初の1回だけ返す。
    /// ゲームのスレッドは止まった理由をアトミック変数に残すだけにし、本ログへの書き込みは読み取りのスレッドがする。
    fn overlay_stop_line(&mut self) -> Option<String> {
        None
    }

    // ---- 台本のfeedのリングバッファ・進み具合・撮影のバッファ。既定は「台本なし」で何も返さない。
    fn feed_next_seq(&self) -> u32 {
        0
    }
    fn read_feed(&self, _seq: u32) -> FeedRead {
        FeedRead::NotYet
    }
    fn script_progress(&self) -> Progress {
        Progress::default()
    }
    /// 撮影が済んだバッファのうち最も古いものの番号と先頭の情報。
    fn take_shot(&mut self) -> Option<(usize, ShotHead)> {
        None
    }
    /// 撮影が済んだバッファの画素の先頭`len`バイトのコピー。
    fn copy_shot(&self, _slot: usize, _len: usize) -> Vec<u8> {
        Vec::new()
    }
    fn release_shot(&mut self, _slot: usize) {}
    fn shot_counters(&self) -> ShotCounters {
        ShotCounters::default()
    }

    // ---- ネットワークで使ったフレームのリングバッファとネットワークの数。既定は「ネットワークなし」。
    fn net_frames(&self) -> Option<&NetFrameRing> {
        None
    }
    /// ネットワークの数と本ログの「ネットワークの外」に書く文（受信スレッド・開始のフックなど）。
    fn net_status(&self) -> Option<(NetSnapshot, String)> {
        None
    }
    /// 観戦者のセッションについて本ログに書く文。1秒に1回呼ぶ。`ended`は取り出すと空になるので1つの節は1回だけ返る。
    fn watch_log(&mut self) -> WatchLog {
        WatchLog::default()
    }
    /// 試験のまとめの材料のうちDLLの静的変数から取るもの（ネットワークを開いたときの結果・接続コードの監視の状態・パニック・自動保存など）。
    fn host_facts(&mut self) -> HostFacts {
        HostFacts::default()
    }
}

/// 試験のまとめの材料を集める。`net`はその回のネットワークの数（ネットワークのセッションを組み込んでいなければNone）。
pub fn trial_facts(
    game: &GameFacts,
    rec: &mut dyn RecordEnv,
    net: Option<NetSnapshot>,
    pace_end: Option<PaceEnd>,
    stage: Stage,
) -> Facts {
    Facts {
        game: game.clone(),
        net,
        host: rec.host_facts(),
        pace_end,
        stage,
    }
}

/// 巻き戻しの要約の行はどれもこの文で始まる（`rollback_play`の`summary_lines`・`hold_lines`・`core_stats_lines`と`script_win::log_text::rollback_text`）。
const ROLLBACK_LINE_HEAD: &str = "巻き戻し（";

/// 巻き戻しの要約の途中経過を書く。`net_text`（`RecordEnv::net_status`の文）から要約の行だけを選ぶ。
/// 前の途中経過と同じなら書かない。メニューにいる間やマッチとマッチの間は数が変わらないため。
/// 要約の行がない実行（delay方式・rollbackのフックを書いていない）でも書かない。
fn write_rollback_interim(out: &mut dyn Write, k: u32, net_text: &str, last: &mut Option<String>) {
    let body = rollback_body(net_text);
    if last.as_deref() == Some(body.as_str()) {
        return;
    }
    write_rollback_lines(&mut detail_out(out), "途中経過", k, net_text);
    *last = Some(body);
}

/// 巻き戻しの要約の行だけをつないだ文。前の途中経過と同じかを比べるのに使う。
fn rollback_body(net_text: &str) -> String {
    net_text
        .lines()
        .filter(|l| l.starts_with(ROLLBACK_LINE_HEAD))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 巻き戻しの要約をヘッダ付きで書く。要約の行がなければ何も書かない。`what`はヘッダの括弧の始めに入れる文。
fn write_rollback_lines(out: &mut dyn Write, what: &str, k: u32, net_text: &str) {
    let mut lines = net_text
        .lines()
        .filter(|l| l.starts_with(ROLLBACK_LINE_HEAD))
        .peekable();
    if lines.peek().is_none() {
        return;
    }
    let _ = writeln!(
        out,
        "---- 巻き戻しの要約（{what}。{k} 秒の時点までの合計。終わりの要約と同じ形） ----"
    );
    for l in lines {
        let _ = writeln!(out, "{l}");
    }
}

/// 接続が1本終わったときのまとめを本ログに書く。接続し直せる実行（ゲーム内のメニューの実行。`NetSnapshot::relink`）だけで使う。
/// この実行の計測はゲームを閉じるまで終わらず、閉じるときに書く機会もない（`DllMain`はATTACHしか処理しない）。計測の終わりを待つとまとめが残らない。
/// 接続の終わりを初めて見た秒にすぐ書く。待っている間に次の接続を開かれると数が0に戻り（`NetStatus::reset`）、次の接続の数を書いてしまう。
/// 試験のまとめは計測の終わりと同じ判定（`Stage::Final`）で作り、ヘッダだけを替える。検査は計測の終わりのヘッダを目印に終わりの節を探すので同じヘッダを途中で出さない。
///
/// `n`: 何本目の接続か / `k`: 計測を始めてからの秒数 / `net_text`: `RecordEnv::net_status`の文
#[allow(clippy::too_many_arguments)] // 終わりの段階と同じ材料を1か所で渡す
fn write_link_end(
    out: &mut dyn Write,
    n: u32,
    k: u32,
    game: &GameFacts,
    rec: &mut dyn RecordEnv,
    snap: NetSnapshot,
    net_text: &str,
    col: &Collected,
    freq0: Option<f64>,
    start_pair: (u64, i64),
    qpf: i64,
    streams: &Streams,
    link_log: &crate::link_log::LinkLog,
) {
    let what = format!("{n} 回目の接続の終わり");
    let _ = writeln!(
        out,
        "==== {what}（{k} 秒の時点。計測は続ける。次の接続を待つ） ===="
    );
    if crate::log_mode::detail() {
        let pair = rec.tsc_qpc();
        let menu = rec.menu_stats();
        write_progress(
            out, &what, col, freq0, start_pair, pair, qpf, streams, menu, None,
        );
    }
    let facts = trial_facts(game, rec, Some(snap), None, Stage::Final);
    let text = trial_summary::render(&facts);
    // 1行目は計測の終わりのヘッダなので捨ててこの節のヘッダを書く。
    let body = text.split_once('\n').map_or("", |(_, b)| b);
    let _ = write!(
        out,
        "==== 試験のまとめ（{what}。{k} 秒の時点） ====\n{body}"
    );
    for l in link_log.end_lines(&snap) {
        let _ = writeln!(out, "{l}");
    }
    // 観戦者のツリーと観戦者の上り回線速度の測定の行。受信スレッドがまだ動いているのでここで読める。
    // 後始末した後の値は本ログの終わりの「回目の接続（片づけ済み」の節に出る。
    for l in net_text
        .lines()
        .filter(|l| TREE_LINE_HEADS.iter().any(|h| l.starts_with(h)))
    {
        let _ = writeln!(out, "{l}");
    }
    write_rollback_lines(&mut detail_out(out), &what, k, net_text);
}

const TREE_LINE_HEADS: [&str; 2] = [
    crate::spectate_host::TREE_ROW_HEAD,
    crate::spectate_host::MEASURE_ROW_HEAD,
];

/// 台本やネットワークが終わってから計測を終えるまでの秒数。
pub const SCRIPT_TAIL_SECONDS: u32 = 10;
/// 台本のある実行の計測の上限（秒）。10分の台本でもマッチまでの段階と読み込みを足すと600秒を越えるので余裕を持たせた。
/// 上限に着くと読み取りのスレッドが先に終わり、`_net_frames.csv`の終わりが欠ける。
/// 人が遊ぶ実行（台本のないネットワークの実行）では使わない。`RunLen::Net`の`max`が`None`になる。
pub const SCRIPT_MAX_SECONDS: u32 = 1200;

/// 計測をいつ終えるか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunLen {
    /// 決まった秒数で終える。動かす台本もネットワークもない実行（本物は`FIXED_SECONDS`）。
    Fixed(u32),
    /// 台本が終わるか止まってから`tail`秒で終える。長くても`max`秒。
    /// `steps`: 台本の段階の数（ログ用） / `feed_first`: feedのリングバッファを読み始める番号。台本を動かす前に取っておく
    Script {
        tail: u32,
        max: u32,
        steps: usize,
        feed_first: u32,
    },
    /// 台本とネットワークの両方が終わってから`tail`秒で終える。台本のないネットワークの実行と`after_script = keep`の台本のネットワークの実行。
    /// ネットワークのセッションを組み込んでいなければネットワークは終わっているとみなす。
    /// `max`: 上限の秒数。`None`なら上限なし。人が遊ぶ実行（台本なし）だけが`None`。長く遊んでも後半のマッチの記録が残る
    /// `steps`と`feed_first`は`Script`と同じ。
    Net {
        tail: u32,
        max: Option<u32>,
        steps: usize,
        feed_first: u32,
    },
}

/// tickのリングバッファから新しい記録を読む。`next`は次に読む番号。読んだ分だけ進める。
/// 集計用に記録の先頭を`c`へ、ファイルに書くために全部を`batch`へ入れる。
pub fn drain(rec: &dyn RecordEnv, next: &mut u32, c: &mut Collected, batch: &mut Vec<Snap>) {
    let read = |seq| match rec.read_slot(seq) {
        SlotRead::Record(s) => RingRead::Record(s),
        SlotRead::NotYet => RingRead::NotYet,
        SlotRead::Overwritten => RingRead::Overwritten,
    };
    let lost = ring_read::drain(rec.next_seq(), RING_LEN, next, read, |s| {
        c.push(s.rec);
        batch.push(s);
    });
    c.lost += lost;
}

/// 描画のリングバッファから新しい記録を`batch`に読む。読み落とした件数は`lost`に足す。
pub fn drain_draws(
    rec: &dyn RecordEnv,
    next: &mut u32,
    lost: &mut u64,
    batch: &mut Vec<DrawRecord>,
) {
    let read = |seq| rec.read_draw_slot(seq);
    *lost += ring_read::drain(rec.draw_next_seq(), RING_LEN, next, read, |r| batch.push(r));
}

/// 入口を通った回数の集計。`min_step`と`max_step`は約1秒ごとの増え方。
/// 間隔はちょうど1000 msではない。`GetTickCount64`が約16 msごとにしか進まないため。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObserveSummary {
    /// 回数を読んだ数（約1秒に1回）。
    pub samples: u32,
    /// 最初に読んだ値から最後に読んだ値までの増え方。
    pub total: u32,
    pub min_step: u32,
    pub max_step: u32,
}

fn yes_no(b: Option<bool>) -> &'static str {
    match b {
        Some(true) => "あり",
        Some(false) => "なし",
        None => "分からない（CPUID に 0x80000007 の葉が無い）",
    }
}

/// 追記するファイル1つ。開けないか書けなくなったら理由を残して以後は書かない。計測は止めない。
pub(crate) struct Sink {
    name: String,
    w: Option<Box<dyn Write>>,
    /// 書いた行の数（`_snap.bin`は件数）。ヘッダは数えない。
    count: u64,
    err: Option<String>,
    /// 始めから開かないと決めたファイルかどうか（`Sink::off`）。
    off: bool,
}

impl Sink {
    /// 開かないファイル。作らず、書いても何もしない。
    pub(crate) fn off(suffix: &str) -> Sink {
        Sink {
            name: suffix.to_string(),
            w: None,
            count: 0,
            err: None,
            off: true,
        }
    }

    /// 書き込めるかどうか。falseなら行を作る手間を省ける。
    pub(crate) fn is_on(&self) -> bool {
        self.w.is_some()
    }

    pub(crate) fn open(rec: &mut dyn RecordEnv, suffix: &str) -> Sink {
        match rec.open_output(suffix) {
            Ok((name, w)) => Sink {
                name,
                w: Some(w),
                count: 0,
                err: None,
                off: false,
            },
            Err(why) => Sink {
                name: suffix.to_string(),
                w: None,
                count: 0,
                err: Some(format!("開けない（{why}）")),
                off: false,
            },
        }
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) -> bool {
        let Some(w) = self.w.as_mut() else {
            return false;
        };
        match w.write_all(bytes) {
            Ok(()) => true,
            Err(e) => {
                self.err = Some(format!("書けなくなった（{e}）"));
                self.w = None;
                false
            }
        }
    }

    pub(crate) fn line(&mut self, s: &str) {
        if self.write(s.as_bytes()) && self.write(b"\n") {
            self.count += 1;
        }
    }

    pub(crate) fn flush(&mut self) {
        if let Some(w) = self.w.as_mut()
            && let Err(e) = w.flush()
        {
            self.err = Some(format!("書けなくなった（{e}）"));
            self.w = None;
        }
    }

    pub(crate) fn status(&self, unit: &str) -> String {
        if self.off {
            return format!("{} は書かない（配布バージョン）", self.name);
        }
        match &self.err {
            None => format!("{} に {} {unit}", self.name, self.count),
            Some(e) => format!("{} は {e}（それまでに {} {unit}）", self.name, self.count),
        }
    }
}

/// 観測用の4つのファイルと行を作るのに使う値。
struct Streams {
    rows: Vec<CopyRow>,
    csv: TickCsv,
    /// 前のtickのワード。変わったものだけを`_changes.csv`に書くために比べる。
    prev_words: Option<Vec<(u32, Option<u32>)>>,
    ticks: Sink,
    changes: Sink,
    snap: Sink,
    draws: Sink,
    draw_csv: DrawCsv,
    draw_lost: u64,
    /// `_snap.bin`に書く件数の上限（製品は`SNAP_MAX_RECORDS`。検査は小さくする）。
    snap_cap: u64,
    /// 上限を越えたので`_snap.bin`に書かなかった件数。
    snap_skipped: u64,
}

/// `_snap.bin`に書く件数の上限。計測の上限`SCRIPT_MAX_SECONDS`と同じ長さの分（60 fpsで約70 MB）。
/// 台本のないネットワークの実行は計測に上限がないので止めないとファイルが大きくなり続ける。
const SNAP_MAX_RECORDS: u64 = SCRIPT_MAX_SECONDS as u64 * 60;

/// 観測用の4つのファイル（`_ticks.csv`・`_changes.csv`・`_snap.bin`・`_draws.csv`）を書くかどうか。ログの大半を占めるので配布バージョンでは書かない。
/// 本ログの集計・`_net_frames.csv`・`_pacing.csv`・`_menu.csv`は配布バージョンでも詳細なログ（iniの`[log] detail = 1`）なら書く。
fn writes_observe_files(dist: bool) -> bool {
    !dist
}

/// 台本の記録の2つのファイル（`_feed.csv`・`_shots.csv`）を作るかどうか。
/// 中身が入るのは台本の実行だけ。ほかではヘッダだけのファイルが残る。そのため配布バージョンでは作らない。
fn writes_script_files(dist: bool) -> bool {
    !dist
}

/// その秒に途中経過のどの節を書くか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InterimDue {
    /// 試験のまとめの途中経過の節を書くかどうか。
    trial: bool,
    /// 巻き戻しの要約の途中経過の節を書くかどうか。
    rollback: bool,
}

/// 途中経過を書くかどうかを1秒ごとに決める。`last`は前の秒の印の並び、`now`は今の印の並び。
/// 試験のまとめ: RTT以外の印が変わったときと`SUMMARY_EVERY`秒ごと。RTTの印はrollbackで片道がディレイの時間をまたぐたびに 〇 ⇄ － と変わるので比べない
/// 巻き戻しの要約: `SUMMARY_EVERY`秒ごとだけ。長いうえに数は累積なので変わるたびに書かなくてよい
fn interim_due(
    last: Option<&[trial_summary::Mark]>,
    now: &[trial_summary::Mark],
    k: u32,
) -> InterimDue {
    let every = k.is_multiple_of(SUMMARY_EVERY);
    InterimDue {
        trial: last != Some(now) || every,
        rollback: every,
    }
}

impl Streams {
    fn open(rec: &mut dyn RecordEnv, rows: Vec<CopyRow>, files: bool) -> Streams {
        let open = |rec: &mut dyn RecordEnv, suffix: &str| {
            if files {
                Sink::open(rec, suffix)
            } else {
                Sink::off(suffix)
            }
        };
        let mut ticks = open(rec, TICKS_SUFFIX);
        let mut changes = open(rec, CHANGES_SUFFIX);
        let mut snap = open(rec, SNAP_SUFFIX);
        let mut draws = open(rec, DRAWS_SUFFIX);
        ticks.write(format!("{CSV_HEADER},{}\n", copies::csv_header()).as_bytes());
        changes.write(format!("{CHANGES_HEADER}\n").as_bytes());
        snap.write(&snap_header(&rows));
        draws.write(format!("{DRAWS_HEADER}\n").as_bytes());
        Streams {
            rows,
            csv: TickCsv::new(None),
            prev_words: None,
            ticks,
            changes,
            snap,
            draws,
            draw_csv: DrawCsv::new(None),
            draw_lost: 0,
            snap_skipped: 0,
            snap_cap: SNAP_MAX_RECORDS,
        }
    }

    fn set_freq(&mut self, freq: Option<f64>) {
        self.csv.freq_hz = freq;
        self.draw_csv.freq_hz = freq;
    }

    fn write_batch(&mut self, batch: &[Snap], draws: &[DrawRecord]) {
        for s in batch {
            if self.ticks.is_on() {
                let line = format!("{},{}", self.csv.row(&s.rec), csv_columns(&self.rows, s));
                self.ticks.line(&line);
            }
            if self.changes.is_on() {
                let words = change_words(&self.rows, s);
                for l in change_rows(self.prev_words.as_deref(), &words, s) {
                    self.changes.line(&l);
                }
                self.prev_words = Some(words);
            }
            // 上限を越えた分は書かずに数える（`SNAP_MAX_RECORDS`）。
            if self.snap.is_on() {
                if self.snap.count < self.snap_cap {
                    if self.snap.write(&s.bytes()) {
                        self.snap.count += 1;
                    }
                } else {
                    self.snap_skipped += 1;
                }
            }
        }
        for r in draws {
            if self.draws.is_on() {
                let line = self.draw_csv.row(r);
                self.draws.line(&line);
            }
        }
        self.ticks.flush();
        self.changes.flush();
        self.snap.flush();
        self.draws.flush();
    }

    #[cfg(test)]
    fn write_status(&self, out: &mut dyn Write) {
        let _ = writeln!(out, "{}", self.status_text());
    }

    fn status_text(&self) -> String {
        format!(
            "書き出し: {} / {} / {}{} / {}（描画の読み落とし {}）",
            self.ticks.status("行"),
            self.changes.status("行"),
            self.snap.status("件（1024 バイトずつ）"),
            if self.snap_skipped > 0 {
                format!(
                    "（上限 {} 件を越えた {} 件は書いていない）",
                    self.snap_cap, self.snap_skipped
                )
            } else {
                String::new()
            },
            self.draws.status("行"),
            self.draw_lost,
        )
    }
}

/// 接続の作り直しのうち本ログにまだ書いていないものが何回目か。`logged`は書いた回数。この関数が`count`まで進める。
/// `count`が`logged`より少なければ次のセッションに替わったとみなして1回目から数え直す。
fn new_restarts(logged: &mut u32, count: u32) -> std::ops::RangeInclusive<u32> {
    if count < *logged {
        *logged = 0;
    }
    let first = *logged + 1;
    *logged = count;
    first..=count
}

/// 前に書いた途中経過の集計。変わらない行を繰り返さないために持つ。
/// tickの集計は持てる件数の上限（`MAX_RECORDS`）に達すると変わらなくなる。書き出しの行はファイルに書かない設定だといつも同じになる。
/// 終わりの集計と接続の終わりの節では使わずに全部書く。
#[derive(Default)]
struct ProgressEcho {
    ticks: Option<crate::ticks::TickSummary>,
    status: Option<String>,
    /// 行を省いたという断りを書いたかどうか。1回の計測で1回だけ書く。
    noted: bool,
}

/// `overflow`以外が同じかどうか。`overflow`は持ちきれなかった件数。上限に達した後も増え続けるので比べない。終わりの節に書く。
fn same_but_overflow(a: &crate::ticks::TickSummary, b: &crate::ticks::TickSummary) -> bool {
    let mut a = a.clone();
    a.overflow = b.overflow;
    a == *b
}

#[cfg(test)]
thread_local! {
    /// このスレッドで`write_progress`がtickの集計を計算した回数。出力を捨てる実行は本ログの文では見分けられないので数える。
    static SUMMARIZED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// 始めからここまでの集計を本ログに書く。戻り値: tickの集計
/// `freq0`: 始めの1秒で求めたTSCの周波数 / `start_pair`・`now_pair`: 始めと今のTSCとQPCのペア / `qpf`: QPCの周波数
/// `echo`: 渡すと前の節と変わらない行を省く。`None`なら全部書く
#[allow(clippy::too_many_arguments)] // 集計に要るものを1か所で渡す
fn write_progress(
    out: &mut dyn Write,
    label: &str,
    col: &Collected,
    freq0: Option<f64>,
    start_pair: (u64, i64),
    now_pair: (u64, i64),
    qpf: i64,
    streams: &Streams,
    menu: Option<TickStats>,
    echo: Option<&mut ProgressEcho>,
) -> crate::ticks::TickSummary {
    let _ = writeln!(out, "==== 集計（{label}。始めからここまで） ====");
    let now_freq = tsc_frequency(start_pair, now_pair, qpf);
    let _ = match (freq0, now_freq) {
        (Some(f0), Some(f)) => writeln!(
            out,
            "TSC の周波数: 始めの 1 秒の対から {:.3} MHz（CSV の時刻と集計の間隔はこれで出す）/ 始めから今までの対から {:.3} MHz（ずれ {:+.1} ppm。TSC の差 {} / QPC の差 {}）",
            f0 / 1e6,
            f / 1e6,
            (f / f0 - 1.0) * 1e6,
            now_pair.0.wrapping_sub(start_pair.0),
            now_pair.1.wrapping_sub(start_pair.1)
        ),
        _ => writeln!(
            out,
            "TSC の周波数: 始めの 1 秒の対から {} / 始めから今までの対から {}（始め {start_pair:?} / 今 {now_pair:?} / QPC の周波数 {qpf}）。求まらなければ時刻の列と間隔は出さない",
            freq0.map_or("求まらない".to_string(), |f| format!(
                "{:.3} MHz",
                f / 1e6
            )),
            now_freq.map_or("求まらない".to_string(), |f| format!(
                "{:.3} MHz",
                f / 1e6
            )),
        ),
    };
    #[cfg(test)]
    SUMMARIZED.with(|c| c.set(c.get() + 1));
    let ticks = summarize(col, freq0);
    let status = streams.status_text();
    let (same_ticks, same_status) = echo.as_deref().map_or((false, false), |e| {
        (
            e.ticks
                .as_ref()
                .is_some_and(|p| same_but_overflow(p, &ticks)),
            e.status.as_deref() == Some(status.as_str()),
        )
    });
    if !same_ticks {
        write_summary(out, &ticks);
    }
    if !same_status {
        let _ = writeln!(out, "{status}");
    }
    if let Some(e) = echo {
        if (same_ticks || same_status) && !e.noted {
            e.noted = true;
            let _ = writeln!(
                out,
                "集計: tick の集計と書き出しの行は、前の節から変わらないときは書きません（持ちきれなかった件数など増え続ける値は終了時の節に書きます）"
            );
        }
        if !same_ticks {
            e.ticks = Some(ticks.clone());
        }
        e.status = Some(status);
    }
    match menu {
        Some(m) => m.write_summary(out, label),
        None => {
            let _ = writeln!(
                out,
                "メニューとライフ（{label}）: 読み取りのスレッドがありません"
            );
        }
    }
    ticks
}

/// 台本のない実行の計測（`RunLen::Fixed`）。検査が短い`seconds`で呼ぶ。引数は`run_len`と同じ。
#[cfg(test)]
pub fn run(
    hook: &mut dyn HookEnv,
    rec: &mut dyn RecordEnv,
    first_seq: u32,
    out: &mut dyn Write,
    seconds: u32,
) -> (ObserveSummary, crate::ticks::TickSummary) {
    run_len(
        hook,
        rec,
        first_seq,
        out,
        RunLen::Fixed(seconds),
        &GameFacts::default(),
    )
}

/// フックを設置した後の計測の本体。`len`が決めた所で終わる。
/// `first_seq`: tickのリングバッファを読み始める番号。設置の直前に取ったもの / `game`: 設置までに分かったこと（試験のまとめに使う）
/// 台本かネットワークのある実行では100 msごとにfeedのリングバッファと撮影のバッファなども読む（`script_watch::ScriptWatch`）。
///
/// 試験のまとめ（`trial_summary`）は1秒ごとに材料を集めて判定し、印が変わったときと60秒ごとに途中経過を書く（簡潔なログでは印が変わったときだけ）。利用者がゲームを閉じると終わりの節を書く前にプロセスごと消えるため。
/// 終わりの節はここでは書かない。本ログの最後に置くため呼び出し元（`session::run`）がペースなどの集計の後に書く。
pub fn run_len(
    hook: &mut dyn HookEnv,
    rec: &mut dyn RecordEnv,
    first_seq: u32,
    out: &mut dyn Write,
    len: RunLen,
    game: &GameFacts,
) -> (ObserveSummary, crate::ticks::TickSummary) {
    let _ = writeln!(
        detail_out(out),
        "TSC: invariant TSC（CPUID 0x80000007 の EDX bit 8）= {}",
        yes_no(rec.invariant_tsc())
    );
    let qpf = rec.qpc_frequency();
    let divisor_addr = WINDOW_ADDR + WINDOW_CLOCK_DIVISOR;
    let _ = match rec.game_clock_divisor() {
        Some(d) => writeln!(
            detail_out(out),
            "時計: プロセスの QueryPerformanceFrequency = {qpf} / ゲームの [0x{divisor_addr:08X}]（ウィンドウ +0x{WINDOW_CLOCK_DIVISOR:X}。時計の分母。0 なら timeGetTime の処理フロー）= {d}（QPC の周波数の下位 32 ビットと{}）",
            if d == qpf as u32 {
                "一致"
            } else {
                "不一致"
            }
        ),
        None => writeln!(
            detail_out(out),
            "時計: プロセスの QueryPerformanceFrequency = {qpf} / ゲームの [0x{divisor_addr:08X}] は読み取り不能"
        ),
    };

    let rows = rec.copy_table();
    if rows.is_empty() {
        let _ = writeln!(
            out,
            "★★ コピーの表: 入口は 0 行（何もコピーしていない）。_ticks.csv のコピーの列と _changes.csv は空になります。 ★★"
        );
    } else {
        let _ = writeln!(
            detail_out(out),
            "コピーの表（入口が使っているもの。読み返し）: {} 行、合計 {} バイト: {}",
            rows.len(),
            rows.iter().map(|r| r.len).sum::<u32>(),
            rows.iter().map(row_text).collect::<Vec<_>>().join(" / ")
        );
    }
    let mut streams = Streams::open(
        rec,
        rows,
        writes_observe_files(cfg!(feature = "dist")) && crate::log_mode::detail(),
    );
    // 簡潔なログでは`_menu.csv`を書かないので1 msごとに読むスレッドも作らない。
    if crate::log_mode::detail() {
        let _ = match rec.start_menu() {
            Ok(name) => writeln!(
                detail_out(out),
                "メニューとライフ: 別のスレッドで約 1 ms ごとに読み、変わったときだけ {name} へ追記します"
            ),
            Err(why) => writeln!(
                out,
                "メニューとライフ: 読み取りのスレッドの作成不能（{why}）"
            ),
        };
    }
    // 計測の上限（秒）。`None`なら上限なし（`RunLen::Net`）。
    let max_seconds: Option<u32> = match len {
        RunLen::Fixed(s) => Some(s),
        RunLen::Script { max, .. } => Some(max),
        RunLen::Net { max, .. } => max,
    };
    let max_text = max_seconds.map_or("上限なし".to_string(), |m| m.to_string());
    // 台本の入力・撮影・ネットワークのフレームを読んでファイルに書く処理。台本もネットワークもない実行では使わない。
    let mut watch = match len {
        RunLen::Fixed(_) => None,
        RunLen::Script {
            steps, feed_first, ..
        }
        | RunLen::Net {
            steps, feed_first, ..
        } => Some(ScriptWatch::open(
            rec,
            steps,
            feed_first,
            writes_script_files(cfg!(feature = "dist")) && crate::log_mode::detail(),
        )),
    };

    let start_pair = rec.tsc_qpc();
    let start = hook.now_ms();
    let first = hook.counter();
    let _ = match len {
        RunLen::Fixed(seconds) => writeln!(
            detail_out(out),
            "計測: {POLL_MS} ms ごとにリングバッファから tick ごとの記録を読み（seq {first_seq} から）、1000 ms ごとに {seconds} 回、入口を通った回数を読んでファイルへ追記します。{SUMMARY_EVERY} 秒ごとに集計します（始めの値 {first}）"
        ),
        RunLen::Script { tail, max, .. } => writeln!(
            detail_out(out),
            "計測: {POLL_MS} ms ごとにリングバッファから tick ごとの記録・feed の記録・撮影を読み（seq {first_seq} から）、1000 ms ごとに入口を通った回数を読んでファイルへ追記します。台本が終わるか止まってから {tail} 秒で終了します（上限 {max} 秒）。{SUMMARY_EVERY} 秒ごとに集計します（始めの値 {first}）"
        ),
        RunLen::Net {
            tail,
            max: Some(max),
            ..
        } => writeln!(
            detail_out(out),
            "計測: {POLL_MS} ms ごとにリングバッファから tick ごとの記録・feed の記録・撮影を読み（seq {first_seq} から）、1000 ms ごとに入口を通った回数を読んでファイルへ追記します。台本（あれば）とネットワークが終わってから {tail} 秒で終了します（上限 {max} 秒。ネットワークは計測の後も続きます）。{SUMMARY_EVERY} 秒ごとに集計します（始めの値 {first}）"
        ),
        RunLen::Net {
            tail, max: None, ..
        } => writeln!(
            detail_out(out),
            "計測: {POLL_MS} ms ごとにリングバッファから tick ごとの記録・feed の記録・撮影を読み（seq {first_seq} から）、1000 ms ごとに入口を通った回数を読んでファイルへ追記します。ネットワークが終わってから {tail} 秒で終了します（台本のない実行なので、ネットワークが開いている間は計測の上限で止めません。ネットワークは計測の後も続きます）。{SUMMARY_EVERY} 秒ごとに集計します（始めの値 {first}）"
        ),
    };
    let mut next = first_seq;
    let mut draw_next = rec.draw_next_seq();
    let mut col = Collected::default();
    let mut batch: Vec<Snap> = Vec::new();
    let mut draw_batch: Vec<DrawRecord> = Vec::new();
    let mut freq0: Option<f64> = None;
    let mut prev = first;
    let mut min_step = u32::MAX;
    let mut max_step = 0;
    let mut measured = 0;
    let mut script_ended: Option<u32> = None;
    let mut restarts_logged = 0u32;
    // CHECKのズレを本ログに書いたかどうか。全部の値を1回だけ書く。
    let mut desync_logged = false;
    // 同期ズレでマッチを止めたことを本ログに書いたかどうか。順に、止めたとき・自分のEscで戻ったとき。
    let mut stop_logged = (false, false);
    // 前の秒の試験のまとめの印の並び（RTTを除く）。
    let mut last_marks: Option<Vec<trial_summary::Mark>> = None;
    // 前の秒の試験のまとめの項目。簡潔なログの「状態の変化」はこれとの差で書く。
    let mut last_items: Option<Vec<trial_summary::Item>> = None;
    // 前に書いた「rollbackがマッチをやめた」の行。やめた回数が変わるたびに1回書く。簡潔なログにも残す。
    let mut last_abort_line: Option<String> = None;
    let mut matches = crate::match_events::MatchWatch::default();
    // 接続ごとの観戦者の出入りとRTTのサンプル。接続の終わりの節にstallの内訳と一緒に書く。
    let mut link_log = crate::link_log::LinkLog::default();
    let mut last_net: Option<NetSnapshot> = None;
    // 前と変わらない途中経過を繰り返さないために持つ。
    let mut echo = ProgressEcho::default();
    let mut last_rollback_interim: Option<String> = None;
    // 接続し直せる実行で前の秒に接続が終わっていたかどうか。終わった瞬間を見つけて終わりの節を接続ごとに1回だけ書く。
    // ネットワークの数を読めなかった秒は変えない。後始末した後も次のセッションを組み込むまでは前の接続の終わりの数が残る。
    let mut link_end_seen = false;
    // 終わりの節を書いた接続の数。
    let mut links_ended = 0u32;
    // 上限なしの実行でもループの回数はu32に収める（1秒10回で約13年分）。終わりは下の`last`が決める。
    let polls = max_seconds.map_or(u32::MAX, |m| m.saturating_mul(POLLS_PER_SECOND));
    for p in 1..=polls {
        // 次に読む時刻は始めの時刻から数える。1回の待ちが延びても次の回に積もらない。
        let due = start + p as u64 * POLL_MS as u64;
        let now = hook.now_ms();
        if due > now {
            hook.sleep_ms(u32::try_from(due - now).unwrap_or(u32::MAX));
        }
        drain(rec, &mut next, &mut col, &mut batch);
        drain_draws(rec, &mut draw_next, &mut streams.draw_lost, &mut draw_batch);
        if let Some(w) = watch.as_mut() {
            w.poll(rec, freq0);
        }
        if !p.is_multiple_of(POLLS_PER_SECOND) {
            continue;
        }
        let k = p / POLLS_PER_SECOND;
        measured = k;
        if k == 1 {
            let pair = rec.tsc_qpc();
            freq0 = tsc_frequency(start_pair, pair, qpf);
            streams.set_freq(freq0);
            let _ = match freq0 {
                Some(f) => writeln!(
                    detail_out(out),
                    "TSC の周波数: 始めの 1 秒の QPC との対から {:.3} MHz（TSC の差 {} / QPC の差 {} / QPC の周波数 {qpf}）",
                    f / 1e6,
                    pair.0.wrapping_sub(start_pair.0),
                    pair.1.wrapping_sub(start_pair.1)
                ),
                None => writeln!(
                    detail_out(out),
                    "TSC の周波数: 始めの 1 秒では求まりません（始め {start_pair:?} / 1 秒 {pair:?} / QPC の周波数 {qpf}）。時刻の列と間隔は出しません"
                ),
            };
        }
        streams.write_batch(&batch, &draw_batch);
        batch.clear();
        draw_batch.clear();
        if let Some(w) = watch.as_mut() {
            w.flush();
        }
        let c = hook.counter();
        // 回数は32ビットで一周するのでwrappingで引く。
        let step = c.wrapping_sub(prev);
        prev = c;
        min_step = min_step.min(step);
        max_step = max_step.max(step);
        let _ = writeln!(
            detail_out(out),
            "計測 {k}/{max_text}: 経過 {} ms / 回数 {c} / 増分 {step}",
            hook.now_ms().saturating_sub(start)
        );
        if let Some(l) = rec.overlay_stop_line() {
            let _ = writeln!(out, "{l}（{k} 秒の時点）。");
        }
        // ここでflushすると別のスレッドが本ログへ頼んだ行が簡潔なログでも1秒以内に残る。
        let _ = out.flush();
        // ネットワークのセッションを組み込んでいなければ`None`。ただしゲーム内のメニューの実行ではネットワークを開く前でも`Some`。
        let net_now = rec.net_status();
        let net_snap = net_now.as_ref().map(|(snap, _)| *snap);
        if let Some(snap) = net_snap {
            for l in matches.step(&snap, k) {
                let _ = writeln!(out, "{l}");
            }
            for l in link_log.step(&snap, k) {
                let _ = writeln!(out, "{l}");
            }
            last_net = Some(snap);
            for nth in new_restarts(&mut restarts_logged, snap.hs_restarts) {
                let _ = writeln!(out, "{}（{k} 秒の時点）", snap.restart_line(nth));
            }
            if !desync_logged && let Some(l) = snap.desync_line() {
                desync_logged = true;
                let _ = writeln!(
                    out,
                    "ネットワーク: {l}（{k} 秒の時点。{}）",
                    trial_summary::compare_frames_hint()
                );
            }
            // 止めた秒と自分のEscで戻った秒（`stop`のbit1が1）の2回だけ書く。間の秒は描画だけのフレームの数が増えるだけなので書かない。
            if let Some(l) = snap.stop_line() {
                let released = snap.stop & 2 != 0;
                if !stop_logged.0 || (released && !stop_logged.1) {
                    stop_logged = (true, stop_logged.1 || released);
                    let _ = writeln!(out, "ネットワーク: {l}（{k} 秒の時点）");
                }
            }
        }
        if let Some((_, text)) = &net_now
            && let Some(l) = text
                .lines()
                .find(|l| l.starts_with(crate::script_win::ROLLBACK_ABORT_HEAD))
            && last_abort_line.as_deref() != Some(l)
        {
            let _ = writeln!(out, "{l}（{k} 秒の時点）");
            last_abort_line = Some(l.to_string());
        }
        let last = match len {
            RunLen::Fixed(seconds) => k >= seconds,
            RunLen::Net { tail, max, .. } => {
                if script_ended.is_none()
                    && rec.script_progress().finished()
                    && net_snap.is_none_or(|s| s.ended())
                {
                    script_ended = Some(k);
                    let _ = writeln!(
                        out,
                        "ネットワーク: 終わっていました（{k} 秒の時点。{}）。{tail} 秒後に計測を終えます。",
                        net_snap.map_or(
                            "ネットワークのセッションを置いていない".to_string(),
                            |s| s.text()
                        )
                    );
                }
                max.is_some_and(|m| k >= m)
                    || script_ended.is_some_and(|e| k >= e.saturating_add(tail))
            }
            RunLen::Script {
                tail, max, steps, ..
            } => {
                if script_ended.is_none() {
                    let pr = rec.script_progress();
                    if pr.finished() {
                        script_ended = Some(k);
                        let _ = writeln!(
                            out,
                            "台本: 進まなくなりました（{k} 秒の時点。{}）。{tail} 秒後に計測を終えます。",
                            pr.text(Some(steps))
                        );
                    }
                }
                k >= max || script_ended.is_some_and(|e| k >= e.saturating_add(tail))
            }
        };
        // 接続し直せる実行で接続が終わったのを初めて見た秒に終わりの節を書く（`write_link_end`）。計測は続ける。
        // この秒で計測も終えるなら書かない。すぐ後の終わりの処理が同じ中身を書く。
        let mut link_end_written = false;
        if let Some(s) = net_snap {
            let ended_now = s.relink && s.link_ended();
            if ended_now && !link_end_seen && !last {
                links_ended += 1;
                link_end_written = true;
                let text = net_now.as_ref().map_or("", |(_, t)| t.as_str());
                write_link_end(
                    out,
                    links_ended,
                    k,
                    game,
                    rec,
                    s,
                    text,
                    &col,
                    freq0,
                    start_pair,
                    qpf,
                    &streams,
                    &link_log,
                );
            }
            link_end_seen = ended_now;
        }
        // 接続の終わりの節を書いた秒は同じ数が2回並ぶので途中経過を書かない。
        // 途中経過の集計は詳細なログにしか出ないので簡潔なログでは計算もしない。
        if k.is_multiple_of(SUMMARY_EVERY)
            && !last
            && !link_end_written
            && crate::log_mode::detail()
        {
            let pair = rec.tsc_qpc();
            let menu = rec.menu_stats();
            write_progress(
                &mut detail_out(out),
                &format!("途中 {k} 秒"),
                &col,
                freq0,
                start_pair,
                pair,
                qpf,
                &streams,
                menu,
                Some(&mut echo),
            );
        }
        if !last {
            let facts = trial_facts(game, rec, net_snap, None, Stage::Interim(k));
            let items = trial_summary::judge(&facts);
            let now_marks = trial_summary::marks_without_rtt(&items);
            if link_end_written {
                // 途中経過は書かないが次の秒に比べるために印と項目を残す。
                last_marks = Some(now_marks);
                last_items = Some(items);
            } else {
                let due = interim_due(last_marks.as_deref(), &now_marks, k);
                if crate::log_mode::detail() {
                    if due.trial {
                        let _ = write!(out, "{}", trial_summary::render(&facts));
                    }
                } else if last_marks.as_deref() != Some(&now_marks) {
                    // 簡潔なログには印が変わったときに変わった項目の行だけを書く。
                    let _ = write!(
                        out,
                        "{}",
                        trial_summary::render_changes(k, &items, last_items.as_deref())
                    );
                }
                // ゲームを閉じると終わりの要約は残らない。数は累積なので`SUMMARY_EVERY`秒ごとの最後の1つがあれば足りる。
                if due.rollback
                    && let Some((_, text)) = &net_now
                {
                    write_rollback_interim(out, k, text, &mut last_rollback_interim);
                }
                last_marks = Some(now_marks);
                last_items = Some(items);
            }
            // 計測の最後の秒には取り出さない。終わった観戦の節は本ログの終わりの「ネットワークの外」に全部出るので取り出すと同じ行が2回並ぶ。
            write_watch_log(out, k, &rec.watch_log(), k.is_multiple_of(SUMMARY_EVERY));
        }
        if last {
            break;
        }
    }
    drain(rec, &mut next, &mut col, &mut batch);
    drain_draws(rec, &mut draw_next, &mut streams.draw_lost, &mut draw_batch);
    streams.write_batch(&batch, &draw_batch);
    if let Some(w) = watch.as_mut() {
        w.poll(rec, freq0);
        w.flush();
    }
    let end_pair = rec.tsc_qpc();
    let menu = rec.stop_menu();
    let ticks = write_progress(
        &mut detail_out(out),
        "終わり",
        &col,
        freq0,
        start_pair,
        end_pair,
        qpf,
        &streams,
        menu,
        None,
    );
    // 接続が終わると計測も終わる実行（接続し直せない）の接続の終わりの行。接続し直せる実行では`write_link_end`が書いている。
    if let Some(s) = last_net.filter(|s| !s.relink) {
        for l in link_log.end_lines(&s) {
            let _ = writeln!(out, "{l}");
        }
    }
    // 撮影の記録にある描画の番号と突き合わせるために書く。
    let _ = writeln!(
        detail_out(out),
        "描画: 描画のフック地点を通った回数 {}、描画のリングバッファに書いた件 {}",
        rec.draw_calls(),
        rec.draw_next_seq()
    );
    match watch.as_ref() {
        // 台本のない実行でもゲーム内のメニューの実行なら「ネットワークの外」の行（メニューの数）を書く。
        None => {
            crate::script_watch::write_outside_net(&*rec, &mut detail_out(out));
        }
        Some(w) => w.write_summary(rec, &mut detail_out(out), freq0),
    }

    let summary = ObserveSummary {
        samples: measured,
        total: prev.wrapping_sub(first),
        min_step: if measured == 0 { 0 } else { min_step },
        max_step,
    };
    let _ = writeln!(
        detail_out(out),
        "計測の集計: {} 回、合計の増分 {}、1 回（約 1000 ms）あたりの増分 最小 {} / 最大 {}",
        summary.samples,
        summary.total,
        summary.min_step,
        summary.max_step
    );
    (summary, ticks)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    // 配布バージョンでは中身の`_ticks.csv`を読む検査を走らせないのでその検査だけが使うuse宣言は開発用だけ。
    #[cfg(not(feature = "dist"))]
    use crate::copies::tests::snap_with;
    use crate::hook::tests::FakeHook;
    use crate::menu_watch::TimerMode;
    use crate::script_watch::{FEED_SUFFIX, SHOTS_SUFFIX};
    use crate::ticks::tests::sixty_fps;
    #[cfg(not(feature = "dist"))]
    use crate::ticks::tests::{F, FRAME_TSC};
    use crate::ticks::{COPY_TABLE, Record, SLOT_WORDS};
    use std::cell::{Cell, RefCell};
    use std::collections::{HashMap, HashSet};
    use std::rc::Rc;

    #[derive(Clone, Default)]
    pub(crate) struct SharedBuf(
        pub(crate) Rc<RefCell<Vec<u8>>>,
        pub(crate) Rc<RefCell<Vec<usize>>>,
    );
    impl Write for SharedBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            let lines = self.0.borrow().iter().filter(|&&c| c == b'\n').count();
            self.1.borrow_mut().push(lines);
            Ok(())
        }
    }
    impl SharedBuf {
        pub(crate) fn text(&self) -> String {
            String::from_utf8(self.0.borrow().clone()).unwrap()
        }
    }

    pub(crate) fn snap_of_record(r: &Record) -> Snap {
        let mut words = Box::new([0u32; SLOT_WORDS]);
        words[..crate::ticks::BODY_WORDS].copy_from_slice(&r.to_words());
        Snap::from_words(r.seq, words)
    }

    /// 偽のリングバッファ。`records[i]`が番号`base + i`の記録。
    /// `next_seq`を呼ぶたびに（= 1回読むごとに）`per_poll`件ずつ見えるようになる。
    pub(crate) struct FakeRecord {
        pub(crate) records: Vec<Snap>,
        pub(crate) base: u32,
        pub(crate) per_poll: u32,
        pub(crate) polls: Cell<u32>,
        /// 見えている件数を直接決める（`per_poll`より先に効く）。
        pub(crate) visible: Option<fn(u32) -> u32>,
        pub(crate) overwritten: HashSet<u32>,
        /// 1回目だけ「まだ」と答える番号。
        pub(crate) not_yet_once: RefCell<HashSet<u32>>,
        pub(crate) reads: RefCell<Vec<u32>>,
        /// TSCとQPCのペア（呼んだ回数 → ペア）と呼んだ回数。
        pub(crate) pair_fn: fn(u32) -> (u64, i64),
        pub(crate) pairs_read: u32,
        pub(crate) qpf: i64,
        pub(crate) inv: Option<bool>,
        pub(crate) divisor: Option<u32>,
        pub(crate) rows: Vec<CopyRow>,
        pub(crate) outputs: HashMap<String, SharedBuf>,
        pub(crate) open_fail: HashSet<String>,
        pub(crate) menu_fail: bool,
        pub(crate) menu_started: bool,
        pub(crate) menu_stopped: bool,
        /// ネットワークの数（`net_status`を呼んだ回数 → 数）。Noneならネットワークのセッションを組み込んでいない。
        pub(crate) net: Option<fn(u32) -> NetSnapshot>,
        /// ネットワークの外の文（`net_status`を呼んだ回数 → 文）。Noneなら空の文。
        pub(crate) net_text: Option<fn(u32) -> String>,
        pub(crate) net_calls: Cell<u32>,
        /// 観戦者のセッションの材料（`watch_log`を呼んだ回数1, 2, … → 材料）。Noneなら観戦者のセッションがない実行（既定の空）。
        pub(crate) watch: Option<fn(u32) -> WatchLog>,
        pub(crate) watch_calls: u32,
        /// `overlay_stop_line`を呼ばれた回数と何回目にどの行を返すか。本物と同じで1回だけ返す。
        pub(crate) overlay_stop_calls: u32,
        pub(crate) overlay_stop: Option<(u32, String)>,
        /// 試験のまとめの材料（パニックなど）。
        pub(crate) host: HostFacts,
    }

    /// 3 GHzのTSCと10 MHzのQPCがそろって進むペア（呼ぶたびに1秒ずつ進む）。
    fn three_ghz(i: u32) -> (u64, i64) {
        let q = i as i64 * 10_000_000;
        (1_000_000 + q as u64 * 300, q)
    }

    impl FakeRecord {
        pub(crate) fn new(records: Vec<Record>, per_poll: u32) -> Self {
            FakeRecord::with_snaps(records.iter().map(snap_of_record).collect(), per_poll)
        }

        pub(crate) fn with_snaps(records: Vec<Snap>, per_poll: u32) -> Self {
            FakeRecord {
                base: records.first().map_or(0, |r| r.rec.seq),
                records,
                per_poll,
                polls: Cell::new(0),
                visible: None,
                overwritten: HashSet::new(),
                not_yet_once: RefCell::new(HashSet::new()),
                reads: RefCell::new(Vec::new()),
                pair_fn: three_ghz,
                pairs_read: 0,
                qpf: 10_000_000,
                inv: Some(true),
                divisor: Some(10_000_000),
                rows: COPY_TABLE.to_vec(),
                outputs: HashMap::new(),
                open_fail: HashSet::new(),
                menu_fail: false,
                menu_started: false,
                menu_stopped: false,
                net: None,
                net_text: None,
                net_calls: Cell::new(0),
                watch: None,
                watch_calls: 0,
                overlay_stop_calls: 0,
                overlay_stop: None,
                host: HostFacts::default(),
            }
        }

        // `_ticks.csv`などの中身を読む検査だけが使う。その検査は配布バージョンでは走らない。
        #[cfg(not(feature = "dist"))]
        pub(crate) fn output(&self, suffix: &str) -> String {
            self.outputs
                .get(suffix)
                .map(SharedBuf::text)
                .unwrap_or_default()
        }
    }

    impl RecordEnv for FakeRecord {
        fn next_seq(&self) -> u32 {
            let p = self.polls.get() + 1;
            self.polls.set(p);
            let n = match self.visible {
                Some(f) => f(p),
                None => (p * self.per_poll).min(self.records.len() as u32),
            };
            self.base.wrapping_add(n)
        }
        fn read_slot(&self, seq: u32) -> SlotRead {
            self.reads.borrow_mut().push(seq);
            if self.overwritten.contains(&seq) {
                return SlotRead::Overwritten;
            }
            if self.not_yet_once.borrow_mut().remove(&seq) {
                return SlotRead::NotYet;
            }
            SlotRead::Record(self.records[seq.wrapping_sub(self.base) as usize].clone())
        }
        fn tsc_qpc(&mut self) -> (u64, i64) {
            let p = (self.pair_fn)(self.pairs_read);
            self.pairs_read += 1;
            p
        }
        fn qpc_frequency(&self) -> i64 {
            self.qpf
        }
        fn invariant_tsc(&self) -> Option<bool> {
            self.inv
        }
        fn game_clock_divisor(&mut self) -> Option<u32> {
            self.divisor
        }
        fn copy_table(&self) -> Vec<CopyRow> {
            self.rows.clone()
        }
        fn open_output(&mut self, suffix: &str) -> Result<(String, Box<dyn Write>), String> {
            if self.open_fail.contains(suffix) {
                return Err("合成の失敗".to_string());
            }
            let buf = self.outputs.entry(suffix.to_string()).or_default().clone();
            Ok((format!("synthetic{suffix}"), Box::new(buf)))
        }
        fn start_menu(&mut self) -> Result<String, String> {
            if self.menu_fail {
                return Err("合成の失敗".to_string());
            }
            self.menu_started = true;
            Ok(format!("synthetic{MENU_SUFFIX}"))
        }
        fn menu_stats(&mut self) -> Option<TickStats> {
            self.menu_started
                .then(|| TickStats::new(TimerMode::HighResolution))
        }
        fn stop_menu(&mut self) -> Option<TickStats> {
            self.menu_stopped = true;
            self.menu_stats()
        }
        fn net_status(&self) -> Option<(NetSnapshot, String)> {
            let f = self.net?;
            let n = self.net_calls.get();
            self.net_calls.set(n + 1);
            Some((f(n), self.net_text.map_or_else(String::new, |t| t(n))))
        }
        fn host_facts(&mut self) -> HostFacts {
            self.host.clone()
        }
        fn overlay_stop_line(&mut self) -> Option<String> {
            self.overlay_stop_calls += 1;
            match &self.overlay_stop {
                Some((at, line)) if *at == self.overlay_stop_calls => Some(line.clone()),
                _ => None,
            }
        }
        fn watch_log(&mut self) -> WatchLog {
            self.watch_calls += 1;
            self.watch
                .map_or_else(WatchLog::default, |f| f(self.watch_calls))
        }
    }

    #[test]
    fn each_restart_is_logged_once_and_a_new_session_starts_over() {
        let mut logged = 0;
        let got: Vec<Vec<u32>> = [0, 2, 2, 3, 1, 0, 1]
            .map(|count| new_restarts(&mut logged, count).collect())
            .into();
        let want: [&[u32]; 7] = [&[], &[1, 2], &[], &[3], &[1], &[], &[1]];
        assert_eq!(got, want);
    }

    #[test]
    fn snap_bin_stops_at_its_cap_but_ticks_keep_going() {
        assert_eq!(SNAP_MAX_RECORDS, u64::from(SCRIPT_MAX_SECONDS) * 60);
        let mut rec = FakeRecord::new(Vec::new(), 0);
        let rows = rec.copy_table();
        let mut s = Streams::open(&mut rec, rows, true);
        assert_eq!(s.snap_cap, SNAP_MAX_RECORDS, "製品の上限");
        s.snap_cap = 5;
        let batch: Vec<Snap> = (0..8u32)
            .map(|i| Snap::from_words(i, Box::new([0u32; SLOT_WORDS])))
            .collect();
        s.write_batch(&batch, &[]);
        assert_eq!((s.snap.count, s.snap_skipped), (5, 3));
        assert_eq!(s.ticks.count, 8, "表の行は上限に関係なく書く");
        let mut out = Vec::new();
        s.write_status(&mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("上限 5 件を越えた 3 件は書いていない"),
            "{text}"
        );
    }

    #[test]
    fn the_dist_build_does_not_open_the_four_observe_files() {
        assert!(writes_observe_files(false), "開発用は書く");
        assert!(!writes_observe_files(true), "配布バージョンは書かない");
        let mut rec = FakeRecord::new(Vec::new(), 0);
        let rows = rec.copy_table();
        let mut s = Streams::open(&mut rec, rows, false);
        let batch: Vec<Snap> = (0..8u32)
            .map(|i| Snap::from_words(i, Box::new([0u32; SLOT_WORDS])))
            .collect();
        s.write_batch(&batch, &[]);
        for suffix in [TICKS_SUFFIX, CHANGES_SUFFIX, SNAP_SUFFIX, DRAWS_SUFFIX] {
            assert!(!rec.outputs.contains_key(suffix), "{suffix} を開いた");
        }
        assert_eq!((s.ticks.count, s.snap.count, s.snap_skipped), (0, 0, 0));
        let mut out = Vec::new();
        s.write_status(&mut out);
        let text = String::from_utf8(out).unwrap();
        for suffix in [TICKS_SUFFIX, CHANGES_SUFFIX, SNAP_SUFFIX, DRAWS_SUFFIX] {
            assert!(
                text.contains(&format!("{suffix} は書かない（配布バージョン）")),
                "{text}"
            );
        }
        assert!(!text.contains("開けない"), "{text}");
        let mut rec = FakeRecord::new(Vec::new(), 0);
        let rows = rec.copy_table();
        let _ = Streams::open(&mut rec, rows, true);
        for suffix in [TICKS_SUFFIX, CHANGES_SUFFIX, SNAP_SUFFIX, DRAWS_SUFFIX] {
            assert!(rec.outputs.contains_key(suffix), "{suffix} を開かない");
        }
    }

    #[test]
    fn the_dist_build_does_not_write_the_script_files() {
        assert!(writes_script_files(false), "開発用は書く");
        assert!(!writes_script_files(true), "配布バージョンは書かない");
    }

    #[test]
    fn a_script_run_opens_the_script_files_only_in_the_dev_build() {
        let mut h = clock_hook();
        let mut r = FakeRecord::new(sixty_fps(3), 3);
        let len = RunLen::Script {
            tail: 1,
            max: 3,
            steps: 0,
            feed_first: 0,
        };
        run_len(
            &mut h,
            &mut r,
            0,
            &mut Vec::new(),
            len,
            &trial_summary::installed_game_facts(),
        );
        let want = !cfg!(feature = "dist");
        assert_eq!(r.outputs.contains_key(FEED_SUFFIX), want, "{FEED_SUFFIX}");
        assert_eq!(r.outputs.contains_key(SHOTS_SUFFIX), want, "{SHOTS_SUFFIX}");
    }

    #[test]
    fn interim_sections_ignore_rtt_flips_and_roll_back_only_every_minute() {
        use trial_summary::{Item, Mark};
        let marks = |rtt: Mark, sync: Mark| {
            let item = |name, mark| Item {
                mark,
                name,
                text: String::new(),
            };
            trial_summary::marks_without_rtt(&[
                item(trial_summary::N_SYNC, sync),
                item(trial_summary::N_RTT, rtt),
                item(trial_summary::N_END, Mark::Skip),
            ])
        };
        let base = marks(Mark::Ok, Mark::Ok);
        let first = interim_due(None, &base, 1);
        assert_eq!((first.trial, first.rollback), (true, false));
        let mut last = base.clone();
        for (k, rtt) in [
            (2, Mark::Skip),
            (3, Mark::Ok),
            (4, Mark::Skip),
            (5, Mark::Ok),
        ] {
            let now = marks(rtt, Mark::Ok);
            assert_eq!(now, base, "RTT が比べに入っている");
            let due = interim_due(Some(&last), &now, k);
            assert_eq!((due.trial, due.rollback), (false, false), "{k} 秒");
            last = now;
        }
        let changed = marks(Mark::Ok, Mark::Bad);
        let due = interim_due(Some(&last), &changed, 6);
        assert_eq!((due.trial, due.rollback), (true, false));
        let due = interim_due(Some(&changed), &changed, SUMMARY_EVERY);
        assert_eq!((due.trial, due.rollback), (true, true));
    }

    #[test]
    fn net_runs_end_after_the_net_and_log_each_restart() {
        use crate::net_watch::restart_code;
        use higanr_core::handshake::{FailReason, Restart};
        fn snap(i: u32) -> NetSnapshot {
            // 0・1回目: 接続する前（作り直し0 → 1）。2・3回目: 作り直し3（2回ぶんまとめて増えた）。4回目から: 終えた。
            let (phase, restarts) = match i {
                0 => (0, 0),
                1 => (0, 1),
                2 | 3 => (4, 3),
                _ => (5, 3),
            };
            NetSnapshot {
                phase,
                hs_restarts: restarts,
                hs_restart_last: restart_code(Some((FailReason::NothingReceived, Restart::Fresh))),
                ..NetSnapshot::default()
            }
        }
        let len = |max| RunLen::Net {
            tail: 3,
            max: Some(max),
            steps: 0,
            feed_first: 0,
        };
        let mut h = clock_hook();
        let mut rec = FakeRecord::new(Vec::new(), 0);
        rec.net = Some(snap);
        let mut out = Vec::new();
        run_len(
            &mut h,
            &mut rec,
            0,
            &mut out,
            len(100),
            &GameFacts::default(),
        );
        let log = String::from_utf8(out).unwrap();
        for n in 1..=3 {
            let line = format!("ネットワーク: 接続の手順を作り直しました（{n} 回目。");
            assert_eq!(log.matches(&line).count(), 1, "{n} 回目: {log}");
        }
        assert!(!log.contains("（4 回目。"), "{log}");
        for n in [2, 3] {
            assert!(
                log.contains(&format!(
                    "{n} 回目。10 秒のあいだ相手から 1 通も届かなかった。最初から作り直した）（受信ソケットに届いた 0 通。捨てた受信: 候補に無い送り元 0 通 / タグの誤り 0 通 / 別のセッション 0 通）（3 秒の時点）"
                )),
                "{n} 回目: {log}"
            );
        }
        assert!(
            log.contains("ネットワーク: 終わっていました（5 秒の時点。"),
            "{log}"
        );
        assert!(log.contains("計測の集計: 8 回"), "{log}");
        let mut h = clock_hook();
        let mut rec = FakeRecord::new(Vec::new(), 0);
        let mut out = Vec::new();
        run_len(
            &mut h,
            &mut rec,
            0,
            &mut out,
            len(100),
            &GameFacts::default(),
        );
        let log = String::from_utf8(out).unwrap();
        assert!(
            log.contains(
                "ネットワーク: 終わっていました（1 秒の時点。ネットワークのセッションを置いていない）"
            ),
            "{log}"
        );
        assert!(log.contains("計測の集計: 4 回"), "{log}");
        let mut h = clock_hook();
        let mut rec = FakeRecord::new(Vec::new(), 0);
        rec.net = Some(|_| NetSnapshot {
            phase: 4,
            ..NetSnapshot::default()
        });
        let mut out = Vec::new();
        run_len(&mut h, &mut rec, 0, &mut out, len(6), &GameFacts::default());
        let log = String::from_utf8(out).unwrap();
        assert!(!log.contains("終わっていました"), "{log}");
        assert!(log.contains("計測の集計: 6 回"), "{log}");
    }

    #[test]
    fn a_net_run_without_a_cap_runs_past_the_script_cap_until_the_net_ends() {
        // ネットワークが終わるnet_statusの呼び出し番号（0始まりなので計測END + 1秒目に終わったと見える）。
        const END: u32 = SCRIPT_MAX_SECONDS + 300;
        fn snap(i: u32) -> NetSnapshot {
            NetSnapshot {
                phase: if i < END { 4 } else { 5 },
                ..NetSnapshot::default()
            }
        }
        let run_with = |max| {
            let mut h = clock_hook();
            let mut rec = FakeRecord::new(Vec::new(), 0);
            rec.net = Some(snap);
            let mut out = Vec::new();
            run_len(
                &mut h,
                &mut rec,
                0,
                &mut out,
                RunLen::Net {
                    tail: 3,
                    max,
                    steps: 0,
                    feed_first: 0,
                },
                &trial_summary::installed_game_facts(),
            );
            String::from_utf8(out).unwrap()
        };
        let log = run_with(None);
        let ended_at = END + 1;
        assert!(
            log.contains(&format!(
                "ネットワーク: 終わっていました（{ended_at} 秒の時点。"
            )),
            "{}",
            &log[log.len().saturating_sub(3000)..]
        );
        assert!(
            log.contains(&format!("計測の集計: {} 回", ended_at + 3)),
            "{}",
            &log[log.len().saturating_sub(3000)..]
        );
        assert!(log.contains("ネットワークが開いている間は計測の上限で止めません"));
        assert!(log.contains(&format!("計測 {}/上限なし: ", SCRIPT_MAX_SECONDS + 1)));
        assert!(log.contains(&format!(
            "==== 試験のまとめ（途中経過。計測 {} 秒の時点） ====",
            SCRIPT_MAX_SECONDS + SUMMARY_EVERY
        )));
        let log = run_with(Some(SCRIPT_MAX_SECONDS));
        assert!(!log.contains("終わっていました"));
        assert!(log.contains(&format!("計測の集計: {SCRIPT_MAX_SECONDS} 回")));
        assert!(log.contains(&format!(
            "（上限 {SCRIPT_MAX_SECONDS} 秒。ネットワークは計測の後も続きます）"
        )));
        assert!(!log.contains("上限なし"));
    }

    #[test]
    fn trial_summary_is_written_when_the_marks_change() {
        use higanr_core::wire::Check;
        fn snap(i: u32) -> NetSnapshot {
            let chk = |rng| Check {
                seg: 0,
                frame: 60,
                rng_state: rng,
                rng_count: 9,
                life_1p: 10,
                life_2p: 10,
            };
            match i {
                0 | 1 => NetSnapshot::default(),
                2 | 3 => NetSnapshot {
                    phase: 4,
                    connected: true,
                    path_kind: 2,
                    segs_started: 1,
                    check_matches: 3,
                    agreed_mismatch: Some(0),
                    ..NetSnapshot::default()
                },
                _ => NetSnapshot {
                    phase: 5,
                    end: 4,
                    end_detail: 60,
                    connected: true,
                    path_kind: 2,
                    segs_started: 1,
                    check_matches: 3,
                    agreed_mismatch: Some(0),
                    desync: Some((chk(0x1111), chk(0x2222))),
                    ..NetSnapshot::default()
                },
            }
        }
        let len = RunLen::Net {
            tail: 3,
            max: Some(100),
            steps: 0,
            feed_first: 0,
        };
        let mut h = clock_hook();
        let mut rec = FakeRecord::new(Vec::new(), 0);
        rec.net = Some(snap);
        let mut out = Vec::new();
        run_len(
            &mut h,
            &mut rec,
            0,
            &mut out,
            len,
            &trial_summary::installed_game_facts(),
        );
        let log = String::from_utf8(out).unwrap();
        let heads: Vec<_> = log
            .lines()
            .filter(|l| l.starts_with("==== 試験のまとめ"))
            .collect();
        assert_eq!(
            heads,
            [
                "==== 試験のまとめ（途中経過。計測 1 秒の時点） ====",
                "==== 試験のまとめ（途中経過。計測 3 秒の時点） ====",
                "==== 試験のまとめ（途中経過。計測 5 秒の時点） ====",
            ],
            "{log}"
        );
        let last = &log[log.rfind("==== 試験のまとめ").unwrap()..];
        assert!(
            last.contains("× 同期: CHECK がずれた（seg 0 frame 60）"),
            "{last}"
        );
        assert!(
            last.contains("乱数の状態 0x1111") && last.contains("乱数の状態 0x2222"),
            "{last}"
        );
        assert!(last.contains("〇 接続できたか: 接続した"), "{last}");
        assert_eq!(
            log.matches("ネットワーク: CHECK のズレ: 自分の CHECK: seg 0 frame 60 乱数の状態 0x1111 抽選回数 9 1P ライフ 10 2P ライフ 10 / 相手の CHECK: seg 0 frame 60 乱数の状態 0x2222")
                .count(),
            1,
            "{log}"
        );
        assert!(log.contains("（5 秒の時点。"), "{log}");
        let mut h = clock_hook();
        let mut rec = FakeRecord::new(Vec::new(), 0);
        let mut out = Vec::new();
        run_len(
            &mut h,
            &mut rec,
            0,
            &mut out,
            RunLen::Net {
                tail: 3,
                max: Some(100),
                steps: 0,
                feed_first: 0,
            },
            &GameFacts::default(),
        );
        let log = String::from_utf8(out).unwrap();
        assert_eq!(log.matches("==== 試験のまとめ").count(), 1, "{log}");
    }

    /// 簡潔なログ用のネットワークの数: 接続 → マッチが始まる → マッチが終わる → CHECKがずれる。
    fn brief_snap(i: u32) -> NetSnapshot {
        use higanr_core::wire::Check;
        let chk = |rng| Check {
            seg: 0,
            frame: 60,
            rng_state: rng,
            rng_count: 9,
            life_1p: 10,
            life_2p: 10,
        };
        let linked = NetSnapshot {
            connected: true,
            path_kind: 2,
            agreed_mismatch: Some(0),
            ..NetSnapshot::default()
        };
        match i {
            0 | 1 => NetSnapshot::default(),
            2 | 3 => NetSnapshot {
                phase: 4,
                segs_started: 1,
                check_matches: 3,
                ..linked
            },
            4 => NetSnapshot {
                phase: 1,
                segs_started: 1,
                check_matches: 3,
                ..linked
            },
            _ => NetSnapshot {
                phase: 5,
                end: 4,
                end_detail: 60,
                segs_started: 1,
                check_matches: 3,
                desync: Some((chk(0x1111), chk(0x2222))),
                ..linked
            },
        }
    }

    fn brief_run(snap: fn(u32) -> NetSnapshot) -> (String, FakeRecord) {
        let mut h = clock_hook();
        let mut rec = FakeRecord::new(Vec::new(), 0);
        rec.net = Some(snap);
        let mut out = Vec::new();
        crate::log_mode::with_detail(false, || {
            run_len(
                &mut h,
                &mut rec,
                0,
                &mut out,
                RunLen::Net {
                    tail: 3,
                    max: Some(100),
                    steps: 0,
                    feed_first: 0,
                },
                &trial_summary::installed_game_facts(),
            )
        });
        (String::from_utf8(out).unwrap(), rec)
    }

    #[test]
    fn brief_log_keeps_events_and_anomalies_but_not_the_per_second_noise() {
        let (log, rec) = brief_run(brief_snap);
        for noise in [
            "計測 1/",
            "==== 集計",
            "TSC の周波数",
            "tick の集計",
            "書き出し:",
        ] {
            assert!(!log.contains(noise), "{noise} が簡潔なログに出た:\n{log}");
        }
        assert_eq!(
            log.matches("==== 試験のまとめ").count(),
            0,
            "全文の途中経過は書かない:\n{log}"
        );
        let heads: Vec<_> = log
            .lines()
            .filter(|l| l.starts_with("==== 状態の変化"))
            .collect();
        assert_eq!(
            heads,
            [
                "==== 状態の変化（1 秒の時点） ====",
                "==== 状態の変化（3 秒の時点） ====",
                "==== 状態の変化（6 秒の時点） ====",
            ],
            "{log}"
        );
        // 最初は 〇 と × だけ。次は接続した／マッチが始まった項目だけ。最後は同期のズレ。
        let first = log.split("==== 状態の変化（3 秒").next().unwrap();
        assert!(first.contains("〇 花映塚のバージョン: "), "{first}");
        assert!(!first.contains("－ "), "最初の節に － が出た:\n{first}");
        let last = &log[log.rfind("==== 状態の変化").unwrap()..];
        assert!(
            last.contains("× 同期: CHECK がずれた（seg 0 frame 60）"),
            "{last}"
        );
        assert!(
            !last.contains("〇 花映塚のバージョン"),
            "変わらない項目を繰り返した:\n{last}"
        );
        assert!(log.contains("マッチ: 1 マッチ目が始まりました"), "{log}");
        assert!(log.contains("マッチ: 1 マッチ目が終わりました"), "{log}");
        assert_eq!(
            log.matches("ネットワーク: CHECK のズレ: 自分の CHECK: seg 0 frame 60")
                .count(),
            1,
            "{log}"
        );
        // 簡潔なログでは書いていないCSVを見比べるようには案内せず、詳細なログで再現するよう案内する。
        assert!(!log.contains("_net_frames"), "{log}");
        assert!(log.contains("detail を 1 にして再現してください"), "{log}");
        // 開いたファイルはない。1 msごとのスレッドも作らない。
        assert!(rec.outputs.is_empty(), "{:?}", rec.outputs.keys());
        assert!(!rec.menu_started);
    }

    #[test]
    fn brief_log_says_once_per_change_why_a_rollback_match_was_abandoned() {
        use crate::script_win::ROLLBACK_ABORT_HEAD;
        fn text(i: u32) -> String {
            match i {
                0..=2 => "受信 …\n巻き戻し（フック）: ふつうの行".to_string(),
                3..=4 => format!(
                    "受信 …\n{ROLLBACK_ABORT_HEAD} 1 回。最初は「x」（確定したフレーム 1259 の後）"
                ),
                _ => format!(
                    "受信 …\n{ROLLBACK_ABORT_HEAD} 2 回。最初は「x」（確定したフレーム 1259 の後）"
                ),
            }
        }
        let run = |net_text: fn(u32) -> String| {
            let mut h = clock_hook();
            let mut rec = FakeRecord::new(Vec::new(), 0);
            rec.net = Some(brief_snap);
            rec.net_text = Some(net_text);
            let mut out = Vec::new();
            crate::log_mode::with_detail(false, || {
                run_len(
                    &mut h,
                    &mut rec,
                    0,
                    &mut out,
                    RunLen::Net {
                        tail: 3,
                        max: Some(100),
                        steps: 0,
                        feed_first: 0,
                    },
                    &trial_summary::installed_game_facts(),
                )
            });
            String::from_utf8(out).unwrap()
        };
        let log = run(text);
        assert_eq!(log.matches("マッチをやめた 1 回").count(), 1, "{log}");
        assert_eq!(log.matches("マッチをやめた 2 回").count(), 1, "{log}");
        assert!(log.contains("確定したフレーム 1259 の後）（"), "{log}");
        let quiet = run(|_| "受信 …\n巻き戻し（フック）: ふつうの行".to_string());
        assert!(!quiet.contains("マッチをやめた"), "{quiet}");
    }

    #[test]
    fn brief_log_keeps_the_reason_a_watch_ended_but_not_the_receive_dump() {
        fn watch(i: u32) -> WatchLog {
            if i == 2 {
                WatchLog {
                    ended: vec![(
                        1,
                        "観戦者のルーム: 入った 1・ルームの失敗 2\n観戦者: 段階 終えた / 終わり 相手の沈黙\n受信 Some(RecvStats { x })"
                            .to_string(),
                    )],
                    live: None,
                }
            } else {
                WatchLog::default()
            }
        }
        let mut h = clock_hook();
        let mut rec = FakeRecord::new(Vec::new(), 0);
        rec.net = Some(brief_snap);
        rec.watch = Some(watch);
        let mut out = Vec::new();
        crate::log_mode::with_detail(false, || {
            run_len(
                &mut h,
                &mut rec,
                0,
                &mut out,
                RunLen::Net {
                    tail: 3,
                    max: Some(100),
                    steps: 0,
                    feed_first: 0,
                },
                &trial_summary::installed_game_facts(),
            )
        });
        let log = String::from_utf8(out).unwrap();
        assert!(log.contains("==== 1 回目の観戦の終わり"), "{log}");
        assert!(log.contains("ルームの失敗 2"), "{log}");
        assert!(log.contains("終わり 相手の沈黙"), "{log}");
        assert!(!log.contains("RecvStats"), "{log}");
    }

    #[test]
    fn a_brief_fixed_run_opens_no_files() {
        let mut h = clock_hook();
        let mut rec = FakeRecord::new(Vec::new(), 0);
        let mut out = Vec::new();
        crate::log_mode::with_detail(false, || run(&mut h, &mut rec, 0, &mut out, 3));
        assert!(rec.outputs.is_empty(), "{:?}", rec.outputs.keys());
    }

    #[test]
    fn brief_log_reports_a_panic_in_the_net_path() {
        let mut h = clock_hook();
        let mut rec = FakeRecord::new(Vec::new(), 0);
        rec.net = Some(brief_snap);
        rec.host.net_panicked = true;
        let mut out = Vec::new();
        crate::log_mode::with_detail(false, || {
            run_len(
                &mut h,
                &mut rec,
                0,
                &mut out,
                RunLen::Net {
                    tail: 3,
                    max: Some(100),
                    steps: 0,
                    feed_first: 0,
                },
                &trial_summary::installed_game_facts(),
            )
        });
        let log = String::from_utf8(out).unwrap();
        assert!(
            log.contains("× パニック: 対戦の通信の入口 でパニックを受けて"),
            "{log}"
        );
    }

    #[test]
    fn brief_log_does_not_compute_the_interim_tick_summary() {
        let go = |detail: bool| {
            let mut h = clock_hook();
            let mut rec = FakeRecord::new(sixty_fps(180), 6);
            let mut out = Vec::new();
            SUMMARIZED.with(|c| c.set(0));
            let (_, ticks) = crate::log_mode::with_detail(detail, || {
                run(&mut h, &mut rec, 0, &mut out, SUMMARY_EVERY * 2 + 1)
            });
            (SUMMARIZED.with(std::cell::Cell::get), ticks)
        };
        let (detail_runs, detail_ticks) = go(true);
        let (brief_runs, brief_ticks) = go(false);
        assert_eq!(detail_runs, 3, "途中経過の2回と終わり");
        assert_eq!(brief_runs, 1, "終わりの1回だけ");
        // 試験のまとめが使う終わりの集計は同じ。
        assert_eq!(brief_ticks, detail_ticks);
    }

    #[test]
    fn brief_log_does_not_compute_the_tick_summary_when_a_link_ends() {
        let go = |detail: bool| {
            SUMMARIZED.with(|c| c.set(0));
            let log = crate::log_mode::with_detail(detail, || run_relink(|i| relink_snap(i, true)));
            assert!(log.contains("==== 2 回目の接続の終わり（"), "{log}");
            SUMMARIZED.with(std::cell::Cell::get)
        };
        assert_eq!(go(true), 3, "接続の終わりの2回と計測の終わり");
        assert_eq!(go(false), 1, "計測の終わりの1回だけ");
    }

    #[test]
    fn detail_log_still_has_the_per_second_lines_and_the_files() {
        let mut h = clock_hook();
        let mut rec = FakeRecord::new(Vec::new(), 0);
        rec.net = Some(brief_snap);
        let mut out = Vec::new();
        crate::log_mode::with_detail(true, || {
            run_len(
                &mut h,
                &mut rec,
                0,
                &mut out,
                RunLen::Net {
                    tail: 3,
                    max: Some(100),
                    steps: 0,
                    feed_first: 0,
                },
                &trial_summary::installed_game_facts(),
            )
        });
        let detail = String::from_utf8(out).unwrap();
        assert!(detail.contains("計測 1/"), "{detail}");
        assert!(detail.contains("==== 試験のまとめ（途中経過。計測 1 秒の時点） ===="));
        assert!(!detail.contains("==== 状態の変化"));
        assert!(rec.menu_started);
        let (brief, _) = brief_run(brief_snap);
        assert!(
            brief.lines().count() * 3 < detail.lines().count(),
            "簡潔 {} 行 / 詳細 {} 行",
            brief.lines().count(),
            detail.lines().count()
        );
    }

    #[test]
    fn rollback_summary_is_written_with_each_interim_summary() {
        fn snap(i: u32) -> NetSnapshot {
            if i < 2 {
                return NetSnapshot::default();
            }
            NetSnapshot {
                phase: 4,
                connected: true,
                path_kind: 2,
                segs_started: 1,
                check_matches: i,
                agreed_mismatch: Some(0),
                ..NetSnapshot::default()
            }
        }
        fn text(i: u32) -> String {
            let head = "受信 合成 / 開始のフックを通った 0 回";
            if i < 2 {
                return head.to_string();
            }
            format!(
                "{head}\n巻き戻し（製品の処理フロー）: コピー {i}0\nネットワークの外の別の行 {i}\n巻き戻し（状態機械）: 書き戻し {i}1"
            )
        }
        let mut h = clock_hook();
        let mut rec = FakeRecord::new(Vec::new(), 0);
        rec.net = Some(snap);
        rec.net_text = Some(text);
        let mut out = Vec::new();
        run_len(
            &mut h,
            &mut rec,
            0,
            &mut out,
            RunLen::Net {
                tail: 3,
                max: Some(65),
                steps: 0,
                feed_first: 0,
            },
            &trial_summary::installed_game_facts(),
        );
        let log = String::from_utf8(out).unwrap();
        // 試験のまとめの途中経過は1秒目（接続する前）・3秒目（印が変わる）・60秒目。巻き戻しの要約は60秒目だけ。
        let heads: Vec<_> = log
            .lines()
            .filter(|l| l.starts_with("==== 試験のまとめ（途中経過"))
            .collect();
        assert_eq!(heads.len(), 3, "{log}");
        assert_eq!(
            log.matches("---- 巻き戻しの要約（途中経過。").count(),
            1,
            "{log}"
        );
        let at = log
            .find("---- 巻き戻しの要約（途中経過。60 秒の時点までの合計")
            .expect("60 秒目の巻き戻しの要約が無い");
        let tail: Vec<_> = log[at..].lines().skip(1).take(3).collect();
        assert_eq!(
            tail[..2],
            [
                "巻き戻し（製品の処理フロー）: コピー 590",
                "巻き戻し（状態機械）: 書き戻し 591"
            ],
            "{log}"
        );
        assert!(tail[2].starts_with("計測 61/"), "{log}");
        assert!(
            !log[at..]
                .lines()
                .take(4)
                .any(|l| l.contains("ネットワークの外の別の行"))
        );
    }

    /// 接続し直せる実行（`relink`）のネットワークの数。`i`は呼んだ回数（1秒に1回）。
    /// 1本目: 0〜2回目は接続中、3〜7回目は終わったまま
    /// 2本目: 8〜10回目は接続中（数は0から数え直し）、11回目から終わり。`ends`がfalseならどちらも終わらない
    fn relink_snap(i: u32, ends: bool) -> NetSnapshot {
        let ended = ends && ((3..8).contains(&i) || i >= 11);
        NetSnapshot {
            phase: if ended { 5 } else { 4 },
            end: if ended { 1 } else { 0 },
            connected: true,
            path_kind: 2,
            segs_started: 1,
            check_matches: i,
            agreed_mismatch: Some(0),
            relink: true,
            ..NetSnapshot::default()
        }
    }

    /// ネットワークの外の文。どの回の文が書かれたかを見分けられるように巻き戻しの行の数に回の番号を入れる。
    fn relink_text(i: u32) -> String {
        format!(
            "受信 合成\n巻き戻し（製品の処理フロー）: コピー {i}0\nネットワークの外の別の行 {i}"
        )
    }

    fn run_relink(net: fn(u32) -> NetSnapshot) -> String {
        let mut h = clock_hook();
        let mut rec = FakeRecord::new(Vec::new(), 0);
        rec.net = Some(net);
        rec.net_text = Some(relink_text);
        let mut out = Vec::new();
        run_len(
            &mut h,
            &mut rec,
            0,
            &mut out,
            RunLen::Net {
                tail: 3,
                max: Some(20),
                steps: 0,
                feed_first: 0,
            },
            &trial_summary::installed_game_facts(),
        );
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_relinkable_run_writes_an_end_section_for_each_link_and_keeps_measuring() {
        let log = run_relink(|i| relink_snap(i, true));
        let heads: Vec<_> = log
            .lines()
            .filter(|l| l.contains("回目の接続の終わり（"))
            .collect();
        assert_eq!(
            heads,
            [
                "==== 1 回目の接続の終わり（4 秒の時点。計測は続ける。次の接続を待つ） ====",
                "==== 2 回目の接続の終わり（12 秒の時点。計測は続ける。次の接続を待つ） ====",
            ],
            "{log}"
        );
        for (n, k, i) in [(1, 4, 3), (2, 12, 11)] {
            let at = log.find(&format!("==== {n} 回目の接続の終わり（")).unwrap();
            let sec = &log[at..];
            let sec = &sec[..sec.find(&format!("計測 {}/", k + 1)).expect(sec)];
            assert!(
                sec.contains(&format!(
                    "==== 集計（{n} 回目の接続の終わり。始めからここまで） ===="
                )),
                "{sec}"
            );
            assert!(sec.contains("書き出し"), "{sec}");
            assert!(
                sec.contains(&format!(
                    "==== 試験のまとめ（{n} 回目の接続の終わり。{k} 秒の時点） ====\n"
                )),
                "{sec}"
            );
            assert!(sec.contains("〇 接続できたか: 接続した"), "{sec}");
            assert!(
                sec.contains(&format!(
                    "---- 巻き戻しの要約（{n} 回目の接続の終わり。{k} 秒の時点までの合計。終わりの要約と同じ形） ----\n巻き戻し（製品の処理フロー）: コピー {i}0\n"
                )),
                "{sec}"
            );
            assert!(!sec.contains("ネットワークの外の別の行"), "{sec}");
            assert!(!sec.contains("途中経過"), "{sec}");
        }
        assert!(!log.contains("==== 試験のまとめ ====\n"), "{log}");
        assert!(!log.contains("終わっていました"), "{log}");
        assert!(log.contains("計測の集計: 20 回"), "{log}");
    }

    #[test]
    fn link_end_sections_only_when_a_relinkable_link_ends() {
        let log = run_relink(|i| relink_snap(i, false));
        assert!(!log.contains("接続の終わり"), "{log}");
        assert!(log.contains("計測の集計: 20 回"), "{log}");
        let log = run_relink(|i| NetSnapshot {
            relink: false,
            ..relink_snap(i, true)
        });
        assert!(!log.contains("接続の終わり"), "{log}");
        assert!(
            log.contains("ネットワーク: 終わっていました（4 秒の時点。"),
            "{log}"
        );
        assert!(log.contains("計測の集計: 7 回"), "{log}");
    }

    /// 1本目は0〜2回目の読みで接続して進み、3回目から終わる。観戦者が1人入り（1回目）、抜ける（終わり）。RTTの測定は1秒に1個。
    fn ending_link_snap(i: u32) -> NetSnapshot {
        let ended = i >= 3;
        NetSnapshot {
            phase: if ended { 5 } else { 4 },
            end: if ended { 5 } else { 0 },
            end_detail: u32::from(ended),
            connected: true,
            path_kind: 2,
            segs_started: 1,
            relink: true,
            link_started_ms: 4_000,
            played: 600,
            stalls: 10,
            stalls_sync: 6,
            stalls_ahead: 3,
            stalls_boundary: 1,
            rtt_ms: Some([170, 180, 176, 176][i.min(3) as usize]),
            rtt_pongs: i + 1,
            agreed_mismatch: Some(0),
            spectators: Some(crate::net_watch::SpectatorCounts {
                now: u32::from((1..3).contains(&i)),
                joined: u32::from(i >= 1),
                left: u32::from(ended),
                ..Default::default()
            }),
            ..NetSnapshot::default()
        }
    }

    #[test]
    fn the_link_end_section_carries_the_stall_split_rtt_and_spectator_counts() {
        let mut h = clock_hook();
        let mut rec = FakeRecord::new(Vec::new(), 0);
        rec.net = Some(ending_link_snap);
        rec.net_text = Some(relink_text);
        let mut out = Vec::new();
        run_len(
            &mut h,
            &mut rec,
            0,
            &mut out,
            RunLen::Net {
                tail: 3,
                max: Some(12),
                steps: 0,
                feed_first: 0,
            },
            &trial_summary::installed_game_facts(),
        );
        let log = String::from_utf8(out).unwrap();
        assert_eq!(
            log.matches("観戦: 自分に観戦者が入りました（1 人。いま 1 人")
                .count(),
            1,
            "{log}"
        );
        assert_eq!(
            log.matches(
                "観戦: 観戦者が抜けました（自分で抜けた 1 人・応答が無く外した 0 人。いま 0 人"
            )
            .count(),
            1,
            "{log}"
        );
        let at = log.find("==== 1 回目の接続の終わり（").expect(&log);
        let sec = &log[at..];
        let sec = &sec[..sec.find("計測 5/").expect(sec)];
        for want in [
            "接続: stall の内訳（フレーム数）: 時刻合わせ 6 / 先に行き過ぎ 3 / 境目 1 / 相手の入力待ち 0 / ほか 0（合計 10）。使ったフレーム 600 のうち 1.67%",
            "接続: RTT 中央値 176 ms / 最大 180 ms（測れた PONG 4 個のうち、1 秒ごとの読み取りで採れた標本 4 個。見逃し 0 個）",
            "接続: 観戦者 入った 1 人 / 自分で抜けた 1 人 / 応答が無く外した 0 人 / 上限で断った 0 人（終わりにいた 0 人）",
        ] {
            assert!(sec.contains(want), "{want}\n---\n{sec}");
        }
        assert_eq!(log.matches("接続: stall の内訳").count(), 1, "{log}");
        // マッチの始まりと終わりの番号が揃い、終わりの行に接続の終わりの理由が付く。
        assert!(log.contains("マッチ: 1 マッチ目が始まりました"), "{log}");
        assert!(
            log.contains("マッチ: 1 マッチ目が終わりました（接続が終わったため（自分から終えた）"),
            "{log}"
        );
    }

    #[test]
    fn the_link_end_section_carries_the_host_tree_and_measure_rows() {
        let mut h = clock_hook();
        let mut rec = FakeRecord::new(Vec::new(), 0);
        rec.net = Some(ending_link_snap);
        rec.net_text = Some(|i| {
            format!(
                "{}\n観戦: 観戦者 {i} 人（合成）\n観戦者のツリー: 中継役 1 人 / 中継役への振り分け {i}（合成）\n上り回線速度の測定: 観戦者へ測定依頼を送った 1（合成） / 速度の確定 {i}・測定不能 0",
                relink_text(i)
            )
        });
        let mut out = Vec::new();
        run_len(
            &mut h,
            &mut rec,
            0,
            &mut out,
            RunLen::Net {
                tail: 3,
                max: Some(12),
                steps: 0,
                feed_first: 0,
            },
            &trial_summary::installed_game_facts(),
        );
        let log = String::from_utf8(out).unwrap();
        let at = log.find("==== 1 回目の接続の終わり（").expect(&log);
        let sec = &log[at..];
        let sec = &sec[..sec.find("計測 5/").expect(sec)];
        for want in [
            "\n観戦者のツリー: 中継役 1 人 / 中継役への振り分け 3（合成）\n",
            "\n上り回線速度の測定: 観戦者へ測定依頼を送った 1（合成） / 速度の確定 3・測定不能 0\n",
        ] {
            assert_eq!(sec.matches(want).count(), 1, "{want}\n---\n{sec}");
        }
        // 長い集計の行（観戦: …）はこの節にコピーしない。
        assert!(!sec.contains("観戦: 観戦者 3 人（合成）"), "{sec}");
    }

    #[test]
    fn unchanged_interim_lines_are_not_repeated() {
        let mut h = clock_hook();
        let mut rec = FakeRecord::new(Vec::new(), 0);
        rec.net = Some(|_| NetSnapshot {
            phase: 4,
            connected: true,
            segs_started: 1,
            agreed_mismatch: Some(0),
            ..NetSnapshot::default()
        });
        rec.net_text = Some(|_| "受信 合成\n巻き戻し（製品の処理フロー）: コピー 7".to_string());
        let mut out = Vec::new();
        run_len(
            &mut h,
            &mut rec,
            0,
            &mut out,
            RunLen::Net {
                tail: 3,
                max: Some(185),
                steps: 0,
                feed_first: 0,
            },
            &trial_summary::installed_game_facts(),
        );
        let log = String::from_utf8(out).unwrap();
        // 途中経過は60・120・180秒。同じ中身は最初の1回だけ。終わりの集計は毎回の全部を書く。
        assert_eq!(
            log.matches("---- 巻き戻しの要約（途中経過。").count(),
            1,
            "{log}"
        );
        assert_eq!(log.matches("==== 集計（途中 ").count(), 3, "{log}");
        assert_eq!(log.matches("tick の集計: 取れた 0 件").count(), 2, "{log}");
        assert_eq!(
            log.lines().filter(|l| l.starts_with("書き出し: ")).count(),
            2,
            "{log}"
        );
        assert_eq!(
            log.matches("集計: tick の集計と書き出しの行は、前の節から変わらないときは書きません")
                .count(),
            1,
            "{log}"
        );
    }

    #[test]
    fn a_tick_summary_that_only_grew_its_overflow_counts_as_unchanged() {
        let base = Collected::default();
        let a = summarize(
            &Collected {
                overflow: 5,
                ..base.clone()
            },
            None,
        );
        let b = summarize(
            &Collected {
                overflow: 90_000,
                ..base.clone()
            },
            None,
        );
        assert!(same_but_overflow(&a, &b));
        let c = summarize(
            &Collected {
                lost: 1,
                ..base.clone()
            },
            None,
        );
        assert!(
            !same_but_overflow(&a, &c),
            "読み落としが増えたのに同じと見た"
        );
    }

    fn clock_hook() -> FakeHook {
        let mut f = FakeHook::new(0);
        f.now = 5_000;
        f.counter_fn = |now| ((now - 5_000) / 1000 * 60) as u32;
        f
    }

    #[test]
    fn a_scriptless_run_writes_the_outside_net_line_only_when_it_has_one() {
        for (has, want) in [(true, 1), (false, 0)] {
            let mut h = clock_hook();
            let mut r = FakeRecord::new(sixty_fps(180), 6);
            if has {
                r.net = Some(|_| NetSnapshot::default());
            }
            let mut out = Vec::new();
            run(&mut h, &mut r, 0, &mut out, 3);
            let log = String::from_utf8(out).unwrap();
            assert_eq!(
                log.lines()
                    .filter(|l| l.starts_with("ネットワークの外: "))
                    .count(),
                want,
                "{log}"
            );
        }
    }

    const JOIN_LINE: &str = "観戦者のルーム（合成）: 入った 1・返しを出した 1・つながった 1";

    fn run_watch(watch: Option<fn(u32) -> WatchLog>, seconds: u32) -> (String, FakeRecord) {
        let mut h = clock_hook();
        let mut r = FakeRecord::new(Vec::new(), 0);
        r.watch = watch;
        let mut out = Vec::new();
        run(&mut h, &mut r, 0, &mut out, seconds);
        (String::from_utf8(out).unwrap(), r)
    }

    #[test]
    fn a_closed_watch_is_written_once_at_the_next_round_with_its_room_counts() {
        let (log, r) = run_watch(
            Some(|n| WatchLog {
                ended: if n == 5 {
                    vec![(1, format!("{JOIN_LINE}\n受信 合成"))]
                } else {
                    Vec::new()
                },
                live: None,
            }),
            130,
        );
        let head = "==== 1 回目の観戦の終わり（観戦者として。5 秒の時点。計測は続ける） ====";
        assert_eq!(log.matches("回目の観戦の終わり").count(), 1, "{log}");
        let at = log.find(head).expect(&log);
        assert!(log.find("計測 5/130:").unwrap() < at, "{log}");
        assert!(at < log.find("計測 6/130:").unwrap(), "{log}");
        assert!(log[at..].starts_with(&format!("{head}\n{JOIN_LINE}\n受信 合成\n")));
        assert!(!log.contains("観戦の途中経過"), "{log}");
        assert_eq!(r.watch_calls, 129, "最後の秒は取り出さない");
    }

    #[test]
    fn a_watching_run_gets_a_progress_section_every_summary_interval_and_a_run_without_one_gets_none()
     {
        let (log, _) = run_watch(
            Some(|_| WatchLog {
                ended: Vec::new(),
                live: Some(JOIN_LINE.to_string()),
            }),
            130,
        );
        let heads: Vec<_> = log
            .lines()
            .filter(|l| l.starts_with("---- 観戦の途中経過"))
            .collect();
        assert_eq!(
            heads,
            [
                "---- 観戦の途中経過（60 秒の時点までの合計） ----",
                "---- 観戦の途中経過（120 秒の時点までの合計） ----",
            ],
            "{log}"
        );
        assert_eq!(log.matches(JOIN_LINE).count(), 2, "{log}");
        assert!(!log.contains("観戦の終わり"), "{log}");
        let (log, r) = run_watch(None, 130);
        assert!(!log.contains("観戦の"), "{log}");
        assert!(!log.contains(JOIN_LINE), "{log}");
        assert_eq!(r.watch_calls, 129, "入れ物が無くても見回りは材料を問う");
    }

    #[test]
    fn a_closed_section_and_a_progress_section_can_share_a_second() {
        let (log, _) = run_watch(
            Some(|n| WatchLog {
                ended: if n == 60 {
                    vec![(2, "合成の節".to_string())]
                } else {
                    Vec::new()
                },
                live: Some(JOIN_LINE.to_string()),
            }),
            70,
        );
        let a = log
            .find("==== 2 回目の観戦の終わり（観戦者として。60 秒")
            .expect(&log);
        let b = log.find("---- 観戦の途中経過（60 秒").expect(&log);
        assert!(a < b, "{log}");
    }

    // 配布バージョンは観測の4つを開かないので中身の`_ticks.csv`を読む検査は開発用だけ。
    // 配布バージョンで開かないことは`the_dist_build_does_not_open_the_four_observe_files`が検査する。
    #[cfg(not(feature = "dist"))]
    #[test]
    fn a_hundred_thirty_seconds_of_sixty_fps() {
        let mut h = clock_hook();
        let mut r = FakeRecord::new(sixty_fps(7800), 6);
        let mut out = Vec::new();
        let (c, t) = run(&mut h, &mut r, 0, &mut out, 130);
        let log = String::from_utf8(out).unwrap();
        assert_eq!(
            c,
            ObserveSummary {
                samples: 130,
                total: 7800,
                min_step: 60,
                max_step: 60
            }
        );
        assert_eq!(h.sleeps, vec![POLL_MS; 1300]);
        assert_eq!(
            r.polls.get(),
            1301,
            "100 ms ごとの読み 1300 回と、最後の 1 回"
        );
        assert_eq!(r.pairs_read, 5);
        assert_eq!((t.records, t.lost), (7800, 0));
        assert!(t.exit_met());
        assert_eq!(log.lines().filter(|l| l.starts_with("計測 ")).count(), 130);
        assert!(
            log.contains("計測 1/130: 経過 1000 ms / 回数 60 / 増分 60"),
            "{log}"
        );
        assert!(log.contains("計測 130/130: 経過 130000 ms / 回数 7800 / 増分 60"));
        let heads: Vec<&str> = log.lines().filter(|l| l.starts_with("==== 集計")).collect();
        assert_eq!(
            heads,
            vec![
                "==== 集計（途中 60 秒。始めからここまで） ====",
                "==== 集計（途中 120 秒。始めからここまで） ====",
                "==== 集計（終わり。始めからここまで） ====",
            ]
        );
        assert!(log.contains("tick の集計: 取れた 3600 件"), "{log}");
        assert!(log.contains("tick の集計: 取れた 7200 件"), "{log}");
        assert!(log.contains("tick の集計: 取れた 7800 件"), "{log}");
        assert!(log.contains("TSC の周波数: 始めの 1 秒の QPC との対から 3000.000 MHz"));
        assert!(log.contains("ずれ +0.0 ppm"), "{log}");
        assert!(
            log.contains("コピーの表（入口が使っているもの。読み返し）: 6 行、合計 548 バイト")
        );
        assert!(log.contains(
            "書き出し: synthetic_ticks.csv に 7800 行 / synthetic_changes.csv に 92 行 / synthetic_snap.bin に 7800 件（1024 バイトずつ）"
        ), "{log}");
        assert!(r.menu_started && r.menu_stopped);
        assert!(
            log.contains("メニューとライフ（終わり）: 読み 0 回"),
            "{log}"
        );
        assert!(log.contains(
            "計測の集計: 130 回、合計の増分 7800、1 回（約 1000 ms）あたりの増分 最小 60 / 最大 60"
        ));
        let csv = r.output(TICKS_SUFFIX);
        let first_line = csv.lines().next().unwrap();
        assert_eq!(first_line, format!("{CSV_HEADER},{}", copies::csv_header()));
        assert_eq!(csv.lines().count(), 7801);
        assert!(csv.contains(&format!("7799,{:.3},", 7799.0 * FRAME_TSC as f64 * 1e6 / F)));
        let snap = r.outputs[SNAP_SUFFIX].0.borrow().len();
        assert_eq!(snap, copies::SNAP_HEADER_BYTES + 7800 * 1024);
        assert_eq!(r.output(CHANGES_SUFFIX).lines().count(), 1 + 92);
    }

    #[cfg(not(feature = "dist"))]
    #[test]
    fn rows_are_appended_every_second() {
        let mut h = clock_hook();
        let mut r = FakeRecord::new(sixty_fps(180), 6);
        let mut out = Vec::new();
        run(&mut h, &mut r, 0, &mut out, 3);
        let flushed = r.outputs[TICKS_SUFFIX].1.borrow().clone();
        assert_eq!(flushed, vec![61, 121, 181, 181]);
        let snap_flushed = r.outputs[SNAP_SUFFIX].1.borrow().len();
        assert_eq!(snap_flushed, 4, "_snap.bin も秒ごとに流す");
    }

    #[cfg(not(feature = "dist"))]
    #[test]
    fn zero_rows_leave_copy_columns_empty_and_say_so() {
        let mut h = clock_hook();
        let snaps: Vec<Snap> = (0..3).map(|i| snap_with(i, 100 + i, |_| 0x11)).collect();
        let mut r = FakeRecord::with_snaps(snaps, 3);
        r.rows = Vec::new();
        let mut out = Vec::new();
        run(&mut h, &mut r, 0, &mut out, 1);
        let log = String::from_utf8(out).unwrap();
        assert!(log.contains("★★ コピーの表: 入口は 0 行"), "{log}");
        let csv = r.output(TICKS_SUFFIX);
        let row = csv.lines().nth(2).unwrap();
        let n_copy = copies::csv_header().split(',').count();
        assert!(row.ends_with(&format!("0{}", ",".repeat(n_copy))), "{row}");
        assert_eq!(r.output(CHANGES_SUFFIX).lines().count(), 1, "見出しだけ");
        let mut h = clock_hook();
        let snaps: Vec<Snap> = (0..3).map(|i| snap_with(i, 100 + i, |_| 0x11)).collect();
        let mut r = FakeRecord::with_snaps(snaps, 3);
        run(&mut h, &mut r, 0, &mut Vec::new(), 1);
        let row = r.output(TICKS_SUFFIX).lines().nth(1).unwrap().to_string();
        assert!(row.contains(",0x1111,"), "{row}");
    }

    #[test]
    fn drain_counts_overwritten_and_retries_not_yet() {
        let mut r = FakeRecord::new(sixty_fps(20), 10);
        r.overwritten.insert(4);
        r.not_yet_once.borrow_mut().insert(7);
        let mut next = 0;
        let mut c = Collected::default();
        let mut batch = Vec::new();
        drain(&r, &mut next, &mut c, &mut batch);
        assert_eq!(next, 7);
        assert_eq!(c.lost, 1);
        assert_eq!(
            c.records.iter().map(|x| x.seq).collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 5, 6]
        );
        assert_eq!(
            batch.iter().map(|s| s.rec.seq).collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 5, 6]
        );
        drain(&r, &mut next, &mut c, &mut batch);
        assert_eq!(next, 20);
        assert_eq!(c.lost, 1);
        assert_eq!(c.records.len(), 19);
        assert_eq!(batch.len(), 19);
        assert!(
            c.records.windows(2).all(|w| w[0].seq < w[1].seq),
            "番号の順が崩れた"
        );
        assert_eq!(r.reads.borrow().iter().filter(|&&s| s == 7).count(), 2);
    }

    #[test]
    fn drain_skips_what_the_ring_no_longer_holds() {
        let n = RING_LEN + 904;
        let r = FakeRecord::new(sixty_fps(n), n);
        let mut next = 0;
        let mut c = Collected::default();
        let mut batch = Vec::new();
        drain(&r, &mut next, &mut c, &mut batch);
        assert_eq!(c.lost, 904);
        assert_eq!(c.records.len(), RING_LEN as usize);
        assert_eq!(c.records[0].seq, 904);
        assert_eq!(r.reads.borrow()[0], 904);
        assert_eq!(next, n);
    }

    #[test]
    fn drain_across_seq_wraparound() {
        let mut rs = sixty_fps(10);
        for (i, x) in rs.iter_mut().enumerate() {
            x.seq = (u32::MAX - 4).wrapping_add(i as u32);
        }
        let r = FakeRecord::new(rs, 10);
        let mut next = u32::MAX - 4;
        let mut c = Collected::default();
        drain(&r, &mut next, &mut c, &mut Vec::new());
        assert_eq!((c.records.len(), c.lost, next), (10, 0, 5));
    }

    #[cfg(not(feature = "dist"))]
    #[test]
    fn missing_pieces_are_reported_not_invented() {
        let mut h = clock_hook();
        let mut r = FakeRecord::new(sixty_fps(10), 1);
        r.pair_fn = |_| (5, 100);
        r.inv = None;
        r.divisor = None;
        r.open_fail.insert(TICKS_SUFFIX.to_string());
        r.menu_fail = true;
        let mut out = Vec::new();
        let (_, t) = run(&mut h, &mut r, 0, &mut out, 3);
        let log = String::from_utf8(out).unwrap();
        assert_eq!(t.interval, None);
        assert!(
            log.contains("TSC の周波数: 始めの 1 秒では求まりません"),
            "{log}"
        );
        assert!(
            log.contains("_ticks.csv は 開けない（合成の失敗）（それまでに 0 行）"),
            "{log}"
        );
        assert!(log.contains("synthetic_changes.csv に 92 行"), "{log}");
        assert!(log.contains("[0x004B30C4] は読み取り不能"), "{log}");
        assert!(
            log.contains("分からない（CPUID に 0x80000007 の葉が無い）"),
            "{log}"
        );
        assert!(
            log.contains("メニューとライフ: 読み取りのスレッドの作成不能（合成の失敗）"),
            "{log}"
        );
        assert!(log.contains("メニューとライフ（終わり）: 読み取りのスレッドがありません"));
        assert!(log.contains("計測の集計: 3 回"), "{log}");
    }

    #[test]
    fn overlay_stop_line_is_asked_every_second_and_written_to_the_brief_log() {
        let mut h = clock_hook();
        let mut r = FakeRecord::new(sixty_fps(6), 6);
        r.overlay_stop = Some((3, "文字の描画: 描画を止めた（合成）".to_string()));
        let mut out = Vec::new();
        run(&mut h, &mut r, 0, &mut out, 5);
        let log = String::from_utf8(out).unwrap();
        assert_eq!(r.overlay_stop_calls, 5, "1 秒ごとに問う");
        assert_eq!(
            log.matches("文字の描画: 描画を止めた（合成）（3 秒の時点）。")
                .count(),
            1,
            "{log}"
        );
    }

    #[test]
    fn counter_wraparound_gives_small_steps() {
        let mut h = FakeHook::new(0);
        h.now = 0;
        h.counter_fn = |now| (u32::MAX - 10).wrapping_add((now / 1000) as u32 * 60);
        let mut r = FakeRecord::new(Vec::new(), 0);
        let mut out = Vec::new();
        let (s, _) = run(&mut h, &mut r, 0, &mut out, 60);
        assert_eq!((s.total, s.min_step, s.max_step), (3600, 60, 60));
    }
}
