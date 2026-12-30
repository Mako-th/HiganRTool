//! 受け渡しのバッファの検査。

use super::*;
use crate::net_ui::tests::{lobby_wait, watch_row};
use higanr_core::net_menu::{CodeState, Event};

#[test]
fn every_order_keeps_its_ring_number_both_ways() {
    use Order::*;
    let numbered = [
        (1, Create),
        (2, Paste),
        (3, Cancel),
        (4, Room),
        (5, Spectate),
        (6, SpectateCancel),
        (7, Random),
        (8, SpectateCopy),
        (9, LobbyCreate),
        (10, LobbyJoin),
    ];
    for (code, order) in numbered {
        // 指示を足すとここがコンパイルできなくなる。この並びと上の表の両方に足す。
        match order {
            Create | Paste | Cancel | Room | Spectate => {}
            SpectateCancel | Random | SpectateCopy | LobbyCreate | LobbyJoin => {}
        }
        assert_eq!(order.code(), code, "{order:?}");
        assert_eq!(Order::from_code(code), Some(order), "{code}");
    }
    assert_eq!(Order::from_code(0), None);
    assert_eq!(Order::from_code(numbered.len() as u32 + 1), None);
}

#[test]
fn orders_and_shape_cross_the_link_in_order() {
    let l = UiLink::new();
    assert_eq!((l.take_order(), l.shape()), (None, None));
    l.send(Cmd::Create);
    l.send(Cmd::Paste);
    l.send(Cmd::Cancel);
    assert_eq!(l.room_name(), None, "名を決める前に名が読める");
    l.send(Cmd::Room(RoomBuf::from_name("Synth-Room_1").unwrap()));
    assert_eq!(l.take_order(), Some(Order::Create));
    assert_eq!(l.take_order(), Some(Order::Paste));
    assert_eq!(l.take_order(), Some(Order::Cancel));
    assert_eq!(l.take_order(), Some(Order::Room));
    assert_eq!(l.take_order(), None);
    assert_eq!(l.room_name(), RoomBuf::from_name("Synth-Room_1"));
    assert_eq!(l.spectate_name(), None, "名を決める前に観戦の名が読める");
    l.send(Cmd::Spectate(RoomBuf::from_name("Watch-1").unwrap()));
    l.send(Cmd::SpectateCancel);
    assert_eq!(l.take_order(), Some(Order::Spectate));
    assert_eq!(l.take_order(), Some(Order::SpectateCancel));
    assert_eq!(l.take_order(), None);
    assert_eq!(l.spectate_name(), RoomBuf::from_name("Watch-1"));
    assert_eq!(l.room_name(), RoomBuf::from_name("Synth-Room_1"));
    // 観戦コードでの観戦も指示は`Order::Spectate`。違いは`spectate_by_code`だけ。ルーム名か一覧で決定し直すと消える。
    assert!(!l.spectate_by_code());
    l.send(Cmd::SpectateCode);
    assert_eq!(l.take_order(), Some(Order::Spectate));
    assert!(l.spectate_by_code());
    l.send(Cmd::Spectate(RoomBuf::from_name("Watch-2").unwrap()));
    assert!(
        !l.spectate_by_code(),
        "ルーム名の観戦が観戦コードの経路のまま"
    );
    l.send(Cmd::SpectateCode);
    let row = watch_row(7, "a", "b", 0);
    l.send(Cmd::SpectateListed(row));
    assert!(!l.spectate_by_code(), "一覧の観戦が観戦コードの経路のまま");
    l.send(Cmd::CopySpectateCode);
    assert_eq!(l.take_order(), Some(Order::Spectate));
    assert_eq!(l.take_order(), Some(Order::Spectate));
    assert_eq!(l.take_order(), Some(Order::Spectate));
    assert_eq!(l.take_order(), Some(Order::SpectateCopy));
    assert_eq!(l.take_order(), None);
    for _ in 0..(ORDER_RING + 5) {
        l.send(Cmd::Create);
    }
    let mut n = 0;
    while l.take_order().is_some() {
        n += 1;
    }
    assert_eq!(n, ORDER_RING, "溢れた分は捨てる");
    l.send(Cmd::Paste);
    assert_eq!(l.take_order(), Some(Order::Paste), "取った後はまた入る");
    assert_eq!(l.start_delay(), None, "触っていない");
    for p in (0..=MAX_PICK_DELAY)
        .map(Pick::Rollback)
        .chain(std::iter::once(Pick::Delay))
    {
        for d in
            std::iter::once(DelayChoice::Auto).chain((0..=MAX_PICK_DELAY).map(DelayChoice::Fixed))
        {
            l.send(Cmd::Shape(p, d));
            assert_eq!(l.shape(), Some(p), "{p:?} {d:?}");
            assert_eq!(l.start_delay(), Some(d), "{p:?} {d:?}");
        }
    }
}

