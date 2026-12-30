//! 観戦者の受け取り。受信スレッドで走る。
//! 届いたパケットをcoreの`Watcher`に渡して復号・組み立て・親へのACK・JOINの再送をし、連続になった記録を`WatchFeed`へ移す。
//! ウィンドウのドラッグなどでゲームのスレッドが止まっていても受け続ける。ホストの再送が増えたり、応答がないとみなされて外されたりしない。
//!
//! - `Watcher`と中継の配信側は観戦者のセッションを作るスレッドが`WatchSlot::offer`で作る（確保と鍵の計算があるため）。接続する前なら新しいものが来たら替える
//! - 中継の配信側があれば受けた記録を同じ番号のまま渡して子へ配信する。子からのパケットは配信側へ振り分ける（`route`）
//! - ゲームのスレッドが観戦を終えたら（`WatchFeed::end`）、親へBYEを1通だけ送り、子がいればREHOMEも送る。その後は何もしない
//! - 照合がずれたら（`WatchFeed::request_mismatch`）、親が中継役でずれた記録が今の親から来たときだけ元のホストへ直接戻る
//! - 中継の配信側を持つ観戦者は接続した後に変わった候補（UPnP）とネットワーク種別のフラグをJOINで元のホストへ知らせる
//!
//! ここでは確保しない。替えた古い受け取りの解放だけがある。
#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};

use higanr_core::candidate::Candidates;
use higanr_core::link::Outlet;
use higanr_core::nat::NatMark;
use higanr_core::spectate::{JOIN_RESEND_MS, SpectateHost, Watcher, leave_tree, tend_relay};
use higanr_core::spectate_pace::join_updates;
use higanr_core::wire::{self, ByeReason, PeekedType};

use super::WatchSlot;
use super::feed::{RelayCounts, RelaySideCounts, WatchFeed, WatchUpnp};

fn ms(us: u64) -> u32 {
    (us / 1_000) as u32
}

/// 知らせのJOINを送る回数（`JOIN_RESEND_MS`おき）。1通届けばホストは候補とフラグを読み直す。
pub const ANNOUNCE_ROUNDS: u8 = 4;

/// UPnPの結果。通信層が受信スレッドの周回ごとに調べ、結果が出たら1回だけ渡す。
// 1回渡すだけの値なので大きい方をBoxにしない（受信スレッドで確保しない）。
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpnpNews {
    /// 割り当てを頼み始めた。
    Asked,
    /// 割り当てができて外側のアドレスがSTUNで見えたアドレスと合った。中身はUPnPの候補を足した自分の候補。
    Mapped(Candidates),
    /// 使わない。中身は理由。
    Unused(WatchUpnp),
}

/// 中継の配信側を持つ観戦者が受けたパケットの振り分け先。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Watcher,
    Relay,
    Drop,
}

/// パケットの振り分け先を決める。JOIN・ACKと子からのBYEは配信側へ渡す。PAIRは元のホストだけが受けるものなので捨てる。ほかは観戦者の側へ渡す。
fn route(relay: &SpectateHost, from: SocketAddr, bytes: &[u8]) -> Route {
    match wire::peek_type(bytes) {
        PeekedType::SpectateJoin | PeekedType::SpectateAck => Route::Relay,
        PeekedType::Bye if relay.ack_of(from).is_some() => Route::Relay,
        PeekedType::SpectatePair => Route::Drop,
        _ => Route::Watcher,
    }
}

