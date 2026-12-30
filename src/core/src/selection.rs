//! マッチの前の選択画面（難易度・キャラ・マップ）を2台で同じように進める。
//! 使うメッセージはMENU・STEP_REQ・STEP・SELECT（バイト列の形は`wire.rs`）。ここで決めるのは、いつ何をゲームへ入力して何を送るか。
//!
//! 決定とキャンセルで画面が移るとゲームの中では戻せないので入力する順番はホストだけが決める。`step`は決まった押下の通し番号。
//! - ホストの押下: すぐ自分のゲームへ入力し、STEPで送る
//! - ゲストの押下: STEP_REQで要求する。ホストが受け入れてSTEPを送ってきたら入力する
//! - `step`が合わないメッセージは捨てる。遅れて届いたコピーを別の押下と取り違えない
//!
//! 両者が対等に要求と了承をやり取りする形にはしない。断られた要求のコピーが遅れて了承され、両者が同じ`step`に別の押下を入力してしまう。
//! STEPでは決定とキャンセルのほかにカーソルの合わせ（`StepKind::Align`）と同期方式の切り替え（`StepKind::Format`）も送る。
//!
//! DLLが1フレームごとにすること:
//! 1. 届いたメッセージを`on_*`へ渡す
//! 2. `local_frame`を呼び、返った`remote`と`apply`をゲームへ入力する
//! 3. 選択を出る押下なら`leave`を呼ぶ
//! 4. `build_menu`と`poll_send`が返すものを送る
//!
//! 3は4より先に呼ぶ。出た後に送ったMENUが遅れて次の選択に届くと相手が来ていないのに「来た」になり、ホストの押下が相手のいない画面へ入る。
//!
//! ゲームのスレッドで呼ぶのでヒープもパニックしうる添字も使わない。リングバッファの添字はいつも`% 32`、数の足し算は飽和させる。

use crate::handshake::due;
use crate::menu_model::{KEY_CTRL, Model, Outcome, uses_align};
use crate::wire::{CURSOR_NONE, MAX_WORDS, Menu, Message, Select, Step, StepKind};

/// STEP・STEP_REQ・SELECTを送り直す間隔（ms）。INPUTの待ち中の再送と同じ値だが、別の理由で決めた値なので定数を分ける。
pub const RESEND_MS: u32 = 4;

/// MENUの入力ワードのリングバッファの長さ。送る側は相手に届いていないワードを新しい方から32ワードまで送り、受ける側もそれ以上は溜めない。
/// 古いワードを捨ててよいのはカーソルの表示にだけ効くため。
const RING: u32 = MAX_WORDS as u32;

/// 役割（接続の手順で決まる）。lockstepと同じ型。
pub use crate::lockstep::Role;

/// STEPで送る押下。`step`は`Selection`が付ける。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Press {
    pub kind: StepKind,
    /// 難易度・マップの画面ではカーソルの値。キャラ選択では押したサイドとShift。`Selection`は中身を見ない。
    pub value: u8,
    /// 押した画面の番号。
    pub screen: u8,
}

impl Press {
    fn at(self, step: u16) -> Step {
        Step {
            step,
            kind: self.kind,
            value: self.value,
            screen: self.screen,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameOut {
    /// 相手の入力ワード。届いた順に1フレームに1ワード渡す。次がなければ直前のワードを続ける。画面が移るstepの直後は0。
    pub remote: u16,
    /// このフレームでゲームへ入力する押下。`value`へカーソルを合わせてから入力する。
    /// `step`はログ用の通し番号。ゲームへは入力しない。
    pub apply: Option<Step>,
}

/// `poll_send`が返す今送るもの。ホストは最後のSTEPとSELECTを同時に送り直すことがある。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Outbox {
    pub step: Option<Message>,
    pub select: Option<Message>,
}

/// 両者のSELECTの値が食い違ったかどうか。食い違えばログに残してホストの値を使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mismatch {
    pub map: bool,
    pub difficulty: bool,
    /// オプションのうち意味の分からないフィールドのダイジェスト。違ってもログに残すだけ。
    pub option_digest: bool,
}

/// 両者のSELECTが揃ったときの値。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Agreed {
    /// 相手のSELECTそのまま。相手のサイドのキャラ・色・初期ライフ・チャージ型はこれを使う。
    pub peer: Select,
    /// マップと難易度。ホストの値を使う（食い違いは`mismatch`）。
    pub map: u8,
    pub difficulty: u8,
    /// 下の4つはホストだけが決める値。
    pub cpu_1p: u8,
    pub cpu_2p: u8,
    pub background: u8,
    pub rng_seed: u16,
    pub mismatch: Mismatch,
}

/// キャラ選択での相手のカーソル。相手のMENUの末尾に載っている位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCursor {
    /// MENUを送ったときの相手の画面の番号。
    pub screen: u8,
    /// カーソルの位置（0〜15）。
    pub cursor: u8,
    /// 同じ画面で前に受けた位置から動いたかどうか。DLLはtrueならカーソルの音を鳴らす。
    /// その間に「ランダム」（Ctrl）が押されていればfalse。`take_peer_cursor`で取るとfalseに戻る。
    pub moved: bool,
}

/// 捨てたメッセージと押下の数（ログ用）。増え続けるなら相手か経路がおかしい。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters {
    /// 入力も要求もしなかった自分の押下。相手が来ていない / 前のSTEPが届いていない / 要求をもう出している / 選択の外。
    pub press_dropped: u32,
    /// ホストが捨てたSTEP_REQ。stepが違う / 選択の外 / 同じフレームのホストの押下を優先した / 相手が来ていない。
    pub req_dropped: u32,
    /// ゲストが捨てたSTEP。古いstepの重複 / 選択の外。
    pub step_dropped: u32,
    /// 捨てたMENU。自分とstepが違う / 選択の外。
    pub menu_dropped: u32,
    /// 捨てたSELECT。`match_no`が違う / 2通目以降。
    pub select_dropped: u32,
    /// 手順どおりなら来ないもの。ゲストのstepがホストより先 / 新しすぎるSTEP / 役割が逆のメッセージ。
    pub impossible: u32,
}

/// 選択画面のステートマシン。接続ごとに1つ作る。
/// 選択に入るたびに`enter()`を呼び、出るたびに`leave()`を呼ぶ。入り直しても`step`と入力ワードの番号は0に戻さない。
#[derive(Debug, Clone)]
pub struct Selection {
    role: Role,
    active: bool,
    /// 相手が来たかどうか。この選択に入ってから自分と同じstepの相手のMENUが届いたらtrue。
    present: bool,
    /// 次に決まる押下の番号。入力し終えた押下の数と同じ。
    step: u16,
    /// カーソルの合わせ（`StepKind::Align`）を最後に済ませた画面。今の画面と同じならその画面の合わせは済んでいる。`enter`で消す。
    aligned: Option<u8>,
    /// 選択に入ってから相手のMENU（同じstep）をまだ1通も受けていないかどうか。最初のMENUに溜まっている古い入力ワードは使わない。
    fresh: bool,

    // ---- ホストだけが使う ----
    /// ゲストが今いるstep。ゲストのMENU・STEP_REQのstepの最大で、SELECTでも進む。
    /// `guest_step >= step`なら前のSTEPがゲストに届いている。
    guest_step: u16,
    /// 受け付けたゲストの要求。自分と同じstepのものだけ。次の`local_frame`で入力するか捨てるか持ち越す。
    held_req: Option<Press>,
    /// 最後に決めたSTEP。`guest_step`がこれを越えるまで送り直す。
    last_step: Option<Step>,
    last_step_sent: Option<u32>,

    // ---- ゲストだけが使う ----
    /// 出している要求。1つだけ持つ。stepはいつも`self.step`で、stepが進んだら捨てる。
    pending: Option<Press>,
    pending_sent: Option<u32>,
    /// 届いたSTEPのうち次に入力するもの（`step == self.step`のものだけ）。
    ready: Option<Step>,

    // ---- MENUの入力ワード（番号はstepごとに0から） ----
    tx_ring: [u16; MAX_WORDS],
    tx_next: u32,
    /// 相手のack。相手が次に要る自分の入力ワードの番号。
    tx_acked: u32,
    /// 今のstepの相手の入力ワード。`rx.end`を相手へのackとして送る。
    rx: RxWords,
    /// 1つ前のstepの相手の入力ワードの残り。同じ画面に残るstep（キャラ選択で片方だけが決定したときなど）の後だけ使い、`rx`より先に渡す。
    /// 残りを捨てると相手が押し続けている方向が一瞬離れたように見えてカーソルが余分に動く。
    prev_rx: RxWords,
    /// `prev_rx`のstep。`None`なら`prev_rx`を使わない。
    /// `None`にするのは、新しいstepの入力ワードを渡し始めたとき・画面が移るstepを入力したとき・選択に入り直したとき。
    prev_step: Option<u16>,
    /// 直前にゲームへ渡した相手の入力ワード。次のワードがないフレームではこれを続ける。
    rx_last: u16,
    /// この選択で入力したSTEPから追う今の画面。同じ画面に残るstepかどうかの判定に使う。
    screens: Screens,

    // ---- サイドの位置（MENUの末尾） ----
    /// MENUに載せる自分の画面と、自分のサイドのキャラのカーソル（0〜15か`CURSOR_NONE`）。
    own_screen: u8,
    own_cursor: u8,
    peer_cursor: Option<PeerCursor>,
    /// `peer_cursor`を載せてきたMENUの入力ワードの終わりの番号（今のstep）。これより古いMENUの位置は使わない。
    peer_cursor_end: u32,
    /// 今のstepで受けた相手の入力ワードのうち、Ctrlが立っていた最後の番号。
    peer_ctrl_at: Option<u32>,

    // ---- SELECT ----
    /// この接続で何戦目か（0から）。SELECTを決めた選択の次の`enter`で1進む。
    match_no: u16,
    own_select: Option<Select>,
    /// 自分のSELECTを決めたときのstep。ホストはゲストのSELECTが届いたらゲストがここまで入力し終えたとみなす。
    own_select_step: u16,
    peer_select: Option<Select>,
    /// 相手の最初のINPUTが届いたかどうか。trueならSELECTの送り直しをやめる。
    peer_input_seen: bool,
    select_sent: Option<u32>,

    counters: Counters,
}

/// 1つのstepの間に受けた相手の入力ワード。番号はstepごとに0から。
#[derive(Debug, Clone, Copy)]
struct RxWords {
    ring: [u16; MAX_WORDS],
    /// 次にゲームへ渡すワードの番号。
    play: u32,
    /// 受け取ったワードの終わりの番号。`play..end`は全部リングバッファにある（いつも`play <= end`）。
    end: u32,
}

impl RxWords {
    const EMPTY: Self = Self {
        ring: [0; MAX_WORDS],
        play: 0,
        end: 0,
    };

    fn len(&self) -> u32 {
        self.end - self.play
    }

    fn front(&self) -> Option<u16> {
        (self.play < self.end).then(|| self.ring[slot(self.play)])
    }

    fn pop(&mut self) -> Option<u16> {
        let w = self.front()?;
        self.play += 1;
        Some(w)
    }

    /// MENUの入力ワード（番号`base`から）のうち、まだ受けていないものを番号の順に足す。
    /// 戻り値: 受けたかどうか。番号がu32を越えるMENUは手順どおりなら来ないので何もせずfalseを返す。
    fn receive(&mut self, base: u32, words: &[u16]) -> bool {
        // 下の`base + i`が桁あふれしないことの検証も兼ねる。
        let fits = u32::try_from(words.len())
            .ok()
            .and_then(|n| base.checked_add(n))
            .is_some();
        if !fits {
            return false;
        }
        if base > self.end {
            // 番号が飛んだ。送る側が32ワードを越えた古い分を捨てたので飛んだ先から続ける。
            self.play = base;
            self.end = base;
        }
        for (i, &w) in words.iter().enumerate() {
            let n = base + i as u32;
            if n == self.end {
                self.ring[slot(n)] = w;
                self.end += 1;
            }
        }
        if self.len() > RING {
            // 32ワードより溜まったので古い方を捨てる。片道の遅れが揺れて一度に届くとこうなる。
            self.play = self.end - RING;
        }
        true
    }
}

/// この選択で入力したSTEPから追う画面（`menu_model::Model`）。両者が同じ順に入力するので両者のモデルは同じになる。
#[derive(Debug, Clone, Copy)]
enum Screens {
    /// まだSTEPを入力していない。最初のSTEPの画面から両サイドとも未決定のモデルを作る。
    Unseen,
    Known(Model),
    /// 入力したSTEPがモデルと食い違った。この選択の間はどのstepも画面が移るものとして扱う。
    Lost,
}

fn slot(n: u32) -> usize {
    (n % RING) as usize
}

