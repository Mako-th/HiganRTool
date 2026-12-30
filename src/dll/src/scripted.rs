//! 台本を1 tick進めてゲームへ入力を渡す。台本はテスト用に書いた操作の列で、画面の状態を条件に次の段階へ進む。
//! 1. `advance`: 今の画面の状態を読み（`read_obs`）、台本を1 tick進めて（`Engine::step`）入力ワードを決める
//! 2. `commit`: 入力ワードをゲームのfeedに渡す。InputManager 3本の中身をfeedの前後でコピーして記録する
//!
//! ゲームのメモリの読み取りとゲームの関数の呼び出しは`TickIo`に任せる（本物は`script_win::RealTickIo`。検査は偽物）。
//! ゲームのスレッドで走るのでメモリの確保・ファイル・ロック待ち・`unwrap`は使わない。
#![forbid(unsafe_code)]

use higanr_core::input_model::MATCH_SEND_MASK;
use higanr_core::script::{Engine, Obs, Out, Status};

use crate::feeds::{FeedRecord, IM_BYTES};
use crate::netplay::SCENE_MATCH;
use crate::th09_addr::{
    GLOBAL_STATE, GLOBAL_STATE_DEMO, GUI_PTR, GUI_TALK, INPUT_MANAGERS, LOADING, MAIN_MENU_PTR,
    MATCH_END_MENU, MENU_CURSOR, MENU_SCREEN_ID, MENU_SUBSTATE, MENU_TRANSITIONING, PAUSE,
    SUP_SCENE_CUR, SUPERVISOR,
};

/// タイトルとメニューの場面の番号。MainMenuのフィールドはこの場面の間だけ使う。
pub const SCENE_MENU: u32 = 1;

/// ゲームのスレッドが読むアドレス。値の意味は`th09_addr`にある。検査では検査用の静的変数を指す。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GameAddrs {
    pub supervisor: u32,
    pub pause: u32,
    pub loading: u32,
    pub global_state: u32,
    /// MainMenuへのポインタが入っているアドレス。ポインタの先は例外を出さない読み方（`safe_u32`）でだけ読む。
    pub main_menu_ptr: u32,
    pub input_managers: [u32; 3],
    /// マッチ終了時のメニューが出ているかどうかの1バイト。4バイトで読んで下位の1バイトだけを見る。
    pub match_end_menu: u32,
    /// Guiへのポインタが入っているアドレス。会話の状態を読むのに使う。ポインタの先は`safe_u32`でだけ読む。
    pub gui_ptr: u32,
}

impl GameAddrs {
    pub fn th09() -> Self {
        GameAddrs {
            supervisor: SUPERVISOR,
            pause: PAUSE,
            loading: LOADING,
            global_state: GLOBAL_STATE,
            main_menu_ptr: MAIN_MENU_PTR,
            input_managers: INPUT_MANAGERS,
            match_end_menu: MATCH_END_MENU,
            gui_ptr: GUI_PTR,
        }
    }

    /// `data_u32`と`read_im`が直接読む範囲（アドレス、バイト数）。読み取り可能かどうかを設置の前に調べるために使う。
    pub fn direct_ranges(&self) -> [(u32, u32); 10] {
        let im = IM_BYTES as u32;
        [
            (self.supervisor.wrapping_add(SUP_SCENE_CUR), 4),
            (self.pause, 4),
            (self.loading, 4),
            (self.global_state, 4),
            (self.main_menu_ptr, 4),
            (self.input_managers[0], im),
            (self.input_managers[1], im),
            (self.input_managers[2], im),
            (self.match_end_menu, 4),
            (self.gui_ptr, 4),
        ]
    }
}

/// Guiの会話の状態`v`が会話中を表すかどうか。ゲーム自身の判定`0x00404980`と同じ。
/// - 0以上: 会話中
/// - −1: 会話なし
/// - −2: 会話中とみなす。ゲームの判定に合わせた（意味は未確認。実機で見えた値の中にはなかった）
pub fn talk_state_running(v: u32) -> bool {
    let s = v as i32;
    s >= 0 || s == -2
}

