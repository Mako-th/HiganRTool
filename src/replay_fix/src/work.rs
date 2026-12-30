//! リプレイを読み、直したコピーをファイルに書く。元のファイルには書かない。

use std::io::Write;
use std::path::{Path, PathBuf};

use higanr_core::replay::MAX_REPLAY_FILE;
use higanr_core::replay_rewrite::{FixError, PlanError, fixed_copy, plan};

use crate::model::{Analysis, Pair, output_path};

fn read(path: &Path) -> Result<Vec<u8>, String> {
    let len = std::fs::metadata(path)
        .map_err(|e| format!("開けない: {e}"))?
        .len();
    if len > MAX_REPLAY_FILE {
        return Err(format!("大きすぎる（{len} バイト）"));
    }
    std::fs::read(path).map_err(|e| format!("読めない: {e}"))
}

pub fn analyze(path: &Path) -> Analysis {
    match read(path) {
        Ok(bytes) => Analysis::from_plan(plan(&bytes)),
        Err(e) => Analysis::Unreadable(e),
    }
}

/// 1本を直した結果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MakeResult {
    /// 作った。中身は出力先のパス。
    Made(PathBuf),
    /// 直す値が元の値と同じ。
    Unchanged,
    /// 直す必要がない（`Analysis::Recorded`と同じ条件）。
    Recorded,
    NoMark,
    /// ゲームのメニューから保存したリプレイ。
    MenuMark,
    /// ヘッダの1Pか2Pの値が0でも1でもない。
    OddValue(u8, u8),
    /// 出力先に同じ名前のファイルがある。上書きしない。
    Exists(PathBuf),
    Failed(String),
}

enum WriteError {
    Exists,
    Other(String),
}

/// 新しいファイルとして書く。同じ名前のファイルがあれば書かない。`create_new`で開くので直前にほかのプログラムが作ったファイルも上書きしない。
/// 途中で失敗したら書きかけのファイルを消す。残すと、やり直したときに同じ名前のファイルがあると断ってしまう。
fn write_new(dst: &Path, bytes: &[u8]) -> Result<(), WriteError> {
    write_new_with(dst, |f| f.write_all(bytes))
}

/// `write_new`の本体。`fill`が中身を書く。検査で途中の失敗を作れるように分けた。
fn write_new_with(
    dst: &Path,
    fill: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<(), WriteError> {
    if let Some(d) = dst.parent() {
        std::fs::create_dir_all(d)
            .map_err(|e| WriteError::Other(format!("{} を作れない: {e}", d.display())))?;
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => WriteError::Exists,
            _ => WriteError::Other(format!("{} を開けない: {e}", dst.display())),
        })?;
    let Err(e) = fill(&mut f) else {
        return Ok(());
    };
    // 開いたままだとWindowsでは消せない。
    drop(f);
    let left = match std::fs::remove_file(dst) {
        Ok(()) => String::new(),
        Err(r) => format!("。書きかけのファイルも消せない: {r}"),
    };
    Err(WriteError::Other(format!(
        "{} に書けない: {e}{left}",
        dst.display()
    )))
}

/// `src`のヘッダと印のチャージ型を`pair`にしたコピーを`output_path`に書く。
pub fn make(src: &Path, pair: Pair) -> MakeResult {
    let bytes = match read(src) {
        Ok(b) => b,
        Err(e) => return MakeResult::Failed(e),
    };
    let fixed = match fixed_copy(&bytes, pair.0.value(), pair.1.value()) {
        Ok(f) => f,
        Err(FixError::Plan(PlanError::NoMark)) => return MakeResult::NoMark,
        Err(FixError::Plan(PlanError::MenuMark)) => return MakeResult::MenuMark,
        Err(FixError::Plan(PlanError::Recorded(_) | PlanError::Newer(_))) => {
            return MakeResult::Recorded;
        }
        Err(FixError::Plan(PlanError::Decode(e))) => return MakeResult::Failed(format!("{e:?}")),
        Err(FixError::OddValue(p1, p2)) => return MakeResult::OddValue(p1, p2),
        Err(FixError::Unchanged) => return MakeResult::Unchanged,
        Err(e @ FixError::Mark(_)) => return MakeResult::Failed(format!("{e:?}")),
    };
    let Some(dst) = output_path(src, pair) else {
        return MakeResult::Failed("ファイル名が無い".to_string());
    };
    match write_new(&dst, &fixed) {
        Ok(()) => MakeResult::Made(dst),
        Err(WriteError::Exists) => MakeResult::Exists(dst),
        Err(WriteError::Other(e)) => MakeResult::Failed(e),
    }
}

