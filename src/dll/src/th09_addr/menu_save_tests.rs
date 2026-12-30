//! ゲームのメニューの保存の地点の表の検査。

use super::*;

#[test]
fn menu_save_rows_match_the_exe_shape() {
    assert_eq!(MENU_SAVE_SITES.len(), 4);
    let mut calls = 0;
    for d in MENU_SAVE_SITES {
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
}
