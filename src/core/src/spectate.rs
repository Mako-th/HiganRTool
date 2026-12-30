//! 観戦者へ試合の記録を配信する側（対戦のホスト）。
//! 観戦者の側は`watcher`、観戦者がほかの観戦者へ中継する仕組みは`tree`、中継役を選ぶための上りの測定は`uplink`にある。
//!
//! ホストは使うと決まった選択や入力を記録（`wire::Record`）にし、1本の通し番号（u32）を付けてリングバッファに積む。
//! 記録の並び: `Seg(0)` → 名前（`Name` × 2）→ 選択の記録 → マッチの入力（`Frame`）→ `Seg(1)` → … → `End`
//! `Seg(k)`は「この後の記録はマッチkのもの」という区切り。
//!
//! 観戦者1人とのやりとり:
//! 1. 観戦者がJOINを送る。ホストは鍵を作って枠（`Watching`）を割り当てる。受け入れられる中継役がいれば枠は作らずその下へ回す
//! 2. ホストは記録の最初の1通にクッキーを載せて送る。観戦者が最初のACKでクッキーを返すまで、ほかには生存確認しか送らない。JOINの送信元は偽れるため
//! 3. 観戦者はACKで、連続で受け取った所の次の番号（`next`）と、その後ろで受け取った記録（`sack`）を返す
//! 4. ホストは`ack`から`SEND_WINDOW`個までの新しい記録をすぐ送り、届いていない記録だけを再送する。送るものがなければ`HEARTBEAT_MS`ごとに空のSTREAMを送る（生存確認）
//! 5. BYEを送った観戦者、`SILENT_MS`の間ACKを返さない観戦者、`UNACKED_MS`経っても1回もACKを返さない枠を外す
//!
//! - 途中から入った観戦者: 最後に選択の記録があったマッチの始まりから送る（`join_start`）。再戦のマッチには選択がなく、そこから始めると観戦者のゲームは次の選択まで何も映せないため
//! - リングバッファが埋まったとき: 今のマッチの始まりより前を捨てる。捨てた記録を待っていた観戦者は今のマッチの始まりへ飛ばす（`SpectateStream::reset`）。1つのマッチだけで埋まったら観戦者を全員外し、次の`Seg`まで記録を受けない
//! - 送信量: 追いついていない観戦者への送信は通数（`CATCHUP_PACKETS_PER_POLL`）と量（`spectate_rate`）の上限で止めて残りを次の`poll`で送る。対戦の往復が延びたら全体の上限を下げる
//!
//! 守る前提:
//! - 1つのスレッドから呼ぶ。`push`・`on_datagram`・`poll`と`Watcher`の各関数は確保せず、パニックしうる添字も使わない。確保するのは`new`だけ
//! - 時刻`now`の単位はms。u32で一周するので差は`wrapping_sub`で取る
//! - JOINの後のSTREAM・ACK・BYEは全部暗号化する（認証タグも付ける）。鍵は観戦者ごとに違い、作り方は対戦と同じ（`seal::Ephemeral::dir_keys`。「ホスト → 観戦者」が前）
//! - 暗号化するときの通し番号はホストに1本だけ持つ（`Sender::SpectateHost`）

use std::net::SocketAddr;

use crate::auth::{AuthKey, Secret};
use crate::bits512::{self, Bits512};
use crate::candidate::Candidates;
use crate::handshake::{Established, Name};
use crate::link::Outlet;
use crate::rtt_probe::{DelaySnapshot, elapsed};
use crate::seal::{DirKeys, Ephemeral, KeySeed, PUBLIC_LEN, Sender, Seq};
use crate::selection::Agreed;
use crate::spectate_rate::{self, Throttle, ThrottleCounts};
use crate::wire::{
    self, ByeReason, Datagram, DecodeError, JoinTree, MAX_DATAGRAM, MAX_STREAM_RECORDS, Message,
    NAME_MAX, PeekedType, Record, RelayState, SACK_BITS, Seat, Select, SpectateJoin,
    SpectateStream,
};

mod punch;
/// 観戦者がほかの観戦者へ中継する仕組み（中継の木）。中継役への紹介と受け入れ、中継役から子への配信、観戦者が親を替える処理。
mod tree;
/// 試合中に観戦者からホストへの上りの太さを測る（MEASURE・PAIR）。
mod uplink;
mod watcher;

pub use punch::{PUNCH_INTERVAL_MS, PUNCH_PACKET, PUNCH_ROUNDS, PunchPlan};
pub use tree::{
    ADMIT_QUEUE, ADMIT_TTL_MS, INTRO_WINDOW_MS, MAX_INTROS, PREPAID_MS, RELAY_CHILDREN,
    RELAY_HEARTBEAT_MS, RELAY_QUIET_MS, RELAYS, RESERVE_MS, RelayKey, TreeCounts, leave_tree,
    tend_relay,
};
pub use uplink::{
    MEASURE_CLOSE_MS, MEASURE_MIN_PAIRS, MEASURE_PAIRS, MEASURE_RESEND_MS, MEASURE_RETRY_MS,
    MEASURE_ROUNDS, MEASURE_SENDS, PAIR_CAP, PAIR_GAP_MS, PAIR_LEN,
};
pub use watcher::{AsmCounts, Assembler, Received, Watcher, WatcherConfig, WatcherCounts};

/// 観戦者の数の上限。中継役の下にいる観戦者も数える。
/// ホストの上りは観戦者1人あたり約4.6 KB/s（IPv4のヘッダ込み）。10人へ送っても対戦相手のパケットを受ける遅れに差は出なかった。
pub const MAX_SPECTATORS: usize = 10;
/// 観戦者の枠の数。1人がIPv4とIPv6の両方からJOINすると、ACKを返す経路が決まるまで2枠を使う。そのため人数の上限の2倍にする。
/// 人数の上限は枠の数でなく`SpectateHost::spectator_count`で見る。
const SLOT_CAP: usize = 2 * MAX_SPECTATORS;
/// 同じ観戦者（nonceと公開鍵が同じ）が使える枠の上限。IPv4とIPv6の2経路ぶん。送信元を変えながらJOINされても枠が埋まらないようにする。
const SLOTS_PER_IDENTITY: usize = 2;
/// リングバッファに入る記録の数（2^18）。1マッチが60分続いても入力の216,000個と選択画面の記録が入る。
/// 1記録は最大36 B（名前の記録）なので全体は約9.4 MB。
pub const RING_CAP: usize = 262_144;
/// 途中から入った観戦者へ、今のマッチの始まりより何記録前の選択まで遡って送ってよいか。60 fpsで20分ぶん。
/// 遡った分に追いつくには既定の早送り（8倍）で3分近くかかり、再戦ごとの読み込みも加わる（外挿）。
/// これを超えるなら遡らない。観戦者は次の選択まで待つ。
pub const REWIND_MAX: u32 = 72_000;
/// `ack`から先へ送ってよい記録の数（ウィンドウ）。
/// ウィンドウ ÷ 往復が送る速さの上限になる。往復300 msの回線でも早送りの最大の速さ（1秒に約1,000記録）に足りる数にした。
/// 記録ごとの送信時刻の表と、ACKの`sack`のビット数もこれで決まる。
pub const SEND_WINDOW: u32 = 512;
// ウィンドウの先頭は`ack`の番号で、`sack`はその次の番号から表す。そのため`sack`は1つ少ない。
const _: () = assert!(SEND_WINDOW - 1 == SACK_BITS);
const _: () = assert!(SEND_WINDOW == bits512::BITS);
/// `ack`が最後に積んだ記録からこの数を超えて遅れている観戦者を「追いついていない」とみなす。
/// 追いついていない観戦者への送信には上限を付け、追いついた観戦者より後に送る。
/// 追いついた観戦者の遅れは1往復で数記録なので途中から入った観戦者と見分けられる。
pub const BEHIND_RECORDS: u32 = 64;
// 往復が延びて送信を止めると追いついていた観戦者も再開までにこの数より遅れる。そのため溜まった分は上限の下で送られ、一度に出ない。
const _: () = assert!(
    spectate_rate::RESUME_HOLD_MS * spectate_rate::RECORDS_PER_SEC / 1_000 > BEHIND_RECORDS
);
/// 追いついた観戦者からACKが返る間隔の見積もり（ms）。60 Hzの16.7 msを切り上げた値。
/// 観戦者はSTREAMを受けるたびと、記録を使って`ack`が進んだときにACKを返す。追いついた観戦者へのSTREAMは1フレームに1通ほど。
pub const ACK_TICK_MS: u32 = 17;
/// 再送の間隔の下限（ms）。ACKの間隔2回ぶん。ACKが1フレーム遅れただけでは再送しない。
pub const RESEND_MIN_MS: u32 = 2 * ACK_TICK_MS;
/// 往復の見積もりがまだない間の再送の間隔（ms）。ACKの間隔とインターネットの往復（〜80 ms）を足した長さを見込む。
pub const RESEND_INIT_MS: u32 = 100;
/// 再送の間隔の上限（ms）。往復が1秒近い回線でも、まだ届く途中の記録を再送しない長さ。2回目からの再送には観戦者ごとの上限（`Watching::resend_cap`）を使う。
/// 往復のサンプルもこの値で切る。観戦者の読み込みなどでACKが1回長く止まっただけで見積もりが跳ね上がらないようにする。
pub const RESEND_MAX_MS: u32 = 1_000;
/// `Watching::resend_cap`の下限（ms）。往復が短い回線ではこれが2回目からの再送の間隔の上限になる。
/// 再送がまた失われても間隔が倍々に延びて長く待つことがない。
pub const RESEND_CAP_MIN_MS: u32 = 250;
/// 先頭の1通ぶん（`MAX_STREAM_RECORDS`個）の記録を指すビット。並びは`Watching::resend_due`の`due`と同じ。
const FIRST_PACKET: Bits512 = Bits512::low(MAX_STREAM_RECORDS as u32);
/// `Watching::rto_scale`の上限。再送の間隔の下限に掛けると`RESEND_MAX_MS`に届く値。
/// 見積もりが実際の往復より短いとACKより先に再送が出て往復のサンプルが取れない。間隔が往復を超えるまで倍率を上げられるようにする。
const RTO_SCALE_MAX: u32 = 32;
const _: () = assert!(RESEND_MIN_MS * RTO_SCALE_MAX >= RESEND_MAX_MS);
/// 追いついていない観戦者へ1回の`poll`で送る通数の上限。全員の合計で、1人が全部使ってもよい。追いついた観戦者への送信は止めない。
/// `poll`は受信スレッドが対戦相手のパケットを受けた後に呼ぶので1回の処理の重さと一度に出す量を抑える。
/// 8通なら受信スレッドの1周は短いままで、パケットロスのある往復の長い回線でも既定の早送り（8倍）が途切れない。
pub const CATCHUP_PACKETS_PER_POLL: u32 = 8;
/// 送るものがないときに生存確認（空のSTREAM）を送る間隔（ms）。
pub const HEARTBEAT_MS: u32 = 1_000;
/// ACKを返さなくなった観戦者を外すまでの時間（ms）。生存確認10回ぶん。
pub const SILENT_MS: u32 = 10_000;
/// 1回もACKを返さない枠を外すまでの時間（ms）。JOINが届き続けていても外す。
/// 送信元を偽ったJOINで作られた枠へ送り続けないため。
pub const UNACKED_MS: u32 = 3_000;
/// 観戦者がまだ使っていない連続した記録をためておける数（`Assembler`）。これを超えると`ack`を止めるのでホストの送信も止まる。
pub const ASM_CAP: usize = 1_024;
pub const JOIN_RESEND_MS: u32 = 250;
/// 満員の断り（BYE）を送る間隔の下限（ms）。ホスト全体で数える。
/// 断るたびにX25519の計算が要るので受信スレッドでの計算を1秒に1回に抑える。
pub const REFUSE_GAP_MS: u32 = 1_000;
/// 同じ枠の鍵を作り直す間隔の下限（ms）。
/// nonceか公開鍵だけを変えたJOINを続けて送られても受信スレッドでのX25519の計算が増えないようにする。
pub const REKEY_GAP_MS: u32 = 1_000;
/// ホスト全体の鍵の計算（X25519）の上限。`AGREE_WINDOW_MS`の間に`AGREE_BURST`回まで。送信元を変えながらJOINされても計算の量は増えない。
/// 断られた観戦者も`JOIN_RESEND_MS`ごとにJOINを送り直すので後で入れる。
pub const AGREE_BURST: usize = 8;
pub const AGREE_WINDOW_MS: u32 = 1_000;
/// 何も届かなくなってから観戦者がJOINを送り直すまでの時間（ms）。ホストに外されていても観戦に戻れる。
pub const REJOIN_MS: u32 = 3_000;

