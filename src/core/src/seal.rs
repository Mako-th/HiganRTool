//! 通信の暗号化。使い捨ての鍵の交換とメッセージの暗号化（AEAD）をここにまとめる。
//! 暗号は自作しない。`x25519-dalek`（BSD-3-Clause）・`chacha20poly1305`・`hkdf`（RustCrypto。MIT OR Apache-2.0）を呼ぶ。
//!
//! 流れ:
//! 1. 使い捨てのX25519の鍵（[`Ephemeral`]）を作り、公開鍵を相手と交換する
//! 2. 交換した鍵と接続コードの秘密の乱数から`HKDF-SHA256`で向きごとの鍵（[`DirKeys`]）を作る
//! 3. 送る側は[`Sealer`]で暗号化し、受ける側は[`Opener`]で復号する
//!
//! 同じ鍵で同じnonceを2回使わない。使うとChaCha20-Poly1305は平文のXORと認証の鍵が漏れる（RFC 8439 §4）。
//! nonceは次の2つから作る:
//! - 送信元の印（[`Sender`]）: 送るスレッドごとに固定する
//! - 通し番号（[`Seq`]）: 送信元ごとに0から1ずつ増やす。鍵と同じかそれより長い寿命のものに持たせ、0に戻さない。2^56（[`SEQ_LIMIT`]）に着いたら送らない
//!
//! 暗号化と復号はゲームのスレッドと受信スレッドで1通ごとに呼ぶので確保しない。
//! `chacha20poly1305`はその場で暗号化するインターフェース（`AeadInOut`）だけを使い、既定の機能（alloc）は切ってある。
//! `Seq`を`Arc`で共有しないのも同じ理由。セッションを作り直すたびにゲームのスレッドで確保と解放が起きる。

use std::sync::atomic::{AtomicU64, Ordering};

use chacha20poly1305::{AeadInOut, ChaCha20Poly1305, Key, KeyInit, Nonce, Tag};
use hkdf::Hkdf;
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};

use crate::auth::AuthKey;

pub const SEED_LEN: usize = 32;
pub const PUBLIC_LEN: usize = 32;
/// nonceのフィールドの長さ（B）。送信元の印1 B + 通し番号7 B。
pub const NONCE_FIELD_LEN: usize = 8;
pub const SEAL_TAG_LEN: usize = 16;
/// 暗号化したメッセージが本文の外に足す長さ（B）。HMACのタグ（16 B）だけを付けるメッセージより8 B長い。
pub const SEAL_OVERHEAD: usize = NONCE_FIELD_LEN + SEAL_TAG_LEN;
/// 通し番号の上限（7 Bに収まる数の個数）。
pub const SEQ_LIMIT: u64 = 1 << 56;
/// HKDFのinfoの先頭。鍵の作り方のバージョンなのでプロトコルのバージョンを上げても変えない。
pub const KEYS_LABEL: &[u8] = b"HGRT v5 keys";

/// 使い捨ての鍵の種。呼び手がOSの乱数で作る。`Debug`では中身を出さない。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct KeySeed(pub [u8; SEED_LEN]);

impl std::fmt::Debug for KeySeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeySeed(..)")
    }
}

/// 送信元の印。同じ鍵で送る送信元どうしが違う印を持てば通し番号が同じでもnonceは重ならない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Sender {
    /// ゲームのスレッドの対戦の接続のセッション（`link::Link`と`link::Connected`。同じ通し番号を共有する）。
    Link = 0,
    /// 受信スレッドのPONGの応答役（IPv4・IPv6の受信スレッドが同じ通し番号を共有する）。
    Pong = 1,
    /// 観戦の配信側（観戦者の全員へ同じ通し番号で送る）。
    SpectateHost = 2,
    /// 観戦者（`spectate::Watcher`）。
    Spectator = 3,
}

impl Sender {
    pub fn from_u8(v: u8) -> Option<Sender> {
        match v {
            0 => Some(Sender::Link),
            1 => Some(Sender::Pong),
            2 => Some(Sender::SpectateHost),
            3 => Some(Sender::Spectator),
            _ => None,
        }
    }
}

