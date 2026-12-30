//! ゲーム内メニューのステートマシン。
//! Match Modeで「妖怪 対 妖怪」を決定するとゲームの内蔵のネット対戦の代わりにこのメニューが開く（決定の検出は`ui_entry`）。
//!
//! 呼び手（`net_ui`）がゲームのスレッドで毎tickすること:
//! 1. `tick_with`に入力ワードを渡す。押した瞬間（0 → 1）でカーソルが動く。決定した操作は`Cmd`で返る。ネットワークとファイルには触らない
//! 2. `TickOut::hold_game`がtrueならゲームの入力として0を渡す。メニューの操作でゲームが動かないようにする
//! 3. `render_with`で画面の行を作る。文は`texts.rs`の固定の表から選ぶ
//!
//! 閉じるときは入力ワードが0になるまで0を渡し続ける。押したままのキーをゲームが「押した瞬間」と読まないようにするため。
//! ゲームのスレッドで走るので確保しない。
#![forbid(unsafe_code)]

mod clip;
mod hud;
mod ini_notice;
mod lists;
mod note;
mod status;
mod texts;

use crate::delay_pick::DelayChoice;
use crate::input_model::keys;
use crate::lan_addr::{AddrBuf, AddrInput, AddrWhy, LanAddr};
use crate::lang::{Lang, Tx};
use crate::lobby::{LobbyRoom, LobbySnapshot};
use crate::match_gate::NoMatch;
use crate::menu_model::{CANCEL_BITS, DECIDE_BITS};
use crate::mode_pick::{MAX_PICK_DELAY, Pick, Shape};
use crate::player_name::{NameBuf, NameInput, NameWhy};
use crate::room_input::{Edit, RoomBuf, RoomInput};
use crate::ui_layout::RowStyle;
use crate::update_notice::Found;
use crate::vpn_net::VpnSet;
use crate::watch_list::{WatchRow, WatchSnapshot};
use crate::wire::{Mode, Seat, SeatWish};
pub use clip::{CLIP_WORDS, ClipAsk, ClipDone, ClipField, ClipJob, ClipText};
use clip::{ClipWait, EditNotice};
pub use hud::{
    HudView, PeerStats, REWIND_WINDOW, RewindWindow, WATCH_COUNT_MAX, WATCH_PING_MAX, WatchHudView,
    hud_line, name_band_label_range, name_band_line, watch_hud_line,
};
pub use ini_notice::IniNotice;
pub use note::{
    CodeState, Event, LAN_IPS_MAX, LAN_VISIBLE, LINE_BYTES, LineBuf, NAME_UNITS, NOTE_WORDS, Note,
    ROOM_UNITS, RoomNameWhy, copy_hint, copy_notice, sanitize_name, sanitize_room, watch_off_hint,
};
pub use status::{
    STALL_ROWS, Stall, StallWhy, UPDATE_NOTICE_LINES, connected_line, corner_is_band, corner_lines,
    other_build_line, other_build_text, other_build_text_in, other_version_line,
    other_version_text, other_version_text_in, push_build, return_lines, spectate_failure_event,
    spectate_state_of, stall_block, update_notice_lines,
};
use status::{cells_of, push_lan_addr, room_name_why_line, room_waited, status_lines, times};
pub use texts::*;

/// ネットワークの接続の状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conn {
    /// まだ接続していない。
    Waiting,
    /// 接続して対戦が成立した。`code_side = game`では両者が「妖怪 対 妖怪」を選んだとき、それ以外の実行では接続したときに成立する。
    /// `host`: ホストかどうか。ホストがディレイを決める
    /// `shape`: 同期方式とディレイ。ホストの画面ではホストが選んだ値。分からなければ`None`
    /// `watch_off`: 自分は観戦を許可しているのに相手が許可していないかどうか。trueならこの試合は観戦できない
    Connected {
        seat: Seat,
        host: bool,
        shape: Option<(Mode, u8)>,
        watch_off: bool,
    },
    /// 接続したが対戦はまだ成立していない（`match_gate`）。`code_side = game`の実行だけで起きる。
    /// `ready`: 自分がもう「妖怪 対 妖怪」を選んだかどうか
    /// `left_secs`: 成立しないまま閉じるまでの残り（秒）
    Found {
        seat: Seat,
        shape: Option<(Mode, u8)>,
        ready: bool,
        left_secs: u32,
    },
    /// 接続できないままネットワークが終わった。
    /// ここから`OtherBuild`までの状態ではマッチの外へ戻るとネットワークを後始末して`Waiting`に戻る。ゲームを起動し直さずに接続し直せる。
    Ended,
    /// 接続して遊んだ後にネットワークが終わった（相手が抜けた・通信が途絶えた）。
    Finished,
    /// 接続したが、成立しないまま閉じた。理由は`match_gate::NoMatch`。
    Unmatched(NoMatch),
    /// 通信のバージョンが相手と違うので接続する前に終わった。`theirs`は相手のバージョン。自分のバージョンは`wire::PROTO_VER`。
    OtherVersion { theirs: u8 },
    /// ビルドが相手と違うので接続する前に終わった。`theirs`は相手のビルドの識別。自分の識別は`update::wire_build()`。
    OtherBuild { theirs: u32 },
    /// マッチの最中に2台の状態が食い違ったのでマッチを止めている。自分がCHECKで見つけた場合と相手のBYE(同期ズレ)を受けた場合がある。
    /// ゲームの更新を止めてEscを待つ。Escを押すとネットワークを閉じてゲームの入力へ戻り、状態は`Finished`になる。
    /// `is_end`には含めない。含めるとメニューの場面へ戻った後も「Escでメニューへ」が残る。
    Desynced,
}

impl Conn {
    pub fn is_linked(self) -> bool {
        matches!(self, Conn::Connected { .. } | Conn::Found { .. })
    }

    /// ネットワークが終わった状態かどうか（`Desynced`は含まない）。trueの状態の行はネットワークを後始末した後も左上に残す。
    pub fn is_end(self) -> bool {
        matches!(
            self,
            Conn::Ended
                | Conn::Finished
                | Conn::Unmatched(_)
                | Conn::OtherVersion { .. }
                | Conn::OtherBuild { .. }
        )
    }
}

const FORMATS: [Mode; 2] = [Mode::Rollback, Mode::Delay];

/// メニューの「同期方式」と「ディレイ」で選択中の値。初めの値はiniの`mode`と`delay`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShapeSel {
    pub mode: Mode,
    pub delay: DelayChoice,
    /// iniの`delay`の値（autoなら`rollback::DEFAULT_DELAY`）。
    /// ディレイがautoのときにrollbackの接続の取り決め（AGREE）へ載せる値として使う。
    /// autoの値は接続する前には決まらない。接続の始まりにホストがautoのフラグを立て、最初の取得で推奨値にする。
    ini_delay: u8,
    /// メニューで変えたかどうか。falseならiniの形のまま。
    pub touched: bool,
}

impl ShapeSel {
    fn from_ini(ini: Shape) -> ShapeSel {
        let d = ini.delay.min(MAX_PICK_DELAY);
        ShapeSel {
            mode: ini.mode,
            delay: DelayChoice::Fixed(d),
            ini_delay: d,
            touched: false,
        }
    }

    /// 相手に名乗る形。監視の処理へ渡す（`Cmd::Shape`の1つ目）。rollbackではディレイも名乗る（autoなら`ini_delay`）。
    pub fn pick(self) -> Pick {
        match self.mode {
            Mode::Delay => Pick::Delay,
            Mode::Rollback => Pick::Rollback(match self.delay {
                DelayChoice::Fixed(d) => d,
                DelayChoice::Auto => self.ini_delay,
            }),
        }
    }

    fn mode_text(self, lang: Lang) -> &'static str {
        match self.mode {
            Mode::Rollback => T_FORMAT_ROLLBACK.get(lang),
            Mode::Delay => T_FORMAT_DELAY.get(lang),
        }
    }

    fn delay_text(self, line: &mut LineBuf, lang: Lang) {
        match self.delay {
            DelayChoice::Auto => {
                line.push_str(T_DELAY_AUTO.get(lang));
            }
            DelayChoice::Fixed(d) => {
                line.push_u32(u32::from(d))
                    .push_str(T_FRAMES_MARK.get(lang));
            }
        }
    }
}

/// 「サイド」の選択肢（左から）。← → で選び、端で止まる。
const SEATS: [SeatWish; 3] = [SeatWish::P1, SeatWish::P2, SeatWish::Any];

fn seat_text(w: SeatWish, lang: Lang) -> &'static str {
    match w {
        SeatWish::P1 => T_HUD_SEAT_1.get(lang),
        SeatWish::P2 => T_HUD_SEAT_2.get(lang),
        SeatWish::Any => T_SEAT_ANY.get(lang),
    }
}