/// 直近の`REJOIN_MS`の間にACKを受けたかどうか。JOINは誰でも送り直せるのでJOINの受信も含む`last_heard`は使わない。
fn acked_recently(w: &Watching, now: u32) -> bool {
    w.acked && elapsed(now, w.last_ack_at) < REJOIN_MS
}

/// クッキーの鍵を生成するときのラベル。
const COOKIE_LABEL: &[u8] = b"HGRT spectate cookie";

/// クッキーを作る鍵。使い捨ての鍵の種から作る。
/// 種は配信する側の外に出ないので観戦用のコードを持っている人にもクッキーは作れない。
fn cookie_key(seed: &KeySeed) -> [u8; 32] {
    crate::auth::hmac_sha256(&seed.0, &[COOKIE_LABEL])
}

/// JOINを送る。まだ鍵を交換していないので暗号化せず、HMACのタグだけを付ける。
fn emit_signed<O: Outlet>(
    key: &AuthKey,
    session_id: u32,
    to: SocketAddr,
    msg: &Message,
    out: &mut O,
) {
    let mut buf = [0u8; MAX_DATAGRAM];
    let n = wire::encode(key, session_id, msg, &mut buf);
    out.send(to, buf.get(..n).unwrap_or(&[]));
}

/// パケットを暗号化して送る。戻り値は送った長さ（B）。通し番号を使い切っていたら送らずに0を返す。
fn emit_sealed<O: Outlet>(
    keys: &DirKeys,
    sender: Sender,
    seq: &Seq,
    session_id: u32,
    to: SocketAddr,
    msg: &Message,
    out: &mut O,
) -> usize {
    let mut buf = [0u8; MAX_DATAGRAM];
    match wire::seal(&keys.sealer(sender), seq, session_id, msg, &mut buf) {
        Some(n) => {
            out.send(to, buf.get(..n).unwrap_or(&[]));
            n
        }
        None => 0,
    }
}

// ============================ ホスト ============================

/// マッチの始まりに積む3つの記録。`Seg(seg)`と1P・2Pの名前。
/// 名前は観戦者が手元のリプレイのフォルダ名（`<1P> vs <2P>`）と印に使う。途中から入った観戦者にも届くように毎マッチ積む。
pub fn seg_head(seg: u16, est: &Established) -> [Record; 3] {
    let (p1, p2) = match est.seat {
        Seat::P1 => (est.own_name, est.peer_name),
        Seat::P2 => (est.peer_name, est.own_name),
    };
    [
        Record::Seg { seg },
        Record::name(Seat::P1, p1.as_bytes()),
        Record::name(Seat::P2, p2.as_bytes()),
    ]
}

/// 2人のSELECTが揃ったときに積む2つの記録（1P・2P）。
/// サイドごとに違う値は各サイドのSELECTから取る。マップ・難易度・CPUレベル・背景・シードは2人で共通なので両方にホストの値（`agreed`）を入れる。
pub fn select_records(own_seat: Seat, own: Select, agreed: &Agreed) -> [Record; 2] {
    let common = |s: Select| Select {
        map: agreed.map,
        difficulty: agreed.difficulty,
        cpu_1p: agreed.cpu_1p,
        cpu_2p: agreed.cpu_2p,
        background: agreed.background,
        rng_seed: agreed.rng_seed,
        ..s
    };
    let (p1, p2) = match own_seat {
        Seat::P1 => (own, agreed.peer),
        Seat::P2 => (agreed.peer, own),
    };
    [
        Record::Select {
            seat: Seat::P1,
            sel: common(p1),
        },
        Record::Select {
            seat: Seat::P2,
            sel: common(p2),
        },
    ]
}

/// `SpectateHost::new`に渡す値。観戦用の接続コード（`code::Side::Spectate`）もこの値から作る。
/// `session_id`と`secret`は対戦とは別に生成すること。同じ値だと観戦者が対戦の鍵を作れてしまう。
#[derive(Debug, Clone, Copy)]
pub struct HostConfig {
    pub session_id: u32,
    pub secret: Secret,
    /// 観戦用の使い捨ての鍵の種。観戦を開くたびに呼び手がOSの乱数で作る。
    pub key_seed: KeySeed,
}

