//! 対戦の後に接続が終わったときに「妖怪 対 妖怪」（Matchの画面のカーソル4）まで戻す。
//! ゲームのメモリには書かない。入力ワードを作り、ゲーム自身のメニューを操作して戻る。
//!
//! 流れ。`Flow::step`を入力の地点で1 tickに1回呼ぶ:
//! 1. 入力止め（`Stage::Hold`）: `HOLD_TICKS`の間は人の入力を捨てる。押しっぱなしのキーで何かを選ばせないため。試合の場面なら描画だけのフレームで画面も止める
//! 2. 試合の場面（`Stage::Play`）: 一時停止か終わりのメニューから人に抜けてもらう。どちらも出ていなければEscを押して一時停止を開く
//! 3. 作り直し待ち（`Stage::Settle`）: メニューの場面に移ったらMainMenuが作り直されるまで待つ（`SETTLE_TICKS`）
//! 4. メニューの場面（`Stage::Menu`）: 今の画面を毎tick読み、カーソルが4に着くまでキーを1つずつ押す
//!
//! 2で人が選べる項目。カーソルが別の項目にあればこのツールが動かす:
//! - 一時停止: 「タイトルへ戻る」と、その確認の「はい」「いいえ」。Esc（再開）とQ（確認なしでタイトルへ）は通さない
//! - 終わりのメニュー: 「リプレイを保存して終了」だけ
//!
//! 4の画面ごとの操作:
//! - タイトル: 「Match」にカーソルを合わせて決定する
//! - 難易度（7）・キャラ選択（8）・マップ（16）: キャンセルで1つ前の画面へ戻る
//! - Matchの画面（6）: カーソルを4へ動かす。決定は押さない。押すと「妖怪 対 妖怪」のメニューが開いてしまう
//! - 保存の画面（14・15）: 人に任せる
//!
//! 読んだ値が想定と違うときと、押しても画面が動かないときはやめる（`Finish::GaveUp`）。その後はゲーム自身の入力で操作できる。
#![forbid(unsafe_code)]

use crate::input_model::InputState;
use crate::input_model::keys::{DOWN, ESC, UP, X, Z};
use crate::menu_model::{DECIDE_BITS, SCREEN_CHARA, SCREEN_DIFFICULTY, SCREEN_MAP};
use crate::save_skip::{SCREEN_AFTER_MATCH, SCREEN_SAVE, SCREEN_TITLE};
use crate::ui_entry::{EntryView, MODE_ITEMS, SCREEN_MATCH_MODE, YOKAI_CURSOR, leaks};

/// 戻り始めてから人の入力を受け付けないtick数（1.5秒）。
pub const HOLD_TICKS: u32 = 90;
/// メニューの場面に移ってから画面を読み始めるまでのtick数。その間はキーも押さない。
/// - 移った最初のtickではMainMenuのポインタが解放済みの古いMainMenuを指すことがある
/// - 試合から戻ったMainMenuはキーを押さなくてもタイトル → 6 → 7 → 8と1〜2フレームで進む（`0x00429FE1`の`[M+0x1B23C]`）
pub const SETTLE_TICKS: u32 = 10;
/// Escを押しても一時停止が開かないときに諦めるまでのtick数（5秒）。
pub const OPEN_TICKS: u32 = 300;
/// 一時停止か終わりのメニューの状態が変わらないときに諦めるまでのtick数（2秒）。人が選ぶのを待つ間は数えない。
pub const STUCK_TICKS: u32 = 120;
/// メニューの場面で画面もカーソルも変わらないときと、メニューの場面に移らないときに諦めるまでのtick数（10秒）。
pub const MENU_STUCK_TICKS: u32 = 600;

