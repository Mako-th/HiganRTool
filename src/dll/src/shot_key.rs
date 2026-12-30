//! ネット対戦の間もP・Homeで自分のPCだけにゲーム自身のスクリーンショットを撮らせる。
//! ここは「押した瞬間」を取り出して画面の差し替え（Present）まで覚えておく所。キーとゲームのメモリは`shot_key_win.rs`が触る。
//!
//! そのままでは撮れない理由:
//! - ゲームはPresentのラッパの中で合成の入力（`[2]+0x06`）の`0x0800`を見て撮る
//! - ツールが入力を占有しているtickは自分の入力にも相手へ送るのと同じマスク（`MATCH_SEND_MASK`）をかける。相手のPCで撮らせないよう`0x0800`は落としてある
//!
//! そこでラッパを呼ぶ間だけ`0x0800`を立て、戻ったら落とす。相手へ送る入力ワード・リプレイ・CHECK・観戦には影響しない。
//!
//! 1回の押下で1枚にするための決まり:
//! - PとHomeは1つのキーとして扱う。ゲームも同じビットに割り当てている
//! - ツールが入力を占有していないtick（`Action::Local`）では取らない。ゲーム自身がPを読むので2枚になる
//! - 取った押下は次のPresentまで残す。フレームスキップで描画が飛んでも失われない
//! - キーを読めない間（別のアプリが前面・文字の入力中）から押していたキーは離して押し直すまで取らない

#![forbid(unsafe_code)]

use crate::th09_addr::SHOT_BIT;

// `to_bits`の中の位置。
const PREV_BIT: u32 = 1;
const PENDING_BIT: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShotKeys {
    /// 前のtickにPかHomeが押されていたかどうか。読めなかったtickは押されていたとみなす。
    prev: bool,
    /// 取った押下がまだPresentのラッパに届いていないかどうか。
    pending: bool,
}

impl Default for ShotKeys {
    fn default() -> Self {
        Self::new()
    }
}

impl ShotKeys {
    /// `prev`をtrueで始める。最初に読む前から押していたキーを押下とみなさないため。
    pub const fn new() -> Self {
        ShotKeys {
            prev: true,
            pending: false,
        }
    }

    /// アトミック変数に保存した2ビットから戻す。
    pub const fn from_bits(b: u32) -> Self {
        ShotKeys {
            prev: b & PREV_BIT != 0,
            pending: b & PENDING_BIT != 0,
        }
    }

    pub const fn to_bits(self) -> u32 {
        (self.prev as u32 * PREV_BIT) | (self.pending as u32 * PENDING_BIT)
    }

    pub const fn pending(self) -> bool {
        self.pending
    }

    /// 1 tickに1回呼ぶ。
    /// `down`: PかHomeが今押されているかどうか（読んではいけない間は`None`） / `held`: このtickでツールが入力を占有しているかどうか
    /// 占有していないtickでは残していた押下も捨てる。ゲーム自身がキーを読み始めるので遅れて1枚撮らないようにする。
    pub fn tick(&mut self, down: Option<bool>, held: bool) {
        let edge = match down {
            Some(d) => {
                let e = d && !self.prev;
                self.prev = d;
                e
            }
            None => {
                self.prev = true;
                false
            }
        };
        if !held {
            self.pending = false;
        } else if edge {
            self.pending = true;
        }
    }

    /// Presentのラッパを呼ぶ直前に1回呼ぶ。戻り値: 残していた押下があったかどうか。あれば消す。
    pub fn take(&mut self) -> bool {
        core::mem::take(&mut self.pending)
    }
}

/// `SHOT_BIT`を立てたワード。もう立っていれば`None`。ゲームがそのまま撮るので書かず、後で落としもしない。
pub fn raise(word: u16) -> Option<u16> {
    (word & SHOT_BIT == 0).then_some(word | SHOT_BIT)
}

