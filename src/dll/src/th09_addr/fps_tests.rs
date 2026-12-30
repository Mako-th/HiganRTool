//! fpsの測りの表の検査（花映塚は使わない）。表と定数が食い違わないかを見る。実物の命令との照合は逆アセンブルを人が読んで済ませた。
use super::*;

fn imm32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

#[test]
fn the_rows_agree_with_the_constants() {
    let hook = &FPS_SITES[0];
    assert_eq!(hook.name, FPS_HOOK_SITE);
    assert!(matches!(hook.kind, Use::Detour { instr_lens: [6] }));
    // 差し替える命令は`mov 0x4b42cc,%ecx`（`8B 0D abs32`）。
    assert_eq!(&hook.expected[..2], &[0x8B, 0x0D]);
    assert_eq!(imm32(&hook.expected[2..]), FPS_DRAWS);
    // 関数の先頭の`movzbl 0x4b353a,%eax`（`0F B6 05 abs32`）と、最後の`mov %ecx,%edi`。差し替える命令はその直後にある。
    let head = &FPS_SITES[1];
    assert_eq!(&head.expected[6..9], &[0x0F, 0xB6, 0x05]);
    assert_eq!(imm32(&head.expected[9..]), FPS_SKIP_WORD);
    assert_eq!(&head.expected[16..], &[0x8B, 0xF9], "mov %ecx,%edi");
    assert_eq!(head.addr + head.expected.len() as u32, hook.addr);
    // 次の2命令は`lea 0x1(%ecx,%eax,1),%edx`と`mov 0x4b3844,%eax`と`xor %ebx,%ebx`。
    let after = &FPS_SITES[2];
    assert_eq!(after.addr, hook.addr + 6, "戻り先は盗む命令の次");
    assert_eq!(&after.expected[..4], &[0x8D, 0x54, 0x01, 0x01]);
    assert_eq!(after.expected[4], 0xA1);
    assert_eq!(imm32(&after.expected[5..]), FPS_QPC_FLAG);
    assert_eq!(&after.expected[9..], &[0x33, 0xDB]);
    // 入口: 表示を作る側は`fstpl (%esp)`、作らない側は`mov 0x4b36a8,%eax`。
    assert_eq!(&FPS_SITES[3].expected[..3], &[0xDD, 0x1C, 0x24]);
    assert_eq!(FPS_SITES[3].addr, FPS_SHOW_AT);
    assert_eq!(FPS_SITES[4].expected[0], 0xA1);
    assert_eq!(imm32(&FPS_SITES[4].expected[1..]), 0x004B_36A8);
    assert_eq!(FPS_SITES[4].addr, FPS_NO_SHOW_AT);
}
