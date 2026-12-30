//! 監視のスレッドからメニューへ渡す状態`Note`と画面の1行をためる`LineBuf`。
//!
//! `Note`は文でなく「イベントの種類（`Event`）・続いている状態（`CodeState`）・数」で渡す。文はメニューが`texts.rs`の固定の表から選ぶ。
//! こうすると文字の表（`overlay::ui_glyphs`）にない文字が画面に出ない。
//! 例外は相手の名前とルーム名。表にない文字は書き手（監視のスレッド）が`sanitize_name`と`sanitize_room`で`?`に直してから渡す。

use super::{
    T_SPECTATE_CODE_COPIED, T_SPECTATE_CODE_COPY_FAILED, T_SPECTATE_CODE_HINT,
    T_SPECTATE_CODE_HOST_ONLY, T_SPECTATE_CODE_PEER_OFF, T_SPECTATE_PEER_OFF,
};
use crate::lang::Lang;
use crate::ui_layout::RowStyle;
use crate::vpn_net::VpnTool;

/// `LineBuf`の大きさ（バイト）。全角（3バイト）なら53文字、半角なら160文字。画面の幅は640画素（全角45文字）なので1行は収まる。
pub const LINE_BYTES: usize = 160;

/// 画面の1行（UTF-8）。ゲームのスレッドで使うので確保もパニックもしない。入りきらない分は文字の境界で切り捨てる。
#[derive(Clone, Copy)]
pub struct LineBuf {
    buf: [u8; LINE_BYTES],
    len: usize,
}

impl Default for LineBuf {
    fn default() -> Self {
        LineBuf::new()
    }
}

impl core::fmt::Debug for LineBuf {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:?}", self.as_str())
    }
}

impl PartialEq for LineBuf {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for LineBuf {}

impl LineBuf {
    pub const fn new() -> LineBuf {
        LineBuf {
            buf: [0; LINE_BYTES],
            len: 0,
        }
    }

