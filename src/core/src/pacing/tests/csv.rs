//! CSVと集計の検査。

use super::*;

fn sample(frame: u32) -> FrameRow {
    FrameRow {
        frame,
        paced: true,
        deadline: 1_000_000,
        first_head: 990_000,
        head_calls: 4,
        sleeps: 3,
        start: 1_000_025,
        late: false,
        rebased: false,
        skipped: 0,
        inputs: 2,
        sup_frame: 812,
        input: 1_000_400,
        present_begin: 1_030_400,
        present_end: 1_031_000,
        ..Default::default()
    }
}

fn old_part(line: &str) -> String {
    line.split(',').take(19).collect::<Vec<_>>().join(",")
}

#[test]
fn csv_roundtrip_and_microseconds() {
    let r = sample(7);
    let prev = FrameRow {
        frame: 6,
        present_begin: 1_030_400 - 166_667,
        ..sample(6)
    };
    let line = r.csv_line(Some(&prev), 10_000_000);
    assert_eq!(
        line.split(',').count(),
        CSV_HEADER.split(',').count(),
        "先頭の行と列の数"
    );
    assert!(
        old_part(&line).ends_with(",2.5,3000.0,60.0,16666.7"),
        "10 MHz の µs: {line}"
    );
    assert_eq!(FrameRow::parse_csv(&line), Ok(Some(r)));
    assert_eq!(FrameRow::parse_csv(CSV_HEADER), Ok(None));
    let line = r.csv_line(None, 3_579_545);
    assert!(old_part(&line).ends_with(",6.9,8380.9,167.6,"), "{line}");
    let far = FrameRow { frame: 5, ..prev };
    assert!(old_part(&r.csv_line(Some(&far), 10_000_000)).ends_with(",60.0,"));
    assert!(FrameRow::parse_csv("1,2,3").is_err());
    assert!(FrameRow::parse_csv(&line.replacen(",1,", ",2,", 1)).is_err());
}

#[test]
fn summarize_csv_reads_the_preamble_and_every_row() {
    let qpf = 3_579_545;
    let rows: Vec<FrameRow> = (0..4).map(sample).collect();
    let mut text = format!(
        "{}\n{CSV_HEADER}\n",
        csv_preamble(&Preamble::new(qpf, Mode::B))
    );
    let mut prev = None;
    for r in &rows {
        text.push_str(&r.csv_line(prev.as_ref(), qpf));
        text.push('\n');
        prev = Some(*r);
    }
    let (pre, rep) = summarize_csv(&text, DEFAULT_FPS, None).unwrap();
    let s = rep.all;
    assert_eq!(pre.mode, Mode::B);
    assert_eq!((s.qpf, s.rows, s.paced), (qpf, 4, 4));
    assert_eq!(s.target_fps, DEFAULT_FPS);
    assert_eq!(
        summarize_csv(&text, 240, None).unwrap().1.all.target_fps,
        240
    );
    assert_eq!(
        parse_preamble("# qpf=10000000 mode=game"),
        Some(Preamble::new(10_000_000, Mode::Game))
    );
    assert_eq!(parse_preamble("# mode=game"), None);
    assert_eq!(parse_preamble("frame,paced"), None);
    assert!(
        summarize_csv(&text[text.find('\n').unwrap() + 1..], DEFAULT_FPS, None).is_err(),
        "最初の行が無い"
    );
    let bad = text.replacen("\n1,1,", "\n1,x,", 1);
    assert!(
        summarize_csv(&bad, DEFAULT_FPS, None)
            .unwrap_err()
            .starts_with("4 行目"),
        "{bad}"
    );
}

#[test]
fn percentiles_are_nearest_rank() {
    let v: Vec<i64> = (1..=100).collect();
    assert_eq!(percentile(&v, 50), Some(50));
    assert_eq!(percentile(&v, 95), Some(95));
    assert_eq!(percentile(&v, 99), Some(99));
    assert_eq!(percentile(&v, 100), Some(100));
    let w: Vec<i64> = (1..=10).collect();
    assert_eq!(percentile(&w, 50), Some(5));
    assert_eq!(percentile(&w, 95), Some(10));
    assert_eq!(percentile(&[], 50), None);
    let d = Dist::of(vec![3, 1, 2]).unwrap();
    assert_eq!((d.n, d.min, d.p50, d.max), (3, 1, 2, 3));
}

