//! パッドの十字キー（POVハット）を花映塚の方向の入力に変換する。
//! 花映塚はパッドのX・Yの軸しか読まない。そのため十字キーをPOVで報告するパッドでは十字キーが効かない。
//! パッド1台を読むゲームの関数`0x0042B410`の戻り値にPOVから作った方向のビットを足す（`pad_extra.rs`）。
//!
//! ゲームの読み方は2通りある（`Route`）:
//! - DirectInput: `DIJOYSTATE2`のlX・lY
//! - winmm: `JOYINFOEX`のX・Y
//!
//! ゲームのメモリとWin32の呼び出しは`pad_extra_win.rs`にある。

#![forbid(unsafe_code)]

use crate::ini;

// ---- 方向のビット ----
// `0x0042B410`の戻り値のビット。関数の末尾の`and`で決まる: 上`0x0042B5BF`・下`0x0042B5E6`・左`0x0042B5B0`・右`0x0042B5D1`。
pub const DIR_UP: u32 = 0x10;
pub const DIR_DOWN: u32 = 0x20;
pub const DIR_LEFT: u32 = 0x40;
pub const DIR_RIGHT: u32 = 0x80;
pub const DIR_MASK: u32 = DIR_UP | DIR_DOWN | DIR_LEFT | DIR_RIGHT;

/// 45度ごとの方向。0番が上で時計回り。
const SECTOR_DIRS: [u32; 8] = [
    DIR_UP,
    DIR_UP | DIR_RIGHT,
    DIR_RIGHT,
    DIR_RIGHT | DIR_DOWN,
    DIR_DOWN,
    DIR_DOWN | DIR_LEFT,
    DIR_LEFT,
    DIR_LEFT | DIR_UP,
];

/// POVの値（100分の1度。0 = 北、時計回り）を方向のビットに変換する。45度ごとの8方向に丸める。
/// 境目の値は時計回りで次の方向になる（2250は上右）。
/// 36000以上は0を返す。十字キーを離しているときの値（DirectInputは`0xFFFFFFFF`、winmmは`0xFFFF`）もここに入る。
pub fn pov_dirs(pov: u32) -> u32 {
    if pov >= 36_000 {
        return 0;
    }
    SECTOR_DIRS[(((pov + 2250) % 36_000) / 4500) as usize]
}

/// 元の戻り値に十字キーの方向を足す。元のビットは消さない。`dirs`の方向以外のビットは足さない。
pub fn merge_dirs(ret: u32, dirs: u32) -> u32 {
    ret | (dirs & DIR_MASK)
}

/// ゲームがパッドを読む方法。
/// DirectInputのデバイスへのポインタ2つ（`[0x004B3114]`と`[0x004B3118]`。`th09_addr::PAD_DEVICE_SLOTS`）が両方とも0でなければDirectInput。
/// 片方でも0ならwinmm（判定は`0x0042B419`〜`0x0042B443`、winmmの処理は`0x0042B5F3`から）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    DirectInput,
    Winmm,
}

pub fn route(slots: [u32; 2]) -> Route {
    if slots[0] != 0 && slots[1] != 0 {
        Route::DirectInput
    } else {
        Route::Winmm
    }
}

/// ゲームが渡すデバイス番号（edx。0か1）を`PAD_DEVICE_SLOTS`の添字にする。2以上は`None`（読まない）。
pub fn device_index(dev: u32) -> Option<usize> {
    (dev < 2).then_some(dev as usize)
}

/// winmmの`joyGetPosEx`に渡すデバイス番号。ゲームと同じく0以外を1にする（`0x0042B601`〜`0x0042B616`）。
pub fn winmm_joy_id(dev: u32) -> u32 {
    u32::from(dev != 0)
}

// ---- DirectInputの状態（`DIJOYSTATE2`）----
/// `DIJOYSTATE2`の大きさ。ゲームの`GetDeviceState`の呼び出しが`push $0x110`（`0x0042B4B9`）。
pub const DIJOYSTATE2_LEN: usize = 0x110;
/// `rgdwPOV[0]`の位置。軸6つ（24バイト）とスライダー2つ（8バイト）の次。ゲームが`rgbButtons`を`+0x30`から読むこととも合う。
pub const DIJOYSTATE2_POV0: usize = 0x20;

