//! ゲーム内のネット対戦メニュー（iniの`code_side = game`）と画面の端の行をゲームのスレッドで1 tickに1回進める。
//! 判断と文はcoreにある: `ui_entry`（入口の判定）、`net_menu`（メニューの状態と文）、`ui_layout`（配置）。
//!
//! 受け渡し（どれも確保もロック待ちもしない）:
//! - 監視スレッドへの指示: `UiLink::send`
//! - 監視スレッドの状態: `UiLink::note`
//! - 描画の入口へ渡す行: `Board`。`draw_board_in`が描く
//!
//! ゲームの入力をどう扱うか:
//! - Matchの画面（6）: いつもこのUIが読んでゲームへfeedする。メニューが開いている間と「妖怪 対 妖怪」の決定がゲームに読まれるtick（`ui_entry::leaks`）は0を渡し、ほかは読んだワードをそのまま渡す
//! - 難易度の画面（7）: 接続した後のキャンセルを見て確認の枠を出す
//! - ほかの画面と試合: 触らない。対戦の後に「妖怪 対 妖怪」へ戻している間（`returning.rs`）だけは入力を占有する
//!
//! 遅延の増分: 画面6で入力を読む回数はゲームの`poll_all`と同じ3回なので増えない。入力から画面の差し替えまでに増えるのは盤の読みと、メニューが開いている間の頂点（100行ほど）だけ。
#![forbid(unsafe_code)]

use std::sync::Arc;

use higanr_core::delay_pick::DelayChoice;
use higanr_core::handshake::Name;
use higanr_core::input_model::{InputState, keys};
use higanr_core::lan_addr::{AddrBuf, LanAddr};
use higanr_core::lang::{Lang, Tx};
use higanr_core::lobby::LobbySnapshot;
use higanr_core::menu_model::{CANCEL_BITS, SCREEN_DIFFICULTY};
use higanr_core::mode_pick::{Pick, Shape};
use higanr_core::net_menu::return_lines;
use higanr_core::net_menu::{
    Answer, ClipAsk, ClipDone, Cmd, Conn, Event, HudView, LineBuf, Menu, MenuRows, Note, PeerStats,
    RewindWindow, RoomItem, STALL_ROWS, Stall, T_PEER_WAIT, T_SPECTATE_ESC_HOLD,
    T_SPECTATE_NEXT_SELECT, T_SPECTATE_PAUSED, TextIn, TickIn, UPDATE_NOTICE_LINES, WatchHudView,
    copy_hint, copy_notice, corner_is_band, corner_lines, hud_line, name_band_line, stall_block,
    update_notice_lines, watch_hud_line, watch_off_hint,
};
use higanr_core::player_name::NameBuf;
use higanr_core::return_flow::{Flow, Why};
use higanr_core::room_input::RoomBuf;
use higanr_core::split_kb::{self, DeviceTable};
use higanr_core::status_side::StatusSide;
use higanr_core::ui_entry::{
    self, Advance, EntryView, SCREEN_EXTRA, SCREEN_MATCH_MODE, SCREEN_STORY, YOKAI_CURSOR,
};
use higanr_core::ui_layout::RowStyle;
use higanr_core::update_notice::{Found, Poll, Trigger};
use higanr_core::vpn_net::VpnSet;
use higanr_core::watch_list::{ListStatus, WatchSnapshot};
use higanr_core::wire::{ByeReason, Mode, Seat, SeatWish};

use crate::digit_keys::{self, DigitEdge};
use crate::netplay::{Action, Game, Net, NetPlay, Phase, SCENE_MATCH};
use crate::overlay::{hide_title_mark, publish_title_mark};
use crate::scripted::SCENE_MENU;
use crate::spectate_watch::{WatchNotice, WatchPlay};

mod board;
mod link;
mod returning;

pub use board::{
    BOARD, BOARD_ROWS, Board, ROW_COPY, ROW_HUD, ROW_NAME_L, ROW_NAME_R, ROW_PEER_WAIT, ROW_TL0,
    ROW_TL1, ROW_UPD0, ROW_UPD1, ROW_WAIT, SHOW_COPY, SHOW_HUD, SHOW_MENU, SHOW_NAMES,
    SHOW_PEER_WAIT, SHOW_TL0, SHOW_TL1, SHOW_UPD0, SHOW_UPD1, SHOW_WAIT, draw_board_in,
};
#[cfg(test)]
pub use board::{ROW_TL2, ROW_TL3, ROW_TL4, SHOW_TL2, SHOW_TL3, SHOW_TL4, draw_board};
use board::{SHOW_KEPT, SHOW_MATCH, SHOW_UPDATE, TL_ROWS};
pub use link::{LobbyFeedFn, Order, UiLink};

/// 試合中に左上の警告を出しておく秒数。ネット対戦でない試合も含む。過ぎたら消し、試合を出たらまた出す。
const MATCH_WARN_SECS: u64 = 30;

/// 試合中に出している警告の種類。種類が変わったら秒数を数え直す。同じ種類なら文が変わっても数え続ける。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WarnKey {
    /// 接続できないときの最大5行（`stall_block`）。
    Stall,
    /// 左上の2行（`corner_lines`・`return_lines`）。
    Corner(Conn),
}

// ---- ゲームのスレッドの側 ----

/// ネットワーク（受信ソケット・STUN・監視スレッド）の状態。`code_side = game`ではメニューで対戦の項目を初めて決定したときに開く。
/// 決定しなければ何も開かないのでゲームの動作は変わらない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetPhase {
    /// まだ開いていない。
    Closed,
    /// 開いている途中。別のスレッドが受信ソケットを開き、STUNを問い合わせ、監視スレッドを開始する。
    Opening,
    /// 開いた（ネットワークのセッションを登録した）。
    Open,
}

