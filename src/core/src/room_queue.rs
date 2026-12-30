//! ランダム対戦の待ち列（`src/server/src/random_queue.ts`）に入るクライアントの手順。
//! 1. 待ち列に入ると`queue`が届く。待ち列の期限が入っている
//! 2. サーバーが来た順に2人ずつペアにすると`paired`が届く。ペアごとの新しいルーム名と自分が待ち列に先に入った側かどうかが入っている
//! 3. サーバーが1000で閉じる。呼び出し側は割り当てられたルーム名でルームの手順（`room.rs`）を始める
//!
//! pingと期限、閉じる番号と直前の`error`の文の扱いはルームと同じ。通信をせず時刻を呼び出し側が渡すのも同じ。
//! 割り当てられたルーム名は推測できない乱数。知られると他人がルームに割り込めるので画面にもログにも出さない。[`AssignedRoom`]の`Debug`も名前を書かない。
//! 監視の処理のスレッドで動かす。ゲームのスレッドでは呼ばない。

use crate::room::{
    Action, CLIENT_ID_BYTES, CloseCode, DEADLINE_GRACE_MS, Failure, Fields, JsonAt,
    MESSAGE_MAX_BYTES, MsgError, Now, ROOM_GREETING_TIMEOUT_MS, ROOM_NAME_MAX, ROOM_TTL_MS,
    RoomName, Why, backstop, classify_http, parse_assigned, parse_flat, push_client_id,
};
use crate::watch_list::{Pings, wake_min};

// ---------------- サーバーの決まり（見本tests/fixtures/room/rules.jsonのrandom_*） ----------------

/// 待ち列のパスの先頭。後ろにビルドの識別（10進）を付ける。違うビルドどうしは接続できないので待ち列はビルドごとに分かれている。
pub const RANDOM_PATH_PREFIX: &str = "/v0/random/";
/// 待ち列の期限。ルームの期限と同じ。
pub const RANDOM_QUEUE_TTL_MS: u64 = ROOM_TTL_MS;
/// 割り当てられたルームの期限。ふつうのルームより短い。ペアになった直後に相手が消えても早く待ち列へ戻れるようにするため。
pub const RANDOM_ROOM_TTL_MS: u64 = 60 * 1000;
/// 割り当てられるルーム名の先頭と後ろに続く乱数の16進の文字数。
/// 利用者は`q.`で始まる名前を打てない（[`RoomName::parse`]が断る）ので打ったルーム名とは重ならない。
pub const RANDOM_ROOM_PREFIX: &str = "q.";
pub const RANDOM_ROOM_HEX_LEN: usize = 30;

const _: () = assert!(RANDOM_ROOM_PREFIX.len() + RANDOM_ROOM_HEX_LEN == ROOM_NAME_MAX);

/// 待ち列に接続するパス（`/v0/random/<ビルドの識別>`）。`id`があればルームと同じクエリ`?cid=…`を付ける。
/// ビルドの識別の先頭に0を付けない。サーバーは1通りの書き方だけを受ける。
pub fn random_path(build: u32, id: Option<&[u8; CLIENT_ID_BYTES]>) -> String {
    let mut out = format!("{RANDOM_PATH_PREFIX}{build}");
    if let Some(id) = id {
        push_client_id(&mut out, '?', id);
    }
    out
}

/// サーバーが待ち列で割り当てたルーム名。`q.` ＋ 小文字の16進30文字の形だけを受ける。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AssignedRoom(RoomName);

impl core::fmt::Debug for AssignedRoom {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("AssignedRoom(..)")
    }
}

impl AssignedRoom {
    /// サーバーから届いた名を検証する。形が違えば`None`。
    pub fn parse(raw: &str) -> Option<AssignedRoom> {
        parse_assigned(raw, RANDOM_ROOM_PREFIX, RANDOM_ROOM_HEX_LEN).map(AssignedRoom)
    }

