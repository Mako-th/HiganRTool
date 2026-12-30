//! 戻り道（`return_flow`）が使うメニューのアドレスと状態の意味が正しいかを実機の記録で検証する。
//! 使うのは、戻り道を動かさずにメニューを操作した実機の記録（`_menu.csv`）。
//!
//! 記録のしかた: DLLの読み取りのスレッドが約1 msごとに一時停止のメニュー（`0x4D66F8`）と終わりのメニュー（`0x4D8C00`）を読み、変わったときだけ1行書く。
//! 開発用のビルドはフレームのカウンタが変わるたびに書く。
//! 行の`seq_after`は読んだ直後までに入力の地点を通った回数。ゲームのtickの通し番号として使う。
//!
//! 検証する項目。名前は`pause.`（一時停止）か`end.`（終わりのメニュー）で始まる:
//! - `readable`: 状態とカウンタが全部の行で読めている
//! - `state_range`: 状態が`STATES`の範囲に入っている
//! - `transitions`: 状態の移り方が逆アセンブルで読んだ表（`PAUSE_MOVES`・`END_MOVES`）にある
//! - `gate`: カウンタが`MENU_READ_FRAMES`に届く前の入力で状態が動いていない
//! - `frames_reset`: カウンタが0に戻る移りと戻らない移りが表のとおり
//! - `frames_vs_ticks`: カウンタがtickより速く進んでいない
//! - `pause.close_delay`: 決定から閉じるまでが`CLOSE_FRAMES` tick（±1）
//! - `coverage`: 求めた移りが全部見えた
//! - `pause.first_moves`: 1回目の一時停止の移りが台本のとおり
//!
//! メニューが1回も出ていない記録は`Status::NotMeasured`（測れていない）にし、合格に数えない。
//! 合否（`Report::not_all_passed`）は`Expect`で求めた項目だけで決める。求めていない項目も結果は出す。
#![forbid(unsafe_code)]

use std::fmt::Write as _;

use crate::return_flow::{MENU_READ_FRAMES, end_menu, pause};

/// `_menu.csv`のヘッダ。DLLもこの定数で書く。
/// `t_us`は読み取りのスレッドが始まってからのµs（QueryPerformanceCounter）。最後の6列が一時停止と終わりのメニューの表示中かどうか・状態・カウンタ。
pub const MENU_CSV_HEADER: &str = "seq_before,seq_after,t_us,menu_ptr,screen_id,substate,cursor,prev_screen,transitioning,anim,p1_ptr,p1_life,p2_ptr,p2_life,replay_ptr,replay_counter,replay_mode,gui_ptr,gui_talk,pause_flag,pause_state,pause_frames,end_flag,end_state,end_frames";

pub use crate::return_flow::CLOSE_FRAMES;
/// tickの数の許容。約1 msごとに読むのでゲームがtickを進めている途中で読むことがある。
const TICK_SLACK: u32 = 1;

/// 一時停止の状態の移り（`0x00434740`）。(前の状態, 次の状態, カウンタが0に戻るかどうか)
/// 移る命令: 0→1 `0x00434878`・1→2 `0x00434911` / `0x00434936`・1→3 `0x0043497F`・2→1 `0x00434A20` / `0x00434A4F`・2→5 `0x00434ABD`・5→4 / 4→5 `0x00434BF2` / `0x00434CF6`・5→2 `0x00434D62`・4→8 `0x00434C4E`。
/// 3→0と8→0は閉じる途中で読んだ行。ゲームは状態を0にしてから表示中のフラグを下ろす。その間（`0x00434AD2`〜`0x00434AD8`）に読むと見える。
const PAUSE_MOVES: [(u32, u32, bool); 11] = [
    (pause::INIT, pause::RESUME, true),
    (pause::RESUME, pause::TITLE, false),
    (pause::RESUME, pause::RESUMING, true),
    (pause::TITLE, pause::RESUME, false),
    (pause::TITLE, pause::NO, true),
    (pause::NO, pause::YES, false),
    (pause::YES, pause::NO, false),
    (pause::NO, pause::TITLE, true),
    (pause::YES, pause::LEAVING, true),
    (pause::RESUMING, pause::INIT, false),
    (pause::LEAVING, pause::INIT, false),
];

