//! 一覧の2つの画面の操作と描画。
//! - 観戦の「ランダムマッチ」の一覧（`watch_*`）: 進行中のランダムマッチから観戦する試合を選ぶ
//! - ルーム名ごとの一覧（`lobby_*`）: 同じルーム名の待機中の人と試合中のペアから対戦する相手か観戦する試合を選ぶ
//!
//! 一覧の中身は呼び手が毎tick渡す。カーソルの位置は毎回一覧の中身から計算し直す（`watch_view`・`lobby_view`）。
//! `tick`と`render`が同じ計算を使うので一覧が入れ替わっても見えているカーソルと決定する行がずれない。

use super::LineBuf;
use super::status::cells_of;
use super::{
    Cmd, EditFor, LOBBY_NONE_NAME_MAX, LobbyKind, LobbySel, Menu, MenuRows, State, TickOut,
    WATCH_NAME_CELLS, WATCH_VISIBLE, WatchSel, push_more,
};
use super::{
    T_BACK, T_KEYS_LOBBY_BACK, T_KEYS_LOBBY_CREATE, T_KEYS_LOBBY_JOIN, T_KEYS_WATCH,
    T_LOBBY_CREATE, T_LOBBY_GONE, T_LOBBY_NO_WATCH, T_LOBBY_NONE_CLOSE, T_LOBBY_NONE_OPEN,
    T_LOBBY_WAITING, T_RANDOM, T_ROOM, T_SPECTATE, T_WATCH_DASH, T_WATCH_EMPTY, T_WATCH_FAILED,
    T_WATCH_LOADING, T_WATCH_MORE_DOWN, T_WATCH_MORE_UP, T_WATCH_VS,
};
use crate::input_model::keys;
use crate::lang::Lang;
use crate::lobby::{LobbyRoom, LobbyRow, LobbySnapshot};
use crate::menu_model::{CANCEL_BITS, DECIDE_BITS};
use crate::room_input::RoomBuf;
use crate::ui_layout::RowStyle;
use crate::watch_list::{ListStatus, WATCH_NAME_MAX, WatchRow, WatchSnapshot};

impl Menu {
    /// 観戦の「ランダムマッチ」の一覧の画面かどうか。呼び手はtrueの間だけサーバーの一覧へ接続し、届いた一覧を`tick_with`と`render_with`へ渡す。
    pub fn wants_watch_list(&self) -> bool {
        self.state == State::WatchList
    }

    pub(super) fn begin_watch_list(&mut self) {
        self.state = State::WatchList;
        self.watch_sel = WatchSel::Auto;
        self.watch_top = 0;
    }

    /// カーソルの位置と表示の先頭の行。カーソルが行数と同じ値なら「もどる」を指す。
    fn watch_view(&self, rows: &[WatchRow]) -> (usize, usize) {
        let n = rows.len();
        let cursor = match self.watch_sel {
            WatchSel::Back => n,
            WatchSel::Row(h) => rows
                .iter()
                .position(|r| r.hash == h)
                .unwrap_or_else(|| watch_first_selectable(rows)),
            WatchSel::Auto => watch_first_selectable(rows),
        };
        (cursor, list_top(n, cursor, self.watch_top))
    }

    /// 一覧の画面の行を作る。上から題・一覧・「もどる」・キーの説明。
    pub(super) fn render_watch_list(&self, rows: &mut MenuRows, watch: &WatchSnapshot) {
        let lang = self.lang;
        let list = watch.rows();
        let n = list.len();
        let (cursor, top) = self.watch_view(list);
        rows.next(RowStyle::Title)
            .push_str(T_SPECTATE.get(lang))
            .push_str(T_WATCH_DASH.get(lang))
            .push_str(T_RANDOM.get(lang));
        if n == 0 {
            match watch.status {
                ListStatus::Loading => rows.note(RowStyle::Hint, T_WATCH_LOADING.get(lang)),
                ListStatus::Ready => rows.note(RowStyle::Hint, T_WATCH_EMPTY.get(lang)),
                ListStatus::Failed => rows.note(RowStyle::Warn, T_WATCH_FAILED.get(lang)),
            }
        } else {
            push_list(
                rows,
                lang,
                list,
                (cursor, top),
                |r| !r.is_full(),
                watch_row_text,
            );
        }
        rows.next(RowStyle::GapMedium);
        rows.item(cursor == n, RowStyle::Normal)
            .push_str(T_BACK.get(lang));
        rows.next(RowStyle::GapMedium);
        rows.next(RowStyle::Hint).push_str(T_KEYS_WATCH.get(lang));
    }

