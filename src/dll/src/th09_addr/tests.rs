//! 地点の表の検査。花映塚は使わない。
//! 期待バイト列の転記ミスは、解析のノートの本文（`include_str!`）と突き合わせて見つける。表と同じ出所から作った値と比べても転記ミスは分からない。
use super::*;
#[cfg(dev_assets)]
use crate::sites::hex_bytes;
use crate::sites::{TableError, check_table};
use higanr_core::patch::{DisjointError, SiteError};

#[cfg(dev_assets)]
const NOTE: &str = include_str!("../../../../analysis/notes/th09_hook_sites_M1a.md");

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

#[cfg(dev_assets)]
pub(super) const SUBSECTION_END: &[&str] = &["\n### ", "\n## "];

/// `text`の`head`の後から`ends`のいちばん手前まで（`ends`が空なら末尾まで）を節として取り出し、`wants`がすべて節にあることを検証する。
#[cfg(dev_assets)]
pub(super) fn section<'a>(text: &'a str, head: &str, ends: &[&str], wants: &[String]) -> &'a str {
    let at = text
        .find(head)
        .unwrap_or_else(|| panic!("{head} の節が無い"));
    let rest = &text[at + head.len()..];
    let end = ends.iter().filter_map(|e| rest.find(e)).min();
    assert!(
        end.is_some() || ends.is_empty(),
        "{head} の節の終わりが無い"
    );
    let sec = &rest[..end.unwrap_or(rest.len())];
    for w in wants {
        assert!(sec.contains(w.as_str()), "{head} の節に {w} が無い");
    }
    sec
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

/// 期待バイト列とアドレスの転記ミス（1バイトの違い、アドレスの ±1）を見つける。
/// 各行の`source`に書いた節をノートから切り出し、次を見る:
/// 1. 期待バイト列がその節にある
/// 2. アドレスが節の見出しの行にある。本文のどこかにあるかで見ると、隣の命令のアドレスに当たって ±1のずれを見逃す
/// 3. 見出しにアドレスがない節は、バイト列を含む表の行にこの行のアドレスがある
///
/// callの差し替えの行だけは、見出しがオペコードの位置でなくrel32の位置（addr+1）で書かれていてもよい。その場合はノートがrel32の位置と断っていて、addrもノートにあることを求める。
/// 配布のビルドでは`source`が空なので走らせない。
#[cfg(dev_assets)]
#[cfg(not(feature = "dist"))]
#[test]
fn every_site_appears_in_the_note_with_its_address() {
    let sec0 = section(NOTE, "## 0. ", &["\n## "], &[]);
    let sec0_item2 = sec0
        .lines()
        .find(|l| l.starts_with("2. "))
        .expect("ノート §0 に「2. 」の項が無い");
    // ノートの「命令の先頭ではなくrel32の位置」と述べた先頭の文の主語の部分。項の全体にはオペコードの位置のアドレスも出てくるので全体では調べない。
    let rel32_named = sec0_item2
        .split("は「命令の先頭」ではなく")
        .next()
        .filter(|head| head.len() < sec0_item2.len())
        .expect("ノート §0 の 2 に「は「命令の先頭」ではなく」の文が無い");
    for def in SITES {
        let sec_id = def
            .source
            .strip_prefix("ノート §")
            .and_then(|s| s.split('（').next())
            .unwrap_or_else(|| panic!("{}: source の形が「ノート §x-y（…）」でない", def.name));
        let body = section(NOTE, &format!("### {sec_id} "), SUBSECTION_END, &[]);
        let heading = body.lines().next().unwrap_or("");
        let addr = format!("0x{:08X}", def.addr);
        let hex = hex_bytes(def.expected);
        assert!(
            body.lines().any(|l| l.contains(&hex)),
            "{}: 節 {sec_id} に {hex} が無い",
            def.name
        );

        if sec_id == "1-11" {
            let line = body
                .lines()
                .find(|l| l.starts_with('|') && l.contains(&hex))
                .unwrap_or_else(|| panic!("{}: 節 1-11 の表に {hex} の行が無い", def.name));
            assert!(
                line.contains(&addr),
                "{}: {hex} の表の行が {addr} でない",
                def.name
            );
            continue;
        }

        match def.kind {
            Use::CallRel32 { .. } => {
                let rel32 = format!("0x{:08X}", def.addr.wrapping_add(1));
                let at_opcode = heading.contains(&addr) && !rel32_named.contains(&addr);
                let at_rel32 = heading.contains(&rel32)
                    && rel32_named.contains(&rel32)
                    && sec0_item2.contains(&addr);
                assert!(
                    at_opcode || at_rel32,
                    "{}: 節 {sec_id} の見出しが {addr}（オペコードの位置）とも {rel32}（rel32 の位置。§0 の 2 に {addr}）とも合わない",
                    def.name
                );
            }
            Use::Detour { .. } | Use::VerifyOnly { .. } => {
                assert!(
                    heading.contains(&addr),
                    "{}: 節 {sec_id} の見出しに {addr} が無い",
                    def.name
                );
            }
        }
    }
}

