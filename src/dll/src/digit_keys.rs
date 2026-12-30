//! ディレイの変更などに使うキーを「押した瞬間」だけ取り出す。
//! - Ctrl+0〜8: ディレイをその値にする
//! - Ctrl+9: ディレイをauto（`AUTO`）にする
//! - Ctrl+Tab: 同期方式を切り替える（キャラセレクト中だけ）
//! - Ctrl+C: 観戦コードをコピーする（接続している間だけ）
//!
//! キーの状態は`digit_keys_win.rs`が読む。押した後の処理は`NetPlay::digit_tick`。
//!
//! ゲームの操作との重なり:
//! - 上段の数字・Tab・C: 重ならない。ゲームの入力の関数`0x0042B850`はこれらのキーを見ない
//! - テンキー: 移動と重なるので使わない
//! - Ctrl: キャラ選択とマップ選択の「ランダム」（入力ワードの`0x0100`）と重なる。選択画面でCtrl+数字を押すとランダムも動く
#![forbid(unsafe_code)]

use higanr_core::delay_pick::{AUTO, bounds};
use higanr_core::wire::Mode;

// 下の定数は、押されているキーの集合（u16）の中の位置。bit0〜9 = 数字の0〜9、bit10 = Tab、bit11 = AltかWin、bit12 = Ctrl、bit13 = C。
pub const TAB_BIT: u16 = 1 << 10;

pub const MOD_BIT: u16 = 1 << 11;

pub const CTRL_BIT: u16 = 1 << 12;

pub const C_BIT: u16 = 1 << 13;

/// 押した瞬間を取り出すキー（数字・Tab・C）。
pub const KEYS_MASK: u16 = 0x07FF | C_BIT;

pub const ALL_HELD: u16 = KEYS_MASK | MOD_BIT | CTRL_BIT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DigitEdge {
    prev: u16,
}

impl Default for DigitEdge {
    fn default() -> Self {
        Self::new()
    }
}

impl DigitEdge {
    /// 最初は全部のキーが押されていたことにする。起動前から押していたキーを「押した瞬間」に数えないため。
    pub const fn new() -> Self {
        DigitEdge { prev: KEYS_MASK }
    }

    /// 1 tickに1回呼ぶ。`held`は今押されているキー。読んではいけない間は`None`。戻り値は今のtickで押されたキー。
    /// - Ctrlを押していてAltとWinを押していないときだけ返す
    /// - 押し続けているキーは最初の1回だけ返す。`None`の間から押していたキーは返さない
    /// - Ctrlより先に押したキーは後からCtrlを押しても返さない。Altと一緒に押したキーもAltを離しただけでは返さない
    pub fn feed(&mut self, held: Option<u16>) -> u16 {
        match held {
            Some(h) => {
                let h = h & ALL_HELD;
                let keys = h & KEYS_MASK;
                let pressed = keys & !self.prev;
                self.prev = keys;
                if h & CTRL_BIT != 0 && h & MOD_BIT == 0 {
                    pressed
                } else {
                    0
                }
            }
            None => {
                self.prev = KEYS_MASK;
                0
            }
        }
    }
}

/// キーを読んでよいかどうか。花映塚のウィンドウが前面のときだけtrue。
/// `app_active`はゲーム自身が持つ前面のフラグ。これだけを見ていたとき、ほかのアプリで打った数字を拾った疑いがあった（原因は未確認）。
/// そのためWindowsにも前面のウィンドウを聞く。
pub fn may_read(app_active: bool, foreground_is_game: impl FnOnce() -> bool) -> bool {
    app_active && foreground_is_game()
}

pub fn tab_pressed(pressed: u16) -> bool {
    pressed & TAB_BIT != 0
}

/// Ctrl+Cが押されたかどうか。
pub fn copy_pressed(pressed: u16) -> bool {
    pressed & C_BIT != 0
}