    /// 接続するためのルーム名。
    pub fn name(&self) -> RoomName {
        self.0
    }
}

// ---------------- サーバーから届く文 ----------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueMsg {
    /// 接続した直後に1回。`expires_at`は待ち列の期限（UNIX秒）。
    Queue { expires_at: u64 },
    /// ペアになった。割り当てたルーム名と、待ち列に先に入った側かどうか。
    Paired { room: AssignedRoom, first: bool },
    /// pingへの自動応答。
    Pong,
    /// 閉じる直前の1通。知らない名前なら`code`は`None`。
    Error { code: Option<CloseCode> },
}

/// サーバーから届いた1通を読む。知らない`t`は誤りにする。ルームの文（`room`など）もここでは知らない`t`になる。順番が合うかは[`QueueClient`]が見る。
pub fn parse_queue_message(text: &str) -> Result<QueueMsg, MsgError> {
    if text.len() > MESSAGE_MAX_BYTES {
        return Err(MsgError::TooLarge { bytes: text.len() });
    }
    let list = parse_flat(text).map_err(|JsonAt(at)| MsgError::NotJson { at })?;
    let f = Fields(&list);
    match f.str("t")? {
        "queue" => Ok(QueueMsg::Queue {
            expires_at: f.unix_secs("expires_at")?,
        }),
        "paired" => {
            let room = AssignedRoom::parse(f.str("room")?).ok_or(MsgError::BadValue("room"))?;
            let first = match f.str("order")? {
                "first" => true,
                "second" => false,
                _ => return Err(MsgError::BadValue("order")),
            };
            Ok(QueueMsg::Paired { room, first })
        }
        "pong" => Ok(QueueMsg::Pong),
        "error" => Ok(QueueMsg::Error {
            code: CloseCode::from_name(f.str("code")?),
        }),
        _ => Err(MsgError::UnknownType),
    }
}

// ---------------- クライアントのステートマシン ----------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueEvent {
    /// 待ち列に入った。`expires_at`は待ち列の期限（UNIX秒。表示の目安）。
    Queued { expires_at: u64 },
    /// ペアになった。待ち列の手順はここで終わる。`first`は待ち列に先に入った側かどうか。
    Paired { room: AssignedRoom, first: bool },
    /// 手順が終わらなかった。
    Failed(Failure),
}

/// 送る文はpingだけ。
pub type QueueAction = Action<QueueEvent>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueState {
    /// 101を待っている（実際の通信はdllが行う）。
    Connecting,
    /// 101の後、`queue`を待っている。
    AwaitQueue,
    /// `queue`の後、ペアになる（`paired`）のを待っている。
    AwaitPaired,
    Done,
    Failed(Failure),
}

/// 待ち列の手順を進めるステートマシン（流れはファイルの先頭）。使い方は[`crate::room::RoomClient`]と同じ。
#[derive(Debug, Clone)]
pub struct QueueClient {
    state: QueueState,
    deadline_ms: Option<u64>,
    pings: Pings,
}

impl Default for QueueClient {
    fn default() -> Self {
        QueueClient::new()
    }
}

impl QueueClient {
    pub fn new() -> QueueClient {
        QueueClient {
            state: QueueState::Connecting,
            deadline_ms: None,
            pings: Pings::default(),
        }
    }

