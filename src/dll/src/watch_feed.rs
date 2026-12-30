//! 観戦の「ランダムマッチ」の一覧を受信する。メニューで一覧の画面を開いている間だけ専用のスレッド`higanr-watchlist`が動く。
//! - 接続: `net_room::ViewListConn`がサーバーに接続する。スレッドの処理は`list_feed`
//! - 受け渡し: 一覧が届くたびに全体を`UiLink`のバッファに書く。ゲームのスレッドはそれを読むだけ
//!
//! メモリの確保と待ちは専用のスレッドと`ViewListConn`の受信スレッドで行う。マッチ中は動かないので対戦の遅延は増えない。
#![forbid(unsafe_code)]

use std::sync::Arc;

use higanr_core::watch_list::{ListStatus, ViewEvent, WatchRow};

use crate::list_feed::{Got, ListFeed};
use crate::net_room::{RoomOptions, ViewListConn};
use crate::net_ui::UiLink;

/// 一覧の受信の開始と停止。
/// 止めた古いスレッドが後から開いた一覧のバッファに書き込むことがある。それを防ぐため開くときと止めるときに`UiLink`の世代を進め、書く側は自分の世代が今の世代のときだけ書く。
pub struct WatchFeed {
    link: Arc<UiLink>,
    feed: ListFeed,
}

impl WatchFeed {
    /// 専用のスレッドを作る。作れなければエラーの文を返す。
    /// ゲームのスレッドから呼ばれるのでバッファには書かない。「取得中」の表示は`NetUi`が自分のコピーに設定する。
    pub fn start(link: Arc<UiLink>, opts: RoomOptions, build: u32) -> Result<WatchFeed, String> {
        let generation = link.next_watch_generation();
        let owner = Arc::clone(&link);
        let feed = ListFeed::spawn(
            "higanr-watchlist",
            "観戦の一覧",
            move || ViewListConn::start_view(&opts, build),
            read,
            move |status, rows: &[WatchRow]| publish(&owner, generation, status, rows),
        )?;
        Ok(WatchFeed { link, feed })
    }

    /// 止める。スレッドの終わりは待たない。スレッドは次のポーリングで接続を閉じて終わる。
    pub fn stop(&mut self) {
        self.feed.stop();
        // 世代を進めると止めたスレッドはもうバッファに書けない。
        self.link.next_watch_generation();
    }

    #[cfg(test)]
    pub fn join(self) {
        self.feed.join();
    }
}

fn read(ev: ViewEvent) -> Got<WatchRow> {
    match ev {
        ViewEvent::List { rows, skipped } => Got::List { rows, skipped },
        ViewEvent::Failed(f) => Got::Failed(f),
    }
}

fn publish(link: &UiLink, generation: u32, status: ListStatus, rows: &[WatchRow]) {
    link.publish_watch_list_of(generation, status, rows);
}

#[cfg(test)]
mod tests;
