//! rollbackの進め方を決めるステートマシン。
//! 相手の入力が届く前は予測で進め、届いたら巻き戻して本物の入力で進め直す。
//! 入力ワードの交換のしかたは`lockstep.rs`と同じ。
//!
//! 記号:
//! - N = 次に更新するフレーム
//! - F = 確定の前線。Fより前は両者とも本物の入力で更新が済んでいる
//! - S_F = フレームFの始まりの状態のコピー。持つのは1つだけ。巻き戻すときはここへ戻す
//! - R = 予測で先へ進める上限（フレーム数）
//! - D = 自分の入力のディレイ。`apply_frame`（その入力を使うフレーム）= 取得のフレーム + D
//!
//! 1フレームの流れ:
//! 1. `capture`: フレームNの自分の入力を取る。呼び手が`build_input`の中身を相手へ送る
//! 2. `input_point`: フレームNを更新する。相手の入力は、届いていれば本物、届いていなければ最後の確定した入力の繰り返し（予測）
//! 3. `post_present`: 画面の差し替えの後に次のどちらかをする。ここですれば入力から表示までの時間が延びない
//!    - N = F: 状態をコピーしてS_Fにする
//!    - N > F でフレームFの相手の入力が届いている: S_Fへ巻き戻す → 届いた分だけ本物の入力で更新してFを進める → コピーする → 元のNまで更新する（届いていない入力は予測）
//!
//! 2で更新せずに待つとき（`Wait`）:
//! - `N − F ≥ R`: フレームNの相手の入力が届いていても待つ。進め直すフレームの数に上限を付けるため
//! - 予測の更新が場面の切替の要求を立てた: その先は次の場面なのでFがそのフレームを越えるまで待つ
//! - 自分が相手より先に進みすぎた（時刻合わせ）: 描画だけのフレームを1つ入れる。その後`SYNC_GAP`回の更新では待たない
//!
//! 上の2つで待つ間に相手の入力が届いたら3を待たずに2の中で進め直す。
//!
//! 呼ぶ順の前提:
//! - 待ちが返ったら`capture`はし直さずに`input_point`をもう一度呼ぶ。時刻合わせの待ちだけは次のフレームになってから呼ぶ
//! - 場面が終わったら（`Step::SceneEnd`・`scene_ended`）`begin_seg`で次のマッチに入る
//! - マッチの始まりのDはホストが決め、そのマッチの全部のINPUTに載せる
//! - 2マッチ目からのゲストは、ホストのINPUTを1通受けるまでDが未定。その間`capture`は`CaptureError::NoDelay`を返す
//!
//! 外へ渡すのは確定した入力(frame, p1, p2)と、確定した更新の直前に30フレームごとに取るCHECKだけ。
//! ソケット・時計・ゲームのメモリは持たない。ゲームの操作は[`Window`]に任せる。
//! ゲームのスレッドで呼ぶので確保もパニックしうる添字も使わない。
use crate::check::is_check_frame;
use crate::delay_pick::{AUTO, AutoHold, Recommend};
use crate::frame::{MAX_DELAY, is_prefill};
use crate::lockstep::{CaptureError, DelayPress, RecvOutcome, Role, WISH_FRAMES, Wish, by_seat};
use crate::wire::{Check, Input, LatChange, MAX_WORDS, Seat};
use crate::word_ring::{RING, Ring, in_window};

pub use crate::wire::Mode;

/// ホストがマッチの途中でDを変えるまでのフレーム数。次の取得から数える。キーを押してから変わるまでの時間（約200 ms）になる。
/// 変わる前にゲストへ予定が届くように片道4フレームとRの既定8の和にした（式で決めた値。実測ではない）。
/// 間に合わなくてもゲストの側で変わるのが遅れるだけ。2台の状態は食い違わない。
pub const SWITCH_LEAD: u32 = 12;

/// `Stats::d_switch_log`に残す数。
pub const D_SWITCH_LOG: usize = 16;

/// マッチの途中でDを変える予定の記録。ホストは予定を出したとき、ゲストは受けたときに残す。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DSwitch {
    pub seg: u16,
    /// 自分がDを`to`に変える取得のフレーム。
    pub frame: u32,
    /// ホストが送ったフレーム。ゲストが遅れて受けたときは`frame`より小さい。
    pub wire_frame: u32,
    pub from: u8,
    pub to: u8,
    /// 相手がキーを押して決まった予定かどうか。
    pub by_peer: bool,
}

/// R（予測で先へ進める上限）の下限と上限。
pub const MIN_AHEAD: u8 = 1;
pub const MAX_AHEAD: u8 = 16;
/// Rの既定。進め直しが1フレームあたり平均約2.5 ms・最大約4.6 msに収まる数（外挿）。
pub const DEFAULT_AHEAD: u8 = 8;
/// Dの既定。相手に届くまでの片道のうち1フレーム分を隠す。
pub const DEFAULT_DELAY: u8 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    mode: Mode,
    /// 接続の取り決め（AGREE）で決まったD。最初のマッチ（seg 0）で使う。2マッチ目からは`Rollback::seg_delay`。
    delay: u8,
    max_ahead: u8,
    seat: Seat,
    /// ホストかゲストか。接続の手順で決まる。rollbackでマッチのDを決めて送るのはホストだけ。
    role: Role,
    /// 時刻合わせを使うかどうか。相手には送らない自分だけの設定。
    time_sync: bool,
}

impl Config {
    /// rollbackの設定。`delay`は0〜9、`max_ahead`は1〜16に収める。役はホストになるので本物の役を`with_role`で設定する。
    pub fn rollback(seat: Seat, delay: u8, max_ahead: u8) -> Self {
        Config {
            mode: Mode::Rollback,
            delay: delay.min(MAX_DELAY),
            max_ahead: max_ahead.clamp(MIN_AHEAD, MAX_AHEAD),
            seat,
            role: Role::Host,
            time_sync: true,
        }
    }

    /// 役を設定する。delay方式では使わない。
    pub fn with_role(mut self, role: Role) -> Self {
        self.role = role;
        self
    }

    /// 時刻合わせを使うかどうかを設定する。delay方式ではいつも使わない。
    pub fn with_time_sync(mut self, on: bool) -> Self {
        self.time_sync = on;
        self
    }