impl HostConfig {
    /// 観戦用の接続コードに載せる公開鍵。X25519を1回計算する。
    pub fn public(&self) -> [u8; PUBLIC_LEN] {
        Ephemeral::from_seed(&self.key_seed).public()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushError {
    /// リングバッファが1つのマッチで埋まり、捨てられる古いマッチがない。
    /// この記録を捨てて観戦者を全員外す。次の`Seg`まで記録を受けない。
    Full,
    /// `Full`の後で次の`Seg`を待っている。
    Broken,
    /// 通し番号がu32を使い切った（60 fpsで2年余り）。
    Exhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    NotHgrt,
    WrongSession,
    BadTag,
    Undecodable,
    /// ヘッダのバージョンが`wire::PROTO_VER`でない（中は相手のバージョン）。観戦用のコードを読むときに先に断るので普段は来ない。
    OtherVersion(u8),
    /// JOINのビルドの識別がホストと違う（持つ値は観戦者のビルドの識別）。
    OtherBuild(u32),
    /// JOINの公開鍵が弱い点なので鍵を作れない。
    WeakKey,
    /// ホストが受けるtype（JOIN・ACK・BYE）でない。
    Unexpected,
    /// JOINしていない送信元からのパケットか、nonceが枠と違うACK。
    UnknownSpectator,
    /// 最初のACKがクッキーを返していない。送信元を偽ってJOINした人が作ったACKと区別できないので断る。
    NoCookie,
    /// リングバッファが溢れて次の`Seg`を待っている間のJOIN。
    Broken,
    /// 中継役がホストから受け入れの依頼を受けていないJOINを断った。子への配信をやめた後と、ホストからの受信が途絶えている間もこの理由で断る。
    /// 同じ観戦者の枠が`SLOTS_PER_IDENTITY`を超えるJOINはホストでもこの理由で断る。
    NotAdmitted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostEvent {
    Dropped(DropReason),
    /// 新しい観戦者を追加した。同じ送信元が違うnonceか公開鍵でJOINし直したときも含む。
    Joined,
    /// 鍵を計算せずに断った。鍵の計算の上限（`REKEY_GAP_MS`・`AGREE_BURST`）に当たったか、置き換える枠がまだACKを返している。
    Throttled,
    /// もう枠のある観戦者のJOIN。枠は増やさない。
    Refreshed,
    /// 満員なので断った。BYEを返すのは`REFUSE_GAP_MS`に1回だけ。
    Refused,
    /// ACKを受けた。`progress`はackが進んだかどうか。
    Acked {
        progress: bool,
    },
    /// 観戦者がBYEを送って抜けた。
    Left,
    /// 観戦者へ中継役を紹介した。紹介が届かずJOINが再送されてきて、紹介を送り直したときも含む。
    Introduced,
    /// 中継役が子の続きの記録を持っていないので元のホストへ戻るように伝えた（REHOME）。
    Rehomed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HostCounts {
    pub pushed: u64,
    pub push_dropped: u64,
    pub overflows: u64,
    pub joined: u64,
    pub refused_full: u64,
    /// `refused_full`のうち`REFUSE_GAP_MS`が経っていないのでBYEを返さなかった数。
    pub refused_quiet: u64,
    /// 鍵の計算（X25519）の回数。受信スレッドで走る重い計算なのでJOINの再送や満員の断りで増えていないかを見る。
    pub key_agreements: u64,
    /// 鍵の計算の上限（`REKEY_GAP_MS`・`AGREE_BURST`）で断ったJOINの数。
    pub join_throttled: u64,
    pub left: u64,
    pub silenced: u64,
    /// 1回もACKを返さないまま`UNACKED_MS`経ったので外した枠の数。
    pub unacked_dropped: u64,
    /// ACKを返し続けている枠を別のnonceか公開鍵のJOINで置き換えずに断った数。
    pub rekey_held: u64,
    /// 同じ観戦者の枠がもう足りているので断ったJOINの数。3つ目の枠になるJOINと、中継役で別の経路の枠がACKを返しているときのJOIN。
    pub twin_refused: u64,
    pub acks: u64,
    /// まだ積んでいない番号まで受け取ったというACKの数。最後に積んだ所まで受け取ったものとして扱う。
    pub acks_clamped: u64,
    /// まだ送っていない記録を`sack`で受け取ったというACKの数。そのビットだけ無視する。
    pub sacks_clamped: u64,
    pub packets_sent: u64,
    pub records_sent: u64,
    /// 再送した通数。`packets_sent`にも含む。
    pub resends: u64,
    /// 再送した記録の数。`records_sent`にも含む。
    pub records_resent: u64,
    /// 再送の間隔を待たずに再送した記録の数（`Watching::rack`）。`records_resent`にも含む。
    pub records_fast: u64,
    /// 送るものがあったのに上限か停止で次の`poll`へ回した回数。1回の`poll`で観戦者1人につき1。
    pub deferred: u64,
    pub heartbeats: u64,
    /// 捨てた記録を待っていた観戦者を先へ飛ばした回数。
    pub jumps: u64,
    pub not_hgrt: u64,
    pub wrong_session: u64,
    pub bad_tag: u64,
    pub undecodable: u64,
    pub other_version: u64,
    pub other_build: u64,
    pub weak_key: u64,
    pub unexpected: u64,
    pub unknown_spectator: u64,
    /// クッキーを返さず捨てたACKの数（`DropReason::NoCookie`）。
    pub cookie_refused: u64,
    /// 同じ観戦者の2つの経路（IPv4とIPv6）のうち使われない方の枠を外した数。
    /// 使う経路が決まった後に届いたもう片方の経路のJOINを断った数も含む。
    pub twins_dropped: u64,
    /// 中継役を紹介した数。再送は`intro_resends`に数える。
    pub intros: u64,
    pub intro_resends: u64,
    /// 中継役への受け入れの依頼を再送した数。
    pub admit_resends: u64,
    /// `ADMIT_TTL_MS`の間に中継役が依頼を受け取らず、人数に数えなくなった紹介の数。
    pub intros_expired: u64,
    pub not_admitted: u64,
    /// 中継役が子へ送ったREHOMEの数。
    pub rehomes_sent: u64,
    /// 残しておいた受け入れ枠に、中継役の下から戻った観戦者を入れた数。
    pub reserved_used: u64,
    /// 子孫の数が`RELAY_CHILDREN`を超えていたACKの数。`RELAY_CHILDREN`人として数える。
    pub descendants_clamped: u64,
    /// 中継役が受けた記録の番号が飛んだのでリングバッファを空にして積み直した回数。
    pub relay_jumps: u64,
    /// 直接の観戦者へ上りを測る番を渡した数。MEASUREの再送は`measure_resends`に数える。
    pub measures: u64,
    pub measure_resends: u64,
    /// 番が終わって上りの見積もりが決まった数と決まらなかった数。決まらないのは使えるペアが足りないか観戦者が途中で抜けたとき。
    pub uplinks_measured: u64,
    pub uplinks_unmeasured: u64,
    /// 測定に使ったPAIRの通数。
    pub pairs: u64,
    /// 捨てたPAIRの通数。番を持つ観戦者の送信元でない・復号できない・番号が違う・重複のどれか。
    pub pairs_dropped: u64,
    /// 中継のための穴あけを送った通数。中継役は受け入れる子の候補へ、ホストはACKの途絶えた中継役や外した中継役の子孫へ送る。
    pub punches_sent: u64,
    /// マッチの切れ目に直接の観戦者を中継役の下へ移すために紹介した数（入れ替え）。`intros`には数えない。
    pub swaps: u64,
    /// 入れ替えで中継役が依頼を受け取ったので空けた直接の枠の数。`silenced`には数えない。
    pub swap_freed: u64,
}

/// 観戦者の枠。送信元のアドレスごとに1つ。
#[derive(Debug, Clone, Copy)]
struct Watching {
    addr: SocketAddr,
    nonce: u64,
    /// JOINの公開鍵。送信元とnonceが同じでも公開鍵が違えば観戦者が起動し直したとみなす。
    public: [u8; PUBLIC_LEN],
    keys: DirKeys,
    /// 観戦者が次に必要とする記録の番号。これより前の記録はもう送らない。
    ack: u32,
    /// この観戦者へ送り始めた番号。JOINしたときに決めた番号か、リングバッファから捨てられて飛ばした先。
    /// この番号から始まるSTREAMに`reset`を付ける。
    base: u32,
    /// 次に送る新しい記録の番号。`ack` ≤ `sent_to` ≤ 最後に積んだ記録の次。
    sent_to: u32,
    /// 最後に何かを送った時刻。生存確認の間隔をここから数える。
    last_send: u32,
    rtt: Rtt,
    /// 再送の間隔に掛ける倍率（1〜`RTO_SCALE_MAX`）。
    /// 往復のサンプルが取れないまま1回目の再送の時刻が来ると倍にし、サンプルが取れたら1に戻す（Karnのアルゴリズム）。
    rto_scale: u32,
    /// `ack`より後ろで届いている記録。bit i = 番号`ack + 1 + i`。`ack`が進むとその分だけ右へずらす。
    /// 観戦者は受け取った記録を捨てない。遅れて着いた古いACKの`sack`は今より少ないことがあるので置き換えずに重ねる。
    sack: Bits512,
    /// 記録ごとの最後に送った時刻と送った回数。添字は番号 % `SEND_WINDOW`。使うのは`ack`から`SEND_WINDOW`個だけなので重ならない。
    sent: [Sent; SEND_WINDOW as usize],
    /// 届いたと分かった記録のうち最も後に送ったもの。1回しか送っていない記録だけを見る。
    /// これより前に送ったのに届いていない記録は、往復に少し余裕を足した時間が過ぎたら再送の間隔を待たずに再送する（RFC 8985のRACKの考え方。`resend_due`）。
    rack: Option<Rack>,
    /// `ack`が最後に進んだ時刻。
    /// 観戦者は使っていない記録がたまると届いた記録があっても`ack`を止める（`Assembler`）。
    /// そのため`ack`の番号の記録が失われたかどうかは`ack`が止まってからの時間でも見る（`resend_due`）。
    ack_moved_at: u32,
    /// 最後に往復のサンプルを取った時刻。`rto_scale`を倍にするかどうかを決めるのに使う。
    sampled_at: Option<u32>,
    /// 最後にJOINかACKを受けた時刻。
    last_heard: u32,
    /// 枠を作った時刻。JOINが再送されても変えない。`UNACKED_MS`をここから数える。
    born: u32,
    /// ACKを1回でも受けたかどうか。trueなら送信元は本物で、観戦者はこの経路を選んでいる。
    acked: bool,
    /// この枠のクッキー。最初のACKを受けるまでSTREAMに載せ、そのACKで返させる。
    cookie: u64,
    /// 鍵を作った時刻。`REKEY_GAP_MS`をここから数える。
    keyed_at: u32,
    name: Name,
    /// JOINに載っていた早送りの速さ（1表示あたりの更新の数）。送信量の上限（`spectate_rate::watcher_cap_bps`）を決める。
    ff_max: u8,
    /// この観戦者を追いつかせる送信の量を抑えるバケット。
    cap: Bucket,
    /// JOINに載っていた中継の木の情報。
    tree: JoinTree,
    /// 最後のACKに載っていた中継の状態。ACKを受けるまでは「紹介しないで」。
    relay: RelayState,
    /// 受け取ったとACKで返ってきた受け入れの依頼の番号。
    admit_ack: u16,
    /// 上りの太さの見積もり（B/s）。0 = 測っていない。
    uplink: u32,
    /// 中継役かどうか。`RELAYS`人まで選び、枠を外すまで変わらない。
    relay_role: bool,
    /// 最後にACKを受けた時刻。観戦者に記録が届き続けているかをこの時刻で見る。JOINの再送では変えない。
    last_ack_at: u32,
    /// この観戦者へ最後に送った受け入れの依頼の番号。
    admit_next: u16,
    /// 中継役がまだ子孫に数えているが、もうホストへ戻って入り直した子の数。二重に数えないように子孫の数から引く。
    owed: u8,
    /// 中継役が子孫に数えなくなったが、まだホストへ戻っていない子の数。戻った子はここから先に引き、`owed`には足さない。`prepaid_until`まで有効。
    prepaid: u8,
    prepaid_until: u32,
    /// 上りを測る番を渡した回数（`uplink::MEASURE_ROUNDS`まで）と、測れなかったときに次の番を渡してよくなる時刻。
    measure_rounds: u8,
    measure_after: u32,
    /// ACKの途絶えた中継役の子孫へ穴あけを送ったかどうか。次のACKを受けるまで繰り返さない。
    quiet_punched: bool,
    /// 中継役の下から戻ってきた観戦者が元いた中継役のnonce。同じ中継役へもう一度回さないため。
    avoid_relay: Option<u64>,
}

// 受信スレッドのスタックにも置かれるので大きさを抑える。`cargo check`だけでi686の大きさを検査できる。
const _: () = assert!(std::mem::size_of::<Watching>() <= 5_000);

/// ホストが観戦者ごとに持つ中継の木のフィールド（[`SpectateHost::tree_of`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeView {
    pub join: JoinTree,
    pub relay: RelayState,
    pub admit_ack: u16,
}

#[derive(Debug, Clone, Copy)]
struct Sent {
    at: u32,
    times: u8,
}

impl Sent {
    const NEVER: Sent = Sent { at: 0, times: 0 };

    fn index(idx: u32) -> usize {
        (idx % SEND_WINDOW) as usize
    }
}

/// 届いたと分かった記録を送った時刻・番号と、送ってから届いたと分かるまでの時間（ms）。
#[derive(Debug, Clone, Copy)]
struct Rack {
    at: u32,
    idx: u32,
    rtt: u32,
}

/// `a`を`b`より先に送ったかどうか。同じmsに送ったものは番号の順とみなす。
fn sent_before(a_at: u32, a_idx: u32, b_at: u32, b_idx: u32) -> bool {
    let d = b_at.wrapping_sub(a_at);
    (d != 0 && d <= u32::MAX / 2) || (d == 0 && a_idx < b_idx)
}

/// 送信量を抑えるバケット。時間が経つと上限の速さで貯まり、送ると減る。正の間だけ送ってよい。
/// 貯まるのも、送りすぎて負になるのも`burst` Bまで。1 msに貯まる1 B未満の端数を捨てないように1/1000 B単位で持つ。
#[derive(Debug, Clone, Copy)]
struct Bucket {
    milli: i64,
    at: Option<u32>,
}

impl Bucket {
    /// 最初の`refill`で貯められる上限まで満ちた状態になる。
    const NEW: Bucket = Bucket {
        milli: i64::MAX / 2,
        at: None,
    };

    fn refill(&mut self, now: u32, bps: u32, burst: u32) {
        let dt = self.at.map_or(0, |t| elapsed(now, t));
        self.at = Some(now);
        self.milli = self
            .milli
            .saturating_add(i64::from(dt) * i64::from(bps))
            .min(i64::from(burst) * 1_000);
    }

    fn spend(&mut self, bytes: usize, burst: u32) {
        self.milli = (self.milli - bytes as i64 * 1_000).max(-i64::from(burst) * 1_000);
    }

    fn has_room(&self) -> bool {
        self.milli > 0
    }
}

/// 全体の上限の決め方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RateMode {
    /// 観戦者ごとの上限と全体の上限（`spectate_rate`）を使う。全体の上限は対戦の往復が延びると下げる。追いついた観戦者への送信は数えない。
    Adaptive,
    /// 固定した全体の上限（B/s）だけを使う。追いついた観戦者への送信も数える。比較の測定用。
    Fixed(u32),
}

/// 観戦者1人へ今送ってよいかを決める。1回の`poll`の間だけ使う。
/// - 追いついた観戦者: いつでも送ってよい
/// - 追いついていない観戦者（`capped`）: 通数・全体のバケット・その観戦者のバケットの全部に残りがあるときだけ送ってよい。残りが少しでもあれば1通送れる
/// - `paused`の間: 誰にも送らない
///
/// 生存確認は止めない（送った量は引く）。
struct Gate<'a> {
    capped: bool,
    paused: bool,
    poll_left: &'a mut u32,
    bucket: &'a mut Bucket,
    burst: u32,
    /// この観戦者のバケットのコピーと貯められる上限（B）。`poll`が送った後に枠へ書き戻す。`None` = 観戦者ごとの上限なし。
    own: Option<(Bucket, u32)>,
    /// 追いついた観戦者への送信も全体のバケットから引くかどうか（`RateMode::Fixed`）。
    live_spends: bool,
    /// 送るものがあったのに止めたかどうか。
    held: bool,
    /// 1通でも送ってよいと答えたかどうか。生存確認は含まない。
    passed: bool,
}

impl Gate<'_> {
    /// 送ってよいかどうか。`open`と違って止めたことを`held`に残さない。
    fn is_open(&self) -> bool {
        if self.paused {
            return false;
        }
        !self.capped
            || (*self.poll_left > 0
                && self.bucket.has_room()
                && self.own.is_none_or(|(b, _)| b.has_room()))
    }

    /// 1通送ってよいかどうか。答えを`passed`か`held`に残す。
    fn open(&mut self) -> bool {
        let ok = self.is_open();
        if ok {
            self.passed = true;
        } else {
            self.held = true;
        }
        ok
    }

    fn spend(&mut self, bytes: usize) {
        if self.capped {
            *self.poll_left = self.poll_left.saturating_sub(1);
            if let Some((b, burst)) = self.own.as_mut() {
                b.spend(bytes, *burst);
            }
        }
        if self.capped || self.live_spends {
            self.bucket.spend(bytes, self.burst);
        }
    }
}

