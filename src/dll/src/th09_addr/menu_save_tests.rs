//! ゲームのメニューの保存の地点の表の検査。

use super::*;

const NOTE: &str = include_str!("../../../../analysis/notes/th09_replay_save_M5b.md");

#[test]
fn menu_save_rows_match_the_note_and_the_exe_shape() {
    assert_eq!(MENU_SAVE_SITES.len(), 4);
    let mut calls = 0;
    for d in MENU_SAVE_SITES {
        let hex = d
            .expected
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(" ");
        let want = format!("| {} | `0x{:08X}` | `{hex}` |", d.name, d.addr);
        assert!(
            NOTE.lines().any(|l| l.starts_with(&want)),
            "ノート §12 に {want} の行が無い"
        );
        if let Use::CallRel32 { original_target } = d.kind {
            calls += 1;
            let bytes: [u8; 5] = d.expected.try_into().expect("E8 rel32 の 5 バイト");
            assert_eq!(
                higanr_core::patch::call_target(d.addr, &bytes),
                Some(REPLAY_SAVE_FN),
                "{} の rel32 が保存関数を指さない",
                d.name
            );
            assert_eq!(original_target, REPLAY_SAVE_FN);
        }
    }
    assert_eq!(calls, 2);
    let head = MENU_SAVE_SITES
        .iter()
        .find(|d| d.name == "menu_save_fn_head")
        .expect("menu_save_fn_head");
    assert_eq!(head.expected, &REPLAY_SAVE_SIG[..]);
    // ループの命令の変位はトランポリンが書く位置（`SAVE_EST_FLAGS_EBP`）と同じ。
    let lp = MENU_SAVE_SITES
        .iter()
        .find(|d| d.name == "menu_save_est_loop")
        .expect("menu_save_est_loop");
    let disp = u32::from_le_bytes([
        lp.expected[3],
        lp.expected[4],
        lp.expected[5],
        lp.expected[6],
    ]);
    assert_eq!(disp.wrapping_neg(), SAVE_EST_FLAGS_EBP);
    // パスの書式の文字列のアドレスと、読み取る側が受け付ける2つの形。
    for w in [
        "0x0048FA84",
        "0x0048FA68",
        "replay/th9_%.2d.rpy",
        "./replay/th9_udn%.3d.rpy",
    ] {
        assert!(NOTE.contains(w), "ノートに {w} が無い");
    }
}