/// 直した結果の集計。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub made: Vec<PathBuf>,
    pub unchanged: usize,
    /// 直す必要がなかったもの（`MakeResult::Recorded`）。(対象の並びの中の位置, パス)。位置は続いた名前を画面で範囲にまとめるのに使う。
    pub recorded: Vec<(usize, PathBuf)>,
    pub exists: usize,
    pub no_mark: usize,
    /// ゲームのメニューから保存したもの。直す対象ではないので`has_problem`には数えない。
    pub menu_mark: usize,
    pub odd_value: usize,
    pub failed: Vec<(PathBuf, String)>,
}

impl Report {
    /// `src`の結果を集計に足す。`index`は対象の並びの中の位置。
    pub fn add(&mut self, index: usize, src: &Path, result: MakeResult) {
        match result {
            MakeResult::Made(dst) => self.made.push(dst),
            MakeResult::Unchanged => self.unchanged += 1,
            MakeResult::Recorded => self.recorded.push((index, src.to_path_buf())),
            MakeResult::Exists(_) => self.exists += 1,
            MakeResult::NoMark => self.no_mark += 1,
            MakeResult::MenuMark => self.menu_mark += 1,
            MakeResult::OddValue(..) => self.odd_value += 1,
            MakeResult::Failed(e) => self.failed.push((src.to_path_buf(), e)),
        }
    }

    /// 対象の本数。
    pub fn total(&self) -> usize {
        self.made.len() + self.skipped()
    }

    /// 作ったコピーが入っているフォルダ（`<型>-<型>`）。作った順に並べ、重複は除く。
    pub fn output_dirs(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = Vec::new();
        for d in self.made.iter().filter_map(|p| p.parent()) {
            if !v.iter().any(|x| x == d) {
                v.push(d.to_path_buf());
            }
        }
        v
    }

    /// 作らなかった本数。
    pub fn skipped(&self) -> usize {
        self.unchanged
            + self.recorded.len()
            + self.exists
            + self.no_mark
            + self.menu_mark
            + self.odd_value
            + self.failed.len()
    }

    /// 直したいのに作れなかったものがあるかどうか。変えるものがない・直し済み・メニューから保存したものは数えない。
    pub fn has_problem(&self) -> bool {
        self.exists + self.no_mark + self.odd_value + self.failed.len() > 0
    }
}

