//! ランダム対戦の観戦の一覧を読み書きするクライアント。サーバーの側は`src/server/src/watch_list.ts`。
//! 一覧には進行中のランダム対戦が載り、観戦者はそこから1つ選んで観戦する。
//!
//! 接続は2種類ある:
//! - 載せる接続（[`HostClient`]）: ランダム対戦のホストが持ち続ける。接続したら`post`で対戦の情報を送り、`listed`が届けば載っている。観戦者の数が変わるたびに`count`を送る。切れたら一覧から消える
//! - 見る接続（[`ViewClient`]）: 観戦者が一覧を開いている間だけ持つ。接続した直後と変わるたびに一覧の全体が届く
//!
//! `post`には割り当てのルーム名（`q.…`）を書く。サーバーはそこから観戦用のルーム名（`w.…`）を計算し、一覧には`w.…`だけを載せる。
//! 割り当てのルーム名は画面にもログにも出さない（[`crate::room_queue::AssignedRoom`]の`Debug`でも隠す）。
//!
//! ソケットも時計も持たない。監視のスレッドで動かし、ゲームのスレッドでは呼ばない。
//! ゲームのスレッドへは一覧を[`WatchSnapshot`]と[`WatchRow::to_words`]で渡す。
#![forbid(unsafe_code)]

use crate::lobby::{LobbyPosting, parse_lobby_host_message, write_lobby_post};
use crate::room::{
    Action, CloseCode, Failure, Fields, JsonAt, JsonValue, MESSAGE_MAX_BYTES, MsgError, Now,
    PING_INTERVAL_MS, PING_TEXT, PONG_TIMEOUT_MS, ROOM_GREETING_TIMEOUT_MS, RoomName, SeatTicket,
    Why, classify_http, parse_flat, parse_flat_with_items, push_hex_lower,
};
use crate::room_queue::AssignedRoom;
use crate::spectate::MAX_SPECTATORS;
use crate::wire::Mode;

// ---------------- サーバーの決まり（見本tests/fixtures/room/rules.jsonのwatch_*） ----------------

/// 一覧のパスの先頭。後ろにビルドの識別（10進）と`post`か`view`が付く（`rules.ts`の`WATCH_PATH_PREFIX`）。
pub const WATCH_PATH_PREFIX: &str = "/v0/watch/";
pub const WATCH_POST_SEGMENT: &str = "post";
pub const WATCH_VIEW_SEGMENT: &str = "view";
/// 一覧の件数の上限（サーバーが全体で受ける数）。
pub const WATCH_ROWS_MAX: usize = 100;
/// 観戦者の上限として受ける値（サーバーの`WATCH_CAP_MAX`。観戦のホストの上限と同じ）。
pub const WATCH_CAP_MAX: usize = MAX_SPECTATORS;
/// 受けるディレイの最大（サーバーの`WATCH_DELAY_MAX`）。
pub const WATCH_DELAY_MAX: u8 = 15;
/// プレイヤー名の文字数の上限（サーバーの`WATCH_NAME_MAX`。HELLOのnameの上限と同じ）。
pub const WATCH_NAME_MAX: usize = crate::wire::NAME_MAX;
/// 一覧の1通の上限（バイト。サーバーの`WATCH_LIST_MAX_BYTES`）。ルームの1通の上限（2 KB）には収まらないので別に持つ。
pub const WATCH_LIST_MAX_BYTES: usize = 32 * 1024;
/// 観戦用のルーム名の先頭と、続くハッシュのバイト数（名前では16進の16文字。[`RoomName::spectate_of`]と同じ）。
const SPECTATE_PREFIX: &str = crate::room::SPECTATE_ROOM_PREFIX;
const HASH_BYTES: usize = 8;

const _: () = assert!(WATCH_CAP_MAX == 10);

/// このマッチを観戦させてよいかどうか。`own`は自分の`[spectate] enable = 1`、`peer`は相手の同じ設定（HELLOの +3のbit2で届く）。
/// 片方でも許可していなければどの入り方（ランダムマッチの一覧・観戦用のルーム・観戦コード・LANの観戦）の受付も作らない。
/// 2人が同じ2つの値から決めるのでどちらがホストになっても結果は同じ。
pub fn may_list(own: bool, peer: bool) -> bool {
    own && peer
}

/// 試合を一覧に載せる接続のパス（`/v0/watch/<ビルドの識別>/post`）。
pub fn watch_post_path(build: u32) -> String {
    format!("{WATCH_PATH_PREFIX}{build}/{WATCH_POST_SEGMENT}")
}

