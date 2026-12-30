//! ネット対戦の1 tickごとの処理。ゲームが入力を読む所（入力の地点`0x0043112D`）で毎tick呼ばれ、ゲームに渡す入力を決める。
//! 接続のセッション（`higanr_core::link`）を持つ。ゲームのメモリは`Game`、ソケット・時計・待ちは`Net`の先にある（本物は`net_game::NetGame`と`net_udp::GameNet`、検査では偽物）。
//!
//! 段階（`Phase`）:
//! - `Unconnected`: 接続する前。`Config::match_gate`なら対戦が成立するまで
//! - `Selecting`: 選択の画面。2人の押下を同じ順で両方のゲームに入れる（`select.rs`）
//! - `Holding`: 止める地点。試合の場面へ移る直前で止めて2人のSELECT（キャラ・マップ・シードなど）が揃うのを待つ
//! - `Loading`: 試合の読み込み中。入力は0にする
//! - `Lockstep`: 試合中。delay方式では相手の入力ワードが届いたフレームだけ進める。rollbackの試合は`rollback.rs`が進める
//! - `Ended`: ネットワークが終わった。自分の入力で動かす
//!
//! 1 tickの流れ:
//! 1. `tend`: 届いたパケットをセッションへ渡し、ネットワークが終わっていないかを見る（接続の失敗・CHECKのズレ・相手のBYE・相手の沈黙）
//! 2. `dispatch`: 段階ごとの処理をして`Action`を返す
//! 3. `peer_wait_tick`: 相手を待ち続けていたら画面に知らせる。Escの長押しか60秒で接続を閉じる
//!
//! ゲームのスレッドで毎tick呼ぶので、確保・ブロッキングI/O・ロック待ち・パニックしうる添字とunwrapを使わない。
#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::Arc;

use higanr_core::auth::Secret;
use higanr_core::candidate::Candidates;
use higanr_core::check::{
    CheckResult, CheckRule, INPUT_DIGEST_INIT, check_from_input_digest, input_digest_push,
    is_check_frame, is_watch_check_frame,
};
use higanr_core::code::DEFAULT_TTL_SECS;
use higanr_core::delay_pick::{self, DelayPick};
use higanr_core::end_pick::{self, EndPick};
use higanr_core::handshake::{self, FailReason, ModeWish, Restart};
use higanr_core::input_model::keys::ESC;
use higanr_core::input_model::{InputState, MATCH_SEND_MASK, enter_as_decide};
use higanr_core::link::{self, Connected, Link, Outlet, Recv};
use higanr_core::liveness;
use higanr_core::lockstep::{self, Applied, CaptureError, LatError, Role, by_seat};
use higanr_core::match_gate::NoMatch;
use higanr_core::menu_model::{DECIDE_BITS, MAP_LIST_EMPTY, SCREEN_CHARA, SCREEN_MAP};
use higanr_core::nat::{NatMark, Symmetry};
use higanr_core::net_menu::{Conn, RewindWindow};
use higanr_core::pong::PongResponder;
use higanr_core::return_flow::{PlayView, Why};
use higanr_core::seat_pick::SeatAsk;
use higanr_core::selection::{Agreed, Press};
#[cfg(test)]
use higanr_core::wire::StepKind;
use higanr_core::wire::{
    ByeReason, Check, CheckKind, MAX_DATAGRAM, Mode, Record, Seat, Select, Step,
};

use crate::digit_keys::{self, DigitEdge};
use crate::net_portrait::{Followed, Locked};
use crate::net_select::{self, MenuView};
use crate::net_ui::{HudFacts, HudNames};
use crate::scripted::SCENE_MENU;
use crate::spectate_ring::SpectateRing;

mod link_slot;
mod select;

pub use link_slot::LinkSlot;
use link_slot::notify_code_connected;
use select::SpecSteps;

pub const SCENE_MATCH: u32 = 2;
/// 試合の場面（2）を作り直す次の要求（表`0x004314B8`）。10 = 再戦、3 = 次の面、13 = Extraのやり直し。
pub const REQ_REBUILD_MATCH: [u32; 5] = [3, 10, 11, 12, 13];
/// 試合の場面を出る次の要求（同じ表）。1 = メニューへ戻る（「キャラを変更」も）、6 = `REQ_SAVE_AND_QUIT`。
pub const REQ_LEAVE_MATCH: [u32; 4] = [1, 6, 7, 9];
/// マッチ終了時のメニューの「リプレイを保存して終了」が書く次の要求（`0x00435A40 movl $0x6,0x4b3690`）。
/// 同じメニューの「キャラを変更」は1（`0x00435A08`）、「再戦」は10（`0x00435A24`）を書く。
pub const REQ_SAVE_AND_QUIT: u32 = 6;
const _: () = assert!(
    REQ_LEAVE_MATCH[1] == REQ_SAVE_AND_QUIT,
    "保存して終了は場面を出る要求のひとつ"
);
/// 入力の地点で相手の入力ワードを待つ上限（µs）。1フレーム分（16 ms）。
pub const WAIT_BUDGET_US: u32 = 16_000;
/// フレームの始まり（自分の入力を読む前）で相手の入力ワードを待つ上限（µs）。iniの`[netplay] head_wait = 1`（既定）のときに使う。
/// 2台がフレームを始める時刻は最大16.7 msずれる。先に進んでいる側は毎フレーム相手を待つ。
/// 入力を読んだ後に待つとその分だけ入力が古くなるので、読む前に待つ。
/// 上限は入力の地点の予算と同じ。短くすると、ずれが大きいときに残りを入力の後で待つことになる。
/// 始まりで待った分は入力の地点の予算から引くので、1フレームの待ちの合計は`WAIT_BUDGET_US`を超えない。
/// 遅延の増分: 待ったtickはPresentが約0.2 ms遅れる。待たない側は0。
pub const HEAD_WAIT_CAP_US: u32 = WAIT_BUDGET_US;
/// 相手から届いた押下をゲームが読める状態になるまで持ち越してよいフレームの数（10秒）。
/// 画面が切り替わる演出は8〜9 tickで終わる。超えるのは2人の画面が食い違ったときなので、BYE(取消)を送ってやめる。
pub const MENU_HOLD_LIMIT: u32 = 600;
pub const STEP_LOG_LEN: usize = 32;
/// 自分の押下（画面を移る押下）が捨てられたとき、このツールが押し直してよいtickの数（1秒）。
/// キャラ選択で2人がほぼ同時に決定を押すと、ホストの決定が先に入る。ゲストの要求はstepが合わなくなって捨てられる（`selection.rs`）。
/// ゲーム自身は同じtickの両サイドの決定をどちらも受け付ける（`0x00428D40` / `0x00428E0B`）ので、捨てられた方も入るように押し直す。
/// 押し直すのは同じ画面のままで、ゲームがその押下を読む状態のときだけ。
/// 1秒は、人が「入らなかった」と気付いて押し直すより短くネットワークの1往復より長い値として決めた（測っていない）。
pub const MENU_RETRY_TICKS: u32 = 60;
/// 接続の手順が時間切れになっても作り直して待ち続ける長さ（ms。`Link::set_retry_window`）。
/// DLLは自分の接続コードをネットワークを開くときに作る。コードが使える間は待つように、期限`code::DEFAULT_TTL_SECS`（30分）と同じにした。
pub const HANDSHAKE_RETRY_MS: u32 = (DEFAULT_TTL_SECS * 1000) as u32;
const _: () = assert!(DEFAULT_TTL_SECS * 1000 <= u32::MAX as u64);
/// ネットワークが終わってから後始末するまでに待つ長さ（ms。`NetPlay::relink_due`）。待つのはマッチの外だけ。
/// 後始末するとセッションが消える。自分のBYEが途中で失われていても送り直せなくなり、相手は60秒の沈黙まで終わらない。
/// BYEは相手のPING（1秒ごと）への返信で送り直すので、PING 2回分は残す。
pub const RELINK_GRACE_MS: u32 = 2_000;

/// ゲームのスレッドから使うネットワーク。本物は`net_udp::GameNet`。どれも確保しない・パニックしない。
pub trait Net: Outlet {
    fn now_us(&mut self) -> u64;
    /// 届いているパケットを1通`buf`へコピーして取り出す。戻り値は送信元・長さ・受信スレッドが受けた時刻（`now_us`と同じ時計のµs）。
    fn recv(&mut self, buf: &mut [u8; MAX_DATAGRAM]) -> Option<(SocketAddr, usize, u64)>;
    /// 何か届くか`us`（µs）がたつまで待つ。戻り値: 時間切れで戻ったかどうか
    fn wait(&mut self, us: u32) -> bool;
    /// `recv`と同じ。4つ目は受信スレッドがこのパケット（PING）にその場でPONGを返したかどうか。偽物はいつもfalse。
    fn recv_marked(
        &mut self,
        buf: &mut [u8; MAX_DATAGRAM],
    ) -> Option<(SocketAddr, usize, u64, bool)> {
        self.recv(buf).map(|(a, n, t)| (a, n, t, false))
    }
    /// 受信スレッドがPONGを返すための設定を渡す。戻り値: 渡せたか、渡す先がないかどうか。待たないのでロックを取れなければfalse。
    fn pong_install(&mut self, _r: &PongResponder) -> bool {
        true
    }
    fn pong_enable(&mut self, _on: bool) {}
    /// 観戦者が試合の記録を受ける処理を受信スレッドに渡す（観戦者の`WatchPlay`が最初のtickに呼ぶ）。
    /// 渡せなければ引数をそのまま返す。待たないので呼び手が次のtickにやり直す。渡す先のないネットワークはいつも返す。
    fn watch_install(
        &mut self,
        r: crate::spectate_watch::WatchRecv,
    ) -> Result<(), crate::spectate_watch::WatchRecv> {
        Err(r)
    }
    /// ゲームのスレッドが動いていることを受信スレッドに知らせる。tickごとに1回、`now_us`と同じ時計のmsを渡す。
    /// 受信スレッドはこの値が古いとPONGを返さない。本物はアトミック変数へ1回書くだけ。
    fn heartbeat(&mut self, _now_ms: u32) {}
    /// 相手との往復時間の要約を受信スレッドへ渡す（`pump`ごとに1回）。受信スレッドは往復が延びたら観戦者への送信を減らす。
    /// 本物はアトミック変数へ1回書くだけ。
    fn note_delay(&mut self, _snap: Option<higanr_core::rtt_probe::DelaySnapshot>) {}
    /// 自分の上りの速さ（B/s。接続のときに相手が測った値）を受信スレッドへ渡す。0 = 分からない。`note_delay`と同じときに呼ぶ。
    /// 途中から入った観戦者へ追いつきの送信を始めるときの速さを決めるのに使う。本物はアトミック変数へ1回書くだけ。
    fn note_host_uplink(&mut self, _bps: u32) {}
    /// 接続できたことを知らせる。接続を最初に見たtickに1回だけ呼ぶ。本物は接続を待つ間だけ続けるSTUNの問い合わせを止める。
    fn link_up(&mut self) {}
    /// 自分のネットワーク種別のフラグ。宛先ごとに外側のポートが変わるか（2か所目のSTUNの今の結果）と、UPnPで割り当てられているか。
    /// 「つながらない」の文を選ぶのに使う。`net_ui::net_input`が読むのは、接続の手順を作り直した後か相手のコードを読んだ後だけ。
    fn own_nat(&mut self) -> NatMark {
        NatMark {
            symmetry: Symmetry::Unknown,
            upnp: false,
        }
    }
}