/// 押されたキーからディレイの値を選ぶ。0〜8はその値、9は`AUTO`。数字を押していなければ`None`。
/// 同じtickに2つ以上押したら大きい方にする。
pub fn pick(pressed: u16) -> Option<u8> {
    // ディレイの上限（8）の次が`AUTO`（9）なので数字のキーがそのまま値になる。
    debug_assert_eq!(bounds(Mode::Rollback).1 + 1, AUTO);
    (0..=AUTO).rev().find(|&d| pressed & (1 << d) != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const K0: u16 = 1 << 0;
    const K5: u16 = 1 << 5;
    const K8: u16 = 1 << 8;
    const K9: u16 = 1 << 9;
    const C: u16 = CTRL_BIT;

    #[test]
    fn only_the_press_edge_counts_and_the_first_read_makes_none() {
        let mut e = DigitEdge::new();
        assert_eq!(e.feed(Some(K5 | C)), 0, "最初の読みの前から押していた");
        assert_eq!(e.feed(Some(K5 | C)), 0, "押し続け");
        assert_eq!(e.feed(Some(C)), 0);
        assert_eq!(e.feed(Some(K5 | C)), K5, "離して押し直した");
        assert_eq!(e.feed(Some(K5 | K0 | C)), K0, "別のキーを足した");
        assert_eq!(e.feed(Some(K9 | C)), K9, "端のキー");
        assert_eq!(
            e.feed(Some(0xC000 | K8 | C)),
            K8,
            "範囲の外のビットは押下でない"
        );
        for d in 0..10u16 {
            let mut f = DigitEdge::new();
            f.feed(Some(C));
            assert_eq!(f.feed(Some((1 << d) | C)), 1 << d, "数字 {d}");
        }
    }

    #[test]
    fn a_digit_or_tab_counts_only_when_ctrl_is_down_at_the_moment_it_is_pressed() {
        let mut e = DigitEdge::new();
        e.feed(Some(0));
        assert_eq!(e.feed(Some(K5)), 0, "Ctrl 無しの数字");
        assert_eq!(
            e.feed(Some(K5 | C)),
            0,
            "Ctrl を後から押しても、押したままの数字は取らない"
        );
        assert_eq!(e.feed(Some(C)), 0);
        assert_eq!(e.feed(Some(K5 | C)), K5, "Ctrl を押したまま押し直した");
        assert_eq!(e.feed(Some(0)), 0);
        assert_eq!(e.feed(Some(TAB_BIT)), 0, "Ctrl 無しの Tab");
        assert_eq!(e.feed(Some(TAB_BIT | C)), 0, "Ctrl を後から押した Tab");
        assert_eq!(e.feed(Some(0)), 0);
        assert_eq!(e.feed(Some(TAB_BIT | C)), TAB_BIT, "Ctrl+Tab");
        assert_eq!(e.feed(Some(TAB_BIT | C)), 0, "押し続け");
        assert_eq!(e.feed(Some(C)), 0, "Ctrl の印そのものは押下でない");
        assert_eq!(e.feed(Some(C | K9 | TAB_BIT)), K9 | TAB_BIT);
        assert!(tab_pressed(TAB_BIT) && !tab_pressed(K5 | K9));
    }

    #[test]
    fn alt_and_win_stop_both_digits_and_tab() {
        let mut e = DigitEdge::new();
        e.feed(Some(0));
        assert_eq!(e.feed(Some(TAB_BIT | C | MOD_BIT)), 0, "Ctrl+Alt+Tab");
        assert_eq!(e.feed(Some(TAB_BIT | C)), 0, "Alt を離した瞬間の誤爆");
        assert_eq!(e.feed(Some(0)), 0);
        assert_eq!(e.feed(Some(K5 | C | MOD_BIT)), 0, "Ctrl+Alt+数字");
        assert_eq!(e.feed(Some(K5 | C)), 0, "Alt を離した瞬間の誤爆");
        assert_eq!(e.feed(Some(0)), 0);
        assert_eq!(e.feed(Some(TAB_BIT | C)), TAB_BIT, "離して押し直せば効く");
        assert_eq!(e.feed(Some(0)), 0);
        assert_eq!(
            e.feed(Some(TAB_BIT | K5 | C | MOD_BIT)),
            0,
            "Alt か Win があれば数字も Tab も取らない"
        );
        assert_eq!(e.feed(Some(MOD_BIT)), 0, "修飾キーの印そのものは押下でない");
    }

    #[test]
    fn a_gap_in_reading_suppresses_the_held_keys_until_they_are_released() {
        let mut e = DigitEdge::new();
        e.feed(Some(0));
        assert_eq!(e.feed(None), 0);
        assert_eq!(e.feed(Some(K5 | C)), 0, "読めない間から押していたキー");
        assert_eq!(e.feed(Some(K5 | C)), 0);
        assert_eq!(e.feed(Some(C)), 0);
        assert_eq!(e.feed(Some(K5 | C)), K5, "離して押せば効く");
        assert_eq!(e.feed(None), 0);
        assert_eq!(e.feed(Some(C)), 0);
        assert_eq!(e.feed(Some(K0 | C)), K0);
        assert_eq!(e.feed(None), 0);
        assert_eq!(e.feed(Some(TAB_BIT | C)), 0);
        assert_eq!(e.feed(Some(C)), 0);
        assert_eq!(e.feed(Some(TAB_BIT | C)), TAB_BIT);
    }

    #[test]
    fn ctrl_c_counts_once_per_press_and_only_with_ctrl_down_at_that_moment() {
        let mut e = DigitEdge::new();
        e.feed(Some(0));
        assert_eq!(e.feed(Some(C_BIT)), 0, "Ctrl 無しの C");
        assert_eq!(
            e.feed(Some(C_BIT | C)),
            0,
            "Ctrl を後から押しても、押したままの C は取らない"
        );
        assert_eq!(e.feed(Some(0)), 0);
        let p = e.feed(Some(C_BIT | C));
        assert_eq!(p, C_BIT);
        assert!(copy_pressed(p));
        for _ in 0..10 {
            assert_eq!(e.feed(Some(C_BIT | C)), 0, "押しっぱなしで繰り返さない");
        }
        assert_eq!(e.feed(Some(C)), 0, "C だけを離した");
        assert_eq!(
            e.feed(Some(C_BIT | C | MOD_BIT)),
            0,
            "Ctrl+Alt+C は取らない"
        );
        assert_eq!(e.feed(Some(C_BIT | C)), 0, "Alt を離した瞬間の誤爆");
        assert_eq!(e.feed(None), 0);
        assert_eq!(e.feed(Some(C_BIT | C)), 0, "読めない間から押していた");
        assert_eq!(e.feed(Some(C)), 0);
        assert_eq!(e.feed(Some(C_BIT | C)), C_BIT, "離して押せば効く");
        // 数字と一緒でも遅れの量の選択はCに影響されない。Cは遅れの量にもTabにもならない。
        let mut e = DigitEdge::new();
        e.feed(Some(C));
        let p = e.feed(Some(C | C_BIT | K5));
        assert_eq!((pick(p), copy_pressed(p)), (Some(5), true));
        assert_eq!(pick(C_BIT), None);
        assert!(!tab_pressed(C_BIT) && !copy_pressed(K5 | TAB_BIT));
    }

    #[test]
    fn reading_needs_both_the_flag_and_the_game_window_in_front() {
        use std::cell::Cell;
        let asked = Cell::new(0);
        let ask = |v: bool| {
            asked.set(asked.get() + 1);
            v
        };
        assert!(
            !may_read(true, || ask(false)),
            "前面が別のアプリなのに読んだ"
        );
        assert!(may_read(true, || ask(true)), "旗も前面も満たすのに読まない");
        assert_eq!(asked.get(), 2);
        assert!(!may_read(false, || ask(true)), "旗が 0 なのに読んだ");
        assert_eq!(asked.get(), 2, "旗が 0 なのに前面を問い合わせた");
    }

    #[test]
    fn digits_zero_to_eight_are_values_and_nine_is_auto() {
        for d in 0..=8u8 {
            assert_eq!(pick(1 << d), Some(d));
        }
        assert_eq!(pick(K9), Some(AUTO));
        assert_eq!(AUTO, 9);
        assert_eq!(pick(K0 | K5), Some(5), "大きい方が後勝ち");
        assert_eq!(pick(K5 | K9), Some(AUTO));
        assert_eq!(pick(0), None);
        assert_eq!(pick(0xFC00), None, "範囲の外のビット");
    }
}
