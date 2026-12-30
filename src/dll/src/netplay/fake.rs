//! 検査用の偽物。ゲーム（`FakeGame`）と、仮の時計で動くネットワーク（`FakeNet`）。
//!
//! `FakeGame`は本物のゲームの次の動きをまねる:
//! - 場面の切替: 入力の地点の後、同じtickの更新の中で行う。1 → 2（試合を読み込む）・2で要求10（再戦。作り直して読み込む）・2で要求1（メニューへ）。描画だけのフレームでは切替も更新もしない
//! - 読み込み: `load_*` tickかかる。終わった後の最初の更新で開始のフック（`on_match_start`）を呼び、次のtickがframe 0になる
//! - 試合: feedされた入力で「乱数」を進める（CHECKをゲームから読むときの値）。決めたフレーム数（`seg_frames`）を使い終えたら、最後のフレームの更新が次の要求を書く（再戦なら10、最後なら`leave_req`）
//! - メニュー: 選択に入ってから`menu_before_decide` tickでマップを決めたことにする（次の要求2）
//! - `end_menu`がtrue: フレーム数を使い終えたらマッチ終了時のメニュー（`higanr_core::end_pick::model`）を出す。メニューはfeedされた`[2]`の押した瞬間で動き、閉じたフレームに決まった項目の要求を書く（再戦10・キャラを変更1・リプレイを保存して終了6）
//!
//! feedした3本が戻り値と合わないなど、`NetPlay`の誤りを見つけたらその場でパニックする。
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::rc::Rc;

use higanr_core::end_pick::model::EndMenu;
use higanr_core::end_pick::{self, MENU_KEYS};
use higanr_core::input_model::InputState;
use higanr_core::link::Outlet;
use higanr_core::lockstep::Role;
use higanr_core::selection::Agreed;
use higanr_core::wire::{MAX_DATAGRAM, Seat, Select};

use super::menu_tests::Driver;
use super::{
    Action, BadValue, FrameRec, FrameTiming, Game, Net, Phase, REQ_LEAVE_MATCH, REQ_REBUILD_MATCH,
};
use crate::scripted::SCENE_MENU;

use super::SCENE_MATCH;
use crate::spectate_watch::WatchRecv;

pub const FRAME_US: u64 = 16_667;