impl Selection {
    pub fn new(role: Role) -> Self {
        Self {
            role,
            active: false,
            present: false,
            step: 0,
            aligned: None,
            fresh: false,
            guest_step: 0,
            held_req: None,
            last_step: None,
            last_step_sent: None,
            pending: None,
            pending_sent: None,
            ready: None,
            tx_ring: [0; MAX_WORDS],
            tx_next: 0,
            tx_acked: 0,
            rx: RxWords::EMPTY,
            prev_rx: RxWords::EMPTY,
            prev_step: None,
            rx_last: 0,
            screens: Screens::Unseen,
            own_screen: 0,
            own_cursor: CURSOR_NONE,
            peer_cursor: None,
            peer_cursor_end: 0,
            peer_ctrl_at: None,
            match_no: 0,
            own_select: None,
            own_select_step: 0,
            peer_select: None,
            peer_input_seen: false,
            select_sent: None,
            counters: Counters::default(),
        }
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn step(&self) -> u16 {
        self.step
    }

    pub fn peer_present(&self) -> bool {
        self.present
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// ゲストが出している要求。ホストはいつも`None`。
    pub fn pending_press(&self) -> Option<Press> {
        self.pending
    }

    pub fn match_no(&self) -> u16 {
        self.match_no
    }

    pub fn counters(&self) -> Counters {
        self.counters
    }

    /// 選択に入る（最初は難易度の画面、2戦目からはキャラ選択）。
    /// 「相手が来た」を取り消し、溜まっている相手の入力ワードを捨てる。ホストの最後のSTEPの送り直しは止めない。
    /// ワードの番号は戻さない。片方だけが戻すと番号を続けて数えている側と食い違って古いワードとして捨てられ続ける。
    pub fn enter(&mut self) {
        if self.own_select.is_some() {
            // 前の選択でSELECTを決めた = マッチを1つ始めた。両者の`match_no`は同じ所で進む。
            self.match_no = self.match_no.wrapping_add(1);
            self.own_select = None;
            self.peer_select = None;
            self.peer_input_seen = false;
            self.select_sent = None;
        }
        self.active = true;
        self.present = false;
        self.aligned = None;
        self.fresh = true;
        self.held_req = None;
        self.pending = None;
        self.pending_sent = None;
        self.ready = None;
        self.rx.play = self.rx.end;
        self.prev_step = None;
        self.rx_last = 0;
        self.screens = Screens::Unseen;
        self.forget_peer_cursor();
    }

    /// 今の画面`screen`のカーソルの合わせが済んだかどうか。falseの間ゲストは動かない。合わせを使わないキャラ選択ではいつもtrue。
    pub fn is_aligned(&self, screen: u8) -> bool {
        !uses_align(screen) || self.aligned == Some(screen)
    }

    /// ホストが今の画面`screen`のカーソルの合わせを出してよいかどうか。
    /// 相手が来ていて、前のSTEPが届いていて、この画面の合わせがまだのときだけtrue。ゲストと合わせを使わない画面ではいつもfalse。
    /// ゲームが押下を読む状態かどうかと、自分の入力ワードに方向が立っていないかどうかはDLLが見る。
    pub fn align_due(&self, screen: u8) -> bool {
        self.role == Role::Host
            && uses_align(screen)
            && self.active
            && self.present
            && self.guest_step >= self.step
            && self.step < u16::MAX
            && self.aligned != Some(screen)
    }

    /// 選択を出る。自分の押下・ゲストの要求・STEPを受け付けなくなる。
    ///
    /// ホストの最後のSTEPとSELECTは送り直し続ける。
    /// 難易度の画面でキャンセルしたSTEPが届かないまま送り直しをやめるとゲストだけが選択の画面に残って戻れない。
    /// STEPはゲストのstepがそれを越えたら止まり、SELECTは相手の最初のINPUTで止まる。
    pub fn leave(&mut self) {
        self.active = false;
        self.present = false;
        self.held_req = None;
        self.pending = None;
        self.pending_sent = None;
        self.ready = None;
        self.forget_peer_cursor();
    }

    /// 次のMENUに載せる自分の画面とカーソルの位置を設定する。キャラ選択の外では`CURSOR_NONE`を渡す。
    /// 0〜15の外は`CURSOR_NONE`にする。そのまま送ると相手の`decode`がMENUを丸ごと捨てる。
    pub fn set_own_cursor(&mut self, screen: u8, cursor: u8) {
        self.own_screen = screen;
        self.own_cursor = if cursor <= 15 { cursor } else { CURSOR_NONE };
    }

    /// 相手のカーソルの最新の位置。見るだけで`moved`は消さない。
    pub fn peer_cursor(&self) -> Option<PeerCursor> {
        self.peer_cursor
    }

    /// 相手のカーソルの最新の位置を返して`moved`をfalseに戻す。位置は残す。
    pub fn take_peer_cursor(&mut self) -> Option<PeerCursor> {
        let pc = self.peer_cursor?;
        if let Some(p) = self.peer_cursor.as_mut() {
            p.moved = false;
        }
        Some(pc)
    }

    fn forget_peer_cursor(&mut self) {
        self.peer_cursor = None;
        self.peer_cursor_end = 0;
        self.peer_ctrl_at = None;
    }

    /// 今のstepの相手のMENUからカーソルの位置を取る。`end`はそのMENUの入力ワードの終わりの番号。
    fn note_peer_cursor(&mut self, m: &Menu, words: &[u16], end: u32) {
        for (i, &w) in words.iter().enumerate() {
            if w & KEY_CTRL != 0 {
                let n = m.base.saturating_add(i as u32);
                self.peer_ctrl_at = Some(self.peer_ctrl_at.map_or(n, |x| x.max(n)));
            }
        }
        if end < self.peer_cursor_end {
            // 順が入れ替わって遅れて届いた古いMENU。
            return;
        }
        // 前の位置を受けてからのワードにCtrlがあれば「ランダム」で動いたとみなす。
        // MENUの位置は最後のワードの1つ前までの結果なので前のMENUの最後のワード（番号`peer_cursor_end − 1`）も含めて見る。
        let random = self
            .peer_ctrl_at
            .is_some_and(|n| n.saturating_add(1) >= self.peer_cursor_end);
        let prev = self.peer_cursor;
        self.peer_cursor_end = end;
        if m.cursor > 15 {
            self.peer_cursor = None;
            return;
        }
        let moved_now = prev.is_some_and(|p| p.screen == m.screen && p.cursor != m.cursor);
        let carried = prev.is_some_and(|p| p.moved && p.screen == m.screen);
        self.peer_cursor = Some(PeerCursor {
            screen: m.screen,
            cursor: m.cursor,
            moved: carried || (moved_now && !random),
        });
    }

    /// 1フレーム進める。
    /// - `local`: 自分の入力ワード。決定とキャンセルのビットは除いて渡す
    /// - `press`: 自分の押下。ゲームがこのフレームに押下を読む状態のときだけ渡す
    /// - `ready_ok`: `next_apply`の押下をこのフレームにゲームへ入力できるかどうか。falseなら持ち越す
    ///
    /// `local`は押下を入力する前のstepに数える。押下で画面が移る前の画面で使われるため。
    pub fn local_frame(&mut self, local: u16, press: Option<Press>, ready_ok: bool) -> FrameOut {
        let remote = self.next_remote();
        self.tx_ring[slot(self.tx_next)] = local;
        self.tx_next = self.tx_next.saturating_add(1);

        let apply = match self.role {
            Role::Host => self.host_decide(press, ready_ok),
            Role::Guest => self.guest_take(press, ready_ok),
        };
        if let Some(st) = apply {
            let stays = self.stays_on_screen(&st);
            self.advance_step(stays);
            if stays {
                // 同じ画面に残るならこのフレームの入力ワードもその画面のカーソルを動かす。
                // 前のstepのMENUはもう作らないので新しいstepの0番に積み直す。
                self.tx_ring[slot(0)] = local;
                self.tx_next = 1;
            }
            if st.kind == StepKind::Align {
                self.aligned = Some(st.screen);
            }
        }
        FrameOut { remote, apply }
    }

    /// 押下`st`の後も同じ画面に残り、相手の入力ワードを続けて使えるかどうか。画面のモデルも進める。
    /// カーソルの合わせではfalse。合わせの値にはそれより前のワードの動きが全部入っているので続けると二重に動く。
    fn stays_on_screen(&mut self, st: &Step) -> bool {
        let mut model = match self.screens {
            Screens::Lost => return false,
            Screens::Unseen => Model::new(st.screen),
            Screens::Known(m) => m,
        };
        let before = model.screen();
        match model.apply(st) {
            Ok(outcome) => {
                self.screens = Screens::Known(model);
                outcome == Outcome::Stay && st.kind != StepKind::Align && model.screen() == before
            }
            Err(_) => {
                // 今の画面が分からなくなった。前の画面のワードを次の画面へ渡さないよう残りは捨てる。
                self.screens = Screens::Lost;
                false
            }
        }
    }

    /// 次に入力する押下。ホストは受けたゲストの要求、ゲストは届いたSTEP。
    /// DLLはゲームがこの押下を読む状態かどうかを調べて次の`local_frame`の`ready_ok`に渡す。
    pub fn next_apply(&self) -> Option<Step> {
        match self.role {
            Role::Host => {
                let open = self.active
                    && self.present
                    && self.guest_step >= self.step
                    && self.step < u16::MAX;
                self.held_req.filter(|_| open).map(|r| r.at(self.step))
            }
            Role::Guest => self.ready.filter(|s| s.step == self.step),
        }
    }

    /// ホスト: このフレームで入力する押下を決める。ゲストの要求と重なったら自分の押下を使う。
    fn host_decide(&mut self, press: Option<Press>, ready_ok: bool) -> Option<Step> {
        let req = self.held_req.take();
        // 前のSTEPがゲストに届いたかどうか。
        let delivered = self.guest_step >= self.step;
        let open = self.active && self.present && delivered && self.step < u16::MAX;
        if !open {
            // 1往復より短い間に画面を2回移る押下は人の手では出ないので捨てる。持ち越すとホストの画面が遅れて勝手に移る。
            if press.is_some() {
                self.counters.press_dropped = self.counters.press_dropped.saturating_add(1);
            }
            if req.is_some() {
                self.counters.req_dropped = self.counters.req_dropped.saturating_add(1);
            }
            return None;
        }
        let p = match (press, req) {
            (Some(p), Some(_)) => {
                // 送り直されてくるゲストの同じ要求もstepが進んだ後はstepの食い違いで捨てられる。
                self.counters.req_dropped = self.counters.req_dropped.saturating_add(1);
                p
            }
            (Some(p), None) => p,
            (None, Some(r)) if ready_ok => r,
            (None, Some(r)) => {
                // ゲームがまだ押下を読まない（画面に入る演出の間など）。同じstepのまま持ち越す。
                self.held_req = Some(r);
                return None;
            }
            (None, None) => return None,
        };
        let st = p.at(self.step);
        self.last_step = Some(st);
        self.last_step_sent = None;
        Some(st)
    }

    /// ゲスト: 自分の押下はゲームへ入力せず要求にする。ゲームへは届いたSTEPをstepの順に入力する。
    fn guest_take(&mut self, press: Option<Press>, ready_ok: bool) -> Option<Step> {
        if let Some(p) = press {
            // 相手が来ていなければ要求しない。要求を出している間の次の押下は捨てる。
            if self.active && self.present && self.pending.is_none() && self.step < u16::MAX {
                self.pending = Some(p);
                self.pending_sent = None;
            } else {
                self.counters.press_dropped = self.counters.press_dropped.saturating_add(1);
            }
        }
        if !ready_ok {
            // 届いたSTEPはゲームが読む状態になるまで持ち越す。
            return None;
        }
        let st = self.ready.take()?;
        if st.step != self.step {
            // `on_step`がstepを見てから入れるので来ない。
            self.counters.impossible = self.counters.impossible.saturating_add(1);
            return None;
        }
        // 要求はここで捨てる。このフレームに押した分も画面が移る前に押したものなので捨てる。
        self.pending = None;
        self.pending_sent = None;
        Some(st)
    }

    /// stepを1進めてワードの番号を0から数え直す。
    /// `stays`: 同じ画面に残るstepかどうか。trueなら相手の入力ワードの残りと直前のワードを引き継ぐ。falseなら残りを捨てて直前のワードを0に戻す。
    fn advance_step(&mut self, stays: bool) {
        if stays {
            // 前の残りがまだあれば上書きして捨てる。新しいstepのワードを1つも渡さないうちに次のstepが来たときに起きる。
            self.prev_rx = self.rx;
            self.prev_step = Some(self.step);
        } else {
            self.prev_step = None;
            self.rx_last = 0;
        }
        // 同じ画面に残るなら相手はその画面で動き続けているのでカーソルの位置は引き継ぐ。
        let kept = if stays { self.peer_cursor } else { None };
        self.forget_peer_cursor();
        self.peer_cursor = kept;
        self.step = self.step.saturating_add(1);
        self.fresh = false;
        self.tx_next = 0;
        self.tx_acked = 0;
        self.rx = RxWords::EMPTY;
    }

    /// 相手の入力ワードを1つ取り出す。前のstepの残りがあれば先に渡す。
    /// 次のワードがまだなければ直前のワードを続ける。0にすると押し続けた方向が一瞬離れてカーソルが余分に動く。
    fn next_remote(&mut self) -> u16 {
        // ワードが溜まっているときは「何も押していない」ワードが続く分を飛ばして追いつく。
        // 押しているワードは飛ばさないので押した瞬間も押している長さも変わらない。
        // 溜まる原因の1つは画面に入る演出（8〜9 tick）。ゲストが合わせを入力できない間もホストはワードを送り続ける。
        while self.queued() > 1 && self.rx_last == 0 && self.front() == Some(0) {
            self.pop();
        }
        if let Some(w) = self.pop() {
            self.rx_last = w;
        }
        self.rx_last
    }

    /// まだ渡していない相手の入力ワードの数（前のstepの残りと今のstepの分）。
    fn queued(&self) -> u32 {
        let prev = if self.prev_step.is_some() {
            self.prev_rx.len()
        } else {
            0
        };
        prev.saturating_add(self.rx.len())
    }

    fn front(&self) -> Option<u16> {
        match self.prev_rx.front() {
            Some(w) if self.prev_step.is_some() => Some(w),
            _ => self.rx.front(),
        }
    }

    fn pop(&mut self) -> Option<u16> {
        if self.prev_step.is_some()
            && let Some(w) = self.prev_rx.pop()
        {
            return Some(w);
        }
        let w = self.rx.pop()?;
        // 新しいstepのワードを渡し始めた。この後に前のstepのワードが届いても渡すと順が入れ替わるので受けない。
        self.prev_step = None;
        Some(w)
    }

    /// 毎フレーム送るMENU。相手に届いていない入力ワードを新しい方から32ワードまで載せる。選択の外では`None`。
    pub fn build_menu(&self) -> Option<Menu> {
        if !self.active {
            return None;
        }
        let oldest = self.tx_next.saturating_sub(RING);
        let base = self.tx_acked.max(oldest);
        let count = self.tx_next.saturating_sub(base).min(RING);
        let mut words = [0u16; MAX_WORDS];
        for (i, w) in words.iter_mut().enumerate().take(count as usize) {
            *w = self.tx_ring[slot(base.saturating_add(i as u32))];
        }
        Some(Menu {
            step: self.step,
            ack: self.rx.end,
            base,
            count: count as u8,
            words,
            screen: self.own_screen,
            cursor: self.own_cursor,
            shared: [CURSOR_NONE, 0],
        })
    }

    /// ホスト: ゲストがstep `s`にいると分かった。自分のstepより大きい値は手順どおりなら来ないので使わない。
    fn note_guest_step(&mut self, s: u16) {
        if s > self.step {
            self.counters.impossible = self.counters.impossible.saturating_add(1);
        } else if s > self.guest_step {
            self.guest_step = s;
        }
    }

    /// 相手のMENUを受ける。自分と違うstepのものは捨てる。ホストは捨てる前にゲストがいるstepだけをackとして記録する。
    /// 同じ画面に残るstepの後は1つ前のstepのMENUの入力ワードも残りとして受ける。
    pub fn on_menu(&mut self, m: &Menu) {
        if self.role == Role::Host {
            self.note_guest_step(m.step);
        }
        let count = (m.count as usize).min(MAX_WORDS);
        if self.active && self.prev_step == Some(m.step) {
            // 前のstepの残り。ackは前のstepのワードの番号なので使わない。`present`はもうtrueになっている。
            if !self.prev_rx.receive(m.base, &m.words[..count]) {
                self.counters.impossible = self.counters.impossible.saturating_add(1);
            }
            return;
        }
        if !self.active || m.step != self.step {
            self.counters.menu_dropped = self.counters.menu_dropped.saturating_add(1);
            return;
        }
        self.present = true;
        let first = std::mem::take(&mut self.fresh);
        // 送っていない番号までackされることはないはずだが、来ても送った所で止める。
        let ack = m.ack.min(self.tx_next);
        if ack > self.tx_acked {
            self.tx_acked = ack;
        }
        if !self.rx.receive(m.base, &m.words[..count]) {
            self.counters.impossible = self.counters.impossible.saturating_add(1);
            return;
        }
        // `receive`がtrueなら`base + count`は桁あふれしない。
        self.note_peer_cursor(m, &m.words[..count], m.base.saturating_add(count as u32));
        if first && self.rx.len() > 1 {
            // 選択に入って最初のMENU。相手が先に入って溜めていた古いワードは最後の1つを残して捨てる。全部使うと以後のワードもその分遅れる。
            self.rx.play = self.rx.end - 1;
        }
    }

    /// ゲストのSTEP_REQを受ける（ホストだけ）。自分と同じstepの要求だけを次の`local_frame`まで持つ。
    pub fn on_step_req(&mut self, r: &Step) {
        if self.role != Role::Host {
            self.counters.impossible = self.counters.impossible.saturating_add(1);
            return;
        }
        if r.kind == StepKind::Align {
            // 合わせを出すのはホストだけ。`wire`の`decode`でも捨てるが、直に呼ばれたときのためにここでも断る。
            self.counters.impossible = self.counters.impossible.saturating_add(1);
            return;
        }
        self.note_guest_step(r.step);
        if !self.active || r.step != self.step {
            self.counters.req_dropped = self.counters.req_dropped.saturating_add(1);
            return;
        }
        if self.held_req.is_none() {
            self.held_req = Some(Press {
                kind: r.kind,
                value: r.value,
                screen: r.screen,
            });
        }
    }

    /// ホストのSTEPを受ける（ゲストだけ）。自分と同じstepのものだけを次の`local_frame`で入力する。
    /// 古いstepは重複なので捨てる。新しすぎるstepは来ない。ホストは前のSTEPが届くまで次を決めないため。
    pub fn on_step(&mut self, s: &Step) {
        if self.role != Role::Guest || s.step > self.step {
            self.counters.impossible = self.counters.impossible.saturating_add(1);
            return;
        }
        if !self.active || s.step != self.step {
            self.counters.step_dropped = self.counters.step_dropped.saturating_add(1);
            return;
        }
        if self.ready.is_none() {
            self.ready = Some(*s);
        }
    }

    /// 自分のSELECTを決める。マップの決定を入力したフレームに呼ぶ。2度目以降は無視する。
    /// ゲストはホストだけが決める値を0にする。
    pub fn set_local_select(&mut self, sel: &Select) {
        if self.own_select.is_some() {
            return;
        }
        let mut s = *sel;
        s.match_no = self.match_no;
        if self.role == Role::Guest {
            s.cpu_1p = 0;
            s.cpu_2p = 0;
            s.background = 0;
            s.rng_seed = 0;
        }
        self.own_select = Some(s);
        self.own_select_step = self.step;
        self.select_sent = None;
        self.select_acks_final_step();
    }

    /// 相手のSELECTを受ける。`match_no`の合うものの最初の1通だけ。
    pub fn on_select(&mut self, s: &Select) {
        if s.match_no != self.match_no || self.peer_select.is_some() {
            self.counters.select_dropped = self.counters.select_dropped.saturating_add(1);
            return;
        }
        self.peer_select = Some(*s);
        self.select_acks_final_step();
    }

    /// ホスト: ゲストのSELECTを最後のSTEPのackとしても扱う。ゲストはマップの決定を入力してからSELECTを送るため。
    /// ゲストは選択を出た後はMENUを送らないのでこの処理がないとSTEPの送り直しが止まらない。
    fn select_acks_final_step(&mut self) {
        if self.role == Role::Host && self.own_select.is_some() && self.peer_select.is_some() {
            let s = self.own_select_step.min(self.step);
            if s > self.guest_step {
                self.guest_step = s;
            }
        }
    }

    /// 相手の最初のINPUTが届いた。自分のSELECTの送り直しをやめる。
    /// これから始まるマッチのINPUTが届いたときだけ呼ぶこと。前のマッチのINPUTで呼ぶと相手にSELECTが届かないまま送り直しが止まる。
    /// 自分のSELECTを決める前に呼んでも何もしない。
    pub fn on_peer_input(&mut self) {
        if self.own_select.is_some() {
            self.peer_input_seen = true;
        }
    }

    pub fn selects_ready(&self) -> bool {
        self.own_select.is_some() && self.peer_select.is_some()
    }

    /// 両者のSELECTがそろったときの値。マップ・難易度・ホストだけが決める値はホストのSELECTから取り、食い違いのフラグを立てる。
    pub fn agreed(&self) -> Option<Agreed> {
        let own = self.own_select?;
        let peer = self.peer_select?;
        let (host, guest) = match self.role {
            Role::Host => (own, peer),
            Role::Guest => (peer, own),
        };
        Some(Agreed {
            peer,
            map: host.map,
            difficulty: host.difficulty,
            cpu_1p: host.cpu_1p,
            cpu_2p: host.cpu_2p,
            background: host.background,
            rng_seed: host.rng_seed,
            mismatch: Mismatch {
                map: host.map != guest.map,
                difficulty: host.difficulty != guest.difficulty,
                option_digest: host.option_digest != guest.option_digest,
            },
        })
    }

    /// 今送るものを返す。新しいものはすぐ、送り直しは`RESEND_MS`ごと。
    pub fn poll_send(&mut self, now: u32) -> Outbox {
        let mut out = Outbox::default();
        match self.role {
            Role::Host => {
                if let Some(st) = self.last_step
                    && self.guest_step <= st.step
                    && due(self.last_step_sent, now, RESEND_MS)
                {
                    out.step = Some(Message::Step(st));
                    self.last_step_sent = Some(now);
                }
            }
            Role::Guest => {
                if let Some(p) = self.pending
                    && self.active
                    && due(self.pending_sent, now, RESEND_MS)
                {
                    out.step = Some(Message::StepReq(p.at(self.step)));
                    self.pending_sent = Some(now);
                }
            }
        }
        if let Some(sel) = self.own_select
            && !self.peer_input_seen
            && due(self.select_sent, now, RESEND_MS)
        {
            out.select = Some(Message::Select(sel));
            self.select_sent = Some(now);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    //! 部品ごとの検査と2台のモデル（1 ms刻みの時計・方向ごとの送達の列・約16 msごとのフレーム・4 msごとの送り直し）の検査。
    //! 2台のモデルの合格の不変量は`check_logs`。

    use super::*;
    use std::collections::HashMap;

    type Pr = Option<(StepKind, u8)>;
    type Entry = (u16, StepKind, u8);
    type FaultFn<'a> = dyn FnMut(Ctx) -> Vec<u32> + 'a;
    type PressFn<'a> = dyn FnMut(Role, u32, u16) -> Pr + 'a;

    const D: StepKind = StepKind::Decide;
    const C: StepKind = StepKind::Cancel;

    fn pr(kind: StepKind, value: u8) -> Option<Press> {
        Some(Press {
            kind,
            value,
            screen: 0,
        })
    }

    fn scr_press(kind: StepKind, value: u8, screen: u8) -> Option<Press> {
        Some(Press {
            kind,
            value,
            screen,
        })
    }

    fn to_press(p: Pr) -> Option<Press> {
        p.and_then(|(k, v)| pr(k, v))
    }

    /// 検査用の決まった乱数（splitmix64）。
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: u32) -> u32 {
            (self.next() % u64::from(n)) as u32
        }
        fn chance(&mut self, pct: u32) -> bool {
            self.below(100) < pct
        }
    }

    // ================= 2台のモデル =================

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    enum Dir {
        H2G,
        G2H,
    }

    /// 送達の筋書きが見る種類。
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    enum Kind {
        Menu,
        Req,
        Step,
        Select,
        Other,
    }

    /// 送達の筋書きに渡すもの。`nth`は（向き・種類・step）ごとの何通目か（0から）。
    #[derive(Clone, Copy, Debug)]
    struct Ctx {
        now: u32,
        dir: Dir,
        kind: Kind,
        step: u16,
        nth: u32,
    }

    /// 片方のノード。部品ごとのモデルを同じ時計と送達の列で回すためのトレイト。
    trait Node {
        type Msg: Clone;
        fn frame(&mut self, now: u32, press: Pr, out: &mut Vec<Self::Msg>);
        fn recv(&mut self, now: u32, m: Self::Msg, out: &mut Vec<Self::Msg>);
        fn tick(&mut self, now: u32, out: &mut Vec<Self::Msg>);
        fn cur_step(&self) -> u16;
        fn label(m: &Self::Msg) -> (Kind, u16);
    }

    struct Cfg {
        end: u32,
        host_phase: u32,
        host_period: u32,
        guest_phase: u32,
        guest_period: u32,
    }

    /// 決め打ちの筋の既定: ホストのフレームは0, 16, 32, …、ゲストは8, 24, 40, …。片道10 ms。
    const CFG: Cfg = Cfg {
        end: 1000,
        host_phase: 0,
        host_period: 16,
        guest_phase: 8,
        guest_period: 16,
    };

    /// 方向ごとの送達の列。筋書きが返す遅れの列の数だけ届く（空 = 落とす・2つ = 重ねる・遅れの違い = 入れ替える）。
    struct Net<M> {
        q: Vec<(u32, u64, Dir, M)>,
        seq: u64,
        nth: HashMap<(Dir, Kind, u16), u32>,
    }

    impl<M: Clone> Net<M> {
        fn send(
            &mut self,
            now: u32,
            dir: Dir,
            msgs: &mut Vec<M>,
            label: fn(&M) -> (Kind, u16),
            faults: &mut FaultFn<'_>,
        ) {
            for m in msgs.drain(..) {
                let (kind, step) = label(&m);
                let n = self.nth.entry((dir, kind, step)).or_insert(0);
                let ctx = Ctx {
                    now,
                    dir,
                    kind,
                    step,
                    nth: *n,
                };
                *n += 1;
                for d in faults(ctx) {
                    self.q.push((now + d.max(1), self.seq, dir, m.clone()));
                    self.seq += 1;
                }
            }
        }

        fn take_due(&mut self, now: u32) -> Vec<(Dir, M)> {
            let mut due = Vec::new();
            let mut i = 0;
            while i < self.q.len() {
                if self.q[i].0 <= now {
                    due.push(self.q.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            due.sort_by_key(|x| (x.0, x.1));
            due.into_iter().map(|x| (x.2, x.3)).collect()
        }
    }

    /// 1 msずつ: 届いたものを渡す → フレームの来た側が1フレーム進む → 両者が送り直しを見る。
    fn run<N: Node>(
        h: &mut N,
        g: &mut N,
        cfg: &Cfg,
        faults: &mut FaultFn<'_>,
        presses: &mut PressFn<'_>,
    ) {
        let mut net: Net<N::Msg> = Net {
            q: Vec::new(),
            seq: 0,
            nth: HashMap::new(),
        };
        let mut out = Vec::new();
        for t in 0..cfg.end {
            for (dir, m) in net.take_due(t) {
                match dir {
                    Dir::H2G => {
                        g.recv(t, m, &mut out);
                        net.send(t, Dir::G2H, &mut out, N::label, faults);
                    }
                    Dir::G2H => {
                        h.recv(t, m, &mut out);
                        net.send(t, Dir::H2G, &mut out, N::label, faults);
                    }
                }
            }
            if t >= cfg.host_phase && (t - cfg.host_phase).is_multiple_of(cfg.host_period) {
                let p = presses(Role::Host, t, h.cur_step());
                h.frame(t, p, &mut out);
                net.send(t, Dir::H2G, &mut out, N::label, faults);
            }
            if t >= cfg.guest_phase && (t - cfg.guest_phase).is_multiple_of(cfg.guest_period) {
                let p = presses(Role::Guest, t, g.cur_step());
                g.frame(t, p, &mut out);
                net.send(t, Dir::G2H, &mut out, N::label, faults);
            }
            h.tick(t, &mut out);
            net.send(t, Dir::H2G, &mut out, N::label, faults);
            g.tick(t, &mut out);
            net.send(t, Dir::G2H, &mut out, N::label, faults);
        }
    }

    fn lossless(_: Ctx) -> Vec<u32> {
        vec![10]
    }

    /// 合格の不変量。stepが0から抜けも重なりもなく並び、ゲストの列はホストの列の先頭と一致する。
    /// `final_eq`なら全部一致する。
    fn check_logs(h: &[Entry], g: &[Entry], final_eq: bool) -> Result<(), String> {
        for (who, log) in [("host", h), ("guest", g)] {
            for (i, e) in log.iter().enumerate() {
                if usize::from(e.0) != i {
                    return Err(format!("{who} の {i} 番目の step が {}: {log:?}", e.0));
                }
            }
        }
        if g.len() > h.len() || h[..g.len()] != *g {
            return Err(format!(
                "ゲストの列がホストの列の先頭と違う: host={h:?} guest={g:?}"
            ));
        }
        if final_eq && h != g {
            return Err(format!("最後に揃っていない: host={h:?} guest={g:?}"));
        }
        Ok(())
    }

    #[test]
    fn check_logs_finds_every_kind_of_mismatch() {
        let h: [Entry; 3] = [(0, D, 1), (1, C, 5), (2, D, 2)];
        assert_eq!(check_logs(&h, &h, true), Ok(()));
        assert_eq!(check_logs(&h, &h[..2], false), Ok(()));
        for (what, host, guest, final_eq) in [
            (
                "同じstepに別の押下",
                &h[..],
                &[(0, D, 1), (1, D, 1)][..],
                false,
            ),
            (
                "ゲストのstepの抜け",
                &h[..],
                &[(0, D, 1), (2, D, 2)][..],
                false,
            ),
            ("両者に同じ抜け", &h[1..], &h[1..], true),
            ("ゲストが先へ進んだ", &h[..2], &h[..], false),
            ("最後に揃っていない", &h[..], &h[..2], true),
        ] {
            assert!(check_logs(host, guest, final_eq).is_err(), "{what}");
        }
    }

    /// 検査のシナリオで「選択を出る押下」とみなすもの（キャンセルでvalueの下2ビットが3）。
    fn is_exit(st: &Step) -> bool {
        st.kind == StepKind::Cancel && st.value % 4 == 3
    }

    /// 選択の手順を動かす1台。DLLと同じ順（ファイルの先頭の説明）で`Selection`を呼ぶ。
    struct NewNode {
        sel: Selection,
        log: Vec<Entry>,
        frame_no: u32,
        exits: bool,
        reenter_at: Option<u32>,
        rng: Rng,
        /// (step, ワード)。自分が積んだ入力ワードと、ゲームへ渡した相手の入力ワード。
        sent_words: Vec<(u16, u16)>,
        got_words: Vec<(u16, u16)>,
        reqs_sent: Vec<Entry>,
        steps_sent: Vec<(u32, Entry)>,
        applied_at: Vec<u32>,
        exits_done: u32,
        /// 押下を入力した後に続く「画面に入る演出」の長さの上限（フレーム。0なら演出なし）。演出の間はゲームが押下を読まない。
        busy_max: u32,
        busy_left: u32,
        /// 演出の間に持っている押下を持ち越したフレームの数。
        held_frames: u32,
        /// 演出の間に押下が書き込まれてしまった数（0でなければ誤り）。
        applied_while_busy: u32,
    }

    impl NewNode {
        fn new(role: Role, enter_at: u32, exits: bool, seed: u64) -> Self {
            Self {
                sel: Selection::new(role),
                log: Vec::new(),
                frame_no: 0,
                exits,
                reenter_at: Some(enter_at),
                rng: Rng(seed),
                sent_words: Vec::new(),
                got_words: Vec::new(),
                reqs_sent: Vec::new(),
                steps_sent: Vec::new(),
                applied_at: Vec::new(),
                exits_done: 0,
                busy_max: 0,
                busy_left: 0,
                held_frames: 0,
                applied_while_busy: 0,
            }
        }
    }

    impl Node for NewNode {
        type Msg = Message;

        fn frame(&mut self, now: u32, press: Pr, out: &mut Vec<Message>) {
            if !self.sel.is_active() {
                match self.reenter_at {
                    Some(at) if now >= at => {
                        self.sel.enter();
                        self.reenter_at = None;
                    }
                    _ => return,
                }
            }
            self.frame_no += 1;
            // ワードは送信側ごとに一意で0にならない（受信側が並びと重複を検証できるように）。
            let word = 0x8000 | (self.frame_no & 0x7FFF) as u16;
            let s = self.sel.step();
            let busy = self.busy_left > 0;
            self.busy_left = self.busy_left.saturating_sub(1);
            // 演出の間はゲームが押下を読まないので自分の押下も押下にしない。
            let press = if busy { None } else { press };
            if busy && self.sel.next_apply().is_some() {
                self.held_frames += 1;
            }
            let fo = self.sel.local_frame(word, to_press(press), !busy);
            self.sent_words.push((s, word));
            self.got_words.push((s, fo.remote));
            if let Some(st) = fo.apply {
                if busy {
                    self.applied_while_busy += 1;
                }
                if self.busy_max > 0 {
                    self.busy_left = 1 + self.rng.below(self.busy_max);
                }
                self.log.push((st.step, st.kind, st.value));
                self.applied_at.push(now);
                if self.exits && is_exit(&st) {
                    // 選択を出る押下を書き込んだフレームはMENUを作る前にleaveを呼ぶ。
                    self.sel.leave();
                    self.exits_done += 1;
                    self.reenter_at = Some(now + 30 + self.rng.below(300));
                }
            }
            if let Some(m) = self.sel.build_menu() {
                out.push(Message::Menu(m));
            }
        }

        fn recv(&mut self, _now: u32, m: Message, _out: &mut Vec<Message>) {
            match m {
                Message::Menu(x) => self.sel.on_menu(&x),
                Message::StepReq(x) => self.sel.on_step_req(&x),
                Message::Step(x) => self.sel.on_step(&x),
                Message::Select(x) => self.sel.on_select(&x),
                _ => {}
            }
        }

        fn tick(&mut self, now: u32, out: &mut Vec<Message>) {
            let o = self.sel.poll_send(now);
            if let Some(m) = o.step {
                match m {
                    Message::StepReq(r) => self.reqs_sent.push((r.step, r.kind, r.value)),
                    Message::Step(s) => self.steps_sent.push((now, (s.step, s.kind, s.value))),
                    _ => {}
                }
                out.push(m);
            }
            if let Some(m) = o.select {
                out.push(m);
            }
        }

        fn cur_step(&self) -> u16 {
            self.sel.step()
        }

        fn label(m: &Message) -> (Kind, u16) {
            match m {
                Message::Menu(x) => (Kind::Menu, x.step),
                Message::StepReq(x) => (Kind::Req, x.step),
                Message::Step(x) => (Kind::Step, x.step),
                Message::Select(x) => (Kind::Select, x.match_no),
                _ => (Kind::Other, 0),
            }
        }
    }

    /// ゲームへ渡した相手の入力ワードが、stepごとに送った順のとおりで、送っていないワードもないかを検証する。0と直前のワードの繰り返しは除く。
    /// 戻り値: 検証したワードの数。
    fn words_ok(sent: &[(u16, u16)], got: &[(u16, u16)]) -> Result<usize, String> {
        let mut by_step: HashMap<u16, Vec<u16>> = HashMap::new();
        for &(s, w) in sent {
            by_step.entry(s).or_default().push(w);
        }
        let mut pos: HashMap<u16, usize> = HashMap::new();
        let mut prev = None;
        let mut n = 0;
        for &(s, w) in got {
            if w == 0 || prev == Some((s, w)) {
                prev = Some((s, w));
                continue;
            }
            prev = Some((s, w));
            let list = by_step.get(&s).map(Vec::as_slice).unwrap_or(&[]);
            let p = pos.entry(s).or_insert(0);
            match list[*p..].iter().position(|&x| x == w) {
                Some(i) => *p += i + 1,
                None => {
                    return Err(format!(
                        "step {s} の語 {w:#06x} が送り手の並びに無い / 順が戻った"
                    ));
                }
            }
            n += 1;
        }
        Ok(n)
    }

    // ================= 2台のモデルの筋書き =================

    #[test]
    fn new_protocol_agrees_on_note_scenario_lagging_guest() {
        let mut h = NewNode::new(Role::Host, 0, false, 1);
        let mut g = NewNode::new(Role::Guest, 0, false, 2);
        let mut faults = |c: Ctx| match (c.dir, c.kind, c.step, c.nth) {
            (Dir::H2G, Kind::Step, 0, _) => vec![50],
            (Dir::G2H, Kind::Req, 0, n) if n >= 3 => vec![150],
            _ => vec![10],
        };
        let mut presses = |r: Role, t: u32, _: u16| match (r, t) {
            (Role::Guest, 40) => Some((D, 4)),
            (Role::Host, 80 | 96 | 112) => Some((D, 1)),
            (Role::Guest, 136) => Some((C, 5)),
            _ => None,
        };
        run(&mut h, &mut g, &CFG, &mut faults, &mut presses);
        assert_eq!(h.log, vec![(0, D, 4), (1, C, 5)]);
        check_logs(&h.log, &g.log, true).unwrap();
        assert_eq!(h.sel.counters().press_dropped, 3, "P は 3 回とも捨てる");
        assert!(
            h.steps_sent.iter().all(|&(_, e)| e.2 != 1),
            "P の STEP は 1 通も出ない: {:?}",
            h.steps_sent
        );
        assert!(
            h.sel.counters().req_dropped > 0,
            "遅れた R0 のコピーが届いて捨てられた（効く期間）"
        );
    }

    #[test]
    fn new_protocol_agrees_on_note_scenario_stale_request_copy() {
        // Qのコピーの1通だけが遅れ、ゲストがstep 1でRを要求してホストがRを持っている時刻に届く。
        let mut h = NewNode::new(Role::Host, 0, false, 1);
        let mut g = NewNode::new(Role::Guest, 0, false, 2);
        let mut faults = |c: Ctx| match (c.dir, c.kind, c.step, c.nth) {
            (Dir::G2H, Kind::Req, 0, 5) => vec![60],
            _ => vec![10],
        };
        let mut presses = |r: Role, t: u32, _: u16| match (r, t) {
            (Role::Guest, 40) => Some((C, 5)),
            (Role::Host, 64) => Some((D, 1)),
            (Role::Guest, 104) => Some((D, 6)),
            _ => None,
        };
        run(&mut h, &mut g, &CFG, &mut faults, &mut presses);
        assert_eq!(
            h.log,
            vec![(0, D, 1), (1, D, 6)],
            "step 0 はホスト、step 1 はゲストの R"
        );
        check_logs(&h.log, &g.log, true).unwrap();
        assert!(
            g.reqs_sent.contains(&(0, C, 5)),
            "Q は要求された（効く期間）"
        );
        assert!(
            g.reqs_sent.contains(&(1, D, 6)),
            "R は要求された（効く期間）"
        );
    }

    // ================= 決め打ちの筋 =================

    #[test]
    fn host_only_presses() {
        let mut h = NewNode::new(Role::Host, 0, false, 1);
        let mut g = NewNode::new(Role::Guest, 0, false, 2);
        let mut presses = |r: Role, t: u32, _: u16| match (r, t) {
            (Role::Host, 32) => Some((D, 0)),
            (Role::Host, 96) => Some((C, 1)),
            (Role::Host, 160) => Some((D, 2)),
            _ => None,
        };
        run(&mut h, &mut g, &CFG, &mut lossless, &mut presses);
        assert_eq!(h.log, vec![(0, D, 0), (1, C, 1), (2, D, 2)]);
        check_logs(&h.log, &g.log, true).unwrap();
        assert_eq!(h.applied_at, vec![32, 96, 160]);
    }

    #[test]
    fn guest_only_presses() {
        let mut h = NewNode::new(Role::Host, 0, false, 1);
        let mut g = NewNode::new(Role::Guest, 0, false, 2);
        let mut presses = |r: Role, t: u32, _: u16| match (r, t) {
            (Role::Guest, 40) => Some((D, 4)),
            (Role::Guest, 200) => Some((C, 5)),
            _ => None,
        };
        run(&mut h, &mut g, &CFG, &mut lossless, &mut presses);
        assert_eq!(h.log, vec![(0, D, 4), (1, C, 5)]);
        check_logs(&h.log, &g.log, true).unwrap();
        assert_eq!(h.applied_at[0], 64);
        assert_eq!(g.applied_at[0], 88);
    }

    #[test]
    fn same_frame_press_host_wins_decide_and_cancel_overlap() {
        for (hp, gp) in [((D, 1), (C, 5)), ((C, 2), (D, 6))] {
            let mut h = NewNode::new(Role::Host, 0, false, 1);
            let mut g = NewNode::new(Role::Guest, 0, false, 2);
            let mut presses = |r: Role, t: u32, _: u16| match (r, t) {
                (Role::Guest, 40) => Some(gp),
                (Role::Host, 64) => Some(hp),
                _ => None,
            };
            run(&mut h, &mut g, &CFG, &mut lossless, &mut presses);
            assert_eq!(
                h.log,
                vec![(0, hp.0, hp.1)],
                "ホストを採り、ゲストの要求は入らない"
            );
            check_logs(&h.log, &g.log, true).unwrap();
            assert!(h.sel.counters().req_dropped >= 1);
            assert_eq!(
                g.sel.pending_press(),
                None,
                "ゲストは STEP を入れて要求を捨てた"
            );
        }
    }

    #[test]
    fn step_req_loss_dup_reorder() {
        let mut h = NewNode::new(Role::Host, 0, false, 1);
        let mut g = NewNode::new(Role::Guest, 0, false, 2);
        let mut faults = |c: Ctx| match (c.dir, c.kind, c.nth) {
            (Dir::G2H, Kind::Req, 0..=2) => vec![],
            (Dir::G2H, Kind::Req, 3) => vec![30, 5],
            (Dir::G2H, Kind::Req, n) => vec![3 + (n % 3) * 9],
            _ => vec![10],
        };
        let mut presses = |r: Role, t: u32, _: u16| match (r, t) {
            (Role::Guest, 40) => Some((D, 4)),
            (Role::Guest, 248) => Some((C, 7)),
            _ => None,
        };
        run(&mut h, &mut g, &CFG, &mut faults, &mut presses);
        assert_eq!(h.log, vec![(0, D, 4), (1, C, 7)]);
        check_logs(&h.log, &g.log, true).unwrap();
        assert!(
            h.sel.counters().req_dropped > 0,
            "重複のコピーが届いて捨てられた（効く期間）"
        );
    }

    #[test]
    fn step_loss_dup_reorder() {
        let mut h = NewNode::new(Role::Host, 0, false, 1);
        let mut g = NewNode::new(Role::Guest, 0, false, 2);
        let mut faults = |c: Ctx| match (c.dir, c.kind, c.step, c.nth) {
            (Dir::H2G, Kind::Step, 0, 0..=3) => vec![],
            (Dir::H2G, Kind::Step, 0, 4) => vec![3, 40],
            (Dir::H2G, Kind::Step, 1, n) => vec![30 - (n % 4) * 7, 12],
            _ => vec![10],
        };
        let mut presses = |r: Role, t: u32, _: u16| match (r, t) {
            (Role::Host, 32) => Some((D, 0)),
            (Role::Host, 240) => Some((D, 3)),
            _ => None,
        };
        run(&mut h, &mut g, &CFG, &mut faults, &mut presses);
        assert_eq!(h.log, vec![(0, D, 0), (1, D, 3)]);
        check_logs(&h.log, &g.log, true).unwrap();
        assert!(
            g.sel.counters().step_dropped > 0,
            "重複の STEP が届いて捨てられた（効く期間）"
        );
    }

    #[test]
    fn stale_step_and_menu_are_ignored() {
        let mut h = NewNode::new(Role::Host, 0, false, 1);
        let mut g = NewNode::new(Role::Guest, 0, false, 2);
        let mut presses = |r: Role, t: u32, _: u16| match (r, t) {
            (Role::Host, 32) => Some((D, 0)),
            (Role::Host, 96) => Some((D, 1)),
            (Role::Host, 160) => Some((D, 2)),
            _ => None,
        };
        run(&mut h, &mut g, &CFG, &mut lossless, &mut presses);
        assert_eq!(g.sel.step(), 3);
        let before = g.log.clone();
        let dropped = g.sel.counters().step_dropped;
        g.sel.on_step(&Step {
            step: 0,
            kind: C,
            value: 3,
            screen: 0,
        });
        let old_menu = menu(1, 0, 0, &[0x1234]);
        let menu_dropped = g.sel.counters().menu_dropped;
        g.sel.on_menu(&old_menu);
        let fo = g.sel.local_frame(0, None, true);
        assert_eq!(fo.apply, None);
        assert_ne!(fo.remote, 0x1234, "古い step の語はゲームへ渡さない");
        assert_eq!(g.sel.step(), 3);
        assert_eq!(g.log, before);
        assert_eq!(g.sel.counters().step_dropped, dropped + 1);
        assert_eq!(g.sel.counters().menu_dropped, menu_dropped + 1);
        assert_eq!(h.sel.guest_step, 3);
        h.sel.on_menu(&old_menu);
        h.sel.on_step_req(&Step {
            step: 1,
            kind: D,
            value: 4,
            screen: 0,
        });
        assert_eq!(h.sel.guest_step, 3);
        assert_eq!(h.sel.local_frame(0, None, true).apply, None);
    }

    #[test]
    fn press_before_peer_arrives_is_dropped() {
        let mut h = NewNode::new(Role::Host, 0, false, 1);
        let mut g = NewNode::new(Role::Guest, 300, false, 2);
        let mut presses = |r: Role, t: u32, _: u16| match (r, t) {
            (Role::Host, 32 | 128 | 288) => Some((D, 0)),
            (Role::Host, 352) => Some((C, 1)),
            _ => None,
        };
        run(&mut h, &mut g, &CFG, &mut lossless, &mut presses);
        assert_eq!(h.log, vec![(0, C, 1)]);
        assert_eq!(h.sel.counters().press_dropped, 3);
        check_logs(&h.log, &g.log, true).unwrap();

        let mut h = NewNode::new(Role::Host, 300, false, 1);
        let mut g = NewNode::new(Role::Guest, 0, false, 2);
        let mut presses = |r: Role, t: u32, _: u16| match (r, t) {
            (Role::Guest, 40) => Some((D, 4)),
            (Role::Guest, 360) => Some((D, 5)),
            _ => None,
        };
        run(&mut h, &mut g, &CFG, &mut lossless, &mut presses);
        assert!(
            g.reqs_sent.iter().all(|e| e.2 == 5),
            "来る前の押下は要求しない: {:?}",
            g.reqs_sent
        );
        assert_eq!(h.log, vec![(0, D, 5)]);
        check_logs(&h.log, &g.log, true).unwrap();
    }

    #[test]
    fn host_press_before_prev_step_delivered_is_dropped() {
        let mut h = NewNode::new(Role::Host, 0, false, 1);
        let mut g = NewNode::new(Role::Guest, 0, false, 2);
        let mut faults = |c: Ctx| match (c.dir, c.kind, c.step) {
            (Dir::H2G, Kind::Step, 0) => vec![100],
            _ => vec![10],
        };
        let mut presses = |r: Role, t: u32, _: u16| match (r, t) {
            (Role::Host, 32) => Some((D, 0)),
            (Role::Host, 48 | 80 | 144) => Some((D, 1)),
            (Role::Host, 160) => Some((C, 2)),
            _ => None,
        };
        run(&mut h, &mut g, &CFG, &mut faults, &mut presses);
        assert_eq!(h.log, vec![(0, D, 0), (1, C, 2)]);
        assert_eq!(h.sel.counters().press_dropped, 3);
        check_logs(&h.log, &g.log, true).unwrap();
    }

    #[test]
    fn exit_step_lost_after_host_left_still_reaches_guest() {
        let mut h = NewNode::new(Role::Host, 0, true, 1);
        let mut g = NewNode::new(Role::Guest, 0, true, 2);
        let mut faults = |c: Ctx| match (c.dir, c.kind, c.nth) {
            (Dir::H2G, Kind::Step, 0..=9) => vec![],
            _ => vec![10],
        };
        let mut presses = |r: Role, t: u32, _: u16| match (r, t) {
            (Role::Host, 32) => Some((C, 3)),
            _ => None,
        };
        let cfg = Cfg { end: 200, ..CFG };
        run(&mut h, &mut g, &cfg, &mut faults, &mut presses);
        assert_eq!(h.log, vec![(0, C, 3)]);
        assert_eq!(g.log, vec![(0, C, 3)], "ゲストも選択を出る取消を入れた");
        assert_eq!(g.exits_done, 1);
    }

    // ================= 固定seedの乱数 =================

    fn random_cfg(rng: &mut Rng, end: u32) -> Cfg {
        Cfg {
            end,
            host_phase: rng.below(16),
            host_period: 16 + rng.below(2),
            guest_phase: rng.below(16),
            guest_period: 16 + rng.below(2),
        }
    }

    /// 乱れる時間（ms）。これより後は落とさず5〜14 msで届けて送り直しが終わるのを見る。
    const CHAOS_UNTIL: u32 = 2500;
    const RANDOM_END: u32 = 4000;

    /// 20%落とす・残りの10%を重ねる・遅れは3〜62 ms（入れ替わる）。
    fn chaos_faults(seed: u64) -> impl FnMut(Ctx) -> Vec<u32> {
        let mut r = Rng(seed ^ 0xA5A5_A5A5);
        move |c: Ctx| {
            if c.now >= CHAOS_UNTIL {
                return vec![5 + r.below(10)];
            }
            if r.chance(20) {
                vec![]
            } else if r.chance(10) {
                vec![3 + r.below(60), 3 + r.below(60)]
            } else {
                vec![3 + r.below(60)]
            }
        }
    }

    /// 両者がでたらめに押す（フレームごとに10%）。
    /// ホストのvalueは0〜3でゲストは4〜7にする（書き込んだ押下が誰のものか分かるように）。
    fn chaos_presses(seed: u64) -> impl FnMut(Role, u32, u16) -> Pr {
        let mut r = Rng(seed ^ 0x5A5A_5A5A);
        move |role: Role, now: u32, _: u16| {
            if now >= CHAOS_UNTIL || !r.chance(10) {
                return None;
            }
            let kind = if r.chance(50) { D } else { C };
            let base = if role == Role::Guest { 4 } else { 0 };
            Some((kind, base + r.below(4) as u8))
        }
    }

    #[derive(Default, Debug)]
    struct Tally {
        entries: usize,
        by_guest: usize,
        exits: u32,
        req_dropped: u32,
        step_dropped: u32,
        press_dropped: u32,
        words: usize,
        held_frames: u32,
    }

    fn random_new_run(
        seed: u64,
        exits: bool,
        busy_max: u32,
        tally: &mut Tally,
    ) -> Result<(), String> {
        let mut rng = Rng(seed);
        let cfg = random_cfg(&mut rng, RANDOM_END);
        let mut h = NewNode::new(Role::Host, rng.below(200), exits, seed ^ 1);
        let mut g = NewNode::new(Role::Guest, rng.below(200), exits, seed ^ 2);
        h.busy_max = busy_max;
        g.busy_max = busy_max;
        run(
            &mut h,
            &mut g,
            &cfg,
            &mut chaos_faults(seed),
            &mut chaos_presses(seed),
        );
        check_logs(&h.log, &g.log, true)?;
        for e in &h.log {
            if e.2 >= 4 && !g.reqs_sent.contains(e) {
                return Err(format!("ゲストが要求していない {e:?} が入った"));
            }
        }
        tally.words += words_ok(&h.sent_words, &g.got_words)?;
        tally.words += words_ok(&g.sent_words, &h.got_words)?;
        tally.entries += h.log.len();
        tally.by_guest += h.log.iter().filter(|e| e.2 >= 4).count();
        tally.exits += h.exits_done;
        tally.req_dropped += h.sel.counters().req_dropped;
        tally.step_dropped += g.sel.counters().step_dropped;
        tally.press_dropped += h.sel.counters().press_dropped + g.sel.counters().press_dropped;
        tally.held_frames += h.held_frames + g.held_frames;
        if h.applied_while_busy + g.applied_while_busy != 0 {
            return Err(format!(
                "演出の間に押下が入った: host {} guest {}",
                h.applied_while_busy, g.applied_while_busy
            ));
        }
        Ok(())
    }

    #[test]
    fn random_runs_keep_both_sides_in_step() {
        // `exits`がfalseの回は選択を出ないので1回の選択の中でstepが伸び続ける。
        for exits in [true, false] {
            let mut tally = Tally::default();
            for seed in 0..1000u64 {
                if let Err(e) = random_new_run(seed, exits, 0, &mut tally) {
                    panic!("exits={exits} seed {seed}: {e}");
                }
            }
            eprintln!("selection random (1000 seed, exits={exits}): {tally:?}");
            // 調べたい場面が実際に起きた回数を見る。0なら何も検証できていない。
            assert!(tally.entries > 1000, "{tally:?}");
            assert!(tally.by_guest > 100, "{tally:?}");
            assert_eq!(tally.exits > 100, exits, "{tally:?}");
            assert!(tally.req_dropped > 100, "{tally:?}");
            assert!(tally.step_dropped > 100, "{tally:?}");
            assert!(tally.press_dropped > 100, "{tally:?}");
            assert!(tally.words > 10_000, "{tally:?}");
        }
    }

    #[test]
    fn random_runs_hold_presses_through_transitions() {
        let mut tally = Tally::default();
        for seed in 0..1000u64 {
            if let Err(e) = random_new_run(seed, true, 6, &mut tally) {
                panic!("seed {seed}: {e}");
            }
        }
        eprintln!("selection random with transitions (1000 seed): {tally:?}");
        assert!(tally.entries > 1000, "{tally:?}");
        assert!(tally.by_guest > 100, "{tally:?}");
        assert!(tally.held_frames > 100, "{tally:?}");
        assert!(tally.words > 10_000, "{tally:?}");
    }

    // ================= 部品: ホストとゲストの規則 =================

    fn menu(step: u16, ack: u32, base: u32, ws: &[u16]) -> Menu {
        let mut words = [0u16; MAX_WORDS];
        words[..ws.len()].copy_from_slice(ws);
        Menu {
            step,
            ack,
            base,
            count: ws.len() as u8,
            words,
            screen: 0,
            cursor: CURSOR_NONE,
            shared: [CURSOR_NONE, 0],
        }
    }

    /// 相手のサイドの位置つきのMENU（画面8）。
    fn menu_at(step: u16, base: u32, ws: &[u16], cursor: u8) -> Menu {
        Menu {
            screen: SCREEN_CHARA,
            cursor,
            ..menu(step, 0, base, ws)
        }
    }

    /// 相手が来た状態のホスト / ゲスト。
    fn present(role: Role) -> Selection {
        let mut s = Selection::new(role);
        s.enter();
        s.on_menu(&menu(0, 0, 0, &[]));
        assert!(s.peer_present());
        s
    }

    #[test]
    fn guest_holds_a_step_until_ready() {
        let mut g = present(Role::Guest);
        let st = Step {
            step: 0,
            kind: D,
            value: 2,
            screen: 7,
        };
        g.on_step(&st);
        assert_eq!(g.next_apply(), Some(st));
        for _ in 0..3 {
            let fo = g.local_frame(0, None, false);
            assert_eq!(fo.apply, None);
            assert_eq!(g.step(), 0, "持ち越している間は step を進めない");
        }
        assert_eq!(g.next_apply(), Some(st));
        assert_eq!(g.local_frame(0, None, true).apply, Some(st));
        assert_eq!(g.step(), 1);
        assert_eq!(g.next_apply(), None);
    }

    #[test]
    fn host_holds_a_request_until_ready() {
        let mut h = present(Role::Host);
        let req = Step {
            step: 0,
            kind: C,
            value: 1,
            screen: 16,
        };
        h.on_step_req(&req);
        assert_eq!(h.next_apply(), Some(req));
        assert_eq!(h.local_frame(0, None, false).apply, None);
        assert_eq!(h.next_apply(), Some(req), "持ち越した");
        assert_eq!(h.local_frame(0, None, true).apply, Some(req));
        // 前のSTEPがゲストに届く前は自分のstepの要求があってもnext_applyに出ない。
        let mut h2 = present(Role::Host);
        h2.on_step_req(&req);
        assert!(h2.local_frame(0, None, true).apply.is_some());
        h2.held_req = Some(Press {
            kind: C,
            value: 1,
            screen: 16,
        });
        assert_eq!(h2.next_apply(), None, "前の STEP が届く前");
        // 相手の要求を持ち越している間に自分の押下が来たら自分の押下を採る。
        h.on_step_req(&Step { step: 1, ..req });
        assert_eq!(h.next_apply(), Some(Step { step: 1, ..req }));
        assert_eq!(h.local_frame(0, None, false).apply, None);
        let own = Press {
            kind: D,
            value: 3,
            screen: 16,
        };
        assert_eq!(
            h.local_frame(0, Some(own), false).apply,
            Some(own.at(1)),
            "自分の押下はゲームが読む状態のときだけ渡すので、ready_ok に依らず入る"
        );
    }

    #[test]
    fn host_accepts_step_req_only_for_its_own_step() {
        let mut h = present(Role::Host);
        h.on_step_req(&Step {
            step: 0,
            kind: D,
            value: 4,
            screen: 0,
        });
        let fo = h.local_frame(0, None, true);
        assert_eq!(
            fo.apply,
            Some(Step {
                step: 0,
                kind: D,
                value: 4,
                screen: 0
            }),
            "同じ step の要求は入る"
        );
        h.on_menu(&menu(1, 0, 0, &[]));
        h.on_step_req(&Step {
            step: 0,
            kind: C,
            value: 5,
            screen: 0,
        });
        assert_eq!(h.local_frame(0, None, true).apply, None);
        assert_eq!(h.counters().req_dropped, 1);
    }

    #[test]
    fn guest_press_becomes_request_not_applied() {
        let mut g = present(Role::Guest);
        let fo = g.local_frame(0, pr(D, 4), true);
        assert_eq!(fo.apply, None);
        assert_eq!(g.pending_press(), pr(D, 4));
        assert_eq!(g.local_frame(0, pr(C, 5), true).apply, None);
        assert_eq!(g.pending_press(), pr(D, 4), "持っている間の押下は捨てる");
        assert_eq!(g.counters().press_dropped, 1);
        let req = Some(Message::StepReq(Step {
            step: 0,
            kind: D,
            value: 4,
            screen: 0,
        }));
        assert_eq!(g.poll_send(100).step, req);
        assert_eq!(g.poll_send(101).step, None);
        assert_eq!(g.poll_send(103).step, None);
        assert_eq!(g.poll_send(104).step, req);
        g.on_step(&Step {
            step: 0,
            kind: D,
            value: 1,
            screen: 0,
        });
        let fo = g.local_frame(0, None, true);
        assert_eq!(
            fo.apply,
            Some(Step {
                step: 0,
                kind: D,
                value: 1,
                screen: 0
            })
        );
        assert_eq!(g.pending_press(), None);
        assert_eq!(g.poll_send(200).step, None);
    }

    #[test]
    fn guest_applies_steps_in_order_once() {
        let mut g = present(Role::Guest);
        let s0 = Step {
            step: 0,
            kind: D,
            value: 1,
            screen: 0,
        };
        g.on_step(&Step {
            step: 1,
            kind: D,
            value: 9,
            screen: 0,
        });
        assert_eq!(
            g.local_frame(0, None, true).apply,
            None,
            "新しすぎる STEP は入れない"
        );
        g.on_step(&s0);
        g.on_step(&s0);
        assert_eq!(g.local_frame(0, None, true).apply, Some(s0));
        g.on_step(&s0);
        assert_eq!(g.local_frame(0, None, true).apply, None, "重複は入れない");
        assert_eq!(g.step(), 1);
    }

    #[test]
    fn host_step_resend_until_guest_moves_past() {
        let mut h = present(Role::Host);
        let st = h.local_frame(0, pr(D, 2), true).apply;
        assert!(st.is_some());
        let m = st.map(Message::Step);
        assert_eq!(h.poll_send(10).step, m);
        assert_eq!(h.poll_send(13).step, None);
        assert_eq!(h.poll_send(14).step, m);
        h.on_menu(&menu(0, 0, 0, &[]));
        assert_eq!(h.poll_send(18).step, m, "step 0 の MENU は ack にならない");
        h.on_menu(&menu(1, 0, 0, &[]));
        assert_eq!(h.poll_send(22).step, None);
        assert_eq!(h.poll_send(40).step, None);
    }

    // ================= 部品: MENUの入力ワード =================

    #[test]
    fn menu_words_in_order_one_per_frame_then_hold_last() {
        let mut g = present(Role::Guest);
        g.on_menu(&menu(0, 0, 0, &[0x10, 0x20, 0x30]));
        let got: Vec<u16> = (0..5)
            .map(|_| g.local_frame(0, None, true).remote)
            .collect();
        assert_eq!(got, vec![0x10, 0x20, 0x30, 0x30, 0x30]);
        assert_eq!(g.build_menu().map(|m| m.ack), Some(3));
    }

    #[test]
    fn menu_step_change_keeps_the_last_word_only_on_the_same_screen() {
        let mut h = present(Role::Host);
        h.on_menu(&menu(0, 0, 0, &[0x40]));
        let fo = h.local_frame(0x77, scr_press(D, 2, 7), true);
        assert_eq!(fo.remote, 0x40, "押下のフレームの語は移る前の画面で使う");
        assert!(fo.apply.is_some());
        let m = h.build_menu().expect("選択の中");
        assert_eq!(
            (m.step, m.ack, m.base, m.count),
            (1, 0, 0, 0),
            "語の番号は step ごとに 0 から。押下のフレームの語は積まない"
        );
        let dropped = h.counters().menu_dropped;
        h.on_menu(&menu(0, 0, 1, &[0x41]));
        assert_eq!(h.counters().menu_dropped, dropped + 1);
        assert_eq!(h.local_frame(0, None, true).remote, 0);
        assert_eq!(h.local_frame(0, None, true).remote, 0);

        let mut h = present(Role::Host);
        h.on_menu(&menu(0, 0, 0, &[0x40]));
        let fo = h.local_frame(0x77, scr_press(D, chara_value(0, false, 3), 8), true);
        assert_eq!(fo.remote, 0x40);
        assert!(fo.apply.is_some());
        let m = h.build_menu().expect("選択の中");
        assert_eq!((m.step, m.ack, m.base, m.count), (1, 0, 0, 1));
        assert_eq!(
            m.words[0], 0x77,
            "押下のフレームの自分の語は新しい step の 0 番"
        );
        assert_eq!(
            h.local_frame(0, None, true).remote,
            0x40,
            "直前の語を続ける"
        );
        let dropped = h.counters().menu_dropped;
        h.on_menu(&menu(0, 0, 1, &[0x41]));
        assert_eq!(
            h.counters().menu_dropped,
            dropped,
            "前の step の残りは受ける"
        );
        assert_eq!(h.local_frame(0, None, true).remote, 0x41);
        assert_eq!(
            h.build_menu().map(|m| m.ack),
            Some(0),
            "前の step の語は今の step の ack に数えない"
        );
    }

    #[test]
    fn menu_gap_jumps_forward_and_old_menu_does_not_rewind() {
        let mut g = present(Role::Guest);
        g.on_menu(&menu(0, 0, 0, &[1, 2, 3]));
        assert_eq!(g.local_frame(0, None, true).remote, 1);
        g.on_menu(&menu(0, 0, 10, &[11, 12]));
        assert_eq!(g.local_frame(0, None, true).remote, 11);
        g.on_menu(&menu(0, 0, 0, &[1, 2, 3]));
        assert_eq!(g.local_frame(0, None, true).remote, 12);
        assert_eq!(g.local_frame(0, None, true).remote, 12);
        assert_eq!(g.build_menu().map(|m| m.ack), Some(12));
    }

    #[test]
    fn menu_other_step_discarded() {
        let mut g = Selection::new(Role::Guest);
        g.enter();
        g.on_menu(&menu(1, 0, 0, &[0x55]));
        assert!(!g.peer_present());
        assert_eq!(g.local_frame(0, None, true).remote, 0);
        assert_eq!(g.counters().menu_dropped, 1);
        g.on_menu(&menu(0, 0, 0, &[0x55]));
        assert!(g.peer_present());
        assert_eq!(g.local_frame(0, None, true).remote, 0x55);
    }

    #[test]
    fn menu_sender_sends_newest_32_unacked() {
        let mut h = present(Role::Host);
        for i in 0..40u16 {
            h.local_frame(100 + i, None, true);
        }
        let m = h.build_menu().expect("選択の中");
        assert_eq!((m.base, m.count), (8, 32));
        assert_eq!(m.words[0], 108);
        assert_eq!(m.words[31], 139);
        h.on_menu(&menu(0, 20, 0, &[]));
        let m = h.build_menu().expect("選択の中");
        assert_eq!((m.base, m.count), (20, 20));
        assert_eq!(m.words[0], 120);
        h.on_menu(&menu(0, 999, 0, &[]));
        let m = h.build_menu().expect("選択の中");
        assert_eq!((m.base, m.count), (40, 0));
        assert_eq!(m.step, 0);
    }

    #[test]
    fn build_menu_only_inside_selection() {
        let mut h = Selection::new(Role::Host);
        assert!(h.build_menu().is_none(), "入る前");
        h.enter();
        h.on_menu(&menu(0, 0, 0, &[]));
        let st = h.local_frame(0, pr(C, 3), true).apply;
        assert!(st.is_some(), "選択を出る取消を入れた");
        h.leave();
        assert!(h.build_menu().is_none(), "出た後");
        // ゲストが出た後に作ったMENUが次の選択に入ったホストに遅れて届くと「来た」になる。だから作らない。
        let mut tail = Selection::new(Role::Guest);
        tail.enter();
        tail.on_menu(&menu(0, 0, 0, &[]));
        tail.on_step(&Step {
            step: 0,
            kind: C,
            value: 3,
            screen: 0,
        });
        assert!(tail.local_frame(0, None, true).apply.is_some());
        let late = tail.build_menu().expect("leave を忘れると作れてしまう");
        h.enter();
        assert!(!h.peer_present());
        h.on_menu(&late);
        assert!(
            h.peer_present(),
            "出た後の MENU で「来た」になる（害が本当にある）"
        );
    }

    #[test]
    fn menu_backlog_over_32_drops_oldest() {
        let mut g = present(Role::Guest);
        let a: Vec<u16> = (0..32).collect();
        let b: Vec<u16> = (32..41).collect();
        g.on_menu(&menu(0, 0, 0, &a));
        g.on_menu(&menu(0, 0, 32, &b));
        let got: Vec<u16> = (0..33)
            .map(|_| g.local_frame(0, None, true).remote)
            .collect();
        let want: Vec<u16> = (9..41).chain([40]).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn enter_resets_presence_and_remote() {
        let mut g = present(Role::Guest);
        g.on_menu(&menu(0, 0, 0, &[7, 8, 9]));
        assert_eq!(g.local_frame(0, None, true).remote, 7);
        g.leave();
        g.enter();
        assert!(!g.peer_present());
        assert_eq!(g.local_frame(0, None, true).remote, 0);
        g.on_menu(&menu(0, 0, 3, &[10]));
        assert!(g.peer_present());
        assert_eq!(g.local_frame(0, None, true).remote, 10);
    }

    // ================= 部品: SELECT =================

    fn sel(map: u8, difficulty: u8) -> Select {
        Select {
            match_no: 0x7777,
            chara: 3,
            color: 1,
            life: 5,
            charge: 2,
            map,
            difficulty,
            cpu_1p: 9,
            cpu_2p: 8,
            background: 7,
            rng_seed: 0x4242,
            option_digest: 0xDEAD_BEEF,
        }
    }

    #[test]
    fn select_resent_until_peer_input() {
        let mut h = Selection::new(Role::Host);
        h.enter();
        h.on_peer_input();
        h.set_local_select(&sel(1, 2));
        let first = h.poll_send(50).select;
        assert!(matches!(first, Some(Message::Select(s)) if s.match_no == 0 && s.map == 1));
        assert_eq!(h.poll_send(53).select, None);
        assert_eq!(h.poll_send(54).select, first);
        h.on_peer_input();
        assert_eq!(h.poll_send(58).select, None);
        assert_eq!(h.poll_send(100).select, None);
    }

    #[test]
    fn select_other_match_no_and_duplicate_ignored() {
        let mut g = Selection::new(Role::Guest);
        g.enter();
        let mut other = sel(1, 1);
        other.match_no = 1;
        g.on_select(&other);
        assert!(g.peer_select.is_none());
        let mut ok = sel(2, 2);
        ok.match_no = 0;
        g.on_select(&ok);
        let mut dup = sel(3, 3);
        dup.match_no = 0;
        g.on_select(&dup);
        assert_eq!(g.peer_select.map(|s| s.map), Some(2));
        assert_eq!(g.counters().select_dropped, 2);
    }

    #[test]
    fn select_mismatch_takes_host_values() {
        let mut h = Selection::new(Role::Host);
        let mut g = Selection::new(Role::Guest);
        h.enter();
        g.enter();
        h.set_local_select(&sel(3, 1));
        let mut gs = sel(5, 1);
        gs.option_digest = 1;
        g.set_local_select(&gs);
        assert!(h.agreed().is_none() && !h.selects_ready());
        let Some(Message::Select(hs)) = h.poll_send(0).select else {
            panic!("ホストの SELECT が出ない")
        };
        let Some(Message::Select(gsent)) = g.poll_send(0).select else {
            panic!("ゲストの SELECT が出ない")
        };
        assert_eq!(
            (gsent.cpu_1p, gsent.cpu_2p, gsent.background, gsent.rng_seed),
            (0, 0, 0, 0),
            "ゲストはホストだけの欄を 0 で送る"
        );
        h.on_select(&gsent);
        g.on_select(&hs);
        assert!(h.selects_ready() && g.selects_ready());
        for a in [h.agreed(), g.agreed()] {
            let a = a.expect("揃った");
            assert_eq!((a.map, a.difficulty), (3, 1));
            assert_eq!(
                (a.cpu_1p, a.cpu_2p, a.background, a.rng_seed),
                (9, 8, 7, 0x4242)
            );
            assert_eq!(
                a.mismatch,
                Mismatch {
                    map: true,
                    difficulty: false,
                    option_digest: true
                }
            );
        }
        assert_eq!(h.agreed().map(|a| a.peer), Some(gsent));
        assert_eq!(g.agreed().map(|a| a.peer), Some(hs));
    }

    #[test]
    fn host_final_step_resend_stops_on_guest_select() {
        let mut h = present(Role::Host);
        let st = h.local_frame(0, pr(D, 4), true).apply;
        assert!(st.is_some());
        let m = st.map(Message::Step);
        h.leave();
        h.set_local_select(&sel(4, 0));
        assert_eq!(h.poll_send(0).step, m);
        let mut stale = sel(4, 0);
        stale.match_no = 9;
        h.on_select(&stale);
        assert_eq!(
            h.poll_send(4).step,
            m,
            "別の試合の SELECT は ack にならない"
        );
        let mut gs = sel(4, 0);
        gs.match_no = 0;
        h.on_select(&gs);
        assert_eq!(h.poll_send(8).step, None);
    }

    #[test]
    fn match_no_advances_after_a_match() {
        let mut g = Selection::new(Role::Guest);
        g.enter();
        g.leave();
        g.enter();
        assert_eq!(g.match_no(), 0, "SELECT を置かずに出た選択では進まない");
        g.set_local_select(&sel(1, 1));
        g.leave();
        g.enter();
        assert_eq!(g.match_no(), 1);
        assert!(
            g.poll_send(0).select.is_none(),
            "前の試合の SELECT は送らない"
        );
    }

    // ================= 合わせ =================

    const AL: StepKind = StepKind::Align;
    /// 合わせを使う画面（マップ）。下の2台のモデルの「2つのカーソル」は合わせの値の詰め方を検証するための抽象。
    /// 画面の意味は持たない。
    const SCR: u8 = 16;

    fn align_press(value: u8, screen: u8) -> Option<Press> {
        Some(Press {
            kind: AL,
            value,
            screen,
        })
    }

    #[test]
    fn align_is_due_only_for_the_host_once_per_screen() {
        let mut h = Selection::new(Role::Host);
        assert!(!h.align_due(SCR), "選択の外");
        h.enter();
        assert!(!h.align_due(SCR), "相手が来る前");
        h.on_menu(&menu(0, 0, 0, &[]));
        assert!(h.align_due(SCR));
        assert!(!h.is_aligned(SCR));
        let fo = h.local_frame(0, align_press(0x21, SCR), true);
        assert_eq!(
            fo.apply.map(|s| (s.step, s.kind, s.value)),
            Some((0, AL, 0x21))
        );
        assert!(h.is_aligned(SCR));
        assert!(!h.align_due(SCR), "この画面の合わせは済み");
        assert!(!h.is_aligned(7), "別の画面は済みではない");
        assert!(!h.align_due(7), "前の STEP が届く前");
        h.on_menu(&menu(1, 0, 0, &[]));
        assert!(h.align_due(7));
        h.leave();
        assert!(!h.align_due(7), "選択の外");
        h.enter();
        assert!(!h.is_aligned(SCR), "入り直したら合わせはやり直し");
        let g = present(Role::Guest);
        assert!(!g.align_due(SCR), "ゲストは出さない");
    }

    #[test]
    fn guest_takes_an_align_step_and_host_refuses_it_in_a_request() {
        let mut g = present(Role::Guest);
        let st = Step {
            step: 0,
            kind: AL,
            value: 0x21,
            screen: SCR,
        };
        g.on_step(&st);
        assert_eq!(g.next_apply(), Some(st));
        assert!(!g.is_aligned(SCR));
        assert_eq!(g.local_frame(0, None, true).apply, Some(st));
        assert_eq!(
            (g.step(), g.is_aligned(SCR), g.is_aligned(7)),
            (1, true, false)
        );
        let mut h = present(Role::Host);
        h.on_step_req(&st);
        assert_eq!(h.counters().impossible, 1);
        assert_eq!(h.next_apply(), None, "要求として持たない");
    }

    #[test]
    fn first_menu_after_enter_starts_from_the_newest_word() {
        let mut g = Selection::new(Role::Guest);
        g.enter();
        let old: Vec<u16> = (100..132).collect();
        g.on_menu(&menu(0, 0, 0, &old));
        assert_eq!(g.local_frame(0, None, true).remote, 131, "最新の語から");
        g.on_menu(&menu(0, 0, 32, &[132, 133, 134]));
        let got: Vec<u16> = (0..3)
            .map(|_| g.local_frame(0, None, true).remote)
            .collect();
        assert_eq!(got, vec![132, 133, 134]);
        let st = Step {
            step: 0,
            kind: AL,
            value: 0,
            screen: SCR,
        };
        g.on_step(&st);
        assert!(g.local_frame(0, None, true).apply.is_some());
        g.on_menu(&menu(1, 0, 0, &[7, 8, 9]));
        let got: Vec<u16> = (0..3)
            .map(|_| g.local_frame(0, None, true).remote)
            .collect();
        assert_eq!(got, vec![7, 8, 9], "step の途中から始まる形ではない");
        g.leave();
        g.enter();
        g.on_menu(&menu(1, 0, 3, &[1, 2, 3, 4]));
        assert_eq!(g.local_frame(0, None, true).remote, 4);
    }

    #[test]
    fn idle_words_are_skipped_only_while_backlogged() {
        let (r, z) = (0x80u16, 0u16);
        let mut g = present(Role::Guest);
        g.on_menu(&menu(0, 0, 0, &[z, z, z, z, z, z, z, z, r, z, z, r]));
        let got: Vec<u16> = (0..5)
            .map(|_| g.local_frame(0, None, true).remote)
            .collect();
        assert_eq!(
            got,
            vec![r, z, r, r, r],
            "先頭の 8 個と、間の 2 個のうち 1 個を飛ばす"
        );
        let mut g = present(Role::Guest);
        g.on_menu(&menu(0, 0, 0, &[r, r, r, z, r]));
        let got: Vec<u16> = (0..5)
            .map(|_| g.local_frame(0, None, true).remote)
            .collect();
        assert_eq!(got, vec![r, r, r, z, r]);
        let mut g = present(Role::Guest);
        g.on_menu(&menu(0, 0, 0, &[z]));
        assert_eq!(g.local_frame(0, None, true).remote, z);
        assert_eq!(g.build_menu().map(|m| m.ack), Some(1));
    }

    // ================= 相手のサイドの位置（キャラ選択） =================

    fn peer(s: &mut Selection) -> Option<(u8, u8, bool)> {
        s.take_peer_cursor().map(|p| (p.screen, p.cursor, p.moved))
    }

    #[test]
    fn chara_screen_needs_no_alignment() {
        let mut h = present(Role::Host);
        assert!(
            !h.align_due(SCREEN_CHARA),
            "ホストは画面 8 で合わせを出さない"
        );
        assert!(h.align_due(SCREEN_DIFFICULTY) && h.align_due(SCREEN_MAP));
        h.leave();
        let g = Selection::new(Role::Guest);
        assert!(g.is_aligned(SCREEN_CHARA), "ゲストは画面 8 で待たない");
        assert!(!g.is_aligned(SCREEN_DIFFICULTY) && !g.is_aligned(SCREEN_MAP));
    }

    #[test]
    fn peer_cursor_comes_from_the_newest_menu_of_the_same_step() {
        for role in [Role::Host, Role::Guest] {
            let mut s = present(role);
            assert_eq!(peer(&mut s), None);
            s.on_menu(&menu_at(0, 0, &[0], 5));
            assert_eq!(
                peer(&mut s),
                Some((8, 5, false)),
                "{role:?}: 最初の位置は動きではない"
            );
            s.on_menu(&menu_at(0, 1, &[0], 6));
            assert_eq!(peer(&mut s), Some((8, 6, true)), "{role:?}");
            assert_eq!(
                peer(&mut s),
                Some((8, 6, false)),
                "{role:?}: 取ったら消える"
            );
            s.on_menu(&menu_at(0, 0, &[0], 9));
            assert_eq!(peer(&mut s), Some((8, 6, false)), "{role:?}: 古い MENU");
            s.on_menu(&menu_at(0, 2, &[0], 6));
            assert_eq!(peer(&mut s), Some((8, 6, false)), "{role:?}: 同じ位置");
            let dropped = s.counters().menu_dropped;
            s.on_menu(&menu_at(1, 50, &[0], 12));
            s.on_menu(&menu_at(u16::MAX, 50, &[0], 13));
            assert_eq!(s.counters().menu_dropped, dropped + 2);
            assert_eq!(peer(&mut s), Some((8, 6, false)), "{role:?}: 違う step");
            s.on_menu(&menu(0, 0, 3, &[0]));
            assert_eq!(peer(&mut s), None, "{role:?}: 位置なしの報告");
        }
    }

    /// ランダム（Ctrl）を離した直後の1回とランダムの後の本当の移動も見る。
    #[test]
    fn moves_during_the_random_are_not_moves() {
        let mut g = present(Role::Guest);
        g.on_menu(&menu_at(0, 0, &[0], 3));
        g.on_menu(&menu_at(0, 1, &[KEY_CTRL], 3));
        assert_eq!(peer(&mut g), Some((8, 3, false)));
        g.on_menu(&menu_at(0, 2, &[KEY_CTRL], 11));
        assert_eq!(peer(&mut g), Some((8, 11, false)), "ランダムの間");
        g.on_menu(&menu_at(0, 3, &[0], 7));
        assert_eq!(
            peer(&mut g),
            Some((8, 7, false)),
            "離した後の最初の位置は、前の MENU の最後の Ctrl の結果"
        );
        g.on_menu(&menu_at(0, 4, &[0], 7));
        g.on_menu(&menu_at(0, 5, &[0, 0], 8));
        assert_eq!(peer(&mut g), Some((8, 8, true)), "ランダムの後の移動");
        // 1通に何ワードも載る（ackが遅れる）ときも前の位置の後のワードだけを見る。
        g.on_menu(&menu_at(0, 7, &[KEY_CTRL, 0, 0], 9));
        assert_eq!(peer(&mut g), Some((8, 9, false)), "前の位置の後の語に Ctrl");
        g.on_menu(&menu_at(0, 10, &[0, 0, 0], 10));
        assert_eq!(peer(&mut g), Some((8, 10, true)), "Ctrl は前の位置より前");
    }

    #[test]
    fn a_move_waits_until_it_is_taken() {
        let mut g = present(Role::Guest);
        g.on_menu(&menu_at(0, 0, &[0], 3));
        g.on_menu(&menu_at(0, 1, &[0], 4));
        g.on_menu(&menu_at(0, 2, &[0], 4));
        assert_eq!(peer(&mut g), Some((8, 4, true)));
        g.on_menu(&menu_at(0, 3, &[0], 5));
        g.on_menu(&menu(0, 0, 4, &[0]));
        g.on_menu(&menu_at(0, 5, &[0], 6));
        assert_eq!(
            peer(&mut g),
            Some((8, 6, false)),
            "位置なしを挟んだら新しく入り直したのと同じ"
        );
    }

    #[test]
    fn enter_and_screen_changes_forget_the_peer_cursor_but_a_staying_step_keeps_it() {
        let cv = |seat| chara_value(seat, false, 5);
        let mut g = present(Role::Guest);
        g.on_menu(&menu_at(0, 0, &[0], 3));
        g.on_step(&Step {
            step: 0,
            kind: D,
            value: cv(0),
            screen: SCREEN_CHARA,
        });
        assert!(g.local_frame(0, None, true).apply.is_some());
        assert_eq!(peer(&mut g), Some((8, 3, false)), "1 席の決定の後も持つ");
        g.on_menu(&menu_at(0, 1, &[0], 9));
        assert_eq!(
            peer(&mut g),
            Some((8, 3, false)),
            "前の step の MENU の位置は使わない"
        );
        g.on_menu(&menu_at(1, 0, &[0], 4));
        assert_eq!(
            peer(&mut g),
            Some((8, 4, true)),
            "新しい step の番号は 0 から"
        );
        g.on_step(&Step {
            step: 1,
            kind: D,
            value: cv(1),
            screen: SCREEN_CHARA,
        });
        assert!(g.local_frame(0, None, true).apply.is_some());
        assert_eq!(peer(&mut g), None, "2 席目の決定でマップの画面へ移った");
        g.on_menu(&menu_at(2, 0, &[0], 5));
        assert_eq!(peer(&mut g), Some((8, 5, false)));
        g.leave();
        assert_eq!(peer(&mut g), None, "選択を出た");
        g.enter();
        g.on_menu(&menu_at(2, 1, &[0], 6));
        assert_eq!(
            peer(&mut g),
            Some((8, 6, false)),
            "入り直した後の最初の位置"
        );
    }

    /// 範囲の外の位置は`CURSOR_NONE`にして送る（相手のdecodeがMENUごと捨てるため）。
    #[test]
    fn build_menu_carries_the_own_cursor() {
        let mut h = present(Role::Host);
        let m = h.build_menu().unwrap();
        assert_eq!(
            (m.screen, m.cursor, m.shared),
            (0, CURSOR_NONE, [CURSOR_NONE, 0])
        );
        h.set_own_cursor(SCREEN_CHARA, 13);
        let m = h.build_menu().unwrap();
        assert_eq!((m.screen, m.cursor), (SCREEN_CHARA, 13));
        h.set_own_cursor(SCREEN_CHARA, 16);
        assert_eq!(h.build_menu().unwrap().cursor, CURSOR_NONE);
        h.set_own_cursor(SCREEN_MAP, CURSOR_NONE);
        let m = h.build_menu().unwrap();
        assert_eq!((m.screen, m.cursor), (SCREEN_MAP, CURSOR_NONE));
    }

    // ---- 合わせの2台のモデル（カーソルを持つ） ----

    use crate::input_model::keys;
    use crate::menu_model::APPLY_CLEAR_BITS;

    /// モデルの2つのカーソル（0〜15）を合わせのvalueの1バイトに詰める・戻す。
    fn pack2(c: [u8; 2]) -> u8 {
        (c[0] & 0x0F) | (c[1] << 4)
    }

    fn unpack2(v: u8) -> [u8; 2] {
        [v & 0x0F, v >> 4]
    }

    /// カーソルの合わせの検査の1台。画面`SCR`で2つのカーソル（0〜15）を持ち、DLLの`menu_tick`と同じ順に`Selection`を呼ぶ。
    /// 方向を押した瞬間にそのサイドのカーソルを動かす（右 = +1、左 = −1）。
    /// 合わせを受けたゲストはカーソルを書き込んだtickには動かさない。
    struct CursorNode {
        sel: Selection,
        role: Role,
        my: usize,
        cur: [u8; 2],
        prev: [u16; 2],
        enter_at: u32,
        moves: Vec<(u32, u16)>,
        frame_no: u32,
        changes: Vec<(u32, [u8; 2])>,
        aligned_at: Option<u32>,
        /// 合わせが届く前にゲームへ書き込んだ入力ワードの方向・Ctrl・Shiftの数（ゲストは0であること）。
        pre_align_dirs: u32,
    }

    impl CursorNode {
        fn new(role: Role, cur: [u8; 2], enter_at: u32, moves: Vec<(u32, u16)>) -> Self {
            Self {
                sel: Selection::new(role),
                role,
                my: usize::from(role == Role::Guest),
                cur,
                prev: [0; 2],
                enter_at,
                moves,
                frame_no: 0,
                changes: Vec::new(),
                aligned_at: None,
                pre_align_dirs: 0,
            }
        }
    }

    impl Node for CursorNode {
        type Msg = Message;

        fn frame(&mut self, now: u32, _press: Pr, out: &mut Vec<Message>) {
            if !self.sel.is_active() {
                if now < self.enter_at || self.frame_no > 0 {
                    return;
                }
                self.sel.enter();
            }
            self.frame_no += 1;
            let human = self
                .moves
                .iter()
                .find(|m| m.0 == self.frame_no)
                .map_or(0, |m| m.1);
            let aligned = self.sel.is_aligned(SCR);
            let mute = self.role == Role::Guest && !aligned;
            let local = if mute { 0 } else { human };
            let press = (self.role == Role::Host
                && self.sel.align_due(SCR)
                && local & APPLY_CLEAR_BITS == 0)
                .then_some(Press {
                    kind: AL,
                    value: pack2(self.cur),
                    screen: SCR,
                });
            let fo = self.sel.local_frame(local, press, true);
            let remote = if mute { 0 } else { fo.remote };
            let mut words = [0u16; 2];
            words[self.my] = local;
            words[1 - self.my] = remote;
            if let Some(st) = fo.apply {
                assert_eq!(st.kind, AL, "この模型は合わせしか入れない");
                self.aligned_at = self.aligned_at.or(Some(now));
                if self.role == Role::Guest {
                    let [a, b] = unpack2(st.value);
                    self.cur = [a, b];
                    words = [0; 2];
                }
            } else if !aligned && words.iter().any(|w| w & APPLY_CLEAR_BITS != 0) {
                self.pre_align_dirs += 1;
            }
            let before = self.cur;
            for (s, w) in words.iter().enumerate() {
                let edge = w & !self.prev[s];
                if edge & keys::RIGHT != 0 {
                    self.cur[s] = (self.cur[s] + 1) % 16;
                }
                if edge & keys::LEFT != 0 {
                    self.cur[s] = (self.cur[s] + 15) % 16;
                }
                self.prev[s] = *w;
            }
            if self.cur != before || fo.apply.is_some() && self.role == Role::Guest {
                self.changes.push((now, self.cur));
            }
            if let Some(m) = self.sel.build_menu() {
                out.push(Message::Menu(m));
            }
        }

        fn recv(&mut self, _now: u32, m: Message, _out: &mut Vec<Message>) {
            match m {
                Message::Menu(x) => self.sel.on_menu(&x),
                Message::StepReq(x) => self.sel.on_step_req(&x),
                Message::Step(x) => self.sel.on_step(&x),
                _ => {}
            }
        }

        fn tick(&mut self, now: u32, out: &mut Vec<Message>) {
            let o = self.sel.poll_send(now);
            out.extend([o.step, o.select].into_iter().flatten());
        }

        fn cur_step(&self) -> u16 {
            self.sel.step()
        }

        fn label(m: &Message) -> (Kind, u16) {
            NewNode::label(m)
        }
    }

    fn no_presses(_: Role, _: u32, _: u16) -> Pr {
        None
    }

    fn fixed(delay: u32) -> impl FnMut(Ctx) -> Vec<u32> {
        move |_| vec![delay]
    }

    #[test]
    fn cursors_meet_at_the_hosts_values_when_both_enter() {
        for delay in [1u32, 16, 40] {
            let mut h = CursorNode::new(Role::Host, [3, 8], 0, vec![]);
            let mut g = CursorNode::new(Role::Guest, [5, 10], 0, vec![]);
            let cfg = Cfg { end: 600, ..CFG };
            run(&mut h, &mut g, &cfg, &mut fixed(delay), &mut no_presses);
            assert_eq!(h.cur, [3, 8], "ホストは自分の値のまま（片道 {delay}）");
            assert_eq!(g.cur, [3, 8], "ゲストがホストの値へ寄る（片道 {delay}）");
            assert!(g.aligned_at.is_some() && h.aligned_at.is_some());
            assert_eq!(g.pre_align_dirs, 0);
        }
    }

    #[test]
    fn host_moves_before_the_guest_arrives_and_both_move_after() {
        for delay in [1u32, 16, 40] {
            let host_moves = vec![
                (3, keys::RIGHT),
                (8, keys::RIGHT),
                (12, keys::RIGHT),
                (18, keys::LEFT),
                (90, keys::LEFT),
                (100, keys::LEFT),
            ];
            let guest_moves = vec![(60, keys::RIGHT), (70, keys::RIGHT)];
            let mut h = CursorNode::new(Role::Host, [3, 8], 0, host_moves);
            let mut g = CursorNode::new(Role::Guest, [5, 10], 500, guest_moves);
            let cfg = Cfg { end: 3000, ..CFG };
            run(&mut h, &mut g, &cfg, &mut fixed(delay), &mut no_presses);
            assert_eq!(h.cur, [3, 10], "ホスト（片道 {delay}）");
            assert_eq!(g.cur, h.cur, "ゲスト（片道 {delay}）");
        }
    }

    #[test]
    fn a_guest_that_enters_first_and_moves_meets_the_host_when_it_arrives() {
        for delay in [1u32, 16, 40] {
            let guest_moves = vec![(3, keys::LEFT), (8, keys::LEFT), (12, keys::LEFT)];
            let mut h = CursorNode::new(Role::Host, [3, 8], 500, vec![]);
            let mut g = CursorNode::new(Role::Guest, [5, 10], 0, guest_moves);
            let cfg = Cfg { end: 1500, ..CFG };
            run(&mut h, &mut g, &cfg, &mut fixed(delay), &mut no_presses);
            assert_eq!(g.pre_align_dirs, 0, "ゲストは合わせの前に方向を入れない");
            assert_eq!(
                g.changes.first().map(|c| c.1),
                Some([3, 8]),
                "ゲストのカーソルは、最初の変化が合わせの値（自分の動きでは変わらない。片道 {delay}）"
            );
            assert_eq!((h.cur, g.cur), ([3, 8], [3, 8]), "片道 {delay}");
        }
    }

    #[test]
    fn a_late_guest_sees_the_hosts_move_within_a_few_frames() {
        for delay in [1u32, 16, 40] {
            // ホストは右・左を30回ずつ（溜まるワードを32より多くする）。
            let mut host_moves: Vec<(u32, u16)> = (0..60)
                .map(|i| (3 + 3 * i, if i % 2 == 0 { keys::RIGHT } else { keys::LEFT }))
                .collect();
            host_moves.push((120, keys::RIGHT));
            let mut h = CursorNode::new(Role::Host, [3, 8], 0, host_moves);
            let mut g = CursorNode::new(Role::Guest, [5, 10], 1000, vec![]);
            let cfg = Cfg { end: 3000, ..CFG };
            run(&mut h, &mut g, &cfg, &mut fixed(delay), &mut no_presses);
            assert_eq!(g.cur, h.cur, "揃う（片道 {delay}）");
            let host_last = h.changes.last().expect("ホストが動いた").0;
            let guest_last = g.changes.last().expect("ゲストが動いた").0;
            assert!(guest_last >= host_last);
            let bound = delay + 16 + 8 + 16;
            assert!(
                guest_last - host_last <= bound,
                "ゲストの見え方が遅れている: {} ms（片道 {delay}、上限 {bound}）",
                guest_last - host_last
            );
        }
    }

    #[test]
    fn random_runs_end_with_equal_cursors() {
        // 調べたい場面が実際に起きた回数。0なら何も検証できていない。
        let (mut host_before, mut guest_after, mut host_after) = (0u32, 0u32, 0u32);
        for seed in 0..300u64 {
            let mut rng = Rng(seed ^ 0xC0FFEE);
            let cfg = random_cfg(&mut rng, RANDOM_END);
            let mk = |rng: &mut Rng, n: u32| -> Vec<(u32, u16)> {
                let mut frames: Vec<u32> = (0..n).map(|_| 1 + rng.below(120)).collect();
                frames.sort_unstable();
                frames.dedup();
                frames
                    .into_iter()
                    .map(|f| {
                        let w = match rng.below(3) {
                            0 => keys::RIGHT,
                            1 => keys::LEFT,
                            _ => keys::SHIFT,
                        };
                        (f, w)
                    })
                    .collect()
            };
            let hm = mk(&mut rng, 25);
            let gm = mk(&mut rng, 25);
            let hc = [rng.below(16) as u8, rng.below(16) as u8];
            let gc = [rng.below(16) as u8, rng.below(16) as u8];
            let mut h = CursorNode::new(Role::Host, hc, rng.below(400), hm);
            let mut g = CursorNode::new(Role::Guest, gc, rng.below(400), gm);
            run(
                &mut h,
                &mut g,
                &cfg,
                &mut chaos_faults(seed),
                &mut no_presses,
            );
            assert_eq!(g.pre_align_dirs, 0, "seed {seed}");
            assert!(
                h.aligned_at.is_some() && g.aligned_at.is_some(),
                "seed {seed}: 合わせが入らない"
            );
            assert_eq!(h.cur, g.cur, "seed {seed}: 最後にカーソルが分かれた");
            let t = g.aligned_at.unwrap_or(0);
            host_before += u32::from(h.changes.iter().any(|c| c.0 < t));
            guest_after += u32::from(g.changes.iter().skip(1).any(|c| c.0 > t));
            host_after += u32::from(h.changes.iter().any(|c| c.0 > t));
        }
        eprintln!(
            "合わせの乱数の実行 (300 seed): 合わせの前にホストが動いた {host_before}、合わせの後にゲストが動いた {guest_after}、合わせの後にホストが動いた {host_after}"
        );
        assert!(host_before > 30 && guest_after > 100 && host_after > 100);
    }

    // ================= 同じ画面に残るstepをまたぐ相手の入力ワード =================

    use crate::menu_model::{SCREEN_CHARA, SCREEN_DIFFICULTY, SCREEN_MAP, chara_value};

    /// ゲストにSTEPを`steps`（kind, value, screen）の順に渡し、その後の相手の入力ワードを見る。
    /// 各STEPの前に今のstepのワード0x10を1つ届け、最後のSTEPの後に前のstepのワード0x11を遅れて届ける。
    /// 戻り値: 最後のSTEPの後の2フレームの相手の入力ワードと、遅れたワードで`menu_dropped`が増えたかどうか。
    fn after_last_step(steps: &[(StepKind, u8, u8)]) -> ([u16; 2], bool) {
        let mut g = present(Role::Guest);
        let mut last = 0u16;
        for (i, &(kind, value, screen)) in steps.iter().enumerate() {
            let step = i as u16;
            g.on_menu(&menu(step, 0, 0, &[0x10]));
            g.on_step(&Step {
                step,
                kind,
                value,
                screen,
            });
            let fo = g.local_frame(0, None, true);
            assert!(fo.apply.is_some(), "{steps:?} の {i} 番目が入らない");
            last = step;
        }
        let dropped = g.counters().menu_dropped;
        g.on_menu(&menu(last, 0, 1, &[0x11]));
        let a = g.local_frame(0, None, true).remote;
        let b = g.local_frame(0, None, true).remote;
        ([a, b], g.counters().menu_dropped > dropped)
    }

    #[test]
    fn only_steps_that_stay_on_the_screen_carry_the_old_words() {
        let cv = |seat| chara_value(seat, false, 5);
        let (c8, c7, c16) = (SCREEN_CHARA, SCREEN_DIFFICULTY, SCREEN_MAP);
        let stays: &[&[(StepKind, u8, u8)]] = &[
            &[(D, cv(0), c8)],
            &[(D, cv(1), c8)],
            &[(D, cv(1), c8), (C, cv(1), c8)],
            &[(D, 2, c7), (D, cv(0), c8)],
            &[(C, 0, c16), (D, cv(1), c8)],
        ];
        for steps in stays {
            assert_eq!(
                after_last_step(steps),
                ([0x11, 0x11], false),
                "同じ画面に残る: {steps:?}"
            );
        }
        let moves: &[&[(StepKind, u8, u8)]] = &[
            &[(D, cv(0), c8), (D, cv(1), c8)],
            &[(C, cv(0), c8)],
            &[(D, 2, c7)],
            &[(C, 0, c16)],
            &[(StepKind::Align, 0x21, c8)],
            &[(D, cv(0), 0)],
            &[(D, 2, c7), (D, cv(0), c16)],
            &[(D, 2, c7), (D, cv(0), c16), (D, cv(1), c8)],
        ];
        for steps in moves {
            assert_eq!(
                after_last_step(steps),
                ([0, 0], true),
                "画面が移る: {steps:?}"
            );
        }
    }

    #[test]
    fn carried_words_are_passed_once_and_in_order() {
        let (a, b, c, d, e, f, x) = (0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6, 0x99);
        let mut g = present(Role::Guest);
        g.on_menu(&menu(0, 0, 0, &[a, b]));
        g.on_step(&Step {
            step: 0,
            kind: D,
            value: chara_value(1, false, 2),
            screen: SCREEN_CHARA,
        });
        let fo = g.local_frame(0, None, true);
        assert_eq!((fo.remote, fo.apply.is_some()), (a, true));
        let mut got = Vec::new();
        g.on_menu(&menu(0, 0, 0, &[a, b, c])); // 重複と新しいワード
        g.on_menu(&menu(0, 0, 2, &[c])); // 重複だけ
        got.push(g.local_frame(0, None, true).remote);
        got.push(g.local_frame(0, None, true).remote);
        g.on_menu(&menu(0, 0, 1, &[b, c, d])); // 重なり
        g.on_menu(&menu(1, 0, 0, &[e, f])); // 新しいstep
        got.push(g.local_frame(0, None, true).remote);
        got.push(g.local_frame(0, None, true).remote);
        let dropped = g.counters().menu_dropped;
        g.on_menu(&menu(0, 0, 0, &[a, b, c, d, x])); // 新しいワードを渡し始めた後の前のstepのワード
        assert_eq!(g.counters().menu_dropped, dropped + 1);
        got.push(g.local_frame(0, None, true).remote);
        got.push(g.local_frame(0, None, true).remote);
        assert_eq!(got, vec![b, c, d, e, f, f]);
        assert_eq!(g.build_menu().map(|m| m.ack), Some(2));
    }

    type WordRec = (u32, u16, u32, u16);

    /// 同じ画面に残るstepの検査の1台。キャラ選択（画面8）から始め、毎フレーム台本のワードを積む。押下は自分の画面のモデルから作る。
    /// 受ける側が渡すワードの並びが送った側の並びと同じで、画面の区切りをまたがないことを検証する。
    struct ScreenNode {
        sel: Selection,
        seat: usize,
        model: Model,
        seg: u32,
        frame_no: u32,
        word: Box<dyn Fn(u32) -> u16>,
        auto: bool,
        /// 自分の入力ワード。stepは相手がその入力ワードを受け取るstep（同じ画面に残る押下を書き込んだフレームの入力ワードは次のstep）。
        sent: Vec<WordRec>,
        /// 相手の入力ワード。stepはゲームへ渡したフレームの（押下を入れる前の）step。
        got: Vec<WordRec>,
        log: Vec<Entry>,
        applied_at: Vec<u32>,
        stays: u32,
        moves: u32,
    }

    impl ScreenNode {
        fn new(role: Role, word: Box<dyn Fn(u32) -> u16>, auto: bool) -> Self {
            Self {
                sel: Selection::new(role),
                seat: usize::from(role == Role::Guest),
                model: Model::new(SCREEN_CHARA),
                seg: 0,
                frame_no: 0,
                word,
                auto,
                sent: Vec::new(),
                got: Vec::new(),
                log: Vec::new(),
                applied_at: Vec::new(),
                stays: 0,
                moves: 0,
            }
        }

        /// でたらめな実行の押下。キャラ選択では自分のサイドが未決定なら決定し、決定済みなら取り消す。マップではキャンセルを押す。
        /// 選択を出る押下と、未決定のサイドでのキャンセル（難易度へ戻る）は出さない。
        fn auto_kind(&self) -> Option<StepKind> {
            match self.model.screen() {
                SCREEN_CHARA if self.model.decided(self.seat).is_some() => Some(C),
                SCREEN_CHARA => Some(D),
                SCREEN_MAP => Some(C),
                _ => None,
            }
        }
    }

    impl Node for ScreenNode {
        type Msg = Message;

        fn frame(&mut self, now: u32, press: Pr, out: &mut Vec<Message>) {
            if !self.sel.is_active() {
                if self.frame_no > 0 {
                    return;
                }
                self.sel.enter();
            }
            self.frame_no += 1;
            let w = (self.word)(self.frame_no);
            let screen = self.model.screen();
            let kind = match press {
                Some(_) if self.auto => self.auto_kind(),
                Some((k, _)) => Some(k),
                None => None,
            };
            let press = kind.map(|kind| Press {
                kind,
                value: if screen == SCREEN_CHARA {
                    chara_value(self.seat, false, (self.frame_no % 16) as u8)
                } else {
                    0
                },
                screen,
            });
            let s = self.sel.step();
            let seg = self.seg;
            let fo = self.sel.local_frame(w, press, true);
            self.got.push((now, s, seg, fo.remote));
            let mut word_step = s;
            if let Some(st) = fo.apply {
                let outcome = self
                    .model
                    .apply(&st)
                    .expect("両者は同じ順に STEP を入れるので、模型と食い違わない");
                if outcome == Outcome::Stay
                    && st.kind != StepKind::Align
                    && self.model.screen() == screen
                {
                    word_step = s + 1;
                    self.stays += 1;
                } else {
                    self.seg += 1;
                    self.moves += 1;
                }
                self.log.push((st.step, st.kind, st.value));
                self.applied_at.push(now);
            }
            self.sent.push((now, word_step, seg, w));
            if let Some(m) = self.sel.build_menu() {
                out.push(Message::Menu(m));
            }
        }

        fn recv(&mut self, _now: u32, m: Message, _out: &mut Vec<Message>) {
            match m {
                Message::Menu(x) => self.sel.on_menu(&x),
                Message::StepReq(x) => self.sel.on_step_req(&x),
                Message::Step(x) => self.sel.on_step(&x),
                _ => {}
            }
        }

        fn tick(&mut self, now: u32, out: &mut Vec<Message>) {
            let o = self.sel.poll_send(now);
            out.extend([o.step, o.select].into_iter().flatten());
        }

        fn cur_step(&self) -> u16 {
            self.sel.step()
        }

        fn label(m: &Message) -> (Kind, u16) {
            NewNode::label(m)
        }
    }

    fn edges(recs: &[WordRec], bit: u16) -> usize {
        let mut prev = 0u16;
        let mut n = 0;
        for &(.., w) in recs {
            if w & bit != 0 && prev & bit == 0 {
                n += 1;
            }
            prev = w;
        }
        n
    }

    /// 相手の入力ワードで`bit`が立った最初と最後の間に、`bit`の立っていないフレームがあるかどうか。
    fn has_gap(recs: &[WordRec], bit: u16) -> bool {
        let on: Vec<bool> = recs.iter().map(|r| r.3 & bit != 0).collect();
        match (on.iter().position(|&x| x), on.iter().rposition(|&x| x)) {
            (Some(a), Some(b)) => on[a..=b].iter().any(|&x| !x),
            _ => false,
        }
    }

    fn late_words(sender: &ScreenNode, s: u16, at: u32) -> usize {
        sender.sent.iter().filter(|r| r.1 == s && r.0 > at).count()
    }

    const UP: u16 = keys::UP;

    #[test]
    fn a_held_direction_across_a_one_seat_decision_presses_once() {
        for delay in [1u32, 10, 16, 40, 100] {
            let hold = |f: u32| if (10..=60).contains(&f) { UP } else { 0 };
            let mut h = ScreenNode::new(Role::Host, Box::new(hold), false);
            let mut g = ScreenNode::new(Role::Guest, Box::new(hold), false);
            let mut presses = |r: Role, t: u32, _: u16| match (r, t) {
                (Role::Host, 320) => Some((D, 0)),
                _ => None,
            };
            let cfg = Cfg { end: 2000, ..CFG };
            run(&mut h, &mut g, &cfg, &mut fixed(delay), &mut presses);
            assert_eq!(h.log.len(), 1, "片道 {delay}");
            check_logs(&h.log, &g.log, true).unwrap();
            assert_eq!((h.stays, g.stays), (1, 1), "同じ画面に残る step");
            assert_eq!(edges(&g.sent, UP), 1);
            assert_eq!(
                edges(&h.got, UP),
                1,
                "ホストが見るゲストの上（片道 {delay}）"
            );
            assert!(
                !has_gap(&h.got, UP),
                "ホストが見るゲストの上に空き（片道 {delay}）"
            );
            assert_eq!(edges(&h.sent, UP), 1);
            assert_eq!(
                edges(&g.got, UP),
                1,
                "ゲストが見るホストの上（片道 {delay}）"
            );
            assert!(
                !has_gap(&g.got, UP),
                "ゲストが見るホストの上に空き（片道 {delay}）"
            );
            if delay >= 16 {
                assert!(late_words(&g, 0, h.applied_at[0]) > 0, "片道 {delay}");
            }
        }
    }

    #[test]
    fn taps_around_a_step_that_stays_on_the_screen_are_not_lost() {
        type Script = fn(Role, u32) -> Pr;
        let host_decides: Script = |r, t| (r == Role::Host && t == 320).then_some((D, 0));
        let guest_decides: Script = |r, t| (r == Role::Guest && t == 328).then_some((D, 0));
        let host_decides_and_cancels: Script = |r, t| match (r, t) {
            (Role::Host, 320) => Some((D, 0)),
            (Role::Host, 800) => Some((C, 0)),
            _ => None,
        };
        for (name, script, steps) in [
            ("ホストの決定", host_decides, 1usize),
            ("ゲストの決定", guest_decides, 1),
            ("ホストの決定と取り消し", host_decides_and_cancels, 2),
        ] {
            for delay in [1u32, 10, 16, 40, 100] {
                let tap = |f: u32| {
                    if (14..=70).contains(&f) && f.is_multiple_of(2) {
                        UP
                    } else {
                        0
                    }
                };
                let mut h = ScreenNode::new(Role::Host, Box::new(tap), false);
                let mut g = ScreenNode::new(Role::Guest, Box::new(tap), false);
                let mut presses = |r: Role, t: u32, _: u16| script(r, t);
                let cfg = Cfg { end: 2000, ..CFG };
                run(&mut h, &mut g, &cfg, &mut fixed(delay), &mut presses);
                let at = format!("{name}・片道 {delay}");
                assert_eq!(h.log.len(), steps, "{at}");
                check_logs(&h.log, &g.log, true).unwrap();
                assert_eq!(
                    (h.stays, g.stays, h.moves),
                    (steps as u32, steps as u32, 0),
                    "{at}"
                );
                assert_eq!(edges(&g.sent, UP), 29);
                assert_eq!(edges(&h.got, UP), 29, "ホストが見るゲストの押下（{at}）");
                assert_eq!(edges(&g.got, UP), 29, "ゲストが見るホストの押下（{at}）");
            }
        }
    }

    #[test]
    fn random_runs_pass_carried_words_once_in_order_within_a_screen() {
        let unique = |f: u32| 0x8000 | (f & 0x7FFF) as u16;
        let (mut words, mut carried, mut stays, mut moves) = (0usize, 0usize, 0u32, 0u32);
        for seed in 0..300u64 {
            let mut rng = Rng(seed ^ 0x0A0B_0C0D);
            let cfg = random_cfg(&mut rng, RANDOM_END);
            let mut h = ScreenNode::new(Role::Host, Box::new(unique), true);
            let mut g = ScreenNode::new(Role::Guest, Box::new(unique), true);
            run(
                &mut h,
                &mut g,
                &cfg,
                &mut chaos_faults(seed),
                &mut chaos_presses(seed),
            );
            if let Err(e) = check_logs(&h.log, &g.log, true) {
                panic!("seed {seed}: {e}");
            }
            for (who, sender, receiver) in [("host ← guest", &g, &h), ("guest ← host", &h, &g)]
            {
                match stream_ok(&sender.sent, &receiver.got) {
                    Ok((n, c)) => {
                        words += n;
                        carried += c;
                    }
                    Err(e) => panic!("seed {seed} {who}: {e}"),
                }
            }
            stays += h.stays;
            moves += h.moves;
        }
        eprintln!(
            "同じ画面に残る step の乱数の実行 (300 seed): 確かめた語 {words}、前の step から続けて渡した語 {carried}、同じ画面に残る step {stays}、画面が移る step {moves}"
        );
        assert!(words > 50_000 && carried > 5_000 && stays > 1_000 && moves > 1_000);
    }

    /// ゲームへ渡した相手の入力ワードが、送った順のとおりで、送ったときと同じ画面の区切りの中で渡されたかを検証する。0と直前のワードの繰り返しは除く。
    /// 戻り値: （検証したワードの数, 前のstepのワードを次のstepで渡した数）
    fn stream_ok(sent: &[WordRec], got: &[WordRec]) -> Result<(usize, usize), String> {
        let at: HashMap<u16, (usize, u16, u32)> = sent
            .iter()
            .enumerate()
            .map(|(i, &(_, s, seg, w))| (w, (i, s, seg)))
            .collect();
        let (mut last, mut prev, mut n, mut carried) = (None::<usize>, 0u16, 0usize, 0usize);
        for &(t, rs, rseg, w) in got {
            if w == 0 || w == prev {
                prev = w;
                continue;
            }
            prev = w;
            let Some(&(i, s, seg)) = at.get(&w) else {
                return Err(format!("{t} ms の語 {w:#06x} を送り手は積んでいない"));
            };
            if last.is_some_and(|l| i <= l) {
                return Err(format!("{t} ms の語 {w:#06x} で順が戻った / 2 度渡した"));
            }
            if seg != rseg {
                return Err(format!(
                    "{t} ms の語 {w:#06x} は区切り {seg} の語なのに、区切り {rseg} で渡した"
                ));
            }
            last = Some(i);
            n += 1;
            if rs > s {
                carried += 1;
            }
        }
        Ok((n, carried))
    }
}
