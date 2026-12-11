//! 接続時と切断時の知らせの音の音量（iniの`[ui] chime_volume`）。pure。
//!
//! 体感に合わせて振幅に(値/100)の2乗を掛ける（50で約−12 dB、10で−40 dB）。100なら合成したままの大きさで0なら無音。
//! カテゴリかキーが無ければ100。読めない値は断る。断った行を捨てて既定で動かすのは`ini_lenient`。
#![forbid(unsafe_code)]

use crate::ini::Ini;
use crate::lang::SECTION;

pub const KEY: &str = "chime_volume";
pub const DEFAULT: u8 = 100;
pub const MAX: u8 = 100;

/// `[ui] chime_volume`を読む。カテゴリかキーが無ければ100。0〜100の整数以外は断る。
pub fn from_ini(ini: &Ini) -> Result<u8, String> {
    match ini.get(SECTION, KEY) {
        None => Ok(DEFAULT),
        Some(v) => parse(v).ok_or_else(|| {
            format!("[{SECTION}] {KEY} の値 {v:?} は 0〜{MAX} の整数にしてください")
        }),
    }
}

fn parse(v: &str) -> Option<u8> {
    let v = v.trim();
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    v.parse::<u8>().ok().filter(|&n| n <= MAX)
}

/// サンプルに音量を掛ける（振幅は(値/100)の2乗倍）。100ならそのまま。
pub fn apply(samples: &mut [i16], volume: u8) {
    let v = i32::from(volume.min(MAX));
    if v == i32::from(MAX) {
        return;
    }
    let full = i32::from(MAX) * i32::from(MAX);
    for s in samples {
        *s = (i32::from(*s) * v * v / full) as i16;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ini;

    fn read(text: &str) -> Result<u8, String> {
        from_ini(&ini::parse(text).unwrap())
    }

    #[test]
    fn missing_means_full_volume_and_every_value_in_range_reads_back() {
        assert_eq!(read(""), Ok(100));
        assert_eq!(read("[ui]\nlang = en\n"), Ok(100));
        for n in 0..=100u8 {
            assert_eq!(read(&format!("[ui]\nchime_volume = {n}\n")), Ok(n));
        }
        assert_eq!(read("[UI]\nChime_Volume = 040 \n"), Ok(40));
    }

    #[test]
    fn values_outside_zero_to_hundred_are_refused() {
        for bad in ["", "101", "255", "256", "-1", "50%", "0.5", "half", "+5"] {
            let e = read(&format!("[ui]\nchime_volume = {bad}\n")).unwrap_err();
            assert!(e.contains("0〜100"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn the_volume_scales_every_sample_by_its_square_and_zero_silences() {
        let src = [16_000i16, -16_000, 1, -1, 0, i16::MAX, i16::MIN];
        let mut full = src;
        apply(&mut full, 100);
        assert_eq!(full, src);
        let mut half = src;
        apply(&mut half, 50);
        assert_eq!(half, [4_000, -4_000, 0, 0, 0, 8_191, -8_192]);
        let mut tenth = src;
        apply(&mut tenth, 10);
        assert_eq!(tenth, [160, -160, 0, 0, 0, 327, -327]);
        let mut off = src;
        apply(&mut off, 0);
        assert_eq!(off, [0; 7]);
        let mut over = src;
        apply(&mut over, 200);
        assert_eq!(over, src, "100を超える値は100として扱う");
    }
}
