//! 観戦者へ配信する側（`--spectate-host`）。DLLなしで観戦をloopbackで検査するために使う。
//! 対戦のホストになったら、確定した記録をcoreの`SpectateHost`で観戦者へ送る。
//! ゲストになったら記録は送らず、生存確認（空のSTREAM）だけを送る。
//!
//! - 受信ソケットは対戦と別に持つ。観戦用のコードのsessionと秘密の乱数も対戦と別の値にする。同じ値だと観戦者が対戦の鍵を作れてしまう
//! - 対戦の主ループと同じスレッドで動く。観戦者が遅れても応答しなくても対戦する2人は待たない
//! - 観戦者への送信は`FaultConfig`で壊せる。コマンドの引数にはないのでコマンドでは中継`--shape`を挟む
//!
//! DLLと違う点:
//! - `Check`と`Stats`を送らない
//! - 再戦の始めに直前の選択の押下と`Select`を送り直さない
//! - 相手が同期方式の切替を求めたとき、ホストのディレイとautoのフラグを入れず、求められた値のまま押下にする

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use higanr_core::auth::Secret;
use higanr_core::guard::{self, Scope};
use higanr_core::seal::KeySeed;
use higanr_core::spectate::{HostConfig, HostCounts, PushError, SpectateHost};
use higanr_core::wire::{ByeReason, Record};

use crate::fault::{FaultConfig, FaultCounts};
use crate::sim::{At, SimError, Tx};

/// 終わりの記録を積んだ後、観戦者が受け取り終えるのを待つ上限（ms）。応答しない観戦者がいても実行を終えられるようにする。
pub const DRAIN_MS: u32 = 1_000;

#[derive(Debug)]
pub struct SpectateHostOpts {
    /// 観戦者と通信するソケット。範囲（`RunOpts::scope`）の中のアドレスにbindしたもの。`SpectateSide::open`が複製して使う。
    pub sock: UdpSocket,
    /// 観戦用のコードのsessionと秘密の乱数。対戦のものと別の値にする。
    pub session_id: u32,
    pub secret: Secret,
    /// 配信する側の使い捨ての鍵の種。ふだんは実行ごとに新しい種（`keys::fresh_seed`）を使う。
    /// 固定の種（`keys::spectate_host_seed`）は、観戦者がコードなしで公開鍵を計算する検査の1回きりの実行だけに使う。
    /// 同じ秘密の乱数とsessionで起動し直すと、同じ鍵で通し番号が0から数え直しになるため。
    pub key_seed: KeySeed,
    pub fault: FaultConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpectateHostReport {
    /// ホストとして記録を積んだかどうか。ゲストになったときと接続しなかったときはfalse。
    pub active: bool,
    pub counts: HostCounts,
    pub faults: FaultCounts,
    pub tail: u32,
    /// 終わりに残っていた観戦者の (送信元, 次に要る記録の番号)。番号が`tail`に届いていれば全部受け取り終えている。
    pub spectators: Vec<(SocketAddr, u32)>,
    /// 観戦者が受け取り終えるのを待った長さ（ms）。
    pub drain_ms: u32,
    pub sends: u64,
    pub send_errors: u64,
    pub send_refused: u64,
}

pub(crate) struct SpectateSide {
    host: SpectateHost,
    tx: Tx,
    ended: bool,
    active: bool,
    drain_ms: u32,
}

/// 実行の終わり方を観戦者へ送る終わりの理由（`Record::End`）にする。接続の前に失敗したときは記録がないのでNone。
pub(crate) fn end_reason(end: &crate::sim::End) -> Option<ByeReason> {
    use crate::sim::End;
    match end {
        End::Finished { .. } | End::Deadline => Some(ByeReason::Finished),
        End::Desync { .. } => Some(ByeReason::Desync),
        End::MenuDiverged { .. } => Some(ByeReason::Cancelled),
        End::PeerBye(r) => Some(*r),
        End::Dead => Some(ByeReason::Disconnected),
        End::HandshakeFailed(_) => None,
    }
}

impl SpectateSide {
    /// 配信の準備をする。受信ソケットが範囲の外なら断る。
    pub(crate) fn open(o: &SpectateHostOpts, scope: Scope) -> Result<SpectateSide, SimError> {
        let local = o.sock.local_addr()?;
        guard::check_bind(local, scope, "観戦の受信ソケット").map_err(SimError::Refused)?;
        o.fault.validate().map_err(SimError::Refused)?;
        let sock = o.sock.try_clone()?;
        sock.set_nonblocking(true)?;
        Ok(SpectateSide {
            host: SpectateHost::new(HostConfig {
                session_id: o.session_id,
                secret: o.secret,
                key_seed: o.key_seed,
            }),
            tx: Tx::new(sock, o.fault, scope),
            ended: false,
            active: false,
            drain_ms: 0,
        })
    }

    pub(crate) fn push(&mut self, rec: Record) {
        self.active = true;
        if matches!(rec, Record::End(_)) {
            if self.ended {
                return;
            }
            self.ended = true;
        }
        let _: Result<u32, PushError> = self.host.push(rec);
    }

    pub(crate) fn ended(&self) -> bool {
        self.ended
    }