/// 使い捨ての鍵（秘密鍵と公開鍵）。`Debug`では中身を出さない。捨てると秘密鍵はメモリから消える（`zeroize`）。
#[derive(Clone)]
pub struct Ephemeral {
    secret: StaticSecret,
    public: [u8; PUBLIC_LEN],
}

impl std::fmt::Debug for Ephemeral {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Ephemeral(..)")
    }
}

impl Ephemeral {
    /// 種から作る。X25519の秘密鍵は種そのもの（クランプはcrateが計算時にする）。
    /// 公開鍵の計算は接続ごとに1回。
    pub fn from_seed(seed: &KeySeed) -> Ephemeral {
        let secret = StaticSecret::from(seed.0);
        let public = PublicKey::from(&secret).to_bytes();
        Ephemeral { secret, public }
    }

    /// 公開鍵（HELLO / HELLO_ACK・観戦用のコード・JOINに載せる）。
    pub fn public(&self) -> [u8; PUBLIC_LEN] {
        self.public
    }

    /// 相手の公開鍵`peer`から向きごとの鍵を作る。
    /// - `i_am_first`: 2つの公開鍵を並べるとき自分を先にするかどうか。両者で逆の値にすると同じ鍵になる。対戦ではrole_nonceの大きい側、観戦では配信する側がtrue
    /// - `k`: 接続コードの秘密の乱数とsessionから作ったK（HKDFのsalt）
    ///
    /// 相手の公開鍵が弱い点（共有の値が0になる）なら`None`。来るのは壊れた相手からだけなのでその相手とは暗号化した通信をしない。
    pub fn dir_keys(
        &self,
        peer: &[u8; PUBLIC_LEN],
        i_am_first: bool,
        session_id: u32,
        k: &AuthKey,
    ) -> Option<DirKeys> {
        let shared = self.secret.diffie_hellman(&PublicKey::from(*peer));
        if !shared.was_contributory() {
            return None;
        }
        let (first, second) = if i_am_first {
            (&self.public, peer)
        } else {
            (peer, &self.public)
        };
        let mix = crate::update::key_mix();
        let okm = expand_keys(
            shared.as_bytes(),
            k.k(),
            session_id,
            first,
            second,
            mix.as_ref(),
        );
        let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
        a.copy_from_slice(okm.get(..32)?);
        b.copy_from_slice(okm.get(32..64)?);
        Some(if i_am_first {
            DirKeys { tx: a, rx: b }
        } else {
            DirKeys { tx: b, rx: a }
        })
    }
}

/// HKDF-SHA256で64 Bを作る。前半32 Bは公開鍵を先に並べた側が送る鍵、後半32 Bはもう片方が送る鍵。
/// `mix`は配布のビルドが混ぜる自分のDLLのファイルのハッシュ（`update::key_mix`）。DLLが違う相手とは鍵が合わなくなる。`None`なら何も混ぜない。
/// 関数を分けたのはcrateの外で計算した値と検査で比べるため。
fn expand_keys(
    shared: &[u8; 32],
    salt: &[u8; 32],
    session_id: u32,
    first: &[u8; PUBLIC_LEN],
    second: &[u8; PUBLIC_LEN],
    mix: Option<&[u8; 32]>,
) -> [u8; 64] {
    let hk = Hkdf::<Sha256>::new(Some(salt), shared);
    let mut okm = [0u8; 64];
    let mix: &[u8] = mix.map_or(&[], |m| m);
    // 64 BはHKDFの上限（255 × 32 B）より短いので失敗しない。戻り値は見ない。
    let _ = hk.expand_multi_info(
        &[KEYS_LABEL, &session_id.to_le_bytes(), first, second, mix],
        &mut okm,
    );
    okm
}

/// 向きごとの鍵2本（送る向き`tx`・受ける向き`rx`）。`Debug`では中身を出さない。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DirKeys {
    tx: [u8; 32],
    rx: [u8; 32],
}

impl std::fmt::Debug for DirKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DirKeys(..)")
    }
}

impl DirKeys {
    /// 鍵の交換をせずに鍵を直接決める。検査の2台のモデル（`testnet.rs`）が使う。
    pub fn from_raw(tx: [u8; 32], rx: [u8; 32]) -> DirKeys {
        DirKeys { tx, rx }
    }

