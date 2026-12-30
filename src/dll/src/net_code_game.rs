//! ゲーム内メニューの指示で対戦相手と接続する監視の処理（iniの`code_side = game`）。専用のスレッドで動く。
//! 相手と接続コードを受け渡し、できたセッションの設定を`LinkSlot`に登録する。登録した設定で接続するのはゲームのスレッドの`NetPlay`。
//!
//! 接続コードは1往復する。先にコードを作る側を「始める側」（`CodeSide::Offer`）、そのコードを読んで返答コードを作る側を「返す側」（`CodeSide::Answer`）と呼ぶ。
//! `net_code.rs`の`Watcher`は起動時に側が決まる。こちらは決めずに待ち、メニューで選んだ項目かルームに入った順で決める。
//!
//! 接続の経路と接続コードの受け渡し方:
//! - 対戦コード作成・対戦コード入力: クリップボード（開発用の`clipboard = file`ならファイル）
//! - LAN: 運び手（`lan_link`）
//! - ルームマッチ: 打ったルーム名のルーム。ルーム名ごとの一覧から相手を選んだときはサーバーが割り当てたルーム
//! - ランダムマッチ: 待ち列でペアになった2人にサーバーが割り当てたルーム
//!
//! 守ること:
//! - ルームマッチとランダムマッチでは接続コードをクリップボードへ書かない。利用者がコピーしていた中身を黙って消さないため
//! - 打ったルーム名は画面とiniにだけ書き、本ログには書かない。サーバーが割り当てたルーム名とチケットはどれにも出さない
//! - ゲームのスレッドを待たせない。受け渡しは指示のリングバッファと状態（`Note`）だけ
//!
//! 接続した後も`serve_linked`で動き続ける。観戦コードの頼みを受け、ルームの接続を保って同じルーム名を使用中にする（30秒ごとのping）。
#![forbid(unsafe_code)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use higanr_core::auth::Secret;
use higanr_core::candidate::Candidates;
use higanr_core::code;
use higanr_core::delay_pick::DelayChoice;
use higanr_core::link;
use higanr_core::lobby::{LobbyEvent, LobbyPosting, LobbyRoom};
use higanr_core::mode_pick::Pick;
use higanr_core::nat::NatMark;
use higanr_core::net_menu::{
    CodeState, Event, NAME_UNITS, Note, ROOM_UNITS, RoomNameWhy, sanitize_name, sanitize_room,
};
use higanr_core::overlay::ui_glyphs;
use higanr_core::room::{self, Failure, Role, RoomName, SeatTicket};
use higanr_core::room_input::RoomBuf;
use higanr_core::room_queue::{AssignedRoom, QueueEvent};
use higanr_core::room_rejoin::{Situation, should_rejoin, should_requeue};
use higanr_core::seat_pick::SeatAsk;
use higanr_core::spectate::MAX_SPECTATORS;
use higanr_core::update::wire_build;
use higanr_core::watch_list::{Posting, WatchName};
use higanr_core::wire::{Arrival, Mode, Seat};

/// メニューの同期方式とディレイ（`UiLink::shape`と`UiLink::start_delay`）。登録したときの値と今の値を比べて登録した後に変えられたかどうかを見る。
type MenuShape = (Option<Pick>, Option<DelayChoice>);

use crate::clipboard::Clipboard;
use crate::ini_save;
use crate::lan_link::{BridgeCmd, LanBridge};
use crate::link_log;
use crate::lobby_post::{self, LobbyPoster};
use crate::net_code::{
    Kind, ModeCtx, Notify, Say, Shared, Step, Swapper, Timing, Watch, addrs_text, connected_say,
    decided_shape_log, draw_session,
};
use crate::net_config::{CodeSide, NetSettings};
use crate::net_room::{LobbyConn, QueueConn, RoomConn, RoomOptions, SubmitRefused, code_side};
use crate::net_udp::{self, GameNet, RecvThread};
use crate::net_ui::{Order, UiLink};
use crate::netplay::{LinkSlot, NetPlay};
use crate::spectate_offer::{self, ListingInfo, OfferKit, OnewayCode, Parts};
use crate::spectate_refuse::{self, Refuser};
use crate::trial_summary::{Refusal, Route};

/// 監視の処理の1周の間隔。1周ごとにメニューの指示・ルームのイベント・接続の状態を見る。
const GAME_POLL: Duration = Duration::from_millis(50);

pub struct GameUi {
    pub link: Arc<UiLink>,
    pub clip: Box<dyn Clipboard>,
    /// ルームサーバーへ接続する設定（iniの`room_server`から）。`None`ならメニューはルームマッチの項目を出さないので指示も来ない。
    pub room: Option<RoomOptions>,
    /// 入ったルーム名を`room`に書き戻すini。`None`なら書かない。書くのは監視のスレッドだけ。
    pub ini_path: Option<PathBuf>,
    /// この起動の中で前に接続したときのsession。同じsessionのコードを貼られたら読まずに断る（`Event::Spent`）。最初の接続では空。
    /// 接続が終わってもクリップボードには前の相手のコードが残っていることがある。
    /// 読むと前の相手（もう別のコードで待っている）へ接続しに行き、30分の期限まで待ち続ける。
    pub spent: Vec<u32>,
    /// LANの接続のときの運び手（`lan_link`）との受け渡し。LANでなければ`None`。
    /// あるときは`clip`が運び手につながる`LanClip`になる。作成・入力・観戦コードの頼みもメニューではなく運び手から来る。
    pub lan: Option<Arc<LanBridge>>,
    /// 観戦コードのコピー（Ctrl+C）で書く利用者のクリップボード。LANの接続だけが持つ。`None`なら`clip`へ書く。
    pub spectate_clip: Option<Box<dyn Clipboard>>,
}

/// LANで相手のコードを読み始めてから接続が成立するまでの上限。越えたら「接続できませんでした」で終える。
const LAN_LINK_LIMIT: Duration = Duration::from_secs(45);

/// 一覧から選んだ相手より先に割り当てのルームへ入ってしまったときに相手を待つ長さ。越えたら一覧へ戻す。
/// サーバーは作った人へ`created`を送った直後に一覧を配信するので作った人がルームに入る前に選んで入れることがある。
const LOBBY_HOST_GRACE: Duration = Duration::from_secs(3);

/// 対戦は成立したが入室許可のチケットを受けていないときの文。ルームサーバーが古いか、チケットの鍵が設定されていない。
/// チケットは観戦用のルームに入るのにも一覧へ載せるのにも要るのでどちらもしない。
const NO_TICKET_OFFER: &str = "観戦の受付: 未作成（ルームサーバーが観戦用のルームの入室許可を未発行。サーバーが古いか未設定）。対戦は続きます。";
const NO_TICKET_REFUSE: &str = "このマッチは観戦を受け付けていません。ルームサーバーが観戦用のルームの入室許可を発行していないので、観戦拒否も返しません。";

/// LANの接続ではコードを作った・読んだというイベントを「接続の手順に入った」の1つにまとめる。元の文は「クリップボードにコピーしました」で、LANには合わない。
fn lan_event(e: Event) -> Event {
    match e {
        Event::Made | Event::ReplyMade | Event::PeerRead => Event::LanPeer,
        Event::Cancelled => Event::LanCancelled,
        e => e,
    }
}

struct RoomRun {
    conn: RoomConn,
    /// 入ったルームの名前。入り直すときにも使う。`Debug`に名前が出るので本ログに`{:?}`で書かない。
    name: RoomName,
    /// ルームに入った順で決まった側。`Joined`が届くまでは`None`。
    side: Option<CodeSide>,
    /// 相手がルームに来たかどうか（`room::Event::Matched`を受けたかどうか）。来た後に期限が切れたときは入り直さない（`room_rejoin`）。
    peer_came: bool,
    /// 始める側がルームへ渡した自分のコード。相手の返答コードを読むのに使う。
    sw: Option<Swapper>,
    /// セッションの設定を登録したかどうか。登録した後はルームの手順が失敗しても画面に出さない。接続できるかどうかはP2Pの側で決まる。
    placed: bool,
    /// ルーム名ごとの一覧から入ったルームのときだけ持つ。
    lobby: Option<LobbyMeet>,
    /// 選んだ相手が来るのを待つ期限（`LOBBY_HOST_GRACE`）。一覧から選んだ相手より先にルームへ入ったときだけ持つ。
    lobby_wait_until: Option<Instant>,
}

/// ルーム名ごとの一覧を通して入った割り当てのルームの情報。`Debug`に名前が出るので本ログに`{:?}`で書かない。
#[derive(Clone, Copy)]
struct LobbyMeet {
    /// 利用者が打ったルーム名。一覧はこの名前ごとにある。
    name: RoomName,
    /// サーバーが割り当てたルーム名。一覧に試合中として載せるときにも使う。
    room: LobbyRoom,
    /// 自分が一覧に募集を載せた側かどうか。falseなら一覧から相手を選んで入った側。
    created: bool,
}

/// 一覧に自分の募集を載せておくための接続。閉じると一覧から消えるので相手と会うまで持つ。
struct LobbyRun {
    conn: LobbyConn,
    /// 利用者が打ったルーム名。
    name: RoomName,
    /// 募集を載せる`create`を送ったかどうか。
    sent: bool,
}

pub(crate) struct GameWatcher {
    s: NetSettings,
    nonce: u64,
    own_cands: Candidates,
    /// 自分のコードと相手のコードを読むための状態。始める側か返す側かが決まるまでは`None`。
    sw: Option<Swapper>,
    /// 最後に読めた相手のコード。同じコードをもう一度貼られたら「もう読んでいます」と答える。
    accepted: Option<String>,
    slot: Arc<LinkSlot>,
    /// 本ログの文と、接続ごとの1行の材料（`CodeFacts`。選んだ項目・側・待った秒数）を貯める。
    shared: Arc<Shared>,
    timing: Timing,
    notify: Notify,
    mode: ModeCtx,
    ui: GameUi,
    glyphs: Vec<char>,
    t0: Instant,
    /// 待ち始めた時刻。「対戦コード作成」を選んだときか、作らずに「対戦コード入力」を選んだときから数える。
    /// 使えるコードが届かないまま`timing.window`が過ぎたら待ちをやめる（`check_window`）。
    started: Option<Instant>,
    note: Note,
    /// セッションの設定を登録したときのメニューの値。登録していなければ`None`。
    placed_shape: Option<MenuShape>,
    room: Option<RoomRun>,
    /// ルームか待ち列を入れ替えるたびに増える番号。1回のポーリングで受けたイベントを処理している途中で変わったら残りは古いルームのイベントなので捨てる。
    room_gen: u32,
    /// 前に自動で入り直した時刻。60秒空けるために見る（`should_rejoin`）。利用者がルームマッチを選び直すと`None`に戻す。
    last_rejoin: Option<Instant>,
    /// 観戦の受付に使う材料。`[spectate] enable = 1`で用意できたときだけある。接続したときに`start_casting`が取り出す。
    spectate: Option<OfferKit>,
    /// 観戦コードを作る材料。接続した後も持ち、頼まれるたびに作る（LANの観戦の申し込み・観戦コードのコピー）。
    oneway: Option<OnewayCode>,
    /// 自分のコードに載せるネットワーク種別のフラグ。ネットワークを開いたときに決まる（`start_game`）。
    nat: NatMark,
    /// 相手と会ったルームの名前。観戦用のルームの名前をここから導く。ルームを使わない経路では`None`。
    /// `Debug`に名前が出るので本ログに`{:?}`で書かない。
    met_room: Option<RoomName>,
    /// `met_room`で対戦が成立したときに受けた入室許可のチケット。観戦用のルームにhostとして入るときと一覧に載せるときに使う。ログに出さない。
    /// 古いサーバーと鍵のないサーバーはチケットを出さないので`met_room`があっても`None`のことがある。
    met_ticket: Option<SeatTicket>,
    /// 相手のコードに載っていた相手の名前。一覧に載せる1P・2Pの名前に使う。コードを読むまでは`None`。
    peer_name: Option<higanr_core::handshake::Name>,
    /// ランダムマッチの待ち列の接続。ペアになったら閉じて割り当てのルーム（`room`）に替わる。
    queue: Option<QueueConn>,
    /// ランダムマッチで待ち列に入った順。ランダムマッチの経路でなければ`None`、ペアになるまでは`Unknown`。
    /// サイドを乱数で決めるときにどちらを「先にいた人」とするかに使う（`place`）。
    random_order: Option<Arrival>,
    /// 前に自動で待ち列へ入り直した時刻。最短の間隔を空けるために見る（`should_requeue`）。利用者がランダムマッチを選び直すと`None`に戻す。
    last_requeue: Option<Instant>,
    /// 今の相手とランダムマッチで会ったかどうか。ホストなら進行中のランダムマッチの一覧に載せる（`start_casting`）。
    random_met: bool,
    /// 待ち列と一覧の接続に使うビルドの識別。製品では`update::wire_build()`。検査だけが替える。
    build: u32,
    /// LANで相手のコードを読み始めた時刻。`LAN_LINK_LIMIT`をここから数える。
    lan_started: Option<Instant>,
    /// 観戦者に断りを返すスレッド（`start_refusing`）。接続が終わったら`serve_linked`が止める。
    refuser: Option<Refuser>,
    /// ルーム名ごとの一覧に募集を載せている接続。`Order::LobbyCreate`から相手と会うまで持つ。
    lobby: Option<LobbyRun>,
    /// `lobby`を作り直すたびに増える番号。`lobby_tick`が古い接続のイベントを捨てるために見る。
    lobby_gen: u32,
    /// `met_room`がルーム名ごとの一覧から入ったルームのときだけ持つ。試合中として一覧に載せるのに使う。
    met_lobby: Option<LobbyMeet>,
    /// ルーム名ごとの一覧に試合中として載せるスレッド（`start_lobby_post`）。接続が終わったら`serve_linked`が止める。
    poster: Option<LobbyPoster>,
    /// 自分が募集して待っているルーム。メニューへ最後に渡した値。変わったときだけ渡すために持つ（`UiLink::set_own_lobby`）。
    own_lobby: Option<LobbyRoom>,
}

impl GameWatcher {
    #[allow(clippy::too_many_arguments)] // 引数をまとめる型を作っても使うのはここだけ
    pub(crate) fn new(
        s: &NetSettings,
        nonce: u64,
        own_cands: Candidates,
        slot: Arc<LinkSlot>,
        shared: Arc<Shared>,
        timing: Timing,
        notify: Notify,
        mode: ModeCtx,
        ui: GameUi,
    ) -> GameWatcher {
        // 連番は前の監視の処理が最後に書いた数の続きにする。再接続の後に同じ数を書くとメニューが変化に気付かない。
        let note = Note {
            seq: ui.link.note().map_or(0, |n| n.seq),
            ..Note::default()
        };
        GameWatcher {
            s: s.clone(),
            nonce,
            own_cands,
            sw: None,
            accepted: None,
            slot,
            shared,
            timing,
            notify,
            mode,
            ui,
            glyphs: ui_glyphs(),
            t0: Instant::now(),
            started: None,
            note,
            placed_shape: None,
            room: None,
            room_gen: 0,
            last_rejoin: None,
            spectate: None,
            oneway: None,
            nat: NatMark::UNKNOWN,
            met_room: None,
            met_ticket: None,
            peer_name: None,
            queue: None,
            random_order: None,
            last_requeue: None,
            random_met: false,
            build: wire_build(),
            lan_started: None,
            refuser: None,
            lobby: None,
            lobby_gen: 0,
            met_lobby: None,
            poster: None,
            own_lobby: None,
        }
    }

    pub(crate) fn set_nat(&mut self, nat: NatMark) {
        self.nat = nat;
    }

    pub(crate) fn set_spectate(&mut self, kit: OfferKit) {
        self.spectate = Some(kit);
    }

    pub(crate) fn set_oneway(&mut self, oneway: OnewayCode) {
        self.oneway = Some(oneway);
    }

    /// 接続したときに1回呼び、観戦を受け付けるか断るかを決める。監視のスレッドで呼ぶ。
    /// 観戦用のルームで受け付けるのは対戦のホストだけ。観戦用のルームの名前は会ったルームの名前から導くので、ルームマッチかランダムマッチで会った相手のときに限る。
    /// - 2人とも観戦を許可している: 観戦者を待つスレッドを作る（`spectate_offer`）。ランダムマッチなら進行中の一覧にも載せる
    /// - 許可がそろわないルームマッチ: 観戦者に断りを返すスレッドを作る（`spectate_refuse`）
    /// - 許可がそろわないランダムマッチ: 何も作らない。一覧に載らないので観戦用のルームの名前を知る人がいない
    ///
    /// 作らない理由は本ログに書く。ルーム名は書かない。
    pub(crate) fn start_casting(&mut self) {
        // 観戦の材料（`self.spectate`）があるかどうかを見るので下で取り出す前に呼ぶ。
        self.start_lobby_post();
        let kit = self.spectate.take();
        let Some(room) = self.met_room else {
            if kit.is_some() {
                self.log("観戦の受付: 未作成（対戦のルームマッチ・ランダムマッチで会った相手ではない。観戦用のルームの名を導けない）。");
            }
            return;
        };
        match self.slot.is_host() {
            Some(true) => {}
            Some(false) => {
                if kit.is_some() {
                    self.log("観戦の受付: 未作成（このマッチのゲストなのでホストが配る）。");
                }
                return;
            }
            None => {
                if kit.is_some() {
                    self.log_event("観戦の受付: 未作成（マッチの役が分からない）。");
                }
                return;
            }
        }
        if self.slot.may_list() != Some(true) {
            if self.random_met {
                if kit.is_some() {
                    self.log("このマッチは観戦を受け付けていません。");
                }
            } else {
                self.start_refusing(&room);
            }
            return;
        }
        // 2人とも許可しているのに材料がないのは用意に失敗したとき。理由はネットワークを開いたときの行に書いてある。
        let Some(kit) = kit else {
            return;
        };
        let Some(ticket) = self.met_ticket else {
            self.log_event(NO_TICKET_OFFER);
            return;
        };
        let listing = if self.random_met {
            match self.listing_info(&room, ticket) {
                Some(l) => Some(l),
                None => {
                    self.log_event(
                        "観戦の受付: 未作成（ランダムマッチの割り当てのルーム名を読めない）。",
                    );
                    return;
                }
            }
        } else {
            None
        };
        let listed = listing.is_some();
        match spectate_offer::spawn(kit, &room, ticket, listing) {
            Ok(()) => self.log_event(if listed {
                "観戦の受付を作りました。進行中のランダムマッチの一覧に載せます（観戦用のルームの名は割り当てのルーム名から導きます。名は記録しない）。"
            } else {
                "観戦の受付を作りました（観戦用のルームの名はルーム名から導きます。名は記録しない）。"
            }),
            Err(e) => self.log_problem(format!("{e}（観戦だけを使わない。対戦は続く）。")),
        }
    }

    /// 観戦用のルームで観戦者に断りを返すスレッドを作る。返さないと観戦者は断られたことが分からないまま待ち続ける。
    fn start_refusing(&mut self, room: &RoomName) {
        let Some(opts) = self.ui.room.clone() else {
            self.log("このマッチは観戦を受け付けていません。ルームサーバーが無いので観戦拒否も返しません。");
            return;
        };
        let Some(ticket) = self.met_ticket else {
            self.log_event(NO_TICKET_REFUSE);
            return;
        };
        match spectate_refuse::spawn(opts, room, ticket) {
            Ok(r) => {
                self.refuser = Some(r);
                self.log_event("このマッチは観戦を受け付けていません。観戦者には観戦拒否を返します（ルーム名は記録しません）。");
            }
            Err(e) => self.log_problem(format!(
                "{e}（観戦者に観戦拒否が届きません。対戦は続きます）。"
            )),
        }
    }

    /// 進行中のランダムマッチの一覧に載せる内容。`room`がサーバーの割り当てた形の名前でなければ`None`。
    fn listing_info(&self, room: &RoomName, ticket: SeatTicket) -> Option<ListingInfo> {
        let assigned = AssignedRoom::parse(room.as_str())?;
        let (p1, p2, mode, delay) = self.listing_shape();
        Some(ListingInfo {
            build: self.build,
            posting: Posting {
                room: assigned,
                p1,
                p2,
                mode,
                delay,
                cap: u8::try_from(MAX_SPECTATORS).unwrap_or(u8::MAX),
                ticket,
            },
        })
    }

    /// 一覧に載せる1Pの名前・2Pの名前・決まった同期方式・ディレイ。自分のサイドが分からなければ自分を1Pとする。
    /// 一覧に載せられない文字は置き換える（`WatchName::lossy`）。
    fn listing_shape(&self) -> (WatchName, WatchName, Mode, u8) {
        let own = WatchName::lossy(&self.s.name);
        let peer = WatchName::lossy(
            &self
                .peer_name
                .map(|n| String::from_utf8_lossy(n.as_bytes()).into_owned())
                .unwrap_or_default(),
        );
        let (p1, p2) = match self.slot.seat() {
            Some(Seat::P2) => (peer, own),
            _ => (own, peer),
        };
        let (mode, delay) = self.slot.shape().unwrap_or((Mode::Delay, 0));
        (p1, p2, mode, delay)
    }

