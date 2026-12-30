//! 進め直しで使う表と定数の検査（花映塚は使わない）。
use super::*;

#[test]
fn resim_values_fit_each_other() {
    assert_eq!(RESIM_SITES.len(), 1, "行は 1 つだけ");
    assert_eq!(RESIM_SITES[0].name, RESIM_SCAN_SITE);
    assert!(matches!(RESIM_SITES[0].kind, Use::CallRel32 { .. }));
    assert_eq!(SND_SE_IDS + SND_SE_SLOTS * 4, SND_SE_COUNTS);
    assert_eq!(SND_BGM_SLOT_BYTES * SND_BGM_SLOTS, 8308);
    assert_eq!(ASCII_COUNT, 0x004C_E458 + 0x8264);
}

#[test]
fn se_values_fit_each_other() {
    assert_eq!(SND_SE_COUNTS + SND_SE_SLOTS * 4, SND_SE_PANS);
    assert_eq!(SND_SE_MAX_COUNT * 4, SND_SE_PAN_SLOT_BYTES);
    assert_eq!(SE_PUSH_HEAD.len(), 25);
    assert_eq!(
        &SE_PUSH_HEAD[SE_PUSH_HEAD.len() - 4..],
        &SND_SE_IDS.to_le_bytes()
    );
}
