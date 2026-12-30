//! 対戦のホストの側で観戦者へ試合の記録を配信する。どう送るかはcoreの`SpectateHost`が決め、ここはソケット・リングバッファ・集計をつなぐ。
//! 1. ゲームのスレッドが確定した入力などの記録をリングバッファ（`spectate_ring.rs`）に書く
//! 2. 受信スレッドが周回ごとに記録を取り出して`SpectateHost`に積み、観戦者へ送る（`SpectateSender::tick`）
//! 3. 観戦者から届いたパケットも受信スレッドが処理する（`SpectateSender::on_recv`）
//!
//! ゲームのスレッドはリングバッファに書くだけで観戦者を待たない。観戦者が遅れても消えても対戦は遅れない。
//! 受信スレッドが1周するのはパケットが届いたときと受信の待ち（`net_udp::RECV_POLL`の50 ms）が切れたとき。対戦の相手のパケットが途切れると間隔が空き、観戦者への遅れが延びる。
//!
//! - 対戦との区別: 観戦用のsession_idは対戦とは**別に**生成する。`net_udp`はパケットのsession_idでどちらへ渡すかを決める
//! - 接続コード: 観戦用のコードは種別が3（`code::Side::Spectate`）なので対戦のコードとして貼っても`WrongSide`で断られる
//! - IPv6: `SpectateSender`は1つだけで、IPv4とIPv6の受信スレッドがロックを待たずに共有する。送るソケットは宛先で選ぶ（`Socks`）
//! - 穴あけ: 配信する側のスレッド（`spectate_offer.rs`）が観戦者の返答を検証して`Shared::request_punch`で頼む。受信スレッドが観戦者の候補へ4バイトのパケットを送り、JOINが届いた送信元への分は止める
//!
//! iniの`[spectate]`で開いた観戦が対応していないこと: 期限が切れたコードの書き直し・STUNで調べたアドレスをコードに載せること（LANとloopbackだけ）・ローダーのウィンドウへのコードの受け渡し。
//! ゲーム内のメニューで開いた観戦（`code_side = game`）では`spectate_offer::arm`がSTUNのアドレスも載せ、マッチのホストが観戦用のルームに入るたびに新しい期限のコードをルームサーバーへ登録する。
#![forbid(unsafe_code)]

use std::net::{SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, TryLockError};

use higanr_core::auth::Secret;
use higanr_core::candidate::{Candidate, Candidates, same_endpoint};
use higanr_core::code::{self, Code, CodeError};
use higanr_core::guard::{self, Scope};
use higanr_core::handshake::Name;
use higanr_core::link::Outlet;
use higanr_core::seal::PUBLIC_LEN;
use higanr_core::spectate::{
    HostConfig, HostCounts, HostEvent, MAX_SPECTATORS, PunchPlan, SpectateHost,
};
use higanr_core::spectate_rate::ThrottleCounts;
use higanr_core::wire::{self, ByeReason, PeekedType, Record};

use crate::net_config::NetSettings;
use crate::net_udp::RecvThread;
use crate::netplay::NetPlay;
use crate::spectate_offer::{OfferCounts, OfferShared};
use crate::spectate_ring::{RingCounts, SpectateRing};

/// 観戦者のツリーと上り回線の測定の行の先頭。接続の終わりのまとめがこの文字で行を選ぶ。
pub const TREE_ROW_HEAD: &str = "観戦者のツリー:";
pub const MEASURE_ROW_HEAD: &str = "上り回線速度の測定:";

/// 観戦用のコードを書くファイルの名前。接続コードと同じフォルダに置く。
pub const SPECTATE_CODE_FILE: &str = "spectate_code.txt";

/// 送ったパケットの数。`refused`はネットワークの範囲の外なので送らなかった数、`errors`は送信に失敗した数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SendCounts {
    pub sent: u32,
    /// `sent`のうちIPv6の宛先へ送った分。
    pub sent_v6: u32,
    pub refused: u32,
    pub errors: u32,
}

/// 受けた観戦のパケットの数。観戦者がIPv4とIPv6のどちらで届いているかを見る。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ViaCounts {
    pub recv_v4: u32,
    pub recv_v6: u32,
    /// キュー（`net_udp::SpectateSlot`）が溢れて捨てたパケットの数。受信スレッドが数えるので`SpectateSender`は書かない。
    pub queue_dropped: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PunchCounts {
    /// 依頼（`Shared::request_punch`）を受けて穴あけの予定を作った数。
    pub started: u32,
    /// 送った穴あけのパケットの数。ネットワークの範囲の外なので送らなかった分は`SendCounts::refused`。
    pub sent: u32,
    /// 観戦者のJOINが届いたので穴あけを止めた数。
    pub stopped: u32,
    /// 予定の枠が全部送っている途中だったのでいちばん先まで送った予定を捨てて使った数。
    pub evicted: u32,
}

