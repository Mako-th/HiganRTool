//! ゲーム内メニューの入口。Matchの画面（screen_id 6）の5番目「妖怪 対 妖怪」（カーソル4）の決定をゲームに渡さず代わりにこのツールのメニューを開く。
//!
//! 決定を1回でもゲームに渡すと取り返せない:
//! - ゲームが内蔵ネット対戦の経路へ移る（`0x0042A834`〜`0x0042A856`）
//! - 入力の地点`0x0043112D`が呼ばれなくなる（`0x00431127`の分岐）
//! - オプションのフィールド`[0x4B3538]`が書かれ、終了時にゲームの設定ファイルへ保存される
//!
//! そのため今のtickのワードをそのまま渡すと決定が読まれるかをゲームの処理と同じ順で計算する（`leaks`）。読まれるtickだけワードの代わりに0を渡す。
//!
//! ゲームの処理の順（M = MainMenu。ハンドラは`0x0042A7D1`、`[M+0x28]` = 1 の分岐は`0x0042A809`）:
//! 1. `[M+0x1B238]`が0でなければハンドラを呼ばない（画面の振り分け`0x0042A9CB`の`0x0042A9CF`〜`0x0042A9DA`）
//! 2. 上下のキーでカーソルを動かす（`0x0042A80D`が n = 5 で`0x0042457A`を呼ぶ）
//! 3. InputManager[2]の押した瞬間`[0x4ACF3A]`（`+0x06`）に`0x1001`（ZとEnter）のどちらかが立っていれば決定（`0x0042A81D`〜`0x0042A826`）
//! 4. 動いた後のカーソルを読んで4と比べる（`0x0042A828`〜`0x0042A82A`）
//!
//! 押した瞬間とリピートはDLLが`feed 0x0042ACE0`にワードを渡してゲームに作らせる。
//! `input_model::InputState::feed`が同じ計算をするので渡す前に結果が分かる。
#![forbid(unsafe_code)]

// 上・下のビットはゲームの命令にある値と同じ（`0x00424592 push $0x10` / `0x004245C5 push $0x20`）。
use crate::input_model::InputState;
use crate::input_model::keys::{DOWN, UP, Z};
use crate::menu_model::{DECIDE_BITS, SCREEN_MODE};

pub const SCREEN_MATCH_MODE: u32 = SCREEN_MODE as u32;
/// StoryとExtraの難易度の画面。Matchの難易度の画面（7）と同じ処理`0x0042A45B`で動く。
pub const SCREEN_STORY: u32 = 2;
pub const SCREEN_EXTRA: u32 = 4;
/// Matchの画面の項目の数（`0x0042A809 push $5`）。
pub const MODE_ITEMS: i32 = 5;
/// 入口に使う項目「妖怪 対 妖怪」のカーソル（0始まり。`0x0042A82A cmp $4`）。
pub const YOKAI_CURSOR: i32 = 4;

/// 入力の地点で読んだMainMenu（M）の値。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryView {
    /// 画面の番号（`[M+0x1B228]`）。
    pub screen: u32,
    /// 画面の中の状態（`[M+0x28]`）。1のときだけ決定を読む。
    pub sub: u32,
    /// 画面の切り替え中かどうか（`[M+0x1B238]`）。0以外の間はハンドラが走らない。
    pub trans: u32,
    /// カーソル（`[M+0x00]`）。ゲームは符号つき32ビットで比べる（`0x004245B1 cmp %ebx,(%esi); jge`）。
    pub cursor: u32,
}

/// ゲームの上下の処理（`0x0042457A`）を通した後のカーソル。
/// `edge`はInputManager[2]の押した瞬間（`+0x06`）とリピート（`+0x04`）のOR。ゲームはどちらに立っていても押されたとみなす（`0x00423158`）。
/// 上（`0x10`）が立っていれば下は見ない（`0x00424596`〜`0x004245A0`と`0x004245C5`〜`0x004245D3`）。
pub fn cursor_after_move(cursor: i32, edge: u16) -> i32 {
    cursor_after_move_n(cursor, edge, MODE_ITEMS)
}

/// 項目の数`n`を選べる`cursor_after_move`。タイトルも同じ`0x0042457A`を n = 8 で呼ぶ（`0x0042A0C4 push $8`）。
pub fn cursor_after_move_n(cursor: i32, edge: u16, n: i32) -> i32 {
    let step = |c: i32| {
        // ゲームと同じ順で折り返す。負なら n − 1、n以上なら0（`0x004245B1`〜`0x004245BE`・`0x004245E4`〜`0x004245F1`）。
        let c = if c < 0 { n - 1 } else { c };
        if c >= n { 0 } else { c }
    };
    if edge & UP != 0 {
        step(cursor.wrapping_sub(1))
    } else if edge & DOWN != 0 {
        step(cursor.wrapping_add(1))
    } else {
        cursor
    }
}