/// EscかQで移る状態かどうか。Escは状態3（`0x0043474B push $0x8`）、Qは状態8（`0x004347AD push $0x200`）。
/// どの状態からでも移り、カウンタは0に戻る。カウンタが`MENU_READ_FRAMES`に届いていなくても効く。
fn pause_shortcut(to: u32) -> bool {
    to == pause::RESUMING || to == pause::LEAVING
}

/// 終わりのメニューの状態の移り（`0x004355F0`）。並びは`PAUSE_MOVES`と同じ。カーソルは一番上と一番下がつながっている。
/// 移る命令: 1→3 `0x00435715`・1→2 `0x0043573A`・1→4 `0x0043577F`・2→1 `0x0043585E`・2→3 `0x00435883`・3→2 `0x0043597D`・3→1 `0x004359A2`。
/// 2→5と3→6は決定（`0x00435A00`前後）。
/// 4→0・5→0・6→0は閉じる途中で読んだ行（状態を0にする`0x00435A1E` / `0x00435A3A`からフラグを下ろす`0x00435A4A`までの間）。
const END_MOVES: [(u32, u32, bool); 13] = [
    (end_menu::INIT, end_menu::REMATCH, true),
    (end_menu::REMATCH, end_menu::SAVE, false),
    (end_menu::REMATCH, end_menu::CHARA, false),
    (end_menu::REMATCH, 4, true),
    (end_menu::CHARA, end_menu::REMATCH, false),
    (end_menu::CHARA, end_menu::SAVE, false),
    (end_menu::CHARA, 5, true),
    (end_menu::SAVE, end_menu::CHARA, false),
    (end_menu::SAVE, end_menu::REMATCH, false),
    (end_menu::SAVE, 6, true),
    (4, end_menu::INIT, false),
    (5, end_menu::INIT, false),
    (6, end_menu::INIT, false),
];

/// 一時停止で見えるはずの移り。台本は「再開」と「タイトルへ戻る」の往復、確認の「いいえ」と「はい」の往復、「いいえ」の決定、再開を操作する。
pub const PAUSE_REQUIRED: [(u32, u32); 8] = [
    (pause::INIT, pause::RESUME),
    (pause::RESUME, pause::TITLE),
    (pause::TITLE, pause::RESUME),
    (pause::RESUME, pause::RESUMING),
    (pause::TITLE, pause::NO),
    (pause::NO, pause::YES),
    (pause::YES, pause::NO),
    (pause::NO, pause::TITLE),
];
/// 終わりのメニューで見えるはずの移り。台本はカーソルを下に1周、上に1周させてから再戦を決定する。
pub const END_REQUIRED: [(u32, u32); 8] = [
    (end_menu::INIT, end_menu::REMATCH),
    (end_menu::REMATCH, end_menu::CHARA),
    (end_menu::CHARA, end_menu::SAVE),
    (end_menu::SAVE, end_menu::REMATCH),
    (end_menu::REMATCH, end_menu::SAVE),
    (end_menu::SAVE, end_menu::CHARA),
    (end_menu::CHARA, end_menu::REMATCH),
    (end_menu::REMATCH, 4),
];

/// 1回目の一時停止で見えるはずの移りの列。台本は開いた直後の下・下・上・Escの順に押す。
/// 開いた直後の下はカウンタが`MENU_READ_FRAMES`に届く前なので効かない。効いてしまうと1→2の後が2→1・1→2・2→3になってこの列と合わなくなる。
pub const PAUSE_FIRST_MOVES: [(u32, u32); 4] = [
    (pause::INIT, pause::RESUME),
    (pause::RESUME, pause::TITLE),
    (pause::TITLE, pause::RESUME),
    (pause::RESUME, pause::RESUMING),
];

/// 1行の中の片方のメニューの値。読めなかった値は`None`。`flag`は表示中かどうか（0以外 = 表示中）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Menu {
    flag: Option<u32>,
    state: Option<u32>,
    frames: Option<u32>,
}