/// 会話が走っているかどうか（台本の`talk=`の条件）。場面2でないときと読めないときは`None`。
/// 場面1では前のマッチの古いGuiを読むことがあるので読まない。
/// 読めないまま押すより条件が満たされずに台本が止まって理由が残る方が安全。
fn read_talk(io: &mut dyn TickIo, a: &GameAddrs, scene: u32) -> Option<bool> {
    if scene != SCENE_MATCH {
        return None;
    }
    io.safe_u32(a.gui_ptr)
        .filter(|&p| p != 0)
        .and_then(|p| p.checked_add(GUI_TALK))
        .and_then(|addr| io.safe_u32(addr))
        .map(talk_state_running)
}

/// マッチ終了時のメニューを操作してよいかどうか。メニューの印`[0x4A7ECE]`が0でなく、会話が走っていないときだけtrue。
/// 会話の状態が読めないときはfalse。押したキーで会話を送ってしまわないため。
///
/// 会話も見るのは会話が終わる前に印が1になることがないと言い切れないため。印を1にする所は2つある:
/// - `0x4178BE`: 会話の状態が0以上の間は通らない（直前の`0x417854`で調べて`0x417bf1`へ飛ぶ）
/// - `0x4170A8`: 途中（`0x41705B`から）に会話の状態を見る命令は見つからなかった（ないとは検証していない）
///
/// 会話のウィンドウは会話が終わった後も描かれたままかもしれない（推定）。
/// 印は決定の20フレーム後に0に戻る（`0x435A4A`・`0x43560C`）。
/// メニューは出てから4フレームは入力を見ない。台本ではtrueになってから10 tick以上待って押すこと。
fn end_menu_pressable(menu_flag: bool, talk: Option<bool>) -> bool {
    menu_flag && talk == Some(false)
}

/// ゲームのメモリと関数。本物は`script_win::RealTickIo`。どれもメモリの確保もパニックもしない。
pub trait TickIo {
    /// ゲームの.dataの4バイトを直接読む。`addr`は設置の前に読み取り可能と調べたアドレス（`direct_ranges`）だけ。
    fn data_u32(&mut self, addr: u32) -> u32;
    /// 4バイトを例外を出さない読み方（自分のプロセスへの`ReadProcessMemory`）で読む。読めなければ`None`。
    fn safe_u32(&mut self, addr: u32) -> Option<u32>;
    fn read_im(&mut self, addr: u32, out: &mut [u8; IM_BYTES]);
    /// 自分の入力を1回読む。戻り値の下位16ビットが入力ワード。
    /// - ネットワークのセッションがあり、poll（`0x0042B850`）の入口のバイト列が期待どおりのとき: pollを1Pの設定で呼ぶ。pollが書き換える1P用のInputManagerは元に戻す
    /// - それ以外: `0x0042BE40`を呼ぶ。InputManagerには書かない
    fn local_input(&mut self) -> u32;
    /// ゲームのfeed `0x0042ACE0`を1回呼ぶ。`index`はInputManagerの番号（ecx）、`word`は入力ワード（edx）。
    fn feed(&mut self, index: u32, word: u32);
}

