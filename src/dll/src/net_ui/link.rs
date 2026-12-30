//! ゲームのスレッドとほかのスレッド（監視スレッドなど）の間の受け渡し（`UiLink`）。
//! - 指示（メニューで決定したこと）: ゲームのスレッドがリングバッファへ積み、監視スレッドが順に取る
//! - 設定の値（同期方式・ディレイ・サイド・名前）: 順番は関係ないので最後の値だけを置く
//! - 監視スレッドの状態と、一覧の接続のスレッドが受け取った一覧: ゲームのスレッドが読む
//!
//! ゲームのスレッドから呼ぶ関数は確保もロック待ちもしない。
//! 複数のワードになる値は`SeqBox`で渡す。書いている途中に読んだら読み手がそれを見分けて捨てる。

use core::sync::atomic::{AtomicU32, Ordering};

use higanr_core::delay_pick::DelayChoice;
use higanr_core::lobby::{
    LOBBY_ROOM_WORDS, LOBBY_ROW_WORDS, LOBBY_ROWS_MAX, LobbyRoom, LobbyRow, LobbySnapshot,
};
use higanr_core::mode_pick::{MAX_PICK_DELAY, Pick};
use higanr_core::net_menu::{Cmd, NOTE_WORDS, Note};
use higanr_core::player_name::{NAME_BUF_WORDS, NameBuf};
use higanr_core::room_input::{ROOM_BUF_WORDS, RoomBuf};
use higanr_core::watch_list::{
    ListStatus, WATCH_ROW_WORDS, WATCH_ROWS_MAX, WatchRow, WatchSnapshot,
};
use higanr_core::wire::SeatWish;

use crate::seq_box::{Read, SeqBox, load_words, store_words};

// ---- 監視スレッドとのインターフェース ----

/// 監視スレッドへの指示の種類。設定の値（`Cmd::Shape`など）は指示にせず`UiLink`のほかのフィールドで渡す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Create,
    Paste,
    Cancel,
    /// ルームサーバーのルームで待つ。ルーム名は`UiLink::room_name`。
    Room,
    /// 観戦する。ルーム名・一覧の行・観戦コードのどれで観戦するかは`UiLink`の`spectate_name`・`spectate_pick`・`spectate_by_code`で決まる。
    Spectate,
    /// 観戦の待ちをやめる。対戦の待ちをやめる`Cancel`とは別にして受け取る側が取り違えないようにする。
    SpectateCancel,
    /// ランダムマッチの待ち列に入る。ルーム名はサーバーが割り当てるので渡さない。
    Random,
    /// 観戦コードをクリップボードへコピーする（接続している間のCtrl+C）。
    SpectateCopy,
    /// ルーム名ごとの一覧に載せて待つ。打ったルーム名は`UiLink::room_name`。
    LobbyCreate,
    /// 一覧で選んだ相手の2人用のルームへguestとして入る。割り当てられたルーム名は`UiLink::lobby_pick`、打ったルーム名は`UiLink::room_name`。
    LobbyJoin,
}

impl Order {
    /// 全部の指示。宣言の順に並べる（`from_code`が位置で引く）。
    const ALL: [Order; 10] = [
        Order::Create,
        Order::Paste,
        Order::Cancel,
        Order::Room,
        Order::Spectate,
        Order::SpectateCancel,
        Order::Random,
        Order::SpectateCopy,
        Order::LobbyCreate,
        Order::LobbyJoin,
    ];

    /// リングバッファに入れる値。宣言の順に1から。0 = 指示なし。
    fn code(self) -> u32 {
        self as u32 + 1
    }

    fn from_code(c: u32) -> Option<Order> {
        let i = c.checked_sub(1)?;
        Self::ALL.get(i as usize).copied()
    }
}

/// ルーム名ごとの一覧の接続を開け閉めする処理。`Some((ルーム名, 世代))`で開き、`None`で閉じる。
/// 戻り値: 開けたかどうか。falseなら`NetUi`がメニューに「取得できなかった」と出す。
pub type LobbyFeedFn = fn(Option<(RoomBuf, u32)>) -> bool;

