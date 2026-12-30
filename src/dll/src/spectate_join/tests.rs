//! 観戦者のルームの処理（`spectate_join.rs`）の検査。
//! - ふだんの検査: `Runner::step`に仮の時刻を渡して直接呼び、状態・取りやめ・失敗の理由ごとのイベントを見る。サーバーには接続しない
//! - サーバーに接続する検査: loopbackの偽サーバー（`net_room::fake`）と本物のWinHTTPを使い、実時間がかかるので`#[ignore]`にしてある。全件の検査が`--ignored`で走らせる
//!
//! 外へは接続しない（`127.0.0.1`と`Proxy::Direct`）。ルーム名・名前・アドレス・秘密の乱数は合成の値だけ。
use super::*;

use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use higanr_core::auth::Secret;
use higanr_core::code::{Code, CodeError, Side};
use higanr_core::net_menu::Cmd;
use higanr_core::overlay::ui_glyphs;
use higanr_core::room::{Event as RoomEv, Role};
use higanr_core::spectate_room::{JOINER_GIVE_UP_MS, JOINER_RETRY_MS};

use crate::net_config::NetSettings;
use crate::net_room::fake::FakeServer;
use crate::net_room::{Base, SubmitRefused};
use crate::room_win::{Proxy, Timeouts};

/// 静的変数`RUN`と`ACTIVE`に触る検査が取るロック。同時に走ると値を取り合う。
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn reset_globals() {
    RUN.store(0, Ordering::SeqCst);
    *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// スレッドを作らずに「動いているスレッド」を登録する。数は`Entered`だけ1にする。
/// `TEST_LOCK`を取ってから呼び、後で`reset_globals`を呼ぶ。
pub(crate) fn plant_active_for_test() -> Arc<JoinShared> {
    let shared = Arc::new(JoinShared::default());
    shared.bump(Stat::Entered);
    RUN.store(1, Ordering::SeqCst);
    *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&shared));
    shared
}

fn room_opts(base: &str) -> RoomOptions {
    RoomOptions {
        base: Base::parse(base).unwrap(),
        proxy: Proxy::Direct,
        timeouts: Timeouts {
            resolve_ms: 2_000,
            connect_ms: 2_000,
            send_ms: 2_000,
            response_ms: 2_000,
            close_wait_ms: 500,
        },
    }
}

fn settings() -> NetSettings {
    crate::net_config::from_text(
        "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = game\nclipboard = file\nname = viewer\ndelay = 3\n",
    )
    .unwrap()
    .unwrap()
}

const NAME: &str = "synth-join";
const SESSION: u32 = 0x5EC7_0C0D;
const SECRET: Secret = Secret(*b"join-tests-00001");

fn viewer_addr() -> SocketAddr {
    "127.0.0.1:40123".parse().unwrap()
}

fn caster_addr() -> SocketAddr {
    "127.0.0.1:40124".parse().unwrap()
}

struct Kit {
    runner: Runner,
    link: Arc<UiLink>,
    slot: Arc<WatchSlot>,
    shared: Arc<JoinShared>,
}

fn kit_parts(base: &str) -> (JoinKit, Arc<UiLink>, Arc<WatchSlot>) {
    let link = Arc::new(UiLink::new());
    let slot = Arc::new(WatchSlot::new());
    let glyphs = ui_glyphs();
    let publisher = Publisher::new(
        Arc::clone(&link),
        higanr_core::net_menu::sanitize_room(NAME, |c| glyphs.binary_search(&c).is_ok()),
        1_000,
    );
    let kit = JoinKit {
        source: JoinSource::Room {
            room: room_opts(base),
            watch_room: RoomName::parse(NAME).unwrap().spectate_of(),
        },
        reader: Reader::new(&settings(), 0x77),
        reply_name: Name::new("viewer"),
        own: Candidates::from_addrs(&[viewer_addr()]).unwrap(),
        slot: Arc::clone(&slot),
        publisher,
    };
    (kit, link, slot)
}

fn kit(base: &str) -> Kit {
    let (jk, link, slot) = kit_parts(base);
    let shared = Arc::new(JoinShared::default());
    Kit {
        runner: Runner::new(jk, Arc::clone(&shared)),
        link,
        slot,
        shared,
    }
}

/// 観戦コードの経路の材料。`read`はクリップボードを読んだ結果。
fn code_kit(read: Result<Option<String>, String>) -> Kit {
    let (mut jk, link, slot) = kit_parts("ws://127.0.0.1:9");
    jk.source = JoinSource::Code(read);
    let shared = Arc::new(JoinShared::default());
    Kit {
        runner: Runner::new(jk, Arc::clone(&shared)),
        link,
        slot,
        shared,
    }
}

/// ホストが作る観戦コード（種別3）。`build`を変えると別のビルドのコードになる。
fn watch_code(expires: u64, build: u32) -> String {
    code::write_with_build(
        &Code {
            side: Side::Spectate,
            session_id: SESSION,
            secret: Some(SECRET),
            name: Name::new("caster"),
            nat: higanr_core::nat::NatMark::UNKNOWN,
            candidates: Candidates::from_addrs(&[caster_addr()]).unwrap(),
            expires,
        },
        build,
        None,
        Some(&[0x41; 32]),
    )
    .unwrap()
}

fn state_of(link: &UiLink) -> (CodeState, Event) {
    let n = link.note().expect("状態が書かれていない");
    (n.state, n.event)
}

