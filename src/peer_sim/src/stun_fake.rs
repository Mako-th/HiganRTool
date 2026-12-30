//! 偽のSTUNサーバー。本物へ問い合わせると外へ出る通信になるので検査ではloopbackに立てたこれを使う。
//! 本物と同じように、Binding Requestの送信元のアドレスをXOR-MAPPED-ADDRESSに載せて返す。
//! 既定では受信ソケットも答える相手もloopbackだけ。
//!
//! LANの検証では`spawn_in`で範囲を広げる。答える相手は`guard::allows`、受信ソケットは`guard::check_bind`で調べる。
//! 範囲を広げても受信ソケットは`127.0.0.1`のままでよい。`bind = auto`のDLLはLANのアドレスから送るので送信元だけがLANのアドレスになる。
//! 宛先は同じPCの`127.0.0.1`なのでWindowsのファイアウォールの確認ダイアログは出ない。

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use higanr_core::guard::{self, Scope};
use higanr_core::stun::{self, MAX_SUCCESS_LEN};

/// 単体で起動するとき（`peer_sim --stun-fake ADDR`）の引数。LANの検証で手で起動して止める。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub bind: SocketAddr,
    pub scope: Scope,
    /// 自動で終わるまでの秒数。止め忘れても受信ソケットが残らないようにする。
    pub max_sec: u32,
}

/// `Args::max_sec`の既定（30分）。STUNへの問い合わせは接続の始めの1回だけなので最長60分の実機の検証でも足りる。
pub const DEFAULT_MAX_SEC: u32 = 1_800;

pub const MAX_MAX_SEC: u32 = 7_200;

/// `Drop`が受信スレッドの終わりを待つ上限。
const STOP_LIMIT: Duration = Duration::from_secs(5);

/// 実行中に検査が変える設定。問い合わせ直しの検査が、答えのポートを途中で変えたり答えを止めたりする。
struct Dials {
    shift: AtomicU16,
    /// trueなら問い合わせを数えるだけで答えない。
    silent: AtomicBool,
    received: AtomicU32,
}

pub struct StunFake {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    dials: Arc<Dials>,
    answered: Arc<AtomicU32>,
    last_from: Arc<Mutex<Option<SocketAddr>>>,
    join: Option<JoinHandle<()>>,
}

impl StunFake {
    /// `127.0.0.1`の空いたポートに立てる。送信元のアドレスをそのまま答える（宛先によらず外側のポートが同じルーターの形）。
    pub fn spawn() -> Result<StunFake, String> {
        Self::spawn_shifted(0)
    }

    /// 答えに載せるポートを送信元のポート + `shift`にする（`shifted_port`）。
    /// 宛先によって外側のポートが変わるルーター（RFC 4787のendpoint-dependent mapping）の代わり。
    pub fn spawn_shifted(shift: u16) -> Result<StunFake, String> {
        Self::spawn_in(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            Scope::Loopback,
            shift,
        )
    }

