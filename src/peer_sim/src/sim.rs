//! peer_sim（検査用の偽の対戦相手）の本体。花映塚なしで`higanr_core`の接続・選択・マッチを本物のUDPの上で進める。
//! ゲームの代わりに式で決まるワード（`word`）を自分の入力として送り、使った入力の列を`Report`に残す。
//!
//! 進み方（`Phase`）:
//! 1. 接続したら選択に入る。台本（`menu_plan.rs`）がなければホストが「決定」を1回押すだけで選択を終える
//! 2. 両者のSELECTが揃ったら`load_ms`だけ待つ。ゲームの読み込みの代わり
//! 3. マッチを進める。終わったら2の待ちに戻って次のマッチへ進む。選択は最初の1回だけ
//! 4. 全部のマッチを終えたらBYE(終了)を送り、相手のBYEを受けてから`LINGER_MS`待って終える
//!
//! マッチの進め方:
//! - `play`（delay方式）: 1フレームの枠（既定60 fps）ごとに1回更新する。枠の中で相手の入力が揃わなければstallと数え、次の枠で同じフレームをやり直す
//! - `play_rollback`: 枠の使い方は同じ。相手の入力が届く前は予測で進める
//! - `follow_play`（`SimConfig::follow`。相手に付いていく形）: 本物の花映塚が相手のときに使う。マッチの長さはゲームが決めるので相手が進んだ分だけ進める。終わりも相手の通知で決める。枠を使わないのでstallは数えない
//!
//! 1本のスレッドで`poll_ms`（既定1 ms）ごとに受信を取り出して時計を進める。
//! 受けたパケットの振り分けは`higanr_core::link`がする（DLLと同じもの）。

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use higanr_core::auth::Secret;
use higanr_core::candidate::Candidates;
use higanr_core::check::{
    CheckResult, INPUT_DIGEST_INIT, check_from_input_digest, input_digest_push, is_check_frame,
};
use higanr_core::frame::apply_frame;
use higanr_core::guard::{self, Scope};
use higanr_core::handshake::{self, FailReason, ModeWish, Name};
use higanr_core::link::{self, Connected, Link, Outlet, Recv, SelExit};
use higanr_core::liveness;
use higanr_core::lockstep::{self, Applied, CaptureError, LatError, Role, by_seat};
use higanr_core::menu_model::{
    self, APPLY_CLEAR_BITS, Model, Outcome, SCREEN_CHARA, SCREEN_DIFFICULTY, TRANSITION_BITS,
    map_select_byte,
};
use higanr_core::pacing::{DEFAULT_FPS, Grid, MAX_FPS, MIN_FPS};
use higanr_core::rollback::{self, CheckValues, Mode, Tick, TickReport, Window};
use higanr_core::selection::{self, Agreed, Press};
use higanr_core::stun::{Query, QueryState, TransactionId};
use higanr_core::wire::{self, Datagram};
use higanr_core::wire::{ByeReason, Check, FormatValue, Record, Seat, Select, Step, StepKind};

use crate::fault::{FaultConfig, FaultCounts, Faults, Relabel, take_due};
use crate::menu_plan::{FrameIn, MenuPlan, Runner, SimCursor, sim_align_press};
use crate::spectate_host::{self, SpectateHostOpts, SpectateHostReport, SpectateSide};

const US_PER_SEC: u64 = 1_000_000;

/// 実行の設定のうち`SimConfig`に入れないもの。
/// `SimConfig`はpeer_simとDLLの検査がフィールドを全部書いて作る。こちらに足せばその検査を直さずに済む。
#[derive(Debug, Clone, Copy)]
pub struct RunOpts<'a> {
    /// 選択の台本（`menu_plan.rs`）。Noneなら台本なしの選択（`Sim::selection_frame`）。
    pub menu: Option<&'a MenuPlan>,
    /// 1秒のフレーム数。範囲はDLLの`[pacing] fps`と同じ。付いていく形のマッチでは使わない。
    pub fps: u64,
    /// 接続の手順が時間切れになっても作り直して待ち続ける長さ（ms。`--wait-sec`）。Noneなら作り直さず10秒でやめる。
    pub wait_ms: Option<u32>,
    /// 通信してよいアドレスの範囲（`--scope`。既定loopback）。受信ソケット・相手の候補・STUNの宛先を始める前に調べ、送る直前にも宛先を調べる。
    pub scope: Scope,
    /// 観戦者へ配信する設定（`--spectate-host`）。配信するのはホストになったときだけ。
    pub spectate: Option<&'a SpectateHostOpts>,
    /// 希望する同期方式とディレイ（`--mode`・`--rb-delay`）。どの同期方式になるかは相手との取り決めで決まる。
    pub mode: ModeWish,
    /// rollbackのとき予測で先へ進める上限R（フレーム数。`--rb-ahead`。1〜16）。相手には送らない。
    pub ahead: u8,
    /// rollbackのとき時刻合わせを使うかどうか（`--rb-sync on|off`）。使わない実行と比べるために切れるようにした。
    pub time_sync: bool,
    /// ホストの決め方（`higanr_core::host_pick`）。Noneなら`role_nonce`の大きい側がホストになる。
    pub host_pick: Option<higanr_core::host_pick::Setup>,
}

impl Default for RunOpts<'_> {
    fn default() -> Self {
        RunOpts {
            menu: None,
            fps: DEFAULT_FPS,
            wait_ms: None,
            scope: Scope::default(),
            spectate: None,
            mode: ModeWish::DELAY,
            ahead: rollback::DEFAULT_AHEAD,
            time_sync: true,
            host_pick: None,
        }
    }
}

/// フレームの枠の並び。j番目の枠は`base_us + floor(j × 1秒 ÷ fps)`から始まる（µs。DLLの`[pacing]`と同じ`Grid`）。
/// 前の枠に1周期を足すと端数の誤差が積もるので毎回jから計算する。
#[derive(Debug, Clone, Copy)]
struct Slots {
    /// 基点を0にした格子。基点は`base_us`で足す。
    grid: Grid,
    base_us: u64,
    j: u64,
}

impl Slots {
    fn new(grid: Grid, base_us: u64) -> Slots {
        Slots {
            grid,
            base_us,
            j: 0,
        }
    }

    fn start(&self) -> u64 {
        self.base_us.saturating_add(self.grid.at(self.j))
    }

    fn end(&self) -> u64 {
        self.base_us
            .saturating_add(self.grid.at(self.j.saturating_add(1)))
    }

    fn advance(&mut self) {
        self.j = self.j.saturating_add(1);
    }
}

/// `fps`が`MIN_FPS`〜`MAX_FPS`の外なら断る。
pub fn check_fps(fps: u64) -> Result<(), String> {
    if (MIN_FPS..=MAX_FPS).contains(&fps) {
        Ok(())
    } else {
        Err(format!("fps は {MIN_FPS}〜{MAX_FPS}（{fps} は範囲の外）"))
    }
}

fn frame_grid(fps: u64) -> Result<Grid, SimError> {
    check_fps(fps).map_err(SimError::Refused)?;
    Grid::new(0, US_PER_SEC, fps)
        .ok_or_else(|| SimError::Refused(format!("fps {fps} で枠が刻めない")))
}

/// 全部のマッチを終えて相手のBYEを受けてから、実行を終えるまでの待ち（ms）。
/// 自分のBYEが失われても相手が1秒ごとに送るPINGにBYEで答えられる。PING 2回分待つ。
pub const LINGER_MS: u32 = 2 * liveness::PING_INTERVAL_MS + 500;

/// ディレイの切替の台本の1行。自分がホストのときだけ使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatStep {
    pub seg: u16,
    /// マッチの中の取得のフレーム。この取得の直前に切替を要求する（`request_delay`）。
    pub frame: u32,
    pub delay: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimConfig {
    /// 相手の候補のアドレスの1つ目。
    pub peer: SocketAddr,
    /// 2つ目以降の候補。候補の全部へHELLOを送り、最初に返答が来た経路を使う。
    pub extra_peers: Vec<SocketAddr>,
    /// 接続の秘密の乱数。両者で同じ値にする（既定は`cli::DEFAULT_SECRET`）。
    pub secret: Secret,
    /// STUNの問い合わせ先（`RunOpts::scope`の範囲の中だけ）。Noneなら問い合わせない。答えは記録に出すだけで接続は答えを待たない。
    pub stun: Option<SocketAddr>,
    pub name: String,
    pub session_id: u32,
    pub role_nonce: u64,
    /// 希望するディレイ（0〜9）。
    pub latency: u8,
    /// 自分がホストになったときのサイド。
    pub host_seat: Seat,
    pub seed: u64,
    /// 相手のマッチの長さに付いていくかどうか（ファイルの先頭の`follow_play`）。trueなら`segs`と`frames_per_seg`は使わない。
    /// `lat_script`のsegは相手と同じ数え方。
    pub follow: bool,
    /// 送る入力ワードのマスク（`--mask`。既定はDLLと同じ`MATCH_SEND_MASK`）。本物の花映塚が相手のときはゲームの画面を動かすビット（Z・Esc・上下）を落とす。
    /// 0になったワードもそのまま送る。
    pub word_mask: u16,
    /// SELECTに載せる自分の初期ライフ（1〜10）。DLLはこの値をゲームの相手のサイドへ書く。
    pub life: u8,
    /// 受信を取り出して時計を進める間隔（ms。0は1とみなす）。大きくすると何通か溜まってからまとめて渡す形を検査できる。
    pub poll_ms: u32,
    pub segs: u32,
    pub frames_per_seg: u32,
    /// マッチの前にゲームの読み込みの代わりに待つ長さ（ms）。
    /// 両者で違う値にすると先に終えた側のINPUTを相手が読み込み中に受ける形を検査できる。
    pub load_ms: u32,
    pub lat_script: Vec<LatStep>,
    pub fault: FaultConfig,
    /// 実行の上限（ms）。終わっていなくてもやめる。検査が止まったままになるのを防ぐ。
    pub max_ms: u32,
}

