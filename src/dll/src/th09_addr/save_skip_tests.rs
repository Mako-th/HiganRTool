//! 保存の画面を飛ばす地点の値の検査。

use super::*;

#[test]
fn save_skip_row_tests_the_continued_bit() {
    let s = SAVE_SKIP_SITE;
    let lens: usize = match s.kind {
        Use::VerifyOnly {
            instr_lens: Some(l),
        } => l.iter().map(|&n| usize::from(n)).sum(),
        other => panic!("照合だけの行でない: {other:?}"),
    };
    assert_eq!(lens, s.expected.len());
    let at = u32::from_le_bytes([s.expected[2], s.expected[3], s.expected[4], s.expected[5]]);
    let bit = u32::from(s.expected[6]) << (8 * (at - GLOBAL_STATE));
    assert_eq!(&s.expected[..2], &[0xF6, 0x05]);
    assert!((GLOBAL_STATE..GLOBAL_STATE + 4).contains(&at));
    assert_eq!(bit, CONTINUED_BIT);
}