/// 指示のリングバッファの長さ（2の冪）。人の操作は1 tickに1つ以下で監視スレッドは数十msごとに取るのであふれない。あふれたら新しい指示を捨てる。
const ORDER_RING: usize = 8;

/// ゲームのスレッドとほかのスレッドの間の受け渡し。どの値も同時に書くのは1つのスレッドだけ（一覧の2つを除く）。
pub struct UiLink {
    /// 指示のリングバッファ。`head`は書いた数、`tail`は取った数。
    /// 書き手（ゲームのスレッド）は中身を書いてから`head`を`Release`で進め、読み手（監視スレッド）は`head`を`Acquire`で読んでから中身を読む。
    orders: [AtomicU32; ORDER_RING],
    head: AtomicU32,
    tail: AtomicU32,
    /// メニューで変えた同期方式。0 = 変えていない、1以上 = `pick_code`の番号 + 1。
    shape: AtomicU32,
    /// メニューで変えたディレイ。0 = 変えていない、1以上 = `DelayChoice::raw`の値 + 1（autoは`AUTO` = 9）。
    delay: AtomicU32,
    /// メニューで変えたサイドの希望。0 = 変えていない、1以上 = `seat_code`の番号 + 1。
    seat: AtomicU32,
    note: NoteBox,
    // 下の名前や行は指示を積む前に書く。指示を受け取った側が読むときには書き終わっている。
    /// 対戦で決定したルーム名（`Order::Room`・`LobbyCreate`・`LobbyJoin`）。
    room_name: RoomNameBox,
    /// 観戦で決定したルーム名（`Order::Spectate`）。対戦のルーム名と入れ違わないよう分ける。
    spectate_name: RoomNameBox,
    /// メニューで決定したプレイヤー名。決定していなければ空でネットワークを開くスレッドはiniの名前を使う。
    /// 読むのはネットワークを開くスレッドと監視スレッド。
    player_name: PlayerNameBox,
    /// 観戦の「ランダムマッチ」の一覧。一覧の接続のスレッド（`watch_feed`）が書き、ゲームのスレッドが読む。
    watch_list: WatchListBox,
    /// 観戦の一覧の接続の世代。接続を開け閉めするたびに進める。止めた古いスレッドが新しい一覧のバッファへ書かないようにする。
    watch_gen: AtomicU32,
    /// 観戦の一覧から選んだ行（`Cmd::SpectateListed`）。観戦者のネットワークを開く処理が読む。空なら`spectate_name`を使う。
    /// ルーム名か観戦コードで観戦を決定したら空にする。前に選んだ行が優先されてしまうため。
    spectate_pick: WatchRowBox,
    /// 観戦コードで観戦するかどうか。1 = 観戦コード、0 = ルーム名か一覧の行。
    spectate_by_code: AtomicU32,
    /// ルーム名ごとの一覧とその接続の世代。書き手は一覧の接続のスレッド（`lobby_feed`）。使い方は`watch_list`・`watch_gen`と同じ。
    pub(super) lobby_list: LobbyListBox,
    lobby_gen: AtomicU32,
    /// ルーム名ごとの一覧で選んだ相手に割り当てられたルーム名（`Order::LobbyJoin`）。
    lobby_pick: LobbyRoomBox,
    /// 自分が一覧に載せて待っているルーム。監視スレッドが書き、ゲームのスレッドが読む。待っていなければ空。
    own_lobby: LobbyRoomBox,
}

impl Default for UiLink {
    fn default() -> Self {
        UiLink::new()
    }
}

/// `Pick`の番号。0〜`MAX_PICK_DELAY`（8）= rollbackでディレイがその数、9 = delay方式。
fn pick_code(p: Pick) -> u32 {
    match p {
        Pick::Rollback(d) => u32::from(d.min(MAX_PICK_DELAY)),
        Pick::Delay => u32::from(MAX_PICK_DELAY) + 1,
    }
}

