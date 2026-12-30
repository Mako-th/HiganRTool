//! ネット対戦の選択画面（難易度・キャラ・マップ）で、自分のゲームに渡す入力とカーソルを決める。
//! 決定とキャンセルはホストが順番を決めてSTEPで送り、両者のゲームに同じ順で渡す（`higanr_core::menu_model`）。
//! ゲームは演出中の押下を無視するので読めるときにだけ渡す。決定は渡す直前にカーソルを合わせる。
//!
//! - 自分が押したキーを押下にする: `local_press`・`repress`
//! - 届いた押下を今渡せるかを調べる: `reads_step`
//! - 押下を渡すtickの入力ワードとカーソル: `apply_plan`・`align_plan`
//! - キャラ選択の相手のカーソル: `peer_word`・`peer_sync`
//! - ランダムのマップを具体的なマップにする: `pick_any_map`・`reroll_map`
//!
//! ゲームのメモリは呼び出し側が読み書きする。
//! ゲームのスレッドで走るのでメモリの確保とパニックしうる添字を使わない。添字は`& 15`などで範囲に収めるか`get`で読む。
#![forbid(unsafe_code)]

use higanr_core::input_model::keys;
use higanr_core::lockstep::by_seat;
use higanr_core::menu_model::{
    APPLY_CLEAR_BITS, MAP_ITEM_RANDOM_ANY, MAP_ITEM_RANDOM_OF_TWO, MAP_LIST_EMPTY, SCREEN_CHARA,
    SCREEN_DIFFICULTY, SCREEN_MAP, TRANSITION_BITS, chara_value, chara_value_parts,
    is_human_selection, peer_chara_word, press_kind, reads_presses,
};
use higanr_core::selection::{PeerCursor, Press};
use higanr_core::wire::{CURSOR_NONE, Seat, Step, StepKind};

use crate::th09_addr::{MENU_CHARA_CURSOR, MENU_CURSOR};

/// 入力の地点で読んだ選択画面の状態。今の場面がメニュー（1）で次の場面の要求がマッチ（2）でないときだけ読む。Mは`[0x4AC8C0]`のMainMenu。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MenuView {
    /// 画面の番号（`[M+0x1B228]`）。7 = 難易度、8 = キャラ、16 = マップ。
    pub screen: u32,
    /// 画面の中の段階（`[M+0x28]`）。0 = 画面に入る演出中、1 = 操作できる。1のときだけゲームが押下を読む。
    pub sub: u32,
    /// 画面の切り替え中かどうか（`[M+0x1B238]`）。0以外の間はゲームが画面の処理をしない。
    pub trans: u32,
    /// 難易度とマップのカーソル（`[M+0x00]`）。マップでは`map_list`の中の位置。
    pub cursor: u32,
    /// キャラ選択のカーソル（0〜15）。1P = `[M+0x10]`、2P = `[M+0x14]`。
    pub chara_cursor: [u32; 2],
    /// キャラを決定したかどうか（0 = 選択中、1 = 決定済み）。1P = `[M+0x18]`、2P = `[M+0x1C]`。
    pub decided: [u32; 2],
    /// Matchの種類（`[0x4A7EA4]`）。0 = 人間 対 人間。
    pub select_kind: u32,
    /// マップの一覧（`0x4AC8C4`）。0〜13 = マップ、14 = 2人のキャラのどちらかのマップ、15 = 解放済みからランダム、0xFF = 空き。
    pub map_list: [u8; 16],
}

pub fn seat_index(s: Seat) -> usize {
    match s {
        Seat::P1 => 0,
        Seat::P2 => 1,
    }
}

/// ネット対戦で同期する選択画面にいるかどうか（人間 対 人間の難易度・キャラ・マップ）。
pub fn in_selection(v: &MenuView) -> bool {
    is_human_selection(v.screen, v.select_kind)
}

/// このtickにゲームが押下を読むかどうか。
pub fn accepting(v: &MenuView) -> bool {
    in_selection(v) && reads_presses(v.sub, v.trans)
}