    /// 本ログの行の頭に付ける経路の名前（ランダムマッチ・ルームマッチ・LAN）。コードの経路とまだ何も選んでいない間は「接続コード」。
    fn tag(&self) -> &'static str {
        match self.shared.facts_now().route {
            Some(r @ (Route::Random | Route::Room | Route::Lan)) => link_log::route_name(r),
            _ => higanr_core::net_menu::T_GROUP_CODE.ja,
        }
    }

    fn say(&mut self, s: &Say) {
        let secs = self.t0.elapsed().as_secs_f32();
        self.shared.count(s.kind, secs);
        let line = format!("{}（{secs:.1} 秒の時点）: {}", self.tag(), s.log);
        // 相手のコードを断った文は簡潔なログにも残す。
        if matches!(s.kind, Kind::Refused(_)) {
            crate::main_log::push(line.clone());
        }
        self.shared.note(line);
    }

    /// 失敗の文を詳細なログの「ネットワークの外」の行と簡潔なログの両方に残す。
    fn log_problem(&self, line: impl Into<String>) {
        let secs = self.t0.elapsed().as_secs_f32();
        let line = format!("{}（{secs:.1} 秒の時点）: {}", self.tag(), line.into());
        crate::main_log::push(line.clone());
        self.shared.note(line);
    }

    fn log(&self, line: impl Into<String>) {
        let secs = self.t0.elapsed().as_secs_f32();
        self.shared.note(format!(
            "{}（{secs:.1} 秒の時点）: {}",
            self.tag(),
            line.into()
        ));
    }

    /// 失敗ではないが簡潔なログにも残す文（待ち列に入った・相手が決まった・観戦の受付を始めたかどうかなど）。1回の接続で数行に収める。
    fn log_event(&self, line: impl Into<String>) {
        let secs = self.t0.elapsed().as_secs_f32();
        let line = format!("{}（{secs:.1} 秒の時点）: {}", self.tag(), line.into());
        crate::main_log::push(line.clone());
        self.shared.note(line);
    }

    /// 接続ごとの1行を両方のログに残す。行の頭は`link_log`が付ける。
    fn log_link(&self, line: String) {
        crate::main_log::push(line.clone());
        self.shared.note(line);
    }

    /// 選んだ項目とその時刻を記録する。待った秒数はこの時刻から数えるので同じ項目を続けている間は呼ばない。
    fn choose(&self, route: Route) {
        let secs = self.t0.elapsed().as_secs_f32();
        self.shared.update(|f| {
            f.route = Some(route);
            f.chosen_at = Some(secs);
            f.paired_at = None;
            f.queue_first = None;
            f.placed_side = None;
            f.host = None;
        });
    }

    /// 接続できないまま待ちが終わったときに接続ごとの1行を残す。項目を選んでいなければ書かない（観戦だけの起動など）。
    fn log_unconnected(&self, what: &str) {
        let facts = self.shared.facts_now();
        if facts.route.is_some() {
            let now = self.t0.elapsed().as_secs_f32();
            self.log_link(format!(
                "接続: {}",
                link_log::unconnected_line(&facts, what, now)
            ));
        }
    }

    fn event(&mut self, e: Event) {
        self.publish_event(e, true);
    }

    /// 観戦コードのコピー（Ctrl+C）の結果を知らせる。失敗してもLANの運び手は止めない。対戦は続いていて、運び手はLANの観戦の申し込みも受け続けるため。
    fn copy_event(&mut self, e: Event) {
        self.publish_event(e, false);
    }

    /// `ends_lan`: 失敗か取りやめのイベントのときにLANの運び手を止めるかどうか。
    fn publish_event(&mut self, e: Event, ends_lan: bool) {
        let mut e = e;
        if let Some(b) = self.ui.lan.clone() {
            e = lan_event(e);
            // LANでは待ちの状態を分けずに1つにまとめる。
            if matches!(
                self.note.state,
                CodeState::Offered | CodeState::Replied | CodeState::Linking
            ) {
                self.note.state = CodeState::LanLinking;
            }
            // 失敗か取りやめならLANの接続を終える。メニューを待つ前の状態に戻し、運び手を止める。
            // `ShapeLate`（登録した後に同期方式かディレイを変えた）は失敗ではないので除く。
            if ends_lan && ((e.is_trouble() && e != Event::ShapeLate) || e == Event::LanCancelled) {
                self.note.state = CodeState::Idle;
                self.lan_started = None;
                b.abort();
            }
        }
        self.note.event = e;
        // LANのホストが待機へ戻ると運び手も`Note`を書く。連番が同じだとメニューが変化に気付かないので最後に書かれた数の続きにする。
        let last = self.ui.link.note().map_or(self.note.seq, |n| n.seq);
        self.note.seq = last.wrapping_add(1);
        self.ui.link.publish(&self.note);
    }

    fn set_own(&mut self, text: &str, now: u64) {
        let (head, tail) = Note::edges_of(text);
        self.note.code_len = text.chars().count() as u32;
        self.note.head = head;
        self.note.tail = tail;
        self.note.since = now as u32;
    }

    /// LANの運び手からの頼みと運び手が決めた失敗を処理する。1周ごとに呼ぶ。
    fn lan_tick(&mut self) {
        let Some(b) = self.ui.lan.clone() else {
            return;
        };
        if let Some(ev) = b.take_failure() {
            self.lan_fail(ev);
            return;
        }
        while let Some(cmd) = b.take_cmd() {
            match cmd {
                // `LAN_LINK_LIMIT`は相手のコードを読むときから数えるのでここでは数え始めない。
                // 返答コードを待つ長さは運び手が決める。返答がなければ運び手が待機へ戻り、次の参加者のために作り直させる。
                BridgeCmd::Create => {
                    self.refresh_player_name();
                    self.create();
                }
                BridgeCmd::Paste => {
                    self.lan_started.get_or_insert_with(Instant::now);
                    self.paste();
                }
                BridgeCmd::WatchCode { src, id, via } => self.lan_watch_code(src, id, via),
            }
        }
        if self
            .lan_started
            .is_some_and(|t| t.elapsed() > LAN_LINK_LIMIT)
            && !self.slot.is_connected()
        {
            self.log("LAN: コードを受け渡してから成立しないまま上限が過ぎた");
            self.lan_fail(Event::LanNoLink);
        }
    }

    /// LANの接続を失敗として終える。登録したセッションの設定は接続できないものに替える。
    fn lan_fail(&mut self, ev: Event) {
        self.forget_code();
        self.event(ev);
    }

    /// LANの観戦の申し込みに答える。対戦のホストで観戦の許可がそろっていれば観戦コードを返し、ほかは断る。クリップボードには書かない。
    /// `via`: 申し込みを受けた受付用受信ソケットの番号。返答に付けて返す
    fn lan_watch_code(&mut self, src: std::net::SocketAddrV4, id: u32, via: usize) {
        let Some(b) = self.ui.lan.clone() else {
            return;
        };
        let allowed = self.slot.may_list() == Some(true);
        let answer = match (self.slot.is_host(), self.oneway.as_ref()) {
            (Some(true), Some(oneway)) if allowed => oneway
                .write(net_udp::now_unix())
                .map_err(|e| format!("観戦コードの作成不能: {e:?}")),
            (Some(true), Some(_)) => Err("2 人のどちらかが観戦を許可していません".to_string()),
            (Some(true), None) => Err("観戦の用意がありません".to_string()),
            (Some(false), _) => Err("このマッチのゲストなので配信しません".to_string()),
            (None, _) => Err("マッチの役が不明".to_string()),
        };
        match answer {
            Ok(text) => {
                self.log("LAN: 観戦の申し込みに観戦コードで答えました（コードは記録しません）。");
                b.post_watch_answer(src, id, via, Ok(text));
            }
            Err(why) => {
                self.log(format!("LAN: 観戦の申し込みを拒否しました（{why}）。"));
                b.post_watch_answer(src, id, via, Err(higanr_core::lan_proto::Why::WatchOff));
            }
        }
    }

    pub(crate) fn handle(&mut self, o: Order) {
        self.refresh_player_name();
        match o {
            Order::Create => self.create(),
            Order::Paste => self.paste(),
            Order::Cancel => self.cancel(),
            Order::Room => self.room_start(),
            Order::LobbyCreate => self.lobby_create_start(),
            Order::LobbyJoin => self.lobby_join_start(),
            Order::Random => self.random_start(),
            // 観戦者のネットワークはここでは開かない。メニューの決定は`UiOut::spectate_open`として入力の処理が受け、待っているだけの対戦側のネットワークを後始末してから開く（`script_win::request_spectate`）。
            // 開いた後の指示は観戦者のスレッド（`spectate_join`）が読む。ここに届くのは開くまでの短い間だけなので読み捨てる。
            Order::Spectate | Order::SpectateCancel => {}
            // 観戦コードを作れるのは対戦のホストだけ。どちらがホストになるかは接続するまで決まらない。接続した後は`serve_linked`が受ける。
            Order::SpectateCopy => {
                self.log("観戦コードをコピーしません（接続前に頼まれました）。");
            }
        }
    }

    /// 観戦コードを作って利用者のクリップボードへ書く（Ctrl+C）。期限は頼まれるたびに今から数え直す。監視のスレッドで呼ぶ。
    /// 書くのは2人とも観戦を許可している対戦のホストで、観戦の用意があるときだけ。使えないコードで利用者のクリップボードの中身を消さないため。
    /// コードの文字は本ログに書かない。
    fn copy_spectate_code(&mut self) {
        let allowed = self.slot.may_list() == Some(true);
        // 自分が許可していなければ左上の案内も出していないので画面には何も出さない。
        if !self.slot.list_wish() {
            self.log("観戦コードを作成しません（自分が観戦を許可していません）。");
            return;
        }
        if self.slot.watch_off() {
            self.log("観戦コードを作成しません（相手が観戦を許可していません）。");
            self.copy_event(Event::SpectateCodePeerOff);
            return;
        }
        match self.slot.is_host() {
            Some(true) => {}
            Some(false) => {
                self.log(
                    "観戦コードをコピーしません（このマッチのゲストです。ホストが配信します）。",
                );
                self.copy_event(Event::SpectateCodeHostOnly);
                return;
            }
            None => {
                self.log("観戦コードをコピーしません（マッチの役が不明）。");
                self.copy_event(Event::SpectateCodeHostOnly);
                return;
            }
        }
        let Some(oneway) = self.oneway.as_ref().filter(|_| allowed) else {
            self.log_problem(
                "観戦コードを作成できません（観戦者を受け付ける準備がありません。準備の失敗か、観戦の許可が未確定）。",
            );
            self.copy_event(Event::Internal);
            return;
        };
        let text = match oneway.write(net_udp::now_unix()) {
            Ok(t) => t,
            Err(e) => {
                self.log_problem(format!("観戦コードの作成不能（{e:?}）。"));
                self.copy_event(Event::Internal);
                return;
            }
        };
        let cands = oneway.candidates_len();
        let written = match self.spectate_clip() {
            Some(c) => c.write(&text),
            None => Err("LAN の接続で利用者のクリップボードを開けていません".to_string()),
        };
        match written {
            Ok(()) => {
                self.log(format!(
                    "観戦コードをクリップボードへコピーしました（{} 文字・候補 {cands} 件・期限 {}）。",
                    text.chars().count(),
                    code::span_text(code::DEFAULT_TTL_SECS)
                ));
                self.copy_event(Event::SpectateCodeCopied);
            }
            Err(e) => {
                self.log_problem(format!("観戦コードのクリップボードへのコピー不能（{e}）。"));
                self.copy_event(Event::SpectateCodeClipWrite);
            }
        }
    }

    /// 観戦コードを書く利用者のクリップボード。LANの接続では`clip`が運び手につながっているので`GameUi::spectate_clip`を使う。
    /// LANで利用者のクリップボードを開けていなければ`None`。
    fn spectate_clip(&mut self) -> Option<&mut dyn Clipboard> {
        match (self.ui.spectate_clip.as_mut(), self.ui.lan.is_some()) {
            (Some(c), _) => Some(c.as_mut()),
            (None, false) => Some(self.ui.clip.as_mut()),
            (None, true) => None,
        }
    }

    /// 接続した後の定期処理。ネットワークが終わるか止められるまで戻らない。
    /// - 観戦コードの頼みに答える。ほかの指示は読み捨てて数だけ本ログに残す（接続している間はメニューが開かないので来ない見込み）
    /// - ルームの接続を保ち、pingを送って同じルーム名を使用中にする
    ///
    /// 終わるときにルームの接続を閉じ、観戦を断るスレッドと一覧に載せるスレッドを止める。
    fn serve_linked(&mut self) {
        let mut ignored = 0u32;
        loop {
            if self.shared.stop.load(std::sync::atomic::Ordering::Relaxed) || self.slot.is_done() {
                break;
            }
            self.lan_tick();
            self.room_tick();
            while let Some(o) = self.ui.link.take_order() {
                if o == Order::SpectateCopy {
                    self.copy_spectate_code();
                } else {
                    ignored = ignored.saturating_add(1);
                }
            }
            std::thread::sleep(GAME_POLL);
        }
        if ignored > 0 {
            self.log(format!("接続後に読み捨てた指示 {ignored} 件"));
        }
        if let Some(mut r) = self.room.take() {
            r.conn.cancel();
            self.log("ルームサーバーとの接続を閉じました（ルーム名の使用中を解除）。");
        }
        if let Some(r) = self.refuser.take() {
            self.log(r.finish().text());
        }
        if let Some(p) = self.poster.take() {
            self.log(p.finish().text());
        }
    }

    /// メニューで決めたプレイヤー名を、次に作る接続コードとHELLOで名乗る名前にする。決めていなければiniの名前のまま。
    /// 名前は指示のリングバッファを通らないので指示を処理する前に毎回読む。
    /// 名前を変えられるのは何も待っていない間だけなので待っている途中で替わることはない。
    fn refresh_player_name(&mut self) {
        if let Some(n) = self.ui.link.player_name()
            && self.s.name != n.as_str()
        {
            self.s.name = n.as_str().to_string();
        }
    }

    fn create(&mut self) {
        self.leave_room();
        self.started = Some(Instant::now());
        self.choose(if self.ui.lan.is_some() {
            Route::Lan
        } else {
            Route::Create
        });
        let now = net_udp::now_unix();
        let Some((sw, session)) = self.new_offer(now) else {
            return self.event(Event::Internal);
        };
        let text = sw.own_text().unwrap_or_default().to_string();
        match self.ui.clip.write(&text) {
            Ok(()) => {
                // 新しい相手を待つので前の相手への接続とネットワーク種別のフラグを捨てる。
                self.drop_link();
                self.slot.set_peer_nat(None);
                self.sw = Some(sw);
                self.accepted = None;
                self.placed_shape = None;
                self.set_own(&text, now);
                self.note.state = CodeState::Offered;
                self.note.name = [0; higanr_core::net_menu::NAME_UNITS];
                self.log(format!(
                    "接続コード（始める側。session 0x{session:08X}・{} 文字）を作り、クリップボードへコピーした（有効期限 {}）",
                    text.chars().count(),
                    code::span_text(code::DEFAULT_TTL_SECS)
                ));
                self.event(Event::Made);
            }
            Err(e) => {
                self.log_problem(format!("クリップボードへのコピー不能（{e}）。"));
                self.event(Event::ClipWrite);
            }
        }
    }

    /// 始める側のコードを作る。自分の候補とネットワーク種別のフラグを載せる。
    fn offer_swapper(&self, secret: Secret, session: u32, now: u64) -> Result<Swapper, String> {
        Swapper::offer_with_nat(
            &self.s,
            self.nonce,
            self.own_cands,
            self.nat,
            secret,
            session,
            now,
        )
    }

    fn answer_swapper(&self) -> Swapper {
        Swapper::answer(&self.s, self.nonce, self.own_cands).with_nat(self.nat)
    }

    fn paste(&mut self) {
        self.leave_room();
        self.started.get_or_insert_with(Instant::now);
        // 自分のコードがなければ相手のコードに返答する側として始める。自分のコードへの返答を貼ったときは「対戦コード作成」を続けているので項目を記録し直さない。
        if self.sw.is_none() {
            let route = if self.ui.lan.is_some() {
                Route::Lan
            } else {
                Route::Paste
            };
            if self.shared.facts_now().route != Some(route) {
                self.choose(route);
            }
        }
        let text = match self.ui.clip.read() {
            Ok(Some(t)) => t,
            Ok(None) => {
                self.note.paste_len = 0;
                self.log("クリップボードが空");
                self.event(Event::Empty);
                return;
            }
            Err(e) => {
                self.log_problem(format!("クリップボードの読み取り不能（{e}）。"));
                self.event(Event::Unreadable);
                return;
            }
        };
        // 前後の空白（改行）とメモ帳が付けるBOMは文字数に数えない。`code`も読み飛ばす。
        let len = bare(&text).chars().count();
        self.note.paste_len = len as u32;
        if len < code::MIN_CODE_CHARS {
            self.log(format!(
                "貼られた文字が短すぎる（{len} 文字。接続コードは {} 文字以上）",
                code::MIN_CODE_CHARS
            ));
            self.event(Event::Short);
            return;
        }
        let now = net_udp::now_unix();
        // 側が決まっていなければ返す側として読む。断ったときは作った返す側を捨て、側が決まっていない状態に戻す。
        let created_answer = self.sw.is_none();
        let mut sw = self.sw.take().unwrap_or_else(|| self.answer_swapper());
        // 断ったコードをもう一度貼られたら同じ断りをもう一度出す。忘れずに渡すと`Step::Same`になり「もう読んでいます」と出てしまう。
        if self.accepted.as_deref() != Some(bare(&text)) {
            sw.forget_peer_seen();
        }
        // `Swapper`は同じコードかどうかをバイト列で比べる。改行やBOMの違いで別のコードにならないように除いてから渡す。
        match sw.on_peer_file(Some(bare(&text).as_bytes()), now) {
            Step::Same => {
                self.keep(sw);
                self.on_same();
            }
            Step::Refused(say) => {
                self.say(&say);
                let ev = event_of(say.kind);
                self.note_refusal(say.kind);
                if !created_answer {
                    self.keep(sw);
                }
                self.event(ev);
            }
            Step::Ready {
                link,
                my_code: _,
                note: _,
            } if self.ui.spent.contains(&link.handshake.session_id) => {
                // 前の接続で使ったコード。登録すると前の相手へ接続しに行ってしまう。
                self.log(format!(
                    "前回の接続で使ったコード（session 0x{:08X}）が貼られたので読みません。",
                    link.handshake.session_id
                ));
                if !created_answer {
                    self.keep(sw);
                }
                self.event(Event::Spent);
            }
            Step::Ready {
                link,
                my_code,
                note,
            } => self.ready(sw, *link, my_code, &note, &text, now),
        }
    }

    fn keep(&mut self, sw: Swapper) {
        self.sw = Some(sw);
    }

    fn on_same(&mut self) {
        let reply = self
            .sw
            .as_ref()
            .filter(|s| s.side() == CodeSide::Answer)
            .and_then(|s| s.own_text())
            .map(str::to_string);
        match reply {
            Some(r) => match self.ui.clip.write(&r) {
                Ok(()) => {
                    self.log("同じ始める側のコードをもう読んでいる。返すコードをもう一度クリップボードへコピーした");
                    self.event(Event::ReplyMade);
                }
                Err(e) => {
                    self.log_problem(format!("クリップボードへのコピー不能（{e}）。"));
                    self.event(Event::ClipWrite);
                }
            },
            None => {
                self.log("同じコードをもう読んでいる");
                self.event(Event::Same);
            }
        }
    }

    fn place(&mut self, sw: &Swapper, link: link::Config) {
        // 望む同期方式は登録する直前のメニューの値で決める。ここより後に変えてもこの接続では使わない。
        let pick = self.ui.link.shape();
        let wish = match self.mode.choose_pick(pick) {
            Some((choice, lines)) => {
                for l in lines {
                    self.log(l);
                }
                Some(choice.wish)
            }
            None => None,
        };
        // サイドの希望とどちらが先にいたか。サイドを乱数で決めるときに使う（`seat_pick`）。
        let seat = SeatAsk {
            wish: self
                .ui
                .link
                .seat()
                .unwrap_or_else(|| crate::script_win::initial_seat(&self.s)),
            // ランダムマッチでは待ち列に先に入った人が先。ルームに先に着いた人とは限らない。
            // ほかの経路では始める側が先。ルームなら先に入った人、クリップボードなら「対戦コード作成」を選んだ人になる。
            // `Spectate`と`Game`は来ない。来たら`Unknown`にする（ホストを先とみなす）。
            arrival: self
                .random_order
                .filter(|a| *a != Arrival::Unknown)
                .unwrap_or(match sw.side() {
                    CodeSide::Offer => Arrival::First,
                    CodeSide::Answer => Arrival::Second,
                    CodeSide::Spectate | CodeSide::Game => Arrival::Unknown,
                }),
        };
        self.log(format!(
            "席の希望を名乗る: {:?}（{:?}。First = ルームに先にいた・コードを作った側）",
            seat.wish, seat.arrival
        ));
        // 対戦のホストになったときに使い始めるディレイ。メニューの値、なければiniの値。ゲームのスレッドが接続したtickに読む。
        let named = wish.map_or(Mode::Delay, |w| w.mode);
        let start = self.mode.start_delay(self.ui.link.start_delay(), named);
        self.slot.set_start(start);
        self.log(format!("接続前の遅延: {start:?}（None は未決定）"));
        self.slot.set_peer_nat(sw.peer_nat());
        let side = sw.side();
        self.shared.update(|f| f.placed_side = Some(side));
        // 観戦を許可するかどうかはHELLOで相手に伝える。観戦を受け付けるのは2人とも許可したときだけ。
        self.slot.set_list_wish(self.s.spectate.is_some());
        // ホストは穴あけしやすく上りの速い方にする（`higanr_core::host_pick`）。
        // iniで役割の乱数を決めた接続（LANと台本の実行）ではその乱数でホストが決まるので使わない。
        self.slot
            .set_host_pick(self.s.role_nonce.is_none().then_some(self.nat));
        // ゲームのスレッドはこの登録を見てから上で設定した値を読む。登録は最後にする。
        self.slot.offer_with_seat(link, wish, Some(seat));
        self.placed_shape = Some((pick, self.ui.link.start_delay()));
        // 相手の名前のうち画面の文字の表にない文字は「?」にする。
        let glyphs = &self.glyphs;
        let peer_name = sw
            .peer_name()
            .unwrap_or(higanr_core::handshake::Name::EMPTY);
        self.note.name = sanitize_name(peer_name.as_bytes(), |c| glyphs.binary_search(&c).is_ok());
        self.peer_name = Some(peer_name);
    }

    fn ready(
        &mut self,
        sw: Swapper,
        link: link::Config,
        my_code: Option<String>,
        note: &Say,
        text: &str,
        now: u64,
    ) {
        self.place(&sw, link);
        self.accepted = Some(bare(text).to_string());
        let side = sw.side();
        self.keep(sw);
        self.say(note);
        match (side, my_code) {
            (CodeSide::Answer, Some(reply)) => {
                self.set_own(&reply, now);
                self.note.state = CodeState::Replied;
                match self.ui.clip.write(&reply) {
                    Ok(()) => self.event(Event::ReplyMade),
                    Err(e) => {
                        self.log_problem(format!("クリップボードへのコピー不能（{e}）。"));
                        self.event(Event::ClipWrite);
                    }
                }
            }
            _ => {
                self.note.state = CodeState::Linking;
                self.event(Event::PeerRead);
            }
        }
    }

    /// 作ったコードと読んだコードを忘れて待つ前に戻す。登録したセッションの設定も接続できないものに替える。
    fn forget_code(&mut self) {
        self.slot.set_peer_nat(None);
        self.sw = None;
        self.accepted = None;
        self.started = None;
        self.placed_shape = None;
        self.drop_link();
    }

    /// 登録したセッションの設定を、相手の候補がなくて接続できない設定に替える。相手のない設定なら何もしない。
    /// 接続し始めたセッションだけを止める方法はないので設定ごと替える。
    fn drop_link(&mut self) {
        if self.slot.has_peer() {
            let session = draw_session().unwrap_or(0);
            let secret = net_udp::draw_secret().unwrap_or(Secret([0; 16]));
            self.slot.offer_with_mode(
                link::Config {
                    handshake: self.s.handshake_config(session, self.nonce),
                    secret,
                    peers: Candidates::EMPTY,
                    // 候補がないので何も送受信せず、この種は使われない。それでも推測できる決まった値にはしない。
                    key_seed: net_udp::draw_key_seed()
                        .unwrap_or(higanr_core::seal::KeySeed([0; 32])),
                },
                None,
            );
        }
    }

    fn cancel(&mut self) {
        let ev = match (self.note.state.is_room(), self.note.random) {
            (true, true) => Event::RandomCancelled,
            (true, false) => Event::RoomCancelled,
            (false, _) => Event::Cancelled,
        };
        self.leave_room();
        self.forget_code();
        self.note.state = CodeState::Idle;
        self.note.name = [0; NAME_UNITS];
        self.log("待ちを取りやめた");
        self.log_unconnected("待ちを取りやめました");
        self.event(ev);
    }

    // ---- ルームの経路 ----

    /// ルーム・一覧・待ち列をやめる。別の操作を始める前に呼ぶ。
    /// 登録したセッションの設定は変えない。要るときは呼び手が登録し直すか`forget_code`を呼ぶ。
    fn leave_room(&mut self) {
        // 会った相手の情報も忘れる。観戦の受付はこのルーム名とチケットを使う。
        self.met_room = None;
        self.met_ticket = None;
        self.met_lobby = None;
        self.random_met = false;
        if let Some(mut l) = self.lobby.take() {
            l.conn.cancel();
            self.log("ルーム名ごとの一覧の待機をやめた（別の操作が選ばれた）");
        }
        if let Some(mut q) = self.queue.take() {
            q.cancel();
            self.log("ランダムマッチの待ち列をやめた（別の操作が選ばれた）");
        }
        if let Some(mut r) = self.room.take() {
            r.conn.cancel();
            self.log("ルームの待ちをやめた（別の操作が選ばれた）");
        }
        self.random_order = None;
        self.note.random = false;
        if self.note.state.is_room() {
            self.note.state = CodeState::Idle;
        }
        self.sync_own_lobby();
    }

    fn room_end(&mut self, ev: Event) {
        if let Some(mut l) = self.lobby.take() {
            l.conn.cancel();
        }
        if let Some(mut r) = self.room.take() {
            r.conn.cancel();
        }
        self.sync_own_lobby();
        self.note.state = CodeState::Idle;
        self.event(ev);
    }

    fn room_name_bad(&mut self, why: RoomNameWhy, reason: &str) {
        self.note.room_why = why;
        self.log(format!(
            "ルーム名を断った（{reason}。ルーム名は記録しない）"
        ));
        self.event(Event::RoomNameBad);
    }

    /// 入ったルーム名をiniの`room`に書く（名は本ログに書かない）。
    fn remember_room(&self, name: &RoomBuf) {
        let Some(path) = self.ui.ini_path.as_deref() else {
            return;
        };
        match ini_save::remember_room(path, name) {
            Ok(_) => self.log("入ったルーム名を ini の room に書いた（名は記録しない）"),
            Err(e) => self.log(format!("入ったルーム名を ini に書けない: {e}")),
        }
    }

    /// ルームに入る指示に要るもの（サーバーの設定・iniに書き戻す名前・検証済みのルーム名）をそろえる。足りなければメニューに知らせて`None`を返す。
    fn room_order(&mut self) -> Option<(RoomOptions, RoomBuf, RoomName)> {
        let Some(opts) = self.ui.room.clone() else {
            self.log_problem(
                "ルームサーバーの設定（room_server）が無いのに、対戦のルームマッチが選ばれました。",
            );
            self.event(Event::Internal);
            return None;
        };
        let Some(buf) = self.ui.link.room_name() else {
            // メニューは名前を設定してから指示を送る（`UiLink::send`）のでここには来ない見込み。
            self.room_name_bad(RoomNameWhy::Empty, "ルーム名が置かれていない");
            return None;
        };
        // メニューも`RoomName::parse`で調べているがここでも調べる。
        match buf.parse() {
            Ok(n) => Some((opts, buf, n)),
            // `RoomNameError`のDebugは位置と数だけで、名の文字を含まない。
            Err(e) => {
                self.room_name_bad(RoomNameWhy::of(e), &format!("{e:?}"));
                None
            }
        }
    }

    /// 待っている間に左上に出すもの（ルーム名と待ち始めた時刻）を設定する。
    fn begin_room_wait(&mut self, name: &RoomName) {
        let glyphs = &self.glyphs;
        self.note.room = sanitize_room(name.as_str(), |c| glyphs.binary_search(&c).is_ok());
        // 左上の「待った時間」の起点。期限が切れて自動で入り直しても変えない。
        self.note.since = net_udp::now_unix() as u32;
        self.last_rejoin = None;
        self.note.name = [0; NAME_UNITS];
        self.note.state = CodeState::RoomJoining;
    }

    /// 「ルームマッチ」: メニューで決めたルーム名のルームへ接続し始める。接続が済むのは待たない。
    fn room_start(&mut self) {
        let Some((opts, buf, name)) = self.room_order() else {
            return;
        };
        if let Some(r) = self.room.as_ref().filter(|r| !r.placed) {
            if r.name == name && self.random_order.is_none() {
                // 同じルームでもう待っている。入り直すと先に入って待っている側でなくなるので何もしない。
                self.log("もう同じルームで待っているので、ルームマッチの指示を読み捨てた");
                return;
            }
            self.leave_room();
        }
        if self.queue.is_some() || self.random_order.is_some() || self.lobby.is_some() {
            // ランダムマッチ（待ち列・割り当てのルーム・登録した後のどれでも）か一覧の待機をやめて移る。
            self.leave_room();
        }
        // 前の経路で作ったコードと読んだコードを忘れ、登録したセッションの設定も接続できないものに替える。
        self.forget_code();
        let conn = match RoomConn::start(&opts, &name) {
            Ok(c) => c,
            Err(e) => {
                self.log_problem(e);
                self.event(Event::Internal);
                return;
            }
        };
        // ルーム名をiniに書くのは接続を始められた後。打ち間違いなどで始められなかった名前を次の入力の初めの値にしないため。
        self.remember_room(&buf);
        self.begin_room_wait(&name);
        self.enter_room(conn, name, None);
        self.choose(Route::Room);
        self.log("ルームサーバーへの接続を開始しました（ルーム名は記録しません）。");
        self.event(Event::RoomJoining);
    }

    /// 接続を始めたルームを今のルームにする。側や相手はまだ決まっていない。
    fn enter_room(&mut self, conn: RoomConn, name: RoomName, lobby: Option<LobbyMeet>) {
        self.room_gen = self.room_gen.wrapping_add(1);
        self.room = Some(RoomRun {
            conn,
            name,
            side: None,
            peer_came: false,
            sw: None,
            placed: false,
            lobby,
            lobby_wait_until: None,
        });
    }

    /// 今のルームの接続を閉じて同じルーム名で入り直す。画面は「待っている」のまま。入り直せなければ失敗として終える。
    /// `timed_out`: ルームの期限が切れたための入り直しかどうか。trueなら時刻を記録し、次の入り直しまで間隔を空ける（`should_rejoin`）
    fn reenter_room(&mut self, timed_out: bool, done: &str) {
        let Some(mut old) = self.room.take() else {
            return;
        };
        old.conn.cancel();
        let Some(opts) = self.ui.room.clone() else {
            return self.room_end(Event::Internal);
        };
        match RoomConn::start(&opts, &old.name) {
            Ok(conn) => {
                if timed_out {
                    self.last_rejoin = Some(Instant::now());
                }
                self.enter_room(conn, old.name, old.lobby);
                self.log(done);
            }
            Err(e) => {
                self.log_problem(e);
                self.room_end(Event::Internal);
            }
        }
    }

    // ---- ルーム名ごとの一覧の経路 ----
    //
    // 募集する側と選んで入る側がいる。どちらも割り当てのルーム（`r.…`）に入り、その後の手順はルーム名で入ったルームと同じ。
    // - 募集する側: 一覧に接続して`create`を送り、割り当てられたルームで待つ。一覧の接続は相手と会うまで持ち続ける
    // - 選んで入る側: 一覧で待機中の行を選び、その行のルームへ入る
    //
    // 割り当てのルーム名は画面にもログにも出さない。iniの`room`に書くのは利用者が打ったルーム名。

    /// 「対戦を募集する」: 打ったルーム名の一覧へ接続し始める。接続が済むのは待たない。募集を載せるのは最初の一覧が届いたとき（`lobby_listed`）。
    fn lobby_create_start(&mut self) {
        let Some((opts, buf, name)) = self.room_order() else {
            return;
        };
        let waiting = self.lobby.as_ref().is_some_and(|l| l.name == name)
            || self
                .room
                .as_ref()
                .is_some_and(|r| !r.placed && r.lobby.is_some_and(|m| m.created && m.name == name));
        if waiting {
            // 2件目を載せると同じ人の行が一覧に2つ並ぶ。
            self.log("もう同じルーム名の一覧で待っているので、対戦を募集する指示を読み捨てた");
            return;
        }
        self.leave_room();
        self.forget_code();
        if let Err(e) = self.lobby_connect(&opts, name) {
            self.log_problem(e);
            self.event(Event::Internal);
            return;
        }
        self.remember_room(&buf);
        self.begin_room_wait(&name);
        self.choose(Route::Room);
        self.log(
            "ルーム名ごとの一覧への接続を開始しました（対戦を募集する。ルーム名は記録しません）。",
        );
        self.event(Event::RoomJoining);
    }

    fn lobby_connect(&mut self, opts: &RoomOptions, name: RoomName) -> Result<(), String> {
        let conn = LobbyConn::start_lobby(opts, self.build, &name)?;
        self.lobby_gen = self.lobby_gen.wrapping_add(1);
        self.lobby = Some(LobbyRun {
            conn,
            name,
            sent: false,
        });
        Ok(())
    }

    /// 一覧で待機中の行を選んだ: その行の割り当てのルームへ入り始める。接続が済むのは待たない。
    fn lobby_join_start(&mut self) {
        let Some((opts, buf, name)) = self.room_order() else {
            return;
        };
        let Some(room) = self.ui.link.lobby_pick() else {
            // メニューはルーム名を設定してから指示を送るのでここには来ない見込み。
            self.log_problem(
                "一覧から選んだ行が置かれていないのに、一覧の行から入る指示が来ました。",
            );
            self.event(Event::Internal);
            return;
        };
        if self
            .room
            .as_ref()
            .is_some_and(|r| !r.placed && r.lobby.is_some_and(|m| m.created && m.room == room))
        {
            // 自分の募集の行を選んだ。入ると自分の待ちをやめることになる。
            self.log("自分が待っている一覧の行が選ばれたので、指示を読み捨てた");
            return;
        }
        self.leave_room();
        self.forget_code();
        let conn = match RoomConn::start(&opts, &room.name()) {
            Ok(c) => c,
            Err(e) => {
                self.log_problem(e);
                self.event(Event::Internal);
                return;
            }
        };
        self.remember_room(&buf);
        self.begin_room_wait(&name);
        let meet = LobbyMeet {
            name,
            room,
            created: false,
        };
        self.enter_room(conn, room.name(), Some(meet));
        self.choose(Route::Room);
        self.log("一覧から選んだ相手のルームへの接続を開始しました（ルーム名は記録しません）。");
        self.event(Event::RoomJoining);
    }

    /// 一覧で相手を選んで入ったルームにいて、まだ相手のコードを読んでいないかどうか。
    fn lobby_joining(&self) -> bool {
        self.room
            .as_ref()
            .is_some_and(|r| !r.placed && r.lobby.is_some_and(|m| !m.created))
    }

    /// 選んだ相手がもう待っていなかった。入室をやめてメニューを一覧へ戻す（`Event::LobbyGone`）。
    fn lobby_gone(&mut self, why: &str) {
        if let Some(mut r) = self.room.take() {
            r.conn.cancel();
        }
        // 同じポーリングで受けた残りのイベント（失敗など）がこの知らせを上書きしないように古いルームのものとして捨てさせる。
        self.room_gen = self.room_gen.wrapping_add(1);
        self.note.state = CodeState::Idle;
        self.log_event(format!("{why}ので、一覧へ戻します。"));
        self.event(Event::LobbyGone);
    }

    fn lobby_tick(&mut self) {
        let Some(l) = self.lobby.as_mut() else {
            return;
        };
        let evs = l.conn.poll();
        let notes = l.conn.take_notes();
        let gen_now = self.lobby_gen;
        for n in notes {
            self.log_problem(format!("ルーム名ごとの一覧との通信: {n:?}"));
        }
        for e in evs {
            if self.lobby_gen != gen_now || self.lobby.is_none() {
                // 途中で一覧の接続を作り直したか閉じた。残りは古い接続のイベントなので捨てる。
                break;
            }
            match e {
                LobbyEvent::List { .. } => self.lobby_listed(),
                LobbyEvent::Created { room } => self.lobby_created(room),
                LobbyEvent::Failed(f) => self.lobby_failed(f),
            }
        }
        if self.lobby.as_ref().is_some_and(|l| l.conn.is_finished()) {
            self.lobby = None;
        }
    }

    /// 一覧が届いた。まだ載せていなければ自分の募集を載せる。
    fn lobby_listed(&mut self) {
        let own = WatchName::lossy(&self.s.name);
        let Some(l) = self.lobby.as_mut() else {
            return;
        };
        if l.sent {
            return;
        }
        // 送れなかった失敗は次のポーリングで届く。
        l.sent = l.conn.create(&own);
        if l.sent {
            self.log("ルーム名ごとの一覧へ待機中の1件として載せる文を送った");
        }
    }

    /// 自分の募集が一覧に載った。割り当てられたルームへ入って待つ。一覧の接続は閉じない。
    fn lobby_created(&mut self, room: LobbyRoom) {
        let Some(name) = self.lobby.as_ref().map(|l| l.name) else {
            return;
        };
        let Some(opts) = self.ui.room.clone() else {
            return self.room_end(Event::Internal);
        };
        match RoomConn::start(&opts, &room.name()) {
            Ok(conn) => {
                let meet = LobbyMeet {
                    name,
                    room,
                    created: true,
                };
                self.enter_room(conn, room.name(), Some(meet));
                self.sync_own_lobby();
                self.log_event(
                    "ルーム名ごとの一覧に載りました。割り当てのルームへ入って待ちます（ルーム名は記録しない）。",
                );
            }
            Err(e) => {
                self.log_problem(e);
                self.room_end(Event::Internal);
            }
        }
    }

    /// 自分が募集して待っているルーム。相手のコードを読んだ後は`None`。
    fn own_lobby_room(&self) -> Option<LobbyRoom> {
        self.room
            .as_ref()
            .filter(|r| !r.placed)
            .and_then(|r| r.lobby)
            .filter(|m| m.created)
            .map(|m| m.room)
    }

    /// メニューへ渡す「自分が募集して待っているルーム」を今の状態に合わせる。
    fn sync_own_lobby(&mut self) {
        self.publish_own_lobby(self.own_lobby_room());
    }

    fn clear_own_lobby(&mut self) {
        self.publish_own_lobby(None);
    }

    fn publish_own_lobby(&mut self, want: Option<LobbyRoom>) {
        if want != self.own_lobby {
            self.ui.link.set_own_lobby(want.as_ref());
            self.own_lobby = want;
        }
    }

    /// 一覧の接続が終わった。相手がもうルームに来ていれば対戦を続ける。
    fn lobby_failed(&mut self, f: Failure) {
        let room = self.room.as_ref().map(|r| (r.peer_came, r.placed));
        if room.is_some_and(|(came, placed)| came || placed) {
            self.lobby = None;
            self.log(format!(
                "ルーム名ごとの一覧の接続が閉じました（{f:?}）が、相手はもうルームに来ています。"
            ));
            return;
        }
        let s = Situation {
            first_in: true,
            peer_came: false,
            placed: false,
            since_last_rejoin_secs: self.last_rejoin.map(|t| t.elapsed().as_secs()),
        };
        if should_rejoin(f, &s) {
            return self.lobby_recreate("一覧の待機中の1件の期限が切れた");
        }
        if let Failure::RateLimited { retry_after_secs } = f {
            self.note.retry_secs = u16::try_from(retry_after_secs).unwrap_or(u16::MAX);
        }
        self.log_problem(format!("ルーム名ごとの一覧で待てませんでした: {f:?}"));
        // 一覧の件数の上限（`list_full`）と一覧に接続できる数の上限（409）は一覧用の文にする。ほかはルームの失敗と同じ文。
        self.room_end(if matches!(f, Failure::ListFull | Failure::RoomFull) {
            Event::LobbyFull
        } else {
            room_failure_event(f)
        });
    }

    /// 一覧の接続か割り当てのルームの期限が切れたので募集を載せ直す。割り当てのルーム名は新しくなる。画面は待機中のまま。
    fn lobby_recreate(&mut self, why: &str) {
        let name = self
            .lobby
            .as_ref()
            .map(|l| l.name)
            .or_else(|| self.room.as_ref().and_then(|r| r.lobby).map(|m| m.name));
        if let Some(mut l) = self.lobby.take() {
            l.conn.cancel();
        }
        if let Some(mut r) = self.room.take() {
            r.conn.cancel();
        }
        let (Some(name), Some(opts)) = (name, self.ui.room.clone()) else {
            return self.room_end(Event::Internal);
        };
        match self.lobby_connect(&opts, name) {
            Ok(()) => {
                self.last_rejoin = Some(Instant::now());
                self.log(format!(
                    "{why}ので、ルーム名ごとの一覧へ作り直した（ルーム名は記録しない）"
                ));
            }
            Err(e) => {
                self.log_problem(e);
                self.room_end(Event::Internal);
            }
        }
    }

    /// ルーム名ごとの一覧で会ったマッチを試合中として一覧に載せるスレッドを作る。載せるのは対戦のホストだけ。
    /// 観戦の許可がそろわないマッチも観戦不可（`watch: false`）で載せる。
    /// ホストかどうか分からないときとチケットがないとき（古いサーバーなど）は載せない。
    fn start_lobby_post(&mut self) {
        let Some(lobby) = self.met_lobby else {
            return;
        };
        if self.slot.is_host() != Some(true) {
            return;
        }
        let Some(opts) = self.ui.room.clone() else {
            return;
        };
        let Some(ticket) = self.met_ticket else {
            self.log_event(
                "ルーム名ごとの一覧: 試合中として載せません（ルームサーバーが入室許可を未発行）。",
            );
            return;
        };
        // 許可がそろっていても受付の材料がなければ（用意に失敗したときなど）観戦者を受けられないので観戦不可にする。
        let watch = self.slot.may_list() == Some(true) && self.spectate.is_some();
        let watchers = if watch {
            self.spectate.as_ref().map(|k| Arc::clone(k.shared()))
        } else {
            None
        };
        let (p1, p2, mode, delay) = self.listing_shape();
        let posting = LobbyPosting {
            room: lobby.room,
            p1,
            p2,
            mode,
            delay,
            watch,
            cap: u8::try_from(MAX_SPECTATORS).unwrap_or(u8::MAX),
            ticket,
        };
        match lobby_post::spawn(opts, self.build, lobby.name, posting, watchers) {
            Ok(p) => {
                self.poster = Some(p);
                self.log_event(if watch {
                    "ルーム名ごとの一覧に試合中として載せます（ルーム名は記録しない）。"
                } else {
                    "ルーム名ごとの一覧に試合中（観戦不可）として載せます（ルーム名は記録しない）。"
                });
            }
            Err(e) => self.log_problem(format!("{e}（対戦は続く）。")),
        }
    }

    // ---- ランダムマッチの経路 ----
    //
    // 待ち列（`room_queue`）に入り、ペアになったら割り当てられたルームへ入る。その後の手順はルーム名で入ったルームと同じ。
    // 割り当てのルーム名は画面・ログ・iniの`room`のどれにも出さない。

    /// 「ランダムマッチ」: 待ち列へ接続し始める。接続が済むのは待たない。
    fn random_start(&mut self) {
        let Some(opts) = self.ui.room.clone() else {
            self.log_problem(
                "ルームサーバーの設定（room_server）が無いのに、ランダムマッチが選ばれました。",
            );
            self.event(Event::Internal);
            return;
        };
        if self.random_order.is_some()
            && (self.queue.is_some() || self.room.as_ref().is_some_and(|r| !r.placed))
        {
            // もう待っている。入り直すと待ち列の順番が後ろになるので何もしない。
            self.log("もうランダムマッチで待っているので、ランダムマッチの指示を読み捨てた");
            return;
        }
        self.leave_room();
        self.forget_code();
        let queue = match QueueConn::start_queue(&opts, self.build) {
            Ok(q) => q,
            Err(e) => {
                self.log_problem(e);
                self.event(Event::Internal);
                return;
            }
        };
        self.queue = Some(queue);
        self.random_order = Some(Arrival::Unknown);
        self.last_requeue = None;
        self.choose(Route::Random);
        self.note.random = true;
        self.note.room = [0; ROOM_UNITS];
        self.note.name = [0; NAME_UNITS];
        // 左上の「待った時間」の起点。待ち列の期限が切れて自動で入り直しても変えない。
        self.note.since = net_udp::now_unix() as u32;
        self.note.state = CodeState::RoomJoining;
        self.room_gen = self.room_gen.wrapping_add(1);
        self.log(
            "ランダムマッチの待ち列への接続を開始しました（ルーム名は割り当てられるため、記録しません）。",
        );
        self.event(Event::RoomJoining);
    }

    /// ランダムマッチの待ちを失敗として終える。
    fn random_end(&mut self, ev: Event) {
        if let Some(mut q) = self.queue.take() {
            q.cancel();
        }
        self.room_end(ev);
    }

    /// 待ち列へ入り直す。待ち列の期限が切れたときと割り当てのルームで相手が揃わなかったときに呼ぶ。画面は待機中のまま。
    fn random_requeue(&mut self, why: &str) {
        if let Some(mut r) = self.room.take() {
            r.conn.cancel();
        }
        if let Some(mut q) = self.queue.take() {
            q.cancel();
        }
        let Some(opts) = self.ui.room.clone() else {
            return self.random_end(Event::Internal);
        };
        match QueueConn::start_queue(&opts, self.build) {
            Ok(q) => {
                self.queue = Some(q);
                self.random_order = Some(Arrival::Unknown);
                self.last_requeue = Some(Instant::now());
                self.shared.update(|f| {
                    f.paired_at = None;
                    f.queue_first = None;
                });
                self.room_gen = self.room_gen.wrapping_add(1);
                self.note.name = [0; NAME_UNITS];
                self.note.state = CodeState::RoomWaiting;
                self.log(format!("{why}ので、ランダムマッチの待ち列へ入り直した"));
                self.event(Event::RoomWaiting);
            }
            Err(e) => {
                self.log_problem(e);
                self.random_end(Event::Internal);
            }
        }
    }

    fn queue_tick(&mut self) {
        let Some(q) = self.queue.as_mut() else {
            return;
        };
        let evs = q.poll();
        let notes = q.take_notes();
        let gen_now = self.room_gen;
        for n in notes {
            self.log_problem(format!("ランダムマッチの待ち列との通信: {n:?}"));
        }
        for e in evs {
            if self.room_gen != gen_now {
                // 途中で待ち列へ入り直したかペアになった。残りは古い待ち列のイベントなので捨てる。
                break;
            }
            match e {
                QueueEvent::Queued { expires_at } => self.queue_joined(expires_at),
                QueueEvent::Paired { room, first } => self.queue_paired(room, first),
                QueueEvent::Failed(f) => self.queue_failed(f),
            }
        }
        if self.queue.as_ref().is_some_and(|q| q.is_finished()) {
            self.queue = None;
        }
    }

    fn queue_joined(&mut self, expires_at: u64) {
        let now = net_udp::now_unix();
        let ttl = higanr_core::room_queue::RANDOM_QUEUE_TTL_MS / 1000;
        // 本ログに出す目安。時計のずれで残りが0以下か期限より長く見えたら期限の長さを出す。期限を切るのはサーバーとcore。
        let left = expires_at
            .checked_sub(now)
            .filter(|l| *l > 0 && *l <= ttl)
            .unwrap_or(ttl);
        self.note.state = CodeState::RoomWaiting;
        self.log_event(format!(
            "待ち列に入りました（待ち列の期限まで {left} 秒）。"
        ));
        self.event(Event::RoomWaiting);
    }

    fn queue_paired(&mut self, room: AssignedRoom, first: bool) {
        self.queue = None;
        let Some(opts) = self.ui.room.clone() else {
            return self.room_end(Event::Internal);
        };
        let name = room.name();
        match RoomConn::start(&opts, &name) {
            Ok(conn) => {
                self.random_order = Some(if first {
                    Arrival::First
                } else {
                    Arrival::Second
                });
                self.enter_room(conn, name, None);
                let secs = self.t0.elapsed().as_secs_f32();
                self.shared.update(|f| {
                    f.paired_at = Some(secs);
                    f.queue_first = Some(first);
                });
                self.log_event(format!(
                    "相手が決まりました（待ち列に{}入った側）。割り当てのルームへ入ります（ルーム名は記録しない）。",
                    if first { "先に" } else { "後から" }
                ));
            }
            Err(e) => {
                self.log_problem(e);
                self.room_end(Event::Internal);
            }
        }
    }

    fn queue_failed(&mut self, f: Failure) {
        let since = self.last_requeue.map(|t| t.elapsed().as_secs());
        if should_requeue(f, false, since) {
            return self.random_requeue("待ち列の期限が切れた");
        }
        if let Failure::RateLimited { retry_after_secs } = f {
            self.note.retry_secs = u16::try_from(retry_after_secs).unwrap_or(u16::MAX);
        }
        self.log_problem(format!("ランダムマッチの待ち列で待てませんでした: {f:?}"));
        self.random_end(room_failure_event(f));
    }

    fn room_tick(&mut self) {
        let Some(r) = self.room.as_mut() else {
            return;
        };
        let evs = r.conn.poll();
        let notes = r.conn.take_notes();
        for n in notes {
            self.log_problem(format!("ルームサーバーとの通信: {n:?}"));
        }
        self.on_room_events(evs);
        if self.room.as_ref().is_some_and(|r| r.conn.is_finished()) {
            self.room = None;
        }
        let late = self.room.as_ref().is_some_and(|r| {
            !r.peer_came && !r.placed && r.lobby_wait_until.is_some_and(|t| Instant::now() >= t)
        });
        if late {
            self.lobby_gone("選んだ相手はもう待機していなかった（割り当てのルームに来なかった）");
        }
    }

    fn on_room_events(&mut self, evs: Vec<room::Event>) {
        let gen_now = self.room_gen;
        for e in evs {
            if self.room_gen != gen_now {
                // 途中で別のルームへ入り直したか一覧へ戻った。残りは古いルームのイベントなので捨てる。
                break;
            }
            self.on_room_event(e);
        }
    }

    fn on_room_event(&mut self, e: room::Event) {
        match e {
            room::Event::Joined { role, expires_at } => self.room_joined(role, expires_at),
            room::Event::Matched { .. } => {
                if let Some(r) = self.room.as_mut() {
                    r.peer_came = true;
                }
                self.log("ルームに相手が来た（自分のコードが相手へ渡った）");
            }
            room::Event::PeerCode(code) => self.room_peer_code(&code),
            room::Event::Held => self.log(
                "ルームの手順を終えた（対戦の間はルームサーバーとの接続を保ち、同じルーム名を使用中にする）",
            ),
            room::Event::Done => self.log(
                "ルームサーバーとの接続が閉じた（相手が抜けたかサーバーが閉じた。対戦には関わらない）",
            ),
            room::Event::Failed(f) => self.room_failed(f),
        }
    }

    fn room_joined(&mut self, role: Role, expires_at: u64) {
        // 一覧で選んだ相手より先に入った。相手がこれから入ってくることがあるので少し待つ。
        if role == Role::Offer && self.lobby_joining() {
            if let Some(r) = self.room.as_mut() {
                r.lobby_wait_until = Some(Instant::now() + LOBBY_HOST_GRACE);
            }
            self.log("一覧から選んだ相手より先に割り当てのルームへ入った（来るのを待つ）");
        }
        let now = net_udp::now_unix();
        let ttl = room::ROOM_TTL_MS / 1000;
        // 本ログに出す目安。`expires_at`はサーバーの時計のUNIX秒なので時計のずれで残りが0以下かルームの期限より長く見えることがある。そのときは期限の長さを出す。
        // 期限を切るのはサーバーとcore。
        let left = expires_at
            .checked_sub(now)
            .filter(|l| *l > 0 && *l <= ttl)
            .unwrap_or(ttl);
        self.note.state = CodeState::RoomWaiting;
        let side = code_side(role);
        if let Some(r) = self.room.as_mut() {
            r.side = Some(side);
        }
        self.log_event(format!(
            "ルームに入りました（{}。ルームの期限まで {left} 秒）。",
            side_text(side)
        ));
        self.event(Event::RoomWaiting);
        if side == CodeSide::Offer {
            self.room_offer(now);
        }
    }

    /// 始める側の新しいコードを作る。戻り値はコードとsession。作れなければ理由をログに書いて`None`を返す。
    fn new_offer(&mut self, now: u64) -> Option<(Swapper, u32)> {
        let made = net_udp::draw_secret()
            .and_then(|secret| Ok((secret, draw_session()?)))
            .and_then(|(secret, session)| Ok((self.offer_swapper(secret, session, now)?, session)));
        match made {
            Ok(offer) => Some(offer),
            Err(e) => {
                self.say(&Say::new(e, "").kind(Kind::Refused(Refusal::Internal)));
                None
            }
        }
    }

    /// 相手とバージョンかビルドが違ったら画面に出すために相手の番号を記録する。
    fn note_refusal(&mut self, kind: Kind) {
        match kind {
            Kind::Refused(Refusal::OtherVersion { theirs }) => self.note.peer_ver = theirs,
            Kind::Refused(Refusal::OtherBuild { theirs }) => self.note.peer_build = theirs,
            _ => {}
        }
    }

    /// 始める側: 自分のコードを作ってルームへ渡す。クリップボードには書かない。
    fn room_offer(&mut self, now: u64) {
        let Some((sw, session)) = self.new_offer(now) else {
            return self.room_end(Event::Internal);
        };
        let text = sw.own_text().unwrap_or_default().to_string();
        let Some(r) = self.room.as_mut() else {
            return;
        };
        match r.conn.submit_code(&text) {
            Ok(()) => {
                r.sw = Some(sw);
                self.log(format!(
                    "接続コード（始める側。session 0x{session:08X}・{} 文字）を作り、ルームへ渡した（クリップボードにはコピーしない）",
                    text.chars().count()
                ));
            }
            // 失敗のイベントが次のポーリングで届くので終えるのはそのとき。
            Err(SubmitRefused::NotSent) => {
                self.log_problem("自分（始める側）のコードをルームサーバーへ送れませんでした。")
            }
            Err(SubmitRefused::Core(e)) => {
                self.say(
                    &Say::new(
                        format!("始める側のコードをルームが受け付けませんでした: {e:?}"),
                        "",
                    )
                    .kind(Kind::Refused(Refusal::Internal)),
                );
                self.room_end(Event::Internal);
            }
        }
    }

    /// ルームで相手のコードを受けた。
    /// - 始める側: 受けたのは返答コード。読んでセッションの設定を登録する
    /// - 返す側: 読んで返答コードを作り、ルームへ送れたらセッションの設定を登録する
    ///
    /// 返す側は正常に閉じる（1000）のを待たない。その前に切れても返答コードは始める側に届いているかもしれない。接続できるかどうかはP2Pの側の時間切れに任せる。
    fn room_peer_code(&mut self, text: &str) {
        let now = net_udp::now_unix();
        let Some(r) = self.room.as_mut() else {
            return;
        };
        let side = r.side;
        let mut sw = match (side, r.sw.take()) {
            (Some(CodeSide::Offer), Some(sw)) => sw,
            (Some(CodeSide::Answer), _) => self.answer_swapper(),
            _ => {
                self.log_problem(
                    "ルームで相手のコードを受けましたが自分の側のコードがありません。",
                );
                return self.room_end(Event::Internal);
            }
        };
        match sw.on_peer_file(Some(text.as_bytes()), now) {
            Step::Ready { link, my_code, .. } => {
                if side == Some(CodeSide::Answer) {
                    let Some(reply) = my_code else {
                        self.log_problem("返す側なのに、返すコードができていません。");
                        return self.room_end(Event::Internal);
                    };
                    let Some(r) = self.room.as_mut() else {
                        return;
                    };
                    match r.conn.submit_code(&reply) {
                        Ok(()) => self.log(format!(
                            "返すコード（{} 文字）をルームへ渡した（クリップボードにはコピーしない）",
                            reply.chars().count()
                        )),
                        Err(SubmitRefused::NotSent) => {
                            // 相手に返答コードが届かないので登録しない。失敗のイベントは次のポーリングで届く。
                            self.log_problem(
                                "自分（返す側）のコードをルームサーバーへ送れませんでした（セッションの設定は適用しない）。",
                            );
                            return;
                        }
                        Err(SubmitRefused::Core(e)) => {
                            self.log_problem(format!("返すコードをルームが受け付けませんでした: {e:?}"));
                            return self.room_end(Event::Internal);
                        }
                    }
                }
                self.room_place(&sw, *link);
            }
            Step::Refused(say) => {
                self.say(
                    &Say::new(
                        format!("ルームで受けた相手のコードを読めませんでした: {}", say.log),
                        "",
                    )
                    .kind(say.kind),
                );
                self.note_refusal(say.kind);
                self.room_end(room_refusal_event(say.kind));
            }
            Step::Same => {
                self.log("ルームで受けた相手のコードを、もう読んだと言われた");
                self.room_end(Event::Internal);
            }
        }
    }

    fn room_place(&mut self, sw: &Swapper, link: link::Config) {
        let addrs = addrs_text(&link.peers);
        self.place(sw, link);
        let side = self.room.as_mut().and_then(|r| {
            r.placed = true;
            r.side
        });
        // 観戦用のルームの名前の元。接続したときに使うのでルームの経路が終わった後も残しておく。ランダムマッチでは割り当てのルーム名になる。
        self.random_met = self.random_order.is_some();
        self.met_room = self.room.as_ref().map(|r| r.name);
        // チケットは始める側には`matched`、返す側には`peer`で届く。どちらの側もここまでに受けている。
        self.met_ticket = self.room.as_ref().and_then(|r| r.conn.ticket());
        self.met_lobby = self.room.as_ref().and_then(|r| r.lobby);
        // 相手と会ったので一覧から募集を外す。この後は対戦のホストが試合中として載せる。
        if let Some(mut l) = self.lobby.take() {
            l.conn.cancel();
            self.log("相手と会ったので、ルーム名ごとの一覧の待機中の1件を外した");
        }
        self.note.state = CodeState::RoomLinking;
        self.say(
            &Say::new(
                format!(
                    "ルームで相手のコードを読み、セッションの設定を登録しました（{}）。相手の候補 {addrs} へ接続しています。",
                    side.map_or("側が分からない", side_text)
                ),
                "",
            )
            .kind(Kind::PeerRead),
        );
        self.event(Event::RoomPeer);
    }

    /// ルームの手順が失敗した。入り直すか、一覧へ戻すか、失敗として終えるかを決める。
    /// セッションの設定を登録した後なら画面には何も出さない。接続できるかどうかはP2Pの側で決まる。
    fn room_failed(&mut self, f: Failure) {
        if self.room.as_ref().is_some_and(|r| r.placed) {
            self.log(format!(
                "ルームの手順は終わりませんでしたが（{f:?}）、相手のコードはもう読んでセッションの設定を登録しました。接続できるかは P2P の側に任せます。"
            ));
            return;
        }
        // ランダムマッチで相手が揃わなかった（期限切れ・相手が抜けた）なら待ち列へ入り直す。
        if self.random_order.is_some() {
            let since = self.last_requeue.map(|t| t.elapsed().as_secs());
            if should_requeue(f, false, since) {
                return self.random_requeue("割り当てのルームで相手が揃わなかった");
            }
        // 始める側で相手がまだ来ていないうちに期限が切れたら自動で入り直す。
        // 入り直しも一覧へ戻しもしない失敗は下で知らせて終える。
        } else if let Some(r) = self.room.as_ref() {
            let s = Situation {
                first_in: r.side == Some(CodeSide::Offer),
                peer_came: r.peer_came,
                placed: r.placed,
                since_last_rejoin_secs: self.last_rejoin.map(|t| t.elapsed().as_secs()),
            };
            let lobby = r.lobby;
            // 一覧で選んだ相手のルームに先に別の人が入っていた。
            if f == Failure::RoomInUse && lobby.is_some_and(|m| !m.created) {
                return self.lobby_gone("選んだ相手には先に別の人が入っていた");
            }
            // 相手のコードを読む前に相手が抜けた。募集した側は待ち続け、選んで入った側は一覧へ戻る。
            if f == Failure::PeerLeft {
                match lobby {
                    // 一覧の接続は残っているので同じ割り当てのルームで待てる。
                    Some(m) if m.created => {
                        return self.reenter_room(
                            false,
                            "相手が抜けたので、同じ割り当てのルームへ入り直して待つ（ルーム名は記録しない）",
                        );
                    }
                    Some(_) => {
                        return self.lobby_gone("選んだ相手が待機をやめていた");
                    }
                    None => {}
                }
            }
            if should_rejoin(f, &s) {
                // 募集した側は一覧に載せ直して新しい割り当てのルームで待つ。
                return match lobby {
                    Some(m) if m.created => self.lobby_recreate("ルームの期限が切れた"),
                    _ => self.reenter_room(
                        true,
                        "ルームの期限が切れたので、同じルーム名で入り直した（ルーム名は記録しない）",
                    ),
                };
            }
        }
        if let Failure::RateLimited { retry_after_secs } = f {
            self.note.retry_secs = u16::try_from(retry_after_secs).unwrap_or(u16::MAX);
        }
        self.log_problem(format!("ルームで待てませんでした: {f:?}"));
        self.room_end(room_failure_event(f));
    }

    /// 登録した後にメニューの同期方式かディレイが変えられたらこの接続では変わらないことを知らせる。
    fn check_shape_late(&mut self) {
        let Some(placed) = self.placed_shape else {
            return;
        };
        let now = (self.ui.link.shape(), self.ui.link.start_delay());
        if now != placed {
            self.placed_shape = Some(now);
            self.log(
                "対戦の形を、セッションの設定を置いた後に変えられた（この接続では変わらない）",
            );
            self.event(Event::ShapeLate);
        }
    }

    /// 使えるコードが`timing.window`の間に届かなかったら待ちをやめる。ネットワークは閉じないのでメニューからやり直せる。
    fn check_window(&mut self) {
        // ルームと待ち列はサーバーの期限に任せる（ルームは10分。サーバーが4408で切り、coreも予備の期限を持つ）。LANは`lan_tick`が上限を見る。
        if self.room.is_some()
            || self.queue.is_some()
            || self.lobby.is_some()
            || self.ui.lan.is_some()
        {
            return;
        }
        let Some(t) = self.started else {
            return;
        };
        if t.elapsed() < self.timing.window || self.slot.has_peer() {
            return;
        }
        let secs = self.timing.window.as_secs();
        self.sw = None;
        self.accepted = None;
        self.started = None;
        self.placed_shape = None;
        self.note.state = CodeState::Idle;
        self.say(
            &Say::new(
                format!("{secs} 秒の間に使えるコードを読めなかったので、待ちをやめた（ネットワークは残す）"),
                "",
            )
            .kind(Kind::GaveUp),
        );
        self.log_unconnected("使えるコードを読めないまま待ちをやめました");
        self.event(Event::GaveUp);
    }

    fn run(&mut self) {
        if let Some(b) = &self.ui.lan {
            b.attach();
        }
        loop {
            if self.shared.stop.load(std::sync::atomic::Ordering::Relaxed) {
                self.log("監視を止めた");
                return;
            }
            if self.slot.is_connected() {
                if let Some(b) = &self.ui.lan {
                    b.set_connected();
                }
                let shape = self.slot.shape();
                let host = self.slot.is_host();
                self.shared.update(|f| f.host = host);
                self.say(&connected_say(self.slot.seat(), shape));
                self.log_link(format!(
                    "接続: {}",
                    link_log::connect_line(&self.shared.facts_now())
                ));
                if let Some(p) = self.slot.pick_note() {
                    self.log_link(format!("接続: {}", link_log::pick_line(&p, host)));
                }
                self.log(decided_shape_log(shape));
                // 次の通知は音が鳴り終わるまで戻らない。観戦者を待たせないように観戦の受付を先に始める。
                self.start_casting();
                let n = (self.notify)();
                self.log(n);
                self.serve_linked();
                return;
            }
            if self.slot.is_done() {
                self.say(
                    &Say::new("ネットワークが終了しました（接続できずに終了）", "")
                        .kind(Kind::EndedUnconnected),
                );
                self.log_unconnected("接続できずにネットワークが終わった");
                self.event(Event::Ended);
                return;
            }
            while let Some(o) = self.ui.link.take_order() {
                self.handle(o);
            }
            // どれもほかのスレッドが貯めた頼みやイベントを取り出して進めるだけ。通信が届くのは待たない。
            self.lan_tick();
            self.lobby_tick();
            self.queue_tick();
            self.room_tick();
            self.sync_own_lobby();
            self.check_shape_late();
            self.check_window();
            std::thread::sleep(GAME_POLL);
        }
    }
}

