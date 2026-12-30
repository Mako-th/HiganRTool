//! rollbackのマッチを花映塚の上で進める。ゲームの状態のコピーと書き戻し・更新の実行・フックから呼ぶ手順を持つ。
//! どのフレームをいつ更新するかは`higanr_core::rollback`のステートマシンが決める。ゲームのメモリとWin32は`PlayMem`の先（`rollback_play_win.rs`・`rollback_win.rs`）にある。
//!
//! 主な部品:
//! - `GameWindow`: ステートマシンから見たゲーム（`higanr_core::rollback::Window`の本物の実装）
//! - `scan_point_with`: do_frameが更新の走査を呼ぶ所で1フレーム進める
//! - `post_present_with`: 画面の差し替えの後にコピーか進め直しをする
//! - `install_play`: 確保・解放の入口と走査のcallを書き換える。期待するバイト列が全部合ったときだけ書く
//!
//! このファイルで使う語:
//! - 走査: ゲームが更新のリストのノードを順に呼ぶこと。1回で1 tick進む
//! - 確定したtick: 2人の本物の入力で、前のフレームも全部確定した状態から進めたtick。ほかのtickは後で書き戻して進め直す
//! - 領域: マッチの間の確保を割り当てるDLLのメモリ。中身を丸ごとコピーできる
//! - 監視: 確定していないtickの間に領域の外の確保と解放を記録すること
//!
//! 1 tick更新するには渡す入力を[`Order`]で指示してから走査を1回呼ぶ。走査の中の入力の地点`0x0043112D`は指示されたワードをゲームへ渡すだけ。
//! 更新せずに待つフレームでは「描画だけ」を指示する。入力の地点が描画だけの出口`0x431259`へ抜ける。
//!
//! ステートマシンは入力の地点ではなく、走査のcall `0x0042DCA9`を差し替えたラッパーの中で進める。
//! 入力の地点は走査の中なので進め直しのために走査を呼ぶと再入になる。そのtickの残りは入口から戻った後に動くので結果もその場では分からない。
//! ラッパーで入力を読む時刻は入力の地点で読むより数µs早いだけ（推定）。間にあるのは走査の臨界区間とSupervisorの先頭の処理（`0x431116`の`+0x478 = 0`と`0x43111C`のNetworkManagerのチェック）だけ。
//!
//! rollbackで入力からPresentまでに増える処理は走査のラッパー1層とtickの前後の読み取り（リストの並び・場面の要求など）。
//! コピー・書き戻し・進め直しはふだんPresentの後にする。相手の入力を待っている間に届いたときだけ走査の前にする。
//! delay方式のマッチではここは何もしない。
//!
//! 設置とログの文を作る関数のほかはゲームのスレッドで走る。確保・ロック待ち・パニックしうる添字を使わない。
#![forbid(unsafe_code)]

use std::io::Write;

use higanr_core::end_pick::{EndPick, Note, Show};
use higanr_core::frame::is_prefill;
use higanr_core::input_model::MATCH_SEND_MASK;
use higanr_core::lockstep::CaptureError;
use higanr_core::patch::AddrRange;
use higanr_core::render_reset::{self, Field as ResetField, Refused};
use higanr_core::return_flow::CLOSE_FRAMES;
use higanr_core::rollback::{
    After, CheckValues, Mode, Step, Tick, TickKind, TickReport, Wait, Window,
};
use higanr_core::wire::Check;
// 検査用の`RbMachine`・`scan_point`・`post_present`だけが使う。
#[cfg(test)]
use higanr_core::rollback::Rollback;
#[cfg(test)]
use higanr_core::wire::Input;

use crate::alloc_sites::{EntryHost, SITE_COUNT, SiteDetourEnv};
use crate::detour::{self, DetourEnv};
use crate::hook;
use crate::log_mode::detail_out;
use crate::net_game::{CheckRead, read_check_values, read_end_view};
use crate::rollback_layout::{
    Layout, LayoutError, LayoutIo, MAX_REGIONS, Region, RegionKind, Tables, fill_layout,
    vm_array_shape,
};
use crate::rollback_resim::{
    FullOutputs, OutputMem, ScanRet, SeHold, SePending, SePlayed, SeQueue, SeStats, SeTiming,
    capture_full, clear_se_queue, drop_pending_se, flush_se, hold_se, note_live_hit, note_live_se,
    output_addr_allowed, output_addr_readable, read_se_queue, restore_full, scan_ret_class,
    se_summary_line, sort_resim_se,
};
use crate::sites::{SiteDef, check_table, hex_bytes};
use crate::th09_addr::{
    ALLOC_SITES, BG_VM_MAX, CALLOC_SITES, RENDER_RESETS, RESIM_SITES, SCREEN_EFFECT_BYTES,
    SCREEN_EFFECT_DRAW_NODE, SCREEN_EFFECT_UPDATE_NODE, SUP_SCENE_CUR, SUP_SCENE_REQ, SUPERVISOR,
    UPDATE_ARG, UPDATE_DRAW_HEAD, UPDATE_FN, UPDATE_NEXT, UPDATE_REGISTRY, is_screen_effect_fn,
};

// マッチ終了時のメニューの決定は確定したtickでだけ差し込む。差し込んでから次の場面の要求が立つまで`CLOSE_FRAMES`フレームある。
// 予測で先へ進める幅の上限がこれより短ければ、要求が立つtickを予測で進めるときには差し込んだtickがもう確定している。
const _: () = assert!((higanr_core::rollback::MAX_AHEAD as u32) < CLOSE_FRAMES);

/// ゲームのスレッドの確保をDLLの領域へ向けるかどうか。`controlled`はrollbackのステートマシンがマッチを動かしているかどうか。
/// 解放のときに中身を0で埋めるのは領域のブロックだけ。一度もtrueにならなければ領域に割り当てないので0で埋める処理も起きない。
pub fn redirect_wanted(mode: Mode, controlled: bool) -> bool {
    mode == Mode::Rollback && controlled
}

/// 確保・解放・calloc・走査のcallを書き換えるかどうか。`wish`が`Rollback`なら書き換える。
/// 対戦ではiniの同期方式によらず`Rollback`を渡す。キャラセレクトのTabで後からrollbackに替えられるようにするため。`Delay`を渡すのは観戦者のdelay方式の実行だけ。
/// 書き換えてもdelay方式のマッチで増える処理は確保1回あたり`cmp`・`je`・`jmp`の3命令と走査のラッパー1層だけ。
pub fn install_wanted(wish: Mode) -> bool {
    wish == Mode::Rollback
}

/// 走査の中の入力の地点への指示。[`PlayMem::run_scan`]が走査を呼ぶ前に出す。入力の地点が1回だけ取る。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// 更新する。InputManagerの3本の入力（`[0]` = 1P、`[1]` = 2P、`[2]` = 2人を合わせたもの）へ`p1`・`p2`・`w2`を渡す。ローカルの入力は読まない。
    /// `w2`はマッチ終了時のメニューの間だけ`EndPick`が決めたワードになる。ほかは`p1 | p2`。
    Feed { p1: u16, p2: u16, w2: u16 },
    /// 更新しない。入力の地点が描画だけの出口へ抜ける。
    RenderOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanRun {
    /// 走査の戻り値。2以上 = 普通、1 = 途中で抜けた（一時停止など）、0と負 = 異常（`rollback_resim::scan_ret_class`）。
    pub ret: i32,
    /// 入力の地点が指示を取ったかどうか。falseならそのtickは指示したワードで進んでいない。
    pub consumed: bool,
}

/// 監視の間に起きた領域の外の確保と解放の数（`rollback_win`の`RB_OUT_*`）。増え続ける合計なので前後の差で使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OutCounts {
    /// ゲームのスレッドの確保（malloc・operator new・calloc）のうち領域へ向けなかった数。
    pub allocs: u32,
    /// 監視の間に確保されたものではないブロックの解放。
    pub frees_old: u32,
    /// 監視の間に確保されたブロックの解放。
    pub frees_born: u32,
    /// `frees_old`のうちCRTへ渡さず保留した数（`set_hold_frees`が有効な間）。
    pub frees_held: u32,
}

/// ゲームのメモリと関数の操作。本物は`rollback_play_win::RealPlayMem`で、検査では偽物を使う。ゲームのスレッドで呼ぶのでどれも確保せずパニックもしない。
pub trait PlayMem {
    fn read_u32(&mut self, addr: u32) -> Option<u32>;
    /// 4バイト書く。戻り値: 書けたかどうか。本物が書くのはSupervisorの`+0x58C`・`+0x590`と`rollback_resim::OUTPUT_RANGES`の中だけ。ほかは断る。
    fn write_u32(&mut self, addr: u32, v: u32) -> bool;
    fn check_rw(&mut self, addr: u32, len: u32) -> bool;
    /// 領域の使った所の終わり（領域の先頭からのバイト数）。
    fn arena_top(&mut self) -> u32;
    /// 表`l`の範囲をコピーのバッファへコピーする。アロケータの状態も含む。`l`は`fill_layout`でアドレスを入れたもの。
    fn copy_out(&mut self, l: &Layout);
    /// コピーのバッファから書き戻す。アロケータの状態も戻す。
    /// 領域はコピーしたときに使っていた所までを戻し、その先の今使っている所までを0で埋める。
    fn copy_in(&mut self, l: &Layout);
    /// コピーのバッファの中で、範囲`r`の`fields`のフィールドを描画の後の値に置き換える（`higanr_core::render_reset::apply`）。ゲームのメモリには書かない。
    /// 戻り値: 置き換えで値が変わったフィールドの数。
    fn reset_in_snap(&mut self, r: &Region, fields: &[ResetField<'_>]) -> Result<u32, Refused>;
    /// 更新のリストと描画のリストの並びのダイジェスト（[`list_signature_with`]）。
    fn list_signature(&mut self) -> u64;
    /// `list_signature`と同じ値を返し、ノードのアドレスの並びを`out`に入れる。既定の実装は`out`を空にする（並びを持たない偽物用）。
    fn list_chain(&mut self, out: &mut ListChain) -> u64 {
        *out = ListChain::EMPTY;
        self.list_signature()
    }
    /// 指示を出して走査を1回呼ぶ。`resim`は進め直しかどうか。ペースの入口とtickの記録が進め直しのtickを除くために見る。
    fn run_scan(&mut self, order: Order, resim: bool) -> ScanRun;
    fn now_us(&mut self) -> u64;
    /// ゲームのスレッドの確保を領域へ向けるかどうかを切り替える。
    fn set_redirect(&mut self, on: bool);
    /// 監視を始める・止める。
    fn set_watch(&mut self, on: bool);
    fn out_counts(&mut self) -> OutCounts;
    /// 監視の間に領域の外で確保され、まだ解放されていないブロックの数。
    fn born_len(&mut self) -> u32;
    /// `born_len`の数と保留した解放の記録を空にする。コピーと書き戻しのたびに呼ぶ。
    fn clear_born(&mut self);
    /// 監視の間に、前からあった領域の外のブロックの解放をCRTへ渡さず保留するかどうか（`RB_HOLD_FREES`）。監視と同時に切り替える。
    /// 予測のtickは書き戻されて進め直される。同じ解放がそこで本当に行われる。
    fn set_hold_frees(&mut self, _on: bool) {}
    /// コピーの後に確定していないtickを進めたという印を付ける。後で書き戻しが来ることを表す。
    /// 印は`clear_born`と`set_redirect(false)`で消える。印がある間は監視の外で起きた領域の外の解放を数える（診断用）。
    fn set_pending(&mut self) {}
    /// コピーしたときの情報を渡す。順に、確定したフレーム・範囲の外のノードのアドレス・コピーの表のブロックのアドレス・バックアップしたScreenEffectの本体のアドレス。
    /// 監視の外で解放されたブロックが何だったかを調べる診断と[`PlayMem::body_freed`]の判定に使う。
    fn set_stray_refs(&mut self, _frame: u32, _nodes: &[u32], _blocks: &[u32], _bodies: &[u32]) {}
    /// コピーの後に`addr`の解放を保留したかどうか。保留したブロックはまだ確保されたままなので書き戻してよい。
    fn freed_held(&mut self, _addr: u32) -> bool {
        false
    }
    fn read_node(&mut self, addr: u32) -> Option<[u32; NODE_WORDS]> {
        let mut w = [0u32; NODE_WORDS];
        for (i, v) in w.iter_mut().enumerate() {
            *v = self.read_u32(addr.checked_add(4 * i as u32)?)?;
        }
        Some(w)
    }
    /// コピーの範囲の外のノード1つ（0x20 B）を書き戻す。コピーのときにバックアップしたノードにだけ使う。戻り値: 書けたかどうか。
    fn write_node(&mut self, _addr: u32, _w: &[u32; NODE_WORDS]) -> bool {
        false
    }
    fn read_body(&mut self, addr: u32) -> Option<[u32; BODY_WORDS]> {
        let mut w = [0u32; BODY_WORDS];
        for (i, v) in w.iter_mut().enumerate() {
            *v = self.read_u32(addr.checked_add(4 * i as u32)?)?;
        }
        Some(w)
    }
    /// SEを1つ待ち行列に積む（ゲームの`0x43E2F0`をthiscallで呼ぶ）。進め直しで初めて起きたSEを遅れて鳴らすときなどに使う。
    /// 呼ぶ前に関数の先頭のバイト列を照合する。戻り値: 積む関数を呼べたかどうか。既定の実装は積まない。
    fn push_se(&mut self, _id: u32, _pan: i32) -> bool {
        false
    }
    /// マッチ終了時のメニューの縁取りと文字の色を画面へ渡す。`Live`のtickの後に呼ぶ。
    fn end_show(&mut self, _show: &Show) {}
    /// マッチ終了時のメニューのイベントを本ログへ渡す。確定したtickでだけ呼ぶ。確保しない。
    fn end_note(&mut self, _seg: u16, _note: Note, _frame: u32) {}
    /// マッチ終了時のメニューを記録だけの動作にするかどうか（`[debug] end_pick = shadow`）。trueなら入力を差し込まず、音と縁取りも出さない。
    fn end_shadow(&mut self) -> bool {
        false
    }
    fn write_body(&mut self, addr: u32, w: &[u32; BODY_WORDS]) -> bool;
    /// バックアップしたScreenEffectの本体`addr`がコピーの後に監視の外でCRTへ解放されたかどうか。
    /// 分からなければtrueを返す。falseと答えると解放済みかもしれない所へ呼び手が書いてしまうため。
    fn body_freed(&mut self, addr: u32) -> bool;
}

/// 描画が消すフィールドの1行（表は`th09_addr::RENDER_RESETS`）。更新が入れた値を描画が使い、使った後に`after`へ戻すフィールド。
/// コピーのたびにコピーの中のこのフィールドを`after`に置き換える（理由は`GameWindow::reset_snap_fields`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RbRenderReset {
    pub block: &'static str,
    pub offset: u32,
    pub after: &'static [u8],
    /// `after`を書く描画の命令のアドレスとバイト列。設置時にゲームのコードと照合し、違えば表を使わない（[`render_reset_code_matches`]）。照合だけで書き換えない。
    pub code_at: u32,
    pub code: &'static [u8],
    pub source: &'static str,
}

/// 表の行の上限。`PlayState`が固定長の配列で持つので越えると`PlayState::new`が断る。
pub const MAX_RENDER_RESETS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResetRow {
    block: u8,
    off: u32,
    after: &'static [u8],
}

/// 描画の命令が表の各行の`code`と同じかどうかを調べる。設置時に読み取りのスレッドから1回呼ぶ。読むだけ。
/// 違う行か読めない行があればErrでその行の名前とアドレスを返す。
pub fn render_reset_code_matches(
    rows: &[RbRenderReset],
    read: &mut dyn FnMut(u32) -> Option<u32>,
) -> Result<(), String> {
    for r in rows {
        for (i, &want) in r.code.iter().enumerate() {
            let got = r
                .code_at
                .checked_add(i as u32)
                .and_then(&mut *read)
                .map(|w| w as u8);
            if got != Some(want) {
                return Err(format!(
                    "{} の {:#010X} の命令が不一致（{:#010X} が {:?}、想定 {want:#04X}）",
                    r.block,
                    r.code_at,
                    r.code_at.wrapping_add(i as u32),
                    got
                ));
            }
        }
    }
    Ok(())
}

/// リストのノードのワード数（0x20 B）。
pub const NODE_WORDS: usize = 8;
pub const BODY_WORDS: usize = (SCREEN_EFFECT_BYTES / 4) as usize;
/// 1回のコピーでバックアップする範囲の外のScreenEffectの本体の数の上限。更新と描画のノードが指す同じ本体は1つと数える。
pub const OUTSIDE_BODIES_CAP: usize = 16;
/// 1回のコピーでバックアップする範囲の外のノードの数の上限（2本のリストの合計）。
/// 越えた分はバックアップせずに数を本ログへ出す。戻らなければ書き戻した後の並びの比較で見つかる。
pub const OUTSIDE_NODES_CAP: usize = 64;

/// コピーの範囲の外にあるノードのバックアップ。領域を使い始める前に作られたノードはCRTのブロックなので範囲に入らない。
/// 予測のtickで外されたノードはフィールドが0にされて解放される。監視の間の解放は保留しているので書き戻す先はまだ確保されている。
#[derive(Debug, Clone, Copy)]
struct OutsideNodes {
    n: usize,
    addr: [u32; OUTSIDE_NODES_CAP],
    words: [[u32; NODE_WORDS]; OUTSIDE_NODES_CAP],
}

impl OutsideNodes {
    const EMPTY: OutsideNodes = OutsideNodes {
        n: 0,
        addr: [0; OUTSIDE_NODES_CAP],
        words: [[0; NODE_WORDS]; OUTSIDE_NODES_CAP],
    };
}

/// コピーの範囲の外にあるScreenEffect（フェードや画面の揺れ）の本体のバックアップ。
/// 後始末`0x422900`は本体の`+0x0C`を0にして本体を解放する。ノードを戻してもこの値は戻らないので本体も書き戻す。
/// 予測のtickの解放は保留しているので書き戻す先はまだ確保されている。
#[derive(Debug, Clone, Copy)]
struct OutsideBodies {
    n: usize,
    addr: [u32; OUTSIDE_BODIES_CAP],
    words: [[u32; BODY_WORDS]; OUTSIDE_BODIES_CAP],
    /// バックアップできなかった本体の数と最初の1つのアドレス（分からなければ0）。上限を超えたか、読めないか、本体と確認できなかったもの。
    /// 0でなければ書き戻しのときに止める。
    missed: u32,
    missed_first: u32,
}

impl OutsideBodies {
    const EMPTY: OutsideBodies = OutsideBodies {
        n: 0,
        addr: [0; OUTSIDE_BODIES_CAP],
        words: [[0; BODY_WORDS]; OUTSIDE_BODIES_CAP],
        missed: 0,
        missed_first: 0,
    };

    fn miss(&mut self, addr: u32) {
        if self.missed == 0 {
            self.missed_first = addr;
        }
        self.missed = self.missed.saturating_add(1);
    }
}

/// 範囲の外のノードのうち書き戻すときに中身がコピーしたときと違っていたものの種類と回数。予測のtickで何が外れているかを見る診断用。
/// `n`が回数。ほかはコピーしたときのノードの値:
/// - `head`: `+0x00`（優先度とフラグ）
/// - `on_tick`: `+0x04`（毎フレーム呼ぶ関数）
/// - `on_remove`: `+0x0C`（外すときに呼ぶ関数）
/// - `this`: `+0x1C`（関数に渡すthis）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChangedNode {
    pub head: u32,
    pub on_tick: u32,
    pub on_remove: u32,
    pub this: u32,
    pub n: u32,
}

/// 覚えておく`ChangedNode`の種類の数。越えた分は`changed_nodes_other`に数える。
pub const CHANGED_KINDS: usize = 8;

/// `addr`がコピーの範囲の中かどうか。
/// VMの配列だけは`cap`を使わず今の長さで見る。`cap`は上限の本数分なので配列の後ろにある別のCRTのブロックまで「中」になる。それが範囲の外のノードやScreenEffectの本体だとバックアップし損ねる。
fn in_layout(layout: &Layout, addr: u32) -> bool {
    layout.regions().iter().any(|r| {
        let span = match r.kind {
            RegionKind::VmArray(_) => r.len,
            _ => r.len.max(r.cap),
        };
        addr >= r.addr && addr - r.addr < span
    })
}

/// `PlayMem`を`fill_layout`へ`LayoutIo`として渡すためのラッパー。
struct AsLayout<'a>(&'a mut dyn PlayMem);

impl LayoutIo for AsLayout<'_> {
    fn read_u32(&mut self, addr: u32) -> Option<u32> {
        self.0.read_u32(addr)
    }
    fn check_rw(&mut self, addr: u32, len: u32) -> bool {
        self.0.check_rw(addr, len)
    }
}

/// `PlayMem`を`OutputMem`として渡すためのラッパー。読めるのは`OUTPUT_RANGES`とSEのパンのフィールド、書けるのは`OUTPUT_RANGES`だけ。
struct AsOutputs<'a>(&'a mut dyn PlayMem);

impl OutputMem for AsOutputs<'_> {
    fn read_u32(&mut self, addr: u32) -> Option<u32> {
        if !output_addr_readable(addr) {
            return None;
        }
        self.0.read_u32(addr)
    }
    fn write_u32(&mut self, addr: u32, v: u32) -> bool {
        output_addr_allowed(addr) && self.0.write_u32(addr, v)
    }
}

/// 更新のリストと描画のリストの並び（ノードのアドレス・関数・this）のダイジェスト。`read`は4バイトを読む関数。
/// 更新のリストの先頭はレジストリ`0x4ACFC8`、描画のリストの先頭はその`+0x20`。次のノードは`+0x14`でたどる。
pub fn list_signature_with(read: &mut dyn FnMut(u32) -> Option<u32>) -> u64 {
    list_walk_with(read, &mut |_, _, _| {})
}

/// `ListChain`に入れるノードの数の上限（リスト1本あたり）。越えた分は入れず、`ListChain::over`に数える。
pub const CHAIN_CAP: usize = 128;

/// 更新のリスト（0）と描画のリスト（1）のノードのアドレスの並び。
/// コピーのときに範囲の外のノードを探すのと書き戻した後に並びがどのノードから違うかを調べるのに使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListChain {
    pub nodes: [[u32; CHAIN_CAP]; 2],
    pub lens: [u16; 2],
    /// `CHAIN_CAP`を越えて入れなかったノードの数。2本の合計。
    pub over: u32,
}

impl ListChain {
    pub const EMPTY: ListChain = ListChain {
        nodes: [[0; CHAIN_CAP]; 2],
        lens: [0; 2],
        over: 0,
    };

    pub fn list(&self, list: usize) -> &[u32] {
        let n = self.lens.get(list).map_or(0, |&n| usize::from(n));
        self.nodes.get(list).map_or(&[], |a| &a[..n.min(CHAIN_CAP)])
    }
}

/// [`list_signature_with`]と同じ値を返し、ノードのアドレスを`chain`に入れる。
pub fn list_chain_with(read: &mut dyn FnMut(u32) -> Option<u32>, chain: &mut ListChain) -> u64 {
    *chain = ListChain::EMPTY;
    list_walk_with(read, &mut |list, i, node| {
        if let Some(slot) = chain.nodes.get_mut(list).and_then(|a| a.get_mut(i)) {
            *slot = node;
            chain.lens[list & 1] = (i + 1) as u16;
        } else {
            chain.over += 1;
        }
    })
}

/// 2本のリストを先頭からたどってダイジェストを作る。ノードごとに`on_node(リストの番号, リストの中の位置, ノードのアドレス)`を呼ぶ。
fn list_walk_with(
    read: &mut dyn FnMut(u32) -> Option<u32>,
    on_node: &mut dyn FnMut(usize, usize, u32),
) -> u64 {
    let mut h = higanr_core::digest::DIGEST_INIT;
    for (list, head) in [UPDATE_REGISTRY, UPDATE_REGISTRY + UPDATE_DRAW_HEAD]
        .into_iter()
        .enumerate()
    {
        let mut node = head;
        for i in 0..4096 {
            on_node(list, i, node);
            let f = read(node.wrapping_add(UPDATE_FN)).unwrap_or(0);
            let arg = read(node.wrapping_add(UPDATE_ARG)).unwrap_or(0);
            let mut w = [0u8; 12];
            w[..4].copy_from_slice(&node.to_le_bytes());
            w[4..8].copy_from_slice(&f.to_le_bytes());
            w[8..].copy_from_slice(&arg.to_le_bytes());
            h = higanr_core::digest::digest_continue(h, &w);
            match read(node.wrapping_add(UPDATE_NEXT)) {
                Some(n) if n != 0 && n != head => node = n,
                _ => break,
            }
        }
        h = higanr_core::digest::digest_continue(h, &[0xFF]);
    }
    h
}

/// Supervisorの今の場面と次の場面の要求。この2つのある`0x4B30B0`〜`0x4B38B0`はコピーしないので別に覚えて書き戻す。
pub const SUP_FIELDS: [u32; 2] = [SUPERVISOR + SUP_SCENE_CUR, SUPERVISOR + SUP_SCENE_REQ];

/// 場面の切り替えが要求されているかどうか（今の場面と次の場面の要求が違う）。読めなければtrue。進め直しや早送りが場面を越えて進まないようにするため。
pub(crate) fn scene_pending_with(read: &mut dyn FnMut(u32) -> Option<u32>) -> bool {
    match (read(SUP_FIELDS[1]), read(SUP_FIELDS[0])) {
        (Some(req), Some(cur)) => req != cur,
        _ => true,
    }
}

/// 試合中の場面かどうか（1人用も数える）。読めなければ`None`。
/// 場面の切り替えが要求されている間（試合の終わり・再戦の作り直し）はfalse。
pub(crate) fn match_scene_with(read: &mut dyn FnMut(u32) -> Option<u32>) -> Option<bool> {
    let cur = read(SUP_FIELDS[0])?;
    let req = read(SUP_FIELDS[1])?;
    Some(cur == crate::netplay::SCENE_MATCH && req == cur)
}

/// rollbackを続けられなくなった理由。入口は[`ScanFrame::Broken`]を返し、呼び手はマッチをやめる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// コピーする範囲の表を埋められない。ポインタが0・読めない・EffectSysの形が違う・書き込めないページのどれか。
    Layout(LayoutError),
    /// コピーの後にブロックか配列のアドレスが変わった。書き戻すと解放済みの所へ書いてしまう。
    PlacesMoved,
    /// フレーム`want`のコピーがないので書き戻せない。ステートマシンとの食い違い。
    NoSnapshot { want: u32 },
    /// Supervisorの2つのフィールド（`SUP_FIELDS`）を読めないか書けない。
    Supervisor,
    /// 書き戻した後のリストの並びがコピーしたときと違う。コピーの範囲の外のノードのつなぎが戻らなかった。
    ListNotRestored,
    /// コピーの範囲の外のノードを書き戻せない（書き込めないページ）。続けると後始末の関数などのフィールドが失われたままになる。
    NodeNotWritten { addr: u32 },
    /// コピーのときに範囲の外のScreenEffectの本体をバックアップできなかった。`addr`は本体のアドレス（分からなければ0）。
    /// 書き戻してもその本体の`+0x0C`などが戻らず、描画のノードが解放済みの本体を指したままになりうるので止める。
    BodyNotCaptured { addr: u32 },
    /// バックアップしたScreenEffectの本体がコピーの後に監視の外でCRTへ解放された。解放されていないと言い切れないときも含む。
    /// 書き戻すと解放済みの所へ書くので書かずに止める。
    BodyFreed { addr: u32 },
    /// バックアップしたScreenEffectの本体を書き戻せない（書き込めないページ）。
    BodyNotWritten { addr: u32 },
    /// ステートマシンは更新したと答えたのに走査を呼んだ記録がない。
    NoLiveRun,
    /// 入口の中でパニックした（`rollback_play_win.rs`が使う）。
    Panicked,
}

