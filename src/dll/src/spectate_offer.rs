//! 観戦者へ配信する側の受付。対戦のホストが観戦用のルーム（`RoomName::spectate_of`）で観戦者を待ち、接続できるようにする。
//! 接続した観戦者へ試合の記録を送るのは`spectate_host.rs`。
//!
//! 観戦用のルームでの流れ:
//! 1. 対戦が成立したときに受け取ったチケットを使って`host`の役で入り、観戦用のコード（種別3）を登録する
//! 2. 観戦者の返答（種別4）を検証し、返答にあるアドレスへの穴あけを受信スレッドに頼む（`Shared::request_punch`）
//! 3. 観戦者1人の手順が終わるとサーバーがルームを閉じる。次の観戦者のために入り直す。入り直す時刻は`Caster`が決める
//!
//! 接続したときに監視のスレッド（`net_code_game::GameWatcher::start_casting`）が`spawn`する。
//! 条件は、対戦のホストであること・ルームマッチかランダムマッチで会った相手であること・2人とも観戦を許可していること・観戦の用意ができていること。
//! ランダムマッチなら進行中の一覧にも載せる（`ListingInfo`）。
//!
//! 観戦コード（`OnewayCode`）はルームを使わない経路。ホストが頼むたびに新しい期限のコードを作る。ルームサーバーのない設定でも使える。
//! 観戦者は返答を出さず、ホストも穴あけをしない。
//!
//! 守る前提:
//! - 専用のスレッド（`higanr-offer`）で動かし、ゲームのスレッドでは呼ばない。確保とブロッキングI/Oはこのスレッドと`RoomConn`の受信スレッドでする
//! - 止めるのは接続の後始末（`spectate_host::Shared::stop_offer`）。ルームの接続は閉じ始めるだけで待たない
//! - ルーム名・チケット・秘密の乱数・コードは本ログにも`Debug`にも出さない。本ログの観戦の集計の行（`spectate_host::Snapshot::text`）に出すのは数だけ
#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use higanr_core::auth::Secret;
use higanr_core::candidate::Candidates;
use higanr_core::code::{self, CodeError};
use higanr_core::guard::{self, Scope};
use higanr_core::handshake::Name;
use higanr_core::room::{Event, Failure, Role, RoomName, SeatTicket, Why};
use higanr_core::spectate::HostConfig;
use higanr_core::spectate_room::{Caster, CasterAction};
use higanr_core::watch_list::{HostEvent, Posting};

use crate::net_config::{NetSettings, OwnCandidates};
use crate::net_room::{HostListConn, RoomConn, RoomOptions, SubmitRefused};
use crate::netplay::LinkSlot;
use crate::spectate_host::{self, Shared, SpectateSender};
use crate::spectate_ring::SpectateRing;

/// `Runner::step`を呼ぶ間隔。観戦者がJOINを送り直すのは250 msごとなのでこれより短くしても接続は早くならない。
const POLL: Duration = Duration::from_millis(50);

// ---------------- 数 ----------------

/// 数えるイベント。`OfferShared::stats`の添字。
#[derive(Debug, Clone, Copy)]
enum Stat {
    Entered,
    /// 役が`guest`だったので閉じた。自分の前の接続が残っていたか、より新しいチケットの配信側が`host`になっている。
    WrongRole,
    Offered,
    OfferFailed,
    /// 自分の外側のアドレスが変わり、観戦用のコードの候補を作り直した。
    Remapped,
    Replies,
    /// 返答のタグが合わない。観戦用の秘密の乱数を知らない人が作ったか、途中で書き換えられた。
    BadTag,
    WrongSession,
    /// 返答の期限が切れている。
    Expired,
    Unreadable,
    NoRoute,
    PunchRequested,
    Done,
    FailExpired,
    FailPeerLeft,
    FailFull,
    FailRate,
    FailUnresponsive,
    FailBadName,
    /// より新しいチケットの配信側に`host`の役を取られた。
    Evicted,
    /// サーバーがチケットを受け付けなかった（400 `bad_ticket`）。もう入らない。
    FailBadTicket,
    ConnectErrors,
    /// ルームと一覧の通信の失敗の記録（`TransportNote`）の数。
    Transport,
    Panicked,
    /// 進行中のランダムマッチの一覧に載った回数と載せられなかった（切れた・断られた）回数。
    Listed,
    ListFailed,
}

const STAT_COUNT: usize = Stat::ListFailed as usize + 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OfferCounts {
    pub armed: bool,
    pub running: bool,
    pub entered: u32,
    pub wrong_role: u32,
    pub offered: u32,
    pub offer_failed: u32,
    pub remapped: u32,
    pub replies: u32,
    pub bad_tag: u32,
    pub wrong_session: u32,
    pub expired: u32,
    pub unreadable: u32,
    pub no_route: u32,
    pub punch_requested: u32,
    pub done: u32,
    pub fail_expired: u32,
    pub fail_peer_left: u32,
    pub fail_full: u32,
    pub fail_rate: u32,
    pub fail_unresponsive: u32,
    pub fail_bad_name: u32,
    pub evicted: u32,
    pub fail_bad_ticket: u32,
    pub connect_errors: u32,
    pub transport: u32,
    pub panicked: u32,
    pub listed: u32,
    pub list_failed: u32,
}