    pub fn delay_mode(seat: Seat, delay: u8) -> Self {
        Config {
            mode: Mode::Delay,
            delay: delay.min(MAX_DELAY),
            max_ahead: 0,
            seat,
            role: Role::Host,
            time_sync: false,
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// 接続の取り決め（AGREE）で決まったD。最初のマッチ（seg 0）で使う。
    pub fn delay(&self) -> u8 {
        self.delay
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn max_ahead(&self) -> u8 {
        self.max_ahead
    }

    pub fn seat(&self) -> Seat {
        self.seat
    }

    pub fn time_sync(&self) -> bool {
        self.time_sync && self.mode == Mode::Rollback
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickKind {
    /// 入力の地点での更新。画面に出る。
    Live,
    /// 進め直しの更新。両者とも本物の入力。
    Confirmed,
    /// 進め直しの更新のうち、まだ確定しないフレーム。相手の入力は予測。前のフレームより先に届いていれば本物。
    Predicted,
}

/// ゲームに渡す1回の更新。`p1`・`p2`は1P・2Pの入力ワード。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tick {
    pub frame: u32,
    pub p1: u16,
    pub p2: u16,
    pub kind: TickKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TickReport {
    /// 次の場面の要求が立ったかどうか（ラウンドの終わりなど、更新の列が変わるとき）。これより先はこのマッチの入力で進めない。
    pub boundary: bool,
}

/// CHECK（2台の状態が同じかを比べるメッセージ）に載せるゲームの値。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CheckValues {
    pub rng_state: u16,
    pub rng_count: u32,
    pub life_1p: u8,
    pub life_2p: u8,
}

/// ゲームの操作。DLLと検査の偽のゲームが実装する。
pub trait Window {
    /// 今の状態を「フレーム`frame`の始まりの状態」としてコピーする。持つのは1つだけ。前のコピーは捨てる。
    fn save(&mut self, frame: u32);
    /// コピーした状態へ巻き戻す。更新の列のつなぎと場面の要求のフィールドも戻す。
    fn restore(&mut self, frame: u32);
    /// 1フレーム更新する。
    fn tick(&mut self, t: Tick) -> TickReport;
    /// CHECKの値を読む。確定した更新の直前にだけ呼ばれる。
    fn check_values(&mut self) -> CheckValues;
    /// 進め直しの始まり。鳴らした音（SE・BGM）と文字の数を記録する。
    fn resim_begin(&mut self) {}
    /// 進め直しの終わり。記録した値に戻し、進め直しの間の出力を捨てる。
    fn resim_end(&mut self) {}
    /// 確定した入力。フレームの順に1回ずつ呼ばれる。
    fn confirmed(&mut self, _frame: u32, _p1: u16, _p2: u16) {}
    /// 確定した更新の直前に取ったCHECK。フレーム0から30フレームごと。
    fn check(&mut self, _c: &Check) {}
}

/// `input_point`の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// フレームNを更新した。
    /// `real`: 相手の入力が本物だったかどうか（falseなら予測）
    /// `confirmed`: 更新した後の状態が確定しているかどうか。本物の入力でも前のフレームが予測のままならfalse
    Ran {
        frame: u32,
        real: bool,
        confirmed: bool,
    },
    /// 更新しなかった。呼び手は描画だけのフレームにして同じフレームをやり直す。入力は取り直さない。
    Wait(Wait),
    /// 場面の終わりが確定した。
    SceneEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// `capture`より先に呼ばれた（呼び手の誤り）。
    NotCaptured,
    /// 予測の上限まで進んでいる（`N − F ≥ R`）。delay方式では相手の入力がまだ届いていない。
    Ahead,
    /// 予測の更新が場面の要求を立てた。確定するまで待つ。
    Boundary,
    /// 内部の食い違い。`stats().faults`に数え、このマッチではもう進まない。
    Fault,
    /// 時刻合わせ。自分が先にいるので描画だけのフレームを1つ入れる。
    /// 相手の入力を待っているのではない。同じフレームの中で繰り返し呼ばずに次のフレームで`input_point`を呼ぶ。
    Sync,
}

/// `post_present`の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    Nothing,
    Saved,
    /// 進め直した。`from`は進め直す前のF。`confirmed`は確定した入力で更新した回数、`predicted`はその先を更新した回数。
    Resim {
        from: u32,
        confirmed: u32,
        predicted: u32,
    },
}

/// ログと検査のための数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    /// 入力の地点での更新の数。順に、確定した更新 / 相手の入力は本物だが前のフレームが未確定の更新 / 予測の更新。
    pub live_confirmed: u32,
    pub live_unconfirmed_real: u32,
    pub live_predicted: u32,
    /// 進め直しの回数。`stall_rewinds`はそのうち入力の地点で待つ間にした分。
    pub resims: u32,
    pub stall_rewinds: u32,
    pub resim_confirmed_ticks: u32,
    pub resim_predicted_ticks: u32,
    /// 状態をコピーした回数と巻き戻した回数。
    pub saves: u32,
    pub restores: u32,
    /// `input_point`が待ちを返した回数。1フレームに何度も呼ばれうるのでフレーム数ではない。
    /// `waits_ahead`: 予測の上限（`N − F ≥ R`） / `waits_boundary`: 場面の要求の確定待ち
    pub waits_ahead: u32,
    pub waits_boundary: u32,
    /// 時刻合わせで入れた描画だけのフレームの数（`Wait::Sync`）。
    pub waits_sync: u32,
    /// そのうちマッチの始まりの`SYNC_HEAD_FRAMES`フレームより後の数。2台の時計の速さの違いで起きる待ち。
    pub waits_sync_late: u32,
    /// 予測の更新が場面の要求を立てて待ちに入った回数。待ちは次の進め直しで必ず解ける。解けた後は次の3つのどれか:
    /// - `holds_ended`: 確定した入力でも要求が立った。場面の終わり
    /// - `holds_released`: 要求が消えた。そのまま続ける
    /// - `holds_rearmed`: 予測でまた要求が立った。もう一度待つ（`holds_set`にも1足す）
    ///
    /// 場面が全部終わった後は`holds_set == holds_ended + holds_released + holds_rearmed`になる。
    pub holds_set: u32,
    pub holds_ended: u32,
    pub holds_released: u32,
    pub holds_rearmed: u32,
    /// 進め直しで場面の要求が立ったときに捨てた更新の数。要求より先へ進めてあった分。
    pub discarded_ticks: u32,
    /// 進め直しでNが戻って同じフレームの取得をもう一度求められた数。新しい入力は捨てる。使うのはもう送ってある入力。
    pub recaptured: u32,
    /// N − F の最大。R以下になる。
    pub max_ahead_seen: u32,
    /// 場面の終わりが確定した数。
    pub scenes_ended: u32,
    /// 同じ`apply_frame`に前と違う入力が届いた数。最初の入力を使い続ける。
    pub conflicts: u32,
    /// 内部の食い違いの数。0でなければこのプログラムの不具合。
    pub faults: u32,
    /// マッチごとの始まりのDの記録。(マッチの番号, D)のリングバッファで、残るのは新しい`SEG_D_LOG`個。`seg_d_count`は総数。
    pub seg_d_log: [(u16, u8); SEG_D_LOG],
    pub seg_d_count: u32,
    /// ゲストが2マッチ目からの始まりでDを知るまで待った数。
    pub delay_waits: u32,
    /// 時刻合わせの見積もり（`sync_lead`と同じ単位。正 = 自分が先）の数・合計・最大・最小。
    /// `sync_samples`が0の間は最大と最小に意味がない。
    pub sync_samples: u32,
    pub sync_lead_sum: i64,
    pub sync_lead_max: i32,
    pub sync_lead_min: i32,
    /// Dを変える予定の記録（新しい`D_SWITCH_LOG`個のリングバッファ）と総数。
    /// 今と同じDにする予定は数えない。使われる前に次の予定で置き換わった予定は総数から引いて`d_cancelled`に数える。
    pub d_switch_log: [DSwitch; D_SWITCH_LOG],
    pub d_switches: u32,
    /// Dを上げたときに空いたフレームを埋めた数。
    pub d_filled: u32,
    /// Dを下げた後に捨てた取得の数。
    pub d_dropped: u32,
    /// ゲスト: 予定が遅れて届いたので、予定のフレームより後で変えた数。
    pub d_late: u32,
    /// 1フレームも使われずに次の予定で置き換わった予定の数。
    pub d_cancelled: u32,
    /// ホスト: ゲストがDを知るまで変更を保留した数（`guest_knows`）。
    pub d_held: u32,
    /// `wish_sent`・`wish_expired`: ゲストが要求した数と、`WISH_FRAMES`で諦めた数
    /// `wish_taken`・`wish_dup`: ホストが要求を受け取った数と、前に受け取った要求がまた届いた数
    pub wish_sent: u32,
    pub wish_expired: u32,
    pub wish_taken: u32,
    pub wish_dup: u32,
    /// `d_head_sets`: ホストがマッチの最初の取得の前に始まりのDを置き換えた数。マッチの外で押した値はここで使われる
    /// `d_auto`: autoでDを決めようとした数
    pub d_head_sets: u32,
    pub d_auto: u32,
    /// マッチの始まりの見直しで推奨値が今のDと違うのに変えなかった数（`AutoHold::pick_head`の`held`）。
    pub d_auto_held: u32,
}

pub const SEG_D_LOG: usize = 16;

fn bump(x: &mut u32) {
    *x = x.saturating_add(1);
}

fn note_seg_delay(stats: &mut Stats, seg: u16, d: u8) {
    let i = (stats.seg_d_count as usize) % SEG_D_LOG;
    if let Some(slot) = stats.seg_d_log.get_mut(i) {
        *slot = (seg, d);
    }
    bump(&mut stats.seg_d_count);
}

// ---- 時刻合わせ ----
// 2台の進みがずれると、先にいる側では相手の入力がいつも間に合わずに毎フレーム予測することになる。
// そこで先の側が「何フレーム先にいるか」を見積もり、描画だけのフレームを少しずつ入れてそろえる（GGPOのframe advantageと同じ考え）。
// 見積もりは相手のINPUTだけで足りる。式は`sync_sample`。
//
// 下の説明の記号: L = 自分が先にいるフレーム数、φ = 自分が先にいる時間、T = 1フレームの長さ、w_AB = 自分から相手への片道の時間。

/// 見積もりの単位。2L（先にいるフレーム数の2倍）を1/256フレーム単位の整数で持つ。
/// 粗くすると移動平均の割り算が0になって平均が閾値の手前で止まる。
pub const SYNC_UNIT: i32 = 256;
/// 2Lのサンプルに足す補正。サンプルは切り捨てた整数の差2つの和なので平均すると本当の2Lより1小さい（位相が一様なとき）。
/// 補正しないと先の側が予測しているのに待たないずれの範囲ができる。
const SYNC_BIAS: i64 = 1;
/// 移動平均の重み。新しいサンプルを1/16ずつ混ぜる。
/// 小さくするとネットワークの揺れでサンプルが1回跳ねただけで閾値を越えて余計に待つ。
const SYNC_ALPHA: i32 = 16;
/// サンプルがこの数になるまでは待たない。平均は0から始まって少しずつ動くので実際にはこの条件は効かない。初期値や重みを変えたときの保険。
const SYNC_MIN_SAMPLES: u8 = 3;
/// Dが1以上のときに待ち始める2L（1.25）。補正した後のサンプルは先の側が予測するずれでは2、その手前では0か1になる。
/// 1.5にすると境目で平均が届かず先の側が予測したまま待たないことがある。1.0以下だと予測しないずれでも待つ。
const SYNC_THRESHOLD: i32 = 5 * SYNC_UNIT / 4;
/// Dが0のときに待ち始める2L（2.5）。D = 0 で待って得をするのは φ ≥ T + w_AB のときだけ。
/// Dが1以上のときと同じ閾値にすると後ろの側の予測が大きく増える（模型で確認）。
const SYNC_THRESHOLD_D0: i32 = 5 * SYNC_UNIT / 2;
/// 1回待った後に次に待てるようになるまでの更新の数。1回に待つのは1フレームだけにして少しずつそろえる。
pub const SYNC_GAP: u8 = 3;
/// マッチの始まりからこのフレームまでの待ちは2台の読み込みの長さの差をそろえる待ちとして分けて数える（`Stats::waits_sync_late`）。
/// 読み込みの差は50フレーム前後でそろうので300フレーム（5秒）あれば足りる。
pub const SYNC_HEAD_FRAMES: u32 = 300;
// 0にすると待った後に同じフレームで呼ばれたときにまた待ちになる。
const _: () = assert!(SYNC_GAP >= 1);
// 移動平均の割り算はサンプルとの差がALPHA / UNITフレームより小さいと0になる。
// この幅を閾値とサンプルの差（Dが1以上で0.25）より狭くしておかないと平均が閾値に届かない。
const _: () = assert!(SYNC_ALPHA < SYNC_UNIT / 4);

// ---- フレームの長さの調整 ----
// 自分でフレームの間隔を決められる側（`pacing.rs`）は、止まる代わりに1フレームの長さを少し変えて2台をそろえる。

/// フレームの長さをどれだけ変えるかの決め方。値は`tests/rollback_sim.rs`の`glide_table`で比べて決めた。
/// 変える量は、2Lの平均が`±dead`を超えた分 × `gain_ppm`。上限は`max_ppm`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlideParams {
    /// 平均が1.0（= `SYNC_UNIT`）超えるごとに1フレームの長さを変える量（100万分率）。
    pub gain_ppm: i32,
    /// 変える量の上限（100万分率。±）。
    pub max_ppm: i32,
    /// 変える量を1フレームに動かせる幅（100万分率。±）。目標が急に変わっても少しずつ近づける。
    pub slew_ppm: i32,
    /// 平均がこの範囲（±。1/`SYNC_UNIT`単位）なら変えない。
    pub dead: i32,
    /// 最後のサンプルからこのフレーム数を超えたら変えない。通信が途切れたときに古い平均で動かさないため。
    pub stale_frames: u8,
    /// 変えてよい往復の時間の上限。`2·D·T`（T = 1フレームの長さ）に対する割合（%）。
    /// `rtt_on_pct`以下になったら調整を始める。始めた後は`rtt_off_pct`を超えるまで続ける。
    /// 往復が`2·D·T`に近いと長さを変えても予測はなくならない。描画だけのフレームで待つ方が予測の合計が少ない（D = 1 の模型で確認）。
    pub rtt_on_pct: u32,
    pub rtt_off_pct: u32,
}

impl GlideParams {
    pub const DEFAULT: GlideParams = GlideParams {
        gain_ppm: 8_000,
        max_ppm: 10_000,
        slew_ppm: 1_000,
        dead: 0,
        stale_frames: 30,
        rtt_on_pct: 97,
        rtt_off_pct: 105,
    };
}

#[derive(Debug, Clone)]
pub struct Rollback {
    cfg: Config,
    /// 今のマッチの番号（0から）。
    seg: u16,
    /// このマッチの始まりのD。途中でDを変えてもこの値は変わらない。
    /// `apply_frame`がこれより小さいフレームには取った入力がないので両者とも入力0を使う（`is_prefill`）。
    /// Dが未定のゲストには前のマッチの最後のDが仮に入っている。
    seg_start_delay: u8,
    /// このマッチのDが決まっているかどうか。ゲストは`begin_seg`の後、ホストのINPUTを受けるまでfalse。
    delay_known: bool,
    /// Dの予定。取得のフレームが`sched_f`以降なら`sched_x`、それより前なら`pre_d`を使う（`delay_at`）。マッチの始まりは`sched_f` = 0・`sched_x` = 始まりのD。
    sched_f: u32,
    sched_x: u8,
    pre_d: u8,
    /// ホストが送った予定のフレーム。ホストでは`sched_f`と同じ。ゲストが遅れて受けたときは`sched_f`より小さい。どちらの予定が新しいかはこの値で比べる。
    sched_wire_f: u32,
    /// 予定を受けた回数。ゲストが自分の要求が通ったかどうかを見るのに使う。マッチが変わっても0に戻さない。
    sched_gen: u32,
    /// 今の予定を`Stats::d_switch_log`に記録したかどうか。
    sched_logged: bool,
    /// 取得が済んだ最後のフレーム + 1。Nがこれより小さければ進め直しで戻った後の取り直し。
    capture_hi: u32,
    /// ホスト: ゲストがこのマッチのDを知ったと分かっているかどうか。分かるまでは途中の変更を送らない。Dを知らないゲストは途中の変更を受け取れないため。
    guest_knows: bool,
    /// ホスト: その間に押された値と、押したのが相手かどうか。後から押した値が残る。
    held: Option<(u8, bool)>,
    /// ホスト: 最後に受け取ったゲストの要求の番号。マッチが変わっても0に戻さない。
    last_wish_seq: u32,
    /// ゲスト: INPUTに載せている要求と最後に使った番号。
    wish: Option<Wish>,
    wish_seq: u32,
    /// ホスト: autoが有効かどうかと、マッチの始まりにDを見直す規則。0〜8を押すと無効になる。
    /// 推奨値（`rec`）を使うのは次のとき:
    /// - autoを押したとき・ゲストがautoを要求したとき: すぐ推奨値に変える
    /// - マッチの最初の取得のとき: 変わりにくくして見直す
    auto: AutoHold,
    /// ホスト: 最後に渡された推奨値。最近の往復の中央値から決まる。測れていなければ`None`。
    rec: Option<Recommend>,
    /// 時刻合わせ: `sync_reset_at`のフレームを取ったら見積もりを捨てる。Dが変わるフレーム。
    /// 相手のINPUTのtopとackが`sync_resume`を超えるまではサンプルを取らない。両者のDが違う間はサンプルが2(D_自分 − D_相手)ずれるため（式からの推定）。
    sync_reset_at: Option<u32>,
    sync_resume: Option<u32>,
    /// N（次に更新するフレーム）。
    n: u32,
    /// F（確定の前線）。
    f: u32,
    /// フレームNの入力を取ったかどうか。
    captured: bool,
    /// 自分の入力と次に入れる`apply_frame`。
    local: Ring,
    local_next: u32,
    remote: Ring,
    /// 次に要る相手の`apply_frame`。それより前は全部届いている。相手へackとして送る。
    remote_next: u32,
    /// 相手が次に要ると言っている自分の`apply_frame`（相手のackの最大）。
    peer_ack: u32,
    /// コピーS_Fのフレーム。`None`ならコピーがない。
    snap: Option<u32>,
    /// 予測の更新が場面の要求を立てたフレーム。Fがこのフレームを越えるまで待つ。
    hold: Option<u32>,
    /// 場面の終わりが確定したかどうか。
    ended: bool,
    /// 内部の食い違いで止まったかどうか。
    broken: bool,
    /// 前のマッチの最後のINPUTと前のマッチのF。相手がまだ前のマッチにいるときに送り直す。
    prev: Option<Input>,
    prev_end: u32,
    stats: Stats,
    // ---- 時刻合わせ。マッチごとに捨てる ----
    /// 相手の入力がどこまで作られたか（相手のINPUTのbase + countの最大）。
    peer_top: u32,
    /// 2L（先にいるフレーム数の2倍）の移動平均。1/`SYNC_UNIT`単位。正 = 自分が先。
    sync_avg: i32,
    sync_samples: u8,
    /// 次に待てるようになるまでの更新の数。更新したときだけ減るので待った直後に同じフレームでもう一度呼ばれても待たない。
    sync_cool: u8,
    /// 最後のサンプルから数えたフレームの数。
    sync_idle: u8,
    /// フレームの長さを調整してよい往復の時間かどうか。上限が2つあるので前の判定を覚えておく。
    glide_ok: bool,
    /// 前のフレームに返した調整の量（ppm）。
    glide_prev: i32,
}