/// ワード`word`をInputManager[2]へfeedした後にゲームが読む`(押した瞬間, リピート)`。
/// `im2`はfeedする前のInputManager[2]の状態（`feeds::im_from_bytes`）。
pub fn predicted_edges(im2: &InputState, word: u16) -> (u16, u16) {
    let mut s = *im2;
    s.feed(word);
    (s.pressed, s.repeat)
}

/// `word`をそのままfeedしたら「妖怪 対 妖怪」の決定がゲームに読まれるかどうか。
/// trueなら呼び手は3つのInputManagerに0をfeedし、このツールのメニューを開く。
///
/// 次が全部揃うと読まれる:
/// - Matchの画面で、`[M+0x28]`が1、`[M+0x1B238]`が0
/// - 押した瞬間に`0x1001`（ZかEnter）が立つ。リピートは使われない
/// - 同じtickの上下の処理の後のカーソルが4
pub fn leaks(v: &EntryView, im2: &InputState, word: u16) -> bool {
    if v.screen != SCREEN_MATCH_MODE || v.sub != 1 || v.trans != 0 {
        return false;
    }
    let (pressed, repeat) = predicted_edges(im2, word);
    if pressed & DECIDE_BITS == 0 {
        return false;
    }
    cursor_after_move(v.cursor as i32, pressed | repeat) == YOKAI_CURSOR
}

/// 自動の前進（`advance`）で1 tickにすること。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Advance {
    /// 何も押さない（0をfeedする）。
    Idle,
    /// このワードをfeedする。
    Press(u16),
}

/// 接続した後にMatchの画面の「人間 対 人間」（カーソル0）を自動で選んで難易度の画面へ進める。1 tickに1回呼ぶ。
/// カーソルはメモリに書かず、上を押して動かす。カーソルが0に着いたのを読んでから決定を1回押す。
/// カーソルが4のまま決定を渡すと内蔵ネット対戦へ移って取り返せないため。
///
/// 次のtickは何も押さない:
/// - 押したいキーが前のtickから押されたまま（`im2.cur`）。離してから押さないと押した瞬間にならない
/// - ゲームがキーを読まない（`[M+0x28]`が1でないか、`[M+0x1B238]`が0でない）
/// - `leaks`がtrue。上の決まりだけでも起きない見込みだが、1回でも起きると取り返せないので別に調べる
pub fn advance(v: &EntryView, im2: &InputState) -> Advance {
    // 呼び手（`net_ui`）は画面6のtickにしか呼ばない。念のため画面も見る。
    if v.screen != SCREEN_MATCH_MODE || v.sub != 1 || v.trans != 0 {
        return Advance::Idle;
    }
    let want = if v.cursor as i32 == 0 { Z } else { UP };
    if im2.cur & want != 0 || leaks(v, im2, want) {
        return Advance::Idle;
    }
    Advance::Press(want)
}

#[cfg(test)]
mod tests {
    use super::*;

    const Z: u16 = 0x0001;
    const X: u16 = 0x0002;
    const ENTER: u16 = 0x1000;
    const DOWN: u16 = 0x0020;

    fn view(cursor: i32) -> EntryView {
        EntryView {
            screen: SCREEN_MATCH_MODE,
            sub: 1,
            trans: 0,
            cursor: cursor as u32,
        }
    }

    fn idle() -> InputState {
        InputState::new()
    }

    #[test]
    fn a_decide_on_the_yokai_item_leaks_and_on_any_other_item_does_not() {
        for word in [Z, ENTER, Z | ENTER] {
            assert!(leaks(&view(4), &idle(), word), "word {word:#06x}");
        }
        for c in [0, 1, 2, 3] {
            for word in [Z, ENTER] {
                assert!(
                    !leaks(&view(c), &idle(), word),
                    "cursor {c} word {word:#06x}"
                );
            }
        }
        for c in [5, 6, 100, -2] {
            assert!(!leaks(&view(c), &idle(), Z), "cursor {c}");
        }
    }