#[test]
fn the_note_box_round_trips_and_refuses_half_written() {
    let nb = NoteBox::new();
    let read = || nb.read().flatten().map(|w| Note::from_words(&w));
    assert_eq!(read(), None, "まだ書かれていない");
    let n = Note {
        seq: 7,
        event: Event::Made,
        state: CodeState::Offered,
        code_len: 58,
        since: 99,
        ..Note::default()
    };
    nb.store(n.to_words());
    assert_eq!(read(), Some(n));
    nb.set_seq(nb.version() + 1);
    assert_eq!(read(), None);
}

#[test]
fn the_room_name_box_round_trips_and_refuses_half_written() {
    let nb = RoomNameBox::new();
    let read = || nb.read().flatten().map(|w| RoomBuf::from_words(&w));
    assert_eq!(read(), None, "まだ書かれていない");
    let a = RoomBuf::from_name("Alpha-1").unwrap();
    nb.store(a.to_words());
    assert_eq!(read(), Some(a));
    let b = RoomBuf::from_name("b").unwrap();
    nb.store(b.to_words());
    assert_eq!(read(), Some(b), "新しい名が古い名を置き換えない");
    nb.store(RoomBuf::new().to_words());
    assert_eq!(read(), Some(RoomBuf::new()));
    nb.set_seq(nb.version() + 1);
    assert_eq!(read(), None);
}

#[test]
fn the_watch_list_box_carries_a_whole_list_and_only_newer_ones() {
    use higanr_core::watch_list::{ListStatus, WatchSnapshot};
    let link = UiLink::new();
    let mut snap = Box::new(WatchSnapshot::EMPTY);
    let mut seen = link.watch_list_version();
    assert!(
        !link.read_watch_list(&mut snap, &mut seen),
        "何も置いていない"
    );
    let rows: Vec<_> = (0..100u8)
        .map(|i| watch_row(i + 1, &format!("P{i}"), "Bob", i % 11))
        .collect();
    link.publish_watch_list(ListStatus::Ready, &rows);
    assert!(link.read_watch_list(&mut snap, &mut seen));
    assert_eq!((snap.status, snap.len()), (ListStatus::Ready, 100));
    assert_eq!(snap.rows(), &rows[..]);
    assert!(
        !link.read_watch_list(&mut snap, &mut seen),
        "同じバージョンは読み直さない"
    );
    // 行が減ったとき・状態だけが変わったとき・100件を越えたとき。
    link.publish_watch_list(ListStatus::Failed, &[]);
    assert!(link.read_watch_list(&mut snap, &mut seen));
    assert_eq!((snap.status, snap.len()), (ListStatus::Failed, 0));
    let many: Vec<_> = (0..120u8).map(|i| watch_row(i + 1, "A", "B", 0)).collect();
    link.publish_watch_list(ListStatus::Ready, &many);
    assert!(link.read_watch_list(&mut snap, &mut seen));
    assert_eq!(snap.len(), 100);
    // 画面に入ったときのバージョンを覚えておけばそれより前に届いた一覧は読まない。
    let mut seen = link.watch_list_version();
    assert!(!link.read_watch_list(&mut snap, &mut seen));
    link.publish_watch_list(ListStatus::Loading, &[]);
    assert!(link.read_watch_list(&mut snap, &mut seen));
    assert_eq!((snap.status, snap.len()), (ListStatus::Loading, 0));
}