impl Rollback {
    pub fn new(cfg: Config) -> Self {
        let d = u32::from(cfg.delay);
        let mut stats = Stats::default();
        note_seg_delay(&mut stats, 0, cfg.delay);
        Rollback {
            cfg,
            seg: 0,
            seg_start_delay: cfg.delay,
            delay_known: true,
            sched_f: 0,
            sched_x: cfg.delay,
            pre_d: cfg.delay,
            sched_wire_f: 0,
            sched_gen: 0,
            sched_logged: false,
            capture_hi: 0,
            guest_knows: false,
            held: None,
            last_wish_seq: 0,
            wish: None,
            wish_seq: 0,
            auto: AutoHold::default(),
            rec: None,
            sync_reset_at: None,
            sync_resume: None,
            n: 0,
            f: 0,
            captured: false,
            local: Ring::new(),
            local_next: d,
            remote: Ring::new(),
            remote_next: d,
            peer_ack: d,
            snap: None,
            hold: None,
            ended: false,
            broken: false,
            prev: None,
            prev_end: 0,
            stats,
            peer_top: d,
            sync_avg: 0,
            sync_samples: 0,
            sync_cool: 0,
            sync_idle: 0,
            glide_ok: false,
            glide_prev: 0,
        }
    }

    /// 次のマッチ`seg`に入る。読み込みに入るときに呼ぶ。コピー・待ち・場面の終わりの印は捨てる。
    /// ふつうは`scene_ended`がtrueになってから呼ぶ。途中で抜けるときに呼んだら、まだ確定していない予測は捨てる。
    /// 始まりのD:
    /// - ホスト: 前のマッチの最後の予定の値。保留している値（`held`）があればその値
    /// - ゲスト: 未定。ホストのINPUTで知る（`on_input`）
    /// - delay方式: 接続の取り決めの値
    pub fn begin_seg(&mut self, seg: u16) {
        self.prev = Some(self.build_input());
        self.prev_end = self.f;
        self.seg = seg;
        // まだ使われていない予定の値も引き継ぐ。
        let last = self.held.take().map_or(self.sched_x, |(x, _)| x);
        self.place_head(last, true);
    }

    /// 同期方式の切替でこのステートマシンを使い始めるときに、始まりのDを`d`にしてマッチの始まりを作り直す。
    /// 呼べるのはキャラ選択の間（最初の取得の前）だけ。ゲストの要求と保留している値は捨てる。前のマッチのINPUT（`prev`）は残す。
    /// `auto`: autoを有効にするかどうか（ホストだけ）
    /// ゲストのD: 最初のマッチ（seg 0）では`d`に決まったものとして始める。2マッチ目からは`begin_seg`と同じく未定にする。
    pub fn restart_head(&mut self, d: u8, auto: bool) {
        let d = d.min(MAX_DELAY);
        self.held = None;
        self.wish = None;
        if self.cfg.role == Role::Host {
            if auto {
                self.auto.raise();
            } else {
                self.auto.lower();
            }
        }
        self.place_head(d, self.seg != 0);
    }

    /// マッチの始まりの状態を作る。
    /// `last`: 始まりのD。ゲストのDを未定にするなら仮の値 / `guest_waits`: ゲストのDを未定にするかどうか
    fn place_head(&mut self, last: u8, guest_waits: bool) {
        if self.rollback_mode() && self.cfg.role == Role::Guest && guest_waits {
            // 自分と相手の入力の位置は仮のDで作る。ホストのINPUTでDを知ったら`adopt_delay`が作り直す。
            self.seg_start_delay = last;
            self.delay_known = false;
        } else {
            self.seg_start_delay = if self.rollback_mode() {
                last
            } else {
                self.cfg.delay
            };
            self.delay_known = true;
            note_seg_delay(&mut self.stats, self.seg, self.seg_start_delay);
        }
        self.reset_schedule(self.seg_start_delay);
        self.guest_knows = false;
        let d = u32::from(self.seg_start_delay);
        self.n = 0;
        self.f = 0;
        self.captured = false;
        self.local.clear();
        self.local_next = d;
        self.remote.clear();
        self.remote_next = d;
        self.peer_ack = d;
        self.snap = None;
        self.hold = None;
        self.ended = false;
        self.broken = false;
        self.peer_top = d;
        self.sync_avg = 0;
        self.sync_samples = 0;
        self.sync_cool = 0;
        self.sync_idle = 0;
    }

    pub fn config(&self) -> Config {
        self.cfg
    }

    pub fn seg(&self) -> u16 {
        self.seg
    }

    /// N（次に更新するフレーム）。
    pub fn frame(&self) -> u32 {
        self.n
    }

    /// F（確定の前線）。
    pub fn front(&self) -> u32 {
        self.f
    }

