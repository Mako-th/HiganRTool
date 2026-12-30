//! 観戦者の側。ホストから届く記録（`wire::Record`）を観戦者のゲームに1P・2Pの入力として渡す。
//! 対戦の`netplay::NetPlay`に当たる。対戦のセッション`Link`は作らず、ホストへJOINするだけ。
//!
//! 記録の流れ:
//! 1. 受信スレッド（`recv::WatchRecv`）: 復号・組み立て・ACK・JOINの再送・BYEをする。連続になった記録をリング（`feed::WatchFeed`。約1時間ぶん）に入れる
//! 2. ゲームのスレッド（`WatchPlay`）: リングの記録を1 tickに1つずつ使う
//!
//! 分けてあるのでゲームのスレッドが止まっていても受け続けられる。ホストの再送が増えたり、応答がないとみなされて外されたりしない。
//!
//! 段階（`phase`）:
//! - Unconnected: ホストへの接続を待つ
//! - Selecting: 選択の画面。記録の押下とワードを両サイドの入力として渡す
//! - Holding: 止める地点（マップが決まり、次の場面の要求がマッチになったtick）。両サイドの`Select`が揃うまで描画だけのフレームにする
//! - Loading: マッチの読み込み。入力は0を渡す
//! - Lockstep: マッチの中。`Frame`のワードを1P・2P・合成の3本に渡す
//! - Ended: 観戦が終わった
//!
//! 入力の地点の処理（`on_input`）は3つに分かれる: `tend`（受信スレッドの状態を見る）→ `esc_edge`（Escを読む）→ `dispatch`（段階ごとの処理）。
//! ゲーム内のメニュー（「ルームマッチ」の観戦）から始めたときは観戦者のセッションを後から組み込む（`script_win::install_placed`）。
//! メニューが画面6で入力を占有しているtickも`tend`は毎tick呼ぶ（`net_ui::watch_input`）。最初の`tend`が`WatchRecv`を受信スレッドへ渡すため。
//!
//! Esc: マッチの中では手元のゲームのポーズを開く。開けないときは重ね描きの一時停止にする（`spectate_watch/pause.rs`）。どこでも3秒長押しすると観戦をやめる。
//!
//! 観戦者の遅れ = ホストの送信（`spectate_host.rs`）＋ 片道 ＋ 余裕（`WatchConfig::margin_frames`）。対戦する2人には遅れを足さない。
//! 遅れて入った観戦者は選択の画面では押下のない記録を捨て（`catch_up_menus`）、マッチの中では早送りで追いつく（`spectate_watch/ff.rs`）。
//!
//! ゲームのスレッドでは確保しない。リング（`WatchPlay::try_new`）と`Watcher`（`WatchSlot::offer`）は観戦者のセッションを作るスレッドが確保する。
#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use higanr_core::check::{
    INPUT_DIGEST_INIT, OwnCheck, WatchChecks, WatchVerdict, check_from_input_digest,
    input_digest_push, is_watch_check_frame,
};
use higanr_core::handshake::Name;
use higanr_core::input_model::MATCH_SEND_MASK;
use higanr_core::input_model::keys::{ESC, Z};
use higanr_core::lockstep::RESEND_MS;
use higanr_core::menu_model::{
    APPLY_CLEAR_BITS, DECIDE_BITS, Outcome, SCREEN_CHARA, SCREEN_DIFFICULTY, TRANSITION_BITS,
    outcome_of, uses_align,
};
use higanr_core::net_menu::PeerStats;
use higanr_core::rtt_probe::elapsed;
use higanr_core::spectate::{AsmCounts, WatcherCounts};
use higanr_core::spectate_pace::Pace;
use higanr_core::wire::{ByeReason, CheckKind, Record, Seat, Select, Step, StepKind, WatchCheck};

use crate::net_select::{self, MenuView};
use crate::net_ui::{HudNames, WatchHudFacts};
use crate::net_watch::phase_code;
use crate::netplay::peer_wait::{self, ESC_HOLD_MS};
use crate::netplay::{
    Action, BadValue, EndPickRun, FrameRec, FrameTiming, Game, MENU_HOLD_LIMIT, Net, Phase,
    REQ_LEAVE_MATCH, REQ_REBUILD_MATCH, REQ_SAVE_AND_QUIT, SCENE_MATCH, StepLog, StepRec,
    drop_decides, feed3, write_plan_cursors,
};
use crate::scripted::SCENE_MENU;

mod feed;
mod ff;
mod pause;
mod recv;
mod slot;
mod status;
#[cfg(test)]
pub use feed::RelayCounts;
pub use feed::{WatchFeed, WatchUpnp};
use ff::FfState;
pub use ff::{
    FF_BUDGET_US, FF_ENTER_FRAMES, FF_EXIT_FRAMES, FfHost, FfStats, ReplayFfHost, run_display,
    run_replay_display,
};
use pause::LocalPause;
pub use pause::{ESC_HINT_KEEP_MS, PauseStats, WatchNotice};
pub use recv::{UpnpNews, WatchRecv};
#[cfg(test)]
pub(crate) use slot::Offered;
pub use slot::WatchSlot;
pub use status::WATCH_STATUS;
#[cfg(test)]
pub use status::{WatchStatus, end_code};

/// 余裕。マッチの1フレーム目を使う前に溜めておく記録の数。届くのが少し遅れても止まらないようにする。
pub const WATCH_MARGIN_FRAMES: u32 = 3;
/// 余裕が溜まるのを待つtickの上限。過ぎたら溜まっていなくても始める。
pub const START_HOLD_TICKS: u32 = 30;
/// ホストから何も届かない時間（ms）の上限。過ぎたらホストが終えたか外された後のJOINにも答えないとみなして観戦をやめる。
/// 溜めた記録を使っている間は続ける。やめるのは使い切ったときと記録を使わないままこの時間が過ぎたとき。
/// 長さはホストが応答のない観戦者を外す時間（`spectate::SILENT_MS`、10秒）の2倍。
pub const HOST_SILENT_END_MS: u32 = 20_000;
/// 止める地点で両サイドの`Select`を待つtickの上限。対戦する2人が互いを待つ上限（`peer_wait::LIMIT_MS`）に10秒を足した長さ（60 fps）。
/// 2人の片方がゲームを最小化して止まっても2人より先に観戦をやめない。
pub const HOLD_LIMIT_TICKS: u32 = (peer_wait::LIMIT_MS + 10_000) / 1000 * 60;
/// 先頭の`Step`と同じtickの`Menu`（次の記録）が届くのを待つtickの上限。過ぎたらワードは0として押下を渡す。
pub const PAIR_WAIT_TICKS: u32 = 6;
/// 選択の画面で使っていない記録がこの数を越えたら遅れて入った観戦者とみなして押下のない`Menu`を捨てる（`catch_up_menus`）。
/// 初めから見ている観戦者は越えない。普段は余裕の3前後で画面に入る演出が長くても6ほど。遅れて入ると数千になる。
pub const MENU_CATCHUP_ABOVE: u32 = 30;
/// 捨てた後に残す記録の数。余裕と同じ。
pub const MENU_CATCHUP_KEEP: u32 = WATCH_MARGIN_FRAMES;
/// 画面に出す遅れ（`hud_delay`）の最大値を取る期間（フレーム数）。
pub const HUD_DELAY_WINDOW: u32 = 30;
/// 記録が使えるようになってから使うまでの時間（µs）を数える区切り。`WatchStats::margin_hist`の6つの枠を分ける。
pub const MARGIN_BOUNDS_US: [u32; 5] = [8_000, 16_667, 33_333, 50_000, 100_000];
/// 検査で作るリングの枠の数。検査ごとに`FEED_LEN`の8.8 MBを確保しない。
#[cfg(test)]
const NEW_FEED_LEN: usize = 1 << 15;
#[cfg(not(test))]
const NEW_FEED_LEN: usize = feed::FEED_LEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchConfig {
    /// マッチの記録が届いていないフレームで待つ時間の上限（µs）。iniの`wait_budget_us`。
    pub wait_budget_us: u32,
    /// 余裕（`WATCH_MARGIN_FRAMES`）。
    pub margin_frames: u32,
    /// ゲームが選択の画面を持つかどうか。本物はtrue、検査の偽のゲームはfalse。
    /// trueなら次の2つをする:
    /// - 記録でマップが決まっていないのにマッチの場面へ移るとき（タイトルのデモなど）は止める地点に入らず`Local`にする
    /// - 接続する前は選択の画面の決定のキーを落とす
    pub require_net_selection: bool,
    /// 早送りの最大の速さ（1秒あたりの更新の数）。iniの`[spectate] ff_fps`。1表示の上限は`Pace`がこの値から決める。
    pub ff_fps: u32,
}