    pub fn clear(&mut self) -> &mut Self {
        self.len = 0;
        self
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_str(&self) -> &str {
        // 書き込むのは`push_char`だけ。文字の単位で足すので常に正しいUTF-8。
        core::str::from_utf8(self.buf.get(..self.len).unwrap_or(&[])).unwrap_or("")
    }

    pub fn push_char(&mut self, c: char) -> &mut Self {
        let n = c.len_utf8();
        if let Some(dst) = self.buf.get_mut(self.len..self.len + n) {
            c.encode_utf8(dst);
            self.len += n;
        }
        self
    }

    pub fn push_str(&mut self, s: &str) -> &mut Self {
        for c in s.chars() {
            let n = c.len_utf8();
            if self.len + n > LINE_BYTES {
                break;
            }
            self.push_char(c);
        }
        self
    }

    pub fn push_u32(&mut self, mut v: u32) -> &mut Self {
        let mut digits = [0u8; 10];
        let mut n = 0;
        loop {
            if let Some(d) = digits.get_mut(n) {
                *d = b'0' + (v % 10) as u8;
            }
            n += 1;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        while n > 0 {
            n -= 1;
            self.push_char(digits.get(n).copied().map_or('0', char::from));
        }
        self
    }

    /// 秒数を「分:秒」で足す（例: 0:42）。
    pub fn push_clock(&mut self, secs: u64) -> &mut Self {
        let m = u32::try_from(secs / 60).unwrap_or(u32::MAX);
        let s = (secs % 60) as u32;
        self.push_u32(m).push_char(':');
        if s < 10 {
            self.push_char('0');
        }
        self.push_u32(s)
    }

    /// ASCIIのバイト列（接続コードの先頭と末尾）を足す。表示できないバイトは`?`にする。
    pub fn push_ascii(&mut self, bytes: &[u8]) -> &mut Self {
        for &b in bytes {
            self.push_char(if (0x20..0x7F).contains(&b) {
                char::from(b)
            } else {
                '?'
            });
        }
        self
    }
}

/// 相手の名前を画面に出す文字数。
pub const NAME_UNITS: usize = 12;

/// 相手の名前（接続コードの`name`。UTF-8で0〜32バイト）を画面に出せる形にする。監視のスレッドが呼ぶ。
/// 次の文字は`?`にする: 文字の表にない（`in_table`がfalse）・UTF-16で2単位になる・制御文字。
/// 戻り値はUTF-16の`NAME_UNITS`文字まで。0の位置で終わる。
pub fn sanitize_name(raw: &[u8], in_table: impl Fn(char) -> bool) -> [u16; NAME_UNITS] {
    let mut out = [0u16; NAME_UNITS];
    let text = String::from_utf8_lossy(raw);
    for (slot, c) in out.iter_mut().zip(text.chars()) {
        let ok = c.len_utf16() == 1 && !c.is_control() && in_table(c);
        let shown = if ok { c } else { '?' };
        *slot = shown as u32 as u16;
    }
    out
}

pub(super) fn push_name(line: &mut LineBuf, name: &[u16; NAME_UNITS]) {
    push_units(line, name);
}

/// 接続の待ちがどこまで進んだか。メニューの項目と状況の行を決める。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CodeState {
    /// 何も待っていない。
    #[default]
    Idle,
    /// 始める側: 自分のコードを作り、相手の返答コードを待っている。
    Offered,
    /// 返答する側: 返答コードをクリップボードへコピーした。利用者がそれを相手に送り、相手が読むと接続する。
    Replied,
    /// 始める側: 相手の返答コードを読み、接続している途中。
    Linking,
    /// ルームサーバーへ接続している途中。
    RoomJoining,
    /// ルームに入って相手を待っている（期限は`Note::until`）。
    RoomWaiting,
    /// ルームで相手のコードを受け取り、接続している途中。始める側も返答する側もこの状態。
    RoomLinking,
    /// 観戦者: 観戦用のルームに入る途中。入った後に観戦用のコードを待つ間も含む。
    SpectateJoining,
    /// 観戦者: 観戦用のルームに配信する側（対戦する側）が来るのを待っている。30分で諦める。
    SpectateWaiting,
    /// 観戦者: 配信する側へ接続している途中。
    SpectateLinking,
    /// 観戦の待ちが終わった（やめた・失敗した・観戦し終えた）が、観戦者のセッションのままになっている。メニューには観戦の項目だけを出す。
    /// セッションを対戦のものへ戻せたときは`Idle`にする。どちらにするかは観戦者のセッションを設定する側が決める。
    SpectateIdle,
    /// LANのホスト: 参加者を待っている。自分のアドレスとポートは`Note::lan_*`。
    LanWaiting,
    /// LAN: 参加か観戦の申し込みから接続が成立するまで。ホスト・クライアント・観戦者に共通。
    LanLinking,
}

impl CodeState {
    /// 番号の順（宣言の順と同じ）。
    const ALL: [CodeState; 13] = [
        CodeState::Idle,
        CodeState::Offered,
        CodeState::Replied,
        CodeState::Linking,
        CodeState::RoomJoining,
        CodeState::RoomWaiting,
        CodeState::RoomLinking,
        CodeState::SpectateJoining,
        CodeState::SpectateWaiting,
        CodeState::SpectateLinking,
        CodeState::SpectateIdle,
        CodeState::LanWaiting,
        CodeState::LanLinking,
    ];

    pub fn code(self) -> u32 {
        self as u32
    }

    pub fn from_code(c: u32) -> CodeState {
        CodeState::ALL.get(c as usize).copied().unwrap_or_default()
    }

    pub fn is_room(self) -> bool {
        matches!(
            self,
            CodeState::RoomJoining | CodeState::RoomWaiting | CodeState::RoomLinking
        ) || self.is_spectate()
    }

    pub fn is_spectate(self) -> bool {
        matches!(
            self,
            CodeState::SpectateJoining
                | CodeState::SpectateWaiting
                | CodeState::SpectateLinking
                | CodeState::SpectateIdle
        )
    }

    /// LANの待ちか接続の途中かどうか。
    pub fn is_lan(self) -> bool {
        matches!(self, CodeState::LanWaiting | CodeState::LanLinking)
    }

    /// 観戦の待ちか接続の途中かどうか（`SpectateIdle`は含まない）。この間のメニューの項目は「観戦をやめる」だけ。
    pub fn is_spectate_busy(self) -> bool {
        matches!(
            self,
            CodeState::SpectateJoining | CodeState::SpectateWaiting | CodeState::SpectateLinking
        )
    }
}

/// ルーム名を使えない理由。`room::RoomNameError`を画面の文の種類にまとめたもの。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RoomNameWhy {
    #[default]
    Empty,
    Long,
    /// 制御文字か`/`がある。
    BadChar,
    Dot,
    /// ほかの使えない文字がある（`` ` ``・`;`・日本語・全角）。
    NotAscii,
    /// `w.`・`q.`・`r.`で始まる。サーバーが割り当てる名前に使う。
    Reserved,
}

impl RoomNameWhy {
    pub(super) const ALL: [RoomNameWhy; 6] = [
        RoomNameWhy::Empty,
        RoomNameWhy::Long,
        RoomNameWhy::BadChar,
        RoomNameWhy::Dot,
        RoomNameWhy::NotAscii,
        RoomNameWhy::Reserved,
    ];