/// 使った1フレームの入力。`delay`はこのフレームを使った後のディレイ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rec {
    pub seg: u16,
    pub frame: u32,
    pub p1: u16,
    pub p2: u16,
    pub delay: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FollowCounts {
    /// 次のマッチのINPUTが届いたのでマッチを終えた回数（再戦）。
    pub next_seg: u32,
    /// 相手が次の選択に入ったのでマッチを終えた回数（メニューへ戻った）。
    pub peer_selecting: u32,
    /// マッチの外で届いたので使わなかった通知の数。
    pub ignored: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// 全部のマッチを終えた。付いていく形では相手のBYE(終了)を受けて終えた。
    /// `peer_bye`: 相手のBYEを受けたかどうか。falseなら相手からの受信が60秒途絶えて終えた
    Finished { peer_bye: bool },
    /// 接続の手順でやめた。
    HandshakeFailed(handshake::FailReason),
    /// 全部のマッチを終える前に相手から終了以外のBYEを受けた。
    PeerBye(ByeReason),
    /// 全部のマッチを終える前に相手からの受信が60秒途絶えた。相手へBYE(切断)を送った。
    Dead,
    /// CHECKが一致しなかった。相手へBYE(ズレ検出)を送った。
    Desync { local: Check, remote: Check },
    /// 選択の台本の実行で、適用された押下が画面のモデルに合わなかった（両者の画面が食い違った）。相手へBYE(取消)を送った。
    MenuDiverged {
        step: Step,
        mismatch: menu_model::Mismatch,
    },
    /// `max_ms`を過ぎた。接続していてまだ閉じていなければBYE(終了)を1通送ってから終える（`Sim::finish`）。
    Deadline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuReport {
    pub items: usize,
    pub done: usize,
    /// ゲストのとき、要求が捨てられたので押し直した回数（`menu_plan::RETRY_FRAMES`待ってから押す）。
    pub retries: u32,
    /// 選択に入った回数。接続したとき・選択の外から入り直したとき・マッチから戻ったときに数える。
    pub selections: u32,
    /// 難易度の画面でキャンセルして選択の外へ出た回数。
    pub left_to_mode: u32,
    /// 最後に入った選択の画面のモデル（難易度・マップ・両サイドの決定済みの値）。接続しなければNone。
    pub model: Option<Model>,
    /// 相手の入力ワードが変わったときの記録（そのワードを使ったstep, ワード）。
    pub remote_words: Vec<(u16, u16)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatResult {
    pub seg: u16,
    pub frame: u32,
    pub delay: u8,
    pub result: Result<(), LatError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    /// 受信の数え。相手のアドレス以外・復号できない・session_id違い・接続前のものを含む。
    pub recv: link::RecvCounts,
    /// 接続した後の数え（INPUTの扱い・取得の溢れ・CHECKの一致）。接続しなければ0。
    pub conn: link::ConnCounts,
    pub sends: u64,
    pub send_errors: u64,
    /// 宛先が範囲（`RunOpts::scope`）の外なので送らなかった数。セッションは候補と送信元にしか送らないので0のはず。
    pub send_refused: u64,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub end: End,
    pub role: Option<Role>,
    pub seat: Option<Seat>,
    pub delay_start: Option<u8>,
    pub mode: Option<Mode>,
    pub peer_name: String,
    pub agreed: Option<Agreed>,
    pub recs: Vec<Rec>,
    /// 相手の入力が枠の終わりまでに揃わなかった枠（stall）の数。`max_stall_run`は連続した数の最大。
    pub stalls: u32,
    pub max_stall_run: u32,
    /// 相手の入力が届いてから、そのフレームを使うまでの時間（µs）。フレームの順に並ぶ。
    pub arrival_to_apply_us: Vec<u64>,
    pub check_matches: u32,
    pub rtt_ms: Option<u32>,
    pub lat_results: Vec<LatResult>,
    pub counts: Counts,
    pub faults: FaultCounts,
    pub handshake: handshake::Counters,
    pub selection: Option<selection::Counters>,
    pub lockstep: Option<lockstep::Stats>,
    /// rollbackに決まったときだけSome（予測・進め直し・待ちの数）。
    pub rollback: Option<rollback::Stats>,
    pub liveness: Option<liveness::Counters>,
    pub check_dropped: u32,
    pub follow: Option<FollowCounts>,
    /// 適用された押下（画面を移る操作）。自分と相手の両方を適用の順に並べる。台本なしの選択では画面0の「決定」1つ。
    pub presses: Vec<Step>,
    pub menu: Option<MenuReport>,
    /// STUNの問い合わせの最後の状態。`SimConfig::stun`を渡したときだけSome。
    pub stun: Option<QueryState>,
    pub path: Option<SocketAddr>,
    /// `RunOpts::fps`と、送信に足した一定の遅れ（`FaultConfig::one_way_ms`）。要約に出す。
    pub fps: u64,
    pub one_way_ms: u32,
    /// 相手に名乗ったプロトコルのバージョン。`FaultConfig::claim_ver`があればその値、なければ`wire::PROTO_VER`。
    pub proto_ver: u8,
    /// `RunOpts::wait_ms`の値と、接続の手順を作り直した回数・直前の理由（`restarts`）。
    pub retry_window_ms: Option<u32>,
    pub restarts: link::Restarts,
    pub max_ms: u32,
    pub spectate: Option<SpectateHostReport>,
    /// `End::Deadline`で終えるときにBYE(終了)を送ったかどうか。接続する前と、もう閉じていた・切れていたときはfalse。
    pub deadline_bye: bool,
    pub elapsed_ms: u32,
}

#[derive(Debug)]
pub enum SimError {
    /// 設定の誤り。範囲の外の宛先と受信ソケットを含む。
    Refused(String),
    Io(std::io::Error),
}

impl std::fmt::Display for SimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SimError::Refused(s) => write!(f, "{s}"),
            SimError::Io(e) => write!(f, "ソケットの操作に失敗: {e}"),
        }
    }
}

impl From<std::io::Error> for SimError {
    fn from(e: std::io::Error) -> Self {
        SimError::Io(e)
    }
}

/// フレーム`capture_frame`で取る自分の入力ワード。引数だけで決まるので検査の側でも同じ列を計算できる。0は返さない。
pub fn word(seed: u64, seg: u16, capture_frame: u32) -> u16 {
    // seedを先にかき混ぜる。seedとフレームをそのままXORすると近いseedの列が1フレームずれて重なる。
    let z = mix(mix(seed) ^ (u64::from(seg) << 32) ^ u64::from(capture_frame));
    match z as u16 {
        0 => 1,
        w => w,
    }
}

pub(crate) fn mix(x: u64) -> u64 {
    let mut z = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// 台本なしの選択で送る自分のSELECT。ゲームがないので値に意味はない。マップと難易度は食い違いにならないよう両者で同じ値にする。
fn own_select(cfg: &SimConfig) -> Select {
    Select {
        match_no: 0,
        chara: (cfg.seed % 16) as u8,
        color: 0,
        life: cfg.life,
        charge: 0,
        map: 0,
        difficulty: 0,
        cpu_1p: 0,
        cpu_2p: 0,
        background: 0,
        rng_seed: cfg.seed as u16,
        option_digest: 0,
    }
}

fn seat_index(s: Seat) -> usize {
    match s {
        Seat::P1 => 0,
        Seat::P2 => 1,
    }
}

/// 選択の台本でマップが決定したときの自分のSELECT。シードはホストだけが入れる。
/// マップは一覧の値をSELECTの1バイトにしたもの（−1 = 0xFF、−2 = 0xFE）。
/// マッチから戻った選択では難易度を選ばない。モデルに難易度がなければ前の選択の値`carried`を使う。
fn menu_select(
    cfg: &SimConfig,
    role: Role,
    seat: usize,
    model: &Model,
    carried: Option<u8>,
) -> Select {
    let d = model.decided(seat).unwrap_or_default();
    Select {
        match_no: 0,
        chara: d.chara,
        color: d.color,
        life: cfg.life,
        charge: 0,
        map: map_select_byte(model.map_item().unwrap_or(0)),
        difficulty: model.difficulty().or(carried).unwrap_or(0),
        cpu_1p: 0,
        cpu_2p: 0,
        background: 0,
        rng_seed: if role == Role::Host {
            cfg.seed as u16
        } else {
            0
        },
        option_digest: 0,
    }
}

/// 送信側。ソケット・送信の壊し方・遅らせたパケット・送ってよい範囲を持つ。受信側と別に借用できるよう分けた。
/// 観戦者への配信（`spectate_host`）と観戦者（`watch`）もこれで送る。壊し方と範囲のチェックを1か所にまとめるため。
pub(crate) struct Tx {
    pub(crate) sock: UdpSocket,
    pub(crate) faults: Faults,
    /// 遅らせて送るパケット。(送る時刻ms, (宛先, バイト列))。送信を頼まれた順に並ぶ。
    delayed: Vec<(u32, (SocketAddr, Vec<u8>))>,
    pub(crate) sends: u64,
    pub(crate) send_errors: u64,
    pub(crate) send_refused: u64,
    /// 送ってよいアドレスの範囲。送る直前に調べる。
    scope: Scope,
    /// 別のバージョンを名乗る検査のときだけSome。対戦の通信だけに使い、観戦者への配信には使わない。
    relabel: Option<Relabel>,
}

impl Tx {
    pub(crate) fn new(sock: UdpSocket, fault: FaultConfig, scope: Scope) -> Tx {
        Tx {
            sock,
            faults: Faults::new(fault),
            delayed: Vec::new(),
            sends: 0,
            send_errors: 0,
            send_refused: 0,
            scope,
            relabel: None,
        }
    }

    /// セッションが作った1通を壊し方の設定（落とす・遅らせる・重ねる）に従って`to`へ送る。
    pub(crate) fn send(&mut self, now: u32, to: SocketAddr, bytes: &[u8]) {
        // バージョンの書き換えを先にする。落とす・遅らせる・重ねるのは書き換えた後のパケット。
        let relabeled = self.relabel.as_ref().and_then(|r| r.apply(bytes));
        let bytes = relabeled.as_deref().unwrap_or(bytes);
        for after_ms in self.faults.copies().into_iter().flatten() {
            self.send_after(now, after_ms, to, bytes);
        }
    }

    /// `after_ms`の後に送る。0ならすぐ送る。遅らせた分は`flush`が送る。
    fn send_after(&mut self, now: u32, after_ms: u32, to: SocketAddr, bytes: &[u8]) {
        if after_ms == 0 {
            self.raw(to, bytes);
        } else {
            self.delayed
                .push((now.wrapping_add(after_ms), (to, bytes.to_vec())));
        }
    }

    /// 1通を送る。宛先は始める前に調べた候補か送信元だが、送る直前にも範囲の中かを調べる。
    fn raw(&mut self, to: SocketAddr, bytes: &[u8]) {
        if !self.may_send(to) {
            self.send_refused += 1;
            return;
        }
        self.sends += 1;
        if self.sock.send_to(bytes, to).is_err() {
            self.send_errors += 1;
        }
    }

    /// 宛先が範囲の中かどうか。`raw`が送る直前に見る。検査が直接呼べるよう分けた。
    fn may_send(&self, to: SocketAddr) -> bool {
        guard::allows(self.scope, to)
    }

    pub(crate) fn flush(&mut self, now: u32) {
        for (to, b) in take_due(&mut self.delayed, now) {
            self.raw(to, &b);
        }
    }
}

pub(crate) struct At<'a> {
    pub(crate) tx: &'a mut Tx,
    pub(crate) now: u32,
}