fn units_text(units: &[u16]) -> String {
    units
        .iter()
        .take_while(|&&u| u != 0)
        .map(|&u| char::from_u32(u32::from(u)).unwrap_or('?'))
        .collect()
}

#[test]
fn only_the_room_route_allocates_a_relay_side() {
    let (room, _, _) = kit_parts("ws://127.0.0.1:9");
    assert!(room.source.can_relay());
    for read in [Ok(Some(String::new())), Ok(None), Err(String::new())] {
        assert!(!JoinSource::Code(read).can_relay());
    }
}

#[test]
fn the_publisher_writes_only_changes_and_continues_the_sequence() {
    let link = Arc::new(UiLink::new());
    link.publish(&Note {
        seq: 7,
        ..Note::default()
    });
    let mut p = Publisher::new(Arc::clone(&link), [b'a' as u16; ROOM_UNITS], 1_234);
    assert_eq!(link.note().unwrap().seq, 7, "書く前に札が動いた");
    p.publish(CodeState::SpectateJoining, Event::RoomJoining);
    let n = link.note().unwrap();
    assert_eq!(
        (n.seq, n.state, n.event, n.since, n.room[0]),
        (
            8,
            CodeState::SpectateJoining,
            Event::RoomJoining,
            1_234,
            b'a' as u16
        )
    );
    p.publish(CodeState::SpectateJoining, Event::RoomJoining);
    assert_eq!(link.note().unwrap().seq, 8, "同じ状態を書き直した");
    p.publish(CodeState::SpectateWaiting, Event::RoomWaiting);
    assert_eq!(link.note().unwrap().seq, 9);
    p.publish(CodeState::SpectateWaiting, Event::RoomJoining);
    p.publish(CodeState::Idle, Event::RoomJoining);
    assert_eq!(link.note().unwrap().seq, 11);
}

#[test]
fn a_cancel_ends_the_wait_before_any_connection_and_tells_the_game_to_give_up() {
    let mut k = kit("ws://127.0.0.1:9");
    k.link.send(Cmd::SpectateCancel);
    k.runner.step(0, 0);
    assert!(k.runner.is_done());
    assert!(k.runner.conn.is_none(), "取りやめより先に接続を開いた");
    assert_eq!(
        state_of(&k.link),
        (CodeState::Idle, Event::SpectateCancelled)
    );
    assert!(k.slot.gave_up(), "WatchPlay を終わらせていない");
    assert_eq!(k.shared.counts()[Stat::Cancelled], 1);
    k.link.send(Cmd::SpectateCancel);
    k.runner.step(10, 0);
    assert_eq!(
        state_of(&k.link),
        (CodeState::Idle, Event::SpectateCancelled)
    );
}

#[test]
fn once_watching_a_cancel_is_dropped_and_the_end_is_told() {
    let mut k = kit("ws://127.0.0.1:9");
    k.slot.mark_joined();
    k.runner.step(0, 0);
    assert_eq!(state_of(&k.link), (CodeState::SpectateIdle, Event::None));
    assert!(k.runner.conn.is_none());
    assert_eq!(k.shared.counts()[Stat::Linked], 1);
    k.link.send(Cmd::SpectateCancel);
    k.runner.step(10, 0);
    assert!(!k.runner.is_done(), "観戦中の取りやめで切った");
    assert_eq!(k.shared.counts()[Stat::IgnoredOrders], 1);
    assert!(!k.slot.gave_up());
    k.slot.mark_done();
    k.runner.step(20, 0);
    assert!(k.runner.is_done());
    assert_eq!(state_of(&k.link), (CodeState::Idle, Event::SpectateEnded));
    assert_eq!(k.shared.counts()[Stat::Ended], 1);
    assert!(!k.slot.gave_up(), "終わりを取りやめと取り違えた");
}

#[test]
fn a_watch_that_ended_on_a_full_buffer_says_so_instead_of_finished() {
    let mut k = kit("ws://127.0.0.1:9");
    k.slot.mark_joined();
    k.runner.step(0, 0);
    k.slot.mark_buffer_full();
    k.slot.mark_done();
    k.runner.step(20, 0);
    assert!(k.runner.is_done());
    assert_eq!(
        state_of(&k.link),
        (CodeState::Idle, Event::SpectateBufferFull)
    );
    assert_eq!(k.shared.counts()[Stat::Ended], 1);
}

#[test]
fn the_linked_count_tells_which_family_the_stream_came_over() {
    let mut k = kit("ws://127.0.0.1:9");
    k.slot.mark_joined();
    k.runner.step(0, 0);
    let c = k.shared.counts();
    assert_eq!((c[Stat::Linked], c[Stat::LinkedV6]), (1, 0), "IPv4 の経路");
    assert!(
        c.text()
            .contains("接続した 1（うち IPv6 のアドレスで接続 0）")
    );
    let mut k = kit("ws://127.0.0.1:9");
    k.slot.set_via_v6(true);
    k.slot.mark_joined();
    k.runner.step(0, 0);
    let c = k.shared.counts();
    assert_eq!((c[Stat::Linked], c[Stat::LinkedV6]), (1, 1), "IPv6 の経路");
    assert!(
        c.text()
            .contains("接続した 1（うち IPv6 のアドレスで接続 1）")
    );
}

