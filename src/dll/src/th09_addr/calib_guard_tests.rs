//! 起動時の計測で落ちるのを防ぐ差し替えの表（`CALIB_GUARD_SITES`）の検査（花映塚は使わない）。
use super::*;

#[test]
fn calib_guard_row_has_the_expected_instructions() {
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
    // 次の命令は0x42F1E7（nopの次）。
    assert_eq!(s.addr + CALIB_GUARD_LEN as u32, 0x0042_F1E7);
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
