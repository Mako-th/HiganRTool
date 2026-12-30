//! LAN対戦で2人が接続コードを交換するまでのやりとり。
//! インターネット対戦でルームサーバーがする受け渡しをLANのUDPでする。コードの中身と交換した後の接続（HELLO・鍵の交換）はインターネット対戦と同じ。
//!
//! 対戦:
//! 1. クライアント → ホスト: `Join`（参加の申し込み）
//! 2. ホスト → クライアント: `Offer`（ホストの接続コード）
//! 3. クライアント → ホスト: `Reply`（返答コード）
//! 4. ホスト → クライアント: `ReplyAck`（返答コードを受け取った）
//!
//! 観戦: 観戦者が`Watch`を送り、ホストが`WatchCode`（観戦コード）を返す。
//! ホストが断るときは`Refuse`を返す。返事が来ない間は申し込んだ側が`RETRY_MS`ごとに送り直す。
//!
//! 1通の形（整数はリトルエンディアン）:
//! - マジック`HGLN`（4 B）・バージョン（1 B）・種類（1 B）・申し込みの番号（4 B）・種類ごとの本文
//! - 申し込みの番号は申し込む側が作る乱数。ホストは返事に同じ番号を入れる
//! - コードは長さ（2 B）とASCIIの表示できる文字。`code::MAX_CODE_CHARS`文字まで
//!
//! ゲームの通信（`HGRT`）とは別のソケットを使うので混ざらない。
//! 番号で防ぐのは取り違えと再送の重なりだけ。コードの中の秘密の乱数はLANの中を暗号化せずに渡る。
//!
//! `Host`・`Client`・`Watcher`は次に何をするかを決めて返すだけ。ソケットの読み書きと時計（ms）は呼び手（DLLの`lan_link`）が持つ。

use core::net::{Ipv4Addr, SocketAddrV4};

use crate::code::MAX_CODE_CHARS;

pub const MAGIC: [u8; 4] = *b"HGLN";
/// このやりとりのバージョン。ゲームの通信の`PROTO_VER`とは別。このやりとりの形を変えたときだけ上げる。
pub const LAN_VER: u8 = 1;
const HEADER_LEN: usize = 10;

const K_JOIN: u8 = 1;
const K_OFFER: u8 = 2;
const K_REPLY: u8 = 3;
const K_REPLY_ACK: u8 = 4;
const K_WATCH: u8 = 5;
const K_WATCH_CODE: u8 = 6;
const K_REFUSE: u8 = 7;

/// 返事が来ないときに送り直す間隔（ms）。
pub const RETRY_MS: u64 = 500;
/// クライアントが`Offer`を待つ上限（ms）。
pub const CLIENT_WAIT_OFFER_MS: u64 = 10_000;
/// クライアントが`ReplyAck`を待つ上限（ms）。
pub const CLIENT_WAIT_ACK_MS: u64 = 10_000;
/// 観戦者が返事を待つ上限（ms）。
pub const WATCH_WAIT_MS: u64 = 10_000;
/// ホストが申し込みを受けてから自分の接続コードを用意するまでの上限（ms）。この間にゲームのネットワークを開く。
pub const HOST_WAIT_OFFER_MS: u64 = 15_000;
/// ホストが`Offer`を送ってから`Reply`を待つ上限（ms）。過ぎたら次の人を待つ。途中でやめた人や間違えて申し込んだ人がいても待機を続けられるようにするため。
pub const HOST_WAIT_REPLY_MS: u64 = 30_000;

/// 断る理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// もう別の人が参加している。受けるのは先着1人。
    Busy,
    /// 観戦を申し込まれたが対戦がまだ始まっていない。観戦コードは対戦の接続ができてから作れる。
    NotYet,
    /// 観戦を受けない設定（`[spectate] enable = 0`）か、観戦の用意ができていない。
    WatchOff,
    /// 通信のバージョンが違う。`theirs`は断る側（ホスト）のバージョン。受け取った側から見て相手の値になる。
    OtherVersion { theirs: u8 },
    /// ビルドが違う。`theirs`は断る側のビルドの識別。
    OtherBuild { theirs: u32 },
}

impl Why {
    fn code(self) -> (u8, u32) {
        match self {
            Why::Busy => (1, 0),
            Why::NotYet => (2, 0),
            Why::WatchOff => (3, 0),
            Why::OtherVersion { theirs } => (4, u32::from(theirs)),
            Why::OtherBuild { theirs } => (5, theirs),
        }
    }

    fn from_code(c: u8, arg: u32) -> Option<Why> {
        Some(match c {
            1 => Why::Busy,
            2 => Why::NotYet,
            3 => Why::WatchOff,
            4 => Why::OtherVersion {
                theirs: u8::try_from(arg).ok()?,
            },
            5 => Why::OtherBuild { theirs: arg },
            _ => return None,
        })
    }
}