/// 観戦コードの経路はルームへ接続せずにJOINを始め、ホストの名前を状態に載せる。
/// 答えがなければ`CODE_LINK_TIMEOUT_MS`で「ホストに接続できませんでした」で終える。
#[test]
fn a_watch_code_starts_the_join_without_a_room_and_gives_up_after_ten_seconds() {
    let now = 5_000_000u64;
    let mut k = code_kit(Ok(Some(format!(
        "\u{FEFF}{}\r\n",
        watch_code(now + 1_800, higanr_core::update::wire_build())
    ))));
    k.runner.step(1_000, now);
    assert_ne!(k.slot.generation(), 0, "観戦者の設定を置いていない");
    assert!(k.runner.conn.is_none(), "観戦コードの経路がルームへ繋いだ");
    assert_eq!(
        state_of(&k.link),
        (CodeState::SpectateLinking, Event::SpectatePeer)
    );
    assert_eq!(units_text(&k.link.note().unwrap().name), "caster");
    let c = k.shared.counts();
    assert_eq!(
        (
            c[Stat::ByCode],
            c[Stat::CodesReceived],
            c[Stat::RepliesSent],
            c[Stat::Entered]
        ),
        (1, 1, 0, 0),
        "{c:?}"
    );
    k.runner.step(1_000 + CODE_LINK_TIMEOUT_MS - 1, now);
    assert!(!k.runner.is_done(), "上限の手前で諦めた");
    k.runner.step(1_000 + CODE_LINK_TIMEOUT_MS, now);
    assert!(k.runner.is_done());
    assert_eq!(
        state_of(&k.link),
        (CodeState::Idle, Event::SpectateCodeNoLink)
    );
    assert!(k.slot.gave_up());
    assert_eq!(k.shared.counts()[Stat::LinkTimeout], 1);
    assert!(k.shared.line().contains("観戦コードでホストへ直に接続する"));
}

/// 満員で断られ続けたなら「ホストに接続できませんでした」ではなく満員の文で終える。期限の切れたコードでも同じ。
#[test]
fn a_watch_code_that_met_a_full_host_ends_with_the_full_sentence() {
    let now = 5_000_000u64;
    for expires in [now + 1_800, now - 1] {
        let text = watch_code(expires, higanr_core::update::wire_build());
        let mut k = code_kit(Ok(Some(text)));
        k.runner.step(0, now);
        k.slot.mark_full_before_join();
        k.runner.step(CODE_LINK_TIMEOUT_MS, now);
        assert!(k.runner.is_done());
        assert_eq!(
            state_of(&k.link),
            (CodeState::Idle, Event::SpectateCodeFull),
            "期限 {expires}"
        );
        assert_eq!(k.shared.counts()[Stat::FullBeforeJoin], 1);
    }
}

/// 接続した後に満員で断られたら満員の文で終える。ふつうの終わりや溜めた記録が上限に達した終わりとは別の文。
#[test]
fn a_watch_that_was_refused_full_after_joining_says_so_instead_of_finished() {
    let mut k = kit("ws://127.0.0.1:9");
    k.slot.mark_joined();
    k.runner.step(0, 0);
    k.slot.mark_refused_full();
    k.slot.mark_done();
    k.runner.step(20, 0);
    assert!(k.runner.is_done());
    assert_eq!(
        state_of(&k.link),
        (CodeState::Idle, Event::SpectateFullEnded)
    );
    assert_eq!(k.shared.counts()[Stat::Ended], 1);
}

/// 期限の切れた観戦コードでも時計のずれを見込んで接続しに行く。答えがなければ期限切れの文で終え、答えが来れば観戦を始める。
#[test]
fn an_expired_watch_code_still_tries_and_names_the_expiry_only_when_nobody_answers() {
    let now = 5_000_000u64;
    let text = watch_code(now - 1, higanr_core::update::wire_build());
    let mut k = code_kit(Ok(Some(text.clone())));
    k.runner.step(0, now);
    assert_ne!(k.slot.generation(), 0, "期限切れで繋ぎに行かなかった");
    assert_eq!(k.shared.counts()[Stat::ExpiredButTried], 1);
    k.runner.step(CODE_LINK_TIMEOUT_MS, now);
    assert_eq!(
        state_of(&k.link),
        (CodeState::Idle, Event::SpectateCodeExpired)
    );
    let mut k = code_kit(Ok(Some(text)));
    k.runner.step(0, now);
    k.slot.mark_joined();
    k.runner.step(50, now);
    assert_eq!(state_of(&k.link), (CodeState::SpectateIdle, Event::None));
    assert!(!k.runner.is_done());
}

