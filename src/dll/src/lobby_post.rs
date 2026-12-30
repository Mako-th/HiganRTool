//! ルーム名ごとの一覧に、試合中の1件として自分たちのマッチを載せるスレッド`higanr-lobbypost`。
//! 動かすのはその一覧から会ったマッチのホストだけ。
//!
//! - 観戦を許可していないペアも`watch:false`で載せる。そのため観戦の受付（`spectate_offer`）とは別のスレッドにしてある
//! - 観戦の受付があれば観戦者の数も送る
//! - 切れたら間隔を空けて載せ直す（`spectate_offer::Relist`）。件数の上限（`list_full`）で断られたら載せ直さない
//! - 監視の処理が接続の後の定期処理を終えるまで続ける。試合の後のメニューと再戦の間も載せたままにする
//!
//! ゲームのスレッドからは呼ばない。割り当てのルーム名とチケットは本ログに書かない。
#![forbid(unsafe_code)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use higanr_core::lobby::LobbyPosting;
use higanr_core::room::{Failure, RoomName};
use higanr_core::watch_list::HostEvent;

use crate::net_room::{HostListConn, RoomOptions};
use crate::spectate_host;
use crate::spectate_offer::Relist;

/// ポーリングの間隔（観戦の受付のスレッドと同じ50 ms）。
const POLL: Duration = Duration::from_millis(50);

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    listed: AtomicU32,
    failed: AtomicU32,
    connect_errors: AtomicU32,
    /// 件数の上限（`list_full`）で断られたかどうか。真なら以後は載せ直さない。
    gave_up: AtomicBool,
    panicked: AtomicBool,
}

/// 本ログの1行に出す数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PostCounts {
    pub listed: u32,
    pub failed: u32,
    pub connect_errors: u32,
    pub gave_up: bool,
    pub panicked: bool,
}

impl PostCounts {
    pub fn text(&self) -> String {
        format!(
            "ルーム名ごとの一覧: 試合中として載った {}・載せ不能 {}・接続できなかった {}{}{}",
            self.listed,
            self.failed,
            self.connect_errors,
            if self.gave_up {
                "（件数の上限で断られたので載せ直さない）"
            } else {
                ""
            },
            if self.panicked {
                "・スレッドが異常終了"
            } else {
                ""
            }
        )
    }
}

impl Shared {
    fn counts(&self) -> PostCounts {
        PostCounts {
            listed: self.listed.load(Ordering::Acquire),
            failed: self.failed.load(Ordering::Acquire),
            connect_errors: self.connect_errors.load(Ordering::Acquire),
            gave_up: self.gave_up.load(Ordering::Acquire),
            panicked: self.panicked.load(Ordering::Acquire),
        }
    }
}

fn bump(a: &AtomicU32) {
    a.fetch_add(1, Ordering::AcqRel);
}

pub(crate) struct Runner {
    opts: RoomOptions,
    build: u32,
    /// 打ったルーム名。どの一覧に載せるかを決める。
    name: RoomName,
    posting: LobbyPosting,
    /// 観戦の受付の集計。観戦者の数を読む。受付のないペア（観戦を許可していないなど）では`None`。
    watchers: Option<Arc<spectate_host::Shared>>,
    relist: Relist,
    shared: Arc<Shared>,
}

impl Runner {
    fn new(
        opts: RoomOptions,
        build: u32,
        name: RoomName,
        posting: LobbyPosting,
        watchers: Option<Arc<spectate_host::Shared>>,
        shared: Arc<Shared>,
    ) -> Runner {
        Runner {
            opts,
            build,
            name,
            posting,
            watchers,
            relist: Relist::default(),
            shared,
        }
    }

    fn watchers_now(&self) -> u8 {
        self.watchers.as_ref().map_or(0, |w| {
            u8::try_from(w.get().spectators)
                .unwrap_or(u8::MAX)
                .min(self.posting.cap)
        })
    }

    /// `POLL`ごとに呼ぶ。切れていれば間隔を空けて接続し直し、観戦者の数が変わったら送信し、届いたイベントを数える。
    pub(crate) fn step(&mut self, now_ms: u64) {
        if self.shared.gave_up.load(Ordering::Acquire) {
            return;
        }
        let watchers = self.watchers_now();
        let connected = self.relist.connect(now_ms, watchers, || {
            HostListConn::start_lobby_post(
                &self.opts,
                self.build,
                &self.name,
                self.posting,
                watchers,
            )
            .ok()
        });
        if !connected {
            bump(&self.shared.connect_errors);
        }
        let Some(conn) = self.relist.live(watchers) else {
            return;
        };
        let evs = conn.poll();
        for e in evs {
            match e {
                HostEvent::Listed => {
                    bump(&self.shared.listed);
                    self.relist.listed();
                }
                HostEvent::Failed(f) => {
                    bump(&self.shared.failed);
                    self.relist.failed(now_ms, f);
                    // 一覧を見る接続の数の上限（409 `room_full`）は一時的な断りなので間隔を空けて載せ直す。
                    if f == Failure::ListFull {
                        self.shared.gave_up.store(true, Ordering::Release);
                    }
                    self.relist.close();
                    return;
                }
            }
        }
        self.relist.drop_finished();
    }

    fn close(&mut self) {
        self.relist.close();
    }
}

/// 一覧に載せるスレッド。`finish`を呼ぶか値を破棄すると止まる。どちらもスレッドが終わるまで待つ（長くてポーリング1回分）。
pub struct LobbyPoster {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl LobbyPoster {
    /// 止めて待ち、最後の数を返す。
    pub fn finish(mut self) -> PostCounts {
        self.halt();
        self.shared.counts()
    }

    #[cfg(test)]
    pub(crate) fn counts(&self) -> PostCounts {
        self.shared.counts()
    }

    fn halt(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for LobbyPoster {
    fn drop(&mut self) {
        self.halt();
    }
}

/// 一覧に載せるスレッドを作る。監視の処理のスレッドが呼ぶ。`name`: 打ったルーム名 / `watchers`: 観戦の受付の集計（受付がなければ`None`）
pub fn spawn(
    opts: RoomOptions,
    build: u32,
    name: RoomName,
    posting: LobbyPosting,
    watchers: Option<Arc<spectate_host::Shared>>,
) -> Result<LobbyPoster, String> {
    let shared = Arc::new(Shared::default());
    let mut runner = Runner::new(opts, build, name, posting, watchers, Arc::clone(&shared));
    let sh = Arc::clone(&shared);
    let h = std::thread::Builder::new()
        .name("higanr-lobbypost".into())
        .spawn(move || {
            let t0 = Instant::now();
            // パニックをスレッドの外へ出さない。起きたら一覧に載せるのだけをやめる。
            let r = catch_unwind(AssertUnwindSafe(|| {
                while !sh.stop.load(Ordering::Acquire) {
                    let now = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
                    runner.step(now);
                    std::thread::sleep(POLL);
                }
            }));
            if r.is_err() {
                sh.panicked.store(true, Ordering::Release);
            }
            runner.close();
        })
        .map_err(|e| format!("ルーム名ごとの一覧へ載せるスレッドの作成不能: {e}"))?;
    Ok(LobbyPoster {
        shared,
        thread: Some(h),
    })
}

#[cfg(test)]
mod tests;