/// メニューの項目。どの状態で出すかは`Menu::items`が決める。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    /// 対戦の「ランダムマッチ」。対戦の先頭にあり、起動して最初に開いたときのカーソルはこの項目に合う。
    Random,
    /// 対戦の「ルームマッチ」。
    Room,
    /// 観戦の「ランダムマッチ」。進行中のランダムマッチの一覧の画面を開く。
    SpectateRandom,
    /// 「観戦コード入力」。クリップボードの観戦コードでホストへ直接接続する。ルームサーバーは使わない。
    SpectateCode,
    /// 観戦の「ルームマッチ」。
    Spectate,
    /// 「観戦をやめる」。
    SpectateCancel,
    /// 「対戦コード作成」。
    Create,
    /// 「対戦コード入力」。自分のコードを作った後は「返答コード入力」になる。
    Paste,
    /// 「ルーム名」。ここで決めておくと対戦と観戦の「ルームマッチ」がルーム名の入力なしで始まる。
    RoomName,
    /// 設定の「同期方式」。
    Format,
    /// 設定の「ディレイ」。並びはauto, 0F, 1F, …, 8F。
    Delay,
    /// 設定の「サイド」（サイドの希望）。待ちと接続の最中は出さない。
    /// 希望は相手のコードを読んだときに使う。待ちの最中に変えられると効くかどうかが相手の来る時刻で変わってしまう。
    Seat,
    /// 設定の「プレイヤー名」。待ちと接続の最中は出さない。
    Name,
    /// 設定の「言語」。変えたtickから画面の文が変わる。
    Lang,
    /// 「待機をやめる」。
    Cancel,
    Back,
    /// LANの「ホスト」。自分のLANのアドレスを見せて相手を待つ。
    LanHost,
    /// LANの「クライアント」。ホストのアドレスを打って参加する。
    LanClient,
    /// LANの「観戦」。ホストのアドレスを打って観戦する。
    LanWatch,
    /// 「設定」。設定の画面を開く。行の右に今のプレイヤー名を出す。
    Settings,
}

impl Item {
    /// 対戦・観戦の待機や接続を始める項目かどうか。
    fn starts_link(self) -> bool {
        matches!(
            self,
            Item::Random
                | Item::Room
                | Item::SpectateRandom
                | Item::SpectateCode
                | Item::Spectate
                | Item::Create
                | Item::Paste
                | Item::LanHost
                | Item::LanClient
                | Item::LanWatch
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    Play,
    Watch,
    Code,
    Lan,
    Settings,
}

impl Group {
    fn text(self, lang: Lang) -> &'static str {
        match self {
            Group::Play => T_GROUP_PLAY.get(lang),
            Group::Watch => T_GROUP_WATCH.get(lang),
            Group::Code => T_GROUP_CODE.get(lang),
            Group::Lan => T_GROUP_LAN.get(lang),
            Group::Settings => T_GROUP_SETTINGS.get(lang),
        }
    }
}

impl Item {
    /// 「ラベル　値」の形の行のラベル。値のない行は`None`。同じ見出しの行の値の始まりをそろえるのに使う。
    fn value_label(self) -> Option<Tx> {
        match self {
            Item::RoomName => Some(T_ROOM_NAME),
            Item::Name => Some(T_NAME),
            Item::Seat => Some(T_SEAT),
            Item::Format => Some(T_FORMAT),
            Item::Delay => Some(T_DELAY_ROW),
            Item::Lang => Some(T_LANG),
            Item::Settings => Some(T_GROUP_SETTINGS),
            Item::Random
            | Item::Room
            | Item::SpectateRandom
            | Item::SpectateCode
            | Item::Spectate
            | Item::SpectateCancel
            | Item::Create
            | Item::Paste
            | Item::Cancel
            | Item::LanHost
            | Item::LanClient
            | Item::LanWatch
            | Item::Back => None,
        }
    }

    fn group(self) -> Option<Group> {
        match self {
            Item::Random | Item::Room | Item::RoomName => Some(Group::Play),
            Item::SpectateRandom | Item::Spectate => Some(Group::Watch),
            Item::Create | Item::Paste | Item::SpectateCode => Some(Group::Code),
            Item::LanHost | Item::LanClient | Item::LanWatch => Some(Group::Lan),
            Item::Name | Item::Seat | Item::Format | Item::Delay | Item::Lang => {
                Some(Group::Settings)
            }
            Item::SpectateCancel | Item::Cancel | Item::Settings | Item::Back => None,
        }
    }
}

/// ルームサーバーを使う項目（ランダムマッチ・ルームマッチ・ルーム名）を出すかどうか。iniに`room_server`があれば`On`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RoomItem {
    #[default]
    Off,
    /// 中身は今のルーム名。ルーム名の入力の初めの値にもなる。初めはiniの`room`（なければ空）。
    On(RoomBuf),
}

/// メニューで決定した操作。呼び手が監視の処理などへ渡す。
/// iniに書く操作もあるが、書くのは受け取る側の別のスレッド。ゲームのスレッドでは書かない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    /// ランダムマッチ。サーバーの待ち列に入り、来た人とペアになる。ルームはサーバーが割り当て、受け取る側がそこへ入る。
    Random,
    /// ルームサーバーのルームで相手を待つ。ルーム名は検証済み（`RoomName::parse`）。
    Room(RoomBuf),
    /// 観戦用のルームに観戦者として入って待つ。
    /// 対戦の2人が同じルーム名の「ルームマッチ」で接続すると2人のうち観戦者へ配信する側がこの観戦用のルームに入ってくる。
    Spectate(RoomBuf),
    /// 一覧から選んだ試合を観戦する。観戦の「ランダムマッチ」の一覧とルーム名ごとの一覧の両方で使う。
    /// 観戦用のルーム名は行のハッシュから作る。受け取る側は一覧の接続を閉じ、`Spectate`と同じように観戦者のセッションを設定する。
    SpectateListed(WatchRow),
    /// ルーム名ごとの一覧に待機中の1件として載り、割り当てられたルームで相手を待つ。
    /// 「対戦を募集する」を決定したときと対戦で最初に届いた一覧が空だったときに返す。
    LobbyCreate(RoomBuf),
    /// ルーム名ごとの一覧で選んだ相手のルームへ入る。受け取る側は一覧の接続を閉じ、ルームへguestとして入る。
    /// 相手がもう待っていなければ`Menu::return_to_lobby`で一覧へ戻す。先に別の人が入った（`room_in_use`）か自分がhostになったときにそう判断する。
    /// 1つ目は打ったルーム名（待機の行とiniの`room`に使う）。2つ目は割り当てられたルームで、名前は画面に出さない。
    LobbyJoin(RoomBuf, LobbyRoom),
    /// 設定の「ルーム名」を決定した。ルームへは入らない。iniの`room`へ書き、次に起動したときの初めの値にする。
    RoomSet(RoomBuf),
    /// LANのホストとして待つ。ネットワークは開かず、申し込みを受けるソケットだけを開く。
    LanHost,
    /// 打ったアドレスのホストへ参加を申し込む。アドレスはiniの`lan_host`へ書き、次に打つときの初めの値にする。
    LanClient(LanAddr),
    /// 打ったアドレスのホストへ観戦を申し込む。アドレスは`LanClient`と同じようにiniへ書く。
    LanWatch(LanAddr),
    /// 観戦の待ちをやめる。
    /// 終わった後の状態はセッションを対戦のものへ戻せるなら`CodeState::Idle`、戻さないなら`CodeState::SpectateIdle`。
    SpectateCancel,
    /// クリップボードの観戦コード（種別3）を読み、ルームを使わずにホストへ直接接続する。観戦者のセッションは受け取る側が設定する。
    SpectateCode,
    /// 観戦コードをクリップボードへコピーする。メニューの項目ではなく、接続している間のCtrl+Cで送る（`NetUi::copy_tick`）。
    /// ホストは観戦コードを作り直して書く。ゲストは書かない（`Event::SpectateCodeHostOnly`）。
    CopySpectateCode,
    /// 対戦コードを作る。
    Create,
    /// クリップボードのコードを読む。自分のコードがまだなければ返答する側として読み、あれば相手の返答コードとして読む。
    Paste,
    Cancel,
    /// プレイヤー名を決定した（検証済み。`NameBuf::parse`）。次に開くネットワークと次に作る接続コードから使う。iniの`name`へも書く。
    Name(NameBuf),
    /// 同期方式かディレイを変えた。接続し始める前なら次の接続で使う。
    /// 指示は1 tickに1つなのでどちらを変えても両方を送る。
    /// 1つ目は名乗る形（rollbackならディレイも入る）。2つ目はディレイの選択（autoか0〜8）で、接続の始まりにホストがCtrl+数字の押下として扱う。
    Shape(Pick, DelayChoice),
    /// サイドの希望を変えた。次の接続で相手のコードを読んでセッションを設定するときに使う。
    Seat(SeatWish),
    /// 画面の言語を変えた。受け取る側は今の言語を更新し、次の起動のためにiniの`[ui] lang`へ書く。
    Lang(Lang),
}

/// メニューを閉じ始めてからゲームへ入力を返すまでのtick数の上限（約2秒）。
/// ふだんは入力ワードが0になったら返す。パッドの傾きなどで0にならないとゲームを操作できないままになるので上限を設ける。
/// 上限で返したときは押したままのキーをゲームが「押した瞬間」と読むことがある。
pub const CLOSE_MAX_TICKS: u32 = 120;

