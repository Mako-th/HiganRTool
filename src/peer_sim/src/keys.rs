//! peer_simが使う使い捨ての鍵の種を作る。鍵の交換と暗号化は`higanr_core::seal`。
//! - `fresh_seed`: 走るたびに違う種。対戦・観戦者・観戦者へ配信する側の既定
//! - `spectate_host_seed`: 秘密の乱数とsessionから決まる固定の種。観戦用のコードを使わない検査（`--watch --peer`・loopbackの検査）だけで使う
//!
//! 固定の種で起動し直してはいけない。同じ鍵のまま通し番号が0に戻り、同じ観戦者との間で暗号のnonceが重なる。

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

use higanr_core::auth::{AuthKey, Secret};
use higanr_core::seal::{Ephemeral, KeySeed, PUBLIC_LEN};

/// 走るたびに違う種。unsafeもWin32も使わないのでstdの`RandomState`から作る。
/// DLLが使うOSの乱数より弱いが、検査の相手役なのでこれでよい。
pub fn fresh_seed() -> KeySeed {
    let mut out = [0u8; 32];
    for (i, chunk) in out.chunks_mut(8).enumerate() {
        let mut h = RandomState::new().build_hasher();
        h.write_usize(i);
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        for (d, s) in chunk.iter_mut().zip(h.finish().to_le_bytes()) {
            *d = s;
        }
    }
    KeySeed(out)
}

/// 観戦者へ配信する側の固定の種。観戦用の秘密の乱数とsessionの鍵で2つの固定の文字列にタグ（16 B）を付けて並べる。
pub fn spectate_host_seed(secret: &Secret, session_id: u32) -> KeySeed {
    let k = AuthKey::derive(secret, session_id);
    let mut out = [0u8; 32];
    out[..16].copy_from_slice(&k.tag(b"peer_sim spectate host seed 1"));
    out[16..].copy_from_slice(&k.tag(b"peer_sim spectate host seed 2"));
    KeySeed(out)
}

/// 固定の種の公開鍵。観戦用のコードを使わない観戦者がホストの公開鍵として使う。
pub fn spectate_host_public(secret: &Secret, session_id: u32) -> [u8; PUBLIC_LEN] {
    Ephemeral::from_seed(&spectate_host_seed(secret, session_id)).public()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_seeds_differ_and_the_fixed_spectate_host_seed_is_fixed_per_code() {
        assert_ne!(fresh_seed(), fresh_seed());
        let s = Secret([1; 16]);
        assert_eq!(spectate_host_seed(&s, 7), spectate_host_seed(&s, 7));
        assert_ne!(spectate_host_seed(&s, 7), spectate_host_seed(&s, 8));
        assert_ne!(
            spectate_host_seed(&s, 7),
            spectate_host_seed(&Secret([2; 16]), 7)
        );
        assert_eq!(
            spectate_host_public(&s, 7),
            Ephemeral::from_seed(&spectate_host_seed(&s, 7)).public()
        );
    }
}
