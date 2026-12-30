//! 受信ソケットなどを開いて対戦か観戦のセッションを作り、`NET`に組み込む。
//!
//! 開き方は2つある:
//! - 起動時に開く（`open_net`）: iniの`code_side`が`game`以外の実行。読み取りのスレッドで開いて組み込む
//! - 選ばれてから開く（`request_open`・`request_spectate`）: ゲーム内のメニューの実行（`code_side = game`）
//!
//! 選ばれてから開くときの流れ:
//! 1. ゲームのスレッド: 「作る」「貼る」「ルームで観戦」などが選ばれたtickに別のスレッドを作る
//! 2. 開くスレッド: 受信ソケットを開いてSTUNの返答を待ち、セッションを作って`PENDING`に入れる
//! 3. ゲームのスレッド: 次のtickに取り出して`NET`へ組み込む（`poll_pending`）
//!
//! 接続が終わった後の後始末は`net_close.rs`にある。今どの段階かは`OPEN_STATE`で共有する。

use core::sync::atomic::{AtomicU32, Ordering};
use std::net::SocketAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use higanr_core::guard::Scope;
use higanr_core::net_menu::{CodeState, Conn, Event, Note, sanitize_room};

use super::extra_scan::arm_watch_scan_at_open;
use super::lan::{LAN_OPEN, LAN_WATCH, LAN_WATCH_FRESH, lan_net_settings};
use super::net_close::{
    CLOSING, CODE_NOTES_ARCHIVED, Closing, LINKS_CLOSED, RELINK_STARTED, Released, SPECTATE_AFTER,
    WATCHES_CLOSED, release_slot, spent_sessions, start_relink_thread,
};
use super::rb_hooks::install_head_wait;
use super::{
    GAME_NET_NOTES, GAME_TID, KEEP_AFTER_SCRIPT, LAZY, LazyNet, NET, NET_ARMED, NET_ON,
    NET_PANICKED, NetSlot, RB_ABORT_FIRST, RB_ABORT_FRAME, RB_ABORTS, RECV, SET_STATE_FN, Slot,
    WatchNetSlot, arm_net, arm_watch, current_tid, game_net_note, game_net_open_note,
    game_net_problem, not_ready,
};
use crate::clipboard::{Clipboard, FileClipboard};
use crate::clipboard_win::SystemClipboard;
use crate::lan_link::{LanBridge, LanClip};
use crate::net_code_game::{self, GameUi};
use crate::net_config::{AfterScript, ClipboardKind, CodeSide, NetSettings};
use crate::net_room::RoomOptions;
use crate::net_udp::{self, WatchUpnpPlan};
use crate::net_ui::{UiLink, UiOut};
use crate::net_watch::NET_STATUS;
use crate::netplay::{self, NetPlay};
use crate::spectate_join::{self, JoinKit, JoinSource, Publisher};
use crate::spectate_watch::{WATCH_MARGIN_FRAMES, WATCH_STATUS, WatchConfig, WatchPlay, WatchSlot};
use crate::spectate_watch_code::{self, Reader};
use crate::trial_summary::{HostFacts, MenuNet, OpenInfo, Stun};
use crate::{net_code, spectate_host};

/// メニューへ「内部の不具合」を知らせる。
pub(super) fn publish_internal(link: &UiLink, seq: u32) {
    link.publish(&Note {
        event: Event::Internal,
        seq,
        ..Note::default()
    });
}

/// ゲーム内のメニューの実行でネットワークがどの段階か。
/// - 0（`OPEN_IDLE`）: 開いていない。開けなかった後と後始末が済んだ後もここに戻り、また開ける
/// - 1（`OPEN_BUSY`）: 別のスレッドが開いている
/// - 2（`OPEN_DONE`）: セッションを組み込んだ
/// - 3（`OPEN_CLOSING`）: ゲームのスレッドが手放したセッションをワーカーのスレッドが後始末している
/// - 4（`OPEN_REOPEN`）: 後始末の間に次の接続が選ばれた。ワーカーのスレッドが後始末に続けて開く
pub(super) static OPEN_STATE: AtomicU32 = AtomicU32::new(0);
pub(super) const OPEN_IDLE: u32 = 0;
pub(super) const OPEN_BUSY: u32 = 1;
pub(super) const OPEN_DONE: u32 = 2;
pub(super) const OPEN_CLOSING: u32 = 3;
pub(super) const OPEN_REOPEN: u32 = 4;

/// 別のスレッドが開いたセッション。ゲームのスレッドが次のtickに取り出して組み込む。
pub(super) enum Pending {
    Play(Box<NetSlot>),
    Watch(Box<WatchNetSlot>),
}
// SAFETY: 開くスレッドは作って渡した後は触らない。取り出して使うのはゲームのスレッドだけ。
// 中身（`NetPlay`・`WatchPlay`・`GameNet`）はゲームのスレッドから使われる前提で作ってある。
// 作ったスレッドに縛られる物（スレッドローカル・`Rc`）は持たない。`open_net`でも読み取りのスレッドで作ってゲームのスレッドへ渡している。
unsafe impl Send for Pending {}
/// 開いた結果をゲームのスレッドへ渡す場所。`Err(())`は開けなかったことだけを伝える。理由は開くスレッドが本ログに書く。
pub(super) static PENDING: std::sync::Mutex<Option<Result<Pending, ()>>> =
    std::sync::Mutex::new(None);
/// ゲームのスレッドがセッションを組み込めなかった回数。関数のアドレスなどの準備が壊れているときだけ増える。
/// ゲームのスレッドでは文字列を作らないので、理由は書かず回数だけを本ログに出す。
pub(super) static INSTALL_FAILS: AtomicU32 = AtomicU32::new(0);
/// ネットワークを開く処理を始めた回数。試験のまとめがメニューで開く操作をしたかどうかを見るのに使う。
pub(super) static OPEN_TRIES: AtomicU32 = AtomicU32::new(0);

