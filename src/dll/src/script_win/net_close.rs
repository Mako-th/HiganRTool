//! 接続が終わったセッションを手放して後始末する。ゲームを起動し直さずに次の接続を開けるようにするため。
//! 1. ゲームのスレッド（`release_slot`）: `NET`からセッションを取り出して`CLOSING`に入れる
//! 2. ワーカーのスレッド（`relink_tick`）: 最後の状態を本ログ用の文にする。その後でセッションを破棄し、監視の処理と受信スレッドを止めて受信ソケットを閉じる
//! 3. ワーカーのスレッド: 後始末の間に次の接続が選ばれていたら続けて開き、`PENDING`に入れる
//!
//! 止める処理は待つのでゲームのスレッドではしない。今どの段階かは`OPEN_STATE`にある。

use core::sync::atomic::{AtomicU32, Ordering};
use std::panic::catch_unwind;
use std::sync::Arc;

use super::log_text::rollback_text;
use super::net_open::{
    CODE_WATCH, OPEN_BUSY, OPEN_CLOSING, OPEN_DONE, OPEN_IDLE, OPEN_REOPEN, OPEN_STATE, PENDING,
    Pending, open_game_net, open_job, open_watch_job, open_watch_net,
};
use super::ui_tick::{game_ui, publish_ui_stats};
use super::{
    LAZY, NET, NET_ON, NetSlot, RECV, Slot, WatchNetSlot, game_net_note, game_net_problem,
    push_bounded,
};
use crate::net_code_game;
use crate::net_udp::RecvThread;
use crate::net_ui::UiLink;
use crate::net_watch::NET_STATUS;
use crate::netplay;
use crate::spectate_host;
use crate::spectate_join;
use crate::spectate_watch::WATCH_STATUS;

// ---- 再接続 ----

pub(super) enum Released {
    Play(Box<NetSlot>),
    Watch(Box<WatchNetSlot>),
}