pub fn dinput_pov0(state: &[u8]) -> Option<u32> {
    let b = state.get(DIJOYSTATE2_POV0..DIJOYSTATE2_POV0 + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

// ---- winmmのハットの有無 ----
/// `JOYCAPS::wCaps`の「POVあり」のビット（mmsystem.hの`JOYCAPS_HASPOV`）。
/// ハットのないパッドは`dwPOV`に0（北 = 上）を返し続ける。読むと上に入力し続けるのでこのビットがあるデバイスだけ読む。
pub const JOYCAPS_HASPOV: u32 = 0x0010;

// ---- ini [pad] ----
pub const SECTION: &str = "pad";
const KEYS: [&str; 1] = ["pov"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PovMode {
    /// フックを入れない。ゲームの読み方のまま。
    Off,
    /// 既定。winmmの経路ではWindowsが「ハットあり」と答えたデバイスだけ読む。
    Auto,
    /// winmmでもハットの有無を調べずに読む（診断用）。
    Always,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PadSettings {
    pub pov: PovMode,
}

impl Default for PadSettings {
    /// iniに書いていなければ有効。
    fn default() -> Self {
        PadSettings { pov: PovMode::Auto }
    }
}

/// iniの`[pad]`を読む。`pov`の値は`0` / `off`（無効）、`1` / `on`（有効）、`always`（ハットの有無を調べない）。
/// 知らないキーと値は断る。綴りを間違えると無効にしたつもりでも有効のまま動くため。
pub fn settings_from_text(text: &str) -> Result<PadSettings, String> {
    let ini = ini::parse(text).map_err(|e| e.to_string())?;
    if !ini.has_section(SECTION) {
        return Ok(PadSettings::default());
    }
    for (k, line) in ini.keys(SECTION) {
        if !KEYS.contains(&k) {
            return Err(format!(
                "[{SECTION}] の {line} 行目のキー {k:?} の記法が不適切です（使用可能なキー: {}）",
                KEYS.join(" / ")
            ));
        }
    }
    let pov = match ini.get(SECTION, "pov") {
        None => PovMode::Auto,
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "0" | "off" => PovMode::Off,
            "1" | "on" => PovMode::Auto,
            "always" => PovMode::Always,
            _ => {
                return Err(format!(
                    "pov の値 {v:?} は 0 / off / 1 / on / always のどれかにしてください"
                ));
            }
        },
    };
    Ok(PadSettings { pov })
}

/// winmmの経路でデバイス`dev`の`dwPOV`を読んでよいかどうか。
/// `wcaps`は`joyGetDevCaps`の`wCaps`（取得できなければ `None` = 接続されていない）。
pub fn winmm_may_read(mode: PovMode, wcaps: Option<u32>) -> bool {
    match mode {
        PovMode::Off => false,
        PovMode::Always => true,
        PovMode::Auto => wcaps.is_some_and(|c| c & JOYCAPS_HASPOV != 0),
    }
}

// ---- ログの間引き ----
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    /// DirectInputの経路で読んだ回数。
    pub di: u32,
    /// winmmの経路で読んだ回数。
    pub mm: u32,
    /// 十字キーが元の戻り値にない方向を足した回数。
    pub added: u32,
    /// 読もうとして読めなかった回数。
    pub failed: u32,
}

/// 今の数をログに出すかどうか。どれかの数が初めて0でなくなったときだけ出す。マッチの間に行が増え続けないようにするため。
pub fn should_log(prev: &Counts, now: &Counts) -> bool {
    (prev.di == 0 && now.di > 0)
        || (prev.mm == 0 && now.mm > 0)
        || (prev.added == 0 && now.added > 0)
        || (prev.failed == 0 && now.failed > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CENTERS: [(u32, u32); 8] = [
        (0, DIR_UP),
        (4500, DIR_UP | DIR_RIGHT),
        (9000, DIR_RIGHT),
        (13_500, DIR_RIGHT | DIR_DOWN),
        (18_000, DIR_DOWN),
        (22_500, DIR_DOWN | DIR_LEFT),
        (27_000, DIR_LEFT),
        (31_500, DIR_LEFT | DIR_UP),
    ];

    #[test]
    fn the_eight_hat_directions_map_to_the_games_bits() {
        assert_eq!(
            (DIR_UP, DIR_DOWN, DIR_LEFT, DIR_RIGHT),
            (0x10, 0x20, 0x40, 0x80)
        );
        for (angle, dirs) in CENTERS {
            assert_eq!(pov_dirs(angle), dirs, "角度 {angle}");
        }
    }

    #[test]
    fn sector_boundaries_round_toward_the_next_direction() {
        let table = [
            (2249, DIR_UP),
            (2250, DIR_UP | DIR_RIGHT),
            (6749, DIR_UP | DIR_RIGHT),
            (6750, DIR_RIGHT),
            (11_249, DIR_RIGHT),
            (11_250, DIR_RIGHT | DIR_DOWN),
            (15_750, DIR_DOWN),
            (20_250, DIR_DOWN | DIR_LEFT),
            (24_750, DIR_LEFT),
            (29_250, DIR_LEFT | DIR_UP),
            (33_749, DIR_LEFT | DIR_UP),
            (33_750, DIR_UP),
            (35_999, DIR_UP),
        ];
        for (angle, dirs) in table {
            assert_eq!(pov_dirs(angle), dirs, "角度 {angle}");
        }
    }

    #[test]
    fn center_and_out_of_range_give_no_direction() {
        for v in [
            0xFFFF_FFFF,
            0x0000_FFFF,
            0xABCD_FFFF,
            36_000,
            36_001,
            0x0001_0000,
            0xFFFF_0000,
            40_000,
            u32::MAX - 1,
        ] {
            assert_eq!(pov_dirs(v), 0, "{v:#x}");
        }
    }

    #[test]
    fn direction_bits_are_inside_the_send_mask_and_apart_from_the_buttons() {
        use crate::input_model::SEND_MASK;
        assert_eq!(u32::from(SEND_MASK) & DIR_MASK, DIR_MASK);
        const BUTTONS: u32 = 0x0001 | 0x0002 | 0x0004 | 0x0008; // Z・X・Shift・Esc
        assert_eq!(DIR_MASK & BUTTONS, 0);
    }

    #[test]
    fn every_valid_angle_gives_one_or_two_non_opposite_directions() {
        for a in 0..36_000u32 {
            let d = pov_dirs(a);
            let n = d.count_ones();
            assert!(n == 1 || n == 2, "角度 {a} -> {d:#x}");
            assert_eq!(d & !DIR_MASK, 0);
            assert!(d & (DIR_UP | DIR_DOWN) != (DIR_UP | DIR_DOWN), "{a}");
            assert!(d & (DIR_LEFT | DIR_RIGHT) != (DIR_LEFT | DIR_RIGHT), "{a}");
        }
    }

    #[test]
    fn merge_keeps_every_original_bit() {
        let ret = 0xABCD_0F0F;
        assert_eq!(merge_dirs(ret, DIR_UP), ret | DIR_UP);
        assert_eq!(merge_dirs(ret, 0), ret);
        assert_eq!(
            merge_dirs(ret, 0xFFFF_FFFF),
            ret | DIR_MASK,
            "方向以外は混ぜない"
        );
        assert_eq!(merge_dirs(DIR_RIGHT, DIR_LEFT), DIR_RIGHT | DIR_LEFT);
        assert_eq!(merge_dirs(0, 0), 0);
    }

    #[test]
    fn route_is_directinput_only_when_both_slots_are_set() {
        assert_eq!(route([1, 1]), Route::DirectInput);
        assert_eq!(route([0x10, 0xFFFF_FFF0]), Route::DirectInput);
        assert_eq!(route([1, 0]), Route::Winmm);
        assert_eq!(route([0, 1]), Route::Winmm);
        assert_eq!(route([0, 0]), Route::Winmm);
    }

    #[test]
    fn device_numbers_follow_the_games_calls() {
        assert_eq!(device_index(0), Some(0));
        assert_eq!(device_index(1), Some(1));
        assert_eq!(device_index(2), None);
        assert_eq!(device_index(u32::MAX), None);
        assert_eq!(
            (winmm_joy_id(0), winmm_joy_id(1), winmm_joy_id(7)),
            (0, 1, 1)
        );
    }

    #[test]
    fn dinput_pov0_reads_offset_0x20_little_endian() {
        assert_eq!(DIJOYSTATE2_POV0 + 4 * 4, 0x30, "POV 4 本の次が rgbButtons");
        let mut s = [0u8; DIJOYSTATE2_LEN];
        s[0x1C] = 0x77; // 手前のフィールド（rglSlider[1]）の値は読まない
        s[0x20..0x24].copy_from_slice(&9000u32.to_le_bytes());
        s[0x24..0x28].copy_from_slice(&18_000u32.to_le_bytes());
        assert_eq!(dinput_pov0(&s), Some(9000));
        assert_eq!(dinput_pov0(&s[..0x24]), Some(9000));
        assert_eq!(dinput_pov0(&s[..0x23]), None);
        assert_eq!(dinput_pov0(&[]), None);
    }

    #[test]
    fn ini_pad_section_is_parsed_strictly() {
        let on = PadSettings::default();
        assert_eq!(on.pov, PovMode::Auto);
        assert_eq!(settings_from_text(""), Ok(on));
        assert_eq!(settings_from_text("[netplay]\nenable = 1\n"), Ok(on));
        assert_eq!(settings_from_text("[pad]\n"), Ok(on));
        for (v, m) in [
            ("0", PovMode::Off),
            ("off", PovMode::Off),
            ("OFF", PovMode::Off),
            ("1", PovMode::Auto),
            ("on", PovMode::Auto),
            ("always", PovMode::Always),
            ("Always", PovMode::Always),
        ] {
            assert_eq!(
                settings_from_text(&format!("[pad]\npov = {v}\n")),
                Ok(PadSettings { pov: m }),
                "{v}"
            );
        }
        assert_eq!(
            settings_from_text("\u{FEFF}[PAD]\r\nPOV = 0\r\n"),
            Ok(PadSettings { pov: PovMode::Off })
        );
        for bad in [
            "[pad]\npov = no\n",
            "[pad]\npov = 2\n",
            "[pad]\npov =\n",
            "[pad]\npov_enable = 0\n",
            "[pad]\npov = 0\npov = 1\n",
            "[pad]\npov\n",
        ] {
            assert!(settings_from_text(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            settings_from_text("[pad]\n; pov = 0\n"),
            Ok(PadSettings::default())
        );
    }

    #[test]
    fn winmm_reads_only_devices_that_report_a_hat() {
        let with = Some(JOYCAPS_HASPOV | 0x0001);
        let without = Some(0x0001 | 0x0020 | 0x0040);
        assert!(winmm_may_read(PovMode::Auto, with));
        assert!(!winmm_may_read(PovMode::Auto, without));
        assert!(!winmm_may_read(PovMode::Auto, None));
        assert!(winmm_may_read(PovMode::Always, without));
        assert!(winmm_may_read(PovMode::Always, None));
        assert!(!winmm_may_read(PovMode::Off, with));
        assert_eq!(JOYCAPS_HASPOV, 0x10);
    }

    #[test]
    fn log_gate_prints_only_firsts() {
        let z = Counts::default();
        let c = |di, mm, added, failed| Counts {
            di,
            mm,
            added,
            failed,
        };
        assert!(!should_log(&z, &z));
        assert!(should_log(&z, &c(0, 1, 0, 0)), "winmm の経路が初めて");
        assert!(should_log(&z, &c(1, 0, 0, 0)), "DirectInput の経路が初めて");
        let seen = c(0, 100, 0, 0);
        assert!(!should_log(&seen, &c(0, 99_999, 0, 0)), "回数だけ");
        assert!(should_log(&seen, &c(0, 120, 1, 0)), "初めて足した");
        assert!(should_log(&seen, &c(0, 120, 0, 1)), "初めて読めなかった");
        let after = c(0, 200, 5, 1);
        assert!(
            !should_log(&after, &c(0, 300, 9, 2)),
            "2 回目からは出さない"
        );
    }
}
