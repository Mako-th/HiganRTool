//! UDPの通信層。ソケット・受信スレッド・送る直前のガード・ゲームのスレッド用のインターフェース（`GameNet`）を持つ。
//!
//! 動く場所:
//! - ネットワークを開くスレッド（ゲームのスレッド以外）: ソケットを開いて受信スレッドを作る。名前解決・STUN・UPnPもここでする
//! - 受信スレッド（IPv4とIPv6で1本ずつ）: 届いたバイト列をリング（`net_ring::RecvRing`）へ積み、受信のイベントを立てる
//! - ゲームのスレッド（`GameNet`。`netplay::Net`の実装）: リングから取り出す・送る・待つ。パケットの解析とセッションは`netplay.rs`
//!
//! 受信スレッドがリングへ積むほかにすること:
//! - PINGにその場でPONGを返す（`answer_ping`）。ゲームのtickを待つと最大1 tick遅れ、相手の測る往復の時間がその分延びるため
//! - ゲームのスレッドの心拍が古ければPONGを返さない。ゲームのスレッドがパニックで止まった後（`RecvThread::say_bye`）はPONGの代わりにBYEを返す
//! - 接続した後は相手の候補でない送信元と別のセッションのパケットを捨てる（`match_datagram`）
//! - 観戦者への配信（`spectate_host`）と観戦者としての受信（`spectate_watch::WatchRecv`）。ゲームのスレッドが止まっていても観戦のパケットを受け続けるため
//! - 同じソケットからSTUNへ15秒ごとに問い合わせ直し、ルーターの外側のポートの対応づけを保つ（`GameNet::keep_stun_mapping`）。接続するまでの間と観戦を配信できる間だけ
//!
//! ガード（`higanr_core::guard`）: ソケットか相手の候補がネットワークの範囲（iniの`scope`。既定はloopback）の外なら開かない。送る直前にも宛先を調べる。
//! 開く・閉じる・名前解決はメモリの確保と待ちを含むのでゲームのスレッドでは呼ばない。
#![forbid(unsafe_code)]

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use higanr_core::adapter_pick::{self, Adapter};
use higanr_core::auth::{SECRET_LEN, Secret};
use higanr_core::candidate::{Candidate, is_global_unicast_v6, kind_of};
use higanr_core::guard::{self, Scope};
use higanr_core::link::{self, KIND_SLOTS, Outlet, kind_slot};
use higanr_core::liveness;
use higanr_core::nat::{NatMark, Symmetry};
use higanr_core::pong::PongResponder;
use higanr_core::rtt_probe::{DelaySnapshot, NO_SNAPSHOT};
use higanr_core::seal::{KeySeed, SEED_LEN};
use higanr_core::stun;
use higanr_core::upnp::OuterCheck;
use higanr_core::wire::{self, ByeReason, Datagram, MAX_DATAGRAM};
use windows_sys::Win32::Networking::WinSock::WSAEMSGSIZE;

use crate::adapters_win;
use crate::net_config::{AddrSource, NetSettings, OwnCandidates, StunTarget};
use crate::net_ring::{RING_SLOTS, RecvRing, RingCounts};
use crate::net_win::{Event, Waiter, Woke, os_random};
use crate::netplay::{HANDSHAKE_RETRY_MS, Net};
use crate::spectate_host::{self, Socks, SpectateSender};
use crate::spectate_watch::{UpnpNews, WatchFeed, WatchRecv, WatchUpnp};
use crate::trial_summary::Stun;
use crate::udp_recv_win::UdpRecv;
use crate::upnp;

/// 受信スレッドが1回に待つ上限。何も届かなくてもこの間隔で停止フラグ・観戦・STUN・BYEの処理をする。
/// 待ちが切れても受け取りは出したままなので切れた瞬間に届いたパケットも失われない。ゲームのスレッドの待ちとは関係ない。
pub(crate) const RECV_POLL: Duration = Duration::from_millis(50);

/// 受信スレッドと`GameNet`と`RecvThread`が共有するもの。
struct Shared {
    ring: RecvRing,
    /// 時計の起点。受信時刻も`GameNet::now_us`もここからのµs。
    t0: Instant,
    event: Arc<Event>,
    stop: AtomicBool,
    conn_resets: AtomicU32,
    recv_errors: AtomicU32,
    /// 接続した後に相手のものでないので捨てたパケットの数。
    foreign: AtomicU32,
    pong: PongSlot,
    /// 対戦の往復の時間の要約（`DelaySnapshot::pack`）。ゲームのスレッドが書き（`GameNet::note_delay`）、受信スレッドが観戦者への送信の調整に読む（`spectate_service`）。
    delay: AtomicU64,
    /// 自分の上り（B/s。0 = 不明）。書き手と読み手は`delay`と同じ。
    host_uplink: AtomicU32,
    /// 観戦者への配信（iniの`[spectate] enable = 1`のとき）。
    spectate: SpectateSlot,
    /// 観戦者としての受信（観戦者のネットワークのとき。`Net::watch_install`で設定する）。
    watch: WatchRxSlot,
    /// ネットワークの範囲。受信スレッドを作る前に決まって変わらない。
    scope: Scope,
    /// STUNの聞き直し。
    keep: KeepSlot,
    /// 2か所目のSTUN。宛先ごとに外側のポートが変わる回線かどうかを見分けるために聞く。
    second: SecondSlot,
    /// 接続できなかった理由を調べるための数。アドレスなど人を特定できる値は持たない。
    diag: DiagSlot,
    /// IPv6のソケット。`GameNet::open_ipv6`が1回だけ設定する。IPv4だけなら空。
    sock6: std::sync::OnceLock<Arc<UdpSocket>>,
    /// IPv6の受信スレッドが積むリング。リングの書き手は1本に限るのでIPv4の`ring`と分ける。
    ring6: RecvRing,
    /// IPv6の受信スレッド。`RecvThread::halt`が止めて待つ。
    join6: Mutex<Option<JoinHandle<()>>>,
    /// UPnPの割り当て。`GameNet::upnp_attach`が1回だけ設定し、`RecvThread::halt`が割り当てを消す。
    upnp: std::sync::OnceLock<upnp::Handle>,
    /// 中継する観戦者がUPnPの結果を確認するための材料（`GameNet::plan_watch_upnp`）。
    watch_upnp: std::sync::OnceLock<WatchUpnpPlan>,
}

/// 中継する観戦者がUPnPの結果を確認し、自分の候補を作り直すための材料。観戦者は結果を待たずに接続するので、受信スレッドが後から確認する（`watch_upnp_news`）。
#[derive(Debug)]
pub struct WatchUpnpPlan {
    pub mode: OwnCandidates,
    pub local: SocketAddr,
    /// 1か所目のSTUNで見えた自分のアドレス。
    pub mapped: Option<SocketAddr>,
    pub v6: Option<SocketAddr>,
    /// 観戦者の受信処理（`WatchRecv`）へどこまで知らせたか。書くのは`WatchRxSlot::recv`のロックを持つ受信スレッドだけ。
    /// 0 = まだ何も知らせていない、1 = 頼み始めたことを知らせて結果待ち、2 = 結果を知らせた
    told: AtomicU32,
}

impl WatchUpnpPlan {
    pub fn new(
        mode: OwnCandidates,
        local: SocketAddr,
        mapped: Option<SocketAddr>,
        v6: Option<SocketAddr>,
    ) -> Self {
        WatchUpnpPlan {
            mode,
            local,
            mapped,
            v6,
            told: AtomicU32::new(0),
        }
    }
}

/// STUNの聞き直しを続ける上限（ms）。接続できないまま送り続けないようにする。
/// 接続を待ち続ける時間（`HANDSHAKE_RETRY_MS`。接続コードの期限と同じ30分）に、開いてからセッションを作るまでの余裕の1分を足した。
/// 観戦を配信できる間はこの上限を超えても続ける（`keep_wanted`）。
const KEEP_MAX_MS: u32 = HANDSHAKE_RETRY_MS + 60_000;

#[derive(Debug, Clone, Copy)]
struct KeepSetup {
    server: SocketAddr,
    /// 自分の接続コードに載せた外側のアドレス（最初のSTUNの答え）。
    mapped: SocketAddr,
    interval_ms: u32,
}

/// STUNの聞き直しの設定と結果。設定はネットワークを開くスレッドが1回だけ入れる。
/// 下の数は受信スレッドが書く。読むのはログだけ。
#[derive(Default)]
struct KeepSlot {
    setup: std::sync::OnceLock<KeepSetup>,
    /// 接続を待っている間かどうか。設定時にtrueになり、接続したらゲームのスレッドがfalseにする（`Net::link_up`）。
    run: AtomicBool,
    /// 受信スレッドが今も聞き直しているかどうか（ログ用）。
    running: AtomicBool,
    sent: AtomicU32,
    answered: AtomicU32,
    ignored: AtomicU32,
    send_errors: AtomicU32,
    changed_port: AtomicU32,
    changed_addr: AtomicU32,
    differs: AtomicBool,
}

/// 2か所目のSTUNの宛先。名前解決のスレッド（`GameNet::ask_second_stun`）が1回だけ入れ、受信スレッドが読んで問い合わせる。
/// 結果は`DiagSlot::second`に入る。
#[derive(Default)]
struct SecondSlot {
    setup: std::sync::OnceLock<SecondSetup>,
}

#[derive(Debug, Clone, Copy)]
struct SecondSetup {
    server: SocketAddr,
    /// 1か所目のSTUNで見えた自分のアドレス。2か所目の答えと比べる。
    first: SocketAddr,
}

/// 診断の数。中身の意味は`NetDiag`と同じ。
#[derive(Default)]
struct DiagSlot {
    /// 自分のコードに載せた候補の数と送信の誤りの数（どちらも候補の種類ごと。並びは`link::kind_slot`）。
    own_cands: [AtomicU32; KIND_SLOTS],
    send_errors: [AtomicU32; KIND_SLOTS],
    /// 外側のポートがソケットのポートと同じかどうか。0 = 不明、1 = 同じ、2 = 違う
    port_kept: AtomicU32,
    /// STUNで外側のアドレスを得た時刻。ネットワークを開いてからのms + 1。0 = 得ていない
    stun_at_ms: AtomicU32,
    /// 2か所目のSTUNの結果（`SecondStun::code`）。
    second: AtomicU32,
    /// UPnPでポートを割り当てられて使っているかどうか。自分のネットワーク種別のフラグに入る（`nat_of`）。
    upnp_mapped: AtomicBool,
}

/// 2か所目のSTUNの結果。1か所目の答えと比べて、宛先ごとに外側のポートが変わる回線かどうかを見分ける。
/// 接続できなかった理由を画面の左上に出すときにも使う。アドレスとポートの値は持たない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SecondStun {
    /// 聞いていない。iniに`stun2`がない・scopeがinternetでない・1か所目の答えがなかったのどれか。
    #[default]
    NotAsked,
    Pending,
    /// 宛先が決まらず聞かなかった。名前を解決できない・範囲の外・1か所目と同じアドレスのどれか。
    Skipped,
    /// 8回聞いても答えが来なかった。
    NoAnswer,
    /// 答えは来たが、IPv4とIPv6の別が1か所目と違うので比較できなかった。
    Incomparable,
    /// 1か所目の答えと比較した。
    Compared(stun::Mapping),
}

impl SecondStun {
    /// アトミック変数に入れるための番号。`from_code`で戻す。
    fn code(self) -> u32 {
        match self {
            SecondStun::NotAsked => 0,
            SecondStun::Pending => 1,
            SecondStun::Skipped => 2,
            SecondStun::NoAnswer => 3,
            SecondStun::Incomparable => 4,
            SecondStun::Compared(stun::Mapping::Same) => 5,
            SecondStun::Compared(stun::Mapping::PortOnly) => 6,
            SecondStun::Compared(stun::Mapping::AddrOnly) => 7,
            SecondStun::Compared(stun::Mapping::Both) => 8,
        }
    }

    fn from_code(c: u32) -> SecondStun {
        match c {
            1 => SecondStun::Pending,
            2 => SecondStun::Skipped,
            3 => SecondStun::NoAnswer,
            4 => SecondStun::Incomparable,
            5 => SecondStun::Compared(stun::Mapping::Same),
            6 => SecondStun::Compared(stun::Mapping::PortOnly),
            7 => SecondStun::Compared(stun::Mapping::AddrOnly),
            8 => SecondStun::Compared(stun::Mapping::Both),
            _ => SecondStun::NotAsked,
        }
    }

    /// 宛先ごとに外側のアドレスかポートが変わるかどうか。比較できていなければ`None`。
    pub fn depends_on_destination(self) -> Option<bool> {
        match self {
            SecondStun::Compared(m) => Some(m.depends_on_destination()),
            _ => None,
        }
    }

    /// 本ログと試験のまとめに出す文。
    pub fn text(self) -> &'static str {
        match self {
            SecondStun::NotAsked => {
                "2 か所目の STUN: 聞いていない（ini に stun2 が無い・scope が internet でない・1 か所目の答えが無かったのどれか）"
            }
            SecondStun::Pending => {
                "2 か所目の STUN: 聞いている途中（名前を引いている・答えを待っている）"
            }
            SecondStun::Skipped => {
                "2 か所目の STUN: 宛先を決められず聞かなかった（名前を引けない・範囲の外・1 か所目と同じアドレスのどれか）"
            }
            SecondStun::NoAnswer => {
                "2 か所目の STUN: 答えが返らなかった（宛先ごとに外側のアドレスが変わる型かは分からない）"
            }
            SecondStun::Incomparable => {
                "2 か所目の STUN: 答えのアドレスの族が 1 か所目と違い、比べられなかった"
            }
            SecondStun::Compared(stun::Mapping::Same) => {
                "2 か所目の STUN: 外側のアドレスもポートも 1 か所目と同じ（宛先に依らない割り当て）"
            }
            SecondStun::Compared(stun::Mapping::PortOnly) => {
                "2 か所目の STUN: 外側のポートだけ 1 か所目と違う（宛先ごとに外側のポートを変える型。STUN で見えたアドレスは相手には使えない見込み）"
            }
            SecondStun::Compared(stun::Mapping::AddrOnly) => {
                "2 か所目の STUN: 外側のアドレスが 1 か所目と違う（ポートは同じ。宛先によって出口のアドレスが変わる回線）"
            }
            SecondStun::Compared(stun::Mapping::Both) => {
                "2 か所目の STUN: 外側のアドレスもポートも 1 か所目と違う（宛先ごとに外側のアドレスを変える型。STUN で見えたアドレスは相手には使えない見込み）"
            }
        }
    }
}

/// 接続できなかった理由を調べるための数。本ログと試験のまとめに出すのでアドレスとポートの値は持たない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NetDiag {
    /// 自分のコードに載せた候補の種類ごとの数（並びは`link::kind_slot`）。記録していなければ全部0。
    pub own_cands: [u32; KIND_SLOTS],
    /// 送信の誤りの数（宛先の種類ごと）。
    pub send_errors: [u32; KIND_SLOTS],
    /// 外側のポートがソケットのポートと同じかどうか。違えばルーターがポートを付け替えている。STUNの答えがなければ`None`。
    pub port_kept: Option<bool>,
    /// STUNで外側のアドレスを得た時刻（ネットワークを開いてからのms）。得ていなければ`None`。
    pub stun_at_ms: Option<u32>,
    pub keep: KeepDiag,
    pub second: SecondStun,
    /// UPnPの割り当ての結果。頼んでいなければ`State::NotTried`。
    pub upnp: upnp::Stats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeepDiag {
    /// 聞き直しを設定したかどうか。STUNを使わない・scopeがinternetでない・STUNの答えがないときはfalse。
    pub installed: bool,
    /// 今も聞き直しているかどうか。接続したか上限に来たらfalse。観戦を配信できる間はtrue。
    pub running: bool,
    pub counts: stun::KeepCounts,
    /// 送信の誤りの数。
    pub send_errors: u32,
}

impl NetDiag {
    pub fn port_text(&self) -> &'static str {
        match self.port_kept {
            Some(true) => "外側のポートは受信ソケットのポートと同じ",
            Some(false) => "外側のポートは受信ソケットのポートと違う（ルーターが付け替えている）",
            None => "外側のポートは不明（STUN の答えが無い）",
        }
    }

    pub fn keep_text(&self) -> String {
        let k = &self.keep;
        if !k.installed {
            return "STUN の聞き直し: していない（ini に stun が無い・scope が internet でない・STUN の答えが無かったのどれか）"
                .to_string();
        }
        let c = &k.counts;
        let moved = c.changed_port.saturating_add(c.changed_addr);
        let now = if c.answered == 0 {
            "答えがまだ無い"
        } else if c.differs_from_code {
            "いまの外側のアドレスは、コードに載せたものと違う"
        } else {
            "いまの外側のアドレスは、コードに載せたものと同じ"
        };
        format!(
            "STUN の聞き直し: {} / 送った {} 回（送れなかった {}） / 答え {} 回（答えにならなかったもの {}） / 外側のアドレスが変わった {} 回（ポートだけ {} / アドレスも {}）/ {}",
            if k.running {
                "実行中"
            } else {
                "休止中（観戦の配信中は再開）"
            },
            c.sent,
            k.send_errors,
            c.answered,
            c.ignored,
            moved,
            c.changed_port,
            c.changed_addr,
            now
        )
    }
}

/// STUNの聞き直しの段階。
enum KeepPhase {
    NotYet,
    /// 設定を受け取った後。送ってよい間かどうかは`KeepRun::active`。休んだ後に観戦を配信できるようになればまた送る。
    Running(Box<KeepRun>),
    /// 宛先がネットワークの範囲の外。もう送らない。
    Done,
}

struct KeepRun {
    server: SocketAddr,
    keep: stun::Keep,
    started: u32,
    /// 前の周回で送ってよい間だったかどうか。変わったときだけ`KeepSlot::running`へ書くために持つ。
    active: bool,
}

fn now_ms(shared: &Shared) -> u32 {
    (shared.t0.elapsed().as_millis() & u128::from(u32::MAX)) as u32
}

fn publish_keep(shared: &Shared, k: &stun::Keep) {
    let c = k.counts();
    let s = &shared.keep;
    s.sent.store(c.sent, Ordering::Relaxed);
    s.answered.store(c.answered, Ordering::Relaxed);
    s.ignored.store(c.ignored, Ordering::Relaxed);
    s.changed_port.store(c.changed_port, Ordering::Relaxed);
    s.changed_addr.store(c.changed_addr, Ordering::Relaxed);
    s.differs.store(c.differs_from_code, Ordering::Relaxed);
}

/// STUNの問い合わせに付けるtransaction id。答えの取り違えを防ぐだけで秘密ではないので、乱数を取得できなければ時刻で埋める。
fn txn_or_clock(shared: &Shared) -> [u8; stun::TRANSACTION_ID_LEN] {
    let mut txn = [0u8; stun::TRANSACTION_ID_LEN];
    if !os_random(&mut txn) {
        let nanos = shared.t0.elapsed().as_nanos().to_le_bytes();
        for (d, s) in txn.iter_mut().zip(nanos) {
            *d = s;
        }
    }
    txn
}

/// STUNの聞き直し。受信スレッドが周回ごとに呼ぶ。送ってよい間で、送る時刻が来ていれば1通送る。
fn keep_step(phase: &mut KeepPhase, sock: &UdpSocket, shared: &Shared) {
    if matches!(phase, KeepPhase::NotYet) {
        let Some(setup) = shared.keep.setup.get() else {
            return;
        };
        let now = now_ms(shared);
        *phase = KeepPhase::Running(Box::new(KeepRun {
            server: setup.server,
            keep: stun::Keep::new(setup.mapped, now, setup.interval_ms),
            started: now,
            active: true,
        }));
        shared.keep.running.store(true, Ordering::Release);
    }
    let KeepPhase::Running(k) = phase else {
        return;
    };
    if !guard::allows(shared.scope, k.server) {
        *phase = KeepPhase::Done;
        shared.keep.running.store(false, Ordering::Release);
        return;
    }
    let now = now_ms(shared);
    let active = keep_wanted(shared, now.wrapping_sub(k.started), k.server);
    if active != k.active {
        k.active = active;
        shared.keep.running.store(active, Ordering::Release);
    }
    if !active || !k.keep.due(now) {
        return;
    }
    let req = k.keep.send(now, txn_or_clock(shared));
    if sock.send_to(&req, k.server).is_err() {
        shared.keep.send_errors.fetch_add(1, Ordering::Relaxed);
    }
    publish_keep(shared, &k.keep);
}

/// STUNを聞き直してよい間かどうか。`elapsed_ms`は設定を受け取ってからの時間。次のどちらかならtrue。
/// - 接続を待っている間（上限は`KEEP_MAX_MS`）
/// - 観戦を配信できる間（`OfferShared::keeps_mapping`）。STUNの宛先がIPv4のときだけ。IPv6の答えは観戦用のコードに使わない
///
/// 対戦がIPv6で接続するとIPv4のソケットには何も流れない。聞き直さないと観戦用のコードに載せたIPv4の対応づけがルーターから消える。
fn keep_wanted(shared: &Shared, elapsed_ms: u32, server: SocketAddr) -> bool {
    let waiting = shared.keep.run.load(Ordering::Acquire) && elapsed_ms < KEEP_MAX_MS;
    waiting
        || (server.is_ipv4()
            && shared
                .spectate
                .shared
                .get()
                .is_some_and(|s| s.offer.keeps_mapping()))
}

/// STUNの聞き直しの答えを処理する。
/// 見えた外側のアドレスを観戦者へ配信する側（`spectate_offer`）へ渡す。変わっていれば観戦用のコードを作り直す。
fn keep_answer(k: &mut KeepRun, shared: &Shared, bytes: &[u8]) {
    if k.keep.on_datagram(bytes).is_some()
        && let Some(s) = shared.spectate.shared.get()
    {
        s.offer.note_mapped(k.keep.seen());
    }
    publish_keep(shared, &k.keep);
}

/// 2か所目のSTUNの段階。
enum SecondPhase {
    NotYet,
    Running(Box<SecondRun>),
    /// 結果を書いた後。もう送らない。
    Done,
}

struct SecondRun {
    server: SocketAddr,
    probe: stun::SecondProbe,
}

fn second_finish(phase: &mut SecondPhase, shared: &Shared, result: SecondStun) {
    shared.diag.second.store(result.code(), Ordering::Relaxed);
    *phase = SecondPhase::Done;
}

fn second_result(o: stun::SecondOutcome) -> SecondStun {
    match o {
        stun::SecondOutcome::Compared(m) => SecondStun::Compared(m),
        stun::SecondOutcome::Incomparable => SecondStun::Incomparable,
        stun::SecondOutcome::NoAnswer => SecondStun::NoAnswer,
    }
}

/// 2か所目のSTUNへの問い合わせ。受信スレッドが周回ごとに呼ぶ。250 msごとに最大8通送り、結果が出たら書く。
fn second_step(phase: &mut SecondPhase, sock: &UdpSocket, shared: &Shared) {
    if matches!(phase, SecondPhase::NotYet) {
        let Some(setup) = shared.second.setup.get() else {
            return;
        };
        *phase = SecondPhase::Running(Box::new(SecondRun {
            server: setup.server,
            probe: stun::SecondProbe::new(txn_or_clock(shared), setup.first),
        }));
    }
    let SecondPhase::Running(r) = phase else {
        return;
    };
    if !guard::allows(shared.scope, r.server) {
        second_finish(phase, shared, SecondStun::Skipped);
        return;
    }
    if let Some(req) = r.probe.poll_send(now_ms(shared)) {
        // 送れなくても次の間隔でまた送る。送れなかった分も8回に数える。
        let _ = sock.send_to(&req, r.server);
    }
    if let Some(o) = r.probe.outcome() {
        second_finish(phase, shared, second_result(o));
    }
}

/// 2か所目のSTUNの答えを処理する。送信元が2か所目のサーバーでSTUNの形であることは呼び手が調べてある。
fn second_answer(phase: &mut SecondPhase, shared: &Shared, bytes: &[u8]) {
    let SecondPhase::Running(r) = phase else {
        return;
    };
    r.probe.on_datagram(bytes);
    if let Some(o) = r.probe.outcome() {
        second_finish(phase, shared, second_result(o));
    }
}

/// 受信スレッドがPINGに返答するための情報。
/// ゲームのスレッドは接続したtickに応答役（`PongResponder`。返答に使う鍵と経路）を入れ、接続の状態が変わったtickに`on`を書く（`NetPlay::sync_pong`）。
/// 受信スレッドは応答役のコピーを持ち、`generation`が変わったときだけロックを取ってコピーし直す。ゲームのスレッドは`try_lock`だけでロックを待たない。
#[derive(Default)]
struct PongSlot {
    /// 応答役を入れるたびに変わる番号（0 = まだない）。応答役を書いた後にReleaseで進める。
    generation: AtomicU32,
    /// PONGを返してよいかどうか。接続の状態が`Alive`の間だけtrue。
    on: AtomicBool,
    /// ゲームのスレッドの心拍。tickごとに書かれるms（0 = まだ書いていない）。古ければPONGを返さない（`liveness::heartbeat_fresh`）。
    beat: AtomicU32,
    /// 受信スレッドにBYEを送らせる理由（`bye_code`）。0 = 送らない。0以外ならPINGにもPONGの代わりにBYEを返す。
    bye: AtomicU32,
    responder: Mutex<Option<PongResponder>>,
    /// PONGとBYEの通し番号。同じ鍵で番号が重なると暗号化のnonceが重なるので、2本の受信スレッドと入れ直した応答役の全部でこの1つを使う。
    /// 接続ごとに鍵は変わるが0には戻さない。重なりさえしなければよい。
    seq: higanr_core::seal::Seq,
    /// 返したPONGの数 / 宛先がネットワークの範囲の外なので送らなかった数 / 送信の誤りの数。
    sent: AtomicU32,
    refused: AtomicU32,
    send_errors: AtomicU32,
    /// 心拍が古いので返さなかったPINGの数 / 送ったBYEの数。
    stale: AtomicU32,
    byes_sent: AtomicU32,
}

fn bye_code(r: ByeReason) -> u32 {
    r as u32
}

fn bye_of(code: u32) -> Option<ByeReason> {
    ByeReason::from_u32(code)
}

/// 観戦のパケットを処理待ちにするキュー。受信スレッドは積むだけでロックを待たない。
/// リングの書き手は1本に限るのでIPv4とIPv6で分ける。取り出すのは観戦のロックを取れた受信スレッドだけ。
#[derive(Default)]
struct TwinQueue {
    v4: RecvRing,
    v6: RecvRing,
    /// 積んでまだ取り出していないパケットの数。
    queued: AtomicU32,
}