#[test]
fn summary_counts_what_it_measured() {
    let qpf = 10_000_000;
    let mut s = Summarizer::new(qpf, DEFAULT_FPS);
    let p = 166_667u64;
    let mut rows = Vec::new();
    for f in 0..10u32 {
        let mut r = sample(f);
        r.present_begin = 2_000_000 + f as u64 * p;
        r.present_end = r.present_begin + 500;
        r.input = r.present_begin - 30_000;
        rows.push(r);
    }
    rows[3].inputs = 0; // 入力なし
    rows[5].paced = false; // ゲーム自身のペース
    rows[8].present_begin += p; // 1フレーム分遅れたPresent（長い周期1件）
    rows[8].present_end = rows[8].present_begin + 500;
    rows[8].input = rows[8].present_begin - 30_000;
    rows.remove(6); // 番号の飛び（5 → 7）
    for r in &rows {
        s.push(r);
    }
    let sum = s.finish();
    assert_eq!(sum.rows, 9);
    assert_eq!(sum.paced, 8);
    assert_eq!(sum.gaps, 1);
    assert_eq!(sum.no_input, 1);
    let io = sum.input_to_present.unwrap();
    assert_eq!((io.n, io.p50, io.max), (8, 30_000, 30_000));
    assert_eq!(sum.wake_late.unwrap().n, 8);
    let per = sum.period.unwrap();
    assert_eq!(per.n, 7);
    assert_eq!(sum.long_periods, 1);
    assert_eq!(per.max, 2 * p as i64);
    assert_eq!(per.min, 0);
    let fps = sum.fps.unwrap();
    assert!((fps - 60.0).abs() < 0.01, "{fps}");
    let text = sum.lines().join("\n");
    assert!(
        text.contains("フレーム 9 件（うち B で先頭を決めた 8 件）"),
        "{text}"
    );
    assert!(
        text.contains("1.5 周期より長い周期: 1 件（周期 7 件のうち）"),
        "{text}"
    );
    assert!(
        text.contains("入力の地点を通らなかったフレーム: 1 件（9 件のうち）"),
        "{text}"
    );
    assert!(text.contains("QPF 10000000 Hz、ペース 60 fps、"), "{text}");
}

#[test]
fn summary_long_periods_follow_the_fps() {
    let qpf = 10_000_000;
    let fps = 240;
    let p = qpf / fps; // 41,666カウント
    let limit = qpf * 3 / (2 * fps); // 62,500カウント
    let mut s = Summarizer::new(qpf, fps);
    let mut t = 1_000_000u64;
    for (f, step) in [0, p, p, p, 2 * p, limit, limit + 1, p]
        .into_iter()
        .enumerate()
    {
        t += step;
        s.push(&FrameRow {
            frame: f as u32,
            present_begin: t,
            present_end: t + 10,
            ..Default::default()
        });
    }
    let sum = s.finish();
    assert_eq!(sum.target_fps, 240);
    assert_eq!(sum.period.unwrap().n, 7);
    assert_eq!(sum.long_periods, 2);
    let text = sum.lines().join("\n");
    assert!(text.contains("ペース 240 fps"), "{text}");
    assert!(
        text.contains("1.5 周期より長い周期: 2 件（周期 7 件のうち）"),
        "{text}"
    );
    assert_eq!(Summarizer::new(qpf, 0).finish().target_fps, DEFAULT_FPS);
}

fn cpu_set(size: usize, ty: u32, group: u16, lpi: u8, eff: u8) -> Vec<u8> {
    let mut b = vec![0u8; size];
    b[0..4].copy_from_slice(&(size as u32).to_le_bytes());
    b[4..8].copy_from_slice(&ty.to_le_bytes());
    if size >= 32 {
        b[8..12].copy_from_slice(&(0x100u32 + lpi as u32).to_le_bytes()); // Id
        b[12..14].copy_from_slice(&group.to_le_bytes());
        b[14] = lpi;
        b[15] = lpi / 2; // CoreIndex（効率クラスの隣。取り違えを見る）
        b[16] = 7; // LastLevelCacheIndex
        b[17] = 9; // NumaNodeIndex
        b[18] = eff;
    }
    b
}

#[test]
fn cpu_sets_are_read_by_size_and_flattened() {
    let mut bytes = Vec::new();
    bytes.extend(cpu_set(32, 0, 0, 5, 0));
    bytes.extend(cpu_set(40, 1, 0, 99, 3));
    bytes.extend(cpu_set(32, 0, 0, 0, 1));
    bytes.extend(cpu_set(48, 0, 1, 0, 1)); // 大きい件（後ろに知らないフィールド）
    bytes.extend(cpu_set(32, 0, 0, 1, 1));
    let c = parse_cpu_sets(&bytes).unwrap();
    assert_eq!(c.len(), 4);
    assert_eq!(c.class_of(0), Some(1));
    assert_eq!(c.class_of(1), Some(1));
    assert_eq!(c.class_of(5), Some(0));
    assert_eq!(c.class_of(64), Some(1), "群 1 の 0 番");
    assert_eq!(c.class_of(99), None, "知らない種類の件を読んだ");
    assert_eq!(c.class_of(2), None);
    assert_eq!(c.distinct(), vec![0, 1]);
    assert_eq!(flat_cpu(1, 3), 67);
    assert_eq!(
        c.describe(),
        "論理 CPU 4 個: class 0 が 1 個 / class 1 が 3 個"
    );
    assert_eq!(parse_cpu_sets(&[]), Ok(CpuClasses::default()));
    assert!(parse_cpu_sets(&bytes[..bytes.len() - 1]).is_err());
    assert!(parse_cpu_sets(&cpu_set(32, 0, 0, 0, 0)[..6]).is_err());
    let mut small = cpu_set(32, 0, 0, 0, 0);
    small[0..4].copy_from_slice(&4u32.to_le_bytes());
    assert!(parse_cpu_sets(&small).is_err());
}

