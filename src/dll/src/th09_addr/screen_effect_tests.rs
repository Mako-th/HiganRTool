//! ScreenEffectの種類の表の検査。花映塚は使わない。
use super::*;

#[test]
fn screen_effect_draws_appear_in_the_m1c_note() {
    const M1C: &str = include_str!("../../../../analysis/notes/th09_draw_and_renderonly_M1c.md");
    let line = M1C
        .lines()
        .find(|l| l.contains("0x422EE0"))
        .expect("ノート M1c に ScreenEffect の表の行が無い");
    for (i, k) in SCREEN_EFFECT_KINDS.iter().enumerate() {
        assert_eq!(usize::from(k.kind), i, "種類の並び");
    }
    let draw = |kind: usize| SCREEN_EFFECT_KINDS[kind].draw;
    assert_eq!(draw(0), draw(4), "種類 0 と 4 は同じ描画");
    assert!(
        line.contains(&format!("種類 0・4 → `0x{:06X}`", draw(0))),
        "{line}"
    );
    for k in [2usize, 3, 5, 6] {
        assert!(
            line.contains(&format!("{k} → `0x{:06X}`", draw(k))),
            "種類 {k}: {line}"
        );
    }
    assert!(line.contains("種類 1・7 は描画なし"), "{line}");
    assert_eq!((draw(1), draw(7)), (0, 0));
    assert!(SCREEN_EFFECT_KINDS.iter().all(|k| k.update != 0));
    for k in SCREEN_EFFECT_KINDS {
        assert!(is_screen_effect_fn(k.update), "{k:?}");
        assert!(k.draw == 0 || is_screen_effect_fn(k.draw), "{k:?}");
        assert!(
            SCREEN_EFFECT_KINDS.iter().all(|o| o.draw != k.update),
            "{k:?}"
        );
    }
    assert!(!is_screen_effect_fn(0));
    assert!(!is_screen_effect_fn(0x0042_0190));
    assert!(!is_screen_effect_fn(0x0043_1540));
}
