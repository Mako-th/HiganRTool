//! ルーム名ごとの一覧を読み書きするクライアント。サーバーの側は`src/server/src/lobby.ts`。
//! 一覧には同じルーム名を打った人が載る。相手を待っている人（待機中）を選ぶと対戦し、対戦しているペア（試合中）を選ぶと観戦する。
//!
//! 接続は2種類ある:
//! - 見る接続（[`LobbyClient`]）: 接続した直後と変わるたびに一覧の全体が届く。`create`を送ると待機中の1件として載り、2人用のルームの名前（`r.…`）が割り当てられる。載せている間は接続を持ち続ける
//! - 試合中の1件を載せる接続（[`crate::watch_list::HostClient::new_lobby`]）: 対戦が成立した後にマッチのホストが別に接続して`post`を送る。手順はランダム対戦の一覧と同じ
//!
//! 割り当てられたルーム名とチケットは画面にもログにも出さない（`Debug`でも隠す）。
//! ソケットも時計も持たない。監視のスレッドで動かす。
#![forbid(unsafe_code)]

use crate::room::{
    Action, CloseCode, Failure, Fields, JsonAt, JsonValue, MESSAGE_MAX_BYTES, MsgError, Now,
    ROOM_GREETING_TIMEOUT_MS, RoomName, SeatTicket, Why, classify_http, parse_flat_with_items,
    push_percent_encoded,
};
use crate::watch_list::{
    HostMsg, ListStatus, Pings, PostFields, WATCH_NAME_MAX, WATCH_ROW_WORDS, WatchName, WatchRow,
    close_failure, error_failure, json_escaped, parse_host_message, post_text, read_row, wake_min,
};
use crate::wire::Mode;

// ---------------- サーバーの決まり（見本tests/fixtures/room/rules.jsonのlobby_*） ----------------

/// 一覧のパスの先頭。後ろにビルドの識別（10進）とルーム名（パーセント符号化）が続く（`rules.ts`の`LOBBY_PATH_PREFIX`）。
pub const LOBBY_PATH_PREFIX: &str = "/v0/lobby/";
/// 待機中の1件に割り当てる2人用のルームの名前の形。先頭の`r.`に乱数の16進30文字が続く（`rules.ts`の`LOBBY_ROOM_PREFIX`・`LOBBY_ROOM_HEX_LEN`）。
/// 利用者は`r.`で始まるルーム名を使えない（[`RoomName::parse`]が断る）ので利用者のルームとは重ならない。
pub const LOBBY_ROOM_PREFIX: &str = "r.";
pub const LOBBY_ROOM_HEX_LEN: usize = 30;
/// 1つの一覧に載る件数の上限。待機中と試合中の合計（サーバーの`LOBBY_MAX_TOTAL`）。
pub const LOBBY_ROWS_MAX: usize = 20;
/// 一覧の1通の長さの上限（バイト。サーバーの`LOBBY_LIST_MAX_BYTES`）。
pub const LOBBY_LIST_MAX_BYTES: usize = 8 * 1024;

const _: () = assert!(LOBBY_ROOM_PREFIX.len() + LOBBY_ROOM_HEX_LEN == crate::room::ROOM_NAME_MAX);

/// 一覧へ接続するパス（`/v0/lobby/<ビルドの識別>/<ルーム名>`）。ビルドの識別の先頭に0は付けない。
/// ルーム名は打った文字のまま渡す。表記の違いはサーバーが揃える。
pub fn lobby_path(build: u32, name: &RoomName) -> String {
    let mut out = format!("{LOBBY_PATH_PREFIX}{build}/");
    push_percent_encoded(&mut out, name.as_str());
    out
}

// ---------------- 割り当てのルーム名 ----------------

/// 待機中の1件にサーバーが割り当てた2人用のルームの名前。`r.`と小文字の16進30文字の形だけを受け入れる。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct LobbyRoom(RoomName);

impl core::fmt::Debug for LobbyRoom {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("LobbyRoom(..)")
    }
}