#[derive(Debug, Clone, Copy)]
pub struct UiFacts {
    pub conn: Conn,
    /// 自分の入力ワードを読むサイド。接続していれば自分のサイド、まだなら1P。台本の入力ワードはサイドで変わる。
    pub seat: Seat,
    /// 今のUNIX秒。待った時間と有効期限の残りを計算するのに使う。
    pub now: u64,
    pub net: NetPhase,
    /// 接続に手間取っているときの警告の材料。`net_input`が作る。ネットワークを開いていなければ`None`。
    /// `Some`なら左上の小さい1行の代わりにゲームの文字の警告（`net_menu::stall_block`。最大5行）を出す。
    pub stall: Option<Stall>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HudFacts {
    /// 入力のディレイ（フレーム）。Ctrl+数字で変えている途中なら今の値ではなく変えた後の値（要求中の値も含む。`NetPlay::shown_delay`）。
    pub latency: Option<u8>,
    pub rtt_ms: Option<u32>,
    /// 前のtickから今までに進め直した更新の数（`Rollback::stats`の差）。delay方式とマッチの外では`None`。
    pub rewound: Option<u32>,
    /// ディレイの推奨値（`Connected::recommend_now`）。RTTが測れていなければ`None`。
    pub recommend: Option<u8>,
    /// ディレイがautoかどうか。trueなら行の括弧の中が`A`になる。ゲストは自分の要求中の値があればその値、なければホストの設定で決まる（`Connected::shown_auto`）。
    pub auto: bool,
    /// 行の先頭に出す同期方式。キャラセレクト（画面8）とマップ選択（画面16）の間だけ`Some`。
    pub format: Option<Mode>,
    /// rollbackへ切り替えられないかどうか（2人のどちらかがrollbackを使えない）。
    /// trueで`format`がdelay方式なら行に「delay only」と出る。
    pub delay_only: bool,
    /// 両者の名前（HELLOで交換した名前をサイドに合わせて並べる）。接続していなければ`None`。
    pub names: Option<HudNames>,
    /// 自分のサイド。通信の状態の行を左右どちらに置くか（`status_side`）を決めるのに使う。接続していれば`Some`。
    pub seat: Option<Seat>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct WatchHudFacts {
    /// 観戦しているマッチの1P・2Pの名前。ホストから両サイドの`Name`の記録を受け取るまで`None`。その間は名前の帯を出さない。
    pub names: Option<HudNames>,
    /// 対戦する2人の間の通信の状態。ホストが配信した最新の値（`Stats`の記録）。まだ受け取っていなければ`None`。
    pub stats: Option<PeerStats>,
    /// 受け取ってまだ使っていないマッチのフレームの数（直近の期間の最大）。
    pub delay_frames: u32,
    /// 早送りの最中かどうか。
    pub fast_forward: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudNames {
    pub p1: Name,
    pub p2: Name,
}

impl HudNames {
    pub fn of(seat: Seat, own: Name, peer: Name) -> HudNames {
        match seat {
            Seat::P1 => HudNames { p1: own, p2: peer },
            Seat::P2 => HudNames { p1: peer, p2: own },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UiOut {
    /// `Some`なら入力を占有した。feedも済んでいるので呼び手はこの値を返すだけ（`Action::RenderOnly`は描画だけのフレームなのでfeedしない）。
    /// `None`ならゲームの入力に触っていない。
    pub action: Option<Action>,
    /// ネットワークを開いてほしいかどうか。呼び手が別のスレッドで開く。trueになるのはまだ開いていないとき（`NetPhase::Closed`）に対戦の項目を決定したtickだけ。
    pub open_net: bool,
    /// 確認の枠で「はい」と答えたかどうか。trueなら呼び手がBYE(取消)を送って対戦を終える。
    pub leave: bool,
    /// このtickに自分が「妖怪 対 妖怪」を選んだかどうか。接続した瞬間に入口のメニューを開いていたときも選んだことにする。
    /// trueなら呼び手がREADYを送る（`NetPlay::set_ready`。`higanr_core::match_gate`）。
    pub ready: bool,
    /// このtickに観戦の項目（ルーム名・一覧の行・観戦コード）を決定したかどうか。
    /// trueなら呼び手が観戦者のネットワークを開く（`script_win::request_spectate`）。対戦のネットワークは開かない（`open_net`はfalseのまま）。
    pub spectate_open: bool,
    /// 対戦の後に「妖怪 対 妖怪」へ戻す途中（`return_flow`）で、終わりのメニューの「リプレイを保存して終了」から試合の場面を出たかどうか。
    /// trueなら呼び手がゲームの保存の画面を飛ばす（`save_skip`）。
    pub save_quit: bool,
    /// このtickに決定したLANの項目。呼び手がLANの申し込みを扱うスレッドを作る（`script_win::request_lan`）。
    /// 対戦のネットワークはここでは開かない（`open_net`はfalseのまま）。
    pub lan: Option<LanAsk>,
}

/// LANの項目で頼まれたこと。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanAsk {
    /// ホストとして待つ。
    Host,
    /// 打ったアドレスのホストへ対戦する側として参加を申し込む。
    Client(LanAddr),
    /// 打ったアドレスのホストへ観戦を申し込む。
    Watch(LanAddr),
}

/// 盤に書いた行のコピー。同じ内容を書き直さないために比べる。
#[derive(Clone, Copy, Default)]
struct Shown {
    line: LineBuf,
    style: RowStyle,
}

/// 自動の前進を続けるtick数の上限（60 fpsで10秒）。
/// 自動の前進は、対戦が成立した後（観戦者はホストの流れを受け取り始めた後）にMatchの画面を「人間 対 人間」まで進めて決定する処理（`ui_entry::advance`）。
/// 上へ最大4回と決定1回なので10 tickほどで足りる。カーソルが動かないまま押し続けないように上限を超えたらやめて人の入力に戻す。
///
/// 前進するのは成立した瞬間にMatchの画面にいた側だけ。後からMatchの画面へ来ても動かさない。
/// `code_side = game`では「妖怪 対 妖怪」を選んだ側が成立までMatchの画面で待つので両者とも前進する。
const AUTO_MAX_TICKS: u32 = 600;

/// キャンセルの入力ワード（X）。確認の枠で「はい」と答えた後にゲームへ1 tickだけ渡す。
const KEY_CANCEL: u16 = keys::X;

/// 観戦コードのコピーの結果を左上に出す秒数（UNIX秒の単位なので4〜5秒）。
const COPY_NOTICE_SECS: u64 = 5;

/// Ctrl+Cを押してから結果のイベントを待つ上限（秒）。監視スレッドは50 msごとに指示を取るので普段は1秒もかからない。
/// 監視スレッドがまだ接続を見ていないときなどは結果が来ないので超えたら待つのをやめる。
const COPY_WAIT_SECS: u64 = 10;

/// 自分のPCのVPNのネットワークを調べる処理（本物は`vpn_snap`）。LANのアドレスの入力で使う。
#[derive(Clone, Copy)]
pub struct VpnHooks {
    /// 調べ直しを頼む。別のスレッドを作ってすぐ返る。
    pub scan: fn(),
    /// 最後に調べた結果を読む。確保しない。
    pub read: fn() -> VpnSet,
}

/// 入力欄のコピー・貼り付けの処理（本物は`field_clip`）。
#[derive(Clone, Copy)]
pub struct ClipHooks {
    /// 別のスレッドを作って頼む。戻り値: 頼めたかどうか。
    pub ask: fn(ClipAsk) -> bool,
    /// 頼みの番号（`ClipAsk::id`）の結果を受け取る。まだなら`None`。確保しない。
    pub take: fn(u32) -> Option<ClipDone>,
}

/// 新しいバージョンの確認の処理（本物は`update_check`）。どちらも確保も待ちもしない。
#[derive(Clone, Copy)]
pub struct UpdateHooks {
    /// 確認を頼む。通信は別のスレッドがする。
    pub ask: fn(),
    /// 見つかった新しいバージョン（`Found::to_raw`）。0 = 見つかっていない。
    pub found: fn() -> u32,
}

/// `update_tick`が前のtickに見た状態。falseからtrueに変わったtickだけを確認のきっかけにする。
#[derive(Debug, Clone, Copy, Default)]
struct UpdateSeen {
    menu_open: bool,
    linked: bool,
    end_menu: bool,
}

/// 決定した値をiniへ書く処理を呼ぶ。設定していなければ何もしない。
fn save<T>(saver: Option<fn(T)>, value: T) {
    if let Some(save) = saver {
        save(value);
    }
}

pub struct NetUi {
    menu: Menu,
    link: Arc<UiLink>,
    board: &'static Board,
    note: Note,
    shown: [Shown; BOARD_ROWS],
    shown_mask: u32,
    shown_menu_len: usize,
    rewind: RewindWindow,
    /// 自動の前進をしている間だけ`Some`。値は始めてからのtick数。
    auto: Option<u32>,
    /// 前のtickに対戦が成立していたか、観戦者の自動の前進（`watch_advance`）が必要だったかどうか。falseからtrueに変わったtickに自動の前進を始める。
    was_connected: bool,
    /// 前のtickに接続していて成立の前（`Conn::Found`）だったかどうか。接続した瞬間を見分けるのに使う。
    was_found: bool,
    prev_word: u16,
    /// ネットワークを後始末したとき（`after_teardown`）の終わりの状態。左上の行に出し続ける。
    /// 入口のメニューを開くか次のネットワークを開き始めたら`None`に戻す。
    ended: Option<Conn>,
    /// 試合中に出している警告の種類と出し始めたUNIX秒。試合の外と警告のない間は`None`。
    match_warn: Option<(WarnKey, u64)>,
    /// `Some`の間は`Note::seq`がこの値と同じ状態を読まない。
    /// 後始末した監視スレッドの状態はワーカースレッドが消すまで数ms残る。それを読み戻さないため。
    note_hold: Option<u32>,
    /// 観戦者がホストの流れを受け取り始めたかどうか（`WatchPlay`が`Selecting`）。trueの間は画面6を自動で画面7まで進める。
    /// 観戦者の接続の状態は`Conn::Waiting`のままにする。`Conn::Connected`にすると左上に「つながりました。あなたは 1P です」と出て、キャンセルで対戦の確認の枠が開く。
    watch_advance: bool,
    /// メニューの場面で最後に読んだ画面の番号。「つながりました」の行を画面7（難易度）までだけ出すのに使う。
    menu_screen: Option<u32>,
    /// ウィンドウに打たれた文字をためているかどうか。文字の入力の画面の間だけtrue。
    text_gate: bool,
    /// 今の入力の画面で文字をため始めようとしたかどうか。入力の画面を出るとfalseに戻る。始められたかどうかは`text_gate`。
    text_gate_tried: bool,
    hud_names: Option<HudNames>,
    /// マッチ中の通信の状態の行の置き場所（iniの`[ui] status_side`）。
    status_side: StatusSide,
    /// 盤に書いた置き場所が右下かどうか。変わったときだけ書くために持つ。
    hud_right: bool,
    /// 左上に今出している観戦者の知らせ。
    watch_notice_shown: Option<WatchNotice>,
    // `*_saver`はメニューで決定した値をiniへ書く処理。ゲームのスレッドでファイルを書かないよう別のスレッドを作って書く。検査では設定せず何も書かない。
    /// プレイヤー名（`Cmd::Name`）をiniの`name`へ書く（`ini_save::save_name`）。
    name_saver: Option<fn(NameBuf)>,
    /// 設定のルーム名（`Cmd::RoomSet`）をiniの`room`へ書く（`ini_save::save_room`）。
    room_saver: Option<fn(RoomBuf)>,
    /// 言語（`Cmd::Lang`）をiniへ書き、今の言語も切り替える（`script_win::save_ui_lang`）。
    lang_saver: Option<fn(Lang)>,
    /// LANのホストのアドレス（`Cmd::LanClient`・`Cmd::LanWatch`）をiniの`lan_host`へ書く（`ini_save::save_lan_host`）。
    lan_saver: Option<fn(LanAddr)>,
    /// 設定しなければ（検査）VPNのアドレスは受け付けない。
    vpn_hooks: Option<VpnHooks>,
    /// 前のtickにLANのアドレスの入力の画面だったかどうか。画面に入った瞬間に`VpnHooks::scan`を呼ぶのに使う。
    vpn_editing: bool,
    /// 設定しなければ（検査）コピーも貼り付けも失敗にする。
    clip_hooks: Option<ClipHooks>,
    /// Ctrl+Cの押した瞬間を見分ける。数字とTabを見分ける`DigitEdge`（`NetPlay`が持つ）とは別にする。1つを両方で`feed`すると押した瞬間を取り合うため。
    copy_edge: DigitEdge,
    /// 観戦コードの案内（「Ctrl+C で観戦コードをコピーできます。」など）を出すかどうか（iniの`[spectate] enable = 1`）。
    copy_hint_on: bool,
    /// コピーの結果を待っている間だけ`Some`。値は頼んだときの`Note::seq`と待つのをやめるUNIX秒。
    copy_wait: Option<(u32, u64)>,
    /// 左上に出しているコピーの結果と消すUNIX秒。
    copy_shown: Option<(Event, u64)>,
    /// 同期方式とディレイ（`Cmd::Shape`）をiniの`mode`と`delay`へ書く（`ini_save::save_shape`）。
    shape_saver: Option<fn(Pick, DelayChoice)>,
    /// サイド（`Cmd::Seat`）をiniの`host_seat`へ書く（`ini_save::save_seat`）。
    seat_saver: Option<fn(SeatWish)>,
    /// 観戦の「ランダムマッチ」の一覧の接続を開く（true）・閉じる（false）処理（`script_win`）。戻り値: 開けたかどうか。
    /// 開くときにスレッドを作る。設定しなければ（検査）一覧は届かない。
    watch_feed: Option<fn(bool) -> bool>,
    /// 前のtickに観戦の一覧の画面だったかどうか。変わったtickに接続を開け閉めする。
    watch_on: bool,
    /// メニューが読む観戦の一覧。新しい一覧は`watch_scratch`へ読み、書きかけでなければ2つを入れ替える。
    /// ゲームのスレッドで確保しないようにどちらも作るときに1回だけ確保する。
    watch: Box<WatchSnapshot>,
    watch_scratch: Box<WatchSnapshot>,
    /// 最後に読んだ一覧のバージョン（`UiLink::read_watch_list`）。
    watch_seen: u32,
    /// ルーム名ごとの一覧の接続を開け閉めする処理（`script_win`）。設定しなければ（検査）一覧は届かない。
    lobby_feed: Option<LobbyFeedFn>,
    /// 一覧の接続を開いているルーム名。
    lobby_on: Option<RoomBuf>,
    /// メニューが読むルーム名ごとの一覧（持ち方は`watch`と同じ）。
    lobby: Box<LobbySnapshot>,
    lobby_scratch: Box<LobbySnapshot>,
    lobby_seen: u32,
    /// 最後に接続を開け閉めしたときの一覧の世代。この世代で書かれた一覧だけを受け取る。
    lobby_gen: u32,
    /// 最後に一覧へ戻したときの`Note::seq`。同じ`Event::LobbyGone`で2回戻さないために見る。
    lobby_gone_seq: u32,
    /// 対戦の後に接続が終わったら「妖怪 対 妖怪」へ戻すかどうか（`with_return_flow`）。
    ret_on: bool,
    /// 戻している間だけ`Some`。
    ret: Option<Flow>,
    /// 戻した理由（左上の1行目）。入口のメニューを開くか次の相手と接続するまで出す。
    lost: Option<Why>,
    /// 戻り始めに音を鳴らす処理。別のスレッドを作って鳴らす（`script_win`）。
    lost_chime: Option<fn()>,
    /// 確認の枠で「はい」と答えて抜けたかどうか。trueならその終わりでは戻さない（`on_lost`）。キャンセルを受けたゲームが自分で画面6へ戻るため。
    left_by_menu: bool,
    /// 戻り始めた・着いた・やめたの回数が変わるたびに呼ぶ処理。本ログへ出すためのアトミック変数へコピーする（`script_win`）。
    ret_log: Option<fn(&UiStats)>,
    stats: UiStats,
    /// 設定しなければ新しいバージョンを確認しない。
    update_hooks: Option<UpdateHooks>,
    update_poll: Poll,
    update_found: Found,
    update_seen: UpdateSeen,
    /// ローカルの人間 対 人間でキーボード2台を分けるステートマシン・iniで有効にしたかどうか・最後に見た場面。
    split: split_kb::Machine,
    split_on: bool,
    scene: split_kb::Scene,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UiStats {
    pub opened: u32,
    pub intercepts: u32,
    pub held_ticks: u32,
    pub orders_sent: u32,
    pub auto_presses: u32,
    /// 自動の前進を始めた回数。1回の成立で1回だけ増える。
    pub auto_starts: u32,
    /// 確認の枠を開いた回数と「はい」と答えた回数。
    pub confirms: u32,
    pub leaves: u32,
    /// READYを頼んだ回数。
    pub readies: u32,
    /// ネットワークを後始末してメニューを接続の前へ戻した回数。観戦も数える。
    pub teardowns: u32,
    /// Ctrl+Cで観戦コードのコピーを頼んだ回数。
    pub copy_asks: u32,
    /// 「妖怪 対 妖怪」へ戻し始めた回数・着いた回数・途中でやめた回数（`return_flow::Finish`）。
    pub returns: u32,
    pub return_arrived: u32,
    pub return_gave_up: u32,
    /// 最後に途中でやめた理由（`GiveUp::encode`）。0 = まだない。
    pub return_why: u32,
}

impl NetUi {
    pub fn new(ini: Shape, link: Arc<UiLink>, board: &'static Board) -> NetUi {
        NetUi {
            menu: Menu::new(ini),
            link,
            board,
            note: Note::default(),
            shown: [Shown::default(); BOARD_ROWS],
            shown_mask: 0,
            shown_menu_len: 0,
            rewind: RewindWindow::new(),
            auto: None,
            was_connected: false,
            was_found: false,
            prev_word: 0,
            ended: None,
            match_warn: None,
            note_hold: None,
            watch_advance: false,
            menu_screen: None,
            text_gate: false,
            text_gate_tried: false,
            hud_names: None,
            status_side: StatusSide::default(),
            hud_right: false,
            watch_notice_shown: None,
            name_saver: None,
            room_saver: None,
            lang_saver: None,
            lan_saver: None,
            vpn_hooks: None,
            vpn_editing: false,
            clip_hooks: None,
            copy_edge: DigitEdge::new(),
            copy_hint_on: false,
            copy_wait: None,
            copy_shown: None,
            shape_saver: None,
            seat_saver: None,
            watch_feed: None,
            watch_on: false,
            watch: Box::new(WatchSnapshot::EMPTY),
            watch_scratch: Box::new(WatchSnapshot::EMPTY),
            watch_seen: 0,
            lobby_feed: None,
            lobby_on: None,
            lobby: Box::new(LobbySnapshot::EMPTY),
            lobby_scratch: Box::new(LobbySnapshot::EMPTY),
            lobby_seen: 0,
            lobby_gen: 0,
            lobby_gone_seq: 0,
            ret_on: false,
            ret: None,
            lost: None,
            lost_chime: None,
            left_by_menu: false,
            ret_log: None,
            stats: UiStats::default(),
            update_hooks: None,
            update_poll: Poll::new(0),
            update_found: Found::None,
            update_seen: UpdateSeen::default(),
            split: split_kb::Machine::new(),
            split_on: false,
            scene: split_kb::Scene::Other,
        }
    }

    /// 新しいバージョンの確認の処理を設定する。`build_number`が0（開発用のビルド）なら確認を頼まない。
    pub fn with_update_check(mut self, hooks: Option<UpdateHooks>, build_number: u32) -> NetUi {
        self.update_hooks = hooks;
        self.update_poll = Poll::new(build_number);
        self
    }

    /// LANのアドレスの入力の画面の間だけVPNのネットワークをメニューへ渡す。
    /// 画面に入ったtickに調べ直しを頼む。アドレスを打つのに何秒もかかるので打ち終わるまでに済む。
    fn feed_vpn_nets(&mut self) {
        let editing = self.menu.wants_lan_addr();
        if let (true, Some(h)) = (editing, self.vpn_hooks) {
            if !self.vpn_editing {
                (h.scan)();
            }
            self.menu.set_vpn((h.read)());
        }
        self.vpn_editing = editing;
    }

    pub fn with_watch_feed(mut self, feed: Option<fn(bool) -> bool>) -> NetUi {
        self.watch_feed = feed;
        self
    }

    /// ルーム名を決定したらルーム名ごとの一覧を出すようにする。`feed`は一覧の接続を開け閉めする処理。
    pub fn with_lobby(mut self, feed: Option<LobbyFeedFn>) -> NetUi {
        self.menu = self.menu.with_lobby(true);
        self.lobby_feed = feed;
        self
    }

    /// 観戦コードの案内を出すかどうかを設定する。
    pub fn with_spectate_hint(mut self, on: bool) -> NetUi {
        self.copy_hint_on = on;
        self
    }

    pub fn with_start_auto(mut self, auto: bool) -> NetUi {
        self.menu = self.menu.with_start_auto(auto);
        self
    }

    pub fn with_seat(mut self, wish: SeatWish) -> NetUi {
        self.menu = self.menu.with_seat(wish);
        self
    }

    /// メニューに「名前」の項目を追加する。`name`は今のプレイヤー名。
    pub fn with_player_name(mut self, name: NameBuf, saver: Option<fn(NameBuf)>) -> NetUi {
        self.menu = self.menu.with_player_name(name);
        self.name_saver = saver;
        self
    }

    pub fn with_room_saver(mut self, saver: Option<fn(RoomBuf)>) -> NetUi {
        self.room_saver = saver;
        self
    }

    /// LANのアドレスの入力の初めの値（前回打ったアドレス）と、決定したアドレスをiniへ書く処理を設定する。
    pub fn with_lan_addr(mut self, addr: AddrBuf, saver: Option<fn(LanAddr)>) -> NetUi {
        self.menu = self.menu.with_lan_addr(addr);
        self.lan_saver = saver;
        self
    }

    pub fn with_vpn_hooks(mut self, hooks: Option<VpnHooks>) -> NetUi {
        self.vpn_hooks = hooks;
        self
    }

    pub fn with_clip_hooks(mut self, hooks: Option<ClipHooks>) -> NetUi {
        self.clip_hooks = hooks;
        self
    }

    #[cfg(test)]
    pub(crate) fn clip_hooks(&self) -> Option<ClipHooks> {
        self.clip_hooks
    }

    /// 頼んだコピー・貼り付けの結果が届いていればメニューへ渡す。
    fn take_clip(&mut self) {
        if let Some(id) = self.menu.clip_waiting()
            && let Some(done) = self.clip_hooks.and_then(|h| (h.take)(id))
        {
            self.menu.clip_done(id, done);
        }
    }

    /// メニューが出したコピー・貼り付けの頼みを渡す。頼めなければすぐに失敗の結果を返す。
    fn ask_clip(&mut self, ask: ClipAsk) {
        if !self.clip_hooks.is_some_and(|h| (h.ask)(ask)) {
            self.menu.clip_done(ask.id, ask.job.failed());
        }
    }

    pub fn with_shape_saver(mut self, saver: Option<fn(Pick, DelayChoice)>) -> NetUi {
        self.shape_saver = saver;
        self
    }

    pub fn with_status_side(mut self, side: StatusSide) -> NetUi {
        self.status_side = side;
        self
    }

    /// ローカルの人間 対 人間でキーボード2台を1P・2Pに分けるかどうかを設定する（iniの`[input] split_keyboards`）。
    pub fn with_split_keyboards(mut self, on: bool) -> NetUi {
        self.split_on = on;
        self
    }

    pub fn split_on(&self) -> bool {
        self.split_on
    }

    /// キーボード2台の分け方を1 tick進め、左上の案内の行を出す。`script_win::ui_only_tick`がメニューが入力を占有しないtickに呼ぶ。
    /// 呼び手は戻り値に応じてfeedする。`Pass` = 何もしない、`Hold` = 0、`Feed` = 台ごとの入力ワード。
    ///
    /// 遅延の増分:
    /// - 分けていない間: 押された台の集合を読むのと記録の後始末だけ
    /// - 聞いている間と、使わないと決めて離すのを待つ間: 素のpollを3回読む
    /// - 分けている間: 割り当てた2台の入力ワードを`poll_all`の代わりに渡すので読む回数は増えない。前面かどうかの問い合わせが加わる
    pub fn split_step<G: Game>(
        &mut self,
        game: &mut G,
        table: &DeviceTable,
        net: bool,
    ) -> split_kb::Act {
        let scene = self.scene;
        if self.split_on && self.split.arming(scene) && !game.scripted_run() {
            // 聞き始める前に1回、Raw Inputの登録のウィンドウが変わっていないかをポーリングの処理に調べさせる。
            // DirectInputがAcquireをやり直すと変わることがあるため。
            crate::split_kb_win::refresh();
        }
        let mut f = split_kb::Facts {
            enabled: self.split_on,
            net,
            scene,
            snap: table.snap(self.split.wants_full(scene)),
            ..split_kb::Facts::default()
        };
        if self.split.polls() && !game.scripted_run() {
            let [a, b, c] = game.menu_words(Seat::P1);
            f.game_word = a | b | c;
        }
        if self.split.is_active() {
            f.gate = game.keys_gate();
        }
        if scene == split_kb::Scene::Match && self.split.is_engaged() {
            f.replay = game.replaying();
        }
        let act = self.split.step(&f);
        // 詳細のログにだけ書く。毎tickは出ない。
        if let Some(ev) = self.split.take_event() {
            crate::split_kb_win::log_event(ev);
        }
        if let split_kb::Act::Hold(Some(prompt)) = act {
            let (n, lines) = higanr_core::net_menu::split_ask_lines(prompt, self.menu.lang());
            let mut mask = self.shown_mask & !(SHOW_TL0 | SHOW_TL1);
            for ((row, bit), (text, style)) in [(ROW_TL0, SHOW_TL0), (ROW_TL1, SHOW_TL1)]
                .into_iter()
                .zip(lines)
                .take(n)
            {
                self.put(row, text, style);
                mask |= bit;
            }
            self.set_mask(mask);
        }
        act
    }

    #[cfg(test)]
    pub fn split_phase(&self) -> split_kb::Phase {
        self.split.phase()
    }

    pub fn with_seat_saver(mut self, saver: Option<fn(SeatWish)>) -> NetUi {
        self.seat_saver = saver;
        self
    }

    /// 画面の言語の初めの値と「言語」の行で変えたときに呼ぶ処理を設定する。
    pub fn with_lang(mut self, lang: Lang, saver: Option<fn(Lang)>) -> NetUi {
        self.menu = self.menu.with_lang(lang);
        self.lang_saver = saver;
        self
    }

    /// iniの読み取れない行を捨てたことをメニューの下に出す。
    pub fn with_ini_notice(mut self, notice: Option<higanr_core::net_menu::IniNotice>) -> NetUi {
        self.menu = self.menu.with_ini_notice(notice);
        self
    }

    #[cfg(test)]
    pub(crate) fn lang(&self) -> Lang {
        self.menu.lang()
    }

    /// 観戦者がホストの流れを受け取っているかどうかを設定する。`watch_input`が毎tick呼ぶ。
    /// trueの間は成立した対戦と同じ自動の前進が動く。
    pub fn set_watch_advance(&mut self, on: bool) {
        self.watch_advance = on;
    }

    /// 観戦者のセッションを手放したときに呼ぶ（ゲームのスレッド。確保しない）。自動の前進と観戦の行を消す。
    /// 監視スレッド（`spectate_join`）が最後に書いた状態は残す。観戦が終わった理由を左上に出し続けるため。
    pub fn after_watch_teardown(&mut self) {
        self.watch_advance = false;
        self.auto = None;
        self.was_connected = false;
        self.was_found = false;
        self.ended = None;
        // セッションを手放した後は`watch_hud`が呼ばれないのでマッチ中の行をここで消す。
        self.hud(false, HudFacts::default());
        self.watch_select_wait(false);
        self.copy_clear();
        self.stats.teardowns = self.stats.teardowns.saturating_add(1);
    }

    pub fn link(&self) -> &Arc<UiLink> {
        &self.link
    }

    /// 対戦のネットワークを後始末したときに1回呼ぶ（ゲームのスレッド。確保しない）。メニューを接続の前の状態へ戻す。
    /// `last`: 後始末する直前の接続の状態（`NetPlay::ui_conn`）。終わりの状態なら左上に出し続ける
    ///
    /// - 開いているメニューは閉じない。カーソルと選んだ同期方式も変えない。閉じると押したままのキーをゲームが押した瞬間と読むことがある
    /// - 前の監視スレッドの状態は捨てる。ワーカースレッドが既定の状態を書くまで読み戻さない（`note_hold`）
    /// - 成立と自動の前進のフラグは次の接続へ持ち越さない
    pub fn after_teardown(&mut self, last: Conn) {
        self.ended = last.is_end().then_some(last);
        self.note_hold = Some(self.note.seq);
        self.note = Note::default();
        self.auto = None;
        self.was_connected = false;
        self.was_found = false;
        self.peer_wait(false);
        self.copy_clear();
        // `ret`と`lost`は消さない。後始末は接続が終わってから2秒後に場面を問わず来るのでまだ戻している途中のことがある。
        self.left_by_menu = false;
        self.stats.teardowns = self.stats.teardowns.saturating_add(1);
    }

    /// 観戦コードの案内と結果を消し、結果を待つのをやめる。
    fn copy_clear(&mut self) {
        self.copy_wait = None;
        self.copy_shown = None;
        if self.shown_mask & SHOW_COPY != 0 {
            self.set_mask(self.shown_mask & !SHOW_COPY);
        }
    }

    /// 左上の行に使う接続の状態。ネットワークを後始末した後は後始末する前の終わりの状態を使う。
    fn corner_conn(&self, f: &UiFacts) -> Conn {
        match (f.conn, self.ended) {
            (Conn::Waiting, Some(e)) => e,
            (c, _) => c,
        }
    }

    pub fn with_room(mut self, room: RoomItem) -> NetUi {
        self.menu = self.menu.with_room(room);
        self
    }

    pub fn stats(&self) -> UiStats {
        self.stats
    }

    #[cfg(test)]
    pub fn menu_active(&self) -> bool {
        self.menu.is_active()
    }

    fn feed3<G: Game>(game: &mut G, p1: u16, p2: u16) {
        game.feed(0, p1);
        game.feed(1, p2);
        game.feed(2, p1 | p2);
    }

    fn refresh_note(&mut self) {
        if let Some(n) = self.link.note() {
            if self.note_hold == Some(n.seq) {
                // 後始末した監視スレッドの状態をワーカースレッドがまだ消していない。
                return;
            }
            self.note_hold = None;
            self.note = n;
        }
    }

    /// 行を盤へ書く。前に書いた内容と同じなら何もしない。
    fn put(&mut self, row: usize, text: &str, style: RowStyle) {
        let same = self
            .shown
            .get(row)
            .is_some_and(|s| s.line.as_str() == text && s.style == style);
        if same {
            return;
        }
        self.board.set_row(row, text, style);
        if let Some(s) = self.shown.get_mut(row) {
            s.line.clear().push_str(text);
            s.style = style;
        }
    }

    fn set_mask(&mut self, mask: u32) {
        if mask != self.shown_mask {
            self.board.set_show(mask);
            self.shown_mask = mask;
        }
    }

    fn publish_menu(&mut self, f: &UiFacts) {
        let mut rows = MenuRows::new();
        self.menu.render_with(
            f.conn,
            &self.note,
            f.now,
            &mut rows,
            &self.watch,
            &self.lobby,
        );
        for i in 0..rows.len {
            let (text, style) = (rows.lines[i], rows.styles[i]);
            self.put(i, text.as_str(), style);
        }
        if rows.len != self.shown_menu_len {
            self.board.set_menu_len(rows.len);
            self.shown_menu_len = rows.len;
        }
        let hud = self.shown_mask & SHOW_KEPT;
        self.set_mask(SHOW_MENU | hud);
    }

    /// 「つながりました」の行を出してよいかどうか。出すのはメニューの場面の画面7（難易度）まで。
    fn connected_line_shows(&self) -> bool {
        self.menu_screen
            .is_some_and(|s| s <= u32::from(SCREEN_DIFFICULTY))
    }

    /// 左上の行を盤へ書く。メニューが閉じているときに呼ぶ。
    /// - 「つながりました」（`Conn::Connected`）は画面7（難易度）までだけ出す。画面8からは名前の帯と通信の状態の行が代わりに出る
    /// - 待ち・見つかった・閉じた理由などの行は画面によらず出す
    /// - 試合中の警告（閉じた理由・接続できないとき）は`MATCH_WARN_SECS`秒で消す。別のモードの試合を隠さないため
    fn publish_corner(&mut self, f: &UiFacts) {
        let conn = self.corner_conn(f);
        let mut lines = [LineBuf::new(); 2];
        let mut styles = [RowStyle::Normal; 2];
        let lang = self.menu.lang();
        // 接続できないときの警告。これを出す場面では`corner_lines`は0行を返すので両方が出ることはない。
        let mut block = [LineBuf::new(); STALL_ROWS];
        let mut block_styles = [RowStyle::Normal; STALL_ROWS];
        let blocks = stall_block(
            conn,
            &self.note,
            f.now,
            f.stall,
            lang,
            &mut block,
            &mut block_styles,
        );
        let mut n = match self.lost {
            Some(why) if conn == Conn::Finished => return_lines(why, lang, &mut lines, &mut styles),
            _ => corner_lines(
                conn,
                &self.note,
                f.now,
                f.stall,
                lang,
                &mut lines,
                &mut styles,
            ),
        };
        if matches!(conn, Conn::Connected { .. }) && !self.connected_line_shows() {
            n = 0;
        }
        let key = if blocks > 0 {
            Some(WarnKey::Stall)
        } else if n > 0 && styles[0] == RowStyle::Warn && conn != Conn::Desynced {
            // 同期ズレの2行は今のマッチの話なので時間がたっても消さない。
            Some(WarnKey::Corner(conn))
        } else {
            None
        };
        let (blocks, n) = if self.warn_expired(key, f.now) {
            (0, 0)
        } else {
            (blocks, n)
        };
        let mut mask = self.shown_mask & SHOW_KEPT;
        if blocks > 0 {
            for (i, (bit, row)) in TL_ROWS.into_iter().enumerate() {
                if i < blocks {
                    self.put(row, block[i].as_str(), block_styles[i]);
                    mask |= bit;
                }
            }
        } else if n > 0 && corner_is_band(conn, &self.note, f.stall) {
            // 待っている間の1行は左上の行の場所ではなく上の枠の左に出す。
            self.put(ROW_WAIT, lines[0].as_str(), styles[0]);
            mask |= SHOW_WAIT;
        } else {
            for (i, (bit, row)) in TL_ROWS.into_iter().take(2).enumerate() {
                if i < n {
                    self.put(row, lines[i].as_str(), styles[i]);
                    mask |= bit;
                }
            }
        }
        self.set_mask(mask);
    }

    /// 試合中の警告を出してから`MATCH_WARN_SECS`秒たったかどうか。
    /// 試合の外では数えないので試合を出るとまた出る。
    fn warn_expired(&mut self, key: Option<WarnKey>, now: u64) -> bool {
        let in_match = self.scene == split_kb::Scene::Match;
        let Some(k) = key.filter(|_| in_match) else {
            self.match_warn = None;
            return false;
        };
        match self.match_warn {
            Some((shown, since)) if shown == k => now.saturating_sub(since) >= MATCH_WARN_SECS,
            _ => {
                self.match_warn = Some((k, now));
                false
            }
        }
    }

    fn publish_state(&mut self, f: &UiFacts) {
        if self.menu.is_active() {
            self.publish_menu(f);
        } else {
            self.publish_corner(f);
        }
    }

    /// 場面がメニューでないとき（試合・読み込み）に呼ぶ。メニューを閉じて左上の行を消す。試合中の行は`hud`が決めるので触らない。
    /// 次の行は消さずに出す:
    /// - 待っている・相手が見つかった・成立しないまま閉じた・相手のバージョンかビルドが違う: 別のモードで遊んでいる人に知らせる
    /// - 同期ズレ: マッチを止めてEscを待っている間、理由と次にすることを見せる
    /// - 対戦の後に戻している間の理由（`lost`）
    fn leave_menu_scene(&mut self, f: &UiFacts) {
        self.menu.reset();
        self.auto = None;
        let conn = self.corner_conn(f);
        if matches!(
            conn,
            Conn::Waiting
                | Conn::Found { .. }
                | Conn::Unmatched(_)
                | Conn::OtherVersion { .. }
                | Conn::OtherBuild { .. }
                | Conn::Desynced
        ) || (self.lost.is_some() && conn == Conn::Finished)
        {
            self.publish_corner(f);
        } else {
            let hud = self.shown_mask & SHOW_KEPT;
            self.set_mask(hud);
        }
    }

    /// 自分が「妖怪 対 妖怪」を選んだことにする。
    fn choose(&mut self, out: &mut UiOut) {
        out.ready = true;
        self.stats.readies = self.stats.readies.saturating_add(1);
    }

    /// 3つのInputManagerに0をfeedしてこのtickを終える。
    fn hold<G: Game>(&mut self, game: &mut G, f: &UiFacts, mut out: UiOut) -> UiOut {
        Self::feed3(game, 0, 0);
        self.publish_state(f);
        out.action = Some(Action::Menu);
        out
    }

    /// 入力の地点の先頭で1 tickに1回呼ぶ。
    ///
    /// 画面6（Match）ではメニューが閉じていてもこのUIが入力を読んでfeedする（`Game::menu_words`・`feed`）。「妖怪 対 妖怪」の決定をゲームが読む前に見つけるため。
    /// ゲームのpollに任せると、判定した後でキーが動いて違うワードをゲームが読むことがある。
    ///
    /// 画面7（難易度）では接続した後のキャンセルを見て確認の枠を出す。
    /// キャンセルでないtickは読んだワードを`stash_local`で保存して`None`を返す。この後の選択の処理が同じワードを使い、台本とデバイスを2回読まない。
    ///
    /// 接続してから成立するまで（`Conn::Found`）:
    /// - 「妖怪 対 妖怪」を選んだ側: 画面6で入力を占有して相手を待つ。キャンセルを押すと「対戦から抜けますか？」を出す
    /// - まだ選んでいない側: 別のモードで遊べる。画面7も占有しない
    ///
    /// 文字の入力の画面では打たれた文字を`Game::typed`で1 tickに1回まとめて受け取る。その間もゲームには0をfeedするので打ったキーはゲームへ届かない。
    pub fn tick<G: Game>(&mut self, game: &mut G, f: &UiFacts) -> UiOut {
        let out = self.tick_inner(game, f);
        self.sync_text_gate(game);
        self.sync_watch_feed();
        self.sync_lobby_feed();
        self.copy_tick(game, f.conn, f.now);
        self.update_tick(game, f.conn, f.now);
        out
    }

    /// 新しいバージョンの知らせを1 tick進める。確認は別のスレッドに頼むだけで、確保も待ちもしない。
    /// rollbackのマッチの間は`tick`が呼ばれないので`script_win::rb_scan_handler`が毎フレーム呼ぶ。
    ///
    /// 次の状態に変わったtickに確認を頼む。前の確認から空ける時間と、見つかったら止まる処理は`update_notice::Poll`にある:
    /// - メニューが開いた
    /// - 対戦が成立した
    /// - 成立している間にマッチ終了時のメニューが出た
    ///
    /// 見つかったらメニューの一番下に出す。成立している間はマッチ終了時のメニューが出ている間だけ左上にも出す。
    /// 遅延の増分: 成立している間に終わりのメニューのフラグを1ワード読む。確認しない実行と開発用のビルドは読まない。
    pub fn update_tick<G: Game>(&mut self, game: &mut G, conn: Conn, now: u64) {
        let Some(hooks) = self.update_hooks else {
            return;
        };
        if !self.update_found.is_found() {
            let found = Found::from_raw((hooks.found)());
            if found.is_found() {
                self.update_found = found;
                self.update_poll.mark_found();
                self.menu.set_update(found);
            }
        }
        let linked = matches!(conn, Conn::Connected { .. });
        let menu_open = self.menu.is_active();
        let wants_end = self.update_poll.active() || self.update_found.is_found();
        let end_menu = linked && wants_end && game.end_view().shown;
        let seen = self.update_seen;
        for (rose, trigger) in [
            (menu_open && !seen.menu_open, Trigger::MenuOpened),
            (linked && !seen.linked, Trigger::Connected),
            (end_menu && !seen.end_menu, Trigger::EndMenu),
        ] {
            if rose && self.update_poll.due(trigger, now) {
                (hooks.ask)();
                break;
            }
        }
        self.update_seen = UpdateSeen {
            menu_open,
            linked,
            end_menu,
        };
        self.publish_update_rows(end_menu && !menu_open);
    }

    fn publish_update_rows(&mut self, show: bool) {
        let mut mask = self.shown_mask & !SHOW_UPDATE;
        let mut lines = [LineBuf::new(); UPDATE_NOTICE_LINES];
        if show && update_notice_lines(self.update_found, self.menu.lang(), &mut lines) > 0 {
            for ((line, row), bit) in lines
                .iter()
                .zip([ROW_UPD0, ROW_UPD1])
                .zip([SHOW_UPD0, SHOW_UPD1])
            {
                self.put(row, line.as_str(), RowStyle::Notice);
                mask |= bit;
            }
        }
        self.set_mask(mask);
    }

    /// 観戦コードのコピー（Ctrl+C）を1 tick進める。確保しない。メニューが入力を占有するtickもマッチ中も毎tick呼ぶ。
    /// rollbackのマッチの間は`tick`が呼ばれないので`script_win::rb_scan_handler`が呼ぶ。
    /// 1. 接続している間（`Conn::is_linked`）にCtrl+Cが押されたら監視スレッドへ1回頼む。ホストなら観戦コードがクリップボードへ入り、ゲストには「ホストの画面で」という知らせが返る
    /// 2. 結果のイベント（`Event::is_copy_result`）が来たら左上に`COPY_NOTICE_SECS`秒出す
    ///
    /// 結果を出していないときは「つながりました」の行と同じ間だけ案内を出す。ホストにはCtrl+Cの案内を出す。相手が観戦を許可していなければ代わりにその旨をホストにもゲストにも出す。
    /// 遅延の増分: 接続している間に`digit_keys`を1回読む。同じtickにCtrl+数字の処理が読んでいれば増えない。
    pub fn copy_tick<G: Game>(&mut self, game: &mut G, conn: Conn, now: u64) {
        let linked = conn.is_linked();
        let held = if linked && !game.scripted_run() {
            game.digit_keys()
        } else {
            None
        };
        let pressed = self.copy_edge.feed(held);
        // 台本の実行は本物のキーを読まないので段階の`copy=1`を押下とみなす。実機の検証では`clipboard = file`にして人のクリップボードを使わない。
        let scripted = linked && game.scripted_run() && game.copy_script();
        if digit_keys::copy_pressed(pressed) || scripted {
            let seq = self.link.note().map_or(0, |n| n.seq);
            self.link.send(Cmd::CopySpectateCode);
            self.copy_wait = Some((seq, now.saturating_add(COPY_WAIT_SECS)));
            self.stats.orders_sent = self.stats.orders_sent.saturating_add(1);
            self.stats.copy_asks = self.stats.copy_asks.saturating_add(1);
        }
        if let Some((seq0, until)) = self.copy_wait {
            if now >= until {
                self.copy_wait = None;
            } else if let Some(n) = self.link.note()
                && n.seq != seq0
                && n.event.is_copy_result()
            {
                self.copy_wait = None;
                self.copy_shown = Some((n.event, now.saturating_add(COPY_NOTICE_SECS)));
            }
        }
        if self.copy_shown.is_some_and(|(_, until)| now >= until) {
            self.copy_shown = None;
        }
        let lang = self.menu.lang();
        let line = match (self.copy_shown, conn) {
            (Some((ev, _)), _) if linked => copy_notice(ev, lang),
            (
                None,
                Conn::Connected {
                    watch_off: true, ..
                },
            ) if self.copy_hint_on && self.connected_line_shows() => {
                Some((watch_off_hint(lang), RowStyle::Hint))
            }
            (None, Conn::Connected { host: true, .. })
                if self.copy_hint_on && self.connected_line_shows() =>
            {
                Some((copy_hint(lang), RowStyle::Hint))
            }
            _ => None,
        };
        match line {
            Some((text, style)) => {
                self.put(ROW_COPY, text, style);
                self.set_mask(self.shown_mask | SHOW_COPY);
            }
            None if self.shown_mask & SHOW_COPY != 0 => {
                self.set_mask(self.shown_mask & !SHOW_COPY);
            }
            None => {}
        }
    }

    /// 観戦の一覧の画面に入ったtickに一覧の接続を開き、出たtickに閉じる。
    /// キャンセル・行の選択・接続・画面の移り変わりのどれで出てもここで閉じる。開くときはスレッドを作るが、人が操作したtickに1回だけ。
    fn sync_watch_feed(&mut self) {
        let want = self.menu.wants_watch_list();
        if want == self.watch_on {
            return;
        }
        self.watch_on = want;
        self.watch.set(ListStatus::Loading, &[]);
        if want {
            // 前に開いたときの一覧がバッファに残っていても読まない。
            self.watch_seen = self.link.watch_list_version();
        }
        if let Some(feed) = self.watch_feed {
            let started = feed(want);
            // 一覧のバッファにはゲームのスレッドから書かない（古い書き手を待つことがある）。メニューが読むコピーを「取得できなかった」にする。
            if want && !started {
                self.watch.set(ListStatus::Failed, &[]);
            }
        }
    }

    /// ルーム名ごとの一覧の画面に合わせて一覧の接続を開け閉めする。
    /// 開け閉めのたびにコピーを「取得中」に戻す。前の一覧が残っていると、最初の一覧が空で届いたと読み違えて一覧を出さずにルームを作ってしまう。
    fn sync_lobby_feed(&mut self) {
        let want = self.menu.wants_lobby().map(|(name, _)| name);
        if want == self.lobby_on {
            return;
        }
        self.lobby_on = want;
        self.lobby.set(ListStatus::Loading, &[]);
        // 世代を進める。止めた古いスレッドはもう書けず、先に書き終えていた古い一覧も受け取らない。
        self.lobby_gen = self.link.next_lobby_generation();
        if want.is_some() {
            self.lobby_seen = self.link.lobby_list_version();
        }
        if let Some(feed) = self.lobby_feed {
            let started = feed(want.map(|n| (n, self.lobby_gen)));
            // `sync_watch_feed`と同じ理由でバッファには書かない。
            if want.is_some() && !started {
                self.lobby.set(ListStatus::Failed, &[]);
            }
        }
    }

    fn refresh_lobby(&mut self) {
        if self.lobby_on.is_some()
            && self.link.read_lobby_list(
                &mut self.lobby_scratch,
                &mut self.lobby_seen,
                self.lobby_gen,
            )
        {
            core::mem::swap(&mut self.lobby, &mut self.lobby_scratch);
        }
        if self.lobby_on.is_some() {
            self.menu.set_own_lobby(self.link.own_lobby());
        }
    }

    /// 一覧から選んだ相手がもう待っていなければ（`Event::LobbyGone`）一覧の画面へ戻す。
    fn follow_lobby_gone(&mut self) {
        if self.note.event == Event::LobbyGone && self.note.seq != self.lobby_gone_seq {
            self.lobby_gone_seq = self.note.seq;
            self.menu.return_to_lobby();
        }
    }

    /// 観戦の一覧の画面の間、新しく届いた一覧を読む。
    fn refresh_watch(&mut self) {
        if self.watch_on
            && self
                .link
                .read_watch_list(&mut self.watch_scratch, &mut self.watch_seen)
        {
            core::mem::swap(&mut self.watch, &mut self.watch_scratch);
        }
    }

    /// 文字の入力の画面の間だけウィンドウに打たれた文字をためる（`Game::text_gate`）。
    /// 始められなければメニューへ知らせ、入力できないことを画面に出させる。
    /// 試すのは入力1回につき1回だけ。失敗した後の探し直しはウィンドウを列挙するので毎tickするには重い。
    fn sync_text_gate<G: Game>(&mut self, game: &mut G) {
        let want = self.menu.wants_text();
        if !want {
            self.text_gate_tried = false;
        }
        if want == self.text_gate || (want && self.text_gate_tried) {
            return;
        }
        if want {
            self.text_gate_tried = true;
            let ok = game.text_gate(true);
            self.text_gate = ok;
            self.menu.set_text_available(ok);
        } else {
            game.text_gate(false);
            self.text_gate = false;
        }
    }

    fn tick_inner<G: Game>(&mut self, game: &mut G, f: &UiFacts) -> UiOut {
        self.refresh_note();
        self.follow_lobby_gone();
        self.refresh_watch();
        self.refresh_lobby();
        // 後始末した後の終わりの行は入口のメニューを開くか次のネットワークを開き始めたら消す。
        if f.net != NetPhase::Closed || self.menu.is_active() {
            self.ended = None;
        }
        if let Some(out) = self.return_tick(game, f) {
            hide_title_mark();
            return out;
        }
        let found = matches!(f.conn, Conn::Found { .. });
        let found_edge = found && !self.was_found;
        self.was_found = found;
        let (cur, next) = game.scenes();
        // 場面2への切替のtickはMainMenuが取り除かれうるので読まない（`Game::menu_view`）。
        if cur != SCENE_MENU || next == SCENE_MATCH {
            hide_title_mark();
            self.scene = if cur == SCENE_MATCH || next == SCENE_MATCH {
                split_kb::Scene::Match
            } else {
                split_kb::Scene::Other
            };
            self.leave_menu_scene(f);
            return UiOut::default();
        }
        let Some(v) = game.menu_view() else {
            hide_title_mark();
            self.scene = split_kb::Scene::Other;
            self.leave_menu_scene(f);
            return UiOut::default();
        };
        // Match Modeの選択値に「妖怪 対 妖怪」（4）が残っていると、StoryとExtraの画面が開いた直後にゲーム自身が取り消す（`0x0042A585`）。
        if matches!(v.screen, SCREEN_STORY | SCREEN_EXTRA) && v.select_kind == YOKAI_CURSOR as u32 {
            game.reset_select_kind();
        }
        // タイトル画面のバージョンの行を出すかどうかを書く。
        publish_title_mark(cur, Some(v.screen), self.board.show() != 0);
        self.scene = split_kb::Scene::Menu {
            screen: v.screen,
            select_kind: v.select_kind,
            accepting: higanr_core::menu_model::reads_presses(v.sub, v.trans),
        };
        // 画面6はメニューが入力を占有して`split_step`が呼ばれない。画面の移り変わりを見落とさないようここで毎tick記録し、割り当てを解いたイベントもここで書く。
        self.split.observe(self.scene);
        if let Some(ev) = self.split.take_event() {
            crate::split_kb_win::log_event(ev);
        }
        self.menu_screen = Some(v.screen);
        let connected = matches!(f.conn, Conn::Connected { .. });
        // 自動の前進は成立した対戦とホストの流れを受け取っている観戦者の両方で使う。
        // 確認の枠を出すかどうかと画面7を占有するかどうかは対戦だけの話なので`connected`で見る。
        let advancing = connected || self.watch_advance;
        let parked = matches!(f.conn, Conn::Found { ready: true, .. });
        if advancing && !self.was_connected {
            self.auto = Some(0);
            self.stats.auto_starts = self.stats.auto_starts.saturating_add(1);
            // 観戦者は観戦の項目を決定した後もメニューが開いたまま待つ。開いていると下の1で入力を占有して3の自動の前進に届かず画面6に留まるので、ここで閉じる。
            if self.watch_advance && !connected && self.menu.is_active() {
                self.menu.reset();
            }
        }
        if !advancing {
            self.auto = None;
        }
        self.was_connected = advancing;
        // 自動の前進はMatchの画面だけ。別の画面へ移ったら終わり。
        if v.screen != SCREEN_MATCH_MODE {
            self.auto = None;
        }
        self.menu.set_opening(f.net == NetPhase::Opening);
        let difficulty = v.screen == u32::from(SCREEN_DIFFICULTY);
        let mine = v.screen == SCREEN_MATCH_MODE
            || (difficulty
                && (connected || self.menu.is_active() || self.menu.has_pending_cancel()));
        if !mine {
            // 入力に触らない。ゲームの都合で画面が移っていたらメニューを閉じる。
            if self.menu.is_active() || self.menu.has_pending_cancel() {
                self.menu.reset();
            }
            self.publish_corner(f);
            return UiOut::default();
        }
        self.stats.held_ticks = self.stats.held_ticks.saturating_add(1);
        // 画面6は3本とも自分で読んで渡す。ゲームが読むのは`[2]`だけで、2Pのパッドの操作も`[2]`に入る。判定には`[2]`を使う。
        // 画面7は自分のサイドの1ワードだけを読む。
        let on_match = v.screen == SCREEN_MATCH_MODE;
        let devs: [u16; 3] = if on_match {
            game.menu_words(f.seat)
        } else {
            let w = game.local_input(f.seat);
            [w, 0, w]
        };
        let word = devs[2];
        let cancel_edge = word & !self.prev_word & CANCEL_BITS != 0;
        self.prev_word = word;
        let mut out = UiOut::default();
        let ev = EntryView {
            screen: v.screen,
            sub: v.sub,
            trans: v.trans,
            cursor: v.cursor,
        };
        // 0. 接続した瞬間にMatchの画面で入口のメニューを開いていた側は選んだことにする。
        //    ほかの側は選んでいないままにする。左上の行と音で知らせ、自分で選んでもらう。
        if found_edge && on_match && self.menu.is_open() && !parked {
            self.choose(&mut out);
        }
        // 1. メニュー（入口のメニュー・確認の枠・閉じている途中）。
        self.feed_vpn_nets();
        if self.menu.is_active() {
            self.take_clip();
            let mut text = TextIn::NONE;
            if self.menu.wants_text() && self.text_gate {
                text.len = game.typed(&mut text.units).min(text.units.len());
            }
            let o = self.menu.tick_with(
                &TickIn {
                    word,
                    note: self.note,
                    conn: f.conn,
                    text,
                },
                &self.watch,
                &self.lobby,
            );
            if let Some(ask) = o.clip {
                self.ask_clip(ask);
            }
            if let Some(c) = o.cmd {
                self.link.send(c);
                // 監視スレッドへの指示と設定の切り替えだけを数える。名前・ルーム名・言語はiniへ書くだけで、LANは指示のリングバッファを通らない。
                if !matches!(
                    c,
                    Cmd::Name(_)
                        | Cmd::RoomSet(_)
                        | Cmd::Lang(_)
                        | Cmd::LanHost
                        | Cmd::LanClient(_)
                        | Cmd::LanWatch(_)
                ) {
                    self.stats.orders_sent = self.stats.orders_sent.saturating_add(1);
                }
                // iniへは別のスレッドが書く。人が決定したtickに1回だけ。
                match c {
                    Cmd::Name(n) => save(self.name_saver, n),
                    Cmd::RoomSet(n) => save(self.room_saver, n),
                    Cmd::Lang(l) => save(self.lang_saver, l),
                    Cmd::LanHost => out.lan = Some(LanAsk::Host),
                    Cmd::LanClient(a) | Cmd::LanWatch(a) => {
                        save(self.lan_saver, a);
                        out.lan = Some(match c {
                            Cmd::LanClient(_) => LanAsk::Client(a),
                            _ => LanAsk::Watch(a),
                        });
                    }
                    Cmd::Shape(pick, delay) => {
                        if let Some(save) = self.shape_saver {
                            save(pick, delay);
                        }
                    }
                    Cmd::Seat(wish) => save(self.seat_saver, wish),
                    Cmd::Create
                    | Cmd::Paste
                    | Cmd::Room(_)
                    | Cmd::LobbyCreate(_)
                    | Cmd::LobbyJoin(..)
                    | Cmd::Random => {
                        if f.net == NetPhase::Closed {
                            out.open_net = true;
                        }
                    }
                    // 観戦では対戦のネットワークを開かない。呼び手が観戦者のネットワークを別のスレッドで開く。
                    Cmd::Spectate(_) | Cmd::SpectateListed(_) | Cmd::SpectateCode => {
                        out.spectate_open = true;
                    }
                    Cmd::Cancel | Cmd::SpectateCancel | Cmd::CopySpectateCode => {}
                }
            }
            if o.answer == Some(Answer::Leave) {
                out.leave = true;
                self.left_by_menu = true;
                self.auto = None;
                self.stats.leaves = self.stats.leaves.saturating_add(1);
            }
            if o.hold_game {
                return self.hold(game, f, out);
            }
        }
        // 2. 確認の枠で「はい」と答えた後のキャンセル。枠が閉じ終わった次のtickに1回だけゲームへ渡す。
        if self.menu.take_pending_cancel() {
            Self::feed3(game, KEY_CANCEL, 0);
            self.publish_state(f);
            out.action = Some(Action::Menu);
            return out;
        }
        // 3. 自動の前進。
        if on_match
            && advancing
            && let Some(n) = self.auto
        {
            if n >= AUTO_MAX_TICKS {
                self.auto = None;
            } else {
                self.auto = Some(n + 1);
                let im2: InputState = game.input_state(2);
                match ui_entry::advance(&ev, &im2) {
                    Advance::Press(w) => {
                        self.stats.auto_presses = self.stats.auto_presses.saturating_add(1);
                        Self::feed3(game, w, 0);
                        self.publish_state(f);
                        out.action = Some(Action::Menu);
                        return out;
                    }
                    Advance::Idle => return self.hold(game, f, out),
                }
            }
        }
        // 4. 次のキャンセルはゲームへ渡さずに確認の枠を出す:
        //    - 成立した後の画面6と画面7のキャンセル
        //    - 選択済みで相手を待っている間の画面6のキャンセル
        //    「妖怪 対 妖怪」を選んだことは取り消せない。やめる方法は抜けることだけ（`match_gate`）。
        if (connected || (parked && on_match)) && cancel_edge {
            self.menu.open_confirm(word);
            self.stats.confirms = self.stats.confirms.saturating_add(1);
            return self.hold(game, f, out);
        }
        // 4'. 選択済みで相手を待っている間は画面6で何も押さない。カーソルが動いて別の項目が決定されるのを防ぐ。成立したら3が画面6から進める。
        if parked && on_match {
            return self.hold(game, f, out);
        }
        // 5. 画面6の入口。「妖怪 対 妖怪」の決定がゲームに読まれるtickは3本とも0を渡す。ほかは`poll_all`と同じ3本をそのまま渡す。
        if on_match {
            let im2: InputState = game.input_state(2);
            if ui_entry::leaks(&ev, &im2, word) {
                if found {
                    // 接続した後で成立の前。選んだことにする。接続した後のメニューには項目がないので開かない。
                    self.choose(&mut out);
                    self.stats.intercepts = self.stats.intercepts.saturating_add(1);
                    return self.hold(game, f, out);
                }
                self.menu.open(word);
                self.ended = None;
                self.stats.opened = self.stats.opened.saturating_add(1);
                self.stats.intercepts = self.stats.intercepts.saturating_add(1);
                return self.hold(game, f, out);
            }
            for (i, w) in devs.into_iter().enumerate() {
                game.feed(i as u32, w);
            }
            self.publish_state(f);
            out.action = Some(Action::Menu);
            return out;
        }
        game.stash_local(word);
        self.publish_corner(f);
        out
    }

    /// 対戦する側の通信の状態の行と名前の帯を更新する。`on`がfalseなら消す。
    pub fn hud(&mut self, on: bool, h: HudFacts) {
        if !on {
            if self.shown_mask & SHOW_MATCH != 0 {
                let m = self.shown_mask & !SHOW_MATCH;
                self.set_mask(m);
            }
            self.hud_names = None;
            return;
        }
        if let Some(r) = h.rewound {
            self.rewind.push(r);
        }
        let mut line = LineBuf::new();
        hud_line(
            &mut line,
            self.menu.lang(),
            &HudView {
                latency: h.latency,
                rtt_ms: h.rtt_ms,
                recommend: h.recommend,
                rewind: h.rewound.map(|_| self.rewind.max()),
                auto: h.auto,
                format: h.format,
                delay_only: h.delay_only,
            },
        );
        self.put(ROW_HUD, line.as_str(), RowStyle::Normal);
        self.set_hud_right(self.status_side.on_right(h.seat.unwrap_or(Seat::P1)));
        self.show_match_rows(h.names);
    }

    /// 通信の状態の行の置き場所を盤へ書く。変わったときだけ書く。
    fn set_hud_right(&mut self, right: bool) {
        if right != self.hud_right {
            self.board.set_hud_right(right);
            self.hud_right = right;
        }
    }

    /// 観戦者の通信の状態の行と名前の帯を更新する（フレームごと）。`on`がfalseなら消す。
    /// 名前の帯は`hud`と同じ。通信の状態の行は小さい文字で、いつも左下に出す。
    pub fn watch_hud(&mut self, on: bool, w: WatchHudFacts) {
        if !on {
            self.hud(false, HudFacts::default());
            return;
        }
        let mut line = LineBuf::new();
        watch_hud_line(
            &mut line,
            self.menu.lang(),
            &WatchHudView {
                stats: w.stats,
                delay_frames: w.delay_frames,
                fast_forward: w.fast_forward,
            },
        );
        self.put(ROW_HUD, line.as_str(), RowStyle::Small);
        self.set_hud_right(false);
        self.show_match_rows(w.names);
    }

    /// 相手を待つ知らせの1行を出すか消す。毎tick呼ぶ。盤へ書くのは変わったtickだけ。
    pub fn peer_wait(&mut self, on: bool) {
        self.wait_notice(on, T_PEER_WAIT, RowStyle::Warn);
    }

    /// 観戦者が次のキャラ選択まで映らない間の知らせ（`watch_notice`の1つ）。
    pub fn watch_select_wait(&mut self, on: bool) {
        self.watch_notice(on.then_some(WatchNotice::NextSelect));
    }

    /// 観戦者の知らせの1行を出すか替えるか消す。毎tick呼ぶ。盤へ書くのは変わったtickだけ。
    /// `peer_wait`と同じ行に書く。観戦者のセッションでは`peer_wait`は呼ばれない。
    pub fn watch_notice(&mut self, n: Option<WatchNotice>) {
        if n == self.watch_notice_shown && (n.is_some() == (self.shown_mask & SHOW_PEER_WAIT != 0))
        {
            return;
        }
        match n {
            Some(n) => {
                let text = match n {
                    WatchNotice::NextSelect => T_SPECTATE_NEXT_SELECT,
                    WatchNotice::Paused => T_SPECTATE_PAUSED,
                    WatchNotice::EscHold => T_SPECTATE_ESC_HOLD,
                };
                self.put(ROW_PEER_WAIT, text.get(self.menu.lang()), RowStyle::Normal);
                self.set_mask(self.shown_mask | SHOW_PEER_WAIT);
            }
            None => self.set_mask(self.shown_mask & !SHOW_PEER_WAIT),
        }
        self.watch_notice_shown = n;
    }

    fn wait_notice(&mut self, on: bool, text: Tx, style: RowStyle) {
        if on == (self.shown_mask & SHOW_PEER_WAIT != 0) {
            return;
        }
        if on {
            self.put(ROW_PEER_WAIT, text.get(self.menu.lang()), style);
        }
        self.set_mask(self.shown_mask ^ SHOW_PEER_WAIT);
    }

    fn show_match_rows(&mut self, names: Option<HudNames>) {
        let mut m = self.shown_mask | SHOW_HUD;
        match names {
            Some(n) => {
                if self.hud_names != Some(n) {
                    let mut l = LineBuf::new();
                    name_band_line(&mut l, self.menu.lang(), Seat::P1, n.p1.as_bytes());
                    self.put(ROW_NAME_L, l.as_str(), RowStyle::Normal);
                    name_band_line(&mut l, self.menu.lang(), Seat::P2, n.p2.as_bytes());
                    self.put(ROW_NAME_R, l.as_str(), RowStyle::Normal);
                    self.hud_names = Some(n);
                }
                m |= SHOW_NAMES;
            }
            None => {
                self.hud_names = None;
                m &= !SHOW_NAMES;
            }
        }
        self.set_mask(m);
    }
}

/// 対戦のセッションがあるときの1 tickの入力の処理。順番を変えないこと。
/// 1. ネットワークの定期処理（`NetPlay::tend`）。メニューが入力を占有するtickにも呼ぶ。止めるとコードを貼っても接続できない
/// 2. メニュー（`NetUi::tick`）。入力を占有したらその`Action`を返して終わる
/// 3. 占有しなければ場面ごとの処理（`NetPlay::dispatch`）。占有したtickにも呼ぶと2回feedしてしまう
///
/// `ui`が`None`（メニューのない実行）なら2を飛ばす。ネットワークはもう開いているので`UiOut::open_net`はtrueにならない。
pub fn net_input<G: Game, N: Net>(
    ui: Option<&mut NetUi>,
    game: &mut G,
    np: &mut NetPlay,
    net: &mut N,
    now: u64,
) -> (Action, UiOut) {
    np.tend(net);
    let out = match ui {
        Some(ui) => {
            if let Some(why) = np.take_lost() {
                ui.on_lost(why);
            }
            let (conn, seat) = np.ui_conn((net.now_us() / 1_000) as u32);
            // ネットワーク種別を読むのは接続の手順を作り直したときと相手のコードを読んだ後だけ。アトミック変数を数個読むだけで確保しない。
            let r = np.restarts();
            let peer = np.peer_nat();
            let stall = if r.count > 0 || peer.is_some() {
                let fail = higanr_core::nat::choose(net.own_nat(), peer);
                if r.count > 0 {
                    Stall::from_restarts(r, fail)
                } else {
                    Stall::predicted(fail)
                }
            } else {
                None
            };
            let f = UiFacts {
                conn,
                seat,
                now,
                net: NetPhase::Open,
                stall,
            };
            let out = ui.tick(game, &f);
            if out.ready {
                // READYの1通目をこのtickに送る。成立したかどうかは相手のREADYを受けたtickに`tend`が判定する。
                np.set_ready(net);
            }
            if out.leave {
                np.close(ByeReason::Cancelled);
            }
            out
        }
        None => UiOut::default(),
    };
    let action = match out.action {
        Some(a) => a,
        None => np.dispatch(game, net),
    };
    (action, out)
}

/// 観戦者のセッションがあるときの1 tickの入力の処理（`net_input`の観戦者版）。順番を変えないこと。
/// 1. ネットワークの定期処理（`WatchPlay::tend`）。メニューが入力を占有するtickにも呼ぶ。最初のtickに受け取りを受信スレッドへ渡し、以後は接続と終わりを見る
/// 2. 自分のEscを読む（`WatchPlay::esc_edge`）。ここで台本が1 tick進み、3のメニューは進んだ結果を使う。3を先に呼ぶと台本が2回進む
/// 3. メニュー（`NetUi::tick`）。ホストの流れを受け取っている間（`Phase::Selecting`）は自動の前進で画面7まで進む
/// 4. 占有しなければ観戦の処理（`WatchPlay::dispatch`）。受け取った記録でゲームを動かすか自分の入力を渡す
///
/// Escを3秒長押しすると、メニューが占有するtickでも観戦をやめる（`esc_edge`が数える）。
/// 左上の行とメニューの項目は監視スレッド（`spectate_join`）が書く状態から作る。そのため接続の状態は`Conn::Waiting`のままにする。
/// ネットワークはもう開いているので`UiOut::open_net`はtrueにならない。
pub fn watch_input<G: Game, N: Net>(
    ui: &mut NetUi,
    game: &mut G,
    wp: &mut WatchPlay,
    net: &mut N,
    now: u64,
) -> (Action, UiOut) {
    wp.tend(net);
    let esc = wp.esc_edge(game);
    ui.set_watch_advance(wp.phase() == Phase::Selecting);
    let f = UiFacts {
        conn: Conn::Waiting,
        seat: Seat::P1,
        now,
        net: NetPhase::Open,
        stall: None,
    };
    let out = ui.tick(game, &f);
    // `dispatch`の前に読むので1 tick古い値になる。盤へ書くのは変わったときだけなので見た目は変わらない。マッチの外では消す。
    match wp.hud_facts() {
        Some(h) => ui.watch_hud(true, h),
        None => ui.watch_hud(false, WatchHudFacts::default()),
    }
    // メニューが占有するtickは`dispatch`を呼ばない。Escの長押しだけは`esc_edge`が見ている。
    let action = match out.action {
        Some(a) => a,
        None => wp.dispatch(game, net, esc),
    };
    // `dispatch`の後に読む。Escを押したtickのうちに案内と一時停止の行を出すため。
    ui.watch_notice(wp.notice());
    (action, out)
}

#[cfg(test)]
mod return_tests;

#[cfg(test)]
mod tests;
