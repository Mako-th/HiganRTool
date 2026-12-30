//! 観戦のホスト（`SpectateHost`）と観戦者（`Watcher`）の検査。
//! - 組み合わせた動き（`Sim`）: 2つを模型のネットワークで接続し、観戦者が受け取った記録がホストの積んだ記録と一致することを見る
//! - 直接の検査: ウィンドウ・リングバッファ・人数の境目と、JOINやACKを受け付ける条件を見る
//!
//! ネットワークの模型（`Net`）ではパケットが失われる・重複する・順番が入れ替わる。観戦者が遅れて入る場合と途中で黙る場合も試す。
//! 時刻は1 msずつ進め、乱数の種は固定する。実際のUDPと時計は使わない。
//! ホストは16 msごと（約60 fps）に記録を1つ積む。両側の`poll`は毎ms呼ぶ。

use higanr_core::auth::{AuthKey, Secret};
use higanr_core::bits512::Bits512;
use higanr_core::candidate::Candidates;
use higanr_core::handshake::Name;
use higanr_core::link::Outlet;
use higanr_core::seal::{DirKeys, Ephemeral, KeySeed, Sender, Seq};
use higanr_core::spectate::{
    AGREE_BURST, AGREE_WINDOW_MS, ASM_CAP, Assembler, DropReason, HEARTBEAT_MS, HostConfig,
    HostEvent, JOIN_RESEND_MS, MAX_SPECTATORS, PushError, REFUSE_GAP_MS, REJOIN_MS, REKEY_GAP_MS,
    RESEND_INIT_MS, RESEND_MAX_MS, RESEND_MIN_MS, SEND_WINDOW, SILENT_MS, SpectateHost, UNACKED_MS,
    Watcher, WatcherConfig,
};
use higanr_core::wire::{
    self, ByeReason, MAX_DATAGRAM, MAX_STREAM_RECORDS, Message, Record, Seat, Select, SpectateJoin,
    SpectateStream, Step, StepKind,
};
use std::net::SocketAddr;

/// 細い上りを対戦のパケットと観戦者への送信が共有する模型。
#[path = "spectate_model/bandwidth.rs"]
mod bandwidth;
/// 遅れて入った観戦者が追いつくまでの模型。
#[path = "spectate_model/catchup.rs"]
mod catchup;
/// 続きから受け取るJOINと、ホストが持つ中継の木のフィールドの検査。
#[path = "spectate_model/resume.rs"]
mod resume;
/// 送り直しの間隔・早い送り直し・送信の上限を直接見る検査。
#[path = "spectate_model/sending.rs"]
mod sending;

const HOST: SocketAddr = SocketAddr::new(
    std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)),
    47_000,
);
const SID: u32 = 0x5EC7_0001;
/// 上限を1人超えた観戦者の番号（`addr`とnonceに使う）。
const OVER: u16 = MAX_SPECTATORS as u16 + 1;

fn addr(n: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 47_100 + n))
}

fn secret() -> Secret {
    Secret([0x5A; 16])
}

fn key() -> AuthKey {
    AuthKey::derive(&secret(), SID)
}

fn host_cfg() -> HostConfig {
    HostConfig {
        session_id: SID,
        secret: secret(),
        key_seed: KeySeed([0x48; 32]),
    }
}

/// 観戦者の使い捨ての鍵の種。JOINのnonceから決めるので検査の側でも同じ鍵を作れる（`wkeys`）。
fn wseed(nonce: u64) -> KeySeed {
    let mut s = [0u8; 32];
    for (i, b) in s.iter_mut().enumerate() {
        *b = (nonce.rotate_left(i as u32 * 3) as u8) ^ (i as u8) ^ 0xA7;
    }
    KeySeed(s)
}

/// nonceが`nonce`の観戦者が使う鍵。送信用は観戦者 → ホスト、受信用はホスト → 観戦者の向き。
fn wkeys(nonce: u64) -> DirKeys {
    remember(nonce);
    Ephemeral::from_seed(&wseed(nonce))
        .dir_keys(&host_cfg().public(), false, SID, &key())
        .expect("鍵が作れる")
}

