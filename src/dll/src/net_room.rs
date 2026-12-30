//! ルームサーバーとのWebSocketの接続。
//! 何をいつ送るか・届いた文の意味・期限の判断はcoreのステートマシン（`room.rs`など）がする。ここは通信とスレッドの受け渡しだけをする。
//!
//! 接続の種類。どれも[`Conn`]で、動かすステートマシンだけが違う:
//! - `RoomConn`: ルームに入って接続コードを渡し合う
//! - `QueueConn`: ランダム対戦の待ち列に入る
//! - `HostListConn`: 試合中の対戦を一覧に載せる
//! - `ViewListConn`: ランダム対戦の一覧を見る
//! - `LobbyConn`: ルーム名ごとの一覧を見る。待機中の1件として載ることもできる
//!
//! 1つの接続で動くスレッド:
//! - 受信スレッド（`higanr-room`）: 接続・Upgrade・受信をし、届いたものをchannelに積む。名前解決から受信待ちまでブロックする処理は全部ここでする
//! - 呼び出し側のスレッド（`net_code_game`の監視のスレッドや観戦・一覧のスレッド）: [`Conn::poll`]を繰り返し呼ぶ。channelから取り出してステートマシンに渡し、返ってきた文を送る。ブロックしない
//! - 閉じるスレッド（`higanr-room-close`）: 終わるときに1本だけ作り`WinHttpWebSocketClose`を呼ぶ。止まっている受信はそれですぐ戻る（12017）。この関数は相手が閉じ返すまで最大[`CLOSE_WAIT_MS`]ブロックするので呼び出し側では呼ばない
//!
//! 受信を止めるために別のスレッドからハンドルを閉じる方法は使わない。理由は`room_win.rs`にある。
//! ゲームのスレッドからは何も呼ばない。メモリの確保とブロッキングI/Oがあるため。
//! 対戦のルームの接続は試合中も残るが、送るのは30秒ごとのpingだけ。対戦のパケットとは別の接続なので対戦の遅延は増えない。
#![forbid(unsafe_code)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock, TryLockError};
use std::thread::JoinHandle;
#[cfg(test)]
use std::time::Duration;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use higanr_core::lobby::{LOBBY_LIST_MAX_BYTES, LobbyClient, LobbyEvent, LobbyPosting, lobby_path};
use higanr_core::room::{
    Action, CLIENT_ID_BYTES, Event, MESSAGE_MAX_BYTES, Now, Role, RoomClient, RoomName, SeatTicket,
    State, SubmitError,
};
use higanr_core::room_queue::{QueueClient, QueueEvent, random_path};
use higanr_core::watch_list::WatchName;
use higanr_core::watch_list::{
    HostClient, HostEvent, Posting, ViewClient, ViewEvent, WATCH_LIST_MAX_BYTES, watch_post_path,
    watch_view_path,
};

use crate::net_config::CodeSide;
use crate::net_win::os_random;
use crate::room_win::{Endpoint, OpenError, Proxy, Received, Step, Timeouts, WebSocket};

/// Upgradeまでの各段階（名前解決・TCPの接続・送信・応答の先頭）を待つ上限。
/// coreの`ROOM_GREETING_TIMEOUT_MS`と同じ10秒。人がメニューの前で待てる長さにした。
pub const OPEN_TIMEOUT_MS: u32 = 10_000;

// Upgradeの後の受信には上限を付けられない。`WINHTTP_OPTION_RECEIVE_TIMEOUT`はWebSocketの受信には効かない（検査`winhttp_facts_receive_timeout_*`）。
// 接続が生きているかどうかはcoreがping / pongで調べる（`room::PONG_TIMEOUT_MS`）。
// 終わるときは閉じるスレッドの`close`が受信を止める。

/// 閉じるときに相手の閉じ返しを待つ上限（`WINHTTP_OPTION_WEB_SOCKET_CLOSE_TIMEOUT`。単位は測定でmsと分かった）。
/// この間ブロックしうるのは閉じるスレッドと受信スレッドだけ。閉じ返しはサーバーとの1往復で届くので2秒で足りる。
pub const CLOSE_WAIT_MS: u32 = 2_000;

/// こちらから閉じるときの番号（RFC 6455の1000 = 正常に終えた）。取りやめや失敗で閉じるときも同じ。
const CLOSE_NORMAL: u16 = 1000;

pub fn product_timeouts() -> Timeouts {
    Timeouts {
        resolve_ms: OPEN_TIMEOUT_MS,
        connect_ms: OPEN_TIMEOUT_MS,
        send_ms: OPEN_TIMEOUT_MS,
        response_ms: OPEN_TIMEOUT_MS,
        close_wait_ms: CLOSE_WAIT_MS,
    }
}

/// 入室のURLに付ける乱数（クエリの`cid`）。起動ごとに1回だけ作る。
/// 接続が切れて入り直すときも同じ値を送る。サーバーは同じ人だと分かるので、残っている前の接続を閉じて3人目に数えない。
/// 乱数を作れなければNoneを返す。サーバーは`cid`のない接続も受け付ける。
fn client_id() -> Option<[u8; CLIENT_ID_BYTES]> {
    static ID: OnceLock<Option<[u8; CLIENT_ID_BYTES]>> = OnceLock::new();
    *ID.get_or_init(|| {
        let mut b = [0u8; CLIENT_ID_BYTES];
        os_random(&mut b).then_some(b)
    })
}

pub fn code_side(role: Role) -> CodeSide {
    match role {
        Role::Offer => CodeSide::Offer,
        Role::Answer => CodeSide::Answer,
    }
}

// ---------------- サーバーのホスト名（設定の値） ----------------

/// 接続先のサーバー。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base {
    pub secure: bool,
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseError {
    /// `ws://`か`wss://`で始まらない。
    Scheme,
    /// ホスト名が空か、英数字・`-`・`.`以外の文字がある。IPv6の`[...]`も使えない。
    Host,
    /// ポート番号が数でない・0・65535を越える。
    Port,
    /// パス・クエリ・フラグメントが付いている（パスはルーム名から作る）。末尾の`/`だけは許す。
    Path,
}

impl Base {
    /// `ws://ホスト名[:ポート番号][/]`か`wss://ホスト名[:ポート番号][/]`を読む。ポート番号がなければ80か443にする。`ws`と`wss`の大文字小文字は区別しない。
    pub fn parse(s: &str) -> Result<Base, BaseError> {
        let lower = s.get(..6).map(str::to_ascii_lowercase);
        let (secure, rest) = if lower.as_deref() == Some("wss://") {
            (true, s.get(6..).unwrap_or(""))
        } else if lower.as_deref().and_then(|l| l.get(..5)) == Some("ws://") {
            (false, s.get(5..).unwrap_or(""))
        } else {
            return Err(BaseError::Scheme);
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if rest.contains(['/', '?', '#']) {
            return Err(BaseError::Path);
        }
        let (host, port) = match rest.rsplit_once(':') {
            Some((h, p)) => {
                if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(BaseError::Port);
                }
                let n: u16 = p.parse().map_err(|_| BaseError::Port)?;
                if n == 0 {
                    return Err(BaseError::Port);
                }
                (h, n)
            }
            None => (rest, if secure { 443 } else { 80 }),
        };
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        {
            return Err(BaseError::Host);
        }
        Ok(Base {
            secure,
            host: host.to_owned(),
            port,
        })
    }

    fn endpoint(&self, path: String) -> Endpoint {
        Endpoint {
            secure: self.secure,
            host: self.host.clone(),
            port: self.port,
            path,
        }
    }
}

// ---------------- 受信スレッドと呼び出し側のスレッドの受け渡し ----------------

/// 受信スレッドが呼び出し側のスレッドへ渡すもの。
#[derive(Debug)]
enum Incoming {
    /// 101を受けた。WebSocketは先に`Shared::ws`へ入れてある。
    Upgraded,
    /// 101でない応答。
    Refused {
        status: u16,
        body: String,
    },
    /// 接続できなかった。`step`は失敗したWinHTTPの段階、`code`はエラー番号。
    OpenFailed {
        step: Step,
        code: u32,
    },
    Text(String),
    /// バイナリの文。サーバーは送らない。
    Binary,
    /// 相手が閉じた。値は閉じる番号で、番号が付いていなければ1005。
    Closed(u16),
    /// 受信に失敗した。値はWinHTTPのエラー番号。
    RecvError(u32),
}

/// 3つのスレッドで共有する状態。
struct Shared {
    ws: Mutex<Option<Arc<WebSocket>>>,
    /// `send_text`と`close`を同時に呼ばないためのロック。WinHTTPのWebSocketで同時に呼べるのは送信1本と受信1本までなため。
    /// 呼び出し側のスレッドは`try_lock`で取る。取れなければ閉じている途中なので送らない。
    send_lock: Mutex<()>,
    /// `close`を呼んだかどうか。受信スレッド（相手のcloseに答えるとき）と閉じるスレッドの両方が呼びうるので先の1回だけにする。
    closing: AtomicBool,
    /// 呼び出し側のスレッドがこの接続を終えたかどうか。Upgradeの前に終えたときは受信スレッドがこれを見て接続した直後に閉じる。
    ended: AtomicBool,
}

impl Shared {
    /// `close`を1回だけ呼ぶ。最大[`CLOSE_WAIT_MS`]ブロックするので受信スレッドと閉じるスレッド以外では呼ばない。
    fn close_once(&self, ws: &WebSocket) {
        if self.closing.swap(true, Ordering::AcqRel) {
            return;
        }
        let _g = self.send_lock.lock().unwrap_or_else(|p| p.into_inner());
        let _ = ws.close(CLOSE_NORMAL);
    }
}

/// closeの待ち時間の上限を設定できなかったこと（Wineなど）を本ログへ書く。書くのは起動ごとに1回だけ。
fn log_close_timeout_once(code: u32) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::AcqRel) {
        crate::main_log::push(format!(
            "ルームサーバーとの通信: WebSocket の close の待ちの上限が設定できませんでした（{code}）。既定の長さで続けます。"
        ));
    }
}

/// 受信スレッドの本体。接続してから切れるまで戻らない。`max`は受ける1通の上限（バイト）。
fn recv_main(
    ep: Endpoint,
    proxy: Proxy,
    t: Timeouts,
    shared: Arc<Shared>,
    tx: Sender<Incoming>,
    max: usize,
) {
    // 101でない応答の本文は上限より1バイト多く読む。coreはそれを見て長すぎる本文だと分かり、サーバーのJSONとして扱わない。
    let ws = match WebSocket::open(&ep, proxy, t, MESSAGE_MAX_BYTES + 1) {
        Ok(ws) => Arc::new(ws),
        Err(OpenError::Refused { status, body }) => {
            let _ = tx.send(Incoming::Refused { status, body });
            return;
        }
        Err(OpenError::Transport { step, code }) => {
            let _ = tx.send(Incoming::OpenFailed { step, code });
            return;
        }
    };
    if let Some(code) = ws.close_timeout_error() {
        log_close_timeout_once(code);
    }
    *shared.ws.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&ws));
    // 接続の途中で取りやめられていたか、呼び出し側がもういなければ閉じて終わる。
    if shared.ended.load(Ordering::Acquire) || tx.send(Incoming::Upgraded).is_err() {
        shared.close_once(&ws);
        return;
    }
    loop {
        match ws.receive(max) {
            Ok(Received::Text(text)) => {
                if tx.send(Incoming::Text(text)).is_err() {
                    shared.close_once(&ws);
                    return;
                }
            }
            Ok(Received::Binary) => {
                let _ = tx.send(Incoming::Binary);
            }
            Ok(Received::Close) => {
                let _ = tx.send(Incoming::Closed(ws.close_status()));
                // 相手のcloseに閉じ返す。こちらが先に閉じていれば何も起きない。
                shared.close_once(&ws);
                return;
            }
            Err(code) => {
                let _ = tx.send(Incoming::RecvError(code));
                return;
            }
        }
    }
}

// ---------------- 呼び出し側が使う接続 ----------------

#[derive(Debug, Clone)]
pub struct RoomOptions {
    pub base: Base,
    pub proxy: Proxy,
    pub timeouts: Timeouts,
}

impl RoomOptions {
    pub fn product(base: Base) -> RoomOptions {
        RoomOptions {
            base,
            proxy: Proxy::Automatic,
            timeouts: product_timeouts(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitRefused {
    /// coreが断った。今はコードを渡せない状態か、使えない文字がある。状態は変わらない。
    Core(SubmitError),
    /// 送れなかった（接続が切れた・閉じている途中）。失敗のイベントは次の`poll`で返る。
    NotSent,
}

/// 通信の失敗の記録。イベントだけでは分からない原因を呼び出し側がログや集計に出す。番号はWinHTTPのエラー番号。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportNote {
    OpenFailed { step: Step, code: u32 },
    RecvError(u32),
    SendError(u32),
    Binary,
}

/// [`Conn`]が動かす手順のステートマシン。coreの`RoomClient`などが実装する。`on_…`と`poll`は送る文と起きたイベントを[`Action`]で返す。
pub trait Machine {
    type Event;
    fn on_upgraded(&mut self, now: Now) -> Vec<Action<Self::Event>>;
    fn on_http_refused(&mut self, status: u16, body: &str) -> Vec<Action<Self::Event>>;
    fn on_transport_failed(&mut self) -> Vec<Action<Self::Event>>;
    fn on_close(&mut self, code: u16) -> Vec<Action<Self::Event>>;
    fn on_text(&mut self, now: Now, text: &str) -> Vec<Action<Self::Event>>;
    fn poll(&mut self, now: Now) -> Vec<Action<Self::Event>>;
    fn is_finished(&self) -> bool;
    #[cfg(test)]
    fn next_wake(&self) -> Option<u64>;
    /// 受ける1通の上限（バイト）。一覧の文はルームの文より大きいので一覧の接続では上げる。
    fn message_max(&self) -> usize {
        MESSAGE_MAX_BYTES
    }
}

/// [`Machine`]の実装を作る。どの関数もcoreの同じ名前の関数を呼ぶだけ。
macro_rules! machine {
    ($client:ty, $event:ty $(, message_max = $max:expr)?) => {
        impl Machine for $client {
            type Event = $event;
            fn on_upgraded(&mut self, now: Now) -> Vec<Action<$event>> {
                <$client>::on_upgraded(self, now)
            }
            fn on_http_refused(&mut self, status: u16, body: &str) -> Vec<Action<$event>> {
                <$client>::on_http_refused(self, status, body)
            }
            fn on_transport_failed(&mut self) -> Vec<Action<$event>> {
                <$client>::on_transport_failed(self)
            }
            fn on_close(&mut self, code: u16) -> Vec<Action<$event>> {
                <$client>::on_close(self, code)
            }
            fn on_text(&mut self, now: Now, text: &str) -> Vec<Action<$event>> {
                <$client>::on_text(self, now, text)
            }
            fn poll(&mut self, now: Now) -> Vec<Action<$event>> {
                <$client>::poll(self, now)
            }
            fn is_finished(&self) -> bool {
                <$client>::is_finished(self)
            }
            #[cfg(test)]
            fn next_wake(&self) -> Option<u64> {
                <$client>::next_wake(self)
            }
            $(fn message_max(&self) -> usize {
                let max: fn(&$client) -> usize = $max;
                max(self)
            })?
        }
    };
}

machine!(RoomClient, Event);
machine!(QueueClient, QueueEvent);
machine!(HostClient, HostEvent, message_max = HostClient::message_max);
machine!(
    LobbyClient,
    LobbyEvent,
    message_max = |_| LOBBY_LIST_MAX_BYTES
);
machine!(
    ViewClient,
    ViewEvent,
    message_max = |_| WATCH_LIST_MAX_BYTES
);

/// ルームサーバーとの1つの接続。作ると接続を始め、手順が終わると閉じる。
/// 呼び出し側はpingの間隔や期限より短い間隔で[`Conn::poll`]を呼ぶ。
/// 手放すと閉じ始める（`Drop`）。閉じ終わるのは待たない。
pub struct Conn<M: Machine> {
    client: M,
    rx: Receiver<Incoming>,
    shared: Arc<Shared>,
    ws: Option<Arc<WebSocket>>,
    recv: Option<JoinHandle<()>>,
    closer: Option<JoinHandle<()>>,
    t0: Instant,
    cancelled: bool,
    notes: Vec<TransportNote>,
    /// `poll`の外で送信に失敗したときのイベント。次の`poll`の最初に返す。
    pending: Vec<M::Event>,
    /// 検査用。trueにするとその後の送信は全部失敗する。
    #[cfg(test)]
    fail_sends: bool,
}

/// ルームの接続。
pub type RoomConn = Conn<RoomClient>;
/// ランダム対戦の待ち列の接続。
pub type QueueConn = Conn<QueueClient>;
/// 試合中の対戦を一覧に載せる接続。対戦のホストが載せている間ずっと持つ。
pub type HostListConn = Conn<HostClient>;
/// ランダム対戦の一覧を見る接続。観戦者が一覧の画面を開いている間だけ持つ。
pub type ViewListConn = Conn<ViewClient>;
/// ルーム名ごとの一覧の接続。一覧の画面を開いている間持つ。`create`で待機中の1件として載ったら載せている間持つ。
pub type LobbyConn = Conn<LobbyClient>;

impl Conn<RoomClient> {
    /// ルームへの接続を始める。接続は待たずに戻る。受信スレッドを作れなければエラーの文を返す。
    /// 対戦のルームでは成立した後も接続を残す（[`State::Holding`]）。残している間サーバーはルーム名を使用中にする。
    pub fn start(opts: &RoomOptions, room: &RoomName) -> Result<RoomConn, String> {
        let path = match client_id() {
            Some(id) => room.path_with_client(&id),
            None => room.path(),
        };
        Conn::start_at(opts, path, RoomClient::for_room(room))
    }

    /// 観戦用のルームにhostとして入る。観戦者へ配信する側と、観戦を断る側が使う。
    /// サーバーがhostにするのは、このルームの期限内のチケットを持つ接続だけ。チケットは対戦が成立したときに2人へ渡される。
    /// 元のルーム名はサーバーへ送らない。
    pub fn start_as_host(
        opts: &RoomOptions,
        room: &RoomName,
        ticket: &SeatTicket,
    ) -> Result<RoomConn, String> {
        let id = client_id();
        Conn::start_at(
            opts,
            room.path_with_ticket(id.as_ref(), ticket),
            RoomClient::new(),
        )
    }

    /// 対戦の成立で受け取ったチケット。成立する前と、サーバーがチケットを発行しないとき（古いサーバー・鍵を設定していないサーバー）はNone。
    pub fn ticket(&self) -> Option<SeatTicket> {
        self.client.ticket()
    }

    /// 自分のコードを相手へ送る。始める側は`Joined`の後、返す側は`PeerCode`の後に呼ぶ。
    /// `Ok`はWebSocketへ渡し終えたという意味。返す側はすぐに相手への接続を始めてよい。サーバーが1000で閉じるのを待たない。
    pub fn submit_code(&mut self, code: &str) -> Result<(), SubmitRefused> {
        if self.cancelled {
            return Err(SubmitRefused::NotSent);
        }
        let acts = self.client.submit_code(code).map_err(SubmitRefused::Core)?;
        self.send_acts(acts)
    }

    /// 観戦を断る。観戦用のルームのhostが`Joined`の後に`offer`の代わりに送る。その後もルームの期限まで残る。
    pub fn refuse(&mut self) -> Result<(), SubmitRefused> {
        if self.cancelled {
            return Err(SubmitRefused::NotSent);
        }
        let acts = self.client.refuse().map_err(SubmitRefused::Core)?;
        self.send_acts(acts)
    }

    fn send_acts(&mut self, acts: Vec<Action>) -> Result<(), SubmitRefused> {
        let mut out = Vec::new();
        let sent = self.run(acts, &mut out);
        // 送信に失敗するとcoreはそこで終わり、後の`poll`では失敗のイベントを返さない。ここで取っておいて次の`poll`で返す。
        // 閉じている途中で送らなかったときは積むものがない。失敗は次の`poll`が閉じる番号から作る。
        self.pending.extend(out);
        if self.client.is_finished() {
            self.begin_close();
        }
        if sent {
            Ok(())
        } else {
            Err(SubmitRefused::NotSent)
        }
    }

    pub fn state(&self) -> State {
        self.client.state()
    }
}

impl Conn<QueueClient> {
    /// ランダム対戦の待ち列への接続を始める。接続は待たずに戻る。`build`は`update::wire_build()`。サーバーは同じ値の人どうしだけをペアにする。
    /// ペアになると[`QueueEvent::Paired`]でルーム名が届いて手順が終わる。呼び出し側はそのルーム名で[`RoomConn::start`]を呼ぶ。
    pub fn start_queue(opts: &RoomOptions, build: u32) -> Result<QueueConn, String> {
        let id = client_id();
        let path = random_path(build, id.as_ref());
        Conn::start_at(opts, path, QueueClient::new())
    }
}

impl Conn<HostClient> {
    /// ランダム対戦の一覧に試合を載せる接続を始める。接続は待たずに戻る。接続できたら`posting`を送り、載ったら`HostEvent::Listed`が返る。
    pub fn start_post(
        opts: &RoomOptions,
        build: u32,
        posting: Posting,
        watchers: u8,
    ) -> Result<HostListConn, String> {
        Conn::start_at(
            opts,
            watch_post_path(build),
            HostClient::new(posting, watchers),
        )
    }

    /// 観戦者の数が変わったことをサーバーへ送る。まだ載っていなければ載った直後に送る。送信の失敗は次の`poll`で返る。
    pub fn set_watchers(&mut self, n: u8) {
        if self.cancelled {
            return;
        }
        let acts = self.client.set_watchers(n);
        let mut out = Vec::new();
        self.run(acts, &mut out);
        self.pending.extend(out);
    }
}

impl Conn<HostClient> {
    /// ルーム名ごとの一覧に試合を載せる接続を始める。接続は待たずに戻る。`name`は利用者が打ったルーム名。
    pub fn start_lobby_post(
        opts: &RoomOptions,
        build: u32,
        name: &RoomName,
        posting: LobbyPosting,
        watchers: u8,
    ) -> Result<HostListConn, String> {
        Conn::start_at(
            opts,
            lobby_path(build, name),
            HostClient::new_lobby(posting, watchers),
        )
    }
}

impl Conn<LobbyClient> {
    /// ルーム名ごとの一覧を見る接続を始める。接続は待たずに戻る。一覧は`LobbyEvent::List`で届く。
    pub fn start_lobby(
        opts: &RoomOptions,
        build: u32,
        name: &RoomName,
    ) -> Result<LobbyConn, String> {
        Conn::start_at(opts, lobby_path(build, name), LobbyClient::new())
    }

    /// 待機中の1件として一覧に載せるようサーバーへ送る。最初の一覧が届く前は送らない。
    /// 戻り値: 送れたかどうか。送信の失敗のイベントは次の`poll`で返る。
    pub fn create(&mut self, name: &WatchName) -> bool {
        if self.cancelled {
            return false;
        }
        let now = self.now();
        let acts = self.client.create(now, name);
        if acts.is_empty() {
            return false;
        }
        let mut out = Vec::new();
        let sent = self.run(acts, &mut out);
        self.pending.extend(out);
        sent
    }
}

impl Conn<ViewClient> {
    /// ランダム対戦の一覧を見る接続を始める。接続は待たずに戻る。一覧は`ViewEvent::List`で届く。
    pub fn start_view(opts: &RoomOptions, build: u32) -> Result<ViewListConn, String> {
        Conn::start_at(opts, watch_view_path(build), ViewClient::new())
    }
}

impl<M: Machine> Conn<M> {
    fn start_at(opts: &RoomOptions, path: String, client: M) -> Result<Conn<M>, String> {
        let max = client.message_max();
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            ws: Mutex::new(None),
            send_lock: Mutex::new(()),
            closing: AtomicBool::new(false),
            ended: AtomicBool::new(false),
        });
        let ep = opts.base.endpoint(path);
        let (proxy, t) = (opts.proxy, opts.timeouts);
        let sh = Arc::clone(&shared);
        let recv = std::thread::Builder::new()
            .name("higanr-room".into())
            .spawn(move || {
                // パニックをスレッドの外へ出さない。スレッドが終わるとchannelが切れるので呼び出し側は接続が切れたとみなす。
                let _ = catch_unwind(AssertUnwindSafe(|| recv_main(ep, proxy, t, sh, tx, max)));
            })
            .map_err(|e| format!("ルームの受信スレッドの作成不能: {e}"))?;
        Ok(Conn {
            client,
            rx,
            shared,
            ws: None,
            recv: Some(recv),
            closer: None,
            t0: Instant::now(),
            cancelled: false,
            notes: Vec::new(),
            pending: Vec::new(),
            #[cfg(test)]
            fail_sends: false,
        })
    }

    /// 検査用。この後の送信を全部失敗させる。Upgradeの後にWinHTTPの送信がエラーを返した状態になる。
    #[cfg(test)]
    pub fn fail_sends_for_test(&mut self) {
        self.fail_sends = true;
    }

    pub fn now(&self) -> Now {
        Now {
            ms: u64::try_from(self.t0.elapsed().as_millis()).unwrap_or(u64::MAX),
            unix_secs: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        }
    }

    /// 届いたものをステートマシンに渡し、期限とpingを調べ、送る文を送る。起きたイベントを順に返す。ブロックしない。
    pub fn poll(&mut self) -> Vec<M::Event> {
        let now = self.now();
        self.poll_at(now)
    }

    pub fn poll_at(&mut self, now: Now) -> Vec<M::Event> {
        if self.cancelled {
            return Vec::new();
        }
        let mut out = std::mem::take(&mut self.pending);
        loop {
            let m = match self.rx.try_recv() {
                Ok(m) => m,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    // 受信スレッドが終わっている。閉じる番号や受信のエラーは先に渡してあるので、手順の途中のままなら接続が切れたとみなす。
                    let acts = self.client.on_transport_failed();
                    self.run(acts, &mut out);
                    break;
                }
            };
            let acts = match m {
                Incoming::Upgraded => {
                    self.ws = self
                        .shared
                        .ws
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone();
                    self.client.on_upgraded(now)
                }
                Incoming::Refused { status, body } => self.client.on_http_refused(status, &body),
                Incoming::OpenFailed { step, code } => {
                    self.notes.push(TransportNote::OpenFailed { step, code });
                    self.client.on_transport_failed()
                }
                Incoming::Text(text) => self.client.on_text(now, &text),
                Incoming::Binary => {
                    // サーバーはバイナリを送らない。来たら経路か相手がおかしいので切れたのと同じ扱いにする。
                    self.notes.push(TransportNote::Binary);
                    self.client.on_transport_failed()
                }
                // 番号のないclose（1005）もそのまま渡す。coreは知らない番号を「サーバーが応答しません」にする。
                Incoming::Closed(code) => self.client.on_close(code),
                Incoming::RecvError(code) => {
                    self.notes.push(TransportNote::RecvError(code));
                    self.client.on_transport_failed()
                }
            };
            self.run(acts, &mut out);
        }
        let acts = self.client.poll(now);
        self.run(acts, &mut out);
        if self.client.is_finished() {
            self.begin_close();
        }
        out
    }

