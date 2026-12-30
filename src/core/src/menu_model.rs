//! 人間 対 人間のMatchの選択画面で決定とキャンセルを押すと画面がどう移るかのモデル。
//! 対象は難易度（7）・キャラ（8）・マップ（16）の3画面。押下を送るSTEP / STEP_REQの`value`の形もここで決める。
//!
//! 使う所:
//! - `selection.rs`: ゲームに渡した押下の列から今の画面を追う
//! - DLL: 押下を`value`に詰める。届いた押下で選択が終わるかどうかを調べる
//! - peer_sim（検査用の偽の対戦相手）: ゲームがないのでこのモデルで画面を追う
//!
//! 画面を移る押下はホストが順番を決め、両者のゲームに同じ順で入力する（`selection.rs`）。そのため両者の画面とサイドごとの決定はこのモデルのとおりに動く。
//!
//! モデルにないもの:
//! - カーソルの移動: 表示だけに関わる。MENUの入力ワードで動かし、キャラ選択の相手のカーソルだけはMENUが運ぶ位置を書く
//! - 画面に入るときの演出: 押下の後8〜9 tickは次の押下を読まない。DLLはゲームのメモリの`+0x28`で見る（`reads_presses`）

use crate::input_model::keys;
use crate::wire::{Step, StepKind};

/// 画面の番号（`[[0x4AC8C0]+0x1B228]`）。6 = Matchの種類、7 = 難易度、8 = キャラ、16 = マップ。
pub const SCREEN_MODE: u8 = 6;
pub const SCREEN_DIFFICULTY: u8 = 7;
pub const SCREEN_CHARA: u8 = 8;
pub const SCREEN_MAP: u8 = 16;

/// 決定のビット。ゲームは押した瞬間の入力ワードのZとEnterを見る（`+0x06 & 0x1001`）。
/// 相手へ送る入力ワードには`MATCH_SEND_MASK`を掛けるのでネットワークではZだけが残る。
pub const DECIDE_BITS: u16 = 0x1001;
/// キャンセルのビット（`+0x06 & 0x000A`。XとEsc）。
pub const CANCEL_BITS: u16 = 0x000A;
/// 画面を移る押下のビット。MENUの入力ワードからは除き、押下はSTEPでだけ渡す。
pub const TRANSITION_BITS: u16 = DECIDE_BITS | CANCEL_BITS;
/// 押下をゲームに渡すtickに、押したサイドの入力ワードから除くビット（方向・Shift・Ctrl）。
/// ゲームは同じtickの中でカーソルの移動・「ランダム」・Shiftを決定より先に処理する。残しておくと合わせたカーソルが決定の前に動く。
/// キャラの色を選ぶShiftは`value`で運び、除いた後に付け直す。
pub const APPLY_CLEAR_BITS: u16 = 0x00F0 | 0x0004 | 0x0100;

/// キャラ選択のカーソルの位置（0〜15）→ キャラの番号。ゲームの表`0x4A1E2C`と同じ並び。
pub const CHARA_BY_CURSOR: [u8; 16] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x0E, 0x0F, 0x07, 0x08, 0x0A, 0x0B, 0x09, 0x0C, 0x0D,
];
/// マップの一覧の最後の2項目。14 = 2人のキャラのどちらかのマップをランダムに選ぶ、15 = 解放済みのマップからランダムに選ぶ。
/// 決定するとゲームは14なら−1、15なら−2をマップの番号に書く（`0x004264D0` / `0x004264DE`）。
pub const MAP_ITEM_RANDOM_OF_TWO: u8 = 14;
pub const MAP_ITEM_RANDOM_ANY: u8 = 15;
/// マップの一覧の空き（`0x00426639`）。ゲームは出せる項目を前から詰めて残りをこの値で埋める。
pub const MAP_LIST_EMPTY: u8 = 0xFF;

