//! ウィンドウを作る呼び出しの表の検査（花映塚は使わない）。
use super::*;

#[test]
fn window_create_row_ends_with_the_call() {
    let s = &WINDOW_CREATE_SITES[0];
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
    // 差し替える命令は`call *0x48e1fc`（`FF 15` + IAT のアドレス。表とは別に書いた転記）。
    let call = [0xFF, 0x15, 0xFC, 0xE1, 0x48, 0x00];
    assert_eq!(&s.expected[WINDOW_CREATE_CALL_OFFSET..], &call);
    assert_eq!(
        u32::from_le_bytes([call[2], call[3], call[4], call[5]]),
        WINDOW_CREATE_IAT
    );
    assert_eq!(s.name, WINDOW_CREATE_SITE);
}
