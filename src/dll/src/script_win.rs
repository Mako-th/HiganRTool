//! 入力の入口と開始のフックから呼ばれるRustの側。台本・ネットワークの対戦・観戦・ゲーム内のメニューのどれでこのtickの入力を決めるかを選ぶ。
//! このファイルにあるのは共有のフラグとコンテナ、組み込みと開始の関数、起動時の設置（`RealScriptHost`）。毎tickの処理は`tick.rs`。
//!
//! 入力の入口（`stub.rs`の`input_wait_entry`）は`SCRIPT_ON`が0でなければ`script_on_tick(k)`を呼ぶ。戻り値の意味:
//! - 0: ゲーム自身のpoll_allへ進む
//! - 1: poll_allを呼ばずに戻る。入力はこのツールが決めた
//! - 2: 描画だけのフレームにする。ネットワークの経路だけが返す
//!
//! 観戦者のセッションの入れ替わり（メニューで「ルームで観戦」を選んだとき）:
//! 1. 待っているだけの対戦のセッションがあれば先に手放す（`release_slot`）。ワーカーのスレッドが後始末してから次へ進む（`SPECTATE_AFTER`）
//! 2. 開くスレッドが観戦者のネットワークを作る（`open_watch_net`）
//! 3. ゲームのスレッドが郵便受け`PENDING`から取り出して組み込む（`install_placed`）
//! 4. 観戦が終わり、マッチの外へ戻り、ルームのスレッドが状態を書き終えたら手放す（`watch_teardown`）
//!
//! 台本:
//! - DLLのフォルダの`script.txt`を読み、本ログの隣の`<回の名前>_script.txt`へ上書きせずに移す
//! - ローダーの`--script`・`--ini`が環境変数で渡したパスがあればそちらを読む。渡された台本は移さない。2つのゲームがそれぞれのコピーを持てるようにするため
//! - 台本の無敵・ライフ・ゲージは入力を決めた後に`state_tick`が書く（`state_ops::apply`）。ネットワークが動いている実行では書かずに断る（`state_ops::Refuse`）
//!
//! 守る前提:
//! - ゲームのスレッドの経路では確保・ファイル・ロック待ち・`unwrap`をしない。入口の中は全部`catch_unwind`で囲む
//! - 組み込んだネットワークのセッション（`NET`）に触るのはゲームのスレッドだけ
//! - 台本を進める判断は`scripted::tick`（unsafeなし）に書く。Playerはヒープにあるので例外を出さない手段（`OwnProcess`・`WriteProcessMemory`）で読み書きする

#[cfg(not(target_arch = "x86"))]
compile_error!(
    "script_win.rs は 32 ビット（i686）専用（ゲームの関数と 32 ビットのアドレスを前提にしている）"
);

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use higanr_core::lan_addr::{AddrBuf, LanAddr};
use higanr_core::lang::Lang;
use higanr_core::mode_pick::Shape;
use higanr_core::net_menu::RoomItem;
use higanr_core::player_name::NameBuf;
use higanr_core::room_input::InitialFrom;
use higanr_core::script::{Engine, Script};
use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;

use crate::names::{is_same_or_inside, side_file_name};
use crate::net_config::{ClipboardKind, CodeSide, NetSettings};
use crate::net_game;
use crate::net_room::RoomOptions;
use crate::net_udp::{GameNet, RecvThread};
use crate::net_ui::{self, BOARD, NetUi, UiLink};
use crate::netplay::NetPlay;
use crate::scripted::{GameAddrs, Progress, RunState};
use crate::session::ScriptHost;
use crate::spectate_watch::WatchPlay;
use crate::state_ops::{PLAYER_SLOTS, STATE_LOG};
use crate::th09_addr::{D3D8_DEVICE_PTR, D3D8_PRESENT_PARAMS};
use crate::win::{module_path, read_own_memory};
use crate::{net_code, shot_win, stub};
use net_open::{ask_field_clip, install_wish};
use rb_hooks::{install_head_wait, install_rollback_wiring};

mod extra_scan;
mod game_io;
mod ini_file;
mod lan;
mod log_text;
mod net_close;
mod net_open;
mod rb_hooks;
mod skip_save;
mod tick;
mod ui_tick;

pub use extra_scan::{arm_watch_scan, replay_scan_service};
#[cfg(test)]
pub(crate) use game_io::fake_mem;
#[cfg(test)]
pub(crate) use ini_file::read_ini_at;
pub(crate) use ini_file::{move_no_replace, read_ini_cleaned};
pub use log_text::{ROLLBACK_ABORT_HEAD, net_status};
pub use net_close::{take_watch_ends, watch_live_text};
pub use net_open::{open_net, trial_host};
#[cfg(test)]
pub use rb_hooks::rb_scan_handler;
pub use tick::{match_start_on, script_on_tick};

/// 入力の入口がRustを呼ぶかどうか。入口のアセンブリが`cmp dword ptr [SCRIPT_ON], 0`で見る。台本のない実行でもネットワークかメニューが動いていれば1。
/// 1にするのは読み取りのスレッドだけ（`start`）。
/// 0に戻すのはゲームのスレッド（台本が終わった・止まった・パニック）と検査の後始末。
pub static SCRIPT_ON: AtomicU32 = AtomicU32::new(0);

/// ゲームのスレッドが読むアドレス。`arm_io`が`SCRIPT_ON`を1にする前に設定する。中身は`GameAddrs`と同じ。
/// 0 = Supervisor、1 = ポーズ、2 = 読み込み中、3 = グローバル状態、4 = MainMenuへのポインタ、5〜7 = InputManagerの3本、8 = マッチ終了時のメニュー、9 = Guiへのポインタ
static ADDRS: [AtomicU32; 10] = [const { AtomicU32::new(0) }; 10];
/// feedの入口。入力ワードをInputManagerに渡すゲームの関数（`0x0042ACE0`）。0 = 未設定。
static FEED_FN: AtomicU32 = AtomicU32::new(0);
/// ローカル入力の入口。人の入力を読むゲームの関数（`0x0042BE40`）。0 = 未設定。
static LOCAL_FN: AtomicU32 = AtomicU32::new(0);
/// Playerへのポインタが入っているアドレス（1P, 2P）。台本が無敵・ライフ・ゲージを書くときにたどる。`arm_io`が花映塚のアドレスを設定し、検査は偽のアドレスに替える。
static STATE_SLOTS: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];

struct EngineCell(UnsafeCell<Option<Engine>>);
// SAFETY: 中身に触るスレッドは同時に1つだけ。
// `SCRIPT_ON`が0の間は読み取りのスレッドの`arm`・`arm_io`だけが設定する。本番では2つのフックを書く前の1回だけ。検査では`REAL_HOOK_TESTS`のロックの下で1本ずつ。
// `SCRIPT_ON`が1の間はゲームのスレッドだけが触る。`start`はReleaseで書き、ゲームのスレッドはAcquireで読んでから触る。
unsafe impl Sync for EngineCell {}
static ENGINE: EngineCell = EngineCell(UnsafeCell::new(None));
/// `ENGINE`に台本が入っているかどうか（`arm` = 1、`arm_io` = 0）。台本のある実行では本物のキーを読まない。
/// rollbackのフックが`ENGINE`を`&mut`で持っている間は中を見られないので別に持つ（`shot_tick`）。
/// 書くのは`SCRIPT_ON`が0の間の読み取りのスレッドだけ。
static HAS_SCRIPT: AtomicU32 = AtomicU32::new(0);

// 台本の進み具合。値の意味は`Progress`。ゲームのスレッドが書き、読み取りのスレッドが`progress`で読む。
static STATE: AtomicU32 = AtomicU32::new(0);
static STEP: AtomicU32 = AtomicU32::new(0);
static LINE: AtomicU32 = AtomicU32::new(0);
static TICKS: AtomicU32 = AtomicU32::new(0);
static FED: AtomicU32 = AtomicU32::new(0);

#[cfg(test)]
pub(crate) static PANIC_NEXT: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
/// 検査だけ: 0でなければ次の`script_on_tick`はこの値 − 1 を返す（入力の入口のアセンブリの戻り値の経路を見る）。
#[cfg(test)]
pub(crate) static FORCE_RET: AtomicU32 = AtomicU32::new(0);
/// 検査だけ: `match_start_on`が呼ばれた回数（開始のフックの入口が`NET_ON`を見て呼ぶかを数える）。
#[cfg(test)]
pub(crate) static MATCH_ON_CALLS: AtomicU32 = AtomicU32::new(0);

// ---- ネットワーク ----

/// ネットワークが動いているかどうか。開始のフックの入口のアセンブリが`cmp dword ptr [NET_ON], 0`で見る。
/// - 0 → 1: 起動時に開く実行では読み取りのスレッド（`start_net`）、ゲーム内のメニューから開く実行ではゲームのスレッド（`install_placed`）
/// - 1 → 0: ゲームのスレッド（パニックと、セッションを手放す`release_slot`）
pub static NET_ON: AtomicU32 = AtomicU32::new(0);
/// 乱数のシードを設定するゲームの関数（`0x00420160`）の入口。0 = 未設定。
static SET_STATE_FN: AtomicU32 = AtomicU32::new(0);
/// 立ち絵を動かすゲームの3つの関数の入口（`net_portrait::PortraitFn::index`の順）。0なら呼ばない。
/// 設定するのは`arm_portrait`。`session::run`が3つともバイト列を照合して合ったときだけ呼ぶ。
static PORTRAIT_FNS: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
/// 素のpoll（`0x0042B850`）の入口。`session::run`が先頭8バイトを照合して合ったときだけ`arm_poll`が設定する。
/// 0なら人の入力は`LOCAL_FN`（`0x0042BE40`）で読む。
static POLL_FN: AtomicU32 = AtomicU32::new(0);
/// ゲームのスレッドのID（0 = まだ分からない）。別のスレッドから来た開始のフックをセッションに触らせないために使う。
static GAME_TID: AtomicU32 = AtomicU32::new(0);

fn current_tid() -> u32 {
    // SAFETY: 引数のない呼び出し。
    unsafe { GetCurrentThreadId() }
}

/// 今のスレッドが`GAME_TID`のスレッドかどうか。
fn on_game_thread() -> bool {
    GAME_TID.load(Ordering::SeqCst) == current_tid()
}

/// `GAME_TID`が未設定なら今のスレッドにする。戻り値は今のスレッドが`GAME_TID`のスレッドかどうか。
fn claim_game_tid() -> bool {
    let tid = current_tid();
    match GAME_TID.compare_exchange(0, tid, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(_) => true,
        Err(cur) => cur == tid,
    }
}

/// ゲームのスレッドと確認できずに何もしなかった開始のフックの数。別のスレッドから来たときと、まだ一度も入力の入口を通っていないとき。
pub static MATCH_FOREIGN: AtomicU32 = AtomicU32::new(0);
/// パニックでネットワークを止めたかどうか。
pub static NET_PANICKED: AtomicU32 = AtomicU32::new(0);
/// 1は、rollbackのモードのフックがネットワークのセッション`NET`と台本のコンテナ`ENGINE`を`&mut`で持っている間を表す。
/// フックが呼ぶ走査の中で入れ子に走る入力の入口と開始のフックは、その間2つのコンテナに触らない。
/// 入力の入口は、指図（`rollback_play_win::input_hook`）があればfeedして戻る。指図がなければ`RB_STRAY`に数えて何もせずに戻る。poll_allは呼ばない。
/// 開始のフックは`MATCH_NESTED`に数えて戻る。
pub static RB_HELD: AtomicU32 = AtomicU32::new(0);
/// フックがコンテナを持っている間に来た開始のフックの数（来ない見込み）。
pub static MATCH_NESTED: AtomicU32 = AtomicU32::new(0);
/// フックがコンテナを持っている間に、指示がないまま入力の入口へ来た回数（来ない見込み）。
/// このときpoll_allは呼ばない。呼ぶと本物のキーボードがrollbackのtickに入る。
pub static RB_STRAY: AtomicU32 = AtomicU32::new(0);
/// 走査のフックを通ったフレームの数。本ログ用の集計（`rollback_play_win::publish_summary`）を数フレームに1回だけコピーするために数える。
static RB_FRAMES: AtomicU32 = AtomicU32::new(0);
/// マッチをやめた回数。`NetPlay`が数えた値をフックがコピーする。
/// 増えたときはその場で本ログ用の集計もコピーする。やめた後はフックが集計をコピーしないので、要約がやめる前の値のまま残るため。
static RB_ABORTS: AtomicU32 = AtomicU32::new(0);
/// 最初にマッチをやめた経路（`abort_code`）と、そのときまでに確定したフレームの数。
static RB_ABORT_FIRST: AtomicU32 = AtomicU32::new(0);
static RB_ABORT_FRAME: AtomicU32 = AtomicU32::new(0);
/// rollbackのマッチの間にフックがコンテナ（`real_io`・`with_play`）を借りられず、走査を普段どおりに実行した回数（来ない見込み）。
static RB_BYPASS: AtomicU32 = AtomicU32::new(0);

/// 台本が最後の段階まで終わってもネットワークを閉じないかどうか（iniの`after_script = keep`）。ネットワークを開くときに設定し、ゲームのスレッドが読む。
static KEEP_AFTER_SCRIPT: AtomicU32 = AtomicU32::new(0);

/// 対戦のセッションとその通信。
pub struct NetSlot {
    pub np: NetPlay,
    pub net: GameNet,
}

/// 観戦者のセッションとその通信。iniの`code_side = spectate`か、メニューで観戦を選んだときに`NetSlot`の代わりに組み込む。
pub struct WatchNetSlot {
    pub wp: WatchPlay,
    pub net: GameNet,
    pub shots: crate::spectate_watch::ShotPacer,
}

enum Slot {
    Play(Box<NetSlot>),
    Watch(Box<WatchNetSlot>),
}

struct NetCell(UnsafeCell<Option<Slot>>);
// SAFETY: 読み取りのスレッドの`arm_net`・`arm_watch`は`NET_ON`と`SCRIPT_ON`が0の間だけ設定する（本番では3つのフックを書く前の1回だけ）。
// その後はゲームのスレッドだけが触る。入れ子にはならない。開始のフックが別のスレッドから来たら触らない（`GAME_TID`）。
// `start_net`はReleaseで書き、ゲームのスレッドはAcquireで読んでから触る。
unsafe impl Sync for NetCell {}
static NET: NetCell = NetCell(UnsafeCell::new(None));

// ---- ゲーム内のメニュー（iniの`code_side = game`）----
//
// ネットワークはメニューで最初に選んだときに開く。
// 1. 起動時（`arm_game_ui`）: メニュー（`UI`）と、後でネットワークを開くのに要るもの（`LAZY`）だけを用意する。受信ソケット・STUN・監視の処理は開かない
// 2. 最初の「作る」「貼る」など（`UiOut::open_net`）: 別のスレッドがネットワークを開く（`request_open` → `open_game_net`）。ゲームのスレッドは待たずにメニューへ「準備しています」を出す
// 3. 開き終わった次のtick: ゲームのスレッドがセッションを`NET`へ組み込み`NET_ON`を1にする（`poll_pending` → `install_slot`）
// 4. 接続が終わり、`RELINK_GRACE`が経ち、マッチの外にいるとき: ゲームのスレッドが`NET_ON`を0にしてセッションを郵便受け`CLOSING`へ移す（`relink_teardown`）。メニューは「接続する前」に戻る
// 5. ワーカーのスレッド（`higanr-relink`）が後始末する（`relink_tick`）。次に「作る」「貼る」「ルームで待つ」を選ぶとまた2から始まる
//
// 入力の入口は手順1で開く（`UI_ON`）。ただし画面6でメニューが入力を占有するだけなので「妖怪 対 妖怪」を選ばない限りゲームの動作は変わらない。
// 手順4では確保・待ち・スレッドの作成をしない。マッチの中では手放さない。
// `offer`・`answer`・観戦・iniで相手を書いた実行はメニューを組み込まないので後始末もしない。

/// ゲーム内のメニューが動いているかどうか。入力の入口の`route`が見る。
/// 1にするのは読み取りのスレッドの`arm_game_ui`だけ。メニューのコンテナを設定した後に書く。
/// 0に戻すのはゲームのスレッド（パニック）。
pub static UI_ON: AtomicU32 = AtomicU32::new(0);

struct UiCell(UnsafeCell<Option<NetUi>>);
// SAFETY: 読み取りのスレッドの`arm_game_ui`は`UI_ON`が0の間だけ設定する（起動時の1回。入力の入口の分岐を開く前）。
// 以後はゲームのスレッドだけが`game_ui`を通して触る。
// `UI_ON`はReleaseで1にし、Acquireで読んでから触る。
unsafe impl Sync for UiCell {}
static UI: UiCell = UiCell(UnsafeCell::new(None));

/// メニューの実行が後からネットワークを開くのに要るもの。
struct LazyNet {
    settings: NetSettings,
    /// 接続コードのフォルダ（開発用の`clipboard = file`のときだけ使う）。ゲームのフォルダの外であることは設定する前に検証した。
    code_dir: Option<PathBuf>,
    /// 起動時に読んだiniのパス。メニューで言語を替えたらこのiniの`[ui] lang`を書き換える。
    ini_path: Option<PathBuf>,
    link: Arc<UiLink>,
}
static LAZY: OnceLock<LazyNet> = OnceLock::new();

impl LazyNet {
    /// ネットワークを開くときの設定: 起動時の設定に、メニューで決定済みのプレイヤー名（`UiLink::player_name`）があればそれを反映したもの。
    /// 名前を変えたら次に開くネットワークから新しい名前で名乗る。
    fn settings_now(&self) -> NetSettings {
        let mut s = self.settings.clone();
        if let Some(n) = self.link.player_name() {
            s.name = n.as_str().to_string();
        }
        s
    }
}

/// 対戦の後に接続が切れて「妖怪 対 妖怪」へ戻り始めたときに、知らせの音を別のスレッドで鳴らす。
/// 音の合成はメモリを確保し、再生は鳴り終わるまで待つのでゲームのスレッドではできない。
fn play_lost_chime() {
    // 検査のビルドでは鳴らさない。
    #[cfg(not(test))]
    {
        let spawned = std::thread::Builder::new()
            .name("higanr-lost".into())
            .spawn(|| {
                if !crate::notify_win::lost() {
                    game_net_problem(
                        "戻り道: 切れた知らせの音を鳴らせませんでした（PlaySoundW が 0 を返した）。"
                            .to_string(),
                    );
                }
            });
        if let Err(e) = spawned {
            game_net_problem(format!("戻り道: 音を鳴らすスレッドの作成不能（{e}）。"));
        }
    }
}

/// iniの言語の行を書く処理を1つずつにするロック。続けて言語を替えたときに同じiniと一時ファイルを取り合わないようにする。
static LANG_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// メニューで言語を替えた（ゲームのスレッド）。
fn save_ui_lang(l: Lang) {
    apply_ui_lang(l, spawn_write_ui_lang);
}

/// 画面の言語を替え、iniへ書く処理を頼む。言語はアトミック変数で、監視の処理やウィンドウの文を書くスレッドも読む。
/// `ask_write`は書く処理の頼み方。検査は記録するだけの関数を渡す。
fn apply_ui_lang(l: Lang, ask_write: impl FnOnce()) {
    crate::ui_lang::set(l);
    ask_write();
}

/// iniの`[ui] lang`を別のスレッドで書き換える。ゲームのスレッドではファイルに触らず、スレッドを1本作るだけ。
/// 書くのは**書く時点で設定されている言語**。続けて替えても最後の言語が残る。書き込めないかiniの場所がなければ本ログへ書く。
fn spawn_write_ui_lang() {
    let Some(lazy) = LAZY.get() else {
        return;
    };
    let path = lazy.ini_path.clone();
    let spawned = std::thread::Builder::new()
        .name("higanr-lang".into())
        .spawn(move || {
            let _g = LANG_WRITE.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(e) = crate::ui_lang::save_to_ini(path.as_deref(), crate::ui_lang::current())
            {
                game_net_problem(format!("言語: ini へ書けませんでした（{e}）。"));
            }
        });
    if let Err(e) = spawned {
        game_net_problem(format!("言語: 書くスレッドの作成不能（{e}）。"));
    }
}

/// 観戦の「ランダムマッチ」の一覧を受け取る接続。一覧の画面を開いている間だけ持つ。触るのは`feed_watch_list`だけ。
static WATCH_FEED: std::sync::Mutex<Option<crate::watch_feed::WatchFeed>> =
    std::sync::Mutex::new(None);

/// 観戦の「ランダムマッチ」の一覧の画面に入ったとき（`true`）に接続のスレッドを作り、出たとき（`false`）に止める。
/// ゲームのスレッドで呼ぶが、画面を操作したtickに1回だけ。確保と待ちは作ったスレッドの側でする。
/// 戻り値: スレッドを作れたかどうか。止めるだけのときはtrue
fn feed_watch_list(on: bool) -> bool {
    let mut g = WATCH_FEED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(mut f) = g.take() {
        f.stop();
    }
    if !on {
        return true;
    }
    let Some(lazy) = LAZY.get() else {
        return false;
    };
    let Some(base) = lazy.settings.room_server.clone() else {
        return false;
    };
    match crate::watch_feed::WatchFeed::start(
        Arc::clone(&lazy.link),
        RoomOptions::product(base),
        higanr_core::update::wire_build(),
    ) {
        Ok(f) => {
            *g = Some(f);
            true
        }
        Err(e) => {
            game_net_problem(e);
            false
        }
    }
}

/// ルーム名ごとの一覧を受け取る接続。一覧の画面を開いている間だけ持つ。触るのは`feed_lobby_list`だけ。
static LOBBY_FEED: std::sync::Mutex<Option<crate::lobby_feed::LobbyFeed>> =
    std::sync::Mutex::new(None);

/// ルーム名ごとの一覧の画面に入ったとき（`Some((ルーム名, 世代))`）に接続のスレッドを作り、出たとき（`None`）に止める。
/// ゲームのスレッドで呼ぶが、画面を操作したtickに1回だけ。確保と待ちは作ったスレッドの側でする。
/// 戻り値: スレッドを作れたかどうか。falseでも一覧のバッファには書かない。`NetUi`が自分のコピーを「取得できなかった」にする
fn feed_lobby_list(req: Option<(higanr_core::room_input::RoomBuf, u32)>) -> bool {
    let mut g = LOBBY_FEED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(mut f) = g.take() {
        f.stop();
    }
    let Some((name, generation)) = req else {
        return true;
    };
    let Some(lazy) = LAZY.get() else {
        return false;
    };
    let (Some(base), Ok(room)) = (lazy.settings.room_server.clone(), name.parse()) else {
        return false;
    };
    match crate::lobby_feed::LobbyFeed::start(
        Arc::clone(&lazy.link),
        RoomOptions::product(base),
        higanr_core::update::wire_build(),
        room,
        generation,
    ) {
        Ok(f) => {
            *g = Some(f);
            true
        }
        Err(e) => {
            game_net_problem(e);
            false
        }
    }
}

/// ネットワークを開く処理が本ログに残す文。`net_status`が「ネットワークの外」の行に足す。
static GAME_NET_NOTES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// 失敗の文を残す。詳細なログの「ネットワークの外」の行に加えて、簡潔なログにもその場で1行出す。
fn game_net_problem(line: String) {
    crate::main_log::push(line.clone());
    game_net_note(line);
}

/// ネットワークを開いた結果の文を残す。観戦の準備の失敗が混ざっていれば簡潔なログにも出す。成功だけなら詳細なログだけに出す。
fn game_net_open_note(line: String) {
    if crate::spectate_host::note_has_problem(&line) {
        game_net_problem(line);
    } else {
        game_net_note(line);
    }
}

fn game_net_note(line: String) {
    if let Ok(mut g) = GAME_NET_NOTES.lock() {
        push_bounded(&mut g, 32, line);
    }
}

/// `item`を足す。もう`max`件あれば一番古いものを捨てる。
fn push_bounded<T>(v: &mut Vec<T>, max: usize, item: T) {
    if v.len() >= max {
        v.remove(0);
    }
    v.push(item);
}

/// ゲーム内のメニューを組み込む。ネットワークは開かない。戻り値は本ログに書く文。
/// 読み取りのスレッドで`SCRIPT_ON`と`NET_ON`が0の間だけ呼べる。準備ができているかは`arm_net`と同じチェックで見る。
pub fn arm_game_ui(
    s: &NetSettings,
    set_state_fn: u32,
    code_dir: Option<PathBuf>,
    ini_path: Option<PathBuf>,
) -> Result<String, String> {
    arm_game_ui_with(
        s,
        set_state_fn,
        code_dir,
        ini_path,
        crate::ui_lang::current(),
        &net_game::direct_ranges(),
        higanr_core::update_notice::allowed_by_env(
            std::env::var_os(higanr_core::update_notice::NOTICE_ENV).as_deref(),
        ),
    )
}

/// 新しいバージョンを確認するスレッドを作り、確認を頼む関数と結果を読む関数を返す。
/// ローダーが知らせを許していないか配布ビルドでない（`build_number`が0）なら`None`。そのときゲームのスレッドは頼みも読みもしない。
fn update_hooks(notice: bool, build_number: u32) -> Option<crate::net_ui::UpdateHooks> {
    if !notice || build_number == 0 {
        return None;
    }
    crate::update_check::start();
    Some(crate::net_ui::UpdateHooks {
        ask: crate::update_check::ask,
        found: crate::update_check::found,
    })
}