#[test]
fn a_listed_pick_reaches_the_opener_and_a_typed_name_clears_it() {
    let link = UiLink::new();
    assert_eq!(link.spectate_pick(), None);
    let row = watch_row(7, "Alice", "Bob", 2);
    link.send(Cmd::SpectateListed(row));
    assert_eq!(link.take_order(), Some(Order::Spectate));
    assert_eq!(link.spectate_pick(), Some(row));
    assert_eq!(
        link.spectate_name(),
        None,
        "一覧の選びがルーム名の入れ物に触った"
    );
    // 別の行を選び直せる。
    let other = watch_row(8, "Carol", "Dave", 0);
    link.send(Cmd::SpectateListed(other));
    assert_eq!(link.spectate_pick(), Some(other));
    // ルーム名で決定し直したら前に選んだ行は消えて打ったルーム名を使う。
    link.send(Cmd::Spectate(RoomBuf::from_name("typed-1").unwrap()));
    assert_eq!(link.spectate_pick(), None);
    assert_eq!(link.spectate_name(), RoomBuf::from_name("typed-1"));
    assert_eq!(link.take_order(), Some(Order::Spectate));
    assert_eq!(link.take_order(), Some(Order::Spectate));
    assert_eq!(link.take_order(), None);
}

#[test]
fn the_lobby_box_and_the_pick_carry_rows_and_rooms_and_only_newer_lists() {
    let link = UiLink::new();
    let g = link.next_lobby_generation();
    let mut snap = Box::new(LobbySnapshot::EMPTY);
    let mut seen = link.lobby_list_version();
    assert!(!link.read_lobby_list(&mut snap, &mut seen, g));
    let rows: Vec<_> = (0..LOBBY_ROWS_MAX as u8 + 3)
        .map(|i| {
            if i % 2 == 0 {
                lobby_wait(i + 1, &format!("W{i}"))
            } else {
                LobbyRow::Play(higanr_core::lobby::PlayRow {
                    row: watch_row(i, "Alice", "Bob", i % 4),
                    watch: i % 3 == 0,
                })
            }
        })
        .collect();
    assert!(link.publish_lobby_list(g, ListStatus::Ready, &rows));
    assert!(link.read_lobby_list(&mut snap, &mut seen, g));
    assert_eq!(snap.status, ListStatus::Ready);
    assert_eq!(
        snap.rows(),
        &rows[..LOBBY_ROWS_MAX],
        "上限を越える分は捨てる"
    );
    assert!(
        !link.read_lobby_list(&mut snap, &mut seen, g),
        "同じバージョン"
    );
    assert!(link.publish_lobby_list(g, ListStatus::Failed, &[]));
    assert!(link.read_lobby_list(&mut snap, &mut seen, g));
    assert_eq!((snap.status, snap.len()), (ListStatus::Failed, 0));
    // 打ったルーム名と割り当てられたルーム名は別々に渡る。
    assert_eq!(link.lobby_pick(), None);
    let typed = RoomBuf::from_name("Typed-1").unwrap();
    let LobbyRow::Wait(w) = lobby_wait(9, "Bob") else {
        unreachable!()
    };
    link.send(Cmd::LobbyJoin(typed, w.room));
    assert_eq!(link.take_order(), Some(Order::LobbyJoin));
    assert_eq!(link.lobby_pick(), Some(w.room));
    assert_eq!(link.room_name(), Some(typed));
    link.send(Cmd::LobbyCreate(RoomBuf::from_name("Typed-2").unwrap()));
    assert_eq!(link.take_order(), Some(Order::LobbyCreate));
    assert_eq!(link.room_name(), RoomBuf::from_name("Typed-2"));
    assert_eq!(link.take_order(), None);
}

#[test]
fn the_own_lobby_box_holds_a_room_until_it_is_cleared() {
    let link = UiLink::new();
    assert_eq!(link.own_lobby(), None);
    let LobbyRow::Wait(w) = lobby_wait(7, "Me") else {
        unreachable!()
    };
    link.set_own_lobby(Some(&w.room));
    assert_eq!(link.own_lobby(), Some(w.room));
    link.set_own_lobby(None);
    assert_eq!(link.own_lobby(), None, "空にしても残る");
    link.set_own_lobby(Some(&w.room));
    assert_eq!(link.own_lobby(), Some(w.room), "空にした後に書き直せない");
    assert_eq!(link.lobby_pick(), None, "選んだ行の箱と混ざった");
}
