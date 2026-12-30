//! 接続コードを扱う監視の処理のスレッドと、ゲームのスレッドの間の受け渡し（`LinkSlot`）。
//! - 監視の処理 → ゲームのスレッド: セッションの設定（`offer_with_seat`）・接続する前に選んだディレイ・相手のネットワーク種別など
//! - ゲームのスレッド → 監視の処理: 接続したことと、そのとき決まったサイド・役・同期方式など
//!
//! ゲームのスレッドはアトミック変数と`Mutex::try_lock`だけを使う。待たず、ファイルにも触らない。

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Mutex, TryLockError};

use higanr_core::delay_pick::DelayChoice;
use higanr_core::handshake::ModeWish;
use higanr_core::host_pick::{Basis, PickNote};
use higanr_core::link::{self, Connected};
use higanr_core::lockstep::Role;
use higanr_core::nat::NatMark;
use higanr_core::seat_pick::SeatAsk;
use higanr_core::wire::{Mode, Seat};

use super::CodeState;

/// `LinkSlot`に渡す設定。順に、セッションの設定・望む同期方式とディレイ・サイドの希望と先にいたかどうか。
/// 2つ目がNoneなら`Config::mode_wish`を使う。3つ目がNoneなら1つ目の`host_seat`を希望として伝え、先にいたかどうかは伝えない（`SeatAsk::plain`）。
type Offered = (link::Config, Option<ModeWish>, Option<SeatAsk>);

/// 接続コードを使う接続（iniの`code_side`。`net_code`）で、監視の処理のスレッドとゲームのスレッドが値を受け渡す所。
///
/// セッションには作った後に相手の候補を足す手段がない。そのため相手のコードを読めてからセッションを作る:
/// - 始める側（offer）: 返答する側のコードを読めるまで受信ソケットだけを開いておく。届いたパケットは捨てる
/// - 返答する側（answer）: 始める側のコードを読んでから作る
///
/// 監視の処理は新しいコードを読むたびに`offer`で設定を置き換え、世代を1進める。
/// ゲームのスレッドは、接続する前なら新しい世代でセッションを作り直す。接続した後と終わった後は作り直さない。
/// ゲームのスレッドは`try_lock`でロックを取れなければ次のtickにやり直す。
#[derive(Debug, Default)]
pub struct LinkSlot {
    /// `cfg`の世代。0 = まだ設定がない。ゲームのスレッドは変わったときだけ`cfg`のロックを取る。
    stamp: AtomicU32,
    cfg: Mutex<(u32, Option<Offered>)>,
    /// ゲームのスレッドが接続を見たかどうか。監視の処理はこれを見て`my_code.txt`を消す。
    connected: AtomicBool,
    /// 自分のサイド。0 = 未定、1 = 1P、2 = 2P。`connected`より先に書く。
    seat: AtomicU8,
    /// 接続したときにAGREEで決まった同期方式とディレイ。0 = 未定、それ以外は`(同期方式 + 1) << 8 | ディレイ`。`connected`より先に書く。
    shape: AtomicU32,
    /// 接続したときの自分の役。0 = 未定、1 = ホスト、2 = ゲスト。`connected`より先に書く。
    /// 監視の処理が、観戦者へ試合の記録を配信する側（`spectate_offer`）を始めるかを決めるのに使う。
    host_role: AtomicU8,
    /// HELLOで観戦の許可を伝えるかどうか（自分の`[spectate] enable = 1`）。
    /// 監視の処理がセッションの設定を登録する前に書き、ゲームのスレッドがセッションを作るときに読む。
    list_wish: AtomicBool,
    /// 2人とも観戦を許可しているかどうか（接続したときの`Established::may_list`）。0 = 未定、1 = 2人とも許可、2 = どちらかが許可していない。`connected`より先に書く。
    /// 観戦の受付（ランダムマッチの一覧・観戦用のルーム・観戦コード・LANの観戦）は1のときだけ作る。
    may_list: AtomicU8,
    /// ゲームのスレッドがネットワークの終わりを見たかどうか。
    done: AtomicBool,
    /// 監視の処理が、使えるコードを読めないまま諦めたかどうか。
    gave_up: AtomicBool,
    /// 接続する前に選んだディレイ（メニューの「対戦の遅延」かiniの`auto`）。0 = 未選択、それ以外は 1 + `DelayChoice::raw`。
    /// 監視の処理がセッションの設定を登録するときに書く。ゲームのスレッドが接続したtickに読み、ホストの始まりの値にする（`DelayPick::set_start`）。
    start: AtomicU32,
    /// 相手のコードにあったネットワーク種別のフラグ。0 = まだ読んでいない、それ以外は 0x80 | フラグの1 B。
    /// 監視の処理が相手のコードを読んだときに書き、ゲームのスレッドが「つながらない」の文を選ぶのに読む。
    peer_nat: AtomicU8,
    /// どちらをホストにするかを回線で決めるかどうか。0 = 使わない、それ以外は 0x80 | 自分のネットワーク種別のフラグの1 B。
    /// 監視の処理が`offer_with_seat`の前に書き、ゲームのスレッドがセッションを作るときに読む。
    host_pick: AtomicU8,
    /// ホストを決めた材料（接続したときの`Established::pick`）。監視の処理が本ログに1行書く。`connected`より先に書く。`pick_flags`は 0 = 未定。
    pick_flags: AtomicU32,
    pick_own_up: AtomicU32,
    pick_peer_up: AtomicU32,
}