    /// 相手から見た鍵（送信用と受信用を入れ替える）。検査のモデルが片側の鍵から相手の鍵を作るときに使う。
    pub fn swapped(&self) -> DirKeys {
        DirKeys {
            tx: self.rx,
            rx: self.tx,
        }
    }

    pub fn opener(&self) -> Opener {
        Opener { key: self.rx }
    }

    /// 送信用の鍵で暗号化する側を作る。通し番号は暗号化するたびに渡す。
    pub fn sealer(&self, sender: Sender) -> Sealer {
        Sealer {
            key: self.tx,
            sender,
        }
    }
}

/// 通し番号。送信元ごとに1つ持つ。
/// `Clone`は付けない。コピーした2つが同じ番号を出すとnonceが重なるため。同じ印で複数のスレッドが送るとき（PONGの応答役）は参照で共有する。
#[derive(Default)]
pub struct Seq(AtomicU64);

impl std::fmt::Debug for Seq {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Seq({})", self.next())
    }
}

impl Seq {
    /// 0から数える新しい通し番号（確保しない。`static`にも持てる）。
    pub const fn new() -> Seq {
        Seq(AtomicU64::new(0))
    }

    /// 検査で上限の近くの番号から始めるため。
    #[cfg(test)]
    pub(crate) fn at(v: u64) -> Seq {
        Seq(AtomicU64::new(v))
    }

    /// 次に取る番号。見るだけで番号は進めない。
    pub fn next(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    /// 番号を1つ取って進める。[`SEQ_LIMIT`]に着いていたら`None`。番号が重ならないことだけが要るのでRelaxedで足りる。
    fn take(&self) -> Option<u64> {
        let v = self.0.fetch_add(1, Ordering::Relaxed);
        (v < SEQ_LIMIT).then_some(v)
    }
}

/// 送信の暗号化（鍵と送信元の印）。通し番号は持たない。`Debug`では鍵を出さない。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Sealer {
    key: [u8; 32],
    sender: Sender,
}

impl std::fmt::Debug for Sealer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Sealer({:?})", self.sender)
    }
}

impl Sealer {
    pub fn sender(&self) -> Sender {
        self.sender
    }

    /// `body`をその場で暗号化して（nonceのフィールド, タグ）を返す。
    /// `aad`はヘッダ12 B。暗号化はしないが、途中で書き換えられると相手の復号が失敗する。
    /// 番号を使い切っていたら`None`。そのとき`body`は変えない。
    pub(crate) fn seal(
        &self,
        seq: &Seq,
        aad: &[u8],
        body: &mut [u8],
    ) -> Option<([u8; NONCE_FIELD_LEN], [u8; SEAL_TAG_LEN])> {
        let seq = seq.take()?;
        let field = nonce_field(self.sender as u8, seq);
        let tag = aead_seal(&self.key, &nonce_of(&field), aad, body)?;
        Some((field, tag))
    }
}

/// 受信の復号。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Opener {
    key: [u8; 32],
}

impl std::fmt::Debug for Opener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Opener(..)")
    }
}

impl Opener {
    /// `body`（暗号文）をその場で復号する。戻り値: タグが合ったかどうか。falseなら`body`の中身を使わない。
    pub(crate) fn open(
        &self,
        aad: &[u8],
        field: &[u8; NONCE_FIELD_LEN],
        body: &mut [u8],
        tag: &[u8; SEAL_TAG_LEN],
    ) -> bool {
        aead_open(&self.key, &nonce_of(field), aad, body, tag)
    }
}

/// メッセージに載せるnonceのフィールド。送信元の印1 B + 通し番号の下位7 B（LE）。
pub(crate) fn nonce_field(sender: u8, seq: u64) -> [u8; NONCE_FIELD_LEN] {
    let s = seq.to_le_bytes();
    [sender, s[0], s[1], s[2], s[3], s[4], s[5], s[6]]
}

pub fn read_nonce_field(field: &[u8; NONCE_FIELD_LEN]) -> (u8, u64) {
    let mut s = [0u8; 8];
    for (d, b) in s.iter_mut().zip(field.iter().skip(1)) {
        *d = *b;
    }
    (field[0], u64::from_le_bytes(s))
}