/// 一時停止のメニューの状態（処理は`0x00434740`）。
/// オブジェクトの`+0x00`が状態、`+0x04`がフレームのカウンタ。カウンタは項目を作り終えたときと決定したときに0に戻る。上下では戻らない。
/// 状態ごとの分岐の表は`0x00434E08`（10件）。
pub mod pause {
    /// 項目を作る。次は`RESUME`（`0x00434878`）。
    pub const INIT: u32 = 0;
    /// カーソルが「再開」（`0x00434881`）。決定で`RESUMING`（`0x0043497F`）、上下で`TITLE`（`0x00434911`・`0x00434936`）。
    pub const RESUME: u32 = 1;
    /// カーソルが「タイトルへ戻る」（`0x0043499A`）。決定で`NO`（`0x00434ABD`）、上下で`RESUME`。
    pub const TITLE: u32 = 2;
    /// 再開が決まった。20フレーム後に一時停止を閉じる（`0x00434AD8`）。
    pub const RESUMING: u32 = 3;
    /// 確認の「はい」（`0x00434B54`）。決定で`LEAVING`（`0x00434C4E`）、上下で`NO`。
    pub const YES: u32 = 4;
    /// 確認の「いいえ」。確認が出たときのカーソルはここ（`0x00434C58`）。決定で`TITLE`へ戻る（`0x00434D62`）、上下で`YES`。
    pub const NO: u32 = 5;
    /// タイトルへ戻ることが決まった。20フレーム後に次の場面の要求1（メニュー）を書く（`0x00434D84`）。
    pub const LEAVING: u32 = 8;
    /// 状態の数。状態が10以上ならゲームは何もしない（`0x0043480B cmp $0x9` → `ja`）。
    pub const STATES: u32 = 10;
    /// Qのビット。どの状態でも確認なしで`LEAVING`に移る（`0x004347AD push $0x200`）。同じようにEscは`RESUMING`に移る（`0x0043474B push $0x8`）。
    pub const KEY_TO_TITLE: u16 = 0x0200;
}

/// マッチ終了時のメニューの状態（処理は`0x004355F0`）。
/// `+0x00`が状態、`+0x04`がフレームのカウンタ（0に戻るときは一時停止と同じ）。状態ごとの分岐の表は`0x00435A68`（7件）。
/// カーソルは一番上と一番下がつながっている。
pub mod end_menu {
    /// 項目を作る。次は`REMATCH`。
    pub const INIT: u32 = 0;
    /// カーソルが「再戦」（`0x00435670`）。上で`SAVE`（`0x00435715`）、下で`CHARA`（`0x0043573A`）。
    pub const REMATCH: u32 = 1;
    /// カーソルが「キャラを変更」（`0x004357B9`）。上で`REMATCH`、下で`SAVE`（`0x00435883`）。
    pub const CHARA: u32 = 2;
    /// カーソルが「リプレイを保存して終了」（`0x004358D8`）。決定で状態6になり、20フレーム後に次の場面の要求6を書く（`0x00435A40`）。
    pub const SAVE: u32 = 3;
    /// 状態の数。4・5・6は決定した後の20フレーム（順に再戦・キャラを変更・保存して終了）。状態が7以上ならゲームは何もしない（`0x0043561F cmp $0x6` → `ja`）。
    pub const STATES: u32 = 7;
}

/// 決定した後にメニューが閉じて次へ進むまでのフレーム数。
/// 一時停止の状態3・8（`0x00434ACC`・`0x00434D74`・`0x00434D9A`）と終わりのメニューの状態4・5・6（`0x004359F8`・`0x00435A14`・`0x00435A30`）が`cmpl $0x14,0x4(%esi)`で見る。
/// 入力の地点で読んだカウンタがこの値以上なら一時停止はそのtickのうちに閉じ、試合も同じtickから進む（メニューの更新は優先度1、試合を進めるGameManagerは優先度2）。
pub const CLOSE_FRAMES: u32 = 20;

/// ゲームがキーを読むのはフレームのカウンタがこの値以上のときだけ（`0x004348E3`・`0x004356EE`の`cmpl $0x4,0x4(%esi)`）。メニューや確認が出た直後の押下は効かない。
pub const MENU_READ_FRAMES: u32 = 4;
/// タイトルの項目の数（`0x0042A0C4 push $8`）。
/// Extraが未解放だとカーソルは項目1を飛ばす（`0x0042A0D1`）。動かす回数は決めず、カーソルを毎tick読みながら押す。
pub const TITLE_ITEMS: i32 = 8;
/// タイトルの「Match」の項目。決定の表`0x0042A43B`の3件目。画面6へ移る（`0x0042A23C`のset_screen(6)）。
pub const TITLE_MATCH_ITEM: i32 = 2;

/// 戻り始めた理由。左上に出す文を選ぶのに使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// 相手が抜けた（切断の知らせ（BYE）が届いた）。
    PeerLeft,
    /// 相手の応答が途絶えた、または手順の食い違いで閉じた。
    Lost,
    /// 相手を待っている間に自分が切断した。
    SelfCut,
}

/// 一時停止か終わりのメニューの状態（`state`）とフレームのカウンタ（`frames`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuState {
    pub state: u32,
    pub frames: u32,
}