pub(super) struct Closing {
    pub(super) slot: Released,
    pub(super) link: Arc<UiLink>,
    /// 手放したtickまでに送られた指示の数（`UiLink::order_mark`）。前の接続への指示の残りを捨てるのに使う。この後に送られた指示は次の接続のために残す。
    pub(super) mark: u32,
}
// SAFETY: ゲームのスレッドは渡した後に触らない（手放したセッションは`NET`から取り出し済みで`NET_ON`は0。組み込めなかったセッションは`NET`に入っていない）。
// 取り出して破棄するのはワーカーのスレッドだけ。中身は`Pending`と同じで作ったスレッドに縛られる物を持たない。
unsafe impl Send for Closing {}
/// 手放したセッションをワーカーのスレッドへ渡す場所。ゲームのスレッドは`try_lock`だけを使う。取れなければそのtickは手放さない。
pub(super) static CLOSING: std::sync::Mutex<Option<Closing>> = std::sync::Mutex::new(None);
/// 後始末が済んだら続けて観戦者のネットワークを開くかどうか（u32）。1 = 開く、0 = 開かない。
/// ゲームのスレッドが書き、ワーカーのスレッドが読んで0に戻す。
/// 1にした後に「作る」「貼る」「ルームで待つ」が選ばれたらゲームのスレッドが0に戻す。最後に選んだものを開くため。
pub(super) static SPECTATE_AFTER: AtomicU32 = AtomicU32::new(0);
/// ワーカーのスレッドを作ったかどうか（u32）。0の間は後始末するスレッドがないのでセッションを手放さない。接続が終わってもネットワークは残る。
pub(super) static RELINK_STARTED: AtomicU32 = AtomicU32::new(0);
/// 接続が終わってからセッションを手放すまでの時間（ms）。検査で短くできるように変数にしてある。
pub(super) static RELINK_GRACE: AtomicU32 = AtomicU32::new(netplay::RELINK_GRACE_MS);
/// ワーカーのスレッドが`CLOSING`を見る間隔。手放してから後始末を始めるまで最大でこれだけ遅れる。
/// 遅れるのはマッチの外で次の接続を開くときだけ。人が気づかない長さにしてある。
const RELINK_POLL: std::time::Duration = std::time::Duration::from_millis(20);
/// 後始末した対戦の接続の数。
pub(super) static LINKS_CLOSED: AtomicU32 = AtomicU32::new(0);
/// 後始末した接続ごとの節。本ログの「ネットワークの外」の終わりに足す。
pub(super) static PAST_LINKS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
/// 残しておく節の数の上限。越えたら古いものから捨てる。1つ数KB。
const PAST_LINKS_MAX: usize = 16;
/// 後始末した観戦者のセッションの数とその節。集計の`WATCH_STATUS`は次の観戦で上書きされるので文にして残す。
pub(super) static WATCHES_CLOSED: AtomicU32 = AtomicU32::new(0);
pub(super) static PAST_WATCHES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
/// 観戦の節のうち、本ログの途中にまだ書いていないもの。`take_watch_ends`が取り出す。
/// ゲーム内のメニューの実行は観戦が終わっても計測を終えない。終わりのまとめを待たずに読み取りのスレッドが1秒ごとのポーリングで書く。
static UNLOGGED_WATCHES: std::sync::Mutex<Vec<(u32, String)>> = std::sync::Mutex::new(Vec::new());
/// `CODE_WATCH`に残っている監視の処理の文を`PAST_LINKS`へコピーしたかどうか。trueの間は`net_status`がその文を出さない。
pub(super) static CODE_NOTES_ARCHIVED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
const SPENT_MAX: usize = 16;
/// 一度でも接続したsession（接続コードに入っている番号）のリングバッファ。次の接続で同じコードを貼られたときに断るために使う（`GameUi::spent`）。
/// ゲームのスレッドが手放すときに書き、ネットワークを開くスレッドが読む。
static SPENT: [AtomicU32; SPENT_MAX] = [const { AtomicU32::new(0) }; SPENT_MAX];
static SPENT_N: AtomicU32 = AtomicU32::new(0);

fn spend(session: u32) {
    let n = SPENT_N.load(Ordering::Relaxed);
    SPENT[n as usize % SPENT_MAX].store(session, Ordering::Relaxed);
    SPENT_N.store(n.wrapping_add(1), Ordering::Release);
}

pub(super) fn spent_sessions() -> Vec<u32> {
    let n = (SPENT_N.load(Ordering::Acquire) as usize).min(SPENT_MAX);
    SPENT[..n]
        .iter()
        .map(|a| a.load(Ordering::Relaxed))
        .collect()
}

/// 終わった対戦のセッションを手放す（ゲームのスレッド）。`route`が`NetPlay::relink_due`を見て呼ぶ。手放せなければ次のtickにまた呼ばれる。
/// 手放すと次のtickからメニューだけの経路（`ui_only_tick`）になる。
pub(super) fn relink_teardown() {
    release_slot(|s| matches!(s, Slot::Play(_)));
}

/// 終わった観戦者のセッションを手放す（ゲームのスレッド）。観戦者のルームのスレッドが最後の状態を書き終えるまでは手放さない。
/// 手放すとメニューは元の項目に戻る。
pub(super) fn watch_teardown() {
    release_slot(|s| matches!(s, Slot::Watch(w) if w.wp.is_ended() && spectate_join::finished()));
}

