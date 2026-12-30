//! UDPの1通を時間の上限つきで受信する。
//!
//! ソケットの受信の時間切れ（`SO_RCVTIMEO`）を使うと、時間切れと到着が重なった1通が失われることがある。
//! そこでオーバーラップ受信（`WSARecvFrom`）を先に出しておき、完了のイベントだけを時間の上限つきで待つ。
//! 時間切れになっても受信は出したままなので、後から届いた1通もその受信に入る。

use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};
use std::os::windows::io::AsRawSocket;
use std::ptr::{NonNull, null, null_mut};
use std::sync::Arc;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_NOT_FOUND, GetLastError, HANDLE, STATUS_PENDING, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, SOCKADDR_IN, SOCKADDR_IN6, SOCKADDR_STORAGE, SOCKET, WSA_IO_INCOMPLETE,
    WSA_IO_PENDING, WSABUF, WSAGetLastError, WSAGetOverlappedResult, WSARecvFrom,
};
use windows_sys::Win32::System::IO::{CancelIoEx, OVERLAPPED};
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

/// 受信バッファのバイト数。`MAX_DATAGRAM`を超える1通も受信し、受信リングの側で「大きすぎる」と数えて捨てる。
/// これも超える1通は`WSAEMSGSIZE`のエラーになる。
pub const RECV_BUF: usize = 2048;

/// 受信の完了時にカーネルが書き込む場所。受信を出している間は動かさず、参照も作らない。
struct Io {
    ov: OVERLAPPED,
    from: SOCKADDR_STORAGE,
    from_len: i32,
    flags: u32,
    buf: [u8; RECV_BUF],
}

pub struct UdpRecv {
    /// 受信を出している間にソケットが閉じないように持つ。
    sock: Arc<UdpSocket>,
    /// `Box`で持つと`UdpRecv`を動かしたときに中身も独占しているとみなされる。カーネルも書き込むので生のポインターで持つ。
    io: NonNull<Io>,
    /// 受信が完了するとシグナル状態になるイベント（手動リセット）。次の受信を出すとカーネルが非シグナル状態に戻す。
    event: HANDLE,
    /// 受信を出したままかどうか。trueの間はカーネルが`io`に書き込みうる。
    pending: bool,
    /// 検査用。`WSARecvFrom`を呼んだ回数。
    #[cfg(test)]
    posted: u32,
}

// SAFETY: `io`とイベントはこの値だけが持ち、触るのは`&mut self`の関数と`Drop`だけ。
// 結果の読み取り・取り消し・イベントの待ちは、受信を出したスレッドと別のスレッドから呼んでよい（Win32の決まり）。
// 受信を出したスレッドが先に終わるとその受信は取り消される。`recv`はエラーを1回返し、次に呼ばれたときに出し直す。
unsafe impl Send for UdpRecv {}

impl UdpRecv {
    /// メモリを確保するのはここだけ。受信は最初の`recv`で出す。
    pub fn new(sock: Arc<UdpSocket>) -> io::Result<UdpRecv> {
        // SAFETY: 属性NULL・手動リセット・最初は非シグナル状態・名前NULLを渡すだけ。
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let io = Box::new(Io {
            ov: OVERLAPPED::default(),
            from: SOCKADDR_STORAGE::default(),
            from_len: 0,
            flags: 0,
            buf: [0; RECV_BUF],
        });
        Ok(UdpRecv {
            sock,
            io: NonNull::from(Box::leak(io)),
            event,
            pending: false,
            #[cfg(test)]
            posted: 0,
        })
    }

    /// 1通を`limit`まで待って受信する（ms単位。端数は切り捨て）。届かなければ`TimedOut`。
    /// 次の受信はここでは出さず、次に呼ばれたときに出す。受信した1通を早く返すため。
    /// その間に届いた分はソケットの受信バッファに残る。
    pub fn recv(&mut self, limit: Duration) -> io::Result<(&[u8], SocketAddr)> {
        let done = !self.pending && self.post()?;
        if !done {
            let ms = u32::try_from(limit.as_millis()).map_or(INFINITE - 1, |m| m.min(INFINITE - 1));
            // SAFETY: `event`は`new`で作ってまだ閉じていない。
            match unsafe { WaitForSingleObject(self.event, ms) } {
                WAIT_OBJECT_0 => {}
                WAIT_TIMEOUT => return Err(ErrorKind::TimedOut.into()),
                _ => return Err(io::Error::last_os_error()),
            }
        }
        let n = match self.finish(false) {
            Some(r) => r?,
            None => return Err(ErrorKind::TimedOut.into()),
        };
        // SAFETY: 受信は完了したので次の`recv`（`&mut self`）までカーネルも自分も書かない。戻り値は`self`を借りている。
        let io = unsafe { self.io.as_ref() };
        let from = sockaddr(&io.from).ok_or(ErrorKind::InvalidData)?;
        Ok((io.buf.get(..n).unwrap_or(&[]), from))
    }