/// 前後の空白（改行）とBOMを除く。同じコードを別のコードと取り違えないため。
fn bare(text: &str) -> &str {
    text.trim_start_matches('\u{FEFF}').trim()
}

fn side_text(side: CodeSide) -> &'static str {
    match side {
        CodeSide::Offer => "ルームに先に入った始める側",
        CodeSide::Answer => "ルームに後から入った返す側",
        CodeSide::Spectate | CodeSide::Game => "側が分からない",
    }
}

/// ルームの手順の失敗をメニューのイベントに変換する。
fn room_failure_event(f: Failure) -> Event {
    match f {
        Failure::Unresponsive(_) => Event::RoomUnresponsive,
        Failure::RateLimited { .. } => Event::RoomBusy,
        // 古いサーバーは対戦のルームの3人目に`room_full`を返す。どれもそのルーム名がもう使われている。
        Failure::RoomFull | Failure::ListFull | Failure::RoomInUse => Event::RoomInUse,
        Failure::BadRoomName => Event::RoomRefused,
        Failure::Expired => Event::RoomExpired,
        Failure::PeerLeft => Event::RoomPeerLeft,
        // 対戦のルームでは来ない。`Refused`（4403）は観戦者に、`BadTicket`はチケットを付けた接続にだけ返る。
        Failure::Refused | Failure::BadTicket => Event::RoomUnresponsive,
    }
}

/// ルームで受けた相手のコードを断った理由をメニューのイベントに変換する。
/// コードが読めない・期限切れ・取り違えは`RoomBadCode`にまとめる。利用者がコピーしたコードではないのでコピーし直すようには案内しない。
fn room_refusal_event(kind: Kind) -> Event {
    match kind {
        Kind::Refused(Refusal::OtherVersion { .. }) => Event::OtherVersion,
        Kind::Refused(Refusal::OtherBuild { .. }) => Event::OtherBuild,
        Kind::Refused(Refusal::NoRoute) => Event::NoRoute,
        Kind::Refused(Refusal::Internal) => Event::Internal,
        _ => Event::RoomBadCode,
    }
}

fn event_of(kind: Kind) -> Event {
    match kind {
        Kind::Refused(r) => match r {
            Refusal::Unreadable => Event::Unreadable,
            Refusal::OwnCode => Event::OwnCode,
            Refusal::BothOffer => Event::BothOffer,
            Refusal::BothAnswer => Event::BothAnswer,
            Refusal::Broken => Event::Broken,
            Refusal::Expired => Event::Expired,
            Refusal::WrongSession => Event::WrongSession,
            Refusal::WrongKind => Event::WrongKind,
            Refusal::NoRoute => Event::NoRoute,
            Refusal::Internal => Event::Internal,
            Refusal::OtherVersion { .. } => Event::OtherVersion,
            Refusal::OtherBuild { .. } => Event::OtherBuild,
        },
        _ => Event::Broken,
    }
}

/// ゲーム内メニューの監視の処理を始める。STUNなどの問い合わせを待つのでネットワークを開くスレッドから呼ぶ（`script_win::open_game_net`）。
/// 1. 自分の候補を決める（受信ソケットのアドレスと、STUN・UPnP・IPv6で分かったアドレス）
/// 2. 観戦の受付の材料を用意する
/// 3. 監視のスレッドを作る
///
/// 戻り値の文は本ログの「ネットワーク: 開いた」の行に足す。`Parts`は観戦者への送信に使う部品（観戦を使わなければ`None`）。
// 検査が部品を個別に差し替えるので引数が多い。
#[allow(clippy::too_many_arguments)]
pub fn start_game(
    s: &NetSettings,
    net: &mut GameNet,
    role_nonce: u64,
    slot: Arc<LinkSlot>,
    timing: Timing,
    notify: Notify,
    mode: ModeCtx,
    ui: GameUi,
) -> Result<(Watch, String, Option<Parts>), String> {
    let mut note = String::new();
    let local = net.local_addr().ok_or("受信ソケットが不明")?;
    // UPnPの問い合わせはSTUNと並行に進める。結果は下の`nat_settle`で待つ。上限までに出なければUPnPは使えないものとして進む。
    net_udp::upnp_begin(s, net, &mut note);
    let (mapped, stun) = net_udp::stun_state(s, net, &mut note);
    // IPv6で開けなければIPv4だけで続ける。理由は`note`に入る。
    let v6 = net_udp::open_ipv6(s, net, &mut note);
    let nat = net_udp::nat_settle(s, net, mapped, &mut note);
    let own_cands = s
        .candidates_for_upnp(local, mapped, v6, nat.upnp_port)
        .map_err(|e| format!("{e}{note}"))?;
    net.note_own_candidates(own_cands.as_slice());
    // 観戦の受付の材料を用意する（`[spectate] enable = 1`のとき）。観戦コードの候補にはUPnPで開けたポートも入れる。
    // ルームサーバーがなくても観戦コードで観戦できるので用意する。用意に失敗しても対戦はできる。理由は`note`に入る。
    let (armed, spectate_note) =
        spectate_offer::arm(s, local, mapped, v6, nat.upnp_port, ui.room.clone(), &slot);
    note.push_str(&spectate_note);
    let (kit, parts, oneway) = match armed {
        Some(a) => (Some(a.kit), Some(a.parts), Some(a.oneway)),
        None => (None, None, None),
    };
    let shared = Arc::new(Shared::new(CodeSide::Game, stun));
    let mut w = GameWatcher::new(
        s,
        role_nonce,
        own_cands,
        slot,
        Arc::clone(&shared),
        timing,
        notify,
        mode,
        ui,
    );
    w.set_nat(nat.mark);
    if let Some(k) = kit {
        w.set_spectate(k);
    }
    if let Some(o) = oneway {
        w.set_oneway(o);
    }
    {
        use higanr_core::net_menu::{T_CREATE, T_PASTE, T_RANDOM, T_ROOM};
        let items = if w.ui.room.is_some() {
            format!(
                "「{}」「{}」「{}」「{}」",
                T_RANDOM.ja, T_ROOM.ja, T_CREATE.ja, T_PASTE.ja
            )
        } else {
            format!("「{}」「{}」", T_CREATE.ja, T_PASTE.ja)
        };
        w.log(format!(
            "ゲーム内のメニューの監視を開始した（{items}の指示を待つ。ファイルは使わない）"
        ));
    }
    let join = std::thread::Builder::new()
        .name("higanr-code".into())
        .spawn(move || {
            let lan = w.ui.lan.clone();
            // パニックしたら監視の処理だけをやめる。ネットワークは相手から届かなくなるか時間切れで終わる。
            let _ = catch_unwind(AssertUnwindSafe(|| w.run()));
            // LANの運び手に監視の処理が終わったことを知らせる。運び手も終わる。
            if let Some(b) = lan {
                b.close();
            }
            // パニックで抜けると自分の募集がメニューに残るのでここで消す。もう待っていない。
            w.clear_own_lobby();
        })
        .map_err(|e| format!("接続コードの監視の開始不能: {e}"))?;
    Ok((Watch::from_parts(shared, join), note, parts))
}

// ---- ネットワークの一式を開く・閉じる（再接続）----
//
// 1回の接続に1つの一式を使う。中身は受信ソケットと受信スレッド（`net_udp`）・監視のスレッド・セッションの設定の受け渡し（`LinkSlot`）・ネットワークのセッション（`NetPlay`）。
// 1. 接続が終わってマッチの外へ戻ったらゲームのスレッドがネットワークのセッションを手放す
// 2. ワーカースレッドが`close_parts`で残りを後始末する。スレッドを止めて待つなど時間がかかるのでゲームのスレッドではしない
// 3. メニューで次の接続の項目（対戦コード作成・対戦コード入力・ルームマッチなど）を選ぶと`open_set`が新しい一式を作る
//
// 受信ソケットも使い回さない。前の相手の再送・PONGの設定・リングの数が次の接続へ持ち越されるため。
// 自分のコードは開いた後の受信ソケットとSTUNの答えから作るのでポートが変わってもコードと食い違わない。
// 役割の乱数（nonce）は開くたびに、秘密の乱数とsessionは始める側のコードを作るたびに生成し直す。前の接続のコードは貼られても読まない（`GameUi::spent`）。

/// 開いたネットワークの一式。`np`と`net`はゲームのスレッドへ渡し、`watch`と`recv`はワーカースレッドが持つ。
pub struct Opened {
    pub np: NetPlay,
    pub net: GameNet,
    pub watch: Watch,
    pub recv: RecvThread,
    /// 本ログに出す値。`local`は開いた受信ソケットのアドレス（分からなければ`None`）、`timer`は高分解能の待機タイマーで待てるかどうか。
    pub local: Option<std::net::SocketAddr>,
    pub timer: bool,
    /// 本ログの「ネットワーク: 開いた」の行に足す文（受信ソケットの決め方・STUN・監視の処理など）。
    pub note: String,
}

/// ネットワークの一式を開く。受信ソケットやSTUNの問い合わせを待つのでゲームのスレッドでは呼ばない（開くスレッドかワーカースレッドで呼ぶ）。
/// `cfg`: マッチの設定（`script_win::play_config`） / `nonce`: 役割を決める乱数
/// `ui`: クリップボード・ルームの設定・前の接続のsession。検査は偽のクリップボードを渡す
#[allow(clippy::too_many_arguments)] // 検査が部品を個別に差し替えるので引数が多い
pub fn open_set(
    s: &NetSettings,
    cfg: crate::netplay::Config,
    nonce: u64,
    timing: Timing,
    notify: Notify,
    mode: ModeCtx,
    ui: GameUi,
) -> Result<Opened, String> {
    let (bind, bind_note) = net_udp::resolve_bind(s)?;
    let (mut net, recv) = net_udp::open_for_code_scoped(s.scope, bind)?;
    let local = net.local_addr();
    let timer = net.high_resolution_wait();
    let slot = Arc::new(LinkSlot::new());
    // 失敗して抜けると`net`と`recv`が破棄されて受信ソケットが閉じる。次に接続の項目を選べばやり直せる。
    let (watch, mut note, parts) = start_game(
        s,
        &mut net,
        nonce,
        Arc::clone(&slot),
        timing,
        notify,
        mode,
        ui,
    )?;
    let mut np = NetPlay::with_code_slot(slot, cfg, &mut net);
    // 観戦者へ送る入力の列のリングバッファとそれを読んで送る送信側。
    // 受信スレッドが送信側を受け取れたときだけリングバッファをセッションに設定する。受け取れなければ読む側がいない。
    // 書くのは対戦のホストになったときだけ（`NetPlay::set_spectate_for_host`）。
    if let Some(p) = parts {
        if recv.install_spectate(p.sender) {
            np.set_spectate_for_host(p.ring);
        } else {
            note.push_str(crate::spectate_host::NOT_INSTALLED);
        }
    }
    Ok(Opened {
        np,
        net,
        watch,
        recv,
        local,
        timer,
        note: format!("{bind_note}{note}"),
    })
}

/// ネットワークの一式を後始末する。ゲームのスレッドがネットワークのセッションを手放した後にワーカースレッドで呼ぶ。後始末の順序:
/// 1. ネットワークのセッションを破棄する
/// 2. 監視の処理を止めて待つ。`watch`は破棄しない（文と数を試験のまとめと本ログが後で読む）
/// 3. 受信スレッドを止めて待つ。最後のハンドルが破棄されて受信ソケットが閉じる
/// 4. 前の監視の処理が読み残した指示を捨て、メニューの状態を初めに戻す。`mark`より後に送られた指示は次の監視の処理のために残す
///
/// 戻り値は受信スレッドの最後の数と観戦のホストの最後の集計。どちらも本ログに書く。
pub fn close_parts(
    np: NetPlay,
    net: GameNet,
    watch: &mut Watch,
    recv: RecvThread,
    link: &UiLink,
    mark: u32,
) -> (net_udp::RecvStats, Option<crate::spectate_host::Snapshot>) {
    drop(np);
    drop(net);
    watch.stop();
    let stopped = recv.stop_with_spectate();
    link.reset_for_next_watcher(mark);
    stopped
}

#[cfg(test)]
mod tests {
    //! 監視のスレッドを作らずに`handle`を直接呼び、偽のクリップボードでメニューの指示への答えを見る。
    //! 接続コード・秘密の乱数・名前・アドレスは合成の値だけを使う。
    use super::*;
    use std::net::SocketAddr;

    use higanr_core::delay_pick::DelayChoice;
    use higanr_core::net_menu::Event;

    use crate::clipboard::fake::FakeClipboard;
    use crate::netplay::FrameRec;

    fn cands(port: u16) -> Candidates {
        let a: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        Candidates::from_addrs(&[a]).unwrap()
    }

    struct Side {
        w: GameWatcher,
        clip: FakeClipboard,
        link: Arc<UiLink>,
        slot: Arc<LinkSlot>,
    }

    fn side(name: &str, port: u16, nonce: u64, timing: Timing) -> Side {
        side_with(name, port, nonce, timing, "", None)
    }

    /// `extra`はiniの`[netplay]`に足す行（`room_server` / `room`）。`room`は監視の処理がルームへ接続する設定。
    fn side_with(
        name: &str,
        port: u16,
        nonce: u64,
        timing: Timing,
        extra: &str,
        room: Option<RoomOptions>,
    ) -> Side {
        let clip = FakeClipboard::default();
        let link = Arc::new(UiLink::new());
        let slot = Arc::new(LinkSlot::new());
        let s = crate::net_config::from_text(&format!(
            "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = game\nclipboard = file\nname = {name}\ndelay = 3\n{extra}"
        ))
        .unwrap()
        .unwrap();
        let shared = Arc::new(Shared::new(
            CodeSide::Game,
            crate::trial_summary::Stun::NotUsed,
        ));
        let w = GameWatcher::new(
            &s,
            nonce,
            cands(port),
            Arc::clone(&slot),
            shared,
            timing,
            quiet_notify,
            ModeCtx::none(),
            GameUi {
                link: Arc::clone(&link),
                clip: Box::new(clip.clone()),
                room,
                ini_path: None,
                spent: Vec::new(),
                lan: None,
                spectate_clip: None,
            },
        );
        Side {
            w,
            clip,
            link,
            slot,
        }
    }

    /// LANの接続の監視の処理。コードは`LanBridge`で受け渡す。
    struct LanSide {
        w: GameWatcher,
        bridge: Arc<LanBridge>,
        link: Arc<UiLink>,
        /// 利用者のクリップボード。観戦コードはこちらへ書く。
        human: FakeClipboard,
    }

    fn lan_side(name: &str, port: u16, nonce: u64) -> LanSide {
        let bridge = LanBridge::new();
        let link = Arc::new(UiLink::new());
        let human = FakeClipboard::default();
        let s = crate::net_config::from_text(&format!(
            "[netplay]\nenable = 1\nscope = lan\nbind = 127.0.0.1:0\ncode_side = game\nclipboard = file\nname = {name}\ndelay = 3\n[spectate]\nenable = 1\n"
        ))
        .unwrap()
        .unwrap();
        let w = GameWatcher::new(
            &s,
            nonce,
            cands(port),
            Arc::new(LinkSlot::new()),
            Arc::new(Shared::new(
                CodeSide::Game,
                crate::trial_summary::Stun::NotUsed,
            )),
            T,
            quiet_notify,
            ModeCtx::none(),
            GameUi {
                link: Arc::clone(&link),
                clip: Box::new(crate::lan_link::LanClip(Arc::clone(&bridge))),
                room: None,
                ini_path: None,
                spent: Vec::new(),
                lan: Some(Arc::clone(&bridge)),
                spectate_clip: Some(Box::new(human.clone())),
            },
        );
        // iniの`[spectate] enable = 1`を`place`と同じく名乗る。
        w.slot.set_list_wish(true);
        LanSide {
            w,
            bridge,
            link,
            human,
        }
    }

    fn lan_note(s: &LanSide) -> (CodeState, Event) {
        let n = s.link.note().expect("状態が書かれていない");
        (n.state, n.event)
    }

    #[test]
    fn a_lan_watcher_trades_codes_through_the_bridge_and_never_says_copied() {
        let mut a = lan_side("alice", 41_201, 0xF000);
        let mut b = lan_side("bob", 41_202, 0x0F00);
        a.bridge.post_cmd(BridgeCmd::Create);
        a.w.lan_tick();
        let offer = a
            .bridge
            .take_outgoing()
            .expect("始める側のコードが渡らない");
        assert!(code::read_initiator(&offer, net_udp::now_unix()).is_ok());
        assert_eq!(lan_note(&a), (CodeState::LanLinking, Event::LanPeer));
        b.bridge.set_incoming(&offer);
        b.bridge.post_cmd(BridgeCmd::Paste);
        b.w.lan_tick();
        let reply = b.bridge.take_outgoing().expect("返すコードが渡らない");
        assert_ne!(reply, offer);
        let nb = b.link.note().unwrap();
        assert_eq!(
            (nb.state, nb.event),
            (CodeState::LanLinking, Event::LanPeer)
        );
        assert_eq!(nb.name[0], u16::from(b'a'), "相手の名前が札に載る");
        a.bridge.set_incoming(&reply);
        a.bridge.post_cmd(BridgeCmd::Paste);
        a.w.lan_tick();
        let na = a.link.note().unwrap();
        assert_eq!(
            (na.state, na.event),
            (CodeState::LanLinking, Event::LanPeer)
        );
        assert_eq!(na.name[0], u16::from(b'b'));
        assert!(a.w.slot.generation() > 0, "セッションの設定を置いていない");
        assert!(!a.bridge.is_aborted() && !b.bridge.is_aborted());
    }

    #[test]
    fn cancelling_a_lan_wait_aborts_the_carrier_and_clears_the_menu() {
        let mut a = lan_side("alice", 41_203, 0xF000);
        a.bridge.post_cmd(BridgeCmd::Create);
        a.w.lan_tick();
        a.w.handle(Order::Cancel);
        assert_eq!(lan_note(&a), (CodeState::Idle, Event::LanCancelled));
        assert!(a.bridge.is_aborted());
    }

    #[test]
    fn a_failure_from_the_carrier_or_a_refused_code_ends_the_lan_wait() {
        let mut a = lan_side("alice", 41_204, 0xF000);
        a.bridge.post_cmd(BridgeCmd::Create);
        a.w.lan_tick();
        let _ = a.bridge.take_outgoing();
        a.bridge.fail(Event::LanNoLink);
        // 失敗と同じ周に届いた頼みは処理しない。処理すると失敗の画面が消える。
        a.bridge.post_cmd(BridgeCmd::Create);
        a.w.lan_tick();
        assert_eq!(lan_note(&a), (CodeState::Idle, Event::LanNoLink));
        assert!(a.bridge.is_aborted());
        assert!(
            a.bridge.take_outgoing().is_none(),
            "失敗の後にコードを作った"
        );
        // 読めないコード（短すぎる）を渡された。
        let mut b = lan_side("bob", 41_205, 0x0F00);
        b.bridge.set_incoming("short");
        b.bridge.post_cmd(BridgeCmd::Paste);
        b.w.lan_tick();
        assert_eq!(lan_note(&b), (CodeState::Idle, Event::Short));
        assert!(b.bridge.is_aborted());
        // 別のバージョンのコード。
        let mut c = lan_side("carol", 41_206, 0xF000);
        c.bridge.post_cmd(BridgeCmd::Create);
        c.w.lan_tick();
        let mut bytes = c.bridge.take_outgoing().unwrap().into_bytes();
        bytes[0] = bytes[0].wrapping_add(1);
        let mut d = lan_side("dave", 41_207, 0x0F00);
        d.bridge.set_incoming(&String::from_utf8_lossy(&bytes));
        d.bridge.post_cmd(BridgeCmd::Paste);
        d.w.lan_tick();
        assert!(d.bridge.is_aborted(), "{:?}", lan_note(&d));
        assert_eq!(lan_note(&d).0, CodeState::Idle);
    }

    /// 成立していれば上限で切らないことも見る。
    #[test]
    fn a_lan_link_that_never_forms_gives_up_with_no_link() {
        let mut a = lan_side("alice", 41_208, 0xF000);
        a.bridge.post_cmd(BridgeCmd::Create);
        a.w.lan_tick();
        // コードを作っただけでは数え始めない。返答コードを待つ長さは運び手が決める。
        assert!(
            a.w.lan_started.is_none(),
            "コードを作っただけで時計を始めた"
        );
        a.w.lan_started = Some(Instant::now() - LAN_LINK_LIMIT - Duration::from_secs(1));
        a.w.lan_tick();
        assert_eq!(lan_note(&a), (CodeState::Idle, Event::LanNoLink));
        assert!(a.bridge.is_aborted());
        let mut b = lan_side("bob", 41_209, 0x0F00);
        b.bridge.post_cmd(BridgeCmd::Create);
        b.w.lan_tick();
        b.w.lan_started = Some(Instant::now() - Duration::from_secs(5));
        b.w.lan_tick();
        assert_eq!(lan_note(&b).0, CodeState::LanLinking, "上限の前は待つ");
        // 接続コードを待つ上限（30分）はLANでは使わない。
        b.w.started = Some(Instant::now() - Duration::from_secs(3_600));
        b.w.check_window();
        assert_eq!(lan_note(&b), (CodeState::LanLinking, Event::LanPeer));
        assert!(!b.bridge.is_aborted());
        // 成立している接続は、上限を過ぎても切らない。
        let mut c = lan_side("carol", 41_211, 0xF000);
        c.bridge.post_cmd(BridgeCmd::Create);
        c.w.lan_tick();
        c.w.slot.mark_connected(Seat::P1, Mode::Delay, 2);
        c.w.lan_started = Some(Instant::now() - LAN_LINK_LIMIT - Duration::from_secs(1));
        c.w.lan_tick();
        assert!(!c.bridge.is_aborted(), "成立した接続を上限で切った");
        assert_ne!(lan_note(&c).1, Event::LanNoLink);
    }

    #[test]
    fn a_lan_host_copies_the_watch_code_to_the_human_clipboard_and_keeps_the_carrier() {
        use higanr_core::lockstep::Role;
        let mut a = lan_side("alice", 41_212, 0xF000);
        a.bridge.post_cmd(BridgeCmd::Create);
        a.w.lan_tick();
        let _ = a.bridge.take_outgoing();
        a.w.slot.mark_role(Role::Host);
        a.w.slot.mark_may_list(true);
        a.w.slot.mark_connected(Seat::P1, Mode::Delay, 2);
        a.w.copy_spectate_code();
        let (state, ev) = lan_note(&a);
        assert_eq!(ev, Event::Internal, "観戦の用意が無い");
        assert_eq!(state, CodeState::LanLinking, "待ちの状態を消した");
        assert!(!a.bridge.is_aborted(), "観戦コードの失敗で運び手を止めた");
        let armed = arm_with(
            &a.w.s,
            "127.0.0.1:41212".parse().unwrap(),
            None,
            None,
            None,
            None,
            || Ok(0x5EED_0C03),
            || Ok(Secret([0x33; 16])),
        )
        .unwrap();
        a.w.set_oneway(armed.oneway);
        a.w.copy_spectate_code();
        assert_eq!(lan_note(&a).1, Event::SpectateCodeCopied);
        let w = a.human.writes();
        assert_eq!(w.len(), 1, "人のクリップボードへ書いていない");
        assert!(code::read_spectate(&w[0], net_udp::now_unix()).is_ok());
        assert!(
            a.bridge.take_outgoing().is_none(),
            "観戦コードを運び手へ渡した"
        );
        a.human.0.lock().unwrap().fail_write = true;
        a.w.copy_spectate_code();
        assert_eq!(lan_note(&a).1, Event::SpectateCodeClipWrite);
        assert!(!a.bridge.is_aborted());
    }

    /// 同じ連番だとメニューが変化を見落とす。
    #[test]
    fn the_watcher_counts_on_from_the_note_the_carrier_wrote() {
        let mut a = lan_side("alice", 41_213, 0xF000);
        a.bridge.post_cmd(BridgeCmd::Create);
        a.w.lan_tick();
        let mine = a.link.note().unwrap().seq;
        a.link.publish(&Note {
            seq: mine.wrapping_add(1),
            state: CodeState::LanWaiting,
            ..Note::default()
        });
        a.w.handle(Order::Cancel);
        let n = a.link.note().unwrap();
        assert_eq!(n.seq, mine.wrapping_add(2));
        assert_eq!((n.state, n.event), (CodeState::Idle, Event::LanCancelled));
    }

    #[test]
    fn a_watch_code_request_before_the_match_is_refused_through_the_bridge() {
        let mut a = lan_side("alice", 41_210, 0xF000);
        let src: std::net::SocketAddrV4 = "127.0.0.1:50000".parse().unwrap();
        a.bridge
            .post_cmd(BridgeCmd::WatchCode { src, id: 7, via: 3 });
        a.w.lan_tick();
        let (s, id, via, answer) = a.bridge.take_watch_answer().expect("答えが無い");
        assert_eq!(
            (s, id, via),
            (src, 7, 3),
            "受けた受付用受信ソケットの番号を答えに付けていない"
        );
        assert_eq!(answer, Err(higanr_core::lan_proto::Why::WatchOff));
    }

    fn quiet_notify() -> String {
        "（検査: 知らせない）".to_string()
    }

    const T: Timing = Timing {
        poll: Duration::from_millis(20),
        window: Duration::from_secs(30),
    };

    fn pair() -> (Side, Side) {
        (
            side("alice", 41_101, 0xF000, T),
            side("bob", 41_102, 0x0F00, T),
        )
    }

    fn last_event(s: &Side) -> Event {
        s.link.note().expect("状態が書かれていない").event
    }

    #[test]
    fn create_writes_a_fresh_initiator_code_to_the_clipboard() {
        let mut a = side("alice", 41_101, 0xF000, T);
        a.w.handle(Order::Create);
        let text = a.clip.text().expect("クリップボードに入っていない");
        let c = code::read_initiator(&text, net_udp::now_unix())
            .expect("始める側のコードとして読めない");
        assert!(c.secret.is_some());
        assert_eq!(a.clip.writes(), vec![text.clone()]);
        let n = a.link.note().unwrap();
        assert_eq!((n.event, n.state), (Event::Made, CodeState::Offered));
        assert_eq!(n.code_len as usize, text.chars().count());
        assert_eq!(n.head, <[u8; 4]>::try_from(&text.as_bytes()[..4]).unwrap());
        let (h, t) = Note::edges_of(&text);
        assert_eq!((n.head, n.tail), (h, t));
        assert!(n.since as u64 + 5 >= net_udp::now_unix());
        a.w.handle(Order::Create);
        let second = a.clip.text().unwrap();
        assert_ne!(second, text);
        let c2 = code::read_initiator(&second, net_udp::now_unix()).unwrap();
        assert_ne!(c2.session_id, c.session_id);
        assert_ne!(c2.secret.map(|s| s.0), c.secret.map(|s| s.0));
        let mut b = side("bob", 41_102, 0x0F00, T);
        b.clip.0.lock().unwrap().fail_write = true;
        b.w.handle(Order::Create);
        assert_eq!(last_event(&b), Event::ClipWrite);
        assert_eq!(b.link.note().unwrap().state, CodeState::Idle);
        assert!(b.clip.writes().is_empty());
    }

