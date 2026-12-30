//! 観戦のホストの検査で使う偽の観戦者（検査のときだけ使う）。
//! - `Observer`: coreの`Watcher`を別のスレッドで動かし、受けた記録を全部残す。ACKを返さない・途中で消えるなどの振る舞いも選べる
//! - `attach`: 本物と同じ部品で観戦のホストを用意し、観戦者を接続させる
//! - `fold`: 受けた記録の列を種類ごとに分ける。期待する値と比べるときに使う
//!
//! `spectate_host.rs`・`netplay/loopback.rs`・`netplay/spectate_tests.rs`の検査が使う。
#![forbid(unsafe_code)]

use std::io::Write as _;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use higanr_core::code;
use higanr_core::handshake::Name;
use higanr_core::link::Outlet;
use higanr_core::selection::Agreed;
use higanr_core::spectate::{Watcher, WatcherConfig, WatcherCounts};
use higanr_core::wire::{ByeReason, Record, Seat, Select, Step};

use crate::net_udp::RecvThread;
use crate::netplay::NetPlay;
use crate::udp_recv_win::UdpRecv;

/// ACKを返さない観戦者が受けられる記録の数の上限。ホストの送信ウィンドウと同じ。
pub const NOACK_WINDOW: usize = higanr_core::spectate::SEND_WINDOW as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Behavior {
    Normal,
    /// JOINは送るが、届いたSTREAMにACKを返さない。ホストの送信は`NOACK_WINDOW`で止まる。
    NoAck,
    /// JOINを1回送った後は受信も送信もしない。ソケットは開いたまま。
    Silent,
    /// 記録を`n`個受けたらソケットを閉じて消える。その後のホストの送信にはICMPのport unreachableが返る。
    Vanish(usize),
}

#[derive(Debug)]
pub struct Seen {
    pub recs: Vec<(u32, Record)>,
    pub counts: WatcherCounts,
    pub joined: bool,
    pub datagrams: u32,
    /// 受けたデータグラムの長さの合計。loopbackでは失われないのでホストが送った量と同じ。
    pub bytes: u64,
    /// `recs`の各記録を取り出した時刻。並びは`recs`と同じ。ホストが書いてから観戦者が使えるまでの遅れを測る。
    pub popped: Vec<Instant>,
}

struct UdpOut<'a>(&'a UdpSocket);

impl Outlet for UdpOut<'_> {
    fn send(&mut self, to: SocketAddr, bytes: &[u8]) {
        let _ = self.0.send_to(bytes, to);
    }
}

struct NullOut;

impl Outlet for NullOut {
    fn send(&mut self, _to: SocketAddr, _bytes: &[u8]) {}
}

pub struct Observer {
    pub behavior: Behavior,
    stop: Arc<AtomicBool>,
    end: Arc<AtomicBool>,
    join: Option<JoinHandle<Seen>>,
}

impl Observer {
    /// `code_text`: 観戦用のコード（`spectate_code.txt`の中身） / `nonce`: 観戦者ごとに違う値にする
    pub fn spawn(code_text: &str, behavior: Behavior, nonce: u64) -> Observer {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let c = code::read_spectate(code_text, now).expect("観戦用のコードが読める");
        let stop = Arc::new(AtomicBool::new(false));
        let end = Arc::new(AtomicBool::new(false));
        let join = {
            let (stop, end) = (Arc::clone(&stop), Arc::clone(&end));
            std::thread::spawn(move || observe(c, behavior, nonce, &stop, &end))
        };
        Observer {
            behavior,
            stop,
            end,
            join: Some(join),
        }
    }

    pub fn saw_end(&self) -> bool {
        self.end.load(Ordering::Acquire)
    }

    pub fn wait_end(&self, limit: Duration) -> bool {
        let t0 = Instant::now();
        while !self.saw_end() && t0.elapsed() < limit {
            std::thread::sleep(Duration::from_millis(2));
        }
        self.saw_end()
    }