/// 一覧を見る接続のパス（`/v0/watch/<ビルドの識別>/view`）。
pub fn watch_view_path(build: u32) -> String {
    format!("{WATCH_PATH_PREFIX}{build}/{WATCH_VIEW_SEGMENT}")
}

// ---------------- 名前 ----------------

/// 一覧に載せるプレイヤー名。1〜32文字で前後に空白を持たない。
/// 使えるのはサーバーが受ける文字だけ（`RoomName::accepts_char`）。使えない文字の代わりに入れる`?`も含む。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WatchName {
    bytes: [u8; WATCH_NAME_MAX],
    len: u8,
}

impl core::fmt::Debug for WatchName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "WatchName({:?})", self.as_str())
    }
}

fn name_byte_ok(b: u8) -> bool {
    RoomName::accepts_char(char::from(b))
}

impl WatchName {
    pub const EMPTY: WatchName = WatchName {
        bytes: [0; WATCH_NAME_MAX],
        len: 0,
    };

    /// サーバーから届いた名前を読む。決まりに合わなければ`None`（呼ぶ側はその行を捨てる）。
    pub fn parse(s: &str) -> Option<WatchName> {
        let b = s.as_bytes();
        if b.is_empty() || b.len() > WATCH_NAME_MAX || !b.iter().all(|&c| name_byte_ok(c)) {
            return None;
        }
        if b.first() == Some(&b' ') || b.last() == Some(&b' ') {
            return None;
        }
        let mut bytes = [0u8; WATCH_NAME_MAX];
        bytes.get_mut(..b.len())?.copy_from_slice(b);
        Some(WatchName {
            bytes,
            len: b.len() as u8,
        })
    }

    /// 決まりに合わない名前も載せられる形に直す。送る側が使う。
    /// 前後の空白を除き、使えない文字を1文字ずつ`?`にして32文字で切る。空になれば`?`。
    pub fn lossy(s: &str) -> WatchName {
        let mut bytes = [0u8; WATCH_NAME_MAX];
        let mut n = 0usize;
        for c in s.trim_matches(' ').chars().take(WATCH_NAME_MAX) {
            let b = if c.is_ascii() && name_byte_ok(c as u8) {
                c as u8
            } else {
                b'?'
            };
            if let Some(slot) = bytes.get_mut(n) {
                *slot = b;
                n += 1;
            }
        }
        // 32文字で切った端の空白を除く。前後に空白がある名前はサーバーが断る。
        while n > 0 && bytes.get(n - 1) == Some(&b' ') {
            n -= 1;
            if let Some(slot) = bytes.get_mut(n) {
                *slot = 0;
            }
        }
        if n == 0 {
            bytes[0] = b'?';
            n = 1;
        }
        WatchName {
            bytes,
            len: n as u8,
        }
    }

    pub fn as_str(&self) -> &str {
        // 入るのはASCIIだけ。
        core::str::from_utf8(self.bytes.get(..usize::from(self.len)).unwrap_or(&[])).unwrap_or("")
    }

    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

// ---------------- 一覧の1行 ----------------

/// 一覧の1行。進行中のランダム対戦1つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchRow {
    /// 観戦用のルーム名の`w.`より後ろ（16進16文字）をバイト列にしたもの。
    pub hash: [u8; HASH_BYTES],
    pub p1: WatchName,
    pub p2: WatchName,
    pub mode: Mode,
    pub delay: u8,
    pub watchers: u8,
    /// 観戦者の数の上限。
    pub cap: u8,
}

/// `WatchRow::to_words`のワードの数。順にハッシュ2・1Pの名前8・2Pの名前8・名前の長さと同期方式とディレイで1・観戦者の数と上限で1。
pub const WATCH_ROW_WORDS: usize = 2 + WATCH_NAME_MAX / 4 + WATCH_NAME_MAX / 4 + 1 + 1;
const _: () = assert!(WATCH_NAME_MAX.is_multiple_of(4));

impl WatchRow {
    pub const EMPTY: WatchRow = WatchRow {
        hash: [0; HASH_BYTES],
        p1: WatchName::EMPTY,
        p2: WatchName::EMPTY,
        mode: Mode::Delay,
        delay: 0,
        watchers: 0,
        cap: 0,
    };

    /// 観戦者が上限に達しているかどうか。達していればメニューで選べない。
    pub fn is_full(&self) -> bool {
        self.watchers >= self.cap
    }