/// 使えない観戦コードではJOINを始めず、理由ごとのイベントで終える。
#[test]
fn an_unusable_watch_code_ends_with_its_own_event_and_never_joins() {
    let now = 5_000_000u64;
    let initiator = code::write_initiator(&Code {
        side: Side::Initiator,
        session_id: SESSION,
        secret: Some(SECRET),
        name: Name::new("player"),
        nat: higanr_core::nat::NatMark::UNKNOWN,
        candidates: Candidates::from_addrs(&[caster_addr()]).unwrap(),
        expires: now + 1_800,
    })
    .unwrap();
    let good = watch_code(now + 1_800, higanr_core::update::wire_build());
    let mut broken: Vec<char> = good.chars().collect();
    let mid = broken.len() / 2;
    broken[mid] = if broken[mid] == 'A' { 'B' } else { 'A' };
    let broken: String = broken.into_iter().collect();
    let far = {
        let c = Code {
            side: Side::Spectate,
            session_id: SESSION,
            secret: Some(SECRET),
            name: Name::new("caster"),
            nat: higanr_core::nat::NatMark::UNKNOWN,
            candidates: Candidates::from_addrs(&["203.0.113.5:2000".parse().unwrap()]).unwrap(),
            expires: now + 1_800,
        };
        code::write_spectate(&c, &[0x41; 32]).unwrap()
    };
    let other_build = higanr_core::update::wire_build().wrapping_add(1);
    type ClipRead = Result<Option<String>, String>;
    let cases: [(&str, ClipRead, Event); 7] = [
        ("空", Ok(None), Event::SpectateCodeEmpty),
        (
            "空白だけ",
            Ok(Some(" \r\n".to_string())),
            Event::SpectateCodeEmpty,
        ),
        (
            "読めない",
            Err("偽のクリップボードを読めない".to_string()),
            Event::Unreadable,
        ),
        (
            "対戦のコード",
            Ok(Some(initiator)),
            Event::SpectateCodeWrongKind,
        ),
        ("壊れた", Ok(Some(broken)), Event::SpectateCodeBroken),
        (
            "別のビルド",
            Ok(Some(watch_code(now + 1_800, other_build))),
            Event::SpectateOtherBuild,
        ),
        // 設定の範囲の外にある候補だけのコード。
        ("範囲の外", Ok(Some(far)), Event::NoRoute),
    ];
    for (name, read, want) in cases {
        let mut k = code_kit(read);
        k.runner.step(0, now);
        assert!(k.runner.is_done(), "{name}: 終わっていない");
        assert_eq!(state_of(&k.link), (CodeState::Idle, want), "{name}");
        assert_eq!(k.slot.generation(), 0, "{name}: JOIN を始めた");
        assert!(k.slot.gave_up(), "{name}: WatchPlay を終わらせていない");
        if want == Event::SpectateOtherBuild {
            assert_eq!(k.link.note().unwrap().peer_build, other_build);
        }
    }
}

/// 観戦コードの経路でも接続しに行く間は「観戦をやめる」で取りやめられる。
#[test]
fn a_watch_code_link_can_be_cancelled() {
    let now = 5_000_000u64;
    let mut k = code_kit(Ok(Some(watch_code(
        now + 1_800,
        higanr_core::update::wire_build(),
    ))));
    k.link.send(Cmd::SpectateCode);
    k.runner.step(0, now);
    assert!(!k.runner.is_done());
    k.link.send(Cmd::SpectateCancel);
    k.runner.step(100, now);
    assert!(k.runner.is_done());
    assert_eq!(
        state_of(&k.link),
        (CodeState::Idle, Event::SpectateCancelled)
    );
    assert_eq!(
        k.shared.counts()[Stat::IgnoredOrders],
        0,
        "起こした指示を数えた"
    );
}

#[test]
fn a_link_that_never_answers_ends_as_no_link_at_the_timeout() {
    let mut k = kit("ws://127.0.0.1:9");
    let _ = k.runner.joiner.stop();
    k.runner.replied_at = Some(5_000);
    k.runner.step(5_000 + LINK_TIMEOUT_MS - 1, 0);
    assert!(!k.runner.is_done(), "上限の手前で諦めた");
    assert!(!k.slot.gave_up());
    k.runner.step(5_000 + LINK_TIMEOUT_MS, 0);
    assert!(k.runner.is_done());
    assert_eq!(state_of(&k.link), (CodeState::Idle, Event::SpectateNoLink));
    assert!(k.slot.gave_up());
    assert_eq!(k.shared.counts()[Stat::LinkTimeout], 1);
}

#[test]
fn a_second_spectate_code_does_not_restart_the_link_deadline() {
    let mut k = kit("ws://127.0.0.1:9");
    let _ = k.runner.joiner.stop();
    k.runner.note_replied(5_000);
    k.runner.note_replied(5_000 + LINK_TIMEOUT_MS - 1_000);
    assert_eq!(k.runner.replied_at, Some(5_000));
    k.runner.step(5_000 + LINK_TIMEOUT_MS, 0);
    assert!(k.runner.is_done(), "2 つ目の観戦コードで期限が延びた");
    assert_eq!(state_of(&k.link), (CodeState::Idle, Event::SpectateNoLink));
}

#[test]
fn a_timeout_is_logged_as_unreached_unless_the_host_answered_full() {
    for full in [false, true] {
        let mut k = kit("ws://127.0.0.1:9");
        let _ = k.runner.joiner.stop();
        if full {
            k.slot.mark_full_before_join();
        }
        k.runner.replied_at = Some(5_000);
        k.runner.step(5_000 + LINK_TIMEOUT_MS, 0);
        let c = k.shared.counts();
        assert_eq!(
            (
                c[Stat::LinkTimeout],
                c[Stat::Unreached],
                c[Stat::FullBeforeJoin]
            ),
            (1, u32::from(!full), u32::from(full)),
            "満員の断り {full}"
        );
        assert_eq!(
            state_of(&k.link),
            (
                CodeState::Idle,
                if full {
                    Event::SpectateFull
                } else {
                    Event::SpectateNoLink
                }
            ),
            "ルームの経路の画面の文（満員の断り {full}）"
        );
        let line = k.shared.line();
        assert_eq!(
            line.contains("ホストに届かず観戦できなかった 1 回"),
            !full,
            "{line}"
        );
        assert_eq!(
            line.contains("ホストの観戦者が満員で入れなかった 1 回"),
            full,
            "{line}"
        );
    }
    // 接続できた観戦では「届かなかった」の行を出さない。
    let mut k = kit("ws://127.0.0.1:9");
    k.runner.replied_at = Some(5_000);
    k.slot.mark_joined();
    k.runner.step(5_100, 0);
    k.runner.step(5_000 + LINK_TIMEOUT_MS, 0);
    let c = k.shared.counts();
    assert_eq!(
        (c[Stat::Linked], c[Stat::Unreached], c[Stat::FullBeforeJoin]),
        (1, 0, 0)
    );
    assert!(!k.shared.line().contains("ホストに届かず"));
}