/// `LinkSlot::pick_flags`の並び: bit31 = 書き込み済み、bit0 = 両者が使った、bit1〜2 = 決め手（0 = NATの種類、1 = 上りの速さ、2 = 乱数）、bit8〜15 = 自分のネットワーク種別、bit16〜23 = 相手のネットワーク種別。
const PICK_SET: u32 = 1 << 31;

/// ネットワーク種別のフラグをアトミック変数の1 Bにする。0 = ない、それ以外は 0x80 | フラグの1 B。
fn nat_to_slot(m: Option<NatMark>) -> u8 {
    m.map_or(0, |m| 0x80 | m.to_byte())
}

fn nat_from_slot(v: u8) -> Option<NatMark> {
    match v {
        0 => None,
        v => NatMark::from_byte(v & 0x7F),
    }
}

/// 接続したことを監視の処理へ1回だけ知らせる。監視の処理は`connected`を見てからほかの値を読むので、役・観戦の許可・ホストを決めた材料を先に書く。
pub(super) fn notify_code_connected(slot: &LinkSlot, st: &mut CodeState, c: &Connected) {
    if st.notified_connected {
        return;
    }
    slot.mark_role(c.role());
    slot.mark_may_list(c.established().may_list);
    slot.mark_pick(c.established().pick);
    slot.mark_connected(c.seat(), c.mode(), c.established().delay);
    st.notified_connected = true;
}