    /// 利用者の操作で取りやめる。この後の`poll`は何も返さない。閉じ始めるだけで閉じ終わるのは待たない。
    pub fn cancel(&mut self) {
        self.cancelled = true;
        self.begin_close();
    }

    pub fn is_finished(&self) -> bool {
        self.cancelled || self.client.is_finished()
    }

    /// 次に`poll`を呼ぶ時刻（pingか期限）までの長さ。届いた文は早く渡したいのでこれより短い間隔で呼んでもよい。
    #[cfg(test)]
    fn next_poll_in(&self) -> Option<Duration> {
        let now = self.now().ms;
        self.client
            .next_wake()
            .map(|w| Duration::from_millis(w.saturating_sub(now)))
    }

    pub fn take_notes(&mut self) -> Vec<TransportNote> {
        std::mem::take(&mut self.notes)
    }

    /// 受信スレッドと閉じるスレッドが終わるのを`limit`まで待つ。戻り値: 両方終わったかどうか。
    #[cfg(test)]
    fn join_within(&mut self, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        for slot in [&mut self.recv, &mut self.closer] {
            if let Some(h) = slot.take() {
                while !h.is_finished() {
                    if Instant::now() >= until {
                        *slot = Some(h);
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                let _ = h.join();
            }
        }
        true
    }

    /// ステートマシンが返したことを順に実行する。イベントは`out`に積む。戻り値: 送る文を全部送れたかどうか。
    fn run(&mut self, acts: Vec<Action<M::Event>>, out: &mut Vec<M::Event>) -> bool {
        let mut all_sent = true;
        for a in acts {
            match a {
                Action::Notify(e) => out.push(e),
                Action::Send(text) => match self.send(&text) {
                    Sent::Yes => {}
                    // 相手が先に閉じている。受信スレッドは閉じる番号をchannelに積んでから閉じ返すので、番号はもう届いている。
                    // ここで「切れた」にすると期限切れや相手の退室の理由が消える。次の`poll`で番号から終える。
                    Sent::Closing => all_sent = false,
                    Sent::Failed => {
                        all_sent = false;
                        let more = self.client.on_transport_failed();
                        for m in more {
                            if let Action::Notify(e) = m {
                                out.push(e);
                            }
                        }
                    }
                },
            }
        }
        all_sent
    }

    fn send(&mut self, text: &str) -> Sent {
        #[cfg(test)]
        if self.fail_sends {
            return Sent::Failed;
        }
        let Some(ws) = self.ws.as_ref() else {
            return Sent::Failed;
        };
        // ロックを取れないのは受信スレッドか閉じるスレッドが閉じている途中のとき。待たずに送るのをやめる。
        let _g = match self.shared.send_lock.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return Sent::Closing,
        };
        if self.shared.closing.load(Ordering::Acquire) {
            return Sent::Closing;
        }
        match ws.send_text(text) {
            Ok(()) => Sent::Yes,
            Err(code) => {
                self.notes.push(TransportNote::SendError(code));
                Sent::Failed
            }
        }
    }

    /// 閉じ始める。2回目からは何もしない。Upgradeの前なら受信スレッドが接続した直後に閉じる。後なら閉じるスレッドを作る。
    fn begin_close(&mut self) {
        if self.shared.ended.swap(true, Ordering::AcqRel) {
            return;
        }
        let ws = self.ws.clone().or_else(|| {
            self.shared
                .ws
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        });
        let Some(ws) = ws else {
            return;
        };
        if self.shared.closing.load(Ordering::Acquire) {
            return;
        }
        let sh = Arc::clone(&self.shared);
        let w = Arc::clone(&ws);
        self.closer = std::thread::Builder::new()
            .name("higanr-room-close".into())
            .spawn(move || {
                // パニックをスレッドの外へ出さない。
                let _ = catch_unwind(AssertUnwindSafe(|| sh.close_once(&w)));
            })
            .ok();
        if self.closer.is_none()
            && let Ok(_g) = self.shared.send_lock.try_lock()
            && !self.shared.closing.swap(true, Ordering::AcqRel)
        {
            // スレッドを作れなければ`shutdown`を呼ぶ。これは待たない。サーバーが閉じ返せば受信スレッドも終わる。
            let _ = ws.shutdown(CLOSE_NORMAL);
        }
    }
}

enum Sent {
    Yes,
    /// 閉じている途中なので送らなかった。相手から閉じられたときは閉じる番号がchannelにある。
    Closing,
    /// 送れなかった（まだ接続していない・WinHTTPのエラー）。
    Failed,
}

impl<M: Machine> Drop for Conn<M> {
    fn drop(&mut self) {
        self.begin_close();
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! 検査用の偽のルームサーバー。`src/server/src/`の`index.ts`・`room.ts`・`random_queue.ts`・`watch_list.ts`・`lobby.ts`と同じ返答をする。
    //! `127.0.0.1`の空いているポートで受け、外へは接続しない。長さや期限の値は全部`tests/fixtures/room/rules.json`から読む。
    //!
    //! 本物と違う所:
    //! - 同じ`cid`の入り直しで前の接続を閉じない。検査は1つのプロセスから2人分を接続するので2人の`cid`が同じになる
    //! - 要求の回数をIPごとに分けず1つで数える。通す数は検査が`Knobs::limit`で決める
    //! - 期限と生存確認（ping）の古さはアラームでなく5 msごとに調べる
    //! - チケットのMACは本物のHMAC-SHA256でなくSHA-1を2回使った偽物。形と期限と「そのルームのチケットか」は本物と同じように調べる
    //! - ルームの文は`JSON.parse`を使わず、クライアントが送る4つの形（offer・answer・refuse・ping）と文字列で比べる。ほかの文は4400で閉じる
    //! - Durable Objectの休止と保存はない
    //!
    //! チケットの桁数・文字数・用途の文字列はcoreの`room`の定数を使う。その定数が`rules.json`と同じかどうかはcoreの検査が見る。
    //! サーバーの`"host"` / `"guest"`はRustでは`Side::Offer` / `Side::Answer`と呼ぶ。

    use std::collections::HashMap;
    use std::io::{self, Read, Write};
    use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    const RULES_JSON: &str = include_str!("../../../tests/fixtures/room/rules.json");

    /// WebSocketの握手で鍵の後ろに付ける決まった文字列（RFC 6455 §1.3）。
    const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

    fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub struct Rules {
        pub path_prefix: String,
        pub room_name_min: usize,
        pub room_name_max: usize,
        pub room_name_max_bytes: usize,
        pub room_name_controls: Vec<(u32, u32)>,
        pub room_name_bad_chars: String,
        pub room_name_bad_names: Vec<String>,
        pub code_min_chars: usize,
        pub code_max_chars: usize,
        pub code_chars: String,
        pub message_max_bytes: usize,
        pub room_ttl_ms: u64,
        pub answer_ttl_ms: u64,
        pub held_stale_ms: u64,
        pub http_room_in_use: String,
        pub http_room_full: String,
        pub ping_text: String,
        pub pong_text: String,
        pub retry_after_secs: u64,
        pub closes: Vec<(String, u16)>,
        pub random_path_prefix: String,
        pub random_room_prefix: String,
        pub random_room_hex_len: usize,
        pub random_queue_ttl_ms: u64,
        pub random_room_ttl_ms: u64,
        pub watch_path_prefix: String,
        pub watch_post_segment: String,
        pub watch_view_segment: String,
        pub watch_max_total: usize,
        pub watch_cap_max: i64,
        pub watch_delay_max: i64,
        pub watch_modes: Vec<String>,
        pub watch_room_prefix: String,
        pub watch_answer_ttl_ms: u64,
        pub ticket_param: String,
        pub ticket_ttl_secs: u64,
        pub lobby_path_prefix: String,
        pub lobby_room_prefix: String,
        pub lobby_room_hex_len: usize,
        pub lobby_max_total: usize,
    }

    enum Val {
        S(String),
        I(i64),
        B(bool),
    }

    fn skip_ws(b: &[u8], i: &mut usize) {
        while *i < b.len() && b[*i].is_ascii_whitespace() {
            *i += 1;
        }
    }

    fn read_str(b: &[u8], i: &mut usize) -> String {
        assert_eq!(b[*i], b'"', "見本の {i} に文字列が無い");
        *i += 1;
        let mut v = Vec::new();
        loop {
            match b[*i] {
                b'"' => {
                    *i += 1;
                    break;
                }
                b'\\' => {
                    v.push(match b[*i + 1] {
                        b'"' => b'"',
                        b'\\' => b'\\',
                        b'/' => b'/',
                        b'n' => b'\n',
                        other => panic!("見本に読まない逃がし {:?}", other as char),
                    });
                    *i += 2;
                }
                c => {
                    v.push(c);
                    *i += 1;
                }
            }
        }
        String::from_utf8(v).expect("見本は UTF-8")
    }

    /// `%XX`をデコードする（`decodeURIComponent`と同じ）。
    /// `%`の後が16進2桁でないときと、結果がUTF-8にならないときはNone。
    fn percent_decode(s: &str) -> Option<String> {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' {
                let h = b.get(i + 1..i + 3)?;
                let h = std::str::from_utf8(h).ok()?;
                if !h.bytes().all(|c| c.is_ascii_hexdigit()) {
                    return None;
                }
                out.push(u8::from_str_radix(h, 16).ok()?);
                i += 3;
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        String::from_utf8(out).ok()
    }

    /// 入れ子のないJSONを読む。値は文字列・整数・真偽値だけ。ほかの形が来たらパニックする。
    fn read_flat(s: &str) -> Vec<(String, Val)> {
        let b = s.as_bytes();
        let mut i = 0;
        let mut out = Vec::new();
        skip_ws(b, &mut i);
        assert_eq!(b[i], b'{');
        i += 1;
        loop {
            skip_ws(b, &mut i);
            let k = read_str(b, &mut i);
            skip_ws(b, &mut i);
            assert_eq!(b[i], b':');
            i += 1;
            skip_ws(b, &mut i);
            let v = if b[i] == b'"' {
                Val::S(read_str(b, &mut i))
            } else if s[i..].starts_with("true") {
                i += 4;
                Val::B(true)
            } else if s[i..].starts_with("false") {
                i += 5;
                Val::B(false)
            } else {
                let st = i;
                while i < b.len() && (b[i] == b'-' || b[i].is_ascii_digit()) {
                    i += 1;
                }
                Val::I(s[st..i].parse().expect("見本の数は整数"))
            };
            out.push((k, v));
            skip_ws(b, &mut i);
            match b[i] {
                b',' => i += 1,
                b'}' => break,
                c => panic!("見本の {i} に {:?}", c as char),
            }
        }
        out
    }

    impl Rules {
        pub fn load() -> Rules {
            let list = read_flat(RULES_JSON);
            let s = |k: &str| match list.iter().find(|(n, _)| n == k) {
                Some((_, Val::S(v))) => v.clone(),
                _ => panic!("見本に文字列の {k} が無い"),
            };
            let n = |k: &str| match list.iter().find(|(n, _)| n == k) {
                Some((_, Val::I(v))) => *v,
                _ => panic!("見本に整数の {k} が無い"),
            };
            let closes = list
                .iter()
                .filter_map(|(k, v)| match (k.strip_prefix("close_"), v) {
                    (Some(name), Val::I(num)) => Some((name.to_owned(), *num as u16)),
                    _ => None,
                })
                .collect();
            // 本物は名前をNFKC → 前後の空白を除く → 小文字の順に揃える。偽サーバーはNFKCをしないので検査の名前はNFKCで変わらない文字にする。
            // `rules.json`の揃え方が変わったら、ここで検査を失敗させて偽サーバーも直すようにする。
            assert_eq!(
                s("room_name_fold"),
                "nfkc,trim,lower",
                "見本の揃え方が変わった。偽サーバーの normalize を直す"
            );
            let room_name_controls = s("room_name_controls")
                .split(',')
                .map(|part| {
                    let (lo, hi) = part.split_once('-').expect("制御文字の範囲は lo-hi");
                    let hex = |x: &str| {
                        u32::from_str_radix(x.strip_prefix("U+").expect("U+ で始まる"), 16)
                            .expect("16 進")
                    };
                    (hex(lo), hex(hi))
                })
                .collect();
            Rules {
                path_prefix: s("path_prefix"),
                room_name_min: n("room_name_min") as usize,
                room_name_max: n("room_name_max") as usize,
                room_name_max_bytes: n("room_name_max_bytes") as usize,
                room_name_controls,
                room_name_bad_chars: s("room_name_bad_chars"),
                room_name_bad_names: s("room_name_bad_names")
                    .split(',')
                    .map(str::to_owned)
                    .collect(),
                code_min_chars: n("code_min_chars") as usize,
                code_max_chars: n("code_max_chars") as usize,
                code_chars: s("code_chars"),
                message_max_bytes: n("message_max_bytes") as usize,
                room_ttl_ms: n("room_ttl_ms") as u64,
                answer_ttl_ms: n("answer_ttl_ms") as u64,
                held_stale_ms: n("held_stale_ms") as u64,
                http_room_in_use: s("http_room_in_use"),
                http_room_full: s("http_room_full"),
                ping_text: s("ping_text"),
                pong_text: s("pong_text"),
                retry_after_secs: n("retry_after_secs") as u64,
                closes,
                random_path_prefix: s("random_path_prefix"),
                random_room_prefix: s("random_room_prefix"),
                random_room_hex_len: n("random_room_hex_len") as usize,
                random_queue_ttl_ms: n("random_queue_ttl_ms") as u64,
                random_room_ttl_ms: n("random_room_ttl_ms") as u64,
                watch_path_prefix: s("watch_path_prefix"),
                watch_post_segment: s("watch_post_segment"),
                watch_view_segment: s("watch_view_segment"),
                watch_max_total: n("watch_max_total") as usize,
                watch_cap_max: n("watch_cap_max"),
                watch_delay_max: n("watch_delay_max"),
                watch_modes: s("watch_modes").split(',').map(str::to_owned).collect(),
                watch_room_prefix: s("watch_room_prefix"),
                watch_answer_ttl_ms: n("watch_answer_ttl_ms") as u64,
                ticket_param: s("ticket_param"),
                ticket_ttl_secs: n("ticket_ttl_secs") as u64,
                lobby_path_prefix: s("lobby_path_prefix"),
                lobby_room_prefix: s("lobby_room_prefix"),
                lobby_room_hex_len: n("lobby_room_hex_len") as usize,
                lobby_max_total: n("lobby_max_total") as usize,
            }
        }

        /// rules.tsの`parseBuildSegment`と同じ。先頭に0を付けない10進のu32だけを通す。
        fn build_from_segment(seg: &str) -> Option<u32> {
            let canonical = seg == "0"
                || (!seg.starts_with('0')
                    && !seg.is_empty()
                    && seg.len() <= 10
                    && seg.bytes().all(|b| b.is_ascii_digit()));
            canonical.then(|| seg.parse().ok()).flatten()
        }

        /// 揃えた後の名前が、ランダム対戦で割り当てる名前の形（決まった先頭 ＋ 小文字の16進）かどうか。
        fn is_random_room(&self, name: &str) -> bool {
            name.strip_prefix(self.random_room_prefix.as_str())
                .is_some_and(|hex| {
                    hex.len() == self.random_room_hex_len
                        && hex
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
        }

        pub fn close(&self, name: &str) -> u16 {
            self.closes
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, c)| *c)
                .unwrap_or_else(|| panic!("見本に close_{name} が無い"))
        }

        /// rules.tsの`roomNameFromPath`と同じ。パスからルーム名の部分を取り出す。空か`/`を含めばNone。
        fn room_from_path<'a>(&self, path: &'a str) -> Option<&'a str> {
            let rest = path.strip_prefix(self.path_prefix.as_str())?;
            (!rest.is_empty() && !rest.contains('/')).then_some(rest)
        }

        /// rules.tsの`decodeRoomName`と`normalizeRoomName`。パスのルーム名の部分をデコードして検証し、揃えた名前を返す。NFKCはしない（[`Rules::load`]）。
        fn normalize(&self, segment: &str) -> Option<String> {
            // 長すぎるものをデコードする前に断る。1バイトは`%XX`で3文字になる。
            if segment.len() > self.room_name_max_bytes * 3 {
                return None;
            }
            let raw = percent_decode(segment)?;
            if raw.len() > self.room_name_max_bytes {
                return None;
            }
            let bad = |c: char| {
                let cp = u32::from(c);
                self.room_name_controls
                    .iter()
                    .any(|&(lo, hi)| (lo..=hi).contains(&cp))
                    || self.room_name_bad_chars.contains(c)
            };
            if raw.chars().any(bad) || self.room_name_bad_names.contains(&raw) {
                return None;
            }
            let key = raw
                .trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}')
                .to_lowercase();
            let n = key.chars().count();
            (n >= self.room_name_min && n <= self.room_name_max).then_some(key)
        }

        /// クエリの`ticket`の値。`+`は空白、`%XX`はそのバイトにする（`URLSearchParams`と同じ）。なければNone。
        fn ticket_of_query(&self, query: &str) -> Option<String> {
            let raw = query.split('&').find_map(|kv| {
                kv.strip_prefix(self.ticket_param.as_str())?
                    .strip_prefix('=')
            })?;
            // デコードできなければ形の違うチケットとして断る。本物はURLを読むときに捨てるが、クライアントはこの形を送らない。
            Some(percent_decode(&raw.replace('+', " ")).unwrap_or_else(|| "%".into()))
        }