#[test]
fn core_kind_follows_the_largest_class() {
    let hybrid = [0u8, 1];
    assert_eq!(core_kind(Some(1), Some(1), &hybrid), CoreKind::Perf);
    assert_eq!(core_kind(Some(0), Some(0), &hybrid), CoreKind::Eff);
    assert_eq!(core_kind(Some(1), Some(0), &hybrid), CoreKind::Mixed);
    assert_eq!(core_kind(Some(0), Some(1), &hybrid), CoreKind::Mixed);
    assert_eq!(core_kind(Some(0), None, &hybrid), CoreKind::Unknown);
    assert_eq!(core_kind(Some(1), Some(1), &[]), CoreKind::Unknown);
    assert_eq!(core_kind(Some(0), Some(0), &[0]), CoreKind::Uniform);
    assert_eq!(core_kind(Some(1), Some(0), &[0, 1, 2]), CoreKind::Eff);
    assert_eq!(core_kind(Some(2), Some(2), &[0, 1, 2]), CoreKind::Perf);
}

fn full_row(frame: u32) -> FrameRow {
    FrameRow {
        phase: Some(Phase::BSpin),
        head_cpu: Some(66),
        head_eff: Some(1),
        input_cpu: Some(3),
        input_eff: Some(0),
        present_cpu: Some(12),
        present_eff: Some(1),
        input_cycles: 900_000_000,
        present_cycles: 911_100_000,
        ..sample(frame)
    }
}

#[test]
fn csv_new_columns_roundtrip_and_old_rows_still_read() {
    let r = full_row(7);
    let line = r.csv_line(None, 10_000_000);
    assert_eq!(line.split(',').count(), CSV_HEADER.split(',').count());
    assert_eq!(
        CSV_HEADER.split(',').nth(19),
        Some("phase"),
        "足した列の先頭"
    );
    let old = FrameRow {
        phase: None,
        head_cpu: None,
        head_eff: None,
        input_cpu: None,
        input_eff: None,
        present_cpu: None,
        present_eff: None,
        input_cycles: 0,
        present_cycles: 0,
        ..r
    };
    assert_eq!(old_part(&line), old_part(&old.csv_line(None, 10_000_000)));
    assert!(
        line.ends_with(",b-spin,66,1,3,0,12,1,900000000,911100000,11100000,3700,0,0.0,0,,"),
        "{line}"
    );
    assert_eq!(FrameRow::parse_csv(&line), Ok(Some(r)));
    assert!(
        r.csv_line(None, 3_579_545)
            .ends_with(",11100000,1324,0,0.0,0,,")
    );
    let old_line = old_part(&line);
    assert_eq!(FrameRow::parse_csv(&old_line), Ok(Some(old)));
    let cut: Vec<&str> = line.split(',').take(24).collect();
    assert!(
        FrameRow::parse_csv(&cut.join(","))
            .unwrap_err()
            .contains("列が 24 個")
    );
    assert!(FrameRow::parse_csv(&line.replace(",b-spin,", ",c,")).is_err());
    assert!(FrameRow::parse_csv(&line.replace(",66,1,3,", ",66,256,3,")).is_err());
    let empty = FrameRow {
        phase: Some(Phase::Game),
        input_cycles: 0,
        ..full_row(8)
    };
    let l = empty.csv_line(None, 10_000_000);
    assert!(
        l.ends_with(",game,66,1,3,0,12,1,,911100000,,,0,0.0,0,,"),
        "{l}"
    );
    assert_eq!(FrameRow::parse_csv(&l), Ok(Some(empty)));
}