    /// 次に要る相手の`apply_frame`。
    pub fn remote_next(&self) -> u32 {
        self.remote_next
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    pub fn captured(&self) -> bool {
        self.captured
    }

    /// 場面の終わりが確定したかどうか。trueなら`begin_seg`で次のマッチに入る。
    pub fn scene_ended(&self) -> bool {
        self.ended
    }

    /// 場面の要求が確定するのを待っているかどうか。
    pub fn holding(&self) -> bool {
        self.hold.is_some()
    }

    fn rollback_mode(&self) -> bool {
        self.cfg.mode == Mode::Rollback
    }

    /// このマッチの始まりのD。ゲストのDが未定の間（`delay_known`がfalse）は前のマッチの最後のD。
    /// 入力のない始まりのフレームの判定（`is_prefill`）に使う。`config().delay()`は最初のマッチのDなので違う。
    pub fn seg_delay(&self) -> u8 {
        self.seg_start_delay
    }

    /// 取得のフレーム`n`で使うD。進め直しでNが戻ることがあるので「今のD」を変数で持たずに予定から決める。
    pub fn delay_at(&self, n: u32) -> u8 {
        if n >= self.sched_f {
            self.sched_x
        } else {
            self.pre_d
        }
    }

    /// 今のD（次に新しく取るフレームのD）。時刻合わせ・フレームの長さの調整・表示・記録に使う。始まりのフレームの判定には`seg_delay`を使う。
    pub fn cur_delay(&self) -> u8 {
        self.delay_at(self.capture_hi)
    }

    /// 画面に出すD。まだ変わっていなくてもこれから変わる値を出す。
    /// ゲストは要求している値、ホストは保留している値。どちらもなければ最後の予定の値。
    pub fn shown_delay(&self) -> u8 {
        match self.cfg.role {
            // autoの要求の9はDの値ではないので画面に出さない。
            Role::Guest => self.wish.map(|w| w.x).filter(|&x| x != AUTO),
            Role::Host => self.held.map(|(x, _)| x),
        }
        .unwrap_or(self.sched_x)
    }

    /// ゲストが要求している値（autoは`delay_pick::AUTO`）。要求がないときとホストでは`None`。
    pub fn own_wish(&self) -> Option<u8> {
        self.wish.map(|w| w.x)
    }

    /// autoが有効かどうか（ホスト）。ゲストではいつもfalse。ゲストの画面に出す印は`wire::HostState`で届く。
    pub fn auto_on(&self) -> bool {
        self.auto.is_on()
    }

    /// ホスト: 推奨値を渡す。往復を測り直すたび（約1秒ごと）に呼ぶ。測れていなければ`None`。
    /// 渡しただけではDは変わらない。使うのはautoを押したとき・ゲストがautoを要求したとき・マッチの最初の取得のとき。
    /// そのとき`None`ならautoを有効にするだけ。値は次の機会に決まる。
    pub fn set_recommend(&mut self, r: Option<Recommend>) {
        self.rec = r;
    }

    pub fn recommend(&self) -> Option<Recommend> {
        self.rec
    }

    /// 相手がフレーム`n`の入力を取り終えたかどうかを調べるための値。相手のINPUTの`base + count`の最大がこの値以上なら取り終えている。
    /// 相手も自分と同じ予定でDを変えるとみなす。Dを下げた後の捨てる取得では入力が増えない。そこでは次に入力が増える取得までの値を返す。
    /// 今の予定だけで計算するので1つ前の予定より前の`n`では外れうる。peer_sim（検査用の偽の対戦相手）が使う。
    pub fn peer_top_for(&self, n: u32) -> u32 {
        // nより前の取得で作られる一番先の`apply_frame`。
        let before = if n == 0 {
            None
        } else if n > self.sched_f {
            let x_part = n - 1 + u32::from(self.sched_x);
            let pre_part = self
                .sched_f
                .checked_sub(1)
                .map(|c| c + u32::from(self.pre_d));
            Some(pre_part.map_or(x_part, |p| p.max(x_part)))
        } else {
            Some(n - 1 + u32::from(self.pre_d))
        };
        let mine = n + u32::from(self.delay_at(n));
        let apply = match before {
            Some(b) if mine <= b => {
                // nの取得は捨てられる。次に入力が増えるのは取得のフレーム + D が初めてbを超えたとき。
                b + 1
            }
            _ => mine,
        };
        apply + 1
    }

    /// このマッチのDが決まっているかどうか。ゲストは`begin_seg`の後、ホストのINPUTを受けるまでfalse。その間`capture`は`CaptureError::NoDelay`を返す。
    pub fn delay_known(&self) -> bool {
        self.delay_known
    }

    /// ディレイのキー（Ctrl+数字）が押されたときに呼ぶ。`x`は0〜8がDの値、9が`delay_pick::AUTO`。
    /// - ホスト: 値ならautoを無効にしてDを変える予定を出す。autoなら有効にして推奨値へすぐ変える。ゲストがまだDを知らなければ保留する
    /// - ゲスト: ホストへ要求する。INPUTのlatに載せる
    /// - delay方式と、`MAX_DELAY`を超える値: 何もしない（`DelayPress::Refused`）
    ///
    /// 選べる範囲に収めるのは呼び手（`delay_pick::DelayPick`）。
    pub fn press_delay(&mut self, x: u8) -> DelayPress {
        self.press_delay_forced(x, false)
    }

    /// `press_delay`と同じ。`force`がtrueならゲストは今と同じ値でも要求する。
    /// autoが有効なときに今と同じ値を押したら、値は変わらなくてもホストのautoを無効にする必要がある。
    /// ゲストのこのステートマシンはautoが有効かどうかを知らない。画面にautoの印が出ているときに0〜8が押されたら呼び手がtrueにする。ホストは`force`を見ない。
    pub fn press_delay_forced(&mut self, x: u8, force: bool) -> DelayPress {
        if !self.rollback_mode() || x > MAX_DELAY {
            return DelayPress::Refused;
        }
        match self.cfg.role {
            Role::Host if x == AUTO => {
                self.auto.raise();
                self.auto_now(false)
            }
            Role::Host => {
                self.auto.lower();
                self.host_press(x, false)
            }
            Role::Guest => {
                let same = !force
                    && match self.wish {
                        Some(w) => w.x == x,
                        None => self.sched_x == x,
                    };
                if same {
                    return DelayPress::Unchanged;
                }
                self.wish_seq = Wish::next_seq(self.wish_seq);
                self.wish = Some(Wish {
                    seq: self.wish_seq,
                    x,
                    mark: self.sched_gen,
                    left: WISH_FRAMES,
                });
                bump(&mut self.stats.wish_sent);
                DelayPress::Asked { seq: self.wish_seq }
            }
        }
    }

    /// ホスト: Dを推奨値にする（`AutoHold::pick_now`）。autoを押したときとゲストがautoを要求したときに呼ぶ。推奨値がなければ変えない。
    fn auto_now(&mut self, by_peer: bool) -> DelayPress {
        bump(&mut self.stats.d_auto);
        match self.auto.pick_now(self.rec) {
            Some(x) => self.host_press(x, by_peer),
            None => DelayPress::Unchanged,
        }
    }

    /// ホスト: autoのときにマッチの最初の取得でDを見直す。マッチのたびに変わらないように上げる条件も下げる条件も厳しくしてある（`AutoHold::pick_head`）。
    /// 今のDには画面に出すD（`shown_delay`）を使う。保留している値も見るため。見ないと、最初の取得の前にautoを押して決まった値をこの見直しが取り消してしまう。
    fn auto_head(&mut self) {
        bump(&mut self.stats.d_auto);
        if let Some(p) = self.auto.pick_head(self.shown_delay(), self.rec) {
            if p.held {
                bump(&mut self.stats.d_auto_held);
            }
            self.host_press(p.d, false);
        }
    }

    /// 始まりのDをこの場で置き換えてよいかどうか。trueになるのはホストの2マッチ目から、最初の取得の前だけ。
    /// 2マッチ目からのゲストはホストの最初のINPUTを受けるまで何も送らないので置き換えても食い違わない。
    /// 最初のマッチのゲストは取り決めのDで先に入力を送ることがある。置き換えると入力の位置がずれる。latもゲストに断られて（`BadLat`）止まる。
    fn head_open(&self) -> bool {
        self.rollback_mode()
            && self.cfg.role == Role::Host
            && self.seg != 0
            && self.capture_hi == 0
            && !self.captured
    }

    /// 始まりのDを`x`に置き換える。マッチの外で押した値はこの形で次のマッチから使われる。入力の位置・予定・記録もDに合わせて作り直す。
    fn set_seg_head(&mut self, x: u8) -> DelayPress {
        self.held = None;
        if x == self.seg_start_delay {
            return DelayPress::Unchanged;
        }
        self.seg_start_delay = x;
        self.reset_schedule(x);
        let d = u32::from(x);
        self.local_next = d;
        self.remote_next = d;
        self.peer_ack = d;
        self.peer_top = d;
        // `place_head`が残したこのマッチの記録も新しいDに直す。
        let last = (self.stats.seg_d_count as usize).wrapping_sub(1) % SEG_D_LOG;
        if self.stats.seg_d_count > 0
            && let Some(slot) = self.stats.seg_d_log.get_mut(last)
            && slot.0 == self.seg
        {
            slot.1 = x;
        }
        bump(&mut self.stats.d_head_sets);
        DelayPress::Scheduled { frame: 0 }
    }

    /// ホスト: Dを`x`にする。`by_peer`はゲストの要求かどうか。
    /// - マッチの最初の取得の前: 始まりのDを置き換える（`set_seg_head`）
    /// - ゲストがまだDを知らない: 保留する。後から押した値が残る
    /// - ほか: `SWITCH_LEAD`フレーム後に変える予定を出す
    fn host_press(&mut self, x: u8, by_peer: bool) -> DelayPress {
        if self.head_open() {
            return self.set_seg_head(x);
        }
        if !self.guest_knows {
            if self.shown_delay() == x {
                return DelayPress::Unchanged;
            }
            // 最後の予定と同じ値に戻したら保留を取り消す。
            self.held = (x != self.sched_x).then_some((x, by_peer));
            bump(&mut self.stats.d_held);
            return DelayPress::Held;
        }
        if x == self.sched_x {
            return DelayPress::Unchanged;
        }
        let f = (self.capture_hi + SWITCH_LEAD).max(self.sched_wire_f + 1);
        self.adopt_schedule(f, f, x, by_peer);
        DelayPress::Scheduled { frame: f }
    }

    /// ホスト: ゲストがDを知ったと分かったときに呼ぶ。保留している値があれば予定を出す。
    fn open_gate(&mut self) {
        if self.guest_knows {
            return;
        }
        self.guest_knows = true;
        if let Some((x, by_peer)) = self.held.take() {
            self.host_press(x, by_peer);
        }
    }

    /// 予定を置き換える。`wire_f`はホストが送ったフレーム、`f`は自分がDを`x`に変える取得のフレーム。
    /// `f`より前は今までのDを使い続ける。前の予定が1フレームも使われないまま置き換わるなら、前の予定はなかったことになる。
    /// ホストもゲストも自分の取得の進みに同じ規則を当てる。そのため前の予定を受け損ねたゲストもホストと同じDになる。
    /// 前の予定の値を先に使い始めたゲストだけは新しいフレームまでその値で取る。ディレイの長さが一時的に2人で違うが、状態は食い違わない。
    fn adopt_schedule(&mut self, wire_f: u32, f: u32, x: u8, by_peer: bool) {
        // 前の予定が1フレームも使われないかどうか。
        // 次の取得がちょうど`sched_f`でも新しい`f`がその先なら前の予定は`f`まで使われる。
        let unused = self.capture_hi < self.sched_f || f <= self.sched_f;
        if self.sched_logged && unused {
            // 使われない予定を記録から外す。その予定のフレームで時刻合わせをやり直す準備も取り消す。
            self.stats.d_switches = self.stats.d_switches.saturating_sub(1);
            bump(&mut self.stats.d_cancelled);
            self.sync_reset_at = None;
            self.sync_resume = None;
        }
        let pre = if unused { self.pre_d } else { self.sched_x };
        self.pre_d = pre;
        self.sched_f = f;
        self.sched_x = x;
        self.sched_wire_f = wire_f;
        self.sched_gen = self.sched_gen.wrapping_add(1);
        self.sched_logged = pre != x;
        if pre == x {
            return;
        }
        self.sync_reset_at = Some(f);
        // `f`はネットワークから来る値なので大きいことがある。足し算であふれないように最大値で止める。
        self.sync_resume = Some(f.saturating_add(u32::from(x.max(pre))));
        let i = (self.stats.d_switches as usize) % D_SWITCH_LOG;
        if let Some(slot) = self.stats.d_switch_log.get_mut(i) {
            *slot = DSwitch {
                seg: self.seg,
                frame: f,
                wire_frame: wire_f,
                from: pre,
                to: x,
                by_peer,
            };
        }
        bump(&mut self.stats.d_switches);
    }

    fn reset_schedule(&mut self, d: u8) {
        self.sched_f = 0;
        self.sched_x = d;
        self.pre_d = d;
        self.sched_wire_f = 0;
        self.sched_logged = false;
        self.capture_hi = 0;
        self.sync_reset_at = None;
        self.sync_resume = None;
    }

    /// ゲスト: 要求が終わっていれば取り下げる。終わるのは、要求した後に届いた予定の値が要求と同じときと、`WISH_FRAMES`回取得しても通らなかったとき。
    /// `captured`: 取得を1つ進めた後かどうか（falseなら予定を受けた後）
    fn settle_wish(&mut self, captured: bool) {
        let Some(mut w) = self.wish else {
            return;
        };
        if self.sched_gen != w.mark && self.sched_x == w.x {
            self.wish = None;
            return;
        }
        if captured {
            w.left = w.left.saturating_sub(1);
            if w.left == 0 {
                self.wish = None;
                bump(&mut self.stats.wish_expired);
                return;
            }
        }
        self.wish = Some(w);
    }

    /// ゲストがDを知るまで待った数を1足す。`capture`を呼ばずに待つ呼び手用。
    pub fn note_delay_wait(&mut self) {
        bump(&mut self.stats.delay_waits);
    }

    /// ゲスト: ホストのINPUTで知ったDでマッチの始まりを作り直す。Dが未定の間は何も取っていないので失う入力はない。
    fn adopt_delay(&mut self, d: u8) {
        let x = u32::from(d);
        self.seg_start_delay = d;
        self.delay_known = true;
        self.local_next = x;
        self.remote_next = x;
        self.peer_ack = x;
        self.peer_top = x;
        self.reset_schedule(d);
        self.sched_gen = self.sched_gen.wrapping_add(1);
        note_seg_delay(&mut self.stats, self.seg, d);
        self.settle_wish(false);
    }

    /// フレームNの自分の入力を取る（1フレームに1回）。使うフレームは`N + delay_at(N)`。
    /// - Nが進め直しで戻った後: 取り直さない。前に取った入力をもう相手へ送ってあるため
    /// - Dを上げたとき: 空いたフレームを直前の自分の入力で埋める
    /// - Dを下げたとき: 位置が埋まっている間の入力を捨てる
    pub fn capture(&mut self, local: u16) -> Result<(), CaptureError> {
        if self.captured {
            return Err(CaptureError::AlreadyCaptured);
        }
        if !self.delay_known {
            self.note_delay_wait();
            return Err(CaptureError::NoDelay);
        }
        let n = self.n;
        if n < self.capture_hi {
            bump(&mut self.stats.recaptured);
            self.captured = true;
            return Ok(());
        }
        // autoならマッチの最初の取得の前に始まりのDを見直す。INPUTを送るのはこの取得の後なのでゲストには初めから新しいDが届く。
        if self.auto.is_on() && n == 0 && self.cfg.role == Role::Host {
            self.auto_head();
        }
        let apply = n + u32::from(self.delay_at(n));
        if apply < self.local_next {
            // Dを下げた後。このフレームの入力はもう送ってある。書き換えると遅れて届いた古いINPUTと相手が見分けられない。
            bump(&mut self.stats.d_dropped);
        } else {
            // 相手に届いていない入力とF以降の入力（進め直しで使う）を上書きしないこと。空いたフレームを埋める分も含めて調べる。
            let oldest_needed = self.f.min(self.peer_ack);
            if apply - oldest_needed >= RING as u32 {
                return Err(CaptureError::Full);
            }
            if apply > self.local_next {
                // Dを上げたので空いたフレームを直前の入力で埋める（まだ入力がなければ0）。0で埋めると押し続けている射撃が途切れる。
                let prev = if self.local_next > u32::from(self.seg_start_delay) {
                    self.local.get(self.local_next - 1).unwrap_or(0)
                } else {
                    0
                };
                for x in self.local_next..apply {
                    self.local.put(x, prev);
                    bump(&mut self.stats.d_filled);
                }
            }
            self.local.put(apply, local);
            self.local_next = apply + 1;
        }
        self.capture_hi = n + 1;
        self.captured = true;
        if self.sync_reset_at.is_some_and(|f| n >= f) {
            // ここからDが変わる。前のDで取った見積もりは使えない。
            self.sync_reset_at = None;
            self.sync_avg = 0;
            self.sync_samples = 0;
        }
        self.settle_wish(true);
        Ok(())
    }

    /// 相手へ送るINPUTを作る。取得の直後に1回送り、待っている間は4 msごとに送り直す。
    /// 入力: 相手がまだ受け取っていないものを古い方から最大32ワード
    /// lat: ホストは今の予定（{フレーム, D}。マッチの始まりは{0, 始まりのD}）をいつも載せる。ゲストは要求（{番号, 値}）をやめるまで載せる
    /// ゲストのDが未定の間は中身が空のINPUTになる（入力0個・base 0・ack 0・latなし）。
    pub fn build_input(&self) -> Input {
        if !self.delay_known {
            return Input {
                seg: self.seg,
                ack: 0,
                base: 0,
                lat: None,
                stamp: crate::wire::Stamp::NONE,
                count: 0,
                words: [0u16; MAX_WORDS],
            };
        }
        let base = self.peer_ack;
        let n = (self.local_next.saturating_sub(base) as usize).min(MAX_WORDS);
        let mut words = [0u16; MAX_WORDS];
        for (k, w) in words.iter_mut().enumerate().take(n) {
            *w = self.local.get(base + k as u32).unwrap_or(0);
        }
        Input {
            seg: self.seg,
            ack: self.remote_next,
            base,
            lat: if !self.rollback_mode() {
                None
            } else {
                match self.cfg.role {
                    Role::Host => Some(LatChange {
                        frame: self.sched_wire_f,
                        delay: self.sched_x,
                    }),
                    Role::Guest => self.wish.map(|w| LatChange {
                        frame: w.seq,
                        delay: w.x,
                    }),
                }
            },
            stamp: crate::wire::Stamp::NONE,
            count: n as u8,
            words,
        }
    }

    /// 前のマッチの最後のINPUT。`on_input`が`PrevSeg { reply: true }`を返したら送る。
    pub fn build_prev_input(&self) -> Option<Input> {
        self.prev
    }

    /// 届いたINPUTを受け取る。`Accepted`以外は中身を1つも使わずに捨てる。
    /// 判定は`Lockstep::on_input`と同じ。違うのは、先の入力を持てる範囲（「F + `RING`」の手前まで）とlatの扱い。
    /// - ホスト: フレーム1以上はゲストの要求。0は誤り（`GuestLat`）
    /// - ゲスト: ホストの予定。Dが未定ならこのDでマッチを始める（`adopt_delay`）
    ///
    /// ゲストが`BadLat`で捨てるlat:
    /// - latがない、またはdelayが0〜9の外（ホストも要求のdelayが0〜9の外なら捨てる）
    /// - Dが未定なのにフレームが0でない
    /// - フレーム0で始まりのDと値が違う
    /// - 知っている予定と同じフレームで値が違う
    pub fn on_input(&mut self, inp: &Input) -> RecvOutcome {
        if inp.seg != self.seg {
            if self.prev.is_some_and(|p| p.seg == inp.seg) {
                return RecvOutcome::PrevSeg {
                    reply: inp.ack < self.prev_end,
                };
            }
            return RecvOutcome::OtherSeg;
        }
        // このINPUTで知ったD（ゲストのDが未定のとき）。全部の検証が済むまで使わない。下の範囲の検証はこのDで始めたときの位置で行う。
        let mut adopt = None;
        // 新しい予定（ゲスト）と要求（ホスト）。これも検証が済んでから使う。
        let mut sched_in = None;
        let mut wish_in = None;
        if self.rollback_mode() {
            match (self.cfg.role, inp.lat) {
                (Role::Host, Some(l)) => {
                    if l.frame == 0 {
                        return RecvOutcome::GuestLat;
                    }
                    if l.delay > MAX_DELAY {
                        return RecvOutcome::BadLat;
                    }
                    wish_in = Some(l);
                }
                (Role::Host, None) => {}
                (Role::Guest, None) => return RecvOutcome::BadLat,
                (Role::Guest, Some(l)) => {
                    if l.delay > MAX_DELAY {
                        return RecvOutcome::BadLat;
                    }
                    if !self.delay_known {
                        // ホストはゲストがDを知るまで途中の予定を送らないのでフレームが0でなければ取り決めの違反。
                        if l.frame != 0 {
                            return RecvOutcome::BadLat;
                        }
                        adopt = Some(l.delay);
                    } else if l.frame == 0 {
                        if l.delay != self.seg_start_delay {
                            return RecvOutcome::BadLat;
                        }
                    } else if l.frame == self.sched_wire_f {
                        if l.delay != self.sched_x {
                            return RecvOutcome::BadLat;
                        }
                    } else if l.frame > self.sched_wire_f {
                        sched_in = Some(l);
                    }
                    // どれにも当てはまらなければ遅れて届いた古いINPUT。latだけを無視して入力は受け取る。
                }
            }
        } else if inp.lat.is_some() {
            return RecvOutcome::BadLat;
        }
        let (e, local_end) = match adopt {
            Some(d) => (u32::from(d), u32::from(d)),
            None => (self.remote_next, self.local_next),
        };
        if !in_window(inp.base, e) {
            return RecvOutcome::OutOfWindow;
        }
        if inp.ack > local_end {
            return RecvOutcome::AckAhead;
        }
        if let Some(d) = adopt {
            self.adopt_delay(d);
        }
        if let Some(l) = sched_in {
            // 予定のフレームをもう取っていたら次の取得から変える。取った入力は動かさない。
            let f = l.frame.max(self.capture_hi);
            if f > l.frame {
                bump(&mut self.stats.d_late);
            }
            let by_peer = self.wish.is_none_or(|w| w.x != l.delay);
            self.adopt_schedule(l.frame, f, l.delay, by_peer);
            self.settle_wish(false);
        }
        if self.cfg.role == Role::Host && self.rollback_mode() {
            if let Some(l) = wish_in {
                // 要求が届いたのでゲストはDを知っている。
                self.open_gate();
                if l.frame > self.last_wish_seq {
                    self.last_wish_seq = l.frame;
                    bump(&mut self.stats.wish_taken);
                    if l.delay == AUTO {
                        // autoの要求には推奨値ですぐ答える。変わりにくくするのはマッチの始まりの見直しだけ。
                        self.auto.raise();
                        self.auto_now(true);
                    } else {
                        self.auto.lower();
                        let x = crate::delay_pick::clamp(Mode::Rollback, l.delay);
                        self.host_press(x, true);
                    }
                } else {
                    bump(&mut self.stats.wish_dup);
                }
            }
            if inp.count > 0 {
                // 入力が載っているのでゲストはDを知っている。
                self.open_gate();
            }
        }
        self.peer_ack = self.peer_ack.max(inp.ack);

        let n = (inp.count as usize).min(MAX_WORDS);
        let limit = self.f.saturating_add(RING as u32);
        let mut new_words = 0u8;
        let mut conflicts = 0u8;
        for (k, &w) in inp.words.iter().enumerate().take(n) {
            let Some(x) = inp.base.checked_add(k as u32) else {
                break;
            };
            if is_prefill(x, self.seg_start_delay) {
                continue;
            }
            if x >= limit {
                break;
            }
            match self.remote.get(x) {
                Some(w0) => {
                    if w0 != w {
                        conflicts = conflicts.saturating_add(1);
                    }
                }
                None => {
                    if x >= e {
                        self.remote.put(x, w);
                        new_words += 1;
                    }
                }
            }
        }
        self.stats.conflicts = self.stats.conflicts.saturating_add(u32::from(conflicts));
        for _ in 0..RING {
            if self.remote.get(self.remote_next).is_some() {
                self.remote_next += 1;
            } else {
                break;
            }
        }
        self.sync_sample(inp.base.saturating_add(n as u32), inp.ack);
        RecvOutcome::Accepted {
            new_words,
            conflicts,
        }
    }

    /// 相手のINPUT 1通から2L（自分が相手より先にいるフレーム数の2倍）のサンプルを取る。
    /// - `wl`: 自分が作った入力の終わり（`local_next`）
    /// - `top`: 相手が作った入力の終わり（INPUTのbase + count）
    /// - `ack`: 相手がそのINPUTを送ったときに受け取っていた自分の入力の終わり
    ///
    /// 片道がwフレームで自分がLフレーム先なら`wl − top = w + L`、`top − ack = w − L`。引くとwもDも消えて`(wl − top) − (top − ack) = 2L`になる。往復の時間を測らなくてよい。
    /// 相手の入力が前へ進んだINPUTだけをサンプルにする。途中のINPUTが失われてackが古いときはLが小さく出るので待ちすぎることはない。
    /// フレーム数は切り捨てた整数なので平均すると2Lより1小さい。`SYNC_BIAS`を足して直す。
    fn sync_sample(&mut self, top: u32, ack: u32) {
        if !self.cfg.time_sync() || top <= self.peer_top {
            return;
        }
        self.peer_top = top;
        if let Some(t) = self.sync_resume {
            // Dが変わる前後は両者のDが違うのでサンプルが2(D_自分 − D_相手)ずれる。両者の入力が変わり目を越えるまでサンプルにしない。
            // `peer_top`は進めておく。
            if top <= t || ack <= t {
                return;
            }
            self.sync_resume = None;
        }
        self.sync_idle = 0;
        let two_l = i64::from(self.local_next) - 2 * i64::from(top) + i64::from(ack) + SYNC_BIAS;
        let x = (two_l.clamp(-1000, 1000) as i32) * SYNC_UNIT;
        // 平均は0（そろっている）から始める。最初の1往復は相手のackが動かないのでサンプルが大きく出る。
        // 最初のサンプルをそのまま平均にすると、数十サンプルの間は閾値を越えたままになる。そろった2台でもマッチの始まりに1回ずつ余計に待ってしまう。
        self.sync_avg += (x - self.sync_avg) / SYNC_ALPHA;
        self.sync_samples = self.sync_samples.saturating_add(1);
        let lead = self.sync_avg / 2;
        let st = &mut self.stats;
        if st.sync_samples == 0 {
            st.sync_lead_max = lead;
            st.sync_lead_min = lead;
        } else {
            st.sync_lead_max = st.sync_lead_max.max(lead);
            st.sync_lead_min = st.sync_lead_min.min(lead);
        }
        st.sync_samples = st.sync_samples.saturating_add(1);
        st.sync_lead_sum += i64::from(lead);
    }

    /// 自分が相手より先にいるフレーム数の見積もり（1/`SYNC_UNIT`単位。正 = 自分が先）。サンプルがなければ`None`。
    pub fn sync_lead(&self) -> Option<i32> {
        (self.sync_samples > 0).then_some(self.sync_avg / 2)
    }

    /// 次の1フレームの長さを何ppm変えるかを返す（正 = 長くする、負 = 短くする）。1フレームに1回だけ呼ぶこと。使うのは自分でフレームの間隔を決められる側だけ。
    /// `rtt_us`: 生存確認で測った往復の時間 / `frame_us`: 1フレームの長さ
    /// 目標は2Lの平均に比例した量。先にいれば長く、後ろにいれば短くする。前のフレームの値から目標まで少しずつ動かす。
    /// 次のどれかなら目標は0:
    /// - 時刻合わせを使わない設定
    /// - Dが未定、またはD = 0
    /// - 往復の時間が測れていない、または長い（`GlideParams::rtt_on_pct`）
    /// - サンプルが`SYNC_MIN_SAMPLES`に満たない、または最後のサンプルから`stale_frames`を超えた
    /// - 平均が`±dead`の中
    pub fn glide_ppm_with(&mut self, p: &GlideParams, rtt_us: Option<u32>, frame_us: u32) -> i32 {
        self.sync_idle = self.sync_idle.saturating_add(1);
        // D = 0 では調整しない。先の側が先にいるおかげで後ろの側の予測が減っている。そろえると後ろの側の予測が増える（模型で確認）。
        // 両方が予測しなくて済むずれの幅は`2·D·T − RTT`。Dはマッチの途中で変わるので今のDで計算する。
        let d = u64::from(self.cur_delay());
        // Dが未定の間と往復が測れていない間は目標を0にするだけ。判定`glide_ok`は変えない。
        // falseに戻すとマッチの始まりのたびにゲストだけが厳しい方の上限で判定し直す。往復が2つの上限の間（D = 1 で32〜35 ms）だとホストは調整を続けるのにゲストだけがやめてしまう。
        let known = if self.delay_known { rtt_us } else { None };
        if self.delay_known && d == 0 {
            self.glide_ok = false;
        } else if let Some(r) = known {
            let r = u64::from(r) * 100;
            let zone = 2 * d * u64::from(frame_us);
            let pct = if self.glide_ok {
                p.rtt_off_pct
            } else {
                p.rtt_on_pct
            };
            self.glide_ok = r <= zone * u64::from(pct);
        }
        let on = self.glide_ok && known.is_some() && d >= 1;
        let target = if !on
            || !self.cfg.time_sync()
            || self.sync_samples < SYNC_MIN_SAMPLES
            || self.sync_idle > p.stale_frames
        {
            0
        } else {
            let a = self.sync_avg;
            let excess = if a > p.dead {
                a - p.dead
            } else if a < -p.dead {
                a + p.dead
            } else {
                0
            };
            let ppm = i64::from(excess) * i64::from(p.gain_ppm) / i64::from(SYNC_UNIT);
            // 上限を絶対値にするのは負の値が渡されても`clamp`の範囲が逆にならずパニックしないため。
            let max = i64::from(p.max_ppm).abs();
            ppm.clamp(-max, max) as i32
        };
        let slew = i64::from(p.slew_ppm).abs();
        let prev = i64::from(self.glide_prev);
        let out = i64::from(target).clamp(prev - slew, prev + slew) as i32;
        self.glide_prev = out;
        out
    }

    /// フレームの長さを調整してよい往復の時間かどうか。Dが未定の間と往復が測れていない間は前の判定のまま。
    pub fn glide_on(&self) -> bool {
        self.glide_ok
    }

    /// 今のDで待ち始める2L。マッチの途中でDを変えたら新しいDで決める。
    fn sync_threshold(&self) -> i32 {
        if self.cur_delay() == 0 {
            SYNC_THRESHOLD_D0
        } else {
            SYNC_THRESHOLD
        }
    }

    /// 時刻合わせのために、更新の代わりに描画だけのフレームを入れるかどうか。
    /// 入れるなら1フレーム待つ効果（2Lが2減る）を見積もりから先に引く。相手のINPUTに効果が出るのは片道の後なので引かないと同じずれで何度も待って行き過ぎる。
    fn sync_wait_now(&mut self) -> bool {
        if !self.cfg.time_sync()
            || self.sync_samples < SYNC_MIN_SAMPLES
            || self.sync_cool > 0
            || self.sync_avg < self.sync_threshold()
        {
            return false;
        }
        self.sync_cool = SYNC_GAP;
        self.sync_avg -= 2 * SYNC_UNIT;
        bump(&mut self.stats.waits_sync);
        if self.n >= SYNC_HEAD_FRAMES {
            bump(&mut self.stats.waits_sync_late);
        }
        true
    }

    /// フレーム`f`の自分の入力。マッチの始まりの入力がないフレームは0。
    fn local_word(&self, f: u32) -> Option<u16> {
        if is_prefill(f, self.seg_start_delay) {
            Some(0)
        } else {
            self.local.get(f)
        }
    }

    /// フレーム`f`の相手の本物の入力。届いていなければ`None`。マッチの始まりの入力がないフレームは0。
    fn remote_real(&self, f: u32) -> Option<u16> {
        if is_prefill(f, self.seg_start_delay) {
            Some(0)
        } else {
            self.remote.get(f)
        }
    }

    /// 相手の入力の予測。最後の確定した入力と同じ。まだ1つも届いていなければ0。
    /// 届いているかどうかは始まりのD（`seg_start_delay`）で調べる。今のDで調べるとDを上げた直後に届いている入力を見落として0を予測してしまう。
    fn predicted_word(&self) -> u16 {
        if self.remote_next > u32::from(self.seg_start_delay) {
            self.remote.get(self.remote_next - 1).unwrap_or(0)
        } else {
            0
        }
    }

    /// 今の状態からCHECKを作って渡す。フレーム`frame`の更新の直前に呼ぶ。
    fn emit_check<W: Window>(&mut self, w: &mut W, frame: u32) {
        let v = w.check_values();
        w.check(&Check {
            seg: self.seg,
            frame,
            rng_state: v.rng_state,
            rng_count: v.rng_count,
            life_1p: v.life_1p,
            life_2p: v.life_2p,
        });
    }

    fn note_ahead(&mut self) {
        let a = self.n.saturating_sub(self.f);
        if a > self.stats.max_ahead_seen {
            self.stats.max_ahead_seen = a;
        }
    }

    /// 内部の食い違いを数えてこのマッチを止める。
    fn fault(&mut self) {
        bump(&mut self.stats.faults);
        self.broken = true;
    }

    /// Fを進められるかどうか。NがFより先にいて、フレームFの相手の入力が届いていればtrue。
    fn can_catch_up(&self) -> bool {
        self.rollback_mode()
            && !self.broken
            && self.n > self.f
            && self.remote_next.min(self.n) > self.f
    }

    /// 入力の地点で`capture`の後に呼ぶ。フレームNを1回更新するか、待つ理由を返す。
    /// 調べる順:
    /// 1. 場面の要求の確定待ちか予測の上限（`N − F ≥ R`）に当たる。Fを進められるなら進め直して調べ直す。進められなければ待つ
    /// 2. 時刻合わせの待ち
    /// 3. どちらでもなければ更新する（`live_tick`）
    ///
    /// delay方式ではフレームNの相手の入力が届いていなければ待ち、届いていれば更新する。
    pub fn input_point<W: Window>(&mut self, w: &mut W) -> Step {
        if self.ended {
            return Step::SceneEnd;
        }
        if self.broken {
            return Step::Wait(Wait::Fault);
        }
        if !self.captured {
            return Step::Wait(Wait::NotCaptured);
        }
        // 1回の進め直しでFは、Nかまだ届いていない相手の入力まで進む。3周目は要らないが念のための上限にしてある。
        for _ in 0..3 {
            let real = self.remote_real(self.n);
            let behind = self.n.saturating_sub(self.f);
            let stalled = if self.hold.is_some() {
                Some(Wait::Boundary)
            } else if self.rollback_mode() {
                if behind >= u32::from(self.cfg.max_ahead) {
                    Some(Wait::Ahead)
                } else {
                    None
                }
            } else if real.is_none() {
                Some(Wait::Ahead)
            } else {
                None
            };
            let Some(why) = stalled else {
                if self.sync_wait_now() {
                    return Step::Wait(Wait::Sync);
                }
                return self.live_tick(w, real);
            };
            if self.can_catch_up() {
                self.catch_up(w, true);
                if self.ended {
                    return Step::SceneEnd;
                }
                if self.broken {
                    return Step::Wait(Wait::Fault);
                }
                continue;
            }
            match why {
                Wait::Boundary => bump(&mut self.stats.waits_boundary),
                _ => bump(&mut self.stats.waits_ahead),
            }
            return Step::Wait(why);
        }
        Step::Wait(Wait::Ahead)
    }

    /// フレームNを更新する。`real`は相手の本物の入力。`None`なら予測を使う。
    fn live_tick<W: Window>(&mut self, w: &mut W, real: Option<u16>) -> Step {
        let n = self.n;
        if self.rollback_mode() && self.snap != Some(self.f) {
            // コピーがないのはマッチの最初の更新の前（N = F）だけ。ほかのときは内部の食い違い。
            if self.n != self.f {
                self.fault();
                return Step::Wait(Wait::Fault);
            }
            w.save(self.f);
            self.snap = Some(self.f);
            bump(&mut self.stats.saves);
        }
        let Some(local) = self.local_word(n) else {
            self.fault();
            return Step::Wait(Wait::Fault);
        };
        let (remote, is_real) = match real {
            Some(r) => (r, true),
            None => (self.predicted_word(), false),
        };
        let confirmed = is_real && self.n == self.f;
        if confirmed && is_check_frame(n) {
            self.emit_check(w, n);
        }
        let (p1, p2) = by_seat(self.cfg.seat, local, remote);
        let rep = w.tick(Tick {
            frame: n,
            p1,
            p2,
            kind: TickKind::Live,
        });
        self.n = n + 1;
        self.captured = false;
        self.sync_cool = self.sync_cool.saturating_sub(1);
        if confirmed {
            bump(&mut self.stats.live_confirmed);
            w.confirmed(n, p1, p2);
            self.f = n + 1;
            if rep.boundary {
                self.ended = true;
                bump(&mut self.stats.scenes_ended);
            }
        } else {
            if is_real {
                bump(&mut self.stats.live_unconfirmed_real);
            } else {
                bump(&mut self.stats.live_predicted);
            }
            if rep.boundary {
                self.hold = Some(n);
                bump(&mut self.stats.holds_set);
            }
        }
        self.note_ahead();
        Step::Ran {
            frame: n,
            real: is_real,
            confirmed,
        }
    }

    /// 画面の差し替えの後に呼ぶ。N = F なら状態をコピーし、Fを進められるなら進め直す。
    /// N = F でも毎フレームコピーする。次のフレームで相手の入力が届かなければこのコピーが巻き戻す先になる。
    pub fn post_present<W: Window>(&mut self, w: &mut W) -> After {
        if !self.rollback_mode() || self.ended || self.broken {
            return After::Nothing;
        }
        if self.n == self.f {
            if self.snap != Some(self.f) {
                w.save(self.f);
                self.snap = Some(self.f);
                bump(&mut self.stats.saves);
                return After::Saved;
            }
            return After::Nothing;
        }
        if self.can_catch_up() {
            let from = self.f;
            let (confirmed, predicted) = self.catch_up(w, false);
            return After::Resim {
                from,
                confirmed,
                predicted,
            };
        }
        After::Nothing
    }

    /// Fを進める。S_Fへ巻き戻す → 届いた分だけ本物の入力で更新する → コピーする → 元のNまで更新する。
    /// `at_input_point`: 入力の地点で待つ間に呼んだかどうか（数えるだけ）
    /// 戻り値: (確定した更新の数, その先の更新の数)
    fn catch_up<W: Window>(&mut self, w: &mut W, at_input_point: bool) -> (u32, u32) {
        let from = self.f;
        let target = self.remote_next.min(self.n);
        let old_n = self.n;
        bump(&mut self.stats.resims);
        if at_input_point {
            bump(&mut self.stats.stall_rewinds);
        }
        if self.snap != Some(from) {
            self.fault();
            return (0, 0);
        }
        // 予測の更新が立てた要求は巻き戻すと消える。本物の入力でも同じ要求が立てば場面の終わり。立たなければ続ける。
        let held = self.hold.take().is_some();
        w.resim_begin();
        w.restore(from);
        bump(&mut self.stats.restores);

        let mut confirmed_ticks = 0u32;
        let mut predicted_ticks = 0u32;

        let mut fr = from;
        while fr < target {
            let (Some(local), Some(remote)) = (self.local_word(fr), self.remote_real(fr)) else {
                self.fault();
                w.resim_end();
                return (confirmed_ticks, predicted_ticks);
            };
            if is_check_frame(fr) {
                self.emit_check(w, fr);
            }
            let (p1, p2) = by_seat(self.cfg.seat, local, remote);
            let rep = w.tick(Tick {
                frame: fr,
                p1,
                p2,
                kind: TickKind::Confirmed,
            });
            w.confirmed(fr, p1, p2);
            confirmed_ticks += 1;
            bump(&mut self.stats.resim_confirmed_ticks);
            fr += 1;
            self.f = fr;
            if rep.boundary {
                // 確定した状態で要求が立ったので場面の終わり。これより先の入力は次のマッチのもの。
                self.stats.discarded_ticks = self
                    .stats
                    .discarded_ticks
                    .saturating_add(old_n.saturating_sub(fr));
                self.n = fr;
                self.ended = true;
                bump(&mut self.stats.scenes_ended);
                if held {
                    bump(&mut self.stats.holds_ended);
                }
                w.resim_end();
                return (confirmed_ticks, predicted_ticks);
            }
        }
        w.save(target);
        self.snap = Some(target);
        bump(&mut self.stats.saves);

        let mut fr = target;
        while fr < old_n {
            let Some(local) = self.local_word(fr) else {
                self.fault();
                w.resim_end();
                return (confirmed_ticks, predicted_ticks);
            };
            let remote = self
                .remote_real(fr)
                .unwrap_or_else(|| self.predicted_word());
            let (p1, p2) = by_seat(self.cfg.seat, local, remote);
            let rep = w.tick(Tick {
                frame: fr,
                p1,
                p2,
                kind: TickKind::Predicted,
            });
            predicted_ticks += 1;
            bump(&mut self.stats.resim_predicted_ticks);
            fr += 1;
            if rep.boundary {
                // 予測の更新が要求を立てた。Nをここまで戻して確定するまで待つ。
                self.hold = Some(fr - 1);
                bump(&mut self.stats.holds_set);
                self.stats.discarded_ticks = self
                    .stats
                    .discarded_ticks
                    .saturating_add(old_n.saturating_sub(fr));
                self.n = fr;
                break;
            }
        }
        if held {
            if self.hold.is_some() {
                bump(&mut self.stats.holds_rearmed);
            } else {
                bump(&mut self.stats.holds_released);
            }
        }
        w.resim_end();
        self.note_ahead();
        (confirmed_ticks, predicted_ticks)
    }
}

#[cfg(test)]
mod tests {
    //! 小さな検査（中身の検査は`tests/rollback_sim.rs`）。
    use super::*;

