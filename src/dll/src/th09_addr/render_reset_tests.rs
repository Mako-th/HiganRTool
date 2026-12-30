//! 描画が消すフィールドの表の検査。花映塚は使わない。
use super::*;

#[cfg(dev_assets)]
fn instrs() -> Vec<(u32, &'static [u8])> {
    let mut v = Vec::new();
    let mut at = 0usize;
    for &n in STAGE_TINT_RESET_LENS {
        v.push((
            STAGE_TINT_RESET_AT + at as u32,
            &STAGE_TINT_RESET_CODE[at..at + n],
        ));
        at += n;
    }
    assert_eq!(
        at,
        STAGE_TINT_RESET_CODE.len(),
        "命令の長さの和がバイト列の長さと違う"
    );
    v
}

#[cfg(dev_assets)]
#[test]
fn stage_tint_reset_matches_the_draw_code() {
    const NOTE: &str = include_str!("../../../../analysis/notes/th09_draw_and_renderonly_M1c.md");
    let mut al: Option<u8> = None;
    let mut window: [Option<u8>; 4] = [None; 4];
    let disp = |b: &[u8]| u32::from_le_bytes([b[2], b[3], b[4], b[5]]);
    for (addr, b) in instrs() {
        let (at, v) = match b {
            // mov $imm8,%al
            [0xB0, imm] => {
                al = Some(*imm);
                (None, 0)
            }
            // movb $imm8,disp32(%edi)
            [0xC6, 0x87, _, _, _, _, imm] => (Some(disp(b)), *imm),
            // mov %al,disp32(%edi)
            [0x88, 0x87, _, _, _, _] => (Some(disp(b)), al.expect("al を置く前に書く")),
            _ => panic!("{addr:#X} の命令 {b:02X?} を読めない"),
        };
        if let Some(d) = at {
            let i = d.checked_sub(STAGE_TINT).expect("欄の前へ書く") as usize;
            assert!(i < 4, "欄の後ろ {d:#X} へ書く");
            window[i] = Some(v);
        }
        let hex: Vec<String> = b.iter().map(|x| format!("{x:02x}")).collect();
        let line = format!("{addr:x}: {}", hex.join(" "));
        assert!(NOTE.contains(&line), "ノート §1-7 に「{line}」が無い");
    }
    let written: Vec<u8> = window
        .iter()
        .map(|w| w.expect("欄の一部を書かない"))
        .collect();
    assert_eq!(written, STAGE_TINT_AFTER, "描画の後の値が命令と違う");
    for r in RENDER_RESETS {
        assert_eq!(
            (r.offset, r.after, r.code_at, r.code),
            (
                STAGE_TINT,
                &STAGE_TINT_AFTER[..],
                STAGE_TINT_RESET_AT,
                STAGE_TINT_RESET_CODE
            ),
            "{}",
            r.block
        );
    }
}

#[test]
fn render_reset_rows_name_both_stage_blocks_once() {
    let names: Vec<&str> = RENDER_RESETS.iter().map(|r| r.block).collect();
    assert_eq!(names, STAGE_BLOCKS, "1P・2P の Stage の順に 1 行ずつ");
    for r in RENDER_RESETS {
        let b = ROLLBACK_BLOCKS
            .iter()
            .find(|b| b.name == r.block)
            .unwrap_or_else(|| panic!("{} がコピーの表に無い", r.block));
        assert!(
            r.offset as usize + r.after.len() <= b.size as usize,
            "{} の欄がはみ出す",
            r.block
        );
        assert_eq!(b.size, 0x65C4, "{}", r.block);
    }
}