/// 今の画面の状態を読む。MainMenuのフィールドは場面1のときだけ読む。MainMenuがないときと読めないときは`None`。
pub fn read_obs(io: &mut dyn TickIo, a: &GameAddrs) -> Obs {
    let scene = io.data_u32(a.supervisor.wrapping_add(SUP_SCENE_CUR));
    // 一時停止は1バイトのフィールド。ほかの3バイトは別の値なので見ない。
    let pause = io.data_u32(a.pause) & 0xFF != 0;
    let loading = io.data_u32(a.loading) != 0;
    let demo = io.data_u32(a.global_state) & GLOBAL_STATE_DEMO != 0;
    let mut menu = [None; 4];
    if scene == SCENE_MENU
        && let Some(p) = io.safe_u32(a.main_menu_ptr).filter(|&p| p != 0)
    {
        for (m, off) in menu.iter_mut().zip([
            MENU_SCREEN_ID,
            MENU_CURSOR,
            MENU_SUBSTATE,
            MENU_TRANSITIONING,
        ]) {
            *m = p.checked_add(off).and_then(|addr| io.safe_u32(addr));
        }
    }
    let [screen, cursor, sub, trans] = menu;
    let menu_flag = io.data_u32(a.match_end_menu) & 0xFF != 0;
    let talk = read_talk(io, a, scene);
    Obs {
        scene,
        screen,
        cursor,
        sub,
        trans,
        pause,
        loading,
        demo,
        end_menu: end_menu_pressable(menu_flag, talk),
        menu_flag,
        talk,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickOut {
    /// 入口の戻り値。0 = 元の飛び先（poll_all）へ進む、1 = poll_allを呼ばずに戻る。
    pub ret: u32,
    /// 撮影する理由のビット（`higanr_core::script`の`START`〜`WAIT`）。0なら撮らない。
    pub shot: u8,
    pub step: u16,
    /// 台本が終わったか止まったかどうか。trueならこのtickからゲーム自身に入力を読ませる。
    pub stop: bool,
    /// ゲームへ渡した入力の記録。渡さなかったtickは`None`。
    pub record: Option<FeedRecord>,
    pub status: Status,
}

/// 台本を1 tick進めて入力を渡す。元のpoll_allの代わりになる。
#[cfg(test)] // 検査用。本物は`script_win`が`advance`と`commit`を別々に呼ぶ。分けて呼んでも結果が同じことを検査で見る
pub fn tick(engine: &mut Engine, io: &mut dyn TickIo, a: &GameAddrs, k: u32) -> TickOut {
    let stepped = advance(engine, io, a);
    commit(io, a, k, &stepped)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stepped {
    pub out: Out,
    pub status: Status,
}

impl Stepped {
    /// 台本がこのtickに押す入力ワード。1Pと2Pの両方を合わせる。台本が終わったか止まっていれば`None`。
    pub fn word(&self) -> Option<u16> {
        self.out.feed.map(|(p1, p2)| (p1 | p2) & MATCH_SEND_MASK)
    }
}

/// 画面を読んで台本を1 tick進める。ゲームへは入力を渡さない。
/// `commit`と分けてあるのは観戦者のため。観戦中は台本の入力をゲームへ渡さずEscだけを読むが、台本は1 tickに1回進めたい。
/// 進めた後で入力も渡すと決まったら同じ結果を`commit`に渡す。もう一度は進めない。
pub fn advance(engine: &mut Engine, io: &mut dyn TickIo, a: &GameAddrs) -> Stepped {
    let obs = read_obs(io, a);
    let out = engine.step(&obs);
    Stepped {
        out,
        status: engine.status(),
    }
}

/// `advance`の結果をゲームへ渡す。台本は進めない。台本が終わったか止まっていれば何も渡さず、ゲーム自身に入力を読ませる。
/// InputManagerの0番に1P、1番に2P、2番に両方を合わせたワードをこの順に渡す。
pub fn commit(io: &mut dyn TickIo, a: &GameAddrs, k: u32, stepped: &Stepped) -> TickOut {
    let (out, status) = (stepped.out, stepped.status);
    let Some((p1, p2)) = out.feed else {
        return TickOut {
            ret: 0,
            shot: out.shot,
            step: out.step,
            stop: true,
            record: None,
            status,
        };
    };
    // 使えないビットは台本を読み込むときに断っている。ゲームへ渡す直前でも念のため落とす。
    let (p1, p2) = (p1 & MATCH_SEND_MASK, p2 & MATCH_SEND_MASK);
    let mut rec = FeedRecord {
        k,
        step: out.step,
        p1,
        p2,
        local: 0,
        before: [[0u8; IM_BYTES]; 3],
        after: [[0u8; IM_BYTES]; 3],
    };
    for (addr, b) in a.input_managers.iter().zip(rec.before.iter_mut()) {
        io.read_im(*addr, b);
    }
    rec.local = io.local_input() as u16;
    for (i, w) in rec.words().iter().enumerate() {
        io.feed(i as u32, *w as u32);
    }
    for (addr, b) in a.input_managers.iter().zip(rec.after.iter_mut()) {
        io.read_im(*addr, b);
    }
    TickOut {
        ret: 1,
        shot: out.shot,
        step: out.step,
        stop: false,
        record: Some(rec),
        status,
    }
}

/// 台本の進み具合。ゲームのスレッドがアトミック変数に`code`の値を書き、読み取りのスレッドが読む。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RunState {
    #[default]
    Idle,
    Running,
    Done,
    Aborted,
    Panicked,
}

impl RunState {
    pub fn code(self) -> u32 {
        match self {
            RunState::Idle => 0,
            RunState::Running => 1,
            RunState::Done => 2,
            RunState::Aborted => 3,
            RunState::Panicked => 4,
        }
    }

    pub fn from_code(c: u32) -> Self {
        match c {
            1 => RunState::Running,
            2 => RunState::Done,
            3 => RunState::Aborted,
            4 => RunState::Panicked,
            _ => RunState::Idle,
        }
    }

    pub fn of(s: Status) -> Self {
        match s {
            Status::Running { .. } => RunState::Running,
            Status::Done => RunState::Done,
            Status::Aborted { .. } => RunState::Aborted,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Progress {
    pub state: RunState,
    /// 今の段階の番号（0始まり）。台本が止まったときは止まった段階。
    pub step: u32,
    /// 止まった段階が台本のファイルの何行目か。止まっていなければ0。
    pub line: u32,
    /// 入力の入口を通ったtickの数とそのうち台本が入力を渡したtickの数。
    pub ticks: u32,
    pub fed: u32,
    /// `SCRIPT_ON`が1かどうか。0なら入力の入口は台本もネットワークも動かさない。
    pub on: bool,
}

impl Progress {
    pub fn finished(&self) -> bool {
        !matches!(self.state, RunState::Running) || !self.on
    }

    pub fn text(&self, steps: Option<usize>) -> String {
        let n = steps.map_or(String::new(), |n| format!("（全 {n} 段）"));
        let body = match self.state {
            RunState::Idle => "台本は置いていない".to_string(),
            RunState::Running => format!("まだ走っている（段 {}{n}）", self.step),
            RunState::Done => format!("最後の段まで終わった{n}"),
            RunState::Aborted => format!(
                "行 {} の段 {} で条件が満たされずに止まった{n}",
                self.line, self.step
            ),
            RunState::Panicked => format!(
                "ゲームのスレッドでパニックを受けて止めた（段 {}{n}）",
                self.step
            ),
        };
        format!(
            "{body}。入口を通った tick {} / feed した tick {} / 分岐は{}",
            self.ticks,
            self.fed,
            if self.on {
                "開いている"
            } else {
                "閉じた"
            }
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::feeds::{FeedChecker, im_from_bytes, im_to_bytes};
    use higanr_core::input_model::{InputState, keys};
    use higanr_core::script::{END, POST, PRE, START, parse};
    use std::collections::HashMap;

    pub(crate) const ADDRS: GameAddrs = GameAddrs {
        supervisor: 0x0010_0000,
        pause: 0x0020_0000,
        loading: 0x0020_0004,
        global_state: 0x0020_0008,
        main_menu_ptr: 0x0020_000C,
        input_managers: [0x0030_0000, 0x0030_008E, 0x0030_011C],
        match_end_menu: 0x0020_0010,
        gui_ptr: 0x0020_0014,
    };
    const MENU: u32 = 0x0400_0000;
    const GUI: u32 = 0x0500_0000;

    /// 偽のゲーム。`data`は直接読む値、`safe`は例外を出さない読み方で読む値（ないアドレスは読めない）、`ims`は模型どおりに動くInputManager、`log`は呼ばれた順の記録。
    pub(crate) struct FakeIo {
        pub data: HashMap<u32, u32>,
        pub safe: HashMap<u32, u32>,
        pub ims: [InputState; 3],
        pub local: u32,
        pub log: Vec<String>,
    }

    impl FakeIo {
        pub(crate) fn new(scene: u32) -> Self {
            let mut data = HashMap::new();
            data.insert(ADDRS.supervisor + SUP_SCENE_CUR, scene);
            data.insert(ADDRS.pause, 0);
            data.insert(ADDRS.loading, 0);
            data.insert(ADDRS.global_state, 0);
            data.insert(ADDRS.match_end_menu, 0);
            FakeIo {
                data,
                safe: HashMap::new(),
                ims: [InputState::new(); 3],
                local: 0xABCD_0024,
                log: Vec::new(),
            }
        }
    }

    impl TickIo for FakeIo {
        fn data_u32(&mut self, addr: u32) -> u32 {
            *self
                .data
                .get(&addr)
                .expect("偽物: 直に読むアドレスが置かれていない")
        }
        fn safe_u32(&mut self, addr: u32) -> Option<u32> {
            self.safe.get(&addr).copied()
        }
        fn read_im(&mut self, addr: u32, out: &mut [u8; IM_BYTES]) {
            let i = ADDRS
                .input_managers
                .iter()
                .position(|&a| a == addr)
                .expect("偽物: InputManager でないアドレス");
            self.log.push(format!("im{i}"));
            *out = im_to_bytes(&self.ims[i]);
        }
        fn local_input(&mut self) -> u32 {
            self.log.push("local".to_string());
            self.local
        }
        fn feed(&mut self, index: u32, word: u32) {
            self.log.push(format!("feed {index} {word:#x}"));
            self.ims[index as usize].feed(word as u16);
        }
    }

    #[test]
    fn read_obs_follows_the_design() {
        let mut io = FakeIo::new(1);
        io.safe.insert(ADDRS.main_menu_ptr, MENU);
        io.safe.insert(MENU + MENU_SCREEN_ID, 8);
        io.safe.insert(MENU + MENU_CURSOR, 3);
        io.safe.insert(MENU + MENU_SUBSTATE, 1);
        io.data.insert(ADDRS.pause, 7);
        io.data.insert(ADDRS.loading, 0x100);
        io.data.insert(ADDRS.global_state, 0x0C); // bit1は0（bit2・bit3）
        let o = read_obs(&mut io, &ADDRS);
        assert_eq!(
            (o.scene, o.screen, o.cursor, o.sub, o.trans),
            (1, Some(8), Some(3), Some(1), None)
        );
        assert_eq!((o.pause, o.loading, o.demo), (true, true, false));
        io.data.insert(ADDRS.global_state, 0x0E);
        assert!(read_obs(&mut io, &ADDRS).demo);
        io.data.insert(ADDRS.pause, 0xFFFF_FF00);
        assert!(!read_obs(&mut io, &ADDRS).pause);
        io.data.insert(ADDRS.pause, 0x0000_0002);
        assert!(read_obs(&mut io, &ADDRS).pause);
        io.safe.insert(ADDRS.main_menu_ptr, 0);
        io.safe.insert(MENU_SCREEN_ID, 99);
        assert_eq!(read_obs(&mut io, &ADDRS).screen, None);
        io.safe.insert(ADDRS.main_menu_ptr, MENU);
        io.data.insert(ADDRS.supervisor + SUP_SCENE_CUR, 2);
        let o = read_obs(&mut io, &ADDRS);
        assert_eq!((o.scene, o.screen, o.cursor), (2, None, None));
    }

    #[test]
    fn end_menu_is_pressable_only_when_flag_is_set_and_no_talk_runs() {
        let mut io = FakeIo::new(2);
        let talk = |io: &mut FakeIo, v: Option<u32>| {
            io.safe.remove(&(GUI + GUI_TALK));
            if let Some(v) = v {
                io.safe.insert(GUI + GUI_TALK, v);
            }
        };
        io.safe.insert(ADDRS.gui_ptr, GUI);
        talk(&mut io, Some(u32::MAX));
        assert!(!read_obs(&mut io, &ADDRS).end_menu);
        io.data.insert(ADDRS.match_end_menu, 1);
        assert!(read_obs(&mut io, &ADDRS).end_menu);
        for v in [0, 200, 201, u32::MAX - 1] {
            talk(&mut io, Some(v));
            assert!(!read_obs(&mut io, &ADDRS).end_menu, "会話の状態 {v}");
        }
        talk(&mut io, None);
        assert!(!read_obs(&mut io, &ADDRS).end_menu, "会話の欄が読めない");
        talk(&mut io, Some(u32::MAX));
        io.safe.insert(ADDRS.gui_ptr, 0);
        assert!(!read_obs(&mut io, &ADDRS).end_menu, "Gui が 0");
        io.safe.remove(&ADDRS.gui_ptr);
        assert!(!read_obs(&mut io, &ADDRS).end_menu, "Gui が読めない");
        io.safe.insert(ADDRS.gui_ptr, GUI);
        assert!(read_obs(&mut io, &ADDRS).end_menu, "戻したのに真にならない");
        io.data.insert(ADDRS.match_end_menu, 0xFFFF_FF00);
        assert!(!read_obs(&mut io, &ADDRS).end_menu);
        io.data.insert(ADDRS.match_end_menu, 0x0000_0001);
        assert!(read_obs(&mut io, &ADDRS).end_menu);
    }

    #[test]
    fn obs_talk_is_none_when_unreadable_and_menu_flag_ignores_talk() {
        let mut io = FakeIo::new(2);
        io.safe.insert(ADDRS.gui_ptr, GUI);
        for (v, want) in [
            (0, true),
            (200, true),
            (201, true),
            (u32::MAX - 1, true),
            (u32::MAX, false),
        ] {
            io.safe.insert(GUI + GUI_TALK, v);
            assert_eq!(read_obs(&mut io, &ADDRS).talk, Some(want), "会話の状態 {v}");
        }
        io.safe.insert(GUI + GUI_TALK, 200);
        io.data.insert(ADDRS.match_end_menu, 1);
        let o = read_obs(&mut io, &ADDRS);
        assert_eq!((o.menu_flag, o.end_menu), (true, false));
        io.data.insert(ADDRS.match_end_menu, 0xFFFF_FF00);
        assert!(!read_obs(&mut io, &ADDRS).menu_flag);
        io.safe.remove(&(GUI + GUI_TALK));
        assert_eq!(read_obs(&mut io, &ADDRS).talk, None, "会話の欄が読めない");
        io.safe.insert(GUI + GUI_TALK, u32::MAX);
        io.safe.insert(ADDRS.gui_ptr, 0);
        assert_eq!(read_obs(&mut io, &ADDRS).talk, None, "Gui が 0");
        io.safe.remove(&ADDRS.gui_ptr);
        assert_eq!(read_obs(&mut io, &ADDRS).talk, None, "Gui が読めない");
        io.safe.insert(ADDRS.gui_ptr, GUI);
        assert_eq!(read_obs(&mut io, &ADDRS).talk, Some(false));
        io.data.insert(ADDRS.supervisor + SUP_SCENE_CUR, 1);
        assert_eq!(read_obs(&mut io, &ADDRS).talk, None, "場面 1");
    }

    #[test]
    fn a_script_sends_talk_with_z_then_skips_and_presses_the_menu() {
        let script = parse(
            "scene=2 menuflag=1 wait=1 note=up\n\
             scene=2 talk=1 optional=1 limit=5 wait=2 p1=Z shot=none\n\
             scene=2 talk=1 optional=1 limit=5 wait=2 p1=Z shot=none\n\
             scene=2 talk=1 optional=1 limit=5 wait=2 p1=Z shot=none\n\
             scene=2 endmenu=1 wait=1 p1=DOWN\n",
        )
        .unwrap();
        let mut e = Engine::new(script);
        let mut io = FakeIo::new(2);
        io.safe.insert(ADDRS.gui_ptr, GUI);
        io.safe.insert(GUI + GUI_TALK, 200);
        let mut pressed: Vec<u16> = Vec::new();
        let run = |e: &mut Engine, io: &mut FakeIo, k: u32| -> u16 {
            let o = tick(e, io, &ADDRS, k);
            assert!(!o.stop, "k={k}: 台本が止まった {:?}", o.status);
            o.record.unwrap().p1
        };
        for k in 0..4 {
            pressed.push(run(&mut e, &mut io, k));
        }
        assert!(pressed.iter().all(|&p| p == 0));
        io.data.insert(ADDRS.match_end_menu, 1);
        for k in 4..9 {
            pressed.push(run(&mut e, &mut io, k));
        }
        pressed.retain(|&p| p != 0);
        assert_eq!(pressed, [keys::Z]);
        // 会話が終わる。次のZの段階は押し始めるtickにもう一度条件を見て外れるので押さない。
        // その次のZの段階は会話が出ないので`limit`で飛ばす。最後の段階が`endmenu=1`で下を押す。
        io.safe.insert(GUI + GUI_TALK, u32::MAX);
        for k in 9..18 {
            pressed.push(run(&mut e, &mut io, k));
        }
        pressed.retain(|&p| p != 0);
        assert_eq!(
            pressed,
            [keys::Z, keys::DOWN],
            "会話の後は Z を押さず、下だけ"
        );
    }

    #[test]
    fn a_script_presses_down_only_when_the_end_menu_is_pressable() {
        let script = parse("scene=2 endmenu=1 wait=1 p1=DOWN\n").unwrap();
        let mut e = Engine::new(script);
        let mut io = FakeIo::new(2);
        io.safe.insert(ADDRS.gui_ptr, GUI);
        io.safe.insert(GUI + GUI_TALK, 0); // 会話が走っている
        io.data.insert(ADDRS.match_end_menu, 1);
        for k in 0..5 {
            let o = tick(&mut e, &mut io, &ADDRS, k);
            assert_eq!((o.record.unwrap().p1, o.stop), (0, false), "会話の間 k={k}");
        }
        io.safe.insert(GUI + GUI_TALK, u32::MAX); // 会話が終わった
        let o = tick(&mut e, &mut io, &ADDRS, 5); // wait=1: 満たしたtickがPRE
        assert_eq!(o.record.unwrap().p1, 0);
        let o = tick(&mut e, &mut io, &ADDRS, 6);
        assert_eq!(o.record.unwrap().p1, keys::DOWN);
    }

    #[test]
    fn tick_feeds_in_order_and_records_before_and_after() {
        let script = parse("scene=2 wait=1 p1=Z+LEFT p2=RIGHT hold=2\n").unwrap();
        let mut e = Engine::new(script);
        let mut io = FakeIo::new(2);
        let o = tick(&mut e, &mut io, &ADDRS, 100);
        assert_eq!((o.ret, o.shot, o.step, o.stop), (1, START | PRE, 0, false));
        let r = o.record.unwrap();
        assert_eq!((r.k, r.p1, r.p2, r.local), (100, 0, 0, 0x0024));
        io.log.clear();
        let o = tick(&mut e, &mut io, &ADDRS, 101);
        assert_eq!((o.ret, o.shot), (1, 0));
        assert_eq!(
            io.log,
            vec![
                "im0",
                "im1",
                "im2",
                "local",
                "feed 0 0x41",
                "feed 1 0x80",
                "feed 2 0xc1",
                "im0",
                "im1",
                "im2"
            ]
        );
        let r = o.record.unwrap();
        assert_eq!((r.p1, r.p2), (keys::Z | keys::LEFT, keys::RIGHT));
        assert_eq!(im_from_bytes(&r.before[2]).cur, 0);
        assert_eq!(im_from_bytes(&r.after[2]).cur, 0xC1);
        assert_eq!(im_from_bytes(&r.after[0]).pressed, keys::Z | keys::LEFT);
        let o = tick(&mut e, &mut io, &ADDRS, 102);
        assert_eq!((o.ret, o.shot), (1, POST));
        io.log.clear();
        let o = tick(&mut e, &mut io, &ADDRS, 103);
        assert_eq!((o.ret, o.shot, o.stop), (0, END, true));
        assert!(o.record.is_none());
        assert!(
            !io.log.iter().any(|l| l.starts_with("feed")),
            "{:?}",
            io.log
        );
        assert_eq!(o.status, Status::Done);
    }

    #[test]
    fn advance_then_commit_equals_tick_and_advance_alone_feeds_nothing() {
        let text = "scene=2 wait=1 p1=Z+LEFT p2=RIGHT+ESC hold=2\n";
        let (mut e1, mut io1) = (Engine::new(parse(text).unwrap()), FakeIo::new(2));
        let (mut e2, mut io2) = (Engine::new(parse(text).unwrap()), FakeIo::new(2));
        for k in 0..6 {
            let a = tick(&mut e1, &mut io1, &ADDRS, k);
            let n = io2.log.len();
            let s = advance(&mut e2, &mut io2, &ADDRS);
            assert!(
                !io2.log[n..]
                    .iter()
                    .any(|l| l.starts_with("feed") || l == "local"),
                "k={k}: advance が feed かローカル入力を呼んだ {:?}",
                &io2.log[n..]
            );
            let b = commit(&mut io2, &ADDRS, k, &s);
            assert_eq!(a, b, "k={k}");
            assert_eq!(io1.log, io2.log, "k={k}: 偽のゲームへの呼び出し");
            assert_eq!(s.word(), a.record.map(|r| (r.p1 | r.p2) & MATCH_SEND_MASK));
        }
        assert_eq!(e1.status(), e2.status());
        assert_eq!(e2.status(), Status::Done);
    }

    #[test]
    fn records_from_a_model_game_check_clean() {
        let script = parse("scene=2 wait=2 p1=RIGHT hold=30\nscene=2 wait=3 p2=ESC\n").unwrap();
        let mut e = Engine::new(script);
        let mut io = FakeIo::new(2);
        let mut c = FeedChecker::default();
        let mut k = 0;
        let mut repeat_seen = false;
        loop {
            let o = tick(&mut e, &mut io, &ADDRS, k);
            if o.stop {
                break;
            }
            let r = o.record.unwrap();
            repeat_seen |= im_from_bytes(&r.after[0]).repeat & keys::RIGHT != 0;
            assert_eq!(c.check(&r).im, [0; 3], "k={k}");
            k += 1;
        }
        assert!(repeat_seen, "標本にリピートの立つ件が無い");
        assert_eq!(c.records, k as u64);
        assert_eq!((c.cont_breaks, c.gaps), (0, 0));
        assert_eq!(c.cont_pairs, k as u64 - 1);
    }

    #[test]
    fn progress_states() {
        for s in [
            RunState::Idle,
            RunState::Running,
            RunState::Done,
            RunState::Aborted,
            RunState::Panicked,
        ] {
            assert_eq!(RunState::from_code(s.code()), s);
        }
        let running = Progress {
            state: RunState::Running,
            on: true,
            ..Default::default()
        };
        assert!(!running.finished());
        assert!(
            Progress {
                on: false,
                ..running
            }
            .finished()
        );
        assert!(
            Progress {
                state: RunState::Aborted,
                ..running
            }
            .finished()
        );
        assert_eq!(
            RunState::of(Status::Aborted { step: 1, line: 2 }),
            RunState::Aborted
        );
    }
}