/// `NET`のセッションを取り出して`CLOSING`に入れる（ゲームのスレッド）。`allow`にはセッションの状態を見て手放してよいかどうかを返す関数を渡す。
/// メモリの確保・ロック待ち・スレッドの作成はしない。戻り値: 手放したかどうか
pub(super) fn release_slot(allow: impl FnOnce(&Slot) -> bool) -> bool {
    if RELINK_STARTED.load(Ordering::Acquire) == 0
        || OPEN_STATE.load(Ordering::Acquire) != OPEN_DONE
    {
        return false;
    }
    let Some(ui) = game_ui() else {
        return false;
    };
    let Ok(mut mailbox) = CLOSING.try_lock() else {
        return false;
    };
    if mailbox.is_some() {
        return false;
    }
    // SAFETY: ここはゲームのスレッド。`route`が持っていたセッションの借用は終わっている。`NET`に触るのはゲームのスレッドだけ（`NetCell`の`Sync`の説明）。
    let cell = unsafe { &mut *NET.0.get() };
    if !cell.as_ref().is_some_and(allow) {
        return false;
    }
    // 取り出す前に0にする。開始のフックとrollbackのフックは`NET_ON`が0ならセッションに触らない。どちらも同じゲームのスレッドで走る。
    NET_ON.store(0, Ordering::SeqCst);
    let released = match cell.take() {
        Some(Slot::Play(slot)) => {
            if let Some(s) = slot.np.spent_session() {
                spend(s);
            }
            // 引数の時刻は成立する前の残り時間を計算するためのもの。ここでは残り時間を使わないので0でよい。
            let (last, _) = slot.np.ui_conn(0);
            ui.after_teardown(last);
            Released::Play(slot)
        }
        Some(Slot::Watch(w)) => {
            ui.after_watch_teardown();
            Released::Watch(w)
        }
        None => return false,
    };
    publish_ui_stats(ui);
    let link = Arc::clone(ui.link());
    let mark = link.order_mark();
    *mailbox = Some(Closing {
        slot: released,
        link,
        mark,
    });
    OPEN_STATE.store(OPEN_CLOSING, Ordering::SeqCst);
    true
}

/// ワーカーのスレッドの1回分の処理。`RELINK_POLL`ごとに呼ぶ。
fn relink_tick() {
    relink_tick_with(|| {
        // 「ルームで観戦」が選ばれていたら観戦者のネットワークを開く。そうでなければ対戦のネットワークを開く。
        // 開く前に0に戻す。開けなかったときに次の後始末へ持ち越さないため。
        let watch = SPECTATE_AFTER.swap(0, Ordering::SeqCst) != 0;
        LAZY.get().map(|lazy| {
            if watch {
                open_watch_job(|| open_watch_net(lazy))
            } else {
                open_job(|| open_game_net(lazy))
            }
        })
    });
}

/// `relink_tick`の本体。手放されたセッションがあれば後始末する。次の接続を開くときは`reopen`を呼び、結果を`PENDING`に入れてゲームのスレッドへ渡す。
/// 検査は`reopen`に偽物を渡す。
pub(super) fn relink_tick_with(reopen: impl FnOnce() -> Option<Result<Pending, ()>>) {
    let st = OPEN_STATE.load(Ordering::Acquire);
    if st != OPEN_CLOSING && st != OPEN_REOPEN {
        return;
    }
    let Some(Closing { slot, link, mark }) =
        CLOSING.lock().unwrap_or_else(|e| e.into_inner()).take()
    else {
        return;
    };
    match slot {
        Released::Play(slot) => close_play(*slot, &link, mark),
        Released::Watch(w) => close_watch(*w, &link, mark),
    }
    // 続けて開くのは「ルームで観戦」の予定があるときと後始末の間に次の接続が選ばれたとき（`OPEN_REOPEN`）。
    // どちらでもなければ`OPEN_IDLE`に戻して選ばれるのを待つ。
    if SPECTATE_AFTER.load(Ordering::SeqCst) == 0
        && OPEN_STATE
            .compare_exchange(OPEN_CLOSING, OPEN_IDLE, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        return;
    }
    OPEN_STATE.store(OPEN_BUSY, Ordering::SeqCst);
    match reopen() {
        Some(r) => *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some(r),
        None => OPEN_STATE.store(OPEN_IDLE, Ordering::SeqCst),
    }
}