pub trait Game {
    /// 今の場面（`+0x58C`）と次の場面の要求（`+0x590`）。場面は 1 = メニュー、2 = 試合。
    fn scenes(&mut self) -> (u32, u32);
    /// このフレームの自分の入力ワード。本物の読み方:
    /// - 台本がある: 台本の入力ワード
    /// - 台本がない: ゲームのpoll（`0x0042B850`）をサイド0で呼んだ結果の下位16ビット。InputManager[0]は呼ぶ前後でコピーして戻す
    /// - pollの入口のバイト列が期待と違った実行: `0x0042BE40`で読む
    fn local_input(&mut self, seat: Seat) -> u16;
    /// ゲーム内のメニューが画面6で入力を占有するときに読む3本の入力ワード（0 = 1P、1 = 2P、2 = 合成）。1 tickに1回だけ呼ぶ。
    /// 画面6でゲームが読むのは合成だけ（`0x0042A81D`の決定・`0x0042457A`の上下）。
    /// 本物はpollをサイド0・1・2で呼ぶ。台本が動いている実行とpollを呼べない実行は`local_input`の1ワードを1Pと合成に入れ、2Pは0にする。
    fn menu_words(&mut self, seat: Seat) -> [u16; 3] {
        let w = self.local_input(seat);
        [w, 0, w]
    }
    /// Escを調べるために自分の入力を読む。1 tickに1回だけ呼ぶ。
    /// 使うのは観戦者（Escでポーズ・3秒長押しで観戦をやめる）・相手を待つ間・同期ズレで止めた後。
    /// 本物は`local_input`と同じ読みに台本のESCビットだけを足し、台本を1 tick進める。
    /// `Local`を返したtickのfeedは進めた結果を使うので台本は二重に進まない（`net_game::NetGame::peeked`）。
    fn peek_local_input(&mut self) -> u16 {
        self.local_input(Seat::P1)
    }
    /// ゲームのfeed（`0x0042ACE0`）を呼ぶ。`index`: 0 = 1P、1 = 2P、2 = 合成
    fn feed(&mut self, index: u32, word: u16);
    /// InputManager `index`の今の状態。`ui_entry::leaks`が使う。偽物は空の状態を返す。
    fn input_state(&mut self, _index: usize) -> InputState {
        InputState::new()
    }
    /// ゲーム内のメニューが読んだ入力ワードを保存し、同じtickの`local_input`に返させる。台本とデバイスを1 tickに2回読まないため。
    fn stash_local(&mut self, _word: u16) {}
    /// ウィンドウに打たれた文字をバッファへ貯めるかどうかを切り替える。ルーム名の入力に入ったtickの終わりにtrue、出たtickの終わりにfalseで呼ぶ。
    /// 貯めている間は`WM_CHAR`をゲームへ渡さず、IMEもウィンドウから切り離す。戻り値: 切り替えられたかどうか
    fn text_gate(&mut self, _open: bool) -> bool {
        true
    }
    /// 今押されている数字・Tab・C・Alt/Win・Ctrlの集合（bitの並びは`digit_keys`）。1 tickに1回だけ呼ぶ。
    /// 読んではいけない間（ウィンドウが前面にない・文字の入力中・読めない）は`None`。
    fn digit_keys(&mut self) -> Option<u16> {
        None
    }
    /// 台本の`digit=x`・`tab`で押したことにするキーの集合。段階が効き始めた次のtickに1回だけ`Some`。押した瞬間として使い、`DigitEdge`は通さない。
    fn digit_script(&mut self) -> Option<u16> {
        None
    }
    /// 台本の`copy=1`でこのtickにCtrl+Cを押したことにするかどうか。段階が効き始めた次のtickに1回だけtrue。台本の実行は本物のキーを読まない。
    /// `digit_script`と同じ段階から取り出すので1つの段階に`digit=`と`copy=`を一緒に書かない。
    fn copy_script(&mut self) -> bool {
        false
    }
    /// 台本の付いた実行かどうか。台本が終わった後もtrue。trueなら段階のないtickにも本物の数字キーとTabを読まない。
    fn scripted_run(&self) -> bool {
        false
    }
    /// キーボードごとの押下を使ってよいかどうか（ゲームが前面にあるか）。台本の実行ではいつもtrue。1 tickに1回だけ呼ぶ。
    fn keys_gate(&mut self) -> bool {
        false
    }
    /// リプレイの再生中かどうか（`[0x4A7EC4]`のbit3）。タイトルのデモでもtrue。
    fn replaying(&mut self) -> bool {
        false
    }
    fn typed(&mut self, _out: &mut [u16]) -> usize {
        0
    }
    /// 止める地点で自分のSELECTを作る。
    /// 自分のサイドのキャラ・色・初期ライフ・チャージ型と、マップ・難易度を入れる。ホストはシードも入れる。
    /// マップはゲームの値のまま入れる。マップ −2（解放済みからランダム）を具体的なマップに置き換えるのは呼び手の`NetPlay::hold`。
    fn own_select(&mut self, seat: Seat, role: Role) -> Select;
    /// 2人で揃った値をゲームへ書く。相手のサイドのキャラ・色・初期ライフと、合意したマップ・難易度・シード。場面の切替の前に呼ぶ。
    /// 範囲の外の値が1つでもあれば何も書かずに`Err`（どのフィールドか）を返す。
    fn apply_agreed(&mut self, peer_seat: Seat, agreed: &Agreed) -> Result<(), BadValue>;
    /// 観戦者用。両サイドのSELECTをゲームへ書く（`apply_agreed`は相手のサイドだけ）。範囲の外の値があれば何も書かずに`Err`を返す。
    fn apply_watched(&mut self, p1: &Select, p2: &Select) -> Result<(), BadValue> {
        self.apply_agreed(Seat::P1, &watched_agreed(p1))?;
        self.apply_agreed(Seat::P2, &watched_agreed(p2))
    }
    /// 2人のチャージ型をオプションのコピー`[0x4A7E78]`の`+0xB4`（1P）と`+0xB5`（2P）へ書く。開始のフック（`0x0041AB2B`）の中で呼ぶ。戻り値: 書けたかどうか
    fn write_charge(&mut self, p1: u8, p2: u8) -> bool;
    /// CHECKに載せる値。乱数の状態の下16ビット・抽選回数・1Pのライフ・2Pのライフ。
    fn check_values(&mut self) -> (u16, u32, u8, u8);
    /// 選択の画面の状態。読めなければNone。
    /// 今の場面が1で次の要求が2でないtickにだけ呼ぶ。マップの決定の後はMainMenuが後始末されていることがある。
    fn menu_view(&mut self) -> Option<MenuView> {
        None
    }
    /// MainMenuのフィールド（`[0x4AC8C0]`からのオフセット）へu32を書く。例外を出さない書き方をする。戻り値: 書けたかどうか
    fn write_menu_u32(&mut self, _offset: u32, _value: u32) -> bool {
        false
    }
    /// マップの一覧（`0x4AC8C4`）。止める地点でホストがマップ −2を置き換えるときに読む。
    fn map_list(&mut self) -> [u8; 16] {
        [MAP_LIST_EMPTY; 16]
    }
    /// マップ（`0x4A7EC8`）へ0〜13を書く。再戦の切替のtickに、読み込みスレッドが読む前に呼ぶ。
    fn write_map(&mut self, _map: u8) {}
    /// Match Modeの選択値`0x4A7EA4`を0（人間 対 人間）に戻す。
    fn reset_select_kind(&mut self) {}
    /// キャラ選択でサイド`seat`のカーソルを`cursor`に書いた直後に呼び、立ち絵とサイドの目印も動かす。`v`は書く前に読んだ画面。
    /// カーソルを直に書くとゲームの移動の処理を通らないので、その処理が呼ぶ3つの関数をこちらで呼ぶ（`net_portrait`）。偽物はいつも`Refused`。
    fn follow_portrait(
        &mut self,
        _v: &MenuView,
        _seat: usize,
        _cursor: u32,
        _locked: Locked,
    ) -> Followed {
        Followed::Refused
    }
    /// 選択の画面のカーソルの音を1回鳴らす。ゲームのカーソルの移動（`0x0042474A`）と同じ`0x43E2F0(0x4DC698, 0xC, 0)`を呼ぶ。
    /// 戻り値: 鳴らせたかどうか。関数の先頭のバイト列が違うときと偽物ではfalse
    fn cursor_se(&mut self) -> bool {
        false
    }
    /// 試合の場面の読み込み・一時停止・終わりのメニューの状態。読めなければNone。対戦が終わって戻るときと、観戦者のEscとゲームのポーズの扱いに使う。
    fn play_view(&mut self) -> Option<PlayView> {
        None
    }
    /// マッチ終了時のメニューの状態（`end_pick`用）。試合の毎tickに1回呼ぶので直に読めるフィールドだけを読む。偽物の既定は「出ていない」。
    fn end_view(&mut self) -> end_pick::View {
        end_pick::View::default()
    }
    /// マッチ終了時のメニューの音を1回鳴らす（番号は`th09_addr`の`SE_ID_END_MENU_*`）。戻り値: 鳴らせたかどうか
    fn end_se(&mut self, _se: end_pick::Se) -> bool {
        false
    }
    /// マッチ終了時のメニューの縁取りと文字の色を画面へ渡す。
    fn end_show(&mut self, _show: &end_pick::Show) {}
    /// マッチ終了時のメニューのイベント（サイドの確定・項目の決定）を本ログに書く。確保しない。
    fn end_note(&mut self, _seg: u16, _note: end_pick::Note, _frame: u32) {}
    /// `end_pick`を記録だけの動作にするかどうか（iniの`[debug] end_pick = shadow`）。結果を本ログに書くだけで入力も画面も変えない。
    fn end_shadow(&mut self) -> bool {
        false
    }
}

/// マッチ終了時のメニューを1Pと2Pが別々に選べるようにする処理（`higanr_core::end_pick`）を動かす。delay方式の対戦と観戦者が使う。選択の状態はマッチごとに作り直す。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct EndPickRun {
    pick: EndPick,
    /// 最後に画面へ渡したもの。変わったときだけ渡す。
    shown: end_pick::Show,
    /// マッチに入ってから縁取りをまだ消していないかどうか。
    live: bool,
}

impl EndPickRun {
    pub(crate) fn begin_seg(&mut self) {
        self.pick = EndPick::new();
    }

    /// 1 tick進めて3本をfeedする。1Pと2Pのワードはそのまま渡し、合成だけを`EndPick`の結果に置き換える。
    /// 記録だけの動作なら合成も2人のワードのORのままにし、音も縁取りも出さない。
    pub(crate) fn feed<G: Game>(&mut self, game: &mut G, seg: u16, frame: u32, p1: u16, p2: u16) {
        let out = self.pick.step(game.end_view(), p1, p2, true);
        let shadow = game.end_shadow();
        game.feed(0, p1);
        game.feed(1, p2);
        game.feed(2, if shadow { p1 | p2 } else { out.word2 });
        for n in out.notes(shadow) {
            game.end_note(seg, n, frame);
        }
        if shadow {
            return;
        }
        for se in out.sounds() {
            game.end_se(se);
        }
        if out.show != self.shown {
            game.end_show(&out.show);
            self.shown = out.show;
        }
    }

    pub(crate) fn enter_match(&mut self) {
        self.live = true;
    }

    /// マッチの外に出ていたら縁取りと文字の色を1回だけ消す。
    /// rollbackでは`rollback_play`が画面へ渡すので、この構造体が渡したかどうかによらず消す。
    pub(crate) fn leave<G: Game>(&mut self, game: &mut G, phase: Phase) {
        if self.live && phase != Phase::Lockstep {
            game.end_show(&end_pick::Show::NONE);
            self.shown = end_pick::Show::NONE;
            self.live = false;
        }
    }
}

/// 1Pと2Pのワードをそのままfeedし、合成には2人のワードのORを渡す。
pub(crate) fn feed3<G: Game>(game: &mut G, p1: u16, p2: u16) {
    game.feed(0, p1);
    game.feed(1, p2);
    game.feed(2, p1 | p2);
}

/// 接続する前の選択の画面（7・8・16）で、決定のビットだけを取り除いた入力をゲームへ渡す。ほかの画面では`Local`を返す。
/// キャンセルは通す。決定できないので8より先へは進まず、6へ戻っても害がない。
/// サイドは接続するまで決まらないので1Pの入力ワードとして渡す。キーボードの入力ワードはサイドによらず、台本は1P側を読む。2Pの別の入力機器は読まない。
/// `held`: 前のtickに決定を押していたかどうか / `presses`: 取り除いた押下の数（押し続けは1回）
pub(crate) fn drop_decides<G: Game>(game: &mut G, held: &mut bool, presses: &mut u32) -> Action {
    let (cur, next) = game.scenes();
    // 場面2への切替のtickではMainMenuを読まない（`Game::menu_view`）。
    if cur != SCENE_MENU
        || next == SCENE_MATCH
        || game.menu_view().filter(net_select::in_selection).is_none()
    {
        *held = false;
        return Action::Local;
    }
    let raw = game.local_input(Seat::P1);
    let down = raw & DECIDE_BITS != 0;
    if down && !*held {
        *presses = presses.saturating_add(1);
    }
    *held = down;
    feed3(game, raw & !DECIDE_BITS, 0);
    Action::Menu
}