/// 一覧の値（0〜15）をSELECTで送るマップの値にする。14は−1（0xFF）、15は−2（0xFE）、ほかはそのまま。
pub fn map_select_byte(item: u8) -> u8 {
    match item {
        MAP_ITEM_RANDOM_OF_TWO => (-1i8) as u8,
        MAP_ITEM_RANDOM_ANY => (-2i8) as u8,
        v => v,
    }
}

/// ゲストのカーソルをホストに合わせる押下（`StepKind::Align`）を使う画面かどうか。
/// - 難易度: 使う。`value`はカーソルの位置0〜3
/// - マップ: 使う。`value`はカーソルが指す一覧の値0〜15。同じマップでも一覧の中の位置は解放状況によって両者で違うので位置は送らない
/// - キャラ: 使わない。相手のカーソルはMENUが運ぶ位置を毎tick書く（`selection::PeerCursor`）
///
/// キャラ選択の相手のカーソルを入力ワードで動かすと別のキャラへずれる。未解放のキャラを飛ばす処理（`0x0042304D`）と「ランダム」の乱数が両者で違うため。
pub fn uses_align(screen: u8) -> bool {
    screen == SCREEN_DIFFICULTY || screen == SCREEN_MAP
}

/// キャラ選択で自分のゲームの相手のサイドに入れる入力ワード。相手のカーソルは位置で書くのでカーソルを動かすビットを除く。
/// - 上下とCtrl（「ランダム」）: いつも除く。上下はShiftを離した後もリピートで動きうるのでShiftを押している間も除く
/// - 左右: Shiftを押している間だけ残す。その間の左右は初期ライフの増減になり、カーソルは動かない（`0x00428C63`〜）
///
/// 方向でカーソルを動かすのはゲームの`0x0042474A`。
pub fn peer_chara_word(word: u16) -> u16 {
    let keep = if word & keys::SHIFT != 0 {
        keys::LEFT | keys::RIGHT
    } else {
        0
    };
    word & !(keys::UP | keys::DOWN | KEY_CTRL | ((keys::LEFT | keys::RIGHT) & !keep))
}

/// キャラ選択の押下の`value`を作る。
/// - bit0: 押したサイド（0 = 1P、1 = 2P）
/// - bit1: Shiftを押しているかどうか（色違い）
/// - bit2〜5: カーソルの位置。キャンセルでは使わない
pub fn chara_value(seat: usize, shift: bool, cursor: u8) -> u8 {
    (seat as u8 & 1) | (u8::from(shift) << 1) | ((cursor & 0x0F) << 2)
}

/// `chara_value`の逆。（サイド, Shift, カーソルの位置）を返す。
pub fn chara_value_parts(v: u8) -> (usize, bool, u8) {
    (usize::from(v & 1), v & 2 != 0, (v >> 2) & 0x0F)
}

/// 押した瞬間の入力ワードから、画面を移る押下の種類を返す。決定とキャンセルを同時に押したらゲームと同じく決定にする。
pub fn press_kind(pressed: u16) -> Option<StepKind> {
    if pressed & DECIDE_BITS != 0 {
        Some(StepKind::Decide)
    } else if pressed & CANCEL_BITS != 0 {
        Some(StepKind::Cancel)
    } else {
        None
    }
}

/// 押下で選択の画面がどうなるか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// 選択の画面に残る。
    Stay,
    /// 難易度の画面でキャンセルして、選択の外（画面6）へ出た。
    LeftToMode,
    /// マップを決定して選択が終わった。
    MapDecided,
}

/// 押下をモデルに適用できなかった理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mismatch {
    /// 押下の画面（`Step::screen`）がモデルの画面と違う。
    Screen { model: u8, step: u8 },
    /// 決定済みのサイドがもう一度決定した。ゲームはこの押下を無視する。ホストは押下にしないので届かない。
    AlreadyDecided { seat: usize },
    /// 選択の3画面の外にいる。またはその画面では使わない種類の押下。
    Outside,
}