/// 本ログに出す観戦の集計。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Snapshot {
    pub host: HostCounts,
    pub spectators: u32,
    /// `spectators`のうちIPv6で接続している人数。
    pub spectators_v6: u32,
    /// `spectators`のうち中継役の人数。
    pub relays: u32,
    pub ring: RingCounts,
    pub send: SendCounts,
    pub via: ViaCounts,
    pub punch: PunchCounts,
    /// 配信する側のスレッド（`spectate_offer.rs`）の数。その用意がない実行（`armed`がfalse）では行に出さない。
    pub offer: OfferCounts,
    /// 観戦の処理でパニックして観戦だけを止めたかどうか（`net_udp::run_spectate`）。ほかの値は止まる前のまま残る。
    pub stopped: bool,
    /// 観戦者への送信量の調整。
    pub rate: RateSnap,
}

/// 観戦者への送信量の調整（`spectate_rate::Throttle`）の集計。対戦の往復の時間が延びたら観戦者への送信を減らす。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RateSnap {
    pub throttle: ThrottleCounts,
    /// `level_ppm`: 全体の上限に今掛けている割合（100万分率） / `paused`: 追いついている観戦者への送信も止めているかどうか
    pub level_ppm: u32,
    pub paused: bool,
    /// 往復の時間の測定値が新しくなった回数。
    pub delays: u64,
}

impl Snapshot {
    /// 本ログの観戦の集計。ツリーと測定の行は数があるときだけ、送信量の調整の行は`detail`のときだけ付ける。
    pub fn lines(&self, detail: bool) -> String {
        let mut out = self.text();
        for extra in [self.tree_text(), self.measure_text()]
            .into_iter()
            .flatten()
        {
            out.push('\n');
            out.push_str(&extra);
        }
        if detail {
            out.push('\n');
            out.push_str(&self.rate_text());
        }
        out
    }

    /// 観戦者のツリーの行。数が全部0で中継役もいなければ`None`。
    pub fn tree_text(&self) -> Option<String> {
        let h = &self.host;
        let counts = [
            h.intros,
            h.intro_resends,
            h.admit_resends,
            h.intros_expired,
            h.not_admitted,
            h.rehomes_sent,
            h.reserved_used,
            h.descendants_clamped,
            h.relay_jumps,
            h.punches_sent,
            h.swaps,
            h.swap_freed,
            u64::from(self.relays),
        ];
        if counts.iter().all(|&n| n == 0) {
            return None;
        }
        let swaps = if h.swaps + h.swap_freed > 0 {
            format!(
                " / マッチの切れ目の入れ替え {}（空いた直接接続の枠 {}）",
                h.swaps, h.swap_freed
            )
        } else {
            String::new()
        };
        Some(format!(
            "{TREE_ROW_HEAD} 中継役 {} 人 / 中継役への振り分け {}（再送 {}・期限切れ {}） / 受け入れ依頼の再送 {} / 確保済みの枠での受け入れ {} / 中継役が子へ送った付け替え指示 {} / 中継役の記録の積み直し {} / 子の数の申告の上限超え {} / 依頼のない JOIN {} / 外した中継役の子へ送った穴あけパケット {}{swaps}",
            self.relays,
            h.intros,
            h.intro_resends,
            h.intros_expired,
            h.admit_resends,
            h.reserved_used,
            h.rehomes_sent,
            h.relay_jumps,
            h.descendants_clamped,
            h.not_admitted,
            h.punches_sent,
        ))
    }

    /// 上り回線の測定の行。数が全部0なら`None`。
    pub fn measure_text(&self) -> Option<String> {
        let h = &self.host;
        if [
            h.measures,
            h.measure_resends,
            h.uplinks_measured,
            h.uplinks_unmeasured,
            h.pairs,
            h.pairs_dropped,
        ]
        .iter()
        .all(|&n| n == 0)
        {
            return None;
        }
        Some(format!(
            "{MEASURE_ROW_HEAD} 観戦者へ測定依頼を送った {}（測定依頼の再送 {}） / 速度の確定 {}・測定不能 {} / 観戦者から受けた測定パケット {}・捨てた測定パケット {}",
            h.measures,
            h.measure_resends,
            h.uplinks_measured,
            h.uplinks_unmeasured,
            h.pairs,
            h.pairs_dropped,
        ))
    }

    pub fn rate_text(&self) -> String {
        let r = &self.rate;
        let t = &r.throttle;
        format!(
            "観戦帯域の調整: 半減 {} 回 / 停止 {} 回 / 再開 {} 回 / 停止の合計 {} ms / RTT のサンプル {} / 現在の割合 {:.1}%{}",
            t.cuts,
            t.pauses,
            t.resumes,
            t.paused_ms,
            r.delays,
            f64::from(r.level_ppm) / 10_000.0,
            if r.paused { "（停止中）" } else { "" }
        )
    }

