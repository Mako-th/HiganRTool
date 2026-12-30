//! マッチ終了時のメニュー（`0x004355F0`）の動きをまねるモデル。処理の順はゲームと同じ。使うのは検査だけ。
//! 戻り道（`return_flow`）・ネット対戦のUI・選択のステートマシン（`end_pick`）の検査が同じモデルを使う。

use crate::input_model::keys::{DOWN, UP};
use crate::menu_model::DECIDE_BITS;
use crate::return_flow::{CLOSE_FRAMES, MENU_READ_FRAMES, end_menu};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EndMenu {
    /// メニューが出ているかどうか（`MATCH_END_MENU` `0x4A7ECE`）。
    pub shown: bool,
    /// メニューの状態（`+0x00`）。0 = 項目を作る、1〜3 = カーソルが再戦・キャラを変更・リプレイを保存して終了、4〜6 = その項目で決定した後
    pub state: u32,
    /// フレームのカウンタ（`+0x04`）。項目を作ったときと決定したときに0に戻る。
    pub frames: u32,
}

impl EndMenu {
    /// 出たばかりのメニュー（`0x004170A8`か`0x004178BE`が`shown`を1にした直後）。カウンタには前の値が残っていてよい。
    pub fn open(frames: u32) -> EndMenu {
        EndMenu {
            shown: true,
            state: end_menu::INIT,
            frames,
        }
    }

    /// 1フレーム進める（AsciiManagerのon_tick `0x00435BD4` → `0x4355F0`）。`pressed`は`[2]`の押した瞬間のキー（`0x0040E2D0`は`+0x06`だけを読む）。
    /// 戻り値: メニューを閉じたフレームだけ決定した項目を返す。0 = 再戦、1 = キャラを変更、2 = リプレイを保存して終了
    pub fn frame(&mut self, pressed: u16) -> Option<u8> {
        use end_menu::*;
        if !self.shown {
            return None;
        }
        if self.state == INIT {
            // 項目を作って状態を1、カウンタを0にし、そのまま状態1の処理へ進む（`0x00435667`〜`0x00435670`）。
            self.state = REMATCH;
            self.frames = 0;
        }
        match self.state {
            REMATCH | CHARA | SAVE if self.frames >= MENU_READ_FRAMES => {
                let head = self.state;
                if pressed & UP != 0 {
                    self.state = [SAVE, REMATCH, CHARA][(head - REMATCH) as usize];
                }
                if pressed & DOWN != 0 {
                    self.state = [CHARA, SAVE, REMATCH][(head - REMATCH) as usize];
                }
                if pressed & DECIDE_BITS != 0 {
                    // 決定する項目はこのフレームで上下に動かす前の項目（`0x0043577F` / `0x004358CD` / `0x004359ED`）。
                    self.state = head + 3;
                    self.frames = 0;
                }
            }
            4..=6 if self.frames >= CLOSE_FRAMES => {
                // 次の場面を要求してメニューを消す。カウンタは増やさない（`0x00435A02`〜`0x00435A5E`）。
                let item = (self.state - 4) as u8;
                self.state = INIT;
                self.shown = false;
                return Some(item);
            }
            _ => {}
        }
        self.frames += 1;
        None
    }
}