/// 決定したキャラと色（0 = 通常、1 = 色違い）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Decided {
    pub chara: u8,
    pub color: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Model {
    screen: u8,
    /// サイドごとの決定した値。`None`は選択中。ゲームのフラグは1Pが`+0x18`、2Pが`+0x1C`。
    decided: [Option<Decided>; 2],
    /// 決定した難易度（0〜3）。
    difficulty: Option<u8>,
    /// 決定したマップの一覧の値（0〜15）。
    map_item: Option<u8>,
}

impl Model {
    /// `screen`の画面に入った状態で始める。最初の選択は難易度（7）から始まる。マッチから戻ったときはゲームが押下なしでキャラ選択（8）まで進む。
    pub fn new(screen: u8) -> Self {
        Model {
            screen,
            decided: [None; 2],
            difficulty: None,
            map_item: None,
        }
    }

    pub fn screen(&self) -> u8 {
        self.screen
    }

    pub fn decided(&self, seat: usize) -> Option<Decided> {
        self.decided.get(seat).copied().flatten()
    }

    pub fn difficulty(&self) -> Option<u8> {
        self.difficulty
    }

    pub fn map_item(&self) -> Option<u8> {
        self.map_item
    }

    fn go(&mut self, screen: u8) {
        self.screen = screen;
        if screen == SCREEN_CHARA {
            // キャラ選択に入るとゲームは両サイドの決定のフラグを0にする（`0x0042921A` / `0x0042921D`）。
            self.decided = [None; 2];
        }
    }

    /// 押下を1つ適用する。`st.screen`がモデルの画面と違えば何も変えずに断る。0なら画面を比べない。
    pub fn apply(&mut self, st: &Step) -> Result<Outcome, Mismatch> {
        if st.screen != 0 && st.screen != self.screen {
            return Err(Mismatch::Screen {
                model: self.screen,
                step: st.screen,
            });
        }
        match (self.screen, st.kind) {
            // カーソルを合わせる押下。モデルはカーソルを持たないので何も変わらない。
            (s, StepKind::Align) if is_selection_screen(u32::from(s)) => Ok(Outcome::Stay),
            // 同期方式の切替。替わるのはネットワークの側だけ。ゲームの画面は動かない。
            // 使えるのはキャラ選択だけ。ほかの画面では断る。
            (SCREEN_CHARA, StepKind::Format) => Ok(Outcome::Stay),
            (SCREEN_DIFFICULTY, StepKind::Decide) => {
                // 7 → 8（`0x0042A500` / `0x0042A51C`）。
                self.difficulty = Some(st.value & 3);
                self.go(SCREEN_CHARA);
                Ok(Outcome::Stay)
            }
            (SCREEN_DIFFICULTY, StepKind::Cancel) => {
                // 7 → 6（`0x0042A60D`〜）。
                self.go(SCREEN_MODE);
                Ok(Outcome::LeftToMode)
            }
            (SCREEN_CHARA, StepKind::Decide) => {
                let (seat, shift, cursor) = chara_value_parts(st.value);
                let other = 1 - seat;
                if self.decided[seat].is_some() {
                    return Err(Mismatch::AlreadyDecided { seat });
                }
                let chara = CHARA_BY_CURSOR[usize::from(cursor)];
                // 色はShiftで決まる。相手が先に同じキャラで決定していれば相手と違う色になる（`0x00428DE0`〜`0x00428E03`、`0x00428E91`〜`0x00428EB6`）。
                let color = match self.decided[other] {
                    Some(o) if o.chara == chara => 1 - o.color,
                    _ => u8::from(shift),
                };
                self.decided[seat] = Some(Decided { chara, color });
                if self.decided[other].is_some() {
                    // 両サイドが決定したtickにマップの画面へ移る（`0x00428EBB`〜`0x00428F03`）。
                    self.go(SCREEN_MAP);
                }
                Ok(Outcome::Stay)
            }
            (SCREEN_CHARA, StepKind::Cancel) => {
                let (seat, _, _) = chara_value_parts(st.value);
                if self.decided[seat].is_some() {
                    // 決定済みのサイドでキャンセルを押すと決定を取り消す（`0x00428F60`〜 / `0x00428FD1`〜）。
                    self.decided[seat] = None;
                } else {
                    // 選択中のサイドでキャンセルを押すと1Pでも2Pでも難易度の画面へ戻る（`0x00428F54`）。
                    self.go(SCREEN_DIFFICULTY);
                }
                Ok(Outcome::Stay)
            }
            (SCREEN_MAP, StepKind::Decide) => {
                self.map_item = Some(st.value & 0x0F);
                Ok(Outcome::MapDecided)
            }
            (SCREEN_MAP, StepKind::Cancel) => {
                // 16 → 8（`0x00426518` / `0x00426541`）。キャラ選択に入り直すので両サイドとも選択中に戻る。
                self.go(SCREEN_CHARA);
                Ok(Outcome::Stay)
            }
            _ => Err(Mismatch::Outside),
        }
    }
}