impl LobbyRoom {
    /// サーバーから届いた名前を読む。形が違えば`None`。
    pub fn parse(raw: &str) -> Option<LobbyRoom> {
        crate::room::parse_assigned(raw, LOBBY_ROOM_PREFIX, LOBBY_ROOM_HEX_LEN).map(LobbyRoom)
    }

    pub fn name(&self) -> RoomName {
        self.0
    }

    /// スレッドの間で渡すためにu32の列に詰める（受け渡しのバッファはアトミック変数の並び）。入れるのは`r.`の後ろの16進だけ。
    pub fn to_words(&self) -> [u32; LOBBY_ROOM_WORDS] {
        let mut bytes = [0u8; LOBBY_ROOM_WORDS * 4];
        let hex = self
            .0
            .as_str()
            .as_bytes()
            .get(LOBBY_ROOM_PREFIX.len()..)
            .unwrap_or(&[]);
        for (d, s) in bytes.iter_mut().zip(hex) {
            *d = *s;
        }
        let mut w = [0u32; LOBBY_ROOM_WORDS];
        for (d, c) in w.iter_mut().zip(bytes.chunks(4)) {
            *d = u32::from_le_bytes(c.try_into().unwrap_or([0; 4]));
        }
        w
    }

    /// `to_words`の逆。形が違えば`None`（全部0のときも）。
    /// ゲームのスレッドが一覧を読むときに呼ぶので確保しない。
    pub fn from_words(w: &[u32; LOBBY_ROOM_WORDS]) -> Option<LobbyRoom> {
        const P: usize = LOBBY_ROOM_PREFIX.len();
        let mut bytes = [0u8; P + LOBBY_ROOM_WORDS * 4];
        bytes[..P].copy_from_slice(LOBBY_ROOM_PREFIX.as_bytes());
        for (c, v) in bytes[P..].chunks_mut(4).zip(w) {
            c.copy_from_slice(&v.to_le_bytes());
        }
        let s = core::str::from_utf8(bytes.get(..P + LOBBY_ROOM_HEX_LEN)?).ok()?;
        LobbyRoom::parse(s)
    }
}

/// [`LobbyRoom::to_words`]のワードの数。
pub const LOBBY_ROOM_WORDS: usize = LOBBY_ROOM_HEX_LEN.div_ceil(4);

// ---------------- 一覧の行 ----------------

/// 待機中の1件。選ぶと`room`のルームにguestとして入る。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitRow {
    pub name: WatchName,
    pub room: LobbyRoom,
}

/// 試合中の1件。選ぶと`row`にある観戦用のルーム（`w.…`）に観戦者として入る。
/// `watch`: 観戦を許可しているかどうか。許可していないペアも一覧には載る。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayRow {
    pub row: WatchRow,
    pub watch: bool,
}