    fn code(self) -> u32 {
        RoomNameWhy::ALL
            .iter()
            .position(|w| *w == self)
            .unwrap_or(0) as u32
    }

    fn from_code(c: u32) -> RoomNameWhy {
        RoomNameWhy::ALL
            .get(c as usize)
            .copied()
            .unwrap_or_default()
    }

    pub fn of(e: crate::room::RoomNameError) -> RoomNameWhy {
        use crate::room::RoomNameError as E;
        match e {
            E::Empty | E::Blank => RoomNameWhy::Empty,
            E::TooManyBytes { .. } | E::TooLong { .. } => RoomNameWhy::Long,
            E::BadChar { .. } => RoomNameWhy::BadChar,
            E::DotName => RoomNameWhy::Dot,
            E::NotAscii { .. } => RoomNameWhy::NotAscii,
            E::ReservedPrefix => RoomNameWhy::Reserved,
        }
    }
}

/// 監視のスレッドで最後に起きたこと。画面の文は`status::event_lines`が選ぶ。
/// 名前が`Room`で始まるものはルームサーバー、`Lobby`はルーム名ごとの一覧、`Spectate`は観戦、`Lan`はLANの経路。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Event {
    #[default]
    None,
    Made,
    ReplyMade,
    PeerRead,
    /// 貼り付けた文字が接続コードには短すぎる（`code::MIN_CODE_CHARS`より少ない）。
    Short,
    Empty,
    /// 同じコードをもう読み込んでいる。
    Same,
    Broken,
    OwnCode,
    BothOffer,
    BothAnswer,
    Expired,
    WrongSession,
    WrongKind,
    NoRoute,
    Internal,
    Unreadable,
    ClipWrite,
    /// 接続し始めた後に同期方式かディレイを変えた。この接続では変わらない。
    ShapeLate,
    /// 使えるコードが届かないまま待つ時間の上限が過ぎた。
    GaveUp,
    /// 相手と接続できないままネットワークが終わった。
    Ended,
    Cancelled,
    /// 相手のコードのバージョンが違う（`Note::peer_ver`）。
    OtherVersion,
    /// ルームサーバーへ接続し始めた。
    RoomJoining,
    RoomWaiting,
    /// ルームで相手のコードを受け取り、接続し始めた。相手の名前は`Note::name`。
    RoomPeer,
    /// ルーム名に使えない文字などがあり、サーバーへ送る前に断った（`Note::room_why`）。
    RoomNameBad,
    RoomUnresponsive,
    /// サーバーに429で断られた。待つ秒数は`Note::retry_secs`。
    RoomBusy,
    /// 同じルーム名を2人がもう使っている（409の`room_in_use`。古いサーバーでは`room_full`）。
    RoomInUse,
    RoomRefused,
    RoomExpired,
    RoomPeerLeft,
    RoomBadCode,
    /// 前の接続で使ったコードを貼り付けた（sessionが同じ）。クリップボードに残っていたコードで前の相手へ接続しに行かないよう読まずに断る。
    Spent,
    /// 観戦者: 観戦用のコードを受け取り、対戦する側へ接続し始めた。対戦する側の名前は`Note::name`。
    SpectatePeer,
    SpectateUnresponsive,
    SpectateRefused,
    SpectateBadCode,
    /// 観戦者: 観戦用のコードのバージョンが違う（`Note::peer_ver`）。
    SpectateOtherVersion,
    SpectateGaveUp,
    /// 観戦者: 対戦する側へ返答を送れなかったか、接続しに行って届かなかった。
    SpectateNoLink,
    SpectateEnded,
    SpectateCancelled,
    /// 相手のコードのビルドが違う（`Note::peer_build`）。
    OtherBuild,
    /// 観戦者: 観戦用のコードのビルドが違う（`Note::peer_build`）。
    SpectateOtherBuild,
    /// 観戦コードをクリップボードへ書いた（対戦のホスト）。
    SpectateCodeCopied,
    /// ゲストが観戦コードをコピーしようとした。コピーできるのはホストだけ。
    SpectateCodeHostOnly,
    /// 観戦コードで接続しに行ったが、ホストの答えがないまま`CODE_LINK_TIMEOUT_MS`が過ぎた。
    SpectateCodeNoLink,
    /// 観戦コードを読もうとしたが、クリップボードが空だった。
    SpectateCodeEmpty,
    /// 観戦コードとして読めない（欠けている・検算が合わない・短すぎる）。
    SpectateCodeBroken,
    /// 観戦コードの代わりに対戦の接続コード（種別1・2）を貼り付けた。
    SpectateCodeWrongKind,
    /// 期限の切れた観戦コードで接続しに行き、答えがなかった。
    SpectateCodeExpired,
    /// 観戦コードをクリップボードへ書けなかった（対戦のホスト）。
    SpectateCodeClipWrite,
    /// 申し込みが通り、接続の手順に入った。相手の名前が分かれば`Note::name`に入る。
    LanPeer,
    /// ホスト: 待ち受けに使えるLANのアドレスがない。
    LanNoAddress,
    /// ホスト: 待ち受けのポートが使えない（`Note::lan_port`）。
    LanPortBusy,
    /// クライアントと観戦者: ホストが返事をしない。
    LanNoHost,
    /// クライアント: ホストにはもう相手がいる。
    LanBusy,
    /// 観戦者: ホストの対戦がまだ始まっていない。
    LanNoMatch,
    /// 観戦者（LANとルームマッチ）: 対戦する2人のどちらかが観戦を許可していないので断られた。
    WatchRefused,
    /// コードの受け渡しは済んだが、時間内に接続が成立しなかった。
    LanNoLink,
    /// 待ちか接続の途中でやめた。
    LanCancelled,
    /// 観戦コードをコピーしようとしたが、相手が観戦を許可していない（自分は許可している）。
    SpectateCodePeerOff,
    /// 観戦者: ためた記録が上限（約1時間分）に達したので観戦をやめた。
    SpectateBufferFull,
    /// 観戦者: 接続した後にホストの観戦者が満員で断られた。
    SpectateFullEnded,
    /// 観戦者（ルームの経路）: ホストの観戦者が満員のまま待つ時間の上限が過ぎ、接続できなかった。
    SpectateFull,
    /// 観戦者（観戦コードの経路）: `SpectateFull`と同じ。
    SpectateCodeFull,
    /// 一覧の件数が上限なので「対戦を募集する」を断られた（`list_full`）。
    LobbyFull,
    /// 一覧から選んだ相手がもう待っていない（`room_in_use`か自分がhostになった）。呼び手が`Menu::return_to_lobby`で一覧へ戻す。
    LobbyGone,
    /// ルームマッチの待ちをやめた。
    RoomCancelled,
    /// ランダムマッチの待ちをやめた。
    RandomCancelled,
}