/// 押下で選択の画面から出るかどうかを画面と種類だけから求める。DLLが次のMENUを作る前に選択を終えるかどうかを決めるのに使う。
pub fn outcome_of(screen: u8, kind: StepKind) -> Outcome {
    match (screen, kind) {
        (SCREEN_DIFFICULTY, StepKind::Cancel) => Outcome::LeftToMode,
        (SCREEN_MAP, StepKind::Decide) => Outcome::MapDecided,
        _ => Outcome::Stay,
    }
}

pub fn is_selection_screen(screen: u32) -> bool {
    screen == u32::from(SCREEN_DIFFICULTY)
        || screen == u32::from(SCREEN_CHARA)
        || screen == u32::from(SCREEN_MAP)
}

/// 人間 対 人間のMatchの選択の画面かどうか。`select_kind`はゲームの`[0x4A7EA4]`の値（0 = 人間 対 人間）。
pub fn is_human_selection(screen: u32, select_kind: u32) -> bool {
    select_kind == 0 && is_selection_screen(screen)
}

/// 画面が押下を読む状態かどうか。`sub`は`[M+0x28]`、`trans`は`[M+0x1B238]`（M = MainMenu）。
/// `sub`は画面に入る演出が終わると1になる。`trans`は画面の切り替え中だけ0以外になる。
/// 画面の種類は見ない。人間 対 人間の選択の外でも使う。
pub fn reads_presses(sub: u32, trans: u32) -> bool {
    sub == 1 && trans == 0
}

