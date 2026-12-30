//! 観戦者のゲームの側。対戦のホストの接続先を受け取って観戦を始めさせ、終わるまでの状態をメニューに出す。
//! ホストとの通信（JOINを送りSTREAMを受ける）は受信スレッドがする。ここではその設定を`WatchSlot`に書くだけ。
//!
//! 接続先の受け取り方（`JoinSource`）:
//! - ルーム: 観戦用のルーム（`RoomName::spectate_of`）に`guest`の役で入り、配信側が登録した観戦用のコード（種別3）を受け取る。返答（種別4）で自分のアドレスを知らせ、配信側に穴あけをしてもらう
//! - 観戦コード: メニューの「観戦コード入力」とLANの観戦。コードの文字列をもう持っているのでルームへは入らない。返答を出さず穴あけもないので外から届くポート（同じLAN・UPnPで開けたポート）のホストにだけ接続できる
//!
//! その後はどちらも同じ:
//! 1. `WatchSlot`に設定を書く。受信スレッドがホストへJOINを送り始める
//! 2. ホストの最初のSTREAMを待つ（`WatchSlot::is_joined`）。上限は`LINK_TIMEOUT_MS`か`CODE_LINK_TIMEOUT_MS`
//! 3. 観戦の終わりを待ち（`WatchSlot::is_done`）、終わった理由を状態に書く
//!
//! 守る前提:
//! - 専用のスレッド（`higanr-spectate`）で動かす。作るのは`script_win::open_watch_net`
//! - ゲームのスレッドは何も呼ばず、終わったかどうか（`finished`）を読むだけ。確保とブロッキングI/Oはこのスレッドと`RoomConn`の受信スレッドでする
//! - 状態は`UiLink`へ書く。観戦の終わりの理由を左上に残すため観戦者のセッションを手放しても消さない（`NetUi::after_watch_teardown`）
//! - `UiLink`の指示を読むのもこのスレッド。`Order::SpectateCancel`なら取りやめ、ほかは読み捨てる
//! - ルーム名は本ログに書かない。`Debug`にもルーム名・秘密の乱数・コード・アドレスを出さない
#![forbid(unsafe_code)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use higanr_core::candidate::Candidates;
use higanr_core::code;
use higanr_core::handshake::Name;
use higanr_core::net_menu::{
    CodeState, Event, NAME_UNITS, Note, ROOM_UNITS, sanitize_name, spectate_failure_event,
    spectate_state_of,
};
use higanr_core::room::{Event as RoomEvent, Failure, RoomName, Why};
use higanr_core::spectate_room::{Joiner, JoinerAction, JoinerFailure, JoinerPhase};

use crate::net_room::{RoomConn, RoomOptions, TransportNote};
use crate::net_ui::{Order, UiLink};
use crate::spectate_watch::WatchSlot;
use crate::spectate_watch_code::{Reader, Step};
use crate::trial_summary::Refusal;

/// `Runner::step`を呼ぶ間隔。取りやめと状態の更新は最大でこの長さだけ遅れる。
const POLL: Duration = Duration::from_millis(50);

/// ルームの経路で返答を出してからホストの最初のSTREAMを待つ長さ（ms）。過ぎたら「接続できなかった」で終える。
/// 穴あけ（200 msごとに5回）とJOINの送り直し（250 msごと）には十分な長さ。NATが厳しくて接続できない相手を待ち続けないための上限でもある。
/// 実回線では検証していない。
pub const LINK_TIMEOUT_MS: u64 = 30_000;

/// 観戦コードの経路でJOINを送り始めてからホストの最初のSTREAMを待つ長さ（ms）。
/// 穴あけを待たないので届くホスト（LAN・開いたポート）ならJOINを数回送り直す（250 msごと）うちに答えが来る。届かないホストを長く待たないよう短くする。
pub const CODE_LINK_TIMEOUT_MS: u64 = 10_000;

// ---------------- 数 ----------------