    /// 観戦用のルーム名（`w.` + ハッシュの16進）。観戦者はこのルームにguestとして入る。
    pub fn room_name(&self) -> Option<RoomName> {
        let mut s = String::with_capacity(SPECTATE_PREFIX.len() + 2 * HASH_BYTES);
        s.push_str(SPECTATE_PREFIX);
        push_hex_lower(&mut s, &self.hash);
        RoomName::parse_server_rules(&s).ok()
    }

    /// ゲームのスレッドへ渡すワードに詰める。監視の処理がアトミック変数に書く。
    pub fn to_words(&self) -> [u32; WATCH_ROW_WORDS] {
        let mut w = [0u32; WATCH_ROW_WORDS];
        let le = |c: &[u8]| u32::from_le_bytes(c.try_into().unwrap_or([0; 4]));
        let mut i = 0;
        let mut bytes = [0u8; HASH_BYTES + 2 * WATCH_NAME_MAX];
        for (d, s) in bytes
            .iter_mut()
            .zip(self.hash.iter().chain(&self.p1.bytes).chain(&self.p2.bytes))
        {
            *d = *s;
        }
        for chunk in bytes.chunks(4) {
            w[i] = le(chunk);
            i += 1;
        }
        let mode = u32::from(self.mode == Mode::Rollback);
        // ワード18: bit0〜7 = 1Pの名前の長さ、bit8〜15 = 2Pの名前の長さ、bit16 = rollbackかどうか、bit24〜31 = ディレイ。
        w[i] = u32::from(self.p1.len)
            | (u32::from(self.p2.len) << 8)
            | (mode << 16)
            | (u32::from(self.delay) << 24);
        // ワード19: bit0〜7 = 観戦者の数、bit8〜15 = 上限。
        w[i + 1] = u32::from(self.watchers) | (u32::from(self.cap) << 8);
        w
    }

    /// `to_words`の逆。長さ・文字・数が決まりに合わなければ`None`。
    /// 読んでいる途中で書き換えられて新旧の混ざったワードを正しい行として使わないための保険。
    pub fn from_words(w: &[u32; WATCH_ROW_WORDS]) -> Option<WatchRow> {
        let mut hash = [0u8; HASH_BYTES];
        for (c, v) in hash.chunks_mut(4).zip(&w[0..2]) {
            c.copy_from_slice(&v.to_le_bytes());
        }
        let name = |words: &[u32], len: u32| -> Option<WatchName> {
            let mut bytes = [0u8; WATCH_NAME_MAX];
            for (c, v) in bytes.chunks_mut(4).zip(words) {
                c.copy_from_slice(&v.to_le_bytes());
            }
            let len = usize::try_from(len).ok()?;
            let n = WatchName::parse(core::str::from_utf8(bytes.get(..len)?).ok()?)?;
            Some(n)
        };
        let meta = w[18];
        let p1 = name(&w[2..10], meta & 0xFF)?;
        let p2 = name(&w[10..18], (meta >> 8) & 0xFF)?;
        let mode = if (meta >> 16) & 1 == 1 {
            Mode::Rollback
        } else {
            Mode::Delay
        };
        let delay = u8::try_from(meta >> 24)
            .ok()
            .filter(|d| *d <= WATCH_DELAY_MAX)?;
        let watchers = (w[19] & 0xFF) as u8;
        let cap = ((w[19] >> 8) & 0xFF) as u8;
        (cap >= 1 && usize::from(cap) <= WATCH_CAP_MAX && watchers <= cap).then_some(WatchRow {
            hash,
            p1,
            p2,
            mode,
            delay,
            watchers,
            cap,
        })
    }
}

pub(crate) fn mode_wire(m: Mode) -> &'static str {
    match m {
        Mode::Rollback => "rollback",
        Mode::Delay => "delay",
    }
}

fn parse_hash(room: &str) -> Option<[u8; HASH_BYTES]> {
    let hex = room.strip_prefix(SPECTATE_PREFIX)?;
    if hex.len() != 2 * HASH_BYTES {
        return None;
    }
    let mut out = [0u8; HASH_BYTES];
    for (o, pair) in out.iter_mut().zip(hex.as_bytes().chunks(2)) {
        let digit = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        };
        *o = (digit(*pair.first()?)? << 4) | digit(*pair.get(1)?)?;
    }
    Some(out)
}

fn int_in(f: &Fields<'_, '_>, key: &'static str, lo: i64, hi: i64) -> Option<i64> {
    match f.get(key) {
        Some(JsonValue::Int(n)) if (lo..=hi).contains(n) => Some(*n),
        _ => None,
    }
}

