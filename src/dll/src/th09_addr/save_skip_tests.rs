//! 保存の画面を飛ばす地点の値の検査。

use super::*;
use crate::sites::hex_bytes;

#[test]
fn save_skip_values_appear_in_the_note() {
    const NOTE: &str = include_str!("../../../../analysis/notes/th09_replay_save_M5b.md");
    let s = SAVE_SKIP_SITE;
    for w in [
        format!("`0x{:08X}`（9 バイト `{}`", s.addr, hex_bytes(s.expected)),
        format!("`0x{:08X} testb $0x20,0x4a7ec5`", s.addr),
        format!(
            "`0x{:08X} orl $0x{CONTINUED_BIT:x},0x4a7ec4`",
            0x0043_5268u32
        ),
    ] {
        assert!(NOTE.contains(&w), "ノートに {w} が無い");
    }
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
