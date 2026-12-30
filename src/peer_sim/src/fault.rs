//! 通信をわざと壊す。送るパケットを落とす・遅らせる・重ねる。seedが同じなら同じ壊れ方になる。
//! 受ける側では壊さない。受けた後の扱いを本物と同じにするため。例外は`claim_ver`だけ。
//!
//! 壊し方（`FaultConfig`）:
//! - 割合（`drop_pct`・`delay_pct`・`dup_pct`）: 1通ごとに乱数で、落とす・遅らせる・重ねる・そのまま送るのどれかに決める
//! - 決め打ち（`drop_every`・`drop_run`・`drop_after`）: 何通目を落とすかが送った順だけで決まる。乱数は使わない
//! - 一定の遅れ（`one_way_ms`）: 全部の送信を同じだけ遅らせて往復の長い回線を真似る。割合の遅れだけでは、INPUTの再送のうち一番早く届いたものが使われて遅れが見えなくなる
//! - 揺らぐ遅れ（`jitter_ms`）: コピー1通ごとに違う遅れを足して実回線のジッタを真似る
//! - 別のバージョンを名乗る（`claim_ver`）: 送るものと受けるものの両方でバージョンを入れ替える。バージョン違いで断る処理をloopbackで検証するため

use higanr_core::auth::{AuthKey, Secret};
use higanr_core::wire::{HEADER_LEN, MAGIC, PROTO_VER, TAG_LEN};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JitterShape {
    #[default]
    /// 0〜N msの一様な乱数（Nは`jitter_ms`）。
    Uniform,
    /// 90%は0〜N/10、10%はN/2〜Nの遅れ。ときどき大きく遅れる実回線を真似る。
    Spiky,
}

impl JitterShape {
    pub const NAMES: &'static str = "uniform か spiky";

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "uniform" => Some(Self::Uniform),
            "spiky" => Some(Self::Spiky),
            _ => None,
        }
    }
}

/// 壊し方の設定。既定値のままなら何も壊さない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FaultConfig {
    pub seed: u64,
    pub drop_pct: u8,
    /// 遅らせる割合（%）。遅れは1〜`delay_max_ms` ms。後に送ったものに追い越されることがある。
    pub delay_pct: u8,
    /// 重ねる割合（%）。1通はすぐに送り、もう1通は1〜`delay_max_ms` ms遅らせて送る。
    pub dup_pct: u8,
    pub delay_max_ms: u32,
    /// 送った通番（1から）がこの倍数なら落とし始める。0なら使わない。
    pub drop_every: u32,
    /// 落とし始めてから続けて落とす通数。0は1と同じ。
    pub drop_run: u32,
    /// 送った通番がこれを超えたら全部落とす。0なら使わない。接続した後に黙る相手を作る。
    pub drop_after: u64,
    /// 全部の送信に足す一定の遅れ（ms）。上限は`MAX_ONE_WAY_MS`。
    pub one_way_ms: u32,
    /// コピー1通ごとに足す揺らぎの上限（ms）。設定できるのは`MAX_JITTER_MS`まで。
    pub jitter_ms: u32,
    pub jitter_shape: JitterShape,
    /// 通信の上で名乗るプロトコルのバージョン。`None`なら今のバージョン（`wire::PROTO_VER`）。
    pub claim_ver: Option<u8>,
}

/// 揺らぎの上限（ms）。理由は`MAX_ONE_WAY_MS`と同じ。
pub const MAX_JITTER_MS: u32 = 1_000;

/// 一定の遅れの上限（ms）。delayの上限9フレーム（60 fpsで150 ms）を片道で大きく越える値まで。
/// これより長いと遅延ではなく接続の時間切れ（10秒）の検査になるので断る（ツールの決め事）。
pub const MAX_ONE_WAY_MS: u32 = 1_000;

/// パケットのバージョンを入れ替えて認証タグを付け直す（`--proto-ver`）。
#[derive(Debug, Clone)]
pub struct Relabel {
    key: AuthKey,
    claim: u8,
}

impl Relabel {
    pub fn new(secret: &Secret, session_id: u32, claim: u8) -> Relabel {
        Relabel {
            key: AuthKey::derive(secret, session_id),
            claim,
        }
    }