/// サーバーの一覧の1行を読む。決まりの外なら`None`。
pub(crate) fn read_row(pairs: &[(std::borrow::Cow<'_, str>, JsonValue<'_>)]) -> Option<WatchRow> {
    let f = Fields(pairs);
    let hash = parse_hash(f.str("room").ok()?)?;
    let p1 = WatchName::parse(f.str("p1").ok()?)?;
    let p2 = WatchName::parse(f.str("p2").ok()?)?;
    let mode = match f.str("mode").ok()? {
        "rollback" => Mode::Rollback,
        "delay" => Mode::Delay,
        _ => return None,
    };
    let delay = int_in(&f, "delay", 0, i64::from(WATCH_DELAY_MAX))? as u8;
    let cap = int_in(&f, "cap", 1, WATCH_CAP_MAX as i64)? as u8;
    let watchers = int_in(&f, "watchers", 0, i64::from(cap))? as u8;
    Some(WatchRow {
        hash,
        p1,
        p2,
        mode,
        delay,
        watchers,
        cap,
    })
}

// ---------------- ゲームのスレッドが読む一覧 ----------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListStatus {
    /// まだ一覧が届いていない（接続している）。
    #[default]
    Loading,
    /// 一覧が届いている（0件でもここ）。
    Ready,
    /// 接続できなかった・切れた。
    Failed,
}

/// メニューが読む一覧。監視の処理が書き、ゲームのスレッドが読む。ゲームのスレッドで確保しないよう固定長の配列で持つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchSnapshot {
    pub status: ListStatus,
    len: usize,
    rows: [WatchRow; WATCH_ROWS_MAX],
}

impl WatchSnapshot {
    pub const EMPTY: WatchSnapshot = WatchSnapshot {
        status: ListStatus::Loading,
        len: 0,
        rows: [WatchRow::EMPTY; WATCH_ROWS_MAX],
    };

    pub fn rows(&self) -> &[WatchRow] {
        self.rows.get(..self.len).unwrap_or(&[])
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 行を入れ替える（`WATCH_ROWS_MAX`を越える分は捨てる）。
    pub fn set(&mut self, status: ListStatus, rows: &[WatchRow]) {
        self.status = status;
        self.len = rows.len().min(WATCH_ROWS_MAX);
        for (d, s) in self.rows.iter_mut().zip(rows) {
            *d = *s;
        }
    }

    /// 1行足す。戻り値: 足せたかどうか。満杯なら足さない。
    pub fn push(&mut self, row: WatchRow) -> bool {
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

impl Default for WatchSnapshot {
    fn default() -> Self {
        WatchSnapshot::EMPTY
    }
}

// ---------------- サーバーから届くメッセージ ----------------

/// 載せる接続に届くメッセージ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostMsg {
    /// `post`が通って一覧に載った。
    Listed,
    Pong,
    /// 一覧の全体。ルーム名ごとの一覧（[`crate::lobby`]）では載せる接続にも最初に届くが、使わないので読み捨てる。
    Ignored,
    /// サーバーが接続を閉じる直前に届く。`code`は閉じる理由で知らない名前なら`None`。
    Error {
        code: Option<CloseCode>,
    },
}

pub fn parse_host_message(text: &str) -> Result<HostMsg, MsgError> {
    if text.len() > MESSAGE_MAX_BYTES {
        return Err(MsgError::TooLarge { bytes: text.len() });
    }
    let list = parse_flat(text).map_err(|JsonAt(at)| MsgError::NotJson { at })?;
    let f = Fields(&list);
    match f.str("t")? {
        "listed" => Ok(HostMsg::Listed),
        "pong" => Ok(HostMsg::Pong),
        "error" => Ok(HostMsg::Error {
            code: CloseCode::from_name(f.str("code")?),
        }),
        _ => Err(MsgError::UnknownType),
    }
}

/// 見る接続に届くメッセージ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewMsg {
    /// 一覧の全体。決まりに合わない行は捨て、その数を`skipped`に入れる。
    /// サーバーはそのような行を送らないので0でなければサーバーか途中の経路が壊れている。
    List {
        rows: Vec<WatchRow>,
        skipped: usize,
    },
    Pong,
    Error {
        code: Option<CloseCode>,
    },
}

pub fn parse_view_message(text: &str) -> Result<ViewMsg, MsgError> {
    if text.len() > WATCH_LIST_MAX_BYTES {
        return Err(MsgError::TooLarge { bytes: text.len() });
    }
    let (head, items) = parse_flat_with_items(text, "items", WATCH_ROWS_MAX)
        .map_err(|JsonAt(at)| MsgError::NotJson { at })?;
    let f = Fields(&head);
    match f.str("t")? {
        "list" => {
            // `items`がないか配列でなければ一覧のメッセージではない。
            if !matches!(f.get("items"), Some(JsonValue::Other)) {
                return Err(MsgError::Missing("items"));
            }
            let rows: Vec<WatchRow> = items.iter().filter_map(|p| read_row(p)).collect();
            let skipped = items.len() - rows.len();
            Ok(ViewMsg::List { rows, skipped })
        }
        "pong" => Ok(ViewMsg::Pong),
        "error" => Ok(ViewMsg::Error {
            code: CloseCode::from_name(f.str("code")?),
        }),
        _ => Err(MsgError::UnknownType),
    }
}

/// 載せる接続が最初に送る`post`の中身。割り当てのルーム名とチケットは画面にもログにも出さない（`Debug`でも隠す）。
#[derive(Clone, Copy)]
pub struct Posting {
    /// 割り当てのルーム名。サーバーがここから観戦用のルーム名（`w.…`）を計算する。
    pub room: AssignedRoom,
    pub p1: WatchName,
    pub p2: WatchName,
    pub mode: Mode,
    pub delay: u8,
    pub cap: u8,
    /// 割り当てのルームで対戦が成立したときに受けたサイドのチケット。
    /// サーバーは計算した`w.…`について正しいチケットが付いた`post`だけを一覧に載せる。
    pub ticket: SeatTicket,
}

impl core::fmt::Debug for Posting {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Posting(..)")
    }
}