    /// フレームの長さ（µs）。
    const T: i64 = 16_667;

    #[derive(Default)]
    struct Nop {
        ticks: Vec<Tick>,
        confirmed: Vec<(u32, u16, u16)>,
        saves: u32,
        restores: u32,
    }

    impl Window for Nop {
        fn save(&mut self, _frame: u32) {
            self.saves += 1;
        }
        fn restore(&mut self, _frame: u32) {
            self.restores += 1;
        }
        fn tick(&mut self, t: Tick) -> TickReport {
            self.ticks.push(t);
            TickReport::default()
        }
        fn check_values(&mut self) -> CheckValues {
            CheckValues::default()
        }
        fn confirmed(&mut self, frame: u32, p1: u16, p2: u16) {
            self.confirmed.push((frame, p1, p2));
        }
    }

    fn input_of(rb: &Rollback, base: u32, ack: u32, words: &[u16]) -> Input {
        let mut w = [0u16; MAX_WORDS];
        w[..words.len()].copy_from_slice(words);
        Input {
            seg: rb.seg(),
            ack,
            base,
            lat: None,
            stamp: crate::wire::Stamp::NONE,
            count: words.len() as u8,
            words: w,
        }
    }

    #[test]
    fn config_clamps_delay_and_ahead() {
        let c = Config::rollback(Seat::P1, 200, 0);
        assert_eq!((c.delay(), c.max_ahead()), (MAX_DELAY, MIN_AHEAD));
        let c = Config::rollback(Seat::P1, 1, 99);
        assert_eq!(c.max_ahead(), MAX_AHEAD);
        let c = Config::delay_mode(Seat::P2, 3);
        assert_eq!((c.mode(), c.delay(), c.max_ahead()), (Mode::Delay, 3, 0));
    }