/// 数えるイベント。`JoinCounts`の添字。
#[derive(Debug, Clone, Copy)]
pub enum Stat {
    Entered,
    /// 役が`host`だった。閉じてあとで入り直す。今のサーバーは配信側のいないルームを`room_full`で断る（`FailFull`）ので起きない。
    WrongRole,
    CodesReceived,
    RepliesSent,
    CodeUnreadable,
    /// 観戦用のコードは読めたのに返答を出せなかった。ホストの候補がネットワークの範囲の外・返答を作れない・サーバーへ送れないのどれか。
    ReplyFailed,
    // 下の`Fail…`はルームの失敗。応答なし・ルーム名・観戦拒否なら観戦を終える。ほかは間隔を空けて入り直す。
    FailUnresponsive,
    FailRate,
    FailFull,
    FailExpired,
    FailPeerLeft,
    FailBadName,
    /// 対戦する2人のどちらかが観戦を許可していない（4403）。
    FailRefused,
    /// 30分待っても配信側に会えなかった。
    GaveUp,
    /// ホストの最初のSTREAMが来ないまま終えた。上限は`LINK_TIMEOUT_MS`、観戦コードの経路では`CODE_LINK_TIMEOUT_MS`。
    LinkTimeout,
    Cancelled,
    Linked,
    /// 観戦が終わった（`WatchPlay`が`Ended`になった）。相手のBYE・自分のEsc・ストリームの途切れなど。
    Ended,
    ConnectErrors,
    /// ルームの通信の失敗の記録（`TransportNote`）の数。
    Transport,
    /// 読み捨てた指示の数。観戦中に選ばれた観戦の「ルームマッチ」など。
    IgnoredOrders,
    /// スレッドがパニックで止まった。
    Panicked,
    /// 観戦コードの経路で始めた。ルームへは入らない。
    ByCode,
    /// 観戦コードの期限は切れていたが時計のずれを見込んで接続しに行った。
    ExpiredButTried,
    /// `Linked`のうち最初のSTREAMがIPv6で届いたもの。
    LinkedV6,
    /// `LinkTimeout`のうちホストから何の返事もなかったもの。
    Unreached,
    /// `LinkTimeout`のうちホストに満員で断られ続けたもの。
    FullBeforeJoin,
}

const STAT_COUNT: usize = Stat::FullBeforeJoin as usize + 1;

/// ある時点の数のコピー。`Stat`を添字にして読む。
#[derive(Clone, Copy)]
pub struct JoinCounts([u32; STAT_COUNT]);

impl std::ops::Index<Stat> for JoinCounts {
    type Output = u32;

    fn index(&self, s: Stat) -> &u32 {
        &self.0[s as usize]
    }
}

impl std::fmt::Debug for JoinCounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text())
    }
}

impl JoinCounts {
    pub fn text(&self) -> String {
        let head = if self[Stat::ByCode] > 0 {
            format!(
                "観戦者（観戦コードでホストへ直に接続する。ルームへは入らない。期限切れでも接続しに行った {}）",
                self[Stat::ExpiredButTried]
            )
        } else {
            "観戦者のルーム（観戦用のルームへ入り、相手の観戦コードを受けて返答コードを出す）"
                .to_string()
        };
        let mut t = format!(
            "{head}: 入った {}（役が逆で閉じて入り直した {}）・観戦コードを受けた {}・返答コードを出した {}（コードを読めず {}・返せず {}）・ルームの失敗（応答なし {}・混雑 {}・満員 {}・期限 {}・相手が抜けた {}・ルーム名 {}・観戦拒否 {}）・30 分待って諦めた {}・接続できずに終えた {}・取りやめた {}・接続した {}（うち IPv6 のアドレスで接続 {}）・観戦が終わった {}・接続できなかった {}・運びの記録 {}・読み捨てた指示 {}{}",
            self[Stat::Entered],
            self[Stat::WrongRole],
            self[Stat::CodesReceived],
            self[Stat::RepliesSent],
            self[Stat::CodeUnreadable],
            self[Stat::ReplyFailed],
            self[Stat::FailUnresponsive],
            self[Stat::FailRate],
            self[Stat::FailFull],
            self[Stat::FailExpired],
            self[Stat::FailPeerLeft],
            self[Stat::FailBadName],
            self[Stat::FailRefused],
            self[Stat::GaveUp],
            self[Stat::LinkTimeout],
            self[Stat::Cancelled],
            self[Stat::Linked],
            self[Stat::LinkedV6],
            self[Stat::Ended],
            self[Stat::ConnectErrors],
            self[Stat::Transport],
            self[Stat::IgnoredOrders],
            if self[Stat::Panicked] > 0 {
                "・パニックでこの処理を停止"
            } else {
                ""
            },
        );
        // ホストに直接届かない観戦者がどれだけいるかを見る行。サーバーで中継する機能を作るかどうかを決める材料にする。
        if self[Stat::Unreached] > 0 {
            t.push_str(&format!(
                "\n観戦者: ホストに届かず観戦できなかった {} 回（JOIN にホストの返事なし）",
                self[Stat::Unreached]
            ));
        }
        if self[Stat::FullBeforeJoin] > 0 {
            t.push_str(&format!(
                "\n観戦者: ホストの観戦者が満員で入れなかった {} 回（JOIN に満員の BYE）",
                self[Stat::FullBeforeJoin]
            ));
        }
        t
    }
}