pub fn make_all(paths: &[PathBuf], pair: Pair) -> Report {
    let mut r = Report::default();
    for (i, p) in paths.iter().enumerate() {
        r.add(i, p, make(p, pair));
    }
    r
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::Kind;
    use higanr_core::replay::{
        Mark, MarkRead, MarkRole, MatchResult, MenuMark, Side, Timestamp, chunk_to_append,
        chunk_to_append_menu, read_mark,
    };
    use higanr_core::replay_build::{BuildSpec, build_replay};
    use higanr_core::replay_decode::decode_image;
    use higanr_core::replay_detail::MatchDetail;
    use higanr_core::replay_rewrite::{charge, with_charge};

    pub(crate) fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rfix_work_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 合成のリプレイ（実在の名前・実物のリプレイは使わない）。ヘッダは (`h1`, `h2`)。印の名前はAlice（自分）とBob（相手）。
    pub(crate) fn replay(
        h1: u8,
        h2: u8,
        side: Side,
        detail: Option<MatchDetail>,
        marked: bool,
    ) -> Vec<u8> {
        let base = build_replay(&BuildSpec::match_replay(
            0x60,
            (0..300u16).map(|i| i % 7).collect(),
            (0..300u16).map(|i| (i / 3) % 5).collect(),
        ));
        let mut f = with_charge(&base, h1, h2).unwrap();
        if marked {
            let mark = Mark {
                peer: "Bob".to_string(),
                self_name: "Alice".to_string(),
                side,
                lat: 4,
                ping_ms: 50,
                result: MatchResult::Win,
                at: Timestamp {
                    year: 2026,
                    month: 10,
                    day: 14,
                    hour: 1,
                    minute: 2,
                    second: 3,
                },
                role: MarkRole::Play,
                detail,
            };
            let chunk = chunk_to_append(&f, &mark).unwrap();
            f.extend_from_slice(&chunk);
        }
        f
    }

    #[test]
    fn a_failed_write_leaves_no_file_but_never_removes_an_existing_one() {
        let d = temp_dir("half");
        let dst = d.join("a.rpy");
        let fail = |f: &mut std::fs::File| {
            f.write_all(b"half")?;
            Err(std::io::Error::other("空きがない"))
        };
        let Err(WriteError::Other(why)) = write_new_with(&dst, fail) else {
            panic!("失敗を返さない");
        };
        assert!(why.contains("空きがない"), "{why}");
        assert!(!dst.exists(), "書きかけのファイルが残った");
        assert!(write_new(&dst, b"whole").is_ok(), "やり直せない");
        assert!(matches!(
            write_new_with(&dst, fail),
            Err(WriteError::Exists)
        ));
        assert_eq!(std::fs::read(&dst).unwrap(), b"whole");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn header_of(path: &Path) -> (u8, u8) {
        charge(&decode_image(&std::fs::read(path).unwrap()).unwrap()).unwrap()
    }

    fn mark_charge(path: &Path) -> Option<[u8; 2]> {
        let MarkRead::Found(m) = read_mark(&std::fs::read(path).unwrap()).unwrap() else {
            panic!("印が読めない");
        };
        m.detail.and_then(|d| d.charge)
    }

    #[test]
    fn making_writes_a_marked_copy_into_the_pair_folder_and_leaves_the_source_alone() {
        let d = temp_dir("make");
        let rep = d.join("Alice vs Bob");
        std::fs::create_dir_all(&rep).unwrap();
        let src = rep.join("th9_ud0008.rpy");
        let bytes = replay(0, 0, Side::P2, None, true);
        std::fs::write(&src, &bytes).unwrap();
        let got = make(&src, (Kind::Charge, Kind::Slow));
        let dst = d
            .join("fix_replay")
            .join("Alice vs Bob")
            .join("charge-slow")
            .join("th9_ud0008.rpy");
        assert_eq!(got, MakeResult::Made(dst.clone()));
        assert_eq!(header_of(&dst), (1, 0), "見出しの 1P / 2P が逆");
        assert_eq!(
            mark_charge(&dst),
            Some([1, 0]),
            "印に charge が入っていない"
        );
        assert_eq!(
            std::fs::read(&src).unwrap(),
            bytes,
            "元のファイルが変わった"
        );
        // 同じものをもう一度作ると上書きせずに知らせる。
        let written = std::fs::read(&dst).unwrap();
        assert_eq!(
            make(&src, (Kind::Charge, Kind::Slow)),
            MakeResult::Exists(dst.clone())
        );
        assert_eq!(std::fs::read(&dst).unwrap(), written);
        // 直したコピーは「直し済み」なので、もう一度直せない。
        assert_eq!(
            analyze(&dst),
            Analysis::Recorded,
            "直した写しが直し済みの印を持たない"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn nothing_is_written_when_the_values_are_the_same_or_the_replay_cannot_be_fixed() {
        let d = temp_dir("refuse");
        let rep = d.join("rep");
        std::fs::create_dir_all(&rep).unwrap();
        let write = |name: &str, b: Vec<u8>| {
            let p = rep.join(name);
            std::fs::write(&p, b).unwrap();
            p
        };
        let same = write("same.rpy", replay(0, 1, Side::P1, None, true));
        let done = write(
            "done.rpy",
            replay(
                0,
                1,
                Side::P1,
                Some(MatchDetail {
                    charge: Some([0, 1]),
                    ..Default::default()
                }),
                true,
            ),
        );
        let plain = write("plain.rpy", replay(0, 1, Side::P1, None, false));
        let odd = write("odd.rpy", replay(7, 1, Side::P1, None, true));
        let not_replay = write("not_replay.rpy", b"not a replay".to_vec());
        let mut menu_bytes = replay(0, 1, Side::P1, None, false);
        let chunk = chunk_to_append_menu(
            &menu_bytes,
            &MenuMark {
                ver: "1.1.1".into(),
                build: 1,
            },
        )
        .unwrap();
        menu_bytes.extend_from_slice(&chunk);
        let menu = write("menu.rpy", menu_bytes);
        let mut damaged_bytes = replay(0, 1, Side::P1, None, true);
        damaged_bytes[0x40] ^= 0xFF;
        let damaged = write("damaged.rpy", damaged_bytes);
        let pair = (Kind::Slow, Kind::Slow);
        assert_eq!(
            make(&same, (Kind::Slow, Kind::Charge)),
            MakeResult::Unchanged
        );
        assert_eq!(make(&done, pair), MakeResult::Recorded);
        assert_eq!(make(&plain, pair), MakeResult::NoMark);
        assert_eq!(make(&odd, pair), MakeResult::OddValue(7, 1));
        assert_eq!(make(&not_replay, pair), MakeResult::NoMark);
        assert_eq!(make(&menu, pair), MakeResult::MenuMark);
        assert_eq!(analyze(&menu), Analysis::MenuMark);
        let mut r = Report::default();
        r.add(0, &menu, make(&menu, pair));
        assert_eq!((r.menu_mark, r.skipped()), (1, 1));
        assert!(!r.has_problem(), "メニューの保存は問題に数えない");
        assert!(matches!(make(&damaged, pair), MakeResult::Failed(_)));
        assert!(matches!(
            make(&rep.join("missing.rpy"), pair),
            MakeResult::Failed(_)
        ));
        let dirs: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .collect();
        assert_eq!(dirs, ["rep"], "断ったのにフォルダができた");
        let inner = std::fs::read_dir(&rep)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().is_dir())
            .count();
        assert_eq!(inner, 0, "断ったのに元のフォルダにフォルダができた");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn analyze_reads_names_side_and_values() {
        let d = temp_dir("analyze");
        let p = d.join("g.rpy");
        std::fs::write(&p, replay(1, 0, Side::P2, None, true)).unwrap();
        let Analysis::Fixable(f) = analyze(&p) else {
            panic!("{:?}", analyze(&p));
        };
        assert_eq!(f.side, Some(Side::P2));
        assert_eq!(f.names, ("Bob".to_string(), "Alice".to_string()));
        assert_eq!(f.current, (Kind::Charge, Kind::Slow));
        assert!(matches!(
            analyze(&d.join("none.rpy")),
            Analysis::Unreadable(_)
        ));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_batch_counts_each_reason_and_stays_in_each_replays_own_folder() {
        let d = temp_dir("batch");
        let top = d.join("top");
        let sub = top.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let a = top.join("a.rpy");
        let b = sub.join("b.rpy");
        let same = top.join("same.rpy");
        let done = top.join("done.rpy");
        std::fs::write(&a, replay(0, 0, Side::P1, None, true)).unwrap();
        std::fs::write(&b, replay(1, 1, Side::P2, None, true)).unwrap();
        std::fs::write(&same, replay(0, 1, Side::P1, None, true)).unwrap();
        let recorded = MatchDetail {
            charge: Some([0, 1]),
            ..Default::default()
        };
        std::fs::write(&done, replay(0, 1, Side::P1, Some(recorded), true)).unwrap();
        let r = make_all(
            &[a.clone(), b.clone(), same, done],
            (Kind::Slow, Kind::Charge),
        );
        let out_a = d.join("fix_replay").join("top").join("slow-charge");
        let out_b = top.join("fix_replay").join("sub").join("slow-charge");
        assert_eq!(r.made, vec![out_a.join("a.rpy"), out_b.join("b.rpy")]);
        assert_eq!(r.output_dirs(), vec![out_a, out_b]);
        assert_eq!((r.unchanged, r.recorded.len()), (1, 1));
        assert_eq!(r.recorded[0].0, 3, "対象の並びでの位置");
        assert_eq!((r.skipped(), r.total()), (2, 4));
        assert!(!r.has_problem());
        // もう一度なら作ったものは「既にある」になる。
        let again = make_all(&[a, b], (Kind::Slow, Kind::Charge));
        assert_eq!((again.made.len(), again.exists), (0, 2));
        assert!(again.has_problem());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