    pub fn text(&self) -> String {
        let h = &self.host;
        let r = &self.ring;
        let s = &self.send;
        let v = &self.via;
        let line = format!(
            "観戦: 観戦者 {} 人（うち IPv6 の経路 {} 人。入った {} / 上限で断った {} / 鍵の計算の上限で断った {} / 自分で抜けた {} / 応答が無く外した {} / リングバッファの溢れで全員外した {} / IPv4 と IPv6 の両方で入った同じ観戦者の返事の無い方を外した {}） / 積んだ記録 {}（ゲームのリングバッファで捨てた {}・欠け {} 回） / 送った記録 {}（{} 通・送り直し {} 通・送り直した記録 {}（うち後ろが届いて時計を待たずに {}）・生きている合図 {}・リングバッファから落ちて飛ばした {}・追いつきの送りを上限で次の周回へ回した {}） / 受けた ACK {}（積んだより先の嘘 {}・受け取れた範囲の嘘 {}・クッキーを返さず捨てた {}） / 捨てた受信（HGRT でない {}・別の session {}・タグ {}・読めない {}・バージョン違い {}・受けない type {}・知らない観戦者 {}） / 受けた観戦のデータグラム（IPv4 {}・IPv6 {}。錠待ちの列が溢れて捨てた {}） / 送り口 {} 通（うち IPv6 {}・ガードで止めた {}・誤り {}）",
            self.spectators,
            self.spectators_v6,
            h.joined,
            h.refused_full,
            h.join_throttled,
            h.left,
            h.silenced,
            h.overflows,
            h.twins_dropped,
            h.pushed,
            r.dropped_full + r.dropped_gap,
            r.gaps,
            h.records_sent,
            h.packets_sent,
            h.resends,
            h.records_resent,
            h.records_fast,
            h.heartbeats,
            h.jumps,
            h.deferred,
            h.acks,
            h.acks_clamped,
            h.sacks_clamped,
            h.cookie_refused,
            h.not_hgrt,
            h.wrong_session,
            h.bad_tag,
            h.undecodable,
            h.other_version,
            h.unexpected,
            h.unknown_spectator,
            v.recv_v4,
            v.recv_v6,
            v.queue_dropped,
            s.sent,
            s.sent_v6,
            s.refused,
            s.errors,
        );
        // 配信する側の用意がない実行（iniの`[spectate]`で開いた観戦）では穴あけもしないので付けない。
        let offer = if self.offer.armed {
            let p = &self.punch;
            format!(
                "{} / 穴あけ（予定作成 {}・送信 {} 通・観戦者の JOIN で停止 {}・送信途中で押し出し {}）",
                self.offer.text(),
                p.started,
                p.sent,
                p.stopped,
                p.evicted
            )
        } else {
            String::new()
        };
        let stopped = if self.stopped {
            " / パニックで観戦を止めた（対戦は続く）"
        } else {
            ""
        };
        format!("{line}{offer}{stopped}")
    }
}

/// 受信スレッドとほかのスレッドの受け渡し。
/// - 集計（`snap`）: 受信スレッドが書き、読み取りのスレッドが読む
/// - 穴あけの依頼（`punch`）: 配信する側のスレッドが書き、受信スレッドが取る
///
/// どちらのロックも短いコピーの間だけ取る。
#[derive(Debug, Default)]
pub struct Shared {
    snap: Mutex<Snapshot>,
    /// 穴あけの依頼。受信スレッドが取るまで古い順にためる。
    punch: Mutex<PunchInbox>,
    /// 依頼の世代。依頼を書いた後に1進める。受信スレッドは周回ごとにこれだけを見て変わったときだけロックを取る。
    punch_gen: AtomicU32,
    /// 配信する側のスレッドの数・止めるフラグ・ハンドル。
    pub(crate) offer: OfferShared,
    /// 検査用。受信スレッドの1周で観戦に使った時間。
    #[cfg(test)]
    pub(crate) busy: BusyLog,
}

/// 受信スレッドが1周で観戦に使った時間（ns）。この間に届いた対戦の相手のパケットはOSのバッファで待つ。
/// `dgram`: 観戦者のパケットの処理（届いた周だけ） / `round`: パケットの処理と`tick`の合計
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct BusyLog {
    pub dgram: Mutex<Vec<u32>>,
    pub round: Mutex<Vec<u32>>,
}

impl Shared {
    /// 今の集計。配信する側の数は別のスレッドが書くのでアトミック変数から読んで入れる。
    pub fn get(&self) -> Snapshot {
        let mut s = *self.snap.lock().unwrap_or_else(|e| e.into_inner());
        s.offer = self.offer.counts();
        s
    }

    fn set(&self, s: Snapshot) {
        *self.snap.lock().unwrap_or_else(|e| e.into_inner()) = s;
    }