/// 観戦をやめた理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchEnd {
    /// ホストの記録が`End`で終わった（マッチの終わり・ホストの終了・ズレ検出・切断など）。接続した後に満員で断られたときも`Cancelled`でこれにする。
    HostEnded(ByeReason),
    /// 接続した後にホストから何も届かなくなった（`HOST_SILENT_END_MS`）。
    HostSilent,
    /// 使えるコードが期間内に貼られず、監視の処理が諦めた。
    GaveUp,
    /// 記録のSELECTの値が範囲の外だった。ゲームには1つも書かない。
    BadSelect(BadValue),
    /// 先頭の押下を`MENU_HOLD_LIMIT` tick渡せなかった。観戦者の画面がホストと合っていない。
    Stuck(Step),
    /// 止める地点で`Select`が`HOLD_LIMIT_TICKS` tick待っても揃わなかった。
    HoldTimeout,
    /// マッチの続きを再生できなくなった。外されてJOINし直したので記録がマッチの始まりへ飛んだか、マッチの途中に次の`Seg`が来た。
    Lost,
    /// 観戦者が自分でやめた。Escの3秒長押しか、ゲームのポーズの「タイトルへ戻る」。BYEは受信スレッドが次の周回で送る。
    Quit,
    /// 溜めた記録がリングの上限（`FEED_LEN`、約1時間）に達した。
    BufferFull,
    /// 受信スレッドの観戦者の処理がパニックして止まった。受信スレッドは動いている。
    Broken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WatchStats {
    pub ticks: u64,
    pub played: u64,
    /// 入力に0を渡したtick。止める地点・読み込み・再戦の切替・マッチを出るtick。
    pub zero_ticks: u64,
    /// マッチの記録が届かず描画だけのフレームにした回数と続いた最長の長さ。
    pub stalls: u64,
    pub max_stall_run: u32,
    /// 止まった後に記録が溜まり直すのを待った描画だけのフレーム（`spectate_pace::Pace::may_play`）。
    pub refill_ticks: u64,
    /// マッチの1フレーム目の前に余裕が溜まるのを待った描画だけのフレーム。
    pub start_hold_ticks: u64,
    /// 止める地点で`Select`を待った描画だけのフレーム。
    pub hold_frames: u64,
    /// 選択の画面で記録をゲームに渡したフレーム。`Menu`のフレームと押下を渡したフレーム。
    pub menu_frames: u64,
    pub menu_applied: u32,
    /// 先頭の押下をゲームが読まないので持ち越したフレーム（画面に入る演出の間）。
    pub menu_held: u64,
    /// 画面7から画面8へ自分で進むために押した決定の数（`walk_to_chara`）。
    pub menu_walked: u32,
    /// 選択の画面で追いつくために捨てた`Menu`の数（`catch_up_menus`）。
    pub menu_skipped: u64,
    pub menu_align_miss: u32,
    pub menu_portrait_called: u32,
    pub menu_portrait_refused: u32,
    /// 接続する前に選択の画面で落とした決定の数（押した瞬間を数える）。
    pub pre_join_decides: u32,
    pub segs: u32,
    pub matches_started: u32,
    pub selects: u32,
    /// 使えずに捨てた`Frame`の数。選択の画面の先頭に来たもの（選択の記録のないマッチ）と止める地点で`Select`が揃う前に来たもの。
    pub orphan_frames: u64,
    pub names: u32,
    /// 受けた対戦の状態の記録（`Record::Stats`）の数。ホストがマッチの間約1秒ごとに送る。
    pub peer_stats: u32,
    /// 止める地点・マッチの中・選択の画面でそこに来るはずのない種類だったので捨てた記録の数。
    pub stray_records: u64,
    /// 使った`Frame`の番号が直前の続きでなかった回数。0のはず。
    pub frame_gaps: u64,
    pub charge_write_failures: u32,
    /// 記録でマップが決まっていないのにマッチの場面へ移ったtick（タイトルのデモなど）。
    pub local_scene2: u32,
    /// 記録が使えるようになってから使うまでの時間の分布・最大・合計。区切りは`MARGIN_BOUNDS_US`。
    pub margin_hist: [u64; 6],
    pub margin_max_us: u32,
    pub margin_sum_us: u64,
    /// 使う直前に溜まっていた記録の数の最大。追いつくまでの遅れの目安。
    pub backlog_max: u32,
    /// 記録を使い始めた後にホストの記録の番号が飛んだ回数（`Assembler`のreset）。最初の1回は数えない。
    pub jumps: u32,
    /// 接続するまでの時間（ms）。コードを受け取ってから最初のSTREAMを受けるまで。
    pub join_wait_ms: Option<u32>,
    pub ff: FfStats,
    pub pause: PauseStats,
    /// 照合の結果。ホストの記録（`Record::Check`）と自分の値が合った数・ずれた数・最初のずれ（値の作り方, ホストの値, 自分の値）。
    pub checks_matched: u32,
    pub checks_mismatched: u32,
    pub first_mismatch: Option<(CheckKind, WatchCheck, WatchCheck)>,
}

fn ms(us: u64) -> u32 {
    (us / 1_000) as u32
}

