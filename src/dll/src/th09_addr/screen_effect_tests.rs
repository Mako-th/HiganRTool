//! ScreenEffectの種類の表の検査。花映塚は使わない。
use super::*;

#[test]
fn screen_effect_kinds_have_distinct_update_and_draw() {
    for (i, k) in SCREEN_EFFECT_KINDS.iter().enumerate() {
        assert_eq!(usize::from(k.kind), i, "種類の並び");
    }
    let draw = |kind: usize| SCREEN_EFFECT_KINDS[kind].draw;
    assert_eq!(draw(0), draw(4), "種類 0 と 4 は同じ描画");
    assert_eq!((draw(1), draw(7)), (0, 0), "種類 1 と 7 は描画なし");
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