/// 1 tickに受け取る文字の数の上限（UTF-16の単位）。人が打つ速さには十分。
/// 超えた分は次のtickに受け取る。台本が一度に入力する最長の33単位（名前とEnter）は3 tickかかる。
pub const TEXT_PER_TICK: usize = 16;

/// 1 tickの間にウィンドウへ打たれた文字（`WM_CHAR`の`wParam`）。文字の入力の画面でだけ使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TextIn {
    pub units: [u16; TEXT_PER_TICK],
    pub len: usize,
}

impl TextIn {
    pub const NONE: TextIn = TextIn {
        units: [0; TEXT_PER_TICK],
        len: 0,
    };

    pub fn as_slice(&self) -> &[u16] {
        self.units.get(..self.len).unwrap_or(&[])
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TickIn {
    /// 機器から読んだ入力ワード。ゲームへ渡すワードではない。
    /// Match Modeの画面では1P・2Pの機器を合わせたワード、難易度の画面では自分のサイドのワード。
    /// ゲームの`0x0042B850`で読む。呼べない実行では`0x0042BE40`で読む。
    pub word: u16,
    pub note: Note,
    pub conn: Conn,
    pub text: TextIn,
}

/// 確認の枠「対戦から抜けますか？」の答え。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// はい。呼び手は相手へBYEを送って対戦を終える。
    /// 飲み込んであるキャンセルの入力はメニューを閉じた後でゲームへ渡す（`Menu::take_pending_cancel`）。
    Leave,
    Stay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TickOut {
    pub cmd: Option<Cmd>,
    /// メニューがゲームの入力を占有しているかどうか。trueなら呼び手はゲームへ渡す3本（1P・2P・合成）を全部0にする。
    pub hold_game: bool,
    pub answer: Option<Answer>,
    /// 入力欄のコピー・貼り付けの依頼。呼び手は別のスレッドで実行し、結果を`Menu::clip_done`へ渡す。
    pub clip: Option<ClipAsk>,
}

impl TickOut {
    /// ゲームの入力を占有するだけのtickの結果。
    fn hold() -> TickOut {
        TickOut {
            hold_game: true,
            ..TickOut::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Closed,
    /// 入口のメニュー。
    Open,
    /// 確認の枠「対戦から抜けますか？」（`open_confirm`）。
    Confirm,
    /// 設定の画面。入口のメニューの1つ下の階層。
    Settings,
    /// 文字の入力の画面。何を打つかは`Menu::edit_for`。
    RoomName,
    /// 観戦の「ランダムマッチ」の一覧。一覧は呼び手が毎tick渡す。
    WatchList,
    /// ルーム名ごとの一覧（`with_lobby`）。対戦か観戦の「ルームマッチ」でルーム名が決まると開く。一覧は呼び手が毎tick渡す。
    Lobby,
    /// 閉じている途中。入力ワードが0になるか`CLOSE_MAX_TICKS`に達するまで呼び手がゲームへ0を渡す。中身は経ったtick数。
    Closing(u32),
}

/// 文字の入力の画面で打つもの。これで画面の題・使える文字・決定したときの`Cmd`が変わる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditFor {
    /// 対戦の「ルームマッチ」のルーム名。
    Wait,
    /// 観戦の「ルームマッチ」のルーム名。
    Spectate,
    /// プレイヤー名（`Cmd::Name`）。使える文字はルーム名と同じ。
    Name,
    /// 設定の「ルーム名」（`Cmd::RoomSet`）。決めるだけでルームへは入らない。次の「ルームマッチ」がこの名前で始まる。
    RoomSet,
    /// LANの「クライアント」のホストのアドレス（`Cmd::LanClient`）。
    LanClient,
    /// LANの「観戦」のホストのアドレス（`Cmd::LanWatch`）。
    LanWatch,
}

impl EditFor {
    fn is_lan(self) -> bool {
        matches!(self, EditFor::LanClient | EditFor::LanWatch)
    }

    fn field(self) -> ClipField {
        match self {
            EditFor::Name => ClipField::Name,
            EditFor::LanClient | EditFor::LanWatch => ClipField::Addr,
            EditFor::Wait | EditFor::Spectate | EditFor::RoomSet => ClipField::Room,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Menu {
    state: State,
    cursor: usize,
    shape: ShapeSel,
    /// サイドの希望。`None`なら「サイド」の項目を出さない。
    seat: Option<SeatWish>,
    /// 前のtickの入力ワード。
    prev: u16,
    /// 確認の枠で「はい」と答えた後ゲームへ渡すキャンセルの入力が残っているかどうか。
    pending_cancel: bool,
    /// ネットワークを開いている最中かどうか。最初の操作で開く。trueの間は「ネットワークの準備をしています」を出す。呼び手が毎tick設定する。
    opening: bool,
    /// ルームサーバーを使う項目を出すかどうかと今のルーム名。
    room: RoomItem,
    edit: RoomInput,
    edit_for: EditFor,
    edit_err: Option<RoomNameWhy>,
    /// 入力の画面に出す1行の知らせ（使えない文字を捨てた・コピーと貼り付けの結果）。次に何か受けると消える。
    edit_notice: Option<EditNotice>,
    /// 結果を待っているコピー・貼り付け。入力の画面を開くたびに消す。前の画面で頼んだ貼り付けが今の欄に入らないようにするため。
    clip_wait: Option<ClipWait>,
    /// 最後に頼んだコピー・貼り付けの番号。
    clip_id: u32,
    /// 直前に受けたコピー・貼り付けのキーと同じキーを自動繰り返しとみなす残りのtick数。
    clip_key: Option<(Edit, u32)>,
    /// 打たれた文字を受け取ってよいかどうか。
    /// 画面を開いたときはfalse。決定のビット（`DECIDE_BITS`）が0のtickを1回見たらtrueにする。
    /// 画面を開いた決定のキー（ZやEnter）は文字としても届く。離すまでに届く文字は捨てる。
    text_armed: bool,
    /// ウィンドウから文字を受け取れないかどうか。呼び手が設定する。trueなら入力の画面に断りの行を出す。
    text_unavailable: bool,
    /// `Some`の間は押したキーを無視する。キーが全部離れるか`CLOSE_MAX_TICKS`に達すると終わる。中身は待ったtick数。
    /// 文字の入力を決定したEnterは入力ワードにも遅れて届く。無視しないと戻った先の項目をもう一度決定してしまう。
    quiet: Option<u32>,
    /// 今のプレイヤー名。`None`なら「プレイヤー名」の項目を出さない。
    /// iniの名前に使えない文字があれば`?`に直した表示用の形で持つ（`NameBuf::lossy`）。
    name: Option<NameBuf>,
    name_edit: NameInput,
    name_err: Option<NameWhy>,
    /// LANのホストのアドレスの入力の初めの値。決定するたびにそのアドレスに替える。
    lan_addr: AddrBuf,
    addr_edit: AddrInput,
    addr_err: Option<AddrWhy>,
    /// 自分のPCのVPNのネットワーク。打ったアドレスがこの中ならLANのアドレスとして受ける。
    vpn: VpnSet,
    /// 画面の言語。「言語」の行で変えると自分で更新して`Cmd::Lang`を返す。
    lang: Lang,
    /// 次のtickでカーソルを初めの項目に合わせるかどうか。画面を開いたときにtrueにする。合わせる項目は`settled_cursor`が決める。
    home: bool,
    /// 入口のメニューで最後に決定した接続の項目（`Item::starts_link`）。次に開いたときのカーソルをここに合わせる。覚えるのは起動している間だけ。
    last: Option<Item>,
    /// 開いたときのカーソルを「設定」に合わせるかどうか。起動して最初に開いたときにプレイヤー名が既定のままならtrue。
    land_on_settings: bool,
    /// 一度でも開いた（`open`を呼んだ）かどうか。
    opened_before: bool,
    /// 前のtickにカーソルが指していた項目。行が増減しても同じ項目を指し続けるために覚える。
    at: Option<Item>,
    /// 観戦の「ランダムマッチ」の一覧のカーソルと表示の先頭の行の番号。
    watch_sel: WatchSel,
    watch_top: usize,
    /// ルーム名ごとの一覧を使うかどうか。falseなら「ルームマッチ」の決定ですぐ`Cmd::Room`か`Cmd::Spectate`を返す。
    use_lobby: bool,
    /// ルーム名ごとの一覧の画面の状態。対戦か観戦か・打ったルーム名・カーソル・表示の先頭の行。
    lobby_kind: LobbyKind,
    lobby_name: RoomBuf,
    lobby_sel: LobbySel,
    lobby_top: usize,
    /// 自分が一覧に載せて待っているルーム。この行は灰色にして選べないようにする。
    own_lobby: Option<LobbyRoom>,
    /// 最初の一覧が届いたかどうか。
    /// 対戦で最初の一覧が空なら画面を出さずに募集する。入室に失敗して戻ったときはtrueにしておき、募集しない。
    lobby_seen: bool,
    /// 入室に失敗して戻った警告の行を出すかどうか。カーソルを動かすか画面を出ると消す。
    lobby_gone: bool,
    /// LANの待機で自分のアドレスが`LAN_VISIBLE`個を超えたときのカーソルと表示の先頭の行。
    /// `lan_row`はカーソルが指すアドレスの行。`None`ならカーソルは項目の側にある。
    lan_row: Option<usize>,
    lan_top: usize,
    /// iniの読めない行の注意。ほかに状況の行がない間だけメニューの下に出す。
    ini_notice: Option<IniNotice>,
    /// 見つかった新しいバージョン。メニューの一番下に出す。
    update: Found,
}

/// 観戦の「ランダムマッチ」の一覧のカーソル。番号でなく行の中身で覚える。一覧が入れ替わっても別の行を選ばないようにするため。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchSel {
    /// まだ動かしていない。選べる最初の行を指す。なければ「もどる」。
    Auto,
    /// 試合の行。観戦用のルームのハッシュで覚える。
    Row([u8; 8]),
    Back,
}

/// ルーム名ごとの一覧を対戦と観戦のどちらのために開いたか。観戦では「対戦を募集する」を出さず、待機中の行は選べない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LobbyKind {
    Play,
    Watch,
}

/// ルーム名ごとの一覧のカーソル。`WatchSel`と同じ理由で行の中身で覚える。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LobbySel {
    /// まだ動かしていない。選べる最初の行を指す。なければ「対戦を募集する」、それもなければ「もどる」。
    Auto,
    /// 待機中の行（割り当てのルームで覚える）。
    Wait(LobbyRoom),
    /// 試合中の行（観戦用のルームのハッシュで覚える）。
    Play([u8; 8]),
    Create,
    Back,
}

/// 一覧の画面に一度に出す行の数。超える分はスクロールし、上下に「ほか N 件」を出す。
pub const WATCH_VISIBLE: usize = 8;
/// 一覧の1行で名前1つに使う幅（文字）。超える名前は切る。
const WATCH_NAME_CELLS: usize = 12;
/// 観戦で試合中のペアがないときの文に出すルーム名の文字数の上限。英語の文が枠の幅に収まる長さ。
const LOBBY_NONE_NAME_MAX: usize = 22;

/// 項目の数の上限。いちばん多いのは入口のメニューの13（待ちの間は7、設定の画面は6）。余裕を2つ足した。
const ITEMS_MAX: usize = 15;

type Items = ([Item; ITEMS_MAX], usize);

/// メニューの行の数の上限（隙間の行も数える）。検査がいちばん行の多い画面を探し、この値と同じかどうかを見る。
/// いちばん多いのは何も待っていないときの入口のメニュー: 見出し4・項目13・隙間4・状況3とその前後の隙間2・キーの説明1で27行。
/// 待ちの間は最大19行、設定の画面は最大14行。
/// 枠の高さが画面の480画素に収まるかどうかも同じ検査が見る。
pub const MENU_ROWS: usize = 27;
/// 状況の行の数の上限。
const STATUS_ROWS: usize = 5;

#[derive(Debug, Clone, Copy)]
pub struct MenuRows {
    pub lines: [LineBuf; MENU_ROWS],
    pub styles: [RowStyle; MENU_ROWS],
    pub len: usize,
}

impl MenuRows {
    pub fn new() -> MenuRows {
        MenuRows {
            lines: [LineBuf::new(); MENU_ROWS],
            styles: [RowStyle::Normal; MENU_ROWS],
            len: 0,
        }
    }

    fn next(&mut self, style: RowStyle) -> &mut LineBuf {
        let i = self.len.min(MENU_ROWS - 1);
        if self.len < MENU_ROWS {
            self.len += 1;
        }
        if let Some(s) = self.styles.get_mut(i) {
            *s = style;
        }
        self.lines[i].clear();
        &mut self.lines[i]
    }

    /// 選べる行を足し、行頭のカーソルの印まで書く。`idle`はカーソルがないときの色。
    fn item(&mut self, selected: bool, idle: RowStyle) -> &mut LineBuf {
        let line = self.next(if selected { RowStyle::Selected } else { idle });
        line.push_str(if selected { "> " } else { "  " });
        line
    }

    /// 字下げした注の行。
    fn note(&mut self, style: RowStyle, text: &str) {
        self.next(style).push_str("  ").push_str(text);
    }
}

impl Default for MenuRows {
    fn default() -> Self {
        MenuRows::new()
    }
}

impl Menu {
    /// `ini`は「同期方式」と「ディレイ」の初めの値。
    pub fn new(ini: Shape) -> Menu {
        Menu {
            state: State::Closed,
            cursor: 0,
            shape: ShapeSel::from_ini(ini),
            seat: None,
            prev: 0,
            pending_cancel: false,
            opening: false,
            room: RoomItem::Off,
            edit: RoomInput::default(),
            edit_for: EditFor::Wait,
            edit_err: None,
            edit_notice: None,
            clip_wait: None,
            clip_id: 0,
            clip_key: None,
            text_armed: false,
            text_unavailable: false,
            quiet: None,
            name: None,
            name_edit: NameInput::default(),
            name_err: None,
            lan_addr: AddrBuf::new(),
            addr_edit: AddrInput::default(),
            addr_err: None,
            vpn: VpnSet::NONE,
            lang: Lang::default(),
            home: false,
            land_on_settings: false,
            opened_before: false,
            last: None,
            at: None,
            watch_sel: WatchSel::Auto,
            watch_top: 0,
            use_lobby: false,
            lobby_kind: LobbyKind::Play,
            lobby_name: RoomBuf::new(),
            lobby_sel: LobbySel::Auto,
            lobby_top: 0,
            own_lobby: None,
            lobby_seen: false,
            lobby_gone: false,
            lan_row: None,
            lan_top: 0,
            ini_notice: None,
            update: Found::None,
        }
    }

    pub fn set_update(&mut self, found: Found) {
        self.update = found;
    }

    /// 自分が一覧に載せて待っているルームを設定する（待っていなければ`None`）。呼び手は一覧の画面の間は毎tick呼ぶ。
    pub fn set_own_lobby(&mut self, room: Option<LobbyRoom>) {
        self.own_lobby = room;
    }

    pub fn with_ini_notice(mut self, notice: Option<IniNotice>) -> Menu {
        self.ini_notice = notice;
        self
    }

    pub fn with_lang(mut self, lang: Lang) -> Menu {
        self.lang = lang;
        self
    }

    /// LANのホストのアドレスの入力の初めの値を設定する。渡すのは前回打ったアドレス（iniの`lan_host`）。
    pub fn with_lan_addr(mut self, addr: AddrBuf) -> Menu {
        self.lan_addr = addr;
        self
    }

    /// 自分のPCのVPNのネットワークを設定する。打ったアドレスをLANのアドレスとして受けるかどうかの判定に使う。
    pub fn set_vpn(&mut self, vpn: VpnSet) {
        self.vpn = vpn;
    }

    /// LANのホストのアドレスを打つ画面かどうか。呼び手はこの間だけVPNのネットワークを調べて`set_vpn`に渡す。
    pub fn wants_lan_addr(&self) -> bool {
        self.state == State::RoomName && self.edit_for.is_lan()
    }

    pub fn lang(&self) -> Lang {
        self.lang
    }

    pub fn with_seat(mut self, wish: SeatWish) -> Menu {
        self.seat = Some(wish);
        self
    }

    pub fn seat(&self) -> Option<SeatWish> {
        self.seat
    }

    pub fn with_player_name(mut self, name: NameBuf) -> Menu {
        self.name = Some(name);
        self
    }

    pub fn with_room(mut self, room: RoomItem) -> Menu {
        self.room = room;
        self
    }

    /// ルーム名ごとの一覧を使うかどうかを設定する。初めはfalse。
    pub fn with_lobby(mut self, on: bool) -> Menu {
        self.use_lobby = on;
        self
    }

    pub fn set_text_available(&mut self, ok: bool) {
        self.text_unavailable = !ok;
    }

    /// 文字の入力の画面かどうか。呼び手はこの間だけウィンドウに打たれた文字をためる。
    pub fn wants_text(&self) -> bool {
        self.state == State::RoomName
    }

    fn room_initial(&self) -> RoomBuf {
        match self.room {
            RoomItem::On(b) => b,
            RoomItem::Off => RoomBuf::new(),
        }
    }

    /// 文字の入力の画面を開く。欄の中身とエラーの行は呼び手が設定する。
    fn open_input(&mut self, for_: EditFor) {
        self.state = State::RoomName;
        self.edit_for = for_;
        self.edit_notice = None;
        self.clip_wait = None;
        self.clip_key = None;
        self.text_armed = false;
    }

    fn begin_room_input(&mut self, for_: EditFor) {
        self.open_input(for_);
        self.edit = RoomInput::new(self.room_initial());
        self.edit_err = None;
    }

    /// 「ルームマッチ」を決定したときの処理。
    /// ルーム名が決まっていればその名前で始める（一覧を使うなら一覧の画面を開く）。空か使えない文字があれば入力の画面を開く。
    fn start_room(&mut self, for_: EditFor) -> Option<Cmd> {
        match self.room {
            RoomItem::On(name) if name.parse().is_ok() => match for_ {
                EditFor::Wait | EditFor::Spectate if self.use_lobby => {
                    self.begin_lobby(for_, name);
                    None
                }
                EditFor::Spectate => Some(Cmd::Spectate(name)),
                EditFor::Wait
                | EditFor::Name
                | EditFor::RoomSet
                | EditFor::LanClient
                | EditFor::LanWatch => Some(Cmd::Room(name)),
            },
            RoomItem::On(_) | RoomItem::Off => {
                self.begin_room_input(for_);
                None
            }
        }
    }

    fn begin_addr_input(&mut self, for_: EditFor) {
        self.open_input(for_);
        self.addr_edit = AddrInput::new(self.lan_addr);
        self.addr_err = None;
    }

    fn begin_name_input(&mut self) {
        self.open_input(EditFor::Name);
        let now = self.name.unwrap_or_default();
        self.name_edit = NameInput::new(if now.is_editable() {
            now
        } else {
            NameBuf::new()
        });
        self.name_err = None;
    }

    fn clear_edit_errors(&mut self) {
        self.edit_err = None;
        self.name_err = None;
        self.addr_err = None;
    }

    /// 文字の入力の画面を閉じて元の画面へ戻る。
    fn end_room_input(&mut self) {
        self.state = if self.edit_for == EditFor::Name {
            State::Settings
        } else {
            State::Open
        };
        self.quiet = Some(0);
    }

    fn enter_settings(&mut self) {
        self.state = State::Settings;
        self.home = true;
        self.land_on_settings = false;
        self.at = None;
        self.cursor = 0;
    }

    /// 設定の画面から入口のメニューへ戻る。カーソルは「設定」の行に置く。
    fn leave_settings(&mut self) {
        self.state = State::Open;
        self.home = false;
        self.at = Some(Item::Settings);
    }

    /// プレイヤー名が既定のままかどうか。「プレイヤー名」の項目を出さない実行では決める場所がないのでfalse。
    fn name_is_default(&self) -> bool {
        self.name.is_some_and(|n| n.is_default())
    }

    /// 確認の枠「対戦から抜けますか？」を開く。接続した後に前の画面へ戻ろうとしたキャンセルの入力を呼び手がゲームへ渡さずに飲み込んだときに呼ぶ。
    /// 初めのカーソルは「いいえ」。間違えて決定しても何も起きない。
    /// `held`は今の入力ワード。押したままのキーを押した瞬間と読まないために渡す。
    pub fn open_confirm(&mut self, held: u16) {
        self.state = State::Confirm;
        self.cursor = 1;
        self.prev = held;
        self.pending_cancel = false;
    }

    #[cfg(test)]
    fn is_confirm(&self) -> bool {
        self.state == State::Confirm
    }

    pub fn has_pending_cancel(&self) -> bool {
        self.pending_cancel
    }

    pub fn take_pending_cancel(&mut self) -> bool {
        core::mem::take(&mut self.pending_cancel)
    }

    pub fn set_opening(&mut self, on: bool) {
        self.opening = on;
    }

    /// 入口のメニューを開く。「妖怪 対 妖怪」の決定を検出したとき（`ui_entry::leaks`）に呼ぶ。`held`は`open_confirm`と同じ。
    pub fn open(&mut self, held: u16) {
        self.state = State::Open;
        self.cursor = 0;
        self.home = true;
        self.land_on_settings = !self.opened_before && self.name_is_default();
        self.opened_before = true;
        self.at = None;
        self.prev = held;
        self.pending_cancel = false;
        self.quiet = None;
        self.lan_row = None;
        self.lan_top = 0;
    }

    pub fn is_active(&self) -> bool {
        self.state != State::Closed
    }

    /// 入口のメニューかその先の画面を開いているかどうか。確認の枠と閉じている途中は含まない。
    /// 接続した瞬間にtrueなら呼び手は自分が「妖怪 対 妖怪」を選んだとみなす。
    pub fn is_open(&self) -> bool {
        matches!(
            self.state,
            State::Open | State::Settings | State::RoomName | State::WatchList | State::Lobby
        )
    }

    pub fn shape(&self) -> ShapeSel {
        self.shape
    }

    /// `auto`がtrueならディレイの初めの値をautoにする。iniの`delay`がautoか書いていないときに使う。
    /// メニューで変えたことにはしない。監視の処理へ指示は出さず名乗る形もiniのまま。
    pub fn with_start_auto(mut self, auto: bool) -> Menu {
        if auto {
            self.shape.delay = DelayChoice::Auto;
        }
        self
    }

    pub fn reset(&mut self) {
        self.state = State::Closed;
        self.pending_cancel = false;
        self.quiet = None;
    }

    /// 今の画面と状態で出す項目の並びと数。
    fn items(&self, conn: Conn, state: CodeState) -> Items {
        let mut v = [Item::Back; ITEMS_MAX];
        if conn != Conn::Waiting {
            return (v, 1);
        }
        let mut n = 0;
        let mut push = |it: Item| {
            if let Some(s) = v.get_mut(n) {
                *s = it;
                n += 1;
            }
        };
        // プレイヤー名とサイドは何も待っていない間だけ出す。待ちの途中で変えてもその待ちには効かない。
        let idle = state == CodeState::Idle && !self.opening;
        // 設定の画面は待ちの間も開ける。
        if self.state == State::Settings {
            if self.name.is_some() && idle {
                push(Item::Name);
            }
            if self.seat.is_some() && idle {
                push(Item::Seat);
            }
            push(Item::Format);
            push(Item::Delay);
            push(Item::Lang);
            push(Item::Back);
            return (v, n);
        }
        // LANの待ちと接続の途中。待ちを動かしたまま別の方法の接続を始められないように項目を絞る。
        if state.is_lan() {
            push(Item::Settings);
            push(Item::Cancel);
            push(Item::Back);
            return (v, n);
        }
        // 観戦の待ちの間。ほかの項目は観戦者のセッションでは使えない。
        if state.is_spectate_busy() {
            push(Item::SpectateCancel);
            return (v, n);
        }
        if state == CodeState::SpectateIdle {
            if self.room != RoomItem::Off {
                push(Item::SpectateRandom);
                push(Item::Spectate);
            }
            push(Item::SpectateCode);
            push(Item::LanWatch);
            push(Item::Back);
            return (v, n);
        }
        // 対戦の2つは待っている間も出し、選び直せるようにする。
        // 観戦とLANは待っている間は出さない。待ちを動かしたまま観戦者のセッションに替わるのを防ぐためと枠を480画素の画面に収めるため。
        if self.room != RoomItem::Off {
            push(Item::Random);
            push(Item::Room);
            if idle {
                push(Item::RoomName);
            }
            if state == CodeState::Idle {
                push(Item::SpectateRandom);
                push(Item::Spectate);
            }
        }
        push(Item::Create);
        push(Item::Paste);
        // 観戦コードとLANはルームサーバーを使わない。サーバーに接続できないときの代わりになるので`room_server`がなくても出す。
        if state == CodeState::Idle {
            push(Item::SpectateCode);
        }
        // LANは自分でネットワークを開く。ほかの操作で開いている最中は出さず、開き終わるのを待つ。
        if idle {
            push(Item::LanHost);
            push(Item::LanClient);
            push(Item::LanWatch);
        }
        push(Item::Settings);
        if state != CodeState::Idle {
            push(Item::Cancel);
        }
        push(Item::Back);
        (v, n)
    }

    /// 今の項目の並びでのカーソルの位置。
    /// - 開いた直後: 前回決定した接続の項目。`land_on_settings`なら「設定」。並びになければ先頭
    /// - その後: 前のtickに指していた項目。行が増減しても同じ項目を指す。項目が消えたら元の位置の近く
    fn settled_cursor(&self, items: &Items) -> usize {
        let (list, n) = items;
        let last = n.saturating_sub(1);
        if self.home {
            let want = if self.land_on_settings {
                Some(Item::Settings)
            } else {
                self.last
            };
            return want
                .and_then(|w| list.iter().take(*n).position(|&it| it == w))
                .unwrap_or(0);
        }
        if let Some(at) = self.at
            && let Some(i) = list.iter().take(*n).position(|&it| it == at)
        {
            return i;
        }
        self.cursor.min(last)
    }

    /// 一覧を渡さない`tick_with`。一覧の画面を使わない検査用。
    pub fn tick(&mut self, i: &TickIn) -> TickOut {
        self.tick_with(i, &WatchSnapshot::EMPTY, &LobbySnapshot::EMPTY)
    }

    /// 押下を無視する間（`quiet`）は0、それ以外は`pressed`を返す。
    fn take_quiet(&mut self, word: u16, pressed: u16) -> u16 {
        match self.quiet {
            Some(n) => {
                self.quiet = if word == 0 || n >= CLOSE_MAX_TICKS {
                    None
                } else {
                    Some(n + 1)
                };
                0
            }
            None => pressed,
        }
    }

    /// メニューを1 tick進める。
    /// `watch`は観戦の「ランダムマッチ」の一覧、`lobby`はルーム名ごとの一覧。どちらもその一覧の画面の間だけ使う。
    pub fn tick_with(
        &mut self,
        i: &TickIn,
        watch: &WatchSnapshot,
        lobby: &LobbySnapshot,
    ) -> TickOut {
        let word = i.word;
        let pressed = word & !self.prev;
        self.prev = word;
        let mut out = TickOut::hold();
        // 開いている間に接続したら閉じる。
        if self.is_open() && i.conn.is_linked() {
            self.state = State::Closing(0);
            return out;
        }
        match self.state {
            State::Closed => return TickOut::default(),
            State::Lobby => {
                let pressed = self.take_quiet(word, pressed);
                self.tick_lobby(pressed, lobby, &mut out);
            }
            State::WatchList => self.tick_watch_list(pressed, watch.rows(), &mut out),
            State::Closing(n) => {
                self.state = if word == 0 || n >= CLOSE_MAX_TICKS {
                    State::Closed
                } else {
                    State::Closing(n + 1)
                };
            }
            State::Confirm => {
                if !i.conn.is_linked() {
                    self.state = State::Closing(0);
                    return out;
                }
                if pressed & CANCEL_BITS != 0 {
                    out.answer = Some(Answer::Stay);
                    self.state = State::Closing(0);
                } else if pressed & (keys::UP | keys::DOWN) != 0 {
                    self.cursor = usize::from(self.cursor == 0);
                } else if pressed & DECIDE_BITS != 0 {
                    if self.cursor == 0 {
                        out.answer = Some(Answer::Leave);
                        self.pending_cancel = true;
                    } else {
                        out.answer = Some(Answer::Stay);
                    }
                    self.state = State::Closing(0);
                }
            }
            State::RoomName => {
                // Escでやめる（パッドのEscのボタンも同じ）。ZとXは文字として打つので決定にもキャンセルにもしない。
                // 同じtickにEscと文字が来たらEscを優先する。
                if pressed & keys::ESC != 0 {
                    self.end_room_input();
                    return out;
                }
                self.clip_tick();
                // 決定のキーを離したtickに届く文字は押している間に打たれたものかもしれない。次のtickから受け取る。
                let armed = self.text_armed;
                if word & DECIDE_BITS == 0 {
                    self.text_armed = true;
                }
                if !armed {
                    return out;
                }
                for &unit in i.text.as_slice() {
                    let edit = match self.edit_for {
                        EditFor::Name => self.name_edit.feed(unit),
                        EditFor::LanClient | EditFor::LanWatch => self.addr_edit.feed(unit),
                        EditFor::Wait | EditFor::Spectate | EditFor::RoomSet => {
                            self.edit.feed(unit)
                        }
                    };
                    if matches!(edit, Edit::Copy | Edit::Paste) {
                        self.ask_clip(edit, &mut out);
                        continue;
                    }
                    // 貼り付けの結果を待つ間は決定しない。貼り付けで置き換わる前の中身で決定してしまうため。
                    if edit == Edit::Enter && self.paste_pending() {
                        continue;
                    }
                    // 前の知らせは次に何か受けたら消す。同じtickに続けて受けたら最後の結果だけが残る。
                    self.edit_notice = (edit == Edit::Rejected).then_some(EditNotice::Typed);
                    match edit {
                        Edit::Nothing | Edit::Rejected | Edit::Copy | Edit::Paste => {}
                        Edit::Changed => self.clear_edit_errors(),
                        Edit::Enter if self.edit_for.is_lan() => {
                            match self.addr_edit.text().parse_with(&self.vpn) {
                                Ok(addr) => {
                                    // 次に打つときの初めの値にする。
                                    self.lan_addr = addr.to_buf();
                                    out.cmd = Some(if self.edit_for == EditFor::LanClient {
                                        Cmd::LanClient(addr)
                                    } else {
                                        Cmd::LanWatch(addr)
                                    });
                                    self.end_room_input();
                                    return out;
                                }
                                Err(e) => self.addr_err = Some(e),
                            }
                        }
                        Edit::Enter if self.edit_for == EditFor::Name => {
                            match self.name_edit.text().parse() {
                                Ok(n) => {
                                    self.name = Some(n);
                                    out.cmd = Some(Cmd::Name(n));
                                    self.end_room_input();
                                    return out;
                                }
                                Err(e) => self.name_err = Some(e),
                            }
                        }
                        Edit::Enter => {
                            match self.edit.text().parse() {
                                Ok(decided) => {
                                    // 前後の空白を除いた名前を使う。iniにも空白が残らない。
                                    let name = RoomBuf::from_name(decided.as_str())
                                        .unwrap_or(*self.edit.text());
                                    // 次の「ルームマッチ」はこの名前で始まる。
                                    self.room = RoomItem::On(name);
                                    // 一覧を使うときはここでは`Cmd`を返さない。一覧の画面での決定が`Cmd`になる。
                                    if self.use_lobby
                                        && matches!(
                                            self.edit_for,
                                            EditFor::Wait | EditFor::Spectate
                                        )
                                    {
                                        self.begin_lobby(self.edit_for, name);
                                        return out;
                                    }
                                    out.cmd = match self.edit_for {
                                        // `Name`は上の分岐で処理が済んでいるのでここへは来ない。
                                        EditFor::Wait | EditFor::Name => Some(Cmd::Room(name)),
                                        // アドレスも上の分岐で済んでいる。
                                        EditFor::LanClient | EditFor::LanWatch => None,
                                        EditFor::Spectate => Some(Cmd::Spectate(name)),
                                        // 設定の「ルーム名」はルームへ入らない。決定した名前を覚えさせるだけ。
                                        EditFor::RoomSet => Some(Cmd::RoomSet(name)),
                                    };
                                    self.end_room_input();
                                    return out;
                                }
                                Err(e) => self.edit_err = Some(RoomNameWhy::of(e)),
                            }
                        }
                    }
                }
            }
            State::Open | State::Settings => {
                let pressed = self.take_quiet(word, pressed);
                let (items, n) = self.items(i.conn, i.note.state);
                self.cursor = self.settled_cursor(&(items, n));
                self.home = false;
                let cur = items.get(self.cursor).copied().unwrap_or(Item::Back);
                if pressed & CANCEL_BITS != 0 {
                    if self.state == State::Settings {
                        self.leave_settings();
                    } else {
                        self.state = State::Closing(0);
                    }
                    return out;
                }
                // LANのアドレスの行は項目の並びの次に回る。項目の先頭で↑、末尾で↓を押すと入る。アドレスの行では決定も左右も何もしない。
                let addrs = if self.state == State::Open {
                    lan_scroll_len(i.conn, &i.note)
                } else {
                    0
                };
                if addrs == 0 {
                    self.lan_row = None;
                }
                let on_addr = self.lan_row.is_some();
                if pressed & keys::UP != 0 && addrs > 0 && (on_addr || self.cursor == 0) {
                    self.lan_row = match self.lan_row {
                        None => Some(addrs - 1),
                        Some(0) => None,
                        Some(r) => Some(r - 1),
                    };
                    if self.lan_row.is_none() {
                        self.cursor = n.saturating_sub(1);
                    }
                    self.lan_top = lan_view(addrs, self.lan_row, self.lan_top);
                } else if pressed & keys::DOWN != 0
                    && addrs > 0
                    && (on_addr || self.cursor + 1 >= n)
                {
                    self.lan_row = match self.lan_row {
                        None => Some(0),
                        Some(r) if r + 1 < addrs => Some(r + 1),
                        Some(_) => None,
                    };
                    if self.lan_row.is_none() {
                        self.cursor = 0;
                    }
                    self.lan_top = lan_view(addrs, self.lan_row, self.lan_top);
                } else if on_addr {
                    // 決定・左右は何もしない。
                } else if pressed & keys::UP != 0 {
                    self.cursor = (self.cursor + n - 1) % n.max(1);
                } else if pressed & keys::DOWN != 0 {
                    self.cursor = (self.cursor + 1) % n.max(1);
                } else if pressed & (keys::LEFT | keys::RIGHT) != 0 {
                    let by: i8 = if pressed & keys::LEFT != 0 { -1 } else { 1 };
                    if cur == Item::Format {
                        let idx = FORMATS
                            .iter()
                            .position(|&m| m == self.shape.mode)
                            .unwrap_or(0);
                        let next = if by < 0 {
                            idx.saturating_sub(1)
                        } else {
                            (idx + 1).min(FORMATS.len() - 1)
                        };
                        if next != idx {
                            self.shape.mode = FORMATS[next];
                            self.shape.touched = true;
                            out.cmd = Some(Cmd::Shape(self.shape.pick(), self.shape.delay));
                        }
                    } else if cur == Item::Delay {
                        let next = self.shape.delay.step(by);
                        if next != self.shape.delay {
                            self.shape.delay = next;
                            self.shape.touched = true;
                            out.cmd = Some(Cmd::Shape(self.shape.pick(), self.shape.delay));
                        }
                    } else if cur == Item::Lang {
                        self.lang = self.lang.next();
                        out.cmd = Some(Cmd::Lang(self.lang));
                    } else if cur == Item::Seat
                        && let Some(now) = self.seat
                    {
                        let idx = SEATS.iter().position(|&w| w == now).unwrap_or(0);
                        let next = if pressed & keys::LEFT != 0 {
                            idx.saturating_sub(1)
                        } else {
                            (idx + 1).min(SEATS.len() - 1)
                        };
                        if next != idx {
                            self.seat = Some(SEATS[next]);
                            out.cmd = Some(Cmd::Seat(SEATS[next]));
                        }
                    }
                } else if pressed & DECIDE_BITS != 0 {
                    if cur.starts_link() {
                        self.last = Some(cur);
                    }
                    match cur {
                        Item::Random => out.cmd = Some(Cmd::Random),
                        Item::Room => out.cmd = self.start_room(EditFor::Wait),
                        Item::LanHost => out.cmd = Some(Cmd::LanHost),
                        Item::LanClient => self.begin_addr_input(EditFor::LanClient),
                        Item::LanWatch => self.begin_addr_input(EditFor::LanWatch),
                        Item::SpectateRandom => self.begin_watch_list(),
                        Item::SpectateCode => out.cmd = Some(Cmd::SpectateCode),
                        Item::Spectate => out.cmd = self.start_room(EditFor::Spectate),
                        Item::RoomName => self.begin_room_input(EditFor::RoomSet),
                        Item::Name => self.begin_name_input(),
                        Item::SpectateCancel => out.cmd = Some(Cmd::SpectateCancel),
                        Item::Create => out.cmd = Some(Cmd::Create),
                        Item::Paste => out.cmd = Some(Cmd::Paste),
                        Item::Cancel => out.cmd = Some(Cmd::Cancel),
                        Item::Settings => {
                            self.enter_settings();
                            return out;
                        }
                        Item::Back if self.state == State::Settings => {
                            self.leave_settings();
                            return out;
                        }
                        Item::Back => self.state = State::Closing(0),
                        Item::Format | Item::Delay | Item::Seat | Item::Lang => {}
                    }
                }
                self.at = items.get(self.cursor).copied();
            }
        }
        out
    }

    /// 一覧を渡さない`render_with`。一覧の画面を使わない検査用。
    pub fn render(&self, conn: Conn, note: &Note, now: u64, rows: &mut MenuRows) {
        self.render_with(
            conn,
            note,
            now,
            rows,
            &WatchSnapshot::EMPTY,
            &LobbySnapshot::EMPTY,
        );
    }

    /// 開いている画面の行を作る。毎tickか行が変わりうるときに呼ぶ。`now`はUNIX秒。`watch`と`lobby`は`tick_with`と同じ。
    pub fn render_with(
        &self,
        conn: Conn,
        note: &Note,
        now: u64,
        rows: &mut MenuRows,
        watch: &WatchSnapshot,
        lobby: &LobbySnapshot,
    ) {
        let lang = self.lang;
        rows.len = 0;
        if self.state == State::Lobby {
            self.render_lobby(rows, lobby);
            return;
        }
        if self.state == State::WatchList {
            self.render_watch_list(rows, watch);
            return;
        }
        if self.state == State::Confirm {
            rows.next(RowStyle::Title).push_str(T_LEAVE_TITLE.get(lang));
            rows.next(RowStyle::Normal);
            for (i, label) in [T_YES.get(lang), T_NO.get(lang)].into_iter().enumerate() {
                rows.item(i == self.cursor.min(1), RowStyle::Normal)
                    .push_str(label);
            }
            rows.next(RowStyle::Normal);
            rows.next(RowStyle::Hint).push_str(T_KEYS_CONFIRM.get(lang));
            return;
        }
        if self.state == State::RoomName {
            self.render_input(rows);
            return;
        }
        let (items, n) = self.items(conn, note.state);
        let cursor = self.settled_cursor(&(items, n));
        let addr_row = if self.state == State::Open {
            self.lan_row
        } else {
            None
        };
        let waiting_on = if conn == Conn::Waiting {
            wait_origin(note, now)
        } else {
            None
        };
        let mut group = None;
        for (i, item) in items.iter().take(n).enumerate() {
            if item.group() != group {
                group = item.group();
                match group {
                    Some(g) => {
                        if i > 0 {
                            rows.next(RowStyle::GapMedium);
                        }
                        rows.next(RowStyle::Title).push_str(g.text(lang));
                    }
                    // 見出しのない項目（設定・待機をやめる・もどるなど）の前は小さい隙間にする。枠を画面の高さに収めるため。
                    None if i > 0 => {
                        rows.next(RowStyle::GapSmall);
                    }
                    None => {}
                }
            }
            // 同じ見出しの「ラベル　値」の行は値の始まりをそろえる。
            let label_cells = items
                .iter()
                .take(n)
                .filter(|o| o.group() == item.group())
                .filter_map(|o| o.value_label())
                .map(|t| cells_of(t.get(lang)))
                .max()
                .unwrap_or(0);
            let line = rows.item(i == cursor && addr_row.is_none(), RowStyle::Normal);
            match item {
                Item::Random => {
                    line.push_str(T_RANDOM.get(lang));
                }
                Item::Room => {
                    line.push_str(T_ROOM.get(lang));
                }
                Item::SpectateRandom => {
                    line.push_str(T_RANDOM.get(lang));
                }
                Item::SpectateCode => {
                    line.push_str(T_SPECTATE_CODE_PASTE.get(lang));
                }
                Item::Spectate => {
                    line.push_str(T_ROOM.get(lang));
                }
                Item::SpectateCancel => {
                    line.push_str(T_SPECTATE_CANCEL.get(lang));
                }
                Item::Create => {
                    line.push_str(T_CREATE.get(lang));
                }
                Item::Paste => {
                    line.push_str(
                        if matches!(note.state, CodeState::Offered | CodeState::Linking) {
                            T_PASTE_REPLY.get(lang)
                        } else {
                            T_PASTE.get(lang)
                        },
                    );
                }
                Item::Format => {
                    push_choice(line, lang, T_FORMAT, label_cells, |l| {
                        l.push_str(self.shape.mode_text(lang));
                    });
                }
                Item::Delay => {
                    push_choice(line, lang, T_DELAY_ROW, label_cells, |l| {
                        self.shape.delay_text(l, lang);
                    });
                }
                Item::Seat => {
                    push_choice(line, lang, T_SEAT, label_cells, |l| {
                        l.push_str(seat_text(self.seat.unwrap_or(SeatWish::P1), lang));
                    });
                }
                Item::Lang => {
                    push_choice(line, lang, T_LANG, label_cells, |l| {
                        l.push_str(
                            match self.lang {
                                Lang::Ja => T_LANG_JA,
                                Lang::En => T_LANG_EN,
                            }
                            .get(lang),
                        );
                    });
                }
                Item::Name => {
                    push_label(line, lang, T_NAME, label_cells);
                    line.push_str(self.name.unwrap_or_default().as_str());
                }
                Item::RoomName => {
                    push_label(line, lang, T_ROOM_NAME, label_cells);
                    let name = self.room_initial();
                    line.push_str(if name.is_empty() {
                        T_ROOM_UNSET.get(lang)
                    } else {
                        name.as_str()
                    });
                }
                Item::Cancel => {
                    line.push_str(T_CANCEL.get(lang));
                }
                Item::Back => {
                    line.push_str(T_BACK.get(lang));
                }
                Item::LanHost => {
                    line.push_str(T_LAN_HOST.get(lang));
                }
                Item::LanClient => {
                    line.push_str(T_LAN_CLIENT.get(lang));
                }
                Item::LanWatch => {
                    line.push_str(T_LAN_WATCH.get(lang));
                }
                Item::Settings => match self.name {
                    Some(name) => {
                        push_label(line, lang, T_GROUP_SETTINGS, label_cells);
                        line.push_str(name.as_str());
                    }
                    None => {
                        line.push_str(T_GROUP_SETTINGS.get(lang));
                    }
                },
            }
            if let Some((from, secs)) = waiting_on
                && from == *item
            {
                line.push_str(T_WAITING_MARK.get(lang)).push_clock(secs);
            }
        }
        let mut status = [LineBuf::new(); STATUS_ROWS];
        let mut warn = [false; STATUS_ROWS];
        let mut k = status_lines(conn, note, now, self.opening, lang, &mut status, &mut warn);
        // iniの注意と名前の案内はほかに状況の行がないときだけ出す。
        if k == 0 {
            if let Some(n) = &self.ini_notice {
                k = n.lines(lang, &mut status);
                warn.iter_mut().take(k).for_each(|w| *w = true);
            }
            // プレイヤー名が既定のままの間は入口のメニューに案内を出し続ける。
            if conn == Conn::Waiting
                && self.state != State::Settings
                && self.name_is_default()
                && let (Some(l), Some(w)) = (status.get_mut(k), warn.get_mut(k))
            {
                l.clear().push_str(T_NAME_FIRST.get(lang));
                *w = false;
                k += 1;
            }
        }
        if k > 0 {
            rows.next(RowStyle::GapMedium);
            for (l, w) in status.iter().zip(warn).take(k) {
                let style = if w { RowStyle::Warn } else { RowStyle::Normal };
                rows.next(style).push_str(l.as_str());
            }
            // スクロールしても枠の高さが変わらないよう上下の「ほか N 件」の行は0件でも空のまま残す。
            let n = lan_scroll_len(conn, note);
            if n > 0 {
                let top = lan_view(n, addr_row, self.lan_top);
                push_more(rows.next(RowStyle::Hint), lang, T_WATCH_MORE_UP, top);
                for (i, ip) in note.lan_ips.iter().enumerate().skip(top).take(LAN_VISIBLE) {
                    let line = rows.item(addr_row == Some(i), RowStyle::Normal);
                    push_lan_addr(line, ip, note.lan_port, note.lan_tools[i], lang);
                }
                let below = n.saturating_sub(top + LAN_VISIBLE);
                push_more(rows.next(RowStyle::Hint), lang, T_WATCH_MORE_DOWN, below);
            }
        }
        rows.next(RowStyle::GapMedium);
        rows.next(RowStyle::Hint).push_str(T_KEYS.get(lang));
        // 行が多くて枠が画面の高さに近いときは出さない。
        let mut notice = [LineBuf::new(); UPDATE_NOTICE_LINES];
        if rows.len + 1 + UPDATE_NOTICE_LINES <= MENU_ROWS {
            let k = update_notice_lines(self.update, lang, &mut notice);
            if k > 0 {
                rows.next(RowStyle::GapMedium);
                for l in notice.iter().take(k) {
                    rows.next(RowStyle::Notice).push_str(l.as_str());
                }
            }
        }
    }

    /// 文字の入力の画面の行を作る。打つものによって題・ラベル・打った文字・決定を断った理由・説明の文が違う。
    fn render_input(&self, rows: &mut MenuRows) {
        let lang = self.lang;
        let title = rows.next(RowStyle::Title);
        let (label, text, [dropped, no_keys_next, hint]) = match self.edit_for {
            EditFor::LanClient | EditFor::LanWatch => {
                title
                    .push_str(T_GROUP_LAN.get(lang))
                    .push_str(T_WATCH_DASH.get(lang))
                    .push_str(if self.edit_for == EditFor::LanClient {
                        T_LAN_CLIENT.get(lang)
                    } else {
                        T_LAN_WATCH.get(lang)
                    });
                (
                    T_LAN_ADDR_LABEL,
                    self.addr_edit.text().as_str(),
                    [
                        T_LAN_ADDR_DROPPED,
                        T_NAME_INPUT_NO_KEYS_NEXT,
                        T_LAN_ADDR_KEYS,
                    ],
                )
            }
            EditFor::Name => {
                title.push_str(T_NAME.get(lang));
                (
                    T_NAME_INPUT_LABEL,
                    self.name_edit.text().as_str(),
                    [
                        T_NAME_INPUT_DROPPED,
                        T_NAME_INPUT_NO_KEYS_NEXT,
                        T_NAME_INPUT_KEYS,
                    ],
                )
            }
            EditFor::Wait | EditFor::Spectate | EditFor::RoomSet => {
                title.push_str(
                    match self.edit_for {
                        EditFor::Spectate => T_SPECTATE,
                        EditFor::RoomSet => T_ROOM_NAME,
                        _ => T_ROOM,
                    }
                    .get(lang),
                );
                (
                    T_ROOM_INPUT_LABEL,
                    self.edit.text().as_str(),
                    [
                        T_ROOM_INPUT_DROPPED,
                        T_ROOM_INPUT_NO_KEYS_NEXT,
                        T_ROOM_INPUT_KEYS,
                    ],
                )
            }
        };
        rows.next(RowStyle::Normal);
        rows.next(RowStyle::Selected)
            .push_str(label.get(lang))
            .push_str(text)
            .push_str(T_ROOM_CURSOR.get(lang));
        match self.edit_for {
            EditFor::LanClient | EditFor::LanWatch => {
                if let Some(why) = self.addr_err {
                    rows.next(RowStyle::Warn).push_str(
                        match why {
                            AddrWhy::Empty => T_LAN_ADDR_EMPTY,
                            AddrWhy::Form => T_LAN_ADDR_FORM,
                            AddrWhy::Port => T_LAN_ADDR_PORT,
                            AddrWhy::NotLan => T_LAN_ADDR_NOT_LAN,
                        }
                        .get(lang),
                    );
                }
            }
            EditFor::Name => {
                if self.name_err.is_some() {
                    rows.next(RowStyle::Warn)
                        .push_str(T_NAME_INPUT_EMPTY.get(lang));
                }
            }
            EditFor::Wait | EditFor::Spectate | EditFor::RoomSet => {
                if let Some(why) = self.edit_err {
                    room_name_why_line(rows.next(RowStyle::Warn), lang, why);
                }
            }
        }
        if let Some(n) = self.edit_notice {
            let line = rows.next(RowStyle::Warn);
            n.push_to(line, lang, self.edit_for.field(), dropped);
        }
        if self.text_unavailable {
            rows.next(RowStyle::Warn)
                .push_str(T_ROOM_INPUT_NO_KEYS.get(lang));
            rows.next(RowStyle::Warn).push_str(no_keys_next.get(lang));
        }
        rows.next(RowStyle::Normal);
        rows.next(RowStyle::Hint).push_str(hint.get(lang));
    }
}

/// 「▲ ほか N 件」の中身を書く。0件なら何も書かない。枠の高さを変えないために呼び手は0件でも空の行を残す。
fn push_more(line: &mut LineBuf, lang: Lang, open: Tx, count: usize) {
    if count > 0 {
        line.push_str("  ")
            .push_str(open.get(lang))
            .push_u32(count as u32)
            .push_str(T_WATCH_MORE_CLOSE.get(lang));
    }
}

/// LANの待機でスクロールさせるアドレスの数。`LAN_VISIBLE`以下ならスクロールしないので0。
fn lan_scroll_len(conn: Conn, note: &Note) -> usize {
    let n = usize::from(note.lan_n);
    if conn == Conn::Waiting && note.state == CodeState::LanWaiting && n > LAN_VISIBLE {
        n
    } else {
        0
    }
}

/// アドレスの表示の先頭の行。カーソルの行`row`が見える範囲に入るように`top`を動かす。
fn lan_view(n: usize, row: Option<usize>, top: usize) -> usize {
    let mut top = top.min(n.saturating_sub(LAN_VISIBLE));
    if let Some(r) = row {
        if r < top {
            top = r;
        } else if r >= top + LAN_VISIBLE {
            top = r + 1 - LAN_VISIBLE;
        }
    }
    top
}

/// 待ちを始めた項目と待った秒数。その行の右に「待機中 0:42」を出す。秒数は左上の行と同じ。
/// 観戦の項目は待ちの間は出ないので対象にしない。
fn wait_origin(note: &Note, now: u64) -> Option<(Item, u64)> {
    match note.state {
        CodeState::RoomJoining | CodeState::RoomWaiting | CodeState::RoomLinking => {
            let from = if note.random {
                Item::Random
            } else {
                Item::Room
            };
            Some((from, room_waited(note, now)))
        }
        CodeState::Offered | CodeState::Linking => Some((Item::Create, times(note, now).0)),
        CodeState::Replied => Some((Item::Paste, times(note, now).0)),
        CodeState::LanWaiting => Some((Item::LanHost, room_waited(note, now))),
        CodeState::Idle
        | CodeState::LanLinking
        | CodeState::SpectateJoining
        | CodeState::SpectateWaiting
        | CodeState::SpectateLinking
        | CodeState::SpectateIdle => None,
    }
}

/// 「ラベル」を書き、同じ見出しでいちばん長いラベル（`widest`枠）の幅まで空白で埋めて区切りを足す。
/// 全角のラベルは全角の空白（2枠）、半角のラベルは半角の空白（1枠）で埋める。
/// 空白が文字と同じ幅で進むのでゲームの文字（半角9画素）でもGDIの文字（半角7画素）でも値の始まりがそろう。
fn push_label(line: &mut LineBuf, lang: Lang, label: Tx, widest: u32) {
    let text = label.get(lang);
    line.push_str(text);
    let gap = widest.saturating_sub(cells_of(text));
    if text.is_ascii() {
        for _ in 0..gap {
            line.push_char(' ');
        }
    } else {
        for _ in 0..gap / 2 {
            line.push_char('　');
        }
        if gap % 2 == 1 {
            line.push_char(' ');
        }
    }
    line.push_str(T_ROW_SEP.get(lang));
}

/// 「ラベル　◀ 値 ▶」（← → で選ぶ行）。
fn push_choice(
    line: &mut LineBuf,
    lang: Lang,
    label: Tx,
    widest: u32,
    value: impl FnOnce(&mut LineBuf),
) {
    let mut arrows = T_ARROWS.get(lang).chars();
    push_label(line, lang, label, widest);
    line.push_char(arrows.next().unwrap_or('<')).push_char(' ');
    value(line);
    line.push_char(' ').push_char(arrows.next().unwrap_or('>'));
}

#[cfg(test)]
mod tests;
