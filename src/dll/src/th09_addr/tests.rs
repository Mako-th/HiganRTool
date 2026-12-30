//! 地点の表の検査。花映塚は使わない。
//! 期待バイト列がゲームの実バイトと同じかどうかは、実行時に照合する（違えば書かない）。
use super::*;
use crate::sites::{TableError, check_table};
use higanr_core::patch::{DisjointError, SiteError};

fn find(name: &str) -> SiteDef {
    let hits: Vec<&SiteDef> = SITES.iter().filter(|d| d.name == name).collect();
    assert_eq!(hits.len(), 1, "{name} は表にちょうど 1 行あるはず");
    *hits[0]
}

/// `table`の行のうち`new`と同じ名前の1行を`new`に差し替える。
fn with_replaced(table: &[SiteDef], new: SiteDef) -> Vec<SiteDef> {
    assert_eq!(table.iter().filter(|d| d.name == new.name).count(), 1);
    table
        .iter()
        .map(|d| if d.name == new.name { new } else { *d })
        .collect()
}

// ---- 表そのもの ----

#[test]
fn every_site_table_passes_check_table_and_none_overlap() {
    let tables = [
        SITES,
        POLL_SITES,
        PORTRAIT_SITES,
        ALLOC_SITES,
        PACING_SITES,
        RESIM_SITES,
        CALLOC_SITES,
        PAD_SITES,
        WINDOW_CREATE_SITES,
        CALIB_GUARD_SITES,
        VSYNC_ANSWER_SITES,
        LOST_SLEEP_SITES,
        FPS_SITES,
        MENU_SAVE_SITES,
        END_OUTLINE_SITES,
        core::slice::from_ref(&SAVE_SKIP_SITE),
        core::slice::from_ref(&LYRICA_FACE_SITE),
        core::slice::from_ref(&ANM_READ_CALL_SITE),
        ANM_READ_SITES,
    ];
    for table in tables {
        assert_eq!(check_table(table, FORBIDDEN), Ok(()), "{}", table[0].name);
    }
    assert_eq!(check_table(&tables.concat(), FORBIDDEN), Ok(()));

    // 後から足した地点はSITESに混ぜず別の表に置く。
    for s in SITES {
        assert!(
            s.name != POLL_SITE && !s.name.starts_with("menu_save_") && !s.name.starts_with("pad_"),
            "{}",
            s.name
        );
    }
    // ペースの4行はすき間なく並ぶ。
    let row = |n: &str| *PACING_SITES.iter().find(|d| d.name == n).unwrap();
    let (e, h, s, r) = (
        row(PACING_ENTRY_SITE),
        row(PACING_HEAD_SITE),
        row(PACING_SKIPPED_SITE),
        row(PACING_RESUME_SITE),
    );
    assert_eq!(e.range().end, h.addr);
    assert_eq!(h.range().end, s.addr);
    assert_eq!(s.range().end, r.addr);
    assert_eq!(s.expected.len(), 68);
    let calib = CALIB_GUARD_SITES[0].range();
    assert!(
        CALIB_ABORT_TARGET >= calib.end || CALIB_ABORT_TARGET < calib.start,
        "抜け先が書く範囲の中"
    );
    let fullscreen = AddrRange {
        start: 0x0042_D56E,
        end: 0x0042_D574,
    };
    assert!(!WINDOW_CREATE_SITES[0].range().overlaps(&fullscreen));
}

#[test]
fn site_names_are_unique() {
    for d in SITES {
        let _ = find(d.name);
    }
}

#[test]
fn csv_columns_are_inside_the_copied_ranges() {
    assert_eq!(
        INPUT_MANAGERS[2] - INPUT_MANAGERS[1],
        INPUT_MANAGERS[1] - INPUT_MANAGERS[0]
    );
    // CSVの列にするグローバルはコピーする範囲のどれかの中にある（範囲の外なら列が空になる）。
    for a in [
        P1_CHAR,
        P2_CHAR,
        P1_CONTROL,
        P2_CONTROL,
        BACKGROUND,
        SELECT_KIND,
        GAME_MODE,
        DIFFICULTY,
        LOADING,
        MAP,
        PAUSE,
    ] {
        assert!(
            (SEATS_RANGE..SEATS_RANGE + SEATS_LEN - 3).contains(&a),
            "0x{a:08X}"
        );
    }
    for a in [START_PENDING, MATCH_REGISTERED] {
        assert!(
            (MATCH_RANGE..MATCH_RANGE + MATCH_LEN - 3).contains(&a),
            "0x{a:08X}"
        );
    }
    assert!((RNG_ADDR..RNG_ADDR + RNG_LEN - 3).contains(&RNG_COUNT));
}

#[test]
fn script_function_rows_are_entry_checks_only() {
    for name in [FEED_SITE, LOCAL_INPUT_SITE] {
        let d = find(name);
        assert!(
            matches!(d.kind, Use::VerifyOnly { instr_lens: None }),
            "{name} は関数の入口の照合だけの行のはず"
        );
    }
}

#[test]
fn shot_word_is_the_pressed_word_of_the_composite_input_manager() {
    assert_eq!(SHOT_WORD, 0x004A_CF3A);
    assert_eq!(SHOT_BIT, 0x0800);
}