pub struct WatchPlay {
    cfg: WatchConfig,
    slot: Arc<WatchSlot>,
    feed: Arc<WatchFeed>,
    /// 受信スレッドへまだ渡していない受け取り。最初の`tend`が`Net::watch_install`で渡す。
    recv: Option<WatchRecv>,
    phase: Phase,
    end: Option<WatchEnd>,
    bye: Option<ByeReason>,
    /// 接続した後にEscを離しているのを1度見たかどうか。押したまま接続したときは離すまで押下に数えない。
    esc_armed: bool,
    /// 前のtickにEscが押されていたかどうか。押した瞬間を取るのに使う。
    esc_held: bool,
    /// Escを押し始めた時刻（ms）。離したら`None`。`ESC_HOLD_MS`押し続けたら観戦をやめる。
    esc_since_ms: Option<u32>,
    /// Escを離した時刻（ms）。マッチの外の案内をこの後`ESC_HINT_KEEP_MS`残す。
    esc_released_ms: Option<u32>,
    /// マッチの中の一時停止の状態。ゲームのポーズか重ね描きの一時停止。
    pause: LocalPause,
    /// このマッチでゲームのポーズが予想どおりに動かなかったかどうか（開かなかった・閉じるtickが外れた）。trueならマッチの残りは重ね描きの一時停止だけを使う。
    pause_broken: bool,
    /// 今のマッチで最後に使った`Frame`のワード（1P, 2P）。
    last_words: (u16, u16),
    /// マッチの終わりの選択。対戦する2人と同じステートマシンを記録のワードで進める。
    end_pick: EndPickRun,
    /// マッチの中で観戦を終えた後、場面がマッチを出るまでの間かどうか。
    /// この間は合成の入力`[2]`だけをこのツールが作り、手元のキーボードで試合が進まないようにする（`leaving_tick`）。
    leaving: bool,
    /// `leaving`の間にキーを1 tickおきに押すためのフラグ。押した瞬間を作るため。
    leave_pulse: bool,
    /// 照合の相手待ちの値（`checks`）とマッチのフレーム0からの入力のダイジェスト。
    checks: WatchChecks,
    check_digest: u64,
    /// 最後に読んだ`Check`の記録がリングのどの位置にあったか（`WatchFeed::read_pos`）。ずれを受信スレッドへ渡すときにどの親が運んだ記録かを見分けるのに使う。
    check_pos: u32,
    /// このマッチの照合のずれを受信スレッドへ渡したかどうか。渡すのは最初の1つだけ。後のずれは同じずれの続き。
    seg_mismatched: bool,
    // ---- 記録の先読み。`Step`と同じtickの`Menu`を見るために先頭の2つを持つ。1つ目の値は記録が使えるようになった時刻（µsの下位32 bit） ----
    look: [Option<(u32, Record)>; 2],
    popped_any: bool,
    /// 記録を使い始めた後に記録の番号が飛んだかどうか。次の`watch_link`で`Lost`にする。
    lost_pending: bool,
    /// 今のtickの時刻（ms。`watch_link`が書く）と前に見た時刻。
    now_ms: u32,
    seen_tick_ms: Option<u32>,
    /// 最後に記録を使った時刻（ms）。最初の値は接続したとき。
    used_ms: Option<u32>,
    /// 今のマッチの番号（最後に使った`Seg`の値）。
    seg: Option<u16>,
    /// 1P・2Pの名前（`Name`の記録）。接続の間は変わらないのでマッチが替わっても残す。
    names: [Option<Name>; 2],
    /// 今のマッチで受けた名前。両サイド揃ったら`names`へコピーして固定し、次の`Seg`で空に戻す。
    /// ホストが名前を送り直し続けてもリプレイの保存先のフォルダ（`<1P> vs <2P>`）がマッチごとに1つに決まる。
    seg_names: [Option<Name>; 2],
    names_locked: bool,
    /// 対戦する2人の間の状態（往復の時間・ディレイ・rollback）の最新の値。`Stats`の記録を受けるまでは`None`。マッチの始まりで捨てる。
    peer_stats: Option<PeerStats>,
    /// 次に来るはずの`Frame`の番号。
    expect_frame: u32,
    // ---- 選択 ----
    menu_active: bool,
    aligned: Option<u8>,
    map_decided: bool,
    /// 今のマッチのマップが「解放済みからランダム」で決まったかどうか。trueなら再戦のたびに2人と同じマップを選び直す。
    random_map: bool,
    hold_run: u32,
    /// 先頭の`Step`と同じtickの`Menu`を待ったtickの数。
    pair_wait: u32,
    /// 今のマッチでゲームに渡した押下の数。0のまま画面8の押下が来たら観戦者は難易度の画面（7）にいて遅れて入った（`walk_to_chara`）。
    seg_steps: u32,
    /// 次の選択を待っているかどうか。選択の記録のないマッチの`Frame`が来たらtrueにして`Frame`を捨てる。選択の記録を1つ使えばfalse。
    awaiting_select: bool,
    pre_join_decide_held: bool,
    steps: StepLog,
    sel: [Option<Select>; 2],
    written: Option<[Select; 2]>,
    charge: [u8; 2],
    // ---- マッチ ----
    /// 今のマッチの1フレーム目を使ったかどうか。
    started: bool,
    start_hold: u32,
    stall_run: u32,
    timing: FrameTiming,
    stats: WatchStats,
    ff: FfState,
    /// 早送りの速さと止まった後に溜め直す数を決める。
    pace: Pace,
    /// 前の表示の始まりの`WatchFeed::timed_written`。今の値との差がその表示の間に使えるようになった記録の数。
    seen_written: u32,
    /// 画面の通信の状態の行に出す遅れ。使う直前に溜まっていた記録の数を直近`HUD_DELAY_WINDOW`フレームで見た最大。
    /// 数字がちらつかないように増えるときはすぐ変え、減るときは期間の終わりにだけ変える。
    hud_delay: u32,
    /// 今の期間の最大と期間の中で使ったフレームの数。
    hud_win_max: u32,
    hud_win_n: u32,
    /// 「リプレイを保存して終了」（今の場面2・次の要求6）でマッチを出たかどうか。`take_save_quit`が1回だけ取り出す。
    save_quit: bool,
    /// 観戦が終わった後の前のtickに「今2・次6」だったかどうか。続いている間に何度も`save_quit`を立てないようにする。
    ended_save_seen: bool,
    /// 検査だけ: 使える記録の数をこの値にする。溜まった状態を通信なしで作る。
    #[cfg(test)]
    test_backlog: Option<u32>,
}

impl WatchPlay {
    /// 作る。リング（`FEED_LEN`枠）を確保するので観戦者のセッションを作るスレッドで呼ぶ。
    pub fn try_new(slot: Arc<WatchSlot>, cfg: WatchConfig) -> Result<Self, String> {
        Self::try_with_feed_len(slot, cfg, NEW_FEED_LEN)
    }

    #[cfg(test)]
    pub fn new(slot: Arc<WatchSlot>, cfg: WatchConfig) -> Self {
        Self::try_new(slot, cfg).expect("検査の大きさなら確保できる")
    }

    #[cfg(test)]
    pub fn with_feed_len(slot: Arc<WatchSlot>, cfg: WatchConfig, len: usize) -> Self {
        Self::try_with_feed_len(slot, cfg, len).expect("検査の大きさなら確保できる")
    }

    /// リングの枠の数を指定して作る。確保できなければ理由の文を返す。
    pub(crate) fn try_with_feed_len(
        slot: Arc<WatchSlot>,
        cfg: WatchConfig,
        len: usize,
    ) -> Result<Self, String> {
        let feed =
            Arc::new(WatchFeed::try_with_len(len).ok_or_else(|| {
                format!("観戦者の受け渡しのリングバッファ（{len} 記録）の確保不能")
            })?);
        let recv = WatchRecv::new(Arc::clone(&slot), Arc::clone(&feed), cfg.ff_fps);
        Ok(WatchPlay {
            cfg,
            slot,
            feed,
            recv: Some(recv),
            phase: Phase::Unconnected,
            end: None,
            bye: None,
            esc_armed: false,
            esc_held: false,
            esc_since_ms: None,
            esc_released_ms: None,
            pause: LocalPause::Off,
            pause_broken: false,
            last_words: (0, 0),
            end_pick: EndPickRun::default(),
            leaving: false,
            leave_pulse: false,
            checks: WatchChecks::default(),
            check_digest: INPUT_DIGEST_INIT,
            check_pos: 0,
            seg_mismatched: false,
            look: [None; 2],
            popped_any: false,
            lost_pending: false,
            now_ms: 0,
            seen_tick_ms: None,
            used_ms: None,
            seg: None,
            names: [None; 2],
            seg_names: [None; 2],
            names_locked: false,
            peer_stats: None,
            expect_frame: 0,
            menu_active: false,
            aligned: None,
            map_decided: false,
            random_map: false,
            hold_run: 0,
            pair_wait: 0,
            seg_steps: 0,
            awaiting_select: false,
            pre_join_decide_held: false,
            steps: StepLog::new(),
            sel: [None; 2],
            written: None,
            charge: [0; 2],
            started: false,
            start_hold: 0,
            stall_run: 0,
            timing: FrameTiming::default(),
            stats: WatchStats::default(),
            ff: FfState::default(),
            pace: Pace::with_fps(cfg.ff_fps),
            seen_written: 0,
            hud_delay: 0,
            hud_win_max: 0,
            hud_win_n: 0,
            save_quit: false,
            ended_save_seen: false,
            #[cfg(test)]
            test_backlog: None,
        })
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn end(&self) -> Option<WatchEnd> {
        self.end
    }

    pub fn menu_screen(&self) -> Option<u8> {
        self.aligned
    }

    /// 次のキャラ選択まで何も映せないかどうか。ホストが選択から始まるマッチまで遡れなかったとき。画面に`T_SPECTATE_NEXT_SELECT`を出す。
    pub fn awaiting_select(&self) -> bool {
        self.phase == Phase::Selecting && self.awaiting_select
    }

    pub fn stats(&self) -> WatchStats {
        self.stats
    }

    pub fn step_log(&self) -> &StepLog {
        &self.steps
    }

    /// 最後にゲームへ書いた両サイドのSELECT（検査用）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn written(&self) -> Option<[Select; 2]> {
        self.written
    }

    pub fn last_timing(&self) -> FrameTiming {
        self.timing
    }

    pub fn watcher_counts(&self) -> Option<WatcherCounts> {
        self.feed.counts()
    }

    pub fn assembler_counts(&self) -> Option<AsmCounts> {
        self.feed.asm_counts()
    }

    #[cfg(test)]
    pub fn relay_counts(&self) -> Option<RelayCounts> {
        self.feed.relay_counts()
    }

    pub fn is_joined(&self) -> bool {
        self.feed.is_joined()
    }

    pub fn host_addr(&self) -> Option<std::net::SocketAddr> {
        self.feed.host_addr()
    }

    pub fn feed(&self) -> &Arc<WatchFeed> {
        &self.feed
    }

    /// 検査だけ: まだ受信スレッドへ渡していない受け取り。
    #[cfg(test)]
    pub(crate) fn recv_for_test(&mut self) -> Option<&mut WatchRecv> {
        self.recv.as_mut()
    }