impl Outlet for At<'_> {
    fn send(&mut self, to: SocketAddr, bytes: &[u8]) {
        self.tx.send(self.now, to, bytes);
    }
}

/// 相手の候補の一覧（`peer`と`extra_peers`）を作る。どれかが`scope`の範囲の外なら断る。
fn candidates(cfg: &SimConfig, scope: Scope) -> Result<Candidates, SimError> {
    let mut all = vec![cfg.peer];
    all.extend_from_slice(&cfg.extra_peers);
    for &a in &all {
        guard::check_peer(a, scope).map_err(SimError::Refused)?;
    }
    Candidates::from_addrs(&all)
        .map_err(|e| SimError::Refused(format!("相手の候補 {all:?} が並べられない: {e:?}")))
}

/// STUNのtransaction id（96 bit）。peer_simはOSの乱数を持たない（stdだけ）ので時刻とrole_nonceから作る。
/// 推測されうる弱い値。検査ではloopbackの偽の応答役にしか送らない。`--scope internet`なら外のSTUNサーバーにもこの値で送る。
fn stun_txn(cfg: &SimConfig) -> TransactionId {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let a = mix(t ^ cfg.role_nonce);
    let b = mix(a ^ u64::from(std::process::id()));
    let mut out = [0u8; 12];
    out[..8].copy_from_slice(&a.to_le_bytes());
    out[8..].copy_from_slice(&b.to_le_bytes()[..4]);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Selecting,
    /// 自分は選択を終えた。両者のSELECTが揃うのを待つ。
    WaitSelect,
    /// 難易度の画面でキャンセルして選択の外へ出た（選択の台本の実行だけ）。相手が次の選択に入るか台本の`enter`が来るまで待つ。
    Left,
    /// マッチの前の読み込みの代わりの待ち。値は待ちを終える時刻（ms）。
    Loading(u32),
    Playing,
    Done,
}

/// 接続した後の進み具合。プロトコルのステートマシンはセッションの`Connected`が持つ。
struct Play {
    phase: Phase,
    seg_idx: u32,
    grid: Grid,
    /// 選択のフレームの枠。今の枠の始まりが来たら1フレーム進めて次の枠へ移る。
    sel: Slots,
    // ---- マッチ ----
    slot: Slots,
    /// 今の枠でフレームを更新したかどうか。
    slot_advanced: bool,
    /// 今の枠でrollbackが時刻合わせの待ち（`Wait::Sync`）を返したかどうか。trueなら枠の終わりまで更新を試さない。
    slot_sync_wait: bool,
    /// 今の枠で自分の入力をまだ取っていないかどうか。
    want_capture: bool,
    stall_run: u32,
    digest: u64,
    /// (マッチの番号, フレーム) → 相手の入力ワードが最初に届いた時刻（µs）。
    arrivals: HashMap<(u16, u32), u64>,
    lat_done: Vec<bool>,
    /// 相手のBYEを最初に見た時刻（ms）。
    peer_bye_at: Option<u32>,
    menu: Option<MenuRun>,
    // ---- 観戦（`spectate_host`）。配信するのはホストのときだけ ----
    /// 観戦者へ配信する記録を作るかどうか。配信の設定があり自分がホストのときtrue。
    sp_on: bool,
    /// 観戦者へ配信する記録。`tick`の終わりに`spectate_host`へまとめて渡す。関数ごとに借用を分けるため、作った所では渡さない。
    sp_q: Vec<Record>,
    /// 選択を終えたときの自分のSELECT。相手の分と揃ったら両サイドの分を観戦者へ送る。
    own_select: Option<Select>,
    win: NoGame,
    /// 今のマッチで相手が作った入力ワードの数。届いたINPUTの`base + ワード数`の最大。
    /// 付いていく形のrollbackだけが使う。マッチごとに0に戻す。
    peer_top: u32,
}

/// rollbackに渡すゲームの代わり。状態がないので`save`と`restore`は何もしない。
/// マッチの最後のフレーム`last`を更新すると次の場面の要求を立てる。
/// 確定した (フレーム, 1P, 2P)は`rows`に溜め、呼び手がdelay方式と同じ`Sim::record_row`へ渡す。
/// `check_values`は空の値を返す。peer_simのCHECKは`record_row`が入力の列のダイジェストから作る。
#[derive(Debug, Default)]
struct NoGame {
    last: u32,
    rows: Vec<(u32, u16, u16)>,
}

impl Window for NoGame {
    fn save(&mut self, _frame: u32) {}
    fn restore(&mut self, _frame: u32) {}
    fn tick(&mut self, t: Tick) -> TickReport {
        TickReport {
            boundary: t.frame == self.last,
        }
    }
    fn check_values(&mut self) -> CheckValues {
        CheckValues::default()
    }
    fn confirmed(&mut self, frame: u32, p1: u16, p2: u16) {
        self.rows.push((frame, p1, p2));
    }
}

impl Play {
    fn spec(&mut self, r: Record) {
        if self.sp_on {
            self.sp_q.push(r);
        }
    }

    /// 観戦者へマッチの始まり（`Seg`とサイドごとの名前）を送る。DLLの`spec_seg`と同じ並び。
    fn spec_seg(&mut self, seg: u16, c: &Connected) {
        for r in higanr_core::spectate::seg_head(seg, &c.established()) {
            self.spec(r);
        }
    }
}

struct MenuRun {
    runner: Runner,
    model: Model,
    /// 前の選択で決まった難易度。付いていく形でマッチから戻った選択では難易度を選ばないので残しておく。
    difficulty: Option<u8>,
    /// 直前の相手の入力ワード。変わったときだけ記録するために比べる。
    last_remote: u16,
    /// 自分のサイドのキャラのカーソル。MENUに載せて相手へ知らせる。
    cursor: SimCursor,
}

struct Sim<'c> {
    cfg: &'c SimConfig,
    menu_plan: Option<&'c MenuPlan>,
    grid: Grid,
    t0: Instant,
    tx: Tx,
    link: Link,
    play: Option<Play>,
    /// STUNのサーバーと問い合わせ。接続と並行して進める。接続は答えを待たない。
    stun: Option<(SocketAddr, Query)>,
    spectate: Option<SpectateSide>,
    rep: Report,
}

/// 選択の台本なしで1回実行する。`sock`は呼び手が開いたUDPソケット。
/// 宛先か`sock`がloopbackの外なら1通も送らずに`SimError::Refused`を返す。
pub fn run(cfg: &SimConfig, sock: UdpSocket) -> Result<Report, SimError> {
    run_with_menu(cfg, sock, None)
}

/// `run`に選択の台本を足したもの。`menu`がNoneなら`run`と同じ。
pub fn run_with_menu(
    cfg: &SimConfig,
    sock: UdpSocket,
    menu: Option<&MenuPlan>,
) -> Result<Report, SimError> {
    run_opts(
        cfg,
        sock,
        RunOpts {
            menu,
            ..RunOpts::default()
        },
    )
}

pub fn run_opts(cfg: &SimConfig, sock: UdpSocket, opts: RunOpts) -> Result<Report, SimError> {
    let mut sim = prepare(cfg, sock, opts)?;
    let end = sim.main_loop()?;
    Ok(sim.finish(end))
}