/// この押下を今渡したらゲームが処理するかどうか。キャラの決定は、そのサイドが決定済みならゲームが無視する。
/// 難易度のキャンセルでは、ゲームは`[[0x4B42D0]+0xA8] == 0`（内蔵のネット対戦でない）も条件にする。普段は0の見込みなのでここでは見ない。
pub fn reads(v: &MenuView, kind: StepKind, value: u8) -> bool {
    if kind == StepKind::Format {
        // 同期方式の切り替えはゲームに何も渡さないので選択画面にいれば処理できる。
        // 画面に入る演出が終わるのを待つと切り替えが後のtickにずれ、最初のINPUTより前に両者の順番を揃えられないことがある。
        return in_selection(v);
    }
    if !accepting(v) {
        return false;
    }
    if v.screen == u32::from(SCREEN_CHARA) && kind == StepKind::Decide {
        let (seat, _, _) = chara_value_parts(value);
        return v.decided.get(seat) == Some(&0);
    }
    true
}

/// 届いた押下をこのtickに渡せるかどうか。ホストではゲストの要求（STEP_REQ）、ゲストではホストのSTEPを調べる。
/// 押下の画面が今の画面と同じで、ゲームがその押下を処理するときだけ渡せる。
/// 画面の番号が0の押下（peer_simのv0が送る）は渡さない。
pub fn reads_step(v: &MenuView, st: &Step) -> bool {
    st.screen != 0 && u32::from(st.screen) == v.screen && reads(v, st.kind, st.value)
}

/// マップの画面でカーソルが指している一覧の値（0〜15）。
/// 空き（0xFF）は14とみなす。空きで決定するとゲームは −1をマップの番号に書き（`0x004264BF`の`movsbl`）、14で決定したときと同じになるため。
fn map_item_at_cursor(v: &MenuView) -> Option<u8> {
    let item = v.map_list.get((v.cursor & 15) as usize).copied()?;
    Some(if item == MAP_LIST_EMPTY {
        MAP_ITEM_RANDOM_OF_TWO
    } else {
        item & 0x0F
    })
}

/// ホスト用。ゲストのカーソルを自分のカーソルに合わせる押下を作る。使うのは難易度とマップだけで、ほかの画面ではNone。`value`の意味は`menu_model::uses_align`にある。
pub fn align_press(v: &MenuView) -> Option<Press> {
    let screen = u8::try_from(v.screen).ok()?;
    let value = match screen {
        SCREEN_DIFFICULTY => (v.cursor & 3) as u8,
        SCREEN_MAP => map_item_at_cursor(v)?,
        _ => return None,
    };
    Some(Press {
        kind: StepKind::Align,
        value,
        screen,
    })
}

/// ホストが合わせの押下を今のtickに出してよいかどうか。次の2つが揃うまで待つ。
/// - ゲームがカーソルの初期化を終えている。キャラ選択から難易度へ戻るときは初期化が次のtickになるので、戻った直後のカーソルは前の画面の値のまま
/// - 自分が方向・Ctrl・Shiftを押していない。押したまま合わせると、ゲストのゲームで合わせの次のtickが「押した瞬間」になってカーソルが1つ余計に動く
pub fn can_align_now(v: &MenuView, local: u16) -> bool {
    accepting(v) && local & APPLY_CLEAR_BITS == 0
}

/// 自分が押したキーから押下を作る。ゲームがこのtickに処理しない押下ならNone。`held`は押しているキー、`pressed`はこのtickに押したキー、`seat`は自分のサイド。
pub fn local_press(v: &MenuView, held: u16, pressed: u16, seat: usize) -> Option<Press> {
    let kind = press_kind(pressed)?;
    let screen = u8::try_from(v.screen).ok()?;
    let value = match screen {
        SCREEN_DIFFICULTY => (v.cursor & 3) as u8,
        SCREEN_MAP => map_item_at_cursor(v)?,
        SCREEN_CHARA => match kind {
            StepKind::Decide => {
                let cursor = v.chara_cursor.get(seat).copied().unwrap_or(0);
                chara_value(seat, held & keys::SHIFT != 0, (cursor & 15) as u8)
            }
            StepKind::Cancel => chara_value(seat, false, 0),
            // 合わせはホストのプログラムが作り、同期方式の切り替えはTabで作る。どちらもゲームのキーからは作らない。
            StepKind::Align | StepKind::Format => return None,
        },
        _ => return None,
    };
    reads(v, kind, value).then_some(Press {
        kind,
        value,
        screen,
    })
}