/// 観戦者のルームのスレッドと、それを止めたり数を読んだりする側が共有するもの。
#[derive(Debug, Default)]
pub struct JoinShared {
    stop: AtomicBool,
    /// スレッドが最後の状態を書き終えたかどうか。
    finished: AtomicBool,
    thread: Mutex<Option<JoinHandle<()>>>,
    stats: [AtomicU32; STAT_COUNT],
    /// ルームの通信の失敗の記録（`TransportNote`の`Debug`）。数だけではルームに入れなかった原因が分からないので先頭の`NOTES_MAX`件を本ログに出す。
    /// 中身はWinHTTPの段階とエラー番号・バイナリ・送信の失敗だけ。ルーム名とアドレスは含まない。
    notes: Mutex<Vec<String>>,
}

/// `JoinShared::notes`に残す数の上限。入り直しが続いても本ログの行が長くなり続けないようにする。
const NOTES_MAX: usize = 8;

impl JoinShared {
    fn bump(&self, s: Stat) {
        if let Some(a) = self.stats.get(s as usize) {
            a.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn note_transport(&self, notes: Vec<TransportNote>) {
        let mut kept = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        for n in notes {
            self.bump(Stat::Transport);
            if kept.len() < NOTES_MAX {
                kept.push(format!("{n:?}"));
            }
        }
    }

    pub fn line(&self) -> String {
        let mut t = self.counts().text();
        let kept = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        if !kept.is_empty() {
            t.push_str(&format!("・運びの記録の文 [{}]", kept.join(" / ")));
        }
        t
    }

    pub fn counts(&self) -> JoinCounts {
        JoinCounts(std::array::from_fn(|i| {
            self.stats.get(i).map_or(0, |a| a.load(Ordering::Relaxed))
        }))
    }

    #[cfg(test)]
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// 止めてスレッドが終わるのを待つ（最長でポーリング1回分）。
    fn stop_and_join(&self) {
        self.stop();
        let h = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = h {
            let _ = h.join();
        }
    }
}

// ---------------- 動いているスレッド（プロセスで1本）----------------

/// スレッドの状態。0 = ない（作っていないか後始末した）、1 = 動いている、2 = 最後の状態を書き終えて終わった
static RUN: AtomicU32 = AtomicU32::new(0);
/// 今のスレッドの共有。スレッドが終わっても後始末するまで残る。読み取りのスレッドとワーカーのスレッドが使い、ゲームのスレッドは触らない。
static ACTIVE: Mutex<Option<Arc<JoinShared>>> = Mutex::new(None);
/// 観戦者のルームのスレッドが最後の状態を書き終えたかどうか。ゲームのスレッド用なのでアトミック変数を1つ読むだけにする。
pub fn finished() -> bool {
    RUN.load(Ordering::Acquire) == 2
}

/// 検査だけ: `RUN`を直接設定する。`tests::TEST_LOCK`を取ってから呼ぶ。
#[cfg(test)]
pub(crate) fn set_run_for_test(v: u32) {
    RUN.store(v, Ordering::SeqCst);
}

/// 観戦者のルームのスレッドを止めて待ち、最後の集計の行を返す。スレッドがなければ`None`。
/// 行を本ログに出すのは呼び出し元（`script_win::close_watch`）。ここでも残すと同じ行が2回出る。
pub fn stop_and_join() -> Option<String> {
    let shared = ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).take();
    let line = shared.map(|sh| {
        sh.stop_and_join();
        sh.line()
    });
    RUN.store(0, Ordering::Release);
    line
}

pub fn active_line() -> Option<String> {
    ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|sh| sh.line())
}

/// 今のスレッドの集計の行（先頭に改行が付く）。なければ空。後始末した分は`stop_and_join`が返す。
pub fn stats_text() -> String {
    active_line().map_or_else(String::new, |l| format!("\n{l}"))
}

// ---------------- 状態の書き手 ----------------

