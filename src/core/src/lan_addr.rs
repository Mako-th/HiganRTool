//! LAN対戦のホストのアドレス（`IPv4:ポート`）の入力と解析。
//! メニューの「クライアント」と「観戦」でホストの画面に出ているアドレスをキーボードで打つときに使う。
//! 入力の処理はルーム名やプレイヤー名と同じ`text_field`。全角の数字と記号も半角にして受ける。受ける文字だけが違う（数字・`.`・`:`）。
//! 決定したアドレスはDLLがiniの`[netplay] lan_host`へ書き、次に打つときの初めの値にする。
//! 入力はゲームのスレッドで処理するので確保しない。

use core::net::{Ipv4Addr, SocketAddrV4};

use crate::guard::{self, Scope};
use crate::text_field::{FieldKind, TextBuf, TextInput};
use crate::vpn_net::VpnSet;

/// ポートを省いたときのポート。ホストが待つポートの既定（`bind = auto:17723`）と同じ値にする。
pub const DEFAULT_PORT: u16 = 17723;

/// 入力できる文字数。一番長い`255.255.255.255:65535`が21文字。
pub const ADDR_MAX: usize = 21;

pub fn accepts_char(c: char) -> bool {
    c.is_ascii_digit() || c == '.' || c == ':'
}

/// LAN対戦のホストが申し込みを待つアドレスとポート。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LanAddr {
    pub ip: Ipv4Addr,
    pub port: u16,
}

impl LanAddr {
    pub fn socket(self) -> SocketAddrV4 {
        SocketAddrV4::new(self.ip, self.port)
    }

    /// 入力欄に入れる形にする。ポートが既定の値なら省く。
    pub fn to_buf(self) -> AddrBuf {
        let mut b = AddrBuf::new();
        let mut tmp = [0u8; ADDR_MAX];
        let text = write_addr(&mut tmp, self);
        for c in text.chars() {
            b.push(c);
        }
        b
    }
}

/// `a`を`tmp`に書いて文字列で返す（`192.168.0.2`か`192.168.0.2:19000`）。ポートが既定の値なら省く。
fn write_addr(tmp: &mut [u8; ADDR_MAX], a: LanAddr) -> &str {
    let mut n = 0;
    let mut put = |b: u8| {
        if let Some(s) = tmp.get_mut(n) {
            *s = b;
            n += 1;
        }
    };
    for (i, o) in a.ip.octets().into_iter().enumerate() {
        if i > 0 {
            put(b'.');
        }
        put_decimal(&mut put, u32::from(o));
    }
    if a.port != DEFAULT_PORT {
        put(b':');
        put_decimal(&mut put, u32::from(a.port));
    }
    core::str::from_utf8(tmp.get(..n).unwrap_or(&[])).unwrap_or("")
}

fn put_decimal(put: &mut impl FnMut(u8), mut v: u32) {
    let mut digits = [0u8; 5];
    let mut n = 0;
    loop {
        if let Some(d) = digits.get_mut(n) {
            *d = b'0' + (v % 10) as u8;
        }
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    while n > 0 {
        n -= 1;
        put(digits.get(n).copied().unwrap_or(b'0'));
    }
}

/// `text_field`にアドレスの入力欄の規則を渡すための型。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AddrKind;

impl FieldKind for AddrKind {
    const EMPTY: Self = AddrKind;
    fn accepts(c: char) -> bool {
        accepts_char(c)
    }
}

/// 入力中のアドレス（ASCII）。
pub type AddrBuf = TextBuf<AddrKind, ADDR_MAX>;

impl core::fmt::Debug for AddrBuf {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("AddrBuf").field(&self.as_str()).finish()
    }
}

impl AddrBuf {
    pub fn parse(&self) -> Result<LanAddr, AddrWhy> {
        parse(self.as_str())
    }

    pub fn parse_with(&self, vpn: &VpnSet) -> Result<LanAddr, AddrWhy> {
        parse_with(self.as_str(), vpn)
    }
}

/// 打ったアドレスを受け付けない理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddrWhy {
    Empty,
    /// `192.168.0.2`か`192.168.0.2:17723`の形ではない。
    Form,
    /// ポートが1〜65535ではない。
    Port,
    /// LANのアドレスではない。LANとして受けるのは私設・リンクローカル・自分のPCのVPNのネットワークの中・試験用のloopback。
    NotLan,
}

/// 打ったアドレスを読む。`IPv4`か`IPv4:ポート`。前後の空白は除く。ポートを省いたら`DEFAULT_PORT`。LANの範囲の外は`NotLan`にする。
pub fn parse(s: &str) -> Result<LanAddr, AddrWhy> {
    parse_with(s, &VpnSet::NONE)
}