#[cfg(dev_assets)]
#[test]
fn record_offsets_appear_in_the_design() {
    const DESIGN: &str = include_str!("../../../../docs/Design_Architecture.md");
    let mut want = vec![
        format!("0x{WINDOW_ADDR:08X}"),
        format!("0x{:X}", WINDOW_ADDR + WINDOW_CLOCK_DIVISOR),
    ];
    for off in [
        WINDOW_CLOCK_DIVISOR,
        WINDOW_NOW,
        WINDOW_DEADLINE,
        SUP_FRAME,
        SUP_SCENE_CUR,
        SUP_SCENE_REQ,
    ] {
        want.push(format!("+0x{off:X}"));
    }
    section(
        DESIGN,
        "※2026-09-25（M1b の tick ごとの記録",
        &["\n- "],
        &want,
    );
}

#[cfg(dev_assets)]
#[test]
fn observation_addresses_appear_in_the_design() {
    const DESIGN: &str = include_str!("../../../../docs/Design_Architecture.md");
    const POINTERS: &str =
        include_str!("../../../../docs/investigation/TH09_Knowledge_Pointers.md");
    let item = section(
        DESIGN,
        "※2026-09-26（M1b の観測のバージョン",
        &["\n- "],
        &[],
    );
    let mut addrs = vec![
        SEATS_RANGE,
        SEATS_RANGE + SEATS_LEN,
        MATCH_RANGE,
        MATCH_RANGE + MATCH_LEN,
        RNG_ADDR,
        RNG_ADDR + RNG_LEN,
        P1_PLAYER_PTR,
        P2_PLAYER_PTR,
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
        START_PENDING,
        MATCH_REGISTERED,
        MAIN_MENU_PTR,
    ];
    addrs.extend(INPUT_MANAGERS);
    for a in addrs {
        let w = format!("0x{a:X}");
        assert!(item.contains(&w), "設計の観測の版の項に {w} が無い");
    }
    for len in [SEATS_LEN, MATCH_LEN, RNG_LEN] {
        assert!(
            item.contains(&format!("| {len} |")),
            "設計の表に長さ {len} が無い"
        );
    }
    assert!(item.contains(&format!("0x{INPUT_COPY_LEN:X} ずつ")));
    for (name, off) in [
        ("screen_id", MENU_SCREEN_ID),
        ("substate", MENU_SUBSTATE),
        ("cursor", MENU_CURSOR),
        ("prev_screen", MENU_PREV_SCREEN),
        ("transitioning", MENU_TRANSITIONING),
        ("anim", MENU_ANIM),
    ] {
        let w = format!("{name} +0x{off:X}");
        let w2 = format!("`{name} +0x{off:X}`");
        let w3 = format!("{name} +0x{off:02X}");
        assert!(
            item.contains(&w) || item.contains(&w2) || item.contains(&w3),
            "設計の項に {w} が無い"
        );
    }
    assert!(item.contains(&format!("[0x{P1_PLAYER_PTR:X}]+0x{PLAYER_LIFE:X}")));
    assert!(item.contains(&format!("[0x{P2_PLAYER_PTR:X}]+0x{PLAYER_LIFE:X}")));
    assert!(POINTERS.contains(&format!("`0x{RNG_COUNT:08X}`")));
    let im_row = POINTERS
        .lines()
        .find(|l| l.contains("InputManager 3 本"))
        .expect("索引に InputManager の行が無い");
    for a in INPUT_MANAGERS {
        assert!(
            im_row.contains(&format!("`0x{a:08X}`")),
            "索引の行に 0x{a:08X}"
        );
    }
    assert!(im_row.contains(&format!(
        "0x{:X} 刻み",
        INPUT_MANAGERS[1] - INPUT_MANAGERS[0]
    )));
    assert_eq!(
        INPUT_MANAGERS[2] - INPUT_MANAGERS[1],
        INPUT_MANAGERS[1] - INPUT_MANAGERS[0]
    );
    for off in [
        IM_CUR, IM_PREV, IM_REPEAT, IM_DOWN, IM_UP, IM_CHARGE, IM_GAME,
    ] {
        assert!(
            im_row.contains(&format!("`+0x{off:02X}`")),
            "索引の InputManager の行に +0x{off:02X} が無い"
        );
    }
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

#[cfg(dev_assets)]
#[test]
fn risk17_gui_pointer_appears_in_the_note() {
    section(
        NOTE,
        "## 9. ",
        &["\n## "],
        &[format!("0x404980([0x{GUI_PTR:X}])")],
    );
}

#[cfg(dev_assets)]
#[test]
fn shot_addresses_appear_in_the_note() {
    const D3D: &str = include_str!("../../../../analysis/notes/th09_title_and_d3d8.md");
    let s21 = section(D3D, "### 2-1 ", SUBSECTION_END, &[]);
    let s26 = section(D3D, "### 2-6 ", SUBSECTION_END, &[]);
    assert!(s21.contains(&format!("`0x{SUPERVISOR:08X} = SUPERVISOR`")));
    assert!(s21.contains(&format!(
        "`+0x{:02X} = d3d_device`",
        D3D8_DEVICE_PTR - SUPERVISOR
    )));
    assert!(s26.contains(&format!("`0x{D3D8_PRESENT_PARAMS:X}` へ写す")));
    assert!(s26.contains(&format!(
        "`[Supervisor+0x{:X}]`（= `0x{:X}`",
        D3D8_PRESENT_PARAMS + PP_FORMAT - SUPERVISOR,
        D3D8_PRESENT_PARAMS + PP_FORMAT
    )));
    for (slot, what) in [
        (D3D8_GETBACKBUFFER_SLOT, "GetBackBuffer"),
        (D3D8_SURF_LOCKRECT_SLOT, "LockRect"),
        (D3D8_SURF_UNLOCKRECT_SLOT, "UnlockRect"),
    ] {
        let w = format!("call *0x{slot:x}(%ecx)` = ");
        let line = s26
            .lines()
            .find(|l| l.contains(&w))
            .unwrap_or_else(|| panic!("§2-6 に {w} が無い"));
        assert!(line.contains(what), "§2-6 の {w} の行が {what} でない");
    }
    assert!(s26.contains(&format!(
        "面の `+0x{D3D8_SURF_GETDESC_SLOT:02X}`（GetDesc）と `+0x{D3D8_SURF_RELEASE_SLOT:02X}`（Release）"
    )));
    assert!(s26.contains("幅 `-0x44`") && s26.contains("高さ `-0x40`"));
    assert!(s26.contains("形式 `-0x3C`"));
    assert_eq!((PP_WIDTH, PP_HEIGHT, PP_FORMAT), (0, 4, 8));
}

#[cfg(dev_assets)]
#[test]
fn script_function_rows_and_counter_offset() {
    for name in [FEED_SITE, LOCAL_INPUT_SITE] {
        let d = find(name);
        assert!(
            matches!(d.kind, Use::VerifyOnly { instr_lens: None }),
            "{name} は関数の入口の照合だけの行のはず"
        );
    }
    const A0: &str = include_str!("../../../../analysis/notes/th09_input_and_wait_A0.md");
    assert!(A0.contains(&format!("`cnt[b]` は `+0x{IM_REPEAT_COUNTERS:02X} + 2*b`")));
    assert!(A0.contains(&format!(
        "書くのは `+0x00`〜`+0x{:X}` だけ",
        IM_FEED_LEN - 1
    )));
}

#[cfg(dev_assets)]
#[test]
fn shot_word_is_the_pressed_word_of_the_composite_input_manager() {
    const A0: &str = include_str!("../../../../analysis/notes/th09_input_and_wait_A0.md");
    const D3D: &str = include_str!("../../../../analysis/notes/th09_title_and_d3d8.md");
    assert_eq!(SHOT_WORD, 0x004A_CF3A);
    assert_eq!(SHOT_BIT, 0x0800);
    // 二つのノートがPresentのラッパの中の判定`[2]+0x06 & 0x0800`と、PとHomeの割り当てを書いている。
    for note in [A0, D3D] {
        assert!(note.contains("0x0042DBAA"), "判定の地点がノートに無い");
        assert!(note.contains("[2]+0x06"), "判定の語がノートに無い");
    }
    assert!(A0.contains("P と Home=0x0800"));
    assert!(A0.contains("Present の包みの中"));
}

#[cfg(dev_assets)]
#[test]
fn poll_row_matches_the_note() {
    const A0: &str = include_str!("../../../../analysis/notes/th09_input_and_wait_A0.md");
    assert_eq!(POLL_SITES.len(), 1, "行は 1 つだけ");
    let d = POLL_SITES[0];
    assert_eq!(d.name, POLL_SITE);
    assert_eq!(SITES.len(), 14);
    assert!(matches!(d.kind, Use::VerifyOnly { instr_lens: None }));
    let want = format!(
        "| {} | `0x{:08X}` | `{}` |",
        d.name,
        d.addr,
        hex_bytes(d.expected)
    );
    assert!(
        A0.lines().any(|l| l.starts_with(&want)),
        "ノート A0 §8 に {want} の行が無い"
    );
    // pollはサイドごとの入力機器をこのアドレスから読む。
    assert!(A0.contains(&format!("movzbl 0x{INPUT_DEVICE_P1:x}(%ebx)")));
}

#[cfg(dev_assets)]
#[test]
fn call_targets_appear_in_the_note() {
    let mut n = 0;
    for def in SITES {
        if let Use::CallRel32 { original_target } = def.kind {
            let lower = NOTE.to_lowercase();
            let short = format!("call 0x{original_target:x}");
            let long = format!("call 0x{original_target:08x}");
            assert!(
                lower.contains(&short) || lower.contains(&long),
                "{}: ノートに {short} も {long} も無い",
                def.name
            );
            n += 1;
        }
    }
    assert_eq!(n, 3);
}

#[cfg(dev_assets)]
#[test]
fn forbidden_ranges_appear_in_the_note() {
    let sec21 = section(NOTE, "### 2-1 ", SUBSECTION_END, &[]);
    let sec22 = section(NOTE, "### 2-2 ", SUBSECTION_END, &[]);
    let sec23 = section(NOTE, "### 2-3 ", SUBSECTION_END, &[]);
    let patch_starts = [0x0042_DB59u32, 0x0042_F7F7, 0x0047_D5DF];
    let skips = [(0x0042_DB60u32, 0x0042_DB99u32)];
    let tick = (0x0042_C7B5u32, 0x0042_C7D3u32);
    assert_eq!(FORBIDDEN.len(), patch_starts.len() + skips.len() + 1);
    for s in patch_starts {
        let r = FORBIDDEN
            .iter()
            .find(|r| r.start == s)
            .unwrap_or_else(|| panic!("0x{s:08X} の禁止の範囲が無い"));
        let line = sec21
            .lines()
            .find(|l| l.starts_with(&format!("| 0x{s:08X} |")))
            .unwrap_or_else(|| panic!("§2-1 に 0x{s:08X} の行が無い"));
        let col = line.split('|').nth(4).expect("§2-1 の表の列").trim();
        let n: u32 = col
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|d| d.parse().ok())
            .unwrap_or_else(|| panic!("0x{s:08X} のバイト数が読めない: {col}"));
        assert_eq!(r.end - r.start, n, "0x{s:08X} の長さ");
    }
    for (a, b) in skips {
        assert!(
            sec22.contains(&format!("0x{a:08X}〜0x{b:08X}")),
            "§2-2 に 0x{a:08X}〜0x{b:08X}"
        );
        assert!(FORBIDDEN.contains(&AddrRange {
            start: a,
            end: b + 1
        }));
    }
    assert!(sec23.contains(&format!("0x{:08X} は ret", tick.0)));
    assert!(sec23.contains(&format!("0x{:08X}", tick.1)));
    assert!(FORBIDDEN.contains(&AddrRange {
        start: tick.0,
        end: tick.1 + 1
    }));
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

#[cfg(dev_assets)]
#[test]
fn netplay_addresses_appear_in_the_design() {
    const DESIGN: &str = include_str!("../../../../docs/Design_Architecture.md");
    let item = section(DESIGN, "| 値 | どこへ書く | 誰の値 |", &["**CHECK**"], &[]);
    for (a, b) in [
        (P1_CHAR, P2_CHAR),
        (P1_COLOR, P2_COLOR),
        (P1_LIFE_INIT, P2_LIFE_INIT),
    ] {
        let w = format!("`0x{a:X}`/`0x{b:X}`");
        assert!(item.contains(&w), "表に {w} が無い");
    }
    for w in [
        format!("`0x{MAP:X}`"),
        format!("`0x{DIFFICULTY:X}`"),
        format!("`0x{RNG_ADDR:08X}`"),
        format!("`0x{OPTIONS_BLOCK:08X}`"),
        format!("`[0x{OPTIONS_COPY_PTR:X}]+0x{OPT_CHARGE:X}+席`"),
        format!("`set_state 0x{:08X}`", find(SET_STATE_SITE).addr),
    ] {
        assert!(item.contains(&w), "表の段に {w} が無い");
    }
    let [(a, b), (c, _), (d, _), (e, _)] = OPTION_DIGEST_RANGES;
    let w = format!(
        "`+0x{a:X}`〜`+0x{:X}`・`+0x{c:X}`・`+0x{d:X}`・`+0x{e:X}`",
        b - 1
    );
    assert!(item.contains(&w), "表の段に {w} が無い");
    for (s, e) in &OPTION_DIGEST_RANGES[1..] {
        assert_eq!(e - s, 1, "1 バイトの欄");
    }
    assert_eq!(find(MATCH_START_SITE).addr, 0x0041_AB2B);
}

#[cfg(dev_assets)]
#[test]
fn select_ranges_appear_in_the_note() {
    const NOTE: &str = include_str!("../../../../analysis/notes/th09_select_ranges_M2.md");
    let row = |name: &str| -> &'static str {
        NOTE.lines()
            .find(|l| l.starts_with(&format!("| {name} |")))
            .unwrap_or_else(|| panic!("ノートの表に {name} の行が無い"))
    };
    let cell = |name: &str| row(name).split('|').nth(3).unwrap_or("").trim();
    assert_eq!(cell("キャラ"), format!("0〜{CHARA_MAX}"));
    assert_eq!(cell("色"), format!("0 / {COLOR_MAX}"));
    assert_eq!(cell("初期ライフ"), format!("{LIFE_MIN}〜{LIFE_MAX}"));
    assert_eq!(cell("チャージ型"), format!("0 / {CHARGE_MAX}"));
    assert_eq!(cell("難易度"), format!("0〜{DIFFICULTY_MAX}"));
    assert_eq!(
        cell("マップ"),
        format!(
            "0〜{MAP_MAX} と −{} / −{}",
            -MAP_RANDOM_OF_TWO, -MAP_RANDOM_ANY
        )
    );
    assert!(row("キャラ").contains(&format!("`0x{P1_CHAR:X}` / `0x{P2_CHAR:X}`")));
    assert!(row("色").contains(&format!("`0x{P1_COLOR:X}` / `0x{P2_COLOR:X}`")));
    assert!(row("初期ライフ").contains(&format!("`0x{P1_LIFE_INIT:X}` / `0x{P2_LIFE_INIT:X}`")));
    assert!(row("難易度").contains(&format!("`0x{DIFFICULTY:X}`")));
    assert!(row("マップ").contains(&format!("`0x{MAP:X}`")));
}