/// 試合の場面で読む値。メニューの状態は読めなければ`None`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayView {
    /// 読み込み中かどうか（`0x4A7EB4`）。
    pub loading: bool,
    /// 一時停止中かどうか（`0x4A7ECC`の1バイトが0以外）。
    pub paused: bool,
    /// 終わりのメニューが出ているかどうか（`0x4A7ECE`が0以外）。
    pub end_menu: bool,
    pub pause: Option<MenuState>,
    pub end: Option<MenuState>,
}

/// メニューの場面で読むMainMenu（`M`）の値。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Screen {
    /// 画面の番号。
    pub id: u32,
    /// 画面の中の段階（`[M+0x28]`）。1のときだけゲームがキーを読む。
    pub sub: u32,
    /// 画面の切り替え中かどうか（`[M+0x1B238]`）。0以外の間は画面の処理が走らない。
    pub trans: u32,
    pub cursor: i32,
    /// キャラ選択で決定済みかどうか（1P・2P。0 = 選択中、1 = 決定済み）。決定済みならキャンセル1回目で決定が取り消される。画面が動いたかどうかを見るのにも使う。
    pub decided: [u32; 2],
}

/// 1 tick分の材料。場面の番号は呼び手が読み、ここには結果だけを渡す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    /// 試合の場面かどうか。別の場面への切替が決まっていればfalse。
    pub in_match: bool,
    /// メニューの場面かどうか。別の場面への切替が決まっていればfalse。
    pub in_menu: bool,
    /// 試合の場面で「リプレイを保存して終了」への切替が決まっているかどうか。
    pub save_quit: bool,
    pub play: Option<PlayView>,
    pub menu: Option<Screen>,
}

/// 必要なtickにだけ読む値。人の入力は1 tickに1回しか読めないので材料としては渡さない。
pub trait Reads {
    /// 人の入力ワード（`InputManager[2]`に入るキーボードと両方のパッドの合成）。1 tickに1回まで。
    fn raw(&mut self) -> u16;
    /// `InputManager[index]`の今の状態。
    fn im(&mut self, index: usize) -> InputState;
}

/// このtickに呼び手がすること。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Out {
    /// 描画だけのフレームにする。ゲームの更新は走らせない。
    Freeze,
    /// この3つのワードを`InputManager`の0・1・2へ渡す（0 = 1P、1 = 2P、2 = 合成）。
    Feed([u16; 3]),
    /// 何もしない。人の入力がそのままゲームに入る。
    Pass,
}

/// やめた理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GiveUp {
    /// メニューの状態かMainMenuを読めない、またはカーソルが範囲の外。
    Unreadable,
    /// 一時停止の状態が範囲の外。
    PauseState(u32),
    /// 終わりのメニューの状態が範囲の外。
    EndState(u32),
    /// キーを押しても状態が動かない。
    Stuck,
    /// Escを押しても一時停止が開かない。
    NoPause,
    /// メニューの場面に移らない。
    NoMenu,
    /// 通るはずのない画面（Storyのメニューなど）にいる。
    Elsewhere(u32),
}

// 理由を1つのu32にした値の形。上位8 bit = 理由の種類（1〜7。0 = 理由なし）、下位24 bit = 状態か画面の番号。
const WHY_SHIFT: u32 = 24;
const WHY_ARG_MASK: u32 = (1 << WHY_SHIFT) - 1;

impl GiveUp {
    /// アトミック変数に入れる形にする。ゲームのスレッドでは文字列を作れないので番号で残し、ログを書く側が`describe`で文にする。
    pub fn encode(self) -> u32 {
        let (kind, arg) = match self {
            GiveUp::Unreadable => (1, 0),
            GiveUp::PauseState(s) => (2, s),
            GiveUp::EndState(s) => (3, s),
            GiveUp::Stuck => (4, 0),
            GiveUp::NoPause => (5, 0),
            GiveUp::NoMenu => (6, 0),
            GiveUp::Elsewhere(id) => (7, id),
        };
        (kind << WHY_SHIFT) | (arg & WHY_ARG_MASK)
    }

