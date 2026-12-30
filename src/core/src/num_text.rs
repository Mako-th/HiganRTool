//! 文字列の10進の整数を範囲つきで読む（iniの値とツールの引数）。
#![forbid(unsafe_code)]

use std::ops::RangeInclusive;
use std::str::FromStr;

/// `t`が数字だけ（符号付きの型は先頭の`-`も可）で`range`の中なら値を返す。
/// 前後の空白は呼ぶ側が落とす。
pub fn int_in<T: FromStr + PartialOrd>(t: &str, range: RangeInclusive<T>) -> Option<T> {
    // `from_str`は先頭の`+`を通すので数字だけかを先に見る。
    let digits = t.strip_prefix('-').unwrap_or(t);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    t.parse().ok().filter(|n| range.contains(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_digits_inside_the_range_are_read() {
        assert_eq!(int_in("7", 7u32..=9), Some(7));
        assert_eq!(int_in("009", 7u32..=9), Some(9));
        for bad in [
            "6", "10", "", "-", "-8", "+8", " 8", "8 ", "8.0", "8ms", "0x8",
        ] {
            assert_eq!(int_in(bad, 7u32..=9), None, "{bad:?}");
        }
        assert_eq!(int_in("4294967296", 0..=u32::MAX), None, "型に収まらない");
        assert_eq!(int_in("-8", -8i32..=9), Some(-8));
        for bad in ["--8", "-", "+8", "- 8"] {
            assert_eq!(int_in(bad, -8i32..=9), None, "{bad:?}");
        }
    }
}