    #[test]
    fn the_move_in_the_same_tick_decides_which_item_the_decide_hits() {
        assert!(leaks(&view(3), &idle(), 0x0020 | Z));
        assert!(leaks(&view(0), &idle(), 0x0010 | Z));
        assert!(!leaks(&view(4), &idle(), 0x0020 | Z));
        assert!(!leaks(&view(4), &idle(), 0x0010 | Z));
        // 上と下が同時: 上だけが効く（`0x004245A0`の後に下を見ない）。4 → 3、3 → 2（4にならない）、0 → 4。
        assert!(!leaks(&view(4), &idle(), 0x0030 | Z));
        assert!(!leaks(&view(3), &idle(), 0x0030 | Z));
        assert!(leaks(&view(0), &idle(), 0x0030 | Z));
        assert!(!leaks(&view(3), &idle(), 0x0020));
        assert!(!leaks(&view(4), &idle(), 0));
    }

    #[test]
    fn only_a_tick_the_game_reads_the_decide_counts() {
        let ok = view(4);
        assert!(leaks(&ok, &idle(), Z));
        for bad in [
            EntryView { screen: 7, ..ok },
            EntryView { screen: 5, ..ok },
            EntryView { screen: 0, ..ok },
            EntryView { sub: 0, ..ok },
            EntryView { sub: 2, ..ok },
            EntryView { sub: 3, ..ok },
            EntryView { trans: 1, ..ok },
            EntryView { trans: 2, ..ok },
            EntryView {
                trans: 0x8000_0000,
                ..ok
            },
        ] {
            assert!(!leaks(&bad, &idle(), Z), "{bad:?}");
        }
    }

    #[test]
    fn only_a_fresh_z_or_enter_press_counts() {
        let mut held = idle();
        held.feed(Z);
        assert!(!leaks(&view(4), &held, Z));
        assert!(!leaks(&view(4), &held, Z | 0x0010));
        let mut released = held;
        released.feed(0);
        assert!(leaks(&view(4), &released, Z));
        assert!(leaks(&view(4), &held, Z | ENTER));
        for w in [
            X, 0x0004, 0x0008, 0x0100, 0x0200, 0x4000, 0x0010, 0x0020, 0x0040, 0x0080, 0x0800,
            0x2000,
        ] {
            assert!(!leaks(&view(4), &idle(), w), "word {w:#06x}");
        }
    }

    #[test]
    fn a_repeat_tick_moves_the_cursor_but_never_decides() {
        // 下を25 tick押し続けた状態。次のtick（26回目）でリピートが発火する（`input_model`の閾値）。
        let mut im = idle();
        for _ in 0..25 {
            im.feed(0x0020);
        }
        let (pressed, repeat) = predicted_edges(&im, 0x0020);
        assert_eq!((pressed, repeat), (0, 0x0020), "26 回目のリピート");
        // リピートで3 → 4に動く。同じtickにZを新しく押すと決定が「妖怪 対 妖怪」に当たる。
        assert!(leaks(&view(3), &im, 0x0020 | Z));
        assert!(!leaks(&view(3), &im, 0x0020));
        // リピートのtickでカーソルが4のまま決定の押下があっても、下のリピートで0へ動けば当たらない。
        assert!(!leaks(&view(4), &im, 0x0020 | Z));
        let mut zrep = idle();
        for _ in 0..25 {
            zrep.feed(Z);
        }
        let (p, r) = predicted_edges(&zrep, Z);
        assert_eq!((p, r), (0, Z));
        assert!(!leaks(&view(4), &zrep, Z));
    }

    #[test]
    fn the_cursor_model_matches_a_hand_counted_table() {
        // (今のカーソル, 上のあと, 下のあと)
        let table = [(0, 4, 1), (1, 0, 2), (2, 1, 3), (3, 2, 4), (4, 3, 0)];
        for (c, up, down) in table {
            assert_eq!(cursor_after_move(c, 0x0010), up, "up from {c}");
            assert_eq!(cursor_after_move(c, 0x0020), down, "down from {c}");
            assert_eq!(cursor_after_move(c, 0x0000), c, "no move from {c}");
            assert_eq!(cursor_after_move(c, 0x0040 | 0x0080 | Z), c, "left/right/Z");
            assert_eq!(cursor_after_move(c, 0x0030), up, "both = up");
        }
        // 範囲の外から動いたときもゲームの式のとおり（−1で上 → −2 → n − 1 = 4。5で下 → 6 → 0）。
        assert_eq!(cursor_after_move(-1, 0x0010), 4);
        assert_eq!(cursor_after_move(5, 0x0020), 0);
        assert_eq!(cursor_after_move(5, 0x0010), 4);
    }