    pub(crate) fn pump(&mut self, now: u32) -> Result<(), SimError> {
        let mut buf = [0u8; 2048];
        loop {
            match self.tx.sock.recv_from(&mut buf) {
                Ok((n, from)) => {
                    let bytes = buf.get(..n).unwrap_or(&[]);
                    let _ = self.host.on_datagram(
                        from,
                        bytes,
                        now,
                        &mut At {
                            tx: &mut self.tx,
                            now,
                        },
                    );
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                // 観戦者が閉じたポートへ送ると次の受信がWSAECONNRESETになる。読み飛ばす。
                Err(e) if e.kind() == ErrorKind::ConnectionReset => continue,
                Err(e) => return Err(SimError::Io(e)),
            }
        }
        self.host.poll(
            now,
            &mut At {
                tx: &mut self.tx,
                now,
            },
        );
        self.tx.flush(now);
        Ok(())
    }

    fn all_caught_up(&self) -> bool {
        let tail = self.host.tail();
        self.host.spectators().all(|(_, _, ack)| ack >= tail)
    }

    /// 残っている観戦者が終わりの記録まで受け取るのを`DRAIN_MS`まで待つ。
    pub(crate) fn drain(&mut self, t0: Instant) -> Result<(), SimError> {
        let start = Instant::now();
        while !self.all_caught_up() && start.elapsed().as_millis() < u128::from(DRAIN_MS) {
            let now = (t0.elapsed().as_micros() / 1_000) as u32;
            self.pump(now)?;
            std::thread::sleep(Duration::from_millis(1));
        }
        self.drain_ms = start.elapsed().as_millis() as u32;
        Ok(())
    }

    pub(crate) fn report(&self) -> SpectateHostReport {
        SpectateHostReport {
            active: self.active,
            counts: self.host.counts(),
            faults: self.tx.faults.counts(),
            tail: self.host.tail(),
            spectators: self.host.spectators().map(|(a, _, ack)| (a, ack)).collect(),
            drain_ms: self.drain_ms,
            sends: self.tx.sends,
            send_errors: self.tx.send_errors,
            send_refused: self.tx.send_refused,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use higanr_core::auth::AuthKey;
    use higanr_core::wire::{self, MAX_DATAGRAM, Message, NAME_MAX, SpectateJoin};

    const SESSION: u32 = 0x5EC7_0001;
    const SECRET: Secret = Secret(*b"spectate-test-01");

    fn opts() -> SpectateHostOpts {
        SpectateHostOpts {
            sock: UdpSocket::bind("127.0.0.1:0").unwrap(),
            session_id: SESSION,
            secret: SECRET,
            key_seed: crate::keys::fresh_seed(),
            fault: FaultConfig::default(),
        }
    }

    fn join_bytes(secret: &Secret, session: u32, nonce: u64) -> Vec<u8> {
        let key = AuthKey::derive(secret, session);
        let mut name = [0u8; NAME_MAX];
        name[..3].copy_from_slice(b"spy");
        let msg = Message::SpectateJoin(SpectateJoin {
            name_len: 3,
            ff_max: higanr_core::spectate_pace::FF_UPDATES_DEFAULT as u8,
            nonce,
            name,
            build: higanr_core::update::wire_build(),
            public: higanr_core::seal::Ephemeral::from_seed(&crate::keys::fresh_seed()).public(),
            tree: wire::JoinTree::NONE,
        });
        let mut buf = [0u8; MAX_DATAGRAM];
        let n = wire::encode(&key, session, &msg, &mut buf);
        buf[..n].to_vec()
    }

    fn pump_and_count(side: &mut SpectateSide, sock: &UdpSocket, ms: u64) -> usize {
        sock.set_nonblocking(true).unwrap();
        let t0 = Instant::now();
        let mut got = 0;
        let mut buf = [0u8; 2048];
        while t0.elapsed() < Duration::from_millis(ms) {
            side.pump((t0.elapsed().as_millis()) as u32).unwrap();
            while sock.recv_from(&mut buf).is_ok() {
                got += 1;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        got
    }

    #[test]
    fn join_with_a_wrong_secret_or_session_is_not_streamed() {
        let o = opts();
        let host_addr = o.sock.local_addr().unwrap();
        let mut side = SpectateSide::open(&o, Scope::Loopback).unwrap();
        for k in 0..10u16 {
            side.push(Record::Seg { seg: k });
        }
        let spy = UdpSocket::bind("127.0.0.1:0").unwrap();
        // 秘密の乱数が違うJOINと、ヘッダのsessionが違うJOIN。
        spy.send_to(
            &join_bytes(&Secret(*b"another-secret-1"), SESSION, 7),
            host_addr,
        )
        .unwrap();
        spy.send_to(&join_bytes(&SECRET, SESSION ^ 1, 7), host_addr)
            .unwrap();
        let got = pump_and_count(&mut side, &spy, 150);
        let r = side.report();
        assert_eq!(got, 0, "観戦者でない者へ流した");
        assert_eq!((r.counts.bad_tag, r.counts.wrong_session), (1, 1), "{r:?}");
        assert_eq!(r.counts.joined, 0);
        // 対照: 正しいJOINには送り始める。上の0が受信ソケットの不調のせいでないことを見る。
        spy.send_to(&join_bytes(&SECRET, SESSION, 7), host_addr)
            .unwrap();
        let got = pump_and_count(&mut side, &spy, 150);
        assert!(got >= 1, "正しい JOIN に流さない");
        assert_eq!(side.report().counts.joined, 1);
    }

    #[test]
    fn end_reasons_follow_how_the_run_ended() {
        use crate::sim::End;
        assert_eq!(
            end_reason(&End::Finished { peer_bye: true }),
            Some(ByeReason::Finished)
        );
        assert_eq!(end_reason(&End::Deadline), Some(ByeReason::Finished));
        assert_eq!(end_reason(&End::Dead), Some(ByeReason::Disconnected));
        for r in [ByeReason::Cancelled, ByeReason::Desync] {
            assert_eq!(end_reason(&End::PeerBye(r)), Some(r), "相手の理由のまま");
        }
        assert_eq!(
            end_reason(&End::HandshakeFailed(
                higanr_core::handshake::FailReason::NoHandshake
            )),
            None
        );
    }
}