impl OfferCounts {
    pub fn text(&self) -> String {
        format!(
            " / 配信側（ルームで観戦者を待つ。{}）: 入った {}（役が逆で閉じた {}）・観戦コードを預けた {}（預け不能 {}・外側のアドレスの変化で作り直し {}）・観戦者の返答コード {}（読み取り不能: タグ {}・session {}・期限切れ {}・その他 {}）・穴あけを頼んだ {}（候補が範囲外で拒否 {}）・手順を終えた {} / ルームの失敗（期限 {}・相手が抜けた {}・満員 {}・混雑 {}・応答なし {}・ルーム名 {}・入室許可の拒否 {}）・後から成立した対戦に席を譲った {}・接続できなかった {}・運びの記録 {}{} / 一覧（載った {}・載せ不能 {}）",
            if self.running {
                "作成済み"
            } else {
                "未作成"
            },
            self.entered,
            self.wrong_role,
            self.offered,
            self.offer_failed,
            self.remapped,
            self.replies,
            self.bad_tag,
            self.wrong_session,
            self.expired,
            self.unreadable,
            self.punch_requested,
            self.no_route,
            self.done,
            self.fail_expired,
            self.fail_peer_left,
            self.fail_full,
            self.fail_rate,
            self.fail_unresponsive,
            self.fail_bad_name,
            self.fail_bad_ticket,
            self.evicted,
            self.connect_errors,
            self.transport,
            if self.panicked > 0 {
                "・パニックで停止（対戦は続く）"
            } else {
                ""
            },
            self.listed,
            self.list_failed,
        )
    }
}

#[derive(Debug, Default)]
pub struct OfferShared {
    armed: AtomicBool,
    stop: AtomicBool,
    /// 配信側のスレッドが動いているかどうか。スレッドを作る前にtrueにし、終わるときにfalseにする。
    /// trueの間は受信スレッドが接続の後もSTUNを聞き直す。
    /// 今は`link`の条件（`keeps_mapping`）がそろうときにしかtrueにならない。その条件の外で配信する中継役のために別に持つ。
    casting: AtomicBool,
    /// STUNの聞き直しで最後に見えた自分の外側のアドレス（IPv4）。受信スレッドが書き、配信側のスレッドと監視のスレッドが読む。
    mapped: MappedSlot,
    /// この接続の役と観戦の許可。観戦コードだけで配信する試合でも`keeps_mapping`が判断できるように持つ。`arm`が1回だけ設定する。
    link: std::sync::OnceLock<Arc<LinkSlot>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    stats: [AtomicU32; STAT_COUNT],
}

/// `pack_v4`の値。0 = まだない。アドレスを本ログへ出さないように`Debug`には値を書かない。
#[derive(Default)]
struct MappedSlot(AtomicU64);

impl std::fmt::Debug for MappedSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MappedSlot(..)")
    }
}

/// IPv4のアドレスとポートを1ワードに詰める。受信スレッドがロックを取らずに書けるようにするため。
/// bit0〜15 = ポート、bit16〜47 = アドレス、bit48 = 値があれば1
/// IPv6は`None`。聞き直して追うのはIPv4のNATの割り当ての変化だけ。
fn pack_v4(a: SocketAddr) -> Option<u64> {
    match a {
        SocketAddr::V4(v) => {
            Some(1 << 48 | u64::from(u32::from(*v.ip())) << 16 | u64::from(v.port()))
        }
        SocketAddr::V6(_) => None,
    }
}

fn unpack_v4(w: u64) -> Option<SocketAddr> {
    if w >> 48 != 1 {
        return None;
    }
    let ip = std::net::Ipv4Addr::from((w >> 16) as u32);
    Some(SocketAddr::from((ip, (w & 0xFFFF) as u16)))
}

impl OfferShared {
    /// 配信側のスレッドが動いていて止める指示も出ていないかどうか。
    pub(crate) fn casting(&self) -> bool {
        self.casting.load(Ordering::Acquire) && !self.stopped()
    }

    /// 接続の後もSTUNを聞き直して外側のアドレスを保つかどうか。受信スレッドが周回ごとに呼ぶのでアトミック変数だけを読む。
    /// 配信側のスレッドが動いているか、2人とも観戦を許可した試合のホスト（観戦コードを渡せる）ならtrue。
    pub(crate) fn keeps_mapping(&self) -> bool {
        self.casting()
            || self
                .link
                .get()
                .is_some_and(|s| s.is_host() == Some(true) && s.may_list() == Some(true))
    }

    /// STUNの聞き直しで見えた外側のアドレスを記録する。受信スレッド用。IPv6は無視する。
    pub(crate) fn note_mapped(&self, a: SocketAddr) {
        if let Some(w) = pack_v4(a) {
            self.mapped.0.store(w, Ordering::Release);
        }
    }

    /// 最後に見えた外側のアドレス。まだなければ`None`。
    pub(crate) fn mapped(&self) -> Option<SocketAddr> {
        unpack_v4(self.mapped.0.load(Ordering::Acquire))
    }

    /// 検査だけ: 配信側のスレッドを作らずに`casting`をtrueにする。
    #[cfg(test)]
    pub(crate) fn mark_casting_for_test(&self) {
        self.casting.store(true, Ordering::Release);
    }

