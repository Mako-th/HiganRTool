//! パッドの十字キーの地点の表の検査。

use super::*;

const PAD_NOTE: &str = include_str!("../../../../analysis/notes/th09_pad_pov.md");

#[test]
fn pad_rows_match_the_note_and_the_exe_shape() {
    assert_eq!(PAD_SITES.len(), 6);
    let mut calls = 0;
    for d in PAD_SITES {
        let hex = d
            .expected
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(" ");
        let want = format!("| {} | `0x{:08X}` | `{hex}` |", d.name, d.addr);
        assert!(
            PAD_NOTE.lines().any(|l| l.starts_with(&want)),
            "ノート th09_pad_pov.md §2 に {want} の行が無い"
        );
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
    let note = PAD_NOTE.to_lowercase();
    assert!(note.contains(&format!("0x{PAD_DEVICE_SLOTS:08x}")) || note.contains("0x4b3114"));
    assert_eq!(PAD_DEVICE_SLOT_1, 0x004B_3118);
    assert!(note.contains("0x4b3118"));
    assert!(note.contains(&format!("call *0x{DI_GET_DEVICE_STATE_OFFSET:x}(%edx)")));
}