/// AEADの nonce（12 B）= 0 の4 B ‖ nonce のフィールド。
fn nonce_of(field: &[u8; NONCE_FIELD_LEN]) -> [u8; 12] {
    let mut n = [0u8; 12];
    for (d, s) in n.iter_mut().skip(4).zip(field.iter()) {
        *d = *s;
    }
    n
}

/// ChaCha20-Poly1305でその場で暗号化する。RFC 8439のサンプルと比べられるようnonceの作り方と分けた。
fn aead_seal(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    body: &mut [u8],
) -> Option<[u8; SEAL_TAG_LEN]> {
    let cipher = ChaCha20Poly1305::new(&Key::from(*key));
    let tag: Tag = cipher
        .encrypt_inout_detached(&Nonce::from(*nonce), aad, body.into())
        .ok()?;
    let mut out = [0u8; SEAL_TAG_LEN];
    for (d, s) in out.iter_mut().zip(tag.iter()) {
        *d = *s;
    }
    Some(out)
}

fn aead_open(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    body: &mut [u8],
    tag: &[u8; SEAL_TAG_LEN],
) -> bool {
    let cipher = ChaCha20Poly1305::new(&Key::from(*key));
    cipher
        .decrypt_inout_detached(&Nonce::from(*nonce), aad, body.into(), &Tag::from(*tag))
        .is_ok()
}

#[cfg(test)]
pub(crate) mod tests {
    //! 期待値はcrateの外で作った。
    //! - RFC 7748 §6.1・RFC 5869のTest Case 1・RFC 8439 §2.8.2のサンプル
    //! - Python 3の`cryptography`と標準の`hmac`で計算したHGRTの鍵
    use super::*;
    use crate::auth::Secret;

    pub(crate) fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    pub(crate) fn arr32(s: &str) -> [u8; 32] {
        let v = hex(s);
        let mut a = [0u8; 32];
        a.copy_from_slice(&v);
        a
    }

    /// RFC 7748 §6.1のAliceとBobの秘密鍵。
    pub(crate) const ALICE: &str =
        "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a";
    pub(crate) const BOB: &str = "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb";

    #[test]
    fn x25519_matches_rfc7748() {
        let a = Ephemeral::from_seed(&KeySeed(arr32(ALICE)));
        let b = Ephemeral::from_seed(&KeySeed(arr32(BOB)));
        assert_eq!(
            a.public().to_vec(),
            hex("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a")
        );
        assert_eq!(
            b.public().to_vec(),
            hex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f")
        );
        let shared = a.secret.diffie_hellman(&PublicKey::from(b.public()));
        assert_eq!(
            shared.as_bytes().to_vec(),
            hex("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742")
        );
    }

    #[test]
    fn hkdf_matches_rfc5869() {
        let hk = Hkdf::<Sha256>::new(Some(&hex("000102030405060708090a0b0c")), &[0x0b; 22]);
        let mut okm = [0u8; 42];
        hk.expand_multi_info(&[&hex("f0f1f2f3f4"), &hex("f5f6f7f8f9")], &mut okm)
            .unwrap();
        assert_eq!(
            okm.to_vec(),
            hex(
                "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
            )
        );
    }

    #[test]
    fn chacha20poly1305_matches_rfc8439() {
        let key = arr32("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f");
        let mut nonce = [0u8; 12];
        nonce.copy_from_slice(&hex("070000004041424344454647"));
        let aad = hex("50515253c0c1c2c3c4c5c6c7");
        let plain = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let mut body = plain.to_vec();
        let tag = aead_seal(&key, &nonce, &aad, &mut body).unwrap();
        assert_eq!(&body[..16], &hex("d31a8d34648e60db7b86afbc53ef7ec2")[..]);
        assert_eq!(tag.to_vec(), hex("1ae10b594f09e26a7e902ecbd0600691"));
        let mut back = body.clone();
        assert!(aead_open(&key, &nonce, &aad, &mut back, &tag));
        assert_eq!(&back[..], &plain[..]);
        let mut aad2 = aad.clone();
        aad2[0] ^= 1;
        let mut back = body.clone();
        assert!(!aead_open(&key, &nonce, &aad2, &mut back, &tag));
    }