/// 設定を調べて実行前の状態を作る。1通も送らない。
/// 検査は`main_loop`を使わず、この状態を仮の時刻で直接進めることがある。
fn prepare<'c>(
    cfg: &'c SimConfig,
    sock: UdpSocket,
    opts: RunOpts<'c>,
) -> Result<Sim<'c>, SimError> {
    let menu = opts.menu;
    let grid = frame_grid(opts.fps)?;
    let local = sock.local_addr()?;
    guard::check_bind(local, opts.scope, "受信ソケット").map_err(SimError::Refused)?;
    let peers = candidates(cfg, opts.scope)?;
    if let Some(s) = cfg.stun {
        guard::check_peer(s, opts.scope).map_err(SimError::Refused)?;
    }
    cfg.fault.validate().map_err(SimError::Refused)?;
    if !(1..=10).contains(&cfg.life) {
        return Err(SimError::Refused("初期ライフは 1〜10".to_string()));
    }
    if !cfg.follow && (cfg.segs == 0 || cfg.frames_per_seg == 0) {
        return Err(SimError::Refused(
            "seg の数と seg のフレーム数は 1 以上".to_string(),
        ));
    }
    // ディレイの切替の台本はdelay方式でしか効かない。rollbackを希望してもdelay方式に決まることがあり、どちらになったかで台本の意味が変わるので先に断る。
    if opts.mode.mode == Mode::Rollback && !cfg.lat_script.is_empty() {
        return Err(SimError::Refused(
            "rollback を望む実行は --lat と一緒に使わない（latency の切替は delay 方式だけ）"
                .to_string(),
        ));
    }
    let spectate = opts
        .spectate
        .map(|o| SpectateSide::open(o, opts.scope))
        .transpose()?;
    sock.set_nonblocking(true)?;
    let mut link = Link::new(
        link::Config {
            handshake: handshake::Config {
                session_id: cfg.session_id,
                role_nonce: cfg.role_nonce,
                latency: cfg.latency,
                name: Name::new(&cfg.name),
                host_seat: cfg.host_seat,
            },
            secret: cfg.secret,
            peers,
            key_seed: crate::keys::fresh_seed(),
        },
        0,
    );
    link.set_mode(opts.mode, opts.ahead);
    link.set_time_sync(opts.time_sync);
    link.set_host_pick(opts.host_pick);
    // 指定がなければ呼ばない。既定の実行は`set_retry_window`を使わない形のままにする。
    if let Some(w) = opts.wait_ms {
        link.set_retry_window(w);
    }
    Ok(Sim {
        cfg,
        menu_plan: menu,
        grid,
        t0: Instant::now(),
        tx: Tx {
            sock,
            faults: Faults::new(cfg.fault),
            delayed: Vec::new(),
            sends: 0,
            send_errors: 0,
            send_refused: 0,
            scope: opts.scope,
            relabel: cfg
                .fault
                .claim_ver
                .map(|v| Relabel::new(&cfg.secret, cfg.session_id, v)),
        },
        link,
        play: None,
        stun: cfg.stun.map(|s| (s, Query::new(stun_txn(cfg)))),
        spectate,
        rep: Report {
            end: End::Deadline,
            role: None,
            seat: None,
            delay_start: None,
            mode: None,
            peer_name: String::new(),
            agreed: None,
            recs: Vec::new(),
            stalls: 0,
            max_stall_run: 0,
            arrival_to_apply_us: Vec::new(),
            check_matches: 0,
            rtt_ms: None,
            lat_results: Vec::new(),
            counts: Counts::default(),
            faults: FaultCounts::default(),
            handshake: handshake::Counters::default(),
            selection: None,
            lockstep: None,
            rollback: None,
            liveness: None,
            check_dropped: 0,
            follow: cfg.follow.then(FollowCounts::default),
            presses: Vec::new(),
            menu: menu.map(|m| MenuReport {
                items: m.items.len(),
                done: 0,
                retries: 0,
                selections: 0,
                left_to_mode: 0,
                model: None,
                remote_words: Vec::new(),
            }),
            stun: None,
            path: None,
            fps: opts.fps,
            one_way_ms: cfg.fault.one_way_ms,
            proto_ver: cfg.fault.claim_ver.unwrap_or(higanr_core::wire::PROTO_VER),
            retry_window_ms: opts.wait_ms,
            restarts: link::Restarts::default(),
            max_ms: cfg.max_ms,
            spectate: None,
            deadline_bye: false,
            elapsed_ms: 0,
        },
    })
}

