//! 観戦者のセッションを作るスレッドから受信スレッドへ`Watcher`を渡す`WatchSlot`。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock, TryLockError};

use higanr_core::candidate::Candidates;
use higanr_core::seal::{KeySeed, PUBLIC_LEN};
use higanr_core::spectate::{RelayKey, SpectateHost, Watcher, WatcherConfig};
use higanr_core::wire::Record;

/// 中継の配信側のリングバッファの枠の数。1枠36 Bで全体は約9.4 MB。検査では小さくする。
#[cfg(test)]
const RELAY_RING: usize = 1 << 12;
#[cfg(not(test))]
const RELAY_RING: usize = higanr_core::spectate::RING_CAP;

/// 受信スレッドへ渡すもの。`relay`は中継の配信側（`SpectateHost::relay_with_capacity`）。中継しない設定か作れなかったときは`None`。
pub(crate) struct Offered {
    pub(crate) watcher: Box<Watcher>,
    pub(crate) relay: Option<Box<SpectateHost>>,
}

/// 観戦者のセッションの受け渡しと状態。
/// - `Watcher`の受け渡し: セッションを作るスレッドが`offer`で置き、受信スレッド（`WatchRecv`）が`take_newer`で取る
/// - 接続したか・終わったかなどのフラグ: 受信スレッドとゲームのスレッドが書き、接続コードやルームの監視の処理が読む。`gave_up`だけは逆に監視の処理が書く
#[derive(Default)]
pub struct WatchSlot {
    /// 置いた`Watcher`の世代。0 = まだ置いていない
    /// `cfg`の中の世代と同じ値を、`cfg`を書いた後に`Release`で書く。受信スレッドはロックを取る前にこれだけを見る。
    stamp: AtomicU32,
    /// （世代, 受信スレッドがまだ取っていない`Watcher`）。
    pub(super) cfg: Mutex<(u32, Option<Offered>)>,
    /// JOINに載せる自分の候補。中継する設定のときだけ入れる。空なら中継しない。
    relay_own: OnceLock<Candidates>,
    /// UPnPの候補を足した自分の候補。受信スレッドがUPnPの割り当てをSTUNの結果と突き合わせた後に1回入れる。
    /// `Watcher`を新しいものに替えたときにもう一度渡せるようにここに持つ。
    upnp_own: OnceLock<Candidates>,
    /// 中継する設定なのに配信側を作れなかった回数。鍵の種を作れないかリングバッファを確保できないとき。
    relay_failed: AtomicU32,
    /// 接続する前に元のホストに満員で断られたかどうか（BYE(取消)を受けた）。
    full_before_join: AtomicBool,
    /// 接続したかどうか。ホストの最初のSTREAMを受けるとtrueになる。
    joined: AtomicBool,
    /// 接続した経路がIPv6かどうか。`joined`より先に書く。
    via_v6: AtomicBool,
    /// 観戦が終わったかどうか。監視の処理はこれを見て終わる。
    done: AtomicBool,
    /// 監視の処理が接続を諦めたかどうか。使えるコードが期限までに読めないときや接続できないとき。
    /// 接続する前ならゲームのスレッドも観戦を終える。接続した後は見ない。
    gave_up: AtomicBool,
    /// 溜めた記録が上限に達して観戦をやめたかどうか。`done`より先に書く。
    buffer_full: AtomicBool,
    /// 接続した後に元のホストに満員で断られて観戦をやめたかどうか。`done`より先に書く。
    refused_full: AtomicBool,
}