    /// 自動の前進をゲームの模型で最後まで回す。戻りは（押したワードの列, 決定を押したときのカーソル, 漏れた回数）。`start`は初めのカーソル。
    fn run_advance(start: i32) -> (Vec<u16>, Option<i32>, u32) {
        let mut cursor = start;
        let mut im = InputState::new();
        let mut fed = Vec::new();
        let mut decided_at = None;
        let mut leaked = 0;
        for _ in 0..64 {
            let v = EntryView {
                screen: SCREEN_MATCH_MODE,
                sub: 1,
                trans: 0,
                cursor: cursor as u32,
            };
            let word = match advance(&v, &im) {
                Advance::Idle => 0,
                Advance::Press(w) => w,
            };
            if leaks(&v, &im, word) {
                leaked += 1;
            }
            let (pressed, repeat) = predicted_edges(&im, word);
            im.feed(word);
            fed.push(word);
            // ゲームの処理の順: 上下（動く）→ 決定（動いた後のカーソルを読む）。
            cursor = cursor_after_move(cursor, pressed | repeat);
            if pressed & 0x1001 != 0 {
                decided_at = Some(cursor);
                break;
            }
        }
        (fed, decided_at, leaked)
    }

    #[test]
    fn the_advance_walks_up_to_item_zero_then_decides_once_and_never_leaks() {
        for start in 0..5 {
            let (fed, decided_at, leaked) = run_advance(start);
            assert_eq!(leaked, 0, "start {start}: 漏れた");
            assert_eq!(
                decided_at,
                Some(0),
                "start {start}: 決定はカーソル 0 で（{fed:?}）"
            );
            assert_eq!(
                fed.iter().filter(|&&w| w == 0x0001).count(),
                1,
                "start {start}"
            );
            assert_eq!(
                fed.iter().filter(|&&w| w == UP).count(),
                start as usize,
                "start {start}"
            );
            // 同じワードを続けて渡さない（違うキーへ移るtickは前のキーが離れる）ので押した瞬間が毎回できる。
            for pair in fed.windows(2) {
                assert!(
                    pair[0] == 0 || pair[0] != pair[1],
                    "start {start}: 同じ語を続けて押している（押した瞬間ができない） {fed:?}"
                );
            }
        }
    }

    #[test]
    fn the_advance_waits_when_the_game_does_not_read_and_stops_off_the_screen() {
        let ok = EntryView {
            screen: SCREEN_MATCH_MODE,
            sub: 1,
            trans: 0,
            cursor: 2,
        };
        let idle = InputState::new();
        assert_eq!(advance(&ok, &idle), Advance::Press(UP));
        for bad in [
            EntryView { sub: 0, ..ok },
            EntryView { sub: 2, ..ok },
            EntryView { trans: 1, ..ok },
        ] {
            assert_eq!(advance(&bad, &idle), Advance::Idle, "{bad:?}");
        }
        for screen in [1, 5, 7, 8, 16] {
            assert_eq!(advance(&EntryView { screen, ..ok }, &idle), Advance::Idle);
        }
        let mut held = idle;
        held.feed(UP);
        assert_eq!(advance(&ok, &held), Advance::Idle);
        let at0 = EntryView { cursor: 0, ..ok };
        assert_eq!(advance(&at0, &idle), Advance::Press(Z));
        let mut zheld = idle;
        zheld.feed(Z);
        assert_eq!(advance(&at0, &zheld), Advance::Idle);
    }

    #[test]
    fn a_pressed_advance_word_never_leaks_in_any_state() {
        let states: [InputState; 8] = {
            let mut v = [InputState::new(); 8];
            for (i, w) in [0u16, UP, Z, UP | Z, DOWN, DOWN | Z, 0x0030, 0x1001]
                .into_iter()
                .enumerate()
            {
                let mut s = InputState::new();
                for _ in 0..(1 + i % 3) {
                    s.feed(w);
                }
                v[i] = s;
            }
            v
        };
        let (mut presses, mut z_presses, mut combos) = (0, 0, 0);
        for cursor in -3..9 {
            for screen in [1u32, 6, 7] {
                for sub in 0..3 {
                    for trans in 0..2 {
                        for im in &states {
                            combos += 1;
                            let v = EntryView {
                                screen,
                                sub,
                                trans,
                                cursor: cursor as u32,
                            };
                            if let Advance::Press(w) = advance(&v, im) {
                                presses += 1;
                                assert!(!leaks(&v, im, w), "{v:?} {w:#x}");
                                if w & 0x1001 != 0 {
                                    z_presses += 1;
                                    assert_eq!(cursor, 0, "決定はカーソル 0 のときだけ");
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(combos, 12 * 3 * 3 * 2 * 8);
        assert!(
            presses > 50 && z_presses > 0,
            "押した組 {presses}・決定 {z_presses}（0 なら検査が空）"
        );
    }
}