    #[test]
    fn a_name_decided_in_the_menu_is_used_by_the_next_codes_and_the_hello() {
        let (mut a, mut b) = pair();
        let now = net_udp::now_unix();
        a.w.handle(Order::Create);
        let first = code::read_initiator(&a.clip.text().unwrap(), now).unwrap();
        assert_eq!(first.name.as_str(), "alice");
        a.link.send(higanr_core::net_menu::Cmd::Name(
            higanr_core::player_name::NameBuf::from_name("alice_2").unwrap(),
        ));
        b.link.send(higanr_core::net_menu::Cmd::Name(
            higanr_core::player_name::NameBuf::from_name("bob-2").unwrap(),
        ));
        a.w.handle(Order::Create);
        let offer = a.clip.text().unwrap();
        assert_eq!(
            code::read_initiator(&offer, now).unwrap().name.as_str(),
            "alice_2",
            "決めた名前が次の接続コードに載らない"
        );
        assert_eq!(a.w.s.handshake_config(1, 1).name.as_str(), "alice_2");
        b.clip.set(&offer);
        b.w.handle(Order::Paste);
        let units = |n: &Note| -> String {
            n.name
                .iter()
                .take_while(|&&u| u != 0)
                .map(|&u| char::from_u32(u32::from(u)).unwrap())
                .collect()
        };
        assert_eq!(units(&b.link.note().unwrap()), "alice_2");
        assert_eq!(b.w.s.handshake_config(1, 1).name.as_str(), "bob-2");
        let reply = b.clip.text().unwrap();
        a.clip.set(&reply);
        a.w.handle(Order::Paste);
        assert_eq!(units(&a.link.note().unwrap()), "bob-2");
        let mut c = side("carol", 41_103, 0x00F0, T);
        c.w.handle(Order::Create);
        assert_eq!(c.w.s.handshake_config(1, 1).name.as_str(), "carol");
    }

    #[test]
    fn the_chosen_item_and_side_are_recorded_for_the_log() {
        let (mut a, mut b) = pair();
        assert_eq!(a.w.shared.facts_now().route, None, "選ぶ前");
        a.w.handle(Order::Create);
        let f = a.w.shared.facts_now();
        assert_eq!(f.route, Some(Route::Create));
        assert!(f.chosen_at.is_some());
        b.clip.set(&a.clip.text().unwrap());
        b.w.handle(Order::Paste);
        let fb = b.w.shared.facts_now();
        assert_eq!(
            (fb.route, fb.placed_side),
            (Some(Route::Paste), Some(CodeSide::Answer))
        );
        a.clip.set(&b.clip.text().unwrap());
        a.w.handle(Order::Paste);
        let fa = a.w.shared.facts_now();
        assert_eq!(
            (fa.route, fa.placed_side),
            (Some(Route::Create), Some(CodeSide::Offer)),
            "返答を貼っても項目は替わらない"
        );
        let mut c = side("carol", 41_103, 0x00F0, T);
        c.w.handle(Order::Cancel);
        assert!(!log_of(&c).contains("接続: "), "{}", log_of(&c));
        c.w.handle(Order::Create);
        c.w.handle(Order::Cancel);
        assert!(
            log_of(&c)
                .contains("接続: 待ちを取りやめました。対戦コード作成（始める側）を選んでから "),
            "{}",
            log_of(&c)
        );
    }

    #[test]
    fn the_log_line_head_follows_the_chosen_item() {
        let c = side("carol", 41_104, 0x00F0, T);
        for (route, head) in [
            (Route::Random, "ランダムマッチ（"),
            (Route::Room, "ルームマッチ（"),
            (Route::Lan, "LAN（"),
            (Route::Create, "接続コード（"),
            (Route::Paste, "接続コード（"),
        ] {
            c.w.shared.update(|f| f.route = Some(route));
            c.w.log("確かめ");
            let log = log_of(&c);
            let last = log.lines().last().unwrap();
            assert!(last.starts_with(head), "{route:?}: {last}");
        }
    }

    #[test]
    fn the_round_trip_places_matching_links_on_both_sides() {
        let (mut a, mut b) = pair();
        a.w.handle(Order::Create);
        let offer = a.clip.text().unwrap();
        b.clip.set(&format!("\u{FEFF}{offer}\r\n"));
        b.w.handle(Order::Paste);
        let nb = b.link.note().unwrap();
        assert_eq!((nb.event, nb.state), (Event::ReplyMade, CodeState::Replied));
        assert_eq!(nb.paste_len as usize, offer.chars().count());
        assert_eq!(b.slot.generation(), 1, "返す側はセッションの設定を置いた");
        let reply = b.clip.text().unwrap();
        assert_ne!(reply, offer);
        let na0 = a.link.note().unwrap();
        assert_eq!(na0.state, CodeState::Offered);
        let name: String = nb
            .name
            .iter()
            .take_while(|&&u| u != 0)
            .map(|&u| char::from_u32(u32::from(u)).unwrap())
            .collect();
        assert_eq!(name, "alice");
        a.clip.set(&reply);
        a.w.handle(Order::Paste);
        let na = a.link.note().unwrap();
        assert_eq!((na.event, na.state), (Event::PeerRead, CodeState::Linking));
        assert_eq!(a.slot.generation(), 1);
        a.w.handle(Order::Paste);
        assert_eq!(a.slot.generation(), 1);
        assert_eq!(last_event(&a), Event::Same);
        b.clip.set(&offer);
        b.w.handle(Order::Paste);
        assert_eq!(b.slot.generation(), 1);
        assert_eq!(last_event(&b), Event::ReplyMade);
        assert_eq!(b.clip.text().unwrap(), reply, "同じ返すコード");
    }

    #[test]
    fn each_side_reads_the_nat_mark_the_other_wrote_and_cancelling_forgets_it() {
        use higanr_core::nat::{NatMark, Symmetry};
        let (mut a, mut b) = pair();
        let mark_a = NatMark {
            symmetry: Symmetry::Yes,
            upnp: true,
        };
        let mark_b = NatMark {
            symmetry: Symmetry::No,
            upnp: false,
        };
        a.w.set_nat(mark_a);
        b.w.set_nat(mark_b);
        assert_eq!(a.slot.peer_nat(), None, "読む前は無い");
        a.w.handle(Order::Create);
        let offer = a.clip.text().unwrap();
        // 始める側のコードに自分のネットワーク種別のフラグが載っている（読み戻して検証する）。
        let read = higanr_core::code::read_initiator(&offer, net_udp::now_unix()).unwrap();
        assert_eq!(read.nat, mark_a);
        b.clip.set(&offer);
        b.w.handle(Order::Paste);
        assert_eq!(b.slot.peer_nat(), Some(mark_a), "返す側は相手の印を読んだ");
        let reply = b.clip.text().unwrap();
        a.clip.set(&reply);
        a.w.handle(Order::Paste);
        assert_eq!(
            a.slot.peer_nat(),
            Some(mark_b),
            "始める側は返すコードの印を読んだ"
        );
        // 取りやめたときと新しく作ったときは忘れる。残すと次の相手に出す文を前の相手のフラグで選んでしまう。
        a.w.handle(Order::Create);
        assert_eq!(
            a.slot.peer_nat(),
            None,
            "作り直したのに前の相手の印が残った"
        );
        b.w.handle(Order::Cancel);
        assert_eq!(
            b.slot.peer_nat(),
            None,
            "取りやめたのに前の相手の印が残った"
        );
    }

    /// ホストの決め方は役割の乱数をiniで決めていない接続だけで使い、自分のネットワーク種別のフラグを名乗る。
    #[test]
    fn host_pick_is_offered_only_when_the_nonce_is_not_fixed() {
        use higanr_core::nat::{NatMark, Symmetry};
        let mut a = side("alice", 41_111, 0xF000, T);
        let mut b = side_with("bob", 41_112, 0x0F00, T, "nonce = 7\n", None);
        let mark_a = NatMark {
            symmetry: Symmetry::No,
            upnp: true,
        };
        a.w.set_nat(mark_a);
        b.w.set_nat(mark_a);
        a.w.handle(Order::Create);
        b.clip.set(&a.clip.text().unwrap());
        b.w.handle(Order::Paste);
        assert_eq!(
            b.slot.generation(),
            1,
            "効く期間: b はセッションの設定を登録した"
        );
        assert_eq!(
            b.slot.host_pick(),
            None,
            "nonce を決めた実行が決め方を名乗った"
        );
        a.clip.set(&b.clip.text().unwrap());
        a.w.handle(Order::Paste);
        assert_eq!(a.slot.generation(), 1);
        assert_eq!(a.slot.host_pick(), Some(mark_a));
    }

    #[test]
    fn short_empty_and_unreadable_clipboards_are_refused_before_reading() {
        let mut a = side("alice", 41_101, 0xF000, T);
        a.w.handle(Order::Paste);
        assert_eq!(last_event(&a), Event::Empty);
        for text in ["0", "delay", &"x".repeat(code::MIN_CODE_CHARS - 1)] {
            a.clip.set(text);
            a.w.handle(Order::Paste);
            let n = a.link.note().unwrap();
            assert_eq!(n.event, Event::Short, "{text:?}");
            assert_eq!(n.paste_len as usize, text.chars().count());
        }
        a.clip.set(&format!("  {}  \r\n", "y".repeat(10)));
        a.w.handle(Order::Paste);
        assert_eq!(a.link.note().unwrap().paste_len, 10);
        a.clip.0.lock().unwrap().fail_read = true;
        a.w.handle(Order::Paste);
        assert_eq!(last_event(&a), Event::Unreadable);
        assert_eq!(a.slot.generation(), 0, "どれでもセッションの設定を置かない");
        assert_eq!(a.link.note().unwrap().state, CodeState::Idle);
    }

    /// バージョン0の始める側のコード（`higanr_core::code`の検査のバージョン0のgoldenと同じ文字。アドレスはloopbackと文書用のIPv6）。
    const OFFER_V0: &str =
        "AAFEMyIRANJJawAAAAACYWIAAQIDBAUGBwgJCgsMDQ4PAgEEfwAAAZm3BAYgAQ24AAAAAAAAAAAAAAABWBsEJ6ZI";

    #[test]
    fn a_code_of_another_version_is_named_with_its_version() {
        let (mut a, mut b) = pair();
        b.clip.set(OFFER_V0);
        b.w.handle(Order::Paste);
        assert_eq!(last_event(&b), Event::OtherVersion);
        assert_eq!(b.link.note().unwrap().peer_ver, 0);
        assert_eq!(b.link.note().unwrap().state, CodeState::Idle);
        assert!(b.w.sw.is_none(), "断られた貼り付けで返す側にならない");
        assert_eq!(b.slot.generation(), 0, "断ったのにセッションの設定を置いた");
        a.w.handle(Order::Create);
        b.clip.set(&a.clip.text().unwrap());
        b.w.handle(Order::Paste);
        assert_eq!(last_event(&b), Event::ReplyMade);
    }

    #[test]
    fn refusals_name_the_reason_and_keep_the_state() {
        let (mut a, mut b) = pair();
        // 本物のコードの真ん中の1文字を替えたので検算が合わない → Broken。作りかけた返す側は捨てる。
        a.w.handle(Order::Create);
        let offer = a.clip.text().unwrap();
        let mut damaged: Vec<char> = offer.chars().collect();
        let mid = damaged.len() / 2;
        damaged[mid] = if damaged[mid] == 'A' { 'B' } else { 'A' };
        b.clip.set(&damaged.iter().collect::<String>());
        b.w.handle(Order::Paste);
        assert_eq!(last_event(&b), Event::Broken);
        assert_eq!(b.link.note().unwrap().state, CodeState::Idle);
        assert!(b.w.sw.is_none(), "断られた貼り付けで返す側にならない");
        b.w.handle(Order::Paste);
        assert_eq!(last_event(&b), Event::Broken);
        a.clip.set(&offer);
        a.w.handle(Order::Paste);
        assert_eq!(last_event(&a), Event::OwnCode);
        assert_eq!(a.link.note().unwrap().state, CodeState::Offered);
        assert!(a.w.sw.is_some());
        b.w.handle(Order::Create);
        let b_offer = b.clip.text().unwrap();
        a.clip.set(&b_offer);
        a.w.handle(Order::Paste);
        assert_eq!(last_event(&a), Event::BothOffer);
        assert_eq!(a.slot.generation(), 0);
        let mut c = side("carol", 41_103, 0x0A00, T);
        let mut d = side("dave", 41_104, 0x00F0, T);
        c.w.handle(Order::Create);
        let c_offer = c.clip.text().unwrap();
        d.clip.set(&c_offer);
        d.w.handle(Order::Paste);
        let d_reply = d.clip.text().unwrap();
        let mut e = side("erin", 41_105, 0x00A0, T);
        e.clip.set(&d_reply);
        e.w.handle(Order::Paste);
        assert_eq!(last_event(&e), Event::BothAnswer);
        assert!(e.w.sw.is_none());
        // 前に作った自分のコードへの返答（sessionが違う）→ WrongSession。
        c.w.handle(Order::Create);
        c.clip.set(&d_reply);
        c.w.handle(Order::Paste);
        assert_eq!(last_event(&c), Event::WrongSession);
        assert_eq!(c.slot.generation(), 0);
    }

    #[test]
    fn a_version_or_build_refusal_keeps_the_peers_number_for_the_menu() {
        let (mut a, _b) = pair();
        let seen = |s: &Side| (s.w.note.peer_ver, s.w.note.peer_build);
        a.w.note_refusal(Kind::Refused(Refusal::OtherVersion { theirs: 7 }));
        assert_eq!(seen(&a), (7, 0));
        a.w.note_refusal(Kind::Refused(Refusal::OtherBuild { theirs: 456 }));
        assert_eq!(seen(&a), (7, 456));
        a.w.note_refusal(Kind::Refused(Refusal::Internal));
        assert_eq!(seen(&a), (7, 456), "ほかの断りは番号を変えない");
    }

    #[test]
    fn cancel_forgets_the_code_and_replaces_a_started_link() {
        let (mut a, mut b) = pair();
        a.w.handle(Order::Create);
        a.w.handle(Order::Cancel);
        assert_eq!(last_event(&a), Event::Cancelled);
        assert_eq!(a.link.note().unwrap().state, CodeState::Idle);
        assert!(a.w.sw.is_none());
        assert_eq!(
            a.slot.generation(),
            0,
            "セッションはまだ作っていないので何も置かない"
        );
        a.w.handle(Order::Create);
        let offer = a.clip.text().unwrap();
        b.clip.set(&offer);
        b.w.handle(Order::Paste);
        let reply = b.clip.text().unwrap();
        a.clip.set(&reply);
        a.w.handle(Order::Paste);
        assert_eq!(a.slot.generation(), 1);
        a.w.handle(Order::Cancel);
        assert_eq!(a.slot.generation(), 2, "繋がらないセッションに置き直した");
        assert_eq!(last_event(&a), Event::Cancelled);
        assert_eq!(a.link.note().unwrap().state, CodeState::Idle);
    }

    #[test]
    fn making_a_new_code_stops_the_link_to_the_previous_peer() {
        let (mut a, mut b) = pair();
        a.w.handle(Order::Create);
        assert_eq!(a.slot.generation(), 0);
        b.clip.set(&a.clip.text().unwrap());
        b.w.handle(Order::Paste);
        assert!(b.slot.has_peer());
        b.w.handle(Order::Create);
        assert!(!b.slot.has_peer(), "前の相手への接続が続く");
        assert_eq!(b.link.note().unwrap().state, CodeState::Offered);
    }

    #[test]
    fn a_code_made_after_cancelling_a_link_still_expires() {
        let (mut a, mut b) = pair();
        a.w.handle(Order::Create);
        b.clip.set(&a.clip.text().unwrap());
        b.w.handle(Order::Paste);
        b.w.timing.window = Duration::ZERO;
        b.w.check_window();
        assert_ne!(last_event(&b), Event::GaveUp, "相手へ接続しに行く間");
        b.w.handle(Order::Cancel);
        b.w.handle(Order::Create);
        b.w.check_window();
        assert_eq!(last_event(&b), Event::GaveUp);
    }

    #[test]
    fn the_menu_seat_and_the_code_side_reach_the_link_settings() {
        use higanr_core::seat_pick::SeatAsk;
        use higanr_core::wire::{Arrival, SeatWish};
        let (mut a, mut b) = pair();
        a.link.send(higanr_core::net_menu::Cmd::Seat(SeatWish::Any));
        a.w.handle(Order::Create);
        let offer = a.clip.text().unwrap();
        b.clip.set(&offer);
        b.w.handle(Order::Paste);
        let reply = b.clip.text().unwrap();
        a.clip.set(&reply);
        a.w.handle(Order::Paste);
        assert_eq!(
            a.slot.offered_seat(),
            Some(Some(SeatAsk {
                wish: SeatWish::Any,
                arrival: Arrival::First,
            })),
            "作った側は先・メニューの値"
        );
        assert_eq!(
            b.slot.offered_seat(),
            Some(Some(SeatAsk {
                wish: SeatWish::Any,
                arrival: Arrival::Second,
            })),
            "貼った側は後・変えていなければメニューの初めの値（ini に host_seat が無ければおまかせ）"
        );
    }

    #[test]
    fn an_untouched_menu_names_the_host_seat_from_the_ini() {
        use higanr_core::seat_pick::SeatAsk;
        use higanr_core::wire::{Arrival, SeatWish};
        let mut a = side("alice", 41_101, 0xF000, T);
        let mut b = side_with("bob", 41_102, 0x0F00, T, "host_seat = 2\n", None);
        a.w.handle(Order::Create);
        let offer = a.clip.text().unwrap();
        b.clip.set(&offer);
        b.w.handle(Order::Paste);
        let reply = b.clip.text().unwrap();
        a.clip.set(&reply);
        a.w.handle(Order::Paste);
        assert_eq!(
            b.slot.offered_seat(),
            Some(Some(SeatAsk {
                wish: SeatWish::P2,
                arrival: Arrival::Second,
            })),
            "変えていない貼った側は、ini の host_seat（2）の席を名乗る"
        );
    }

    #[test]
    fn a_shape_change_after_placing_is_told_once() {
        let (mut a, mut b) = pair();
        a.w.handle(Order::Create);
        let offer = a.clip.text().unwrap();
        a.link.send(higanr_core::net_menu::Cmd::Shape(
            Pick::Rollback(2),
            DelayChoice::Fixed(2),
        ));
        b.clip.set(&offer);
        b.w.handle(Order::Paste);
        let reply = b.clip.text().unwrap();
        a.clip.set(&reply);
        a.w.handle(Order::Paste);
        a.w.check_shape_late();
        assert_ne!(last_event(&a), Event::ShapeLate, "置いたときの値のまま");
        a.link.send(higanr_core::net_menu::Cmd::Shape(
            Pick::Delay,
            DelayChoice::Fixed(2),
        ));
        a.w.check_shape_late();
        assert_eq!(last_event(&a), Event::ShapeLate);
        let seq = a.link.note().unwrap().seq;
        a.w.check_shape_late();
        assert_eq!(
            a.link.note().unwrap().seq,
            seq,
            "同じ値のままならもう言わない"
        );
        a.w.handle(Order::Cancel);
        a.link.send(higanr_core::net_menu::Cmd::Shape(
            Pick::Rollback(0),
            DelayChoice::Fixed(0),
        ));
        let seq = a.link.note().unwrap().seq;
        a.w.check_shape_late();
        assert_eq!(a.link.note().unwrap().seq, seq);
    }

    #[test]
    fn placing_puts_the_menu_delay_on_the_slot_and_a_late_delay_change_is_told() {
        let (mut a, mut b) = pair();
        a.w.handle(Order::Create);
        let offer = a.clip.text().unwrap();
        a.link.send(higanr_core::net_menu::Cmd::Shape(
            Pick::Rollback(2),
            DelayChoice::Fixed(5),
        ));
        b.clip.set(&offer);
        b.w.handle(Order::Paste);
        let reply = b.clip.text().unwrap();
        a.clip.set(&reply);
        a.w.handle(Order::Paste);
        assert_eq!(a.slot.start(), Some(DelayChoice::Fixed(5)));
        assert_eq!(b.slot.start(), None, "決めていない側に載った");
        a.w.check_shape_late();
        assert_ne!(last_event(&a), Event::ShapeLate, "置いたときの値のまま");
        a.link.send(higanr_core::net_menu::Cmd::Shape(
            Pick::Rollback(2),
            DelayChoice::Auto,
        ));
        a.w.check_shape_late();
        assert_eq!(last_event(&a), Event::ShapeLate);
    }

    #[test]
    fn the_window_ends_the_wait_without_closing_the_net() {
        let t = Timing {
            poll: Duration::from_millis(10),
            window: Duration::from_millis(50),
        };
        let mut a = side("alice", 41_101, 0xF000, t);
        a.w.check_window();
        assert_ne!(
            last_event_or_none(&a),
            Some(Event::GaveUp),
            "まだ何もしていない"
        );
        a.w.handle(Order::Create);
        a.w.check_window();
        assert_ne!(last_event(&a), Event::GaveUp, "期間の内");
        std::thread::sleep(Duration::from_millis(80));
        a.w.check_window();
        assert_eq!(last_event(&a), Event::GaveUp);
        assert_eq!(a.link.note().unwrap().state, CodeState::Idle);
        assert!(a.w.sw.is_none());
        assert!(
            !a.slot.gave_up(),
            "ネットワークは終わらせない（メニューからやり直せる）"
        );
        // セッションを作った後は期間が切れても待ちをやめない。
        let (mut a, mut b) = (
            side("alice", 41_101, 0xF000, t),
            side("bob", 41_102, 0x0F00, t),
        );
        a.w.handle(Order::Create);
        b.clip.set(&a.clip.text().unwrap());
        b.w.handle(Order::Paste);
        std::thread::sleep(Duration::from_millis(80));
        b.w.check_window();
        assert_ne!(last_event(&b), Event::GaveUp);
        assert_eq!(b.link.note().unwrap().state, CodeState::Replied);
    }

    fn last_event_or_none(s: &Side) -> Option<Event> {
        s.link.note().map(|n| n.event)
    }

    #[test]
    fn every_refusal_maps_to_its_own_event() {
        let all = [
            (Refusal::Unreadable, Event::Unreadable),
            (Refusal::OwnCode, Event::OwnCode),
            (Refusal::BothOffer, Event::BothOffer),
            (Refusal::BothAnswer, Event::BothAnswer),
            (Refusal::Broken, Event::Broken),
            (Refusal::Expired, Event::Expired),
            (Refusal::WrongSession, Event::WrongSession),
            (Refusal::WrongKind, Event::WrongKind),
            (Refusal::NoRoute, Event::NoRoute),
            (Refusal::Internal, Event::Internal),
            (Refusal::OtherVersion { theirs: 0 }, Event::OtherVersion),
        ];
        let mut seen = std::collections::HashSet::new();
        for (r, e) in all {
            assert_eq!(event_of(Kind::Refused(r)), e);
            assert!(seen.insert(e.code()), "同じ出来事に 2 つの断りが対応する");
        }
        assert_eq!(event_of(Kind::Info), Event::Broken);
    }

    // ---- ルームの経路 ----
    //
    // 接続する検査はloopbackの偽サーバー（`net_room::fake`）と本物のWinHTTPを使って実時間で走る。遅いので`#[ignore]`を付け、`--ignored`のときだけ走らせる。
    // 外へは接続しない（`127.0.0.1`と`Proxy::Direct`）。ルーム名は合成の文字だけを使う。

    use crate::net_room::fake::FakeServer;
    use crate::net_room::{Base, RoomOptions};
    use crate::room_win::{Proxy, Timeouts};
    use higanr_core::net_menu::{Cmd, RoomItem, RoomNameWhy};
    use higanr_core::room::State as RoomState;

    fn room_opts(base: &str) -> RoomOptions {
        RoomOptions {
            base: Base::parse(base).unwrap(),
            proxy: Proxy::Direct,
            timeouts: Timeouts {
                resolve_ms: 2_000,
                connect_ms: 2_000,
                send_ms: 2_000,
                response_ms: 2_000,
                close_wait_ms: 500,
            },
        }
    }

    fn log_of(s: &Side) -> String {
        s.w.shared
            .notes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .join("\n")
    }