    pub fn finish(mut self) -> Seen {
        self.stop.store(true, Ordering::Release);
        self.join
            .take()
            .expect("まだ join していない")
            .join()
            .expect("観戦者のスレッドがパニックしない")
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn observe(
    c: code::SpectateCode,
    behavior: Behavior,
    nonce: u64,
    stop: &AtomicBool,
    end: &AtomicBool,
) -> Seen {
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").expect("loopback に bind できる"));
    let mut rx = UdpRecv::new(Arc::clone(&sock)).expect("受信の用意ができる");
    let mut w = Watcher::new(WatcherConfig {
        session_id: c.code.session_id,
        secret: c.code.secret.expect("観戦用のコードは秘密を持つ"),
        nonce,
        name: Name::new("watcher"),
        host: c.code.candidates,
        // 本物の観戦者と同じく、ホストの公開鍵は観戦用のコードから取り、自分の鍵の種はOSの乱数で作る。
        host_public: c.host_public,
        key_seed: crate::net_udp::draw_key_seed().expect("OS の乱数が引ける"),
    });
    let t0 = Instant::now();
    let mut seen = Seen {
        recs: Vec::new(),
        counts: WatcherCounts::default(),
        joined: false,
        datagrams: 0,
        bytes: 0,
        popped: Vec::new(),
    };
    let mut join_sent = false;
    while !stop.load(Ordering::Acquire) {
        let now = t0.elapsed().as_millis() as u32;
        if behavior == Behavior::Silent {
            if !join_sent {
                w.poll(now, &mut UdpOut(&sock));
                join_sent = true;
            }
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        if let Ok((bytes, from)) = rx.recv(Duration::from_millis(1)) {
            seen.datagrams += 1;
            seen.bytes += bytes.len() as u64;
            if behavior == Behavior::NoAck {
                w.on_datagram(from, bytes, now, &mut NullOut);
            } else {
                w.on_datagram(from, bytes, now, &mut UdpOut(&sock));
            }
        }
        if behavior == Behavior::NoAck && w.is_joined() {
            w.poll(now, &mut NullOut);
        } else {
            w.poll(now, &mut UdpOut(&sock));
        }
        while let Some((i, r)) = w.pop_indexed() {
            seen.recs.push((i, r));
            seen.popped.push(Instant::now());
            if matches!(r, Record::End(_)) {
                end.store(true, Ordering::Release);
            }
        }
        if let Behavior::Vanish(n) = behavior
            && seen.recs.len() >= n
        {
            break;
        }
    }
    seen.counts = w.counts();
    seen.joined = w.is_joined();
    seen
}

/// 観戦のホストを用意し、`behaviors`の数だけ観戦者を接続させる。全員のJOINをホストが受けるまで待つ。
/// 用意には本物（`spectate_host::arm`と`commit`）と同じ部品を使う。リングバッファは`np`に、送信側は受信スレッド`rx`に渡す。
/// `local`: 対戦用受信ソケットのアドレス / `session`: 対戦のsession（観戦用のsessionは別に作られる）
pub fn attach(
    np: &mut NetPlay,
    rx: &RecvThread,
    local: SocketAddr,
    session: u32,
    behaviors: &[Behavior],
) -> Vec<Observer> {
    attach_with_code(np, rx, local, session, behaviors).0
}

/// 観戦者の準備がこれより長くかかったら内訳を標準エラーに出す。普段は1秒かからない。
const SLOW_ATTACH: Duration = Duration::from_secs(2);

/// `attach`と同じ。観戦用のコード（`spectate_code.txt`の中身）も返す。DLLの観戦者を後から足す検査が使う。
pub fn attach_with_code(
    np: &mut NetPlay,
    rx: &RecvThread,
    local: SocketAddr,
    session: u32,
    behaviors: &[Behavior],
) -> (Vec<Observer>, String) {
    let ini = format!(
        "[netplay]\nenable = 1\nbind = 127.0.0.1:0\npeer = 127.0.0.1:9\nsession = {session}\n[spectate]\nenable = 1\n"
    );
    let s = crate::net_config::from_text(&ini).unwrap().unwrap();
    let t0 = Instant::now();
    let p = crate::spectate_host::prepare(&s, local).expect("観戦のホストを用意できる");
    let prepared = t0.elapsed();
    np.set_spectate(Arc::clone(&p.ring));
    assert!(rx.install_spectate(p.sender));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !rx.spectate_active() {
        assert!(
            Instant::now() < deadline,
            "受信スレッドが観戦のホストを取らない"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let installed = t0.elapsed();
    let observers: Vec<Observer> = behaviors
        .iter()
        .enumerate()
        .map(|(i, &b)| Observer::spawn(&p.code_text, b, 0x100 + i as u64))
        .collect();
    while rx.spectate_snapshot().map_or(0, |s| s.host.joined) < behaviors.len() as u64 {
        assert!(
            Instant::now() < deadline,
            "観戦者が全員入らない: {:?}",
            rx.spectate_snapshot()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let joined = t0.elapsed();
    if joined > SLOW_ATTACH {
        // `eprintln!`はlibtestが取り込んで合格した検査では表示しないので直接書く。
        let _ = writeln!(
            std::io::stderr(),
            "観戦者の準備が遅い: 用意 {prepared:?} / 受信スレッドの受け取り {installed:?} / 全員の入室 {joined:?}（開始からの時間）"
        );
    }
    (observers, p.code_text)
}

/// サイドごとのSELECTの記録の期待値を揃った値から作る。
/// 本物が使う`spectate::select_records`は呼ばない。同じ間違いがあっても検査が通ってしまうため。
pub fn expected_selects(own_seat: Seat, own: Select, a: &Agreed) -> [Record; 2] {
    let common = |s: Select| Select {
        map: a.map,
        difficulty: a.difficulty,
        cpu_1p: a.cpu_1p,
        cpu_2p: a.cpu_2p,
        background: a.background,
        rng_seed: a.rng_seed,
        ..s
    };
    let p1 = if own_seat == Seat::P1 { own } else { a.peer };
    let p2 = if own_seat == Seat::P2 { own } else { a.peer };
    [
        Record::Select {
            seat: Seat::P1,
            sel: common(p1),
        },
        Record::Select {
            seat: Seat::P2,
            sel: common(p2),
        },
    ]
}

/// 受けた記録を種類ごとに分けたもの。`frames`は（マッチの番号, フレーム, 1Pのワード, 2Pのワード）。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Folded {
    pub frames: Vec<(u16, u32, u16, u16)>,
    pub segs: Vec<u16>,
    pub steps: Vec<Step>,
    pub menus: Vec<(u16, u16)>,
    pub selects: Vec<(Seat, Select)>,
    pub ends: Vec<ByeReason>,
    pub names: Vec<(Seat, String)>,
    pub stats: Vec<(u16, u8, u8)>,
    pub checks: Vec<(higanr_core::wire::CheckKind, higanr_core::wire::WatchCheck)>,
}

/// 記録の列を種類ごとに分ける。`Seg`より前に`Frame`があればパニックする。
pub fn fold(recs: &[Record]) -> Folded {
    let mut f = Folded::default();
    let mut seg: Option<u16> = None;
    for r in recs {
        match *r {
            Record::Seg { seg: s } => {
                seg = Some(s);
                f.segs.push(s);
            }
            Record::Frame { frame, p1, p2 } => {
                f.frames
                    .push((seg.expect("Frame の前に Seg が無い"), frame, p1, p2))
            }
            Record::Step(s) => f.steps.push(s),
            Record::Menu { p1, p2 } => f.menus.push((p1, p2)),
            Record::Select { seat, sel } => f.selects.push((seat, sel)),
            Record::End(reason) => f.ends.push(reason),
            Record::Name { seat, len, bytes } => {
                let text = bytes
                    .get(..usize::from(len))
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .unwrap_or("");
                f.names.push((seat, text.to_string()));
            }
            Record::Stats {
                ping_ms,
                latency,
                rollback,
            } => f.stats.push((ping_ms, latency, rollback)),
            Record::Check { kind, check } => f.checks.push((kind, check)),
        }
    }
    f
}