thread_local! {
    /// このスレッドの検査で使った観戦者のnonce。暗号化したパケットを`open_any`で開くときに順に試す。
    static NONCES: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn remember(nonce: u64) {
    NONCES.with(|v| {
        let mut v = v.borrow_mut();
        if !v.contains(&nonce) {
            v.push(nonce);
        }
    });
}

fn watcher_cfg(n: u16) -> WatcherConfig {
    let nonce = 0xA000 + u64::from(n);
    remember(nonce);
    WatcherConfig {
        session_id: SID,
        secret: secret(),
        nonce,
        name: Name::new(&format!("w{n}")),
        host: Candidates::from_addrs(&[HOST]).expect("loopback"),
        host_public: host_cfg().public(),
        key_seed: wseed(nonce),
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

struct InFlight {
    at: u32,
    seq: u64,
    from: SocketAddr,
    to: SocketAddr,
    bytes: Vec<u8>,
}

struct Net {
    q: Vec<InFlight>,
    rng: Rng,
    seq: u64,
    /// `base`: 片道の時間の最小（ms。1以上） / `jitter`: それに足すばらつきの最大（ms）。ばらつきで順番が入れ替わる
    base: u32,
    jitter: u32,
    drop_pct: u64,
    dup_pct: u64,
    /// 黙っている観戦者。送信元か宛先がここにあるパケットは全部捨てる。
    dead: Vec<SocketAddr>,
    sent: u64,
    host_bytes: u64,
    host_pkts: u64,
    watcher_pkts: u64,
    watcher_bytes: u64,
    dropped: u64,
    /// 宛先ごとに、届けたパケットの送った順の番号（`seq`）の最大。これより古いパケットが後から届いた回数を`reordered`に数える。
    max_seq: std::collections::HashMap<SocketAddr, u64>,
    reordered: u64,
    /// ホストが送ったバイト数の1秒ごとの合計（添字 = 秒）。
    host_sec: Vec<u64>,
    /// `Some`ならホストの送信（対戦のパケットと観戦者への送信）が全部この上りを通る。帯域と列の長さに限りがある（`bandwidth`）。
    uplink: Option<bandwidth::Uplink>,
}

impl Net {
    fn new(seed: u64, base: u32, jitter: u32, drop_pct: u64, dup_pct: u64) -> Net {
        Net {
            q: Vec::new(),
            rng: Rng(seed),
            seq: 0,
            base,
            jitter,
            drop_pct,
            dup_pct,
            dead: Vec::new(),
            sent: 0,
            host_bytes: 0,
            host_pkts: 0,
            watcher_pkts: 0,
            watcher_bytes: 0,
            dropped: 0,
            max_seq: std::collections::HashMap::new(),
            reordered: 0,
            host_sec: Vec::new(),
            uplink: None,
        }
    }

    fn send(&mut self, now: u32, from: SocketAddr, to: SocketAddr, bytes: &[u8]) {
        self.sent += 1;
        if from == HOST {
            self.host_bytes += bytes.len() as u64;
            self.host_pkts += 1;
            let sec = (now / 1_000) as usize;
            if self.host_sec.len() <= sec {
                self.host_sec.resize(sec + 1, 0);
            }
            self.host_sec[sec] += bytes.len() as u64;
        } else {
            self.watcher_pkts += 1;
            self.watcher_bytes += bytes.len() as u64;
        }
        // 上りの出口を出る時刻。列に入りきらなければパケットは失われる。`uplink`がなければすぐに出る。
        let sent_at = match self.uplink.as_mut().filter(|_| from == HOST) {
            Some(u) => match u.enqueue(now, to, bytes.len()) {
                Some(t) => t,
                None => {
                    self.dropped += 1;
                    return;
                }
            },
            None => now,
        };
        if self.dead.contains(&from)
            || self.dead.contains(&to)
            || self.rng.below(100) < self.drop_pct
        {
            self.dropped += 1;
            return;
        }
        let copies = if self.rng.below(100) < self.dup_pct {
            2
        } else {
            1
        };
        for _ in 0..copies {
            let at = sent_at + self.base + self.rng.below(u64::from(self.jitter) + 1) as u32;
            self.seq += 1;
            self.q.push(InFlight {
                at,
                seq: self.seq,
                from,
                to,
                bytes: bytes.to_vec(),
            });
        }
    }
}

struct Tx<'a> {
    net: &'a mut Net,
    from: SocketAddr,
    now: u32,
}

impl Outlet for Tx<'_> {
    fn send(&mut self, to: SocketAddr, bytes: &[u8]) {
        self.net.send(self.now, self.from, to, bytes);
    }
}

struct W {
    addr: SocketAddr,
    w: Watcher,
    got: Vec<(u32, Record)>,
    got_at: Vec<u32>,
    start_at: u32,
    join_start: Option<u32>,
    consume_period: u32,
    next_consume: u32,
    max_pending: usize,
    /// 0 = パケットが届いたmsにすぐ受ける。
    /// 0以外 = ためておき、この周期（ms）の`tick_phase`の時刻にまとめて受ける。1フレームに1回だけ受けてACKを返す観戦者になる。
    tick_period: u32,
    tick_phase: u32,
    inbox: Vec<(SocketAddr, Vec<u8>)>,
    /// `Some`なら60 Hzの表示ごとに受けて記録を使い、早送りもする（`catchup::Display`）。
    /// このとき`consume_period`と`tick_period`は使わない。
    display: Option<Box<catchup::Display>>,
}

struct Sim {
    now: u32,
    net: Net,
    host: SpectateHost,
    watchers: Vec<W>,
    script: Vec<Record>,
    next_script: usize,
    next_push: u32,
    period: u32,
    log: Vec<Record>,
    push_at: Vec<u32>,
    /// ホストの`poll`を呼ぶ間隔（ms）。
    /// - 1: 毎ms。そのmsに届いたパケットを全部受けた後に1回呼ぶ
    /// - 2以上: この間隔のほかに、パケットを1通受けるたびにも呼ぶ。DLLの受信スレッドと同じ動き
    host_poll_every: u32,
    /// `poll` 1回でホストが送った通数の最大。
    max_poll_pkts: u64,
    /// `Some`ならホストと対戦相手がINPUTを送り合い、測った往復の時間を観戦者への送信へ渡す（`bandwidth`）。
    duel: Option<Box<bandwidth::Duel>>,
}

impl Sim {
    /// ホストの上りは十分に太いと測れたことにする。追いつきの送信が上限の速さから始まる。帯域の検査では`run_bw`が出口の帯域に替える。
    fn new(net: Net, mut host: SpectateHost, script: Vec<Record>) -> Sim {
        host.note_host_uplink(u32::MAX);
        Sim {
            now: 0,
            net,
            host,
            watchers: Vec::new(),
            script,
            next_script: 0,
            next_push: 1,
            period: 16,
            log: Vec::new(),
            push_at: Vec::new(),
            host_poll_every: 1,
            max_poll_pkts: 0,
            duel: None,
        }
    }

    fn add_watcher(&mut self, n: u16, start_at: u32, consume_period: u32, asm_cap: usize) {
        self.watchers.push(W {
            addr: addr(n),
            w: Watcher::with_assembler(watcher_cfg(n), Assembler::with_capacity(asm_cap)),
            got: Vec::new(),
            got_at: Vec::new(),
            start_at,
            join_start: None,
            consume_period,
            next_consume: 0,
            max_pending: 0,
            tick_period: 0,
            tick_phase: 0,
            inbox: Vec::new(),
            display: None,
        });
    }

    fn set_tick(&mut self, idx: usize, period: u32, phase: u32) {
        self.watchers[idx].tick_period = period;
        self.watchers[idx].tick_phase = phase;
    }

    /// ホストの`poll`を1回呼び、1回で送った通数の最大を更新する。最大は受信スレッドの1周の仕事の目安。
    fn poll_host(&mut self, now: u32) {
        if let Some(d) = &self.duel {
            self.host.note_delay(d.snapshot());
        }
        let before = self.net.host_pkts;
        let mut tx = Tx {
            net: &mut self.net,
            from: HOST,
            now,
        };
        self.host.poll(now, &mut tx);
        self.max_poll_pkts = self.max_poll_pkts.max(self.net.host_pkts - before);
    }

    fn tick(&mut self) {
        self.now += 1;
        let now = self.now;
        if self.next_script < self.script.len() && now >= self.next_push {
            let rec = self.script[self.next_script];
            match self.host.push(rec) {
                Ok(idx) => {
                    assert_eq!(idx as usize, self.log.len(), "番号が積んだ数と合わない");
                    self.log.push(rec);
                    self.push_at.push(now);
                }
                Err(e) => {
                    panic!("積めなかった: {e:?}（この検査のリングバッファは溢れない大きさのはず）")
                }
            }
            self.next_script += 1;
            self.next_push = now + self.period;
        }
        let mut q = std::mem::take(&mut self.net.q);
        q.sort_by_key(|p| (p.at, p.seq));
        let (due, later): (Vec<_>, Vec<_>) = q.into_iter().partition(|p| p.at <= now);
        self.net.q = later;
        let mut host_got = false;
        for p in due {
            let m = self.net.max_seq.entry(p.to).or_insert(0);
            if p.seq < *m {
                self.net.reordered += 1;
            } else {
                *m = p.seq;
            }
            if let Some(d) = self.duel.as_mut()
                && d.owns(&p)
            {
                d.on_packet(&p, now);
                // DLLの受信スレッドは対戦相手のパケットを受けるたびに観戦者への送信も進める。
                if p.to == HOST {
                    host_got = true;
                    if self.host_poll_every > 1 {
                        self.poll_host(now);
                    }
                }
                continue;
            }
            if p.to == HOST {
                host_got = true;
                let mut tx = Tx {
                    net: &mut self.net,
                    from: HOST,
                    now,
                };
                let ev = self.host.on_datagram(p.from, &p.bytes, now, &mut tx);
                if ev == HostEvent::Joined
                    && let Some(w) = self.watchers.iter_mut().find(|w| w.addr == p.from)
                    && w.join_start.is_none()
                {
                    w.join_start = Some(self.host.join_start());
                }
                // 2以上ならパケットを1通受けるたびに呼ぶ。
                if self.host_poll_every > 1 {
                    self.poll_host(now);
                }
            } else if let Some(w) = self.watchers.iter_mut().find(|w| w.addr == p.to)
                && now >= w.start_at
            {
                if w.tick_period > 0 || w.display.is_some() {
                    w.inbox.push((p.from, p.bytes));
                    continue;
                }
                let mut tx = Tx {
                    net: &mut self.net,
                    from: w.addr,
                    now,
                };
                w.w.on_datagram(p.from, &p.bytes, now, &mut tx);
            }
        }
        if (host_got && self.host_poll_every == 1) || now.is_multiple_of(self.host_poll_every) {
            self.poll_host(now);
        }
        // 対戦のパケットは同じmsの観戦者への送信の後に列へ入れる。列で待つ時間を少なく見積もらないため。
        if let Some(d) = self.duel.as_mut() {
            d.send_due(now, &mut self.net);
        }
        for w in &mut self.watchers {
            if now < w.start_at {
                continue;
            }
            let mut tx = Tx {
                net: &mut self.net,
                from: w.addr,
                now,
            };
            if let Some(d) = w.display.as_mut() {
                d.step(
                    now,
                    &mut w.w,
                    &mut w.inbox,
                    &mut w.got,
                    &self.push_at,
                    &mut tx,
                );
                continue;
            }
            if w.tick_period > 0 && now % w.tick_period == w.tick_phase {
                for (from, bytes) in std::mem::take(&mut w.inbox) {
                    w.w.on_datagram(from, &bytes, now, &mut tx);
                }
            }
            w.w.poll(now, &mut tx);
            w.max_pending = w.max_pending.max(w.w.pending());
            if w.consume_period == 0 {
                while let Some(r) = w.w.pop_indexed() {
                    w.got.push(r);
                    w.got_at.push(now);
                }
            } else if now >= w.next_consume
                && let Some(r) = w.w.pop_indexed()
            {
                w.got.push(r);
                w.got_at.push(now);
                w.next_consume = now + w.consume_period;
            }
        }
    }

    fn caught_up(&self) -> bool {
        self.next_script == self.script.len()
            && self.watchers.iter().all(|w| {
                self.net.dead.contains(&w.addr)
                    || w.got.last().map(|g| g.0 + 1) == Some(self.host.tail())
            })
    }

    fn run_until_caught_up(&mut self, limit_ms: u32) {
        while !self.caught_up() {
            assert!(
                self.now < limit_ms,
                "{limit_ms} ms で追いつかなかった: 積んだ {}/{}・観戦者の受け取り {:?}・ネットワーク {}/{} 落とした",
                self.next_script,
                self.script.len(),
                self.watchers
                    .iter()
                    .map(|w| w.got.len())
                    .collect::<Vec<_>>(),
                self.net.dropped,
                self.net.sent
            );
            self.tick();
        }
    }

    fn run_for(&mut self, ms: u32) {
        let end = self.now + ms;
        while self.now < end {
            self.tick();
        }
    }
}

fn select_of(rng: &mut Rng) -> Select {
    Select {
        match_no: rng.next() as u16,
        chara: rng.below(16) as u8,
        color: rng.below(2) as u8,
        life: rng.below(6) as u8,
        charge: rng.below(2) as u8,
        map: rng.below(16) as u8,
        difficulty: rng.below(4) as u8,
        cpu_1p: 0,
        cpu_2p: 0,
        background: 0,
        rng_seed: rng.next() as u16,
        option_digest: rng.next() as u32,
    }
}

/// ホストが積む記録の列を作る。マッチごとに`Seg` → 名前 → 選択画面（MENUの入力ワード・STEP・両サイドのSELECT）→ マッチの入力ワード。最後に`End`。
fn make_script(rng: &mut Rng, segs: u16, frames: u64) -> Vec<Record> {
    let mut v = Vec::new();
    for seg in 0..segs {
        v.push(Record::Seg { seg });
        // DLLのホストと同じく`Seg`の直後に両サイドの名前を積む。遅れて入った観戦者にも名前が届く。
        v.push(Record::name(Seat::P1, "p1-name".as_bytes()));
        v.push(Record::name(Seat::P2, "p2-name".as_bytes()));
        for k in 0..(20 + rng.below(20)) {
            v.push(Record::Menu {
                p1: rng.next() as u16,
                p2: rng.next() as u16,
            });
            if k % 9 == 4 {
                v.push(Record::Step(Step {
                    step: v.len() as u16,
                    kind: StepKind::Decide,
                    value: rng.below(32) as u8,
                    screen: 7 + rng.below(3) as u8,
                }));
            }
        }
        let sel = select_of(rng);
        v.push(Record::Select {
            seat: Seat::P1,
            sel,
        });
        v.push(Record::Select {
            seat: Seat::P2,
            sel: Select {
                chara: rng.below(16) as u8,
                ..sel
            },
        });
        for f in 0..(frames + rng.below(frames / 4 + 1)) {
            v.push(Record::Frame {
                frame: f as u32,
                p1: rng.next() as u16,
                p2: rng.next() as u16,
            });
        }
    }
    v.push(Record::End(ByeReason::Finished));
    v
}

fn assert_matches_host(sim: &Sim, w: &W, from: u32, label: &str) {
    let tail = sim.host.tail() as usize;
    assert_eq!(
        w.got.len(),
        tail - from as usize,
        "{label}: 受け取った数（番号 {from} から {tail} の手前まで）"
    );
    for (k, (idx, rec)) in w.got.iter().enumerate() {
        assert_eq!(
            *idx as usize,
            from as usize + k,
            "{label}: 番号が連続でない"
        );
        assert_eq!(
            *rec, sim.log[*idx as usize],
            "{label}: 番号 {idx} の記録が違う"
        );
    }
}

struct Chaos {
    name: &'static str,
    base: u32,
    jitter: u32,
    drop_pct: u64,
    dup_pct: u64,
}

const CHAOS: [Chaos; 4] = [
    Chaos {
        name: "乱れなし",
        base: 1,
        jitter: 0,
        drop_pct: 0,
        dup_pct: 0,
    },
    Chaos {
        name: "落とす 20% ＋ 重ねる 10% ＋ 順の入れ替わり（ばらつき 40 ms）",
        base: 5,
        jitter: 40,
        drop_pct: 20,
        dup_pct: 10,
    },
    Chaos {
        name: "重い（落とす 40% ＋ 重ねる 20% ＋ ばらつき 90 ms）",
        base: 10,
        jitter: 90,
        drop_pct: 40,
        dup_pct: 20,
    },
    Chaos {
        name: "順の入れ替わりだけ（落とさない。ばらつき 60 ms）",
        base: 2,
        jitter: 60,
        drop_pct: 0,
        dup_pct: 0,
    },
];

const SEEDS: [u64; 4] = [0x11, 0x2222, 0x33_3333, 0xDEAD_BEEF];

#[test]
fn a_spectator_from_the_start_gets_exactly_the_hosts_records() {
    let mut runs = 0;
    for c in &CHAOS {
        for &seed in &SEEDS {
            for consume_period in [0, 16] {
                let mut rng = Rng(seed ^ 0xF00D);
                let script = make_script(&mut rng, 3, 120);
                let mut sim = Sim::new(
                    Net::new(seed, c.base, c.jitter, c.drop_pct, c.dup_pct),
                    SpectateHost::with_capacity(host_cfg(), 4_096),
                    script,
                );
                sim.add_watcher(1, 0, consume_period, ASM_CAP);
                sim.run_until_caught_up(400_000);
                assert_matches_host(
                    &sim,
                    &sim.watchers[0],
                    0,
                    &format!("{} seed {seed:#x} 消費 {consume_period} ms", c.name),
                );
                let a = sim.watchers[0].w.assembler_counts();
                assert_eq!(a.jumps, 0, "リングバッファが溢れない実行で飛んだ");
                runs += 1;
                if c.drop_pct > 0 {
                    assert!(sim.net.dropped > 0, "{}: 落とせていない", c.name);
                    assert!(sim.host.counts().resends > 0, "{}: 送り直しが 0", c.name);
                }
                // 重複するか失われるネットワークでは重複が届く。ばらつきの大きいネットワークでは順番が入れ替わる。
                if c.drop_pct > 0 || c.dup_pct > 0 {
                    assert!(
                        a.dup > 0,
                        "{}: 重複が 1 つも来ていない（乱れが効いていない）",
                        c.name
                    );
                }
                if c.jitter >= 40 {
                    assert!(
                        sim.net.reordered > 0,
                        "{}: 順の入れ替わりが 1 つも起きていない（乱れが効いていない）",
                        c.name
                    );
                }
            }
        }
    }
    assert_eq!(runs, 32);
}

#[test]
fn a_late_joiner_starts_from_the_current_seg_head() {
    for &seed in &SEEDS {
        let mut rng = Rng(seed ^ 0xBEEF);
        let script = make_script(&mut rng, 3, 150);
        let join_at = (script.len() as u32 * 45 / 100) * 16;
        let mut sim = Sim::new(
            Net::new(seed, 4, 30, 15, 10),
            SpectateHost::with_capacity(host_cfg(), 4_096),
            script,
        );
        sim.add_watcher(1, join_at, 0, ASM_CAP);
        sim.run_until_caught_up(400_000);
        let w = &sim.watchers[0];
        let start = w.join_start.expect("ホストが JOIN を受けていない");
        assert!(
            start > 0,
            "seg 0 の間に入ってしまった（この検査の狙いは遅れた JOIN）"
        );
        assert!(
            matches!(sim.log[start as usize], Record::Seg { .. }),
            "流れの始まりが Seg でない"
        );
        assert_matches_host(&sim, w, start, &format!("seed {seed:#x}"));
        assert_eq!(
            w.w.assembler_counts().jumps,
            1,
            "遅れた JOIN は頭へ 1 回飛ぶ"
        );
    }
}

/// 選択の記録を`Seg`の前に積む並びの記録の列を作る。DLLのホストは`Seg`を先に積む（`make_script`の並び）。
/// 前置き（MENU・STEP・両サイドのSELECT）があるのは番号が偶数のマッチ。奇数のマッチは再戦なので前置きがない。最後に`End`。
/// 戻り値: （記録の列, 各マッチの始まりの番号, 各`Seg`の番号）。始まりは前置きの最初の記録。前置きがなければ`Seg`
fn make_real_script(rng: &mut Rng, segs: u16, frames: u64) -> (Vec<Record>, Vec<u32>, Vec<u32>) {
    let mut v = Vec::new();
    let mut heads = Vec::new();
    let mut seg_at = Vec::new();
    for seg in 0..segs {
        heads.push(v.len() as u32);
        if seg % 2 == 0 {
            for k in 0..(6 + rng.below(6)) {
                v.push(Record::Menu {
                    p1: rng.next() as u16,
                    p2: rng.next() as u16,
                });
                if k % 4 == 1 {
                    v.push(Record::Step(Step {
                        step: v.len() as u16,
                        kind: StepKind::Decide,
                        value: rng.below(32) as u8,
                        screen: 7 + rng.below(3) as u8,
                    }));
                }
            }
            let sel = select_of(rng);
            v.push(Record::Select {
                seat: Seat::P1,
                sel,
            });
            v.push(Record::Select {
                seat: Seat::P2,
                sel: Select {
                    chara: rng.below(16) as u8,
                    ..sel
                },
            });
        }
        seg_at.push(v.len() as u32);
        v.push(Record::Seg { seg });
        v.push(Record::name(Seat::P1, "p1-name".as_bytes()));
        v.push(Record::name(Seat::P2, "p2-name".as_bytes()));
        for f in 0..(frames + rng.below(frames / 4 + 1)) {
            v.push(Record::Frame {
                frame: f as u32,
                p1: rng.next() as u16,
                p2: rng.next() as u16,
            });
        }
    }
    v.push(Record::End(ByeReason::Finished));
    (v, heads, seg_at)
}

#[test]
fn a_late_joiner_gets_the_preamble_of_the_current_seg() {
    for &seed in &SEEDS {
        for join_seg in [0usize, 2, 3] {
            let mut rng = Rng(seed ^ 0xC0DE);
            let (script, heads, seg_at) = make_real_script(&mut rng, 4, 120);
            // `Seg`から40個後（約640 ms）にJOINを送り始める。JOINが何回か失われて送り直しても（250 msごと）まだ同じマッチの中にいる。
            let join_idx = seg_at[join_seg] + 40;
            let mut sim = Sim::new(
                Net::new(seed, 4, 30, 15, 10),
                SpectateHost::with_capacity(host_cfg(), 4_096),
                script,
            );
            sim.add_watcher(1, join_idx * 16, 0, ASM_CAP);
            sim.run_until_caught_up(400_000);
            let w = &sim.watchers[0];
            let start = w.join_start.expect("ホストが JOIN を受けていない");
            let label = format!("seed {seed:#x} seg {join_seg}");
            // マッチ3は再戦なので選択のあるマッチ2の前置きから始まる。
            let want = if join_seg == 3 { 2 } else { join_seg };
            assert_eq!(
                start, heads[want],
                "{label}: 流れの始まりが選択のある seg の始まりでない"
            );
            assert!(matches!(sim.log[start as usize], Record::Menu { .. }));
            if want == 2 {
                let selects = w
                    .got
                    .iter()
                    .filter(|(_, r)| matches!(r, Record::Select { .. }))
                    .count();
                assert_eq!(selects, 2, "{label}: SELECT を受け取れていない");
            }
            assert_matches_host(&sim, w, start, &label);
        }
    }
}

#[test]
fn a_slow_consumer_holds_the_window_without_overrun() {
    for &seed in &SEEDS {
        let mut rng = Rng(seed ^ 0x5107);
        let script = make_script(&mut rng, 2, 100);
        let mut sim = Sim::new(
            Net::new(seed, 3, 10, 10, 5),
            SpectateHost::with_capacity(host_cfg(), 4_096),
            script,
        );
        sim.add_watcher(1, 0, 32, 8);
        sim.run_until_caught_up(600_000);
        let w = &sim.watchers[0];
        assert_matches_host(&sim, w, 0, &format!("seed {seed:#x}"));
        assert!(
            w.max_pending <= 8,
            "連続の分が置き場を越えた: {}",
            w.max_pending
        );
        assert_eq!(
            w.w.assembler_counts().beyond,
            0,
            "ウィンドウの中の記録が置き場の外に出た（ホストがウィンドウを越えて流した）"
        );
        assert!(sim.now > sim.script.len() as u32 * 16 + 1_000);
    }
}

#[test]
fn a_spectator_behind_the_ring_jumps_to_a_seg_head() {
    for &seed in &SEEDS {
        let mut rng = Rng(seed ^ 0x7217);
        let script = make_script(&mut rng, 6, 70); // 1マッチは約120個でリングバッファの300個より少ない
        let mut sim = Sim::new(
            Net::new(seed, 2, 10, 5, 5),
            SpectateHost::with_capacity(host_cfg(), 300),
            script,
        );
        sim.add_watcher(1, 0, 0, ASM_CAP);
        sim.run_for(2_000);
        sim.net.dead.push(addr(1)); // 6秒黙る
        sim.run_for(6_000);
        sim.net.dead.clear();
        sim.run_until_caught_up(600_000);
        let w = &sim.watchers[0];
        let mut jumps = 0;
        let mut prev: Option<u32> = None;
        for (idx, rec) in &w.got {
            assert_eq!(*rec, sim.log[*idx as usize], "番号 {idx}");
            if let Some(p) = prev {
                assert!(*idx > p, "番号が戻った");
                if *idx != p + 1 {
                    assert!(
                        matches!(rec, Record::Seg { .. }),
                        "飛んだ先（番号 {idx}）が Seg の記録でない"
                    );
                    jumps += 1;
                }
            }
            prev = Some(*idx);
        }
        assert_eq!(prev, Some(sim.host.tail() - 1), "最後の記録まで届いた");
        assert!(
            jumps >= 1,
            "seed {seed:#x}: リングバッファから落ちたのに飛んでいない（検査の狙いが外れた）"
        );
        assert!(sim.host.counts().jumps >= 1);
        assert_eq!(sim.host.spectator_count(), 1, "黙っている間に外された");
    }
}

#[test]
fn a_spectator_over_the_limit_is_refused_and_a_silent_one_is_replaced() {
    let seed = 0x5EED_0005;
    let mut rng = Rng(seed);
    let script = make_script(&mut rng, 3, 200);
    let mut sim = Sim::new(
        Net::new(seed, 3, 25, 10, 5),
        SpectateHost::with_capacity(host_cfg(), 4_096),
        script,
    );
    for n in 1..=MAX_SPECTATORS as u16 {
        sim.add_watcher(n, 0, 0, ASM_CAP);
    }
    sim.add_watcher(OVER, 3_000, 0, ASM_CAP); // 上限の次の1人（断られる）
    let over = MAX_SPECTATORS;
    sim.run_for(9_000);
    assert_eq!(sim.host.spectator_count(), MAX_SPECTATORS);
    assert!(sim.host.counts().refused_full > 0);
    assert_eq!(sim.watchers[over].w.host_bye(), Some(ByeReason::Cancelled));
    assert!(
        !sim.watchers[over].w.is_joined(),
        "上限なのに {OVER} 人目が入った"
    );
    // 最後に入った1人が黙る。
    sim.net.dead.push(addr(MAX_SPECTATORS as u16));
    sim.run_for(SILENT_MS + 3_000);
    assert_eq!(sim.host.counts().silenced, 1);
    assert!(
        sim.watchers[over].w.is_joined(),
        "枠が空いたのに {OVER} 人目が入れない"
    );
    assert!(sim.watchers[over].join_start.is_some());
    sim.run_until_caught_up(600_000);
    for i in 0..MAX_SPECTATORS - 1 {
        assert_matches_host(&sim, &sim.watchers[i], 0, &format!("観戦者 {}", i + 1));
    }
    let last = &sim.watchers[over];
    assert_matches_host(
        &sim,
        last,
        last.join_start.unwrap(),
        &format!("{OVER} 人目"),
    );
}

#[test]
fn the_limit_is_ten_spectators_and_the_eleventh_is_refused() {
    assert_eq!(MAX_SPECTATORS, 10);
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    let mut sink = Sink::default();
    // 鍵の計算の上限（1秒に8回）に当たらないよう入る時刻をずらす。
    for n in 1..=10u16 {
        assert_eq!(
            join(
                &mut host,
                addr(n),
                u64::from(n),
                u32::from(n) * 150,
                &mut sink
            ),
            HostEvent::Joined,
            "{n} 人目"
        );
    }
    assert_eq!(host.spectator_count(), 10);
    sink.take();
    assert_eq!(
        join(&mut host, addr(11), 11, 1_650, &mut sink),
        HostEvent::Refused
    );
    assert_eq!(
        sink.take(),
        vec![(addr(11), Message::Bye(ByeReason::Cancelled))]
    );
    assert_eq!(host.spectator_count(), 10);
}

/// 上限の人数がいてパケットも失われる回線で、全員が同じ記録を受け取る。送信の時計・ウィンドウ・受け取れた範囲は観戦者ごとに別に持つ。
#[test]
fn every_spectator_up_to_the_limit_gets_the_hosts_exact_column_on_a_lossy_line() {
    let seed = 0x5EED_000A;
    let mut rng = Rng(seed);
    let script = make_script(&mut rng, 3, 200);
    let mut sim = Sim::new(
        Net::new(seed, 3, 25, 10, 5),
        SpectateHost::with_capacity(host_cfg(), 4_096),
        script,
    );
    for n in 1..=MAX_SPECTATORS as u16 {
        sim.add_watcher(n, 0, 0, ASM_CAP);
    }
    sim.run_until_caught_up(600_000);
    assert_eq!(sim.host.spectator_count(), MAX_SPECTATORS);
    assert_eq!(sim.host.counts().refused_full, 0);
    for (i, w) in sim.watchers.iter().enumerate() {
        assert_matches_host(&sim, w, 0, &format!("観戦者 {}", i + 1));
    }
}

#[derive(Default)]
struct Sink(Vec<(SocketAddr, Vec<u8>)>);

impl Outlet for Sink {
    fn send(&mut self, to: SocketAddr, bytes: &[u8]) {
        self.0.push((to, bytes.to_vec()));
    }
}

impl Sink {
    fn take(&mut self) -> Vec<(SocketAddr, Message)> {
        std::mem::take(&mut self.0)
            .into_iter()
            .map(|(to, b)| (to, open_any(&b).expect("送ったものが解けない").msg))
            .collect()
    }

    fn streams(&mut self) -> Vec<SpectateStream> {
        self.take()
            .into_iter()
            .filter_map(|(_, m)| match m {
                Message::SpectateStream(s) => Some(s),
                _ => None,
            })
            .collect()
    }
}

/// ウィンドウ・受け取れた範囲・送り直しの仕組みだけを見る検査のホスト。
/// 送信量の上限（`spectate_rate`）に左右されないように全体の上限を64,000 B/sに固定する。ウィンドウの512個を0.1秒で送り切れる値。
fn window_test_host(cap: usize) -> SpectateHost {
    let mut h = SpectateHost::with_capacity(host_cfg(), cap);
    h.use_fixed_rate(higanr_core::spectate_rate::FIXED_COMPARE_BPS);
    h
}

fn frame(f: u32) -> Record {
    Record::Frame {
        frame: f,
        p1: f as u16,
        p2: 0x100 | f as u16,
    }
}

/// `Sink`にたまったパケットを開く。
/// HMACのパケット（JOIN）はそのまま読む。暗号化したパケットはこのスレッドで使った観戦者の鍵を両方の向きで順に試す。
fn open_any(b: &[u8]) -> Result<wire::Packet, wire::DecodeError> {
    let first = wire::decode(&key(), None, b);
    if first != Err(wire::DecodeError::NotKeyed) {
        return first;
    }
    let nonces = NONCES.with(|v| v.borrow().clone());
    for n in nonces {
        let k = wkeys(n);
        for o in [k.opener(), k.swapped().opener()] {
            if let Ok(p) = wire::decode(&key(), Some(&o), b) {
                return Ok(p);
            }
        }
    }
    Err(wire::DecodeError::BadTag)
}

fn seal_with(keys: DirKeys, sender: Sender, msg: &Message) -> Vec<u8> {
    let mut buf = [0u8; MAX_DATAGRAM];
    let n = wire::seal(&keys.sealer(sender), &Seq::new(), SID, msg, &mut buf).expect("封じられる");
    buf[..n].to_vec()
}

fn to_host_as(nonce: u64, msg: &Message) -> Vec<u8> {
    if wire::is_signed(msg) {
        let mut buf = [0u8; MAX_DATAGRAM];
        let n = wire::encode(&key(), SID, msg, &mut buf);
        return buf[..n].to_vec();
    }
    seal_with(wkeys(nonce), Sender::Spectator, msg)
}

fn to_host(msg: &Message) -> Vec<u8> {
    match msg {
        Message::SpectateJoin(j) => to_host_as(j.nonce, msg),
        Message::SpectateAck { nonce, .. } => to_host_as(*nonce, msg),
        other => panic!("観戦者の nonce が分からない便は to_host_as で作る: {other:?}"),
    }
}

fn join_msg(nonce: u64) -> Message {
    join_msg_ff(nonce, higanr_core::spectate_pace::FF_UPDATES_DEFAULT as u8)
}

fn join_msg_ff(nonce: u64, ff_max: u8) -> Message {
    remember(nonce);
    let mut name = [0u8; 32];
    name[0] = b'x';
    Message::SpectateJoin(SpectateJoin {
        name_len: 1,
        ff_max,
        nonce,
        name,
        build: higanr_core::update::wire_build(),
        public: Ephemeral::from_seed(&wseed(nonce)).public(),
        tree: wire::JoinTree::NONE,
    })
}

fn join(
    host: &mut SpectateHost,
    from: SocketAddr,
    nonce: u64,
    now: u32,
    sink: &mut Sink,
) -> HostEvent {
    host.on_datagram(from, &to_host(&join_msg(nonce)), now, sink)
}

/// `join`と同じ。早送りの速さ`ff_max`をJOINに載せる。
fn join_ff(
    host: &mut SpectateHost,
    from: SocketAddr,
    nonce: u64,
    ff_max: u8,
    now: u32,
    sink: &mut Sink,
) -> HostEvent {
    host.on_datagram(from, &to_host(&join_msg_ff(nonce, ff_max)), now, sink)
}

/// `join`の後に最初のACKまで返す。ACKを1度も返していない枠には最初の1通と生存確認しか送られないため。
fn join_acked(
    host: &mut SpectateHost,
    from: SocketAddr,
    nonce: u64,
    now: u32,
    sink: &mut Sink,
) -> HostEvent {
    join_ff_acked(
        host,
        from,
        nonce,
        higanr_core::spectate_pace::FF_UPDATES_DEFAULT as u8,
        now,
        sink,
    )
}

fn join_ff_acked(
    host: &mut SpectateHost,
    from: SocketAddr,
    nonce: u64,
    ff_max: u8,
    now: u32,
    sink: &mut Sink,
) -> HostEvent {
    let ev = join_ff(host, from, nonce, ff_max, now, sink);
    if let Some(start) = host.ack_of(from) {
        ack(host, from, nonce, start, now);
    }
    ev
}

fn ack(host: &mut SpectateHost, from: SocketAddr, nonce: u64, next: u32, now: u32) -> HostEvent {
    ack_sack(host, from, nonce, next, Bits512::EMPTY, now)
}

fn ack_sack(
    host: &mut SpectateHost,
    from: SocketAddr,
    nonce: u64,
    next: u32,
    sack: Bits512,
    now: u32,
) -> HostEvent {
    // 本物の観戦者は受け取ったSTREAMのクッキーをACKに載せる。検査では`cookie_of`でその値を取る。
    let cookie = host.cookie_of(from);
    ack_cookie(host, from, nonce, next, sack, cookie, now)
}

/// `cookie`を載せたACKを送る。偽のACKを作る検査では違う値を渡す。
fn ack_cookie(
    host: &mut SpectateHost,
    from: SocketAddr,
    nonce: u64,
    next: u32,
    sack: Bits512,
    cookie: Option<u64>,
    now: u32,
) -> HostEvent {
    let mut sink = Sink::default();
    host.on_datagram(
        from,
        &to_host(&Message::SpectateAck {
            nonce,
            next,
            relay: wire::RelayState::NO_INTRO,
            admit_ack: 0,
            cookie,
            sack,
        }),
        now,
        &mut sink,
    )
}

/// 観戦者が`have`の記録を持っているときにACKに載せる範囲。
/// `next`は連続して受け取れた所の次の番号。ビットiは番号`next + 1 + i`の記録（`wire`の配置）。
fn sack_of_have(next: u32, have: &[u32]) -> Bits512 {
    let mut bits = Bits512::EMPTY;
    for &r in have {
        assert!(r > next && r - next - 1 < wire::SACK_BITS, "範囲の外: {r}");
        bits.set(r - next - 1);
    }
    bits
}

fn indices(streams: &[SpectateStream]) -> Vec<u32> {
    streams
        .iter()
        .flat_map(|s| (0..u32::from(s.count)).map(move |k| s.first + k))
        .collect()
}

#[test]
fn the_send_window_stops_at_ack_plus_window() {
    let mut host = window_test_host(1_000);
    host.push(Record::Seg { seg: 0 }).unwrap();
    for f in 0..SEND_WINDOW + 99 {
        host.push(frame(f)).unwrap();
    }
    let mut sink = Sink::default();
    assert_eq!(
        join_acked(&mut host, addr(1), 7, 100, &mut sink),
        HostEvent::Joined
    );
    let streams = poll_for(&mut host, &mut sink, 100, 100);
    let sent = indices(&streams);
    assert_eq!(
        sent,
        (0..SEND_WINDOW).collect::<Vec<_>>(),
        "最初のウィンドウ"
    );
    assert_eq!(
        streams.len(),
        (SEND_WINDOW as usize).div_ceil(MAX_STREAM_RECORDS)
    );
    assert!(streams[0].reset && streams[0].first == 0);
    assert_eq!(
        ack(&mut host, addr(1), 7, 10, 200),
        HostEvent::Acked { progress: true }
    );
    let sent = indices(&poll_for(&mut host, &mut sink, 200, 20));
    assert_eq!(sent, (SEND_WINDOW..10 + SEND_WINDOW).collect::<Vec<_>>());
}

/// `ms` msの間1 msごとに`poll`を呼び、送られたSTREAMを集める。追いついていない観戦者への送信は`poll` 1回の通数と量に上限があるため。
fn poll_for(host: &mut SpectateHost, sink: &mut Sink, from: u32, ms: u32) -> Vec<SpectateStream> {
    for t in from..from + ms {
        host.poll(t, sink);
    }
    sink.streams()
}

#[test]
fn a_late_join_is_served_from_the_current_seg_head_with_reset() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    for r in [
        Record::Seg { seg: 0 },
        frame(0),
        frame(1),
        Record::Seg { seg: 1 },
        frame(0),
    ] {
        host.push(r).unwrap();
    }
    assert_eq!((host.head(), host.seg_start(), host.tail()), (0, 3, 5));
    let mut sink = Sink::default();
    join(&mut host, addr(1), 1, 0, &mut sink);
    host.poll(0, &mut sink);
    let s = sink.streams();
    assert_eq!(s.len(), 1);
    assert_eq!((s[0].first, s[0].reset, s[0].count), (3, true, 2));
    assert_eq!(s[0].records[0], Record::Seg { seg: 1 });
    assert_eq!(s[0].records[1], frame(0));
}