/// 観戦の状態（`Note`）を`UiLink`へ書く。前と同じ状態なら書かない。
/// 同時に書くスレッドは1つだけ。ネットワークを開くスレッドが先に書き始め、続きを観戦者のルームのスレッドへ渡す。
pub struct Publisher {
    link: Arc<UiLink>,
    note: Note,
    last: Option<(CodeState, Event)>,
}

impl Publisher {
    /// `room`: 画面に出すルーム名（`sanitize_room`を通したもの） / `since`: 待ち始めた時刻（UNIX秒の下位32ビット）
    /// `Note::seq`は`link`に残っている値の続きから数える。
    pub fn new(link: Arc<UiLink>, room: [u16; ROOM_UNITS], since: u32) -> Publisher {
        let note = Note {
            seq: link.note().map_or(0, |n| n.seq),
            room,
            since,
            ..Note::default()
        };
        Publisher {
            link,
            note,
            last: None,
        }
    }

    pub fn publish(&mut self, state: CodeState, event: Event) {
        if self.last == Some((state, event)) {
            return;
        }
        self.last = Some((state, event));
        self.note.state = state;
        self.note.event = event;
        self.note.seq = self.note.seq.wrapping_add(1);
        self.link.publish(&self.note);
    }
}

// ---------------- 回す ----------------

/// 観戦用のコードの受け取り方。違いはモジュールの先頭の説明にある。
pub enum JoinSource {
    /// 観戦用のルームで配信側が登録したコードを受け取る。
    /// `room`はルームサーバーの設定。検査ではloopbackの偽サーバーと`Proxy::Direct`にする。
    Room {
        room: RoomOptions,
        watch_room: RoomName,
    },
    /// 観戦コード。クリップボードを読んだ結果か、LANで受け取ったコード。`Ok(None)` = 空、`Err` = 読めない
    Code(Result<Option<String>, String>),
}

impl JoinSource {
    /// 中継役になれる経路かどうか。なれるのはルームの経路だけ。なれないなら中継用の約9.4 MBを確保しない。
    pub fn can_relay(&self) -> bool {
        matches!(self, JoinSource::Room { .. })
    }
}

/// 観戦者のルームのスレッドに渡す材料。候補と名前を含むので`Debug`を付けない。
pub struct JoinKit {
    pub source: JoinSource,
    /// 観戦用のコードを読んで`WatcherConfig`を作る。ホストの候補がネットワークの範囲の中かどうかも見る。観戦者の名前とnonceはここに入っている。
    pub reader: Reader,
    pub reply_name: Name,
    /// 返答に載せる自分の候補。受信ソケットのアドレス・STUNで見えたアドレス・開いたIPv6のソケット。
    pub own: Candidates,
    pub slot: Arc<WatchSlot>,
    /// 状態を書く。ネットワークを開くスレッドが書き始めたものの続き。指示は`publisher.link`から読む。
    pub publisher: Publisher,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// 観戦コードをまだ読んでいない。最初の`step`で読む。
    Code,
    Room,
    /// 受信スレッドがホストへJOINを送っている。最初のSTREAMを待つ。
    Linking,
    Watching,
    Done,
}

/// 観戦者のルーム1つ分の処理。検査が時計を進めて直接呼べるように`step`は時刻を引数で受ける。
pub(crate) struct Runner {
    kit: JoinKit,
    joiner: Joiner,
    conn: Option<RoomConn>,
    phase: Phase,
    /// ホストの最初のSTREAMを待ち始めた時刻（スレッドを始めてからのms）。ルームの経路では最初の返答を出した時刻。
    replied_at: Option<u64>,
    shared: Arc<JoinShared>,
    t0: Instant,
    /// このスレッドを作るきっかけになった`Order::Spectate`を読んだかどうか。それだけは`IgnoredOrders`に数えない。
    start_order_seen: bool,
    /// ホストの最初のSTREAMを待つ長さ（ms）と来なかったときに出すイベント。経路によって違う。
    link_limit_ms: u64,
    link_fail: Event,
}

impl Runner {
    pub(crate) fn new(kit: JoinKit, shared: Arc<JoinShared>) -> Runner {
        let phase = match kit.source {
            JoinSource::Room { .. } => Phase::Room,
            JoinSource::Code(_) => Phase::Code,
        };
        Runner {
            kit,
            joiner: Joiner::new(0),
            conn: None,
            phase,
            replied_at: None,
            shared,
            t0: Instant::now(),
            start_order_seen: false,
            link_limit_ms: LINK_TIMEOUT_MS,
            link_fail: spectate_failure_event(JoinerFailure::ReplyNotSent).0,
        }
    }