/// JSONの文字列に書ける形にエスケープする。名前には0x20〜0x7Eの文字しかないが、JSONが壊れないよう制御文字もエスケープする。
pub(crate) fn json_escaped(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

/// `post`のメッセージを作る。エスケープするのは`"`と`\`を含みうる名前だけ。
/// ルーム名・同期方式・チケットはエスケープの要らない文字だけなのを作るときに検証してある。
pub fn write_post(p: &Posting, watchers: u8) -> String {
    post_text(&PostFields {
        room: p.room.name().as_str(),
        p1: p.p1,
        p2: p.p2,
        mode: p.mode,
        delay: p.delay,
        watch: None,
        watchers,
        cap: p.cap,
        ticket: p.ticket.as_str(),
    })
}

/// `post`のメッセージの中身。ランダム対戦の一覧とルーム名ごとの一覧の両方で使う。
pub(crate) struct PostFields<'a> {
    pub room: &'a str,
    pub p1: WatchName,
    pub p2: WatchName,
    pub mode: Mode,
    pub delay: u8,
    /// 観戦を許可しているペアかどうか。ルーム名ごとの一覧だけで使い、ランダム対戦の一覧では`None`。
    pub watch: Option<bool>,
    pub watchers: u8,
    pub cap: u8,
    pub ticket: &'a str,
}

