//! 表の検査（花映塚は使わない）。転記ミスはノートの本文（`include_str!`）と突き合わせる。
use super::*;
use crate::sites::hex_bytes;

const M7: &str = include_str!("../../../../analysis/notes/th09_frame_pacing_M7.md");
const M1A: &str = include_str!("../../../../analysis/notes/th09_hook_sites_M1a.md");

#[test]
fn pacing_sites_appear_in_the_m7_note() {
    let sec = super::tests::section(M7, "### 8-1 ", &["\n### "], &[]);
    let mut calls = 0;
    for d in PACING_SITES {
        let want = format!(
            "| {} | `0x{:08X}` | `{}` |",
            d.name,
            d.addr,
            hex_bytes(d.expected)
        );
        let line = sec
            .lines()
            .find(|l| l.starts_with(&want))
            .unwrap_or_else(|| panic!("§8-1 に {want} の行が無い"));
        if let Use::CallRel32 { original_target } = d.kind {
            assert!(
                line.contains(&format!("`call 0x{original_target:x}`")),
                "{}: 行に call 0x{original_target:x} が無い",
                d.name
            );
            calls += 1;
        }
    }
    assert_eq!(calls, 2, "call 先の差し替えは頭と Present の 2 行");
    let rows = sec
        .lines()
        .filter(|l| l.starts_with("| pacing_") || l.starts_with("| present_"))
        .count();
    assert_eq!(rows, PACING_SITES.len());
    assert!(M1A.contains(&format!(
        "FPU の制御語は 3,579 件とも `0x{GAME_FPU_CW:04X}`"
    )));
}

#[test]
fn screen_flag_appears_in_the_m7_note() {
    super::tests::section(
        M7,
        "## 12-2. ",
        &[],
        &[
            format!("`[0x{OPTION_WINDOWED:08X}]`（u8）= 設定のブロック `0x004B3488` の `+0xB1`"),
            format!("`cmp %bl,0x{OPTION_WINDOWED:x}`"),
        ],
    );
    assert_eq!(OPTION_WINDOWED, 0x004B_3488 + 0xB1);
}
