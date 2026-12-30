//! ゲームの入力の関数feed（`0x0042ACE0`）と同じ計算をする模型。
//! ゲームは入力をInputManagerに持つ。`[0]` = 1P、`[1]` = 2P、`[2]` = 2人の合成の3本がある。
//! feedは入力ワード（押しているキーのビットの集まり）を1本に渡し、押した瞬間・離した瞬間・リピートを計算して書く。
//! この模型が計算するのは1本ぶん。計算の規則は逆アセンブル（`0x0042ACE0`〜`0x0042AD62`）で確認した。

/// 台本とpeer_simのワードに書いてよいビット。Z・X・Shift・Esc・方向の8つ。
pub const SEND_MASK: u16 = 0x00FF;

/// ネット対戦で相手へ送る入力ワードのマスク（選択の画面も試合も同じ）。`SEND_MASK`にCtrlを足したもの。
/// 送ったビットは相手のPCのゲームでも効くので、EnterやP/Home（`keys::SHOT`）などは送らない。P/Homeを送ると相手のPCにスクリーンショットを書かせてしまう。
/// 自分のP/Homeもワードには入れない。DLLの`shot_key_win`が自分のゲームにだけ伝える。
pub const MATCH_SEND_MASK: u16 = SEND_MASK | keys::CTRL;

/// メニューで押したEnterをZ（決定）に読み替える。
/// ゲームのメニューはどちらでも決定する（`+0x06 & 0x1001`）。しかしEnterのビットは`MATCH_SEND_MASK`になく相手へ送れない。
pub fn enter_as_decide(word: u16) -> u16 {
    if word & keys::ENTER != 0 {
        word | keys::Z
    } else {
        word
    }
}

/// 入力ワード（InputManagerの`+0x00`）のビット。台本の`p1=`/`p2=`にはこの名前で書ける。
/// 方向はゲームの分岐表`0x0041C89C`の値で、実測した移動の向きともほぼ一致した。`ESC`は`0x0042BABC`を読み、実測でも確認した。`Z`・`X`・`SHIFT`は逆アセンブルで読んだだけ（実機では未確認）。
pub mod keys {
    pub const Z: u16 = 0x0001;
    pub const X: u16 = 0x0002;
    pub const SHIFT: u16 = 0x0004;
    pub const ESC: u16 = 0x0008;
    pub const UP: u16 = 0x0010;
    pub const DOWN: u16 = 0x0020;
    pub const LEFT: u16 = 0x0040;
    pub const RIGHT: u16 = 0x0080;
    /// キーボードのCtrl（`0x0042BAAB`）とパッドのスキップのボタン。
    pub const CTRL: u16 = 0x0100;
    /// `Q`・`S`・`ENTER`・`D`・`R`はキーボードの同じ名前のキー。ゲームが`0x0042B88F`のGetKeyboardStateで読むときの対応。
    pub const Q: u16 = 0x0200;
    pub const S: u16 = 0x0400;
    /// PとHome。ゲームは`0x0042DBAA`でこのビットを見てスクリーンショットを保存する。
    pub const SHOT: u16 = 0x0800;
    pub const ENTER: u16 = 0x1000;
    pub const D: u16 = 0x2000;
    pub const R: u16 = 0x4000;
}

/// InputManager 1本のうちfeedが書く範囲（`+0x00`〜`+0x29`）。`+0x2A`から後ろはfeedが書かないので持たない。
/// - `cur`（`+0x00`）: 今押しているキー
/// - `prev`（`+0x02`）: 1つ前の`cur`
/// - `repeat`（`+0x04`）: 押し続けてリピートが起きたキー
/// - `pressed`（`+0x06`）: 今押したキー
/// - `released`（`+0x08`）: 今離したキー
/// - `cnt`（`+0x0A`から16個）: リピートまでの数え。ビットごとに1つ
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InputState {
    pub cur: u16,
    pub prev: u16,
    pub repeat: u16,
    pub pressed: u16,
    pub released: u16,
    pub cnt: [u16; 16],
}

/// `cnt`がこの値になるとリピートが起きる。最初は押し続けて26フレーム目。`0x0042AD1D`の`cmpw $0x1a,(%esi)`。
const REPEAT_THRESHOLD: u16 = 0x1A;

/// リピートが起きるたびに`cnt`から引く量。以後は8フレームごとに起きる。`0x0042AD27`の`addw $0xfff8,(%esi)`。
const REPEAT_DECREMENT: u16 = 8;

impl InputState {
    pub fn new() -> Self {
        Self::default()
    }

    /// feedを1回呼んだときの計算。`word`は新しい入力ワード（ゲームではfastcallの`edx`の下位16ビット）。
    ///
    /// ゲームのコードとの対応:
    /// - `0x0042ACF2`・`0x0042ACF7`: 前の`cur`を`prev`へ
    /// - `0x0042ACFB`: `word`を`cur`へ
    /// - `0x0042AD06`: `repeat`を0に戻す
    /// - `0x0042AD0C`〜`0x0042AD3D`: ビット0〜15の`cnt`と`repeat`。押しているかどうかは新しい`cur`で見る
    /// - `0x0042AD3F`〜`0x0042AD53`: 変わったビット（`changed`）
    /// - `0x0042AD56`: `released`
    /// - `0x0042AD5B`: `pressed`
    pub fn feed(&mut self, word: u16) {
        self.prev = self.cur;
        self.cur = word;
        self.repeat = 0;
        for b in 0..16u32 {
            let bit = 1u16 << b;
            if self.cur & bit != 0 {
                self.cnt[b as usize] = self.cnt[b as usize].wrapping_add(1);
                if self.cnt[b as usize] >= REPEAT_THRESHOLD {
                    self.repeat |= bit;
                    self.cnt[b as usize] -= REPEAT_DECREMENT;
                }
            } else {
                self.cnt[b as usize] = 0;
            }
        }
        let changed = self.cur ^ self.prev;
        self.released = changed & !self.cur;
        self.pressed = changed & self.cur;
    }
}