    // ---- 記録の先読み ----

    /// リングから記録を1つ取り出す。
    /// 名前・対戦の状態・照合は1 tickを使わない記録なのでここで処理して返さない。
    /// 記録を使い始めた後に番号が飛んでいたら飛んだ先は取り出さず`lost_pending`をtrueにする。
    fn watcher_pop(&mut self) -> Option<(u32, Record)> {
        loop {
            if self.lost_pending {
                return None;
            }
            let e = self.feed.peek()?;
            if e.jump && self.popped_any {
                self.lost_pending = true;
                return None;
            }
            let pos = self.feed.read_pos();
            self.feed.advance();
            self.popped_any = true;
            self.mark_used();
            match e.rec {
                Record::Name { seat, len, bytes } => self.take_name(seat, len, &bytes),
                Record::Stats {
                    ping_ms,
                    latency,
                    rollback,
                } => {
                    self.peer_stats = Some(PeerStats::from_record(ping_ms, latency, rollback));
                    self.stats.peer_stats = self.stats.peer_stats.saturating_add(1);
                }
                Record::Check { kind, check } => {
                    self.check_pos = pos;
                    if let Some(v) = self.checks.on_host(kind, check) {
                        self.count_check(v);
                    }
                }
                rec => {
                    if matches!(rec, Record::Seg { .. }) {
                        self.seg_names = [None; 2];
                        self.names_locked = false;
                    }
                    return Some((e.t_us, rec));
                }
            }
        }
    }

    fn mark_used(&mut self) {
        self.used_ms = Some(self.now_ms);
    }

    fn count_check(&mut self, v: WatchVerdict) {
        let s = &mut self.stats;
        match v {
            WatchVerdict::Match { .. } => s.checks_matched = s.checks_matched.saturating_add(1),
            WatchVerdict::Mismatch { kind, host, own } => {
                s.checks_mismatched = s.checks_mismatched.saturating_add(1);
                s.first_mismatch.get_or_insert((kind, host, own));
                // 比べたホストの値は最後に読んだ`Check`なので位置は`check_pos`でよい（`WatchChecks`は1つしか持たない）。
                if !self.seg_mismatched {
                    self.seg_mismatched = true;
                    self.feed
                        .request_mismatch(self.check_pos, self.pause_broken);
                }
            }
        }
    }

    /// 照合する自分の値を作ってホストの記録と比べる。このフレームの入力をゲームに渡す前に呼ぶ。
    /// ダイジェストは毎フレーム進める。ゲームの値を読むのは約1秒に1回（`is_watch_check_frame`）。
    fn own_check<G: Game>(&mut self, game: &mut G, frame: u32, p1: u16, p2: u16) {
        if frame == 0 {
            self.check_digest = INPUT_DIGEST_INIT;
        }
        self.check_digest = input_digest_push(self.check_digest, p1, p2);
        if !is_watch_check_frame(frame) {
            return;
        }
        let (rng_state, rng_count, life_1p, life_2p) = game.check_values();
        let own = OwnCheck {
            game: WatchCheck {
                frame,
                rng_state,
                rng_count,
                life_1p,
                life_2p,
            },
            digest: WatchCheck::from(&check_from_input_digest(0, frame, self.check_digest)),
        };
        if let Some(v) = self.checks.on_own(own) {
            self.count_check(v);
        }
    }

    /// 最後に記録を使ってからの時間（ms）。接続する前は0。
    fn unused_ms(&self) -> u32 {
        self.used_ms.map_or(0, |t| elapsed(self.now_ms, t))
    }

    /// 名前の記録を1つ受ける。長さとUTF-8は`decode`が検証してある。それでも読めなければ空の名前にする。
    fn take_name(&mut self, seat: Seat, len: u8, bytes: &[u8; higanr_core::wire::NAME_MAX]) {
        let text = bytes
            .get(..usize::from(len))
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("");
        let i = match seat {
            Seat::P1 => 0,
            Seat::P2 => 1,
        };
        self.stats.names = self.stats.names.saturating_add(1);
        if self.names_locked {
            return;
        }
        if let Some(slot) = self.seg_names.get_mut(i) {
            *slot = Some(Name::new(text));
        }
        if self.seg_names.iter().all(Option::is_some) {
            self.names = self.seg_names;
            self.names_locked = true;
        }
    }

    #[cfg(test)]
    pub(crate) fn set_names_for_test(&mut self, p1: &str, p2: &str) {
        self.names = [Some(Name::new(p1)), Some(Name::new(p2))];
    }

    #[cfg(test)]
    pub(crate) fn set_peer_stats_for_test(&mut self, s: Option<PeerStats>) {
        self.peer_stats = s;
    }

    #[cfg(test)]
    pub(crate) fn peer_stats_for_test(&self) -> Option<PeerStats> {
        self.peer_stats
    }

    /// 検査だけ: 受信スレッドを通さずにリングへ記録を1つ書く。
    #[cfg(test)]
    pub(crate) fn push_for_test(&self, rec: &Record) -> bool {
        self.feed.push(rec, false, 0)
    }

    #[cfg(test)]
    pub(crate) fn begin_seg_for_test(&mut self, seg: u16) {
        self.begin_seg(seg);
    }

    pub fn names(&self) -> Option<[Name; 2]> {
        match self.names {
            [Some(a), Some(b)] => Some([a, b]),
            _ => None,
        }
    }

    /// マッチ中の画面に出す値。マッチの中（`Phase::Lockstep`）でなければ`None`。名前は両サイドの記録を受けるまで`None`。
    /// ゲームのスレッドが毎tick呼ぶ。確保しない。
    pub(crate) fn hud_facts(&self) -> Option<WatchHudFacts> {
        if self.phase != Phase::Lockstep {
            return None;
        }
        Some(WatchHudFacts {
            names: self.names().map(|[p1, p2]| HudNames { p1, p2 }),
            stats: self.peer_stats,
            delay_frames: self.hud_delay,
            fast_forward: self.stats.ff.active,
        })
    }

    fn refill(&mut self) {
        if self.look[0].is_none() {
            self.look[0] = self.watcher_pop();
        }
        if self.look[0].is_some() && self.look[1].is_none() {
            self.look[1] = self.watcher_pop();
        }
    }

    fn head(&self) -> Option<Record> {
        self.look[0].map(|(_, r)| r)
    }

    fn second(&self) -> Option<Record> {
        self.look[1].map(|(_, r)| r)
    }

    fn pop(&mut self) -> Option<(u32, Record)> {
        let r = self.look[0].take();
        self.look[0] = self.look[1].take();
        r
    }

    fn available(&self) -> u32 {
        #[cfg(test)]
        if let Some(n) = self.test_backlog {
            return n;
        }
        let held = self.look.iter().flatten().count() as u32;
        held.saturating_add(self.feed.timed_len())
    }

    /// 観戦を終える。BYEは頼むだけで受信スレッドが次の周回でホストへ送る（ホストのアドレスが分かっているとき）。受けたホストは観戦者の枠を空ける。
    fn finish(&mut self, end: WatchEnd) {
        if self.phase == Phase::Ended {
            return;
        }
        // ポーズや一時停止の間に終わったらその後の手元のキーボードで試合を進めない。
        if self.phase == Phase::Lockstep && self.pause != LocalPause::Off {
            self.leaving = true;
        }
        self.phase = Phase::Ended;
        self.end = Some(end);
        self.bye = match end {
            WatchEnd::HostEnded(_) => Some(ByeReason::Finished),
            WatchEnd::BadSelect(_)
            | WatchEnd::Stuck(_)
            | WatchEnd::HoldTimeout
            | WatchEnd::Lost
            | WatchEnd::Quit
            | WatchEnd::BufferFull => Some(ByeReason::Cancelled),
            // BYEは送らない。ホストからの応答がないか、受け取りが止まっているのでホストの側が応答なしとして外す。
            WatchEnd::HostSilent | WatchEnd::GaveUp | WatchEnd::Broken => None,
        };
        self.feed.end(self.bye);
        if end == WatchEnd::BufferFull {
            self.slot.mark_buffer_full();
        }
        self.slot.mark_done();
    }