/// イベントの番号の表。番号は並びの位置で、スレッドの間はこの番号で渡す。足すときは末尾に足す。
pub(super) const EVENTS: [Event; 72] = [
    Event::None,
    Event::Made,
    Event::ReplyMade,
    Event::PeerRead,
    Event::Short,
    Event::Empty,
    Event::Same,
    Event::Broken,
    Event::OwnCode,
    Event::BothOffer,
    Event::BothAnswer,
    Event::Expired,
    Event::WrongSession,
    Event::WrongKind,
    Event::NoRoute,
    Event::Internal,
    Event::Unreadable,
    Event::ClipWrite,
    Event::ShapeLate,
    Event::GaveUp,
    Event::Ended,
    Event::Cancelled,
    Event::OtherVersion,
    Event::RoomJoining,
    Event::RoomWaiting,
    Event::RoomPeer,
    Event::RoomNameBad,
    Event::RoomUnresponsive,
    Event::RoomBusy,
    Event::RoomInUse,
    Event::RoomRefused,
    Event::RoomExpired,
    Event::RoomPeerLeft,
    Event::RoomBadCode,
    Event::Spent,
    Event::SpectatePeer,
    Event::SpectateUnresponsive,
    Event::SpectateRefused,
    Event::SpectateBadCode,
    Event::SpectateOtherVersion,
    Event::SpectateGaveUp,
    Event::SpectateNoLink,
    Event::SpectateEnded,
    Event::SpectateCancelled,
    Event::OtherBuild,
    Event::SpectateOtherBuild,
    Event::SpectateCodeCopied,
    Event::SpectateCodeHostOnly,
    Event::SpectateCodeNoLink,
    Event::SpectateCodeEmpty,
    Event::SpectateCodeBroken,
    Event::SpectateCodeWrongKind,
    Event::SpectateCodeExpired,
    Event::SpectateCodeClipWrite,
    Event::LanPeer,
    Event::LanNoAddress,
    Event::LanPortBusy,
    Event::LanNoHost,
    Event::LanBusy,
    Event::LanNoMatch,
    Event::WatchRefused,
    Event::LanNoLink,
    Event::LanCancelled,
    Event::SpectateCodePeerOff,
    Event::SpectateBufferFull,
    Event::SpectateFullEnded,
    Event::SpectateFull,
    Event::SpectateCodeFull,
    Event::LobbyFull,
    Event::LobbyGone,
    Event::RoomCancelled,
    Event::RandomCancelled,
];