/// JOINしてきた観戦者を見分ける値（送信元・nonce・公開鍵）と、その観戦者との鍵。
#[derive(Debug, Clone, Copy)]
struct Joiner {
    addr: SocketAddr,
    nonce: u64,
    public: [u8; PUBLIC_LEN],
    keys: DirKeys,
}

impl Joiner {
    fn new(addr: SocketAddr, j: &SpectateJoin, keys: DirKeys) -> Joiner {
        Joiner {
            addr,
            nonce: j.nonce,
            public: j.public,
            keys,
        }
    }
}

/// 往復の見積もり（ms）。RFC 6298のSRTTとRTTVARを整数で計算する。サンプルには観戦者がACKを返すまでの待ち（`ACK_TICK_MS`）も含まれる。
#[derive(Debug, Clone, Copy)]
struct Rtt {
    srtt: u32,
    var: u32,
    sampled: bool,
}

impl Rtt {
    const NEW: Rtt = Rtt {
        srtt: 0,
        var: 0,
        sampled: false,
    };

    fn sample(&mut self, ms: u32) {
        // 観戦者の読み込みなどでACKが長く止まっても見積もりが跳ね上がらないようにする。
        let ms = ms.min(RESEND_MAX_MS);
        if self.sampled {
            self.var = (3 * self.var + self.srtt.abs_diff(ms)) / 4;
            self.srtt = (7 * self.srtt + ms) / 8;
        } else {
            self.srtt = ms;
            self.var = ms / 2;
            self.sampled = true;
        }
    }

    /// 再送の間隔（ms）。往復の見積もりにばらつきの4倍（`ACK_TICK_MS`以上）を足し、`RESEND_MIN_MS`〜`RESEND_MAX_MS`に収める。
    fn rto(&self) -> u32 {
        if !self.sampled {
            return RESEND_INIT_MS;
        }
        self.srtt
            .saturating_add((4 * self.var).max(ACK_TICK_MS))
            .clamp(RESEND_MIN_MS, RESEND_MAX_MS)
    }
}

/// 観戦者へ記録を配信する側。対戦のホストが使う。中継役が子へ配信するときも同じ型を使う（`relay_with_capacity`）。
pub struct SpectateHost {
    session_id: u32,
    key: AuthKey,
    /// 観戦用の使い捨ての鍵。観戦を閉じたら一緒に捨てる。
    eph: Ephemeral,
    /// 暗号化するときの通し番号。全部の観戦者で1本。
    seq: Seq,
    /// クッキーを作る鍵と、次のクッキーに使う番号。番号を変えて枠ごとに違うクッキーにする。
    cookie_key: [u8; 32],
    cookie_no: u64,
    /// 自分のビルドの識別。JOINのビルドの識別が違えば断る。
    build: u32,
    ring: Vec<Record>,
    /// リングバッファに残っている最も古い記録の番号。
    head: u32,
    /// 今のマッチの始まりの番号。最後に積んだ`Seg`か、前置きがあればその最初の記録。`head` ≤ `seg_start`。
    /// 前置き = `Seg`より先に積まれた、そのマッチの選択の記録。
    seg_start: u32,
    /// 次のマッチの前置きが始まる番号。最後に積んだ`Frame`・`End`・`Seg`の次。次に`Seg`を積むと`seg_start`になる。
    /// `Seg`の次も数えるのは`Frame`がないまま次の`Seg`が来たときに前の`Seg`を前置きに含めないため。
    /// まだ何も積んでいなければ0。
    preamble_start: u32,
    /// 最後に積んだ選択の記録（`Menu`・`Step`・`Select`）の番号。
    last_sel: Option<u32>,
    /// 最後に選択の記録があったマッチの始まりの番号。途中から入った観戦者へはここから送る（`join_start`）。
    sel_start: Option<u32>,
    rewind_max: u32,
    /// 次に積む記録の番号。
    next: u32,
    /// `PushError::Full`の後で次の`Seg`を待っているかどうか。
    broken: bool,
    /// 満員の断り（BYE）を最後に送った時刻。
    last_refusal: Option<u32>,
    /// 最近の鍵の計算の時刻（`AGREE_BURST`個）。`agree_next`の位置が最も古く、次に上書きする。
    agree_log: [Option<u32>; AGREE_BURST],
    agree_next: usize,
    /// 観戦者の枠（`SLOT_CAP`個）。1枠が約4.8 KBあるので全部の枠の配列をスタックに作らない。
    /// 確保は作るときの1回だけで、その後は1枠ずつ書き換える。
    slots: Vec<Option<Watching>>,
    /// 観戦者全員への送信量のバケット。
    bucket: Bucket,
    rate: RateMode,
    /// 対戦の往復が延びたら全体の上限を下げる処理と、最後に受け取った往復の測定値（`note_delay`）。
    throttle: Throttle,
    delay: Option<DelaySnapshot>,
    /// 往復の測定値を受け取った数。同じ時刻のものは数えない。ログ用。
    delay_seen: u64,
    /// 追いついていない観戦者へ最後に記録を送った時刻。
    last_capped_send: Option<u32>,
    /// 次の`poll`で最初に見る枠。いつも同じ順で見ると上限に当たったときに後ろの枠ばかり待たされる。
    rr: usize,
    counts: HostCounts,
    /// 中継の木の状態。ホストでは紹介と受け入れ枠の取り置き、中継役では子の受け入れ。
    tree: tree::Tree,
    /// 上りの測定。対戦のホストだけが使う。
    meter: uplink::Meter,
}

impl SpectateHost {
    /// リングバッファを`RING_CAP`個にして作る。確保するのはここだけ。
    pub fn new(cfg: HostConfig) -> Self {
        Self::with_capacity(cfg, RING_CAP)
    }

    /// リングバッファの大きさを指定して作る（0は1にする）。検査用。
    pub fn with_capacity(cfg: HostConfig, cap: usize) -> Self {
        Self::build(
            cfg.session_id,
            &cfg.secret,
            Ephemeral::from_seed(&cfg.key_seed),
            Seq::new(),
            cookie_key(&cfg.key_seed),
            cap,
            tree::Tree::host(),
        )
    }

    fn build(
        session_id: u32,
        secret: &Secret,
        eph: Ephemeral,
        seq: Seq,
        cookie_key: [u8; 32],
        cap: usize,
        tree: tree::Tree,
    ) -> Self {
        Self {
            session_id,
            key: AuthKey::derive(secret, session_id),
            eph,
            seq,
            cookie_key,
            cookie_no: 0,
            build: crate::update::wire_build(),
            ring: vec![Record::FILLER; cap.max(1)],
            head: 0,
            seg_start: 0,
            preamble_start: 0,
            last_sel: None,
            sel_start: None,
            rewind_max: REWIND_MAX,
            next: 0,
            broken: false,
            last_refusal: None,
            agree_log: [None; AGREE_BURST],
            agree_next: 0,
            slots: vec![None; SLOT_CAP],
            bucket: Bucket::NEW,
            rate: RateMode::Adaptive,
            throttle: Throttle::new(),
            delay: None,
            delay_seen: 0,
            last_capped_send: None,
            rr: 0,
            counts: HostCounts::default(),
            tree,
            meter: uplink::Meter::new(),
        }
    }

    pub fn tail(&self) -> u32 {
        self.next
    }

    pub fn public_key(&self) -> [u8; PUBLIC_LEN] {
        self.eph.public()
    }

    /// 自分のビルドの識別を変える。検査で違うビルドのホストを作るため。
    pub fn set_build(&mut self, build: u32) {
        self.build = build;
    }

    /// 次に使う通し番号。ログと検査用。
    pub fn next_seq(&self) -> u64 {
        self.seq.next()
    }

    /// 送信元`addr`の観戦者との鍵。検査と診断のためだけにある（ホストが送ったパケットを外から復号する）。
    #[doc(hidden)]
    pub fn dir_keys_of(&self, addr: SocketAddr) -> Option<DirKeys> {
        self.watching(addr).map(|w| w.keys)
    }

    /// 送信元`addr`の枠のクッキー。ACKを受けた枠は`None`。
    /// 検査のためだけにある（観戦者を演じる検査が最初のACKに載せる）。
    #[doc(hidden)]
    pub fn cookie_of(&self, addr: SocketAddr) -> Option<u64> {
        self.watching(addr).filter(|w| !w.acked).map(|w| w.cookie)
    }

    /// 新しい枠のクッキー。HMACを1回計算する（確保しない）。
    fn next_cookie(&mut self) -> u64 {
        let mac = crate::auth::hmac_sha256(&self.cookie_key, &[&self.cookie_no.to_le_bytes()]);
        self.cookie_no = self.cookie_no.wrapping_add(1);
        let mut b = [0u8; 8];
        b.copy_from_slice(mac.get(..8).unwrap_or(&[0; 8]));
        u64::from_le_bytes(b)
    }

    pub fn head(&self) -> u32 {
        self.head
    }

    /// 今のマッチの始まりの番号。次の`Seg`を積むまで変わらない。
    /// 途中から入った観戦者へ送り始める番号は[`join_start`](Self::join_start)。
    pub fn seg_start(&self) -> u32 {
        self.seg_start
    }

    /// 途中から入った観戦者へ送り始める番号。最後に選択の記録があったマッチの始まりを返す。
    /// そこがもうリングバッファにないか、今のマッチの始まりより`rewind_max`を超えて前なら、今のマッチの始まりを返す。
    pub fn join_start(&self) -> u32 {
        let seg = self.seg_start.max(self.head);
        match self.sel_start {
            Some(s) if s >= self.head && seg.saturating_sub(s) <= self.rewind_max => s.min(seg),
            _ => seg,
        }
    }

    /// JOINした観戦者へ送り始める番号。`resume`（JOINに載っている続きの番号）が`head`から`next`までならそこ、違えば[`join_start`](Self::join_start)。
    /// 続きから送ると最初のSTREAMの`first`が観戦者の次に必要な番号と同じになる。`reset`が付いていても観戦者は飛ばない。
    fn flow_start(&self, resume: Option<u32>) -> u32 {
        match resume {
            Some(r) if (self.head..=self.next).contains(&r) => r,
            _ => self.join_start(),
        }
    }

    /// 送信元`addr`の観戦者の中継の木の情報。JOINと最後のACKに載っていた値。
    pub fn tree_of(&self, addr: SocketAddr) -> Option<TreeView> {
        self.watching(addr).map(|w| TreeView {
            join: w.tree,
            relay: w.relay,
            admit_ack: w.admit_ack,
        })
    }

    /// 遡ってよい記録の数を変える（既定は`REWIND_MAX`）。検査で遡れない場合を作るため。
    pub fn set_rewind_max(&mut self, n: u32) {
        self.rewind_max = n;
    }

    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// 観戦者の数。直接の観戦者・中継役の子孫・返事待ちの紹介の合計。同じ観戦者が2つの経路で枠を持っていても1人と数える。
    pub fn spectator_count(&self) -> usize {
        self.direct_count() + self.tree_count()
    }

    /// 送信元`addr`の枠（送信元ごとに1つ）。
    fn watching(&self, addr: SocketAddr) -> Option<&Watching> {
        self.slots.iter().flatten().find(|w| w.addr == addr)
    }