#[test]
fn the_screen_state_follows_the_joiner() {
    let mut k = kit("ws://127.0.0.1:9");
    let r = &mut k.runner;
    assert_eq!(r.joiner.poll(0), Some(JoinerAction::Connect));
    r.refresh(0);
    assert_eq!(
        state_of(&k.link),
        (CodeState::SpectateJoining, Event::RoomJoining)
    );
    assert_eq!(
        r.joiner.on_joined(0, Role::Offer),
        Some(JoinerAction::Close)
    );
    r.refresh(0);
    assert_eq!(
        state_of(&k.link),
        (CodeState::SpectateWaiting, Event::RoomWaiting)
    );
    assert_eq!(r.joiner.poll(12_000), Some(JoinerAction::Connect));
    r.refresh(12_000);
    assert_eq!(state_of(&k.link).0, CodeState::SpectateWaiting);
    assert_eq!(r.joiner.on_joined(12_100, Role::Answer), None);
    r.refresh(12_100);
    assert_eq!(
        state_of(&k.link),
        (CodeState::SpectateJoining, Event::RoomJoining)
    );
    assert_eq!(
        r.joiner.on_peer_code("x".to_string()),
        Some(JoinerAction::SpectateCode("x".to_string()))
    );
    r.joiner.on_answer_sent();
    r.refresh(12_200);
    assert_eq!(
        state_of(&k.link),
        (CodeState::SpectateLinking, Event::SpectatePeer)
    );
    r.joiner.on_done();
    r.refresh(12_300);
    assert_eq!(r.phase, Phase::Linking);
    assert_eq!(
        state_of(&k.link),
        (CodeState::SpectateLinking, Event::SpectatePeer)
    );
    assert!(!k.slot.gave_up(), "つなぎに行く段階で終わらせた");
}

#[test]
fn every_failure_ends_with_its_own_event_and_gives_the_game_up() {
    use higanr_core::room::{Failure, Why};
    let in_room = |k: &mut Kit| {
        assert_eq!(k.runner.joiner.poll(0), Some(JoinerAction::Connect));
        assert_eq!(k.runner.joiner.on_joined(0, Role::Answer), None);
    };
    type Setup = fn(&mut Runner);
    let cases: [(&str, Setup, Event, u8); 6] = [
        (
            "配る側の断り（4403）",
            |r| r.joiner.on_failed(5, Failure::Refused),
            Event::WatchRefused,
            0,
        ),
        (
            "応答しない",
            |r| r.joiner.on_failed(5, Failure::Unresponsive(Why::NoAnswer)),
            Event::SpectateUnresponsive,
            0,
        ),
        (
            "400",
            |r| r.joiner.on_failed(5, Failure::BadRoomName),
            Event::SpectateRefused,
            0,
        ),
        (
            "バージョン違い",
            |r| {
                r.abort(
                    JoinerFailure::CodeUnreadable(CodeError::BadVersion(9)),
                    Stat::CodeUnreadable,
                )
            },
            Event::SpectateOtherVersion,
            9,
        ),
        (
            "コードを読めない",
            |r| {
                r.abort(
                    JoinerFailure::CodeUnreadable(CodeError::BadCheck),
                    Stat::CodeUnreadable,
                )
            },
            Event::SpectateBadCode,
            0,
        ),
        (
            "返せない",
            |r| r.abort(JoinerFailure::ReplyNotSent, Stat::ReplyFailed),
            Event::SpectateNoLink,
            0,
        ),
    ];
    for (name, setup, want, ver) in cases {
        let mut k = kit("ws://127.0.0.1:9");
        in_room(&mut k);
        setup(&mut k.runner);
        k.runner.refresh(10);
        assert!(k.runner.is_done(), "{name}: 終わっていない");
        assert_eq!(state_of(&k.link), (CodeState::Idle, want), "{name}");
        assert_eq!(
            k.link.note().unwrap().peer_ver,
            ver,
            "{name}: 相手のバージョン"
        );
        assert!(k.slot.gave_up(), "{name}: WatchPlay を終わらせていない");
    }
    let mut k = kit("ws://127.0.0.1:9");
    k.runner.step(JOINER_GIVE_UP_MS, 0);
    assert!(k.runner.is_done());
    assert_eq!(state_of(&k.link), (CodeState::Idle, Event::SpectateGaveUp));
    assert!(k.slot.gave_up());
    assert_eq!(k.shared.counts()[Stat::GaveUp], 1);
}