/// `SeatWish`の番号。0 = 1P、1 = 2P、2 = おまかせ。
fn seat_code(w: SeatWish) -> u32 {
    match w {
        SeatWish::P1 => 0,
        SeatWish::P2 => 1,
        SeatWish::Any => 2,
    }
}

fn seat_of(c: u32) -> Option<SeatWish> {
    match c {
        0 => Some(SeatWish::P1),
        1 => Some(SeatWish::P2),
        2 => Some(SeatWish::Any),
        _ => None,
    }
}

fn pick_of(c: u32) -> Option<Pick> {
    let max = u32::from(MAX_PICK_DELAY);
    if c <= max {
        Some(Pick::Rollback(c as u8))
    } else if c == max + 1 {
        Some(Pick::Delay)
    } else {
        None
    }
}

impl UiLink {
    pub fn new() -> UiLink {
        UiLink {
            orders: [const { AtomicU32::new(0) }; ORDER_RING],
            head: AtomicU32::new(0),
            tail: AtomicU32::new(0),
            shape: AtomicU32::new(0),
            delay: AtomicU32::new(0),
            seat: AtomicU32::new(0),
            note: NoteBox::new(),
            room_name: RoomNameBox::new(),
            spectate_name: RoomNameBox::new(),
            player_name: PlayerNameBox::new(),
            watch_list: WatchListBox::default(),
            watch_gen: AtomicU32::new(0),
            spectate_pick: WatchRowBox::new(),
            spectate_by_code: AtomicU32::new(0),
            lobby_list: LobbyListBox::default(),
            lobby_gen: AtomicU32::new(0),
            lobby_pick: LobbyRoomBox::new(),
            own_lobby: LobbyRoomBox::new(),
        }
    }

    pub fn send(&self, c: Cmd) {
        match c {
            // 名前は指示の順番と関係がない。次にネットワークを開くときか接続コードを作るときに読む。
            Cmd::Name(n) => self.player_name.store(n.to_words()),
            // iniへ書くのは`NetUi`の`room_saver`。監視スレッドは最初の接続まで存在しないので渡さない。
            Cmd::RoomSet(_) => {}
            Cmd::Shape(p, d) => {
                // ディレイを先に書く。監視スレッドは同期方式を読んだ後にディレイを読むので同期方式だけ新しくてディレイが古い組み合わせにならない。
                self.delay.store(1 + u32::from(d.raw()), Ordering::Release);
                self.shape.store(1 + pick_code(p), Ordering::Release);
            }
            // 監視スレッドがセッションの設定を登録するときに読む。
            Cmd::Seat(w) => self.seat.store(1 + seat_code(w), Ordering::Release),
            // 監視スレッドには関係しない。iniへ書くのは`NetUi`の`lang_saver`。
            Cmd::Lang(_) => {}
            // LANの申し込みの間は監視スレッドがまだない。ゲームのスレッドが`UiOut::lan`で頼み、LANのスレッドが取りやめの指示をリングバッファから読む。
            Cmd::LanHost | Cmd::LanClient(_) | Cmd::LanWatch(_) => {}
            Cmd::Create => self.push(Order::Create),
            Cmd::Paste => self.push(Order::Paste),
            Cmd::Cancel => self.push(Order::Cancel),
            Cmd::Random => self.push(Order::Random),
            Cmd::Room(name) => {
                self.room_name.store(name.to_words());
                self.push(Order::Room);
            }
            Cmd::LobbyCreate(name) => {
                self.room_name.store(name.to_words());
                self.push(Order::LobbyCreate);
            }
            Cmd::LobbyJoin(name, room) => {
                self.room_name.store(name.to_words());
                self.lobby_pick.store(room.to_words());
                self.push(Order::LobbyJoin);
            }
            Cmd::Spectate(name) => {
                self.spectate_name.store(name.to_words());
                self.spectate_pick.store([0; WATCH_ROW_WORDS]);
                self.spectate_by_code.store(0, Ordering::Release);
                self.push(Order::Spectate);
            }
            Cmd::SpectateListed(row) => {
                self.spectate_pick.store(row.to_words());
                self.spectate_by_code.store(0, Ordering::Release);
                self.push(Order::Spectate);
            }
            Cmd::SpectateCode => {
                self.spectate_pick.store([0; WATCH_ROW_WORDS]);
                self.spectate_by_code.store(1, Ordering::Release);
                self.push(Order::Spectate);
            }
            Cmd::SpectateCancel => self.push(Order::SpectateCancel),
            Cmd::CopySpectateCode => self.push(Order::SpectateCopy),
        }
    }

