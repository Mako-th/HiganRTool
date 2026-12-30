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

#[cfg(dev_assets)]
#[test]
fn game_font_and_stream0_addresses_appear_in_the_design() {
    use super::tests::section;
    const DESIGN: &str = include_str!("../../../../docs/Design_Architecture.md");
    let name = std::str::from_utf8(ASCII_ANM_NAME)
        .unwrap()
        .strip_suffix('\0')
        .expect("NUL で終わる");
    section(
        DESIGN,
        "ascii.anm の字の絵にする」の節）",
        &["\n"],
        &[
            format!("（= `0x{ASCII_ANM_LOADED_PTR:X}`）"),
            format!(
                "`L == [0x{ANM_MANAGER_PTR:X}] + 0x{:X}`",
                ANM_LOADED_STRIDE * ASCII_ANM_INDEX + ANM_LOADED_START
            ),
            format!("番号 {ASCII_ANM_INDEX} × 0x{ANM_LOADED_STRIDE:X} + 0x{ANM_LOADED_START:X}"),
            format!("`[L+{LOADED_FILE}]` ≠ 0"),
            format!("`[L+0x{LOADED_PROGRESS:X}]` = 0"),
            format!("`L+0x{LOADED_NAME:X}` が `\"{name}\"`"),
            format!(
                "`[L+0x{LOADED_SPRITES:02X}]` の `c − 0x{SPRITE_CHAR_BASE:X}` 番（0x{SPRITE_STRIDE:X} バイトずつ"
            ),
            format!("`+{SPRITE_TEXTURE}` = IDirect3DTexture8*"),
            format!("`+{SPRITE_X0}`〜`+0x{SPRITE_Y1:X}` = 画素の x0・y0・x1・y1"),
            format!("`+0x{SPRITE_TEX_H:X}` / `+0x{SPRITE_TEX_W:X}` = テクスチャの高さ / 幅"),
            format!("`+0x{SPRITE_H:X}` / `+0x{SPRITE_W:X}` = 画面に描く高さ / 幅"),
            format!("vtable `+0x{TEX_GETLEVELDESC_SLOT:X}`"),
        ],
    );
    section(
        DESIGN,
        "- 頂点の形の覚え `[AnmManager+",
        &["\n"],
        &[
            format!("0x{ANM_VTX_FORMAT:X}]`: {ANM_VTX_FORMAT_QUAD_VB} でなければ"),
            format!("0 番に `[AnmManager+0x{ANM_QUAD_VB:X}]`、stride 0x{ANM_QUAD_VB_STRIDE:X}"),
        ],
    );
}
