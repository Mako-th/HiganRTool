//! リプレイの入力列（`replay_decode`）と、ネット対戦で使った入力の記録（DLLの`_net_frames.csv`）が同じかを比べる。
//! リプレイの入力列をCSVにする処理もここ。ファイルの読み書きはツール`replay_inputs`がする。
//!
//! 行の対応は「リプレイのフレーム = csvのframe + `offset`」。
//! リプレイの記録はネット対戦のframe 0の1 tick前から始まるので`offset`は1になる（`replay_inputs`の既定）。
//! 合わないときは`scan_offsets`で近い`offset`ごとの一致数を調べ、手がかりにする。
//!
//! 一時停止の間はcsvにだけ行が増える。`compare`はその区間を見つけて飛ばす。
//! csvは先頭の4列だけを読む。全部の列は`peer_sim`の`parse_dll_csv`が読む。

use std::fmt::Write as _;

use crate::replay_decode::{ReplayInputs, StageInputs};

/// `_net_frames.csv`のヘッダ。DLLの書き手（`net_watch::NET_FRAMES_HEADER`）と`peer_sim::compare`もこの定数を使う。
pub const NET_FRAMES_HEADER: &str = "seg,frame,p1,p2,delay,margin_us,wait_us,head_wait_us";
/// `head_wait_us`の列がない古いヘッダ（7列）。過去のログも読めるように残す。
pub const NET_FRAMES_HEADER_V1: &str = "seg,frame,p1,p2,delay,margin_us,wait_us";
/// 観戦者の入力ワードのCSVのヘッダ（dllの観戦者と`peer_sim --watch`が書き、`peer_sim --compare-spectate`が読む）。
pub const WATCH_FRAMES_CSV_HEADER: &str = "seg,frame,p1,p2";
/// リプレイの入力列のCSVのヘッダ。入力ワードは`_net_frames.csv`と同じ16進4桁で書く。
pub const INPUTS_HEADER: &str = "slot,frame,p1,p2,p3";

/// `_net_frames.csv`の1行（先頭の4列）。`p1`・`p2`は1P・2Pの入力ワード。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetRow {
    /// マッチの番号。
    pub seg: u16,
    pub frame: u32,
    pub p1: u16,
    pub p2: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CsvError {
    Empty,
    BadHeader(String),
    /// `line`行目（1始まり。ヘッダが1行目）。
    BadRow {
        line: usize,
        what: &'static str,
    },
}

/// `_net_frames.csv`のヘッダから列の数を決める。新旧どちらのヘッダでもなければ`None`。
pub fn net_frames_columns(header: &str) -> Option<usize> {
    match header.trim() {
        NET_FRAMES_HEADER => Some(8),
        NET_FRAMES_HEADER_V1 => Some(7),
        _ => None,
    }
}

/// `_net_frames.csv`を読む。知らないヘッダは断る。列の並びが違うcsvを読み違えないため。
pub fn parse_net_frames(text: &str) -> Result<Vec<NetRow>, CsvError> {
    let mut lines = text.lines().enumerate();
    let cols = match lines.next() {
        None => return Err(CsvError::Empty),
        Some((_, h)) => {
            net_frames_columns(h).ok_or_else(|| CsvError::BadHeader(h.trim().to_string()))?
        }
    };
    let mut out = Vec::new();
    for (i, l) in lines {
        let line = i + 1;
        if l.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = l.split(',').collect();
        if f.len() != cols {
            return Err(CsvError::BadRow {
                line,
                what: if cols == 8 {
                    "列の数が 8 でない"
                } else {
                    "列の数が 7 でない"
                },
            });
        }
        let bad = |what| CsvError::BadRow { line, what };
        out.push(NetRow {
            seg: f[0].trim().parse().map_err(|_| bad("seg"))?,
            frame: f[1].trim().parse().map_err(|_| bad("frame"))?,
            p1: u16::from_str_radix(f[2].trim(), 16).map_err(|_| bad("1P"))?,
            p2: u16::from_str_radix(f[3].trim(), 16).map_err(|_| bad("2P"))?,
        });
    }
    Ok(out)
}