    /// 代表の枠の添字と中身。観戦者1人につき1つ。
    fn reps(&self) -> impl Iterator<Item = (usize, &Watching)> + '_ {
        (0..SLOT_CAP)
            .filter(|&i| self.is_representative(i))
            .filter_map(|i| self.slots.get(i).and_then(Option::as_ref).map(|w| (i, w)))
    }

    /// 直接の観戦者の数（代表の枠）。
    fn direct_count(&self) -> usize {
        self.reps().count()
    }

    /// 使っている枠の数。同じ観戦者の2つの経路も別に数える。検査用。
    pub fn slot_count(&self) -> usize {
        self.slots.iter().flatten().count()
    }

    /// 枠`i`がその観戦者の代表かどうか。同じ観戦者の枠が複数あれば番号の最も小さい枠だけがtrue。
    fn is_representative(&self, i: usize) -> bool {
        let Some(w) = self.slots.get(i).and_then(Option::as_ref) else {
            return false;
        };
        !self.slots.iter().enumerate().any(|(j, v)| {
            v.as_ref()
                .is_some_and(|v| j < i && v.nonce == w.nonce && v.public == w.public)
        })
    }

    /// 送信元`addr`の観戦者が次に必要とする記録の番号。
    pub fn ack_of(&self, addr: SocketAddr) -> Option<u32> {
        self.watching(addr).map(|w| w.ack)
    }

    /// 送信元`addr`の観戦者に`ack_of`より後ろで届いている記録。bit i = 番号`ack + 1 + i`。ログと検査用。
    pub fn sack_of(&self, addr: SocketAddr) -> Option<Bits512> {
        self.watching(addr).map(|w| w.sack)
    }

    /// 送信元`addr`の観戦者への再送の間隔（ms）。倍率を掛ける前の値。ログと検査用。
    pub fn rto_of(&self, addr: SocketAddr) -> Option<u32> {
        self.watching(addr).map(|w| w.rtt.rto())
    }

    /// 送信元`addr`の観戦者への2回目からの再送の間隔の上限（ms）。ログと検査用。
    pub fn resend_cap_of(&self, addr: SocketAddr) -> Option<u32> {
        self.watching(addr).map(Watching::resend_cap)
    }

    /// 観戦者ごとの送信元・名前・`ack`。2つの経路で枠があっても1つだけ返す。
    pub fn spectators(&self) -> impl Iterator<Item = (SocketAddr, Name, u32)> + '_ {
        self.reps().map(|(_, w)| (w.addr, w.name, w.ack))
    }

    pub fn counts(&self) -> HostCounts {
        self.counts
    }

    /// 対戦の往復の測定値を渡す。ゲームのスレッドが測ったもの。次の`poll`から使う。
    pub fn note_delay(&mut self, snap: Option<DelaySnapshot>) {
        if let Some(s) = snap
            && self.delay.is_none_or(|d| d.at != s.at)
        {
            self.delay_seen = self.delay_seen.saturating_add(1);
        }
        self.delay = snap;
    }

    /// ホストの上り（B/s）を渡す。接続時に相手が測った値。0 = 分からない。追いつかせる送信を始めるときの量を決めるのに使う。
    pub fn note_host_uplink(&mut self, bps: u32) {
        self.throttle.set_uplink(bps);
    }

    /// `note_host_uplink`で渡された上り（B/s）。ログと検査用。
    pub fn host_uplink(&self) -> u32 {
        self.throttle.uplink_bps()
    }

    /// 往復の測定値を受け取った数。ログ用。
    pub fn delay_seen(&self) -> u64 {
        self.delay_seen
    }

    /// 対戦の往復が延びて全体の上限を下げた数や、送信を止めた数。
    pub fn throttle_counts(&self) -> ThrottleCounts {
        self.throttle.counts()
    }

    /// 全体の上限に今掛けている割合（ppm）と、追いついた観戦者への送信も止めているかどうか（ログと検査用）。
    pub fn throttle_state(&self) -> (u32, bool) {
        (self.throttle.level_ppm(), self.throttle.paused())
    }

    /// 全体の上限を`bps`に固定する。検査と比較の測定のためだけにある。
    /// 観戦者ごとの上限と往復による引き下げを使わないのでウィンドウと再送の動きだけを検証できる。追いついた観戦者への送信も上限に数える。
    #[doc(hidden)]
    pub fn use_fixed_rate(&mut self, bps: u32) {
        self.rate = RateMode::Fixed(bps);
    }

    /// `new_head`より前の記録を捨てる。捨てた記録を待っていた観戦者は`new_head`へ飛ばす。
    fn advance_head(&mut self, new_head: u32) {
        self.head = new_head;
        for w in self.slots.iter_mut().flatten() {
            if w.ack < new_head {
                w.ack = new_head;
                w.base = new_head;
                // `new_head`から送り直す。最初の1通に`reset`が付く。
                w.sent_to = new_head;
                w.sack = Bits512::EMPTY;
                w.rto_scale = 1;
                w.rack = None;
                self.counts.jumps += 1;
            }
        }
    }

    /// 記録を1つ積む。戻り値はその番号。
    /// リングバッファが埋まっていたら今のマッチの始まりより前を捨てる。`Seg`を積むときは今のマッチも捨てて、次のマッチの前置きだけを残す。
    /// それで空きができないとき、`Seg`なら前置きも含めて全部捨てて積む。ほかの記録なら`Full`を返す。
    pub fn push(&mut self, rec: Record) -> Result<u32, PushError> {
        let is_seg = matches!(rec, Record::Seg { .. });
        if self.next == u32::MAX {
            return Err(PushError::Exhausted);
        }
        if self.broken && !is_seg {
            self.counts.push_dropped += 1;
            return Err(PushError::Broken);
        }
        let full = (self.next - self.head) as usize >= self.ring.len();
        if is_seg && (full || self.broken) {
            // `Full`の後は前置きも途中から欠けているので全部捨てる。埋まっただけなら次のマッチの前置きは残す。
            // 前置きがリングバッファの先頭から始まっていると残しても空きができないので前置きも捨てる。
            let keep = if self.broken {
                self.next
            } else {
                self.preamble_start.max(self.head)
            };
            let keep = if keep > self.head { keep } else { self.next };
            self.broken = false;
            self.advance_head(keep);
        } else if full {
            if self.seg_start > self.head {
                self.advance_head(self.seg_start);
            } else {
                self.broken = true;
                self.counts.overflows += 1;
                self.counts.push_dropped += 1;
                self.slots.iter_mut().for_each(|s| *s = None);
                return Err(PushError::Full);
            }
        }
        let idx = self.next;
        let cap = self.ring.len();
        if let Some(slot) = self.ring.get_mut(idx as usize % cap) {
            *slot = rec;
        }
        if is_seg {
            // 前置きを上で捨てていればこの`Seg`が始まりになる。
            self.seg_start = self.preamble_start.max(self.head);
            // 前置きに選択の記録があればこのマッチの選択とみなす。
            if self.last_sel.is_some_and(|i| i >= self.seg_start) {
                self.sel_start = Some(self.seg_start);
            }
        }
        if matches!(
            rec,
            Record::Menu { .. } | Record::Step(_) | Record::Select { .. }
        ) {
            self.last_sel = Some(idx);
            self.sel_start = Some(self.seg_start);
        }
        if matches!(
            rec,
            Record::Seg { .. } | Record::Frame { .. } | Record::End(_)
        ) {
            self.preamble_start = idx + 1;
        }
        self.next = idx + 1;
        self.counts.pushed += 1;
        Ok(idx)
    }

    /// 受信ソケットに届いた1つのパケットを処理する。受けるのは観戦用のコードのsessionのJOIN・ACK・BYEだけ。
    /// 満員のBYEなどの返事は`out`へ送る。記録は`poll`が送る。
    pub fn on_datagram<O: Outlet>(
        &mut self,
        from: SocketAddr,
        bytes: &[u8],
        now: u32,
        out: &mut O,
    ) -> HostEvent {
        if wire::classify(bytes) != Datagram::Hgrt {
            return self.refuse(DropReason::NotHgrt);
        }
        if wire::peek_session(bytes).is_some_and(|s| s != self.session_id) {
            return self.refuse(DropReason::WrongSession);
        }
        // 測定のペアは到着時刻がµsで要るので`on_pair`が受ける。ここでは1,200 Bを復号せずに捨てる。
        if wire::peek_type(bytes) == PeekedType::SpectatePair {
            return self.refuse(DropReason::Unexpected);
        }
        // 暗号化したパケット（ACK・BYE）はその送信元の枠の鍵で開く。JOINしていない送信元のものは開けない。
        let open = self
            .slot_of(from)
            .and_then(|i| self.slots.get(i))
            .and_then(Option::as_ref)
            .map(|w| w.keys.opener());
        let pkt = match wire::decode(&self.key, open.as_ref(), bytes) {
            Ok(p) => p,
            Err(DecodeError::BadTag) => return self.refuse(DropReason::BadTag),
            Err(DecodeError::BadVersion(v)) => {
                return self.refuse(DropReason::OtherVersion(v));
            }
            // JOINしていない送信元からの暗号化したパケット。
            Err(DecodeError::NotKeyed) => {
                return self.refuse(DropReason::UnknownSpectator);
            }
            Err(_) => return self.refuse(DropReason::Undecodable),
        };
        let ev = match &pkt.msg {
            Message::SpectateJoin(j) => self.on_join(from, j, now, out),
            ack @ Message::SpectateAck { .. } => self.on_ack(from, ack, now),
            Message::Bye(_) => match self.slot_of(from) {
                Some(i) => {
                    self.release(i, now);
                    self.counts.left += 1;
                    Ok(HostEvent::Left)
                }
                None => Err(DropReason::UnknownSpectator),
            },
            _ => Err(DropReason::Unexpected),
        };
        ev.unwrap_or_else(|why| self.refuse(why))
    }

    /// 断った理由を数える。
    fn refuse(&mut self, r: DropReason) -> HostEvent {
        let c = &mut self.counts;
        match r {
            DropReason::NotHgrt => c.not_hgrt += 1,
            DropReason::WrongSession => c.wrong_session += 1,
            DropReason::BadTag => c.bad_tag += 1,
            DropReason::Undecodable => c.undecodable += 1,
            DropReason::OtherVersion(_) => c.other_version += 1,
            DropReason::OtherBuild(_) => c.other_build += 1,
            DropReason::WeakKey => c.weak_key += 1,
            DropReason::Unexpected => c.unexpected += 1,
            DropReason::UnknownSpectator => c.unknown_spectator += 1,
            DropReason::NoCookie => c.cookie_refused += 1,
            DropReason::NotAdmitted => c.not_admitted += 1,
            DropReason::Broken => {}
        }
        HostEvent::Dropped(r)
    }

    /// 送信元`from`の観戦者の枠。
    fn slot_of(&self, from: SocketAddr) -> Option<usize> {
        // 1枠が約4.8 KBあるのでコピーせずに参照で見る。
        self.slots
            .iter()
            .position(|w| w.as_ref().is_some_and(|w| w.addr == from))
    }

    /// 観戦者のJOIN。`Err`は断る理由。
    fn on_join<O: Outlet>(
        &mut self,
        from: SocketAddr,
        j: &SpectateJoin,
        now: u32,
        out: &mut O,
    ) -> Result<HostEvent, DropReason> {
        if j.build != self.build {
            return Err(DropReason::OtherBuild(j.build));
        }
        self.tree.stop_punch(from);
        let known = self.slot_of(from);
        let mut twin = false;
        let start = self.flow_start(j.tree.resume_from);
        // 同じ観戦者のJOINの再送には鍵を計算せずに返す。
        // ここは対戦相手のパケットも受ける受信スレッドなのでJOINを何度送られても重い計算（X25519）を繰り返さない。
        if let Some(w) = known
            .and_then(|i| self.slots.get_mut(i))
            .and_then(Option::as_mut)
            && w.nonce == j.nonce
            && w.public == j.public
        {
            w.last_heard = now;
            // epochが進んでいれば観戦者は中継役の下から戻ってきた。観戦者が持っている記録の続きから送り直す。前の`ack`のままだと抜けた記録が埋まらない。
            // 次の枠は送り直さない:
            // - 1回もACKを返していない枠: 送信元を偽ったJOINで最初の1通を何度も送らされるため
            // - 自分が中継役のときの子の枠: 送り始める番号はホストの依頼で決まるため
            let back =
                w.acked && tree::epoch_after(j.tree.epoch, w.tree.epoch) && !self.tree.is_relay();
            if back {
                w.restart(start, now);
            }
            // 遅れて着いた古いJOINの情報では上書きしない。
            if !tree::epoch_after(w.tree.epoch, j.tree.epoch) {
                w.tree = j.tree;
            }
            if back {
                // 中継役へ移すために紹介した観戦者が元の枠が残っている間に戻ってきた。
                self.back_while_direct(j.nonce, &j.public, now);
            }
            return Ok(HostEvent::Refreshed);
        }
        if self.tree.is_relay() {
            return self.relay_join(from, j, known, now, out);
        }
        if let Some(ev) = self.intro_rejoin(from, j, now, out) {
            return Ok(ev);
        }
        let mut room = tree::Room::Free;
        if self.hold_known(known, now) {
            return Ok(HostEvent::Throttled);
        }
        if known.is_none() {
            // 同じ観戦者がもう別の経路（IPv4かIPv6）でACKを返している。こちらは選ばれなかった経路なので追加しない。
            if self.twin_is_live(from, j.nonce, &j.public, now) {
                self.counts.twins_dropped += 1;
                return Ok(HostEvent::Refreshed);
            }
            if self.broken {
                return Err(DropReason::Broken);
            }
            if self.twin_count(from, j.nonce, &j.public) >= SLOTS_PER_IDENTITY {
                self.counts.twin_refused += 1;
                return Err(DropReason::NotAdmitted);
            }
            // 同じ観戦者の2つ目の経路は人数が増えないので満員でも追加する。ACKを返す経路が決まれば片方は外れる。
            twin = self.has_twin(from, j.nonce, &j.public);
            if !twin {
                room = self.room(j, now);
            }
            if room == tree::Room::Full {
                return self.refuse_full(from, &j.public, now, out);
            }
        }
        let keys = match self.join_keys(&j.public, now) {
            Ok(k) => k,
            Err(r) => return r,
        };
        let id = Joiner::new(from, j, keys);
        let cookie = self.next_cookie();
        if let Some(w) = known
            .and_then(|i| self.slots.get_mut(i))
            .and_then(Option::as_mut)
        {
            // 観戦者が起動し直した。新しい鍵で最初から送り直す。
            *w = Self::fresh(id, j, start, cookie, now);
            self.counts.joined += 1;
            return Ok(HostEvent::Joined);
        }
        // 戻った子の受け入れ枠は`introduce`より先に使う。`introduce`が紹介の表の空きを作り直すと`room`の指す行が変わることがある。
        let avoid = self.came_from(room);
        self.take_room(room, j.nonce, &j.public, now);
        if !twin && self.introduce(id, j, start, avoid, now, out) {
            return Ok(HostEvent::Introduced);
        }
        match self.slots.iter_mut().find(|w| w.is_none()) {
            Some(free) => {
                let mut w = Self::fresh(id, j, start, cookie, now);
                w.avoid_relay = avoid;
                *free = Some(w);
                // 同じ観戦者の2つ目の経路は入った人数に足さない。
                if !twin {
                    self.counts.joined += 1;
                }
                Ok(HostEvent::Joined)
            }
            // 満員なら上で返しているのでここへは来ない。
            None => Ok(HostEvent::Refused),
        }
    }

    /// 枠`known`を別のnonceか公開鍵のJOINで置き換えるのを断るかどうか。鍵を計算する前に決める。
    /// - ACKを返し続けている枠は置き換えない。観戦用のコードを知っていれば誰でも送信元を偽ったJOINを作れるため。同じ送信元から観戦し直す人は前の枠のACKが`REJOIN_MS`途絶えた後に入れる
    /// - 前に鍵を作ってから`REKEY_GAP_MS`経っていなければ断る
    ///
    /// 断ったJOINでは`last_heard`を更新しない。JOINを送り続けて枠を占有されないようにするため。
    fn hold_known(&mut self, known: Option<usize>, now: u32) -> bool {
        let Some(w) = known
            .and_then(|i| self.slots.get(i))
            .and_then(Option::as_ref)
        else {
            return false;
        };
        if acked_recently(w, now) {
            self.counts.rekey_held += 1;
            return true;
        }
        if elapsed(now, w.keyed_at) < REKEY_GAP_MS {
            self.counts.join_throttled += 1;
            return true;
        }
        false
    }

    /// 観戦者との鍵を作る。計算の上限に当たったか公開鍵が弱ければJOINへの答えを`Err`で返す。
    fn join_keys(
        &mut self,
        public: &[u8; PUBLIC_LEN],
        now: u32,
    ) -> Result<DirKeys, Result<HostEvent, DropReason>> {
        if !self.take_agree_slot(now) {
            self.counts.join_throttled += 1;
            return Err(Ok(HostEvent::Throttled));
        }
        self.agree(public).ok_or(Err(DropReason::WeakKey))
    }

    /// 満員なので断る。BYEを暗号化するのに鍵の計算が要るので返すのは`REFUSE_GAP_MS`に1回だけ。
    /// 観戦者は`JOIN_RESEND_MS`ごとにJOINを送り直すので後の機会にBYEを受け取る。
    fn refuse_full<O: Outlet>(
        &mut self,
        from: SocketAddr,
        public: &[u8; PUBLIC_LEN],
        now: u32,
        out: &mut O,
    ) -> Result<HostEvent, DropReason> {
        // 送信元ごとでなくホスト全体で数える。送信元を変えながら送られても計算の量が増えないため。
        self.counts.refused_full += 1;
        if self
            .last_refusal
            .is_some_and(|t| elapsed(now, t) < REFUSE_GAP_MS)
        {
            self.counts.refused_quiet += 1;
            return Ok(HostEvent::Refused);
        }
        if !self.take_agree_slot(now) {
            self.counts.join_throttled += 1;
            return Ok(HostEvent::Throttled);
        }
        self.last_refusal = Some(now);
        let Some(keys) = self.agree(public) else {
            return Err(DropReason::WeakKey);
        };
        emit_sealed(
            &keys,
            Sender::SpectateHost,
            &self.seq,
            self.session_id,
            from,
            &Message::Bye(ByeReason::Cancelled),
            out,
        );
        Ok(HostEvent::Refused)
    }

    /// 観戦者のACK（`msg`は`SpectateAck`）。`Err`は断る理由。
    fn on_ack(
        &mut self,
        from: SocketAddr,
        msg: &Message,
        now: u32,
    ) -> Result<HostEvent, DropReason> {
        let Message::SpectateAck {
            nonce,
            next,
            relay,
            admit_ack,
            cookie,
            sack,
        } = *msg
        else {
            return Err(DropReason::Unexpected);
        };
        let tail = self.next;
        let at = self.slot_of(from);
        let Some(w) = at
            .and_then(|i| self.slots.get_mut(i))
            .and_then(Option::as_mut)
            .filter(|w| w.nonce == nonce)
        else {
            return Err(DropReason::UnknownSpectator);
        };
        // 観戦用のコードを持っていれば送信元を偽ったJOINの鍵でもACKを暗号化できる。暗号化してあるだけではその送信元で受け取れている証拠にならない。
        // そのため最初のACKはこの送信元へ送ったSTREAMのクッキーを返したものだけを受ける。
        if !w.acked && cookie != Some(w.cookie) {
            return Err(DropReason::NoCookie);
        }
        w.last_heard = now;
        w.last_ack_at = now;
        w.quiet_punched = false;
        if !w.acked {
            // 最初のACKまでに貯まった分を一度に送ると同じ頃に入った観戦者の分と重なって対戦のパケットが待たされる。空から始める。
            w.cap = Bucket {
                milli: 0,
                at: Some(now),
            };
        }
        w.acked = true;
        let (twin_nonce, twin_public) = (w.nonce, w.public);
        self.counts.acks += 1;
        // まだ積んでいない記録を受け取れるはずがない。最後に積んだ所までに直し、`sack`も信用しない。
        let lied = next > tail;
        let next = if lied {
            self.counts.acks_clamped += 1;
            tail
        } else {
            next
        };
        let stale = next < w.ack;
        let progress = next > w.ack;
        let (old_ack, old_sack) = (w.ack, w.sack);
        if progress {
            w.sack.shr(next - w.ack);
            w.ack = next;
            w.ack_moved_at = now;
            w.sent_to = w.sent_to.max(next);
        }
        // 遅れて着いた古いACKの中継の状態は今より古いかもしれないので使わない。
        if !stale {
            tree::settle_relay(w, relay, admit_ack, now, &mut self.counts);
        }
        // 古いACKの`sack`は今の`ack`とビットの位置が合わないので読まない。
        if !stale && !lied {
            // まだ送っていない記録を受け取れるはずがないのでそのビットは捨てる。
            let sent = w
                .sent_to
                .saturating_sub(w.ack)
                .saturating_sub(1)
                .min(SACK_BITS);
            let valid = Bits512::low(sent);
            if !sack.andn(&valid).is_empty() {
                self.counts.sacks_clamped += 1;
            }
            w.sack = w.sack.or(&sack.and(&valid));
        }
        w.sample_new(old_ack, &old_sack, now);
        let moved = w.admit_ack;
        if let Some(i) = at {
            self.drop_admitted(i, twin_nonce, moved, now);
        }
        self.drop_twins(from, twin_nonce, &twin_public, now);
        Ok(HostEvent::Acked { progress })
    }

    /// ACKを返した送信元`keep`の枠を残し、同じ観戦者のほかの枠を外す。
    /// 観戦者はIPv4とIPv6の全部の候補へJOINを送るので2枠になる。ACKを返すのは観戦者が選んだ経路だけ。もう片方を残すと使われない経路へ送り続けることになる。
    /// 中継役の枠は`release`で外す。子孫のための受け入れ枠を失わないため。
    fn drop_twins(&mut self, keep: SocketAddr, nonce: u64, public: &[u8; PUBLIC_LEN], now: u32) {
        for i in 0..SLOT_CAP {
            let Some(w) = self.slots.get(i).and_then(Option::as_ref) else {
                continue;
            };
            if w.addr == keep || w.nonce != nonce || w.public != *public {
                continue;
            }
            if w.relay_role {
                self.release(i, now);
            } else if let Some(slot) = self.slots.get_mut(i) {
                *slot = None;
            }
            self.counts.twins_dropped += 1;
        }
    }

    /// 別の送信元にある同じ観戦者（nonceと公開鍵が同じ）の枠の数。
    fn twin_count(&self, from: SocketAddr, nonce: u64, public: &[u8; PUBLIC_LEN]) -> usize {
        self.slots
            .iter()
            .flatten()
            .filter(|w| w.addr != from && w.nonce == nonce && w.public == *public)
            .count()
    }

    /// 別の送信元に同じ観戦者の枠があるかどうか。
    fn has_twin(&self, from: SocketAddr, nonce: u64, public: &[u8; PUBLIC_LEN]) -> bool {
        self.twin_count(from, nonce, public) > 0
    }

    /// 別の送信元にある同じ観戦者の枠が直近の`REJOIN_MS`の間にACKを返しているかどうか。
    /// NATで送信元が変わった観戦者の入り直しはfalseになる。観戦者がJOINを送り直すのは`REJOIN_MS`の間何も届かなかった後で、古い枠のACKも途絶えているため。
    fn twin_is_live(
        &self,
        from: SocketAddr,
        nonce: u64,
        public: &[u8; PUBLIC_LEN],
        now: u32,
    ) -> bool {
        self.slots.iter().flatten().any(|w| {
            w.addr != from && w.nonce == nonce && w.public == *public && acked_recently(w, now)
        })
    }

    /// 観戦者との鍵を作る（X25519）。ホストが鍵の向きの「前」になる。公開鍵が弱ければ`None`。
    fn agree(&mut self, public: &[u8; PUBLIC_LEN]) -> Option<DirKeys> {
        self.counts.key_agreements += 1;
        self.eph.dir_keys(public, true, self.session_id, &self.key)
    }

    /// 新しい観戦者の枠を作る。次の`poll`で最初の1通がすぐ出るように`last_send`を`HEARTBEAT_MS`だけ前にする。
    fn fresh(id: Joiner, j: &SpectateJoin, start: u32, cookie: u64, now: u32) -> Watching {
        let name = Name::new(
            std::str::from_utf8(j.name.get(..usize::from(j.name_len)).unwrap_or(&[])).unwrap_or(""),
        );
        Watching {
            addr: id.addr,
            nonce: id.nonce,
            public: id.public,
            keys: id.keys,
            ack: start,
            base: start,
            sent_to: start,
            last_send: now.wrapping_sub(HEARTBEAT_MS),
            rtt: Rtt::NEW,
            rto_scale: 1,
            sack: Bits512::EMPTY,
            sent: [Sent::NEVER; SEND_WINDOW as usize],
            rack: None,
            ack_moved_at: now,
            sampled_at: None,
            last_heard: now,
            born: now,
            acked: false,
            cookie,
            keyed_at: now,
            name,
            ff_max: j.ff_max,
            cap: Bucket::NEW,
            tree: j.tree,
            relay: RelayState::NO_INTRO,
            admit_ack: 0,
            uplink: 0,
            relay_role: false,
            last_ack_at: now,
            admit_next: 0,
            owed: 0,
            prepaid: 0,
            prepaid_until: now,
            measure_rounds: 0,
            measure_after: now,
            quiet_punched: false,
            avoid_relay: None,
        }
    }

    /// 鍵を計算してよいかどうか。よければ1回と数える。ホスト全体で`AGREE_WINDOW_MS`に`AGREE_BURST`回まで。
    fn take_agree_slot(&mut self, now: u32) -> bool {
        let Some(oldest) = self.agree_log.get_mut(self.agree_next) else {
            return false;
        };
        if oldest.is_some_and(|t| elapsed(now, t) < AGREE_WINDOW_MS) {
            return false;
        }
        *oldest = Some(now);
        self.agree_next = (self.agree_next + 1) % AGREE_BURST;
        true
    }

    /// 観戦者へ記録を送り、ACKを返さなくなった観戦者を外す。受信スレッドが周回ごとに呼ぶ。呼ばれる間隔は届くパケットで変わる。
    /// 追いついていない観戦者への送信は上限（`Gate`）で止め、残りは次の`poll`で送る。
    pub fn poll<O: Outlet>(&mut self, now: u32, out: &mut O) {
        if !self.tree_poll(now, out) {
            return;
        }
        let (rate, live_spends) = match self.rate {
            RateMode::Adaptive => {
                let catching_up = self
                    .last_capped_send
                    .is_some_and(|t| elapsed(now, t) < spectate_rate::CATCHUP_RECENT_MS);
                // 同じ観戦者の2つ目の経路は数えない。
                let cap = spectate_rate::total_cap_bps(self.reps().map(|(_, w)| w.ff_max));
                self.throttle.update(now, self.delay, catching_up, cap);
                (self.throttle.scale(cap), false)
            }
            RateMode::Fixed(bps) => (bps, true),
        };
        let burst = spectate_rate::burst_bytes(rate);
        let paused = self.rate == RateMode::Adaptive && self.throttle.paused();
        self.bucket.refill(now, rate, burst);
        for i in 0..SLOT_CAP {
            let Some(w) = self.slots.get(i).and_then(Option::as_ref) else {
                continue;
            };
            // ACKの時刻で見る。JOINは誰でも送り直せるのでJOINが届くだけでは枠を残さない。
            if elapsed(now, w.last_ack_at) >= SILENT_MS {
                self.release(i, now);
                self.counts.silenced += 1;
            } else if !w.acked && elapsed(now, w.born) >= UNACKED_MS {
                self.release(i, now);
                self.counts.unacked_dropped += 1;
            }
        }
        self.measure_poll(now, out);
        // 枠を書き換えながら記録を読むので読むだけの値を枠とは別に借りる。
        let feed = Feed {
            ring: &self.ring,
            head: self.head,
            next: self.next,
            seq: &self.seq,
            session_id: self.session_id,
        };
        let counts = &mut self.counts;
        let relay_form = self.tree.is_relay();
        let mut poll_left = CATCHUP_PACKETS_PER_POLL;
        let start = self.rr;
        let mut served = None;
        // 追いついた観戦者へ先に送る。ほかの観戦者を追いつかせる送信で待たせないため。
        for behind_pass in [false, true] {
            for j in 0..SLOT_CAP {
                let at = (start + j) % SLOT_CAP;
                let Some(w) = self.slots.get_mut(at).and_then(Option::as_mut) else {
                    continue;
                };
                let behind = feed.next.saturating_sub(w.ack) > BEHIND_RECORDS;
                if behind != behind_pass {
                    continue;
                }
                let own = match self.rate {
                    RateMode::Adaptive => {
                        let bps = spectate_rate::watcher_cap_bps(w.ff_max);
                        let b = spectate_rate::burst_bytes(bps);
                        w.cap.refill(now, bps, b);
                        Some((w.cap, b))
                    }
                    RateMode::Fixed(_) => None,
                };
                let mut gate = Gate {
                    capped: behind,
                    paused,
                    poll_left: &mut poll_left,
                    bucket: &mut self.bucket,
                    burst,
                    own,
                    live_spends,
                    held: false,
                    passed: false,
                };
                // 中継役とその子は親から`REJOIN_MS`の間何も届かないと親が途絶えたとみなす。記録がない間も短い間隔で生存確認を送る。
                let heartbeat = if relay_form || w.relay_role {
                    RELAY_HEARTBEAT_MS
                } else {
                    HEARTBEAT_MS
                };
                w.serve(&feed, now, heartbeat, out, counts, &mut gate);
                if let Some((b, _)) = gate.own {
                    w.cap = b;
                }
                if gate.held {
                    counts.deferred += 1;
                }
                if behind && gate.passed {
                    served = Some(at);
                    self.last_capped_send = Some(now);
                }
            }
        }
        // 次の`poll`は追いつかせる送信が最後に届いた観戦者の次の枠から見る。
        // いつも同じ枠から見るとバケットに空きができる周期と重なって同じ観戦者が後回しになり続けることがある。
        if let Some(at) = served {
            self.rr = (at + 1) % SLOT_CAP;
        }
    }
}