/// 対戦のネットワークを開くよう頼む。「作る」「貼る」「ルームで待つ」が選ばれたtickにゲームのスレッドが呼ぶ。
/// 受信ソケットとSTUNの問い合わせは待つのでスレッドを1本作って任せる。このtickはマッチもlockstepも動いていないので遅延は増えない。
/// スレッドを起動時に作っておかないのは選ばれるまで何も動かさないため。
/// すでに開いているか開いている途中なら何もしない。
pub(super) fn request_open() {
    // 前の接続の後始末中なら`OPEN_REOPEN`にするだけでよい。後始末を終えたワーカーのスレッドが続けて開く。
    // 後始末がちょうど終わって比較交換に失敗したら`OPEN_IDLE`からやり直す（3回まで）。
    let mut won = false;
    for _ in 0..3 {
        match OPEN_STATE.load(Ordering::SeqCst) {
            OPEN_IDLE => {
                if OPEN_STATE
                    .compare_exchange(OPEN_IDLE, OPEN_BUSY, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    won = true;
                    break;
                }
            }
            OPEN_CLOSING => {
                // 先に「ルームで観戦」が選ばれていても取り消す。最後に選んだものを開く。
                SPECTATE_AFTER.store(0, Ordering::SeqCst);
                if OPEN_STATE
                    .compare_exchange(
                        OPEN_CLOSING,
                        OPEN_REOPEN,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .is_ok()
                {
                    return;
                }
            }
            _ => return,
        }
    }
    if !won {
        return;
    }
    // 後始末が終わった瞬間と重なると観戦の予定だけが残っていることがある。残すと次の後始末の後に観戦者のネットワークを開いてしまう。
    SPECTATE_AFTER.store(0, Ordering::SeqCst);
    let Some(lazy) = LAZY.get() else {
        OPEN_STATE.store(OPEN_IDLE, Ordering::SeqCst);
        return;
    };
    spawn_open(lazy, false);
}

/// ネットワークを開くスレッドを作る。`watch`は観戦者のネットワークかどうか。`OPEN_BUSY`に変えたゲームのスレッドが1回だけ呼ぶ。
/// 作れなければ本ログに書いてメニューに「内部の不具合」を出し、`OPEN_IDLE`に戻してやり直せるようにする。
pub(super) fn spawn_open(lazy: &'static LazyNet, watch: bool) {
    let spawned = std::thread::Builder::new()
        .name("higanr-open".into())
        .spawn(move || {
            let r = if watch {
                open_watch_job(|| open_watch_net(lazy))
            } else {
                open_job(|| open_game_net(lazy))
            };
            let mut g = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            *g = Some(r);
        });
    if let Err(e) = spawned {
        game_net_problem(format!("ネットワーク: 開くスレッドの作成不能（{e}）。"));
        publish_internal(&lazy.link, 1);
        OPEN_STATE.store(OPEN_IDLE, Ordering::SeqCst);
    }
}

/// 観戦者のネットワークを開くよう頼む（ゲームのスレッド）。「ルームで観戦」が選ばれたときとLANの観戦コードを受けたときに呼ぶ。対戦のネットワークは開かない。
/// `OPEN_STATE`ごとの動作:
/// - `OPEN_IDLE`: 開くスレッドを作る
/// - `OPEN_CLOSING`: 後始末を終えたワーカーのスレッドに続けて開かせる（`SPECTATE_AFTER`）
/// - `OPEN_DONE`: 誰とも接続していない対戦のセッションか終わった観戦者のセッションなら手放し、ワーカーのスレッドが後始末した後に開かせる。使っているセッションなら断る（来ない見込み）
/// - `OPEN_BUSY`・`OPEN_REOPEN`: 何もしない
pub(super) fn request_spectate() {
    SPECTATE_REQUESTS.fetch_add(1, Ordering::Relaxed);
    for _ in 0..3 {
        match OPEN_STATE.load(Ordering::SeqCst) {
            OPEN_IDLE => {
                if OPEN_STATE
                    .compare_exchange(OPEN_IDLE, OPEN_BUSY, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    // 下の`OPEN_CLOSING`の分岐で予定を書いた直後に後始末が終わり、ここへ来ることがある。
                    // ここで直接開くので予定を消す。残すと次の後始末の後にもう1本開いてしまう。
                    SPECTATE_AFTER.store(0, Ordering::SeqCst);
                    match LAZY.get() {
                        Some(lazy) => spawn_open(lazy, true),
                        None => OPEN_STATE.store(OPEN_IDLE, Ordering::SeqCst),
                    }
                    return;
                }
            }
            OPEN_CLOSING => {
                SPECTATE_AFTER.store(1, Ordering::SeqCst);
                if OPEN_STATE
                    .compare_exchange(
                        OPEN_CLOSING,
                        OPEN_REOPEN,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .is_ok()
                {
                    return;
                }
            }
            OPEN_DONE => {
                SPECTATE_AFTER.store(1, Ordering::SeqCst);
                let released = release_slot(|s| match s {
                    // 対戦のセッションはまだ誰とも接続していないときだけ手放す。メニューが「ルームで観戦」を出すのもこのときだけ。
                    Slot::Play(p) => matches!(p.np.ui_conn(0).0, Conn::Waiting),
                    // 観戦者のセッションは観戦が終わってルームのスレッドが最後の状態を書き終えたら手放す。
                    Slot::Watch(w) => w.wp.is_ended() && spectate_join::finished(),
                });
                if !released {
                    SPECTATE_AFTER.store(0, Ordering::SeqCst);
                    SPECTATE_REFUSED.fetch_add(1, Ordering::Relaxed);
                }
                return;
            }
            _ => return,
        }
    }
}

/// `request_spectate`が今のセッションを手放せずに断った回数（来ない見込み。本ログ用）。
pub(super) static SPECTATE_REFUSED: AtomicU32 = AtomicU32::new(0);
/// `request_spectate`が呼ばれた回数（本ログ用）。
pub(super) static SPECTATE_REQUESTS: AtomicU32 = AtomicU32::new(0);

/// 検査用。1にすると次の`spectate_asked`がtrueを返して0に戻す。検査はウィンドウから文字を打てないので観戦の決定をこれで作る。
#[cfg(test)]
pub(super) static FORCE_SPECTATE_OPEN: AtomicU32 = AtomicU32::new(0);

/// このtickにメニューで「ルームで観戦」が選ばれたかどうか。
pub(super) fn spectate_asked(out: &UiOut) -> bool {
    #[cfg(test)]
    if FORCE_SPECTATE_OPEN.swap(0, Ordering::SeqCst) != 0 {
        return true;
    }
    out.spectate_open
}

/// 起動時にrollbackのフックを書くかどうかを決める同期方式。
/// - 対戦: いつもrollback。iniがdelay方式でもキャラセレクトのCtrl+Tabでrollbackに切り替えられるようにするため
/// - 観戦者: iniのとおり。観戦者はマッチを動かさないのでdelay方式ならここでは1バイトも書かない。早送りに要る走査のcallは`arm_watch_scan`が書く
pub(super) fn install_wish(s: &NetSettings) -> higanr_core::wire::Mode {
    if s.code_side == Some(CodeSide::Spectate) {
        s.mode_wish().mode
    } else {
        higanr_core::wire::Mode::Rollback
    }
}

/// 対戦のセッションの設定。`open_net`と`open_game_net`で同じ値にする。`rb_wired`はrollbackのフックを全部書けたかどうか。
pub(super) fn play_config(s: &NetSettings, rb_wired: bool) -> netplay::Config {
    netplay::Config {
        check: s.check,
        wait_budget_us: s.wait_budget_us,
        lat_plan: s.lat_plan,
        // タイトルのデモとリプレイの再生も場面2になる。ネットワークの選択を通っていない場面2では同期を始めない。
        require_net_selection: true,
        // HELLOで伝える同期方式の希望。rollbackのフックを全部書けていなければiniがrollbackでもdelay方式を伝える。
        // rollbackと伝えると相手は予測で進めるのにこちらは待つことになる。
        mode_wish: s.mode_wish_if(rb_wired),
        rollback_ahead: s.rollback_ahead,
        // rollbackができるかどうか（HELLOの`+3`のbit1）。希望とは別に伝える。
        // 両者ともできれば希望がdelay方式でもキャラセレクトのCtrl+Tabでrollbackに切り替えられる。
        rollback_able: rb_wired,
        // ゲーム内のメニューの実行では両者が「妖怪 対 妖怪」を選んでREADYを送り合うと対戦が成立する（`match_gate`）。
        // `offer`と`answer`の実行では接続したときに成立する。
        match_gate: s.code_side == Some(CodeSide::Game),
        // ディレイをホストが決める（`delay_pick`）のもゲーム内のメニューの実行だけ。iniに検査用の`lat_plan`があればその予定を使う。
        delay_pick: s.code_side == Some(CodeSide::Game) && s.lat_plan.is_empty(),
        // フレームの始まりで相手の入力ワードを待つ時間の上限（iniの`head_wait`。既定1）。0なら待たない。
        head_wait_cap_us: if s.head_wait {
            netplay::HEAD_WAIT_CAP_US
        } else {
            0
        },
        // ホストの決め方はゲーム内のメニューの監視の処理が接続ごとに決める（`LinkSlot::set_host_pick`）。
        host_pick: None,
    }
}

/// 接続コードを受け渡すクリップボードを開く。iniが`clipboard = file`なら接続コードのフォルダにあるファイルを代わりに使う（開発用）。
fn open_clipboard(s: &NetSettings, lazy: &LazyNet) -> Result<Box<dyn Clipboard>, String> {
    Ok(match (s.clipboard, lazy.code_dir.as_deref()) {
        (ClipboardKind::System, _) => Box::new(SystemClipboard),
        (ClipboardKind::File, Some(d)) => {
            std::fs::create_dir_all(d)
                .map_err(|e| format!("場所 {} の作成不能: {e}", d.display()))?;
            Box::new(FileClipboard::new(d.to_path_buf()))
        }
        (ClipboardKind::File, None) => return Err("接続コードの場所が未決定".to_string()),
    })
}

/// 入力欄のコピーか貼り付けを別のスレッドに頼む（ゲームのスレッド）。クリップボードはそのスレッドが開く。戻り値: 頼めたかどうか
pub(super) fn ask_field_clip(a: higanr_core::net_menu::ClipAsk) -> bool {
    crate::field_clip::ask(a, || {
        let lazy = LAZY.get().ok_or("ゲーム内のメニューが未設定")?;
        open_clipboard(&lazy.settings, lazy)
    })
}

/// 監視の処理が使うクリップボードの組。1つ目は接続コードの受け渡し（`GameUi::clip`）、2つ目は観戦コードの書き込み（`GameUi::spectate_clip`）に使う。
/// - LAN以外の接続: 1つ目が利用者のクリップボード。2つ目は`None`で、観戦コードも1つ目に書く
/// - LANの接続: 1つ目はLANの運び手（`LanBridge`）につながる。2つ目が利用者のクリップボード。開けなければ`None`にして接続を続ける。観戦コードのコピーだけができない
type CodeClips = (Box<dyn Clipboard>, Option<Box<dyn Clipboard>>);
pub(super) fn code_clips(
    lan: Option<&Arc<LanBridge>>,
    open: impl FnOnce() -> Result<Box<dyn Clipboard>, String>,
) -> Result<CodeClips, String> {
    let Some(bridge) = lan else {
        return Ok((open()?, None));
    };
    let spectate = match open() {
        Ok(c) => Some(c),
        Err(e) => {
            game_net_note(format!(
                "LAN: 観戦コードをコピーするクリップボードを開けない（{e}）"
            ));
            None
        }
    };
    Ok((Box::new(LanClip(Arc::clone(bridge))), spectate))
}

/// 対戦のネットワークを開く（開くスレッド。`code_side = game`）。受信ソケット・STUNの問い合わせ・監視の処理・セッションを用意する。
/// 手順は`open_net`の接続コードを使う場合と同じ。接続コードのフォルダに触るのは`clipboard = file`のときだけ。
pub(super) fn open_game_net(lazy: &'static LazyNet) -> Result<Box<NetSlot>, String> {
    // LANの接続を頼まれていたらLANの設定で開き、接続コードはLANの運び手に渡す。
    let lan = LAN_OPEN.lock().unwrap_or_else(|e| e.into_inner()).take();
    let named = match &lan {
        Some(l) => lan_net_settings(lazy.settings_now(), l.ip, l.scope, Some(l.role)),
        None => lazy.settings_now(),
    };
    let s = &named;
    // 役割を決める乱数。iniにあればその値を使う。なければ開くたびに作る。
    let nonce = s.role_nonce.unwrap_or_else(default_nonce);
    let rb_wired = crate::rollback_play_win::armed();
    let cfg = play_config(s, rb_wired);
    let lan_bridge = lan.map(|l| l.bridge);
    let (clip, spectate_clip) = code_clips(lan_bridge.as_ref(), || open_clipboard(s, lazy))?;
    let net_code_game::Opened {
        np,
        net,
        watch,
        recv,
        local: local_addr,
        timer,
        note,
    } = net_code_game::open_set(
        s,
        cfg,
        nonce,
        net_code::Timing::default(),
        crate::notify_win::connected,
        // 同期方式とディレイはファイルを通さずメニューから直接受け取る。`pid`はファイルの照合用なのでここでは使われない。
        net_code::ModeCtx::new(s, std::process::id(), rb_wired),
        GameUi {
            link: Arc::clone(&lazy.link),
            clip,
            // ルームサーバーへの接続はOSのプロキシの設定に従う（`RoomOptions::product`）。
            room: s.room_server.clone().map(RoomOptions::product),
            // 入ったルーム名を`room`に書き戻すini。
            ini_path: lazy.ini_path.clone(),
            // 前の接続で使ったコードを貼られたら断る。
            spent: spent_sessions(),
            lan: lan_bridge,
            spectate_clip,
        },
    )?;
    let local = local_addr.map_or("（分からない）".to_string(), |a| a.to_string());
    let stun = watch.facts().stun;
    // 前の接続の監視の処理を置き換える。もう止めてあり、文は後始末のときに本ログ用に残してある。
    *CODE_WATCH.lock().unwrap_or_else(|e| e.into_inner()) = Some(watch);
    CODE_NOTES_ARCHIVED.store(false, Ordering::SeqCst);
    set_open_info(local_addr, s.scope, stun);
    KEEP_AFTER_SCRIPT.store(
        u32::from(s.after_script == AfterScript::Keep),
        Ordering::SeqCst,
    );
    *RECV.lock().unwrap_or_else(|e| e.into_inner()) = Some(recv);
    start_relink_thread();
    let nth = LINKS_CLOSED.load(Ordering::SeqCst) + 1;
    let how = if nth == 1 {
        "最初の操作で開きました".to_string()
    } else {
        format!("操作で開き直しました（{nth} 回目の接続）")
    };
    game_net_open_note(format!(
        "ネットワーク: ゲーム内のメニューの{how}。受信ソケット {local}（role_nonce {nonce}。待ちは{}）{note}",
        wait_text(timer)
    ));
    Ok(Box::new(NetSlot { np, net }))
}

/// 対戦のネットワークを開く処理`open`を呼び、失敗とパニックの理由を本ログに書く（開くスレッド）。
/// ゲームのスレッドへは失敗したことだけを渡す。ゲームのスレッドで`Mutex`を待ったり文字列を作ったりしないため。
pub(super) fn open_job(open: impl FnOnce() -> Result<Box<NetSlot>, String>) -> Result<Pending, ()> {
    OPEN_TRIES.fetch_add(1, Ordering::Relaxed);
    let r = catch_unwind(AssertUnwindSafe(open))
        .unwrap_or_else(|_| Err("ネットワークを開く処理でパニックしました".to_string()));
    match r {
        Ok(slot) => Ok(Pending::Play(slot)),
        Err(why) => {
            game_net_problem(format!(
                "ネットワーク: 開けませんでした（{why}）。メニューからやり直せます。"
            ));
            Err(())
        }
    }
}

/// `open_job`と同じことを観戦者のネットワークでする。
pub(super) fn open_watch_job(
    open: impl FnOnce() -> Result<Box<WatchNetSlot>, String>,
) -> Result<Pending, ()> {
    OPEN_TRIES.fetch_add(1, Ordering::Relaxed);
    let r = catch_unwind(AssertUnwindSafe(open))
        .unwrap_or_else(|_| Err("観戦者のネットワークを開く処理でパニックしました".to_string()));
    match r {
        Ok(slot) => Ok(Pending::Watch(slot)),
        Err(why) => {
            game_net_problem(format!(
                "観戦: 観戦者のネットワークが開けませんでした（{why}）。メニューからやり直せます。"
            ));
            Err(())
        }
    }
}

/// 入る観戦用のルームの名前と左上に出す名前を返す。
/// - 一覧から選んだとき: 観戦用のルームの名前は選んだ行のハッシュから戻す。左上には「1P名 vs 2P名」を出す
/// - 観戦の「ルームマッチ」で名前を打ったとき: 観戦用のルームの名前は打った名前から作る。左上には打った名前を出す
pub(super) fn watch_target(link: &UiLink) -> Result<(higanr_core::room::RoomName, String), String> {
    if let Some(row) = link.spectate_pick() {
        let room = row
            .room_name()
            .ok_or("一覧から選んだ行の観戦用のルーム名が規則の範囲外")?;
        return Ok((room, format!("{} vs {}", row.p1.as_str(), row.p2.as_str())));
    }
    let buf = link
        .spectate_name()
        .ok_or("ルーム名が未設定（メニューは名を設定してから指示を送る）")?;
    // メニューも同じ`RoomName::parse`で調べてから渡すが、ここでも調べる。`RoomNameError`の`Debug`は位置と数だけなので打った名前が本ログに出ることはない。
    let name = buf
        .parse()
        .map_err(|e| format!("ルーム名が規則の範囲外: {e:?}"))?;
    Ok((name.spectate_of(), name.as_str().to_string()))
}

/// 観戦者のネットワークを開く（開くスレッド）。受信ソケット・STUNの問い合わせ・受信スレッド・観戦者のセッション・観戦者のルームのスレッドを用意する。
/// 観戦用のコードはルームが運ぶので接続コードの監視の処理は作らない。ルーム名は本ログに書かない。
pub(super) fn open_watch_net(lazy: &'static LazyNet) -> Result<Box<WatchNetSlot>, String> {
    // LANの観戦を頼まれていたら受け取った観戦コードを使ってLANの設定（自分のLANのアドレス・STUNなし）で開く。
    // 時間がたった観戦コードは別の観戦のために受けたものなので使わない。
    let lan = LAN_WATCH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .filter(|w| w.at.elapsed() < LAN_WATCH_FRESH);
    let named = match &lan {
        Some(w) => lan_net_settings(lazy.settings_now(), w.ip, w.scope, None),
        None => lazy.settings_now(),
    };
    let s = &named;
    // LANの観戦と「観戦コード入力」はルームサーバーを使わない。
    // 「観戦コード入力」はクリップボードをここで1回だけ読む。読めなかったときの扱いは観戦者のルームのスレッドが決めて状態に書く。
    let by_code = lan.is_some() || lazy.link.spectate_by_code();
    let (source, shown) = if let Some(w) = lan {
        (JoinSource::Code(Ok(Some(w.code))), String::new())
    } else if by_code {
        let read = open_clipboard(s, lazy)?.read();
        (JoinSource::Code(read), String::new())
    } else {
        let (watch_room, shown) = watch_target(&lazy.link)?;
        let base = s
            .room_server
            .clone()
            .ok_or("ルームサーバー（room_server）がありません（観戦用のルームへ入れません）")?;
        (
            JoinSource::Room {
                room: RoomOptions::product(base),
                watch_room,
            },
            shown,
        )
    };
    let glyphs = higanr_core::overlay::ui_glyphs();
    let mut publisher = Publisher::new(
        Arc::clone(&lazy.link),
        sanitize_room(&shown, |c| glyphs.binary_search(&c).is_ok()),
        net_udp::now_unix() as u32,
    );
    publisher.publish(
        CodeState::SpectateJoining,
        if by_code {
            Event::None
        } else {
            Event::RoomJoining
        },
    );
    // 観戦者を見分けるためにJOINに入れる乱数。iniにあればその値を使う。
    let nonce = s.role_nonce.unwrap_or_else(default_nonce);
    let (bind, bind_note) = net_udp::resolve_bind(s)?;
    let (mut net, recv) = net_udp::open_for_code_scoped(s.scope, bind)?;
    let local_addr = net.local_addr();
    let local = local_addr.ok_or("受信ソケットが不明")?;
    let timer = net.high_resolution_wait();
    // 観戦者の候補（相手がこちらへ送るときの宛先）。返答に載せる。受信ソケットのアドレス・STUNで分かったアドレス・IPv6のアドレスが入る。
    // こちらからは相手（対戦のホストか中継役）の候補の全部にJOINを送り、最初にSTREAMが返った経路を使う（`Watcher`）。
    let mut note = String::new();
    // 中継する観戦者はUPnPで受信ポートの割り当ても頼む。中継役からの穴あけを助けるため。
    // STUNと並行に進める。結果は待たずに受信スレッドが後から確認する。
    let relay = s.relay && source.can_relay();
    let upnp = relay && net_udp::upnp_begin(s, &net, &mut note);
    let (mapped, stun) = net_udp::stun_state(s, &mut net, &mut note);
    let v6 = net_udp::open_ipv6(s, &net, &mut note);
    let own = s
        .candidates_for(local, mapped, v6)
        .map_err(|e| format!("{e}{note}"))?;
    net.note_own_candidates(own.as_slice());
    if upnp {
        net.plan_watch_upnp(WatchUpnpPlan::new(s.candidates, local, mapped, v6));
        note.push_str(" / 観戦者は UPnP の結果を待たずに接続します（結果は接続の後に確認）");
    }
    let slot = Arc::new(WatchSlot::new());
    if relay {
        slot.enable_relay(own);
    }
    let wp = WatchPlay::try_new(
        Arc::clone(&slot),
        WatchConfig {
            wait_budget_us: s.wait_budget_us,
            margin_frames: WATCH_MARGIN_FRAMES,
            // 検査の偽のゲームと違い本物のゲームは選択の画面を通る。
            require_net_selection: true,
            ff_fps: s.ff_fps,
        },
    )?;
    let kit = JoinKit {
        source,
        reader: Reader::new(s, nonce).with_v6(v6.is_some()),
        reply_name: higanr_core::handshake::Name::new(&s.name),
        own,
        slot,
        publisher,
    };
    // 作れなければ`net`と`recv`がここで破棄されて受信ソケットが閉じる。
    spectate_join::spawn(kit)?;
    set_open_info(local_addr, s.scope, stun);
    *RECV.lock().unwrap_or_else(|e| e.into_inner()) = Some(recv);
    start_relink_thread();
    // 遅れて入った観戦者を追いつかせる早送りのために走査のcallを書く。早送りは同期方式によらず使うので方式が分かる前のここで書く。
    // 書けなくても早送りができないだけで観戦は続く。
    game_net_note(format!("観戦: 早送り: {}", arm_watch_scan_at_open()));
    let nth = WATCHES_CLOSED.load(Ordering::SeqCst) + 1;
    game_net_note(format!(
        "観戦: {}で観戦者のネットワークを開いた（{nth} 回目。ルーム名・コードは記録しない）。受信ソケット {local}（待ちは{}）{bind_note}{note}",
        if by_code {
            "「観戦コード入力」"
        } else {
            "「ルームで観戦」"
        },
        wait_text(timer)
    ));
    Ok(Box::new(WatchNetSlot {
        wp,
        net,
        shots: Default::default(),
    }))
}

/// 別のスレッドが開いたセッションがあれば取り出して組み込む（ゲームのスレッド）。ロックが取れなければ次のtickに回す。
/// 開けなかったか組み込めなかったらメニューに知らせて`OPEN_IDLE`に戻す。
/// ロック待ちとメモリの確保をせず、文字列も作らない。開けなかった理由は開くスレッド（`open_job`）が書く。組み込めなかったセッションを破棄するときだけはメモリの解放が起きる。
pub(super) fn poll_pending() {
    if OPEN_STATE.load(Ordering::Acquire) != OPEN_BUSY {
        return;
    }
    let taken = match PENDING.try_lock() {
        Ok(mut g) => g.take(),
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner().take(),
        Err(std::sync::TryLockError::WouldBlock) => None,
    };
    let Some(r) = taken else {
        return;
    };
    let mut handed = false;
    let placed = match r {
        Ok(Pending::Play(slot)) => install_slot(slot),
        Ok(Pending::Watch(w)) => match install_placed(Slot::Watch(w)) {
            Ok(()) => true,
            Err(slot) => {
                handed = hand_off_unplaced(slot);
                false
            }
        },
        Err(()) => false,
    };
    if placed {
        return;
    }
    if let Some(l) = LAZY.get() {
        publish_internal(&l.link, 1);
    }
    if !handed {
        OPEN_STATE.store(OPEN_IDLE, Ordering::SeqCst);
    }
}

/// 組み込めなかった観戦者のセッションをワーカーのスレッドに渡して後始末させる（`relink_tick` → `close_watch`）。
/// 受け渡しのリングバッファが約8.8 MBあるのでゲームのスレッドで解放しないため。メモリの確保もロック待ちもしない。
/// 戻り値: 渡したかどうか。渡したら状態は`OPEN_CLOSING`になる。渡せなければセッションをここで破棄する。
fn hand_off_unplaced(slot: Slot) -> bool {
    let Slot::Watch(w) = slot else {
        return false;
    };
    if RELINK_STARTED.load(Ordering::Acquire) == 0 {
        return false;
    }
    let Some(lazy) = LAZY.get() else {
        return false;
    };
    let Ok(mut mailbox) = CLOSING.try_lock() else {
        return false;
    };
    if mailbox.is_some() {
        return false;
    }
    let link = Arc::clone(&lazy.link);
    let mark = link.order_mark();
    *mailbox = Some(Closing {
        slot: Released::Watch(w),
        link,
        mark,
    });
    OPEN_STATE.store(OPEN_CLOSING, Ordering::SeqCst);
    true
}

/// 対戦のセッションを`NET`に組み込んで動かす（ゲームのスレッド。`NET_ON`が0のとき）。戻り値: 組み込めたかどうか
pub(super) fn install_slot(slot: Box<NetSlot>) -> bool {
    install_placed(Slot::Play(slot)).is_ok()
}

/// `install_slot`の本体。対戦と観戦の両方に使う。組み込めなければセッションをそのまま返す。
/// 準備ができているかどうかはアトミック変数だけで調べる（`not_ready`）。直接読むアドレスは起動時に`arm_game_ui`が調べてある。
/// 観戦者のときは先頭のフックを設定しない。代わりに読み取りのスレッドが`_watch_frames.csv`を開くためのフラグ（`set_armed`）を立てる。
fn install_placed(slot: Slot) -> Result<(), Slot> {
    if NET_ON.load(Ordering::SeqCst) != 0
        || not_ready(SET_STATE_FN.load(Ordering::SeqCst)).is_some()
    {
        INSTALL_FAILS.fetch_add(1, Ordering::Relaxed);
        return Err(slot);
    }
    GAME_TID.store(current_tid(), Ordering::SeqCst);
    // カウンタは接続ごとに0から数える。
    // `publish`はCHECKのズレのフィールドを上書きしない。ここで消さないと前の接続のズレが次の接続の行に出る。
    NET_STATUS.reset();
    for a in [&RB_ABORTS, &RB_ABORT_FIRST, &RB_ABORT_FRAME] {
        a.store(0, Ordering::Relaxed);
    }
    let play = matches!(slot, Slot::Play(_));
    if !play {
        // 最初の`publish`より前に前の観戦の集計を消す。前の観戦の節は`close_watch`が書き終えている。
        WATCH_STATUS.reset();
        // 検査では立てない。静的変数は残るのでほかの検査でも`_watch_frames.csv`ができてしまう。
        #[cfg(not(test))]
        crate::spectate_watch::set_armed();
    }
    // SAFETY: `NET_ON`が0の間は`route`・`match_start_on`・`rb_slot`がセッションに触らない。
    // ここはゲームのスレッドで、`NET`に触るのもゲームのスレッドだけ。
    unsafe { *NET.0.get() = Some(slot) };
    NET_ARMED.store(1, Ordering::SeqCst);
    if play {
        install_head_wait();
    }
    NET_ON.store(1, Ordering::Release);
    OPEN_STATE.store(OPEN_DONE, Ordering::SeqCst);
    Ok(())
}

/// ネットワークを開いている最中かどうか。`ui_only_step`がメニューに`NetPhase::Opening`を見せる条件と同じ。
pub(super) fn net_opening() -> bool {
    matches!(OPEN_STATE.load(Ordering::Relaxed), OPEN_BUSY | OPEN_REOPEN)
}

/// 役割を決める乱数の既定値。iniに`nonce`がないときに使う。時刻とプロセス番号から作る。
pub(super) fn default_nonce() -> u64 {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let mut z = t ^ (u64::from(std::process::id()) << 32);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z ^ (z >> 31)
}

/// 接続コードの監視の処理。`code_side`が`offer`・`answer`・`game`の実行だけが持つ。
/// 接続したとき・ネットワークが終わったとき・諦めたときに自分で止まる。止まった後も文と数を読むので破棄しない。
/// ゲーム内のメニューの実行では接続の後始末のときに止め、次の接続を開くときに置き換える。
pub(super) static CODE_WATCH: std::sync::Mutex<Option<net_code::Watch>> =
    std::sync::Mutex::new(None);
/// 観戦用のコードの監視の処理。`code_side = spectate`の実行だけが持つ。止まった後も文と数を読むので破棄しない。
pub(super) static WATCH_CODE: OnceLock<spectate_watch_code::WatchCode> = OnceLock::new();
/// 最後にネットワークを開いたときの受信ソケットのアドレス・範囲・STUNの結果。試験のまとめに書く。
pub(super) static OPEN_INFO: std::sync::Mutex<Option<OpenInfo>> = std::sync::Mutex::new(None);

fn set_open_info(local: Option<SocketAddr>, scope: Scope, stun: Stun) {
    *OPEN_INFO.lock().unwrap_or_else(|e| e.into_inner()) = Some(OpenInfo { local, scope, stun });
}

/// 受信を待つ方法を本ログに書く文。`timer`は高分解能の待機タイマーを使えるかどうか。
pub(super) fn wait_text(timer: bool) -> &'static str {
    if timer {
        "高分解能の待機タイマー"
    } else {
        "イベントだけ（ms に丸められる）"
    }
}

/// 起動時にネットワークを開いてセッションを組み込む（読み取りのスレッド）。動かし始めるのは`start_net`。戻り値は本ログに書く文。
/// `code_dir`: 接続コードのフォルダ / `spectate_dir`: 観戦用のコードのフォルダ
/// どちらもゲームのフォルダの外であることを`RealScriptHost::arm_net`が調べてから渡す。
pub fn open_net(
    s: &NetSettings,
    set_state_fn: u32,
    code_dir: Option<PathBuf>,
    spectate_dir: Option<PathBuf>,
) -> Result<String, String> {
    if RECV.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
        return Err("ネットワークは既に開いています".to_string());
    }
    let nonce = s.role_nonce.unwrap_or_else(default_nonce);
    // 監視の処理を作る前に失敗すると接続コードのウィンドウの「状態」の行に何も出ない。代わりにここでコードのフォルダへ文を書く。
    let status_dir = code_dir.clone();
    let not_started = |e: String| {
        if let (Some(side), Some(d)) = (s.code_side, status_dir.as_deref()) {
            net_code::say_not_started(d, side);
        }
        e
    };
    // `bind = auto:ポート`なら経路表を見て自分のアドレスを決める。決められなければネットワークを開かない。
    let (bind, bind_note) = net_udp::resolve_bind(s).map_err(not_started)?;
    let bind_note = if bind_note.is_empty() {
        bind_note
    } else {
        format!(" / {bind_note}")
    };
    let (mut net, th) = match s.code_side {
        None => net_udp::open_scoped(s.scope, bind, &s.peer_addrs())?,
        Some(_) => net_udp::open_for_code_scoped(s.scope, bind).map_err(not_started)?,
    };
    let local_addr = net.local_addr();
    let local = local_addr.map_or("（分からない）".to_string(), |a| a.to_string());
    let timer = net.high_resolution_wait();
    if s.code_side == Some(CodeSide::Spectate) {
        // 観戦者。対戦のセッションの代わりに観戦用のコードの監視の処理と`WatchPlay`を用意する。
        let Some(dir) = code_dir else {
            return Err(not_started("接続コードの場所が未決定".to_string()));
        };
        let slot = std::sync::Arc::new(WatchSlot::new());
        let (w, note) = spectate_watch_code::start(
            s,
            dir,
            nonce,
            std::sync::Arc::clone(&slot),
            net_code::Timing::default(),
        )
        .map_err(not_started)?;
        let wp = WatchPlay::try_new(
            slot,
            WatchConfig {
                wait_budget_us: s.wait_budget_us,
                margin_frames: WATCH_MARGIN_FRAMES,
                // 検査の偽のゲームと違い本物のゲームは選択の画面を通る。
                require_net_selection: true,
                ff_fps: s.ff_fps,
            },
        )
        .map_err(not_started)?;
        // 断られたら`th`と監視の処理`w`はここで破棄されて止まる。
        arm_watch(
            WatchNetSlot {
                wp,
                net,
                shots: Default::default(),
            },
            set_state_fn,
        )?;
        // 読み取りのスレッドが`_watch_frames.csv`を開くためのフラグ（`script_watch`）。検査も呼ぶ`arm_watch`の中では立てない。静的変数なのでほかの検査に残る。
        crate::spectate_watch::set_armed();
        let _ = WATCH_CODE.set(w);
        set_open_info(local_addr, s.scope, Stun::NotUsed);
        *RECV.lock().unwrap_or_else(|e| e.into_inner()) = Some(th);
        NET_ARMED.store(1, Ordering::SeqCst);
        return Ok(format!(
            "受信ソケット {local} を開き、観戦者のセッションを置いた（見るだけの側。待ちは{}）{bind_note}{note}",
            wait_text(timer)
        ));
    }
    // rollbackのフックを全部書けたかどうか。書けていなければHELLOでdelay方式を伝える。
    let rb_wired = crate::rollback_play_win::armed();
    let cfg = play_config(s, rb_wired);
    // 秘密の乱数・STUN・セッションの設定は通信層で用意する。
    // 接続コードを使う場合のセッションの設定は監視の処理が相手のコードを読んでから書く。
    let (np, note, watch, stun) = match (s.code_side, code_dir) {
        (None, _) => {
            let (link_cfg, note, stun) = net_udp::prepare_link_stun(s, &mut net, nonce)?;
            (NetPlay::new(link_cfg, cfg, &mut net), note, None, stun)
        }
        (Some(_), Some(dir)) => {
            let slot = std::sync::Arc::new(netplay::LinkSlot::new());
            let (w, note) = net_code::start(
                s,
                dir,
                &mut net,
                nonce,
                std::sync::Arc::clone(&slot),
                net_code::Timing::default(),
                crate::notify_win::connected,
                // 接続コードのウィンドウで選んだ同期方式とディレイ（`mode.txt`）は書いてあるプロセス番号が自分と同じときだけ使う。前の実行の残りを使わないため。
                net_code::ModeCtx::new(s, std::process::id(), rb_wired),
            )
            .map_err(not_started)?;
            // STUNには受信ソケットを開くときに問い合わせてあり、結果は監視の処理が持つ。
            let stun = w.facts().stun;
            (
                NetPlay::with_code_slot(slot, cfg, &mut net),
                note,
                Some(w),
                stun,
            )
        }
        (Some(_), None) => return Err("接続コードの場所が未決定".to_string()),
    };
    // 観戦のホスト（iniの`[spectate] enable = 1`）。セッションに配信用のリングバッファを付けて観戦用のコードを用意する。使わない設定なら何もしない。
    let mut np = np;
    let (spectate, spectate_note) = spectate_host::arm(s, spectate_dir, local_addr, &mut np);
    // 断られたら`th`と監視の処理`watch`はここで破棄されて止まる。
    arm_net(NetSlot { np, net }, set_state_fn)?;
    let spectate_note = match spectate {
        Some(p) => p.commit(&th),
        None => spectate_note,
    };
    if let Some(w) = watch {
        *CODE_WATCH.lock().unwrap_or_else(|e| e.into_inner()) = Some(w);
    }
    set_open_info(local_addr, s.scope, stun);
    KEEP_AFTER_SCRIPT.store(
        u32::from(s.after_script == AfterScript::Keep),
        Ordering::SeqCst,
    );
    *RECV.lock().unwrap_or_else(|e| e.into_inner()) = Some(th);
    NET_ARMED.store(1, Ordering::SeqCst);
    Ok(format!(
        "受信ソケット {local} を開き、セッションを置いた（role_nonce {nonce}。待ちは{}）{bind_note}{note}{spectate_note}",
        wait_text(timer)
    ))
}