    /// 観戦者の候補への穴あけを頼む。配信する側のスレッドが呼ぶ。`candidates`はネットワークの範囲で絞ってあること。
    /// 受信スレッドが次の周回で受け取る。
    pub fn request_punch(&self, candidates: Candidates) {
        self.punch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(candidates);
        // 依頼を書いた後に進める。受信スレッドは世代が変わったのを見てからロックを取る。
        self.punch_gen.fetch_add(1, Ordering::Release);
    }

    /// `seen`より新しい依頼があれば古い順に`f`へ渡す。受信スレッドが呼ぶ。ロックが取れなければ待たずに次の周回に回す。
    fn take_punch(&self, seen: &mut u32, f: impl FnMut(Candidates)) {
        let generation = self.punch_gen.load(Ordering::Acquire);
        if generation == *seen {
            return;
        }
        let mut g = match self.punch.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        *seen = generation;
        g.drain(f);
    }

    /// 検査用。観戦者の数を直接設定する。
    #[cfg(test)]
    pub(crate) fn set_spectators(&self, n: u32) {
        self.snap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .spectators = n;
    }

    pub fn stop_offer(&self) {
        self.offer.stop_and_join();
    }

    #[cfg(test)]
    pub fn offer_stopped(&self) -> bool {
        self.offer.stopped()
    }

    #[cfg(test)]
    pub fn punch_generation(&self) -> u32 {
        self.punch_gen.load(Ordering::Acquire)
    }

    /// 検査用。受信スレッドがまだ取っていない依頼のうちいちばん新しいもの。
    #[cfg(test)]
    pub fn peek_punch(&self) -> Option<Candidates> {
        self.punch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .items
            .iter()
            .rev()
            .flatten()
            .next()
            .copied()
    }
}

/// 穴あけの予定の数。観戦者1人に1つ使うので観戦者の上限と同じ。
pub const PUNCH_PLANS: usize = MAX_SPECTATORS;

/// 受信スレッドが取るまでの穴あけの依頼。`PUNCH_PLANS`件を越えたら古い方から捨てる。
/// 受信スレッドは周回ごとに取るので観戦者が一斉に返答しても越えない。
#[derive(Debug, Default)]
struct PunchInbox {
    items: [Option<Candidates>; PUNCH_PLANS],
}

impl PunchInbox {
    fn push(&mut self, c: Candidates) {
        if let Some(free) = self.items.iter_mut().find(|s| s.is_none()) {
            *free = Some(c);
            return;
        }
        self.items.rotate_left(1);
        if let Some(last) = self.items.last_mut() {
            *last = Some(c);
        }
    }

    fn drain(&mut self, mut f: impl FnMut(Candidates)) {
        for s in &mut self.items {
            if let Some(c) = s.take() {
                f(c);
            }
        }
    }
}

/// 観戦者1人分の穴あけの予定。`cands`は同じ観戦者がもう一度依頼してきたことを見分けるのに使う。
struct PunchSlot {
    plan: PunchPlan,
    cands: Candidates,
}

impl PunchSlot {
    fn none() -> Self {
        Self {
            plan: PunchPlan::none(),
            cands: Candidates::EMPTY,
        }
    }

    /// 候補の集まりが同じかどうか（順は問わない）。同じルーターの後ろに別の観戦者がいると公開側の候補だけが重なるので全部が同じときだけtrueにする。
    fn same_candidates(&self, c: &Candidates) -> bool {
        let (a, b) = (self.cands.as_slice(), c.as_slice());
        let has = |list: &[Candidate], x: SocketAddr| list.iter().any(|y| same_endpoint(x, y.addr));
        !a.is_empty() && a.iter().all(|x| has(b, x.addr)) && b.iter().all(|y| has(a, y.addr))
    }
}

/// 観戦者ごとの穴あけの予定。依頼が来たら次の順で枠を選ぶ:
/// 1. 同じ観戦者（候補の集まりが同じ）の枠。予定を作り直す
/// 2. 空きの枠か送り終えた枠
/// 3. いちばん先まで送った枠。その予定は捨てる
struct PunchPlans {
    slots: [PunchSlot; PUNCH_PLANS],
}