    pub fn state(&self) -> QueueState {
        self.state
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.state, QueueState::Done | QueueState::Failed(_))
    }

    /// 今の状態の期限（ms）。
    pub fn deadline_at(&self) -> Option<u64> {
        self.deadline_ms
    }

    /// 次に`poll`を呼ぶべき時刻（ms）。何も待っていなければNone。
    pub fn next_wake(&self) -> Option<u64> {
        wake_min(&[
            self.pings.next_ping_ms,
            self.deadline_ms,
            self.pings.silence_deadline(),
        ])
    }

    fn stop_clocks(&mut self) {
        self.deadline_ms = None;
        self.pings.stop();
    }

    fn fail(&mut self, f: Failure) -> Vec<QueueAction> {
        self.state = QueueState::Failed(f);
        self.stop_clocks();
        vec![QueueAction::Notify(QueueEvent::Failed(f))]
    }

    /// 接続できた（101）。`queue`を待ち始める。
    pub fn on_upgraded(&mut self, now: Now) -> Vec<QueueAction> {
        if self.state != QueueState::Connecting {
            return Vec::new();
        }
        self.state = QueueState::AwaitQueue;
        self.deadline_ms = Some(now.ms.saturating_add(ROOM_GREETING_TIMEOUT_MS));
        self.pings.start(now);
        Vec::new()
    }

    pub fn on_http_refused(&mut self, status: u16, body: &str) -> Vec<QueueAction> {
        if self.is_finished() {
            return Vec::new();
        }
        self.fail(classify_http(status, body))
    }

    /// 接続できなかったか、接続した後に閉じる番号なしに切れた。
    pub fn on_transport_failed(&mut self) -> Vec<QueueAction> {
        match self.state {
            QueueState::Done | QueueState::Failed(_) => Vec::new(),
            QueueState::Connecting => self.fail(Failure::Unresponsive(Why::NoAnswer)),
            _ => self.fail(Failure::Unresponsive(Why::Lost)),
        }
    }

    /// サーバーが閉じた。ペアになった後なら手順は終わっているので何もしない。ペアになる前に1000で閉じられたら失敗にする。
    pub fn on_close(&mut self, code: u16) -> Vec<QueueAction> {
        if self.is_finished() {
            return Vec::new();
        }
        match CloseCode::from_number(code) {
            Some(CloseCode::Expired) => self.fail(Failure::Expired),
            Some(CloseCode::PeerLeft) => self.fail(Failure::PeerLeft),
            _ => self.fail(Failure::Unresponsive(Why::Closed(code))),
        }
    }

    pub fn on_text(&mut self, now: Now, text: &str) -> Vec<QueueAction> {
        if self.is_finished() {
            return Vec::new();
        }
        // pongに限らず何か届けばサーバーまでの経路は生きている。
        self.pings.unanswered_ms = None;
        let msg = match parse_queue_message(text) {
            Ok(m) => m,
            Err(e) => return self.fail(Failure::Unresponsive(Why::BadMessage(e))),
        };
        match (self.state, msg) {
            (QueueState::Connecting, _) => self.out_of_order(),
            (_, QueueMsg::Pong) => Vec::new(),
            (_, QueueMsg::Error { code }) => match code {
                Some(CloseCode::Expired) => self.fail(Failure::Expired),
                Some(CloseCode::PeerLeft) => self.fail(Failure::PeerLeft),
                other => self.fail(Failure::Unresponsive(Why::ErrorMessage(other))),
            },
            (QueueState::AwaitQueue, QueueMsg::Queue { expires_at }) => {
                self.deadline_ms = Some(backstop(now, expires_at, RANDOM_QUEUE_TTL_MS));
                self.state = QueueState::AwaitPaired;
                vec![QueueAction::Notify(QueueEvent::Queued { expires_at })]
            }
            (QueueState::AwaitPaired, QueueMsg::Paired { room, first }) => {
                self.state = QueueState::Done;
                self.stop_clocks();
                vec![QueueAction::Notify(QueueEvent::Paired { room, first })]
            }
            _ => self.out_of_order(),
        }
    }

    /// 順番違いの文（`queue`の前の`paired`・2回目の`queue`など）。
    fn out_of_order(&mut self) -> Vec<QueueAction> {
        self.fail(Failure::Unresponsive(Why::BadMessage(MsgError::BadValue(
            "t",
        ))))
    }

    /// 時刻を進める。期限を過ぎていれば失敗にし、pingの時刻ならpingを送る。
    pub fn poll(&mut self, now: Now) -> Vec<QueueAction> {
        if self.is_finished() || self.state == QueueState::Connecting {
            return Vec::new();
        }
        if let Some(d) = self.deadline_ms
            && now.ms >= d
        {
            let f = match self.state {
                QueueState::AwaitQueue => Failure::Unresponsive(Why::NoRoom),
                _ => Failure::Expired,
            };
            return self.fail(f);
        }
        // pingより先に調べる。後にすると切る時刻にもう1通pingを送ってしまう。
        if self.pings.silent(now) {
            return self.fail(Failure::Unresponsive(Why::NoPong));
        }
        match self.pings.due(now) {
            Some(p) => vec![QueueAction::Send(p)],
            None => Vec::new(),
        }
    }
}