impl Event {
    pub fn code(self) -> u32 {
        EVENTS.iter().position(|e| *e == self).unwrap_or(0) as u32
    }

    pub fn from_code(c: u32) -> Event {
        EVENTS.get(c as usize).copied().unwrap_or(Event::None)
    }

    /// 貼り付けた文字数を最初の行に出すイベントかどうか。貼り付けたコードを読もうとした結果のとき（読めたときも含む）。
    pub(super) fn shows_got(self) -> bool {
        matches!(
            self,
            Event::ReplyMade
                | Event::PeerRead
                | Event::Short
                | Event::Same
                | Event::Broken
                | Event::OwnCode
                | Event::BothOffer
                | Event::BothAnswer
                | Event::Expired
                | Event::WrongSession
                | Event::WrongKind
                | Event::NoRoute
                | Event::OtherVersion
                | Event::OtherBuild
                | Event::Spent
        )
    }

    /// 警告の色で出すイベントかどうか。
    pub fn is_trouble(self) -> bool {
        !matches!(
            self,
            Event::None
                | Event::Made
                | Event::ReplyMade
                | Event::PeerRead
                | Event::Cancelled
                | Event::Same
                | Event::RoomJoining
                | Event::RoomWaiting
                | Event::RoomPeer
                | Event::SpectatePeer
                | Event::SpectateEnded
                | Event::SpectateCancelled
                | Event::SpectateBufferFull
                | Event::SpectateFullEnded
                | Event::SpectateCodeCopied
                | Event::SpectateCodeHostOnly
                | Event::SpectateCodePeerOff
                | Event::LanPeer
                | Event::LanCancelled
                | Event::LobbyGone
                | Event::RoomCancelled
                | Event::RandomCancelled
        )
    }

    /// 待ちが終わって`Idle`か`SpectateIdle`になった後も左上に理由を出し続けるイベントかどうか。
    /// ルームやLANで待つ間は別のモードで遊べるので待ちがなぜ終わったかを後から見られるようにする。観戦の失敗と「観戦を終えた」も同じ。
    /// 次のものは含めない。メニューの状況の行にだけ出す。
    /// - 接続コードの経路の断り: メニューを開いて操作した直後にしか起きない
    /// - 待ちや観戦の取りやめ: 自分でやめたので理由を知らせなくてよい
    pub(super) fn is_room_trouble(self) -> bool {
        matches!(
            self,
            Event::RoomNameBad
                | Event::RoomUnresponsive
                | Event::RoomBusy
                | Event::RoomInUse
                | Event::LobbyFull
                | Event::RoomRefused
                | Event::RoomExpired
                | Event::RoomPeerLeft
                | Event::RoomBadCode
                | Event::SpectateUnresponsive
                | Event::SpectateRefused
                | Event::SpectateBadCode
                | Event::SpectateOtherVersion
                | Event::SpectateOtherBuild
                | Event::SpectateGaveUp
                | Event::SpectateNoLink
                | Event::SpectateEnded
                | Event::SpectateBufferFull
                | Event::SpectateFullEnded
                | Event::SpectateFull
                | Event::SpectateCodeFull
                | Event::SpectateCodeNoLink
                | Event::SpectateCodeExpired
                | Event::LanNoAddress
                | Event::LanPortBusy
                | Event::LanNoHost
                | Event::LanBusy
                | Event::LanNoMatch
                | Event::WatchRefused
                | Event::LanNoLink
        )
    }

