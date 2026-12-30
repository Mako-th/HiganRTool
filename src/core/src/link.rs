//! 相手1人との接続を管理する。受信したパケットを担当のステートマシンへ渡し、返答と再送を相手へ送る。
//! DLLとpeer_sim（検査用の偽の対戦相手）の両方が使う。
//!
//! 担当の分け方:
//! - `handshake.rs`・`host_pick.rs`: 接続の手順（HELLO・HELLO_ACK・AGREE）とホストの決め方（PROBE）
//! - `liveness.rs`: 生存確認（PING・PONG）と終わりの通知（BYE）
//! - `match_gate.rs`: 対戦の成立（READY）
//! - `selection.rs`: 難易度・キャラ・マップの選択
//! - `lockstep.rs`・`rollback.rs`: マッチの入力の交換（INPUT）
//! - `check.rs`: 2台の状態の比較（CHECK）
//!
//! 使い方:
//! 1. `Link::new`で作り、最初の`poll`の前に`set_mode`などで設定する
//! 2. 受信するたびに`on_datagram`を呼ぶ。`poll`は1〜4 msごとに呼ぶ。フレームの外でも呼ぶ
//! 3. どちらを呼んだ後にも`connected`を見る。どちらの中でも接続が決まりうる
//! 4. 接続した後は`Connected`のメソッドを使う。選択に入る時期（`enter_selection`）・次のマッチへ進める時期（`begin_seg`）・CHECKの値は呼び手が決める
//!
//! HELLO・HELLO_ACK・PROBEにはHMACのタグを付ける。ほかのパケットは使い捨ての鍵で暗号化する。
//! ゲームのスレッドで呼ぶのでヒープもパニックしうる添字もunwrapも使わない。送るバイト列はスタックの`[u8; MAX_DATAGRAM]`に作る。

use std::net::SocketAddr;

use crate::auth::{AuthKey, Secret};
use crate::candidate::{
    CandKind, Candidate, Candidates, LearnError, Paths, canonical_endpoint, kind_of, same_endpoint,
};
use crate::check::{CheckLog, CheckResult, CheckRule};
use crate::handshake::{self, Established, FailReason, Handshake, ModeWish, Restart};
use crate::liveness;
use crate::liveness::Liveness;
use crate::lockstep::{self, Applied, CaptureError, LatError, Lockstep, RecvOutcome, Role};
use crate::match_gate::Gate;
use crate::pong::PongResponder;
use crate::rollback::{self, After, Rollback, Window};
use crate::rtt_probe::{DelayProbe, DelaySnapshot, EchoClock};
use crate::seal::{DirKeys, Ephemeral, KeySeed, Opener, PUBLIC_LEN, Sealer, Sender, Seq};
use crate::selection::{FrameOut, PeerCursor, Press, Selection};
use crate::wire::{
    self, ByeReason, Check, Datagram, DecodeError, FormatValue, HostState, Input, MAX_DATAGRAM,
    MAX_WORDS, Message, Mode, Seat, Select,
};

/// 候補アドレスの種類の数。種類ごとに数える配列の長さに使う。
/// 並びは`kind_slot`が決める。0 = 同じPCの中、1 = 家の中、2 = 外側のIPv4、3 = IPv6。
pub const KIND_SLOTS: usize = 4;

pub fn kind_slot(k: CandKind) -> usize {
    match k {
        CandKind::Loopback => 0,
        CandKind::Host => 1,
        CandKind::External => 2,
        CandKind::Ipv6 => 3,
    }
}

pub trait Outlet {
    fn send(&mut self, to: SocketAddr, bytes: &[u8]);
}

/// 送信に使う鍵と通し番号。
/// `Clone`を実装しない。コピーが同じ通し番号で送ると暗号化のnonceが重なるため。
#[derive(Debug)]
struct Tx {
    session_id: u32,
    key: AuthKey,
    /// 送信用の暗号化の鍵。相手との鍵交換が済むまでNone。
    seal: Option<Sealer>,
    /// 暗号化に使う通し番号。接続の途中で0に戻してはいけないので、接続したら`Tx`ごと`Connected`へ移す。接続の手順の返答もそこから送る。
    seq: Seq,
    /// 暗号化が必要なのに送れなかったパケットの数（鍵が決まる前か通し番号を使い切った後）。正常な手順では起きない。
    unsent: u64,
}

fn live_tx<'a>(tx: &'a mut Tx, conn: &'a mut Option<Connected>) -> &'a mut Tx {
    match conn {
        Some(c) => &mut c.tx,
        None => tx,
    }
}

impl Tx {
    fn send<O: Outlet>(&mut self, to: SocketAddr, msg: &Message, out: &mut O) -> bool {
        let mut buf = [0u8; MAX_DATAGRAM];
        let n = if wire::is_signed(msg) {
            wire::encode(&self.key, self.session_id, msg, &mut buf)
        } else {
            match self
                .seal
                .as_ref()
                .and_then(|s| wire::seal(s, &self.seq, self.session_id, msg, &mut buf))
            {
                Some(n) => n,
                None => {
                    self.unsent = self.unsent.saturating_add(1);
                    return false;
                }
            }
        };
        out.send(to, buf.get(..n).unwrap_or(&[]));
        true
    }
}

/// 相手との鍵交換で作った鍵。送る向きと受ける向きで別の鍵を使う。
#[derive(Debug, Clone, Copy)]
struct Keys {
    /// 鍵を作ったときの相手の（role_nonce, 公開鍵）。`Handshake::peer_key`と違えば相手が替わったので作り直す。
    peer: (u64, [u8; PUBLIC_LEN]),
    dir: DirKeys,
    open: Opener,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub handshake: handshake::Config,
    /// 接続の秘密の乱数。接続を始める側が生成して接続コードで渡す。
    pub secret: Secret,
    /// 相手の候補アドレス（優先の順）。ほかのアドレスから届いたパケットは捨てる。接続前だけは例外がある（`on_handshake_packet`の「学んだ候補」）。
    pub peers: Candidates,
    /// 使い捨ての鍵の種。呼び手がOSの乱数で作り、`Link`を作るたびに新しくする。
    /// 使い回すとnonceが重なりうる。通し番号は`Link`ごとに0から数えるので相手とsession_idも同じなら鍵と番号の両方が同じになるため。
    pub key_seed: KeySeed,
}

impl Config {
    pub fn single(
        handshake: handshake::Config,
        secret: Secret,
        peer: SocketAddr,
        key_seed: KeySeed,
    ) -> Config {
        Config {
            handshake,
            secret,
            peers: Candidates::from_addrs(&[peer]).unwrap_or_default(),
            key_seed,
        }
    }
}

/// 受信したパケットの数え分け（ログ用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecvCounts {
    pub datagrams_in: u64,
    /// STUNの応答。処理するのは呼び手。
    pub stun: u64,
    /// 候補にない送信元から届いて捨てた数。`learn_refused`を含む。
    pub foreign: u64,
    /// 候補にない送信元を学んだ候補に追加した数。
    pub learned: u64,
    /// 学んだ候補が上限（`candidate::MAX_LEARNED`）に達していたので追加しなかった数。
    pub learn_refused: u64,
    pub last_foreign: Option<SocketAddr>,
    /// タグが合わなかった数。暗号化したパケットを復号できなかった分も含む。
    pub bad_tag: u64,
    /// 鍵交換が済む前に届いたので復号せずに捨てた数（相手のHELLOより先に届いたAGREEなど）。
    pub before_keys: u64,
    /// 相手の公開鍵が弱い点（共有の値が0になる）だったので鍵を作らなかった回数。秘密の乱数を知る相手の壊れた実装でしか起きない（`seal.rs`）。
    pub weak_key: u64,
    /// タグは合ったが中身を読めなかった数。HGRTでもSTUNでもないパケットも含む。バージョン違いは`other_version`に数える。
    pub decode_errors: u64,
    /// タグは合ったがプロトコルのバージョン（`wire::PROTO_VER`）が違った数。接続前に候補から届いたらその1通で接続の手順をやめる。
    pub other_version: u64,
    /// session_idが違った数（前の接続の遅れたパケットなど）。
    pub wrong_session: u64,
    /// 自分が送ったHELLO / HELLO_ACKが返ってきた数。
    pub self_bounce: u64,
    /// 接続前に届いた接続の手順以外のパケットの数。ゲストが先に接続してMENUを送ってきた場合も入る。捨ててよい。
    pub before_established: u64,
    /// 同じmsに同じ宛先へ同じ返答（HELLO_ACK・AGREEの返答）を出しかけたので省いた数。
    pub reply_folded: u64,
    /// 送ったPROBEの列（続けて送る`host_pick::PROBE_COUNT`通）の数。相手のHELLOやHELLO_ACKを受けたときに送るのでここで数える。
    pub probe_trains: u32,
    /// 上限（`host_pick::MAX_PROBE_TRAINS`）に達していたので送らなかったPROBEの列の数。
    pub probe_trains_refused: u32,
    /// 接続した後に届いたPROBEの数。タグを検証せずに捨てる。
    pub late_probes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConnCounts {
    pub input_accepted: u64,
    pub input_prev_seg: u64,
    /// 前のマッチのINPUTを受けたので前のマッチの最後のINPUTを送り返した数。
    pub input_prev_replies: u64,
    pub input_other_seg: u64,
    /// そのほかの理由で捨てたINPUTの数（`RecvOutcome`）。下の2つを含む。
    pub input_rejected: u64,
    /// ホストが捨てたINPUTのうちframe 0の切替が載っていた数（`RecvOutcome::GuestLat`）。ゲストの要求のframeは1以上なので取り決めに反している。
    pub input_guest_lat: u64,
    /// ディレイの切替の値が取り決めに合わなかった数（`RecvOutcome::BadLat`）。
    pub input_bad_lat: u64,
    /// 自分の入力を取るときにリングが満杯だった回数（`CaptureError::Full`）。
    pub capture_full: u64,
    /// CHECKが一致した回数。自分の値を記録したときに一致した分と相手の値を受けたときに一致した分の合計。
    pub check_matches: u32,
    /// 受信スレッドがもうPONGを返していたのでここでは返さなかったPINGの数（`pong.rs`）。
    pub pong_by_receiver: u64,
    /// ホストが送ったHOST_STATEの数。
    pub host_state_sent: u64,
    /// ゲストが受け入れたHOST_STATEの数。
    pub host_state_rx: u64,
    /// 捨てたHOST_STATEの数。ゲストでは最新のものと同じか古いもの。ホストでは受けたもの全部（正常な手順では起きない）。
    pub host_state_stale: u64,
}

/// 接続の手順を作り直した回数と最後の作り直しの（やめた理由, 作り直し方）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Restarts {
    pub count: u32,
    pub last: Option<(FailReason, Restart)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recv {
    /// 呼び手がすることはない。
    Nothing,
    /// INPUTを受け入れた。フレーム`base`から`words`個の入力ワードが届いた。`frame`は相手の本物の入力を次に使うフレーム。
    Input {
        seg: u16,
        base: u32,
        words: u32,
        frame: u32,
    },
    /// 相手のCHECKが自分の値と違う。呼び手はBYE(ズレ検出)で終える。
    Desync { local: Check, remote: Check },
    /// 次のマッチのINPUTが届いた。相手は今のマッチを出て次のマッチを始めている（再戦など）。INPUTの中身は捨てる。DLLは使わない。
    NextSeg { seg: u16 },
    /// 自分が選択の外にいる間に自分と同じstepのMENUが届いた。相手は次の選択に入っている。DLLは使わない。
    PeerSelecting,
}

/// 選択を出るかどうか。`selection_frame`に渡す`apply`がゲームへ書き込んだ後に返す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelExit {
    Stay,
    /// 選択を出る（難易度の画面でキャンセルを押してタイトルへ戻るときなど）。
    Leave,
    /// マップが決まったので選択を出る。中身は自分のSELECT。
    Decided(Select),
}

/// 接続後の状態。接続したときに`Link`が作る。
/// `Clone`を実装しない。コピーが同じ通し番号で送ると暗号化のnonceが重なるため。
#[derive(Debug)]
pub struct Connected {
    /// 接続したときに`Link`から移した送信の部品。接続後は`Link`もこれで送る（`live_tx`）。
    tx: Tx,
    /// 接続したときに決まった送信先。`Connected`からの送信は全部ここへ送る。
    path: SocketAddr,
    est: Established,
    sel: Selection,
    ls: Lockstep,
    /// rollbackの入力の交換。両者がrollbackに対応しているときだけSome。
    /// delay方式で始まっても作る。キャラセレクトのTabで同期方式を切り替えられるようにするため。
    /// 今のマッチのINPUTを扱うのは`ls`と`rb`のうち今の同期方式の側だけ。使っていない側にも`begin_seg`は呼ぶ。
    rb: Option<Rollback>,
    /// 今の同期方式。接続したときは`est.mode`と同じで`switch_format`が変える。`est.mode`は接続したときの値のまま。
    mode: Mode,
    /// 前のマッチの同期方式（`begin_seg`が呼ばれた時点の`mode`）。
    /// 前のマッチの最後の入力を待っている相手へは、その入力を持っている側（`ls`か`rb`）が返す。同期方式を切り替えた直後は今の側と違う。
    prev_owner: Mode,
    fmt: FormatStats,
    chk: CheckLog,
    live: Liveness,
    /// INPUTに載せる時刻（`echo`）とINPUTとPONGから測った往復の要約（`delay`）。往復が延びたら観戦者への送信を遅くする（`spectate_rate`）。
    echo: EchoClock,
    delay: DelayProbe,
    /// 最後にINPUTを送った時刻（ms）。待っている間の再送の間隔を測る。
    last_input_send: u32,
    counts: ConnCounts,
    /// 対戦の成立（READY）を待つゲート。`Link::set_match_gate`で有効にしたときだけSome。Noneなら接続と同時に成立したとみなす。
    gate: Option<Gate>,
    /// ホスト: 最後に送ったHOST_STATE。まだ送っていなければNone。
    hs_tx: Option<HostStateTx>,
    /// ゲスト: 受けた最新のHOST_STATE。まだ受けていなければNone。
    hs_rx: Option<HostState>,
}

/// `FormatStats::log`に残す切替の数。
pub const FORMAT_LOG: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatRec {
    /// 切り替えた後に始まるマッチの番号。
    pub seg: u16,
    /// 切り替えた後の同期方式・ディレイ・autoかどうか（STEPのvalue）。
    pub value: FormatValue,
    pub from: Mode,
    /// 相手が求めた切替かどうか。ホストではゲストの要求で切り替えたらtrue。ゲストでは自分が要求していないのに切り替わったらtrue。
    pub by_peer: bool,
}