#[test]
fn the_counts_text_counts_each_kind_once_and_holds_no_name() {
    use higanr_core::room::{Failure, Why};
    let mut k = kit("ws://127.0.0.1:9");
    let r = &mut k.runner;
    r.on_event(
        RoomEv::Joined {
            role: Role::Offer,
            expires_at: 0,
        },
        0,
        0,
    );
    assert_eq!(k.shared.counts()[Stat::Entered], 1);
    assert_eq!(r.joiner.poll(0), Some(JoinerAction::Connect));
    r.on_event(
        RoomEv::Joined {
            role: Role::Offer,
            expires_at: 0,
        },
        1,
        0,
    );
    assert_eq!(
        (
            k.shared.counts()[Stat::Entered],
            k.shared.counts()[Stat::WrongRole]
        ),
        (2, 1)
    );
    assert_eq!(r.joiner.poll(13_000), Some(JoinerAction::Connect));
    r.on_event(
        RoomEv::Failed(Failure::Unresponsive(Why::NoAnswer)),
        13_001,
        0,
    );
    r.refresh(13_001);
    let c = k.shared.counts();
    assert_eq!(c[Stat::FailUnresponsive], 1, "二重に数えた: {c:?}");
    let t = c.text();
    assert!(t.contains("入った 2（役が逆で閉じて入り直した 1）"), "{t}");
    assert!(!t.to_lowercase().contains(NAME), "{t}");
    assert!(!t.contains("127.0.0.1"), "{t}");
}

#[test]
fn a_transport_failure_reaches_the_log_line_as_text_without_the_room_name() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut k = kit(&format!("ws://127.0.0.1:{port}"));
    let t0 = Instant::now();
    while k.shared.counts()[Stat::Transport] == 0 {
        assert!(t0.elapsed() < Duration::from_secs(10), "運びの記録が出ない");
        k.runner.step(t0.elapsed().as_millis() as u64, 0);
        std::thread::sleep(Duration::from_millis(10));
    }
    let line = k.shared.line();
    assert!(line.contains("運びの記録の文 [OpenFailed"), "{line}");
    assert!(!line.to_lowercase().contains(NAME), "{line}");
    assert!(!line.contains(&port.to_string()), "{line}");
    k.shared.note_transport(
        (0..NOTES_MAX as u32 + 5)
            .map(TransportNote::RecvError)
            .collect(),
    );
    let kept = k.shared.notes.lock().unwrap().len();
    assert_eq!(kept, NOTES_MAX);
    assert!(k.shared.counts()[Stat::Transport] > NOTES_MAX as u32);
}

#[test]
fn the_thread_ends_on_a_cancel_and_the_counts_survive_the_cleanup() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_globals();
    assert!(!finished(), "起こす前から終わっている");
    assert_eq!(stats_text(), "");
    assert_eq!(active_line(), None, "起こす前から行がある");
    assert_eq!(stop_and_join(), None, "起こしていないのに行を返した");
    let (jk, link, slot) = kit_parts("ws://127.0.0.1:9");
    link.send(Cmd::SpectateCancel);
    let shared = spawn(jk).expect("起こせない");
    let t0 = Instant::now();
    while !finished() {
        assert!(t0.elapsed() < Duration::from_secs(5), "終わらない");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(shared.is_finished());
    assert!(slot.gave_up());
    assert_eq!(state_of(&link), (CodeState::Idle, Event::SpectateCancelled));
    assert!(stats_text().contains("取りやめた 1"), "{}", stats_text());
    assert!(active_line().is_some_and(|l| l.contains("取りやめた 1")));
    let line = stop_and_join().expect("起こしたのに行を返さない");
    assert!(!finished(), "片づけた後も終わった印が残る");
    // 最後の数は戻り値で渡すだけ。ここにも残すと本ログに同じ行が2回出る。
    assert!(line.contains("取りやめた 1"), "{line}");
    assert_eq!(stats_text(), "", "片づけた後も数の行が残る");
    assert_eq!(active_line(), None);
    reset_globals();
}

// ---- ルームサーバー（偽）越し ----

struct FakeCaster {
    conn: RoomConn,
    offered: bool,
    replies: Vec<String>,
    done: bool,
}