fn menu_rec(n: u16) -> Record {
    Record::Menu {
        p1: n,
        p2: n | 0x100,
    }
}

fn select_rec(seat: Seat, chara: u8) -> Record {
    Record::Select {
        seat,
        sel: Select {
            match_no: 1,
            chara,
            color: 0,
            life: 10,
            charge: 0,
            map: 2,
            difficulty: 1,
            cpu_1p: 0,
            cpu_2p: 0,
            background: 0,
            rng_seed: 0x1234,
            option_digest: 0,
        },
    }
}

/// `Seg`の前に選択の記録（前置き）がある並びの19個。番号ごとの記録:
/// - 0〜3: マッチ0の前置き（MENU・STEP・SELECT × 2）
/// - 4〜7: `Seg` 0とマッチの入力ワード × 3
/// - 8〜12: マッチ1の前置き（MENU・STEP・MENU・SELECT × 2）
/// - 13〜15: `Seg` 1とマッチの入力ワード × 2
/// - 16・17: `Seg` 2とマッチの入力ワード。再戦なので前置きがない
/// - 18: `End`
fn real_order() -> Vec<Record> {
    let step = |n: u16| {
        Record::Step(Step {
            step: n,
            kind: StepKind::Decide,
            value: 3,
            screen: 8,
        })
    };
    vec![
        menu_rec(0),
        step(0),
        select_rec(Seat::P1, 3),
        select_rec(Seat::P2, 4),
        Record::Seg { seg: 0 },
        frame(0),
        frame(1),
        frame(2),
        menu_rec(1),
        step(1),
        menu_rec(2),
        select_rec(Seat::P1, 5),
        select_rec(Seat::P2, 6),
        Record::Seg { seg: 1 },
        frame(0),
        frame(1),
        Record::Seg { seg: 2 },
        frame(0),
        Record::End(ByeReason::Finished),
    ]
}

fn host_after(cap: usize, recs: &[Record], n: usize) -> SpectateHost {
    let mut host = SpectateHost::with_capacity(host_cfg(), cap);
    for r in recs.iter().take(n) {
        host.push(*r).unwrap();
    }
    host
}

/// 新しい観戦者（`addr(9)`）が`host`にJOINして最初に受け取る記録（番号つき）と、最初の1通の`reset`。
fn first_flow(host: &mut SpectateHost) -> (Vec<(u32, Record)>, bool) {
    let mut sink = Sink::default();
    assert_eq!(
        join_acked(host, addr(9), 9, 0, &mut sink),
        HostEvent::Joined
    );
    host.poll(0, &mut sink);
    let streams: Vec<SpectateStream> = sink
        .take()
        .into_iter()
        .filter_map(|(to, m)| match m {
            Message::SpectateStream(s) if to == addr(9) => Some(s),
            _ => None,
        })
        .collect();
    let reset = streams[0].reset;
    let flow = streams
        .iter()
        .flat_map(|s| {
            s.records
                .iter()
                .take(usize::from(s.count))
                .enumerate()
                .map(|(k, r)| (s.first + k as u32, *r))
        })
        .collect();
    (flow, reset)
}

#[test]
fn the_seg_head_is_the_preamble_start_and_a_late_join_gets_it() {
    let recs = real_order();
    let mut host = SpectateHost::with_capacity(host_cfg(), 64);
    let want_head = [
        0, 0, 0, 0, 0, 0, 0,
        0, // 0〜7: 最初のマッチ（始まりはリングバッファの先頭）
        0, 0, 0, 0,
        0, // 8〜12: マッチ1の前置き。`Seg`が来るまではマッチ0の始まり
        8, 8, 8, // 13: `Seg` 1で前置きの先頭（8）へ。14・15は動かない
        16, 16, 16, // 16: `Seg` 2は再戦で前置きがないので`Seg`自身
    ];
    assert_eq!(want_head.len(), recs.len());
    for (i, r) in recs.iter().enumerate() {
        host.push(*r).unwrap();
        assert_eq!(
            host.seg_start(),
            want_head[i],
            "{i} 番を積んだ後の seg の始まり"
        );
    }
    let cases: [(usize, u32, Record); 4] = [
        (7, 0, recs[0]),  // マッチ0の途中 → 0から（SELECTと押下も届く）
        (11, 0, recs[0]), // マッチ1の前置きの途中 → まだマッチ0の始まりから
        (15, 8, recs[8]), // 前置きのあるマッチ1の途中 → 前置きの最初のMENUから
        (18, 8, recs[8]), // 再戦のマッチ2の途中 → 最後に選択があったマッチ1の前置きから
    ];
    for (n, first, rec0) in cases {
        let mut host = host_after(64, &recs, n);
        let (flow, reset) = first_flow(&mut host);
        assert!(
            reset,
            "{n} 個積んだ後の JOIN: 頭への流れに reset が付かない"
        );
        assert_eq!(flow.first().copied(), Some((first, rec0)), "{n} 個積んだ後");
        let want: Vec<(u32, Record)> = recs
            .iter()
            .enumerate()
            .skip(first as usize)
            .take(n - first as usize)
            .map(|(i, r)| (i as u32, *r))
            .collect();
        assert_eq!(flow, want, "{n} 個積んだ後");
    }
    let mut host = host_after(64, &recs, 15);
    let (flow, _) = first_flow(&mut host);
    assert_eq!(
        flow.iter()
            .filter(|(_, r)| matches!(r, Record::Select { .. }))
            .count(),
        2
    );
    assert_eq!(
        flow.iter()
            .filter(|(_, r)| matches!(r, Record::Step(_)))
            .count(),
        1
    );
}

/// DLLのホストが積む並びの19個。マッチ0に選択があり、マッチ1と2は再戦。番号ごとの記録:
/// - 0〜2: `Seg` 0と名前 × 2
/// - 3〜6: 選択（MENU・STEP・SELECT × 2）
/// - 7・8: マッチの入力ワード
/// - 9〜13: `Seg` 1・名前 × 2・マッチの入力ワード × 2
/// - 14〜18: `Seg` 2・名前 × 2・マッチの入力ワード × 2
fn rematch_order() -> Vec<Record> {
    let names = || {
        [
            Record::name(Seat::P1, "p1".as_bytes()),
            Record::name(Seat::P2, "p2".as_bytes()),
        ]
    };
    let mut v = vec![Record::Seg { seg: 0 }];
    v.extend(names());
    v.extend([
        menu_rec(0),
        Record::Step(Step {
            step: 0,
            kind: StepKind::Decide,
            value: 3,
            screen: 8,
        }),
        select_rec(Seat::P1, 3),
        select_rec(Seat::P2, 4),
        frame(0),
        frame(1),
    ]);
    for seg in 1..3 {
        v.push(Record::Seg { seg });
        v.extend(names());
        v.extend([frame(0), frame(1)]);
    }
    v
}