/// `parse`に自分のPCのVPNのネットワーク`vpn`の中のアドレスも受けるようにしたもの。
pub fn parse_with(s: &str, vpn: &VpnSet) -> Result<LanAddr, AddrWhy> {
    let a = parse_form(s)?;
    let in_lan = guard::reach(core::net::IpAddr::V4(a.ip)).is_some_and(|r| r <= Scope::Lan);
    if in_lan || vpn.find(a.ip).is_some() {
        Ok(a)
    } else {
        Err(AddrWhy::NotLan)
    }
}

/// 形とポートだけを調べる。LANの中かどうかは見ない。
/// iniの`lan_host`を読むときに使う。VPNのアドレスも書かれるが起動時はVPNが接続しているかどうか分からないため。
/// 未指定・マルチキャスト・ブロードキャスト・0.xはどの範囲でも使えないのでここでも`NotLan`にする。
pub fn parse_form(s: &str) -> Result<LanAddr, AddrWhy> {
    let t = s.trim();
    if t.is_empty() {
        return Err(AddrWhy::Empty);
    }
    let (host, port) = match t.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (t, None),
    };
    let ip: Ipv4Addr = host.parse().map_err(|_| AddrWhy::Form)?;
    let port = match port {
        None => DEFAULT_PORT,
        Some(p) => {
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) || p.len() > 5 {
                return Err(AddrWhy::Port);
            }
            match p.parse::<u16>() {
                Ok(v) if v != 0 => v,
                _ => return Err(AddrWhy::Port),
            }
        }
    };
    if guard::reach(core::net::IpAddr::V4(ip)).is_none() {
        return Err(AddrWhy::NotLan);
    }
    Ok(LanAddr { ip, port })
}

