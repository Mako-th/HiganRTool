//! 同期方式（rollbackかdelay方式か）とディレイの指定の読み方。iniの`mode`・`delay`と、接続コードのウィンドウでの選択を扱う。
//! ローダーのウィンドウは打たれた文字を読んで`mode.txt`に書き、DLLの監視の処理がそれを読む。
//! 読み方が両者で違うとウィンドウの表示と実際の同期方式が食い違う。DLLのクレートはローダーから参照できないのでcoreに置く。
//!
//! ウィンドウで打てる文字（`Pick`）:
//! - `0`〜`8`（全角も可）: rollback。数は入力のディレイのフレーム数
//! - `delay`（大文字も可）: delay方式
//!
//! 前後の空白は無視する。キーでautoを表す`9`はここでは選べない。接続コードはずっと長いのでこれらの文字と一致しない。
//!
//! `mode.txt`（`code_files::MODE_FILE`）の中身。書式はiniと同じ:
//! - `pid = <対象のゲームのプロセス番号>`
//! - `pick = <選択の文字>`
//!
//! 置き場の`code\`は実行が終わっても残る。前の実行の選択を使わないようDLLは`pid`が自分の番号と同じときだけ使う。

#![forbid(unsafe_code)]

use crate::delay_pick::DelayChoice;
use crate::ini::{self, Ini};
use crate::rollback;
use crate::wire::Mode;

/// iniに`mode`を書いていないときの方式。
pub const DEFAULT_MODE: Mode = Mode::Rollback;

/// 選べるディレイの上限。Ctrl+数字・ウィンドウ・ゲストの要求のどれもこの値まで（範囲は`delay_pick::bounds`から取る）。
/// - 入力ワードのリング（128枠）: rollbackで先に持つのは R + ディレイ ≤ 24 フレームなので余る
/// - INPUT: 1通に載るのは相手が受け取っていない32ワードまで。ディレイ8なら往復400 msまで足りる
pub const MAX_PICK_DELAY: u8 = 8;

/// iniのディレイのキー。メニューの「ディレイ」は1つなのでrollbackでもdelay方式でもこの値を使う。
pub const DELAY_KEY: &str = "delay";

/// iniの`mode`と`delay`から決まる同期方式とディレイ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shape {
    pub mode: Mode,
    /// rollbackのディレイ。`delay = auto`なら`rollback::DEFAULT_DELAY`が入る。autoかどうかは`ini_delay`で調べる。
    pub delay: u8,
}

/// iniの`delay`の値を読む。書いていなければ（`None`）auto。
/// 使える値は`auto`（大文字も可）と0〜`MAX_PICK_DELAY`。数は10進か`0x`で始まる16進。ほかは理由をつけて断る。
pub fn ini_delay(v: Option<&str>) -> Result<DelayChoice, String> {
    let Some(v) = v else {
        return Ok(DelayChoice::Auto);
    };
    if v.trim().eq_ignore_ascii_case("auto") {
        return Ok(DelayChoice::Auto);
    }
    let n = num(v, DELAY_KEY)?;
    match u8::try_from(n) {
        Ok(d) if d <= MAX_PICK_DELAY => Ok(DelayChoice::Fixed(d)),
        _ => Err(format!(
            "{DELAY_KEY} の値 {n} は auto か 0〜{MAX_PICK_DELAY} にしてください"
        )),
    }
}

/// 10進か`0x`で始まる16進の数を読む。DLLの`net_config::num`と同じ形を受け付ける。
fn num(s: &str, key: &str) -> Result<u64, String> {
    let r = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(h) => u64::from_str_radix(h, 16),
        None => s.parse::<u64>(),
    };
    r.map_err(|_| format!("{key} の値 {s:?} が数値として読み取り不能"))
}

/// iniの`mode`と`delay`を読む。`get`はキーから値を引く関数。使えない値は理由をつけて断る。
pub fn ini_shape<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Result<Shape, String> {
    let mode = match get("mode") {
        None => DEFAULT_MODE,
        Some("rollback") => Mode::Rollback,
        Some("delay") => Mode::Delay,
        Some(v) => {
            return Err(format!(
                "mode の値 {v:?} は rollback か delay にしてください"
            ));
        }
    };
    let delay = match ini_delay(get(DELAY_KEY))? {
        DelayChoice::Auto => rollback::DEFAULT_DELAY,
        DelayChoice::Fixed(d) => d,
    };
    Ok(Shape { mode, delay })
}

/// iniの本文`text`の`[section]`から同期方式とディレイを読む。iniとして読めなければ`None`。
pub fn ini_shape_of_text(text: &str, section: &str) -> Option<Result<Shape, String>> {
    let ini: Ini = ini::parse(text).ok()?;
    Some(ini_shape(|k| ini.get(section, k)))
}