    /// 接続している間にCtrl+Cで観戦コードをコピーした結果かどうか。メニューの状況の行ではなく左上に出す（`copy_notice`）。
    pub fn is_copy_result(self) -> bool {
        matches!(
            self,
            Event::SpectateCodeCopied
                | Event::SpectateCodeHostOnly
                | Event::SpectateCodeClipWrite
                | Event::SpectateCodePeerOff
        )
    }
}

/// 観戦コードのコピーの結果を左上に出す1行。接続している間に出す。コピーの結果でないイベントなら`None`。
pub fn copy_notice(event: Event, lang: Lang) -> Option<(&'static str, RowStyle)> {
    match event {
        Event::SpectateCodeCopied => Some((T_SPECTATE_CODE_COPIED.get(lang), RowStyle::Normal)),
        Event::SpectateCodeHostOnly => {
            Some((T_SPECTATE_CODE_HOST_ONLY.get(lang), RowStyle::Normal))
        }
        Event::SpectateCodeClipWrite => {
            Some((T_SPECTATE_CODE_COPY_FAILED.get(lang), RowStyle::Warn))
        }
        Event::SpectateCodePeerOff => Some((T_SPECTATE_CODE_PEER_OFF.get(lang), RowStyle::Normal)),
        _ => None,
    }
}

/// Ctrl+Cで観戦コードをコピーできることをホストに知らせる1行。
pub fn copy_hint(lang: Lang) -> &'static str {
    T_SPECTATE_CODE_HINT.get(lang)
}

/// 相手が観戦を許可していないことを知らせる1行（`Conn::Connected::watch_off`）。`copy_hint`の代わりに、ホストにもゲストにも出す。
pub fn watch_off_hint(lang: Lang) -> &'static str {
    T_SPECTATE_PEER_OFF.get(lang)
}

/// ルーム名を画面に出す文字数。ルーム名は32文字まで使えるが、左上の行の幅に収めるため16文字で切る。
pub const ROOM_UNITS: usize = 16;

/// ルーム名を画面に出せる形にする。監視のスレッドが呼ぶ。`?`にする文字は`sanitize_name`と同じ。
/// `ROOM_UNITS`文字より長ければ最後の文字を`…`にする。ルーム名は画面にだけ出し、本ログには書かない。
pub fn sanitize_room(raw: &str, in_table: impl Fn(char) -> bool) -> [u16; ROOM_UNITS] {
    let mut out = [0u16; ROOM_UNITS];
    let n = raw.chars().count();
    for (i, (slot, c)) in out.iter_mut().zip(raw.chars()).enumerate() {
        let ok = c.len_utf16() == 1 && !c.is_control() && in_table(c);
        let shown = if n > ROOM_UNITS && i == ROOM_UNITS - 1 {
            '…'
        } else if ok {
            c
        } else {
            '?'
        };
        *slot = shown as u32 as u16;
    }
    out
}

pub(super) fn push_units(line: &mut LineBuf, units: &[u16]) {
    for &u in units.iter().take_while(|&&u| u != 0) {
        line.push_char(char::from_u32(u32::from(u)).unwrap_or('?'));
    }
}

/// `max_cells`枠（半角1・全角2。`overlay::glyph_cells`）に収めて書く`push_units`。収まらなければ途中で切り、末尾に「…」（2枠）を付ける。
pub(super) fn push_units_within(line: &mut LineBuf, units: &[u16], max_cells: u32) {
    let chars = || {
        units
            .iter()
            .take_while(|&&u| u != 0)
            .map(|&u| char::from_u32(u32::from(u)).unwrap_or('?'))
    };
    let total: u32 = chars().map(crate::overlay::glyph_cells).sum();
    if total <= max_cells {
        push_units(line, units);
        return;
    }
    let ellipsis = '…';
    let room = max_cells.saturating_sub(crate::overlay::glyph_cells(ellipsis));
    let mut used = 0u32;
    for c in chars() {
        used += crate::overlay::glyph_cells(c);
        if used > room {
            break;
        }
        line.push_char(c);
    }
    line.push_char(ellipsis);
}

