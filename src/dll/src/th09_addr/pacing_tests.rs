//! フレームのペースと時刻の記録に使う地点の表（`PACING_SITES`）の検査（花映塚は使わない）。
use super::*;

#[test]
fn pacing_sites_replace_the_head_and_present_calls() {
    let calls = PACING_SITES
        .iter()
        .filter(|d| matches!(d.kind, Use::CallRel32 { .. }))
        .count();
    assert_eq!(
        calls, 2,
        "差し替えるのは PACING_HEAD_SITE と PRESENT_SITE の 2 行"
    );
}

#[test]
fn screen_flag_is_inside_the_options_block() {
    assert_eq!(OPTION_WINDOWED, 0x004B_3488 + 0xB1);
}