    /// 監視の処理の本体と同じ順で各tickを呼び、`stop`がtrueを返すまで繰り返す。`secs`秒を越えたら状態を出して失敗する。
    fn pump(sides: &mut [&mut Side], secs: u64, stop: impl Fn(&[&mut Side]) -> bool) {
        let t0 = Instant::now();
        loop {
            for s in sides.iter_mut() {
                s.w.lobby_tick();
                s.w.queue_tick();
                s.w.room_tick();
                s.w.sync_own_lobby();
                s.w.check_window();
            }
            if stop(sides) {
                return;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(secs),
                "{secs} 秒で終わらない: {:?}\n{}",
                sides.iter().map(|s| s.link.note()).collect::<Vec<_>>(),
                sides
                    .iter()
                    .map(|s| log_of(s))
                    .collect::<Vec<_>>()
                    .join("\n---\n")
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// メニューで決めたルーム名を本物と同じ経路（`UiLink::send`と指示の取り出し）で監視の処理へ渡す。使えない名前は空にして渡す。
    fn choose(s: &mut Side, name: &str) {
        s.link
            .send(Cmd::Room(RoomBuf::from_name(name).unwrap_or_default()));
        while let Some(o) = s.link.take_order() {
            s.w.handle(o);
        }
    }

    #[test]
    fn room_names_are_refused_before_connecting_and_never_logged() {
        // 断るので接続しない。万一接続してもloopbackの閉じたポートに向かう。
        let opts = || Some(room_opts("ws://127.0.0.1:9"));
        let mut a = side_with(
            "alice",
            41_121,
            0xF000,
            T,
            "room_server = http://127.0.0.1:9\n",
            opts(),
        );
        a.clip.set("synth-clip");
        a.w.handle(Order::Room);
        let n = a.link.note().unwrap();
        assert_eq!(
            (n.event, n.room_why),
            (Event::RoomNameBad, RoomNameWhy::Empty)
        );
        assert!(a.w.room.is_none(), "決まっていない名で繋ぎ始めた");
        assert_eq!(a.clip.0.lock().unwrap().reads, 0, "クリップボードを読んだ");
        choose(&mut a, "");
        let n = a.link.note().unwrap();
        assert_eq!(
            (n.event, n.room_why),
            (Event::RoomNameBad, RoomNameWhy::Empty)
        );
        assert!(a.w.room.is_none(), "空の名で繋ぎ始めた");
        a.w.handle(Order::Create);
        choose(&mut a, "");
        assert_eq!(a.link.note().unwrap().state, CodeState::Offered);
        assert!(a.w.sw.is_some());
        assert_eq!(a.slot.generation(), 0);
        let log = log_of(&a);
        assert!(!log.contains("synth"), "本ログにルーム名: {log}");
        assert!(log.contains("ルーム名を断った"), "{log}");
        // iniの`room`はメニューの入力の初めの値になるだけで監視の処理は読まない。
        let mut b = side_with(
            "bob",
            41_122,
            0x0F00,
            T,
            "room_server = http://127.0.0.1:9\nroom = synth-ini\n",
            opts(),
        );
        b.w.handle(Order::Room);
        let n = b.link.note().unwrap();
        assert_eq!(
            (n.event, n.room_why),
            (Event::RoomNameBad, RoomNameWhy::Empty),
            "ini の room をルーム名に使った"
        );
        assert!(!log_of(&b).contains("synth"));
    }

    #[test]
    fn room_failures_and_items_map_to_their_own_kinds() {
        use higanr_core::room::Why;
        let all = [
            (
                Failure::Unresponsive(Why::NoAnswer),
                Event::RoomUnresponsive,
            ),
            (
                Failure::RateLimited {
                    retry_after_secs: 60,
                },
                Event::RoomBusy,
            ),
            (Failure::RoomInUse, Event::RoomInUse),
            (Failure::BadRoomName, Event::RoomRefused),
            (Failure::Expired, Event::RoomExpired),
            (Failure::PeerLeft, Event::RoomPeerLeft),
        ];
        let mut seen = std::collections::HashSet::new();
        for (f, e) in all {
            assert_eq!(room_failure_event(f), e, "{f:?}");
            assert!(seen.insert(e.code()), "{f:?}");
        }
        assert_eq!(
            room_failure_event(Failure::RoomFull),
            Event::RoomInUse,
            "古いサーバーの room_full も使用中の文"
        );
        for (k, e) in [
            (
                Kind::Refused(Refusal::OtherVersion { theirs: 0 }),
                Event::OtherVersion,
            ),
            (Kind::Refused(Refusal::NoRoute), Event::NoRoute),
            (Kind::Refused(Refusal::Internal), Event::Internal),
            (Kind::Refused(Refusal::Broken), Event::RoomBadCode),
            (Kind::Refused(Refusal::Expired), Event::RoomBadCode),
            (Kind::Refused(Refusal::BothOffer), Event::RoomBadCode),
        ] {
            assert_eq!(room_refusal_event(k), e, "{k:?}");
        }
        let initial = RoomBuf::from_name("synth-start").unwrap();
        let item = |extra: &str| {
            crate::script_win::room_item(
                &crate::net_config::from_text(&format!(
                    "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = game\n{extra}"
                ))
                .unwrap()
                .unwrap(),
                initial,
            )
        };
        assert_eq!(item(""), RoomItem::Off, "room_server が無いのに項目を出す");
        assert_eq!(item("room_server =\n"), RoomItem::Off);
        assert_eq!(
            item("room_server = https://r.example.dev\n"),
            RoomItem::On(initial)
        );
        assert_eq!(
            item("room_server = https://r.example.dev\nroom = synth\n"),
            RoomItem::On(initial),
            "ini の room は入力の初めの値で、項目の出し分けや初めの値の計算（`room_input::initial`）には、ここでは関わらない"
        );
    }

    #[test]
    #[ignore = "loopback の偽サーバーと本物の WinHTTP で実時間に回す（1 秒ほど）。全件の回（build.bat）で --ignored で走る"]
    fn two_watchers_meet_in_a_room_without_touching_the_clipboard() {
        let srv = FakeServer::start();
        let base = srv.base();
        // 先に入る始める側は`window`を短くし、ルームで待つ間は`window`を過ぎても諦めないことも見る。
        let short = Timing {
            poll: Duration::from_millis(10),
            window: Duration::from_millis(30),
        };
        let mut a = side_with(
            "alice",
            41_131,
            0xF000,
            short,
            &format!("room_server = {base}\n"),
            Some(room_opts(&base)),
        );
        let mut b = side_with(
            "bob",
            41_132,
            0x0F00,
            T,
            &format!("room_server = {base}\n"),
            Some(room_opts(&base)),
        );
        let last_dir = crate::test_dir::temp_dir("room_meet");
        a.w.ui.ini_path = Some(ini_in(&last_dir));
        let b_clip = "  unrelated clipboard text\r\n";
        b.clip.set(b_clip);
        choose(&mut a, "Synth-Room-7");
        let n = a.link.note().unwrap();
        assert_eq!(
            (n.event, n.state),
            (Event::RoomJoining, CodeState::RoomJoining)
        );
        pump(&mut [&mut a], 5, |s| {
            s[0].link.note().unwrap().state == CodeState::RoomWaiting
                && srv.texts_matching(|t| t.starts_with(r#"{"t":"offer""#)) == 1
        });
        assert_eq!(
            a.w.room.as_ref().and_then(|r| r.side),
            Some(CodeSide::Offer)
        );
        let n = a.link.note().unwrap();
        assert_eq!(n.event, Event::RoomWaiting);
        let waited = (net_udp::now_unix() as u32).wrapping_sub(n.since);
        assert!(waited <= 10, "待ち始めた時刻が今でない（{waited} 秒前）");
        assert_eq!(
            room_of(&last_dir),
            RoomBuf::from_name("Synth-Room-7"),
            "決めた名を ini に書いていない"
        );
        let shown: String = n
            .room
            .iter()
            .take_while(|&&u| u != 0)
            .map(|&u| char::from_u32(u32::from(u)).unwrap())
            .collect();
        assert_eq!(shown, "Synth-Room-7", "画面のルーム名");
        std::thread::sleep(Duration::from_millis(60));
        a.w.check_window();
        assert_eq!(a.link.note().unwrap().state, CodeState::RoomWaiting);
        // 後から入る側（大小だけ違う名。サーバーが揃えて同じルームにする）。
        choose(&mut b, "synth-room-7");
        // 登録した瞬間の（ルームの状態, 側）。次のポーリングで`Holding`に変わるので後からは読めない。
        type AtPlace = Option<(RoomState, Option<CodeSide>)>;
        let mut b_state_at_place: Option<AtPlace> = None;
        let t0 = Instant::now();
        while a.slot.generation() == 0 || b.slot.generation() == 0 {
            a.w.room_tick();
            b.w.room_tick();
            if b_state_at_place.is_none() && b.slot.generation() > 0 {
                b_state_at_place = Some(b.w.room.as_ref().map(|r| (r.conn.state(), r.side)));
            }
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "置かない: {:?} {:?}\n{}\n---\n{}",
                a.link.note(),
                b.link.note(),
                log_of(&a),
                log_of(&b)
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            b_state_at_place,
            Some(Some((RoomState::AwaitClose, Some(CodeSide::Answer)))),
            "返す側がサーバーの 1000 を待ってから置いた（か、後から入った側が返す側でない）"
        );
        assert_eq!((a.slot.generation(), b.slot.generation()), (1, 1));
        for (s, peer) in [(&a, "bob"), (&b, "alice")] {
            let n = s.link.note().unwrap();
            assert_eq!(
                (n.event, n.state),
                (Event::RoomPeer, CodeState::RoomLinking)
            );
            let name: String = n
                .name
                .iter()
                .take_while(|&&u| u != 0)
                .map(|&u| char::from_u32(u32::from(u)).unwrap())
                .collect();
            assert_eq!(name, peer);
        }
        // 成立の後もルームの接続は保ち（ルーム名を使用中にする）、メニューのイベントは変えない。
        pump(&mut [&mut a, &mut b], 5, |s| {
            s.iter().all(|x| {
                x.w.room
                    .as_ref()
                    .is_some_and(|r| r.conn.state() == RoomState::Holding)
            })
        });
        for s in [&a, &b] {
            assert_eq!(s.link.note().unwrap().event, Event::RoomPeer);
            assert!(log_of(s).contains("ルームの手順を終えた"), "{}", log_of(s));
        }
        // 同じ名で入ろうとした3人目には「このルーム名は使用されています。」。
        let mut c = side_with(
            "carol",
            41_133,
            0x00F0,
            T,
            &format!("room_server = {base}\n"),
            Some(room_opts(&base)),
        );
        choose(&mut c, "SYNTH-ROOM-7");
        pump(&mut [&mut c], 5, |s| s[0].w.room.is_none());
        let n = c.link.note().unwrap();
        assert_eq!((n.event, n.state), (Event::RoomInUse, CodeState::Idle));
        let mut out = [higanr_core::net_menu::LineBuf::new(); 2];
        let mut st = [higanr_core::ui_layout::RowStyle::Normal; 2];
        higanr_core::net_menu::corner_lines(
            higanr_core::net_menu::Conn::Waiting,
            &n,
            net_udp::now_unix(),
            None,
            higanr_core::lang::Lang::Ja,
            &mut out,
            &mut st,
        );
        assert_eq!(out[0].as_str(), "このルーム名は使用されています。");
        assert!(
            a.w.room.is_some() && b.w.room.is_some(),
            "3 人目で 2 人の接続が切れた"
        );
        // 始める側がタイトルへ戻る（接続した後の定期処理を止める）とルームの接続を閉じる。
        a.w.shared
            .stop
            .store(true, std::sync::atomic::Ordering::Release);
        a.w.serve_linked();
        assert!(
            a.w.room.is_none(),
            "見回りを終えてもルームの接続を持っている"
        );
        assert!(
            log_of(&a).contains("ルームサーバーとの接続を閉じました"),
            "{}",
            log_of(&a)
        );
        // 返す側ではサーバーに閉じられてもセッションの設定とメニューのイベントは変わらない。
        let b_shared = Arc::clone(&b.w.shared);
        std::thread::scope(|sc| {
            let linked = sc.spawn(|| b.w.serve_linked());
            let t0 = Instant::now();
            let read = loop {
                let seen = b_shared
                    .notes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .any(|l| l.contains("ルームサーバーとの接続が閉じた"));
                if seen || t0.elapsed() >= Duration::from_secs(5) {
                    break seen;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            // 失敗で抜ける前に監視のスレッドを止める。残すと`scope`が待ち続ける。
            b_shared
                .stop
                .store(true, std::sync::atomic::Ordering::Release);
            linked.join().unwrap();
            assert!(read, "接続した後の見回りがルームの接続の終わりを読まない");
        });
        assert!(b.w.room.is_none());
        let n = b.link.note().unwrap();
        assert_eq!(
            (n.event, n.state),
            (Event::RoomPeer, CodeState::RoomLinking)
        );
        assert_eq!(b.slot.generation(), 1);
        assert!(!b.slot.is_done());
        let lb = log_of(&b);
        assert!(lb.contains("ルームサーバーとの接続が閉じた"), "{lb}");
        for bad in [
            "ルームで待てませんでした",
            "終わりませんでした",
            "応答しません",
        ] {
            assert!(!lb.contains(bad), "{bad}: {lb}");
        }
        // 2人が抜けたルームは空くので次に入った人は始める側になる。
        let mut next =
            RoomConn::start(&room_opts(&base), &RoomName::parse("synth-room-7").unwrap()).unwrap();
        let t0 = Instant::now();
        loop {
            let evs = next.poll();
            if let Some(e) = evs
                .iter()
                .find(|e| matches!(e, room::Event::Joined { .. } | room::Event::Failed(_)))
            {
                assert!(
                    matches!(
                        e,
                        room::Event::Joined {
                            role: Role::Offer,
                            ..
                        }
                    ),
                    "{e:?}"
                );
                break;
            }
            assert!(t0.elapsed() < Duration::from_secs(5), "入れない");
            std::thread::sleep(Duration::from_millis(2));
        }
        next.cancel();
        assert!(a.clip.writes().is_empty(), "{:?}", a.clip.writes());
        assert!(b.clip.writes().is_empty(), "{:?}", b.clip.writes());
        assert_eq!(b.clip.text().as_deref(), Some(b_clip));
        assert_eq!(
            (
                a.clip.0.lock().unwrap().reads,
                b.clip.0.lock().unwrap().reads
            ),
            (0, 0),
            "ルームの経路がクリップボードを読んだ"
        );
        let _ = std::fs::remove_dir_all(&last_dir);
        // ルーム名は本ログに出ない（パスには打った文字のまま載る）。
        let logs = format!("{}\n{}", log_of(&a), log_of(&b));
        assert!(!logs.to_lowercase().contains("synth-room"), "{logs}");
        assert!(logs.contains("ルームに入りました"), "{logs}");
        let paths = srv.seen.paths.lock().unwrap().clone();
        assert!(
            paths.contains(&"/v0/rooms/Synth-Room-7".to_string()),
            "{paths:?}"
        );
        assert!(
            paths.contains(&"/v0/rooms/synth-room-7".to_string()),
            "{paths:?}"
        );
        assert_eq!(srv.texts_matching(|t| t.starts_with(r#"{"t":"answer""#)), 1);
    }

    #[test]
    #[ignore = "loopback の偽サーバーと本物の WinHTTP で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn room_failures_end_the_wait_with_their_own_lines() {
        let srv = FakeServer::start();
        let base = srv.base();
        let watcher = |extra: &str, opts_base: &str| {
            side_with(
                "alice",
                41_141,
                0xF000,
                T,
                &format!("room_server = {base}\n{extra}"),
                Some(room_opts(opts_base)),
            )
        };
        let ends = |s: &mut Side, want: Event| {
            choose(s, "synth-fail");
            pump(&mut [&mut *s], 8, |x| {
                x[0].w.room.is_none() && x[0].link.note().unwrap().event != Event::RoomJoining
            });
            let n = s.link.note().unwrap();
            assert_eq!((n.event, n.state), (want, CodeState::Idle), "{}", log_of(s));
            let mut out = [higanr_core::net_menu::LineBuf::new(); 2];
            let mut st = [higanr_core::ui_layout::RowStyle::Normal; 2];
            let k = higanr_core::net_menu::corner_lines(
                higanr_core::net_menu::Conn::Waiting,
                &n,
                net_udp::now_unix(),
                None,
                higanr_core::lang::Lang::Ja,
                &mut out,
                &mut st,
            );
            assert_eq!(k, 2, "{want:?} の左上の行");
            assert_eq!(s.slot.generation(), 0);
            assert!(s.clip.writes().is_empty());
            assert!(!log_of(s).contains("synth"), "{}", log_of(s));
            (n, out[0].as_str().to_string())
        };
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("ws://{}", l.local_addr().unwrap())
        };
        let mut s = watcher("", &dead);
        let (_, l0) = ends(&mut s, Event::RoomUnresponsive);
        assert_eq!(l0, "サーバーが応答しません。");
        // ルームで失敗した後も同じ監視の処理のまま接続コードで接続できる。
        s.w.handle(Order::Create);
        let n = s.link.note().unwrap();
        assert_eq!((n.event, n.state), (Event::Made, CodeState::Offered));
        assert!(
            s.clip
                .text()
                .is_some_and(|t| t.len() >= code::MIN_CODE_CHARS)
        );
        for (status, body, want) in [
            (409, r#"{"error":"room_in_use"}"#, Event::RoomInUse),
            (409, r#"{"error":"room_full"}"#, Event::RoomInUse),
            (
                429,
                r#"{"error":"rate_limited","retry_after":60}"#,
                Event::RoomBusy,
            ),
            (400, r#"{"error":"bad_room_name"}"#, Event::RoomRefused),
        ] {
            *srv.knobs.forced.lock().unwrap() = Some((status, body.to_string()));
            let mut s = watcher("", &base);
            let (n, _) = ends(&mut s, want);
            if want == Event::RoomBusy {
                assert_eq!(n.retry_secs, 60, "{status}");
            }
        }
        *srv.knobs.forced.lock().unwrap() = None;
        // 4410: 先に入って待つ側。後から入った（生の）返す側が、始める側のコードを受けた後に抜ける。
        let mut s = watcher("", &base);
        choose(&mut s, "synth-fail");
        pump(&mut [&mut s], 5, |_| {
            srv.texts_matching(|t| t.starts_with(r#"{"t":"offer""#)) == 1
        });
        let mut guest =
            RoomConn::start(&room_opts(&base), &RoomName::parse("synth-fail").unwrap()).unwrap();
        let t0 = Instant::now();
        loop {
            if guest
                .poll()
                .iter()
                .any(|e| matches!(e, room::Event::PeerCode(_)))
            {
                break;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "返す側に相手のコードが来ない"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        guest.cancel();
        pump(&mut [&mut s], 5, |x| x[0].w.room.is_none());
        let n = s.link.note().unwrap();
        assert_eq!((n.event, n.state), (Event::RoomPeerLeft, CodeState::Idle));
        assert_eq!(s.slot.generation(), 0);
        drop(guest);
        // 4408（ルームの期限切れ）。始める側で相手がまだ来ていない場合。
        // 1回目は自動で入り直すのでサーバーに`offer`が2通届く。
        // 入り直してから60秒経たないうちに切れた2回目は入り直さず、「期限が切れました」で終える。
        let offers = || srv.texts_matching(|t| t.starts_with(r#"{"t":"offer""#));
        let offers_before = offers();
        srv.knobs
            .room_ttl_ms
            .store(300, std::sync::atomic::Ordering::Release);
        let mut s = watcher("", &base);
        let (_, l0) = ends(&mut s, Event::RoomExpired);
        assert_eq!(l0, "ルームの期限が切れました。");
        assert_eq!(
            offers() - offers_before,
            2,
            "入り直していない（か 2 回以上入り直した）"
        );
        let log = log_of(&s);
        assert_eq!(log.matches("同じルーム名で入り直した").count(), 1, "{log}");
        assert!(!log.contains("synth"), "{log}");
        // 相手が来た後の期限切れでは入り直さない。ルームの期限は戻し、返答コードを待つ期限を短くする。
        // 返す側は`RoomConn`で直接入り、コードを受けたまま返答しない。
        srv.knobs
            .room_ttl_ms
            .store(0, std::sync::atomic::Ordering::Release);
        srv.knobs
            .answer_ttl_ms
            .store(400, std::sync::atomic::Ordering::Release);
        let offers_before = offers();
        let mut s = watcher("", &base);
        choose(&mut s, "synth-fail");
        pump(&mut [&mut s], 5, |_| offers() > offers_before);
        let mut guest =
            RoomConn::start(&room_opts(&base), &RoomName::parse("synth-fail").unwrap()).unwrap();
        let t0 = Instant::now();
        let mut got_code = false;
        while !got_code {
            got_code = guest
                .poll()
                .iter()
                .any(|e| matches!(e, room::Event::PeerCode(_)));
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "相手のコードが来ない"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        pump(&mut [&mut s], 8, |x| x[0].w.room.is_none());
        let n = s.link.note().unwrap();
        assert_eq!(
            (n.event, n.state),
            (Event::RoomExpired, CodeState::Idle),
            "{}",
            log_of(&s)
        );
        assert_eq!(offers() - offers_before, 1, "相手が来た後に入り直した");
        assert!(!log_of(&s).contains("入り直した"), "{}", log_of(&s));
        guest.cancel();
    }

    #[test]
    #[ignore = "loopback の偽サーバーと本物の WinHTTP で実時間に回す（1 秒ほど）。全件の回（build.bat）で --ignored で走る"]
    fn choosing_the_same_name_is_ignored_and_another_name_moves_to_the_new_room() {
        let srv = FakeServer::start();
        let base = srv.base();
        let offers = || srv.texts_matching(|t| t.starts_with(r#"{"t":"offer""#));
        let mut a = side_with(
            "alice",
            41_161,
            0xF000,
            T,
            &format!("room_server = {base}\n"),
            Some(room_opts(&base)),
        );
        let last_dir = crate::test_dir::temp_dir("room_rename");
        a.w.ui.ini_path = Some(ini_in(&last_dir));
        choose(&mut a, "name-x");
        pump(&mut [&mut a], 5, |_| offers() == 1);
        let gen_first = a.w.room_gen;
        choose(&mut a, "name-x");
        assert_eq!(a.w.room_gen, gen_first, "同じ名でルームの経路を作り直した");
        assert!(
            log_of(&a).contains("もう同じルームで待っている"),
            "{}",
            log_of(&a)
        );
        choose(&mut a, "name-y");
        assert_ne!(
            a.w.room_gen, gen_first,
            "別の名なのにルームの経路を作り直さない"
        );
        pump(&mut [&mut a], 5, |_| offers() == 2);
        assert_eq!(
            room_of(&last_dir),
            RoomBuf::from_name("name-y"),
            "新しい名を ini に書いていない"
        );
        let paths = srv.seen.paths.lock().unwrap().clone();
        assert!(paths.contains(&"/v0/rooms/name-x".to_string()), "{paths:?}");
        assert!(paths.contains(&"/v0/rooms/name-y".to_string()), "{paths:?}");
        assert_eq!(a.link.note().unwrap().state, CodeState::RoomWaiting);
        let _ = std::fs::remove_dir_all(&last_dir);
    }

    #[test]
    #[ignore = "loopback の偽サーバーと本物の WinHTTP で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn the_rejoin_keeps_waiting_and_stops_when_the_player_stops_waiting() {
        let srv = FakeServer::start();
        let base = srv.base();
        let offers = || srv.texts_matching(|t| t.starts_with(r#"{"t":"offer""#));
        let mk = |port: u16, nonce: u64| {
            side_with(
                "alice",
                port,
                nonce,
                T,
                &format!("room_server = {base}\n"),
                Some(room_opts(&base)),
            )
        };
        // 入り直したルームで相手が来るまで期限が切れない長さにする。期限はルームを作ったときの値で決まる。
        srv.knobs
            .room_ttl_ms
            .store(1_500, std::sync::atomic::Ordering::Release);
        // 入り直す瞬間も画面は「待っている」のまま。
        let mut a = mk(41_151, 0xF000);
        choose(&mut a, "synth-rejoin");
        let since = a.link.note().unwrap().since;
        let seen_waiting = std::cell::Cell::new(false);
        let regressed = std::cell::Cell::new(false);
        pump(&mut [&mut a], 5, |x| {
            let n = x[0].link.note().unwrap();
            match n.state {
                CodeState::RoomWaiting => seen_waiting.set(true),
                CodeState::RoomJoining if seen_waiting.get() => regressed.set(true),
                _ => {}
            }
            if seen_waiting.get() && n.event == Event::RoomJoining {
                regressed.set(true);
            }
            log_of(x[0]).contains("入り直した")
                && n.state == CodeState::RoomWaiting
                && offers() >= 2
        });
        let n = a.link.note().unwrap();
        assert_eq!(n.since, since, "入り直して待ち始めた時刻が変わった");
        assert_eq!(n.state, CodeState::RoomWaiting);
        assert!(seen_waiting.get());
        assert!(
            !regressed.get(),
            "入り直す間に状態が「つないでいます」へ戻った"
        );
        srv.knobs
            .room_ttl_ms
            .store(0, std::sync::atomic::Ordering::Release);
        let mut b = mk(41_152, 0x0F00);
        choose(&mut b, "synth-rejoin");
        let t0 = Instant::now();
        while a.slot.generation() == 0 || b.slot.generation() == 0 {
            a.w.room_tick();
            b.w.room_tick();
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "入り直したルームで会えない: {:?} {:?}\n{}\n---\n{}",
                a.link.note(),
                b.link.note(),
                log_of(&a),
                log_of(&b)
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        // 取りやめたか別の経路を選んだ後は期限が来ても入り直さない。
        for (i, stop) in [Order::Cancel, Order::Create].into_iter().enumerate() {
            let mut c = mk(41_153, 0xF000);
            srv.knobs
                .room_ttl_ms
                .store(300, std::sync::atomic::Ordering::Release);
            let base = offers();
            choose(&mut c, &format!("synth-stop-{i}"));
            // 「待っている」になってもコードはまだ偽サーバーへ送っている途中のことがある。届いてから数え始める。
            pump(&mut [&mut c], 5, |x| {
                x[0].link.note().unwrap().state == CodeState::RoomWaiting && offers() > base
            });
            let before = offers();
            c.w.handle(stop);
            assert!(c.w.room.is_none(), "{stop:?} の後もルームを持っている");
            if stop == Order::Cancel {
                assert_eq!(last_event(&c), Event::RoomCancelled);
            }
            let t = Instant::now();
            while t.elapsed() < Duration::from_millis(1200) {
                c.w.room_tick();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(offers(), before, "{stop:?} の後に入り直した");
            assert!(!log_of(&c).contains("入り直した"), "{}", log_of(&c));
        }
    }

    // ---- ルーム名ごとの一覧の経路 ----

    const LOBBY_BUILD: u32 = 14;

    fn lobby_side(name: &str, port: u16, nonce: u64, base: &str) -> Side {
        let mut s = side_with(
            name,
            port,
            nonce,
            T,
            &format!("room_server = {base}\n"),
            Some(room_opts(base)),
        );
        s.w.build = LOBBY_BUILD;
        s
    }

    /// メニューの指示を本物と同じ経路（`UiLink::send`と指示の取り出し）で監視の処理へ渡す。
    fn order(s: &mut Side, c: Cmd) {
        s.link.send(c);
        while let Some(o) = s.link.take_order() {
            s.w.handle(o);
        }
    }

    fn typed(name: &str) -> RoomBuf {
        RoomBuf::from_name(name).unwrap()
    }

    /// 一覧に募集を載せて割り当てのルームで待つところまで進め、そのルーム名を返す。
    fn lobby_wait(srv: &FakeServer, a: &mut Side, name: &str) -> LobbyRoom {
        let key = name.to_lowercase();
        order(a, Cmd::LobbyCreate(typed(name)));
        let n = a.link.note().unwrap();
        assert_eq!(
            (n.event, n.state),
            (Event::RoomJoining, CodeState::RoomJoining)
        );
        pump(&mut [&mut *a], 5, |s| {
            s[0].link.note().unwrap().state == CodeState::RoomWaiting
                && srv.lobby_wait_rooms(LOBBY_BUILD, &key).len() == 1
        });
        let rooms = srv.lobby_wait_rooms(LOBBY_BUILD, &key);
        LobbyRoom::parse(&rooms[0]).unwrap()
    }

    #[test]
    #[ignore = "loopback の偽サーバーと本物の WinHTTP で実時間に回す（1 秒ほど）。全件の回（build.bat）で --ignored で走る"]
    fn a_lobby_creator_waits_and_a_joiner_from_the_list_meets_it() {
        let srv = FakeServer::start();
        let base = srv.base();
        let mut a = lobby_side("alice", 41_141, 0xF000, &base);
        let mut b = lobby_side("bob", 41_142, 0x0F00, &base);
        let room = lobby_wait(&srv, &mut a, "Synth-Lobby");
        assert!(a.w.lobby.is_some(), "待つ間に一覧の接続を閉じた");
        assert_eq!(
            srv.lobby_rows(LOBBY_BUILD, "synth-lobby"),
            ["wait:alice"],
            "待機中の 1 件として載っていない"
        );
        assert_eq!(
            a.w.room.as_ref().map(|r| (r.name, r.side)),
            Some((room.name(), Some(CodeSide::Offer))),
            "割り当てのルームで始める側として待っていない"
        );
        assert_eq!(shown_room(&a.link.note().unwrap()), "Synth-Lobby");
        assert_eq!(
            a.link.own_lobby(),
            Some(room),
            "待つ間にメニューへ自分の行を渡していない"
        );
        // 2人目は一覧の行（割り当てのルーム名）から入る。
        order(&mut b, Cmd::LobbyJoin(typed("synth-lobby"), room));
        assert_eq!(b.link.note().unwrap().event, Event::RoomJoining);
        pump(&mut [&mut a, &mut b], 5, |s| {
            s.iter().all(|x| x.slot.generation() > 0)
        });
        for (s, created) in [(&a, true), (&b, false)] {
            let n = s.link.note().unwrap();
            assert_eq!(
                (n.event, n.state),
                (Event::RoomPeer, CodeState::RoomLinking)
            );
            assert!(
                s.w.met_lobby
                    .is_some_and(|m| m.created == created && m.room == room),
                "一覧の材料を覚えていない（作った側 {created}）"
            );
            assert_eq!(
                shown_room(&n),
                if created {
                    "Synth-Lobby"
                } else {
                    "synth-lobby"
                }
            );
        }
        assert_eq!(
            b.w.room.as_ref().and_then(|r| r.side),
            Some(CodeSide::Answer)
        );
        assert!(
            a.w.lobby.is_none(),
            "相手と会った後も待機中の1件を持っている"
        );
        a.w.sync_own_lobby();
        assert_eq!(a.link.own_lobby(), None, "会った後も自分の行を渡している");
        pump(&mut [&mut a, &mut b], 5, |_| {
            srv.lobby_rows(LOBBY_BUILD, "synth-lobby").is_empty()
        });
        for s in [&a, &b] {
            let log = log_of(s);
            assert!(
                !log.contains(room.name().as_str()),
                "割り当てのルーム名: {log}"
            );
            assert!(
                !log.to_lowercase().contains("synth-lobby"),
                "ルーム名: {log}"
            );
        }
    }

    #[test]
    #[ignore = "loopback の偽サーバーと本物の WinHTTP で実時間に回す（1 秒ほど）。全件の回（build.bat）で --ignored で走る"]
    fn a_joiner_goes_back_to_the_list_when_the_room_is_empty_or_taken() {
        let srv = FakeServer::start();
        let base = srv.base();
        // 作った人がもういない（誰もいない割り当てのルームにhostとして入る）。
        let mut b = lobby_side("bob", 41_143, 0x0F00, &base);
        let empty = LobbyRoom::parse("r.0000000000000000000000000000ff").unwrap();
        let t0 = Instant::now();
        order(&mut b, Cmd::LobbyJoin(typed("synth-gone"), empty));
        pump(&mut [&mut b], 8, |s| {
            s[0].link.note().unwrap().event == Event::LobbyGone
        });
        assert!(
            t0.elapsed() >= LOBBY_HOST_GRACE,
            "作った人を待たずに一覧へ戻った: {:?}",
            t0.elapsed()
        );
        assert_eq!(b.link.note().unwrap().state, CodeState::Idle);
        assert!(b.w.room.is_none(), "入室をやめていない");
        assert!(log_of(&b).contains("一覧へ戻します"), "{}", log_of(&b));
        // 先に別の人が入っていた（409 room_in_use）。
        let mut a = lobby_side("alice", 41_144, 0xF000, &base);
        let room = lobby_wait(&srv, &mut a, "synth-taken");
        order(&mut b, Cmd::LobbyJoin(typed("synth-taken"), room));
        pump(&mut [&mut a, &mut b], 5, |s| {
            s.iter().all(|x| x.slot.generation() > 0)
        });
        let mut c = lobby_side("carol", 41_145, 0x00F0, &base);
        order(&mut c, Cmd::LobbyJoin(typed("synth-taken"), room));
        pump(&mut [&mut c], 5, |s| {
            s[0].link.note().unwrap().event == Event::LobbyGone
        });
        assert!(c.w.room.is_none());
        assert_eq!(c.slot.generation(), 0);
    }

    #[test]
    #[ignore = "loopback の偽サーバーと本物の WinHTTP で実時間に回す（2 秒ほど）。全件の回（build.bat）で --ignored で走る"]
    fn a_creator_makes_a_new_room_when_the_room_or_the_list_entry_expires() {
        let srv = FakeServer::start();
        let base = srv.base();
        // ルームの期限切れ。
        srv.knobs
            .room_ttl_ms
            .store(400, std::sync::atomic::Ordering::Release);
        let mut a = lobby_side("alice", 41_146, 0xF000, &base);
        let first = lobby_wait(&srv, &mut a, "synth-exp");
        pump(&mut [&mut a], 5, |s| {
            let rooms = srv.lobby_wait_rooms(LOBBY_BUILD, "synth-exp");
            rooms.len() == 1
                && rooms[0] != first.name().as_str()
                && s[0].link.note().unwrap().state == CodeState::RoomWaiting
                && s[0].w.room.is_some()
        });
        assert_ne!(a.link.note().unwrap().event, Event::RoomExpired);
        assert!(log_of(&a).contains("作り直した"), "{}", log_of(&a));
        srv.knobs
            .room_ttl_ms
            .store(0, std::sync::atomic::Ordering::Release);
        // 一覧の待機中の1件の期限切れ（サーバーは生存確認が途絶えたら閉じる）。
        let mut d = lobby_side("dave", 41_147, 0x000F, &base);
        let first = lobby_wait(&srv, &mut d, "synth-exp2");
        srv.expire_lobby(LOBBY_BUILD, "synth-exp2", true);
        pump(&mut [&mut d], 5, |s| {
            let rooms = srv.lobby_wait_rooms(LOBBY_BUILD, "synth-exp2");
            rooms.len() == 1
                && rooms[0] != first.name().as_str()
                && s[0].w.room.is_some()
                && s[0].w.lobby.is_some()
        });
        assert_eq!(d.link.note().unwrap().state, CodeState::RoomWaiting);
    }

    #[test]
    #[ignore = "loopback の偽サーバーと本物の WinHTTP で実時間に回す（1 秒ほど）。全件の回（build.bat）で --ignored で走る"]
    fn a_full_list_ends_the_wait_with_its_own_line() {
        let srv = FakeServer::start();
        srv.knobs
            .lobby_full
            .store(true, std::sync::atomic::Ordering::Release);
        let mut a = lobby_side("alice", 41_148, 0xF000, &srv.base());
        order(&mut a, Cmd::LobbyCreate(typed("synth-full")));
        pump(&mut [&mut a], 5, |s| {
            s[0].link.note().unwrap().event == Event::LobbyFull
        });
        assert_eq!(a.link.note().unwrap().state, CodeState::Idle);
        assert!(a.w.lobby.is_none() && a.w.room.is_none());
    }

    #[test]
    fn the_lobby_post_needs_the_host_a_ticket_and_a_lobby_meeting() {
        use higanr_core::lockstep::Role;
        let room = LobbyRoom::parse("r.0000000000000000000000000000aa").unwrap();
        let meet = LobbyMeet {
            name: RoomName::parse("synth-post").unwrap(),
            room,
            created: true,
        };
        // 一覧の経路でない・ゲスト・チケットがない: 載せない（接続もしない）。
        let s = no_spectate_side();
        let mut s = s;
        mark_listing(&s, Some(Role::Host), true);
        s.w.met_ticket = Some(synth_ticket());
        s.w.start_lobby_post();
        assert!(s.w.poster.is_none(), "一覧の経路でないのに載せた");
        let mut s = no_spectate_side();
        mark_listing(&s, Some(Role::Guest), true);
        s.w.met_lobby = Some(meet);
        s.w.met_ticket = Some(synth_ticket());
        s.w.start_lobby_post();
        assert!(s.w.poster.is_none(), "ゲストが載せた");
        let mut s = no_spectate_side();
        mark_listing(&s, Some(Role::Host), false);
        s.w.met_lobby = Some(meet);
        s.w.start_lobby_post();
        assert!(s.w.poster.is_none(), "チケットが無いのに載せた");
        assert!(log_of(&s).contains("入室許可を未発行"), "{}", log_of(&s));
    }

    #[test]
    #[ignore = "loopback の偽サーバーと本物の WinHTTP で実時間に回す（1 秒ほど）。全件の回（build.bat）で --ignored で走る"]
    fn the_lobby_host_posts_the_match_with_or_without_watching() {
        use higanr_core::lockstep::Role;
        let srv = FakeServer::start();
        // （2人とも観戦を許可, 受付の材料がある, 観戦可で載る）。
        for (i, (may_list, kit, watch)) in [
            (false, false, false),
            (true, false, false),
            (true, true, true),
        ]
        .into_iter()
        .enumerate()
        {
            let room = LobbyRoom::parse(&format!("r.{:030x}", 0xa0 + i)).unwrap();
            let port = 41_150 + i as u16;
            let mut s = lobby_side("alice", port, 0xF000, &srv.base());
            if kit {
                let a = arm_with(
                    &s.w.s,
                    format!("127.0.0.1:{port}").parse().unwrap(),
                    None,
                    None,
                    None,
                    Some(room_opts(&srv.base())),
                    || Ok(0x5EED_0C02),
                    || Ok(Secret([0x32; 16])),
                )
                .unwrap();
                a.kit.shared().set_spectators(3);
                s.w.set_spectate(a.kit);
            }
            mark_listing(&s, Some(Role::Host), may_list);
            s.w.met_room = Some(room.name());
            s.w.met_lobby = Some(LobbyMeet {
                name: RoomName::parse("Synth-Post").unwrap(),
                room,
                created: false,
            });
            s.w.met_ticket = Some(srv.mint_ticket(&room.name().spectate_of()));
            if kit {
                // 観戦の受付のスレッドは作らず、載せる接続だけを見る（観戦者の数は受付の集計から送る）。
                s.w.start_lobby_post();
            } else {
                // 観戦の受付の材料がなくても一覧には載る。
                s.w.start_casting();
            }
            assert!(s.w.poster.is_some(), "{}", log_of(&s));
            let want = format!("play:alice:?:{watch}:{}", if watch { 3 } else { 0 });
            let t0 = Instant::now();
            while srv.lobby_rows(LOBBY_BUILD, "synth-post") != [want.clone()] {
                assert!(
                    t0.elapsed() < Duration::from_secs(5),
                    "{want} にならない: {:?}",
                    srv.lobby_rows(LOBBY_BUILD, "synth-post")
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            // 接続の後の定期処理を終えるまで持ち続け、終えたら外れる。
            s.slot.mark_done();
            s.w.serve_linked();
            assert!(s.w.poster.is_none());
            assert!(
                log_of(&s).contains("ルーム名ごとの一覧: 試合中として載った"),
                "{}",
                log_of(&s)
            );
            let t0 = Instant::now();
            while !srv.lobby_rows(LOBBY_BUILD, "synth-post").is_empty() {
                assert!(t0.elapsed() < Duration::from_secs(5), "外れない");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// 一覧に募集を載せただけで割り当てのルームにはまだ入っていない人を作る。戻り値は一覧の接続と割り当てのルーム名。
    fn created_only(srv: &FakeServer, name: &str) -> (LobbyConn, LobbyRoom) {
        let mut c = LobbyConn::start_lobby(
            &room_opts(&srv.base()),
            LOBBY_BUILD,
            &RoomName::parse(name).unwrap(),
        )
        .unwrap();
        let t0 = Instant::now();
        let mut sent = false;
        loop {
            for e in c.poll() {
                match e {
                    LobbyEvent::List { .. } if !sent => {
                        sent = c.create(&WatchName::parse("alice").unwrap());
                    }
                    LobbyEvent::Created { room } => return (c, room),
                    LobbyEvent::Failed(f) => panic!("作れない: {f:?}"),
                    _ => {}
                }
            }
            assert!(t0.elapsed() < Duration::from_secs(5), "載らない");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    #[ignore = "loopback の偽サーバーと本物の WinHTTP で実時間に回す（1 秒ほど）。全件の回（build.bat）で --ignored で走る"]
    fn a_joiner_who_enters_before_the_creator_waits_for_it_and_meets_it() {
        let srv = FakeServer::start();
        let base = srv.base();
        let (conn, room) = created_only(&srv, "synth-early");
        let mut b = lobby_side("bob", 41_160, 0x0F00, &base);
        order(&mut b, Cmd::LobbyJoin(typed("synth-early"), room));
        pump(&mut [&mut b], 5, |s| {
            s[0].w
                .room
                .as_ref()
                .is_some_and(|r| r.side == Some(CodeSide::Offer))
        });
        assert_ne!(b.link.note().unwrap().event, Event::LobbyGone);
        // 作った人が遅れて割り当てのルームへ入る（`lobby_create_start`の後に`created`を受けた形）。
        let name = RoomName::parse("synth-early").unwrap();
        let mut a = lobby_side("alice", 41_161, 0xF000, &base);
        a.w.lobby_gen = a.w.lobby_gen.wrapping_add(1);
        a.w.lobby = Some(LobbyRun {
            conn,
            name,
            sent: true,
        });
        a.w.begin_room_wait(&name);
        a.w.choose(Route::Room);
        a.w.lobby_created(room);
        pump(&mut [&mut a, &mut b], 5, |s| {
            s.iter().all(|x| x.slot.generation() > 0)
        });
        assert_eq!(
            (
                a.w.room.as_ref().and_then(|r| r.side),
                b.w.room.as_ref().and_then(|r| r.side)
            ),
            (Some(CodeSide::Answer), Some(CodeSide::Offer)),
            "先に入った側が始める側にならない"
        );
        for (s, created) in [(&a, true), (&b, false)] {
            assert_eq!(s.link.note().unwrap().event, Event::RoomPeer);
            assert!(
                s.w.met_lobby
                    .is_some_and(|m| m.created == created && m.room == room),
                "一覧の材料を覚えていない（作った側 {created}）"
            );
        }
    }

    #[test]
    #[ignore = "loopback の偽サーバーと本物の WinHTTP で実時間に回す（2 秒ほど）。全件の回（build.bat）で --ignored で走る"]
    fn a_creator_reenters_its_room_when_the_peer_leaves_before_its_code_is_read() {
        let srv = FakeServer::start();
        let base = srv.base();
        let mut a = lobby_side("alice", 41_162, 0xF000, &base);
        let room = lobby_wait(&srv, &mut a, "synth-left");
        // 相手が入り、作った人のコードを受けてから返さずに抜ける（作った人には4410が届く）。
        let mut peer = RoomConn::start(&room_opts(&base), &room.name()).unwrap();
        let t0 = Instant::now();
        while !peer
            .poll()
            .into_iter()
            .any(|e| matches!(e, room::Event::PeerCode(_)))
        {
            a.w.lobby_tick();
            a.w.room_tick();
            assert!(t0.elapsed() < Duration::from_secs(5), "コードが届かない");
            std::thread::sleep(Duration::from_millis(5));
        }
        peer.cancel();
        pump(&mut [&mut a], 5, |s| {
            log_of(s[0]).contains("同じ割り当てのルームへ入り直して")
                && s[0].w.room.as_ref().is_some_and(|r| {
                    r.name == room.name() && r.side == Some(CodeSide::Offer) && !r.peer_came
                })
        });
        let n = a.link.note().unwrap();
        assert_ne!(n.event, Event::RoomPeerLeft, "待ちを終えた");
        assert_eq!(n.state, CodeState::RoomWaiting);
        assert!(a.w.lobby.is_some(), "一覧の接続を閉じた");
        assert_eq!(srv.lobby_rows(LOBBY_BUILD, "synth-left"), ["wait:alice"]);
        assert_eq!(
            srv.lobby_wait_rooms(LOBBY_BUILD, "synth-left"),
            [room.name().as_str().to_string()],
            "待機中の行の割り当てのルームが変わった"
        );
        // 次の相手は同じ行から会える。
        let mut b = lobby_side("bob", 41_163, 0x0F00, &base);
        order(&mut b, Cmd::LobbyJoin(typed("synth-left"), room));
        pump(&mut [&mut a, &mut b], 5, |s| {
            s.iter().all(|x| x.slot.generation() > 0)
        });
        assert!(!log_of(&a).contains(room.name().as_str()), "{}", log_of(&a));
    }

    #[test]
    #[ignore = "loopback の偽サーバーと本物の WinHTTP で実時間に回す（1 秒ほど）。全件の回（build.bat）で --ignored で走る"]
    fn a_joiner_goes_back_to_the_list_when_the_creator_leaves_before_its_code_is_read() {
        let srv = FakeServer::start();
        let base = srv.base();
        // 作った人の代わりにhostとして入り、コードを渡さずに抜ける（入った側には4410が届く）。
        let (_list, room) = created_only(&srv, "synth-quit");
        let mut host = RoomConn::start(&room_opts(&base), &room.name()).unwrap();
        let t0 = Instant::now();
        while !host
            .poll()
            .into_iter()
            .any(|e| matches!(e, room::Event::Joined { .. }))
        {
            assert!(t0.elapsed() < Duration::from_secs(5), "入れない");
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut b = lobby_side("bob", 41_164, 0x0F00, &base);
        order(&mut b, Cmd::LobbyJoin(typed("synth-quit"), room));
        pump(&mut [&mut b], 5, |s| {
            s[0].w
                .room
                .as_ref()
                .is_some_and(|r| r.side == Some(CodeSide::Answer))
        });
        host.cancel();
        pump(&mut [&mut b], 5, |s| {
            s[0].link.note().unwrap().event == Event::LobbyGone
        });
        assert_eq!(b.link.note().unwrap().state, CodeState::Idle);
        assert!(b.w.room.is_none(), "入室をやめていない");
        assert!(log_of(&b).contains("待機をやめていた"), "{}", log_of(&b));
    }

    #[test]
    fn going_back_to_the_list_drops_the_rest_of_the_polls_room_events() {
        let mut s = no_spectate_side();
        let room = LobbyRoom::parse("r.0000000000000000000000000000ab").unwrap();
        s.w.room = Some(RoomRun {
            conn: RoomConn::start(&room_opts("ws://127.0.0.1:9"), &room.name()).unwrap(),
            name: room.name(),
            side: Some(CodeSide::Answer),
            peer_came: false,
            sw: None,
            placed: false,
            lobby: Some(LobbyMeet {
                name: RoomName::parse("synth-g").unwrap(),
                room,
                created: false,
            }),
            lobby_wait_until: None,
        });
        s.w.on_room_events(vec![
            room::Event::Failed(Failure::PeerLeft),
            room::Event::Failed(Failure::Unresponsive(room::Why::Lost)),
        ]);
        assert_eq!(s.link.note().unwrap().event, Event::LobbyGone);
        assert!(s.w.room.is_none());
    }

    fn lobby_room_run(room: LobbyRoom, created: bool) -> RoomRun {
        RoomRun {
            conn: RoomConn::start(&room_opts("ws://127.0.0.1:9"), &room.name()).unwrap(),
            name: room.name(),
            side: None,
            peer_came: false,
            sw: None,
            placed: false,
            lobby: Some(LobbyMeet {
                name: RoomName::parse("synth-own").unwrap(),
                room,
                created,
            }),
            lobby_wait_until: None,
        }
    }

    #[test]
    fn only_a_timed_out_room_counts_toward_the_rejoin_interval() {
        let mut s = no_spectate_side();
        let room = LobbyRoom::parse("r.0000000000000000000000000000ef").unwrap();
        s.w.room = Some(lobby_room_run(room, true));
        s.w.room_failed(Failure::PeerLeft);
        assert!(s.w.room.is_some() && s.w.last_rejoin.is_none());
        s.w.room = Some(RoomRun {
            side: Some(CodeSide::Offer),
            lobby: None,
            ..lobby_room_run(room, true)
        });
        s.w.room_failed(Failure::Expired);
        assert!(s.w.room.is_some() && s.w.last_rejoin.is_some());
        let log = log_of(&s);
        assert_eq!(log.matches("相手が抜けたので").count(), 1, "{log}");
        assert_eq!(log.matches("同じルーム名で入り直した").count(), 1, "{log}");
    }

    #[test]
    fn the_menu_is_told_the_room_i_wait_in_until_the_wait_ends() {
        let mut s = no_spectate_side();
        let room = LobbyRoom::parse("r.0000000000000000000000000000cd").unwrap();
        assert_eq!(s.link.own_lobby(), None);
        // 一覧の待機中の行から入った側は自分の行ではないので渡さない。
        s.w.room = Some(lobby_room_run(room, false));
        s.w.sync_own_lobby();
        assert_eq!(s.link.own_lobby(), None, "入った側が自分の行にした");
        // 作って待つ間は渡す。
        s.w.room = Some(lobby_room_run(room, true));
        s.w.sync_own_lobby();
        assert_eq!(s.link.own_lobby(), Some(room), "待つ間に渡していない");
        // 相手のコードを読んだ後（placed）は載っていない。
        s.w.room.as_mut().unwrap().placed = true;
        s.w.sync_own_lobby();
        assert_eq!(s.link.own_lobby(), None, "成立した後も残った");
        // 取りやめ・失敗・監視の処理の終わりでも消える。
        for end in 0..3 {
            s.w.room = Some(lobby_room_run(room, true));
            s.w.sync_own_lobby();
            assert_eq!(s.link.own_lobby(), Some(room));
            match end {
                0 => s.w.leave_room(),
                1 => s.w.room_end(Event::Internal),
                _ => s.w.clear_own_lobby(),
            }
            assert_eq!(s.link.own_lobby(), None, "終わり方 {end} で残った");
        }
        // 募集を載せ直したら新しいルームになる。
        let next = LobbyRoom::parse("r.0000000000000000000000000000ce").unwrap();
        s.w.room = Some(lobby_room_run(room, true));
        s.w.sync_own_lobby();
        s.w.room = Some(lobby_room_run(next, true));
        s.w.sync_own_lobby();
        assert_eq!(s.link.own_lobby(), Some(next));
    }

    /// 一覧に載った直後・1周ごと・監視の処理の終わりに呼んでいるかどうかをソースの文字で見る。
    #[test]
    fn the_watch_loop_and_the_thread_end_keep_the_own_lobby_in_sync() {
        let src = include_str!("net_code_game.rs");
        let body = src.split("\n#[cfg(test)]\nmod tests").next().unwrap();
        assert!(
            body.contains("self.room_tick();\n            self.sync_own_lobby();"),
            "見張りの周期で自分の待ちを合わせていない"
        );
        assert!(
            body.contains("w.clear_own_lobby();"),
            "見張りが終わったときに消していない"
        );
        let created = body
            .split("fn lobby_created(")
            .nth(1)
            .and_then(|t| t.split("\n    fn ").next())
            .unwrap();
        assert!(
            created.contains("self.sync_own_lobby();"),
            "一覧に載った直後に渡していない"
        );
    }

    /// 本ログに出しているかどうかをソースの文字で見る。
    #[test]
    fn room_and_code_failures_are_pushed_to_the_main_log() {
        let src = include_str!("net_code_game.rs");
        let body = src.split("\n#[cfg(test)]\nmod tests").next().unwrap();
        assert!(
            body.contains("if matches!(s.kind, Kind::Refused(_)) {\n            crate::main_log::push(line.clone());"),
            "断った・受けないの文を本ログへ流していない"
        );
        assert!(
            body.contains("fn log_problem(&self")
                && body.contains(
                    "crate::main_log::push(line.clone());\n        self.shared.note(line);"
                ),
            "log_problem が本ログへ流していない"
        );
        // ルームサーバーへの接続・コードの送受信・観戦の受付・クリップボード・内部の誤りのどれでも呼んでいるはず。
        assert!(body.matches("self.log_problem(").count() >= 14);
    }

    /// 対戦のホストの決め方。実測に任せると処理の重さで上りの値に差が出てホストが入れ替わることがある。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum HostBy {
        /// 両者の上りを同じ値に見せる。nonceの大きいAがホスト。
        NonceA,
        /// Bの上りを速く見せる。nonceの小さいBがホスト。
        UplinkB,
        /// 上りを実測する。どちらがホストになるかは決まらない。
        Measured,
    }

    /// AとBそれぞれの`netplay::Config::host_pick`。`fake_up`は相手の上りの見積もりなのでBを速く見せる値はAに渡す。
    fn uplinks(by: HostBy) -> [Option<higanr_core::host_pick::Setup>; 2] {
        let see = |up| {
            Some(higanr_core::host_pick::Setup {
                nat: higanr_core::nat::NatMark::UNKNOWN,
                fake_up: Some(up),
            })
        };
        match by {
            HostBy::NonceA => [see(1_000_000), see(1_000_000)],
            HostBy::UplinkB => [see(2_000_000), see(1_000_000)],
            HostBy::Measured => [None, None],
        }
    }

    /// 両者の上りを同じ値に見せるホストの決め方。ホストはnonceの大きい側に決まる。
    fn even_uplinks() -> Option<higanr_core::host_pick::Setup> {
        uplinks(HostBy::NonceA)[0]
    }

    /// `play_two_games`の結果: 両者の本ログ・AとBが名乗ったサイドの希望・進行中のランダムマッチの一覧に載った件。
    type TwoGames = (
        String,
        Option<Option<SeatAsk>>,
        Option<Option<SeatAsk>>,
        Vec<crate::net_room::fake::ListedItem>,
    );

    /// 2台の監視の処理が`cmd_a`・`cmd_b`で偽サーバーを通して会い、接続して偽のゲームのマッチを60フレーム進める。Aが先に待つ。
    /// 両者の入力の列が同じかどうかはここで見る。戻り値の本ログにルーム名が出ていないかどうかは呼び手が見る。
    fn play_two_games(srv: &FakeServer, extra: &str, cmd_a: Cmd, cmd_b: Cmd) -> TwoGames {
        play_two_games_with(srv, HostBy::NonceA, extra, extra, cmd_a, cmd_b)
    }

    /// `play_two_games`と同じ。ホストの決め方と、AとBのiniに足す行を別々に渡せる。
    fn play_two_games_with(
        srv: &FakeServer,
        by: HostBy,
        extra_a: &str,
        extra_b: &str,
        cmd_a: Cmd,
        cmd_b: Cmd,
    ) -> TwoGames {
        use crate::netplay::fake::{FRAME_US, FakeGame};
        use crate::netplay::{self, CheckSource, NetPlay, Phase, WAIT_BUDGET_US};
        use higanr_core::wire::ByeReason;

        let base = srv.base();
        let mk = |name: &str, extra: &str| {
            crate::net_config::from_text(&format!(
                "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = game\nclipboard = file\nname = {name}\ndelay = 3\nroom_server = {base}\n{extra}"
            ))
            .unwrap()
            .unwrap()
        };
        let (sa, sb) = (mk("alice", extra_a), mk("bob", extra_b));
        let (mut na, _ra) = net_udp::open_for_code(sa.bind.fixed().unwrap()).unwrap();
        let (mut nb, _rb) = net_udp::open_for_code(sb.bind.fixed().unwrap()).unwrap();
        let (slot_a, slot_b) = (Arc::new(LinkSlot::new()), Arc::new(LinkSlot::new()));
        let (link_a, link_b) = (Arc::new(UiLink::new()), Arc::new(UiLink::new()));
        let (clip_a, clip_b) = (FakeClipboard::default(), FakeClipboard::default());
        let start = |s: &NetSettings,
                     net: &mut GameNet,
                     nonce,
                     slot: &Arc<LinkSlot>,
                     link: &Arc<UiLink>,
                     clip: &FakeClipboard| {
            start_game(
                s,
                net,
                nonce,
                Arc::clone(slot),
                T,
                quiet_notify,
                ModeCtx::none(),
                GameUi {
                    link: Arc::clone(link),
                    clip: Box::new(clip.clone()),
                    room: Some(room_opts(&base)),
                    ini_path: None,
                    spent: Vec::new(),
                    lan: None,
                    spectate_clip: None,
                },
            )
            .map(|(w, _, parts)| (w, parts))
            .unwrap()
        };
        let (wa, parts_a) = start(&sa, &mut na, 0xF000, &slot_a, &link_a, &clip_a);
        let (wb, parts_b) = start(&sb, &mut nb, 0x0F00, &slot_b, &link_b, &clip_b);
        let expect_listing = extra_a.contains("enable = 1")
            && extra_b.contains("enable = 1")
            && matches!(cmd_a, Cmd::Random);
        let mut listed = Vec::new();
        link_a.send(cmd_a);
        let t0 = Instant::now();
        while link_a.note().map(|n| n.state) != Some(CodeState::RoomWaiting) {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "{:?}\n{:?}",
                link_a.note(),
                wa.notes()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        link_b.send(cmd_b);
        let [cfg_a, cfg_b] = uplinks(by).map(|host_pick| netplay::Config {
            check: CheckSource::InputDigest,
            wait_budget_us: WAIT_BUDGET_US,
            host_pick,
            ..netplay::Config::default()
        });
        let mut npa = NetPlay::with_code_slot(Arc::clone(&slot_a), cfg_a, &mut na);
        let mut npb = NetPlay::with_code_slot(Arc::clone(&slot_b), cfg_b, &mut nb);
        const FRAMES: u32 = 60;
        let mut ga = FakeGame::new(0xA, FRAMES, 1, 1);
        let mut gb = FakeGame::new(0xB, FRAMES, 1, 1);
        ga.menu_before_decide = 20;
        gb.menu_before_decide = 20;
        let (mut closed_a, mut closed_b) = (false, false);
        let mut connected = false;
        let mut after_end = 0;
        let t0 = Instant::now();
        let mut next = t0;
        loop {
            ga.do_frame(&mut npa, &mut na);
            if ga.done && !closed_a {
                npa.close(ByeReason::Finished);
                closed_a = true;
            }
            gb.do_frame(&mut npb, &mut nb);
            if gb.done && !closed_b {
                npb.close(ByeReason::Finished);
                closed_b = true;
            }
            connected |= npa.connected().is_some() && npb.connected().is_some();
            if listed.is_empty() {
                listed = srv.watch_items(wire_build());
            }
            if npa.phase() == Phase::Ended && npb.phase() == Phase::Ended {
                after_end += 1;
                if after_end > 30 {
                    break;
                }
            }
            assert!(
                t0.elapsed() < Duration::from_secs(30),
                "終わらない: A {:?} {:?} / B {:?} {:?}\nA: {:?}\nB: {:?}",
                npa.phase(),
                npa.end(),
                npb.phase(),
                npb.end(),
                wa.notes(),
                wb.notes()
            );
            next += Duration::from_micros(FRAME_US);
            if let Some(d) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
        }
        // 一覧に載るのは接続した後の監視の処理のポーリング1回ぶん遅れる。載るはずの実行は少し待つ。
        let t_list = Instant::now();
        while expect_listing && listed.is_empty() && t_list.elapsed() < Duration::from_secs(3) {
            listed = srv.watch_items(wire_build());
            std::thread::sleep(Duration::from_millis(20));
        }
        // 配信側のスレッドを止める（止めないとテストの後も一覧と観戦用のルームへ入り直し続ける）。
        for p in [&parts_a, &parts_b].into_iter().flatten() {
            p.sender.shared().stop_offer();
        }
        assert!(
            connected,
            "ルームで受けたコードのセッションで繋がらなかった"
        );
        assert_host(by, &slot_a, &slot_b);
        assert_eq!(ga.recs.len(), FRAMES as usize);
        assert_eq!(ga.recs, gb.recs, "両者の試合の列が違う");
        assert_eq!(
            (npa.code_state().links, npb.code_state().links),
            (1, 1),
            "コードから作ったセッションの数"
        );
        assert!(clip_a.writes().is_empty() && clip_b.writes().is_empty());
        let logs = format!("{}\n{}", wa.notes().join("\n"), wb.notes().join("\n"));
        assert!(logs.contains("ルームで相手のコード"), "{logs}");
        assert!(logs.contains("接続しました"), "{logs}");
        // 相手の名前は本ログ向けの文に書かない。
        let lower = logs.to_lowercase();
        assert!(!lower.contains("alice") && !lower.contains("bob"), "{logs}");
        (logs, slot_a.offered_seat(), slot_b.offered_seat(), listed)
    }

    /// ホストが`by`のとおりに1人に決まり、両者が同じ材料を持っているかどうかを見る。
    fn assert_host(by: HostBy, slot_a: &LinkSlot, slot_b: &LinkSlot) {
        use higanr_core::host_pick::Basis;
        let hosts = (slot_a.is_host(), slot_b.is_host());
        let (a, b) = (
            slot_a.pick_note().expect("Aのホストの材料"),
            slot_b.pick_note().expect("Bのホストの材料"),
        );
        let (a_host, b_host) = (Some(true), Some(false));
        match by {
            HostBy::NonceA => assert_eq!(
                (hosts, a.basis),
                ((a_host, b_host), Basis::Nonce),
                "{a:?} / {b:?}"
            ),
            HostBy::UplinkB => assert_eq!(
                (hosts, a.basis),
                ((b_host, a_host), Basis::Uplink),
                "{a:?} / {b:?}"
            ),
            HostBy::Measured => {
                assert!(
                    hosts == (a_host, b_host) || hosts == (b_host, a_host),
                    "ホストが1人でない: {hosts:?}"
                );
                assert!(a.active && a.own_up > 0 && a.peer_up > 0, "{a:?}");
            }
        }
        assert_eq!(
            (a.own_up, a.peer_up, a.basis),
            (b.peer_up, b.own_up, b.basis),
            "両者の材料が違う"
        );
    }

    /// 値を見せずに本物のUDPで測った上りからホストが決まる。
    #[test]
    #[ignore = "見張りのスレッド・偽サーバー・本物の UDP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn a_random_match_picks_one_host_from_the_measured_uplinks() {
        let srv = FakeServer::start();
        play_two_games_with(&srv, HostBy::Measured, "", "", Cmd::Random, Cmd::Random);
    }

    #[test]
    #[ignore = "見張りのスレッド・偽サーバー・本物の UDP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn two_games_meet_in_a_room_and_play_over_loopback() {
        let srv = FakeServer::start();
        let (logs, _, _, listed) = play_two_games(
            &srv,
            "",
            Cmd::Room(RoomBuf::from_name("synth-p2p").unwrap()),
            Cmd::Room(RoomBuf::from_name("SYNTH-P2P").unwrap()),
        );
        assert!(!logs.to_lowercase().contains("synth-p2p"), "{logs}");
        // 接続ごとの1行: 選んだ項目・ルームに入った順・対戦のホスト / ゲスト。
        assert_eq!(
            logs.matches("接続: ルームマッチ（ルームに").count(),
            2,
            "{logs}"
        );
        assert_eq!(
            logs.matches("ルームに先に入った側・対戦の").count(),
            1,
            "{logs}"
        );
        assert_eq!(
            logs.matches("ルームに後から入った側・対戦の").count(),
            1,
            "{logs}"
        );
        assert!(
            logs.contains("ルームで相手のコードを受け取るまで "),
            "待った秒数: {logs}"
        );
        assert!(!logs.contains("待ち列で組になるまで"), "{logs}");
        assert!(listed.is_empty(), "ルームマッチが一覧に載った: {listed:?}");
        assert!(
            srv.seen
                .paths
                .lock()
                .unwrap()
                .iter()
                .all(|p| !p.starts_with("/v0/watch/")),
            "ルームマッチが一覧のエンドポイントへ触った"
        );
        // 2人とも観戦を許可していないのでホストは観戦者に断りを返す。
        assert!(logs.contains("観戦者には観戦拒否を返します"), "{logs}");
        assert!(
            srv.texts_matching(|t| t == higanr_core::room::REFUSE_TEXT) >= 1,
            "断りが届いていない"
        );
    }

    #[test]
    #[ignore = "見張りのスレッド・偽サーバー・本物の UDP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn two_games_meet_by_random_match_and_play_over_loopback() {
        random_match(HostBy::NonceA);
    }

    /// 待ち列に後から入ったnonceの小さい側がホストになる。
    #[test]
    #[ignore = "見張りのスレッド・偽サーバー・本物の UDP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn two_games_meet_by_random_match_with_the_later_one_as_the_host() {
        random_match(HostBy::UplinkB);
    }

    fn random_match(by: HostBy) {
        use higanr_core::seat_pick::SeatAsk;
        use higanr_core::wire::SeatWish;
        let srv = FakeServer::start();
        // 観戦を有効にするとランダムマッチのホストだけが観戦用のルームへ入り、進行中のランダムマッチの一覧に載る。
        const ON: &str = "[spectate]\nenable = 1\n";
        let (logs, seat_a, seat_b, listed) =
            play_two_games_with(&srv, by, ON, ON, Cmd::Random, Cmd::Random);
        let assigned = lock_assigned(&srv);
        assert_eq!(assigned.len(), 1, "組は 1 つ: {assigned:?}");
        assert!(
            !logs.to_lowercase().contains(&assigned[0]),
            "割り当てたルーム名が本ログにある: {logs}"
        );
        assert!(
            !logs.to_lowercase().contains(&assigned[0][2..]),
            "割り当てたルーム名の乱数部分が本ログにある: {logs}"
        );
        assert!(logs.contains("相手が決まりました（待ち列に"), "{logs}");
        // 接続ごとの1行: 選んだ項目・待ち列の順・対戦のホスト / ゲスト・待ち列で待った秒数。
        assert_eq!(
            logs.matches("接続: ランダムマッチ（待ち列に").count(),
            2,
            "{logs}"
        );
        assert_eq!(
            logs.matches("待ち列に先に入った側・対戦の").count(),
            1,
            "{logs}"
        );
        assert_eq!(
            logs.matches("待ち列に後から入った側・対戦の").count(),
            1,
            "{logs}"
        );
        assert_eq!(logs.matches("・対戦のホスト）").count(), 1, "{logs}");
        assert_eq!(logs.matches("・対戦のゲスト）").count(), 1, "{logs}");
        assert_eq!(logs.matches("待ち列で組になるまで ").count(), 2, "{logs}");
        assert!(
            logs.contains("待ち列に入りました（待ち列の期限まで"),
            "{logs}"
        );
        assert_eq!(
            logs.matches("進行中のランダムマッチの一覧に載せます")
                .count(),
            1,
            "ホストだけが一覧に載せる: {logs}"
        );
        assert!(
            !logs.contains("観戦の受付: 未作成（ランダムマッチの相手"),
            "古い断りの文が残っている: {logs}"
        );
        assert!(
            !logs.contains("このマッチは観戦を受け付けていません"),
            "2 人とも許可しているのに断った: {logs}"
        );
        let w = RoomName::parse_server_rules(&assigned[0])
            .unwrap()
            .spectate_of();
        assert_eq!(listed.len(), 1, "一覧に載った件: {listed:?}");
        let item = &listed[0];
        assert_eq!(
            item.room,
            w.as_str(),
            "一覧の観戦用のルーム名は割り当ての名から導いたもの"
        );
        let mut names = [item.p1.as_str(), item.p2.as_str()];
        names.sort_unstable();
        assert_eq!(names, ["alice", "bob"], "{item:?}");
        assert_eq!(item.cap, 10);
        assert!(
            ["rollback", "delay"].contains(&item.mode.as_str()),
            "{item:?}"
        );
        assert!(
            logs.contains(&if item.mode == "rollback" {
                format!("対戦の形が決まった: rollback（D {}）", item.delay)
            } else {
                format!(
                    "対戦の形が決まった: delay 方式（遅れ {} フレーム）",
                    item.delay
                )
            }),
            "一覧の同期方式がつながったときに決まった形と違う: {item:?}\n{logs}"
        );
        let paths = srv.seen.paths.lock().unwrap().clone();
        assert!(
            paths
                .iter()
                .any(|p| *p == format!("/v0/rooms/{}", w.as_str())),
            "ホストが観戦用のルームへ入っていない: {paths:?}"
        );
        assert!(
            paths.contains(&format!("/v0/watch/{}/post", wire_build())),
            "載せるエンドポイントのパス: {paths:?}"
        );
        assert!(
            paths
                .iter()
                .any(|p| *p == format!("/v0/rooms/{}", assigned[0])),
            "割り当てのルームへ入っていない: {paths:?}"
        );
        // サイドの希望は同じ（おまかせ）でも先に待ち列に入ったAが先の側として名乗る。
        let ask = |a: Option<Option<SeatAsk>>| a.flatten().map(|s| (s.wish, s.arrival));
        assert_eq!(
            (ask(seat_a), ask(seat_b)),
            (
                Some((SeatWish::Any, higanr_core::wire::Arrival::First)),
                Some((SeatWish::Any, higanr_core::wire::Arrival::Second))
            )
        );
    }

    fn lock_assigned(srv: &FakeServer) -> Vec<String> {
        srv.seen.assigned.lock().unwrap().clone()
    }

    // ---- ランダムマッチの手順 ----

    fn pick_random(s: &mut Side) {
        s.link.send(Cmd::Random);
        while let Some(o) = s.link.take_order() {
            s.w.handle(o);
        }
    }

    fn random_side(name: &str, port: u16, nonce: u64, base: &str, build: u32) -> Side {
        let mut s = side_with(
            name,
            port,
            nonce,
            T,
            &format!("room_server = {base}\n"),
            Some(room_opts(base)),
        );
        s.w.build = build;
        s
    }

    fn state_of(s: &Side) -> CodeState {
        s.link.note().map_or(CodeState::Idle, |n| n.state)
    }

    const INI_TEXT: &str = "[netplay]\nenable = 1\n";

    /// `dir`を作り直し、中にiniを作る（ルーム名を書き戻す先）。
    fn ini_in(dir: &std::path::Path) -> PathBuf {
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join("HiganRTool.ini");
        std::fs::write(&p, INI_TEXT).unwrap();
        p
    }

    /// `ini_in`で作ったiniの`room`。
    fn room_of(dir: &std::path::Path) -> Option<RoomBuf> {
        higanr_core::ini_store::get(&dir.join("HiganRTool.ini"), "netplay", "room")
            .and_then(|v| RoomBuf::from_name(&v))
    }

    fn shown_room(n: &Note) -> String {
        n.room
            .iter()
            .take_while(|&&u| u != 0)
            .map(|&u| char::from_u32(u32::from(u)).unwrap_or('?'))
            .collect()
    }

    /// 待ち列に入って「待機中」になるまで回す（偽サーバーが待ち列の人として数えた後）。
    fn queued(srv: &FakeServer, s: &mut Side, upgrades: usize) {
        pump(&mut [s], 5, |x| {
            state_of(x[0]) == CodeState::RoomWaiting
                && srv
                    .seen
                    .queue_upgrades
                    .load(std::sync::atomic::Ordering::Acquire)
                    >= upgrades
        });
    }

    #[test]
    fn a_random_pick_without_a_room_server_is_internal_and_starts_nothing() {
        let mut a = side("alice", 41_141, 0xF000, T);
        pick_random(&mut a);
        let n = a.link.note().unwrap();
        assert_eq!((n.event, n.state), (Event::Internal, CodeState::Idle));
        assert!(a.w.queue.is_none() && a.w.random_order.is_none() && !n.random);
    }

    #[test]
    fn picking_random_names_no_room_and_leaving_it_for_a_named_room_or_cancel_forgets_it() {
        // 接続する先は閉じたloopbackの番号（接続し始めの状態だけ見る）。
        let base = "ws://127.0.0.1:9";
        let mut a = random_side("alice", 41_142, 0xF000, base, 7);
        let dir = crate::test_dir::temp_dir("random_last");
        a.w.ui.ini_path = Some(ini_in(&dir));
        pick_random(&mut a);
        let n = a.link.note().unwrap();
        assert_eq!(
            (n.event, n.state),
            (Event::RoomJoining, CodeState::RoomJoining)
        );
        assert!(n.random, "ランダムマッチの印");
        assert_eq!(shown_room(&n), "", "ルーム名の欄は空");
        assert!(a.w.queue.is_some() && a.w.room.is_none());
        assert_eq!(a.w.random_order, Some(Arrival::Unknown));
        assert_eq!(
            room_of(&dir),
            None,
            "ランダムマッチはルーム名を ini に書かない"
        );
        // 待っている間にもう一度選んだときは読み捨てる（待ち列の順を手放さない）。
        let gen_before = a.w.room_gen;
        pick_random(&mut a);
        assert_eq!(a.w.room_gen, gen_before);
        assert!(log_of(&a).contains("読み捨てた"), "{}", log_of(&a));
        // 名前つきのルームへ移る: 待ち列をやめ、ランダムマッチの印と順を忘れ、名前つきのルーム名を画面に出す。
        choose(&mut a, "named-room");
        let n = a.link.note().unwrap();
        assert!(a.w.queue.is_none() && a.w.room.is_some());
        assert!(!n.random && a.w.random_order.is_none());
        assert_eq!(shown_room(&n), "named-room");
        assert_eq!(room_of(&dir), RoomBuf::from_name("named-room"));
        // ランダムマッチへ戻る: 名前つきのルームをやめ、ルーム名の欄を空にする。
        pick_random(&mut a);
        let n = a.link.note().unwrap();
        assert!(a.w.queue.is_some() && a.w.room.is_none());
        assert!(n.random);
        assert_eq!(shown_room(&n), "");
        // 取りやめる。
        a.w.handle(Order::Cancel);
        let n = a.link.note().unwrap();
        assert_eq!(
            (n.event, n.state),
            (Event::RandomCancelled, CodeState::Idle)
        );
        assert!(!n.random && a.w.queue.is_none() && a.w.random_order.is_none());
        // 作成・入力でも経路を忘れる。
        for o in [Order::Create, Order::Paste] {
            pick_random(&mut a);
            a.w.random_met = true;
            a.w.handle(o);
            assert!(a.w.queue.is_none() && a.w.random_order.is_none(), "{o:?}");
            assert!(!a.w.random_met && !a.link.note().unwrap().random, "{o:?}");
        }
        let log = log_of(&a);
        assert!(!log.contains("named-room"), "{log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const ASSIGNED_Q: &str = "q.0123456789abcdef0123456789abcd";
    /// 合成の入室許可のチケット（形だけがサーバーと同じ）。
    const SYNTH_TICKET: &str = "1790000000.1790086400.Tk7_-aTk7_-aTk7_-aTk7_-aTk7_-aTk7_-aTk7_-aQ";

    fn synth_ticket() -> SeatTicket {
        SeatTicket::parse(SYNTH_TICKET).unwrap()
    }

    #[test]
    fn a_random_match_host_starts_the_offer_thread_only_for_an_assigned_room_and_never_as_a_guest()
    {
        use higanr_core::lockstep::Role;
        // 割り当ての形でないルーム名ではランダムマッチで会ったことになっていても観戦の受付を始めない。
        let typed = RoomName::parse("synth-meet-room").unwrap();
        let (mut s, a) = spectate_side(0xF000);
        let shared = Arc::clone(a.kit.shared());
        s.w.set_spectate(a.kit);
        s.w.met_room = Some(typed);
        s.w.met_ticket = Some(synth_ticket());
        s.w.random_met = true;
        mark(&s, Some(Role::Host));
        s.w.start_casting();
        assert!(
            !shared.get().offer.running,
            "割り当ての形でない名で配る側が起きた"
        );
        let log = log_of(&s);
        assert!(log.contains("割り当てのルーム名を読めない"), "{log}");
        assert!(!log.to_lowercase().contains("synth-meet-room"), "{log}");
        // 割り当てのルーム名なら始める。ログに名前は出ない。
        let q = RoomName::parse_server_rules(ASSIGNED_Q).unwrap();
        let (mut s, a) = spectate_side(0xF000);
        let shared = Arc::clone(a.kit.shared());
        s.w.set_spectate(a.kit);
        s.w.met_room = Some(q);
        s.w.met_ticket = Some(synth_ticket());
        s.w.random_met = true;
        mark(&s, Some(Role::Host));
        s.w.start_casting();
        assert!(shared.get().offer.running, "{}", log_of(&s));
        let log = log_of(&s);
        assert!(log.contains("一覧に載せます"), "{log}");
        assert!(!log.contains(&ASSIGNED_Q[2..]), "{log}");
        assert!(!log.contains(q.spectate_of().as_str()), "{log}");
        shared.stop_offer();
        // ゲストは開始しない（ホストだけが配信する・載せる）。
        let (mut s, a) = spectate_side(0x0F00);
        let shared = Arc::clone(a.kit.shared());
        s.w.set_spectate(a.kit);
        s.w.met_room = Some(q);
        s.w.met_ticket = Some(synth_ticket());
        s.w.random_met = true;
        mark(&s, Some(Role::Guest));
        s.w.start_casting();
        assert!(!shared.get().offer.running, "ゲストが配る側を起こした");
        assert!(log_of(&s).contains("ゲストなので"), "{}", log_of(&s));
        // 観戦を使わない設定（`[spectate]`なし）のホストは開始せず、載せない。
        let mut s = side_with(
            "alice",
            41_132,
            0xF000,
            T,
            "room_server = ws://127.0.0.1:9\n",
            Some(room_opts("ws://127.0.0.1:9")),
        );
        s.w.met_room = Some(q);
        s.w.random_met = true;
        mark(&s, Some(Role::Host));
        s.w.start_casting();
        assert!(
            !log_of(&s).contains("観戦の受付を作りました"),
            "{}",
            log_of(&s)
        );
    }

    #[test]
    fn a_random_match_host_neither_lists_nor_casts_when_the_peer_refuses_listing() {
        use higanr_core::lockstep::Role;
        let q = RoomName::parse_server_rules(ASSIGNED_Q).unwrap();
        // ランダムマッチ: 相手が断った（`may_list`が偽）・まだ分からない（印なし）のどちらも開始しない。
        for refused in [true, false] {
            let (mut s, a) = spectate_side(0xF000);
            let shared = Arc::clone(a.kit.shared());
            s.w.set_spectate(a.kit);
            s.w.met_room = Some(q);
            s.w.met_ticket = Some(synth_ticket());
            s.w.random_met = true;
            if refused {
                mark_listing(&s, Some(Role::Host), false);
            } else {
                s.slot.mark_role(Role::Host);
                s.slot
                    .mark_connected(higanr_core::wire::Seat::P1, Mode::Delay, 2);
            }
            s.w.start_casting();
            assert!(!shared.get().offer.running, "{}", log_of(&s));
            let log = log_of(&s);
            assert!(
                log.contains("このマッチは観戦を受け付けていません"),
                "{log}"
            );
            assert!(!log.contains("観戦の受付を作りました"), "{log}");
            assert!(s.w.spectate.is_none(), "材料を使い切っていない");
            assert!(s.w.refuser.is_none(), "ランダムマッチで断りを返し始めた");
        }
    }

    fn no_spectate_side() -> Side {
        side_with(
            "alice",
            41_132,
            0xF000,
            T,
            "room_server = ws://127.0.0.1:9\n",
            Some(room_opts("ws://127.0.0.1:9")),
        )
    }

    /// どの経路でも観戦を受け付けるのは2人とも許可しているときだけ。`may_list`は接続の手順で`自分 && 相手`に決まる。
    /// 許可がそろわないルームマッチではホストが観戦者に断りを返す。
    #[test]
    fn every_route_opens_watching_only_when_both_players_allow_it() {
        use higanr_core::lockstep::Role;
        let q = RoomName::parse_server_rules(ASSIGNED_Q).unwrap();
        let named = RoomName::parse("synth-meet-room").unwrap();
        for (own, peer) in [(true, true), (true, false), (false, true), (false, false)] {
            let both = own && peer;
            let tag = format!("自分 {own}・相手 {peer}");
            // ランダムマッチ・ルームマッチ（ホスト）。
            for random in [true, false] {
                let (mut s, shared) = if own {
                    let (mut s, a) = spectate_side(0xF000);
                    let sh = Arc::clone(a.kit.shared());
                    s.w.set_spectate(a.kit);
                    (s, Some(sh))
                } else {
                    (no_spectate_side(), None)
                };
                s.w.met_room = Some(if random { q } else { named });
                s.w.met_ticket = Some(synth_ticket());
                s.w.random_met = random;
                mark_listing(&s, Some(Role::Host), both);
                s.w.start_casting();
                let running = shared.as_ref().is_some_and(|sh| sh.get().offer.running);
                assert_eq!(running, both, "{tag} ランダム {random}: {}", log_of(&s));
                assert_eq!(
                    s.w.refuser.is_some(),
                    !random && !both,
                    "{tag} ランダム {random}: {}",
                    log_of(&s)
                );
                if let Some(sh) = shared {
                    sh.stop_offer();
                }
                drop(s.w.refuser.take());
            }
            // ルームマッチのゲストは許可がそろわなくても断りを返さない（ホストが返す）。
            let mut g = no_spectate_side();
            g.w.met_room = Some(named);
            g.w.met_ticket = Some(synth_ticket());
            mark_listing(&g, Some(Role::Guest), both);
            g.w.start_casting();
            assert!(g.w.refuser.is_none(), "{tag}: ゲストが断りを返し始めた");
            // 接続コード（どの入口でもCtrl+Cの観戦コード）。
            for role in [Role::Host, Role::Guest] {
                let (mut s, a) = if own {
                    spectate_side(0xF000)
                } else {
                    // 観戦コードの材料が残っていても（ふつうは用意しない）許可がそろわなければ書かない。
                    let (_, a) = spectate_side(0xF000);
                    (side("alice", 41_134, 0xF000, T), a)
                };
                s.w.set_oneway(a.oneway);
                mark_listing(&s, Some(role), both);
                s.w.copy_spectate_code();
                // 自分が許可していなければホストでもゲストでも画面には何も出さない。
                let want = match (both, own, role) {
                    (true, _, Role::Host) => Some(Event::SpectateCodeCopied),
                    (true, _, Role::Guest) => Some(Event::SpectateCodeHostOnly),
                    (false, true, _) => Some(Event::SpectateCodePeerOff),
                    (false, false, _) => None,
                };
                assert_eq!(s.link.note().map(|n| n.event), want, "{tag} {role:?}");
                assert_eq!(
                    s.clip.writes().len(),
                    usize::from(both && role == Role::Host),
                    "{tag} {role:?}"
                );
            }
            // LANの観戦の申し込み（ホストが観戦コードで答えるか断る）。
            let mut l = lan_side("alice", 41_214, 0xF000);
            if own {
                let a = arm_with(
                    &l.w.s,
                    "127.0.0.1:41214".parse().unwrap(),
                    None,
                    None,
                    None,
                    None,
                    || Ok(0x5EED_0C04),
                    || Ok(Secret([0x34; 16])),
                )
                .unwrap();
                l.w.set_oneway(a.oneway);
            }
            l.w.slot.mark_role(Role::Host);
            l.w.slot.mark_may_list(both);
            l.w.slot.mark_connected(Seat::P1, Mode::Delay, 2);
            let src: std::net::SocketAddrV4 = "127.0.0.1:50001".parse().unwrap();
            l.bridge
                .post_cmd(BridgeCmd::WatchCode { src, id: 9, via: 0 });
            l.w.lan_tick();
            let (_, _, _, answer) = l.bridge.take_watch_answer().expect("答えが無い");
            assert_eq!(answer.is_ok(), both, "{tag} LAN: {answer:?}");
            if !both {
                assert_eq!(answer, Err(higanr_core::lan_proto::Why::WatchOff), "{tag}");
            }
        }
        // 許可がそろったかどうかまだ分からない（接続する前の）ホストも観戦コードを書かない。
        let (mut s, a) = spectate_side(0xF000);
        s.w.set_oneway(a.oneway);
        s.slot.mark_role(Role::Host);
        s.slot.mark_connected(Seat::P1, Mode::Delay, 2);
        s.w.copy_spectate_code();
        assert_eq!(last_event(&s), Event::Internal);
        assert!(s.clip.writes().is_empty());
    }

    #[test]
    fn the_listing_names_follow_the_seat_and_carry_the_agreed_shape() {
        use higanr_core::wire::Seat;
        let q = RoomName::parse_server_rules(ASSIGNED_Q).unwrap();
        let peer = higanr_core::handshake::Name::new("zed");
        let mut s = side("alice", 41_133, 0xF000, T);
        s.w.peer_name = Some(peer);
        // 自分が1P: 自分・相手の順。
        s.slot.mark_connected(Seat::P1, Mode::Rollback, 2);
        let l = s.w.listing_info(&q, synth_ticket()).unwrap();
        let (p1, p2) = (l.posting.p1.as_str(), l.posting.p2.as_str());
        assert_eq!((p1, p2), ("alice", "zed"));
        assert_eq!(l.posting.ticket, synth_ticket(), "投稿に札が載らない");
        assert_eq!(
            (l.posting.mode, l.posting.delay, l.posting.cap),
            (Mode::Rollback, 2, 10)
        );
        assert_eq!(l.build, wire_build());
        // 自分が2P: 相手・自分の順（サイドの順に並べる）。
        let s = side("alice", 41_134, 0xF000, T);
        let mut s = s;
        s.w.peer_name = Some(peer);
        s.slot.mark_connected(Seat::P2, Mode::Delay, 5);
        let l = s.w.listing_info(&q, synth_ticket()).unwrap();
        assert_eq!(
            (l.posting.p1.as_str(), l.posting.p2.as_str()),
            ("zed", "alice")
        );
        assert_eq!((l.posting.mode, l.posting.delay), (Mode::Delay, 5));
        // 載せられない文字の名前は ? に置き換わり、割り当ての形でない名は材料にならない。
        let mut s = side("alice", 41_135, 0xF000, T);
        s.w.s.name = "アリス".to_string();
        s.slot.mark_connected(Seat::P1, Mode::Delay, 0);
        let l = s.w.listing_info(&q, synth_ticket()).unwrap();
        assert_eq!(l.posting.p1.as_str(), "???");
        assert_eq!(l.posting.p2.as_str(), "?", "相手の名前が分からなければ ?");
        assert!(
            s.w.listing_info(&RoomName::parse("synth-room").unwrap(), synth_ticket())
                .is_none()
        );
    }

    #[test]
    #[ignore = "見張りのスレッド・偽サーバーと本物の WinHTTP で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn the_first_into_the_queue_is_named_first_even_when_it_reaches_the_room_second() {
        use higanr_core::wire::SeatWish;
        let srv = FakeServer::start();
        let base = srv.base();
        let mut a = random_side("alice", 41_151, 0xF000, &base, 7);
        let mut b = random_side("bob", 41_152, 0x0F00, &base, 7);
        let dir = crate::test_dir::temp_dir("random_seats");
        let ini = ini_in(&dir);
        a.w.ui.ini_path = Some(ini.clone());
        b.w.ui.ini_path = Some(ini.clone());
        pick_random(&mut a);
        queued(&srv, &mut a, 1);
        assert!(lock_assigned(&srv).is_empty(), "1 人では組にならない");
        pick_random(&mut b);
        // Bだけを回して先にルームへ着かせる（Aは待ち列のペア成立の通知を受けてもまだ動かさない）。
        pump(&mut [&mut b], 5, |x| {
            x[0].w
                .room
                .as_ref()
                .is_some_and(|r| r.side == Some(CodeSide::Offer))
        });
        pump(&mut [&mut a, &mut b], 5, |x| {
            x.iter().all(|s| state_of(s) == CodeState::RoomLinking)
        });
        assert!(
            log_of(&a).contains(side_text(CodeSide::Answer)),
            "{}",
            log_of(&a)
        );
        assert!(
            log_of(&b).contains(side_text(CodeSide::Offer)),
            "{}",
            log_of(&b)
        );
        let ask = |s: &Side| s.slot.offered_seat().flatten().map(|k| (k.wish, k.arrival));
        assert_eq!(
            ask(&a),
            Some((SeatWish::Any, Arrival::First)),
            "ルームに後から着いても、待ち列に先に入った A が先の側"
        );
        assert_eq!(ask(&b), Some((SeatWish::Any, Arrival::Second)));
        let assigned = lock_assigned(&srv);
        assert_eq!(assigned.len(), 1);
        for s in [&a, &b] {
            let n = s.link.note().unwrap();
            assert!(n.random && shown_room(&n).is_empty(), "{n:?}");
            assert!(s.w.random_met);
            assert_eq!(
                s.w.met_room.as_ref().map(|r| r.as_str()),
                Some(assigned[0].as_str()),
                "観戦の一覧に載せるため、割り当てたルーム名を内側にだけ持つ"
            );
            let ticket = s.w.met_ticket.expect("成立で札を受けていない");
            assert!(!log_of(s).contains(ticket.as_str()), "札がログに出た");
            let log = log_of(s).to_lowercase();
            assert!(
                !log.contains(&assigned[0]),
                "割り当てたルーム名がログにある: {log}"
            );
            assert!(!log.contains(&assigned[0][2..]), "{log}");
        }
        assert_eq!(room_of(&dir), None, "割り当てたルーム名を ini に書いた");
        assert_eq!(
            std::fs::read_to_string(&ini).unwrap(),
            INI_TEXT,
            "ランダムマッチが ini を書き換えた"
        );
        let paths = srv.seen.paths.lock().unwrap().clone();
        assert_eq!(
            paths.iter().filter(|p| *p == "/v0/random/7").count(),
            2,
            "待ち列のパスにビルドの識別: {paths:?}"
        );
    }

    #[test]
    #[ignore = "見張りのスレッド・偽サーバーと本物の WinHTTP で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn watchers_with_different_build_numbers_never_pair() {
        let srv = FakeServer::start();
        let base = srv.base();
        let mut a = random_side("alice", 41_153, 0xF000, &base, 7);
        let mut b = random_side("bob", 41_154, 0x0F00, &base, 8);
        pick_random(&mut a);
        queued(&srv, &mut a, 1);
        pick_random(&mut b);
        queued(&srv, &mut b, 2);
        std::thread::sleep(Duration::from_millis(300));
        pump(&mut [&mut a, &mut b], 1, |_| true);
        assert!(
            lock_assigned(&srv).is_empty(),
            "ビルドの識別が違うのに組にした"
        );
        assert_eq!(state_of(&a), CodeState::RoomWaiting);
        assert_eq!(state_of(&b), CodeState::RoomWaiting);
        let paths = srv.seen.paths.lock().unwrap().clone();
        assert!(paths.contains(&"/v0/random/7".to_owned()), "{paths:?}");
        assert!(paths.contains(&"/v0/random/8".to_owned()), "{paths:?}");
        // 同じビルドの識別の人が来ればその人とペアになる。
        let mut c = random_side("carol", 41_155, 0x00F0, &base, 7);
        pick_random(&mut c);
        pump(&mut [&mut a, &mut b, &mut c], 5, |x| {
            state_of(x[0]) == CodeState::RoomLinking || x[0].w.room.is_some()
        });
        assert_eq!(lock_assigned(&srv).len(), 1);
        assert!(
            b.w.queue.is_some() && b.w.room.is_none(),
            "別のビルドの B は待ち続ける"
        );
    }

    #[test]
    #[ignore = "見張りのスレッド・偽サーバーと本物の WinHTTP で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn three_and_four_watchers_pair_two_by_two_and_a_cancel_leaves_the_queue() {
        let srv = FakeServer::start();
        let base = srv.base();
        let mut a = random_side("alice", 41_156, 0xF000, &base, 7);
        let mut b = random_side("bob", 41_157, 0x0F00, &base, 7);
        let mut c = random_side("carol", 41_158, 0x00F0, &base, 7);
        let mut d = random_side("dave", 41_159, 0x000F, &base, 7);
        pick_random(&mut a);
        queued(&srv, &mut a, 1);
        pick_random(&mut b);
        pump(&mut [&mut a, &mut b], 5, |x| {
            x.iter().all(|s| s.w.room.is_some())
        });
        assert_eq!(lock_assigned(&srv).len(), 1);
        // 3人目は待つ。
        pick_random(&mut c);
        queued(&srv, &mut c, 3);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(lock_assigned(&srv).len(), 1, "3 人目が組にされた");
        // 3人目が抜ける: 4人目は3人目とペアにならず待つ。
        c.w.handle(Order::Cancel);
        let n = c.link.note().unwrap();
        assert_eq!(
            (n.event, n.state),
            (Event::RandomCancelled, CodeState::Idle)
        );
        let t0 = Instant::now();
        while srv.seen.client_closes.lock().unwrap().is_empty() {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "取りやめがサーバーへ届かない"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        pick_random(&mut d);
        queued(&srv, &mut d, 4);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(lock_assigned(&srv).len(), 1, "抜けた人と組にされた");
        // 5人目Eと4人目Dがペアになる。
        let mut e = random_side("erin", 41_160, 0x00A0, &base, 7);
        pick_random(&mut e);
        pump(&mut [&mut d, &mut e], 5, |x| {
            x.iter().all(|s| s.w.room.is_some())
        });
        let names = lock_assigned(&srv);
        assert_eq!(names.len(), 2);
        assert_ne!(names[0], names[1], "組ごとに別のルーム名");
    }

    #[test]
    #[ignore = "見張りのスレッド・偽サーバーと本物の WinHTTP で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn an_expired_queue_entry_requeues_without_resetting_the_clock() {
        let srv = FakeServer::start();
        srv.knobs
            .random_queue_ttl_ms
            .store(300, std::sync::atomic::Ordering::Release);
        let base = srv.base();
        let mut a = random_side("alice", 41_161, 0xF000, &base, 7);
        pick_random(&mut a);
        let since = a.link.note().unwrap().since;
        queued(&srv, &mut a, 1);
        pump(&mut [&mut a], 10, |_| {
            srv.seen
                .queue_upgrades
                .load(std::sync::atomic::Ordering::Acquire)
                >= 2
        });
        assert_eq!(state_of(&a), CodeState::RoomWaiting);
        assert!(log_of(&a).contains("待ち列へ入り直した"), "{}", log_of(&a));
        let n = a.link.note().unwrap();
        assert_eq!(n.since, since, "待った時間の起点が動いた");
        assert!(n.random);
        assert!(a.w.queue.is_some());
    }

    #[test]
    #[ignore = "見張りのスレッド・偽サーバーと本物の WinHTTP で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn a_partner_that_never_enters_the_assigned_room_makes_the_other_requeue() {
        let srv = FakeServer::start();
        srv.knobs
            .random_room_ttl_ms
            .store(300, std::sync::atomic::Ordering::Release);
        let base = srv.base();
        let mut a = random_side("alice", 41_162, 0xF000, &base, 7);
        let mut b = random_side("bob", 41_163, 0x0F00, &base, 7);
        pick_random(&mut a);
        queued(&srv, &mut a, 1);
        pick_random(&mut b);
        // Bは動かさない（ペア成立の通知を受けず、ルームへ入らない）。Aだけが入ってルームの期限で戻る。
        pump(&mut [&mut a], 10, |_| {
            srv.seen
                .queue_upgrades
                .load(std::sync::atomic::Ordering::Acquire)
                >= 3
        });
        assert!(
            log_of(&a).contains("割り当てのルームで相手が揃わなかった"),
            "{}",
            log_of(&a)
        );
        assert_eq!(state_of(&a), CodeState::RoomWaiting);
        assert!(a.w.queue.is_some() && a.w.room.is_none());
        // 次に来た人と新しいルームでペアになる。
        let mut c = random_side("carol", 41_164, 0x00F0, &base, 7);
        pick_random(&mut c);
        pump(&mut [&mut a, &mut c], 5, |x| {
            x.iter().all(|s| s.w.room.is_some())
        });
        let names = lock_assigned(&srv);
        assert_eq!(names.len(), 2);
        assert_ne!(names[0], names[1]);
    }

    struct Relinker {
        s: NetSettings,
        link: Arc<UiLink>,
        clip: FakeClipboard,
        spent: Vec<u32>,
        set: Option<Opened>,
    }

    impl Relinker {
        fn new(name: &str) -> Relinker {
            Relinker {
                s: relink_settings(name, "127.0.0.1:0"),
                link: Arc::new(UiLink::new()),
                clip: FakeClipboard::default(),
                spent: Vec::new(),
                set: None,
            }
        }

        fn open(&mut self, nonce: u64) {
            let cfg = crate::netplay::Config {
                check: crate::netplay::CheckSource::InputDigest,
                wait_budget_us: crate::netplay::WAIT_BUDGET_US,
                match_gate: true,
                host_pick: even_uplinks(),
                ..crate::netplay::Config::default()
            };
            let o = open_set(
                &self.s,
                cfg,
                nonce,
                T,
                quiet_notify,
                ModeCtx::none(),
                GameUi {
                    link: Arc::clone(&self.link),
                    clip: Box::new(self.clip.clone()),
                    room: None,
                    ini_path: None,
                    spent: self.spent.clone(),
                    lan: None,
                    spectate_clip: None,
                },
            )
            .expect("ネットワークの組を開けない");
            self.set = Some(o);
        }

        fn port(&self) -> u16 {
            self.set.as_ref().and_then(|o| o.local).unwrap().port()
        }

        /// 製品（`script_win::relink_teardown`の後にワーカースレッドの`relink_tick`）と同じ順で後始末する。
        fn close(&mut self) {
            let Opened {
                np,
                net,
                mut watch,
                recv,
                ..
            } = self.set.take().expect("開いていない");
            if let Some(s) = np.spent_session() {
                self.spent.push(s);
            }
            let mark = self.link.order_mark();
            close_parts(np, net, &mut watch, recv, &self.link, mark);
            assert!(watch.finished(), "見張りを止めていない");
        }

        fn order(&self, c: higanr_core::net_menu::Cmd, want: Event) {
            self.link.send(c);
            let t0 = Instant::now();
            while self.link.note().map(|n| n.event) != Some(want) {
                let notes = self.set.as_ref().map(|o| o.watch.notes());
                assert!(
                    t0.elapsed() < Duration::from_secs(5),
                    "{c:?} の後の出来事が {want:?} にならない: {:?}\n{notes:?}",
                    self.link.note()
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn relink_settings(name: &str, bind: &str) -> NetSettings {
        crate::net_config::from_text(&format!(
            "[netplay]\nenable = 1\nbind = {bind}\ncode_side = game\nclipboard = file\nname = {name}\ndelay = 3\n"
        ))
        .unwrap()
        .unwrap()
    }

    /// 1回の接続を始めてから両者が後始末できるようになるまで進める。
    /// 1. Aがコードを作り、Bが返答し、Aが返答を読む
    /// 2. 両者がREADYを出し、偽のゲームのマッチを`frames`フレーム進める
    /// 3. Bが終えてBYEを送り、AはそのBYEで終わる
    ///
    /// 戻り値は（Aの入力の列, Bの入力の列, Aのコードのsession）。
    fn relink_round(
        a: &mut Relinker,
        b: &mut Relinker,
        seeds: (u64, u64),
        frames: u32,
    ) -> (Vec<FrameRec>, Vec<FrameRec>, u32) {
        use crate::netplay::fake::{FRAME_US, FakeGame};
        use crate::netplay::{End, Game, Net, Phase, RELINK_GRACE_MS};
        use higanr_core::net_menu::Conn;
        use higanr_core::wire::ByeReason;
        a.order(Cmd::Create, Event::Made);
        let offer = a.clip.text().unwrap();
        let session = code::read_initiator(&offer, net_udp::now_unix())
            .unwrap()
            .session_id;
        b.clip.set(&offer);
        b.order(Cmd::Paste, Event::ReplyMade);
        a.clip.set(&b.clip.text().unwrap());
        a.order(Cmd::Paste, Event::PeerRead);
        let mut ga = FakeGame::new(seeds.0, frames, 1, 1);
        let mut gb = FakeGame::new(seeds.1, frames, 1, 1);
        ga.menu_before_decide = 20;
        gb.menu_before_decide = 20;
        let mut closed_b = false;
        let t0 = Instant::now();
        let mut next = t0;
        loop {
            for (side, g) in [(&mut *a, &mut ga), (&mut *b, &mut gb)] {
                let o = side.set.as_mut().unwrap();
                if matches!(o.np.ui_conn(0).0, Conn::Found { ready: false, .. }) {
                    o.np.set_ready(&mut o.net);
                }
                g.do_frame(&mut o.np, &mut o.net);
            }
            if gb.done && !closed_b {
                let o = b.set.as_mut().unwrap();
                o.np.close(ByeReason::Finished);
                closed_b = true;
            }
            let due = |o: &mut Opened, g: &mut FakeGame| {
                let now = (o.net.now_us() / 1_000) as u32;
                o.np.relink_due(now, g.scenes(), RELINK_GRACE_MS)
            };
            if due(a.set.as_mut().unwrap(), &mut ga) && due(b.set.as_mut().unwrap(), &mut gb) {
                break;
            }
            let (pa, pb) = (&a.set.as_ref().unwrap().np, &b.set.as_ref().unwrap().np);
            assert!(
                t0.elapsed() < Duration::from_secs(40),
                "片づけてよくならない: A {:?} {:?} / B {:?} {:?}",
                pa.phase(),
                pa.end(),
                pb.phase(),
                pb.end()
            );
            next += Duration::from_micros(FRAME_US);
            if let Some(d) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
        }
        let (pa, pb) = (&a.set.as_ref().unwrap().np, &b.set.as_ref().unwrap().np);
        assert_eq!(pa.phase(), Phase::Ended);
        assert_eq!(
            pa.end(),
            Some(End::PeerBye(ByeReason::Finished)),
            "A は相手の BYE で終わる"
        );
        assert_eq!(pb.end(), Some(End::Closed(ByeReason::Finished)));
        assert_eq!(
            (pa.code_state().links, pb.code_state().links),
            (1, 1),
            "コードから作ったセッションの数"
        );
        assert_eq!(pa.code_state().session, session);
        (ga.recs, gb.recs, session)
    }

    /// LANの運び手（`lan_link`）が申し込みとコードを運び、2台がloopbackで接続して最後まで遊べる。
    /// 成立した後の観戦の申し込みにはホストの監視の処理が観戦コードを返す。
    /// ネットワークの設定とクリップボードはこの検査が組んで渡す。製品の組み立て（`lan_net_settings`・`code_clips`）は`script_win::lan_tests`が見る。
    #[test]
    #[ignore = "運び手・見張りのスレッドと本物の UDP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn two_games_meet_through_the_lan_carrier_and_play_over_loopback() {
        use crate::lan_link::{End, LanClip, LanEnv, LanRole, run_client, run_host, run_watch};
        use crate::netplay::fake::{FRAME_US, FakeGame};
        use higanr_core::lan_addr::LanAddr;
        use higanr_core::lan_proto::Ver;
        use higanr_core::net_menu::Conn;
        use higanr_core::wire::ByeReason;
        use std::net::Ipv4Addr;
        use std::sync::Mutex;

        let _j = crate::spectate_join::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let settings = |name: &str| {
            crate::net_config::from_text(&format!(
                "[netplay]\nenable = 1\nscope = lan\nbind = 127.0.0.1:0\ncode_side = game\nclipboard = file\nname = {name}\ndelay = 3\n[spectate]\nenable = 1\n"
            ))
            .unwrap()
            .unwrap()
        };
        let link_h = Arc::new(UiLink::new());
        let link_c = Arc::new(UiLink::new());
        let opened_h: Arc<Mutex<Option<Opened>>> = Arc::new(Mutex::new(None));
        let opened_c: Arc<Mutex<Option<Opened>>> = Arc::new(Mutex::new(None));
        let watch_got: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ver = Ver {
            proto: higanr_core::wire::PROTO_VER,
            build: wire_build(),
        };
        let env = |link: &Arc<UiLink>,
                   opened: &Arc<Mutex<Option<Opened>>>,
                   name: &'static str,
                   port: u16,
                   id: u32| {
            let (link2, opened2) = (Arc::clone(link), Arc::clone(opened));
            let got = Arc::clone(&watch_got);
            LanEnv {
                link: Arc::clone(link),
                ver,
                watch_ok: true,
                port,
                reply_wait_ms: higanr_core::lan_proto::HOST_WAIT_REPLY_MS,
                addresses: Box::new(|| {
                    Ok(vec![higanr_core::adapter_pick::HostAddr {
                        ip: Ipv4Addr::LOCALHOST,
                        tool: None,
                        net: None,
                    }])
                }),
                vpn_links: Box::new(Vec::new),
                net_free: Box::new(|| true),
                open_net: Box::new(move |ip, scope, role, bridge| {
                    assert_eq!(ip, Ipv4Addr::LOCALHOST);
                    assert_eq!(scope, higanr_core::guard::Scope::Lan);
                    let cfg = crate::netplay::Config {
                        check: crate::netplay::CheckSource::InputDigest,
                        wait_budget_us: crate::netplay::WAIT_BUDGET_US,
                        match_gate: true,
                        ..crate::netplay::Config::default()
                    };
                    // LANのホストの役割の乱数を大きくし、いつも対戦のホストになるようにする。
                    let nonce = match role {
                        LanRole::Host => (1u64 << 63) | 0xF000,
                        LanRole::Client => 0x0F00,
                    };
                    // 製品の`lan_net_settings`と同じく役割の乱数を設定に入れる。入れると上りの実測ではホストを決めない。
                    let mut s = settings(name);
                    s.role_nonce = Some(nonce);
                    let o = open_set(
                        &s,
                        cfg,
                        nonce,
                        T,
                        quiet_notify,
                        ModeCtx::none(),
                        GameUi {
                            link: Arc::clone(&link2),
                            clip: Box::new(LanClip(Arc::clone(&bridge))),
                            room: None,
                            ini_path: None,
                            spent: Vec::new(),
                            lan: Some(bridge),
                            spectate_clip: None,
                        },
                    )?;
                    *opened2.lock().unwrap() = Some(o);
                    Ok(())
                }),
                start_watch: Box::new(move |code, _, _| {
                    got.lock().unwrap().push(code);
                    Ok(())
                }),
                note: Box::new(|_| {}),
                id,
                unix: net_udp::now_unix,
                stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }
        };
        let port = {
            let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            s.local_addr().unwrap().port()
        };
        let host_env = env(&link_h, &opened_h, "alice", port, 0);
        let host_stop = Arc::clone(&host_env.stop);
        let host = std::thread::spawn(move || run_host(&host_env));
        let t0 = Instant::now();
        while link_h.note().map(|n| n.state) != Some(CodeState::LanWaiting) {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "待機の状態にならない"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let addr = LanAddr {
            ip: Ipv4Addr::LOCALHOST,
            port,
        };
        let client_env = env(&link_c, &opened_c, "bob", 0, 4242);
        let client = std::thread::spawn(move || run_client(&client_env, addr));
        // 両方のネットワークが開いてコードが渡り、2台がREADYを出せるまで回す。
        let (mut ga, mut gb) = (FakeGame::new(0xA1, 90, 1, 1), FakeGame::new(0xB1, 90, 1, 1));
        ga.menu_before_decide = 20;
        gb.menu_before_decide = 20;
        let mut closed_b = false;
        // 成立してからのフレーム数。成立するまでは`None`。監視の処理が成立を運び手へ知らせるのは次の周になる。
        let mut linked_frames: Option<u32> = None;
        let mut asked = false;
        let mut next = Instant::now();
        let t0 = Instant::now();
        loop {
            let mut ha = opened_h.lock().unwrap();
            let mut hb = opened_c.lock().unwrap();
            if let (Some(a), Some(b)) = (ha.as_mut(), hb.as_mut()) {
                for (o, g) in [(&mut *a, &mut ga), (&mut *b, &mut gb)] {
                    if matches!(o.np.ui_conn(0).0, Conn::Found { ready: false, .. }) {
                        o.np.set_ready(&mut o.net);
                    }
                    g.do_frame(&mut o.np, &mut o.net);
                }
                if gb.done && !closed_b {
                    b.np.close(ByeReason::Finished);
                    closed_b = true;
                }
                if ga.done && gb.done {
                    break;
                }
                // 成立した後（試合の途中）に観戦の申し込み。
                if linked_frames.is_none()
                    && a.np.connected().is_some()
                    && b.np.connected().is_some()
                {
                    linked_frames = Some(0);
                }
                if let Some(n) = linked_frames.as_mut() {
                    *n += 1;
                    asked = asked || *n >= 20;
                }
            }
            drop((ha, hb));
            if asked && watch_got.lock().unwrap().is_empty() {
                let w = env(
                    &Arc::new(UiLink::new()),
                    &Arc::new(Mutex::new(None)),
                    "carol",
                    0,
                    99,
                );
                // 運び手が成立を知るまでの短い間は断られるので観戦コードが返るまで申し込み直す。
                let until = Instant::now() + Duration::from_secs(3);
                let end = loop {
                    let end = run_watch(&w, addr);
                    if end != End::Failed(Event::LanNoMatch) || Instant::now() > until {
                        break end;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                };
                assert_eq!(end, End::Done, "観戦の申し込み");
            }
            assert!(
                t0.elapsed() < Duration::from_secs(40),
                "試合が終わらない: {:?} / {:?}",
                link_h.note(),
                link_c.note()
            );
            next += Duration::from_micros(FRAME_US);
            if let Some(d) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
        }
        assert_eq!(client.join().unwrap(), End::Done);
        assert_eq!(ga.recs.len(), 90, "試合が最後まで進まない");
        assert_eq!(ga.recs, gb.recs, "両者の列が違う");
        // 観戦コードは読める観戦コード（種別3）で、ホストの監視の処理が答えた。
        let codes = watch_got.lock().unwrap().clone();
        assert_eq!(codes.len(), 1, "観戦コードを受けていない");
        let sv = settings("carol");
        let mut reader = crate::spectate_watch_code::Reader::new(&sv, 0x77);
        let step = reader.on_peer_file(Some(codes[0].as_bytes()), net_udp::now_unix());
        assert!(
            matches!(step, crate::spectate_watch_code::Step::Ready(..)),
            "{step:?}"
        );
        // 観戦コードは運び手の頼みにホストの監視の処理が答えたもの（本ログで検証する）。
        let notes = opened_h.lock().unwrap().as_ref().unwrap().watch.notes();
        assert!(
            notes
                .iter()
                .any(|l| l.contains("観戦の申し込みに観戦コードで答えました")),
            "{notes:?}"
        );
        host_stop.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(host.join().unwrap(), End::Stopped | End::Done));
    }

    #[test]
    #[ignore = "見張りのスレッド・本物の UDP（loopback）で実時間に回す（2 回のつながりと片づけの待ちで十数秒）。全件の回（build.bat）で --ignored で走る"]
    fn two_games_play_part_and_connect_again_with_new_codes_over_loopback() {
        let mut a = Relinker::new("alice");
        let mut b = Relinker::new("bob");
        a.open(0xF000);
        b.open(0x0F00);
        let port_a = a.port();
        let first_offer = {
            let (ra, rb, session) = relink_round(&mut a, &mut b, (0xA1, 0xB1), 60);
            assert_eq!(ra.len(), 60, "1 回目の試合が最後まで進まない");
            assert_eq!(ra, rb, "1 回目の両者の列が違う");
            (a.clip.writes()[0].clone(), session)
        };
        a.close();
        b.close();
        assert_eq!(
            a.spent,
            vec![first_offer.1],
            "つながった session を控えていない"
        );
        assert_eq!(b.spent, vec![first_offer.1]);
        for s in [&a, &b] {
            let n = s.link.note().unwrap();
            assert_eq!((n.event, n.state), (Event::None, CodeState::Idle));
        }
        // 2回目。Aは1回目と同じポートを取り直す（受信ソケットが閉じていなければbindに失敗する）。
        a.s = relink_settings("alice", &format!("127.0.0.1:{port_a}"));
        a.open(0xF000);
        b.open(0x0F00);
        assert_eq!(a.port(), port_a);
        // Bのクリップボードには前の相手のコードが残っている。貼っても読まない（前の相手へ接続しに行かない）。
        b.clip.set(&first_offer.0);
        b.order(higanr_core::net_menu::Cmd::Paste, Event::Spent);
        assert_eq!(
            b.set.as_ref().unwrap().np.code_state().links,
            0,
            "前のつながりのコードでセッションの設定を置いた"
        );
        let (ra, rb, session) = relink_round(&mut a, &mut b, (0xA2, 0xB2), 90);
        assert_ne!(
            session, first_offer.1,
            "2 回目のコードが 1 回目の session のまま"
        );
        let second_offer = a.clip.writes().last().cloned().unwrap();
        assert_ne!(second_offer, first_offer.0, "2 回目のコードが 1 回目と同じ");
        assert_eq!(ra.len(), 90, "2 回目の試合が最後まで進まない");
        assert_eq!(ra, rb, "2 回目の両者の列が違う");
        a.close();
        b.close();
    }

    // ---- 観戦の配信側 ----

    use crate::spectate_join::Stat;
    use crate::spectate_offer::{Armed, arm_with};
    use higanr_core::net_menu::sanitize_room;

    fn spectate_side(nonce: u64) -> (Side, Armed) {
        let s = side_with(
            "alice",
            41_131,
            nonce,
            T,
            "room_server = ws://127.0.0.1:9\n[spectate]\nenable = 1\n",
            Some(room_opts("ws://127.0.0.1:9")),
        );
        let a = arm_with(
            &s.w.s,
            "127.0.0.1:41131".parse().unwrap(),
            None,
            None,
            None,
            Some(room_opts("ws://127.0.0.1:9")),
            || Ok(0x5EED_0C01),
            || Ok(Secret([0x31; 16])),
        )
        .unwrap();
        // `place`と同じく、自分の観戦の許可を名乗る。
        s.slot.set_list_wish(true);
        (s, a)
    }

    /// 接続した印を設定する（2人とも観戦を許可した形）。
    fn mark(s: &Side, role: Option<higanr_core::lockstep::Role>) {
        mark_listing(s, role, true);
    }

    fn mark_listing(s: &Side, role: Option<higanr_core::lockstep::Role>, may_list: bool) {
        use higanr_core::wire::{Mode, Seat};
        if let Some(r) = role {
            s.slot.mark_role(r);
        }
        s.slot.mark_may_list(may_list);
        s.slot.mark_connected(Seat::P1, Mode::Delay, 2);
    }

    /// 観戦コードを書くのはホストだけ。書くたびに期限が新しくなる。
    /// 書けない場合（ゲスト・役が分からない・観戦の用意がない・クリップボードへ書けない）はそれぞれのイベントで答え、クリップボードを変えない。接続する前の頼みは読み捨てる。
    #[test]
    fn only_the_host_copies_a_fresh_watch_code() {
        use higanr_core::lockstep::Role;
        let (mut s, a) = spectate_side(0xF000);
        s.w.set_oneway(a.oneway);
        // 接続する前の頼みは読み捨てる（役が決まっていない）。
        s.w.handle(Order::SpectateCopy);
        assert!(s.clip.writes().is_empty());
        assert!(
            log_of(&s).contains("観戦コードをコピーしません（接続前に頼まれました）"),
            "{}",
            log_of(&s)
        );
        mark(&s, Some(Role::Host));
        s.w.copy_spectate_code();
        assert_eq!(last_event(&s), Event::SpectateCodeCopied);
        let first = s.clip.writes().last().cloned().expect("書いていない");
        let now = net_udp::now_unix();
        let c = code::read_spectate(&first, now).expect("観戦コードとして読めない");
        assert_eq!(
            c.code.session_id, 0x5EED_0C01,
            "配る側と同じ観戦のホストの session"
        );
        assert_eq!(c.code.secret, Some(Secret([0x31; 16])));
        assert!(
            c.code.expires >= now + code::DEFAULT_TTL_SECS - 5
                && c.code.expires <= now + code::DEFAULT_TTL_SECS + 5,
            "期限は書いた時刻から 30 分: {}",
            c.code.expires
        );
        assert!(
            code::read_initiator(&first, now).is_err(),
            "対戦のコードとして読めた"
        );
        assert!(!log_of(&s).contains(&first[..40]), "本ログに観戦コード");
        let ga = |s: &Side| s.clip.writes().len();
        let before = ga(&s);
        s.clip.0.lock().unwrap().fail_write = true;
        s.w.copy_spectate_code();
        assert_eq!(last_event(&s), Event::SpectateCodeClipWrite);
        assert_eq!(ga(&s), before);
        // ゲスト・役が分からない: 書かない。
        for role in [Some(Role::Guest), None] {
            let (mut g, a) = spectate_side(0x0F00);
            g.w.set_oneway(a.oneway);
            mark(&g, role);
            g.w.copy_spectate_code();
            assert_eq!(last_event(&g), Event::SpectateCodeHostOnly, "{role:?}");
            assert!(g.clip.writes().is_empty(), "{role:?}");
        }
        // 観戦を許可していないホスト（`[spectate] enable = 0`）: 書かず、画面にも何も出さない。
        let mut h = side("alice", 41_133, 0xF000, T);
        mark(&h, Some(Role::Host));
        h.w.copy_spectate_code();
        assert_eq!(h.link.note().map(|n| n.event), None);
        assert!(h.clip.writes().is_empty());
    }

    /// 観戦コードの候補には観戦用のルームに登録するコードの候補のほかにUPnPで開けたポートが入る。IPv6のソケットがなければIPv6は入らない。
    #[test]
    fn the_watch_code_carries_the_upnp_port_and_no_ipv6_without_a_v6_socket() {
        use higanr_core::lockstep::Role;
        let (mut s, _) = spectate_side(0xF000);
        let mapped: std::net::SocketAddr = "203.0.113.9:50000".parse().unwrap();
        let a = arm_with(
            &s.w.s,
            "127.0.0.1:41131".parse().unwrap(),
            Some(mapped),
            None,
            Some(51_000),
            None,
            || Ok(0x5EED_0C02),
            || Ok(Secret([0x32; 16])),
        )
        .unwrap();
        s.w.set_oneway(a.oneway);
        mark(&s, Some(Role::Host));
        s.w.copy_spectate_code();
        let text = s.clip.writes().last().cloned().expect("書いていない");
        let c = code::read_spectate(&text, net_udp::now_unix()).unwrap();
        let addrs: Vec<std::net::SocketAddr> = c
            .code
            .candidates
            .as_slice()
            .iter()
            .map(|x| x.addr)
            .collect();
        let upnp: std::net::SocketAddr = "203.0.113.9:51000".parse().unwrap();
        assert!(addrs.contains(&upnp), "UPnP のポートが無い: {addrs:?}");
        assert!(addrs.contains(&mapped), "{addrs:?}");
        assert!(addrs.iter().all(|x| x.is_ipv4()), "{addrs:?}");
    }

    #[test]
    fn the_offer_thread_starts_only_for_a_host_that_met_in_a_room() {
        use higanr_core::lockstep::Role;
        let room = RoomName::parse("synth-meet-room").unwrap();
        let (mut s, a) = spectate_side(0xF000);
        let shared = Arc::clone(a.kit.shared());
        s.w.met_room = Some(room);
        mark(&s, Some(Role::Host));
        s.w.start_casting();
        assert!(!log_of(&s).contains("観戦"), "{}", log_of(&s));
        s.w.set_spectate(a.kit);
        s.w.met_room = None;
        s.w.start_casting();
        assert!(log_of(&s).contains("会った相手ではない"), "{}", log_of(&s));
        assert!(!shared.get().offer.running);
        let (mut s, a) = spectate_side(0x0F00);
        let shared = Arc::clone(a.kit.shared());
        s.w.set_spectate(a.kit);
        s.w.met_room = Some(room);
        mark(&s, Some(Role::Guest));
        s.w.start_casting();
        assert!(log_of(&s).contains("ゲストなので"), "{}", log_of(&s));
        assert!(!shared.get().offer.running, "ゲストが配る側を起こした");
        let (mut s, a) = spectate_side(0xF000);
        let shared = Arc::clone(a.kit.shared());
        s.w.set_spectate(a.kit);
        s.w.met_room = Some(room);
        mark(&s, None);
        s.w.start_casting();
        assert!(log_of(&s).contains("役が分からない"), "{}", log_of(&s));
        assert!(!shared.get().offer.running);
        // チケットを受けていない成立（古いサーバー・鍵のないサーバー）では観戦用のルームへ入らず、理由を1行だけ出す。
        let (mut s, a) = spectate_side(0xF000);
        let shared = Arc::clone(a.kit.shared());
        s.w.set_spectate(a.kit);
        s.w.met_room = Some(room);
        mark(&s, Some(Role::Host));
        s.w.start_casting();
        assert!(!shared.get().offer.running, "札なしで配る側を起こした");
        assert_eq!(
            log_of(&s).matches(NO_TICKET_OFFER).count(),
            1,
            "{}",
            log_of(&s)
        );
        s.w.start_casting();
        assert!(!shared.get().offer.running);
        assert_eq!(
            log_of(&s).matches(NO_TICKET_OFFER).count(),
            1,
            "{}",
            log_of(&s)
        );
        let (mut s, a) = spectate_side(0xF000);
        let shared = Arc::clone(a.kit.shared());
        s.w.set_spectate(a.kit);
        s.w.met_room = Some(room);
        s.w.met_ticket = Some(synth_ticket());
        mark(&s, Some(Role::Host));
        s.w.start_casting();
        assert!(shared.get().offer.running, "{}", log_of(&s));
        assert!(
            log_of(&s).contains("観戦の受付を作りました"),
            "{}",
            log_of(&s)
        );
        assert!(
            !log_of(&s).contains("Tk7"),
            "札がログに出た: {}",
            log_of(&s)
        );
        assert!(
            !log_of(&s).to_lowercase().contains("synth-meet-room"),
            "{}",
            log_of(&s)
        );
        shared.stop_offer();
        assert!(!shared.get().offer.running);
        s.w.start_casting();
        for o in [Order::Create, Order::Paste, Order::Cancel] {
            let (mut s, _a) = spectate_side(0xF000);
            s.w.met_room = Some(room);
            s.w.met_ticket = Some(synth_ticket());
            s.w.handle(o);
            assert!(
                s.w.met_room.is_none() && s.w.met_ticket.is_none(),
                "{o:?} の後もルームで会った記憶が残る"
            );
        }
    }

    #[test]
    fn a_room_match_host_without_a_ticket_neither_refuses_nor_casts_and_says_so_once() {
        use higanr_core::lockstep::Role;
        let named = RoomName::parse("synth-meet-room").unwrap();
        let mut s = no_spectate_side();
        s.w.met_room = Some(named);
        mark_listing(&s, Some(Role::Host), false);
        s.w.start_casting();
        assert!(s.w.refuser.is_none(), "札なしで観戦用のルームへ入った");
        assert_eq!(
            log_of(&s).matches(NO_TICKET_REFUSE).count(),
            1,
            "{}",
            log_of(&s)
        );
        // チケットがあれば断りを返す。
        let mut s = no_spectate_side();
        s.w.met_room = Some(named);
        s.w.met_ticket = Some(synth_ticket());
        mark_listing(&s, Some(Role::Host), false);
        s.w.start_casting();
        assert!(s.w.refuser.is_some(), "{}", log_of(&s));
        assert!(!log_of(&s).contains(NO_TICKET_REFUSE));
        drop(s.w.refuser.take());
    }

    #[test]
    #[ignore = "見張りのスレッド・偽サーバー・本物の UDP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn the_room_host_hands_a_spectator_a_punch_through_the_spectate_room() {
        use crate::netplay::fake::{FRAME_US, FakeGame};
        use crate::netplay::{self, CheckSource, Phase, WAIT_BUDGET_US};
        use higanr_core::net_menu::Cmd;
        use higanr_core::spectate::PUNCH_PACKET;
        use higanr_core::wire::ByeReason;

        let srv = FakeServer::start();
        let base = srv.base();
        let mk = |name: &str| {
            crate::net_config::from_text(&format!(
                "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = game\nclipboard = file\nname = {name}\ndelay = 3\nroom_server = {base}\n[spectate]\nenable = 1\n"
            ))
            .unwrap()
            .unwrap()
        };
        let (sa, sb) = (mk("alice"), mk("bob"));
        let cfg = netplay::Config {
            check: CheckSource::InputDigest,
            wait_budget_us: WAIT_BUDGET_US,
            host_pick: even_uplinks(),
            ..netplay::Config::default()
        };
        let (link_a, link_b) = (Arc::new(UiLink::new()), Arc::new(UiLink::new()));
        let open = |s: &NetSettings, nonce: u64, link: &Arc<UiLink>| {
            open_set(
                s,
                cfg,
                nonce,
                T,
                quiet_notify,
                ModeCtx::none(),
                GameUi {
                    link: Arc::clone(link),
                    clip: Box::new(FakeClipboard::default()),
                    room: Some(room_opts(&base)),
                    ini_path: None,
                    spent: Vec::new(),
                    lan: None,
                    spectate_clip: None,
                },
            )
            .expect("ネットワークの組を開けない")
        };
        let mut oa = open(&sa, 0xF000, &link_a);
        let mut ob = open(&sb, 0x0F00, &link_b);
        assert!(
            oa.note.contains("観戦の配信側を用意しました"),
            "{}",
            oa.note
        );
        let shared_a = oa.recv.spectate_shared().expect("ホストの観戦の共有");
        let shared_b = ob.recv.spectate_shared().expect("ゲストの観戦の共有");
        let wait = |what: &str, mut cond: Box<dyn FnMut() -> bool>| {
            let t0 = Instant::now();
            while !cond() {
                assert!(t0.elapsed() < Duration::from_secs(5), "{what} にならない");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        link_a.send(Cmd::Room(RoomBuf::from_name("synth-watch-room").unwrap()));
        {
            let l = Arc::clone(&link_a);
            wait(
                "A が対戦のルームマッチで待つ",
                Box::new(move || l.note().map(|n| n.state) == Some(CodeState::RoomWaiting)),
            );
        }
        link_b.send(Cmd::Room(RoomBuf::from_name("SYNTH-WATCH-ROOM").unwrap()));
        const FRAMES: u32 = 420;
        let mut ga = FakeGame::new(0xA, FRAMES, 1, 1);
        let mut gb = FakeGame::new(0xB, FRAMES, 1, 1);
        ga.menu_before_decide = 20;
        gb.menu_before_decide = 20;
        // 観戦者（偽）。配信側が観戦用のコードを登録したら観戦用のルームへ入り、返答を出す。穴あけの印を受ける受信ソケット。
        let spec_room = RoomName::parse("synth-watch-room").unwrap().spectate_of();
        let viewer_sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        viewer_sock.set_nonblocking(true).unwrap();
        let viewer_addr = viewer_sock.local_addr().unwrap();
        let mut viewer: Option<RoomConn> = None;
        let mut replied = false;
        let mut punches = 0u32;
        let (mut closed_a, mut closed_b) = (false, false);
        let mut after_end = 0;
        let t0 = Instant::now();
        let mut next = t0;
        loop {
            ga.do_frame(&mut oa.np, &mut oa.net);
            if ga.done && !closed_a {
                oa.np.close(ByeReason::Finished);
                closed_a = true;
            }
            gb.do_frame(&mut ob.np, &mut ob.net);
            if gb.done && !closed_b {
                ob.np.close(ByeReason::Finished);
                closed_b = true;
            }
            if viewer.is_none() && shared_a.get().offer.offered >= 1 {
                viewer = Some(RoomConn::start(&room_opts(&base), &spec_room).unwrap());
            }
            if let Some(c) = viewer.as_mut() {
                for e in c.poll() {
                    if let higanr_core::room::Event::PeerCode(text) = e {
                        let spec = code::read_spectate(&text, net_udp::now_unix()).unwrap();
                        let reply = code::write_spectate_reply_to(
                            &spec.code,
                            higanr_core::handshake::Name::new("viewer"),
                            Candidates::from_addrs(&[viewer_addr]).unwrap(),
                        )
                        .unwrap();
                        c.submit_code(&reply).unwrap();
                        replied = true;
                    }
                }
            }
            let mut buf = [0u8; 64];
            while let Ok((n, _)) = viewer_sock.recv_from(&mut buf) {
                assert_eq!(
                    &buf[..n],
                    &PUNCH_PACKET,
                    "観戦者の受信ソケットに穴あけの印以外が来た"
                );
                punches += 1;
            }
            if oa.np.phase() == Phase::Ended && ob.np.phase() == Phase::Ended {
                after_end += 1;
                if after_end > 30 {
                    break;
                }
            }
            assert!(
                t0.elapsed() < Duration::from_secs(30),
                "終わらない: A {:?} {:?} / B {:?} {:?}\nA: {:?}\nB: {:?}",
                oa.np.phase(),
                oa.np.end(),
                ob.np.phase(),
                ob.np.end(),
                oa.watch.notes(),
                ob.watch.notes()
            );
            next += Duration::from_micros(FRAME_US);
            if let Some(d) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
        }
        assert!(
            replied,
            "観戦者が観戦用のコードを受けなかった: {:?}",
            shared_a.get().offer
        );
        assert_eq!(ga.recs.len(), FRAMES as usize);
        assert_eq!(ga.recs, gb.recs, "ルームで会った相手の試合の列が違う");
        let a_snap = oa.recv.spectate_snapshot().expect("ホストの観戦の集計");
        let c = a_snap.offer;
        assert!(c.armed && c.running, "{c:?}");
        assert!(c.entered >= 1 && c.offered >= 1, "{c:?}");
        assert_eq!((c.replies, c.punch_requested), (1, 1), "{c:?}");
        assert_eq!(a_snap.punch.started, 1, "{a_snap:?}");
        assert_eq!(a_snap.punch.sent, 5, "{a_snap:?}");
        assert_eq!(punches, 5, "観戦者の受信ソケットに届いた穴あけの印");
        assert!(oa.np.has_spectate(), "ホストがリングバッファを外した");
        let b_snap = ob.recv.spectate_snapshot().expect("ゲストの観戦の集計");
        assert_eq!(b_snap.offer.entered, 0, "{:?}", b_snap.offer);
        assert!(
            !b_snap.offer.running && b_snap.offer.armed,
            "{:?}",
            b_snap.offer
        );
        assert!(
            !ob.np.has_spectate(),
            "ゲストがリングバッファを外していない"
        );
        assert_eq!(b_snap.host.pushed, 0, "ゲストのリングバッファに積まれた");
        let (la, lb) = (oa.watch.notes().join("\n"), ob.watch.notes().join("\n"));
        assert!(la.contains("観戦の受付を作りました"), "{la}");
        assert!(lb.contains("ゲストなので"), "{lb}");
        for l in [&la, &lb, &a_snap.text(), &b_snap.text()] {
            let low = l.to_lowercase();
            assert!(
                !low.contains("synth-watch-room")
                    && !low.contains(&spec_room.as_str().to_lowercase()),
                "{l}"
            );
        }
        let want = format!("/v0/rooms/{}", spec_room.as_str());
        let spec_paths = srv
            .seen
            .paths
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.starts_with("/v0/rooms/w."))
            .cloned()
            .collect::<Vec<_>>();
        assert!(
            !spec_paths.is_empty() && spec_paths.iter().all(|p| p.starts_with(&want)),
            "{spec_paths:?}"
        );
        // 配信側は対戦の成立で受けたチケットで観戦用のルームにhostとして入った。チケットは本ログ・集計の行に出ない。
        let tickets: Vec<String> = srv
            .seen
            .queries
            .lock()
            .unwrap()
            .iter()
            .filter_map(|q| q.split('&').find_map(|kv| kv.strip_prefix("ticket=")))
            .map(str::to_owned)
            .collect();
        assert!(!tickets.is_empty(), "札を付けて入っていない");
        for t in &tickets {
            for l in [&la, &lb, &a_snap.text(), &b_snap.text()] {
                assert!(!l.contains(t.as_str()), "札がログに出た: {l}");
            }
        }
        let mark = link_a.order_mark();
        let Opened {
            np,
            net,
            mut watch,
            recv,
            ..
        } = oa;
        let t = Instant::now();
        close_parts(np, net, &mut watch, recv, &link_a, mark);
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "片づけに {:?}",
            t.elapsed()
        );
        assert!(
            !shared_a.get().offer.running,
            "片づけの後も配る側のスレッドがある"
        );
        assert!(shared_a.offer_stopped());
        let _ = shared_b;
        drop(viewer);
    }

    // ---- 観戦者を入れた3台の検査 ----

    /// 対戦する2台と観戦者1台を動かした結果。`seen`は観戦者の状態の変わり目。
    /// 観戦者は偽のゲームに本物の`WatchPlay`とルームのスレッド（`spectate_join`）を付けたもの。
    struct Watched3 {
        ga: crate::netplay::fake::FakeGame,
        gb: crate::netplay::fake::FakeGame,
        gw: crate::netplay::fake::FakeGame,
        wp: crate::spectate_watch::WatchPlay,
        seen: Vec<(CodeState, Event)>,
        name_when_linking: String,
        counts: crate::spectate_join::JoinCounts,
        logs: String,
        offer: crate::spectate_offer::OfferCounts,
        /// 対戦のホストの名前（観戦者の左上の行の材料になる）。
        host_name: String,
        /// 下の3つはランダムマッチの一覧から選んだときだけ使う: 観戦者が選んだ行・一覧に載った観戦者の数の最大・割り当てのルーム名。
        picked: Option<higanr_core::watch_list::WatchRow>,
        max_listed_watchers: u8,
        assigned: Vec<String>,
    }

    fn watch_through_rooms(viewer_first: bool, frames: u32, limit_secs: u64) -> Watched3 {
        watch_through(viewer_first, false, HostBy::NonceA, frames, limit_secs)
    }

    /// 偽のルームサーバーで2台を会わせ、観戦者を入れて`frames`フレーム進める。2台とも`[spectate] enable = 1`にする。
    /// `viewer_first`: 観戦者を先に始めるかどうか。先だと観戦者がhostとして入ってしまい、閉じて12秒後に入り直す
    /// `random`: trueなら2台はランダムマッチで会い、観戦者は進行中の一覧から選んで入る。falseなら2台はルームで会い、観戦者はルーム名から観戦用のルームの名前を導く
    fn watch_through(
        viewer_first: bool,
        random: bool,
        by: HostBy,
        frames: u32,
        limit_secs: u64,
    ) -> Watched3 {
        use crate::netplay::fake::{FRAME_US, FakeGame};
        assert!(
            !(random && viewer_first),
            "一覧から選ぶ観戦者は対戦が載ってから入る"
        );
        use crate::netplay::{self, CheckSource, Phase, WAIT_BUDGET_US};
        use crate::spectate_join::JoinKit;
        use crate::spectate_watch::{WATCH_MARGIN_FRAMES, WatchConfig, WatchPlay, WatchSlot};
        use higanr_core::wire::ByeReason;

        let _j = crate::spectate_join::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::spectate_join::tests::reset_globals();
        let srv = FakeServer::start();
        let base = srv.base();
        let mk = |name: &str, extra: &str| {
            crate::net_config::from_text(&format!(
                "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = game\nclipboard = file\nname = {name}\ndelay = 3\nroom_server = {base}\n{extra}"
            ))
            .unwrap()
            .unwrap()
        };
        let (sa, sb) = (
            mk("alice", "[spectate]\nenable = 1\n"),
            mk("bob", "[spectate]\nenable = 1\n"),
        );
        let sv = mk("viewer", "");
        let [cfg_a, cfg_b] = uplinks(by).map(|host_pick| netplay::Config {
            check: CheckSource::InputDigest,
            wait_budget_us: WAIT_BUDGET_US,
            host_pick,
            ..netplay::Config::default()
        });
        let (link_a, link_b, link_w) = (
            Arc::new(UiLink::new()),
            Arc::new(UiLink::new()),
            Arc::new(UiLink::new()),
        );
        let open = |s: &NetSettings, cfg: netplay::Config, nonce: u64, link: &Arc<UiLink>| {
            open_set(
                s,
                cfg,
                nonce,
                T,
                quiet_notify,
                ModeCtx::none(),
                GameUi {
                    link: Arc::clone(link),
                    clip: Box::new(FakeClipboard::default()),
                    room: Some(room_opts(&base)),
                    ini_path: None,
                    spent: Vec::new(),
                    lan: None,
                    spectate_clip: None,
                },
            )
            .expect("ネットワークの組を開けない")
        };
        let mut oa = open(&sa, cfg_a, 0xF000, &link_a);
        let mut ob = open(&sb, cfg_b, 0x0F00, &link_b);
        let shared_a = oa.recv.spectate_shared().expect("ホストの観戦の共有");
        let shared_b = ob.recv.spectate_shared().expect("相手の観戦の共有");
        let base_view = base.clone();
        let (mut wnet, wrecv) = net_udp::open_for_code(sv.bind.fixed().unwrap()).unwrap();
        let viewer_addr = wnet.local_addr().unwrap();
        let slot = Arc::new(WatchSlot::new());
        let mut wp = WatchPlay::new(
            Arc::clone(&slot),
            WatchConfig {
                wait_budget_us: WAIT_BUDGET_US,
                margin_frames: WATCH_MARGIN_FRAMES,
                require_net_selection: false,
                ff_fps: higanr_core::spectate_pace::FF_FPS_DEFAULT,
            },
        );
        let typed = "Synth-Watch-ROOM";
        let glyphs = ui_glyphs();
        let mut publisher = crate::spectate_join::Publisher::new(
            Arc::clone(&link_w),
            sanitize_room(typed, |c| glyphs.binary_search(&c).is_ok()),
            net_udp::now_unix() as u32,
        );
        publisher.publish(CodeState::SpectateJoining, Event::RoomJoining);
        // 最初の状態（開くスレッドが書く`SpectateJoining`）。監視の処理を開始する前に記録する。
        let first_note = link_w.note().map(|n| (n.state, n.event));
        let kit = move |watch_room: RoomName| JoinKit {
            source: crate::spectate_join::JoinSource::Room {
                room: room_opts(&base),
                watch_room,
            },
            reader: crate::spectate_watch_code::Reader::new(&sv, 0x77),
            reply_name: higanr_core::handshake::Name::new("viewer"),
            own: Candidates::from_addrs(&[viewer_addr]).unwrap(),
            slot,
            publisher,
        };
        let mut kit = Some(kit);
        let mut join_shared = None;
        if viewer_first {
            join_shared = Some(
                crate::spectate_join::spawn((kit.take().unwrap())(
                    RoomName::parse(typed).unwrap().spectate_of(),
                ))
                .unwrap(),
            );
        }
        // 一覧を見る観戦者（ランダムマッチのときだけ。メニューの一覧の画面と同じ見るエンドポイント）。
        let mut view = random.then(|| {
            crate::net_room::ViewListConn::start_view(&room_opts(&base_view), wire_build())
                .expect("一覧の見るエンドポイント")
        });
        let mut list_rows: Vec<higanr_core::watch_list::WatchRow> = Vec::new();
        let mut max_listed_watchers = 0u8;
        let mut picked: Option<higanr_core::watch_list::WatchRow> = None;
        link_a.send(if random {
            Cmd::Random
        } else {
            Cmd::Room(RoomBuf::from_name("synth-watch-room").unwrap())
        });
        let t0 = Instant::now();
        while link_a.note().map(|n| n.state) != Some(CodeState::RoomWaiting) {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "A がルームで待たない"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        link_b.send(if random {
            Cmd::Random
        } else {
            Cmd::Room(RoomBuf::from_name("SYNTH-WATCH-ROOM").unwrap())
        });
        let mut ga = FakeGame::new(0xA, frames, 1, 1);
        let mut gb = FakeGame::new(0xB, frames, 1, 1);
        let mut gw = FakeGame::new(0xC, frames, 1, 1);
        for g in [&mut ga, &mut gb, &mut gw] {
            g.menu_before_decide = 20;
        }
        let (mut closed_a, mut closed_b) = (false, false);
        let mut seen: Vec<(CodeState, Event)> = first_note.into_iter().collect();
        let mut name_when_linking = String::new();
        let mut after_end = 0u32;
        let t0 = Instant::now();
        let mut next = t0;
        loop {
            ga.do_frame(&mut oa.np, &mut oa.net);
            if ga.done && !closed_a {
                oa.np.close(ByeReason::Finished);
                closed_a = true;
            }
            gb.do_frame(&mut ob.np, &mut ob.net);
            if gb.done && !closed_b {
                ob.np.close(ByeReason::Finished);
                closed_b = true;
            }
            if let Some(v) = view.as_mut() {
                for ev in v.poll() {
                    if let higanr_core::watch_list::ViewEvent::List { rows, .. } = ev {
                        max_listed_watchers = rows
                            .iter()
                            .map(|r| r.watchers)
                            .fold(max_listed_watchers, u8::max);
                        list_rows = rows;
                    }
                }
            }
            let offered = shared_a.get().offer.offered + shared_b.get().offer.offered;
            if join_shared.is_none() && offered >= 1 {
                if random {
                    // メニューの一覧で行を選んだのと同じことをする（`Cmd::SpectateListed`）。観戦者のネットワークを開く処理が`spectate_pick`から観戦用のルーム名を作る。
                    if let Some(row) = list_rows.first().copied() {
                        link_w.send(Cmd::SpectateListed(row));
                        let pick = link_w.spectate_pick().expect("選んだ行が入れ物にない");
                        picked = Some(pick);
                        join_shared = Some(
                            crate::spectate_join::spawn((kit.take().unwrap())(
                                pick.room_name().expect("一覧の行の観戦用のルーム名"),
                            ))
                            .unwrap(),
                        );
                    }
                } else {
                    join_shared = Some(
                        crate::spectate_join::spawn((kit.take().unwrap())(
                            RoomName::parse(typed).unwrap().spectate_of(),
                        ))
                        .unwrap(),
                    );
                }
            }
            if join_shared.is_some() {
                gw.do_frame(&mut wp, &mut wnet);
            }
            if let Some(n) = link_w.note()
                && seen.last() != Some(&(n.state, n.event))
            {
                seen.push((n.state, n.event));
                if n.state == CodeState::SpectateLinking && name_when_linking.is_empty() {
                    name_when_linking = n
                        .name
                        .iter()
                        .take_while(|&&u| u != 0)
                        .map(|&u| char::from_u32(u32::from(u)).unwrap_or('?'))
                        .collect();
                }
            }
            if wp.phase() == Phase::Ended && crate::spectate_join::finished() {
                after_end += 1;
                if after_end > 30 {
                    break;
                }
            }
            assert!(
                t0.elapsed() < Duration::from_secs(limit_secs),
                "終わらない: A {:?} / 観戦者 {:?} {:?} {:?}\nseen {seen:?}\nA: {:?}\n{}",
                oa.np.phase(),
                wp.phase(),
                wp.end(),
                wp.stats(),
                oa.watch.notes(),
                crate::spectate_join::stats_text()
            );
            next += Duration::from_micros(FRAME_US);
            if let Some(d) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
        }
        let counts = join_shared.as_ref().unwrap().counts();
        // ホスト（配信側が観戦用のルームへ入った方）。
        let b_is_host = shared_b.get().offer.entered > shared_a.get().offer.entered;
        assert_eq!(b_is_host, by == HostBy::UplinkB, "決めた側がホストでない");
        let host_name = if b_is_host { "bob" } else { "alice" };
        let offer = if b_is_host { &ob.recv } else { &oa.recv }
            .spectate_snapshot()
            .expect("ホストの観戦の集計")
            .offer;
        let assigned = lock_assigned(&srv);
        let logs = format!(
            "{}\n{}\n{}\n{}",
            oa.watch.notes().join("\n"),
            ob.watch.notes().join("\n"),
            counts.text(),
            crate::spectate_join::stats_text()
        );
        crate::spectate_join::stop_and_join();
        drop(wnet);
        let _ = wrecv.stop();
        // 配信側のスレッドを両方止める（止めないと後も一覧と観戦用のルームへ入り直し続ける）。
        shared_a.stop_offer();
        shared_b.stop_offer();
        drop(view);
        let mark = link_a.order_mark();
        let Opened {
            np,
            net,
            mut watch,
            recv,
            ..
        } = oa;
        close_parts(np, net, &mut watch, recv, &link_a, mark);
        crate::spectate_join::tests::reset_globals();
        let _ = ob;
        Watched3 {
            ga,
            gb,
            gw,
            wp,
            seen,
            name_when_linking,
            counts,
            logs,
            offer,
            host_name: host_name.to_string(),
            picked,
            max_listed_watchers,
            assigned,
        }
    }

    /// 3台の検査に共通の合格の条件: 観戦者の入力の列が対戦した2台と全部同じ・状態の変わり目の順・対戦した2人の名前・本ログにルーム名が出ない。
    fn assert_watched3(w: &Watched3, frames: u32) {
        assert_eq!(
            w.ga.recs.len(),
            frames as usize,
            "ホストの試合が最後まで進まない"
        );
        assert_eq!(w.ga.recs, w.gb.recs, "対戦者の列が食い違う");
        assert_eq!(
            w.gw.recs,
            w.ga.recs,
            "観戦者の列がホストの列と一致しない（観戦者 {} 行・ホスト {} 行）",
            w.gw.recs.len(),
            w.ga.recs.len()
        );
        assert_eq!(
            w.wp.end(),
            Some(crate::spectate_watch::WatchEnd::HostEnded(
                higanr_core::wire::ByeReason::Finished
            )),
            "{:?}",
            w.wp.stats()
        );
        let idx = |want: (CodeState, Event)| w.seen.iter().position(|s| *s == want);
        let joining = idx((CodeState::SpectateJoining, Event::RoomJoining));
        let linking = idx((CodeState::SpectateLinking, Event::SpectatePeer));
        let watching = idx((CodeState::SpectateIdle, Event::None));
        let ended = idx((CodeState::Idle, Event::SpectateEnded));
        assert!(
            matches!((joining, linking, watching, ended), (Some(a), Some(b), Some(c), Some(d)) if a < b && b < c && c < d),
            "状態の変わり目の順が違う: {:?}",
            w.seen
        );
        assert_eq!(
            w.name_when_linking, w.host_name,
            "対戦者の名前が左上の行の材料に載っていない"
        );
        let c = w.counts;
        assert_eq!(
            (
                c[Stat::CodesReceived],
                c[Stat::RepliesSent],
                c[Stat::Linked],
                c[Stat::Ended]
            ),
            (1, 1, 1, 1),
            "{c:?}"
        );
        assert_eq!(
            c[Stat::CodeUnreadable]
                + c[Stat::ReplyFailed]
                + c[Stat::LinkTimeout]
                + c[Stat::Cancelled],
            0,
            "{c:?}"
        );
        assert!(
            w.offer.replies >= 1 && w.offer.punch_requested >= 1,
            "{:?}",
            w.offer
        );
        let low = w.logs.to_lowercase();
        assert!(!low.contains("synth-watch-room"), "{}", w.logs);
        assert!(
            !low.contains("w."),
            "観戦用のルームの名らしい文字が本ログに出た"
        );
        assert!(w.logs.contains("観戦者のルーム"), "{}", w.logs);
    }

    #[test]
    #[ignore = "見張りのスレッド・偽サーバー・本物の UDP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn a_menu_spectator_follows_the_room_hosts_match_through_the_spectate_room() {
        let w = watch_through_rooms(false, 420, 40);
        assert_watched3(&w, 420);
        assert_eq!(
            w.counts[Stat::WrongRole],
            0,
            "配る側が先にいたのに役が逆になった"
        );
    }

    #[test]
    #[ignore = "見張りのスレッド・偽サーバー・本物の UDP（loopback）で実時間に回す（観戦者の入り直しの 12 秒を含む。40 秒前後）。全件の回（build.bat）で --ignored で走る"]
    fn a_menu_spectator_that_arrives_first_waits_twelve_seconds_and_joins_mid_match() {
        let w = watch_through_rooms(true, 1500, 70);
        assert_watched3(&w, 1500);
        assert_eq!(
            (w.counts[Stat::WrongRole], w.counts[Stat::FailFull]),
            (0, 1),
            "配る側がいない観戦用のルームは host の役でなく 409 で断る: {:?}",
            w.counts
        );
        assert!(
            w.seen
                .contains(&(CodeState::SpectateWaiting, Event::RoomWaiting)),
            "配る側を待つ状態が出ていない: {:?}",
            w.seen
        );
    }

    #[test]
    #[ignore = "見張りのスレッド・偽サーバー・本物の UDP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn a_spectator_picks_a_random_match_from_the_list_and_follows_the_hosts_match() {
        spectate_a_listed_match(HostBy::NonceA);
    }

    /// 待ち列に後から入ったnonceの小さい側がホストになる。
    #[test]
    #[ignore = "見張りのスレッド・偽サーバー・本物の UDP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn a_spectator_follows_a_listed_match_whose_host_joined_the_queue_later() {
        spectate_a_listed_match(HostBy::UplinkB);
    }

    fn spectate_a_listed_match(by: HostBy) {
        let w = watch_through(false, true, by, 420, 40);
        assert_watched3(&w, 420);
        assert_eq!(
            w.counts[Stat::WrongRole],
            0,
            "配る側が先にいたのに役が逆になった"
        );
        let row = w.picked.expect("一覧から行を選んでいない");
        let mut names = [row.p1.as_str(), row.p2.as_str()];
        names.sort_unstable();
        assert_eq!(names, ["alice", "bob"], "一覧の行の名前: {row:?}");
        assert_eq!(w.assigned.len(), 1, "組は 1 つ: {:?}", w.assigned);
        let q = RoomName::parse_server_rules(&w.assigned[0]).unwrap();
        assert_eq!(
            row.room_name(),
            Some(q.spectate_of()),
            "一覧の行から戻した観戦用のルーム名が、ホストの導く名と違う"
        );
        assert!(!row.is_full());
        // 観戦者が入ったことが一覧に届いた。
        assert!(
            w.max_listed_watchers >= 1,
            "観戦者が入っても一覧の観戦者の数が増えない: {}",
            w.max_listed_watchers
        );
        // 割り当てのルーム名・観戦用のルーム名は本ログに出ない。
        let low = w.logs.to_lowercase();
        assert!(!low.contains(&w.assigned[0]), "{}", w.logs);
        assert!(!low.contains(&w.assigned[0][2..]), "{}", w.logs);
        assert!(!low.contains(q.spectate_of().as_str()), "{}", w.logs);
    }

    /// ルームサーバーのない設定（オフラインのLANの会場など）でも、接続コードで対戦する2台を観戦コードだけで観戦できる。
    /// 接続した後に両者が観戦コードのコピーを頼み、ホストだけが書く。
    /// 観戦者（偽のゲームと本物の`WatchPlay`）はそのコードでホストへ接続し、最初のキャラ選択から最後まで対戦した2台と同じ入力の列を受ける。
    #[test]
    #[ignore = "見張りのスレッド・本物の UDP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn a_spectator_follows_a_code_match_with_only_the_hosts_watch_code() {
        use crate::netplay::fake::{FRAME_US, FakeGame};
        use crate::netplay::{self, CheckSource, Phase, WAIT_BUDGET_US};
        use crate::spectate_join::{JoinKit, JoinSource, Publisher};
        use crate::spectate_watch::{WATCH_MARGIN_FRAMES, WatchConfig, WatchPlay, WatchSlot};
        use higanr_core::wire::ByeReason;

        let _j = crate::spectate_join::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::spectate_join::tests::reset_globals();
        let mk = |name: &str, extra: &str| {
            crate::net_config::from_text(&format!(
                "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = game\nclipboard = file\nname = {name}\ndelay = 3\n{extra}"
            ))
            .unwrap()
            .unwrap()
        };
        let (sa, sb) = (
            mk("alice", "[spectate]\nenable = 1\n"),
            mk("bob", "[spectate]\nenable = 1\n"),
        );
        let sv = mk("viewer", "");
        let cfg = netplay::Config {
            check: CheckSource::InputDigest,
            wait_budget_us: WAIT_BUDGET_US,
            host_pick: even_uplinks(),
            ..netplay::Config::default()
        };
        let (link_a, link_b, link_w) = (
            Arc::new(UiLink::new()),
            Arc::new(UiLink::new()),
            Arc::new(UiLink::new()),
        );
        let (clip_a, clip_b) = (FakeClipboard::default(), FakeClipboard::default());
        let open = |s: &NetSettings, nonce: u64, link: &Arc<UiLink>, clip: &FakeClipboard| {
            open_set(
                s,
                cfg,
                nonce,
                T,
                quiet_notify,
                ModeCtx::none(),
                GameUi {
                    link: Arc::clone(link),
                    clip: Box::new(clip.clone()),
                    room: None,
                    ini_path: None,
                    spent: Vec::new(),
                    lan: None,
                    spectate_clip: None,
                },
            )
            .expect("ネットワークの組を開けない")
        };
        let mut oa = open(&sa, 0xF000, &link_a, &clip_a);
        let mut ob = open(&sb, 0x0F00, &link_b, &clip_b);
        let wait_write = |clip: &FakeClipboard, n: usize| {
            let t0 = Instant::now();
            while clip.writes().len() < n {
                assert!(
                    t0.elapsed() < Duration::from_secs(5),
                    "クリップボードへ書かれない"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            clip.writes()[n - 1].clone()
        };
        // 接続コードの往復（ルームサーバーは使わない）。
        link_a.send(Cmd::Create);
        let offer = wait_write(&clip_a, 1);
        clip_b.set(&offer);
        link_b.send(Cmd::Paste);
        let reply = wait_write(&clip_b, 1);
        clip_a.set(&reply);
        link_a.send(Cmd::Paste);

        let (mut wnet, wrecv) = net_udp::open_for_code(sv.bind.fixed().unwrap()).unwrap();
        let viewer_addr = wnet.local_addr().unwrap();
        let slot = Arc::new(WatchSlot::new());
        let mut wp = WatchPlay::new(
            Arc::clone(&slot),
            WatchConfig {
                wait_budget_us: WAIT_BUDGET_US,
                margin_frames: WATCH_MARGIN_FRAMES,
                require_net_selection: false,
                ff_fps: higanr_core::spectate_pace::FF_FPS_DEFAULT,
            },
        );
        let glyphs = ui_glyphs();
        let mut publisher = Publisher::new(
            Arc::clone(&link_w),
            sanitize_room("", |c| glyphs.binary_search(&c).is_ok()),
            net_udp::now_unix() as u32,
        );
        publisher.publish(CodeState::SpectateJoining, Event::None);
        let mut kit_parts = Some((slot, publisher));

        const FRAMES: u32 = 420;
        let mut ga = FakeGame::new(0xA, FRAMES, 1, 1);
        let mut gb = FakeGame::new(0xB, FRAMES, 1, 1);
        let mut gw = FakeGame::new(0xC, FRAMES, 1, 1);
        for g in [&mut ga, &mut gb, &mut gw] {
            g.menu_before_decide = 20;
        }
        let (mut closed_a, mut closed_b) = (false, false);
        let mut asked = false;
        let mut join_shared = None;
        let mut watch_code = String::new();
        let mut seen: Vec<(CodeState, Event)> = Vec::new();
        let mut name_when_linking = String::new();
        let mut after_end = 0u32;
        let t0 = Instant::now();
        let mut next = t0;
        loop {
            ga.do_frame(&mut oa.np, &mut oa.net);
            if ga.done && !closed_a {
                oa.np.close(ByeReason::Finished);
                closed_a = true;
            }
            gb.do_frame(&mut ob.np, &mut ob.net);
            if gb.done && !closed_b {
                ob.np.close(ByeReason::Finished);
                closed_b = true;
            }
            // 監視のスレッドはゲーム側より遅れて接続を知り、それより前の頼みは断って捨てる。
            if !asked
                && [&oa.watch, &ob.watch]
                    .iter()
                    .all(|w| w.notes().iter().any(|n| n.contains("接続しました")))
            {
                link_a.send(Cmd::CopySpectateCode);
                link_b.send(Cmd::CopySpectateCode);
                asked = true;
            }
            if asked && join_shared.is_none() && clip_a.writes().len() >= 2 {
                watch_code = clip_a.writes()[1].clone();
                let (slot, publisher) = kit_parts.take().unwrap();
                join_shared = Some(
                    crate::spectate_join::spawn(JoinKit {
                        source: JoinSource::Code(Ok(Some(format!("\u{FEFF}{watch_code}\r\n")))),
                        reader: crate::spectate_watch_code::Reader::new(&sv, 0x77),
                        reply_name: higanr_core::handshake::Name::new("viewer"),
                        own: Candidates::from_addrs(&[viewer_addr]).unwrap(),
                        slot,
                        publisher,
                    })
                    .unwrap(),
                );
            }
            if join_shared.is_some() {
                gw.do_frame(&mut wp, &mut wnet);
            }
            if let Some(n) = link_w.note()
                && seen.last() != Some(&(n.state, n.event))
            {
                seen.push((n.state, n.event));
                if n.state == CodeState::SpectateLinking && name_when_linking.is_empty() {
                    name_when_linking = n
                        .name
                        .iter()
                        .take_while(|&&u| u != 0)
                        .map(|&u| char::from_u32(u32::from(u)).unwrap_or('?'))
                        .collect();
                }
            }
            if wp.phase() == Phase::Ended && crate::spectate_join::finished() {
                after_end += 1;
                if after_end > 30 {
                    break;
                }
            }
            assert!(
                t0.elapsed() < Duration::from_secs(40),
                "終わらない: A {:?} / 観戦者 {:?} {:?} {:?}\nseen {seen:?}\nA: {:?}\nB: {:?}\n{}",
                oa.np.phase(),
                wp.phase(),
                wp.end(),
                wp.stats(),
                oa.watch.notes(),
                ob.watch.notes(),
                crate::spectate_join::stats_text()
            );
            next += Duration::from_micros(FRAME_US);
            if let Some(d) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
        }
        let counts = join_shared.as_ref().unwrap().counts();
        let join_line = crate::spectate_join::stats_text();
        crate::spectate_join::stop_and_join();
        drop(wnet);
        let _ = wrecv.stop();

        // 対戦と観戦の列: 観戦者はホストの最初のキャラ選択から最後まで、対戦する側と同じ列を受けた。
        assert_eq!(
            ga.recs.len(),
            FRAMES as usize,
            "ホストの試合が最後まで進まない"
        );
        assert_eq!(ga.recs, gb.recs, "対戦者の列が食い違う");
        assert_eq!(
            gw.recs,
            ga.recs,
            "観戦者の列がホストの列と一致しない（観戦者 {} 行・ホスト {} 行）",
            gw.recs.len(),
            ga.recs.len()
        );
        assert_eq!(
            wp.end(),
            Some(crate::spectate_watch::WatchEnd::HostEnded(
                ByeReason::Finished
            )),
            "{:?}",
            wp.stats()
        );
        // ホスト（A）だけが観戦コードを書いた。ゲスト（B）は「ホストの画面で」のイベントだけで、クリップボードは返答コードのまま。
        let spec = code::read_spectate(&watch_code, net_udp::now_unix()).expect("観戦コード");
        assert_eq!(spec.code.name.as_str(), "alice");
        assert_eq!(
            clip_a.writes().len(),
            2,
            "ホストが観戦コードを 2 回以上書いた"
        );
        assert_eq!(
            clip_b.writes(),
            vec![reply.clone()],
            "ゲストがクリップボードを書き換えた"
        );
        assert_eq!(
            link_a.note().map(|n| n.event),
            Some(Event::SpectateCodeCopied)
        );
        assert_eq!(
            link_b.note().map(|n| n.event),
            Some(Event::SpectateCodeHostOnly)
        );
        // 観戦者の状態の変わり目（ルームの段階を通らない）と、左上の行の材料のホストの名前。
        let idx = |want: (CodeState, Event)| seen.iter().position(|s| *s == want);
        let linking = idx((CodeState::SpectateLinking, Event::SpectatePeer));
        let watching = idx((CodeState::SpectateIdle, Event::None));
        let ended = idx((CodeState::Idle, Event::SpectateEnded));
        assert!(
            matches!((linking, watching, ended), (Some(a), Some(b), Some(c)) if a < b && b < c),
            "状態の変わり目の順が違う: {seen:?}"
        );
        assert!(
            !seen.iter().any(|(_, e)| *e == Event::RoomJoining),
            "観戦コードの経路がルームへ入ろうとした: {seen:?}"
        );
        assert_eq!(name_when_linking, "alice");
        assert_eq!(
            (
                counts[Stat::ByCode],
                counts[Stat::CodesReceived],
                counts[Stat::RepliesSent],
                counts[Stat::Entered],
                counts[Stat::Linked],
                counts[Stat::Ended]
            ),
            (1, 1, 0, 0, 1, 1),
            "{counts:?}"
        );
        // ホストはルームへ入らず、穴もあけず、観戦者のJOINを受けた。
        let snap = oa.recv.spectate_snapshot().expect("ホストの観戦の集計");
        assert_eq!(
            (
                snap.offer.entered,
                snap.offer.punch_requested,
                snap.punch.sent
            ),
            (0, 0, 0),
            "{:?}",
            snap.offer
        );
        assert!(snap.host.joined >= 1, "{snap:?}");
        // 観戦コードの文字は本ログに出ない。
        let logs = format!(
            "{}\n{}\n{join_line}",
            oa.watch.notes().join("\n"),
            ob.watch.notes().join("\n")
        );
        assert!(!logs.contains(&watch_code[..40]), "{logs}");
        assert!(
            logs.contains("観戦コードをクリップボードへコピーしました"),
            "{logs}"
        );
        assert!(logs.contains("このマッチのゲストです"), "{logs}");
        assert!(
            join_line.contains("観戦コードでホストへ直に接続する"),
            "{join_line}"
        );
        for o in [oa, ob] {
            let mark = UiLink::new().order_mark();
            let Opened {
                np,
                net,
                mut watch,
                recv,
                ..
            } = o;
            close_parts(np, net, &mut watch, recv, &UiLink::new(), mark);
        }
        crate::spectate_join::tests::reset_globals();
    }

    #[test]
    #[ignore = "見張りのスレッド・偽サーバー・本物の UDP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn two_random_match_players_with_spectate_disabled_never_touch_the_list() {
        let srv = FakeServer::start();
        let (logs, _, _, listed) = play_two_games(&srv, "", Cmd::Random, Cmd::Random);
        assert!(
            listed.is_empty(),
            "観戦を使わない設定のホストが載った: {listed:?}"
        );
        let paths = srv.seen.paths.lock().unwrap().clone();
        assert!(
            paths.iter().all(|p| !p.starts_with("/v0/watch/")),
            "一覧のエンドポイントへ触った: {paths:?}"
        );
        assert_eq!(
            srv.seen
                .watch_post_upgrades
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
        assert!(!logs.contains("一覧に載せる"), "{logs}");
    }

    #[test]
    #[ignore = "見張りのスレッド・偽サーバー・本物の UDP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
    fn a_random_match_host_does_not_list_when_only_the_guest_disables_spectate() {
        let srv = FakeServer::start();
        // ホストのAだけが観戦を許可する。ゲストが許可していないことはHELLOで伝わるのでホストは一覧に載せず受付も始めない。
        let (logs, _, _, listed) = play_two_games_with(
            &srv,
            HostBy::NonceA,
            "[spectate]\nenable = 1\n",
            "[spectate]\nenable = 0\n",
            Cmd::Random,
            Cmd::Random,
        );
        // 載らなかった理由がホストの判断かどうかを見る。判断まで進まずに載らなかったのなら検査にならない。
        assert!(
            logs.contains("このマッチは観戦を受け付けていません"),
            "{logs}"
        );
        assert!(listed.is_empty(), "ゲストが断ったのに載った: {listed:?}");
        let paths = srv.seen.paths.lock().unwrap().clone();
        assert!(
            paths.iter().all(|p| !p.starts_with("/v0/watch/")),
            "一覧のエンドポイントへ触った: {paths:?}"
        );
        assert_eq!(
            srv.seen
                .watch_post_upgrades
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
        assert!(!logs.contains("観戦の受付を作りました"), "{logs}");
    }
}