/// 通らなかった押下をもう一度出すときに今の画面から作り直す。
/// 押した後に合わせでカーソルが動いていると、古い`value`のままでは画面に見えている項目と違うものを決定してしまう。
/// 今の画面で作れなければ元の押下を返す。キャラの決定では押したときのShiftを引き継ぐ。
pub fn repress(v: &MenuView, p: Press, seat: usize) -> Press {
    let bit = press_bit(p.kind);
    let shift =
        p.screen == SCREEN_CHARA && p.kind == StepKind::Decide && chara_value_parts(p.value).1;
    let held = if shift { bit | keys::SHIFT } else { bit };
    local_press(v, held, bit, seat)
        .filter(|q| q.kind == p.kind && q.screen == p.screen)
        .unwrap_or(p)
}

/// 押下を渡すtickにゲームへ書くもの。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyPlan {
    /// カーソルを合わせるときのMainMenuのオフセットと値。入力ワードを渡す前に書く。
    pub cursor: Option<(u32, u32)>,
    /// 順に1P・2P・両方の合成の入力ワード。
    pub words: [u16; 3],
    /// キャラの決定でカーソルを書いたときに立ち絵も切り替えるサイドとカーソル。ほかはNone。
    pub portrait: Option<(usize, u32)>,
}

/// 押下としてゲームに渡すキー。決定はZ、キャンセルはX。合わせと同期方式の切り替えはゲームのキーを押さない。
fn press_bit(kind: StepKind) -> u16 {
    match kind {
        StepKind::Decide => keys::Z,
        StepKind::Cancel => keys::X,
        StepKind::Align | StepKind::Format => 0,
    }
}

/// 押下のないtickの入力ワード。順に1P・2P・両方の合成。決定とキャンセルのキーは両サイドから除く。押下はSTEPで決まったtickにだけ渡すため。
pub fn normal_words(my_seat: Seat, local: u16, remote: u16) -> [u16; 3] {
    let (p1, p2) = by_seat(my_seat, local & !TRANSITION_BITS, remote & !TRANSITION_BITS);
    [p1, p2, p1 | p2]
}

/// 押下を渡すtickの入力ワードとカーソルを決める。
/// ゲームはカーソルの移動を決定より先に処理する。合わせたカーソルが動かないように方向・Ctrl・Shiftを除く（キャラ選択では押したサイドだけ）。
/// カーソルを合わせるのは決定のときだけ。難易度の画面ではキャンセルでもゲームがカーソルをth09.cfgの難易度（`[0x4B3538]`）へコピーするので、合わせると相手の値が自分の設定に残る。
pub fn apply_plan(v: &MenuView, st: &Step, my_seat: Seat, local: u16, remote: u16) -> ApplyPlan {
    if st.kind == StepKind::Align {
        // 合わせは呼び出し側が`align_plan`で処理する。ここに来たらカーソルを書かない側（ホスト）として扱う。
        return align_plan(v, st, my_seat, local, remote, false);
    }
    if st.kind == StepKind::Format {
        // 同期方式の切り替えはゲームに何も渡さない。入力ワードは押下のないtickと同じ。
        return ApplyPlan {
            cursor: None,
            words: normal_words(my_seat, local, remote),
            portrait: None,
        };
    }
    let mut w = normal_words(my_seat, local, remote);
    let bit = press_bit(st.kind);
    let decide = st.kind == StepKind::Decide;
    let mut cursor = None;
    let mut portrait = None;
    match st.screen {
        SCREEN_DIFFICULTY | SCREEN_MAP => {
            // 難易度とマップの画面でゲームが読むのは合成のワード`[2]`だけなので押下もそこに入れる。
            for x in &mut w {
                *x &= !APPLY_CLEAR_BITS;
            }
            w[2] = w[0] | w[1] | bit;
            if decide {
                cursor = if st.screen == SCREEN_DIFFICULTY {
                    Some((MENU_CURSOR, u32::from(st.value & 3)))
                } else {
                    // 一覧の中の位置は解放状況によって両者で違うので値から探す。自分の一覧になければ合わせない。マップの番号は後でSELECTが揃える。
                    v.map_list
                        .iter()
                        .position(|&x| x == st.value)
                        .map(|i| (MENU_CURSOR, i as u32))
                };
            }
        }
        SCREEN_CHARA => {
            let (seat, shift, cur) = chara_value_parts(st.value);
            let slot = &mut w[seat & 1];
            *slot &= !APPLY_CLEAR_BITS;
            *slot |= bit;
            if decide && shift {
                *slot |= keys::SHIFT;
            }
            w[2] = w[0] | w[1];
            if decide {
                cursor = Some((MENU_CHARA_CURSOR + 4 * (seat as u32 & 1), u32::from(cur)));
                portrait = Some((seat & 1, u32::from(cur)));
            }
        }
        _ => {}
    }
    ApplyPlan {
        cursor,
        words: w,
        portrait,
    }
}

