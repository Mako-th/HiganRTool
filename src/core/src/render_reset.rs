//! rollback用の状態のコピーを直してカットインの赤い点滅を防ぐ。
//! 花映塚には更新が毎tick値を入れ、描画が使ってから消すフィールドがある（Stageの背景に掛ける色`+0x642C`）。
//! rollbackの進め直しは描画をしない。その途中で取ったコピーには消す前の値が残る。巻き戻すたびにその値が戻り、描画が色を掛け続けてしまう。
//! そこでコピーを取るたびにコピーの中のそのフィールドだけを描画の後の値に置き換える。ゲームのメモリには書かない。
//!
//! フィールドの表はDLLの`th09_addr::RENDER_RESETS`が持つ。
//! ゲームのスレッドで呼ぶので確保もパニックもしない。

/// 置き換えるフィールド1つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field<'a> {
    /// ブロックの先頭からの位置（バイト）。
    pub off: u32,
    /// 描画の後の値。この長さだけ置き換える。
    pub after: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// 長さが0。何も置き換えないのに直したように見えるので断る。
    Empty { index: usize },
    /// ブロックの外へはみ出すか、位置の計算が溢れる。
    OutOfBlock {
        index: usize,
        off: u32,
        len: usize,
        block_len: usize,
    },
}

/// 全部のフィールドが長さ`block_len`のブロックに収まるかを調べる。表を組むときと置き換える前に呼ぶ。
pub fn check(block_len: usize, fields: &[Field<'_>]) -> Result<(), Refused> {
    for (index, f) in fields.iter().enumerate() {
        if f.after.is_empty() {
            return Err(Refused::Empty { index });
        }
        let end = usize::try_from(f.off)
            .ok()
            .and_then(|o| o.checked_add(f.after.len()));
        if end.is_none_or(|e| e > block_len) {
            return Err(Refused::OutOfBlock {
                index,
                off: f.off,
                len: f.after.len(),
                block_len,
            });
        }
    }
    Ok(())
}

/// ブロックの中のフィールドを描画の後の値に置き換える。1つでもブロックに収まらなければ何も書かずに`Err`。
/// 戻り値: 元の値が違っていたフィールドの数。画面の差し替えの後に取ったコピーでは0になる
pub fn apply(block: &mut [u8], fields: &[Field<'_>]) -> Result<u32, Refused> {
    check(block.len(), fields)?;
    let mut changed = 0u32;
    for f in fields {
        // 範囲は`check`が調べてある。添字だとパニックしうるので`get_mut`を使う。
        let start = f.off as usize;
        let Some(dst) = block.get_mut(start..start + f.after.len()) else {
            continue;
        };
        if dst != f.after {
            changed = changed.saturating_add(1);
            dst.copy_from_slice(f.after);
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// どのバイトも位置で決まる別の値（0埋めだと「元から0」と「書いた0」が見分けられない）。
    fn block(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(7).wrapping_add(1))
            .collect()
    }

    #[test]
    fn only_the_fields_change_and_a_second_pass_changes_nothing() {
        let mut b = block(64);
        let before = b.clone();
        let after_a = [0x80, 0x80, 0x80, 0x00];
        let after_b = [0x11, 0x22];
        let t = [
            Field {
                off: 0x10,
                after: &after_a,
            },
            Field {
                off: 0x31,
                after: &after_b,
            },
        ];
        assert_eq!(apply(&mut b, &t), Ok(2));
        assert_eq!(&b[0x10..0x14], &after_a);
        assert_eq!(&b[0x31..0x33], &after_b);
        for (i, (x, y)) in b.iter().zip(before.iter()).enumerate() {
            if !(0x10..0x14).contains(&i) && !(0x31..0x33).contains(&i) {
                assert_eq!(x, y, "欄の外の {i:#X} が変わった");
            }
        }
        let once = b.clone();
        assert_eq!(apply(&mut b, &t), Ok(0));
        assert_eq!(b, once);
    }

    #[test]
    fn a_field_crossing_the_block_end_is_refused_without_writing() {
        let after = [0xAA, 0xBB, 0xCC, 0xDD];
        let ok = Field {
            off: 0,
            after: &after,
        };
        let edge = Field {
            off: 60,
            after: &after,
        };
        let mut b = block(64);
        assert_eq!(apply(&mut b, &[ok, edge]), Ok(2));
        // 1バイトはみ出す欄が後ろにあると、前の欄も書かない。
        let cross = Field {
            off: 61,
            after: &after,
        };
        let mut b = block(64);
        let before = b.clone();
        assert_eq!(
            apply(&mut b, &[ok, cross]),
            Err(Refused::OutOfBlock {
                index: 1,
                off: 61,
                len: 4,
                block_len: 64
            })
        );
        assert_eq!(b, before, "断ったのに書いた");
        // アドレスの溢れ（u32::MAX + 4）もパニックせず断る。
        let huge = Field {
            off: u32::MAX,
            after: &after,
        };
        assert!(matches!(
            apply(&mut b, &[huge]),
            Err(Refused::OutOfBlock { index: 0, .. })
        ));
        let empty = Field { off: 0, after: &[] };
        assert_eq!(apply(&mut b, &[empty]), Err(Refused::Empty { index: 0 }));
        assert_eq!(b, before);
    }

    #[test]
    fn an_empty_table_touches_nothing() {
        let mut b = block(16);
        let before = b.clone();
        assert_eq!(apply(&mut b, &[]), Ok(0));
        assert_eq!(b, before);
        assert_eq!(check(0, &[]), Ok(()));
    }
}