    /// Escを読む。1 tickに1回呼ぶ。戻り値: 接続している間に自分のEscを押した瞬間かどうか。
    /// - `ESC_HOLD_MS`押し続けたらどこでも観戦をやめる（`quit_by_hold`）
    /// - 押したまま接続したときは1度離すまで押下にも長押しにも数えない（`peer_wait`と同じ）
    /// - 早送りの余分な更新の中では読んだ値を使わない。次の表示の普段の更新で読む
    ///
    /// `Game::peek_local_input`は台本を1 tick進めるので早送りの間も呼んでから値を捨てる。
    fn esc_went_down<G: Game>(&mut self, game: &mut G) -> bool {
        if matches!(self.phase, Phase::Unconnected | Phase::Ended) {
            return false;
        }
        let down = game.peek_local_input() & ESC != 0;
        if self.ff_in_extra() {
            return false;
        }
        if !down {
            if self.esc_held {
                self.esc_released_ms = Some(self.now_ms);
            }
            self.esc_armed = true;
            self.esc_held = false;
            self.esc_since_ms = None;
            return false;
        }
        if !self.esc_armed {
            return false;
        }
        let edge = !self.esc_held;
        self.esc_held = true;
        self.esc_released_ms = None;
        if edge && self.phase != Phase::Lockstep {
            self.stats.pause.esc_outside = self.stats.pause.esc_outside.saturating_add(1);
        }
        let since = *self.esc_since_ms.get_or_insert(self.now_ms);
        if elapsed(self.now_ms, since) >= ESC_HOLD_MS {
            self.quit_by_hold();
            return false;
        }
        edge
    }

    /// Escの長押しで観戦をやめる。マッチの中なら場面がマッチを出るまで`leaving`にしてゲームをタイトルへ戻す。
    fn quit_by_hold(&mut self) {
        if self.phase == Phase::Lockstep {
            self.leaving = true;
        }
        self.quit_by_esc();
    }

    /// 受信スレッドの状態を見て段階を進める。接続・ホストからの応答なし・満員・記録の飛び・リングの満杯・受け取りの停止を扱う。
    fn watch_link<N: Net>(&mut self, net: &mut N) {
        if self.phase == Phase::Ended {
            return;
        }
        let now = ms(net.now_us());
        // ゲームのスレッドが長く止まっていたtickでは止まっていた時間を「記録を使わなかった時間」に数えない。
        if self
            .seen_tick_ms
            .is_some_and(|t| now.wrapping_sub(t) >= HOST_SILENT_END_MS)
            && self.used_ms.is_some()
        {
            self.used_ms = Some(now);
        }
        self.seen_tick_ms = Some(now);
        self.now_ms = now;
        if self.feed.is_broken() {
            self.finish(WatchEnd::Broken);
            return;
        }
        if self.feed.is_full() {
            self.finish(WatchEnd::BufferFull);
            return;
        }
        let joined = self.feed.is_joined();
        // 監視の処理が諦めたらコードを受け取った後でも接続する前なら終える。接続した後は`gave_up`を見ない。
        if self.phase == Phase::Unconnected && self.slot.gave_up() && !joined {
            self.finish(WatchEnd::GaveUp);
            return;
        }
        if self.phase == Phase::Unconnected {
            if joined {
                self.phase = Phase::Selecting;
                self.stats.join_wait_ms = self.feed.join_wait_ms();
                self.mark_used();
            }
        } else if self
            .feed
            .silent_ms(now)
            .is_some_and(|s| s >= HOST_SILENT_END_MS)
            && (self.available() == 0 || self.unused_ms() >= HOST_SILENT_END_MS)
        {
            // 溜めた記録を使っている間は続ける。使い切ったか、記録を使わない画面（タイトルなど）に留まっているなら終える。
            self.finish(WatchEnd::HostSilent);
            return;
        } else if self.feed.is_refused()
            && (self.available() == 0 || self.unused_ms() >= HOST_SILENT_END_MS)
        {
            // 中継役が落ちて元のホストへ戻ったが、満員で断られた。もう何も届かないので溜めた記録を使い切ってから終える。
            self.slot.mark_refused_full();
            self.finish(WatchEnd::HostEnded(ByeReason::Cancelled));
            return;
        }
        if self.lost_pending {
            self.stats.jumps = self.stats.jumps.saturating_add(1);
            self.look = [None; 2];
            self.finish(WatchEnd::Lost);
        }
    }

    // ---- 入力の地点 ----

    pub fn on_input<G: Game, N: Net>(&mut self, game: &mut G, net: &mut N) -> Action {
        self.tend(net);
        let esc = self.esc_edge(game);
        self.dispatch(game, net, esc)
    }

    /// tickの始まりに呼ぶ。受信スレッドの状態を見る。
    /// 最初の1回は`WatchRecv`を受信スレッドへ渡す（`Net::watch_install`）。ロックを取れなければ次のtickにまた試す。
    /// ゲーム内のメニューが画面6で入力を占有するtickもほかの処理より先に毎tick呼ぶ。確保も待ちもしない。
    pub fn tend<N: Net>(&mut self, net: &mut N) {
        self.stats.ticks = self.stats.ticks.saturating_add(1);
        if let Some(r) = self.recv.take()
            && let Err(r) = net.watch_install(r)
        {
            self.recv = Some(r);
        }
        self.watch_link(net);
    }

    /// 接続している間に自分のEscを押した瞬間かどうか。1 tickに1回だけ呼ぶ。中で台本が1 tick進むため。
    /// メニューが入力を占有するtickではメニューが台本のワードを読む（`menu_words`）前に呼ぶ。後で呼ぶと台本が二重に進む。
    pub fn esc_edge<G: Game>(&mut self, game: &mut G) -> bool {
        self.esc_went_down(game)
    }

    /// 自分で観戦をやめる。段階を`Ended`にし、BYEを受信スレッドに頼む。
    pub fn quit_by_esc(&mut self) {
        self.finish(WatchEnd::Quit);
    }

    /// 左上の1行に出す知らせ。重ね描きの一時停止・長押しの案内・次のキャラ選択から映ることの順に優先する。
    /// 長押しの案内はマッチの外でEscを押している間と離してから`ESC_HINT_KEEP_MS`の間に出す。
    pub fn notice(&self) -> Option<WatchNotice> {
        if self.phase == Phase::Ended {
            return None;
        }
        if self.phase == Phase::Lockstep {
            return (self.pause == LocalPause::Overlay).then_some(WatchNotice::Paused);
        }
        let released = self
            .esc_released_ms
            .is_some_and(|t| elapsed(self.now_ms, t) < ESC_HINT_KEEP_MS);
        if self.esc_held || released {
            return Some(WatchNotice::EscHold);
        }
        self.awaiting_select().then_some(WatchNotice::NextSelect)
    }

    pub fn is_ended(&self) -> bool {
        self.phase == Phase::Ended
    }

    /// 観戦者のゲームが「リプレイを保存して終了」でマッチを出たかどうか。trueを返すのは1回だけ。
    /// 呼び手はtrueを受けたtickにゲームの保存の画面を飛ばすフラグを立てる。
    /// 観戦が終わった後に観戦者が自分で選んだときもtrue。再戦と「キャラを変更」ではtrueにならない。
    pub fn take_save_quit(&mut self) -> bool {
        core::mem::take(&mut self.save_quit)
    }

    /// 検査だけ: 「保存して終了」でマッチを出たことにする。呼び手が`take_save_quit`を正しく使うかを見る。
    #[cfg(test)]
    pub(crate) fn set_save_quit_for_test(&mut self) {
        self.save_quit = true;
    }

    /// 検査だけ: 段階を直接設定する。ホストの記録を用意せずに接続した後の段階を作る。
    #[cfg(test)]
    pub(crate) fn set_phase_for_test(&mut self, phase: Phase) {
        self.phase = phase;
    }

    /// マッチの外に出たらマッチの終わりの選択で画面に出した縁取りと色を1回だけ消す。メニューが入力を占有するtickにも呼び手が呼ぶ。
    pub fn end_leave<G: Game>(&mut self, game: &mut G) {
        self.end_pick.leave(game, self.phase);
    }