#[test]
fn poll_row_is_a_single_entry_check() {
    assert_eq!(POLL_SITES.len(), 1, "行は 1 つだけ");
    let d = POLL_SITES[0];
    assert_eq!(d.name, POLL_SITE);
    assert_eq!(SITES.len(), 14);
    assert!(matches!(d.kind, Use::VerifyOnly { instr_lens: None }));
    // pollはサイドごとの入力機器をこのアドレスから読む。
    assert_eq!(INPUT_DEVICE_P1, 0x004B_353F);
}

/// 範囲の長さを、表から計算せずにここへ直接書いた値と比べる。
#[test]
fn forbidden_ranges_cover_the_patches_and_the_jump_table() {
    let want = [
        (0x0042_DB59u32, 7u32),
        (0x0042_DB60, 0x3A),
        (0x0042_F7F7, 5),
        (0x0047_D5DF, 4),
        (0x0042_C7B5, 1 + 2 + 28),
    ];
    let got: Vec<(u32, u32)> = FORBIDDEN
        .iter()
        .map(|r| (r.start, r.end - r.start))
        .collect();
    assert_eq!(got, want);
}

// ---- 不正な入力のサンプル: 表の1行を壊したコピーが断られる ----

#[test]
fn poisoned_rows_are_rejected() {
    let row = |name: &str, edit: fn(&mut SiteDef)| {
        let mut d = find(name);
        edit(&mut d);
        d
    };
    let mut resim = RESIM_SITES[0];
    resim.expected = &[0xE8, 0x53, 0xEA, 0xFF, 0xFF];
    let cases: [(&[SiteDef], SiteDef, TableError); 9] = [
        // detourの行の相対分岐
        (
            SITES,
            row("input_wait_call", |d| {
                d.kind = Use::Detour { instr_lens: &[5] }
            }),
            TableError::Detour {
                name: "input_wait_call",
                err: SiteError::RelativeInstruction {
                    instr_index: 0,
                    addr: 0x0043_112D,
                },
            },
        ),
        // detourの行がほかのツールの書き換え範囲に重なる
        (
            SITES,
            row("draw_before_endscene", |d| d.addr = 0x0042_DB5C),
            TableError::Detour {
                name: "draw_before_endscene",
                err: SiteError::Forbidden {
                    range: AddrRange {
                        start: 0x0042_DB59,
                        end: 0x0042_DB60,
                    },
                },
            },
        ),
        // 照合だけの行がtickの表の範囲に重なる
        (
            SITES,
            row("render_only_exit", |d| d.addr = 0x0042_C7B0),
            TableError::Forbidden {
                name: "render_only_exit",
                range: AddrRange {
                    start: 0x0042_C7B5,
                    end: 0x0042_C7D4,
                },
            },
        ),
        // 2行の重なり
        (
            SITES,
            row("title_up_at_top", |d| d.addr = 0x0042_45D3),
            TableError::Overlap(DisjointError {
                a: "title_down_at_edge",
                b: "title_up_at_top",
            }),
        ),
        // detourの行の命令長の和
        (
            SITES,
            row("title_down_at_edge", |d| {
                d.kind = Use::Detour {
                    instr_lens: &[2, 1, 1],
                }
            }),
            TableError::Detour {
                name: "title_down_at_edge",
                err: SiteError::LenSumMismatch {
                    sum: 4,
                    expected_len: 5,
                },
            },
        ),
        // 照合だけの行の命令長の和
        (
            SITES,
            row("poll_cur_read", |d| {
                d.kind = Use::VerifyOnly {
                    instr_lens: Some(&[2, 2]),
                }
            }),
            TableError::LenSumMismatch {
                name: "poll_cur_read",
                sum: 4,
                expected_len: 5,
            },
        ),
        // callの行のアドレスがrel32の位置
        (
            SITES,
            row("match_start_call", |d| d.addr = 0x0041_AB2C),
            TableError::CallTarget {
                name: "match_start_call",
                computed: 0x0043_BF31,
                original_target: 0x0043_BF30,
            },
        ),
        // callの行の先頭がE8でない
        (
            SITES,
            row("loader_thread_call", |d| {
                d.expected = &[0xE9, 0xCA, 0x62, 0x01, 0x00]
            }),
            TableError::CallShape {
                name: "loader_thread_call",
            },
        ),
        // callの行のrel32が1違う
        (
            RESIM_SITES,
            resim,
            TableError::CallTarget {
                name: RESIM_SCAN_SITE,
                computed: 0x0042_C701,
                original_target: 0x0042_C700,
            },
        ),
    ];
    for (table, bad, want) in cases {
        assert_eq!(
            check_table(&with_replaced(table, bad), FORBIDDEN),
            Err(want),
            "{}",
            bad.name
        );
    }
}

#[test]
fn unknown_option_fields_are_one_byte_each() {
    for (s, e) in &OPTION_DIGEST_RANGES[1..] {
        assert_eq!(e - s, 1, "1 バイトのフィールド");
    }
}

/// `GAUGE_MAX`はゲームがゲージの上限に書く即値（`0x0041BCF6 movl $0x43c80000`）と同じ。
#[test]
fn gauge_max_is_the_float_the_game_writes() {
    assert_eq!(f32::from_bits(0x43C8_0000), GAUGE_MAX as f32);
}