impl PlayRow {
    /// 観戦に入れるかどうか。観戦を許可していて満員でないときだけtrue。
    pub fn can_watch(&self) -> bool {
        self.watch && !self.row.is_full()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LobbyRow {
    Wait(WaitRow),
    Play(PlayRow),
}

impl LobbyRow {
    pub const EMPTY: LobbyRow = LobbyRow::Play(PlayRow {
        row: WatchRow::EMPTY,
        watch: false,
    });

    /// 一覧の接続のスレッドからゲームのスレッドへ渡すためにu32の列に詰める。
    /// - ワード0: 下位8ビットは種類（1 = 待機中、2 = 試合中）。bit8は観戦を許可しているかどうか（試合中だけ）
    /// - 待機中のワード1から: 名前8、名前の長さ1、割り当てのルーム名8
    /// - 試合中のワード1から: [`WatchRow::to_words`]の20
    pub fn to_words(&self) -> [u32; LOBBY_ROW_WORDS] {
        let mut w = [0u32; LOBBY_ROW_WORDS];
        match self {
            LobbyRow::Wait(r) => {
                w[0] = ROW_TAG_WAIT;
                let mut bytes = [0u8; WATCH_NAME_MAX];
                for (d, s) in bytes.iter_mut().zip(r.name.as_str().as_bytes()) {
                    *d = *s;
                }
                for (d, c) in w[1..=NAME_WORDS].iter_mut().zip(bytes.chunks(4)) {
                    *d = u32::from_le_bytes(c.try_into().unwrap_or([0; 4]));
                }
                w[1 + NAME_WORDS] = r.name.len() as u32;
                let at = 2 + NAME_WORDS;
                w[at..at + LOBBY_ROOM_WORDS].copy_from_slice(&r.room.to_words());
            }
            LobbyRow::Play(p) => {
                w[0] = ROW_TAG_PLAY | (u32::from(p.watch) << 8);
                w[1..].copy_from_slice(&p.row.to_words());
            }
        }
        w
    }

    /// `to_words`の逆。中身が決まりに合わなければ`None`。書いている途中のワードを読んでも行として扱わないための保険。
    pub fn from_words(w: &[u32; LOBBY_ROW_WORDS]) -> Option<LobbyRow> {
        match w[0] & 0xFF {
            ROW_TAG_WAIT => {
                let mut bytes = [0u8; WATCH_NAME_MAX];
                for (c, v) in bytes.chunks_mut(4).zip(&w[1..=NAME_WORDS]) {
                    c.copy_from_slice(&v.to_le_bytes());
                }
                let len = usize::try_from(w[1 + NAME_WORDS]).ok()?;
                let name = WatchName::parse(core::str::from_utf8(bytes.get(..len)?).ok()?)?;
                let at = 2 + NAME_WORDS;
                let room = LobbyRoom::from_words(w[at..at + LOBBY_ROOM_WORDS].try_into().ok()?)?;
                Some(LobbyRow::Wait(WaitRow { name, room }))
            }
            ROW_TAG_PLAY => Some(LobbyRow::Play(PlayRow {
                row: WatchRow::from_words(w[1..].try_into().ok()?)?,
                watch: (w[0] >> 8) & 1 == 1,
            })),
            _ => None,
        }
    }
}

const ROW_TAG_WAIT: u32 = 1;
const ROW_TAG_PLAY: u32 = 2;
const NAME_WORDS: usize = WATCH_NAME_MAX / 4;

/// [`LobbyRow::to_words`]のワードの数。種類の1と試合中の20。待機中の行は18で収まる。
pub const LOBBY_ROW_WORDS: usize = 1 + WATCH_ROW_WORDS;
const _: () = assert!(2 + NAME_WORDS + LOBBY_ROOM_WORDS <= LOBBY_ROW_WORDS);

// ---------------- ゲームのスレッドが読む一覧 ----------------

/// メニューが読む一覧のコピー。ゲームのスレッドで確保しないように固定の長さの配列で持つ。書くのは一覧の接続のスレッド。
/// 行はサーバーが送った順（待機中 → 試合中）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LobbySnapshot {
    pub status: ListStatus,
    len: usize,
    rows: [LobbyRow; LOBBY_ROWS_MAX],
}

impl LobbySnapshot {
    pub const EMPTY: LobbySnapshot = LobbySnapshot {
        status: ListStatus::Loading,
        len: 0,
        rows: [LobbyRow::EMPTY; LOBBY_ROWS_MAX],
    };