/// LANのホストが待ち受けて画面に出す自分のアドレスの数の上限。有線・無線に仮想アダプター（VMwareのVMnetなど）が加わっても足りる数。
pub const LAN_IPS_MAX: usize = 8;
/// 待機の画面に一度に出すアドレスの行の数。超える分は↑↓でスクロールする。
pub const LAN_VISIBLE: usize = 3;

/// `Note::to_words`の長さ。
/// 先頭の7ワード・相手の名前・断りの理由と待つ秒数1・ルーム名・相手のビルド1・LANのアドレスの数とポート1・LANのアドレス・VPNのツール1の順に並べる。
pub const NOTE_WORDS: usize = 7 + NAME_UNITS / 2 + 1 + ROOM_UNITS / 2 + 1 + 1 + LAN_IPS_MAX + 1;
const _: () = assert!(NAME_UNITS.is_multiple_of(2));
const _: () = assert!(ROOM_UNITS.is_multiple_of(2));
const W_ROOM_DETAIL: usize = 7 + NAME_UNITS / 2;
const W_ROOM_NAME: usize = W_ROOM_DETAIL + 1;
const W_PEER_BUILD: usize = W_ROOM_NAME + ROOM_UNITS / 2;
pub(super) const W_LAN: usize = W_PEER_BUILD + 1;
/// LANのアドレスごとのVPNのツールの番号（`VpnTool::code`）を2 bitずつ詰めたワードの位置。
pub(super) const W_LAN_TOOLS: usize = W_LAN + 1 + LAN_IPS_MAX;
const _: () = assert!(LAN_IPS_MAX * 2 <= 32);

/// 監視のスレッドがメニューへ渡す今の状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Note {
    /// 書くたびに変わる番号。同じイベントが続けて起きたことを見分ける。
    pub seq: u32,
    pub event: Event,
    pub state: CodeState,
    /// 貼り付けた文字の数。
    pub paste_len: u32,
    /// 自分のコードの文字数。`head`と`tail`はその先頭と末尾の4文字（ASCII）。
    pub code_len: u32,
    pub head: [u8; 4],
    pub tail: [u8; 4],
    /// 待った時間の起点（UNIX秒の下位32ビット）。
    /// - 接続コードの経路: 自分のコードを作った時刻。有効期限（`DEFAULT_TTL_SECS`）もここから数える
    /// - ほかの経路: 待ち始めた時刻。ルームへ自動で入り直しても変えない
    pub since: u32,
    /// 相手の名前（`sanitize_name`の形）。
    pub name: [u16; NAME_UNITS],
    /// 相手のコードのバージョン。`Event::OtherVersion`と`Event::SpectateOtherVersion`のときだけ意味がある。
    pub peer_ver: u8,
    /// ルーム名を使えない理由。`Event::RoomNameBad`のときだけ意味がある。
    pub room_why: RoomNameWhy,
    /// サーバーに言われた待つ秒数（429の`retry_after`）。`Event::RoomBusy`のときだけ意味がある。
    pub retry_secs: u16,
    /// 待っているルームの名前（`sanitize_room`の形）。
    pub room: [u16; ROOM_UNITS],
    /// 相手のコードのビルドの識別。`Event::OtherBuild`と`Event::SpectateOtherBuild`のときだけ意味がある。
    pub peer_build: u32,
    /// ランダムマッチの経路かどうか（待ち列にいる間も割り当てられたルームに入った後も）。
    /// trueなら`room`は空。画面にルーム名を出さず、次にすることの文も「ランダムマッチ」のものにする。
    pub random: bool,
    /// LANのホストが待ち受ける自分のアドレス（IPv4）。使うのは先頭の`lan_n`個。`lan_port`は待ち受けのポート。
    pub lan_ips: [[u8; 4]; LAN_IPS_MAX],
    /// `lan_ips`のアドレスごとのVPNのツール。画面のアドレスの後ろに名前を付ける。本物のLANのアドレスなら`None`。
    pub lan_tools: [Option<VpnTool>; LAN_IPS_MAX],
    pub lan_n: u8,
    pub lan_port: u16,
}

fn pack_units(dst: &mut [u32], units: &[u16]) {
    for (d, pair) in dst.iter_mut().zip(units.chunks(2)) {
        let lo = pair.first().copied().unwrap_or(0);
        let hi = pair.get(1).copied().unwrap_or(0);
        *d = u32::from(lo) | u32::from(hi) << 16;
    }
}