pub struct WatchRecv {
    slot: Arc<WatchSlot>,
    feed: Arc<WatchFeed>,
    seen_gen: u32,
    watcher: Option<Box<Watcher>>,
    /// 中継の配信側。中継する設定で作れたときだけある。`watcher`と一緒に替える。
    relay: Option<Box<SpectateHost>>,
    /// 自分のネットワーク種別のフラグ。受信スレッドが周回ごとに渡す。JOINに載せるのは中継の配信側があるときだけ。
    nat: NatMark,
    upnp: WatchUpnp,
    /// UPnPの割り当てがSTUNと合い、まだ取り下げていないかどうか。
    upnp_held: bool,
    /// 割り当ての取り下げを通信層へ頼むかどうか。中継の配信側がないとき（`take_upnp_drop`）。
    upnp_drop: bool,
    /// 候補かネットワーク種別のフラグが変わったかどうか。trueなら接続した後に元のホストへ知らせる。
    announce_due: bool,
    /// 知らせのJOINを送る残りの回数と次に送る時刻（ms）。
    announce_left: u8,
    announce_at: u32,
    announces_sent: u64,
    announces_skipped: u64,
    /// 今の親から来た記録がリングに入り始める位置。これより前の記録は前の親が運んだもの。
    /// 親を替えたときに決める（`note_parent`）。リングに書いた数 ＋ 組み立てが持っている記録の数（飛び飛びのものも含む）。
    parent_from: u32,
    /// `parent_from`を決めたときのepoch。
    seen_epoch: u16,
    mismatch_stays: u64,
    ff_fps: u32,
    seen_jumps: u64,
    /// 番号が飛んだ後の最初の記録をこれから移すところかどうか。
    jump: bool,
    /// 観戦を終える処理が済んだかどうか。trueなら以後は何もしない。
    done: bool,
    /// 検査だけ: 次の`service`でパニックする。
    #[cfg(test)]
    pub(crate) panic_on_service: Arc<AtomicBool>,
}