/// 合わせを渡すtickの入力ワードとカーソルを決める。
/// - ゲスト: カーソルをホストの値にする。書いたカーソルがこのtickに動かないように3本とも方向・Ctrl・Shiftを除く
/// - ホスト: 自分の値なので何も書かない。入力ワードも押下のないtickと同じ
///
/// マップの値が自分の一覧になければカーソルは書かない。キャラ選択には合わせがないので届いても書かない。書けなかった数は呼び出し側が数える。
pub fn align_plan(
    v: &MenuView,
    st: &Step,
    my_seat: Seat,
    local: u16,
    remote: u16,
    is_guest: bool,
) -> ApplyPlan {
    let mut w = normal_words(my_seat, local, remote);
    let mut plan = ApplyPlan {
        cursor: None,
        words: w,
        portrait: None,
    };
    if !is_guest {
        return plan;
    }
    for x in &mut w {
        *x &= !APPLY_CLEAR_BITS;
    }
    plan.words = w;
    match st.screen {
        SCREEN_DIFFICULTY => plan.cursor = Some((MENU_CURSOR, u32::from(st.value & 3))),
        SCREEN_MAP => {
            plan.cursor = v
                .map_list
                .iter()
                .position(|&x| x == st.value)
                .map(|i| (MENU_CURSOR, i as u32));
        }
        _ => {}
    }
    plan
}

/// 相手のサイドに渡す入力ワード。キャラ選択では相手のカーソルを位置で書くので、カーソルを動かすキーを除く（`menu_model::peer_chara_word`）。ほかの画面ではそのまま。
pub fn peer_word(screen: u32, remote: u16) -> u16 {
    if screen == u32::from(SCREEN_CHARA) {
        peer_chara_word(remote)
    } else {
        remote
    }
}

/// 自分のMENUに載せる画面の番号とキャラのカーソル。キャラ選択でなければカーソルは`CURSOR_NONE`。
pub fn own_cursor(v: &MenuView, seat: usize) -> (u8, u8) {
    let screen = u8::try_from(v.screen).unwrap_or(0);
    let cursor = match v.chara_cursor.get(seat) {
        Some(&c) if screen == SCREEN_CHARA && c <= 15 => c as u8,
        _ => CURSOR_NONE,
    };
    (screen, cursor)
}

/// キャラ選択で相手のサイドのカーソルを書くときの内容（`peer_sync`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerSync {
    /// MainMenuのオフセットと値。
    pub cursor: (u32, u32),
    /// 立ち絵も切り替えるサイドとカーソル。
    pub portrait: (usize, u32),
    /// カーソルの音を鳴らすかどうか。相手がカーソルを動かしたときに鳴らす。「ランダム」と、画面に入って最初の位置では鳴らさない。
    pub sound: bool,
}