#[cfg(dev_assets)]
#[test]
fn select_screen_offsets_appear_in_the_note() {
    const NOTE: &str = include_str!("../../../../analysis/notes/th09_select_screens_M2-3.md");
    for w in [
        format!(
            "1P `M+0x{MENU_CHARA_CURSOR:X}`・2P `M+0x{:X}`",
            MENU_CHARA_CURSOR + 4
        ),
        format!(
            "1P `M+0x{MENU_CHARA_DECIDED:X}`・2P `M+0x{:X}`",
            MENU_CHARA_DECIDED + 4
        ),
        format!("`0x{MAP_LIST:X}`"),
        format!("`[M+0x{MENU_SCREEN_ID:X}] == 7` かつ `[M+0x{MENU_SUBSTATE:X}] == 1`"),
        format!("`[M+0x{MENU_TRANSITIONING:X}] != 0`"),
        format!("難易度とマップ: `M+0x{MENU_CURSOR:02X}`"),
    ] {
        assert!(NOTE.contains(&w), "ノートに {w} が無い");
    }
    assert_eq!(MAP_LIST_LEN, 16);
}

#[cfg(dev_assets)]
#[test]
fn state_control_offsets_appear_in_the_note() {
    const NOTE: &str = include_str!("../../../../analysis/notes/th09_state_controls.md");
    for w in [
        format!(
            "`*(f32*)(P+0x{PLAYER_INV_TIMER_F:X}) = {INV_TIMER_VALUE}.0`、`*(i32*)(P+0x{PLAYER_INV_TIMER_I:X}) = {INV_TIMER_VALUE}`"
        ),
        format!("[0x{P1_PLAYER_PTR:X}]`（1P）/ `[0x{P2_PLAYER_PTR:X}]`（2P）"),
        format!("読み込み `[0x{LOADING:X}] == 0`"),
        format!("値: `Player+0x{PLAYER_LIFE:X}`（0〜{LIFE_MAX}）"),
        format!("値: `Player+0x{PLAYER_GAUGE:X}`（0〜{GAUGE_MAX}）"),
        format!("`0x41BCF6 movl $0x43c80000`（= {GAUGE_MAX}.0f）"),
    ] {
        assert!(NOTE.contains(&w), "ノートに {w} が無い");
    }
    assert_eq!(f32::from_bits(0x43C8_0000), GAUGE_MAX as f32);
}