/// 1通の中身。`id`は申し込みの番号、`proto`と`build`は申し込む側の通信のバージョンとビルドの識別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Msg<'a> {
    Join { id: u32, proto: u8, build: u32 },
    Offer { id: u32, code: &'a str },
    Reply { id: u32, code: &'a str },
    ReplyAck { id: u32 },
    Watch { id: u32, proto: u8, build: u32 },
    WatchCode { id: u32, code: &'a str },
    Refuse { id: u32, why: Why },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    TooShort,
    BadMagic,
    /// このやりとりのバージョンが違う。値は相手のバージョン。
    BadVersion(u8),
    BadKind(u8),
    BadLength,
    /// コードにASCIIの表示できる文字以外があるか、`MAX_CODE_CHARS`より長い。
    BadText,
    BadReason,
}

fn header(out: &mut Vec<u8>, kind: u8, id: u32) {
    out.extend_from_slice(&MAGIC);
    out.push(LAN_VER);
    out.push(kind);
    out.extend_from_slice(&id.to_le_bytes());
}

/// 1通を作る。コードが長すぎるかASCIIの表示できる文字以外を含むときは`None`。
pub fn encode(msg: &Msg<'_>) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(HEADER_LEN + 2 + MAX_CODE_CHARS);
    let text = |out: &mut Vec<u8>, code: &str| -> Option<()> {
        if code.len() > MAX_CODE_CHARS || !code.bytes().all(|b| b.is_ascii_graphic()) {
            return None;
        }
        out.extend_from_slice(&u16::try_from(code.len()).ok()?.to_le_bytes());
        out.extend_from_slice(code.as_bytes());
        Some(())
    };
    match *msg {
        Msg::Join { id, proto, build } => {
            header(&mut out, K_JOIN, id);
            out.push(proto);
            out.extend_from_slice(&build.to_le_bytes());
        }
        Msg::Watch { id, proto, build } => {
            header(&mut out, K_WATCH, id);
            out.push(proto);
            out.extend_from_slice(&build.to_le_bytes());
        }
        Msg::Offer { id, code } => {
            header(&mut out, K_OFFER, id);
            text(&mut out, code)?;
        }
        Msg::Reply { id, code } => {
            header(&mut out, K_REPLY, id);
            text(&mut out, code)?;
        }
        Msg::WatchCode { id, code } => {
            header(&mut out, K_WATCH_CODE, id);
            text(&mut out, code)?;
        }
        Msg::ReplyAck { id } => header(&mut out, K_REPLY_ACK, id),
        Msg::Refuse { id, why } => {
            header(&mut out, K_REFUSE, id);
            let (c, arg) = why.code();
            out.push(c);
            out.extend_from_slice(&arg.to_le_bytes());
        }
    }
    Some(out)
}

/// 1通を読む。本文の長さが種類と過不足なく合わなければ誤りにする。
pub fn decode(bytes: &[u8]) -> Result<Msg<'_>, DecodeError> {
    if bytes.len() < HEADER_LEN {
        return Err(DecodeError::TooShort);
    }
    if !bytes.starts_with(&MAGIC) {
        return Err(DecodeError::BadMagic);
    }
    if bytes[4] != LAN_VER {
        return Err(DecodeError::BadVersion(bytes[4]));
    }
    let kind = bytes[5];
    let id = u32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]);
    let body = &bytes[HEADER_LEN..];
    fn version_body(body: &[u8]) -> Result<(u8, u32), DecodeError> {
        match body {
            [p, b0, b1, b2, b3] => Ok((*p, u32::from_le_bytes([*b0, *b1, *b2, *b3]))),
            _ => Err(DecodeError::BadLength),
        }
    }
    fn text(body: &[u8]) -> Result<&str, DecodeError> {
        let [l0, l1, rest @ ..] = body else {
            return Err(DecodeError::BadLength);
        };
        let len = usize::from(u16::from_le_bytes([*l0, *l1]));
        if rest.len() != len {
            return Err(DecodeError::BadLength);
        }
        if len > MAX_CODE_CHARS || !rest.iter().all(u8::is_ascii_graphic) {
            return Err(DecodeError::BadText);
        }
        core::str::from_utf8(rest).map_err(|_| DecodeError::BadText)
    }
    match kind {
        K_JOIN => {
            let (proto, build) = version_body(body)?;
            Ok(Msg::Join { id, proto, build })
        }
        K_WATCH => {
            let (proto, build) = version_body(body)?;
            Ok(Msg::Watch { id, proto, build })
        }
        K_OFFER => Ok(Msg::Offer {
            id,
            code: text(body)?,
        }),
        K_REPLY => Ok(Msg::Reply {
            id,
            code: text(body)?,
        }),
        K_WATCH_CODE => Ok(Msg::WatchCode {
            id,
            code: text(body)?,
        }),
        K_REPLY_ACK => {
            if body.is_empty() {
                Ok(Msg::ReplyAck { id })
            } else {
                Err(DecodeError::BadLength)
            }
        }
        K_REFUSE => match body {
            [c, a0, a1, a2, a3] => {
                let why = Why::from_code(*c, u32::from_le_bytes([*a0, *a1, *a2, *a3]))
                    .ok_or(DecodeError::BadReason)?;
                Ok(Msg::Refuse { id, why })
            }
            _ => Err(DecodeError::BadLength),
        },
        k => Err(DecodeError::BadKind(k)),
    }
}

/// 自分の通信のバージョンとビルドの識別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ver {
    pub proto: u8,
    pub build: u32,
}

impl Ver {
    /// 申し込んだ側の値が自分と違えば断る理由を返す。両方違うときは通信のバージョンの方を返す。
    /// 理由に入れるのは自分（断る側）の値。申し込んだ側の画面に「相手のバージョン」として出る。
    pub fn check(self, proto: u8, build: u32) -> Option<Why> {
        if proto != self.proto {
            Some(Why::OtherVersion { theirs: self.proto })
        } else if build != self.build {
            Some(Why::OtherBuild { theirs: self.build })
        } else {
            None
        }
    }
}

// ---- ホスト ----

/// 呼び手（ソケットを持つ側）がすること。
/// `via`は受付用受信ソケットの番号で、`Host::on_datagram`に渡されたもの。返事は申し込みを受けたのと同じソケットから送る。
/// 有線と無線の両方があるPCでは相手に届く自分のアドレスが相手ごとに違う。申し込む側は`connect`済みで、ほかのアドレスから来た返事を受け取らない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostAct {
    Send {
        to: SocketAddrV4,
        via: usize,
        bytes: Vec<u8>,
    },
    /// 参加の申し込みを受けた。ソケット`via`のアドレスでゲームのネットワークを開き、接続コードを作って`Host::offer_ready`へ渡す。
    Accepted { src: SocketAddrV4, via: usize },
    /// 返答コードが届いた。読んで接続を始める。1人の参加者につき1回だけ返す。
    DeliverReply { code: String },
    /// 観戦コードを頼まれた。用意できたら`Host::watch_code_ready`、できなければ`Host::watch_refused`を呼ぶ。
    WatchWanted {
        src: SocketAddrV4,
        id: u32,
        via: usize,
    },
    /// 返答コードが上限までに届かなかった。待機へ戻ったので次の参加者を受けられる。
    Rewait,
    /// 接続コードが上限までに用意できなかった（ゲームのネットワークを開けないなど）。このホストは終わり。
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HostState {
    /// 参加者を待っている。
    Waiting,
    /// 参加者を受けた。呼び手が接続コードを用意するのを待っている。
    Opening {
        src: SocketAddrV4,
        via: usize,
        id: u32,
        since: u64,
    },
    /// `Offer`を送った。返答コードを待っている。
    Offered {
        src: SocketAddrV4,
        via: usize,
        id: u32,
        code: String,
        since: u64,
    },
    /// 返答コードを呼び手へ渡し、`ReplyAck`を送った。
    Replied { src: SocketAddrV4, id: u32 },
    /// 対戦の接続ができた。観戦の申し込みを受けられる。
    Linked,
    /// 接続コードを用意できずに終わった。
    Dead,
}

/// 同じIPへ観戦コードを渡す間隔の下限（ms）。間隔の中の申し込みには何も返さない。
/// 観戦コードは申し込みより大きい。送信元を偽った申し込みで別のPCへ大量に送らされるのを抑える。
/// 観戦者は`WATCH_WAIT_MS`の間`RETRY_MS`ごとに送り直すので、返事が失われてもその間に4回は渡せる。
pub const WATCH_PER_IP_MS: u64 = 2_000;
/// ホスト全体で1秒間に観戦コードを渡す数の上限。LANの中の観戦者が同時に申し込む数を見込んだ。
pub const WATCH_PER_SEC: u32 = 4;
/// 観戦コードを渡したIPを覚える数。いっぱいになったら最も古いものを忘れる。
const WATCH_SEEN_MAX: usize = 16;

/// ホストの側。申し込みを受けるのは先着1人。
#[derive(Debug, Clone)]
pub struct Host {
    me: Ver,
    state: HostState,
    /// 観戦の申し込みを受ける設定かどうか。
    watch_ok: bool,
    /// 返答コードを待つ上限（ms）。
    reply_wait: u64,
    /// 観戦コードを渡したIPと時刻。`WATCH_PER_IP_MS`の判定に使う。
    watch_seen: [Option<(Ipv4Addr, u64)>; WATCH_SEEN_MAX],
    /// 今の1秒の始まりの時刻とその間に観戦コードを渡した数。`WATCH_PER_SEC`の判定に使う。
    watch_window: (u64, u32),
    watch_dropped: u32,
}

fn send(to: SocketAddrV4, via: usize, msg: &Msg<'_>) -> Option<HostAct> {
    encode(msg).map(|bytes| HostAct::Send { to, via, bytes })
}

impl Host {
    pub fn new(me: Ver, watch_ok: bool) -> Host {
        Host {
            me,
            state: HostState::Waiting,
            watch_ok,
            reply_wait: HOST_WAIT_REPLY_MS,
            watch_seen: [None; WATCH_SEEN_MAX],
            watch_window: (0, 0),
            watch_dropped: 0,
        }
    }