#[test]
fn csv_glide_columns_roundtrip_and_old_rows_still_read() {
    let hdr: Vec<&str> = CSV_HEADER.split(',').collect();
    assert_eq!(hdr.len(), 35);
    assert_eq!((hdr[30], hdr[31]), ("glide_req_ppm", "glide_moved_us"));
    let mk = |req: i32, moved: i64| FrameRow {
        glide_req_ppm: req,
        glide_moved: moved,
        ..full_row(9)
    };
    for (req, moved, tail) in [
        (10_000, 1_666, ",10000,166.6"),
        (-4_000, -665, ",-4000,-66.5"),
        (0, 0, ",0,0.0"),
        (8_000, 0, ",8000,0.0"),
        (-1, -3, ",-1,-0.3"),
    ] {
        let r = mk(req, moved);
        let line = r.csv_line(None, 10_000_000);
        assert!(line.ends_with(&format!("{tail},0,,")), "{line}");
        assert_eq!(line.split(',').count(), hdr.len(), "見出しと列の数");
        assert_eq!(FrameRow::parse_csv_at(&line, 10_000_000), Ok(Some(r)));
        assert_eq!(FrameRow::parse_csv(&line), Ok(Some(mk(req, 0))), "{line}");
    }
    let r = mk(10_000, 1_666);
    let line = r.csv_line(None, 3_579_545);
    assert!(line.ends_with(",10000,465.4,0,,"), "{line}");
    assert_eq!(FrameRow::parse_csv_at(&line, 3_579_545), Ok(Some(r)));
    let full = mk(10_000, 1_666).csv_line(None, 10_000_000);
    let none = mk(0, 0);
    for n in [19usize, 28, 30] {
        let cut: Vec<&str> = full.split(',').take(n).collect();
        let got = FrameRow::parse_csv_at(&cut.join(","), 10_000_000)
            .unwrap()
            .unwrap();
        assert_eq!((got.glide_req_ppm, got.glide_moved), (0, 0), "{n} 列");
        let want = if n == 19 {
            FrameRow {
                phase: None,
                head_cpu: None,
                head_eff: None,
                input_cpu: None,
                input_eff: None,
                present_cpu: None,
                present_eff: None,
                input_cycles: 0,
                present_cycles: 0,
                ..none
            }
        } else {
            none
        };
        assert_eq!(got, want, "{n} 列");
    }
    let cut: Vec<&str> = full.split(',').take(31).collect();
    assert!(
        FrameRow::parse_csv(&cut.join(","))
            .unwrap_err()
            .contains("列が 31 個")
    );
    assert!(FrameRow::parse_csv(&full.replace(",10000,", ",1e4,")).is_err());
    assert!(FrameRow::parse_csv_at(&full.replace(",166.6", ",166"), 10_000_000).is_err());
    assert!(FrameRow::parse_csv_at(&full.replace(",166.6", ",x.y"), 10_000_000).is_err());
}

#[test]
fn summary_counts_glide_requests_and_moved_amount() {
    let qpf = 10_000_000;
    let plan = [
        (0, 0),
        (500, 83),
        (1_000, 166),
        (-10_000, -1_666),
        (10_000, 0),
    ];
    let rows: Vec<FrameRow> = plan
        .iter()
        .enumerate()
        .map(|(i, &(req, moved))| FrameRow {
            glide_req_ppm: req,
            glide_moved: moved,
            ..sample(i as u32)
        })
        .collect();
    let mut s = Summarizer::new(qpf, DEFAULT_FPS);
    for r in &rows {
        s.push(r);
    }
    let g = s.finish().glide;
    assert_eq!(
        g,
        GlideTally {
            nonzero: 4,
            counted: 3,
            at_cap: 2,
            max_abs_ppm: 10_000,
            unapplied: 1,
            moved_abs: 83 + 166 + 1_666,
            moved_net: 83 + 166 - 1_666,
        }
    );
    let text = s.finish().lines().join("\n");
    assert!(
        text.contains("要求が 0 でなかった枠 4 件（5 件のうち）・|要求| 1000 ppm 以上 3 件・既定の上限 10000 ppm 以上 2 件・|要求| の最大 10000 ppm・動かさなかった要求 1 件・動かした量の絶対値の合計 0.2 ms・正味 -0.1 ms"),
        "{text}"
    );
    let mut z = Summarizer::new(qpf, DEFAULT_FPS);
    z.push(&sample(0));
    assert!(!z.finish().lines().join("\n").contains("格子の寄せ"));
    let mut text = format!(
        "{}\n{CSV_HEADER}\n",
        csv_preamble(&Preamble::new(qpf, Mode::B))
    );
    let mut prev = None;
    for r in &rows {
        text.push_str(&r.csv_line(prev.as_ref(), qpf));
        text.push('\n');
        prev = Some(*r);
    }
    let (_, rep) = summarize_csv(&text, DEFAULT_FPS, None).unwrap();
    assert_eq!(rep.all.glide, g);
}