impl Fault {
    pub fn text(&self) -> String {
        match self {
            Fault::Layout(e) => format!("範囲の表を埋められない（{e:?}）"),
            Fault::PlacesMoved => {
                "コピーの後にブロックか要素の配列のアドレスが変わった".to_string()
            }
            Fault::NoSnapshot { want } => format!("フレーム {want} の写しが無い"),
            Fault::Supervisor => "Supervisor の場面の 2 欄を読めない・書けない".to_string(),
            Fault::ListNotRestored => {
                "書き戻した後の更新の列・描画の列の並びが写したときと違う".to_string()
            }
            Fault::NodeNotWritten { addr } => {
                format!("コピーの範囲の外のリストのノード {addr:#010X} を書き戻せない")
            }
            Fault::BodyNotCaptured { addr } => format!(
                "コピーの範囲の外の ScreenEffect の本体 {addr:#010X} をバックアップできない（上限・読めない・本体と思えない形）"
            ),
            Fault::BodyFreed { addr } => format!(
                "バックアップした ScreenEffect の本体 {addr:#010X} が監視の外で解放された（解放されていないと言い切れない）"
            ),
            Fault::BodyNotWritten { addr } => {
                format!("バックアップした ScreenEffect の本体 {addr:#010X} を書き戻せない")
            }
            Fault::NoLiveRun => "更新したと言われたのに走査を呼んでいない".to_string(),
            Fault::Panicked => "入口の中でパニックを受けた".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Time {
    pub n: u32,
    pub sum_us: u64,
    pub max_us: u32,
}

impl Time {
    fn add(&mut self, us: u64) {
        let us = us.min(u64::from(u32::MAX)) as u32;
        self.n = self.n.saturating_add(1);
        self.sum_us = self.sum_us.saturating_add(u64::from(us));
        self.max_us = self.max_us.max(us);
    }

    fn mean_ms(&self) -> String {
        if self.n == 0 {
            return "—".to_string();
        }
        format!("{:.2}", self.sum_us as f64 / f64::from(self.n) / 1000.0)
    }

    fn max_ms(&self) -> String {
        if self.n == 0 {
            return "—".to_string();
        }
        format!("{:.2}", f64::from(self.max_us) / 1000.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlayStats {
    /// `frames`: 走査のラッパーを通ったフレーム / `render_only`: そのうち描画だけにしたフレーム
    pub frames: u32,
    pub render_only: u32,
    /// tickの数。`live_ticks`: 入力の地点での更新 / `resim_confirmed_ticks`: 進め直しの確定した更新 / `resim_predicted_ticks`: 進め直しのまだ確定しない更新
    pub live_ticks: u32,
    pub resim_confirmed_ticks: u32,
    pub resim_predicted_ticks: u32,
    /// 確定していないtickの数。`Live`の分と進め直しの分の合計。
    pub unconfirmed_ticks: u32,
    pub saves: u32,
    pub restores: u32,
    /// コピーする範囲の表を埋め直した回数。マッチの初めとアドレスが変わったときに増える。
    pub layout_fills: u32,
    /// かかった時間。順に、コピー・書き戻し・進め直しの1 tick・Presentの後の処理全体（進め直しがあったフレームだけ）。
    pub save_time: Time,
    pub restore_time: Time,
    pub resim_tick_time: Time,
    pub resim_frame_time: Time,
    /// `stopped_ticks`: 走査が1を返したtick（一時停止の間を含む） / `abnormal_ticks`: 0か負の値を返したtick / `unfed_ticks`: 入力の地点が指示を取らなかったtick
    pub stopped_ticks: u32,
    pub abnormal_ticks: u32,
    pub unfed_ticks: u32,
    /// `scene_ticks`: 次の場面の要求が立ったtick
    /// `list_holds`: 確定していないtickでリストの並びが変わった数。先へ進めずに待つ / `list_changes_confirmed`: 確定したtickで並びが変わった数
    pub scene_ticks: u32,
    pub list_holds: u32,
    pub list_changes_confirmed: u32,
    /// 確定していないtickの間に起きた領域の外の確保と解放（分け方は`OutCounts`）。
    pub pred_out_allocs: u32,
    pub pred_out_frees_old: u32,
    pub pred_out_frees_born: u32,
    /// 確定していないtickで確保され、書き戻すときにまだ解放されていなかった領域の外のブロックの合計。進め直しのたびに作り直されるので漏れの目安になる。
    pub pred_out_alive_at_restore: u32,
    /// 確定していないtickの間に保留した解放の数。確定の進め直しがもう一度解放する。
    pub pred_out_frees_held: u32,
    /// コピーの範囲の外のノード。`outside_nodes_max`: 1回のコピーでの数の最大 / `nodes_over`: 上限を越えてバックアップしなかった数 / `nodes_unreadable`: 読めなかった数 / `nodes_unwritten`: 書き戻せなかった数
    pub outside_nodes_max: u32,
    pub nodes_over: u32,
    pub nodes_unreadable: u32,
    pub nodes_unwritten: u32,
    /// リストの長さが`CHAIN_CAP`を越えたので調べなかったノードの数。1回のコピーでの最大。範囲の外にあればバックアップされていない。
    pub chain_over_max: u32,
    /// コピーの範囲の外のScreenEffectの本体。
    /// `bodies_max`: 1回のコピーでバックアップした数の最大 / `bodies_over`: 上限を越えた数 / `bodies_unreadable`: 読めないか本体と確認できなかった数
    /// `bodies_restored`: 書き戻した数の合計 / `bodies_changed`: 書き戻す前の中身がコピーしたときと違っていた数 / `bodies_unwritten`: 書き戻せなかった数 / `bodies_freed`: 監視の外で解放されていたので書かずに止めた数
    pub bodies_max: u32,
    pub bodies_over: u32,
    pub bodies_unreadable: u32,
    pub bodies_restored: u32,
    pub bodies_changed: u32,
    pub bodies_unwritten: u32,
    pub bodies_freed: u32,
    /// ブロックか配列のアドレスが変わっていたが、元のブロックの解放を保留していたので元のアドレスへ書き戻した回数。
    pub places_moved_back: u32,
    /// SE・BGM・文字の数を覚えられなかった進め直しの数と戻せなかった進め直しの数。
    pub outputs_uncaptured: u32,
    pub outputs_unrestored: u32,
    /// 自分の入力のリングバッファが満杯で取得できず、描画だけにしたフレーム。
    pub capture_full: u32,
    /// `Queue`が満杯で捨てた確定の入力とCHECKの数。
    pub confirmed_dropped: u32,
    pub checks_dropped: u32,
    /// 描画が消すフィールドの置き換え（`RENDER_RESETS`）。
    /// `reset_rows`: 使っている表の行の数（設置時に照合が合わなければ0）
    /// `reset_changed`: 置き換えで値が変わった数の合計。描画が消すはずの値がコピーに残っていた数になる
    /// `reset_refused`: 置き換えを断った数（ブロックがコピーにない・はみ出す）。0の見込み
    pub reset_rows: u32,
    pub reset_changed: u32,
    pub reset_refused: u32,
    /// サイドの背景のVM。`bg_count_max`: 本数の最大 / `bg_over`: 本数が上限（`BG_VM_MAX`）を越えてコピーしなかった数。範囲の表を埋めるたびにサイドごとに数える
    pub bg_count_max: u32,
    pub bg_over: u32,
    /// 背景のVMの配列を書き戻した数。書き戻しのたびにサイドごとに数える（長さが0のサイドは除く）。
    pub bg_restored: u32,
    /// 進め直しで初めて起きたSEを積み直す処理の集計。
    pub se: SeStats,
}

/// 固定長の待ち行列。満杯のときの`push`は値を捨ててfalseを返す。
#[derive(Debug, Clone, Copy)]
pub struct Queue<T: Copy, const N: usize> {
    buf: [Option<T>; N],
    head: usize,
    len: usize,
}

impl<T: Copy, const N: usize> Queue<T, N> {
    pub const fn new() -> Self {
        Queue {
            buf: [None; N],
            head: 0,
            len: 0,
        }
    }

    pub fn push(&mut self, v: T) -> bool {
        if self.len >= N || N == 0 {
            return false;
        }
        let i = (self.head + self.len) % N;
        if let Some(slot) = self.buf.get_mut(i) {
            *slot = Some(v);
            self.len += 1;
            true
        } else {
            false
        }
    }

    pub fn pop(&mut self) -> Option<T> {
        if self.len == 0 || N == 0 {
            return None;
        }
        let v = self.buf.get_mut(self.head).and_then(Option::take);
        self.head = (self.head + 1) % N;
        self.len -= 1;
        v
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl<T: Copy, const N: usize> Default for Queue<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

/// 確定した入力(frame, p1, p2)を溜める数。1回の進め直しで確定するのは最大16フレーム（Rの上限）。呼び手が入口のたびに取り出す。
pub const CONFIRMED_CAP: usize = 64;
/// CHECKを溜める数。CHECKは30フレームに1つ。
pub const CHECKS_CAP: usize = 8;

/// コピーした状態のうちコピーのバッファに入らないもの。ブロック・`.data`・領域の中身は`copy_out`がバッファへコピーする。
#[derive(Debug, Clone, Copy)]
struct Snap {
    frame: u32,
    /// コピーした範囲の表。書き戻しもこのアドレスと長さで行う。
    layout: Layout,
    /// `SUP_FIELDS`の2つの値。
    sup: [u32; 2],
    /// 2本のリストの並び。`list`はダイジェスト、`chain`はノードのアドレス。
    list: u64,
    chain: ListChain,
    /// コピーの範囲の外にあるノードの中身。
    outside: OutsideNodes,
    /// そのうちScreenEffectのノードが指す本体の中身（本体も範囲の外にあるもの）。
    bodies: OutsideBodies,
    /// マッチ終了時のメニューの状態。前のtickの入力も入っている。戻さないと進め直しでキーを押した瞬間を二重に数える。
    end: EndPick,
}

/// 書き戻した後のリストの並びがコピーしたときと違う所。[`Fault::ListNotRestored`]のときに本ログへ出す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListDiag {
    /// 0 = 更新のリスト、1 = 描画のリスト。
    pub list: u8,
    pub index: u16,
    /// 並びが分かれる直前のノード。このノードの「次」が戻らなかった。
    pub before: u32,
    /// `before`の次のノード。`want` = コピーしたとき、`got` = 今。リストが終わっていれば0。
    pub want: u32,
    pub got: u32,
    /// `before`がコピーの範囲の中かどうか。中なら範囲の書き戻しで戻っているはず。
    pub before_in_snap: bool,
    pub want_len: u16,
    pub got_len: u16,
}

impl ListDiag {
    pub fn text(&self) -> String {
        format!(
            "{}のリストの {} 番目で分かれた: 直前のノード {:#010X}（コピーの範囲の{}）の次が 写したとき {:#010X} / 今 {:#010X}（ノードの数 写したとき {} / 今 {}）",
            if self.list == 0 { "更新" } else { "描画" },
            self.index,
            self.before,
            if self.before_in_snap { "中" } else { "外" },
            self.want,
            self.got,
            self.want_len,
            self.got_len
        )
    }
}

/// コピーしたときと今の並びを比べて最初に違う所を返す。比べるのはノードのアドレスだけなので関数かthisだけが違うときは`None`になる。
fn list_diverge(layout: &Layout, want: &ListChain, got: &ListChain) -> Option<ListDiag> {
    for list in 0..2 {
        let (w, g) = (want.list(list), got.list(list));
        for i in 1..w.len().max(g.len()) {
            let (wn, gn) = (
                w.get(i).copied().unwrap_or(0),
                g.get(i).copied().unwrap_or(0),
            );
            if wn != gn {
                let before = w.get(i - 1).copied().unwrap_or(0);
                return Some(ListDiag {
                    list: list as u8,
                    index: i as u16,
                    before,
                    want: wn,
                    got: gn,
                    before_in_snap: in_layout(layout, before),
                    want_len: w.len() as u16,
                    got_len: g.len() as u16,
                });
            }
        }
    }
    None
}

/// ステートマシンからコピーした値。`tick`が「確定したtickかどうか」を決めるのに使う（`is_confirmed_tick`）。ステートマシンを呼ぶ直前に入れる。
/// `remote_next`: 次に要る相手の入力の`apply_frame`。これより前は届いている / `delay`: このマッチの始まりのD
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Hint {
    remote_next: u32,
    delay: u8,
}

/// rollbackのゲーム側の状態。静的変数に1つだけ置き、接続をまたいで使う。
pub struct PlayState {
    tables: Tables,
    /// `plan`: 範囲の表の形（ブロックと配列のアドレスは空） / `placed`: アドレスを入れた表。アドレスが変わるまで使い回す
    plan: Layout,
    placed: Option<Layout>,
    snap: Option<Snap>,
    outputs: FullOutputs,
    /// フレームごとの鳴らしたSEのid。キーはマッチの中のフレーム番号なので`begin_seg`で空にする。
    se_played: SePlayed,
    se_pending: SePending,
    /// 今の進め直しでSEを仕分けるかどうか。`resim_begin`で元の出力を覚えて待ち行列を空にできたときだけtrueにする。
    se_armed: bool,
    /// 被弾音とカットインの音をいつ鳴らすか（iniの`rollback_hit_se`・`rollback_cutin_se`）。既定はどちらも確定まで待つ。
    se_hold: SeHold,
    in_resim: bool,
    hint: Hint,
    /// 確定の前線F。これより前のフレームは確定している。
    front: u32,
    last_live: Option<ScanRun>,
    fault: Option<Fault>,
    list_diag: Option<ListDiag>,
    place_diag: Option<PlaceDiag>,
    changed_nodes: [ChangedNode; CHANGED_KINDS],
    changed_nodes_other: u32,
    /// `mem.set_redirect`に最後に渡した値。変わるときだけ渡す。delay方式のマッチでは毎フレーム「閉じる」が来るため。
    redirect: bool,
    confirmed: Queue<(u32, u16, u16), CONFIRMED_CAP>,
    checks: Queue<Check, CHECKS_CAP>,
    stats: PlayStats,
    resets: [ResetRow; MAX_RENDER_RESETS],
    n_resets: usize,
    /// マッチ終了時のメニュー。
    /// `end_pick`: 2人の選択の状態。コピーに含めて書き戻しで戻す / `end_seg`: 本ログへ出すマッチの番号
    /// `end_shown`: 最後に画面へ渡した表示 / `end_confirmed`: 最後の確定したtickの表示。確定したtickは戻らないので書き戻さない
    end_pick: EndPick,
    end_seg: u16,
    end_shown: Show,
    end_confirmed: Show,
}

impl PlayState {
    /// `arena_base`・`arena_bytes`: DLLの領域のアドレスと大きさ
    pub fn new(tables: Tables, arena_base: u32, arena_bytes: u32) -> Result<PlayState, String> {
        Self::new_with_resets(tables, RENDER_RESETS, arena_base, arena_bytes)
    }

    /// 描画が消すフィールドの表を指定して作る。設置時に命令の照合が合わなければ空の表を渡す。
    /// 表のブロックが`tables`にない・フィールドがブロックからはみ出す・行が多すぎるときは断る。ゲームのスレッドで断らずに済むようにここで1回だけ調べる。
    pub fn new_with_resets(
        tables: Tables,
        resets: &'static [RbRenderReset],
        arena_base: u32,
        arena_bytes: u32,
    ) -> Result<PlayState, String> {
        let plan = Layout::plan(&tables, arena_base, arena_bytes)?;
        let block_of = |name: &str| -> Result<(u8, u32), String> {
            let i = tables
                .blocks
                .iter()
                .position(|b| b.name == name)
                .ok_or_else(|| format!("ブロック {name} がコピーの表にありません"))?;
            Ok((i as u8, tables.blocks[i].size))
        };
        if resets.len() > MAX_RENDER_RESETS {
            return Err(format!(
                "描画が消す欄の表が {} 行です（{MAX_RENDER_RESETS} 行まで）",
                resets.len()
            ));
        }
        let mut rows = [ResetRow {
            block: 0,
            off: 0,
            after: &[],
        }; MAX_RENDER_RESETS];
        for (slot, r) in rows.iter_mut().zip(resets) {
            let (block, size) = block_of(r.block)?;
            render_reset::check(
                size as usize,
                &[ResetField {
                    off: r.offset,
                    after: r.after,
                }],
            )
            .map_err(|e| {
                format!(
                    "描画が消す欄 {} +{:#X} を使えません（{e:?}）",
                    r.block, r.offset
                )
            })?;
            *slot = ResetRow {
                block,
                off: r.offset,
                after: r.after,
            };
        }
        let stats = PlayStats {
            reset_rows: resets.len() as u32,
            ..PlayStats::default()
        };
        Ok(PlayState {
            tables,
            plan,
            placed: None,
            snap: None,
            outputs: FullOutputs::EMPTY,
            se_played: SePlayed::EMPTY,
            se_pending: SePending::EMPTY,
            se_armed: false,
            se_hold: SeHold::default(),
            in_resim: false,
            hint: Hint::default(),
            front: 0,
            last_live: None,
            fault: None,
            list_diag: None,
            place_diag: None,
            changed_nodes: [ChangedNode::default(); CHANGED_KINDS],
            changed_nodes_other: 0,
            redirect: false,
            confirmed: Queue::new(),
            checks: Queue::new(),
            stats,
            resets: rows,
            n_resets: resets.len(),
            end_pick: EndPick::new(),
            end_seg: 0,
            end_shown: Show::NONE,
            end_confirmed: Show::NONE,
        })
    }

    /// マッチ終了時のメニューのイベントを本ログに出すときのマッチの番号。呼び手が入口ごとに今の番号を渡す。
    pub fn set_end_seg(&mut self, seg: u16) {
        self.end_seg = seg;
    }

    fn note_vm_arrays(&mut self, mem: &mut dyn PlayMem) {
        let t = self.tables;
        for (i, v) in t.vm_arrays.iter().enumerate() {
            if let Ok(shape) = vm_array_shape(&t, v, &mut AsLayout(&mut *mem), i as u8) {
                let s = &mut self.stats;
                s.bg_count_max = s.bg_count_max.max(shape.count.max(0) as u32);
                if shape.over(v) {
                    s.bg_over = s.bg_over.saturating_add(1);
                }
            }
        }
    }

    /// 確保を領域へ向けるかどうかを切り替える。今と同じなら何もしない。
    /// falseにするのはマッチを動かさなくなったとき（delay方式・場面の終わり・食い違い・ネットワークの終わり）。
    pub fn set_redirect(&mut self, mem: &mut dyn PlayMem, on: bool) {
        if self.redirect != on {
            mem.set_redirect(on);
            self.redirect = on;
        }
    }

    pub fn buffer_bytes(&self) -> u32 {
        self.plan.buffer_bytes()
    }

    pub fn plan(&self) -> &Layout {
        &self.plan
    }

    pub fn stats(&self) -> PlayStats {
        self.stats
    }

    pub fn set_hit_se(&mut self, hit: SeTiming) {
        self.se_hold.hit = hit;
        self.stats.se.hit_mode = hit;
    }

    pub fn set_cutin_se(&mut self, cutin: SeTiming) {
        self.se_hold.cutin = cutin;
        self.stats.se.cutin_mode = cutin;
    }

    pub fn fault(&self) -> Option<Fault> {
        self.fault
    }

    pub fn list_diag(&self) -> Option<ListDiag> {
        self.list_diag
    }

    pub fn place_diag(&self) -> Option<PlaceDiag> {
        self.place_diag
    }

    /// 書き戻すときに中身が変わっていた範囲の外のノードの種類と、種類の上限に入らなかった数。接続をまたいだ合計。
    pub fn changed_nodes(&self) -> ([ChangedNode; CHANGED_KINDS], u32) {
        (self.changed_nodes, self.changed_nodes_other)
    }

    fn note_changed_node(&mut self, saved: &[u32; NODE_WORDS]) {
        let (head, on_tick, on_remove, this) = (saved[0], saved[1], saved[3], saved[7]);
        let slot = self
            .changed_nodes
            .iter_mut()
            .find(|c| c.n == 0 || (c.on_tick == on_tick && c.on_remove == on_remove));
        match slot {
            Some(c) => {
                if c.n == 0 {
                    *c = ChangedNode {
                        head,
                        on_tick,
                        on_remove,
                        this,
                        n: 0,
                    };
                }
                c.n = c.n.saturating_add(1);
            }
            None => self.changed_nodes_other = self.changed_nodes_other.saturating_add(1),
        }
    }

    #[cfg(test)]
    pub fn in_resim(&self) -> bool {
        self.in_resim
    }

    /// `is_confirmed_tick`が使うマッチの始まりのD。ステートマシンの`seg_delay`と違うと確定したtickかどうかの判定がずれる。
    #[cfg(test)]
    pub fn hint_delay(&self) -> u8 {
        self.hint.delay
    }

    /// 新しいマッチに入る。`Rollback::begin_seg`と同時に呼ぶ。コピーと範囲の表は捨てて次のコピーで作り直す。
    /// `fault`は消さない。壊れた接続を続けないため。
    pub fn begin_seg(&mut self) {
        self.placed = None;
        self.snap = None;
        self.front = 0;
        self.last_live = None;
        self.in_resim = false;
        self.outputs.valid = false;
        self.se_played.clear();
        self.se_pending.clear();
        self.se_armed = false;
        self.end_pick = EndPick::new();
        self.end_shown = Show::NONE;
        self.end_confirmed = Show::NONE;
    }

    /// 新しい接続の最初の入口で1回だけ呼ぶ。
    /// `PlayState`は接続をまたいで残るので前の接続の`fault`と取り出し残した確定の入力・CHECKを捨てる。捨てないと次の接続がフレーム0から`Broken`になる。
    /// 集計（`PlayStats`）は残す。
    pub fn begin_conn(&mut self) {
        self.begin_seg();
        self.fault = None;
        self.list_diag = None;
        self.place_diag = None;
        self.confirmed = Queue::new();
        self.checks = Queue::new();
    }

    pub fn drain_confirmed(&mut self, f: &mut dyn FnMut(u32, u16, u16)) {
        while let Some((fr, p1, p2)) = self.confirmed.pop() {
            f(fr, p1, p2);
        }
    }

    pub fn drain_checks(&mut self, f: &mut dyn FnMut(&Check)) {
        while let Some(c) = self.checks.pop() {
            f(&c);
        }
    }

    fn set_fault(&mut self, f: Fault) {
        if self.fault.is_none() {
            self.fault = Some(f);
        }
    }
}

/// コピーする範囲のアドレスが表と同じかどうか。1フレームに1回呼ぶのでポインタを読み直すだけにし、ページが書けるかは調べない。
fn places_unchanged(l: &Layout, t: &Tables, mem: &mut dyn PlayMem) -> bool {
    first_moved(l, t, mem).is_none()
}

/// アドレスが変わった範囲。`now`は今のアドレス（読めないか形が違えば`None`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaceDiag {
    pub kind: RegionKind,
    pub was: u32,
    pub now: Option<u32>,
}

impl PlaceDiag {
    pub fn text(&self, t: &Tables) -> String {
        let name = match self.kind {
            RegionKind::Block(b) => t.blocks.get(b as usize).map_or_else(
                || format!("ブロック {b}"),
                |x| format!("ブロック {}", x.name),
            ),
            RegionKind::Effect(e) => format!("要素の配列 {e}"),
            RegionKind::VmArray(v) => t.vm_arrays.get(v as usize).map_or_else(
                || format!("VM の配列 {v}"),
                |x| format!("VM の配列 {}", x.name),
            ),
            k => format!("{k:?}"),
        };
        let now = self.now.map_or("読めない・形が違う".to_string(), |a| {
            format!("{a:#010X}")
        });
        format!("{name}: 写したとき {:#010X} / 今 {now}", self.was)
    }
}

fn first_moved(l: &Layout, t: &Tables, mem: &mut dyn PlayMem) -> Option<PlaceDiag> {
    l.regions().iter().find_map(|r| region_moved(r, t, mem))
}

/// 範囲1つのアドレスが変わっていれば前と今のアドレスを返す。`.data`・領域・アロケータの状態のアドレスは変わらないのでいつも`None`。
fn region_moved(r: &Region, t: &Tables, mem: &mut dyn PlayMem) -> Option<PlaceDiag> {
    if let RegionKind::VmArray(v) = r.kind {
        let now = t
            .vm_arrays
            .get(v as usize)
            .and_then(|x| vm_array_shape(t, x, &mut AsLayout(mem), v).ok())
            .map(|s| s.place());
        return (now != Some((r.addr, r.len))).then_some(PlaceDiag {
            kind: r.kind,
            was: r.addr,
            now: now.filter(|&(_, len)| len == r.len).map(|(a, _)| a),
        });
    }
    {
        let now = match r.kind {
            RegionKind::Block(b) => t
                .blocks
                .get(b as usize)
                .and_then(|x| mem.read_u32(x.ptr_at)),
            RegionKind::Effect(e) => t.effects.get(e as usize).and_then(|x| {
                let sys = mem.read_u32(x.sys_ptr_at).filter(|&s| s != 0)?;
                let count = mem.read_u32(sys.checked_add(t.effect_count)?)?;
                let extra = mem.read_u32(sys.checked_add(t.effect_extra)?)?;
                if count != x.count || extra != x.extra {
                    return None;
                }
                mem.read_u32(sys.checked_add(t.effect_ptr)?)
            }),
            RegionKind::VmArray(_)
            | RegionKind::Data(_)
            | RegionKind::Arena
            | RegionKind::ArenaState => return None,
        };
        (now != Some(r.addr)).then_some(PlaceDiag {
            kind: r.kind,
            was: r.addr,
            now,
        })
    }
}

pub struct GameWindow<'a> {
    pub mem: &'a mut dyn PlayMem,
    pub st: &'a mut PlayState,
}

impl GameWindow<'_> {
    /// 2本のリストのノードのうちコピーの範囲の外にあるものをバックアップする。
    ///
    /// ScreenEffectのノード（`+0x04`の関数で見分ける）はthis（`+0x1C`）の本体（0x38 B）も範囲の外ならバックアップする。
    /// ノードだけを戻すと次のことが起きるため:
    /// 1. 予測のtickで後始末`0x422900`が動き、本体の`+0x0C`（描画のノード）を0にする
    /// 2. ノードは書き戻されるが本体の`+0x0C`は0のまま
    /// 3. 確定の進め直しで後始末がもう一度動く。`+0x0C`が0なので描画のノードを外せず、解放済みの本体を指したまま残る
    fn capture_outside_nodes(
        &mut self,
        layout: &Layout,
        chain: &ListChain,
    ) -> (OutsideNodes, OutsideBodies) {
        let mut o = OutsideNodes::EMPTY;
        let mut b = OutsideBodies::EMPTY;
        let mut seen = 0u32;
        for list in 0..2 {
            for &node in chain.list(list) {
                // 範囲の中のノードは範囲の書き戻しで戻る。ノードの先頭だけで判定する（0x20 Bの途中で範囲の境をまたぐノードはない見込み）。
                if node == 0 || in_layout(layout, node) {
                    continue;
                }
                seen += 1;
                let Some(w) = self.mem.read_node(node) else {
                    self.st.stats.nodes_unreadable =
                        self.st.stats.nodes_unreadable.saturating_add(1);
                    continue;
                };
                if is_screen_effect_fn(w[1]) && w[7] != 0 && !in_layout(layout, w[7]) {
                    self.capture_body(&mut b, list, node, w[7]);
                }
                if o.n >= OUTSIDE_NODES_CAP {
                    self.st.stats.nodes_over = self.st.stats.nodes_over.saturating_add(1);
                    continue;
                }
                o.addr[o.n] = node;
                o.words[o.n] = w;
                o.n += 1;
            }
        }
        self.st.stats.outside_nodes_max = self.st.stats.outside_nodes_max.max(seen);
        self.st.stats.chain_over_max = self.st.stats.chain_over_max.max(chain.over);
        self.st.stats.bodies_max = self.st.stats.bodies_max.max(b.n as u32);
        (o, b)
    }

    /// ScreenEffectのノード`node`のthis `body`の本体をバックアップする。`list`は0 = 更新のリスト、1 = 描画のリスト。
    /// 本体は自分のノードへのポインタを持つ（更新のノードは`+0x08`、描画のノードは`+0x0C`）。それが`node`でなければ`0x422D20`が作った本体ではない。
    /// 大きさを推測して書くと隣のブロックの先頭を壊すのでバックアップせず`missed`に数える。
    fn capture_body(&mut self, b: &mut OutsideBodies, list: usize, node: u32, body: u32) {
        let back_off = if list == 0 {
            SCREEN_EFFECT_UPDATE_NODE
        } else {
            SCREEN_EFFECT_DRAW_NODE
        };
        let back = (back_off / 4) as usize;
        if let Some(i) = b.addr.iter().take(b.n).position(|&a| a == body) {
            if b.words.get(i).and_then(|w| w.get(back)) != Some(&node) {
                self.st.stats.bodies_unreadable = self.st.stats.bodies_unreadable.saturating_add(1);
                b.miss(body);
            }
            return;
        }
        if b.n >= OUTSIDE_BODIES_CAP {
            self.st.stats.bodies_over = self.st.stats.bodies_over.saturating_add(1);
            b.miss(body);
            return;
        }
        match self.mem.read_body(body) {
            Some(w) if w.get(back) == Some(&node) => {
                b.addr[b.n] = body;
                b.words[b.n] = w;
                b.n += 1;
            }
            _ => {
                self.st.stats.bodies_unreadable = self.st.stats.bodies_unreadable.saturating_add(1);
                b.miss(body);
            }
        }
    }

    /// コピーの後にアドレスが変わった範囲のうち元のブロックの解放を保留していないもの。解放済みかもしれないので書き戻せない。なければ`None`。
    fn moved_not_held(&mut self, layout: &Layout) -> Option<PlaceDiag> {
        let (t, mem) = (&self.st.tables, &mut *self.mem);
        for r in layout.regions() {
            if let Some(d) = region_moved(r, t, mem)
                && !mem.freed_held(d.was)
            {
                return Some(d);
            }
        }
        None
    }

    /// コピーする範囲の表を返す。前の表のアドレスが変わっていなければ領域の長さだけを今の値にして使い回す。
    fn place(&mut self) -> Result<Layout, Fault> {
        let top = self.mem.arena_top();
        if let Some(mut l) = self.st.placed
            && places_unchanged(&l, &self.st.tables, self.mem)
        {
            for r in l.regions.iter_mut().take(l.n) {
                if r.kind == RegionKind::Arena {
                    r.len = top.min(r.cap);
                }
            }
            return Ok(l);
        }
        let mut l = self.st.plan;
        fill_layout(&mut l, &self.st.tables, &mut AsLayout(self.mem), top)
            .map_err(Fault::Layout)?;
        self.st.placed = Some(l);
        self.st.stats.layout_fills = self.st.stats.layout_fills.saturating_add(1);
        self.st.note_vm_arrays(self.mem);
        Ok(l)
    }

    fn elapsed(&mut self, t0: u64) -> u64 {
        self.mem.now_us().saturating_sub(t0)
    }

    /// コピーの中にある「描画が消すフィールド」を描画の後の値に置き換える。`copy_out`の直後に呼ぶ。確保もロックもしない。
    /// 進め直しの途中のコピーは描画を通っていないので更新が入れた値（Stageの色）が残っている。置き換えないと書き戻すたびにその値が戻る。
    fn reset_snap_fields(&mut self, layout: &Layout) {
        for row in self.st.resets.iter().take(self.st.n_resets) {
            let region = layout
                .regions()
                .iter()
                .find(|r| r.kind == RegionKind::Block(row.block));
            let s = &mut self.st.stats;
            let Some(region) = region else {
                s.reset_refused = s.reset_refused.saturating_add(1);
                continue;
            };
            let field = ResetField {
                off: row.off,
                after: row.after,
            };
            match self.mem.reset_in_snap(region, &[field]) {
                Ok(n) => s.reset_changed = s.reset_changed.saturating_add(n),
                Err(_) => s.reset_refused = s.reset_refused.saturating_add(1),
            }
        }
    }

    /// tickが積んだSEを走査の直後に読む。待ち行列を鳴らすのは`0x43F1F0`。この時点ではまだ呼ばれていない。
    /// - `Live`のtick: 積まれたidをそのフレームの鳴らした記録に足す。待ち行列は残し、次の`0x43F1F0`が鳴らす
    /// - 進め直しのtick: 読んだら空にする。次のtickが積んだ分だけを読めるようにするため。前後2フレームの記録にないidは`resim_end`が積み直す
    ///
    /// 被弾音（`rollback_resim::is_hit_se`）とカットインの音（`is_cutin_se`）は`se_hold`が`Confirmed`なら確定するまで鳴らさない:
    /// - 確定していない`Live`のtickの分は待ち行列から抜き、鳴らした記録にも足さない。確定のtickで初めて出たSEとして積み直されて鳴る
    /// - 進め直しの予測のtickの分も鳴らさない（`sort_resim_se`）
    ///
    /// `pre`: 走査の前の待ち行列（`Live`のときだけ） / `confirmed`: 確定したtickかどうか
    fn note_se(&mut self, t: &Tick, pre: Option<&SeQueue>, confirmed: bool) {
        match (t.kind, pre) {
            (TickKind::Live, Some(pre)) => {
                let mut post = read_se_queue(&mut AsOutputs(&mut *self.mem));
                if !confirmed {
                    let hold = self.st.se_hold;
                    if hold.any_waits() {
                        let st = &mut *self.st;
                        if let Some(rest) = hold_se(
                            &mut st.se_played,
                            &mut st.stats.se,
                            t.frame,
                            pre,
                            &post,
                            hold,
                        ) {
                            self.rewrite_se_queue(&rest);
                            post = rest;
                        }
                    }
                    if hold.hit == SeTiming::Live {
                        // 被弾音の設定が`Live`なら待ち行列に触らず鳴らす。確定のtickでも同じ被弾音が出たかを数えるために記録だけする。
                        let st = &mut *self.st;
                        note_live_hit(&mut st.se_played, &mut st.stats.se, t.frame, pre, &post);
                    }
                }
                note_live_se(
                    &mut self.st.se_played,
                    &mut self.st.stats.se,
                    t.frame,
                    pre,
                    &post,
                );
            }
            (TickKind::Confirmed | TickKind::Predicted, _) if self.st.se_armed => {
                let q = read_se_queue(&mut AsOutputs(&mut *self.mem));
                // 読めなかったときも空にする。残すと次のtickの分に混ざる。
                // 空にできなければこの進め直しではもうSEを仕分けない。待ち行列は`resim_end`の`restore_full`が元の値に戻す。
                if !clear_se_queue(&mut AsOutputs(&mut *self.mem)) {
                    self.st.se_armed = false;
                }
                let st = &mut *self.st;
                sort_resim_se(
                    &mut st.se_played,
                    &mut st.se_pending,
                    &mut st.stats.se,
                    t.frame,
                    &q,
                    st.se_hold,
                    t.kind == TickKind::Confirmed,
                );
            }
            _ => {}
        }
    }

    /// `Live`のtickの待ち行列を`rest`（待たせる音を抜いた残り）に作り直す。
    /// パンのフィールドは書いてよい範囲の外（`output_addr_allowed`）なので枠を直接詰められない。待ち行列を空にし、ゲームの積む関数（`push_se`）で残りを回数分ずつ積み直す。
    /// パンには平均を渡す。ゲームも回数分の平均で鳴らすので鳴り方は変わらない。
    /// 積む関数の先頭のバイト列が合わなければ積めない。その分は`refused`に数える。
    fn rewrite_se_queue(&mut self, rest: &SeQueue) {
        if !clear_se_queue(&mut AsOutputs(&mut *self.mem)) {
            let s = &mut self.st.stats.se;
            s.unreadable = s.unreadable.saturating_add(1);
        }
        for (e, count) in rest.events() {
            for _ in 0..count {
                if !self.mem.push_se(e.id, e.pan) {
                    let s = &mut self.st.stats.se;
                    s.refused = s.refused.saturating_add(1);
                    break;
                }
            }
        }
    }

    /// 確定したtickかどうか。`Live`のtickは相手の入力が本物で前のフレームが全部確定しているときだけtrue。ステートマシンの`live_tick`と同じ条件にする。
    fn is_confirmed_tick(&self, t: &Tick) -> bool {
        match t.kind {
            TickKind::Confirmed => true,
            TickKind::Predicted => false,
            TickKind::Live => {
                let real =
                    t.frame < self.st.hint.remote_next || is_prefill(t.frame, self.st.hint.delay);
                real && t.frame == self.st.front
            }
        }
    }
}

impl Window for GameWindow<'_> {
    fn save(&mut self, frame: u32) {
        if self.st.fault.is_some() {
            return;
        }
        let t0 = self.mem.now_us();
        let layout = match self.place() {
            Ok(l) => l,
            Err(f) => {
                self.st.set_fault(f);
                return;
            }
        };
        let (Some(cur), Some(req)) = (
            self.mem.read_u32(SUP_FIELDS[0]),
            self.mem.read_u32(SUP_FIELDS[1]),
        ) else {
            self.st.set_fault(Fault::Supervisor);
            return;
        };
        self.mem.copy_out(&layout);
        // コピーした後にコピーの中を直す。先に直しても`copy_out`が上書きする。
        self.reset_snap_fields(&layout);
        let mut chain = ListChain::EMPTY;
        let list = self.mem.list_chain(&mut chain);
        let (outside, bodies) = self.capture_outside_nodes(&layout, &chain);
        self.st.snap = Some(Snap {
            frame,
            layout,
            sup: [cur, req],
            list,
            chain,
            outside,
            bodies,
            end: self.st.end_pick,
        });
        // ここから後に確保された外のブロックだけを次の書き戻しで`pred_out_alive_at_restore`に数える。
        self.mem.clear_born();
        let mut blocks = [0u32; MAX_REGIONS];
        let mut nb = 0;
        for r in layout.regions() {
            // 領域とアロケータの状態はCRTのブロックではないので除く。コピーしないVMの配列もアドレスが0なので除く。
            if !matches!(r.kind, RegionKind::Arena | RegionKind::ArenaState) && r.addr != 0 {
                blocks[nb] = r.addr;
                nb += 1;
            }
        }
        self.mem.set_stray_refs(
            frame,
            &outside.addr[..outside.n],
            &blocks[..nb],
            &bodies.addr[..bodies.n],
        );
        self.st.front = frame;
        self.st.stats.saves = self.st.stats.saves.saturating_add(1);
        let dt = self.elapsed(t0);
        self.st.stats.save_time.add(dt);
    }

    fn restore(&mut self, frame: u32) {
        if self.st.fault.is_some() {
            return;
        }
        let t0 = self.mem.now_us();
        let Some(snap) = self.st.snap.filter(|s| s.frame == frame) else {
            self.st.set_fault(Fault::NoSnapshot { want: frame });
            return;
        };
        // 予測の間にブロックか配列が解放されて作り直されるとアドレスが変わる。元のブロックの解放を保留していれば元のアドレスへ書き戻してよい。元のアドレスを指すポインタも範囲の中で戻る。
        // 解放をCRTへ渡したか、渡したかどうか分からないときは書き戻さずに止める。
        let moved = self.moved_not_held(&snap.layout);
        if let Some(d) = moved {
            if self.st.fault.is_none() {
                self.st.place_diag = Some(d);
            }
            self.st.set_fault(Fault::PlacesMoved);
            return;
        }
        // 範囲の外のScreenEffectの本体は何かを書く前に調べて次のどちらかなら止める。
        // - バックアップできなかった本体がある: 本体の`+0x0C`などが戻らず、描画のノードが解放済みの本体を指したまま残りうる
        // - 本体が監視の外で解放された: 書き戻すと解放済みの所へ書く。監視の間の解放は保留しているのでCRTへ渡るのは監視の外だけ
        if snap.bodies.missed != 0 {
            self.st.set_fault(Fault::BodyNotCaptured {
                addr: snap.bodies.missed_first,
            });
            return;
        }
        for addr in snap.bodies.addr.iter().take(snap.bodies.n) {
            if self.mem.body_freed(*addr) {
                self.st.stats.bodies_freed = self.st.stats.bodies_freed.saturating_add(1);
                self.st.set_fault(Fault::BodyFreed { addr: *addr });
                return;
            }
        }
        let moved_back = first_moved(&snap.layout, &self.st.tables, self.mem).is_some();
        let alive = self.mem.born_len();
        self.st.stats.pred_out_alive_at_restore = self
            .st
            .stats
            .pred_out_alive_at_restore
            .saturating_add(alive);
        self.mem.clear_born();
        self.mem.copy_in(&snap.layout);
        let s = &mut self.st.stats;
        let bg = snap
            .layout
            .regions()
            .iter()
            .filter(|r| matches!(r.kind, RegionKind::VmArray(_)) && r.len != 0)
            .count() as u32;
        s.bg_restored = s.bg_restored.saturating_add(bg);
        // Supervisorの2つのフィールドを戻す。リストの先頭（レジストリ）は範囲の書き戻しでもう戻っている。
        let ok = self.mem.write_u32(SUP_FIELDS[0], snap.sup[0])
            & self.mem.write_u32(SUP_FIELDS[1], snap.sup[1]);
        if !ok {
            self.st.set_fault(Fault::Supervisor);
            return;
        }
        // コピーの範囲の外のノードを書き戻す。予測のtickで外されたノードはフィールドが0になっている。
        let o = &snap.outside;
        for (addr, w) in o.addr.iter().zip(o.words.iter()).take(o.n) {
            // 中身が変わっていたノードを種類ごとに数える（診断用）。外されたノードのほか、隣にノードが足されたノードも変わる。
            if self.mem.read_node(*addr).is_some_and(|now| now != *w) {
                self.st.note_changed_node(w);
            }
            if !self.mem.write_node(*addr, w) {
                self.st.stats.nodes_unwritten = self.st.stats.nodes_unwritten.saturating_add(1);
                self.st.set_fault(Fault::NodeNotWritten { addr: *addr });
                return;
            }
        }
        let bo = &snap.bodies;
        for (addr, w) in bo.addr.iter().zip(bo.words.iter()).take(bo.n) {
            if self.mem.read_body(*addr).is_some_and(|now| now != *w) {
                self.st.stats.bodies_changed = self.st.stats.bodies_changed.saturating_add(1);
            }
            if !self.mem.write_body(*addr, w) {
                self.st.stats.bodies_unwritten = self.st.stats.bodies_unwritten.saturating_add(1);
                self.st.set_fault(Fault::BodyNotWritten { addr: *addr });
                return;
            }
            self.st.stats.bodies_restored = self.st.stats.bodies_restored.saturating_add(1);
        }
        // 元のアドレスへ書き戻したのでポインタも元のアドレスに戻ったかを調べる。
        if moved_back {
            if let Some(d) = first_moved(&snap.layout, &self.st.tables, self.mem) {
                if self.st.fault.is_none() {
                    self.st.place_diag = Some(d);
                }
                self.st.set_fault(Fault::PlacesMoved);
                return;
            }
            self.st.stats.places_moved_back = self.st.stats.places_moved_back.saturating_add(1);
        }
        let mut now = ListChain::EMPTY;
        if self.mem.list_chain(&mut now) != snap.list {
            if self.st.fault.is_none() {
                self.st.list_diag = list_diverge(&snap.layout, &snap.chain, &now);
            }
            self.st.set_fault(Fault::ListNotRestored);
            return;
        }
        self.st.end_pick = snap.end;
        self.st.front = frame;
        self.st.stats.restores = self.st.stats.restores.saturating_add(1);
        let dt = self.elapsed(t0);
        self.st.stats.restore_time.add(dt);
    }

    /// 戻り値の`boundary`は「この先をこのマッチの入力で進めてはいけないかどうか」。次のどれかでtrueにする:
    /// - 次の場面の要求が立った（Supervisorの`+0x590`が`+0x58C`と違う）
    /// - 走査が0か負の値を返した。1は一時停止のtickでも返るので含めない
    /// - 入力の地点が指示したワードを取らなかった
    /// - 確定していないtickで更新か描画のリストの並びが変わった。確定したtickの変化は含めない。ラウンドの終わりでも変わるが場面の終わりではないため
    fn tick(&mut self, t: Tick) -> TickReport {
        if self.st.fault.is_some() {
            // 食い違いの後は走査を呼ばない。境目と答えてステートマシンを止める（確定のtickなら場面の終わり、予測なら待ちになる）。
            return TickReport { boundary: true };
        }
        let confirmed = self.is_confirmed_tick(&t);
        let c0 = if confirmed {
            None
        } else {
            let c = self.mem.out_counts();
            self.mem.set_watch(true);
            self.mem.set_hold_frees(true);
            self.mem.set_pending();
            Some(c)
        };
        let sig0 = self.mem.list_signature();
        // `Live`のtickでは走査の前の待ち行列も読む。直前の進め直しが積み直したSEをこのtickの分に数えないため。
        // ふだんは空なので読むのは1ワードだけ。
        let se_pre =
            (t.kind == TickKind::Live).then(|| read_se_queue(&mut AsOutputs(&mut *self.mem)));
        // 相手の入力も`MATCH_SEND_MASK`の外のビットを落とす（delay方式の`netplay::play`と同じ）。
        // 残すと自分のゲームで効いてしまう。P・Homeならゲームのフォルダへスクリーンショットを書く。自分の入力は取得のときに落としてある。
        let (p1, p2) = (t.p1 & MATCH_SEND_MASK, t.p2 & MATCH_SEND_MASK);
        // マッチ終了時のメニュー。状態は書き戻しで戻る。差し込み・音・本ログ・縁取りは確定したtickだけにする。予測のtickの分は書き戻しで消えるため。
        let view = read_end_view(&mut |a| self.mem.read_u32(a));
        let pick = self.st.end_pick.step(view, p1, p2, confirmed);
        let shadow = self.mem.end_shadow();
        let w2 = if shadow { p1 | p2 } else { pick.word2 };
        let t0 = self.mem.now_us();
        let run = self
            .mem
            .run_scan(Order::Feed { p1, p2, w2 }, t.kind != TickKind::Live);
        let dt = self.elapsed(t0);
        if confirmed {
            // ラウンドの境目の値をリプレイの印のために読む。確定したtickでだけ読む。
            crate::replay_save_win::on_confirmed_tick();
        }
        for n in pick.notes(shadow) {
            self.mem.end_note(self.st.end_seg, n, t.frame);
        }
        if !shadow {
            // 走査の後SEを読む前に積む。このtickが積んだSEになり、進め直しでも確定のtickのSEと同じ扱いになる。
            for se in pick.sounds() {
                let (id, pan) = crate::th09_addr::end_menu_se(se);
                self.mem.push_se(id, pan);
            }
            if confirmed {
                self.st.end_confirmed = pick.show;
            }
            // 画面へ渡すのは確定したtickの表示だけ。自分の縁取りもカーソルの音と同じく相手の入力が届くまで動かさない。
            let show = self.st.end_confirmed;
            if t.kind == TickKind::Live && show != self.st.end_shown {
                self.mem.end_show(&show);
                self.st.end_shown = show;
            }
        }
        self.note_se(&t, se_pre.as_ref(), confirmed);
        let s = &mut self.st.stats;
        if let Some(c0) = c0 {
            self.mem.set_hold_frees(false);
            self.mem.set_watch(false);
            let c1 = self.mem.out_counts();
            s.unconfirmed_ticks = s.unconfirmed_ticks.saturating_add(1);
            s.pred_out_allocs = s
                .pred_out_allocs
                .saturating_add(c1.allocs.wrapping_sub(c0.allocs));
            s.pred_out_frees_old = s
                .pred_out_frees_old
                .saturating_add(c1.frees_old.wrapping_sub(c0.frees_old));
            s.pred_out_frees_born = s
                .pred_out_frees_born
                .saturating_add(c1.frees_born.wrapping_sub(c0.frees_born));
            s.pred_out_frees_held = s
                .pred_out_frees_held
                .saturating_add(c1.frees_held.wrapping_sub(c0.frees_held));
        }
        let list_changed = self.mem.list_signature() != sig0;
        let scene = scene_pending_with(&mut |a| self.mem.read_u32(a));
        let class = scan_ret_class(run.ret);
        let s = &mut self.st.stats;
        match t.kind {
            TickKind::Live => {
                s.live_ticks = s.live_ticks.saturating_add(1);
                self.st.last_live = Some(run);
            }
            TickKind::Confirmed => {
                s.resim_confirmed_ticks = s.resim_confirmed_ticks.saturating_add(1);
                s.resim_tick_time.add(dt);
            }
            TickKind::Predicted => {
                s.resim_predicted_ticks = s.resim_predicted_ticks.saturating_add(1);
                s.resim_tick_time.add(dt);
            }
        }
        let s = &mut self.st.stats;
        match class {
            ScanRet::Normal => {}
            ScanRet::Stopped => s.stopped_ticks = s.stopped_ticks.saturating_add(1),
            ScanRet::Abnormal => s.abnormal_ticks = s.abnormal_ticks.saturating_add(1),
        }
        if !run.consumed {
            s.unfed_ticks = s.unfed_ticks.saturating_add(1);
        }
        if scene {
            s.scene_ticks = s.scene_ticks.saturating_add(1);
        }
        let list_hold = list_changed && !confirmed;
        if list_hold {
            s.list_holds = s.list_holds.saturating_add(1);
        } else if list_changed {
            s.list_changes_confirmed = s.list_changes_confirmed.saturating_add(1);
        }
        TickReport {
            boundary: scene || class == ScanRet::Abnormal || !run.consumed || list_hold,
        }
    }

    fn check_values(&mut self) -> CheckValues {
        // delay方式のCHECKと同じ関数で読む。どの値も描画だけが使うフィールドではない。
        struct Read<'a>(&'a mut dyn PlayMem);
        impl CheckRead for Read<'_> {
            fn data(&mut self, addr: u32) -> u32 {
                self.0.read_u32(addr).unwrap_or(0)
            }
            fn safe(&mut self, addr: u32) -> Option<u32> {
                self.0.read_u32(addr)
            }
        }
        let (rng_state, rng_count, life_1p, life_2p) = read_check_values(&mut Read(&mut *self.mem));
        CheckValues {
            rng_state,
            rng_count,
            life_1p,
            life_2p,
        }
    }

    fn resim_begin(&mut self) {
        self.st.in_resim = true;
        self.st.se_pending.clear();
        self.st.se_armed = false;
        if capture_full(&mut AsOutputs(self.mem), &mut self.st.outputs) {
            // 元の値を覚えたら待ち行列を空にする。tickごとに「そのtickが積んだSE」だけを読むため。元の値は`resim_end`が戻す。
            self.st.se_armed = clear_se_queue(&mut AsOutputs(self.mem));
        } else {
            self.st.stats.outputs_uncaptured = self.st.stats.outputs_uncaptured.saturating_add(1);
        }
    }

    fn resim_end(&mut self) {
        // 進め直しの間に出たSE・BGM・文字の数は全部捨てて、進め直しの前の値へ戻す。元の値を覚えられていなければ書かない。
        let restored = self.st.outputs.valid
            && if restore_full(&mut AsOutputs(self.mem), &self.st.outputs) {
                true
            } else {
                self.st.stats.outputs_unrestored =
                    self.st.stats.outputs_unrestored.saturating_add(1);
                false
            };
        // 戻した後に進め直しで初めて起きたSEを積み直す。次のdo_frameの`0x43F1F0`が鳴らす。
        // 戻せなかったときは待ち行列の中身が分からないので積まない。
        if restored {
            let mem = &mut *self.mem;
            let st = &mut *self.st;
            flush_se(&mut st.se_pending, &mut st.stats.se, &mut |e| {
                mem.push_se(e.id, e.pan)
            });
        } else {
            drop_pending_se(&mut self.st.se_pending, &mut self.st.stats.se);
        }
        self.st.se_armed = false;
        self.st.outputs.valid = false;
        self.st.in_resim = false;
    }

    fn confirmed(&mut self, frame: u32, p1: u16, p2: u16) {
        self.st.front = frame.saturating_add(1);
        // 観戦と記録へ渡す入力もゲームへ渡したワードと同じくマスクする。観戦者のゲームでマスクの外のビットが効かないようにするため。
        if !self
            .st
            .confirmed
            .push((frame, p1 & MATCH_SEND_MASK, p2 & MATCH_SEND_MASK))
        {
            self.st.stats.confirmed_dropped = self.st.stats.confirmed_dropped.saturating_add(1);
        }
    }

    fn check(&mut self, c: &Check) {
        if !self.st.checks.push(*c) {
            self.st.stats.checks_dropped = self.st.stats.checks_dropped.saturating_add(1);
        }
    }
}

/// `input_point`が`why`で待ちを返したとき、相手の入力を待って同じフレームの中で呼び直してよいかどうか。
///
/// 時刻合わせ（`Wait::Sync`）はfalse。相手の入力を待っているのではなく、自分が先にいるので描画だけのフレームを1つ入れて遅らせるための待ち。
/// 同じフレームの中で呼び直すと更新まで進んでしまい、遅らせたことにならない。
pub fn retry_after_wait(why: Wait) -> bool {
    match why {
        Wait::Ahead | Wait::Boundary => true,
        // 待たずに描画だけのフレームにする。理由が増えたときにここで決めるよう`_`を使わない。
        Wait::NotCaptured | Wait::Fault | Wait::Sync => false,
    }
}

/// `scan_point_with`から見たステートマシン。本物は`netplay/rollback.rs`の`NpMachine`、検査では`RbMachine`。
/// `Rollback`を直接受け取らないのは、入力の取得と同時にINPUTを送るのが`Connected`の仕事なため。外から`Rollback`だけを`&mut`で借りる手段もない。
pub trait Machine {
    fn mode(&self) -> Mode;
    fn delay(&self) -> u8;
    fn remote_next(&self) -> u32;
    fn scene_ended(&self) -> bool;
    fn captured(&self) -> bool;
    /// このフレームの自分の入力を取ってすぐ送る。1フレームに1回。満杯なら`Full`を返し、読んだ入力は次の取得まで持ち越す。
    fn capture(&mut self) -> Result<(), CaptureError>;
    /// `Rollback::input_point`を呼ぶ。本物は待つときの再送もここでする。
    fn input_point<W: Window>(&mut self, w: &mut W) -> Step;
    /// 相手の入力を待つ。戻り値: もう一度試すかどうか。待ちの予算を使い切ったときとネットワークが終わったときはfalse。既定の実装は待たない。
    /// 呼ばれるのは次の2つだけ:
    /// - `input_point`が[`retry_after_wait`]がtrueになる理由で待ちを返したとき
    /// - ゲストがマッチのDをまだ知らず、取得が`CaptureError::NoDelay`になったとき。`_why`は`Wait::NotCaptured`
    fn wait(&mut self, _why: Wait) -> bool {
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanFrame {
    /// このフレームの走査を呼んだ（更新1回か描画だけ）。`ret`をdo_frameへ返す。
    Ran { ret: i32, step: Step },
    /// 場面の終わりが確定した。走査はまだ呼んでいない。呼び手が走査を普段どおり1回呼ぶ。
    SceneEnd,
    /// 食い違いでrollbackを続けられない。走査はまだ呼んでいない。呼び手はマッチをやめて走査を普段どおり1回呼ぶ。
    Broken(Fault),
}

/// rollbackのマッチを1フレーム進める。走査のcall（`0x0042DCA9`）のラッパーからrollbackのマッチの間だけ呼ぶ。
/// 1. 自分の入力を取って送る（1フレームに1回）
/// 2. ステートマシンの`input_point`を呼ぶ。更新できるときは中で走査を1回呼ぶ。止まっている間に相手の入力が届いていれば先に書き戻しと進め直しをする
/// 3. 相手の入力を待つ理由（`Ahead`・`Boundary`）で止まったら、予算まで待って2をやり直す（[`Machine::wait`]）
/// 4. それでも更新できなければ描画だけのフレームにする
pub fn scan_point_with<M: Machine>(
    m: &mut M,
    st: &mut PlayState,
    mem: &mut dyn PlayMem,
) -> ScanFrame {
    st.stats.frames = st.stats.frames.saturating_add(1);
    if let Some(f) = st.fault {
        st.set_redirect(mem, false);
        return ScanFrame::Broken(f);
    }
    if m.scene_ended() {
        st.set_redirect(mem, false);
        return ScanFrame::SceneEnd;
    }
    st.set_redirect(mem, redirect_wanted(m.mode(), true));
    if !m.captured() {
        let mut got = m.capture();
        // ゲストはホストのINPUTが届くまでマッチのDを知らない（`NoDelay`）。予算まで待って同じフレームで取り直し、届かなければ描画だけのフレームにする。
        // 起きるのは読み込みがホストより早く終わったマッチの始まりだけ。
        while got == Err(CaptureError::NoDelay) && m.wait(Wait::NotCaptured) {
            got = m.capture();
        }
        match got {
            Ok(()) | Err(CaptureError::AlreadyCaptured) => {}
            Err(CaptureError::Full | CaptureError::NoDelay) => {
                if got == Err(CaptureError::Full) {
                    st.stats.capture_full = st.stats.capture_full.saturating_add(1);
                }
                let run = mem.run_scan(Order::RenderOnly, false);
                st.stats.render_only = st.stats.render_only.saturating_add(1);
                return ScanFrame::Ran {
                    ret: run.ret,
                    step: Step::Wait(Wait::NotCaptured),
                };
            }
        }
    }
    let step = loop {
        st.hint = Hint {
            remote_next: m.remote_next(),
            delay: m.delay(),
        };
        st.last_live = None;
        let step = m.input_point(&mut GameWindow {
            mem: &mut *mem,
            st: &mut *st,
        });
        if st.fault.is_some() {
            break step;
        }
        match step {
            // 相手の入力を待つ理由のときだけ待ってから同じフレームでもう一度試す。
            Step::Wait(why) if retry_after_wait(why) && m.wait(why) => {}
            _ => break step,
        }
    };
    if let Some(f) = st.fault {
        st.set_redirect(mem, false);
        return ScanFrame::Broken(f);
    }
    match step {
        Step::Ran { .. } => match st.last_live {
            Some(run) => ScanFrame::Ran { ret: run.ret, step },
            None => {
                st.set_fault(Fault::NoLiveRun);
                st.set_redirect(mem, false);
                ScanFrame::Broken(Fault::NoLiveRun)
            }
        },
        Step::Wait(_) => {
            let run = mem.run_scan(Order::RenderOnly, false);
            st.stats.render_only = st.stats.render_only.saturating_add(1);
            ScanFrame::Ran { ret: run.ret, step }
        }
        Step::SceneEnd => {
            st.set_redirect(mem, false);
            ScanFrame::SceneEnd
        }
    }
}

#[cfg(test)]
pub struct RbMachine<'a> {
    pub rb: &'a mut Rollback,
    pub local: &'a mut dyn FnMut() -> u16,
    pub send: &'a mut dyn FnMut(&Input),
}

#[cfg(test)]
impl Machine for RbMachine<'_> {
    fn mode(&self) -> Mode {
        self.rb.config().mode()
    }
    fn delay(&self) -> u8 {
        self.rb.seg_delay()
    }
    fn remote_next(&self) -> u32 {
        self.rb.remote_next()
    }
    fn scene_ended(&self) -> bool {
        self.rb.scene_ended()
    }
    fn captured(&self) -> bool {
        self.rb.captured()
    }
    fn capture(&mut self) -> Result<(), CaptureError> {
        if !self.rb.delay_known() {
            self.rb.note_delay_wait();
            return Err(CaptureError::NoDelay);
        }
        let r = self.rb.capture((self.local)());
        if r.is_ok() {
            (self.send)(&self.rb.build_input());
        }
        r
    }
    fn input_point<W: Window>(&mut self, w: &mut W) -> Step {
        self.rb.input_point(w)
    }
}

/// 検査用。`Rollback`をそのまま渡して[`scan_point_with`]を呼ぶ。
/// `local`: 自分の入力を読む関数（取得するフレームだけ呼ぶ） / `send`: INPUTを送る関数
#[cfg(test)]
pub fn scan_point(
    rb: &mut Rollback,
    st: &mut PlayState,
    mem: &mut dyn PlayMem,
    local: &mut dyn FnMut() -> u16,
    send: &mut dyn FnMut(&Input),
) -> ScanFrame {
    scan_point_with(&mut RbMachine { rb, local, send }, st, mem)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostFrame {
    Done(After),
    Broken(Fault),
}

/// Presentのラッパーから画面の差し替えの後に呼ぶ。ゲームの状態をコピーするか、届いた入力で進め直す（書き戻し → 確定の入力で更新 → コピー → 予測の入力で更新）。
/// どちらをするかは`run`（ステートマシンの`post_present`）が決める。delay方式では何もしない。
/// `hint`: (次に要る相手の入力の`apply_frame`, マッチの始まりのD)
pub fn post_present_with(
    hint: (u32, u8),
    st: &mut PlayState,
    mem: &mut dyn PlayMem,
    run: &mut dyn FnMut(&mut GameWindow<'_>) -> After,
) -> PostFrame {
    if let Some(f) = st.fault {
        return PostFrame::Broken(f);
    }
    st.hint = Hint {
        remote_next: hint.0,
        delay: hint.1,
    };
    let t0 = mem.now_us();
    let a = run(&mut GameWindow {
        mem: &mut *mem,
        st: &mut *st,
    });
    if matches!(a, After::Resim { .. }) {
        let dt = mem.now_us().saturating_sub(t0);
        st.stats.resim_frame_time.add(dt);
    }
    match st.fault {
        Some(f) => {
            st.set_redirect(mem, false);
            PostFrame::Broken(f)
        }
        None => PostFrame::Done(a),
    }
}

#[cfg(test)]
pub fn post_present(rb: &mut Rollback, st: &mut PlayState, mem: &mut dyn PlayMem) -> PostFrame {
    let hint = (rb.remote_next(), rb.seg_delay());
    post_present_with(hint, st, mem, &mut |w| rb.post_present(w))
}

pub fn summary_lines(s: &PlayStats, fault: Option<Fault>) -> Vec<String> {
    vec![
        format!(
            "巻き戻し（製品の処理フロー）: フレーム {} のうち描画だけ {}。本物の tick {}・進め直しの tick 確定 {} / 予測 {}（確定していない tick {}）。コピー {}・書き戻し {}・範囲の表を埋めた回 {}",
            s.frames,
            s.render_only,
            s.live_ticks,
            s.resim_confirmed_ticks,
            s.resim_predicted_ticks,
            s.unconfirmed_ticks,
            s.saves,
            s.restores,
            s.layout_fills
        ),
        format!(
            "巻き戻し（製品の処理フロー）: 時間 コピー 平均 {} / 最大 {} ms（n = {}）・書き戻し 平均 {} / 最大 {} ms（n = {}）・進め直しの tick 1 回 平均 {} / 最大 {} ms（n = {}）・進め直しのあった Present の後の全体 平均 {} / 最大 {} ms（n = {}）",
            s.save_time.mean_ms(),
            s.save_time.max_ms(),
            s.save_time.n,
            s.restore_time.mean_ms(),
            s.restore_time.max_ms(),
            s.restore_time.n,
            s.resim_tick_time.mean_ms(),
            s.resim_tick_time.max_ms(),
            s.resim_tick_time.n,
            s.resim_frame_time.mean_ms(),
            s.resim_frame_time.max_ms(),
            s.resim_frame_time.n
        ),
        format!(
            "巻き戻し（製品の処理フロー）: 予測の間の領域の外の確保 {}・解放（前からあるブロック {}（うち CRT へ渡さなかった {}） / 予測の間に生まれたブロック {}）・書き戻しの時点で予測の間に生まれて生きていた外のブロック {}",
            s.pred_out_allocs,
            s.pred_out_frees_old,
            s.pred_out_frees_held,
            s.pred_out_frees_born,
            s.pred_out_alive_at_restore
        ),
        format!(
            "巻き戻し（製品の処理フロー）: コピーの範囲の外のリストのノード 1 回のコピーで最大 {}（バックアップの枠が足りなかった {}・読めなかった {}・書き戻せなかった {}・リストの上限 {CHAIN_CAP} 個を越えて調べなかった {}）・アドレスが動いたブロックを元のアドレスへ書き戻した書き戻し {}",
            s.outside_nodes_max,
            s.nodes_over,
            s.nodes_unreadable,
            s.nodes_unwritten,
            s.chain_over_max,
            s.places_moved_back
        ),
        format!(
            "巻き戻し（製品の処理フロー）: バックアップした ScreenEffect の本体（コピーの範囲の外。0x38 B）1 回のコピーで最大 {}・書き戻し {}（うち中身が違っていた {}）・バックアップの枠が足りなかった {}・読めなかった {}・書き戻せなかった {}・監視の外で解放されていて止めた {}",
            s.bodies_max,
            s.bodies_restored,
            s.bodies_changed,
            s.bodies_over,
            s.bodies_unreadable,
            s.bodies_unwritten,
            s.bodies_freed
        ),
        format!(
            "巻き戻し（製品の処理フロー）: 境目 場面の要求 {}・確定していない tick のリストの変化 {}（確定した tick の変化 {}）・走査が 1 {} / 0 か負 {}・ワードを取らなかった tick {}。SE ほかを記録できなかった {} / 戻せなかった {}。取得できなかったフレーム {}。落とした確定のワード {} / CHECK {}",
            s.scene_ticks,
            s.list_holds,
            s.list_changes_confirmed,
            s.stopped_ticks,
            s.abnormal_ticks,
            s.unfed_ticks,
            s.outputs_uncaptured,
            s.outputs_unrestored,
            s.capture_full,
            s.confirmed_dropped,
            s.checks_dropped
        ),
        format!(
            "巻き戻し（製品の処理フロー）: 描画が消す欄 表 {} 行・コピーの中で描画の後の値に置き換えた欄 {}（コピー {} 回 × {} 行のうち。断った {}）",
            s.reset_rows, s.reset_changed, s.saves, s.reset_rows, s.reset_refused
        ),
        format!(
            "巻き戻し（製品の処理フロー）: 陣の背景（中の名前は Stage）の VM の本数 最大 {}（写す上限 {}。越えて写さなかった陣 {}）・書き戻しで背景の VM を書き戻した {}（書き戻し × 陣のうち）",
            s.bg_count_max, BG_VM_MAX, s.bg_over, s.bg_restored
        ),
        se_summary_line(&s.se),
        match fault {
            None => "巻き戻し（製品の処理フロー）: 食い違い なし".to_string(),
            Some(f) => format!(
                "巻き戻し（製品の処理フロー）: 食い違いで止めた（{}）",
                f.text()
            ),
        },
    ]
}

pub const STRAY_REC_CAP: usize = 16;

/// 監視の外で起きた領域の外の解放の記録（書き戻しを待っている間のもの）。
/// `ptr`: 解放したアドレス / `flags`: それが何だったか（下の定数の組み合わせ） / `frame`: コピーしたフレーム
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StrayRec {
    /// free（`0x47B163`）を呼んだ所の戻りアドレス。operator deleteはfreeへ`jmp`するのでdeleteを呼んだ所になる（推定）。
    pub ret: u32,
    pub ptr: u32,
    pub flags: u32,
    pub frame: u32,
}

impl StrayRec {
    /// コピーの範囲の外のノード。
    pub const NODE: u32 = 1;
    /// 予測の間に解放を保留したブロック（`freed_held`）。
    pub const HELD: u32 = 2;
    /// コピーの表のブロック・配列・`.data`の範囲の先頭。
    pub const BLOCK: u32 = 4;
    /// バックアップしたScreenEffectの本体。監視の外で解放されると書き戻しは[`Fault::BodyFreed`]で止まる。
    pub const BODY: u32 = 8;
}

/// 巻き戻し用の領域の使用量（起動時からの合計）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ArenaUse {
    /// 使った所の終わりの最大と領域の大きさ（バイト）。
    pub top_max: u32,
    pub size: u32,
    /// 領域に入らずCRTへ回した確保の数。進め直しで繰り返した分も数える。
    pub full: u32,
    /// 領域のブロックを別のスレッドが解放しようとした数（ブロックは使用中のまま残る）。
    pub foreign_frees: u32,
    /// 領域のブロックの解放をアロケータが断った数（二重・途中のアドレス・壊れた先頭）。
    pub bad_frees: u32,
    /// 解放で中身を0で埋められなかった数。
    pub unzeroed: u32,
}

/// 領域の使用量を本ログの1行にする。CRTへ回したブロックは書き戻されないので1回でもあれば知らせる。
/// 断った解放と0で埋められなかった解放は0の見込みなので起きたときだけ書く。
pub fn arena_line(u: &ArenaUse) -> String {
    let mib = |b: u32| f64::from(b) / f64::from(1u32 << 20);
    let broken = if u.bad_frees == 0 && u.unzeroed == 0 {
        String::new()
    } else {
        format!(
            "・断った解放 {} 回・0 で埋められなかった解放 {} 回",
            u.bad_frees, u.unzeroed
        )
    };
    format!(
        "巻き戻し（製品の処理フロー）: 専用メモリ（起動時からの合計） 使用量の最大 {:.2} / {:.2} MiB・満杯で確保できなかった {} 回・別スレッドからの解放 {} 回{broken}{}",
        mib(u.top_max),
        mib(u.size),
        u.full,
        u.foreign_frees,
        if u.full == 0 {
            ""
        } else {
            "。専用メモリが不足しました。入らなかった分は巻き戻しの対象外です"
        }
    )
}

/// 監視の外の解放と、書き戻すときに中身が変わっていた範囲の外のノードを本ログの行にする。
/// `stray`: 予測のtickの後で書き戻しの前に監視の外で起きた領域の外の解放の数（ゲームのスレッドの分）。BGMの通知`0x43F890`の解放もここに入る
/// `held_untracked`・`out_untracked`: アドレスを記録できなかった解放と確保の数
pub fn hold_lines(
    changed: &[ChangedNode],
    other: u32,
    stray: u32,
    held_untracked: u32,
    out_untracked: u32,
    recs: &[StrayRec],
) -> Vec<String> {
    let mut v = vec![format!(
        "巻き戻し（製品の処理フロー）: 予測の後・書き戻しの前に監視の外で起きた領域の外の解放 {stray}・アドレスを記録できなかった解放 {held_untracked} / 確保 {out_untracked}"
    )];
    let yn = |r: &StrayRec, bit: u32| {
        if r.flags & bit != 0 {
            "はい"
        } else {
            "いいえ"
        }
    };
    for (i, r) in recs.iter().enumerate() {
        v.push(format!(
            "巻き戻し（製品の処理フロー）: 監視の外の解放 {}件目: 呼び手 {:#010X}・ポインタ {:#010X}・範囲の外のノード {}・解放を保留したアドレス {}・コピーの表のブロック {}・ScreenEffect の本体 {}・コピーのフレーム {}",
            i + 1,
            r.ret,
            r.ptr,
            yn(r, StrayRec::NODE),
            yn(r, StrayRec::HELD),
            yn(r, StrayRec::BLOCK),
            yn(r, StrayRec::BODY),
            r.frame
        ));
    }
    let kinds: Vec<String> = changed
        .iter()
        .filter(|c| c.n != 0)
        .map(|c| {
            format!(
                "毎フレーム {:#010X}・外すとき {:#010X}・頭 {:#010X}・this {:#010X} が {} 回",
                c.on_tick, c.on_remove, c.head, c.this, c.n
            )
        })
        .collect();
    if !kinds.is_empty() || other != 0 {
        v.push(format!(
            "巻き戻し（製品の処理フロー）: 書き戻しのとき中身が変わっていた範囲の外のノード（コピーのときの値）: {}{}",
            kinds.join(" / "),
            if other != 0 {
                format!(" / ほか {other} 回")
            } else {
                String::new()
            }
        ));
    }
    v
}

/// ステートマシンの集計（`higanr_core::rollback::Stats`）を本ログの行にする。数は接続の合計。`PlayStats`はゲーム側の集計でこれとは別。
/// `faults`が0でなければこのプログラムの不具合。
pub fn core_stats_lines(c: &higanr_core::rollback::Stats) -> Vec<String> {
    vec![
        format!(
            "巻き戻し（状態機械）: 入力の地点の更新 確定の状態の上の本物のワード {} / 相手のワードは本物で状態は未確定 {} / 予測のワード {}。進め直し {}（うち入力の地点で行った分 {}）・その中の更新 確定 {} / 予測 {}。コピー {}・書き戻し {}",
            c.live_confirmed,
            c.live_unconfirmed_real,
            c.live_predicted,
            c.resims,
            c.stall_rewinds,
            c.resim_confirmed_ticks,
            c.resim_predicted_ticks,
            c.saves,
            c.restores
        ),
        format!(
            "巻き戻し（状態機械）: 待ち 先に行き過ぎ {} / 境目 {} / 時刻合わせ {}（うち seg の頭の 300 フレーム以降 {}）。保留 立てた {}（場面の終わり {} / 消えて続けた {} / 立て直した {}）。捨てた tick {}・取得のやり直し {}・N − F の最大 {}・場面の境目 {}・同じフレームに違うワード {}・内部の食い違い {}",
            c.waits_ahead,
            c.waits_boundary,
            c.waits_sync,
            c.waits_sync_late,
            c.holds_set,
            c.holds_ended,
            c.holds_released,
            c.holds_rearmed,
            c.discarded_ticks,
            c.recaptured,
            c.max_ahead_seen,
            c.scenes_ended,
            c.conflicts,
            c.faults
        ),
        sync_lead_line(c),
        seg_d_line(c),
    ]
}

/// 時刻合わせの見積もりの行。単位はフレーム（正 = 自分が相手より先）。計算の式は`higanr_core::rollback`の`sync_sample`。
/// 見積もりはマッチの終わりで捨てられるのでサンプルごとの値を接続の間ずっと集計したものを出す。
fn sync_lead_line(c: &higanr_core::rollback::Stats) -> String {
    use higanr_core::rollback::SYNC_UNIT;
    if c.sync_samples == 0 {
        return "巻き戻し（状態機械）: 時刻合わせの見積もり（先にいるフレーム数。正 = 自分が先）: 標本なし".to_string();
    }
    let unit = f64::from(SYNC_UNIT);
    let mean = c.sync_lead_sum as f64 / f64::from(c.sync_samples) / unit;
    format!(
        "巻き戻し（状態機械）: 時刻合わせの見積もり（先にいるフレーム数。正 = 自分が先）: 標本 {} 個・平均 {:.2} / 最大 {:.2} / 最小 {:.2}",
        c.sync_samples,
        mean,
        f64::from(c.sync_lead_max) / unit,
        f64::from(c.sync_lead_min) / unit
    )
}

/// マッチごとの始まりのDの行。Dが決まった順に古い方から並べる。出すのは新しい`SEG_D_LOG`個まで。
/// ゲストがDを知らずに取得を待った数（ホストのそのマッチの最初のINPUTを待った分）も添える。
fn seg_d_line(c: &higanr_core::rollback::Stats) -> String {
    let n = (c.seg_d_count as usize).min(higanr_core::rollback::SEG_D_LOG);
    let start = if (c.seg_d_count as usize) > n {
        (c.seg_d_count as usize) % higanr_core::rollback::SEG_D_LOG
    } else {
        0
    };
    let mut ds = String::new();
    for k in 0..n {
        let i = (start + k) % higanr_core::rollback::SEG_D_LOG;
        if let Some(&(seg, d)) = c.seg_d_log.get(i) {
            if !ds.is_empty() {
                ds.push(' ');
            }
            ds.push_str(&format!("seg{seg}=D{d}"));
        }
    }
    format!(
        "巻き戻し（状態機械）: seg ごとの D（決まった順。{} 個のうち新しい {} 個）: {}。ゲストが D 未定で取得を待った回 {}",
        c.seg_d_count, n, ds, c.delay_waits
    )
}

// 確保・解放のフック地点の番号。callocのほかは`ALLOC_SITES`の行の番号。
pub const SITE_MALLOC: usize = 2;
pub const SITE_NEW: usize = 3;
pub const SITE_FREE: usize = 4;
pub const SITE_CALLOC: usize = SITE_COUNT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayInstall {
    /// rollbackを使わない実行なので何も書いていない。
    NotWanted,
    /// 入口のアドレスがないか、表の検査かバイト列の照合に失敗した。1バイトも書いていない。
    Refused,
    /// 書いた。順に、malloc・new・free・calloc・走査のcallを書けたかどうか。途中の1つが書けなくても書けた所は残る。
    Written([bool; 5]),
}

impl PlayInstall {
    pub fn all_written(&self) -> bool {
        matches!(self, PlayInstall::Written(w) if w.iter().all(|&b| b))
    }
}

pub trait PlayHooks {
    fn entry(&self, site: usize) -> u32;
    fn set_trampoline(&mut self, site: usize, addr: u32);
    fn scan_entry(&self) -> u32;
    fn set_scan_original(&mut self, addr: u32);
}

struct HooksHost<'a>(&'a mut dyn PlayHooks);

impl EntryHost for HooksHost<'_> {
    fn entry_address(&self, site: usize) -> u32 {
        self.0.entry(site)
    }
    fn set_trampoline(&mut self, site: usize, addr: u32) {
        self.0.set_trampoline(site, addr);
    }
}