    /// 返答コードを待つ上限を替える。検査で待機へ戻る所まで実時間で動かすため。
    pub fn with_reply_wait(mut self, ms: u64) -> Host {
        self.reply_wait = ms;
        self
    }

    /// 参加者を受けた後かどうか。受けた後はほかの人の参加を断る。
    pub fn is_taken(&self) -> bool {
        !matches!(self.state, HostState::Waiting)
    }

    /// 渡す間隔と数の上限（`WATCH_PER_IP_MS`・`WATCH_PER_SEC`）を超えたので観戦コードを渡さなかった申し込みの数。
    pub fn watch_dropped(&self) -> u32 {
        self.watch_dropped
    }

    /// ソケット`via`で受けた1通を処理する。読めない通信は無視する。
    pub fn on_datagram(
        &mut self,
        src: SocketAddrV4,
        via: usize,
        bytes: &[u8],
        now: u64,
    ) -> Vec<HostAct> {
        let Ok(msg) = decode(bytes) else {
            return Vec::new();
        };
        let mut acts = Vec::new();
        match msg {
            Msg::Join { id, proto, build } => {
                if let Some(why) = self.me.check(proto, build) {
                    acts.extend(send(src, via, &Msg::Refuse { id, why }));
                    return acts;
                }
                match &self.state {
                    HostState::Waiting => {
                        self.state = HostState::Opening {
                            src,
                            via,
                            id,
                            since: now,
                        };
                        acts.push(HostAct::Accepted { src, via });
                    }
                    // 同じ参加者の再送。コードを送った後なら`Offer`が失われたとみなしてもう一度送る。
                    HostState::Opening { src: s, id: i, .. } if *s == src && *i == id => {}
                    HostState::Offered {
                        src: s,
                        id: i,
                        code,
                        ..
                    } if *s == src && *i == id => {
                        acts.extend(send(src, via, &Msg::Offer { id, code }));
                    }
                    // 同じIPから別の番号で来たら、取りやめてやり直した同じPCとみなして前の申し込みと置き換える（ソケットを開き直すとポートも変わる）。
                    // 置き換えるのは返答コードを受け取る前だけ。用意した接続コードはまだ使われていないのでそのまま渡す。
                    HostState::Opening { src: s, since, .. } if s.ip() == src.ip() => {
                        self.state = HostState::Opening {
                            src,
                            via,
                            id,
                            since: *since,
                        };
                    }
                    HostState::Offered { src: s, code, .. } if s.ip() == src.ip() => {
                        acts.extend(send(src, via, &Msg::Offer { id, code }));
                        self.state = HostState::Offered {
                            src,
                            via,
                            id,
                            code: code.clone(),
                            since: now,
                        };
                    }
                    _ => acts.extend(send(src, via, &Msg::Refuse { id, why: Why::Busy })),
                }
            }
            Msg::Reply { id, code } => match &self.state {
                HostState::Offered { src: s, id: i, .. } if *s == src && *i == id => {
                    self.state = HostState::Replied { src, id };
                    acts.push(HostAct::DeliverReply {
                        code: code.to_string(),
                    });
                    acts.extend(send(src, via, &Msg::ReplyAck { id }));
                }
                // `ReplyAck`が失われてクライアントが送り直した。呼び手へはもう渡してあるので`ReplyAck`だけを返す。
                HostState::Replied { src: s, id: i } if *s == src && *i == id => {
                    acts.extend(send(src, via, &Msg::ReplyAck { id }));
                }
                _ => {}
            },
            Msg::Watch { id, proto, build } => {
                if let Some(why) = self.me.check(proto, build) {
                    acts.extend(send(src, via, &Msg::Refuse { id, why }));
                } else if !self.watch_ok {
                    acts.extend(send(
                        src,
                        via,
                        &Msg::Refuse {
                            id,
                            why: Why::WatchOff,
                        },
                    ));
                } else if self.state == HostState::Linked {
                    if self.watch_allowed(*src.ip(), now) {
                        acts.push(HostAct::WatchWanted { src, id, via });
                    } else {
                        self.watch_dropped = self.watch_dropped.saturating_add(1);
                    }
                } else {
                    acts.extend(send(
                        src,
                        via,
                        &Msg::Refuse {
                            id,
                            why: Why::NotYet,
                        },
                    ));
                }
            }
            // クライアントと観戦者が受ける種類。ホストには来ない。
            Msg::Offer { .. }
            | Msg::ReplyAck { .. }
            | Msg::WatchCode { .. }
            | Msg::Refuse { .. } => {}
        }
        acts
    }

    /// `ip`へ観戦コードを今渡してよいかどうか。よければ渡したものとして記録する。
    fn watch_allowed(&mut self, ip: Ipv4Addr, now: u64) -> bool {
        let recent = |t: u64| now.saturating_sub(t) < WATCH_PER_IP_MS;
        if self
            .watch_seen
            .iter()
            .flatten()
            .any(|(i, t)| *i == ip && recent(*t))
        {
            return false;
        }
        if now.saturating_sub(self.watch_window.0) >= 1_000 {
            self.watch_window = (now, 0);
        }
        if self.watch_window.1 >= WATCH_PER_SEC {
            return false;
        }
        self.watch_window.1 = self.watch_window.1.saturating_add(1);
        // 書く場所は同じIPの枠・空きの枠・最も古い枠の順に選ぶ。
        let slot = self
            .watch_seen
            .iter()
            .position(|e| e.is_some_and(|(i, _)| i == ip))
            .or_else(|| self.watch_seen.iter().position(Option::is_none))
            .or_else(|| {
                self.watch_seen
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, e)| e.map_or(0, |(_, t)| t))
                    .map(|(n, _)| n)
            });
        if let Some(e) = slot.and_then(|n| self.watch_seen.get_mut(n)) {
            *e = Some((ip, now));
        }
        true
    }

    /// `Accepted`の後に接続コードを用意できたら呼ぶ。参加者へ`Offer`を送る。
    pub fn offer_ready(&mut self, code: &str, now: u64) -> Vec<HostAct> {
        let HostState::Opening { src, via, id, .. } = self.state else {
            return Vec::new();
        };
        let acts: Vec<HostAct> = send(src, via, &Msg::Offer { id, code })
            .into_iter()
            .collect();
        self.state = HostState::Offered {
            src,
            via,
            id,
            code: code.to_string(),
            since: now,
        };
        acts
    }

    /// 対戦の接続ができたら呼ぶ。これより後は観戦の申し込みを受ける。
    pub fn linked(&mut self) {
        if !matches!(self.state, HostState::Dead) {
            self.state = HostState::Linked;
        }
    }

    /// `WatchWanted`の後に観戦コードを用意できたら呼ぶ。`src`・`id`・`via`には`WatchWanted`の値を渡す。
    pub fn watch_code_ready(
        &self,
        src: SocketAddrV4,
        id: u32,
        via: usize,
        code: &str,
    ) -> Vec<HostAct> {
        send(src, via, &Msg::WatchCode { id, code })
            .into_iter()
            .collect()
    }

    /// `WatchWanted`の後に観戦コードを出せないときに呼ぶ（観戦の用意がない・ホストの役ではないなど）。
    pub fn watch_refused(&self, src: SocketAddrV4, id: u32, via: usize, why: Why) -> Vec<HostAct> {
        send(src, via, &Msg::Refuse { id, why })
            .into_iter()
            .collect()
    }

    /// `Accepted`の相手を呼び手が受けられないときに呼ぶ。相手を断って待機へ戻る。
    /// 例えばゲームのネットワークが別のアドレスで開いたままだとその相手には届かないことがある。
    pub fn refuse_taken(&mut self) -> Vec<HostAct> {
        let HostState::Opening { src, via, id, .. } = self.state else {
            return Vec::new();
        };
        self.state = HostState::Waiting;
        send(src, via, &Msg::Refuse { id, why: Why::Busy })
            .into_iter()
            .collect()
    }

    /// 待つ上限を過ぎていないかを見る。過ぎたときに1回だけ`TimedOut`（終わり）か`Rewait`（待機へ戻った）を返す。
    pub fn tick(&mut self, now: u64) -> Vec<HostAct> {
        match &self.state {
            HostState::Opening { since, .. } if now.saturating_sub(*since) > HOST_WAIT_OFFER_MS => {
                self.state = HostState::Dead;
                vec![HostAct::TimedOut]
            }
            HostState::Offered { since, .. } if now.saturating_sub(*since) > self.reply_wait => {
                self.state = HostState::Waiting;
                vec![HostAct::Rewait]
            }
            _ => Vec::new(),
        }
    }
}