#[test]
fn preamble_roundtrip_with_classes_and_cycle() {
    let p = Preamble {
        qpf: 10_000_000,
        mode: Mode::Cycle,
        eff_classes: vec![0, 1],
        cycle_secs: Some(30),
    };
    let line = csv_preamble(&p);
    assert_eq!(
        line,
        "# qpf=10000000 mode=cycle eff_classes=0,1 cycle_secs=30"
    );
    assert_eq!(parse_preamble(&line), Some(p));
    let b = Preamble::new(3_579_545, Mode::BSpin);
    assert_eq!(csv_preamble(&b), "# qpf=3579545 mode=b-spin");
    assert_eq!(parse_preamble(&csv_preamble(&b)), Some(b));
    assert_eq!(
        parse_preamble("# qpf=10000000 mode=b"),
        Some(Preamble::new(10_000_000, Mode::B))
    );
    assert_eq!(parse_preamble("# qpf=1 mode=b eff_classes=0,x"), None);
    assert_eq!(
        parse_preamble("# qpf=1 mode=B"),
        None,
        "CSV の札は小文字だけ"
    );
}

fn phased(frame: u32, phase: Option<Phase>, eff: (u8, u8), work: u64) -> FrameRow {
    let begin = 5_000_000 + frame as u64 * 166_667;
    FrameRow {
        frame,
        inputs: 1,
        input: begin - work,
        present_begin: begin,
        present_end: begin + 2_000,
        phase,
        input_cpu: Some(eff.0 as u32),
        present_cpu: Some(eff.1 as u32),
        input_eff: Some(eff.0),
        present_eff: Some(eff.1),
        ..Default::default()
    }
}

#[test]
fn splitter_splits_by_phase_and_core_kind() {
    let qpf = 10_000_000;
    let classes = [0u8, 1];
    let mut s = Splitter::new(qpf, DEFAULT_FPS, &classes, None);
    let plan = [
        (Phase::Game, (1, 1), 3_000),
        (Phase::Game, (1, 1), 3_000),
        (Phase::Game, (1, 1), 3_000),
        (Phase::B, (1, 1), 5_000),
        (Phase::B, (0, 0), 5_000),
        (Phase::B, (1, 1), 5_000),
        (Phase::BSpin, (1, 0), 4_000),
        (Phase::BSpin, (1, 1), 4_000),
        (Phase::Game, (1, 1), 3_000),
        (Phase::Game, (1, 1), 3_000),
    ];
    for (f, (p, e, w)) in plan.iter().enumerate() {
        s.push(&phased(f as u32, Some(*p), *e, *w));
    }
    s.push(&phased(10, None, (1, 1), 9_000));
    let rep = s.finish();
    assert_eq!(rep.all.rows, 11);
    assert_eq!(
        rep.by_phase.iter().map(|x| x.0).collect::<Vec<_>>(),
        vec![Phase::Game, Phase::B, Phase::BSpin]
    );
    let g = rep.phase(Phase::Game).unwrap();
    let b = rep.phase(Phase::B).unwrap();
    let bs = rep.phase(Phase::BSpin).unwrap();
    assert_eq!((g.rows, b.rows, bs.rows), (5, 3, 2));
    let io = |s: &Summary| {
        let d = s.input_to_present.unwrap();
        (d.min, d.max)
    };
    assert_eq!(io(g), (3_000, 3_000));
    assert_eq!(io(b), (5_000, 5_000));
    assert_eq!(io(bs), (4_000, 4_000));
    assert_eq!(g.period.unwrap().n, 4);
    assert_eq!(
        g.period.unwrap().max,
        166_667,
        "区間をまたいで長い周期を作った"
    );
    assert_eq!(b.period.unwrap().n, 3);
    assert_eq!(g.fps, None, "分けた集計に fps");
    assert_eq!(rep.core(Phase::B, CoreKind::Perf).unwrap().rows, 2);
    assert_eq!(rep.core(Phase::B, CoreKind::Eff).unwrap().rows, 1);
    assert_eq!(rep.core(Phase::BSpin, CoreKind::Mixed).unwrap().rows, 1);
    assert_eq!(rep.core(Phase::Game, CoreKind::Perf).unwrap().rows, 5);
    assert!(rep.core(Phase::Game, CoreKind::Eff).is_none());
    assert_eq!(rep.all.kinds, [9, 1, 1, 0, 0]);
    assert_eq!((rep.all.cpu_pairs, rep.all.cpu_moved), (11, 1));
    let text = rep.lines().join("\n");
    assert!(
        text.contains("ペースの集計 [b-spin]: フレーム 2 件"),
        "{text}"
    );
    assert!(
        text.contains("ペースの集計 [b / 省電力コア]: フレーム 1 件"),
        "{text}"
    );
    assert!(
        text.contains("コアの種類（入力と Present の前の論理 CPU の効率クラス）: 性能コア 9 / 省電力コア 1 / 途中で入れ替わり 1 / 区別なし 0 / 不明 0（11 件のうち）"),
        "{text}"
    );
    let mut s = Splitter::new(qpf, DEFAULT_FPS, &[], Some(Phase::B));
    for f in 0..3 {
        s.push(&FrameRow {
            phase: None,
            input_cpu: None,
            present_cpu: None,
            input_eff: None,
            present_eff: None,
            ..phased(f, None, (0, 0), 1_000)
        });
    }
    let rep = s.finish();
    assert_eq!(
        rep.phase(Phase::B).unwrap().rows,
        3,
        "札の無い行を固定の方式へ"
    );
    let lines = rep.lines();
    assert_eq!(
        lines,
        rep.all.lines(),
        "1 つの方式・種類の不明だけで分けて書いた"
    );
}