impl WatchRecv {
    pub fn new(slot: Arc<WatchSlot>, feed: Arc<WatchFeed>, ff_fps: u32) -> Self {
        Self {
            slot,
            feed,
            seen_gen: 0,
            watcher: None,
            relay: None,
            nat: NatMark::UNKNOWN,
            upnp: WatchUpnp::NotAsked,
            upnp_held: false,
            upnp_drop: false,
            announce_due: false,
            announce_left: 0,
            announce_at: 0,
            announces_sent: 0,
            announces_skipped: 0,
            parent_from: 0,
            seen_epoch: 0,
            mismatch_stays: 0,
            ff_fps,
            seen_jumps: 0,
            jump: false,
            done: false,
            #[cfg(test)]
            panic_on_service: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn feed(&self) -> &Arc<WatchFeed> {
        &self.feed
    }

    /// 新しい受け取りがあれば今のものと替える。接続した後は替えない。
    fn adopt(&mut self, now_ms: u32) {
        if self.watcher.as_ref().is_some_and(|w| w.is_joined()) {
            return;
        }
        if let Some(o) = self.slot.take_newer(&mut self.seen_gen) {
            let mut w = o.watcher;
            // JOINに早送りの速さを載せる。ホストはこの値でこの観戦者へ追いつきの記録を送る速さの上限を決める。
            w.set_ff_max(u32::from(join_updates(self.ff_fps)));
            if o.relay.is_some() {
                w.set_nat(self.nat);
                if let Some(own) = self.slot.upnp_own() {
                    w.set_candidates(own);
                }
            }
            self.seen_epoch = w.epoch();
            // 新しい受け取りのJOINには今の候補とフラグが載るので別に知らせなくてよい。
            self.announce_due = false;
            self.watcher = Some(w);
            self.relay = o.relay;
            self.seen_jumps = 0;
            // 替える前の受け取りが`offer`の後に満員のフラグを立てていることがある。引き継がないように消す。
            self.slot.clear_full_before_join();
            self.feed.set_code_at(now_ms);
        }
    }

    /// 自分のネットワーク種別のフラグを受ける。2か所目のSTUNの結果はネットワークを開いた後に出るので周回ごとに呼ばれる。
    pub fn note_nat(&mut self, nat: NatMark) {
        let changed = nat != self.nat;
        self.nat = nat;
        if self.relay.is_some()
            && let Some(w) = self.watcher.as_mut()
        {
            w.set_nat(nat);
            self.announce_due |= changed;
        }
    }

    /// UPnPの結果を受ける。割り当てができて中継の配信側があればJOINにUPnPの候補を載せる。
    pub fn note_upnp(&mut self, news: UpnpNews) {
        match news {
            UpnpNews::Asked => self.upnp = WatchUpnp::Waiting,
            UpnpNews::Mapped(own) => {
                self.upnp_held = true;
                self.slot.set_upnp_own(own);
                if self.relay.is_some()
                    && let Some(w) = self.watcher.as_mut()
                {
                    w.set_candidates(own);
                    self.announce_due = true;
                }
                self.settle_upnp();
            }
            UpnpNews::Unused(why) => self.upnp = why,
        }
    }

    /// UPnPの割り当てを使うか取り下げるかを決める。中継の配信側があれば使う。
    /// 配信側がないまま接続したら取り下げる。接続した後は受け取りが替わらないため。接続する前は配信側のあるものに替わるかもしれないので待つ。
    fn settle_upnp(&mut self) {
        if !self.upnp_held {
            return;
        }
        let joined = self.watcher.as_deref().is_some_and(Watcher::is_joined);
        self.upnp = if self.relay.is_some() {
            WatchUpnp::Mapped
        } else if joined {
            self.upnp_held = false;
            self.upnp_drop = true;
            WatchUpnp::NoRelay
        } else {
            WatchUpnp::Waiting
        };
    }

    /// 割り当ての取り下げを頼むかどうか。trueを返すのは1回だけ。通信層が`upnp::Handle::discard`で消す。
    pub fn take_upnp_drop(&mut self) -> bool {
        std::mem::take(&mut self.upnp_drop)
    }

    /// 受けたパケット1通を処理する。戻り値: 記録をリングへ移したかどうか。trueなら呼び手は記録を待っているゲームのスレッドを再開させる。
    pub fn on_datagram<O: Outlet>(
        &mut self,
        from: SocketAddr,
        bytes: &[u8],
        t_us: u64,
        out: &mut O,
    ) -> bool {
        if self.done || self.feed.end_request().is_some() {
            return false;
        }
        let now = ms(t_us);
        self.adopt(now);
        let Some(w) = self.watcher.as_mut() else {
            return false;
        };
        let to = self
            .relay
            .as_deref()
            .map_or(Route::Watcher, |r| route(r, from, bytes));
        match (to, self.relay.as_mut()) {
            (Route::Relay, Some(r)) => {
                r.on_datagram(from, bytes, now, out);
            }
            (Route::Drop, _) => {}
            _ => w.on_datagram(from, bytes, now, out),
        }
        self.note_parent();
        self.settle(t_us)
    }

    /// 受信スレッドの周回ごとの処理。新しい受け取りとの交代・JOINの再送とACK・子への配信・観戦を終える処理をする。
    pub fn service<O: Outlet>(&mut self, now_us: u64, out: &mut O) {
        #[cfg(test)]
        if self.panic_on_service.load(Ordering::Relaxed) {
            panic!("観戦者の受け取りの検査用のパニック");
        }
        if self.done {
            return;
        }
        if let Some(bye) = self.feed.end_request() {
            self.done = true;
            self.leave(bye, out);
            return;
        }
        let now = ms(now_us);
        self.adopt(now);
        if let Some(w) = self.watcher.as_mut() {
            w.poll(now, out);
            self.note_parent();
            self.on_mismatch(now, out);
            self.settle(now_us);
            if let (Some(w), Some(r)) = (self.watcher.as_mut(), self.relay.as_mut()) {
                tend_relay(w, r, now, out);
                r.poll(now, out);
            }
            self.settle_upnp();
            self.tend_announce(now, out);
            self.publish_tree();
        }
    }

    /// 親が替わったら（epochが進んだら）、今の親から来た記録がリングに入り始める位置を`parent_from`に残す。
    /// 組み立てが持っている記録（`ack`より先の飛び飛びのものも含む）は前の親から来たものなのでその数を飛ばす。
    /// 飛び飛びの間を今の親が埋めた分も前の親の分に数えることになる。今の親を誤って疑わないため。
    fn note_parent(&mut self) {
        let Some(w) = self.watcher.as_deref() else {
            return;
        };
        if w.epoch() != self.seen_epoch {
            self.seen_epoch = w.epoch();
            let held = w
                .stored_end()
                .wrapping_sub(w.ack())
                .wrapping_add(w.pending() as u32);
            self.parent_from = self.feed.written_pos().wrapping_add(held);
        }
    }

    /// 照合のずれの連絡が来ていれば処理する。次の条件が揃ったら元のホストへ直接戻り、以後は中継役を親にしない:
    /// - 親が中継役
    /// - ずれた記録が今の親から来た
    /// - そのマッチでポーズが崩れていない
    ///
    /// 前の親が運んだ記録や手元のポーズの崩れによるずれは今の親を疑う理由にならない。
    fn on_mismatch<O: Outlet>(&mut self, now: u32, out: &mut O) {
        let Some((pos, broken)) = self.feed.take_mismatch() else {
            return;
        };
        let Some(w) = self.watcher.as_mut() else {
            return;
        };
        if w.parent_is_home() {
            return;
        }
        // 位置の差はリングの長さより十分小さいので1周していても符号で前後が分かる。
        let fresh = pos.wrapping_sub(self.parent_from) as i32 >= 0;
        if fresh && !broken && w.return_on_mismatch(now, out) {
            self.note_parent();
        } else {
            self.mismatch_stays += 1;
        }
    }

    /// 候補かネットワーク種別のフラグが変わったら接続した後にJOINで元のホストへ知らせる。`JOIN_RESEND_MS`おきに`ANNOUNCE_ROUNDS`回送る。
    /// 接続する前に再送したJOINが今の値を載せていても送る。そのJOINが失われてホストが前のJOINで受け入れていると古い値が残るため。
    /// 中継役になった後は送らない。割り当てで外への送信元が変わる機器ではホストが別の送信元のJOINを2つ目の経路と見てしまうため（推定）。
    /// 中継役かどうかは依頼を受けたことがあるかで見る。子は依頼を通らないと入れない。
    fn tend_announce<O: Outlet>(&mut self, now: u32, out: &mut O) {
        if self.relay.is_none() {
            return;
        }
        let Some(w) = self.watcher.as_mut() else {
            return;
        };
        if self.announce_due && w.is_joined() {
            self.announce_due = false;
            self.announce_left = ANNOUNCE_ROUNDS;
            self.announce_at = now;
        }
        if self.announce_left == 0 || (now.wrapping_sub(self.announce_at) as i32) < 0 {
            return;
        }
        let relaying = w.tree_counts().admits_taken > 0;
        if relaying || !w.announce(out) {
            self.announce_left = 0;
            self.announces_skipped += 1;
            return;
        }
        self.announces_sent += 1;
        self.announce_left -= 1;
        self.announce_at = now.wrapping_add(JOIN_RESEND_MS);
    }

    /// 観戦者の処理がパニックしたときと受信スレッドが止まるときに呼ぶ。中継の配信側があれば親へBYE、子へREHOMEを送る。
    /// 子は応答がなくなるのを待たずに元のホストへ戻れる。中継の配信側がなければ何も送らない。
    pub fn abandon<O: Outlet>(&mut self, out: &mut O) {
        if self.done || self.relay.is_none() {
            return;
        }
        self.done = true;
        self.leave(None, out);
    }

    /// 観戦を終える。親へBYEを送り、中継の配信側があれば子へREHOMEを送る。BYEが先ならホストは中継役を外して戻ってくる子の枠を取り置ける。
    fn leave<O: Outlet>(&mut self, bye: Option<ByeReason>, out: &mut O) {
        let Some(w) = self.watcher.as_deref_mut() else {
            return;
        };
        match (bye, self.relay.as_deref_mut()) {
            (Some(r), relay) => leave_tree(w, relay, r, out),
            // ホストから何も届かないときや受け取りが止まったとき。子は元のホストへ戻し、親にも抜けたことを知らせる。
            (None, Some(relay)) => leave_tree(w, Some(relay), ByeReason::Cancelled, out),
            (None, None) => {}
        }
        self.publish_tree();
    }

    /// 接続の状態と集計を`WatchFeed`へ渡し、連続になった記録をリングへ移す。中継の配信側にも渡す。戻り値: 記録を移したかどうか。
    fn settle(&mut self, t_us: u64) -> bool {
        let Some(w) = self.watcher.as_mut() else {
            return false;
        };
        if !self.feed.is_joined()
            && let Some(a) = w.host_addr()
        {
            self.slot.set_via_v6(a.is_ipv6());
            self.feed.set_joined(a, ms(t_us));
            self.slot.mark_joined();
        }
        if !w.is_joined() && w.host_bye() == Some(ByeReason::Cancelled) {
            self.slot.mark_full_before_join();
        }
        self.feed.set_refused(w.refused_after_join());
        self.feed.set_heard(w.last_heard());
        let jumps = w.assembler_counts().jumps;
        if jumps != self.seen_jumps {
            self.seen_jumps = jumps;
            self.jump = true;
        }
        let mut moved = false;
        while self.feed.has_room() {
            let Some((idx, rec)) = w.pop_indexed() else {
                break;
            };
            if let Some(r) = self.relay.as_mut() {
                r.push_at(idx, rec);
            }
            self.feed.push(&rec, self.jump, t_us as u32);
            self.jump = false;
            moved = true;
        }
        if w.pending() > 0 {
            // リングに空きがない。約1時間ぶんの記録が使われていない。ゲームのスレッドが観戦をやめる。
            self.feed.mark_full();
        }
        self.feed.publish_counts(&w.counts(), &w.assembler_counts());
        moved
    }

    /// 中継の集計を`WatchFeed`へ渡す（本ログ用）。
    fn publish_tree(&self) {
        let Some(w) = self.watcher.as_deref() else {
            return;
        };
        let side = self.relay.as_deref().map(|r| {
            let c = r.counts();
            RelaySideCounts {
                children: r.spectator_count() as u64,
                pushed: c.pushed,
                relay_jumps: c.relay_jumps,
                joined: c.joined,
                left: c.left,
                silenced: c.silenced,
                not_admitted: c.not_admitted,
                packets_sent: c.packets_sent,
                records_sent: c.records_sent,
                resends: c.resends,
                rehomes_sent: c.rehomes_sent,
                punches_sent: c.punches_sent,
            }
        });
        self.feed.publish_relay(&RelayCounts {
            enabled: self.slot.relay_enabled(),
            failed: u64::from(self.slot.relay_failed()),
            epoch: u64::from(w.epoch()),
            parent_is_home: w.parent_is_home(),
            direct_only: w.direct_only(),
            refused: w.refused_after_join(),
            tree: w.tree_counts(),
            side,
            mismatch_stays: self.mismatch_stays,
            upnp: self.upnp,
            announces_sent: self.announces_sent,
            announces_skipped: self.announces_skipped,
        });
    }

    #[cfg(test)]
    pub(crate) fn watcher_for_test(&self) -> Option<&Watcher> {
        self.watcher.as_deref()
    }

    /// 検査だけ: 今の親から来た記録がリングに入り始める位置。
    #[cfg(test)]
    pub(crate) fn parent_from_for_test(&self) -> u32 {
        self.parent_from
    }
}

#[cfg(test)]
mod tests {
    use higanr_core::auth::Secret;
    use higanr_core::seal::{DirKeys, KeySeed, Sender, Seq};
    use higanr_core::spectate::RelayKey;
    use higanr_core::wire::{MAX_DATAGRAM, Message, Record, SpectatePair, SpectateStream};

    use super::*;

    const SESSION: u32 = 0x5EC7_0C01;
    const FROM: SocketAddr = SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)),
        41_401,
    );

    fn sealed(msg: &Message) -> Vec<u8> {
        let keys = DirKeys::from_raw([0x51; 32], [0x51; 32]);
        let mut b = [0u8; MAX_DATAGRAM];
        let n = wire::seal(
            &keys.sealer(Sender::Spectator),
            &Seq::new(),
            SESSION,
            msg,
            &mut b,
        )
        .expect("封じられる");
        b[..n].to_vec()
    }

    #[test]
    fn a_pair_is_dropped_and_other_sealed_messages_from_strangers_go_to_the_watcher() {
        let relay = SpectateHost::relay_with_capacity(
            SESSION,
            Secret([0x3C; 16]),
            RelayKey::new(&KeySeed([7; 32])),
            64,
        );
        let pair = sealed(&Message::SpectatePair(SpectatePair {
            turn: 1,
            pair: 0,
            second: false,
        }));
        assert_eq!(route(&relay, FROM, &pair), Route::Drop);
        let stream = sealed(&Message::SpectateStream(SpectateStream {
            first: 0,
            reset: true,
            cookie: None,
            count: 0,
            records: [Record::FILLER; wire::MAX_STREAM_RECORDS],
        }));
        assert_eq!(route(&relay, FROM, &stream), Route::Watcher);
        let bye = sealed(&Message::Bye(ByeReason::Finished));
        assert_eq!(
            route(&relay, FROM, &bye),
            Route::Watcher,
            "子でない送り元の BYE は親の BYE"
        );
    }
}