    pub(crate) fn is_done(&self) -> bool {
        self.phase == Phase::Done
    }

    fn run(&mut self) {
        while !self.is_done() && !self.shared.stopped() {
            let now = u64::try_from(self.t0.elapsed().as_millis()).unwrap_or(u64::MAX);
            self.step(now, crate::net_udp::now_unix());
            std::thread::sleep(POLL);
        }
        self.close();
    }

    pub(crate) fn close(&mut self) {
        if let Some(mut c) = self.conn.take() {
            c.cancel();
        }
    }

    fn bump(&self, s: Stat) {
        self.shared.bump(s);
    }

    /// ポーリング1回分の処理。待たずに戻る。
    /// `now_ms`: スレッドを始めてからのms / `unix`: 今のUNIX秒（コードの期限と比べる）
    pub(crate) fn step(&mut self, now_ms: u64, unix: u64) {
        if self.is_done() {
            return;
        }
        // 観戦が始まった後は取りやめを受け付けない。メニューにも項目を出さない。
        while let Some(o) = self.kit.publisher.link.take_order() {
            if o == Order::SpectateCancel && self.phase != Phase::Watching {
                return self.cancel();
            }
            if o == Order::Spectate && !self.start_order_seen {
                self.start_order_seen = true;
                continue;
            }
            self.bump(Stat::IgnoredOrders);
        }
        // ホストの最初のSTREAMはサーバーがルームを閉じる（1000）より先に来ることもある。来たらルームはもう要らない。
        if matches!(self.phase, Phase::Room | Phase::Linking) && self.kit.slot.is_joined() {
            return self.start_watching();
        }
        match self.phase {
            Phase::Code => self.step_code(now_ms, unix),
            Phase::Room => self.step_room(now_ms, unix),
            Phase::Linking => self.step_linking(now_ms),
            Phase::Watching => self.step_watching(),
            Phase::Done => {}
        }
    }

    fn step_room(&mut self, now_ms: u64, unix: u64) {
        match self.joiner.poll(now_ms) {
            Some(JoinerAction::Connect) => self.connect(now_ms),
            Some(JoinerAction::Close) => self.close(),
            _ => {}
        }
        let (evs, notes) = match self.conn.as_mut() {
            Some(c) => (c.poll(), c.take_notes()),
            None => (Vec::new(), Vec::new()),
        };
        self.shared.note_transport(notes);
        for e in evs {
            if self.conn.is_none() {
                // 手放した接続の残りのイベントは捨てる（`spectate_room`の前提）。
                break;
            }
            self.on_event(e, now_ms, unix);
        }
        if self.conn.as_ref().is_some_and(RoomConn::is_finished) {
            self.conn = None;
        }
        if self.link_timed_out(now_ms) {
            return self.time_out();
        }
        self.refresh(now_ms);
    }

    fn step_linking(&mut self, now_ms: u64) {
        if self.link_timed_out(now_ms) {
            return self.time_out();
        }
        if self.kit.slot.is_done() {
            // 接続できないまま`WatchPlay`が終わった。検査か想定外の終わり方のとき。
            return self.fail_link(Stat::LinkTimeout);
        }
        self.kit
            .publisher
            .publish(CodeState::SpectateLinking, Event::SpectatePeer);
    }

    fn step_watching(&mut self) {
        if self.kit.slot.is_done() {
            self.bump(Stat::Ended);
            let ev = if self.kit.slot.buffer_full() {
                Event::SpectateBufferFull
            } else if self.kit.slot.refused_full() {
                Event::SpectateFullEnded
            } else {
                Event::SpectateEnded
            };
            self.kit.publisher.publish(CodeState::Idle, ev);
            self.phase = Phase::Done;
        }
    }

    /// ホストの最初のSTREAMが来ないまま上限の時間が過ぎた。満員で断られていたかどうかで数と画面の文を分ける。
    fn time_out(&mut self) {
        let full = self.kit.slot.full_before_join();
        self.bump(if full {
            Stat::FullBeforeJoin
        } else {
            Stat::Unreached
        });
        if full {
            self.link_fail = match self.kit.source {
                JoinSource::Code(_) => Event::SpectateCodeFull,
                JoinSource::Room { .. } => Event::SpectateFull,
            };
        }
        self.fail_link(Stat::LinkTimeout);
    }