    /// 今のバージョンと名乗るバージョンを入れ替える。ほかのバージョンはそのまま返す。2回で元に戻るので送信にも受信にも使える。
    pub fn swap_ver(&self, v: u8) -> u8 {
        if v == PROTO_VER {
            self.claim
        } else if v == self.claim {
            PROTO_VER
        } else {
            v
        }
    }

    /// 1通のヘッダのバージョンを入れ替えて認証タグを付け直す。HELLO（種類1）なら本文のバージョンも入れ替える。
    /// `None`なら元のパケットをそのまま使う。`HGRT`で始まらない・短すぎる・タグが合わない・バージョンが入れ替えの対象でないとき。
    /// 先にタグを検証しないと鍵の違うパケットに正しいタグを付けて本物にしてしまう。
    pub fn apply(&self, bytes: &[u8]) -> Option<Vec<u8>> {
        if bytes.len() < HEADER_LEN + TAG_LEN || !bytes.starts_with(&MAGIC) {
            return None;
        }
        let (signed, tag) = bytes.split_at(bytes.len() - TAG_LEN);
        if !self.key.verify(signed, tag) {
            return None;
        }
        let v = signed[4];
        let to = self.swap_ver(v);
        if to == v {
            return None;
        }
        let mut out = signed.to_vec();
        out[4] = to;
        if out[5] == 1 && out.get(HEADER_LEN) == Some(&v) {
            out[HEADER_LEN] = to;
        }
        let t = self.key.tag(&out);
        out.extend_from_slice(&t);
        Some(out)
    }
}

impl FaultConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.claim_ver == Some(PROTO_VER) {
            return Err(format!(
                "--proto-ver の値 {PROTO_VER} は今のバージョンと同じ（今のバージョンを名乗るなら書かない）"
            ));
        }
        if self.one_way_ms > MAX_ONE_WAY_MS {
            return Err(format!(
                "一定の遅れ（--one-way-ms）は 0〜{MAX_ONE_WAY_MS} ms"
            ));
        }
        if self.jitter_ms > MAX_JITTER_MS {
            return Err(format!("揺らぐ遅れ（--jitter-ms）は 0〜{MAX_JITTER_MS} ms"));
        }
        let sum = u32::from(self.drop_pct) + u32::from(self.delay_pct) + u32::from(self.dup_pct);
        if sum > 100 {
            return Err(format!(
                "落とす・遅らせる・重ねるの割合の和が {sum}% で 100% を超える"
            ));
        }
        if (self.delay_pct > 0 || self.dup_pct > 0) && self.delay_max_ms == 0 {
            return Err("遅らせる・重ねるには遅れの幅（--delay-max）が 1 ms 以上要る".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    Deliver,
    Drop,
    Delay(u32),
    Dup(u32),
}

#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z ^= z >> 31;
        Rng(if z == 0 { 1 } else { z })
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next_u64() % n }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FaultCounts {
    /// 壊し方を決めた通数。送ろうとした数と同じ。
    pub decided: u64,
    pub dropped: u64,
    pub delayed: u64,
    pub dupped: u64,
    pub jittered: u64,
}

#[derive(Debug, Clone)]
pub struct Faults {
    cfg: FaultConfig,
    rng: Rng,
    /// 揺らぎ専用の乱数。`rng`と分けて、揺らぎの有無で落ちるパケットが変わらないようにする。
    jitter_rng: Rng,
    /// 決め打ちで続けて落とす残りの通数。
    run_left: u32,
    counts: FaultCounts,
}

impl Faults {
    pub fn new(cfg: FaultConfig) -> Self {
        Faults {
            cfg,
            rng: Rng::new(cfg.seed),
            jitter_rng: Rng::new(cfg.seed ^ 0x6A17_7E52_D00D_F00D),
            run_left: 0,
            counts: FaultCounts::default(),
        }
    }

    pub fn counts(&self) -> FaultCounts {
        self.counts
    }

    /// コピー1通に足す揺らぎ（ms）。揺らぎを使わない設定なら0。
    pub fn jitter(&mut self) -> u32 {
        let n = u64::from(self.cfg.jitter_ms);
        if n == 0 {
            return 0;
        }
        let ms = self.draw_jitter(n);
        if ms > 0 {
            self.counts.jittered += 1;
        }
        ms
    }