impl PunchPlans {
    fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| PunchSlot::none()),
        }
    }

    /// 依頼から予定を作る。戻り値: 送っている途中の予定を捨てたかどうか。
    fn adopt(&mut self, c: Candidates, now: u32) -> bool {
        let same = self.slots.iter().position(|s| s.same_candidates(&c));
        let free = || self.slots.iter().position(|s| s.plan.is_done());
        let oldest = || {
            self.slots
                .iter()
                .enumerate()
                .max_by_key(|(i, s)| (s.plan.rounds_sent(), std::cmp::Reverse(*i)))
                .map(|(i, _)| i)
        };
        let (i, evicted) = match same.or_else(free) {
            Some(i) => (i, false),
            None => (oldest().unwrap_or(0), true),
        };
        if let Some(s) = self.slots.get_mut(i) {
            *s = PunchSlot {
                plan: PunchPlan::new(&c, now),
                cands: c,
            };
        }
        evicted
    }

    /// 全部の予定を進める。戻り値は送ったパケットの数。
    fn poll<O: Outlet>(&mut self, now: u32, out: &mut O) -> usize {
        self.slots.iter_mut().map(|s| s.plan.poll(now, out)).sum()
    }

    /// `from`への穴あけを止める。JOINが届いたときに呼ぶ。戻り値は止めた予定の数。
    fn stop_for(&mut self, from: SocketAddr) -> u32 {
        let mut n = 0;
        for s in &mut self.slots {
            if s.plan.stop_for(from) {
                n += 1;
            }
        }
        n
    }
}

/// 送信に使うソケット。宛先がIPv6なら`v6`、ほかは`primary`を使う。`v6`がなければどちらも`primary`になる。
/// IPv4とIPv6のどちらの受信スレッドから呼ばれても同じ2つを渡す。
#[derive(Clone, Copy)]
pub struct Socks<'a> {
    pub primary: &'a UdpSocket,
    pub v6: Option<&'a UdpSocket>,
}

impl<'a> Socks<'a> {
    pub fn pick(&self, to: SocketAddr) -> &'a UdpSocket {
        match (to.is_ipv6(), self.v6) {
            (true, Some(s6)) => s6,
            _ => self.primary,
        }
    }
}

/// IPv6のソケットがないとき（IPv4だけの実行と検査）。
impl<'a> From<&'a UdpSocket> for Socks<'a> {
    fn from(primary: &'a UdpSocket) -> Self {
        Socks { primary, v6: None }
    }
}

/// coreが作ったパケットの送信先。宛先がネットワークの範囲の中かどうかを送る直前に`GameNet::may_send`と同じ関数で調べる。
struct SockOut<'a> {
    socks: Socks<'a>,
    scope: Scope,
    counts: &'a mut SendCounts,
}

impl Outlet for SockOut<'_> {
    fn send(&mut self, to: SocketAddr, bytes: &[u8]) {
        if !guard::allows(self.scope, to) {
            self.counts.refused = self.counts.refused.saturating_add(1);
            return;
        }
        match self.socks.pick(to).send_to(bytes, to) {
            Ok(_) => {
                self.counts.sent = self.counts.sent.saturating_add(1);
                if to.is_ipv6() {
                    self.counts.sent_v6 = self.counts.sent_v6.saturating_add(1);
                }
            }
            Err(_) => self.counts.errors = self.counts.errors.saturating_add(1),
        }
    }
}

/// 観戦者へ配信する側の本体。受信スレッドが`net_udp::SpectateSlot`のロックを取って呼ぶ。
pub struct SpectateSender {
    host: SpectateHost,
    ring: Arc<SpectateRing>,
    scope: Scope,
    session_id: u32,
    send: SendCounts,
    via: ViaCounts,
    /// 観戦者のNATに穴をあける予定。依頼がない間は何も送らない。
    punch: PunchPlans,
    /// 最後に受け取った依頼の世代（`Shared::punch_gen`）。
    punch_seen: u32,
    punch_counts: PunchCounts,
    /// 最後に`shared`へ書いた集計。変わったときだけ書くために持つ。
    published: Option<Snapshot>,
    shared: Arc<Shared>,
    /// 検査用。この周で観戦者のパケットに使った時間（ns）。次の`tick`が`BusyLog::round`に足して0に戻す。
    #[cfg(test)]
    carry_ns: u32,
    /// 検査用。次の`tick`でパニックさせる。観戦だけが止まって対戦の受信が続くかを見る。
    #[cfg(test)]
    pub(crate) panic_on_tick: bool,
}

impl SpectateSender {
    pub fn new(
        cfg: HostConfig,
        ring: Arc<SpectateRing>,
        scope: Scope,
        shared: Arc<Shared>,
    ) -> Self {
        Self::with_host(SpectateHost::new(cfg), cfg.session_id, ring, scope, shared)
    }

    pub fn with_host(
        host: SpectateHost,
        session_id: u32,
        ring: Arc<SpectateRing>,
        scope: Scope,
        shared: Arc<Shared>,
    ) -> Self {
        Self {
            host,
            ring,
            scope,
            session_id,
            send: SendCounts::default(),
            via: ViaCounts::default(),
            punch: PunchPlans::new(),
            punch_seen: 0,
            punch_counts: PunchCounts::default(),
            published: None,
            shared,
            #[cfg(test)]
            carry_ns: 0,
            #[cfg(test)]
            panic_on_tick: false,
        }
    }