// こちらの期限（`backstop`）はサーバーの期限より`DEADLINE_GRACE_MS`だけ後ろにする。0だとサーバーの4408が届く前に失敗にしうる。
const _: () = assert!(DEADLINE_GRACE_MS > 0);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room::{
        PING_INTERVAL_MS, PING_TEXT, PONG_TIMEOUT_MS, ROOM_NAME_BAD_NAMES, RoomNameError,
    };

    const RULES: &str = include_str!("../../../tests/fixtures/room/rules.json");
    const ASSIGNED: &str = "q.0123456789abcdef0123456789abcd";

    fn t(ms: u64) -> Now {
        // 壁の時計は単調な時計と別の値にずらしておく（同じ値だと取り違えても通る）。
        Now {
            ms,
            unix_secs: 1_790_000_000 + ms / 1000,
        }
    }

    fn paired_text(room: &str, order: &str) -> String {
        format!(r#"{{"t":"paired","room":"{room}","order":"{order}"}}"#)
    }

    fn failed(why: Why) -> Vec<QueueAction> {
        vec![QueueAction::Notify(QueueEvent::Failed(
            Failure::Unresponsive(why),
        ))]
    }

    /// 見本の`random_`で始まるキーを全部このファイルの定数と比べる。比べていないキーが残れば失敗する。
    #[test]
    fn constants_match_the_random_keys_of_the_rules_fixture() {
        let list = parse_flat(RULES).expect("rules.json は平らな JSON");
        let mut seen = Vec::new();
        for (k, v) in &list {
            if !k.starts_with("random_") {
                continue;
            }
            seen.push(k.to_string());
            use crate::room::JsonValue as V;
            match (k.as_ref(), v) {
                ("random_path_prefix", V::Str(s)) => assert_eq!(s, RANDOM_PATH_PREFIX),
                ("random_room_prefix", V::Str(s)) => assert_eq!(s, RANDOM_ROOM_PREFIX),
                ("random_room_hex_len", V::Int(n)) => {
                    assert_eq!(*n as usize, RANDOM_ROOM_HEX_LEN)
                }
                ("random_queue_ttl_ms", V::Int(n)) => {
                    assert_eq!(*n as u64, RANDOM_QUEUE_TTL_MS)
                }
                ("random_room_ttl_ms", V::Int(n)) => assert_eq!(*n as u64, RANDOM_ROOM_TTL_MS),
                other => panic!("見本の鍵を知らない、または型が違う: {other:?}"),
            }
        }
        assert_eq!(seen.len(), 5, "見本の random_ の鍵: {seen:?}");
    }

    #[test]
    fn the_random_path_carries_a_plain_decimal_build_and_the_client_query() {
        assert_eq!(random_path(0, None), "/v0/random/0");
        assert_eq!(random_path(403_920, None), "/v0/random/403920");
        assert_eq!(random_path(u32::MAX, None), "/v0/random/4294967295");
        let id = [0xAB; CLIENT_ID_BYTES];
        assert_eq!(
            random_path(7, Some(&id)),
            format!("/v0/random/7?cid={}", "ab".repeat(CLIENT_ID_BYTES))
        );
        // ルームのパスの問いと同じ書き方（サーバーのparseClientIdが読む形）。
        let room = RoomName::parse("r").unwrap();
        assert_eq!(
            room.path_with_client(&id).split_once('?').map(|x| x.1),
            random_path(7, Some(&id)).split_once('?').map(|x| x.1)
        );
    }

    #[test]
    fn an_assigned_room_has_exactly_one_shape_and_cannot_be_typed() {
        let ok = AssignedRoom::parse(ASSIGNED).expect("割り当ての形");
        assert_eq!(ok.name().as_str(), ASSIGNED);
        assert_eq!(ok.name().path(), format!("/v0/rooms/{ASSIGNED}"));
        for bad in [
            "",
            "q.",
            "q.0123456789abcdef0123456789abc",
            "q.0123456789abcdef0123456789abcde",
            "q.0123456789ABCDEF0123456789abcd",
            "q.0123456789abcdeg0123456789abcd",
            "Q.0123456789abcdef0123456789abcd",
            "w.0123456789abcdef0123456789abcd",
            "q-0123456789abcdef0123456789abcd",
            " q.0123456789abcdef0123456789abc",
            "q.0123456789abcdef0123456789abc\n",
            "q.0123456789abcdef0123456789abcd/",
            "q.0123456789abcdef0123456789abc／",
        ] {
            assert_eq!(AssignedRoom::parse(bad), None, "{bad:?}");
        }
        // 利用者は`q.`で始まる名前を打てないがサーバーの決まりは通る。
        assert_eq!(
            RoomName::parse(ASSIGNED),
            Err(RoomNameError::ReservedPrefix)
        );
        assert!(RoomName::parse_server_rules(ASSIGNED).is_ok());
        assert!(RoomName::accepts_char('.'), "`.` 自体は使える");
        assert!(!ROOM_NAME_BAD_NAMES.contains(&ASSIGNED));
        // 利用者が打てる名前は割り当ての形にならない。
        for typed in [
            "q",
            "q0123456789abcdef0123456789abcd",
            "0123456789abcdef0123456789abcd",
            "room-1",
            "Q_0",
        ] {
            assert_eq!(AssignedRoom::parse(typed), None, "{typed}");
        }
        // 画面・ログに出さない名はDebugにも出ない。
        assert!(!format!("{ok:?}").contains("0123456789"));
        let ev = QueueEvent::Paired {
            room: ok,
            first: true,
        };
        assert!(!format!("{ev:?}").contains("0123456789"));
        let msg = QueueMsg::Paired {
            room: ok,
            first: false,
        };
        assert!(!format!("{msg:?}").contains("0123456789"));
    }

    #[test]
    fn queue_messages_read_and_malformed_ones_are_refused() {
        assert_eq!(
            parse_queue_message(r#"{"t":"queue","expires_at":1790000600}"#),
            Ok(QueueMsg::Queue {
                expires_at: 1_790_000_600
            })
        );
        let room = AssignedRoom::parse(ASSIGNED).unwrap();
        assert_eq!(
            parse_queue_message(&paired_text(ASSIGNED, "first")),
            Ok(QueueMsg::Paired { room, first: true })
        );
        assert_eq!(
            parse_queue_message(&paired_text(ASSIGNED, "second")),
            Ok(QueueMsg::Paired { room, first: false })
        );
        assert_eq!(parse_queue_message(r#"{"t":"pong"}"#), Ok(QueueMsg::Pong));
        assert_eq!(
            parse_queue_message(r#"{"t":"error","code":"expired"}"#),
            Ok(QueueMsg::Error {
                code: Some(CloseCode::Expired)
            })
        );
        for (text, want) in [
            (paired_text(ASSIGNED, "third"), MsgError::BadValue("order")),
            (paired_text("room-1", "first"), MsgError::BadValue("room")),
            (
                paired_text(&ASSIGNED.to_uppercase(), "first"),
                MsgError::BadValue("room"),
            ),
            (
                r#"{"t":"paired","order":"first"}"#.to_owned(),
                MsgError::Missing("room"),
            ),
            (
                format!(r#"{{"t":"paired","room":"{ASSIGNED}"}}"#),
                MsgError::Missing("order"),
            ),
            (
                r#"{"t":"queue"}"#.to_owned(),
                MsgError::Missing("expires_at"),
            ),
            (
                r#"{"t":"queue","expires_at":-1}"#.to_owned(),
                MsgError::BadValue("expires_at"),
            ),
            (
                r#"{"t":"room","role":"host","expires_at":1790000600}"#.to_owned(),
                MsgError::UnknownType,
            ),
            (
                r#"{"t":"peer","code":"Abc"}"#.to_owned(),
                MsgError::UnknownType,
            ),
        ] {
            assert_eq!(parse_queue_message(&text), Err(want), "{text}");
        }
        assert!(matches!(
            parse_queue_message(&"x".repeat(MESSAGE_MAX_BYTES + 1)),
            Err(MsgError::TooLarge { .. })
        ));
    }

    fn joined(c: &mut QueueClient, at: u64) -> Vec<QueueAction> {
        assert_eq!(c.on_upgraded(t(at)), vec![]);
        c.on_text(
            t(at + 20),
            &format!(
                r#"{{"t":"queue","expires_at":{}}}"#,
                t(at + 20).unix_secs + RANDOM_QUEUE_TTL_MS / 1000
            ),
        )
    }

    #[test]
    fn the_client_waits_then_gets_the_assigned_room_and_finishes() {
        let mut c = QueueClient::new();
        assert_eq!(c.state(), QueueState::Connecting);
        let want_expires = t(20).unix_secs + RANDOM_QUEUE_TTL_MS / 1000;
        assert_eq!(
            joined(&mut c, 0),
            vec![QueueAction::Notify(QueueEvent::Queued {
                expires_at: want_expires
            })]
        );
        assert_eq!(c.state(), QueueState::AwaitPaired);
        // 待つ間もpingを送り、pongを受ける。
        assert_eq!(
            c.poll(t(PING_INTERVAL_MS + 1)),
            vec![QueueAction::Send(PING_TEXT.to_owned())]
        );
        assert_eq!(
            c.on_text(t(PING_INTERVAL_MS + 40), r#"{"t":"pong"}"#),
            vec![]
        );
        let room = AssignedRoom::parse(ASSIGNED).unwrap();
        assert_eq!(
            c.on_text(t(60_000), &paired_text(ASSIGNED, "second")),
            vec![QueueAction::Notify(QueueEvent::Paired {
                room,
                first: false
            })]
        );
        assert!(c.is_finished());
        assert_eq!(c.state(), QueueState::Done);
        assert_eq!(c.next_wake(), None, "終わったら時計を止める");
        // サーバーの1000は終わった後なので何も起こさない。
        assert_eq!(c.on_close(1000), vec![]);
        assert_eq!(c.state(), QueueState::Done);
        let mut c = QueueClient::new();
        joined(&mut c, 0);
        assert_eq!(
            c.on_text(t(1_000), &paired_text(ASSIGNED, "first")),
            vec![QueueAction::Notify(QueueEvent::Paired {
                room,
                first: true
            })]
        );
    }

    #[test]
    fn the_client_refuses_room_messages_and_a_pairing_out_of_order() {
        let order = |m| failed(Why::BadMessage(m));
        let mut c = QueueClient::new();
        c.on_upgraded(t(0));
        assert_eq!(
            c.on_text(
                t(10),
                r#"{"t":"room","role":"host","expires_at":1790000600}"#
            ),
            order(MsgError::UnknownType)
        );
        let mut c = QueueClient::new();
        c.on_upgraded(t(0));
        assert_eq!(
            c.on_text(t(10), &paired_text(ASSIGNED, "first")),
            order(MsgError::BadValue("t")),
            "queue の前の paired"
        );
        let mut c = QueueClient::new();
        joined(&mut c, 0);
        assert_eq!(
            c.on_text(t(10), r#"{"t":"queue","expires_at":1790000600}"#),
            order(MsgError::BadValue("t")),
            "2 回目の queue"
        );
        let mut c = QueueClient::new();
        assert_eq!(
            c.on_text(t(10), r#"{"t":"queue","expires_at":1790000600}"#),
            order(MsgError::BadValue("t")),
            "101 の前の文"
        );
    }

    #[test]
    fn the_client_fails_on_early_closes_expiry_and_silence() {
        // ペアになる前の1000は早すぎる終わり。
        let mut c = QueueClient::new();
        joined(&mut c, 0);
        assert_eq!(c.on_close(1000), failed(Why::Closed(1000)));
        // 待ち列の期限（サーバーの4408）。
        let mut c = QueueClient::new();
        joined(&mut c, 0);
        assert_eq!(
            c.on_close(4408),
            vec![QueueAction::Notify(QueueEvent::Failed(Failure::Expired))]
        );
        // サーバーがerrorを送ってから閉じる形。
        let mut c = QueueClient::new();
        joined(&mut c, 0);
        assert_eq!(
            c.on_text(t(100), r#"{"t":"error","code":"expired"}"#),
            vec![QueueAction::Notify(QueueEvent::Failed(Failure::Expired))]
        );
        let mut c = QueueClient::new();
        joined(&mut c, 0);
        assert_eq!(
            c.on_text(t(100), r#"{"t":"error","code":"bad_message"}"#),
            failed(Why::ErrorMessage(Some(CloseCode::BadMessage)))
        );
        // こちらの予備の期限（サーバーの期限の後ろ）。手前では失敗にしない。
        let mut c = QueueClient::new();
        joined(&mut c, 0);
        let deadline = c.deadline_at().expect("待ち列の期限");
        assert_eq!(
            deadline,
            20 + RANDOM_QUEUE_TTL_MS + DEADLINE_GRACE_MS,
            "待ち列の期限 + 予備"
        );
        assert!(
            !c.poll(t(deadline - 1))
                .iter()
                .any(|a| matches!(a, QueueAction::Notify(QueueEvent::Failed(_))))
        );
        assert_eq!(
            c.poll(t(deadline)),
            vec![QueueAction::Notify(QueueEvent::Failed(Failure::Expired))]
        );
        // 101の後にqueueが来ない。
        let mut c = QueueClient::new();
        c.on_upgraded(t(0));
        assert_eq!(c.poll(t(ROOM_GREETING_TIMEOUT_MS)), failed(Why::NoRoom));
        // pingにpongが来ない。
        let mut c = QueueClient::new();
        joined(&mut c, 0);
        assert_eq!(c.poll(t(PING_INTERVAL_MS)).len(), 1);
        assert_eq!(
            c.poll(t(PING_INTERVAL_MS + PONG_TIMEOUT_MS)),
            failed(Why::NoPong)
        );
        // 接続できない・429・受信の誤り。
        let mut c = QueueClient::new();
        assert_eq!(c.on_transport_failed(), failed(Why::NoAnswer));
        let mut c = QueueClient::new();
        assert_eq!(
            c.on_http_refused(429, r#"{"error":"rate_limited","retry_after":60}"#),
            vec![QueueAction::Notify(QueueEvent::Failed(
                Failure::RateLimited {
                    retry_after_secs: 60
                }
            ))]
        );
        let mut c = QueueClient::new();
        joined(&mut c, 0);
        assert_eq!(c.on_transport_failed(), failed(Why::Lost));
        // 終わった後に何が来ても何も起こさない。
        assert_eq!(c.on_text(t(1), &paired_text(ASSIGNED, "first")), vec![]);
        assert_eq!(c.on_close(4408), vec![]);
        assert_eq!(c.poll(t(10_000_000)), vec![]);
    }
}