pub fn segs(rows: &[NetRow]) -> Vec<u16> {
    let mut v: Vec<u16> = rows.iter().map(|r| r.seg).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// リプレイの全枠をCSVにする（ヘッダ ＋ 枠ごとにフレーム順）。ワードは16進4桁。
pub fn inputs_csv(r: &ReplayInputs) -> String {
    let mut s = String::from(INPUTS_HEADER);
    s.push('\n');
    for st in &r.stages {
        for (f, ((a, b), c)) in st
            .p1_inputs
            .iter()
            .zip(&st.p2_inputs)
            .zip(&st.p3_inputs)
            .enumerate()
        {
            let _ = writeln!(s, "{},{},{:04X},{:04X},{:04X}", st.slot, f, a, b, c);
        }
    }
    s
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Diff {
    /// csvの行の順（0始まり）。
    pub row: usize,
    pub csv: NetRow,
    /// リプレイ側のワード（範囲の外なら`None`）。
    pub replay: Option<(u16, u16)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Comparison {
    pub csv_rows: usize,
    pub replay_frames: usize,
    /// 1P・2Pとも同じだった行（一時停止の押下と止まっていた行は含まない）。
    pub matched: usize,
    /// 1Pのワードが違った行（範囲の外を除く）。
    pub p1_diff: usize,
    /// 2Pのワードが違った行（範囲の外を除く）。
    pub p2_diff: usize,
    /// リプレイのフレームの範囲の外に当たった行（offsetが合っていないか、リプレイが短い）。
    pub out_of_range: usize,
    /// 食い違った行の数（`p1_diff`と`p2_diff`は両方違う行を2回数えるので、行としてはこちら）。
    pub mismatched: usize,
    /// 一時停止のキーを押した行。csvのワードにだけ0x0008のビットがある。食い違いに数えない。
    /// 止まっていた間の行（`paused_rows`）に入った分は数えない。
    pub pause_press: usize,
    pub pauses: usize,
    /// 止まっていた間のcsvの行。リプレイに対応するフレームがないので比べない。
    pub paused_rows: usize,
    /// リプレイが終わった後のcsvの行。比べない。食い違いにも数えない。
    pub after_end: usize,
    pub first_diff: Option<Diff>,
}

impl Comparison {
    /// 全部一致したかどうか。0行なら何も比べていないのでfalse。
    pub fn all_match(&self) -> bool {
        self.csv_rows > 0 && self.mismatched == 0
    }
}

/// 一時停止のキーのビット。csvでは1P・2Pのどちらのワードにも出る。リプレイのワードには残らない（実測）。
/// 止まっている間のフレームもリプレイに入らない（ゲームの一時停止のフラグは`0x004A7ECC`の下位1バイト）。
const PAUSE_BIT: u16 = 0x0008;
/// 再開した行を決めるときにリプレイと続けて合うことを調べる行数。短いと入力が0の続く所で偽の一致が出る。
const RESUME_WINDOW: usize = 120;
/// そのうち違ってよい行数。先頭の`RESUME_MIN_WINDOW`行は1行も違ってはいけない。
const RESUME_TOLERANCE: usize = 5;
/// 調べられる行がこれより少なければ再開を検証できないので一時停止とみなさない。
const RESUME_MIN_WINDOW: usize = 30;
/// リプレイが終わった後のcsvの行を食い違いに数えない上限（600行 = 10秒）。
/// リプレイはマッチの終わりで切れるが、csvにはその後の数秒の入力も入る。
/// 上限を超えたら`offset`の誤りかリプレイの欠けを疑い、食い違いに数える。
const MAX_TAIL_ROWS: usize = 600;
/// 1回の一時停止とみなす長さの上限（行）。1時間分。
const MAX_PAUSE_ROWS: usize = 216_000;

fn replay_word(st: &StageInputs, frame: u32, offset: i64) -> Option<(u16, u16)> {
    let idx = i64::from(frame).checked_add(offset)?;
    let idx = usize::try_from(idx).ok()?;
    Some((*st.p1_inputs.get(idx)?, *st.p2_inputs.get(idx)?))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowClass {
    Match,
    PausePress,
    Paused,
    /// リプレイが終わった後の行（`MAX_TAIL_ROWS`まで）。
    AfterEnd,
    OutOfRange,
    Diff {
        p1_bad: bool,
        p2_bad: bool,
    },
}

fn classify(r: &NetRow, w: Option<(u16, u16)>, mask: u16) -> RowClass {
    let Some((a, b)) = w else {
        return RowClass::OutOfRange;
    };
    let p1_bad = (a & mask) != (r.p1 & mask);
    let p2_bad = (b & mask) != (r.p2 & mask);
    if !p1_bad && !p2_bad {
        return RowClass::Match;
    }
    // 押下とみなすのは違う側が「csvにだけ0x0008がある」形のときだけ。ほかのビットも違えば食い違い。
    let is_press = |bad: bool, c: u16, rp: u16| {
        !bad || (((c ^ rp) & mask) == (PAUSE_BIT & mask) && (c & PAUSE_BIT & mask) != 0)
    };
    if is_press(p1_bad, r.p1, a) && is_press(p2_bad, r.p2, b) {
        RowClass::PausePress
    } else {
        RowClass::Diff { p1_bad, p2_bad }
    }
}

/// 一時停止の後に再開した行を探す。戻り値は(止まった行, 再開した行, 再開した後の`base`)。
/// - `base`: リプレイの位置 − csvのframe（`offset`からこれまでに止まった行の数を引いた値）
/// - `press_start`: 押下の最初の行
/// - `mismatch_row`: 押下の後で最初に食い違った行
///
/// 止まった行`p`と再開した行`a`の組み合わせを小さい方から試す。
/// `p`に当たるリプレイの位置から先が`a`から先のcsvと`RESUME_WINDOW`行合えば採用する。
/// 入力が0の行が続くと止まった行は1つに決まらない。そのときは小さい方になる。
/// 行のframeが連続していることが前提。
fn find_resume(
    rows: &[NetRow],
    st: &StageInputs,
    base: i64,
    mask: u16,
    press_start: usize,
    mismatch_row: usize,
) -> Option<(usize, usize, i64)> {
    let n = rows.len();
    let rep_n = st.p1_inputs.len().min(st.p2_inputs.len());
    for p in press_start..=mismatch_row {
        let r = i64::from(rows[p].frame) + base;
        let Ok(ru) = usize::try_from(r) else { continue };
        let a_hi = p.saturating_add(MAX_PAUSE_ROWS).min(n);
        for a in (mismatch_row + 1)..a_hi {
            // 比べる行数はcsvの残りとリプレイの残りの短い方まで。再開の後すぐにマッチが終わることがあるため。
            let win = RESUME_WINDOW.min(n - a).min(rep_n.saturating_sub(ru));
            if win < RESUME_MIN_WINDOW {
                break;
            }
            // 先頭の`RESUME_MIN_WINDOW`行は1行も違ってはいけない。残りは`RESUME_TOLERANCE`行まで違ってよい。
            // 残りでも許さないと再開の後に本当の食い違いが1行あるだけで一時停止が見つからず、その先が全部食い違いになる。
            let bad = |q: usize| {
                (st.p1_inputs[ru + q] & mask) != (rows[a + q].p1 & mask)
                    || (st.p2_inputs[ru + q] & mask) != (rows[a + q].p2 & mask)
            };
            let ok = (0..RESUME_MIN_WINDOW).all(|q| !bad(q))
                && (RESUME_MIN_WINDOW..win).filter(|&q| bad(q)).count() <= RESUME_TOLERANCE;
            if ok {
                return Some((p, a, r - i64::from(rows[a].frame)));
            }
        }
    }
    None
}

fn tally(
    rows: &[NetRow],
    st: &StageInputs,
    class: &[RowClass],
    replays: &[Option<(u16, u16)>],
) -> Comparison {
    let mut c = Comparison {
        csv_rows: rows.len(),
        replay_frames: st.frames(),
        matched: 0,
        p1_diff: 0,
        p2_diff: 0,
        out_of_range: 0,
        mismatched: 0,
        pause_press: 0,
        pauses: 0,
        paused_rows: 0,
        after_end: 0,
        first_diff: None,
    };
    for (i, k) in class.iter().enumerate() {
        if matches!(k, RowClass::OutOfRange | RowClass::Diff { .. }) && c.first_diff.is_none() {
            c.first_diff = Some(Diff {
                row: i,
                csv: rows[i],
                replay: replays[i],
            });
        }
        match *k {
            RowClass::Match => c.matched += 1,
            RowClass::PausePress => c.pause_press += 1,
            RowClass::Paused => c.paused_rows += 1,
            RowClass::AfterEnd => c.after_end += 1,
            RowClass::OutOfRange => {
                c.out_of_range += 1;
                c.mismatched += 1;
            }
            RowClass::Diff { p1_bad, p2_bad } => {
                c.p1_diff += usize::from(p1_bad);
                c.p2_diff += usize::from(p2_bad);
                c.mismatched += 1;
            }
        }
    }
    c
}

/// `compare`の本体。`pause_aware`は一時停止を考えるかどうか。falseなら押下の行も食い違いに数える（`scan_offsets`用）。
fn compare_inner(
    rows: &[NetRow],
    st: &StageInputs,
    offset: i64,
    mask: u16,
    pause_aware: bool,
) -> Comparison {
    let mut class: Vec<RowClass> = Vec::with_capacity(rows.len());
    let mut pauses = 0usize;
    // リプレイの位置 = csv の frame + base（止まっていた分だけbaseが減る）。
    let mut base = offset;
    let mut press_start: Option<usize> = None;
    // 行ごとのリプレイのワード（止まっていた行はNone）。
    let mut replays: Vec<Option<(u16, u16)>> = Vec::with_capacity(rows.len());
    let mut i = 0usize;
    while i < rows.len() {
        let r = &rows[i];
        let w = replay_word(st, r.frame, base);
        let mut k = classify(r, w, mask);
        if !pause_aware && k == RowClass::PausePress {
            k = RowClass::Diff {
                p1_bad: (w.map_or(0, |x| x.0) & mask) != (r.p1 & mask),
                p2_bad: (w.map_or(0, |x| x.1) & mask) != (r.p2 & mask),
            };
        }
        if k == RowClass::PausePress && press_start.is_none() {
            press_start = Some(i);
        }
        if let (RowClass::Diff { .. }, Some(ps)) = (k, press_start) {
            // 押下の後の最初の食い違い。止まっていたなら再開した行まで飛ばす。見つからなければ次の押下まで探さない。
            press_start = None;
            if let Some((p, a, new_base)) = find_resume(rows, st, base, mask, ps, i) {
                for c in class.iter_mut().skip(p) {
                    *c = RowClass::Paused;
                }
                class.resize(a, RowClass::Paused);
                replays.resize(a, None);
                pauses += 1;
                base = new_base;
                i = a;
                continue;
            }
        }
        class.push(k);
        replays.push(w);
        i += 1;
    }
    if pause_aware {
        let tail = class
            .iter()
            .rev()
            .take_while(|k| **k == RowClass::OutOfRange)
            .count();
        if (1..=MAX_TAIL_ROWS).contains(&tail) {
            let from = class.len() - tail;
            class[from..].fill(RowClass::AfterEnd);
        }
    }
    let mut c = tally(rows, st, &class, &replays);
    c.pauses = pauses;
    c
}

/// 1つのマッチの行`rows`をリプレイの1つの枠と比べる。比べるのは`mask`のビットだけ。
/// 一時停止の区間は飛ばす。押下の行と止まっていた間の行は食い違いに数えない。
pub fn compare(rows: &[NetRow], st: &StageInputs, offset: i64, mask: u16) -> Comparison {
    compare_inner(rows, st, offset, mask, true)
}

/// `-range`〜`range`の`offset`ごとに一致した行数を数え、多い順に返す。同じ数なら0に近い`offset`が先。
/// 一時停止は考えない。`offset`ごとに再開した行を探すと重いため。
pub fn scan_offsets(rows: &[NetRow], st: &StageInputs, mask: u16, range: i64) -> Vec<(i64, usize)> {
    let mut v: Vec<(i64, usize)> = (-range..=range)
        .map(|o| (o, compare_inner(rows, st, o, mask, false).matched))
        .collect();
    v.sort_by_key(|&(o, m)| (std::cmp::Reverse(m), o.abs(), o));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay_build::{BuildSpec, build_replay};
    use crate::replay_decode::decode_inputs;

    fn stage(p1: Vec<u16>, p2: Vec<u16>) -> StageInputs {
        let f = build_replay(&BuildSpec::match_replay(0x41, p1, p2));
        decode_inputs(&f).unwrap().stages.remove(0)
    }

    fn rows(seg: u16, words: &[(u16, u16)]) -> Vec<NetRow> {
        words
            .iter()
            .enumerate()
            .map(|(i, &(a, b))| NetRow {
                seg,
                frame: i as u32,
                p1: a,
                p2: b,
            })
            .collect()
    }

    #[test]
    fn parse_net_frames_reads_the_dll_columns_and_refuses_other_shapes() {
        let text =
            "seg,frame,p1,p2,delay,margin_us,wait_us\n0,0,0001,00FF,3,,0\n1,7,8001,0010,3,120,5\n";
        let r = parse_net_frames(text).unwrap();
        assert_eq!(
            r,
            vec![
                NetRow {
                    seg: 0,
                    frame: 0,
                    p1: 0x0001,
                    p2: 0x00FF
                },
                NetRow {
                    seg: 1,
                    frame: 7,
                    p1: 0x8001,
                    p2: 0x0010
                },
            ]
        );
        assert_eq!(segs(&r), vec![0, 1]);
        assert_eq!(parse_net_frames(""), Err(CsvError::Empty));
        assert!(matches!(
            parse_net_frames("seg,frame,p1,p2\n0,0,0,0\n"),
            Err(CsvError::BadHeader(_))
        ));
        assert!(matches!(
            parse_net_frames("seg,frame,p1,p2,delay,margin_us,wait_us\n0,0,0001,00FF\n"),
            Err(CsvError::BadRow {
                line: 2,
                what: "列の数が 7 でない"
            })
        ));
        assert!(matches!(
            parse_net_frames("seg,frame,p1,p2,delay,margin_us,wait_us\n0,0,00G1,0,0,,0\n"),
            Err(CsvError::BadRow {
                line: 2,
                what: "1P"
            })
        ));
        assert_eq!(
            parse_net_frames("seg,frame,p1,p2,delay,margin_us,wait_us\n").unwrap(),
            vec![]
        );
        let new =
            format!("{NET_FRAMES_HEADER}\n0,0,0001,00FF,3,,0,0\n1,7,8001,0010,3,120,5,8100\n");
        assert_eq!(parse_net_frames(&new).unwrap(), r);
        assert!(matches!(
            parse_net_frames(&format!("{NET_FRAMES_HEADER}\n0,0,0001,00FF,3,,0\n")),
            Err(CsvError::BadRow {
                line: 2,
                what: "列の数が 8 でない"
            })
        ));
        assert!(matches!(
            parse_net_frames(&format!("{NET_FRAMES_HEADER_V1}\n0,0,0001,00FF,3,,0,0\n")),
            Err(CsvError::BadRow {
                line: 2,
                what: "列の数が 7 でない"
            })
        ));
    }

    #[test]
    fn compare_counts_each_side_and_finds_the_first_difference() {
        let st = stage(vec![1, 2, 3, 4, 5, 6], vec![0, 0, 8, 0, 0x10, 0]);
        let same = rows(0, &[(1, 0), (2, 0), (3, 8), (4, 0), (5, 0x10), (6, 0)]);
        let c = compare(&same, &st, 0, 0xFFFF);
        assert!(c.all_match());
        assert_eq!((c.csv_rows, c.replay_frames, c.matched), (6, 6, 6));
        assert_eq!(c.first_diff, None);

        let mut r = same.clone();
        r[1].p2 = 0x40;
        r[4].p2 = 0;
        let c = compare(&r, &st, 0, 0xFFFF);
        assert!(!c.all_match());
        assert_eq!(
            (c.matched, c.p1_diff, c.p2_diff, c.out_of_range),
            (4, 0, 2, 0)
        );
        assert_eq!(c.first_diff.unwrap().row, 1);
        assert_eq!(c.first_diff.unwrap().replay, Some((2, 0)));
        assert_eq!(compare(&r, &st, 0, 0xFFBF).matched, 5);
        assert_eq!(compare(&r, &st, 0, 0xFFAF).matched, 6);
        let mut r = same.clone();
        r[5].p1 = 0;
        let c = compare(&r, &st, 0, 0xFFFF);
        assert_eq!((c.p1_diff, c.p2_diff), (1, 0));
        let mut long = same.clone();
        long.extend(
            rows(0, &[(0, 0), (0, 0)])
                .into_iter()
                .enumerate()
                .map(|(i, mut x)| {
                    x.frame = 6 + i as u32;
                    x
                }),
        );
        let c = compare(&long, &st, 0, 0xFFFF);
        assert_eq!((c.matched, c.after_end, c.out_of_range), (6, 2, 0));
        assert!(c.all_match());
        let c = compare(&same, &st, -1, 0xFFFF);
        assert_eq!((c.out_of_range, c.after_end), (1, 0));
        assert!(!c.all_match());
        assert!(!compare(&[], &st, 0, 0xFFFF).all_match());
    }

    #[test]
    fn offset_shifts_the_replay_frame_and_scan_finds_it() {
        let body: Vec<(u16, u16)> = (0..40u16)
            .map(|i| (i + 1, if i % 3 == 0 { 0x10 } else { 0 }))
            .collect();
        let mut p1 = vec![0u16; 3];
        let mut p2 = vec![0u16; 3];
        for (a, b) in &body {
            p1.push(*a);
            p2.push(*b);
        }
        let st = stage(p1, p2);
        let r = rows(0, &body);
        assert!(compare(&r, &st, 3, 0xFFFF).all_match());
        assert!(!compare(&r, &st, 0, 0xFFFF).all_match());
        assert!(!compare(&r, &st, 2, 0xFFFF).all_match());
        assert_eq!(compare(&r, &st, -1, 0xFFFF).out_of_range, 1);
        let scan = scan_offsets(&r, &st, 0xFFFF, 8);
        assert_eq!(scan[0], (3, 40));
        assert!(scan.iter().skip(1).all(|&(_, m)| m < 40));
        assert_eq!(scan.len(), 17);
    }

    #[test]
    fn inputs_csv_lists_every_frame_with_hex_words() {
        let st = stage(vec![0x0001, 0x8010], vec![0x0000, 0x0004]);
        let r = ReplayInputs {
            difficulty: 1,
            game_mode: 2,
            stages: vec![st],
        };
        assert_eq!(
            inputs_csv(&r),
            "slot,frame,p1,p2,p3\n9,0,0001,0000,0001\n9,1,8010,0004,8014\n"
        );
    }

    /// 合成のマッチのk番目のゲームの入力ワード。0x0008は含めない。
    /// 周期を持たない式にして、ずらすと合う偽の一致を作らない。
    fn game(k: usize) -> (u16, u16) {
        let k = k as u32;
        let a = (k.wrapping_mul(2_654_435_761) >> 11) as u16 & 0x03F7;
        let b = (k.wrapping_mul(40_503).wrapping_add(k * k) >> 2) as u16 & 0x03F7;
        (a, b)
    }

    #[derive(Clone, Copy)]
    enum Ev {
        Game(usize),
        /// 一時停止のキーをnフレーム押す。ゲームは進むがcsvのワードに0x0008が付く（リプレイは押下を記録しない）。
        /// `true`なら1P。
        Press(usize, bool),
        /// 止まっている間のn行（csvだけに入る。途中に0x0008の行も混ぜる）。
        Pause(usize),
    }

    /// `(csv の行, リプレイの入力列)`。リプレイの先頭に`lead`フレームの余分を付ける。
    fn synth(plan: &[Ev], lead: usize) -> (Vec<NetRow>, Vec<(u16, u16)>) {
        let mut rows = Vec::new();
        let mut rep: Vec<(u16, u16)> = (0..lead).map(|_| (0, 0)).collect();
        let mut game_frames = 0usize;
        let push = |rows: &mut Vec<NetRow>, a: u16, b: u16| {
            let frame = rows.len() as u32;
            rows.push(NetRow {
                seg: 0,
                frame,
                p1: a,
                p2: b,
            });
        };
        for ev in plan {
            match *ev {
                Ev::Game(n) | Ev::Press(n, _) => {
                    for _ in 0..n {
                        let (a, b) = game(game_frames);
                        game_frames += 1;
                        rep.push((a, b));
                        let (ca, cb) = match *ev {
                            Ev::Press(_, true) => (a | PAUSE_BIT, b),
                            Ev::Press(_, false) => (a, b | PAUSE_BIT),
                            _ => (a, b),
                        };
                        push(&mut rows, ca, cb);
                    }
                }
                Ev::Pause(n) => {
                    for j in 0..n {
                        let a = if j % 9 < 3 { 0x0080 } else { 0 };
                        let b = if j == 20 {
                            PAUSE_BIT
                        } else if j % 11 < 2 {
                            0x0040
                        } else {
                            0
                        };
                        push(&mut rows, a, b);
                    }
                }
            }
        }
        (rows, rep)
    }

    fn stage_of(rep: &[(u16, u16)]) -> StageInputs {
        stage(
            rep.iter().map(|w| w.0).collect(),
            rep.iter().map(|w| w.1).collect(),
        )
    }

    fn two_pauses() -> Vec<Ev> {
        vec![
            Ev::Game(100),
            Ev::Press(6, false),
            Ev::Game(5),
            Ev::Pause(40),
            Ev::Game(190),
            Ev::Press(8, true),
            Ev::Game(3),
            Ev::Pause(70),
            Ev::Game(100),
        ]
    }

    #[test]
    fn two_pauses_are_skipped_and_every_row_is_explained() {
        for lead in [0usize, 1] {
            let (rows, rep) = synth(&two_pauses(), lead);
            let st = stage_of(&rep);
            let c = compare(&rows, &st, lead as i64, 0xFFFF);
            assert_eq!(c.csv_rows, 100 + 6 + 5 + 40 + 190 + 8 + 3 + 70 + 100);
            assert_eq!(c.pauses, 2, "lead {lead}");
            assert_eq!(c.paused_rows, 40 + 70);
            assert_eq!(c.pause_press, 6 + 8);
            assert_eq!(
                (c.mismatched, c.p1_diff, c.p2_diff, c.out_of_range),
                (0, 0, 0, 0)
            );
            assert_eq!(c.matched, 412 - 14);
            assert_eq!(c.after_end, 0);
            assert_eq!(
                c.matched + c.pause_press + c.paused_rows + c.after_end,
                c.csv_rows
            );
            assert_eq!(c.first_diff, None);
            assert!(c.all_match());
        }
    }

    #[test]
    fn pause_aware_compare_still_counts_ordinary_mismatches() {
        let (rows, rep) = synth(&two_pauses(), 0);
        let st = stage_of(&rep);
        let mut r = rows.clone();
        r[30].p1 ^= 0x0100;
        let c = compare(&r, &st, 0, 0xFFFF);
        assert_eq!((c.mismatched, c.p1_diff, c.p2_diff, c.pauses), (1, 1, 0, 2));
        assert_eq!(c.first_diff.unwrap().row, 30);
        assert!(!c.all_match());
        let mut r = rows.clone();
        r[200].p2 ^= 0x0001;
        let c = compare(&r, &st, 0, 0xFFFF);
        assert_eq!((c.mismatched, c.p2_diff, c.pauses), (1, 1, 2));
        assert_eq!(c.first_diff.unwrap().row, 200);
        let mut r = rows.clone();
        let last = r.len() - 10;
        r[last].p1 ^= 0x0002;
        let c = compare(&r, &st, 0, 0xFFFF);
        assert_eq!((c.mismatched, c.pauses), (1, 2));
        assert_eq!(c.first_diff.unwrap().row, last);
        let mut r = rows.clone();
        r[102].p2 ^= 0x0100;
        let c = compare(&r, &st, 0, 0xFFFF);
        assert_eq!(c.mismatched, 1);
        assert_eq!(c.pause_press, 6 - 1 + 8);
        let mut rep2 = rep.clone();
        rep2[30].1 |= PAUSE_BIT;
        let c = compare(&rows, &stage_of(&rep2), 0, 0xFFFF);
        assert!(!c.all_match());
    }

    #[test]
    fn pause_press_without_a_stop_and_stray_rows_are_not_hidden() {
        let plan = [Ev::Game(100), Ev::Press(6, false), Ev::Game(100)];
        let (rows, rep) = synth(&plan, 0);
        let c = compare(&rows, &stage_of(&rep), 0, 0xFFFF);
        assert_eq!((c.pauses, c.paused_rows, c.pause_press), (0, 0, 6));
        assert!(c.all_match());
        let plan = [
            Ev::Game(100),
            Ev::Press(6, false),
            Ev::Game(5),
            Ev::Pause(1),
            Ev::Game(150),
        ];
        let (rows, rep) = synth(&plan, 0);
        let c = compare(&rows, &stage_of(&rep), 0, 0xFFFF);
        assert_eq!((c.pauses, c.paused_rows), (1, 1));
        let mut bad = rows.clone();
        bad[113].p1 ^= 0x0100;
        let c = compare(&bad, &stage_of(&rep), 0, 0xFFFF);
        assert!(!c.all_match());
        assert!(c.mismatched > 0);
        let plan = [Ev::Game(100), Ev::Pause(40), Ev::Game(150)];
        let (rows, rep) = synth(&plan, 0);
        let c = compare(&rows, &stage_of(&rep), 0, 0xFFFF);
        assert_eq!((c.pauses, c.paused_rows), (0, 0));
        assert!(!c.all_match());
        assert!(c.mismatched > 0);
    }

    #[test]
    fn rows_after_the_replay_end_are_counted_apart_up_to_a_limit() {
        let (mut rows, rep) = synth(&[Ev::Game(50)], 0);
        for i in 0..176u32 {
            rows.push(NetRow {
                seg: 0,
                frame: 50 + i,
                p1: 0x0001,
                p2: 0,
            });
        }
        let st = stage_of(&rep);
        let c = compare(&rows, &st, 0, 0xFFFF);
        assert_eq!((c.matched, c.after_end, c.mismatched), (50, 176, 0));
        assert!(c.all_match());
        for i in 176..700u32 {
            rows.push(NetRow {
                seg: 0,
                frame: 50 + i,
                p1: 0x0001,
                p2: 0,
            });
        }
        let c = compare(&rows, &st, 0, 0xFFFF);
        assert_eq!((c.after_end, c.out_of_range), (0, 700));
        assert!(!c.all_match());
        assert_eq!(c.first_diff.unwrap().row, 50);
    }
}