    /// `bind`に立て、`scope`の範囲の相手にだけ答える。
    /// ソケットを開く前に`guard::check_bind`で調べる。範囲の外と未指定アドレス（0.0.0.0など）は断る。
    pub fn spawn_in(bind: SocketAddr, scope: Scope, shift: u16) -> Result<StunFake, String> {
        guard::check_bind(bind, scope, "受信ソケット")?;
        let sock = UdpSocket::bind(bind).map_err(|e| format!("{bind} で待てない: {e}"))?;
        let addr = sock
            .local_addr()
            .map_err(|e| format!("受信ソケットが分からない: {e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let answered = Arc::new(AtomicU32::new(0));
        let last_from = Arc::new(Mutex::new(None));
        let dials = Arc::new(Dials {
            shift: AtomicU16::new(shift),
            silent: AtomicBool::new(false),
            received: AtomicU32::new(0),
        });
        let join = {
            let stop = Arc::clone(&stop);
            let answered = Arc::clone(&answered);
            let last_from = Arc::clone(&last_from);
            let dials = Arc::clone(&dials);
            std::thread::Builder::new()
                .name("stun-fake".into())
                .spawn(move || serve(&sock, &stop, &answered, &last_from, scope, &dials))
                .map_err(|e| format!("スレッドを起こせない: {e}"))?
        };
        Ok(StunFake {
            addr,
            stop,
            dials,
            answered,
            last_from,
            join: Some(join),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn answered(&self) -> u32 {
        self.answered.load(Ordering::Relaxed)
    }

    pub fn last_from(&self) -> Option<SocketAddr> {
        self.last_from.lock().ok().and_then(|g| *g)
    }

    /// これ以後の答えに載せるポートのずれを変える。途中で外側のポートが変わった形を作る。
    pub fn set_shift(&self, shift: u16) {
        self.dials.shift.store(shift, Ordering::Relaxed);
    }

    /// 答えを止めるかどうかを変える。止めている間も`received`は数える。
    pub fn set_silent(&self, silent: bool) {
        self.dials.silent.store(silent, Ordering::Relaxed);
    }

    /// 受けたBinding Requestの数。答えなかったものも含む。
    pub fn received(&self) -> u32 {
        self.dials.received.load(Ordering::Relaxed)
    }
}

fn serve(
    sock: &UdpSocket,
    stop: &AtomicBool,
    answered: &AtomicU32,
    last_from: &Mutex<Option<SocketAddr>>,
    scope: Scope,
    dials: &Dials,
) {
    let mut buf = [0u8; 1500];
    let mut out = [0u8; MAX_SUCCESS_LEN];
    // 受信の待ちに上限を付けない。上限つきの`recv_from`は、打ち切りと同時に届いた1通を失う。終わるときは`Drop`が1通送って待ちを終わらせる。
    while !stop.load(Ordering::Acquire) {
        let Ok((n, from)) = sock.recv_from(&mut buf) else {
            continue;
        };
        if stop.load(Ordering::Acquire) {
            return;
        }
        let shift = dials.shift.load(Ordering::Relaxed);
        let Some(len) = reply_for(scope, from, buf.get(..n).unwrap_or(&[]), shift, &mut out) else {
            continue;
        };
        dials.received.fetch_add(1, Ordering::Relaxed);
        if dials.silent.load(Ordering::Relaxed) {
            continue;
        }
        // 送る前に数える。後で数えると答えを受けたクライアントが`answered()`を見たときにまだ増えていないことがある。
        // 送信に失敗したら数と送信元を元に戻す。
        let prev = last_from.lock().ok().and_then(|g| *g);
        if let Ok(mut g) = last_from.lock() {
            *g = Some(from);
        }
        answered.fetch_add(1, Ordering::SeqCst);
        if sock.send_to(&out[..len], from).is_err() {
            answered.fetch_sub(1, Ordering::SeqCst);
            if let Ok(mut g) = last_from.lock() {
                *g = prev;
            }
        }
    }
}

/// 受けた1通への答えを`out`に書き、長さを返す。範囲の外の送信元とBinding Requestでないものには答えない（None）。
/// 範囲のチェックを実際には作れない送信元でも検査できるよう、ソケットから切り離した。
fn reply_for(
    scope: Scope,
    from: SocketAddr,
    request: &[u8],
    shift: u16,
    out: &mut [u8; MAX_SUCCESS_LEN],
) -> Option<usize> {
    if !guard::allows(scope, from) {
        return None;
    }
    let txn = stun::binding_request_txn(request)?;
    let seen = SocketAddr::new(from.ip(), shifted_port(from.port(), shift));
    Some(stun::encode_binding_success(txn, seen, out))
}

/// 答えに載せるポート。65535を越えたら0から数え直し、0はアドレスに使えないので1にする。検査が期待値を作るのにも使う。
pub fn shifted_port(port: u16, shift: u16) -> u16 {
    match port.wrapping_add(shift) {
        0 => 1,
        p => p,
    }
}

impl Drop for StunFake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let Some(j) = self.join.take() else {
            return;
        };
        // 待ちを終わらせる1通は失われうるのでスレッドが終わるまで送り続ける。
        let t0 = Instant::now();
        while !j.is_finished() {
            // スレッドが終わらなくても呼び手を止めない。dropの中なのでパニックもしない。
            if t0.elapsed() >= STOP_LIMIT {
                eprintln!(
                    "stun-fake {}: 受信スレッドが{}秒で終わらないので待たずに抜ける",
                    self.addr,
                    STOP_LIMIT.as_secs()
                );
                return;
            }
            if let Ok(s) = UdpSocket::bind(SocketAddr::new(self.addr.ip(), 0)) {
                let _ = s.send_to(&[0], self.addr);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = j.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_a_binding_request_with_the_senders_address() {
        let f = StunFake::spawn().unwrap();
        let c = UdpSocket::bind("127.0.0.1:0").unwrap();
        c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let me = c.local_addr().unwrap();
        c.send_to(b"HGRT-not-stun-at-all", f.addr()).unwrap();
        let txn = [9u8; 12];
        c.send_to(&stun::encode_binding_request(txn), f.addr())
            .unwrap();
        let mut buf = [0u8; 256];
        let (n, from) = c.recv_from(&mut buf).unwrap();
        assert_eq!(from, f.addr());
        assert_eq!(stun::decode_binding_response(&buf[..n], &txn), Ok(me));
        // 応答役は送る前に数を足すので、受けた時点で1になっている。待つのは念のため。
        let t0 = std::time::Instant::now();
        while f.answered() == 0 && t0.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(f.answered(), 1);
    }

    #[test]
    fn shifted_answers_carry_the_moved_port_and_zero_shift_is_plain() {
        assert_eq!(
            [
                shifted_port(40_000, 0),
                shifted_port(40_000, 7),
                shifted_port(65_535, 1),
                shifted_port(65_535, 2)
            ],
            [40_000, 40_007, 1, 1]
        );
        let ask = |f: &StunFake| {
            let c = UdpSocket::bind("127.0.0.1:0").unwrap();
            c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let txn = [5u8; 12];
            c.send_to(&stun::encode_binding_request(txn), f.addr())
                .unwrap();
            let mut buf = [0u8; 256];
            let (n, _) = c.recv_from(&mut buf).unwrap();
            (
                c.local_addr().unwrap(),
                stun::decode_binding_response(&buf[..n], &txn).unwrap(),
            )
        };
        let plain = StunFake::spawn_shifted(0).unwrap();
        let (me, seen) = ask(&plain);
        assert_eq!(seen, me);
        let moved = StunFake::spawn_shifted(3).unwrap();
        let (me, seen) = ask(&moved);
        assert_eq!(seen.ip(), me.ip());
        assert_eq!(seen.port(), shifted_port(me.port(), 3));
        assert_ne!(seen, me);
    }

    #[test]
    fn dials_change_the_answer_while_running_and_silence_still_counts_requests() {
        let f = StunFake::spawn().unwrap();
        let c = UdpSocket::bind("127.0.0.1:0").unwrap();
        c.set_read_timeout(Some(Duration::from_millis(400)))
            .unwrap();
        let me = c.local_addr().unwrap();
        let ask = |n: u8| {
            let txn = [n; 12];
            c.send_to(&stun::encode_binding_request(txn), f.addr())
                .unwrap();
            let mut buf = [0u8; 256];
            c.recv_from(&mut buf)
                .ok()
                .map(|(len, _)| stun::decode_binding_response(&buf[..len], &txn).unwrap())
        };
        assert_eq!(ask(1), Some(me), "つまみを触らないのに送り元と違う");
        f.set_shift(4);
        assert_eq!(
            ask(2).map(|a| a.port()),
            Some(shifted_port(me.port(), 4)),
            "走っている間のずれが効かない"
        );
        f.set_silent(true);
        assert_eq!(ask(3), None, "silent なのに答えた");
        c.send_to(b"HGRT-not-stun-at-all", f.addr()).unwrap();
        f.set_silent(false);
        assert_eq!(ask(4).map(|a| a.port()), Some(shifted_port(me.port(), 4)));
        assert_eq!(f.received(), 4);
    }

    #[test]
    fn the_scope_gates_the_senders_and_the_bind() {
        let a = |s: &str| -> SocketAddr { s.parse().unwrap() };
        let from = [
            a("127.0.0.1:40000"),
            a("192.168.11.6:47001"),
            a("10.1.2.3:47001"),
            a("203.0.113.9:47001"),
            a("[::ffff:192.168.11.6]:47001"),
            a("[fd00::6]:47001"),
            a("[2001:db8::6]:47001"),
        ];
        let req = stun::encode_binding_request([7u8; 12]);
        let row = |scope: Scope| {
            from.map(|f| {
                let mut out = [0u8; MAX_SUCCESS_LEN];
                let r = reply_for(scope, f, &req, 0, &mut out);
                if let Some(n) = r {
                    assert_eq!(stun::decode_binding_response(&out[..n], &[7u8; 12]), Ok(f));
                }
                r.is_some()
            })
        };
        let mut out = [0u8; MAX_SUCCESS_LEN];
        assert_eq!(
            reply_for(Scope::Lan, from[1], b"HGRT-not-stun-at-all", 0, &mut out),
            None
        );
        assert_eq!(
            row(Scope::Loopback),
            [true, false, false, false, false, false, false]
        );
        assert_eq!(
            row(Scope::Lan),
            [true, true, true, false, false, true, false]
        );
        for bind in ["192.168.11.6:0", "10.1.2.3:0"] {
            let e = StunFake::spawn_in(a(bind), Scope::Loopback, 0)
                .err()
                .unwrap();
            assert!(
                e.contains("scope = loopback") && e.contains("lan"),
                "{bind}: {e}"
            );
        }
        for bind in ["203.0.113.9:0", "0.0.0.0:0", "[::]:0"] {
            assert!(
                StunFake::spawn_in(a(bind), Scope::Lan, 0).is_err(),
                "{bind}"
            );
        }
        assert!(StunFake::spawn().is_ok());
        assert!(StunFake::spawn_in(a("127.0.0.1:0"), Scope::Lan, 0).is_ok());
    }
}