#[cfg(test)]
mod tests {
    //! 期待値は手で数えて書いた。`feed`の式から作ると同じ誤りを見逃す。
    use super::*;

    const BIT0: u16 = 0x0001;
    const BIT1: u16 = 0x0002;

    #[test]
    fn repeat_fires_at_26_then_every_8_frames() {
        let mut st = InputState::new();
        let expect_fire: [bool; 51] = {
            let mut a = [false; 51];
            a[26] = true;
            a[34] = true;
            a[42] = true;
            a[50] = true;
            a
        };
        for frame in 1..=50u32 {
            st.feed(BIT0);
            let fired = st.repeat & BIT0 != 0;
            assert_eq!(
                fired, expect_fire[frame as usize],
                "frame {frame}: repeat={:#06x}",
                st.repeat
            );
        }
    }

    #[test]
    fn pressed_and_released_are_exactly_one_frame() {
        let mut st = InputState::new();

        st.feed(BIT0);
        assert_eq!(st.pressed, BIT0, "frame1: pressed");
        assert_eq!(st.released, 0, "frame1: released");

        st.feed(BIT0);
        assert_eq!(st.pressed, 0, "frame2: pressed should not repeat");
        assert_eq!(st.released, 0, "frame2: released");
        st.feed(BIT0);
        assert_eq!(st.pressed, 0, "frame3: pressed should not repeat");
        assert_eq!(st.released, 0, "frame3: released");

        st.feed(0);
        assert_eq!(st.pressed, 0, "frame4: pressed");
        assert_eq!(st.released, BIT0, "frame4: released");

        st.feed(0);
        assert_eq!(st.released, 0, "frame5: released should not repeat");
        assert_eq!(st.pressed, 0, "frame5: pressed");
    }

    #[test]
    fn releasing_resets_the_counter_to_zero() {
        let mut st = InputState::new();
        for frame in 1..=10u32 {
            st.feed(BIT0);
            assert_eq!(st.repeat & BIT0, 0, "frame {frame}: must not fire yet");
        }
        st.feed(0);
        assert_eq!(st.cnt[0], 0, "counter must reset to 0 on release");

        for frame in 1..=25u32 {
            st.feed(BIT0);
            assert_eq!(
                st.repeat & BIT0,
                0,
                "frame {frame} after re-press: must not fire before 26"
            );
        }
        st.feed(BIT0);
        assert_ne!(st.repeat & BIT0, 0, "frame 26 after re-press: must fire");
    }

    #[test]
    fn two_bits_offset_do_not_interfere() {
        let mut st = InputState::new();
        for frame in 1..=60u32 {
            let word = if frame < 5 { BIT0 } else { BIT0 | BIT1 };
            st.feed(word);

            if frame == 5 {
                assert_eq!(st.pressed & BIT1, BIT1, "frame5: BIT1 pressed");
            } else {
                assert_eq!(st.pressed & BIT1, 0, "frame{frame}: BIT1 pressed only once");
            }

            let bit0_should_fire = matches!(frame, 26 | 34 | 42 | 50 | 58);
            assert_eq!(
                st.repeat & BIT0 != 0,
                bit0_should_fire,
                "frame{frame}: BIT0 repeat"
            );

            let bit1_should_fire = matches!(frame, 30 | 38 | 46 | 54);
            assert_eq!(
                st.repeat & BIT1 != 0,
                bit1_should_fire,
                "frame{frame}: BIT1 repeat"
            );
        }
    }

    #[test]
    fn all_bits_pressed_together_share_the_single_bit_schedule() {
        let mut st = InputState::new();
        let expect_fire: [bool; 51] = {
            let mut a = [false; 51];
            a[26] = true;
            a[34] = true;
            a[42] = true;
            a[50] = true;
            a
        };
        for frame in 1..=50u32 {
            st.feed(0xFFFF);
            let fired_all = st.repeat == 0xFFFF;
            let fired_none = st.repeat == 0;
            if expect_fire[frame as usize] {
                assert!(
                    fired_all,
                    "frame {frame}: all bits should fire together, repeat={:#06x}",
                    st.repeat
                );
            } else {
                assert!(
                    fired_none,
                    "frame {frame}: no bit should fire, repeat={:#06x}",
                    st.repeat
                );
            }
        }
        let mut st2 = InputState::new();
        st2.feed(0xFFFF);
        assert_eq!(st2.pressed, 0xFFFF, "frame1: all bits pressed");
        assert_eq!(st2.released, 0, "frame1: released");
        st2.feed(0xFFFF);
        assert_eq!(st2.pressed, 0, "frame2: pressed should not repeat");
    }
}