/// 書き換える5か所。番号（走査のcallは`usize::MAX`）と表の行のペア。並びは`PlayInstall::Written`と同じ。
fn play_sites() -> [(usize, &'static SiteDef); 5] {
    [
        (SITE_MALLOC, &ALLOC_SITES[SITE_MALLOC]),
        (SITE_NEW, &ALLOC_SITES[SITE_NEW]),
        (SITE_FREE, &ALLOC_SITES[SITE_FREE]),
        (SITE_CALLOC, &CALLOC_SITES[0]),
        (usize::MAX, &RESIM_SITES[0]),
    ]
}

/// 確保・解放の入口3つ・calloc・走査のcallの5か所を書き換える。
/// 先に5か所全部の表の検査とバイト列の照合をし、1つでも合わなければ1バイトも書かない。
pub fn install_play(
    wish: Mode,
    env: &mut dyn DetourEnv,
    hooks: &mut dyn PlayHooks,
    forbidden: &[AddrRange],
    out: &mut dyn Write,
) -> PlayInstall {
    if !install_wanted(wish) {
        let _ = writeln!(
            detail_out(out),
            "巻き戻し（製品の処理フロー）: rollback を望んでいない実行なので確保・解放・calloc・走査の入口は書きません"
        );
        return PlayInstall::NotWanted;
    }
    let sites = play_sites();
    for (site, def) in sites {
        let entry = if site == usize::MAX {
            hooks.scan_entry()
        } else {
            hooks.entry(site)
        };
        if entry == 0 {
            let _ = writeln!(
                out,
                "巻き戻し（製品の処理フロー）: フック地点 {} の入口のアドレスが無いのでどこにも書きません。",
                def.name
            );
            return PlayInstall::Refused;
        }
        if let Err(e) = check_table(core::slice::from_ref(def), forbidden) {
            let _ = writeln!(
                out,
                "巻き戻し（製品の処理フロー）: フック地点 {} の表の検査に失敗した（{e:?}）のでどこにも書きません。",
                def.name
            );
            return PlayInstall::Refused;
        }
    }
    let mut all_match = true;
    let mut checks = Vec::new();
    for (_, def) in sites {
        let mut now = [0u8; higanr_core::patch::MAX_PATCH_LEN];
        let n = def.expected.len().min(now.len());
        let line = if !env.read_code(def.addr, &mut now[..n]) {
            all_match = false;
            "読めない".to_string()
        } else if &now[..n] != def.expected {
            all_match = false;
            format!(
                "不一致（いま {} / 期待 {}）",
                hex_bytes(&now[..n]),
                hex_bytes(def.expected)
            )
        } else {
            "一致".to_string()
        };
        checks.push(format!(
            "巻き戻し（製品の処理フロー）: 照合 {} 0x{:08X}: {line}",
            def.name, def.addr
        ));
    }
    // 全部合ったときは詳細なログにだけ出す。合わなければどの地点かが分かるように簡潔なログにも出す。
    {
        let o: &mut dyn Write = if all_match { &mut detail_out(out) } else { out };
        for l in &checks {
            let _ = writeln!(o, "{l}");
        }
    }
    if !all_match {
        let _ = writeln!(
            out,
            "巻き戻し（製品の処理フロー）: 5 フック地点のうち一致しないフック地点があるのでどこにも書きません。"
        );
        return PlayInstall::Refused;
    }
    let mut written = [false; 5];
    for (i, (site, def)) in sites.into_iter().enumerate() {
        if site == usize::MAX {
            let entry = hooks.scan_entry();
            let r = hook::install_call_hook_at(env, def, entry, &mut |_, original| {
                hooks.set_scan_original(original);
            });
            hook::write_report(out, def, &r);
            written[i] = r.written();
            if !written[i] {
                // 元の飛び先は書く前に設定されるので書けなかったら0に戻す。残すと走査のcallが書き換え済みに見える。
                hooks.set_scan_original(0);
            }
        } else {
            let mut host = HooksHost(&mut *hooks);
            let mut denv = SiteDetourEnv {
                inner: &mut *env,
                host: &mut host,
                site,
            };
            let r = detour::install_detour(&mut denv, def, forbidden);
            detour::write_report(out, def, &r);
            written[i] = r.written();
        }
    }
    let o: &mut dyn Write = if written.iter().all(|&w| w) {
        &mut detail_out(out)
    } else {
        out
    };
    let _ = writeln!(
        o,
        "巻き戻し（製品の処理フロー）: 書いたフック地点 {}",
        sites
            .iter()
            .zip(written)
            .map(|((_, d), w)| format!("{}={}", d.name, u8::from(w)))
            .collect::<Vec<_>>()
            .join(" ")
    );
    PlayInstall::Written(written)
}

/// 走査のcallを書けなかった理由。簡潔なログには`noun`の短い語で出し、詳しい文は詳細なログに出す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanFail {
    NoEntry,
    Table,
    Unreadable,
    Mismatch,
    Shape,
    /// 書き込めない。止めたスレッドのEIPが書く範囲にあり続けた・スレッドを止められなかった・ページの保護を変えられなかったのどれか。
    Write,
    /// 文字の数のフィールドが読み書きできるページにない。
    OutputPage,
}