#[test]
fn a_late_join_in_a_rematch_starts_from_the_last_select_seg() {
    let recs = rematch_order();
    for n in [10, 13, 14, 19] {
        let mut host = host_after(64, &recs, n);
        assert_eq!(host.join_start(), 0, "{n} 個積んだ後");
        let (flow, reset) = first_flow(&mut host);
        assert!(reset, "{n} 個積んだ後");
        let want: Vec<(u32, Record)> = recs
            .iter()
            .take(n)
            .enumerate()
            .map(|(i, r)| (i as u32, *r))
            .collect();
        assert_eq!(flow, want, "{n} 個積んだ後: 選択の seg から全部");
    }
    // 次に選択のあるマッチが来たらそこから送る。前の再戦の記録は送らない。
    let mut more = recs.clone();
    more.extend([Record::Seg { seg: 3 }, menu_rec(1)]);
    let mut host = host_after(64, &more, more.len());
    assert_eq!((host.seg_start(), host.join_start()), (19, 19));
    let (flow, _) = first_flow(&mut host);
    assert_eq!(flow.first().copied(), Some((19, Record::Seg { seg: 3 })));
}

/// 再戦でも名前の後に選択の記録が積まれていればその再戦の始まりから送る。番号ごとの記録:
/// - 0〜8: `rematch_order`と同じ
/// - 9〜11: `Seg` 1と名前 × 2
/// - 12〜15: 選択（STEP・MENU・SELECT × 2）
/// - 16・17: マッチの入力ワード
#[test]
fn a_late_join_in_a_rematch_with_selection_records_starts_at_that_rematch() {
    let mut recs: Vec<Record> = rematch_order().into_iter().take(9).collect();
    recs.extend([
        Record::Seg { seg: 1 },
        Record::name(Seat::P1, "p1".as_bytes()),
        Record::name(Seat::P2, "p2".as_bytes()),
        Record::Step(Step {
            step: 0,
            kind: StepKind::Decide,
            value: 3,
            screen: 8,
        }),
        menu_rec(0),
        select_rec(Seat::P1, 3),
        select_rec(Seat::P2, 4),
        frame(0),
        frame(1),
    ]);
    for n in [13, 16, 18] {
        let mut host = host_after(64, &recs, n);
        assert_eq!(host.join_start(), 9, "{n} 個積んだ後");
        host.set_rewind_max(0);
        assert_eq!(host.join_start(), 9, "{n} 個積んだ後（遡りの上限 0）");
        let (flow, _) = first_flow(&mut host);
        assert_eq!(
            flow.first().copied(),
            Some((9, Record::Seg { seg: 1 })),
            "{n}"
        );
    }
}

#[test]
fn a_rematch_join_falls_back_to_the_current_seg_when_the_select_seg_is_gone_or_too_far() {
    let recs = rematch_order();
    // 12個入るリングバッファ。13個目（マッチ1の入力ワード）を積むとマッチ1の始まり（9）より前が捨てられ、選択のあるマッチが残らない。
    let mut host = host_after(12, &recs, 13);
    assert_eq!((host.head(), host.seg_start()), (9, 9));
    assert_eq!(host.join_start(), 9);
    let (flow, _) = first_flow(&mut host);
    assert_eq!(flow.first().copied(), Some((9, Record::Seg { seg: 1 })));

    // さかのぼる上限。マッチ2の始まり（14）から選択のあるマッチ0の始まり（0）まで14個ある。上限14ならさかのぼり、13ならさかのぼらない。
    let mut host = host_after(64, &recs, 19);
    host.set_rewind_max(14);
    assert_eq!(host.join_start(), 0);
    host.set_rewind_max(13);
    assert_eq!(host.join_start(), 14);
    let (flow, _) = first_flow(&mut host);
    assert_eq!(flow.first().copied(), Some((14, Record::Seg { seg: 2 })));
}

#[test]
fn a_preamble_stays_in_the_ring_when_it_can_and_falls_back_to_the_seg_when_not() {
    // (1) 前置きより前に捨てられる古いマッチがある場合。`Seg` 0・入力ワード3個・前置き4個でいっぱいの所へ`Seg` 1を積む。
    // マッチ0は捨てられ、前置き（4〜7）は残る。前置きの先頭（4）がリングバッファの先頭になり、`Seg` 1（8）がその後に続く。
    let mut host = SpectateHost::with_capacity(host_cfg(), 8);
    let mut sink = Sink::default();
    join(&mut host, addr(1), 1, 0, &mut sink); // 空のリングバッファから見ている観戦者（ack 0）
    for r in [
        Record::Seg { seg: 0 },
        frame(0),
        frame(1),
        frame(2),
        menu_rec(1),
        select_rec(Seat::P1, 1),
        select_rec(Seat::P2, 2),
        menu_rec(2),
    ] {
        host.push(r).unwrap();
    }
    assert_eq!((host.head(), host.seg_start(), host.tail()), (0, 0, 8));
    assert_eq!(host.push(Record::Seg { seg: 1 }), Ok(8));
    assert_eq!((host.head(), host.seg_start(), host.tail()), (4, 4, 9));
    assert_eq!(
        host.ack_of(addr(1)),
        Some(4),
        "落ちた所の観戦者は前置きの先頭へ飛ぶ"
    );
    assert_eq!(host.counts().jumps, 1);
    let (flow, reset) = first_flow(&mut host);
    assert!(reset);
    assert_eq!(flow.first().map(|f| f.0), Some(4));
    assert_eq!(flow.len(), 5, "前置き 4 つ + Seg 1");
    assert!(matches!(flow[0].1, Record::Menu { .. }));
    assert_eq!(flow[4].1, Record::Seg { seg: 1 });

    // (2) 前置きだけでいっぱいの場合。ほかに捨てられる記録がないので前置きを捨て、`Seg`を先頭にする。
    let mut host = SpectateHost::with_capacity(host_cfg(), 6);
    for n in 0..6 {
        host.push(menu_rec(n)).unwrap();
    }
    assert_eq!(host.push(Record::Seg { seg: 0 }), Ok(6));
    assert_eq!((host.head(), host.seg_start(), host.tail()), (6, 6, 7));
    let (flow, _) = first_flow(&mut host);
    assert_eq!(flow, vec![(6, Record::Seg { seg: 0 })]);

    // (3) 1つのマッチだけでリングバッファが溢れた後に`Seg`が来た場合。溢れている間に来た前置きは捨ててあるので`Seg`が先頭になる。
    let mut host = SpectateHost::with_capacity(host_cfg(), 4);
    for r in [Record::Seg { seg: 0 }, frame(0), frame(1), frame(2)] {
        host.push(r).unwrap();
    }
    assert_eq!(host.push(frame(3)), Err(PushError::Full));
    assert_eq!(host.push(menu_rec(1)), Err(PushError::Broken));
    assert_eq!(host.push(Record::Seg { seg: 1 }), Ok(4));
    assert_eq!((host.head(), host.seg_start()), (4, 4));
}

#[test]
fn the_rto_follows_the_ack_round_trip_within_its_bounds() {
    let mut after_long = Vec::new();
    for (d, want) in [
        (5u32, RESEND_MIN_MS),
        (60, 60 + 4 * (60 / 2)),
        (1_000, RESEND_MAX_MS),
        (5_000, RESEND_MAX_MS),
    ] {
        let mut host = SpectateHost::with_capacity(host_cfg(), 100);
        for r in [Record::Seg { seg: 0 }, frame(0), frame(1)] {
            host.push(r).unwrap();
        }
        let mut sink = Sink::default();
        join_acked(&mut host, addr(1), 1, 0, &mut sink);
        assert_eq!(
            host.rto_of(addr(1)),
            Some(RESEND_INIT_MS),
            "標本が無い間は初めの値"
        );
        host.poll(0, &mut sink);
        assert_eq!(sink.streams().len(), 1);
        ack(&mut host, addr(1), 1, 3, d);
        assert_eq!(host.rto_of(addr(1)), Some(want), "往復 {d} ms の見積もり");
        if d >= RESEND_MAX_MS {
            // 観戦者のゲームが読み込みでACKを止めたときの長い待ちは`RESEND_MAX_MS`で切ってサンプルにする。
            // そのため5,000 ms待った後も1,000 ms待った後も見積もりは同じように短い値へ戻っていく。
            let mut t = d + 20;
            let mut path = Vec::new();
            for k in 0..30u32 {
                host.push(frame(k)).unwrap();
                host.poll(t, &mut sink);
                assert_eq!(sink.streams().len(), 1, "{k} 回目の送り");
                let tail = host.tail();
                ack(&mut host, addr(1), 1, tail, t + 5);
                path.push(host.rto_of(addr(1)));
                t += 20;
            }
            after_long.push(path);
        }
    }
    assert_eq!(after_long.len(), 2);
    assert_eq!(after_long[0], after_long[1], "長い待ちの標本を切っていない");
    assert!(
        after_long[0].last().unwrap().unwrap() < RESEND_MAX_MS / 2,
        "{:?}",
        after_long[0]
    );
    // 送り直したパケットへのACKはサンプルにしない（Karn）。最初のパケットへの遅いACKか、送り直しへのACKかを区別できないため。
    // 100 ms後に送り直し、その5 ms後にACKが来ても見積もりは変わらない。
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    for r in [Record::Seg { seg: 0 }, frame(0), frame(1)] {
        host.push(r).unwrap();
    }
    let mut sink = Sink::default();
    join_acked(&mut host, addr(1), 1, 0, &mut sink);
    for t in 0..=RESEND_INIT_MS {
        host.poll(t, &mut sink);
    }
    assert_eq!(host.counts().resends, 1);
    ack(&mut host, addr(1), 1, 3, RESEND_INIT_MS + 5);
    assert_eq!(
        host.rto_of(addr(1)),
        Some(RESEND_INIT_MS),
        "送り直した後の ack を標本にした"
    );
}

#[test]
fn a_lost_packet_is_resent_while_new_records_keep_flowing() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 1_000);
    let mut sink = Sink::default();
    join(&mut host, addr(1), 1, 0, &mut sink);
    let mut have = std::collections::BTreeSet::new();
    let mut acked = 0u32;
    let mut lost_at = None;
    let mut got_20_at = None;
    let mut pushed = 0u32;
    for t in 1..4_000u32 {
        if t % 16 == 0 && pushed < 200 {
            let rec = if pushed == 0 {
                Record::Seg { seg: 0 }
            } else {
                frame(pushed)
            };
            host.push(rec).unwrap();
            pushed += 1;
        }
        host.poll(t, &mut sink);
        for st in sink.streams() {
            let hit = (st.first..st.first + u32::from(st.count)).contains(&20);
            if hit && lost_at.is_none() {
                lost_at = Some(t);
                continue;
            }
            for k in 0..u32::from(st.count) {
                have.insert(st.first + k);
                if st.first + k == 20 && got_20_at.is_none() {
                    got_20_at = Some(t);
                }
            }
        }
        if t % 16 == 8 {
            while have.contains(&acked) {
                acked += 1;
            }
            ack(&mut host, addr(1), 1, acked, t);
        }
    }
    let lost = lost_at.expect("記録 20 の通を落とせていない");
    let got = got_20_at.expect("落とした記録 20 が届かないまま（送り直しが止まった）");
    eprintln!(
        "落ちた通 → 送り直しが届くまで {} ms（60 fps の 1 記録ずつ・n = 1 通）",
        got - lost
    );
    assert!(
        got - lost <= 120,
        "落ちた通が {} ms 後に届いた（ウィンドウが埋まるまで送り直さない）",
        got - lost
    );
    assert!(
        host.counts().resends >= 1 && host.counts().resends <= 3,
        "送り直し {}",
        host.counts().resends
    );
    assert_eq!(acked, 200, "全部受け取った");
}

#[test]
fn frame_paced_acks_cause_almost_no_resends() {
    let mut worst = 0.0f64;
    let mut n_runs = 0;
    for base in [1u32, 5, 25, 60] {
        for phase in [0u32, 4, 8, 12] {
            let (sent, resends, dup) = frame_paced_run(base, phase);
            assert!(sent >= 4_200, "流した数が少ない（実行が短い）: {sent}");
            let ratio = resends as f64 / sent as f64;
            worst = worst.max(ratio);
            eprintln!(
                "片道 {base} ms・位相 {phase} ms: 送った {sent} 通・送り直し {resends}・観戦者が捨てた重複 {dup}"
            );
            assert!(
                ratio < 0.01,
                "片道 {base} ms・位相 {phase} ms: 送った {sent} 通のうち送り直し {resends}"
            );
            n_runs += 1;
        }
    }
    assert_eq!(n_runs, 16);
    eprintln!("最悪の 送り直し / 送った通数 = {:.4}（16 通り）", worst);
}

#[test]
fn frame_paced_spectator_still_gets_every_record_with_loss() {
    for drop_pct in [10u64, 20] {
        let (sent, resends, _) = frame_paced_run_with(5, 20, 8, drop_pct);
        assert!(resends > 0, "落とせていないか送り直しが無い: {sent}");
        eprintln!("落とす {drop_pct}%: 送った {sent} 通・送り直し {resends}");
    }
}

#[test]
fn heartbeats_keep_a_quiet_spectator_and_silence_removes_one() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    let mut sink = Sink::default();
    join_acked(&mut host, addr(1), 1, 0, &mut sink);
    join_acked(&mut host, addr(2), 2, 0, &mut sink);
    let mut beats = Vec::new();
    for t in 0..30_000u32 {
        host.poll(t, &mut sink);
        for s in sink.take() {
            if let (a, Message::SpectateStream(st)) = s {
                assert_eq!(st.count, 0, "積んだ記録が無いのに記録が出た");
                if a == addr(1) {
                    beats.push(t);
                }
                if a == addr(1) {
                    ack(&mut host, addr(1), 1, 0, t);
                }
            }
        }
    }
    assert_eq!(&beats[..3], &[0, HEARTBEAT_MS, 2 * HEARTBEAT_MS]);
    assert_eq!(host.spectator_count(), 1, "黙った観戦者だけ外れた");
    assert_eq!(host.counts().silenced, 1);
    assert_eq!(host.ack_of(addr(2)), None);
    assert_eq!(host.ack_of(addr(1)), Some(0));
}

#[test]
fn a_silent_spectator_is_not_hammered_with_one_record_packets() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 8_192);
    let mut sink = Sink::default();
    join_acked(&mut host, addr(1), 1, 0, &mut sink);
    let (mut packets, mut records) = (0u64, 0u64);
    // 送り直したパケットの数とその記録の数。最初の番号が、新しく送った所の終わりより前なら送り直し。
    let (mut resent_packets, mut resent_records) = (0u64, 0u64);
    let mut fresh_end = 0u32;
    let mut f = 0;
    for t in 0..7_000u32 {
        if t % 16 == 0 {
            host.push(frame(f)).unwrap();
            f += 1;
        }
        host.poll(t, &mut sink);
        for s in sink.streams() {
            packets += 1;
            records += u64::from(s.count);
            if s.first < fresh_end {
                resent_packets += 1;
                resent_records += u64::from(s.count);
            } else {
                fresh_end = s.first + u32::from(s.count);
            }
        }
    }
    let c = host.counts();
    eprintln!(
        "黙った観戦者へ 7 秒: 送った {packets} 通・{records} 記録（送り直し {resent_packets} 通・{resent_records} 記録）"
    );
    assert_eq!(host.spectator_count(), 1, "7 秒ではまだ外れない");
    assert!(
        resent_packets > 0,
        "黙った観戦者へ送り直しが無い（効く期間）"
    );
    assert_eq!(resent_packets, c.resends);
    assert!(resent_packets < 60, "送り直し {resent_packets} 通");
    // 送り直しは1通に入る分をまとめて送る。記録1個ずつのパケットを何通も送らない。
    assert!(
        resent_records * 2 >= resent_packets * MAX_STREAM_RECORDS as u64,
        "送り直し 1 通あたり {:.1} 記録（{resent_packets} 通・{resent_records} 記録）",
        resent_records as f64 / resent_packets as f64
    );
}

#[test]
fn silence_boundary_is_exactly_silent_ms() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    let mut sink = Sink::default();
    join_acked(&mut host, addr(1), 1, 500, &mut sink);
    host.poll(500 + SILENT_MS - 1, &mut sink);
    assert_eq!(host.spectator_count(), 1);
    host.poll(500 + SILENT_MS, &mut sink);
    assert_eq!(host.spectator_count(), 0);
}