impl FormatRec {
    const EMPTY: FormatRec = FormatRec {
        seg: 0,
        value: FormatValue {
            mode: Mode::Delay,
            delay: 0,
            auto: false,
        },
        from: Mode::Delay,
        by_peer: false,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatStats {
    /// 切替を適用した数。同期方式は同じままディレイとautoだけ設定し直した分も含む。
    pub applied: u32,
    /// 同期方式が実際に変わった数。
    pub changed: u32,
    /// どちらかがrollbackに対応していないのに切替のSTEPが来たので断った数。
    pub refused: u32,
    /// 最近の切替のリングバッファ。次に書く位置は`applied % FORMAT_LOG`。
    pub log: [FormatRec; FORMAT_LOG],
}

impl FormatStats {
    const NEW: FormatStats = FormatStats {
        applied: 0,
        changed: 0,
        refused: 0,
        log: [FormatRec::EMPTY; FORMAT_LOG],
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatSwitch {
    /// 同期方式が`from`から`to`に変わった。ディレイとautoも設定し直した。
    Changed { from: Mode, to: Mode },
    /// 同期方式は同じ。ディレイとautoだけ設定し直した。
    Reset,
    /// どちらかがrollbackに対応していないので断った。何も変えていない。
    Refused,
}

/// ホストが最後に送ったHOST_STATE。値が変わったかどうかと再送の時刻を見るのに使う。
#[derive(Debug, Clone, Copy)]
struct HostStateTx {
    seq: u16,
    sent_ms: u32,
    mode: Mode,
    delay: u8,
    auto: bool,
}

/// HOST_STATEの再送の間隔（ms）。値が変わったときはすぐ送る。
/// 受け取りの確認はしない。届かなかったときも後から接続した相手にも次の再送で最新の値が伝わる。
pub const HOST_STATE_EVERY_MS: u32 = 1_000;

/// 相手1人との接続。`Connected`と同じ理由で`Clone`を実装しない。
#[derive(Debug)]
pub struct Link {
    session_id: u32,
    /// 自分のrole_nonce。自分が送ったパケットが返ってきたかどうかを見分ける。
    own_nonce: u64,
    key: AuthKey,
    /// 使い捨ての鍵。`Link`がある間は変えない。
    eph: Ephemeral,
    /// 相手との鍵交換で作った鍵。相手のHELLOで役割が決まるまでNone。
    keys: Option<Keys>,
    tx: Tx,
    paths: Paths,
    /// 今の相手のHELLOが届いた送信元。経路が決まる前のAGREEとPROBE_RESULTの宛先に使う。
    hello_from: Option<SocketAddr>,
    hs: Handshake,
    conn: Option<Connected>,
    recv: RecvCounts,
    /// `Link::new`の時刻。`retry_ms`はここから数える。
    started: u32,
    /// 時間切れになった接続の手順を作り直し続ける長さ（ms）。0なら作り直さない。
    retry_ms: u32,
    restarts: Restarts,
    /// 接続したときに作る`CheckLog`の比べ方。
    check_rule: CheckRule,
    /// 最後に送った接続の手順の返答（時刻のms, 宛先, 中身）。同じmsに同じ返答を重ねないために持つ。
    last_reply: Option<(u32, SocketAddr, Message)>,
    /// rollbackで予測を先へ進める上限R。相手には送らない自分だけの設定。
    ahead: u8,
    /// rollbackの時刻合わせを使うかどうか。相手には送らない自分だけの設定。
    time_sync: bool,
    /// 接続後にREADYで対戦の成立を待つかどうか。相手には送らない自分だけの設定。
    match_gate: bool,
    /// 送ったHELLOの数。宛先の候補の種類（`kind_slot`）ごと。「1通も送っていない」と「送ったが届かない」をログで見分けるため。
    hello_sent: [u32; KIND_SLOTS],
    /// 学んだ候補へ送ったHELLOの数。`hello_sent`に混ぜると接続コードの候補へ送れたかどうかが分からなくなる。
    hello_sent_learned: u32,
    /// 候補にも学んだ候補にもない送信元へ返したHELLOの数（`answer_unlisted`）。
    hello_sent_unlisted: u32,
    /// 候補にも学んだ候補にもない送信元へ送ったPROBEの列（宛先, そのときの相手）。
    /// `Link`がある間に1列だけ送る。接続の手順を作り直しても消さない。
    unlisted_train: Option<(SocketAddr, (u64, [u8; PUBLIC_LEN]))>,
}

fn cur_rb(rb: &Option<Rollback>, mode: Mode) -> Option<&Rollback> {
    rb.as_ref().filter(|_| mode == Mode::Rollback)
}

fn cur_rb_mut(rb: &mut Option<Rollback>, mode: Mode) -> Option<&mut Rollback> {
    rb.as_mut().filter(|_| mode == Mode::Rollback)
}

fn is_handshake(msg: &Message) -> bool {
    matches!(
        msg,
        Message::Hello(_)
            | Message::HelloAck { .. }
            | Message::Agree { .. }
            | Message::ProbeResult { .. }
    )
}

impl Link {
    pub fn new(cfg: Config, now: u32) -> Self {
        let key = AuthKey::derive(&cfg.secret, cfg.handshake.session_id);
        let eph = Ephemeral::from_seed(&cfg.key_seed);
        let mut hs = Handshake::new(cfg.handshake, now);
        hs.set_public(eph.public());
        Self {
            session_id: cfg.handshake.session_id,
            own_nonce: cfg.handshake.role_nonce,
            tx: Tx {
                session_id: cfg.handshake.session_id,
                key: key.clone(),
                seal: None,
                seq: Seq::new(),
                unsent: 0,
            },
            key,
            eph,
            keys: None,
            paths: Paths::new(cfg.peers),
            hello_from: None,
            hs,
            conn: None,
            recv: RecvCounts::default(),
            started: now,
            retry_ms: 0,
            restarts: Restarts::default(),
            check_rule: CheckRule::All,
            last_reply: None,
            ahead: rollback::DEFAULT_AHEAD,
            time_sync: true,
            match_gate: false,
            hello_sent: [0; KIND_SLOTS],
            hello_sent_learned: 0,
            hello_sent_unlisted: 0,
            unlisted_train: None,
        }
    }

    /// 送ったHELLOの数。宛先の候補の種類（`kind_slot`）ごと。学んだ候補へ送った分は含まない。
    pub fn hello_sent(&self) -> [u32; KIND_SLOTS] {
        self.hello_sent
    }

    pub fn hello_sent_learned(&self) -> u32 {
        self.hello_sent_learned
    }

    pub fn hello_sent_unlisted(&self) -> u32 {
        self.hello_sent_unlisted
    }

    pub fn path_is_learned(&self) -> bool {
        self.paths.chosen_is_learned()
    }

    /// 接続コードの候補の数。種類（`kind_slot`）ごと。候補がないまま相手を待っている間は全部0。
    pub fn peer_candidate_counts(&self) -> [u32; KIND_SLOTS] {
        let mut n = [0u32; KIND_SLOTS];
        for c in self.paths.candidates().as_slice() {
            if let Some(x) = n.get_mut(kind_slot(c.kind)) {
                *x = x.saturating_add(1);
            }
        }
        n
    }

    fn count_hello(&mut self, kind: CandKind) {
        if let Some(x) = self.hello_sent.get_mut(kind_slot(kind)) {
            *x = x.saturating_add(1);
        }
    }

    /// 接続した後に両者のREADYが揃うまで対戦を成立させないかどうか。接続前に呼ぶ。`code_side = game`の実行だけが使う。
    /// 呼ばなければ接続と同時に成立したとみなし、READYを1通も送らない。
    pub fn set_match_gate(&mut self, on: bool) {
        self.match_gate = on;
    }

    pub fn set_time_sync(&mut self, on: bool) {
        self.time_sync = on;
    }

    pub fn set_mode(&mut self, wish: ModeWish, ahead: u8) {
        self.hs.set_wish(wish);
        self.ahead = ahead.clamp(rollback::MIN_AHEAD, rollback::MAX_AHEAD);
    }

    pub fn set_seat_ask(&mut self, ask: crate::seat_pick::SeatAsk) {
        self.hs.set_seat_ask(ask);
    }

    /// 自分がrollbackに対応しているかどうか。HELLOで相手へ送る（+3のbit1）。最初の`poll`の前に呼ぶ。呼ばなければ「対応している」になる。
    /// 両者が対応しているときだけキャラセレクトのTabで同期方式を切り替えられる。
    pub fn set_can_rollback(&mut self, can: bool) {
        self.hs.set_can_rollback(can);
    }

    /// 自分が観戦を許可するかどうか（`[spectate] enable = 1`）。HELLOで相手へ送る（+3のbit2）。最初の`poll`の前に呼ぶ。呼ばなければ「許可しない」になる。
    /// 両者とも許可したかどうかは接続後の`Established::may_list`で分かる。
    pub fn set_listable(&mut self, on: bool) {
        self.hs.set_listable(on);
    }

    pub fn seat_ask(&self) -> crate::seat_pick::SeatAsk {
        self.hs.seat_ask()
    }

    /// ホストの決め方（`host_pick.rs`）の設定。最初の`poll`の前に呼ぶ。
    /// 呼ばなければ使わない。そのときはrole_nonceの大きい側がホストになる。
    pub fn set_host_pick(&mut self, p: Option<crate::host_pick::Setup>) {
        self.hs.set_host_pick(p);
    }

    /// 接続の手順が時間切れになっても`Link::new`から`window_ms`の間は作り直して待ち続ける。0（既定）なら作り直さない。
    pub fn set_retry_window(&mut self, window_ms: u32) {
        self.retry_ms = window_ms;
    }

    pub fn restarts(&self) -> Restarts {
        self.restarts
    }

    /// 接続したときに作る`CheckLog`の比べ方。接続後に呼んでも効かない。
    pub fn set_check_rule(&mut self, rule: CheckRule) {
        self.check_rule = rule;
    }

    fn maybe_restart(&mut self, now: u32) {
        if self.retry_ms == 0 || self.conn.is_some() {
            return;
        }
        let handshake::State::Failed(why) = self.hs.expire(now) else {
            return;
        };
        // 候補がなければまだ相手を待っているだけなので期限を付けない。
        if !self.paths.candidates().is_empty() && now.wrapping_sub(self.started) >= self.retry_ms {
            return;
        }
        let Some(kind) = self.hs.restart(now) else {
            return;
        };
        if kind == Restart::Fresh {
            // 経路も選び直す。相手が接続をやり直して別のポートから来ることがあるため。
            self.paths = Paths::new(*self.paths.candidates());
            self.hello_from = None;
            // 手順が相手を忘れたので鍵も捨てる。次のHELLOの公開鍵で作り直す。自分の秘密鍵と通し番号は変えない。
            self.refresh_keys();
        } else {
            self.paths.unchoose_learned();
            if self
                .hello_from
                .is_some_and(|h| self.paths.learned().contains(h))
            {
                self.hello_from = None;
            }
        }
        // 候補がなければ相手を待っているだけなので接続の失敗に数えない。
        if !self.paths.candidates().is_empty() {
            self.restarts.count = self.restarts.count.saturating_add(1);
            self.restarts.last = Some((why, kind));
        }
    }

    /// 今の相手に合わせて鍵を作る。相手が替わったら作り直し、手順が相手を忘れていたら捨てる。
    fn refresh_keys(&mut self) {
        // 接続後は鍵を替えない。`Connected`へ移した送信の部品がこの鍵を使っている。
        if self.conn.is_some() {
            return;
        }
        let want = self.hs.peer_key();
        if self.keys.map(|k| k.peer) == want {
            return;
        }
        self.keys = want.and_then(|(nonce, public)| {
            // 両者で同じ並びになるようにrole_nonceの大きい側を「前」にする。同じnonceなら手順が先にやめている（`FailReason::SameNonce`）。
            let first = self.own_nonce > nonce;
            let made = self
                .eph
                .dir_keys(&public, first, self.session_id, &self.key);
            if made.is_none() {
                self.recv.weak_key = self.recv.weak_key.saturating_add(1);
            }
            made.map(|dir| Keys {
                peer: (nonce, public),
                dir,
                open: dir.opener(),
            })
        });
        self.tx.seal = self.keys.map(|k| k.dir.sealer(Sender::Link));
        #[cfg(test)]
        if let Some(k) = self.keys {
            tests::remember_keys(k.dir);
        }
    }

    pub fn public_key(&self) -> [u8; PUBLIC_LEN] {
        self.eph.public()
    }

    /// 相手との鍵交換で作った鍵。検査と診断だけに使う。ゲームのスレッドの経路では使わない。
    #[doc(hidden)]
    pub fn dir_keys(&self) -> Option<DirKeys> {
        self.keys.map(|k| k.dir)
    }

    /// 次に使う通し番号。0に戻っていないことをログと検査で見る。受信スレッドが返すPONGの番号は別にある。
    pub fn next_seq(&self) -> u64 {
        self.conn
            .as_ref()
            .map_or_else(|| self.tx.seq.next(), |c| c.tx.seq.next())
    }

    /// 暗号化が必要なのに送れなかったパケットの数（`Tx::unsent`）。接続前と接続後の合計。
    pub fn unsent(&self) -> u64 {
        self.tx
            .unsent
            .saturating_add(self.conn.as_ref().map_or(0, |c| c.tx.unsent))
    }

    pub fn path(&self) -> Option<SocketAddr> {
        self.paths.chosen()
    }

    pub fn handshake_state(&self) -> handshake::State {
        self.hs.state()
    }

    pub fn handshake_counters(&self) -> handshake::Counters {
        self.hs.counters()
    }

    pub fn recv_counts(&self) -> RecvCounts {
        self.recv
    }

    pub fn connected(&self) -> Option<&Connected> {
        self.conn.as_ref()
    }

    pub fn connected_mut(&mut self) -> Option<&mut Connected> {
        self.conn.as_mut()
    }

    pub fn on_datagram<O: Outlet>(
        &mut self,
        from: SocketAddr,
        bytes: &[u8],
        now: u32,
        out: &mut O,
    ) -> Recv {
        self.on_datagram_marked(from, bytes, now, false, out)
    }

    /// `on_datagram`と同じ。`pong_sent`: 受信スレッドがこのPINGにもうPONGを返したかどうか
    /// trueならPONGは返さない。自分から終えた後のBYEは返す。相手から届いた記録はどちらでも更新する。
    pub fn on_datagram_marked<O: Outlet>(
        &mut self,
        from: SocketAddr,
        bytes: &[u8],
        now: u32,
        pong_sent: bool,
        out: &mut O,
    ) -> Recv {
        self.on_datagram_at(from, bytes, now, now, pong_sent, out)
    }

    /// `on_datagram_marked`と同じ。`rx`: 受信スレッドが受けた時刻（ms）
    /// 往復は`rx`で測る。`now`で測ると受けてからここへ渡るまでの時間が往復に足されるため。
    pub fn on_datagram_at<O: Outlet>(
        &mut self,
        from: SocketAddr,
        bytes: &[u8],
        now: u32,
        rx: u32,
        pong_sent: bool,
        out: &mut O,
    ) -> Recv {
        self.on_datagram_rx_us(from, bytes, now, u64::from(rx) * 1_000, pong_sent, out)
    }

    /// `on_datagram_at`と同じ。`rx_us`: 受信スレッドが受けた時刻（µs。`now`と同じ時計）
    /// PROBEの列は短い間に続けて届くのでmsでは間隔を測れない。
    pub fn on_datagram_rx_us<O: Outlet>(
        &mut self,
        from: SocketAddr,
        bytes: &[u8],
        now: u32,
        rx_us: u64,
        pong_sent: bool,
        out: &mut O,
    ) -> Recv {
        let rx = (rx_us / 1_000) as u32;
        let from = canonical_endpoint(from);
        let r = &mut self.recv;
        r.datagrams_in = r.datagrams_in.saturating_add(1);
        match wire::classify(bytes) {
            Datagram::Hgrt => {}
            Datagram::Stun => {
                r.stun = r.stun.saturating_add(1);
                return Recv::Nothing;
            }
            Datagram::Other => {
                r.decode_errors = r.decode_errors.saturating_add(1);
                return Recv::Nothing;
            }
        }
        let probing = !self.paths.accepts(from);
        if probing && (self.conn.is_some() || !wire::peek_is_handshake(bytes)) {
            return self.drop_foreign(from);
        }
        let r = &mut self.recv;
        // 前の接続の遅れたパケットを「タグが合わない」と分けて数えるためタグの検証より先に見る。
        if wire::peek_session(bytes).is_some_and(|s| s != self.session_id) {
            if probing {
                return self.drop_foreign(from);
            }
            r.wrong_session = r.wrong_session.saturating_add(1);
            return Recv::Nothing;
        }
        // 接続した後のPROBEは使わない。1,200 BのHMACを計算する前に捨てる。
        if self.conn.is_some() && wire::peek_is_probe(bytes) {
            r.late_probes = r.late_probes.saturating_add(1);
            return Recv::Nothing;
        }
        let pkt = match wire::decode(&self.key, self.keys.as_ref().map(|k| &k.open), bytes) {
            Ok(p) => p,
            // 候補にない送信元はパケットを正しく読めなければ学ばずに捨てる。
            Err(e) if probing => {
                if matches!(e, DecodeError::BadVersion(_)) {
                    r.other_version = r.other_version.saturating_add(1);
                }
                return self.drop_foreign(from);
            }
            Err(DecodeError::BadTag) => {
                r.bad_tag = r.bad_tag.saturating_add(1);
                return Recv::Nothing;
            }
            Err(DecodeError::NotKeyed) => {
                r.before_keys = r.before_keys.saturating_add(1);
                return Recv::Nothing;
            }
            Err(DecodeError::BadVersion(theirs)) => {
                r.other_version = r.other_version.saturating_add(1);
                // 秘密の乱数を知る相手なのにバージョンが違う。待っても変わらないので10秒の時間切れを待たずに手順をやめる。
                if self.conn.is_none() {
                    self.hs.refuse_version(theirs);
                }
                return Recv::Nothing;
            }
            Err(_) => {
                r.decode_errors = r.decode_errors.saturating_add(1);
                return Recv::Nothing;
            }
        };
        // 自分が送ったパケットが返ってきたら捨てる。
        let bounced = match pkt.msg {
            Message::Hello(h) => h.role_nonce == self.own_nonce,
            Message::HelloAck { role_nonce, .. } => role_nonce == self.own_nonce,
            _ => false,
        };
        if bounced {
            // 学ばない。学ぶとNATで折り返した自分の外側のアドレスが相手の候補に入る。
            if probing {
                return self.drop_foreign(from);
            }
            r.self_bounce = r.self_bounce.saturating_add(1);
            return Recv::Nothing;
        }
        if let Message::Probe { seq } = pkt.msg {
            // 候補にない送信元のPROBEと接続した後のPROBEは上で捨てている。PROBEに返答はしない。
            self.hs.on_probe(seq, rx_us, now);
            // 列を受け終えたゲストは測った値をここで送る。次の`poll`を待たない。
            self.poll_handshake(now, out);
            self.maybe_establish(now);
            return Recv::Nothing;
        }
        let hs_msg = is_handshake(&pkt.msg);
        if probing && !hs_msg {
            // 上の`peek_is_handshake`で断っているので起きない。種類の一覧が食い違ったときの保険。
            return self.drop_foreign(from);
        }
        if hs_msg && !self.on_handshake_packet(from, &pkt, now, probing, out) {
            return self.drop_foreign(from);
        }
        let Some(c) = self.conn.as_mut() else {
            if !hs_msg {
                self.recv.before_established = self.recv.before_established.saturating_add(1);
            }
            return Recv::Nothing;
        };
        // 相手が起動し直すと同じ接続コードで別のHELLOを送ってくる。今の相手が生きている証拠には数えない。
        let peer = self.hs.peer_key();
        let from_peer = match pkt.msg {
            Message::Hello(h) => peer == Some((h.role_nonce, h.public)),
            Message::HelloAck {
                role_nonce, public, ..
            } => peer == Some((role_nonce, public)),
            _ => true,
        };
        if !from_peer {
            return Recv::Nothing;
        }
        c.on_packet(&pkt, now, rx, pong_sent, out)
    }

    /// 接続の手順のパケット（HELLO・HELLO_ACK・AGREE・PROBE_RESULT）を処理する。
    /// `probing`: 送信元が候補にも学んだ候補にもないかどうか
    /// 戻り値: 使ったかどうか。falseなら呼び手が`drop_foreign`で捨てる
    ///
    /// 相手のルーターがポートを付け替えると接続コードにないアドレスから届く。そのアドレスを「学んだ候補」に加えるかどうかは種類で決める。
    /// - HELLO: 加えない。盗み見たHELLOは誰でも再送できる。加えると再送した人が選んだアドレスへ20 msごとにHELLOを送ることになる。その送信元には1回だけ返す（`answer_unlisted`）
    /// - HELLO_ACK: 今の接続の自分のHELLOへの返答なら加える
    /// - AGREE: 加える。今の接続の鍵で暗号化されている
    fn on_handshake_packet<O: Outlet>(
        &mut self,
        from: SocketAddr,
        pkt: &wire::Packet,
        now: u32,
        probing: bool,
        out: &mut O,
    ) -> bool {
        // 時間切れを先に見る。手順を作り直すと学んだ候補が消えるので学ぶのはその後にする。
        self.maybe_restart(now);
        // 今の接続の自分のHELLOへの返答かどうか。前の接続への返答が再送されても経路を決めず、学びもしない。
        let fresh_ack = match pkt.msg {
            Message::HelloAck {
                echo_nonce,
                echo_public,
                ..
            } => self.hs.is_fresh_ack(echo_nonce, &echo_public),
            _ => false,
        };
        let unlisted_hello = probing && matches!(pkt.msg, Message::Hello(_));
        if unlisted_hello && Candidate::guess(from).is_err() {
            // 候補にできないアドレス（ポート0・IPv4を埋め込んだIPv6など）へは返さない。
            return false;
        }
        if probing && !unlisted_hello {
            if matches!(pkt.msg, Message::HelloAck { .. }) && !fresh_ack {
                return false;
            }
            if !self.learn_source(from) {
                return false;
            }
        }
        // 相手が自分のHELLOを受け取った証拠なので最初に届いた送信元を経路に決める。
        // ただし証拠も盗み見て別のアドレスから再送できる。相手のHELLOが接続コードの候補から届いていれば、学んだ候補を経路にしない。
        // 学んだ候補を経路にした後でも接続前に接続コードの候補から証拠が届いたらそちらに決め直す。
        if fresh_ack || matches!(pkt.msg, Message::Agree { .. }) {
            let at_code = self.peer_at_code();
            if !(self.conn.is_none() && self.paths.prefer_code(from)) {
                self.paths.heard_back(from, at_code);
            }
        }
        let peer_before = self.hs.peer_key();
        // 接続後も渡し続ける。こちらの確認が失われると相手は手順のパケットを送り続けている。
        let reply = self.hs.on_packet(pkt, now);
        let peer_now = self.hs.peer_key();
        // 相手が替わったら前の相手の送信元は使わない。
        if peer_now != peer_before {
            self.hello_from = None;
        }
        // 覚えるのは候補か学んだ候補だけ。ほかの送信元は再送した人が選べるため。
        // 学んだ候補を覚えていたら接続コードの候補で置き換える。
        if let Message::Hello(h) = pkt.msg
            && !unlisted_hello
            && peer_now == Some((h.role_nonce, h.public))
            && self.hello_from.is_none_or(|f| {
                let code = self.paths.candidates();
                !code.contains(f) && code.contains(from)
            })
        {
            self.hello_from = Some(from);
            // 相手は接続コードの候補にいる。学んだ候補に決めた経路は再送された証拠によるものかもしれないので接続前なら選び直す。
            // 選び直すとHELLOとAGREEが候補へも出て相手の返答で経路が候補に決まる。
            if self.conn.is_none() && self.peer_at_code() {
                self.paths.unchoose_learned();
            }
        }
        // この後に送るAGREEとその返答は暗号化するので先に鍵を作る。
        self.refresh_keys();
        if let Some(r) = reply.filter(|_| !unlisted_hello) {
            let key = (now, from, r);
            // 溜まっていたHELLOをまとめて処理すると同じ返答が続き、相手の受信リングを溢れさせる。同じmsの同じ返答は1回だけ送る。
            if self.last_reply != Some(key) {
                live_tx(&mut self.tx, &mut self.conn).send(from, &r, out);
                self.last_reply = Some(key);
            } else {
                self.recv.reply_folded = self.recv.reply_folded.saturating_add(1);
            }
        }
        // `handshake.rs`の決まりで`on_packet`の直後にも`poll_send`を1回呼ぶ。
        self.poll_handshake(now, out);
        if unlisted_hello && peer_now.is_some() {
            self.answer_unlisted(from, out);
        }
        // 両者がホストの決め方を使うと分かったら届いた送信元へPROBEの列を1回送る。HELLOの返答より後に送る。
        // 分かるのは相手のHELLOを受けたときか、前に手放した相手からHELLO_ACKが届いてその相手に戻したとき。
        // 候補にない送信元のHELLOへも`Link`がある間に1列だけ送る。その1列では`take_probe`の1回を使わない。
        // ポートを付け替えられた本物の相手なら往復を待たずに届く。再送されたHELLOだったとしても候補から届く本物の相手へ送る分が残る。
        if let (Message::Hello(_) | Message::HelloAck { .. }, Some(peer)) = (pkt.msg, peer_now) {
            if unlisted_hello {
                if self.unlisted_train.is_none()
                    && self.hs.probe_due()
                    && self.send_probes_capped(from, out)
                {
                    self.unlisted_train = Some((from, peer));
                }
            } else if self.hs.take_probe() && self.unlisted_train != Some((from, peer)) {
                // 同じ相手の同じ送信元へもう送っていたら送らない（学んだ候補からHELLO_ACKが届いたとき）。
                self.send_probes_capped(from, out);
            }
        }
        self.maybe_establish(now);
        true
    }

    /// 候補にも学んだ候補にもない`to`から届いたHELLOに1回だけ返す。
    /// 返すのは自分のHELLO。自分がAGREEを送る側で、経路も相手のHELLOの送信元もまだなければAGREEも返す。
    /// 相手が本当に`to`にいれば今の接続のHELLO_ACKを`to`から返してくる。そのときに学ぶ。
    /// 届いたHELLO 1通につき1回なので再送した人が選んだアドレスへ送り続けることはない。
    fn answer_unlisted<O: Outlet>(&mut self, to: SocketAddr, out: &mut O) {
        let ob = self.hs.answer_unlisted();
        if let Some(m) = ob.hello {
            live_tx(&mut self.tx, &mut self.conn).send(to, &m, out);
            self.hello_sent_unlisted = self.hello_sent_unlisted.saturating_add(1);
        }
        if let Some(m) = ob.agree
            && self.paths.chosen().or(self.hello_from).is_none()
        {
            live_tx(&mut self.tx, &mut self.conn).send(to, &m, out);
        }
    }

    /// PROBEの列（`host_pick::PROBE_COUNT`通）を`to`へ続けて送る。暗号化しないので鍵交換の前でも送れる。
    fn send_probes<O: Outlet>(&mut self, to: SocketAddr, out: &mut O) {
        for seq in 0..crate::host_pick::PROBE_COUNT {
            live_tx(&mut self.tx, &mut self.conn).send(to, &Message::Probe { seq }, out);
        }
        self.recv.probe_trains = self.recv.probe_trains.saturating_add(1);
    }

    /// PROBEの列を送る。`MAX_PROBE_TRAINS`本を超える分は送らずに数える。戻り値: 送ったかどうか
    fn send_probes_capped<O: Outlet>(&mut self, to: SocketAddr, out: &mut O) -> bool {
        if self.recv.probe_trains < crate::host_pick::MAX_PROBE_TRAINS {
            self.send_probes(to, out);
            true
        } else {
            self.recv.probe_trains_refused = self.recv.probe_trains_refused.saturating_add(1);
            false
        }
    }

    /// 今の相手のHELLOが接続コードの候補から届いたかどうか。
    fn peer_at_code(&self) -> bool {
        self.hello_from
            .is_some_and(|f| self.paths.candidates().contains(f))
    }

    /// 候補にない送信元のパケットを捨てて数える。
    fn drop_foreign(&mut self, from: SocketAddr) -> Recv {
        self.recv.foreign = self.recv.foreign.saturating_add(1);
        self.recv.last_foreign = Some(from);
        Recv::Nothing
    }

    /// `from`を学んだ候補に追加する。戻り値: 追加できたかどうか。上限に達していたら`learn_refused`に数える
    fn learn_source(&mut self, from: SocketAddr) -> bool {
        match self.paths.learn(from) {
            Ok(()) => {
                self.recv.learned = self.recv.learned.saturating_add(1);
                true
            }
            Err(LearnError::Full) => {
                self.recv.learn_refused = self.recv.learn_refused.saturating_add(1);
                false
            }
            Err(LearnError::Unusable) => false,
        }
    }

    /// 受信スレッドがPONGを返すための部品を作る（`pong.rs`）。接続前はNone。
    /// 通し番号は入っていない。呼び手が1つだけ持って渡すので部品を何度作ってもコピーしてもnonceは重ならない。
    pub fn pong_responder(&self) -> Option<PongResponder> {
        let c = self.conn.as_ref()?;
        let k = self.keys?;
        Some(
            PongResponder::new(
                self.session_id,
                self.key.clone(),
                k.open,
                k.dir.sealer(Sender::Pong),
                *self.paths.candidates(),
                c.path,
            )
            .with_learned(*self.paths.learned()),
        )
    }

    /// 時刻で動く処理（再送・時間切れ・生存確認）を進める。1〜4 msごとに呼ぶ。フレームの外でも呼ぶ。
    pub fn poll<O: Outlet>(&mut self, now: u32, out: &mut O) {
        self.maybe_restart(now);
        self.poll_handshake(now, out);
        self.maybe_establish(now);
        if let Some(c) = self.conn.as_mut() {
            c.poll(now, out);
        }
    }

    /// 接続の手順の定期的な送信。
    /// HELLOは経路が決まるまで全部の候補へ送る。AGREEとPROBE_RESULTは決まった経路へ送る。決まる前なら相手のHELLOが届いた送信元へ送る。
    fn poll_handshake<O: Outlet>(&mut self, now: u32, out: &mut O) {
        let ob = self.hs.poll_send(now);
        if let Some(m) = ob.hello {
            match self.paths.chosen() {
                Some(p) => {
                    live_tx(&mut self.tx, &mut self.conn).send(p, &m, out);
                    if self.paths.learned().contains(p) {
                        self.hello_sent_learned = self.hello_sent_learned.saturating_add(1);
                    } else {
                        // 経路は候補のどれかのはず。見つからなくても数え漏れないようにアドレスから種類を判定する。
                        let kind = self
                            .paths
                            .candidates()
                            .as_slice()
                            .iter()
                            .find(|c| same_endpoint(c.addr, p))
                            .map_or_else(|| kind_of(p), |c| c.kind);
                        self.count_hello(kind);
                    }
                }
                None => {
                    let cands = *self.paths.candidates();
                    for c in cands.as_slice() {
                        live_tx(&mut self.tx, &mut self.conn).send(c.addr, &m, out);
                        self.count_hello(c.kind);
                    }
                    // 相手のルーターが付け替えたポートにも自分のHELLOを届かせる。
                    let learned = *self.paths.learned();
                    for &a in learned.as_slice() {
                        live_tx(&mut self.tx, &mut self.conn).send(a, &m, out);
                        self.hello_sent_learned = self.hello_sent_learned.saturating_add(1);
                    }
                }
            }
        }
        if let Some(m) = ob.agree
            && let Some(to) = self.paths.chosen().or(self.hello_from)
        {
            live_tx(&mut self.tx, &mut self.conn).send(to, &m, out);
        }
        if let Some(m) = ob.report
            && let Some(to) = self.paths.chosen().or(self.hello_from)
        {
            live_tx(&mut self.tx, &mut self.conn).send(to, &m, out);
        }
    }

    fn maybe_establish(&mut self, now: u32) {
        if self.conn.is_some() {
            return;
        }
        let handshake::State::Established(e) = self.hs.state() else {
            return;
        };
        let Some(path) = self
            .paths
            .chosen()
            .or(self.hello_from)
            .or_else(|| self.paths.candidates().as_slice().first().map(|c| c.addr))
        else {
            return;
        };
        // 暗号化されたAGREEを読めて初めて接続が決まるので鍵はある。なければ接続したことにしない（正常な手順では起きない）。
        if self.tx.seal.is_none() {
            return;
        }
        let idle = Tx {
            session_id: self.session_id,
            key: self.key.clone(),
            seal: None,
            seq: Seq::new(),
            unsent: 0,
        };
        let tx = std::mem::replace(&mut self.tx, idle);
        self.conn = Some(Connected {
            tx,
            path,
            est: e,
            sel: Selection::new(e.role),
            // 読み込み中と選択中に届く相手のINPUTも受けられるように接続したときに作っておく。
            ls: Lockstep::new(e.role, e.delay),
            rb: e.rollback_able.then(|| {
                Rollback::new(
                    rollback::Config::rollback(e.seat, e.delay, self.ahead)
                        .with_role(e.role)
                        .with_time_sync(self.time_sync),
                )
            }),
            mode: e.mode,
            prev_owner: e.mode,
            fmt: FormatStats::NEW,
            chk: CheckLog::with_rule(0, self.check_rule),
            live: Liveness::new(self.session_id, now),
            echo: EchoClock::new(),
            delay: DelayProbe::new(),
            last_input_send: 0,
            counts: ConnCounts::default(),
            gate: self.match_gate.then(|| Gate::new(now)),
            hs_tx: None,
            hs_rx: None,
        });
    }
}

impl Connected {
    pub fn established(&self) -> Established {
        self.est
    }

    pub fn role(&self) -> Role {
        self.est.role
    }

    pub fn seat(&self) -> Seat {
        self.est.seat
    }

    pub fn counts(&self) -> ConnCounts {
        self.counts
    }

    pub fn selection(&self) -> &Selection {
        &self.sel
    }

    /// delay方式の入力の交換。rollbackの間は使わない。マッチの番号だけは`begin_seg`で揃えてある。
    pub fn lockstep(&self) -> &Lockstep {
        &self.ls
    }

    /// 今の同期方式。接続したときの値は`established().mode`。
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// rollbackの入力の交換。今の同期方式がrollbackのときだけSome。
    pub fn rollback(&self) -> Option<&Rollback> {
        cur_rb(&self.rb, self.mode)
    }

    pub fn seg(&self) -> u16 {
        match self.rollback() {
            Some(rb) => rb.seg(),
            None => self.ls.seg(),
        }
    }

    pub fn captured(&self) -> bool {
        match self.rollback() {
            Some(rb) => rb.captured(),
            None => self.ls.captured(),
        }
    }

    pub fn frame(&self) -> u32 {
        match self.rollback() {
            Some(rb) => rb.frame(),
            None => self.ls.frame(),
        }
    }

    fn build_input(&self) -> Input {
        match self.rollback() {
            Some(rb) => rb.build_input(),
            None => self.ls.build_input(),
        }
    }

    pub fn liveness(&self) -> &Liveness {
        &self.live
    }

    /// INPUTとPONGから測った往復の要約。まだ測れていなければNone。DLLは観戦者へ送信する受信スレッドに渡す。
    pub fn delay_snapshot(&self) -> Option<DelaySnapshot> {
        self.delay.snapshot()
    }

    /// INPUTを送る。時刻は送る直前に書き込むので再送でも新しい値になる。
    fn send_input<O: Outlet>(&mut self, mut inp: Input, now: u32, out: &mut O) {
        inp.stamp = self.echo.stamp(now);
        self.tx.send(self.path, &Message::Input(inp), out);
    }

    pub fn check_log(&self) -> &CheckLog {
        &self.chk
    }

    /// 接続後のパケットを処理する。全部を生存確認へ渡してから種類ごとに振り分ける。
    fn on_packet<O: Outlet>(
        &mut self,
        pkt: &wire::Packet,
        now: u32,
        rx: u32,
        pong_sent: bool,
        out: &mut O,
    ) -> Recv {
        let pongs = self.live.rtt_count();
        if let Some(r) = self.live.on_packet_at(pkt, now, rx) {
            if pong_sent && matches!(r, Message::Pong { .. }) {
                self.counts.pong_by_receiver = self.counts.pong_by_receiver.saturating_add(1);
            } else {
                self.tx.send(self.path, &r, out);
            }
        }
        if matches!(pkt.msg, Message::Pong { .. }) {
            // 往復を測り直したので（約1秒ごと）、ホストのautoが使う推奨値を計算し直す。
            self.refresh_recommend();
            // INPUTを送らない間（メニュー・ポーズ）も往復の要約が途切れないようにPONGの往復も入れる。
            if self.live.rtt_count() != pongs
                && let Some(r) = self.live.rtt_ms()
            {
                self.delay.sample_rtt(rx, r);
            }
        }
        // 時刻は受け入れないINPUT（前や次のマッチのもの）でも往復の測定に使える。
        if let Message::Input(inp) = &pkt.msg {
            let e = self.echo.on_receive(&inp.stamp, rx);
            self.delay.sample_input(rx, e);
        }
        if let Some(g) = self.gate.as_mut() {
            match pkt.msg {
                Message::Ready => g.on_ready(),
                // 成立した後にしか送らないパケット。相手は成立しているのでREADYの再送をやめる。
                // 相手のREADYが来ないままこれが続いたら相手は成立を待たない設定（ゲートがない）。
                Message::Menu(_)
                | Message::StepReq(_)
                | Message::Step(_)
                | Message::Select(_)
                | Message::Input(_)
                | Message::Check(_) => g.on_post(now),
                _ => {}
            }
        }
        match pkt.msg {
            Message::Menu(m) => {
                let was_active = self.sel.is_active();
                self.sel.on_menu(&m);
                if !was_active && m.step == self.sel.step() {
                    return Recv::PeerSelecting;
                }
            }
            Message::HostState(h) => self.on_host_state(&h),
            Message::StepReq(s) => self.sel.on_step_req(&s),
            Message::Step(s) => self.sel.on_step(&s),
            Message::Select(s) => self.sel.on_select(&s),
            Message::Input(inp) => return self.on_input(&inp, now, out),
            Message::Check(r) => match self.chk.on_remote(&r) {
                Some(CheckResult::Match { .. }) => {
                    self.counts.check_matches = self.counts.check_matches.saturating_add(1);
                }
                Some(CheckResult::Mismatch { local, remote }) => {
                    return Recv::Desync { local, remote };
                }
                None => {}
            },
            // PING・PONG・BYEは生存確認、HELLO・HELLO_ACK・AGREEは接続の手順、READYは成立のゲートが処理した。
            _ => {}
        }
        Recv::Nothing
    }

    fn on_input<O: Outlet>(&mut self, inp: &Input, now: u32, out: &mut O) -> Recv {
        let outcome = match cur_rb_mut(&mut self.rb, self.mode) {
            Some(rb) => rb.on_input(inp),
            None => self.ls.on_input(inp),
        };
        match outcome {
            RecvOutcome::Accepted { .. } => {
                self.counts.input_accepted = self.counts.input_accepted.saturating_add(1);
                self.sel.on_peer_input();
                Recv::Input {
                    seg: inp.seg,
                    base: inp.base,
                    words: u32::from(inp.count).min(MAX_WORDS as u32),
                    // rollbackでは確定の前線F。相手の本物の入力を次に使うフレームになる。
                    frame: match cur_rb(&self.rb, self.mode) {
                        Some(rb) => rb.front(),
                        None => self.ls.frame(),
                    },
                }
            }
            RecvOutcome::PrevSeg { reply } => {
                self.counts.input_prev_seg = self.counts.input_prev_seg.saturating_add(1);
                // 返すINPUTは前のマッチを動かした側（`prev_owner`）が持っている。同期方式を切り替えた直後は今の側と違うのでそちらへ渡し直す。
                let (reply, prev) = if self.prev_owner == self.mode {
                    let prev = match cur_rb(&self.rb, self.mode) {
                        Some(rb) => rb.build_prev_input(),
                        None => self.ls.build_prev_input(),
                    };
                    (reply, prev)
                } else {
                    match (self.prev_owner, self.rb.as_mut()) {
                        (Mode::Rollback, Some(rb)) => (
                            matches!(rb.on_input(inp), RecvOutcome::PrevSeg { reply: true }),
                            rb.build_prev_input(),
                        ),
                        (Mode::Delay, _) => (
                            matches!(self.ls.on_input(inp), RecvOutcome::PrevSeg { reply: true }),
                            self.ls.build_prev_input(),
                        ),
                        (Mode::Rollback, None) => (false, None),
                    }
                };
                if reply && let Some(p) = prev {
                    self.counts.input_prev_replies =
                        self.counts.input_prev_replies.saturating_add(1);
                    self.send_input(p, now, out);
                }
                Recv::Nothing
            }
            RecvOutcome::OtherSeg => {
                self.counts.input_other_seg = self.counts.input_other_seg.saturating_add(1);
                if inp.seg == self.seg().wrapping_add(1) {
                    Recv::NextSeg { seg: inp.seg }
                } else {
                    Recv::Nothing
                }
            }
            other => {
                self.counts.input_rejected = self.counts.input_rejected.saturating_add(1);
                match other {
                    RecvOutcome::GuestLat => {
                        self.counts.input_guest_lat = self.counts.input_guest_lat.saturating_add(1);
                    }
                    RecvOutcome::BadLat => {
                        self.counts.input_bad_lat = self.counts.input_bad_lat.saturating_add(1);
                    }
                    _ => {}
                }
                Recv::Nothing
            }
        }
    }

    fn poll<O: Outlet>(&mut self, now: u32, out: &mut O) {
        // 成立の時間切れを先に見る。ここで閉じるとBYEを下の`poll_send`で同じ回に送れる。
        self.poll_gate(now, out);
        let lo = self.live.poll_send(now);
        for m in [lo.ping, lo.bye].into_iter().flatten() {
            self.tx.send(self.path, &m, out);
        }
        let so = self.sel.poll_send(now);
        for m in [so.step, so.select].into_iter().flatten() {
            self.tx.send(self.path, &m, out);
        }
        self.poll_host_state(now, out);
    }

    // ---- ホストの表示用の状態（HOST_STATE）----

    /// ホスト: 同期方式・目標のディレイ・autoかどうかをゲストへ送る。値が変わったときと`HOST_STATE_EVERY_MS`ごと。ゲストでは何もしない。
    /// ゲストの画面に出すための値。ディレイが実際に変わるフレームはINPUTのlatが決める。
    /// 対戦の成立前と、相手が切れたか片方が終えた後は送らない。
    fn poll_host_state<O: Outlet>(&mut self, now: u32, out: &mut O) {
        if self.est.role != Role::Host || !self.matched() {
            return;
        }
        if self.live.state() != liveness::State::Alive || self.live.peer_bye().is_some() {
            return;
        }
        let mode = self.mode;
        let delay = self.shown_delay().min(crate::delay_pick::bounds(mode).1);
        let auto = self.auto_on();
        let seq = match self.hs_tx {
            Some(t)
                if t.mode == mode
                    && t.delay == delay
                    && t.auto == auto
                    && now.wrapping_sub(t.sent_ms) < HOST_STATE_EVERY_MS =>
            {
                return;
            }
            Some(t) => t.seq.wrapping_add(1),
            None => 0,
        };
        self.hs_tx = Some(HostStateTx {
            seq,
            sent_ms: now,
            mode,
            delay,
            auto,
        });
        self.counts.host_state_sent = self.counts.host_state_sent.saturating_add(1);
        self.tx.send(
            self.path,
            &Message::HostState(HostState {
                seq,
                mode,
                delay,
                auto,
            }),
            out,
        );
    }

    fn on_host_state(&mut self, h: &HostState) {
        if self.est.role != Role::Guest {
            self.counts.host_state_stale = self.counts.host_state_stale.saturating_add(1);
            return;
        }
        // seqは最大値の次に0へ戻る。差が0x8000未満なら新しいとみなす。
        let newer = self
            .hs_rx
            .is_none_or(|old| (1..0x8000).contains(&h.seq.wrapping_sub(old.seq)));
        if newer {
            self.hs_rx = Some(*h);
            self.counts.host_state_rx = self.counts.host_state_rx.saturating_add(1);
        } else {
            self.counts.host_state_stale = self.counts.host_state_stale.saturating_add(1);
        }
    }

    /// 受けた最新のHOST_STATE。まだ受けていないときとホストではNone。
    pub fn host_state(&self) -> Option<HostState> {
        self.hs_rx
    }

    /// 画面のディレイにautoの印（「(A)」）を出すかどうか。
    /// ゲストは自分の要求を出している間はその要求がautoかどうかで決める。要求がなければ最新のHOST_STATEで決める（受けていなければfalse）。
    pub fn shown_auto(&self) -> bool {
        match self.est.role {
            Role::Host => self.auto_on(),
            Role::Guest => match self.own_wish() {
                Some(x) => x == crate::delay_pick::AUTO,
                None => self.hs_rx.is_some_and(|h| h.auto),
            },
        }
    }

    pub fn own_wish(&self) -> Option<u8> {
        match self.rollback() {
            Some(rb) => rb.own_wish(),
            None => self.ls.own_wish(),
        }
    }

    /// 画面に出す目標のディレイ。`in_match`: マッチのINPUTを交換している間かどうか
    /// マッチの外ではディレイの予定を載せたINPUTがゲストへ届かないのでゲストは最新のHOST_STATEの値を出す。ゲストが数字を要求している間はその値を優先する。
    pub fn shown_delay_for(&self, in_match: bool) -> u8 {
        if self.est.role == Role::Guest
            && !in_match
            && self.own_wish().is_none_or(|x| x == crate::delay_pick::AUTO)
            && let Some(h) = self.hs_rx
        {
            return h.delay;
        }
        self.shown_delay()
    }

    // ---- 対戦の成立（READY）----

    fn poll_gate<O: Outlet>(&mut self, now: u32, out: &mut O) {
        let alive = self.live.state() == liveness::State::Alive && self.live.peer_bye().is_none();
        let Some(g) = self.gate.as_mut() else {
            return;
        };
        if !alive {
            return;
        }
        if g.check_close(now).is_some() {
            self.live.close(ByeReason::Cancelled);
        } else if g.poll_send(now) {
            self.tx.send(self.path, &Message::Ready, out);
        }
    }

    pub fn match_gate(&self) -> Option<&Gate> {
        self.gate.as_ref()
    }

    /// 対戦が成立したかどうか。ゲートがなければ接続と同時に成立している。
    pub fn matched(&self) -> bool {
        self.gate.as_ref().is_none_or(Gate::matched)
    }

    pub fn set_ready<O: Outlet>(&mut self, now: u32, out: &mut O) {
        if self.gate.as_mut().is_some_and(Gate::set_local) {
            self.poll_gate(now, out);
        }
    }

    // ---- 選択 ----

    pub fn enter_selection(&mut self) {
        self.sel.enter();
    }

    /// 選択を出る。キーを押していないのに選択の画面の外へ出たときに呼ぶ。正常な手順では起きないのでDLLは数える。
    pub fn leave_selection(&mut self) {
        self.sel.leave();
    }

    /// 次に送るMENUに載せる自分の画面とキャラのカーソル。`selection_frame`の前に呼ぶ。
    pub fn set_menu_cursor(&mut self, screen: u8, cursor: u8) {
        self.sel.set_own_cursor(screen, cursor);
    }

    /// 相手のカーソルの最新の位置。`moved`は1回取ると消える。
    pub fn take_peer_cursor(&mut self) -> Option<PeerCursor> {
        self.sel.take_peer_cursor()
    }

    /// 選択の1フレームを進めてMENUを送る。`apply`は結果をゲームへ書き込み、選択を出るかどうかを返す。
    pub fn selection_frame<O: Outlet, F: FnOnce(&FrameOut) -> SelExit>(
        &mut self,
        local: u16,
        press: Option<Press>,
        ready_ok: bool,
        out: &mut O,
        apply: F,
    ) -> FrameOut {
        let fo = self.sel.local_frame(local, press, ready_ok);
        match apply(&fo) {
            SelExit::Stay => {}
            SelExit::Leave => self.sel.leave(),
            SelExit::Decided(s) => {
                self.sel.leave();
                self.sel.set_local_select(&s);
            }
        }
        if let Some(m) = self.sel.build_menu() {
            self.tx.send(self.path, &Message::Menu(m), out);
        }
        fo
    }

    /// 自分のSELECTを設定する。
    /// DLLはマップが決まったtickに`SelExit::Leave`を返し、次のtickにゲームから読んだ値をここで設定する。
    pub fn set_local_select(&mut self, s: &Select) {
        self.sel.set_local_select(s);
    }

    // ---- マッチ ----

    /// マッチの番号を`seg`に進める。マッチの場面を出るときと読み込みに入るときに呼ぶ。
    /// 使っていない同期方式の側も番号を揃える。今の同期方式は前のマッチのものとして覚える。
    pub fn begin_seg(&mut self, seg: u16) {
        self.prev_owner = self.mode;
        self.ls.begin_seg(seg);
        if let Some(rb) = self.rb.as_mut() {
            rb.begin_seg(seg);
        }
        self.chk.begin_seg(seg);
    }

    /// ホスト: ディレイの切替を要求する。`capture`の前に呼ぶ。delay方式だけで使う。rollbackでは`LatError::RollbackMode`を返す。
    /// Ctrl+数字が押されたときは`press_delay`を使う。
    pub fn request_delay(&mut self, delay: u8) -> Result<(), LatError> {
        if self.rollback().is_some() {
            return Err(LatError::RollbackMode);
        }
        self.ls.request_delay(delay)
    }

    pub fn capture<O: Outlet>(
        &mut self,
        local: u16,
        now: u32,
        out: &mut O,
    ) -> Result<(), CaptureError> {
        let r = match cur_rb_mut(&mut self.rb, self.mode) {
            Some(rb) => rb.capture(local),
            None => self.ls.capture(local),
        };
        match r {
            Ok(()) => {
                self.send_input(self.build_input(), now, out);
                self.last_input_send = now;
            }
            Err(CaptureError::Full) => {
                self.counts.capture_full = self.counts.capture_full.saturating_add(1);
            }
            // ゲストがこのマッチのディレイを知る前。入力ワードが0個のINPUTを4 msごとに再送する。
            Err(CaptureError::NoDelay) => self.resend_if_due(now, out),
            Err(CaptureError::AlreadyCaptured) => {}
        }
        r
    }

    /// このマッチの始まりのディレイ。delay方式では今のディレイ。
    /// rollbackのゲストでまだ決まっていない間は前のマッチの最後の値。表示と記録には`cur_delay`を使う。
    pub fn seg_delay(&self) -> u8 {
        match self.rollback() {
            Some(rb) => rb.seg_delay(),
            None => self.ls.delay(),
        }
    }

    /// 自分の入力を取ってよいかどうか。falseの間は入力を読まずに`wait_delay`を呼ぶ。
    /// falseになるのはrollbackのゲストだけ。`begin_seg`を呼んでからホストのそのマッチのINPUTを受けてディレイが決まるまで続く。
    pub fn delay_known(&self) -> bool {
        self.rollback().is_none_or(Rollback::delay_known)
    }

    /// `delay_known`がfalseの間に呼ぶ。待った数を数え、入力ワードが0個のINPUTを4 msごとに再送する。生きていることをホストへ知らせるため。
    pub fn wait_delay<O: Outlet>(&mut self, now: u32, out: &mut O) {
        if let Some(rb) = cur_rb_mut(&mut self.rb, self.mode) {
            rb.note_delay_wait();
        }
        self.resend_if_due(now, out);
    }

    /// ディレイを選ぶキー（Ctrl+数字）が押されたときに両者が呼ぶ。`x`: 0〜8 = その値、`delay_pick::AUTO`（9）= auto
    /// - ホスト: autoなら今の推奨値にし、0〜8ならautoを無効にしてその値にする
    /// - ゲスト: ホストへ要求する。0〜8の要求が通るとホストのautoは無効になる
    ///
    /// 後から押した方が有効になる。値の範囲は呼び手が`delay_pick::DelayPick`で制限する。ホストはゲストの要求も同じ範囲に制限する。
    pub fn press_delay(&mut self, x: u8) -> lockstep::DelayPress {
        if x == crate::delay_pick::AUTO {
            self.refresh_recommend();
        }
        // ゲストの画面にautoの印が出ているときに0〜8が押されたら値が今と同じでも要求する。ホストのautoを無効にする必要があるため。
        let force =
            self.est.role == Role::Guest && x != crate::delay_pick::AUTO && self.shown_auto();
        match cur_rb_mut(&mut self.rb, self.mode) {
            Some(rb) => rb.press_delay_forced(x, force),
            None => self.ls.press_delay_forced(x, force),
        }
    }

    // ---- 同期方式の切替（キャラセレクトのTab）----

    /// 同期方式を切り替えられるかどうか。両者がrollbackに対応しているときだけtrue。falseならキャラセレクトのTabは効かず`switch_format`も断る。
    pub fn rollback_able(&self) -> bool {
        self.est.rollback_able && self.rb.is_some()
    }

    pub fn format_stats(&self) -> FormatStats {
        self.fmt
    }

    /// ホスト: 同期方式を`target`に切り替えるときにゲストへ送る値（STEPのvalue）。
    /// ディレイはautoなら新しい同期方式での推奨値（往復を測れていなければ今の目標）、autoでなければ今の目標。どちらも選べる範囲に収める。
    pub fn format_value_for(&self, target: Mode) -> FormatValue {
        let auto = self.auto_on();
        let (lo, hi) = crate::delay_pick::bounds(target);
        let d = if auto {
            self.recommend_for(target)
                .map(|r| r.raw)
                .unwrap_or_else(|| self.shown_delay())
        } else {
            self.shown_delay()
        };
        FormatValue {
            mode: target,
            delay: d.clamp(lo, hi),
            auto,
        }
    }

    /// 同期方式を切り替える。切替のSTEPを適用したtickに両者が呼ぶ。`by_peer`: 相手が求めた切替かどうか（ログ用）
    /// 新しい側（`ls`か`rb`）のマッチの始まりをSTEPのディレイとautoで作り直す。同期方式が同じでも設定し直す（`FormatSwitch::Reset`）。
    /// 前の側はそのまま残し、`prev_owner`も変えない。前のマッチの最後の入力を待っている相手へ返すため。
    pub fn switch_format(&mut self, v: FormatValue, by_peer: bool) -> FormatSwitch {
        if !self.rollback_able() {
            self.fmt.refused = self.fmt.refused.saturating_add(1);
            return FormatSwitch::Refused;
        }
        let from = self.mode;
        self.mode = v.mode;
        match v.mode {
            Mode::Rollback => {
                if let Some(rb) = self.rb.as_mut() {
                    rb.restart_head(v.delay, v.auto);
                }
            }
            Mode::Delay => self.ls.restart_head(v.delay, v.auto),
        }
        // 推奨値の式は同期方式で違うので計算し直す。使っていない側にも渡すが使うのは今の側だけ。
        self.refresh_recommend();
        let i = (self.fmt.applied as usize) % FORMAT_LOG;
        let rec = FormatRec {
            seg: self.seg(),
            value: v,
            from,
            by_peer,
        };
        if let Some(slot) = self.fmt.log.get_mut(i) {
            *slot = rec;
        }
        self.fmt.applied = self.fmt.applied.saturating_add(1);
        if from == v.mode {
            FormatSwitch::Reset
        } else {
            self.fmt.changed = self.fmt.changed.saturating_add(1);
            FormatSwitch::Changed { from, to: v.mode }
        }
    }

    /// 今の推奨値。直近の往復の中央値から計算する。測った数が3回に満たなければ最後の往復を使う。1回も測れていなければNone。
    /// 直近の往復の最大がしきい値以下なら0になる（`delay_pick::recommend_with_max`）。
    pub fn recommend_now(&self) -> Option<u8> {
        self.recommend_pair_now().map(|r| r.raw)
    }

    /// 推奨値（`raw`。`recommend_now`と同じ）とautoがディレイを上げてよいかどうかの判断に使う値（`up`）のペア。
    pub fn recommend_pair_now(&self) -> Option<crate::delay_pick::Recommend> {
        self.recommend_for(self.mode)
    }

    fn recommend_for(&self, mode: Mode) -> Option<crate::delay_pick::Recommend> {
        let (median, max) = self.rtt_for_recommend_ms();
        crate::delay_pick::Recommend::from_rtt_max(mode, median, max)
    }

    /// 推奨値の計算に使う往復（中央値のms, 最大のms）。
    /// 測った数が3回に満たない間は中央値の代わりに最後の往復を使い、最大はNoneになる。最大がNoneなら推奨値は0にならない。
    fn rtt_for_recommend_ms(&self) -> (Option<u32>, Option<u32>) {
        let median = self
            .live
            .rtt_median_us()
            .map(|us| us / 1_000)
            .or_else(|| self.live.rtt_ms());
        (median, self.live.rtt_max_ms())
    }

    fn refresh_recommend(&mut self) {
        let r = self.recommend_pair_now();
        self.ls.set_recommend(r);
        if let Some(rb) = self.rb.as_mut() {
            rb.set_recommend(r);
        }
    }

    /// ホスト: autoが有効かどうか。`delay_pick::AUTO`を押してから数字を押すまでtrue。ゲストは持たないので画面の印には`shown_auto`を使う。
    pub fn auto_on(&self) -> bool {
        match self.rollback() {
            Some(rb) => rb.auto_on(),
            None => self.ls.auto_on(),
        }
    }

    /// 画面に出す目標のディレイ。切替がまだでもこれから変わる値を返す。
    pub fn shown_delay(&self) -> u8 {
        match self.rollback() {
            Some(rb) => rb.shown_delay(),
            None => self.ls.shown_delay(),
        }
    }

    /// 今のディレイ。rollbackでは次に新しく取るフレームのディレイ。記録とログに使う。入力のない始まりのフレームの判定には`seg_delay`を使う。
    pub fn cur_delay(&self) -> u8 {
        match self.rollback() {
            Some(rb) => rb.cur_delay(),
            None => self.ls.delay(),
        }
    }

    /// delay方式で今のフレームの入力を使って次へ進む。相手の入力がまだ届いていなければNoneを返す。前に送ってから`RESEND_MS`経っていれば再送もする。rollbackでは使わない。
    pub fn advance<O: Outlet>(&mut self, now: u32, out: &mut O) -> Option<Applied> {
        if self.rollback().is_none()
            && let Some(a) = self.ls.advance()
        {
            return Some(a);
        }
        self.resend_if_due(now, out);
        None
    }

    /// 前に送ってから`RESEND_MS`経っていればINPUTを再送する。
    /// 使える入力があっても進まずに待つときは`advance`の代わりにこれを呼ぶ（peer_simが相手に付いていくときなど）。
    pub fn resend_if_due<O: Outlet>(&mut self, now: u32, out: &mut O) {
        if now.wrapping_sub(self.last_input_send) >= lockstep::RESEND_MS {
            self.send_input(self.build_input(), now, out);
            self.last_input_send = now;
        }
    }

    /// rollbackで入力の地点の更新をする（`Rollback::input_point`）。`capture`の後に呼ぶ。待ちになったら4 msごとに再送する。delay方式ではNone。
    /// CHECKは`w`が受け取る。`w`の中からはこの接続に触れないので呼び手がこの後に`submit_check`で送る。
    pub fn rollback_input_point<W: Window, O: Outlet>(
        &mut self,
        w: &mut W,
        now: u32,
        out: &mut O,
    ) -> Option<rollback::Step> {
        let step = cur_rb_mut(&mut self.rb, self.mode)?.input_point(w);
        if matches!(step, rollback::Step::Wait(_)) {
            self.resend_if_due(now, out);
        }
        Some(step)
    }

    /// rollbackで画面の差し替え（Present）の後の処理をする（`Rollback::post_present`）。delay方式ではNone。
    pub fn rollback_post_present<W: Window>(&mut self, w: &mut W) -> Option<After> {
        Some(cur_rb_mut(&mut self.rb, self.mode)?.post_present(w))
    }

    pub fn rollback_glide_ppm(&mut self, p: &rollback::GlideParams, frame_us: u32) -> i32 {
        let rtt_us = self.live.rtt_median_us();
        match cur_rb_mut(&mut self.rb, self.mode) {
            Some(rb) => rb.glide_ppm_with(p, rtt_us, frame_us),
            None => 0,
        }
    }

    /// 自分のCHECKを記録して相手へ送る。
    pub fn submit_check<O: Outlet>(&mut self, c: Check, out: &mut O) -> Option<CheckResult> {
        let r = self.chk.record_local(c);
        if let Some(CheckResult::Match { .. }) = r {
            self.counts.check_matches = self.counts.check_matches.saturating_add(1);
        }
        self.tx.send(self.path, &Message::Check(c), out);
        r
    }

    // ---- 終わり ----

    /// 自分から終える。BYEは次の`poll`か`flush_bye`で送る。
    pub fn close(&mut self, reason: ByeReason) {
        self.live.close(reason);
    }

    /// 送る予定のBYEだけをすぐ送る。実行を終える直前に呼ぶ。PINGは送らない。
    pub fn flush_bye<O: Outlet>(&mut self, now: u32, out: &mut O) {
        let lo = self.live.poll_send(now);
        if let Some(b) = lo.bye {
            self.tx.send(self.path, &b, out);
        }
    }
}

#[cfg(test)]
mod tests {
    //! 本物のUDPで2つを接続する検査はpeer_simの`tests/loopback.rs`にある。
    use super::*;
    use crate::handshake::Name;
    use crate::match_gate::{MATCH_WAIT_MS, READY_RESEND_MS};

    const SID: u32 = 0x1234_5678;
    const PORT_A: u16 = 40_001;
    const PORT_B: u16 = 40_002;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    const SECRET: Secret = Secret([0x3C; 16]);

    fn hs_cfg(nonce: u64) -> handshake::Config {
        handshake::Config {
            session_id: SID,
            role_nonce: nonce,
            latency: 2,
            name: Name::new("t"),
            host_seat: Seat::P1,
        }
    }

    fn link(peer: u16, nonce: u64) -> Link {
        Link::new(
            Config::single(hs_cfg(nonce), SECRET, addr(peer), seed_of(nonce)),
            0,
        )
    }

    /// 検査の使い捨ての鍵の種（nonceから決める。本物はdllがOSの乱数で生成する）。
    pub(super) fn seed_of(nonce: u64) -> KeySeed {
        let mut s = [0u8; 32];
        for (i, b) in s.iter_mut().enumerate() {
            *b = (nonce as u8).wrapping_mul(31).wrapping_add(i as u8) ^ 0x5C;
        }
        KeySeed(s)
    }

    fn public_of(nonce: u64) -> [u8; PUBLIC_LEN] {
        Ephemeral::from_seed(&seed_of(nonce)).public()
    }

    thread_local! {
        /// この検査のスレッドで作られた鍵。`Link`が暗号化したパケットを`dec`が読むために使う。検査ごとにスレッドが違うので混ざらない。
        static KEYS: std::cell::RefCell<Vec<DirKeys>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// `Link::refresh_keys`が鍵を作ったときに呼ぶ（検査のビルドだけ）。
    pub(super) fn remember_keys(k: DirKeys) {
        KEYS.with(|v| {
            let mut v = v.borrow_mut();
            if !v.contains(&k) {
                v.push(k);
            }
        });
    }

    /// `SECRET`とsession_id `sid`の鍵でHMACのタグを付けたパケットを作る（HELLO・HELLO_ACK用）。暗号化するパケットには`enc_to`を使う。
    fn enc(sid: u32, msg: &Message) -> Vec<u8> {
        assert!(wire::is_signed(msg), "封じる便は enc_to で作る: {msg:?}");
        enc_with(&SECRET, sid, sid, msg)
    }

    fn enc_with(secret: &Secret, key_sid: u32, sid: u32, msg: &Message) -> Vec<u8> {
        let mut buf = [0u8; MAX_DATAGRAM];
        let n = wire::encode(&AuthKey::derive(secret, key_sid), sid, msg, &mut buf);
        buf[..n].to_vec()
    }

    /// 相手が`to`へ送ったように暗号化したパケットを作る。鍵は`to`が受ける向き、ヘッダのsession_idは`sid`。
    fn enc_to(to: &Link, sid: u32, msg: &Message) -> Vec<u8> {
        let keys = to.dir_keys().expect("鍵の交換の後の箱").swapped();
        let mut buf = [0u8; MAX_DATAGRAM];
        let n = wire::seal(
            &keys.sealer(crate::seal::Sender::Link),
            &Seq::new(),
            sid,
            msg,
            &mut buf,
        )
        .expect("封じられる");
        buf[..n].to_vec()
    }

    /// `Link`が送ったパケットを読む。暗号化されていればこのスレッドで作られた鍵を順に試す。
    fn dec(b: &[u8]) -> Result<wire::Packet, DecodeError> {
        let key = AuthKey::derive(&SECRET, SID);
        let first = wire::decode(&key, None, b);
        if first != Err(DecodeError::NotKeyed) {
            return first;
        }
        KEYS.with(|v| {
            for k in v.borrow().iter() {
                for o in [k.opener(), k.swapped().opener()] {
                    if let Ok(p) = wire::decode(&key, Some(&o), b) {
                        return Ok(p);
                    }
                }
            }
            Err(DecodeError::BadTag)
        })
    }

    #[derive(Default)]
    struct Q(Vec<Vec<u8>>, Vec<SocketAddr>);

    impl Outlet for Q {
        fn send(&mut self, to: SocketAddr, bytes: &[u8]) {
            self.0.push(bytes.to_vec());
            self.1.push(to);
        }
    }

    impl Q {
        fn take(&mut self) -> Vec<Message> {
            self.1.clear();
            self.0
                .drain(..)
                .map(|b| dec(&b).expect("箱が解けないものを送った").msg)
                .collect()
        }
    }

    fn select() -> Select {
        Select {
            match_no: 0,
            chara: 3,
            color: 0,
            life: 10,
            charge: 0,
            map: 0,
            difficulty: 0,
            cpu_1p: 0,
            cpu_2p: 0,
            background: 0,
            rng_seed: 7,
            option_digest: 0,
        }
    }

    fn decide() -> Press {
        Press {
            kind: crate::wire::StepKind::Decide,
            value: 0,
            screen: 0,
        }
    }

    fn check(frame: u32, rng: u16) -> Check {
        Check {
            seg: 0,
            frame,
            rng_state: rng,
            rng_count: 1,
            life_1p: 10,
            life_2p: 10,
        }
    }

    fn input(seg: u16, ack: u32) -> Message {
        Message::Input(Input {
            seg,
            ack,
            base: 0,
            lat: None,
            stamp: crate::wire::Stamp::NONE,
            count: 0,
            words: [0; MAX_WORDS],
        })
    }

    struct Pair {
        a: Link,
        b: Link,
        qa: Q,
        qb: Q,
        now: u32,
        /// Bが最初に送ったHELLO。接続後にAへもう一度渡す検査に使う。
        b_hello: Option<Vec<u8>>,
        /// Bが最初に送ったAGREE。接続後にAへもう一度渡し、Aに暗号化した返答を送らせる検査に使う。
        b_agree: Option<Vec<u8>>,
    }

    impl Pair {
        fn exchange(&mut self) -> (Vec<Recv>, Vec<Recv>) {
            let (mut ra, mut rb) = (Vec::new(), Vec::new());
            // 候補は1つずつなので宛先はいつも相手。宛先ごとに振り分ける形は`fault_matrix_*`で見る。
            self.qa.1.clear();
            self.qb.1.clear();
            for bytes in std::mem::take(&mut self.qa.0) {
                rb.push(
                    self.b
                        .on_datagram(addr(PORT_A), &bytes, self.now, &mut self.qb),
                );
            }
            for bytes in std::mem::take(&mut self.qb.0) {
                if self.b_hello.is_none()
                    && matches!(dec(&bytes).map(|p| p.msg), Ok(Message::Hello(_)))
                {
                    self.b_hello = Some(bytes.clone());
                }
                if self.b_agree.is_none()
                    && matches!(dec(&bytes).map(|p| p.msg), Ok(Message::Agree { .. }))
                {
                    self.b_agree = Some(bytes.clone());
                }
                ra.push(
                    self.a
                        .on_datagram(addr(PORT_B), &bytes, self.now, &mut self.qa),
                );
            }
            (ra, rb)
        }

        fn connect() -> Pair {
            Pair::connect_links(link(PORT_B, 1), link(PORT_A, 2))
        }

        /// 望む同期方式を設定してから接続する。Aはゲスト、Bはホスト。Rは各自の設定なので揃えない（A = 3、B = 12）。
        fn connect_modes(wa: ModeWish, wb: ModeWish) -> Pair {
            let (mut a, mut b) = (link(PORT_B, 1), link(PORT_A, 2));
            a.set_mode(wa, 3);
            b.set_mode(wb, 12);
            Pair::connect_links(a, b)
        }

        fn connect_links(a: Link, b: Link) -> Pair {
            let mut p = Pair {
                a,
                b,
                qa: Q::default(),
                qb: Q::default(),
                now: 0,
                b_hello: None,
                b_agree: None,
            };
            for _ in 0..200 {
                p.now += 1;
                p.a.poll(p.now, &mut p.qa);
                p.b.poll(p.now, &mut p.qb);
                p.exchange();
                if p.a.connected().is_some() && p.b.connected().is_some() {
                    break;
                }
            }
            assert!(
                p.a.connected().is_some() && p.b.connected().is_some(),
                "繋がらない"
            );
            for _ in 0..4 {
                p.exchange();
            }
            p.qa.0.clear();
            p.qb.0.clear();
            p
        }

        fn ca(&mut self) -> &mut Connected {
            self.a.connected_mut().expect("A は繋がっている")
        }
    }

    /// 候補が3つあってもPROBEの列は相手のHELLOの送信元へだけ10通送る。HELLOは3つ全部へ送る。相手がホストの決め方を使わなければPROBEは送らない。
    #[test]
    fn probes_go_only_to_the_source_of_the_peer_hello() {
        use crate::host_pick::{PROBE_COUNT, Setup};
        let cands = [addr(40_101), addr(PORT_B), addr(40_103)];
        for peer_picks in [true, false] {
            let mut a = Link::new(
                Config {
                    handshake: hs_cfg(1),
                    secret: SECRET,
                    peers: Candidates::from_addrs(&cands).unwrap(),
                    key_seed: seed_of(1),
                },
                0,
            );
            a.set_host_pick(Some(Setup::new(crate::nat::NatMark::UNKNOWN)));
            let mut q = Q::default();
            a.poll(1, &mut q);
            let hello_to: Vec<SocketAddr> = q.1.clone();
            assert_eq!(hello_to, cands, "効く期間: HELLO は候補の全部へ");
            q.0.clear();
            q.1.clear();
            let Message::Hello(mut h) = hello(2) else {
                unreachable!("HELLO");
            };
            h.host_pick = peer_picks;
            a.on_datagram(addr(PORT_B), &enc(SID, &Message::Hello(h)), 2, &mut q);
            let probes: Vec<SocketAddr> =
                q.0.iter()
                    .zip(&q.1)
                    .filter(|(b, _)| wire::peek_is_probe(b))
                    .map(|(_, to)| *to)
                    .collect();
            let want = if peer_picks {
                vec![addr(PORT_B); usize::from(PROBE_COUNT)]
            } else {
                Vec::new()
            };
            assert_eq!(probes, want, "相手が名乗る: {peer_picks}");
        }
    }

    fn probes_to(q: &Q, to: SocketAddr) -> usize {
        q.0.iter()
            .zip(&q.1)
            .filter(|(b, t)| **t == to && wire::peek_is_probe(b))
            .count()
    }

    /// ホストの決め方を使う相手のHELLO（nonce 2）。
    fn picking_hello() -> Message {
        let Message::Hello(mut h) = hello(2) else {
            unreachable!("HELLO");
        };
        h.host_pick = true;
        Message::Hello(h)
    }

    /// 候補にない送信元のHELLOへ送るPROBEの列は`Link`がある間に1列だけ。送信元や公開鍵を替えたHELLOが続いても2列目は送らない。
    /// その1列では`take_probe`の1回を使わないので候補から届いた本物の相手のHELLOへも列を送る。
    /// ポートを付け替えられた本物の相手には最初のHELLOで送り、そこからHELLO_ACKが届いて学んだときには送り直さない。
    #[test]
    fn an_unlisted_source_gets_one_probe_train_per_link_and_the_real_peer_keeps_its_own() {
        use crate::host_pick::{PROBE_COUNT, Setup};
        let full = usize::from(PROBE_COUNT);
        let picker = |peer: u16| {
            let mut l = link(peer, 1);
            l.set_host_pick(Some(Setup::new(crate::nat::NatMark::UNKNOWN)));
            let mut q = Q::default();
            l.poll(1, &mut q);
            l
        };
        let (spoofed, other) = (addr(50_000), addr(50_001));

        let mut a = picker(PORT_B);
        let mut q = Q::default();
        a.on_datagram(spoofed, &enc(SID, &picking_hello()), 2, &mut q);
        assert_eq!(
            a.hello_sent_unlisted(),
            1,
            "効く期間: 候補に無い送り元の HELLO を受けた"
        );
        assert_eq!(probes_to(&q, spoofed), full);
        a.on_datagram(spoofed, &enc(SID, &picking_hello()), 3, &mut q);
        a.on_datagram(other, &enc(SID, &picking_hello()), 4, &mut q);
        assert_eq!((probes_to(&q, spoofed), probes_to(&q, other)), (full, 0));
        a.on_datagram(addr(PORT_B), &enc(SID, &picking_hello()), 5, &mut q);
        assert_eq!(
            probes_to(&q, addr(PORT_B)),
            full,
            "本物の相手の列が残っていない"
        );
        assert_eq!(a.recv_counts().probe_trains, 2);

        let mut c = picker(PORT_B);
        let mut q = Q::default();
        for i in 0..5 {
            let Message::Hello(mut h) = picking_hello() else {
                unreachable!("HELLO");
            };
            h.public = public_of(100 + i);
            c.on_datagram(spoofed, &enc(SID, &Message::Hello(h)), 2 + i as u32, &mut q);
        }
        assert_eq!(c.hs.counters().rekeyed, 4, "効く期間: 鍵の替え直しを受けた");
        assert_eq!(probes_to(&q, spoofed), full);
        assert_eq!(c.recv_counts().probe_trains, 1);

        let moved = addr(40_102);
        let mut b = picker(PORT_B);
        let mut q = Q::default();
        b.on_datagram(moved, &enc(SID, &picking_hello()), 2, &mut q);
        assert_eq!(
            probes_to(&q, moved),
            full,
            "付け替えたポートへ最初の HELLO で送らない"
        );
        let ack = Message::HelloAck {
            echo_nonce: 1,
            role_nonce: 2,
            public: public_of(2),
            echo_public: public_of(1),
        };
        b.on_datagram(moved, &enc(SID, &ack), 3, &mut q);
        assert_eq!(b.recv_counts().learned, 1);
        assert_eq!(probes_to(&q, moved), full, "学んだ送り元へ列を送り直した");
        assert_eq!(b.recv_counts().probe_trains, 1);
    }

    /// 候補の1つを送信元に偽り、公開鍵だけを替えたHELLOを続けて送る。候補には別の人のアドレスが載っていることもある。
    /// その送信元へ向かうPROBEの列は`MAX_PROBE_TRAINS`本で止まる。
    #[test]
    fn rekeyed_hellos_from_a_spoofed_listed_source_get_at_most_the_train_cap() {
        use crate::host_pick::{MAX_PROBE_TRAINS, PROBE_COUNT, Setup};
        let victim = addr(50_000);
        let mut a = Link::new(
            Config {
                handshake: hs_cfg(1),
                secret: SECRET,
                peers: Candidates::from_addrs(&[addr(PORT_B), victim]).unwrap(),
                key_seed: seed_of(1),
            },
            0,
        );
        a.set_host_pick(Some(Setup::new(crate::nat::NatMark::UNKNOWN)));
        let mut q = Q::default();
        a.poll(1, &mut q);
        q.0.clear();
        q.1.clear();
        let rounds = MAX_PROBE_TRAINS * 3;
        let cap_probes = MAX_PROBE_TRAINS as usize * usize::from(PROBE_COUNT);
        for i in 0..rounds {
            let Message::Hello(mut h) = hello(2) else {
                unreachable!("HELLO");
            };
            h.host_pick = true;
            h.public = public_of(100 + u64::from(i));
            a.on_datagram(victim, &enc(SID, &Message::Hello(h)), 2 + i, &mut q);
            if i + 1 == MAX_PROBE_TRAINS {
                assert_eq!(
                    probes_to(&q, victim),
                    cap_probes,
                    "効く期間: 上限までは送る"
                );
            }
        }
        let c = a.recv_counts();
        assert_eq!(a.hs.counters().rekeyed, rounds - 1, "鍵の替え直しを受けた");
        assert_eq!(probes_to(&q, victim), cap_probes);
        assert_eq!(c.probe_trains, MAX_PROBE_TRAINS);
        assert_eq!(c.probe_trains_refused, rounds - MAX_PROBE_TRAINS);
    }

    /// 接続した後のPROBEはタグを検証する前に捨てる。タグの壊れたPROBEは`bad_tag`でなく`late_probes`に数える。
    #[test]
    fn a_probe_after_connecting_is_dropped_before_the_tag() {
        let mut p = Pair::connect();
        let mut probe = enc(SID, &Message::Probe { seq: 0 });
        let last = probe.len() - 1;
        probe[last] ^= 0xFF;
        p.a.on_datagram(addr(PORT_B), &probe, p.now + 1, &mut p.qa);
        let c = p.a.recv_counts();
        assert_eq!((c.late_probes, c.bad_tag), (1, 0), "{c:?}");
        // PROBE以外の壊れたパケットは接続した後も`bad_tag`に数える。
        let mut bad = enc(SID, &hello(2));
        let last = bad.len() - 1;
        bad[last] ^= 0xFF;
        p.a.on_datagram(addr(PORT_B), &bad, p.now + 2, &mut p.qa);
        assert_eq!(p.a.recv_counts().bad_tag, 1);
    }

    /// 接続後にBから`msg`だけが20 msごとに届いたときのAの生存の状態と何も届いていない長さ。
    fn alive_on_only(msg: &Message, ms: u32) -> (liveness::State, u32) {
        let mut p = Pair::connect();
        let bytes = enc(SID, msg);
        let end = p.now + ms;
        while p.now < end {
            p.now += 20;
            p.a.on_datagram(addr(PORT_B), &bytes, p.now, &mut p.qa);
            p.a.poll(p.now, &mut p.qa);
        }
        let live = p.a.connected().unwrap().liveness();
        (live.state(), live.quiet_ms(p.now))
    }

    #[test]
    fn a_restarted_peer_with_the_same_code_does_not_keep_the_old_connection_alive() {
        let ack = |public| Message::HelloAck {
            echo_nonce: 1,
            role_nonce: 2,
            public,
            echo_public: public_of(1),
        };
        let Message::Hello(mut other_key) = hello(2) else {
            unreachable!("HELLO");
        };
        other_key.public = public_of(77);
        for (msg, alive) in [
            (hello(2), true),
            (ack(public_of(2)), true),
            (Message::Hello(other_key), false),
            (hello(3), false),
            (ack(public_of(77)), false),
        ] {
            let (_, quiet) = alive_on_only(&msg, 5_000);
            assert_eq!(quiet < 100, alive, "{msg:?}: {quiet} ms");
        }
        let (state, _) = alive_on_only(&Message::Hello(other_key), 61_000);
        assert_eq!(state, liveness::State::Dead);
    }

    #[test]
    fn only_a_link_without_candidates_waits_past_the_retry_window() {
        const WINDOW: u32 = 60_000;
        for (peers, waits) in [
            (Candidates::EMPTY, true),
            (Candidates::from_addrs(&[addr(PORT_B)]).unwrap(), false),
        ] {
            let mut a = Link::new(
                Config {
                    handshake: hs_cfg(1),
                    secret: SECRET,
                    peers,
                    key_seed: seed_of(1),
                },
                0,
            );
            a.set_retry_window(WINDOW);
            let mut q = Q::default();
            for now in (0..WINDOW * 3).step_by(100) {
                a.poll(now, &mut q);
                let waiting = a.handshake_state() == handshake::State::Connecting;
                assert!(waiting || (!waits && now >= WINDOW), "{now} ms で終わった");
            }
            assert_eq!(a.handshake_state() == handshake::State::Connecting, waits);
            assert_eq!(a.restarts().count == 0, waits);
        }
    }

    #[test]
    fn two_links_connect_with_opposite_roles_and_seats() {
        let p = Pair::connect();
        let (a, b) = (p.a.connected().unwrap(), p.b.connected().unwrap());
        assert_ne!(a.role(), b.role());
        assert_ne!(a.seat(), b.seat());
        assert_eq!(a.lockstep().delay(), b.lockstep().delay());
        assert_eq!(a.established().peer_name.as_str(), "t");
    }

    #[test]
    fn hello_counts_follow_what_was_sent_per_candidate_kind() {
        struct Count(Vec<(SocketAddr, bool)>);
        impl Outlet for Count {
            fn send(&mut self, to: SocketAddr, bytes: &[u8]) {
                let hello = dec(bytes).is_ok_and(|p| matches!(p.msg, Message::Hello(_)));
                self.0.push((to, hello));
            }
        }
        let lan: SocketAddr = "192.168.9.5:40010".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::1]:40011".parse().unwrap();
        let cfg = Config {
            handshake: hs_cfg(1),
            secret: SECRET,
            peers: Candidates::from_addrs(&[addr(PORT_B), lan, v6]).unwrap(),
            key_seed: seed_of(1),
        };
        let mut a = Link::new(cfg, 0);
        assert_eq!(a.hello_sent(), [0; KIND_SLOTS], "送る前に数えた");
        assert_eq!(a.peer_candidate_counts(), [1, 1, 0, 1]);
        let mut out = Count(Vec::new());
        for now in 0..200 {
            a.poll(now, &mut out);
        }
        let per = |ip: fn(&SocketAddr) -> bool| {
            u32::try_from(out.0.iter().filter(|(t, h)| *h && ip(t)).count()).unwrap()
        };
        let want = [
            per(|t| t.ip().is_loopback()),
            per(|t| t.ip().is_ipv4() && !t.ip().is_loopback()),
            0,
            per(|t| t.ip().is_ipv6()),
        ];
        assert!(
            want[0] > 1 && want[0] == want[1] && want[1] == want[3],
            "{want:?}"
        );
        assert_eq!(a.hello_sent(), want);
        // 経路が決まった後のHELLOはその経路の種類にだけ数える。
        // 経路が決まった後にHELLOを送るのは手順が時間切れで引き継ぎ（`Restart::Resume`）になったときだけなのでその状況を作る。
        // AがBのアドレスへ送ったものだけをBへ渡し、Bの返答のうちAGREEだけをAへ渡さない。
        a.set_retry_window(60_000);
        let mut b = link(PORT_A, 2);
        let mut at_restart: Option<([u32; KIND_SLOTS], u32)> = None;
        let mut hello_after = 0u32;
        for now in 300..30_000u32 {
            let mut qa = Q::default();
            let mut qb = Q::default();
            a.poll(now, &mut qa);
            b.poll(now, &mut qb);
            let to_b: Vec<Vec<u8>> =
                qa.0.iter()
                    .zip(&qa.1)
                    .filter(|(_, t)| **t == addr(PORT_B))
                    .map(|(x, _)| x.clone())
                    .collect();
            for x in to_b {
                b.on_datagram(addr(PORT_A), &x, now, &mut qb);
            }
            for x in std::mem::take(&mut qb.0) {
                if !matches!(dec(&x).map(|p| p.msg), Ok(Message::Agree { .. })) {
                    a.on_datagram(addr(PORT_B), &x, now, &mut Count(Vec::new()));
                }
            }
            if at_restart.is_some() {
                hello_after += u32::try_from(
                    qa.0.iter()
                        .filter(|x| matches!(dec(x).map(|p| p.msg), Ok(Message::Hello(_))))
                        .count(),
                )
                .unwrap();
            }
            if a.restarts().count >= 1 && at_restart.is_none() {
                at_restart = Some((a.hello_sent(), now));
            }
            if at_restart.is_some_and(|(_, t)| now >= t + 200) {
                break;
            }
        }
        let (at_restart, _) = at_restart.expect("作り直しが起きていない");
        assert_eq!(
            a.path(),
            Some(addr(PORT_B)),
            "経路を採ったまま作り直せていない"
        );
        assert_eq!(
            a.restarts().last.map(|l| l.1),
            Some(Restart::Resume),
            "引き継ぐ形の作り直しでない"
        );
        let end = a.hello_sent();
        assert!(
            hello_after > 0,
            "作り直しの後に HELLO を送っていない（この検査が何も見ていない）"
        );
        assert_eq!(
            (end[1], end[2], end[3]),
            (at_restart[1], at_restart[2], at_restart[3]),
            "採った後の HELLO を、採っていない経路の欄へ数えた: {at_restart:?} → {end:?}"
        );
        assert_eq!(
            end[0] - at_restart[0],
            hello_after,
            "採った後の HELLO の数が送った数と合わない"
        );
    }

    // ================= rollback のモード =================

    #[test]
    fn the_box_builds_the_rollback_machine_when_either_wishes_it() {
        let (dl, rb) = (ModeWish::DELAY, ModeWish::rollback);
        for (wa, wb, want) in [
            (rb(5), rb(4), Mode::Rollback),
            (rb(5), dl, Mode::Rollback),
            (dl, rb(4), Mode::Rollback),
            (dl, dl, Mode::Delay),
        ] {
            let tag = format!("A {:?} × B {:?}", wa.mode, wb.mode);
            let p = Pair::connect_modes(wa, wb);
            let (a, b) = (p.a.connected().unwrap(), p.b.connected().unwrap());
            assert_eq!(b.role(), Role::Host, "{tag}");
            for (c, who, r) in [(a, "A", 3u8), (b, "B", 12)] {
                assert_eq!(c.mode(), want, "{tag} {who}");
                match want {
                    Mode::Rollback => {
                        let cfg = c.rollback().expect("rollback の状態機械").config();
                        assert_eq!(cfg.mode(), Mode::Rollback, "{tag} {who}");
                        assert_eq!(
                            cfg.delay(),
                            wb.rollback_delay,
                            "{tag} {who}: D はホスト（B）の値"
                        );
                        assert_eq!(cfg.max_ahead(), r, "{tag} {who}: R は各自の値");
                        assert_eq!(cfg.seat(), c.seat(), "{tag} {who}");
                    }
                    Mode::Delay => {
                        assert!(c.rollback().is_none(), "{tag} {who}");
                        assert_eq!(
                            c.lockstep().delay(),
                            2,
                            "{tag} {who}: 希望 latency 2 の大きい方"
                        );
                    }
                }
            }
        }
    }

    struct NoGame {
        last: u32,
        rows: Vec<(u32, u16, u16)>,
        checks: Vec<Check>,
        predicted: u32,
    }

    impl Window for NoGame {
        fn save(&mut self, _: u32) {}
        fn restore(&mut self, _: u32) {}
        fn tick(&mut self, t: rollback::Tick) -> rollback::TickReport {
            if t.kind == rollback::TickKind::Predicted {
                self.predicted += 1;
            }
            rollback::TickReport {
                boundary: t.frame == self.last,
            }
        }
        fn check_values(&mut self) -> rollback::CheckValues {
            rollback::CheckValues::default()
        }
        fn confirmed(&mut self, f: u32, p1: u16, p2: u16) {
            self.rows.push((f, p1, p2));
        }
        fn check(&mut self, c: &Check) {
            self.checks.push(*c);
        }
    }

    #[test]
    fn a_rollback_connection_confirms_the_same_rows_and_refuses_latency_switches() {
        const LAST: u32 = 90;
        const LAG: u32 = 3;
        let mut p = Pair::connect_modes(ModeWish::rollback(1), ModeWish::rollback(1));
        assert_eq!(
            p.ca().request_delay(4),
            Err(LatError::RollbackMode),
            "rollback のモードで切替を受け付けた"
        );
        let word = |who: usize, f: u32| 0x100 * (who as u16 + 1) + (f as u16 & 0xFF) + 1;
        let mut wins = [0, 1].map(|_| NoGame {
            last: LAST,
            rows: Vec::new(),
            checks: Vec::new(),
            predicted: 0,
        });
        let mut flight: Vec<(u32, usize, Vec<u8>)> = Vec::new();
        let mut ended = [false; 2];
        for _ in 0..2_000 {
            p.now += 1;
            let now = p.now;
            for (who, win) in wins.iter_mut().enumerate() {
                let (l, q) = if who == 0 {
                    (&mut p.a, &mut p.qa)
                } else {
                    (&mut p.b, &mut p.qb)
                };
                let c = l.connected_mut().unwrap();
                if ended[who] {
                    continue;
                }
                if !c.captured() {
                    let f = c.frame();
                    c.capture(word(who, f), now, q).unwrap();
                }
                if c.rollback_input_point(win, now, q) == Some(rollback::Step::SceneEnd) {
                    ended[who] = true;
                    continue;
                }
                c.rollback_post_present(win);
                ended[who] = c.rollback().unwrap().scene_ended();
            }
            for (who, q) in [(0usize, &mut p.qa), (1, &mut p.qb)] {
                for bytes in q.0.drain(..) {
                    flight.push((now + LAG, 1 - who, bytes));
                }
                q.1.clear();
            }
            let (due, keep): (Vec<_>, Vec<_>) = flight.into_iter().partition(|x| x.0 <= now);
            flight = keep;
            for (_, to, bytes) in due {
                let (l, q, from) = if to == 0 {
                    (&mut p.a, &mut p.qa, PORT_B)
                } else {
                    (&mut p.b, &mut p.qb, PORT_A)
                };
                l.on_datagram(addr(from), &bytes, now, q);
            }
            if ended == [true, true] {
                break;
            }
        }
        assert_eq!(ended, [true, true], "場面の終わりに届かない");
        // 比べる相手は台本の入力ワードから手で組み立てる。D = 1 なのでフレーム0は0、フレームfは両者の f − 1 の入力ワード。
        let seat_a = p.a.connected().unwrap().seat();
        let want: Vec<(u32, u16, u16)> = (0..=LAST)
            .map(|f| {
                let (wa, wb) = if f == 0 {
                    (0, 0)
                } else {
                    (word(0, f - 1), word(1, f - 1))
                };
                match seat_a {
                    Seat::P1 => (f, wa, wb),
                    Seat::P2 => (f, wb, wa),
                }
            })
            .collect();
        assert_eq!(wins[0].rows, want, "A の確定の列");
        assert_eq!(wins[1].rows, want, "B の確定の列");
        for w in &wins {
            let frames: Vec<u32> = w.checks.iter().map(|c| c.frame).collect();
            assert_eq!(frames, vec![0, 30, 60, 90]);
        }
        // 予測と進め直しが本当に起きたかを見る。パケットを遅らせないと0のまま通ってしまう。
        for (who, l) in [("A", &p.a), ("B", &p.b)] {
            let s = l.connected().unwrap().rollback().unwrap().stats();
            assert!(s.live_predicted > 0 && s.resims > 0, "{who}: {s:?}");
            assert_eq!(s.faults, 0, "{who}");
        }
        assert!(wins.iter().all(|w| w.predicted > 0));
        let c = p.ca();
        let before = c.counts().input_rejected;
        let mut words = [0u16; MAX_WORDS];
        words[0] = 0x7777;
        let bad = Message::Input(Input {
            seg: c.seg(),
            ack: 0,
            base: c.rollback().unwrap().remote_next(),
            lat: Some(wire::LatChange { frame: 0, delay: 3 }),
            stamp: crate::wire::Stamp::NONE,
            count: 1,
            words,
        });
        let r =
            p.a.on_datagram(addr(PORT_B), &enc_to(&p.a, SID, &bad), p.now, &mut p.qa);
        assert_eq!(r, Recv::Nothing);
        assert_eq!(p.ca().counts().input_rejected, before + 1);
        let c = p.ca().counts();
        let (a_role, b_role) = (p.ca().role(), p.b.connected().unwrap().role());
        assert_ne!(a_role, b_role);
        let bad_to_b = Message::Input(Input {
            seg: p.b.connected().unwrap().seg(),
            ack: 0,
            base: p.b.connected().unwrap().rollback().unwrap().remote_next(),
            lat: Some(wire::LatChange { frame: 0, delay: 3 }),
            stamp: crate::wire::Stamp::NONE,
            count: 1,
            words,
        });
        let r = p.b.on_datagram(
            addr(PORT_A),
            &enc_to(&p.b, SID, &bad_to_b),
            p.now,
            &mut p.qb,
        );
        assert_eq!(r, Recv::Nothing);
        let cb = p.b.connected().unwrap().counts();
        for (role, c) in [(a_role, c), (b_role, cb)] {
            match role {
                Role::Host => assert_eq!((c.input_guest_lat, c.input_bad_lat), (1, 0)),
                Role::Guest => assert_eq!((c.input_guest_lat, c.input_bad_lat), (0, 1)),
            }
        }
    }

    // ================= 同期方式の切替（キャラセレクトのTab）=================

    fn word_of(who: usize, f: u32) -> u16 {
        0x100 * (who as u16 + 1) + (f as u16 & 0xFF) + 1
    }

    /// Dが一定のマッチの確定した入力の列。台本の入力ワードから手で組み立てて比べる相手にする。
    /// フレームfは両者の f − D の入力ワード。f < D は0。
    fn ref_rows(seat_a: Seat, d: u32, last: u32) -> Vec<(u32, u16, u16)> {
        (0..=last)
            .map(|f| {
                let (wa, wb) = if f < d {
                    (0, 0)
                } else {
                    (word_of(0, f - d), word_of(1, f - d))
                };
                match seat_a {
                    Seat::P1 => (f, wa, wb),
                    Seat::P2 => (f, wb, wa),
                }
            })
            .collect()
    }

    fn play_match(p: &mut Pair, last: u32, lag: u32) -> [Vec<(u32, u16, u16)>; 2] {
        let rolled = p.a.connected().unwrap().rollback().is_some();
        assert_eq!(
            rolled,
            p.b.connected().unwrap().rollback().is_some(),
            "両者の形式が揃っていない"
        );
        let mut wins = [0, 1].map(|_| NoGame {
            last,
            rows: Vec::new(),
            checks: Vec::new(),
            predicted: 0,
        });
        let mut delay_rows: [Vec<(u32, u16, u16)>; 2] = [Vec::new(), Vec::new()];
        let seats = [
            p.a.connected().unwrap().seat(),
            p.b.connected().unwrap().seat(),
        ];
        let mut flight: Vec<(u32, usize, Vec<u8>)> = Vec::new();
        let mut ended = [false; 2];
        for _ in 0..4_000 {
            p.now += 1;
            let now = p.now;
            for (who, win) in wins.iter_mut().enumerate() {
                if ended[who] {
                    continue;
                }
                let (l, q) = if who == 0 {
                    (&mut p.a, &mut p.qa)
                } else {
                    (&mut p.b, &mut p.qb)
                };
                let c = l.connected_mut().unwrap();
                if !c.captured() {
                    let f = c.frame();
                    match c.capture(word_of(who, f), now, q) {
                        Ok(()) | Err(CaptureError::NoDelay | CaptureError::AlreadyCaptured) => {}
                        Err(e) => panic!("{e:?}"),
                    }
                }
                if rolled {
                    if c.rollback_input_point(win, now, q) == Some(rollback::Step::SceneEnd) {
                        ended[who] = true;
                        continue;
                    }
                    c.rollback_post_present(win);
                    ended[who] = c.rollback().is_some_and(Rollback::scene_ended);
                } else if let Some(a) = c.advance(now, q) {
                    let row = match seats[who] {
                        Seat::P1 => (a.frame, a.local, a.remote),
                        Seat::P2 => (a.frame, a.remote, a.local),
                    };
                    delay_rows[who].push(row);
                    ended[who] = a.frame == last;
                }
            }
            for (who, q) in [(0usize, &mut p.qa), (1, &mut p.qb)] {
                for bytes in q.0.drain(..) {
                    flight.push((now + lag, 1 - who, bytes));
                }
                q.1.clear();
            }
            let (due, keep): (Vec<_>, Vec<_>) = flight.into_iter().partition(|x| x.0 <= now);
            flight = keep;
            for (_, to, bytes) in due {
                let (l, q, from) = if to == 0 {
                    (&mut p.a, &mut p.qa, PORT_B)
                } else {
                    (&mut p.b, &mut p.qb, PORT_A)
                };
                l.on_datagram(addr(from), &bytes, now, q);
            }
            if ended == [true, true] {
                break;
            }
        }
        assert_eq!(ended, [true, true], "場面の終わりに届かない");
        if rolled {
            let [w0, w1] = wins;
            [w0.rows, w1.rows]
        } else {
            delay_rows
        }
    }

    fn next_seg(p: &mut Pair) -> u16 {
        let next = p.a.connected().unwrap().seg().wrapping_add(1);
        p.ca().begin_seg(next);
        p.b.connected_mut().unwrap().begin_seg(next);
        next
    }

    /// 両者の同期方式を同じ値で切り替える。DLLではSTEPを適用したtickにそれぞれが呼ぶ。Aが求めた切替として`by_peer`を渡す（A = false、B = true）。
    fn switch_both(p: &mut Pair, v: FormatValue) -> [FormatSwitch; 2] {
        let a = p.ca().switch_format(v, false);
        let b = p.b.connected_mut().unwrap().switch_format(v, true);
        [a, b]
    }

    #[test]
    fn a_format_switch_runs_the_next_match_in_the_new_format_on_both_sides() {
        const LAST: u32 = 40;
        let mut p = Pair::connect_modes(ModeWish::DELAY, ModeWish::DELAY);
        for (who, l) in [("A", &p.a), ("B", &p.b)] {
            let c = l.connected().unwrap();
            assert!(c.rollback_able(), "{who}: 両者ができるのに替えられない組");
            assert_eq!(c.mode(), Mode::Delay, "{who}");
        }
        let seat_a = p.a.connected().unwrap().seat();
        // マッチ0（seg 0）: delay方式・D 2（両者が望んだディレイも2）。
        let rows = play_match(&mut p, LAST, 3);
        assert_eq!(rows[0], ref_rows(seat_a, 2, LAST), "A 試合 0");
        assert_eq!(rows[1], ref_rows(seat_a, 2, LAST), "B 試合 0");
        let seg = next_seg(&mut p);
        assert_eq!(seg, 1);
        // マッチ1（seg 1）: rollback・D 1。
        let to_rb = FormatValue {
            mode: Mode::Rollback,
            delay: 1,
            auto: false,
        };
        let r = switch_both(&mut p, to_rb);
        let changed = FormatSwitch::Changed {
            from: Mode::Delay,
            to: Mode::Rollback,
        };
        assert_eq!(r, [changed, changed]);
        for (who, l) in [("A", &p.a), ("B", &p.b)] {
            let c = l.connected().unwrap();
            assert_eq!(c.mode(), Mode::Rollback, "{who}");
            assert_eq!(c.seg(), 1, "{who}: 眠っていた機械の seg が揃っていない");
            assert_eq!(
                c.established().mode,
                Mode::Delay,
                "{who}: 繋がったときの値は残る"
            );
            assert_eq!(c.delay_known(), c.role() == Role::Host, "{who}");
        }
        let rows = play_match(&mut p, LAST, 3);
        assert_eq!(rows[0], ref_rows(seat_a, 1, LAST), "A 試合 1");
        assert_eq!(rows[1], ref_rows(seat_a, 1, LAST), "B 試合 1");
        for (who, l) in [("A", &p.a), ("B", &p.b)] {
            let s = l.connected().unwrap().rollback().unwrap().stats();
            assert!(
                s.live_predicted > 0 && s.resims > 0,
                "{who}: rollback で走っていない {s:?}"
            );
            assert_eq!(s.faults, 0, "{who}");
        }
        next_seg(&mut p);
        // マッチ2（seg 2）: delay方式・D 3。
        let to_dl = FormatValue {
            mode: Mode::Delay,
            delay: 3,
            auto: false,
        };
        let back = FormatSwitch::Changed {
            from: Mode::Rollback,
            to: Mode::Delay,
        };
        assert_eq!(switch_both(&mut p, to_dl), [back, back]);
        for l in [&p.a, &p.b] {
            assert_eq!(l.connected().unwrap().lockstep().delay(), 3);
        }
        let rows = play_match(&mut p, LAST, 3);
        assert_eq!(rows[0], ref_rows(seat_a, 3, LAST), "A 試合 2");
        assert_eq!(rows[1], ref_rows(seat_a, 3, LAST), "B 試合 2");
        next_seg(&mut p);
        // マッチ3（seg 3）: またrollback・D 0。
        let to_rb0 = FormatValue {
            mode: Mode::Rollback,
            delay: 0,
            auto: false,
        };
        assert_eq!(switch_both(&mut p, to_rb0), [changed, changed]);
        let rows = play_match(&mut p, LAST, 3);
        assert_eq!(rows[0], ref_rows(seat_a, 0, LAST), "A 試合 3");
        assert_eq!(rows[1], ref_rows(seat_a, 0, LAST), "B 試合 3");
        let fs = p.b.connected().unwrap().format_stats();
        assert_eq!((fs.applied, fs.changed, fs.refused), (3, 3, 0));
        let last = fs.log[(fs.applied as usize - 1) % FORMAT_LOG];
        assert_eq!(
            (last.seg, last.value, last.from, last.by_peer),
            (3, to_rb0, Mode::Delay, true)
        );
    }

    #[test]
    fn a_format_switch_before_the_first_match_uses_the_step_d_in_seg_zero() {
        const LAST: u32 = 30;
        for (from, to, d) in [
            (Mode::Delay, Mode::Rollback, 3u8),
            (Mode::Rollback, Mode::Delay, 0),
        ] {
            let tag = format!("{from:?} → {to:?} D {d}");
            let wish = |m: Mode| match m {
                Mode::Delay => ModeWish::DELAY,
                Mode::Rollback => ModeWish::rollback(1),
            };
            let mut p = Pair::connect_modes(wish(from), wish(from));
            assert_eq!(p.ca().seg(), 0, "{tag}");
            let v = FormatValue {
                mode: to,
                delay: d,
                auto: false,
            };
            let r = switch_both(&mut p, v);
            assert!(
                r.iter().all(|x| matches!(x, FormatSwitch::Changed { .. })),
                "{tag}"
            );
            for l in [&p.a, &p.b] {
                let c = l.connected().unwrap();
                assert!(c.delay_known(), "{tag}: seg 0 のゲストが D を知らない");
                assert_eq!(c.seg_delay(), d, "{tag}: 頭の D が STEP の値でない");
            }
            let seat_a = p.a.connected().unwrap().seat();
            let rows = play_match(&mut p, LAST, 3);
            assert_eq!(rows[0], ref_rows(seat_a, u32::from(d), LAST), "{tag} A");
            assert_eq!(rows[1], ref_rows(seat_a, u32::from(d), LAST), "{tag} B");
        }
    }

    #[test]
    fn the_previous_seg_reply_comes_from_the_machine_that_ran_that_seg() {
        // 3つ目の例は接続したときの同期方式と前のマッチの同期方式が違う。`prev_owner`の代わりに接続したときの値を使う誤りを検出する。
        for (initial, from, to) in [
            (Mode::Delay, Mode::Delay, Mode::Rollback),
            (Mode::Rollback, Mode::Rollback, Mode::Delay),
            (Mode::Delay, Mode::Rollback, Mode::Delay),
        ] {
            let tag = format!("{initial:?} 起動 {from:?} → {to:?}");
            let wish = |m: Mode| match m {
                Mode::Delay => ModeWish::DELAY,
                Mode::Rollback => ModeWish::rollback(2),
            };
            let mut p = Pair::connect_modes(wish(initial), wish(initial));
            if initial != from {
                let v = FormatValue {
                    mode: from,
                    delay: 2,
                    auto: false,
                };
                switch_both(&mut p, v);
            }
            assert_eq!(p.ca().mode(), from, "{tag}");
            play_match(&mut p, 12, 2);
            // Aだけがマッチを出る。Bは前のマッチのAの最後の入力ワードを待って4 msごとにINPUTを再送する。
            p.ca().begin_seg(1);
            let v = FormatValue {
                mode: to,
                delay: 1,
                auto: false,
            };
            assert!(matches!(
                p.ca().switch_format(v, false),
                FormatSwitch::Changed { .. }
            ));
            let owner_prev = match from {
                Mode::Delay => p.ca().lockstep().build_prev_input(),
                Mode::Rollback => p.ca().rb.as_ref().unwrap().build_prev_input(),
            }
            .expect("前の seg のバックアップ");
            assert_eq!(owner_prev.seg, 0, "{tag}");
            let late = Message::Input(Input {
                seg: 0,
                ack: 3,
                base: 0,
                lat: None,
                stamp: crate::wire::Stamp::NONE,
                count: 0,
                words: [0; MAX_WORDS],
            });
            p.qa.0.clear();
            let before = p.ca().counts();
            let r =
                p.a.on_datagram(addr(PORT_B), &enc_to(&p.a, SID, &late), p.now, &mut p.qa);
            assert_eq!(r, Recv::Nothing, "{tag}");
            let after = p.ca().counts();
            assert_eq!(after.input_prev_seg, before.input_prev_seg + 1, "{tag}");
            assert_eq!(
                after.input_prev_replies,
                before.input_prev_replies + 1,
                "{tag}: バックアップを返していない"
            );
            // 時刻は送るときに書き込まれるので比べない。
            let sent: Vec<Message> =
                p.qa.take()
                    .into_iter()
                    .map(|m| match m {
                        Message::Input(i) => Message::Input(Input {
                            stamp: crate::wire::Stamp::NONE,
                            ..i
                        }),
                        m => m,
                    })
                    .collect();
            assert_eq!(
                sent,
                vec![Message::Input(owner_prev)],
                "{tag}: 返したのが前の seg を動かした機械のバックアップでない"
            );
            let done = Message::Input(Input {
                seg: 0,
                ack: u32::from(u8::MAX),
                base: 0,
                lat: None,
                stamp: crate::wire::Stamp::NONE,
                count: 0,
                words: [0; MAX_WORDS],
            });
            p.qa.0.clear();
            p.a.on_datagram(addr(PORT_B), &enc_to(&p.a, SID, &done), p.now, &mut p.qa);
            assert!(p.qa.take().is_empty(), "{tag}: 受け取り済みの相手へ返した");
        }
    }

    #[test]
    fn a_pair_where_one_side_cannot_roll_back_refuses_the_switch() {
        for (a_can, b_can) in [(false, true), (true, false), (false, false)] {
            let tag = format!("A {a_can} × B {b_can}");
            let (mut a, mut b) = (link(PORT_B, 1), link(PORT_A, 2));
            a.set_mode(ModeWish::rollback(2), 3);
            b.set_mode(ModeWish::rollback(2), 3);
            a.set_can_rollback(a_can);
            b.set_can_rollback(b_can);
            let mut p = Pair::connect_links(a, b);
            let v = FormatValue {
                mode: Mode::Rollback,
                delay: 1,
                auto: false,
            };
            for (who, l) in [("A", &mut p.a), ("B", &mut p.b)] {
                let c = l.connected_mut().unwrap();
                assert_eq!(
                    c.mode(),
                    Mode::Delay,
                    "{tag} {who}: 片方ができないのに rollback と決めた"
                );
                assert!(!c.rollback_able(), "{tag} {who}");
                assert!(c.rollback().is_none(), "{tag} {who}");
                assert_eq!(
                    c.switch_format(v, false),
                    FormatSwitch::Refused,
                    "{tag} {who}"
                );
                assert_eq!(c.mode(), Mode::Delay, "{tag} {who}: 断ったのに替えた");
                let fs = c.format_stats();
                assert_eq!(
                    (fs.applied, fs.changed, fs.refused),
                    (0, 0, 1),
                    "{tag} {who}"
                );
            }
        }
        let mut p = Pair::connect_modes(ModeWish::DELAY, ModeWish::DELAY);
        let v = FormatValue {
            mode: Mode::Rollback,
            delay: 1,
            auto: false,
        };
        assert!(matches!(
            p.ca().switch_format(v, false),
            FormatSwitch::Changed { .. }
        ));
    }

    #[test]
    fn a_guest_press_of_the_same_value_still_lowers_the_hosts_auto_flag() {
        use crate::delay_pick::AUTO;
        for (wish, name) in [
            (ModeWish::DELAY, "delay 方式"),
            (ModeWish::rollback(2), "rollback"),
        ] {
            for guest_presses in [true, false] {
                let tag = format!("{name} ゲストが押す {guest_presses}");
                let mut p = Pair::connect_modes(wish, wish);
                assert_eq!(p.b.connected().unwrap().role(), Role::Host, "{tag}");
                p.b.connected_mut().unwrap().press_delay(AUTO);
                assert!(p.b.connected().unwrap().auto_on(), "{tag}: 旗が立たない");
                for _ in 0..8 {
                    p.now += 5;
                    p.a.poll(p.now, &mut p.qa);
                    p.b.poll(p.now, &mut p.qb);
                    p.exchange();
                }
                assert!(
                    p.ca().shown_auto(),
                    "{tag}: ゲストの画面に auto の印が出ない"
                );
                let d = p.ca().shown_delay_for(false);
                let mut q = Pair::connect_modes(wish, wish);
                for _ in 0..8 {
                    q.now += 5;
                    q.a.poll(q.now, &mut q.qa);
                    q.b.poll(q.now, &mut q.qb);
                    q.exchange();
                }
                assert!(!q.ca().shown_auto(), "{tag}");
                let qd = q.ca().shown_delay_for(false);
                assert_eq!(
                    q.ca().press_delay(qd),
                    lockstep::DelayPress::Unchanged,
                    "{tag}: 旗が降りているのに同じ値で要求した"
                );
                if guest_presses {
                    let r = p.ca().press_delay(d);
                    assert!(
                        matches!(r, lockstep::DelayPress::Asked { .. }),
                        "{tag}: 同じ値でも要求するはずが {r:?}"
                    );
                }
                play_match(&mut p, 30, 2);
                assert_eq!(
                    p.b.connected().unwrap().auto_on(),
                    !guest_presses,
                    "{tag}: ホストの旗"
                );
                if guest_presses {
                    // autoが無効になった後はゲストが押した値のまま変わらない。autoの見直しでディレイが変わったままにならない。
                    assert_eq!(
                        p.b.connected().unwrap().shown_delay(),
                        d,
                        "{tag}: 同じ値の要求で D が動いた"
                    );
                }
            }
        }
    }

    #[test]
    fn host_state_follows_the_format_after_a_switch() {
        let mut p = Pair::connect_modes(ModeWish::DELAY, ModeWish::DELAY);
        for _ in 0..3 {
            p.now += 1;
            p.a.poll(p.now, &mut p.qa);
            p.b.poll(p.now, &mut p.qb);
        }
        p.qa.0.clear();
        p.qb.0.clear();
        let v = FormatValue {
            mode: Mode::Rollback,
            delay: 4,
            auto: false,
        };
        switch_both(&mut p, v);
        p.now += 1;
        p.b.poll(p.now, &mut p.qb);
        p.a.poll(p.now, &mut p.qa);
        let hs: Vec<HostState> =
            p.qb.take()
                .into_iter()
                .filter_map(|m| match m {
                    Message::HostState(h) => Some(h),
                    _ => None,
                })
                .collect();
        assert_eq!(hs.len(), 1, "替えた tick に 1 通出る");
        assert_eq!(
            (hs[0].mode, hs[0].delay, hs[0].auto),
            (Mode::Rollback, 4, false)
        );
        assert!(
            p.qa.take()
                .iter()
                .all(|m| !matches!(m, Message::HostState(_))),
            "ゲストが HOST_STATE を送った"
        );
    }

    #[test]
    fn receive_gate_drops_foreign_bad_wrong_session_and_early_packets() {
        let mut a = link(PORT_B, 1);
        let mut q = Q::default();
        let ping = Message::Ping { send_time: 5 };
        let keys = DirKeys::from_raw([0x3F; 32], [0x3F; 32]);
        let enc = |sid: u32, m: &Message| seal_with(keys, sid, m);
        let r = a.on_datagram(addr(PORT_B + 1), &enc(SID, &ping), 1, &mut q);
        assert_eq!(r, Recv::Nothing);
        let r = a.on_datagram(addr(PORT_B), b"HGxx", 1, &mut q);
        assert_eq!(r, Recv::Nothing);
        let r = a.on_datagram(addr(PORT_B), &enc(SID ^ 1, &ping), 1, &mut q);
        assert_eq!(r, Recv::Nothing);
        // 鍵交換の前に届いた暗号化したパケットは復号せずに`before_keys`へ数える。
        let r = a.on_datagram(addr(PORT_B), &enc(SID, &ping), 1, &mut q);
        assert_eq!(r, Recv::Nothing);
        let c = a.recv_counts();
        let got = (
            c.datagrams_in,
            c.foreign,
            c.decode_errors,
            c.wrong_session,
            c.before_keys,
            c.before_established,
        );
        assert_eq!(got, (4, 1, 1, 1, 1, 0));
        assert!(q.0.is_empty(), "捨てたものに返した: {:?}", q.take());
        assert!(a.connected().is_none());
        assert_eq!(c.last_foreign, Some(addr(PORT_B + 1)));
    }

    #[test]
    fn last_foreign_is_the_latest_dropped_sender_only() {
        let mut a = link(PORT_B, 1);
        let mut q = Q::default();
        let ping = seal_with(
            DirKeys::from_raw([0x3F; 32], [0x3F; 32]),
            SID,
            &Message::Ping { send_time: 5 },
        );
        assert_eq!(a.recv_counts().last_foreign, None);
        a.on_datagram(addr(PORT_B + 1), &ping, 1, &mut q);
        a.on_datagram(addr(PORT_B + 2), &ping, 2, &mut q);
        a.on_datagram(addr(PORT_B), &ping, 3, &mut q);
        let c = a.recv_counts();
        assert_eq!((c.foreign, c.last_foreign), (2, Some(addr(PORT_B + 2))));
    }

    #[test]
    fn after_connecting_hello_goes_to_handshake_and_ping_to_liveness() {
        let mut p = Pair::connect();
        let hello = p.b_hello.clone().expect("B の HELLO を見た");
        let now = p.now;
        // こちらの確認が失われて相手がHELLOを再送してきた場合。接続後も返答する。
        p.a.on_datagram(addr(PORT_B), &hello, now, &mut p.qa);
        let sent = p.qa.take();
        assert!(
            sent.iter().any(|m| matches!(m, Message::HelloAck { .. })),
            "繋がった後の HELLO に HELLO_ACK を返していない: {sent:?}"
        );
        assert_eq!(p.a.recv_counts().before_established, 0);
        let ping = enc_to(&p.a, SID, &Message::Ping { send_time: 77 });
        p.a.on_datagram(addr(PORT_B), &ping, now, &mut p.qa);
        assert_eq!(p.qa.take(), vec![Message::Pong { send_time: 77 }]);
    }

    #[test]
    fn a_ping_marked_as_answered_gets_no_second_pong_but_still_counts_as_heard() {
        let mut p = Pair::connect();
        let t0 = p.now;
        let to_a = p.a.dir_keys().expect("繋がった").swapped();
        let ping = |t: u32| seal_with(to_a, SID, &Message::Ping { send_time: t });
        p.a.on_datagram_marked(addr(PORT_B), &ping(11), t0, true, &mut p.qa);
        assert_eq!(p.qa.take(), Vec::<Message>::new(), "PONG を重ねた");
        assert_eq!(p.ca().counts().pong_by_receiver, 1);
        // `pong_sent`がfalseならPONGを返す。上で返さなかったのが不具合ではないことの対照。
        p.a.on_datagram_marked(addr(PORT_B), &ping(12), t0, false, &mut p.qa);
        assert_eq!(p.qa.take(), vec![Message::Pong { send_time: 12 }]);
        assert_eq!(p.ca().counts().pong_by_receiver, 1);
        let mut t = t0;
        for k in 0..3 {
            t += 9_000;
            p.a.on_datagram_marked(addr(PORT_B), &ping(100 + k), t, true, &mut p.qa);
            p.a.poll(t, &mut p.qa);
        }
        assert_eq!(p.ca().liveness().state(), crate::liveness::State::Alive);
        p.qa.take();
        // 終えた後は`pong_sent`がtrueでもPINGにBYEを返す。受信スレッドがPONGをやめる前の1 tickは両方が出る。
        p.ca().close(ByeReason::Finished);
        p.a.poll(t, &mut p.qa);
        p.qa.take(); // closeの直後のBYE
        p.a.on_datagram_marked(addr(PORT_B), &ping(13), t, true, &mut p.qa);
        assert_eq!(p.qa.take(), vec![Message::Bye(ByeReason::Finished)]);
    }

    #[test]
    fn the_pong_rtt_is_taken_at_the_receive_time() {
        let mut p = Pair::connect();
        let t = p.now + 5_000;
        p.a.poll(t, &mut p.qa);
        let sent = p.qa.take();
        assert!(sent.contains(&Message::Ping { send_time: t }), "{sent:?}");
        let pong = enc_to(&p.a, SID, &Message::Pong { send_time: t });
        // 受けたのは t + 2。`Link`へ渡したのは t + 17（ゲームのスレッドの次のフレーム）。
        p.a.on_datagram_at(addr(PORT_B), &pong, t + 17, t + 2, false, &mut p.qa);
        assert_eq!(p.ca().liveness().rtt_ms(), Some(2));
        // 対照: 受けた時刻を渡さない`on_datagram_marked`は`now`で測る。
        p.a.on_datagram_marked(addr(PORT_B), &pong, t + 17, false, &mut p.qa);
        assert_eq!(p.ca().liveness().rtt_ms(), Some(17));
    }

    #[test]
    fn a_pong_refreshes_the_recommendation_and_the_auto_press_uses_it() {
        use crate::delay_pick::AUTO;
        use crate::lockstep::DelayPress;
        let mut p = Pair::connect();
        let first = p.ca().recommend_now();
        assert!(
            first.is_some(),
            "繋がった時の PING で測れている（検査の前提）"
        );
        let t = p.now + 5_000;
        p.a.poll(t, &mut p.qa);
        p.qa.take();
        let pong = enc_to(&p.a, SID, &Message::Pong { send_time: t });
        p.a.on_datagram_at(addr(PORT_B), &pong, t + 70, t + 70, false, &mut p.qa);
        assert_eq!(p.ca().liveness().rtt_ms(), Some(70));
        assert_eq!(p.ca().recommend_now(), Some(3), "70 ms → 2.1 フレーム → 3");
        // PONGを受けるだけで`ls`と`rb`の両方へ推奨値が渡る。70 msの推奨値は3、余裕の5 msを引いた65 msでは2。
        let want = Some(crate::delay_pick::Recommend { raw: 3, up: 2 });
        assert_eq!(p.ca().recommend_pair_now(), want);
        assert_eq!(p.ca().lockstep().recommend(), want);
        assert_eq!(p.ca().rollback().map_or(want, Rollback::recommend), want);
        // 往復が3回以上なら中央値（66 ms）。最後の往復（200 ms）や1 msずれた値（67 ms）ではない。
        for (k, rtt) in [66u32, 66, 66, 200].into_iter().enumerate() {
            let tk = t + 5_000 * (k as u32 + 1);
            p.a.poll(tk, &mut p.qa);
            p.qa.take();
            let pong = enc_to(&p.a, SID, &Message::Pong { send_time: tk });
            p.a.on_datagram_at(addr(PORT_B), &pong, tk + rtt, tk + rtt, false, &mut p.qa);
        }
        assert_eq!(p.ca().liveness().rtt_ms(), Some(200));
        assert_eq!(p.ca().recommend_now(), Some(2), "中央値 66 ms → 2");
        assert_eq!(
            p.ca().lockstep().recommend(),
            Some(crate::delay_pick::Recommend { raw: 2, up: 2 }),
            "中央値 66 ms: 素 2、61 ms の側も 2"
        );
        let host = p.ca().role() == Role::Host;
        let r = p.ca().press_delay(AUTO);
        if host {
            assert!(
                matches!(r, DelayPress::Held | DelayPress::Queued),
                "ホストの 9 が推奨値の予定にならない: {r:?}"
            );
            assert_eq!(p.ca().shown_delay(), 2, "9 そのものを D にした");
        } else {
            assert!(matches!(r, DelayPress::Asked { .. }), "{r:?}");
            assert_ne!(p.ca().shown_delay(), AUTO, "ゲストの画面に 9 が出る");
        }
        assert_eq!(p.ca().auto_on(), host, "旗を持つのはホストだけ");
        p.ca().press_delay(2);
        assert!(!p.ca().auto_on(), "数字の押下で旗が降りない");
    }

    /// 推奨値が0になるのは直近の往復の最大が小さいときだけ。autoを押したときと同期方式を切り替えたときのディレイにもその0を使う。
    /// 境目は手で数えた値。delay方式は8 msで0、9 msで1。rollbackは16 msで0、17 msで1。往復を3回測るまでは0にしない。
    #[test]
    fn a_pong_window_with_a_small_max_recommends_zero() {
        use crate::delay_pick::AUTO;
        let mut p = Pair::connect();
        let mut k = 0u32;
        // 両側に同じ往復のPONGを返す（Bがホスト・Aがゲスト）。
        let mut pong = |p: &mut Pair, rtt: u32| {
            k += 1;
            let tk = p.now + 5_000 * k;
            p.a.poll(tk, &mut p.qa);
            p.b.poll(tk, &mut p.qb);
            p.qa.take();
            p.qb.take();
            let to_a = enc_to(&p.a, SID, &Message::Pong { send_time: tk });
            p.a.on_datagram_at(addr(PORT_B), &to_a, tk + rtt, tk + rtt, false, &mut p.qa);
            let to_b = enc_to(&p.b, SID, &Message::Pong { send_time: tk });
            p.b.on_datagram_at(addr(PORT_A), &to_b, tk + rtt, tk + rtt, false, &mut p.qb);
        };
        fn host(p: &mut Pair) -> &mut Connected {
            p.b.connected_mut().unwrap()
        }
        assert_eq!(host(&mut p).role(), Role::Host, "B がホスト");
        // 接続した時のPINGの1個と合わせて2個: 小さくても0を推さない。
        pong(&mut p, 2);
        assert_eq!(p.ca().liveness().rtt_max_ms(), None, "窓は 2 個");
        assert_eq!(
            p.ca().recommend_now(),
            Some(1),
            "測った数が 2 個では 0 を出さない"
        );
        pong(&mut p, 3);
        pong(&mut p, 8);
        assert_eq!(p.ca().liveness().rtt_max_ms(), Some(8));
        assert_eq!(p.ca().recommend_now(), Some(0), "delay 方式: 最大 8 ms");
        assert_eq!(
            p.ca().recommend_pair_now(),
            Some(crate::delay_pick::Recommend { raw: 0, up: 0 })
        );
        host(&mut p).press_delay(5);
        host(&mut p).press_delay(AUTO);
        assert!(host(&mut p).auto_on());
        assert_eq!(
            host(&mut p).shown_delay(),
            0,
            "9 を押した瞬間に素の 0 を使う"
        );
        pong(&mut p, 9);
        assert_eq!(p.ca().recommend_now(), Some(1), "delay 方式: 最大 9 ms");
        // 同じ往復をrollbackの式で計算すると16 msまで0。17 msで1（同期方式を切り替えたときのディレイ）。
        let to_rb = |p: &mut Pair| host(p).format_value_for(Mode::Rollback).delay;
        assert_eq!(to_rb(&mut p), 0, "rollback: 最大 9 ms");
        pong(&mut p, 16);
        assert_eq!(p.ca().recommend_now(), Some(1), "delay 方式: 最大 16 ms");
        assert_eq!(to_rb(&mut p), 0, "rollback: 最大 16 ms");
        pong(&mut p, 17);
        assert_eq!(to_rb(&mut p), 1, "rollback: 最大 17 ms");
        // ウィンドウが8個とも小さくなれば0に戻る（古い9・16・17がウィンドウから外れるまで0にしない）。
        for _ in 0..7 {
            assert_eq!(p.ca().recommend_now(), Some(1));
            pong(&mut p, 2);
        }
        assert_eq!(p.ca().recommend_now(), Some(1), "17 ms がまだ窓にある");
        pong(&mut p, 2);
        assert_eq!(
            p.ca().recommend_now(),
            Some(0),
            "窓の最大が 8 ms 以下に戻った"
        );
        assert_eq!(to_rb(&mut p), 0);
    }

    /// (ホスト, ゲスト, ホストの`Outlet`, ゲストの`Outlet`, ホストのアドレス)を取り出す。
    fn host_guest(p: &mut Pair) -> (&mut Link, &mut Link, &mut Q, &mut Q, SocketAddr) {
        if p.a.connected().unwrap().role() == Role::Host {
            (&mut p.a, &mut p.b, &mut p.qa, &mut p.qb, addr(PORT_A))
        } else {
            (&mut p.b, &mut p.a, &mut p.qb, &mut p.qa, addr(PORT_B))
        }
    }

    fn take_host_states(q: &mut Q) -> Vec<(Vec<u8>, HostState)> {
        std::mem::take(&mut q.0)
            .into_iter()
            .filter_map(|b| match dec(&b).map(|p| p.msg) {
                Ok(Message::HostState(h)) => Some((b, h)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_host_sends_host_state_on_change_and_every_second_and_the_guest_never() {
        let mut p = Pair::connect();
        let t0 = p.now + 1;
        let (host, guest, qh, qg, _) = host_guest(&mut p);
        let d0 = host.connected().unwrap().shown_delay();
        host.poll(t0, qh);
        guest.poll(t0, qg);
        let first = take_host_states(qh);
        assert_eq!(first.len(), 1, "繋がって最初の poll で 1 通");
        assert_eq!(
            first[0].1,
            HostState {
                seq: 0,
                mode: Mode::Delay,
                delay: d0,
                auto: false
            }
        );
        host.poll(t0 + 1, qh);
        assert!(take_host_states(qh).is_empty(), "変わっていないのに送った");
        host.connected_mut().unwrap().press_delay(5);
        host.poll(t0 + 2, qh);
        let v = take_host_states(qh);
        assert_eq!(v.len(), 1, "値が変わった tick に 1 通");
        assert_eq!(
            (v[0].1.seq, v[0].1.delay, v[0].1.auto),
            (1, 5, false),
            "押した値が目標として出る"
        );
        host.connected_mut()
            .unwrap()
            .press_delay(crate::delay_pick::AUTO);
        host.poll(t0 + 3, qh);
        let v = take_host_states(qh);
        assert_eq!(v.len(), 1, "旗が立った tick に 1 通");
        assert_eq!((v[0].1.seq, v[0].1.auto), (2, true));
        let last = v[0].1;
        // 1秒: 999 ms後は送らない。1000 ms後は同じ値で再送する（seqは進む）。
        host.poll(t0 + 3 + HOST_STATE_EVERY_MS - 1, qh);
        assert!(take_host_states(qh).is_empty(), "1 秒より早く送った");
        host.poll(t0 + 3 + HOST_STATE_EVERY_MS, qh);
        let v = take_host_states(qh);
        assert_eq!(v.len(), 1, "1 秒ごとの送り直し");
        assert_eq!(v[0].1, HostState { seq: 3, ..last });
        host.connected_mut().unwrap().press_delay(2);
        host.poll(t0 + 3 + HOST_STATE_EVERY_MS + 1, qh);
        let v = take_host_states(qh);
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].1.seq, v[0].1.delay, v[0].1.auto), (4, 2, false));
        for k in 0..3u32 {
            guest.poll(t0 + 2 + k * 600, qg);
        }
        assert!(take_host_states(qg).is_empty(), "ゲストが送った");
    }

    #[test]
    fn the_guest_follows_the_hosts_flag_and_ignores_stale_seqs() {
        use crate::delay_pick::AUTO;
        let mut p = Pair::connect();
        let t0 = p.now + 1;
        let (host, guest, qh, qg, from) = host_guest(&mut p);
        assert_eq!(guest.connected().unwrap().host_state(), None);
        assert!(!guest.connected().unwrap().shown_auto());
        host.poll(t0, qh);
        host.connected_mut().unwrap().press_delay(5);
        host.poll(t0 + 1, qh);
        host.connected_mut().unwrap().press_delay(AUTO);
        host.poll(t0 + 2, qh);
        let pk = take_host_states(qh);
        assert_eq!(pk.len(), 3);
        let host_delay_auto = pk[2].1.delay;
        let machine = guest.connected().unwrap().shown_delay();
        assert_ne!(
            pk[1].1.delay, machine,
            "検査の前提: ホストの押した D はゲストの機械の値と違う"
        );
        let deliver = |g: &mut Link, q: &mut Q, k: usize| {
            g.on_datagram(from, &pk[k].0, t0 + 10, q);
        };
        deliver(guest, qg, 0);
        assert_eq!(
            guest.connected().unwrap().host_state().map(|h| h.seq),
            Some(0)
        );
        assert!(!guest.connected().unwrap().shown_auto());
        deliver(guest, qg, 2);
        let c = guest.connected().unwrap();
        assert_eq!(
            c.host_state().map(|h| h.seq),
            Some(2),
            "落ちた便を飛ばして最新"
        );
        assert!(c.shown_auto(), "ホストの旗がゲストの画面に出る");
        assert_eq!(
            c.shown_delay_for(false),
            host_delay_auto,
            "選択の間はホストの値"
        );
        assert_eq!(
            c.shown_delay_for(true),
            machine,
            "試合の間は INPUT の予定の値"
        );
        let rx = c.counts().host_state_rx;
        deliver(guest, qg, 1);
        deliver(guest, qg, 2);
        let c = guest.connected().unwrap();
        assert_eq!(c.host_state().map(|h| (h.seq, h.auto)), Some((2, true)));
        assert_eq!(c.counts().host_state_stale, 2, "古い・重なりを数えた");
        assert_eq!(c.counts().host_state_rx, rx, "古い便を受け入れた数に入れた");
        let gc = guest.connected_mut().unwrap();
        gc.press_delay(3);
        assert!(!gc.shown_auto(), "数字の要求で旗が降りない");
        assert_eq!(gc.shown_delay_for(false), 3, "要求の値が出ない");
        gc.press_delay(AUTO);
        assert!(gc.shown_auto(), "auto の要求で旗が立たない");
        let before = host.connected().unwrap().counts().host_state_stale;
        let back = if from == addr(PORT_A) {
            addr(PORT_B)
        } else {
            addr(PORT_A)
        };
        // ホストが受ける向きの鍵で暗号化し直す。ホスト自身が送ったパケットはその鍵では読めない。
        let to_host = enc_to(host, SID, &Message::HostState(pk[2].1));
        host.on_datagram(back, &to_host, t0 + 11, qh);
        let hc = host.connected().unwrap();
        assert_eq!(hc.host_state(), None);
        assert_eq!(hc.counts().host_state_stale, before + 1);
    }

    #[test]
    fn host_state_seq_is_compared_with_wraparound() {
        let mut p = Pair::connect();
        let t = p.now + 1;
        let (_, guest, qh, _, from) = host_guest(&mut p);
        qh.0.clear();
        let to_guest = guest.dir_keys().expect("繋がった").swapped();
        let st = |seq: u16, delay: u8| {
            seal_with(
                to_guest,
                SID,
                &Message::HostState(HostState {
                    seq,
                    mode: Mode::Delay,
                    delay,
                    auto: false,
                }),
            )
        };
        let mut feed = |seq: u16, delay: u8| {
            guest.on_datagram(from, &st(seq, delay), t, &mut Q::default());
            guest
                .connected()
                .unwrap()
                .host_state()
                .map(|h| (h.seq, h.delay))
        };
        assert_eq!(feed(65_535, 1), Some((65_535, 1)), "最初の 1 通");
        assert_eq!(feed(0, 2), Some((0, 2)), "65535 の次の 0 は新しい");
        assert_eq!(feed(65_535, 3), Some((0, 2)), "回った後の古い便");
        assert_eq!(feed(0, 4), Some((0, 2)), "同じ seq");
        assert_eq!(
            feed(0x7FFF, 5),
            Some((0x7FFF, 5)),
            "半分より手前の先は新しい"
        );
        assert_eq!(
            feed(0xFFFF, 6),
            Some((0x7FFF, 5)),
            "半分以上先は古い扱い（0x8000 の差）"
        );
    }

    #[test]
    fn pong_responder_exists_only_after_connecting_and_answers_like_the_box() {
        let a = link(PORT_B, 1);
        assert!(a.pong_responder().is_none(), "繋がる前に口がある");
        let mut p = Pair::connect();
        let r = p.a.pong_responder().expect("繋がった後は口がある");
        assert_eq!((r.session_id(), r.path()), (SID, addr(PORT_B)));
        let ping = enc_to(&p.a, SID, &Message::Ping { send_time: 4242 });
        let mut out = [0u8; MAX_DATAGRAM];
        let (to, n) = r
            .answer(&Seq::new(), addr(PORT_B), &ping, &mut out)
            .expect("口が返さない");
        // `Link`が返すPONGと中身もsession_idも同じ。送信元の識別子だけが違う（`Link`は`Sender::Link`、受信スレッドは`Sender::Pong`）。
        let now = p.now;
        p.a.on_datagram(addr(PORT_B), &ping, now, &mut p.qa);
        let from_box = p.qa.0.clone();
        assert_eq!(from_box.len(), 1);
        assert_eq!(dec(&from_box[0]), dec(&out[..n]));
        assert_eq!(
            dec(&out[..n]).map(|k| k.msg),
            Ok(Message::Pong { send_time: 4242 })
        );
        let h = wire::HEADER_LEN;
        assert_eq!(
            (from_box[0][h], out[h]),
            (
                crate::seal::Sender::Link as u8,
                crate::seal::Sender::Pong as u8
            )
        );
        assert_eq!(to, addr(PORT_B));
    }

    fn sends_select(p: &mut Pair, t: u32) -> bool {
        p.a.poll(t, &mut p.qa);
        p.qa.take().iter().any(|m| matches!(m, Message::Select(_)))
    }

    #[test]
    fn only_an_input_of_the_current_seg_stops_select_resend() {
        let mut p = Pair::connect();
        let now = p.now;
        // Aは前のマッチを終えてseg 1にいる。Bからは遅れてseg 0のINPUTが届く。
        p.ca().begin_seg(1);
        p.ca().enter_selection();
        p.ca()
            .selection_frame(0, None, true, &mut Q::default(), |_| {
                SelExit::Decided(select())
            });
        assert!(sends_select(&mut p, now), "SELECT を置いたのに送らない");

        let b = p.b.connected_mut().unwrap();
        b.capture(0x11, now, &mut p.qb).unwrap();
        let (ra, _) = p.exchange();
        assert_eq!(ra, vec![Recv::Nothing], "seg 0 の INPUT を受け入れた");
        assert_eq!(p.ca().counts().input_prev_seg, 1);
        assert!(
            sends_select(&mut p, now + lockstep::RESEND_MS),
            "前の seg の INPUT で SELECT の送り直しを止めた"
        );

        let b = p.b.connected_mut().unwrap();
        b.begin_seg(1);
        b.capture(0x22, now, &mut p.qb).unwrap();
        let (ra, _) = p.exchange();
        assert!(
            matches!(ra.as_slice(), [Recv::Input { seg: 1, .. }]),
            "{ra:?}"
        );
        assert_eq!(p.ca().counts().input_accepted, 1);
        assert!(
            !sends_select(&mut p, now + 10 * lockstep::RESEND_MS),
            "今の seg の INPUT を受けても SELECT を送り直している"
        );
    }

    #[test]
    fn prev_seg_input_is_answered_only_while_the_peer_still_waits() {
        let mut p = Pair::connect();
        let now = p.now;
        p.ca().capture(0x11, now, &mut Q::default()).unwrap();
        let a = p.ca().advance(now, &mut Q::default());
        assert!(a.is_some(), "穴埋めのフレーム 0 を使えない");
        p.ca().begin_seg(1);

        let r = p.a.on_datagram(
            addr(PORT_B),
            &enc_to(&p.a, SID, &input(0, 0)),
            now,
            &mut p.qa,
        );
        assert_eq!(r, Recv::Nothing);
        let sent = p.qa.take();
        assert!(
            matches!(sent.as_slice(), [Message::Input(i)] if i.seg == 0),
            "バックアップを返していない: {sent:?}"
        );
        // 相手は前のマッチの入力を使い終えている（ack 1）ので返さない。返すと互いに返し合って止まらなくなる。
        p.a.on_datagram(
            addr(PORT_B),
            &enc_to(&p.a, SID, &input(0, 1)),
            now,
            &mut p.qa,
        );
        assert!(
            p.qa.take().is_empty(),
            "使い終えた相手にバックアップを返した"
        );
        let c = p.ca().counts();
        assert_eq!((c.input_prev_seg, c.input_prev_replies), (2, 1));
        p.a.on_datagram(
            addr(PORT_B),
            &enc_to(&p.a, SID, &input(5, 0)),
            now,
            &mut p.qa,
        );
        assert_eq!(p.ca().counts().input_other_seg, 1);
        assert!(p.qa.take().is_empty());
    }

    #[test]
    fn next_seg_input_is_reported_and_not_used() {
        let mut p = Pair::connect();
        let now = p.now;
        let before = p.ca().lockstep().remote_next();
        let b = p.b.connected_mut().unwrap();
        b.begin_seg(1);
        b.capture(0x33, now, &mut p.qb).unwrap();
        let (ra, _) = p.exchange();
        assert_eq!(ra, vec![Recv::NextSeg { seg: 1 }]);
        assert_eq!(p.ca().counts().input_other_seg, 1);
        assert_eq!(p.ca().counts().input_accepted, 0);
        assert_eq!(
            p.ca().lockstep().remote_next(),
            before,
            "次の seg の語を今の seg に入れた"
        );
        // 2つ先のマッチのINPUTは`NextSeg`にしない。相手が1マッチを丸ごと飛ばすことはない。
        let r = p.a.on_datagram(
            addr(PORT_B),
            &enc_to(&p.a, SID, &input(2, 0)),
            now,
            &mut p.qa,
        );
        assert_eq!(r, Recv::Nothing);
        p.ca().begin_seg(1);
        let again = Message::Input(p.b.connected().unwrap().lockstep().build_input());
        let r =
            p.a.on_datagram(addr(PORT_B), &enc_to(&p.a, SID, &again), now, &mut p.qa);
        assert!(matches!(r, Recv::Input { seg: 1, .. }), "{r:?}");
        let r = p.a.on_datagram(
            addr(PORT_B),
            &enc_to(&p.a, SID, &input(0, 0)),
            now,
            &mut p.qa,
        );
        assert_eq!(r, Recv::Nothing);
    }

    fn menu(to: &Link, step: u16) -> Vec<u8> {
        enc_to(
            to,
            SID,
            &Message::Menu(wire::Menu {
                step,
                ack: 0,
                base: 0,
                count: 0,
                words: [0; MAX_WORDS],
                screen: 0,
                cursor: wire::CURSOR_NONE,
                shared: [wire::CURSOR_NONE, 0],
            }),
        )
    }

    #[test]
    fn menu_outside_selection_is_reported_only_at_the_current_step() {
        let mut p = Pair::connect();
        let now = p.now;
        let hb = p.b.connected_mut().unwrap();
        assert_eq!(hb.role(), Role::Host);
        hb.enter_selection();
        let r =
            p.b.on_datagram(addr(PORT_A), &menu(&p.b, 0), now, &mut p.qb);
        assert_eq!(r, Recv::Nothing, "選択の中の MENU で知らせた");
        let hb = p.b.connected_mut().unwrap();
        let fo = hb.selection_frame(0, Some(decide()), true, &mut Q::default(), |fo| {
            if fo.apply.is_some() {
                SelExit::Decided(select())
            } else {
                SelExit::Stay
            }
        });
        assert!(fo.apply.is_some(), "決定が入らない（検査の前提が崩れた）");
        assert_eq!(hb.selection().step(), 1);
        let r =
            p.b.on_datagram(addr(PORT_A), &menu(&p.b, 0), now, &mut p.qb);
        assert_eq!(r, Recv::Nothing, "前の選択の MENU で知らせた");
        let r =
            p.b.on_datagram(addr(PORT_A), &menu(&p.b, 1), now, &mut p.qb);
        assert_eq!(r, Recv::PeerSelecting);
        p.b.connected_mut().unwrap().enter_selection();
        let r =
            p.b.on_datagram(addr(PORT_A), &menu(&p.b, 1), now, &mut p.qb);
        assert_eq!(r, Recv::Nothing);
    }

    #[test]
    fn check_matches_both_ways_and_a_remote_mismatch_is_reported() {
        let mut p = Pair::connect();
        let now = p.now;
        let to_a = p.a.dir_keys().expect("繋がった").swapped();
        let remote = |c: Check| seal_with(to_a, SID, &Message::Check(c));
        let r =
            p.a.on_datagram(addr(PORT_B), &remote(check(0, 9)), now, &mut p.qa);
        assert_eq!(r, Recv::Nothing);
        let mut q = Q::default();
        let r = p.ca().submit_check(check(0, 9), &mut q);
        assert!(matches!(r, Some(CheckResult::Match { frame: 0 })), "{r:?}");
        assert_eq!(
            q.take(),
            vec![Message::Check(check(0, 9))],
            "記録した値を送っていない"
        );
        assert_eq!(p.ca().submit_check(check(30, 1), &mut q), None);
        let r =
            p.a.on_datagram(addr(PORT_B), &remote(check(30, 2)), now, &mut p.qa);
        let want = Recv::Desync {
            local: check(30, 1),
            remote: check(30, 2),
        };
        assert_eq!(r, want);
        assert_eq!(p.ca().submit_check(check(60, 4), &mut q), None);
        let r =
            p.a.on_datagram(addr(PORT_B), &remote(check(60, 4)), now, &mut p.qa);
        assert_eq!(r, Recv::Nothing);
        assert_eq!(p.ca().counts().check_matches, 2);
    }

    #[test]
    fn waiting_resends_the_input_every_resend_ms() {
        let mut p = Pair::connect();
        let t = p.now;
        let mut q = Q::default();
        for f in 0..2u16 {
            p.ca().capture(0x10 + f, t, &mut q).unwrap();
            assert!(p.ca().advance(t, &mut q).is_some(), "穴埋めのフレーム {f}");
        }
        q.0.clear();
        p.ca().capture(0x12, t, &mut q).unwrap();
        let sent = q.take();
        assert!(
            matches!(sent.as_slice(), [Message::Input(_)]),
            "取ってすぐ送っていない: {sent:?}"
        );
        let again = p.ca().capture(0x13, t, &mut q);
        assert_eq!(again, Err(CaptureError::AlreadyCaptured));
        assert!(q.0.is_empty(), "取り直しで送った");

        let rs = lockstep::RESEND_MS;
        assert!(p.ca().advance(t + rs - 1, &mut q).is_none());
        assert!(q.0.is_empty(), "4 ms より前に送り直した");
        assert!(p.ca().advance(t + rs, &mut q).is_none());
        let sent = q.take();
        assert!(
            matches!(sent.as_slice(), [Message::Input(_)]),
            "4 ms で送り直していない: {sent:?}"
        );
        assert!(p.ca().advance(t + rs + 1, &mut q).is_none());
        assert!(q.0.is_empty(), "送り直しの後、すぐにまた送った");
    }

    #[test]
    fn leaving_selection_sends_no_menu_in_that_frame() {
        let mut p = Pair::connect();
        let mut q = Q::default();
        p.ca().enter_selection();
        p.ca()
            .selection_frame(0x40, None, true, &mut q, |_| SelExit::Stay);
        let sent = q.take();
        assert!(
            matches!(sent.as_slice(), [Message::Menu(_)]),
            "選択の中で MENU を送らない: {sent:?}"
        );

        p.ca()
            .selection_frame(0x40, None, true, &mut q, |_| SelExit::Decided(select()));
        assert!(
            q.0.is_empty(),
            "選択を出るフレームに MENU を送った: {:?}",
            q.take()
        );
        let now = p.now;
        p.a.poll(now, &mut q);
        let sent = q.take();
        assert!(
            sent.iter()
                .any(|m| matches!(m, Message::Select(s) if s.chara == 3)),
            "決めた SELECT を送らない: {sent:?}"
        );

        let mut p = Pair::connect();
        p.ca().enter_selection();
        p.ca()
            .selection_frame(0, None, true, &mut q, |_| SelExit::Leave);
        assert!(q.0.is_empty(), "選択を出るフレームに MENU を送った");
        let now = p.now;
        p.a.poll(now, &mut q);
        let sent = q.take();
        let menu_or_select = sent
            .iter()
            .any(|m| matches!(m, Message::Menu(_) | Message::Select(_)));
        assert!(!menu_or_select, "{sent:?}");
    }

    // ================= fault matrix（組み上がりはpeer_simのloopback）=================

    fn drain(q: &mut Q) -> Vec<(SocketAddr, Vec<u8>)> {
        let b = std::mem::take(&mut q.0);
        let t = std::mem::take(&mut q.1);
        t.into_iter().zip(b).collect()
    }

    fn hello(nonce: u64) -> Message {
        let mut name = [0u8; wire::NAME_MAX];
        name[0] = b'x';
        Message::Hello(wire::Hello {
            proto_ver: wire::PROTO_VER,
            latency: 2,
            name_len: 1,
            mode: Mode::Delay,
            can_rollback: false,
            listable: false,
            role_nonce: nonce,
            name,
            seat_wish: wire::SeatWish::P1,
            arrival: wire::Arrival::Unknown,
            build: crate::update::wire_build(),
            public: public_of(nonce),
            host_pick: false,
            nat: crate::nat::NatMark::UNKNOWN,
            rollback_delay: 0,
        })
    }

    /// 送信側の鍵`keys`で暗号化したパケットを作る。`Link`の鍵とは関係がない。
    fn seal_with(keys: DirKeys, sid: u32, msg: &Message) -> Vec<u8> {
        let mut buf = [0u8; MAX_DATAGRAM];
        let n = wire::seal(
            &keys.sealer(crate::seal::Sender::Link),
            &Seq::new(),
            sid,
            msg,
            &mut buf,
        )
        .expect("封じられる");
        buf[..n].to_vec()
    }

    fn poisons(atk: SocketAddr, stranger: SocketAddr) -> Vec<(SocketAddr, Vec<u8>, &'static str)> {
        let good = enc(SID, &hello(7));
        let mut flipped = good.clone();
        flipped[wire::HEADER_LEN + 4] ^= 0x10; // role_nonceの1ビット
        let truncated = good[..good.len() - 1].to_vec();
        let other_key = enc_with(&Secret([0x3D; 16]), SID, SID, &hello(7));
        let old_session = enc(SID ^ 0x0100, &hello(7));
        let stun = crate::stun::encode_binding_request([1; 12]).to_vec();
        let stranger_ping = seal_with(
            DirKeys::from_raw([0x3E; 32], [0x3E; 32]),
            SID,
            &Message::Ping { send_time: 3 },
        );
        vec![
            (atk, flipped, "bad_tag"),
            (atk, truncated, "bad_tag"),
            (atk, other_key, "bad_tag"),
            (atk, old_session, "wrong_session"),
            (stranger, stranger_ping, "foreign"),
            (atk, stun, "stun"),
        ]
    }

    #[test]
    fn fault_matrix_drops_and_counts_each_poison_then_connects() {
        for (a_nonce, b_nonce) in [(1u64, 2u64), (9, 2)] {
            let me = addr(PORT_A);
            let atk = addr(40_009);
            let stranger = addr(40_010);
            let cands = Candidates::from_addrs(&[atk, me, addr(PORT_B)]).unwrap();
            let mut a = Link::new(
                Config {
                    handshake: hs_cfg(a_nonce),
                    secret: SECRET,
                    peers: cands,
                    key_seed: seed_of(a_nonce),
                },
                0,
            );
            let mut b = link(PORT_A, b_nonce);
            let (mut qa, mut qb) = (Q::default(), Q::default());
            let mut to_atk = 0u32;
            let mut to_others_after = 0u32;
            let mut injected = 0u32;
            for t in 1..600u32 {
                if t == 2 || t == 500 {
                    for (from, bytes, _) in poisons(atk, stranger) {
                        let r = a.on_datagram(from, &bytes, t, &mut qa);
                        assert_eq!(r, Recv::Nothing);
                        injected += 1;
                    }
                }
                a.poll(t, &mut qa);
                b.poll(t, &mut qb);
                let connected = a.connected().is_some() && b.connected().is_some();
                for _ in 0..4 {
                    for (to, bytes) in drain(&mut qa) {
                        if to == addr(PORT_B) {
                            b.on_datagram(me, &bytes, t, &mut qb);
                        } else {
                            // 相手でない候補へ送ってよいのは経路を決める前のHELLOだけ。
                            // AGREEが自分へ返ってくるとホストがそれをゲストの返答と取り違えて1人で接続してしまう。
                            let m = dec(&bytes).expect("A が送ったものは読める").msg;
                            assert!(
                                matches!(m, Message::Hello(_)),
                                "相手でない候補 {to} へ HELLO 以外を送った: {m:?}"
                            );
                            if to == me {
                                a.on_datagram(me, &bytes, t, &mut qa);
                            } else {
                                assert_eq!(to, atk, "候補の外へ送った");
                                to_atk += 1;
                            }
                            if connected {
                                to_others_after += 1;
                            }
                        }
                    }
                    for (to, bytes) in drain(&mut qb) {
                        assert_eq!(to, me);
                        a.on_datagram(addr(PORT_B), &bytes, t, &mut qa);
                    }
                }
            }
            let tag = format!("A の nonce {a_nonce}");
            assert!(
                a.connected().is_some() && b.connected().is_some(),
                "{tag}: 繋がらない（A {:?} / B {:?}）",
                a.handshake_state(),
                b.handshake_state()
            );
            assert_eq!(
                a.path(),
                Some(addr(PORT_B)),
                "{tag}: 相手でない候補を経路に採った"
            );
            let ca = a.connected().unwrap();
            let cb = b.connected().unwrap();
            assert_ne!(ca.role(), cb.role(), "{tag}");
            assert_eq!(ca.role() == Role::Host, a_nonce > b_nonce, "{tag}");
            assert!(
                to_atk > 0,
                "{tag}: 経路を決める前に全部の候補へ HELLO を送っていない"
            );
            assert_eq!(
                to_others_after, 0,
                "{tag}: 経路を決めた後も相手以外へ送った"
            );
            let c = a.recv_counts();
            assert_eq!(injected, 12);
            assert_eq!(
                (c.bad_tag, c.wrong_session, c.foreign, c.stun),
                (6, 2, 2, 2),
                "{tag}: {c:?}"
            );
            assert!(
                c.self_bounce >= 1,
                "{tag}: 自分の HELLO の跳ね返りを数えていない: {c:?}"
            );
            assert_eq!(c.decode_errors, 0, "{tag}");
            let h = a.handshake_counters();
            assert_eq!((h.wrong_session, h.stale_nonce), (0, 0), "{tag}: {h:?}");
            assert!(
                ca.liveness().rtt_ms().is_some(),
                "{tag}: RTT が取れていない"
            );
        }
    }

    // ---- バージョン違い ----

    fn hello_v0_signed() -> Vec<u8> {
        #[rustfmt::skip]
        let mut v = vec![
            0x48, 0x47, 0x52, 0x54, // magic "HGRT"
            0x00,                   // proto_ver = 0（バージョン0）
            0x01,                   // type = 1 (HELLO)
            0x00, 0x00,
        ];
        v.extend_from_slice(&SID.to_le_bytes());
        v.extend_from_slice(&[0x00, 0x02, 0x01, 0x00]); // 本文のバージョン0・latency 2・name_len 1・mode 0
        v.extend_from_slice(&7u64.to_le_bytes()); // role_nonce
        let mut name = [0u8; wire::NAME_MAX];
        name[0] = b'x';
        v.extend_from_slice(&name);
        let tag = AuthKey::derive(&SECRET, SID).tag(&v);
        v.extend_from_slice(&tag);
        v
    }

    /// ヘッダのバージョン（HELLOなら本文のバージョンも）を`ver`に書き換えてタグを付け直す。同じ秘密の乱数を知る別のバージョンの相手が送ったパケットになる。
    fn relabel(bytes: &[u8], ver: u8) -> Vec<u8> {
        let mut v = bytes[..bytes.len() - wire::TAG_LEN].to_vec();
        v[4] = ver;
        if v[5] == 1 {
            v[wire::HEADER_LEN] = ver;
        }
        let tag = AuthKey::derive(&SECRET, SID).tag(&v);
        v.extend_from_slice(&tag);
        v
    }

    #[test]
    fn a_hello_of_another_version_stops_the_handshake_at_once() {
        let mut a = link(PORT_B, 1);
        a.set_retry_window(60_000);
        let mut q = Q::default();
        a.poll(1, &mut q);
        assert!(!q.take().is_empty(), "効く期間: やめる前は HELLO を送る");
        let r = a.on_datagram(addr(PORT_B), &hello_v0_signed(), 2, &mut q);
        assert_eq!(r, Recv::Nothing);
        let gone = handshake::State::Failed(FailReason::OtherVersion { theirs: 0 });
        assert_eq!(a.handshake_state(), gone);
        let c = a.recv_counts();
        assert_eq!((c.other_version, c.decode_errors), (1, 0), "{c:?}");
        for t in 3..3 * handshake::TIMEOUT_MS {
            a.poll(t, &mut q);
        }
        assert!(q.0.is_empty(), "やめた後も送った: {} 通", q.0.len());
        assert_eq!(a.handshake_state(), gone);
        assert_eq!(a.restarts().count, 0);
        let mut now_ver = hello_v0_signed();
        now_ver.truncate(now_ver.len() - wire::TAG_LEN);
        now_ver.extend_from_slice(&[0, 0]); // seat_wish = おまかせ・arrival = 名乗らない
        now_ver.extend_from_slice(&crate::update::wire_build().to_le_bytes());
        now_ver.extend_from_slice(&public_of(7));
        now_ver.extend_from_slice(&[0, 0]); // ネットワーク種別のフラグ = 不明・D = 0
        now_ver.extend_from_slice(&[0; wire::TAG_LEN]); // タグの場所。`relabel`が付け直す
        let mut b = link(PORT_B, 1);
        b.on_datagram(addr(PORT_B), &relabel(&now_ver, wire::PROTO_VER), 2, &mut q);
        assert_eq!(b.handshake_state(), handshake::State::Connecting);
        assert_eq!(b.hs.coordinator(), Some(false));
        assert_eq!(b.recv_counts().other_version, 0);
    }

    #[test]
    fn a_forged_other_version_hello_cannot_stop_the_handshake() {
        let mut forged = hello_v0_signed();
        let n = forged.len();
        forged[n - 1] ^= 0x01;
        let mut a = link(PORT_B, 1);
        let mut q = Q::default();
        assert_eq!(
            a.on_datagram(addr(PORT_B), &forged, 1, &mut q),
            Recv::Nothing
        );
        let c = a.recv_counts();
        assert_eq!((c.bad_tag, c.other_version), (1, 0), "{c:?}");
        assert_eq!(a.handshake_state(), handshake::State::Connecting);
        let p = Pair::connect_links(a, link(PORT_A, 2));
        assert!(p.a.connected().is_some() && p.b.connected().is_some());
    }

    #[test]
    fn both_sides_of_a_version_mismatch_stop_with_the_peers_version() {
        const NEXT: u8 = wire::PROTO_VER + 1;
        let (mut a, mut b) = (link(PORT_B, 1), link(PORT_A, 2));
        let (mut qa, mut qb) = (Q::default(), Q::default());
        for t in 1..200u32 {
            a.poll(t, &mut qa);
            b.poll(t, &mut qb);
            for bytes in std::mem::take(&mut qa.0) {
                b.on_datagram(addr(PORT_A), &relabel(&bytes, NEXT), t, &mut qb);
            }
            for bytes in std::mem::take(&mut qb.0) {
                a.on_datagram(addr(PORT_B), &relabel(&bytes, 0), t, &mut qa);
            }
        }
        assert_eq!(
            b.handshake_state(),
            handshake::State::Failed(FailReason::OtherVersion { theirs: NEXT })
        );
        assert_eq!(
            a.handshake_state(),
            handshake::State::Failed(FailReason::OtherVersion { theirs: 0 })
        );
        assert!(a.connected().is_none() && b.connected().is_none());
    }

    #[test]
    fn another_version_after_connecting_is_only_counted() {
        let mut p = Pair::connect();
        let before = p.a.handshake_state();
        let r =
            p.a.on_datagram(addr(PORT_B), &hello_v0_signed(), p.now, &mut p.qa);
        assert_eq!(r, Recv::Nothing);
        assert_eq!(p.a.handshake_state(), before);
        assert!(p.a.connected().is_some());
        assert_eq!(p.a.recv_counts().other_version, 1);
    }

    // ---- 時間切れの後の作り直し ----

    struct Node {
        at: SocketAddr,
        peer: SocketAddr,
        nonce: u64,
        /// 使い捨ての鍵の種。既定は`seed_of(nonce)`。同じnonceで`Link`を作り直す検査では別の種にする。
        seed: KeySeed,
        from: u32,
        until: u32,
        link: Option<Link>,
        q: Q,
        connected_at: Option<u32>,
    }

    fn node(at: u16, peer: u16, nonce: u64, from: u32) -> Node {
        Node {
            at: addr(at),
            peer: addr(peer),
            nonce,
            seed: seed_of(nonce),
            from,
            until: u32::MAX,
            link: None,
            q: Q::default(),
            connected_at: None,
        }
    }

    fn sim(
        nodes: &mut [Node],
        d: u32,
        window: u32,
        end: u32,
        lost: &dyn Fn(u32, &Message) -> bool,
    ) {
        let mut wire: Vec<(u32, SocketAddr, SocketAddr, Vec<u8>)> = Vec::new();
        for t in 0..end {
            for n in nodes.iter_mut() {
                if t == n.from {
                    let mut l =
                        Link::new(Config::single(hs_cfg(n.nonce), SECRET, n.peer, n.seed), t);
                    l.set_retry_window(window);
                    n.link = Some(l);
                }
                if t == n.until {
                    n.link = None;
                }
            }
            let (due, rest): (Vec<_>, Vec<_>) = wire.into_iter().partition(|p| p.0 <= t);
            wire = rest;
            for (_, from, to, bytes) in due {
                if let Some(n) = nodes.iter_mut().find(|n| n.at == to && n.link.is_some())
                    && let Some(l) = n.link.as_mut()
                {
                    l.on_datagram(from, &bytes, t, &mut n.q);
                }
            }
            for n in nodes.iter_mut() {
                let Some(l) = n.link.as_mut() else { continue };
                l.poll(t, &mut n.q);
                if n.connected_at.is_none() && l.connected().is_some() {
                    n.connected_at = Some(t);
                }
                for (to, bytes) in drain(&mut n.q) {
                    if !lost(t, &dec(&bytes).expect("送ったものは読める").msg) {
                        wire.push((t + d.max(1), n.at, to, bytes));
                    }
                }
            }
        }
    }

    const WINDOW: u32 = 30 * 60 * 1000;

    #[test]
    fn a_peer_waking_15_seconds_late_still_connects() {
        for (late, d) in [(1usize, 3u32), (0, 3), (1, 20), (0, 20)] {
            let mut starts = [0u32, 0];
            starts[late] = 15_000;
            let mut ns = [
                node(PORT_A, PORT_B, 9, starts[0]),
                node(PORT_B, PORT_A, 2, starts[1]),
            ];
            sim(&mut ns, d, WINDOW, 17_000, &|_, _| false);
            let tag = format!("遅れて起きる台 {late}・片道 {d} ms");
            for n in &ns {
                let at = n.connected_at.unwrap_or_else(|| {
                    panic!(
                        "{tag}: 繋がらない {:?}",
                        n.link.as_ref().map(|l| l.handshake_state())
                    )
                });
                assert!(
                    (15_000..15_000 + 3 * d + 30).contains(&at),
                    "{tag}: 繋がった時刻 {at}"
                );
            }
            let early = ns[1 - late].link.as_ref().unwrap().restarts();
            assert_eq!(
                early,
                Restarts {
                    count: 1,
                    last: Some((FailReason::NothingReceived, Restart::Fresh))
                },
                "{tag}"
            );
            assert_eq!(ns[late].link.as_ref().unwrap().restarts().count, 0, "{tag}");
        }
        let mut ns = [node(PORT_A, PORT_B, 9, 0), node(PORT_B, PORT_A, 2, 15_000)];
        sim(&mut ns, 3, 0, 17_000, &|_, _| false);
        assert!(ns.iter().all(|n| n.connected_at.is_none()));
        let a = ns[0].link.as_ref().unwrap();
        assert_eq!(
            a.handshake_state(),
            handshake::State::Failed(FailReason::NothingReceived)
        );
        assert_eq!(a.restarts().count, 0);
    }

    #[test]
    fn a_timeout_in_the_middle_of_the_handshake_resumes() {
        let mut resumed = 0;
        for (nonce_a, d) in [(9u64, 7u32), (1, 7), (9, 2), (1, 2)] {
            for late in 9_975..=10_000u32 {
                let mut ns = [
                    node(PORT_A, PORT_B, nonce_a, 0),
                    node(PORT_B, PORT_A, 5, late),
                ];
                sim(&mut ns, d, WINDOW, late + 1_500, &|_, _| false);
                let tag = format!("A の nonce {nonce_a}・片道 {d}・B が {late} ms に起きる");
                for n in &ns {
                    let at = n
                        .connected_at
                        .unwrap_or_else(|| panic!("{tag}: 繋がらない"));
                    assert!(at < late + 1_000, "{tag}: 繋がった時刻 {at}");
                }
                let r = ns[0].link.as_ref().unwrap().restarts();
                if r.last.is_some_and(|(_, k)| k == Restart::Resume) {
                    resumed += 1;
                }
            }
        }
        eprintln!(
            "10 秒の間際に起きる相手（4 組 × 26 時刻 = 104 走行）: 引き継ぐ形で作り直した回 {resumed}"
        );
        assert!(resumed > 0, "引き継ぐ形の作り直しを 1 度も通っていない");
    }

    #[test]
    fn a_peer_restarted_with_a_new_nonce_is_picked_up() {
        let mut b1 = node(PORT_B, PORT_A, 2, 0);
        b1.until = 3_000;
        let mut ns = [
            node(PORT_A, PORT_B, 9, 0),
            b1,
            node(PORT_B, PORT_A, 3, 5_000),
        ];
        sim(&mut ns, 3, WINDOW, 12_000, &|t, m| {
            t < 3_000 && matches!(m, Message::Agree { .. })
        });
        assert_eq!(ns[1].connected_at, None);
        let at = ns[0].connected_at.expect("A が B2 と繋がらない");
        assert!((10_000..10_100).contains(&at), "繋がった時刻 {at}");
        assert_eq!(ns[2].connected_at.map(|t| t >= 10_000), Some(true));
        let r = ns[0].link.as_ref().unwrap().restarts();
        assert_eq!(
            r,
            Restarts {
                count: 1,
                last: Some((FailReason::NoHandshake, Restart::Fresh))
            }
        );
        assert!(
            ns[0]
                .link
                .as_ref()
                .unwrap()
                .handshake_counters()
                .stale_nonce
                > 0
        );
    }

    #[test]
    fn restarts_stop_at_the_end_of_the_window() {
        let mut a = link(PORT_B, 9);
        a.set_retry_window(35_000);
        let mut q = Q::default();
        let mut sent_after = 0;
        for t in 0..60_000u32 {
            a.poll(t, &mut q);
            let n = drain(&mut q).len();
            if t >= 40_000 {
                sent_after += n;
            }
            if t == 39_999 {
                assert_eq!(a.handshake_state(), handshake::State::Connecting);
            }
        }
        assert_eq!(a.restarts().count, 3);
        assert_eq!(
            a.handshake_state(),
            handshake::State::Failed(FailReason::NothingReceived)
        );
        assert_eq!(sent_after, 0, "やめた後に送った");
    }

    #[test]
    fn a_hello_arriving_at_the_timeout_is_taken_by_the_new_attempt() {
        let mut a = link(PORT_B, 9);
        a.set_retry_window(WINDOW);
        let mut q = Q::default();
        a.poll(0, &mut q);
        let _ = drain(&mut q);
        let r = a.on_datagram(
            addr(PORT_B),
            &enc(SID, &hello(2)),
            handshake::TIMEOUT_MS,
            &mut q,
        );
        assert_eq!(r, Recv::Nothing);
        assert_eq!(a.handshake_counters().after_fail, 0, "やめた後として捨てた");
        assert_eq!(a.restarts().count, 1);
        let sent: Vec<Message> = q.take();
        assert!(
            sent.iter().any(|m| matches!(m, Message::HelloAck { .. })),
            "{sent:?}"
        );
        assert!(
            sent.iter().any(|m| matches!(m, Message::Agree { .. })),
            "{sent:?}"
        );
    }

    #[test]
    fn a_burst_of_queued_hellos_gets_one_reply() {
        let mut b = link(PORT_A, 2);
        let mut q = Q::default();
        for _ in 0..64 {
            b.on_datagram(addr(PORT_A), &enc(SID, &hello(9)), 5, &mut q);
        }
        let sent = q.take();
        let n = |f: fn(&Message) -> bool| sent.iter().filter(|m| f(m)).count();
        assert_eq!(n(|m| matches!(m, Message::HelloAck { .. })), 1, "{sent:?}");
        assert_eq!(n(|m| matches!(m, Message::Hello(_))), 1, "{sent:?}");
        assert_eq!(b.recv_counts().reply_folded, 63);
        b.on_datagram(addr(PORT_A), &enc(SID, &hello(9)), 6, &mut q);
        assert!(
            q.take()
                .iter()
                .any(|m| matches!(m, Message::HelloAck { .. })),
            "ms が変わっても返さない"
        );
        let two = Candidates::from_addrs(&[addr(PORT_A), addr(40_003)]).unwrap();
        let mut c = Link::new(
            Config {
                handshake: hs_cfg(2),
                secret: SECRET,
                peers: two,
                key_seed: seed_of(2),
            },
            0,
        );
        c.on_datagram(addr(PORT_A), &enc(SID, &hello(9)), 7, &mut q);
        c.on_datagram(addr(40_003), &enc(SID, &hello(9)), 7, &mut q);
        let acks: Vec<SocketAddr> = drain(&mut q)
            .into_iter()
            .filter(|(_, b)| matches!(dec(b).unwrap().msg, Message::HelloAck { .. }))
            .map(|(to, _)| to)
            .collect();
        assert_eq!(acks, vec![addr(PORT_A), addr(40_003)]);
    }

    #[test]
    fn check_rule_reaches_the_connected_log() {
        for rule in [CheckRule::All, CheckRule::SkipCountAtFrame0] {
            let mut ns = [node(PORT_A, PORT_B, 9, 0), node(PORT_B, PORT_A, 2, 0)];
            // Aは`sim`に作らせず、ここで作って接続前に比べ方を設定してから渡す。
            let mut a = Link::new(
                Config::single(hs_cfg(9), SECRET, addr(PORT_B), seed_of(9)),
                0,
            );
            a.set_check_rule(rule);
            ns[0].link = Some(a);
            ns[0].from = u32::MAX;
            sim(&mut ns, 2, 0, 200, &|_, _| false);
            let c = ns[0].link.as_ref().unwrap().connected().expect("繋がる");
            assert_eq!(c.check_log().rule(), rule);
        }
    }

    #[test]
    fn self_bounce_never_reaches_the_handshake() {
        let me = addr(PORT_A);
        let mut a = Link::new(Config::single(hs_cfg(5), SECRET, me, seed_of(5)), 0);
        let mut qa = Q::default();
        for t in 0..200u32 {
            a.poll(t, &mut qa);
            for (to, bytes) in drain(&mut qa) {
                assert_eq!(to, me);
                a.on_datagram(me, &bytes, t, &mut qa);
            }
        }
        assert!(a.recv_counts().self_bounce >= 5, "{:?}", a.recv_counts());
        assert_eq!(
            a.handshake_state(),
            handshake::State::Connecting,
            "跳ね返りが手順へ届いた（同じ nonce でやめた）"
        );
        a.poll(handshake::TIMEOUT_MS, &mut qa);
        assert_eq!(
            a.handshake_state(),
            handshake::State::Failed(handshake::FailReason::NothingReceived)
        );
    }

    // ================= 対戦の成立（READY）=================

    fn gated_pair() -> Pair {
        let (mut a, mut b) = (link(PORT_B, 1), link(PORT_A, 2));
        a.set_match_gate(true);
        b.set_match_gate(true);
        Pair::connect_links(a, b)
    }

    fn run_ms(p: &mut Pair, ms: u32) {
        for _ in 0..ms {
            p.now += 1;
            p.a.poll(p.now, &mut p.qa);
            p.b.poll(p.now, &mut p.qb);
            p.exchange();
        }
    }

    fn count(msgs: &[Message], pred: impl Fn(&Message) -> bool) -> usize {
        msgs.iter().filter(|m| pred(m)).count()
    }

    #[test]
    fn the_gate_matches_only_after_both_send_ready() {
        let mut p = gated_pair();
        assert!(!p.ca().matched() && !p.b.connected().unwrap().matched());
        let (mut sent_a, mut sent_b) = (Vec::new(), Vec::new());
        for _ in 0..3_000 {
            p.now += 1;
            p.a.poll(p.now, &mut p.qa);
            p.b.poll(p.now, &mut p.qb);
            sent_a.extend(p.qa.0.iter().map(|b| dec(b).unwrap().msg));
            sent_b.extend(p.qb.0.iter().map(|b| dec(b).unwrap().msg));
            p.exchange();
        }
        assert!(count(&sent_a, |m| matches!(m, Message::Ping { .. })) > 0);
        assert_eq!(count(&sent_a, |m| *m == Message::Ready), 0);
        assert_eq!(count(&sent_b, |m| *m == Message::Ready), 0);
        let now = p.now;
        p.a.connected_mut().unwrap().set_ready(now, &mut p.qa);
        assert_eq!(p.qa.take(), vec![Message::Ready], "選んだ瞬間に READY");
        p.a.connected_mut().unwrap().set_ready(now, &mut p.qa);
        assert!(p.qa.0.is_empty(), "2 回目の選ぶは送らない");
        run_ms(&mut p, READY_RESEND_MS);
        let gb = *p.b.connected().unwrap().match_gate().unwrap();
        assert!(gb.peer() && !gb.local());
        assert!(!p.b.connected().unwrap().matched(), "B はまだ選んでいない");
        assert!(!p.ca().matched(), "A は B の READY を受けていない");
        let now = p.now;
        let (b, qb) = (&mut p.b, &mut p.qb);
        b.connected_mut().unwrap().set_ready(now, qb);
        p.exchange();
        assert!(p.ca().matched() && p.b.connected().unwrap().matched());
        run_ms(&mut p, 3 * READY_RESEND_MS);
        let ga = *p.ca().match_gate().unwrap();
        assert!(ga.matched());
        assert!(ga.counts().ready_dup >= 2, "{:?}", ga.counts());
    }

    #[test]
    fn ready_is_resent_until_the_peer_sends_post_match_traffic() {
        let mut p = gated_pair();
        let now = p.now;
        p.a.connected_mut().unwrap().set_ready(now, &mut p.qa);
        let (b, qb) = (&mut p.b, &mut p.qb);
        b.connected_mut().unwrap().set_ready(now, qb);
        p.exchange();
        assert!(p.ca().matched());
        let ready_from_a = |p: &mut Pair, ms: u32| {
            let mut n = 0;
            for _ in 0..ms {
                p.now += 1;
                p.a.poll(p.now, &mut p.qa);
                n += count(&p.qa.take(), |m| *m == Message::Ready);
            }
            n
        };
        assert!(
            ready_from_a(&mut p, 3 * READY_RESEND_MS) >= 2,
            "成立後も送り直す"
        );
        let (b, qb) = (&mut p.b, &mut p.qb);
        let cb = b.connected_mut().unwrap();
        cb.enter_selection();
        cb.selection_frame(0, None, true, qb, |_| SelExit::Stay);
        assert!(
            p.qb.0
                .iter()
                .any(|b| matches!(dec(b).unwrap().msg, Message::Menu(_)))
        );
        p.exchange();
        assert_eq!(ready_from_a(&mut p, 5 * READY_RESEND_MS), 0);
    }

    /// Bが送ったREADYを最大`n`通捨ててREADYが失われた状況を作る。戻り値: 捨てた数
    fn drop_ready_from_b(p: &mut Pair, n: &mut u32) -> u32 {
        let mut dropped = 0;
        p.qb.0.retain(|b| {
            let ready = matches!(dec(b).map(|k| k.msg), Ok(Message::Ready));
            if ready && *n > 0 {
                *n -= 1;
                dropped += 1;
                false
            } else {
                true
            }
        });
        dropped
    }

    #[test]
    fn a_gated_link_closes_a_gateless_peer_three_seconds_after_its_first_menu() {
        use crate::match_gate::{NO_GATE_MS, NoMatch};
        let (mut a, b) = (link(PORT_B, 1), link(PORT_A, 2));
        a.set_match_gate(true);
        let mut p = Pair::connect_links(a, b);
        assert!(
            p.b.connected().unwrap().match_gate().is_none(),
            "B はゲートなし"
        );
        let now = p.now;
        p.a.connected_mut().unwrap().set_ready(now, &mut p.qa);
        let (b, qb) = (&mut p.b, &mut p.qb);
        let cb = b.connected_mut().unwrap();
        cb.enter_selection();
        cb.selection_frame(0, None, true, qb, |_| SelExit::Stay);
        let first_menu = p.now;
        p.exchange();
        let mut sent_a = Vec::new();
        let mut closed_at = None;
        for _ in 0..2 * NO_GATE_MS {
            p.now += 1;
            p.a.poll(p.now, &mut p.qa);
            p.b.poll(p.now, &mut p.qb);
            let (b, qb) = (&mut p.b, &mut p.qb);
            if let Some(cb) = b.connected_mut() {
                cb.selection_frame(0, None, true, qb, |_| SelExit::Stay);
            }
            sent_a.extend(p.qa.0.iter().map(|b| dec(b).unwrap().msg));
            p.exchange();
            if closed_at.is_none() && p.ca().match_gate().unwrap().closed().is_some() {
                closed_at = Some(p.now - first_menu);
            }
        }
        assert_eq!(
            closed_at,
            Some(NO_GATE_MS),
            "MENU の 1 通目から 3 秒ちょうどで閉じる"
        );
        let ga = *p.ca().match_gate().unwrap();
        assert_eq!(ga.closed(), Some(NoMatch::PeerHasNoGate));
        assert!(!ga.expired() && !ga.matched());
        assert!(sent_a.contains(&Message::Bye(ByeReason::Cancelled)));
        assert_eq!(
            p.b.connected().unwrap().liveness().peer_bye(),
            Some(ByeReason::Cancelled),
            "ゲートの無い B が BYE(取消) を受けない（難易度の画面で止まる）"
        );
    }

    #[test]
    fn a_new_peer_whose_first_ready_is_lost_is_not_closed() {
        for lost in [1u32, 2] {
            let mut p = gated_pair();
            let now = p.now;
            p.a.connected_mut().unwrap().set_ready(now, &mut p.qa);
            p.exchange();
            let mut to_drop = lost;
            let now = p.now;
            let (b, qb) = (&mut p.b, &mut p.qb);
            b.connected_mut().unwrap().set_ready(now, qb);
            assert_eq!(drop_ready_from_b(&mut p, &mut to_drop), 1);
            assert!(p.b.connected().unwrap().matched());
            let (b, qb) = (&mut p.b, &mut p.qb);
            let cb = b.connected_mut().unwrap();
            cb.enter_selection();
            cb.selection_frame(0, None, true, qb, |_| SelExit::Stay);
            p.exchange();
            assert!(
                !p.ca().matched(),
                "lost {lost}: A はまだ B の READY を受けていない"
            );
            let mut sent_a = Vec::new();
            for _ in 0..10 * READY_RESEND_MS {
                p.now += 1;
                p.a.poll(p.now, &mut p.qa);
                p.b.poll(p.now, &mut p.qb);
                drop_ready_from_b(&mut p, &mut to_drop);
                sent_a.extend(p.qa.0.iter().map(|b| dec(b).unwrap().msg));
                p.exchange();
            }
            assert_eq!(
                to_drop, 0,
                "lost {lost}: 落とす READY が足りない（検査の前提）"
            );
            let ga = *p.ca().match_gate().unwrap();
            assert!(ga.matched(), "lost {lost}: 送り直しの READY で成立しない");
            assert_eq!(ga.closed(), None, "lost {lost}: 新しい相手を閉じた");
            assert_eq!(count(&sent_a, |m| matches!(m, Message::Bye(_))), 0);
        }
    }

    fn run_coarse(p: &mut Pair, total: u32, step: u32) -> Vec<Message> {
        let mut sent = Vec::new();
        for _ in 0..total / step {
            p.now += step;
            p.a.poll(p.now, &mut p.qa);
            p.b.poll(p.now, &mut p.qb);
            sent.extend(p.qa.0.iter().map(|b| dec(b).unwrap().msg));
            p.exchange();
        }
        sent
    }

    #[test]
    fn an_unmatched_link_closes_with_bye_after_ten_minutes() {
        let mut p = gated_pair();
        let now = p.now;
        p.a.connected_mut().unwrap().set_ready(now, &mut p.qa);
        let left = p.ca().match_gate().unwrap().left_ms(now);
        assert!(
            left > MATCH_WAIT_MS - 100 && left <= MATCH_WAIT_MS,
            "{left}"
        );
        let before = run_coarse(&mut p, left - 500, 500);
        assert!(!p.ca().match_gate().unwrap().expired());
        assert_eq!(
            count(&before, |m| matches!(m, Message::Bye(_))),
            0,
            "10 分より前に閉じた"
        );
        let after = run_coarse(&mut p, 1_000, 500);
        assert!(p.ca().match_gate().unwrap().expired());
        assert!(
            after.contains(&Message::Bye(ByeReason::Cancelled)),
            "時間切れで BYE(取消) を出さない: {after:?}"
        );
        let mut p = gated_pair();
        let now = p.now;
        p.a.connected_mut().unwrap().set_ready(now, &mut p.qa);
        let (b, qb) = (&mut p.b, &mut p.qb);
        b.connected_mut().unwrap().set_ready(now, qb);
        p.exchange();
        let sent = run_coarse(&mut p, 2 * MATCH_WAIT_MS, 500);
        assert!(!p.ca().match_gate().unwrap().expired());
        assert_eq!(count(&sent, |m| matches!(m, Message::Bye(_))), 0);
    }

    #[test]
    fn without_the_gate_the_link_is_matched_at_once_and_never_sends_ready() {
        let mut p = Pair::connect();
        assert!(p.ca().matched());
        assert!(p.ca().match_gate().is_none());
        let now = p.now;
        p.a.connected_mut().unwrap().set_ready(now, &mut p.qa);
        let mut sent = Vec::new();
        for _ in 0..3_000 {
            p.now += 1;
            p.a.poll(p.now, &mut p.qa);
            sent.extend(p.qa.take());
        }
        assert!(!sent.is_empty());
        assert_eq!(count(&sent, |m| *m == Message::Ready), 0);
        let bytes = enc_to(&p.a, SID, &Message::Ready);
        let r = p.a.on_datagram(addr(PORT_B), &bytes, p.now, &mut p.qa);
        assert_eq!(r, Recv::Nothing);
        assert!(p.ca().matched());
        let later = run_coarse(&mut p, 2 * MATCH_WAIT_MS, 500);
        assert_eq!(count(&later, |m| matches!(m, Message::Bye(_))), 0);
        assert_eq!(count(&later, |m| *m == Message::Ready), 0);
    }

    // ================= 使い捨ての鍵と暗号化したパケット =================

    /// 暗号化したパケットのnonceのフィールド（ヘッダの後ろの8 B）。HMACのタグを付けたパケット（HELLO・HELLO_ACK）ではNone。
    fn nonce_field_of(b: &[u8]) -> Option<[u8; 8]> {
        if wire::is_signed_type(*b.get(5)?) {
            return None;
        }
        b.get(wire::HEADER_LEN..wire::HEADER_LEN + 8)?
            .try_into()
            .ok()
    }

    #[test]
    fn sealed_packets_before_the_key_exchange_are_counted_and_the_handshake_still_connects() {
        let (mut a, b) = (link(PORT_B, 1), link(PORT_A, 2));
        let mut q = Q::default();
        let early = seal_with(
            DirKeys::from_raw([0x3F; 32], [0x3F; 32]),
            SID,
            &Message::Agree {
                host_seat: Seat::P1,
                delay: 2,
                mode: Mode::Delay,
                pick: crate::host_pick::Pick::NONE,
            },
        );
        for t in 1..=3 {
            assert_eq!(
                a.on_datagram(addr(PORT_B), &early, t, &mut q),
                Recv::Nothing
            );
        }
        let c = a.recv_counts();
        assert_eq!(
            (
                c.before_keys,
                c.bad_tag,
                c.decode_errors,
                c.before_established
            ),
            (3, 0, 0, 0),
            "{c:?}"
        );
        assert!(a.dir_keys().is_none(), "鍵の交換の前に鍵がある");
        let p = Pair::connect_links(a, b);
        assert!(p.a.connected().is_some() && p.b.connected().is_some());
        assert!(p.a.dir_keys().is_some());
    }

    #[test]
    fn tampered_or_foreign_keyed_sealed_packets_are_dropped_and_counted_after_connecting() {
        let mut p = Pair::connect();
        let now = p.now;
        let good = enc_to(&p.a, SID, &Message::Ping { send_time: 5 });
        p.a.on_datagram(addr(PORT_B), &good, now, &mut p.qa);
        assert_eq!(p.qa.take(), vec![Message::Pong { send_time: 5 }]);
        let before = p.a.recv_counts().bad_tag;
        let mut poisons: Vec<(&str, Vec<u8>)> = Vec::new();
        for i in [wire::HEADER_LEN, wire::HEADER_LEN + 9, good.len() - 1] {
            let mut x = good.clone();
            x[i] ^= 0x01;
            poisons.push(("1 ビット", x));
        }
        let mut hdr = good.clone();
        hdr[7] = 1; // 予約（ヘッダは追加の認証データ）
        poisons.push(("ヘッダの予約", hdr));
        let mut own = Q::default();
        p.a.connected_mut()
            .unwrap()
            .submit_check(check(0, 1), &mut own);
        poisons.push(("自分の送り（別の向きの鍵）", own.0[0].clone()));
        let k2 = AuthKey::derive(&SECRET, SID ^ 0x10);
        let a_pub = p.a.public_key();
        let other_session = Ephemeral::from_seed(&seed_of(2))
            .dir_keys(&a_pub, true, SID ^ 0x10, &k2)
            .unwrap();
        poisons.push((
            "別の session の鍵",
            seal_with(other_session, SID, &Message::Ping { send_time: 6 }),
        ));
        let k3 = AuthKey::derive(&Secret([0x3D; 16]), SID);
        let other_secret = Ephemeral::from_seed(&seed_of(2))
            .dir_keys(&a_pub, true, SID, &k3)
            .unwrap();
        poisons.push((
            "別の秘密の鍵",
            seal_with(other_secret, SID, &Message::Ping { send_time: 7 }),
        ));
        let n = poisons.len() as u64;
        for (what, b) in &poisons {
            let r = p.a.on_datagram(addr(PORT_B), b, now, &mut p.qa);
            assert_eq!(r, Recv::Nothing, "{what}");
            assert!(p.qa.0.is_empty(), "{what} に返した");
        }
        assert_eq!(p.a.recv_counts().bad_tag, before + n);
        assert_eq!(p.ca().counts().input_accepted, 0);
    }

    #[test]
    fn the_link_and_every_copy_of_the_pong_responder_never_share_a_nonce() {
        let mut p = Pair::connect();
        let r1 = p.a.pong_responder().unwrap();
        let r2 = r1.clone();
        let r3 = p.a.pong_responder().unwrap();
        let pong_seq = Seq::new();
        let mut fields = std::collections::HashSet::new();
        let mut by_sender = [0u32; 4];
        let mut note = |b: &[u8], fields: &mut std::collections::HashSet<[u8; 8]>| {
            if let Some(f) = nonce_field_of(b) {
                assert!(fields.insert(f), "nonce が重なった: {f:?}");
                if let Some(x) = by_sender.get_mut(usize::from(f[0])) {
                    *x += 1;
                }
            }
        };
        let hello = p.b_hello.clone().expect("B の HELLO");
        // ホストBのAGREE。接続後にAへ渡すとAが返答を暗号化して送る。`Link`が`Connected`の通し番号を使うかどうかを見る。
        let agree = p.b_agree.clone().expect("B の AGREE");
        let mut link_agrees = 0;
        for k in 0..60u32 {
            p.now += 17;
            let now = p.now;
            if k % 10 == 0 {
                p.a.on_datagram(addr(PORT_B), &hello, now, &mut p.qa);
            }
            if k % 10 == 5 {
                p.a.on_datagram(addr(PORT_B), &agree, now, &mut p.qa);
                link_agrees +=
                    p.qa.0
                        .iter()
                        .filter(|b| matches!(dec(b).map(|p| p.msg), Ok(Message::Agree { .. })))
                        .count();
            }
            p.a.poll(now, &mut p.qa);
            let mut chk = Q::default();
            p.ca().submit_check(check(k * 30, k as u16), &mut chk);
            assert_eq!(chk.0.len(), 1, "CHECK を送らない");
            for b in chk.0 {
                note(&b, &mut fields);
            }
            let ping = enc_to(&p.a, SID, &Message::Ping { send_time: k });
            for r in [&r1, &r2, &r3] {
                let mut out = [0u8; MAX_DATAGRAM];
                let (_, n) = r
                    .answer(&pong_seq, addr(PORT_B), &ping, &mut out)
                    .expect("PONG");
                note(&out[..n], &mut fields);
            }
            for b in std::mem::take(&mut p.qa.0) {
                note(&b, &mut fields);
            }
            p.qa.1.clear();
        }
        assert_eq!(by_sender[Sender::Pong as usize], 180, "口の PONG の数");
        assert!(
            by_sender[Sender::Link as usize] >= 60,
            "箱の封じた便 {by_sender:?}"
        );
        assert_eq!(by_sender[2] + by_sender[3], 0, "箱と口のほかの印を使った");
        assert_eq!(
            link_agrees, 6,
            "繋がった後の AGREE の返しが出ない（効く期間が無い）"
        );
        let link_next = p.a.next_seq();
        assert_eq!(pong_seq.next(), 180);
        assert!(u64::from(by_sender[Sender::Link as usize]) <= link_next);
    }

    #[test]
    fn a_resume_keeps_the_key_and_the_sequence_and_still_connects() {
        let mut a = link(PORT_B, 9);
        let mut b = link(PORT_A, 2);
        a.set_retry_window(WINDOW);
        let pub0 = a.public_key();
        let (mut qa, mut qb) = (Q::default(), Q::default());
        let mut fields = Vec::new();
        let mut seq_at_restart = None;
        for t in 1..13_000u32 {
            a.poll(t, &mut qa);
            b.poll(t, &mut qb);
            for bytes in std::mem::take(&mut qa.0) {
                if let Some(f) = nonce_field_of(&bytes) {
                    fields.push(f);
                }
                b.on_datagram(addr(PORT_A), &bytes, t, &mut qb);
            }
            qa.1.clear();
            for bytes in std::mem::take(&mut qb.0) {
                // 10秒の間BからAへのAGREEの返答を捨てる。Aは時間切れになり、相手を引き継いで手順を作り直す。
                if t < 10_500 && matches!(dec(&bytes).map(|p| p.msg), Ok(Message::Agree { .. })) {
                    continue;
                }
                a.on_datagram(addr(PORT_B), &bytes, t, &mut qa);
            }
            qb.1.clear();
            if seq_at_restart.is_none() && a.restarts().count == 1 {
                seq_at_restart = Some((t, a.next_seq()));
            }
        }
        assert_eq!(
            a.restarts().last.map(|(_, k)| k),
            Some(Restart::Resume),
            "検査の前提: 引き継ぐ作り直し"
        );
        let (_, seq) = seq_at_restart.expect("作り直した");
        assert!(
            seq > 0,
            "作り直しの前に封じた便を送っていない（検査の前提）"
        );
        assert!(a.connected().is_some(), "作り直しの後に繋がらない");
        assert_eq!(a.public_key(), pub0, "引き継ぐ作り直しで秘密鍵が変わった");
        let seqs: Vec<u64> = fields
            .iter()
            .filter(|f| f[0] == Sender::Link as u8)
            .map(|f| crate::seal::read_nonce_field(f).1)
            .collect();
        assert!(
            seqs.windows(2).all(|w| w[0] < w[1]),
            "番号が戻った・重なった"
        );
        assert!(seqs.iter().any(|&s| s >= seq), "作り直しの後の便が無い");
    }

    #[test]
    fn a_fresh_restart_keeps_the_key_and_picks_up_a_peer_restarted_with_a_new_nonce() {
        let mut b1 = node(PORT_B, PORT_A, 2, 0);
        b1.until = 3_000;
        let b2 = node(PORT_B, PORT_A, 3, 5_000);
        let mut ns = [node(PORT_A, PORT_B, 9, 0), b1, b2];
        sim(&mut ns, 3, WINDOW, 12_000, &|t, m| {
            t < 3_000 && matches!(m, Message::Agree { .. })
        });
        let a = ns[0].link.as_ref().unwrap();
        let at = ns[0].connected_at.expect("A が B2 と繋がらない");
        assert!((10_000..10_100).contains(&at), "繋がった時刻 {at}");
        assert_eq!(
            a.restarts().last.map(|(_, k)| k),
            Some(Restart::Fresh),
            "最初からの作り直しでない"
        );
        assert!(a.handshake_counters().stale_nonce > 0);
        assert_eq!(
            a.public_key(),
            Ephemeral::from_seed(&seed_of(9)).public(),
            "最初からの作り直しで秘密鍵が変わった"
        );
        assert!(a.next_seq() > 0);
        let b2_keys = ns[2].link.as_ref().unwrap().dir_keys().unwrap();
        assert_eq!(a.dir_keys().unwrap(), b2_keys.swapped());
    }

    #[test]
    fn a_peer_with_the_same_nonce_and_a_new_key_is_picked_up_without_waiting() {
        let mut b1 = node(PORT_B, PORT_A, 2, 0);
        b1.until = 3_000;
        let mut b2 = node(PORT_B, PORT_A, 2, 5_000);
        b2.seed = KeySeed([0xB2; 32]);
        let mut ns = [node(PORT_A, PORT_B, 9, 0), b1, b2];
        sim(&mut ns, 3, WINDOW, 12_000, &|t, m| {
            t < 3_000 && matches!(m, Message::Agree { .. })
        });
        let a = ns[0].link.as_ref().unwrap();
        let at = ns[0].connected_at.expect("A が B2 と繋がらない");
        assert!((5_000..5_100).contains(&at), "繋がった時刻 {at}");
        assert_eq!(a.restarts().count, 0, "作り直しを待った");
        let c = a.handshake_counters();
        assert_eq!((c.rekeyed, c.stale_nonce), (1, 0), "{c:?}");
        assert_eq!(
            a.public_key(),
            Ephemeral::from_seed(&seed_of(9)).public(),
            "秘密鍵が変わった"
        );
        let b2_keys = ns[2].link.as_ref().unwrap().dir_keys().unwrap();
        assert_eq!(a.dir_keys().unwrap(), b2_keys.swapped());
        assert_eq!(ns[2].connected_at.map(|t| t < 5_100), Some(true));
    }

    /// パケットの欠落・遅延による順序の入れ替え・重複があるネットワークで1回実行する。
    /// B1は`b1_until`で止まり、B2が同じポートで`b2_from`に動き出す。B1とB2はnonceが同じで鍵の種が違う。
    /// 戻り値: (Aが接続した時刻, B2が接続した時刻, Aが送った全部のパケット, AとB2の`Link`)
    #[allow(clippy::too_many_arguments)] // 検査の条件を引数で変えるため
    fn rough_run(
        rng_seed: u64,
        b1_until: u32,
        b2_from: u32,
        end: u32,
        drop_pct: u64,
        dup_pct: u64,
        max_delay: u64,
        same_nonce: bool,
    ) -> (Option<u32>, Option<u32>, Vec<Vec<u8>>, [Link; 2]) {
        let mut x = rng_seed | 1;
        let mut rng = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let b2_nonce = if same_nonce { 2 } else { 3 };
        let mk = |nonce: u64, peer: u16, seed: KeySeed, t: u32| {
            let mut l = Link::new(Config::single(hs_cfg(nonce), SECRET, addr(peer), seed), t);
            l.set_retry_window(WINDOW);
            l
        };
        let (mut a, mut b1, mut b2) = (None::<Link>, None::<Link>, None::<Link>);
        let (mut qa, mut qb1, mut qb2) = (Q::default(), Q::default(), Q::default());
        let mut wire: Vec<(u32, SocketAddr, SocketAddr, Vec<u8>)> = Vec::new();
        let mut sent_by_a = Vec::new();
        let (mut a_at, mut b2_at) = (None, None);
        for t in 0..end {
            if t == 0 {
                a = Some(mk(9, PORT_B, seed_of(9), t));
                b1 = Some(mk(2, PORT_A, seed_of(2), t));
            }
            if t == b1_until {
                b1 = None;
            }
            if t == b2_from {
                b2 = Some(mk(b2_nonce, PORT_A, KeySeed([0xB2; 32]), t));
            }
            let (due, rest): (Vec<_>, Vec<_>) = wire.into_iter().partition(|w| w.0 <= t);
            wire = rest;
            for (_, from, to, bytes) in due {
                if to == addr(PORT_A) {
                    if let Some(l) = a.as_mut() {
                        l.on_datagram(from, &bytes, t, &mut qa);
                    }
                } else if let Some(l) = b2.as_mut() {
                    l.on_datagram(from, &bytes, t, &mut qb2);
                } else if let Some(l) = b1.as_mut() {
                    l.on_datagram(from, &bytes, t, &mut qb1);
                }
            }
            let mut out: Vec<(SocketAddr, SocketAddr, Vec<u8>)> = Vec::new();
            if let Some(l) = a.as_mut() {
                l.poll(t, &mut qa);
                if a_at.is_none() && l.connected().is_some() {
                    a_at = Some(t);
                }
                for (to, bytes) in drain(&mut qa) {
                    sent_by_a.push(bytes.clone());
                    out.push((addr(PORT_A), to, bytes));
                }
            }
            for (l, q) in [(b1.as_mut(), &mut qb1), (b2.as_mut(), &mut qb2)] {
                if let Some(l) = l {
                    l.poll(t, q);
                    for (to, bytes) in drain(q) {
                        out.push((addr(PORT_B), to, bytes));
                    }
                }
            }
            if b2_at.is_none() && b2.as_ref().is_some_and(|l| l.connected().is_some()) {
                b2_at = Some(t);
            }
            for (from, to, bytes) in out {
                let msg = dec(&bytes).ok().map(|p| p.msg);
                if t < b1_until
                    && (matches!(msg, Some(Message::Agree { .. }))
                        || (from == addr(PORT_A) && matches!(msg, Some(Message::HelloAck { .. }))))
                {
                    continue;
                }
                let copies = if rng() % 100 < dup_pct { 2 } else { 1 };
                for _ in 0..copies {
                    if rng() % 100 < drop_pct {
                        continue;
                    }
                    let d = 1 + (rng() % max_delay) as u32;
                    wire.push((t + d, from, to, bytes.clone()));
                }
            }
        }
        let boxes = [a.expect("A"), b2.expect("B2")];
        (a_at, b2_at, sent_by_a, boxes)
    }

    #[test]
    fn a_rough_network_never_leaves_a_stale_key_after_the_same_nonce_restart() {
        let (mut stale_dropped, mut fast, mut worst_fast) = (0u32, 0u32, 0u32);
        let runs = 200u64;
        for k in 0..runs {
            let b2_from = 3_000 + (k % 8) as u32 * 50;
            let (a_at, b2_at, sent, [a, b2]) = rough_run(
                0x5EED_0000 + k * 7919,
                3_000,
                b2_from,
                17_000,
                15,
                20,
                400,
                true,
            );
            let tag = format!("{k} 回目（B2 は {b2_from} ms に起きる）");
            let state = format!(
                "{:?} {:?} {:?} / B2 {:?} {:?}",
                a.handshake_state(),
                a.handshake_counters(),
                a.recv_counts(),
                b2.handshake_state(),
                b2.handshake_counters()
            );
            let a_at = a_at.unwrap_or_else(|| panic!("{tag}: A が繋がらない {state}"));
            let b2_at = b2_at.unwrap_or_else(|| panic!("{tag}: B2 が繋がらない {state}"));
            let took = a_at.max(b2_at) - b2_from;
            if took < 3_000 {
                fast += 1;
                worst_fast = worst_fast.max(took);
            }
            assert_eq!(
                a.dir_keys().expect("A の鍵"),
                b2.dir_keys().expect("B2 の鍵").swapped(),
                "{tag}: A と B2 の鍵が食い違う"
            );
            stale_dropped += a.handshake_counters().retired_hello;
            let mut seen = std::collections::HashSet::new();
            for b in &sent {
                if let Some(f) = nonce_field_of(b) {
                    assert!(seen.insert(f), "{tag}: A の nonce が重なった {f:?}");
                }
            }
        }
        eprintln!(
            "荒いネットワークの {runs} 回: B2 が起きて 3 秒以内に繋がった回 {fast}（その最悪 {worst_fast} ms）・遅れた古いセッションの HELLO を捨てた回数の合計 {stale_dropped}"
        );
        assert!(
            fast * 10 >= runs as u32 * 9,
            "3 秒以内に繋がったのは {runs} 走のうち {fast}"
        );
        assert!(
            stale_dropped > 0,
            "古いセッションの遅れた HELLO が 1 本も届いていない（窓を踏めていない）"
        );
    }

    #[test]
    fn a_rough_network_with_a_new_nonce_still_waits_for_the_timeout() {
        let (a_at, _, _, [a, _]) = rough_run(0x5EED_0001, 3_000, 3_050, 15_000, 15, 20, 400, false);
        let a_at = a_at.expect("A が繋がらない");
        assert!(a_at >= 9_000, "nonce 違いが早く繋がった {a_at}");
        assert_eq!(a.handshake_counters().rekeyed, 0);
    }

    #[test]
    fn a_hello_of_another_build_stops_both_sides_with_the_peers_build() {
        let (mut a, mut b) = (link(PORT_B, 1), link(PORT_A, 2));
        a.set_retry_window(WINDOW);
        b.set_retry_window(WINDOW);
        a.hs.set_build(403_920);
        let (mut qa, mut qb) = (Q::default(), Q::default());
        for t in 1..25_000u32 {
            a.poll(t, &mut qa);
            b.poll(t, &mut qb);
            for bytes in std::mem::take(&mut qa.0) {
                b.on_datagram(addr(PORT_A), &bytes, t, &mut qb);
            }
            for bytes in std::mem::take(&mut qb.0) {
                a.on_datagram(addr(PORT_B), &bytes, t, &mut qa);
            }
            qa.1.clear();
            qb.1.clear();
        }
        assert_eq!(
            a.handshake_state(),
            handshake::State::Failed(FailReason::OtherBuild {
                theirs: crate::update::wire_build()
            })
        );
        assert_eq!(
            b.handshake_state(),
            handshake::State::Failed(FailReason::OtherBuild { theirs: 403_920 })
        );
        assert_eq!(
            (a.restarts().count, b.restarts().count),
            (0, 0),
            "ビルド違いで作り直した"
        );
        assert!(a.connected().is_none() && b.connected().is_none());
        let p = Pair::connect();
        assert!(p.a.connected().is_some());
    }

    #[test]
    fn a_version_4_hello_still_stops_the_handshake_with_its_version() {
        let mut a = link(PORT_B, 1);
        let mut q = Q::default();
        a.poll(1, &mut q);
        // バージョン4のHELLOを作る。今のHELLOの本文の +46より後ろ（build・公開鍵）を取り除き、バージョンを4にしてタグを付け直す。
        let mut v4 = enc(SID, &hello(7));
        v4.truncate(wire::HEADER_LEN + 46);
        v4[4] = 4;
        v4[wire::HEADER_LEN] = 4;
        let tag = AuthKey::derive(&SECRET, SID).tag(&v4);
        v4.extend_from_slice(&tag);
        a.on_datagram(addr(PORT_B), &v4, 2, &mut q);
        assert_eq!(
            a.handshake_state(),
            handshake::State::Failed(FailReason::OtherVersion { theirs: 4 })
        );
        assert_eq!(a.recv_counts().other_version, 1);
    }

    #[test]
    fn a_fresh_restart_back_to_the_same_peer_key_continues_the_sequence() {
        let mut a = link(PORT_B, 9);
        a.set_retry_window(WINDOW);
        let mut b = link(PORT_A, 2);
        let mut other = Link::new(
            Config::single(hs_cfg(3), SECRET, addr(PORT_A), KeySeed([0xB2; 32])),
            0,
        );
        let mut qb = Q::default();
        b.poll(1, &mut qb);
        let b_hello = qb.0.first().cloned().expect("B の HELLO");
        let mut qo = Q::default();
        other.poll(1, &mut qo);
        let other_hello = qo.0.first().cloned().expect("起こし直した B の HELLO");
        let mut q = Q::default();
        let mut seen: Vec<(DirKeys, [u8; 8])> = Vec::new();
        let mut keys_before = None;
        let mut after_restart = 0;
        for t in 1..14_000u32 {
            match t {
                1 => {
                    a.on_datagram(addr(PORT_B), &b_hello, t, &mut q);
                    keys_before = a.dir_keys();
                }
                500 => {
                    a.on_datagram(addr(PORT_B), &other_hello, t, &mut q);
                }
                12_000 => {
                    assert_eq!(a.restarts().last.map(|(_, k)| k), Some(Restart::Fresh));
                    assert!(a.dir_keys().is_none(), "最初からの作り直しで鍵を捨てない");
                    a.on_datagram(addr(PORT_B), &b_hello, t, &mut q);
                }
                _ => {}
            }
            a.poll(t, &mut q);
            for bytes in std::mem::take(&mut q.0) {
                if let (Some(f), Some(k)) = (nonce_field_of(&bytes), a.dir_keys()) {
                    assert!(
                        !seen.contains(&(k, f)),
                        "{t} ms: 同じ鍵で同じ nonce を使った {f:?}"
                    );
                    seen.push((k, f));
                    if t >= 12_000 {
                        after_restart += 1;
                    }
                }
            }
            q.1.clear();
        }
        assert_eq!(a.restarts().count, 1);
        assert_eq!(
            a.dir_keys(),
            keys_before,
            "同じ相手の鍵へ戻っていない（検査の前提）"
        );
        assert!(
            after_restart > 0,
            "作り直しの後に封じた便を送っていない（効く期間が無い）"
        );
        assert!(
            seen.len() > after_restart,
            "作り直しの前に封じた便を送っていない（効く期間が無い）"
        );
    }
}