    fn draw_jitter(&mut self, n: u64) -> u32 {
        match self.cfg.jitter_shape {
            JitterShape::Uniform => self.jitter_rng.below(n + 1) as u32,
            JitterShape::Spiky => {
                if self.jitter_rng.below(100) < 90 {
                    self.jitter_rng.below(n / 10 + 1) as u32
                } else {
                    (n / 2 + self.jitter_rng.below(n - n / 2 + 1)) as u32
                }
            }
        }
    }

    /// 送る1通をどう壊すかを決め、送るコピーごとの遅れ（ms）を送る順で返す。落とすなら両方`None`、重ねるなら両方に値が入る。
    /// 一定の遅れは全部のコピーに足す。揺らぎはコピーごとに別の値を足す。
    pub fn copies(&mut self) -> [Option<u32>; 2] {
        let lag = self.cfg.one_way_ms;
        let plan = match self.decide() {
            Fate::Deliver => [Some(lag), None],
            Fate::Drop => [None, None],
            Fate::Delay(ms) => [Some(lag.saturating_add(ms)), None],
            Fate::Dup(ms) => [Some(lag), Some(lag.saturating_add(ms))],
        };
        plan.map(|c| c.map(|after| after.saturating_add(self.jitter())))
    }

    pub fn decide(&mut self) -> Fate {
        self.counts.decided += 1;
        let fate = self.pick();
        match fate {
            Fate::Deliver => {}
            Fate::Drop => self.counts.dropped += 1,
            Fate::Delay(_) => self.counts.delayed += 1,
            Fate::Dup(_) => self.counts.dupped += 1,
        }
        fate
    }

    fn pick(&mut self) -> Fate {
        if self.run_left > 0 {
            self.run_left -= 1;
            return Fate::Drop;
        }
        let n = self.counts.decided;
        if self.cfg.drop_after > 0 && n > self.cfg.drop_after {
            return Fate::Drop;
        }
        if self.cfg.drop_every > 0 && n.is_multiple_of(u64::from(self.cfg.drop_every)) {
            self.run_left = self.cfg.drop_run.saturating_sub(1);
            return Fate::Drop;
        }
        let (d, l, u) = (
            u64::from(self.cfg.drop_pct),
            u64::from(self.cfg.delay_pct),
            u64::from(self.cfg.dup_pct),
        );
        if d + l + u == 0 {
            return Fate::Deliver;
        }
        let r = self.rng.below(100);
        let width = u64::from(self.cfg.delay_max_ms);
        if r < d {
            Fate::Drop
        } else if r < d + l {
            Fate::Delay(1 + self.rng.below(width) as u32)
        } else if r < d + l + u {
            Fate::Dup(1 + self.rng.below(width) as u32)
        } else {
            Fate::Deliver
        }
    }
}

