//! 一覧の画面を開いている間だけサーバーに接続し、一覧を受け取るスレッド。
//! 観戦の「ランダムマッチ」の一覧（`watch_feed`）とルーム名ごとの一覧（`lobby_feed`）が使う。
//!
//! - 接続できない・切れた: 「取得できなかった」を書いて終わる。再接続は人が画面を開き直したときにする
//! - サーバーの期限切れ（4408）: 画面を変えずに入り直す。入り直してから一覧を受け取るまでにまた期限切れになったら「取得できなかった」とする
//!
//! 一覧の中身（名前・ルーム名）は本ログに書かない。
#![forbid(unsafe_code)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use higanr_core::room::Failure;
use higanr_core::watch_list::ListStatus;

use crate::net_room::{Conn, Machine, TransportNote};

/// 接続のイベントを見に行く間隔。監視の処理（`net_code_game::GAME_POLL`）と同じ。
pub const POLL: Duration = Duration::from_millis(50);

/// サーバーから届いたイベントのうち、このスレッドが扱うもの。
pub enum Got<R> {
    List {
        rows: Vec<R>,
        skipped: usize,
    },
    Failed(Failure),
    /// 一覧を見るだけの接続には届かないはずのイベント。
    Other,
}

/// 一覧を受け取るスレッド。`stop`を呼ぶか値を破棄すると止まる。
pub struct ListFeed {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ListFeed {
    /// スレッドを作る。作れなければエラーメッセージを返す。
    /// `what`: 本ログとエラーメッセージの頭に付ける名前 / `start`: 接続を始める（入り直しにも使う） / `read`: イベントを`Got`に直す / `publish`: 一覧のバッファへ書く
    pub fn spawn<M: Machine + 'static, R: 'static>(
        thread_name: &str,
        what: &'static str,
        start: impl Fn() -> Result<Conn<M>, String> + Send + 'static,
        read: fn(M::Event) -> Got<R>,
        publish: impl Fn(ListStatus, &[R]) + Send + 'static,
    ) -> Result<ListFeed, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let st = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                // パニックをスレッドの外へ出さない。起きたら「取得できなかった」を書く。
                let r = catch_unwind(AssertUnwindSafe(|| run(what, &start, read, &publish, &st)));
                if r.is_err() {
                    publish(ListStatus::Failed, &[]);
                }
            })
            .map_err(|e| format!("{what}のスレッドの作成不能: {e}"))?;
        Ok(ListFeed {
            stop,
            thread: Some(thread),
        })
    }

    /// 止める。終わるのは待たない。スレッドは次のポーリングで接続を閉じて終わる。
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.thread = None;
    }

    #[cfg(test)]
    pub fn join(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ListFeed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn run<M: Machine, R>(
    what: &str,
    start: &impl Fn() -> Result<Conn<M>, String>,
    read: fn(M::Event) -> Got<R>,
    publish: &impl Fn(ListStatus, &[R]),
    stop: &AtomicBool,
) {
    let mut conn = match start() {
        Ok(c) => c,
        Err(e) => {
            crate::main_log::push(format!("{what}: 接続を始められませんでした（{e}）。"));
            publish(ListStatus::Failed, &[]);
            return;
        }
    };
    let mut skipped_logged = false;
    // 期限切れで入り直してから一覧を受け取るまでの間だけ真。サーバーは一覧の接続を作ってから10分で閉じる。
    let mut rejoined = false;
    'poll: while !stop.load(Ordering::Acquire) {
        let events = conn.poll();
        let notes = conn.take_notes();
        for ev in events {
            match read(ev) {
                Got::Failed(Failure::Expired) if !rejoined => {
                    // 画面は一覧のまま変えずに入り直す。新しい接続は最初に一覧の全体を送ってくる。
                    conn.cancel();
                    match start() {
                        Ok(c) => {
                            conn = c;
                            rejoined = true;
                            continue 'poll;
                        }
                        Err(e) => {
                            crate::main_log::push(format!(
                                "{what}: 入り直しを始められませんでした（{e}）。"
                            ));
                            publish(ListStatus::Failed, &[]);
                            return;
                        }
                    }
                }
                Got::List { rows, skipped } => {
                    rejoined = false;
                    if skipped > 0 && !skipped_logged {
                        skipped_logged = true;
                        crate::main_log::push(format!(
                            "{what}: サーバーの決まりに合わない行を {skipped} 件捨てました。"
                        ));
                    }
                    publish(ListStatus::Ready, &rows);
                }
                Got::Other => {}
                Got::Failed(f) => {
                    crate::main_log::push(failure_line(what, &f, &notes));
                    publish(ListStatus::Failed, &[]);
                    conn.cancel();
                    return;
                }
            }
        }
        std::thread::sleep(POLL);
    }
    conn.cancel();
}

/// 取得できなかったときの本ログの1行。`notes`は通信の記録（WinHTTPの段階の名前と番号）で、ルーム名とアドレスを含まない。
pub fn failure_line(what: &str, f: &impl std::fmt::Debug, notes: &[TransportNote]) -> String {
    if notes.is_empty() {
        format!("{what}: 取得不能（{f:?}）")
    } else {
        format!("{what}: 取得不能（{f:?}）運び {notes:?}")
    }
}