impl TwinQueue {
    /// 満杯なら積まずに捨てる（リングが数える）。
    fn push(&self, v6: bool, from: SocketAddr, bytes: &[u8], t_us: u64) {
        let q = if v6 { &self.v6 } else { &self.v4 };
        // 積む前に足す。後で足すと先に取り出した側が引いて負になる。
        self.queued.fetch_add(1, Ordering::AcqRel);
        if !q.push(from, bytes, t_us) {
            self.queued.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// 積まれたパケットを`f`へ渡す。1回に渡すのはリングごとに`RING_SLOTS`通まで。残りは次の周回で渡す。
    /// 上限がないと、もう片方の受信スレッドが積み続ける間ここから戻れず自分のソケットを読めない。
    fn drain(&self, mut f: impl FnMut(SocketAddr, &[u8], u64)) {
        let mut buf = [0u8; MAX_DATAGRAM];
        for q in [&self.v4, &self.v6] {
            for _ in 0..RING_SLOTS {
                let Some((from, n, t_us)) = q.pop(&mut buf) else {
                    break;
                };
                self.queued.fetch_sub(1, Ordering::AcqRel);
                f(from, buf.get(..n).unwrap_or(&[]), t_us);
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.queued.load(Ordering::Acquire) == 0
    }

    /// 満杯か大きすぎて捨てたパケットの数。
    fn dropped(&self) -> u32 {
        [&self.v4, &self.v6].iter().fold(0, |a, q| {
            let c = q.counts();
            a.saturating_add(c.dropped_full)
                .saturating_add(c.dropped_big)
        })
    }
}

/// 観戦者へ配信する側（`SpectateSender`）の置き場。ネットワークを開くスレッドが1回だけ設定する。
/// 観戦のパケットはIPv4とIPv6のどちらの受信スレッドにも届くので`sender`を2本で共有する。
/// どちらもロックを待たない。届いたパケットは`queue`に積み、`try_lock`でロックを取れた方がキューを処理して観戦者へ送る（`spectate_service`）。
#[derive(Default)]
struct SpectateSlot {
    /// 届いた観戦のパケット。溢れて捨てても観戦者がJOINとACKを送り直す。
    queue: TwinQueue,
    /// 設定したかどうか。`session`と`sender`を書いた後にtrueにする。
    installed: AtomicBool,
    /// 観戦用のsession。ロックを取らずにパケットのsessionと比べるために外に出してある。
    session: AtomicU32,
    /// 処理の中でパニックして`sender`を捨てたかどうか。対戦の受信は続く。
    stopped: AtomicBool,
    sender: Mutex<Option<SpectateSender>>,
    /// 観戦の集計（本ログ用）。
    shared: std::sync::OnceLock<Arc<spectate_host::Shared>>,
}

impl SpectateSlot {
    /// 観戦者へ配信する側が受けるパケットかどうか。
    fn owns(&self, bytes: &[u8]) -> bool {
        self.installed.load(Ordering::Acquire)
            && !self.stopped.load(Ordering::Acquire)
            && wire::peek_session(bytes) == Some(self.session.load(Ordering::Relaxed))
    }
}

/// 観戦者としての受信処理（`WatchRecv`）の置き場。ロックとキューの使い方は`SpectateSlot`と同じ。
/// 観戦者のネットワークには観戦のパケットしか届かないので、設定した後は全部`queue`に積む。
/// 処理の中でパニックしたら`recv`を捨てて`stopped`をtrueにする。その後のパケットは対戦と同じリングへ積む。
#[derive(Default)]
struct WatchRxSlot {
    /// 溢れて捨ててもホストが送り直す。
    queue: TwinQueue,
    installed: AtomicBool,
    stopped: AtomicBool,
    recv: Mutex<Option<WatchRecv>>,
    /// ゲームのスレッドへ記録を渡すリング。パニックで`recv`を捨てた後も、止まったことをゲームのスレッドへ知らせるために持つ。
    feed: std::sync::OnceLock<Arc<WatchFeed>>,
    sent: AtomicU32,
    refused: AtomicU32,
    send_errors: AtomicU32,
    /// 検査だけ: 観戦者が送るパケットを全部捨てるかどうか。中継役が強制終了したときと同じ状態を作る。
    #[cfg(test)]
    mute: AtomicBool,
}

impl WatchRxSlot {
    fn owns(&self) -> bool {
        self.installed.load(Ordering::Acquire) && !self.stopped.load(Ordering::Acquire)
    }
}

/// 観戦者としての受信の数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WatchRxCounts {
    pub installed: bool,
    /// 処理の中でパニックして受信をやめたかどうか。
    pub stopped: bool,
    pub sent: u32,
    /// 宛先がネットワークの範囲の外なので送らなかった数。
    pub refused: u32,
    pub send_errors: u32,
    /// 処理待ちのキューから溢れて捨てたパケットの数。
    pub queue_dropped: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecvStats {
    pub ring: RingCounts,
    /// IPv6のリング。IPv6のソケットを開いていなければ全部0。
    pub ring6: RingCounts,
    pub conn_resets: u32,
    pub recv_errors: u32,
    /// 接続した後に、相手の候補でない送信元か別のセッションなので捨てたパケットの数。
    pub foreign: u32,
    /// 受信スレッドが返したPONGの数 / 宛先が範囲の外なので送らなかった数 / 送信の誤りの数。
    pub pongs_sent: u32,
    pub pongs_refused: u32,
    pub pong_send_errors: u32,
    /// ゲームのスレッドの心拍が古いので返さなかったPINGの数 / ゲームのスレッドが止まった後に受信スレッドが送ったBYEの数。
    pub pongs_stale: u32,
    pub byes_sent: u32,
    pub diag: NetDiag,
    pub watch: WatchRxCounts,
}

/// 受信スレッドの持ち主。破棄すると受信スレッドを止めて待つ。
pub struct RecvThread {
    shared: Arc<Shared>,
    join: Option<JoinHandle<()>>,
}

/// ゲームのスレッドが使う送受信（`netplay::Net`の実装）。開いた直後の準備（STUNなど）だけはネットワークを開くスレッドが使う。
pub struct GameNet {
    sock: Arc<UdpSocket>,
    shared: Arc<Shared>,
    waiter: Waiter,
    sends: u64,
    send_errors: u64,
    /// 宛先がネットワークの範囲の外なので送らなかった数。候補は開くときに調べてあるのでふつうは0。
    send_refused: u64,
    /// ネットワークの範囲（iniの`scope`）。送る直前に宛先を調べるのに使う。
    scope: Scope,
}

/// `local`にソケットを開いて受信スレッドを作る。ポートが0ならOSが選ぶ。
/// `local`か相手の候補`peers`のどれかがネットワークの範囲`scope`の外なら、ソケットを開く前に断る。
pub fn open_scoped(
    scope: Scope,
    local: SocketAddr,
    peers: &[SocketAddr],
) -> Result<(GameNet, RecvThread), String> {
    guard::check_bind(local, scope, "受信ソケット")?;
    if peers.is_empty() {
        return Err("相手の候補がありません".to_string());
    }
    for &p in peers {
        guard::check_peer(p, scope)?;
    }
    open_socket(scope, local)
}

/// 相手の候補が決まる前に開く。候補を後から接続コードで受け取るとき（iniの`code_side`）に使う。
/// 受け取った候補は`net_code`がセッションへ渡す前に調べる（`guard::check_peer`）。
pub fn open_for_code_scoped(
    scope: Scope,
    local: SocketAddr,
) -> Result<(GameNet, RecvThread), String> {
    guard::check_bind(local, scope, "受信ソケット")?;
    open_socket(scope, local)
}

/// 検査だけ: 範囲をloopbackにした`open_scoped`。
#[cfg(test)]
pub fn open(local: SocketAddr, peers: &[SocketAddr]) -> Result<(GameNet, RecvThread), String> {
    open_scoped(Scope::Loopback, local, peers)
}

/// 検査だけ: 範囲をloopbackにした`open_for_code_scoped`。
#[cfg(test)]
pub fn open_for_code(local: SocketAddr) -> Result<(GameNet, RecvThread), String> {
    open_for_code_scoped(Scope::Loopback, local)
}

fn open_socket(scope: Scope, local: SocketAddr) -> Result<(GameNet, RecvThread), String> {
    let sock = UdpSocket::bind(local).map_err(|e| format!("bind 失敗: {e}"))?;
    // OSが実際に割り当てたアドレスでもう一度調べる。
    let bound = sock
        .local_addr()
        .map_err(|e| format!("受信ソケットが不明: {e}"))?;
    guard::check_bind(bound, scope, "受信ソケット")?;
    let sock = Arc::new(sock);
    let mut rx =
        UdpRecv::new(Arc::clone(&sock)).map_err(|e| format!("受信の用意ができません: {e}"))?;
    let event = Arc::new(Event::new().ok_or("受信のイベントの作成不能")?);
    let shared = Arc::new(Shared {
        ring: RecvRing::new(),
        t0: Instant::now(),
        event: Arc::clone(&event),
        stop: AtomicBool::new(false),
        conn_resets: AtomicU32::new(0),
        recv_errors: AtomicU32::new(0),
        foreign: AtomicU32::new(0),
        pong: PongSlot::default(),
        delay: AtomicU64::new(NO_SNAPSHOT),
        host_uplink: AtomicU32::new(0),
        spectate: SpectateSlot::default(),
        watch: WatchRxSlot::default(),
        scope,
        keep: KeepSlot::default(),
        second: SecondSlot::default(),
        diag: DiagSlot::default(),
        sock6: std::sync::OnceLock::new(),
        ring6: RecvRing::new(),
        join6: Mutex::new(None),
        upnp: std::sync::OnceLock::new(),
        watch_upnp: std::sync::OnceLock::new(),
    });
    let join = {
        let sock = Arc::clone(&sock);
        let shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("higanr-recv".into())
            .spawn(move || {
                // パニックをスレッドの外へ出さない。起きたら受信をやめる。相手からは何も届かなくなり、セッションが切断とみなす。
                let _ = catch_unwind(AssertUnwindSafe(|| recv_loop(&mut rx, &sock, &shared)));
            })
            .map_err(|e| format!("受信スレッドの作成不能: {e}"))?
    };
    let net = GameNet {
        sock,
        shared: Arc::clone(&shared),
        waiter: Waiter::new(event),
        sends: 0,
        send_errors: 0,
        send_refused: 0,
        scope,
    };
    Ok((
        net,
        RecvThread {
            shared,
            join: Some(join),
        },
    ))
}

/// 受信の誤りを数える。待ちが切れただけなら数えない。
fn note_recv_error(shared: &Shared, e: &std::io::Error) {
    match e.kind() {
        ErrorKind::TimedOut => {}
        ErrorKind::ConnectionReset => {
            shared.conn_resets.fetch_add(1, Ordering::Relaxed);
        }
        _ => {
            shared.recv_errors.fetch_add(1, Ordering::Relaxed);
        }
    }
    if pauses_after(e) {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// 受信の誤りの後に少し休むかどうか。同じ誤りが続くときに空回りしないため。
/// 受信バッファより大きいパケットの誤り（`WSAEMSGSIZE`）では休まない。誰でも送れるので、休むと相手のパケットの処理を遅らせられる。
fn pauses_after(e: &std::io::Error) -> bool {
    !matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::ConnectionReset)
        && e.raw_os_error() != Some(WSAEMSGSIZE)
}

/// IPv4の受信スレッドの本体。届いたパケットを1通ずつ振り分け、周回ごとにBYE・STUN・観戦の処理をする。
/// 振り分ける順: STUNの聞き直しの答え → 2か所目のSTUNの答え → 観戦者へ配信する側 → 観戦者としての受信 → 対戦のセッション
/// iniの`bind`にIPv6のアドレスを書いたときはIPv6のソケットでもこの関数が動く。
fn recv_loop(rx: &mut UdpRecv, sock: &UdpSocket, shared: &Shared) {
    let mut cache: (u32, Option<PongResponder>) = (0, None);
    let mut keep = KeepPhase::NotYet;
    let mut second = SecondPhase::NotYet;
    let mut bye_done = false;
    while !shared.stop.load(Ordering::Relaxed) {
        // 観戦者への送信はこの周回の終わりにする。対戦のパケットか観戦者のACKが届くたびと、待ちが切れたときに回ってくる。
        match rx.recv(RECV_POLL) {
            Ok((bytes, from)) => {
                let t_us = shared.t0.elapsed().as_micros() as u64;
                let ours = shared.spectate.owns(bytes);
                let keep_answer_for = match &mut keep {
                    // 聞き直しを休んでいる間に届いたSTUNは対戦のセッションへ渡す。
                    KeepPhase::Running(k)
                        if k.active
                            && from == k.server
                            && wire::classify(bytes) == Datagram::Stun =>
                    {
                        Some(k)
                    }
                    _ => None,
                };
                let second_answer_for = matches!(
                    &second,
                    SecondPhase::Running(r)
                        if from == r.server && wire::classify(bytes) == Datagram::Stun
                );
                if let Some(k) = keep_answer_for {
                    keep_answer(k, shared, bytes);
                } else if second_answer_for {
                    second_answer(&mut second, shared, bytes);
                } else if ours {
                    shared.spectate.queue.push(false, from, bytes, t_us);
                } else if shared.watch.owns() {
                    shared.watch.queue.push(false, from, bytes, t_us);
                } else {
                    match_datagram(sock, shared, &mut cache, &shared.ring, from, bytes, t_us);
                }
            }
            Err(e) => note_recv_error(shared, &e),
        }
        bye_once(sock, shared, &mut cache, &mut bye_done);
        keep_step(&mut keep, sock, shared);
        second_step(&mut second, sock, shared);
        spectate_service(shared, send_socks(sock, shared));
        watch_service(shared, send_socks(sock, shared));
    }
    // 止める直前にゲームのスレッドが頼んだ観戦者のBYEをここで送る。
    watch_service(shared, send_socks(sock, shared));
    watch_close(shared, send_socks(sock, shared));
}

/// IPv6の受信スレッドの本体。対戦と観戦のパケットだけを扱う。STUNとBYEの処理はIPv4の`recv_loop`がする。
/// PONGは接続した経路のアドレスファミリのソケットから返すのでIPv4のソケット`sock4`も受け取る（`send_to_path`）。
fn recv_loop_v6(rx: &mut UdpRecv, sock6: &UdpSocket, sock4: &UdpSocket, shared: &Shared) {
    let mut cache: (u32, Option<PongResponder>) = (0, None);
    let socks = Socks {
        primary: sock4,
        v6: Some(sock6),
    };
    while !shared.stop.load(Ordering::Relaxed) {
        match rx.recv(RECV_POLL) {
            Ok((bytes, from)) => {
                let t_us = shared.t0.elapsed().as_micros() as u64;
                if shared.spectate.owns(bytes) {
                    shared.spectate.queue.push(true, from, bytes, t_us);
                } else if shared.watch.owns() {
                    shared.watch.queue.push(true, from, bytes, t_us);
                } else {
                    match_datagram(sock4, shared, &mut cache, &shared.ring6, from, bytes, t_us);
                }
            }
            Err(e) => note_recv_error(shared, &e),
        }
        spectate_service(shared, socks);
        watch_service(shared, socks);
    }
}

/// 自分のアドレスを本ログに出すための文。IPアドレスは伏せて種類とポートだけにする。
fn kind_port(a: SocketAddr) -> String {
    higanr_core::log_scrub::hide_addrs(&a.to_string())
}

/// 送信に使うソケット。宛先に合わせて`Socks::pick`で選ぶ。IPv6のソケットを開いていなければ`v6`は`None`。
fn send_socks<'a>(sock: &'a UdpSocket, shared: &'a Shared) -> Socks<'a> {
    Socks {
        primary: sock,
        v6: shared.sock6.get().map(|s| &**s),
    }
}

/// 観戦者への配信。受信スレッドが周回ごとに呼ぶ。キューのパケットを処理してから新しい記録を観戦者へ送る。
/// もう片方の受信スレッドが処理中なら何もせずに戻る。
/// ロックを離す直前に積まれたパケットが次の周回まで残らないように、離した後にキューを見て空でなければやり直す。
fn spectate_service(shared: &Shared, socks: Socks<'_>) {
    let slot = &shared.spectate;
    if !slot.installed.load(Ordering::Acquire) {
        return;
    }
    for _ in 0..SERVICE_ROUNDS {
        {
            let mut g = match slot.sender.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return,
            };
            slot.queue.drain(|from, bytes, t_us| {
                run_spectate(&mut g, shared, |sp| sp.on_recv(socks, from, bytes, t_us));
            });
            let now = (shared.t0.elapsed().as_micros() / 1_000) as u32;
            let delay = DelaySnapshot::unpack(shared.delay.load(Ordering::Acquire));
            let uplink = shared.host_uplink.load(Ordering::Relaxed);
            run_spectate(&mut g, shared, |sp| {
                sp.note_delay(delay);
                sp.note_host_uplink(uplink);
                sp.tick(socks, now);
            });
        }
        if slot.queue.is_empty() {
            return;
        }
    }
}

/// 1回の周回でやり直す上限。パケットが届き続けても受信スレッドが自分のソケットへ戻れるようにする。
const SERVICE_ROUNDS: usize = 3;

/// 観戦者へ配信する側を1回呼ぶ。パニックしたら捨てて観戦だけを止める。
/// 受信スレッドごと止まると対戦の相手のパケットも受けられなくなるため。
fn run_spectate(
    spectate: &mut Option<SpectateSender>,
    shared: &Shared,
    f: impl FnOnce(&mut SpectateSender),
) {
    let Some(sp) = spectate.as_mut() else {
        return;
    };
    if catch_unwind(AssertUnwindSafe(|| f(sp))).is_err() {
        *spectate = None;
        shared.spectate.stopped.store(true, Ordering::Release);
    }
}

/// 観戦者としての受信。受信スレッドが周回ごとに呼ぶ。キューのパケットを処理してからJOINの再送・ACK・BYEを送る。
/// ゲームのスレッドへ渡す記録が増えたら受信のイベントを立てる。ロックの使い方は`spectate_service`と同じ。
fn watch_service(shared: &Shared, socks: Socks<'_>) {
    let slot = &shared.watch;
    if !slot.owns() {
        return;
    }
    for _ in 0..SERVICE_ROUNDS {
        {
            let mut g = match slot.recv.try_lock() {
                Ok(g) => g,
                Err(TryLockError::Poisoned(e)) => e.into_inner(),
                Err(TryLockError::WouldBlock) => return,
            };
            let mut out = WatchOut { socks, shared };
            let mut moved = false;
            slot.queue.drain(|from, bytes, t_us| {
                run_watch(&mut g, shared, &mut out, |r, out| {
                    moved |= r.on_datagram(from, bytes, t_us, out);
                });
            });
            let now_us = shared.t0.elapsed().as_micros() as u64;
            // 結果は1回しか出ないので渡す先（`g`）があるときだけ取り出す。UPnPの割り当ては`nat_of`の値にも入るので先に確認する。
            let news = g.as_ref().and_then(|_| watch_upnp_news(shared));
            let nat = nat_of(shared);
            run_watch(&mut g, shared, &mut out, |r, out| {
                if let Some(n) = news {
                    r.note_upnp(n);
                }
                r.note_nat(nat);
                r.service(now_us, out);
                if r.take_upnp_drop() {
                    drop_watch_upnp(shared);
                }
            });
            if moved {
                shared.event.set();
            }
        }
        if slot.queue.is_empty() {
            return;
        }
    }
}

/// 中継する観戦者のUPnPの結果を確認する。結果が出たら1回だけ返す。待たない。
/// 割り当てを使う条件は`nat_settle`と同じ。使わなければ割り当てを消す。
/// メモリを確保するのは結果が出て候補を作り直すときだけ。
fn watch_upnp_news(shared: &Shared) -> Option<UpnpNews> {
    let plan = shared.watch_upnp.get()?;
    let h = shared.upnp.get()?;
    let told = plan.told.load(Ordering::Relaxed);
    if told >= 2 {
        return None;
    }
    let news = match h.peek() {
        upnp::Peek::Pending if told == 0 => UpnpNews::Asked,
        upnp::Peek::Pending => return None,
        upnp::Peek::NotMapped => UpnpNews::Unused(WatchUpnp::Failed),
        upnp::Peek::Mapped { external, outer_ip } => {
            match higanr_core::upnp::check_outer(plan.mapped, outer_ip) {
                OuterCheck::Match => {
                    match NetSettings::candidates_with(
                        plan.mode,
                        plan.local,
                        plan.mapped,
                        plan.v6,
                        Some(external),
                    ) {
                        Ok(own) => {
                            shared.diag.upnp_mapped.store(true, Ordering::Relaxed);
                            UpnpNews::Mapped(own)
                        }
                        Err(_) => {
                            h.discard(upnp::State::NoRoom);
                            UpnpNews::Unused(WatchUpnp::NoRoom)
                        }
                    }
                }
                OuterCheck::Behind => {
                    h.discard(upnp::State::OuterBehind);
                    UpnpNews::Unused(WatchUpnp::Behind)
                }
                OuterCheck::NoStun | OuterCheck::Unknown => {
                    h.discard(upnp::State::OuterUnchecked);
                    UpnpNews::Unused(WatchUpnp::Unchecked)
                }
            }
        }
    };
    let next = if news == UpnpNews::Asked { 1 } else { 2 };
    plan.told.store(next, Ordering::Relaxed);
    Some(news)
}

/// UPnPの割り当てを取り消す。割り当てたが、中継の配信側を持たないまま接続したので要らないとき。
fn drop_watch_upnp(shared: &Shared) {
    if let Some(h) = shared.upnp.get() {
        h.discard(upnp::State::NoRelay);
    }
    shared.diag.upnp_mapped.store(false, Ordering::Relaxed);
}

/// 受信スレッドが止まる直前の後始末。中継していれば下の観戦者を元のホストへ戻す（`WatchRecv::abandon`）。
fn watch_close(shared: &Shared, socks: Socks<'_>) {
    let slot = &shared.watch;
    if !slot.owns() {
        return;
    }
    let mut g = slot.recv.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = WatchOut { socks, shared };
    run_watch(&mut g, shared, &mut out, |r, out| r.abandon(out));
}

/// 観戦者としての受信処理を1回呼ぶ。パニックしたら捨ててゲームのスレッドへ知らせる。受信スレッドは止めない。
/// 捨てる前に下の観戦者を元のホストへ戻す。戻す処理もパニックしたら戻さずに捨てる。
fn run_watch<'a>(
    recv: &mut Option<WatchRecv>,
    shared: &Shared,
    out: &mut WatchOut<'a>,
    f: impl FnOnce(&mut WatchRecv, &mut WatchOut<'a>),
) {
    let Some(r) = recv.as_mut() else {
        return;
    };
    if catch_unwind(AssertUnwindSafe(|| f(r, out))).is_err() {
        let _ = catch_unwind(AssertUnwindSafe(|| r.abandon(out)));
        *recv = None;
        let slot = &shared.watch;
        slot.stopped.store(true, Ordering::Release);
        if let Some(feed) = slot.feed.get() {
            feed.mark_broken();
        }
        shared.event.set();
    }
}

/// 観戦者のパケットの送信。送る直前に`GameNet::may_send`と同じ判定で宛先を調べる。
struct WatchOut<'a> {
    socks: Socks<'a>,
    shared: &'a Shared,
}

impl Outlet for WatchOut<'_> {
    fn send(&mut self, to: SocketAddr, bytes: &[u8]) {
        let slot = &self.shared.watch;
        #[cfg(test)]
        if slot.mute.load(Ordering::Relaxed) {
            return;
        }
        if !guard::allows(self.shared.scope, to) {
            slot.refused.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if self.socks.pick(to).send_to(bytes, to).is_err() {
            slot.send_errors.fetch_add(1, Ordering::Relaxed);
            if let Some(a) = self.shared.diag.send_errors.get(kind_slot(kind_of(to))) {
                a.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            slot.sent.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// 対戦のパケットをリングへ積み、受信のイベントを立てる。PINGならその前にPONGを返す。
/// 接続した後は相手のものでないパケットを捨てる。接続する前は候補にない送信元を相手として認めることがあるので全部積む。
fn match_datagram(
    sock: &UdpSocket,
    shared: &Shared,
    cache: &mut (u32, Option<PongResponder>),
    ring: &RecvRing,
    from: SocketAddr,
    bytes: &[u8],
    t_us: u64,
) {
    if cached_responder(&shared.pong, cache).is_some_and(|r| !r.may_be_peer(from, bytes)) {
        shared.foreign.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let pong_sent = answer_ping(sock, shared, cache, from, bytes);
    ring.push_marked(from, bytes, t_us, pong_sent);
    shared.event.set();
}

/// `bytes`が相手の本物のPINGならその場でPONG（ゲームのスレッドが止まった後はBYE）を返す。戻り値: 返したかどうか。
/// 送れなかったときもfalse。そのときはセッションが返す。
/// PINGでないパケットは種類の1バイトを見るだけで戻る。INPUTの受信にタグの計算を足さないため。
fn answer_ping(
    sock: &UdpSocket,
    shared: &Shared,
    cache: &mut (u32, Option<PongResponder>),
    from: SocketAddr,
    bytes: &[u8],
) -> bool {
    let slot = &shared.pong;
    if !wire::peek_is_ping(bytes) {
        return false;
    }
    let bye = bye_of(slot.bye.load(Ordering::Acquire));
    if bye.is_none() {
        if !slot.on.load(Ordering::Acquire) {
            return false;
        }
        // 心拍を読んでから同じ時計で時刻を取る。逆にすると心拍の方が新しくなりやすい。
        let beat = slot.beat.load(Ordering::Acquire);
        if !liveness::heartbeat_fresh(beat, now_ms(shared)) {
            slot.stale.fetch_add(1, Ordering::Relaxed);
            return false;
        }
    }
    let Some(r) = cached_responder(slot, cache) else {
        return false;
    };
    let mut out = [0u8; MAX_DATAGRAM];
    let answered = match bye {
        Some(reason) => r.answer_bye(&slot.seq, from, bytes, reason, &mut out),
        None => r.answer(&slot.seq, from, bytes, &mut out),
    };
    let Some((to, n)) = answered else {
        return false;
    };
    if !send_to_path(sock, shared, to, out.get(..n).unwrap_or(&[])) {
        return false;
    }
    let count = if bye.is_some() {
        &slot.byes_sent
    } else {
        &slot.sent
    };
    count.fetch_add(1, Ordering::Relaxed);
    true
}

/// 応答役のコピー。世代が変わったときだけコピーし直す。ロックを待つことがあるのは受信スレッドだけ。
fn cached_responder<'a>(
    slot: &PongSlot,
    cache: &'a mut (u32, Option<PongResponder>),
) -> Option<&'a PongResponder> {
    let generation = slot.generation.load(Ordering::Acquire);
    if generation != cache.0 {
        let g = slot.responder.lock().unwrap_or_else(|e| e.into_inner());
        cache.1 = g.clone();
        cache.0 = generation;
    }
    cache.1.as_ref()
}

/// 接続した経路の宛先へ1通送る。戻り値: 送れたかどうか。送る直前に`GameNet::may_send`と同じ判定で宛先を調べる。
/// ソケットは宛先のアドレスファミリで選ぶ。PINGが来たソケットと同じとは限らない。
fn send_to_path(sock: &UdpSocket, shared: &Shared, to: SocketAddr, bytes: &[u8]) -> bool {
    let slot = &shared.pong;
    if !guard::allows(shared.scope, to) {
        slot.refused.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    if send_socks(sock, shared)
        .pick(to)
        .send_to(bytes, to)
        .is_err()
    {
        slot.send_errors.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    true
}

/// ゲームのスレッドが止まった後（`RecvThread::say_bye`）に1回だけBYEを送る。接続する前なら何も送らない。
/// このBYEが失われても次のPINGへの返答がBYEになるので届く（`answer_ping`）。
fn bye_once(
    sock: &UdpSocket,
    shared: &Shared,
    cache: &mut (u32, Option<PongResponder>),
    done: &mut bool,
) {
    if *done {
        return;
    }
    let slot = &shared.pong;
    let Some(reason) = bye_of(slot.bye.load(Ordering::Acquire)) else {
        return;
    };
    *done = true;
    let Some(r) = cached_responder(slot, cache) else {
        return;
    };
    let mut out = [0u8; MAX_DATAGRAM];
    if let Some((to, n)) = r.bye(&slot.seq, reason, &mut out)
        && send_to_path(sock, shared, to, out.get(..n).unwrap_or(&[]))
    {
        slot.byes_sent.fetch_add(1, Ordering::Relaxed);
    }
}

impl RecvThread {
    pub fn stats(&self) -> RecvStats {
        let p = &self.shared.pong;
        RecvStats {
            ring: self.shared.ring.counts(),
            ring6: self.shared.ring6.counts(),
            conn_resets: self.shared.conn_resets.load(Ordering::Relaxed),
            recv_errors: self.shared.recv_errors.load(Ordering::Relaxed),
            foreign: self.shared.foreign.load(Ordering::Relaxed),
            pongs_sent: p.sent.load(Ordering::Relaxed),
            pongs_refused: p.refused.load(Ordering::Relaxed),
            pong_send_errors: p.send_errors.load(Ordering::Relaxed),
            pongs_stale: p.stale.load(Ordering::Relaxed),
            byes_sent: p.byes_sent.load(Ordering::Relaxed),
            diag: self.diag(),
            watch: self.watch_counts(),
        }
    }

    fn watch_counts(&self) -> WatchRxCounts {
        let w = &self.shared.watch;
        let l = |a: &AtomicU32| a.load(Ordering::Relaxed);
        WatchRxCounts {
            installed: w.installed.load(Ordering::Acquire),
            stopped: w.stopped.load(Ordering::Acquire),
            sent: l(&w.sent),
            refused: l(&w.refused),
            send_errors: l(&w.send_errors),
            queue_dropped: w.queue.dropped(),
        }
    }

    pub fn diag(&self) -> NetDiag {
        let (k, d) = (&self.shared.keep, &self.shared.diag);
        let l = |a: &AtomicU32| a.load(Ordering::Relaxed);
        NetDiag {
            own_cands: std::array::from_fn(|i| d.own_cands.get(i).map_or(0, l)),
            send_errors: std::array::from_fn(|i| d.send_errors.get(i).map_or(0, l)),
            port_kept: match l(&d.port_kept) {
                1 => Some(true),
                2 => Some(false),
                _ => None,
            },
            stun_at_ms: l(&d.stun_at_ms).checked_sub(1),
            keep: KeepDiag {
                installed: k.setup.get().is_some(),
                running: k.running.load(Ordering::Acquire),
                counts: stun::KeepCounts {
                    sent: l(&k.sent),
                    answered: l(&k.answered),
                    ignored: l(&k.ignored),
                    changed_port: l(&k.changed_port),
                    changed_addr: l(&k.changed_addr),
                    differs_from_code: k.differs.load(Ordering::Relaxed),
                },
                send_errors: l(&k.send_errors),
            },
            second: SecondStun::from_code(l(&d.second)),
            upnp: self
                .shared
                .upnp
                .get()
                .map(upnp::Handle::stats)
                .unwrap_or_default(),
        }
    }

    /// ゲームのスレッドがパニックで止まった後に、受信スレッドにBYEを送らせてPONGを止める。アトミック変数を書くだけで待たない。
    /// 何度呼んでも最初の理由だけを使う。
    pub fn say_bye(&self, reason: ByeReason) {
        let p = &self.shared.pong;
        p.on.store(false, Ordering::Release);
        let _ = p
            .bye
            .compare_exchange(0, bye_code(reason), Ordering::AcqRel, Ordering::Acquire);
        // 観戦者のネットワークなら観戦も終える。観戦者としての受信処理がBYEを送り、その後はACKを返さない。
        if let Some(feed) = self.shared.watch.feed.get() {
            feed.end(Some(reason));
        }
    }

    /// 観戦者へ配信する側を設定する。ネットワークを開くスレッドが1回だけ呼ぶ。戻り値: 設定したかどうか（2回目はfalse）。
    pub fn install_spectate(&self, sender: SpectateSender) -> bool {
        let slot = &self.shared.spectate;
        if slot.shared.set(Arc::clone(sender.shared())).is_err() {
            return false;
        }
        slot.session.store(sender.session_id(), Ordering::Relaxed);
        *slot.sender.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender);
        slot.installed.store(true, Ordering::Release);
        true
    }

    /// 観戦者へ配信する側を設定したかどうか。
    /// 設定する前に届いたJOINは対戦のセッションへ渡って捨てられるが、観戦者が送り直すので問題ない。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn spectate_active(&self) -> bool {
        self.shared.spectate.installed.load(Ordering::Acquire)
    }

    /// 検査だけ: 観戦者へ配信する側のロックを取ったままにする。その間も受信スレッドがロックを待たないことを見るため。
    #[cfg(test)]
    pub fn hold_spectate_sender(&self) -> std::sync::MutexGuard<'_, Option<SpectateSender>> {
        self.shared
            .spectate
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    pub fn spectate_shared(&self) -> Option<Arc<spectate_host::Shared>> {
        self.shared.spectate.shared.get().cloned()
    }

    pub fn spectate_snapshot(&self) -> Option<spectate_host::Snapshot> {
        let slot = &self.shared.spectate;
        slot.shared.get().map(|s| {
            let mut snap = s.get();
            snap.stopped = slot.stopped.load(Ordering::Acquire);
            // キューから溢れた数は配信する側の集計に入っていないのでここで足す。
            snap.via.queue_dropped = slot.queue.dropped();
            snap
        })
    }

    /// 受信スレッドを止めて終わるまで待つ（ふつうは`RECV_POLL`以内）。`GameNet`も破棄されていればソケットが閉じる。
    pub fn stop(self) -> RecvStats {
        self.stop_with_spectate().0
    }

    /// `stop`と同じことをして観戦の最後の集計も返す。止めた後は受信スレッドの持ち主がなくなり、本ログの終わりの全文がこの集計を読めないため。
    pub fn stop_with_spectate(mut self) -> (RecvStats, Option<spectate_host::Snapshot>) {
        self.halt();
        (self.stats(), self.spectate_snapshot())
    }

    /// 受信スレッドを2本とも止めてから、受信スレッドが使っていたものを後始末する。
    fn halt(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        let j6 = self
            .shared
            .join6
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(j) = j6 {
            let _ = j.join();
        }
        // 観戦の記録のリングバッファは約9.4 MBある。`GameNet`が残っていても持ち続けないようにここで捨てる。
        self.shared
            .spectate
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.shared
            .watch
            .recv
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        // 観戦の配信側のスレッド（`spectate_offer`）も止めて待つ。
        // このスレッドを作る接続コードの監視は先に止めてあるので、ここより後に作られることはない。
        if let Some(s) = self.shared.spectate.shared.get() {
            s.stop_offer();
        }
        // ルーターからUPnPの割り当てを消す。ルーターが答えなくても数秒で戻る。
        if let Some(h) = self.shared.upnp.get() {
            h.stop();
        }
    }
}

impl Drop for RecvThread {
    fn drop(&mut self) {
        self.halt();
    }
}

impl GameNet {
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.sock.local_addr().ok()
    }

    /// VPNの範囲（`Scope::LanVpn`）で開いたかどうか。画面で外側の候補を「VPN」と書くかの判断に使う。
    pub fn is_vpn(&self) -> bool {
        matches!(self.scope, Scope::LanVpn(_))
    }

    pub fn high_resolution_wait(&self) -> bool {
        self.waiter.high_resolution()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn send_counts(&self) -> (u64, u64) {
        (self.sends, self.send_errors)
    }

    /// `to`へ送ってよいかどうか。送る直前に毎回調べるのでメモリを確保しない`guard::allows`を使う。
    fn may_send(&self, to: SocketAddr) -> bool {
        guard::allows(self.scope, to)
    }
}

impl Outlet for GameNet {
    fn send(&mut self, to: SocketAddr, bytes: &[u8]) {
        if !self.may_send(to) {
            self.send_refused = self.send_refused.saturating_add(1);
            return;
        }
        self.sends = self.sends.saturating_add(1);
        let sock = send_socks(&self.sock, &self.shared).pick(to);
        if sock.send_to(bytes, to).is_err() {
            self.send_errors = self.send_errors.saturating_add(1);
            if let Some(a) = self.shared.diag.send_errors.get(kind_slot(kind_of(to))) {
                a.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// STUNの答えを1回に待つ長さ（µs）。何か届けば受信のイベントで先に戻る。
const STUN_POLL_US: u32 = 5_000;

impl GameNet {
    /// STUNサーバー`server`に問い合わせて、外側から見えた自分のアドレスを返す。250 msごとに8回送り、2秒で諦める。
    /// 待つうえにメモリも確保するので、ネットワークを開くスレッドがゲームのスレッドへ渡す前（`start_net`の前）にだけ呼ぶ。
    /// その間に届いたSTUN以外のパケットは捨てる。相手のHELLOを捨てても20 msごとに送り直される。
    pub fn stun_query(&mut self, server: SocketAddr) -> Result<SocketAddr, String> {
        guard::check_peer(server, self.scope)?;
        let mut txn = [0u8; stun::TRANSACTION_ID_LEN];
        if !os_random(&mut txn) {
            return Err("STUN の transaction id を OS の乱数で決められません".to_string());
        }
        let mut q = stun::Query::new(txn);
        let mut buf = [0u8; MAX_DATAGRAM];
        loop {
            let now = (self.shared.t0.elapsed().as_millis() & u128::from(u32::MAX)) as u32;
            if let Some(req) = q.poll_send(now) {
                self.sock
                    .send_to(&req, server)
                    .map_err(|e| format!("STUN の問い合わせを送信できません: {e}"))?;
            }
            while let Some((from, n, _)) = self.shared.ring.pop(&mut buf) {
                let bytes = buf.get(..n).unwrap_or(&[]);
                if from == server && wire::classify(bytes) == Datagram::Stun {
                    q.on_datagram(bytes);
                }
            }
            match q.state() {
                stun::QueryState::Done(a) => return Ok(a),
                stun::QueryState::TimedOut => {
                    return Err(format!(
                        "STUN の答えが {} 回の問い合わせで返りませんでした（{server}）",
                        stun::QUERY_TRIES
                    ));
                }
                stun::QueryState::Waiting => {
                    self.waiter.wait(STUN_POLL_US);
                }
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn send_refused(&self) -> u64 {
        self.send_refused
    }

    /// STUNの聞き直しを始める。ルーターの外側のポートの対応づけが消えないように、受信スレッドが`interval`ごとに問い合わせる。
    /// ネットワークを開くスレッドが1回だけ呼ぶ。戻り値: 設定したかどうか（2回目はfalse）。
    /// `server`: 最初のSTUNと同じサーバー / `mapped`: 自分のコードに載せた外側のアドレス。答えがこれと違えば変わったと数える
    /// 接続したら止まる。観戦を配信できる間は続ける（`keep_wanted`）。
    pub fn keep_stun_mapping(
        &self,
        server: SocketAddr,
        mapped: SocketAddr,
        interval: Duration,
    ) -> bool {
        let k = &self.shared.keep;
        k.run.store(true, Ordering::Release);
        let interval_ms = u32::try_from(interval.as_millis()).unwrap_or(u32::MAX);
        k.setup
            .set(KeepSetup {
                server,
                mapped,
                interval_ms,
            })
            .is_ok()
    }

    /// 最初のSTUNの答え`mapped`から、得た時刻と、外側のポートがソケットのポートと同じかどうかを診断に残す。アドレスは残さない。
    pub fn note_stun_answer(&self, mapped: SocketAddr) {
        let d = &self.shared.diag;
        d.stun_at_ms
            .store(now_ms(&self.shared).saturating_add(1), Ordering::Relaxed);
        let same = self
            .sock
            .local_addr()
            .map(|l| l.port() == mapped.port())
            .ok();
        d.port_kept.store(
            match same {
                Some(true) => 1,
                Some(false) => 2,
                None => 0,
            },
            Ordering::Relaxed,
        );
    }

    /// 2か所目のSTUNに聞き始める。答えを1か所目の`first_mapped`と比べて、宛先ごとに外側のポートが変わる回線かどうかを見分ける。
    /// 1. このスレッドは名前解決のスレッドを作って戻る。名前解決は中断できないので、接続コードの作成を待たせないように分ける
    /// 2. 名前解決のスレッドが宛先を設定する。解決できないか`first_server`と同じアドレスなら`Skipped`にする
    /// 3. 受信スレッドが対戦と同じソケットから問い合わせる（`second_step`）。別のソケットでは外側のポートを比べられない
    ///
    /// 結果は`NetDiag::second`に出る。答えが来なくても何も止めない。答えは接続コードの候補に入れない。
    /// ネットワークを開くスレッドが最初のSTUNの答えを得た直後に1回だけ呼ぶ。戻り値: 名前解決のスレッドを作れたかどうか。
    pub fn ask_second_stun(
        &self,
        target: StunTarget,
        first_server: SocketAddr,
        first_mapped: SocketAddr,
        lookup: impl FnOnce(&str, u16) -> Result<Vec<SocketAddr>, String> + Send + 'static,
    ) -> bool {
        let shared = Arc::clone(&self.shared);
        let scope = self.scope;
        let want_v4 = first_server.is_ipv4();
        shared
            .diag
            .second
            .store(SecondStun::Pending.code(), Ordering::Relaxed);
        let job = {
            let shared = Arc::clone(&shared);
            move || {
                // パニックをスレッドの外へ出さない。起きたら聞かなかったことにする。
                let found = catch_unwind(AssertUnwindSafe(|| {
                    resolve_stun(&target, scope, want_v4, lookup)
                }));
                match found {
                    Ok(Ok(server)) if server != first_server => {
                        let _ = shared.second.setup.set(SecondSetup {
                            server,
                            first: first_mapped,
                        });
                    }
                    _ => shared
                        .diag
                        .second
                        .store(SecondStun::Skipped.code(), Ordering::Relaxed),
                }
            }
        };
        let spawned = std::thread::Builder::new()
            .name("higanr-stun2".into())
            .spawn(job);
        if spawned.is_err() {
            shared
                .diag
                .second
                .store(SecondStun::Skipped.code(), Ordering::Relaxed);
        }
        spawned.is_ok()
    }

    pub fn second_stun(&self) -> SecondStun {
        SecondStun::from_code(self.shared.diag.second.load(Ordering::Relaxed))
    }

    /// 検査だけ: 2か所目のSTUNの結果を直接入れる。loopbackでは聞かないため。
    #[cfg(test)]
    pub(crate) fn set_second_stun_for_test(&self, s: SecondStun) {
        self.shared.diag.second.store(s.code(), Ordering::Relaxed);
    }

    /// UPnPの割り当てを登録する。ネットワークを開くスレッドが1回だけ呼ぶ。戻り値: 登録したかどうか。
    /// 2回目は登録しない。渡された`h`は破棄され、その割り当ても消える。
    pub fn upnp_attach(&self, h: upnp::Handle) -> bool {
        self.shared.upnp.set(h).is_ok()
    }

    /// 中継する観戦者がUPnPの結果を後から確認するための材料を入れる。`upnp_begin`の後に1回だけ呼ぶ。戻り値: 入れたかどうか（2回目はfalse）。
    /// 観戦者は結果を待たずに接続し、受信スレッドが周回ごとに確認する（`watch_upnp_news`）。
    pub fn plan_watch_upnp(&self, plan: WatchUpnpPlan) -> bool {
        self.shared.watch_upnp.set(plan).is_ok()
    }

    /// 検査だけ: 観戦者が送るパケットを全部捨てるかどうかを変える。中継役が止まったときと同じ状態を作る。
    #[cfg(test)]
    pub fn mute_watch_for_test(&self, on: bool) {
        self.shared.watch.mute.store(on, Ordering::Relaxed);
    }

    /// UPnPの結果を待つ。`total`は頼み始めてからの上限。頼んでいなければ`None`。
    pub fn upnp_outcome(&self, total: Duration) -> Option<upnp::Outcome> {
        self.shared.upnp.get().map(|h| h.wait_until(total))
    }

    /// UPnPで割り当てたが使わないときに、消すように知らせる。消し終わるのは待たない。
    pub fn upnp_discard(&self, why: upnp::State) {
        if let Some(h) = self.shared.upnp.get() {
            h.discard(why);
        }
    }

    /// 自分のコードに載せた候補の種類ごとの数を診断に残す。
    pub fn note_own_candidates(&self, own: &[Candidate]) {
        let mut n = [0u32; KIND_SLOTS];
        for c in own {
            if let Some(x) = n.get_mut(kind_slot(c.kind)) {
                *x = x.saturating_add(1);
            }
        }
        for (a, v) in self.shared.diag.own_cands.iter().zip(n) {
            a.store(v, Ordering::Relaxed);
        }
    }

    /// IPv6のソケットを開いて受信スレッドを1本足す。戻り値はOSが割り当てた実際のアドレス。2回目は開かずにErr。
    /// ネットワークを開くスレッドがゲームのスレッドへ渡す前に1回だけ呼ぶ。`bind`には全部のインターフェースを表す`::`は使えない。
    ///
    /// WindowsのIPv6のソケットは既定でIPv4を受けない（IPV6_V6ONLY）ので、IPv4のソケットとは別に開く。
    /// 送るときは宛先のアドレスファミリでソケットを選ぶ（`Outlet::send`）。受けるときはゲームのスレッドが2つのリングを順に見る（`Net::recv`）。
    pub fn open_ipv6(&self, bind: SocketAddr) -> Result<SocketAddr, String> {
        if !bind.is_ipv6() {
            return Err(format!(
                "IPv6 の受信ソケットに IPv4 のアドレス {bind} は使えません"
            ));
        }
        guard::check_bind(bind, self.scope, "IPv6 の受信ソケット")?;
        if self.shared.sock6.get().is_some() {
            return Err("IPv6 の受信ソケットは既に開いています".to_string());
        }
        // iniの`bind`にIPv6のアドレスを書いたときは元のソケットがIPv6なので足さない。
        if self.sock.local_addr().is_ok_and(|a| a.is_ipv6()) {
            return Err(
                "受信ソケットが既に IPv6 です（IPv6 の経路は IPv4 の受信ソケットに足す形）"
                    .to_string(),
            );
        }
        let sock = UdpSocket::bind(bind)
            .map_err(|e| format!("IPv6 の受信ソケット {bind} の bind 失敗: {e}"))?;
        let bound = sock
            .local_addr()
            .map_err(|e| format!("IPv6 の受信ソケットが不明: {e}"))?;
        guard::check_bind(bound, self.scope, "IPv6 の受信ソケット")?;
        let sock = Arc::new(sock);
        let mut rx = UdpRecv::new(Arc::clone(&sock))
            .map_err(|e| format!("IPv6 の受信の用意ができません: {e}"))?;
        let join = {
            let (sock6, sock4) = (Arc::clone(&sock), Arc::clone(&self.sock));
            let shared = Arc::clone(&self.shared);
            std::thread::Builder::new()
                .name("higanr-recv6".into())
                .spawn(move || {
                    // パニックをスレッドの外へ出さない。起きたらIPv6の受信だけをやめる。IPv4は続く。
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        recv_loop_v6(&mut rx, &sock6, &sock4, &shared);
                    }));
                })
                .map_err(|e| format!("IPv6 の受信スレッドの作成不能: {e}"))?
        };
        *self.shared.join6.lock().unwrap_or_else(|e| e.into_inner()) = Some(join);
        self.shared
            .sock6
            .set(sock)
            .map_err(|_| "IPv6 の受信ソケットは設定済み".to_string())?;
        Ok(bound)
    }
}

/// 検査だけ: STUNの結果の種類を返さない`prepare_link_stun`。
#[cfg(test)]
pub fn prepare_link(
    s: &NetSettings,
    net: &mut GameNet,
    role_nonce: u64,
) -> Result<(link::Config, String), String> {
    prepare_link_stun(s, net, role_nonce).map(|(c, n, _)| (c, n))
}

/// 相手のアドレスをiniに書く形で接続するときの準備。秘密の乱数・STUN・IPv6のソケット・セッションの設定を用意する。
/// ネットワークを開くスレッドが動かす前に呼ぶ（`script_win::open_net`）。STUNが答えなくても続ける。
/// 戻り値: セッションの設定 / 本ログの1行に足す文 / STUNの結果の種類（試験のまとめ用）
/// iniに秘密の乱数がなければOSの乱数で作る。そのときは相手が使えるように自分の接続コードも文に入れる。
pub fn prepare_link_stun(
    s: &NetSettings,
    net: &mut GameNet,
    role_nonce: u64,
) -> Result<(link::Config, String, Stun), String> {
    let mut note = String::new();
    let (mapped, stun) = stun_state(s, net, &mut note);
    let v6 = open_ipv6(s, net, &mut note);
    let secret = match s.secret {
        Some(x) => x,
        None => {
            let b = draw_secret()?;
            let local = net.local_addr().ok_or("受信ソケットが不明")?;
            // 相手のアドレスをiniに書く形ではsessionが必ずある（`net_config::from_ini`が調べる）。
            let session = s.session_id.ok_or("session がありません")?;
            let code = s.initiator_code(b, session, local, mapped, v6, now_unix())?;
            note.push_str(&format!(
                " / 秘密を OS の乱数で引いた。自分の接続コード（始める側。peer_sim --code で読む）: {code}"
            ));
            b
        }
    };
    let key_seed = draw_key_seed()?;
    Ok((s.link_config(role_nonce, secret, key_seed), note, stun))
}

/// 名前解決を待つ上限。オフラインのDNSは何秒も返らないことがあり、ネットワークを開く処理がその間止まるため。
const DNS_TIMEOUT: Duration = Duration::from_secs(2);

/// 経路表を調べるための宛先。実在しない文書用のアドレス（RFC 5737のTEST-NET-1）。
/// UDPの`connect`は何も送らない。OSが「この宛先へ出るときの自分のアドレス」を決めるだけ。
const ROUTE_PROBE: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 9);

/// 外へ出るときに使われる自分のIPv4のアドレスをOSの経路表から調べる。`ROUTE_PROBE`へ`connect`するだけで何も送らない。
/// オフラインなどで経路がなければErr。ネットワークを開くスレッドだけで呼ぶ。
pub fn probe_route_ip() -> Result<IpAddr, String> {
    let sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
        .map_err(|e| format!("経路表を引くソケットの作成不能: {e}"))?;
    let connected = sock.connect(ROUTE_PROBE);
    judge_route(connected, sock.local_addr())
}

/// `connect`の結果と、その後の自分のアドレスから、使えるアドレスかどうかを決める。OSの状態によらずに検査できるように分けてある。
/// 0.0.0.0とマルチキャストは経路がないのと同じ扱いにする。loopback・IPv6・範囲の外は呼び手の`Bind::resolve_by`が断る。
/// 169.254（リンクローカル）は断らない。ルーターなしでLANを直結した相手には正しいアドレスなため。
fn judge_route(
    connected: std::io::Result<()>,
    local: std::io::Result<SocketAddr>,
) -> Result<IpAddr, String> {
    connected.map_err(|e| format!("外へ出る経路がありません: {e}"))?;
    let ip = local
        .map(|a| a.ip())
        .map_err(|e| format!("経路上の自分のアドレスが不明: {e}"))?;
    if ip.is_unspecified() || ip.is_multicast() {
        return Err(format!(
            "外へ出る経路の自分のアドレス {ip} は使えません（経路がありません）"
        ));
    }
    Ok(ip)
}

/// iniの`bind`から実際に開くアドレスを決める。`auto:ポート`なら自分のアドレスを調べる。
/// 戻り値の文は`auto`がどう決まったかの説明（本ログ用）。アドレスが書いてあれば空。
/// ネットワークを開くスレッドだけで呼ぶ。
pub fn resolve_bind(s: &NetSettings) -> Result<(SocketAddr, String), String> {
    s.bind.resolve_by(s.scope, || {
        route_or_adapters(probe_route_ip(), adapters_win::list)
    })
}

/// 自分のアドレスを決める。経路表で決まればそれを使い、決まらなければアダプターの一覧からLANのアドレスを選ぶ。
/// 一覧を使うのは、ルーターなしの直結などでデフォルト経路がないPCのため。
/// 選べなければ両方の理由を並べて返す。
fn route_or_adapters(
    route: Result<IpAddr, String>,
    adapters: impl FnOnce() -> Result<Vec<Adapter>, String>,
) -> Result<(IpAddr, AddrSource), String> {
    let route_err = match route {
        Ok(ip) => return Ok((ip, AddrSource::Route)),
        Err(e) => e,
    };
    let list = adapters().map_err(|e| format!("{route_err}。{e}"))?;
    adapter_pick::choose(&list)
        .map(|ip| (IpAddr::V4(ip), AddrSource::Adapters))
        .map_err(|r| format!("{route_err}。{}", r.text()))
}

/// IPv6の経路表を調べるための宛先。実在しない文書用のアドレス（RFC 3849の2001:db8::/32）。
const ROUTE_PROBE_V6: SocketAddr = SocketAddr::new(
    IpAddr::V6(Ipv6Addr::new(0x2001, 0x0DB8, 0, 0, 0, 0, 0, 1)),
    9,
);

/// 外へ出るときに使われる自分のIPv6のアドレスをOSの経路表から調べる。何も送らない。経路がなければErr。
/// OSが選んだアドレスをそのまま使う。Windowsの既定では一定の時間で変わる一時アドレス（RFC 4941）になる。
/// 変わらないアドレス（EUI-64など）を選ばないのは、相手に見せたアドレスから別の機会の自分を辿れるようにしないため。
/// 一時アドレスの有効期間は接続コードの期限（30分）より十分長い。ネットワークを開くたびに調べ直すので古いアドレスは残らない。
/// ネットワークを開くスレッドだけで呼ぶ。
pub fn probe_route_ipv6() -> Result<IpAddr, String> {
    let sock = UdpSocket::bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0))
        .map_err(|e| format!("IPv6 の経路表を引くソケットの作成不能: {e}"))?;
    let connected = sock.connect(ROUTE_PROBE_V6);
    judge_route(connected, sock.local_addr())
}

/// 調べたアドレスをIPv6のソケットに使ってよいかを決める。使うのはインターネットで通じる2000::/3だけ（`candidate::is_global_unicast_v6`）。
/// IPv4・リンクローカル・ユニークローカル・Teredo・6to4・文書用はErr。そのときはIPv4だけで続ける。
fn choose_v6_source(route: Result<IpAddr, String>) -> Result<Ipv6Addr, String> {
    match route? {
        IpAddr::V6(ip) if is_global_unicast_v6(ip) => Ok(ip),
        IpAddr::V6(ip) => Err(format!(
            "OS が選んだ送り元 {ip} は世界に通じる IPv6（2000::/3。Teredo・6to4・文書用を除く）ではありません"
        )),
        IpAddr::V4(ip) => Err(format!(
            "外へ出る IPv6 の経路の送り元が IPv4 のアドレス {ip} になりました（IPv6 の経路がありません）"
        )),
    }
}

/// IPv6のソケットを開く。戻り値は開いたアドレス。自分の接続コードの候補に載せる。
/// 開かなければ`None`を返してIPv4だけで続ける。理由は`note`に足す。scopeがinternetでないときは理由も書かない。
///
/// アドレスはOSが選んだもの（`probe_route_ipv6`）。
/// ポートはIPv4と同じ番号を先に試し、使えなければOSに選ばせる。同じ番号ならファイアウォールの許可やルーターのポート開放が1つで済む。
/// ネットワークを開くスレッドがゲームのスレッドへ渡す前に1回だけ呼ぶ。
pub fn open_ipv6(s: &NetSettings, net: &GameNet, note: &mut String) -> Option<SocketAddr> {
    open_ipv6_with(s, net, note, probe_route_ipv6)
}

/// `open_ipv6`の本体。`route`は自分のアドレスを調べる関数。検査は決まったアドレスを返す関数を渡す。
fn open_ipv6_with(
    s: &NetSettings,
    net: &GameNet,
    note: &mut String,
    route: impl FnOnce() -> Result<IpAddr, String>,
) -> Option<SocketAddr> {
    if s.scope != Scope::Internet {
        return None;
    }
    if !s.ipv6 {
        note.push_str(" / IPv6 の経路は使わない（ini の ipv6 = off）");
        return None;
    }
    let ip = match choose_v6_source(route()) {
        Ok(ip) => ip,
        Err(e) => {
            note.push_str(&format!(" / IPv6 の経路は使わない: {e}"));
            return None;
        }
    };
    open_ipv6_on(net, ip, note)
}

/// アドレス`ip`でIPv6のソケットを開く。検査は`::1`を渡す。
fn open_ipv6_on(net: &GameNet, ip: Ipv6Addr, note: &mut String) -> Option<SocketAddr> {
    let want_port = net.local_addr().map_or(0, |a| a.port());
    let ports: &[u16] = if want_port == 0 {
        &[0]
    } else {
        &[want_port, 0]
    };
    let mut why = String::new();
    for &port in ports {
        match net.open_ipv6(SocketAddr::new(IpAddr::V6(ip), port)) {
            Ok(bound) => {
                note.push_str(&format!(
                    " / IPv6 の経路: 受信ソケット {} を開いた（OS の既定の送り元。自分のコードに載せる）",
                    kind_port(bound)
                ));
                return Some(bound);
            }
            Err(e) => why = e,
        }
    }
    note.push_str(&format!(" / IPv6 の経路は使わない: {why}"));
    None
}

/// 別のスレッドに任せた処理が結果を返さなかった理由。
#[derive(Debug, PartialEq, Eq)]
enum Stalled {
    /// スレッドを作れなかった。処理は始まっていない。中身はOSが返した理由。
    NotStarted(String),
    /// 上限の時間内に終わらなかった。
    TimedOut,
    /// 処理の中でパニックして結果を返さずにスレッドが終わった。
    Died,
}

/// `f`を別のスレッドで実行し、`timeout`まで結果を待つ。
/// 間に合わなくてもスレッドは止めない。OSの名前解決は中断できないため。後で終わったら結果は捨てられる。
fn run_with_timeout<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
    timeout: Duration,
) -> Result<T, Stalled> {
    run_with_timeout_via(
        |job| {
            std::thread::Builder::new()
                .name("higanr-dns".into())
                .spawn(job)
                .map(drop)
        },
        f,
        timeout,
    )
}

/// `run_with_timeout`の本体。`spawn`はスレッドを作る関数。検査は失敗する関数を渡す。
fn run_with_timeout_via<T: Send + 'static>(
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    f: impl FnOnce() -> T + Send + 'static,
    timeout: Duration,
) -> Result<T, Stalled> {
    let (tx, rx) = std::sync::mpsc::channel();
    spawn(Box::new(move || {
        let _ = tx.send(f());
    }))
    .map_err(|e| Stalled::NotStarted(e.to_string()))?;
    rx.recv_timeout(timeout).map_err(|e| match e {
        std::sync::mpsc::RecvTimeoutError::Timeout => Stalled::TimedOut,
        std::sync::mpsc::RecvTimeoutError::Disconnected => Stalled::Died,
    })
}

/// 名前解決の結果が返らなかったときの誤りの文。
/// 理由を書き分ける。スレッドを作れなかったのに「打ち切った」と出すとDNSが遅いと誤解されるため。
fn lookup_stalled_text(name: &str, timeout: Duration, why: &Stalled) -> String {
    match why {
        Stalled::NotStarted(e) => {
            format!("名前 {name} を解決するスレッドの作成不能（未解決）: {e}")
        }
        Stalled::TimedOut => format!(
            "名前 {name} を {} 秒で解決できず打ち切りました",
            timeout.as_secs_f32()
        ),
        Stalled::Died => format!("名前 {name} を解決するスレッドが応答せずに終了しました"),
    }
}

/// OSの名前解決を別のスレッドで行い、`timeout`まで待つ。その間止まるのでゲームのスレッドでは呼ばない。
pub fn lookup_with_timeout(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<Vec<SocketAddr>, String> {
    let host = host.to_string();
    let name = host.clone();
    run_with_timeout(move || lookup_blocking(&host, port), timeout)
        .unwrap_or_else(|why| Err(lookup_stalled_text(&name, timeout, &why)))
}

/// OSの名前解決。返るまで上限なしに待つ。
/// 止まってよいスレッドだけで呼ぶ。今は`lookup_with_timeout`が作るスレッドと2か所目のSTUNの名前解決のスレッド。
fn lookup_blocking(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    (host, port)
        .to_socket_addrs()
        .map(|it| it.collect::<Vec<_>>())
        .map_err(|e| format!("名前 {host} の名前解決不能: {e}"))
}

/// STUNサーバーのアドレスを決める。名前なら`lookup`で解決する。
/// 解決したアドレスのうち、ソケットと同じアドレスファミリ（`want_v4`: IPv4かどうか）でネットワークの範囲の中にある最初の1つを使う。
/// Errの文はSTUNを使わない理由。呼び手はSTUNなしで続ける。
/// 範囲がloopbackなら`localhost`以外の名前は解決しない。DNSへの問い合わせも外への通信になるため。
pub fn resolve_stun(
    target: &StunTarget,
    scope: Scope,
    want_v4: bool,
    lookup: impl FnOnce(&str, u16) -> Result<Vec<SocketAddr>, String>,
) -> Result<SocketAddr, String> {
    let (host, port) = match target {
        StunTarget::Addr(a) => return Ok(*a),
        StunTarget::Name { host, port } => (host.as_str(), *port),
    };
    if scope == Scope::Loopback && !guard::is_localhost_name(host) {
        return Err(format!(
            "scope = loopback では localhost 以外の名前 {host} を解決しません（DNS の問い合わせは外への通信です。lan / internet で使います）"
        ));
    }
    let found = lookup(host, port)?;
    found
        .iter()
        .copied()
        .find(|a| a.is_ipv4() == want_v4 && guard::check_peer(*a, scope).is_ok())
        .ok_or_else(|| {
            format!(
                "名前 {host} を解決したアドレス {found:?} に、受信ソケットと同じ種類（{}）で scope = {} の中のものがありません",
                if want_v4 { "IPv4" } else { "IPv6" },
                scope.name()
            )
        })
}

/// iniの`stun`のサーバーに聞いて自分の外側のアドレスを調べる。ネットワークを開くスレッドがゲームのスレッドへ渡す前にだけ呼ぶ。
/// 戻り値: 見えたアドレス / 結果の種類（試験のまとめ用）。結果の説明は`note`に足す。
/// 名前を解決できない・範囲の外・答えがないときもネットワークは開き、STUNなしで続ける。
pub fn stun_state(
    s: &NetSettings,
    net: &mut GameNet,
    note: &mut String,
) -> (Option<SocketAddr>, Stun) {
    stun_state_inner(
        s,
        net,
        note,
        |h, p| lookup_with_timeout(h, p, DNS_TIMEOUT),
        Duration::from_millis(u64::from(stun::KEEP_INTERVAL_MS)),
        lookup_blocking,
    )
}

/// STUNを聞き直す範囲かどうか。internetだけが対象。
/// - lan: 相手との間にルーターの対応づけがない。STUNサーバーも範囲の外
/// - loopback: STUNを使うのは検査の偽のサーバーだけ。聞き直すと検査で数える通数が変わる
pub fn keeps_mapping_fresh(scope: Scope) -> bool {
    scope == Scope::Internet
}

/// 2か所目のSTUN（`stun2`）に聞く範囲かどうか。internetだけが対象。
/// ほかの範囲ではSTUNサーバーが範囲の外になるので名前解決も送信もしない。
pub fn asks_second_stun(scope: Scope) -> bool {
    scope == Scope::Internet
}

/// UPnPを頼む範囲かどうか。lanとloopbackの相手とはルーターの割り当てが要らないのでinternetだけ。
pub fn asks_upnp(scope: Scope) -> bool {
    scope == Scope::Internet
}

/// 2か所目のSTUNの結果を待つ上限。過ぎたらネットワーク種別を「不明」にして進む。
pub const SECOND_STUN_WAIT: Duration = Duration::from_secs(1);

/// ソケットのポートを外から届くように割り当ててほしいと家のルーターへUPnPで頼み始める。戻り値: 頼み始めたかどうか。
/// STUNと並行に進めるためSTUNの問い合わせより前に呼ぶ。結果は`nat_settle`で待つ。
/// 頼まない理由は`note`に足す。scopeがinternetでないときは書かない。
/// ネットワークを開くスレッドがゲームのスレッドへ渡す前に1回だけ呼ぶ。
pub fn upnp_begin(s: &NetSettings, net: &GameNet, note: &mut String) -> bool {
    if !asks_upnp(s.scope) {
        return false;
    }
    if !s.upnp {
        note.push_str(" / UPnP は使わない（ini の upnp = off）");
        return false;
    }
    let Some(local) = net.local_addr().and_then(upnp::lan_source) else {
        note.push_str(" / UPnP は使わない（受信ソケットが家の中の IPv4 のアドレスでない）");
        return false;
    };
    let mut seed = [0u8; 2 * upnp::ALT_PORTS];
    if !os_random(&mut seed) {
        note.push_str(" / UPnP は使わない（OS の乱数を引けない）");
        return false;
    }
    upnp_begin_with(
        net,
        Box::new(upnp::NetWire),
        local,
        upnp::port_order(local.port(), seed),
        upnp::RENEW_EVERY,
        note,
    )
}

/// `upnp_begin`の本体。`wire`: ルーターとの通信 / `ports`: 順に試す外側のポート / `renew`: 頼み直す間隔。検査は偽のルーターを渡す。
pub fn upnp_begin_with(
    net: &GameNet,
    wire: Box<dyn upnp::Wire>,
    local: std::net::SocketAddrV4,
    ports: Vec<u16>,
    renew: Duration,
    note: &mut String,
) -> bool {
    match upnp::Handle::spawn(wire, local, ports, upnp::LEASE_SECS, renew) {
        Ok(h) => {
            if !net.upnp_attach(h) {
                note.push_str(" / UPnP: もう頼んである");
                return false;
            }
            note.push_str(&format!(
                " / UPnP: ルーターへ受信ソケットのポートの割り当てを頼み始めた（期限 {} 秒。上限 {} 秒で諦める）",
                upnp::LEASE_SECS,
                upnp::OPEN_BUDGET.as_secs()
            ));
            true
        }
        Err(e) => {
            note.push_str(&format!(" / UPnP は使わない（スレッドを起こせない: {e}）"));
            false
        }
    }
}

/// ネットワークを開くときに分かった自分の回線の情報。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OwnNat {
    /// 自分のコードに載せるネットワーク種別のフラグ。
    pub mark: NatMark,
    /// UPnPで割り当てた外側のポート。自分の候補に載せる。使わなければ`None`。
    pub upnp_port: Option<u16>,
}

/// 2か所目のSTUNとUPnPの結果を待って自分の回線の情報を決める。
/// 待つ上限は、2か所目のSTUNが`SECOND_STUN_WAIT`、UPnPが頼み始めてから`upnp::OPEN_BUDGET`。過ぎたらネットワーク種別は「不明」、UPnPは「使えない」にして進む。
/// ネットワークを開くスレッドがSTUNの問い合わせの後、自分のコードを作る前に1回だけ呼ぶ。待った時間は`note`に足す。
///
/// UPnPの割り当てを使うのは、ルーターが答えた外側のアドレスが`mapped`（1か所目のSTUNで見えたアドレス）と同じで、インターネットで通じるIPv4のときだけ。
/// 違えばルーターの外側にさらにNATがあって（二重NATなど）外から届かない見込み。違うときと比べられないときは割り当てを消し、フラグも候補も付けない。
pub fn nat_settle(
    s: &NetSettings,
    net: &GameNet,
    mapped: Option<SocketAddr>,
    note: &mut String,
) -> OwnNat {
    let t0 = Instant::now();
    let mut second = net.second_stun();
    if second == SecondStun::Pending {
        while second == SecondStun::Pending && t0.elapsed() < SECOND_STUN_WAIT {
            std::thread::sleep(Duration::from_millis(5));
            second = net.second_stun();
        }
        note.push_str(&format!(
            " / 2 か所目の STUN の結果を {} ms 待った（{}）",
            t0.elapsed().as_millis(),
            if second == SecondStun::Pending {
                "上限に来たので型は不明のまま進む"
            } else {
                "結果が出た"
            }
        ));
    }
    let t1 = Instant::now();
    let upnp_port = net.upnp_outcome(upnp::OPEN_BUDGET).and_then(|o| {
        note.push_str(&format!(
            " / UPnP の結果を {} ms 待った",
            t1.elapsed().as_millis()
        ));
        let upnp::Outcome::Mapped { external, outer_ip } = o else {
            return None;
        };
        match higanr_core::upnp::check_outer(mapped, outer_ip) {
            OuterCheck::Match => Some(external),
            OuterCheck::Behind => {
                net.upnp_discard(upnp::State::OuterBehind);
                None
            }
            OuterCheck::NoStun | OuterCheck::Unknown => {
                net.upnp_discard(upnp::State::OuterUnchecked);
                None
            }
        }
    });
    if let Some(p) = upnp_port {
        net.shared.diag.upnp_mapped.store(true, Ordering::Relaxed);
        let st = net
            .shared
            .upnp
            .get()
            .map(upnp::Handle::stats)
            .unwrap_or_default();
        let how = match st.lease {
            _ if st.already_open => "もう開いている割り当てがあった（足していない）",
            upnp::Lease::Timed => "割り当てた",
            upnp::Lease::Permanent => "割り当てた（期限なしで頼み直した）",
            upnp::Lease::Inherited => "割り当てた（前の起動の期限なしの割り当てを引き継いだ）",
        };
        note.push_str(&format!(
            " / UPnP: 外側のポート {p} を{how}。自分の候補に載せる"
        ));
    } else if asks_upnp(s.scope) && s.upnp {
        note.push_str(&format!(
            " / {}",
            net.shared
                .upnp
                .get()
                .map(upnp::Handle::stats)
                .unwrap_or_default()
                .text()
        ));
    }
    let mark = NatMark {
        symmetry: Symmetry::from_depends(second.depends_on_destination()),
        upnp: upnp_port.is_some(),
    };
    note.push_str(&format!(" / 自分の回線の型の印: {}", mark.text()));
    OwnNat { mark, upnp_port }
}

#[cfg(test)]
pub fn stun_mapped(s: &NetSettings, net: &mut GameNet, note: &mut String) -> Option<SocketAddr> {
    stun_state(s, net, note).0
}

#[cfg(test)]
fn stun_state_with(
    s: &NetSettings,
    net: &mut GameNet,
    note: &mut String,
    lookup: impl FnOnce(&str, u16) -> Result<Vec<SocketAddr>, String>,
    keep_every: Duration,
) -> (Option<SocketAddr>, Stun) {
    stun_state_inner(s, net, note, lookup, keep_every, lookup_blocking)
}

#[cfg(test)]
fn stun_mapped_with(
    s: &NetSettings,
    net: &mut GameNet,
    note: &mut String,
    lookup: impl FnOnce(&str, u16) -> Result<Vec<SocketAddr>, String>,
) -> Option<SocketAddr> {
    stun_state_with(s, net, note, lookup, KEEP_OFF).0
}

/// 検査で使う聞き直しの間隔。検査の間に1通も送らない長さ。
#[cfg(test)]
const KEEP_OFF: Duration = Duration::from_secs(3_600);

/// STUNの答え`mapped`を診断に残し、範囲がinternetなら聞き直しを始める。`to`は本ログに書く聞き直し先の名前。
fn use_stun_answer(
    net: &GameNet,
    scope: Scope,
    server: SocketAddr,
    mapped: SocketAddr,
    keep_every: Duration,
    to: &str,
    note: &mut String,
) {
    net.note_stun_answer(mapped);
    if keeps_mapping_fresh(scope) && net.keep_stun_mapping(server, mapped, keep_every) {
        note.push_str(&format!(
            " / STUN の聞き直し: {} 秒ごとに{to} へ（接続まで。観戦の配信中は接続後も継続）",
            keep_every.as_secs_f32()
        ));
    }
}

/// `stun_state`の本体。`lookup`・`lookup2`は1か所目と2か所目の名前を解決する関数、`keep_every`は聞き直しの間隔。
/// 検査は決まったアドレスを返す関数と短い間隔を渡す。
fn stun_state_inner(
    s: &NetSettings,
    net: &mut GameNet,
    note: &mut String,
    lookup: impl FnOnce(&str, u16) -> Result<Vec<SocketAddr>, String>,
    keep_every: Duration,
    lookup2: impl FnOnce(&str, u16) -> Result<Vec<SocketAddr>, String> + Send + 'static,
) -> (Option<SocketAddr>, Stun) {
    let Some(target) = s.stun.as_ref() else {
        return (None, Stun::NotUsed);
    };
    let want_v4 = net.local_addr().is_none_or(|a| a.is_ipv4());
    let server = match resolve_stun(target, s.scope, want_v4, lookup) {
        Ok(a) => a,
        Err(e) => {
            note.push_str(&format!(" / STUN は使わない: {e}"));
            return (None, Stun::Skipped(e));
        }
    };
    if let StunTarget::Name { host, port } = target {
        note.push_str(&format!(" / STUN {host}:{port} を引いて {server} を使う"));
    }
    match net.stun_query(server) {
        Ok(a) => {
            note.push_str(&format!(
                " / STUN {server} から見えた自分のアドレス {}",
                kind_port(a)
            ));
            use_stun_answer(net, s.scope, server, a, keep_every, "同じ STUN", note);
            if asks_second_stun(s.scope)
                && let Some(t2) = s.stun2.as_ref()
                && net.ask_second_stun(t2.clone(), server, a, lookup2)
            {
                note.push_str(&format!(
                    " / 2 か所目の STUN {} へも並行に聞く（外側のアドレスが宛先ごとに変わる型かを見分ける診断だけ。答えを待たない）",
                    t2.text()
                ));
            }
            (Some(a), Stun::Seen)
        }
        Err(e) => {
            note.push_str(&format!(" / STUN: {e}"));
            // 1か所目が答えなければ2か所目に聞いた答えをコードに載せる。1か所目だけが答えない回線があったため。
            // 比べる相手がないので宛先ごとにポートが変わるかどうかは調べない。`SecondStun`は`NotAsked`のまま。
            // 余計に待つのは最大で名前解決2秒 + 問い合わせ2秒。
            if asks_second_stun(s.scope)
                && let Some(t2) = s.stun2.as_ref()
            {
                let lookup2 = move |h: &str, p: u16| {
                    let host = h.to_string();
                    run_with_timeout(move || lookup2(&host, p), DNS_TIMEOUT)
                        .unwrap_or_else(|why| Err(lookup_stalled_text(h, DNS_TIMEOUT, &why)))
                };
                let got = resolve_stun(t2, s.scope, want_v4, lookup2)
                    .and_then(|server2| net.stun_query(server2).map(|a| (server2, a)));
                match got {
                    Ok((server2, a)) => {
                        note.push_str(&format!(
                            " / 1 か所目が答えないので 2 か所目の STUN {}（{server2}）に聞き、見えた自分のアドレス {} を使う",
                            t2.text(),
                            kind_port(a)
                        ));
                        let to = " 2 か所目の STUN";
                        use_stun_answer(net, s.scope, server2, a, keep_every, to, note);
                        return (Some(a), Stun::Seen);
                    }
                    Err(e2) => note.push_str(&format!(" / 2 か所目の STUN も使えない: {e2}")),
                }
            }
            (None, Stun::NoAnswer(e))
        }
    }
}

/// 接続の秘密の乱数をOSの乱数で作る。
pub fn draw_secret() -> Result<Secret, String> {
    let mut b = [0u8; SECRET_LEN];
    if !os_random(&mut b) {
        return Err("接続の秘密を OS の乱数で決められません".to_string());
    }
    Ok(Secret(b))
}

/// 使い捨ての鍵の種をOSの乱数で作る。同じ種を2つのセッションに使わない。
/// 対戦のセッション・観戦の配信側・観戦者を作るたびに1回呼ぶ。ゲームのスレッドでは呼ばない。
pub fn draw_key_seed() -> Result<KeySeed, String> {
    let mut b = [0u8; SEED_LEN];
    if !os_random(&mut b) {
        return Err("使い捨ての鍵の種を OS の乱数で決められません".to_string());
    }
    Ok(KeySeed(b))
}

/// 今のUNIX時刻（秒）。接続コードの期限に使う。時計が1970年より前なら0。
pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Net for GameNet {
    fn now_us(&mut self) -> u64 {
        self.shared.t0.elapsed().as_micros() as u64
    }

    fn recv(&mut self, buf: &mut [u8; MAX_DATAGRAM]) -> Option<(SocketAddr, usize, u64)> {
        self.shared
            .ring
            .pop(buf)
            .or_else(|| self.shared.ring6.pop(buf))
    }

    fn wait(&mut self, us: u32) -> bool {
        self.waiter.wait(us) == Woke::TimedOut
    }

    fn recv_marked(
        &mut self,
        buf: &mut [u8; MAX_DATAGRAM],
    ) -> Option<(SocketAddr, usize, u64, bool)> {
        self.shared
            .ring
            .pop_marked(buf)
            .or_else(|| self.shared.ring6.pop_marked(buf))
    }

    fn pong_install(&mut self, r: &PongResponder) -> bool {
        let slot = &self.shared.pong;
        let mut g = match slot.responder.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        *g = Some(r.clone());
        let next = slot
            .generation
            .load(Ordering::Relaxed)
            .wrapping_add(1)
            .max(1);
        slot.generation.store(next, Ordering::Release);
        true
    }

    fn pong_enable(&mut self, on: bool) {
        self.shared.pong.on.store(on, Ordering::Release);
    }

    fn watch_install(&mut self, r: WatchRecv) -> Result<(), WatchRecv> {
        let slot = &self.shared.watch;
        if slot.installed.load(Ordering::Acquire) {
            return Err(r);
        }
        let mut g = match slot.recv.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(r),
        };
        let _ = slot.feed.set(Arc::clone(r.feed()));
        *g = Some(r);
        drop(g);
        slot.installed.store(true, Ordering::Release);
        Ok(())
    }

    fn heartbeat(&mut self, now_ms: u32) {
        self.shared
            .pong
            .beat
            .store(now_ms.max(1), Ordering::Release);
    }

    fn note_delay(&mut self, snap: Option<DelaySnapshot>) {
        self.shared
            .delay
            .store(DelaySnapshot::pack(snap), Ordering::Release);
    }

    fn note_host_uplink(&mut self, bps: u32) {
        self.shared.host_uplink.store(bps, Ordering::Relaxed);
    }

    fn link_up(&mut self) {
        self.shared.keep.run.store(false, Ordering::Release);
    }

    fn own_nat(&mut self) -> NatMark {
        nat_of(&self.shared)
    }
}

/// 自分のネットワーク種別のフラグ。2か所目のSTUNの今の結果とUPnPの割り当てから作る。
/// ゲームのスレッド（`own_nat`）と、観戦者としての受信処理が読む。観戦者のJOINに載り、ホストが中継役を選ぶのに使う。
fn nat_of(shared: &Shared) -> NatMark {
    NatMark {
        symmetry: Symmetry::from_depends(
            SecondStun::from_code(shared.diag.second.load(Ordering::Relaxed))
                .depends_on_destination(),
        ),
        upnp: shared.diag.upnp_mapped.load(Ordering::Relaxed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    fn lo(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    /// ソケットを使う検査を1本ずつ走らせるロック。
    /// `connection_reset_is_skipped_*`は閉じたばかりのポートへ送る。同時に走る検査がそのポートを割り当てられると余計なパケットを受けてしまう。
    fn socket_lock() -> std::sync::MutexGuard<'static, ()> {
        static L: std::sync::Mutex<()> = std::sync::Mutex::new(());
        L.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn gate_refuses_non_loopback_before_binding() {
        let any = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
        let lan = SocketAddr::from(([192, 168, 1, 2], 40_000));
        let v6_any = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 40_000);
        assert!(
            open(any, &[lo(40_000)]).is_err(),
            "受信ソケット 0.0.0.0 を通した"
        );
        assert!(open(lo(0), &[lan]).is_err(), "LAN の宛先を通した");
        assert!(open(lo(0), &[v6_any]).is_err(), "宛先 :: を通した");
        assert!(open(lo(0), &[lo(40_000)]).is_ok());
        assert!(
            open(lo(0), &[lo(40_000), lan]).is_err(),
            "候補の 2 つ目の LAN を通した"
        );
        assert!(open(lo(0), &[]).is_err(), "候補が空なのに開いた");
        assert!(open_for_code(any).is_err(), "受信ソケット 0.0.0.0 を通した");
        assert!(open_for_code(lo(0)).is_ok());
    }

    #[test]
    fn only_a_vpn_scope_socket_says_it_is_vpn() {
        let _g = socket_lock();
        let net = higanr_core::vpn_net::Net4::new(Ipv4Addr::new(127, 0, 0, 4), 30).unwrap();
        let peer = SocketAddr::from(([127, 0, 0, 2], 40_000));
        let (vpn, _t1) = open_scoped(Scope::LanVpn(net), lo(0), &[peer]).unwrap();
        assert!(vpn.is_vpn(), "VPN の範囲で開いたのに印が無い");
        let (plain, _t2) = open_scoped(Scope::Lan, lo(0), &[peer]).unwrap();
        assert!(!plain.is_vpn(), "範囲 lan に VPN の印が付いた");
    }

    #[test]
    fn gate_follows_the_scope_it_was_opened_with() {
        let _g = socket_lock();
        let lan = SocketAddr::from(([192, 168, 1, 2], 40_000));
        let lan6: SocketAddr = "[fd00::2]:40000".parse().unwrap();
        let wan = SocketAddr::from(([203, 0, 113, 2], 40_000));
        let wan6: SocketAddr = "[2001:db8::2]:40000".parse().unwrap();
        let mcast = SocketAddr::from(([239, 1, 2, 3], 40_000));
        let any = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
        assert!(open_scoped(Scope::Loopback, lo(0), &[lan]).is_err());
        assert!(open_scoped(Scope::Lan, lo(0), &[lo(40_000), lan, lan6]).is_ok());
        assert!(open_scoped(Scope::Lan, lo(0), &[lan, wan]).is_err());
        assert!(open_scoped(Scope::Internet, lo(0), &[lan, wan, wan6]).is_ok());
        for scope in [Scope::Loopback, Scope::Lan, Scope::Internet] {
            assert!(open_scoped(scope, lo(0), &[mcast]).is_err(), "{scope:?}");
            assert!(open_scoped(scope, any, &[lo(40_000)]).is_err(), "{scope:?}");
            assert!(open_for_code_scoped(scope, any).is_err(), "{scope:?}");
        }
        for (scope, want) in [
            (Scope::Loopback, [true, false, false, false]),
            (Scope::Lan, [true, true, false, false]),
            (Scope::Internet, [true, true, true, false]),
        ] {
            let (mut net, _th) = open_for_code_scoped(scope, lo(0)).unwrap();
            let got = [lo(40_000), lan, wan, mcast].map(|a| net.may_send(a));
            assert_eq!(got, want, "{scope:?}");
            assert!(!net.may_send(lo(0)), "{scope:?}: ポート 0");
            let outside = match scope {
                Scope::Loopback => lan,
                Scope::Lan => wan,
                Scope::Internet => mcast,
                Scope::LanVpn(_) => unreachable!("この表に LanVpn は無い"),
            };
            let e = net.stun_query(outside).unwrap_err();
            let named = format!("scope = {}", scope.name());
            assert!(
                e.contains(&named)
                    || (scope == Scope::Internet && e.contains("どのネットワークの範囲でも")),
                "{scope:?}: {e}"
            );
            net.send(outside, b"x");
            assert_eq!((net.send_counts(), net.send_refused()), ((0, 0), 1));
        }
    }

    /// 26.0.0.0/8は実在するアドレスなので、許可される宛先へは送らずに`may_send`の判定だけを見る。
    #[test]
    fn a_lan_vpn_scope_passes_its_network_on_every_gate_and_a_lan_scope_does_not() {
        let _g = socket_lock();
        let radmin =
            Scope::LanVpn(higanr_core::vpn_net::Net4::new([26, 1, 2, 3].into(), 8).unwrap());
        let at = |a: [u8; 4]| SocketAddr::from((a, 40_000));
        let (vpn, vpn_lo, vpn_hi) = (
            at([26, 12, 34, 56]),
            at([26, 0, 0, 0]),
            at([26, 255, 255, 255]),
        );
        let (next, lan, wan, mcast) = (
            at([27, 0, 0, 1]),
            at([192, 168, 1, 2]),
            at([203, 0, 113, 2]),
            at([239, 1, 2, 3]),
        );
        // 開くときの宛先の検査。
        assert!(open_scoped(radmin, lo(0), &[lo(40_000), lan, vpn]).is_ok());
        for bad in [vpn_lo, vpn_hi, next, wan, mcast] {
            assert!(open_scoped(radmin, lo(0), &[vpn, bad]).is_err(), "{bad}");
        }
        assert!(
            open_scoped(Scope::Lan, lo(0), &[vpn]).is_err(),
            "lan が VPN の宛先を通した"
        );
        // 受信ソケットのアドレスの検査。このPCに26.xのアドレスはないのでbindはせずにガードだけを見る。
        assert!(guard::check_bind(vpn, radmin, "受信ソケット").is_ok());
        assert!(guard::check_bind(vpn, Scope::Lan, "受信ソケット").is_err());
        assert!(guard::check_bind(vpn_lo, radmin, "受信ソケット").is_err());
        // 送る直前のガード。
        let (mut net, _th) = open_for_code_scoped(radmin, lo(0)).unwrap();
        let got = [lo(40_000), lan, vpn, vpn_lo, vpn_hi, next, wan, mcast].map(|a| net.may_send(a));
        assert_eq!(got, [true, true, true, false, false, false, false, false]);
        assert!(
            !net.may_send(SocketAddr::from(([26, 12, 34, 56], 0))),
            "ポート 0"
        );
        for refused in [vpn_lo, vpn_hi, next, wan] {
            net.send(refused, b"x");
        }
        assert_eq!((net.send_counts(), net.send_refused()), ((0, 0), 4));
        let (mut lan_net, _th2) = open_for_code_scoped(Scope::Lan, lo(0)).unwrap();
        assert!(
            !lan_net.may_send(vpn),
            "lan のソケットが VPN の宛先を通した"
        );
        lan_net.send(vpn, b"x");
        assert_eq!((lan_net.send_counts(), lan_net.send_refused()), ((0, 0), 1));
        // 受信スレッドがPONGを返す前のガードも開いた範囲を使う。返す動作の検査は`pong_gate_tests`にある。
        let (_net, th) = open_for_code_scoped(radmin, lo(0)).unwrap();
        assert_eq!(th.shared.scope, radmin);
    }

    #[test]
    fn datagrams_reach_the_ring_and_wake_the_waiter() {
        let _g = socket_lock();
        let peer = UdpSocket::bind(lo(0)).unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let (mut net, th) = open(lo(0), &[peer_addr]).unwrap();
        let me = net.local_addr().unwrap();
        let t0 = Instant::now();
        peer.send_to(b"HGRT-test", me).unwrap();
        net.wait(1_000_000);
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "イベントで起きない"
        );
        let mut buf = [0u8; MAX_DATAGRAM];
        let mut got = None;
        for _ in 0..100 {
            if let Some(x) = net.recv(&mut buf) {
                got = Some(x);
                break;
            }
            net.wait(2_000);
        }
        let (from, n, t_us) = got.expect("リングに入らない");
        assert_eq!((from, &buf[..n]), (peer_addr, &b"HGRT-test"[..]));
        assert!(t_us <= net.now_us(), "受けた時刻が今より後: {t_us}");
        peer.send_to(&[0u8; 1500], me).unwrap();
        net.send(peer_addr, b"back");
        let mut rb = [0u8; 16];
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (n, from) = peer.recv_from(&mut rb).unwrap();
        assert_eq!((&rb[..n], from), (&b"back"[..], me));
        let deadline = Instant::now() + Duration::from_secs(2);
        while th.stats().ring.dropped_big == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let s = th.stop();
        assert_eq!((s.ring.pushed, s.ring.dropped_big), (1, 1));
        assert_eq!(net.send_counts(), (1, 0));
    }

    /// 受信バッファを越える1通ごとに休むと、大きなパケットを続けて送るだけで相手のパケットの処理が遅れる。
    #[test]
    fn oversized_datagrams_are_counted_without_a_pause() {
        let err = std::io::Error::from_raw_os_error;
        assert!(!pauses_after(&err(WSAEMSGSIZE)));
        assert!(!pauses_after(&ErrorKind::TimedOut.into()));
        assert!(!pauses_after(&err(10_054)), "WSAECONNRESET");
        assert!(pauses_after(&err(10_055)), "WSAENOBUFS");
        let _g = socket_lock();
        let (mut net, th) = open(lo(0), &[lo(40_000)]).unwrap();
        let me = net.local_addr().unwrap();
        let other = UdpSocket::bind(lo(0)).unwrap();
        for _ in 0..5 {
            other.send_to(&[0u8; 3_000], me).unwrap();
        }
        other.send_to(b"next", me).unwrap();
        let mut buf = [0u8; MAX_DATAGRAM];
        let deadline = Instant::now() + Duration::from_secs(2);
        while net.recv(&mut buf).is_none() {
            assert!(Instant::now() < deadline, "次の1通を受けない");
            net.wait(2_000);
        }
        assert_eq!(th.stop().recv_errors, 5);
    }

    #[test]
    fn connection_reset_is_skipped_and_the_thread_stops() {
        let _g = socket_lock();
        let gone = UdpSocket::bind(lo(0)).unwrap();
        let gone_addr = gone.local_addr().unwrap();
        drop(gone);
        let (mut net, th) = open(lo(0), &[gone_addr]).unwrap();
        let me = net.local_addr().unwrap();
        for _ in 0..3 {
            net.send(gone_addr, b"x");
        }
        let other = UdpSocket::bind(lo(0)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut buf = [0u8; MAX_DATAGRAM];
        let mut got = false;
        while !got && Instant::now() < deadline {
            other.send_to(b"alive", me).unwrap();
            net.wait(5_000);
            got = net.recv(&mut buf).is_some();
        }
        assert!(got, "WSAECONNRESET の後に受けられない");
        let t0 = Instant::now();
        let s = th.stop();
        assert!(t0.elapsed() < Duration::from_secs(1), "止まらない");
        assert_eq!(s.recv_errors, 0);
    }

    #[test]
    fn game_side_calls_never_allocate() {
        let _g = socket_lock();
        let peer = UdpSocket::bind(lo(0)).unwrap();
        let pa = peer.local_addr().unwrap();
        let (mut net, _th) = open(lo(0), &[pa]).unwrap();
        let mut buf = [0u8; MAX_DATAGRAM];
        let dir = higanr_core::seal::DirKeys::from_raw([1; 32], [2; 32]);
        let r = PongResponder::new(
            1,
            higanr_core::auth::AuthKey::derive(&higanr_core::auth::Secret([1; 16]), 1),
            dir.opener(),
            dir.sealer(higanr_core::seal::Sender::Pong),
            higanr_core::candidate::Candidates::from_addrs(&[pa]).unwrap(),
            pa,
        );
        net.send(pa, b"warm");
        let _ = net.recv(&mut buf);
        let _ = net.recv_marked(&mut buf);
        let _ = net.now_us();
        assert!(net.pong_install(&r));
        let before = crate::test_alloc::count();
        net.send(pa, b"hello");
        let _ = net.recv(&mut buf);
        let _ = net.recv_marked(&mut buf);
        let _ = net.now_us();
        net.wait(100);
        assert!(net.pong_install(&r));
        net.pong_enable(true);
        net.pong_enable(false);
        let used = crate::test_alloc::count() - before;
        assert_eq!(used, 0, "ゲームスレッドの口で確保した");
    }

    /// 取り出している間に片方のリングへ積まれ続けても決まった数で戻り、もう片方の分も渡す。
    #[test]
    fn a_drain_of_the_spectate_queue_stops_while_one_family_keeps_filling() {
        let from: SocketAddr = "127.0.0.1:9".parse().expect("アドレス");
        let q = TwinQueue::default();
        q.push(false, from, b"4", 0);
        q.push(true, from, b"6", 0);
        let (mut v4, mut v6) = (0, 0);
        q.drain(|_, bytes, _| {
            if bytes == b"6" {
                v6 += 1;
                return;
            }
            v4 += 1;
            // 上限がなくなったときも検査が終わるように積み足すのは1,000通までにする。
            if v4 < 1_000 {
                q.push(false, from, b"4", 0);
            }
        });
        assert_eq!((v4, v6), (RING_SLOTS, 1));
        assert!(!q.is_empty(), "残りは次の周回で渡す");
        q.drain(|_, _, _| {});
        assert!(q.is_empty());
    }

    /// 接続した後は他人のパケットをいくら送ってもリングが埋まらず、相手の1通は全部届く。
    #[test]
    fn a_flood_from_others_cannot_push_out_the_peer_after_connecting() {
        use higanr_core::wire::Message;
        const SID: u32 = 0x4D11_0001;
        let _g = socket_lock();
        let peer = UdpSocket::bind(lo(0)).unwrap();
        let stranger = UdpSocket::bind(lo(0)).unwrap();
        let pa = peer.local_addr().unwrap();
        let (mut net, th) = open(lo(0), &[pa]).unwrap();
        let me = net.local_addr().unwrap();
        let dir = higanr_core::seal::DirKeys::from_raw([1; 32], [2; 32]);
        let key = higanr_core::auth::AuthKey::derive(&higanr_core::auth::Secret([1; 16]), SID);
        let mine = |sid: u32| {
            let mut out = [0u8; MAX_DATAGRAM];
            let n = wire::seal(
                &dir.swapped().sealer(higanr_core::seal::Sender::Link),
                &higanr_core::seal::Seq::new(),
                sid,
                &Message::Bye(ByeReason::Finished),
                &mut out,
            )
            .unwrap();
            out[..n].to_vec()
        };
        let settle = |want: u32| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let s = th.stats();
                let seen = s.ring.pushed + s.ring.dropped_full + s.foreign;
                if seen >= want || Instant::now() > deadline {
                    return s;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        // 接続する前は送信元を学ぶことがあるので全部積む。
        stranger.send_to(b"junk", me).unwrap();
        assert_eq!((settle(1).ring.pushed, th.stats().foreign), (1, 0));
        assert!(net.pong_install(&PongResponder::new(
            SID,
            key,
            dir.opener(),
            dir.sealer(higanr_core::seal::Sender::Pong),
            higanr_core::candidate::Candidates::from_addrs(&[pa]).unwrap(),
            pa,
        )));
        let flood = 3 * crate::net_ring::RING_SLOTS as u32;
        for i in 0..flood {
            // 順に、送信元が違うもの・送信元は相手だがセッションが違うもの・パケットの形でないもの。
            match i % 3 {
                0 => stranger.send_to(&mine(SID), me).unwrap(),
                1 => peer.send_to(&mine(SID ^ 1), me).unwrap(),
                _ => peer.send_to(b"junk", me).unwrap(),
            };
            settle(2 + i);
        }
        peer.send_to(&mine(SID), me).unwrap();
        let s = settle(2 + flood);
        assert_eq!(
            (s.ring.pushed, s.ring.dropped_full, s.foreign),
            (2, 0, flood)
        );
        let mut buf = [0u8; MAX_DATAGRAM];
        assert!(net.recv(&mut buf).is_some());
        assert_eq!(net.recv(&mut buf).map(|x| x.0), Some(pa));
    }

    #[test]
    fn send_refuses_non_loopback_destinations() {
        let _g = socket_lock();
        let peer = UdpSocket::bind(lo(0)).unwrap();
        let pa = peer.local_addr().unwrap();
        let (mut net, _th) = open(lo(0), &[pa]).unwrap();
        net.send(SocketAddr::from(([192, 0, 2, 1], 9)), b"x");
        net.send("[2001:db8::1]:9".parse().unwrap(), b"x");
        assert_eq!((net.send_counts(), net.send_refused()), ((0, 0), 2));
        net.send(pa, b"y");
        assert_eq!((net.send_counts(), net.send_refused()), ((1, 0), 2));
    }

    #[test]
    fn stun_query_gets_own_address_from_a_fake_server() {
        let _g = socket_lock();
        let fake = peer_sim::stun_fake::StunFake::spawn().unwrap();
        let (mut net, _th) = open(lo(0), &[lo(40_000)]).unwrap();
        let me = net.local_addr().unwrap();
        UdpSocket::bind(lo(0))
            .unwrap()
            .send_to(b"HGRT-early", me)
            .unwrap();
        assert_eq!(net.stun_query(fake.addr()), Ok(me));
        assert!(fake.answered() >= 1);
        assert!(
            net.stun_query(SocketAddr::from(([192, 0, 2, 1], 3478)))
                .is_err()
        );
    }

    #[test]
    #[ignore = "本物の UDP と 2 本のスレッドで実時間（1 秒ほど）を待つ。全件の回（build.bat）で --ignored で走る"]
    fn pong_comes_from_the_receive_thread_without_waiting_for_a_tick() {
        use crate::netplay::fake::FakeGame;
        use crate::netplay::{self, NetPlay};
        use higanr_core::auth::{AuthKey, Secret};
        use higanr_core::candidate::Candidates;
        use higanr_core::handshake::{self, Name};
        use higanr_core::link::Link;
        use higanr_core::wire::{ByeReason, Message, Seat};

        const SID: u32 = 0x9090_0001;
        const SECRET: Secret = Secret([0x5A; 16]);
        const TICK: u32 = 0;
        const STALL: u32 = 1;
        const CLOSE: u32 = 2;
        const DONE: u32 = 3;

        let _g = socket_lock();
        let psock = UdpSocket::bind(lo(0)).unwrap();
        let paddr = psock.local_addr().unwrap();
        let (mut net, th) = open(lo(0), &[paddr]).unwrap();
        let daddr = net.local_addr().unwrap();
        let cfg = |nonce: u64, peer: SocketAddr| link::Config {
            handshake: handshake::Config {
                session_id: SID,
                role_nonce: nonce,
                latency: 2,
                name: Name::new("p"),
                host_seat: Seat::P1,
            },
            secret: SECRET,
            peers: Candidates::from_addrs(&[peer]).unwrap(),
            key_seed: higanr_core::seal::KeySeed([0x4B; 32]),
        };
        let mut np = NetPlay::new(cfg(0xF000, paddr), netplay::Config::default(), &mut net);
        let mut game = FakeGame::new(1, 60, 1, 1);
        let mode = Arc::new(AtomicU32::new(TICK));
        let seen = Arc::new(AtomicU32::new(u32::MAX));
        let dll_connected = Arc::new(AtomicBool::new(false));

        let peer = {
            let (mode, seen, dll_connected) = (
                Arc::clone(&mode),
                Arc::clone(&seen),
                Arc::clone(&dll_connected),
            );
            std::thread::spawn(move || {
                struct Out<'a>(&'a UdpSocket);
                impl Outlet for Out<'_> {
                    fn send(&mut self, to: SocketAddr, bytes: &[u8]) {
                        let _ = self.0.send_to(bytes, to);
                    }
                }
                let psock = Arc::new(psock);
                let mut prx = UdpRecv::new(Arc::clone(&psock)).unwrap();
                let poll = Duration::from_millis(1);
                let t0 = Instant::now();
                let now = || t0.elapsed().as_millis() as u32;
                let mut link = Link::new(cfg(0x0001, daddr), 0);
                while !(link.connected().is_some() && dll_connected.load(Ordering::Acquire)) {
                    assert!(t0.elapsed() < Duration::from_secs(5), "繋がらない");
                    if let Ok((bytes, from)) = prx.recv(poll) {
                        link.on_datagram(from, bytes, now(), &mut Out(&psock));
                    }
                    link.poll(now(), &mut Out(&psock));
                }
                // ここからはセッションを動かさず、PINGを自分で作って返答を自分で読む。
                // 同じ鍵で番号が重ならないように、作るPINGはセッション（`Sender::Link`）とは別の送信者（観戦者）として暗号化する。
                let key = AuthKey::derive(&SECRET, SID);
                let keys = link.dir_keys().expect("繋がった");
                let seq = higanr_core::seal::Seq::new();
                let set_mode = |m: u32| {
                    mode.store(m, Ordering::Release);
                    let t = Instant::now();
                    while seen.load(Ordering::Acquire) != m {
                        assert!(
                            t.elapsed() < Duration::from_secs(2),
                            "dll が回し方 {m} を見ない"
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                };
                let send_ping = |t: u32| {
                    let mut out = [0u8; MAX_DATAGRAM];
                    let sealer = keys.sealer(higanr_core::seal::Sender::Spectator);
                    let n = wire::seal(
                        &sealer,
                        &seq,
                        SID,
                        &Message::Ping { send_time: t },
                        &mut out,
                    )
                    .expect("封じられる");
                    psock.send_to(&out[..n], daddr).unwrap();
                };
                let collect = |prx: &mut UdpRecv, from: Instant, dur: Duration| {
                    let mut got = Vec::new();
                    while from.elapsed() < dur {
                        if let Ok((bytes, _)) = prx.recv(poll)
                            && let Ok(p) = wire::decode(&key, Some(&keys.opener()), bytes)
                        {
                            got.push((from.elapsed(), p.msg));
                        }
                    }
                    got
                };
                let pongs = |got: &[(Duration, Message)], t: u32| -> Vec<Duration> {
                    got.iter()
                        .filter(|(_, m)| *m == Message::Pong { send_time: t })
                        .map(|(d, _)| *d)
                        .collect()
                };

                set_mode(STALL);
                while prx.recv(poll).is_ok() {}
                let t = Instant::now();
                send_ping(0xA1);
                let got_a = collect(&mut prx, t, Duration::from_millis(300));
                let a = pongs(&got_a, 0xA1);
                assert_eq!(a.len(), 1, "(A) tick を止めている間の PONG の数: {got_a:?}");
                assert!(
                    a[0] < Duration::from_millis(100),
                    "(A) PONG が遅い: {:?}",
                    a[0]
                );

                set_mode(TICK);
                let t = Instant::now();
                send_ping(0xA2);
                let got_b = collect(&mut prx, t, Duration::from_millis(300));
                assert_eq!(pongs(&got_b, 0xA2).len(), 1, "(B) PONG の数: {got_b:?}");
                assert_eq!(
                    pongs(&got_b, 0xA1).len(),
                    0,
                    "(B) 止めていた間の PING に箱が重ねた"
                );

                set_mode(CLOSE);
                std::thread::sleep(Duration::from_millis(50));
                set_mode(STALL);
                while prx.recv(poll).is_ok() {}
                let t = Instant::now();
                send_ping(0xA3);
                let got_c = collect(&mut prx, t, Duration::from_millis(200));
                assert_eq!(
                    pongs(&got_c, 0xA3).len(),
                    0,
                    "(C) 閉じた後に PONG を返した: {got_c:?}"
                );
                set_mode(TICK);
                let got_d = collect(&mut prx, t, Duration::from_millis(400));
                assert_eq!(
                    pongs(&got_d, 0xA3).len(),
                    0,
                    "(C) 閉じた後に PONG: {got_d:?}"
                );
                assert!(
                    got_d
                        .iter()
                        .any(|(_, m)| *m == Message::Bye(ByeReason::Finished)),
                    "(C) 閉じた後の PING に BYE が返らない: {got_d:?}"
                );
                mode.store(DONE, Ordering::Release);
                a[0]
            })
        };

        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let m = mode.load(Ordering::Acquire);
            if m == DONE || peer.is_finished() || Instant::now() > deadline {
                break;
            }
            if m != STALL {
                if m == CLOSE {
                    np.close(ByeReason::Finished);
                }
                np.on_input(&mut game, &mut net);
                if np.connected().is_some() {
                    dll_connected.store(true, Ordering::Release);
                }
            }
            seen.store(m, Ordering::Release);
            std::thread::sleep(Duration::from_millis(2));
        }
        let rtt = peer.join().unwrap_or_else(|e| std::panic::resume_unwind(e));
        let s = th.stats();
        let c = np.connected().expect("繋がっている").counts();
        assert!(s.pongs_sent >= 2, "{s:?}");
        assert_eq!((s.pongs_refused, s.pong_send_errors), (0, 0), "{s:?}");
        assert!(c.pong_by_receiver >= 2, "{c:?}");
        eprintln!(
            "tick を止めている間の PONG: {rtt:?} / 受信スレッドの PONG {} 通 / 箱が重ねなかった PING {} 通",
            s.pongs_sent, c.pong_by_receiver
        );
    }

    #[test]
    fn stun_by_name_gets_own_address_from_a_fake_server() {
        let _g = socket_lock();
        let fake = peer_sim::stun_fake::StunFake::spawn().unwrap();
        let text = format!(
            "[netplay]\nenable = 1\nbind = 127.0.0.1:0\npeer = 127.0.0.1:7002\nsession = 1\nstun = localhost:{}\n",
            fake.addr().port()
        );
        let s = crate::net_config::from_text(&text).unwrap().unwrap();
        assert!(
            matches!(s.stun, Some(StunTarget::Name { .. })),
            "{:?}",
            s.stun
        );
        let (mut net, _th) = open(lo(0), &s.peer_addrs()).unwrap();
        let me = net.local_addr().unwrap();
        let mut note = String::new();
        assert_eq!(stun_mapped(&s, &mut net, &mut note), Some(me), "{note}");
        assert!(
            note.contains(&format!(
                "STUN localhost:{} を引いて {}",
                fake.addr().port(),
                fake.addr()
            )) && note.contains("見えた自分のアドレス"),
            "{note}"
        );
        assert!(fake.answered() >= 1);
        let (mapped, state) = stun_state(&s, &mut net, &mut String::new());
        assert_eq!((mapped, state), (Some(me), Stun::Seen));
        let no_stun = crate::net_config::from_text(
            "[netplay]\nenable = 1\nbind = 127.0.0.1:0\npeer = 127.0.0.1:7002\nsession = 1\n",
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            stun_state(&no_stun, &mut net, &mut String::new()),
            (None, Stun::NotUsed)
        );
    }

    #[test]
    fn a_name_that_does_not_resolve_into_the_scope_continues_without_stun() {
        let _g = socket_lock();
        let wan = SocketAddr::from(([203, 0, 113, 1], 3478));
        let text = |scope: &str, name: &str| {
            format!(
                "[netplay]\nenable = 1\nscope = {scope}\nbind = 127.0.0.1:0\npeer = 127.0.0.1:7002\nsession = 1\nstun = {name}:3478\n"
            )
        };
        let s = crate::net_config::from_text(&text("lan", "stun.test.example"))
            .unwrap()
            .unwrap();
        let (mut net, _th) = open_scoped(Scope::Lan, lo(0), &s.peer_addrs()).unwrap();
        type Found = Result<Vec<SocketAddr>, String>;
        let cases: [(Found, &str); 4] = [
            (Ok(vec![wan]), "scope = lan"),
            (Ok(vec!["[fd00::1]:3478".parse().unwrap()]), "IPv4"),
            (
                Err("名前 stun.test.example を引けない: 合成".to_string()),
                "合成",
            ),
            (Ok(vec![]), "ありません"),
        ];
        for (found, want) in cases {
            let mut note = String::new();
            assert_eq!(
                stun_mapped_with(&s, &mut net, &mut note, |_, _| found.clone()),
                None
            );
            assert!(
                note.contains("STUN は使わない") && note.contains(want),
                "{note}"
            );
            let (_, state) =
                stun_state_with(&s, &mut net, &mut String::new(), |_, _| found, KEEP_OFF);
            assert!(
                matches!(&state, Stun::Skipped(e) if e.contains(want)),
                "{state:?}"
            );
        }
        assert_eq!((net.send_counts(), net.send_refused()), ((0, 0), 0));
        let s = crate::net_config::from_text(&text("loopback", "stun.cloudflare.com"))
            .unwrap()
            .unwrap();
        let (mut net, _th) = open(lo(0), &s.peer_addrs()).unwrap();
        let mut note = String::new();
        let r = stun_mapped_with(&s, &mut net, &mut note, |_, _| panic!("名前を引いた"));
        assert_eq!(r, None);
        assert!(note.contains("localhost 以外の名前"), "{note}");
        let t0 = Instant::now();
        let (_lc, pnote) = prepare_link(&s, &mut net, 9).unwrap();
        assert!(
            pnote.contains("STUN は使わない") && pnote.contains("接続コード"),
            "{pnote}"
        );
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "名前を引いて待った"
        );
    }

    #[test]
    fn resolve_stun_picks_the_first_address_of_the_same_family_inside_the_scope() {
        let name = |h: &str| StunTarget::Name {
            host: h.to_string(),
            port: 3478,
        };
        let sa = |s: &str| -> SocketAddr { s.parse().unwrap() };
        let never = |_: &str, _: u16| -> Result<Vec<SocketAddr>, String> { panic!("引いた") };
        let a = sa("198.51.100.1:3478");
        assert_eq!(
            resolve_stun(&StunTarget::Addr(a), Scope::Lan, true, never),
            Ok(a)
        );
        let list = vec![
            sa("203.0.113.1:3478"),
            sa("[fd00::1]:3478"),
            sa("0.0.0.0:3478"),
            sa("224.0.0.1:3478"),
            sa("192.168.1.9:3478"),
            sa("10.0.0.2:3478"),
        ];
        let got = |scope, v4, l: &[SocketAddr]| {
            let l = l.to_vec();
            resolve_stun(&name("stun.test.example"), scope, v4, move |h, p| {
                assert_eq!((h, p), ("stun.test.example", 3478));
                Ok(l)
            })
        };
        assert_eq!(got(Scope::Lan, true, &list), Ok(sa("192.168.1.9:3478")));
        assert_eq!(
            got(Scope::Internet, true, &list),
            Ok(sa("203.0.113.1:3478"))
        );
        assert_eq!(got(Scope::Lan, false, &list), Ok(sa("[fd00::1]:3478")));
        assert!(got(Scope::Lan, true, &[list[0], list[1], list[2], list[3]]).is_err());
        assert!(got(Scope::Internet, true, &[list[1], list[2], list[3]]).is_err());
        assert!(got(Scope::Lan, false, &[list[0], list[4]]).is_err());
        assert!(got(Scope::Lan, true, &[]).is_err());
        let e = resolve_stun(&name("stun.test.example"), Scope::Lan, true, |_, _| {
            Err("引く道具の誤り".to_string())
        })
        .unwrap_err();
        assert_eq!(e, "引く道具の誤り");
        let lo_addr = sa("127.0.0.1:3478");
        for h in ["localhost", "LOCALHOST"] {
            let r = resolve_stun(&name(h), Scope::Loopback, true, |_, _| Ok(vec![lo_addr]));
            assert_eq!(r, Ok(lo_addr), "{h}");
        }
        for h in ["stun.cloudflare.com", "localhost.example", "local"] {
            let e = resolve_stun(&name(h), Scope::Loopback, true, never).unwrap_err();
            assert!(e.contains("localhost 以外"), "{h}: {e}");
        }
        assert!(
            resolve_stun(&name("localhost"), Scope::Loopback, true, |_, _| Ok(vec![
                sa("192.168.1.9:3478")
            ]))
            .is_err()
        );
    }

    #[test]
    fn a_slow_lookup_is_given_up_and_a_fast_one_is_returned() {
        let t0 = Instant::now();
        let slow = run_with_timeout(
            || {
                std::thread::sleep(Duration::from_millis(400));
                7
            },
            Duration::from_millis(50),
        );
        assert_eq!(slow, Err(Stalled::TimedOut));
        assert!(
            t0.elapsed() < Duration::from_millis(300),
            "打ち切らずに待った"
        );
        assert_eq!(run_with_timeout(|| 7, Duration::from_secs(5)), Ok(7));
    }

    #[test]
    fn a_lookup_thread_that_could_not_start_is_not_reported_as_a_timeout() {
        let t0 = Instant::now();
        let r = run_with_timeout_via(
            |_job| Err(std::io::Error::other("スレッドの上限")),
            || 7,
            Duration::from_secs(5),
        );
        assert_eq!(r, Err(Stalled::NotStarted("スレッドの上限".to_string())));
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "起こせないのに待った"
        );
        let died = run_with_timeout(|| -> u32 { panic!("検査の panic") }, Duration::from_secs(5));
        assert_eq!(died, Err(Stalled::Died));

        let t = Duration::from_secs(2);
        let texts: Vec<String> = [
            Stalled::NotStarted("スレッドの上限".to_string()),
            Stalled::TimedOut,
            Stalled::Died,
        ]
        .iter()
        .map(|w| lookup_stalled_text("stun.test.example", t, w))
        .collect();
        assert!(
            texts[0].contains("作成不能") && texts[0].contains("スレッドの上限"),
            "{}",
            texts[0]
        );
        assert!(!texts[0].contains("打ち切"), "{}", texts[0]);
        assert!(
            texts[1].contains("2 秒で解決できず") && texts[1].contains("打ち切りました"),
            "{}",
            texts[1]
        );
        assert!(
            texts[2].contains("応答せずに終了しました") && !texts[2].contains("打ち切"),
            "{}",
            texts[2]
        );
        assert!(texts.iter().all(|s| s.contains("stun.test.example")));
    }

    #[test]
    fn the_route_judgement_accepts_an_egress_address_and_names_every_failure() {
        let ok = |s: &str| judge_route(Ok(()), Ok(s.parse().unwrap()));
        for a in [
            "192.168.1.9:50000",
            "203.0.113.5:1",
            "169.254.7.7:9",
            "127.0.0.1:9",
        ] {
            let want: IpAddr = a.parse::<SocketAddr>().unwrap().ip();
            assert_eq!(ok(a), Ok(want), "{a}");
        }
        for a in ["0.0.0.0:0", "224.0.0.1:9", "[::]:0", "[ff02::1]:9"] {
            let e = ok(a).unwrap_err();
            assert!(e.contains("経路") && e.contains("使えません"), "{a}: {e}");
        }
        let e = judge_route(
            Err(std::io::Error::other("ネットワークに届かない")),
            Ok(lo(9)),
        )
        .unwrap_err();
        assert!(
            e.contains("経路がありません") && e.contains("ネットワークに届かない"),
            "{e}"
        );
        let e = judge_route(Ok(()), Err(std::io::Error::other("アドレスが取れない"))).unwrap_err();
        assert!(
            e.contains("経路") && e.contains("アドレスが取れない"),
            "{e}"
        );
    }

    fn nic(ip: &str, gateway: bool, metric: u32) -> Adapter {
        Adapter {
            description: "Realtek PCIe GbE Family Controller".to_string(),
            name: "イーサネット".to_string(),
            prefix: 24,
            if_type: 6,
            oui: [0x3C, 0x52, 0x82],
            up: true,
            preferred: true,
            ip: ip.parse().unwrap(),
            gateway,
            metric,
        }
    }

    #[test]
    fn the_list_is_used_only_when_the_route_fails_and_a_tie_is_not_chosen() {
        let route_ok: IpAddr = "192.168.0.7".parse().unwrap();
        let never = || -> Result<Vec<Adapter>, String> {
            panic!("経路が引けたのに一覧を引いた")
        };
        assert_eq!(
            route_or_adapters(Ok(route_ok), never),
            Ok((route_ok, AddrSource::Route))
        );
        let no_route = || Err("外へ出る経路が無い: 到達できない".to_string());
        // 直結: 経路はなく、169.254が1つだけ。
        let direct = vec![nic("169.254.20.5", false, 25)];
        let (ip, src) = route_or_adapters(no_route(), || Ok(direct)).unwrap();
        assert_eq!(
            (ip, src),
            ("169.254.20.5".parse().unwrap(), AddrSource::Adapters)
        );
        // 同点: 選ばず、両方の理由とアドレスを並べる。
        let tie = vec![nic("192.168.0.10", true, 30), nic("192.168.0.20", true, 30)];
        let e = route_or_adapters(no_route(), || Ok(tie)).unwrap_err();
        assert!(
            e.contains("外へ出る経路が無い")
                && e.contains("決められません")
                && e.contains("192.168.0.10・192.168.0.20"),
            "{e}"
        );
        // 仮想だけ。
        let mut vpn = nic("10.8.0.6", true, 5);
        vpn.if_type = 131;
        let e = route_or_adapters(no_route(), || Ok(vec![vpn])).unwrap_err();
        assert!(
            e.contains("外へ出る経路が無い") && e.contains("LAN で使える"),
            "{e}"
        );
        // 一覧が引けない。
        let e = route_or_adapters(no_route(), || Err("一覧が引けない".to_string())).unwrap_err();
        assert!(
            e.contains("外へ出る経路が無い") && e.contains("一覧が引けない"),
            "{e}"
        );
    }

    /// 外へ出る経路がなければアダプターの一覧から選んだと文に書く。`scope = internet`でも直結の169.254を選べる。
    #[test]
    fn bind_auto_names_the_adapter_list_when_it_picks_from_it() {
        use crate::net_config::Bind;
        let list = || Ok(vec![nic("169.254.20.5", false, 25)]);
        let (a, note) = Bind::Auto(17723)
            .resolve_by(Scope::Lan, || {
                route_or_adapters(Err("外へ出る経路が無い: x".to_string()), list)
            })
            .unwrap();
        assert_eq!(a, "169.254.20.5:17723".parse::<SocketAddr>().unwrap());
        assert!(note.contains("アダプターの一覧"), "{note}");
        // scope = internet でも直結の169.254を選べる。
        let (a, note) = Bind::Auto(17723)
            .resolve_by(Scope::Internet, || {
                route_or_adapters(Err("外へ出る経路が無い: x".to_string()), list)
            })
            .unwrap();
        assert_eq!(a, "169.254.20.5:17723".parse::<SocketAddr>().unwrap());
        assert!(note.contains("scope = internet"), "{note}");
        // 経路が決まったときはアダプターの一覧を使わない。
        let (_, note) = Bind::Auto(17723)
            .resolve_by(Scope::Lan, || {
                route_or_adapters(Ok("192.168.0.7".parse().unwrap()), list)
            })
            .unwrap();
        assert!(
            note.contains("外へ出る経路の自分のアドレス") && !note.contains("アダプター"),
            "{note}"
        );
        // 範囲loopbackでは一覧を引かない。
        let (a, _) = Bind::Auto(17723)
            .resolve_by(Scope::Loopback, || -> Result<_, String> {
                panic!("loopback で引いた")
            })
            .unwrap();
        assert!(a.ip().is_loopback());
    }

    #[test]
    fn the_route_probe_smoke_does_not_panic_on_this_os() {
        match probe_route_ip() {
            Ok(ip) => assert!(!ip.is_unspecified() && !ip.is_multicast(), "{ip}"),
            Err(e) => assert!(e.contains("経路"), "{e}"),
        }
    }

    #[test]
    fn the_ipv6_route_probe_smoke_does_not_panic_on_this_os() {
        match probe_route_ipv6() {
            Ok(ip) => {
                assert!(!ip.is_unspecified() && !ip.is_multicast(), "{ip}");
                let chosen = choose_v6_source(Ok(ip));
                eprintln!(
                    "IPV6-ROUTE: 引けた（族 {}・世界に通じるアドレスとして採れる {}）",
                    if ip.is_ipv6() { "IPv6" } else { "IPv4" },
                    chosen.is_ok()
                );
                if let Ok(v6) = chosen {
                    assert!(is_global_unicast_v6(v6));
                }
            }
            Err(e) => {
                assert!(e.contains("経路") || e.contains("IPv6"), "{e}");
                eprintln!("IPV6-ROUTE: 引けない（{e}）");
            }
        }
    }

    #[test]
    #[ignore = "STUN の打ち切りを実時間（2 秒）で見る。全件の回（build.bat）で --ignored で走る"]
    fn stun_query_times_out_on_a_silent_server() {
        let _g = socket_lock();
        let silent = UdpSocket::bind(lo(0)).unwrap();
        let (mut net, _th) = open(lo(0), &[lo(40_000)]).unwrap();
        let t0 = Instant::now();
        let r = net.stun_query(silent.local_addr().unwrap());
        let took = t0.elapsed();
        assert!(r.unwrap_err().contains("返りませんでした"));
        assert!(
            took >= Duration::from_millis(1_900) && took < Duration::from_secs(4),
            "{took:?}"
        );
        let text = format!(
            "[netplay]\nenable = 1\nbind = 127.0.0.1:0\npeer = 127.0.0.1:7002\nsession = 1\nstun = {}\n",
            silent.local_addr().unwrap()
        );
        let s = crate::net_config::from_text(&text).unwrap().unwrap();
        let (mapped, state) = stun_state(&s, &mut net, &mut String::new());
        assert_eq!(mapped, None);
        assert!(
            matches!(&state, Stun::NoAnswer(e) if e.contains("返りませんでした")),
            "{state:?}"
        );
    }

    #[test]
    fn prepare_link_draws_a_secret_and_writes_own_code() {
        let _g = socket_lock();
        let fake = peer_sim::stun_fake::StunFake::spawn().unwrap();
        let text = format!(
            "[netplay]\nenable = 1\nbind = 127.0.0.1:0\npeer = 127.0.0.1:7002\nsession = 0x1234\nstun = {}\n",
            fake.addr()
        );
        let s = crate::net_config::from_text(&text).unwrap().unwrap();
        let (mut net, _th) = open(lo(0), &s.peer_addrs()).unwrap();
        let me = net.local_addr().unwrap();
        let (lc, note) = prepare_link(&s, &mut net, 9).unwrap();
        let code_text = note
            .rsplit(": ")
            .next()
            .expect("接続コードが文に無い")
            .to_string();
        let c = higanr_core::code::read_initiator(&code_text, 0).unwrap();
        assert_eq!(c.secret, Some(lc.secret), "コードの秘密と箱の秘密が違う");
        assert_ne!(lc.secret, peer_sim::cli::DEFAULT_SECRET);
        assert_eq!(c.session_id, 0x1234);
        let addrs: Vec<SocketAddr> = c.candidates.as_slice().iter().map(|x| x.addr).collect();
        assert_eq!(addrs, vec![me]);
        assert!(note.contains("見えた自分のアドレス"), "{note}");
        let (lc2, _) = prepare_link(&s, &mut net, 9).unwrap();
        assert_ne!(lc.secret, lc2.secret);
        assert_ne!(lc.key_seed, lc2.key_seed, "2 つの箱が同じ鍵の種を使った");
        let s2 = crate::net_config::from_text(
            &(text.replace("stun = ", "; stun = ") + "secret = 00112233445566778899aabbccddeeff\n"),
        )
        .unwrap()
        .unwrap();
        let (lc3, note3) = prepare_link(&s2, &mut net, 9).unwrap();
        assert_eq!(lc3.secret.to_hex(), "00112233445566778899aabbccddeeff");
        assert!(note3.is_empty(), "{note3}");
        let (lc4, _) = prepare_link(&s2, &mut net, 9).unwrap();
        assert_eq!(lc4.secret, lc3.secret);
        assert_ne!(lc3.key_seed, lc4.key_seed, "秘密が同じ箱の鍵の種が同じ");
        assert_ne!(lc3.key_seed, lc.key_seed);
    }

    // ---- STUNの聞き直し ----
    //
    // 本物のSTUNへは送らない。loopbackの偽のSTUNサーバー（peer_simの`stun_fake`）に短い間隔で聞く。

    fn wait_for(limit: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let t = Instant::now();
        while t.elapsed() < limit {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cond()
    }

    fn keeping(
        interval: Duration,
    ) -> (
        peer_sim::stun_fake::StunFake,
        GameNet,
        RecvThread,
        SocketAddr,
    ) {
        let fake = peer_sim::stun_fake::StunFake::spawn().unwrap();
        let (mut net, th) = open_for_code_scoped(Scope::Internet, lo(0)).unwrap();
        let mapped = net.stun_query(fake.addr()).unwrap();
        net.note_stun_answer(mapped);
        assert!(net.keep_stun_mapping(fake.addr(), mapped, interval));
        (fake, net, th, mapped)
    }

    #[test]
    fn the_keeper_asks_the_same_stun_on_the_interval_and_stops_when_the_link_is_up() {
        let _g = socket_lock();
        let every = Duration::from_millis(100);
        let (fake, mut net, th, mapped) = keeping(every);
        assert!(
            !net.keep_stun_mapping(fake.addr(), mapped, every),
            "2 回目の置きを受け付けた"
        );
        let base = fake.received();
        let t0 = Instant::now();
        assert!(wait_for(Duration::from_secs(5), || {
            th.diag().keep.counts.sent >= 4
        }));
        let took = t0.elapsed();
        let d = th.diag();
        assert!(took >= Duration::from_millis(280), "{took:?}");
        let upper = u32::try_from(took.as_millis() / 100).unwrap() + 1;
        assert!(d.keep.counts.sent <= upper, "{:?} {took:?}", d.keep);
        assert!(d.keep.installed && d.keep.running);
        assert!(wait_for(Duration::from_secs(2), || {
            th.diag().keep.counts.answered >= 3
        }));
        let d = th.diag();
        let got = fake.received() - base;
        assert!(
            got <= d.keep.counts.sent && got + 1 >= d.keep.counts.sent,
            "偽の STUN が受けた {got} / 送った {:?}",
            d.keep
        );
        assert_eq!(
            (d.keep.counts.changed_port, d.keep.counts.changed_addr),
            (0, 0),
            "同じアドレスの答えを変わったと数えた"
        );
        let other = UdpSocket::bind(lo(0)).unwrap();
        other
            .send_to(b"HGRT-while-keeping", net.local_addr().unwrap())
            .unwrap();
        let mut buf = [0u8; MAX_DATAGRAM];
        let mut from_others = Vec::new();
        assert!(wait_for(Duration::from_secs(2), || {
            while let Some((from, n, _)) = net.recv(&mut buf) {
                from_others.push((from, buf[..n].to_vec()));
            }
            from_others.iter().any(|(_, b)| b == b"HGRT-while-keeping")
        }));
        assert!(
            from_others.iter().all(|(f, _)| *f != fake.addr()),
            "聞き直しの答えがリングへ流れた: {from_others:?}"
        );
        net.link_up();
        assert!(wait_for(Duration::from_secs(2), || {
            !th.diag().keep.running
        }));
        let sent = th.diag().keep.counts.sent;
        let seen = fake.received();
        std::thread::sleep(Duration::from_millis(450));
        assert_eq!(th.diag().keep.counts.sent, sent, "繋がった後も送った");
        assert_eq!(fake.received(), seen, "繋がった後も STUN へ届いた");
        while net.recv(&mut buf).is_some() {}
        net.sock
            .send_to(&stun::encode_binding_request([7; 12]), fake.addr())
            .unwrap();
        assert!(wait_for(Duration::from_secs(2), || {
            matches!(net.recv(&mut buf), Some((f, _, _)) if f == fake.addr())
        }));
    }

    #[test]
    fn the_keeper_counts_a_moved_port_once_and_sees_it_move_back() {
        let _g = socket_lock();
        let (fake, _net, th, _) = keeping(Duration::from_millis(60));
        let answers = |n: u32| {
            wait_for(Duration::from_secs(5), || {
                th.diag().keep.counts.answered >= n
            })
        };
        assert!(answers(2));
        let c = th.diag().keep.counts;
        assert_eq!(
            (c.changed_port, c.changed_addr, c.differs_from_code),
            (0, 0, false)
        );
        fake.set_shift(7);
        assert!(wait_for(Duration::from_secs(5), || {
            th.diag().keep.counts.changed_port >= 1
        }));
        let at = th.diag().keep.counts.answered;
        assert!(answers(at + 3));
        let c = th.diag().keep.counts;
        assert_eq!(
            (c.changed_port, c.changed_addr, c.differs_from_code),
            (1, 0, true),
            "{c:?}"
        );
        fake.set_shift(0);
        assert!(wait_for(Duration::from_secs(5), || {
            th.diag().keep.counts.changed_port >= 2
        }));
        assert!(answers(th.diag().keep.counts.answered + 2));
        let d = th.diag();
        assert_eq!(
            (
                d.keep.counts.changed_port,
                d.keep.counts.changed_addr,
                d.keep.counts.differs_from_code
            ),
            (2, 0, false)
        );
        assert!(
            d.keep_text()
                .contains("変わった 2 回（ポートだけ 2 / アドレスも 0）"),
            "{}",
            d.keep_text()
        );
        fake.set_silent(true);
        let (sent, answered) = (d.keep.counts.sent, d.keep.counts.answered);
        std::thread::sleep(Duration::from_millis(150));
        let answered = answered.max(th.diag().keep.counts.answered);
        assert!(wait_for(Duration::from_secs(5), || {
            th.diag().keep.counts.sent >= sent + 4
        }));
        assert_eq!(
            th.diag().keep.counts.answered,
            answered,
            "答えが返らないのに答えを数えた"
        );
    }

    /// 観戦者へ配信する側を受信スレッドに設定し、接続の状態（`LinkSlot`）を観戦コードを作る`OnewayCode`へ渡す。配信側のスレッドは作らない。
    fn armed_spectate(
        th: &RecvThread,
        me: SocketAddr,
        mapped: SocketAddr,
    ) -> (
        Arc<spectate_host::Shared>,
        crate::spectate_offer::OnewayCode,
        Arc<crate::netplay::LinkSlot>,
    ) {
        let s = crate::net_config::from_text(
            "[netplay]\nenable = 1\nbind = 127.0.0.1:0\npeer = 127.0.0.1:7002\nsession = 1\n",
        )
        .unwrap()
        .unwrap();
        let a = crate::spectate_offer::arm_with(
            &s,
            me,
            Some(mapped),
            None,
            None,
            None,
            || Ok(0x5EED_2C02),
            || Ok(Secret([4; SECRET_LEN])),
        )
        .unwrap();
        let sp = Arc::clone(a.parts.sender.shared());
        assert!(th.install_spectate(a.parts.sender));
        let slot = Arc::new(crate::netplay::LinkSlot::new());
        a.oneway.follow_link(Arc::clone(&slot));
        (sp, a.oneway, slot)
    }

    /// ルームで配信する試合のホスト（2人とも観戦を許可・配信側のスレッドあり）は、接続した後もネットワークを閉じるまで聞き直す。
    /// STUNの宛先がIPv6なら接続した後は聞き直さない。
    #[test]
    fn a_casting_host_keeps_asking_past_the_link_until_the_network_closes() {
        use higanr_core::lockstep::Role;
        let _g = socket_lock();
        let (fake, mut net, th, mapped) = keeping(Duration::from_millis(60));
        let (sp, _oneway, slot) = armed_spectate(&th, net.local_addr().unwrap(), mapped);
        let v4 = fake.addr();
        let v6: SocketAddr = "[::1]:3478".parse().unwrap();
        // 接続する前はアドレスファミリによらず上限まで聞き直す。上限の31分は待てないので経過時間を渡して見る。
        assert!(keep_wanted(&th.shared, KEEP_MAX_MS - 1, v4));
        assert!(keep_wanted(&th.shared, KEEP_MAX_MS - 1, v6));
        assert!(!keep_wanted(&th.shared, KEEP_MAX_MS, v4));
        slot.mark_may_list(true);
        slot.mark_role(Role::Host);
        sp.offer.mark_casting_for_test();
        net.link_up();
        assert!(keep_wanted(&th.shared, u32::MAX, v4));
        assert!(
            !keep_wanted(&th.shared, 0, v6),
            "IPv6 の宛先へ接続の後も聞き直す"
        );
        let sent = || th.diag().keep.counts.sent;
        let at = sent();
        assert!(wait_for(Duration::from_secs(5), || sent() >= at + 4));
        assert!(th.diag().keep.running);
        // 配信側のスレッドが止まっても、2人とも観戦を許可した試合のホストなら続ける。
        sp.stop_offer();
        assert!(keep_wanted(&th.shared, 0, v4));
        let at = sent();
        assert!(wait_for(Duration::from_secs(5), || sent() >= at + 2));
        // ネットワークを閉じたら、STUNへ何も届かない。
        drop(th);
        std::thread::sleep(Duration::from_millis(100));
        let seen = fake.received();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(fake.received(), seen, "閉じた後も STUN へ届いた");
    }

    /// 観戦コード（Ctrl+C）だけで配信する試合では、2人とも観戦を許可したときのホストだけが聞き直しを続ける。観戦コードには今の外側のアドレスを書く。
    #[test]
    fn a_host_both_allow_keeps_asking_for_the_watch_code_and_writes_the_new_port() {
        use higanr_core::lockstep::Role;
        let _g = socket_lock();
        let (fake, mut net, th, mapped) = keeping(Duration::from_millis(60));
        let (sp, oneway, slot) = armed_spectate(&th, net.local_addr().unwrap(), mapped);
        let v4 = fake.addr();
        let sent = || th.diag().keep.counts.sent;
        let resting = |why: &str| {
            assert!(!keep_wanted(&th.shared, 0, v4), "{why}");
            assert!(
                wait_for(Duration::from_secs(2), || !th.diag().keep.running),
                "{why}"
            );
            let n = sent();
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(sent(), n, "{why}: 接続の後も送った");
            n
        };
        net.link_up();
        // 2人とも許可していてもゲストは休む。
        slot.mark_may_list(true);
        slot.mark_role(Role::Guest);
        resting("ゲスト");
        // 片方が禁止していればホストも休む。
        slot.mark_role(Role::Host);
        slot.mark_may_list(false);
        let rested = resting("片方が禁止のホスト");
        // 2人とも許可した試合のホストは接続の後も上限なく続ける。
        slot.mark_may_list(true);
        assert!(keep_wanted(&th.shared, u32::MAX, v4));
        assert!(wait_for(Duration::from_secs(5), || sent() >= rested + 4));
        assert!(th.diag().keep.running);
        let watch_addrs = || {
            let now = now_unix();
            higanr_core::code::read_spectate(&oneway.write(now).unwrap(), now)
                .unwrap()
                .code
                .candidates
                .as_slice()
                .iter()
                .map(|c| c.addr)
                .collect::<Vec<_>>()
        };
        let moved = SocketAddr::new(mapped.ip(), mapped.port().wrapping_add(7));
        assert!(!watch_addrs().contains(&moved));
        fake.set_shift(7);
        assert!(wait_for(Duration::from_secs(5), || {
            sp.offer.mapped() == Some(moved)
        }));
        let w = watch_addrs();
        assert!(w.contains(&moved), "観戦コードが新しいポートでない: {w:?}");
    }

    #[test]
    fn the_keeper_runs_only_for_internet_with_a_stun() {
        let _g = socket_lock();
        assert_eq!(
            [Scope::Loopback, Scope::Lan, Scope::Internet].map(keeps_mapping_fresh),
            [false, false, true]
        );
        let fake = peer_sim::stun_fake::StunFake::spawn().unwrap();
        let every = Duration::from_millis(40);
        let text = |scope: &str, stun: &str| {
            format!(
                "[netplay]\nenable = 1\nscope = {scope}\nbind = 127.0.0.1:0\npeer = 127.0.0.1:7002\nsession = 1\n{stun}\n"
            )
        };
        // `keeping`がtrueなら聞き直しが3通届くまで待つ（最大5秒）。falseなら400 ms待って1通も来ないことを見る。
        let run = |scope: Scope, ini: &str, keeping: bool| {
            let s = crate::net_config::from_text(ini).unwrap().unwrap();
            let (mut net, th) = open_for_code_scoped(scope, lo(0)).unwrap();
            let mut note = String::new();
            let r = stun_state_with(
                &s,
                &mut net,
                &mut note,
                |_, _| Err("引かない".into()),
                every,
            );
            let after_first = fake.received();
            if keeping {
                wait_for(Duration::from_secs(5), || {
                    fake.received() - after_first >= 3
                });
            } else {
                std::thread::sleep(Duration::from_millis(400));
            }
            (r, note, th.diag(), fake.received() - after_first)
        };
        let stun = format!("stun = {}", fake.addr());
        let (r, note, d, extra) = run(Scope::Internet, &text("internet", &stun), true);
        assert_eq!(r.1, Stun::Seen);
        assert!(d.keep.installed && extra >= 3, "{d:?} {extra}");
        assert!(note.contains("STUN の聞き直し: "), "{note}");
        assert!(note.contains("秒ごとに同じ STUN へ"), "{note}");
        assert!(d.port_kept == Some(true) && d.stun_at_ms.is_some(), "{d:?}");
        for scope in [Scope::Lan, Scope::Loopback] {
            let (r, note, d, extra) = run(scope, &text(scope.name(), &stun), false);
            assert_eq!(r.1, Stun::Seen, "{scope:?}: 最初の問い合わせは通る");
            assert!(!d.keep.installed, "{scope:?}: {d:?}");
            assert_eq!(extra, 0, "{scope:?}: 聞き直しを送った");
            assert!(!note.contains("聞き直し"), "{scope:?}: {note}");
        }
        let before = fake.received();
        let (r, _, d, _) = run(Scope::Internet, &text("internet", "stun ="), false);
        assert_eq!(r.1, Stun::NotUsed);
        assert!(!d.keep.installed && d.keep.counts == stun::KeepCounts::default());
        assert_eq!(fake.received(), before);
    }

    #[test]
    #[ignore = "答えない STUN の打ち切りを実時間（2 秒）で待つ。全件の回（build.bat）で --ignored で走る"]
    fn the_keeper_is_not_placed_when_the_first_stun_gets_no_answer() {
        let _g = socket_lock();
        let fake = peer_sim::stun_fake::StunFake::spawn().unwrap();
        fake.set_silent(true);
        let ini = format!(
            "[netplay]\nenable = 1\nscope = internet\nbind = 127.0.0.1:0\npeer = 127.0.0.1:7002\nsession = 1\nstun = {}\n",
            fake.addr()
        );
        let s = crate::net_config::from_text(&ini).unwrap().unwrap();
        let (mut net, th) = open_for_code_scoped(Scope::Internet, lo(0)).unwrap();
        let r = stun_state_with(
            &s,
            &mut net,
            &mut String::new(),
            |_, _| Err("引かない".into()),
            Duration::from_millis(40),
        );
        assert!(matches!(r.1, Stun::NoAnswer(_)), "{:?}", r.1);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!th.diag().keep.installed, "答えが無いのに置いた");
        assert!(fake.received() <= stun::QUERY_TRIES);
    }

    #[test]
    #[ignore = "答えない STUN の打ち切りを実時間（2 秒）で待つ。全件の回（build.bat）で --ignored で走る"]
    fn when_the_first_stun_is_silent_the_second_answer_goes_into_the_code() {
        let _g = socket_lock();
        let f1 = peer_sim::stun_fake::StunFake::spawn().unwrap();
        f1.set_silent(true);
        let f2 = peer_sim::stun_fake::StunFake::spawn().unwrap();
        let addr2 = f2.addr();
        let s = second_settings("internet", f1.addr(), STUN2_NAME);
        let (mut net, th) = open_for_code_scoped(Scope::Internet, lo(0)).unwrap();
        let me = net.local_addr().unwrap();
        let asked = Arc::new(Mutex::new(None));
        let asked2 = Arc::clone(&asked);
        let mut note = String::new();
        let r = stun_state_inner(
            &s,
            &mut net,
            &mut note,
            |_, _| Err("引かない".into()),
            Duration::from_millis(40),
            move |h, p| {
                *asked2.lock().unwrap() = Some((h.to_string(), p));
                Ok(vec![addr2])
            },
        );
        assert_eq!(r, (Some(me), Stun::Seen), "{note}");
        assert_eq!(
            asked.lock().unwrap().clone(),
            Some(("stun2.test.example".to_string(), 3478))
        );
        assert!(
            note.contains("1 か所目が答えないので 2 か所目の STUN"),
            "{note}"
        );
        assert!(th.diag().keep.installed, "聞き直しを置いていない");
        assert!(note.contains("秒ごとに 2 か所目の STUN へ"), "{note}");
        let before = f2.received();
        assert!(wait_for(Duration::from_secs(2), || f2.received() > before));
        assert!(f1.received() <= stun::QUERY_TRIES);
        drop(th);

        let s = second_settings("lan", f1.addr(), STUN2_NAME);
        let (mut net, _th) = open_for_code_scoped(Scope::Lan, lo(0)).unwrap();
        let looked = Arc::new(Mutex::new(false));
        let looked2 = Arc::clone(&looked);
        let r = stun_state_inner(
            &s,
            &mut net,
            &mut String::new(),
            |_, _| Err("引かない".into()),
            KEEP_OFF,
            move |_, _| {
                *looked2.lock().unwrap() = true;
                Ok(vec![addr2])
            },
        );
        assert_eq!(r.0, None, "{:?}", r.1);
        assert!(!*looked.lock().unwrap(), "lan で 2 か所目の名前を引いた");
    }

    // ---- 2か所目のSTUN ----
    //
    // 本物のSTUNへは送らない。loopbackの偽のSTUNサーバーを2つ作り、`stun`と`stun2`に指定する。
    // `stun2`は名前で書き、偽の名前解決の関数を渡す。

    fn second_settings(scope: &str, first: SocketAddr, stun2: &str) -> NetSettings {
        crate::net_config::from_text(&format!(
            "[netplay]\nenable = 1\nscope = {scope}\nbind = 127.0.0.1:0\npeer = 127.0.0.1:7002\nsession = 1\nstun = {first}\n{stun2}\n"
        ))
        .unwrap()
        .unwrap()
    }

    const STUN2_NAME: &str = "stun2 = stun2.test.example:3478";

    #[test]
    fn the_second_stun_tells_a_same_mapping_from_a_port_that_moves_with_the_destination() {
        let _g = socket_lock();
        let f1 = peer_sim::stun_fake::StunFake::spawn().unwrap();
        for (shift, want) in [(0u16, stun::Mapping::Same), (9, stun::Mapping::PortOnly)] {
            let f2 = peer_sim::stun_fake::StunFake::spawn_shifted(shift).unwrap();
            let s = second_settings("internet", f1.addr(), STUN2_NAME);
            let (mut net, th) = open_for_code_scoped(Scope::Internet, lo(0)).unwrap();
            let me = net.local_addr().unwrap();
            let addr2 = f2.addr();
            let asked = Arc::new(Mutex::new(None));
            let asked2 = Arc::clone(&asked);
            let (mapped, state) = stun_state_inner(
                &s,
                &mut net,
                &mut String::new(),
                |_, _| Err("引かない".into()),
                KEEP_OFF,
                move |h, p| {
                    *asked2.lock().unwrap() = Some((h.to_string(), p));
                    Ok(vec![addr2])
                },
            );
            assert_eq!(
                (mapped, state),
                (Some(me), Stun::Seen),
                "1 か所目は今までどおり"
            );
            assert!(
                wait_for(Duration::from_secs(5), || th.diag().second
                    == SecondStun::Compared(want)),
                "shift {shift}: {:?}",
                th.diag().second
            );
            assert_eq!(
                asked.lock().unwrap().clone(),
                Some(("stun2.test.example".to_string(), 3478))
            );
            assert_eq!(th.diag().second.depends_on_destination(), Some(shift != 0));
            assert_eq!(
                net.own_nat().symmetry,
                Symmetry::from_depends(Some(shift != 0))
            );
            assert!(wait_for(Duration::from_secs(2), || f2
                .last_from()
                .is_some()));
            assert_eq!(f2.last_from(), Some(me));
            let mut b = [0u8; MAX_DATAGRAM];
            assert!(net.recv(&mut b).is_none(), "2 か所目の答えがリングへ届いた");
            assert!(!th.diag().second.text().contains("127.0.0.1"));
        }
    }

    #[test]
    fn the_second_stun_is_asked_only_for_internet_with_a_stun_and_a_stun2() {
        let _g = socket_lock();
        assert_eq!(
            [Scope::Loopback, Scope::Lan, Scope::Internet].map(asks_second_stun),
            [false, false, true]
        );
        let f1 = peer_sim::stun_fake::StunFake::spawn().unwrap();
        let f2 = peer_sim::stun_fake::StunFake::spawn().unwrap();
        let addr2 = f2.addr();
        let run = |scope: Scope, stun2: &str, with_stun: bool, expect_ask: bool| {
            let mut s = second_settings(scope.name(), f1.addr(), stun2);
            if !with_stun {
                s.stun = None;
            }
            let (mut net, th) = open_for_code_scoped(scope, lo(0)).unwrap();
            let called = Arc::new(AtomicBool::new(false));
            let called2 = Arc::clone(&called);
            let before = f2.received();
            let _ = stun_state_inner(
                &s,
                &mut net,
                &mut String::new(),
                |_, _| Err("引かない".into()),
                KEEP_OFF,
                move |_, _| {
                    called2.store(true, Ordering::Relaxed);
                    Ok(vec![addr2])
                },
            );
            if expect_ask {
                // 問い合わせは別のスレッドが送るので、PCの負荷が高いと届くまでに400 msを超えることがある。
                wait_for(Duration::from_secs(3), || f2.received() > before);
            } else {
                std::thread::sleep(Duration::from_millis(400));
            }
            (
                called.load(Ordering::Relaxed),
                f2.received() - before,
                th.diag().second,
            )
        };
        for (scope, stun2, with_stun) in [
            (Scope::Loopback, STUN2_NAME, true),
            (Scope::Lan, STUN2_NAME, true),
            (Scope::Internet, "stun2 =", true),
            (Scope::Internet, "", true),
            (Scope::Internet, STUN2_NAME, false),
        ] {
            let (called, got, second) = run(scope, stun2, with_stun, false);
            assert!(
                !called && got == 0 && second == SecondStun::NotAsked,
                "{scope:?} {stun2:?} stun {with_stun}: 名前を引いた {called} / 2 か所目が受けた {got} / {second:?}"
            );
        }
        let (called, got, second) = run(Scope::Internet, STUN2_NAME, true, true);
        assert!(
            called && got >= 1 && second != SecondStun::NotAsked,
            "肯定の行で聞いていない: {called} {got} {second:?}"
        );
    }

    #[test]
    fn the_second_stun_does_not_hold_back_the_first_answer_while_the_name_is_looked_up() {
        let _g = socket_lock();
        let f1 = peer_sim::stun_fake::StunFake::spawn().unwrap();
        let f2 = peer_sim::stun_fake::StunFake::spawn().unwrap();
        let addr2 = f2.addr();
        let s = second_settings("internet", f1.addr(), STUN2_NAME);
        let (mut net, th) = open_for_code_scoped(Scope::Internet, lo(0)).unwrap();
        let me = net.local_addr().unwrap();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        let finished2 = Arc::clone(&finished);
        let (mapped, state) = stun_state_inner(
            &s,
            &mut net,
            &mut String::new(),
            |_, _| Err("引かない".into()),
            KEEP_OFF,
            move |_, _| {
                let _ = gate.recv_timeout(Duration::from_secs(5));
                finished2.store(true, Ordering::Relaxed);
                Ok(vec![addr2])
            },
        );
        assert!(
            !finished.load(Ordering::Relaxed),
            "名前引きの終わりを待ってから戻った"
        );
        assert_eq!((mapped, state), (Some(me), Stun::Seen));
        assert_eq!(th.diag().second, SecondStun::Pending);
        assert_eq!(f2.received(), 0, "名前を引き終える前に送った");
        release.send(()).unwrap();
        assert!(
            wait_for(Duration::from_secs(5), || th.diag().second
                == SecondStun::Compared(stun::Mapping::Same)),
            "{:?}",
            th.diag().second
        );
    }

    #[test]
    #[ignore = "2 か所目の問い合わせが諦めるまで（2 秒）の内に偽の答えを確かめる実時間の検査。全件の回で --ignored で 1 本ずつ走る"]
    fn the_second_stun_ignores_answers_from_other_sources_and_other_transactions() {
        let _g = socket_lock();
        let f1 = peer_sim::stun_fake::StunFake::spawn().unwrap();
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let spoofer = UdpSocket::bind("127.0.0.1:0").unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let addr2 = server.local_addr().unwrap();
        let s = second_settings("internet", f1.addr(), STUN2_NAME);
        let (mut net, th) = open_for_code_scoped(Scope::Internet, lo(0)).unwrap();
        let me = net.local_addr().unwrap();
        let _ = stun_state_inner(
            &s,
            &mut net,
            &mut String::new(),
            |_, _| Err("引かない".into()),
            KEEP_OFF,
            move |_, _| Ok(vec![addr2]),
        );
        let answer = |txn: stun::TransactionId, a: SocketAddr| {
            let mut out = [0u8; stun::MAX_SUCCESS_LEN];
            let n = stun::encode_binding_success(txn, a, &mut out);
            out[..n].to_vec()
        };
        let mut buf = [0u8; 1500];
        let (n, client) = server
            .recv_from(&mut buf)
            .expect("2 か所目へ問い合わせが来ない");
        assert_eq!(client, me, "同じ受信ソケットから出ていない");
        let txn = stun::binding_request_txn(&buf[..n]).expect("STUN の問い合わせでない");
        let moved = SocketAddr::new(me.ip(), me.port().wrapping_add(100));
        let v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), me.port());
        spoofer.send_to(&answer(txn, moved), me).unwrap();
        server.send_to(&answer([9; 12], moved), me).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            th.diag().second,
            SecondStun::Pending,
            "偽の答えで結論が出た"
        );
        server.send_to(&answer(txn, me), me).unwrap();
        assert!(
            wait_for(Duration::from_secs(5), || th.diag().second
                == SecondStun::Compared(stun::Mapping::Same)),
            "{:?}",
            th.diag().second
        );
        server.send_to(&answer(txn, moved), me).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(th.diag().second, SecondStun::Compared(stun::Mapping::Same));

        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let addr2 = server.local_addr().unwrap();
        let s = second_settings("internet", f1.addr(), STUN2_NAME);
        let (mut net, th) = open_for_code_scoped(Scope::Internet, lo(0)).unwrap();
        let _ = stun_state_inner(
            &s,
            &mut net,
            &mut String::new(),
            |_, _| Err("引かない".into()),
            KEEP_OFF,
            move |_, _| Ok(vec![addr2]),
        );
        let (n, client) = server
            .recv_from(&mut buf)
            .expect("2 回目の問い合わせが来ない");
        let txn = stun::binding_request_txn(&buf[..n]).unwrap();
        server.send_to(&answer(txn, v6), client).unwrap();
        assert!(
            wait_for(Duration::from_secs(5), || th.diag().second
                == SecondStun::Incomparable),
            "{:?}",
            th.diag().second
        );
    }

    #[test]
    fn the_second_stun_is_skipped_for_the_same_server_an_unresolvable_name_or_a_panic() {
        let _g = socket_lock();
        let f1 = peer_sim::stun_fake::StunFake::spawn().unwrap();
        let addr1 = f1.addr();
        let names = ["1 か所目と同じアドレス", "引けない", "範囲の外", "パニック"];
        for (i, name) in names.into_iter().enumerate() {
            let s = second_settings("internet", addr1, STUN2_NAME);
            let (mut net, th) = open_for_code_scoped(Scope::Internet, lo(0)).unwrap();
            let me = net.local_addr().unwrap();
            let (mapped, state) = stun_state_inner(
                &s,
                &mut net,
                &mut String::new(),
                |_, _| Err("引かない".into()),
                KEEP_OFF,
                move |_, _| match i {
                    0 => Ok(vec![addr1]),
                    1 => Err("合成".to_string()),
                    2 => Ok(vec![SocketAddr::from(([224, 0, 0, 1], 3478))]),
                    _ => panic!("名前引きの中のパニック（検査のための合成）"),
                },
            );
            assert_eq!((mapped, state), (Some(me), Stun::Seen), "{name}");
            assert!(
                wait_for(Duration::from_secs(5), || th.diag().second
                    == SecondStun::Skipped),
                "{name}: {:?}",
                th.diag().second
            );
        }
    }

    #[test]
    #[ignore = "答えない 2 か所目を実時間（2 秒余り）で待つ。全件の回（build.bat）で --ignored で走る"]
    fn the_second_stun_gives_up_quietly_when_it_gets_no_answer() {
        let _g = socket_lock();
        let f1 = peer_sim::stun_fake::StunFake::spawn().unwrap();
        let f2 = peer_sim::stun_fake::StunFake::spawn().unwrap();
        f2.set_silent(true);
        let addr2 = f2.addr();
        let s = second_settings("internet", f1.addr(), STUN2_NAME);
        let (mut net, th) = open_for_code_scoped(Scope::Internet, lo(0)).unwrap();
        let t0 = Instant::now();
        let (mapped, state) = stun_state_inner(
            &s,
            &mut net,
            &mut String::new(),
            |_, _| Err("引かない".into()),
            KEEP_OFF,
            move |_, _| Ok(vec![addr2]),
        );
        let took = t0.elapsed();
        assert!(mapped.is_some() && state == Stun::Seen);
        assert!(took < Duration::from_millis(1_000), "{took:?}");
        assert!(
            wait_for(Duration::from_secs(8), || th.diag().second
                == SecondStun::NoAnswer),
            "{:?}",
            th.diag().second
        );
        // 上限は厳密に見る。下限はloopbackのUDPが失われることがあるので2通少なくてもよい。
        wait_for(Duration::from_secs(3), || {
            f2.received() >= stun::QUERY_TRIES
        });
        let got = f2.received();
        assert!(
            (stun::QUERY_TRIES - 2..=stun::QUERY_TRIES).contains(&got),
            "8 回聞いて諦める: {got}"
        );
    }

    #[test]
    fn diagnostics_count_send_errors_by_candidate_kind_and_remember_own_candidates() {
        use higanr_core::candidate::CandKind;
        let _g = socket_lock();
        let (mut net, th) = open_for_code_scoped(Scope::Internet, lo(0)).unwrap();
        let peer = UdpSocket::bind(lo(0)).unwrap();
        net.send(peer.local_addr().unwrap(), b"ok");
        assert_eq!(
            th.diag().send_errors,
            [0; KIND_SLOTS],
            "送れたのに誤りに数えた"
        );
        net.send("[2001:db8::2]:40000".parse().unwrap(), b"x");
        assert_eq!(net.send_counts(), (2, 1));
        assert_eq!(
            th.diag().send_errors,
            [0, 0, 0, 1],
            "IPv6 への送りの誤りが IPv6 の欄に数えられていない"
        );
        let c = |k, a: &str| Candidate::new(k, a.parse().unwrap()).unwrap();
        net.note_own_candidates(&[
            c(CandKind::External, "203.0.113.5:1000"),
            c(CandKind::Host, "192.168.1.5:47001"),
            c(CandKind::Host, "10.0.0.5:47001"),
            c(CandKind::Ipv6, "[2001:db8::5]:47001"),
            c(CandKind::Host, "172.16.0.5:47001"),
        ]);
        assert_eq!(th.diag().own_cands, [0, 3, 1, 1]);
        assert_eq!(th.diag().stun_at_ms, None);
        assert_eq!(th.diag().port_kept, None);
        let me = net.local_addr().unwrap();
        net.note_stun_answer(me);
        assert_eq!(th.diag().port_kept, Some(true));
        assert!(th.diag().stun_at_ms.is_some());
        net.note_stun_answer(SocketAddr::new(me.ip(), me.port().wrapping_add(1)));
        assert_eq!(th.diag().port_kept, Some(false));
    }

    // ---- IPv6の経路 ----

    fn v6lo(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port)
    }

