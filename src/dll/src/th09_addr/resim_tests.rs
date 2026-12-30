//! 表と定数の検査（花映塚は使わない）。転記ミスはノートの本文（`include_str!`）と突き合わせる。
use super::*;
use crate::sites::hex_bytes;

const E1: &str = include_str!("../../../../analysis/notes/th09_rollback_E1.md");

#[test]
fn resim_values_appear_in_the_note() {
    let sec = super::tests::section(E1, "## 15. ", &[], &[]);
    let d = RESIM_SITES
        .iter()
        .find(|d| d.name == RESIM_SCAN_SITE)
        .expect("行が無い");
    assert_eq!(RESIM_SITES.len(), 1, "行は 1 つだけ");
    let want = format!(
        "| {} | `0x{:08X}` | `{}` |",
        d.name,
        d.addr,
        hex_bytes(d.expected)
    );
    let line = sec
        .lines()
        .find(|l| l.starts_with(&want))
        .unwrap_or_else(|| panic!("§15 に {want} の行が無い"));
    let Use::CallRel32 { original_target } = d.kind else {
        panic!("call の行でない");
    };
    assert!(
        line.contains(&format!("`call 0x{original_target:x}`")),
        "{line}"
    );
    let hex8 = |v: u32| format!("`0x{v:08X}`");
    let hexo = |v: u32| format!("`0x{v:X}`");
    let dec = |v: u32| format!("`{v}`");
    for (name, val) in [
        ("SOUND_MANAGER", hex8(SOUND_MANAGER)),
        ("SND_SE_IDS", hexo(SND_SE_IDS)),
        ("SND_SE_COUNTS", hexo(SND_SE_COUNTS)),
        ("SND_SE_SLOTS", dec(SND_SE_SLOTS)),
        ("SND_BGM_QUEUE", hexo(SND_BGM_QUEUE)),
        ("SND_BGM_SLOT_BYTES", hexo(SND_BGM_SLOT_BYTES)),
        ("SND_BGM_SLOTS", dec(SND_BGM_SLOTS)),
        ("ASCII_COUNT", hex8(ASCII_COUNT)),
    ] {
        let prefix = format!("| `{name}` | {val} |");
        assert!(
            sec.lines().any(|l| l.starts_with(&prefix)),
            "§15 に {prefix} の行が無い"
        );
    }
    assert_eq!(SND_SE_IDS + SND_SE_SLOTS * 4, SND_SE_COUNTS);
    assert_eq!(SND_BGM_SLOT_BYTES * SND_BGM_SLOTS, 8308);
    assert_eq!(ASCII_COUNT, 0x004C_E458 + 0x8264);
}

#[test]
fn se_values_appear_in_the_note() {
    let sec = super::tests::section(E1, "## 32. ", &[], &[]);
    let hex8 = |v: u32| format!("`0x{v:08X}`");
    let hexo = |v: u32| format!("`0x{v:X}`");
    for (name, val) in [
        ("SE_PUSH_FN", hex8(SE_PUSH_FN)),
        ("SE_PUSH_HEAD", format!("`{}`", hex_bytes(&SE_PUSH_HEAD))),
        ("SND_SE_PANS", hexo(SND_SE_PANS)),
        ("SND_SE_PAN_SLOT_BYTES", hexo(SND_SE_PAN_SLOT_BYTES)),
        ("SND_SE_MAX_COUNT", hexo(SND_SE_MAX_COUNT)),
        ("SE_ID_CUTIN", hexo(SE_ID_CUTIN)),
        ("SE_ID_CUTIN_SPELL", hexo(SE_ID_CUTIN_SPELL)),
    ] {
        let prefix = format!("| `{name}` | {val} |");
        assert!(
            sec.lines().any(|l| l.starts_with(&prefix)),
            "§32 に {prefix} の行が無い"
        );
    }
    assert_eq!(SND_SE_COUNTS + SND_SE_SLOTS * 4, SND_SE_PANS);
    assert_eq!(SND_SE_MAX_COUNT * 4, SND_SE_PAN_SLOT_BYTES);
    assert_eq!(SE_PUSH_HEAD.len(), 25);
    assert_eq!(
        &SE_PUSH_HEAD[SE_PUSH_HEAD.len() - 4..],
        &SND_SE_IDS.to_le_bytes()
    );
}