/// メニューのLANのアドレス欄の初期値（iniの`lan_host`）。LANの外のアドレスは、起動時に自分のPCのVPNのネットワークの中にあるときだけ使う。
/// アダプターの一覧はLANの外のアドレスが書かれているときだけ取得する。
fn initial_lan_addr(host: Option<LanAddr>) -> AddrBuf {
    let Some(b) = host.map(LanAddr::to_buf) else {
        return AddrBuf::new();
    };
    if b.parse().is_ok() || b.parse_with(&crate::vpn_snap::scan()).is_ok() {
        b
    } else {
        AddrBuf::new()
    }
}

/// `arm_game_ui`の中身。検査は自分の言語と静的変数を渡す。
/// `lang`: メニューが始まる言語 / `ranges`: 読み取れるかを調べる範囲
/// `notice`: 新しいバージョンの知らせをローダーが許したかどうか（`update_notice::NOTICE_ENV`）
fn arm_game_ui_with(
    s: &NetSettings,
    set_state_fn: u32,
    code_dir: Option<PathBuf>,
    ini_path: Option<PathBuf>,
    lang: Lang,
    ranges: &[(u32, u32)],
    notice: bool,
) -> Result<String, String> {
    if SCRIPT_ON.load(Ordering::SeqCst) != 0 || NET_ON.load(Ordering::SeqCst) != 0 {
        return Err("入口の分岐が既に開いています".to_string());
    }
    check_ready(set_state_fn, ranges)?;
    if UI_ON.load(Ordering::SeqCst) != 0 || LAZY.get().is_some() {
        return Err("ゲーム内のメニューは設定済み".to_string());
    }
    SET_STATE_FN.store(set_state_fn, Ordering::SeqCst);
    GAME_TID.store(0, Ordering::SeqCst);
    let link = Arc::new(UiLink::new());
    let (ini, start_auto) = menu_start(s);
    // ルーム名の欄の初期値はiniの`room`。書かれていないか使えない名前なら空。メニューで決めた名前は`room`に書き戻すので次の起動でも同じ名前から始まる。
    let (initial, from) =
        higanr_core::room_input::initial_from(s.room.as_ref().map(|r| r.0.as_str()));
    crate::ini_save::set_target(ini_path.clone());
    LAZY.set(LazyNet {
        settings: s.clone(),
        code_dir,
        ini_path,
        link: Arc::clone(&link),
    })
    .map_err(|_| "ゲーム内のメニューは設定済み".to_string())?;
    let room = room_item(s, initial);
    // 名前は打てない文字を`?`に直した表示用の形で渡す。
    // `ini_save::save_…`は、メニューで決定したときに別のスレッドを作ってiniの該当の行を書く。
    let ui = NetUi::new(ini, link, &BOARD)
        .with_start_auto(start_auto)
        .with_room(room)
        .with_seat(initial_seat(s))
        .with_player_name(NameBuf::lossy(&s.name), Some(crate::ini_save::save_name))
        .with_room_saver(Some(crate::ini_save::save_room))
        .with_lan_addr(
            initial_lan_addr(s.lan_host),
            Some(crate::ini_save::save_lan_host),
        )
        .with_vpn_hooks(Some(crate::net_ui::VpnHooks {
            scan: crate::vpn_snap::request_scan,
            read: crate::vpn_snap::read,
        }))
        .with_clip_hooks(Some(crate::net_ui::ClipHooks {
            ask: ask_field_clip,
            take: crate::field_clip::take,
        }))
        .with_shape_saver(Some(crate::ini_save::save_shape))
        .with_seat_saver(Some(crate::ini_save::save_seat))
        .with_watch_feed(Some(feed_watch_list))
        .with_lobby(Some(feed_lobby_list))
        .with_update_check(
            update_hooks(notice, higanr_core::update::BUILD_NUMBER),
            higanr_core::update::BUILD_NUMBER,
        )
        .with_ini_notice(higanr_core::net_menu::IniNotice::from_notes(&s.ini_notes))
        .with_spectate_hint(s.spectate.is_some())
        .with_lang(lang, Some(save_ui_lang))
        .with_status_side(s.status_side)
        .with_split_keyboards(s.split_keyboards)
        .with_return_flow(Some(play_lost_chime))
        .with_return_log(Some(publish_return_stats));
    // SAFETY: `UI_ON`が0なのでゲームのスレッドはメニューのコンテナに触らない（`UiCell`のSyncの注）。
    unsafe { *UI.0.get() = Some(ui) };
    UI_ON.store(1, Ordering::Release);
    Ok(format!(
        "ゲーム内のメニューを置いた（受信ソケット・STUN・監視は、メニューで最初に「{}」「{}」「{}」「{}」のどれかを選ぶまで開かない。コードの受け渡しは{}。「{}」は{}）",
        higanr_core::net_menu::T_RANDOM.ja,
        higanr_core::net_menu::T_ROOM.ja,
        higanr_core::net_menu::T_CREATE.ja,
        higanr_core::net_menu::T_PASTE.ja,
        match s.clipboard {
            ClipboardKind::System => "クリップボード",
            ClipboardKind::File => "ファイル（開発用 clipboard = file）",
        },
        higanr_core::net_menu::T_ROOM.ja,
        match (room, from) {
            (RoomItem::Off, _) => "出さない（room_server が無い）",
            // 名は書かない。初期値の出どころだけ。
            (RoomItem::On(_), InitialFrom::Ini) => {
                "出す（ルーム名はメニューで打つ。初めの値は ini の room。名は記録しない）"
            }
            (RoomItem::On(_), InitialFrom::Empty) => {
                "出す（ルーム名はメニューで打つ。初めの値は空。名は記録しない）"
            }
        }
    ))
}

/// メニューの「ルームマッチ」の項目。iniに`room_server`がなければ出さない。`initial`はルーム名の欄の初期値。
pub(crate) fn room_item(s: &NetSettings, initial: higanr_core::room_input::RoomBuf) -> RoomItem {
    match &s.room_server {
        None => RoomItem::Off,
        Some(_) => RoomItem::On(initial),
    }
}

/// メニューの「同期方式」と「ディレイ」の初期値。戻り値の2つ目はディレイがautoかどうか。
/// ディレイの値はどちらの同期方式でもiniの`delay`から取る。
/// autoのときの値はrollbackの既定。メニューでrollbackへ替えてautoのままなら接続の取り決め（AGREE）のディレイになる。
pub(crate) fn menu_start(s: &NetSettings) -> (Shape, bool) {
    let auto = match s.mode {
        higanr_core::wire::Mode::Rollback => s.rollback_delay_auto,
        higanr_core::wire::Mode::Delay => s.latency_auto,
    };
    let shape = Shape {
        mode: s.mode,
        delay: s.rollback_delay,
    };
    (shape, auto)
}

/// メニューの「サイド」の初期値: iniに`host_seat`を書いてあればそのサイド。なければ「おまかせ」。
pub(crate) fn initial_seat(s: &NetSettings) -> higanr_core::wire::SeatWish {
    if s.host_seat_given {
        higanr_core::seat_pick::SeatAsk::plain(s.host_seat).wish
    } else {
        higanr_core::wire::SeatWish::Any
    }
}

/// 本ログ用のメニューのカウンタ（`UiStats`の一部のコピー）。ゲームのスレッドが書き、読み取りのスレッドが読む。
static UI_STATS: [AtomicU32; 7] = [const { AtomicU32::new(0) }; 7];

/// 対戦の後に「妖怪 対 妖怪」へ戻す処理のカウンタ。順に、始めた回数、着いた回数、途中でやめた回数、最後にやめた理由のコード。変わるたびにゲームのスレッドが書く。
static RET_STATS: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];

fn publish_return_stats(st: &net_ui::UiStats) {
    for (a, v) in RET_STATS.iter().zip([
        st.returns,
        st.return_arrived,
        st.return_gave_up,
        st.return_why,
    ]) {
        a.store(v, Ordering::Relaxed);
    }
}

/// 台本の`type=`・`bs=`・`enter=`の文字のうち、入力欄に入れた数と、入力欄が閉じていて捨てた数。単位はUTF-16のコード単位。
/// ゲームのスレッドが書く。実機の検証で台本の文字が届いたかを本ログで見るためのもの。
static TYPED_PUSHED: AtomicU32 = AtomicU32::new(0);
static TYPED_DROPPED: AtomicU32 = AtomicU32::new(0);

/// ゲーム内のメニューを組み込んだがネットワークをまだ一度も開いていないかどうか。計測がネットワークの終わりを待つかどうかの判定に使う。
pub fn net_pending() -> bool {
    UI_ON.load(Ordering::SeqCst) != 0 && NET_ARMED.load(Ordering::SeqCst) == 0
}

/// 台本とアドレスを設定する。読み取りのスレッドで`SCRIPT_ON`が0の間だけ呼べる。断る条件は`arm_io`と同じ。
pub fn arm(script: Script, addrs: GameAddrs, feed_fn: u32, local_fn: u32) -> Result<(), String> {
    arm_io(addrs, feed_fn, local_fn)?;
    // SAFETY: `SCRIPT_ON`が0なのでゲームのスレッドはコンテナに触らない（`EngineCell`のSyncの注。`arm_io`が見た）。
    unsafe { *ENGINE.0.get() = Some(Engine::new(script)) };
    HAS_SCRIPT.store(1, Ordering::SeqCst);
    STATE.store(RunState::Running.code(), Ordering::SeqCst);
    Ok(())
}

/// アドレスと関数の入口だけを設定し、台本は空にする。台本なしでネットワークやメニューを使う実行のため。
/// 読み取りのスレッドで`SCRIPT_ON`が0の間だけ呼べる。直接読むアドレスが読み取れないか関数の入口が0なら断る。
/// 入力の入口はまだ開かない（`start`で開く）。
pub fn arm_io(addrs: GameAddrs, feed_fn: u32, local_fn: u32) -> Result<(), String> {
    if SCRIPT_ON.load(Ordering::SeqCst) != 0 {
        return Err("台本が既に動作中".to_string());
    }
    if feed_fn == 0 || local_fn == 0 {
        return Err(format!(
            "呼ぶ関数のアドレスが 0（feed 0x{feed_fn:08X} / ローカル入力 0x{local_fn:08X}）"
        ));
    }
    for (a, len) in addrs.direct_ranges() {
        if a == 0 || read_own_memory(a, len as usize).is_none() {
            return Err(format!(
                "直接読むアドレス 0x{a:08X}（{len} バイト）が読み取り不能"
            ));
        }
    }
    let [s, p, l, g, m, i0, i1, i2, e, u] = &ADDRS;
    s.store(addrs.supervisor, Ordering::SeqCst);
    p.store(addrs.pause, Ordering::SeqCst);
    l.store(addrs.loading, Ordering::SeqCst);
    g.store(addrs.global_state, Ordering::SeqCst);
    m.store(addrs.main_menu_ptr, Ordering::SeqCst);
    i0.store(addrs.input_managers[0], Ordering::SeqCst);
    i1.store(addrs.input_managers[1], Ordering::SeqCst);
    i2.store(addrs.input_managers[2], Ordering::SeqCst);
    e.store(addrs.match_end_menu, Ordering::SeqCst);
    u.store(addrs.gui_ptr, Ordering::SeqCst);
    FEED_FN.store(feed_fn, Ordering::SeqCst);
    LOCAL_FN.store(local_fn, Ordering::SeqCst);
    // 前の実行のpollの入口を残さない。この後に照合が合えば`arm_poll`が設定する。
    POLL_FN.store(0, Ordering::SeqCst);
    for (a, v) in STATE_SLOTS.iter().zip(PLAYER_SLOTS) {
        a.store(v, Ordering::SeqCst);
    }
    // `SCRIPT_ON`が0なのでゲームのスレッドは記録に書いていない。
    STATE_LOG.reset();
    // SAFETY: `SCRIPT_ON`が0なのでゲームのスレッドはコンテナに触らない（`EngineCell`のSyncの注）。
    unsafe { *ENGINE.0.get() = None };
    HAS_SCRIPT.store(0, Ordering::SeqCst);
    for a in [&STEP, &LINE, &TICKS, &FED] {
        a.store(0, Ordering::SeqCst);
    }
    STATE.store(RunState::Idle.code(), Ordering::SeqCst);
    Ok(())
}

/// 入力の入口を開く（`SCRIPT_ON` = 1）。関数の入口が未設定なら断る。
/// 台本もネットワークもメニューもなければ断る。開いても毎tick Rustを呼ぶだけになる。
pub fn start() -> Result<(), String> {
    if FEED_FN.load(Ordering::SeqCst) == 0 || LOCAL_FN.load(Ordering::SeqCst) == 0 {
        return Err("関数のアドレスが未設定（arm / arm_io の前）".to_string());
    }
    // SAFETY: 読むだけ。`SCRIPT_ON`を1にする前なのでゲームのスレッドはコンテナに触らない。
    if unsafe { (*ENGINE.0.get()).is_none() }
        && NET_ON.load(Ordering::SeqCst) == 0
        && UI_ON.load(Ordering::SeqCst) == 0
    {
        return Err(
            "台本の入れ物が空で、ネットワークもメニューも動作していません（arm か start_net の前）"
                .to_string(),
        );
    }
    SCRIPT_ON.store(1, Ordering::Release);
    Ok(())
}

/// 分岐を閉じる（検査の後始末）。
#[cfg(test)]
pub fn stop() {
    SCRIPT_ON.store(0, Ordering::SeqCst);
    NET_ON.store(0, Ordering::SeqCst);
}

/// 対戦のセッションと、乱数のシードを設定する関数の入口を設定する。
/// 読み取りのスレッドで`SCRIPT_ON`と`NET_ON`が0の間だけ呼べる。準備ができていなければ断る（`check_ready`）。
pub fn arm_net(slot: NetSlot, set_state_fn: u32) -> Result<(), String> {
    arm_net_with(slot, set_state_fn, &net_game::direct_ranges())
}

/// 観戦者のセッションを設定する。呼べる条件と断る条件は`arm_net`と同じ。
pub fn arm_watch(slot: WatchNetSlot, set_state_fn: u32) -> Result<(), String> {
    arm_slot(
        Slot::Watch(Box::new(slot)),
        set_state_fn,
        &net_game::direct_ranges(),
    )
}

/// `arm_net`の中身。`ranges`は読み取れるかを調べる範囲。検査では自分の静的変数か確保されていないアドレスを渡す。
fn arm_net_with(slot: NetSlot, set_state_fn: u32, ranges: &[(u32, u32)]) -> Result<(), String> {
    arm_slot(Slot::Play(Box::new(slot)), set_state_fn, ranges)
}