pub(crate) fn post_text(f: &PostFields<'_>) -> String {
    let watch = match f.watch {
        Some(w) => format!(r#""watch":{w},"#),
        None => String::new(),
    };
    format!(
        r#"{{"t":"post","room":"{}","p1":"{}","p2":"{}","mode":"{}","delay":{},{}"watchers":{},"cap":{},"ticket":"{}"}}"#,
        f.room,
        json_escaped(f.p1.as_str()),
        json_escaped(f.p2.as_str()),
        mode_wire(f.mode),
        f.delay.min(WATCH_DELAY_MAX),
        watch,
        f.watchers.min(f.cap),
        f.cap.clamp(1, WATCH_CAP_MAX as u8),
        f.ticket,
    )
}

fn write_count(watchers: u8) -> String {
    format!(r#"{{"t":"count","watchers":{watchers}}}"#)
}

// ---------------- 共通: pingとpongの監視 ----------------

/// 接続がまだ生きているかをpingで調べる。[`PING_INTERVAL_MS`]ごとに送り、[`PONG_TIMEOUT_MS`]の間何も届かなければ切れたとみなす。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Pings {
    /// 次にpingを送る時刻。`None`なら送らない。
    pub next_ping_ms: Option<u64>,
    /// 返事の来ていない最初のpingを送った時刻。何か届いたら呼ぶ側が`None`に戻す。
    pub unanswered_ms: Option<u64>,
}

impl Pings {
    pub fn start(&mut self, now: Now) {
        self.next_ping_ms = Some(now.ms.saturating_add(PING_INTERVAL_MS));
    }

    pub fn stop(&mut self) {
        *self = Pings::default();
    }

    pub fn silence_deadline(&self) -> Option<u64> {
        self.unanswered_ms
            .map(|p| p.saturating_add(PONG_TIMEOUT_MS))
    }

    /// 返事が来ないまま`PONG_TIMEOUT_MS`たったかどうか。
    pub fn silent(&self, now: Now) -> bool {
        self.silence_deadline().is_some_and(|d| now.ms >= d)
    }

    /// 送る時刻になっていればpingのメッセージを返す。
    /// 次に送る時刻は今から数える。長く呼ばれなかった後に何通も続けて送らないため。
    pub fn due(&mut self, now: Now) -> Option<String> {
        let p = self.next_ping_ms?;
        if now.ms < p {
            return None;
        }
        self.next_ping_ms = Some(now.ms.saturating_add(PING_INTERVAL_MS));
        self.unanswered_ms.get_or_insert(now.ms);
        Some(PING_TEXT.to_owned())
    }
}

pub(crate) fn wake_min(a: &[Option<u64>]) -> Option<u64> {
    a.iter().copied().flatten().min()
}

pub(crate) fn close_failure(code: u16) -> Failure {
    match CloseCode::from_number(code) {
        Some(CloseCode::Expired) => Failure::Expired,
        Some(CloseCode::PeerLeft) => Failure::PeerLeft,
        Some(CloseCode::ListFull) => Failure::ListFull,
        _ => Failure::Unresponsive(Why::Closed(code)),
    }
}

pub(crate) fn error_failure(code: Option<CloseCode>) -> Failure {
    match code {
        Some(CloseCode::Expired) => Failure::Expired,
        Some(CloseCode::PeerLeft) => Failure::PeerLeft,
        Some(CloseCode::ListFull) => Failure::ListFull,
        other => Failure::Unresponsive(Why::ErrorMessage(other)),
    }
}

// ---------------- 載せる接続のステートマシン ----------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostEvent {
    /// 一覧に載った。
    Listed,
    /// 手順が終わった（一覧から消えた）。理由が`ListFull`なら件数の上限（全体か1 IPあたり）、`RoomFull`なら見る接続の数の上限。
    Failed(Failure),
}

/// 送るメッセージは`post`・`count`・ping。
pub type HostAction = Action<HostEvent>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostState {
    Connecting,
    /// `post`を送った後、`listed`を待っている。
    AwaitListed,
    Listed,
    Failed(Failure),
}

/// 載せる接続が最初に送る`post`。ランダム対戦の一覧（`q.…`）か、ルーム名ごとの一覧（`r.…`。`watch`が付く。[`crate::lobby`]）。
#[derive(Debug, Clone, Copy)]
enum PostBody {
    Random(Posting),
    Lobby(LobbyPosting),
}

impl PostBody {
    fn cap(&self) -> u8 {
        match self {
            PostBody::Random(p) => p.cap,
            PostBody::Lobby(p) => p.cap,
        }
    }

    fn write(&self, watchers: u8) -> String {
        match self {
            PostBody::Random(p) => write_post(p, watchers),
            PostBody::Lobby(p) => write_lobby_post(p, watchers),
        }
    }

    fn parse(&self, text: &str) -> Result<HostMsg, MsgError> {
        match self {
            PostBody::Random(_) => parse_host_message(text),
            PostBody::Lobby(_) => parse_lobby_host_message(text),
        }
    }
}

/// 載せる接続の手順。呼ぶ順:
/// 1. 接続する前に`new`
/// 2. 101が返れば`on_upgraded`（この中で`post`を送る）。ほかの状態が返れば`on_http_refused`
/// 3. 届いたメッセージを`on_text`へ渡す。観戦者の数が変わったら`set_watchers`を呼ぶ
/// 4. サーバーが閉じたら番号を`on_close`へ渡す。接続できないときと途中で切れたときは`on_transport_failed`
///
/// `next_wake`の時刻までに`poll`を呼ぶこと。pingと時間切れをここで処理する。
/// 載せている間は自分から閉じないので終わるのは失敗したときだけ。
#[derive(Debug, Clone)]
pub struct HostClient {
    state: HostState,
    posting: PostBody,
    /// 今の観戦者の数。
    watchers: u8,
    /// サーバーへ最後に送った観戦者の数（`post`か`count`）。
    sent: u8,
    deadline_ms: Option<u64>,
    pings: Pings,
}