    /// 一覧の画面を1 tick進める。↑↓ は満員でない行と「もどる」だけを回る。
    pub(super) fn tick_watch_list(&mut self, pressed: u16, rows: &[WatchRow], out: &mut TickOut) {
        let n = rows.len();
        let (cursor, top) = self.watch_view(rows);
        self.watch_top = top;
        // 動かすまでは一覧が変わっても選べる最初の行を指し続ける。動かした後は行の中身で覚える。
        let sel_of = |idx: usize| match rows.get(idx) {
            Some(r) => WatchSel::Row(r.hash),
            None => WatchSel::Back,
        };
        if pressed & CANCEL_BITS != 0 {
            self.state = State::Open;
            return;
        }
        if pressed & (keys::UP | keys::DOWN) != 0 {
            // 同時に押したら ↑ を優先する。
            let to = list_step(n + 1, cursor, pressed & keys::UP == 0, |i| {
                rows.get(i).is_none_or(|r| !r.is_full())
            });
            self.watch_sel = sel_of(to);
            self.watch_top = self.watch_view(rows).1;
        } else if pressed & DECIDE_BITS != 0 {
            match rows.get(cursor) {
                // カーソルを合わせた後に満員になった行。決定しても何も起きない。
                Some(r) if r.is_full() => {}
                Some(r) => {
                    out.cmd = Some(Cmd::SpectateListed(*r));
                    self.state = State::Open;
                }
                None => self.state = State::Open,
            }
        }
    }

    /// ルーム名ごとの一覧の画面なら打ったルーム名と対戦・観戦の別を返す。
    /// 呼び手は`Some`の間だけそのルーム名の一覧へ接続し、届いた一覧を`tick_with`と`render_with`へ渡す。
    pub fn wants_lobby(&self) -> Option<(RoomBuf, LobbyKind)> {
        (self.state == State::Lobby).then_some((self.lobby_name, self.lobby_kind))
    }

    /// 選んだ相手のルームに入れなかったとき（相手が先に別の人と入った・自分がhostになった）に一覧の画面へ戻す。
    /// 画面の上に警告を1行出す。カーソルを動かすか画面を出ると消える。
    /// 効くのは一覧の画面で`Cmd::LobbyJoin`を返した後、入口のメニューが開いている間だけ。
    pub fn return_to_lobby(&mut self) {
        if self.state == State::Open && self.use_lobby && !self.lobby_name.is_empty() {
            self.state = State::Lobby;
            self.lobby_seen = true;
            self.lobby_gone = true;
        }
    }

    pub(super) fn begin_lobby(&mut self, for_: EditFor, name: RoomBuf) {
        self.state = State::Lobby;
        self.lobby_kind = if for_ == EditFor::Spectate {
            LobbyKind::Watch
        } else {
            LobbyKind::Play
        };
        self.lobby_name = name;
        self.lobby_sel = LobbySel::Auto;
        self.lobby_top = 0;
        self.lobby_seen = false;
        self.lobby_gone = false;
        // ルーム名の入力を決定したEnterは入力ワードにも遅れて届く。最初の行を決定してしまわないようキーが全部離れるまで押下を無視する。
        self.quiet = Some(0);
    }

    fn leave_lobby(&mut self) {
        self.state = State::Open;
        self.lobby_gone = false;
    }