/// 接続コードのウィンドウでの選択。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// rollback。数はディレイ（0〜`MAX_PICK_DELAY`）。
    Rollback(u8),
    Delay,
}

impl Pick {
    /// ウィンドウに打たれた文字か`mode.txt`の`pick`の値を読む。選択の文字でなければ`None`。ウィンドウではその文字を接続コードとして扱う。
    pub fn parse(s: &str) -> Option<Pick> {
        let t = s.trim().trim_start_matches('\u{FEFF}').trim();
        if t.eq_ignore_ascii_case("delay") {
            return Some(Pick::Delay);
        }
        let mut cs = t.chars();
        let (c, rest) = (cs.next()?, cs.next());
        if rest.is_some() {
            return None;
        }
        // 半角の0〜9と全角の０〜９。autoの9は下の範囲の比較で断る。
        let d = match c {
            '0'..='9' => c as u8 - b'0',
            '\u{FF10}'..='\u{FF19}' => (c as u32 - 0xFF10) as u8,
            _ => return None,
        };
        (d <= crate::delay_pick::bounds(Mode::Rollback).1).then_some(Pick::Rollback(d))
    }

    /// ファイルに書く文字。`parse`で読み戻せる。
    pub fn token(self) -> String {
        match self {
            Pick::Rollback(d) => d.to_string(),
            Pick::Delay => "delay".to_string(),
        }
    }
}

/// `mode.txt`の中身を作る。
pub fn render(pid: u32, pick: Pick) -> String {
    format!(
        "; 接続コードのウィンドウで選んだ対戦の形。pid は対象のゲームのプロセス番号（別の実行の残りを使わないため）\r\npid = {pid}\r\npick = {}\r\n",
        pick.token()
    )
}

/// `mode.txt`を読んだ結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileRead {
    /// 自分の実行に向けた選択。
    Mine(Pick),
    /// 別の実行に向けた選択（前の実行の残りなど）。使わない。
    OtherRun { pid: u32 },
    /// 読めない（形が違う・行が足りない・UTF-8でない）。使わない。
    Unreadable,
}