    /// 受信を出す。戻り値: その場で完了したかどうか。falseなら届くのを待つ。
    fn post(&mut self) -> io::Result<bool> {
        #[cfg(test)]
        {
            self.posted += 1;
        }
        let io = self.io.as_ptr();
        // SAFETY: 受信は出していない（呼ぶのは`pending`がfalseのときだけ）ので`io`に触るのは自分だけ。
        let bufs = unsafe {
            (*io).ov = OVERLAPPED {
                hEvent: self.event,
                ..Default::default()
            };
            (*io).from_len = size_of::<SOCKADDR_STORAGE>() as i32;
            (*io).flags = 0;
            WSABUF {
                len: RECV_BUF as u32,
                buf: (&raw mut (*io).buf).cast(),
            }
        };
        // SAFETY: ソケットは`sock`が開いたまま持つ（stdのソケットはオーバーラップの属性つき）。
        // 渡している`io`の中の場所は受信が完了するまで動かさず解放しない（`Drop`が取り消して待つ）。
        // `bufs`はこの呼び出しの中でコピーされる（Winsockの決まり）。受信した長さは`finish`で読むのでNULL。
        let r = unsafe {
            WSARecvFrom(
                self.socket(),
                &bufs,
                1,
                null_mut(),
                &raw mut (*io).flags,
                (&raw mut (*io).from).cast(),
                &raw mut (*io).from_len,
                &raw mut (*io).ov,
                None,
            )
        };
        if r == 0 {
            self.pending = true;
            return Ok(true);
        }
        // SAFETY: 引数のない呼び出し。
        let e = unsafe { WSAGetLastError() };
        if e == WSA_IO_PENDING {
            self.pending = true;
            return Ok(false);
        }
        // ほかのエラーなら受信は出ていない。
        Err(io::Error::from_raw_os_error(e))
    }

    /// 出した受信の結果を読む。完了していなければ`None`。`wait`がtrueなら完了するまで待つ。
    fn finish(&mut self, wait: bool) -> Option<io::Result<usize>> {
        let (mut n, mut flags) = (0u32, 0u32);
        // SAFETY: `ov`は`post`で渡したもので`io`を捨てるまで有効。`n`と`flags`はこの呼び出しの間生きている。
        let ok = unsafe {
            WSAGetOverlappedResult(
                self.socket(),
                &raw const (*self.io.as_ptr()).ov,
                &mut n,
                i32::from(wait),
                &mut flags,
            )
        };
        if ok != 0 {
            self.pending = false;
            return Some(Ok(n as usize));
        }
        // SAFETY: 引数のない呼び出し。
        let e = unsafe { WSAGetLastError() };
        // 結果を聞く呼び出しだけが失敗し、受信はまだ出ていることがある。`Internal`の状態で見分ける。
        // SAFETY: `ov`は上と同じ。カーネルが書き込みうるので参照を作らずに読む。
        let state = unsafe { (&raw const (*self.io.as_ptr()).ov.Internal).read_volatile() };
        if e == WSA_IO_INCOMPLETE || state == STATUS_PENDING as usize {
            return None;
        }
        self.pending = false;
        Some(Err(io::Error::from_raw_os_error(e)))
    }

    fn socket(&self) -> SOCKET {
        self.sock.as_raw_socket() as SOCKET
    }
}

impl Drop for UdpRecv {
    fn drop(&mut self) {
        if self.pending {
            // SAFETY: ソケットは`sock`が開いたまま持ち、`ov`は`post`で渡したもの。すでに完了していれば何も起きない。
            let cancelled = unsafe {
                CancelIoEx(self.socket() as HANDLE, &raw const (*self.io.as_ptr()).ov) != 0
                    || GetLastError() == ERROR_NOT_FOUND
            };
            // 取り消せなかったら次の1通が届くまで完了しないので待たない。
            // 完了を確認できなければ`io`とイベントは解放せずに残す。カーネルが後から書き込みうるため。
            if self.finish(cancelled).is_none() {
                return;
            }
        }
        // SAFETY: 受信は出ていないので`io`とイベントを使うものはない。どちらも`new`で作り、解放するのはここの1回だけ。
        unsafe {
            CloseHandle(self.event);
            drop(Box::from_raw(self.io.as_ptr()));
        }
    }
}