#[test]
fn spectator_limit_refusal_and_rejoin() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    // 今のマッチの始まり（3）をリングバッファの先頭（0）と違う番号にする。再起動した観戦者がどちらから始まるかを見分けるため。
    for r in [
        Record::Seg { seg: 0 },
        frame(0),
        frame(1),
        Record::Seg { seg: 1 },
        frame(0),
        frame(1),
    ] {
        host.push(r).unwrap();
    }
    assert_eq!((host.head(), host.seg_start()), (0, 3));
    let mut sink = Sink::default();
    for n in 1..=MAX_SPECTATORS as u16 {
        assert_eq!(
            join(
                &mut host,
                addr(n),
                u64::from(n),
                u32::from(n) * 150,
                &mut sink
            ),
            HostEvent::Joined
        );
    }
    assert_eq!(host.spectator_count(), MAX_SPECTATORS);
    sink.take();
    assert_eq!(
        join(&mut host, addr(OVER), u64::from(OVER), 2_000, &mut sink),
        HostEvent::Refused
    );
    assert_eq!(
        sink.take(),
        vec![(addr(OVER), Message::Bye(ByeReason::Cancelled))]
    );
    assert_eq!(host.spectator_count(), MAX_SPECTATORS);
    assert_eq!(
        join(&mut host, addr(1), 1, 2_005, &mut sink),
        HostEvent::Refreshed
    );
    assert_eq!(host.spectator_count(), MAX_SPECTATORS);
    ack(&mut host, addr(2), 2, 4, 2_006);
    assert_eq!(host.ack_of(addr(2)), Some(4));
    // ACKが届いている間は別のnonceのJOINが来ても枠を置き換えない。ACKが`REJOIN_MS`途切れたら観戦し直した観戦者として入れる。
    assert_eq!(
        join(&mut host, addr(2), 222, 2_007, &mut sink),
        HostEvent::Throttled
    );
    assert_eq!(host.ack_of(addr(2)), Some(4), "置き換えていない");
    let restart_at = 2_006 + REJOIN_MS;
    assert_eq!(
        join(&mut host, addr(2), 222, restart_at - 1, &mut sink),
        HostEvent::Throttled
    );
    assert_eq!(
        join(&mut host, addr(2), 222, restart_at, &mut sink),
        HostEvent::Joined
    );
    assert_eq!(host.ack_of(addr(2)), Some(host.seg_start()));
    assert_eq!(host.spectator_count(), MAX_SPECTATORS);
    // 再起動する前の観戦者のACKは受け付けない。前の鍵で暗号化してあるので中を読む前にタグが合わずに捨てられる。
    assert_eq!(
        ack(&mut host, addr(2), 2, 5, restart_at + 1),
        HostEvent::Dropped(DropReason::BadTag)
    );
    // 再起動した後の鍵で暗号化してあっても中のnonceが前のものなら受け付けない。
    assert_eq!(
        host.on_datagram(
            addr(2),
            &to_host_as(
                222,
                &Message::SpectateAck {
                    nonce: 2,
                    next: 5,
                    relay: wire::RelayState::NO_INTRO,
                    admit_ack: 0,
                    cookie: None,
                    sack: Bits512::EMPTY
                }
            ),
            restart_at + 1,
            &mut Sink::default()
        ),
        HostEvent::Dropped(DropReason::UnknownSpectator)
    );
    let bye = to_host_as(3, &Message::Bye(ByeReason::Finished));
    assert_eq!(
        host.on_datagram(addr(3), &bye, restart_at + 2, &mut sink),
        HostEvent::Left
    );
    assert_eq!(
        join(
            &mut host,
            addr(OVER),
            u64::from(OVER),
            restart_at + 3,
            &mut sink
        ),
        HostEvent::Joined
    );
}

#[test]
fn ring_limit_trims_old_segs_and_breaks_on_a_single_seg() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 8);
    for r in [
        Record::Seg { seg: 0 },
        frame(0),
        frame(1),
        Record::Seg { seg: 1 },
        frame(0),
        frame(1),
        frame(2),
        frame(3),
    ] {
        host.push(r).unwrap();
    }
    assert_eq!((host.head(), host.tail()), (0, 8));
    let mut sink = Sink::default();
    join(&mut host, addr(1), 1, 0, &mut sink); // ack = 3（今のマッチの始まり）
    assert_eq!(host.ack_of(addr(1)), Some(3));
    assert_eq!(host.push(frame(4)), Ok(8));
    assert_eq!((host.head(), host.seg_start()), (3, 3), "seg 0 が落ちた");
    for f in 5..7 {
        assert!(host.push(frame(f)).is_ok());
    }
    assert_eq!(host.tail() - host.head(), 8);
    assert_eq!(host.push(frame(8)), Err(PushError::Full));
    assert!(host.is_broken());
    assert_eq!(host.spectator_count(), 0, "溢れたら観戦者を全員外す");
    assert_eq!(host.push(frame(9)), Err(PushError::Broken));
    assert_eq!(
        join(&mut host, addr(2), 2, 1, &mut sink),
        HostEvent::Dropped(DropReason::Broken)
    );
    assert_eq!(host.push(Record::Seg { seg: 2 }), Ok(11));
    assert!(!host.is_broken());
    assert_eq!((host.head(), host.seg_start(), host.tail()), (11, 11, 12));
    assert_eq!(join(&mut host, addr(2), 2, 2, &mut sink), HostEvent::Joined);
    let mut host = SpectateHost::with_capacity(host_cfg(), 4);
    for r in [Record::Seg { seg: 0 }, frame(0), frame(1), frame(2)] {
        host.push(r).unwrap();
    }
    assert_eq!(host.push(Record::Seg { seg: 1 }), Ok(4));
    assert_eq!((host.head(), host.seg_start()), (4, 4));
}

#[test]
fn a_spectator_left_behind_is_moved_to_the_seg_head_with_reset() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 8);
    let mut sink = Sink::default();
    join(&mut host, addr(1), 1, 0, &mut sink); // 空のリングバッファに入る（ack 0）
    for r in [
        Record::Seg { seg: 0 },
        frame(0),
        frame(1),
        Record::Seg { seg: 1 },
        frame(0),
        frame(1),
        frame(2),
        frame(3),
    ] {
        host.push(r).unwrap();
    }
    host.poll(0, &mut sink);
    sink.take();
    assert_eq!(host.ack_of(addr(1)), Some(0));
    host.push(frame(4)).unwrap();
    assert_eq!(host.ack_of(addr(1)), Some(3));
    assert_eq!(host.counts().jumps, 1);
    host.poll(20, &mut sink);
    let s = sink.streams();
    assert_eq!((s[0].first, s[0].reset), (3, true));
    assert_eq!(s[0].records[0], Record::Seg { seg: 1 });
}

#[test]
fn a_spectator_of_another_version_is_refused() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 10);
    let mut sink = Sink::default();
    let mut buf = [0u8; MAX_DATAGRAM];
    let n = wire::encode(&key(), SID, &join_msg(1), &mut buf);
    let now_ver = buf[..n].to_vec();
    // バージョンを書き換えてタグを付け直す。同じ秘密の乱数を知る別のバージョンの観戦者が送ったのと同じ形になる。
    for v in [0u8, wire::PROTO_VER - 1, wire::PROTO_VER + 1] {
        let mut old = now_ver[..n - wire::TAG_LEN].to_vec();
        old[4] = v;
        let tag = key().tag(&old);
        old.extend_from_slice(&tag);
        assert_eq!(
            host.on_datagram(addr(1), &old, 0, &mut sink),
            HostEvent::Dropped(DropReason::OtherVersion(v)),
            "バージョン {v}"
        );
    }
    assert_eq!(host.spectator_count(), 0);
    let c = host.counts();
    assert_eq!((c.other_version, c.undecodable, c.joined), (3, 0, 0));
    assert!(sink.0.is_empty(), "バージョン違いに返事をした");
    assert_eq!(
        host.on_datagram(addr(1), &now_ver, 0, &mut sink),
        HostEvent::Joined
    );
}

#[test]
fn a_spectator_of_another_build_is_refused_and_counted() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 10);
    let mut sink = Sink::default();
    let mut w = watcher(1, &[HOST]);
    w.set_build(403_920);
    w.poll(0, &mut sink);
    let sent = std::mem::take(&mut sink.0);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        host.on_datagram(addr(1), &sent[0].1, 0, &mut sink),
        HostEvent::Dropped(DropReason::OtherBuild(403_920))
    );
    assert_eq!(host.spectator_count(), 0);
    let c = host.counts();
    assert_eq!((c.other_build, c.joined, c.undecodable), (1, 0, 0));
    assert!(sink.0.is_empty(), "ビルド違いに返事をした");
    let mut host2 = SpectateHost::with_capacity(host_cfg(), 10);
    host2.set_build(403_920);
    assert_eq!(
        host2.on_datagram(addr(1), &to_host(&join_msg(1)), 0, &mut sink),
        HostEvent::Dropped(DropReason::OtherBuild(higanr_core::update::wire_build()))
    );
    let mut w = watcher(1, &[HOST]);
    w.poll(0, &mut sink);
    let sent = std::mem::take(&mut sink.0);
    assert_eq!(
        host.on_datagram(addr(1), &sent[0].1, 1, &mut sink),
        HostEvent::Joined
    );
}

#[test]
fn streams_are_sealed_per_spectator_and_the_host_never_reuses_a_nonce() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    for r in [Record::Seg { seg: 0 }, frame(0), frame(1)] {
        host.push(r).unwrap();
    }
    let mut sink = Sink::default();
    join(&mut host, addr(1), 1, 0, &mut sink);
    join(&mut host, addr(2), 2, 0, &mut sink);
    host.poll(1, &mut sink);
    let sent = std::mem::take(&mut sink.0);
    assert!(sent.len() >= 2, "{}", sent.len());
    let mut fields = std::collections::HashSet::new();
    for (to, b) in &sent {
        let (mine, other) = if *to == addr(1) { (1, 2) } else { (2, 1) };
        // 宛先の観戦者の受信用の鍵（ホスト → 観戦者の向き）だけで開ける。別の観戦者の鍵でも逆の向きの鍵でも開けない。
        assert!(wire::decode(&key(), Some(&wkeys(mine).opener()), b).is_ok());
        assert_eq!(
            wire::decode(&key(), Some(&wkeys(other).opener()), b),
            Err(wire::DecodeError::BadTag)
        );
        assert_eq!(
            wire::decode(&key(), Some(&wkeys(mine).swapped().opener()), b),
            Err(wire::DecodeError::BadTag)
        );
        assert_eq!(b[wire::HEADER_LEN], Sender::SpectateHost as u8);
        assert!(fields.insert(b[wire::HEADER_LEN..wire::HEADER_LEN + 8].to_vec()));
    }
    // 観戦者2の鍵で暗号化したACKを観戦者1の送信元から送っても開けない（タグが合わない）。
    assert_eq!(
        host.on_datagram(
            addr(1),
            &to_host_as(
                2,
                &Message::SpectateAck {
                    nonce: 1,
                    next: 1,
                    relay: wire::RelayState::NO_INTRO,
                    admit_ack: 0,
                    cookie: None,
                    sack: Bits512::EMPTY
                }
            ),
            2,
            &mut sink
        ),
        HostEvent::Dropped(DropReason::BadTag)
    );
    // 観戦者1が黙って外された後に同じ鍵（nonceも公開鍵も同じ）で入り直す。ホストの通し番号は前の続きから使い、同じ番号を2回使わない。
    host.poll(SILENT_MS + 10, &mut sink);
    assert_eq!(host.spectator_count(), 0);
    sink.0.clear();
    let before = host.next_seq();
    join(&mut host, addr(1), 1, SILENT_MS + 11, &mut sink);
    host.poll(SILENT_MS + 12, &mut sink);
    let again = std::mem::take(&mut sink.0);
    assert!(!again.is_empty());
    for (_, b) in &again {
        assert!(
            fields.insert(b[wire::HEADER_LEN..wire::HEADER_LEN + 8].to_vec()),
            "入り直した観戦者への便で nonce が重なった"
        );
    }
    assert!(host.next_seq() > before);
    // 送信元とnonceが同じでも公開鍵が違うJOINは再起動とみなして入り直させる。古い鍵では送り続けない。
    let Message::SpectateJoin(mut j) = join_msg(1) else {
        unreachable!("JOIN");
    };
    j.public = Ephemeral::from_seed(&wseed(77)).public();
    assert_eq!(
        host.on_datagram(
            addr(1),
            &to_host(&Message::SpectateJoin(j)),
            SILENT_MS + 11 + REKEY_GAP_MS,
            &mut sink
        ),
        HostEvent::Joined
    );
    let new_keys = Ephemeral::from_seed(&wseed(77))
        .dir_keys(&host_cfg().public(), false, SID, &key())
        .unwrap();
    assert_eq!(host.dir_keys_of(addr(1)), Some(new_keys.swapped()));
    // 鍵の計算の上限に当たらないよう時刻をずらして入れる。
    let t = SILENT_MS + 11 + REKEY_GAP_MS;
    for n in 2..=MAX_SPECTATORS as u16 {
        join(
            &mut host,
            addr(n),
            u64::from(n),
            t + u32::from(n) * 150,
            &mut sink,
        );
    }
    assert_eq!(host.spectator_count(), MAX_SPECTATORS);
    sink.0.clear();
    assert_eq!(
        join(&mut host, addr(OVER), u64::from(OVER), t + 1_700, &mut sink),
        HostEvent::Refused
    );
    let bye = std::mem::take(&mut sink.0);
    assert_eq!(bye.len(), 1);
    assert_eq!(
        wire::decode(&key(), Some(&wkeys(u64::from(OVER)).opener()), &bye[0].1).map(|p| p.msg),
        Ok(Message::Bye(ByeReason::Cancelled))
    );
    assert_eq!(
        wire::decode(&key(), None, &bye[0].1),
        Err(wire::DecodeError::NotKeyed)
    );
}

#[test]
fn a_resent_join_and_a_full_refusal_do_not_repeat_the_key_exchange() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    let mut sink = Sink::default();
    assert_eq!(join(&mut host, addr(1), 1, 0, &mut sink), HostEvent::Joined);
    assert_eq!(host.counts().key_agreements, 1);
    for t in 1..=40 {
        assert_eq!(
            join(&mut host, addr(1), 1, t * JOIN_RESEND_MS, &mut sink),
            HostEvent::Refreshed
        );
    }
    assert_eq!(host.counts().key_agreements, 1, "再送のたびに計算した");
    for n in 2..=MAX_SPECTATORS as u16 {
        join(
            &mut host,
            addr(n),
            u64::from(n),
            10_000 + u32::from(n) * 150,
            &mut sink,
        );
    }
    assert_eq!(host.counts().key_agreements, MAX_SPECTATORS as u64);
    let Message::SpectateJoin(mut j) = join_msg(1) else {
        unreachable!("JOIN");
    };
    j.public = Ephemeral::from_seed(&wseed(77)).public();
    assert_eq!(
        host.on_datagram(
            addr(1),
            &to_host_as(1, &Message::SpectateJoin(j)),
            11_600,
            &mut sink
        ),
        HostEvent::Joined
    );
    assert_eq!(host.counts().key_agreements, MAX_SPECTATORS as u64 + 1);
    // 満員のとき最初の1人には鍵を計算してBYEを送る。その後の1秒は送信元を変えて100人来ても計算せず、BYEも送らない。
    let base = host.counts().key_agreements;
    sink.0.clear();
    assert_eq!(
        join(&mut host, addr(200), 200, 20_000, &mut sink),
        HostEvent::Refused
    );
    assert_eq!(sink.0.len(), 1);
    assert_eq!(host.counts().key_agreements, base + 1);
    sink.0.clear();
    for i in 0..100u16 {
        let n = 300 + i;
        let t = 20_001 + u32::from(i) * (REFUSE_GAP_MS - 2) / 100;
        assert_eq!(
            join(&mut host, addr(n), u64::from(n), t, &mut sink),
            HostEvent::Refused
        );
    }
    assert!(sink.0.is_empty(), "間引く間に BYE を出した");
    assert_eq!(host.counts().key_agreements, base + 1, "満杯で計算した");
    assert_eq!(host.counts().refused_quiet, 100);
    assert_eq!(
        join(&mut host, addr(200), 200, 20_000 + REFUSE_GAP_MS, &mut sink),
        HostEvent::Refused
    );
    assert_eq!(sink.0.len(), 1, "間引いたまま二度と答えない");
    assert_eq!(host.counts().key_agreements, base + 2);
    sink.0.clear();
    host.poll(20_000 + REFUSE_GAP_MS + SILENT_MS + 1, &mut sink);
    assert_eq!(host.spectator_count(), 0);
    assert_eq!(
        join(&mut host, addr(200), 200, 31_100, &mut sink),
        HostEvent::Joined
    );
    assert_eq!(host.counts().key_agreements, base + 3);
}

/// nonceは`nonce`のまま、公開鍵だけを`key_seed`の鍵に替えたJOINを送る。nonceを替えない再起動に当たる。
fn rekey_join(
    host: &mut SpectateHost,
    from: SocketAddr,
    nonce: u64,
    key_seed: u64,
    now: u32,
    sink: &mut Sink,
) -> HostEvent {
    let Message::SpectateJoin(mut j) = join_msg(nonce) else {
        unreachable!("JOIN");
    };
    j.public = Ephemeral::from_seed(&wseed(key_seed)).public();
    host.on_datagram(from, &to_host(&Message::SpectateJoin(j)), now, sink)
}