    /// 一覧の画面に出す行。読み込み中と失敗の間は空にする。
    /// 観戦で試合中のペアがないときも空にする。待機中の行は観戦では選べないので待機中の行だけの一覧は見せない。
    fn lobby_shown<'a>(&self, snap: &'a LobbySnapshot) -> &'a [LobbyRow] {
        let rows = snap.rows();
        let any_play = rows.iter().any(|r| matches!(r, LobbyRow::Play(_)));
        if snap.status != ListStatus::Ready || (self.lobby_kind == LobbyKind::Watch && !any_play) {
            &[]
        } else {
            rows
        }
    }

    /// 「対戦を募集する」を出すかどうか。対戦で一覧が届いているときだけ出す。
    fn lobby_has_create(&self, snap: &LobbySnapshot) -> bool {
        self.lobby_kind == LobbyKind::Play && snap.status == ListStatus::Ready
    }

    /// カーソルの位置と表示の先頭の行。位置は行・「対戦を募集する」・「もどる」の順に数える。
    fn lobby_view(&self, snap: &LobbySnapshot) -> LobbyView {
        let rows = self.lobby_shown(snap);
        let n = rows.len();
        let create = self.lobby_has_create(snap);
        let back = n + usize::from(create);
        let first = rows
            .iter()
            .position(|r| lobby_row_ok(self.lobby_kind, self.own_lobby, r))
            .unwrap_or(if create { n } else { back });
        let cursor = match self.lobby_sel {
            LobbySel::Auto => first,
            LobbySel::Back => back,
            LobbySel::Create if create => n,
            LobbySel::Create => first,
            LobbySel::Wait(room) => rows
                .iter()
                .position(|r| matches!(r, LobbyRow::Wait(w) if w.room == room))
                .unwrap_or(first),
            LobbySel::Play(h) => rows
                .iter()
                .position(|r| matches!(r, LobbyRow::Play(p) if p.row.hash == h))
                .unwrap_or(first),
        };
        LobbyView {
            cursor,
            top: list_top(n, cursor, self.lobby_top),
            n,
            create,
        }
    }

    /// 一覧の画面の行を作る。上から題・警告・一覧・「対戦を募集する」・「もどる」・キーの説明。
    pub(super) fn render_lobby(&self, rows: &mut MenuRows, snap: &LobbySnapshot) {
        let lang = self.lang;
        let list = self.lobby_shown(snap);
        let v = self.lobby_view(snap);
        let title = rows.next(RowStyle::Title);
        if self.lobby_kind == LobbyKind::Watch {
            title
                .push_str(T_SPECTATE.get(lang))
                .push_str(T_WATCH_DASH.get(lang));
        }
        title
            .push_str(T_ROOM.get(lang))
            .push_str(T_WATCH_DASH.get(lang))
            .push_str(self.lobby_name.as_str());
        if self.lobby_gone {
            rows.note(RowStyle::Warn, T_LOBBY_GONE.get(lang));
        }
        if v.n == 0 {
            match snap.status {
                ListStatus::Loading => rows.note(RowStyle::Hint, T_WATCH_LOADING.get(lang)),
                ListStatus::Failed => rows.note(RowStyle::Warn, T_WATCH_FAILED.get(lang)),
                ListStatus::Ready if self.lobby_kind == LobbyKind::Watch => {
                    // 32文字のルーム名だと英語の文が枠に収まらないので切る。ルーム名はASCIIだけなのでバイト位置で切ってよい。
                    let name = self.lobby_name.as_str();
                    let shown = name.get(..LOBBY_NONE_NAME_MAX).unwrap_or(name);
                    let line = rows.next(RowStyle::Hint);
                    line.push_str("  ")
                        .push_str(T_LOBBY_NONE_OPEN.get(lang))
                        .push_str(shown);
                    if shown.len() < name.len() {
                        line.push_str("...");
                    }
                    line.push_str(T_LOBBY_NONE_CLOSE.get(lang));
                }
                ListStatus::Ready => {}
            }
        } else {
            let ok = |r: &LobbyRow| lobby_row_ok(self.lobby_kind, self.own_lobby, r);
            push_list(rows, lang, list, (v.cursor, v.top), ok, lobby_row_text);
        }
        rows.next(RowStyle::GapMedium);
        if v.create {
            rows.item(v.cursor == v.n, RowStyle::Normal)
                .push_str(T_LOBBY_CREATE.get(lang));
        }
        rows.item(v.cursor == v.n + usize::from(v.create), RowStyle::Normal)
            .push_str(T_BACK.get(lang));
        rows.next(RowStyle::GapMedium);
        let keys = match list.get(v.cursor) {
            Some(LobbyRow::Wait(_)) => T_KEYS_LOBBY_JOIN,
            Some(LobbyRow::Play(_)) => T_KEYS_WATCH,
            None if v.create && v.cursor == v.n => T_KEYS_LOBBY_CREATE,
            None => T_KEYS_LOBBY_BACK,
        };
        rows.next(RowStyle::Hint).push_str(keys.get(lang));
    }

    /// 一覧の画面を1 tick進める。↑↓ は選べる行（`lobby_row_ok`）と「対戦を募集する」「もどる」だけを回る。
    pub(super) fn tick_lobby(&mut self, pressed: u16, snap: &LobbySnapshot, out: &mut TickOut) {
        // 対戦で最初に届いた一覧が空なら選ぶ相手がいないので画面を出さずに募集する。
        if !self.lobby_seen && snap.status == ListStatus::Ready {
            self.lobby_seen = true;
            if self.lobby_kind == LobbyKind::Play && snap.is_empty() {
                out.cmd = Some(Cmd::LobbyCreate(self.lobby_name));
                self.leave_lobby();
                return;
            }
        }
        let rows = self.lobby_shown(snap);
        let v = self.lobby_view(snap);
        self.lobby_top = v.top;
        if pressed & CANCEL_BITS != 0 {
            self.leave_lobby();
            return;
        }
        let kind = self.lobby_kind;
        let own = self.own_lobby;
        let total = v.n + usize::from(v.create) + 1;
        let sel_of = |idx: usize| match rows.get(idx) {
            Some(LobbyRow::Wait(w)) => LobbySel::Wait(w.room),
            Some(LobbyRow::Play(p)) => LobbySel::Play(p.row.hash),
            None if v.create && idx == v.n => LobbySel::Create,
            None => LobbySel::Back,
        };
        if pressed & (keys::UP | keys::DOWN) != 0 {
            self.lobby_gone = false;
            // 同時に押したら ↑ を優先する。
            let to = list_step(total, v.cursor, pressed & keys::UP == 0, |i| {
                rows.get(i).is_none_or(|r| lobby_row_ok(kind, own, r))
            });
            self.lobby_sel = sel_of(to);
            self.lobby_top = self.lobby_view(snap).top;
        } else if pressed & DECIDE_BITS != 0 {
            match rows.get(v.cursor) {
                // カーソルを合わせた後に選べなくなった行（満員になったなど）。決定しても何も起きない。
                Some(r) if !lobby_row_ok(kind, own, r) => {}
                Some(LobbyRow::Wait(w)) => {
                    out.cmd = Some(Cmd::LobbyJoin(self.lobby_name, w.room));
                    self.leave_lobby();
                }
                Some(LobbyRow::Play(p)) => {
                    out.cmd = Some(Cmd::SpectateListed(p.row));
                    self.leave_lobby();
                }
                None if v.create && v.cursor == v.n => {
                    out.cmd = Some(Cmd::LobbyCreate(self.lobby_name));
                    self.leave_lobby();
                }
                None => self.leave_lobby(),
            }
        }
    }
}