    fn bump(&self, s: Stat) {
        if let Some(a) = self.stats.get(s as usize) {
            a.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn get(&self, s: Stat) -> u32 {
        self.stats
            .get(s as usize)
            .map_or(0, |a| a.load(Ordering::Relaxed))
    }

    fn lock_thread(&self) -> std::sync::MutexGuard<'_, Option<JoinHandle<()>>> {
        self.thread.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn counts(&self) -> OfferCounts {
        let g = |s| self.get(s);
        OfferCounts {
            armed: self.armed.load(Ordering::Acquire),
            running: self.lock_thread().is_some(),
            entered: g(Stat::Entered),
            wrong_role: g(Stat::WrongRole),
            offered: g(Stat::Offered),
            offer_failed: g(Stat::OfferFailed),
            remapped: g(Stat::Remapped),
            replies: g(Stat::Replies),
            bad_tag: g(Stat::BadTag),
            wrong_session: g(Stat::WrongSession),
            expired: g(Stat::Expired),
            unreadable: g(Stat::Unreadable),
            no_route: g(Stat::NoRoute),
            punch_requested: g(Stat::PunchRequested),
            done: g(Stat::Done),
            fail_expired: g(Stat::FailExpired),
            fail_peer_left: g(Stat::FailPeerLeft),
            fail_full: g(Stat::FailFull),
            fail_rate: g(Stat::FailRate),
            fail_unresponsive: g(Stat::FailUnresponsive),
            fail_bad_name: g(Stat::FailBadName),
            evicted: g(Stat::Evicted),
            fail_bad_ticket: g(Stat::FailBadTicket),
            connect_errors: g(Stat::ConnectErrors),
            transport: g(Stat::Transport),
            panicked: g(Stat::Panicked),
            listed: g(Stat::Listed),
            list_failed: g(Stat::ListFailed),
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// 配信側のスレッドを止めて終わるのを待つ。作っていなければ何もしない。
    /// 待つのは最長でポーリング1回分（50 msとルームへの送信の時間）。
    pub fn stop_and_join(&self) {
        self.stop();
        let h = self.lock_thread().take();
        if let Some(h) = h {
            let _ = h.join();
        }
    }
}

// ---------------- 用意 ----------------

/// 観戦のホストの本体。ゲームのスレッドが`ring`に記録を書き、受信スレッドが`sender`で観戦者へ送る。
pub struct Parts {
    pub ring: Arc<SpectateRing>,
    pub sender: SpectateSender,
}

/// 配信側のスレッドに渡す材料。監視のスレッドが持ち、接続したら`spawn`へ渡す。秘密の乱数を含むので`Debug`を付けない。
pub struct OfferKit {
    session_id: u32,
    secret: Secret,
    /// 観戦用の使い捨ての鍵の公開鍵。観戦用のコードに載せる。対になる秘密鍵は`SpectateSender`が持つ。
    host_public: [u8; higanr_core::seal::PUBLIC_LEN],
    /// 今の候補。外側のアドレスが変わったら`sources`から作り直す。
    candidates: Candidates,
    sources: Sources,
    name: Name,
    scope: Scope,
    /// 受信スレッドのソケットで送れるアドレスファミリ。観戦者の候補のうちこのファミリのものにだけ穴あけをする。
    families: Families,
    /// ルームサーバー。`None`なら観戦用のルームへは入らない。使えるのは観戦コードだけ。
    room: Option<RoomOptions>,
    shared: Arc<Shared>,
}

/// 観戦コード（ルームを使わない観戦）の材料。ホストが「観戦コードをコピー」を選ぶたびに`write`でコード（種別3）を作る。
/// 受信スレッドの観戦のホストは1つなのでsession・秘密の乱数・鍵は配信側と同じ値を使う。秘密の乱数を含むので`Debug`を付けない。
#[derive(Clone)]
pub struct OnewayCode {
    session_id: u32,
    secret: Secret,
    host_public: [u8; higanr_core::seal::PUBLIC_LEN],
    /// LANのアドレス・STUNで見えたアドレス・UPnPで開けたポート。穴あけをしないので外から届く候補だけが役に立つ。
    candidates: Candidates,
    sources: Sources,
    /// 配信側と共有する状態。今の外側のアドレスを読む。
    shared: Arc<Shared>,
    name: Name,
}

impl OnewayCode {
    /// 観戦コードの文字列を作る。期限は`unix`（今のUNIX秒）から`code::DEFAULT_TTL_SECS`秒後。
    pub fn write(&self, unix: u64) -> Result<String, CodeError> {
        spectate_host::write_code(
            self.session_id,
            self.secret,
            self.name,
            self.current_candidates(),
            unix,
            &self.host_public,
        )
    }

    pub fn candidates_len(&self) -> usize {
        self.current_candidates().len()
    }

    /// この接続の`LinkSlot`を渡す。2人とも許可した試合のホストなら受信スレッドが接続の後もSTUNを聞き直すようになる。2回目からは無視する。
    pub(crate) fn follow_link(&self, slot: Arc<LinkSlot>) {
        let _ = self.shared.offer.link.set(slot);
    }

    /// 今の候補。外側のアドレスが変わっていれば今のアドレスで作り直す。作れなければ最初の候補を返す。
    fn current_candidates(&self) -> Candidates {
        match self.shared.offer.mapped() {
            Some(m) if Some(m) != self.sources.mapped => {
                self.sources.build(Some(m), true).unwrap_or(self.candidates)
            }
            _ => self.candidates,
        }
    }
}

/// 観戦用のコードの候補の材料。外側のアドレスが変わったときに同じ並びで作り直すために持つ。アドレスを含むので`Debug`を付けない。
#[derive(Clone, Copy)]
struct Sources {
    mode: OwnCandidates,
    local: SocketAddr,
    /// 最初の候補に載せた外側のアドレス（STUNで見えたもの）。
    mapped: Option<SocketAddr>,
    v6: Option<SocketAddr>,
    upnp_port: Option<u16>,
}

impl Sources {
    /// `mapped`: 今の外側のアドレス / `upnp`: UPnPで開けたポートの候補も足すかどうか（trueにするのは観戦コードだけ）
    fn build(&self, mapped: Option<SocketAddr>, upnp: bool) -> Result<Candidates, String> {
        NetSettings::candidates_with(
            self.mode,
            self.local,
            mapped,
            self.v6,
            self.upnp_port.filter(|_| upnp),
        )
    }
}

pub struct Armed {
    pub parts: Parts,
    pub kit: OfferKit,
    pub oneway: OnewayCode,
}

/// 観戦のホストが送れるアドレスファミリ。受信スレッドが持つソケットで決まる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Families {
    pub v4: bool,
    pub v6: bool,
}

impl Families {
    /// `local`: 主の受信ソケット / `v6`: 別に開いたIPv6の受信ソケット
    fn of(local: SocketAddr, v6: Option<SocketAddr>) -> Self {
        Families {
            v4: local.is_ipv4(),
            v6: local.is_ipv6() || v6.is_some(),
        }
    }
}

/// ゲーム内のメニューの経路で観戦のホストを用意する。秘密の乱数・session・鍵は接続ごとに作る。
/// - `local`: 受信ソケットのアドレス
/// - `mapped`: STUNで見えた外側のアドレス
/// - `v6`: 開いたIPv6の受信ソケットのアドレス
/// - `upnp_port`: UPnPで開けた外側のポート
/// - `room`: ルームサーバー。なくても観戦コードのために用意する
///
/// 観戦用のルームに登録するコードの候補は`local`・`mapped`・インターネットに通じる`v6`。観戦コードの候補にはUPnPのポートも足す。
/// 観戦者はIPv4とIPv6の両方の候補へJOINを送る。IPv6で届いたパケットも観戦のホストが受ける（`net_udp::recv_loop_v6`）。
// 自分のアドレスの材料と、検査が差し替える乱数の取得元を受け取るので引数が多い。
#[allow(clippy::too_many_arguments)]
pub fn arm_with(
    s: &NetSettings,
    local: SocketAddr,
    mapped: Option<SocketAddr>,
    v6: Option<SocketAddr>,
    upnp_port: Option<u16>,
    room: Option<RoomOptions>,
    mut draw_session: impl FnMut() -> Result<u32, String>,
    draw_secret: impl FnOnce() -> Result<Secret, String>,
) -> Result<Armed, String> {
    // 観戦用のsessionは対戦のsessionと別に作る。同じ値だと対戦の相手のパケットが観戦のホストへ回る。
    // メニューの経路では対戦のsessionが相手と会ってから決まるのでここで避けられるのはiniに書いたsessionだけ。偶然同じになる確率は2^-32。
    let session_id = spectate_host::pick_session(&mut draw_session, s.session_id)?;
    let secret = draw_secret()?;
    // 使い捨ての鍵もOSの乱数で作る。公開鍵は観戦用のコードに載せるのでルームサーバーにも渡る。
    let host = HostConfig {
        session_id,
        secret,
        key_seed: crate::net_udp::draw_key_seed()?,
    };
    let host_public = host.public();
    let sources = Sources {
        mode: s.candidates,
        local,
        mapped,
        v6,
        upnp_port,
    };
    let candidates = sources.build(mapped, false)?;
    let oneway_candidates = sources.build(mapped, true)?;
    let ring = Arc::new(SpectateRing::new());
    let shared = Arc::new(Shared::default());
    shared.offer.armed.store(true, Ordering::Release);
    let mut sender = SpectateSender::new(host, Arc::clone(&ring), s.scope, Arc::clone(&shared));
    sender.set_fake_uplink(s.spectate.as_ref().and_then(|x| x.fake_uplink));
    let name = Name::new(&s.name);
    Ok(Armed {
        parts: Parts { ring, sender },
        kit: OfferKit {
            session_id,
            secret,
            host_public,
            candidates,
            sources,
            name,
            scope: s.scope,
            families: Families::of(local, v6),
            room,
            shared: Arc::clone(&shared),
        },
        oneway: OnewayCode {
            session_id,
            secret,
            host_public,
            candidates: oneway_candidates,
            sources,
            shared,
            name,
        },
    })
}

/// OSの乱数で`arm_with`を呼ぶ。観戦を使わない設定（`[spectate] enable = 1`でない）なら何も用意しない。
/// 戻り値の文は本ログの「ネットワーク: 開いた」の行に足す。用意に失敗したらその理由、観戦を使わない設定なら空。
/// `link`はこの接続の`LinkSlot`（`OnewayCode::follow_link`）。
// 自分のアドレスの材料と`link`を受け取るので引数が多い。
#[allow(clippy::too_many_arguments)]
pub fn arm(
    s: &NetSettings,
    local: SocketAddr,
    mapped: Option<SocketAddr>,
    v6: Option<SocketAddr>,
    upnp_port: Option<u16>,
    room: Option<RoomOptions>,
    link: &Arc<LinkSlot>,
) -> (Option<Armed>, String) {
    if s.spectate.is_none() {
        return (None, String::new());
    }
    match arm_with(
        s,
        local,
        mapped,
        v6,
        upnp_port,
        room,
        spectate_host::draw_watch_session,
        crate::net_udp::draw_secret,
    ) {
        Ok(a) => {
            a.oneway.follow_link(Arc::clone(link));
            let note = format!(
                " / 観戦の配信側を用意しました（観戦用の session 0x{:08X}・候補 {} 件・観戦コードの候補 {} 件。{}）",
                a.kit.session_id,
                a.kit.candidates.len(),
                a.oneway.candidates_len(),
                if a.kit.room.is_some() {
                    "ルームで会った相手と接続したマッチのホストだけが、観戦用のルームで観戦者を待ちます。観戦コードはどの接続方法のマッチでもホストが配信します"
                } else {
                    "ルームサーバーがないので、観戦用のルームへは入りません。観戦コードはホストが配信します"
                }
            );
            (Some(a), note)
        }
        Err(e) => (None, format!("{}{e}", crate::spectate_host::NOT_USED)),
    }
}

impl OfferKit {
    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }
}

/// 進行中のランダムマッチの一覧に載せる内容。`posting.room`は割り当てのルーム名で、サーバーがここから観戦用のルーム名を計算する。
#[derive(Debug, Clone, Copy)]
pub struct ListingInfo {
    pub build: u32,
    pub posting: Posting,
}

/// 配信側のスレッドを作る。監視のスレッドで対戦のホストとして接続した後に呼ぶ。
/// - `room`: 元のルーム名。ランダムマッチでは割り当てのルーム名。観戦用のルームの名前を作るのに使い、入るときにサーバーへ送るのは作った名前だけ
/// - `ticket`: その対戦が成立したときに受け取ったチケット
/// - `listing`: あれば一覧に載せ、観戦者の数も知らせる
///
/// 作れなければ理由を返す。観戦を受け付けないだけで対戦は続く。
pub fn spawn(
    kit: OfferKit,
    room: &RoomName,
    ticket: SeatTicket,
    listing: Option<ListingInfo>,
) -> Result<(), String> {
    if kit.room.is_none() {
        return Err(
            "ルームサーバー（room_server）がありません（観戦用のルームへ入れません）".to_string(),
        );
    }
    let shared = Arc::clone(&kit.shared);
    let mut runner = Runner::new(kit, *room, ticket, listing);
    let sh = Arc::clone(&shared);
    // スレッドを作る前にtrueにする。後にするとすぐ終わったスレッドが書いたfalseをtrueで上書きすることがある。
    shared.offer.casting.store(true, Ordering::Release);
    let h = std::thread::Builder::new()
        .name("higanr-offer".into())
        .spawn(move || {
            // スレッドの入口なのでパニックを外へ出さない。捕捉したら配信側だけを止める。対戦は続く。
            let r = catch_unwind(AssertUnwindSafe(|| runner.run()));
            if r.is_err() {
                sh.offer.bump(Stat::Panicked);
            }
            sh.offer.casting.store(false, Ordering::Release);
        })
        .map_err(|e| {
            shared.offer.casting.store(false, Ordering::Release);
            format!("観戦の受付のスレッドの作成不能: {e}")
        })?;
    *shared.offer.lock_thread() = Some(h);
    Ok(())
}

// ---------------- 回す ----------------

pub(crate) struct Runner {
    kit: OfferKit,
    /// 観戦用のルームの名前（元のルーム名のハッシュ）。ログにも`Debug`にも出さない。
    room: RoomName,
    /// `host`の役で入るためのチケット。ログに出さない。`Debug`も中身を書かない。
    ticket: SeatTicket,
    caster: Caster,
    conn: Option<RoomConn>,
    listing: Option<Listing>,
    t0: Instant,
    /// 最後に見た外側のアドレス。同じアドレスで何度も候補を作り直さないために持つ。作り直しに失敗したアドレスもここに入る。
    seen_mapped: Option<SocketAddr>,
    /// 役を取られたこととチケットを断られたことを本ログに書いたかどうか。それぞれ1回だけ書く。
    told_evicted: bool,
    told_bad_ticket: bool,
}

/// 一覧に載せる接続。ランダムマッチのホストだけが持つ。切れたら間隔を空けて載せ直す。
struct Listing {
    info: ListingInfo,
    relist: Relist,
    /// 載せるのをやめたかどうか。件数の上限で断られたときとルームがチケットを断ったとき。載せ直しても通らない。
    gave_up: bool,
}

/// 一覧に載せる接続と載せ直す時刻の管理。`lobby_post`でも使う。載せるのを諦める条件は使う側が決める。
#[derive(Default)]
pub(crate) struct Relist {
    pub(crate) conn: Option<HostListConn>,
    /// 次に接続してよい時刻（スレッドを始めてからのms）。接続している間は使わない。
    pub(crate) retry_at_ms: u64,
    /// 続けて載せられなかった回数。多いほど載せ直しの間隔を長くする。
    fails: u32,
    /// 最後に送った観戦者の数。変わったときだけ送るために持つ。
    sent: u8,
}

impl Relist {
    /// 接続がなく載せ直す時刻が来ていれば`start`で接続する。
    /// 戻り値: 接続を始めるのに失敗しなかったかどうか。接続中と時刻を待つ間もtrue。
    pub(crate) fn connect(
        &mut self,
        now_ms: u64,
        watchers: u8,
        start: impl FnOnce() -> Option<HostListConn>,
    ) -> bool {
        if self.conn.is_some() || now_ms < self.retry_at_ms {
            return true;
        }
        let Some(c) = start() else {
            self.back_off(now_ms);
            return false;
        };
        self.sent = watchers;
        self.conn = Some(c);
        true
    }

    /// 今の接続を返す。観戦者の数が変わっていれば先に送る。
    pub(crate) fn live(&mut self, watchers: u8) -> Option<&mut HostListConn> {
        let conn = self.conn.as_mut()?;
        if watchers != self.sent {
            self.sent = watchers;
            conn.set_watchers(watchers);
        }
        Some(conn)
    }

    pub(crate) fn listed(&mut self) {
        self.fails = 0;
    }

    /// 載せられなかったので次に接続する時刻を決める。429（回数の制限）ならサーバーが指定した秒数だけ待つ。
    pub(crate) fn failed(&mut self, now_ms: u64, f: Failure) {
        self.back_off(now_ms);
        if let Failure::RateLimited { retry_after_secs } = f {
            self.retry_at_ms = now_ms + u64::from(retry_after_secs) * 1000;
        }
    }

    fn back_off(&mut self, now_ms: u64) {
        self.fails = self.fails.saturating_add(1);
        self.retry_at_ms = now_ms + relist_delay(self.fails);
    }

    pub(crate) fn drop_finished(&mut self) {
        if self.conn.as_ref().is_some_and(HostListConn::is_finished) {
            self.conn = None;
        }
    }

    pub(crate) fn close(&mut self) {
        if let Some(mut c) = self.conn.take() {
            c.cancel();
        }
    }
}

// 本ログの文。どちらも配信側のスレッドごとに1回だけ書く。
const EVICTED_LINE: &str = "観戦の受付: 同じルーム名で後から成立した対戦に観戦用のルームを譲りました（入り直しは 5 分ごと）。";
const BAD_TICKET_LINE: &str =
    "観戦の受付: 停止（ルームサーバーが観戦用のルームの入室許可を拒否）。対戦は続きます。";

// 一覧に載せ直すまでの間隔の最初と上限。サーバーの接続の回数の制限（1つのIPアドレスから1分に30回）に届かない長さ。
const RELIST_FIRST_MS: u64 = 30_000;
const RELIST_MAX_MS: u64 = 5 * 60_000;

impl Runner {
    /// `origin`: 元のルーム名。ランダムマッチでは割り当てのルーム名。
    pub(crate) fn new(
        kit: OfferKit,
        origin: RoomName,
        ticket: SeatTicket,
        listing: Option<ListingInfo>,
    ) -> Runner {
        Runner {
            seen_mapped: kit.sources.mapped,
            kit,
            room: origin.spectate_of(),
            ticket,
            told_evicted: false,
            told_bad_ticket: false,
            caster: Caster::new(0),
            conn: None,
            listing: listing.map(|info| Listing {
                info,
                relist: Relist::default(),
                gave_up: false,
            }),
            t0: Instant::now(),
        }
    }

    /// スレッドの本体。止められるまで`POLL`ごとに`step`を呼び、最後に接続を閉じる。
    fn run(&mut self) {
        while !self.kit.shared.offer.stopped() {
            let now = u64::try_from(self.t0.elapsed().as_millis()).unwrap_or(u64::MAX);
            self.step(now, crate::net_udp::now_unix());
            std::thread::sleep(POLL);
        }
        self.close();
    }

    pub(crate) fn close(&mut self) {
        self.caster.stop();
        if let Some(mut c) = self.conn.take() {
            c.cancel();
        }
        if let Some(l) = self.listing.as_mut() {
            l.relist.close();
        }
    }

    fn stats(&self) -> &OfferShared {
        &self.kit.shared.offer
    }

    pub(crate) fn step(&mut self, now_ms: u64, unix: u64) {
        self.step_listing(now_ms);
        match self.caster.poll(now_ms) {
            Some(CasterAction::Connect) => self.connect(now_ms),
            // 観戦者がコードを受け取った後に外側のアドレスが変わり、返答の期限を過ぎてもルームに残っている。入り直して新しいコードを登録する。
            Some(CasterAction::Close) => self.drop_conn(),
            _ => {}
        }
        self.drain(now_ms, unix);
        // `drain`の後に呼ぶ。届いている`Matched`を先に読まないとコードを受け取った観戦者がいるのにルームを閉じてしまう。
        self.follow_mapping(now_ms);
        // 観戦用のコードの送信が失敗するとその失敗のイベントは次の`poll`で返る。
        // 接続を捨てる前に読まないと`Caster`がルームにいる状態のままになり、二度と入り直さない。
        if self.conn.as_ref().is_some_and(RoomConn::is_finished) {
            self.drain(now_ms, unix);
            self.conn = None;
        }
    }

    fn drain(&mut self, now_ms: u64, unix: u64) {
        let (evs, notes) = {
            let Some(conn) = self.conn.as_mut() else {
                return;
            };
            (conn.poll(), conn.take_notes().len())
        };
        for _ in 0..notes {
            self.stats().bump(Stat::Transport);
        }
        for e in evs {
            if self.conn.is_none() {
                // 手放した接続の残りのイベントは捨てる（`spectate_room`の前提）。
                break;
            }
            self.on_event(e, now_ms, unix);
        }
    }

    /// 一覧に載せる接続のポーリング1回分。切れていれば時刻を見て載せ直し、観戦者の数が変わっていれば送る。
    fn step_listing(&mut self, now_ms: u64) {
        let Some(l) = self.listing.as_mut() else {
            return;
        };
        if l.gave_up {
            return;
        }
        let spectators = self.kit.shared.get().spectators;
        let watchers = u8::try_from(spectators)
            .unwrap_or(u8::MAX)
            .min(l.info.posting.cap);
        let connected = l.relist.connect(now_ms, watchers, || {
            self.kit.room.as_ref().and_then(|r| {
                HostListConn::start_post(r, l.info.build, l.info.posting, watchers).ok()
            })
        });
        if !connected {
            self.kit.shared.offer.bump(Stat::ConnectErrors);
        }
        let Some(conn) = l.relist.live(watchers) else {
            return;
        };
        let evs = conn.poll();
        let notes = conn.take_notes().len();
        for _ in 0..notes {
            self.kit.shared.offer.bump(Stat::Transport);
        }
        for e in evs {
            match e {
                HostEvent::Listed => {
                    self.kit.shared.offer.bump(Stat::Listed);
                    l.relist.listed();
                }
                HostEvent::Failed(f) => {
                    self.kit.shared.offer.bump(Stat::ListFailed);
                    l.relist.failed(now_ms, f);
                    // 件数の上限（全体と1つのIPアドレスごと）で断られたら載せ直さない。載せ直しても変わらない。
                    if matches!(f, Failure::RoomFull | Failure::ListFull) {
                        l.gave_up = true;
                    }
                    l.relist.conn = None;
                    break;
                }
            }
        }
        l.relist.drop_finished();
    }

    fn connect(&mut self, now_ms: u64) {
        let started = self
            .kit
            .room
            .as_ref()
            .and_then(|r| RoomConn::start_as_host(r, &self.room, &self.ticket).ok());
        match started {
            Some(c) => self.conn = Some(c),
            None => {
                // 受信スレッドを作れなかった。`Caster`にはこの失敗を知らせる関数がないので「応答なし」として渡す。30秒から倍々に待って入り直す。
                self.stats().bump(Stat::ConnectErrors);
                self.caster
                    .on_failed(now_ms, Failure::Unresponsive(Why::NoAnswer));
            }
        }
    }

    fn drop_conn(&mut self) {
        self.conn = None;
    }

    /// 自分の外側のアドレスが変わっていたら観戦用のコードの候補を作り直す。
    /// 登録したコードをまだ誰も受け取っていなければルームを閉じて入り直す。サーバーは1回の入室で登録を1回しか受けないため。
    fn follow_mapping(&mut self, now_ms: u64) {
        let now = self.kit.shared.offer.mapped();
        if now.is_none() || now == self.seen_mapped {
            return;
        }
        self.seen_mapped = now;
        // 作れなければ前の候補を使い続ける。`Candidate::guess`が断るようなアドレスは来ないはず。
        let Ok(c) = self.kit.sources.build(now, false) else {
            return;
        };
        self.kit.candidates = c;
        self.stats().bump(Stat::Remapped);
        if let Some(CasterAction::Close) = self.caster.on_remapped(now_ms) {
            self.drop_conn();
        }
    }

    fn on_event(&mut self, e: Event, now_ms: u64, unix: u64) {
        match e {
            Event::Joined { role, .. } => {
                if role == Role::Offer {
                    self.stats().bump(Stat::Entered);
                }
                match self.caster.on_joined(now_ms, role) {
                    Some(CasterAction::MakeOffer) => self.make_offer(now_ms, unix),
                    Some(CasterAction::Close) => {
                        self.stats().bump(Stat::WrongRole);
                        self.drop_conn();
                    }
                    _ => {}
                }
            }
            Event::Matched { .. } => self.caster.on_matched(now_ms),
            Event::PeerCode(text) => {
                if let Some(CasterAction::Punch(text)) = self.caster.on_peer_code(text) {
                    self.punch(&text, unix);
                }
            }
            // `Held`は対戦のルームでしか来ない（観戦用のルームは成立するとサーバーが閉じる）。来たら`Done`と同じに扱う。
            Event::Done | Event::Held => {
                self.stats().bump(Stat::Done);
                self.caster.on_done(now_ms);
                self.drop_conn();
            }
            Event::Failed(f) => {
                self.stats().bump(match f {
                    Failure::Expired => Stat::FailExpired,
                    Failure::PeerLeft => Stat::FailPeerLeft,
                    Failure::RoomFull | Failure::ListFull | Failure::RoomInUse => Stat::FailFull,
                    Failure::RateLimited { .. } => Stat::FailRate,
                    // 4403は観戦者にしか来ないはず。来たら「応答なし」に数える。`Caster`も同じ扱いにする。
                    Failure::Unresponsive(_) | Failure::Refused => Stat::FailUnresponsive,
                    Failure::BadRoomName => Stat::FailBadName,
                    Failure::BadTicket => Stat::FailBadTicket,
                });
                let was_evicted = self.caster.evicted();
                self.caster.on_failed(now_ms, f);
                self.drop_conn();
                if self.caster.evicted() && !was_evicted {
                    self.stats().bump(Stat::Evicted);
                    if !self.told_evicted {
                        self.told_evicted = true;
                        crate::main_log::push(EVICTED_LINE);
                    }
                }
                if f == Failure::BadTicket {
                    self.give_up_listing();
                    if !self.told_bad_ticket {
                        self.told_bad_ticket = true;
                        crate::main_log::push(BAD_TICKET_LINE);
                    }
                }
            }
        }
    }

    /// 一覧に載せるのをやめる。ルームがチケットを断ったなら同じチケットを付ける一覧への投稿も通らない。
    fn give_up_listing(&mut self) {
        if let Some(l) = self.listing.as_mut() {
            l.gave_up = true;
            l.relist.close();
        }
    }

    /// 観戦用のコードを作って登録する。候補は今のもの、期限は今から数える。sessionと秘密の乱数はいつも同じ。
    fn make_offer(&mut self, now_ms: u64, unix: u64) {
        let text = match spectate_host::write_code(
            self.kit.session_id,
            self.kit.secret,
            self.kit.name,
            self.kit.candidates,
            unix,
            &self.kit.host_public,
        ) {
            Ok(t) => t,
            Err(_) => return self.offer_failed(now_ms),
        };
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        match conn.submit_code(&text) {
            Ok(()) => self.stats().bump(Stat::Offered),
            // 失敗のイベントは`step`の最後の`drain`で届く。次に入り直す時刻はそこで決まる。
            Err(SubmitRefused::NotSent) => self.stats().bump(Stat::OfferFailed),
            Err(SubmitRefused::Core(_)) => self.offer_failed(now_ms),
        }
    }

    /// 観戦用のコードを作れなかったか、登録を受け付けられなかった。接続を閉じ、「応答なし」と同じ間隔（30秒から倍々、上限5分）で入り直す。
    fn offer_failed(&mut self, now_ms: u64) {
        self.stats().bump(Stat::OfferFailed);
        self.caster
            .on_failed(now_ms, Failure::Unresponsive(Why::NoAnswer));
        self.drop_conn();
    }

    /// 観戦者の返答（種別4）を秘密の乱数とsessionで検証し、返答にあるアドレスへの穴あけを受信スレッドに頼む。送れるアドレスがなければ頼まない。
    fn punch(&mut self, text: &str, unix: u64) {
        let st = self.stats();
        st.bump(Stat::Replies);
        match code::read_spectate_reply(text, &self.kit.secret, self.kit.session_id, unix) {
            Ok(reply) => {
                let c = punch_candidates(&reply.candidates, self.kit.scope, self.kit.families);
                if c.is_empty() {
                    st.bump(Stat::NoRoute);
                } else {
                    self.kit.shared.request_punch(c);
                    st.bump(Stat::PunchRequested);
                }
            }
            Err(CodeError::BadTag) => st.bump(Stat::BadTag),
            Err(CodeError::WrongSession { .. }) => st.bump(Stat::WrongSession),
            Err(CodeError::Expired { .. }) => st.bump(Stat::Expired),
            Err(_) => st.bump(Stat::Unreadable),
        }
    }
}

/// 一覧に載せ直すまでの間隔（ms）。`fails`は続けて失敗した回数。30秒から倍々に延ばし上限は5分。
pub(crate) fn relist_delay(fails: u32) -> u64 {
    RELIST_FIRST_MS
        .saturating_mul(1u64 << fails.saturating_sub(1).min(4))
        .min(RELIST_MAX_MS)
}

/// 観戦者の候補から穴あけを送れるものだけを残す。ネットワークの範囲`scope`の中で持っているソケットのアドレスファミリのもの。
/// 範囲は送る直前にも見る。ここでも除くのは頼んだ数と本ログを実際に送る分に合わせるため。
pub fn punch_candidates(reply: &Candidates, scope: Scope, families: Families) -> Candidates {
    let mut out = Candidates::EMPTY;
    for c in reply.as_slice() {
        let family_ok = if c.addr.is_ipv4() {
            families.v4
        } else {
            families.v6
        };
        if guard::allows(scope, c.addr) && family_ok {
            // 元の列に重複はないので断られるとすれば満杯のとき。残りの候補へ送れれば足りる。
            let _ = out.push(*c);
        }
    }
    out
}

#[cfg(test)]
mod tests;