/// ネットワークのセッションを組み込む準備ができているかどうか。関数の入口・描画だけのフレームの出口が未設定か、直接読み書きするアドレス（`ranges`）が読み取れなければ理由を返す。
/// `arm_slot`と`arm_game_ui`（ネットワークを開く前にメニューを組み込むとき）が呼ぶ。後からセッションを組み込むときはゲームのスレッドなので`not_ready`だけを見る。
fn check_ready(set_state_fn: u32, ranges: &[(u32, u32)]) -> Result<(), String> {
    match not_ready(set_state_fn) {
        None => {}
        Some(NotReady::Fn) => {
            return Err("関数のアドレスが 0（set_state か、arm / arm_io の前）".to_string());
        }
        Some(NotReady::Exit) => {
            return Err("描画だけのフレームの出口が入口に設定されていません".to_string());
        }
    }
    for &(a, len) in ranges {
        if read_own_memory(a, len as usize).is_none() {
            return Err(format!(
                "直接読み書きするアドレス 0x{a:08X}（{len} バイト）が読み取り不能"
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotReady {
    Fn,
    Exit,
}

/// 関数のアドレスと出口が設定されていなければその理由を返す。確保しない・待たない（ゲームのスレッドの`install_slot`が使う）。
/// 直接読むアドレスは起動時に`arm_game_ui`が調べてあるので、ここでは見ない。
fn not_ready(set_state_fn: u32) -> Option<NotReady> {
    if set_state_fn == 0
        || FEED_FN.load(Ordering::SeqCst) == 0
        || LOCAL_FN.load(Ordering::SeqCst) == 0
    {
        return Some(NotReady::Fn);
    }
    if stub::RENDER_ONLY_EXIT.load(Ordering::SeqCst) == 0 {
        return Some(NotReady::Exit);
    }
    None
}

fn arm_slot(slot: Slot, set_state_fn: u32, ranges: &[(u32, u32)]) -> Result<(), String> {
    if SCRIPT_ON.load(Ordering::SeqCst) != 0 || NET_ON.load(Ordering::SeqCst) != 0 {
        return Err("入口の分岐が既に開いています".to_string());
    }
    check_ready(set_state_fn, ranges)?;
    SET_STATE_FN.store(set_state_fn, Ordering::SeqCst);
    GAME_TID.store(0, Ordering::SeqCst);
    // SAFETY: `SCRIPT_ON`と`NET_ON`が0なのでゲームのスレッドはネットワークのセッションに触らない（`NetCell`のSyncの注）。
    unsafe { *NET.0.get() = Some(slot) };
    Ok(())
}

/// 素のpollの入口を設定する（0 = 使わない）。読み取りのスレッドで`arm_io`の後`SCRIPT_ON`を1にする前に呼ぶ。
/// 呼ぶのは`session::run`が`POLL_SITES`の先頭8バイトをth09.exeの実バイトと照合して合ったときだけ。
pub fn arm_poll(addr: u32) {
    POLL_FN.store(addr, Ordering::SeqCst);
}

/// 立ち絵の3つの関数の入口を設定する。読み取りのスレッドで`arm_net`の後`NET_ON`を1にする前に呼ぶ。
/// 1つでも0なら3つとも0にする。一部だけを呼ぶ状態を作らないため。
pub fn arm_portrait(fns: [u32; 3]) {
    let ok = fns.iter().all(|&a| a != 0);
    for (slot, a) in PORTRAIT_FNS.iter().zip(fns) {
        slot.store(if ok { a } else { 0 }, Ordering::SeqCst);
    }
}

/// 受信スレッド。一度開いたらプロセスの終わりまで動かす。
/// ゲーム内のメニューの実行だけは、接続が終わるとワーカーのスレッドが取り出して止め（`relink_tick`）、次の接続を開くスレッドが新しいものを設定する。
/// ゲームのスレッドが触るのはパニックを受けたときの`try_lock` 1回だけ（`bye_after_panic`）。
static RECV: std::sync::Mutex<Option<RecvThread>> = std::sync::Mutex::new(None);

/// ゲームのスレッドの経路でパニックを受けた後に受信スレッドからBYEを送らせる。相手は60秒の沈黙を待たずに切れる。
/// ロックは待たない。取れなければBYEは送らず、相手はこちらの心拍が古くなってPONGが止まってから切れる。
fn bye_after_panic() {
    #[cfg(test)]
    PANIC_BYES.fetch_add(1, Ordering::SeqCst);
    let recv = match RECV.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return,
    };
    if let Some(r) = recv.as_ref() {
        r.say_bye(higanr_core::wire::ByeReason::Cancelled);
    }
}

/// 検査だけ: `bye_after_panic`を呼んだ回数。
#[cfg(test)]
pub(crate) static PANIC_BYES: AtomicU32 = AtomicU32::new(0);

/// ゲームのスレッドの経路（入力の入口・開始のフック・rollbackの走査とPresentの後のフック）でパニックを受けた後始末。
/// ネットワークの経路を閉じて受信スレッドにBYEを送らせる。もう閉じていれば何もしない。
pub(crate) fn net_panicked() {
    if NET_ON.swap(0, Ordering::SeqCst) != 0 {
        NET_PANICKED.store(1, Ordering::SeqCst);
        bye_after_panic();
    }
}

/// ネットワークのセッションを組み込んだことがあるかどうか。読み取りのスレッドが`_net_frames.csv`を開くかどうかの判定に使う。
static NET_ARMED: AtomicU32 = AtomicU32::new(0);

pub fn net_armed() -> bool {
    NET_ARMED.load(Ordering::SeqCst) != 0
}

/// ネットワークを動かす（`NET_ON` = 1）。`arm_net`より後、入力の分岐（`start`）より前に呼ぶ。
pub fn start_net() -> Result<(), String> {
    // SAFETY: 読むだけ。`NET_ON`を1にする前なのでゲームのスレッドはネットワークのセッションに触らない。
    if unsafe { (*NET.0.get()).is_none() } {
        if UI_ON.load(Ordering::SeqCst) != 0 {
            // ゲーム内のメニューだけの実行。`NET_ON`はメニューからネットワークを開いてセッションを組み込むときに1にする。
            return Ok(());
        }
        return Err("ネットワークのセッションが空（arm_net の前）".to_string());
    }
    install_head_wait();
    NET_ON.store(1, Ordering::Release);
    Ok(())
}

pub fn progress() -> Progress {
    let l = |a: &AtomicU32| a.load(Ordering::Acquire);
    Progress {
        state: RunState::from_code(l(&STATE)),
        step: l(&STEP),
        line: l(&LINE),
        ticks: l(&TICKS),
        fed: l(&FED),
        on: l(&SCRIPT_ON) != 0,
    }
}

// ---- 台本のファイル（読み取りのスレッド）----

/// DLLのフォルダの台本の名前。
pub const SCRIPT_FILE: &str = "script.txt";
/// 移した先の名前の末尾（本ログの名前の先頭に付ける）。
pub const SCRIPT_SUFFIX: &str = "_script.txt";

/// rollbackを設置する前にゲームのスレッドのIDが分かるのを待つ上限（ms）。IDは最初のtickの記録から取る。
/// ゲームが最初のtickを実行するのは起動時の読み込みの後。処理が混んでいるPCでは50秒近くかかることがある。
/// 待つのは読み取りのスレッドだけでゲームは止まらない。分からないままならrollbackは設置せずdelay方式を名乗る。
const RB_TID_WAIT_MS: u64 = 120_000;

/// `ScriptHost`の本物。起動時に台本とiniを読み、メニュー・ネットワーク・rollback・自動保存などを組み込む。
pub struct RealScriptHost {
    pub dll_dir: Option<PathBuf>,
    pub run_path: Option<PathBuf>,
    /// ゲームのフォルダ（exeのフォルダ）。ここと同じかその下のファイルには触らない。
    pub exe_dir: Option<PathBuf>,
}

impl RealScriptHost {
    /// 起動の途中でiniだけを読むときの形（`module`は自分のDLL）。
    pub fn at_startup(module: HMODULE) -> RealScriptHost {
        let parent = |m: HMODULE| module_path(m)?.parent().map(Path::to_path_buf);
        RealScriptHost {
            dll_dir: parent(module),
            run_path: None,
            exe_dir: parent(core::ptr::null_mut()),
        }
    }

    /// `dir`がゲームのフォルダかその下なら断る。ゲームのファイルに触らないため。
    fn guard(&self, dir: &Path) -> Result<(), String> {
        let exe = self
            .exe_dir
            .as_ref()
            .ok_or("exe のフォルダが不明なのでゲームのフォルダの外かチェックできません")?;
        if is_same_or_inside(&dir.to_string_lossy(), &exe.to_string_lossy()) {
            return Err(format!(
                "{} が exe のフォルダの中なので触りません",
                dir.display()
            ));
        }
        Ok(())
    }

    /// 台本の場所（ローダーの`--script`が環境変数で渡したパスか、DLLのフォルダの`script.txt`）。
    fn script_location(&self) -> Result<crate::net_config::Located, String> {
        let env = higanr_core::script::PATH_ENV;
        crate::net_config::locate(
            env,
            std::env::var_os(env).as_deref(),
            self.dll_dir.as_deref(),
            SCRIPT_FILE,
        )
    }

    /// 対戦のrollbackを設置する（`ScriptHost::arm_rollback`の本体）。観戦者の早送りに使う走査のcallは呼び出し元が書く。戻り値: 設置できたかどうか
    fn arm_rollback_play(
        &mut self,
        s: &NetSettings,
        hook_env: &mut dyn crate::detour::DetourEnv,
        forbidden: &[higanr_core::patch::AddrRange],
        out: &mut dyn std::io::Write,
    ) -> bool {
        let wish = install_wish(s);
        if wish != higanr_core::wire::Mode::Rollback {
            return crate::rollback_play_win::arm(wish, 0, hook_env, forbidden, None, out);
        }
        // 確保の向け先をゲームのスレッドだけ変えるのでそのIDが要る。ゲームが動き出して最初のtickを記録するまで待つ。
        let tid = crate::alloc_sites::wait_game_thread_id(RB_TID_WAIT_MS);
        let armed = crate::rollback_play_win::arm(
            wish,
            crate::rollback_play_win::DEFAULT_ARENA_BYTES,
            hook_env,
            forbidden,
            tid,
            out,
        );
        if !armed {
            return false;
        }
        // 被弾音・カットインの音の鳴らし方（iniの`rollback_hit_se`・`rollback_cutin_se`）。マッチの前に1回。
        let _ = crate::rollback_play_win::with_play(|st, _| {
            st.set_hit_se(s.rollback_hit_se);
            st.set_cutin_se(s.rollback_cutin_se);
        });
        // Presentの後のフックは、ペースの設置がPresentのcallを書いたときだけ呼ばれる。
        // 書いていなければ、状態のコピーと進め直しは入力の地点で止まっている間にしか起きない。
        // 正しさは変わらないが止まる回数と処理の時間が増える。
        if crate::pacing_win::PRESENT_ORIGINAL.load(Ordering::Acquire) == 0 {
            let _ = writeln!(
                out,
                "巻き戻し（製品の処理フロー）: Present の call が書かれていない（[pacing] が入っていない）ので Present の後の手順は呼ばれません。進め直しは止まっている間の入力のフック地点だけになります。"
            );
        }
        install_rollback_wiring();
        true
    }

    /// iniの場所。ローダーの`--ini`が環境変数で渡したパスか、DLLのフォルダの`HiganRTool.ini`。
    fn ini_location(&self) -> Result<crate::net_config::Located, String> {
        let env = higanr_core::ini::PATH_ENV;
        crate::net_config::locate(
            env,
            std::env::var_os(env).as_deref(),
            self.dll_dir.as_deref(),
            crate::net_config::INI_FILE,
        )
    }

    /// 利用者へ配布するバージョンでiniがなければ既定を書き出す（起動時に1回。`ini_seed`）。
    /// 場所が決まらないなら何もしない（読む側が同じ理由で断る）。
    pub(crate) fn seed_default_ini(&self, default: Option<&str>) -> crate::ini_seed::Seed {
        match self.ini_location() {
            Ok(loc) => crate::ini_seed::seed_process(&loc, default),
            Err(_) => crate::ini_seed::Seed::Skipped,
        }
    }

    fn source(&self) -> Result<PathBuf, String> {
        let loc = self.script_location()?;
        let dir = loc.path.parent().ok_or("台本のフォルダが不明")?;
        self.guard(dir)?;
        Ok(loc.path)
    }

    fn dest(&self) -> Result<(PathBuf, String), String> {
        let log = self.run_path.as_ref().ok_or("本ログの場所が未決定")?;
        let dir = log.parent().ok_or("本ログのフォルダが不明")?;
        self.guard(dir)?;
        let log_name = log
            .file_name()
            .ok_or("本ログの名前が不明")?
            .to_string_lossy();
        let name = side_file_name(&log_name, SCRIPT_SUFFIX);
        Ok((dir.join(&name), name))
    }
}

impl ScriptHost for RealScriptHost {
    fn read_script(&mut self) -> Result<Option<Vec<u8>>, String> {
        let src = self.source()?;
        match std::fs::read(&src) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{} 読み込み不能: {e}", src.display())),
        }
    }

    fn move_script(&mut self) -> Result<String, String> {
        // ローダーが渡した台本は移さない。`session::load_script`はそのときこの関数を呼ばないので念のためのチェック。
        if self.script_location()?.from_env.is_some() {
            return Err("ローダーが渡した台本は移動しません".to_string());
        }
        let src = self.source()?;
        let (to, name) = self.dest()?;
        move_no_replace(&src, &to).map_err(|code| {
            format!(
                "{} を {} へ移動不能（GetLastError = {code}）",
                src.display(),
                to.display()
            )
        })?;
        Ok(name)
    }

    fn prepare_shots(&mut self) -> Result<(), String> {
        shot_win::prepare(D3D8_DEVICE_PTR, D3D8_PRESENT_PARAMS)
    }

    fn arm(&mut self, script: Script, feed_fn: u32, local_fn: u32) -> Result<(), String> {
        arm(script, GameAddrs::th09(), feed_fn, local_fn)
    }

    fn arm_io(&mut self, feed_fn: u32, local_fn: u32) -> Result<(), String> {
        arm_io(GameAddrs::th09(), feed_fn, local_fn)
    }

    fn shots_on(&mut self) {
        shot_win::set_on();
    }

    fn start(&mut self) -> Result<(), String> {
        start()
    }

    fn read_net_ini(&mut self) -> Result<Option<String>, String> {
        Ok(self.read_net_ini_noted()?.map(|(text, _)| text))
    }

    fn read_net_ini_noted(
        &mut self,
    ) -> Result<Option<(String, Vec<higanr_core::ini_lenient::IniNote>)>, String> {
        // 読むだけ（台本と違って移さない）。
        let loc = self.ini_location()?;
        Ok(read_ini_cleaned(&loc, crate::ini_seed::fallback())?.map(|c| (c.text, c.notes)))
    }

    fn ini_origin(&self) -> String {
        match self.ini_location() {
            Ok(l) => l.text(),
            Err(e) => format!("置き場が決まらない（{e}）"),
        }
    }

    fn explicit_script(&self) -> Option<String> {
        match self.script_location() {
            Ok(l) if l.from_env.is_some() => Some(l.text()),
            // 場所が決まらないなら先に呼ばれる`read_script`が同じ理由で断っている（ここへは来ない）。
            Ok(_) | Err(_) => None,
        }
    }

    fn arm_net(&mut self, s: &NetSettings, set_state_fn: u32) -> Result<String, String> {
        // 接続コードのフォルダ（DLLのフォルダの`code\`かiniの`code_dir`）。ゲームのフォルダの中なら開かない。
        let code_dir = match s.code_side {
            None => None,
            Some(_) => {
                let d = net_code::code_dir(self.dll_dir.as_deref(), s.code_dir.as_deref())?;
                self.guard(&d)?;
                Some(d)
            }
        };
        // ゲーム内のメニューの実行はネットワークを開かずにメニューだけを組み込む。
        // 観戦のホストは観戦者へルームで配信しファイルを使わないので、下にある観戦用のコードのフォルダのチェックは要らない。
        if s.code_side == Some(CodeSide::Game) {
            let ini_path = self.ini_location().ok().map(|l| l.path);
            return arm_game_ui(s, set_state_fn, code_dir, ini_path);
        }
        // 観戦用のコードのフォルダ。`[spectate] code_dir`、`[netplay]`の`code_dir`、DLLのフォルダの`code`の順で、先にあるものを使う。
        // ゲームのフォルダの中なら開かない。
        let spectate_dir = match s.spectate.as_ref() {
            None => None,
            Some(sp) => {
                let setting = sp.code_dir.as_deref().or(s.code_dir.as_deref());
                let d = net_code::code_dir(self.dll_dir.as_deref(), setting)?;
                self.guard(&d)?;
                Some(d)
            }
        };
        open_net(s, set_state_fn, code_dir, spectate_dir)
    }

    fn migrate_legacy(&mut self) -> Vec<String> {
        // 以前のバージョンが接続コードのフォルダに保存していた名前とルーム名をiniへ移す。
        // フォルダがゲームのフォルダの中なら触らない（`arm_net`と同じガード）。
        let Ok(loc) = self.ini_location() else {
            return Vec::new();
        };
        let setting =
            higanr_core::ini_store::get(&loc.path, crate::net_config::SECTION, "code_dir");
        let Ok(dir) = net_code::code_dir(self.dll_dir.as_deref(), setting.as_deref()) else {
            return Vec::new();
        };
        if self.guard(&dir).is_err() {
            return Vec::new();
        }
        crate::ini_save::migrate_legacy(&loc.path, &dir)
    }

    fn os_langid(&mut self) -> u16 {
        crate::ui_lang_win::os_ui_langid()
    }

    fn start_net(&mut self) -> Result<(), String> {
        start_net()
    }

    fn arm_portrait(&mut self, fns: [u32; 3]) {
        arm_portrait(fns)
    }

    fn arm_poll(&mut self, addr: u32) {
        arm_poll(addr)
    }

    fn arm_rollback(
        &mut self,
        s: &NetSettings,
        hook_env: &mut dyn crate::detour::DetourEnv,
        forbidden: &[higanr_core::patch::AddrRange],
        out: &mut dyn std::io::Write,
    ) -> bool {
        let played = self.arm_rollback_play(s, hook_env, forbidden, out);
        // 観戦者の実行はマッチの同期方式に関わらず走査のcallを書く。観戦者の早送りに使うため。rollbackの設置で書いてあれば何もしない。
        // ゲーム内のメニューで後から「ルームで観戦」を選ぶ場合はネットワークを開くとき（`open_watch_net`）に書く。
        // 起動時には観戦か対戦か分からないためここでは書かない。
        if s.code_side == Some(CodeSide::Spectate) {
            arm_watch_scan(hook_env, forbidden, out);
        }
        played
    }

    fn pacing_host(&mut self) -> Option<Box<dyn crate::pacing::PacingHost>> {
        // ペースと時刻の記録（iniはネットワークと同じDLLのフォルダのHiganRTool.ini、CSVは本ログの隣）。
        Some(Box::new(crate::pacing_win::RealPacingHost::new(
            self.dll_dir.clone(),
            self.run_path.clone(),
            self.exe_dir.clone(),
        )))
    }

    fn overlay_host(&mut self) -> Option<Box<dyn crate::overlay::OverlayHost>> {
        // 文字の描画（`[overlay]`はネットワークと同じini。読むだけ）。
        let ini = self.read_net_ini();
        crate::end_outline_win::configure(ini.as_ref().ok().and_then(|t| t.as_deref()));
        Some(Box::new(crate::overlay_win::RealOverlayHost::new(ini)))
    }

    fn arm_replay(&mut self, net: Option<&NetSettings>) -> Result<Option<String>, String> {
        // リプレイ再生の監視は自動保存の設定（`[replay]`）に関わらず有効にする。監視がないと比べる材料がないので、有効にできない理由は本ログに残す。
        match crate::replay_watch_win::arm() {
            Ok(()) => crate::main_log::push_detail(
                "再生の監視: 設置しました（再生したマッチの決着の値を1行ずつ書きます）",
            ),
            Err(why) => crate::main_log::push(format!("再生の監視: 入れられません（{why}）。")),
        }
        // `[replay]`はネットワークと同じini（DLLのフォルダ）にある。読むだけ。
        let text = self.read_net_ini()?;
        crate::replay_save_win::arm(
            text.as_deref(),
            net,
            self.run_path.as_deref(),
            self.exe_dir.as_deref(),
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    //! 本物の入力の入口を検査のプロセスの中で通す。
    //! ゲームのメモリ・feed・ローカル入力は偽物を使う。
    //! 偽のfeedは本物と同じfastcallで、偽のInputManagerを模型（`input_model`）どおりに動かし、呼ばれた順を残す。
    use super::game_io::{real_io, write_own, write_own_u32};
    use super::lan::lan_note;
    use super::log_text::{RbCounts, rollback_text_with};
    use super::net_close::{
        CLOSING, Closing, LINKS_CLOSED, PAST_LINKS, PAST_WATCHES, RELINK_GRACE, RELINK_STARTED,
        Released, SPECTATE_AFTER, WATCHES_CLOSED, close_watch, closed_spectate_text,
        relink_tick_with,
    };
    use super::net_open::{
        CODE_WATCH, FORCE_SPECTATE_OPEN, OPEN_BUSY, OPEN_CLOSING, OPEN_DONE, OPEN_IDLE, OPEN_INFO,
        OPEN_REOPEN, OPEN_STATE, OPEN_TRIES, PENDING, Pending, SPECTATE_REFUSED, SPECTATE_REQUESTS,
        install_slot, menu_net, menu_net_of, open_job, open_watch_net, play_config, poll_pending,
        request_open, request_spectate, wait_text, watch_target,
    };
    use super::rb_hooks::{head_wait_hook, head_wait_slot, watch_slot_for_scan};
    use super::tick::{close_after_script, publish_script_step, save_view, watch_return};
    use super::ui_tick::game_ui;
    use super::*;
    use crate::feeds::{FEED_RING, IM_BYTES};
    use crate::feeds::{FeedChecker, FeedRead, im_from_bytes, im_to_bytes};
    use crate::net_code_game::{self, GameUi};
    use crate::net_game::{NetGame, NetIo, ScriptStep};
    use crate::net_portrait::PortraitCall;
    use crate::net_udp;
    use crate::net_watch::NET_STATUS;
    use crate::netplay::Game;
    use crate::netplay::{self, Action};
    use crate::scripted::TickIo;
    use crate::spectate_host;
    use crate::spectate_watch::{WATCH_MARGIN_FRAMES, WATCH_STATUS, WatchConfig, WatchSlot};
    use crate::stub::testkit::{
        AFTER, PRE_ESP, REAL_HOOK_TESTS, REG_EBP, REG_EBX, REG_EDI, TARGET_HITS, call_with_regs,
        fake_exit_addr, fake_on_tick_addr, fake_this_addr, load, seen_target_addr, set_fake,
    };
    use crate::stub::{
        next_seq, set_copy_table, set_original_target, set_render_only_exit, set_window,
    };
    use crate::th09_addr::{PLAYER_GAUGE, PLAYER_INV_TIMER_F, PLAYER_INV_TIMER_I, PLAYER_LIFE};
    use crate::trial_summary::MenuNet;
    use core::sync::atomic::AtomicU8;
    use higanr_core::input_model::{InputState, keys};
    use higanr_core::net_menu::{CodeState, Event, Note};
    use higanr_core::script::Status;
    use higanr_core::script::parse;
    use std::net::SocketAddr;

    pub(crate) static FAKE_DATA: [AtomicU32; 6] = [const { AtomicU32::new(0) }; 6];
    pub(crate) static FAKE_IMS: [[AtomicU8; IM_BYTES]; 3] =
        [const { [const { AtomicU8::new(0) }; IM_BYTES] }; 3];
    static FEED_LOG: [AtomicU32; 64] = [const { AtomicU32::new(0) }; 64];
    static FEED_N: AtomicU32 = AtomicU32::new(0);
    static LOCAL_N: AtomicU32 = AtomicU32::new(0);
    const LOCAL_VALUE: u32 = 0xBEEF_0033;

    fn im_state(i: usize) -> InputState {
        let b: [u8; IM_BYTES] = core::array::from_fn(|j| FAKE_IMS[i][j].load(Ordering::SeqCst));
        im_from_bytes(&b)
    }

    fn set_im(i: usize, s: &InputState) {
        for (a, v) in FAKE_IMS[i].iter().zip(im_to_bytes(s)) {
            a.store(v, Ordering::SeqCst);
        }
    }

    extern "fastcall" fn fake_feed(index: u32, word: u32) {
        let n = FEED_N.fetch_add(1, Ordering::SeqCst) as usize;
        if let Some(a) = FEED_LOG.get(n) {
            a.store(index << 16 | (word & 0xFFFF), Ordering::SeqCst);
        }
        if let Some(i) = [0usize, 1, 2].into_iter().find(|&i| i as u32 == index) {
            let mut s = im_state(i);
            s.feed(word as u16);
            set_im(i, &s);
        }
    }

    static LOCAL_OVERRIDE: AtomicU32 = AtomicU32::new(u32::MAX);

    extern "C" fn fake_local() -> u32 {
        LOCAL_N.fetch_add(1, Ordering::SeqCst);
        match LOCAL_OVERRIDE.load(Ordering::SeqCst) {
            u32::MAX => LOCAL_VALUE,
            w => w,
        }
    }

    pub(crate) fn fake_addrs() -> GameAddrs {
        let a = |x: &'static AtomicU32| x as *const AtomicU32 as usize as u32;
        GameAddrs {
            supervisor: fake_this_addr(),
            pause: a(&FAKE_DATA[0]),
            loading: a(&FAKE_DATA[1]),
            global_state: a(&FAKE_DATA[2]),
            main_menu_ptr: a(&FAKE_DATA[3]),
            input_managers: core::array::from_fn(|i| FAKE_IMS[i].as_ptr() as usize as u32),
            match_end_menu: a(&FAKE_DATA[4]),
            gui_ptr: a(&FAKE_DATA[5]),
        }
    }

    pub(crate) fn feed_fn_addr() -> u32 {
        fake_feed as *const () as usize as u32
    }
    pub(crate) fn local_fn_addr() -> u32 {
        fake_local as *const () as usize as u32
    }

    pub(super) fn prepare_entry(scene: u32) {
        stop();
        shot_win::set_off();
        set_original_target(seen_target_addr());
        set_window(0);
        assert!(set_copy_table(&[]));
        set_render_only_exit(0);
        set_fake(1, scene, scene, 1.0, 2.0);
        for a in FAKE_DATA.iter() {
            a.store(0, Ordering::SeqCst);
        }
        for i in 0..3 {
            set_im(i, &InputState::new());
        }
        FEED_N.store(0, Ordering::SeqCst);
    }

    fn feed_log() -> Vec<(u32, u32)> {
        let n = FEED_N.load(Ordering::SeqCst) as usize;
        FEED_LOG[..n.min(64)]
            .iter()
            .map(|a| {
                let v = a.load(Ordering::SeqCst);
                (v >> 16, v & 0xFFFF)
            })
            .collect()
    }

    #[test]
    fn entry_runs_the_script_through_the_real_hook() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        let script = parse("scene=3 wait=1 p1=Z+UP p2=X hold=2\n").unwrap();
        arm(script, fake_addrs(), feed_fn_addr(), local_fn_addr()).expect("arm");
        start().expect("start");
        let ring0 = FEED_RING.next_seq();
        let local0 = LOCAL_N.load(Ordering::SeqCst);
        let mut ks = Vec::new();
        let want_feed: [&[(u32, u32)]; 5] = [
            &[(0, 0), (1, 0), (2, 0)],
            &[(0, 0x11), (1, 0x02), (2, 0x13)],
            &[(0, 0x11), (1, 0x02), (2, 0x13)],
            &[],
            &[],
        ];
        for (t, want) in want_feed.iter().enumerate() {
            FEED_N.store(0, Ordering::SeqCst);
            let hits0 = TARGET_HITS.load(Ordering::SeqCst);
            let ticks0 = progress().ticks;
            ks.push(next_seq());
            call_with_regs(fake_on_tick_addr());
            assert_eq!(feed_log(), want.to_vec(), "tick {}: feed の順", t + 1);
            let went_orig = TARGET_HITS.load(Ordering::SeqCst) - hits0;
            assert_eq!(
                went_orig,
                u32::from(want.is_empty()),
                "tick {}: 元の飛び先へ行った回数",
                t + 1
            );
            let after = load(&AFTER);
            assert_eq!(
                after[0],
                1,
                "tick {}: fake_on_tick の続きへ戻っていない",
                t + 1
            );
            assert_eq!(after[3], REG_EBX, "tick {}: ebx", t + 1);
            assert_eq!(after[4], fake_this_addr(), "tick {}: esi", t + 1);
            assert_eq!(after[5], REG_EDI, "tick {}: edi", t + 1);
            assert_eq!(after[6], REG_EBP, "tick {}: ebp", t + 1);
            assert_eq!(
                after[7],
                PRE_ESP.load(Ordering::SeqCst),
                "tick {}: esp",
                t + 1
            );
            let called = progress().ticks - ticks0;
            assert_eq!(called, u32::from(t < 4), "tick {}: 台本を呼んだ回数", t + 1);
        }
        assert_eq!(
            LOCAL_N.load(Ordering::SeqCst) - local0,
            3,
            "ローカル入力は押した 3 tick に 1 回ずつ"
        );
        let p = progress();
        assert_eq!((p.state, p.fed, p.on), (RunState::Done, 3, false));
        assert_eq!(SCRIPT_ON.load(Ordering::SeqCst), 0);
        let mut c = FeedChecker::default();
        for (j, seq) in (ring0..FEED_RING.next_seq()).enumerate() {
            let FeedRead::Record(r) = FEED_RING.read(seq) else {
                panic!("feed のリングバッファの {seq} が読めない");
            };
            assert_eq!(r.k, ks[j], "記録の k");
            assert_eq!(r.local, LOCAL_VALUE as u16);
            assert_eq!(c.check(&r).im, [0; 3], "記録 {j}");
        }
        assert_eq!(c.records, 3);
        assert_eq!((c.cont_pairs, c.cont_breaks), (2, 0));
        assert_eq!(im_state(0).cur, keys::Z | keys::UP);
        assert_eq!(im_state(0).cnt[0], 2);
        assert_eq!(im_state(2).cur, 0x13);
    }

    #[test]
    fn entry_routes_each_return_value() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        arm(
            parse("scene=3 wait=100 p1=Z\n").unwrap(),
            fake_addrs(),
            feed_fn_addr(),
            local_fn_addr(),
        )
        .unwrap();
        start().unwrap();
        let cases = [
            (0, fake_exit_addr(), 1, 1),
            (1, fake_exit_addr(), 1, 0),
            (2, fake_exit_addr(), 3, 0),
            (2, 0, 1, 0),
        ];
        for (ret, exit, want_eax, want_hits) in cases {
            set_render_only_exit(exit);
            FORCE_RET.store(ret + 1, Ordering::SeqCst);
            let hits0 = TARGET_HITS.load(Ordering::SeqCst);
            call_with_regs(fake_on_tick_addr());
            let after = load(&AFTER);
            let what = format!("戻り値 {ret}・出口 0x{exit:X}");
            assert_eq!(after[0], want_eax, "{what}: on_tick が返した値");
            assert_eq!(
                TARGET_HITS.load(Ordering::SeqCst) - hits0,
                want_hits,
                "{what}: 元の飛び先"
            );
            assert_eq!(after[3], REG_EBX, "{what}: ebx");
            assert_eq!(after[4], fake_this_addr(), "{what}: esi");
            assert_eq!(after[5], REG_EDI, "{what}: edi");
            assert_eq!(after[6], REG_EBP, "{what}: ebp");
            assert_eq!(after[7], PRE_ESP.load(Ordering::SeqCst), "{what}: esp");
            assert_eq!(
                FORCE_RET.load(Ordering::SeqCst),
                0,
                "{what}: 口を使っていない"
            );
        }
        set_render_only_exit(0);
        stop();
    }

    /// 入力の入口の戻り値（0でなければツールが入力を占有した）と台本の有なから、P・Homeの押下を取るかどうかが決まる（`shot_tick`）。
    #[test]
    fn shot_press_is_taken_only_on_ticks_the_tool_holds_and_never_in_a_scripted_run() {
        use crate::pacing_win::PRESENT_ORIGINAL;
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let old = PRESENT_ORIGINAL.swap(1, Ordering::SeqCst);
        let tick = |ret: u32, down: Option<bool>| {
            crate::shot_key_win::test_set_down(down);
            FORCE_RET.store(ret + 1, Ordering::SeqCst);
            assert_eq!(script_on_tick(7), ret);
        };
        let press = |hold: u32| {
            tick(hold, Some(false));
            tick(hold, Some(true));
            crate::shot_key_win::test_pending()
        };

        // 台本のない実行（arm_io）。
        prepare_entry(3);
        arm_io(fake_addrs(), feed_fn_addr(), local_fn_addr()).unwrap();
        SCRIPT_ON.store(1, Ordering::SeqCst);
        crate::shot_key_win::test_enable(true);
        assert!(!press(0), "ツールが握っていない tick（戻り値 0）で取った");
        assert!(press(1), "feed した tick（戻り値 1）で取れない");
        tick(0, Some(true));
        assert!(
            !crate::shot_key_win::test_pending(),
            "握っていない tick の後に持ち越しが残った"
        );
        assert!(press(2), "描画だけの tick（戻り値 2）で取れない");
        // 進め直しのtickは読まない。
        crate::shot_key_win::test_enable(true);
        crate::rollback_play_win::RESIM_TICK.store(1, Ordering::SeqCst);
        let in_resim = press(1);
        crate::rollback_play_win::RESIM_TICK.store(0, Ordering::SeqCst);
        assert!(!in_resim, "進め直しの回で読んだ");
        // 差し替え口を設定できなかった実行（PRESENT_ORIGINALが0）は読まない。
        crate::shot_key_win::test_enable(true);
        PRESENT_ORIGINAL.store(0, Ordering::SeqCst);
        assert!(!press(1), "Present の差し替え口が無いのに読んだ");
        PRESENT_ORIGINAL.store(1, Ordering::SeqCst);
        // 読んではいけない間（前面が別のアプリなど）は取らない。
        crate::shot_key_win::test_enable(true);
        tick(1, Some(false));
        tick(1, None);
        tick(1, Some(true));
        assert!(!crate::shot_key_win::test_pending());

        // 台本の付いた実行（arm）は、本物のキーを読まない。
        stop();
        prepare_entry(3);
        arm(
            parse("scene=3 wait=100 p1=Z\n").unwrap(),
            fake_addrs(),
            feed_fn_addr(),
            local_fn_addr(),
        )
        .unwrap();
        start().unwrap();
        crate::shot_key_win::test_enable(true);
        assert!(!press(1), "台本の実行で押下を取った");
        // 台本のコンテナを空にし直す（arm_io）とまた取る。
        stop();
        arm_io(fake_addrs(), feed_fn_addr(), local_fn_addr()).unwrap();
        SCRIPT_ON.store(1, Ordering::SeqCst);
        crate::shot_key_win::test_enable(true);
        assert!(press(1), "arm_io の後に取れない（台本の旗が残った）");

        crate::shot_key_win::test_enable(false);
        PRESENT_ORIGINAL.store(old, Ordering::SeqCst);
        stop();
    }

    #[test]
    fn arm_net_refuses_bad_setups() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        let slot = || {
            let peer = std::net::SocketAddr::from(([127, 0, 0, 1], 9));
            let (mut net, th) =
                net_udp::open(std::net::SocketAddr::from(([127, 0, 0, 1], 0)), &[peer]).unwrap();
            let cfg = higanr_core::link::Config::single(
                higanr_core::handshake::Config {
                    session_id: 1,
                    role_nonce: 1,
                    latency: 2,
                    name: higanr_core::handshake::Name::new("t"),
                    host_seat: higanr_core::wire::Seat::P1,
                },
                higanr_core::auth::Secret([1; 16]),
                peer,
                higanr_core::seal::KeySeed([0x4B; 32]),
            );
            let np = NetPlay::new(cfg, netplay::Config::default(), &mut net);
            (NetSlot { np, net }, th)
        };
        FEED_FN.store(0, Ordering::SeqCst);
        // SAFETY: 分岐は閉じている（`prepare_entry`）。検査はREAL_HOOK_TESTSの下で1本ずつ。
        unsafe { *ENGINE.0.get() = None };
        let (s, _t) = slot();
        assert!(arm_net(s, 0x1234).unwrap_err().contains("関数のアドレス"));
        arm(
            parse("scene=3 p1=Z\n").unwrap(),
            fake_addrs(),
            feed_fn_addr(),
            local_fn_addr(),
        )
        .unwrap();
        let (s, _t) = slot();
        assert!(arm_net(s, 0).unwrap_err().contains("関数のアドレス"));
        set_render_only_exit(0);
        let (s, _t) = slot();
        assert!(arm_net(s, 0x1234).unwrap_err().contains("出口"));
        set_render_only_exit(crate::stub::testkit::fake_exit_addr());
        start().unwrap();
        let (s, _t) = slot();
        assert!(arm_net(s, 0x1234).unwrap_err().contains("既に開いています"));
        stop();
        let (s, _t) = slot();
        let e = arm_net_with(s, 0x1234, &[(0x10, 4)]).unwrap_err();
        assert!(
            e.contains("0x00000010") && e.contains("読み取り不能"),
            "{e}"
        );
        // SAFETY: 読むだけ。分岐は閉じている。
        assert!(unsafe { (*NET.0.get()).is_none() });
        assert!(start_net().is_err(), "セッションが無いのに動かした");
        assert_eq!(NET_ON.load(Ordering::SeqCst), 0);
        let (s, _t) = slot();
        let here = &FAKE_DATA as *const _ as usize as u32;
        arm_net_with(s, 0x1234, &[(here, 16)]).expect("揃ったのに置かない");
        assert_eq!(SET_STATE_FN.load(Ordering::SeqCst), 0x1234);
        start_net().expect("置いたのに動かせない");
        assert_eq!(NET_ON.load(Ordering::SeqCst), 1);
        let (s, _t) = slot();
        assert!(arm_net_with(s, 0x1234, &[(here, 16)]).is_err());
        NET_ON.store(0, Ordering::SeqCst);
        // SAFETY: 分岐は閉じている。検査はREAL_HOOK_TESTSの下で1本ずつ。
        unsafe { *NET.0.get() = None };
        SET_STATE_FN.store(0, Ordering::SeqCst);
        set_render_only_exit(0);
    }

    static PORTRAIT_SEEN: [AtomicU32; 5] = [const { AtomicU32::new(0) }; 5];
    static PORTRAIT_ORDER: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];
    static PORTRAIT_N: AtomicU32 = AtomicU32::new(0);

    fn portrait_saw(which: u32, all: [u32; 5]) {
        let n = PORTRAIT_N.fetch_add(1, Ordering::SeqCst) as usize;
        if let Some(a) = PORTRAIT_ORDER.get(n) {
            a.store(which + 1, Ordering::SeqCst);
        }
        for (s, v) in PORTRAIT_SEEN.iter().zip(all) {
            s.store(v, Ordering::SeqCst);
        }
    }

    extern "thiscall" fn fake_portrait_0(m: u32, a: u32, b: u32, c: u32, d: u32) {
        portrait_saw(0, [m, a, b, c, d]);
    }
    extern "thiscall" fn fake_portrait_1(m: u32, a: u32, b: u32, c: u32, d: u32) {
        portrait_saw(1, [m, a, b, c, d]);
    }
    extern "thiscall" fn fake_portrait_2(m: u32, a: u32, b: u32, c: u32, d: u32) {
        portrait_saw(2, [m, a, b, c, d]);
    }

    #[test]
    fn portrait_calls_reach_the_right_function_with_thiscall() {
        use crate::net_portrait::PortraitFn;
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let addrs = [
            fake_portrait_0 as *const () as usize as u32,
            fake_portrait_1 as *const () as usize as u32,
            fake_portrait_2 as *const () as usize as u32,
        ];
        FEED_FN.store(feed_fn_addr(), Ordering::SeqCst);
        LOCAL_FN.store(local_fn_addr(), Ordering::SeqCst);
        arm_portrait([addrs[0], 0, addrs[2]]);
        assert!(!real_io().unwrap().portrait_armed());
        assert_eq!(
            [0, 1, 2].map(|i| PORTRAIT_FNS[i].load(Ordering::SeqCst)),
            [0, 0, 0]
        );
        PORTRAIT_N.store(0, Ordering::SeqCst);
        real_io().unwrap().call_portrait(
            0x0500_0000,
            PortraitCall {
                f: PortraitFn::Slide,
                args: [1, 2, 3, 4],
            },
        );
        assert_eq!(
            PORTRAIT_N.load(Ordering::SeqCst),
            0,
            "照合していないのに呼んだ"
        );
        arm_portrait(addrs);
        let mut io = real_io().unwrap();
        assert!(io.portrait_armed());
        let calls = [
            (PortraitFn::SlideBack, [0x11, 0x5C, 0x10, 2]),
            (PortraitFn::Marker, [1, 0x22, 0x33, 0x004A_1E2C]),
            (PortraitFn::Slide, [0x44, 0x3D, 0x10, 2]),
        ];
        for (f, args) in calls {
            io.call_portrait(0x0500_0000, PortraitCall { f, args });
            let seen = [0, 1, 2, 3, 4].map(|i| PORTRAIT_SEEN[i].load(Ordering::SeqCst));
            assert_eq!(
                seen,
                [0x0500_0000, args[0], args[1], args[2], args[3]],
                "{f:?}"
            );
        }
        let order = [0, 1, 2].map(|i| PORTRAIT_ORDER[i].load(Ordering::SeqCst));
        assert_eq!(
            order,
            [2, 3, 1],
            "SlideBack → 番号 1、Marker → 2、Slide → 0（+1 で記録）"
        );
        io.call_portrait(
            0,
            PortraitCall {
                f: PortraitFn::Slide,
                args: [0; 4],
            },
        );
        assert_eq!(PORTRAIT_N.load(Ordering::SeqCst), 3);
        arm_portrait([0, 0, 0]);
        FEED_FN.store(0, Ordering::SeqCst);
        LOCAL_FN.store(0, Ordering::SeqCst);
    }

    static POLL_N: AtomicU32 = AtomicU32::new(0);
    static POLL_SEAT: AtomicU32 = AtomicU32::new(u32::MAX);
    /// 偽のpollが返す値（上位16ビットは捨てられるはず）。
    const POLL_VALUE: u32 = 0xDEAD_1234;

    /// 偽のpoll（ゲームのpollと同じfastcall・引数1つ）。
    /// 本物と同じくInputManager[サイド]の`IM_BYTES`バイトの全部（最後の1バイトまで）を、元の値と必ず違う値で書き散らす。
    extern "fastcall" fn fake_poll(seat: u32) -> u32 {
        POLL_N.fetch_add(1, Ordering::SeqCst);
        POLL_SEAT.store(seat, Ordering::SeqCst);
        if let Some(im) = FAKE_IMS.get(seat as usize) {
            for (j, a) in im.iter().enumerate() {
                a.store(0xF0 ^ j as u8, Ordering::SeqCst);
            }
        }
        POLL_WORDS
            .get(seat as usize)
            .map_or(POLL_VALUE, |w| w.load(Ordering::SeqCst))
    }

    static POLL_WORDS: [AtomicU32; 3] = [const { AtomicU32::new(POLL_VALUE) }; 3];

    #[test]
    fn local_input_reads_seat_zero_with_poll_and_restores_the_input_manager() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        arm_io(fake_addrs(), feed_fn_addr(), local_fn_addr()).expect("arm_io");
        let init = |i: usize, j: usize| 0x11u8.wrapping_mul(i as u8 + 1).wrapping_add(j as u8);
        let dump = |i: usize| -> Vec<u8> {
            FAKE_IMS[i]
                .iter()
                .map(|a| a.load(Ordering::SeqCst))
                .collect()
        };
        for (i, im) in FAKE_IMS.iter().enumerate() {
            for (j, a) in im.iter().enumerate() {
                a.store(init(i, j), Ordering::SeqCst);
            }
        }
        let want0: Vec<u8> = (0..IM_BYTES).map(|j| init(0, j)).collect();
        for j in 0..IM_BYTES {
            assert_ne!(0xF0 ^ j as u8, init(0, j), "{j} 番目");
        }
        POLL_N.store(0, Ordering::SeqCst);
        let local0 = LOCAL_N.load(Ordering::SeqCst);
        assert_eq!(real_io().unwrap().local_input(), LOCAL_VALUE);
        assert_eq!(LOCAL_N.load(Ordering::SeqCst), local0 + 1);
        assert_eq!(POLL_N.load(Ordering::SeqCst), 0);
        arm_poll(fake_poll as *const () as usize as u32);
        let mut io = real_io().unwrap();
        assert!(io.poll.is_some());
        assert_eq!(io.local_input(), POLL_VALUE & 0xFFFF);
        assert_eq!(POLL_N.load(Ordering::SeqCst), 1);
        assert_eq!(POLL_SEAT.load(Ordering::SeqCst), 0, "席 0 で呼ぶ");
        assert_eq!(
            LOCAL_N.load(Ordering::SeqCst),
            local0 + 1,
            "0x0042BE40 は呼ばない"
        );
        assert_eq!(dump(0), want0, "InputManager[0] を元に戻さない");
        for i in 1..3 {
            let want: Vec<u8> = (0..IM_BYTES).map(|j| init(i, j)).collect();
            assert_eq!(dump(i), want, "InputManager[{i}] が変わった");
        }
        let init2 = |j: usize| 0x5Au8.wrapping_add(3 * j as u8);
        for (j, a) in FAKE_IMS[0].iter().enumerate() {
            a.store(init2(j), Ordering::SeqCst);
        }
        let want0b: Vec<u8> = (0..IM_BYTES).map(init2).collect();
        assert_ne!(want0b, want0);
        assert_eq!(io.local_input(), POLL_VALUE & 0xFFFF);
        assert_eq!(dump(0), want0b, "2 回目に呼ぶ直前の中身へ戻さない");
        // 1Pの入力機器ごとのワード。サイド 0 = 0x0011、サイド 1 = 0x0200（どの組み合わせでも混ざらない）、サイド 2 = 0x4400。
        // パッド（0・1）はサイド 0 | サイド2をサイド0・サイド2の順に2回。キーボードの配置（2〜4）と読めないときはサイド0の1回だけ。
        for (w, v) in POLL_WORDS.iter().zip([0xAB_0011u32, 0x0200, 0xCD_4400]) {
            w.store(v, Ordering::SeqCst);
        }
        let im_before = |i: usize| -> Vec<u8> { (0..IM_BYTES).map(|j| init(i, j)).collect() };
        for (i, im) in FAKE_IMS.iter().enumerate() {
            for (j, a) in im.iter().enumerate() {
                a.store(init(i, j), Ordering::SeqCst);
            }
        }
        for (device, want, polls, last_seat) in [
            (Some(0), 0x4411, 2, 2),
            (Some(1), 0x4411, 2, 2),
            (Some(2), 0x0011, 1, 0),
            (Some(3), 0x0011, 1, 0),
            (Some(4), 0x0011, 1, 0),
            (None, 0x0011, 1, 0),
            (Some(0xFFFF_FF02), 0x0011, 1, 0),
            (Some(0x0000_0100), 0x4411, 2, 2),
        ] {
            fake_mem::set_input_device(device);
            POLL_N.store(0, Ordering::SeqCst);
            assert_eq!(io.local_input(), want, "入力機器 {device:x?}");
            assert_eq!(POLL_N.load(Ordering::SeqCst), polls, "{device:x?}: 呼び数");
            assert_eq!(
                POLL_SEAT.load(Ordering::SeqCst),
                last_seat,
                "{device:x?}: 最後の席"
            );
            for i in 0..3 {
                assert_eq!(
                    dump(i),
                    im_before(i),
                    "{device:x?}: InputManager[{i}] が変わった"
                );
            }
        }
        fake_mem::set_input_device(None);
        for w in POLL_WORDS.iter() {
            w.store(POLL_VALUE, Ordering::SeqCst);
        }
        arm_io(fake_addrs(), feed_fn_addr(), local_fn_addr()).expect("arm_io");
        assert!(real_io().unwrap().poll.is_none());
        arm_poll(0);
        FEED_FN.store(0, Ordering::SeqCst);
        LOCAL_FN.store(0, Ordering::SeqCst);
    }

    #[test]
    fn a_scriptless_net_runs_through_the_real_hook() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        arm_io(fake_addrs(), feed_fn_addr(), local_fn_addr()).expect("arm_io");
        assert_eq!(progress().state, RunState::Idle);
        assert!(start().is_err(), "台本もネットワークも無いのに分岐を開いた");
        set_render_only_exit(crate::stub::testkit::fake_exit_addr());
        let peer = std::net::SocketAddr::from(([127, 0, 0, 1], 9));
        let (mut net, _th) =
            net_udp::open(std::net::SocketAddr::from(([127, 0, 0, 1], 0)), &[peer]).unwrap();
        let cfg = higanr_core::link::Config::single(
            higanr_core::handshake::Config {
                session_id: 1,
                role_nonce: 1,
                latency: 2,
                name: higanr_core::handshake::Name::new("t"),
                host_seat: higanr_core::wire::Seat::P1,
            },
            higanr_core::auth::Secret([1; 16]),
            peer,
            higanr_core::seal::KeySeed([0x4B; 32]),
        );
        let np = NetPlay::new(cfg, netplay::Config::default(), &mut net);
        let here = &FAKE_DATA as *const _ as usize as u32;
        arm_net_with(NetSlot { np, net }, 0x1234, &[(here, 16)])
            .expect("台本の入れ物が無いとネットワークのセッションを置けない");
        start_net().expect("start_net");
        start().expect("ネットワークが動いているのに分岐を開かない");
        let local0 = LOCAL_N.load(Ordering::SeqCst);
        for t in 0..3 {
            FEED_N.store(0, Ordering::SeqCst);
            let hits0 = TARGET_HITS.load(Ordering::SeqCst);
            call_with_regs(fake_on_tick_addr());
            assert_eq!(
                TARGET_HITS.load(Ordering::SeqCst) - hits0,
                1,
                "tick {t}: 元の飛び先"
            );
            assert!(feed_log().is_empty(), "tick {t}: feed した");
            let after = load(&AFTER);
            assert_eq!(after[3], REG_EBX, "tick {t}: ebx");
            assert_eq!(after[4], fake_this_addr(), "tick {t}: esi");
            assert_eq!(after[5], REG_EDI, "tick {t}: edi");
            assert_eq!(after[6], REG_EBP, "tick {t}: ebp");
            assert_eq!(after[7], PRE_ESP.load(Ordering::SeqCst), "tick {t}: esp");
        }
        assert_eq!(
            NET_STATUS.snapshot().ticks,
            3,
            "ネットワークの判断を呼んでいない"
        );
        assert_eq!(
            LOCAL_N.load(Ordering::SeqCst),
            local0,
            "繋がる前にローカル入力を読んだ"
        );
        assert_eq!(
            SCRIPT_ON.load(Ordering::SeqCst),
            1,
            "台本が無いだけで閉じた"
        );
        NET_ON.store(0, Ordering::SeqCst);
        let hits0 = TARGET_HITS.load(Ordering::SeqCst);
        call_with_regs(fake_on_tick_addr());
        assert_eq!(TARGET_HITS.load(Ordering::SeqCst) - hits0, 1);
        assert_eq!(
            SCRIPT_ON.load(Ordering::SeqCst),
            0,
            "台本もネットワークも無いのに開いたまま"
        );
        stop();
        // SAFETY: 分岐は閉じている。検査はREAL_HOOK_TESTSの下で1本ずつ。
        unsafe { *NET.0.get() = None };
        SET_STATE_FN.store(0, Ordering::SeqCst);
        GAME_TID.store(0, Ordering::SeqCst);
        set_render_only_exit(0);
    }

    /// 画面6（Match）・カーソル`cursor`の偽のゲームを`fake_mem`に作る（場面1・次0、MainMenuのフィールド）。
    pub(super) fn fake_match_screen(cursor: u32) {
        use crate::th09_addr::{
            MAIN_MENU_PTR, MENU_CURSOR, MENU_SCREEN_ID, MENU_SUBSTATE, MENU_TRANSITIONING,
            SUP_SCENE_CUR, SUP_SCENE_REQ, SUPERVISOR,
        };
        const MENU: u32 = 0x2000_0000;
        fake_mem::enable();
        fake_mem::set(SUPERVISOR + SUP_SCENE_CUR, 1);
        fake_mem::set(SUPERVISOR + SUP_SCENE_REQ, 0);
        fake_mem::set(MAIN_MENU_PTR, MENU);
        fake_mem::set(MENU + MENU_SCREEN_ID, 6);
        fake_mem::set(MENU + MENU_SUBSTATE, 1);
        fake_mem::set(MENU + MENU_TRANSITIONING, 0);
        fake_mem::set(MENU + MENU_CURSOR, cursor);
    }

    fn install_test_ui() -> &'static crate::net_ui::Board {
        let board: &'static crate::net_ui::Board = Box::leak(Box::new(crate::net_ui::Board::new()));
        let link = Arc::new(UiLink::new());
        let ini = Shape {
            mode: higanr_core::wire::Mode::Rollback,
            delay: 1,
        };
        // SAFETY: 検査は`REAL_HOOK_TESTS`の下で1本ずつ。`UI_ON`が0の間に設定する（ゲームのスレッドは触らない）。
        unsafe { *UI.0.get() = Some(NetUi::new(ini, link, board)) };
        UI_ON.store(1, Ordering::Release);
        board
    }

    /// メニューを組み込んだ実行と同じ状態にして入力の入口を開く。
    /// 偽のfeed・ローカル入力・poll・描画だけのフレームの出口と`SET_STATE_FN`を設定する。
    /// `words`: 偽のpollがサイド0・1・2で返す入力ワード
    pub(super) fn arm_menu_run(words: [u32; 3]) {
        arm_io(fake_addrs(), feed_fn_addr(), local_fn_addr()).expect("arm_io");
        set_render_only_exit(crate::stub::testkit::fake_exit_addr());
        for (w, v) in POLL_WORDS.iter().zip(words) {
            w.store(v, Ordering::SeqCst);
        }
        arm_poll(fake_poll as *const () as usize as u32);
        SET_STATE_FN.store(0x1234, Ordering::SeqCst);
        let _ = install_test_ui();
        start().expect("start");
    }

    pub(super) fn disarm_menu_run() {
        stop();
        // SAFETY: 分岐は閉じている。検査はREAL_HOOK_TESTSの下で1本ずつ。
        unsafe {
            *NET.0.get() = None;
            *UI.0.get() = None;
        }
        UI_ON.store(0, Ordering::SeqCst);
        NET_ARMED.store(0, Ordering::SeqCst);
        OPEN_STATE.store(OPEN_IDLE, Ordering::SeqCst);
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = None;
        SET_STATE_FN.store(0, Ordering::SeqCst);
        GAME_TID.store(0, Ordering::SeqCst);
        set_render_only_exit(0);
        arm_poll(0);
        fake_mem::clear();
        for w in POLL_WORDS.iter() {
            w.store(POLL_VALUE, Ordering::SeqCst);
        }
        FEED_FN.store(0, Ordering::SeqCst);
        LOCAL_FN.store(0, Ordering::SeqCst);
    }

    pub(super) fn pending_box() -> Pending {
        let peer = std::net::SocketAddr::from(([127, 0, 0, 1], 9));
        let (mut net, _th) =
            net_udp::open(std::net::SocketAddr::from(([127, 0, 0, 1], 0)), &[peer]).unwrap();
        let cfg = higanr_core::link::Config::single(
            higanr_core::handshake::Config {
                session_id: 1,
                role_nonce: 1,
                latency: 2,
                name: higanr_core::handshake::Name::new("t"),
                host_seat: higanr_core::wire::Seat::P1,
            },
            higanr_core::auth::Secret([1; 16]),
            peer,
            higanr_core::seal::KeySeed([0x4B; 32]),
        );
        let np = NetPlay::new(cfg, netplay::Config::default(), &mut net);
        Pending::Play(Box::new(NetSlot { np, net }))
    }

    pub(super) fn hook_tick() -> (Vec<(u32, u32)>, u32) {
        FEED_N.store(0, Ordering::SeqCst);
        let hits0 = TARGET_HITS.load(Ordering::SeqCst);
        call_with_regs(fake_on_tick_addr());
        (feed_log(), TARGET_HITS.load(Ordering::SeqCst) - hits0)
    }

    const SPLIT_MENU: u32 = 0x2000_0000;

    fn fake_screen(screen: u32) {
        use crate::th09_addr::MENU_SCREEN_ID;
        fake_mem::set(SPLIT_MENU + MENU_SCREEN_ID, screen);
    }

    /// 場面1（メニュー）・画面6の偽のゲームで、台を分ける設定`on`のメニューを組み込んだ実行にする。
    fn arm_split_run(on: bool, words: [u32; 3]) -> &'static crate::net_ui::Board {
        use crate::th09_addr::APP_ACTIVE;
        crate::split_kb_win::TABLE.reset();
        fake_match_screen(3);
        arm_menu_run(words);
        fake_mem::set(APP_ACTIVE, 1);
        crate::digit_keys_win::test_set_foreground(true);
        let board: &'static crate::net_ui::Board = Box::leak(Box::new(crate::net_ui::Board::new()));
        let ini = Shape {
            mode: higanr_core::wire::Mode::Rollback,
            delay: 1,
        };
        // SAFETY: 検査は`REAL_HOOK_TESTS`の下で1本ずつ。ゲームのスレッドは居ない（検査のスレッドが入口を呼ぶ）。
        unsafe {
            *UI.0.get() =
                Some(NetUi::new(ini, Arc::new(UiLink::new()), board).with_split_keyboards(on));
        }
        board
    }

    fn press(dev: usize, vks: &[u8]) {
        crate::split_kb_win::TABLE.set_keys(dev, vks);
    }

    fn set_poll_words(words: [u32; 3]) {
        for (w, v) in POLL_WORDS.iter().zip(words) {
            w.store(v, Ordering::SeqCst);
        }
    }

    fn zeros() -> Vec<(u32, u32)> {
        vec![(0, 0), (1, 0), (2, 0)]
    }

    fn split_phase() -> higanr_core::split_kb::Phase {
        game_ui().map(|u| u.split_phase()).unwrap()
    }

    fn first_ask() -> higanr_core::split_kb::Phase {
        higanr_core::split_kb::Phase::Ask {
            stage: 0,
            p1: 0,
            p2: 0,
        }
    }

    /// 聞く7キーのVK（`split_kb::ASK_KEYS`と同じ順）。
    fn ask_vks() -> [u8; 7] {
        use higanr_core::split_kb::vk;
        [
            vk::Z,
            vk::X,
            vk::SHIFT,
            vk::UP,
            vk::DOWN,
            vk::LEFT,
            vk::RIGHT,
        ]
    }

    /// 台`dev`が`key`を押して離す。聞く間は0をfeedし続ける。
    fn tap(dev: usize, key: u8) {
        press(dev, &[key]);
        assert_eq!(hook_tick(), (zeros(), 0));
        press(dev, &[]);
    }

    /// 1Pの7キーを台`p1[i]`が、2Pの7キーを台`p2[i]`が順に押して離す。
    fn answer(p1: [usize; 7], p2: [usize; 7]) {
        for (dev, key) in p1.into_iter().chain(p2).zip(ask_vks().into_iter().cycle()) {
            tap(dev, key);
        }
    }

    /// 2台が押されたことがある状態で画面6から7へ移ったtickまで進める（案内の最初のtickのfeedと戻りを返す）。
    fn start_asking() -> (Vec<(u32, u32)>, u32) {
        use higanr_core::split_kb::vk;
        press(0, &[vk::Z]);
        press(1, &[vk::Z]);
        press(0, &[]);
        press(1, &[]);
        let (_, hits) = hook_tick();
        assert_eq!(hits, 0, "画面 6 はメニューが握る");
        fake_screen(7);
        hook_tick()
    }

    #[test]
    fn two_keyboards_are_split_into_1p_and_2p_through_the_real_hook() {
        use crate::net_ui::{SHOW_TL0, SHOW_TL1};
        use higanr_core::split_kb::{Phase, vk};
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _t = crate::text_input_win::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        let board = arm_split_run(true, [0, 0, 0]);
        let (feeds, hits) = start_asking();
        assert_eq!((feeds, hits), (zeros(), 0), "案内の間は 0 を feed する");
        assert_eq!(split_phase(), first_ask());
        assert_eq!(board.show() & (SHOW_TL0 | SHOW_TL1), SHOW_TL0 | SHOW_TL1);
        // 台1が1Pの7キーを押す。
        for key in ask_vks() {
            tap(1, key);
        }
        assert_eq!(
            split_phase(),
            Phase::Ask {
                stage: 7,
                p1: 0b10,
                p2: 0
            }
        );
        // 2Pの段階で1Pの台が押しても進まない。
        tap(1, vk::Z);
        assert!(matches!(split_phase(), Phase::Ask { stage: 7, .. }));
        // 台0が2Pの7キーを押す。最後のキーは押したまま。
        for key in &ask_vks()[..6] {
            tap(0, *key);
        }
        press(0, &[vk::RIGHT]);
        assert_eq!(hook_tick(), (zeros(), 0));
        assert_eq!(split_phase(), Phase::Release { p1: 0b10, p2: 0b01 });
        assert_eq!(
            board.show() & (SHOW_TL0 | SHOW_TL1),
            SHOW_TL0,
            "離すのを待つ間は案内を 1 行だけ出す"
        );
        // 決定に使ったキーが離れるまで0。
        assert_eq!(hook_tick(), (zeros(), 0));
        press(0, &[]);
        assert_eq!(hook_tick(), (zeros(), 0));
        assert_eq!(split_phase(), Phase::Active { p1: 0b10, p2: 0b01 });
        assert_eq!(
            board.show() & (SHOW_TL0 | SHOW_TL1),
            0,
            "分けている間は案内を消す"
        );
        // 台ごとのワードを1P・2P・合成（1P|2P）としてfeedする。
        press(1, &[vk::LEFT, vk::Z]);
        press(0, &[vk::RIGHT, vk::X]);
        assert_eq!(
            hook_tick(),
            (vec![(0, 0x41), (1, 0x82), (2, 0xC3)], 0),
            "台 1 が 1P（左 + Z）、台 0 が 2P（右 + X）"
        );
        // ゲームが前面でなければ0（ゲームのpollへは任せない）。
        crate::digit_keys_win::test_set_foreground(false);
        assert_eq!(hook_tick(), (zeros(), 0));
        crate::digit_keys_win::test_set_foreground(true);
        fake_mem::set(crate::th09_addr::APP_ACTIVE, 0);
        assert_eq!(hook_tick(), (zeros(), 0));
        fake_mem::set(crate::th09_addr::APP_ACTIVE, 1);
        // マッチの場面でも続く。リプレイの再生になったら終わり。ゲーム自身の入力へ移る。
        fake_mem::set(
            crate::th09_addr::SUPERVISOR + crate::th09_addr::SUP_SCENE_CUR,
            2,
        );
        assert_eq!(hook_tick().0, vec![(0, 0x41), (1, 0x82), (2, 0xC3)]);
        fake_mem::set(crate::th09_addr::GLOBAL_STATE, 0x8);
        let (feeds, hits) = hook_tick();
        assert_eq!((feeds, hits), (vec![], 1), "リプレイでも分けた");
        assert_eq!(split_phase(), Phase::Idle);
        disarm_menu_run();
        crate::split_kb_win::TABLE.reset();
    }

    #[test]
    fn each_split_event_is_one_detail_line_and_a_single_keyboard_writes_none() {
        use higanr_core::split_kb::{Event, Phase, event_line, vk};
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _t = crate::text_input_win::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let detail = |ev: Event| (true, event_line(ev, &crate::split_kb_win::TABLE));
        // 台が1台なら聞かず、行も出さない。
        crate::split_kb_win::test_take_lines();
        prepare_entry(3);
        arm_split_run(true, [0, 0, 0]);
        press(0, &[vk::Z]);
        press(0, &[]);
        hook_tick();
        fake_screen(7);
        hook_tick();
        assert_eq!(split_phase(), Phase::Idle);
        assert_eq!(
            crate::split_kb_win::test_take_lines(),
            vec![],
            "台が 1 台なのに行を書いた"
        );
        disarm_menu_run();
        // 聞き始め → 割り当て。イベントごとに詳細のログへ1行ずつ。
        prepare_entry(3);
        arm_split_run(true, [0, 0, 0]);
        start_asking();
        assert_eq!(
            crate::split_kb_win::test_take_lines(),
            vec![detail(Event::Asking { devices: 2 })]
        );
        answer([0; 7], [1; 7]);
        hook_tick();
        assert_eq!(split_phase(), Phase::Active { p1: 0b01, p2: 0b10 });
        assert_eq!(
            crate::split_kb_win::test_take_lines(),
            vec![detail(Event::Assigned { p1: 0b01, p2: 0b10 })]
        );
        // パッドのワードや割り当てていない台のキーが続いても分けたまま（戻さないので行も出さない）。
        set_poll_words([0x0001, 0, 0x0001]);
        press(2, &[vk::Z]);
        for _ in 0..300 {
            hook_tick();
        }
        assert_eq!(split_phase(), Phase::Active { p1: 0b01, p2: 0b10 });
        assert_eq!(crate::split_kb_win::test_take_lines(), vec![]);
        press(2, &[]);
        set_poll_words([0, 0, 0]);
        disarm_menu_run();
        // Escで分けない。
        prepare_entry(3);
        arm_split_run(true, [0, 0, 0]);
        start_asking();
        crate::split_kb_win::test_take_lines();
        press(0, &[vk::ESCAPE]);
        hook_tick();
        assert_eq!(
            crate::split_kb_win::test_take_lines(),
            vec![detail(Event::SkippedByEsc)]
        );
        press(0, &[]);
        hook_tick();
        assert_eq!(crate::split_kb_win::test_take_lines(), vec![]);
        disarm_menu_run();
        // パッドの決定で分けない（ゲームの入力があるのにどの台のキーも押されていない）。
        const Z: u32 = 0x0001;
        prepare_entry(3);
        arm_split_run(true, [Z, 0, Z]);
        start_asking();
        assert_eq!(
            crate::split_kb_win::test_take_lines(),
            vec![detail(Event::Asking { devices: 2 })]
        );
        for _ in 0..6 {
            hook_tick();
        }
        assert_eq!(
            crate::split_kb_win::test_take_lines(),
            vec![detail(Event::SkippedByPad)]
        );
        set_poll_words([0, 0, 0]);
        disarm_menu_run();
        crate::split_kb_win::TABLE.reset();
    }

    #[test]
    fn nothing_is_split_when_disabled_with_one_keyboard_or_for_cpu_battles() {
        use higanr_core::split_kb::{Phase, vk};
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _t = crate::text_input_win::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        // iniで無効。
        arm_split_run(false, [0, 0, 0]);
        assert_eq!(start_asking(), (vec![], 1), "無効なのに握った");
        assert_eq!(split_phase(), Phase::Idle);
        disarm_menu_run();
        // 押されたことがある台が1台。
        prepare_entry(3);
        arm_split_run(true, [0, 0, 0]);
        press(0, &[vk::Z]);
        press(0, &[]);
        assert_eq!(hook_tick(), (zeros(), 0));
        fake_screen(7);
        assert_eq!(hook_tick(), (vec![], 1), "台が 1 台なのに握った");
        assert_eq!(split_phase(), Phase::Idle);
        disarm_menu_run();
        // 人間 対 人間でない選択（`[0x4A7EA4]`が0でない）。
        prepare_entry(3);
        arm_split_run(true, [0, 0, 0]);
        fake_mem::set(crate::th09_addr::SELECT_KIND, 1);
        assert_eq!(start_asking(), (vec![], 1), "CPU 戦で握った");
        assert_eq!(split_phase(), Phase::Idle);
        disarm_menu_run();
        // 難易度の画面へ画面6を経ずに入った（ストーリー・練習など）。
        prepare_entry(3);
        arm_split_run(true, [0, 0, 0]);
        press(0, &[vk::Z]);
        press(1, &[vk::Z]);
        fake_screen(7);
        assert_eq!(hook_tick(), (vec![], 1), "画面 6 を経ずに握った");
        disarm_menu_run();
        crate::split_kb_win::TABLE.reset();
    }

    #[test]
    fn esc_or_a_pad_press_while_asking_hands_the_input_back_to_the_game() {
        use higanr_core::split_kb::{Phase, vk};
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _t = crate::text_input_win::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        arm_split_run(true, [0, 0, 0]);
        start_asking();
        // Escを押している間はゲームの入力もEscになる。ゲームへ渡すと難易度の画面が戻るので離すまで0をfeedする。
        const ESC: u32 = 0x0008;
        press(0, &[vk::ESCAPE]);
        set_poll_words([ESC, 0, ESC]);
        for _ in 0..4 {
            assert_eq!(hook_tick(), (zeros(), 0), "Esc がゲームへ漏れた");
            assert!(matches!(split_phase(), Phase::Drain { .. }));
        }
        press(0, &[]);
        assert_eq!(
            hook_tick(),
            (zeros(), 0),
            "ゲームの入力に Esc が残っている間"
        );
        set_poll_words([0, 0, 0]);
        assert_eq!(hook_tick(), (vec![], 1), "離れた tick から元の入力");
        assert_eq!(split_phase(), Phase::Skipped);
        press(1, &[vk::Z]);
        assert_eq!(hook_tick(), (vec![], 1), "使わない間に Z で割り当てた");
        disarm_menu_run();
        // パッドのボタン: ゲームの入力があるのにどの台のキーも押されていない状態が3 tick。決定のボタンを押している間は0をfeedする。
        const Z: u32 = 0x0001;
        prepare_entry(3);
        arm_split_run(true, [Z, 0, Z]);
        start_asking();
        assert_eq!(hook_tick(), (zeros(), 0));
        assert_eq!(hook_tick(), (zeros(), 0));
        assert_eq!(split_phase(), first_ask());
        for _ in 0..4 {
            assert_eq!(hook_tick(), (zeros(), 0), "パッドの決定がゲームへ漏れた");
        }
        assert!(matches!(split_phase(), Phase::Drain { .. }));
        set_poll_words([0, 0, 0]);
        assert_eq!(hook_tick(), (vec![], 1), "離れた tick から元の入力");
        assert_eq!(split_phase(), Phase::Skipped);
        disarm_menu_run();
        crate::split_kb_win::TABLE.reset();
    }

    #[test]
    fn pad_words_and_an_unassigned_keyboard_never_hand_the_input_back_while_split() {
        use higanr_core::split_kb::{Phase, vk};
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _t = crate::text_input_win::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        arm_split_run(true, [0, 0, 0]);
        start_asking();
        answer([0; 7], [1; 7]);
        hook_tick();
        assert_eq!(split_phase(), Phase::Active { p1: 0b01, p2: 0b10 });
        // パッドのワード（ゲームの入力）が続いても割り当てた2台のワード（0）だけをfeedして分けたまま。ゲームのpollは読まない。
        POLL_N.store(0, Ordering::SeqCst);
        set_poll_words([0x0001, 0, 0x0001]);
        for _ in 0..300 {
            assert_eq!(hook_tick(), (zeros(), 0), "パッドの語で戻った");
        }
        assert_eq!(split_phase(), Phase::Active { p1: 0b01, p2: 0b10 });
        assert_eq!(
            POLL_N.load(Ordering::SeqCst),
            0,
            "分けている間に poll を読んだ"
        );
        // 割り当てていない台（3台目）のキーが押し続けられても戻らない。
        press(2, &[vk::Z]);
        for _ in 0..300 {
            assert_eq!(hook_tick(), (zeros(), 0), "3 台目の押下で戻った");
        }
        assert_eq!(split_phase(), Phase::Active { p1: 0b01, p2: 0b10 });
        press(2, &[]);
        set_poll_words([0, 0, 0]);
        disarm_menu_run();
        crate::split_kb_win::TABLE.reset();
    }

    #[test]
    fn a_script_fakes_two_keyboards_and_its_own_keys_are_not_fed_while_split() {
        use crate::th09_addr::{SUP_SCENE_CUR, SUP_SCENE_REQ};
        use higanr_core::split_kb::Phase;
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _t = crate::text_input_win::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        crate::split_kb_win::TABLE.reset();
        fake_match_screen(3);
        // 台本が読む画面のアドレス一式（`fake_addrs`の偽のアドレス）も同じ偽のゲームにそろえる。
        let a = fake_addrs();
        fake_mem::set(a.supervisor + SUP_SCENE_CUR, 1);
        fake_mem::set(a.supervisor + SUP_SCENE_REQ, 0);
        fake_mem::set(a.main_menu_ptr, SPLIT_MENU);
        // 1Pは台0の7キー。2PはZ・X・Shiftが台1、↑↓←→ が台2（1人が2台を使う）。
        let names = ["Z", "X", "SHIFT", "UP", "DOWN", "LEFT", "RIGHT"];
        let mut text = String::new();
        for (i, name) in names.iter().enumerate() {
            text += &format!(
                "scene=1 screen=7 wait=3 kbd=0:{name} note=p1_{i}\n\
                 scene=1 screen=7 wait=3 kbd=0:none note=p1_up{i}\n"
            );
        }
        for (i, name) in names.iter().enumerate() {
            let dev = if i < 3 { 1 } else { 2 };
            text += &format!(
                "scene=1 screen=7 wait=3 kbd={dev}:{name} note=p2_{i}\n\
                 scene=1 screen=7 wait=3 kbd={dev}:none note=p2_up{i}\n"
            );
        }
        text += "scene=1 screen=7 wait=3 kbd=0:LEFT,1:SHIFT,2:RIGHT p1=Z p2=X hold=40 note=move\n";
        let script = parse(&text).unwrap();
        arm(script, a, feed_fn_addr(), local_fn_addr()).expect("arm");
        arm_poll(fake_poll as *const () as usize as u32);
        SET_STATE_FN.store(0x1234, Ordering::SeqCst);
        let board: &'static crate::net_ui::Board = Box::leak(Box::new(crate::net_ui::Board::new()));
        let ini = Shape {
            mode: higanr_core::wire::Mode::Rollback,
            delay: 1,
        };
        // SAFETY: 検査は`REAL_HOOK_TESTS`の下で1本ずつ。`UI_ON`が0の間に設定する（ゲームのスレッドは触らない）。
        unsafe {
            *UI.0.get() =
                Some(NetUi::new(ini, Arc::new(UiLink::new()), board).with_split_keyboards(true));
        }
        UI_ON.store(1, Ordering::Release);
        start().expect("start");
        // 2台が押されたことがある状態にする（本物はWM_INPUT。台本の実行は登録しない）。
        press(0, &[0x5A]);
        press(1, &[0x5A]);
        press(0, &[]);
        press(1, &[]);
        hook_tick();
        fake_screen(7);
        let mut seen = Vec::new();
        for _ in 0..200 {
            let (feeds, hits) = hook_tick();
            assert_eq!(hits, 0, "台を分ける間に元の入力へ任せた: {feeds:?}");
            seen.push((feeds, split_phase()));
            if split_phase()
                == (Phase::Active {
                    p1: 0b01,
                    p2: 0b110,
                })
                && seen.last().is_some_and(|(f, _)| f.iter().any(|w| w.1 != 0))
            {
                break;
            }
        }
        let (last, phase) = seen.last().unwrap();
        assert_eq!(
            *phase,
            Phase::Active {
                p1: 0b01,
                p2: 0b110
            },
            "{seen:?}"
        );
        assert_eq!(*last, vec![(0, 0x40), (1, 0x84), (2, 0xC4)]);
        // 割り当ての間と分けた後の全部のfeedに台本自身のZ（0x01）・X（0x02）は一度もない。
        for (feeds, _) in &seen {
            assert!(
                feeds.iter().all(|w| w.1 & 0x03 == 0),
                "台本の語が feed された: {feeds:?}"
            );
        }
        assert!(
            seen.iter().any(|(_, p)| matches!(
                p,
                Phase::Ask {
                    stage: 7,
                    p1: 0b001,
                    ..
                }
            )),
            "台本の偽の押下が台 0 を 1P にしなかった"
        );
        stop();
        disarm_menu_run();
        crate::split_kb_win::TABLE.reset();
    }

    #[test]
    fn the_tick_that_places_the_net_box_swallows_a_held_decide_and_screen_six_feeds_all_three_seats()
     {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        const Z: u32 = 0x0001;
        const DOWN: u32 = 0x0020;
        fake_match_screen(3);
        arm_menu_run([0, DOWN, DOWN]);
        POLL_N.store(0, Ordering::SeqCst);
        let (feeds, hits) = hook_tick();
        assert_eq!(
            feeds,
            vec![(0, 0), (1, DOWN), (2, DOWN)],
            "3 つの席の入力ワード"
        );
        assert_eq!(hits, 0, "画面 6 でゲーム自身の poll へ任せた");
        assert_eq!(
            POLL_N.load(Ordering::SeqCst),
            3,
            "poll は席 0・1・2 を 1 回ずつ"
        );
        disarm_menu_run();

        prepare_entry(3);
        fake_match_screen(4);
        arm_menu_run([0, Z, Z]);
        let (feeds, hits) = hook_tick();
        assert_eq!(
            feeds,
            vec![(0, 0), (1, 0), (2, 0)],
            "2P のパッドの決定が漏れた"
        );
        assert_eq!(hits, 0);
        assert!(game_ui().is_some_and(|u| u.menu_active()));
        disarm_menu_run();

        prepare_entry(3);
        fake_match_screen(4);
        arm_menu_run([Z, 0, Z]);
        OPEN_STATE.store(OPEN_BUSY, Ordering::SeqCst);
        *PENDING.lock().unwrap() = Some(Ok(pending_box()));
        assert_eq!(NET_ON.load(Ordering::SeqCst), 0);
        let (feeds, hits) = hook_tick();
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            1,
            "ネットワークのセッションを置いていない"
        );
        assert_eq!(
            feeds,
            vec![(0, 0), (1, 0), (2, 0)],
            "置いた tick に決定を feed した（漏れる）"
        );
        assert_eq!(hits, 0, "置いた tick がゲーム自身の poll へ任せた");
        assert!(
            game_ui().is_some_and(|u| u.menu_active()),
            "メニューが開いていない"
        );
        let (feeds, hits) = hook_tick();
        assert_eq!(feeds, vec![(0, 0), (1, 0), (2, 0)]);
        assert_eq!(hits, 0);
        disarm_menu_run();
    }

    #[test]
    fn a_pasted_code_connects_through_the_real_hook_while_the_menu_holds_screen_six() {
        use higanr_core::wire::Seat;
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        fake_match_screen(4);
        arm_menu_run([0, 0, 0]);
        let local = std::net::SocketAddr::from(([127, 0, 0, 1], 0));
        let (mut net_a, th_a) = net_udp::open_for_code(local).unwrap();
        let (mut net_b, th_b) = net_udp::open_for_code(local).unwrap();
        let (addr_a, addr_b) = (net_a.local_addr().unwrap(), net_b.local_addr().unwrap());
        let cfg = netplay::Config {
            check: netplay::CheckSource::InputDigest,
            require_net_selection: true,
            ..netplay::Config::default()
        };
        let slot_a = Arc::new(netplay::LinkSlot::new());
        let slot_b = Arc::new(netplay::LinkSlot::new());
        let np_a = NetPlay::with_code_slot(Arc::clone(&slot_a), cfg, &mut net_a);
        let mut np_b = NetPlay::with_code_slot(Arc::clone(&slot_b), cfg, &mut net_b);
        assert!(install_slot(Box::new(NetSlot {
            np: np_a,
            net: net_a
        })));
        let hs = |nonce| higanr_core::handshake::Config {
            session_id: 9,
            role_nonce: nonce,
            latency: 2,
            name: higanr_core::handshake::Name::new("t"),
            host_seat: Seat::P1,
        };
        let secret = higanr_core::auth::Secret([5; 16]);
        POLL_WORDS[2].store(0x0001, Ordering::SeqCst);
        POLL_WORDS[0].store(0x0001, Ordering::SeqCst);
        let (feeds, hits) = hook_tick();
        assert_eq!(feeds, vec![(0, 0), (1, 0), (2, 0)]);
        assert_eq!(hits, 0);
        assert!(game_ui().is_some_and(|u| u.menu_active()));
        POLL_WORDS[0].store(0, Ordering::SeqCst);
        POLL_WORDS[2].store(0, Ordering::SeqCst);
        slot_a.offer(higanr_core::link::Config::single(
            hs(0xF000),
            secret,
            addr_b,
            higanr_core::seal::KeySeed([0x4B; 32]),
        ));
        slot_b.offer(higanr_core::link::Config::single(
            hs(1),
            secret,
            addr_a,
            higanr_core::seal::KeySeed([0x4B; 32]),
        ));
        let start = std::time::Instant::now();
        let mut ticks = 0u32;
        while !slot_a.is_connected() && start.elapsed() < std::time::Duration::from_secs(20) {
            let (feeds, hits) = hook_tick();
            assert_eq!(
                feeds,
                vec![(0, 0), (1, 0), (2, 0)],
                "tick {ticks}: メニューが握る tick の feed"
            );
            assert_eq!(hits, 0, "tick {ticks}: 握る tick が poll_all へ任せた");
            np_b.tend(&mut net_b);
            std::thread::sleep(std::time::Duration::from_millis(2));
            ticks += 1;
        }
        assert!(
            slot_a.is_connected(),
            "貼った後、画面 6 のメニューを開いたままでつながらない（{ticks} tick）"
        );
        for _ in 0..6 {
            let (_, hits) = hook_tick();
            assert_eq!(hits, 0);
            np_b.tend(&mut net_b);
        }
        assert!(
            game_ui().is_some_and(|u| !u.menu_active()),
            "つながってもメニューが閉じない"
        );
        disarm_menu_run();
        let _ = (th_a.stop(), th_b.stop());
    }

    #[test]
    fn poll_words_calls_the_three_seats_in_order_and_restores_each_input_manager() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        arm_io(fake_addrs(), feed_fn_addr(), local_fn_addr()).expect("arm_io");
        let init = |i: usize, j: usize| 0x11u8.wrapping_mul(i as u8 + 1).wrapping_add(j as u8);
        for (i, im) in FAKE_IMS.iter().enumerate() {
            for (j, a) in im.iter().enumerate() {
                a.store(init(i, j), Ordering::SeqCst);
            }
        }
        for (w, v) in POLL_WORDS
            .iter()
            .zip([0xDEAD_0011u32, 0xDEAD_0022, 0xDEAD_0044])
        {
            w.store(v, Ordering::SeqCst);
        }
        assert_eq!(real_io().unwrap().poll_words(), None);
        arm_poll(fake_poll as *const () as usize as u32);
        POLL_N.store(0, Ordering::SeqCst);
        let got = real_io().unwrap().poll_words();
        assert_eq!(got, Some([0x11, 0x22, 0x44]));
        assert_eq!(POLL_N.load(Ordering::SeqCst), 3, "席を 1 回ずつ");
        assert_eq!(
            POLL_SEAT.load(Ordering::SeqCst),
            2,
            "最後は席 2（poll_all と同じ順）"
        );
        for (i, im) in FAKE_IMS.iter().enumerate() {
            for (j, a) in im.iter().enumerate() {
                assert_eq!(
                    a.load(Ordering::SeqCst),
                    init(i, j),
                    "IM[{i}] +{j:#x} を戻していない"
                );
            }
        }
        arm_poll(0);
        for w in POLL_WORDS.iter() {
            w.store(POLL_VALUE, Ordering::SeqCst);
        }
        FEED_FN.store(0, Ordering::SeqCst);
        LOCAL_FN.store(0, Ordering::SeqCst);
    }
    #[test]
    fn changing_the_menu_language_sets_it_first_and_then_asks_for_the_write_once() {
        crate::ui_lang::set(Lang::Ja);
        let mut asked = Vec::new();
        apply_ui_lang(Lang::En, || {
            asked.push(crate::ui_lang::current());
        });
        assert_eq!(crate::ui_lang::current(), Lang::En);
        assert_eq!(asked, vec![Lang::En], "頼む時点で言語が置かれていない");
        apply_ui_lang(Lang::Ja, || asked.push(crate::ui_lang::current()));
        assert_eq!(crate::ui_lang::current(), Lang::Ja);
        assert_eq!(asked, vec![Lang::En, Lang::Ja]);
    }

    #[test]
    fn menu_net_follows_placed_and_asked() {
        assert_eq!(menu_net_of(false, false), MenuNet::NotMenu);
        assert_eq!(menu_net_of(false, true), MenuNet::NotMenu);
        assert_eq!(menu_net_of(true, false), MenuNet::NotAsked);
        assert_eq!(menu_net_of(true, true), MenuNet::Asked);
    }

    #[test]
    fn the_update_hooks_exist_only_when_the_loader_allowed_the_notice_in_a_dist_build() {
        assert!(update_hooks(true, 5).is_some());
        assert!(update_hooks(false, 5).is_none(), "ローダーが許していない");
        assert!(update_hooks(true, 0).is_none(), "開発用のビルド");
        assert!(update_hooks(false, 0).is_none());
    }

    #[test]
    fn the_game_menu_opens_no_net_until_asked_and_the_game_thread_installs_the_box() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        arm_io(fake_addrs(), feed_fn_addr(), local_fn_addr()).expect("arm_io");
        set_render_only_exit(crate::stub::testkit::fake_exit_addr());
        let here = &FAKE_DATA as *const _ as usize as u32;
        let dir = temp_dir("game_ui");
        let s = crate::net_config::from_text(
            "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = game\nclipboard = file\ncode_dir = x\n",
        )
        .unwrap()
        .unwrap();
        let ini_path = Some(dir.join("HiganRTool.ini"));
        let arm = |set_state_fn: u32, lang: Lang, ranges: &[(u32, u32)]| {
            arm_game_ui_with(
                &s,
                set_state_fn,
                Some(dir.clone()),
                ini_path.clone(),
                lang,
                ranges,
                false,
            )
        };
        assert!(arm(0x1234, Lang::En, &[(0x10, 4)]).is_err());
        assert_eq!(UI_ON.load(Ordering::SeqCst), 0);
        assert!(LAZY.get().is_none());
        assert!(arm(0, Lang::En, &[(here, 16)]).is_err());
        let desc = arm(0x1234, Lang::En, &[(here, 16)]).expect("置けない");
        assert!(desc.contains("開かない"), "{desc}");
        assert_eq!(UI_ON.load(Ordering::SeqCst), 1);
        assert_eq!(
            game_ui().expect("メニュー").lang(),
            Lang::En,
            "渡した言語でメニューが始まらない"
        );
        assert_eq!(LAZY.get().unwrap().ini_path, ini_path);
        {
            // 入力欄の貼り付けとコピーが、iniの`clipboard`の先を読み書きする。
            use higanr_core::code_files::{CLIP_IN_FILE, CLIP_OUT_FILE};
            use higanr_core::net_menu::{ClipAsk, ClipDone, ClipField, ClipJob};
            let hooks = game_ui().and_then(|u| u.clip_hooks()).expect("配線");
            let run = |id, job| {
                assert!((hooks.ask)(ClipAsk { id, job }));
                let t0 = std::time::Instant::now();
                loop {
                    if let Some(d) = (hooks.take)(id) {
                        return d;
                    }
                    assert!(t0.elapsed().as_secs() < 10, "結果が届かない");
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            };
            std::fs::write(dir.join(CLIP_IN_FILE), "synth-room\r\n").unwrap();
            let ClipDone::Pasted(text, _) = run(1, ClipJob::Paste(ClipField::Room)) else {
                panic!("貼り付けの結果でない");
            };
            assert_eq!(text.as_str(), "synth-room");
            assert_eq!(run(2, ClipJob::Copy(text)), ClipDone::Copied);
            let out = std::fs::read_to_string(dir.join(CLIP_OUT_FILE)).unwrap();
            assert_eq!(out, "synth-room");
        }
        assert!(!net_armed() && net_pending());
        assert!(
            RECV.lock().unwrap().is_none()
                && CODE_WATCH.lock().unwrap().is_none()
                && OPEN_INFO.lock().unwrap().is_none()
        );
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_IDLE);
        assert_eq!(crate::net_ui::BOARD.show(), 0, "何も描かない");
        assert!(arm(0x1234, Lang::En, &[(here, 16)]).is_err());
        start_net().expect("メニューだけの実行の start_net");
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            0,
            "ネットワークのセッションが無いので NET_ON は立てない"
        );
        start().expect("メニューだけでも分岐を開ける");
        assert_eq!(SCRIPT_ON.load(Ordering::SeqCst), 1);
        OPEN_STATE.store(OPEN_BUSY, Ordering::SeqCst);
        *PENDING.lock().unwrap() = Some(Err(()));
        poll_pending();
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_IDLE);
        let note = LAZY
            .get()
            .unwrap()
            .link
            .note()
            .expect("メニューへ知らせていない");
        assert_eq!(note.event, Event::Internal);
        let tries = OPEN_TRIES.load(Ordering::SeqCst);
        assert!(open_job(|| Err("検査: 開けない".to_string())).is_err());
        assert_eq!(OPEN_TRIES.load(Ordering::SeqCst), tries + 1);
        assert_eq!(menu_net(), MenuNet::Asked);
        assert!(open_job(|| panic!("検査: 開く仕事のパニック")).is_err());
        {
            let notes = GAME_NET_NOTES.lock().unwrap();
            assert!(notes.iter().any(|l| l.contains("検査: 開けない")));
            assert!(notes.iter().any(|l| l.contains("パニック")));
        }
        let peer = std::net::SocketAddr::from(([127, 0, 0, 1], 9));
        let (mut net, _th) =
            net_udp::open(std::net::SocketAddr::from(([127, 0, 0, 1], 0)), &[peer]).unwrap();
        let cfg = higanr_core::link::Config::single(
            higanr_core::handshake::Config {
                session_id: 1,
                role_nonce: 1,
                latency: 2,
                name: higanr_core::handshake::Name::new("t"),
                host_seat: higanr_core::wire::Seat::P1,
            },
            higanr_core::auth::Secret([1; 16]),
            peer,
            higanr_core::seal::KeySeed([0x4B; 32]),
        );
        let np = NetPlay::new(cfg, netplay::Config::default(), &mut net);
        *PENDING.lock().unwrap() = Some(Ok(Pending::Play(Box::new(NetSlot { np, net }))));
        OPEN_STATE.store(OPEN_IDLE, Ordering::SeqCst);
        poll_pending();
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            0,
            "開いている最中でなければ取らない"
        );
        assert!(PENDING.lock().unwrap().is_some());
        OPEN_STATE.store(OPEN_BUSY, Ordering::SeqCst);
        poll_pending();
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            1,
            "ネットワークのセッションを置いて動かした"
        );
        assert!(net_armed() && !net_pending());
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_DONE);
        assert!(PENDING.lock().unwrap().is_none());
        UI_ON.store(0, Ordering::SeqCst);
        for _ in 0..2 {
            call_with_regs(fake_on_tick_addr());
        }
        assert_eq!(
            NET_STATUS.snapshot().ticks,
            2,
            "ネットワークの経路に移っていない（置いたネットワークのセッションの tick が 2 回進んでいない）"
        );
        stop();
        // SAFETY: 分岐は閉じている。検査はREAL_HOOK_TESTSの下で1本ずつ。
        unsafe {
            *NET.0.get() = None;
            *UI.0.get() = None;
        }
        NET_ARMED.store(0, Ordering::SeqCst);
        OPEN_STATE.store(OPEN_IDLE, Ordering::SeqCst);
        SET_STATE_FN.store(0, Ordering::SeqCst);
        GAME_TID.store(0, Ordering::SeqCst);
        set_render_only_exit(0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_ended_menu_connection_is_handed_off_outside_the_match_and_reopened() {
        use crate::th09_addr::{SUP_SCENE_CUR, SUPERVISOR};
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        fake_match_screen(2);
        arm_menu_run([0, 0, 0]);
        let link = Arc::clone(game_ui().expect("メニュー").link());
        let s = crate::net_config::from_text(
            "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = game\nclipboard = file\n",
        )
        .unwrap()
        .unwrap();
        let net_code_game::Opened {
            mut np,
            net,
            watch,
            recv,
            local,
            ..
        } = net_code_game::open_set(
            &s,
            play_config(&s, false),
            7,
            net_code::Timing::default(),
            || "（検査: 知らせない）".to_string(),
            net_code::ModeCtx::none(),
            GameUi {
                link: Arc::clone(&link),
                clip: Box::new(crate::clipboard::fake::FakeClipboard::default()),
                room: None,
                ini_path: None,
                spent: Vec::new(),
                lan: None,
                spectate_clip: None,
            },
        )
        .expect("ネットワークの組を開けない");
        let port = local.expect("受信ソケット").port();
        np.close(higanr_core::wire::ByeReason::Cancelled);
        // 観戦のホストを用意して後始末の後の節に集計の行が残るかを見る。
        let host = spectate_host::prepare(&s, local.expect("受信ソケット")).expect("観戦のホスト");
        assert!(recv.install_spectate(host.sender));
        *CODE_WATCH.lock().unwrap() = Some(watch);
        *RECV.lock().unwrap() = Some(recv);
        OPEN_STATE.store(OPEN_BUSY, Ordering::SeqCst);
        *PENDING.lock().unwrap() = Some(Ok(Pending::Play(Box::new(NetSlot { np, net }))));
        /// 途中で失敗してもほかの本物の入口の検査へ静的な値（ネットワークのセッション・メニュー・郵便受け・ワーカーのフラグ）を残さない。
        struct Restore {
            relink: u32,
            grace: u32,
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                disarm_menu_run();
                *CODE_WATCH.lock().unwrap_or_else(|e| e.into_inner()) = None;
                *OPEN_INFO.lock().unwrap_or_else(|e| e.into_inner()) = None;
                *CLOSING.lock().unwrap_or_else(|e| e.into_inner()) = None;
                *RECV.lock().unwrap_or_else(|e| e.into_inner()) = None;
                RELINK_STARTED.store(self.relink, Ordering::SeqCst);
                RELINK_GRACE.store(self.grace, Ordering::SeqCst);
            }
        }
        let _restore = Restore {
            relink: RELINK_STARTED.swap(1, Ordering::SeqCst),
            grace: RELINK_GRACE.swap(0, Ordering::SeqCst),
        };
        let closed0 = LINKS_CLOSED.load(Ordering::SeqCst);
        fake_mem::set(SUPERVISOR + SUP_SCENE_CUR, 2);
        for t in 0..5 {
            hook_tick();
            assert_eq!(
                NET_ON.load(Ordering::SeqCst),
                1,
                "tick {t}: 試合の中で手放した"
            );
        }
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_DONE);
        fake_mem::set(SUPERVISOR + SUP_SCENE_CUR, 1);
        RELINK_STARTED.store(0, Ordering::SeqCst);
        hook_tick();
        assert_eq!(NET_ON.load(Ordering::SeqCst), 1);
        RELINK_STARTED.store(1, Ordering::SeqCst);
        let c = higanr_core::wire::Check {
            seg: 0,
            frame: 5,
            rng_state: 1,
            rng_count: 2,
            life_1p: 3,
            life_2p: 4,
        };
        NET_STATUS.fake_desync(&c, &c);
        RB_ABORTS.store(3, Ordering::SeqCst);
        FEED_N.store(0, Ordering::SeqCst);
        let hits0 = TARGET_HITS.load(Ordering::SeqCst);
        let a0 = crate::test_alloc::count();
        call_with_regs(fake_on_tick_addr());
        call_with_regs(fake_on_tick_addr());
        let a1 = crate::test_alloc::count();
        assert_eq!(
            a1, a0,
            "手放す tick と次の tick のゲームのスレッドで確保した"
        );
        assert_eq!(TARGET_HITS.load(Ordering::SeqCst), hits0);
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            0,
            "試合の外へ戻っても手放さない"
        );
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_CLOSING);
        assert!(CLOSING.lock().unwrap().is_some(), "郵便受けに置いていない");
        assert_eq!(game_ui().unwrap().stats().teardowns, 1);
        let (feeds, hits) = hook_tick();
        assert_eq!(feeds, vec![(0, 0), (1, 0), (2, 0)]);
        assert_eq!(hits, 0);
        request_open();
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_REOPEN);
        let mut reopened = false;
        relink_tick_with(|| {
            reopened = true;
            Some(Ok(pending_box()))
        });
        assert!(reopened, "片づけている間に選んだ「作る」で開き直さない");
        assert_eq!(LINKS_CLOSED.load(Ordering::SeqCst), closed0 + 1);
        assert!(CLOSING.lock().unwrap().is_none());
        assert!(RECV.lock().unwrap().is_none(), "受信スレッドを止めていない");
        assert!(
            CODE_WATCH
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(net_code::Watch::finished),
            "見張りを止めていない"
        );
        std::net::UdpSocket::bind(("127.0.0.1", port)).expect("受信ソケットが閉じていない");
        let past = PAST_LINKS
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default();
        assert!(
            past.contains(&format!("{} 回目の接続（片づけ済み", closed0 + 1))
                && past.contains("ネットワーク: 段階 終えた"),
            "{past}"
        );
        assert!(
            past.contains(
                "この節の数はこの接続のぶん。「巻き戻し（製品の処理フロー）」と「巻き戻し（フック）」の回数は起動してからの合計で、食い違いとマッチをやめた回数はこの接続のぶん"
            ),
            "{past}"
        );
        assert!(
            past.contains("CHECK のズレ"),
            "前のつながりのネットワークの行: {past}"
        );
        assert!(
            past.contains("\n観戦: 観戦者 0 人（"),
            "止めた後の観戦のホストの集計の行: {past}"
        );
        let (snap, other) = net_status();
        assert!(
            other.contains("回目の接続（片づけ済み"),
            "本ログのネットワークの外の文に出ない"
        );
        assert!(
            snap.link_ended() && snap.relink && !snap.ended(),
            "{}",
            snap.text()
        );
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_BUSY);
        hook_tick();
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            1,
            "開き直したネットワークのセッションを置いていない"
        );
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_DONE);
        assert_eq!(
            NET_STATUS.snapshot().desync,
            None,
            "CHECK のズレの欄を持ち越した"
        );
        assert_eq!(
            RB_ABORTS.load(Ordering::SeqCst),
            0,
            "試合をやめた数を持ち越した"
        );
        // SAFETY: ゲームのスレッドは居ない（検査のスレッドが入口を呼ぶ）。REAL_HOOK_TESTSの下で1本ずつ。
        if let Some(Slot::Play(s)) = unsafe { (*NET.0.get()).as_mut() } {
            s.np.close(higanr_core::wire::ByeReason::Cancelled);
        }
        UI_ON.store(0, Ordering::SeqCst);
        for _ in 0..3 {
            hook_tick();
        }
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            1,
            "メニューの無い走りで手放した"
        );
        assert!(!net_status().0.relink);
    }

    #[test]
    fn a_closed_link_section_keeps_the_stopped_host_tree_and_measure_rows() {
        assert_eq!(closed_spectate_text(None), "");
        let s = spectate_host::Snapshot {
            host: higanr_core::spectate::HostCounts {
                intros: 2,
                uplinks_measured: 3,
                ..Default::default()
            },
            ..Default::default()
        };
        let t = closed_spectate_text(Some(&s));
        for want in [
            "\n観戦: 観戦者 0 人（",
            "\n観戦者のツリー: 中継役 0 人 / 中継役への振り分け 2（",
            "\n上り回線速度の測定: 観戦者へ測定依頼を送った 0（測定依頼の再送 0） / 速度の確定 3・測定不能 0",
        ] {
            assert!(t.contains(want), "{want}\n---\n{t}");
        }
    }

    fn watch_box() -> (Box<WatchNetSlot>, RecvThread) {
        let (net, th) =
            net_udp::open_for_code(std::net::SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let wp = WatchPlay::new(
            Arc::new(WatchSlot::new()),
            WatchConfig {
                wait_budget_us: 16_000,
                margin_frames: WATCH_MARGIN_FRAMES,
                require_net_selection: true,
                ff_fps: higanr_core::spectate_pace::FF_FPS_DEFAULT,
            },
        );
        (
            Box::new(WatchNetSlot {
                wp,
                net,
                shots: Default::default(),
            }),
            th,
        )
    }

    fn post_watch_box() -> RecvThread {
        let (w, th) = watch_box();
        OPEN_STATE.store(OPEN_BUSY, Ordering::SeqCst);
        *PENDING.lock().unwrap() = Some(Ok(Pending::Watch(w)));
        th
    }

    fn with_watch_play<R>(f: impl FnOnce(&mut WatchPlay) -> R) -> R {
        // SAFETY: ゲームのスレッドは居ない（検査のスレッドが入口を呼ぶ）。REAL_HOOK_TESTSの下で1本ずつ。
        match unsafe { (*NET.0.get()).as_mut() } {
            Some(Slot::Watch(w)) => f(&mut w.wp),
            _ => panic!("観戦者のセッションが置かれていない"),
        }
    }

    /// ワーカーのフラグと待ちを検査用に替え、失敗するときも元に戻す（ほかの本物の入口の検査へ静的な値を残さない）。
    struct WatchRestore {
        relink: u32,
    }

    impl WatchRestore {
        fn new() -> WatchRestore {
            WatchRestore {
                relink: RELINK_STARTED.swap(1, Ordering::SeqCst),
            }
        }
    }

    impl Drop for WatchRestore {
        fn drop(&mut self) {
            disarm_menu_run();
            *CLOSING.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *RECV.lock().unwrap_or_else(|e| e.into_inner()) = None;
            PAST_WATCHES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            let _ = take_watch_ends();
            SPECTATE_AFTER.store(0, Ordering::SeqCst);
            FORCE_SPECTATE_OPEN.store(0, Ordering::SeqCst);
            RELINK_STARTED.store(self.relink, Ordering::SeqCst);
            crate::spectate_join::set_run_for_test(0);
        }
    }

    #[test]
    fn a_watcher_box_placed_later_keeps_the_entry_check_and_does_not_allocate() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        const Z: u32 = 0x0001;
        fake_match_screen(4);
        arm_menu_run([Z, 0, Z]);
        let _restore = WatchRestore::new();
        let th = post_watch_box();
        assert_eq!(NET_ON.load(Ordering::SeqCst), 0);
        let (feeds, hits) = hook_tick();
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            1,
            "観戦者のセッションを置いていない"
        );
        assert!(
            // SAFETY: ゲームのスレッドは居ない（検査のスレッドが入口を呼ぶ）。REAL_HOOK_TESTSの下で1本ずつ。
            matches!(unsafe { (*NET.0.get()).as_ref() }, Some(Slot::Watch(_))),
            "置いたのが観戦者のセッションでない"
        );
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_DONE);
        assert_eq!(
            feeds,
            vec![(0, 0), (1, 0), (2, 0)],
            "置いた tick に決定を feed した（漏れる）"
        );
        assert_eq!(hits, 0, "置いた tick がゲーム自身の poll へ任せた");
        assert!(
            game_ui().is_some_and(|u| u.menu_active()),
            "観戦者のセッションでメニューが開いていない"
        );
        let (feeds, hits) = hook_tick();
        assert_eq!(feeds, vec![(0, 0), (1, 0), (2, 0)]);
        assert_eq!(hits, 0);
        let a0 = crate::test_alloc::count();
        for _ in 0..5 {
            call_with_regs(fake_on_tick_addr());
        }
        assert_eq!(
            crate::test_alloc::count(),
            a0,
            "観戦者のセッションの tick のゲームのスレッドで確保した"
        );
        let _ = th.stop();
    }

    #[test]
    fn a_finished_watcher_box_is_released_only_outside_the_match_once_the_room_thread_is_done() {
        use crate::th09_addr::{SUP_SCENE_CUR, SUPERVISOR};
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _j = crate::spectate_join::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        fake_match_screen(2);
        arm_menu_run([0, 0, 0]);
        let _restore = WatchRestore::new();
        let th = post_watch_box();
        hook_tick();
        assert_eq!(NET_ON.load(Ordering::SeqCst), 1);
        let watches0 = WATCHES_CLOSED.load(Ordering::SeqCst);
        crate::spectate_join::set_run_for_test(2);
        for _ in 0..3 {
            hook_tick();
        }
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            1,
            "終わっていないセッションを手放した"
        );
        with_watch_play(|wp| wp.set_phase_for_test(netplay::Phase::Ended));
        crate::spectate_join::set_run_for_test(1);
        for _ in 0..3 {
            hook_tick();
        }
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            1,
            "ルームのスレッドが終わりの状態を書き終える前に手放した"
        );
        crate::spectate_join::set_run_for_test(2);
        fake_mem::set(SUPERVISOR + SUP_SCENE_CUR, 2);
        for _ in 0..3 {
            hook_tick();
        }
        assert_eq!(NET_ON.load(Ordering::SeqCst), 1, "試合の中で手放した");
        fake_mem::set(SUPERVISOR + SUP_SCENE_CUR, 1);
        RELINK_STARTED.store(0, Ordering::SeqCst);
        hook_tick();
        assert_eq!(NET_ON.load(Ordering::SeqCst), 1);
        RELINK_STARTED.store(1, Ordering::SeqCst);
        game_ui()
            .unwrap()
            .link()
            .send(higanr_core::net_menu::Cmd::SpectateCancel);
        let a0 = crate::test_alloc::count();
        call_with_regs(fake_on_tick_addr());
        call_with_regs(fake_on_tick_addr());
        assert_eq!(
            crate::test_alloc::count(),
            a0,
            "手放す tick と次の tick のゲームのスレッドで確保した"
        );
        assert_eq!(NET_ON.load(Ordering::SeqCst), 0, "手放していない");
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_CLOSING);
        assert!(
            matches!(
                CLOSING.lock().unwrap().as_ref().map(|c| &c.slot),
                Some(Released::Watch(_))
            ),
            "郵便受けに観戦者のセッションを置いていない"
        );
        assert_eq!(game_ui().unwrap().stats().teardowns, 1);
        let (feeds, hits) = hook_tick();
        assert_eq!(feeds, vec![(0, 0), (1, 0), (2, 0)]);
        assert_eq!(hits, 0);
        let link = Arc::clone(game_ui().unwrap().link());
        link.publish(&Note {
            seq: 77,
            event: Event::SpectateEnded,
            state: CodeState::Idle,
            ..Note::default()
        });
        let mut reopened = false;
        relink_tick_with(|| {
            reopened = true;
            None
        });
        assert!(!reopened, "何も選ばれていないのに開き直した");
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_IDLE);
        assert!(CLOSING.lock().unwrap().is_none());
        assert_eq!(
            link.take_order(),
            None,
            "指示のリングバッファに残った指示を捨てていない（溜まると新しい指示を捨てる）"
        );
        assert_eq!(
            link.note().map(|n| (n.seq, n.event)),
            Some((77, Event::SpectateEnded)),
            "観戦の終わりの理由を消した（対戦者のセッションの片づけ `reset_for_next_watcher` と取り違えた）"
        );
        assert_eq!(WATCHES_CLOSED.load(Ordering::SeqCst), watches0 + 1);
        let past = PAST_WATCHES.lock().unwrap().concat();
        assert!(
            past.contains(&format!("{} 回目の観戦（片づけた", watches0 + 1)),
            "{past}"
        );
        assert!(
            !crate::spectate_join::finished(),
            "片づけた後も終わった印が残る"
        );
        let (_, other) = net_status();
        assert!(
            other.contains("回目の観戦（片づけた"),
            "本ログに出ない: {other}"
        );
        let _ = th.stop();
    }

    #[test]
    fn a_newly_placed_watcher_box_does_not_keep_the_previous_watch_counts() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        const Z: u32 = 0x0001;
        fake_match_screen(4);
        arm_menu_run([Z, 0, Z]);
        let _restore = WatchRestore::new();
        WATCH_STATUS.fill_for_test(7);
        let th = post_watch_box();
        hook_tick();
        assert_eq!(NET_ON.load(Ordering::SeqCst), 1);
        let fresh = crate::spectate_watch::WatchStatus::new();
        with_watch_play(|wp| fresh.publish(wp));
        assert_eq!(WATCH_STATUS.text(), fresh.text());
        let _ = th.stop();
    }

    #[test]
    fn a_closed_watcher_box_hands_its_room_counts_to_the_log_once() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _j = crate::spectate_join::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::spectate_join::tests::reset_globals();
        PAST_WATCHES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let _ = take_watch_ends();
        assert_eq!(watch_live_text(), None);
        let _shared = crate::spectate_join::tests::plant_active_for_test();
        let live = watch_live_text().expect("セッションがあるのに途中経過の材料が無い");
        assert!(
            live.contains("観戦者のルーム（") && live.contains("入った 1"),
            "{live}"
        );
        assert!(take_watch_ends().is_empty(), "片づける前に節がある");
        let n0 = WATCHES_CLOSED.load(Ordering::SeqCst);
        let (w, th) = watch_box();
        let link = Arc::new(crate::net_ui::UiLink::new());
        let mark = link.order_mark();
        close_watch(*w, &link, mark);
        let _ = th.stop();
        assert_eq!(WATCHES_CLOSED.load(Ordering::SeqCst), n0 + 1);
        assert_eq!(watch_live_text(), None, "片づけた後も途中経過の材料が残る");
        let ends = take_watch_ends();
        assert_eq!(ends.len(), 1, "{ends:?}");
        assert_eq!(ends[0].0, n0 + 1, "節の番号が「n 回目の観戦」と違う");
        assert!(
            ends[0].1.contains("入った 1") && ends[0].1.contains("受信 "),
            "{ends:?}"
        );
        assert!(take_watch_ends().is_empty(), "同じ節を 2 回取り出せる");
        let (_, other) = net_status();
        assert_eq!(
            other
                .matches("観戦者のルーム（観戦用のルームへ入り")
                .count(),
            1,
            "{other}"
        );
        assert!(other.contains(&format!("{} 回目の観戦（片づけた", n0 + 1)));
        crate::spectate_join::tests::reset_globals();
        PAST_WATCHES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    #[test]
    fn request_spectate_follows_the_open_state() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _j = crate::spectate_join::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        fake_match_screen(2);
        arm_menu_run([0, 0, 0]);
        let _restore = WatchRestore::new();
        if LAZY.get().is_none() {
            OPEN_STATE.store(OPEN_IDLE, Ordering::SeqCst);
            SPECTATE_AFTER.store(1, Ordering::SeqCst);
            request_spectate();
            assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_IDLE);
            assert_eq!(
                SPECTATE_AFTER.load(Ordering::SeqCst),
                0,
                "観戦の予定が残った"
            );
            SPECTATE_AFTER.store(1, Ordering::SeqCst);
            request_open();
            assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_IDLE);
            assert_eq!(
                SPECTATE_AFTER.load(Ordering::SeqCst),
                0,
                "「作る」の頼みが観戦の予定を残した"
            );
        }
        OPEN_STATE.store(OPEN_CLOSING, Ordering::SeqCst);
        request_spectate();
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_REOPEN);
        assert_eq!(SPECTATE_AFTER.load(Ordering::SeqCst), 1);
        request_spectate();
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_REOPEN);
        OPEN_STATE.store(OPEN_BUSY, Ordering::SeqCst);
        request_spectate();
        assert_eq!(
            OPEN_STATE.load(Ordering::SeqCst),
            OPEN_BUSY,
            "開いている最中に 2 本目を起こした"
        );
        OPEN_STATE.store(OPEN_CLOSING, Ordering::SeqCst);
        SPECTATE_AFTER.store(1, Ordering::SeqCst);
        request_open();
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_REOPEN);
        assert_eq!(
            SPECTATE_AFTER.load(Ordering::SeqCst),
            0,
            "観戦の予定が残った"
        );
        *CLOSING.lock().unwrap() = None;
        let (w, th0) = watch_box();
        *CLOSING.lock().unwrap() = Some(Closing {
            slot: Released::Watch(w),
            link: Arc::new(UiLink::new()),
            mark: 0,
        });
        OPEN_STATE.store(OPEN_CLOSING, Ordering::SeqCst);
        SPECTATE_AFTER.store(1, Ordering::SeqCst);
        let mut opened = false;
        relink_tick_with(|| {
            opened = true;
            None
        });
        assert!(opened, "観戦の予定があるのに、手放した後に開かない");
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_IDLE);
        let _ = th0.stop();
        OPEN_STATE.store(OPEN_BUSY, Ordering::SeqCst);
        *PENDING.lock().unwrap() = Some(Ok(pending_box()));
        hook_tick();
        assert_eq!(NET_ON.load(Ordering::SeqCst), 1);
        request_spectate();
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            0,
            "待っているだけの対戦者のセッションを手放していない"
        );
        assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_CLOSING);
        assert_eq!(SPECTATE_AFTER.load(Ordering::SeqCst), 1);
        assert!(matches!(
            CLOSING.lock().unwrap().as_ref().map(|c| &c.slot),
            Some(Released::Play(_))
        ));
        *CLOSING.lock().unwrap() = None;
        SPECTATE_AFTER.store(0, Ordering::SeqCst);
        OPEN_STATE.store(OPEN_BUSY, Ordering::SeqCst);
        let Pending::Play(mut p) = pending_box() else {
            panic!("対戦者のセッションでない")
        };
        p.np.close(higanr_core::wire::ByeReason::Cancelled);
        *PENDING.lock().unwrap() = Some(Ok(Pending::Play(p)));
        hook_tick();
        let refused1 = SPECTATE_REFUSED.load(Ordering::Relaxed);
        request_spectate();
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            1,
            "終わりかけの対戦者のセッションを手放した"
        );
        assert_eq!(SPECTATE_REFUSED.load(Ordering::Relaxed), refused1 + 1);
        assert_eq!(SPECTATE_AFTER.load(Ordering::SeqCst), 0);
        stop();
        // SAFETY: 分岐は閉じている。検査はREAL_HOOK_TESTSの下で1本ずつ。
        unsafe { *NET.0.get() = None };
        NET_ON.store(0, Ordering::SeqCst);
        SCRIPT_ON.store(1, Ordering::SeqCst);
        let th = post_watch_box();
        hook_tick();
        assert!(matches!(
            // SAFETY: ゲームのスレッドは居ない（検査のスレッドが入口を呼ぶ）。REAL_HOOK_TESTSの下で1本ずつ。
            unsafe { (*NET.0.get()).as_ref() },
            Some(Slot::Watch(_))
        ));
        crate::spectate_join::set_run_for_test(2);
        let refused2 = SPECTATE_REFUSED.load(Ordering::Relaxed);
        request_spectate();
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            1,
            "終わっていない観戦者のセッションを手放した"
        );
        assert_eq!(SPECTATE_REFUSED.load(Ordering::Relaxed), refused2 + 1);
        with_watch_play(|wp| wp.set_phase_for_test(netplay::Phase::Ended));
        crate::spectate_join::set_run_for_test(1);
        request_spectate();
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            1,
            "ルームのスレッドが終わる前に手放した"
        );
        crate::spectate_join::set_run_for_test(2);
        request_spectate();
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            0,
            "終わった観戦者のセッションを手放していない"
        );
        assert_eq!(SPECTATE_AFTER.load(Ordering::SeqCst), 1);
        let _ = th.stop();
    }

    #[test]
    fn the_three_entry_paths_pass_the_spectate_decision_on() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _j = crate::spectate_join::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        fake_match_screen(2);
        arm_menu_run([0, 0, 0]);
        let _restore = WatchRestore::new();
        let asked = || SPECTATE_REQUESTS.load(Ordering::Relaxed);
        let n0 = asked();
        FORCE_SPECTATE_OPEN.store(1, Ordering::SeqCst);
        hook_tick();
        assert_eq!(asked(), n0 + 1, "メニューだけの経路が決定を見ない");
        if LAZY.get().is_none() {
            assert_eq!(OPEN_STATE.load(Ordering::SeqCst), OPEN_IDLE);
        }
        OPEN_STATE.store(OPEN_IDLE, Ordering::SeqCst);
        OPEN_STATE.store(OPEN_BUSY, Ordering::SeqCst);
        *PENDING.lock().unwrap() = Some(Ok(pending_box()));
        hook_tick();
        assert_eq!(NET_ON.load(Ordering::SeqCst), 1);
        let n1 = asked();
        FORCE_SPECTATE_OPEN.store(1, Ordering::SeqCst);
        hook_tick();
        assert_eq!(asked(), n1 + 1, "対戦者のセッションの経路が決定を見ない");
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            0,
            "待っているセッションを手放していない"
        );
        assert_eq!(SPECTATE_AFTER.load(Ordering::SeqCst), 1);
        *CLOSING.lock().unwrap() = None;
        SPECTATE_AFTER.store(0, Ordering::SeqCst);
        OPEN_STATE.store(OPEN_IDLE, Ordering::SeqCst);
        stop();
        // SAFETY: 分岐は閉じている。検査はREAL_HOOK_TESTSの下で1本ずつ。
        unsafe { *NET.0.get() = None };
        NET_ON.store(0, Ordering::SeqCst);
        SCRIPT_ON.store(1, Ordering::SeqCst);
        let th = post_watch_box();
        hook_tick();
        assert!(matches!(
            // SAFETY: ゲームのスレッドは居ない（検査のスレッドが入口を呼ぶ）。REAL_HOOK_TESTSの下で1本ずつ。
            unsafe { (*NET.0.get()).as_ref() },
            Some(Slot::Watch(_))
        ));
        let n2 = asked();
        FORCE_SPECTATE_OPEN.store(1, Ordering::SeqCst);
        hook_tick();
        assert_eq!(asked(), n2 + 1, "観戦者のセッションの経路が決定を見ない");
        assert_eq!(
            NET_ON.load(Ordering::SeqCst),
            1,
            "観戦中のセッションを手放した"
        );
        let _ = th.stop();
    }

    #[test]
    fn opening_the_watcher_net_builds_the_box_and_starts_the_room_thread() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _j = crate::spectate_join::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::spectate_join::tests::reset_globals();
        let relink = RELINK_STARTED.swap(1, Ordering::SeqCst);
        let mk = |extra: &str| -> &'static LazyNet {
            let s = crate::net_config::from_text(&format!(
                "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = game\nclipboard = file\nname = viewer\ndelay = 3\n{extra}"
            ))
            .unwrap()
            .unwrap();
            Box::leak(Box::new(LazyNet {
                settings: s,
                code_dir: None,
                ini_path: None,
                link: Arc::new(UiLink::new()),
            }))
        };
        let lazy = mk("");
        lazy.link.send(higanr_core::net_menu::Cmd::Spectate(
            higanr_core::room_input::RoomBuf::from_name("synth-open").unwrap(),
        ));
        let e = open_watch_net(lazy)
            .err()
            .expect("ルームサーバーが無いのに開いた");
        assert!(e.contains("room_server"), "{e}");
        let lazy2 = mk("room_server = ws://127.0.0.1:9\n");
        assert!(open_watch_net(lazy2).is_err(), "名が無いのに開いた");
        lazy2.link.send(higanr_core::net_menu::Cmd::Spectate(
            higanr_core::room_input::RoomBuf::from_name("synth-open").unwrap(),
        ));
        let w = open_watch_net(lazy2).expect("観戦者のネットワークを開けない");
        let n = lazy2.link.note().expect("最初の状態が書かれていない");
        assert!(
            n.state.is_spectate_busy() || n.state == CodeState::Idle,
            "最初の状態 {:?}",
            n.state
        );
        assert!(n.seq >= 1);
        let shown: String = n
            .room
            .iter()
            .take_while(|&&u| u != 0)
            .map(|&u| char::from_u32(u32::from(u)).unwrap_or('?'))
            .collect();
        assert_eq!(shown, "synth-open", "ルーム名が画面用の状態に載っていない");
        assert!(w.net.local_addr().is_some());
        assert!(RECV.lock().unwrap().is_some(), "受信スレッドを置いていない");
        let open = OPEN_INFO.lock().unwrap().clone().expect("開いた情報");
        assert!(open.local.is_some(), "受信ソケットのアドレスが無い");
        lazy2.link.send(higanr_core::net_menu::Cmd::SpectateCancel);
        let t0 = std::time::Instant::now();
        while !crate::spectate_join::finished() {
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(5),
                "取りやめで終わらない"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let n = lazy2.link.note().unwrap();
        assert_eq!(
            (n.state, n.event),
            (CodeState::Idle, Event::SpectateCancelled)
        );
        let notes = GAME_NET_NOTES.lock().unwrap().join("\n");
        assert!(notes.contains("観戦者のネットワークを開いた"), "{notes}");
        assert!(
            notes.contains("観戦: 早送り: 走査の call を書けなかった"),
            "{notes}"
        );
        assert!(
            !crate::rollback_win::scan_hooked(),
            "検査のプロセスで走査の call を書いた"
        );
        assert!(!notes.to_lowercase().contains("synth-open"), "{notes}");
        let WatchNetSlot { wp, net, .. } = *w;
        drop((wp, net));
        crate::spectate_join::stop_and_join();
        if let Some(r) = RECV.lock().unwrap().take() {
            let _ = r.stop();
        }
        *OPEN_INFO.lock().unwrap() = None;
        RELINK_STARTED.store(relink, Ordering::SeqCst);
        crate::spectate_join::tests::reset_globals();
    }

    #[test]
    fn a_watcher_box_runs_through_the_real_hook_and_lets_the_title_run() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        arm_io(fake_addrs(), feed_fn_addr(), local_fn_addr()).expect("arm_io");
        set_render_only_exit(crate::stub::testkit::fake_exit_addr());
        let (net, _th) =
            net_udp::open_for_code(std::net::SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let wp = WatchPlay::new(
            std::sync::Arc::new(WatchSlot::new()),
            WatchConfig {
                wait_budget_us: 16_000,
                margin_frames: WATCH_MARGIN_FRAMES,
                require_net_selection: false,
                ff_fps: higanr_core::spectate_pace::FF_FPS_DEFAULT,
            },
        );
        let here = &FAKE_DATA as *const _ as usize as u32;
        let slot = Slot::Watch(Box::new(WatchNetSlot {
            wp,
            net,
            shots: Default::default(),
        }));
        arm_slot(slot, 0x1234, &[(here, 16)]).expect("観戦者のセッションを置けない");
        start_net().expect("start_net");
        start().expect("観戦者のセッションが動いているのに分岐を開かない");
        let ticks0 = NET_STATUS.snapshot().ticks;
        let local0 = LOCAL_N.load(Ordering::SeqCst);
        for t in 0..4 {
            FEED_N.store(0, Ordering::SeqCst);
            let hits0 = TARGET_HITS.load(Ordering::SeqCst);
            call_with_regs(fake_on_tick_addr());
            assert_eq!(
                TARGET_HITS.load(Ordering::SeqCst) - hits0,
                1,
                "tick {t}: 元の飛び先"
            );
            assert!(feed_log().is_empty(), "tick {t}: feed した");
            let after = load(&AFTER);
            assert_eq!(after[3], REG_EBX, "tick {t}: ebx");
            assert_eq!(after[4], fake_this_addr(), "tick {t}: esi");
            assert_eq!(after[5], REG_EDI, "tick {t}: edi");
            assert_eq!(after[6], REG_EBP, "tick {t}: ebp");
            assert_eq!(after[7], PRE_ESP.load(Ordering::SeqCst), "tick {t}: esp");
        }
        let _ = ticks0;
        assert_eq!(NET_STATUS.snapshot().ticks, 4, "観戦者の判断を呼んでいない");
        assert_eq!(
            LOCAL_N.load(Ordering::SeqCst),
            local0,
            "コードの無い間にローカル入力を読んだ"
        );
        assert_eq!(NET_STATUS.snapshot().phase, 0, "繋がる前の段階");
        match_start_on();
        assert_eq!(NET_PANICKED.load(Ordering::SeqCst), 0);
        stop();
        // SAFETY: 分岐は閉じている。検査はREAL_HOOK_TESTSの下で1本ずつ。
        unsafe { *NET.0.get() = None };
        SET_STATE_FN.store(0, Ordering::SeqCst);
        GAME_TID.store(0, Ordering::SeqCst);
        set_render_only_exit(0);
    }

    #[test]
    fn the_save_view_of_a_watcher_box_carries_its_names_or_says_it_is_waiting() {
        use crate::replay_save::Watching;
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (net, _th) =
            net_udp::open_for_code(std::net::SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let wp = WatchPlay::new(
            std::sync::Arc::new(WatchSlot::new()),
            WatchConfig {
                wait_budget_us: 16_000,
                margin_frames: WATCH_MARGIN_FRAMES,
                require_net_selection: false,
                ff_fps: higanr_core::spectate_pace::FF_FPS_DEFAULT,
            },
        );
        let mut slot = Slot::Watch(Box::new(WatchNetSlot {
            wp,
            net,
            shots: Default::default(),
        }));
        let (np, w) = save_view(Some(&slot));
        assert!(np.is_none());
        assert_eq!(w, Watching::WaitingForNames, "名前を受けていない観戦者");
        if let Slot::Watch(s) = &mut slot {
            s.wp.set_names_for_test("いちろう", "B");
        }
        let (np, w) = save_view(Some(&slot));
        assert!(np.is_none());
        assert_eq!(
            w,
            Watching::Names([
                higanr_core::handshake::Name::new("いちろう"),
                higanr_core::handshake::Name::new("B")
            ])
        );
        assert_eq!(save_view(None).1, Watching::No);
    }

    #[test]
    fn arm_and_start_refuse_bad_setups() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        let s = || parse("scene=3 p1=Z\n").unwrap();
        assert!(arm(s(), fake_addrs(), 0, local_fn_addr()).is_err());
        let mut bad = fake_addrs();
        bad.pause = 0x10;
        assert!(
            arm(s(), bad, feed_fn_addr(), local_fn_addr())
                .unwrap_err()
                .contains("0x00000010")
        );
        arm(s(), fake_addrs(), feed_fn_addr(), local_fn_addr()).expect("arm");
        let t0 = progress().ticks;
        FEED_N.store(0, Ordering::SeqCst);
        call_with_regs(fake_on_tick_addr());
        assert_eq!(progress().ticks, t0);
        assert!(feed_log().is_empty());
        start().unwrap();
        assert!(arm(s(), fake_addrs(), feed_fn_addr(), local_fn_addr()).is_err());
        stop();
    }

    #[test]
    fn panic_in_tick_stops_script_and_shots() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        arm(
            parse("scene=3 p1=Z\n").unwrap(),
            fake_addrs(),
            feed_fn_addr(),
            local_fn_addr(),
        )
        .unwrap();
        start().unwrap();
        shot_win::set_on();
        PANIC_NEXT.store(true, Ordering::SeqCst);
        assert_eq!(script_on_tick(5), 0);
        assert_eq!(SCRIPT_ON.load(Ordering::SeqCst), 0);
        assert_eq!(shot_win::SHOT_ON.load(Ordering::SeqCst), 0);
        assert_eq!(progress().state, RunState::Panicked);
    }

    #[test]
    fn a_panic_with_the_net_on_makes_the_receive_thread_send_a_bye() {
        use higanr_core::auth::{AuthKey, Secret};
        use higanr_core::candidate::Candidates;
        use higanr_core::pong::PongResponder;
        use higanr_core::seal::{DirKeys, Sender};
        use higanr_core::wire::{self, ByeReason, Message};
        use std::net::{SocketAddr, UdpSocket};
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        const SID: u32 = 0x0B7E_0001;
        let dest = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        dest.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let path = dest.local_addr().unwrap();
        let key = AuthKey::derive(&Secret([0x44; 16]), SID);
        let dir = DirKeys::from_raw([0x45; 32], [0x46; 32]);
        let (mut net, th) = net_udp::open_for_code(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let r = PongResponder::new(
            SID,
            key.clone(),
            dir.opener(),
            dir.sealer(Sender::Pong),
            Candidates::from_addrs(&[path]).unwrap(),
            path,
        );
        assert!(netplay::Net::pong_install(&mut net, &r));
        let prev = RECV.lock().unwrap_or_else(|e| e.into_inner()).replace(th);
        prepare_entry(3);
        arm(
            parse("scene=3 p1=Z\n").unwrap(),
            fake_addrs(),
            feed_fn_addr(),
            local_fn_addr(),
        )
        .unwrap();
        start().unwrap();
        NET_ON.store(1, Ordering::SeqCst);
        PANIC_NEXT.store(true, Ordering::SeqCst);
        assert_eq!(script_on_tick(5), 0);
        assert_eq!(NET_ON.load(Ordering::SeqCst), 0);
        let panicked = NET_PANICKED.swap(0, Ordering::SeqCst);
        let mut buf = [0u8; 2048];
        let got = dest.recv_from(&mut buf).ok().and_then(|(n, _)| {
            wire::decode(&key, Some(&dir.swapped().opener()), &buf[..n])
                .ok()
                .map(|p| p.msg)
        });
        let th = std::mem::replace(&mut *RECV.lock().unwrap_or_else(|e| e.into_inner()), prev);
        drop(th);
        drop(net);
        assert_eq!(panicked, 1);
        assert_eq!(got, Some(Message::Bye(ByeReason::Cancelled)));
    }

    #[test]
    fn held_box_without_order_returns_one_and_counts_stray() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        arm(
            parse("scene=3 wait=100 p1=Z\n").unwrap(),
            fake_addrs(),
            feed_fn_addr(),
            local_fn_addr(),
        )
        .unwrap();
        start().unwrap();
        let (fed0, stray0) = (progress().fed, RB_STRAY.load(Ordering::SeqCst));
        RB_HELD.store(1, Ordering::SeqCst);
        let r = script_on_tick(0);
        RB_HELD.store(0, Ordering::SeqCst);
        stop();
        assert_eq!(r, 1, "0 を返した（poll_all へ飛ぶ）");
        assert_eq!(RB_STRAY.load(Ordering::SeqCst), stray0 + 1, "数えない");
        assert_eq!(progress().fed, fed0, "台本が進んだ");
        let stray = |n| RbCounts {
            stray: n,
            ..RbCounts::default()
        };
        let t = rollback_text_with(Some("S".into()), stray(2));
        assert!(t.contains("入力の入口 2 回"), "本ログに出ない: {t}");
        assert!(!rollback_text_with(Some("S".into()), stray(0)).contains("入力の入口"));
    }

    #[test]
    fn script_on_tick_does_not_allocate() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(1);
        static MENU: [AtomicU32; 0x1B240 / 4] = [const { AtomicU32::new(0) }; 0x1B240 / 4];
        FAKE_DATA[3].store(&MENU as *const _ as usize as u32, Ordering::SeqCst);
        crate::shot_win::tests::setup();
        arm(
            parse("scene=1 wait=2 p1=DOWN hold=3 inv=p1+p2 life1=3 gauge1=100\n").unwrap(),
            fake_addrs(),
            feed_fn_addr(),
            local_fn_addr(),
        )
        .unwrap();
        start().unwrap();
        let (s0, s1) = fake_player_slots();
        STATE_SLOTS[0].store(s0, Ordering::SeqCst);
        STATE_SLOTS[1].store(s1, Ordering::SeqCst);
        let writes0 = STATE_LOG.count();
        let a0 = crate::test_alloc::count();
        for k in 0..8 {
            script_on_tick(k);
        }
        let a1 = crate::test_alloc::count();
        assert_eq!(a1, a0, "ゲームのスレッドの経路で確保した");
        assert!(progress().fed >= 5, "押す道を通っていない");
        assert!(
            STATE_LOG.count() > writes0 && player_word(PLAYER_INV_TIMER_I) == 2,
            "状態の操作の経路を通っていない"
        );
        assert!(
            crate::shot_win::counters().placed > 0,
            "撮影の要求の経路を通っていない"
        );
        stop();
        crate::shot_win::tests::teardown();
    }

    #[test]
    fn a_watchers_local_tick_feeds_the_peeked_script_step_and_a_watching_tick_feeds_nothing() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(2);
        arm_io(fake_addrs(), feed_fn_addr(), local_fn_addr()).expect("arm_io");
        let mut io = real_io().expect("real_io");
        let script = || Engine::new(parse("scene=2 wait=1 p1=Z p2=ESC hold=3\n").unwrap());
        let mut e = script();
        let fed0 = FED.load(Ordering::SeqCst);
        let mut seen = Vec::new();
        for (k, action) in [
            Action::Local,
            Action::Menu,
            Action::RenderOnly,
            Action::Local,
            Action::Local,
        ]
        .into_iter()
        .enumerate()
        {
            FEED_N.store(0, Ordering::SeqCst);
            let (word, peeked) = {
                let mut g = NetGame::new(&mut io, Some(&mut e), fake_addrs());
                let w = g.peek_local_input();
                (w, g.peeked)
            };
            assert!(peeked.is_some(), "k={k}: 読みが台本を進めていない");
            let esc_now = word & keys::ESC != 0;
            assert_eq!(word & !keys::ESC, LOCAL_VALUE as u16, "k={k}");
            let ret = watch_return(action, Some(&mut e), &mut io, k as u32, peeked);
            seen.push((
                action,
                feed_log(),
                ret,
                matches!(e.status(), Status::Done),
                esc_now,
            ));
        }
        let (z, esc) = (u32::from(keys::Z), u32::from(keys::ESC));
        assert_eq!(
            seen.iter().map(|s| (s.0, s.2)).collect::<Vec<_>>(),
            vec![
                (Action::Local, 1),
                (Action::Menu, 1),
                (Action::RenderOnly, 2),
                (Action::Local, 1),
                (Action::Local, 0), // 台本が終わったLocalは 0 = 元の飛び先
            ]
        );
        let feeds: Vec<_> = seen.iter().map(|s| s.1.clone()).collect();
        assert_eq!(
            feeds,
            vec![
                vec![(0, 0), (1, 0), (2, 0)],
                vec![],
                vec![],
                vec![(0, z), (1, esc), (2, z | esc)],
                vec![],
            ],
            "tick ごとの feed（観戦中の tick は空、台本の入力ワードが入るのは Local の押す tick だけ）"
        );
        assert_eq!(
            seen.iter().map(|s| s.3).collect::<Vec<_>>(),
            vec![false, false, false, false, true],
            "台本が 1 tick に 1 回ずつ進んでいない"
        );
        assert_eq!(
            seen.iter().map(|s| s.4).collect::<Vec<_>>(),
            vec![false, true, true, true, false],
            "読みに見える台本の Esc"
        );
        assert_eq!(
            FED.load(Ordering::SeqCst) - fed0,
            2,
            "feed した tick の数（Local のうち台本が入力ワードを持つ tick）"
        );
        let mut e2 = script();
        FEED_N.store(0, Ordering::SeqCst);
        assert_eq!(
            watch_return(Action::Local, Some(&mut e2), &mut io, 0, None),
            1
        );
        assert_eq!(feed_log(), vec![(0, 0), (1, 0), (2, 0)]);
        FEED_N.store(0, Ordering::SeqCst);
        assert_eq!(
            watch_return(Action::Local, Some(&mut e2), &mut io, 1, None),
            1
        );
        assert_eq!(feed_log(), vec![(0, z), (1, esc), (2, z | esc)]);
        assert_eq!(watch_return(Action::Local, None, &mut io, 2, None), 0);
        stop();
    }

    static FAKE_PLAYER: [AtomicU32; PLAYER_GAUGE as usize / 4 + 1] =
        [const { AtomicU32::new(0) }; PLAYER_GAUGE as usize / 4 + 1];
    static FAKE_PLAYER_SLOTS: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];

    fn fake_player_slots() -> (u32, u32) {
        for off in [
            PLAYER_INV_TIMER_F,
            PLAYER_INV_TIMER_I,
            PLAYER_LIFE,
            PLAYER_GAUGE,
        ] {
            FAKE_PLAYER[off as usize / 4].store(0, Ordering::SeqCst);
        }
        FAKE_PLAYER_SLOTS[0].store(&FAKE_PLAYER as *const _ as usize as u32, Ordering::SeqCst);
        FAKE_PLAYER_SLOTS[1].store(0, Ordering::SeqCst);
        let a = |x: &'static AtomicU32| x as *const AtomicU32 as usize as u32;
        (a(&FAKE_PLAYER_SLOTS[0]), a(&FAKE_PLAYER_SLOTS[1]))
    }

    fn player_word(off: u32) -> u32 {
        FAKE_PLAYER[off as usize / 4].load(Ordering::SeqCst)
    }

    #[test]
    fn state_ops_are_written_through_the_real_hook() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        arm(
            parse("scene=3 wait=1 inv=p1 life1=2 gauge1=300\nscene=3 wait=3\n").unwrap(),
            fake_addrs(),
            feed_fn_addr(),
            local_fn_addr(),
        )
        .unwrap();
        let (s0, s1) = fake_player_slots();
        STATE_SLOTS[0].store(s0, Ordering::SeqCst);
        STATE_SLOTS[1].store(s1, Ordering::SeqCst);
        start().unwrap();
        let fields = || {
            [
                PLAYER_INV_TIMER_F,
                PLAYER_INV_TIMER_I,
                PLAYER_LIFE,
                PLAYER_GAUGE,
            ]
            .map(player_word)
        };
        let clear = || {
            for off in [
                PLAYER_INV_TIMER_F,
                PLAYER_INV_TIMER_I,
                PLAYER_LIFE,
                PLAYER_GAUGE,
            ] {
                FAKE_PLAYER[off as usize / 4].store(0, Ordering::SeqCst);
            }
        };
        let two = 2.0f32.to_bits();
        FAKE_DATA[1].store(1, Ordering::SeqCst);
        call_with_regs(fake_on_tick_addr());
        assert_eq!(fields(), [0; 4], "読み込み中に書いた");
        FAKE_DATA[1].store(0, Ordering::SeqCst);
        call_with_regs(fake_on_tick_addr());
        assert_eq!(fields(), [two, 2, 2, 300.0f32.to_bits()]);
        for t in [3, 4] {
            clear();
            call_with_regs(fake_on_tick_addr());
            assert_eq!(fields(), [two, 2, 0, 0], "tick {t}");
        }
        clear();
        call_with_regs(fake_on_tick_addr());
        assert_eq!(progress().state, RunState::Done);
        assert_eq!(SCRIPT_ON.load(Ordering::SeqCst), 0);
        assert_eq!(fields(), [0; 4], "台本が終わった tick に書いた");
        let text = STATE_LOG.text();
        assert!(text.contains("1P のライフ（+0xA8）に 2 を書いた"), "{text}");
        assert!(
            text.contains("1P のゲージ（+0x30388）に 300 を書いた"),
            "{text}"
        );
        assert!(text.contains("無敵を書いた tick 1P 3 / 2P 0"), "{text}");
        assert!(
            text.contains("書き込みに失敗した tick 1P 0 / 2P 0"),
            "{text}"
        );
        stop();
    }

    #[test]
    fn script_typed_fields_reach_the_room_input_only_while_the_gate_is_open() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _t = crate::text_input_win::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let pushed0 = TYPED_PUSHED.load(Ordering::Relaxed);
        let dropped0 = TYPED_DROPPED.load(Ordering::Relaxed);
        prepare_entry(3);
        arm(
            parse("scene=3 wait=1 bs=2 type=ab enter=1\nscene=3 wait=1 type=cd\nscene=3 wait=3\n")
                .unwrap(),
            fake_addrs(),
            feed_fn_addr(),
            local_fn_addr(),
        )
        .unwrap();
        start().unwrap();
        let mut out = [0u16; 16];
        crate::text_input_win::test_set_ring_open(true);
        call_with_regs(fake_on_tick_addr());
        let n = crate::text_input_win::drain(&mut out);
        assert_eq!(out[..n], [0x08, 0x08, 0x61, 0x62, 0x0D], "入る順・文字");
        crate::text_input_win::test_set_ring_open(false);
        call_with_regs(fake_on_tick_addr());
        assert_eq!(
            crate::text_input_win::drain(&mut out),
            0,
            "閉じているのに入った"
        );
        crate::text_input_win::test_set_ring_open(true);
        for _ in 0..6 {
            call_with_regs(fake_on_tick_addr());
        }
        assert_eq!(progress().state, RunState::Done);
        assert_eq!(
            crate::text_input_win::drain(&mut out),
            0,
            "台本が終わった後に入った"
        );
        assert_eq!(TYPED_PUSHED.load(Ordering::Relaxed) - pushed0, 5);
        assert_eq!(TYPED_DROPPED.load(Ordering::Relaxed) - dropped0, 2);
        crate::text_input_win::test_set_ring_open(false);
        stop();
    }

    #[test]
    fn state_ops_are_refused_through_the_real_hook_when_net_is_on() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        // SAFETY: 分岐は閉じている（`prepare_entry`の`stop`）。検査はREAL_HOOK_TESTSの下で1本ずつ。
        unsafe { *NET.0.get() = None };
        arm(
            parse("scene=3 wait=1 inv=p1 life1=2\nscene=3 wait=3\n").unwrap(),
            fake_addrs(),
            feed_fn_addr(),
            local_fn_addr(),
        )
        .unwrap();
        let (s0, s1) = fake_player_slots();
        STATE_SLOTS[0].store(s0, Ordering::SeqCst);
        STATE_SLOTS[1].store(s1, Ordering::SeqCst);
        NET_ON.store(1, Ordering::SeqCst);
        start().unwrap();
        for _ in 0..3 {
            call_with_regs(fake_on_tick_addr());
        }
        let words = [PLAYER_INV_TIMER_F, PLAYER_INV_TIMER_I, PLAYER_LIFE].map(player_word);
        assert_eq!(words, [0; 3], "ネットワークの実行で書いた");
        let text = STATE_LOG.text();
        assert!(
            text.contains("状態の操作を書かずに断った（ネットワーク（lockstep）の実行"),
            "{text}"
        );
        assert!(
            text.contains("1P のライフ 2 を、断ったので書かずに捨てた"),
            "{text}"
        );
        stop();
    }

    pub(super) fn temp_dir(tag: &str) -> PathBuf {
        let d = crate::test_dir::temp_dir(tag);
        std::fs::create_dir_all(d.join("logs")).unwrap();
        d
    }

    #[test]
    fn script_file_is_read_and_moved_without_replacing() {
        let d = temp_dir("move");
        let mut h = RealScriptHost {
            dll_dir: Some(d.clone()),
            run_path: Some(d.join("logs").join("dll_x.log")),
            exe_dir: Some(d.join("game")),
        };
        assert_eq!(h.read_script(), Ok(None));
        std::fs::write(d.join(SCRIPT_FILE), b"scene=1\n").unwrap();
        assert_eq!(h.read_script(), Ok(Some(b"scene=1\n".to_vec())));
        assert_eq!(h.move_script().as_deref(), Ok("dll_x_script.txt"));
        assert!(!d.join(SCRIPT_FILE).exists(), "元が残った");
        assert_eq!(
            std::fs::read(d.join("logs").join("dll_x_script.txt")).unwrap(),
            b"scene=1\n"
        );
        std::fs::write(d.join(SCRIPT_FILE), b"scene=2\n").unwrap();
        let e = h.move_script().unwrap_err();
        assert!(e.contains("移動不能"), "{e}");
        assert_eq!(
            std::fs::read(d.join("logs").join("dll_x_script.txt")).unwrap(),
            b"scene=1\n"
        );
        assert!(d.join(SCRIPT_FILE).exists());
        let mut inside = RealScriptHost {
            dll_dir: Some(d.clone()),
            run_path: Some(d.join("logs").join("dll_y.log")),
            exe_dir: Some(d.clone()),
        };
        assert!(inside.read_script().is_err());
        assert!(inside.move_script().is_err());
        assert!(d.join(SCRIPT_FILE).exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_decided_name_is_used_by_the_next_net() {
        let d = temp_dir("namenext");
        let link = Arc::new(UiLink::new());
        let s = crate::net_config::from_text(
            "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = game\nclipboard = file\nname = ini-synth\n",
        )
        .unwrap()
        .unwrap();
        let lazy = LazyNet {
            settings: s,
            code_dir: Some(d.clone()),
            ini_path: None,
            link: Arc::clone(&link),
        };
        assert_eq!(
            lazy.settings_now().name,
            "ini-synth",
            "決める前に名前が変わった"
        );
        let name = |t: &str| NameBuf::from_name(t).unwrap();
        link.send(higanr_core::net_menu::Cmd::Name(name("first-one")));
        assert_eq!(lazy.settings_now().name, "first-one");
        assert_eq!(
            lazy.settings.name, "ini-synth",
            "起動のときの設定を書き換えた"
        );
        link.send(higanr_core::net_menu::Cmd::Name(name("second")));
        assert_eq!(lazy.settings_now().name, "second");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn legacy_files_move_into_the_ini_from_the_code_dir_unless_it_is_in_the_game_folder() {
        let d = temp_dir("legacy_host");
        let ini = d.join("HiganRTool.ini");
        std::fs::write(&ini, "[netplay]\nenable = 1\n").unwrap();
        let code = d.join("code");
        std::fs::create_dir_all(&code).unwrap();
        std::fs::write(code.join("player_name.txt"), "saved-synth\n").unwrap();
        let host = |exe_dir: PathBuf| RealScriptHost {
            dll_dir: Some(d.clone()),
            run_path: Some(d.join("logs").join("dll_x.log")),
            exe_dir: Some(exe_dir),
        };
        // ゲームのフォルダの中のフォルダには触らない。
        assert!(host(d.clone()).migrate_legacy().is_empty());
        assert!(code.join("player_name.txt").exists());
        assert!(
            !std::fs::read_to_string(&ini)
                .unwrap()
                .contains("saved-synth")
        );
        assert_eq!(host(d.join("game")).migrate_legacy().len(), 1);
        assert!(!code.join("player_name.txt").exists());
        assert!(
            std::fs::read_to_string(&ini)
                .unwrap()
                .contains("name = saved-synth")
        );
        // iniのcode_dirのフォルダも見る。
        std::fs::write(&ini, "[netplay]\nenable = 1\ncode_dir = other\n").unwrap();
        std::fs::create_dir_all(d.join("other")).unwrap();
        std::fs::write(d.join("other").join("player_name.txt"), "other-synth\n").unwrap();
        assert_eq!(host(d.join("game")).migrate_legacy().len(), 1);
        assert!(
            std::fs::read_to_string(&ini)
                .unwrap()
                .contains("name = other-synth")
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn open_net_that_cannot_bind_tells_the_window() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let taken = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = taken.local_addr().unwrap().port();
        let d = temp_dir("not_started");
        let code = d.join("code");
        let text = format!("[netplay]\nenable = 1\nbind = 127.0.0.1:{port}\ncode_side = offer\n");
        let s = crate::net_config::from_text(&text).unwrap().unwrap();
        assert!(open_net(&s, 0, Some(code.clone()), None).is_err());
        let status = std::fs::read_to_string(code.join(net_code::STATUS_FILE)).unwrap();
        assert!(status.contains(net_code::show_not_started()), "{status}");
        let text = format!(
            "[netplay]\nenable = 1\nbind = 127.0.0.1:{port}\npeer = 127.0.0.1:47002\nsession = 1\n"
        );
        let s = crate::net_config::from_text(&text).unwrap().unwrap();
        let other = d.join("other");
        assert!(open_net(&s, 0, Some(other.clone()), None).is_err());
        assert!(!other.exists());
        drop(taken);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn open_net_with_mapped_and_no_stun_answer_tells_the_window() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let d = temp_dir("mapped_no_stun");
        let code = d.join("code");
        let text = "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = answer\nstun = stun.test.example:3478\ncandidates = mapped\n";
        let s = crate::net_config::from_text(text).unwrap().unwrap();
        let e = open_net(&s, 0, Some(code.clone()), None).unwrap_err();
        assert!(
            e.contains("candidates = mapped") && e.contains("STUN は使わない"),
            "{e}"
        );
        let status = std::fs::read_to_string(code.join(net_code::STATUS_FILE)).unwrap();
        assert!(status.contains(net_code::show_not_started()), "{status}");
        assert!(!code.join(net_code::MY_CODE_FILE).exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn only_the_game_menu_run_waits_for_ready() {
        for (side, want) in [
            ("code_side = game\nclipboard = file\n", true),
            ("code_side = offer\n", false),
            ("code_side = answer\n", false),
            ("peer = 127.0.0.1:47002\nsession = 1\n", false),
        ] {
            let text = format!("[netplay]\nenable = 1\nbind = 127.0.0.1:0\n{side}");
            let s = crate::net_config::from_text(&text).unwrap().unwrap();
            assert_eq!(play_config(&s, false).match_gate, want, "{side}");
        }
    }

    #[test]
    fn head_wait_reaches_the_play_config() {
        for (line, want) in [
            ("", netplay::HEAD_WAIT_CAP_US),
            ("head_wait = 1\n", netplay::HEAD_WAIT_CAP_US),
            ("head_wait = 0\n", 0),
        ] {
            let text =
                format!("[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = offer\n{line}");
            let s = crate::net_config::from_text(&text).unwrap().unwrap();
            assert_eq!(play_config(&s, false).head_wait_cap_us, want, "{line:?}");
        }
    }

    #[test]
    fn the_first_thread_claims_the_game_thread_and_others_are_refused() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        GAME_TID.store(0, Ordering::SeqCst);
        assert!(!on_game_thread(), "未設定なのにゲームのスレッドと答えた");
        assert!(claim_game_tid());
        assert!(claim_game_tid(), "2 回目");
        assert!(on_game_thread());
        let other = std::thread::spawn(|| (claim_game_tid(), on_game_thread()));
        assert_eq!(other.join().unwrap(), (false, false));
        assert!(on_game_thread(), "別のスレッドに替わった");
        GAME_TID.store(0, Ordering::SeqCst);
    }

    #[test]
    fn a_finished_script_closes_the_net_unless_the_ini_keeps_it() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let ended = |script: Option<Status>, keep: u32| {
            let peer = SocketAddr::from(([127, 0, 0, 1], 9));
            let (mut net, _th) =
                net_udp::open(SocketAddr::from(([127, 0, 0, 1], 0)), &[peer]).unwrap();
            let cfg = higanr_core::link::Config::single(
                higanr_core::handshake::Config {
                    session_id: 1,
                    role_nonce: 1,
                    latency: 2,
                    name: higanr_core::handshake::Name::new("t"),
                    host_seat: higanr_core::wire::Seat::P1,
                },
                higanr_core::auth::Secret([1; 16]),
                peer,
                higanr_core::seal::KeySeed([0x4B; 32]),
            );
            let mut np = NetPlay::new(cfg, netplay::Config::default(), &mut net);
            let before = KEEP_AFTER_SCRIPT.swap(keep, Ordering::SeqCst);
            close_after_script(&mut np, script);
            KEEP_AFTER_SCRIPT.store(before, Ordering::SeqCst);
            np.phase() == netplay::Phase::Ended
        };
        assert!(ended(Some(Status::Done), 0));
        assert!(!ended(Some(Status::Done), 1));
        assert!(!ended(Some(Status::Running { step: 0 }), 0));
        assert!(!ended(None, 0));
    }

    #[test]
    fn a_script_step_places_its_shot_and_publishes_the_progress() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        // 撮影は無効なので要求は捨てた数に出る。
        shot_win::set_off();
        let dropped = || shot_win::counters().dropped_off;
        let step = |shot, step| {
            Some(ScriptStep {
                shot,
                step,
                status: Status::Running { step },
                ended: false,
            })
        };
        let n = dropped();
        publish_script_step(step(0, 4), 1);
        assert_eq!((dropped() - n, STEP.load(Ordering::SeqCst)), (0, 4));
        publish_script_step(step(higanr_core::script::POST, 5), 1);
        assert_eq!((dropped() - n, STEP.load(Ordering::SeqCst)), (1, 5));
        publish_script_step(None, 1);
        assert_eq!((dropped() - n, STEP.load(Ordering::SeqCst)), (1, 5));
        stop();
        STEP.store(0, Ordering::SeqCst);
        STATE.store(0, Ordering::SeqCst);
    }

    #[test]
    fn a_write_to_an_unmapped_address_is_reported() {
        let at = AtomicU32::new(0x1122_3344);
        assert!(write_own(at.as_ptr() as u32, &[0x55]));
        assert_eq!(at.load(Ordering::SeqCst), 0x1122_3355);
        assert!(write_own_u32(at.as_ptr() as u32, 7));
        assert_eq!(at.load(Ordering::SeqCst), 7);
        assert!(!write_own(1, &[0]));
    }

    #[test]
    fn the_wait_text_names_the_timer() {
        assert_eq!(wait_text(true), "高分解能の待機タイマー");
        assert_eq!(wait_text(false), "イベントだけ（ms に丸められる）");
    }

    #[test]
    fn a_bounded_list_drops_the_oldest() {
        let mut v = Vec::new();
        for i in 0..5 {
            push_bounded(&mut v, 3, i);
        }
        assert_eq!(v, [2, 3, 4]);
    }

    #[test]
    fn the_watch_scan_borrows_only_a_watch_box_on_the_game_thread_of_a_running_net() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        let peer = std::net::SocketAddr::from(([127, 0, 0, 1], 9));
        let (mut net, _th) =
            net_udp::open(std::net::SocketAddr::from(([127, 0, 0, 1], 0)), &[peer]).unwrap();
        let cfg = higanr_core::link::Config::single(
            higanr_core::handshake::Config {
                session_id: 1,
                role_nonce: 1,
                latency: 2,
                name: higanr_core::handshake::Name::new("t"),
                host_seat: higanr_core::wire::Seat::P1,
            },
            higanr_core::auth::Secret([1; 16]),
            peer,
            higanr_core::seal::KeySeed([0x4B; 32]),
        );
        let np = NetPlay::new(cfg, netplay::Config::default(), &mut net);
        // SAFETY: 分岐は閉じている（`prepare_entry`の`stop`）。ゲームのスレッドは居ない。検査はREAL_HOOK_TESTSの下で1本ずつ。
        unsafe { *NET.0.get() = Some(Slot::Play(Box::new(NetSlot { np, net }))) };
        // SAFETY: 引数のない呼び出し。
        let tid = unsafe { GetCurrentThreadId() };
        let lent = || watch_slot_for_scan().is_some();
        NET_ON.store(1, Ordering::SeqCst);
        GAME_TID.store(tid, Ordering::SeqCst);
        assert!(!lent(), "Play の入れ物を貸した");
        // Watchのコンテナ（対照）。
        let (wnet, _wth) =
            net_udp::open_for_code(std::net::SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let wp = WatchPlay::new(
            std::sync::Arc::new(WatchSlot::new()),
            WatchConfig {
                wait_budget_us: 16_000,
                margin_frames: WATCH_MARGIN_FRAMES,
                require_net_selection: false,
                ff_fps: higanr_core::spectate_pace::FF_FPS_DEFAULT,
            },
        );
        let wslot = Box::new(WatchNetSlot {
            wp,
            net: wnet,
            shots: Default::default(),
        });
        // SAFETY: 同上。上の借用は残っていない（`lent`は真偽だけを返す）。
        unsafe { *NET.0.get() = Some(Slot::Watch(wslot)) };
        assert!(
            lent(),
            "Watch の入れ物でそろっているのに貸さない（検査が素通り）"
        );
        for other in [tid.wrapping_add(1), 0] {
            GAME_TID.store(other, Ordering::SeqCst);
            assert!(!lent(), "GAME_TID = {other} でも貸した");
        }
        GAME_TID.store(tid, Ordering::SeqCst);
        NET_ON.store(0, Ordering::SeqCst);
        assert!(!lent(), "NET_ON 0 で貸した");
        // SAFETY: 同上。
        unsafe { *NET.0.get() = None };
        GAME_TID.store(0, Ordering::SeqCst);
    }

    #[test]
    fn the_head_wait_hook_borrows_the_box_only_on_the_game_thread_of_a_running_play_net() {
        let _g = REAL_HOOK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        prepare_entry(3);
        let peer = std::net::SocketAddr::from(([127, 0, 0, 1], 9));
        let (mut net, _th) =
            net_udp::open(std::net::SocketAddr::from(([127, 0, 0, 1], 0)), &[peer]).unwrap();
        let cfg = higanr_core::link::Config::single(
            higanr_core::handshake::Config {
                session_id: 1,
                role_nonce: 1,
                latency: 2,
                name: higanr_core::handshake::Name::new("t"),
                host_seat: higanr_core::wire::Seat::P1,
            },
            higanr_core::auth::Secret([1; 16]),
            peer,
            higanr_core::seal::KeySeed([0x4B; 32]),
        );
        let np = NetPlay::new(cfg, netplay::Config::default(), &mut net);
        // SAFETY: 分岐は閉じている（`prepare_entry`の`stop`）。ゲームのスレッドは居ない。検査はREAL_HOOK_TESTSの下で1本ずつ。
        unsafe { *NET.0.get() = Some(Slot::Play(Box::new(NetSlot { np, net }))) };
        // SAFETY: 引数のない呼び出し。
        let tid = unsafe { GetCurrentThreadId() };
        let lent = || head_wait_slot().is_some();
        // 対照: 4つがそろえば対戦のネットワークのセッションを先頭のフックへ貸す。
        NET_ON.store(1, Ordering::SeqCst);
        GAME_TID.store(tid, Ordering::SeqCst);
        RB_HELD.store(0, Ordering::SeqCst);
        assert!(lent(), "そろっているのに貸さない（検査が素通り）");
        for other in [tid.wrapping_add(1), 0] {
            GAME_TID.store(other, Ordering::SeqCst);
            assert!(!lent(), "GAME_TID = {other} でも貸した");
            head_wait_hook();
        }
        GAME_TID.store(tid, Ordering::SeqCst);
        RB_HELD.store(1, Ordering::SeqCst);
        assert!(!lent(), "RB_HELD の間に貸した");
        RB_HELD.store(0, Ordering::SeqCst);
        NET_ON.store(0, Ordering::SeqCst);
        assert!(!lent(), "NET_ON 0 で貸した");
        NET_ON.store(1, Ordering::SeqCst);
        // SAFETY: 同上。上の借用は残っていない（`lent`は真偽だけを返す）。
        unsafe { *NET.0.get() = None };
        assert!(!lent(), "入れ物が無いのに貸した");
        NET_ON.store(0, Ordering::SeqCst);
        GAME_TID.store(0, Ordering::SeqCst);
    }

    #[test]
    fn the_watch_target_is_the_picked_row_or_the_typed_name_and_never_a_stale_pick() {
        use higanr_core::net_menu::Cmd;
        use higanr_core::room::RoomName;
        use higanr_core::watch_list::{WatchName, WatchRow};
        let link = UiLink::new();
        assert!(watch_target(&link).is_err(), "何も置いていない");
        // 打ったルーム名: その名から観戦用のルームを導く。
        let typed = higanr_core::room_input::RoomBuf::from_name("Typed-Room").unwrap();
        link.send(Cmd::Spectate(typed));
        let (room, shown) = watch_target(&link).unwrap();
        assert_eq!(room, typed.parse().unwrap().spectate_of());
        assert_eq!(shown, "Typed-Room");
        // 一覧から選んだ行。ハッシュから観戦用のルーム名を戻し、左上の名は「1P vs 2P」になる。対戦のホストが割り当てた名から導く名と同じ。
        let q = RoomName::parse_server_rules("q.0123456789abcdef0123456789abcd").unwrap();
        let row = WatchRow {
            hash: [0x60, 0x4d, 0x50, 0x2a, 0x39, 0x81, 0x06, 0x5f],
            p1: WatchName::parse("Alice").unwrap(),
            p2: WatchName::parse("Bob").unwrap(),
            mode: higanr_core::wire::Mode::Rollback,
            delay: 1,
            watchers: 0,
            cap: 10,
        };
        link.send(Cmd::SpectateListed(row));
        let (room, shown) = watch_target(&link).unwrap();
        assert_eq!(room.as_str(), "w.604d502a3981065f");
        assert_eq!(room, q.spectate_of());
        assert_eq!(shown, "Alice vs Bob");
        // 打ち直したら古い選択ではなく打った名になる。
        link.send(Cmd::Spectate(typed));
        let (room, _) = watch_target(&link).unwrap();
        assert_eq!(room, typed.parse().unwrap().spectate_of());
    }

    #[test]
    fn a_lan_line_reaches_the_simple_log_and_the_detail_list() {
        let line = "LAN: 検査の行（/8）を足した範囲で開きます。".to_string();
        lan_note(line.clone());
        assert!(crate::main_log::peek().contains(&line), "本ログに無い");
        assert!(
            GAME_NET_NOTES.lock().unwrap().contains(&line),
            "詳細の一覧に無い"
        );
    }

    #[test]
    fn an_open_line_reaches_the_simple_log_only_when_the_spectate_setup_failed() {
        let failed = [
            " / 観戦は使いません: 検査の理由 A",
            " / 観戦の配信を開始できませんでした（送り手の登録が重複）",
            " / 検査 C。ただし、コードを書けませんでした: 検査の理由",
        ];
        for (i, tail) in failed.iter().enumerate() {
            let line = format!("ネットワーク: 検査の開いた行 {i}（失敗）{tail}");
            game_net_open_note(line.clone());
            assert!(
                crate::main_log::peek_brief().contains(&line),
                "本ログに無い: {line}"
            );
            assert!(
                GAME_NET_NOTES.lock().unwrap().contains(&line),
                "詳細の一覧に無い: {line}"
            );
        }
        let fine = "ネットワーク: 検査の開いた行（成功） / 観戦の配信側を用意しました（観戦用の session 0x00000001）".to_string();
        game_net_open_note(fine.clone());
        assert!(
            !crate::main_log::peek_brief().contains(&fine),
            "成功の文が簡潔にも出た"
        );
        assert!(
            GAME_NET_NOTES.lock().unwrap().contains(&fine),
            "詳細の一覧に無い"
        );
    }
}