/// `_menu.csv`の1行。検証に使う列だけを持つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    pub seq_before: u32,
    pub seq_after: u32,
    pub screen_id: Option<i32>,
    pub substate: Option<i32>,
    pub cursor: Option<i32>,
    pause: Menu,
    end: Menu,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// ヘッダの行がない。
    NoHeader,
    /// 必要な列がヘッダにない（古いバージョンのDLLが書いた`_menu.csv`）。
    MissingColumn(&'static str),
    /// `line`行目（1から）の列`column`が数として読めない。
    BadNumber { line: usize, column: &'static str },
    /// `line`行目の列の数がヘッダと違う。
    Width { line: usize },
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::NoHeader => write!(f, "見出しの行（seq_before,…）が無い"),
            ParseError::MissingColumn(c) => write!(
                f,
                "列 {c} が見出しに無い（新しいバージョンの DLL が書いた _menu.csv ではない）"
            ),
            ParseError::BadNumber { line, column } => {
                write!(f, "{line} 行目の列 {column} が数として読めない")
            }
            ParseError::Width { line } => write!(f, "{line} 行目の欄の数が見出しと違う"),
        }
    }
}

const COLUMNS: [&str; 11] = [
    "seq_before",
    "seq_after",
    "screen_id",
    "substate",
    "cursor",
    "pause_flag",
    "pause_state",
    "pause_frames",
    "end_flag",
    "end_state",
    "end_frames",
];

/// `_menu.csv`を読む。列は位置ではなくヘッダの名前で探す。空の列はDLLが読めなかった値なので`None`にする。
pub fn parse_menu_csv(text: &str) -> Result<Vec<Row>, ParseError> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut lines = text.lines().enumerate();
    let (_, head) = lines
        .by_ref()
        .find(|(_, l)| l.starts_with("seq_before,"))
        .ok_or(ParseError::NoHeader)?;
    let names: Vec<&str> = head.split(',').collect();
    let mut at = [0usize; COLUMNS.len()];
    for (slot, want) in at.iter_mut().zip(COLUMNS) {
        *slot = names
            .iter()
            .position(|n| *n == want)
            .ok_or(ParseError::MissingColumn(want))?;
    }
    let mut rows = Vec::new();
    for (i, l) in lines {
        if l.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = l.split(',').collect();
        if f.len() != names.len() {
            return Err(ParseError::Width { line: i + 1 });
        }
        let bad = |k: usize| ParseError::BadNumber {
            line: i + 1,
            column: COLUMNS[k],
        };
        let num = |k: usize| -> Result<Option<i64>, ParseError> {
            let s = f[at[k]].trim();
            if s.is_empty() {
                return Ok(None);
            }
            s.parse::<i64>().map(Some).map_err(|_| bad(k))
        };
        let seq = |k: usize| -> Result<u32, ParseError> {
            num(k)?.and_then(|v| u32::try_from(v).ok()).ok_or(bad(k))
        };
        // DLLはu32の値をi32として書いている。範囲の外の値も捨てない。範囲は`state_range`が調べる。
        let un = |k: usize| num(k).map(|o| o.map(|v| v as u32));
        let sn = |k: usize| num(k).map(|o| o.map(|v| v as i32));
        rows.push(Row {
            seq_before: seq(0)?,
            seq_after: seq(1)?,
            screen_id: sn(2)?,
            substate: sn(3)?,
            cursor: sn(4)?,
            pause: Menu {
                flag: un(5)?,
                state: un(6)?,
                frames: un(7)?,
            },
            end: Menu {
                flag: un(8)?,
                state: un(9)?,
                frames: un(10)?,
            },
        });
    }
    Ok(rows)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    /// 測れていない（メニューが1回も出ていないなど）。合格に数えない。
    NotMeasured,
    /// 参考の記録。合否には使わない。
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub check: String,
    pub status: Status,
    pub detail: String,
    /// 合否に数えるかどうか。
    pub counts: bool,
}

/// 記録に求めるもの。求めなかったメニューも結果は出すが、合否には数えない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Expect {
    /// 一時停止を検証するかどうか。`PAUSE_REQUIRED`の移りが全部見えることも求める。
    pub pause: bool,
    /// 終わりのメニューを検証するかどうか。`END_REQUIRED`の移りが全部見えることも求める。
    pub end: bool,
    /// 1回目の一時停止の移りの列が`PAUSE_FIRST_MOVES`と一致することを求めるかどうか。`pause`がfalseでも使える。
    pub pause_first: bool,
    /// 最後の行に求める(画面, カーソル)。戻り道が着いたことを調べるなら(6, 4)。
    pub final_screen: Option<(u32, i32)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub findings: Vec<Finding>,
    /// メニューが出ていた区間の数（一時停止, 終わりのメニュー）。
    pub episodes: (usize, usize),
}