    fn link_timed_out(&self, now_ms: u64) -> bool {
        self.replied_at
            .is_some_and(|t| now_ms.saturating_sub(t) >= self.link_limit_ms)
    }

    /// 接続できないまま終える。`WatchPlay`を終わらせ、理由を状態に書く。
    fn fail_link(&mut self, why: Stat) {
        self.bump(why);
        self.close();
        self.kit.slot.give_up();
        self.kit.publisher.publish(CodeState::Idle, self.link_fail);
        self.phase = Phase::Done;
    }

    /// 観戦コードを読み、`WatchSlot`に設定を書いてJOINを送らせる。読めなければ理由を状態に書いて終える。
    fn step_code(&mut self, now_ms: u64, unix: u64) {
        self.bump(Stat::ByCode);
        let read = match &self.kit.source {
            JoinSource::Code(r) => r.clone(),
            JoinSource::Room { .. } => Ok(None),
        };
        let text = match read {
            Ok(Some(t)) => t,
            Ok(None) => return self.code_refused(Event::SpectateCodeEmpty, Stat::CodeUnreadable),
            Err(_) => return self.code_refused(Event::Unreadable, Stat::CodeUnreadable),
        };
        self.bump(Stat::CodesReceived);
        let trimmed = text.trim().trim_start_matches('\u{FEFF}');
        let bytes = trimmed.as_bytes();
        // 期限はコードを作ったホストの時計で決まる。会場のPCなどは時計がずれていることがあるので期限が切れていても接続しに行く。
        // 本当に古いコードなら接続できない。ホストは接続ごとにsessionと秘密の乱数を作り直すので前のコードのJOINを断る。
        let (step, expired) = match self.kit.reader.clone().on_peer_file(Some(bytes), unix) {
            Step::Refused(_, _, Some(Refusal::Expired)) => {
                (self.kit.reader.clone().on_peer_file(Some(bytes), 0), true)
            }
            s => (s, false),
        };
        let cfg = match step {
            Step::Ready(cfg, _, _) => cfg,
            Step::Refused(_, _, why) => {
                let ev = match why {
                    None => Event::SpectateCodeEmpty,
                    Some(Refusal::Unreadable) => Event::Unreadable,
                    Some(Refusal::WrongKind) => Event::SpectateCodeWrongKind,
                    Some(Refusal::Expired) => Event::SpectateCodeExpired,
                    Some(Refusal::NoRoute) => Event::NoRoute,
                    Some(Refusal::Internal) => Event::Internal,
                    Some(Refusal::OtherVersion { theirs }) => {
                        self.kit.publisher.note.peer_ver = theirs;
                        Event::SpectateOtherVersion
                    }
                    Some(Refusal::OtherBuild { theirs }) => {
                        self.kit.publisher.note.peer_build = theirs;
                        Event::SpectateOtherBuild
                    }
                    Some(
                        Refusal::Broken
                        | Refusal::OwnCode
                        | Refusal::BothOffer
                        | Refusal::BothAnswer
                        | Refusal::WrongSession,
                    ) => Event::SpectateCodeBroken,
                };
                return self.code_refused(ev, Stat::CodeUnreadable);
            }
            Step::Same => return self.code_refused(Event::Internal, Stat::CodeUnreadable),
        };
        if expired {
            self.bump(Stat::ExpiredButTried);
        }
        let name = code::read_spectate(trimmed, 0).map_or(Name::EMPTY, |s| s.code.name);
        self.kit.slot.offer(cfg.0);
        self.kit.publisher.note.name = sanitize_name(name.as_bytes(), glyphs_has);
        self.link_limit_ms = CODE_LINK_TIMEOUT_MS;
        self.link_fail = if expired {
            Event::SpectateCodeExpired
        } else {
            Event::SpectateCodeNoLink
        };
        self.replied_at = Some(now_ms);
        self.phase = Phase::Linking;
        self.kit
            .publisher
            .publish(CodeState::SpectateLinking, Event::SpectatePeer);
    }

    fn code_refused(&mut self, ev: Event, stat: Stat) {
        self.bump(stat);
        self.kit.slot.give_up();
        self.kit.publisher.publish(CodeState::Idle, ev);
        self.phase = Phase::Done;
    }

