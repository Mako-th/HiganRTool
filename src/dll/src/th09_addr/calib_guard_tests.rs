//! 起動の計測の守りの表の検査（花映塚は使わない）。転記ミスは解析のノートの本文（`include_str!`）と突き合わせて見つける。
use super::*;

const NOTE: &str = include_str!("../../../../analysis/notes/th09_calib_guard.md");

#[test]
fn calib_guard_row_appears_in_the_note() {
    let s = &CALIB_GUARD_SITES[0];
    assert_eq!(s.expected.len(), 14);
    let lens = match s.kind {
        Use::VerifyOnly {
            instr_lens: Some(l),
        } => l,
        _ => panic!("境目つきの照合だけの行のはず"),
    };
    assert_eq!(
        lens.iter().map(|&n| usize::from(n)).sum::<usize>(),
        s.expected.len()
    );
    let mut at = 0usize;
    for &n in lens {
        let b = &s.expected[at..at + usize::from(n)];
        let hex: Vec<String> = b.iter().map(|x| format!("{x:02x}")).collect();
        let line = format!("{:x}: {}", s.addr + at as u32, hex.join(" "));
        assert!(NOTE.contains(&line), "ノート §2 に「{line}」が無い");
        at += usize::from(n);
    }
    // 次の命令は0x42F1E7（nopの次）。
    assert_eq!(s.addr + CALIB_GUARD_LEN as u32, 0x0042_F1E7);
    for needle in ["0x42F2A8", "0x42F1E7", "0x4B3108", "call *0x88(%ecx)"] {
        assert!(NOTE.contains(needle), "ノートに {needle} が無い");
    }
    assert!(
        NOTE.contains(&format!("`+0x{:02X}`", D3D8_BEGINSCENE_SLOT))
            && NOTE.contains(&format!("`+0x{:02X}`", D3D8_TESTCOOP_SLOT)),
        "ノートに vtable のスロットが無い"
    );
    assert_eq!(s.name, CALIB_GUARD_SITE);
    // 先頭の5バイトは`mov 0x4b3108,%eax`（デバイスのポインタが入っているアドレス。別の表の定数と同じ値）。
    assert_eq!(&s.expected[..1], &[0xA1]);
    assert_eq!(
        u32::from_le_bytes([s.expected[1], s.expected[2], s.expected[3], s.expected[4]]),
        D3D8_DEVICE_PTR
    );
    // 最後の命令は`call *0x88(%ecx)`（BeginSceneのスロット）。
    assert_eq!(&s.expected[8..10], &[0xFF, 0x91]);
    assert_eq!(
        u32::from_le_bytes([
            s.expected[10],
            s.expected[11],
            s.expected[12],
            s.expected[13]
        ]),
        D3D8_BEGINSCENE_SLOT
    );
}