    pub fn rows(&self) -> &[LobbyRow] {
        self.rows.get(..self.len).unwrap_or(&[])
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 一覧を入れ替える。`LOBBY_ROWS_MAX`を超える行は捨てる。
    pub fn set(&mut self, status: ListStatus, rows: &[LobbyRow]) {
        self.status = status;
        self.len = rows.len().min(LOBBY_ROWS_MAX);
        for (d, s) in self.rows.iter_mut().zip(rows) {
            *d = *s;
        }
    }

    /// 1行足す。戻り値: 足せたかどうか（満杯なら足さない）
    pub fn push(&mut self, row: LobbyRow) -> bool {
        match self.rows.get_mut(self.len) {
            Some(slot) => {
                *slot = row;
                self.len += 1;
                true
            }
            None => false,
        }
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }
}

impl Default for LobbySnapshot {
    fn default() -> Self {
        LobbySnapshot::EMPTY
    }
}

fn read_lobby_row(pairs: &[(std::borrow::Cow<'_, str>, JsonValue<'_>)]) -> Option<LobbyRow> {
    let f = Fields(pairs);
    match f.str("kind").ok()? {
        "wait" => Some(LobbyRow::Wait(WaitRow {
            name: WatchName::parse(f.str("name").ok()?)?,
            room: LobbyRoom::parse(f.str("room").ok()?)?,
        })),
        "play" => {
            let watch = match f.get("watch") {
                Some(JsonValue::Bool(b)) => *b,
                _ => return None,
            };
            Some(LobbyRow::Play(PlayRow {
                row: read_row(pairs)?,
                watch,
            }))
        }
        _ => None,
    }
}

// ---------------- サーバーから届く文 ----------------

/// 見る接続に届くメッセージ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LobbyMsg {
    /// 一覧の全体。決まりに合わない行は捨てて`skipped`に数える。サーバーはそういう行を送らないので0でなければサーバーか途中の経路に異常がある。
    List {
        rows: Vec<LobbyRow>,
        skipped: usize,
    },
    /// `create`が通った。`room`は割り当てられたルーム名。
    Created {
        room: LobbyRoom,
    },
    Pong,
    /// サーバーが閉じる直前に送る1通。知らない理由なら`code`は`None`。
    Error {
        code: Option<CloseCode>,
    },
}

pub fn parse_lobby_message(text: &str) -> Result<LobbyMsg, MsgError> {
    if text.len() > LOBBY_LIST_MAX_BYTES {
        return Err(MsgError::TooLarge { bytes: text.len() });
    }
    let (head, items) = parse_flat_with_items(text, "items", LOBBY_ROWS_MAX)
        .map_err(|JsonAt(at)| MsgError::NotJson { at })?;
    let f = Fields(&head);
    match f.str("t")? {
        "list" => {
            // `items`がないか配列でなければ一覧として読まない。
            if !matches!(f.get("items"), Some(JsonValue::Other)) {
                return Err(MsgError::Missing("items"));
            }
            let rows: Vec<LobbyRow> = items.iter().filter_map(|p| read_lobby_row(p)).collect();
            let skipped = items.len() - rows.len();
            Ok(LobbyMsg::List { rows, skipped })
        }
        // 一覧以外のメッセージは短い。長いものは中を読まずに断る。
        _ if text.len() > MESSAGE_MAX_BYTES => Err(MsgError::TooLarge { bytes: text.len() }),
        "created" => {
            let room = LobbyRoom::parse(f.str("room")?).ok_or(MsgError::BadValue("room"))?;
            Ok(LobbyMsg::Created { room })
        }
        "pong" => Ok(LobbyMsg::Pong),
        "error" => Ok(LobbyMsg::Error {
            code: CloseCode::from_name(f.str("code")?),
        }),
        _ => Err(MsgError::UnknownType),
    }
}

/// 試合中の1件を載せる接続に届くメッセージを読む。
/// この接続にも最初は一覧の全体が届く。サーバーは`post`を受けるまで見る接続と区別できないため。使わないので`Ignored`にする。
/// ほかは[`parse_host_message`]と同じ（`listed`・`pong`・`error`）。
pub(crate) fn parse_lobby_host_message(text: &str) -> Result<HostMsg, MsgError> {
    if text.len() > LOBBY_LIST_MAX_BYTES {
        return Err(MsgError::TooLarge { bytes: text.len() });
    }
    let (head, _) = parse_flat_with_items(text, "items", LOBBY_ROWS_MAX)
        .map_err(|JsonAt(at)| MsgError::NotJson { at })?;
    if Fields(&head).str("t")? == "list" {
        return Ok(HostMsg::Ignored);
    }
    parse_host_message(text)
}

// ---------------- 試合中を載せる文 ----------------

/// 試合中の1件を載せるために最初に送る中身（`post`）。
/// `room`: 対戦した2人用のルームの名前（`create`で割り当てられたもの）。サーバーはここから観戦用のルーム名`w.…`を求める。画面にもログにも出さない
/// `ticket`: そのルームで対戦が成立したときに受け取ったチケット。サーバーは`w.…`に対して正しいチケットがなければ載せない
#[derive(Clone, Copy)]
pub struct LobbyPosting {
    pub room: LobbyRoom,
    pub p1: WatchName,
    pub p2: WatchName,
    pub mode: Mode,
    pub delay: u8,
    /// 観戦を許可しているかどうか。許可していないペアも載せ、一覧では観戦を選べなくする。
    pub watch: bool,
    pub cap: u8,
    pub ticket: SeatTicket,
}

impl core::fmt::Debug for LobbyPosting {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("LobbyPosting(..)")
    }
}