    pub fn session_id(&self) -> u32 {
        self.session_id
    }

    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// 対戦の往復の時間の測定値（ゲームのスレッドが測る）を渡す。`net_udp`が`tick`の前に呼ぶ。
    pub fn note_delay(&mut self, snap: Option<higanr_core::rtt_probe::DelaySnapshot>) {
        self.host.note_delay(snap);
    }

    /// 自分の上り回線の速さ（B/s）を渡す。接続時に相手が測った値で、0 = 分からない。`note_delay`と一緒に呼ぶ。
    pub fn note_host_uplink(&mut self, bps: u32) {
        self.host.note_host_uplink(bps);
    }

    #[cfg(test)]
    pub fn host_uplink(&self) -> u32 {
        self.host.host_uplink()
    }

    /// 検査用。`RateSnap`の`level_ppm`と`paused`。
    #[cfg(test)]
    pub fn throttle_state(&self) -> (u32, bool) {
        self.host.throttle_state()
    }

    /// 検査と実機のテスト用。上り回線の測定で使えるペアが2つ以上あれば測った値の代わりに`bps`（B/s）を使う。片方の回線を太く見せるため。
    /// 値はiniの`[spectate] fake_uplink`。
    pub fn set_fake_uplink(&mut self, bps: Option<u32>) {
        self.host.set_fake_uplink(bps);
    }

    /// 検査用。iniの`fake_uplink`がcoreまで届いたかを見る。
    #[cfg(test)]
    pub fn fake_uplink(&self) -> Option<u32> {
        self.host.fake_uplink()
    }

    /// 受信スレッドが読んだパケット1つを処理する。`t_us`は読んだ時刻（µs）。
    /// 上り回線の測定のパケット（PAIR）だけは届いた間隔から速さを測るのでµsのまま渡す。
    /// 集計はここでは書かない。続けて届いたときに毎回数え直さないよう次の`tick`が1回書く。
    pub fn on_recv<'a>(
        &mut self,
        socks: impl Into<Socks<'a>>,
        from: SocketAddr,
        bytes: &[u8],
        t_us: u64,
    ) {
        let now = (t_us / 1_000) as u32;
        self.dispatch(socks.into(), from, bytes, now, Some(t_us));
    }

    /// 時刻をmsで渡す検査用の入口。測定のパケット（PAIR）は`Unexpected`で捨てる。製品は`on_recv`を使う。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn on_datagram<'a>(
        &mut self,
        socks: impl Into<Socks<'a>>,
        from: SocketAddr,
        bytes: &[u8],
        now: u32,
    ) {
        self.dispatch(socks.into(), from, bytes, now, None);
        self.publish();
    }

    fn dispatch(
        &mut self,
        socks: Socks<'_>,
        from: SocketAddr,
        bytes: &[u8],
        now: u32,
        t_us: Option<u64>,
    ) {
        #[cfg(test)]
        let began = std::time::Instant::now();
        let recv = if from.is_ipv6() {
            &mut self.via.recv_v6
        } else {
            &mut self.via.recv_v4
        };
        *recv = recv.saturating_add(1);
        if let Some(t_us) = t_us
            && wire::peek_type(bytes) == PeekedType::SpectatePair
        {
            self.host.on_pair(from, bytes, t_us);
        } else {
            let mut out = SockOut {
                socks,
                scope: self.scope,
                counts: &mut self.send,
            };
            let ev = self.host.on_datagram(from, bytes, now, &mut out);
            // JOINが届いたのでその送信元まではもう通っている。そこへの穴あけは止め、残りの候補へは続ける。
            // 中継役を紹介した観戦者もホストまでJOINが届いたので同じ。
            if matches!(
                ev,
                HostEvent::Joined | HostEvent::Refreshed | HostEvent::Introduced
            ) {
                let n = self.punch.stop_for(from);
                self.punch_counts.stopped = self.punch_counts.stopped.saturating_add(n);
            }
        }
        #[cfg(test)]
        {
            self.carry_ns = u32::try_from(began.elapsed().as_nanos()).unwrap_or(u32::MAX);
            self.shared
                .busy
                .dgram
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(self.carry_ns);
        }
    }

    /// リングバッファの記録を全部`SpectateHost`に積み、送るものを送って集計を書く。受信スレッドが周回ごとに呼ぶ。
    pub fn tick<'a>(&mut self, socks: impl Into<Socks<'a>>, now: u32) {
        let socks = socks.into();
        #[cfg(test)]
        if self.panic_on_tick {
            panic!("観戦のホストの検査用のパニック");
        }
        #[cfg(test)]
        let began = std::time::Instant::now();
        while let Some(p) = self.ring.pop() {
            if p.after_gap {
                // リングバッファが溢れて記録が欠けた後の最初の`Seg`。途中で切れたことを観戦者に知らせてから新しいマッチを積む。
                let _ = self.host.push(Record::End(ByeReason::Cancelled));
            }
            // 積めなかった分は`HostCounts`が数える（1マッチでホストのバッファが埋まったとき）。対戦は止めない。
            let _ = self.host.push(p.rec);
        }
        // 穴あけの依頼を受け取る。
        let (plans, counts) = (&mut self.punch, &mut self.punch_counts);
        self.shared.take_punch(&mut self.punch_seen, |c| {
            if plans.adopt(c, now) {
                counts.evicted = counts.evicted.saturating_add(1);
            }
            counts.started = counts.started.saturating_add(1);
        });
        let mut out = SockOut {
            socks,
            scope: self.scope,
            counts: &mut self.send,
        };
        self.host.poll(now, &mut out);
        let n = self.punch.poll(now, &mut out);
        self.punch_counts.sent = self
            .punch_counts
            .sent
            .saturating_add(u32::try_from(n).unwrap_or(u32::MAX));
        self.publish();
        #[cfg(test)]
        {
            let tick = u32::try_from(began.elapsed().as_nanos()).unwrap_or(u32::MAX);
            let round = tick.saturating_add(std::mem::take(&mut self.carry_ns));
            self.shared
                .busy
                .round
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(round);
        }
    }

    fn publish(&mut self) {
        let (mut spectators_v6, mut relays) = (0, 0);
        for (addr, ..) in self.host.spectators() {
            spectators_v6 += u32::from(addr.is_ipv6());
            relays += u32::from(self.host.is_relay_of(addr));
        }
        let snap = Snapshot {
            host: self.host.counts(),
            spectators: self.host.spectator_count() as u32,
            spectators_v6,
            relays,
            ring: self.ring.counts(),
            send: self.send,
            via: self.via,
            punch: self.punch_counts,
            // 配信する側の数は`Shared::get`が入れる。
            offer: OfferCounts::default(),
            stopped: false,
            rate: {
                let (level_ppm, paused) = self.host.throttle_state();
                RateSnap {
                    throttle: self.host.throttle_counts(),
                    level_ppm,
                    paused,
                    delays: self.host.delay_seen(),
                }
            },
        };
        if self.published != Some(snap) {
            self.shared.set(snap);
            self.published = Some(snap);
        }
    }
}