/// 満員（10人）で、鍵の計算の上限（1秒に8回）も使い切ったホスト。1・2人目は0 msと100 ms、3〜10人目は5,000 msに入る。
fn host_with_a_saturated_agree_budget(sink: &mut Sink) -> SpectateHost {
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    assert_eq!(join(&mut host, addr(1), 1, 0, sink), HostEvent::Joined);
    assert_eq!(join(&mut host, addr(2), 2, 100, sink), HostEvent::Joined);
    for n in 3..=2 + AGREE_BURST as u16 {
        assert_eq!(
            join(&mut host, addr(n), u64::from(n), 5_000, sink),
            HostEvent::Joined
        );
    }
    assert_eq!(host.counts().key_agreements, MAX_SPECTATORS as u64);
    host
}

#[test]
fn a_rekey_join_flood_for_one_slot_agrees_once_and_does_not_keep_the_slot_alive() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    let mut sink = Sink::default();
    assert_eq!(join(&mut host, addr(1), 1, 0, &mut sink), HostEvent::Joined);
    for i in 0..100u32 {
        let t = 1 + i * (REKEY_GAP_MS - 2) / 100;
        // 公開鍵だけを替えたJOINと、nonceも公開鍵も替えたJOINを交互に送る。
        let ev = if i % 2 == 0 {
            rekey_join(&mut host, addr(1), 1, 1_000 + u64::from(i), t, &mut sink)
        } else {
            join(&mut host, addr(1), 2_000 + u64::from(i), t, &mut sink)
        };
        assert_eq!(ev, HostEvent::Throttled, "{i} 通目");
    }
    assert_eq!(host.counts().key_agreements, 1, "間隔の内に計算した");
    assert_eq!(host.counts().join_throttled, 100);
    // 断ったJOINでは枠の期限が延びない。最後のJOINは1秒近くに来たが、最初のJOINから数えて外れる。
    host.poll(UNACKED_MS - 1, &mut sink);
    assert_eq!(host.spectator_count(), 1);
    host.poll(UNACKED_MS, &mut sink);
    assert_eq!(host.spectator_count(), 0);
    assert_eq!(host.counts().unacked_dropped, 1);
}

/// ACKを返したことのある枠も、断ったJOINでは期限が延びない。最後のACKから数えて外れる。
#[test]
fn refused_joins_do_not_extend_a_slot_that_has_acked() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    let mut sink = Sink::default();
    join_acked(&mut host, addr(1), 1, 0, &mut sink);
    for t in (100..REJOIN_MS).step_by(100) {
        let ev = rekey_join(&mut host, addr(1), 1, u64::from(t), t, &mut sink);
        assert_eq!(ev, HostEvent::Throttled, "{t} ms");
    }
    host.poll(SILENT_MS - 1, &mut sink);
    assert_eq!(host.spectator_count(), 1);
    host.poll(SILENT_MS, &mut sink);
    assert_eq!(host.spectator_count(), 0);
    assert_eq!(host.counts().silenced, 1);
}

#[test]
fn a_rekey_is_allowed_exactly_after_the_gap() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    let mut sink = Sink::default();
    assert_eq!(
        join(&mut host, addr(1), 1, 100, &mut sink),
        HostEvent::Joined
    );
    assert_eq!(
        rekey_join(&mut host, addr(1), 1, 11, 100 + REKEY_GAP_MS - 1, &mut sink),
        HostEvent::Throttled
    );
    assert_eq!(host.counts().key_agreements, 1);
    assert_eq!(
        rekey_join(&mut host, addr(1), 1, 11, 100 + REKEY_GAP_MS, &mut sink),
        HostEvent::Joined
    );
    assert_eq!(host.counts().key_agreements, 2);
    // 鍵を作り直したら次に作り直せるまでの間隔もそこから数える。
    assert_eq!(
        rekey_join(&mut host, addr(1), 1, 12, 100 + REKEY_GAP_MS + 1, &mut sink),
        HostEvent::Throttled
    );
    assert_eq!(
        rekey_join(&mut host, addr(1), 1, 12, 100 + 2 * REKEY_GAP_MS, &mut sink),
        HostEvent::Joined
    );
    assert_eq!(host.counts().key_agreements, 3);
}

#[test]
fn the_host_wide_agree_budget_holds_across_senders_and_a_legit_spectator_gets_in_next_window() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    let mut sink = Sink::default();
    for n in 1..=AGREE_BURST as u16 {
        assert_eq!(
            join(&mut host, addr(n), u64::from(n), 0, &mut sink),
            HostEvent::Joined
        );
    }
    // 送信元を変えて100通来ても鍵を計算しない。
    for i in 0..100u16 {
        let n = 100 + i;
        let t = 1 + u32::from(i) * (AGREE_WINDOW_MS - 2) / 100;
        assert_eq!(
            join(&mut host, addr(n), u64::from(n), t, &mut sink),
            HostEvent::Throttled
        );
    }
    assert_eq!(host.counts().key_agreements, AGREE_BURST as u64);
    assert_eq!(host.counts().join_throttled, 100);
    assert_eq!(host.spectator_count(), AGREE_BURST);
    // 本物の観戦者は250 msごとにJOINを送り直すので計算の上限に空きができた時点の送り直しで入れる。
    let legit = 500u16;
    let mut joined_at = None;
    for k in 1..=8u32 {
        let t = k * JOIN_RESEND_MS;
        if join(&mut host, addr(legit), u64::from(legit), t, &mut sink) == HostEvent::Joined {
            joined_at = Some(t);
            break;
        }
    }
    assert_eq!(joined_at, Some(AGREE_WINDOW_MS));
    assert_eq!(host.counts().key_agreements, AGREE_BURST as u64 + 1);
}

#[test]
fn a_rekey_and_a_full_refusal_share_the_agree_budget() {
    let mut sink = Sink::default();
    let mut host = host_with_a_saturated_agree_budget(&mut sink);
    // 1人目は前の計算から間隔が空いているが、ホスト全体の計算の上限を使い切っているので断られる。
    assert_eq!(
        rekey_join(&mut host, addr(1), 1, 11, 5_001, &mut sink),
        HostEvent::Throttled
    );
    assert_eq!(host.counts().key_agreements, MAX_SPECTATORS as u64);
    // 満員で断るときも鍵の計算が要る。上限を使い切っている間は計算もBYEもしない。
    assert_eq!(host.spectator_count(), MAX_SPECTATORS);
    assert_eq!(
        join(&mut host, addr(OVER), u64::from(OVER), 5_003, &mut sink),
        HostEvent::Throttled
    );
    assert!(sink.0.is_empty());
    assert_eq!(host.counts().key_agreements, MAX_SPECTATORS as u64);
    assert_eq!(host.counts().join_throttled, 2);
    // 上限に空きができれば断りのBYEを送る。
    assert_eq!(
        join(
            &mut host,
            addr(OVER),
            u64::from(OVER),
            5_000 + AGREE_WINDOW_MS,
            &mut sink
        ),
        HostEvent::Refused
    );
    assert_eq!(sink.0.len(), 1);
    assert_eq!(host.counts().key_agreements, MAX_SPECTATORS as u64 + 1);
    // 上限に空きができれば鍵の作り直しも通る。上の断りで1回使った次の計算になる。
    assert_eq!(
        rekey_join(
            &mut host,
            addr(1),
            1,
            11,
            5_000 + AGREE_WINDOW_MS,
            &mut sink
        ),
        HostEvent::Joined
    );
    assert_eq!(host.counts().key_agreements, MAX_SPECTATORS as u64 + 2);
}

#[test]
fn a_duplicate_join_is_refreshed_even_when_the_budget_is_spent() {
    let mut sink = Sink::default();
    let mut host = host_with_a_saturated_agree_budget(&mut sink);
    // 3人目は5,000 msに入ったばかりで（作り直しの間隔の内）、計算の上限も使い切っている。同じJOINの送り直しは計算が要らないのでそれでも受け付ける。
    for t in [5_001, 5_250, 5_999] {
        assert_eq!(
            join(&mut host, addr(3), 3, t, &mut sink),
            HostEvent::Refreshed
        );
    }
    assert_eq!(host.counts().key_agreements, MAX_SPECTATORS as u64);
    assert_eq!(host.counts().join_throttled, 0);
}

#[test]
fn a_throttled_rekey_keeps_the_old_keys() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    let mut sink = Sink::default();
    join(&mut host, addr(1), 1, 0, &mut sink);
    let keys = host.dir_keys_of(addr(1));
    assert_eq!(
        rekey_join(&mut host, addr(1), 1, 99, 10, &mut sink),
        HostEvent::Throttled
    );
    assert_eq!(host.dir_keys_of(addr(1)), keys);
}

#[test]
fn a_watcher_refuses_a_stream_of_the_previous_version_before_joining() {
    let mut w = watcher(1, &[HOST]);
    let mut sink = Sink::default();
    let now_ver = from_host(&stream_msg(0, true, 2));
    // 前のバージョンのホストが送る形を平文で組み立てる: ヘッダ12 B ‖ 本文（first 4 B ‖ reset 1 B ‖ 個数1 B ‖ Frameの記録9 B × 2）‖ HMACのタグ16 B
    // 種類の14と記録の種類の5は`wire.rs`の`TYPE_SPECTATE_STREAM`と`REC_FRAME`。非公開なので値で書く。
    let mut old = vec![0x48, 0x47, 0x52, 0x54, wire::PROTO_VER - 1, 14, 0, 0];
    old.extend_from_slice(&SID.to_le_bytes());
    old.extend_from_slice(&0u32.to_le_bytes());
    old.extend_from_slice(&[1, 2]);
    for f in 0u32..2 {
        old.push(5);
        old.extend_from_slice(&f.to_le_bytes());
        old.extend_from_slice(&(f as u16).to_le_bytes());
        old.extend_from_slice(&(0x100 | f as u16).to_le_bytes());
    }
    assert_eq!(
        old.len() - wire::HEADER_LEN,
        now_ver.len() - wire::HEADER_LEN - 8 - wire::TAG_LEN,
        "手で組んだバージョン 4 の本文が今のバージョンの本文と長さが違う（検査の標本が実物の形でない）"
    );
    let tag = key().tag(&old);
    old.extend_from_slice(&tag);
    w.on_datagram(HOST, &old, 0, &mut sink);
    let c = w.counts();
    assert_eq!((c.other_version, c.undecodable), (1, 0), "{c:?}");
    assert!(!w.is_joined(), "前のバージョンの流れで繋がった");
    assert_eq!(w.pending(), 0);
    assert!(sink.0.is_empty(), "バージョン違いに ACK を返した");
    w.on_datagram(HOST, &now_ver, 5, &mut sink);
    assert!(w.is_joined());
    assert_eq!(w.pending(), 2);
}

#[test]
fn the_join_gate_accepts_only_the_spectate_code_key_and_session() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 10);
    let mut sink = Sink::default();
    let mut buf = [0u8; MAX_DATAGRAM];
    let mut enc = |k: &AuthKey, sid: u32, m: &Message| {
        let n = wire::encode(k, sid, m, &mut buf);
        buf[..n].to_vec()
    };
    let j = join_msg(1);
    let versus = AuthKey::derive(&Secret([0x11; 16]), SID);
    let bad_key = enc(&versus, SID, &j);
    assert_eq!(
        host.on_datagram(addr(1), &bad_key, 0, &mut sink),
        HostEvent::Dropped(DropReason::BadTag)
    );
    let other_sid = AuthKey::derive(&secret(), SID + 1);
    let bad_sid = enc(&other_sid, SID + 1, &j);
    assert_eq!(
        host.on_datagram(addr(1), &bad_sid, 0, &mut sink),
        HostEvent::Dropped(DropReason::WrongSession)
    );
    let mut flipped = enc(&key(), SID, &j);
    let last = flipped.len() - 1;
    flipped[last] ^= 1;
    assert_eq!(
        host.on_datagram(addr(1), &flipped, 0, &mut sink),
        HostEvent::Dropped(DropReason::BadTag)
    );
    for junk in [
        &b""[..],
        b"not a packet at all, really not.....",
        &[0u8; 64],
    ] {
        assert_eq!(
            host.on_datagram(addr(1), junk, 0, &mut sink),
            HostEvent::Dropped(DropReason::NotHgrt)
        );
    }
    assert_eq!(
        host.on_datagram(addr(1), b"HGRT", 0, &mut sink),
        HostEvent::Dropped(DropReason::Undecodable)
    );
    // JOINしていない送信元からの暗号化したパケット（ACK、ホストが受けない種類のSTREAMとPING）。開く鍵がないので全部`UnknownSpectator`になる。
    let stream = Message::SpectateStream(SpectateStream {
        first: 0,
        reset: false,
        cookie: None,
        count: 0,
        records: [Record::FILLER; MAX_STREAM_RECORDS],
    });
    for m in [
        Message::SpectateAck {
            nonce: 1,
            next: 0,
            relay: wire::RelayState::NO_INTRO,
            admit_ack: 0,
            cookie: None,
            sack: Bits512::EMPTY,
        },
        stream,
        Message::Ping { send_time: 1 },
    ] {
        assert_eq!(
            host.on_datagram(addr(1), &to_host_as(1, &m), 0, &mut sink),
            HostEvent::Dropped(DropReason::UnknownSpectator),
            "{m:?}"
        );
    }
    assert_eq!(
        host.spectator_count(),
        0,
        "ガードを通らないものは 1 人も入れない"
    );
    assert!(sink.0.is_empty(), "ガードで落としたものに返事をしない");
    assert_eq!(
        host.on_datagram(addr(1), &enc(&key(), SID, &j), 0, &mut sink),
        HostEvent::Joined
    );
    for m in [stream, Message::Ping { send_time: 1 }] {
        assert_eq!(
            host.on_datagram(addr(1), &to_host_as(1, &m), 0, &mut sink),
            HostEvent::Dropped(DropReason::Unexpected)
        );
    }
    let c = host.counts();
    assert_eq!(
        (
            c.bad_tag,
            c.wrong_session,
            c.unexpected,
            c.unknown_spectator
        ),
        (2, 1, 2, 3)
    );
    assert_eq!((c.not_hgrt, c.undecodable), (3, 1));
}

#[test]
fn acks_beyond_the_tail_are_clamped_and_backwards_acks_are_ignored() {
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    for r in [Record::Seg { seg: 0 }, frame(0), frame(1)] {
        host.push(r).unwrap();
    }
    let mut sink = Sink::default();
    join(&mut host, addr(1), 1, 0, &mut sink);
    assert_eq!(
        ack(&mut host, addr(1), 1, 99, 1),
        HostEvent::Acked { progress: true }
    );
    assert_eq!(host.ack_of(addr(1)), Some(3), "積んだ所（3）へ詰める");
    assert_eq!(host.counts().acks_clamped, 1);
    assert_eq!(
        ack(&mut host, addr(1), 1, 1, 2),
        HostEvent::Acked { progress: false }
    );
    assert_eq!(host.ack_of(addr(1)), Some(3), "戻さない");
}

/// 40個（番号0〜39）を積んだホスト。観戦者1（nonce 1）がJOINし、40個を1回の`poll`で送り終えている。送ったSTREAMは捨ててある。
fn host_with_40_sent() -> (SpectateHost, Sink) {
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    host.push(Record::Seg { seg: 0 }).unwrap();
    for f in 0..39 {
        host.push(frame(f)).unwrap();
    }
    let mut sink = Sink::default();
    assert_eq!(
        join_acked(&mut host, addr(1), 1, 0, &mut sink),
        HostEvent::Joined
    );
    host.poll(0, &mut sink);
    assert_eq!(indices(&sink.streams()), (0..40).collect::<Vec<_>>());
    (host, sink)
}

#[test]
fn a_resend_carries_only_the_records_the_spectator_lacks() {
    let (mut host, mut sink) = host_with_40_sent();
    let have: Vec<u32> = (6..=11).chain(14..=20).collect();
    // ACKは送ったのと同じmsに届く（往復0 ms）。どの記録も同じ`RESEND_MIN_MS`で送り直しの時刻になり、届いた記録だけが外れる。
    assert_eq!(
        ack_sack(&mut host, addr(1), 1, 5, sack_of_have(5, &have), 0),
        HostEvent::Acked { progress: true }
    );
    assert_eq!(host.sack_of(addr(1)), Some(sack_of_have(5, &have)));
    let lacking: Vec<u32> = std::iter::once(5).chain(12..=13).chain(21..40).collect();
    for t in 1..RESEND_MIN_MS {
        host.poll(t, &mut sink);
    }
    assert!(sink.0.is_empty(), "時間切れの手前で送り直した");
    host.poll(RESEND_MIN_MS, &mut sink);
    let first_round = sink.streams();
    assert_eq!(
        first_round
            .iter()
            .map(|s| (s.first, s.count))
            .collect::<Vec<_>>(),
        vec![(5, 1), (12, 2), (21, 16), (37, 3)]
    );
    assert_eq!(indices(&first_round), lacking);
    let c = host.counts();
    assert_eq!((c.resends, c.records_resent), (4, lacking.len() as u64));
    let mut later = Vec::new();
    for t in RESEND_MIN_MS + 1..1_500 {
        host.poll(t, &mut sink);
        later.extend(indices(&sink.streams()));
    }
    assert!(
        later.len() > lacking.len(),
        "時間切れが続くはず: {}",
        later.len()
    );
    for r in &later {
        assert!(lacking.contains(r), "届き済みの記録 {r} を送り直した");
    }
    assert!(have.iter().all(|r| !later.contains(r)));
}