/// 試験のまとめに書く値を静的変数から集める（読み取りのスレッド）。ネットワークを開いていなければ`open`と`code`は`None`。
pub fn trial_host() -> HostFacts {
    HostFacts {
        open: OPEN_INFO.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        code: CODE_WATCH
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(net_code::Watch::facts)
            .or_else(|| WATCH_CODE.get().map(spectate_watch_code::WatchCode::facts)),
        net_panicked: NET_PANICKED.load(Ordering::Relaxed) != 0,
        replay: crate::replay_save_win::facts(),
        menu: menu_net(),
    }
}

/// ゲーム内のメニューの実行でネットワークを開く操作をしたかどうか（読み取りのスレッド）。
/// 開くスレッドを作れなかったときは`OPEN_TRIES`が増えない。そのときに書かれる文（`game_net_note`）があるかどうかも見る。
pub(super) fn menu_net() -> MenuNet {
    let noted = GAME_NET_NOTES
        .lock()
        .map(|g| !g.is_empty())
        .unwrap_or(false);
    menu_net_of(
        LAZY.get().is_some(),
        OPEN_TRIES.load(Ordering::Relaxed) > 0 || noted,
    )
}

pub(super) fn menu_net_of(menu_placed: bool, asked: bool) -> MenuNet {
    match (menu_placed, asked) {
        (false, _) => MenuNet::NotMenu,
        (true, false) => MenuNet::NotAsked,
        (true, true) => MenuNet::Asked,
    }
}
