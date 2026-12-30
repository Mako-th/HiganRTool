//! ゲームの文字（ascii.anm）のアドレスの検査（花映塚は使わない）。
use super::*;

#[test]
fn game_font_fields_do_not_overlap() {
    let fields = [
        SPRITE_TEXTURE,
        SPRITE_X0,
        SPRITE_Y0,
        SPRITE_X1,
        SPRITE_Y1,
        SPRITE_TEX_H,
        SPRITE_TEX_W,
        SPRITE_H,
        SPRITE_W,
    ];
    for (i, &a) in fields.iter().enumerate() {
        assert!(a % 4 == 0 && a + 4 <= SPRITE_STRIDE, "{a:#X}");
        assert!(fields[i + 1..].iter().all(|&b| a != b), "{a:#X} が重なる");
    }
    // 矩形の4つは続けて並ぶ。
    assert_eq!(
        [SPRITE_Y0, SPRITE_X1, SPRITE_Y1],
        [SPRITE_X0 + 4, SPRITE_X0 + 8, SPRITE_X0 + 12]
    );
    assert!(
        [SURFACE_DESC_FORMAT, SURFACE_DESC_WIDTH, SURFACE_DESC_HEIGHT]
            .iter()
            .all(|&i| i < 8)
    );
}