impl Report {
    /// 求めた項目に不合格があるかどうか。
    pub fn failed(&self) -> bool {
        self.findings
            .iter()
            .any(|f| f.counts && f.status == Status::Fail)
    }

    /// 求めた項目に不合格か測れていないものがあるかどうか。
    pub fn not_all_passed(&self) -> bool {
        self.findings
            .iter()
            .any(|f| f.counts && matches!(f.status, Status::Fail | Status::NotMeasured))
    }

    pub fn find(&self, check: &str) -> Option<&Finding> {
        self.findings.iter().find(|f| f.check == check)
    }

    pub fn render(&self) -> String {
        let mut s = String::new();
        for f in &self.findings {
            let mark = match f.status {
                Status::Pass => "合格",
                Status::Fail => "不合格",
                Status::NotMeasured => "測れていない",
                Status::Info => "記録",
            };
            let skip = if f.counts {
                ""
            } else {
                "・求めていない"
            };
            let _ = writeln!(s, "[{mark}{skip}] {}: {}", f.check, f.detail);
        }
        s
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Pause,
    End,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Pause => "pause",
            Kind::End => "end",
        }
    }

    fn menu(self, r: &Row) -> Menu {
        match self {
            Kind::Pause => r.pause,
            Kind::End => r.end,
        }
    }

    fn states(self) -> u32 {
        match self {
            Kind::Pause => pause::STATES,
            Kind::End => end_menu::STATES,
        }
    }

    fn moves(self) -> &'static [(u32, u32, bool)] {
        match self {
            Kind::Pause => &PAUSE_MOVES,
            Kind::End => &END_MOVES,
        }
    }

    fn required(self) -> &'static [(u32, u32)] {
        match self {
            Kind::Pause => &PAUSE_REQUIRED,
            Kind::End => &END_REQUIRED,
        }
    }

    /// EscかQで移る状態かどうか（`pause_shortcut`）。終わりのメニューにはない。
    fn shortcut(self, to: u32) -> bool {
        self == Kind::Pause && pause_shortcut(to)
    }
}

/// メニューが出ていた区間。`rows[first..=last]`が表示中の行で、`close`は閉じた最初の行（記録の終わりまで閉じなければ`None`）。
#[derive(Debug, Clone, Copy)]
struct Episode {
    first: usize,
    last: usize,
    close: Option<usize>,
}

/// 表示中のフラグが立っている行のまとまりを順に集める。フラグが読めなかった行は飛ばす。
fn episodes(rows: &[Row], kind: Kind) -> Vec<Episode> {
    let mut out: Vec<Episode> = Vec::new();
    let mut open: Option<usize> = None;
    for (i, r) in rows.iter().enumerate() {
        let Some(flag) = kind.menu(r).flag else {
            continue;
        };
        match (flag != 0, open) {
            (true, None) => open = Some(i),
            (false, Some(first)) => {
                out.push(Episode {
                    first,
                    last: i - 1,
                    close: Some(i),
                });
                open = None;
            }
            _ => {}
        }
    }
    if let Some(first) = open {
        out.push(Episode {
            first,
            last: rows.len() - 1,
            close: None,
        });
    }
    out
}

/// 状態が変わった1回分。
#[derive(Debug, Clone, Copy)]
struct Move {
    from: u32,
    to: u32,
    /// 新しい状態の最初の行。
    row: usize,
    /// 前の状態の最後の行のカウンタ。
    prev_frames: u32,
    new_frames: u32,
}

/// 区間の中で状態が変わった所を順に集める。読めない行は飛ばす。
/// 最初の行の状態が`INIT`でなければその行は使わない。メニューの処理がまだ走っていないので、前に開いたときの値が残っている。
fn moves_of(rows: &[Row], ep: &Episode, kind: Kind) -> Vec<Move> {
    let mut out = Vec::new();
    let mut prev: Option<(u32, u32)> = None;
    for (n, r) in rows[ep.first..=ep.last].iter().enumerate() {
        let m = kind.menu(r);
        let (Some(state), Some(frames)) = (m.state, m.frames) else {
            continue;
        };
        if n == 0 && state != 0 {
            continue;
        }
        if let Some((ps, pf)) = prev
            && ps != state
        {
            out.push(Move {
                from: ps,
                to: state,
                row: ep.first + n,
                prev_frames: pf,
                new_frames: frames,
            });
        }
        prev = Some((state, frames));
    }
    out
}