pub struct Prepared {
    pub ring: Arc<SpectateRing>,
    pub sender: SpectateSender,
    /// 観戦用の接続コード（`spectate_code.txt`の中身）。末尾の改行はファイルに書くときに足す。
    pub code_text: String,
    pub note: String,
}

/// 観戦用のsession_idを生成する。対戦のsession_id（iniに書いてあるとき）と同じ値は避ける。
/// `net_udp`はsession_idで対戦と観戦を分けるので同じだと対戦の相手のパケットが観戦の側へ渡る。
pub(crate) fn pick_session(
    draw: &mut impl FnMut() -> Result<u32, String>,
    match_session: Option<u32>,
) -> Result<u32, String> {
    for _ in 0..8 {
        let s = draw()?;
        if Some(s) != match_session {
            return Ok(s);
        }
    }
    Err("観戦用の session を対戦の session と別の値に決められません".to_string())
}

/// 観戦用の接続コード（種別3）を作る。期限は`unix`から`code::DEFAULT_TTL_SECS`秒後。
pub(crate) fn write_code(
    session_id: u32,
    secret: Secret,
    name: Name,
    candidates: Candidates,
    unix: u64,
    host_public: &[u8; PUBLIC_LEN],
) -> Result<String, CodeError> {
    code::write_spectate(
        &Code {
            side: code::Side::Spectate,
            session_id,
            secret: Some(secret),
            name,
            nat: higanr_core::nat::NatMark::UNKNOWN,
            candidates,
            expires: unix.saturating_add(code::DEFAULT_TTL_SECS),
        },
        host_public,
    )
}

/// 観戦用のsession_idをOSの乱数で生成する。同じ値を避けるのは`pick_session`。
pub(crate) fn draw_watch_session() -> Result<u32, String> {
    let mut b = [0u8; 4];
    if !crate::net_win::os_random(&mut b) {
        return Err("観戦用の session を OS の乱数で決められません".to_string());
    }
    Ok(u32::from_le_bytes(b))
}