/// 記録を送るときに読むホスト側の値。`poll`が枠を書き換えながら使えるように枠とは別に借りる。
struct Feed<'a> {
    ring: &'a [Record],
    head: u32,
    next: u32,
    seq: &'a Seq,
    session_id: u32,
}

impl Feed<'_> {
    fn record_at(&self, idx: u32) -> Option<Record> {
        if idx < self.head || idx >= self.next {
            return None;
        }
        self.ring.get(idx as usize % self.ring.len()).copied()
    }

    /// 番号`first`から`count`個の記録を1通のSTREAMで送る。戻り値は送った長さ（B）。
    /// `count`は`MAX_STREAM_RECORDS`以下。0なら空のSTREAM（生存確認）になる。
    fn send<O: Outlet>(&self, w: &Watching, first: u32, count: u32, out: &mut O) -> usize {
        let mut st = SpectateStream {
            first,
            reset: first == w.base,
            // 最初のACKを受けるまで毎回載せる。最初の1通が失われても次の生存確認で届く。
            cookie: (!w.acked).then_some(w.cookie),
            count: count.min(MAX_STREAM_RECORDS as u32) as u8,
            records: [Record::FILLER; MAX_STREAM_RECORDS],
        };
        for (k, slot) in st
            .records
            .iter_mut()
            .take(usize::from(st.count))
            .enumerate()
        {
            *slot = self
                .record_at(first.saturating_add(k as u32))
                .unwrap_or(Record::FILLER);
        }
        emit_sealed(
            &w.keys,
            Sender::SpectateHost,
            self.seq,
            self.session_id,
            w.addr,
            &Message::SpectateStream(st),
            out,
        )
    }

    /// `due`の記録を再送する。bit k = 番号`w.ack + k`。続いた番号は1通にまとめる（`MAX_STREAM_RECORDS`個まで）。
    /// 上限で止められたらそこでやめる。戻り値は送った記録のビット。
    fn resend<O: Outlet>(
        &self,
        w: &mut Watching,
        due: &Bits512,
        now: u32,
        out: &mut O,
        counts: &mut HostCounts,
        gate: &mut Gate<'_>,
    ) -> Bits512 {
        let mut sent = Bits512::EMPTY;
        let mut from = 0u32;
        while let Some(k) = due.next_set(from) {
            if !gate.open() {
                break;
            }
            let n = due.run_len(k, MAX_STREAM_RECORDS as u32);
            let bytes = self.send(w, w.ack + k, n, out);
            gate.spend(bytes);
            w.mark_resent(k, n, now);
            sent.set_range(k, n);
            counts.packets_sent += 1;
            counts.records_sent += u64::from(n);
            counts.records_resent += u64::from(n);
            counts.resends += 1;
            from = k + n;
        }
        sent
    }
}