fn unpack_units(dst: &mut [u16], src: &[u32]) {
    for (pair, s) in dst.chunks_mut(2).zip(src) {
        if let Some(lo) = pair.first_mut() {
            *lo = *s as u16;
        }
        if let Some(hi) = pair.get_mut(1) {
            *hi = (*s >> 16) as u16;
        }
    }
}

impl Note {
    /// 監視のスレッドからメニューへアトミック変数で渡せるようにワードに詰める。
    /// [1] = イベント（bit0〜7）・状態（bit8〜15）・`peer_ver`（bit16〜23）・`random`（bit24）
    pub fn to_words(&self) -> [u32; NOTE_WORDS] {
        let mut w = [0u32; NOTE_WORDS];
        w[0] = self.seq;
        w[1] = self.event.code()
            | self.state.code() << 8
            | u32::from(self.peer_ver) << 16
            | u32::from(self.random) << 24;
        w[2] = self.paste_len;
        w[3] = self.code_len;
        w[4] = u32::from_le_bytes(self.head);
        w[5] = u32::from_le_bytes(self.tail);
        w[6] = self.since;
        pack_units(&mut w[7..W_ROOM_DETAIL], &self.name);
        w[W_ROOM_DETAIL] = u32::from(self.retry_secs) | self.room_why.code() << 16;
        pack_units(&mut w[W_ROOM_NAME..W_PEER_BUILD], &self.room);
        w[W_PEER_BUILD] = self.peer_build;
        w[W_LAN] = u32::from(self.lan_n) | u32::from(self.lan_port) << 8;
        for (d, ip) in w[W_LAN + 1..W_LAN_TOOLS].iter_mut().zip(self.lan_ips) {
            *d = u32::from_le_bytes(ip);
        }
        w[W_LAN_TOOLS] = self.lan_tools.iter().enumerate().fold(0, |acc, (i, t)| {
            acc | u32::from(t.map_or(0, VpnTool::code)) << (2 * i)
        });
        w
    }

    pub fn from_words(w: &[u32; NOTE_WORDS]) -> Note {
        let mut name = [0u16; NAME_UNITS];
        unpack_units(&mut name, &w[7..W_ROOM_DETAIL]);
        let mut room = [0u16; ROOM_UNITS];
        unpack_units(&mut room, &w[W_ROOM_NAME..W_PEER_BUILD]);
        let detail = w[W_ROOM_DETAIL];
        let mut lan_ips = [[0u8; 4]; LAN_IPS_MAX];
        for (ip, word) in lan_ips.iter_mut().zip(&w[W_LAN + 1..W_LAN_TOOLS]) {
            *ip = word.to_le_bytes();
        }
        let mut lan_tools = [None; LAN_IPS_MAX];
        for (i, t) in lan_tools.iter_mut().enumerate() {
            *t = VpnTool::from_code(((w[W_LAN_TOOLS] >> (2 * i)) & 3) as u8);
        }
        Note {
            seq: w[0],
            event: Event::from_code(w[1] & 0xFF),
            state: CodeState::from_code((w[1] >> 8) & 0xFF),
            peer_ver: (w[1] >> 16) as u8,
            paste_len: w[2],
            code_len: w[3],
            head: w[4].to_le_bytes(),
            tail: w[5].to_le_bytes(),
            since: w[6],
            name,
            retry_secs: detail as u16,
            room_why: RoomNameWhy::from_code((detail >> 16) & 0xFF),
            room,
            peer_build: w[W_PEER_BUILD],
            random: (w[1] >> 24) & 1 != 0,
            lan_ips,
            lan_tools,
            lan_n: ((w[W_LAN] & 0xFF) as u8).min(LAN_IPS_MAX as u8),
            lan_port: (w[W_LAN] >> 8) as u16,
        }
    }

    /// 自分のコードの先頭と末尾の4文字（`Note::head`と`Note::tail`）。`code`はASCII。4文字に満たなければ空白で埋める。
    pub fn edges_of(code: &str) -> ([u8; 4], [u8; 4]) {
        let b = code.as_bytes();
        let mut head = [b' '; 4];
        let mut tail = [b' '; 4];
        for (d, s) in head.iter_mut().zip(b.iter()) {
            *d = *s;
        }
        let start = b.len().saturating_sub(4);
        for (d, s) in tail.iter_mut().zip(b.get(start..).unwrap_or(&[])) {
            *d = *s;
        }
        (head, tail)
    }
}