impl HostClient {
    pub fn new(posting: Posting, watchers: u8) -> HostClient {
        HostClient::with_body(PostBody::Random(posting), watchers)
    }

    /// ルーム名ごとの一覧へ試合中の1件を載せる接続を作る。使い方は[`HostClient::new`]と同じで接続先のパス（[`crate::lobby::lobby_path`]）だけが違う。
    pub fn new_lobby(posting: LobbyPosting, watchers: u8) -> HostClient {
        HostClient::with_body(PostBody::Lobby(posting), watchers)
    }

    fn with_body(posting: PostBody, watchers: u8) -> HostClient {
        let watchers = watchers.min(posting.cap());
        HostClient {
            state: HostState::Connecting,
            posting,
            watchers,
            sent: watchers,
            deadline_ms: None,
            pings: Pings::default(),
        }
    }

    pub fn state(&self) -> HostState {
        self.state
    }

    /// 受ける1通の上限（バイト）。ルーム名ごとの一覧では載せる接続にも最初に一覧の全体が届くので大きくする。
    pub fn message_max(&self) -> usize {
        match self.posting {
            PostBody::Random(_) => MESSAGE_MAX_BYTES,
            PostBody::Lobby(_) => crate::lobby::LOBBY_LIST_MAX_BYTES,
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.state, HostState::Failed(_))
    }

    pub fn next_wake(&self) -> Option<u64> {
        wake_min(&[
            self.pings.next_ping_ms,
            self.deadline_ms,
            self.pings.silence_deadline(),
        ])
    }

    fn fail(&mut self, f: Failure) -> Vec<HostAction> {
        self.state = HostState::Failed(f);
        self.deadline_ms = None;
        self.pings.stop();
        vec![HostAction::Notify(HostEvent::Failed(f))]
    }

    pub fn on_upgraded(&mut self, now: Now) -> Vec<HostAction> {
        if self.state != HostState::Connecting {
            return Vec::new();
        }
        self.state = HostState::AwaitListed;
        self.deadline_ms = Some(now.ms.saturating_add(ROOM_GREETING_TIMEOUT_MS));
        self.pings.start(now);
        self.sent = self.watchers;
        vec![HostAction::Send(self.posting.write(self.watchers))]
    }

    pub fn on_http_refused(&mut self, status: u16, body: &str) -> Vec<HostAction> {
        if self.is_finished() {
            return Vec::new();
        }
        self.fail(classify_http(status, body))
    }

    pub fn on_transport_failed(&mut self) -> Vec<HostAction> {
        match self.state {
            HostState::Failed(_) => Vec::new(),
            HostState::Connecting => self.fail(Failure::Unresponsive(Why::NoAnswer)),
            _ => self.fail(Failure::Unresponsive(Why::Lost)),
        }
    }

    pub fn on_close(&mut self, code: u16) -> Vec<HostAction> {
        if self.is_finished() {
            return Vec::new();
        }
        self.fail(close_failure(code))
    }

    /// 観戦者の数を更新する。一覧に載っていて数が変わっていれば`count`を送る。載る前なら載った直後に送る。
    pub fn set_watchers(&mut self, n: u8) -> Vec<HostAction> {
        self.watchers = n.min(self.posting.cap());
        self.flush_count()
    }

    fn flush_count(&mut self) -> Vec<HostAction> {
        if self.state == HostState::Listed && self.watchers != self.sent {
            self.sent = self.watchers;
            return vec![HostAction::Send(write_count(self.watchers))];
        }
        Vec::new()
    }

    pub fn on_text(&mut self, _now: Now, text: &str) -> Vec<HostAction> {
        if self.is_finished() {
            return Vec::new();
        }
        self.pings.unanswered_ms = None;
        let msg = match self.posting.parse(text) {
            Ok(m) => m,
            Err(e) => return self.fail(Failure::Unresponsive(Why::BadMessage(e))),
        };
        match (self.state, msg) {
            (HostState::Connecting, _) => self.out_of_order(),
            (_, HostMsg::Pong | HostMsg::Ignored) => Vec::new(),
            (_, HostMsg::Error { code }) => self.fail(error_failure(code)),
            (HostState::AwaitListed, HostMsg::Listed) => {
                self.state = HostState::Listed;
                self.deadline_ms = None;
                let mut out = vec![HostAction::Notify(HostEvent::Listed)];
                out.extend(self.flush_count());
                out
            }
            _ => self.out_of_order(),
        }
    }