/// 手放した対戦のセッションを後始末する（ワーカーのスレッド）。
/// 接続の最後の状態を本ログ用の文にしてから監視の処理と受信スレッドを止めて受信ソケットを閉じる。
fn close_play(slot: NetSlot, link: &Arc<UiLink>, mark: u32) {
    let n = LINKS_CLOSED.fetch_add(1, Ordering::SeqCst) + 1;
    // `NET_ON`が0なのでゲームのスレッドはもうカウンタを更新しない。ここで読む値がこの接続の最後の値になる。
    let mut text = format!(
        "\n==== {n} 回目の接続（片づけ済み。この節の数はこの接続のぶん。「巻き戻し（製品の処理フロー）」と「巻き戻し（フック）」の回数は起動してからの合計で、食い違いとマッチをやめた回数はこの接続のぶん）====\nネットワーク: {}\n{}\n{}{}",
        NET_STATUS.snapshot().text(),
        NET_STATUS.menu_text(),
        NET_STATUS.timing_text(),
        rollback_text()
    );
    let NetSlot { np, net } = slot;
    let recv = RECV.lock().unwrap_or_else(|e| e.into_inner()).take();
    {
        let mut watch = CODE_WATCH.lock().unwrap_or_else(|e| e.into_inner());
        match (watch.as_mut(), recv) {
            (Some(w), Some(r)) => {
                let (stats, spectate) = net_code_game::close_parts(np, net, w, r, link, mark);
                text += &format!("\n受信 {stats:?}");
                text += &closed_spectate_text(spectate.as_ref());
                for l in w.notes() {
                    text += &format!("\n{l}");
                }
            }
            (w, r) => {
                // 来ない見込み。ゲーム内のメニューの実行はネットワークを開くときに監視の処理と受信スレッドを必ず作る。あるものだけを止める。
                drop((np, net));
                if let Some(w) = w {
                    w.stop();
                }
                let spectate = r.and_then(|r| r.stop_with_spectate().1);
                link.reset_for_next_watcher(mark);
                text += "\n（片づけ: 監視か受信スレッドが無かった）";
                text += &closed_spectate_text(spectate.as_ref());
            }
        }
    }
    CODE_NOTES_ARCHIVED.store(true, Ordering::SeqCst);
    push_bounded(
        &mut PAST_LINKS.lock().unwrap_or_else(|e| e.into_inner()),
        PAST_LINKS_MAX,
        text,
    );
    game_net_note(format!(
        "ネットワーク: {n} 回目の接続を片づけました（監視と受信の処理を停止し、受信ソケットを閉じました。メニューは「接続前」）。"
    ));
}

/// 観戦のホストの最後の集計（観戦・観戦者のツリー・上り回線速度の測定の行）。観戦のホストを使っていなければ空。
/// 受信スレッドを止めると`net_status`から読めなくなるので対戦の接続の節に入れて残す。
pub(super) fn closed_spectate_text(spec: Option<&spectate_host::Snapshot>) -> String {
    spec.map(|s| format!("\n{}", s.lines(crate::log_mode::detail())))
        .unwrap_or_default()
}