    /// ホストの最初のSTREAMが来た。ルームの接続を閉じて観戦中にする。メニューの「観戦中」は`SpectateIdle`でイベントなし。
    fn start_watching(&mut self) {
        let _ = self.joiner.stop();
        self.close();
        self.bump(Stat::Linked);
        if self.kit.slot.via_v6() {
            self.bump(Stat::LinkedV6);
        }
        self.kit
            .publisher
            .publish(CodeState::SpectateIdle, Event::None);
        self.phase = Phase::Watching;
    }

    fn cancel(&mut self) {
        let _ = self.joiner.stop();
        self.close();
        self.bump(Stat::Cancelled);
        self.kit.slot.give_up();
        self.kit
            .publisher
            .publish(CodeState::Idle, Event::SpectateCancelled);
        self.phase = Phase::Done;
    }

    fn connect(&mut self, now_ms: u64) {
        let started = match &self.kit.source {
            JoinSource::Room { room, watch_room } => RoomConn::start(room, watch_room).ok(),
            JoinSource::Code(_) => None,
        };
        match started {
            Some(c) => self.conn = Some(c),
            None => {
                // 受信スレッドを作れなかった。`Joiner`にはこの失敗を知らせる関数がないので「応答なし」として渡す。観戦は失敗で終わる。
                self.bump(Stat::ConnectErrors);
                self.joiner
                    .on_failed(now_ms, Failure::Unresponsive(Why::NoAnswer));
            }
        }
    }

    fn on_event(&mut self, e: RoomEvent, now_ms: u64, unix: u64) {
        match e {
            RoomEvent::Joined { role, .. } => {
                self.bump(Stat::Entered);
                if let Some(JoinerAction::Close) = self.joiner.on_joined(now_ms, role) {
                    // 配信側がまだいない。閉じて12秒後に入り直す。
                    self.bump(Stat::WrongRole);
                    self.close();
                }
            }
            RoomEvent::Matched { .. } => {}
            RoomEvent::PeerCode(text) => {
                if let Some(JoinerAction::SpectateCode(text)) = self.joiner.on_peer_code(text) {
                    self.on_spectate_code(&text, unix);
                }
            }
            // `Held`は対戦のルームでしか来ない（観戦用のルームは成立するとサーバーが閉じる）。来たら`Done`と同じに扱う。
            RoomEvent::Done | RoomEvent::Held => {
                self.joiner.on_done();
                self.close();
            }
            RoomEvent::Failed(f) => {
                self.bump(match f {
                    Failure::Unresponsive(_) => Stat::FailUnresponsive,
                    Failure::RateLimited { .. } => Stat::FailRate,
                    Failure::RoomFull | Failure::ListFull | Failure::RoomInUse => Stat::FailFull,
                    Failure::Expired => Stat::FailExpired,
                    Failure::PeerLeft => Stat::FailPeerLeft,
                    Failure::BadRoomName | Failure::BadTicket => Stat::FailBadName,
                    Failure::Refused => Stat::FailRefused,
                });
                self.joiner.on_failed(now_ms, f);
                self.close();
            }
        }
    }

    /// 観戦用のコードを受け取った。返答を送り、`WatchSlot`に設定を書く。
    /// コードを読めないか返答を出せなければ`Joiner::abort`を呼ぶ。観戦は失敗で終わる。
    fn on_spectate_code(&mut self, text: &str, unix: u64) {
        self.bump(Stat::CodesReceived);
        let spec = match code::read_spectate(text, unix) {
            Ok(c) => c,
            Err(e) => return self.abort(JoinerFailure::CodeUnreadable(e), Stat::CodeUnreadable),
        };
        // 範囲のチェックと`WatcherConfig`の組み立てはコードをファイルで受け取る経路と同じ`Reader`でする。
        // `Reader`は前と同じ文字列に`Same`を返す。入り直して同じコードが来ても読めるように毎回複製して使う。
        let cfg = match self
            .kit
            .reader
            .clone()
            .on_peer_file(Some(text.as_bytes()), unix)
        {
            Step::Ready(cfg, _, _) => cfg,
            Step::Refused(..) | Step::Same => {
                return self.abort(JoinerFailure::ReplyNotSent, Stat::ReplyFailed);
            }
        };
        let reply =
            match code::write_spectate_reply_to(&spec.code, self.kit.reply_name, self.kit.own) {
                Ok(r) => r,
                Err(_) => return self.abort(JoinerFailure::ReplyNotSent, Stat::ReplyFailed),
            };
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        if conn.submit_code(&reply).is_err() {
            return self.abort(JoinerFailure::ReplyNotSent, Stat::ReplyFailed);
        }
        self.joiner.on_answer_sent();
        self.bump(Stat::RepliesSent);
        // ホストの穴あけを待たずにJOINを始めさせる。先に送ると自分のNATにもホストへの穴があく。
        // ホストの穴あけより前のJOINは届かなくても250 msごとの送り直しが後で届く。
        self.kit.slot.offer(cfg.0);
        self.kit.publisher.note.name = sanitize_name(spec.code.name.as_bytes(), glyphs_has);
        self.note_replied(u64::try_from(self.t0.elapsed().as_millis()).unwrap_or(u64::MAX));
    }