#[test]
fn summarize_csv_keeps_only_the_frame_range() {
    let qpf = 10_000_000;
    let pre = Preamble {
        qpf,
        mode: Mode::Cycle,
        eff_classes: vec![0, 1],
        cycle_secs: Some(30),
    };
    let mut text = format!("{}\n{CSV_HEADER}\n", csv_preamble(&pre));
    let mut prev = None;
    for f in 0..10u32 {
        let r = phased(
            f,
            Some(CyclePhases::DEFAULT.as_slice()[(f / 4) as usize % 3]),
            (1, 1),
            1_000 + f as u64,
        );
        text.push_str(&r.csv_line(prev.as_ref(), qpf));
        text.push('\n');
        prev = Some(r);
    }
    let (p, all) = summarize_csv(&text, DEFAULT_FPS, None).unwrap();
    assert_eq!(p, pre);
    assert_eq!(all.all.rows, 10);
    assert_eq!(all.by_phase.len(), 3);
    let (_, part) = summarize_csv(&text, DEFAULT_FPS, Some((3, 6))).unwrap();
    assert_eq!(part.all.rows, 4);
    let io = part.all.input_to_present.unwrap();
    assert_eq!((io.min, io.max), (1_003, 1_006));
    assert_eq!(
        part.all.period.unwrap().n,
        3,
        "範囲の外の行から周期を付けた"
    );
    assert_eq!(part.phase(Phase::Game).unwrap().rows, 1);
    assert_eq!(part.phase(Phase::B).unwrap().rows, 3);
}

#[test]
fn csv_hybrid_columns_roundtrip_and_old_rows_still_read() {
    let hdr: Vec<&str> = CSV_HEADER.split(',').collect();
    assert_eq!(hdr.len(), 35);
    assert_eq!(
        (hdr[32], hdr[33], hdr[34]),
        ("hybrid_margin_us", "oversleep_us", "frame_cycles")
    );
    let mk = |frame: u32, margin: u32, over: Option<u32>, cycles: u64| FrameRow {
        phase: Some(Phase::BHybrid),
        hybrid_margin_us: margin,
        oversleep_us: over,
        present_cycles: cycles,
        ..full_row(frame)
    };
    let prev = mk(8, 0, None, 900_000_000);
    for (r, tail) in [
        (
            mk(9, 2_250, Some(1_234), 950_000_000),
            ",2250,1234,50000000",
        ),
        (mk(9, 2_000, Some(0), 950_000_000), ",2000,0,50000000"),
        (mk(9, 0, None, 950_000_000), ",0,,50000000"),
        (mk(10, 2_000, None, 950_000_000), ",2000,,"),
    ] {
        let line = r.csv_line(Some(&prev), 10_000_000);
        assert!(line.ends_with(tail), "{line}");
        assert_eq!(line.split(',').count(), hdr.len(), "見出しと列の数");
        assert_eq!(FrameRow::parse_csv_at(&line, 10_000_000), Ok(Some(r)));
    }
    let no_cycles = mk(9, 0, None, 0).csv_line(Some(&prev), 10_000_000);
    assert!(no_cycles.ends_with(",0,,"), "{no_cycles}");
    let full = mk(9, 2_250, Some(1_234), 950_000_000).csv_line(Some(&prev), 10_000_000);
    let cut: Vec<&str> = full.split(',').take(32).collect();
    let got = FrameRow::parse_csv_at(&cut.join(","), 10_000_000)
        .unwrap()
        .unwrap();
    assert_eq!((got.hybrid_margin_us, got.oversleep_us), (0, None));
    assert_eq!(got, mk(9, 0, None, 950_000_000));
    for n in [33usize, 34] {
        let cut: Vec<&str> = full.split(',').take(n).collect();
        let e = FrameRow::parse_csv(&cut.join(",")).unwrap_err();
        assert!(e.contains(&format!("列が {n} 個")), "{e}");
    }
    assert!(FrameRow::parse_csv(&full.replace(",2250,1234,", ",2250,-1,")).is_err());
    assert!(FrameRow::parse_csv(&full.replace(",2250,1234,", ",x,1234,")).is_err());
}