    /// `encode`の値をログの文にする。知らない種類なら値をそのまま書く。
    pub fn describe(code: u32) -> String {
        let arg = code & WHY_ARG_MASK;
        match code >> WHY_SHIFT {
            0 => "なし".to_string(),
            1 => {
                "マッチの場面のメニューの状態か MainMenu が読めない、カーソルが範囲の外".to_string()
            }
            2 => format!("一時停止のメニューの状態 {arg} が想定の外"),
            3 => format!("終わりのメニューの状態 {arg} が想定の外"),
            4 => "押しても状態が動かない".to_string(),
            5 => "一時停止が開かない".to_string(),
            6 => "メニューの場面に着かない".to_string(),
            7 => format!("戻り道に無い画面 {arg}"),
            _ => format!("不明な理由の印 0x{code:08X}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    /// 「妖怪 対 妖怪」にカーソルが着いた。
    Arrived,
    GaveUp(GiveUp),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    pub out: Out,
    /// 「リプレイを保存して終了」で試合の場面を出るところかどうか。1回だけtrueになる。呼び手はこのときゲームの保存の画面を飛ばす準備をする（`save_skip`）。
    pub save_quit: bool,
    /// 終わったときの結果。`Some`を返したら次からは呼ばない。
    pub finish: Option<Finish>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Hold,
    Play,
    Settle,
    Menu,
    Done,
}

const ZERO: [u16; 3] = [0; 3];
/// 動かない時間を数えないときの目印（人が選ぶのを待つ間）。
const MARK_NONE: u64 = u64::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flow {
    stage: Stage,
    /// 今の段階に入ってからのtick数（`Hold`と`Settle`で使う）。
    ticks: u32,
    /// 同じ目印のまま続いたtick数。目印はメニューの状態や画面・カーソルをまとめた値で、変われば「動いた」とみなす（`stuck_on`）。
    stuck: u32,
    mark: u64,
    /// 前のtickの人の入力ワード。押した瞬間を取り出すのに使う。
    prev_raw: u16,
    save_quit_seen: bool,
}

impl Default for Flow {
    fn default() -> Self {
        Flow::new()
    }
}

/// 試合の場面用。一時停止と終わりのメニューは`[2]`だけを読む。選手の入力の`[0]`と`[1]`には何も入れない。
fn only2(w: u16) -> Out {
    Out::Feed([0, 0, w])
}

/// メニューの場面用。キャラ選択のキャンセルは`[0]`（1P）、ほかの画面は`[2]`を読むので両方に入れる。
fn both(w: u16) -> Out {
    Out::Feed([w, 0, w])
}

impl Flow {
    pub fn new() -> Flow {
        Flow {
            stage: Stage::Hold,
            ticks: 0,
            stuck: 0,
            mark: MARK_NONE,
            prev_raw: 0,
            save_quit_seen: false,
        }
    }

    pub fn is_done(&self) -> bool {
        self.stage == Stage::Done
    }

    pub fn step(&mut self, f: &Facts, r: &mut dyn Reads) -> Step {
        match self.stage {
            Stage::Hold => self.hold(f, r),
            Stage::Play => self.play(f, r),
            Stage::Settle => self.settle(f),
            Stage::Menu => self.menu(f, r),
            Stage::Done => Self::out(Out::Pass),
        }
    }

    fn out(out: Out) -> Step {
        Step {
            out,
            save_quit: false,
            finish: None,
        }
    }

    fn enter(&mut self, s: Stage) {
        self.stage = s;
        self.ticks = 0;
        self.unmark();
    }

    fn unmark(&mut self) {
        self.mark = MARK_NONE;
        self.stuck = 0;
    }

    /// 状態が動かずに`limit` tickを超えたかどうか。`mark`は今の状態をまとめた目印。
    /// 目印のbit40以上は待っている場所（1 = 一時停止が開くまで、2 = 一時停止、3 = 終わりのメニュー、4 = メニューの場面に移るまで、5 = MainMenuが読めるまで、6 = メニューの画面）。
    fn stuck_on(&mut self, mark: u64, limit: u32) -> bool {
        if mark != self.mark {
            self.mark = mark;
            self.stuck = 0;
        } else {
            self.stuck = self.stuck.saturating_add(1);
        }
        self.stuck > limit
    }

    fn give_up(&mut self, why: GiveUp) -> Step {
        self.stage = Stage::Done;
        Step {
            out: Out::Pass,
            save_quit: false,
            finish: Some(Finish::GaveUp(why)),
        }
    }

    /// `want`を「押した瞬間」としてゲームに読ませる。前のtickから押していればいったん離すために0を返す。
    fn press(want: u16, r: &mut dyn Reads, ims: &[usize]) -> u16 {
        if ims.iter().any(|&i| r.im(i).cur & want != 0) {
            0
        } else {
            want
        }
    }

    /// 人が今のtickで押したキーだけを返す。押しっぱなしのキーは返さない。
    fn fresh(&mut self, r: &mut dyn Reads) -> u16 {
        let raw = r.raw();
        let e = raw & !self.prev_raw;
        self.prev_raw = raw;
        e
    }

    fn hold(&mut self, f: &Facts, r: &mut dyn Reads) -> Step {
        let _ = self.fresh(r);
        self.ticks = self.ticks.saturating_add(1);
        let freeze = f.in_match && f.play.is_some_and(|p| !p.loading);
        if self.ticks >= HOLD_TICKS {
            self.enter(if f.in_match {
                Stage::Play
            } else {
                Stage::Settle
            });
        }
        Self::out(if freeze { Out::Freeze } else { Out::Feed(ZERO) })
    }

    fn play(&mut self, f: &Facts, r: &mut dyn Reads) -> Step {
        if !f.in_match {
            let mut s = Self::out(Out::Feed(ZERO));
            if f.save_quit && !self.save_quit_seen {
                self.save_quit_seen = true;
                s.save_quit = true;
            }
            if f.in_menu {
                self.enter(Stage::Settle);
            }
            return s;
        }
        let fresh = self.fresh(r);
        let Some(p) = f.play else {
            return self.give_up(GiveUp::Unreadable);
        };
        if p.loading {
            self.unmark();
            return Self::out(Out::Feed(ZERO));
        }
        if p.end_menu {
            return self.end_lock(p.end, fresh, r);
        }
        if p.paused {
            return self.pause_lock(p.pause, fresh, r);
        }
        // 会話の間は一時停止が開かないかもしれない（未確認）。人が会話を進められるように決定だけを通し、決定が押される間は諦めない。
        let decide = fresh & DECIDE_BITS;
        if decide != 0 {
            self.unmark();
        } else if self.stuck_on(1 << 40, OPEN_TICKS) {
            return self.give_up(GiveUp::NoPause);
        }
        Self::out(only2(Self::press(ESC, r, &[2]) | decide))
    }

    fn pause_lock(&mut self, m: Option<MenuState>, fresh: u16, r: &mut dyn Reads) -> Step {
        use pause::*;
        let Some(m) = m else {
            return self.give_up(GiveUp::Unreadable);
        };
        let word = match m.state {
            TITLE => {
                self.unmark();
                fresh & DECIDE_BITS
            }
            YES | NO => {
                self.unmark();
                // 決定と上下が同時なら決定だけを通す。
                // ゲームは上下を先に処理する（`0x00434C3D`）。「はい」で同時に押すと「いいえ」に動いてから決定され、試合のやり直しになる（状態9 → 次の場面の要求10・11）。
                if fresh & DECIDE_BITS != 0 {
                    fresh & DECIDE_BITS
                } else {
                    fresh & (UP | DOWN)
                }
            }
            // 項目を作っている途中・カーソルが「再開」・閉じる途中。人の入力は通さない。
            s if s < STATES => {
                if self.stuck_on((2 << 40) | u64::from(s), STUCK_TICKS) {
                    return self.give_up(GiveUp::Stuck);
                }
                if s == RESUME && m.frames >= MENU_READ_FRAMES {
                    Self::press(DOWN, r, &[2])
                } else {
                    0
                }
            }
            s => return self.give_up(GiveUp::PauseState(s)),
        };
        Self::out(only2(word))
    }

    fn end_lock(&mut self, m: Option<MenuState>, fresh: u16, r: &mut dyn Reads) -> Step {
        use end_menu::*;
        let Some(m) = m else {
            return self.give_up(GiveUp::Unreadable);
        };
        let word = match m.state {
            SAVE => {
                self.unmark();
                fresh & DECIDE_BITS
            }
            s if s < STATES => {
                if self.stuck_on((3 << 40) | u64::from(s), STUCK_TICKS) {
                    return self.give_up(GiveUp::Stuck);
                }
                match s {
                    REMATCH if m.frames >= MENU_READ_FRAMES => Self::press(UP, r, &[2]),
                    CHARA if m.frames >= MENU_READ_FRAMES => Self::press(DOWN, r, &[2]),
                    _ => 0,
                }
            }
            s => return self.give_up(GiveUp::EndState(s)),
        };
        Self::out(only2(word))
    }

    fn settle(&mut self, f: &Facts) -> Step {
        if f.in_match {
            self.enter(Stage::Play);
            return Self::out(Out::Feed(ZERO));
        }
        if self.stuck_on(4 << 40, MENU_STUCK_TICKS) {
            return self.give_up(GiveUp::NoMenu);
        }
        self.ticks = if f.in_menu {
            self.ticks.saturating_add(1)
        } else {
            0
        };
        if self.ticks >= SETTLE_TICKS {
            self.enter(Stage::Menu);
        }
        Self::out(Out::Feed(ZERO))
    }

    fn menu(&mut self, f: &Facts, r: &mut dyn Reads) -> Step {
        if !f.in_menu {
            self.enter(if f.in_match {
                Stage::Play
            } else {
                Stage::Settle
            });
            return Self::out(Out::Feed(ZERO));
        }
        let Some(s) = f.menu else {
            if self.stuck_on(5 << 40, MENU_STUCK_TICKS) {
                return self.give_up(GiveUp::Unreadable);
            }
            return Self::out(Out::Feed(ZERO));
        };
        if s.id == SCREEN_AFTER_MATCH || s.id == SCREEN_SAVE {
            // ここに来るのは保存の画面を飛ばせなかったとき。人が保存するかどうかを選ぶまでいつまでも待つ。
            self.unmark();
            return Self::out(Out::Pass);
        }
        let mark = (6 << 40)
            | (u64::from(s.id & 0xFF) << 32)
            | (u64::from(s.cursor as u32 & 0xFFFF) << 16)
            | u64::from(s.decided[0] & 0xFF) << 8
            | u64::from(s.decided[1] & 0xFF);
        if self.stuck_on(mark, MENU_STUCK_TICKS) {
            return self.give_up(GiveUp::Stuck);
        }
        let accepting = s.sub == 1 && s.trans == 0;
        match s.id {
            SCREEN_TITLE => {
                if !(0..TITLE_ITEMS).contains(&s.cursor) {
                    return self.give_up(GiveUp::Unreadable);
                }
                if !accepting {
                    return Self::out(Out::Feed(ZERO));
                }
                let want = match s.cursor.cmp(&TITLE_MATCH_ITEM) {
                    core::cmp::Ordering::Equal => Z,
                    core::cmp::Ordering::Less => DOWN,
                    core::cmp::Ordering::Greater => UP,
                };
                Self::out(both(Self::press(want, r, &[2])))
            }
            SCREEN_MATCH_MODE => self.mode(s, accepting, r),
            id if id == u32::from(SCREEN_DIFFICULTY)
                || id == u32::from(SCREEN_CHARA)
                || id == u32::from(SCREEN_MAP) =>
            {
                if !accepting {
                    return Self::out(Out::Feed(ZERO));
                }
                Self::out(both(Self::press(X, r, &[0, 2])))
            }
            id => self.give_up(GiveUp::Elsewhere(id)),
        }
    }

    /// 画面6: カーソルを近い向きに1つずつ動かして4に合わせる。
    fn mode(&mut self, s: Screen, accepting: bool, r: &mut dyn Reads) -> Step {
        if !(0..MODE_ITEMS).contains(&s.cursor) {
            return self.give_up(GiveUp::Unreadable);
        }
        if !accepting {
            return Self::out(Out::Feed(ZERO));
        }
        if s.cursor == YOKAI_CURSOR {
            // 決定を押したままゲームに返すと、次のtickに「妖怪 対 妖怪」のメニューが開く。離すまで待つ。
            if r.raw() & DECIDE_BITS != 0 {
                self.unmark();
                return Self::out(Out::Feed(ZERO));
            }
            self.stage = Stage::Done;
            return Step {
                out: Out::Feed(ZERO),
                save_quit: false,
                finish: Some(Finish::Arrived),
            };
        }
        let up = (s.cursor - YOKAI_CURSOR).rem_euclid(MODE_ITEMS);
        let down = (YOKAI_CURSOR - s.cursor).rem_euclid(MODE_ITEMS);
        let want = if up <= down { UP } else { DOWN };
        let w = Self::press(want, r, &[2]);
        let ev = EntryView {
            screen: SCREEN_MATCH_MODE,
            sub: s.sub,
            trans: s.trans,
            cursor: s.cursor as u32,
        };
        // 決定は押していないので起きないはず。「妖怪 対 妖怪」の決定がゲームに1回でも届くと取り返せないので念のため調べる。
        if leaks(&ev, &r.im(2), w) {
            return Self::out(Out::Feed(ZERO));
        }
        Self::out(both(w))
    }
}

#[cfg(test)]
mod tests;