/// `post`のメッセージを作る。エスケープのしかたは`watch_list::write_post`と同じ。
pub fn write_lobby_post(p: &LobbyPosting, watchers: u8) -> String {
    post_text(&PostFields {
        room: p.room.name().as_str(),
        p1: p.p1,
        p2: p.p2,
        mode: p.mode,
        delay: p.delay,
        watch: Some(p.watch),
        watchers,
        cap: p.cap,
        ticket: p.ticket.as_str(),
    })
}

/// `create`のメッセージを作る。名前には`"`や`\`が入りうるのでエスケープする。
pub fn write_create(name: &WatchName) -> String {
    format!(
        r#"{{"t":"create","name":"{}"}}"#,
        json_escaped(name.as_str())
    )
}

// ---------------- 一覧の接続のステートマシン ----------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LobbyEvent {
    /// 一覧の全体。接続した直後と変わるたびに届く。
    List { rows: Vec<LobbyRow>, skipped: usize },
    /// 待機中の1件として載った。呼び手は割り当てられた`room`のルームに入って相手を待つ。
    Created { room: LobbyRoom },
    /// 終わった。載せていたなら一覧から消えている。
    /// `ListFull`: 載せる件数の上限（全体か1 IPあたり） / `RoomFull`: 見る接続の数の上限
    Failed(Failure),
}

/// 送るメッセージはcreateとpingだけ。
pub type LobbyAction = Action<LobbyEvent>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LobbyState {
    Connecting,
    /// 接続できた（HTTPの101）。最初の一覧を待っている。
    AwaitList,
    /// 一覧を見ている。
    Viewing,
    /// `create`を送った。`created`を待っている。
    AwaitCreated,
    /// 待機中の1件として載っている。接続が切れるまで続く。
    Waiting,
    Failed(Failure),
}

/// 見る接続の手順。
/// 1. 接続する前に`new`で作る
/// 2. 接続の結果を渡す。HTTPの101なら`on_upgraded`、ほかの応答なら`on_http_refused`、応答がなければ`on_transport_failed`
/// 3. 届いたメッセージを`on_text`、閉じられたときの番号を`on_close`に渡す。`next_wake`の時刻までに`poll`を呼ぶ
/// 4. 待機中の1件として載るなら最初の一覧が届いた後（`Viewing`）に`create`を呼ぶ
///
/// この手順が終わるのは失敗したときだけ。ルームや観戦に入るときとやめるときは呼び手が接続を捨てる。
#[derive(Debug, Clone)]
pub struct LobbyClient {
    state: LobbyState,
    deadline_ms: Option<u64>,
    pings: Pings,
}

impl Default for LobbyClient {
    fn default() -> Self {
        LobbyClient::new()
    }
}

impl LobbyClient {
    pub fn new() -> LobbyClient {
        LobbyClient {
            state: LobbyState::Connecting,
            deadline_ms: None,
            pings: Pings::default(),
        }
    }