impl Watching {
    /// 2回目からの再送の間隔の上限（ms）。往復の見積もりを`RESEND_CAP_MIN_MS`〜`RESEND_MAX_MS`に収めた値。見積もりがなければ`RESEND_CAP_MIN_MS`。
    /// 往復の長い回線では上限も長くなり、まだ届く途中の記録を再送しない。
    fn resend_cap(&self) -> u32 {
        if self.rtt.sampled {
            self.rtt.srtt.clamp(RESEND_CAP_MIN_MS, RESEND_MAX_MS)
        } else {
            RESEND_CAP_MIN_MS
        }
    }

    /// `start`から送り直す。鍵・往復の見積もり・名前はそのまま使う。次の`poll`で`reset`の付いた1通をすぐ送る。
    fn restart(&mut self, start: u32, now: u32) {
        self.ack = start;
        self.base = start;
        self.sent_to = start;
        self.last_send = now.wrapping_sub(HEARTBEAT_MS);
        self.rto_scale = 1;
        self.sack = Bits512::EMPTY;
        self.sent.fill(Sent::NEVER);
        self.rack = None;
        self.ack_moved_at = now;
    }

    /// 新しい記録を送り、再送の時刻が来た記録を再送する。どちらもなければ`heartbeat` msごとに生存確認を送る。
    fn serve<O: Outlet>(
        &mut self,
        feed: &Feed<'_>,
        now: u32,
        heartbeat: u32,
        out: &mut O,
        counts: &mut HostCounts,
        gate: &mut Gate<'_>,
    ) {
        let end = feed.next.min(self.ack.saturating_add(SEND_WINDOW));
        if gate.paused {
            // 止めている間も生存確認だけは送る。何も届かないと観戦者はホストが途絶えたとみなして抜けてしまう。
            if self.sent_to < end || self.ack < self.sent_to {
                gate.held = true;
            }
            if elapsed(now, self.last_send) >= heartbeat {
                let bytes = feed.send(self, self.ack, 0, out);
                gate.spend(bytes);
                counts.packets_sent += 1;
                counts.heartbeats += 1;
                self.last_send = now;
            }
            return;
        }
        // 1回もACKを返していない枠へは記録の最初の1通と生存確認だけを送る。JOINの送信元が本物か分からないため。
        let unacked = !self.acked;
        if unacked && self.sent_to > self.base {
            if elapsed(now, self.last_send) >= heartbeat.min(RESEND_INIT_MS) {
                let bytes = feed.send(self, self.ack, 0, out);
                gate.spend(bytes);
                counts.packets_sent += 1;
                counts.heartbeats += 1;
                self.last_send = now;
            }
            return;
        }
        let mut sent_new = false;
        while self.sent_to < end && gate.open() {
            let at = self.sent_to;
            let n = (end - at).min(MAX_STREAM_RECORDS as u32);
            let bytes = feed.send(self, at, n, out);
            gate.spend(bytes);
            self.mark_sent(at, n, now);
            counts.packets_sent += 1;
            counts.records_sent += u64::from(n);
            self.sent_to = at + n;
            sent_new = true;
            if unacked {
                break;
            }
        }
        if sent_new {
            self.last_send = now;
        }
        if self.ack < self.sent_to {
            self.resend_due(feed, now, out, counts, gate);
        } else if elapsed(now, self.last_send) >= heartbeat {
            // 送るものがないので生存確認を送る。
            let bytes = feed.send(self, self.ack, 0, out);
            gate.spend(bytes);
            counts.packets_sent += 1;
            counts.heartbeats += 1;
            self.last_send = now;
        }
    }

