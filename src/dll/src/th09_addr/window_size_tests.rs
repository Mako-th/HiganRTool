//! ウィンドウを作る呼び出しの表の検査（花映塚は使わない）。転記ミスはノートの本文（`include_str!`）と突き合わせる。
use super::*;

const NOTE: &str = include_str!("../../../../analysis/notes/th09_window_size.md");

#[test]
fn window_create_rows_appear_in_the_note() {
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
    let mut at = 0usize;
    for &n in lens {
        let b = &s.expected[at..at + usize::from(n)];
        let hex: Vec<String> = b.iter().map(|x| format!("{x:02x}")).collect();
        let line = format!("{:x}: {}", s.addr + at as u32, hex.join(" "));
        assert!(NOTE.contains(&line), "ノート §2 に「{line}」が無い");
        at += usize::from(n);
    }
    // 差し替える命令は`call *0x48e1fc`（`FF 15` + IAT のアドレス。表とは別に書いた転記）。
    let call = [0xFF, 0x15, 0xFC, 0xE1, 0x48, 0x00];
    assert_eq!(&s.expected[WINDOW_CREATE_CALL_OFFSET..], &call);
    assert_eq!(
        u32::from_le_bytes([call[2], call[3], call[4], call[5]]),
        WINDOW_CREATE_IAT
    );
    for needle in ["0x42D5C2", "0x0048E1FC", "0x42D56E"] {
        assert!(NOTE.contains(needle), "ノートに {needle} が無い");
    }
    assert_eq!(s.name, WINDOW_CREATE_SITE);
}