/// 結果を1件追加する。`bad`（不合格の理由）が空なら`Pass`で`pass_text`を書き、空でなければ`Fail`で理由を並べる。
fn verdict(out: &mut Vec<Finding>, kind: Kind, suffix: &str, bad: &[String], pass_text: String) {
    let (status, detail) = if bad.is_empty() {
        (Status::Pass, pass_text)
    } else {
        (Status::Fail, bad.join(" / "))
    };
    out.push(Finding {
        check: format!("{}.{suffix}", kind.name()),
        status,
        detail,
        counts: true,
    });
}

/// 結果を1件追加する。合否は呼び手が決める。
fn note(out: &mut Vec<Finding>, kind: Kind, suffix: &str, status: Status, detail: String) {
    out.push(Finding {
        check: format!("{}.{suffix}", kind.name()),
        status,
        detail,
        counts: true,
    });
}

/// 項目`readable`と`state_range`。
fn check_readable(rows: &[Row], eps: &[Episode], kind: Kind, out: &mut Vec<Finding>) {
    let (mut unread, mut total) = (0usize, 0usize);
    let mut out_of_range = Vec::new();
    for r in eps.iter().flat_map(|ep| &rows[ep.first..=ep.last]) {
        total += 1;
        let m = kind.menu(r);
        match (m.state, m.frames) {
            (Some(s), Some(_)) => {
                if s >= kind.states() {
                    out_of_range.push(format!("seq {} の状態 {s}", r.seq_after));
                }
            }
            _ => unread += 1,
        }
    }
    let unreadable = if unread == 0 {
        Vec::new()
    } else {
        vec![format!(
            "状態か数えが読めなかった行 {unread}（{total} 行のうち）"
        )]
    };
    verdict(
        out,
        kind,
        "readable",
        &unreadable,
        format!("区間の中の {total} 行が全部読めた"),
    );
    verdict(
        out,
        kind,
        "state_range",
        &out_of_range,
        format!(
            "全部の行の状態が 0〜{}（STATES = {}）",
            kind.states() - 1,
            kind.states()
        ),
    );
}

/// 項目`transitions`・`gate`・`frames_reset`。戻り値: 見えた移りの列（`coverage`に使う）
fn check_moves(
    rows: &[Row],
    eps: &[Episode],
    kind: Kind,
    out: &mut Vec<Finding>,
) -> Vec<(u32, u32)> {
    let (mut bad_moves, mut bad_gate, mut bad_reset) = (Vec::new(), Vec::new(), Vec::new());
    let mut seen = Vec::new();
    let (mut shortcut_early, mut n_moves) = (0usize, 0usize);
    for m in eps.iter().flat_map(|ep| moves_of(rows, ep, kind)) {
        n_moves += 1;
        let seq = rows[m.row].seq_after;
        seen.push((m.from, m.to));
        let shortcut = kind.shortcut(m.to);
        let reset = match kind.moves().iter().find(|t| t.0 == m.from && t.1 == m.to) {
            Some(t) => t.2,
            None if shortcut => true,
            None => {
                bad_moves.push(format!("seq {seq}: {}→{}", m.from, m.to));
                continue;
            }
        };
        // カウンタが足りないうちに入力で動いたら不合格。0→1は入力なしで動くので除く。EscとQはカウンタに関係なく効くので数だけ残す。
        if m.from != 0 && m.prev_frames < MENU_READ_FRAMES {
            if shortcut {
                shortcut_early += 1;
            } else {
                bad_gate.push(format!(
                    "seq {seq}: {}→{}（前の数え {}）",
                    m.from, m.to, m.prev_frames
                ));
            }
        }
        // 0に戻る移りでは次の行のカウンタは0か1（0にした同じ呼び出しの終わりに1足される）。戻らない移りでは前の値から減らない。
        let ok = if reset {
            m.new_frames <= 1 + TICK_SLACK
        } else {
            m.new_frames >= m.prev_frames
        };
        if !ok {
            bad_reset.push(format!(
                "seq {seq}: {}→{}（数え {}→{}、{}はず）",
                m.from,
                m.to,
                m.prev_frames,
                m.new_frames,
                if reset {
                    "リセットする"
                } else {
                    "続く"
                }
            ));
        }
    }
    verdict(
        out,
        kind,
        "transitions",
        &bad_moves,
        format!("状態の移り {n_moves} 回がすべて表の中"),
    );
    verdict(
        out,
        kind,
        "gate",
        &bad_gate,
        format!(
            "入力で動いた移りの前の数えが全部 {MENU_READ_FRAMES} 以上（近道で足りなかった移り {shortcut_early} 回は数えない）"
        ),
    );
    verdict(
        out,
        kind,
        "frames_reset",
        &bad_reset,
        "数えのリセットの有無が表のとおり".to_string(),
    );
    seen
}