// ---- クライアント ----

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientAct {
    /// ホストへ送る。
    Send(Vec<u8>),
    /// ホストの接続コードが届いた。読んで返答コードを作り、`Client::reply_ready`へ渡す。1回だけ返す。
    DeliverOffer { code: String },
    /// ホストが返答コードを受け取った。
    Done,
    /// ホストが断った。
    Refused(Why),
    /// 待つ上限を過ぎた。値はどこで待っていたか。
    TimedOut(ClientStage),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientStage {
    /// `Offer`が来ない。
    Offer,
    /// `ReplyAck`が来ない。
    Ack,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClientState {
    Joining {
        since: u64,
        last: u64,
    },
    /// ホストの接続コードを呼び手へ渡した。呼び手が返答コードを作るのを待っている。
    Offered,
    Replying {
        code: String,
        since: u64,
        last: u64,
    },
    Done,
    Dead,
}

/// 参加する側（クライアント）。
#[derive(Debug, Clone)]
pub struct Client {
    me: Ver,
    id: u32,
    state: ClientState,
}

impl Client {
    /// `id`は申し込みの番号。呼び手が乱数で作る。待つ時間は`now`から数える。最初の申し込みは`start`が返す。
    pub fn new(me: Ver, id: u32, now: u64) -> Client {
        Client {
            me,
            id,
            state: ClientState::Joining {
                since: now,
                last: now,
            },
        }
    }

    fn join_bytes(&self) -> Option<Vec<u8>> {
        encode(&Msg::Join {
            id: self.id,
            proto: self.me.proto,
            build: self.me.build,
        })
    }

    pub fn start(&self) -> Vec<ClientAct> {
        self.join_bytes().map(ClientAct::Send).into_iter().collect()
    }

    pub fn on_datagram(&mut self, bytes: &[u8]) -> Vec<ClientAct> {
        let Ok(msg) = decode(bytes) else {
            return Vec::new();
        };
        let mut acts = Vec::new();
        match msg {
            Msg::Offer { id, code } if id == self.id => {
                if matches!(self.state, ClientState::Joining { .. }) {
                    self.state = ClientState::Offered;
                    acts.push(ClientAct::DeliverOffer {
                        code: code.to_string(),
                    });
                }
            }
            Msg::ReplyAck { id } if id == self.id => {
                if matches!(self.state, ClientState::Replying { .. }) {
                    self.state = ClientState::Done;
                    acts.push(ClientAct::Done);
                }
            }
            Msg::Refuse { id, why } if id == self.id => {
                if matches!(
                    self.state,
                    ClientState::Joining { .. }
                        | ClientState::Offered
                        | ClientState::Replying { .. }
                ) {
                    self.state = ClientState::Dead;
                    acts.push(ClientAct::Refused(why));
                }
            }
            _ => {}
        }
        acts
    }

    /// 返答コードを作れたら呼ぶ。`ReplyAck`が来るまで`tick`が送り直す。
    pub fn reply_ready(&mut self, code: &str, now: u64) -> Vec<ClientAct> {
        if !matches!(self.state, ClientState::Offered) {
            return Vec::new();
        }
        let bytes = encode(&Msg::Reply { id: self.id, code });
        self.state = ClientState::Replying {
            code: code.to_string(),
            since: now,
            last: now,
        };
        bytes.map(ClientAct::Send).into_iter().collect()
    }

    pub fn tick(&mut self, now: u64) -> Vec<ClientAct> {
        let mut acts = Vec::new();
        match &mut self.state {
            ClientState::Joining { since, last } => {
                if now.saturating_sub(*since) > CLIENT_WAIT_OFFER_MS {
                    self.state = ClientState::Dead;
                    acts.push(ClientAct::TimedOut(ClientStage::Offer));
                } else if now.saturating_sub(*last) >= RETRY_MS {
                    *last = now;
                    let id = self.id;
                    let me = self.me;
                    acts.extend(
                        encode(&Msg::Join {
                            id,
                            proto: me.proto,
                            build: me.build,
                        })
                        .map(ClientAct::Send),
                    );
                }
            }
            ClientState::Replying { code, since, last } => {
                if now.saturating_sub(*since) > CLIENT_WAIT_ACK_MS {
                    self.state = ClientState::Dead;
                    acts.push(ClientAct::TimedOut(ClientStage::Ack));
                } else if now.saturating_sub(*last) >= RETRY_MS {
                    *last = now;
                    acts.extend(encode(&Msg::Reply { id: self.id, code }).map(ClientAct::Send));
                }
            }
            ClientState::Offered | ClientState::Done | ClientState::Dead => {}
        }
        acts
    }
}

// ---- 観戦 ----

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatcherAct {
    Send(Vec<u8>),
    /// 観戦コードが届いた。1回だけ返す。
    DeliverCode {
        code: String,
    },
    Refused(Why),
    TimedOut,
}

/// 観戦する側。ホストへ申し込んで観戦コードを受け取るまで。
#[derive(Debug, Clone)]
pub struct Watcher {
    me: Ver,
    id: u32,
    since: u64,
    last: u64,
    finished: bool,
}

impl Watcher {
    pub fn new(me: Ver, id: u32, now: u64) -> Watcher {
        Watcher {
            me,
            id,
            since: now,
            last: now,
            finished: false,
        }
    }

    fn bytes(&self) -> Option<Vec<u8>> {
        encode(&Msg::Watch {
            id: self.id,
            proto: self.me.proto,
            build: self.me.build,
        })
    }

    pub fn start(&self) -> Vec<WatcherAct> {
        self.bytes().map(WatcherAct::Send).into_iter().collect()
    }

    pub fn on_datagram(&mut self, bytes: &[u8]) -> Vec<WatcherAct> {
        if self.finished {
            return Vec::new();
        }
        match decode(bytes) {
            Ok(Msg::WatchCode { id, code }) if id == self.id => {
                self.finished = true;
                vec![WatcherAct::DeliverCode {
                    code: code.to_string(),
                }]
            }
            Ok(Msg::Refuse { id, why }) if id == self.id => {
                self.finished = true;
                vec![WatcherAct::Refused(why)]
            }
            _ => Vec::new(),
        }
    }

    pub fn tick(&mut self, now: u64) -> Vec<WatcherAct> {
        if self.finished {
            return Vec::new();
        }
        if now.saturating_sub(self.since) > WATCH_WAIT_MS {
            self.finished = true;
            return vec![WatcherAct::TimedOut];
        }
        if now.saturating_sub(self.last) >= RETRY_MS {
            self.last = now;
            return self.bytes().map(WatcherAct::Send).into_iter().collect();
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: Ver = Ver { proto: 7, build: 0 };

    fn addr(last: u8, port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(core::net::Ipv4Addr::new(192, 168, 7, last), port)
    }

    fn code(c: char, n: usize) -> String {
        core::iter::repeat_n(c, n).collect()
    }

    fn msgs() -> Vec<Msg<'static>> {
        vec![
            Msg::Join {
                id: 0xDEAD_BEEF,
                proto: 7,
                build: 411_272,
            },
            Msg::Watch {
                id: 1,
                proto: 7,
                build: 0,
            },
            Msg::Offer {
                id: 2,
                code: "AbC-_123",
            },
            Msg::Reply { id: 3, code: "z" },
            Msg::WatchCode { id: 4, code: "Q9~" },
            Msg::ReplyAck { id: u32::MAX },
            Msg::Refuse {
                id: 5,
                why: Why::Busy,
            },
            Msg::Refuse {
                id: 6,
                why: Why::NotYet,
            },
            Msg::Refuse {
                id: 7,
                why: Why::WatchOff,
            },
            Msg::Refuse {
                id: 8,
                why: Why::OtherVersion { theirs: 6 },
            },
            Msg::Refuse {
                id: 9,
                why: Why::OtherBuild { theirs: 123_456 },
            },
        ]
    }

    #[test]
    fn every_message_round_trips() {
        for m in msgs() {
            let b = encode(&m).unwrap();
            assert_eq!(decode(&b), Ok(m), "{m:?}");
        }
        // 長さの上限ちょうどのコード。
        let long = code('A', MAX_CODE_CHARS);
        let m = Msg::Offer { id: 1, code: &long };
        let b = encode(&m).unwrap();
        assert_eq!(decode(&b), Ok(m));
        assert!(b.len() <= crate::wire::MAX_DATAGRAM, "{}", b.len());
    }

    #[test]
    fn truncated_padded_and_bad_messages_are_refused() {
        for m in msgs() {
            let b = encode(&m).unwrap();
            for cut in 0..b.len() {
                assert!(decode(&b[..cut]).is_err(), "{m:?} を {cut} B で切った");
            }
            // 0を足すと文字の検査でも断られる。長さの検査だけで断られることを見るため表示できる文字も足す。
            for pad in [0u8, b'A'] {
                let mut more = b.clone();
                more.push(pad);
                assert!(decode(&more).is_err(), "{m:?} に {pad} を 1 B 足した");
            }
        }
        let ok = encode(&Msg::ReplyAck { id: 1 }).unwrap();
        let mut bad = ok.clone();
        bad[0] = b'X';
        assert_eq!(decode(&bad), Err(DecodeError::BadMagic));
        let mut bad = ok.clone();
        bad[4] = LAN_VER + 1;
        assert_eq!(decode(&bad), Err(DecodeError::BadVersion(LAN_VER + 1)));
        let mut bad = ok.clone();
        bad[5] = 99;
        assert_eq!(decode(&bad), Err(DecodeError::BadKind(99)));
        let mut refuse = encode(&Msg::Refuse {
            id: 1,
            why: Why::Busy,
        })
        .unwrap();
        refuse[HEADER_LEN] = 77;
        assert_eq!(decode(&refuse), Err(DecodeError::BadReason));
        // 通信のバージョンは1バイトなので256以上の値は誤りにする。
        let mut refuse = encode(&Msg::Refuse {
            id: 1,
            why: Why::OtherVersion { theirs: 1 },
        })
        .unwrap();
        refuse[HEADER_LEN + 1 + 1] = 1;
        assert_eq!(decode(&refuse), Err(DecodeError::BadReason));
        // ゲームの通信（`HGRT`）は読まない。
        assert!(decode(b"HGRT\x07\x01").is_err());
    }

    #[test]
    fn code_text_must_be_short_printable_ascii() {
        assert!(
            encode(&Msg::Offer {
                id: 1,
                code: &code('A', MAX_CODE_CHARS + 1)
            })
            .is_none()
        );
        for bad in ["a b", "日本語", "tab\there", "line\nfeed", "nul\0"] {
            assert!(
                encode(&Msg::Reply { id: 1, code: bad }).is_none(),
                "{bad:?}"
            );
        }
        // 長さのフィールドが本文と合わない・表示できない文字がある・上限より長い。
        let mut b = encode(&Msg::Offer { id: 1, code: "abc" }).unwrap();
        b[HEADER_LEN] = 4;
        assert_eq!(decode(&b), Err(DecodeError::BadLength));
        let mut b = encode(&Msg::Offer { id: 1, code: "abc" }).unwrap();
        b[HEADER_LEN + 2] = b' ';
        assert_eq!(decode(&b), Err(DecodeError::BadText));
        let mut b = encode(&Msg::Offer { id: 1, code: "abc" }).unwrap();
        b[HEADER_LEN + 2] = 0xC3;
        assert_eq!(decode(&b), Err(DecodeError::BadText));
        let big = {
            let mut v = Vec::new();
            header(&mut v, K_OFFER, 1);
            let n = MAX_CODE_CHARS + 1;
            v.extend_from_slice(&u16::try_from(n).unwrap().to_le_bytes());
            v.extend(core::iter::repeat_n(b'A', n));
            v
        };
        assert_eq!(decode(&big), Err(DecodeError::BadText));
    }

    fn join(id: u32) -> Vec<u8> {
        encode(&Msg::Join {
            id,
            proto: ME.proto,
            build: ME.build,
        })
        .unwrap()
    }

    fn sent(acts: &[HostAct]) -> Vec<(SocketAddrV4, Msg<'_>)> {
        acts.iter()
            .filter_map(|a| match a {
                HostAct::Send { to, bytes, .. } => Some((*to, decode(bytes).unwrap())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_host_takes_the_first_joiner_only_and_repeats_its_answers() {
        let mut h = Host::new(ME, true);
        let (a, b) = (addr(10, 50000), addr(11, 50001));
        assert!(!h.is_taken());
        assert_eq!(
            h.on_datagram(a, 0, &join(100), 0),
            vec![HostAct::Accepted { src: a, via: 0 }]
        );
        assert!(h.is_taken());
        // 用意中の再送は何も返さない。
        assert!(h.on_datagram(a, 0, &join(100), 500).is_empty());
        // 2人目は断る。
        let acts = h.on_datagram(b, 0, &join(200), 600);
        assert_eq!(
            sent(&acts),
            vec![(
                b,
                Msg::Refuse {
                    id: 200,
                    why: Why::Busy
                }
            )]
        );
        // コードを返す。
        let acts = h.offer_ready("OFFERCODE", 800);
        assert_eq!(
            sent(&acts),
            vec![(
                a,
                Msg::Offer {
                    id: 100,
                    code: "OFFERCODE"
                }
            )]
        );
        // 失われた返事の分、再送に同じコードを返す。
        let acts = h.on_datagram(a, 0, &join(100), 1300);
        assert_eq!(
            sent(&acts),
            vec![(
                a,
                Msg::Offer {
                    id: 100,
                    code: "OFFERCODE"
                }
            )]
        );
    }

    #[test]
    fn a_reply_is_delivered_once_and_only_from_the_joiner() {
        let mut h = Host::new(ME, true);
        let (a, b) = (addr(10, 50000), addr(11, 50001));
        h.on_datagram(a, 0, &join(100), 0);
        h.offer_ready("OFFERCODE", 10);
        let reply = |id| {
            encode(&Msg::Reply {
                id,
                code: "REPLYCODE",
            })
            .unwrap()
        };
        // 別のアドレス・別の番号の返すコードは読まない。
        assert!(h.on_datagram(b, 0, &reply(100), 20).is_empty());
        assert!(h.on_datagram(a, 0, &reply(999), 20).is_empty());
        let acts = h.on_datagram(a, 0, &reply(100), 30);
        assert_eq!(
            acts.iter()
                .filter(|a| matches!(a, HostAct::DeliverReply { .. }))
                .count(),
            1
        );
        assert!(acts.contains(&HostAct::DeliverReply {
            code: "REPLYCODE".to_string()
        }));
        assert_eq!(sent(&acts), vec![(a, Msg::ReplyAck { id: 100 })]);
        // 確認が失われて送り直されても、渡し直さず確認だけ返す。
        let acts = h.on_datagram(a, 0, &reply(100), 530);
        assert!(
            !acts
                .iter()
                .any(|a| matches!(a, HostAct::DeliverReply { .. }))
        );
        assert_eq!(sent(&acts), vec![(a, Msg::ReplyAck { id: 100 })]);
    }

    #[test]
    fn a_different_version_or_build_is_refused_before_anything_starts() {
        let mut h = Host::new(
            Ver {
                proto: 7,
                build: 500,
            },
            true,
        );
        let a = addr(10, 50000);
        let old = encode(&Msg::Join {
            id: 1,
            proto: 6,
            build: 500,
        })
        .unwrap();
        assert_eq!(
            sent(&h.on_datagram(a, 0, &old, 0)),
            vec![(
                a,
                Msg::Refuse {
                    id: 1,
                    why: Why::OtherVersion { theirs: 7 }
                }
            )]
        );
        let other = encode(&Msg::Join {
            id: 2,
            proto: 7,
            build: 499,
        })
        .unwrap();
        assert_eq!(
            sent(&h.on_datagram(a, 0, &other, 0)),
            vec![(
                a,
                Msg::Refuse {
                    id: 2,
                    why: Why::OtherBuild { theirs: 500 }
                }
            )]
        );
        assert!(!h.is_taken(), "断った申し込みで先着を取られた");
        // 観戦の申し込みも同じ。
        let w = encode(&Msg::Watch {
            id: 3,
            proto: 6,
            build: 500,
        })
        .unwrap();
        assert!(matches!(
            sent(&h.on_datagram(a, 0, &w, 0))[0].1,
            Msg::Refuse {
                why: Why::OtherVersion { .. },
                ..
            }
        ));
    }

    #[test]
    fn watch_requests_wait_for_a_linked_match_and_follow_the_setting() {
        let a = addr(20, 50100);
        let watch = |id| {
            encode(&Msg::Watch {
                id,
                proto: ME.proto,
                build: ME.build,
            })
            .unwrap()
        };
        let mut h = Host::new(ME, true);
        // 対戦の接続前: まだ。
        assert_eq!(
            sent(&h.on_datagram(a, 0, &watch(1), 0)),
            vec![(
                a,
                Msg::Refuse {
                    id: 1,
                    why: Why::NotYet
                }
            )]
        );
        h.on_datagram(addr(10, 5), 0, &join(7), 0);
        h.offer_ready("O", 1);
        assert_eq!(
            sent(&h.on_datagram(a, 0, &watch(2), 2)),
            vec![(
                a,
                Msg::Refuse {
                    id: 2,
                    why: Why::NotYet
                }
            )],
            "コードの受け渡しの途中もまだ"
        );
        h.linked();
        assert_eq!(
            h.on_datagram(a, 0, &watch(3), 3),
            vec![HostAct::WatchWanted {
                src: a,
                id: 3,
                via: 0
            }]
        );
        // 別のIPならすぐ頼める。観戦者の人数の上限はここでは見ない。
        assert_eq!(
            h.on_datagram(addr(21, 1), 0, &watch(4), 4),
            vec![HostAct::WatchWanted {
                src: addr(21, 1),
                id: 4,
                via: 0
            }]
        );
        assert_eq!(
            sent(&h.watch_code_ready(a, 3, 0, "WCODE")),
            vec![(
                a,
                Msg::WatchCode {
                    id: 3,
                    code: "WCODE"
                }
            )]
        );
        assert_eq!(
            sent(&h.watch_refused(a, 3, 0, Why::WatchOff)),
            vec![(
                a,
                Msg::Refuse {
                    id: 3,
                    why: Why::WatchOff
                }
            )]
        );
        // 観戦を受けない設定。
        let mut off = Host::new(ME, false);
        off.linked();
        assert_eq!(
            sent(&off.on_datagram(a, 0, &watch(5), 0)),
            vec![(
                a,
                Msg::Refuse {
                    id: 5,
                    why: Why::WatchOff
                }
            )]
        );
        // 接続後の参加の申し込みは断る。
        assert!(matches!(
            sent(&h.on_datagram(addr(30, 1), 0, &join(77), 9))[0].1,
            Msg::Refuse { why: Why::Busy, .. }
        ));
    }

    #[test]
    fn a_new_request_from_the_same_address_replaces_the_unanswered_one() {
        let mut h = Host::new(ME, true);
        let (old, again) = (addr(10, 50000), addr(10, 50007));
        let reply = |id| encode(&Msg::Reply { id, code: "R" }).unwrap();
        h.on_datagram(old, 0, &join(100), 0);
        // 接続コードの用意中に置き換わったときはまだ何も返さない。用意できたら新しい申し込みへ送る。
        assert!(h.on_datagram(again, 0, &join(200), 10).is_empty());
        assert_eq!(
            sent(&h.offer_ready("OFFER", 20)),
            vec![(
                again,
                Msg::Offer {
                    id: 200,
                    code: "OFFER"
                }
            )]
        );
        // `Offer`を送った後に置き換わったら同じコードを新しい申し込みへ送る。待つ上限も新しい申し込みから数える。
        let third = addr(10, 50011);
        assert_eq!(
            sent(&h.on_datagram(third, 0, &join(300), 20_000)),
            vec![(
                third,
                Msg::Offer {
                    id: 300,
                    code: "OFFER"
                }
            )]
        );
        assert!(h.tick(20_000 + HOST_WAIT_REPLY_MS).is_empty());
        // 置き換えられた前の申し込みの返答コードは読まない。
        assert!(h.on_datagram(again, 0, &reply(200), 20_100).is_empty());
        // 別のアドレスは置き換えない。
        assert!(matches!(
            sent(&h.on_datagram(addr(11, 50000), 0, &join(400), 20_200))[0].1,
            Msg::Refuse { why: Why::Busy, .. }
        ));
        // 返すコードを受け取った後は同じアドレスでも断る。
        assert!(
            h.on_datagram(third, 0, &reply(300), 20_300)
                .contains(&HostAct::DeliverReply {
                    code: "R".to_string()
                })
        );
        assert!(matches!(
            sent(&h.on_datagram(addr(10, 50013), 0, &join(500), 20_400))[0].1,
            Msg::Refuse { why: Why::Busy, .. }
        ));
    }

    #[test]
    fn the_host_gives_up_when_the_code_or_the_reply_does_not_come() {
        let a = addr(10, 50000);
        let mut h = Host::new(ME, true);
        h.on_datagram(a, 0, &join(1), 0);
        assert!(h.tick(HOST_WAIT_OFFER_MS).is_empty());
        assert_eq!(h.tick(HOST_WAIT_OFFER_MS + 1), vec![HostAct::TimedOut]);
        assert!(h.tick(HOST_WAIT_OFFER_MS + 2).is_empty(), "2 回言わない");
        let mut h = Host::new(ME, true);
        h.on_datagram(a, 0, &join(1), 0);
        h.offer_ready("O", 100);
        assert!(h.tick(100 + HOST_WAIT_REPLY_MS).is_empty());
        assert_eq!(h.tick(100 + HOST_WAIT_REPLY_MS + 1), vec![HostAct::Rewait]);
        assert!(!h.is_taken(), "待機へ戻っていない");
        assert!(
            h.tick(100 + HOST_WAIT_REPLY_MS + 2).is_empty(),
            "2 回言わない"
        );
        // 遅れて届いた前の参加者の返すコードは読まない。次の参加者は受ける。
        assert!(
            h.on_datagram(
                a,
                0,
                &encode(&Msg::Reply { id: 1, code: "R" }).unwrap(),
                40_000
            )
            .is_empty()
        );
        let b = addr(11, 50000);
        assert_eq!(
            h.on_datagram(b, 0, &join(2), 40_001),
            vec![HostAct::Accepted { src: b, via: 0 }]
        );
        // 受けた参加者を呼び手が受けられないとき: 断って待機へ戻す。
        assert_eq!(
            sent(&h.refuse_taken()),
            vec![(
                b,
                Msg::Refuse {
                    id: 2,
                    why: Why::Busy
                }
            )]
        );
        assert!(!h.is_taken());
        assert!(h.refuse_taken().is_empty(), "待機中は何も断らない");
        // 返すコードが届いた後は時間切れにならない。
        let mut h = Host::new(ME, true);
        h.on_datagram(a, 0, &join(1), 0);
        h.offer_ready("O", 0);
        h.on_datagram(a, 0, &encode(&Msg::Reply { id: 1, code: "R" }).unwrap(), 5);
        assert!(h.tick(10_000_000).is_empty());
    }

    #[test]
    fn garbage_and_foreign_traffic_do_nothing_to_the_host() {
        let mut h = Host::new(ME, true);
        let a = addr(10, 1);
        for junk in [
            &b""[..],
            b"HGRT\x07\x01abcdef",
            b"HGLN",
            b"\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        ] {
            assert!(h.on_datagram(a, 0, junk, 0).is_empty());
        }
        assert!(!h.is_taken());
        // クライアント向けの種類をホストが受けても何もしない。
        for m in [
            Msg::Offer { id: 1, code: "x" },
            Msg::ReplyAck { id: 1 },
            Msg::WatchCode { id: 1, code: "x" },
            Msg::Refuse {
                id: 1,
                why: Why::Busy,
            },
        ] {
            assert!(
                h.on_datagram(a, 0, &encode(&m).unwrap(), 0).is_empty(),
                "{m:?}"
            );
        }
    }

    #[test]
    fn the_client_repeats_join_until_the_offer_comes_then_repeats_reply_until_acked() {
        let mut c = Client::new(ME, 42, 1000);
        let first = c.start();
        assert_eq!(first, vec![ClientAct::Send(join(42))]);
        assert!(c.tick(1000 + RETRY_MS - 1).is_empty());
        assert_eq!(c.tick(1000 + RETRY_MS), vec![ClientAct::Send(join(42))]);
        // 別の番号の返事は読まない。
        let wrong = encode(&Msg::Offer { id: 43, code: "NO" }).unwrap();
        assert!(c.on_datagram(&wrong).is_empty());
        let offer = encode(&Msg::Offer {
            id: 42,
            code: "OFFER",
        })
        .unwrap();
        assert_eq!(
            c.on_datagram(&offer),
            vec![ClientAct::DeliverOffer {
                code: "OFFER".to_string()
            }]
        );
        // 返事の再送は2回渡さない。
        assert!(c.on_datagram(&offer).is_empty());
        // 申し込みはもう送り直さない。
        assert!(c.tick(5000).is_empty());
        let reply = encode(&Msg::Reply {
            id: 42,
            code: "REPLY",
        })
        .unwrap();
        assert_eq!(
            c.reply_ready("REPLY", 6000),
            vec![ClientAct::Send(reply.clone())]
        );
        assert!(c.tick(6000 + RETRY_MS - 1).is_empty());
        assert_eq!(c.tick(6000 + RETRY_MS), vec![ClientAct::Send(reply)]);
        let ack = encode(&Msg::ReplyAck { id: 42 }).unwrap();
        assert_eq!(c.on_datagram(&ack), vec![ClientAct::Done]);
        assert!(c.tick(60_000).is_empty(), "確認の後は何も送らない");
    }

    #[test]
    fn the_client_stops_on_a_refusal_or_a_silent_host() {
        let mut c = Client::new(ME, 1, 0);
        let refuse = encode(&Msg::Refuse {
            id: 1,
            why: Why::Busy,
        })
        .unwrap();
        assert_eq!(c.on_datagram(&refuse), vec![ClientAct::Refused(Why::Busy)]);
        assert!(c.tick(100_000).is_empty());
        let mut c = Client::new(ME, 1, 0);
        assert!(
            c.tick(CLIENT_WAIT_OFFER_MS)
                .iter()
                .all(|a| matches!(a, ClientAct::Send(_)))
        );
        assert_eq!(
            c.tick(CLIENT_WAIT_OFFER_MS + 1),
            vec![ClientAct::TimedOut(ClientStage::Offer)]
        );
        assert!(c.tick(CLIENT_WAIT_OFFER_MS + 2).is_empty());
        // 確認が来ない。
        let mut c = Client::new(ME, 1, 0);
        c.on_datagram(&encode(&Msg::Offer { id: 1, code: "O" }).unwrap());
        c.reply_ready("R", 2);
        assert_eq!(
            c.tick(2 + CLIENT_WAIT_ACK_MS + 1),
            vec![ClientAct::TimedOut(ClientStage::Ack)]
        );
        // 返す前に返すコードを渡されても何も送らない（コードを受けていない）。
        let mut c = Client::new(ME, 1, 0);
        assert!(c.reply_ready("R", 0).is_empty());
    }

    #[test]
    fn the_watcher_asks_until_the_code_or_a_refusal_comes() {
        let mut w = Watcher::new(ME, 9, 0);
        let ask = encode(&Msg::Watch {
            id: 9,
            proto: ME.proto,
            build: ME.build,
        })
        .unwrap();
        assert_eq!(w.start(), vec![WatcherAct::Send(ask.clone())]);
        assert_eq!(w.tick(RETRY_MS), vec![WatcherAct::Send(ask)]);
        let code = encode(&Msg::WatchCode { id: 9, code: "WC" }).unwrap();
        assert_eq!(
            w.on_datagram(&code),
            vec![WatcherAct::DeliverCode {
                code: "WC".to_string()
            }]
        );
        assert!(w.on_datagram(&code).is_empty());
        assert!(w.tick(100_000).is_empty());
        let mut w = Watcher::new(ME, 9, 0);
        let refuse = encode(&Msg::Refuse {
            id: 9,
            why: Why::NotYet,
        })
        .unwrap();
        assert_eq!(
            w.on_datagram(&refuse),
            vec![WatcherAct::Refused(Why::NotYet)]
        );
        let mut w = Watcher::new(ME, 9, 0);
        assert_eq!(w.tick(WATCH_WAIT_MS + 1), vec![WatcherAct::TimedOut]);
        // 別の番号の返事は読まない。
        let mut w = Watcher::new(ME, 9, 0);
        assert!(
            w.on_datagram(&encode(&Msg::WatchCode { id: 8, code: "X" }).unwrap())
                .is_empty()
        );
    }

    fn watch_msg(id: u32) -> Vec<u8> {
        encode(&Msg::Watch {
            id,
            proto: ME.proto,
            build: ME.build,
        })
        .unwrap()
    }

    fn linked_host() -> Host {
        let mut h = Host::new(ME, true);
        h.linked();
        h
    }

    fn wanted(acts: &[HostAct]) -> usize {
        acts.iter()
            .filter(|a| matches!(a, HostAct::WatchWanted { .. }))
            .count()
    }

    #[test]
    fn the_same_ip_gets_a_watch_code_once_per_interval_and_the_rest_get_nothing() {
        let mut h = linked_host();
        let a = addr(20, 50100);
        assert_eq!(wanted(&h.on_datagram(a, 0, &watch_msg(1), 0)), 1);
        // `RETRY_MS`ごとの送り直しにもポートと番号を替えた同じIPにも何も返さない。
        let same_ip = addr(20, 50999);
        for (i, t) in [RETRY_MS, 2 * RETRY_MS, WATCH_PER_IP_MS - 1]
            .into_iter()
            .enumerate()
        {
            assert!(h.on_datagram(a, 0, &watch_msg(1), t).is_empty(), "{t}");
            assert!(
                h.on_datagram(same_ip, 0, &watch_msg(50 + i as u32), t)
                    .is_empty(),
                "{t}"
            );
        }
        assert_eq!(h.watch_dropped(), 6);
        assert_eq!(
            wanted(&h.on_datagram(a, 0, &watch_msg(1), WATCH_PER_IP_MS)),
            1
        );
        // 別のIPは待たない。
        assert_eq!(
            wanted(&h.on_datagram(addr(21, 1), 0, &watch_msg(2), WATCH_PER_IP_MS)),
            1
        );
    }

    #[test]
    fn watch_codes_across_all_ips_stop_at_the_per_second_cap() {
        let mut h = linked_host();
        let mut given = 0;
        for i in 0..(2 * WATCH_PER_SEC) as u8 {
            given += wanted(&h.on_datagram(addr(30 + i, 1), 0, &watch_msg(u32::from(i)), 5_000));
        }
        assert_eq!(given, WATCH_PER_SEC as usize);
        assert_eq!(h.watch_dropped(), WATCH_PER_SEC);
        // 断ったIPも次の1秒には渡せる。IPごとの間隔は渡したIPにだけ掛かる。
        let late = addr(30 + WATCH_PER_SEC as u8, 1);
        assert_eq!(wanted(&h.on_datagram(late, 0, &watch_msg(99), 5_999)), 0);
        assert_eq!(wanted(&h.on_datagram(late, 0, &watch_msg(99), 6_000)), 1);
        // 覚えられる数（16）より多いIPが来ても1秒あたりの上限は守る。
        let mut more = 0;
        for i in 0..40u8 {
            more +=
                wanted(&h.on_datagram(addr(100 + i, 1), 0, &watch_msg(200), 6_000 + u64::from(i)));
        }
        assert_eq!(more, WATCH_PER_SEC as usize - 1);
    }

    #[test]
    fn an_honest_watcher_whose_first_answer_was_lost_still_gets_the_code_in_time() {
        let mut h = linked_host();
        let a = addr(20, 50100);
        let mut w = Watcher::new(ME, 7, 0);
        let mut to_host: Vec<Vec<u8>> = w
            .start()
            .into_iter()
            .filter_map(|x| match x {
                WatcherAct::Send(b) => Some(b),
                _ => None,
            })
            .collect();
        let mut answers = 0;
        let mut got = None;
        for t in (0..=WATCH_WAIT_MS).step_by(50) {
            for b in std::mem::take(&mut to_host) {
                for act in h.on_datagram(a, 0, &b, t) {
                    if let HostAct::WatchWanted { src, id, via } = act {
                        answers += 1;
                        // 最初の答えは失われた。
                        if answers > 1 {
                            for s in h.watch_code_ready(src, id, via, "WC") {
                                if let HostAct::Send { bytes, .. } = s {
                                    for wa in w.on_datagram(&bytes) {
                                        if let WatcherAct::DeliverCode { code } = wa {
                                            got = Some((t, code));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            for wa in w.tick(t) {
                match wa {
                    WatcherAct::Send(b) => to_host.push(b),
                    WatcherAct::TimedOut => panic!("観戦者が諦めた（{t} ms）"),
                    _ => {}
                }
            }
            if got.is_some() {
                break;
            }
        }
        let (t, code) = got.expect("観戦コードが届かない");
        assert_eq!(code, "WC");
        assert!(t <= WATCH_PER_IP_MS + RETRY_MS, "{t} ms");
        assert_eq!(answers, 2);
    }

    #[test]
    fn every_answer_leaves_from_the_listener_its_request_arrived_on() {
        let mut h = Host::new(ME, true);
        let (a, b) = (addr(10, 50000), addr(11, 50001));
        assert_eq!(
            h.on_datagram(a, 2, &join(100), 0),
            vec![HostAct::Accepted { src: a, via: 2 }]
        );
        let via_of = |acts: &[HostAct]| -> Vec<(SocketAddrV4, usize)> {
            acts.iter()
                .filter_map(|x| match x {
                    HostAct::Send { to, via, .. } => Some((*to, *via)),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            via_of(&h.on_datagram(b, 1, &join(200), 1)),
            [(b, 1)],
            "断りは受けた受付用受信ソケットから"
        );
        // 別の受付用受信ソケットに多くの送信元が来ても参加者の受付用受信ソケットは変わらない。
        for i in 0..70u16 {
            let other = SocketAddrV4::new(
                Ipv4Addr::new(10, 9, (i / 200) as u8, (i % 200) as u8 + 1),
                40_000 + i,
            );
            h.on_datagram(other, 0, &join(1_000 + u32::from(i)), 1);
        }
        assert_eq!(
            via_of(&h.offer_ready("O", 2)),
            [(a, 2)],
            "後から出すコードは参加者の受付用受信ソケットから"
        );
        assert_eq!(via_of(&h.on_datagram(a, 2, &join(100), 3)), [(a, 2)]);
        let reply = encode(&Msg::Reply { id: 100, code: "R" }).unwrap();
        assert_eq!(via_of(&h.on_datagram(a, 2, &reply, 4)), [(a, 2)]);
        h.linked();
        let c = addr(12, 50002);
        let acts = h.on_datagram(c, 3, &watch_msg(5), 5);
        assert_eq!(
            acts,
            vec![HostAct::WatchWanted {
                src: c,
                id: 5,
                via: 3
            }]
        );
        assert_eq!(via_of(&h.watch_code_ready(c, 5, 3, "W")), [(c, 3)]);
        assert_eq!(via_of(&h.watch_refused(c, 5, 3, Why::WatchOff)), [(c, 3)]);
        let mut r = Host::new(ME, true);
        r.on_datagram(a, 4, &join(1), 0);
        assert_eq!(via_of(&r.refuse_taken()), [(a, 4)]);
    }
}
