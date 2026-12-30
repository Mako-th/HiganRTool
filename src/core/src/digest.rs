//! 状態のダイジェスト。FNV-1a（64ビット）を8バイトのワードごとに回し、最後に長さを混ぜる。
//! 1バイトずつ回すより掛け算が1/8で済む。値は普通のFNV-1aとは違う。
//! 確保もパニックもしない。

/// FNV-1a 64ビットの初期値（offset basis）。
pub const FNV_BASIS: u64 = 0xCBF2_9CE4_8422_2325;
/// FNV-1a 64ビットの掛ける数。
pub const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;

pub const DIGEST_INIT: u64 = FNV_BASIS;

/// `h`に`bytes`を混ぜたダイジェストを返す。最初の`h`は`DIGEST_INIT`。
/// 呼ぶたびに長さも混ぜるので同じデータでも分けて渡すと1回で渡したときと違う値になる。
pub fn digest_continue(h: u64, bytes: &[u8]) -> u64 {
    let mut h = h;
    let (words, rest) = bytes.as_chunks::<8>();
    for w in words {
        h ^= u64::from_le_bytes(*w);
        h = h.wrapping_mul(FNV_PRIME);
    }
    for &b in rest {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    // 長さを混ぜないと0が8バイト続くデータと0が1バイトのデータが同じ値になる。
    h ^= bytes.len() as u64;
    h.wrapping_mul(FNV_PRIME)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(bytes: &[u8]) -> u64 {
        digest_continue(DIGEST_INIT, bytes)
    }

    #[test]
    fn digest_sees_every_byte_and_the_length() {
        let base: Vec<u8> = (0..37u32).map(|i| (i * 7) as u8).collect();
        let d0 = digest(&base);
        assert_eq!(digest(&base.clone()), d0);
        for i in 0..base.len() {
            for bit in [0x01u8, 0x80] {
                let mut x = base.clone();
                x[i] ^= bit;
                assert_ne!(digest(&x), d0, "位置 {i} のビット {bit:#x}");
            }
        }
        let mut longer = base.clone();
        longer.push(0);
        assert_ne!(digest(&longer), d0);
        assert_ne!(digest(&[]), digest(&[0]));
        assert_ne!(digest(&[0u8; 8]), digest(&[0u8; 16]));
    }

    #[test]
    fn continue_depends_on_order() {
        let a = [1u8, 2, 3];
        let b = [4u8, 5];
        let ab = digest_continue(digest(&a), &b);
        let ba = digest_continue(digest(&b), &a);
        assert_ne!(ab, ba);
        assert_ne!(ab, digest(&b));
    }
}