/// 送信元のアドレス。IPv4でもIPv6でもなければ`None`。
fn sockaddr(s: &SOCKADDR_STORAGE) -> Option<SocketAddr> {
    let p: *const SOCKADDR_STORAGE = s;
    match s.ss_family {
        AF_INET => {
            // SAFETY: `SOCKADDR_STORAGE`はどのアドレスの型よりも大きく、整列も足りる。中身は整数だけ。
            let a = unsafe { &*p.cast::<SOCKADDR_IN>() };
            // SAFETY: 共用体はどの見方でも同じ4バイトの整数。
            let ip = unsafe { a.sin_addr.S_un.S_addr };
            let ip = Ipv4Addr::from(ip.to_ne_bytes());
            Some(SocketAddrV4::new(ip, u16::from_be(a.sin_port)).into())
        }
        AF_INET6 => {
            // SAFETY: 同上。
            let a = unsafe { &*p.cast::<SOCKADDR_IN6>() };
            // SAFETY: 共用体はどの見方でも同じ16バイトと4バイトの整数。
            let (ip, scope) = unsafe { (a.sin6_addr.u.Byte, a.Anonymous.sin6_scope_id) };
            let port = u16::from_be(a.sin6_port);
            Some(SocketAddrV6::new(Ipv6Addr::from(ip), port, a.sin6_flowinfo, scope).into())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Networking::WinSock::{WSAECONNRESET, WSAEMSGSIZE};

    const NOW: Duration = Duration::ZERO;
    const LONG: Duration = Duration::from_secs(5);

    fn bind(ip: &str) -> io::Result<(Arc<UdpSocket>, SocketAddr)> {
        let s = UdpSocket::bind((ip, 0))?;
        let a = s.local_addr()?;
        Ok((Arc::new(s), a))
    }

    fn open() -> (UdpRecv, Arc<UdpSocket>, SocketAddr) {
        let (s, a) = bind("127.0.0.1").unwrap();
        (UdpRecv::new(Arc::clone(&s)).unwrap(), s, a)
    }

    /// 誰も受けないアドレス。ポートは`mine`が使っているので並んで走る検査に割り当てられない。
    fn nobody(mine: SocketAddr) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 2], mine.port()))
    }

    fn times_out(rx: &mut UdpRecv, limit: Duration) {
        let e = rx.recv(limit).expect_err("何も送っていない");
        assert_eq!(e.kind(), ErrorKind::TimedOut);
    }

    #[test]
    fn a_datagram_after_timeouts_lands_in_the_receive_posted_before_them() {
        let (mut rx, _s, to) = open();
        let (tx, from) = bind("127.0.0.1").unwrap();
        for _ in 0..3 {
            times_out(&mut rx, Duration::from_millis(1));
        }
        tx.send_to(b"late", to).unwrap();
        assert_eq!(rx.recv(LONG).unwrap(), (&b"late"[..], from));
        assert_eq!(rx.posted, 1, "時間切れのたびに受け取りを出し直した");
        times_out(&mut rx, NOW);
        assert_eq!(rx.posted, 2);
    }

    #[test]
    fn the_first_receive_waits_and_wakes_when_a_datagram_arrives() {
        let (mut rx, _s, to) = open();
        let sender = std::thread::spawn(move || {
            let (tx, _) = bind("127.0.0.1").unwrap();
            std::thread::sleep(Duration::from_millis(20));
            tx.send_to(b"hi", to).unwrap();
        });
        let t0 = std::time::Instant::now();
        assert_eq!(rx.recv(LONG).unwrap().0, b"hi");
        assert!(t0.elapsed() < LONG / 2, "{:?}", t0.elapsed());
        sender.join().unwrap();
    }

    /// イベントがシグナル状態のまま残ると待ちがすぐ終わり受信スレッドが休まず回り続ける。
    #[test]
    fn a_timeout_after_a_received_datagram_really_waits() {
        let (mut rx, _s, to) = open();
        let (tx, _) = bind("127.0.0.1").unwrap();
        for posted_first in [true, false] {
            if posted_first {
                times_out(&mut rx, NOW);
            }
            tx.send_to(b"x", to).unwrap();
            assert_eq!(rx.recv(LONG).unwrap().0, b"x");
            for _ in 0..2 {
                let t0 = std::time::Instant::now();
                times_out(&mut rx, Duration::from_millis(40));
                let waited = t0.elapsed();
                assert!(
                    waited >= Duration::from_millis(20),
                    "{posted_first} {waited:?}"
                );
            }
        }
    }

    #[test]
    fn queued_datagrams_come_in_order_with_their_senders_on_both_families() {
        for ip in ["127.0.0.1", "::1"] {
            let (s, to) = match bind(ip) {
                Ok(x) => x,
                Err(e) if ip == "::1" => {
                    println!("IPV6-UNMEASURED: この PC では [::1] を bind できない（{e}）");
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            let mut rx = UdpRecv::new(s).unwrap();
            let (a, b) = (bind(ip).unwrap(), bind(ip).unwrap());
            // 1通目は出してある受信に入り、残りはソケットの受信バッファに入る。
            times_out(&mut rx, NOW);
            for i in 0..20u8 {
                let (tx, _) = if i % 3 == 0 { &a } else { &b };
                tx.send_to(&vec![i; usize::from(i)], to).unwrap();
            }
            for i in 0..20u8 {
                let from = if i % 3 == 0 { a.1 } else { b.1 };
                let want = vec![i; usize::from(i)];
                assert_eq!(rx.recv(LONG).unwrap(), (&want[..], from), "{ip} {i}");
            }
            times_out(&mut rx, NOW);
        }
    }

    #[test]
    fn a_too_big_datagram_is_an_error_and_the_next_one_still_arrives() {
        let (mut rx, _s, to) = open();
        let (tx, from) = bind("127.0.0.1").unwrap();
        for posted_first in [true, false] {
            if posted_first {
                times_out(&mut rx, NOW);
            }
            tx.send_to(&[1; RECV_BUF + 1], to).unwrap();
            tx.send_to(&[2; RECV_BUF], to).unwrap();
            let e = rx.recv(LONG).expect_err("バッファより大きい");
            assert_eq!(e.raw_os_error(), Some(WSAEMSGSIZE), "{posted_first}");
            assert_eq!(rx.recv(LONG).unwrap(), (&[2u8; RECV_BUF][..], from));
        }
    }

    #[test]
    fn a_connection_reset_is_an_error_and_the_next_one_still_arrives() {
        let (mut rx, s, to) = open();
        let (tx, from) = bind("127.0.0.1").unwrap();
        let gone = nobody(to);
        for posted_first in [true, false] {
            if posted_first {
                times_out(&mut rx, NOW);
            }
            s.send_to(b"x", gone).unwrap();
            let e = rx.recv(LONG).expect_err("閉じたポートへ送った");
            assert_eq!(e.kind(), ErrorKind::ConnectionReset);
            assert_eq!(e.raw_os_error(), Some(WSAECONNRESET), "{posted_first}");
            tx.send_to(b"alive", to).unwrap();
            assert_eq!(rx.recv(LONG).unwrap(), (&b"alive"[..], from));
        }
    }

    /// 取り消さずに捨てると後から届いた1通が出したままの受信に入り、ソケットからは読めなくなる。
    #[test]
    fn dropping_with_a_receive_posted_cancels_it_even_when_unwinding() {
        for unwinding in [false, true] {
            let (mut rx, s, to) = open();
            times_out(&mut rx, NOW);
            assert!(rx.pending);
            if unwinding {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    let _rx = rx;
                    std::panic::resume_unwind(Box::new(()));
                }));
                assert!(r.is_err());
            } else {
                drop(rx);
            }
            let (tx, from) = bind("127.0.0.1").unwrap();
            tx.send_to(b"after", to).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            let mut buf = [0u8; 16];
            let (n, a) = s.recv_from(&mut buf).expect("捨てた受け取りに入った");
            assert_eq!((&buf[..n], a), (&b"after"[..], from));
            assert_eq!(Arc::strong_count(&s), 1, "ソケットを持ったまま");
        }
    }

    #[test]
    fn receiving_never_allocates() {
        let (mut rx, s, to) = open();
        let gone = nobody(to);
        let before = crate::test_alloc::count();
        let empty = rx.recv(NOW).err().map(|e| e.kind());
        let _ = s.send_to(b"x", to);
        let got = rx.recv(LONG).is_ok();
        let _ = s.send_to(&[0; RECV_BUF + 1], to);
        let big = rx.recv(LONG).err().and_then(|e| e.raw_os_error());
        let _ = s.send_to(b"x", gone);
        let reset = rx.recv(LONG).err().and_then(|e| e.raw_os_error());
        let used = crate::test_alloc::count() - before;
        assert_eq!(used, 0, "受信の経路で確保した");
        assert_eq!(
            (empty, got, big, reset),
            (
                Some(ErrorKind::TimedOut),
                true,
                Some(WSAEMSGSIZE),
                Some(WSAECONNRESET)
            )
        );
    }
}