/// 項目`frames_vs_ticks`。カウンタは1 tickに1回しか増えない。
fn check_ticks(rows: &[Row], eps: &[Episode], kind: Kind, out: &mut Vec<Finding>) {
    let mut too_fast = Vec::new();
    for ep in eps {
        let mut prev: Option<(u32, u32, u32)> = None;
        for r in &rows[ep.first..=ep.last] {
            let m = kind.menu(r);
            let (Some(s), Some(f)) = (m.state, m.frames) else {
                continue;
            };
            if let Some((ps, pf, pseq)) = prev
                && ps == s
                && f > pf
            {
                let (df, dseq) = (f - pf, r.seq_after.saturating_sub(pseq));
                if df > dseq + TICK_SLACK {
                    too_fast.push(format!(
                        "seq {}: 数え +{df} が tick +{dseq} より速い",
                        r.seq_after
                    ));
                }
            }
            prev = Some((s, f, r.seq_after));
        }
    }
    verdict(
        out,
        kind,
        "frames_vs_ticks",
        &too_fast,
        "数えの進みが tick の進み以下".to_string(),
    );
}

/// 項目`pause.close_delay`。状態3（再開）か8（タイトルへ）に入ってから`CLOSE_FRAMES` tick（±`TICK_SLACK`）でフラグが下りることと、下りた行の状態が0なことを調べる。
fn check_close(rows: &[Row], eps: &[Episode], out: &mut Vec<Finding>) {
    let (mut bad, mut seen) = (Vec::new(), 0usize);
    for ep in eps {
        let Some(close) = ep.close else { continue };
        let entered = rows[ep.first..=ep.last].iter().find(
            |r| matches!(r.pause.state, Some(s) if s == pause::RESUMING || s == pause::LEAVING),
        );
        let Some(r) = entered else {
            bad.push(format!(
                "seq {}: 旗が下りたのに、状態 {} も {} も通っていない",
                rows[close].seq_after,
                pause::RESUMING,
                pause::LEAVING
            ));
            continue;
        };
        seen += 1;
        let delta = rows[close].seq_after.saturating_sub(r.seq_after);
        let lo = CLOSE_FRAMES.saturating_sub(TICK_SLACK);
        if !(lo..=CLOSE_FRAMES + TICK_SLACK).contains(&delta) {
            bad.push(format!(
                "seq {}: 状態 {} に入ってから旗が下りるまで {delta} tick（{CLOSE_FRAMES} のはず）",
                r.seq_after,
                r.pause.state.unwrap_or(0)
            ));
        }
        if rows[close].pause.state != Some(pause::INIT) {
            bad.push(format!(
                "seq {}: 旗が下りた行の状態が 0 でない（{:?}）",
                rows[close].seq_after, rows[close].pause.state
            ));
        }
    }
    if bad.is_empty() && seen == 0 {
        note(
            out,
            Kind::Pause,
            "close_delay",
            Status::NotMeasured,
            "旗が下りた区間が 1 つも無い（閉じるところまで読めていない）".to_string(),
        );
    } else {
        verdict(
            out,
            Kind::Pause,
            "close_delay",
            &bad,
            format!(
                "閉じた {seen} 回とも、確定から旗が下りるまで {CLOSE_FRAMES}±{TICK_SLACK} tick で状態は 0"
            ),
        );
    }
}

/// 片方のメニューを検証する。戻り値: 区間の数。`want`がfalseなら結果を合否に数えない印を付ける。
fn judge_kind(rows: &[Row], kind: Kind, want: bool, out: &mut Vec<Finding>) -> usize {
    let from = out.len();
    let n = judge_episodes(rows, kind, want, out);
    if !want {
        for f in &mut out[from..] {
            f.counts = false;
        }
    }
    n
}