    /// このPCでIPv6のloopback（`::1`）が使えるかどうか。
    /// 使えないと検査は何も調べずに通るので、測れなかったことを標準エラーに書く。
    fn v6_loopback_or_unmeasured(what: &str) -> bool {
        match UdpSocket::bind(v6lo(0)) {
            Ok(_) => true,
            Err(e) => {
                eprintln!(
                    "IPV6-UNMEASURED: {what}: この PC では [::1] を bind できない（{e}）。この検査は測れていない"
                );
                false
            }
        }
    }

    fn unused_v6_port() -> u16 {
        UdpSocket::bind(v6lo(0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn ipv6_settings(scope: &str, extra: &str) -> NetSettings {
        crate::net_config::from_text(&format!(
            "[netplay]\nenable = 1\nscope = {scope}\nbind = 127.0.0.1:0\npeer = 127.0.0.1:7002\nsession = 1\n{extra}\n"
        ))
        .unwrap()
        .unwrap()
    }

    #[test]
    fn the_v6_source_is_taken_only_when_it_is_global_unicast() {
        for ok in ["2400:cb00::7", "2a00:1450::1", "2001:200::1"] {
            let ip: Ipv6Addr = ok.parse().unwrap();
            assert_eq!(choose_v6_source(Ok(IpAddr::V6(ip))), Ok(ip), "{ok}");
        }
        for ng in [
            "2001::1",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "2002::1",
            "2001:db8::1",
            "fe80::1",
            "fd00::1",
            "::1",
            "::",
            "ff02::1",
            "192.168.0.2",
            "203.0.113.5",
        ] {
            let ip: IpAddr = ng.parse().unwrap();
            let e = choose_v6_source(Ok(ip)).expect_err(ng);
            assert!(e.contains(&ip.to_string()), "{ng}: {e}");
        }
        assert_eq!(
            choose_v6_source(Err("外へ出る経路が無い: x".to_string())),
            Err("外へ出る経路が無い: x".to_string())
        );
    }

    #[test]
    fn the_ipv6_path_opens_only_for_internet_with_a_global_source_and_failures_keep_ipv4() {
        let _g = socket_lock();
        let boom = || -> Result<IpAddr, String> { panic!("経路を引いた") };
        for scope in ["loopback", "lan"] {
            let s = ipv6_settings(scope, "");
            let (net, _th) = open_for_code_scoped(s.scope, lo(0)).unwrap();
            let mut note = String::new();
            assert_eq!(open_ipv6_with(&s, &net, &mut note, boom), None, "{scope}");
            assert!(note.is_empty(), "{scope}: 範囲の外では何も書かない: {note}");
        }
        let (net, _th) = open_for_code_scoped(Scope::Internet, lo(0)).unwrap();
        let v4 = net.local_addr();
        let off = ipv6_settings("internet", "ipv6 = off");
        let mut note = String::new();
        assert_eq!(open_ipv6_with(&off, &net, &mut note, boom), None);
        assert!(note.contains("ipv6 = off"), "{note}");
        let on = ipv6_settings("internet", "");
        let cases: [(Result<IpAddr, String>, &str); 4] = [
            (Err("外へ出る経路が無い: テスト".to_string()), "経路が無い"),
            (Ok(IpAddr::V6(Ipv6Addr::LOCALHOST)), "世界に通じる"),
            (Ok("fe80::1".parse().unwrap()), "世界に通じる"),
            (Ok("2400:cb00::7".parse().unwrap()), "bind 失敗"),
        ];
        for (route, want) in cases {
            let mut note = String::new();
            assert_eq!(open_ipv6_with(&on, &net, &mut note, || route), None);
            assert!(
                note.contains("IPv6 の経路は使わない") && note.contains(want),
                "{want}: {note}"
            );
        }
        assert_eq!(
            net.local_addr(),
            v4,
            "IPv6 の失敗が IPv4 の受信ソケットを変えた"
        );
    }

    #[test]
    fn own_addresses_in_the_open_note_are_kind_and_port_only() {
        assert_eq!(
            kind_port("[2606:4700::10]:47001".parse().unwrap()),
            "外:47001"
        );
        assert_eq!(kind_port("203.0.113.7:50000".parse().unwrap()), "外:50000");
        assert_eq!(
            kind_port("[::1]:47001".parse().unwrap()),
            "同じ PC の中:47001"
        );
        if !v6_loopback_or_unmeasured("開いた行の IPv6") {
            return;
        }
        let (net, _th) = open(lo(0), &[lo(9)]).unwrap();
        let mut note = String::new();
        let got = open_ipv6_on(&net, Ipv6Addr::LOCALHOST, &mut note).expect(&note);
        assert!(note.contains("受信ソケット 同じ PC の中:"), "{note}");
        assert!(
            !note.contains("::1") && !note.contains(&got.to_string()),
            "{note}"
        );
    }

    #[test]
    fn the_ipv6_port_follows_the_ipv4_one_and_falls_back_to_any() {
        let _g = socket_lock();
        if !v6_loopback_or_unmeasured("IPv6 のポートの決め方") {
            return;
        }
        let (net, _th) = open_for_code_scoped(Scope::Internet, lo(0)).unwrap();
        let p4 = net.local_addr().unwrap().port();
        if UdpSocket::bind(v6lo(p4)).is_err() {
            eprintln!(
                "IPV6-UNMEASURED: 同じ番号 {p4} の [::1] が使用中。同じ番号を採る枝は測れていない"
            );
        } else {
            let mut note = String::new();
            let got = open_ipv6_on(&net, Ipv6Addr::LOCALHOST, &mut note).expect(&note);
            assert_eq!(got, v6lo(p4), "同じ番号を先に試さない: {note}");
            assert!(note.contains(&kind_port(got)), "{note}");
        }
        let (net2, _th2) = open_for_code_scoped(Scope::Internet, lo(0)).unwrap();
        let p4b = net2.local_addr().unwrap().port();
        let Ok(_hold) = UdpSocket::bind(v6lo(p4b)) else {
            eprintln!("IPV6-UNMEASURED: 同じ番号 {p4b} を塞げない。逃げ道の枝は測れていない");
            return;
        };
        let mut note = String::new();
        let got = open_ipv6_on(&net2, Ipv6Addr::LOCALHOST, &mut note).expect(&note);
        assert_ne!(got.port(), p4b, "塞がった番号を開いた?: {note}");
        assert!(got.is_ipv6() && got.port() != 0, "{got}");
    }

    #[test]
    fn ipv6_datagrams_reach_their_own_ring_and_wake_the_waiter() {
        let _g = socket_lock();
        if !v6_loopback_or_unmeasured("IPv6 のリング") {
            return;
        }
        let (mut a, tha) = open_for_code(lo(0)).unwrap();
        let (mut b, thb) = open_for_code(lo(0)).unwrap();
        let a6 = a.open_ipv6(v6lo(0)).unwrap();
        let b6 = b.open_ipv6(v6lo(0)).unwrap();
        assert!(a6.is_ipv6() && a6.port() != 0 && b6.port() != 0);
        assert!(a.open_ipv6(v6lo(0)).is_err(), "2 回目を開けた");
        assert!(
            a.open_ipv6(lo(0)).is_err(),
            "IPv4 のアドレスで IPv6 の受信ソケットを開けた"
        );
        let t0 = Instant::now();
        a.send(b6, b"HGRT-v6");
        b.wait(1_000_000);
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "イベントで起きない"
        );
        let mut buf = [0u8; MAX_DATAGRAM];
        let mut got = None;
        for _ in 0..100 {
            if let Some(x) = b.recv(&mut buf) {
                got = Some(x);
                break;
            }
            b.wait(2_000);
        }
        let (from, n, _) = got.expect("IPv6 のリングから取り出せない");
        assert!(
            higanr_core::candidate::same_endpoint(from, a6),
            "{from} / {a6}"
        );
        assert_eq!(&buf[..n], b"HGRT-v6");
        b.send(a6, b"back-v6");
        let mut back = None;
        for _ in 0..100 {
            if let Some(x) = a.recv_marked(&mut buf) {
                back = Some(x);
                break;
            }
            a.wait(2_000);
        }
        let (from, n, _, marked) = back.expect("返しが届かない");
        assert!(
            higanr_core::candidate::same_endpoint(from, b6),
            "{from} / {b6}"
        );
        assert_eq!((&buf[..n], marked), (&b"back-v6"[..], false));
        let (sa, sb) = (tha.stats(), thb.stats());
        assert_eq!((sb.ring.pushed, sb.ring6.pushed), (0, 1), "{sb:?}");
        assert_eq!((sa.ring.pushed, sa.ring6.pushed), (0, 1), "{sa:?}");
        assert_eq!((a.send_counts(), b.send_counts()), ((1, 0), (1, 0)));
    }

    #[test]
    fn stopping_the_receive_thread_also_stops_the_ipv6_thread_and_frees_the_port() {
        let _g = socket_lock();
        if !v6_loopback_or_unmeasured("IPv6 の片づけ") {
            return;
        }
        let (net, mut th) = open_for_code(lo(0)).unwrap();
        let a6 = net.open_ipv6(v6lo(0)).unwrap();
        assert!(
            th.shared.join6.lock().unwrap().is_some(),
            "IPv6 の受信スレッドの持ち手を置いていない"
        );
        th.halt();
        assert!(
            th.shared.join6.lock().unwrap().is_none(),
            "止めたのに IPv6 の受信スレッドを待っていない"
        );
        let stats = th.stop();
        drop(net);
        assert_eq!(stats.ring6.pushed, 0);
        UdpSocket::bind(a6).expect("止めた直後に IPv6 の受信ソケットが塞がったまま");
    }

    #[test]
    fn an_ipv6_primary_socket_still_sends_to_ipv6_and_refuses_a_second_ipv6_path() {
        let _g = socket_lock();
        if !v6_loopback_or_unmeasured("IPv6 の受信ソケット") {
            return;
        }
        let peer = UdpSocket::bind(v6lo(0)).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (mut net, th) = open_for_code(v6lo(0)).unwrap();
        let me = net.local_addr().unwrap();
        assert!(
            net.open_ipv6(v6lo(0)).is_err(),
            "受信ソケットが IPv6 なのに足せた"
        );
        net.send(peer.local_addr().unwrap(), b"from-v6-primary");
        let mut rb = [0u8; 64];
        let (n, from) = peer
            .recv_from(&mut rb)
            .expect("受信ソケットから IPv6 の宛先へ送れない");
        assert_eq!((&rb[..n], from), (&b"from-v6-primary"[..], me));
        assert_eq!(net.send_counts(), (1, 0));
        peer.send_to(b"HGRT-x", me).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while th.stats().ring.pushed < 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let s = th.stats();
        assert_eq!((s.ring.pushed, s.ring6.pushed), (1, 0), "{s:?}");
    }

    #[test]
    fn ipv6_game_side_calls_never_allocate() {
        let _g = socket_lock();
        if !v6_loopback_or_unmeasured("IPv6 の確保") {
            return;
        }
        let (mut a, tha) = open_for_code(lo(0)).unwrap();
        let a6 = a.open_ipv6(v6lo(0)).unwrap();
        let mut buf = [0u8; MAX_DATAGRAM];
        a.send(a6, b"warm");
        let deadline = Instant::now() + Duration::from_secs(2);
        while tha.stats().ring6.pushed < 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(a.recv(&mut buf).is_some(), "暖め: IPv6 のリングに届かない");
        a.send(a6, b"x");
        a.send(a6, b"y");
        while tha.stats().ring6.pushed < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let before = crate::test_alloc::count();
        let one = a.recv(&mut buf);
        let two = a.recv_marked(&mut buf);
        a.send(a6, b"z");
        let none = a.recv(&mut buf);
        let used = crate::test_alloc::count() - before;
        assert!(
            one.is_some() && two.is_some(),
            "取り出せていない（この検査の前提）"
        );
        let _ = none;
        assert_eq!(used, 0, "IPv6 の経路を開いたゲームスレッドの口で確保した");
    }

    #[test]
    fn the_receive_thread_answers_ipv6_pings_from_the_socket_of_the_path_family() {
        use higanr_core::auth::AuthKey;
        use higanr_core::candidate::Candidates;
        use higanr_core::wire::Message;
        const SID: u32 = 0x6060_0002;
        let _g = socket_lock();
        if !v6_loopback_or_unmeasured("IPv6 の PONG") {
            return;
        }
        let secret = Secret([0x6C; 16]);
        let key = AuthKey::derive(&secret, SID);
        let (mut a, tha) = open_for_code(lo(0)).unwrap();
        let a4 = a.local_addr().unwrap();
        let a6 = a.open_ipv6(v6lo(0)).unwrap();
        let peer6 = UdpSocket::bind(v6lo(0)).unwrap();
        let peer4 = UdpSocket::bind(lo(0)).unwrap();
        let (p6, p4) = (peer6.local_addr().unwrap(), peer4.local_addr().unwrap());
        for s in [&peer6, &peer4] {
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        }
        // 接続した経路はIPv6（p6）。相手の候補はp6とp4の両方。鍵は0x61が送る向き、0x62が受ける向き。相手役は逆の鍵を使う。
        let dir = higanr_core::seal::DirKeys::from_raw([0x61; 32], [0x62; 32]);
        let peer_dir = dir.swapped();
        let r = PongResponder::new(
            SID,
            key.clone(),
            dir.opener(),
            dir.sealer(higanr_core::seal::Sender::Pong),
            Candidates::from_addrs(&[p6, p4]).unwrap(),
            p6,
        );
        assert!(a.pong_install(&r));
        a.pong_enable(true);
        let now = (a.now_us() / 1_000) as u32;
        a.heartbeat(now);
        let peer_seq = higanr_core::seal::Seq::new();
        let ping = |t: u32| {
            let mut out = [0u8; MAX_DATAGRAM];
            let sealer = peer_dir.sealer(higanr_core::seal::Sender::Link);
            let n = wire::seal(
                &sealer,
                &peer_seq,
                SID,
                &Message::Ping { send_time: t },
                &mut out,
            )
            .expect("封じられる");
            out[..n].to_vec()
        };
        let pong_of = |s: &UdpSocket| {
            let mut rb = [0u8; MAX_DATAGRAM];
            let (n, from) = s.recv_from(&mut rb).expect("PONG が返らない");
            (
                from,
                wire::decode(&key, Some(&peer_dir.opener()), &rb[..n]).map(|p| p.msg),
            )
        };
        peer6.send_to(&ping(0x61), a6).unwrap();
        let (from, msg) = pong_of(&peer6);
        assert!(higanr_core::candidate::same_endpoint(from, a6), "{from}");
        assert_eq!(msg, Ok(Message::Pong { send_time: 0x61 }));
        peer4.send_to(&ping(0x62), a4).unwrap();
        let (from, msg) = pong_of(&peer6);
        assert!(higanr_core::candidate::same_endpoint(from, a6), "{from}");
        assert_eq!(msg, Ok(Message::Pong { send_time: 0x62 }));
        let stranger = UdpSocket::bind(v6lo(0)).unwrap();
        stranger
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        stranger.send_to(&ping(0x63), a6).unwrap();
        let mut rb = [0u8; MAX_DATAGRAM];
        assert!(
            stranger.recv_from(&mut rb).is_err(),
            "候補にない送り元に返した"
        );
        assert_eq!(tha.stats().pongs_sent, 2);
    }

    #[test]
    fn two_game_nets_connect_over_ipv6_or_ipv4_whichever_candidates_are_alive() {
        let _g = socket_lock();
        if !v6_loopback_or_unmeasured("IPv6 で繋がる") {
            return;
        }
        for (kill_v4, kill_v6) in [(true, false), (false, true), (false, false)] {
            let (mut an, atha) = open_for_code(lo(0)).unwrap();
            let (mut bn, bth) = open_for_code(lo(0)).unwrap();
            let (a4, b4) = (an.local_addr().unwrap(), bn.local_addr().unwrap());
            let a6 = an.open_ipv6(v6lo(0)).unwrap();
            let b6 = bn.open_ipv6(v6lo(0)).unwrap();
            let dead4 = || {
                let s = UdpSocket::bind(lo(0)).unwrap();
                s.local_addr().unwrap()
            };
            let dead6 = || v6lo(unused_v6_port());
            let a_sees_b = [
                if kill_v4 { dead4() } else { b4 },
                if kill_v6 { dead6() } else { b6 },
            ];
            let b_sees_a = [
                if kill_v4 { dead4() } else { a4 },
                if kill_v6 { dead6() } else { a6 },
            ];
            let cfg = |nonce: u64, peers: &[SocketAddr]| link::Config {
                handshake: higanr_core::handshake::Config {
                    session_id: 0x6060_0001,
                    role_nonce: nonce,
                    latency: 2,
                    name: higanr_core::handshake::Name::new("v6"),
                    host_seat: higanr_core::wire::Seat::P1,
                },
                secret: Secret([0x6B; 16]),
                peers: higanr_core::candidate::Candidates::from_addrs(peers).unwrap(),
                key_seed: higanr_core::seal::KeySeed([0x4B; 32]),
            };
            let mut la = link::Link::new(cfg(1, &a_sees_b), 0);
            let mut lb = link::Link::new(cfg(2, &b_sees_a), 0);
            let t0 = Instant::now();
            let now = || t0.elapsed().as_millis() as u32;
            let mut buf = [0u8; MAX_DATAGRAM];
            while !(la.connected().is_some() && lb.connected().is_some()) {
                assert!(
                    t0.elapsed() < Duration::from_secs(5),
                    "v4 を外す {kill_v4} / v6 を外す {kill_v6}: 繋がらない（A {:?} / B {:?}）",
                    la.handshake_state(),
                    lb.handshake_state()
                );
                la.poll(now(), &mut an);
                lb.poll(now(), &mut bn);
                while let Some((from, n, _)) = an.recv(&mut buf) {
                    la.on_datagram(from, &buf[..n], now(), &mut an);
                }
                while let Some((from, n, _)) = bn.recv(&mut buf) {
                    lb.on_datagram(from, &buf[..n], now(), &mut bn);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let rtt_until = Instant::now() + Duration::from_secs(5);
            let rtt = |l: &link::Link| l.connected().and_then(|c| c.liveness().rtt_ms());
            while !(rtt(&la).is_some() && rtt(&lb).is_some()) && Instant::now() < rtt_until {
                la.poll(now(), &mut an);
                lb.poll(now(), &mut bn);
                while let Some((from, n, _)) = an.recv(&mut buf) {
                    la.on_datagram(from, &buf[..n], now(), &mut an);
                }
                while let Some((from, n, _)) = bn.recv(&mut buf) {
                    lb.on_datagram(from, &buf[..n], now(), &mut bn);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let tag = format!("v4 を外す {kill_v4} / v6 を外す {kill_v6}");
            assert!(
                rtt(&la).is_some() && rtt(&lb).is_some(),
                "{tag}: RTT が測れない"
            );
            let (sa, sb) = (atha.stats(), bth.stats());
            let same = higanr_core::candidate::same_endpoint;
            if kill_v4 {
                assert!(
                    la.path().is_some_and(|p| same(p, b6)),
                    "{tag}: {:?}",
                    la.path()
                );
                assert!(
                    lb.path().is_some_and(|p| same(p, a6)),
                    "{tag}: {:?}",
                    lb.path()
                );
                assert_eq!(
                    (sa.ring.pushed, sb.ring.pushed),
                    (0, 0),
                    "{tag}: IPv4 に届いた"
                );
                assert!(sa.ring6.pushed > 0 && sb.ring6.pushed > 0, "{tag}");
            } else if kill_v6 {
                assert!(
                    la.path().is_some_and(|p| same(p, b4)),
                    "{tag}: {:?}",
                    la.path()
                );
                assert!(
                    lb.path().is_some_and(|p| same(p, a4)),
                    "{tag}: {:?}",
                    lb.path()
                );
                assert_eq!(
                    (sa.ring6.pushed, sb.ring6.pushed),
                    (0, 0),
                    "{tag}: IPv6 に届いた"
                );
                assert!(sa.ring.pushed > 0 && sb.ring.pushed > 0, "{tag}");
            } else {
                assert!(la.path().is_some() && lb.path().is_some(), "{tag}");
            }
            assert_eq!(an.send_counts().1 + bn.send_counts().1, 0, "{tag}");
        }
    }

    #[test]
    fn one_sided_ipv6_peer_still_connects_over_ipv4_and_counts_the_v6_send_errors() {
        let _g = socket_lock();
        if !v6_loopback_or_unmeasured("片側だけ IPv6 でも IPv4 で繋がる") {
            return;
        }
        let (mut an, atha) = open_for_code(lo(0)).unwrap();
        let (mut bn, bth) = open_for_code(lo(0)).unwrap();
        let (a4, b4) = (an.local_addr().unwrap(), bn.local_addr().unwrap());
        let a6 = an.open_ipv6(v6lo(0)).unwrap();
        let a_sees_b = [b4];
        let b_sees_a = [a4, a6];
        let cfg = |nonce: u64, peers: &[SocketAddr]| link::Config {
            handshake: higanr_core::handshake::Config {
                session_id: 0x6060_0002,
                role_nonce: nonce,
                latency: 2,
                name: higanr_core::handshake::Name::new("v6"),
                host_seat: higanr_core::wire::Seat::P1,
            },
            secret: Secret([0x6C; 16]),
            peers: higanr_core::candidate::Candidates::from_addrs(peers).unwrap(),
            key_seed: higanr_core::seal::KeySeed([0x4B; 32]),
        };
        let mut la = link::Link::new(cfg(1, &a_sees_b), 0);
        let mut lb = link::Link::new(cfg(2, &b_sees_a), 0);
        let t0 = Instant::now();
        let now = || t0.elapsed().as_millis() as u32;
        let mut buf = [0u8; MAX_DATAGRAM];
        while !(la.connected().is_some() && lb.connected().is_some()) {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "片側だけ IPv6: 繋がらない（A {:?} / B {:?}）",
                la.handshake_state(),
                lb.handshake_state()
            );
            la.poll(now(), &mut an);
            lb.poll(now(), &mut bn);
            while let Some((from, n, _)) = an.recv(&mut buf) {
                la.on_datagram(from, &buf[..n], now(), &mut an);
            }
            while let Some((from, n, _)) = bn.recv(&mut buf) {
                lb.on_datagram(from, &buf[..n], now(), &mut bn);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let same = higanr_core::candidate::same_endpoint;
        assert!(la.path().is_some_and(|p| same(p, b4)), "{:?}", la.path());
        assert!(lb.path().is_some_and(|p| same(p, a4)), "{:?}", lb.path());
        assert_eq!(atha.stats().ring6.pushed, 0, "A の IPv6 のソケットに届いた");
        assert!(atha.stats().ring.pushed > 0 && bth.stats().ring.pushed > 0);
        // BがIPv6の宛先へ送った分だけが誤りになる。
        // 宛先の`[::1]`はloopbackなので、IPv6でなく同じPCの中の候補として数えられる（添字0）。ここでは合計だけを見る。
        let errs = bn.send_counts().1;
        assert!(errs > 0, "B の送りの誤りが数えられていない");
        assert_eq!(
            bth.diag().send_errors.iter().sum::<u32>() as u64,
            errs,
            "欄の合計: {:?}",
            bth.diag().send_errors
        );
        assert_eq!(an.send_counts().1, 0, "A の送りに誤りがある");
    }
}

#[cfg(test)]
mod pong_gate_tests {
    use super::*;
    use higanr_core::auth::AuthKey;
    use higanr_core::candidate::Candidates;
    use higanr_core::wire::Message;

    const SID: u32 = 0x5C0F_E001;

    fn shared(scope: Scope) -> Shared {
        Shared {
            ring: RecvRing::new(),
            t0: Instant::now(),
            event: Arc::new(Event::new().expect("イベント")),
            stop: AtomicBool::new(false),
            conn_resets: AtomicU32::new(0),
            recv_errors: AtomicU32::new(0),
            foreign: AtomicU32::new(0),
            pong: PongSlot::default(),
            delay: AtomicU64::new(NO_SNAPSHOT),
            host_uplink: AtomicU32::new(0),
            spectate: SpectateSlot::default(),
            watch: WatchRxSlot::default(),
            scope,
            keep: KeepSlot::default(),
            second: SecondSlot::default(),
            diag: DiagSlot::default(),
            sock6: std::sync::OnceLock::new(),
            ring6: RecvRing::new(),
            join6: Mutex::new(None),
            upnp: std::sync::OnceLock::new(),
            watch_upnp: std::sync::OnceLock::new(),
        }
    }

    fn install(s: &Shared, path: SocketAddr) {
        let key = AuthKey::derive(&Secret([0x33; 16]), SID);
        let peers = Candidates::from_addrs(&[path]).expect("候補");
        let dir = test_dir();
        *s.pong.responder.lock().unwrap() = Some(PongResponder::new(
            SID,
            key,
            dir.opener(),
            dir.sealer(higanr_core::seal::Sender::Pong),
            peers,
            path,
        ));
        s.pong.generation.store(1, Ordering::Release);
        s.pong.on.store(true, Ordering::Release);
        s.pong.beat.store(now_ms(s).max(1), Ordering::Release);
    }

    /// 送る向きと受ける向きの鍵。相手役は逆の鍵で暗号化する。
    fn test_dir() -> higanr_core::seal::DirKeys {
        higanr_core::seal::DirKeys::from_raw([0x33; 32], [0x34; 32])
    }

    fn ping() -> Vec<u8> {
        let mut buf = [0u8; MAX_DATAGRAM];
        let sealer = test_dir().swapped().sealer(higanr_core::seal::Sender::Link);
        let n = wire::seal(
            &sealer,
            &higanr_core::seal::Seq::new(),
            SID,
            &Message::Ping { send_time: 7 },
            &mut buf,
        )
        .expect("封じられる");
        buf[..n].to_vec()
    }

    /// PINGを1つ渡したときの結果。(`answer_ping`の戻り値, 返した数, 範囲の外で送らなかった数, 送信の誤りの数)
    fn answer(scope: Scope, path: SocketAddr) -> (bool, u32, u32, u32) {
        let sock = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let s = shared(scope);
        install(&s, path);
        let mut cache = (0, None);
        let r = answer_ping(&sock, &s, &mut cache, path, &ping());
        let p = &s.pong;
        (
            r,
            p.sent.load(Ordering::Relaxed),
            p.refused.load(Ordering::Relaxed),
            p.send_errors.load(Ordering::Relaxed),
        )
    }

    #[test]
    fn the_receive_thread_gate_uses_the_opened_scope() {
        let dest = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let local = dest.local_addr().unwrap();
        let lan = SocketAddr::from(([10, 255, 255, 254], 47_001));
        assert_eq!(answer(Scope::Loopback, local), (true, 1, 0, 0));
        let (r, sent, refused, _) = answer(Scope::Loopback, lan);
        assert_eq!((r, sent, refused), (false, 0, 1));
        for scope in [Scope::Lan, Scope::Internet] {
            let (_, _, refused, _) = answer(scope, lan);
            assert_eq!(refused, 0, "{scope:?} で LAN の経路をガードで止めた");
        }
        for scope in [Scope::Loopback, Scope::Lan, Scope::Internet] {
            let (_net, th) =
                open_for_code_scoped(scope, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
            assert_eq!(th.shared.scope, scope);
        }
    }

    /// 許可される宛先（VPNのネットワークの中）へは実際に送ってしまうので、断る側だけを見る。
    #[test]
    fn the_receive_thread_gate_refuses_outside_a_widened_lan_scope() {
        let radmin =
            Scope::LanVpn(higanr_core::vpn_net::Net4::new(Ipv4Addr::new(26, 1, 2, 3), 8).unwrap());
        let at = |a: [u8; 4]| SocketAddr::from((a, 47_001));
        for refused in [
            at([26, 0, 0, 0]),
            at([26, 255, 255, 255]),
            at([27, 0, 0, 1]),
            at([203, 0, 113, 2]),
        ] {
            let (r, sent, count, _) = answer(radmin, refused);
            assert_eq!((r, sent, count), (false, 0, 1), "{refused}");
        }
        let (r, sent, count, _) = answer(Scope::Lan, at([26, 12, 34, 56]));
        assert_eq!(
            (r, sent, count),
            (false, 0, 1),
            "lan の返信が VPN の宛先を通した"
        );
    }

    /// 相手役として1通受けて読む。
    fn read_at_peer(dest: &UdpSocket) -> Option<Message> {
        let mut buf = [0u8; 2048];
        let (n, _) = dest.recv_from(&mut buf).ok()?;
        let key = AuthKey::derive(&Secret([0x33; 16]), SID);
        wire::decode(&key, Some(&test_dir().swapped().opener()), &buf[..n])
            .ok()
            .map(|p| p.msg)
    }

    #[test]
    fn a_stale_heartbeat_stops_the_pong_and_a_fresh_one_brings_it_back() {
        let sock = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let dest = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        dest.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let path = dest.local_addr().unwrap();
        let s = shared(Scope::Loopback);
        install(&s, path);
        let mut cache = (0, None);
        let p = &s.pong;
        let counts = || {
            (
                p.sent.load(Ordering::Relaxed),
                p.stale.load(Ordering::Relaxed),
            )
        };
        assert!(answer_ping(&sock, &s, &mut cache, path, &ping()));
        assert_eq!(read_at_peer(&dest), Some(Message::Pong { send_time: 7 }));
        assert_eq!(counts(), (1, 0));
        let old = now_ms(&s).wrapping_sub(liveness::HEARTBEAT_LIMIT_MS);
        for (beat, why) in [(old, "古い心拍"), (0, "まだ書いていない心拍")] {
            p.beat.store(beat, Ordering::Release);
            assert!(!answer_ping(&sock, &s, &mut cache, path, &ping()), "{why}");
        }
        assert_eq!(counts(), (1, 2));
        p.beat.store(now_ms(&s).max(1), Ordering::Release);
        assert!(answer_ping(&sock, &s, &mut cache, path, &ping()));
        assert_eq!(counts(), (2, 2));
        assert_eq!(read_at_peer(&dest), Some(Message::Pong { send_time: 7 }));
    }

    #[test]
    fn after_the_game_thread_stops_pings_get_a_bye_and_one_bye_goes_out_unasked() {
        let sock = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let dest = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        dest.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let path = dest.local_addr().unwrap();
        let s = shared(Scope::Loopback);
        install(&s, path);
        let mut cache = (0, None);
        let mut done = false;
        // 理由が入る前は何も送らない。
        bye_once(&sock, &s, &mut cache, &mut done);
        assert!(!done);
        assert_eq!(read_at_peer(&dest), None);
        s.pong.on.store(false, Ordering::Release);
        s.pong
            .bye
            .store(bye_code(ByeReason::Cancelled), Ordering::Release);
        // ゲームのスレッドが止まった後なので、心拍が古くてもBYEは返す。
        s.pong.beat.store(0, Ordering::Release);
        assert!(answer_ping(&sock, &s, &mut cache, path, &ping()));
        assert_eq!(
            read_at_peer(&dest),
            Some(Message::Bye(ByeReason::Cancelled))
        );
        bye_once(&sock, &s, &mut cache, &mut done);
        bye_once(&sock, &s, &mut cache, &mut done);
        assert_eq!(
            read_at_peer(&dest),
            Some(Message::Bye(ByeReason::Cancelled))
        );
        assert_eq!(read_at_peer(&dest), None, "頼まれない BYE が 2 通出た");
        let p = &s.pong;
        assert_eq!(
            (
                p.byes_sent.load(Ordering::Relaxed),
                p.sent.load(Ordering::Relaxed)
            ),
            (2, 0)
        );
        for r in [
            ByeReason::Finished,
            ByeReason::Disconnected,
            ByeReason::Desync,
            ByeReason::Cancelled,
        ] {
            assert_eq!(bye_of(bye_code(r)), Some(r));
        }
        assert_eq!(bye_of(0), None);
    }

    #[test]
    fn say_bye_makes_the_receive_thread_send_a_bye_without_any_ping() {
        let dest = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        dest.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let path = dest.local_addr().unwrap();
        let (_net, th) = open_for_code(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        install(&th.shared, path);
        th.say_bye(ByeReason::Cancelled);
        th.say_bye(ByeReason::Desync);
        assert_eq!(
            read_at_peer(&dest),
            Some(Message::Bye(ByeReason::Cancelled)),
            "最初の理由で出ない"
        );
        assert!(!th.shared.pong.on.load(Ordering::Acquire));
        // 数は送った後に足すので、相手が受けた直後はまだ0のことがある。
        let t = std::time::Instant::now();
        while th.stats().byes_sent == 0 && t.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(th.stats().byes_sent, 1);
    }
}

/// ネットワークを開くときのUPnPとネットワーク種別のフラグの検査。偽のルーターは機器の記述とSOAPの2つの返答を決まった文面で返す。
#[cfg(test)]
pub(crate) mod nat_tests {
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::sync::Mutex;

    use higanr_core::nat::{NatMark, Symmetry};
    use higanr_core::upnp::{HttpResponse, UpnpError, Url};

    use super::*;

    #[derive(Clone, Copy, PartialEq)]
    pub(crate) enum Mode {
        Maps,
        Refuses,
        Silent,
    }

    /// 偽のルーター。数は`Arc`で検査の側と共有する。
    pub(crate) struct Quick {
        mode: Mode,
        /// 外側のアドレスを聞かれたとき（GetExternalIPAddress）の答え。`None`なら断る。
        outer: Option<Ipv4Addr>,
        adds: Arc<AtomicU32>,
        deletes: Arc<AtomicU32>,
        ports: Arc<Mutex<Vec<u16>>>,
        /// trueの間は探索に答えない（最長10秒）。結果が出る時刻を検査が決めるために使う。
        hold: Option<Arc<AtomicBool>>,
    }

    impl upnp::Wire for Quick {
        fn discover(&mut self, _: Ipv4Addr, _: Duration) -> Result<Vec<Url>, UpnpError> {
            if let Some(h) = &self.hold {
                let t0 = Instant::now();
                while h.load(Ordering::Relaxed) && t0.elapsed() < Duration::from_secs(10) {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            Ok(if self.mode == Mode::Silent {
                Vec::new()
            } else {
                vec![Url::parse("http://192.168.0.1:5000/d.xml").unwrap()]
            })
        }

        fn exchange(
            &mut self,
            _: &Url,
            request: &[u8],
            _: Duration,
        ) -> Result<HttpResponse, UpnpError> {
            let req = String::from_utf8_lossy(request).into_owned();
            let ok = |body: &str| {
                Ok(HttpResponse {
                    status: 200,
                    body: body.to_string(),
                })
            };
            if req.starts_with("GET ") {
                return ok(
                    "<root><service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType><controlURL>/c</controlURL></service></root>",
                );
            }
            if req.contains("#GetSpecificPortMappingEntry") {
                return Ok(HttpResponse {
                    status: 500,
                    body: "<errorCode>714</errorCode>".to_string(),
                });
            }
            if req.contains("#GetExternalIPAddress") {
                return match self.outer {
                    Some(ip) => ok(&format!(
                        "<NewExternalIPAddress>{ip}</NewExternalIPAddress>"
                    )),
                    None => Ok(HttpResponse {
                        status: 500,
                        body: "<errorCode>501</errorCode>".to_string(),
                    }),
                };
            }
            if req.contains("#AddPortMapping") {
                self.adds.fetch_add(1, Ordering::Relaxed);
                if self.mode == Mode::Refuses {
                    return Ok(HttpResponse {
                        status: 500,
                        body: "<errorCode>501</errorCode>".to_string(),
                    });
                }
                let a = req.find("<NewExternalPort>").unwrap() + "<NewExternalPort>".len();
                let b = a + req[a..].find('<').unwrap();
                self.ports.lock().unwrap().push(req[a..b].parse().unwrap());
                return ok("<u:AddPortMappingResponse/>");
            }
            if req.contains("#DeletePortMapping") {
                self.deletes.fetch_add(1, Ordering::Relaxed);
                return ok("<u:DeletePortMappingResponse/>");
            }
            panic!("知らない要求: {req}");
        }
    }

    pub(crate) struct Counts {
        pub(crate) adds: Arc<AtomicU32>,
        pub(crate) deletes: Arc<AtomicU32>,
        ports: Arc<Mutex<Vec<u16>>>,
    }

    /// 偽のルーターの外側のアドレス。ふつうの家と同じくSTUNで見えるアドレスと同じ。
    pub(crate) const PUBLIC: Ipv4Addr = Ipv4Addr::new(8, 8, 4, 4);

    /// 1か所目のSTUNで見えたアドレス。ポートはルーターが付け替えた値。
    fn stun_seen(ip: &str) -> Option<SocketAddr> {
        Some(SocketAddr::new(ip.parse().unwrap(), 50_000))
    }

    fn quick(mode: Mode) -> (Box<Quick>, Counts) {
        quick_outer(mode, Some(PUBLIC))
    }

    pub(crate) fn quick_outer(mode: Mode, outer: Option<Ipv4Addr>) -> (Box<Quick>, Counts) {
        let c = Counts {
            adds: Arc::new(AtomicU32::new(0)),
            deletes: Arc::new(AtomicU32::new(0)),
            ports: Arc::new(Mutex::new(Vec::new())),
        };
        (
            Box::new(Quick {
                mode,
                outer,
                adds: Arc::clone(&c.adds),
                deletes: Arc::clone(&c.deletes),
                ports: Arc::clone(&c.ports),
                hold: None,
            }),
            c,
        )
    }

    /// `quick_outer`と同じ。`hold`がfalseになるまで探索に答えない。
    pub(crate) fn held(
        mode: Mode,
        outer: Option<Ipv4Addr>,
        hold: &Arc<AtomicBool>,
    ) -> (Box<Quick>, Counts) {
        let (mut w, c) = quick_outer(mode, outer);
        w.hold = Some(Arc::clone(hold));
        (w, c)
    }

    fn settings(extra: &str) -> NetSettings {
        crate::net_config::from_text(&format!(
            "[netplay]\nenable = 1\nbind = auto:47001\ncode_side = offer\n{extra}"
        ))
        .unwrap()
        .unwrap()
    }

    pub(crate) fn home(port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(192, 168, 0, 7), port)
    }

    fn net() -> (GameNet, RecvThread) {
        open_for_code(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap()
    }

    #[test]
    fn a_mapping_marks_upnp_gives_its_port_and_closing_the_net_removes_it() {
        let (net, th) = net();
        let (wire, c) = quick(Mode::Maps);
        let mut note = String::new();
        assert!(upnp_begin_with(
            &net,
            wire,
            home(47_001),
            vec![47_001, 50_001],
            upnp::RENEW_EVERY,
            &mut note
        ));
        assert!(note.contains("UPnP"), "{note}");
        let s = settings("scope = internet\n");
        let nat = nat_settle(&s, &net, stun_seen("8.8.4.4"), &mut note);
        assert_eq!(nat.upnp_port, Some(47_001));
        assert_eq!(
            nat.mark,
            NatMark {
                symmetry: Symmetry::Unknown,
                upnp: true
            }
        );
        assert!(
            note.contains("47001") && note.contains("割り当てた"),
            "{note}"
        );
        assert!(
            !note.contains("192.168"),
            "ルーターのアドレスを書いた: {note}"
        );
        let mut net = net;
        assert_eq!(
            net.own_nat(),
            nat.mark,
            "ゲームのスレッドの側も同じ印を読む"
        );
        let stats = th.stop();
        assert_eq!(
            c.deletes.load(Ordering::Relaxed),
            1,
            "ネットワークを閉じても消えない"
        );
        assert_eq!(stats.diag.upnp.state, upnp::State::Mapped);
        assert_eq!(stats.diag.upnp.release, upnp::Release::Done);
        assert_eq!(*c.ports.lock().unwrap(), [47_001]);
        assert!(stats.diag.upnp.text().contains("47001"));
    }

    #[test]
    fn a_refusing_or_silent_router_leaves_upnp_unmarked_and_the_net_still_opens() {
        for mode in [Mode::Refuses, Mode::Silent] {
            let (net, th) = net();
            let (wire, c) = quick(mode);
            let mut note = String::new();
            assert!(upnp_begin_with(
                &net,
                wire,
                home(47_001),
                vec![47_001],
                upnp::RENEW_EVERY,
                &mut note
            ));
            let s = settings("scope = internet\n");
            let t = Instant::now();
            let nat = nat_settle(&s, &net, stun_seen("8.8.4.4"), &mut note);
            assert!(t.elapsed() < upnp::OPEN_BUDGET + Duration::from_secs(1));
            assert_eq!(nat.upnp_port, None);
            assert!(!nat.mark.upnp);
            let mut net = net;
            assert!(!net.own_nat().upnp);
            let want = if mode == Mode::Refuses {
                "断られた"
            } else {
                "応じない"
            };
            assert!(note.contains(want), "{want}: {note}");
            let stats = th.stop();
            assert_eq!(
                c.deletes.load(Ordering::Relaxed),
                0,
                "割り当てていないものを消した"
            );
            assert_eq!(stats.diag.upnp.release, upnp::Release::NotYet);
        }
    }

    #[test]
    fn the_mark_and_the_candidate_come_from_the_same_outer_address_check() {
        use upnp::State::{Mapped, OuterBehind, OuterUnchecked};
        // (ルーターの外側のアドレス, STUNで見えたアドレス, 使うか, 最後の状態)
        let cases = [
            (Some("8.8.4.4"), Some("8.8.4.4:50000"), true, Mapped),
            (Some("8.8.8.8"), Some("8.8.4.4:50000"), false, OuterBehind),
            // 同じでもインターネットで通じないアドレスなら使わない。さらに外側にNATがある。
            (
                Some("192.168.1.2"),
                Some("192.168.1.2:50000"),
                false,
                OuterBehind,
            ),
            (
                Some("100.64.1.2"),
                Some("100.64.1.2:50000"),
                false,
                OuterBehind,
            ),
            (None, Some("8.8.4.4:50000"), false, OuterUnchecked),
            (Some("8.8.4.4"), None, false, OuterUnchecked),
            (
                Some("8.8.4.4"),
                Some("[2001:4860::1]:50000"),
                false,
                OuterUnchecked,
            ),
        ];
        for (outer, seen, used, state) in cases {
            let (net, th) = net();
            let (wire, c) = quick_outer(Mode::Maps, outer.map(|o| o.parse().unwrap()));
            let mut note = String::new();
            assert!(upnp_begin_with(
                &net,
                wire,
                home(47_001),
                vec![50_001],
                upnp::RENEW_EVERY,
                &mut note
            ));
            let mapped: Option<SocketAddr> = seen.map(|s| s.parse().unwrap());
            let s = settings("scope = internet\n");
            let nat = nat_settle(&s, &net, mapped, &mut note);
            let why = format!("{outer:?} {seen:?}: {note}");
            assert_eq!(nat.upnp_port, used.then_some(50_001), "{why}");
            assert_eq!(nat.mark.upnp, used, "{why}");
            let mut net = net;
            assert_eq!(net.own_nat().upnp, used, "{why}");
            // 割り当てを使うときだけそのポートの候補が自分のコードに載る。
            let local = SocketAddr::from(([192, 168, 0, 7], 47_001));
            let cands = s
                .candidates_for_upnp(local, mapped, None, nat.upnp_port)
                .unwrap();
            let has = cands
                .as_slice()
                .iter()
                .any(|c| c.addr == SocketAddr::new(PUBLIC.into(), 50_001));
            assert_eq!(has, used, "印と候補が食い違う: {why}");
            if !used {
                assert!(note.contains("使えない"), "{why}");
                assert!(!note.contains("8.8."), "アドレスを書いた: {why}");
            }
            let stats = th.stop();
            assert_eq!(stats.diag.upnp.state, state, "{why}");
            // 使わない割り当てもネットワークを閉じるまでに消す。
            assert_eq!(c.deletes.load(Ordering::Relaxed), 1, "{why}");
            assert_eq!(stats.diag.upnp.release, upnp::Release::Done, "{why}");
        }
    }

    #[test]
    fn upnp_is_asked_only_for_the_internet_scope_with_a_home_ipv4_source() {
        // scope = loopback（既定）: 頼まない・何も書かない。
        let (net, th) = net();
        let mut note = String::new();
        assert!(!upnp_begin(&settings(""), &net, &mut note));
        assert_eq!(note, "");
        assert!(net.upnp_outcome(Duration::from_millis(1)).is_none());
        // scope = internet でもソケットがloopbackなら頼まない。
        assert!(!upnp_begin(
            &settings("scope = internet\n"),
            &net,
            &mut note
        ));
        assert!(note.contains("家の中"), "{note}");
        // iniの upnp = off。
        let mut note = String::new();
        assert!(!upnp_begin(
            &settings("scope = internet\nupnp = off\n"),
            &net,
            &mut note
        ));
        assert!(note.contains("upnp = off"), "{note}");
        // 頼まなければUPnPなし・ネットワーク種別は不明になる。
        let nat = nat_settle(&settings(""), &net, None, &mut String::new());
        assert_eq!(nat, OwnNat::default());
        assert_eq!(th.stop().diag.upnp.state, upnp::State::NotTried);
        assert!(asks_upnp(Scope::Internet));
        assert!(!asks_upnp(Scope::Lan) && !asks_upnp(Scope::Loopback));
    }

    #[test]
    fn a_pending_second_stun_is_waited_for_up_to_the_cap_and_then_the_type_is_unknown() {
        // 途中で結果が出たらそこで進む。
        let (net, th) = net();
        net.shared
            .diag
            .second
            .store(SecondStun::Pending.code(), Ordering::Relaxed);
        let shared = Arc::clone(&net.shared);
        let flip = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            shared.diag.second.store(
                SecondStun::Compared(stun::Mapping::PortOnly).code(),
                Ordering::Relaxed,
            );
        });
        let mut note = String::new();
        let t = Instant::now();
        let nat = nat_settle(&settings(""), &net, None, &mut note);
        assert!(t.elapsed() >= Duration::from_millis(100), "待たずに進んだ");
        assert!(t.elapsed() < SECOND_STUN_WAIT, "上限まで待った");
        assert_eq!(nat.mark.symmetry, Symmetry::Yes);
        assert!(note.contains("結果が出た"), "{note}");
        flip.join().unwrap();
        // 結果が出なければ上限で進み、待った時間を本ログに書く。
        net.shared
            .diag
            .second
            .store(SecondStun::Pending.code(), Ordering::Relaxed);
        let mut note = String::new();
        let t = Instant::now();
        let nat = nat_settle(&settings(""), &net, None, &mut note);
        assert!(t.elapsed() >= SECOND_STUN_WAIT);
        assert!(t.elapsed() < SECOND_STUN_WAIT + Duration::from_millis(900));
        assert_eq!(nat.mark.symmetry, Symmetry::Unknown);
        assert!(
            note.contains("上限") && note.contains(" ms 待った"),
            "{note}"
        );
        // 聞いていない（NotAsked）なら待たない。
        net.shared
            .diag
            .second
            .store(SecondStun::NotAsked.code(), Ordering::Relaxed);
        let t = Instant::now();
        nat_settle(&settings(""), &net, None, &mut String::new());
        assert!(t.elapsed() < Duration::from_millis(100));
        drop(th);
    }

    #[test]
    fn own_nat_reads_the_second_stun_live_for_each_comparison() {
        let (mut net, _th) = net();
        let want = [
            (SecondStun::NotAsked, Symmetry::Unknown),
            (SecondStun::NoAnswer, Symmetry::Unknown),
            (SecondStun::Compared(stun::Mapping::Same), Symmetry::No),
            (SecondStun::Compared(stun::Mapping::PortOnly), Symmetry::Yes),
            (SecondStun::Compared(stun::Mapping::AddrOnly), Symmetry::Yes),
            (SecondStun::Compared(stun::Mapping::Both), Symmetry::Yes),
        ];
        for (second, sym) in want {
            net.shared
                .diag
                .second
                .store(second.code(), Ordering::Relaxed);
            assert_eq!(net.own_nat().symmetry, sym, "{second:?}");
            assert!(!net.own_nat().upnp);
        }
    }
}