    /// HGRTの鍵の期待値（Python 3の`cryptography`と標準の`hmac`で計算）。
    /// 秘密の乱数は00 01 … 0f、session 0x11223344（Kは`auth.rs`の`K_GOLDEN`）、公開鍵はAliceを先に並べる。
    pub(crate) const OKM_GOLDEN: &str = "a214f2218b0ed79e233e9d33ea6313cc0f1b9331319bab495e637b4bf968edb2\
        9f0d189db2c6386bb21403da6623ae2bd5ffc41a30ba575e4134243152c0ee9b";

    #[test]
    fn direction_keys_match_values_computed_outside_and_mesh() {
        let k = AuthKey::derive(&crate::auth::tests::golden_secret(), 0x1122_3344);
        let a = Ephemeral::from_seed(&KeySeed(arr32(ALICE)));
        let b = Ephemeral::from_seed(&KeySeed(arr32(BOB)));
        let ka = a.dir_keys(&b.public(), true, 0x1122_3344, &k).unwrap();
        let kb = b.dir_keys(&a.public(), false, 0x1122_3344, &k).unwrap();
        let okm = hex(&OKM_GOLDEN.replace(' ', ""));
        assert_eq!(ka.tx.to_vec(), okm[..32].to_vec(), "前 → 後ろ");
        assert_eq!(ka.rx.to_vec(), okm[32..].to_vec(), "後ろ → 前");
        assert_eq!(ka.tx, kb.rx);
        assert_eq!(ka.rx, kb.tx);
        assert_ne!(ka.tx, ka.rx, "向きの鍵が 1 本");
        let k2 = AuthKey::derive(&crate::auth::tests::golden_secret(), 0x1122_3345);
        assert_ne!(a.dir_keys(&b.public(), true, 0x1122_3345, &k2).unwrap(), ka);
        let k3 = AuthKey::derive(&Secret([9; 16]), 0x1122_3344);
        assert_ne!(a.dir_keys(&b.public(), true, 0x1122_3344, &k3).unwrap(), ka);
    }

    #[test]
    fn a_different_dll_digest_gives_different_keys_and_none_keeps_the_golden() {
        let (shared, salt) = ([3u8; 32], [4u8; 32]);
        let (first, second) = (arr32(ALICE), arr32(BOB));
        let keys = |mix: Option<&[u8; 32]>| expand_keys(&shared, &salt, 7, &first, &second, mix);
        let (a, mut b) = ([0x11u8; 32], [0x11u8; 32]);
        b[31] ^= 1;
        assert_eq!(keys(Some(&a)), keys(Some(&a)));
        assert_ne!(keys(Some(&a)), keys(Some(&b)), "末尾の 1 ビット");
        assert_ne!(keys(Some(&a)), keys(None));
        assert_ne!(keys(Some(&a))[..32], keys(Some(&b))[..32], "前 → 後ろ");
        assert_ne!(keys(Some(&a))[32..], keys(Some(&b))[32..], "後ろ → 前");
    }

    #[test]
    fn weak_public_keys_make_no_keys() {
        let k = AuthKey::derive(&Secret([1; 16]), 7);
        let a = Ephemeral::from_seed(&KeySeed(arr32(ALICE)));
        let mut one = [0u8; 32];
        one[0] = 1;
        for weak in [[0u8; 32], one] {
            assert_eq!(a.dir_keys(&weak, true, 7, &k), None);
        }
        let b = Ephemeral::from_seed(&KeySeed(arr32(BOB)));
        assert!(a.dir_keys(&b.public(), true, 7, &k).is_some());
    }