impl ScanFail {
    pub fn noun(self) -> &'static str {
        match self {
            ScanFail::NoEntry => "入口のアドレス無し",
            ScanFail::Table => "表の検査不能",
            ScanFail::Unreadable => "読み取り不能",
            ScanFail::Mismatch => "不一致",
            ScanFail::Shape => "命令の形が不一致",
            ScanFail::Write => "書き込み不能",
            ScanFail::OutputPage => "文字の数のフィールドが書き込み不能",
        }
    }
}

/// 走査のcall（`RESIM_SITES[0]`）だけを書き換える。確保・解放・callocの入口は書かない。
/// 観戦者の早送りとリプレイの高速再生（再生中にSkipを押したとき）が使う。どちらも走査のラッパーの中で余分に更新するだけ。マッチの同期方式とは関わらない。
/// 照合は`install_call_hook_at`がする。ほかのスレッドを止めた後にも読み直し、合わなければ何も書かない。
/// 書けなかったときは先に設定された元の飛び先を0に戻す。残すと走査のcallが書き換え済みに見える。
pub fn install_scan_call(
    env: &mut dyn hook::HookEnv,
    hooks: &mut dyn PlayHooks,
    forbidden: &[AddrRange],
    out: &mut dyn Write,
) -> Result<(), ScanFail> {
    let def = &RESIM_SITES[0];
    let entry = hooks.scan_entry();
    if entry == 0 {
        let _ = writeln!(
            out,
            "走査の包みの入口のアドレスが無いのでどこにも書きません。"
        );
        return Err(ScanFail::NoEntry);
    }
    if let Err(e) = check_table(core::slice::from_ref(def), forbidden) {
        let _ = writeln!(
            out,
            "走査の call の表の検査に失敗した（{e:?}）のでどこにも書きません。"
        );
        return Err(ScanFail::Table);
    }
    let r = hook::install_call_hook_at(env, def, entry, &mut |_, original| {
        hooks.set_scan_original(original);
    });
    hook::write_report(out, def, &r);
    if r.written() {
        return Ok(());
    }
    hooks.set_scan_original(0);
    Err(match r.outcome {
        hook::Outcome::Refused(hook::Refusal::Unreadable) => ScanFail::Unreadable,
        hook::Outcome::Refused(hook::Refusal::Mismatch(_)) => ScanFail::Mismatch,
        hook::Outcome::Refused(hook::Refusal::Plan(_)) => ScanFail::Shape,
        hook::Outcome::Aborted(hook::Abort::RereadUnreadable) => ScanFail::Unreadable,
        hook::Outcome::Aborted(hook::Abort::RereadMismatch(_)) => ScanFail::Mismatch,
        hook::Outcome::Aborted(_) | hook::Outcome::GaveUp { .. } | hook::Outcome::Written(_) => {
            ScanFail::Write
        }
    })
}

#[cfg(test)]
pub(crate) mod tests {
    //! 偽のゲーム（`FakeGame`。アドレスとワードの表）と本物のステートマシン`Rollback`で`GameWindow`と入口の手順を検証する。
    //! 設置は偽のコード（`MapCode`）で検証する。
    use super::*;
    use crate::hook::HookEnv;
    use crate::rollback_layout::{RbData, RegionKind};
    use crate::rollback_resim::SE_NEAR;
    use crate::rollback_testkit::{
        ARENA_BASE, ARENA_BYTES, FakeGame, LIST_OUTSIDE, STATE, TINT_TICKS,
    };
    use crate::test_code::MapCode;
    #[cfg(dev_assets)]
    use crate::th09_addr::ROLLBACK_EXCLUDED_CALLERS;
    use crate::th09_addr::{
        ASCII_COUNT, FORBIDDEN, FPS_BASE_MS, FPS_DRAWS, FPS_SHOWN, PACING_SITES, REGISTRY_TAIL_OBJ,
        ROLLBACK_BLOCKS, ROLLBACK_DATA, ROLLBACK_PLAY_DATA, SE_ID_CUTIN, SE_ID_CUTIN_SPELL,
        SE_ID_HIT, SE_ID_LAST_LIFE, SITES, SND_BGM_QUEUE, SND_SE_COUNTS, SND_SE_IDS, SOUND_MANAGER,
        STAGE_TINT, STAGE_TINT_AFTER, STAGE_TINT_MODE, STAGE_TINT_RESET_AT, STAGE_TINT_RESET_CODE,
        UPDATE_REGISTRY_BYTES,
    };
    use higanr_core::rollback::Config;
    use higanr_core::wire::{MAX_WORDS, Seat};
    use std::collections::BTreeMap;

    #[cfg(dev_assets)]
    const NOTE: &str = include_str!("../../../analysis/notes/th09_rollback_E1.md");

    /// 進め直しの仕組みの検査はカットインの音を使うのでカットインを`Live`（すぐ鳴らす）にして始める。既定の動きの検査は`the_default_waits_for_both_se_kinds`。
    fn play_state_cutin_live() -> PlayState {
        let mut st = crate::rollback_testkit::play_state();
        st.set_cutin_se(SeTiming::Live);
        st
    }

    fn remote(rb: &Rollback, base: u32, words: &[u16]) -> Input {
        let mut w = [0u16; MAX_WORDS];
        w[..words.len()].copy_from_slice(words);
        Input {
            seg: rb.seg(),
            ack: rb.frame(),
            base,
            lat: None,
            stamp: higanr_core::wire::Stamp::NONE,
            count: words.len() as u8,
            words: w,
        }
    }

    fn frame(
        rb: &mut Rollback,
        st: &mut PlayState,
        g: &mut FakeGame,
        local: u16,
    ) -> (ScanFrame, PostFrame) {
        let mut sent = 0u32;
        let f = scan_point(rb, st, g, &mut || local, &mut |_| sent += 1);
        g.play_and_draw();
        let p = post_present(rb, st, g);
        (f, p)
    }