/// キャラ選択で相手のサイドのカーソルを相手の位置に合わせる。書かなくてよければNone。押下を渡さないtickにだけ呼ぶ。
/// 決定済みのサイドはゲームもカーソルを動かさないので書かない。位置が同じときも書かない。
/// `take`は相手の位置を取り出す。取り出すと`moved`がfalseに戻って音が鳴らなくなるので、書ける状態のときだけ呼ぶ。
pub fn peer_sync(
    v: &MenuView,
    my: usize,
    take: impl FnOnce() -> Option<PeerCursor>,
) -> Option<PeerSync> {
    if v.screen != u32::from(SCREEN_CHARA) || !accepting(v) {
        return None;
    }
    let other = 1 - (my & 1);
    if v.decided.get(other) != Some(&0) {
        return None;
    }
    let pc = take()?;
    if pc.screen != SCREEN_CHARA || pc.cursor > 15 {
        return None;
    }
    let cursor = u32::from(pc.cursor);
    if v.chara_cursor.get(other) == Some(&cursor) {
        return None;
    }
    Some(PeerSync {
        cursor: (MENU_CHARA_CURSOR + 4 * other as u32, cursor),
        portrait: (other, cursor),
        sound: pc.moved,
    })
}

/// 「解放済みからランダム」（−2）を選んだときにホストがマップを決める。ゲームの乱数を使わずに`seed`から選ぶ。
/// 選ぶのは一覧にある0〜13、つまりホストが解放済みのマップ。1つもなければ −1。
/// 戻り値はSELECTのマップのフィールドの値（i8を1バイトにしたもの）。
pub fn pick_any_map(list: &[u8; 16], seed: u16) -> u8 {
    let n = list.iter().filter(|&&x| x <= 13).count();
    if n == 0 {
        return (-1i8) as u8;
    }
    list.iter()
        .copied()
        .filter(|&x| x <= 13)
        .nth(usize::from(seed) % n)
        .unwrap_or((-1i8) as u8)
}

/// マップの数（0〜13）。
const MAP_COUNT: u16 = 14;

/// マップの画面で「解放済みからランダム」（−2）を決定した押下かどうか。
pub fn decides_random_any(st: &Step) -> bool {
    st.kind == StepKind::Decide && st.screen == SCREEN_MAP && st.value & 0x0F == MAP_ITEM_RANDOM_ANY
}