impl LinkSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// 相手のコードのネットワーク種別のフラグを設定する。`None`なら、まだ読んでいない状態に戻す。
    pub fn set_peer_nat(&self, m: Option<NatMark>) {
        self.peer_nat.store(nat_to_slot(m), Ordering::Release);
    }

    pub fn peer_nat(&self) -> Option<NatMark> {
        nat_from_slot(self.peer_nat.load(Ordering::Acquire))
    }

    /// どちらをホストにするかを回線で決めるなら、自分のネットワーク種別のフラグを`Some`で渡す。監視の処理が`offer_with_seat`の前に呼ぶ。
    pub fn set_host_pick(&self, m: Option<NatMark>) {
        self.host_pick.store(nat_to_slot(m), Ordering::Relaxed);
    }

    pub fn host_pick(&self) -> Option<NatMark> {
        nat_from_slot(self.host_pick.load(Ordering::Relaxed))
    }

    /// ホストを決めた材料を書く。接続したtickに1回、`mark_connected`より前に呼ぶ。
    pub fn mark_pick(&self, p: PickNote) {
        let basis = match p.basis {
            Basis::Nat => 0,
            Basis::Uplink => 1,
            Basis::Nonce => 2,
        };
        self.pick_own_up.store(p.own_up, Ordering::Relaxed);
        self.pick_peer_up.store(p.peer_up, Ordering::Relaxed);
        self.pick_flags.store(
            PICK_SET
                | u32::from(p.active)
                | (basis << 1)
                | (u32::from(p.own_nat.to_byte()) << 8)
                | (u32::from(p.peer_nat.to_byte()) << 16),
            Ordering::Relaxed,
        );
    }

    /// ホストを決めた材料。接続する前はNone。
    pub fn pick_note(&self) -> Option<PickNote> {
        let f = self.pick_flags.load(Ordering::Relaxed);
        if f & PICK_SET == 0 {
            return None;
        }
        Some(PickNote {
            active: f & 1 != 0,
            basis: match (f >> 1) & 3 {
                0 => Basis::Nat,
                1 => Basis::Uplink,
                _ => Basis::Nonce,
            },
            own_up: self.pick_own_up.load(Ordering::Relaxed),
            peer_up: self.pick_peer_up.load(Ordering::Relaxed),
            own_nat: NatMark::from_byte((f >> 8) as u8)?,
            peer_nat: NatMark::from_byte((f >> 16) as u8)?,
        })
    }

    pub fn set_start(&self, c: Option<DelayChoice>) {
        self.start
            .store(c.map_or(0, |c| 1 + u32::from(c.raw())), Ordering::Release);
    }

    pub fn start(&self) -> Option<DelayChoice> {
        match self.start.load(Ordering::Acquire) {
            0 => None,
            v => u8::try_from(v - 1).ok().and_then(DelayChoice::from_raw),
        }
    }

    #[cfg(test)]
    pub fn offer(&self, c: link::Config) {
        self.offer_with_mode(c, None);
    }

    pub fn offer_with_mode(&self, c: link::Config, wish: Option<ModeWish>) {
        self.offer_with_seat(c, wish, None);
    }

    /// セッションの設定を登録して世代を1進める。監視の処理が呼ぶ。`wish`と`seat`の意味は`Offered`。
    pub fn offer_with_seat(&self, c: link::Config, wish: Option<ModeWish>, seat: Option<SeatAsk>) {
        let mut g = self.cfg.lock().unwrap_or_else(|e| e.into_inner());
        let next = g.0.wrapping_add(1).max(1);
        *g = (next, Some((c, wish, seat)));
        self.stamp.store(next, Ordering::Release);
    }

    /// 世代が`seen`から変わっていれば新しい設定を返す。ゲームのスレッドが呼ぶ。ロックを取れなければ`seen`を変えずにNoneを返すので次のtickにやり直せる。
    pub(super) fn take_newer(&self, seen: &mut u32) -> Option<Offered> {
        if self.stamp.load(Ordering::Acquire) == *seen {
            return None;
        }
        let g = match self.cfg.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        let (stamp, c) = *g;
        *seen = stamp;
        c
    }

    #[cfg(test)]
    pub fn offered_wish(&self) -> Option<Option<ModeWish>> {
        let g = self.cfg.lock().unwrap_or_else(|e| e.into_inner());
        g.1.map(|(_, w, _)| w)
    }

    #[cfg(test)]
    pub fn offered_seat(&self) -> Option<Option<SeatAsk>> {
        let g = self.cfg.lock().unwrap_or_else(|e| e.into_inner());
        g.1.map(|(_, _, s)| s)
    }

    pub fn generation(&self) -> u32 {
        self.stamp.load(Ordering::Acquire)
    }

    /// 相手の候補がある設定を登録しているかどうか。ロックを待つのでゲームのスレッドからは呼ばない。
    pub fn has_peer(&self) -> bool {
        let g = self.cfg.lock().unwrap_or_else(|e| e.into_inner());
        g.1.is_some_and(|(c, ..)| !c.peers.is_empty())
    }

    /// 接続したことと、自分のサイド・決まった同期方式とディレイを監視の処理へ知らせる。接続したtickに1回呼ぶ。
    /// 値を先に書いてから`connected`をReleaseで書くので、`is_connected`がtrueになった後は監視の処理がほかの値を必ず読める。
    pub fn mark_connected(&self, seat: Seat, mode: Mode, delay: u8) {
        self.seat.store(
            match seat {
                Seat::P1 => 1,
                Seat::P2 => 2,
            },
            Ordering::Relaxed,
        );
        let m = match mode {
            Mode::Delay => 1,
            Mode::Rollback => 2,
        };
        self.shape
            .store((m << 8) | u32::from(delay), Ordering::Relaxed);
        self.connected.store(true, Ordering::Release);
    }

    pub fn mark_role(&self, role: Role) {
        self.host_role.store(
            match role {
                Role::Host => 1,
                Role::Guest => 2,
            },
            Ordering::Relaxed,
        );
    }

    /// 自分が観戦を許可しているかどうかを設定する。監視の処理が`offer_with_seat`の前に呼ぶ。`offer_with_seat`がReleaseで書いた世代を見た後にゲームのスレッドが読む。
    pub fn set_list_wish(&self, on: bool) {
        self.list_wish.store(on, Ordering::Relaxed);
    }

    pub fn list_wish(&self) -> bool {
        self.list_wish.load(Ordering::Relaxed)
    }

    /// 2人とも観戦を許可しているかどうかを書く。接続したtickに1回、`mark_connected`より前に呼ぶ。
    pub fn mark_may_list(&self, on: bool) {
        self.may_list
            .store(if on { 1 } else { 2 }, Ordering::Relaxed);
    }

    /// 自分は観戦を許可しているのに相手が許可していないかどうか。接続する前はfalse。
    pub fn watch_off(&self) -> bool {
        self.list_wish() && self.may_list() == Some(false)
    }

    /// 2人とも観戦を許可しているかどうか。接続する前はNone。
    pub fn may_list(&self) -> Option<bool> {
        match self.may_list.load(Ordering::Relaxed) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub fn is_host(&self) -> Option<bool> {
        match self.host_role.load(Ordering::Relaxed) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }

    pub fn seat(&self) -> Option<Seat> {
        match self.seat.load(Ordering::Relaxed) {
            1 => Some(Seat::P1),
            2 => Some(Seat::P2),
            _ => None,
        }
    }

    pub fn shape(&self) -> Option<(Mode, u8)> {
        let v = self.shape.load(Ordering::Relaxed);
        let mode = match v >> 8 {
            1 => Mode::Delay,
            2 => Mode::Rollback,
            _ => return None,
        };
        Some((mode, (v & 0xFF) as u8))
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