impl WatchSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// 中継する設定にする（iniの`[spectate] relay = 1`）。`own`はJOINに載せる自分の候補。最初の`offer`より前に呼ぶ。
    pub fn enable_relay(&self, own: Candidates) {
        let _ = self.relay_own.set(own);
    }

    /// `c`から`Watcher`を作って置く。中継する設定なら配信側も作る。確保と鍵の計算は呼んだスレッドで走る。
    /// 受信スレッドが取る前にもう一度呼ぶと前の`Watcher`は捨てる。
    pub fn offer(&self, c: WatcherConfig) {
        let seed = self
            .relay_own
            .get()
            .map(|_| crate::net_udp::draw_key_seed());
        self.offer_with(c, seed);
    }

    /// `offer`の中身。`seed`は中継用の鍵の種。中継しない設定なら`None`。
    /// 種を作れなかったとき（`Err`）と配信側を作れなかったときは中継をやめて観戦だけにする。
    pub(crate) fn offer_with(&self, c: WatcherConfig, seed: Option<Result<KeySeed, String>>) {
        let mut watcher = Box::new(Watcher::new(c));
        let mut relay = None;
        if let (Some(own), Some(seed)) = (self.relay_own.get(), seed) {
            match seed.ok().and_then(|s| relay_side(&c, &s)) {
                Some((side, public)) => {
                    watcher.set_relay_public(Some(public));
                    watcher.set_candidates(*own);
                    relay = Some(side);
                }
                None => {
                    self.relay_failed.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        self.clear_full_before_join();
        let mut g = self.cfg.lock().unwrap_or_else(|e| e.into_inner());
        let next = g.0.wrapping_add(1).max(1);
        let old = std::mem::replace(&mut *g, (next, Some(Offered { watcher, relay })));
        self.stamp.store(next, Ordering::Release);
        drop(g);
        drop(old);
    }

    pub(crate) fn set_upnp_own(&self, own: Candidates) {
        let _ = self.upnp_own.set(own);
    }

    pub(crate) fn upnp_own(&self) -> Option<Candidates> {
        self.upnp_own.get().copied()
    }

    /// 中継する設定かどうか。
    pub fn relay_enabled(&self) -> bool {
        self.relay_own.get().is_some()
    }

    pub fn relay_failed(&self) -> u32 {
        self.relay_failed.load(Ordering::Relaxed)
    }

    pub(crate) fn mark_full_before_join(&self) {
        self.full_before_join.store(true, Ordering::Release);
    }

    /// 前の`Watcher`が受けた断りを新しい`Watcher`のものと取り違えないように消す。
    /// 置いた後にも受信スレッドが前の`Watcher`で断りを受けることがあるので置くときと受信スレッドが取るときの両方で呼ぶ。
    pub(crate) fn clear_full_before_join(&self) {
        self.full_before_join.store(false, Ordering::Release);
    }

    /// 接続する前に満員で断られたかどうか。JOINに返事がなかったときと区別するために使う。
    pub fn full_before_join(&self) -> bool {
        self.full_before_join.load(Ordering::Acquire)
    }

    /// 受信スレッド用。前に取った世代`seen`より新しい`Watcher`があれば取る。
    /// ロックは待たない。取れなければ`None`を返し、次の周回でまた試す。
    pub(super) fn take_newer(&self, seen: &mut u32) -> Option<Offered> {
        if self.stamp.load(Ordering::Acquire) == *seen {
            return None;
        }
        let mut g = match self.cfg.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        *seen = g.0;
        g.1.take()
    }

    pub fn mark_buffer_full(&self) {
        self.buffer_full.store(true, Ordering::Release);
    }

    pub fn buffer_full(&self) -> bool {
        self.buffer_full.load(Ordering::Acquire)
    }

    pub(crate) fn mark_refused_full(&self) {
        self.refused_full.store(true, Ordering::Release);
    }

    pub fn refused_full(&self) -> bool {
        self.refused_full.load(Ordering::Acquire)
    }

    pub fn generation(&self) -> u32 {
        self.stamp.load(Ordering::Acquire)
    }

    pub fn mark_joined(&self) {
        self.joined.store(true, Ordering::Release);
    }

    /// 接続した経路がIPv6かどうかを書く。最初のSTREAMの送信元のアドレスで決まる。`mark_joined`より先に呼ぶ。
    pub fn set_via_v6(&self, v6: bool) {
        self.via_v6.store(v6, Ordering::Relaxed);
    }

    pub fn via_v6(&self) -> bool {
        self.via_v6.load(Ordering::Relaxed)
    }

    pub fn is_joined(&self) -> bool {
        self.joined.load(Ordering::Acquire)
    }

    pub fn mark_done(&self) {
        self.done.store(true, Ordering::Release);
    }

    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    pub fn give_up(&self) {
        self.gave_up.store(true, Ordering::Release);
    }

    pub fn gave_up(&self) -> bool {
        self.gave_up.load(Ordering::Acquire)
    }
}

/// 中継の配信側と、JOINに載せる配信側の公開鍵を作る。リングバッファを確保できそうになければ`None`。
fn relay_side(c: &WatcherConfig, seed: &KeySeed) -> Option<(Box<SpectateHost>, [u8; PUBLIC_LEN])> {
    // `SpectateHost`のリングバッファは確保に失敗するとプロセスごと異常終了する。
    // 32 bitのアドレス空間では続いた領域を取れないことがあるので同じ大きさを先に試す。
    let mut probe: Vec<Record> = Vec::new();
    probe.try_reserve_exact(RELAY_RING).ok()?;
    drop(probe);
    let key = RelayKey::new(seed);
    let public = key.public();
    let side = SpectateHost::relay_with_capacity(c.session_id, c.secret, key, RELAY_RING);
    Some((Box::new(side), public))
}