    pub fn dispatch<G: Game, N: Net>(&mut self, game: &mut G, net: &mut N, esc: bool) -> Action {
        self.end_leave(game);
        // マッチの外でEscを短く押しても案内を出すだけ。長押しは`esc_went_down`、マッチの中のEscは`lockstep_tick`が扱う。
        match self.phase {
            Phase::Unconnected => self.pre_join_tick(game),
            Phase::Ended => self.ended_tick(game),
            Phase::Selecting => {
                let (cur, next) = game.scenes();
                if cur == SCENE_MENU && next == SCENE_MATCH {
                    if self.cfg.require_net_selection && !self.map_decided {
                        self.stats.local_scene2 = self.stats.local_scene2.saturating_add(1);
                        return Action::Local;
                    }
                    self.phase = Phase::Holding;
                    self.hold(game)
                } else if cur == SCENE_MENU {
                    self.menu_tick(game)
                } else {
                    Action::Local
                }
            }
            Phase::Holding => self.hold(game),
            Phase::Loading => self.zero(game),
            Phase::Lockstep => self.lockstep_tick(game, net, esc),
        }
    }

    pub fn on_match_start<G: Game>(&mut self, game: &mut G) {
        if self.phase != Phase::Loading {
            return;
        }
        if !game.write_charge(self.charge[0], self.charge[1]) {
            self.stats.charge_write_failures = self.stats.charge_write_failures.saturating_add(1);
        }
        self.phase = Phase::Lockstep;
        self.started = false;
        self.start_hold = 0;
        self.stall_run = 0;
        // 読み込みの間は3本とも0を渡しているので最初の`Frame`の前のワードは0。ホストも同じ。
        self.last_words = (0, 0);
        self.end_pick.enter_match();
        self.pause = LocalPause::Off;
        self.pace.reset_seg();
        self.stats.matches_started = self.stats.matches_started.saturating_add(1);
    }

    /// 観戦が終わった後の1 tick。
    /// 観戦者が自分で「リプレイを保存して終了」（今2・次6）を選んだらその最初のtickに`save_quit`を立てる。
    fn ended_tick<G: Game>(&mut self, game: &mut G) -> Action {
        let (cur, next) = game.scenes();
        if self.leaving {
            if cur == SCENE_MATCH {
                return self.leaving_tick(game);
            }
            self.leaving = false;
        }
        let hit = cur == SCENE_MATCH && next == REQ_SAVE_AND_QUIT;
        if hit && !self.ended_save_seen {
            self.save_quit = true;
        }
        self.ended_save_seen = hit;
        Action::Local
    }

    fn zero<G: Game>(&mut self, game: &mut G) -> Action {
        feed3(game, 0, 0);
        self.zero_fed()
    }

    fn zero_fed(&mut self) -> Action {
        self.stats.zero_ticks = self.stats.zero_ticks.saturating_add(1);
        Action::Zero
    }

    fn pre_join_tick<G: Game>(&mut self, game: &mut G) -> Action {
        if !self.cfg.require_net_selection {
            return Action::Local;
        }
        drop_decides(
            game,
            &mut self.pre_join_decide_held,
            &mut self.stats.pre_join_decides,
        )
    }

    fn begin_seg(&mut self, seg: u16) {
        self.seg = Some(seg);
        self.end_pick.begin_seg();
        self.expect_frame = 0;
        self.seg_steps = 0;
        self.sel = [None; 2];
        self.peer_stats = None;
        self.checks.clear();
        self.seg_mismatched = false;
        self.pause_broken = false;
        self.stats.segs = self.stats.segs.saturating_add(1);
    }

    fn menu_tick<G: Game>(&mut self, game: &mut G) -> Action {
        let view = game.menu_view().filter(net_select::in_selection);
        let Some(v) = view else {
            self.menu_active = false;
            // 選択の画面の外（タイトルなど）では記録を使わない。ただしホストが終えたこと（`End`）だけは見る。
            // ホストは最後のマッチを出るときも`Seg`を書くので`Seg`の直後の`End`も見る。
            // `Seg`の次が`End`でなければ次のマッチの始まりなので選択の画面に入るまで残す。
            self.refill();
            if let (Some(Record::Seg { .. }), Some(Record::End(_))) = (self.head(), self.second()) {
                self.pop();
            }
            if let Some(Record::End(r)) = self.head() {
                self.pop();
                self.finish(WatchEnd::HostEnded(r));
            }
            return Action::Local;
        };
        if !self.menu_active {
            // 選択の画面に入った。カーソルの合わせは画面ごとにやり直す。最初は難易度の画面から始まり、マッチから戻ったときは押下なしでキャラ選択まで進む。
            self.menu_active = true;
            self.aligned = None;
            self.map_decided = false;
            self.hold_run = 0;
        }
        loop {
            self.refill();
            match self.head() {
                Some(Record::Seg { seg }) => {
                    self.pop();
                    self.begin_seg(seg);
                }
                Some(Record::Frame { .. }) => {
                    self.pop();
                    self.stats.orphan_frames = self.stats.orphan_frames.saturating_add(1);
                    self.awaiting_select = true;
                }
                Some(Record::End(r)) => {
                    self.pop();
                    self.finish(WatchEnd::HostEnded(r));
                    return Action::Local;
                }
                _ => break,
            }
        }
        self.catch_up_menus();
        let screen8 = u8::try_from(v.screen).unwrap_or(0);
        // カーソルの合わせ（`Align`）が届くまでは方向・Ctrl・Shiftを落とす。ホストと食い違ったカーソルを動かさないため（対戦のゲストと同じ）。
        // キャラ選択には合わせがないので落とさない。2人のカーソルの位置は記録にないので観戦者の画面ではワードどおりに相対的に動く。
        // 記録のワードはホストが決めた値なので手元のゲームで働くP/Home（スクリーンショット）などは`MATCH_SEND_MASK`で落とす。
        let clear: u16 = if self.aligned == Some(screen8) || !uses_align(screen8) {
            MATCH_SEND_MASK
        } else {
            MATCH_SEND_MASK & !APPLY_CLEAR_BITS
        };
        match (self.head(), self.second()) {
            (Some(Record::Menu { p1, p2 }), _) => {
                self.pop();
                self.hold_run = 0;
                self.awaiting_select = false;
                let [w1, w2, w3] = net_select::normal_words(Seat::P1, p1 & clear, p2 & clear);
                game.feed(0, w1);
                game.feed(1, w2);
                game.feed(2, w3);
                self.stats.menu_frames = self.stats.menu_frames.saturating_add(1);
                Action::Menu
            }
            (Some(Record::Step(st)), second) => {
                let words = match second {
                    Some(Record::Menu { p1, p2 }) => Some((p1, p2, true)),
                    Some(_) => Some((0, 0, false)),
                    None if self.pair_wait >= PAIR_WAIT_TICKS => Some((0, 0, false)),
                    None => None,
                };
                match words {
                    None => {
                        self.pair_wait += 1;
                        feed3(game, 0, 0);
                        Action::Menu
                    }
                    Some((m1, m2, with_menu)) => {
                        if net_select::reads_step(&v, &st) {
                            self.pop();
                            if with_menu {
                                self.pop();
                            }
                            self.hold_run = 0;
                            self.pair_wait = 0;
                            self.apply_step(game, &v, &st, m1 & clear, m2 & clear);
                            Action::Menu
                        } else if self.seg_steps == 0
                            && st.screen == SCREEN_CHARA
                            && v.screen == u32::from(SCREEN_DIFFICULTY)
                        {
                            self.walk_to_chara(game, &v, st)
                        } else {
                            self.hold_menu(game, st)
                        }
                    }
                }
            }
            (Some(Record::Select { .. }), _) => {
                self.hold_run = self.hold_run.saturating_add(1);
                self.stats.menu_held = self.stats.menu_held.saturating_add(1);
                if self.hold_run > MENU_HOLD_LIMIT {
                    self.finish(WatchEnd::HoldTimeout);
                    return Action::Local;
                }
                feed3(game, 0, 0);
                Action::Menu
            }
            _ => {
                if self.head().is_some() {
                    self.pop();
                    self.stats.stray_records = self.stats.stray_records.saturating_add(1);
                }
                feed3(game, 0, 0);
                Action::Menu
            }
        }
    }

    /// 遅れて入った観戦者を選択の画面で追いつかせる。
    /// 使っていない記録が`MENU_CATCHUP_ABOVE`を越えていたら先頭の`Menu`（押下のないワード）を`MENU_CATCHUP_KEEP`になるまで捨てる。
    /// 押下（`Step`）は捨てず、先頭に来たらそこで止める。捨てたワードで動くはずだったカーソルは止める地点の`Select`が両サイドの値を上書きするので問題にならない。
    fn catch_up_menus(&mut self) {
        if self.available() <= MENU_CATCHUP_ABOVE {
            return;
        }
        while self.available() > MENU_CATCHUP_KEEP {
            self.refill();
            if !matches!(self.head(), Some(Record::Menu { .. })) {
                break;
            }
            self.pop();
            self.stats.menu_skipped = self.stats.menu_skipped.saturating_add(1);
        }
    }