/// 再戦のたびにマップを選び直す。`rng`は再戦へ切り替わるtickのゲームの乱数の状態。
/// ゲームは −2のままなら再戦のたびに選び直すが、このツールは具体的なマップを書いているので自分で選び直す。
/// この乱数は両者と観戦者で同じなので、値をやり取りしなくても同じマップになる。解放状況は見ずに全部のマップから選ぶ。
pub fn reroll_map(rng: u16) -> u8 {
    (rng % MAP_COUNT) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use higanr_core::menu_model::{CANCEL_BITS, DECIDE_BITS};

    #[test]
    fn reroll_stays_inside_the_maps_and_follows_the_rng() {
        assert_eq!(reroll_map(0), 0);
        assert_eq!(reroll_map(13), 13);
        assert_eq!(reroll_map(14), 0);
        assert!((0..=u16::MAX).all(|r| reroll_map(r) <= 13));
    }

    #[test]
    fn only_the_random_any_decision_on_the_map_screen_asks_for_a_reroll() {
        let st = |kind, screen, value| Step {
            step: 0,
            kind,
            value,
            screen,
        };
        assert!(decides_random_any(&st(StepKind::Decide, SCREEN_MAP, 15)));
        assert!(!decides_random_any(&st(StepKind::Decide, SCREEN_MAP, 14)));
        assert!(!decides_random_any(&st(StepKind::Cancel, SCREEN_MAP, 15)));
        assert!(!decides_random_any(&st(StepKind::Decide, SCREEN_CHARA, 15)));
    }

    #[test]
    fn picks_an_unlocked_map_for_random_any() {
        let list = [
            0, 3, 13, 14, 15, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        ];
        assert_eq!(pick_any_map(&list, 0), 0);
        assert_eq!(pick_any_map(&list, 1), 3);
        assert_eq!(pick_any_map(&list, 5), 13);
        let none = [
            14, 15, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF,
        ];
        assert_eq!(pick_any_map(&none, 9), 0xFF);
    }

    fn view(screen: u8) -> MenuView {
        MenuView {
            screen: u32::from(screen),
            sub: 1,
            trans: 0,
            cursor: 2,
            chara_cursor: [5, 9],
            decided: [0, 0],
            select_kind: 0,
            map_list: [0, 1, 3, 4, 5, 6, 7, 8, 10, 11, 9, 12, 13, 14, 15, 0xFF],
        }
    }

    fn st(screen: u8, kind: StepKind, value: u8) -> Step {
        Step {
            step: 4,
            kind,
            value,
            screen,
        }
    }

    const D: StepKind = StepKind::Decide;
    const C: StepKind = StepKind::Cancel;

    #[test]
    fn reads_only_when_the_handler_would() {
        let v = view(7);
        assert!(reads(&v, D, 0) && reads(&v, C, 0));
        for bad in [
            MenuView { sub: 0, ..v },
            MenuView { sub: 3, ..v },
            MenuView { trans: 1, ..v },
            MenuView {
                select_kind: 1,
                ..v
            },
            MenuView { screen: 6, ..v },
        ] {
            assert!(!reads(&bad, D, 0), "{bad:?}");
        }
        let mut c = view(8);
        c.decided = [1, 0];
        assert!(!reads(&c, D, chara_value(0, false, 3)), "決めた 1P の決定");
        assert!(reads(&c, D, chara_value(1, false, 3)));
        assert!(
            reads(&c, C, chara_value(0, false, 0)),
            "決めた席の取消は読む"
        );
        assert!(reads_step(&c, &st(8, D, chara_value(1, false, 3))));
        assert!(
            !reads_step(&view(8), &st(7, C, 0)),
            "画面が違う（取消は 8 でも読まれる押下）"
        );
        assert!(
            !reads_step(&c, &st(0, D, chara_value(1, false, 3))),
            "画面なし"
        );
    }

    #[test]
    fn local_press_values() {
        let v = view(7);
        assert_eq!(local_press(&v, DECIDE_BITS, 0, 0), None, "押した瞬間が無い");
        let p = local_press(&v, 0x0003, 0x0003, 0).unwrap();
        assert_eq!((p.kind, p.value, p.screen), (D, 2, 7));
        assert_eq!(
            local_press(&MenuView { cursor: 7, ..v }, 1, 1, 0)
                .unwrap()
                .value,
            3
        );
        let p = local_press(&view(16), 0x0008, 0x0008, 1).unwrap();
        assert_eq!(
            (p.kind, p.value, p.screen),
            (C, 3, 16),
            "一覧の 2 番目は値 3"
        );
        assert_eq!(
            local_press(
                &MenuView {
                    cursor: 15,
                    ..view(16)
                },
                1,
                1,
                0
            )
            .unwrap()
            .value,
            MAP_ITEM_RANDOM_OF_TWO,
            "空き枠"
        );
        let p = local_press(&view(8), keys::Z | keys::SHIFT, keys::Z, 1).unwrap();
        assert_eq!(chara_value_parts(p.value), (1, true, 9));
        let p = local_press(&view(8), keys::X | keys::SHIFT, keys::X, 0).unwrap();
        assert_eq!(chara_value_parts(p.value), (0, false, 0));
        let mut c = view(8);
        c.decided = [1, 0];
        assert_eq!(
            local_press(&c, 1, 1, 0),
            None,
            "決めた席の決定は押下にしない"
        );
        assert_eq!(local_press(&MenuView { sub: 0, ..view(7) }, 1, 1, 0), None);
        assert_eq!(press_kind(CANCEL_BITS), Some(C));
    }

    #[test]
    fn align_press_values_and_when_the_host_may_align() {
        let p = align_press(&view(7)).unwrap();
        assert_eq!((p.kind, p.value, p.screen), (StepKind::Align, 2, 7));
        assert_eq!(align_press(&view(8)), None, "キャラ選択は合わせない");
        let p = align_press(&view(16)).unwrap();
        assert_eq!(
            (p.value, p.screen),
            (3, 16),
            "一覧の 3 番目（添字 2）は値 3"
        );
        let last = MenuView {
            cursor: 15,
            ..view(16)
        };
        assert_eq!(align_press(&last).unwrap().value, MAP_ITEM_RANDOM_OF_TWO);
        assert!(align_press(&view(6)).is_none(), "選択の外");
        let v = view(8);
        assert!(can_align_now(&v, 0));
        assert!(can_align_now(&v, keys::Z), "決定のビットは語から落ちている");
        assert!(!can_align_now(&MenuView { sub: 0, ..v }, 0), "入る演出の間");
        assert!(!can_align_now(&MenuView { trans: 1, ..v }, 0));
        for bit in [keys::UP, keys::DOWN, keys::LEFT, keys::RIGHT, keys::SHIFT] {
            assert!(!can_align_now(&v, bit), "{bit:#x}");
        }
    }

    #[test]
    fn align_plan_writes_for_the_guest_only_and_cancel_never_writes() {
        let al = |screen: u8, value: u8| Step {
            step: 3,
            kind: StepKind::Align,
            value,
            screen,
        };
        let (local, remote) = (0x0050 | keys::SHIFT, 0x00A0);
        let p = align_plan(&view(7), &al(7, 3), Seat::P2, local, remote, true);
        assert_eq!(p.cursor, Some((MENU_CURSOR, 3)));
        assert_eq!(p.words, [0, 0, 0], "書く tick は動かさない");
        let p = align_plan(&view(16), &al(16, 9), Seat::P2, 0, 0, true);
        assert_eq!(p.cursor, Some((MENU_CURSOR, 10)));
        let p = align_plan(&view(16), &al(16, 2), Seat::P2, 0, 0, true);
        assert_eq!(p.cursor, None);
        let p = align_plan(&view(8), &al(8, 0x74), Seat::P2, local, remote, true);
        assert_eq!(
            (p.cursor, p.portrait),
            (None, None),
            "キャラ選択の合わせは書かない"
        );
        let p = align_plan(&view(7), &al(7, 3), Seat::P1, keys::Z, 0x0040, false);
        assert_eq!((p.cursor, p.portrait), (None, None));
        assert_eq!(p.words, normal_words(Seat::P1, keys::Z, 0x0040));
        for screen in [7u8, 8, 16] {
            let cancel = Step {
                step: 3,
                kind: StepKind::Cancel,
                value: 3,
                screen,
            };
            let p = apply_plan(&view(screen), &cancel, Seat::P2, 0, 0);
            assert_eq!((p.cursor, p.portrait), (None, None), "画面 {screen} の取消");
        }
    }

    #[test]
    fn repress_rebuilds_the_value_from_the_current_screen() {
        let old = Press {
            kind: StepKind::Decide,
            value: 3,
            screen: 7,
        };
        assert_eq!(repress(&view(7), old, 0).value, 2, "難易度のカーソルは 2");
        let old = Press {
            kind: StepKind::Decide,
            value: chara_value(1, true, 12),
            screen: 8,
        };
        assert_eq!(
            chara_value_parts(repress(&view(8), old, 1).value),
            (1, true, 9),
            "席と Shift は元のまま、カーソルは今の 9"
        );
        let cancel = Press {
            kind: StepKind::Cancel,
            value: 0,
            screen: 16,
        };
        assert_eq!(repress(&view(16), cancel, 0).value, 3);
        let old7 = Press {
            kind: StepKind::Decide,
            value: 3,
            screen: 7,
        };
        assert_eq!(
            repress(&MenuView { sub: 0, ..view(7) }, old7, 0),
            old7,
            "読まない間は作り直せない（元のまま）"
        );
    }

    #[test]
    fn apply_plans() {
        let n = normal_words(Seat::P2, 0x00A1 | keys::X, 0x0014 | keys::Z);
        assert_eq!(n, [0x0014, 0x00A0, 0x00B4]);
        let p = apply_plan(&view(7), &st(7, D, 3), Seat::P1, 0x0050, 0x0004);
        assert_eq!(p.cursor, Some((MENU_CURSOR, 3)));
        assert_eq!(p.words, [0, 0, keys::Z]);
        let p = apply_plan(&view(7), &st(7, C, 3), Seat::P1, 0x0001, 0);
        assert_eq!((p.cursor, p.words), (None, [0, 0, keys::X]));
        let p = apply_plan(&view(16), &st(16, D, 9), Seat::P1, 0, 0);
        assert_eq!(p.cursor, Some((MENU_CURSOR, 10)), "値 9 は一覧の 10 番目");
        let p = apply_plan(&view(16), &st(16, D, 2), Seat::P1, 0, 0);
        assert_eq!(p.cursor, None, "一覧に無い値は合わせない");
        let p = apply_plan(
            &view(8),
            &st(8, D, chara_value(1, true, 12)),
            Seat::P1,
            0x0040,
            0x0080 | keys::SHIFT,
        );
        assert_eq!(p.cursor, Some((MENU_CHARA_CURSOR + 4, 12)));
        assert_eq!(p.portrait, Some((1, 12)), "立ち絵を追わせる席とカーソル");
        assert_eq!(
            apply_plan(&view(7), &st(7, D, 3), Seat::P1, 0, 0).portrait,
            None,
            "難易度は立ち絵なし"
        );
        assert_eq!(
            apply_plan(&view(16), &st(16, D, 9), Seat::P1, 0, 0).portrait,
            None,
            "マップは立ち絵なし"
        );
        assert_eq!(
            p.words,
            [
                0x0040,
                keys::Z | keys::SHIFT,
                0x0040 | keys::Z | keys::SHIFT
            ]
        );
        let p = apply_plan(
            &view(8),
            &st(8, C, chara_value(0, false, 0)),
            Seat::P2,
            0x0010,
            0x0084,
        );
        assert_eq!(p.cursor, None);
        assert_eq!(p.portrait, None, "取消は立ち絵を追わせない");
        assert_eq!(p.words, [keys::X, 0x0010, 0x0010 | keys::X]);
    }

    fn pc(cursor: u8, moved: bool) -> Option<PeerCursor> {
        Some(PeerCursor {
            screen: 8,
            cursor,
            moved,
        })
    }

    /// 書けない状態のときに相手の位置を取り出さないことも見る。取り出すと`moved`がfalseに戻って音が鳴らなくなる。
    #[test]
    fn peer_sync_writes_the_other_seat_only_when_it_may_move() {
        let v = view(8);
        let s = peer_sync(&v, 0, || pc(12, true)).unwrap();
        assert_eq!(s.cursor, (MENU_CHARA_CURSOR + 4, 12));
        assert_eq!((s.portrait, s.sound), ((1, 12), true));
        let s = peer_sync(&v, 1, || pc(2, false)).unwrap();
        assert_eq!(s.cursor, (MENU_CHARA_CURSOR, 2));
        assert_eq!((s.portrait, s.sound), ((0, 2), false));
        assert_eq!(peer_sync(&v, 0, || pc(9, true)), None, "同じ位置");
        assert_eq!(peer_sync(&v, 0, || None), None);
        assert_eq!(
            peer_sync(&v, 0, || Some(PeerCursor {
                screen: 16,
                cursor: 3,
                moved: true
            })),
            None,
            "相手はキャラ選択の外"
        );
        let mut decided = v;
        decided.decided = [0, 1];
        for (bad, why) in [
            (decided, "相手の席が決めた"),
            (MenuView { sub: 0, ..v }, "入る演出"),
            (MenuView { trans: 1, ..v }, "移る途中"),
            (view(16), "画面 16"),
        ] {
            let mut taken = false;
            let got = peer_sync(&bad, 0, || {
                taken = true;
                pc(12, true)
            });
            assert_eq!((got, taken), (None, false), "{why}");
        }
        let mut mine = v;
        mine.decided = [1, 0];
        assert!(
            peer_sync(&mine, 0, || pc(12, true)).is_some(),
            "自分の席が決めていても書く"
        );
    }

    #[test]
    fn own_cursor_is_sent_only_on_the_chara_screen() {
        assert_eq!(own_cursor(&view(8), 0), (8, 5));
        assert_eq!(own_cursor(&view(8), 1), (8, 9));
        assert_eq!(own_cursor(&view(7), 0), (7, CURSOR_NONE));
        assert_eq!(own_cursor(&view(16), 1), (16, CURSOR_NONE));
        let mut v = view(8);
        v.chara_cursor = [16, 99];
        assert_eq!(own_cursor(&v, 0), (8, CURSOR_NONE), "範囲の外は送らない");
        assert_eq!(peer_word(8, keys::UP | keys::Z), keys::Z);
        assert_eq!(peer_word(7, keys::UP | keys::Z), keys::UP | keys::Z);
        assert_eq!(peer_word(16, 0x0100 | keys::DOWN), 0x0100 | keys::DOWN);
    }
}