#[test]
fn the_sack_accumulates_shifts_with_ack_and_ignores_stale_acks() {
    let (mut host, _) = host_with_40_sent();
    let a = addr(1);
    ack_sack(&mut host, a, 1, 5, sack_of_have(5, &[6, 7]), 1);
    assert_eq!(host.sack_of(a), Some(sack_of_have(5, &[6, 7])));
    ack_sack(&mut host, a, 1, 5, sack_of_have(5, &[6]), 2);
    assert_eq!(host.sack_of(a), Some(sack_of_have(5, &[6, 7])));
    ack_sack(&mut host, a, 1, 5, sack_of_have(5, &[10]), 3);
    assert_eq!(host.sack_of(a), Some(sack_of_have(5, &[6, 7, 10])));
    assert_eq!(
        ack_sack(&mut host, a, 1, 3, wire::SACK_MASK, 4),
        HostEvent::Acked { progress: false }
    );
    assert_eq!(host.ack_of(a), Some(5));
    assert_eq!(host.sack_of(a), Some(sack_of_have(5, &[6, 7, 10])));
    ack_sack(&mut host, a, 1, 8, sack_of_have(8, &[12]), 5);
    assert_eq!(host.ack_of(a), Some(8));
    assert_eq!(host.sack_of(a), Some(sack_of_have(8, &[10, 12])));
    ack_sack(&mut host, a, 1, 39, Bits512::EMPTY, 6);
    assert_eq!(host.sack_of(a), Some(Bits512::EMPTY));
    // `ack`が一度にウィンドウの幅だけ進むと受け取れた範囲は空になる。ワードをまたぐ位置のビットも残らない。
    let mut host = window_test_host(1_000);
    host.push(Record::Seg { seg: 0 }).unwrap();
    for f in 0..SEND_WINDOW + 20 {
        host.push(frame(f)).unwrap();
    }
    let mut sink = Sink::default();
    join_acked(&mut host, a, 1, 0, &mut sink);
    host.poll(0, &mut sink);
    let have = [5, 60, 66, 100, 127];
    ack_sack(&mut host, a, 1, 2, sack_of_have(2, &have), 1);
    assert_eq!(host.sack_of(a), Some(sack_of_have(2, &have)));
    ack_sack(&mut host, a, 1, 2 + SEND_WINDOW, Bits512::EMPTY, 2);
    assert_eq!(host.ack_of(a), Some(2 + SEND_WINDOW));
    assert_eq!(host.sack_of(a), Some(Bits512::EMPTY));
}

/// ACKの範囲は512ビット全体で足し合わせる。`ack`がワードをまたいで進んだら（64の倍数でもそうでない数でも）、ビットは正しい位置へずれる。
#[test]
fn the_sack_keeps_its_bits_across_words_when_the_ack_jumps() {
    let mut host = window_test_host(1_000);
    let mut sink = Sink::default();
    let a = addr(1);
    join_acked(&mut host, a, 1, 0, &mut sink);
    for f in 0..SEND_WINDOW + 50 {
        host.push(frame(f)).unwrap();
    }
    let sent = indices(&poll_for(&mut host, &mut sink, 0, 100));
    assert_eq!(sent.len(), SEND_WINDOW as usize);
    let have = [10, 70, 129, 200, 300, 448, 505];
    ack_sack(&mut host, a, 1, 3, sack_of_have(3, &have), 101);
    assert_eq!(host.sack_of(a), Some(sack_of_have(3, &have)));
    // 後から来たACKに載っていなくても先のACKのビットは消えない。
    ack_sack(&mut host, a, 1, 3, sack_of_have(3, &[11, 506]), 102);
    let all: Vec<u32> = have.iter().copied().chain([11, 506]).collect();
    assert_eq!(host.sack_of(a), Some(sack_of_have(3, &all)));
    // `ack`を64の倍数・そうでない数・ほぼウィンドウの幅だけ進める。進んだ先より前のビットは消え、後ろは新しい位置に残る。
    for next in [3 + 64, 3 + 100, 3 + 450] {
        ack_sack(&mut host, a, 1, next, Bits512::EMPTY, 103);
        let kept: Vec<u32> = all.iter().copied().filter(|&r| r > next).collect();
        assert_eq!(
            host.sack_of(a),
            Some(sack_of_have(next, &kept)),
            "ack {next}"
        );
    }
}

#[test]
fn a_sack_naming_records_not_sent_yet_is_clamped() {
    let (mut host, mut sink) = host_with_40_sent();
    let a = addr(1);
    let lie = sack_of_have(5, &[10, 45]);
    assert_eq!(host.counts().sacks_clamped, 0);
    ack_sack(&mut host, a, 1, 5, lie, 1);
    assert_eq!(host.sack_of(a), Some(sack_of_have(5, &[10])));
    assert_eq!(host.counts().sacks_clamped, 1);
    // まだ送っていない45を「届いた」とするACKは信じない。後で45を送るときは40からの新しい記録として送る。
    // 45が失われて`ack`が進まないまま時間が過ぎれば45も送り直す。
    for r in 39..59 {
        host.push(frame(r)).unwrap();
    }
    host.poll(2, &mut sink);
    assert_eq!(indices(&sink.streams()), (40..60).collect::<Vec<_>>());
    for t in 3..300 {
        host.poll(t, &mut sink);
    }
    let resent = indices(&sink.streams());
    assert!(resent.contains(&45), "45 を送り直さなかった: {resent:?}");
    assert!(!resent.contains(&10), "範囲の中の 10 を送り直した");
    let (mut host, _) = host_with_40_sent();
    ack_sack(&mut host, a, 1, 999, wire::SACK_MASK, 1);
    assert_eq!(host.ack_of(a), Some(40));
    assert_eq!(host.sack_of(a), Some(Bits512::EMPTY));
    assert_eq!(host.counts().acks_clamped, 1);
    assert_eq!(host.counts().sacks_clamped, 0, "範囲は読んでいない");
}

fn stream_of(first: u32, reset: bool, n: u32) -> SpectateStream {
    let mut records = [Record::FILLER; MAX_STREAM_RECORDS];
    for (k, r) in records.iter_mut().take(n as usize).enumerate() {
        *r = frame(first + k as u32);
    }
    SpectateStream {
        first,
        reset,
        cookie: None,
        count: n as u8,
        records,
    }
}

fn drain(a: &mut Assembler) -> Vec<(u32, Record)> {
    std::iter::from_fn(|| a.pop_indexed()).collect()
}

#[test]
fn the_assembler_orders_dedups_and_acks_only_the_contiguous_run() {
    let mut a = Assembler::with_capacity(64);
    let r = a.on_stream(&stream_of(5, false, 5));
    assert_eq!((r.stored, r.dup, r.jumped), (5, 0, false));
    assert_eq!((a.ack(), a.pending()), (0, 0));
    assert_eq!(a.pop(), None);
    let r = a.on_stream(&stream_of(0, false, 5));
    assert_eq!(r.stored, 5);
    assert_eq!(a.ack(), 10);
    let got = drain(&mut a);
    assert_eq!(
        got.iter().map(|g| g.0).collect::<Vec<_>>(),
        (0..10).collect::<Vec<_>>()
    );
    assert!(got.iter().all(|(i, r)| *r == frame(*i)));
    let r = a.on_stream(&stream_of(8, false, 5));
    assert_eq!((r.stored, r.dup), (3, 2));
    assert_eq!(a.ack(), 13);
    let r = a.on_stream(&stream_of(8, false, 5));
    assert_eq!((r.stored, r.dup), (0, 5));
    assert_eq!(a.ack(), 13);
    a.on_stream(&stream_of(20, false, 3));
    assert_eq!(a.ack(), 13);
    a.on_stream(&stream_of(13, false, 7));
    assert_eq!(a.ack(), 23, "抜けが埋まったら、先に着いていた分まで連続");
    let got = drain(&mut a);
    assert_eq!(
        got.iter().map(|g| g.0).collect::<Vec<_>>(),
        (10..23).collect::<Vec<_>>()
    );
}

#[test]
fn reset_jumps_only_when_it_is_ahead_of_the_contiguous_run() {
    let mut a = Assembler::with_capacity(64);
    a.on_stream(&stream_of(0, false, 5));
    assert_eq!(a.pop_indexed().map(|x| x.0), Some(0));
    let r = a.on_stream(&stream_of(100, false, 3));
    assert!(!r.jumped);
    assert_eq!(a.ack(), 5);
    let r = a.on_stream(&stream_of(2, true, 3));
    assert!(!r.jumped);
    assert_eq!(a.ack(), 5);
    let r = a.on_stream(&stream_of(5, true, 2));
    assert!(!r.jumped);
    assert_eq!(a.ack(), 7);
    let r = a.on_stream(&stream_of(200, true, 2));
    assert!(r.jumped);
    assert_eq!(a.ack(), 202);
    assert_eq!(
        drain(&mut a).iter().map(|g| g.0).collect::<Vec<_>>(),
        vec![200, 201]
    );
    assert_eq!(a.counts().jumps, 1);
}

#[test]
fn the_assembler_bounds_its_store_and_stalls_ack_at_cap() {
    let cap = 4u32;
    let mut a = Assembler::with_capacity(cap as usize);
    let store = cap + SEND_WINDOW;
    let r = a.on_stream(&stream_of(0, false, 10));
    assert_eq!((r.stored, r.beyond), (10, 0));
    assert_eq!(a.ack(), cap);
    let r = a.on_stream(&stream_of(store - 1, false, 1));
    assert_eq!((r.stored, r.beyond), (1, 0));
    let r = a.on_stream(&stream_of(store, false, 1));
    assert_eq!((r.stored, r.beyond), (0, 1));
    assert_eq!(a.counts().beyond, 1);
    assert_eq!(a.pop_indexed().map(|x| x.0), Some(0));
    assert_eq!(a.ack(), cap + 1);
    let got = drain(&mut a);
    assert_eq!(got.last().map(|g| g.0), Some(9));
    assert_eq!(a.ack(), 10, "持っていた 0..10 の次の抜けの手前まで");
}

#[test]
fn the_assembler_reports_what_it_holds_beyond_the_run_in_the_ack_bit_layout() {
    let mut a = Assembler::with_capacity(8); // 置き場は 8 + 512 = 520個
    assert_eq!(a.sack(), Bits512::EMPTY, "何も持っていない");
    a.on_stream(&stream_of(0, false, 3));
    a.on_stream(&stream_of(5, false, 2));
    assert_eq!((a.ack(), a.sack()), (3, sack_of_have(3, &[5, 6])));
    // 64ビットのワードをまたぐ位置（ビット62 / 63 / 296 / 496）。
    for at in [66, 67, 300, 500] {
        a.on_stream(&stream_of(at, false, 1));
    }
    assert_eq!(a.sack(), sack_of_have(3, &[5, 6, 66, 67, 300, 500]));
    assert_eq!(
        a.sack().andn(&wire::SACK_MASK),
        Bits512::EMPTY,
        "予約ビットは立てない"
    );
    a.on_stream(&stream_of(3, false, 2));
    assert_eq!(
        (a.ack(), a.sack()),
        (7, sack_of_have(7, &[66, 67, 300, 500]))
    );
    assert!(a.pop().is_some());
    assert_eq!(a.sack(), sack_of_have(7, &[66, 67, 300, 500]));

    // 流れの制御。使うのを待てる上限が4個の所へ10個届くと`ack`は4で止まり、0〜9は置き場に残る。4は`ack`の番号なので範囲に入らず、範囲は5から。
    let cap = 4u32;
    let mut a = Assembler::with_capacity(cap as usize);
    a.on_stream(&stream_of(0, false, 10));
    a.on_stream(&stream_of(cap + SEND_WINDOW - 1, false, 1)); // 置き場に入る最後の番号（先頭 + 置き場の大きさ - 1）。ビット510
    assert_eq!(a.ack(), cap);
    assert_eq!(
        a.sack(),
        sack_of_have(cap, &[5, 6, 7, 8, 9, cap + SEND_WINDOW - 1])
    );
}

#[test]
fn a_late_reset_keeps_what_arrived_ahead_of_it_and_drops_what_is_behind() {
    let mut a = Assembler::with_capacity(8);
    a.on_stream(&stream_of(20, false, 2));
    a.on_stream(&stream_of(5, false, 1));
    assert_eq!((a.ack(), a.sack()), (0, sack_of_have(0, &[5, 20, 21])));
    let r = a.on_stream(&stream_of(10, true, 2));
    assert!(r.jumped);
    assert_eq!(a.ack(), 12);
    assert_eq!(
        a.sack(),
        sack_of_have(12, &[20, 21]),
        "先に着いた 20・21 は残し、飛び先より前の 5 は捨てる"
    );
    a.on_stream(&stream_of(12, false, 8));
    let got = drain(&mut a);
    assert_eq!(
        got.iter().map(|g| g.0).collect::<Vec<_>>(),
        (10..22).collect::<Vec<_>>()
    );
    for (idx, rec) in got {
        assert_eq!(rec, frame(idx), "番号 {idx} の中身");
    }
}

#[test]
fn the_stored_end_counts_records_held_beyond_a_gap_and_falls_back_to_the_ack() {
    let mut a = Assembler::with_capacity(8);
    assert_eq!(a.stored_end(), 0);
    a.on_stream(&stream_of(0, false, 3));
    assert_eq!((a.ack(), a.stored_end()), (3, 3));
    a.on_stream(&stream_of(7, false, 2));
    assert_eq!((a.ack(), a.stored_end()), (3, 9), "抜けの後ろの 7・8");
    drain(&mut a);
    assert_eq!(a.stored_end(), 9, "連続を渡しても後ろの記録は残る");
    a.on_stream(&stream_of(3, false, 4));
    assert_eq!((a.ack(), a.stored_end()), (9, 9));
    drain(&mut a);
    assert_eq!(a.stored_end(), 9);
    // 飛んだ先が置き場の記録より後ろなら連続して受け取れた所の終わりを返す。
    a.on_stream(&stream_of(40, false, 1));
    a.on_stream(&stream_of(60, true, 2));
    assert_eq!((a.ack(), a.stored_end()), (62, 62));
}

fn watcher(n: u16, hosts: &[SocketAddr]) -> Watcher {
    let mut cfg = watcher_cfg(n);
    cfg.host = Candidates::from_addrs(hosts).expect("候補");
    Watcher::new(cfg)
}

fn from_host(msg: &Message) -> Vec<u8> {
    seal_with(wkeys(0xA001).swapped(), Sender::SpectateHost, msg)
}

fn stream_msg(first: u32, reset: bool, n: u32) -> Message {
    Message::SpectateStream(stream_of(first, reset, n))
}

#[test]
fn the_watcher_joins_to_all_candidates_then_only_to_the_host_and_rejoins() {
    let h2 = SocketAddr::from(([127, 0, 0, 1], 47_001));
    let mut w = watcher(1, &[HOST, h2]);
    let mut sink = Sink::default();
    w.poll(0, &mut sink);
    let first = sink.take();
    assert_eq!(
        first.iter().map(|x| x.0).collect::<Vec<_>>(),
        vec![HOST, h2]
    );
    assert!(
        first
            .iter()
            .all(|x| matches!(x.1, Message::SpectateJoin(j) if j.nonce == 0xA001))
    );
    for t in 1..JOIN_RESEND_MS {
        w.poll(t, &mut sink);
        assert!(sink.0.is_empty(), "t={t} で早すぎる JOIN");
    }
    w.poll(JOIN_RESEND_MS, &mut sink);
    assert_eq!(sink.take().len(), 2);
    w.on_datagram(h2, &from_host(&stream_msg(0, true, 3)), 300, &mut sink);
    assert!(w.is_joined());
    assert_eq!(w.host_addr(), Some(h2));
    assert_eq!(
        sink.take(),
        vec![(
            h2,
            Message::SpectateAck {
                nonce: 0xA001,
                next: 3,
                relay: wire::RelayState::NO_INTRO,
                admit_ack: 0,
                cookie: None,
                sack: Bits512::EMPTY
            }
        )]
    );
    w.on_datagram(HOST, &from_host(&stream_msg(3, false, 1)), 301, &mut sink);
    assert_eq!(w.counts().foreign, 1);
    assert!(sink.0.is_empty());
    w.poll(300 + REJOIN_MS - 1, &mut sink);
    assert!(sink.0.is_empty());
    w.poll(300 + REJOIN_MS, &mut sink);
    let re = sink.take();
    assert_eq!(re.len(), 1);
    assert_eq!(re[0].0, h2);
    assert!(matches!(re[0].1, Message::SpectateJoin(_)));
}