    pub fn state(&self) -> LobbyState {
        self.state
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.state, LobbyState::Failed(_))
    }

    pub fn next_wake(&self) -> Option<u64> {
        wake_min(&[
            self.pings.next_ping_ms,
            self.deadline_ms,
            self.pings.silence_deadline(),
        ])
    }

    fn fail(&mut self, f: Failure) -> Vec<LobbyAction> {
        self.state = LobbyState::Failed(f);
        self.deadline_ms = None;
        self.pings.stop();
        vec![LobbyAction::Notify(LobbyEvent::Failed(f))]
    }

    fn out_of_order(&mut self) -> Vec<LobbyAction> {
        self.fail(Failure::Unresponsive(Why::BadMessage(MsgError::BadValue(
            "t",
        ))))
    }

    pub fn on_upgraded(&mut self, now: Now) -> Vec<LobbyAction> {
        if self.state != LobbyState::Connecting {
            return Vec::new();
        }
        self.state = LobbyState::AwaitList;
        self.deadline_ms = Some(now.ms.saturating_add(ROOM_GREETING_TIMEOUT_MS));
        self.pings.start(now);
        Vec::new()
    }

    pub fn on_http_refused(&mut self, status: u16, body: &str) -> Vec<LobbyAction> {
        if self.is_finished() {
            return Vec::new();
        }
        self.fail(classify_http(status, body))
    }

    pub fn on_transport_failed(&mut self) -> Vec<LobbyAction> {
        match self.state {
            LobbyState::Failed(_) => Vec::new(),
            LobbyState::Connecting => self.fail(Failure::Unresponsive(Why::NoAnswer)),
            _ => self.fail(Failure::Unresponsive(Why::Lost)),
        }
    }

    pub fn on_close(&mut self, code: u16) -> Vec<LobbyAction> {
        if self.is_finished() {
            return Vec::new();
        }
        self.fail(close_failure(code))
    }

    /// 待機中の1件として載せるように頼む。`Viewing`でなければ何もしない。
    pub fn create(&mut self, now: Now, name: &WatchName) -> Vec<LobbyAction> {
        if self.state != LobbyState::Viewing {
            return Vec::new();
        }
        self.state = LobbyState::AwaitCreated;
        self.deadline_ms = Some(now.ms.saturating_add(ROOM_GREETING_TIMEOUT_MS));
        vec![LobbyAction::Send(write_create(name))]
    }

    pub fn on_text(&mut self, _now: Now, text: &str) -> Vec<LobbyAction> {
        if self.is_finished() {
            return Vec::new();
        }
        self.pings.unanswered_ms = None;
        let msg = match parse_lobby_message(text) {
            Ok(m) => m,
            Err(e) => return self.fail(Failure::Unresponsive(Why::BadMessage(e))),
        };
        match (self.state, msg) {
            (LobbyState::Connecting, _) => self.out_of_order(),
            (_, LobbyMsg::Pong) => Vec::new(),
            (_, LobbyMsg::Error { code }) => self.fail(error_failure(code)),
            (LobbyState::AwaitList | LobbyState::Viewing, LobbyMsg::List { rows, skipped }) => {
                self.state = LobbyState::Viewing;
                self.deadline_ms = None;
                vec![LobbyAction::Notify(LobbyEvent::List { rows, skipped })]
            }
            // `create`と行き違いで届いた一覧。もう使わないので捨てる。
            (LobbyState::AwaitCreated | LobbyState::Waiting, LobbyMsg::List { .. }) => Vec::new(),
            (LobbyState::AwaitCreated, LobbyMsg::Created { room }) => {
                self.state = LobbyState::Waiting;
                self.deadline_ms = None;
                vec![LobbyAction::Notify(LobbyEvent::Created { room })]
            }
            _ => self.out_of_order(),
        }
    }

    pub fn poll(&mut self, now: Now) -> Vec<LobbyAction> {
        if self.is_finished() || self.state == LobbyState::Connecting {
            return Vec::new();
        }
        if let Some(d) = self.deadline_ms
            && now.ms >= d
        {
            return self.fail(Failure::Unresponsive(Why::NoRoom));
        }
        if self.pings.silent(now) {
            return self.fail(Failure::Unresponsive(Why::NoPong));
        }
        match self.pings.due(now) {
            Some(p) => vec![LobbyAction::Send(p)],
            None => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests;