    fn out_of_order(&mut self) -> Vec<HostAction> {
        self.fail(Failure::Unresponsive(Why::BadMessage(MsgError::BadValue(
            "t",
        ))))
    }

    pub fn poll(&mut self, now: Now) -> Vec<HostAction> {
        if self.is_finished() || self.state == HostState::Connecting {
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
            Some(p) => vec![HostAction::Send(p)],
            None => Vec::new(),
        }
    }
}

// ---------------- 見る接続のステートマシン ----------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewEvent {
    /// 一覧の全体（接続した直後と変わるたびに届く）。
    List {
        rows: Vec<WatchRow>,
        skipped: usize,
    },
    Failed(Failure),
}

pub type ViewAction = Action<ViewEvent>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewState {
    Connecting,
    /// 101の後に最初の一覧を待っている。
    AwaitList,
    Viewing,
    Failed(Failure),
}

/// 見る接続の手順。使い方は[`HostClient`]と同じ。`post`も`count`も送らない。
/// 終わるのは閉じられたときと失敗したときだけ。
#[derive(Debug, Clone)]
pub struct ViewClient {
    state: ViewState,
    deadline_ms: Option<u64>,
    pings: Pings,
}

impl Default for ViewClient {
    fn default() -> Self {
        ViewClient::new()
    }
}

impl ViewClient {
    pub fn new() -> ViewClient {
        ViewClient {
            state: ViewState::Connecting,
            deadline_ms: None,
            pings: Pings::default(),
        }
    }

    pub fn state(&self) -> ViewState {
        self.state
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.state, ViewState::Failed(_))
    }

    pub fn next_wake(&self) -> Option<u64> {
        wake_min(&[
            self.pings.next_ping_ms,
            self.deadline_ms,
            self.pings.silence_deadline(),
        ])
    }

    fn fail(&mut self, f: Failure) -> Vec<ViewAction> {
        self.state = ViewState::Failed(f);
        self.deadline_ms = None;
        self.pings.stop();
        vec![ViewAction::Notify(ViewEvent::Failed(f))]
    }

    pub fn on_upgraded(&mut self, now: Now) -> Vec<ViewAction> {
        if self.state != ViewState::Connecting {
            return Vec::new();
        }
        self.state = ViewState::AwaitList;
        self.deadline_ms = Some(now.ms.saturating_add(ROOM_GREETING_TIMEOUT_MS));
        self.pings.start(now);
        Vec::new()
    }

    pub fn on_http_refused(&mut self, status: u16, body: &str) -> Vec<ViewAction> {
        if self.is_finished() {
            return Vec::new();
        }
        self.fail(classify_http(status, body))
    }

    pub fn on_transport_failed(&mut self) -> Vec<ViewAction> {
        match self.state {
            ViewState::Failed(_) => Vec::new(),
            ViewState::Connecting => self.fail(Failure::Unresponsive(Why::NoAnswer)),
            _ => self.fail(Failure::Unresponsive(Why::Lost)),
        }
    }

    pub fn on_close(&mut self, code: u16) -> Vec<ViewAction> {
        if self.is_finished() {
            return Vec::new();
        }
        self.fail(close_failure(code))
    }

    pub fn on_text(&mut self, _now: Now, text: &str) -> Vec<ViewAction> {
        if self.is_finished() {
            return Vec::new();
        }
        self.pings.unanswered_ms = None;
        let msg = match parse_view_message(text) {
            Ok(m) => m,
            Err(e) => return self.fail(Failure::Unresponsive(Why::BadMessage(e))),
        };
        match (self.state, msg) {
            (ViewState::Connecting, _) => self.fail(Failure::Unresponsive(Why::BadMessage(
                MsgError::BadValue("t"),
            ))),
            (_, ViewMsg::Pong) => Vec::new(),
            (_, ViewMsg::Error { code }) => self.fail(error_failure(code)),
            (_, ViewMsg::List { rows, skipped }) => {
                self.state = ViewState::Viewing;
                self.deadline_ms = None;
                vec![ViewAction::Notify(ViewEvent::List { rows, skipped })]
            }
        }
    }

    pub fn poll(&mut self, now: Now) -> Vec<ViewAction> {
        if self.is_finished() || self.state == ViewState::Connecting {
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
            Some(p) => vec![ViewAction::Send(p)],
            None => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests;