    /// 先頭の押下をゲームが読まないtick。押下は次のtickへ持ち越し、3本とも0を渡す。
    fn hold_menu<G: Game>(&mut self, game: &mut G, st: Step) -> Action {
        self.hold_run = self.hold_run.saturating_add(1);
        self.stats.menu_held = self.stats.menu_held.saturating_add(1);
        if self.hold_run > MENU_HOLD_LIMIT {
            self.finish(WatchEnd::Stuck(st));
            return Action::Local;
        }
        feed3(game, 0, 0);
        Action::Menu
    }

    /// 遅れて入った観戦者のゲームを難易度の画面（7）からキャラ選択（8）へ進める。
    /// 2マッチ目からの選択はキャラ選択から始まるので難易度の決定が記録にない。タイトルから来て画面7にいる観戦者のゲームはそのままでは進まない。
    /// そこで決定（Z）を1 tick押して1 tick離すことを繰り返す。難易度は止める地点の`Select`が上書きする。
    /// 待ってよいtickの上限は`hold_menu`と同じ（`hold_run`）。
    fn walk_to_chara<G: Game>(&mut self, game: &mut G, v: &MenuView, st: Step) -> Action {
        self.hold_run = self.hold_run.saturating_add(1);
        self.stats.menu_held = self.stats.menu_held.saturating_add(1);
        if self.hold_run > MENU_HOLD_LIMIT {
            self.finish(WatchEnd::Stuck(st));
            return Action::Local;
        }
        // 画面7に入る演出の間はゲームが押下を読まないので押さない。
        if self.hold_run % 2 == 1 && net_select::accepting(v) {
            self.stats.menu_walked = self.stats.menu_walked.saturating_add(1);
            // 画面7が読むのは合成の`[2]`だけ（`net_select::apply_plan`と同じ）。
            game.feed(0, 0);
            game.feed(1, 0);
            game.feed(2, Z);
        } else {
            feed3(game, 0, 0);
        }
        Action::Menu
    }

    fn apply_step<G: Game>(&mut self, game: &mut G, v: &MenuView, st: &Step, m1: u16, m2: u16) {
        // 観戦者には自分のサイドがない。P1を渡すと両サイドのワードがそのままの並びになる（`by_seat(P1, m1, m2)` = (m1, m2)）。
        let plan = if st.kind == StepKind::Align {
            net_select::align_plan(v, st, Seat::P1, m1, m2, true)
        } else {
            net_select::apply_plan(v, st, Seat::P1, m1, m2)
        };
        match plan.cursor {
            Some(_) => {
                if let Some(w) = write_plan_cursors(game, v, &plan) {
                    let s = &mut self.stats;
                    w.count(
                        &mut s.menu_align_miss,
                        &mut s.menu_portrait_called,
                        &mut s.menu_portrait_refused,
                    );
                }
            }
            // 決定か合わせなのにマップの値が自分の一覧になくてカーソルを書けない。書かずに数える。
            None if st.kind != StepKind::Cancel => {
                self.stats.menu_align_miss = self.stats.menu_align_miss.saturating_add(1);
            }
            None => {}
        }
        self.steps.push(StepRec {
            step: *st,
            own: false,
        });
        self.seg_steps = self.seg_steps.saturating_add(1);
        self.stats.menu_applied = self.stats.menu_applied.saturating_add(1);
        if st.kind == StepKind::Align {
            self.aligned = Some(st.screen);
        }
        match outcome_of(st.screen, st.kind) {
            Outcome::MapDecided => {
                self.map_decided = true;
                self.random_map = net_select::decides_random_any(st);
            }
            Outcome::LeftToMode => self.menu_active = false,
            Outcome::Stay => {}
        }
        let [p1, p2, p3] = plan.words;
        game.feed(0, p1);
        game.feed(1, p2);
        game.feed(2, p3);
        self.stats.menu_frames = self.stats.menu_frames.saturating_add(1);
        self.awaiting_select = false;
    }

    fn hold<G: Game>(&mut self, game: &mut G) -> Action {
        feed3(game, 0, 0);
        loop {
            self.refill();
            match self.head() {
                Some(Record::Seg { seg }) => {
                    self.pop();
                    self.begin_seg(seg);
                }
                Some(Record::Select { seat, sel }) => {
                    self.pop();
                    self.stats.selects = self.stats.selects.saturating_add(1);
                    let i = match seat {
                        Seat::P1 => 0,
                        Seat::P2 => 1,
                    };
                    if let Some(s) = self.sel.get_mut(i) {
                        *s = Some(sel);
                    }
                }
                Some(Record::Frame { .. }) if self.sel.iter().all(Option::is_some) => break,
                Some(Record::Frame { .. }) => {
                    self.pop();
                    self.stats.orphan_frames = self.stats.orphan_frames.saturating_add(1);
                }
                Some(Record::End(r)) => {
                    self.pop();
                    self.finish(WatchEnd::HostEnded(r));
                    return self.zero_fed();
                }
                Some(
                    Record::Menu { .. }
                    | Record::Step(_)
                    | Record::Name { .. }
                    | Record::Stats { .. }
                    | Record::Check { .. },
                ) => {
                    // 選択の記録が残っている。観戦者のゲームがホストより先に止める地点に着いた。捨てる。
                    self.pop();
                    self.stats.stray_records = self.stats.stray_records.saturating_add(1);
                }
                None => break,
            }
        }
        if let [Some(s1), Some(s2)] = self.sel {
            if let Err(bad) = game.apply_watched(&s1, &s2) {
                self.finish(WatchEnd::BadSelect(bad));
                return self.zero_fed();
            }
            self.written = Some([s1, s2]);
            self.charge = [s1.charge, s2.charge];
            self.sel = [None; 2];
            self.map_decided = false;
            self.menu_active = false;
            self.hold_run = 0;
            self.phase = Phase::Loading;
            return self.zero_fed();
        }
        self.stats.hold_frames = self.stats.hold_frames.saturating_add(1);
        self.hold_run = self.hold_run.saturating_add(1);
        if self.hold_run > HOLD_LIMIT_TICKS {
            self.finish(WatchEnd::HoldTimeout);
            return self.zero_fed();
        }
        Action::RenderOnly
    }

    fn leave_seg(&mut self) {
        self.started = false;
        self.start_hold = 0;
        self.pause = LocalPause::Off;
    }

    fn lockstep_tick<G: Game, N: Net>(&mut self, game: &mut G, net: &mut N, esc: bool) -> Action {
        let (cur, next) = game.scenes();
        let in_match = cur == SCENE_MATCH
            && !REQ_REBUILD_MATCH.contains(&next)
            && !REQ_LEAVE_MATCH.contains(&next);
        if in_match {
            if let Some(a) = self.pause_tick(game, esc) {
                return a;
            }
            let a = self.match_frame(game, net);
            self.after_close(a);
            return a;
        }
        if cur == SCENE_MATCH && REQ_REBUILD_MATCH.contains(&next) {
            if self.random_map {
                // 乱数の状態は対戦する2人と同じなので同じマップになる。
                let rng = game.check_values().0;
                game.write_map(net_select::reroll_map(rng));
            }
            self.leave_seg();
            self.phase = Phase::Loading;
            return self.zero(game);
        }
        if cur == SCENE_MATCH && next == REQ_SAVE_AND_QUIT {
            // 「リプレイを保存して終了」。観戦者のゲームはこの後リプレイの保存の画面へ進むのでそれを飛ばすように頼む。
            // 対戦の`NetPlay`はこのtickに閉じるが、観戦者は閉じない。
            self.save_quit = true;
        }
        // マッチを出る。場面がもうマッチでないか、次の要求がマッチを出るもの。
        self.leave_seg();
        self.phase = Phase::Selecting;
        self.menu_active = false;
        if cur != SCENE_MATCH {
            return Action::Local;
        }
        self.zero(game)
    }