        /// rules.tsの`checkCode`と同じ。長さ → 文字の順に調べる。問題があれば閉じる理由の名前を返す。
        fn check_code(&self, code: &str) -> Option<&'static str> {
            let n: usize = code.chars().map(char::len_utf16).sum();
            if n > self.code_max_chars {
                return Some("too_large");
            }
            let ok = n >= self.code_min_chars && code.chars().all(|c| self.code_chars.contains(c));
            (!ok).then_some("bad_code")
        }
    }

    // ---- チケット（ticket.tsと同じ。MACだけ偽物）----

    use higanr_core::room::{TICKET_MAC_CHARS, TICKET_NUM_MAX_DIGITS, TICKET_PURPOSE};

    /// 偽のMACを作る鍵。本物の`SEAT_KEY`の代わり。
    const FAKE_SEAT_KEY: &[u8] = b"higanr-fake-seat-key-loopback-only";

    fn base64url(data: &[u8]) -> String {
        base64(data)
            .trim_end_matches('=')
            .replace('+', "-")
            .replace('/', "_")
    }

    /// 偽のMAC（32バイトをbase64urlにした`TICKET_MAC_CHARS`文字）。署名する文の並びは本物と同じ: 用途の文字列・観戦用のルーム名・発行・期限。
    fn ticket_mac(watch: &str, issued: u64, expires: u64) -> String {
        let text = format!("{TICKET_PURPOSE}\n{watch}\n{issued}\n{expires}");
        let mut mac = Vec::new();
        for tag in *b"AB" {
            let mut m = vec![tag];
            m.extend_from_slice(FAKE_SEAT_KEY);
            m.extend_from_slice(text.as_bytes());
            mac.extend(crate::room_win::sha1(&m).expect("SHA-1"));
        }
        mac.truncate(32);
        base64url(&mac)
    }

    fn mint(watch: &str, issued: u64, ttl: u64) -> String {
        let expires = issued + ttl;
        format!("{issued}.{expires}.{}", ticket_mac(watch, issued, expires))
    }

    /// ticket.tsの`TicketVerdict`。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum TicketVerdict {
        None,
        Bad,
        Expired,
        Valid(u64),
    }

    /// ticket.tsの`TICKET_RE`の数の部分。`0`か先頭が0でない`TICKET_NUM_MAX_DIGITS`桁までの10進。
    fn ticket_number(s: &str) -> Option<u64> {
        let ok = s == "0"
            || (!s.is_empty()
                && s.len() <= TICKET_NUM_MAX_DIGITS
                && !s.starts_with('0')
                && s.bytes().all(|b| b.is_ascii_digit()));
        ok.then(|| s.parse().ok()).flatten()
    }

    /// ticket.tsの`judgeTicket`と同じ。`keyed`は`SEAT_KEY`を設定したサーバーかどうか。falseなら形の違うものだけBadにし、ほかはNoneにする。
    fn judge_ticket(
        ticket: Option<&str>,
        watch: &str,
        now_secs: u64,
        keyed: bool,
    ) -> TicketVerdict {
        let Some(t) = ticket else {
            return TicketVerdict::None;
        };
        let parts: Vec<&str> = t.split('.').collect();
        let shaped = parts.len() == 3
            && parts[2].len() == TICKET_MAC_CHARS
            && parts[2]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        let (Some(issued), Some(expires), true) = (
            parts.first().and_then(|s| ticket_number(s)),
            parts.get(1).and_then(|s| ticket_number(s)),
            shaped,
        ) else {
            return TicketVerdict::Bad;
        };
        if !keyed {
            return TicketVerdict::None;
        }
        // base64urlの最後の文字には使わないビットがある。文字列で比べるのでそのビットだけを変えたMACもBadになる。
        if parts[2] != ticket_mac(watch, issued, expires) {
            return TicketVerdict::Bad;
        }
        if now_secs >= expires {
            return TicketVerdict::Expired;
        }
        TicketVerdict::Valid(issued)
    }

    /// パスのルーム名の部分から観戦用のルーム名を作る（`RoomName::spectate_of`）。
    fn watch_name_of_segment(segment: &str) -> Option<String> {
        let raw = percent_decode(segment)?;
        higanr_core::room::RoomName::parse_server_rules(&raw)
            .ok()
            .map(|r| r.spectate_of().as_str().to_owned())
    }

    /// 偽サーバーの動きを検査から変える設定。時間の値は0なら`rules.json`の値を使う。
    #[derive(Default)]
    pub struct Knobs {
        /// pingに返答しない。片側だけ切れたTCPの代わり。
        pub no_pong: AtomicBool,
        /// 何を受けても答えない。closeにも閉じ返さない。止まったサーバーの代わり。
        pub deaf: AtomicBool,
        /// 101の後に`room`を送らない。
        pub no_room: AtomicBool,
        /// `room`の後に番号のないcloseを送る。WinHTTPがそれを1005と返すかを見る。
        pub close_without_status: AtomicBool,
        /// 閉じる前の`error`の文を送らない。閉じる番号だけで正しく読めるかを見る。
        pub no_error_text: AtomicBool,
        /// ルームの期限とanswerの期限。
        pub room_ttl_ms: AtomicU64,
        pub answer_ttl_ms: AtomicU64,
        /// ランダム対戦の待ち列の期限と割り当てたルームの期限。
        pub random_queue_ttl_ms: AtomicU64,
        pub random_room_ttl_ms: AtomicU64,
        /// 待ち列でペアにしない。待ち続ける状態を見る。
        pub no_pairing: AtomicBool,
        /// ランダム対戦の一覧への投稿を`list_full`（件数の上限）で断る。
        pub list_full: AtomicBool,
        /// ランダム対戦の一覧への投稿を`bad_message`で断る。入り直しを見る。
        pub list_bad: AtomicBool,
        /// 回数制限で断るまでに通す要求の数。0なら制限しない。
        pub limit: AtomicUsize,
        /// `SEAT_KEY`を設定していないサーバーになる。チケットを渡さず、観戦用のルームのhostと一覧への投稿を断る。
        pub no_seat_key: AtomicBool,
        /// 観戦用のルームで観戦者がanswerを返すまでの期限。
        pub watch_answer_ttl_ms: AtomicU64,
        /// 成立した後に最後のpingから何msで古いとみなすか。
        pub held_stale_ms: AtomicU64,
        /// どの要求にもこの応答（ステータスコードと本文）を返す。Cloudflareが自分のエラーページを返す場合の代わり。
        pub forced: Mutex<Option<(u16, String)>>,
        /// ルーム名ごとの一覧の`create`と`post`を`list_full`（件数の上限）で断る。
        pub lobby_full: AtomicBool,
    }

    /// 偽サーバーに届いたものの記録。`*_upgrades`はWebSocketの接続ができた数。
    #[derive(Default)]
    pub struct Seen {
        pub texts: Mutex<Vec<String>>,
        pub client_closes: Mutex<Vec<Option<u16>>>,
        /// 届いた要求のパス（クエリは除く）。デコードせずに持ち、WinHTTPがルーム名のエンコードを変えないかを見る。
        pub paths: Mutex<Vec<String>>,
        /// 届いた要求のクエリ（`?`の後ろ。なければ空）。順番は`paths`と同じ。
        pub queries: Mutex<Vec<String>>,
        pub upgrades: AtomicUsize,
        /// ランダム対戦の待ち列。
        pub queue_upgrades: AtomicUsize,
        /// 待ち列が割り当てたルーム名。ログや画面に出ていないかを見るときに比べる。
        pub assigned: Mutex<Vec<String>>,
        /// ランダム対戦の一覧に載せる接続と見る接続。
        pub watch_post_upgrades: AtomicUsize,
        pub watch_view_upgrades: AtomicUsize,
        /// ランダム対戦の一覧に載せる接続に届いた`post`の文。
        pub posts: Mutex<Vec<String>>,
        /// ルーム名ごとの一覧の接続の数と、届いた`create`・`post`の文。
        pub lobby_upgrades: AtomicUsize,
        pub lobby_creates: Mutex<Vec<String>>,
        pub lobby_posts: Mutex<Vec<String>>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Side {
        Offer,
        Answer,
    }

    impl Side {
        fn wire(self) -> &'static str {
            match self {
                Side::Offer => "host",
                Side::Answer => "guest",
            }
        }
    }

    struct Member {
        id: usize,
        side: Side,
        deadline: Instant,
        deadline_unix_ms: u64,
        code: Option<String>,
        got_peer: bool,
        done: bool,
        /// hostだけ: 観戦を断ったかどうか（room.tsの`refused`）。
        refused: bool,
        /// 観戦用のルームかどうか。
        watch: bool,
        /// hostだけ: `matched`を送ったかどうか。guestが入れ替わっても2回は送らない。
        matched: bool,
        /// 対戦のルームだけ: この接続のルーム名から作った観戦用のルーム名。チケットはこの名前に対して発行する。`SEAT_KEY`がなければNone。
        wname: Option<String>,
        /// 対戦のルームのhostだけ: 2人が最初に揃ったときに発行したチケットの発行時刻（UNIX秒）。
        issued: Option<u64>,
        /// 観戦用のルームのhostだけ: hostとして入ったときのチケットの発行時刻（UNIX秒）。
        seat: Option<u64>,
        /// 対戦のルームだけ: 成立した時刻（room.tsの`held`）。成立した後は期限で閉じず、pingの古さで閉じる。
        held: Option<Instant>,
        /// 最後にpingを受けた時刻。
        last_ping: Option<Instant>,
        w: Arc<Mutex<TcpStream>>,
    }

    /// ランダム対戦の待ち列の1人（random_queue.tsの`QueueAtt`）。
    struct QMember {
        id: usize,
        deadline: Instant,
        done: bool,
        w: Arc<Mutex<TcpStream>>,
    }

    /// 一覧に載った1件（watch_list.tsの`WatchItem`）。
    #[derive(Clone)]
    struct WItem {
        room: String,
        p1: String,
        p2: String,
        mode: String,
        delay: i64,
        watchers: i64,
        cap: i64,
    }

    struct WPost {
        id: usize,
        item: Option<WItem>,
        w: Arc<Mutex<TcpStream>>,
    }

    struct WView {
        id: usize,
        w: Arc<Mutex<TcpStream>>,
    }

    #[derive(Default)]
    struct WatchBook {
        posts: Vec<WPost>,
        views: Vec<WView>,
    }

    struct Inner {
        rules: Rules,
        knobs: Arc<Knobs>,
        seen: Arc<Seen>,
        rooms: Mutex<HashMap<String, Vec<Member>>>,
        /// ビルド番号ごとの待ち列（入った順）。
        queues: Mutex<HashMap<u32, Vec<QMember>>>,
        /// ビルド番号ごとの一覧（載せた順）とそれを見ている人。
        watch: Mutex<HashMap<u32, WatchBook>>,
        /// ルーム名ごとの一覧。キーは`b<ビルド番号>:<揃えたルーム名>`。
        lobbies: Mutex<HashMap<String, LobbyBook>>,
        next_id: AtomicUsize,
        passed: AtomicUsize,
        streams: Mutex<Vec<TcpStream>>,
        stop: AtomicBool,
    }

    pub struct FakeServer {
        pub addr: SocketAddr,
        pub knobs: Arc<Knobs>,
        pub seen: Arc<Seen>,
        inner: Arc<Inner>,
        threads: Vec<JoinHandle<()>>,
    }

    fn unix_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64)
    }

    impl FakeServer {
        pub fn start() -> FakeServer {
            let listener = TcpListener::bind("127.0.0.1:0").expect("loopback で受けられない");
            let addr = listener.local_addr().unwrap();
            let knobs = Arc::new(Knobs::default());
            let seen = Arc::new(Seen::default());
            let inner = Arc::new(Inner {
                rules: Rules::load(),
                knobs: Arc::clone(&knobs),
                seen: Arc::clone(&seen),
                rooms: Mutex::new(HashMap::new()),
                queues: Mutex::new(HashMap::new()),
                watch: Mutex::new(HashMap::new()),
                lobbies: Mutex::new(HashMap::new()),
                next_id: AtomicUsize::new(1),
                passed: AtomicUsize::new(0),
                streams: Mutex::new(Vec::new()),
                stop: AtomicBool::new(false),
            });
            let acc = {
                let inner = Arc::clone(&inner);
                std::thread::spawn(move || {
                    for conn in listener.incoming() {
                        if inner.stop.load(Ordering::Acquire) {
                            break;
                        }
                        let Ok(s) = conn else { continue };
                        if let Ok(c) = s.try_clone() {
                            lock(&inner.streams).push(c);
                        }
                        let inner = Arc::clone(&inner);
                        std::thread::spawn(move || serve(&inner, s));
                    }
                })
            };
            let alarm = {
                let inner = Arc::clone(&inner);
                std::thread::spawn(move || {
                    while !inner.stop.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(5));
                        let now = Instant::now();
                        let mut rooms = lock(&inner.rooms);
                        for room in rooms.values_mut() {
                            expire_if_due(&inner, room, now);
                            close_stale_held(&inner, room, now);
                        }
                        drop(rooms);
                        let mut queues = lock(&inner.queues);
                        for queue in queues.values_mut() {
                            expire_queue_if_due(&inner, queue, now);
                        }
                    }
                })
            };
            FakeServer {
                addr,
                knobs,
                seen,
                inner,
                threads: vec![acc, alarm],
            }
        }

        pub fn base(&self) -> String {
            format!("ws://{}", self.addr)
        }

        pub fn rules(&self) -> &Rules {
            &self.inner.rules
        }

        /// 観戦用のルーム`watch`のチケットを今の時刻で発行する。検査が対戦を成立させずに配信する側を動かすため。
        pub fn mint_ticket(
            &self,
            watch: &higanr_core::room::RoomName,
        ) -> higanr_core::room::SeatTicket {
            self.mint_ticket_at(watch, unix_ms() / 1000)
        }

        /// 発行時刻（UNIX秒）を指定してチケットを発行する。より新しいチケットがhostを入れ替えることを見るため。
        pub fn mint_ticket_at(
            &self,
            watch: &higanr_core::room::RoomName,
            issued: u64,
        ) -> higanr_core::room::SeatTicket {
            let t = mint(watch.as_str(), issued, self.inner.rules.ticket_ttl_secs);
            higanr_core::room::SeatTicket::parse(&t).expect("偽サーバーの札が札の形でない")
        }

        pub fn texts_matching(&self, pred: impl Fn(&str) -> bool) -> usize {
            lock(&self.seen.texts).iter().filter(|t| pred(t)).count()
        }

        /// ランダム対戦の一覧に載っている試合を載せた順に返す。ルーム名は観戦用（`w.`で始まる）。
        pub fn watch_items(&self, build: u32) -> Vec<ListedItem> {
            lock(&self.inner.watch)
                .get(&build)
                .map(|b| {
                    b.posts
                        .iter()
                        .filter_map(|p| p.item.clone())
                        .map(|i| ListedItem {
                            room: i.room,
                            p1: i.p1,
                            p2: i.p2,
                            mode: i.mode,
                            delay: i.delay,
                            watchers: i.watchers,
                            cap: i.cap,
                        })
                        .collect()
                })
                .unwrap_or_default()
        }

        /// ルーム名ごとの一覧の行を並び順に返す。`name`は揃えたルーム名。待機中は`wait:名前`、試合中は`play:1P:2P:観戦:観戦者数`。
        pub fn lobby_rows(&self, build: u32, name: &str) -> Vec<String> {
            lock(&self.inner.lobbies)
                .get(&lobby_key(build, name))
                .map(|b| {
                    lobby_sorted(b)
                        .iter()
                        .map(|m| match &m.kind {
                            LKind::Wait { name, .. } => format!("wait:{name}"),
                            LKind::Play(i) => {
                                format!("play:{}:{}:{}:{}", i.p1, i.p2, i.watch, i.watchers)
                            }
                            LKind::View => String::new(),
                        })
                        .collect()
                })
                .unwrap_or_default()
        }

        /// ルーム名ごとの一覧で、待機中の人に割り当てたルーム名を並び順に返す。
        pub fn lobby_wait_rooms(&self, build: u32, name: &str) -> Vec<String> {
            lock(&self.inner.lobbies)
                .get(&lobby_key(build, name))
                .map(|b| {
                    lobby_sorted(b)
                        .iter()
                        .filter_map(|m| match &m.kind {
                            LKind::Wait { room, .. } => Some(room.clone()),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default()
        }

        /// ルーム名ごとの一覧を見ている接続の数。
        pub fn lobby_views(&self, build: u32, name: &str) -> usize {
            lock(&self.inner.lobbies)
                .get(&lobby_key(build, name))
                .map_or(0, |b| {
                    b.members
                        .iter()
                        .filter(|m| matches!(m.kind, LKind::View))
                        .count()
                })
        }

        /// ルーム名ごとの一覧の接続を今すぐ期限切れ（4408 `expired`）で閉じる。`waits`がtrueなら待機中の人、falseなら見ているだけの人を閉じる。
        /// 本物は見ているだけの接続を10分で閉じ、載っている接続をpingが途絶えたときに閉じる。検査で待たずに済ませるため。
        pub fn expire_lobby(&self, build: u32, name: &str, waits: bool) {
            let mut lobbies = lock(&self.inner.lobbies);
            let Some(book) = lobbies.get_mut(&lobby_key(build, name)) else {
                return;
            };
            let mut changed = false;
            book.members.retain(|m| {
                let hit = match m.kind {
                    LKind::View => !waits,
                    LKind::Wait { .. } => waits,
                    LKind::Play(_) => false,
                };
                if hit {
                    lobby_close(&self.inner, &m.w, "expired", true);
                    changed |= waits;
                }
                !hit
            });
            if changed {
                lobby_broadcast(book);
            }
        }

        /// ランダム対戦の一覧を見ている接続の数。
        pub fn watch_views(&self, build: u32) -> usize {
            lock(&self.inner.watch)
                .get(&build)
                .map_or(0, |b| b.views.len())
        }

        /// ランダム対戦の一覧を見ている接続を今すぐ全部期限切れ（4408 `expired`）で閉じる。本物は10分で閉じる。検査で待たずに済ませるため。
        pub fn expire_views(&self, build: u32) {
            let name = "expired";
            let mut watch = lock(&self.inner.watch);
            let Some(book) = watch.get_mut(&build) else {
                return;
            };
            for v in book.views.drain(..) {
                write_frame(
                    &v.w,
                    0x1,
                    format!(r#"{{"t":"error","code":"{name}"}}"#).as_bytes(),
                );
                let mut p = self.inner.rules.close(name).to_be_bytes().to_vec();
                p.extend_from_slice(name.as_bytes());
                write_frame(&v.w, 0x8, &p);
            }
        }
    }

    /// 偽サーバーの一覧に載っている1件。
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ListedItem {
        pub room: String,
        pub p1: String,
        pub p2: String,
        pub mode: String,
        pub delay: i64,
        pub watchers: i64,
        pub cap: i64,
    }

    impl Drop for FakeServer {
        fn drop(&mut self) {
            self.inner.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect(self.addr);
            for s in lock(&self.inner.streams).iter() {
                let _ = s.shutdown(Shutdown::Both);
            }
            for t in self.threads.drain(..) {
                let _ = t.join();
            }
        }
    }

    fn ttl(knob: &AtomicU64, default: u64) -> u64 {
        match knob.load(Ordering::Acquire) {
            0 => default,
            v => v,
        }
    }

    // ---- フレーム（RFC 6455 §5.2）----

    fn write_frame(w: &Mutex<TcpStream>, op: u8, payload: &[u8]) {
        let mut f = vec![0x80 | op];
        let n = payload.len();
        if n < 126 {
            f.push(n as u8);
        } else if n < 65536 {
            f.push(126);
            f.extend((n as u16).to_be_bytes());
        } else {
            f.push(127);
            f.extend((n as u64).to_be_bytes());
        }
        f.extend_from_slice(payload);
        let _ = lock(w).write_all(&f);
    }

    fn send_text(m: &Member, text: &str) {
        write_frame(&m.w, 0x1, text.as_bytes());
    }

    /// room.tsの`closeWith`と同じ。`with_error`なら閉じる前に`error`の文を1通送る。`done`（1000）では送らない。`Knobs::no_error_text`でも送らない。
    fn close_with(inner: &Inner, m: &mut Member, name: &str, with_error: bool) {
        m.done = true;
        if with_error && name != "done" && !inner.knobs.no_error_text.load(Ordering::Acquire) {
            send_text(m, &format!(r#"{{"t":"error","code":"{name}"}}"#));
        }
        let mut p = inner.rules.close(name).to_be_bytes().to_vec();
        p.extend_from_slice(name.as_bytes());
        write_frame(&m.w, 0x8, &p);
    }

    fn read_frame(r: &mut TcpStream) -> io::Result<(u8, Vec<u8>)> {
        let mut msg = Vec::new();
        let mut first = 0u8;
        loop {
            let mut h = [0u8; 2];
            r.read_exact(&mut h)?;
            let fin = h[0] & 0x80 != 0;
            let op = h[0] & 0x0f;
            let masked = h[1] & 0x80 != 0;
            let mut len = u64::from(h[1] & 0x7f);
            if len == 126 {
                let mut e = [0u8; 2];
                r.read_exact(&mut e)?;
                len = u64::from(u16::from_be_bytes(e));
            } else if len == 127 {
                let mut e = [0u8; 8];
                r.read_exact(&mut e)?;
                len = u64::from_be_bytes(e);
            }
            if len > 1 << 20 {
                return Err(io::Error::other("大きすぎる枠"));
            }
            let mut key = [0u8; 4];
            if masked {
                r.read_exact(&mut key)?;
            }
            let mut p = vec![0u8; len as usize];
            r.read_exact(&mut p)?;
            if masked {
                for (i, b) in p.iter_mut().enumerate() {
                    *b ^= key[i % 4];
                }
            }
            if op >= 0x8 {
                return Ok((op, p));
            }
            if op != 0 {
                first = op;
            }
            msg.extend_from_slice(&p);
            if fin {
                return Ok((first, msg));
            }
        }
    }

    fn base64(data: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for c in data.chunks(3) {
            let n = (u32::from(c[0]) << 16)
                | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
                | u32::from(*c.get(2).unwrap_or(&0));
            for k in 0..4 {
                if k <= c.len() {
                    out.push(T[((n >> (18 - 6 * k)) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    // ---- HTTPの入口（index.ts）----

    struct Head {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
    }

    impl Head {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    fn read_head(s: &mut TcpStream) -> Option<Head> {
        s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        let mut buf = Vec::new();
        let mut b = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            if buf.len() > 8192 || s.read(&mut b).ok()? == 0 {
                return None;
            }
            buf.push(b[0]);
        }
        s.set_read_timeout(None).ok()?;
        let text = String::from_utf8_lossy(&buf).into_owned();
        let mut lines = text.split("\r\n");
        let mut first = lines.next()?.split(' ');
        let method = first.next()?.to_owned();
        let path = first.next()?.to_owned();
        let headers = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
            .collect();
        Some(Head {
            method,
            path,
            headers,
        })
    }

    fn respond(s: &mut TcpStream, status: u16, extra: &str, body: &str) {
        let r = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n{body}",
            body.len()
        );
        let _ = s.write_all(r.as_bytes());
        let _ = s.flush();
        let _ = s.shutdown(Shutdown::Write);
        // 相手が読み終えて閉じるまで待つ。先に閉じるとRSTで本文が失われることがある。
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let mut sink = [0u8; 256];
        while matches!(s.read(&mut sink), Ok(n) if n > 0) {}
    }

    fn serve(inner: &Inner, mut s: TcpStream) {
        let Some(head) = read_head(&mut s) else {
            return;
        };
        let rules = &inner.rules;
        // 本物は`url.pathname`を見るのでクエリはパスに入らない。
        let (path, query) = head.path.split_once('?').unwrap_or((&head.path, ""));
        lock(&inner.seen.paths).push(path.to_owned());
        lock(&inner.seen.queries).push(query.to_owned());
        let forced = lock(&inner.knobs.forced).clone();
        if let Some((status, body)) = forced {
            return respond(&mut s, status, "", &body);
        }
        if path.starts_with(rules.random_path_prefix.as_str()) {
            return serve_queue(inner, s, &head, path);
        }
        if path.starts_with(rules.watch_path_prefix.as_str()) {
            return serve_watch(inner, s, &head, path);
        }
        if path.starts_with(rules.lobby_path_prefix.as_str()) {
            return serve_lobby(inner, s, &head, path);
        }
        let Some(raw) = rules.room_from_path(path) else {
            return respond(&mut s, 404, "", r#"{"error":"not_found"}"#);
        };
        if head.method != "GET" {
            return respond(&mut s, 405, "", r#"{"error":"method_not_allowed"}"#);
        }
        // ルーム名はエンコードされたまま届く。デコードできないものも使えない文字と同じ400で断る。
        let Some(name) = rules.normalize(raw) else {
            return respond(&mut s, 400, "", r#"{"error":"bad_room_name"}"#);
        };
        if !head
            .header("Upgrade")
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        {
            return respond(&mut s, 426, "", r#"{"error":"upgrade_required"}"#);
        }
        if refuse_if_over_limit(inner, &mut s) {
            return;
        }
        let Some(key) = head.header("Sec-WebSocket-Key") else {
            return respond(&mut s, 400, "", "");
        };
        let accept =
            base64(&crate::room_win::sha1(format!("{key}{WS_GUID}").as_bytes()).expect("SHA-1"));

        // 観戦用のルームのhostになれるのは、そのルームの期限内のチケットを持つ接続だけ（room.ts）。
        let is_watch = name.starts_with(rules.watch_room_prefix.as_str());
        let keyed = !inner.knobs.no_seat_key.load(Ordering::Acquire);
        let fresh = if is_watch {
            let t = rules.ticket_of_query(query);
            match judge_ticket(t.as_deref(), &name, unix_ms() / 1000, keyed) {
                TicketVerdict::Bad => return respond(&mut s, 400, "", r#"{"error":"bad_ticket"}"#),
                TicketVerdict::Valid(issued) => Some(issued),
                TicketVerdict::None | TicketVerdict::Expired => None,
            }
        } else {
            None
        };
        let wname = (!is_watch && keyed)
            .then(|| watch_name_of_segment(raw))
            .flatten();
        let id = inner.next_id.fetch_add(1, Ordering::AcqRel);
        {
            let mut rooms = lock(&inner.rooms);
            let now = Instant::now();
            let room = rooms.entry(name.clone()).or_default();
            expire_if_due(inner, room, now);
            close_stale_held(inner, room, now);
            let live: Vec<usize> = (0..room.len()).filter(|&i| !room[i].done).collect();
            let seated = live.iter().copied().find(|&i| room[i].side == Side::Offer);
            let new_room = || {
                let t = if rules.is_random_room(&name) {
                    ttl(&inner.knobs.random_room_ttl_ms, rules.random_room_ttl_ms)
                } else {
                    ttl(&inner.knobs.room_ttl_ms, rules.room_ttl_ms)
                };
                (Side::Offer, now + Duration::from_millis(t), unix_ms() + t)
            };
            let (side, deadline, deadline_unix_ms) = if let (true, Some(h), Some(f)) =
                (is_watch, seated, fresh)
                && room[h].seat.is_none_or(|s| f > s)
            {
                // より新しいチケットの人が来たのでhostを入れ替える。前のhostとそのコードを受けた観戦者を閉じる。
                for &i in &live {
                    close_with(inner, &mut room[i], "peer_left", true);
                }
                new_room()
            } else if live.is_empty() {
                if is_watch && fresh.is_none() {
                    drop(rooms);
                    let body = format!(r#"{{"error":"{}"}}"#, rules.http_room_full);
                    return respond(&mut s, 409, "", &body);
                }
                new_room()
            } else if live.len() == 1
                && room[live[0]].side == Side::Offer
                && room[live[0]].held.is_none()
            {
                (
                    Side::Answer,
                    room[live[0]].deadline,
                    room[live[0]].deadline_unix_ms,
                )
            } else {
                drop(rooms);
                let error = if is_watch {
                    &rules.http_room_full
                } else {
                    &rules.http_room_in_use
                };
                return respond(&mut s, 409, "", &format!(r#"{{"error":"{error}"}}"#));
            };
            let hs = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            if s.write_all(hs.as_bytes()).is_err() {
                return;
            }
            let Ok(w) = s.try_clone() else { return };
            let mut m = Member {
                id,
                side,
                deadline,
                deadline_unix_ms,
                code: None,
                got_peer: false,
                done: false,
                refused: false,
                watch: is_watch,
                matched: false,
                wname,
                issued: None,
                seat: fresh.filter(|_| is_watch && side == Side::Offer),
                held: None,
                last_ping: None,
                w: Arc::new(Mutex::new(w)),
            };
            inner.seen.upgrades.fetch_add(1, Ordering::AcqRel);
            if !inner.knobs.no_room.load(Ordering::Acquire) {
                send_text(
                    &m,
                    &format!(
                        r#"{{"t":"room","role":"{}","expires_at":{}}}"#,
                        side.wire(),
                        deadline_unix_ms / 1000
                    ),
                );
            }
            if inner.knobs.close_without_status.load(Ordering::Acquire) {
                m.done = true;
                write_frame(&m.w, 0x8, &[]);
            }
            // 観戦を断っているhostのルームに来たguestはコードを渡さずに`refused`で閉じる。hostは残す。
            let host_refused = room
                .iter()
                .any(|h| !h.done && h.side == Side::Offer && h.refused);
            if side == Side::Answer && host_refused {
                close_with(inner, &mut m, "refused", true);
            }
            room.push(m);
            if side == Side::Answer && !host_refused {
                try_match(inner, room, now);
            }
        }
        read_loop(inner, &name, id, &mut s);
        let _ = s.shutdown(Shutdown::Both);
    }

    /// index.tsの`overLimit`と同じ。`Knobs::limit`を超えていれば429を返す。ルームと待ち列を合わせて数える。戻り値: 断ったかどうか。
    fn refuse_if_over_limit(inner: &Inner, s: &mut TcpStream) -> bool {
        let limit = inner.knobs.limit.load(Ordering::Acquire);
        if limit > 0 && inner.passed.fetch_add(1, Ordering::AcqRel) >= limit {
            let secs = inner.rules.retry_after_secs;
            respond(
                s,
                429,
                &format!("Retry-After: {secs}\r\n"),
                &format!(r#"{{"error":"rate_limited","retry_after":{secs}}}"#),
            );
            return true;
        }
        false
    }

    // ---- ランダム対戦の待ち列（random_queue.tsと同じ）----

    /// 待ち列への接続を受ける（index.tsの入口と`RandomQueue.fetch`）。待ち列はビルド番号ごと。2人揃えば割り当てたルーム名を送って閉じる。
    fn serve_queue(inner: &Inner, mut s: TcpStream, head: &Head, path: &str) {
        let rules = &inner.rules;
        if head.method != "GET" {
            return respond(&mut s, 405, "", r#"{"error":"method_not_allowed"}"#);
        }
        let seg = path
            .strip_prefix(rules.random_path_prefix.as_str())
            .unwrap_or("");
        let Some(build) = Rules::build_from_segment(seg) else {
            return respond(&mut s, 400, "", r#"{"error":"bad_build"}"#);
        };
        if !head
            .header("Upgrade")
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        {
            return respond(&mut s, 426, "", r#"{"error":"upgrade_required"}"#);
        }
        if refuse_if_over_limit(inner, &mut s) {
            return;
        }
        let Some(key) = head.header("Sec-WebSocket-Key") else {
            return respond(&mut s, 400, "", "");
        };
        let accept =
            base64(&crate::room_win::sha1(format!("{key}{WS_GUID}").as_bytes()).expect("SHA-1"));
        let id = inner.next_id.fetch_add(1, Ordering::AcqRel);
        {
            let mut queues = lock(&inner.queues);
            let now = Instant::now();
            let q = queues.entry(build).or_default();
            q.retain(|m| !m.done);
            expire_queue_if_due(inner, q, now);
            let hs = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            if s.write_all(hs.as_bytes()).is_err() {
                return;
            }
            let Ok(w) = s.try_clone() else { return };
            let t = ttl(&inner.knobs.random_queue_ttl_ms, rules.random_queue_ttl_ms);
            let deadline_unix_ms = unix_ms() + t;
            let m = QMember {
                id,
                deadline: now + Duration::from_millis(t),
                done: false,
                w: Arc::new(Mutex::new(w)),
            };
            inner.seen.queue_upgrades.fetch_add(1, Ordering::AcqRel);
            if !inner.knobs.no_room.load(Ordering::Acquire) {
                send_queue_text(
                    &m,
                    &format!(
                        r#"{{"t":"queue","expires_at":{}}}"#,
                        deadline_unix_ms / 1000
                    ),
                );
            }
            q.push(m);
            try_pair_queue(inner, q);
        }
        queue_loop(inner, build, id, &mut s);
        let _ = s.shutdown(Shutdown::Both);
    }

    fn send_queue_text(m: &QMember, text: &str) {
        write_frame(&m.w, 0x1, text.as_bytes());
    }

    fn qclose(inner: &Inner, m: &mut QMember, name: &str, with_error: bool) {
        m.done = true;
        if with_error && name != "done" && !inner.knobs.no_error_text.load(Ordering::Acquire) {
            send_queue_text(m, &format!(r#"{{"t":"error","code":"{name}"}}"#));
        }
        let mut p = inner.rules.close(name).to_be_bytes().to_vec();
        p.extend_from_slice(name.as_bytes());
        write_frame(&m.w, 0x8, &p);
    }

    /// `RandomQueue.tryPair`と同じ。入った順に2人ずつペアにする。割り当てたルーム名は`seen.assigned`にも残す。
    fn try_pair_queue(inner: &Inner, q: &mut [QMember]) {
        if inner.knobs.no_pairing.load(Ordering::Acquire) {
            return;
        }
        loop {
            let live: Vec<usize> = (0..q.len()).filter(|&i| !q[i].done).collect();
            let (Some(&a), Some(&b)) = (live.first(), live.get(1)) else {
                return;
            };
            let mut raw = vec![0u8; inner.rules.random_room_hex_len / 2];
            assert!(crate::net_win::os_random(&mut raw), "OS の乱数");
            let hex: String = raw.iter().map(|x| format!("{x:02x}")).collect();
            let room = format!("{}{hex}", inner.rules.random_room_prefix);
            lock(&inner.seen.assigned).push(room.clone());
            send_queue_text(
                &q[a],
                &format!(r#"{{"t":"paired","room":"{room}","order":"first"}}"#),
            );
            send_queue_text(
                &q[b],
                &format!(r#"{{"t":"paired","room":"{room}","order":"second"}}"#),
            );
            qclose(inner, &mut q[a], "done", false);
            qclose(inner, &mut q[b], "done", false);
        }
    }

    fn expire_queue_if_due(inner: &Inner, q: &mut [QMember], now: Instant) {
        for m in q.iter_mut().filter(|m| !m.done && now >= m.deadline) {
            qclose(inner, m, "expired", true);
        }
    }

    fn queue_loop(inner: &Inner, build: u32, id: usize, s: &mut TcpStream) {
        let leave = |inner: &Inner| {
            if let Some(m) = lock(&inner.queues)
                .get_mut(&build)
                .and_then(|q| q.iter_mut().find(|m| m.id == id))
            {
                m.done = true;
            }
        };
        loop {
            let Ok((op, payload)) = read_frame(s) else {
                return leave(inner);
            };
            if inner.knobs.deaf.load(Ordering::Acquire) {
                continue;
            }
            let mut queues = lock(&inner.queues);
            let Some(m) = queues
                .get_mut(&build)
                .and_then(|q| q.iter_mut().find(|m| m.id == id))
            else {
                return;
            };
            if op == 0x1 {
                lock(&inner.seen.texts).push(String::from_utf8_lossy(&payload).into_owned());
            }
            match op {
                0x1 if String::from_utf8_lossy(&payload) == inner.rules.ping_text => {
                    if !inner.knobs.no_pong.load(Ordering::Acquire) {
                        send_queue_text(m, &inner.rules.pong_text);
                    }
                }
                0x8 => {
                    lock(&inner.seen.client_closes).push(
                        (payload.len() >= 2).then(|| u16::from_be_bytes([payload[0], payload[1]])),
                    );
                    if !m.done {
                        let mut p = 1000u16.to_be_bytes().to_vec();
                        p.extend_from_slice(b"bye");
                        write_frame(&m.w, 0x8, &p);
                    }
                    m.done = true;
                    return;
                }
                0x9 => write_frame(&m.w, 0xA, &payload),
                0xA => {}
                _ if !m.done => qclose(inner, m, "bad_message", true),
                _ => {}
            }
        }
    }

    // ---- ランダム対戦の一覧（watch_list.tsと同じ）----
    // 本物にあってここにないもの: 1 IPあたり2件の上限・載せた人の生存確認の期限・同じルームを載せ直したときの置き換え。
    // 本物は見ている人への変化をまとめて送る。ここは変わるたびに一覧の全体を送る。

    fn is_name(s: &str) -> bool {
        (1..=32).contains(&s.chars().count())
            && s.chars().all(higanr_core::room::RoomName::accepts_char)
            && !s.starts_with(' ')
            && !s.ends_with(' ')
    }

    /// `JSON.stringify`と同じエスケープをする。名前は0x20〜0x7Eだけなので`"`と`\`だけでよい。
    fn json_str(s: &str) -> String {
        s.replace('\\', "\\\\").replace('"', "\\\"")
    }

    /// `parsePost`と同じ。割り当てたルーム名の形・名前の文字・同期方式・数の範囲を調べて一覧の1件にする。
    /// 一覧に載せるルーム名は、割り当てたルーム名から作った観戦用のルーム名。
    fn parse_post(rules: &Rules, text: &str, keyed: bool) -> Option<WItem> {
        let list = std::panic::catch_unwind(|| read_flat(text)).ok()?;
        let st = |k: &str| match list.iter().find(|(n, _)| n == k) {
            Some((_, Val::S(v))) => Some(v.clone()),
            _ => None,
        };
        let num = |k: &str| match list.iter().find(|(n, _)| n == k) {
            Some((_, Val::I(v))) => Some(*v),
            _ => None,
        };
        if st("t")? != "post" {
            return None;
        }
        let q = st("room")?;
        if !rules.is_random_room(&q) {
            return None;
        }
        let ticket = st("ticket")?;
        let (p1, p2, mode) = (st("p1")?, st("p2")?, st("mode")?);
        let (delay, watchers, cap) = (num("delay")?, num("watchers")?, num("cap")?);
        let ok = is_name(&p1)
            && is_name(&p2)
            && rules.watch_modes.contains(&mode)
            && (0..=rules.watch_delay_max).contains(&delay)
            && (1..=rules.watch_cap_max).contains(&cap)
            && (0..=cap).contains(&watchers);
        if !ok {
            return None;
        }
        let room = higanr_core::room::RoomName::parse_server_rules(&q)
            .ok()?
            .spectate_of()
            .as_str()
            .to_owned();
        // チケットはそのルームで本当に対戦が成立した証拠になる。なければ載せない。`SEAT_KEY`がないサーバーは全部断る。
        if !matches!(
            judge_ticket(Some(&ticket), &room, unix_ms() / 1000, keyed),
            TicketVerdict::Valid(_)
        ) {
            return None;
        }
        Some(WItem {
            room,
            p1,
            p2,
            mode,
            delay,
            watchers,
            cap,
        })
    }

    /// `WatchList.listMessage`と同じ。一覧の全体を載せた順に書く。キーの順もサーバーと同じにする。
    fn watch_list_text(book: &WatchBook) -> String {
        let items: Vec<String> = book
            .posts
            .iter()
            .filter_map(|p| p.item.as_ref())
            .map(|i| {
                format!(
                    r#"{{"room":"{}","p1":"{}","p2":"{}","mode":"{}","delay":{},"watchers":{},"cap":{}}}"#,
                    i.room,
                    json_str(&i.p1),
                    json_str(&i.p2),
                    i.mode,
                    i.delay,
                    i.watchers,
                    i.cap
                )
            })
            .collect();
        format!(r#"{{"t":"list","items":[{}]}}"#, items.join(","))
    }

    fn broadcast_watch(book: &WatchBook) {
        let text = watch_list_text(book);
        for v in &book.views {
            write_frame(&v.w, 0x1, text.as_bytes());
        }
    }

    fn serve_watch(inner: &Inner, mut s: TcpStream, head: &Head, path: &str) {
        let rules = &inner.rules;
        if head.method != "GET" {
            return respond(&mut s, 405, "", r#"{"error":"method_not_allowed"}"#);
        }
        let rest = path
            .strip_prefix(rules.watch_path_prefix.as_str())
            .unwrap_or("");
        let mut parts = rest.split('/');
        let (Some(seg), Some(kind), None) = (parts.next(), parts.next(), parts.next()) else {
            return respond(&mut s, 404, "", r#"{"error":"not_found"}"#);
        };
        let is_post = kind == rules.watch_post_segment;
        if !is_post && kind != rules.watch_view_segment {
            return respond(&mut s, 404, "", r#"{"error":"not_found"}"#);
        }
        let Some(build) = Rules::build_from_segment(seg) else {
            return respond(&mut s, 400, "", r#"{"error":"bad_build"}"#);
        };
        if !head
            .header("Upgrade")
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        {
            return respond(&mut s, 426, "", r#"{"error":"upgrade_required"}"#);
        }
        if refuse_if_over_limit(inner, &mut s) {
            return;
        }
        let Some(key) = head.header("Sec-WebSocket-Key") else {
            return respond(&mut s, 400, "", "");
        };
        let accept =
            base64(&crate::room_win::sha1(format!("{key}{WS_GUID}").as_bytes()).expect("SHA-1"));
        let id = inner.next_id.fetch_add(1, Ordering::AcqRel);
        {
            let mut watch = lock(&inner.watch);
            let book = watch.entry(build).or_default();
            let hs = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            if s.write_all(hs.as_bytes()).is_err() {
                return;
            }
            let Ok(w) = s.try_clone() else { return };
            let w = Arc::new(Mutex::new(w));
            if is_post {
                inner
                    .seen
                    .watch_post_upgrades
                    .fetch_add(1, Ordering::AcqRel);
                book.posts.push(WPost { id, item: None, w });
            } else {
                inner
                    .seen
                    .watch_view_upgrades
                    .fetch_add(1, Ordering::AcqRel);
                write_frame(&w, 0x1, watch_list_text(book).as_bytes());
                book.views.push(WView { id, w });
            }
        }
        watch_loop(inner, build, id, is_post, &mut s);
        let _ = s.shutdown(Shutdown::Both);
    }

    /// 載せる接続か見る接続の1本を切れるまで読む。載っていた接続が切れたら一覧から外し、見ている人へ一覧を送り直す。
    fn watch_loop(inner: &Inner, build: u32, id: usize, is_post: bool, s: &mut TcpStream) {
        let leave = |inner: &Inner| {
            let mut watch = lock(&inner.watch);
            let Some(book) = watch.get_mut(&build) else {
                return;
            };
            if is_post {
                let listed = book.posts.iter().any(|p| p.id == id && p.item.is_some());
                book.posts.retain(|p| p.id != id);
                if listed {
                    broadcast_watch(book);
                }
            } else {
                book.views.retain(|v| v.id != id);
            }
        };
        loop {
            let Ok((op, payload)) = read_frame(s) else {
                return leave(inner);
            };
            if inner.knobs.deaf.load(Ordering::Acquire) {
                continue;
            }
            let own = |book: &WatchBook| -> Option<Arc<Mutex<TcpStream>>> {
                if is_post {
                    book.posts
                        .iter()
                        .find(|p| p.id == id)
                        .map(|p| Arc::clone(&p.w))
                } else {
                    book.views
                        .iter()
                        .find(|v| v.id == id)
                        .map(|v| Arc::clone(&v.w))
                }
            };
            match op {
                0x1 => {
                    let text = String::from_utf8_lossy(&payload).into_owned();
                    lock(&inner.seen.texts).push(text.clone());
                    let mut watch = lock(&inner.watch);
                    let Some(book) = watch.get_mut(&build) else {
                        return;
                    };
                    let Some(w) = own(book) else { return };
                    if text == inner.rules.ping_text {
                        if !inner.knobs.no_pong.load(Ordering::Acquire) {
                            write_frame(&w, 0x1, inner.rules.pong_text.as_bytes());
                        }
                        continue;
                    }
                    let name = if !is_post {
                        Some("bad_message")
                    } else {
                        on_post_text(inner, book, id, &text)
                    };
                    if let Some(name) = name {
                        write_frame(
                            &w,
                            0x1,
                            format!(r#"{{"t":"error","code":"{name}"}}"#).as_bytes(),
                        );
                        let mut p = inner.rules.close(name).to_be_bytes().to_vec();
                        p.extend_from_slice(name.as_bytes());
                        write_frame(&w, 0x8, &p);
                        drop(watch);
                        return leave(inner);
                    }
                }
                0x8 => {
                    let mut watch = lock(&inner.watch);
                    if let Some(book) = watch.get_mut(&build)
                        && let Some(w) = own(book)
                    {
                        let mut p = 1000u16.to_be_bytes().to_vec();
                        p.extend_from_slice(b"bye");
                        write_frame(&w, 0x8, &p);
                    }
                    drop(watch);
                    lock(&inner.seen.client_closes).push(
                        (payload.len() >= 2).then(|| u16::from_be_bytes([payload[0], payload[1]])),
                    );
                    return leave(inner);
                }
                0x9 => {
                    let mut watch = lock(&inner.watch);
                    if let Some(w) = watch.get_mut(&build).and_then(|b| own(b)) {
                        write_frame(&w, 0xA, &payload);
                    }
                }
                _ => {}
            }
        }
    }

    /// 載せる接続に届いた1通を処理する。断るときは`error`の名前を返し、送るのは呼び出し側。
    /// - `post`: 一覧に載せて`listed`を返す。1つの接続で1回だけ
    /// - `count`: 載せた試合の観戦者の数を変える
    fn on_post_text(
        inner: &Inner,
        book: &mut WatchBook,
        id: usize,
        text: &str,
    ) -> Option<&'static str> {
        let rules = &inner.rules;
        let listed_before = book.posts.iter().any(|p| p.id == id && p.item.is_some());
        if text.starts_with(r#"{"t":"count","watchers":"#) {
            let n: i64 = text
                .trim_start_matches(r#"{"t":"count","watchers":"#)
                .trim_end_matches('}')
                .parse()
                .ok()?;
            let post = book.posts.iter_mut().find(|p| p.id == id)?;
            let item = post.item.as_mut()?;
            if !(0..=item.cap).contains(&n) {
                return Some("bad_message");
            }
            item.watchers = n;
            broadcast_watch(book);
            return None;
        }
        if listed_before {
            return Some("bad_message");
        }
        lock(&inner.seen.posts).push(text.to_owned());
        let keyed = !inner.knobs.no_seat_key.load(Ordering::Acquire);
        let Some(item) = parse_post(rules, text, keyed) else {
            return Some("bad_message");
        };
        if inner.knobs.list_bad.load(Ordering::Acquire) {
            return Some("bad_message");
        }
        let total = book.posts.iter().filter(|p| p.item.is_some()).count();
        if inner.knobs.list_full.load(Ordering::Acquire) || total >= rules.watch_max_total {
            return Some("list_full");
        }
        let post = book.posts.iter().find(|p| p.id == id)?;
        write_frame(&post.w, 0x1, br#"{"t":"listed"}"#);
        if let Some(p) = book.posts.iter_mut().find(|p| p.id == id) {
            p.item = Some(item);
        }
        broadcast_watch(book);
        None
    }

    // ---- ルーム名ごとの一覧（lobby.tsと同じ）----
    // 本物にあってここにないもの: 同じIPからの件数の上限・見る接続の上限・別のIPから同じ試合を載せたときの断り。
    // 時間がたって閉じる処理もない。検査が`expire_lobby`で閉じる。
    // 本物は変化をまとめて送り、割り当てるルーム名に乱数を使う。ここは変わるたびに一覧の全体を送り、ルーム名は連番の16進にする。

    #[derive(Clone)]
    struct LItem {
        /// 観戦用のルーム名（`w.`で始まる）。割り当てたルーム名（`r.`で始まる）から作る。
        room: String,
        p1: String,
        p2: String,
        mode: String,
        delay: i64,
        watch: bool,
        watchers: i64,
        cap: i64,
    }

    enum LKind {
        View,
        Wait { name: String, room: String },
        Play(LItem),
    }

    struct LMember {
        id: usize,
        kind: LKind,
        seq: usize,
        w: Arc<Mutex<TcpStream>>,
    }

    #[derive(Default)]
    struct LobbyBook {
        members: Vec<LMember>,
        next_seq: usize,
        next_room: u64,
    }

    fn lobby_key(build: u32, name: &str) -> String {
        format!("b{build}:{name}")
    }

    /// 一覧の並び順。待機中が先で、その後ろに試合中。それぞれ来た順。
    fn lobby_sorted(book: &LobbyBook) -> Vec<&LMember> {
        let mut waits: Vec<&LMember> = book
            .members
            .iter()
            .filter(|m| matches!(m.kind, LKind::Wait { .. }))
            .collect();
        let mut plays: Vec<&LMember> = book
            .members
            .iter()
            .filter(|m| matches!(m.kind, LKind::Play(_)))
            .collect();
        waits.sort_by_key(|m| m.seq);
        plays.sort_by_key(|m| m.seq);
        waits.extend(plays);
        waits
    }

    /// `Lobby.listMessage`と同じ。キーの順もサーバーと同じにする。
    fn lobby_list_text(book: &LobbyBook) -> String {
        let items: Vec<String> = lobby_sorted(book)
            .iter()
            .map(|m| match &m.kind {
                LKind::Wait { name, room } => format!(
                    r#"{{"kind":"wait","name":"{}","room":"{room}"}}"#,
                    json_str(name)
                ),
                LKind::Play(i) => format!(
                    r#"{{"kind":"play","p1":"{}","p2":"{}","room":"{}","watch":{},"watchers":{},"cap":{},"mode":"{}","delay":{}}}"#,
                    json_str(&i.p1),
                    json_str(&i.p2),
                    i.room,
                    i.watch,
                    i.watchers,
                    i.cap,
                    i.mode,
                    i.delay
                ),
                LKind::View => String::new(),
            })
            .collect();
        format!(r#"{{"t":"list","items":[{}]}}"#, items.join(","))
    }

    fn lobby_broadcast(book: &LobbyBook) {
        let text = lobby_list_text(book);
        for m in &book.members {
            if matches!(m.kind, LKind::View) {
                write_frame(&m.w, 0x1, text.as_bytes());
            }
        }
    }

    /// `closeWith`と同じ。`with_error`なら閉じる前に`error`の文を1通送る。`done`では送らない。
    fn lobby_close(inner: &Inner, w: &Mutex<TcpStream>, name: &str, with_error: bool) {
        if with_error && name != "done" {
            write_frame(
                w,
                0x1,
                format!(r#"{{"t":"error","code":"{name}"}}"#).as_bytes(),
            );
        }
        let mut p = inner.rules.close(name).to_be_bytes().to_vec();
        p.extend_from_slice(name.as_bytes());
        write_frame(w, 0x8, &p);
    }

    fn lobby_items(book: &LobbyBook) -> usize {
        book.members
            .iter()
            .filter(|m| !matches!(m.kind, LKind::View))
            .count()
    }

    fn is_lobby_room(rules: &Rules, name: &str) -> bool {
        name.strip_prefix(rules.lobby_room_prefix.as_str())
            .is_some_and(|hex| {
                hex.len() == rules.lobby_room_hex_len
                    && hex
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
    }

    /// `parseLobbyPost`と同じ。`parse_post`との違いは、割り当てたルーム名が`r.`で始まることと`watch`（観戦を許可しているかどうか）があること。
    fn parse_lobby_post(rules: &Rules, text: &str, keyed: bool) -> Option<(String, LItem)> {
        let list = std::panic::catch_unwind(|| read_flat(text)).ok()?;
        let get = |k: &str| list.iter().find(|(n, _)| n == k).map(|(_, v)| v);
        let st = |k: &str| match get(k) {
            Some(Val::S(v)) => Some(v.clone()),
            _ => None,
        };
        let num = |k: &str| match get(k) {
            Some(Val::I(v)) => Some(*v),
            _ => None,
        };
        let watch = match get("watch") {
            Some(Val::B(b)) => *b,
            _ => return None,
        };
        if st("t")? != "post" {
            return None;
        }
        let r = st("room")?;
        if !is_lobby_room(rules, &r) {
            return None;
        }
        let ticket = st("ticket")?;
        let (p1, p2, mode) = (st("p1")?, st("p2")?, st("mode")?);
        let (delay, watchers, cap) = (num("delay")?, num("watchers")?, num("cap")?);
        let ok = is_name(&p1)
            && is_name(&p2)
            && rules.watch_modes.contains(&mode)
            && (0..=rules.watch_delay_max).contains(&delay)
            && (1..=rules.watch_cap_max).contains(&cap)
            && (0..=cap).contains(&watchers);
        if !ok {
            return None;
        }
        let room = higanr_core::room::RoomName::parse_server_rules(&r)
            .ok()?
            .spectate_of()
            .as_str()
            .to_owned();
        if !matches!(
            judge_ticket(Some(&ticket), &room, unix_ms() / 1000, keyed),
            TicketVerdict::Valid(_)
        ) {
            return None;
        }
        Some((
            r,
            LItem {
                room,
                p1,
                p2,
                mode,
                delay,
                watch,
                watchers,
                cap,
            },
        ))
    }

    /// ルーム名ごとの一覧への接続を受ける（index.tsの入口と`Lobby.fetch`）。
    fn serve_lobby(inner: &Inner, mut s: TcpStream, head: &Head, path: &str) {
        let rules = &inner.rules;
        if head.method != "GET" {
            return respond(&mut s, 405, "", r#"{"error":"method_not_allowed"}"#);
        }
        let rest = path
            .strip_prefix(rules.lobby_path_prefix.as_str())
            .unwrap_or("");
        let mut parts = rest.split('/');
        let (Some(seg), Some(raw), None) = (parts.next(), parts.next(), parts.next()) else {
            return respond(&mut s, 404, "", r#"{"error":"not_found"}"#);
        };
        let Some(build) = Rules::build_from_segment(seg) else {
            return respond(&mut s, 400, "", r#"{"error":"bad_build"}"#);
        };
        // サーバーが割り当てる名前（`w.` `q.` `r.`で始まる）の一覧は作らない。
        let reserved = |n: &str| {
            [
                rules.watch_room_prefix.as_str(),
                rules.random_room_prefix.as_str(),
                rules.lobby_room_prefix.as_str(),
            ]
            .iter()
            .any(|p| n.starts_with(p))
        };
        let Some(name) = rules.normalize(raw).filter(|n| !reserved(n)) else {
            return respond(&mut s, 400, "", r#"{"error":"bad_room_name"}"#);
        };
        if !head
            .header("Upgrade")
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        {
            return respond(&mut s, 426, "", r#"{"error":"upgrade_required"}"#);
        }
        if refuse_if_over_limit(inner, &mut s) {
            return;
        }
        let Some(key) = head.header("Sec-WebSocket-Key") else {
            return respond(&mut s, 400, "", "");
        };
        let accept =
            base64(&crate::room_win::sha1(format!("{key}{WS_GUID}").as_bytes()).expect("SHA-1"));
        let id = inner.next_id.fetch_add(1, Ordering::AcqRel);
        let lkey = lobby_key(build, &name);
        {
            let mut lobbies = lock(&inner.lobbies);
            let book = lobbies.entry(lkey.clone()).or_default();
            let hs = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            if s.write_all(hs.as_bytes()).is_err() {
                return;
            }
            let Ok(w) = s.try_clone() else { return };
            let w = Arc::new(Mutex::new(w));
            inner.seen.lobby_upgrades.fetch_add(1, Ordering::AcqRel);
            write_frame(&w, 0x1, lobby_list_text(book).as_bytes());
            book.members.push(LMember {
                id,
                kind: LKind::View,
                seq: 0,
                w,
            });
        }
        lobby_loop(inner, &lkey, id, &mut s);
        let _ = s.shutdown(Shutdown::Both);
    }

    fn lobby_loop(inner: &Inner, lkey: &str, id: usize, s: &mut TcpStream) {
        let leave = |inner: &Inner| {
            let mut lobbies = lock(&inner.lobbies);
            let Some(book) = lobbies.get_mut(lkey) else {
                return;
            };
            let listed = book
                .members
                .iter()
                .any(|m| m.id == id && !matches!(m.kind, LKind::View));
            book.members.retain(|m| m.id != id);
            if listed {
                lobby_broadcast(book);
            }
        };
        loop {
            let Ok((op, payload)) = read_frame(s) else {
                return leave(inner);
            };
            if inner.knobs.deaf.load(Ordering::Acquire) {
                continue;
            }
            match op {
                0x1 => {
                    let text = String::from_utf8_lossy(&payload).into_owned();
                    lock(&inner.seen.texts).push(text.clone());
                    let mut lobbies = lock(&inner.lobbies);
                    let Some(book) = lobbies.get_mut(lkey) else {
                        return;
                    };
                    let Some(w) = book
                        .members
                        .iter()
                        .find(|m| m.id == id)
                        .map(|m| Arc::clone(&m.w))
                    else {
                        return;
                    };
                    if text == inner.rules.ping_text {
                        if !inner.knobs.no_pong.load(Ordering::Acquire) {
                            write_frame(&w, 0x1, inner.rules.pong_text.as_bytes());
                        }
                        continue;
                    }
                    if let Some(name) = on_lobby_text(inner, book, id, &text) {
                        lobby_close(inner, &w, name, true);
                        drop(lobbies);
                        return leave(inner);
                    }
                }
                0x8 => {
                    let lobbies = lock(&inner.lobbies);
                    if let Some(m) = lobbies
                        .get(lkey)
                        .and_then(|b| b.members.iter().find(|m| m.id == id))
                    {
                        let mut p = 1000u16.to_be_bytes().to_vec();
                        p.extend_from_slice(b"bye");
                        write_frame(&m.w, 0x8, &p);
                    }
                    drop(lobbies);
                    lock(&inner.seen.client_closes).push(
                        (payload.len() >= 2).then(|| u16::from_be_bytes([payload[0], payload[1]])),
                    );
                    return leave(inner);
                }
                0x9 => {
                    let lobbies = lock(&inner.lobbies);
                    if let Some(m) = lobbies
                        .get(lkey)
                        .and_then(|b| b.members.iter().find(|m| m.id == id))
                    {
                        write_frame(&m.w, 0xA, &payload);
                    }
                }
                _ => {}
            }
        }
    }

    /// 一覧の接続に届いた1通を処理する（`webSocketMessage`）。断るときは`error`の名前を返し、閉じるのは呼び出し側。
    fn on_lobby_text(
        inner: &Inner,
        book: &mut LobbyBook,
        id: usize,
        text: &str,
    ) -> Option<&'static str> {
        let rules = &inner.rules;
        let full = |rest: usize| {
            inner.knobs.lobby_full.load(Ordering::Acquire) || rest >= rules.lobby_max_total
        };
        let i = book.members.iter().position(|m| m.id == id)?;
        let is_view = matches!(book.members[i].kind, LKind::View);
        if is_view && text.starts_with(r#"{"t":"create""#) {
            lock(&inner.seen.lobby_creates).push(text.to_owned());
            let list = std::panic::catch_unwind(|| read_flat(text)).ok();
            let name = list.and_then(|l| {
                l.into_iter().find_map(|(k, v)| match v {
                    Val::S(n) if k == "name" => Some(n),
                    _ => None,
                })
            });
            let Some(name) = name.filter(|n| is_name(n)) else {
                return Some("bad_message");
            };
            if full(lobby_items(book)) {
                return Some("list_full");
            }
            book.next_room += 1;
            let room = format!(
                "{}{:0width$x}",
                rules.lobby_room_prefix,
                book.next_room,
                width = rules.lobby_room_hex_len
            );
            book.next_seq += 1;
            let m = &mut book.members[i];
            write_frame(
                &m.w,
                0x1,
                format!(r#"{{"t":"created","room":"{room}"}}"#).as_bytes(),
            );
            m.kind = LKind::Wait { name, room };
            m.seq = book.next_seq;
            lobby_broadcast(book);
            return None;
        }
        if is_view && text.starts_with(r#"{"t":"post""#) {
            lock(&inner.seen.lobby_posts).push(text.to_owned());
            let keyed = !inner.knobs.no_seat_key.load(Ordering::Acquire);
            let Some((r, item)) = parse_lobby_post(rules, text, keyed) else {
                return Some("bad_message");
            };
            // 同じルームで待っていた人の行は試合が始まったので外す。同じ試合をもう一度載せたときは前の行と置き換える。
            let gone: Vec<usize> = book
                .members
                .iter()
                .filter(|m| match &m.kind {
                    LKind::Wait { room, .. } => *room == r,
                    LKind::Play(p) => p.room == item.room,
                    LKind::View => false,
                })
                .map(|m| m.id)
                .collect();
            let rest = lobby_items(book) - gone.len();
            if full(rest) {
                return Some("list_full");
            }
            for m in book.members.iter().filter(|m| gone.contains(&m.id)) {
                lobby_close(inner, &m.w, "done", false);
            }
            book.members.retain(|m| !gone.contains(&m.id));
            book.next_seq += 1;
            let seq = book.next_seq;
            let m = book.members.iter_mut().find(|m| m.id == id)?;
            write_frame(&m.w, 0x1, br#"{"t":"listed"}"#);
            m.kind = LKind::Play(item);
            m.seq = seq;
            lobby_broadcast(book);
            return None;
        }
        if let LKind::Play(item) = &mut book.members[i].kind
            && let Some(n) = text
                .strip_prefix(r#"{"t":"count","watchers":"#)
                .and_then(|t| t.strip_suffix('}'))
                .and_then(|t| t.parse::<i64>().ok())
        {
            if !(0..=item.cap).contains(&n) {
                return Some("bad_message");
            }
            item.watchers = n;
            lobby_broadcast(book);
            return None;
        }
        Some("bad_message")
    }

    fn read_loop(inner: &Inner, name: &str, id: usize, s: &mut TcpStream) {
        loop {
            let Ok((op, payload)) = read_frame(s) else {
                return gone(inner, name, id);
            };
            if inner.knobs.deaf.load(Ordering::Acquire) {
                continue;
            }
            match op {
                0x1 => on_text(inner, name, id, &String::from_utf8_lossy(&payload)),
                0x8 => {
                    let code =
                        (payload.len() >= 2).then(|| u16::from_be_bytes([payload[0], payload[1]]));
                    lock(&inner.seen.client_closes).push(code);
                    let mut rooms = lock(&inner.rooms);
                    if let Some(m) = rooms
                        .get_mut(name)
                        .and_then(|r| r.iter_mut().find(|m| m.id == id))
                        && !m.done
                    {
                        let mut p = 1000u16.to_be_bytes().to_vec();
                        p.extend_from_slice(b"bye");
                        write_frame(&m.w, 0x8, &p);
                    }
                    drop(rooms);
                    return gone(inner, name, id);
                }
                0x9 => {
                    let rooms = lock(&inner.rooms);
                    if let Some(m) = rooms.get(name).and_then(|r| r.iter().find(|m| m.id == id)) {
                        write_frame(&m.w, 0xA, &payload);
                    }
                }
                0xA => {}
                _ => {
                    let mut rooms = lock(&inner.rooms);
                    if let Some(room) = rooms.get_mut(name) {
                        fail(inner, room, id, "bad_message");
                    }
                }
            }
        }
    }

    fn idx(room: &[Member], id: usize) -> Option<usize> {
        room.iter().position(|m| m.id == id)
    }

    fn on_text(inner: &Inner, name: &str, id: usize, text: &str) {
        let rules = &inner.rules;
        lock(&inner.seen.texts).push(text.to_owned());
        let mut rooms = lock(&inner.rooms);
        let Some(room) = rooms.get_mut(name) else {
            return;
        };
        let Some(i) = idx(room, id) else { return };
        // pingは文字列が完全に一致したときだけ自動で返答する（`setWebSocketAutoResponse`）。閉じた後の接続にも返す。
        if text == rules.ping_text {
            if !inner.knobs.no_pong.load(Ordering::Acquire) {
                room[i].last_ping = Some(Instant::now());
                send_text(&room[i], &rules.pong_text);
            }
            return;
        }
        if room[i].done {
            return;
        }
        // 成立の後に送ってよいのはpingだけ。ほかが来たら2人とも閉じる。
        if room[i].held.is_some() {
            return fail(inner, room, id, "bad_message");
        }
        if text.len() > rules.message_max_bytes {
            return fail(inner, room, id, "too_large");
        }
        // 観戦を断る文。観戦用のルームのhostが`offer`の前に1回だけ送れる。待っているguestは`refused`（4403）で閉じ、hostは残す。
        if text == higanr_core::room::REFUSE_TEXT {
            let ok = room[i].side == Side::Offer
                && room[i].code.is_none()
                && !room[i].refused
                && name.starts_with(rules.watch_room_prefix.as_str());
            if !ok {
                return fail(inner, room, id, "bad_message");
            }
            room[i].refused = true;
            for g in room
                .iter_mut()
                .filter(|m| !m.done && m.side == Side::Answer)
            {
                close_with(inner, g, "refused", true);
            }
            return;
        }
        let parsed = [("offer", Side::Offer), ("answer", Side::Answer)]
            .into_iter()
            .find_map(|(t, side)| {
                text.strip_prefix(&format!(r#"{{"t":"{t}","code":""#))
                    .and_then(|r| r.strip_suffix(r#""}"#))
                    .filter(|c| !c.contains(['"', '\\']))
                    .map(|c| (side, c.to_owned()))
            });
        let Some((kind, code)) = parsed else {
            return fail(inner, room, id, "bad_message");
        };
        if let Some(bad) = rules.check_code(&code) {
            return fail(inner, room, id, bad);
        }
        let now = Instant::now();
        match kind {
            Side::Offer => {
                if room[i].side != Side::Offer || room[i].code.is_some() || room[i].refused {
                    return fail(inner, room, id, "bad_message");
                }
                room[i].code = Some(code);
                try_match(inner, room, now);
            }
            Side::Answer => {
                if room[i].side != Side::Answer || !room[i].got_peer {
                    return fail(inner, room, id, "bad_message");
                }
                let Some(h) = room.iter().position(|m| !m.done && m.side == Side::Offer) else {
                    return fail(inner, room, id, "peer_left");
                };
                send_text(&room[h], &format!(r#"{{"t":"peer","code":"{code}"}}"#));
                if room[i].watch {
                    close_with(inner, &mut room[h], "done", false);
                    close_with(inner, &mut room[i], "done", false);
                } else {
                    // 対戦のルームは2人を残してルーム名を使用中にする。
                    room[h].held = Some(now);
                    room[i].held = Some(now);
                }
            }
        }
    }

    /// room.tsの`tryMatch`と同じ。2人が揃っていればguestへhostのコード（`peer`）を渡し、hostへ`matched`を送る。
    /// 対戦のルームでは両方にチケットも載せる（`SEAT_KEY`があるとき）。
    fn try_match(inner: &Inner, room: &mut [Member], now: Instant) {
        let h = room.iter().position(|m| !m.done && m.side == Side::Offer);
        let g = room.iter().position(|m| !m.done && m.side == Side::Answer);
        let (Some(h), Some(g)) = (h, g) else { return };
        let Some(code) = room[h].code.clone() else {
            return;
        };
        if room[g].got_peer {
            return;
        }
        let first = !room[h].matched;
        if first {
            let a = ttl(&inner.knobs.answer_ttl_ms, inner.rules.answer_ttl_ms);
            let by_answer = now + Duration::from_millis(a);
            if by_answer < room[h].deadline {
                room[h].deadline = by_answer;
                room[h].deadline_unix_ms = unix_ms() + a;
            }
            room[h].matched = true;
            if !room[h].watch {
                room[h].issued = Some(unix_ms() / 1000);
            }
        }
        // 観戦用のルームではanswerの期限を観戦者ごとに決める。過ぎた観戦者だけを閉じてhostは次の観戦者を待つ。
        let (deadline, unix) = if room[h].watch {
            let w = ttl(
                &inner.knobs.watch_answer_ttl_ms,
                inner.rules.watch_answer_ttl_ms,
            );
            let by = now + Duration::from_millis(w);
            if by < room[h].deadline {
                (by, unix_ms() + w)
            } else {
                (room[h].deadline, room[h].deadline_unix_ms)
            }
        } else {
            (room[h].deadline, room[h].deadline_unix_ms)
        };
        room[g].deadline = deadline;
        room[g].deadline_unix_ms = unix;
        room[g].got_peer = true;
        let ttl_secs = inner.rules.ticket_ttl_secs;
        let ticket_of = |m: &Member| -> String {
            match (&m.wname, room[h].issued) {
                (Some(w), Some(i)) => format!(r#","ticket":"{}""#, mint(w, i, ttl_secs)),
                _ => String::new(),
            }
        };
        let (gt, ht) = (ticket_of(&room[g]), ticket_of(&room[h]));
        send_text(&room[g], &format!(r#"{{"t":"peer","code":"{code}"{gt}}}"#));
        if first {
            send_text(
                &room[h],
                &format!(
                    r#"{{"t":"matched","expires_at":{}{ht}}}"#,
                    room[h].deadline_unix_ms / 1000
                ),
            );
        }
    }

    /// room.tsの`closeStaleHeld`と同じ。成立した後の接続で最後のpingが古いもの（pingがまだなければ成立の時刻で見る）を`expired`で閉じる。
    /// もう1人は`peer_left`で閉じる。
    fn close_stale_held(inner: &Inner, room: &mut [Member], now: Instant) {
        let limit =
            Duration::from_millis(ttl(&inner.knobs.held_stale_ms, inner.rules.held_stale_ms));
        let stale = |m: &Member| {
            m.held.is_some_and(|h| {
                let last = m.last_ping.map_or(h, |p| p.max(h));
                now.saturating_duration_since(last) > limit
            })
        };
        let marks: Vec<bool> = room.iter().map(|m| !m.done && stale(m)).collect();
        if !marks.contains(&true) {
            return;
        }
        for (m, was_stale) in room.iter_mut().zip(marks) {
            if m.done || m.held.is_none() {
                continue;
            }
            close_with(
                inner,
                m,
                if was_stale { "expired" } else { "peer_left" },
                true,
            );
        }
    }

    /// room.tsの`expireIfDue`と同じ。期限を過ぎた接続を閉じる。成立した後の接続は閉じない。
    fn expire_if_due(inner: &Inner, room: &mut [Member], now: Instant) -> bool {
        // 観戦用のルーム: answerの期限を過ぎた観戦者だけを閉じてhostは残す。
        if let Some(h) = room
            .iter()
            .position(|m| !m.done && m.side == Side::Offer && m.watch)
            && now < room[h].deadline
        {
            let mut any = false;
            for m in room
                .iter_mut()
                .filter(|m| !m.done && m.side == Side::Answer && now >= m.deadline)
            {
                close_with(inner, m, "expired", true);
                any = true;
            }
            return any;
        }
        let waiting = |m: &Member| !m.done && m.held.is_none();
        let Some(d) = room.iter().filter(|m| waiting(m)).map(|m| m.deadline).min() else {
            return false;
        };
        if now < d {
            return false;
        }
        for m in room.iter_mut().filter(|m| waiting(m)) {
            close_with(inner, m, "expired", true);
        }
        true
    }

    /// room.tsの`fail`。
    fn fail(inner: &Inner, room: &mut [Member], id: usize, name: &str) {
        let Some(i) = idx(room, id) else { return };
        close_with(inner, &mut room[i], name, true);
        after_leave(inner, room, i);
    }

    /// room.tsの`gone`。
    fn gone(inner: &Inner, name: &str, id: usize) {
        let mut rooms = lock(&inner.rooms);
        let Some(room) = rooms.get_mut(name) else {
            return;
        };
        let Some(i) = idx(room, id) else { return };
        if room[i].done {
            return;
        }
        room[i].done = true;
        after_leave(inner, room, i);
    }

    /// room.tsの`afterLeave`と同じ。1人が抜けたときにもう1人を閉じるかどうかを決める。
    /// 観戦用のルームではguestが抜けてもhostを閉じない。次の観戦者へ同じコードを渡すため。成立した後はどちらが抜けてももう1人を閉じる。
    fn after_leave(inner: &Inner, room: &mut [Member], i: usize) {
        let (side, got_peer, watch, held) = (
            room[i].side,
            room[i].got_peer,
            room[i].watch,
            room[i].held.is_some(),
        );
        for (j, other) in room.iter_mut().enumerate() {
            if j == i || other.done {
                continue;
            }
            if side == Side::Offer || (got_peer && !watch) || held {
                close_with(inner, other, "peer_left", true);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn accept_matches_the_rfc6455_example() {
            let got = base64(
                &crate::room_win::sha1(format!("dGhlIHNhbXBsZSBub25jZQ=={WS_GUID}").as_bytes())
                    .unwrap(),
            );
            assert_eq!(got, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
            assert_eq!(base64(b"f"), "Zg==");
            assert_eq!(base64(b"fo"), "Zm8=");
            assert_eq!(base64(b"foo"), "Zm9v");
        }

        #[test]
        fn rules_are_read_from_the_fixture() {
            let r = Rules::load();
            assert_eq!(r.path_prefix, "/v0/rooms/");
            assert_eq!(r.random_path_prefix, "/v0/random/");
            assert_eq!(r.random_room_prefix, "q.");
            assert_eq!(r.random_room_hex_len, 30);
            assert_eq!(r.random_queue_ttl_ms, 600_000);
            assert_eq!(r.random_room_ttl_ms, 60_000);
            for (seg, want) in [
                ("0", Some(0)),
                ("403920", Some(403_920)),
                ("4294967295", Some(u32::MAX)),
                ("4294967296", None),
                ("", None),
                ("00", None),
                ("01", None),
                ("-1", None),
                ("1.5", None),
                ("abc", None),
                ("12345678901", None),
            ] {
                assert_eq!(Rules::build_from_segment(seg), want, "{seg:?}");
            }
            assert!(r.is_random_room(&format!("q.{}", "ab01".repeat(7) + "cd")));
            for not in ["q.", "q.xyz", "room", &format!("w.{}", "a".repeat(30))] {
                assert!(!r.is_random_room(not), "{not}");
            }
            assert_eq!(r.close("done"), 1000);
            assert_eq!(r.close("bad_message"), 4400);
            assert_eq!(r.close("expired"), 4408);
            assert_eq!(r.close("peer_left"), 4410);
            assert_eq!(r.close("too_large"), 4413);
            assert_eq!(r.close("bad_code"), 4422);
            assert_eq!(r.close("list_full"), 4429);
            assert_eq!(r.close("refused"), 4403);
            assert_eq!(r.closes.len(), 8);
            assert_eq!(r.room_ttl_ms, 600_000);
            assert_eq!(r.answer_ttl_ms, 60_000);
            assert_eq!(r.held_stale_ms, 90_000);
            assert_eq!(
                (r.http_room_in_use.as_str(), r.http_room_full.as_str()),
                ("room_in_use", "room_full")
            );
            assert_eq!(r.ping_text, r#"{"t":"ping"}"#);
            assert_eq!(r.normalize("Room-1_X").as_deref(), Some("room-1_x"));
            assert_eq!(r.normalize(&"a".repeat(33)), None);
            assert_eq!(r.normalize("%E8%8A%B1-A").as_deref(), Some("花-a"));
            assert_eq!(r.normalize("%e8%8a%b1-a").as_deref(), Some("花-a"));
            assert_eq!(r.normalize("%20%E3%80%80x%20").as_deref(), Some("x"));
            assert_eq!(
                r.normalize(&"%E9%83%A8".repeat(32)).as_deref(),
                Some(&*"部".repeat(32))
            );
            assert_eq!(r.normalize(&"%E9%83%A8".repeat(33)), None);
            assert_eq!(
                r.normalize(&"%F0%A0%AE%B7".repeat(32)).map(|k| k.len()),
                Some(128)
            );
            for bad in [
                "%",
                "%E",
                "%ZZ",
                "%E8%8A",
                "%ED%A0%80",
                "%C0%AF",
                "%20",
                "%E3%80%80",
                "a%2Fb",
                "a%00b",
                "a%7Fb",
                "a%C2%85b",
                "..",
            ] {
                assert_eq!(r.normalize(bad), None, "{bad}");
            }
            assert_eq!(
                r.normalize(&format!("{}a", "%F0%A0%AE%B7".repeat(32))),
                None,
                "129 B"
            );
            assert_eq!(r.check_code(""), Some("bad_code"));
            assert_eq!(r.check_code(&"A".repeat(1025)), Some("too_large"));
            assert_eq!(r.check_code("Ab-_9"), None);
        }
    }
}

#[cfg(test)]
mod tests {
    //! `#[ignore]`の付いた検査は、偽サーバー（`fake`）と本物のWinHTTP・スレッドを使い実際の時間がかかる。全件の検査で`--ignored`を付けて実行する。
    //! 外へは接続しない（`127.0.0.1`と`Proxy::Direct`）。
    use super::fake::FakeServer;
    use super::*;
    use higanr_core::room::{
        Failure, PING_INTERVAL_MS, PONG_TIMEOUT_MS, ROOM_GREETING_TIMEOUT_MS, Why,
    };
    use std::net::TcpListener;

    // ---- 部品 ----

    #[test]
    fn only_the_list_connections_take_messages_larger_than_a_room_message() {
        use higanr_core::lobby::LobbyRoom;
        use higanr_core::wire::Mode;
        let max = |m: usize| assert!(m > MESSAGE_MAX_BYTES, "{m}");
        max(LOBBY_LIST_MAX_BYTES);
        max(WATCH_LIST_MAX_BYTES);
        assert_eq!(Machine::message_max(&RoomClient::new()), MESSAGE_MAX_BYTES);
        assert_eq!(Machine::message_max(&QueueClient::new()), MESSAGE_MAX_BYTES);
        assert_eq!(
            Machine::message_max(&LobbyClient::new()),
            LOBBY_LIST_MAX_BYTES
        );
        assert_eq!(
            Machine::message_max(&ViewClient::new()),
            WATCH_LIST_MAX_BYTES
        );
        let name = WatchName::lossy("a");
        let post = LobbyPosting {
            room: LobbyRoom::parse(&format!("r.{:030x}", 1u8)).unwrap(),
            p1: name,
            p2: name,
            mode: Mode::Delay,
            delay: 0,
            watch: true,
            cap: 1,
            ticket: SeatTicket::parse(&format!("1.1.{}", "A".repeat(43))).unwrap(),
        };
        // ルーム名ごとの一覧に載せる接続にも一覧の全体が届く。
        assert_eq!(
            Machine::message_max(&HostClient::new_lobby(post, 0)),
            LOBBY_LIST_MAX_BYTES
        );
    }

    #[test]
    fn base_is_split_into_scheme_host_and_port() {
        let b = |secure, host: &str, port| Base {
            secure,
            host: host.into(),
            port,
        };
        assert_eq!(
            Base::parse("wss://room.example.workers.dev"),
            Ok(b(true, "room.example.workers.dev", 443))
        );
        assert_eq!(
            Base::parse("WSS://Room.example.dev/"),
            Ok(b(true, "Room.example.dev", 443))
        );
        assert_eq!(
            Base::parse("ws://127.0.0.1:8787"),
            Ok(b(false, "127.0.0.1", 8787))
        );
        assert_eq!(Base::parse("ws://localhost"), Ok(b(false, "localhost", 80)));
        assert_eq!(Base::parse("wss://a.dev:8443/"), Ok(b(true, "a.dev", 8443)));
        for (bad, why) in [
            ("https://a.dev", BaseError::Scheme),
            ("a.dev", BaseError::Scheme),
            ("ws:/a.dev", BaseError::Scheme),
            ("", BaseError::Scheme),
            ("wss://", BaseError::Host),
            ("wss://:443", BaseError::Host),
            ("wss://a b.dev", BaseError::Host),
            ("wss://[::1]:80", BaseError::Host),
            ("wss://a:b:80", BaseError::Host),
            ("wss://a.dev:", BaseError::Port),
            ("wss://a.dev:0", BaseError::Port),
            ("wss://a.dev:65536", BaseError::Port),
            ("wss://a.dev:+80", BaseError::Port),
            ("wss://a.dev/v0", BaseError::Path),
            ("wss://a.dev//", BaseError::Path),
            ("wss://a.dev?x=1", BaseError::Path),
        ] {
            assert_eq!(Base::parse(bad), Err(why), "{bad:?}");
        }
        let ep = b(false, "127.0.0.1", 1).endpoint(RoomName::parse("Room-A").unwrap().path());
        assert_eq!(ep.path, "/v0/rooms/Room-A");
        let ep =
            b(false, "127.0.0.1", 1).endpoint(RoomName::parse_server_rules("花 A").unwrap().path());
        assert_eq!(ep.path, "/v0/rooms/%E8%8A%B1%20A");
        let ep = b(false, "127.0.0.1", 1).endpoint(random_path(403_920, None));
        assert_eq!(ep.path, "/v0/random/403920");
    }

    #[test]
    fn roles_map_to_code_sides() {
        assert_eq!(code_side(Role::Offer), CodeSide::Offer);
        assert_eq!(code_side(Role::Answer), CodeSide::Answer);
    }

    #[test]
    fn product_timeouts_follow_the_constants() {
        let t = product_timeouts();
        assert_eq!(
            [t.resolve_ms, t.connect_ms, t.send_ms, t.response_ms],
            [OPEN_TIMEOUT_MS; 4]
        );
        assert_eq!(t.close_wait_ms, CLOSE_WAIT_MS);
        assert_eq!(
            RoomOptions::product(Base::parse("wss://a.dev").unwrap()).proxy,
            Proxy::Automatic
        );
    }

    // ---- 組み上がり: ツール ----

    fn test_timeouts() -> Timeouts {
        Timeouts {
            resolve_ms: 2_000,
            connect_ms: 2_000,
            send_ms: 2_000,
            response_ms: 2_000,
            close_wait_ms: 500,
        }
    }

    fn opts_for(base: &str) -> RoomOptions {
        RoomOptions {
            base: Base::parse(base).unwrap(),
            proxy: Proxy::Direct,
            timeouts: test_timeouts(),
        }
    }

    /// ルーム名は`parse_server_rules`で検証する。DLLが利用者の入力に使う`parse`は日本語の名前を断る。
    /// サーバーは日本語も受け付けるので、エンコードと400の扱いを検査できるようにこちらを使う。
    fn start(f: &FakeServer, room: &str) -> RoomConn {
        RoomConn::start(
            &opts_for(&f.base()),
            &RoomName::parse_server_rules(room).unwrap(),
        )
        .unwrap()
    }

    /// `stop`がtrueになるまで`poll`を繰り返し、集めたイベントを返す。`offset_ms`だけ進めた時刻を渡す。`limit`を過ぎたら検査を失敗させる。
    fn pump(
        c: &mut RoomConn,
        offset_ms: u64,
        limit: Duration,
        stop: impl Fn(&[Event]) -> bool,
    ) -> Vec<Event> {
        let t0 = Instant::now();
        let mut evs = Vec::new();
        loop {
            let mut now = c.now();
            now.ms += offset_ms;
            evs.extend(c.poll_at(now));
            if stop(&evs) {
                return evs;
            }
            assert!(
                t0.elapsed() < limit,
                "{limit:?} の内に終わらない。出来事 {evs:?}・状態 {:?}",
                c.state()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn failure_of(evs: &[Event]) -> Option<Failure> {
        evs.iter().find_map(|e| match e {
            Event::Failed(f) => Some(*f),
            _ => None,
        })
    }

    fn has_failed(evs: &[Event]) -> bool {
        failure_of(evs).is_some()
    }

    fn wait_failure(c: &mut RoomConn) -> Failure {
        let evs = pump(c, 0, Duration::from_secs(5), has_failed);
        failure_of(&evs).unwrap()
    }

    fn joined_as(evs: &[Event], role: Role) -> bool {
        evs.iter()
            .any(|e| matches!(e, Event::Joined { role: r, .. } if *r == role))
    }

    fn peer_code(evs: &[Event]) -> Option<String> {
        evs.iter().find_map(|e| match e {
            Event::PeerCode(c) => Some(c.clone()),
            _ => None,
        })
    }

    fn wait_state(c: &mut RoomConn, want: State) -> Vec<Event> {
        let t0 = Instant::now();
        let mut evs = Vec::new();
        while c.state() != want {
            evs.extend(c.poll());
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "{want:?} にならない。状態 {:?}・出来事 {evs:?}",
                c.state()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        evs
    }

    fn assert_joins<M: Machine>(c: &mut Conn<M>, limit: Duration) -> Duration {
        let t0 = Instant::now();
        assert!(c.join_within(limit), "{limit:?} の内にスレッドが終わらない");
        t0.elapsed()
    }

    // 偽の接続コード。
    const OFFER_CODE: &str = "HRo1-OfferSide_Code";
    const ANSWER_CODE: &str = "HRa1-AnswerSide_Code";

    // ---- 組み上がり: 手順が通る ----

    /// 2人がコードを渡し合って成立し、片方が手放すともう片方も失敗にならずに終わるまでを見る。
    /// `offer_first`: 始める側が`offer`を送ってから返す側が来るかどうか。falseなら返す側が先に来て待つ
    fn trade(offer_first: bool) {
        let f = FakeServer::start();
        let mut a = start(&f, "Trade-Room");
        let evs = wait_state(&mut a, State::NeedOwnCode);
        assert!(
            joined_as(&evs, Role::Offer),
            "先に来た方が始める側: {evs:?}"
        );
        if offer_first {
            a.submit_code(OFFER_CODE).unwrap();
            wait_state(&mut a, State::AwaitMatched);
        }
        let mut b = start(&f, "trade-room");
        let evs = pump(&mut b, 0, Duration::from_secs(5), |e| {
            joined_as(e, Role::Answer)
        });
        assert!(peer_code(&evs).is_none() || offer_first);
        if !offer_first {
            assert_eq!(b.state(), State::AwaitPeerCode);
            a.submit_code(OFFER_CODE).unwrap();
        }
        let evs_b = wait_state(&mut b, State::NeedOwnCode);
        let all_b: Vec<Event> = evs.into_iter().chain(evs_b).collect();
        assert_eq!(peer_code(&all_b).as_deref(), Some(OFFER_CODE));
        assert_eq!(
            b.submit_code(ANSWER_CODE),
            Ok(()),
            "返す側の Ok = answer を渡し終えた（§5-2 の (2) で P2P を始める時点）"
        );
        let evs_a = pump(&mut a, 0, Duration::from_secs(5), |e| {
            e.contains(&Event::Held)
        });
        assert_eq!(peer_code(&evs_a).as_deref(), Some(ANSWER_CODE));
        assert!(
            evs_a.iter().any(|e| matches!(e, Event::Matched { .. })),
            "始める側は matched を受ける: {evs_a:?}"
        );
        let evs_b = pump(&mut b, 0, Duration::from_secs(5), |e| {
            e.contains(&Event::Held)
        });
        assert!(!has_failed(&evs_a) && !has_failed(&evs_b));
        // 成立の後も2人は残る。同じルーム名の3人目は使用中で断られる。
        std::thread::sleep(Duration::from_millis(50));
        let evs: Vec<Event> = [a.poll(), b.poll()].concat();
        assert!(evs.is_empty(), "{evs:?}");
        assert_eq!((a.state(), b.state()), (State::Holding, State::Holding));
        let mut third = start(&f, "TRADE-ROOM");
        assert_eq!(wait_failure(&mut third), Failure::RoomInUse);
        // 始める側が手放すとサーバーが返す側も閉じる。返す側は失敗にならずに終わる。
        a.cancel();
        let evs_b = pump(&mut b, 0, Duration::from_secs(5), |e| {
            e.contains(&Event::Done)
        });
        assert!(!has_failed(&evs_b), "{evs_b:?}");
        assert!(a.is_finished() && b.is_finished());
        assert_joins(&mut a, Duration::from_secs(3));
        assert_joins(&mut b, Duration::from_secs(3));
        assert_joins(&mut third, Duration::from_secs(3));
        // ルームが空いたので次の人は始める側になる。
        let mut next = start(&f, "trade-room");
        let evs = wait_state(&mut next, State::NeedOwnCode);
        assert!(joined_as(&evs, Role::Offer), "{evs:?}");
        next.cancel();
        assert_joins(&mut next, Duration::from_secs(3));
        let offer = format!(r#"{{"t":"offer","code":"{OFFER_CODE}"}}"#);
        let answer = format!(r#"{{"t":"answer","code":"{ANSWER_CODE}"}}"#);
        assert_eq!(f.texts_matching(|t| t == offer), 1);
        assert_eq!(f.texts_matching(|t| t == answer), 1);
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn two_clients_trade_codes_and_finish() {
        trade(true);
        trade(false);
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn japanese_room_names_reach_the_server_as_encoded() {
        let f = FakeServer::start();
        let name_a = "花映塚 Room #1?";
        let name_b = "花映塚 room #1?";
        let mut a = start(&f, name_a);
        let evs = wait_state(&mut a, State::NeedOwnCode);
        assert!(joined_as(&evs, Role::Offer), "{evs:?}");
        let mut b = start(&f, name_b);
        let evs = pump(&mut b, 0, Duration::from_secs(5), |e| {
            joined_as(e, Role::Answer)
        });
        assert!(
            joined_as(&evs, Role::Answer),
            "大小だけ違う日本語の名は同じルーム"
        );
        // 届いたパスはこちらが作ったパスと1文字も違わない。
        let want: Vec<String> = [name_a, name_b]
            .iter()
            .map(|n| RoomName::parse_server_rules(n).unwrap().path())
            .collect();
        assert_eq!(
            want[0],
            "/v0/rooms/%E8%8A%B1%E6%98%A0%E5%A1%9A%20Room%20%231%3F"
        );
        assert_eq!(*f.seen.paths.lock().unwrap(), want);
        a.cancel();
        b.cancel();
        assert_joins(&mut a, Duration::from_secs(3));
        assert_joins(&mut b, Duration::from_secs(3));

        // ASCIIでない名前の長さはこちらでは調べられない。長すぎるときはサーバーが400で断る。
        let long = "部".repeat(33);
        assert!(RoomName::parse_server_rules(&long).is_ok());
        let mut c = start(&f, &long);
        assert_eq!(wait_failure(&mut c), Failure::BadRoomName);
        assert_joins(&mut c, Duration::from_secs(3));
    }

    #[test]
    fn client_id_is_drawn_once_per_process() {
        let a = client_id().expect("OS の乱数が引ける");
        assert_ne!(a, [0u8; CLIENT_ID_BYTES]);
        assert_eq!(client_id(), Some(a));
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn every_join_carries_the_same_client_id() {
        let f = FakeServer::start();
        // 同じルームに入り直しても別のルームに入っても同じ値を送る。
        let mut a = start(&f, "cid-a");
        wait_state(&mut a, State::NeedOwnCode);
        a.cancel();
        assert_joins(&mut a, Duration::from_secs(3));
        let mut b = start(&f, "cid-a");
        wait_state(&mut b, State::NeedOwnCode);
        let mut c = start(&f, "cid-b");
        wait_state(&mut c, State::NeedOwnCode);
        let queries = f.seen.queries.lock().unwrap().clone();
        let ids: Vec<&str> = queries
            .iter()
            .map(|q| {
                let h = q.strip_prefix("cid=").expect("問いは cid だけ");
                assert!(
                    h.len() == 2 * CLIENT_ID_BYTES
                        && h.bytes()
                            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
                    "16 進小文字 32 文字: {h}"
                );
                h
            })
            .collect();
        assert_eq!(ids.len(), 3);
        assert!(ids.iter().all(|i| *i == ids[0]), "{ids:?}");
        b.cancel();
        c.cancel();
        assert_joins(&mut b, Duration::from_secs(3));
        assert_joins(&mut c, Duration::from_secs(3));
    }

    // ---- 組み上がり: 断り ----

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn refusals_become_failures() {
        let html = "<html><body>error code: 1027</body></html>";
        let cases: Vec<(u16, String, Failure)> = vec![
            (
                404,
                r#"{"error":"not_found"}"#.into(),
                Failure::Unresponsive(Why::HttpStatus(404)),
            ),
            (
                426,
                r#"{"error":"upgrade_required"}"#.into(),
                Failure::Unresponsive(Why::HttpStatus(426)),
            ),
            (
                500,
                String::new(),
                Failure::Unresponsive(Why::HttpStatus(500)),
            ),
            (
                503,
                html.into(),
                Failure::Unresponsive(Why::HttpStatus(503)),
            ),
            (
                409,
                html.into(),
                Failure::Unresponsive(Why::NotOurBody(409)),
            ),
            (
                429,
                html.into(),
                Failure::Unresponsive(Why::NotOurBody(429)),
            ),
            (
                400,
                r#"{"error":"bad_room_name"}"#.into(),
                Failure::BadRoomName,
            ),
            (400, r#"{"error":"bad_ticket"}"#.into(), Failure::BadTicket),
            (409, r#"{"error":"room_full"}"#.into(), Failure::RoomFull),
            (409, r#"{"error":"room_in_use"}"#.into(), Failure::RoomInUse),
            (
                429,
                r#"{"error":"rate_limited","retry_after":7}"#.into(),
                Failure::RateLimited {
                    retry_after_secs: 7,
                },
            ),
        ];
        let f = FakeServer::start();
        for (status, body, want) in cases {
            *f.knobs.forced.lock().unwrap() = Some((status, body.clone()));
            let mut c = start(&f, "refused");
            assert_eq!(wait_failure(&mut c), want, "{status} {body}");
            assert_joins(&mut c, Duration::from_secs(3));
        }
        *f.knobs.forced.lock().unwrap() = None;

        let mut a = start(&f, "full");
        wait_state(&mut a, State::NeedOwnCode);
        let mut b = start(&f, "full");
        wait_state(&mut b, State::AwaitPeerCode);
        let mut c = start(&f, "full");
        assert_eq!(
            wait_failure(&mut c),
            Failure::RoomInUse,
            "成立の前でも、対戦のルームの 3 人目は使用中"
        );
        assert!(!a.is_finished() && !b.is_finished());

        // 回数制限。1回だけ通し、次は429と待つ秒数を返す。
        let f2 = FakeServer::start();
        f2.knobs.limit.store(1, Ordering::Release);
        let mut d = start(&f2, "limited");
        wait_state(&mut d, State::NeedOwnCode);
        let mut e = start(&f2, "limited-2");
        assert_eq!(
            wait_failure(&mut e),
            Failure::RateLimited {
                retry_after_secs: f2.rules().retry_after_secs as u32
            }
        );

        // 誰も受けていないポート。WinHTTPのエラーになり「サーバーが応答しません」になる。
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let mut g = RoomConn::start(
            &opts_for(&format!("ws://127.0.0.1:{port}")),
            &RoomName::parse("nobody").unwrap(),
        )
        .unwrap();
        assert_eq!(wait_failure(&mut g), Failure::Unresponsive(Why::NoAnswer));
        assert!(
            g.take_notes()
                .iter()
                .any(|n| matches!(n, TransportNote::OpenFailed { .. })),
            "繋がらなかった段階と番号を記録に残す"
        );
    }

    fn unix_now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn a_watch_room_hands_its_host_seat_only_to_a_connection_with_a_ticket_for_that_room() {
        let f = FakeServer::start();
        let opts = opts_for(&f.base());
        let origin = RoomName::parse("Seat-Room").unwrap();
        let w = origin.spectate_of();

        // hostのいない観戦用のルームにチケットなしで入る（観戦者の入り方）→ 409。
        let mut c = RoomConn::start(&opts, &w).unwrap();
        assert_eq!(wait_failure(&mut c), Failure::RoomFull);
        // 別のルームのチケット → 400 `bad_ticket`。
        let other = f.mint_ticket(&RoomName::parse("Seat-Room2").unwrap().spectate_of());
        let mut c = RoomConn::start_as_host(&opts, &w, &other).unwrap();
        assert_eq!(wait_failure(&mut c), Failure::BadTicket);
        // 期限の切れたチケット → チケットなしと同じ409。
        let ttl = f.rules().ticket_ttl_secs;
        let old = f.mint_ticket_at(&w, unix_now() - ttl - 5);
        let mut c = RoomConn::start_as_host(&opts, &w, &old).unwrap();
        assert_eq!(wait_failure(&mut c), Failure::RoomFull);
        // このルームのチケット → hostになる。クエリに元のルーム名は載らない。
        let ticket = f.mint_ticket(&w);
        let mut host = RoomConn::start_as_host(&opts, &w, &ticket).unwrap();
        pump(&mut host, 0, Duration::from_secs(5), |e| {
            joined_as(e, Role::Offer)
        });
        let queries = f.seen.queries.lock().unwrap().clone();
        let last = queries.last().unwrap();
        assert!(
            last.ends_with(&format!("ticket={}", ticket.as_str())),
            "{queries:?}"
        );
        assert!(
            queries
                .iter()
                .all(|q| !q.to_ascii_lowercase().contains("seat-room") && !q.contains("origin")),
            "{queries:?}"
        );
        // hostがいればチケットのない観戦者はguestになる。3人目は409。
        let mut guest = RoomConn::start(&opts, &w).unwrap();
        pump(&mut guest, 0, Duration::from_secs(5), |e| {
            joined_as(e, Role::Answer)
        });
        let mut third = RoomConn::start(&opts, &w).unwrap();
        assert_eq!(wait_failure(&mut third), Failure::RoomFull);
        // 観戦用でないルームではチケットを見ない。別のルームのチケットが付いていても普通に入れる。
        let mut plain =
            RoomConn::start_as_host(&opts, &RoomName::parse("plain").unwrap(), &other).unwrap();
        pump(&mut plain, 0, Duration::from_secs(5), |e| {
            joined_as(e, Role::Offer)
        });
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn a_newer_ticket_takes_the_seat_and_an_equal_one_joins_as_a_guest() {
        let f = FakeServer::start();
        let opts = opts_for(&f.base());
        let w = RoomName::parse("Evict-Room").unwrap().spectate_of();
        let t = unix_now();
        let mut a = RoomConn::start_as_host(&opts, &w, &f.mint_ticket_at(&w, t)).unwrap();
        pump(&mut a, 0, Duration::from_secs(5), |e| {
            joined_as(e, Role::Offer)
        });
        // 発行時刻が同じチケット（対戦した相手が持つもの）ではhostは入れ替わらない。
        let mut same = RoomConn::start_as_host(&opts, &w, &f.mint_ticket_at(&w, t)).unwrap();
        pump(&mut same, 0, Duration::from_secs(5), |e| {
            joined_as(e, Role::Answer)
        });
        same.cancel();
        assert_joins(&mut same, Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(100));
        // より新しいチケットなら前のhostを4410で閉じてhostになる。
        let mut b = RoomConn::start_as_host(&opts, &w, &f.mint_ticket_at(&w, t + 5)).unwrap();
        pump(&mut b, 0, Duration::from_secs(5), |e| {
            joined_as(e, Role::Offer)
        });
        assert_eq!(wait_failure(&mut a), Failure::PeerLeft);
        // 古いチケットで入り直すとguestになる。
        let mut a2 = RoomConn::start_as_host(&opts, &w, &f.mint_ticket_at(&w, t)).unwrap();
        pump(&mut a2, 0, Duration::from_secs(5), |e| {
            joined_as(e, Role::Answer)
        });
        assert!(!b.is_finished());
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn a_room_match_hands_both_sides_a_ticket_that_takes_the_seat_of_the_watch_room_they_derive() {
        for keyed in [true, false] {
            let f = FakeServer::start();
            f.knobs.no_seat_key.store(!keyed, Ordering::Release);
            let mut a = start(&f, "Ticket-Room");
            wait_state(&mut a, State::NeedOwnCode);
            a.submit_code(OFFER_CODE).unwrap();
            let mut b = start(&f, "ticket-room");
            wait_state(&mut b, State::NeedOwnCode);
            b.submit_code(ANSWER_CODE).unwrap();
            pump(&mut a, 0, Duration::from_secs(5), |e| {
                e.contains(&Event::Held)
            });
            pump(&mut b, 0, Duration::from_secs(5), |e| {
                e.contains(&Event::Held)
            });
            if !keyed {
                assert_eq!((a.ticket(), b.ticket()), (None, None), "鍵の無いサーバー");
                // `SEAT_KEY`のないサーバーは正しいチケットを付けてもhostにしない。
                let w = RoomName::parse("Ticket-Room").unwrap().spectate_of();
                let mut c =
                    RoomConn::start_as_host(&opts_for(&f.base()), &w, &f.mint_ticket(&w)).unwrap();
                assert_eq!(wait_failure(&mut c), Failure::RoomFull);
                continue;
            }
            let (ta, tb) = (
                a.ticket().expect("始める側の札"),
                b.ticket().expect("返す側の札"),
            );
            // 大文字小文字だけが違うルーム名の観戦用のルームは同じ。2人のどちらのチケットでもhostになれる。
            let w = RoomName::parse("Ticket-Room").unwrap().spectate_of();
            for t in [ta, tb] {
                let mut h = RoomConn::start_as_host(&opts_for(&f.base()), &w, &t).unwrap();
                pump(&mut h, 0, Duration::from_secs(5), |e| {
                    joined_as(e, Role::Offer)
                });
                h.cancel();
                assert_joins(&mut h, Duration::from_secs(3));
                std::thread::sleep(Duration::from_millis(100));
            }
            // 別のルームの観戦用のルームでは使えない。
            let elsewhere = RoomName::parse("Other-Room").unwrap().spectate_of();
            let mut c = RoomConn::start_as_host(&opts_for(&f.base()), &elsewhere, &ta).unwrap();
            assert_eq!(wait_failure(&mut c), Failure::BadTicket);
            // チケットはクエリに付けるだけで文では送らない。
            assert_eq!(f.texts_matching(|t| t.contains("ticket")), 0);
        }
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn a_watch_host_outlives_viewers_that_leave_or_time_out_without_answering() {
        let f = FakeServer::start();
        f.knobs.watch_answer_ttl_ms.store(400, Ordering::Release);
        let opts = opts_for(&f.base());
        let w = RoomName::parse("Outlive-Room").unwrap().spectate_of();
        let mut host = RoomConn::start_as_host(&opts, &w, &f.mint_ticket(&w)).unwrap();
        wait_state(&mut host, State::NeedOwnCode);
        host.submit_code(OFFER_CODE).unwrap();
        // 1人目はコードを受けた後に答えずに抜ける。
        let mut v1 = RoomConn::start(&opts, &w).unwrap();
        let evs = pump(&mut v1, 0, Duration::from_secs(5), |e| {
            peer_code(e).is_some()
        });
        assert_eq!(peer_code(&evs).as_deref(), Some(OFFER_CODE));
        v1.cancel();
        let evs = pump(&mut host, 0, Duration::from_secs(5), |e| {
            e.iter().any(|x| matches!(x, Event::Matched { .. }))
        });
        assert!(!has_failed(&evs), "{evs:?}");
        std::thread::sleep(Duration::from_millis(200));
        // 2人目は同じコードを受け、answerの期限で閉じられる。hostに`matched`はもう来ない。
        let mut v2 = RoomConn::start(&opts, &w).unwrap();
        let evs = pump(&mut v2, 0, Duration::from_secs(5), |e| {
            peer_code(e).is_some()
        });
        assert_eq!(peer_code(&evs).as_deref(), Some(OFFER_CODE));
        assert_eq!(wait_failure(&mut v2), Failure::Expired);
        let evs = run_for(&mut host, 0, Duration::from_millis(300));
        assert!(evs.is_empty(), "host に届いた: {evs:?}");
        // 3人目が答えればhostはその返答を受けて終わる。
        let mut v3 = RoomConn::start(&opts, &w).unwrap();
        wait_state(&mut v3, State::NeedOwnCode);
        v3.submit_code(ANSWER_CODE).unwrap();
        let evs = pump(&mut host, 0, Duration::from_secs(5), |e| {
            e.contains(&Event::Done)
        });
        assert_eq!(peer_code(&evs).as_deref(), Some(ANSWER_CODE));
    }

    // ---- 組み上がり: 手順の途中の失敗 ----

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn no_room_after_upgrade_is_unresponsive() {
        let f = FakeServer::start();
        f.knobs.no_room.store(true, Ordering::Release);
        let mut c = start(&f, "silent");
        wait_state(&mut c, State::AwaitRoom);
        let evs = run_for(
            &mut c,
            ROOM_GREETING_TIMEOUT_MS - 2_000,
            Duration::from_millis(200),
        );
        assert!(!has_failed(&evs), "10 秒の手前では切らない: {evs:?}");
        let evs = pump(
            &mut c,
            ROOM_GREETING_TIMEOUT_MS,
            Duration::from_secs(2),
            has_failed,
        );
        assert_eq!(failure_of(&evs), Some(Failure::Unresponsive(Why::NoRoom)));
        assert_joins(&mut c, Duration::from_secs(3));
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn a_leaving_peer_is_told() {
        // サーバーは閉じる前に`error`の文を送る。その文がなく閉じる番号だけでも同じ結果になるかも見る。
        for no_error_text in [false, true] {
            let f = FakeServer::start();
            f.knobs
                .no_error_text
                .store(no_error_text, Ordering::Release);
            let mut a = start(&f, "leave-1");
            wait_state(&mut a, State::NeedOwnCode);
            a.submit_code(OFFER_CODE).unwrap();
            let mut b = start(&f, "leave-1");
            wait_state(&mut b, State::NeedOwnCode);
            b.cancel();
            assert!(b.poll().is_empty(), "取りやめた後は何も返さない");
            assert_eq!(wait_failure(&mut a), Failure::PeerLeft, "{no_error_text}");
            assert_joins(&mut b, Duration::from_secs(3));
            assert_joins(&mut a, Duration::from_secs(3));

            let mut a = start(&f, "leave-2");
            wait_state(&mut a, State::NeedOwnCode);
            let mut b = start(&f, "leave-2");
            wait_state(&mut b, State::AwaitPeerCode);
            drop(a);
            assert_eq!(wait_failure(&mut b), Failure::PeerLeft, "{no_error_text}");
        }
    }

    /// 対戦のルームで成立した2人を返す。
    fn held_pair(f: &FakeServer, room: &str) -> (RoomConn, RoomConn) {
        let mut a = start(f, room);
        wait_state(&mut a, State::NeedOwnCode);
        a.submit_code(OFFER_CODE).unwrap();
        let mut b = start(f, room);
        wait_state(&mut b, State::NeedOwnCode);
        b.submit_code(ANSWER_CODE).unwrap();
        wait_state(&mut a, State::Holding);
        wait_state(&mut b, State::Holding);
        (a, b)
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn a_held_room_whose_sign_goes_stale_is_emptied_without_failing_either_side() {
        let f = FakeServer::start();
        f.knobs.held_stale_ms.store(400, Ordering::Release);
        let (mut a, mut b) = held_pair(&f, "stale-room");
        // aだけがpingを送り続ける。1回ごとに時計を30秒進めて渡す。
        let t0 = Instant::now();
        let (mut evs_a, mut evs_b) = (Vec::new(), Vec::new());
        let mut k = 0;
        while !(a.is_finished() && b.is_finished()) {
            k += 1;
            let mut now = a.now();
            now.ms += k * PING_INTERVAL_MS;
            evs_a.extend(a.poll_at(now));
            evs_b.extend(b.poll());
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "閉じない: {evs_a:?} {evs_b:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !has_failed(&evs_a) && !has_failed(&evs_b),
            "{evs_a:?} {evs_b:?}"
        );
        assert!(evs_a.contains(&Event::Done) && evs_b.contains(&Event::Done));
        let pings = f.texts_matching(|t| t == higanr_core::room::PING_TEXT);
        assert!(pings >= 2, "a が ping を送っていない（{pings} 通）");
        // ルームが空いた。
        let mut next = start(&f, "stale-room");
        let evs = wait_state(&mut next, State::NeedOwnCode);
        assert!(joined_as(&evs, Role::Offer), "{evs:?}");
        for c in [&mut a, &mut b, &mut next] {
            c.cancel();
            assert_joins(c, Duration::from_secs(3));
        }
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn a_held_room_outlives_the_room_and_answer_deadlines() {
        let f = FakeServer::start();
        f.knobs.room_ttl_ms.store(300, Ordering::Release);
        f.knobs.answer_ttl_ms.store(200, Ordering::Release);
        let (mut a, mut b) = held_pair(&f, "long-room");
        std::thread::sleep(Duration::from_millis(600));
        let evs: Vec<Event> = [a.poll(), b.poll()].concat();
        assert!(evs.is_empty(), "{evs:?}");
        assert_eq!((a.state(), b.state()), (State::Holding, State::Holding));
        // 返す側が手放しても始める側は失敗にならずに終わる。
        b.cancel();
        let evs = pump(&mut a, 0, Duration::from_secs(5), |e| {
            e.contains(&Event::Done)
        });
        assert!(!has_failed(&evs), "{evs:?}");
        assert_joins(&mut a, Duration::from_secs(3));
        assert_joins(&mut b, Duration::from_secs(3));
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn expiry_is_told() {
        for no_error_text in [false, true] {
            let f = FakeServer::start();
            f.knobs.room_ttl_ms.store(400, Ordering::Release);
            f.knobs
                .no_error_text
                .store(no_error_text, Ordering::Release);
            let mut a = start(&f, "expire-room");
            wait_state(&mut a, State::NeedOwnCode);
            assert_eq!(wait_failure(&mut a), Failure::Expired, "{no_error_text}");
            assert_joins(&mut a, Duration::from_secs(3));
        }

        let f = FakeServer::start();
        f.knobs.answer_ttl_ms.store(400, Ordering::Release);
        let mut a = start(&f, "expire-answer");
        wait_state(&mut a, State::NeedOwnCode);
        a.submit_code(OFFER_CODE).unwrap();
        let mut b = start(&f, "expire-answer");
        wait_state(&mut b, State::NeedOwnCode);
        assert_eq!(wait_failure(&mut b), Failure::Expired);
        assert_eq!(wait_failure(&mut a), Failure::Expired);

        // サーバーが閉じた後`poll`で気づく前にコードを送ろうとする場合。
        // 送らずにNotSentになり、失敗は「切れた」ではなく届いている番号の期限切れになる。
        let f = FakeServer::start();
        f.knobs.room_ttl_ms.store(300, Ordering::Release);
        let mut a = start(&f, "expire-race");
        wait_state(&mut a, State::NeedOwnCode);
        std::thread::sleep(Duration::from_millis(800));
        assert_eq!(a.submit_code(OFFER_CODE), Err(SubmitRefused::NotSent));
        assert_eq!(wait_failure(&mut a), Failure::Expired);
        assert_eq!(
            f.texts_matching(|t| t.contains("offer")),
            0,
            "閉じた後には送らない"
        );
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn silence_after_ping_is_unresponsive() {
        let is_ping = |t: &str| t == higanr_core::room::PING_TEXT;
        let f = FakeServer::start();
        let mut c = start(&f, "alive");
        wait_state(&mut c, State::NeedOwnCode);
        let next = c.next_poll_in().expect("ping の時刻がある");
        assert!(
            next <= Duration::from_millis(PING_INTERVAL_MS) && next > Duration::from_secs(25),
            "次に呼ぶのは ping の時刻: {next:?}"
        );
        run_for(&mut c, PING_INTERVAL_MS, Duration::from_millis(300));
        assert_eq!(f.texts_matching(is_ping), 1, "30 秒で ping を 1 通");
        let evs = run_for(
            &mut c,
            PING_INTERVAL_MS + PONG_TIMEOUT_MS,
            Duration::from_millis(300),
        );
        assert!(!has_failed(&evs), "pong が来ていれば切らない: {evs:?}");
        assert_eq!(f.texts_matching(is_ping), 2);

        let f = FakeServer::start();
        f.knobs.no_pong.store(true, Ordering::Release);
        let mut c = start(&f, "no-pong");
        wait_state(&mut c, State::NeedOwnCode);
        run_for(&mut c, PING_INTERVAL_MS, Duration::from_millis(300));
        assert_eq!(
            f.texts_matching(is_ping),
            1,
            "ping は送っている（届いている）"
        );
        let evs = pump(
            &mut c,
            PING_INTERVAL_MS + PONG_TIMEOUT_MS,
            Duration::from_secs(2),
            has_failed,
        );
        assert_eq!(failure_of(&evs), Some(Failure::Unresponsive(Why::NoPong)));
        assert_joins(&mut c, Duration::from_secs(3));
    }

    fn run_for(c: &mut RoomConn, offset_ms: u64, dur: Duration) -> Vec<Event> {
        let t0 = Instant::now();
        let mut evs = Vec::new();
        while t0.elapsed() < dur {
            let mut now = c.now();
            now.ms += offset_ms;
            evs.extend(c.poll_at(now));
            std::thread::sleep(Duration::from_millis(2));
        }
        evs
    }

    // ---- 組み上がり: 取りやめ ----

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn cancel_stops_the_receive_thread() {
        let f = FakeServer::start();
        let mut c = start(&f, "cancel-1");
        wait_state(&mut c, State::NeedOwnCode);
        let t0 = Instant::now();
        c.cancel();
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "cancel は待たない"
        );
        assert!(c.is_finished());
        let took = assert_joins(&mut c, Duration::from_secs(2));
        assert!(
            took < Duration::from_millis(500),
            "閉じ返すなら待ちは短い: {took:?}"
        );
        assert_eq!(
            *f.seen.client_closes.lock().unwrap(),
            vec![Some(CLOSE_NORMAL)]
        );

        // 何も答えないサーバー。受信はすぐに戻り、閉じるスレッドは待ち時間の上限（検査では500 ms）で終わる。
        let f = FakeServer::start();
        let mut c = start(&f, "cancel-2");
        wait_state(&mut c, State::NeedOwnCode);
        f.knobs.deaf.store(true, Ordering::Release);
        let t0 = Instant::now();
        c.cancel();
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "cancel は待たない"
        );
        let took = assert_joins(&mut c, Duration::from_secs(3));
        assert!(
            took >= Duration::from_millis(400),
            "閉じる待ちの分は止まる: {took:?}"
        );

        // TCPは受けるがHTTPに答えないサーバー。取りやめても受信スレッドは止まったままで、応答を待つ上限で終わる。呼び出し側は待たない。
        // 上限は300 msにした。WinHTTPが時間切れを調べるのは約4秒おきなので終わるのはそれより遅いが、サーバーが切る9秒よりは早い。
        let (port, hold) = raw_server(None, Duration::from_secs(9));
        let t0 = Instant::now();
        let mut o = opts_for(&format!("ws://127.0.0.1:{port}"));
        o.timeouts.response_ms = 300;
        let mut c = RoomConn::start(&o, &RoomName::parse("hang").unwrap()).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        c.cancel();
        assert!(c.poll().is_empty());
        assert_joins(&mut c, Duration::from_secs(8));
        let took = t0.elapsed();
        assert!(
            took < Duration::from_millis(6_500),
            "応答のヘッダーの待ちで終わる: {took:?}"
        );
        hold.join().unwrap();
    }

    /// 1回だけ接続を受けるTCPのサーバー。要求を読んで`reply`があれば返し、`hold`だけ待ってから切る。
    fn raw_server(reply: Option<&'static [u8]>, hold: Duration) -> (u16, JoinHandle<()>) {
        use std::io::{Read, Write};
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && s.read(&mut b).is_ok_and(|n| n == 1) {
                head.push(b[0]);
            }
            if let Some(r) = reply {
                let _ = s.write_all(r);
            }
            std::thread::sleep(hold);
            drop(s);
        });
        (port, h)
    }

    // ---- WinHTTPの振る舞い ----

    fn ep(f: &FakeServer, room: &str) -> Endpoint {
        Base::parse(&f.base())
            .unwrap()
            .endpoint(RoomName::parse(room).unwrap().path())
    }

    fn open_ws(f: &FakeServer, room: &str, t: Timeouts) -> Arc<WebSocket> {
        let ws = WebSocket::open(&ep(f, room), Proxy::Direct, t, 4096).expect("open");
        assert!(matches!(ws.receive(4096), Ok(Received::Text(r)) if r.contains(r#""t":"room""#)));
        Arc::new(ws)
    }

    fn receive_in_thread(ws: &Arc<WebSocket>) -> JoinHandle<(Result<Received, u32>, Instant)> {
        let w = Arc::clone(ws);
        std::thread::spawn(move || {
            let r = w.receive(4096);
            (r, Instant::now())
        })
    }

    fn raw_endpoint(port: u16) -> Endpoint {
        Endpoint {
            secure: false,
            host: "127.0.0.1".into(),
            port,
            path: "/v0/rooms/x".into(),
        }
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn winhttp_facts_receive_timeout_does_not_bound_ws_receive() {
        // WinHTTPは時間切れを約4秒おきに調べるので、300 msに設定しても切れるまでに最大4秒余りかかる。
        // 見るのは、応答の待ちがサーバーの切る8秒より前に時間切れになることと、WebSocketの受信は時間切れにならないこと。
        // 待ち時間を重ねないよう3つを同時に実行する。
        let t = Timeouts {
            response_ms: 300,
            ..test_timeouts()
        };
        let hold = Duration::from_secs(8);
        let within = Duration::from_millis(6_500);

        let (port1, hold1) = raw_server(None, hold);
        let head = std::thread::spawn(move || {
            let t0 = Instant::now();
            let r = WebSocket::open(&raw_endpoint(port1), Proxy::Direct, t, 64);
            (r.err(), t0.elapsed())
        });
        let (port2, hold2) = raw_server(
            Some(b"HTTP/1.1 500 X\r\nContent-Length: 100\r\n\r\n0123456789"),
            hold,
        );
        let body = std::thread::spawn(move || {
            let t0 = Instant::now();
            let r = WebSocket::open(&raw_endpoint(port2), Proxy::Direct, t, 4096);
            (r.err(), t0.elapsed())
        });
        // 効かない側。同じ設定でもUpgradeした後の受信は文が来るまで戻らない。
        let f = FakeServer::start();
        let ws = open_ws(&f, "rt", t);
        assert_eq!(ws.try_set_receive_timeout(300), Err(12018));
        let h = receive_in_thread(&ws);
        let ws_started = Instant::now();

        let (r, took) = head.join().unwrap();
        assert_eq!(
            r,
            Some(OpenError::Transport {
                step: Step::ReceiveResponse,
                code: 12002
            }),
            "{took:?}"
        );
        assert!(took < within, "応答のヘッダーの待ちが効く: {took:?}");
        let (r, took) = body.join().unwrap();
        assert_eq!(
            r,
            Some(OpenError::Refused {
                status: 500,
                body: "0123456789".into()
            })
        );
        assert!(took < within, "本文の受信の上限が効く: {took:?}");
        let wait = Duration::from_millis(5_500);
        if let Some(rest) = wait.checked_sub(ws_started.elapsed()) {
            std::thread::sleep(rest);
        }
        assert!(
            !h.is_finished(),
            "WebSocket の受信が上限で戻った（WinHTTP の振る舞いが変わった）"
        );
        let _ = ws.close(CLOSE_NORMAL);
        let (r, _) = h.join().unwrap();
        assert_eq!(r, Err(12017));
        hold1.join().unwrap();
        hold2.join().unwrap();
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn winhttp_facts_send_and_shutdown_while_receiving() {
        let f = FakeServer::start();
        let ws = open_ws(&f, "sr", test_timeouts());
        let w = Arc::clone(&ws);
        let h = std::thread::spawn(move || (w.receive(4096), w.receive(4096), w.close_status()));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!h.is_finished(), "受信は止まっている");
        let t0 = Instant::now();
        assert_eq!(ws.send_text(higanr_core::room::PING_TEXT), Ok(()));
        assert!(t0.elapsed() < Duration::from_millis(500));
        std::thread::sleep(Duration::from_millis(100));
        let t0 = Instant::now();
        assert_eq!(ws.shutdown(CLOSE_NORMAL), Ok(()));
        assert!(t0.elapsed() < Duration::from_millis(500));
        let (r1, r2, status) = h.join().unwrap();
        assert_eq!(
            r1,
            Ok(Received::Text(f.rules().pong_text.clone())),
            "送った ping の答え"
        );
        assert_eq!(r2, Ok(Received::Close));
        assert_eq!(status, 1000);
        assert_eq!(f.texts_matching(|t| t == f.rules().ping_text), 1);
        assert_eq!(*f.seen.client_closes.lock().unwrap(), vec![Some(1000)]);
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn winhttp_facts_close_unblocks_receive() {
        for deaf in [false, true] {
            let f = FakeServer::start();
            let t = Timeouts {
                close_wait_ms: 700,
                ..test_timeouts()
            };
            let ws = open_ws(&f, "cl", t);
            if deaf {
                f.knobs.deaf.store(true, Ordering::Release);
            }
            let h = receive_in_thread(&ws);
            std::thread::sleep(Duration::from_millis(200));
            assert!(!h.is_finished());
            let t0 = Instant::now();
            let c = ws.close(CLOSE_NORMAL);
            let close_took = t0.elapsed();
            let (r, at) = h.join().unwrap();
            let recv_took = at.duration_since(t0);
            assert_eq!(r, Err(12017), "deaf={deaf}");
            assert!(
                recv_took < Duration::from_millis(300),
                "deaf={deaf}: {recv_took:?}"
            );
            if deaf {
                assert_eq!(c, Err(12002));
                assert!(
                    close_took >= Duration::from_millis(600)
                        && close_took < Duration::from_millis(2000),
                    "閉じる待ちは ms: {close_took:?}"
                );
            } else {
                assert_eq!(c, Ok(()));
                assert!(close_took < Duration::from_millis(300), "{close_took:?}");
                assert_eq!(*f.seen.client_closes.lock().unwrap(), vec![Some(1000)]);
            }
        }
    }

    /// Wineのwinhttpはcloseの待ち時間の設定を12009で断る。それでも接続・送受信・閉じる処理はできる。
    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn open_survives_a_refused_close_timeout() {
        const ERROR_WINHTTP_INVALID_OPTION: u32 = 12009;
        let f = FakeServer::start();
        let ws = WebSocket::open_with_close_timeout(
            &ep(&f, "wine"),
            Proxy::Direct,
            test_timeouts(),
            4096,
            |_, _| Err(ERROR_WINHTTP_INVALID_OPTION),
        )
        .expect("close の待ちを断られても開ける");
        assert_eq!(ws.close_timeout_error(), Some(ERROR_WINHTTP_INVALID_OPTION));
        assert!(matches!(ws.receive(4096), Ok(Received::Text(r)) if r.contains(r#""t":"room""#)));
        assert_eq!(ws.send_text(higanr_core::room::PING_TEXT), Ok(()));
        assert_eq!(
            ws.receive(4096),
            Ok(Received::Text(f.rules().pong_text.clone()))
        );
        assert_eq!(ws.close(CLOSE_NORMAL), Ok(()));

        // 設定できたときはNone。
        let ws = open_ws(&f, "normal", test_timeouts());
        assert_eq!(ws.close_timeout_error(), None);
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn winhttp_facts_close_without_status_is_1005() {
        let f = FakeServer::start();
        f.knobs.close_without_status.store(true, Ordering::Release);
        let ws = open_ws(&f, "nostatus", test_timeouts());
        assert_eq!(ws.receive(4096), Ok(Received::Close));
        assert_eq!(ws.close_status(), crate::room_win::NO_STATUS);
        assert_eq!(crate::room_win::NO_STATUS, 1005);
        drop(ws);
        let mut c = start(&f, "nostatus-2");
        assert_eq!(
            wait_failure(&mut c),
            Failure::Unresponsive(Why::Closed(1005))
        );
    }

    // ---- ランダム対戦の待ち列 ----

    fn start_queue(f: &FakeServer, build: u32) -> QueueConn {
        QueueConn::start_queue(&opts_for(&f.base()), build).unwrap()
    }

    fn pump_queue(
        c: &mut QueueConn,
        offset_ms: u64,
        limit: Duration,
        stop: impl Fn(&[QueueEvent]) -> bool,
    ) -> Vec<QueueEvent> {
        let t0 = Instant::now();
        let mut evs = Vec::new();
        loop {
            let mut now = c.now();
            now.ms += offset_ms;
            evs.extend(c.poll_at(now));
            if stop(&evs) {
                return evs;
            }
            assert!(t0.elapsed() < limit, "{limit:?} の内に終わらない: {evs:?}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn queued(evs: &[QueueEvent]) -> bool {
        evs.iter().any(|e| matches!(e, QueueEvent::Queued { .. }))
    }

    fn paired(evs: &[QueueEvent]) -> Option<(String, bool)> {
        evs.iter().find_map(|e| match e {
            QueueEvent::Paired { room, first } => Some((room.name().as_str().to_owned(), *first)),
            _ => None,
        })
    }

    fn queue_failure(evs: &[QueueEvent]) -> Option<Failure> {
        evs.iter().find_map(|e| match e {
            QueueEvent::Failed(f) => Some(*f),
            _ => None,
        })
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn two_queue_connections_are_paired_with_one_assigned_room_and_finish() {
        let f = FakeServer::start();
        let mut a = start_queue(&f, 403_920);
        let evs = pump_queue(&mut a, 0, Duration::from_secs(5), queued);
        assert!(paired(&evs).is_none());
        let mut b = start_queue(&f, 403_920);
        let eb = pump_queue(&mut b, 0, Duration::from_secs(5), |e| paired(e).is_some());
        let ea = pump_queue(&mut a, 0, Duration::from_secs(5), |e| paired(e).is_some());
        let (room_a, first_a) = paired(&ea).unwrap();
        let (room_b, first_b) = paired(&eb).unwrap();
        assert_eq!(room_a, room_b, "同じルーム名");
        assert!(first_a && !first_b, "先に待ち列に入った A が先");
        assert!(
            room_a.starts_with("q.") && room_a.len() == 32,
            "{}",
            room_a.len()
        );
        assert!(a.is_finished() && b.is_finished());
        assert_eq!(*f.seen.assigned.lock().unwrap(), vec![room_a.clone()]);
        let paths = f.seen.paths.lock().unwrap().clone();
        assert_eq!(paths, vec!["/v0/random/403920"; 2]);
        // 終わった後に閉じる番号が来てもイベントは増えない。
        assert!(a.poll().is_empty() && b.poll().is_empty());
        assert_joins(&mut a, Duration::from_secs(3));
        assert_joins(&mut b, Duration::from_secs(3));
        // 割り当てられたルームに普通のルームと同じ手順で入る。先に着いた方が始める側になる。
        let name = RoomName::parse_server_rules(&room_a).unwrap();
        let mut ra = RoomConn::start(&opts_for(&f.base()), &name).unwrap();
        let evs = wait_state(&mut ra, State::NeedOwnCode);
        assert!(joined_as(&evs, Role::Offer), "{evs:?}");
        assert_eq!(
            f.seen.paths.lock().unwrap().last().unwrap(),
            &format!("/v0/rooms/{room_a}")
        );
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn queue_connections_with_other_build_numbers_stay_apart() {
        let f = FakeServer::start();
        let mut a = start_queue(&f, 7);
        let mut b = start_queue(&f, 8);
        pump_queue(&mut a, 0, Duration::from_secs(5), queued);
        pump_queue(&mut b, 0, Duration::from_secs(5), queued);
        std::thread::sleep(Duration::from_millis(250));
        assert!(a.poll().is_empty() && b.poll().is_empty());
        assert!(f.seen.assigned.lock().unwrap().is_empty());
        // 同じビルド番号の人が来ればその人とペアになる。
        let mut c = start_queue(&f, 8);
        pump_queue(&mut c, 0, Duration::from_secs(5), |e| paired(e).is_some());
        pump_queue(&mut b, 0, Duration::from_secs(5), |e| paired(e).is_some());
        assert!(a.poll().is_empty(), "7 の A は待ち続ける");
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn a_queue_connection_expires_and_a_cancelled_one_leaves_the_queue() {
        let f = FakeServer::start();
        f.knobs.random_queue_ttl_ms.store(200, Ordering::Release);
        let mut a = start_queue(&f, 1);
        let evs = pump_queue(&mut a, 0, Duration::from_secs(5), |e| {
            queue_failure(e).is_some()
        });
        assert_eq!(queue_failure(&evs), Some(Failure::Expired));
        assert_joins(&mut a, Duration::from_secs(3));
        // 取りやめた人は待ち列に残らない。次に来た人はその人とペアにならない。
        f.knobs.random_queue_ttl_ms.store(0, Ordering::Release);
        let mut b = start_queue(&f, 2);
        pump_queue(&mut b, 0, Duration::from_secs(5), queued);
        let closes_before = f.seen.client_closes.lock().unwrap().len();
        b.cancel();
        assert!(b.poll().is_empty());
        assert_joins(&mut b, Duration::from_secs(3));
        let t0 = Instant::now();
        while f.seen.client_closes.lock().unwrap().len() == closes_before {
            assert!(
                t0.elapsed() < Duration::from_secs(3),
                "取りやめがサーバーへ届かない"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            f.seen.client_closes.lock().unwrap().last(),
            Some(&Some(1000))
        );
        let mut c = start_queue(&f, 2);
        pump_queue(&mut c, 0, Duration::from_secs(5), queued);
        std::thread::sleep(Duration::from_millis(250));
        assert!(c.poll().is_empty(), "取りやめた人と組にされた");
    }

    #[test]
    #[ignore = "loopback の実時間の検査。全件の回（build.bat）で --ignored で走る"]
    fn the_queue_shares_the_rate_limit_and_the_greeting_and_pong_timeouts_with_rooms() {
        let f = FakeServer::start();
        f.knobs.limit.store(1, Ordering::Release);
        let mut a = start_queue(&f, 1);
        pump_queue(&mut a, 0, Duration::from_secs(5), queued);
        let mut b = start_queue(&f, 1);
        let evs = pump_queue(&mut b, 0, Duration::from_secs(5), |e| {
            queue_failure(e).is_some()
        });
        assert_eq!(
            queue_failure(&evs),
            Some(Failure::RateLimited {
                retry_after_secs: f.rules().retry_after_secs as u32
            }),
            "ルームと同じ 1 本の数え"
        );
        // ルームへの接続も待ち列と合わせて数える。
        let mut r = start(&f, "limit-shared");
        assert_eq!(
            wait_failure(&mut r),
            Failure::RateLimited {
                retry_after_secs: f.rules().retry_after_secs as u32
            }
        );
        // `queue`が来ない場合と`pong`が来ない場合。
        let f = FakeServer::start();
        f.knobs.no_room.store(true, Ordering::Release);
        let mut c = start_queue(&f, 1);
        // 101を受けてから時計を進める。先に進めると期限が進めた時刻から始まってしまう。
        let t0 = Instant::now();
        while f.seen.queue_upgrades.load(Ordering::Acquire) == 0
            || t0.elapsed() < Duration::from_millis(300)
        {
            assert!(c.poll().is_empty());
            assert!(t0.elapsed() < Duration::from_secs(5), "101 にならない");
            std::thread::sleep(Duration::from_millis(5));
        }
        let evs = pump_queue(
            &mut c,
            ROOM_GREETING_TIMEOUT_MS + 100,
            Duration::from_secs(5),
            |e| queue_failure(e).is_some(),
        );
        assert_eq!(
            queue_failure(&evs),
            Some(Failure::Unresponsive(Why::NoRoom))
        );
        let f = FakeServer::start();
        f.knobs.no_pong.store(true, Ordering::Release);
        let mut d = start_queue(&f, 1);
        pump_queue(&mut d, 0, Duration::from_secs(5), queued);
        let evs = pump_queue(
            &mut d,
            PING_INTERVAL_MS + 100,
            Duration::from_secs(5),
            |_| f.texts_matching(|t| t == f.rules().ping_text) >= 1,
        );
        assert!(queue_failure(&evs).is_none());
        let evs = pump_queue(
            &mut d,
            PING_INTERVAL_MS + PONG_TIMEOUT_MS + 200,
            Duration::from_secs(5),
            |e| queue_failure(e).is_some(),
        );
        assert_eq!(
            queue_failure(&evs),
            Some(Failure::Unresponsive(Why::NoPong))
        );
    }
}