#[test]
fn the_watcher_drops_foreign_sources_bad_tags_and_wrong_types() {
    let mut w = watcher(1, &[HOST]);
    let mut sink = Sink::default();
    let good = from_host(&stream_msg(0, true, 2));
    // 候補にない送信元でもタグが合うSTREAMは受け付ける（`tests/spectate_punch.rs`）。タグが合わなければ捨てる。
    let mut bad_from_stranger = good.clone();
    *bad_from_stranger.last_mut().unwrap() ^= 1;
    w.on_datagram(addr(5), &bad_from_stranger, 0, &mut sink);
    let mut buf = [0u8; MAX_DATAGRAM];
    let to_w = wkeys(0xA001).swapped().sealer(Sender::SpectateHost);
    let n = wire::seal(
        &to_w,
        &Seq::new(),
        SID + 1,
        &stream_msg(0, true, 2),
        &mut buf,
    )
    .unwrap();
    w.on_datagram(HOST, &buf[..n], 0, &mut sink);
    let mut bad = good.clone();
    *bad.last_mut().unwrap() ^= 1;
    w.on_datagram(HOST, &bad, 0, &mut sink);
    w.on_datagram(HOST, b"junk", 0, &mut sink);
    w.on_datagram(
        HOST,
        &from_host(&Message::Ping { send_time: 1 }),
        0,
        &mut sink,
    );
    let c = w.counts();
    assert_eq!(
        (
            c.foreign,
            c.wrong_session,
            c.bad_tag,
            c.not_hgrt,
            c.unexpected
        ),
        (1, 1, 1, 1, 1)
    );
    assert!(!w.is_joined());
    assert_eq!(w.pending(), 0);
    assert!(sink.0.is_empty(), "捨てたものに ack を返さない");
    w.on_datagram(HOST, &good, 5, &mut sink);
    assert!(w.is_joined());
    assert_eq!(w.pending(), 2);
    assert_eq!(w.silent_ms(15), Some(10));
}

#[test]
fn the_watcher_acks_every_stream_and_after_consumption_frees_room() {
    let mut cfg = watcher_cfg(1);
    cfg.host = Candidates::from_addrs(&[HOST]).unwrap();
    let mut w = Watcher::with_assembler(cfg, Assembler::with_capacity(4));
    let mut sink = Sink::default();
    let ack_sack_of = |sink: &mut Sink| match sink.take().as_slice() {
        [(_, Message::SpectateAck { next, sack, .. })] => (*next, *sack),
        other => panic!("ack が 1 通でない: {other:?}"),
    };
    let ack_of = |sink: &mut Sink| ack_sack_of(sink).0;
    w.on_datagram(
        HOST,
        &from_host(&Message::Bye(ByeReason::Cancelled)),
        0,
        &mut sink,
    );
    assert_eq!(w.host_bye(), Some(ByeReason::Cancelled));
    assert!(!w.is_joined());
    w.on_datagram(HOST, &from_host(&stream_msg(0, true, 3)), 1, &mut sink);
    assert_eq!(ack_of(&mut sink), 3);
    assert_eq!(w.host_bye(), None, "流れが来たら BYE を消す");
    w.on_datagram(HOST, &from_host(&stream_msg(0, true, 3)), 2, &mut sink);
    assert_eq!(ack_of(&mut sink), 3);
    w.on_datagram(HOST, &from_host(&stream_msg(10, false, 2)), 3, &mut sink);
    assert_eq!(
        ack_sack_of(&mut sink),
        (3, sack_of_have(3, &[10, 11])),
        "ack は 3 のまま・範囲に 10・11"
    );
    w.on_datagram(HOST, &from_host(&stream_msg(3, false, 3)), 4, &mut sink);
    assert_eq!(ack_sack_of(&mut sink), (4, sack_of_have(4, &[5, 10, 11])));
    assert!(w.pop().is_some());
    w.poll(5, &mut sink);
    assert_eq!(ack_sack_of(&mut sink), (5, sack_of_have(5, &[10, 11])));
    w.poll(6, &mut sink);
    assert!(sink.0.is_empty(), "進んでいなければ送らない");
}

#[test]
fn the_watcher_returns_the_cookie_of_the_last_stream_until_a_stream_comes_without_one() {
    let mut cfg = watcher_cfg(1);
    cfg.host = Candidates::from_addrs(&[HOST]).unwrap();
    let mut w = Watcher::with_assembler(cfg, Assembler::with_capacity(1));
    let mut sink = Sink::default();
    let cookie_of = |sink: &mut Sink| match sink.take().as_slice() {
        [(_, Message::SpectateAck { cookie, .. })] => *cookie,
        other => panic!("ack が 1 通でない: {other:?}"),
    };
    let with = |first: u32, n: u32, cookie: Option<u64>| {
        let mut s = stream_of(first, first == 0, n);
        s.cookie = cookie;
        from_host(&Message::SpectateStream(s))
    };
    w.on_datagram(HOST, &with(0, 2, Some(0x5EED)), 1, &mut sink);
    assert_eq!(cookie_of(&mut sink), Some(0x5EED));
    // 記録を使って進んだ`ack`を知らせるACKにもクッキーを載せる。最初のACKが失われても次のACKで届く。
    assert!(w.pop().is_some());
    w.poll(2, &mut sink);
    assert_eq!(cookie_of(&mut sink), Some(0x5EED));
    // ホストがACKを受けるとSTREAMにクッキーが載らなくなり、観戦者もACKに載せるのをやめる。
    w.on_datagram(HOST, &with(2, 1, None), 3, &mut sink);
    assert_eq!(cookie_of(&mut sink), None);
}

#[test]
fn a_watcher_says_bye_only_after_the_host_is_known_and_the_host_frees_the_slot() {
    let mut w = watcher(1, &[HOST]);
    let mut sink = Sink::default();
    w.bye(ByeReason::Finished, &mut sink);
    assert!(sink.0.is_empty(), "ホストが定まる前に BYE を送った");
    w.on_datagram(HOST, &from_host(&stream_msg(0, true, 3)), 0, &mut sink);
    sink.0.clear();
    w.bye(ByeReason::Cancelled, &mut sink);
    let sent = sink.take();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].0, HOST);
    assert_eq!(sent[0].1, Message::Bye(ByeReason::Cancelled));
    let mut host = SpectateHost::with_capacity(host_cfg(), 100);
    let mut hs = Sink::default();
    join(&mut host, addr(1), 1, 0, &mut hs);
    assert_eq!(host.spectator_count(), 1);
    let ev = host.on_datagram(
        addr(1),
        &to_host_as(1, &Message::Bye(ByeReason::Cancelled)),
        1,
        &mut hs,
    );
    assert_eq!(ev, HostEvent::Left);
    assert_eq!(host.spectator_count(), 0);
}

/// 1フレーム（16 ms）に1回だけ受けてACKを返す観戦者へ、3,600フレーム（60秒）以上のマッチを流す。
/// `base`・`jitter`・`drop_pct`: ネットワークの片道の時間・ばらつき・失われる割合（%） / `phase`: 観戦者が受ける時刻のずれ（ms）
/// 戻り値: （ホストが送った通数, 送り直した通数, 観戦者が捨てた重複）
fn frame_paced_run_with(base: u32, jitter: u32, phase: u32, drop_pct: u64) -> (u64, u64, u64) {
    let mut rng = Rng(0xFACE);
    let script = make_script(&mut rng, 1, 3_600);
    let limit = (script.len() as u32 + 1) * 16 + 5_000;
    let mut sim = Sim::new(
        Net::new(0x77 + u64::from(phase), base, jitter, drop_pct, 0),
        SpectateHost::with_capacity(host_cfg(), 8_192),
        script,
    );
    sim.add_watcher(1, 0, 16, ASM_CAP);
    sim.set_tick(0, 16, phase);
    sim.run_until_caught_up(limit);
    assert_matches_host(&sim, &sim.watchers[0], 0, "1 フレーム 1 回の観戦者");
    let c = sim.host.counts();
    (
        c.packets_sent,
        c.resends,
        sim.watchers[0].w.assembler_counts().dup,
    )
}

fn frame_paced_run(base: u32, phase: u32) -> (u64, u64, u64) {
    frame_paced_run_with(base, 0, phase, 0)
}

/// `lossy_run`の結果のうち（ホストが送った記録 ÷ 積んだ記録, 観戦者への送信（B/s）, 観戦者が捨てた重複）を返す。
fn lossy_cost(base: u32, jitter: u32, drop_pct: u64, seed: u64) -> (f64, f64, u64) {
    let r = lossy_run(base, jitter, drop_pct, seed);
    (r.ratio, r.bps, r.dup)
}

struct LossyRun {
    ratio: f64,
    bps: f64,
    up_bps: f64,
    dup: u64,
    /// 記録ごとの遅れ（ms）。ホストが積んでから観戦者が使うまで。
    delays: Vec<u32>,
    packets: u64,
    resent_records: u64,
    down_total: u64,
}

/// 1フレームに1回だけ受ける観戦者へ、3,600フレーム（60秒）以上のマッチを流す。観戦者が受け取った記録がホストの記録と全部一致することも見る。
fn lossy_run(base: u32, jitter: u32, drop_pct: u64, seed: u64) -> LossyRun {
    let mut rng = Rng(0xFACE);
    let script = make_script(&mut rng, 1, 3_600);
    let limit = (script.len() as u32 + 1) * 16 + 30_000;
    let mut sim = Sim::new(
        Net::new(seed, base, jitter, drop_pct, 0),
        SpectateHost::with_capacity(host_cfg(), 8_192),
        script,
    );
    sim.add_watcher(1, 0, 0, ASM_CAP);
    sim.set_tick(0, 16, 8);
    sim.run_until_caught_up(limit);
    assert_matches_host(&sim, &sim.watchers[0], 0, "落ちるネットワークの観戦者");
    let c = sim.host.counts();
    let w = &sim.watchers[0];
    let delays = w
        .got
        .iter()
        .zip(&w.got_at)
        .map(|((idx, _), at)| at.saturating_sub(sim.push_at[*idx as usize]))
        .collect();
    LossyRun {
        ratio: c.records_sent as f64 / c.pushed as f64,
        bps: sim.net.host_bytes as f64 * 1000.0 / f64::from(sim.now),
        up_bps: sim.net.watcher_bytes as f64 * 1000.0 / f64::from(sim.now),
        dup: w.w.assembler_counts().dup,
        delays,
        packets: c.packets_sent,
        resent_records: c.records_resent,
        down_total: sim.net.host_bytes,
    }
}

fn percentile(sorted: &[u32], pct: usize) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[((sorted.len() * pct).div_ceil(100)).clamp(1, sorted.len()) - 1]
}

const LOSSY_NETS: [(u32, u32, u64); 5] = [
    (30, 20, 1),
    (5, 20, 5),
    (5, 20, 12),
    (30, 100, 12),
    (60, 100, 20),
];
const LOSSY_SEEDS: [u64; 3] = [0x1234_5679, 0x2468_acf2, 0x369c_f06b];

fn lossy_table_row(
    base: u32,
    jitter: u32,
    drop_pct: u64,
) -> (u32, u32, f64, f64, f64, u64, usize, f64) {
    let mut all = Vec::new();
    let (mut ratio, mut bps, mut up, mut dup, mut total) = (0.0, 0.0, 0.0, 0, 0.0);
    for seed in LOSSY_SEEDS {
        let r = lossy_run(base, jitter, drop_pct, seed);
        ratio += r.ratio / LOSSY_SEEDS.len() as f64;
        bps += r.bps / LOSSY_SEEDS.len() as f64;
        up += r.up_bps / LOSSY_SEEDS.len() as f64;
        total += r.down_total as f64 / LOSSY_SEEDS.len() as f64;
        dup += r.dup;
        all.extend(r.delays);
    }
    all.sort_unstable();
    (
        percentile(&all, 50),
        percentile(&all, 99),
        ratio,
        bps,
        up,
        dup,
        all.len(),
        total,
    )
}

#[test]
fn sack_cuts_the_delivery_delay_on_lossy_lines() {
    // (片道, 揺れ, 落とす %, p50の上限, p99の上限)
    let cases: [(u32, u32, u64, u32, u32); 4] = [
        (30, 20, 1, 70, 190),
        (5, 20, 5, 35, 160),
        (30, 100, 12, 400, 1_000),
        (60, 100, 20, 600, 1_500),
    ];
    for (base, jitter, drop_pct, p50_max, p99_max) in cases {
        let (p50, p99, _, _, _, _, n, _) = lossy_table_row(base, jitter, drop_pct);
        eprintln!(
            "片道 {base}・揺れ {jitter}・落とす {drop_pct}%: 遅れ p50 {p50} ms・p99 {p99} ms（n = {n}）"
        );
        assert_eq!(n, 3 * 4_224, "標本の数（3 つの種の全記録）");
        assert!(
            p50 <= p50_max,
            "片道 {base}・揺れ {jitter}・落とす {drop_pct}%: p50 {p50} ms > {p50_max}"
        );
        assert!(
            p99 <= p99_max,
            "片道 {base}・揺れ {jitter}・落とす {drop_pct}%: p99 {p99} ms > {p99_max}"
        );
    }
}

#[test]
fn on_a_line_that_keeps_order_few_records_are_resent_twice() {
    for (base, drop_pct) in [(30u32, 5u64), (30, 12), (60, 12)] {
        let (mut dup, mut resent, mut pushed, mut pkts) = (0u64, 0u64, 0u64, 0u64);
        for seed in LOSSY_SEEDS {
            let r = lossy_run(base, 0, drop_pct, seed);
            dup += r.dup;
            resent += r.resent_records;
            pushed += 4_224;
            pkts += r.packets;
        }
        eprintln!(
            "片道 {base}・揺れ 0・落とす {drop_pct}%: 重複 {dup}・送り直した記録 {resent}・積んだ記録 {pushed}・通 {pkts}"
        );
        assert_eq!(pushed, 12_672, "積んだ記録の数（3 つの種）");
        assert!(
            resent > 0,
            "片道 {base}・落とす {drop_pct}%: 送り直しが 0（落とせていない）"
        );
        assert!(
            dup * 100 <= resent * 15,
            "片道 {base}・落とす {drop_pct}%: 送り直した {resent} 個のうち観戦者が捨てた重複が {dup} 個"
        );
        assert!(
            resent * 100 <= pushed * 20,
            "片道 {base}・落とす {drop_pct}%: 送り直した記録が積んだ {pushed} 個の {resent} 個"
        );
    }
}

#[test]
fn lossy_line_resends_keep_the_column_exact_and_the_cost_bounded() {
    let (_, free_bps, free_dup) = lossy_cost(5, 0, 0, 1);
    assert_eq!(free_dup, 0, "落ちないネットワークでは重複が無いはず");
    let mut n_dup_runs = 0;
    for (base, jitter, drop_pct) in LOSSY_NETS {
        for seed in LOSSY_SEEDS {
            let (ratio, bps, dup) = lossy_cost(base, jitter, drop_pct, seed);
            eprintln!(
                "片道 {base}・ばらつき {jitter}・落とす {drop_pct}%: 送った記録/積んだ記録 {ratio:.3}・{bps:.0} B/s・観戦者が捨てた重複 {dup}"
            );
            assert!(
                ratio < 1.6,
                "片道 {base}・ばらつき {jitter}・落とす {drop_pct}%: 送った記録が積んだ数の {ratio:.2} 倍"
            );
            assert!(
                bps < free_bps * 1.55,
                "片道 {base}・ばらつき {jitter}・落とす {drop_pct}%: 送りが {bps:.0} B/s（落ちないネットワーク {free_bps:.0}）"
            );
            if dup > 0 {
                n_dup_runs += 1;
            }
        }
    }
    // パケットが失われるネットワークの15回の中に、観戦者が重複を捨てた回があることを見る。
    // 1回もなければこの検査の上限を決めたときの前提が変わっているので見直す。
    assert!(n_dup_runs > 0, "落とすネットワークで重複が 1 つも出ない");
}

fn established(seat: Seat, own: &str, peer: &str) -> higanr_core::handshake::Established {
    higanr_core::handshake::Established {
        role: higanr_core::lockstep::Role::Host,
        seat,
        host_seat: seat,
        mode: wire::Mode::Delay,
        delay: 0,
        peer_name: Name::new(peer),
        own_name: Name::new(own),
        peer_latency: 0,
        peer_mode: wire::Mode::Delay,
        rollback_able: false,
        may_list: false,
        pick: higanr_core::host_pick::PickNote::NONE,
    }
}

#[test]
fn seg_head_puts_the_seg_first_and_the_names_in_seat_order() {
    let h = higanr_core::spectate::seg_head(7, &established(Seat::P1, "ホスト", "guest"));
    assert_eq!(
        h,
        [
            Record::Seg { seg: 7 },
            Record::name(Seat::P1, "ホスト".as_bytes()),
            Record::name(Seat::P2, b"guest"),
        ]
    );
    let h = higanr_core::spectate::seg_head(0, &established(Seat::P2, "me", "相手"));
    assert_eq!(h[1], Record::name(Seat::P1, "相手".as_bytes()));
    assert_eq!(h[2], Record::name(Seat::P2, b"me"));
}