/// `SHOT_BIT`だけを落としたワード。ラッパの間に変わったほかのビットを元に戻さないよう今の値から落とす。
pub fn lower(word: u16) -> u16 {
    word & !SHOT_BIT
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 読めるtick（入力を占有している）で押下の列を渡して、各tickの後に押下が持ち越されているかを返す。
    fn run(seq: &[bool]) -> Vec<bool> {
        let mut s = ShotKeys::new();
        seq.iter()
            .map(|&d| {
                s.tick(Some(d), true);
                s.pending()
            })
            .collect()
    }

    #[test]
    fn only_the_press_edge_counts_and_a_key_held_since_the_start_does_not() {
        // 最初の読みで押されていたキーは押下でない。離して押し直したtickで1回。押し続けは新しい押下を作らない。
        assert_eq!(
            run(&[true, true, false, true, true]),
            [false, false, false, true, true],
            "持ち越しは Present まで残る（消すのは take）"
        );
        let mut s = ShotKeys::new();
        s.tick(Some(false), true);
        s.tick(Some(true), true);
        assert!(s.take(), "押した瞬間");
        s.tick(Some(true), true);
        assert!(!s.take(), "押し続けで毎フレーム撮った");
        s.tick(Some(false), true);
        s.tick(Some(true), true);
        assert!(s.take(), "離して押し直した");
    }

    #[test]
    fn one_press_makes_one_shot_even_if_present_is_skipped_for_several_ticks() {
        let mut s = ShotKeys::new();
        s.tick(Some(false), true);
        s.tick(Some(true), true);
        for _ in 0..5 {
            s.tick(Some(true), true);
            assert!(s.pending(), "Present が飛んだ間に押下が失われた");
        }
        assert!(s.take(), "最初の Present で 1 枚");
        assert!(!s.take(), "同じ押下で 2 枚目");
        s.tick(Some(true), true);
        assert!(!s.take(), "押し続けのまま次のフレームでも撮った");
    }

    #[test]
    fn nothing_is_made_or_kept_on_a_tick_the_tool_does_not_hold() {
        // 占有していないtickの押下は取らない。押したまま占有するtickになっても取らない。
        let mut s = ShotKeys::new();
        s.tick(Some(false), false);
        s.tick(Some(true), false);
        assert!(
            !s.pending(),
            "握っていない tick で押下を取った（二重に撮る）"
        );
        s.tick(Some(true), true);
        assert!(
            !s.pending(),
            "握っていない間から押していたキーを押下と取った"
        );
        s.tick(Some(false), true);
        s.tick(Some(true), true);
        assert!(s.pending());
        // 持ち越した押下は占有していないtickが来たら捨てる（遅れて1枚撮らない）。
        s.tick(Some(true), false);
        assert!(!s.take(), "握っていない tick の後に持ち越しが残った");
    }

    #[test]
    fn a_gap_in_reading_suppresses_held_keys_until_they_are_released() {
        let mut s = ShotKeys::new();
        s.tick(Some(false), true);
        s.tick(None, true);
        s.tick(Some(true), true);
        assert!(!s.pending(), "読めない間から押していたキーを押下と取った");
        s.tick(Some(false), true);
        s.tick(Some(true), true);
        assert!(s.pending(), "離して押せば取る");
        // 読めないtickは持ち越しを消さない（前面を離れても押した分の1枚は残る）。
        s.tick(None, true);
        assert!(s.pending());
        assert!(s.take());
    }

    #[test]
    fn bits_round_trip() {
        for prev in [false, true] {
            for pending in [false, true] {
                let s = ShotKeys { prev, pending };
                assert_eq!(ShotKeys::from_bits(s.to_bits()), s);
            }
        }
        assert_eq!(
            ShotKeys::from_bits(ShotKeys::new().to_bits()),
            ShotKeys::new()
        );
        assert_eq!(ShotKeys::from_bits(0xFFFF_FFFC), ShotKeys::from_bits(0));
    }

    #[test]
    fn raise_sets_only_the_shot_bit_and_lower_drops_only_it() {
        assert_eq!(SHOT_BIT, 0x0800);
        assert_eq!(raise(0x1234), Some(0x1A34));
        assert_eq!(raise(0), Some(0x0800));
        assert_eq!(raise(0x1A34), None, "すでに立っているのに立て直した");
        assert_eq!(lower(0x1A34), 0x1234);
        assert_eq!(lower(0xFFFF), 0xF7FF, "ほかのビットを落とした");
        assert_eq!(lower(0x1234), 0x1234);
    }
}