    #[test]
    fn delay_mode_waits_for_the_remote_word() {
        let mut rb = Rollback::new(Config::delay_mode(Seat::P1, 1));
        let mut g = Nop::default();
        rb.capture(0x11).unwrap();
        assert!(matches!(
            rb.input_point(&mut g),
            Step::Ran {
                frame: 0,
                real: true,
                confirmed: true
            }
        ));
        rb.capture(0x12).unwrap();
        assert_eq!(rb.input_point(&mut g), Step::Wait(Wait::Ahead));
        assert_eq!(rb.post_present(&mut g), After::Nothing);
        assert_eq!((g.saves, g.restores), (0, 0));
        let inp = input_of(&rb, 1, 0, &[0x21]);
        assert!(matches!(rb.on_input(&inp), RecvOutcome::Accepted { .. }));
        assert!(matches!(
            rb.input_point(&mut g),
            Step::Ran {
                frame: 1,
                real: true,
                confirmed: true
            }
        ));
        assert_eq!(g.confirmed, vec![(0, 0, 0), (1, 0x11, 0x21)]);
    }

    #[test]
    fn rollback_predicts_then_resimulates_with_the_real_word() {
        let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 4));
        let mut g = Nop::default();
        rb.capture(0xA0).unwrap();
        assert!(matches!(
            rb.input_point(&mut g),
            Step::Ran {
                frame: 0,
                confirmed: true,
                ..
            }
        ));
        assert_eq!(rb.post_present(&mut g), After::Saved);
        rb.capture(0xA1).unwrap();
        assert!(matches!(
            rb.input_point(&mut g),
            Step::Ran {
                frame: 1,
                real: false,
                confirmed: false
            }
        ));
        assert_eq!((rb.frame(), rb.front()), (2, 1));
        let inp = input_of(&rb, 1, 0, &[0x77]);
        rb.on_input(&inp);
        let a = rb.post_present(&mut g);
        assert_eq!(
            a,
            After::Resim {
                from: 1,
                confirmed: 1,
                predicted: 0
            }
        );
        assert_eq!((rb.frame(), rb.front()), (2, 2));
        assert_eq!(g.confirmed, vec![(0, 0, 0), (1, 0xA0, 0x77)]);
    }

    #[test]
    fn sync_lead_sign_and_scale() {
        let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 16));
        let mut g = Nop::default();
        for i in 0..6u16 {
            rb.capture(i).unwrap();
            assert!(matches!(rb.input_point(&mut g), Step::Ran { .. }));
        }
        assert_eq!(rb.sync_lead(), None);
        // 相手は入力を3つ作り（top = 4）、自分の入力を2つ受け取っていた（ack = 3）。2L = 7 − 8 + 3 = 2。自分が1フレーム先。
        let bias = SYNC_BIAS as i32;
        let first = |two_l: i32| (two_l + bias) * SYNC_UNIT / SYNC_ALPHA / 2;
        let inp = input_of(&rb, 1, 3, &[1, 2, 3]);
        assert!(matches!(rb.on_input(&inp), RecvOutcome::Accepted { .. }));
        assert_eq!(rb.sync_lead(), Some(first(2)));
        assert!(matches!(rb.on_input(&inp), RecvOutcome::Accepted { .. }));
        assert_eq!(rb.sync_lead(), Some(first(2)));
        let st = rb.stats();
        assert_eq!(st.sync_samples, 1);
        assert_eq!(st.sync_lead_max, first(2));
        assert_eq!(st.sync_lead_min, st.sync_lead_max);
        assert_eq!(st.sync_lead_sum, i64::from(st.sync_lead_max));
        let inp2 = input_of(&rb, 1, 3, &[1, 2, 3, 4]);
        assert!(matches!(rb.on_input(&inp2), RecvOutcome::Accepted { .. }));
        let avg1 = (2 + bias) * SYNC_UNIT / SYNC_ALPHA;
        let avg2 = avg1 + (bias * SYNC_UNIT - avg1) / SYNC_ALPHA;
        assert_eq!(rb.sync_lead(), Some(avg2 / 2));
        let st = rb.stats();
        assert_eq!(st.sync_samples, 2);
        assert_eq!(
            (st.sync_lead_max, st.sync_lead_min),
            (avg1.max(avg2) / 2, avg1.min(avg2) / 2),
            "最大・最小が標本ごとの平均の値になっていない"
        );
        assert_eq!(st.sync_lead_sum, i64::from(avg1 / 2 + avg2 / 2));
        let inp3 = input_of(&rb, 1, 3, &[1, 2, 3, 4, 5, 6]);
        assert!(matches!(rb.on_input(&inp3), RecvOutcome::Accepted { .. }));
        let avg3 = avg2 + ((-4 + bias) * SYNC_UNIT - avg2) / SYNC_ALPHA;
        assert!(avg3 < avg1, "検査の前提: 3 つ目で平均が最初より下がる");
        let st = rb.stats();
        assert_eq!(st.sync_samples, 3);
        assert_eq!(
            (st.sync_lead_max, st.sync_lead_min),
            (avg2 / 2, avg3 / 2),
            "最小が 3 つ目の平均になっていない"
        );
        assert_eq!(st.sync_lead_sum, i64::from(avg1 / 2 + avg2 / 2 + avg3 / 2));
        // 相手が先: top = 9、ack = 1 → 2L = 7 − 18 + 1 = −10。
        let mut rb2 = Rollback::new(Config::rollback(Seat::P1, 1, 16));
        for i in 0..6u16 {
            rb2.capture(i).unwrap();
            rb2.input_point(&mut g);
        }
        let inp = input_of(&rb2, 1, 1, &[1, 2, 3, 4, 5, 6, 7, 8]);
        rb2.on_input(&inp);
        assert_eq!(rb2.sync_lead(), Some(first(-10)));
        let mut rb3 = Rollback::new(Config::rollback(Seat::P1, 1, 16).with_time_sync(false));
        rb3.capture(0).unwrap();
        rb3.on_input(&input_of(&rb3, 1, 1, &[1, 2, 3]));
        assert_eq!(rb3.sync_lead(), None);
    }

    #[test]
    fn sync_waits_once_per_frame_then_runs() {
        let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 16));
        let mut g = Nop::default();
        // 自分が4フレーム先（2L = 8）のサンプルを30個入れる。この並びはackが自分の入力の数を超えるのでINPUTでは作れない。`sync_sample`を直に呼ぶ。
        for i in 0..8u16 {
            rb.capture(i).unwrap();
            assert!(matches!(rb.input_point(&mut g), Step::Ran { .. }));
        }
        for k in 0..30u32 {
            let top = 2 + k;
            rb.sync_sample(top, 2 * top - 1);
        }
        assert!(
            rb.sync_lead().unwrap() >= SYNC_THRESHOLD / 2,
            "{:?}",
            rb.sync_lead()
        );
        rb.capture(9).unwrap();
        assert_eq!(rb.input_point(&mut g), Step::Wait(Wait::Sync));
        assert_eq!(rb.stats().waits_sync, 1);
        assert!(matches!(rb.input_point(&mut g), Step::Ran { .. }));
        assert_eq!(rb.stats().waits_sync, 1);
    }

    /// 自分が φ（µs）先にいるときに相手のINPUTごとに出る(wl, top, ack)の列を式から作る。dは両者のディレイ、Tは1フレームの長さ、w_ab・w_baは片道の時間（µs）。
    /// kを10から始めるのは後ろの側でもackがdより小さくならないようにするため。
    fn phase_series(d: i64, phi: i64, w_ab: i64, w_ba: i64, n: u32) -> Vec<(u32, u32, u32)> {
        let f1 = (phi + w_ba).div_euclid(T);
        let f2 = (phi - w_ab).div_euclid(T);
        (10..10 + i64::from(n))
            .map(|k| {
                (
                    (d + k + 1 + f1) as u32,
                    (d + k + 1) as u32,
                    (d + k + 1 + f2) as u32,
                )
            })
            .collect()
    }

    fn waits_for(d: u8, phi: i64, w_ab: i64, w_ba: i64) -> bool {
        let mut rb = Rollback::new(Config::rollback(Seat::P1, d, 8));
        for (wl, top, ack) in phase_series(i64::from(d), phi, w_ab, w_ba, 40) {
            rb.local_next = wl;
            rb.sync_sample(top, ack);
        }
        assert!(rb.sync_samples >= SYNC_MIN_SAMPLES);
        rb.sync_wait_now()
    }

    #[test]
    fn sync_waits_when_it_pays_for_each_d() {
        for (w_ab, w_ba) in [
            (7_000, 7_000),
            (5_000, 9_000),
            (9_000, 5_000),
            (3_000, 3_000),
        ] {
            for d in [0u8, 1, 2, 3] {
                let edge = if d == 0 { T + w_ab } else { T - w_ba };
                let (mut waited, mut kept) = (0, 0);
                for phi_ms in -40..=60i64 {
                    let phi = phi_ms * 1000;
                    // 境目の前後1 msは切り捨ての境でサンプルが混ざるので比べない。
                    if (phi - edge).abs() <= 1000 {
                        continue;
                    }
                    let want = phi > edge;
                    let got = waits_for(d, phi, w_ab, w_ba);
                    assert_eq!(
                        got, want,
                        "D {d} w_AB {w_ab} w_BA {w_ba} φ {phi_ms} ms: 待つ {got}・待つべき {want}"
                    );
                    if want {
                        waited += 1;
                    } else {
                        kept += 1;
                    }
                }
                // 待つ場合と待たない場合の両方を調べている。片方だけだといつも待つ実装やいつも待たない実装でも合格してしまう。
                assert!(waited >= 15 && kept >= 30, "D {d}: {waited} / {kept}");
            }
        }
    }

    #[test]
    fn sync_band_phi_waits_and_balanced_or_behind_do_not() {
        assert!(waits_for(1, 14_000, 7_000, 7_000), "帯の中で待たない");
        assert!(
            waits_for(1, 22_000, 7_000, 7_000),
            "帯の上の縁の近くで待たない"
        );
        assert!(!waits_for(1, 0, 7_000, 7_000), "釣り合いで待った");
        assert!(!waits_for(1, 5_000, 7_000, 7_000), "予測しない先で待った");
        assert!(!waits_for(1, -14_000, 7_000, 7_000), "後ろの側が待った");
        assert!(
            !waits_for(1, -30_000, 7_000, 7_000),
            "ずっと後ろの側が待った"
        );
        assert!(!waits_for(0, 14_000, 7_000, 7_000), "D 0 が帯の中で待った");
        assert!(waits_for(0, 30_000, 7_000, 7_000), "D 0 が遠い先で待たない");
        let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 8));
        let (wl, top, ack) = phase_series(1, 14_000, 7_000, 7_000, 1)[0];
        rb.local_next = wl;
        rb.sync_sample(top, ack);
        assert_eq!(rb.sync_avg, (1 + SYNC_BIAS as i32) * SYNC_UNIT / SYNC_ALPHA);
        let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 8));
        let (wl, top, ack) = phase_series(1, 0, 7_000, 7_000, 1)[0];
        rb.local_next = wl;
        rb.sync_sample(top, ack);
        assert_eq!(
            rb.sync_avg,
            (-1 + SYNC_BIAS as i32) * SYNC_UNIT / SYNC_ALPHA
        );
    }

    #[test]
    fn the_average_reaches_both_sides_of_the_threshold() {
        let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 8));
        let feed_x = |rb: &mut Rollback, x: i64, n: u32, top0: u32| {
            for k in 0..n {
                let top = top0 + k;
                rb.local_next = (x - SYNC_BIAS + i64::from(top)) as u32;
                rb.sync_sample(top, top);
            }
        };
        feed_x(&mut rb, 2, 200, 2);
        assert!(
            rb.sync_avg >= SYNC_THRESHOLD,
            "標本 2 で閾値に届かない {}",
            rb.sync_avg
        );
        feed_x(&mut rb, 1, 200, 202);
        assert!(
            rb.sync_avg < SYNC_THRESHOLD,
            "標本 1 でも閾値の上 {}",
            rb.sync_avg
        );
    }

    // ---- フレームの長さの調整 ----

    fn glide_rb(d: u8, avg: i32) -> Rollback {
        let mut rb = Rollback::new(Config::rollback(Seat::P2, d, 8));
        rb.sync_avg = avg;
        rb.sync_samples = SYNC_MIN_SAMPLES;
        rb
    }

    /// 上限と変化の幅の制限を外した設定。比例の式だけを見る。
    const FREE: GlideParams = GlideParams {
        gain_ppm: 8_000,
        max_ppm: 10_000,
        slew_ppm: i32::MAX / 2,
        dead: 0,
        stale_frames: 30,
        rtt_on_pct: 97,
        rtt_off_pct: 105,
    };

    #[test]
    fn glide_is_proportional_signed_and_clamped() {
        let ppm = |avg| glide_rb(1, avg).glide_ppm_with(&FREE, Some(10_000), 16_667);
        assert_eq!(ppm(0), 0);
        assert_eq!(ppm(SYNC_UNIT), 8_000, "先にいる側は伸ばす");
        assert_eq!(ppm(-SYNC_UNIT / 2), -4_000, "後ろの側は縮める");
        assert_eq!(ppm(5 * SYNC_UNIT), 10_000, "上限");
        assert_eq!(ppm(-5 * SYNC_UNIT), -10_000, "下限");
        let dead = GlideParams {
            dead: SYNC_UNIT / 2,
            ..FREE
        };
        let ppm_d = |avg| glide_rb(1, avg).glide_ppm_with(&dead, Some(10_000), 16_667);
        assert_eq!(ppm_d(SYNC_UNIT / 2), 0, "不感帯の端");
        assert_eq!(ppm_d(-SYNC_UNIT / 2), 0);
        assert_eq!(ppm_d(SYNC_UNIT), 4_000, "不感帯を越えた分だけ");
        assert_eq!(ppm_d(-SYNC_UNIT), -4_000);
        // 上限と変化の幅が負の値でも絶対値で使う。
        let neg = GlideParams {
            max_ppm: -10_000,
            slew_ppm: -(i32::MAX / 2),
            ..FREE
        };
        let ppm_n = |avg| glide_rb(1, avg).glide_ppm_with(&neg, Some(10_000), 16_667);
        assert_eq!(ppm_n(5 * SYNC_UNIT), 10_000, "負の上限は絶対値");
        assert_eq!(ppm_n(-SYNC_UNIT), -8_000);
    }

    #[test]
    fn glide_moves_at_most_slew_per_frame() {
        let mut rb = glide_rb(1, 5 * SYNC_UNIT);
        let p = GlideParams::DEFAULT;
        let up: Vec<i32> = (0..12)
            .map(|_| rb.glide_ppm_with(&p, Some(10_000), 16_667))
            .collect();
        let want: Vec<i32> = (1..=10)
            .map(|k| k * p.slew_ppm)
            .chain([10_000, 10_000])
            .collect();
        assert_eq!(up, want, "上限へ 1 枠 slew ずつ登る");
        rb.sync_avg = -5 * SYNC_UNIT;
        let down: Vec<i32> = (0..3)
            .map(|_| rb.glide_ppm_with(&p, Some(10_000), 16_667))
            .collect();
        assert_eq!(
            down,
            vec![
                10_000 - p.slew_ppm,
                10_000 - 2 * p.slew_ppm,
                10_000 - 3 * p.slew_ppm
            ],
            "符号が変わっても 1 枠 slew ずつ"
        );
    }

    #[test]
    fn glide_is_zero_when_it_must_not_move_the_grid() {
        let big = 5 * SYNC_UNIT;
        let zero = |mut rb: Rollback, rtt| rb.glide_ppm_with(&FREE, rtt, 16_667);
        assert_eq!(zero(glide_rb(1, big), Some(10_000)), 10_000);
        assert_eq!(zero(glide_rb(0, big), Some(10_000)), 0, "D 0");
        assert_eq!(zero(glide_rb(1, big), None), 0, "往復が未測定");
        let mut off = Rollback::new(Config::rollback(Seat::P2, 1, 8).with_time_sync(false));
        off.sync_avg = big;
        off.sync_samples = SYNC_MIN_SAMPLES;
        assert_eq!(zero(off, Some(10_000)), 0, "時刻合わせを切った");
        let mut few = glide_rb(1, big);
        few.sync_samples = SYNC_MIN_SAMPLES - 1;
        assert_eq!(zero(few, Some(10_000)), 0, "標本が足りない");
        let mut rb = glide_rb(1, big);
        for k in 1..=30 {
            assert_eq!(
                rb.glide_ppm_with(&FREE, Some(10_000), 16_667),
                10_000,
                "{k} 回目"
            );
        }
        assert_eq!(rb.glide_ppm_with(&FREE, Some(10_000), 16_667), 0, "31 回目");
        rb.sync_sample(50, 50);
        assert_eq!(rb.sync_idle, 0);
        let mut guest =
            Rollback::new(Config::rollback(Seat::P1, 1, 8).with_role(crate::lockstep::Role::Guest));
        guest.begin_seg(1);
        guest.sync_avg = big;
        guest.sync_samples = SYNC_MIN_SAMPLES;
        assert!(!guest.delay_known());
        assert_eq!(zero(guest, Some(10_000)), 0, "D 未定");
    }

    #[test]
    fn glide_rtt_gate_has_hysteresis_and_scales_with_d() {
        let big = 5 * SYNC_UNIT;
        let mut rb = glide_rb(1, big);
        let on = |rb: &mut Rollback, rtt_ms: u32| {
            rb.glide_ppm_with(&FREE, Some(rtt_ms * 1_000), 16_667) != 0
        };
        assert!(on(&mut rb, 32), "上限の中（32.3 ms まで）");
        assert!(on(&mut rb, 34), "寄せている間は 35.0 ms まで続ける");
        assert!(!on(&mut rb, 36), "戻りを越えたら止める");
        assert!(
            !on(&mut rb, 34),
            "止めた後は上限（32.3 ms）の中へ戻るまで寄せない"
        );
        assert!(!on(&mut rb, 33));
        assert!(on(&mut rb, 32), "上限の中へ戻れば寄せる");
        let mut d2 = glide_rb(2, big);
        assert!(on(&mut d2, 64), "D 2 は 64.6 ms まで");
        assert!(!on(&mut glide_rb(2, big), 66));
        assert!(!on(&mut glide_rb(1, big), 40), "D 1 の 40 ms は寄せない");
    }

    #[test]
    fn glide_gate_state_survives_a_seg_head_with_unknown_inputs() {
        let mut guest =
            Rollback::new(Config::rollback(Seat::P1, 1, 8).with_role(crate::lockstep::Role::Guest));
        let prime = |rb: &mut Rollback| {
            rb.sync_avg = 5 * SYNC_UNIT;
            rb.sync_samples = SYNC_MIN_SAMPLES;
        };
        prime(&mut guest);
        assert_ne!(guest.glide_ppm_with(&FREE, Some(32_000), 16_667), 0);
        assert!(guest.glide_on());
        guest.begin_seg(1);
        prime(&mut guest);
        assert!(!guest.delay_known());
        assert_eq!(guest.glide_ppm_with(&FREE, Some(34_000), 16_667), 0);
        assert_eq!(guest.glide_ppm_with(&FREE, None, 16_667), 0);
        assert!(guest.glide_on(), "状態を捨てた");
        // Dが決まった後の最初の判定は緩い方の上限（35 ms）で続く。
        guest.delay_known = true;
        assert_ne!(guest.glide_ppm_with(&FREE, Some(34_000), 16_667), 0);
        let mut d0 = glide_rb(0, 5 * SYNC_UNIT);
        assert_eq!(d0.glide_ppm_with(&FREE, Some(10_000), 16_667), 0);
        assert!(!d0.glide_on());
    }

    #[test]
    fn a_replaced_schedule_counts_as_cancelled_only_when_it_never_took_effect() {
        // 今のDは1。フレーム20から3にする予定がある。次に取るのはフレーム20。
        let at_boundary = || {
            let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 16));
            rb.capture_hi = 8;
            rb.adopt_schedule(20, 20, 3, false);
            rb.capture_hi = 20;
            rb
        };
        let log = |rb: &Rollback| -> Vec<(u32, u8, u8)> {
            let s = rb.stats();
            s.d_switch_log[..s.d_switches as usize]
                .iter()
                .map(|x| (x.frame, x.from, x.to))
                .collect()
        };
        // 新しい予定がもっと先なら前の予定はフレーム20〜31で使われる。
        let mut rb = at_boundary();
        rb.adopt_schedule(32, 32, 2, false);
        assert_eq!(
            (rb.delay_at(20), rb.delay_at(31), rb.delay_at(32)),
            (3, 3, 2)
        );
        assert_eq!(log(&rb), [(20, 1, 3), (32, 3, 2)]);
        assert_eq!(rb.stats().d_cancelled, 0);
        // フレーム20に届く前に置き換えた予定は使われない。
        let mut rb = at_boundary();
        rb.capture_hi = 19;
        rb.adopt_schedule(31, 31, 2, false);
        assert_eq!(
            (rb.delay_at(20), rb.delay_at(30), rb.delay_at(31)),
            (1, 1, 2)
        );
        assert_eq!(log(&rb), [(31, 1, 2)]);
        assert_eq!(rb.stats().d_cancelled, 1);
        // 新しい予定も同じフレーム20からなら前の予定は1フレームも使われない。
        let mut rb = at_boundary();
        rb.adopt_schedule(19, 20, 2, false);
        assert_eq!(rb.cur_delay(), 2);
        assert_eq!(log(&rb), [(20, 1, 2)]);
        assert_eq!(rb.stats().d_cancelled, 1);
        // 元のDに戻す予定なら変更そのものがなくなる。
        let mut rb = at_boundary();
        rb.adopt_schedule(19, 20, 1, false);
        assert_eq!(rb.cur_delay(), 1);
        assert_eq!(log(&rb), []);
        assert_eq!((rb.stats().d_cancelled, rb.sync_reset_at), (1, None));
    }

    #[test]
    fn time_sync_resets_at_the_switch_and_skips_until_both_cross_it() {
        let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 16));
        let mut g = Nop::default();
        let f_sw = 10 + SWITCH_LEAD;
        // 相手も同じ予定で変える（Dが1から3になるので空いた2フレームを埋める）。
        let mut step = |rb: &mut Rollback, f: u32| {
            let ack = rb.local_next;
            let w = 0x2000 | f as u16;
            let inp = if f < f_sw {
                input_of(rb, f + 1, ack, &[w])
            } else if f == f_sw {
                input_of(rb, f + 1, ack, &[w - 1, w - 1, w])
            } else {
                input_of(rb, f + 3, ack, &[w])
            };
            assert!(matches!(rb.on_input(&inp), RecvOutcome::Accepted { .. }));
            rb.capture(f as u16).unwrap();
            let st = rb.input_point(&mut g);
            assert!(matches!(st, Step::Ran { .. }), "f{f}: {st:?}");
            rb.post_present(&mut g);
        };
        for f in 0..10 {
            step(&mut rb, f);
        }
        assert_eq!(rb.sync_samples, 10);
        assert_eq!(rb.press_delay(3), DelayPress::Scheduled { frame: f_sw });
        for f in 10..f_sw {
            step(&mut rb, f);
        }
        assert_eq!(
            rb.sync_samples, 10,
            "予定を持った後に標本を取った・替える前に捨てた"
        );
        let peer_top_before = rb.peer_top;
        step(&mut rb, f_sw);
        assert_eq!(
            (rb.sync_samples, rb.sync_avg),
            (0, 0),
            "替えたフレームで捨てていない"
        );
        assert!(rb.peer_top > peer_top_before, "peer_top を止めた");
        step(&mut rb, f_sw + 1);
        assert_eq!(rb.sync_samples, 1, "越えた後に標本を取らない");
        // 両者が同じ予定で変えたのでずれない。Dの差が残ると2Lが3多く出て待ちに入る。
        for f in f_sw + 2..f_sw + 30 {
            step(&mut rb, f);
        }
        assert_eq!(rb.stats().waits_sync, 0);
        assert!(
            rb.sync_lead().is_some_and(|l| l.abs() < SYNC_UNIT / 2),
            "{:?}",
            rb.sync_lead()
        );
    }

    #[test]
    fn never_runs_more_than_r_ahead() {
        let mut rb = Rollback::new(Config::rollback(Seat::P1, 0, 3));
        let mut g = Nop::default();
        let mut ran = 0;
        for i in 0..10u16 {
            rb.capture(i).unwrap_or(());
            if matches!(rb.input_point(&mut g), Step::Ran { .. }) {
                ran += 1;
            }
            rb.post_present(&mut g);
            assert!(rb.frame() - rb.front() <= 3);
        }
        assert_eq!(ran, 3);
        assert_eq!(rb.stats().max_ahead_seen, 3);
    }
}