impl Sim<'_> {
    fn now_us(&self) -> u64 {
        self.t0.elapsed().as_micros() as u64
    }

    fn now_ms(&self) -> u32 {
        (self.now_us() / 1_000) as u32
    }

    fn main_loop(&mut self) -> Result<End, SimError> {
        let mut buf = [0u8; 2048];
        loop {
            let now = self.now_ms();
            if now >= self.cfg.max_ms {
                return Ok(End::Deadline);
            }
            loop {
                match self.tx.sock.recv_from(&mut buf) {
                    Ok((n, from)) => {
                        let bytes = buf.get(..n).unwrap_or(&[]);
                        // STUNのサーバーからの答えは問い合わせへ渡す。問い合わせていなければセッションが数えて捨てる。
                        if wire::classify(bytes) == Datagram::Stun
                            && let Some((server, q)) = self.stun.as_mut()
                            && from == *server
                        {
                            q.on_datagram(bytes);
                            continue;
                        }
                        if let Some(end) = self.on_datagram(from, bytes) {
                            return Ok(end);
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    // 先に終えた相手の閉じたポートへ送ると次の受信がWSAECONNRESETになる。読み飛ばす。
                    Err(e) if e.kind() == ErrorKind::ConnectionReset => continue,
                    Err(e) => return Err(SimError::Io(e)),
                }
            }
            let ended = self.tick();
            let now = self.now_ms();
            if let Some(s) = self.spectate.as_mut() {
                s.pump(now)?;
            }
            if let Some(end) = ended {
                return Ok(end);
            }
            if let Some((server, q)) = self.stun.as_mut()
                && let Some(req) = q.poll_send(now)
            {
                // 壊すのは相手への送信だけ。STUNの問い合わせは壊さない。
                self.tx.raw(*server, &req);
            }
            self.tx.flush(now);
            std::thread::sleep(Duration::from_millis(u64::from(self.cfg.poll_ms.max(1))));
        }
    }

    fn on_datagram(&mut self, from: SocketAddr, bytes: &[u8]) -> Option<End> {
        // 別のバージョンを名乗る検査では受けたパケットのバージョンも入れ替えてからセッションへ渡す。
        let relabeled = self.tx.relabel.as_ref().and_then(|r| r.apply(bytes));
        let bytes = relabeled.as_deref().unwrap_or(bytes);
        let now = self.now_ms();
        let now_us = self.now_us();
        let r = self.link.on_datagram(
            from,
            bytes,
            now,
            &mut At {
                tx: &mut self.tx,
                now,
            },
        );
        self.maybe_start();
        match r {
            Recv::Nothing => None,
            Recv::NextSeg { .. } => {
                self.follow_signal(false, now, now_us);
                None
            }
            Recv::PeerSelecting => {
                if self.play.as_ref().map(|p| p.phase) == Some(Phase::Left) {
                    // 選択の外で待っている間に相手が先に次の選択に入った。
                    if let (Some(c), Some(p)) = (self.link.connected_mut(), self.play.as_mut())
                        && let Some(m) = p.menu.as_mut()
                    {
                        m.runner.peer_entered();
                        Self::enter_menu(c, p, &mut self.rep, SCREEN_DIFFICULTY);
                    }
                } else {
                    self.follow_signal(true, now, now_us);
                }
                None
            }
            Recv::Input {
                seg,
                base,
                words,
                frame,
            } => {
                // まだ使っていないフレームのワードが最初に届いた時刻を残す（`arrival_to_apply_us`）。
                if let Some(p) = self.play.as_mut() {
                    p.peer_top = p.peer_top.max(base.saturating_add(words));
                    for k in 0..words {
                        let Some(x) = base.checked_add(k) else {
                            break;
                        };
                        if x >= frame {
                            p.arrivals.entry((seg, x)).or_insert(now_us);
                        }
                    }
                }
                None
            }
            Recv::Desync { local, remote } => Some(End::Desync { local, remote }),
        }
    }

    /// 付いていく形で、相手がマッチを終えたと分かったときの処理。届いている入力を使えるだけ使ってから次へ進む。
    /// `to_select`: true = 相手が次の選択に入った、false = 次のマッチのINPUTが届いた（再戦）
    fn follow_signal(&mut self, to_select: bool, now: u32, now_us: u64) {
        let cfg = self.cfg;
        if !cfg.follow {
            return;
        }
        let (Some(c), Some(p)) = (self.link.connected_mut(), self.play.as_mut()) else {
            return;
        };
        let playing = p.phase == Phase::Playing;
        if playing {
            Self::follow_play(c, p, cfg, &mut self.tx, &mut self.rep, now, now_us);
            Self::end_followed_seg(c, p);
            if to_select {
                p.sel = Slots::new(p.grid, now_us);
                if p.menu.is_some() {
                    // マッチから戻ると何も押さなくてもキャラ選択から始まる。台本は続きの項目から進める。
                    Self::enter_menu(c, p, &mut self.rep, SCREEN_CHARA);
                } else {
                    c.enter_selection();
                    p.phase = Phase::Selecting;
                }
            } else {
                p.phase = Phase::Loading(now.wrapping_add(cfg.load_ms));
            }
        }
        if let Some(f) = self.rep.follow.as_mut() {
            let n = match (playing, to_select) {
                (false, _) => &mut f.ignored,
                (true, true) => &mut f.peer_selecting,
                (true, false) => &mut f.next_seg,
            };
            *n = n.saturating_add(1);
        }
    }

    /// 付いていく形で今のマッチを終える。相手は先に出ている。
    /// `begin_seg`は今のマッチの最後の入力を残すので相手がまだ待っていれば送り返せる。
    fn end_followed_seg(c: &mut Connected, p: &mut Play) {
        let seg = c.lockstep().seg();
        c.begin_seg(seg.wrapping_add(1));
        // 観戦者へ次のマッチの始まりを送る。この後の押下・SELECT・入力は次のマッチのものになる（DLLの`leave_seg`と同じ並び）。
        p.spec_seg(seg.wrapping_add(1), c);
        p.arrivals.clear();
        p.peer_top = 0;
        p.seg_idx += 1;
    }

    /// 接続していたら`Play`を作って選択に入る。台本なしの選択では接続した直後から選択の画面にいるとみなす。
    fn maybe_start(&mut self) {
        if self.play.is_some() {
            return;
        }
        let now_us = self.now_us();
        let Some(c) = self.link.connected_mut() else {
            return;
        };
        let e = c.established();
        self.rep.role = Some(e.role);
        self.rep.seat = Some(e.seat);
        self.rep.delay_start = Some(e.delay);
        self.rep.mode = Some(e.mode);
        self.rep.peer_name = e.peer_name.as_str().to_string();
        let mut p = Play {
            phase: Phase::Selecting,
            seg_idx: 0,
            grid: self.grid,
            sel: Slots::new(self.grid, now_us),
            slot: Slots::new(self.grid, 0),
            slot_advanced: false,
            slot_sync_wait: false,
            want_capture: false,
            stall_run: 0,
            digest: INPUT_DIGEST_INIT,
            arrivals: HashMap::new(),
            lat_done: vec![false; self.cfg.lat_script.len()],
            peer_bye_at: None,
            menu: self.menu_plan.map(|plan| MenuRun {
                runner: Runner::new(plan),
                model: Model::new(SCREEN_DIFFICULTY),
                difficulty: None,
                last_remote: 0,
                cursor: SimCursor::new(seat_index(e.seat)),
            }),
            sp_on: self.spectate.is_some() && e.role == Role::Host,
            sp_q: Vec::new(),
            own_select: None,
            win: NoGame {
                // 付いていく形はマッチの終わりを相手の通知で決めるので場面の要求を立てるフレームを作らない。
                last: if self.cfg.follow {
                    u32::MAX
                } else {
                    self.cfg.frames_per_seg.saturating_sub(1)
                },
                rows: Vec::new(),
            },
            peer_top: 0,
        };
        // 観戦者へ最初のマッチの始まりを送る。選択の押下・SELECT・入力より先に送る（DLLが接続したtickと同じ順）。
        p.spec_seg(c.seg(), c);
        if p.menu.is_some() {
            Self::enter_menu(c, &mut p, &mut self.rep, SCREEN_DIFFICULTY);
        } else {
            c.enter_selection();
        }
        self.play = Some(p);
    }

    /// 台本のある選択に入る。`screen`は最初の画面。接続したときと選択の外からは7（難易度）、マッチから戻ると8（キャラ）。
    fn enter_menu(c: &mut Connected, p: &mut Play, rep: &mut Report, screen: u8) {
        c.enter_selection();
        p.phase = Phase::Selecting;
        if let Some(m) = p.menu.as_mut() {
            m.model = Model::new(screen);
            m.last_remote = 0;
        }
        if let Some(r) = rep.menu.as_mut() {
            r.selections = r.selections.saturating_add(1);
        }
    }

    fn tick(&mut self) -> Option<End> {
        if self.play.is_some()
            && let End::Desync { .. } = self.rep.end
        {
            // 前の`tick`で自分のCHECKを出したときに見つけたズレ。
            return Some(self.rep.end);
        }
        let now = self.now_ms();
        self.link.poll(
            now,
            &mut At {
                tx: &mut self.tx,
                now,
            },
        );
        if let handshake::State::Failed(r) = self.link.handshake_state() {
            // 受けたパケットのバージョンは入れ替えてからセッションに渡した。報告には相手が本当に名乗ったバージョンを出すので元に戻す。
            let r = match (r, self.tx.relabel.as_ref()) {
                (FailReason::OtherVersion { theirs }, Some(rl)) => FailReason::OtherVersion {
                    theirs: rl.swap_ver(theirs),
                },
                _ => r,
            };
            return Some(End::HandshakeFailed(r));
        }
        self.maybe_start();
        let cfg = self.cfg;
        let now_us = self.now_us();
        let c = self.link.connected_mut()?;
        let p = self.play.as_mut()?;

        if p.peer_bye_at.is_none() && c.liveness().peer_bye().is_some() {
            p.peer_bye_at = Some(now);
        }
        match c.liveness().state() {
            liveness::State::Dead => {
                return Some(if p.phase == Phase::Done {
                    End::Finished { peer_bye: false }
                } else {
                    End::Dead
                });
            }
            _ => {
                if p.phase != Phase::Done
                    && let Some(r) = c.liveness().peer_bye()
                    && r != ByeReason::Finished
                {
                    return Some(End::PeerBye(r));
                }
            }
        }

        match p.phase {
            Phase::Selecting => {
                if now_us >= p.sel.start() {
                    p.sel.advance();
                    if p.menu.is_some() {
                        if let Some(end) =
                            Self::menu_frame(c, p, cfg, &mut self.tx, &mut self.rep, now)
                        {
                            return Some(end);
                        }
                    } else {
                        Self::selection_frame(c, p, cfg, &mut self.tx, &mut self.rep, now);
                    }
                }
            }
            Phase::Left => {
                if now_us >= p.sel.start() {
                    p.sel.advance();
                    let seat = seat_index(c.seat());
                    let role = c.role();
                    let enter = p.menu.as_mut().is_some_and(|m| {
                        m.runner
                            .frame(FrameIn {
                                screen: m.model.screen(),
                                seat,
                                role,
                                peer_present: false,
                                aligned: false,
                                pending: None,
                            })
                            .enter
                    });
                    if enter {
                        Self::enter_menu(c, p, &mut self.rep, SCREEN_DIFFICULTY);
                    }
                }
            }
            Phase::WaitSelect => {
                if c.selection().selects_ready() {
                    self.rep.agreed = c.selection().agreed();
                    Self::spec_selects(c, p, self.rep.agreed);
                    p.phase = Phase::Loading(now.wrapping_add(cfg.load_ms));
                }
            }
            Phase::Loading(until) => {
                if (now.wrapping_sub(until) as i32) >= 0 {
                    p.phase = Phase::Playing;
                    p.slot = Slots::new(p.grid, now_us);
                    p.slot_advanced = false;
                    p.slot_sync_wait = false;
                    p.want_capture = true;
                    p.stall_run = 0;
                }
            }
            Phase::Playing if cfg.follow => {
                Self::follow_play(c, p, cfg, &mut self.tx, &mut self.rep, now, now_us)
            }
            Phase::Playing if c.mode() == Mode::Rollback => {
                Self::play_rollback(c, p, cfg, &mut self.tx, &mut self.rep, now, now_us)
            }
            Phase::Playing => Self::play(c, p, cfg, &mut self.tx, &mut self.rep, now, now_us),
            Phase::Done => {
                if let Some(t) = p.peer_bye_at
                    && now.wrapping_sub(t) >= LINGER_MS
                {
                    return Some(End::Finished { peer_bye: true });
                }
            }
        }
        if cfg.follow
            && p.phase != Phase::Done
            && c.liveness().peer_bye() == Some(ByeReason::Finished)
        {
            // 相手が終えた。届いた入力は上の`follow_play`が使えるだけ使った。
            if p.phase == Phase::Playing {
                Self::end_followed_seg(c, p);
            }
            c.close(ByeReason::Finished);
            p.phase = Phase::Done;
            p.spec(Record::End(ByeReason::Finished));
        }
        // この`tick`で作った記録を順番どおりに配信側へ渡す。
        if let Some(s) = self.spectate.as_mut() {
            for r in p.sp_q.drain(..) {
                s.push(r);
            }
        }
        None
    }

    /// 両者のSELECTを観戦者へ両サイド分送る。
    fn spec_selects(c: &Connected, p: &mut Play, agreed: Option<Agreed>) {
        let (Some(own), Some(ag)) = (p.own_select, agreed) else {
            return;
        };
        let own = Select {
            match_no: c.selection().match_no(),
            ..own
        };
        for r in higanr_core::spectate::select_records(c.seat(), own, &ag) {
            p.spec(r);
        }
    }

    /// 台本なしの選択の1フレーム。自分のワードはいつも0。相手が来ていればホストが「決定」を押し、適用されたら選択を終える。
    fn selection_frame(
        c: &mut Connected,
        p: &mut Play,
        cfg: &SimConfig,
        tx: &mut Tx,
        rep: &mut Report,
        now: u32,
    ) {
        // 画面の番号0は「画面を持たない押下」（`wire::Step::screen`）。ゲームの演出がないのでready_okはいつもtrue。
        let press = (c.role() == Role::Host && c.selection().peer_present()).then_some(Press {
            kind: StepKind::Decide,
            value: 0,
            screen: 0,
        });
        let mut decided = None;
        let fo = c.selection_frame(0, press, true, &mut At { tx, now }, |fo| {
            if fo.apply.is_some() {
                let s = own_select(cfg);
                decided = Some(s);
                SelExit::Decided(s)
            } else {
                SelExit::Stay
            }
        });
        if let Some(st) = fo.apply {
            rep.presses.push(st);
            p.spec(Record::Step(st));
            p.own_select = decided;
            p.phase = Phase::WaitSelect;
        }
        // 観戦者は`Step`の次の`Menu`を同じフレームのワードとして使う。そのため`Step`の後に積む（DLLと同じ順）。
        Self::spec_menu(c, p, 0, fo.remote);
    }

    fn spec_menu(c: &Connected, p: &mut Play, local: u16, remote: u16) {
        let (p1, p2) = by_seat(c.seat(), local, remote);
        p.spec(Record::Menu { p1, p2 });
    }

    fn menu_frame(
        c: &mut Connected,
        p: &mut Play,
        cfg: &SimConfig,
        tx: &mut Tx,
        rep: &mut Report,
        now: u32,
    ) -> Option<End> {
        let m = p.menu.as_mut()?;
        let seat = seat_index(c.seat());
        let role = c.role();
        let screen = m.model.screen();
        let mut want = m.runner.frame(FrameIn {
            screen,
            seat,
            role,
            peer_present: c.selection().peer_present(),
            aligned: c.selection().is_aligned(screen),
            pending: c.selection().pending_press(),
        });
        // ホストは画面の合わせ（`Align`）がまだなら台本の押下より先に出す。方向を押しているフレームでは出さない。
        // 押したまま合わせをまたぐと、ゲストの側でその方向が1回余計に数えられるため。
        if role == Role::Host
            && c.selection().align_due(screen)
            && let Some(a) = sim_align_press(screen)
        {
            let dirs_up = want.word & cfg.word_mask & APPLY_CLEAR_BITS != 0;
            want.press = (!dirs_up).then_some(a);
        }
        let word = want.word & cfg.word_mask & !TRANSITION_BITS;
        // MENUに載せる自分のカーソルは、このフレームのワードで動かす前の位置。ゲームも入力の地点では前のtickまでの結果を見せる。
        let (own_screen, own_cursor) = m.cursor.report(screen);
        c.set_menu_cursor(own_screen, own_cursor);
        m.cursor.on_word(screen, word);
        let step_before = c.selection().step();
        let carried = m.difficulty;
        let model = &mut m.model;
        let mut exit = None;
        let mut diverged = None;
        let mut decided = None;
        let fo = c.selection_frame(word, want.press, true, &mut At { tx, now }, |fo| {
            let Some(st) = fo.apply else {
                return SelExit::Stay;
            };
            match model.apply(&st) {
                Ok(Outcome::Stay) => SelExit::Stay,
                Ok(Outcome::LeftToMode) => {
                    exit = Some(Phase::Left);
                    SelExit::Leave
                }
                Ok(Outcome::MapDecided) => {
                    exit = Some(Phase::WaitSelect);
                    let s = menu_select(cfg, role, seat, model, carried);
                    decided = Some(s);
                    SelExit::Decided(s)
                }
                Err(mismatch) => {
                    diverged = Some(End::MenuDiverged { step: st, mismatch });
                    SelExit::Leave
                }
            }
        });
        if let Some(st) = fo.apply {
            rep.presses.push(st);
            if let Some(m) = p.menu.as_mut() {
                m.cursor.on_applied(&st, seat);
            }
            if st.kind == StepKind::Format {
                // 相手のDLLが同期方式の切替を押した。観戦者へは送らない。
                if let Some(v) = FormatValue::unpack(st.value) {
                    c.switch_format(v, c.role() == Role::Guest);
                }
            } else {
                p.spec(Record::Step(st));
            }
        }
        // `selection_frame`と同じ理由で`Step`の後に積む。
        Self::spec_menu(c, p, word, fo.remote);
        if decided.is_some() {
            p.own_select = decided;
        }
        let m = p.menu.as_mut()?;
        if let Some(d) = m.model.difficulty() {
            m.difficulty = Some(d);
        }
        if fo.remote != m.last_remote {
            m.last_remote = fo.remote;
            if let Some(r) = rep.menu.as_mut() {
                r.remote_words.push((step_before, fo.remote));
            }
        }
        m.runner
            .after_frame(fo.apply, c.selection().pending_press(), role);
        if diverged.is_some() {
            return diverged;
        }
        match exit {
            Some(Phase::Left) => {
                p.phase = Phase::Left;
                if let Some(r) = rep.menu.as_mut() {
                    r.left_to_mode = r.left_to_mode.saturating_add(1);
                }
            }
            Some(ph) => p.phase = ph,
            None => {}
        }
        None
    }

    fn play(
        c: &mut Connected,
        p: &mut Play,
        cfg: &SimConfig,
        tx: &mut Tx,
        rep: &mut Report,
        now: u32,
        now_us: u64,
    ) {
        while now_us >= p.slot.end() {
            if p.slot_advanced {
                p.stall_run = 0;
            } else {
                rep.stalls += 1;
                p.stall_run += 1;
                rep.max_stall_run = rep.max_stall_run.max(p.stall_run);
            }
            p.slot.advance();
            p.slot_advanced = false;
            p.want_capture = true;
        }
        // 枠の始まりに1回だけ取る（stallの後は取り直さない）。
        if p.want_capture {
            if c.lockstep().captured() {
                p.want_capture = false;
            } else {
                Self::request_lat(c, p, cfg, rep);
                let w = word(cfg.seed, c.lockstep().seg(), c.lockstep().frame()) & cfg.word_mask;
                match c.capture(w, now, &mut At { tx, now }) {
                    Ok(()) | Err(CaptureError::AlreadyCaptured) => p.want_capture = false,
                    Err(CaptureError::Full | CaptureError::NoDelay) => {}
                }
            }
        }
        if p.slot_advanced {
            return;
        }
        if let Some(a) = c.advance(now, &mut At { tx, now }) {
            p.slot_advanced = true;
            Self::applied(c, p, cfg, tx, rep, a, now, now_us);
        }
    }

    /// rollbackのマッチを進める。主ループの1周ごとに呼ぶ。
    /// 枠の始まりに入力を1回取り、更新できるまで枠の中で試す。枠の終わりまで更新できなければstallと数える。
    /// 描画がないので更新の直後を「画面の差し替えの後」とみなして`rollback_post_present`を呼ぶ。stallした枠では終わりに呼ぶ。
    fn play_rollback(
        c: &mut Connected,
        p: &mut Play,
        cfg: &SimConfig,
        tx: &mut Tx,
        rep: &mut Report,
        now: u32,
        now_us: u64,
    ) {
        while now_us >= p.slot.end() {
            if p.slot_advanced {
                p.stall_run = 0;
            } else {
                rep.stalls += 1;
                p.stall_run += 1;
                rep.max_stall_run = rep.max_stall_run.max(p.stall_run);
                c.rollback_post_present(&mut p.win);
            }
            p.slot.advance();
            p.slot_advanced = false;
            p.slot_sync_wait = false;
            p.want_capture = true;
        }
        if p.want_capture {
            if c.captured() {
                p.want_capture = false;
            } else if c.rollback().is_some_and(|r| r.holding() || r.scene_ended()) {
                // マッチの最後のフレームEを予測で更新して待っている間は、次のフレームE + 1の入力を取らない。
                // 付いていく側は送られたワードの数からEを知って止まる。取るとワードが増えてEで止まれない。
                // 場面の要求が消えてマッチが続くときは後の枠で取る。
                c.resend_if_due(now, &mut At { tx, now });
            } else {
                let w = word(cfg.seed, c.seg(), c.frame()) & cfg.word_mask;
                match c.capture(w, now, &mut At { tx, now }) {
                    Ok(()) | Err(CaptureError::AlreadyCaptured) => p.want_capture = false,
                    Err(CaptureError::Full | CaptureError::NoDelay) => {}
                }
            }
        }
        if p.slot_sync_wait && !p.slot_advanced {
            c.resend_if_due(now, &mut At { tx, now });
        } else if !p.slot_advanced && !p.want_capture {
            match c.rollback_input_point(&mut p.win, now, &mut At { tx, now }) {
                Some(rollback::Step::Ran { .. }) => {
                    p.slot_advanced = true;
                    c.rollback_post_present(&mut p.win);
                }
                Some(rollback::Step::SceneEnd) => p.slot_advanced = true,
                Some(rollback::Step::Wait(rollback::Wait::Sync)) => p.slot_sync_wait = true,
                Some(rollback::Step::Wait(_)) | None => {}
            }
        }
        // 確定したフレームをdelay方式と同じ`record_row`へ順に渡す。
        // ディレイは今の値を記録する（DLLの`rb_drain`と同じ）。マッチの途中でもCtrl+数字の予定で変わることがある。
        let seg = c.seg();
        let delay = c.cur_delay();
        for (frame, p1, p2) in std::mem::take(&mut p.win.rows) {
            Self::record_row(c, p, tx, rep, seg, frame, (p1, p2), delay, now, now_us);
        }
        if c.rollback().is_some_and(|r| r.scene_ended()) {
            Self::end_seg(c, p, cfg, seg, now);
        }
    }

    /// 付いていく形のdelay方式のマッチ。進められるだけ進める。
    /// フレームNを更新するのは、相手がNで取ったワード（N + ディレイのフレームで使うもの）が届いてから。
    /// Nで使うワードはそれより先に届いている。それだけを見て進めると相手が更新せずに終えた最後の数フレームまで更新してしまう。
    /// ディレイを減らした直後は相手が取ってもワードが増えないので相手より先に進みうる。減らす切替はマッチの終わりから離すこと。
    fn follow_play(
        c: &mut Connected,
        p: &mut Play,
        cfg: &SimConfig,
        tx: &mut Tx,
        rep: &mut Report,
        now: u32,
        now_us: u64,
    ) {
        if c.mode() == Mode::Rollback {
            return Self::follow_play_rollback(c, p, cfg, tx, rep, now, now_us);
        }
        loop {
            if !c.lockstep().captured() {
                Self::request_lat(c, p, cfg, rep);
                let w = word(cfg.seed, c.lockstep().seg(), c.lockstep().frame()) & cfg.word_mask;
                if let Err(CaptureError::Full | CaptureError::NoDelay) =
                    c.capture(w, now, &mut At { tx, now })
                {
                    return;
                }
            }
            let ls = c.lockstep();
            if ls.remote_next() <= apply_frame(ls.frame(), ls.delay()) {
                c.resend_if_due(now, &mut At { tx, now });
                return;
            }
            let Some(a) = c.advance(now, &mut At { tx, now }) else {
                return;
            };
            Self::applied(c, p, cfg, tx, rep, a, now, now_us);
        }
    }

    /// 付いていく形のrollbackのマッチ。相手が入力を取り終えたフレーム（`peer_top`が`Rollback::peer_top_for(N)`以上のN）だけを更新する。
    /// マッチの終わりは相手の通知でしか分からず、確定した更新は取り消せない。そのためNで使うワードが届いただけでは更新しない。
    /// ワードが途中で抜けていない限りNのワードは本物なので予測も進め直しも起きない。
    fn follow_play_rollback(
        c: &mut Connected,
        p: &mut Play,
        cfg: &SimConfig,
        tx: &mut Tx,
        rep: &mut Report,
        now: u32,
        now_us: u64,
    ) {
        loop {
            if !c.captured() {
                let w = word(cfg.seed, c.seg(), c.frame()) & cfg.word_mask;
                if let Err(CaptureError::Full | CaptureError::NoDelay) =
                    c.capture(w, now, &mut At { tx, now })
                {
                    return;
                }
            }
            let need = c.rollback().map_or(u32::MAX, |r| r.peer_top_for(c.frame()));
            if p.peer_top < need {
                c.resend_if_due(now, &mut At { tx, now });
                return;
            }
            let step = c.rollback_input_point(&mut p.win, now, &mut At { tx, now });
            if matches!(step, Some(rollback::Step::Ran { .. })) {
                c.rollback_post_present(&mut p.win);
            }
            // 待ちが返ったときも、中の進め直しで確定したフレームがありうる。そのため`step`によらず渡す。ディレイは今の値を記録する。
            let seg = c.seg();
            let delay = c.cur_delay();
            for (frame, p1, p2) in std::mem::take(&mut p.win.rows) {
                Self::record_row(c, p, tx, rep, seg, frame, (p1, p2), delay, now, now_us);
            }
            match step {
                Some(rollback::Step::Ran { .. }) => {}
                Some(rollback::Step::Wait(rollback::Wait::Sync)) => {}
                Some(rollback::Step::Wait(_) | rollback::Step::SceneEnd) | None => return,
            }
        }
    }

    fn request_lat(c: &mut Connected, p: &mut Play, cfg: &SimConfig, rep: &mut Report) {
        if c.role() != Role::Host {
            return;
        }
        for (i, l) in cfg.lat_script.iter().enumerate() {
            if p.lat_done.get(i) == Some(&false)
                && l.seg == c.lockstep().seg()
                && l.frame == c.lockstep().frame()
            {
                if let Some(d) = p.lat_done.get_mut(i) {
                    *d = true;
                }
                rep.lat_results.push(LatResult {
                    seg: l.seg,
                    frame: l.frame,
                    delay: l.delay,
                    result: c.request_delay(l.delay),
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)] // 借用を分けるため、セッション・進み具合・送信側・記録を別々に渡す
    fn applied(
        c: &mut Connected,
        p: &mut Play,
        cfg: &SimConfig,
        tx: &mut Tx,
        rep: &mut Report,
        a: Applied,
        now: u32,
        now_us: u64,
    ) {
        let seg = c.lockstep().seg();
        let (p1, p2) = by_seat(c.seat(), a.local, a.remote);
        let delay = c.lockstep().delay();
        Self::record_row(c, p, tx, rep, seg, a.frame, (p1, p2), delay, now, now_us);
        if !cfg.follow && c.lockstep().frame() >= cfg.frames_per_seg {
            Self::end_seg(c, p, cfg, seg, now);
        }
    }

    /// 使った1フレーム（rollbackでは確定した1フレーム）を記録し、観戦者へ送り、CHECKを出す。
    #[allow(clippy::too_many_arguments)] // `applied`と同じ理由（借用を分ける）
    fn record_row(
        c: &mut Connected,
        p: &mut Play,
        tx: &mut Tx,
        rep: &mut Report,
        seg: u16,
        frame: u32,
        (p1, p2): (u16, u16),
        delay: u8,
        now: u32,
        now_us: u64,
    ) {
        p.spec(Record::Frame { frame, p1, p2 });
        p.digest = input_digest_push(p.digest, p1, p2);
        rep.recs.push(Rec {
            seg,
            frame,
            p1,
            p2,
            delay,
        });
        if let Some(t) = p.arrivals.remove(&(seg, frame)) {
            rep.arrival_to_apply_us.push(now_us.saturating_sub(t));
        }
        if is_check_frame(frame) {
            let chk = check_from_input_digest(seg, frame, p.digest);
            if let Some(CheckResult::Mismatch { local, remote }) =
                c.submit_check(chk, &mut At { tx, now })
            {
                rep.end = End::Desync { local, remote };
            }
        }
    }

    fn end_seg(c: &mut Connected, p: &mut Play, cfg: &SimConfig, seg: u16, now: u32) {
        p.seg_idx += 1;
        // 最後のマッチの後も`begin_seg`する。相手が前のマッチの最後の入力を待っていれば送り返せる。
        c.begin_seg(seg.wrapping_add(1));
        p.spec_seg(seg.wrapping_add(1), c);
        p.arrivals.clear();
        if p.seg_idx >= cfg.segs {
            p.phase = Phase::Done;
            c.close(ByeReason::Finished);
            p.spec(Record::End(ByeReason::Finished));
        } else {
            p.phase = Phase::Loading(now.wrapping_add(cfg.load_ms));
        }
    }

    /// 結果をまとめる。ズレ・選択の食い違い・打ち切りのときはBYEを1通送る。
    /// 打ち切り（`End::Deadline`）の理由は終了（`Finished`）にする。何も送らないとDLLは60秒待って「切断」とみなし、回線が切れたのと区別できない。
    /// 取消（`Cancelled`）は選択の食い違いと台本の中止に使う。打ち切り専用の理由を足すとプロトコルのバージョンに触るので足さない。
    fn finish(mut self, end: End) -> Report {
        let end = match self.rep.end {
            End::Desync { local, remote } => End::Desync { local, remote },
            _ => end,
        };
        let now = self.now_ms();
        if let (Some(r), Some(m)) = (
            self.rep.menu.as_mut(),
            self.play.as_ref().and_then(|p| p.menu.as_ref()),
        ) {
            r.done = m.runner.done_items();
            r.retries = m.runner.retries;
            r.model = Some(m.model);
        }
        if let Some(c) = self.link.connected_mut() {
            match end {
                End::Desync { .. } => c.close(ByeReason::Desync),
                End::MenuDiverged { .. } => c.close(ByeReason::Cancelled),
                End::Deadline => {
                    self.rep.deadline_bye = c.liveness().state() == liveness::State::Alive;
                    c.close(ByeReason::Finished);
                }
                _ => {}
            }
            c.flush_bye(
                now,
                &mut At {
                    tx: &mut self.tx,
                    now,
                },
            );
            self.tx.flush(now.wrapping_add(u32::MAX / 2));
            self.rep.selection = Some(c.selection().counters());
            self.rep.lockstep = Some(c.lockstep().stats());
            self.rep.rollback = c.rollback().map(|r| r.stats());
            self.rep.liveness = Some(c.liveness().counters());
            self.rep.rtt_ms = c.liveness().rtt_ms();
            self.rep.check_dropped = c.check_log().dropped();
            self.rep.counts.conn = c.counts();
            self.rep.check_matches = c.counts().check_matches;
        }
        // 観戦者へ残りの記録と終わりの記録を送り、受け取り終えるのを待つ（上限`DRAIN_MS`）。待つのは対戦のBYEを送った後。
        if let Some(mut s) = self.spectate.take() {
            if let Some(p) = self.play.as_mut() {
                for r in p.sp_q.drain(..) {
                    s.push(r);
                }
                if p.sp_on
                    && !s.ended()
                    && let Some(reason) = spectate_host::end_reason(&end)
                {
                    s.push(Record::End(reason));
                }
            }
            let _ = s.drain(self.t0);
            self.rep.spectate = Some(s.report());
        }
        self.rep.end = end;
        self.rep.counts.recv = self.link.recv_counts();
        self.rep.counts.sends = self.tx.sends;
        self.rep.counts.send_errors = self.tx.send_errors;
        self.rep.counts.send_refused = self.tx.send_refused;
        self.rep.stun = self.stun.map(|(_, q)| q.state());
        self.rep.path = self.link.path();
        self.rep.faults = self.tx.faults.counts();
        self.rep.handshake = self.link.handshake_counters();
        self.rep.restarts = self.link.restarts();
        self.rep.elapsed_ms = now;
        self.rep
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_follow_fps_on_the_same_grid_as_the_dll() {
        let g60 = frame_grid(60).unwrap();
        let mut s = Slots::new(g60, 1_000);
        assert_eq!((s.start(), s.end()), (1_000, 1_000 + 16_666));
        s.advance();
        s.advance();
        assert_eq!(s.end(), 1_000 + 50_000);
        let g240 = frame_grid(240).unwrap();
        let mut s = Slots::new(g240, 0);
        assert_eq!(s.end(), 4_166);
        for _ in 0..14_399 {
            s.advance();
        }
        assert_eq!(s.end(), 60_000_000);
        assert!(frame_grid(DEFAULT_FPS).is_ok() && frame_grid(MAX_FPS).is_ok());
        for bad in [0, MAX_FPS + 1] {
            assert!(
                matches!(frame_grid(bad), Err(SimError::Refused(_))),
                "{bad}"
            );
        }
    }

    fn tx(fault: FaultConfig) -> Tx {
        Tx {
            sock: UdpSocket::bind("127.0.0.1:0").unwrap(),
            faults: Faults::new(fault),
            delayed: Vec::new(),
            sends: 0,
            send_errors: 0,
            send_refused: 0,
            scope: Scope::Loopback,
            relabel: None,
        }
    }

    fn sim_of(s: &str) -> SimConfig {
        let a: Vec<String> = s.split_whitespace().map(str::to_string).collect();
        match crate::cli::parse(&a, 1) {
            Ok(crate::cli::Parsed::Run(c)) => c.sim,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_scope_reaches_every_gate() {
        let lan =
            sim_of("--scope lan --bind 127.0.0.1:1 --peer 192.168.1.6:7002 --peer 172.16.0.1:7002");
        assert!(candidates(&lan, Scope::Loopback).is_err());
        assert_eq!(candidates(&lan, Scope::Lan).map(|c| c.len()).ok(), Some(2));
        let wan = sim_of("--scope internet --bind 127.0.0.1:1 --peer 203.0.113.9:7002");
        let e = match candidates(&wan, Scope::Lan) {
            Err(SimError::Refused(e)) => e,
            other => panic!("{other:?}"),
        };
        assert!(e.contains("scope = lan"), "{e}");
        assert!(candidates(&wan, Scope::Internet).is_ok());
        let stun = sim_of(
            "--scope internet --bind 127.0.0.1:1 --peer 127.0.0.1:7002 --stun 198.51.100.1:3478",
        );
        for (cfg, scope) in [
            (&lan, Scope::Loopback),
            (&wan, Scope::Lan),
            (&stun, Scope::Lan),
        ] {
            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            let opts = RunOpts {
                scope,
                ..RunOpts::default()
            };
            match run_opts(cfg, sock, opts) {
                Err(SimError::Refused(e)) => {
                    assert!(e.contains(&format!("scope = {}", scope.name())), "{e}")
                }
                other => panic!("{scope:?}: 断らなかった: {:?}", other.map(|r| r.end)),
            }
        }
        let dests: [SocketAddr; 5] = [
            "127.0.0.1:9".parse().unwrap(),
            "10.0.0.9:9".parse().unwrap(),
            "203.0.113.9:9".parse().unwrap(),
            "239.1.2.3:9".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        ];
        for (scope, want) in [
            (Scope::Loopback, [true, false, false, false, false]),
            (Scope::Lan, [true, true, false, false, false]),
            (Scope::Internet, [true, true, true, false, false]),
        ] {
            let mut t = tx(FaultConfig::default());
            t.scope = scope;
            assert_eq!(dests.map(|a| t.may_send(a)), want, "{scope:?}");
            t.raw(dests[3], b"x");
            assert_eq!((t.sends, t.send_refused), (0, 1), "{scope:?}");
        }
    }

    fn queued(t: &Tx) -> Vec<(u32, u8)> {
        t.delayed
            .iter()
            .map(|(at, (_, b))| (*at, b.first().copied().unwrap_or(0)))
            .collect()
    }

    #[test]
    fn one_way_delay_holds_every_copy_for_the_same_time() {
        let to: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let mut t = tx(FaultConfig {
            one_way_ms: 50,
            ..FaultConfig::default()
        });
        for (i, now) in [(1u8, 1_000u32), (2, 1_004), (3, 1_008)] {
            t.send(now, to, &[i]);
        }
        assert_eq!(queued(&t), vec![(1_050, 1), (1_054, 2), (1_058, 3)]);
        t.flush(1_049);
        assert_eq!(t.sends, 0, "50 ms に届く前に送った");
        t.flush(1_050);
        assert_eq!((t.sends, queued(&t)), (1, vec![(1_054, 2), (1_058, 3)]));
        t.flush(1_058);
        assert_eq!((t.sends, queued(&t)), (3, vec![]));

        let mut t = tx(FaultConfig {
            one_way_ms: 30,
            delay_pct: 100,
            delay_max_ms: 1,
            ..FaultConfig::default()
        });
        t.send(0, to, &[7]);
        assert_eq!((t.sends, queued(&t)), (0, vec![(31, 7)]));
        let mut t = tx(FaultConfig {
            one_way_ms: 30,
            dup_pct: 100,
            delay_max_ms: 1,
            ..FaultConfig::default()
        });
        t.send(0, to, &[8]);
        assert_eq!((t.sends, queued(&t)), (0, vec![(30, 8), (31, 8)]));

        let mut t = tx(FaultConfig::default());
        t.send(0, to, &[9]);
        assert_eq!((t.sends, queued(&t)), (1, vec![]));
        let mut t = tx(FaultConfig {
            dup_pct: 100,
            delay_max_ms: 1,
            ..FaultConfig::default()
        });
        t.send(0, to, &[10]);
        assert_eq!((t.sends, queued(&t)), (1, vec![(1, 10)]));
    }

    #[test]
    fn jitter_is_drawn_per_copy_on_top_of_the_constant_lag_and_reorders() {
        let to: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let mut t = tx(FaultConfig {
            seed: 3,
            one_way_ms: 30,
            jitter_ms: 40,
            ..FaultConfig::default()
        });
        for i in 0..200u32 {
            t.send(1_000, to, &[(i % 250) as u8]);
        }
        let at: Vec<u32> = t.delayed.iter().map(|(at, _)| *at).collect();
        assert!(at.iter().all(|&a| (1_030..=1_070).contains(&a)), "{at:?}");
        assert!(
            at.iter().collect::<std::collections::HashSet<_>>().len() > 20,
            "コピーごとに引いていない"
        );
        assert!(at.windows(2).any(|w| w[1] < w[0]), "順が入れ替わらない");
        t.flush(1_070);
        assert_eq!((t.sends, queued(&t).len()), (200, 0));
    }

    /// 仮の時刻で進める（ホスト, ゲスト）の設定。送信を1 ms遅らせるのでパケットは`Tx::delayed`に残る。`pass`がそれを相手へ直接渡す。
    fn pair_configs() -> [(SimConfig, UdpSocket); 2] {
        let h = UdpSocket::bind("127.0.0.1:0").unwrap();
        let g = UdpSocket::bind("127.0.0.1:0").unwrap();
        let cfg = |me: &UdpSocket, peer: &UdpSocket, nonce: u64| {
            let mut c = sim_of(&format!(
                "--bind {} --peer {} --nonce {nonce}",
                me.local_addr().unwrap(),
                peer.local_addr().unwrap()
            ));
            c.fault.one_way_ms = 1;
            c
        };
        let (ch, cg) = (cfg(&h, &g, 9), cfg(&g, &h, 1));
        [(ch, h), (cg, g)]
    }

    fn pass(from: &mut Sim, to: &mut Sim, now: u32) {
        let src = from.tx.sock.local_addr().unwrap();
        for (_, (_, bytes)) in std::mem::take(&mut from.tx.delayed) {
            let mut out = At {
                tx: &mut to.tx,
                now,
            };
            to.link.on_datagram(src, &bytes, now, &mut out);
        }
    }

    /// 接続して選択に入るまで回す。戻り値はその時刻。
    fn connect<'c>(h: &mut Sim<'c>, g: &mut Sim<'c>) -> u32 {
        for i in 1..200u32 {
            let now = i * 10;
            for s in [&mut *h, &mut *g] {
                let mut out = At { tx: &mut s.tx, now };
                s.link.poll(now, &mut out);
                s.maybe_start();
            }
            pass(h, g, now);
            pass(g, h, now);
            if let (Some(p), true) = (h.play.as_mut(), g.play.is_some()) {
                assert_eq!(
                    (h.rep.role, g.rep.role),
                    (Some(Role::Host), Some(Role::Guest))
                );
                p.sp_on = true;
                p.sp_q.clear();
                return now;
            }
        }
        panic!("接続しない");
    }

    /// ホストの選択を1フレーム進め、そのフレームに観戦者向けに積んだ記録を返す。ゲストが出すのはワード0と`ask`の要求だけ。
    fn host_frame<'c>(
        h: &mut Sim<'c>,
        g: &mut Sim<'c>,
        now: u32,
        ask: Option<Press>,
    ) -> Vec<Record> {
        for s in [&mut *h, &mut *g] {
            let mut out = At { tx: &mut s.tx, now };
            s.link.poll(now, &mut out);
        }
        let cfg = h.cfg;
        let c = h.link.connected_mut().unwrap();
        let p = h.play.as_mut().unwrap();
        if p.menu.is_some() {
            let end = Sim::menu_frame(c, p, cfg, &mut h.tx, &mut h.rep, now);
            assert_eq!(end, None);
        } else {
            Sim::selection_frame(c, p, cfg, &mut h.tx, &mut h.rep, now);
        }
        let recs = std::mem::take(&mut p.sp_q);
        pass(h, g, now);
        let c = g.link.connected_mut().unwrap();
        let mut out = At { tx: &mut g.tx, now };
        c.selection_frame(0, ask, true, &mut out, |_| SelExit::Stay);
        pass(g, h, now);
        recs
    }

    /// 最初に押下が入ったフレームの記録が`[Step, Menu]`であること。
    fn assert_step_then_menu(menu: Option<&MenuPlan>) {
        let [(ch, sh), (cg, sg)] = pair_configs();
        let opts = RunOpts {
            menu,
            ..RunOpts::default()
        };
        let mut h = prepare(&ch, sh, opts).unwrap();
        let mut g = prepare(&cg, sg, RunOpts::default()).unwrap();
        let t0 = connect(&mut h, &mut g);
        let recs = (1..60)
            .map(|i| host_frame(&mut h, &mut g, t0 + i * 17, None))
            .find(|r| r.iter().any(|r| matches!(r, Record::Step(_))))
            .expect("押下が入らない");
        let st = h.rep.presses[0];
        assert!(
            matches!(recs.as_slice(), [Record::Step(s), Record::Menu { .. }] if *s == st),
            "{recs:?}"
        );
    }

    #[test]
    fn spectators_get_a_press_before_the_words_of_its_frame_without_a_plan() {
        assert_step_then_menu(None);
    }

    #[test]
    fn spectators_get_a_press_before_the_words_of_its_frame_with_a_plan() {
        let plan = crate::menu_plan::parse("screen=7 press=decide value=1\n").unwrap();
        assert_step_then_menu(Some(&plan));
    }

    #[test]
    fn a_format_press_is_not_stacked_for_spectators() {
        // ホストはキャラの画面で止まる（台本の2行目は画面16を待つ）。そこでゲストが同期方式の切替を求める。
        let plan = crate::menu_plan::parse(
            "screen=7 press=decide value=1\nscreen=16 press=decide value=1\n",
        )
        .unwrap();
        let [(ch, sh), (cg, sg)] = pair_configs();
        let opts = RunOpts {
            menu: Some(&plan),
            ..RunOpts::default()
        };
        let mut h = prepare(&ch, sh, opts).unwrap();
        let mut g = prepare(&cg, sg, RunOpts::default()).unwrap();
        let t0 = connect(&mut h, &mut g);
        for i in 1..200 {
            let screen = h
                .play
                .as_ref()
                .unwrap()
                .menu
                .as_ref()
                .unwrap()
                .model
                .screen();
            let ask = (screen == SCREEN_CHARA).then(|| Press {
                kind: StepKind::Format,
                value: FormatValue::request(Mode::Rollback),
                screen,
            });
            let recs = host_frame(&mut h, &mut g, t0 + i * 17, ask);
            if h.rep
                .presses
                .last()
                .is_some_and(|s| s.kind == StepKind::Format)
            {
                assert!(matches!(recs.as_slice(), [Record::Menu { .. }]), "{recs:?}");
                return;
            }
        }
        panic!("形式の切替の押下が入らない");
    }

    #[test]
    fn words_are_nonzero_and_depend_on_every_input() {
        let mut seen = std::collections::HashSet::new();
        for seg in 0..3u16 {
            for f in 0..2_000u32 {
                let w = word(7, seg, f);
                assert_ne!(w, 0);
                seen.insert(w);
            }
        }
        assert!(seen.len() > 5_000, "{}", seen.len());
        assert_ne!(word(7, 0, 5), word(8, 0, 5), "seed が効いていない");
        assert_ne!(word(7, 0, 5), word(7, 1, 5), "seg が効いていない");
        assert_ne!(word(7, 0, 5), word(7, 0, 6), "フレームが効いていない");
        // seedとフレームをそのままXORするとseed 5のフレーム1とseed 6のフレーム2が同じになる。
        assert_ne!(word(5, 0, 1), word(6, 0, 2));
        for shift in 0..8u32 {
            let same = (0..300u32)
                .filter(|&f| word(5, 0, f) == word(6, 0, f + shift))
                .count();
            assert!(same <= 2, "ずらし {shift} で {same} 語が重なる");
        }
    }
}