    /// 期限は最初の返答から数える。入り直して返答を出すたびに数え直すと期限が来ないままJOINを送り続ける。
    fn note_replied(&mut self, now_ms: u64) {
        self.replied_at.get_or_insert(now_ms);
    }

    fn abort(&mut self, why: JoinerFailure, stat: Stat) {
        self.bump(stat);
        if let Some(JoinerAction::Close) = self.joiner.abort(why) {
            self.close();
        }
    }

    fn refresh(&mut self, now_ms: u64) {
        let st = self.joiner.status(now_ms);
        match st.phase {
            JoinerPhase::Failed(f) => self.fail(f),
            JoinerPhase::Stopped => {}
            JoinerPhase::Succeeded => {
                self.phase = Phase::Linking;
                self.kit
                    .publisher
                    .publish(CodeState::SpectateLinking, Event::SpectatePeer);
            }
            _ => {
                let state = spectate_state_of(&st);
                let event = match state {
                    CodeState::SpectateWaiting => Event::RoomWaiting,
                    CodeState::SpectateLinking => Event::SpectatePeer,
                    _ => Event::RoomJoining,
                };
                self.kit.publisher.publish(state, event);
            }
        }
    }

    /// `Joiner`が失敗で終わった。`WatchPlay`を終わらせ、理由を状態に書く。
    /// ほかの失敗は起きた所で数えてある。ここで数えるのは30分で諦めたときだけ。
    fn fail(&mut self, why: JoinerFailure) {
        if why == JoinerFailure::GaveUp {
            self.bump(Stat::GaveUp);
        }
        let (ev, ver, build) = spectate_failure_event(why);
        self.close();
        self.kit.slot.give_up();
        self.kit.publisher.note.peer_ver = ver;
        self.kit.publisher.note.peer_build = build;
        self.kit.publisher.publish(CodeState::Idle, ev);
        self.phase = Phase::Done;
    }
}

/// 画面に描ける文字かどうか。描けない文字は`sanitize_name`が`?`にする。
/// `ui_glyphs`は昇順なので二分探索できる。呼ぶたびに確保するので1度だけ作る。
fn glyphs_has(c: char) -> bool {
    use std::sync::OnceLock;
    static GLYPHS: OnceLock<Vec<char>> = OnceLock::new();
    GLYPHS
        .get_or_init(higanr_core::overlay::ui_glyphs)
        .binary_search(&c)
        .is_ok()
}

const _: () = assert!(NAME_UNITS >= 1);

pub fn spawn(kit: JoinKit) -> Result<Arc<JoinShared>, String> {
    let shared = Arc::new(JoinShared::default());
    let sh = Arc::clone(&shared);
    let mut runner = Runner::new(kit, Arc::clone(&shared));
    // スレッドを作る前に1にする。後にするとすぐ終わったスレッドが書いた2を1で上書きすることがある。
    RUN.store(1, Ordering::Release);
    *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&shared));
    let spawned = std::thread::Builder::new()
        .name("higanr-spectate".into())
        .spawn(move || {
            // パニックを外へ出さない。捕捉したら`WatchPlay`を終わらせ、状態を「内部の不具合」にする。こうしないと観戦者のセッションを手放せない。
            let r = catch_unwind(AssertUnwindSafe(|| runner.run()));
            if r.is_err() {
                sh.bump(Stat::Panicked);
                runner.kit.slot.give_up();
                runner
                    .kit
                    .publisher
                    .publish(CodeState::Idle, Event::Internal);
            }
            sh.finished.store(true, Ordering::Release);
            RUN.store(2, Ordering::Release);
        });
    match spawned {
        Ok(h) => {
            *shared.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
            Ok(shared)
        }
        Err(e) => {
            *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = None;
            RUN.store(0, Ordering::Release);
            Err(format!("観戦者のルームのスレッドの作成不能: {e}"))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