/// 遅らせたものの列（送る時刻ms, 中身）から送る時刻になったものを取り出し、追加した順で返す。
pub fn take_due<T>(queue: &mut Vec<(u32, T)>, now: u32) -> Vec<T> {
    // u32のmsは一周するので差で比べる。遅れは長くても数秒なのでi32に収まる。
    queue
        .extract_if(.., |(at, _)| (now.wrapping_sub(*at) as i32) >= 0)
        .map(|(_, item)| item)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fates(cfg: FaultConfig, n: usize) -> Vec<Fate> {
        let mut f = Faults::new(cfg);
        (0..n).map(|_| f.decide()).collect()
    }

    #[test]
    fn nothing_configured_delivers_everything() {
        assert!(
            fates(FaultConfig::default(), 1000)
                .iter()
                .all(|f| *f == Fate::Deliver)
        );
    }

    #[test]
    fn drop_every_with_run_drops_exactly_those_ordinals() {
        let cfg = FaultConfig {
            drop_every: 7,
            drop_run: 3,
            ..FaultConfig::default()
        };
        let dropped: Vec<usize> = fates(cfg, 25)
            .iter()
            .enumerate()
            .filter(|(_, f)| **f == Fate::Drop)
            .map(|(i, _)| i + 1)
            .collect();
        assert_eq!(dropped, vec![7, 8, 9, 14, 15, 16, 21, 22, 23]);
    }

    #[test]
    fn drop_after_drops_everything_past_the_ordinal() {
        let cfg = FaultConfig {
            drop_after: 5,
            ..FaultConfig::default()
        };
        let f = fates(cfg, 8);
        assert!(f[..5].iter().all(|x| *x == Fate::Deliver), "{f:?}");
        assert!(f[5..].iter().all(|x| *x == Fate::Drop), "{f:?}");
    }

    #[test]
    fn same_seed_same_fates_and_ratios_apply() {
        let cfg = FaultConfig {
            seed: 42,
            drop_pct: 20,
            delay_pct: 10,
            dup_pct: 5,
            delay_max_ms: 40,
            ..FaultConfig::default()
        };
        let a = fates(cfg, 10_000);
        assert_eq!(a, fates(cfg, 10_000));
        let other = fates(FaultConfig { seed: 43, ..cfg }, 10_000);
        assert_ne!(a, other, "seed が効いていない");
        let drops = a.iter().filter(|f| **f == Fate::Drop).count();
        let delays: Vec<u32> = a
            .iter()
            .filter_map(|f| match f {
                Fate::Delay(x) | Fate::Dup(x) => Some(*x),
                _ => None,
            })
            .collect();
        assert!((1_700..=2_300).contains(&drops), "{drops}");
        assert!((1_200..=1_800).contains(&delays.len()), "{}", delays.len());
        assert!(delays.iter().all(|&x| (1..=40).contains(&x)));
        assert!(
            delays.contains(&1) && delays.contains(&40),
            "幅の両端が出ない"
        );
    }

    #[test]
    fn validate_refuses_bad_mixes() {
        let over = FaultConfig {
            drop_pct: 60,
            delay_pct: 30,
            dup_pct: 11,
            delay_max_ms: 5,
            ..FaultConfig::default()
        };
        assert!(over.validate().is_err());
        assert!(
            FaultConfig {
                dup_pct: 10,
                ..over
            }
            .validate()
            .is_ok()
        );
        let no_width = FaultConfig {
            delay_pct: 5,
            ..FaultConfig::default()
        };
        assert!(no_width.validate().is_err());
        let lag = |ms| FaultConfig {
            one_way_ms: ms,
            ..FaultConfig::default()
        };
        assert!(lag(MAX_ONE_WAY_MS).validate().is_ok());
        assert!(lag(MAX_ONE_WAY_MS + 1).validate().is_err());
    }

    #[test]
    fn one_way_delay_does_not_change_the_fates() {
        let cfg = FaultConfig {
            seed: 9,
            drop_pct: 20,
            delay_pct: 10,
            delay_max_ms: 30,
            drop_every: 13,
            ..FaultConfig::default()
        };
        assert_eq!(
            fates(cfg, 2_000),
            fates(
                FaultConfig {
                    one_way_ms: 80,
                    ..cfg
                },
                2_000
            )
        );
    }

    #[test]
    fn jitter_stays_in_range_is_seeded_and_shaped() {
        let cfg = FaultConfig {
            seed: 5,
            jitter_ms: 40,
            ..FaultConfig::default()
        };
        let draw = |c: FaultConfig| {
            let mut f = Faults::new(c);
            (0..10_000).map(|_| f.jitter()).collect::<Vec<u32>>()
        };
        let a = draw(cfg);
        assert_eq!(a, draw(cfg), "同じ seed で列が違う");
        assert_ne!(a, draw(FaultConfig { seed: 6, ..cfg }), "seed が効かない");
        assert!(a.iter().all(|&x| x <= 40), "幅の外");
        assert!(a.contains(&0) && a.contains(&40), "両端が出ない");
        let low = a.iter().filter(|&&x| x < 20).count();
        assert!((4_500..=5_500).contains(&low), "{low}");
        assert!(a.windows(2).filter(|w| w[1] < w[0]).count() > 3_000);

        let spiky = draw(FaultConfig {
            jitter_shape: JitterShape::Spiky,
            ..cfg
        });
        assert!(spiky.iter().all(|&x| x <= 40));
        let big = spiky.iter().filter(|&&x| x >= 20).count();
        assert!((800..=1_200).contains(&big), "大きい遅れ {big}");
        assert!(spiky.iter().filter(|&&x| x <= 4).count() > 8_000);
        assert!(spiky.contains(&40) && spiky.contains(&20));

        let mut f = Faults::new(cfg);
        let nonzero = (0..1_000).filter(|_| f.jitter() > 0).count() as u64;
        assert_eq!(f.counts().jittered, nonzero, "数え違い");
        assert!(draw(FaultConfig::default()).iter().all(|&x| x == 0));
        let base = FaultConfig {
            seed: 9,
            drop_pct: 20,
            delay_pct: 10,
            delay_max_ms: 30,
            ..FaultConfig::default()
        };
        assert_eq!(
            fates(base, 2_000),
            fates(
                FaultConfig {
                    jitter_ms: 500,
                    ..base
                },
                2_000
            )
        );
        let j = |ms| FaultConfig {
            jitter_ms: ms,
            ..FaultConfig::default()
        };
        assert!(j(MAX_JITTER_MS).validate().is_ok());
        assert!(j(MAX_JITTER_MS + 1).validate().is_err());
    }

    #[test]
    fn copies_of_a_dup_get_their_own_lag_and_jitter() {
        let mut f = Faults::new(FaultConfig {
            seed: 1,
            dup_pct: 100,
            delay_max_ms: 1,
            one_way_ms: 30,
            jitter_ms: 40,
            ..FaultConfig::default()
        });
        let mut differ = 0;
        for _ in 0..200 {
            let [Some(a), Some(b)] = f.copies() else {
                panic!("重ねたのにコピーが2通でない");
            };
            // 2通目は重ねの遅れ（幅1なので必ず1 ms）の分だけ後ろ。
            assert!((30..=70).contains(&a) && (31..=71).contains(&b), "{a} {b}");
            differ += usize::from(b - 1 != a);
        }
        assert!(differ > 150, "揺らぎをコピーごとに引いていない: {differ}");
    }

    #[test]
    fn relabel_swaps_the_version_both_ways_and_reseals() {
        use higanr_core::wire::{self, DecodeError, Hello, MAX_DATAGRAM, Message, Mode, NAME_MAX};
        let secret = Secret([0x42; 16]);
        let sid = 0x5EED_0007;
        let key = AuthKey::derive(&secret, sid);
        let rl = Relabel::new(&secret, sid, 0);
        assert_ne!(
            PROTO_VER, 0,
            "前提: 名乗るバージョン 0 は今のバージョンと違う"
        );
        let mut buf = [0u8; MAX_DATAGRAM];
        let hello = Message::Hello(Hello {
            proto_ver: PROTO_VER,
            latency: 1,
            name_len: 0,
            mode: Mode::Delay,
            can_rollback: false,
            listable: false,
            role_nonce: 9,
            name: [0; NAME_MAX],
            seat_wish: wire::SeatWish::P1,
            arrival: wire::Arrival::Unknown,
            build: higanr_core::update::wire_build(),
            public: [0x09; 32],
            host_pick: false,
            nat: higanr_core::nat::NatMark::UNKNOWN,
            rollback_delay: 0,
        });
        let n = wire::encode(&key, sid, &hello, &mut buf);
        let now_ver = buf[..n].to_vec();
        let old = rl.apply(&now_ver).expect("今のバージョンの物は入れ替わる");
        assert_eq!(
            (old[4], old[HEADER_LEN]),
            (0, 0),
            "ヘッダと本文のバージョン"
        );
        assert_eq!(
            wire::decode(&key, None, &old),
            Err(DecodeError::BadVersion(0))
        );
        let back = rl.apply(&old).expect("名乗ったバージョンの物は戻る");
        assert_eq!(back, now_ver);
        assert_eq!(wire::decode(&key, None, &back).map(|p| p.msg), Ok(hello));
        assert_eq!(
            (rl.swap_ver(PROTO_VER), rl.swap_ver(0), rl.swap_ver(8)),
            (0, PROTO_VER, 8)
        );
        let mut bad = now_ver.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert_eq!(rl.apply(&bad), None);
        assert_eq!(rl.apply(b"STUN-or-anything-else-not-hgrt-at-all"), None);
        assert_eq!(rl.apply(&now_ver[..HEADER_LEN]), None);
        let c = |v| FaultConfig {
            claim_ver: Some(v),
            ..FaultConfig::default()
        };
        assert!(c(PROTO_VER).validate().is_err());
        assert!(c(0).validate().is_ok());
    }
}