/// `prepare`の本体。検査で乱数と時刻を替えられるように分けてある。
/// `local`: コードの候補に載せる自分の受信ソケットのアドレス / `now_unix`: コードの期限を数え始める時刻
pub fn prepare_with(
    s: &NetSettings,
    local: SocketAddr,
    now_unix: u64,
    mut draw_session: impl FnMut() -> Result<u32, String>,
    draw_secret: impl FnOnce() -> Result<Secret, String>,
) -> Result<Prepared, String> {
    let session_id = pick_session(&mut draw_session, s.session_id)?;
    let secret = draw_secret()?;
    // 暗号化の使い捨ての鍵。観戦を開くたびに生成し、公開鍵を観戦用のコードに載せる。
    // 同じ`host`からコードを作るのでコードの公開鍵とここの秘密鍵は必ず対になる。
    let host = HostConfig {
        session_id,
        secret,
        key_seed: crate::net_udp::draw_key_seed()?,
    };
    let candidates = NetSettings::own_candidates(local, None, None)?;
    let code_text = write_code(
        session_id,
        secret,
        Name::new(&s.name),
        candidates,
        now_unix,
        &host.public(),
    )
    .map_err(|e| format!("観戦用のコードを書けません: {e:?}"))?;
    let ring = Arc::new(SpectateRing::new());
    let mut sender = SpectateSender::new(
        host,
        Arc::clone(&ring),
        s.scope,
        Arc::new(Shared::default()),
    );
    sender.set_fake_uplink(s.spectate.as_ref().and_then(|x| x.fake_uplink));
    Ok(Prepared {
        ring,
        sender,
        code_text,
        note: format!(
            "観戦のホストを用意した（観戦用の session 0x{session_id:08X}・候補 {local}・{SPECTATE_CODE_FILE} の期限 {}）",
            code::span_text(code::DEFAULT_TTL_SECS)
        ),
    })
}

pub fn prepare(s: &NetSettings, local: SocketAddr) -> Result<Prepared, String> {
    prepare_with(
        s,
        local,
        crate::net_udp::now_unix(),
        draw_watch_session,
        crate::net_udp::draw_secret,
    )
}

pub fn write_code_file(dir: &Path, code_text: &str) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{} の作成不能: {e}", dir.display()))?;
    crate::net_code::replace_file(dir, SPECTATE_CODE_FILE, &format!("{code_text}\r\n"))
}

/// 用意は済んだがまだ受信スレッドへ渡していない観戦の配信。`commit`で渡す。
pub struct Pending {
    sender: SpectateSender,
    code_text: String,
    dir: PathBuf,
    note: String,
}

/// iniで観戦を使う設定（`[spectate] enable = 1`）なら配信を用意し、リングバッファを`np`に付ける。
/// ネットワークのセッションをゲームへ渡す前に読み取りのスレッドが呼ぶ。
/// `dir`: 観戦用のコードを書くフォルダ / `local`: 自分の受信ソケットのアドレス
/// 戻り値の文は本ログの1行に足す（観戦を使わない設定なら空）。用意できなくても対戦は開き、理由を文に入れる。
pub fn arm(
    s: &NetSettings,
    dir: Option<PathBuf>,
    local: Option<SocketAddr>,
    np: &mut NetPlay,
) -> (Option<Pending>, String) {
    if s.spectate.is_none() {
        return (None, String::new());
    }
    let (Some(dir), Some(local)) = (dir, local) else {
        return (
            None,
            format!("{NOT_USED}コードの保存先か受信ソケットのアドレスが不明"),
        );
    };
    match prepare(s, local) {
        Ok(p) => {
            np.set_spectate(Arc::clone(&p.ring));
            (
                Some(Pending {
                    sender: p.sender,
                    code_text: p.code_text,
                    dir,
                    note: p.note,
                }),
                String::new(),
            )
        }
        Err(e) => (None, format!("{NOT_USED}{e}")),
    }
}

/// 観戦の準備に失敗したときにネットワークを開いた説明（`arm_net`の戻り値）へ足す文。`note_has_problem`がこの文字で見分ける。
pub(crate) const NOT_USED: &str = " / 観戦は使いません: ";
pub(crate) const NOT_INSTALLED: &str = " / 観戦の配信を開始できませんでした（送り手の登録が重複）";
const CODE_NOT_WRITTEN: &str = "。ただし、コードを書けませんでした: ";

/// ネットワークを開いた説明に観戦の準備の失敗が入っているかどうか。成功の説明は詳細なログだけに、失敗は簡潔なログにも書くため。
pub fn note_has_problem(desc: &str) -> bool {
    [NOT_USED, NOT_INSTALLED, CODE_NOT_WRITTEN]
        .iter()
        .any(|m| desc.contains(m))
}

impl Pending {
    /// `SpectateSender`を受信スレッドへ渡し、観戦用のコードをファイルに書く。ネットワークのセッションをゲームへ渡した後に呼ぶ。戻り値の文は本ログの1行に足す。
    /// コードを書けなくても対戦は続ける。観戦者が接続できないだけ。
    pub fn commit(self, th: &RecvThread) -> String {
        if !th.install_spectate(self.sender) {
            return NOT_INSTALLED.to_string();
        }
        match write_code_file(&self.dir, &self.code_text) {
            Ok(()) => format!(
                " / {}。{SPECTATE_CODE_FILE} を {} へ書いた",
                self.note,
                self.dir.display()
            ),
            Err(e) => format!(" / {}{CODE_NOT_WRITTEN}{e}", self.note),
        }
    }
}

#[cfg(test)]
mod load;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tree_tests;