    #[test]
    fn a_guest_without_the_seg_d_renders_only_and_reads_nothing_until_the_hosts_input() {
        use higanr_core::lockstep::Role;
        use higanr_core::wire::LatChange;
        let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 8).with_role(Role::Guest));
        let mut st = play_state_cutin_live();
        let mut g = FakeGame::new();
        rb.begin_seg(1);
        let (mut reads, mut sent) = (0u32, 0u32);
        for k in 0..3 {
            let f = scan_point(
                &mut rb,
                &mut st,
                &mut g,
                &mut || {
                    reads += 1;
                    0x41
                },
                &mut |_| sent += 1,
            );
            assert!(
                matches!(
                    f,
                    ScanFrame::Ran {
                        step: Step::Wait(Wait::NotCaptured),
                        ..
                    }
                ),
                "{k}: {f:?}"
            );
            g.play_and_draw();
        }
        assert_eq!((reads, sent), (0, 0), "D 未定の間に読んだ・送った");
        assert!(
            g.scans.iter().all(|(order, _)| *order == Order::RenderOnly),
            "D 未定の間に更新を走らせた: {:?}",
            g.scans
        );
        assert_eq!(rb.stats().live_confirmed + rb.stats().live_predicted, 0);
        let mut words = [0u16; MAX_WORDS];
        words[0] = 0x77;
        let host = Input {
            seg: 1,
            ack: 0,
            base: 1,
            lat: Some(LatChange { frame: 0, delay: 1 }),
            stamp: higanr_core::wire::Stamp::NONE,
            count: 1,
            words,
        };
        assert!(matches!(
            rb.on_input(&host),
            higanr_core::lockstep::RecvOutcome::Accepted { .. }
        ));
        let f = scan_point(
            &mut rb,
            &mut st,
            &mut g,
            &mut || {
                reads += 1;
                0x41
            },
            &mut |_| sent += 1,
        );
        assert!(
            matches!(
                f,
                ScanFrame::Ran {
                    step: Step::Ran { frame: 0, .. },
                    ..
                }
            ),
            "{f:?}"
        );
        assert_eq!((reads, sent), (1, 1), "D を知った後に取らない");
    }

    #[test]
    fn a_guest_waiting_for_the_seg_d_retries_in_the_same_frame_after_the_budgeted_wait() {
        use higanr_core::lockstep::Role;
        use higanr_core::wire::LatChange;
        struct Waiting<'a> {
            inner: RbMachine<'a>,
            host: Option<Input>,
            waits: Vec<Wait>,
        }
        impl Machine for Waiting<'_> {
            fn mode(&self) -> Mode {
                self.inner.mode()
            }
            fn delay(&self) -> u8 {
                self.inner.delay()
            }
            fn remote_next(&self) -> u32 {
                self.inner.remote_next()
            }
            fn scene_ended(&self) -> bool {
                self.inner.scene_ended()
            }
            fn captured(&self) -> bool {
                self.inner.captured()
            }
            fn capture(&mut self) -> Result<(), CaptureError> {
                self.inner.capture()
            }
            fn input_point<W: Window>(&mut self, w: &mut W) -> Step {
                self.inner.input_point(w)
            }
            fn wait(&mut self, why: Wait) -> bool {
                self.waits.push(why);
                match self.host.take() {
                    Some(i) => {
                        self.inner.rb.on_input(&i);
                        true
                    }
                    None => false,
                }
            }
        }
        let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 8).with_role(Role::Guest));
        rb.begin_seg(1);
        let mut st = play_state_cutin_live();
        let mut g = FakeGame::new();
        let mut words = [0u16; MAX_WORDS];
        words[0] = 0x77;
        let host = Input {
            seg: 1,
            ack: 0,
            base: 1,
            lat: Some(LatChange { frame: 0, delay: 1 }),
            stamp: higanr_core::wire::Stamp::NONE,
            count: 1,
            words,
        };
        let (mut reads, mut sent) = (0u32, 0u32);
        let mut local = || {
            reads += 1;
            0x41
        };
        let mut send = |_: &Input| sent += 1;
        let mut m = Waiting {
            inner: RbMachine {
                rb: &mut rb,
                local: &mut local,
                send: &mut send,
            },
            host: Some(host),
            waits: Vec::new(),
        };
        let f = scan_point_with(&mut m, &mut st, &mut g);
        assert_eq!(m.waits, vec![Wait::NotCaptured], "待ちの理由と回数");
        assert!(
            matches!(
                f,
                ScanFrame::Ran {
                    step: Step::Ran { frame: 0, .. },
                    ..
                }
            ),
            "待った後、同じフレームで取って更新する: {f:?}"
        );
        let mut rb2 = Rollback::new(Config::rollback(Seat::P1, 1, 8).with_role(Role::Guest));
        rb2.begin_seg(1);
        let mut local2 = || 0x41;
        let mut send2 = |_: &Input| {};
        let mut m2 = Waiting {
            inner: RbMachine {
                rb: &mut rb2,
                local: &mut local2,
                send: &mut send2,
            },
            host: None,
            waits: Vec::new(),
        };
        let f = scan_point_with(&mut m2, &mut st, &mut g);
        assert_eq!(m2.waits, vec![Wait::NotCaptured]);
        assert!(
            matches!(
                f,
                ScanFrame::Ran {
                    step: Step::Wait(Wait::NotCaptured),
                    ..
                }
            ),
            "{f:?}"
        );
        drop(m);
        assert_eq!((reads, sent), (1, 1));
    }

    #[test]
    fn gates_are_closed_in_delay_mode() {
        for controlled in [false, true] {
            assert!(!redirect_wanted(Mode::Delay, controlled), "{controlled}");
        }
        assert!(!redirect_wanted(Mode::Rollback, false));
        assert!(redirect_wanted(Mode::Rollback, true));
        assert!(!install_wanted(Mode::Delay));
        assert!(install_wanted(Mode::Rollback));
    }

    #[test]
    fn delay_mode_never_redirects_watches_or_snapshots() {
        for mode in [Mode::Delay, Mode::Rollback] {
            let cfg = match mode {
                Mode::Delay => Config::delay_mode(Seat::P1, 1),
                Mode::Rollback => Config::rollback(Seat::P1, 1, 8),
            };
            let mut rb = Rollback::new(cfg);
            let mut st = play_state_cutin_live();
            let mut g = FakeGame::new();
            let mut ran = 0;
            for k in 0..240u32 {
                if k >= 3 {
                    let base = k - 2;
                    let inp = remote(&rb, base, &[(base as u16) & 0x3F]);
                    rb.on_input(&inp);
                }
                let (f, _) = frame(&mut rb, &mut st, &mut g, (k as u16) & 0x7);
                if matches!(
                    f,
                    ScanFrame::Ran {
                        step: Step::Ran { .. },
                        ..
                    }
                ) {
                    ran += 1;
                }
            }
            assert!(ran > 100, "{mode:?}: 進んだ tick {ran}");
            assert_eq!(st.fault(), None, "{mode:?}");
            match mode {
                Mode::Delay => {
                    assert_eq!(g.redirect_on_calls, 0, "delay 方式で確保の向け先を開いた");
                    assert_eq!(g.watch_on_calls, 0, "delay 方式で監視を立てた");
                    assert_eq!((g.copy_outs, g.copy_ins), (0, 0), "delay 方式でコピーした");
                    assert_eq!(st.stats().saves, 0);
                    assert!(
                        g.scans.iter().all(|(_, resim)| !resim),
                        "delay 方式で進め直した"
                    );
                }
                Mode::Rollback => {
                    assert!(
                        g.redirect_on_calls > 0,
                        "rollback のモードでゲートが開かない"
                    );
                    assert!(
                        g.copy_outs > 0 && g.copy_ins > 0,
                        "rollback のモードで写していない"
                    );
                    assert!(g.watch_on_calls > 0, "予測の間に監視を立てていない");
                }
            }
        }
    }

    #[test]
    fn restore_brings_back_the_registry_and_the_supervisor_fields() {
        let mut g = FakeGame::new();
        let mut st = play_state_cutin_live();
        g.mem.insert(REGISTRY_TAIL_OBJ + 8, 0x5AB);
        let reg0 = g.registry();
        let state0 = g.get(STATE);
        {
            let mut w = GameWindow {
                mem: &mut g,
                st: &mut st,
            };
            w.save(10);
        }
        for off in (0..UPDATE_REGISTRY_BYTES).step_by(4) {
            g.mem.insert(UPDATE_REGISTRY + off, 0xB000 + off);
        }
        g.mem.insert(SUP_FIELDS[0], 3);
        g.mem.insert(SUP_FIELDS[1], 5);
        g.mem.insert(STATE, 999);
        g.mem.insert(REGISTRY_TAIL_OBJ + 8, 0x7AB);
        {
            let mut w = GameWindow {
                mem: &mut g,
                st: &mut st,
            };
            w.restore(10);
        }
        assert_eq!(st.fault(), None);
        assert_eq!(g.registry(), reg0, "つなぎの 0x40 B が戻らない");
        assert_eq!(
            (g.get(SUP_FIELDS[0]), g.get(SUP_FIELDS[1])),
            (2, 2),
            "Supervisor の 2 欄"
        );
        assert_eq!(g.get(STATE), state0);
        assert_eq!(st.front, 10);
        let placed = st.snap.expect("写しがある").layout;
        for a in SUP_FIELDS {
            assert!(
                !FakeGame::in_regions(&placed, a),
                "{a:08X} がコピーの範囲にある（検査の前提が崩れた）"
            );
        }
        assert!(FakeGame::in_regions(&placed, UPDATE_REGISTRY + 0x3C));
        // レジストリの後ろの16 Bはリストではない（ファイルの読み込みの処理と見られる）。中のハンドルを書き戻さないようにコピーしない。
        assert!(!FakeGame::in_regions(&placed, REGISTRY_TAIL_OBJ));
        assert_eq!(
            g.get(REGISTRY_TAIL_OBJ + 8),
            0x7AB,
            "後ろの 16 B を書き戻した"
        );
    }

    /// リストの先頭と背景のVMの配列をコピーしない表（対照）。
    fn base_tables() -> Tables {
        Tables {
            data: ROLLBACK_DATA,
            vm_arrays: &[],
            ..Tables::th09_play()
        }
    }

    #[test]
    fn without_the_registry_row_the_list_mismatch_is_caught() {
        let mut g = FakeGame::new();
        let mut st = PlayState::new(base_tables(), ARENA_BASE, ARENA_BYTES).unwrap();
        {
            let mut w = GameWindow {
                mem: &mut g,
                st: &mut st,
            };
            w.save(4);
        }
        g.mem.insert(UPDATE_REGISTRY + 0x14, 0xDEAD);
        {
            let mut w = GameWindow {
                mem: &mut g,
                st: &mut st,
            };
            w.restore(4);
        }
        assert_eq!(
            g.get(UPDATE_REGISTRY + 0x14),
            0xDEAD,
            "足す前の表でつなぎが戻った（対照が崩れた）"
        );
        assert_eq!(st.fault(), Some(Fault::ListNotRestored));
    }

    #[test]
    fn list_diverge_names_the_node_whose_next_was_not_put_back() {
        let reg = UPDATE_REGISTRY;
        let draw = UPDATE_REGISTRY + UPDATE_DRAW_HEAD;
        let (sup, a, b) = (SUPERVISOR + 0x40, 0x0071_0000u32, 0x0071_0100u32);
        let chain_of = |m: &BTreeMap<u32, u32>| {
            let mut c = ListChain::EMPTY;
            let h = list_chain_with(&mut |x| Some(m.get(&x).copied().unwrap_or(0)), &mut c);
            assert_eq!(
                h,
                list_signature_with(&mut |x| Some(m.get(&x).copied().unwrap_or(0))),
                "控えつきのダイジェストが違う"
            );
            c
        };
        let mut m = BTreeMap::from([(reg + UPDATE_NEXT, sup), (sup + UPDATE_NEXT, a)]);
        let layout = *play_state_cutin_live().plan();
        let want = chain_of(&m);
        assert_eq!(want.list(0), &[reg, sup, a]);
        assert_eq!(want.list(1), &[draw]);
        assert_eq!(list_diverge(&layout, &want, &want), None, "同じ並び");
        m.insert(sup + UPDATE_NEXT, b);
        m.insert(b + UPDATE_NEXT, a);
        let d = list_diverge(&layout, &want, &chain_of(&m)).expect("分かれた");
        assert_eq!(
            d,
            ListDiag {
                list: 0,
                index: 2,
                before: sup,
                want: a,
                got: b,
                before_in_snap: false,
                want_len: 3,
                got_len: 4,
            }
        );
        assert!(d.text().contains("コピーの範囲の外"), "{}", d.text());
        let mut m2 = BTreeMap::from([(reg + UPDATE_NEXT, a), (draw + UPDATE_NEXT, b)]);
        let d2 = list_diverge(&layout, &want, &chain_of(&m2)).expect("分かれた");
        assert_eq!((d2.list, d2.index, d2.before, d2.got), (0, 1, reg, a));
        assert!(d2.before_in_snap, "レジストリはコピーの範囲の中");
        m2.insert(reg + UPDATE_NEXT, sup);
        m2.insert(sup + UPDATE_NEXT, a);
        let d3 = list_diverge(&layout, &want, &chain_of(&m2)).expect("描画の列が分かれた");
        assert_eq!(
            (d3.list, d3.index, d3.before, d3.want, d3.got),
            (1, 1, draw, 0, b)
        );
    }

    #[test]
    fn restore_refuses_what_it_cannot_put_back() {
        let mut g = FakeGame::new();
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        g.mem.insert(LIST_OUTSIDE, 8);
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .restore(1);
        assert_eq!(st.fault(), Some(Fault::ListNotRestored));
        let outs = g.copy_outs;
        let scans = g.scans.len();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(2);
        let rep = GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .tick(Tick {
            frame: 2,
            p1: 0,
            p2: 0,
            kind: TickKind::Live,
        });
        assert_eq!(
            (g.copy_outs, g.scans.len(), rep.boundary),
            (outs, scans, true)
        );

        let mut g = FakeGame::new();
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        g.mem.insert(ROLLBACK_BLOCKS[0].ptr_at, 0x0F00_0000);
        let ins = g.copy_ins;
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .restore(1);
        assert_eq!(st.fault(), Some(Fault::PlacesMoved));
        assert_eq!(g.copy_ins, ins, "アドレスが変わったのに書き戻した");
        let d = st.place_diag().expect("動いた範囲を記録していない");
        assert_eq!((d.kind, d.now), (RegionKind::Block(0), Some(0x0F00_0000)));
        assert_ne!(d.was, 0x0F00_0000);
        let t = d.text(&Tables::th09_play());
        assert!(
            t.contains(ROLLBACK_BLOCKS[0].name) && t.contains("0x0F000000"),
            "{t}"
        );

        let mut g = FakeGame::new();
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .restore(2);
        assert_eq!(st.fault(), Some(Fault::NoSnapshot { want: 2 }));
    }

    #[test]
    fn resim_outputs_return_to_the_values_before_the_resim() {
        let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 8));
        let mut st = play_state_cutin_live();
        let mut g = FakeGame::new();
        for k in 0..4u32 {
            let (f, _) = frame(&mut rb, &mut st, &mut g, 0x10 + k as u16);
            assert!(matches!(f, ScanFrame::Ran { .. }), "{k}: {f:?}");
        }
        assert_eq!((rb.frame(), rb.front()), (4, 1));
        g.mem.insert(SOUND_MANAGER + SND_SE_IDS + 5 * 4, 0x33);
        g.mem.insert(SOUND_MANAGER + SND_SE_COUNTS + 5 * 4, 2);
        g.mem.insert(ASCII_COUNT, 7);
        g.mem.insert(SOUND_MANAGER + SND_BGM_QUEUE, 0x55);
        let before = g.outputs();
        let writes_before = g.writes.len();
        let resim_before = g.se_in_resim;
        let inp = remote(&rb, 1, &[0x21, 0x22, 0x23]);
        rb.on_input(&inp);
        let p = post_present(&mut rb, &mut st, &mut g);
        assert_eq!(
            p,
            PostFrame::Done(After::Resim {
                from: 1,
                confirmed: 3,
                predicted: 0
            })
        );
        assert_eq!(
            g.se_in_resim - resim_before,
            3,
            "進め直しの回が SE を積んでいない（検査の前提）"
        );
        // 進め直しの間に積まれたSEは捨てて元の値へ戻し、進め直しで初めて起きたSEだけを`resim_end`が積み直す。
        // BGMの待ち行列・文字の数・前から積まれていたSE（枠5のid 0x33・回数2）は進め直しの前のまま。
        let pushed: Vec<u32> = g.se_pushed.iter().map(|&(id, _)| id).collect();
        assert!(
            !pushed.is_empty(),
            "進め直しで初めて出た SE が 1 つも無い（検査の前提）"
        );
        assert_eq!(st.stats().se.replayed as usize, pushed.len());
        let (se_before, rest_before) = before.split_at(24);
        let after = g.outputs();
        let (se_after, rest_after) = after.split_at(24);
        assert_eq!(rest_after, rest_before, "BGM・文字の数が戻らない");
        assert_eq!(
            &se_after[10..12],
            &se_before[10..12],
            "進め直しの前に積まれていた SE が戻らない"
        );
        let queued: Vec<u32> = g.se_queue().iter().map(|&(id, _)| id).collect();
        let mut want = pushed.clone();
        want.dedup();
        assert_eq!(
            queued, want,
            "待ち行列は、積み直した SE のほかに進め直しの回の SE が残っている"
        );
        let ascii_writes = g.writes[writes_before..]
            .iter()
            .filter(|(a, _)| *a == ASCII_COUNT)
            .count();
        assert_eq!(ascii_writes, 1, "戻しの回数");
        assert!(!st.in_resim());
        assert_eq!(st.stats().outputs_unrestored, 0);
        let mut conf = Vec::new();
        st.drain_confirmed(&mut |f, p1, p2| conf.push((f, p1, p2)));
        assert_eq!(
            conf,
            vec![(0, 0, 0), (1, 0x10, 0x21), (2, 0x11, 0x22), (3, 0x12, 0x23)]
        );
    }

    #[test]
    fn a_resim_tick_without_begin_and_end_changes_the_outputs() {
        let mut g = FakeGame::new();
        let mut st = play_state_cutin_live();
        let before = g.outputs();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .tick(Tick {
            frame: 1,
            p1: 1,
            p2: 2,
            kind: TickKind::Predicted,
        });
        assert_ne!(g.outputs(), before);
    }

    /// D = 1・R = 8 のrollbackを`loops`フレーム進める（1フレーム = 走査のラッパー → 鳴らす → Presentの後）。
    /// `feed(rb, k)`: k回目の走査の前に相手の入力を届ける関数 / `local(k)`: k回目に取る自分の入力
    fn run_late(
        g: &mut FakeGame,
        loops: u32,
        feed: &dyn Fn(&mut Rollback, u32),
        local: &dyn Fn(u32) -> u16,
    ) -> (Rollback, PlayState) {
        // 相手のackは自分のNと同じにし、入力だけを遅れて届ける（往路だけ遅いネットワーク）。
        // 毎フレーム予測と進め直しが起きるように時刻合わせは切る。
        let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 8).with_time_sync(false));
        let mut st = play_state_cutin_live();
        rb.begin_seg(1);
        for k in 0..loops {
            feed(&mut rb, k);
            let (f, p) = frame(&mut rb, &mut st, g, local(k));
            assert!(matches!(f, ScanFrame::Ran { .. }), "{k}: {f:?}");
            assert!(matches!(p, PostFrame::Done(_)), "{k}: {p:?}");
        }
        assert_eq!(st.fault(), None);
        (rb, st)
    }

    /// 相手の入力を1ワードずつ3フレーム遅れて届ける（k回目に`apply_frame` k − 2 の入力）。
    /// 予測は最後に届いた入力の繰り返しなので`Live`のtickでは入力の変わり目が本当より2フレーム遅れて現れる。
    fn feed_one_by_one(words: fn(u32) -> u16) -> impl Fn(&mut Rollback, u32) {
        move |rb, k| {
            if k >= 3 {
                let base = k - 2;
                let inp = remote(rb, base, &[words(base)]);
                rb.on_input(&inp);
            }
        }
    }

    /// 相手の入力を4ワードずつまとめて届ける（`apply_frame` 4j + 1〜4j + 4 を 4j + 6回目に）。
    /// まとまりの途中で変わって戻る入力は予測（最後のワードの繰り返し）には現れない。進め直しの確定のtickで初めて出る。
    fn feed_in_bursts(words: fn(u32) -> u16) -> impl Fn(&mut Rollback, u32) {
        move |rb, k| {
            if k >= 6 && (k - 6).is_multiple_of(4) {
                let base = (k - 6) / 4 * 4 + 1;
                let ws: Vec<u16> = (base..base + 4).map(words).collect();
                let inp = remote(rb, base, &ws);
                rb.on_input(&inp);
            }
        }
    }

    /// 相手の入力は`apply_frame` 10・20・30で3 → 5 → 0と変わる。
    fn remote_steps(b: u32) -> u16 {
        match b {
            0..=9 => 0,
            10..=19 => 3,
            20..=29 => 5,
            _ => 0,
        }
    }

    /// 相手の入力は`apply_frame` 10・22・34の1フレームだけ3になる。どれも4ワードずつのまとまり（9〜12・21〜24・33〜36）の途中で上がって下がる。
    fn remote_pulses(b: u32) -> u16 {
        if matches!(b, 10 | 22 | 34) { 3 } else { 0 }
    }

    #[test]
    fn a_remote_event_first_seen_in_a_resim_is_played_once_soon_after() {
        const LOOPS: u32 = 50;
        let mut g = FakeGame::new();
        g.se_noise = false;
        g.se_p2_change = Some(0x20);
        let (rb, st) = run_late(&mut g, LOOPS, &feed_in_bursts(remote_pulses), &|_| 0);
        assert!(
            rb.stats().resims > 5,
            "進め直しが起きていない（検査の前提）"
        );
        assert_eq!(
            g.played_ids(),
            vec![0x23, 0x20, 0x23, 0x20, 0x23, 0x20],
            "出来事ごとにちょうど 1 回鳴らない"
        );
        for (&(draw, id, count), f) in g.se_log.iter().zip([10u32, 11, 22, 23, 34, 35]) {
            assert_eq!(count, 1, "id {id:#X} の回数");
            assert!(
                draw > f && draw - f <= 8 + 1 + 1,
                "id {id:#X}: 出来事のフレーム {f} の後 {} 回目の do_frame で鳴った",
                i64::from(draw) - i64::from(f)
            );
        }
        let se = st.stats().se;
        assert_eq!((se.replayed, se.refused, se.dropped), (6, 0, 0), "{se:?}");
        assert_eq!(se.new_ids, 6, "{se:?}");
        assert_eq!(
            se.live_ids, 0,
            "生きた tick では起きていない（予測は繰り返し）"
        );
        assert!(se.late_max <= 8 + 1, "{se:?}");

        let mut g = FakeGame::new();
        g.se_noise = false;
        g.se_p2_change = Some(0x20);
        g.se_refuse = true;
        let (_, st) = run_late(&mut g, LOOPS, &feed_in_bursts(remote_pulses), &|_| 0);
        assert_eq!(g.played_ids(), Vec::<u32>::new(), "断ったのに鳴った");
        assert_eq!(st.stats().se.refused, 6);
        assert_eq!(st.stats().se.replayed, 0);
    }

    #[test]
    fn a_live_event_shifted_by_the_prediction_is_not_played_twice() {
        let mut g = FakeGame::new();
        g.se_noise = false;
        g.se_p2_change = Some(0x20);
        let (rb, st) = run_late(&mut g, 60, &feed_one_by_one(remote_steps), &|_| 0);
        assert!(
            rb.stats().resims > 10,
            "進め直しが起きていない（検査の前提）"
        );
        assert_eq!(
            g.played_ids(),
            vec![0x23, 0x25, 0x20],
            "出来事ごとにちょうど 1 回鳴らない"
        );
        let se = st.stats().se;
        assert_eq!((se.live_ids, se.new_ids, se.replayed), (3, 0, 0), "{se:?}");
        assert!(se.suppressed >= 3, "{se:?}");
    }

    #[test]
    fn a_local_event_is_played_once_live_and_not_again_by_the_resims() {
        let mut g = FakeGame::new();
        g.se_noise = false;
        g.se_p1_change = Some(0x40);
        let (rb, st) = run_late(&mut g, 60, &feed_one_by_one(|_| 0), &|k| {
            ((k / 6) as u16 + 1).min(15)
        });
        assert!(
            rb.stats().resims > 10,
            "進め直しが起きていない（検査の前提）"
        );
        let played = g.played_ids();
        assert!(played.len() >= 8, "自分の出来事が鳴っていない: {played:?}");
        let want: Vec<u32> = (0..played.len() as u32).map(|i| 0x41 + i).collect();
        assert_eq!(played, want, "二重に鳴った・抜けた・順が違う");
        let se = st.stats().se;
        assert_eq!(se.live_ids as usize, played.len(), "{se:?}");
        assert!(
            se.suppressed + 4 >= se.live_ids && se.suppressed >= 5,
            "進め直しがその tick を走らせ直して抑えた数が見えていない: {se:?}"
        );
        assert_eq!((se.new_ids, se.replayed, se.refused), (0, 0, 0), "{se:?}");
    }

    /// 進め直しを1回する。`ticks`の(種類, フレーム, p2)を順に更新する。
    fn resim_once(g: &mut FakeGame, st: &mut PlayState, ticks: &[(TickKind, u32, u16)]) {
        GameWindow { mem: g, st }.resim_begin();
        for &(kind, frame, p2) in ticks {
            GameWindow { mem: g, st }.tick(Tick {
                frame,
                p1: 0,
                p2,
                kind,
            });
        }
        GameWindow { mem: g, st }.resim_end();
    }

    #[test]
    fn the_round_log_hook_runs_after_confirmed_ticks_only() {
        use crate::replay_save_win::confirmed_hook_calls;
        let mut g = FakeGame::new();
        let mut st = play_state_cutin_live();
        let calls = || confirmed_hook_calls();
        let c0 = calls();
        resim_once(
            &mut g,
            &mut st,
            &[
                (TickKind::Confirmed, 20, 0),
                (TickKind::Predicted, 21, 0),
                (TickKind::Predicted, 22, 0),
                (TickKind::Confirmed, 23, 0),
            ],
        );
        assert_eq!(calls() - c0, 2, "確定の tick の数だけ呼ぶ");
        // `Live`のtickは相手の入力が本物で frame == front のときだけ確定になる。
        st.hint.remote_next = 100;
        st.front = 30;
        let live = |g: &mut FakeGame, st: &mut PlayState, frame| {
            GameWindow { mem: g, st }.tick(Tick {
                frame,
                p1: 0,
                p2: 0,
                kind: TickKind::Live,
            });
        };
        let c1 = calls();
        live(&mut g, &mut st, 30);
        assert_eq!(calls() - c1, 1, "確定した状態の上の本物のワード");
        live(&mut g, &mut st, 45);
        assert_eq!(calls() - c1, 1, "先の予測の状態の上の tick には呼ばない");
        st.hint.remote_next = 0;
        st.front = 50;
        live(&mut g, &mut st, 50);
        assert_eq!(
            calls() - c1,
            1,
            "相手のワードが本物でない（予測のワード）tick には呼ばない"
        );
    }

    #[test]
    fn a_replayed_se_is_remembered_and_the_window_is_two_frames() {
        let mut g = FakeGame::new();
        g.se_noise = false;
        g.se_p2_eq = Some((0x44, 0x35));
        let mut st = play_state_cutin_live();
        g.se_queue_push(7, 0);
        resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 20, 0x44)]);
        assert_eq!(g.se_pushed, vec![(0x35, 0)], "初めての出来事を積み直さない");
        assert_eq!(g.se_queue(), vec![(7, 1), (0x35, 1)]);
        resim_once(&mut g, &mut st, &[(TickKind::Predicted, 20, 0x44)]);
        assert_eq!(
            g.se_pushed.len(),
            1,
            "バックアップに足していない（2 回目が積まれた）"
        );
        for (frame, pushed) in [
            (18, false),
            (19, false),
            (21, false),
            (22, false),
            (17, true),
            (23, true),
        ] {
            let mut g = FakeGame::new();
            g.se_noise = false;
            g.se_p2_eq = Some((0x44, 0x35));
            let mut st = play_state_cutin_live();
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 20, 0x44)]);
            assert_eq!(g.se_pushed.len(), 1);
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, frame, 0x44)]);
            assert_eq!(
                g.se_pushed.len(),
                1 + usize::from(pushed),
                "フレーム {frame}（20 の前後 2 フレームは同じ出来事）"
            );
        }
    }

    #[test]
    fn a_late_pushed_se_is_not_counted_as_the_next_live_ticks() {
        let mut g = FakeGame::new();
        g.se_noise = false;
        g.se_p2_eq = Some((0x44, 0x0E));
        let mut st = play_state_cutin_live();
        g.se_queue_push(0x0E, 0);
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .tick(Tick {
            frame: 30,
            p1: 0,
            p2: 0,
            kind: TickKind::Live,
        });
        assert_eq!(
            st.stats().se.live_ids,
            0,
            "積み直した分を生きた tick の分に数えた"
        );
        g.se_queue_push(0x01, 0); // 後ろの枠に別のSEがあっても先頭の枠から順に読む
        resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 31, 0x44)]);
        assert_eq!(st.stats().se.new_cutin, 1);
        let mut g = FakeGame::new();
        g.se_noise = false;
        g.se_p2_eq = Some((0x44, 0x0E));
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .tick(Tick {
            frame: 30,
            p1: 0,
            p2: 0x44,
            kind: TickKind::Live,
        });
        assert_eq!(st.stats().se.live_ids, 1);
        assert_eq!(
            g.se_queue(),
            vec![(0x0E, 1)],
            "生きた tick は待ち行列に触らない"
        );
        resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 31, 0x44)]);
        assert_eq!(g.se_pushed.len(), 0, "予測の SE と確定の SE が二重に鳴る");
        assert_eq!(st.stats().se.suppressed, 1);
    }

    #[test]
    fn replays_are_dropped_when_the_outputs_were_not_restored_and_a_new_seg_forgets() {
        let mut g = FakeGame::new();
        g.se_noise = false;
        g.se_p2_eq = Some((0x44, 0x35));
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .resim_begin();
        st.outputs.valid = false;
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .tick(Tick {
            frame: 5,
            p1: 0,
            p2: 0x44,
            kind: TickKind::Confirmed,
        });
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .resim_end();
        assert_eq!(g.se_pushed.len(), 0, "戻せていないのに積んだ");
        assert_eq!((st.stats().se.new_ids, st.stats().se.dropped), (1, 1));
        st.begin_seg();
        resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 5, 0x44)]);
        assert_eq!(g.se_pushed.len(), 1, "前の seg のバックアップが残っている");
        let mut g = FakeGame::new();
        g.se_noise = false;
        g.se_p2_eq = Some((0x44, 0x35));
        let mut st = play_state_cutin_live();
        let ticks: Vec<(TickKind, u32, u16)> = (0..40u32)
            .map(|i| (TickKind::Confirmed, 100 + i * 10, 0x44))
            .collect();
        resim_once(&mut g, &mut st, &ticks);
        assert_eq!(g.se_pushed.len(), 32);
        assert_eq!(st.stats().se.dropped, 8);
    }

    #[test]
    fn without_a_capture_the_se_path_leaves_the_queue_alone() {
        let mut g = FakeGame::new();
        g.se_noise = false;
        g.se_p2_eq = Some((0x44, 0x35));
        g.deny_read = Some(ASCII_COUNT);
        let mut st = play_state_cutin_live();
        g.se_queue_push(7, 0);
        resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 20, 0x44)]);
        assert_eq!(st.stats().outputs_uncaptured, 1);
        let se = st.stats().se;
        assert_eq!(
            (se.resim_ids, se.new_ids, se.dropped, se.replayed),
            (0, 0, 0, 0)
        );
        assert_eq!(g.se_pushed.len(), 0);
        assert_eq!(g.se_queue(), vec![(7, 1), (0x35, 1)]);
    }

    fn hit_game(hit: SeTiming, id: u32) -> (FakeGame, PlayState) {
        let mut g = FakeGame::new();
        g.se_noise = false;
        g.se_p2_eq = Some((0x44, id));
        let mut st = play_state_cutin_live();
        st.set_hit_se(hit);
        (g, st)
    }

    #[test]
    fn an_unconfirmed_live_hit_waits_for_the_confirmed_tick_and_sounds_once() {
        let (mut g, mut st) = (FakeGame::new(), play_state_cutin_live());
        g.se_noise = false;
        g.se_p2_eq = Some((0x44, SE_ID_HIT));
        tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
        assert_eq!(g.se_queue(), Vec::<(u32, u32)>::new(), "既定が即時");
        assert_eq!(st.stats().se.hit_mode, SeTiming::Confirmed);
        for id in [SE_ID_HIT, SE_ID_LAST_LIFE] {
            let (mut g, mut st) = hit_game(SeTiming::Confirmed, id);
            tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
            assert_eq!(
                g.se_queue(),
                Vec::<(u32, u32)>::new(),
                "id {id:#X}: 未確定の被弾音を待ち行列に残した"
            );
            g.play_and_draw();
            assert_eq!(
                g.played_ids(),
                Vec::<u32>::new(),
                "id {id:#X}: 確定の前に鳴った"
            );
            let se = st.stats().se;
            assert_eq!((se.hit_waited, se.live_ids), (1, 0), "{se:?}");
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 30, 0x44)]);
            assert_eq!(g.se_pushed, vec![(id, 0)], "id {id:#X}");
            g.play_and_draw();
            assert_eq!(g.played_ids(), vec![id], "id {id:#X}");
            let se = st.stats().se;
            assert_eq!(
                (se.hit_matched, se.replayed_hit, se.replayed),
                (1, 1, 1),
                "{se:?}"
            );
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 30, 0x44)]);
            assert_eq!(g.se_pushed.len(), 1, "id {id:#X}: 2 回目が積まれた");
            let (mut g, mut st) = hit_game(SeTiming::Live, id);
            tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
            assert_eq!(g.se_queue(), vec![(id, 1)], "id {id:#X}: live で待たせた");
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 30, 0x44)]);
            assert_eq!(g.se_pushed.len(), 0, "id {id:#X}");
            let se = st.stats().se;
            assert_eq!(
                (se.hit_waited, se.live_ids, se.suppressed),
                (0, 1, 1),
                "{se:?}"
            );
        }
    }

    #[test]
    fn a_predicted_hit_that_the_confirmation_does_not_repeat_is_never_played() {
        let (mut g, mut st) = hit_game(SeTiming::Confirmed, SE_ID_HIT);
        tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
        g.play_and_draw();
        let words = [(TickKind::Confirmed, 30, 0), (TickKind::Confirmed, 31, 0)];
        resim_once(&mut g, &mut st, &words);
        g.play_and_draw();
        assert_eq!(g.played_ids(), Vec::<u32>::new(), "幻の被弾音が鳴った");
        assert_eq!(g.se_pushed.len(), 0);
        let se = st.stats().se;
        assert_eq!(
            (se.hit_waited, se.hit_matched, se.replayed_hit),
            (1, 0, 0),
            "{se:?}"
        );
        let (mut g, mut st) = hit_game(SeTiming::Live, SE_ID_HIT);
        tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
        g.play_and_draw();
        resim_once(&mut g, &mut st, &words);
        assert_eq!(g.played_ids(), vec![SE_ID_HIT], "live は幻でも鳴る");
    }

    #[test]
    fn a_hit_confirmed_three_or_more_frames_away_still_sounds_once() {
        for d in -6i32..=6 {
            let frame = (30 + d) as u32;
            let near = d.unsigned_abs() <= SE_NEAR;
            let (mut g, mut st) = hit_game(SeTiming::Confirmed, SE_ID_HIT);
            tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
            g.play_and_draw();
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, frame, 0x44)]);
            g.play_and_draw();
            assert_eq!(g.played_ids(), vec![SE_ID_HIT], "d = {d}");
            assert_eq!(st.stats().se.hit_matched, u32::from(near), "d = {d}");

            let (mut g, mut st) = hit_game(SeTiming::Live, SE_ID_HIT);
            tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
            g.play_and_draw();
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, frame, 0x44)]);
            g.play_and_draw();
            assert_eq!(
                g.played_ids().len(),
                1 + usize::from(!near),
                "d = {d}（live の対照）"
            );
        }
    }

    #[test]
    fn a_confirmed_live_hit_sounds_at_once() {
        let (mut g, mut st) = hit_game(SeTiming::Confirmed, SE_ID_HIT);
        st.hint.remote_next = 31;
        st.front = 30;
        tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
        assert_eq!(g.se_queue(), vec![(SE_ID_HIT, 1)], "確定した被弾を待たせた");
        g.play_and_draw();
        assert_eq!(g.played_ids(), vec![SE_ID_HIT]);
        let se = st.stats().se;
        assert_eq!((se.hit_waited, se.live_ids), (0, 1), "{se:?}");
        resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 30, 0x44)]);
        assert_eq!(g.se_pushed.len(), 0, "即座に鳴った被弾がもう 1 回鳴る");
        let (mut g, mut st) = hit_game(SeTiming::Confirmed, SE_ID_HIT);
        st.hint.remote_next = 31;
        st.front = 28;
        tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
        assert_eq!(
            g.se_queue(),
            Vec::<(u32, u32)>::new(),
            "前に未確定が残っている"
        );
    }

    #[test]
    fn a_predicted_resim_tick_does_not_play_or_remember_a_hit() {
        let (mut g, mut st) = hit_game(SeTiming::Confirmed, SE_ID_HIT);
        resim_once(&mut g, &mut st, &[(TickKind::Predicted, 40, 0x44)]);
        assert_eq!(g.se_pushed.len(), 0, "予測の回の被弾音を積んだ");
        let se = st.stats().se;
        assert_eq!(
            (se.resim_ids, se.new_ids, se.suppressed, se.hit_waited),
            (0, 0, 0, 0),
            "{se:?}"
        );
        resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 40, 0x44)]);
        assert_eq!(g.se_pushed, vec![(SE_ID_HIT, 0)]);
        let (mut g, mut st) = hit_game(SeTiming::Live, SE_ID_HIT);
        resim_once(&mut g, &mut st, &[(TickKind::Predicted, 40, 0x44)]);
        assert_eq!(g.se_pushed, vec![(SE_ID_HIT, 0)]);
        let (mut g, mut st) = hit_game(SeTiming::Confirmed, SE_ID_CUTIN);
        resim_once(&mut g, &mut st, &[(TickKind::Predicted, 40, 0x44)]);
        assert_eq!(g.se_pushed, vec![(SE_ID_CUTIN, 0)], "カットインを待たせた");
    }

    #[test]
    fn a_whole_late_run_sounds_each_hit_once_and_only_after_it_is_confirmed() {
        let run = |hit: SeTiming| {
            let mut g = FakeGame::new();
            g.se_noise = false;
            g.se_p2_change = Some(1);
            let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 8).with_time_sync(false));
            let mut st = play_state_cutin_live();
            st.set_hit_se(hit);
            rb.begin_seg(1);
            let feed = feed_one_by_one(remote_steps);
            for k in 0..60 {
                feed(&mut rb, k);
                let (f, p) = frame(&mut rb, &mut st, &mut g, 0);
                assert!(matches!(f, ScanFrame::Ran { .. }), "{k}: {f:?}");
                assert!(matches!(p, PostFrame::Done(_)), "{k}: {p:?}");
            }
            assert_eq!(st.fault(), None);
            assert!(
                rb.stats().resims > 10,
                "進め直しが起きていない（検査の前提）"
            );
            (g, st)
        };
        let (g, st) = run(SeTiming::Confirmed);
        assert_eq!(
            g.played_ids(),
            vec![4, 6, 1],
            "被弾音が 1 回ずつ・順に鳴らない"
        );
        let se = st.stats().se;
        assert_eq!(
            (se.hit_waited, se.hit_matched, se.replayed_hit),
            (1, 1, 1),
            "{se:?}"
        );
        assert_eq!(se.live_ids, 2, "{se:?}");
        let (draw, _, _) = g.se_log[0];
        assert!(
            (12..=12 + 8 + 2).contains(&draw),
            "被弾音が鳴った do_frame: {draw}"
        );
        let (g, st) = run(SeTiming::Live);
        assert_eq!(g.played_ids(), vec![4, 6, 1]);
        assert_eq!(st.stats().se.hit_waited, 0);
        assert_eq!(st.stats().se.live_ids, 3);
        assert!(
            g.se_log[0].0 < draw,
            "live が確定の回より先に鳴らない（待たされたことが検査に見えていない）: live {} / confirmed {draw}",
            g.se_log[0].0
        );

        let mut g = FakeGame::new();
        g.se_noise = false;
        g.se_p2_change = Some(1);
        let (_, st) = run_late(&mut g, 50, &feed_in_bursts(remote_pulses), &|_| 0);
        assert_eq!(g.played_ids(), vec![4, 1, 4, 1, 4, 1]);
        let se = st.stats().se;
        assert_eq!(
            (se.hit_waited, se.hit_matched, se.replayed_hit),
            (0, 0, 3),
            "{se:?}"
        );
    }

    #[test]
    fn live_counts_a_phantom_hit_that_the_confirmation_does_not_repeat() {
        let phantom =
            |se: &crate::rollback_resim::SeStats| se.hit_live_sounded - se.hit_live_matched;
        for id in [SE_ID_HIT, SE_ID_LAST_LIFE] {
            let (mut g, mut st) = hit_game(SeTiming::Live, id);
            tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
            g.play_and_draw();
            assert_eq!(g.played_ids(), vec![id], "id {id:#X}: live で鳴らない");
            let words = [(TickKind::Confirmed, 30, 0), (TickKind::Confirmed, 31, 0)];
            resim_once(&mut g, &mut st, &words);
            let se = st.stats().se;
            assert_eq!(
                (se.hit_live_sounded, se.hit_live_matched, phantom(&se)),
                (1, 0, 1),
                "id {id:#X}: {se:?}"
            );
            assert_eq!((se.hit_waited, se.hit_matched), (0, 0), "{se:?}");
            let (mut g, mut st) = hit_game(SeTiming::Live, id);
            tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 30, 0x44)]);
            let se = st.stats().se;
            assert_eq!(
                (se.hit_live_sounded, se.hit_live_matched, phantom(&se)),
                (1, 1, 0),
                "id {id:#X}: {se:?}"
            );
            assert_eq!(se.hit_matched, 0, "confirmed 側の数に入った: {se:?}");
        }
        for d in -6i32..=6 {
            let frame = (30 + d) as u32;
            let near = d.unsigned_abs() <= SE_NEAR;
            let (mut g, mut st) = hit_game(SeTiming::Live, SE_ID_HIT);
            tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, frame, 0x44)]);
            let se = st.stats().se;
            assert_eq!(
                (se.hit_live_sounded, se.hit_live_matched, phantom(&se)),
                (1, u32::from(near), u32::from(!near)),
                "d = {d}: {se:?}"
            );
            let (mut g, mut st) = hit_game(SeTiming::Confirmed, SE_ID_HIT);
            tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, frame, 0x44)]);
            assert_eq!(
                st.stats().se.hit_matched,
                se.hit_live_matched,
                "d = {d}: 判定が confirmed とずれた"
            );
        }
    }

    #[test]
    fn live_phantom_counts_stay_zero_for_confirmed_runs_and_other_cases() {
        let (mut g, mut st) = hit_game(SeTiming::Confirmed, SE_ID_HIT);
        tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
        resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 30, 0)]);
        let se = st.stats().se;
        assert_eq!(
            (
                se.hit_waited,
                se.hit_matched,
                se.hit_live_sounded,
                se.hit_live_matched
            ),
            (1, 0, 0, 0),
            "{se:?}"
        );
        let l = crate::rollback_resim::se_summary_line(&se);
        assert!(
            !l.contains("live の被弾音"),
            "confirmed の行が変わった: {l}"
        );
        let (mut g, mut st) = hit_game(SeTiming::Live, SE_ID_HIT);
        st.hint.remote_next = 31;
        st.front = 30;
        tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
        resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 30, 0x44)]);
        let se = st.stats().se;
        assert_eq!((se.hit_live_sounded, se.hit_live_matched), (0, 0), "{se:?}");
        let (mut g, mut st) = hit_game(SeTiming::Live, SE_ID_CUTIN);
        tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
        resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 30, 0)]);
        let se = st.stats().se;
        assert_eq!((se.hit_live_sounded, se.hit_live_matched), (0, 0), "{se:?}");
        let (mut g, mut st) = hit_game(SeTiming::Live, SE_ID_HIT);
        tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
        resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 30, 0)]);
        let l = crate::rollback_resim::se_summary_line(&st.stats().se);
        assert!(
            l.contains("鳴らした 1・うち確定の回で見つかった 0・見つからなかった幻の被弾音")
                && l.contains("走り終わりの未確定の分を含む） 1"),
            "{l}"
        );
    }

    #[test]
    fn live_counts_a_hit_first_played_in_a_predicted_resim_tick() {
        let (mut g, mut st) = hit_game(SeTiming::Live, SE_ID_HIT);
        resim_once(&mut g, &mut st, &[(TickKind::Predicted, 40, 0x44)]);
        assert_eq!(g.se_pushed, vec![(SE_ID_HIT, 0)], "live は予測の回でも積む");
        resim_once(&mut g, &mut st, &[(TickKind::Predicted, 40, 0x44)]);
        let se = st.stats().se;
        assert_eq!((se.hit_live_sounded, se.hit_live_matched), (1, 0), "{se:?}");
        resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 40, 0x44)]);
        let se = st.stats().se;
        assert_eq!((se.hit_live_sounded, se.hit_live_matched), (1, 1), "{se:?}");
        let (mut g, mut st) = hit_game(SeTiming::Live, SE_ID_HIT);
        resim_once(&mut g, &mut st, &[(TickKind::Predicted, 40, 0x44)]);
        resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 40, 0)]);
        let se = st.stats().se;
        assert_eq!((se.hit_live_sounded, se.hit_live_matched), (1, 0), "{se:?}");
    }

    #[test]
    fn a_whole_late_run_counts_the_live_hit_as_found_in_the_confirmed_tick() {
        let run = |hit: SeTiming| {
            let mut g = FakeGame::new();
            g.se_noise = false;
            g.se_p2_change = Some(1);
            let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 8).with_time_sync(false));
            let mut st = play_state_cutin_live();
            st.set_hit_se(hit);
            rb.begin_seg(1);
            let feed = feed_one_by_one(remote_steps);
            for k in 0..60 {
                feed(&mut rb, k);
                let (f, p) = frame(&mut rb, &mut st, &mut g, 0);
                assert!(matches!(f, ScanFrame::Ran { .. }), "{k}: {f:?}");
                assert!(matches!(p, PostFrame::Done(_)), "{k}: {p:?}");
            }
            st.stats().se
        };
        let se = run(SeTiming::Live);
        assert_eq!(
            (se.hit_live_sounded, se.hit_live_matched),
            (1, 1),
            "live の被弾 1 回: {se:?}"
        );
        let se = run(SeTiming::Confirmed);
        assert_eq!(
            (se.hit_live_sounded, se.hit_live_matched),
            (0, 0),
            "confirmed で数えた: {se:?}"
        );
    }

    #[test]
    fn holding_a_hit_leaves_the_other_se_in_the_queue_as_they_were() {
        let mut g = FakeGame::new();
        g.se_noise = false;
        g.se_p1_change = Some(0); // p1 = 4 でid 4を積む（被弾音）
        g.se_p2_eq = Some((0x44, SE_ID_CUTIN)); // 被弾音の後ろに0xE
        let mut st = play_state_cutin_live();
        g.se_queue_push(7, 10); // 走査の前からあるSE（7が2回。パンの平均15）
        g.se_queue_push(7, 20);
        g.se_queue_push(SE_ID_HIT, 33); // 走査の前からある被弾音。確定した分なので抜かない
        let live = |g: &mut FakeGame, st: &mut PlayState| {
            GameWindow { mem: g, st }.tick(Tick {
                frame: 30,
                p1: 4,
                p2: 0x44,
                kind: TickKind::Live,
            });
        };
        live(&mut g, &mut st);
        assert_eq!(
            g.se_queue(),
            vec![(7, 2), (SE_ID_HIT, 1), (SE_ID_CUTIN, 1)],
            "順・回数"
        );
        let q = read_se_queue(&mut AsOutputs(&mut g));
        let got: Vec<(u32, i32, u32)> = q.events().map(|(e, c)| (e.id, e.pan, c)).collect();
        assert_eq!(
            got,
            vec![(7, 15, 2), (SE_ID_HIT, 33, 1), (SE_ID_CUTIN, 0, 1)],
            "パンの平均"
        );
        let se = st.stats().se;
        assert_eq!(
            (se.hit_waited, se.live_ids, se.live_cutin),
            (1, 1, 1),
            "{se:?}"
        );
        let (mut g, mut st) = hit_game(SeTiming::Confirmed, SE_ID_HIT);
        g.se_queue_push(7, 0);
        tick_with(&mut g, &mut st, TickKind::Live, 31, 0);
        assert_eq!(g.se_pushed.len(), 0);
        assert_eq!(g.se_queue(), vec![(7, 1)]);
        let mut g = FakeGame::new();
        g.se_noise = false;
        g.se_p1_change = Some(0);
        g.se_p2_eq = Some((0x44, SE_ID_CUTIN));
        g.se_refuse = true;
        let mut st = play_state_cutin_live();
        live(&mut g, &mut st);
        assert_eq!(g.se_queue(), Vec::<(u32, u32)>::new());
        assert_eq!(st.stats().se.refused, 1);
    }

    fn cutin_game(cutin: SeTiming, id: u32) -> (FakeGame, PlayState) {
        let mut g = FakeGame::new();
        g.se_noise = false;
        g.se_p2_eq = Some((0x44, id));
        let mut st = crate::rollback_testkit::play_state();
        st.set_cutin_se(cutin);
        (g, st)
    }

    const CUTIN_IDS: [u32; 2] = [SE_ID_CUTIN, SE_ID_CUTIN_SPELL];

    #[test]
    fn the_default_waits_for_both_se_kinds() {
        let st = crate::rollback_testkit::play_state();
        let se = st.stats().se;
        assert_eq!(
            (se.hit_mode, se.cutin_mode),
            (SeTiming::Confirmed, SeTiming::Confirmed)
        );
        for id in [SE_ID_HIT, SE_ID_LAST_LIFE, SE_ID_CUTIN, SE_ID_CUTIN_SPELL] {
            let (mut g, mut st) = (FakeGame::new(), crate::rollback_testkit::play_state());
            g.se_noise = false;
            g.se_p2_eq = Some((0x44, id));
            tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
            assert_eq!(g.se_queue(), Vec::<(u32, u32)>::new(), "id {id:#X}");
        }
    }

    #[test]
    fn an_unconfirmed_live_cutin_waits_for_the_confirmed_tick_and_sounds_once() {
        for id in CUTIN_IDS {
            let (mut g, mut st) = cutin_game(SeTiming::Confirmed, id);
            tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
            assert_eq!(
                g.se_queue(),
                Vec::<(u32, u32)>::new(),
                "id {id:#X}: 未確定のカットインの音を待ち行列に残した"
            );
            g.play_and_draw();
            assert_eq!(
                g.played_ids(),
                Vec::<u32>::new(),
                "id {id:#X}: 確定の前に鳴った"
            );
            let se = st.stats().se;
            assert_eq!(
                (
                    se.cutin_waited,
                    se.hit_waited,
                    se.live_ids,
                    se.live_cutin,
                    se.live_spell
                ),
                (1, 0, 0, 0, 0),
                "{se:?}"
            );
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 30, 0x44)]);
            assert_eq!(g.se_pushed, vec![(id, 0)], "id {id:#X}");
            g.play_and_draw();
            assert_eq!(g.played_ids(), vec![id], "id {id:#X}");
            let se = st.stats().se;
            assert_eq!(
                (
                    se.cutin_matched,
                    se.replayed_cutin + se.replayed_spell,
                    se.replayed
                ),
                (1, 1, 1),
                "{se:?}"
            );
            assert_eq!(
                (se.cutin_late_sum, se.cutin_late_max),
                (1, 1),
                "確定の回 30 の次の do_frame で積んだ遅れ: {se:?}"
            );
            assert_eq!((se.hit_matched, se.hit_live_matched), (0, 0), "{se:?}");
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 30, 0x44)]);
            assert_eq!(g.se_pushed.len(), 1, "id {id:#X}: 2 回目が積まれた");

            let (mut g, mut st) = cutin_game(SeTiming::Live, id);
            tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
            assert_eq!(g.se_queue(), vec![(id, 1)], "id {id:#X}: live で待たせた");
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 30, 0x44)]);
            assert_eq!(g.se_pushed.len(), 0, "id {id:#X}");
            let se = st.stats().se;
            assert_eq!(
                (se.cutin_waited, se.live_ids, se.suppressed),
                (0, 1, 1),
                "{se:?}"
            );
        }
    }

    #[test]
    fn a_predicted_cutin_that_the_confirmation_does_not_repeat_is_never_played() {
        let words = [(TickKind::Confirmed, 30, 0), (TickKind::Confirmed, 31, 0)];
        for id in CUTIN_IDS {
            let (mut g, mut st) = cutin_game(SeTiming::Confirmed, id);
            tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
            g.play_and_draw();
            resim_once(&mut g, &mut st, &words);
            g.play_and_draw();
            assert_eq!(
                g.played_ids(),
                Vec::<u32>::new(),
                "id {id:#X}: 幻のカットインの音が鳴った"
            );
            assert_eq!(g.se_pushed.len(), 0);
            let se = st.stats().se;
            assert_eq!(
                (
                    se.cutin_waited,
                    se.cutin_matched,
                    se.replayed_cutin + se.replayed_spell
                ),
                (1, 0, 0),
                "{se:?}"
            );
            let (mut g, mut st) = cutin_game(SeTiming::Live, id);
            tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
            g.play_and_draw();
            resim_once(&mut g, &mut st, &words);
            assert_eq!(g.played_ids(), vec![id], "id {id:#X}: live は幻でも鳴る");
        }
    }

    #[test]
    fn a_cutin_confirmed_three_or_more_frames_away_still_sounds_once() {
        for d in -6i32..=6 {
            let frame = (30 + d) as u32;
            let near = d.unsigned_abs() <= SE_NEAR;
            let (mut g, mut st) = cutin_game(SeTiming::Confirmed, SE_ID_CUTIN);
            tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
            g.play_and_draw();
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, frame, 0x44)]);
            g.play_and_draw();
            assert_eq!(g.played_ids(), vec![SE_ID_CUTIN], "d = {d}");
            assert_eq!(st.stats().se.cutin_matched, u32::from(near), "d = {d}");

            let (mut g, mut st) = cutin_game(SeTiming::Live, SE_ID_CUTIN);
            tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
            g.play_and_draw();
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, frame, 0x44)]);
            g.play_and_draw();
            assert_eq!(
                g.played_ids().len(),
                1 + usize::from(!near),
                "d = {d}（live の対照）"
            );
        }
    }

    #[test]
    fn a_confirmed_live_cutin_sounds_at_once() {
        let (mut g, mut st) = cutin_game(SeTiming::Confirmed, SE_ID_CUTIN);
        st.hint.remote_next = 31;
        st.front = 30;
        tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
        assert_eq!(
            g.se_queue(),
            vec![(SE_ID_CUTIN, 1)],
            "確定したカットインを待たせた"
        );
        g.play_and_draw();
        assert_eq!(g.played_ids(), vec![SE_ID_CUTIN]);
        let se = st.stats().se;
        assert_eq!(
            (se.cutin_waited, se.live_ids, se.live_cutin),
            (0, 1, 1),
            "{se:?}"
        );
        resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 30, 0x44)]);
        assert_eq!(
            g.se_pushed.len(),
            0,
            "即座に鳴ったカットインがもう 1 回鳴る"
        );
        let (mut g, mut st) = cutin_game(SeTiming::Confirmed, SE_ID_CUTIN);
        st.hint.remote_next = 31;
        st.front = 28;
        tick_with(&mut g, &mut st, TickKind::Live, 30, 0x44);
        assert_eq!(
            g.se_queue(),
            Vec::<(u32, u32)>::new(),
            "前に未確定が残っている"
        );
    }

    #[test]
    fn a_predicted_resim_tick_does_not_play_or_remember_a_cutin_when_it_waits() {
        for id in CUTIN_IDS {
            let (mut g, mut st) = cutin_game(SeTiming::Confirmed, id);
            resim_once(&mut g, &mut st, &[(TickKind::Predicted, 40, 0x44)]);
            assert_eq!(
                g.se_pushed.len(),
                0,
                "id {id:#X}: 予測の回のカットインの音を積んだ"
            );
            let se = st.stats().se;
            assert_eq!(
                (se.resim_ids, se.new_ids, se.suppressed, se.cutin_waited),
                (0, 0, 0, 0),
                "{se:?}"
            );
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 40, 0x44)]);
            assert_eq!(g.se_pushed, vec![(id, 0)]);
            let (mut g, mut st) = cutin_game(SeTiming::Live, id);
            resim_once(&mut g, &mut st, &[(TickKind::Predicted, 40, 0x44)]);
            assert_eq!(g.se_pushed, vec![(id, 0)], "live は今までどおり積む");
        }
    }

    #[test]
    fn the_hit_and_cutin_timings_are_independent_and_leave_the_other_se_alone() {
        let live_tick = |hit: SeTiming, cutin: SeTiming| {
            let mut g = FakeGame::new();
            g.se_noise = false;
            g.se_p1_change = Some(0);
            g.se_p2_eq = Some((0x44, SE_ID_CUTIN));
            let mut st = crate::rollback_testkit::play_state();
            st.set_hit_se(hit);
            st.set_cutin_se(cutin);
            g.se_queue_push(7, 10);
            g.se_queue_push(7, 20);
            GameWindow {
                mem: &mut g,
                st: &mut st,
            }
            .tick(Tick {
                frame: 30,
                p1: 4,
                p2: 0x44,
                kind: TickKind::Live,
            });
            let q = read_se_queue(&mut AsOutputs(&mut g));
            let got: Vec<(u32, i32, u32)> = q.events().map(|(e, c)| (e.id, e.pan, c)).collect();
            (got, st.stats().se)
        };
        use SeTiming::{Confirmed as C, Live as L};
        let (got, se) = live_tick(C, L);
        assert_eq!(got, vec![(7, 15, 2), (SE_ID_CUTIN, 0, 1)], "被弾音だけ待つ");
        assert_eq!((se.hit_waited, se.cutin_waited), (1, 0), "{se:?}");
        let (got, se) = live_tick(L, C);
        assert_eq!(
            got,
            vec![(7, 15, 2), (SE_ID_HIT, 0, 1)],
            "カットインの音だけ待つ"
        );
        assert_eq!((se.hit_waited, se.cutin_waited), (0, 1), "{se:?}");
        assert_eq!((se.hit_live_sounded, se.live_ids), (1, 1), "{se:?}");
        let (got, se) = live_tick(C, C);
        assert_eq!(got, vec![(7, 15, 2)], "両方待つ");
        assert_eq!(
            (se.hit_waited, se.cutin_waited, se.live_ids),
            (1, 1, 0),
            "{se:?}"
        );
        let (got, se) = live_tick(L, L);
        assert_eq!(
            got,
            vec![(7, 15, 2), (SE_ID_HIT, 0, 1), (SE_ID_CUTIN, 0, 1)],
            "どちらも待たない"
        );
        assert_eq!(
            (se.hit_waited, se.cutin_waited, se.live_ids),
            (0, 0, 2),
            "{se:?}"
        );
    }

    #[test]
    fn counting_a_live_hit_in_a_predicted_resim_tick_does_not_depend_on_the_cutin_timing() {
        for cutin in [SeTiming::Confirmed, SeTiming::Live] {
            let (mut g, mut st) = hit_game(SeTiming::Live, SE_ID_HIT);
            st.set_cutin_se(cutin);
            resim_once(&mut g, &mut st, &[(TickKind::Predicted, 40, 0x44)]);
            assert_eq!(g.se_pushed, vec![(SE_ID_HIT, 0)], "{cutin:?}");
            let se = st.stats().se;
            assert_eq!(
                (se.hit_live_sounded, se.hit_live_matched),
                (1, 0),
                "{cutin:?}: {se:?}"
            );
            resim_once(&mut g, &mut st, &[(TickKind::Confirmed, 40, 0x44)]);
            assert_eq!(st.stats().se.hit_live_matched, 1, "{cutin:?}");
        }
    }

    #[test]
    fn a_whole_late_run_sounds_hit_and_cutin_once_each_whatever_the_two_timings() {
        use SeTiming::{Confirmed as C, Live as L};
        let run = |hit: SeTiming, cutin: SeTiming| {
            let mut g = FakeGame::new();
            g.se_noise = false;
            g.se_p2_change = Some(1); // 相手の入力3でid 4（被弾音）
            g.se_p1_change = Some(0x0E - 5); // 自分の入力5でid 0xE（カットイン）
            let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 8).with_time_sync(false));
            let mut st = crate::rollback_testkit::play_state();
            st.set_hit_se(hit);
            st.set_cutin_se(cutin);
            rb.begin_seg(1);
            let feed = feed_one_by_one(remote_steps);
            for k in 0..60 {
                feed(&mut rb, k);
                let (f, p) = frame(&mut rb, &mut st, &mut g, if k >= 25 { 5 } else { 0 });
                assert!(matches!(f, ScanFrame::Ran { .. }), "{k}: {f:?}");
                assert!(matches!(p, PostFrame::Done(_)), "{k}: {p:?}");
            }
            assert_eq!(st.fault(), None);
            assert!(
                rb.stats().resims > 10,
                "進め直しが起きていない（検査の前提）"
            );
            let draw_of = |id: u32| {
                let at: Vec<u32> = g.se_log.iter().filter(|e| e.1 == id).map(|e| e.0).collect();
                assert_eq!(
                    at.len(),
                    1,
                    "id {id:#X} が {} 回鳴った: {:?}",
                    at.len(),
                    g.se_log
                );
                at[0]
            };
            let (hit_at, cutin_at) = (draw_of(SE_ID_HIT), draw_of(SE_ID_CUTIN));
            let mut ids = g.played_ids();
            ids.sort_unstable();
            assert_eq!(
                ids,
                vec![1, 4, 6, SE_ID_CUTIN],
                "ほかの SE の回数が変わった"
            );
            (hit_at, cutin_at, st.stats().se)
        };
        let (live_hit, live_cutin, se) = run(L, L);
        assert_eq!(
            (se.hit_waited, se.cutin_waited, se.live_ids),
            (0, 0, 4),
            "{se:?}"
        );
        let (hit_c, cutin_l, se) = run(C, L);
        assert_eq!((se.hit_waited, se.cutin_waited), (1, 0), "{se:?}");
        assert_eq!(se.cutin_late_max, 0, "{se:?}");
        assert_eq!(cutin_l, live_cutin, "被弾音の設定がカットインの音に効いた");
        assert!(hit_c > live_hit, "被弾音が待たされていない");
        let (hit_l, cutin_c, se) = run(L, C);
        assert_eq!((se.hit_waited, se.cutin_waited), (0, 1), "{se:?}");
        assert_eq!((se.cutin_matched, se.replayed_cutin), (1, 1), "{se:?}");
        assert!(
            se.cutin_late_max >= 1 && u64::from(se.cutin_late_max) <= se.cutin_late_sum,
            "{se:?}"
        );
        assert_eq!(hit_l, live_hit, "カットインの音の設定が被弾音に効いた");
        assert!(cutin_c > live_cutin, "カットインの音が待たされていない");
        let (hit_cc, cutin_cc, se) = run(C, C);
        assert_eq!((se.hit_waited, se.cutin_waited), (1, 1), "{se:?}");
        assert_eq!((hit_cc, cutin_cc), (hit_c, cutin_c));
    }

    fn tick_with(
        g: &mut FakeGame,
        st: &mut PlayState,
        kind: TickKind,
        frame: u32,
        p2: u16,
    ) -> bool {
        GameWindow { mem: g, st }
            .tick(Tick {
                frame,
                p1: 0,
                p2,
                kind,
            })
            .boundary
    }

    /// 要求を読めないまま早送りや進め直しが場面を越えないように、読めなければ要求ありとみなす。
    #[test]
    fn a_scene_word_that_cannot_be_read_counts_as_a_pending_request() {
        let pending = |cur: Option<u32>, req: Option<u32>| {
            scene_pending_with(&mut |a| if a == SUP_FIELDS[0] { cur } else { req })
        };
        assert!(!pending(Some(2), Some(2)));
        assert!(pending(Some(2), Some(9)));
        assert!(pending(None, Some(2)) && pending(Some(2), None) && pending(None, None));
    }

    #[test]
    fn boundaries_follow_the_scene_the_scan_and_unconfirmed_list_changes() {
        for ret in [2, 30, 1] {
            let mut g = FakeGame::new();
            let mut st = play_state_cutin_live();
            g.ret = ret;
            assert!(
                !tick_with(&mut g, &mut st, TickKind::Predicted, 1, 0),
                "ret {ret}"
            );
        }
        for ret in [0, -1] {
            let mut g = FakeGame::new();
            let mut st = play_state_cutin_live();
            g.ret = ret;
            assert!(
                tick_with(&mut g, &mut st, TickKind::Confirmed, 1, 0),
                "ret {ret}"
            );
            assert_eq!(st.stats().abnormal_ticks, 1);
        }
        let mut g = FakeGame::new();
        let mut st = play_state_cutin_live();
        g.consume = false;
        assert!(tick_with(&mut g, &mut st, TickKind::Confirmed, 1, 0));
        for kind in [TickKind::Confirmed, TickKind::Predicted] {
            let mut g = FakeGame::new();
            let mut st = play_state_cutin_live();
            g.scene_on_p2 = Some(9);
            assert!(tick_with(&mut g, &mut st, kind, 1, 9), "{kind:?}");
        }
        let mut g = FakeGame::new();
        let mut st = play_state_cutin_live();
        g.list_on_p2 = Some(4);
        assert!(tick_with(&mut g, &mut st, TickKind::Predicted, 1, 4));
        assert!(!tick_with(&mut g, &mut st, TickKind::Confirmed, 1, 4));
        assert_eq!(
            (st.stats().list_holds, st.stats().list_changes_confirmed),
            (1, 1)
        );
    }

    #[test]
    fn a_live_tick_is_confirmed_only_on_the_front_with_a_real_word() {
        let mut g = FakeGame::new();
        let mut st = play_state_cutin_live();
        g.list_on_p2 = Some(4);
        st.front = 5;
        st.hint = Hint {
            remote_next: 8,
            delay: 1,
        };
        assert!(
            !tick_with(&mut g, &mut st, TickKind::Live, 5, 4),
            "前線の本物のワード"
        );
        assert!(
            tick_with(&mut g, &mut st, TickKind::Live, 6, 4),
            "前線より先"
        );
        st.hint.remote_next = 5;
        assert!(
            tick_with(&mut g, &mut st, TickKind::Live, 5, 4),
            "相手のワードがまだ"
        );
        st.front = 0;
        st.hint.remote_next = 0;
        assert!(
            !tick_with(&mut g, &mut st, TickKind::Live, 0, 4),
            "穴埋めのフレーム"
        );
    }

    #[test]
    fn the_scan_point_reads_the_local_word_once_and_orders_the_scan() {
        let mut rb = Rollback::new(Config::rollback(Seat::P2, 1, 2));
        let mut st = play_state_cutin_live();
        let mut g = FakeGame::new();
        let mut reads = 0u32;
        let mut sent = Vec::new();
        let f = scan_point(
            &mut rb,
            &mut st,
            &mut g,
            &mut || {
                reads += 1;
                0x41
            },
            &mut |i| sent.push(*i),
        );
        assert!(matches!(
            f,
            ScanFrame::Ran {
                step: Step::Ran { frame: 0, .. },
                ..
            }
        ));
        assert_eq!(
            g.scans.last(),
            Some(&(
                Order::Feed {
                    p1: 0,
                    p2: 0,
                    w2: 0
                },
                false
            ))
        );
        let _ = post_present(&mut rb, &mut st, &mut g);
        for k in 1..=2u16 {
            let _ = scan_point(
                &mut rb,
                &mut st,
                &mut g,
                &mut || {
                    reads += 1;
                    0x41 + k
                },
                &mut |i| sent.push(*i),
            );
            if k == 1 {
                assert_eq!(
                    g.scans.last(),
                    Some(&(
                        Order::Feed {
                            p1: 0,
                            p2: 0x41,
                            w2: 0x41
                        },
                        false
                    ))
                );
            }
            let _ = post_present(&mut rb, &mut st, &mut g);
        }
        let reads_before = reads;
        for _ in 0..3 {
            let f = scan_point(
                &mut rb,
                &mut st,
                &mut g,
                &mut || {
                    reads += 1;
                    0x43
                },
                &mut |i| sent.push(*i),
            );
            assert!(
                matches!(
                    f,
                    ScanFrame::Ran {
                        step: Step::Wait(Wait::Ahead),
                        ret: 1
                    }
                ),
                "{f:?}"
            );
            assert_eq!(g.scans.last(), Some(&(Order::RenderOnly, false)));
        }
        assert_eq!(
            reads - reads_before,
            1,
            "待ちのフレームで自分のワードを取り直した"
        );
        assert_eq!(sent.len() as u32, reads, "取ったワードごとに 1 回送る");
        assert!(g.redirect);
        g.scene_on_p2 = Some(0x41);
        let inp = remote(&rb, 1, &[0x77]);
        rb.on_input(&inp);
        let _ = post_present(&mut rb, &mut st, &mut g);
        let scans = g.scans.len();
        let f = scan_point(&mut rb, &mut st, &mut g, &mut || 0, &mut |_| {});
        assert_eq!(f, ScanFrame::SceneEnd);
        assert!(!g.redirect, "場面の境目の後も確保の向け先を開いたまま");
        assert_eq!(g.scans.len(), scans, "場面の境目の後に走査を呼んだ");
    }

    #[test]
    fn outside_allocations_are_counted_only_while_predicting() {
        let mut rb = Rollback::new(Config::rollback(Seat::P1, 0, 8));
        let mut st = play_state_cutin_live();
        let mut g = FakeGame::new();
        g.alloc_on_p2 = Some(0);
        for _ in 0..3 {
            frame(&mut rb, &mut st, &mut g, 1);
        }
        assert_eq!(st.stats().pred_out_allocs, 3);
        let inp = remote(&rb, 0, &[5, 5, 5]);
        rb.on_input(&inp);
        let _ = post_present(&mut rb, &mut st, &mut g);
        let s = st.stats();
        assert_eq!((s.pred_out_allocs, s.pred_out_alive_at_restore), (3, 3));
        assert!(!g.watch, "監視を立てたまま");
        assert_eq!(g.hold_in_scans.len(), 6, "予測 3 回 ＋ 確定の進め直し 3 回");
        assert_eq!(
            g.hold_in_scans,
            [true, true, true, false, false, false],
            "旗の立て方"
        );
        assert!(!g.hold_frees, "旗を立てたまま");
        assert_eq!(
            g.pending_sets, 3,
            "書き戻しが来る印を予測の tick だけで立てる"
        );
    }

    #[test]
    fn restore_puts_back_outside_nodes_unlinked_while_predicting() {
        let reg = UPDATE_REGISTRY;
        let draw = UPDATE_REGISTRY + UPDATE_DRAW_HEAD;
        let (x, y) = (0x0BAB_0FD8u32, 0x0BAB_1050u32);
        let setup = |g: &mut FakeGame| {
            g.real_lists = true;
            g.mem.insert(reg + UPDATE_NEXT, x);
            g.mem.insert(draw + UPDATE_NEXT, 0);
            for (node, prev, next, f) in [(x, reg, y, 0x0042_1111), (y, x, 0, 0x0042_2222)] {
                g.mem.insert(node + 0x02, 1); // ヒープのノード
                g.mem.insert(node + UPDATE_FN, f);
                g.mem.insert(node + 0x0C, 0x0042_3333);
                g.mem.insert(node + 0x10, prev);
                g.mem.insert(node + UPDATE_NEXT, next);
                g.mem.insert(node + UPDATE_ARG, node + 0x100);
            }
        };
        let unlink_x = |g: &mut FakeGame| {
            g.mem.insert(reg + UPDATE_NEXT, y);
            g.mem.insert(y + 0x10, reg);
            for off in [0x04, 0x08, 0x0C, 0x10, 0x14] {
                g.mem.insert(x + off, 0);
            }
        };
        let mut g = FakeGame::new();
        setup(&mut g);
        let before: Vec<u32> = (0..16).map(|i| g.get(x + 4 * i)).collect();
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        assert_eq!(
            st.stats().outside_nodes_max,
            2,
            "範囲の外のノードを数えていない"
        );
        unlink_x(&mut g);
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .restore(1);
        assert_eq!(st.fault(), None, "{:?}", st.list_diag());
        assert_eq!(g.node_writes, 2);
        let after: Vec<u32> = (0..16).map(|i| g.get(x + 4 * i)).collect();
        assert_eq!(after, before, "外されたノードの欄が戻らない");
        assert_eq!(
            (g.get(reg + UPDATE_NEXT), g.get(y + 0x10)),
            (x, x),
            "つなぎが戻らない"
        );
        let (kinds, other) = st.changed_nodes();
        let seen: Vec<(u32, u32, u32, u32)> = kinds
            .iter()
            .filter(|c| c.n != 0)
            .map(|c| (c.on_tick, c.on_remove, c.this, c.n))
            .collect();
        assert_eq!(
            seen,
            [
                (0x0042_1111, 0x0042_3333, x + 0x100, 1),
                (0x0042_2222, 0x0042_3333, y + 0x100, 1)
            ]
        );
        assert_eq!(other, 0);

        let mut g = FakeGame::new();
        setup(&mut g);
        g.refuse_node_writes = true;
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        unlink_x(&mut g);
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .restore(1);
        assert_eq!(st.fault(), Some(Fault::NodeNotWritten { addr: x }));
        assert_eq!(st.stats().nodes_unwritten, 1);
        assert_eq!(g.get(x + UPDATE_NEXT), 0, "書けないのに書いた");
    }

    /// ScreenEffect 1つを偽のゲームに置く。更新のノード`x`（種類5の更新`0x4224F0`）と描画のノード`d`（`0x422C10`）が同じ本体`body`を指す。
    /// 本体の`+0x08`は`x`、`+0x0C`は`d`を指す。ノードも本体もコピーの範囲の外にある。
    fn screen_effect_scene(g: &mut FakeGame, x: u32, d: u32, body: u32) {
        let reg = UPDATE_REGISTRY;
        let draw = UPDATE_REGISTRY + UPDATE_DRAW_HEAD;
        g.real_lists = true;
        g.mem.insert(draw + UPDATE_NEXT, d);
        g.mem.insert(reg + UPDATE_NEXT, x);
        for (node, prev, f) in [(x, reg, 0x0042_24F0), (d, draw, 0x0042_2C10)] {
            g.mem.insert(node + 0x02, 1);
            g.mem.insert(node + UPDATE_FN, f);
            g.mem.insert(node + 0x0C, 0x0042_2900);
            g.mem.insert(node + 0x10, prev);
            g.mem.insert(node + UPDATE_NEXT, 0);
            g.mem.insert(node + UPDATE_ARG, body);
        }
        for i in 0..BODY_WORDS as u32 {
            g.mem.insert(body + 4 * i, 0xB0D0_0000 + i);
        }
        g.mem.insert(body + SCREEN_EFFECT_UPDATE_NODE, x);
        g.mem.insert(body + SCREEN_EFFECT_DRAW_NODE, d);
    }

    fn words_at(g: &FakeGame, addr: u32, n: usize) -> Vec<u32> {
        (0..n as u32).map(|i| g.get(addr + 4 * i)).collect()
    }

    /// 予測のtickで後始末`0x422900`が動いた後の状態にする。
    /// ノードはリストから外れてフィールドが0になり（`0x42B350`）、本体は`+0x0C`が0になる。本体の解放は保留されている。
    fn run_screen_effect_teardown(g: &mut FakeGame, x: u32, d: u32, body: u32) {
        let draw = UPDATE_REGISTRY + UPDATE_DRAW_HEAD;
        g.mem.insert(UPDATE_REGISTRY + UPDATE_NEXT, 0);
        g.mem.insert(draw + UPDATE_NEXT, 0);
        for node in [x, d] {
            for off in [0x04, 0x08, 0x0C, 0x10, 0x14] {
                g.mem.insert(node + off, 0);
            }
        }
        g.mem.insert(body + SCREEN_EFFECT_DRAW_NODE, 0);
        g.held.push(body);
    }

    #[test]
    fn restore_puts_back_a_screen_effect_body_whose_back_pointer_was_zeroed() {
        let (x, d, body) = (0x0BAB_0FD8u32, 0x0BAB_1050u32, 0x0BAC_0000u32);
        let mut g = FakeGame::new();
        screen_effect_scene(&mut g, x, d, body);
        let before = words_at(&g, body, BODY_WORDS);
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        assert_eq!(
            st.stats().bodies_max,
            1,
            "同じ本体を 2 回数えた / バックアップしない"
        );
        assert_eq!(g.stray_bodies, [body], "解放の見分けの表へ本体を渡さない");
        run_screen_effect_teardown(&mut g, x, d, body);
        assert_eq!(g.get(body + SCREEN_EFFECT_DRAW_NODE), 0, "検査の前提");
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .restore(1);
        assert_eq!(st.fault(), None, "{:?}", st.list_diag());
        assert_eq!(
            words_at(&g, body, BODY_WORDS),
            before,
            "本体の 0x38 B が戻らない"
        );
        assert_eq!(g.get(d + UPDATE_ARG), body, "描画のノードが戻らない");
        let s = st.stats();
        assert_eq!(
            (s.bodies_restored, s.bodies_changed, g.body_writes),
            (1, 1, 1)
        );
        assert_eq!(
            (s.bodies_over, s.bodies_unreadable, s.bodies_unwritten),
            (0, 0, 0)
        );
        let t = summary_lines(&s, None).join("\n");
        assert!(
            t.contains("バックアップした ScreenEffect の本体（コピーの範囲の外。0x38 B）1 回のコピーで最大 1・書き戻し 1（うち中身が違っていた 1）"),
            "{t}"
        );
    }

    #[test]
    fn a_body_inside_the_snapshot_or_behind_another_function_is_not_captured() {
        let (x, d) = (0x0BAB_0FD8u32, 0x0BAB_1050u32);
        let inside = ARENA_BASE + 0x100;
        let mut g = FakeGame::new();
        screen_effect_scene(&mut g, x, d, inside);
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        assert_eq!(st.stats().bodies_max, 0, "領域の中の本体をバックアップした");
        assert_eq!(g.body_reads, 0, "領域の中の本体を読んだ");
        assert!(g.stray_bodies.is_empty());
        let heap = 0x0BAC_0000u32;
        let mut g = FakeGame::new();
        screen_effect_scene(&mut g, x, d, heap);
        g.mem.insert(x + UPDATE_FN, 0x0042_0190);
        g.mem.insert(d + UPDATE_FN, 0x0043_1540);
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        assert_eq!(
            st.stats().bodies_max,
            0,
            "別の関数の this をバックアップした"
        );
        assert_eq!(g.body_reads, 0, "別の関数の this を読んだ");
        let mut g = FakeGame::new();
        screen_effect_scene(&mut g, x, d, heap);
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        assert_eq!((st.stats().bodies_max, g.body_reads), (1, 1));
    }

    #[test]
    fn a_body_freed_outside_the_watch_is_not_written_back() {
        let (x, d, body) = (0x0BAB_0FD8u32, 0x0BAB_1050u32, 0x0BAC_0000u32);
        let mut g = FakeGame::new();
        screen_effect_scene(&mut g, x, d, body);
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        run_screen_effect_teardown(&mut g, x, d, body);
        g.freed_bodies.push(body);
        let (ins, nodes) = (g.copy_ins, g.node_writes);
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .restore(1);
        assert_eq!(st.fault(), Some(Fault::BodyFreed { addr: body }));
        assert_eq!(st.stats().bodies_freed, 1);
        assert_eq!(
            (g.body_writes, g.node_writes, g.copy_ins),
            (0, nodes, ins),
            "止める前に書いた"
        );
        assert_eq!(g.get(body + SCREEN_EFFECT_DRAW_NODE), 0, "書き戻した");
        assert!(
            Fault::BodyFreed { addr: body }
                .text()
                .contains("0x0BAC0000")
        );
        let mut g = FakeGame::new();
        assert!(g.body_freed(body));
    }

    #[test]
    fn nodes_past_the_chain_cap_are_counted_and_logged() {
        // リストの長さは先頭のノードを入れて数える。
        for (n, over) in [(CHAIN_CAP as u32 - 1, 0), (CHAIN_CAP as u32 + 2, 3)] {
            let mut g = FakeGame::new();
            g.real_lists = true;
            g.mem
                .insert(UPDATE_REGISTRY + UPDATE_DRAW_HEAD + UPDATE_NEXT, 0);
            let mut prev = UPDATE_REGISTRY;
            for i in 0..n {
                let node = 0x0BAB_0000 + i * 0x100;
                g.mem.insert(prev + UPDATE_NEXT, node);
                g.mem.insert(node + UPDATE_NEXT, 0);
                prev = node;
            }
            let mut st = play_state_cutin_live();
            GameWindow {
                mem: &mut g,
                st: &mut st,
            }
            .save(1);
            assert_eq!(st.stats().chain_over_max, over, "{n} 個");
        }
    }

    #[test]
    fn bodies_that_cannot_be_captured_or_written_stop_the_match() {
        let chain = |g: &mut FakeGame, n: u32| -> Vec<(u32, u32)> {
            g.real_lists = true;
            g.mem
                .insert(UPDATE_REGISTRY + UPDATE_DRAW_HEAD + UPDATE_NEXT, 0);
            let mut prev = UPDATE_REGISTRY;
            let mut v = Vec::new();
            for i in 0..n {
                let (node, body) = (0x0BAB_0000 + i * 0x100, 0x0BAC_0000 + i * 0x100);
                g.mem.insert(prev + UPDATE_NEXT, node);
                g.mem.insert(node + UPDATE_FN, 0x0042_24F0);
                g.mem.insert(node + UPDATE_ARG, body);
                g.mem.insert(node + UPDATE_NEXT, 0);
                g.mem.insert(body + SCREEN_EFFECT_UPDATE_NODE, node);
                prev = node;
                v.push((node, body));
            }
            v
        };
        let cap = OUTSIDE_BODIES_CAP as u32;
        let mut g = FakeGame::new();
        let v = chain(&mut g, cap);
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        assert_eq!((st.stats().bodies_max, st.stats().bodies_over), (cap, 0));
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .restore(1);
        assert_eq!(st.fault(), None);
        assert_eq!(g.body_writes, cap);
        let mut g = FakeGame::new();
        let v2 = chain(&mut g, cap + 1);
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        assert_eq!(
            (st.stats().bodies_max, st.stats().bodies_over),
            (cap, 1),
            "{v:?}"
        );
        assert_eq!(st.fault(), None, "バックアップできなかった時点では止めない");
        let last = v2.last().map(|&(_, b)| b).unwrap_or(0);
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .restore(1);
        assert_eq!(st.fault(), Some(Fault::BodyNotCaptured { addr: last }));
        assert_eq!(g.body_writes, 0, "止める前に書いた");

        let mut g = FakeGame::new();
        let v = chain(&mut g, 1);
        g.mem.insert(v[0].1 + SCREEN_EFFECT_UPDATE_NODE, 0x1234);
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        assert_eq!(
            (st.stats().bodies_max, st.stats().bodies_unreadable),
            (0, 1)
        );
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .restore(1);
        assert_eq!(
            st.fault(),
            Some(Fault::BodyNotCaptured { addr: v[0].1 }),
            "本体と思えない物を静かに通した"
        );

        let mut g = FakeGame::new();
        let v = chain(&mut g, 1);
        g.refuse_body_writes = true;
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .restore(1);
        assert_eq!(st.fault(), Some(Fault::BodyNotWritten { addr: v[0].1 }));
        assert_eq!(st.stats().bodies_unwritten, 1);
    }

    #[test]
    fn arena_line_states_the_use_and_warns_only_when_it_was_full() {
        let u = ArenaUse {
            top_max: (5 << 20) + (1 << 18),
            size: 16 << 20,
            full: 0,
            foreign_frees: 4,
            ..ArenaUse::default()
        };
        let head = "巻き戻し（製品の処理フロー）: 専用メモリ（起動時からの合計） 使用量の最大 5.25 / 16.00 MiB";
        assert_eq!(
            arena_line(&u),
            format!("{head}・満杯で確保できなかった 0 回・別スレッドからの解放 4 回")
        );
        for full in [1, 7] {
            assert_eq!(
                arena_line(&ArenaUse { full, ..u }),
                format!(
                    "{head}・満杯で確保できなかった {full} 回・別スレッドからの解放 4 回。専用メモリが不足しました。入らなかった分は巻き戻しの対象外です"
                )
            );
        }
    }

    #[test]
    fn arena_line_adds_the_refused_and_unzeroed_frees_only_when_either_is_not_zero() {
        let u = ArenaUse {
            size: 16 << 20,
            foreign_frees: 4,
            ..ArenaUse::default()
        };
        assert!(!arena_line(&u).contains("断った解放"));
        for (bad_frees, unzeroed, full) in [(3, 0, 0), (0, 5, 0), (3, 5, 0), (3, 5, 2)] {
            let line = arena_line(&ArenaUse {
                bad_frees,
                unzeroed,
                full,
                ..u
            });
            let want = format!(
                "・別スレッドからの解放 4 回・断った解放 {bad_frees} 回・0 で埋められなかった解放 {unzeroed} 回"
            );
            let (_, tail) = line.split_once(&want).unwrap_or_else(|| panic!("{line}"));
            assert_eq!(tail.is_empty(), full == 0, "{line}");
            assert!(
                full == 0 || tail.starts_with("。専用メモリが不足しました"),
                "{line}"
            );
        }
    }

    #[test]
    fn hold_lines_name_the_changed_nodes_and_stray_frees() {
        let quiet = hold_lines(&[ChangedNode::default(); CHANGED_KINDS], 0, 0, 0, 0, &[]);
        assert_eq!(quiet.len(), 1, "{quiet:?}");
        assert!(quiet[0].contains("監視の外で起きた領域の外の解放 0"));
        let mut k = [ChangedNode::default(); CHANGED_KINDS];
        k[0] = ChangedNode {
            head: 0x0001_0005,
            on_tick: 0x0041_B9D0,
            on_remove: 0x0041_BA00,
            this: 0x0BAB_1000,
            n: 7,
        };
        let rec = StrayRec {
            ret: 0x0041_2345,
            ptr: 0x0BAB_4000,
            flags: StrayRec::NODE | StrayRec::BLOCK,
            frame: 77,
        };
        let body_rec = StrayRec {
            ret: 0x0042_2923,
            ptr: 0x0BAC_0000,
            flags: StrayRec::BODY,
            frame: 78,
        };
        let t = hold_lines(&k, 2, 3, 4, 5, &[rec, body_rec]).join("\n");
        assert!(
            t.contains("1件目: 呼び手 0x00412345・ポインタ 0x0BAB4000・範囲の外のノード はい・解放を保留したアドレス いいえ・コピーの表のブロック はい・ScreenEffect の本体 いいえ・コピーのフレーム 77"),
            "控えの行が無い: {t}"
        );
        assert!(
            t.contains("2件目: 呼び手 0x00422923・ポインタ 0x0BAC0000・範囲の外のノード いいえ・解放を保留したアドレス いいえ・コピーの表のブロック いいえ・ScreenEffect の本体 はい・コピーのフレーム 78"),
            "本体の印が無い: {t}"
        );
        for want in [
            "解放 3・アドレスを記録できなかった解放 4 / 確保 5",
            "毎フレーム 0x0041B9D0・外すとき 0x0041BA00・頭 0x00010005・this 0x0BAB1000 が 7 回",
            "ほか 2 回",
        ] {
            assert!(t.contains(want), "{want} が無い: {t}");
        }
    }

    #[test]
    fn restore_moves_a_block_back_when_its_free_was_held() {
        let mut g = FakeGame::new();
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        let b = &ROLLBACK_BLOCKS[0];
        let old = g.get(b.ptr_at);
        g.mem.insert(b.ptr_at, 0x0F00_0000);
        g.held.push(old);
        let ins = g.copy_ins;
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .restore(1);
        assert_eq!(st.fault(), None, "{:?}", st.place_diag());
        assert_eq!(g.copy_ins, ins + 1, "書き戻していない");
        assert_eq!(g.get(b.ptr_at), old, "ポインタが元のアドレスへ戻らない");
        assert_eq!(st.stats().places_moved_back, 1);
        assert!(g.held.is_empty(), "書き戻しの後もバックアップが残る");
    }

    #[test]
    fn play_data_is_the_e1_data_plus_the_registry() {
        for (p, e) in ROLLBACK_PLAY_DATA.iter().zip(ROLLBACK_DATA) {
            assert_eq!((p.name, p.end), (e.name, e.end));
            if p.name != "globals_c" {
                assert_eq!(p, e);
            }
        }
        let reg = ROLLBACK_PLAY_DATA[ROLLBACK_DATA.len()];
        assert_eq!((reg.start, reg.end), (0x004A_CFC8, 0x004A_D008));
        assert_eq!(ROLLBACK_PLAY_DATA.len(), ROLLBACK_DATA.len() + 1);
        assert!(!ROLLBACK_DATA.iter().any(|d| d.start == 0x004A_CFC8));
        let st = play_state_cutin_live();
        let n_data = st
            .plan()
            .regions()
            .iter()
            .filter(|r| matches!(r.kind, RegionKind::Data(_)))
            .count();
        assert_eq!(n_data, ROLLBACK_DATA.len() + 1);
        assert!(
            st.plan()
                .regions()
                .iter()
                .any(|r| r.addr == 0x004A_CFC8 && r.len == 0x40)
        );
    }

    #[test]
    fn calloc_site_passes_the_table_checks_and_overlaps_nothing() {
        assert_eq!(check_table(CALLOC_SITES, FORBIDDEN), Ok(()));
        let mut all: Vec<SiteDef> = SITES.to_vec();
        all.extend_from_slice(PACING_SITES);
        all.extend_from_slice(ALLOC_SITES);
        all.extend_from_slice(RESIM_SITES);
        all.extend_from_slice(CALLOC_SITES);
        assert_eq!(check_table(&all, FORBIDDEN), Ok(()));
    }

    #[cfg(dev_assets)]
    #[test]
    fn play_values_appear_in_the_note() {
        let start = NOTE.find("## 30. ").expect("ノートに §30 が無い");
        let sec = &NOTE[start..];
        let c = &CALLOC_SITES[0];
        assert!(
            sec.contains(&format!("`0x{:08X}`", c.addr)),
            "calloc のアドレス"
        );
        assert!(
            sec.contains(&hex_bytes(c.expected)),
            "calloc の期待バイト列 {}",
            hex_bytes(c.expected)
        );
        assert!(sec.contains("`0x004ACFC8`〜`0x004AD008`"), "つなぎ");
        assert!(
            sec.contains(&format!("`0x{REGISTRY_TAIL_OBJ:08X}`")),
            "レジストリの後ろの 16 B"
        );
        let shot = ROLLBACK_EXCLUDED_CALLERS
            .iter()
            .find(|r| r.start == 0x0042_F540)
            .expect("スクリーンショットの行");
        assert!(sec.contains(&format!("`0x{:08X}`〜`0x{:08X}`", shot.start, shot.end)));
    }

    /// 書き換える5か所の期待するバイト列を置いた偽のコード。ほかのスレッドはない。
    pub(crate) fn play_code() -> MapCode {
        MapCode::new(play_sites().map(|(_, d)| d), 0, 0x1111_0000)
    }

    impl DetourEnv for MapCode {
        fn alloc_trampoline(&mut self, _len: usize) -> Result<u32, u32> {
            self.next_tramp += 0x1000;
            Ok(self.next_tramp)
        }
        fn write_and_seal_trampoline(&mut self, _addr: u32, _bytes: &[u8]) -> Result<(), u32> {
            Ok(())
        }
        fn free_trampoline(&mut self, _addr: u32) {}
        fn set_trampoline(&mut self, _addr: u32) {
            panic!("描画の入口のトランポリンを触った");
        }
        fn detour_entry_address(&self) -> u32 {
            0x2222_0000
        }
    }

    const FAKE_ENTRY: u32 = 0x3000_0000;
    pub(crate) const FAKE_SCAN_ENTRY: u32 = 0x3100_0000;

    #[derive(Default)]
    pub(crate) struct FakeHooks {
        tramps: BTreeMap<usize, u32>,
        pub(crate) scan_original: Option<u32>,
        zero_entry: Option<usize>,
    }

    impl PlayHooks for FakeHooks {
        fn entry(&self, site: usize) -> u32 {
            if self.zero_entry == Some(site) {
                0
            } else {
                FAKE_ENTRY + site as u32 * 0x100
            }
        }
        fn set_trampoline(&mut self, site: usize, addr: u32) {
            self.tramps.insert(site, addr);
        }
        fn scan_entry(&self) -> u32 {
            FAKE_SCAN_ENTRY
        }
        fn set_scan_original(&mut self, addr: u32) {
            self.scan_original = Some(addr);
        }
    }

    fn install(
        f: &mut MapCode,
        h: &mut FakeHooks,
        wish: Mode,
        forbidden: &[AddrRange],
    ) -> (PlayInstall, String) {
        let mut out = Vec::new();
        let r = install_play(wish, f, h, forbidden, &mut out);
        (r, String::from_utf8(out).unwrap())
    }

    #[test]
    fn install_writes_five_sites_through_their_own_entries() {
        let mut f = play_code();
        let mut h = FakeHooks::default();
        let (r, log) = install(&mut f, &mut h, Mode::Rollback, FORBIDDEN);
        assert!(r.all_written(), "{log}");
        assert_eq!(f.writes.len(), 5, "{log}");
        for (i, (site, def)) in play_sites().into_iter().enumerate() {
            let addr = f.writes[i].0;
            let addr = &addr;
            let mut head = [0u8; 5];
            assert!(f.read_code(def.addr, &mut head));
            if site == usize::MAX {
                assert_eq!(*addr, def.addr + 1, "{}", def.name);
                assert_eq!(head[0], 0xE8);
                let rel = i32::from_le_bytes(head[1..5].try_into().unwrap());
                assert_eq!((def.addr as i32 + 5 + rel) as u32, FAKE_SCAN_ENTRY);
            } else {
                assert_eq!(*addr, def.addr, "{}", def.name);
                assert_eq!(
                    higanr_core::patch::jmp_target(def.addr, &head),
                    Some(FAKE_ENTRY + site as u32 * 0x100),
                    "{}",
                    def.name
                );
                let bytes = &f.writes[i].1;
                assert_eq!(bytes.len(), def.expected.len(), "{}", def.name);
                assert!(
                    bytes[5..].iter().all(|&b| b == 0x90),
                    "{} の残りが NOP でない: {bytes:02X?}",
                    def.name
                );
                assert_eq!(
                    h.tramps.get(&site),
                    Some(&(0x0090_0000 + 0x1000 * (i as u32 + 1))),
                    "{} のトランポリン",
                    def.name
                );
            }
        }
        assert!(h.tramps.contains_key(&SITE_CALLOC));
        assert_eq!(h.scan_original, Some(0x0042_C700));
    }

    #[test]
    fn a_mismatch_anywhere_including_calloc_writes_nothing() {
        let sites = play_sites();
        for (i, (_, def)) in sites.iter().enumerate() {
            for pos in 0..def.expected.len() as u32 {
                for unreadable in [false, true] {
                    let mut f = play_code();
                    let a = def.addr + pos;
                    if unreadable {
                        f.mem.remove(&a);
                    } else {
                        *f.mem.get_mut(&a).unwrap() ^= 0x01;
                    }
                    let mut h = FakeHooks::default();
                    let (r, log) = install(&mut f, &mut h, Mode::Rollback, FORBIDDEN);
                    assert_eq!(
                        r,
                        PlayInstall::Refused,
                        "{} +{pos} {unreadable}: {log}",
                        def.name
                    );
                    assert!(
                        f.writes.is_empty(),
                        "{} が合わないのに書いた: {log}",
                        def.name
                    );
                    assert!(h.tramps.is_empty() && h.scan_original.is_none(), "{i}");
                    assert!(log.contains("どこにも書きません"), "{log}");
                }
            }
        }
    }

    #[test]
    fn install_refuses_delay_zero_entries_and_forbidden_ranges() {
        let mut f = play_code();
        let mut h = FakeHooks::default();
        let (r, _) = install(&mut f, &mut h, Mode::Delay, FORBIDDEN);
        assert_eq!(r, PlayInstall::NotWanted);
        assert!(f.writes.is_empty() && h.tramps.is_empty());

        let mut f = play_code();
        let mut h = FakeHooks {
            zero_entry: Some(SITE_CALLOC),
            ..FakeHooks::default()
        };
        let (r, _) = install(&mut f, &mut h, Mode::Rollback, FORBIDDEN);
        assert_eq!(r, PlayInstall::Refused);
        assert!(f.writes.is_empty());

        let mut f = play_code();
        let mut h = FakeHooks::default();
        let c = &CALLOC_SITES[0];
        let forbidden = [AddrRange {
            start: c.addr + 1,
            end: c.addr + 2,
        }];
        let (r, _) = install(&mut f, &mut h, Mode::Rollback, &forbidden);
        assert_eq!(r, PlayInstall::Refused);
        assert!(f.writes.is_empty());
    }

    pub(crate) fn scan_call_points_at_our_entry(f: &mut MapCode) -> bool {
        let def = &RESIM_SITES[0];
        let mut head = [0u8; 5];
        assert!(f.read_code(def.addr, &mut head));
        let rel = i32::from_le_bytes(head[1..5].try_into().unwrap());
        head[0] == 0xE8 && (def.addr as i32 + 5 + rel) as u32 == FAKE_SCAN_ENTRY
    }

    pub(crate) fn scan_call_written_after_setup(wish: Mode, watching: bool) -> (bool, usize) {
        let mut f = play_code();
        let mut h = FakeHooks::default();
        let mut out = Vec::new();
        install_play(wish, &mut f, &mut h, FORBIDDEN, &mut out);
        if watching && h.scan_original.is_none() {
            let _ = install_scan_call(&mut f, &mut h, FORBIDDEN, &mut out);
        }
        (scan_call_points_at_our_entry(&mut f), f.writes.len())
    }

    #[test]
    fn a_watcher_gets_only_the_scan_call_whatever_the_mode_and_a_player_in_delay_gets_nothing() {
        let (placed, writes) = scan_call_written_after_setup(Mode::Delay, true);
        assert!(placed, "観戦者の delay の実行で走査の call が書かれない");
        assert_eq!(writes, 1, "走査の call の 1 地点だけのはず");
        let mut f = play_code();
        let mut h = FakeHooks::default();
        let mut out = Vec::new();
        assert!(install_scan_call(&mut f, &mut h, FORBIDDEN, &mut out).is_ok());
        assert_eq!(f.writes.len(), 1);
        assert_eq!(
            f.writes[0].0,
            RESIM_SITES[0].addr + 1,
            "rel32 の 4 バイトだけ"
        );
        assert!(h.tramps.is_empty(), "確保の入口まで書いた");
        assert_eq!(h.scan_original, Some(0x0042_C700));
        assert_eq!(
            scan_call_written_after_setup(Mode::Delay, false),
            (false, 0)
        );
        assert_eq!(
            scan_call_written_after_setup(Mode::Rollback, false),
            (true, 5)
        );
        assert_eq!(
            scan_call_written_after_setup(Mode::Rollback, true),
            (true, 5)
        );
        let def = &RESIM_SITES[0];
        for pos in 0..def.expected.len() as u32 {
            for unreadable in [false, true] {
                let mut f = play_code();
                let a = def.addr + pos;
                if unreadable {
                    f.mem.remove(&a);
                } else {
                    *f.mem.get_mut(&a).unwrap() ^= 0x01;
                }
                let mut h = FakeHooks::default();
                let mut out = Vec::new();
                assert_eq!(
                    install_scan_call(&mut f, &mut h, FORBIDDEN, &mut out),
                    Err(if unreadable {
                        ScanFail::Unreadable
                    } else {
                        ScanFail::Mismatch
                    }),
                    "+{pos} {unreadable}"
                );
                assert!(
                    f.writes.is_empty(),
                    "+{pos} {unreadable}: 合わないのに書いた"
                );
            }
        }
        let forbidden = [AddrRange {
            start: def.addr + 1,
            end: def.addr + 2,
        }];
        let mut f = play_code();
        let mut h = FakeHooks::default();
        assert_eq!(
            install_scan_call(&mut f, &mut h, &forbidden, &mut out),
            Err(ScanFail::Table)
        );
        assert!(f.writes.is_empty(), "禁止の範囲に重なるのに書いた");
    }

    #[test]
    fn a_failed_scan_write_gives_back_the_original_target_so_the_call_does_not_look_installed() {
        let def = &RESIM_SITES[0];
        // 走査のcallだけの設置（観戦者・リプレイの高速再生）。
        let mut f = play_code();
        f.fail_write_at = Some(def.addr + 1);
        let mut h = FakeHooks::default();
        let mut out = Vec::new();
        assert_eq!(
            install_scan_call(&mut f, &mut h, FORBIDDEN, &mut out),
            Err(ScanFail::Write)
        );
        assert!(f.writes.is_empty(), "失敗する書き込みが記録された");
        assert_eq!(
            h.scan_original,
            Some(0),
            "書けなかったのに元の飛び先が残った"
        );
        // 書けたときは元の飛び先を残す（対照）。
        let mut f = play_code();
        let mut h = FakeHooks::default();
        assert!(install_scan_call(&mut f, &mut h, FORBIDDEN, &mut out).is_ok());
        assert_eq!(h.scan_original, Some(0x0042_C700));
        // 5か所の設置で走査のcallだけが書けなかったとき。
        let mut f = play_code();
        f.fail_write_at = Some(def.addr + 1);
        let mut h = FakeHooks::default();
        let (r, _) = install(&mut f, &mut h, Mode::Rollback, FORBIDDEN);
        let PlayInstall::Written(w) = r else {
            panic!("{r:?}");
        };
        assert_eq!(w, [true, true, true, true, false]);
        assert_eq!(
            h.scan_original,
            Some(0),
            "書けなかったのに元の飛び先が残った"
        );
    }

    #[test]
    fn the_queue_is_bounded_and_ordered() {
        let mut q: Queue<u32, 3> = Queue::new();
        assert!(q.push(1) && q.push(2) && q.push(3));
        assert!(!q.push(4));
        assert_eq!(q.pop(), Some(1));
        assert!(q.push(5));
        assert_eq!(
            (q.pop(), q.pop(), q.pop(), q.pop()),
            (Some(2), Some(3), Some(5), None)
        );
        assert!(q.is_empty());
    }

    /// ゲームのメモリにあるStageの色（4 B）。
    fn tint_of(g: &FakeGame, side: usize) -> u32 {
        g.get(g.stage(side) + STAGE_TINT)
    }

    /// `fixed`がtrueなら製品と同じ`PlayState`、falseなら描画が消すフィールドの表を空にしたもの（対照）。
    fn state_for(fixed: bool) -> PlayState {
        if fixed {
            play_state_cutin_live()
        } else {
            PlayState::new_with_resets(Tables::th09_play(), &[], ARENA_BASE, ARENA_BYTES).unwrap()
        }
    }

    #[test]
    fn a_snapshot_taken_before_the_draw_holds_the_drawn_tint() {
        const RED: u32 = 0x80F0_0000;
        const DARK: u32 = 0x8030_3040;
        let after = u32::from_le_bytes(STAGE_TINT_AFTER);
        for fixed in [true, false] {
            let mut g = FakeGame::new();
            let mut st = state_for(fixed);
            let (s1, s2) = (g.stage(0), g.stage(1));
            for (s, tint) in [(s1, RED), (s2, DARK)] {
                g.mem.insert(s + STAGE_TINT, tint);
                g.mem.insert(s + STAGE_TINT_MODE, 0);
            }
            g.mem.insert(s1 + STAGE_TINT + 4, 0x1234_5678);
            g.mem.insert(s1 + STAGE_TINT - 4, 0x0BAD_F00D);
            {
                let mut w = GameWindow {
                    mem: &mut g,
                    st: &mut st,
                };
                w.save(7);
            }
            assert_eq!(
                (tint_of(&g, 0), tint_of(&g, 1)),
                (RED, DARK),
                "コピーを取っただけでゲームの色を書き換えた"
            );
            for s in [s1, s2] {
                g.mem.insert(s + STAGE_TINT, after);
            }
            g.mem.insert(s1 + STAGE_TINT + 4, 0);
            g.mem.insert(s1 + STAGE_TINT - 4, 0);
            {
                let mut w = GameWindow {
                    mem: &mut g,
                    st: &mut st,
                };
                w.restore(7);
            }
            assert_eq!(st.fault(), None);
            let s = st.stats();
            assert_eq!(g.get(s1 + STAGE_TINT + 4), 0x1234_5678);
            assert_eq!(g.get(s1 + STAGE_TINT - 4), 0x0BAD_F00D);
            assert_eq!(g.get(s1 + STAGE_TINT_MODE), 0);
            if fixed {
                assert_eq!(
                    (tint_of(&g, 0), tint_of(&g, 1)),
                    (after, after),
                    "書き戻しで更新の色が戻った"
                );
                assert_eq!((s.reset_rows, s.reset_changed, s.reset_refused), (2, 2, 0));
            } else {
                assert_eq!((tint_of(&g, 0), tint_of(&g, 1)), (RED, DARK));
                assert_eq!((s.reset_rows, s.reset_changed), (0, 0));
            }
        }
    }

    #[test]
    fn the_cut_in_tint_does_not_come_back_after_it_ends() {
        const TRIGGER: u16 = 0x55;
        const AT: u32 = 40;
        for fixed in [true, false] {
            let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 8).with_time_sync(false));
            let mut st = state_for(fixed);
            let mut g = FakeGame::new();
            g.tint_on_p2 = Some(TRIGGER);
            let mut tinted_during = 0u32;
            let mut stale_draws = 0u32;
            let mut late_frames = 0u32;
            for k in 0..240u32 {
                if k >= 3 {
                    let base = k - 2;
                    let w = if base == AT {
                        TRIGGER
                    } else {
                        (base & 3) as u16
                    };
                    let inp = remote(&rb, base, &[w]);
                    rb.on_input(&inp);
                }
                let mut sent = 0u32;
                let _ = scan_point(
                    &mut rb,
                    &mut st,
                    &mut g,
                    &mut || (k as u16) & 7,
                    &mut |_| sent += 1,
                );
                let alphas = [tint_of(&g, 0) >> 24, tint_of(&g, 1) >> 24];
                if (AT + 2..AT + 20).contains(&k) && alphas.iter().any(|&a| a != 0) {
                    tinted_during += 1;
                }
                if k >= AT + TINT_TICKS + 30 {
                    late_frames += 1;
                    if alphas.iter().any(|&a| a != 0) {
                        stale_draws += 1;
                    }
                }
                g.play_and_draw();
                let _ = post_present(&mut rb, &mut st, &mut g);
            }
            let s = st.stats();
            assert_eq!(st.fault(), None);
            assert!(s.restores > 100, "書き戻しが起きていない: {s:?}");
            assert!(
                tinted_during > 0,
                "模様が立っていない（検査の前提が崩れた）"
            );
            assert!(late_frames > 100);
            if fixed {
                assert_eq!(
                    stale_draws, 0,
                    "模様の後も描画が色を掛けた（{late_frames} フレームのうち）"
                );
                assert!(
                    s.reset_changed > 0,
                    "コピーの中の色を 1 度も置き換えていない: {s:?}"
                );
                assert_eq!(s.reset_refused, 0);
            } else {
                assert!(
                    stale_draws > 0,
                    "表を空にしても色が残らない（不具合を再現できていない）"
                );
            }
        }
    }

    #[test]
    fn render_reset_rows_are_checked_when_the_state_is_made() {
        static UNKNOWN: [RbRenderReset; 1] = [RbRenderReset {
            block: "no_such_block",
            offset: 0,
            after: &[0],
            code_at: 0,
            code: &[],
            source: "",
        }];
        static CROSS: [RbRenderReset; 1] = [RbRenderReset {
            block: "p1_stage",
            offset: 0x65C4 - 2,
            after: &STAGE_TINT_AFTER,
            code_at: 0,
            code: &[],
            source: "",
        }];
        const VALID: RbRenderReset = RbRenderReset {
            block: "p1_stage",
            offset: 0x65C4 - 4,
            after: &STAGE_TINT_AFTER,
            code_at: 0,
            code: &[],
            source: "",
        };
        static FULL: [RbRenderReset; MAX_RENDER_RESETS] = [VALID; MAX_RENDER_RESETS];
        static MANY: [RbRenderReset; MAX_RENDER_RESETS + 1] = [VALID; MAX_RENDER_RESETS + 1];
        let mk = |t: &'static [RbRenderReset]| {
            PlayState::new_with_resets(Tables::th09_play(), t, ARENA_BASE, ARENA_BYTES)
        };
        assert!(mk(&UNKNOWN).is_err());
        let e = mk(&CROSS).err().expect("はみ出す欄を通した");
        assert!(e.contains("p1_stage"), "{e}");
        assert_eq!(
            mk(&FULL).map(|s| s.stats().reset_rows),
            Ok(MAX_RENDER_RESETS as u32)
        );
        assert!(mk(&MANY).is_err());
        assert_eq!(mk(RENDER_RESETS).unwrap().stats().reset_rows, 2);
        assert_eq!(
            play_state_cutin_live().stats().reset_rows,
            RENDER_RESETS.len() as u32
        );
    }

    #[test]
    fn the_draw_code_is_matched_before_the_table_is_used() {
        let code = |a: u32| -> Option<u32> {
            let i = a.checked_sub(STAGE_TINT_RESET_AT)? as usize;
            let b = |k: usize| u32::from(STAGE_TINT_RESET_CODE.get(i + k).copied().unwrap_or(0xCC));
            (i < STAGE_TINT_RESET_CODE.len()).then(|| b(0) | b(1) << 8 | b(2) << 16 | b(3) << 24)
        };
        assert_eq!(
            render_reset_code_matches(RENDER_RESETS, &mut |a| code(a)),
            Ok(())
        );
        let off_by_one = |a: u32| {
            code(a).map(|v| {
                if a == STAGE_TINT_RESET_AT + 1 {
                    v ^ 1
                } else {
                    v
                }
            })
        };
        assert!(render_reset_code_matches(RENDER_RESETS, &mut |a| off_by_one(a)).is_err());
        assert!(render_reset_code_matches(RENDER_RESETS, &mut |_| None).is_err());
        assert_eq!(render_reset_code_matches(&[], &mut |_| None), Ok(()));
    }

    #[test]
    fn summary_lines_state_the_counts_and_the_fault() {
        let s = PlayStats {
            pred_out_allocs: 12,
            pred_out_alive_at_restore: 3,
            saves: 41,
            reset_rows: 2,
            reset_changed: 37,
            reset_refused: 5,
            ..PlayStats::default()
        };
        let l = summary_lines(&s, Some(Fault::ListNotRestored)).join("\n");
        assert!(l.contains("予測の間の領域の外の確保 12"), "{l}");
        assert!(l.contains("生きていた外のブロック 3"), "{l}");
        assert!(l.contains("並びが写したときと違う"), "{l}");
        assert!(
            l.contains("描画の後の値に置き換えた欄 37（コピー 41 回 × 2 行のうち。断った 5）"),
            "{l}"
        );
    }

    #[test]
    fn core_stats_lines_state_every_field() {
        let c = higanr_core::rollback::Stats {
            live_confirmed: 101,
            live_unconfirmed_real: 102,
            live_predicted: 103,
            resims: 104,
            stall_rewinds: 105,
            resim_confirmed_ticks: 106,
            resim_predicted_ticks: 107,
            saves: 108,
            restores: 109,
            waits_ahead: 110,
            waits_boundary: 111,
            waits_sync: 112,
            waits_sync_late: 124,
            holds_set: 113,
            holds_ended: 114,
            holds_released: 115,
            holds_rearmed: 116,
            discarded_ticks: 117,
            recaptured: 118,
            max_ahead_seen: 119,
            scenes_ended: 120,
            conflicts: 121,
            faults: 122,
            seg_d_log: std::array::from_fn(|i| (100 + i as u16, (i % 3) as u8)),
            seg_d_count: 18,
            delay_waits: 123,
            sync_samples: 4,
            sync_lead_sum: 4 * 5 * i64::from(higanr_core::rollback::SYNC_UNIT) / 2,
            sync_lead_max: 4 * higanr_core::rollback::SYNC_UNIT,
            sync_lead_min: -3 * higanr_core::rollback::SYNC_UNIT / 2,
            ..Default::default()
        };
        let l = core_stats_lines(&c).join("\n");
        for (label, v) in [
            ("本物のワード 101", 101),
            ("未確定 102", 102),
            ("予測のワード 103", 103),
            ("進め直し 104", 104),
            ("入力の地点で行った分 105", 105),
            ("確定 106", 106),
            ("予測 107", 107),
            ("コピー 108", 108),
            ("書き戻し 109", 109),
            ("先に行き過ぎ 110", 110),
            ("境目 111", 111),
            ("時刻合わせ 112", 112),
            ("300 フレーム以降 124", 124),
            ("立てた 113", 113),
            ("場面の終わり 114", 114),
            ("消えて続けた 115", 115),
            ("立て直した 116", 116),
            ("捨てた tick 117", 117),
            ("取得のやり直し 118", 118),
            ("最大 119", 119),
            ("場面の境目 120", 120),
            ("違うワード 121", 121),
            ("内部の食い違い 122", 122),
            ("取得を待った回 123", 123),
            ("18 個のうち新しい 16 個", 18),
            ("標本 4 個", 4),
            ("平均 2.50", 250),
            ("最大 4.00", 400),
            ("最小 -1.50", -150),
        ] {
            assert!(l.contains(label), "{label}（欄の値 {v}）が文に無い: {l}");
        }
        // 18個入れたので次に上書きされる枠（18 % 16 = 2）が一番古い。古い順は枠2〜15、0、1。
        // `seg_d_log[i]`のマッチの番号は100 + iにしてあるので並べ方を間違えると番号の順が崩れる。
        let want = "seg102=D2 seg103=D0 seg104=D1 seg105=D2 seg106=D0 seg107=D1 seg108=D2 seg109=D0 seg110=D1 seg111=D2 seg112=D0 seg113=D1 seg114=D2 seg115=D0 seg100=D0 seg101=D1";
        assert!(l.contains(want), "{l}");
        let none = core_stats_lines(&higanr_core::rollback::Stats::default()).join("\n");
        assert!(none.contains("標本なし"), "{none}");
        assert!(!none.contains("NaN"), "{none}");
    }

    #[test]
    fn arming_for_delay_mode_writes_nothing_and_places_nothing() {
        let mut env = play_code();
        let before = env.mem.clone();
        let mut out = Vec::new();
        let ok = crate::rollback_play_win::arm(
            Mode::Delay,
            crate::rollback_play_win::DEFAULT_ARENA_BYTES,
            &mut env,
            FORBIDDEN,
            Some(1),
            &mut out,
        );
        assert!(!ok);
        assert!(
            env.writes.is_empty(),
            "delay 方式で書いた: {:?}",
            env.writes
        );
        assert_eq!(env.mem, before);
        assert!(!crate::rollback_play_win::armed());
        assert!(
            String::from_utf8_lossy(&out).contains("delay 方式"),
            "{}",
            String::from_utf8_lossy(&out)
        );
    }

    #[test]
    fn arming_refuses_without_the_game_thread_or_the_output_pages() {
        use crate::rollback_win::{TEST_OUTPUT_RANGES_NG, TEST_OUTPUT_RANGES_OK};
        use core::sync::atomic::Ordering;
        let _g = crate::stub::testkit::REAL_HOOK_TESTS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (tid, pages, why) in [
            (None, true, "ID が取れない"),
            (Some(1), false, "読み書きできるページでない"),
        ] {
            TEST_OUTPUT_RANGES_OK.store(pages, Ordering::SeqCst);
            TEST_OUTPUT_RANGES_NG.store(!pages, Ordering::SeqCst);
            let mut env = play_code();
            let mut out = Vec::new();
            let ok = crate::rollback_play_win::arm(
                Mode::Rollback,
                64 << 10,
                &mut env,
                FORBIDDEN,
                tid,
                &mut out,
            );
            TEST_OUTPUT_RANGES_OK.store(false, Ordering::SeqCst);
            TEST_OUTPUT_RANGES_NG.store(false, Ordering::SeqCst);
            let log = String::from_utf8(out).unwrap();
            assert!(!ok && log.contains(why), "{log}");
            assert!(env.writes.is_empty(), "{why}のに書いた");
            assert!(!crate::rollback_play_win::armed());
        }
    }

    #[test]
    fn only_waits_for_words_are_retried() {
        assert!(retry_after_wait(Wait::Ahead));
        assert!(retry_after_wait(Wait::Boundary));
        assert!(!retry_after_wait(Wait::Fault));
        assert!(!retry_after_wait(Wait::NotCaptured));
    }

    struct Scripted {
        steps: std::collections::VecDeque<Step>,
        input_points: u32,
        waited: Vec<Wait>,
    }

    impl Machine for Scripted {
        fn mode(&self) -> Mode {
            Mode::Rollback
        }
        fn delay(&self) -> u8 {
            1
        }
        fn remote_next(&self) -> u32 {
            0
        }
        fn scene_ended(&self) -> bool {
            false
        }
        fn captured(&self) -> bool {
            true
        }
        fn capture(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
        fn input_point<W: Window>(&mut self, w: &mut W) -> Step {
            self.input_points += 1;
            let s = self.steps.pop_front().expect("台本の答えが尽きた");
            if let Step::Ran { frame, .. } = s {
                w.tick(Tick {
                    frame,
                    p1: 0,
                    p2: 0,
                    kind: TickKind::Live,
                });
            }
            s
        }
        fn wait(&mut self, why: Wait) -> bool {
            self.waited.push(why);
            true
        }
    }

    #[test]
    fn the_scan_point_retries_only_for_word_waits() {
        let ran = Step::Ran {
            frame: 0,
            real: true,
            confirmed: true,
        };
        let mut g = FakeGame::new();
        let mut st = play_state_cutin_live();
        let mut m = Scripted {
            steps: [Step::Wait(Wait::Ahead), Step::Wait(Wait::Boundary), ran].into(),
            input_points: 0,
            waited: Vec::new(),
        };
        let f = scan_point_with(&mut m, &mut st, &mut g);
        assert!(
            matches!(
                f,
                ScanFrame::Ran {
                    step: Step::Ran { .. },
                    ..
                }
            ),
            "{f:?}"
        );
        assert_eq!(m.input_points, 3);
        assert_eq!(m.waited, vec![Wait::Ahead, Wait::Boundary]);
        assert_eq!(g.scans.len(), 1);
        for why in [Wait::Fault, Wait::NotCaptured, Wait::Sync] {
            let mut g = FakeGame::new();
            let mut st = play_state_cutin_live();
            let mut m = Scripted {
                steps: [Step::Wait(why)].into(),
                input_points: 0,
                waited: Vec::new(),
            };
            let f = scan_point_with(&mut m, &mut st, &mut g);
            assert!(
                matches!(f, ScanFrame::Ran { step: Step::Wait(w), .. } if w == why),
                "{f:?}"
            );
            assert_eq!((m.input_points, m.waited.len()), (1, 0), "{why:?}");
            assert_eq!(g.scans, vec![(Order::RenderOnly, false)], "{why:?}");
        }
    }

    #[test]
    fn words_keep_ctrl_and_are_masked_before_they_reach_the_game_and_the_recorded_rows() {
        let mut g = FakeGame::new();
        let mut st = play_state_cutin_live();
        {
            let mut w = GameWindow {
                mem: &mut g,
                st: &mut st,
            };
            w.tick(Tick {
                frame: 3,
                p1: 0xFF35,
                p2: 0x1334,
                kind: TickKind::Predicted,
            });
            w.confirmed(3, 0xFF35, 0x1334);
        }
        assert_eq!(
            g.scans,
            vec![(
                Order::Feed {
                    p1: 0x0135,
                    p2: 0x0134,
                    w2: 0x0135,
                },
                true
            )]
        );
        let mut rows = Vec::new();
        st.drain_confirmed(&mut |f, p1, p2| rows.push((f, p1, p2)));
        assert_eq!(rows, vec![(3, 0x0135, 0x0134)]);
    }

    /// fpsの計測の6ワード（`globals_c`の中）も書き戻す`.data`の表。対照に使う。
    static OLD_PLAY_DATA: [RbData; 8] = [
        ROLLBACK_DATA[0],
        ROLLBACK_DATA[1],
        ROLLBACK_DATA[2],
        ROLLBACK_DATA[3],
        ROLLBACK_DATA[4],
        ROLLBACK_DATA[5],
        ROLLBACK_DATA[6],
        ROLLBACK_PLAY_DATA[7],
    ];

    /// `run_late_remote`が`see`を呼ぶ時点。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Moment {
        BeforeDraw,
        AfterDraw,
    }

    /// 相手の入力が2フレーム遅れて届くマッチを進める。毎フレーム書き戻しが起きる。`see`は描画の直前と直後に呼ぶ。
    fn run_late_remote(
        st: &mut PlayState,
        g: &mut FakeGame,
        frames: u32,
        see: &mut dyn FnMut(Moment, &FakeGame),
    ) {
        let mut rb = Rollback::new(Config::rollback(Seat::P1, 1, 8).with_time_sync(false));
        for k in 0..frames {
            if k >= 3 {
                let base = k - 2;
                let inp = remote(&rb, base, &[(base & 3) as u16]);
                rb.on_input(&inp);
            }
            let mut sent = 0u32;
            let _ = scan_point(&mut rb, st, g, &mut || (k as u16) & 7, &mut |_| sent += 1);
            see(Moment::BeforeDraw, g);
            g.play_and_draw();
            see(Moment::AfterDraw, g);
            let _ = post_present(&mut rb, st, g);
        }
    }

    /// 描画1回ごとに背景のVMの時計が何tick進んだか。サイドごとに1つずつ入る。
    fn bg_steps(st: &mut PlayState, g: &mut FakeGame, frames: u32) -> Vec<u32> {
        let mut last: Option<[u32; 2]> = None;
        let mut steps = Vec::new();
        run_late_remote(st, g, frames, &mut |m, g| {
            if m == Moment::AfterDraw {
                let now = [0, 1].map(|side| g.bg_clock(side, 0));
                if let Some(old) = last {
                    steps.extend((0..2).map(|i| now[i].wrapping_sub(old[i])));
                }
                last = Some(now);
            }
        });
        steps
    }

    /// fpsの計測のワードは描画だけが書くので書き戻しで変わってはいけない。描画の直後と次の描画の直前で同じになり、fpsの表示は60に集まる。
    #[test]
    fn fps_words_are_left_out_of_the_play_copy() {
        for fixed in [true, false] {
            let mut st = if fixed {
                play_state_cutin_live()
            } else {
                PlayState::new(
                    Tables {
                        data: &OLD_PLAY_DATA,
                        ..Tables::th09_play()
                    },
                    ARENA_BASE,
                    ARENA_BYTES,
                )
                .unwrap()
            };
            let mut g = FakeGame::new();
            g.fps_model = true;
            let mut shown = Vec::new();
            let mut drawn: Option<[u32; 2]> = None;
            let mut put_back = 0u32;
            run_late_remote(&mut st, &mut g, 300, &mut |m, g| {
                let words = [FPS_DRAWS, FPS_BASE_MS].map(|a| g.get(a));
                match m {
                    Moment::BeforeDraw => {
                        put_back += u32::from(drawn.is_some_and(|w| w != words));
                    }
                    Moment::AfterDraw => {
                        drawn = Some(words);
                        shown.push(g.get(FPS_SHOWN));
                    }
                }
            });
            let s = st.stats();
            assert_eq!(st.fault(), None);
            assert!(s.restores > 200, "書き戻しが起きていない: {s:?}");
            let at_60 = shown.iter().filter(|&&v| v == 60).count();
            if fixed {
                assert_eq!(put_back, 0, "fps の計測の欄を書き戻した");
                assert!(
                    at_60 >= shown.len() - 31,
                    "直した表で fps の表示が 60 に集まらない: {shown:?}"
                );
            } else {
                assert!(put_back > 100, "直す前の表で書き戻しが見えない: {put_back}");
                assert!(
                    at_60 < shown.len() / 2,
                    "直す前の表でも fps の表示が 60 のまま（不具合を再現できていない）: {shown:?}"
                );
            }
        }
    }

    #[test]
    fn the_play_copy_drops_exactly_the_fps_timing_words() {
        use crate::th09_addr::{FPS_TIMING_END, FPS_TIMING_START};
        let covered = |rows: &[RbData], a: u32| rows.iter().any(|d| (d.start..d.end).contains(&a));
        assert_eq!(
            (FPS_TIMING_START, FPS_TIMING_END),
            (0x004B_42B8, 0x004B_42D0)
        );
        for a in (FPS_TIMING_START - 8..FPS_TIMING_END + 8).step_by(4) {
            let in_fps = (FPS_TIMING_START..FPS_TIMING_END).contains(&a);
            assert_eq!(
                covered(ROLLBACK_DATA, a),
                a >= FPS_TIMING_START,
                "足す前の表 {a:#X}"
            );
            assert_eq!(
                covered(ROLLBACK_PLAY_DATA, a),
                !in_fps && a >= FPS_TIMING_START,
                "製品の経路の表 {a:#X}"
            );
        }
        let gc = ROLLBACK_PLAY_DATA
            .iter()
            .find(|d| d.name == "globals_c")
            .expect("globals_c");
        let base = ROLLBACK_DATA
            .iter()
            .find(|d| d.name == "globals_c")
            .unwrap();
        assert_eq!((gc.start, gc.end), (FPS_TIMING_END, base.end));
    }

    #[test]
    fn background_vms_are_put_back_and_advance_one_tick_per_draw() {
        for fixed in [true, false] {
            let t = if fixed {
                Tables::th09_play()
            } else {
                Tables {
                    vm_arrays: &[],
                    ..Tables::th09_play()
                }
            };
            let mut st = PlayState::new(t, ARENA_BASE, ARENA_BYTES).unwrap();
            let mut g = FakeGame::new();
            g.set_bg(54);
            let steps = bg_steps(&mut st, &mut g, 240);
            let s = st.stats();
            assert_eq!(st.fault(), None, "{:?}", st.place_diag());
            assert!(s.restores > 150, "書き戻しが起きていない: {s:?}");
            assert_eq!(steps.len(), 2 * 239);
            let fast = steps.iter().filter(|&&d| d >= 2).count();
            if fixed {
                assert_eq!(fast, 0, "描画 1 回に背景が 2 tick 以上進んだ: {steps:?}");
                assert!(
                    steps.iter().filter(|&&d| d == 1).count() > 2 * 200,
                    "{steps:?}"
                );
                assert_eq!(s.bg_restored, 2 * s.restores, "{s:?}");
                assert_eq!(s.bg_count_max, 54);
                assert_eq!(g.bg_clock(0, 0), g.bg_clock(1, 53));
            } else {
                assert!(
                    fast > 100,
                    "配列をコピーしなくても背景が速くならない: {steps:?}"
                );
                assert_eq!(s.bg_restored, 0);
            }
        }
    }

    #[test]
    fn background_vm_count_limits() {
        let t = Tables::th09_play();
        let v = &t.vm_arrays[0];
        assert_eq!((v.max, v.elem), (BG_VM_MAX, 0x2A4));
        let shape = |count: u32, arr: u32| {
            let mut g = FakeGame::new();
            let s = g.stage(0);
            g.mem.insert(s + crate::th09_addr::STAGE_BG_VMS, arr);
            g.mem.insert(s + crate::th09_addr::STAGE_BG_VM_COUNT, count);
            vm_array_shape(&t, v, &mut AsLayout(&mut g), 0)
        };
        let ok = |count: u32, arr: u32| shape(count, arr).map(|s| (s.place(), s.over(v)));
        assert_eq!(ok(54, 0x0E00_0000), Ok(((0x0E00_0000, 54 * 0x2A4), false)));
        assert_eq!(
            ok(BG_VM_MAX, 0x0E00_0000),
            Ok(((0x0E00_0000, BG_VM_MAX * 0x2A4), false))
        );
        assert_eq!(ok(BG_VM_MAX + 1, 0x0E00_0000), Ok(((0, 0), true)));
        assert_eq!(ok(0, 0x0E00_0000), Ok(((0, 0), false)));
        assert_eq!(ok(u32::MAX, 0x0E00_0000), Ok(((0, 0), false)), "負の本数");
        assert_eq!(ok(54, 0), Ok(((0, 0), false)));
        let mut g = FakeGame::new();
        g.mem.insert(ROLLBACK_BLOCKS[0].ptr_at, 0);
        assert_eq!(
            vm_array_shape(&t, v, &mut AsLayout(&mut g), 7),
            Err(LayoutError::Null(7))
        );
        let mut st = play_state_cutin_live();
        let mut g = FakeGame::new();
        g.set_bg(BG_VM_MAX + 1);
        let steps = bg_steps(&mut st, &mut g, 120);
        let s = st.stats();
        assert_eq!(st.fault(), None);
        assert!(s.restores > 50);
        assert_eq!(s.bg_restored, 0, "上限を越えた陣を書き戻した");
        assert_eq!(s.bg_over, 2 * s.layout_fills, "{s:?}");
        assert_eq!(s.bg_count_max, BG_VM_MAX + 1);
        assert!(steps.iter().any(|&d| d >= 2), "{steps:?}");
        let text = summary_lines(&s, None).join("\n");
        assert!(text.contains("越えて写さなかった陣 2"), "{text}");
    }

    #[test]
    fn the_play_layout_holds_two_background_arrays() {
        let play = Layout::plan(&Tables::th09_play(), ARENA_BASE, ARENA_BYTES).unwrap();
        let base = Layout::plan(&base_tables(), ARENA_BASE, ARENA_BYTES).unwrap();
        let vms: Vec<&Region> = play
            .regions()
            .iter()
            .filter(|r| matches!(r.kind, RegionKind::VmArray(_)))
            .collect();
        assert_eq!(vms.len(), 2);
        assert!(vms.iter().all(|r| r.cap == BG_VM_MAX * 0x2A4));
        assert_eq!(play.n, MAX_REGIONS);
        assert!(
            !base
                .regions()
                .iter()
                .any(|r| matches!(r.kind, RegionKind::VmArray(_)))
        );
        assert_eq!(
            play.buffer_bytes(),
            base.buffer_bytes() + 0x40 + 2 * BG_VM_MAX * 0x2A4 - 0x18
        );
        let mut g = FakeGame::new();
        g.set_bg(3);
        let mut l = play;
        fill_layout(&mut l, &Tables::th09_play(), &mut AsLayout(&mut g), 0).unwrap();
        let r = l
            .regions()
            .iter()
            .find(|r| r.kind == RegionKind::VmArray(0))
            .copied()
            .unwrap();
        assert_eq!((r.addr, r.len), (0x0E00_0000, 3 * 0x2A4));
        assert!(in_layout(&l, r.addr + r.len - 4));
        assert!(!in_layout(&l, r.addr + r.len), "配列の後ろを範囲の中と見た");
    }

    #[test]
    fn a_background_array_that_changed_shape_is_not_put_back() {
        let mut g = FakeGame::new();
        g.set_bg(10);
        let mut st = play_state_cutin_live();
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .save(1);
        let s = g.stage(1);
        g.mem.insert(s + crate::th09_addr::STAGE_BG_VM_COUNT, 11);
        GameWindow {
            mem: &mut g,
            st: &mut st,
        }
        .restore(1);
        assert_eq!(st.fault(), Some(Fault::PlacesMoved));
        let d = st.place_diag().expect("動いた範囲");
        assert_eq!(d.kind, RegionKind::VmArray(1));
        assert_eq!(d.now, None, "長さが違うのに今のアドレスを言った");
        assert!(d.text(&Tables::th09_play()).contains("p2_bgscroll"));
    }

    #[cfg(dev_assets)]
    #[test]
    fn m8_7_values_appear_in_the_note() {
        use crate::th09_addr::{
            FPS_TIMING_END, FPS_TIMING_START, STAGE_BG_VM_COUNT, STAGE_BG_VMS, VM_CLOCK,
            VM_CUR_INSTR,
        };
        let start = NOTE.find("## 31. ").expect("ノートに §31 が無い");
        let sec = &NOTE[start..];
        for want in [
            format!("`0x{FPS_TIMING_START:08X}`〜`0x{FPS_TIMING_END:08X}`"),
            format!("`0x{FPS_DRAWS:08X}`"),
            format!("`0x{FPS_SHOWN:08X}`"),
            "`0x004316C2`〜`0x004317F3`".to_string(),
            format!("`+0x{STAGE_BG_VMS:X}`"),
            format!("`+0x{STAGE_BG_VM_COUNT:X}`"),
            format!("`+0x{VM_CLOCK:X}`"),
            format!("`+0x{VM_CUR_INSTR:X}`"),
            format!("{BG_VM_MAX} 本"),
            "`0x402628 call 0x401340`".to_string(),
            "`0x401241 call 0x436f30`".to_string(),
        ] {
            assert!(sec.contains(&want), "ノート §31 に {want} が無い");
        }
    }
}