    /// マッチの1フレーム。次の`Frame`を使う。届いていなければ`wait_budget_us`まで待ち、それでも届かなければ描画だけのフレームにする。
    fn match_frame<G: Game, N: Net>(&mut self, game: &mut G, net: &mut N) -> Action {
        let start = net.now_us();
        let deadline = start.saturating_add(u64::from(self.cfg.wait_budget_us));
        loop {
            self.refill();
            match self.head() {
                Some(Record::Seg { seg }) => {
                    if self.started {
                        // マッチの途中に次の`Seg`が来た。ホストは最後のマッチを出るときも`Seg`を書き、その直後に`End`を書く。
                        // 直後が`End`ならホストが終えただけなので`Lost`にはしない。
                        match self.second() {
                            Some(Record::End(r)) => {
                                self.pop();
                                self.pop();
                                self.finish(WatchEnd::HostEnded(r));
                                return Action::Local;
                            }
                            // ホストは次のマッチへ進んだのに観戦者のゲームは前のマッチを続けている。もう続けられない。
                            Some(_) => {
                                self.finish(WatchEnd::Lost);
                                return Action::Local;
                            }
                            None => {
                                if let Some(a) = self.wait_words(net, deadline) {
                                    return a;
                                }
                                continue;
                            }
                        }
                    }
                    self.pop();
                    self.begin_seg(seg);
                }
                Some(Record::End(r)) => {
                    self.pop();
                    self.finish(WatchEnd::HostEnded(r));
                    return Action::Local;
                }
                Some(Record::Frame { frame, p1, p2 }) => {
                    if !self.started {
                        if self.available() < self.cfg.margin_frames
                            && self.start_hold < START_HOLD_TICKS
                        {
                            self.start_hold += 1;
                            self.stats.start_hold_ticks =
                                self.stats.start_hold_ticks.saturating_add(1);
                            return Action::RenderOnly;
                        }
                        self.started = true;
                    } else if !self.pace.may_play(self.available(), self.cfg.margin_frames) {
                        // 止まった後は溜まり直すまで待つ。届いた記録を1つずつ使うとすぐまた止まる。
                        self.stats.refill_ticks = self.stats.refill_ticks.saturating_add(1);
                        return Action::RenderOnly;
                    }
                    let backlog = self.available();
                    let arrived_us = self.look[0].map_or(0, |(t, _)| t);
                    self.pop();
                    let wait_us =
                        net.now_us().saturating_sub(start).min(u64::from(u32::MAX)) as u32;
                    return self.play(game, net, (frame, p1, p2), arrived_us, backlog, wait_us);
                }
                Some(_) => {
                    self.pop();
                    self.stats.stray_records = self.stats.stray_records.saturating_add(1);
                }
                None => {
                    if let Some(a) = self.wait_words(net, deadline) {
                        return a;
                    }
                }
            }
        }
    }

    fn wait_words<N: Net>(&mut self, net: &mut N, deadline: u64) -> Option<Action> {
        let now = net.now_us();
        if now >= deadline {
            self.stats.stalls = self.stats.stalls.saturating_add(1);
            self.stall_run = self.stall_run.saturating_add(1);
            self.stats.max_stall_run = self.stats.max_stall_run.max(self.stall_run);
            if self.started {
                self.pace.on_stall();
            }
            return Some(Action::RenderOnly);
        }
        let left = (deadline - now).min(u64::from(RESEND_MS) * 1_000);
        net.wait(left as u32);
        self.watch_link(net);
        if self.phase == Phase::Ended {
            return Some(Action::Local);
        }
        None
    }

    fn play<G: Game, N: Net>(
        &mut self,
        game: &mut G,
        net: &mut N,
        (frame, p1, p2): (u32, u16, u16),
        arrived_us: u32,
        backlog: u32,
        wait_us: u32,
    ) -> Action {
        // 記録のワードはホストが決めた値なので手元のゲームで働くP/Home（スクリーンショット）などを落とす。対戦の相手のワードと同じ扱い。
        let (p1, p2) = (p1 & MATCH_SEND_MASK, p2 & MATCH_SEND_MASK);
        if frame != self.expect_frame {
            self.stats.frame_gaps = self.stats.frame_gaps.saturating_add(1);
        }
        self.expect_frame = frame.wrapping_add(1);
        self.own_check(game, frame, p1, p2);
        self.end_pick
            .feed(game, self.seg.unwrap_or(0), frame, p1, p2);
        self.last_words = (p1, p2);
        self.stall_run = 0;
        self.stats.played = self.stats.played.saturating_add(1);
        self.stats.backlog_max = self.stats.backlog_max.max(backlog);
        self.hud_delay = self.hud_delay.max(backlog);
        self.hud_win_max = self.hud_win_max.max(backlog);
        self.hud_win_n += 1;
        if self.hud_win_n >= HUD_DELAY_WINDOW {
            self.hud_delay = self.hud_win_max;
            self.hud_win_max = 0;
            self.hud_win_n = 0;
        }
        // 時刻はµsの下位32 bitで約71分で1周する。リングは約1時間ぶんなので使うまでの差は1周を越えない。
        let margin_us = elapsed(net.now_us() as u32, arrived_us);
        let i = MARGIN_BOUNDS_US
            .iter()
            .position(|&b| margin_us < b)
            .unwrap_or(MARGIN_BOUNDS_US.len());
        if let Some(n) = self.stats.margin_hist.get_mut(i) {
            *n = n.saturating_add(1);
        }
        self.stats.margin_max_us = self.stats.margin_max_us.max(margin_us);
        self.stats.margin_sum_us = self
            .stats
            .margin_sum_us
            .saturating_add(u64::from(margin_us));
        self.timing = FrameTiming {
            delay: 0,
            margin_us: Some(margin_us),
            wait_us,
            head_wait_us: 0,
        };
        Action::Played(FrameRec {
            seg: self.seg.unwrap_or(0),
            frame,
            p1,
            p2,
        })
    }
}

/// `drop_decides`が落とす決定のビットが画面を移る押下のビットに含まれることを確認する。
const _: () = assert!(TRANSITION_BITS & DECIDE_BITS == DECIDE_BITS);

/// 観戦者のセッションを組み込んだかどうか。`script_win`が組み込むときに`set_armed`を呼ぶ。trueなら読み取りのスレッドが`_watch_frames.csv`を開く。
static ARMED: AtomicBool = AtomicBool::new(false);

pub fn armed() -> bool {
    ARMED.load(Ordering::Acquire)
}

pub(crate) fn set_armed() {
    ARMED.store(true, Ordering::Release);
}

pub const SHOT_EVERY_TICKS: u32 = 600;

/// 観戦者の実行で画面の撮影を頼むtickを決める（検証用）。台本は画面6で終わるので台本の`PRE` / `POST`では画面7から後を撮れない。
/// 頼むtickと理由のビット:
/// - 段階が変わったtick: `TRANSITION`
/// - 選択の画面が変わったtick: `TRANSITION | SETTLE`
/// - マッチの中の`SHOT_EVERY_TICKS`ごと: `WAIT`
///
/// 理由のビットは8つとも台本が使っているので同じものを使う。観戦者の撮影は`_shots.csv`のstep列が0xF000台になることで見分ける。
#[derive(Debug, Clone, Copy, Default)]
pub struct ShotPacer {
    seen: Option<(Phase, Option<u8>)>,
    in_match: u32,
}

impl ShotPacer {
    /// 毎tick`on_input`の後に1回呼ぶ。戻り値: 撮影の理由のビット。0なら頼まない。最初の1回は今の状態を覚えるだけ。
    pub fn tick(&mut self, phase: Phase, screen: Option<u8>) -> u8 {
        use higanr_core::script::{SETTLE, TRANSITION, WAIT};
        let Some((p0, s0)) = self.seen.replace((phase, screen)) else {
            return 0;
        };
        if p0 != phase {
            self.in_match = 0;
            return TRANSITION;
        }
        if phase == Phase::Selecting && s0 != screen {
            return TRANSITION | SETTLE;
        }
        if phase == Phase::Lockstep {
            self.in_match += 1;
            if self.in_match.is_multiple_of(SHOT_EVERY_TICKS) {
                return WAIT;
            }
        }
        0
    }
}

pub fn shot_step_code(phase: Phase, screen: Option<u8>) -> u16 {
    0xF000 | ((phase_code(phase) as u16 & 0xF) << 8) | u16::from(screen.unwrap_or(0))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod recv_tests;

#[cfg(test)]
mod relay_tests;

#[cfg(test)]
mod pause_tests;