/// 観戦の記録の1サイド分のSELECTを`Game::apply_agreed`に渡せる形にする。観戦者はホストの値をそのまま書くので食い違いはない。
pub(crate) fn watched_agreed(sel: &Select) -> Agreed {
    Agreed {
        peer: *sel,
        map: sel.map,
        difficulty: sel.difficulty,
        cpu_1p: sel.cpu_1p,
        cpu_2p: sel.cpu_2p,
        background: sel.background,
        rng_seed: sel.rng_seed,
        mismatch: higanr_core::selection::Mismatch::default(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CursorWrite {
    Miss,
    /// 書いた。キャラ選択なら立ち絵も動かした結果が入る（`Game::follow_portrait`）。
    Wrote(Option<Followed>),
}

impl CursorWrite {
    /// 書けなかった・立ち絵を動かした・動かさなかったのどれか1つを数える。
    pub(crate) fn count(self, miss: &mut u32, called: &mut u32, refused: &mut u32) {
        let n = match self {
            CursorWrite::Miss => miss,
            CursorWrite::Wrote(Some(Followed::Called)) => called,
            CursorWrite::Wrote(Some(Followed::Refused)) => refused,
            CursorWrite::Wrote(Some(Followed::Unchanged) | None) => return,
        };
        *n = n.saturating_add(1);
    }
}

/// 押下を入れるtickの計画（`net_select::apply_plan` / `align_plan`）にあるカーソルをゲームへ書く。計画にカーソルがなければ`None`。
/// キャラ選択なら同じtickのうちに立ち絵も動かす。対戦の`NetPlay`と観戦者（`spectate_watch.rs`）が同じ関数を使う。
pub(crate) fn write_plan_cursors<G: Game>(
    game: &mut G,
    v: &MenuView,
    plan: &net_select::ApplyPlan,
) -> Option<CursorWrite> {
    let (off, val) = plan.cursor?;
    Some(write_cursor(
        game,
        v,
        off,
        val,
        plan.portrait,
        Locked::Refuse,
    ))
}

/// MainMenuのフィールド`off`へカーソル`val`を書く。`portrait`があれば同じtickのうちに立ち絵も動かす。
fn write_cursor<G: Game>(
    game: &mut G,
    v: &MenuView,
    off: u32,
    val: u32,
    portrait: Option<(usize, u32)>,
    locked: Locked,
) -> CursorWrite {
    if !game.write_menu_u32(off, val) {
        return CursorWrite::Miss;
    }
    CursorWrite::Wrote(portrait.map(|(seat, cur)| game.follow_portrait(v, seat, cur, locked)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadValue {
    pub field: &'static str,
    pub value: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckSource {
    Game,
    /// 使った (1P, 2P)の列のダイジェスト。ゲームのないpeer_simと照合する検査用。
    InputDigest,
}

pub const LAT_PLAN_MAX: usize = 16;

/// 観戦者へ対戦の状態（`Record::Stats`）を送る間隔。`hud_facts`の呼び出しの数で数える（約1秒）。Rollbackの最大を取る期間（`net_menu::REWIND_WINDOW`）と同じ長さ。
const STATS_EVERY: u32 = higanr_core::net_menu::REWIND_WINDOW as u32;

/// ホストがディレイを切り替える予定（検査用）。`(at, delay)`を`at`の小さい順に並べる。
/// この接続で使ったフレームの数が`at`に達したら、次の入力の取得の前にディレイを`delay`にする。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LatPlan {
    items: [(u64, u8); LAT_PLAN_MAX],
    len: usize,
}

impl LatPlan {
    /// 予定を作る。`at`が前の値以下・ディレイが0〜9の外・`LAT_PLAN_MAX`個を超えるときは`Err`。
    pub fn new(items: &[(u64, u8)]) -> Result<Self, String> {
        if items.len() > LAT_PLAN_MAX {
            return Err(format!(
                "latency の切替の予定は {LAT_PLAN_MAX} 個までです（{} 個）",
                items.len()
            ));
        }
        let mut plan = LatPlan::default();
        let mut prev: Option<u64> = None;
        for (i, &(at, delay)) in items.iter().enumerate() {
            if delay > higanr_core::frame::MAX_DELAY {
                return Err(format!(
                    "latency の切替の delay {delay} は 0〜{} にしてください",
                    higanr_core::frame::MAX_DELAY
                ));
            }
            if prev.is_some_and(|p| at <= p) {
                return Err(format!(
                    "latency の切替のフレームの数 {at} が前の値以下です（小さい順に書いてください）"
                ));
            }
            prev = Some(at);
            if let Some(slot) = plan.items.get_mut(i) {
                *slot = (at, delay);
            }
        }
        plan.len = items.len();
        Ok(plan)
    }

    pub fn get(&self, i: usize) -> Option<(u64, u8)> {
        if i < self.len {
            self.items.get(i).copied()
        } else {
            None
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub check: CheckSource,
    pub wait_budget_us: u32,
    pub lat_plan: LatPlan,
    /// 2人が選択の画面でマップを決めたときだけ止める地点に入るかどうか。本物のゲームはtrue。
    /// 場面2へはタイトルのデモ・リプレイの再生・ストーリーなどでも移る。見分けないと、デモで相手のSELECTを待ち続けてゲームが止まる。
    /// falseは選択の画面を持たない偽のゲームとpeer_simのための形。選択を通らずに場面2へ来ても止める地点に入り、そこで選択のステートマシンを動かす。
    /// 接続する前に決定を取り除く処理（`unconnected_tick`）もtrueのときだけ動く。falseでは接続する前にゲームの場面を読まない。ゲームのないプロセスで読むと例外が出るため。
    /// 既定がfalseなのは、`Config::default()`で作る検査が偽のゲームを使うため。
    pub require_net_selection: bool,
    /// HELLOで相手に伝える、望む同期方式とディレイ（`net_config::NetSettings::mode_wish`）。既定はdelay方式。
    /// 本物の実行でrollbackを望むのは、マッチの経路の入口（`rollback_play_win::arm`）を全部書けたときだけ（`NetSettings::mode_wish_if`）。
    pub mode_wish: ModeWish,
    /// rollbackに決まったときに予測で先へ進める上限（フレーム数）。
    pub rollback_ahead: u8,
    /// rollbackを使えるかどうか。HELLOの +3のbit1で相手に伝える。望むかどうか（`mode_wish`）とは別。
    /// 望まなくても、マッチの経路の入口を全部書けていれば使える（`rollback_play_win::armed`）。
    /// 両者とも使えるペアだけがキャラ選択のCtrl+Tabで同期方式を切り替えられる。
    pub rollback_able: bool,
    /// 接続した後、2人のREADY（type 20）が揃うまで対戦を成立させないかどうか（`higanr_core::match_gate`）。`code_side = game`の実行だけtrue。
    /// 成立するまでは`Unconnected`のままで入力に触らない（`Local`）。falseなら接続したtickに`Selecting`へ移る。
    pub match_gate: bool,
    /// ディレイを選べるようにするかどうか（`higanr_core::delay_pick`）。`code_side = game`で`lat_plan`が空の実行だけtrue。
    /// 接続する前にディレイを選んでいなければ、delay方式では最初のマッチの始まりにホストが推奨値へ切り替える。rollbackでは推奨値に置き換えない。
    /// 数字キーで選んだ値はどちらの同期方式でもマッチの途中から効く（`NetPlay::digit_tick`）。
    pub delay_pick: bool,
    /// フレームの始まりで相手の入力ワードを待つ上限（µs）。0 = 待たない。delay方式の試合中だけ効く（iniの`head_wait`。`HEAD_WAIT_CAP_US`）。
    pub head_wait_cap_us: u32,
    /// どちらをホストにするかを回線で決める仕組み（`higanr_core::host_pick`）の設定。検査が直接使い、`fake_up`で片方の上りを速く見せる。
    /// ゲーム内のメニューからの接続では監視の処理が`LinkSlot::set_host_pick`で設定する。
    /// 両方で設定したときは、ネットワーク種別のフラグは監視の処理の値、`fake_up`はここの値を使う。
    pub host_pick: Option<higanr_core::host_pick::Setup>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            check: CheckSource::Game,
            wait_budget_us: WAIT_BUDGET_US,
            lat_plan: LatPlan::default(),
            require_net_selection: false,
            mode_wish: ModeWish::DELAY,
            rollback_ahead: higanr_core::rollback::DEFAULT_AHEAD,
            rollback_able: true,
            match_gate: false,
            delay_pick: false,
            head_wait_cap_us: 0,
            host_pick: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRec {
    pub seg: u16,
    pub frame: u32,
    pub p1: u16,
    pub p2: u16,
}

/// 使ったフレーム1つの時間（ログ用）。`FrameRec`はpeer_simの記録とそのまま比べるので分けてある。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameTiming {
    pub delay: u8,
    /// 余裕（µs）。相手の入力ワードが前のワードから途切れずに揃ってからこのフレームを使うまで。マッチの始まりの穴埋めと、揃った時刻の記録がないワードはNone。
    pub margin_us: Option<u32>,
    /// 入力の地点で相手の入力ワードを待った時間（µs）。
    pub wait_us: u32,
    /// フレームの始まりで相手の入力ワードを待った時間（µs。`NetPlay::head_wait`）。`wait_us`には入らない。
    pub head_wait_us: u32,
}

/// 待ちが時刻で終わったときの遅れの分布の区切り（µsの上限）。最後の枠はそれ以上。
pub const WAIT_OVER_BOUNDS_US: [u32; 4] = [250, 500, 1_000, 2_000];

/// 相手の入力ワードが揃った時刻を覚えておく数。先に届くのはディレイ（最大9）と1通のワードの数（最大32）までなので、64あれば使う前に上書きされない。
const ARRIVAL_SLOTS: usize = 64;
/// 1回の`pump`で取り出すパケットの上限（IPv4とIPv6のリングの合計）。
/// 取り出す間も受信スレッドが積み続けるので、上限がないとパケットが途切れるまでゲームのスレッドが戻らない。
const PUMP_MAX: usize = 2 * crate::net_ring::RING_SLOTS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Arrival {
    seg: u16,
    frame: u32,
    t_us: u64,
}

const NO_ARRIVAL: Arrival = Arrival {
    seg: 0,
    frame: u32::MAX,
    t_us: 0,
};

/// 試合中に相手へ送る自分の入力ワード。
/// マッチ終了時のメニューと一時停止のメニューの間だけEnterを決定として扱う。試合の操作には足さない。
pub(crate) fn match_local_word(word: u16, v: end_pick::View) -> u16 {
    let w = if v.shown || v.paused {
        enter_as_decide(word)
    } else {
        word
    };
    w & MATCH_SEND_MASK
}

/// 入力の地点の結果。入口のアセンブリへの戻り値は`net_game::entry_return`が決める。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// ネットワークは何もしない。元の飛び先へ進み、ゲーム自身が入力を読む。
    Local,
    /// 3本とも0をfeedした。`poll_all`を呼ばずに戻る。
    Zero,
    /// 試合の1フレームの入力をfeedした。`poll_all`を呼ばずに戻る。
    Played(FrameRec),
    /// 更新せずに描画だけする。戻りアドレスを`0x00431259`にする。
    RenderOnly,
    /// 選択の画面の入力をfeedした。`poll_all`を呼ばずに戻る。
    Menu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadWait {
    /// 待つ条件に当てはまらない（条件は`NetPlay::head_wait`）。
    Off,
    /// 待つ前から相手の入力ワードが届いていた。
    Ready,
    /// 待つ間に届いた（待った時間µs）。
    Arrived(u32),
    /// 上限まで待っても届かなかった（待った時間µs）。残りは入力の地点の待ちに任せる。
    Capped(u32),
    /// 待つ間にネットワークが終わった・相手がマッチを終えた・待つ条件から外れた（待った時間µs）。後の処理は入力の地点（`tend`）がする。
    Ended(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Unconnected,
    Selecting,
    Holding,
    Loading,
    Lockstep,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    HandshakeFailed(handshake::FailReason),
    PeerBye(ByeReason),
    /// 相手から何も届かないまま`liveness::SILENCE_LIMIT_MS`がたった。
    Dead,
    /// CHECKが合わなかった。BYE(ズレ検出)を送る。
    Desync {
        local: Check,
        remote: Check,
    },
    Closed(ByeReason),
    /// 相手のSELECTに範囲の外の値があった。1つも書かずにBYE(取消)を送る。
    BadSelect(BadValue),
    /// 届いた押下を`MENU_HOLD_LIMIT`フレームたっても入れられなかった。2人の画面が食い違っているのでBYE(取消)を送る。
    MenuStuck(Step),
    /// 接続したが対戦が成立しないまま閉じた（`Config::match_gate`）。成立した後のBYE(取消)は`PeerBye`になる。
    Unmatched(NoMatch),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    pub ticks: u64,
    pub played: u64,
    pub zero_ticks: u64,
    /// 試合中に更新できず描画だけにしたフレームの数。
    pub stalls: u64,
    /// `stalls`の内訳。5つの和が`stalls`になる。
    /// 順に、時刻合わせ・予測の上限・場面の境目・ほか（ここまでrollback）・相手の入力ワードが予算までに揃わなかった（delay方式）。
    /// `rollback::Stats`の待ちの数は1フレームに何度も数えるのでフレームの数としては使えない。
    pub stalls_sync: u64,
    pub stalls_ahead: u64,
    pub stalls_boundary: u64,
    pub stalls_other: u64,
    pub stalls_peer: u64,
    pub max_stall_run: u32,
    pub hold_frames: u64,
    pub local_reads: u64,
    pub segs_started: u32,
    pub wakes: u64,
    pub charge_write_failures: u32,
    pub menu_frames: u64,
    pub menu_applied: u32,
    pub menu_held: u64,
    /// 決定を入れるtickにカーソルを合わせられなかった数。MainMenuに書けない・マップの一覧にない値など。
    pub menu_align_miss: u32,
    pub menu_lost: u32,
    pub menu_retries: u32,
    /// キャラ選択でカーソルを書いたときに立ち絵も動かした回数と、動かせなかった回数。カーソルが前と同じなら数えない。
    /// 動かせないのは、関数の署名が合わない・手元で未解放・MainMenuの部品がないなどのとき（`net_portrait`）。
    pub menu_portrait_called: u32,
    pub menu_portrait_refused: u32,
    /// キャラ選択で相手のサイドのカーソルを相手の位置へ書いた回数。続く2つは、そのときカーソルの音を鳴らせた回数と鳴らせなかった回数。
    pub menu_peer_writes: u32,
    pub menu_cursor_se: u32,
    pub menu_cursor_se_failed: u32,
    /// 選択の画面で相手の入力ワードに「ランダム」（Ctrl）があったtickの数。キャラ選択ではゲームの相手のサイドへ渡す前に取り除く。
    pub menu_peer_random: u32,
    /// 接続する前の選択の画面（7・8・16）で取り除いた決定の押下の数（`unconnected_tick`）。
    pub menu_pre_link_decides: u32,
    /// 2人の選択が揃った回数。続く3つはそのうちマップ・難易度・オプションのダイジェストが2人で食い違った回数で、1回の合意で複数数えることもある。
    /// マップと難易度はホストの値を使って続ける。ダイジェストは記録するだけ。
    pub selects_agreed: u32,
    pub select_diff_map: u32,
    pub select_diff_difficulty: u32,
    pub select_diff_digest: u32,
    /// `lat_plan`の切替を要求した数・前の切替が済まず次へ回した数・断られた数。
    pub lat_requested: u32,
    pub lat_busy: u32,
    pub lat_refused: u32,
    pub switches: u32,
    /// マッチの始まりのディレイ（推奨値か接続する前に決めた値）をセッションへ渡した回数と、そのうち今の値と同じで何もしなかった数。
    pub delay_presses: u32,
    pub delay_presses_unchanged: u32,
    /// 数字キーの押下をセッションへ渡した回数と、そのうち今の値・autoのフラグと同じで何もしなかった数。
    pub digit_presses: u32,
    pub digit_unchanged: u32,
    /// `tab_presses`: Ctrl+Tabの押下の数。キャラ選択でなくても数える
    /// `tab_ignored`: そのうち効かなかった数。画面8でない・両者ともrollbackを使えるペアでない・ほかの押下と同じtick
    /// `format_asked`: 同期方式の切替を求めた数。ホストは自分の押下、ゲストは要求を作った回数。押し直しは数えない
    pub tab_presses: u32,
    pub tab_ignored: u32,
    pub format_asked: u32,
    /// 同期方式の切替のSTEPの数。順に、適用した数（ホストもゲストも数える）・断った数（手順の外）・valueを読めなかった数。
    pub format_steps: u32,
    pub format_refused: u32,
    pub format_bad: u32,
    pub margin_unknown: u64,
    /// 待ちが時刻で終わった回数と、その遅れの分布（`WAIT_OVER_BOUNDS_US`の枠ごと）・最大（µs）。
    pub wait_timeouts: u64,
    pub wait_over_hist: [u64; 5],
    pub wait_over_max_us: u32,
    /// フレームの始まりで待った回数・待った時間の合計（µs）・上限（`Config::head_wait_cap_us`）に当たった回数。待たずに済んだtickは数えない。
    pub head_waits: u64,
    pub head_wait_us_total: u64,
    pub head_wait_caps: u64,
    pub hs_restarts: u32,
    pub hs_restart_last: Option<(FailReason, Restart)>,
    /// ネットワークの選択の合意なしに場面2へ移ったので、止める地点へ入らずに`Local`を返したtickの数（タイトルのデモ・リプレイの再生など）。
    pub local_scene2: u32,
    /// rollbackの試合を内部の食い違いでやめた回数（理由は`RbAbort`）。
    pub rb_aborts: u32,
    /// 同期ズレでマッチを止めていたtickの数と、止めたときの`played`。
    pub stop_ticks: u64,
    pub stop_played: u64,
    /// 相手を待つ知らせの間にEscの長押しで閉じた回数と、待ちが`peer_wait::LIMIT_MS`続いて閉じた回数。止める地点の待ちも含む。
    pub peer_wait_esc: u32,
    pub peer_wait_cuts: u32,
}

impl Stats {
    /// `stalls`の内訳の和（検査用。`stalls`と一致する）。
    #[cfg(test)]
    pub(crate) fn stalls_split_sum(&self) -> u64 {
        self.stalls_sync
            + self.stalls_ahead
            + self.stalls_boundary
            + self.stalls_other
            + self.stalls_peer
    }
}

/// 試合の最中の同期ズレ（CHECKの食い違い）でマッチを止めているかどうか。ゲームは決定的なので、1回でも食い違えば本物のズレになる。
/// ネットワークを閉じた後もマッチは動かさない。描画だけのフレームで画面を保ち、利用者に知らせて（`Conn::Desynced`）Escを待つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// 止めていない。
    None,
    /// 止めている。`esc_armed`: 止めてからEscが離れているのを見たかどうか。押したまま止まったときにすぐ戻らないため
    Held { esc_armed: bool },
    /// Escで止めるのをやめた。この後は`Local`を返す。
    Released,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepRec {
    pub step: Step,
    pub own: bool,
}

/// 両者のゲームに入れた押下の記録。残るのは新しい`STEP_LOG_LEN`個。ゲームのスレッドで確保しないように固定長にした。
#[derive(Debug, Clone, Copy)]
pub struct StepLog {
    recs: [Option<StepRec>; STEP_LOG_LEN],
    pub count: u32,
}

impl StepLog {
    pub(crate) const fn new() -> Self {
        StepLog {
            recs: [None; STEP_LOG_LEN],
            count: 0,
        }
    }

    pub(crate) fn push(&mut self, r: StepRec) {
        if let Some(slot) = self.recs.get_mut(self.count as usize % STEP_LOG_LEN) {
            *slot = Some(r);
        }
        self.count = self.count.saturating_add(1);
    }

    pub fn iter(&self) -> impl Iterator<Item = StepRec> + '_ {
        let n = self.count as usize;
        let first = n.saturating_sub(STEP_LOG_LEN);
        (first..n).filter_map(move |i| self.recs.get(i % STEP_LOG_LEN).copied().flatten())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Decisions {
    difficulty: Option<u8>,
    map_item: Option<u8>,
}

/// 入力の地点の処理の本体。接続ごとに1つ作り、ゲームのスレッドだけが使う。
pub struct NetPlay {
    link: Link,
    /// 今のセッションを作った時刻と、接続を最初に見た時刻（どちらも`Net::now_us`のms）。前者はセッションを作り直すたびに書き直す。
    link_started_ms: u32,
    connected_ms: Option<u32>,
    /// ネットワークが終わったのを`tend`が最初に見た時刻（ms）。後始末までの待ち（`RELINK_GRACE_MS`）をここから数える。
    ended_seen_ms: Option<u32>,
    cfg: Config,
    phase: Phase,
    end: Option<End>,
    seg_started: bool,
    /// マッチ終了時のメニューの選択。使うのはdelay方式の試合だけ。
    end_pick: EndPickRun,
    sel_entered: bool,
    sel_left: bool,
    own_charge: u8,
    peer_charge: u8,
    held_local: Option<u16>,
    peer_finished: bool,
    /// このtickに「リプレイを保存して終了」で閉じたかどうか。呼び手が同じtickに`take_save_quit`で1回だけ取り出す。
    save_quit: bool,
    /// 「リプレイを保存して終了」で試合の場面を出たかどうか。`save_quit`と違い取り出されても残る。「妖怪 対 妖怪」へ戻さないために使う。
    left_by_save_quit: bool,
    /// 対戦が成立した後に終わり、まだ`take_lost`が理由を渡していないかどうか。
    lost_pending: bool,
    digest: u64,
    /// 観戦者との照合に使う入力の列のダイジェスト。マッチのframe 0から作る。
    spec_digest: u64,
    stall_run: u32,
    stats: Stats,
    menu_net: bool,
    menu_prev: u16,
    pre_link_decide_held: bool,
    decisions: Decisions,
    map_decided: bool,
    /// 今のマッチのマップを「解放済みからランダム」で決めたかどうか。trueなら再戦のたびに選び直す。
    random_map: bool,
    menu_hold_run: u32,
    menu_retry: Option<(Press, u32)>,
    steps: StepLog,
    spec_steps: SpecSteps,
    /// 再戦で観戦者へ選択の記録を送り直すかどうか。いつもtrue。送り直さない古いホストを検査で再現するときだけfalseにする。
    spec_rematch: bool,
    own_select: Option<Select>,
    agreed: Option<Agreed>,
    lat_next: usize,
    arrivals: [Arrival; ARRIVAL_SLOTS],
    timing: FrameTiming,
    /// 最後にフレームの始まりで待ったtick（`Stats::ticks`）。ゲーム自身の時計に任せるときは1フレームに何度も始まりを通るので、同じtickでは2度待たない。
    head_wait_tick: u64,
    /// フレームの始まりで待った時間（µs）。始まりは`tend`より前に来るので、次の`dispatch`が`tick_head_wait_us`へ移してそのtickの分にする。
    head_wait_pending_us: u32,
    tick_head_wait_us: u32,
    code: Option<Arc<LinkSlot>>,
    code_state: CodeState,
    pong_installed: bool,
    pong_enabled: bool,
    /// 観戦者へ送る記録のリングバッファ。iniの`[spectate] enable = 1`のときだけある。ゲームのスレッドは書くだけで、観戦者への送信は受信スレッドがする。
    spec: Option<Arc<SpectateRing>>,
    /// 観戦者へ配信するのをマッチのホストのときだけにするかどうか。ゲーム内のメニューからの接続でtrue（`set_spectate_for_host`）。
    /// trueなら、接続したtickに自分がゲストか2人とも許可していないと分かればリングバッファを`spec_parked`へ移して書かない。
    /// falseの実行（iniの`[spectate]`）はホストでもゲストでも書く。
    spec_host_only: bool,
    /// 使わなくなったリングバッファの置き場。受信スレッドの送信側と共有している。ゲームのスレッドで大きい配列を解放しないように`NetPlay`が終わるまで持っておく。
    spec_parked: Option<Arc<SpectateRing>>,
    /// マッチを出た回数（`leave_seg`がセッションの`begin_seg`と同時に数える）と、そのうち`PlayState`が処理した回数。
    /// 差があれば次の走査のフックで`PlayState`が状態のコピーとアドレスの表を捨てる。
    rb_epoch: u32,
    rb_seen: u32,
    /// この`NetPlay`で`PlayState::begin_conn`を済ませたかどうか。
    /// `PlayState`は静的で前の接続の状態が残る。`rb_epoch`は接続ごとに0から数えるので、その差では新しい接続だと分からない。
    rb_bound: bool,
    /// 最後に`pacing::glide()`へ渡した時刻合わせの寄せ幅（ppm。検査用）。`glide()`の値はスレッドごとなので、偽のゲームのスレッドが書いた値を検査のスレッドから読めない。
    rb_glide_last: i32,
    rb_abort_first: Option<(RbAbort, u64)>,
    stop: Stop,
    ui_resim_seen: u32,
    stats_tick: u32,
    stats_rewind: RewindWindow,
    pick: Option<DelayPick>,
    digits: DigitEdge,
    tab_edge: bool,
    /// 今の選択の画面の番号。`menu_tick`が書く。選択の外のtickは0。
    /// 左下の行と名前の帯をキャラ選択（8）とマップ（16）でだけ出すのに使う（`hud_facts`）。画面6・7では出さない。
    hud_screen: u8,
    /// 止める地点で相手のSELECTを待っているフレームの数。
    hold_run: u32,
    wait: PeerWait,
    /// 最後に`peer_wait_tick`が見たtick（`Stats::ticks`）。
    wait_tick: u64,
    #[cfg(test)]
    sent_checks: Vec<Check>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CodeState {
    pub seen_gen: u32,
    pub links: u32,
    /// 今のセッションの設定のsession。接続した後に後始末したら使用済みのコードとして記録し、次の接続で同じコードを貼られても読まない。
    pub session: u32,
    pub dropped_before_link: u64,
    notified_connected: bool,
    notified_done: bool,
}

fn ms(us: u64) -> u32 {
    (us / 1_000) as u32
}

fn value_mode(v: u8) -> Mode {
    if v & 1 != 0 {
        Mode::Rollback
    } else {
        Mode::Delay
    }
}

impl NetPlay {
    /// 接続を始める。CHECKにゲームの値を使うならframe 0の抽選回数は比べない（`CheckRule`）。
    pub fn new<N: Net>(link_cfg: link::Config, cfg: Config, net: &mut N) -> Self {
        let now = ms(net.now_us());
        Self::with_link(Self::build_link(link_cfg, &cfg, None, None, now), cfg, now)
    }

    /// 接続コードで接続する形。監視の処理が`LinkSlot`に設定を登録するまでセッションを作らず、届いたパケットは捨てる。
    /// 登録された次のtickの始まりにセッションを作り、すぐHELLOを送り始める。
    pub fn with_code_slot<N: Net>(slot: Arc<LinkSlot>, cfg: Config, net: &mut N) -> Self {
        let now = ms(net.now_us());
        // 本物のセッションを作るまでの仮のセッション。候補が空なので何も送らず何も受けない。`pump`もこれを動かさない（`code_tick`）。
        let placeholder = link::Config {
            handshake: handshake::Config {
                session_id: 0,
                role_nonce: 0,
                latency: 0,
                name: handshake::Name::new(""),
                host_seat: Seat::P1,
            },
            secret: Secret([0; 16]),
            peers: Candidates::EMPTY,
            // 何も送らないので種は使われない。ゲームのスレッドでOSの乱数を生成しないように固定値にする。
            key_seed: higanr_core::seal::KeySeed([0; 32]),
        };
        let mut np = Self::with_link(Link::new(placeholder, now), cfg, now);
        np.code = Some(slot);
        np
    }

    fn build_link(
        link_cfg: link::Config,
        cfg: &Config,
        wish: Option<ModeWish>,
        seat: Option<SeatAsk>,
        now: u32,
    ) -> Link {
        let mut link = Link::new(link_cfg, now);
        link.set_mode(wish.unwrap_or(cfg.mode_wish), cfg.rollback_ahead);
        link.set_can_rollback(cfg.rollback_able);
        // 画面で選んだサイドの希望と、ルームに先にいたかどうか。なければiniの`host_seat`を希望として伝える。
        if let Some(a) = seat {
            link.set_seat_ask(a);
        }
        link.set_retry_window(HANDSHAKE_RETRY_MS);
        link.set_match_gate(cfg.match_gate);
        link.set_host_pick(cfg.host_pick);
        link.set_check_rule(match cfg.check {
            CheckSource::Game => CheckRule::SkipCountAtFrame0,
            CheckSource::InputDigest => CheckRule::All,
        });
        link
    }

    fn with_link(link: Link, cfg: Config, now: u32) -> Self {
        NetPlay {
            link,
            link_started_ms: now,
            connected_ms: None,
            ended_seen_ms: None,
            cfg,
            phase: Phase::Unconnected,
            end: None,
            seg_started: false,
            end_pick: EndPickRun::default(),
            sel_entered: false,
            sel_left: false,
            own_charge: 0,
            peer_charge: 0,
            held_local: None,
            peer_finished: false,
            save_quit: false,
            left_by_save_quit: false,
            lost_pending: false,
            digest: INPUT_DIGEST_INIT,
            spec_digest: INPUT_DIGEST_INIT,
            stall_run: 0,
            stats: Stats::default(),
            menu_net: false,
            menu_prev: 0,
            pre_link_decide_held: false,
            decisions: Decisions::default(),
            map_decided: false,
            random_map: false,
            menu_hold_run: 0,
            menu_retry: None,
            steps: StepLog::new(),
            spec_steps: SpecSteps::new(),
            spec_rematch: true,
            own_select: None,
            agreed: None,
            lat_next: 0,
            arrivals: [NO_ARRIVAL; ARRIVAL_SLOTS],
            timing: FrameTiming::default(),
            head_wait_tick: u64::MAX,
            head_wait_pending_us: 0,
            tick_head_wait_us: 0,
            code: None,
            code_state: CodeState::default(),
            pong_installed: false,
            pong_enabled: false,
            spec: None,
            spec_host_only: false,
            spec_parked: None,
            rb_epoch: 0,
            rb_seen: 0,
            rb_bound: false,
            rb_glide_last: 0,
            rb_abort_first: None,
            stop: Stop::None,
            ui_resim_seen: 0,
            stats_tick: 0,
            stats_rewind: RewindWindow::new(),
            pick: None,
            digits: DigitEdge::new(),
            tab_edge: false,
            hud_screen: 0,
            hold_run: 0,
            wait: PeerWait::default(),
            wait_tick: u64::MAX,
            #[cfg(test)]
            sent_checks: Vec::new(),
        }
    }

    pub fn set_spectate(&mut self, ring: Arc<SpectateRing>) {
        self.spec = Some(ring);
    }

    /// 観戦者へ送る記録のリングバッファを、マッチのホストのときだけ書く形で設定する。ゲーム内のメニューからの接続で使う。リングバッファは接続ごとに新しく作る。
    /// ゲストだと分かるか2人とも観戦を許可していないと分かれば、接続したtickに`tend`が外す。配信するスレッドも、監視の処理がマッチのホストのときだけ始める。
    pub fn set_spectate_for_host(&mut self, ring: Arc<SpectateRing>) {
        self.spec = Some(ring);
        self.spec_host_only = true;
    }

    #[cfg(test)]
    pub fn has_spectate(&self) -> bool {
        self.spec.is_some()
    }

    /// 観戦者へ送る記録を1つリングバッファへ書く。ゲームのスレッドで呼ぶので確保も待ちもしない。あふれた記録はリングバッファが捨てて数え、対戦は止めない。
    /// `&self`でなくフィールドを受け取るのは、`connected_mut`で借用している間にも呼ぶため。
    fn spec_to(spec: &Option<Arc<SpectateRing>>, rec: Record) {
        if let Some(r) = spec {
            r.push(rec);
        }
    }

    /// 観戦者へマッチの始まり（`Seg`）と2人の名前（1P → 2P）を送る。途中から入った観戦者もマッチの始まりから受けるので毎マッチ送る。
    fn spec_seg(spec: &Option<Arc<SpectateRing>>, seg: u16, est: &handshake::Established) {
        if spec.is_none() {
            return;
        }
        for rec in higanr_core::spectate::seg_head(seg, est) {
            Self::spec_to(spec, rec);
        }
    }

    /// 観戦者との照合に使うダイジェストに、使った (1P, 2P)を足す。マッチのframe 0で最初から作り直す。
    fn spec_digest_push(
        spec: &Option<Arc<SpectateRing>>,
        d: &mut u64,
        frame: u32,
        p1: u16,
        p2: u16,
    ) {
        if spec.is_none() {
            return;
        }
        if frame == 0 {
            *d = INPUT_DIGEST_INIT;
        }
        *d = input_digest_push(*d, p1, p2);
    }

    /// 観戦者が自分のゲームと照合するための記録を送る。`is_watch_check_frame`のframeだけ（約1秒に1回）。`chk`は確定した状態の値。
    /// ゲームの値を使うときは対戦のCHECKと同じ。ダイジェストを使うときは、途中から入った観戦者も作れるようにマッチごとのダイジェストにする。
    fn spec_check(
        spec: &Option<Arc<SpectateRing>>,
        source: CheckSource,
        chk: &Check,
        spec_digest: u64,
    ) {
        if spec.is_none() || !is_watch_check_frame(chk.frame) {
            return;
        }
        let rec = match source {
            CheckSource::Game => Record::check(CheckKind::Game, chk),
            CheckSource::InputDigest => Record::check(
                CheckKind::InputDigest,
                &check_from_input_digest(chk.seg, chk.frame, spec_digest),
            ),
        };
        Self::spec_to(spec, rec);
    }

    /// 選択が揃った回数とフィールドごとの食い違いを数える。1回の合意につき1回だけ呼ぶ。
    fn count_agreed(&mut self, a: &Agreed) {
        let s = &mut self.stats;
        s.selects_agreed = s.selects_agreed.saturating_add(1);
        for (differs, n) in [
            (a.mismatch.map, &mut s.select_diff_map),
            (a.mismatch.difficulty, &mut s.select_diff_difficulty),
            (a.mismatch.option_digest, &mut s.select_diff_digest),
        ] {
            *n = n.saturating_add(u32::from(differs));
        }
    }

    /// 揃ったSELECTの結果を1P → 2Pの順で観戦者へ送る（`spectate::select_records`）。
    fn spec_selects(
        spec: &Option<Arc<SpectateRing>>,
        own_seat: Seat,
        own: Option<Select>,
        a: &Agreed,
    ) {
        let Some(own) = own else {
            return;
        };
        for r in higanr_core::spectate::select_records(own_seat, own, a) {
            Self::spec_to(spec, r);
        }
    }

    /// ネットワークが終わった理由を観戦者へ送る`Record::End`のreasonにする。接続できなかったときは観戦者へ送る記録がないのでNone。
    fn spec_end_reason(end: &End) -> Option<ByeReason> {
        match end {
            End::HandshakeFailed(_) => None,
            End::PeerBye(r) | End::Closed(r) => Some(*r),
            End::Dead => Some(ByeReason::Disconnected),
            End::Desync { .. } => Some(ByeReason::Desync),
            End::BadSelect(_) | End::MenuStuck(_) | End::Unmatched(_) => Some(ByeReason::Cancelled),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn code_state(&self) -> CodeState {
        self.code_state
    }

    pub fn head_wait_cap_us(&self) -> u32 {
        self.cfg.head_wait_cap_us
    }

    pub fn last_timing(&self) -> FrameTiming {
        self.timing
    }

    pub fn step_log(&self) -> &StepLog {
        &self.steps
    }

    pub fn selects(&self) -> (Option<Select>, Option<Agreed>) {
        (self.own_select, self.agreed)
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn end(&self) -> Option<End> {
        self.end
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// 相手のコードから読んだネットワーク種別のフラグ。コードを読む前と、接続コードを使わない実行では`None`。確保しない。
    pub fn peer_nat(&self) -> Option<NatMark> {
        self.code.as_deref().and_then(LinkSlot::peer_nat)
    }

    /// 接続の手順を作り直した回数と直前の1回（`Link::restarts`）。左上の「つながらない」の2行が毎tick読むので`Stats`をコピーせずこれだけ返す。
    /// 相手の候補が空なら0回を返す。取りやめた後のセッションには候補がなく、10秒ごとに作り直されても接続の時間切れではないため。
    pub fn restarts(&self) -> higanr_core::link::Restarts {
        if self.link.peer_candidate_counts().iter().all(|&n| n == 0) {
            return higanr_core::link::Restarts::default();
        }
        self.link.restarts()
    }

    /// このtickに「リプレイを保存して終了」で接続を終えたかどうか。1回だけtrueを返す。
    /// 呼び手は、リプレイを自動保存していればゲームの保存の画面を飛ばす（`higanr_core::save_skip`）。観戦者は`WatchPlay::take_save_quit`を使う。
    pub fn take_save_quit(&mut self) -> bool {
        core::mem::take(&mut self.save_quit)
    }

    /// 対戦が成立した後にネットワークが終わったら「妖怪 対 妖怪」へ戻す理由を1回だけ返す（`net_ui::NetUi::on_lost`）。
    /// 次の終わり方では戻さないので`None`:
    /// - 同期ズレ: 試合を止めてEscを待つ
    /// - 「リプレイを保存して終了」: タイトルへ戻る
    /// - 自分から送ったBYE(終了): 台本の終わり
    ///
    /// 確認の枠で抜けたときのBYE(取消)は呼び手が見分ける。ゲームが自分で画面6へ戻るため。
    pub fn take_lost(&mut self) -> Option<Why> {
        if !core::mem::take(&mut self.lost_pending)
            || self.left_by_save_quit
            || self.stop != Stop::None
        {
            return None;
        }
        match self.end? {
            End::PeerBye(ByeReason::Finished | ByeReason::Cancelled) => Some(Why::PeerLeft),
            End::Closed(ByeReason::Cancelled) if self.stats.peer_wait_esc > 0 => Some(Why::SelfCut),
            End::PeerBye(ByeReason::Disconnected)
            | End::Closed(ByeReason::Disconnected | ByeReason::Cancelled)
            | End::Dead
            | End::MenuStuck(_)
            | End::BadSelect(_) => Some(Why::Lost),
            End::PeerBye(ByeReason::Desync)
            | End::Desync { .. }
            | End::Closed(ByeReason::Finished | ByeReason::Desync)
            | End::HandshakeFailed(_)
            | End::Unmatched(_) => None,
        }
    }

    /// 検査用。「リプレイを保存して終了」で閉じたtickと同じフラグだけを設定する。
    #[cfg(test)]
    pub fn set_save_quit(&mut self) {
        self.save_quit = true;
    }

    /// 自分から接続を終える。終わり方は最初の1回で決まる。BYEは次のtickの`poll`が送る。マッチの中なら、その後は自分の入力で続く。
    pub fn close(&mut self, reason: ByeReason) {
        if let Some(c) = self.link.connected_mut() {
            c.close(reason);
        }
        self.finish(End::Closed(reason));
    }

    /// 検査用。`tend`と`dispatch`を続けて呼ぶ。本物の経路は`net_ui::net_input`。
    #[cfg(test)]
    pub fn on_input<G: Game, N: Net>(&mut self, game: &mut G, net: &mut N) -> Action {
        self.tend(net);
        self.dispatch(game, net)
    }

    /// ネットワークの定期処理。入力の地点のtickの始まりに1回だけ呼ぶ。ゲームの入力と場面には触れずfeedもしない。
    /// - 届いたパケットをセッションへ渡して`poll`する
    /// - ネットワークが終わっていないかを見る
    /// - 受信スレッドがPONGを返してよいかを切り替える
    /// - 接続と成立を見て`Unconnected`から`Selecting`へ移る
    ///
    /// ゲーム内のメニューが入力を占有して`dispatch`を呼ばないtickにも呼ぶ。止めるとセッションが作られず接続できない。
    pub fn tend<N: Net>(&mut self, net: &mut N) {
        self.stats.ticks = self.stats.ticks.saturating_add(1);
        self.pump(net);
        // 同じtickの`ui_conn`が`LinkSlot::watch_off`を読むので、先に監視の処理へ知らせる。
        if self.phase != Phase::Ended
            && let (Some(slot), Some(c)) = (self.code.as_deref(), self.link.connected())
        {
            notify_code_connected(slot, &mut self.code_state, c);
        }
        self.watch_end();
        self.sync_pong(net);
        if self.phase == Phase::Ended && self.ended_seen_ms.is_none() {
            self.ended_seen_ms = Some(ms(net.now_us()));
        }
        if self.phase == Phase::Unconnected
            && let Some(c) = self.link.connected()
        {
            // 対戦の成立ではなく接続した時刻。試験のまとめの「繋がるまで」と`Conn::Finished`の判断に使う。
            if self.connected_ms.is_none() {
                self.connected_ms = Some(ms(net.now_us()));
                net.link_up();
                // ゲストは観戦者へ配信しない。2人とも観戦を許可していなければホストも配信しない。
                // `Seg`を積む前に外すのでリングバッファには何も入らない。
                if self.spec_host_only && (c.role() == Role::Guest || !c.established().may_list) {
                    self.spec_parked = self.spec.take();
                }
            }
            if c.matched() {
                // ここから選択の同期・試合・CHECKに入れる。ゲートのないセッションは接続したtickに成立している。
                self.phase = Phase::Selecting;
                // 観戦者へ最初のマッチの始まりを送る。
                let seg = c.lockstep().seg();
                Self::spec_seg(&self.spec, seg, &c.established());
            } else if let Some(why) = c.match_gate().and_then(|g| g.closed()) {
                // 成立しないまま時間切れになったか相手にゲートがない。BYE(取消)はセッションが同じ`poll`で送っている（`link::Connected::poll_gate`）。
                self.finish(End::Unmatched(why));
            }
        }
        self.ensure_pick();
    }

    /// フレームの始まり（自分の入力を読む前）で、このtickに使う相手の入力ワードを待つ。delay方式の試合だけ。理由と上限は`HEAD_WAIT_CAP_US`。
    /// 呼ぶのは`pacing_win::pace_head`。このツールが待つときはフレームを始める直前、ゲーム自身の時計に任せるときはゲームがその回にフレームを始める見込みのとき。
    ///
    /// 次の全部が成り立つときだけ待つ。外れれば`Off`を返す:
    /// - `Config::head_wait_cap_us`が0でない
    /// - 試合中で、rollbackでない
    /// - 今のディレイが1以上で、0への切替も控えていない。0では相手も始まりで待った後に入力を取るので、両者が上限まで止まる
    /// - 直前のtickが描画だけのフレームでない。入力の地点で予算まで待った後なので、止まった相手にさらに待ちを足さない
    /// - 相手がマッチを終えていない
    /// - このtickでまだ待っていない。ゲーム自身の時計に任せるときは1フレームに何度も呼ばれる
    ///
    /// 待ち方は入力の地点と同じ。最大`RESEND_MS`ずつ待ち、受信で起きるたびに届いたものをセッションへ渡して再送の期限を見る。
    /// 待っても使う入力の列は変わらない。
    pub fn head_wait<N: Net>(&mut self, net: &mut N) -> HeadWait {
        let cap = self.cfg.head_wait_cap_us;
        if cap == 0
            || self.phase != Phase::Lockstep
            || self.stall_run != 0
            || self.peer_finished
            || self.head_wait_tick == self.stats.ticks
        {
            return HeadWait::Off;
        }
        match self.head_wait_state() {
            None => return HeadWait::Off,
            Some(true) => return HeadWait::Ready,
            Some(false) => {}
        }
        self.pump(net);
        self.watch_end();
        if self.phase != Phase::Lockstep || self.peer_finished {
            return HeadWait::Ended(0);
        }
        // 届いたパケットで条件が変わることがある（ディレイ0への切替が届いたなど）ので見直す。
        match self.head_wait_state() {
            None => return HeadWait::Off,
            Some(true) => return HeadWait::Ready,
            Some(false) => {}
        }
        let start = net.now_us();
        let deadline = start.saturating_add(u64::from(cap));
        let mut now = start;
        let end = loop {
            if now >= deadline {
                break HeadWait::Capped(0);
            }
            let left = (deadline - now).min(u64::from(lockstep::RESEND_MS) * 1_000);
            net.wait(left as u32);
            self.pump(net);
            self.watch_end();
            now = net.now_us();
            if self.phase != Phase::Lockstep || self.peer_finished {
                break HeadWait::Ended(0);
            }
            match self.head_wait_state() {
                Some(true) => break HeadWait::Arrived(0),
                Some(false) => {}
                None => break HeadWait::Ended(0),
            }
            if let Some(c) = self.link.connected_mut() {
                c.resend_if_due(ms(now), net);
            }
        };
        let waited = now.saturating_sub(start).min(u64::from(u32::MAX)) as u32;
        self.head_wait_tick = self.stats.ticks;
        self.head_wait_pending_us = waited;
        self.stats.head_waits = self.stats.head_waits.saturating_add(1);
        self.stats.head_wait_us_total = self
            .stats
            .head_wait_us_total
            .saturating_add(u64::from(waited));
        match end {
            HeadWait::Capped(_) => {
                self.stats.head_wait_caps = self.stats.head_wait_caps.saturating_add(1);
                HeadWait::Capped(waited)
            }
            HeadWait::Arrived(_) => HeadWait::Arrived(waited),
            _ => HeadWait::Ended(waited),
        }
    }

    /// フレームの始まりで待つ条件のうちセッションの側を見る。
    /// - `None`: 待たない（接続していない・rollback・ディレイが0か0への切替がある）
    /// - `Some(true)`: 相手の入力ワードはもう届いている
    /// - `Some(false)`: まだ届いていない
    fn head_wait_state(&self) -> Option<bool> {
        let c = self.link.connected()?;
        if c.rollback().is_some() {
            return None;
        }
        let ls = c.lockstep();
        if ls.delay() == 0 || ls.pending_switch().is_some_and(|sw| sw.delay == 0) {
            return None;
        }
        Some(ls.remote_ready())
    }

    /// 接続していて`DelayPick`をまだ持っていなければ作る（`Config::delay_pick`がtrueで`lat_plan`が空のときだけ）。
    /// ホストかゲストかと同期方式はAGREEで決まっているので接続ごとに1つ。
    fn ensure_pick(&mut self) {
        if self.pick.is_some() || !self.cfg.delay_pick || !self.cfg.lat_plan.is_empty() {
            return;
        }
        if let Some(c) = self.link.connected() {
            let mut p = DelayPick::new(c.role() == Role::Host, c.mode());
            p.set_start(self.code.as_deref().and_then(LinkSlot::start));
            self.pick = Some(p);
        }
    }

    pub fn dispatch<G: Game, N: Net>(&mut self, game: &mut G, net: &mut N) -> Action {
        self.tick_head_wait_us = core::mem::take(&mut self.head_wait_pending_us);
        // 数字キーはマッチの外（選択・読み込みの間）ではここで毎tick読む。マッチの間は入力の取得のときに読む。
        // 押した値は次のマッチの始まりのディレイになる。ホストは始まりのディレイを直に変え、ゲストはホストへ要求する。
        // ゲストの要求の期限は取得の数で数えるので、選択の間に捨てられることはない（`Rollback::press_delay`）。
        if matches!(
            self.phase,
            Phase::Selecting | Phase::Holding | Phase::Loading
        ) {
            self.digit_tick(game);
        }
        let action = match self.phase {
            Phase::Unconnected => self.unconnected_tick(game),
            // ネットワークが終わった後は、人が画面から出られるように自分の入力で動かす。
            // ただし試合の最中の同期ズレで止めている間はEscまで描画だけにする（`ended_tick`）。
            Phase::Ended => self.ended_tick(game),
            Phase::Selecting => {
                self.hud_screen = 0;
                let (cur, next) = game.scenes();
                if cur == SCENE_MENU && next == SCENE_MATCH {
                    if self.cfg.require_net_selection && !self.map_decided {
                        // 2人でマップを決めていないのに場面2へ移るのはネット対戦ではない（`Config::require_net_selection`）。MainMenuは読まない。
                        self.stats.local_scene2 = self.stats.local_scene2.saturating_add(1);
                        Action::Local
                    } else {
                        self.phase = Phase::Holding;
                        self.hold_run = 0;
                        self.hold(game, net)
                    }
                } else if cur == SCENE_MENU {
                    self.menu_tick(game, net)
                } else {
                    Action::Local
                }
            }
            Phase::Holding => self.hold(game, net),
            Phase::Loading => self.zero(game),
            Phase::Lockstep => self.lockstep_tick(game, net),
        };
        self.end_leave(game);
        self.peer_wait_tick(game, net);
        action
    }

    /// マッチの外に出ていたら、マッチ終了時のメニューの縁取りと文字の色を1回だけ消す。
    /// ゲーム内のメニューが入力を占有して`dispatch`を呼ばないtickにも、呼び手が`tend`の後に呼ぶ。
    pub fn end_leave<G: Game>(&mut self, game: &mut G) {
        self.end_pick.leave(game, self.phase);
    }

    /// 相手を待ち続けていたら画面に知らせ、長く続いたら接続を閉じる（`peer_wait`）。1 tickに1回だけ効く。
    /// delay方式では`dispatch`の終わりに呼ぶ。rollbackの試合では走査のラッパーのフックの後に呼ぶ（`script_win::rb_scan_handler`）。
    ///
    /// 待っているとみなすのは次のとき:
    /// - 試合: 描画だけのフレームが続いている
    /// - 止める地点: 相手のSELECTを待っている
    /// - 選択の画面: 相手のゲームのスレッドが黙っている（PONGだけでは動いているとみなさない。`Liveness::quiet_ms`）
    ///
    /// 閉じるときはEscならBYE(取消)、時間切れならBYE(切断)を送る。Escは知らせを出している間だけ読む。
    pub fn peer_wait_tick<G: Game, N: Net>(&mut self, game: &mut G, net: &mut N) {
        if self.wait_tick == self.stats.ticks {
            return;
        }
        self.wait_tick = self.stats.ticks;
        // 試合と止める地点では待っているtickにだけ時計を読む。ふだんの試合のtickに足すのは比較だけにする。
        let stalled = match self.phase {
            Phase::Lockstep => self.stall_run > 0,
            Phase::Holding => self.hold_run > 0,
            _ => false,
        };
        let (blocked, now) = if stalled {
            let now = ms(net.now_us());
            (Some(now), now)
        } else if self.phase == Phase::Selecting && self.hud_screen != 0 {
            let now = ms(net.now_us());
            let quiet = self
                .link
                .connected()
                .map_or(0, |c| c.liveness().quiet_ms(now));
            (
                (quiet >= peer_wait::QUIET_MS).then(|| now.wrapping_sub(quiet)),
                now,
            )
        } else {
            (None, 0)
        };
        match self
            .wait
            .step(blocked, now, || game.peek_local_input() & ESC != 0)
        {
            Verdict::Keep => {}
            Verdict::Esc => {
                self.stats.peer_wait_esc = self.stats.peer_wait_esc.saturating_add(1);
                self.close(ByeReason::Cancelled);
            }
            Verdict::TimedOut => {
                self.stats.peer_wait_cuts = self.stats.peer_wait_cuts.saturating_add(1);
                self.close(ByeReason::Disconnected);
            }
        }
    }

    /// 相手を待っている知らせ（`net_menu::T_PEER_WAIT`）を出すかどうか。
    pub fn peer_wait_shown(&self) -> bool {
        self.phase != Phase::Ended && self.wait.shown()
    }

    /// 開始のフック（`0x0041AB2B`。読み込みの後の最初の更新の中）から呼ぶ。2人のチャージ型をゲームに書き（`Game::write_charge`）、次のtickをframe 0にする。`Loading`のときだけ。
    pub fn on_match_start<G: Game>(&mut self, game: &mut G) {
        if self.phase != Phase::Loading {
            return;
        }
        let Some(c) = self.link.connected() else {
            return;
        };
        let (p1, p2) = by_seat(
            c.seat(),
            u16::from(self.own_charge),
            u16::from(self.peer_charge),
        );
        if !game.write_charge(p1 as u8, p2 as u8) {
            self.stats.charge_write_failures = self.stats.charge_write_failures.saturating_add(1);
        }
        if let Some(p) = self.pick.as_mut() {
            // ホストがまだ値を決めていなければ始まりのディレイを決める。接続する前に決めた値か、なければ今のRTTから出した推奨値（delay方式だけ）。
            // 決めた値は最初の入力の取得でセッションへ渡す（`deliver_pick`）。
            p.begin_match(c.liveness().rtt_ms());
        }
        self.phase = Phase::Lockstep;
        self.seg_started = true;
        self.stall_run = 0;
        self.end_pick.begin_seg();
        self.end_pick.enter_match();
        self.stats.segs_started = self.stats.segs_started.saturating_add(1);
    }

    /// `LinkSlot`を通して監視の処理とやり取りする。`pump`の始まりに毎回呼ぶ。ファイルには触らない。
    /// - 監視の処理へ、接続したことと終わったことを知らせる
    /// - 接続する前に新しい設定が登録されていたら、その設定でセッションを作り直す
    ///
    /// 戻り値: `pump`がセッションを動かしてよいかどうか。まだ一度もセッションを作っていなければ、届いたパケットを捨ててfalseを返す
    fn code_tick<N: Net>(&mut self, net: &mut N) -> bool {
        let Some(slot) = self.code.as_deref() else {
            return true;
        };
        let st = &mut self.code_state;
        if self.phase == Phase::Ended {
            if !st.notified_done {
                slot.mark_done();
                st.notified_done = true;
            }
        } else if let Some(c) = self.link.connected() {
            notify_code_connected(slot, st, c);
        } else if let Some((c, wish, seat)) = slot.take_newer(&mut st.seen_gen) {
            let now = ms(net.now_us());
            st.session = c.handshake.session_id;
            self.link = Self::build_link(c, &self.cfg, wish, seat, now);
            self.link.set_listable(slot.list_wish());
            if let Some(nat) = slot.host_pick() {
                self.link.set_host_pick(Some(higanr_core::host_pick::Setup {
                    nat,
                    fake_up: self.cfg.host_pick.and_then(|p| p.fake_up),
                }));
            }
            self.link_started_ms = now;
            st.links = st.links.saturating_add(1);
        }
        if st.links > 0 {
            return true;
        }
        let gave_up = slot.gave_up();
        let mut buf = [0u8; MAX_DATAGRAM];
        for _ in 0..PUMP_MAX {
            if net.recv(&mut buf).is_none() {
                break;
            }
            st.dropped_before_link = st.dropped_before_link.saturating_add(1);
        }
        if gave_up {
            self.finish(End::HandshakeFailed(FailReason::NothingReceived));
        }
        false
    }

    /// 届いたパケットを`PUMP_MAX`通までセッションへ渡し、セッションの`poll`を呼ぶ。
    fn pump<N: Net>(&mut self, net: &mut N) {
        if self.code.is_some() && !self.code_tick(net) {
            return;
        }
        let mut buf = [0u8; MAX_DATAGRAM];
        for _ in 0..PUMP_MAX {
            let Some((from, n, t_us, pong_sent)) = net.recv_marked(&mut buf) else {
                break;
            };
            let now = ms(net.now_us());
            let before = self.remote_mark();
            // 受信スレッドがPONGを返したPINGにはセッションはPONGを返さない（`sync_pong`）。
            // PONGの往復は受信スレッドが受けた時刻`t_us`で測る。`now`で測ると最大1フレーム長く出る。
            // PROBEの列の幅もµsのまま渡す。msに丸めると速い回線では幅が潰れる。
            let r = self.link.on_datagram_rx_us(
                from,
                buf.get(..n).unwrap_or(&[]),
                now,
                t_us,
                pong_sent,
                net,
            );
            self.stamp_arrivals(before, t_us);
            if let Recv::Desync { local, remote } = r {
                self.desync(local, remote);
            }
        }
        let now = ms(net.now_us());
        self.link.poll(now, net);
        net.heartbeat(now);
        net.note_delay(self.link.connected().and_then(|c| c.delay_snapshot()));
        net.note_host_uplink(self.link.connected().map_or(0, |c| {
            let p = c.established().pick;
            if p.active { p.own_up } else { 0 }
        }));
        let r = self.link.restarts();
        self.stats.hs_restarts = r.count;
        self.stats.hs_restart_last = r.last;
    }

    /// 受信スレッドがPONGを返してよいかを相手の生存の状態に合わせる（`higanr_core::pong`）。`pump`の後に毎tick呼び、変わったtickにだけ受信スレッドへ知らせる。
    /// PONGは受信スレッドがPINGを受けたその場で返す。tickを待つと相手の測るRTTが長く出る。
    /// 受信スレッドが返してよいのは生存が「生きている」の間だけ。閉じた後はPONGの代わりにBYEを返し、切れた後は何も返さない。その2つはセッションがする。
    fn sync_pong<N: Net>(&mut self, net: &mut N) {
        let want = self
            .link
            .connected()
            .is_some_and(|c| c.liveness().state() == liveness::State::Alive);
        if want == self.pong_enabled {
            return;
        }
        if want && !self.pong_installed {
            // 接続したtickに1回渡す。ロックを取れなければ次のtickにやり直す。それまではセッションがPONGを返す。
            let Some(r) = self.link.pong_responder() else {
                return;
            };
            if !net.pong_install(&r) {
                return;
            }
            self.pong_installed = true;
        }
        net.pong_enable(want);
        self.pong_enabled = want;
    }

    fn remote_mark(&self) -> Option<(u16, u32)> {
        // rollbackではINPUTを`Rollback`が受ける。`lockstep()`はマッチの番号だけを揃えてある（`link.rs`）。
        self.link.connected().map(|c| match c.rollback() {
            Some(rb) => (rb.seg(), rb.remote_next()),
            None => (c.lockstep().seg(), c.lockstep().remote_next()),
        })
    }

    fn stamp_arrivals(&mut self, before: Option<(u16, u32)>, t_us: u64) {
        let (Some((s0, n0)), Some((s1, n1))) = (before, self.remote_mark()) else {
            return;
        };
        if s0 != s1 || n1 <= n0 {
            return;
        }
        let from = n0.max(n1.saturating_sub(ARRIVAL_SLOTS as u32));
        for w in from..n1 {
            if let Some(slot) = self.arrivals.get_mut(w as usize % ARRIVAL_SLOTS) {
                *slot = Arrival {
                    seg: s1,
                    frame: w,
                    t_us,
                };
            }
        }
    }

    fn watch_end(&mut self) {
        if self.phase == Phase::Ended {
            return;
        }
        if let handshake::State::Failed(r) = self.link.handshake_state() {
            self.finish(End::HandshakeFailed(r));
            return;
        }
        let Some(c) = self.link.connected() else {
            return;
        };
        if c.liveness().state() == liveness::State::Dead {
            self.finish(End::Dead);
        } else if let Some(r) = c.liveness().peer_bye() {
            // 相手のBYE(終了)を試合中に受けても、すぐにはやめない。相手の最後の入力ワードはBYEより先に届くが、同じ受信で両方を渡すことがある。
            // 届いた入力ワードを使い切り、待ちの予算が切れたときか試合の場面を出るときにやめる（`lockstep_tick`）。
            if r == ByeReason::Finished && self.phase == Phase::Lockstep {
                self.peer_finished = true;
            } else if r == ByeReason::Cancelled && !c.matched() {
                // 成立の前に相手が閉じた。相手の10分が先に切れたか、相手が確認の枠で抜けた。
                // 遊んだ後の終わりと見分けられるように、成立しなかった理由として残す。ゲートのないセッションは接続したときに成立しているのでここへ来ない。
                self.finish(End::Unmatched(NoMatch::PeerLeft));
            } else {
                self.finish(End::PeerBye(r));
            }
        }
    }

    fn desync(&mut self, local: Check, remote: Check) {
        if self.phase == Phase::Ended {
            return;
        }
        if let Some(c) = self.link.connected_mut() {
            c.close(ByeReason::Desync);
        }
        self.finish(End::Desync { local, remote });
    }

    fn finish(&mut self, end: End) {
        if self.phase != Phase::Ended {
            // 試合の最中に同期ズレで終わったらマッチを止める。自分のCHECKで見つけたときも、相手のBYE(同期ズレ)を受けたときも同じ。
            if self.phase == Phase::Lockstep
                && matches!(end, End::Desync { .. } | End::PeerBye(ByeReason::Desync))
            {
                self.stop = Stop::Held { esc_armed: false };
                self.stats.stop_played = self.stats.played;
            }
            // 対戦が成立した後（選択・止める地点・読み込み・試合）に終わったら「妖怪 対 妖怪」へ戻す候補にする（`take_lost`）。
            self.lost_pending = self.phase != Phase::Unconnected;
            self.phase = Phase::Ended;
            self.end = Some(end);
            // 観戦者へ終わりを送る。接続できなかったときは送らない。
            if let Some(r) = Self::spec_end_reason(&end)
                && self.link.connected().is_some()
            {
                Self::spec_to(&self.spec, Record::End(r));
            }
        }
    }

    /// 相手の入力ワードを1回待つ。`deadline`（µs）と再送の間隔の近い方まで寝て、届いたものをセッションへ渡し、終わっていないかを見る。
    /// `now`: 呼び手が`deadline`より前だと見た時刻
    fn wait_step<N: Net>(&mut self, net: &mut N, now: u64, deadline: u64) {
        let left = deadline
            .saturating_sub(now)
            .min(u64::from(lockstep::RESEND_MS) * 1_000);
        if net.wait(left as u32) {
            let over = net.now_us().saturating_sub(now).saturating_sub(left);
            self.count_wait_over(over);
        }
        self.stats.wakes = self.stats.wakes.saturating_add(1);
        self.pump(net);
        self.watch_end();
    }

    /// 更新できず描画だけにしたフレームを数える。delay方式とrollbackの両方が使う。
    fn note_stall(&mut self) {
        self.stats.stalls = self.stats.stalls.saturating_add(1);
        self.stall_run = self.stall_run.saturating_add(1);
        self.stats.max_stall_run = self.stats.max_stall_run.max(self.stall_run);
    }

    fn count_wait_over(&mut self, over_us: u64) {
        let over = over_us.min(u64::from(u32::MAX)) as u32;
        self.stats.wait_timeouts = self.stats.wait_timeouts.saturating_add(1);
        self.stats.wait_over_max_us = self.stats.wait_over_max_us.max(over);
        let i = WAIT_OVER_BOUNDS_US
            .iter()
            .position(|&b| over < b)
            .unwrap_or(WAIT_OVER_BOUNDS_US.len());
        if let Some(n) = self.stats.wait_over_hist.get_mut(i) {
            *n = n.saturating_add(1);
        }
    }

    fn zero<G: Game>(&mut self, game: &mut G) -> Action {
        feed3(game, 0, 0);
        self.stats.zero_ticks = self.stats.zero_ticks.saturating_add(1);
        Action::Zero
    }

    fn end_action(&mut self) -> Action {
        if matches!(self.stop, Stop::Held { .. }) {
            self.stats.stop_ticks = self.stats.stop_ticks.saturating_add(1);
            Action::RenderOnly
        } else {
            Action::Local
        }
    }

    /// ネットワークが終わった後の1 tick。止めていなければ`Local`を返す。
    /// 止めている間はEscが押し直されるまで描画だけにする。ゲームの更新を走らせないので乱数も試合も動かない。
    /// 押し直されたtickから`Local`を返す。このtickのEscはゲームへも届き、一時停止のメニューが開く。
    fn ended_tick<G: Game>(&mut self, game: &mut G) -> Action {
        let Stop::Held { esc_armed } = self.stop else {
            return Action::Local;
        };
        if game.peek_local_input() & ESC == 0 {
            self.stop = Stop::Held { esc_armed: true };
        } else if esc_armed {
            self.stop = Stop::Released;
            return Action::Local;
        }
        self.end_action()
    }

    pub fn is_stopped(&self) -> bool {
        matches!(self.stop, Stop::Held { .. })
    }

    /// 同期ズレで試合を止めたことを表すフラグ（本ログの`S_STOP`）。止めていなければ0。
    /// - bit0: 止めた（Escで戻った後も1のまま）
    /// - bit1: Escで戻った
    /// - bit2: 相手のBYE(同期ズレ)で止めた。自分のCHECKで見つけたのなら0
    pub fn stop_flags(&self) -> u32 {
        match self.stop {
            Stop::None => 0,
            Stop::Held { .. } | Stop::Released => {
                1 | if self.stop == Stop::Released { 2 } else { 0 }
                    | if matches!(self.end, Some(End::PeerBye(ByeReason::Desync))) {
                        4
                    } else {
                        0
                    }
            }
        }
    }

    pub(crate) fn ui_conn(&self, now_ms: u32) -> (Conn, Seat) {
        if self.phase == Phase::Ended {
            let conn = if self.is_stopped() {
                Conn::Desynced
            } else if let Some(End::Unmatched(why)) = self.end {
                Conn::Unmatched(why)
            } else if let Some(End::HandshakeFailed(FailReason::OtherVersion { theirs })) = self.end
            {
                Conn::OtherVersion { theirs }
            } else if let Some(End::HandshakeFailed(FailReason::OtherBuild { theirs })) = self.end {
                Conn::OtherBuild { theirs }
            } else if self.connected_ms.is_some() {
                Conn::Finished
            } else {
                Conn::Ended
            };
            return (conn, Seat::P1);
        }
        match self.link.connected() {
            Some(c) if self.phase == Phase::Unconnected => (
                Conn::Found {
                    seat: c.seat(),
                    shape: Some((c.mode(), c.established().delay)),
                    ready: c.match_gate().is_some_and(|g| g.local()),
                    left_secs: c.match_gate().map_or(0, |g| g.left_ms(now_ms) / 1000),
                },
                c.seat(),
            ),
            Some(c) => (
                Conn::Connected {
                    seat: c.seat(),
                    host: c.role() == Role::Host,
                    shape: Some((c.mode(), self.shown_delay(c))),
                    watch_off: self.code.as_deref().is_some_and(LinkSlot::watch_off),
                },
                c.seat(),
            ),
            None => (Conn::Waiting, Seat::P1),
        }
    }

    /// ネットワークのペアを後始末してよいかどうか。ゲーム内のメニューから再接続できる実行で使う。
    /// ネットワークが終わったのを`tend`が見てから`grace_ms`がたち、場面がマッチの外にあればtrue。同期ズレで止めている間はfalse。
    /// 試合の途中で切れたときは`Local`で続け、マッチの外へ戻ってから後始末する。
    pub fn relink_due(&self, now_ms: u32, scenes: (u32, u32), grace_ms: u32) -> bool {
        let (cur, next) = scenes;
        self.phase == Phase::Ended
            && !self.is_stopped()
            && self
                .ended_seen_ms
                .is_some_and(|t| now_ms.wrapping_sub(t) >= grace_ms)
            && cur == SCENE_MENU
            && next != SCENE_MATCH
    }

    /// 一度でも接続したセッションのsession。後始末するときに使用済みのコードとして記録し、次の接続で同じコードを貼られても読まない（`net_code_game`の`GameUi::spent`）。
    /// 接続できないまま終わったら`None`。相手がまだ待っていれば同じコードで再接続できる。
    pub fn spent_session(&self) -> Option<u32> {
        (self.code.is_some() && self.connected_ms.is_some() && self.code_state.links > 0)
            .then_some(self.code_state.session)
    }

    /// 自分が「妖怪 対 妖怪」を選択したときに`net_ui::net_input`が呼ぶ。接続していて成立の前ならREADYの1通目をすぐ送る（`link::Connected::set_ready`）。
    /// 接続する前・成立した後・終わった後は何もしない。
    pub(crate) fn set_ready<N: Net>(&mut self, net: &mut N) {
        if self.phase != Phase::Unconnected {
            return;
        }
        let now = ms(net.now_us());
        if let Some(c) = self.link.connected_mut() {
            c.set_ready(now, net);
        }
    }

    /// 左下の行（形は`net_menu::hud_line`）と名前の帯に出す値。試合中と、キャラ選択（8）とマップ（16）の画面でだけ`Some`。`None`なら行を消す。
    /// `rewound`は前に呼んでから今までに進め直した更新の数（rollbackの試合だけ）。メニューの側が直近60フレームの最大にする。
    /// キャラ選択とマップでは行の先頭に同期方式が付き、`rewound`は出さない。
    pub(crate) fn hud_facts(&mut self) -> Option<HudFacts> {
        let in_match = self.phase == Phase::Lockstep;
        let in_select = self.phase == Phase::Selecting
            && (self.hud_screen == SCREEN_CHARA || self.hud_screen == SCREEN_MAP);
        if !in_match && !in_select {
            self.stats_tick = 0;
            return None;
        }
        let (latency, rtt_ms, is_rollback, recommend, names, auto, mode, delay_only, seat) =
            self.link.connected().map(|c| {
                let rtt = c.liveness().rtt_ms();
                let est = c.established();
                (
                    self.shown_delay(c),
                    rtt,
                    c.rollback().is_some(),
                    c.recommend_now(),
                    HudNames::of(est.seat, est.own_name, est.peer_name),
                    c.shown_auto(),
                    c.mode(),
                    !c.rollback_able(),
                    est.seat,
                )
            })?;
        if !in_match {
            return Some(HudFacts {
                latency: Some(latency),
                rtt_ms,
                rewound: None,
                recommend,
                auto,
                format: Some(mode),
                delay_only,
                names: Some(names),
                seat: Some(seat),
            });
        }
        let rewound = if is_rollback {
            self.rollback_core_stats().map(|s| {
                let total = s
                    .resim_confirmed_ticks
                    .saturating_add(s.resim_predicted_ticks);
                let d = total.wrapping_sub(self.ui_resim_seen);
                self.ui_resim_seen = total;
                d
            })
        } else {
            None
        };
        self.spec_stats(latency, rtt_ms, rewound);
        Some(HudFacts {
            latency: Some(latency),
            rtt_ms,
            rewound,
            recommend,
            auto,
            format: None,
            delay_only: false,
            names: Some(names),
            seat: Some(seat),
        })
    }

    /// 観戦者へ対戦の状態（ping・ディレイ・Rollback）を送る。試合中に`STATS_EVERY`回呼ばれるごとに1回（約1秒）。値は対戦する側の左下の行と同じ。
    fn spec_stats(&mut self, latency: u8, rtt_ms: Option<u32>, rewound: Option<u32>) {
        if self.spec.is_none() {
            return;
        }
        if let Some(d) = rewound {
            self.stats_rewind.push(d);
        }
        let due = self.stats_tick == 0;
        self.stats_tick = (self.stats_tick + 1) % STATS_EVERY;
        if due {
            let rollback = rewound.map(|_| self.stats_rewind.max());
            Self::spec_to(&self.spec, Record::stats(rtt_ms, latency, rollback));
        }
    }

    /// 画面に出すディレイ。まだセッションへ渡していない始まりの値があればその値。なければセッションの目標の値（`Connected::shown_delay_for`）。
    fn shown_delay(&self, c: &Connected) -> u8 {
        self.pick
            .and_then(|p| p.pending())
            .filter(|&x| x != delay_pick::AUTO)
            .unwrap_or_else(|| c.shown_delay_for(self.phase == Phase::Lockstep))
    }

    fn deliver_pick(pick: &mut Option<DelayPick>, c: &mut Connected, stats: &mut Stats) {
        let Some(x) = pick.as_mut().and_then(DelayPick::take) else {
            return;
        };
        stats.delay_presses = stats.delay_presses.saturating_add(1);
        if c.press_delay(x) == lockstep::DelayPress::Unchanged {
            stats.delay_presses_unchanged = stats.delay_presses_unchanged.saturating_add(1);
        }
    }

    /// Ctrl+数字（0〜8 = その値、9 = auto）とCtrl+Tabの押した瞬間を読み、数字をセッションへ渡す（`Connected::press_delay`）。1 tickに1回呼ぶ。
    /// - マッチの途中で押した値: ディレイの切替の予定になる
    /// - マッチの外で押した値: ホストは次のマッチの始まりのディレイになる。ゲストはホストへの要求になる
    ///
    /// autoのフラグはホストが持つ。本物のキーは接続していて`pick`がある間だけ読む。台本の付いた実行は台本の押下（`digit_script`）だけを使う。
    fn digit_tick<G: Game>(&mut self, game: &mut G) {
        let in_net = matches!(
            self.phase,
            Phase::Selecting | Phase::Holding | Phase::Loading | Phase::Lockstep
        );
        // 台本の押下はそのtickの押した瞬間として直に使う（OSへは何も注入しない）。ネットワークの外で効き始めた分は捨てる。
        // `pick`がなくても使う。`lat_plan`を書いた実行は`pick`を作らないため。
        let scripted = game.digit_script();
        let pressed = match scripted {
            Some(p) if in_net => p,
            Some(_) => 0,
            None => {
                // 読まないtickも`feed`に`None`を渡す。押し続けの状態は`DigitEdge`が持っている。
                let held = if in_net && self.pick.is_some() && !game.scripted_run() {
                    game.digit_keys()
                } else {
                    None
                };
                self.digits.feed(held)
            }
        };
        // Ctrl+Tabは同期方式の切替。`menu_tick`がキャラ選択の間だけ使う。使われなかった押下は次のtickに残さない。
        if std::mem::take(&mut self.tab_edge) {
            self.stats.tab_ignored = self.stats.tab_ignored.saturating_add(1);
        }
        self.tab_edge = digit_keys::tab_pressed(pressed);
        if self.tab_edge {
            self.stats.tab_presses = self.stats.tab_presses.saturating_add(1);
        }
        let Some(x) = digit_keys::pick(pressed) else {
            return;
        };
        let Some(c) = self.link.connected_mut() else {
            return;
        };
        self.stats.digit_presses = self.stats.digit_presses.saturating_add(1);
        if c.press_delay(x) == lockstep::DelayPress::Unchanged {
            self.stats.digit_unchanged = self.stats.digit_unchanged.saturating_add(1);
        }
        if let Some(p) = self.pick.as_mut() {
            p.note_digit(x);
        }
    }

    pub fn delay_pick(&self) -> Option<DelayPick> {
        self.pick
    }

    /// マッチを出る。相手が先にマッチを終えていたら接続もここで終える。
    /// 戻り値: 接続したまま次のマッチへ進んだかどうか。進んだら観戦者へ`Seg`を送ってある
    fn leave_seg(&mut self) -> bool {
        if self.peer_finished {
            self.finish(End::PeerBye(ByeReason::Finished));
        }
        if !self.seg_started {
            return false;
        }
        let mut next_seg = false;
        if let Some(c) = self.link.connected_mut() {
            let next = c.seg().wrapping_add(1);
            // rollbackの次のマッチのディレイは前のマッチの最後の予定の値（数字キーで変えた値も入る）。`Rollback::begin_seg`が決め、INPUTのlatで相手へ伝える。
            c.begin_seg(next);
            self.rb_epoch = self.rb_epoch.wrapping_add(1);
            Self::spec_seg(&self.spec, next, &c.established());
            next_seg = true;
        }
        self.seg_started = false;
        self.held_local = None;
        next_seg
    }

    /// マップをランダムで決めていたら、再戦の切替のtickに選び直して書く。観戦者へ送り直す`Select`も新しい値にする。
    /// 選ぶのに使うゲームの乱数は両者で同じなので、値をやり取りしなくても同じマップになる。
    fn reroll_map<G: Game>(&mut self, game: &mut G) {
        if !self.random_map {
            return;
        }
        let map = net_select::reroll_map(game.check_values().0);
        game.write_map(map);
        if let Some(a) = self.agreed.as_mut() {
            a.map = map;
        }
    }

    /// 再戦の`Seg`の後に、最後の選択の押下と`Select`を観戦者へもう一度送る。
    /// 再戦の途中から入った観戦者が、1戦目まで遡らずに再戦の頭から見られるようにするため。すでに見ている観戦者はマッチの中なので読み飛ばす。
    /// 再戦はシードを置き直さずに乱数を引き継ぐ。そのためシードには切替のtickの入力の地点の値を使う。止める地点で読むのと同じ所の値になる。
    fn spec_rematch<G: Game>(&mut self, game: &mut G) {
        if self.spec.is_none()
            || !self.spec_rematch
            || self.phase == Phase::Ended
            || self.spec_steps.last_len == 0
        {
            return;
        }
        let (Some(c), Some(a)) = (self.link.connected(), self.agreed) else {
            return;
        };
        if c.role() != Role::Host {
            return;
        }
        let seat = c.seat();
        let rng_seed = game.own_select(seat, Role::Host).rng_seed;
        for (st, p1, p2) in self.spec_steps.last() {
            Self::spec_to(&self.spec, Record::Step(st));
            Self::spec_to(&self.spec, Record::Menu { p1, p2 });
        }
        Self::spec_selects(&self.spec, seat, self.own_select, &Agreed { rng_seed, ..a });
    }

    /// 接続する前の1 tick。選択の画面では決定を取り除いて渡す（`drop_decides`）。
    /// 通すと、先に決定を押した側のゲームだけがキャラ選択へ進み、接続しても2人の画面が食い違ったまま戻らない。
    /// 接続の手順を作り直している間も取り除く。接続を諦めた後は`Ended`になるので取り除かない。
    fn unconnected_tick<G: Game>(&mut self, game: &mut G) -> Action {
        // 成立を待つ実行（`code_side = game`）では、接続する前も成立する前も入力に触らない。
        // 試合へは成立してから自動の前進で入るので画面は食い違わない。取り除くと、待っている間にローカルの人間 対 人間を遊べなくなる。
        if self.cfg.match_gate {
            self.pre_link_decide_held = false;
            return Action::Local;
        }
        // 選択の画面を持たないゲームでは、接続する前にゲームの場面を読まない（`Config::require_net_selection`）。
        if !self.cfg.require_net_selection {
            return Action::Local;
        }
        drop_decides(
            game,
            &mut self.pre_link_decide_held,
            &mut self.stats.menu_pre_link_decides,
        )
    }

    fn lockstep_tick<G: Game, N: Net>(&mut self, game: &mut G, net: &mut N) -> Action {
        let (cur, next) = game.scenes();
        if cur == SCENE_MATCH && REQ_REBUILD_MATCH.contains(&next) {
            if self.leave_seg() {
                self.reroll_map(game);
                self.spec_rematch(game);
            }
            self.phase = Phase::Loading;
            return self.zero(game);
        }
        if cur == SCENE_MATCH && next == REQ_SAVE_AND_QUIT {
            // 要求は前のフレームの更新が書くので、2人とも同じフレームの入口でこれを見てそれぞれ閉じる。
            // 先に相手のBYEを受けていれば`leave_seg`が`PeerBye`で終える。下の`close`は終わり方を書き換えない。
            self.leave_seg();
            self.save_quit = true;
            self.left_by_save_quit = true;
            self.close(ByeReason::Finished);
            return self.zero(game);
        }
        if cur != SCENE_MATCH || REQ_LEAVE_MATCH.contains(&next) {
            self.leave_seg();
            self.phase = Phase::Selecting;
            if cur != SCENE_MATCH {
                return Action::Local;
            }
            return self.zero(game);
        }
        if self
            .link
            .connected()
            .is_some_and(|c| c.rollback().is_some())
        {
            // rollbackの試合のtickは走査のラッパーのフック（`rollback_scan`）が進める。ここへ来るのはフックが走査を呼ばなかったtick。
            // delay方式の取得と待ちを重ねると予測で進めた分と食い違うのでマッチをやめる。
            self.rb_abort(RbAbort::Stray);
            return Action::Local;
        }
        self.capture(game, net);
        let start = net.now_us();
        // フレームの始まりで待った分は予算から引く。引かないと、始まりで待たない実行よりPresentが遅れる。
        let budget_us = self
            .cfg
            .wait_budget_us
            .saturating_sub(self.tick_head_wait_us);
        let deadline = start.saturating_add(u64::from(budget_us));
        loop {
            if self.held_local.is_some() {
                self.capture(game, net);
            }
            let now = net.now_us();
            let Some(c) = self.link.connected_mut() else {
                return Action::Local;
            };
            if let Some(a) = c.advance(ms(now), net) {
                self.timing.wait_us = now.saturating_sub(start).min(u64::from(u32::MAX)) as u32;
                return self.play(a, game, net);
            }
            if now >= deadline {
                if self.peer_finished {
                    self.finish(End::PeerBye(ByeReason::Finished));
                    return Action::Local;
                }
                self.note_stall();
                self.stats.stalls_peer = self.stats.stalls_peer.saturating_add(1);
                return Action::RenderOnly;
            }
            self.wait_step(net, now, deadline);
            if self.phase == Phase::Ended {
                return self.end_action();
            }
        }
    }

    /// `lat_plan`の切替をホストが要求する。入力の取得の前に要求すると、その取得に結び付く。
    /// rollbackではセッションが断る（`LatError::RollbackMode`）ので`lat_refused`に数えて飛ばす。
    fn lat_plan_step(c: &mut Connected, cfg: &Config, lat_next: &mut usize, stats: &mut Stats) {
        while let Some((at, delay)) = cfg.lat_plan.get(*lat_next) {
            if stats.played < at {
                break;
            }
            match c.request_delay(delay) {
                Ok(()) => {
                    stats.lat_requested = stats.lat_requested.saturating_add(1);
                    *lat_next += 1;
                }
                Err(LatError::Busy) => {
                    stats.lat_busy = stats.lat_busy.saturating_add(1);
                    break;
                }
                Err(_) => {
                    stats.lat_refused = stats.lat_refused.saturating_add(1);
                    *lat_next += 1;
                }
            }
        }
    }

    fn capture<G: Game, N: Net>(&mut self, game: &mut G, net: &mut N) {
        let now = ms(net.now_us());
        self.digit_tick(game);
        if self
            .link
            .connected()
            .is_none_or(|c| c.lockstep().captured())
        {
            return;
        }
        // 渡せなかったワードは`held_local`に残り、待ちの中でもう一度渡す。
        let _ = self.capture_local(game, net, now);
    }

    /// 自分の入力ワードを取得してセッションへ渡す（delay方式とrollbackで共通）。
    /// 数字キーの読みと、取得してよいフレームかどうかの判断は呼び手が先にする。
    fn capture_local<G: Game, N: Net>(
        &mut self,
        game: &mut G,
        net: &mut N,
        now: u32,
    ) -> Result<(), CaptureError> {
        let Some(c) = self.link.connected_mut() else {
            return Err(CaptureError::Full);
        };
        Self::lat_plan_step(c, &self.cfg, &mut self.lat_next, &mut self.stats);
        // 前に渡せなかったワードがあればそれを渡す。読み直すと台本が二重に進む。
        let local = match self.held_local {
            Some(w) => w,
            None => {
                self.stats.local_reads = self.stats.local_reads.saturating_add(1);
                let w = game.local_input(c.seat());
                // rollbackではメニューの状態が予測のことがある。ワードは取得時に決まるので進め直しても変わらない。
                match_local_word(w, game.end_view())
            }
        };
        // まだ渡していない始まりのディレイをこの取得の前にセッションへ渡す。ゲストはホストへの要求になる。
        // ホストはdelay方式ならこの取得に結び付いた切替、rollbackなら`SWITCH_LEAD`フレーム先からの予定になる。
        Self::deliver_pick(&mut self.pick, c, &mut self.stats);
        let r = c.capture(local, now, net);
        self.held_local = match r {
            Ok(()) | Err(CaptureError::AlreadyCaptured) => None,
            Err(CaptureError::Full | CaptureError::NoDelay) => Some(local),
        };
        r
    }

    /// 相手の入力ワードが届いてから使うまでの余裕（µs）。届いた時刻の記録が残っていなければ`None`で、`unknown`に数える。
    fn margin_us(
        arrivals: &[Arrival; ARRIVAL_SLOTS],
        seg: u16,
        frame: u32,
        now_us: u64,
        unknown: &mut u64,
    ) -> Option<u32> {
        let slot = arrivals
            .get(frame as usize % ARRIVAL_SLOTS)
            .filter(|a| a.seg == seg && a.frame == frame);
        if slot.is_none() {
            *unknown = unknown.saturating_add(1);
        }
        slot.map(|a| now_us.saturating_sub(a.t_us).min(u64::from(u32::MAX)) as u32)
    }

    /// 自分のCHECKを観戦者へ送る記録に積んでから相手へ送る。戻り値: 相手の値と違ったときの (自分, 相手)
    fn send_check<N: Net>(
        c: &mut Connected,
        spec: &Option<Arc<SpectateRing>>,
        source: CheckSource,
        chk: Check,
        spec_digest: u64,
        net: &mut N,
    ) -> Option<(Check, Check)> {
        Self::spec_check(spec, source, &chk, spec_digest);
        match c.submit_check(chk, net) {
            Some(CheckResult::Mismatch { local, remote }) => Some((local, remote)),
            _ => None,
        }
    }

    /// 相手の入力ワードが揃ったフレームを進める。CHECKの値は3本をfeedする前にゲームから読む。
    fn play<G: Game, N: Net>(&mut self, a: Applied, game: &mut G, net: &mut N) -> Action {
        let Some(c) = self.link.connected_mut() else {
            return Action::Local;
        };
        let seg = c.lockstep().seg();
        // 相手の入力ワードも`MATCH_SEND_MASK`で絞る。外のビットは自分のゲームでも効く（P/Homeならゲームのフォルダへスクリーンショットを書く）。
        // 自分の入力ワードは取得するときに絞ってある。
        let (p1, p2) = by_seat(c.seat(), a.local, a.remote & MATCH_SEND_MASK);
        if self.cfg.check == CheckSource::InputDigest {
            self.digest = input_digest_push(self.digest, p1, p2);
        }
        Self::spec_digest_push(&self.spec, &mut self.spec_digest, a.frame, p1, p2);
        let mut mismatch = None;
        if is_check_frame(a.frame) {
            let chk = match self.cfg.check {
                CheckSource::Game => {
                    let (rng_state, rng_count, life_1p, life_2p) = game.check_values();
                    Check {
                        seg,
                        frame: a.frame,
                        rng_state,
                        rng_count,
                        life_1p,
                        life_2p,
                    }
                }
                CheckSource::InputDigest => check_from_input_digest(seg, a.frame, self.digest),
            };
            // 観戦者はfeedの前の値と比べるので`Frame`より先に積む。
            mismatch = Self::send_check(c, &self.spec, self.cfg.check, chk, self.spec_digest, net);
        }
        self.end_pick.feed(game, seg, a.frame, p1, p2);
        // 観戦者へ使った入力ワードを送る。マッチの番号は直前の`Record::Seg`が示す。
        Self::spec_to(
            &self.spec,
            Record::Frame {
                frame: a.frame,
                p1,
                p2,
            },
        );
        self.stall_run = 0;
        self.stats.played = self.stats.played.saturating_add(1);
        if a.switched_to.is_some() {
            self.stats.switches = self.stats.switches.saturating_add(1);
        }
        self.timing.delay = c.lockstep().delay();
        self.timing.margin_us = Self::margin_us(
            &self.arrivals,
            seg,
            a.frame,
            net.now_us(),
            &mut self.stats.margin_unknown,
        );
        self.timing.head_wait_us = self.tick_head_wait_us;
        if let Some((local, remote)) = mismatch {
            self.desync(local, remote);
        }
        Action::Played(FrameRec {
            seg,
            frame: a.frame,
            p1,
            p2,
        })
    }

    pub fn connected(&self) -> Option<&Connected> {
        self.link.connected()
    }

    /// AGREEで決まった同期方式とディレイ。接続する前はNone。ゲームのスレッドから呼ぶ。値をコピーするだけで確保しない。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn agreed_mode(&self) -> Option<(Mode, u8)> {
        self.link
            .connected()
            .map(|c| (c.mode(), c.established().delay))
    }

    pub fn recv_counts(&self) -> link::RecvCounts {
        self.link.recv_counts()
    }

    pub fn link_path(&self) -> Option<SocketAddr> {
        self.link.path()
    }

    pub fn connect_wait_ms(&self) -> Option<u32> {
        self.connected_ms
            .map(|c| c.wrapping_sub(self.link_started_ms))
    }

    /// 今のセッションを作った時刻（`Net::now_us`のms）。コードの外側のアドレスをSTUNで得てからの古さを測る起点。
    pub fn link_started_ms(&self) -> u32 {
        self.link_started_ms
    }

    pub fn link_hello_sent(&self) -> [u32; link::KIND_SLOTS] {
        self.link.hello_sent()
    }

    /// 今のセッションが、学んだ候補（接続コードになかった送り元）へ送ったHELLOの数。
    pub fn link_hello_sent_learned(&self) -> u32 {
        self.link.hello_sent_learned()
    }

    pub fn link_path_is_learned(&self) -> bool {
        self.link.path_is_learned()
    }

    pub fn link_peer_candidates(&self) -> [u32; link::KIND_SLOTS] {
        self.link.peer_candidate_counts()
    }
}

pub(crate) mod peer_wait;
use peer_wait::{PeerWait, Verdict};
mod rollback;
pub use rollback::{RbAbort, RbScan};

#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
mod loopback;
#[cfg(test)]
mod menu_tests;
#[cfg(test)]
mod rollback_tests;
#[cfg(test)]
mod spectate_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod watch_loopback;
#[cfg(test)]
mod watch_tests;
