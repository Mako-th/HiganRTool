//! パッドの十字キーの地点の表の検査。

use super::*;

#[test]
fn pad_rows_match_the_exe_shape() {
    assert_eq!(PAD_SITES.len(), 6);
    let mut calls = 0;
    for d in PAD_SITES {
        if let Use::CallRel32 { original_target } = d.kind {
            calls += 1;
            let bytes: [u8; 5] = d.expected.try_into().expect("E8 rel32 の 5 バイト");
            assert_eq!(
                higanr_core::patch::call_target(d.addr, &bytes),
                Some(PAD_READ_FN),
                "{} の rel32 が PAD_READ_FN を指さない",
                d.name
            );
            assert_eq!(original_target, PAD_READ_FN);
        }
    }
    assert_eq!(calls, 4, "書く行は呼び出し 4 つ");
    let ret = PAD_SITES
        .iter()
        .find(|d| d.name == "pad_fn_ret")
        .expect("pad_fn_ret");
    assert_eq!(&ret.expected[3..], &[0xC2, 0x04, 0x00], "ret 4");
    let head = PAD_SITES
        .iter()
        .find(|d| d.name == "pad_fn_head")
        .expect("pad_fn_head");
    assert_eq!(head.addr, PAD_READ_FN);
    assert_eq!(PAD_DEVICE_SLOT_1, 0x004B_3118);
}