fn judge_episodes(rows: &[Row], kind: Kind, want: bool, out: &mut Vec<Finding>) -> usize {
    let eps = episodes(rows, kind);
    note(
        out,
        kind,
        "episodes",
        Status::Info,
        format!("{}の旗が立った区間 {} 個", kind.name(), eps.len()),
    );
    if eps.is_empty() {
        if want {
            note(
                out,
                kind,
                "coverage",
                Status::NotMeasured,
                "旗が立った区間が 1 つも無い（台本が開かなかった、か読めていない）".to_string(),
            );
        }
        return 0;
    }
    check_readable(rows, &eps, kind, out);
    let seen = check_moves(rows, &eps, kind, out);
    check_ticks(rows, &eps, kind, out);
    if kind == Kind::Pause {
        check_close(rows, &eps, out);
    }
    if want {
        let missing: Vec<String> = kind
            .required()
            .iter()
            .filter(|t| !seen.contains(t))
            .map(|(a, b)| format!("{a}→{b}"))
            .collect();
        if missing.is_empty() {
            note(
                out,
                kind,
                "coverage",
                Status::Pass,
                format!("求めた移り {} 種類が全部見えた", kind.required().len()),
            );
        } else {
            note(
                out,
                kind,
                "coverage",
                Status::Fail,
                format!("見えなかった移り: {}", missing.join(" / ")),
            );
        }
    }
    eps.len()
}

/// 項目`pause.first_moves`。最後の3→0は閉じる途中で読んだ行なので比べる前に外す。
fn check_first_moves(rows: &[Row], out: &mut Vec<Finding>) {
    let show = |v: &[(u32, u32)]| {
        v.iter()
            .map(|(a, b)| format!("{a}→{b}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let eps = episodes(rows, Kind::Pause);
    let Some(ep) = eps.first() else {
        note(
            out,
            Kind::Pause,
            "first_moves",
            Status::NotMeasured,
            "旗が立った区間が 1 つも無い（1 回目の一時停止を読めていない）".to_string(),
        );
        return;
    };
    let mut seq: Vec<(u32, u32)> = moves_of(rows, ep, Kind::Pause)
        .iter()
        .map(|m| (m.from, m.to))
        .collect();
    if seq.last() == Some(&(pause::RESUMING, pause::INIT)) {
        seq.pop();
    }
    let (status, detail) = if seq == PAUSE_FIRST_MOVES {
        (
            Status::Pass,
            format!(
                "1 回目の区間の移りが {}（開いた直後の下は効かなかった）",
                show(&seq)
            ),
        )
    } else {
        (
            Status::Fail,
            format!(
                "1 回目の区間の移りが {}（求めた: {}。開いた直後の下が効いた、か台本の押しが届いていない）",
                show(&seq),
                show(&PAUSE_FIRST_MOVES)
            ),
        )
    };
    note(out, Kind::Pause, "first_moves", status, detail);
}

/// 記録を検証する。合否に数えるのは`want`で求めたものだけ。
pub fn judge(rows: &[Row], want: &Expect) -> Report {
    let mut findings = Vec::new();
    let p = judge_kind(rows, Kind::Pause, want.pause, &mut findings);
    let e = judge_kind(rows, Kind::End, want.end, &mut findings);
    if want.pause_first {
        check_first_moves(rows, &mut findings);
    }
    if let Some((screen, cursor)) = want.final_screen {
        let (status, detail) = match rows.last() {
            None => (Status::NotMeasured, "行が 1 つも無い".to_string()),
            Some(r) => {
                let ok = r.screen_id == i32::try_from(screen).ok()
                    && r.cursor == Some(cursor)
                    && r.substate == Some(1);
                (
                    if ok { Status::Pass } else { Status::Fail },
                    format!(
                        "最後の行（seq {}）の画面 {:?}・カーソル {:?}・サブ状態 {:?}（求めた: 画面 {screen}・カーソル {cursor}・サブ状態 1）",
                        r.seq_after, r.screen_id, r.cursor, r.substate
                    ),
                )
            }
        };
        findings.push(Finding {
            check: "final_screen".to_string(),
            status,
            detail,
            counts: true,
        });
    }
    Report {
        findings,
        episodes: (p, e),
    }
}

#[cfg(test)]
mod tests;