fn mix(x: u64) -> u64 {
    let mut z = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// `seed`の偽のゲームがn回目（1から）に読む自分の入力ワード。`SEND_MASK`（0x00FF）の範囲で0にならない値。
pub fn local_word(seed: u64, n: u64) -> u16 {
    (mix(seed ^ (n << 20)) % 255) as u16 + 1
}

pub struct FakeGame {
    pub cur: u32,
    pub next: u32,
    menu_ticks: u32,
    pub menu_before_decide: u32,
    pub load_first: u32,
    pub load_rematch: u32,
    loading_left: u32,
    in_match: bool,
    pub frames_per_seg: u32,
    /// マッチごとのフレーム数（n番目は0から）。空か足りなければ`frames_per_seg`を使う。
    pub seg_frames: Vec<u32>,
    segs_done: usize,
    /// 1回の選択で続けるマッチの数（2つ目からは再戦）。
    pub segs_per_session: u32,
    /// 選択からマッチ（と再戦）までを繰り返す回数。回と回の間はメニューへ戻る。
    pub sessions: u32,
    /// 各回の終わりに書く次の要求。1 = キャラを変更（既定）、6 = リプレイを保存して終了。
    pub leave_req: u32,
    frames_in_seg: u32,
    segs_in_session: u32,
    sessions_done: u32,
    pub done: bool,
    seed: u64,
    word_n: u64,
    pub local_reads: u64,
    fed: [Option<u16>; 3],
    pub recs: Vec<FrameRec>,
    pub timings: Vec<FrameTiming>,
    pub render_only: u64,
    pub zero: u64,
    pub local: u64,
    pub rng: u64,
    /// 使ったフレームの数がこの値になったら乱数を1ビット変える（同期ズレの検査用）。
    pub corrupt_at: Option<u64>,
    pub select_chara: u8,
    /// 自分のSELECTに載せるマップ（両者で違えばホストの値を採る）。
    pub select_map: u8,
    pub agreed: Vec<(Seat, Agreed)>,
    pub charges: Vec<(u8, u8)>,
    pub match_starts: u32,
    /// `Some`なら`apply_agreed`がこの値で断る（SELECTが範囲の外だった場合の検査用）。
    pub reject_agreed: Option<BadValue>,
    /// `local_input`に渡されたサイドの集合。bit0 = 1P、bit1 = 2P。
    pub seats_seen: u8,
    /// 人がEscを押しているかどうか。trueなら`peek_local_input`が`ESC`を返す。
    pub esc_down: bool,
    /// `local_input`のワードに足すビット。マスクの内と外のビットを人が押した場合の検査用。
    pub local_or: u16,
    /// 今押されている数字・Tab・Ctrl・Alt/Winの集合（`Game::digit_keys`。bitの並びは`digit_keys`）。`None` = 読んではいけない間。検査がtickの間に設定する。
    pub digit_held: Option<u16>,
    /// `digit_keys`が呼ばれた回数。読んでよい段階で1 tickに1回だけ呼ばれる（マッチの外は`dispatch`、マッチの間は入力の取得のとき）。
    pub digit_reads: u64,
    /// 台本の付いた実行かどうか（`Game::scripted_run`）。
    pub scripted: bool,
    /// 台本の押下（`Game::digit_script`）。取り出すと空になる。
    pub script_press: Option<u16>,
    /// マッチ終了時のメニューを出すかどうか。falseならフレーム数を使い終えたときに次の要求を書く。`end_menus`回閉じたら`done`になる。
    pub end_menu: bool,
    pub end_menus: u32,
    menu: EndMenu,
    im2: InputState,
    /// 閉じたメニューの (マッチの番号, 最後に使ったframe, 次の要求)。続く2つは画面へ渡した縁取りと、鳴らしたカーソルの音の数。
    pub end_reqs: Vec<(u16, u32, u32)>,
    pub end_shows: Vec<end_pick::Show>,
    pub end_se: u32,
    /// 鳴らしたマッチ終了時のメニューの音（順番どおり）。
    pub end_sounds: Vec<end_pick::Se>,
    pub end_notes: Vec<(u16, end_pick::Note, u32)>,
    /// `Game::end_shadow`の答え。
    pub end_shadow: bool,
    /// `Some`なら`Game::end_view`がメニューの代わりにこの値を返す。
    pub view: Option<end_pick::View>,
}

impl FakeGame {
    pub fn new(seed: u64, frames_per_seg: u32, segs_per_session: u32, sessions: u32) -> Self {
        FakeGame {
            cur: SCENE_MENU,
            next: 0,
            menu_ticks: 0,
            menu_before_decide: 20,
            load_first: 58,
            load_rematch: 1,
            loading_left: 0,
            in_match: false,
            frames_per_seg,
            seg_frames: Vec::new(),
            segs_done: 0,
            segs_per_session,
            sessions,
            leave_req: 1,
            frames_in_seg: 0,
            segs_in_session: 0,
            sessions_done: 0,
            done: false,
            seed,
            word_n: 0,
            local_reads: 0,
            fed: [None; 3],
            recs: Vec::new(),
            timings: Vec::new(),
            render_only: 0,
            zero: 0,
            local: 0,
            rng: 0x1234_5678,
            corrupt_at: None,
            select_chara: (seed % 16) as u8,
            select_map: 1,
            // `on_input`が確保しないことを調べる検査がある。その中のpushで広がらないように先に確保しておく。
            agreed: Vec::with_capacity(64),
            charges: Vec::with_capacity(64),
            match_starts: 0,
            reject_agreed: None,
            seats_seen: 0,
            esc_down: false,
            local_or: 0,
            digit_held: None,
            digit_reads: 0,
            scripted: false,
            script_press: None,
            end_menu: false,
            end_menus: 0,
            menu: EndMenu::default(),
            im2: InputState::new(),
            end_reqs: Vec::new(),
            end_shows: Vec::with_capacity(256),
            end_se: 0,
            end_sounds: Vec::with_capacity(64),
            end_notes: Vec::with_capacity(64),
            end_shadow: false,
            view: None,
        }
    }

    pub fn do_frame<P: Driver, N: Net>(&mut self, np: &mut P, net: &mut N) -> Action {
        self.begin();
        let a = np.on_input(self, net);
        self.after(a, np);
        a
    }

    pub fn begin(&mut self) {
        self.fed = [None; 3];
    }

    pub fn after<P: Driver>(&mut self, a: Action, np: &mut P) {
        let mut played = false;
        if let Some(w) = self.fed[2] {
            self.im2.feed(w);
        }
        match a {
            Action::RenderOnly => {
                if np.phase() == Phase::Lockstep {
                    assert_eq!(self.fed, [None; 3], "描画だけのフレームで feed した");
                }
                self.render_only += 1;
                return;
            }
            Action::Local => {
                assert_eq!(self.fed, [None; 3], "lockstep の外で feed した");
                self.local += 1;
            }
            Action::Zero => {
                assert_eq!(self.fed, [Some(0); 3], "0 の tick の feed が違う");
                self.zero += 1;
            }
            Action::Menu => panic!("選択の画面を持たない偽のゲームでネットの選択が動いた"),
            Action::Played(r) => {
                // `[2]`は2人のワードのOR。メニューが出ている間だけはメニューのキーが変わることがある。
                let keep = if self.menu.shown {
                    !MENU_KEYS
                } else {
                    u16::MAX
                };
                assert_eq!(
                    [self.fed[0], self.fed[1], self.fed[2].map(|w| w & keep)],
                    [Some(r.p1), Some(r.p2), Some((r.p1 | r.p2) & keep)],
                    "feed した 3 本が返しと違う"
                );
                assert!(self.in_match, "開始の前に試合のフレームを使った");
                self.recs.push(r);
                self.timings.push(np.last_timing());
                self.rng = mix(self.rng ^ (u64::from(r.p1) << 16) ^ u64::from(r.p2));
                if self.corrupt_at == Some(self.recs.len() as u64) {
                    self.rng ^= 1;
                }
                played = true;
            }
        }
        self.update(np, played);
    }

    fn update<P: Driver>(&mut self, np: &mut P, played: bool) {
        if self.cur == SCENE_MENU && self.next == SCENE_MATCH {
            self.cur = SCENE_MATCH;
            self.next = 0;
            self.loading_left = self.load_first;
            self.in_match = false;
            self.frames_in_seg = 0;
            return;
        }
        if self.cur == SCENE_MATCH && REQ_REBUILD_MATCH.contains(&self.next) {
            self.next = 0;
            self.loading_left = self.load_rematch;
            self.in_match = false;
            self.frames_in_seg = 0;
            return;
        }
        if self.cur == SCENE_MATCH && REQ_LEAVE_MATCH.contains(&self.next) {
            self.cur = SCENE_MENU;
            self.next = 0;
            self.in_match = false;
            self.menu_ticks = 0;
            return;
        }
        if self.cur == SCENE_MENU {
            if !self.done && np.phase() == Phase::Selecting {
                self.menu_ticks += 1;
                if self.menu_ticks >= self.menu_before_decide {
                    self.next = SCENE_MATCH;
                }
            }
            return;
        }
        if self.loading_left > 0 {
            self.loading_left -= 1;
            if self.loading_left == 0 {
                np.on_match_start(self);
                self.in_match = true;
                self.match_starts += 1;
            }
            return;
        }
        if self.in_match && played {
            self.frames_in_seg += 1;
            let len = self
                .seg_frames
                .get(self.segs_done)
                .copied()
                .unwrap_or(self.frames_per_seg);
            if self.end_menu {
                self.end_menu_frame(len);
                return;
            }
            if self.frames_in_seg >= len {
                self.segs_done += 1;
                self.segs_in_session += 1;
                if self.segs_in_session < self.segs_per_session {
                    self.next = 10;
                } else {
                    self.segs_in_session = 0;
                    self.sessions_done += 1;
                    if self.sessions_done >= self.sessions {
                        self.done = true;
                    }
                    self.next = self.leave_req;
                }
            }
        }
    }
}

impl FakeGame {
    /// マッチ終了時のメニューの1フレーム。使ったフレームの更新の最後に呼ぶ。決めたフレーム数を使い終えたらメニューを出す。
    fn end_menu_frame(&mut self, len: u32) {
        if let Some(item) = self.menu.frame(self.im2.pressed) {
            let req = [10, 1, 6][usize::from(item)];
            let last = self.recs.last().map_or((0, 0), |r| (r.seg, r.frame));
            self.end_reqs.push((last.0, last.1, req));
            self.segs_done += 1;
            if self.end_reqs.len() as u32 >= self.end_menus {
                self.done = true;
            }
            self.next = req;
            return;
        }
        if !self.menu.shown && self.frames_in_seg == len {
            self.menu = EndMenu::open(self.menu.frames);
        }
    }
}

impl Game for FakeGame {
    fn scenes(&mut self) -> (u32, u32) {
        (self.cur, self.next)
    }

    fn end_view(&mut self) -> end_pick::View {
        self.view.unwrap_or(end_pick::View {
            shown: self.menu.shown,
            paused: false,
            state: self.menu.state,
            frames: self.menu.frames,
        })
    }

    fn end_se(&mut self, se: end_pick::Se) -> bool {
        if se == end_pick::Se::Cursor {
            self.end_se += 1;
        }
        self.end_sounds.push(se);
        true
    }

    fn end_show(&mut self, show: &end_pick::Show) {
        self.end_shows.push(*show);
    }

    fn end_note(&mut self, seg: u16, note: end_pick::Note, frame: u32) {
        self.end_notes.push((seg, note, frame));
    }

    fn end_shadow(&mut self) -> bool {
        self.end_shadow
    }

    fn local_input(&mut self, seat: Seat) -> u16 {
        self.seats_seen |= 1 << (seat as u8);
        self.word_n += 1;
        self.local_reads += 1;
        local_word(self.seed, self.word_n) | self.local_or
    }

    fn digit_keys(&mut self) -> Option<u16> {
        self.digit_reads += 1;
        self.digit_held
    }

    fn digit_script(&mut self) -> Option<u16> {
        self.script_press.take()
    }

    fn scripted_run(&self) -> bool {
        self.scripted
    }

    /// 押しているのは`esc_down`のときのEscだけにする。`local_input`は疑似乱数のワードでEscも含むので、そのまま返すと観戦者が勝手に抜ける。
    /// `word_n`も進めない。
    fn peek_local_input(&mut self) -> u16 {
        if self.esc_down {
            higanr_core::input_model::keys::ESC
        } else {
            0
        }
    }

    fn feed(&mut self, index: u32, word: u16) {
        if let Some(f) = self.fed.get_mut(index as usize) {
            assert!(f.is_none(), "同じ tick に index {index} を 2 回 feed した");
            *f = Some(word);
        }
    }

    fn own_select(&mut self, _seat: Seat, role: Role) -> Select {
        Select {
            match_no: 0,
            chara: self.select_chara,
            color: 0,
            life: 10,
            charge: self.select_chara % 3,
            map: self.select_map,
            difficulty: 2,
            cpu_1p: 0,
            cpu_2p: 0,
            background: 0,
            // マッチごとに変える。再戦で送り直すシードが切替のtickの値かどうかを見分けるため。
            rng_seed: if role == Role::Host {
                777u16.wrapping_add(self.segs_done as u16)
            } else {
                0
            },
            option_digest: 0,
        }
    }

    fn apply_agreed(&mut self, peer_seat: Seat, agreed: &Agreed) -> Result<(), BadValue> {
        if let Some(bad) = self.reject_agreed {
            return Err(bad);
        }
        self.agreed.push((peer_seat, *agreed));
        Ok(())
    }

    fn write_charge(&mut self, p1: u8, p2: u8) -> bool {
        self.charges.push((p1, p2));
        true
    }

    fn check_values(&mut self) -> (u16, u32, u8, u8) {
        (self.rng as u16, (self.rng >> 16) as u32, 10, 10)
    }
}

#[derive(Clone, Copy)]
struct Packet {
    due: u64,
    from: SocketAddr,
    len: usize,
    bytes: [u8; MAX_DATAGRAM],
}

type Inbox = Rc<RefCell<VecDeque<Packet>>>;

/// 仮の時計で動くネットワーク。`pair`で2つ作り、互いの受信キューへ送る。送信で確保しないように受信キューは先に広げておく。
pub struct FakeNet {
    me: SocketAddr,
    /// 相手のアドレス。ほかの宛先へ送ったパケットは届かず`misdirected`に数える。
    peer: SocketAddr,
    /// 相手以外の宛先へ送った数。候補が1つの検査では0になる。
    pub misdirected: u32,
    clock: Rc<Cell<u64>>,
    inbox: Inbox,
    peer_inbox: Inbox,
    pub delay_us: u64,
    /// 送ったパケットの番号（1から）がこの値の倍数なら届けない。0なら全部届ける。
    pub drop_every: u32,
    pub sent: u32,
    pub dropped: u32,
    pub waits: u32,
    /// 送ったパケットのtype（offset 5）ごとの数。対戦が成立する前にMENU・INPUT・CHECKなどを送っていないことを見るのに使う。
    pub types: [u32; 32],
    /// `link_up`が呼ばれた回数。
    pub link_ups: u32,
    /// 送信元ポートが相手ごとに変わるかどうか。`own_nat`が返す値の元にする。`None`は分からない。
    pub varies: Option<bool>,
    /// `own_nat`が返す、UPnPで割り当てられているかどうか。
    pub upnp: bool,
    /// `note_delay`で渡された最後の往復の要約（`None`は入れない）。`delay_notes`はその回数。
    pub delay_last: Option<higanr_core::rtt_probe::DelaySnapshot>,
    /// 最後に渡された自分の上り（B/s）。
    pub host_uplink_last: u32,
    pub delay_notes: u32,
    /// 観戦者の受信の処理（`watch_install`）。設定した後に届いたパケットは全部これに渡る。本物では受信スレッドが動かす。ここでは`run_watch`が動かす。
    watch: Option<WatchRecv>,
}

const INBOX_CAP: usize = 512;

impl FakeNet {
    pub fn pair(a: SocketAddr, b: SocketAddr, delay_us: u64) -> (FakeNet, FakeNet, Rc<Cell<u64>>) {
        let clock = Rc::new(Cell::new(1_000_000));
        let ia: Inbox = Rc::new(RefCell::new(VecDeque::with_capacity(INBOX_CAP)));
        let ib: Inbox = Rc::new(RefCell::new(VecDeque::with_capacity(INBOX_CAP)));
        let mk = |me, peer_addr, inbox: &Inbox, peer: &Inbox| FakeNet {
            me,
            peer: peer_addr,
            misdirected: 0,
            clock: Rc::clone(&clock),
            inbox: Rc::clone(inbox),
            peer_inbox: Rc::clone(peer),
            delay_us,
            drop_every: 0,
            sent: 0,
            dropped: 0,
            waits: 0,
            types: [0; 32],
            link_ups: 0,
            varies: None,
            upnp: false,
            delay_last: None,
            host_uplink_last: 0,
            delay_notes: 0,
            watch: None,
        };
        let na = mk(a, b, &ia, &ib);
        let nb = mk(b, a, &ib, &ia);
        (na, nb, clock)
    }

    /// 相手ではない送信元`from`から1通届いたことにする。候補にない送信元の検査用。
    pub fn inject_from(&self, from: SocketAddr, bytes: &[u8]) {
        let mut p = Packet {
            due: self.clock.get(),
            from,
            len: bytes.len().min(MAX_DATAGRAM),
            bytes: [0; MAX_DATAGRAM],
        };
        if let Some(dst) = p.bytes.get_mut(..p.len) {
            dst.copy_from_slice(bytes.get(..p.len).unwrap_or(&[]));
        }
        self.inbox.borrow_mut().push_back(p);
    }

    fn next_due(&self) -> Option<u64> {
        self.inbox.borrow().front().map(|p| p.due)
    }

    /// 本物の受信スレッドの1周の代わり。届いたパケットを観戦者の受信の処理へ渡し、定期処理をする。
    /// ゲームのスレッドが時計を読むたび・待つたびに動くので、本物と同じくtickの間にも受ける。
    /// ゲームのスレッドが止まった場合の検査では、検査がこれを直接呼ぶ。
    pub fn run_watch(&mut self) {
        let Some(mut r) = self.watch.take() else {
            return;
        };
        let mut buf = [0u8; MAX_DATAGRAM];
        while let Some((from, n, t_us)) = self.recv(&mut buf) {
            r.on_datagram(from, buf.get(..n).unwrap_or(&[]), t_us, self);
        }
        r.service(self.clock.get(), self);
        self.watch = Some(r);
    }
}

impl Outlet for FakeNet {
    fn send(&mut self, to: SocketAddr, bytes: &[u8]) {
        if to != self.peer {
            self.misdirected += 1;
            return;
        }
        self.sent += 1;
        if bytes.starts_with(&higanr_core::wire::MAGIC)
            && let Some(n) = bytes
                .get(5)
                .and_then(|&t| self.types.get_mut(usize::from(t)))
        {
            *n += 1;
        }
        if self.drop_every != 0 && self.sent.is_multiple_of(self.drop_every) {
            self.dropped += 1;
            return;
        }
        let mut p = Packet {
            due: self.clock.get() + self.delay_us,
            from: self.me,
            len: bytes.len().min(MAX_DATAGRAM),
            bytes: [0; MAX_DATAGRAM],
        };
        if let Some(dst) = p.bytes.get_mut(..p.len) {
            dst.copy_from_slice(bytes.get(..p.len).unwrap_or(&[]));
        }
        let mut q = self.peer_inbox.borrow_mut();
        assert!(
            q.len() < INBOX_CAP,
            "仮のネットワークの受け箱が溢れた（検査の作りの誤り）"
        );
        q.push_back(p);
    }
}

impl Net for FakeNet {
    fn now_us(&mut self) -> u64 {
        self.run_watch();
        self.clock.get()
    }

    fn recv(&mut self, buf: &mut [u8; MAX_DATAGRAM]) -> Option<(SocketAddr, usize, u64)> {
        let now = self.clock.get();
        let mut q = self.inbox.borrow_mut();
        if q.front().is_some_and(|p| p.due <= now) {
            let p = q.pop_front()?;
            buf.copy_from_slice(&p.bytes);
            return Some((p.from, p.len, p.due));
        }
        None
    }

    fn wait(&mut self, us: u32) -> bool {
        self.waits += 1;
        let now = self.clock.get();
        let until = now + u64::from(us);
        let (t, timed_out) = match self.next_due() {
            Some(d) if d <= until => (d.max(now), false),
            _ => (until, true),
        };
        self.clock.set(t);
        self.run_watch();
        timed_out
    }

    fn watch_install(&mut self, r: WatchRecv) -> Result<(), WatchRecv> {
        if self.watch.is_some() {
            return Err(r);
        }
        self.watch = Some(r);
        Ok(())
    }

    fn link_up(&mut self) {
        self.link_ups += 1;
    }

    fn note_delay(&mut self, snap: Option<higanr_core::rtt_probe::DelaySnapshot>) {
        if snap.is_some() {
            self.delay_last = snap;
            self.delay_notes += 1;
        }
    }

    fn note_host_uplink(&mut self, bps: u32) {
        self.host_uplink_last = bps;
    }

    fn own_nat(&mut self) -> higanr_core::nat::NatMark {
        higanr_core::nat::NatMark {
            symmetry: higanr_core::nat::Symmetry::from_depends(self.varies),
            upnp: self.upnp,
        }
    }
}