/// 表示の先頭の行。カーソルの行が見える範囲に入るように`top`を動かす。
/// カーソルが一覧の下の項目（番号`n`以上）にあるときは一覧の最後が見える位置にする。
fn list_top(n: usize, cursor: usize, top: usize) -> usize {
    let last_top = n.saturating_sub(WATCH_VISIBLE);
    let top = top.min(last_top);
    if cursor >= n {
        last_top
    } else if cursor < top {
        cursor
    } else if cursor >= top + WATCH_VISIBLE {
        cursor + 1 - WATCH_VISIBLE
    } else {
        top
    }
}

/// `from`から次の選べる番号へカーソルを動かす。端まで行ったら反対側へ回る。
/// 番号は`total`個。`ok`はその番号を選べるかどうか。最後の番号（「もどる」）はいつも選べる。
fn list_step(total: usize, from: usize, forward: bool, ok: impl Fn(usize) -> bool) -> usize {
    let mut i = from;
    for _ in 0..total {
        i = if forward {
            (i + 1) % total
        } else {
            (i + total - 1) % total
        };
        if ok(i) {
            return i;
        }
    }
    total - 1
}

/// 一覧の行を足す。`ok`でない行は灰色にする。
/// `WATCH_VISIBLE`行を超えるときは上下に「ほか N 件」を付ける。スクロールしても枠の高さが変わらないよう0件でも空の行を残す。
fn push_list<T>(
    rows: &mut MenuRows,
    lang: Lang,
    list: &[T],
    (cursor, top): (usize, usize),
    ok: impl Fn(&T) -> bool,
    text: impl Fn(&mut LineBuf, &T, Lang),
) {
    let scroll = list.len() > WATCH_VISIBLE;
    if scroll {
        push_more(rows.next(RowStyle::Hint), lang, T_WATCH_MORE_UP, top);
    }
    for (i, r) in list.iter().enumerate().skip(top).take(WATCH_VISIBLE) {
        let idle = if ok(r) {
            RowStyle::Normal
        } else {
            RowStyle::Hint
        };
        text(rows.item(i == cursor, idle), r, lang);
    }
    if scroll {
        let below = list.len().saturating_sub(top + WATCH_VISIBLE);
        push_more(rows.next(RowStyle::Hint), lang, T_WATCH_MORE_DOWN, below);
    }
}

/// 満員でない最初の行の番号。なければ行数（「もどる」の位置）。
fn watch_first_selectable(rows: &[WatchRow]) -> usize {
    rows.iter().position(|r| !r.is_full()).unwrap_or(rows.len())
}