#[test]
fn summary_reports_oversleep_late_and_cpu_by_phase() {
    let qpf = 10_000_000u64;
    let period = 166_667u64;
    let mut rows = Vec::new();
    let mut cycles = 1_000_000_000u64;
    for i in 0..40u32 {
        let hybrid = i >= 20;
        let used = if hybrid { 10_000_020 } else { 50_000_100 };
        cycles += used;
        let begin = 10_000_000 + u64::from(i) * period;
        rows.push(FrameRow {
            frame: i,
            paced: true,
            deadline: begin - 30_000,
            start: begin - 30_000,
            head_calls: 5,
            sleeps: if hybrid { 4 } else { 0 },
            late: hybrid && i % 10 == 0,
            inputs: 1,
            input: begin - 30_000,
            present_begin: begin,
            present_end: begin + 2_000,
            phase: Some(if hybrid { Phase::BHybrid } else { Phase::BSpin }),
            input_cycles: cycles - 9_000_000,
            present_cycles: cycles,
            hybrid_margin_us: if hybrid { 2_000 } else { 0 },
            oversleep_us: hybrid.then_some(100 + i),
            ..Default::default()
        });
    }
    let mut s = Splitter::new(qpf, 60, &[], None);
    for r in &rows {
        s.push(r);
    }
    let rep = s.finish();
    let spin = rep.phase(Phase::BSpin).unwrap();
    let hyb = rep.phase(Phase::BHybrid).unwrap();
    let busy = |x: &Summary| x.hybrid.busy.unwrap();
    assert!((busy(spin) - 1.0).abs() < 0.01, "{}", busy(spin));
    assert!((busy(hyb) - 0.2).abs() < 0.01, "{}", busy(hyb));
    let o = hyb.hybrid.oversleep.unwrap();
    assert_eq!((o.n, o.max), (20, 139));
    assert_eq!(hyb.hybrid.late_after_sleep, 2);
    assert_eq!(hyb.hybrid.margin.unwrap().n, 20);
    assert!(spin.hybrid.oversleep.is_none() && spin.hybrid.margin.is_none());
    let text = rep.lines().join("\n");
    assert!(text.contains("使用率の見込み 20.0%"), "{text}");
    assert!(
        text.contains("寝た枠のうち遅れて先頭へ来た 2 件（寝た枠 20 件のうち）"),
        "{text}"
    );
    assert!(
        text.contains("b-hybrid の余裕（1 枠の中の最大）: n = 20"),
        "{text}"
    );
    let mut old = Summarizer::new(qpf, 60);
    for r in &rows {
        old.push(&FrameRow {
            hybrid_margin_us: 0,
            oversleep_us: None,
            present_cycles: 0,
            ..*r
        });
    }
    let text = old.finish().lines().join("\n");
    assert!(
        !text.contains("寝過ごし") && !text.contains("使用率"),
        "{text}"
    );
}
/// 0..nを並べ替え、負の値も混ざるようn/2だけずらした列。1,000,003は素数なのでnがその倍数でなければ`i * 1_000_003 % n`は同じ値を2度取らない。
fn shuffled(n: u64) -> Vec<i64> {
    (0..n)
        .map(|i| (i * 1_000_003 % n) as i64 - (n / 2) as i64)
        .collect()
}

#[test]
fn series_below_the_cap_is_identical_to_dist_of() {
    const { assert!(SERIES_CAP >= 75_600, "1260 秒 × 60 fps を間引かない") };
    for n in [0u64, 1, 2, 3, 63, 64] {
        let v = shuffled(n.max(1))[..n as usize].to_vec();
        let mut s = Series::with_cap(64);
        v.iter().for_each(|&x| s.push(x));
        assert_eq!(s.dist(), Dist::of(v.clone()), "n = {n}");
        assert!(!s.is_thinned(), "n = {n}");
        assert_eq!(s.samples.len() as u64, n);
    }
    let v = shuffled(75_600);
    let mut s = Series::default();
    v.iter().for_each(|&x| s.push(x));
    assert!(!s.is_thinned());
    assert_eq!(s.dist(), Dist::of(v));
    let mut s = Series::with_cap(64);
    (0..65).for_each(|x| s.push(x));
    assert_eq!((s.stride, s.samples.len(), s.n), (2, 33, 65));
}