/// 選択の画面の「ランダム」のキー（Ctrl）。押している間、ゲームは毎フレーム乱数でカーソルを動かす。パッドのスキップのボタンも同じビット。
/// 処理の場所と読む入力: キャラ選択の1P `0x00428B48`（`[0]+0x00`）・2P `0x00428CC6`（`[1]`）、マップ`0x0042638B`（`[2]` = 1Pと2Pの合成）。
pub const KEY_CTRL: u16 = keys::CTRL;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_model::MATCH_SEND_MASK;

    const D: StepKind = StepKind::Decide;
    const C: StepKind = StepKind::Cancel;

    #[test]
    fn the_network_word_mask_keeps_ctrl_and_drops_r_and_the_other_high_bits() {
        assert_ne!(
            MATCH_SEND_MASK & KEY_CTRL,
            0,
            "ネットワークの語は Ctrl を送る（ランダム）"
        );
        assert_eq!(
            MATCH_SEND_MASK, 0x01FF,
            "Enter など Ctrl 以外の上位ビットは送らない"
        );
        assert_eq!(MATCH_SEND_MASK & 0x4000, 0, "R は送らない");
        assert_eq!(MATCH_SEND_MASK & TRANSITION_BITS, TRANSITION_BITS & 0x00FF);
    }

    fn st(screen: u8, kind: StepKind, value: u8) -> Step {
        Step {
            step: 0,
            kind,
            value,
            screen,
        }
    }

    #[test]
    fn follows_the_screen_table() {
        let mut m = Model::new(SCREEN_DIFFICULTY);
        assert_eq!(m.apply(&st(7, D, 3)), Ok(Outcome::Stay));
        assert_eq!((m.screen(), m.difficulty()), (8, Some(3)));
        assert_eq!(
            m.apply(&st(8, D, chara_value(0, false, 2))),
            Ok(Outcome::Stay)
        );
        assert_eq!(
            m.apply(&st(8, C, chara_value(0, false, 0))),
            Ok(Outcome::Stay)
        );
        assert_eq!((m.screen(), m.decided(0)), (8, None));
        m.apply(&st(8, D, chara_value(0, true, 7))).unwrap();
        assert_eq!(m.screen(), 8, "片方だけでは 16 へ行かない");
        m.apply(&st(8, D, chara_value(1, false, 9))).unwrap();
        assert_eq!(m.screen(), 16);
        assert_eq!(
            m.decided(0),
            Some(Decided {
                chara: 0x0E,
                color: 1
            })
        );
        assert_eq!(m.decided(1).map(|d| d.chara), Some(0x07));
        assert_eq!(m.apply(&st(16, C, 0)), Ok(Outcome::Stay));
        assert_eq!((m.screen(), m.decided(0), m.decided(1)), (8, None, None));
        m.apply(&st(8, C, chara_value(1, false, 0))).unwrap();
        assert_eq!(m.screen(), 7);
        assert_eq!(m.apply(&st(7, C, 1)), Ok(Outcome::LeftToMode));
        assert_eq!(m.screen(), SCREEN_MODE);
        assert_eq!(m.apply(&st(0, D, 0)), Err(Mismatch::Outside));
        let mut m = Model::new(SCREEN_MAP);
        assert_eq!(m.apply(&st(16, D, 15)), Ok(Outcome::MapDecided));
        assert_eq!(m.map_item(), Some(15));
    }

    #[test]
    fn same_chara_takes_the_other_color() {
        let mut m = Model::new(SCREEN_CHARA);
        m.apply(&st(8, D, chara_value(1, false, 4))).unwrap();
        m.apply(&st(8, D, chara_value(0, false, 4))).unwrap();
        assert_eq!(m.decided(1).map(|d| d.color), Some(0));
        assert_eq!(m.decided(0).map(|d| d.color), Some(1), "同じキャラ");
        let mut m = Model::new(SCREEN_CHARA);
        m.apply(&st(8, D, chara_value(1, true, 4))).unwrap();
        m.apply(&st(8, D, chara_value(0, true, 4))).unwrap();
        assert_eq!(m.decided(0).map(|d| d.color), Some(0), "1 − 1");
        let mut m = Model::new(SCREEN_CHARA);
        m.apply(&st(8, D, chara_value(1, true, 4))).unwrap();
        m.apply(&st(8, D, chara_value(0, true, 5))).unwrap();
        assert_eq!(m.decided(0).map(|d| d.color), Some(1), "違うキャラは Shift");
    }

    #[test]
    fn align_changes_nothing_in_the_model() {
        let al = |screen: u8, value: u8| Step {
            step: 0,
            kind: StepKind::Align,
            value,
            screen,
        };
        for screen in [SCREEN_DIFFICULTY, SCREEN_CHARA, SCREEN_MAP] {
            let mut m = Model::new(screen);
            let before = m;
            assert_eq!(m.apply(&al(screen, 0x64)), Ok(Outcome::Stay));
            assert_eq!(m, before, "画面 {screen}");
        }
        let mut m = Model::new(SCREEN_MODE);
        assert_eq!(m.apply(&al(0, 0)), Err(Mismatch::Outside));
        let mut m = Model::new(SCREEN_CHARA);
        assert_eq!(
            m.apply(&al(SCREEN_MAP, 14)),
            Err(Mismatch::Screen { model: 8, step: 16 })
        );
        assert_eq!(outcome_of(SCREEN_MAP, StepKind::Align), Outcome::Stay);
        assert!(uses_align(SCREEN_DIFFICULTY) && uses_align(SCREEN_MAP));
        assert!(!uses_align(SCREEN_CHARA) && !uses_align(SCREEN_MODE) && !uses_align(0));
    }

    /// 相手のカーソルは位置で書くので方向とCtrlが残ると書いた位置からずれる。Shiftを押しながらの左右まで除くと相手の初期ライフの表示が動かない。
    #[test]
    fn peer_chara_word_keeps_only_buttons_and_shift_left_right() {
        use crate::input_model::keys::{DOWN, LEFT, RIGHT, SHIFT, UP, X, Z};
        assert_eq!(peer_chara_word(UP | DOWN | LEFT | RIGHT | KEY_CTRL), 0);
        assert_eq!(peer_chara_word(Z | X | LEFT | KEY_CTRL), Z | X);
        assert_eq!(
            peer_chara_word(SHIFT | LEFT | UP | DOWN | KEY_CTRL),
            SHIFT | LEFT
        );
        assert_eq!(peer_chara_word(SHIFT | RIGHT | UP), SHIFT | RIGHT);
        assert_eq!(peer_chara_word(SHIFT | DOWN), SHIFT);
        for w in 0u16..=0xFFFF {
            let out = peer_chara_word(w);
            assert_eq!(out & !w, 0, "{w:#06x}: 無いビットを足した");
            assert_eq!(out & (UP | DOWN | KEY_CTRL), 0, "{w:#06x}");
            let lr = if w & SHIFT != 0 {
                w & (LEFT | RIGHT)
            } else {
                0
            };
            assert_eq!(out & (LEFT | RIGHT), lr, "{w:#06x}");
            assert_eq!(
                out & !(UP | DOWN | LEFT | RIGHT | KEY_CTRL),
                w & !(UP | DOWN | LEFT | RIGHT | KEY_CTRL),
                "{w:#06x}: ほかのビット"
            );
        }
    }

    #[test]
    fn refuses_mismatched_screens() {
        let mut m = Model::new(SCREEN_CHARA);
        assert_eq!(
            m.apply(&st(7, D, 0)),
            Err(Mismatch::Screen { model: 8, step: 7 })
        );
        assert_eq!(m.screen(), 8);
        m.apply(&st(0, D, chara_value(0, false, 1))).unwrap();
        assert_eq!(
            m.apply(&st(8, D, chara_value(0, false, 1))),
            Err(Mismatch::AlreadyDecided { seat: 0 })
        );
    }

    #[test]
    fn values_and_kinds() {
        for seat in 0..2 {
            for shift in [false, true] {
                for cursor in 0..16 {
                    let v = chara_value(seat, shift, cursor);
                    assert_eq!(chara_value_parts(v), (seat, shift, cursor));
                }
            }
        }
        assert_eq!(chara_value(1, true, 15), 0x3F);
        assert_eq!(map_select_byte(14), 0xFF);
        assert_eq!(map_select_byte(15), 0xFE);
        assert_eq!(map_select_byte(9), 9);
        assert_eq!(press_kind(0x0001 | 0x0002), Some(D));
        assert_eq!(press_kind(0x1000), Some(D));
        assert_eq!(press_kind(0x0008), Some(C));
        assert_eq!(press_kind(0x0004 | 0x00F0), None);
        assert_eq!(outcome_of(7, C), Outcome::LeftToMode);
        assert_eq!(outcome_of(16, D), Outcome::MapDecided);
        assert_eq!(outcome_of(16, C), Outcome::Stay);
        assert_eq!(outcome_of(8, C), Outcome::Stay);
        assert_eq!(outcome_of(7, D), Outcome::Stay);
        assert!(is_selection_screen(16) && !is_selection_screen(6) && !is_selection_screen(1));
        let mut seen = [false; 16];
        for c in CHARA_BY_CURSOR {
            seen[usize::from(c)] = true;
        }
        assert!(seen.iter().all(|&s| s));
    }

    #[test]
    fn reads_presses_needs_substate_one_and_no_transition() {
        assert!(reads_presses(1, 0));
        assert!(!reads_presses(0, 0), "入る演出の間（sub が 0）");
        assert!(!reads_presses(2, 0));
        assert!(!reads_presses(1, 1), "trans が 0 でない");
    }
}