    /// 監視スレッド用。最後に決定したルーム名。まだ決定していないか4回読んでも書きかけなら`None`。
    pub fn room_name(&self) -> Option<RoomBuf> {
        read_again(&self.room_name).map(|w| RoomBuf::from_words(&w))
    }

    /// メニューで最後に決定したプレイヤー名。まだ決定していなければ`None`。ネットワークを開くスレッドと監視スレッドが次に名乗る名前を決めるときに読む。
    pub fn player_name(&self) -> Option<NameBuf> {
        read_again(&self.player_name).map(|w| NameBuf::from_words(&w))
    }

    /// 観戦で最後に決定したルーム名。観戦者のネットワークを開く処理（`script_win::open_watch_net`）が読む。
    pub fn spectate_name(&self) -> Option<RoomBuf> {
        read_again(&self.spectate_name).map(|w| RoomBuf::from_words(&w))
    }

    /// 最後に決定した観戦が観戦コードによるものかどうか。trueならクリップボードの観戦コードでホストへ直接接続する。観戦者のネットワークを開く処理が読む。
    pub fn spectate_by_code(&self) -> bool {
        self.spectate_by_code.load(Ordering::Acquire) != 0
    }

    /// 観戦の一覧から選んだ行。選んでいなければ`None`。そのときは`spectate_name`を使う。観戦者のネットワークを開く処理が読む。
    pub fn spectate_pick(&self) -> Option<WatchRow> {
        read_again(&self.spectate_pick).and_then(|w| WatchRow::from_words(&w))
    }

    /// 一覧の接続のスレッド用。観戦の「ランダムマッチ」の一覧を書く。`generation`が今の世代でなければ書かない。戻り値: 書いたかどうか。
    /// 止めた古いスレッドが書いていると待つことがあるのでゲームのスレッドからは呼ばない。
    pub fn publish_watch_list_of(
        &self,
        generation: u32,
        status: ListStatus,
        rows: &[WatchRow],
    ) -> bool {
        self.watch_list
            .publish(generation, &self.watch_gen, status, rows)
    }

    /// 検査用。今の世代で書く。
    #[cfg(test)]
    pub fn publish_watch_list(&self, status: ListStatus, rows: &[WatchRow]) {
        self.publish_watch_list_of(self.watch_generation(), status, rows);
    }