#[test]
fn series_over_the_cap_is_bounded_exact_in_counts_and_close_in_quantiles() {
    const CAP: usize = 4096;
    let n = (CAP * 10 + 7) as u64;
    let mut shapes: Vec<(&str, Vec<i64>)> = vec![
        ("並べ替え", shuffled(n)),
        ("単調", (0..n as i64).collect()),
        ("鋸歯", (0..n as i64).map(|i| (i % 1_000) * 40).collect()),
    ];
    let mut spiky = shuffled(n);
    spiky[3] = 1_000_000_000;
    spiky[n as usize - 2] = -1_000_000_000;
    shapes.push(("とがり", spiky));
    for (name, v) in shapes {
        let mut s = Series::with_cap(CAP);
        v.iter().for_each(|&x| s.push(x));
        let mut again = Series::with_cap(CAP);
        v.iter().for_each(|&x| again.push(x));
        assert_eq!(s.samples, again.samples, "{name}: 同じ入力なら同じ標本");
        assert!(s.samples.len() <= CAP, "{name}: {}", s.samples.len());
        assert!(s.stride.is_power_of_two() && s.stride > 1, "{name}");
        assert_eq!(s.samples.len() as u64, n.div_ceil(s.stride), "{name}");
        let want = Dist::of(v.clone()).unwrap();
        let got = s.dist().unwrap();
        assert_eq!(
            (got.n, got.min, got.max, got.mean),
            (want.n, want.min, want.max, want.mean),
            "{name}: 件数・最小・最大・平均は全件で正確"
        );
        if name == "とがり" {
            assert_eq!((got.min, got.max), (-1_000_000_000, 1_000_000_000));
            continue;
        }
        let width = (want.max - want.min) / 100;
        for (g, w, p) in [
            (got.p50, want.p50, "p50"),
            (got.p95, want.p95, "p95"),
            (got.p99, want.p99, "p99"),
        ] {
            assert!(
                (g - w).abs() <= width,
                "{name} {p}: {g} と {w}（幅 {width}）"
            );
        }
    }
}

#[test]
fn summarizer_thinning_keeps_counts_and_long_periods_exact_and_says_so() {
    let qpf = 10_000_000;
    let (p, long) = (166_667u64, 300_000u64); // 1.5周期 = 250,000カウントより長いのは300,000の方
    let run = |rows: u32| {
        let mut s = Summarizer::new(qpf, DEFAULT_FPS).with_series_cap(256);
        let mut t = 2_000_000u64;
        let mut longs = 0usize;
        for f in 0..rows {
            if f > 0 {
                let is_long = f % 7 == 0;
                longs += usize::from(is_long);
                t += if is_long { long } else { p };
            }
            let mut r = sample(f);
            r.present_begin = t;
            r.present_end = t + 500;
            r.input = t - 30_000;
            s.push(&r);
        }
        (s.finish(), longs)
    };
    let (sum, longs) = run(3_000);
    assert_eq!(sum.rows, 3_000);
    let per = sum.period.unwrap();
    assert_eq!((per.n, per.min, per.max), (2_999, p as i64, long as i64));
    assert_eq!(sum.long_periods, longs, "長い周期は全件で数える");
    assert!(
        longs > 256,
        "標本の上限より多く、標本から数え直すと食い違う"
    );
    assert_eq!((per.p50, per.p95), (p as i64, long as i64));
    assert_eq!(sum.input_to_present.unwrap().n, 3_000);
    assert_eq!(sum.thinned[0], ("周期", 16, 188, 2_999));
    let text = sum.lines().join("\n");
    assert!(text.contains("分位数は近似"), "{text}");
    assert!(
        text.contains("周期 16 件に 1 件（標本 188 件 / 全 2999 件）"),
        "{text}"
    );
    assert!(
        text.contains(&format!("列が上限 {SERIES_CAP} 件を越えた")),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "1.5 周期より長い周期: {longs} 件（周期 2999 件のうち）"
        )),
        "{text}"
    );
    let (sum, _) = run(100);
    assert!(sum.thinned.is_empty());
    assert!(!sum.lines().join("\n").contains("近似"));
}

#[test]
fn default_cap_leaves_a_script_run_alone_and_bounds_a_long_run() {
    let qpf = 10_000_000;
    let run = |rows: u32| {
        let mut s = Summarizer::new(qpf, DEFAULT_FPS);
        for f in 0..rows {
            let mut r = sample(f);
            r.present_begin = 2_000_000 + f as u64 * 166_667;
            r.present_end = r.present_begin + 500;
            r.input = r.present_begin - 30_000;
            s.push(&r);
        }
        let sum = s.finish();
        let samples = (s.periods.samples.len(), s.in_to_begin.samples.len());
        (sum, samples)
    };
    let (sum, samples) = run(75_600);
    assert!(sum.thinned.is_empty(), "{:?}", sum.thinned);
    assert_eq!(samples, (75_599, 75_600));
    assert_eq!(sum.period.unwrap().n, 75_599);
    let (sum, samples) = run(SERIES_CAP as u32 + 1_000);
    assert_eq!(sum.rows, SERIES_CAP + 1_000);
    assert_eq!(sum.input_to_present.unwrap().n, SERIES_CAP + 1_000);
    assert!(
        samples.0 <= SERIES_CAP && samples.1 <= SERIES_CAP,
        "{samples:?}"
    );
    let names: Vec<&str> = sum.thinned.iter().map(|t| t.0).collect();
    assert_eq!(
        names,
        [
            "周期",
            "起床の遅れ",
            "入力 → Present の前",
            "入力 → Present の後",
            "Present の長さ"
        ]
    );
}