    /// このACKで初めて届いたと分かった記録を調べ、往復のサンプルを1つ取って`rack`を進める。`old_ack`と`old_sack`はACKを反映する前の値。
    /// サンプルは1回しか送っていない記録のうち最も前に送ったものから取る。次の記録からは取らない:
    /// - 再送した記録: どの送信が届いたのか分からないため（Karnのアルゴリズム）
    /// - 前のACKの時点で、より後ろの記録が届いていた記録: 観戦者が`ack`を止めていたか順序が入れ替わったかで、往復より長い時間になるため
    fn sample_new(&mut self, old_ack: u32, old_sack: &Bits512, now: u32) {
        let top = self.sent_to.min(old_ack.saturating_add(SEND_WINDOW));
        // 前のACKで届いていた最も後ろの番号の次。これより前の記録はサンプルに使わない。
        let frontier = old_sack.highest().map_or(old_ack, |h| old_ack + 2 + h);
        // 下のbit kは番号`old_ack + k`を指す。
        // `was` = 前のACKで届いていた記録、`is` = 今届いている記録、`new` = このACKで初めて届いたと分かった記録。
        let mut was = *old_sack;
        was.shl(1);
        let moved = self.ack.saturating_sub(old_ack);
        let mut is = self.sack;
        is.shl(moved.saturating_add(1));
        let is = is.or(&Bits512::low(moved));
        let new = is
            .andn(&was)
            .and(&Bits512::low(top.saturating_sub(old_ack)));
        let mut oldest: Option<u32> = None;
        let mut from = 0u32;
        while let Some(k) = new.next_set(from) {
            from = k + 1;
            let idx = old_ack + k;
            if let Some(sent) = self.sent.get(Sent::index(idx)).copied()
                && sent.times == 1
            {
                let age = elapsed(now, sent.at);
                if idx >= frontier {
                    oldest = Some(oldest.map_or(age, |o| o.max(age)));
                }
                if self
                    .rack
                    .is_none_or(|r| sent_before(r.at, r.idx, sent.at, idx))
                {
                    self.rack = Some(Rack {
                        at: sent.at,
                        idx,
                        rtt: age,
                    });
                }
            }
        }
        if let Some(age) = oldest {
            self.rtt.sample(age);
            self.rto_scale = 1;
            self.sampled_at = Some(now);
        }
    }

    fn mark_sent(&mut self, first: u32, n: u32, now: u32) {
        for q in first..first + n {
            if let Some(sent) = self.sent.get_mut(Sent::index(q)) {
                *sent = Sent { at: now, times: 1 };
            }
        }
    }

    fn mark_resent(&mut self, k: u32, n: u32, now: u32) {
        for q in k..k + n {
            if let Some(sent) = self.sent.get_mut(Sent::index(self.ack + q)) {
                sent.at = now;
                sent.times = sent.times.saturating_add(1);
            }
        }
    }

    /// 届いていない記録のうち次のどちらかに当たるものを再送する。
    /// - 最後に送ってから再送の間隔が過ぎた。間隔は1回目が`rto` × `rto_scale`、2回目からは`rto` × 2^(送った回数 − 1)で上限が`resend_cap`
    /// - 後から送った記録が先に届いていて（`rack`）、その記録にかかった時間に順序の入れ替わりを見込む幅（`reorder`）を足した時間が過ぎた
    fn resend_due<O: Outlet>(
        &mut self,
        feed: &Feed<'_>,
        now: u32,
        out: &mut O,
        counts: &mut HostCounts,
        gate: &mut Gate<'_>,
    ) {
        // 何も送れないなら、最大512ビットのウィンドウを調べずに戻る。
        if !gate.is_open() {
            return;
        }
        let span = self.sent_to.saturating_sub(self.ack).min(SEND_WINDOW);
        // bit k = 番号`ack + k`。`sack`は`ack`の次の番号から始まるので1つずらす。bit 0（`ack`の番号）は届いていないものとして扱う。
        let mut received = self.sack;
        received.shl(1);
        let missing = Bits512::low(span).andn(&received);
        let rto = self.rtt.rto();
        let cap = self.resend_cap();
        let reorder = (4 * self.rtt.var).max(2 * ACK_TICK_MS);
        // 次のときは先頭の1通ぶんの記録だけを見て、先頭の記録の間隔が過ぎたらまとめて再送する。
        // - `cap`と`rto`の長い方の間、観戦者から何も届いていない: 応答のない相手へ続けて送らないため
        // - 往復のサンプルがまだない: 往復が`RESEND_INIT_MS`より長い回線で、入った直後に送ったウィンドウの全部を再送しないため
        let quiet = elapsed(now, self.last_heard) >= cap.max(rto) || !self.rtt.sampled;
        let scan = if quiet {
            missing.and(&FIRST_PACKET)
        } else {
            missing
        };
        let (mut due, mut fresh, mut fast) = (Bits512::EMPTY, Bits512::EMPTY, Bits512::EMPTY);
        let mut from = 0u32;
        while let Some(k) = scan.next_set(from) {
            from = k + 1;
            let idx = self.ack + k;
            let sent = self
                .sent
                .get(Sent::index(idx))
                .copied()
                .unwrap_or(Sent::NEVER);
            let tries = u32::from(sent.times).max(1);
            // 1回目は倍率を掛ける。見積もりが短すぎても往復より長く待てるようになってサンプルが取れる。
            // 2回目からは送るたびに2倍にする。応答のない観戦者へ続けて送らないため。
            let timeout = if tries == 1 {
                rto.saturating_mul(self.rto_scale).min(RESEND_MAX_MS)
            } else {
                rto.saturating_mul(1 << (tries - 1).min(8)).min(cap)
            };
            let waited = elapsed(now, sent.at);
            // `ack`の番号の記録は届いていても観戦者が`ack`を止めていることがある。そのため`ack`がこの番号に来てからの時間も見る。
            // 観戦者が記録を使い続けていれば`ack`は1表示ごとに進むのでこの時間は短いまま。
            let stuck = if k == 0 {
                elapsed(now, self.ack_moved_at)
            } else {
                u32::MAX
            };
            if waited.min(stuck) >= timeout {
                due.set(k);
                if tries == 1 {
                    fresh.set(k);
                }
            } else if stuck >= 2 * ACK_TICK_MS
                && self.rack.is_some_and(|r| {
                    sent_before(sent.at, idx, r.at, r.idx)
                        && waited >= r.rtt.saturating_add(reorder)
                })
            {
                due.set(k);
                fast.set(k);
            }
        }
        if quiet {
            // 先頭の記録の間隔が過ぎていなければ何も送らない。
            due = if due.get(0) { scan } else { Bits512::EMPTY };
            fresh = fresh.and(&due);
            fast = fast.and(&due);
        }
        if due.is_empty() {
            return;
        }
        let sent = feed.resend(self, &due, now, out, counts, gate);
        if sent.is_empty() {
            return;
        }
        self.last_send = now;
        counts.records_fast += u64::from(sent.and(&fast).count_ones());
        // 往復のサンプルが取れない間に1回目の間隔が過ぎたら、見積もりが短すぎるとみなして倍率を上げる。
        // サンプルが取れている間ならただのパケットロスなので上げない。上げるとウィンドウの最後の1通が失われたときの回復が遅れる。
        if !fresh.and(&sent).is_empty() && self.sampled_at.is_none_or(|t| elapsed(now, t) >= rto) {
            self.rto_scale = self.rto_scale.saturating_mul(2).min(RTO_SCALE_MAX);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// サイドごとのフィールドは各サイドのSELECTのまま。共通のフィールドは両方とも`Agreed`の値。
    #[test]
    fn select_records_take_side_fields_from_each_and_shared_fields_from_agreed() {
        // 全部のフィールドを違う値にする（取り違えると落ちる）。
        let sel = |n: u8| Select {
            match_no: u16::from(n) + 1,
            chara: n + 2,
            color: n + 3,
            life: n + 4,
            charge: n + 5,
            map: n + 6,
            difficulty: n + 7,
            cpu_1p: n + 8,
            cpu_2p: n + 9,
            background: n + 10,
            rng_seed: u16::from(n) + 11,
            option_digest: u32::from(n) + 12,
        };
        let (own, peer) = (sel(20), sel(60));
        let agreed = Agreed {
            peer,
            map: 101,
            difficulty: 102,
            cpu_1p: 103,
            cpu_2p: 104,
            background: 105,
            rng_seed: 106,
            mismatch: Default::default(),
        };
        let want = |s: Select| Select {
            map: 101,
            difficulty: 102,
            cpu_1p: 103,
            cpu_2p: 104,
            background: 105,
            rng_seed: 106,
            ..s
        };
        for (own_seat, p1, p2) in [(Seat::P1, own, peer), (Seat::P2, peer, own)] {
            assert_eq!(
                select_records(own_seat, own, &agreed),
                [
                    Record::Select {
                        seat: Seat::P1,
                        sel: want(p1),
                    },
                    Record::Select {
                        seat: Seat::P2,
                        sel: want(p2),
                    },
                ],
                "{own_seat:?}"
            );
        }
    }

    /// 観戦者の枠（`Copy`）は受信スレッドのスタックでも作られる。表を足して5 KBを越えたら（20枠で100 KB）枠の持ち方を見直す。
    #[test]
    fn a_watching_slot_stays_under_5kb() {
        let n = std::mem::size_of::<Watching>();
        assert!(n > SEND_WINDOW as usize * 8, "送りの表より小さい: {n}");
        assert!(n <= 5_000, "観戦者の枠が {n} B");
    }
}