/// `mode.txt`の中身を読む。`my_pid`は自分のプロセス番号。
pub fn read_for(bytes: &[u8], my_pid: u32) -> FileRead {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return FileRead::Unreadable;
    };
    let Ok(ini) = ini::parse(text) else {
        return FileRead::Unreadable;
    };
    let (Some(pid), Some(pick)) = (ini.get("", "pid"), ini.get("", "pick")) else {
        return FileRead::Unreadable;
    };
    let (Ok(pid), Some(pick)) = (pid.parse::<u32>(), Pick::parse(pick)) else {
        return FileRead::Unreadable;
    };
    if pid == my_pid {
        FileRead::Mine(pick)
    } else {
        FileRead::OtherRun { pid }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Secret;
    use crate::candidate::Candidates;
    use crate::code::{self, Code};
    use crate::handshake::Name;

    #[test]
    fn typed_picks_are_exactly_zero_to_eight_and_delay() {
        for (s, want) in [
            ("0", Pick::Rollback(0)),
            ("1", Pick::Rollback(1)),
            ("2", Pick::Rollback(2)),
            ("3", Pick::Rollback(3)),
            ("8", Pick::Rollback(8)),
            ("\u{FF18}", Pick::Rollback(8)),
            (" 1 ", Pick::Rollback(1)),
            ("\u{3000}２\u{3000}", Pick::Rollback(2)),
            ("０", Pick::Rollback(0)),
            ("\u{FEFF}1\r", Pick::Rollback(1)),
            ("delay", Pick::Delay),
            ("DELAY", Pick::Delay),
            ("  Delay\t", Pick::Delay),
        ] {
            assert_eq!(Pick::parse(s), Some(want), "{s:?}");
        }
        for s in [
            "",
            " ",
            "9",
            "\u{FF19}",
            "10",
            "01",
            "-1",
            "+1",
            "1.0",
            "rollback",
            "delay 1",
            "de lay",
            "ｄｅｌａｙ",
            "d",
            "１２",
            "0x1",
            "一",
        ] {
            assert_eq!(Pick::parse(s), None, "{s:?}");
        }
        for p in [
            Pick::Rollback(0),
            Pick::Rollback(1),
            Pick::Rollback(2),
            Pick::Rollback(8),
            Pick::Delay,
        ] {
            assert_eq!(Pick::parse(&p.token()), Some(p));
        }
    }

    #[test]
    fn a_connection_code_is_never_a_pick() {
        let secret = Secret([0x21; 16]);
        let name = Name::new("t");
        let mk = |side| Code {
            side,
            session_id: 0x5EED_C0DE,
            secret: (side != code::Side::Responder).then_some(secret),
            name,
            nat: crate::nat::NatMark::UNKNOWN,
            candidates: Candidates::from_addrs(&["127.0.0.1:41001".parse().unwrap()]).unwrap(),
            expires: 1_900_000_000,
        };
        let init = code::write_initiator(&mk(code::Side::Initiator)).unwrap();
        let reply = code::write_reply(&mk(code::Side::Responder), &secret).unwrap();
        let spec = code::write_spectate(&mk(code::Side::Spectate), &[9; 32]).unwrap();
        for c in [&init, &reply, &spec] {
            assert_eq!(Pick::parse(c), None, "{c}");
            assert!(c.chars().count() >= code::MIN_CODE_CHARS, "{c}");
        }
        // 選択の文字は最長でも`delay`の5文字。どの接続コードよりもずっと短い。
        assert!(code::MIN_CODE_CHARS > "delay".len() * 8);
    }

    #[test]
    fn the_file_round_trips_and_only_my_pid_counts() {
        for p in [Pick::Rollback(0), Pick::Rollback(2), Pick::Delay] {
            let t = render(4242, p);
            assert_eq!(read_for(t.as_bytes(), 4242), FileRead::Mine(p));
            assert_eq!(
                read_for(t.as_bytes(), 4243),
                FileRead::OtherRun { pid: 4242 }
            );
        }
        for bad in [
            "",
            "pid = 7\r\n",
            "pick = 1\r\n",
            "pid = x\r\npick = 1\r\n",
            "pid = 7\r\npick = 9\r\n",
            "pid = 7\r\npick = rollback\r\n",
            "pid = -7\r\npick = 1\r\n",
            "pid = 7\r\npick = 1\r\npick = 0\r\n",
            "garbage",
        ] {
            assert_eq!(read_for(bad.as_bytes(), 7), FileRead::Unreadable, "{bad:?}");
        }
        assert_eq!(read_for(&[0xFF, 0xFE, 0x00], 7), FileRead::Unreadable);
        assert_eq!(
            read_for(
                "\u{FEFF}# memo\r\npid = 7\r\npick = delay\r\n".as_bytes(),
                7
            ),
            FileRead::Mine(Pick::Delay)
        );
    }

    #[test]
    fn the_ini_shape_has_the_defaults_and_refuses_bad_values() {
        let shape = |t: &str| ini_shape_of_text(t, "netplay").unwrap();
        assert_eq!(
            shape("[netplay]\n"),
            Ok(Shape {
                mode: Mode::Rollback,
                delay: 1
            })
        );
        assert_eq!(
            shape("[netplay]\nmode = delay\ndelay = 0\n"),
            Ok(Shape {
                mode: Mode::Delay,
                delay: 0
            })
        );
        assert_eq!(
            shape("[NetPlay]\nMODE = rollback\nDelay = 0x8\n"),
            Ok(Shape {
                mode: Mode::Rollback,
                delay: 8
            })
        );
        assert_eq!(
            shape("[netplay]\ndelay = AUTO\n"),
            Ok(Shape {
                mode: Mode::Rollback,
                delay: 1
            })
        );
        for (t, key) in [
            ("mode = Rollback", "mode"),
            ("mode = 1", "mode"),
            ("delay = 9", "delay"),
            ("delay = 10", "delay"),
            ("delay = x", "delay"),
            ("delay = 300", "delay"),
            ("delay = autoo", "delay"),
            ("delay =", "delay"),
        ] {
            let e = shape(&format!("[netplay]\n{t}\n")).unwrap_err();
            assert!(e.contains(key), "{t}: {e}");
        }
        assert!(ini_shape_of_text("[netplay\n", "netplay").is_none());
    }

    #[test]
    fn the_ini_delay_is_auto_or_zero_to_eight_and_unwritten_is_auto() {
        use DelayChoice::{Auto, Fixed};
        assert_eq!(ini_delay(None), Ok(Auto), "書かなければ auto");
        for (v, want) in [
            ("auto", Auto),
            (" AUTO ", Auto),
            ("0", Fixed(0)),
            ("3", Fixed(3)),
            ("8", Fixed(8)),
            ("0x5", Fixed(5)),
        ] {
            assert_eq!(ini_delay(Some(v)), Ok(want), "{v:?}");
        }
        for v in ["9", "10", "-1", "", "1.5", "\u{FF11}", "autoo", "300", "x"] {
            let e = ini_delay(Some(v)).unwrap_err();
            assert!(e.contains("delay"), "{v:?}: {e}");
        }
    }
}