/// アドレスの入力欄。
pub type AddrInput = TextInput<AddrBuf>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room_input::Edit;

    fn ip(a: u8, b: u8, c: u8, d: u8) -> Ipv4Addr {
        Ipv4Addr::new(a, b, c, d)
    }

    fn typed(text: &str) -> AddrInput {
        let mut i = AddrInput::default();
        for u in text.encode_utf16() {
            i.feed(u);
        }
        i
    }

    #[test]
    fn the_port_is_optional_and_defaults() {
        assert_eq!(
            parse("192.168.0.2"),
            Ok(LanAddr {
                ip: ip(192, 168, 0, 2),
                port: DEFAULT_PORT
            })
        );
        assert_eq!(
            parse(" 10.0.0.5:19000 "),
            Ok(LanAddr {
                ip: ip(10, 0, 0, 5),
                port: 19000
            })
        );
        assert_eq!(
            parse("169.254.7.9:1").map(|a| a.port),
            Ok(1),
            "ポート 1 は使える"
        );
        assert_eq!(parse("172.16.0.1:65535").map(|a| a.port), Ok(65535));
    }

    #[test]
    fn every_bad_form_says_why() {
        for (text, why) in [
            ("", AddrWhy::Empty),
            ("   ", AddrWhy::Empty),
            ("192.168.0", AddrWhy::Form),
            ("192.168.0.2.1", AddrWhy::Form),
            ("192.168.0.256", AddrWhy::Form),
            ("192.168.0.2:", AddrWhy::Port),
            ("192.168.0.2:0", AddrWhy::Port),
            ("192.168.0.2:65536", AddrWhy::Port),
            ("192.168.0.2:123456", AddrWhy::Port),
            ("192.168.0.2:12:3", AddrWhy::Port),
            ("192.168.0.2:-1", AddrWhy::Port),
            (":17723", AddrWhy::Form),
            ("a.b.c.d", AddrWhy::Form),
            ("8.8.8.8", AddrWhy::NotLan),
            ("100.64.0.1", AddrWhy::NotLan),
            ("203.0.113.5:17723", AddrWhy::NotLan),
            ("0.0.0.0", AddrWhy::NotLan),
            ("255.255.255.255", AddrWhy::NotLan),
            ("224.0.0.1", AddrWhy::NotLan),
        ] {
            assert_eq!(parse(text), Err(why), "{text:?}");
        }
        // 試験のためのloopbackは通す。
        assert!(parse("127.0.0.1:47001").is_ok());
    }

    fn vpn(nets: &[(&str, u8)]) -> VpnSet {
        VpnSet::from_nets(
            nets.iter()
                .map(|(a, p)| crate::vpn_net::Net4::new(a.parse().unwrap(), *p).unwrap()),
        )
    }

    #[test]
    fn an_address_inside_my_vpn_network_is_a_lan_address_and_nothing_else_outside_is() {
        let set = vpn(&[("26.1.2.3", 8), ("25.9.9.9", 8), ("28.7.7.9", 24)]);
        for (text, ok) in [
            ("26.12.34.56", true),
            ("26.0.0.1:19000", true),
            ("25.255.255.254", true),
            ("28.7.7.1", true),
            ("26.0.0.0", false),
            ("26.255.255.255", false),
            ("27.0.0.1", false),
            ("24.255.255.254", false),
            ("28.7.6.1", false),
            ("28.7.8.1", false),
            ("28.7.7.0", false),
            ("28.7.7.255", false),
            ("8.8.8.8", false),
            ("100.64.0.1", false),
            ("192.168.0.2", true),
            ("10.0.0.5:19000", true),
            ("127.0.0.1", true),
        ] {
            let got = parse_with(text, &set);
            assert_eq!(got.is_ok(), ok, "{text}: {got:?}");
            if !ok {
                assert_eq!(got, Err(AddrWhy::NotLan), "{text}");
            }
            // VPNのネットワークがなければ今までどおり私設とloopbackだけ。
            assert_eq!(
                parse(text).is_ok(),
                text.starts_with("192.168.") || text.starts_with("10.") || text.starts_with("127."),
                "{text}"
            );
        }
        // 形とポートの断りは範囲より先。
        assert_eq!(parse_with("26.1.2.3:0", &set), Err(AddrWhy::Port));
        assert_eq!(parse_with("26.1.2", &set), Err(AddrWhy::Form));
        assert_eq!(parse_with("", &set), Err(AddrWhy::Empty));
        // 入力のフィールドから（`AddrBuf::parse_with`）。
        let i = typed("26.1.2.3");
        assert_eq!(i.text().parse(), Err(AddrWhy::NotLan));
        assert_eq!(i.text().parse_with(&set).map(|a| a.port), Ok(DEFAULT_PORT));
    }

    #[test]
    fn the_form_check_keeps_any_usable_address_for_the_ini_and_refuses_the_rest() {
        assert_eq!(parse_form("26.12.34.56:19000").map(|a| a.port), Ok(19000));
        assert_eq!(parse_form("8.8.8.8").map(|a| a.port), Ok(DEFAULT_PORT));
        assert_eq!(
            parse_form("192.168.0.2").map(|a| a.ip),
            Ok(ip(192, 168, 0, 2))
        );
        for (text, why) in [
            ("0.0.0.0", AddrWhy::NotLan),
            ("224.0.0.1", AddrWhy::NotLan),
            ("255.255.255.255", AddrWhy::NotLan),
            ("0.1.2.3", AddrWhy::NotLan),
            ("26.1.2.3:0", AddrWhy::Port),
            ("26.1.2", AddrWhy::Form),
            ("", AddrWhy::Empty),
        ] {
            assert_eq!(parse_form(text), Err(why), "{text:?}");
        }
    }

    #[test]
    fn typing_folds_full_width_and_refuses_other_characters() {
        let i = typed("１９２．１６８．０．２：１９０００");
        assert_eq!(i.text().as_str(), "192.168.0.2:19000");
        assert_eq!(i.text().parse().map(|a| a.port), Ok(19000));
        let mut i = typed("192");
        assert_eq!(i.feed(u16::from(b'x')), Edit::Rejected);
        assert_eq!(i.feed(u16::from(b' ')), Edit::Rejected);
        assert_eq!(i.feed(0x08), Edit::Changed);
        assert_eq!(i.text().as_str(), "19");
        assert_eq!(i.feed(0x0D), Edit::Enter);
        assert_eq!(AddrInput::default().feed(0x08), Edit::Nothing);
    }

    #[test]
    fn typing_stops_at_the_longest_address() {
        let mut i = AddrInput::default();
        for _ in 0..40 {
            i.feed(u16::from(b'1'));
        }
        assert_eq!(i.text().as_str().len(), ADDR_MAX);
        assert_eq!("255.255.255.255:65535".len(), ADDR_MAX);
    }

    #[test]
    fn an_address_round_trips_through_the_input_buffer_and_the_ini_text() {
        for a in [
            LanAddr {
                ip: ip(192, 168, 1, 20),
                port: DEFAULT_PORT,
            },
            LanAddr {
                ip: ip(10, 255, 0, 3),
                port: 19000,
            },
            LanAddr {
                ip: ip(169, 254, 255, 254),
                port: 65535,
            },
        ] {
            let b = a.to_buf();
            assert_eq!(b.parse(), Ok(a), "{}", b.as_str());
        }
        // 既定のポートは書かない。
        let a = LanAddr {
            ip: ip(192, 168, 1, 20),
            port: DEFAULT_PORT,
        };
        assert_eq!(a.to_buf().as_str(), "192.168.1.20");
    }
}