    #[test]
    fn seq_is_shared_by_reference_and_stops_at_the_limit() {
        static S: Seq = Seq::new();
        let got: Vec<u64> = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..2)
                .map(|_| sc.spawn(|| (0..1_000).filter_map(|_| S.take()).collect::<Vec<_>>()))
                .collect();
            hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
        });
        let mut sorted = got.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), 2_000, "2 本のスレッドが同じ番号を取った");
        assert_eq!(S.next(), 2_000);
        let s = Seq::at(SEQ_LIMIT - 1);
        assert_eq!(s.take(), Some(SEQ_LIMIT - 1));
        assert_eq!(s.take(), None);
        assert_eq!(s.take(), None);
        let f = nonce_field(2, 0x0011_2233_4455_6677);
        assert_eq!(f, [2, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]);
        assert_eq!(read_nonce_field(&f), (2, 0x0011_2233_4455_6677));
        assert_eq!(format!("{:?}", KeySeed([7; 32])), "KeySeed(..)");
    }

    #[test]
    #[ignore = "所要を測るだけ。手で --release --ignored --nocapture で走らせる"]
    fn measure_seal_cost_per_datagram() {
        use crate::wire::{self, Input, MAX_DATAGRAM, MAX_WORDS, Message};
        const SID: u32 = 0x1122_3344;
        let k = AuthKey::derive(&Secret([0x42; 16]), SID);
        let a = Ephemeral::from_seed(&KeySeed(arr32(ALICE)));
        let b = Ephemeral::from_seed(&KeySeed(arr32(BOB)));
        let ka = a.dir_keys(&b.public(), true, SID, &k).unwrap();
        let kb = b.dir_keys(&a.public(), false, SID, &k).unwrap();
        let mut words = [0u16; MAX_WORDS];
        for (i, w) in words.iter_mut().enumerate() {
            *w = (i as u16).wrapping_mul(0x9E37);
        }
        let msgs = [
            (
                "INPUT 32 語",
                Message::Input(Input {
                    seg: 1,
                    ack: 2,
                    base: 3,
                    lat: None,
                    stamp: crate::wire::Stamp::NONE,
                    count: MAX_WORDS as u8,
                    words,
                }),
            ),
            ("PING", Message::Ping { send_time: 60_000 }),
        ];
        let seq = Seq::new();
        let sealer = ka.sealer(Sender::Link);
        let opener = kb.opener();
        let n = 200_000u32;
        for (what, m) in &msgs {
            let mut buf = [0u8; MAX_DATAGRAM];
            let t0 = std::time::Instant::now();
            let mut len = 0;
            for _ in 0..n {
                len = wire::seal(&sealer, &seq, SID, std::hint::black_box(m), &mut buf).unwrap();
            }
            let seal_ns = t0.elapsed().as_nanos() / u128::from(n);
            let bytes = buf[..len].to_vec();
            let t0 = std::time::Instant::now();
            let mut ok = 0u32;
            for _ in 0..n {
                ok += u32::from(
                    wire::decode(&k, Some(&opener), std::hint::black_box(&bytes)).is_ok(),
                );
            }
            let open_ns = t0.elapsed().as_nanos() / u128::from(n);
            let plain: Vec<u8> = bytes[..len - SEAL_OVERHEAD].to_vec();
            let t0 = std::time::Instant::now();
            let mut acc = 0u8;
            for _ in 0..n {
                acc ^= k.tag(std::hint::black_box(&plain))[0];
            }
            let tag_ns = t0.elapsed().as_nanos() / u128::from(n);
            let tag = k.tag(&plain);
            let t0 = std::time::Instant::now();
            let mut vok = 0u32;
            for _ in 0..n {
                vok += u32::from(k.verify(std::hint::black_box(&plain), &tag));
            }
            let verify_ns = t0.elapsed().as_nanos() / u128::from(n);
            println!(
                "{what}（封じて {len} B）: 封じる {seal_ns} ns / 開く {open_ns} ns ‖ バージョン 4 の HMAC（{} B に）: タグ {tag_ns} ns / 比べ {verify_ns} ns（各 {n} 回の平均。{acc}）",
                plain.len()
            );
            assert_eq!((ok, vok), (n, n));
            assert!(seal_ns < 1_000_000 && open_ns < 1_000_000);
        }
        let m = 2_000u32;
        let t0 = std::time::Instant::now();
        for i in 0..m {
            let mut seed = arr32(ALICE);
            seed[0] = i as u8;
            seed[1] = (i >> 8) as u8;
            let e = Ephemeral::from_seed(&KeySeed(seed));
            std::hint::black_box(e.dir_keys(&b.public(), true, SID, &k));
        }
        println!(
            "鍵の交換: {} ns（公開鍵の計算 ＋ 向きごとの鍵。{m} 回の平均。接続ごとに 1 回）",
            t0.elapsed().as_nanos() / u128::from(m)
        );
    }
}
