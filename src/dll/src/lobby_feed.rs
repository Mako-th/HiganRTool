//! ルーム名ごとの一覧の画面の接続。画面を開いている間だけスレッド`higanr-lobbylist`（`list_feed`）を動かす。
//!
//! スレッドが届いた一覧の全体を`UiLink`のバッファへ書き、ゲームのスレッドは読むだけ。観戦の「ランダムマッチ」の一覧（`watch_feed`）と同じ作り。
//! 一覧の中身（名前・割り当てのルーム名）と打ったルーム名は本ログに書かない。
#![forbid(unsafe_code)]

use std::sync::Arc;

use higanr_core::lobby::{LobbyEvent, LobbyRow};
use higanr_core::room::RoomName;
use higanr_core::watch_list::ListStatus;

use crate::list_feed::{Got, ListFeed};
use crate::net_room::{LobbyConn, RoomOptions};
use crate::net_ui::UiLink;

/// ルーム名ごとの一覧を受け取るスレッド。
/// 一覧には世代の番号を付けて書く。画面を開け閉めするたびに`NetUi`が`UiLink`の世代を進めるので止めた古いスレッドの一覧は新しい画面に出ない。
pub struct LobbyFeed(ListFeed);

impl LobbyFeed {
    /// スレッドを作る。作れなければエラーメッセージを返す。`generation`は`NetUi`が画面を開けたときに進めた世代。
    /// 呼ぶのはゲームのスレッドなのでバッファには書かない。書くと止めた古いスレッドと重なったときに待つことがある。「取得中」は`NetUi`が自分のコピーに設定する。
    pub fn start(
        link: Arc<UiLink>,
        opts: RoomOptions,
        build: u32,
        name: RoomName,
        generation: u32,
    ) -> Result<LobbyFeed, String> {
        ListFeed::spawn(
            "higanr-lobbylist",
            "ルーム名ごとの一覧",
            move || LobbyConn::start_lobby(&opts, build, &name),
            read,
            move |status, rows: &[LobbyRow]| publish(&link, generation, status, rows),
        )
        .map(LobbyFeed)
    }

    /// 止める。終わるのは待たない。世代は`NetUi`が先に進めているのでこの後に届いた一覧は捨てられる。
    pub fn stop(&mut self) {
        self.0.stop();
    }

    #[cfg(test)]
    pub fn join(self) {
        self.0.join();
    }
}

fn read(ev: LobbyEvent) -> Got<LobbyRow> {
    match ev {
        LobbyEvent::List { rows, skipped } => Got::List { rows, skipped },
        // 一覧を見るだけの接続は`create`を送らないので届かないはず。
        LobbyEvent::Created { .. } => Got::Other,
        LobbyEvent::Failed(f) => Got::Failed(f),
    }
}

fn publish(link: &UiLink, generation: u32, status: ListStatus, rows: &[LobbyRow]) {
    link.publish_lobby_list(generation, status, rows);
}

#[cfg(test)]
mod tests;
