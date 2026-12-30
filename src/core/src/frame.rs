//! フレーム番号の計算。
//! 自分の入力を取ったフレーム（`capture_frame`）に今のディレイ（`delay`。0〜9）を足すとその入力を2人が使うフレーム（`apply_frame`）になる。
//! 開始直後の`delay`フレームには取った入力がないので2人とも入力0を使う。

/// ディレイの上限。
pub const MAX_DELAY: u8 = 9;

/// `capture_frame`で取った入力を使うフレーム。u32は60 fpsで2年余り続くので折り返しは考えない。
pub fn apply_frame(capture_frame: u32, delay: u8) -> u32 {
    capture_frame + u32::from(delay)
}

/// 開始直後の、取った入力がないフレームかどうか。2人とも入力0を使う。
pub fn is_prefill(apply_frame: u32, delay: u8) -> bool {
    apply_frame < u32::from(delay)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_frame_adds_delay() {
        assert_eq!(apply_frame(0, 0), 0);
        assert_eq!(apply_frame(57, 0), 57);
        assert_eq!(apply_frame(0, 3), 3);
        assert_eq!(apply_frame(10, 3), 13);
        assert_eq!(apply_frame(10, MAX_DELAY), 19);
    }

    #[test]
    fn prefill_is_exactly_the_first_delay_frames() {
        // ディレイ3: apply_frame 0, 1, 2は入力0、3からは取った入力
        assert!(is_prefill(0, 3));
        assert!(is_prefill(2, 3));
        assert!(!is_prefill(3, 3));
        assert_eq!(apply_frame(0, 3), 3);
        assert!(!is_prefill(0, 0));
    }
}