impl FakeCaster {
    /// 元の対戦のルーム名`origin`の観戦用のルームにチケットを付けて入り、`host`の役になるまで入り直す。
    fn enter(srv: &FakeServer, origin: &RoomName, secret: &Secret, unix: u64) -> FakeCaster {
        let t0 = Instant::now();
        let spec_room = origin.spectate_of();
        let ticket = srv.mint_ticket(&spec_room);
        loop {
            let mut conn =
                RoomConn::start_as_host(&room_opts(&srv.base()), &spec_room, &ticket).unwrap();
            let t1 = Instant::now();
            let role = loop {
                if let Some(e) = conn.poll().into_iter().find_map(|e| match e {
                    RoomEv::Joined { role, .. } => Some(role),
                    _ => None,
                }) {
                    break Some(e);
                }
                if t1.elapsed() > Duration::from_secs(3) {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            if role == Some(Role::Offer) {
                let text = code::write_spectate(
                    &Code {
                        side: Side::Spectate,
                        session_id: SESSION,
                        secret: Some(*secret),
                        name: Name::new("caster"),
                        nat: higanr_core::nat::NatMark::UNKNOWN,
                        candidates: Candidates::from_addrs(&[caster_addr()]).unwrap(),
                        expires: unix + 1_800,
                    },
                    // 配信側の公開鍵。この検査は鍵の交換まで進まないのでどの値でもよい。
                    &[0x41; 32],
                )
                .unwrap();
                conn.submit_code(&text).unwrap();
                return FakeCaster {
                    conn,
                    offered: true,
                    replies: Vec::new(),
                    done: false,
                };
            }
            assert!(t0.elapsed() < Duration::from_secs(10), "役 host を取れない");
            drop(conn);
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn poll(&mut self) {
        for e in self.conn.poll() {
            match e {
                RoomEv::PeerCode(t) => self.replies.push(t),
                RoomEv::Done => self.done = true,
                _ => {}
            }
        }
    }
}

fn unix() -> u64 {
    crate::net_udp::now_unix()
}

#[test]
#[ignore = "偽サーバーと本物の WinHTTP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
fn a_spectator_that_arrives_first_closes_retries_then_meets_the_caster_and_replies() {
    let srv = FakeServer::start();
    let base = srv.base();
    let mut k = kit(&base);
    let origin = RoomName::parse(NAME).unwrap();
    let spec_room = origin.spectate_of();
    let mut now = 0u64;
    let t0 = Instant::now();
    let tick = |k: &mut Kit, caster: Option<&mut FakeCaster>, now: &mut u64| {
        k.runner.step(*now, unix());
        if let Some(c) = caster {
            c.poll();
        }
        *now += 10;
        std::thread::sleep(Duration::from_millis(10));
        assert!(t0.elapsed() < Duration::from_secs(30), "終わらない");
    };
    // 配信側がいない観戦用のルームではサーバーが観戦者を409 room_fullで断る。`host`になれるのはチケットを持つ配信側だけ。
    while k.shared.counts()[Stat::FailFull] == 0 {
        tick(&mut k, None, &mut now);
    }
    assert_eq!(
        state_of(&k.link),
        (CodeState::SpectateWaiting, Event::RoomWaiting)
    );
    assert_eq!(k.slot.generation(), 0);
    let secret = SECRET;
    let mut caster = FakeCaster::enter(&srv, &origin, &secret, unix());
    assert!(caster.offered);
    now += 12_000;
    while k.shared.counts()[Stat::RepliesSent] == 0 {
        tick(&mut k, Some(&mut caster), &mut now);
    }
    assert_eq!(k.slot.generation(), 1, "WatchSlot へ設定を置いていない");
    let c = k.shared.counts();
    assert_eq!(
        (
            c[Stat::CodesReceived],
            c[Stat::WrongRole],
            c[Stat::FailFull]
        ),
        (1, 0, 1),
        "{c:?}"
    );
    while k.runner.phase != Phase::Linking || caster.replies.is_empty() {
        tick(&mut k, Some(&mut caster), &mut now);
    }
    assert_eq!(
        state_of(&k.link),
        (CodeState::SpectateLinking, Event::SpectatePeer)
    );
    assert_eq!(
        units_text(&k.link.note().unwrap().name),
        "caster",
        "対戦者の名前（観戦用のコードの名）が状態に載っていない"
    );
    let reply = code::read_spectate_reply(&caster.replies[0], &secret, SESSION, unix())
        .expect("配る側が返しを読めない（タグ・session・期限）");
    assert_eq!(reply.candidates.as_slice().len(), 1);
    assert_eq!(
        reply.candidates.as_slice()[0].addr,
        viewer_addr(),
        "返しの候補が観戦者の受信ソケットでない"
    );
    assert_eq!(reply.name, Name::new("viewer"));
    k.slot.mark_joined();
    tick(&mut k, Some(&mut caster), &mut now);
    assert_eq!(state_of(&k.link), (CodeState::SpectateIdle, Event::None));
    assert!(k.runner.conn.is_none());
    k.slot.mark_done();
    tick(&mut k, None, &mut now);
    assert!(k.runner.is_done());
    assert_eq!(state_of(&k.link), (CodeState::Idle, Event::SpectateEnded));
    let t = k.shared.counts().text();
    assert!(!t.to_lowercase().contains(NAME), "{t}");
    let want = format!("/v0/rooms/{}", spec_room.as_str());
    let paths = srv.seen.paths.lock().unwrap().clone();
    assert!(
        !paths.is_empty() && paths.iter().all(|p| p.starts_with(&want)),
        "{paths:?}"
    );
}

/// 観戦者のPCの時計がホストと10分ずれていてもすぐ出した返答はホストの時計で期限内になる。返答の期限にはホストのコードの期限を使うため。
#[test]
#[ignore = "偽サーバーと本物の WinHTTP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
fn a_viewer_whose_clock_is_ten_minutes_off_sends_a_reply_the_caster_can_read() {
    for skew in [-600i64, 600] {
        let srv = FakeServer::start();
        let base = srv.base();
        let mut k = kit(&base);
        let origin = RoomName::parse(NAME).unwrap();
        let host_now = unix();
        let mut caster = FakeCaster::enter(&srv, &origin, &SECRET, host_now);
        let mut now = 0u64;
        let t0 = Instant::now();
        while caster.replies.is_empty() {
            k.runner.step(now, unix().checked_add_signed(skew).unwrap());
            caster.poll();
            now += 10;
            std::thread::sleep(Duration::from_millis(10));
            assert!(
                t0.elapsed() < Duration::from_secs(15),
                "{skew}: 返しが届かない: {:?}",
                k.shared.counts()
            );
        }
        let reply = code::read_spectate_reply(&caster.replies[0], &SECRET, SESSION, unix())
            .unwrap_or_else(|e| panic!("{skew}: ホストの時計で返しを読めない: {e:?}"));
        assert_eq!(reply.expires, host_now + 1_800, "{skew}");
        assert!(
            matches!(
                code::read_spectate_reply(&caster.replies[0], &SECRET, SESSION, host_now + 1_801),
                Err(CodeError::Expired { .. })
            ),
            "{skew}: ホストのコードの期限の後も読めた"
        );
    }
}

/// 観戦を断るホストのルームでは先に来た観戦者も後から来た観戦者も30分待たずに断りの文で終わる。
#[test]
#[ignore = "偽サーバーと本物の WinHTTP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
fn a_spectator_of_a_refusing_host_ends_with_the_refusal_at_once() {
    for spectator_first in [false, true] {
        let srv = FakeServer::start();
        let base = srv.base();
        let mut k = kit(&base);
        let mut now = 0u64;
        let t0 = Instant::now();
        let tick = |k: &mut Kit, now: &mut u64| {
            k.runner.step(*now, unix());
            *now += 10;
            std::thread::sleep(Duration::from_millis(10));
            assert!(t0.elapsed() < Duration::from_secs(40), "終わらない");
        };
        if spectator_first {
            // 先に入ると409 room_fullで断られ、12秒後に入り直す。
            while k.shared.counts()[Stat::FailFull] == 0 {
                tick(&mut k, &mut now);
            }
        }
        let origin = RoomName::parse(NAME).unwrap();
        let refuser = crate::spectate_refuse::spawn(
            room_opts(&base),
            &origin,
            srv.mint_ticket(&origin.spectate_of()),
        )
        .unwrap();
        // 断りがサーバーに届くまで待つ。
        // 断る側の役が`guest`になると`CASTER_WRONG_ROLE_MS`（5秒）待って入り直すのでその分の余裕を上限に入れる。
        let t1 = Instant::now();
        while srv.texts_matching(|t| t == higanr_core::room::REFUSE_TEXT) == 0 {
            assert!(t1.elapsed() < Duration::from_secs(15), "断りが届かない");
            std::thread::sleep(Duration::from_millis(10));
        }
        if spectator_first {
            now += JOINER_RETRY_MS;
        }
        let started = now;
        while !k.runner.is_done() {
            tick(&mut k, &mut now);
        }
        assert_eq!(
            state_of(&k.link),
            (CodeState::Idle, Event::WatchRefused),
            "先に入った {spectator_first}"
        );
        assert!(
            now - started < 5_000,
            "断りまで {} ms（先に入った {spectator_first}）",
            now - started
        );
        assert!(k.slot.gave_up(), "WatchPlay を終わらせていない");
        assert_eq!(k.slot.generation(), 0, "断られたのに設定を置いた");
        let c = k.shared.counts();
        assert_eq!(
            (c[Stat::FailRefused], c[Stat::CodesReceived]),
            (1, 0),
            "{c:?}"
        );
        let r = refuser.finish();
        assert!(r.refused >= 1 && r.entered >= 1, "{r:?}");
    }
}

#[test]
#[ignore = "偽サーバーと本物の WinHTTP（loopback）で実時間に回す（数秒）。全件の回（build.bat）で --ignored で走る"]
fn a_code_that_is_not_a_spectate_code_ends_as_a_bad_code_and_sends_no_reply() {
    let srv = FakeServer::start();
    let base = srv.base();
    let mut k = kit(&base);
    let origin = RoomName::parse(NAME).unwrap();
    let spec_room = origin.spectate_of();
    let t = Instant::now();
    let mut caster = loop {
        let mut conn =
            RoomConn::start_as_host(&room_opts(&base), &spec_room, &srv.mint_ticket(&spec_room))
                .unwrap();
        let t1 = Instant::now();
        let mut role = None;
        while role.is_none() && t1.elapsed() < Duration::from_secs(3) {
            role = conn.poll().into_iter().find_map(|e| match e {
                RoomEv::Joined { role, .. } => Some(role),
                _ => None,
            });
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(role, Some(Role::Offer), "役 host を取れない");
        let wrong = code::write_initiator(&Code {
            side: Side::Initiator,
            session_id: SESSION,
            secret: Some(SECRET),
            name: Name::new("caster"),
            nat: higanr_core::nat::NatMark::UNKNOWN,
            candidates: Candidates::from_addrs(&[caster_addr()]).unwrap(),
            expires: unix() + 1_800,
        })
        .unwrap();
        match conn.submit_code(&wrong) {
            Ok(()) => break conn,
            Err(SubmitRefused::NotSent) | Err(SubmitRefused::Core(_)) => {
                assert!(t.elapsed() < Duration::from_secs(5));
            }
        }
    };
    let mut now = 0u64;
    while !k.runner.is_done() {
        k.runner.step(now, unix());
        let _ = caster.poll();
        now += 10;
        std::thread::sleep(Duration::from_millis(10));
        assert!(t.elapsed() < Duration::from_secs(20), "終わらない");
    }
    assert_eq!(state_of(&k.link), (CodeState::Idle, Event::SpectateBadCode));
    assert_eq!(k.slot.generation(), 0, "読めないコードで設定を置いた");
    assert!(k.slot.gave_up());
    let c = k.shared.counts();
    assert_eq!(
        (
            c[Stat::CodesReceived],
            c[Stat::CodeUnreadable],
            c[Stat::RepliesSent]
        ),
        (1, 1, 0),
        "{c:?}"
    );
}