/// `Menu::lobby_view`の結果。
struct LobbyView {
    cursor: usize,
    top: usize,
    /// 一覧の行の数。
    n: usize,
    /// 「対戦を募集する」を出すかどうか。
    create: bool,
}

/// 一覧の行を選べるかどうか。
/// - 待機中の行: 対戦のときだけ。自分が待っている行は選べない
/// - 試合中の行: 観戦を許可していて満員でないときだけ。対戦と観戦のどちらで開いた一覧でも選べる
fn lobby_row_ok(kind: LobbyKind, own: Option<LobbyRoom>, r: &LobbyRow) -> bool {
    match r {
        LobbyRow::Wait(w) => kind == LobbyKind::Play && own != Some(w.room),
        LobbyRow::Play(p) => p.can_watch(),
    }
}

/// ルーム名ごとの一覧の1行の本文。
/// - 待機中の行: 名前。右端に「待機中」
/// - 試合中の行: 観戦の「ランダムマッチ」の一覧と同じ。観戦を許可していないペアは観戦者の数の代わりに「観戦不可」
fn lobby_row_text(line: &mut LineBuf, r: &LobbyRow, lang: Lang) {
    match r {
        LobbyRow::Wait(w) => {
            push_name_field(line, w.name.as_str());
            push_right_aligned(line, WATCH_NAME_CELLS as u32, T_LOBBY_WAITING.get(lang));
        }
        LobbyRow::Play(p) if p.watch => watch_row_text(line, &p.row, lang),
        LobbyRow::Play(p) => {
            push_row_names(line, &p.row, lang);
            let used = (2 * WATCH_NAME_CELLS) as u32 + cells_of(T_WATCH_VS.get(lang));
            push_right_aligned(line, used, T_LOBBY_NO_WATCH.get(lang));
        }
    }
}

/// 一覧の1行の幅（枠）。名前2つ + 「 vs 」4 + 空白2 + 観戦者の数5。
const WATCH_ROW_CELLS: u32 = (2 * WATCH_NAME_CELLS + 4 + 2 + 5) as u32;

/// `text`を行の右端（`WATCH_ROW_CELLS`枠）にそろえて足す。`used`はすでに使った枠の数。収まらなければ空白1つを空けて続ける。
/// 全角の文字は描くと半角2つ分の幅にならず、空白で詰めただけでは右端がずれる。収まるときは`ui_layout::ALIGN_RIGHT`の印を入れ、描く側が画素単位でそろえる。
/// 収まらないときに印を入れると全角の分だけ右へはみ出すので入れない。
fn push_right_aligned(line: &mut LineBuf, used: u32, text: &str) {
    let fits = used + cells_of(text) < WATCH_ROW_CELLS;
    let pad = WATCH_ROW_CELLS.saturating_sub(used + cells_of(text)).max(1);
    for _ in 0..pad {
        line.push_char(' ');
    }
    if fits {
        line.push_char(crate::ui_layout::ALIGN_RIGHT);
    }
    line.push_str(text);
}

/// 名前を`WATCH_NAME_CELLS`文字の幅に左寄せで書く。超える分は切る。
/// 名前はASCIIだけ（`WatchName`）なので文字数で数えれば幅がそろう。
fn push_name_field(line: &mut LineBuf, s: &str) {
    let shown = s.get(..WATCH_NAME_CELLS.min(WATCH_NAME_MAX)).unwrap_or(s);
    line.push_str(shown);
    for _ in shown.len()..WATCH_NAME_CELLS {
        line.push_char(' ');
    }
}

/// 「1P 名 vs 2P 名」。
fn push_row_names(line: &mut LineBuf, r: &WatchRow, lang: Lang) {
    for (i, name) in [r.p1, r.p2].into_iter().enumerate() {
        if i == 1 {
            line.push_str(T_WATCH_VS.get(lang));
        }
        push_name_field(line, name.as_str());
    }
}

/// 観戦の「ランダムマッチ」の一覧の1行の本文。「1P 名 vs 2P 名　観戦者の数/上限」。数は5文字の幅に右寄せする（例: 「 3/10」）。
fn watch_row_text(line: &mut LineBuf, r: &WatchRow, lang: Lang) {
    push_row_names(line, r, lang);
    line.push_str("  ");
    let digits = |n: u8| {
        if n >= 100 {
            3
        } else if n >= 10 {
            2
        } else {
            1
        }
    };
    let width = digits(r.watchers) + 1 + digits(r.cap);
    for _ in width..5 {
        line.push_char(' ');
    }
    line.push_u32(u32::from(r.watchers))
        .push_char('/')
        .push_u32(u32::from(r.cap));
}