/// 手放した観戦者のセッションを後始末する（ワーカーのスレッド）。
/// 観戦者のルームのスレッドと受信スレッドを止めて受信ソケットを閉じ、集計を`PAST_WATCHES`と`UNLOGGED_WATCHES`に残す。
/// 前の観戦への指示の残りは捨てる。メニューの状態は消さない。観戦が終わった理由を左上に出し続けるため。
pub(super) fn close_watch(w: WatchNetSlot, link: &Arc<UiLink>, mark: u32) {
    let WatchNetSlot { wp, net, .. } = w;
    // セッションを破棄する前に文にする。`WATCH_STATUS`にはゲームのスレッドが最後にコピーした値が入っている。
    let watch_text = WATCH_STATUS.text();
    drop(wp);
    drop(net);
    // ルームのカウンタの行を残すのはこの節だけ。`spectate_join`でも残すと本ログに2回出る。
    let join_line = spectate_join::stop_and_join();
    let recv = RECV.lock().unwrap_or_else(|e| e.into_inner()).take();
    let stats = recv.map(RecvThread::stop);
    link.drop_orders_before(mark);
    let n = WATCHES_CLOSED.fetch_add(1, Ordering::SeqCst) + 1;
    let body = watch_section_body(join_line.as_deref(), &watch_text, &format!("{stats:?}"));
    push_bounded(
        &mut PAST_WATCHES.lock().unwrap_or_else(|e| e.into_inner()),
        PAST_LINKS_MAX,
        format!("\n==== {n} 回目の観戦（片づけた。この節の数はこの観戦のぶん）====\n{body}"),
    );
    push_bounded(
        &mut UNLOGGED_WATCHES.lock().unwrap_or_else(|e| e.into_inner()),
        PAST_LINKS_MAX,
        (n, body),
    );
    game_net_note(format!(
        "観戦: {n} 回目の観戦者のセッションを片づけました（ルームと受信の処理を停止し、受信ソケットを閉じました。メニューは「接続前」）。"
    ));
}

/// 観戦の節の中身。見出しは呼び手が付ける。ルームのカウンタの行、観戦者の集計（なければ省く）、受信のカウンタの順に並べる。
fn watch_section_body(join_line: Option<&str>, watch_text: &str, recv: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    if let Some(l) = join_line {
        lines.push(l.to_string());
    }
    if !watch_text.is_empty() {
        lines.push(watch_text.to_string());
    }
    lines.push(format!("受信 {recv}"));
    lines.join("\n")
}

/// 本ログの途中にまだ書いていない観戦の節を取り出す（読み取りのスレッド）。同じ節は1回しか返さない。番号は何回目の観戦か。
pub fn take_watch_ends() -> Vec<(u32, String)> {
    std::mem::take(&mut *UNLOGGED_WATCHES.lock().unwrap_or_else(|e| e.into_inner()))
}

/// 観戦の途中経過として本ログに書く文（読み取りのスレッド）。ルームのカウンタの行と観戦者の集計。
/// 観戦者のルームのスレッドがなければ`None`。
pub fn watch_live_text() -> Option<String> {
    // 観戦者の実行で1秒ごとに呼ばれるのでマッチ終了時のメニューで何を選んだかの記録もここで本ログへ渡す。
    crate::end_outline_win::flush_notes();
    let join = spectate_join::active_line()?;
    Some(if WATCH_STATUS.published() {
        format!("{join}\n{}", WATCH_STATUS.text())
    } else {
        join
    })
}

/// ワーカーのスレッドを作る。ネットワークを開くスレッドが呼ぶ。作るのは1回だけ。
/// 作れなければセッションを手放さない。接続が終わった後はゲームを起動し直すまで開き直せない。
pub(super) fn start_relink_thread() {
    if RELINK_STARTED.swap(1, Ordering::SeqCst) != 0 {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("higanr-relink".into())
        .spawn(|| {
            loop {
                std::thread::sleep(RELINK_POLL);
                // スレッドの入口なのでパニックを外へ出さない。後始末の途中で止まっても次の接続を開けるように`OPEN_IDLE`へ戻す。
                if catch_unwind(relink_tick).is_err() {
                    game_net_problem(
                        "ネットワーク: 片づけのワーカーでパニックしました（開き直せる形に戻した）。"
                            .to_string(),
                    );
                    OPEN_STATE.store(OPEN_IDLE, Ordering::SeqCst);
                }
            }
        });
    if let Err(e) = spawned {
        RELINK_STARTED.store(0, Ordering::SeqCst);
        game_net_problem(format!(
            "ネットワーク: 片づけのワーカーのスレッドの作成不能（{e}）。接続が終わった後は起動し直すまで開き直せません。"
        ));
    }
}