    /// 観戦の一覧の接続の世代を進める。接続を開くときと止めるときに呼ぶ。戻り値は進めた後の値。
    pub fn next_watch_generation(&self) -> u32 {
        self.watch_gen
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    pub fn watch_generation(&self) -> u32 {
        self.watch_gen.load(Ordering::Acquire)
    }

    /// 観戦の一覧のバージョン。書くたびに進む。ゲームのスレッドは一覧の画面に入ったときの値を覚え、それより新しい一覧だけを読む。
    pub fn watch_list_version(&self) -> u32 {
        self.watch_list.version()
    }

    /// ゲームのスレッド用。`seen`より新しい一覧があれば`scratch`へ読み、`seen`を進める。
    /// 戻り値: 読めたかどうか。falseなら`scratch`は使わない（新しい一覧がないか書きかけ）。
    pub fn read_watch_list(&self, scratch: &mut WatchSnapshot, seen: &mut u32) -> bool {
        self.watch_list
            .read_newer(scratch, seen, self.watch_generation())
    }

    /// 監視スレッド用。`Order::LobbyJoin`で入るルームの割り当てられたルーム名。
    pub fn lobby_pick(&self) -> Option<LobbyRoom> {
        read_again(&self.lobby_pick).and_then(|w| LobbyRoom::from_words(&w))
    }

    /// 監視スレッド用。自分が一覧に載せて待っているルームを書く。待ちが終わったら`None`を渡す。
    pub fn set_own_lobby(&self, room: Option<&LobbyRoom>) {
        self.own_lobby
            .store(room.map_or([0; LOBBY_ROOM_WORDS], LobbyRoom::to_words));
    }

    /// ゲームのスレッド用。自分が一覧に載せて待っているルーム。待っていないか4回読んでも書きかけなら`None`。確保しない。
    pub fn own_lobby(&self) -> Option<LobbyRoom> {
        read_again(&self.own_lobby).and_then(|w| LobbyRoom::from_words(&w))
    }

    /// `publish_watch_list_of`と同じ。書くのはルーム名ごとの一覧。ゲームのスレッドからは呼ばない。
    pub fn publish_lobby_list(
        &self,
        generation: u32,
        status: ListStatus,
        rows: &[LobbyRow],
    ) -> bool {
        self.lobby_list
            .publish(generation, &self.lobby_gen, status, rows)
    }

    /// ゲームのスレッド用。ルーム名ごとの一覧の接続の世代を進める。接続を開け閉めするたびに呼ぶ。戻り値は進めた後の値。
    pub fn next_lobby_generation(&self) -> u32 {
        self.lobby_gen
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    #[cfg(test)]
    pub fn lobby_generation(&self) -> u32 {
        self.lobby_gen.load(Ordering::Acquire)
    }

    pub fn lobby_list_version(&self) -> u32 {
        self.lobby_list.version()
    }

    /// ゲームのスレッド用。`read_watch_list`と同じ。読むのはルーム名ごとの一覧で`generation`の世代で書かれたものだけ。
    pub fn read_lobby_list(
        &self,
        scratch: &mut LobbySnapshot,
        seen: &mut u32,
        generation: u32,
    ) -> bool {
        self.lobby_list.read_newer(scratch, seen, generation)
    }

    fn push(&self, o: Order) {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) as usize >= ORDER_RING {
            return;
        }
        if let Some(slot) = self.orders.get(head as usize % ORDER_RING) {
            slot.store(o.code(), Ordering::Relaxed);
        }
        self.head.store(head.wrapping_add(1), Ordering::Release);
    }

    pub fn take_order(&self) -> Option<Order> {
        let tail = self.tail.load(Ordering::Relaxed);
        if tail == self.head.load(Ordering::Acquire) {
            return None;
        }
        let code = self
            .orders
            .get(tail as usize % ORDER_RING)
            .map_or(0, |s| s.load(Ordering::Relaxed));
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Order::from_code(code)
    }

    pub fn shape(&self) -> Option<Pick> {
        match self.shape.load(Ordering::Acquire) {
            0 => None,
            c => pick_of(c - 1),
        }
    }

    /// 監視スレッド用。メニューで変えたディレイ。変えていなければ`None`。接続の始まりにホストがCtrl+数字の押下と同じように扱う。
    pub fn start_delay(&self) -> Option<DelayChoice> {
        match self.delay.load(Ordering::Acquire) {
            0 => None,
            c => u8::try_from(c - 1).ok().and_then(DelayChoice::from_raw),
        }
    }

    pub fn seat(&self) -> Option<SeatWish> {
        match self.seat.load(Ordering::Acquire) {
            0 => None,
            c => seat_of(c - 1),
        }
    }

    pub fn publish(&self, n: &Note) {
        self.note.store(n.to_words());
    }

    /// ゲームのスレッド用。これまでに送った指示の数。後始末でどこまでの指示を捨てるかの目印にする（`reset_for_next_watcher`・`drop_orders_before`）。
    pub fn order_mark(&self) -> u32 {
        self.head.load(Ordering::Acquire)
    }

    /// 対戦のネットワークの後始末。前の監視スレッドが取らなかった指示を捨て、状態を空にする。
    /// `mark`（`order_mark`）より後の指示は残す。後始末の間に人が選んだ「作る」などは次の監視スレッドが取る。
    /// 呼んでよいのはワーカースレッドだけ。前の監視スレッドが終わるのを待った後で次の監視スレッドを開始する前に呼ぶ。
    pub fn reset_for_next_watcher(&self, mark: u32) {
        let tail = self.tail.load(Ordering::Relaxed);
        // `mark`までの指示がもう取られていれば動かさない。そのときは差が大きな数になる。残っている指示は最大でもリングバッファの長さなので区別できる。
        if mark.wrapping_sub(tail) as usize <= ORDER_RING {
            self.tail.store(mark, Ordering::Release);
        }
        let seq = self.note().map_or(0, |n| n.seq);
        self.publish(&Note {
            seq: seq.wrapping_add(1),
            ..Note::default()
        });
    }

    /// 観戦者のネットワークの後始末。`mark`より前の指示を捨てる。状態は消さない。観戦が終わった理由を左上に残すため。
    /// 観戦の指示は`UiOut::spectate_open`で渡るのでリングバッファからは誰も取らない。捨てないとたまって新しい指示が入らなくなる。
    /// 監視スレッドがない間にワーカースレッドから呼ぶ。
    pub fn drop_orders_before(&self, mark: u32) {
        let tail = self.tail.load(Ordering::Relaxed);
        if mark.wrapping_sub(tail) as usize <= ORDER_RING {
            self.tail.store(mark, Ordering::Release);
        }
    }

    /// ゲームのスレッド用。監視スレッドの最新の状態。まだ書かれていないか書きかけなら`None`。呼び手は前の値を使い続ける。
    pub fn note(&self) -> Option<Note> {
        self.note.read().flatten().map(|w| Note::from_words(&w))
    }
}

/// 書きかけなら読み直す。4回読んでも書きかけかまだ書かれていなければ`None`。
fn read_again<const N: usize>(b: &SeqBox<N>) -> Option<[u32; N]> {
    (0..4).find_map(|_| b.read()).flatten()
}

// どのバッファも書き手は同時に1つのスレッドだけ（一覧の2つを除く）。

/// 監視スレッドの状態。
pub type NoteBox = SeqBox<NOTE_WORDS>;
/// ルーム名。ルーム名は本ログに書かない。
pub type RoomNameBox = SeqBox<ROOM_BUF_WORDS>;
pub type PlayerNameBox = SeqBox<NAME_BUF_WORDS>;
/// 観戦の一覧から選んだ行。全部0なら空（行として読めない値なので区別できる）。
pub type WatchRowBox = SeqBox<WATCH_ROW_WORDS>;
/// 割り当てられたルーム名。全部0なら空（ルーム名として読めない値なので区別できる）。
pub type LobbyRoomBox = SeqBox<LOBBY_ROOM_WORDS>;

/// 一覧の状態と件数を1ワードに詰める。下位8 bitが状態（0 = 取得中、1 = 届いた、2 = 取得できなかった）、その上が件数。
fn list_meta(status: ListStatus, n: usize) -> u32 {
    let st = match status {
        ListStatus::Loading => 0,
        ListStatus::Ready => 1,
        ListStatus::Failed => 2,
    };
    st | ((n as u32) << 8)
}

/// `list_meta`の逆。
fn list_meta_read(meta: u32) -> (ListStatus, usize) {
    let status = match meta & 0xFF {
        1 => ListStatus::Ready,
        2 => ListStatus::Failed,
        _ => ListStatus::Loading,
    };
    (status, (meta >> 8) as usize)
}

/// 一覧の行を前から書く。前の一覧の残りは消さない。読む側は件数で切る。
fn store_rows<const M: usize>(body: &[AtomicU32], rows: impl Iterator<Item = [u32; M]>) {
    for (d, row) in body.as_chunks::<M>().0.iter().zip(rows) {
        store_words(d, &row);
    }
}

/// 一覧の行を前から`n`個`push`へ渡す。戻り値: 全部を`push`が受け取ったかどうか。falseなら書いている途中のワードを読んだ。
fn load_rows<const M: usize>(
    body: &[AtomicU32],
    n: usize,
    mut push: impl FnMut(&[u32; M]) -> bool,
) -> bool {
    let mut ok = true;
    for row in body.as_chunks::<M>().0.iter().take(n) {
        ok &= push(&load_words(row));
    }
    ok
}

/// 一覧を読んだ結果。
/// - `OtherGeneration`: 違う世代で書かれた一覧だった
/// - `Broken`: 読めない行があった
/// - `List`: 読めた
enum ListRead {
    OtherGeneration,
    Broken,
    List(ListStatus),
}

/// 一覧のバッファの型を作るマクロ。
/// ワード0 = 書いた世代、ワード1 = 状態と件数（`list_meta`）、ワード2から = 行。
macro_rules! list_box {
    ($(#[$doc:meta])* $name:ident, $snapshot:ty, $row:ty, $rows_max:ident, $row_words:ident) => {
        $(#[$doc])*
        #[derive(Default)]
        pub struct $name(SeqBox<{ 2 + $rows_max * $row_words }>);

        impl $name {
            pub fn version(&self) -> u32 {
                self.0.version()
            }

            /// 一覧を書く。`generation`が`current`（今の世代）と違えば書かない。戻り値: 書いたかどうか。
            /// 止めた古いスレッドと新しいスレッドが同時に書くことがあるので`SeqBox::write_if`で書く権利を取ってから世代を見る。先に見ると見た後に世代が進んで古い一覧を書くことがある。
            pub fn publish(
                &self,
                generation: u32,
                current: &AtomicU32,
                status: ListStatus,
                rows: &[$row],
            ) -> bool {
                let n = rows.len().min($rows_max);
                self.0.write_if(
                    || current.load(Ordering::Acquire) == generation,
                    |[g, meta, body @ ..]| {
                        g.store(generation, Ordering::Relaxed);
                        meta.store(list_meta(status, n), Ordering::Relaxed);
                        store_rows(body, rows.iter().take(n).map(<$row>::to_words));
                    },
                )
            }

            /// `seen`より新しい一覧を`out`へ読み、`seen`を進める。戻り値: 読めたかどうか。falseなら`out`は捨てる。
            /// 読んでいる間に書き手が動いたら`seen`を進めずにfalseを返す。違う世代の一覧なら`seen`だけ進める。同じ一覧を読み直さないため。
            pub fn read_newer(&self, out: &mut $snapshot, seen: &mut u32, generation: u32) -> bool {
                let got = self.0.read_with(*seen, |[g, meta, body @ ..]| {
                    if g.load(Ordering::Relaxed) != generation {
                        return ListRead::OtherGeneration;
                    }
                    let (status, n) = list_meta_read(meta.load(Ordering::Relaxed));
                    out.clear();
                    let whole = load_rows(body, n, |w| {
                        <$row>::from_words(w).is_some_and(|r| out.push(r))
                    });
                    if whole {
                        ListRead::List(status)
                    } else {
                        ListRead::Broken
                    }
                });
                match got {
                    Read::New(version, ListRead::List(status)) => {
                        out.status = status;
                        *seen = version;
                        true
                    }
                    Read::New(version, ListRead::OtherGeneration) => {
                        *seen = version;
                        false
                    }
                    _ => false,
                }
            }
        }
    };
}

list_box!(
    /// 観戦の「ランダムマッチ」の一覧。
    WatchListBox,
    WatchSnapshot,
    WatchRow,
    WATCH_ROWS_MAX,
    WATCH_ROW_WORDS
);

list_box!(
    /// ルーム名ごとの一覧。
    LobbyListBox,
    LobbySnapshot,
    LobbyRow,
    LOBBY_ROWS_MAX,
    LOBBY_ROW_WORDS
);

#[cfg(test)]
mod tests;
