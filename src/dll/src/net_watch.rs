//! ネットワークの記録をゲームのスレッドから読み取りのスレッドへ渡し、ログの文にする。
//!
//! 渡すものは2つ。どちらもアトミック変数だけでできている:
//! - `NET_FRAMES`: 使ったフレームの入力と時間。1フレーム1件のリングバッファ。読み取りのスレッドが100 msごとに読んで`_net_frames.csv`へ書く。peer_simの記録と突き合わせるため
//! - `NET_STATUS`: 接続と対戦の様子を表す数。tickごとに上書きする。読み取りのスレッドが`snapshot`で読み、本ログと試験のまとめの文にする
//!
//! ゲームのスレッドで呼ぶ`push`と`publish`は確保もパニックもしない。
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU32, Ordering, fence};
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};

use higanr_core::candidate::kind_of;
use higanr_core::handshake::{FailReason, Restart};
use higanr_core::link;
use higanr_core::match_gate::NoMatch;
use higanr_core::net_menu::{PeerStats, other_version_text};
use higanr_core::selection::Agreed;
use higanr_core::wire::{ByeReason, Check, Mode, PROTO_VER, Select};

use crate::netplay::{
    End, FrameRec, FrameTiming, NetPlay, Phase, STEP_LOG_LEN, StepLog, WAIT_OVER_BOUNDS_US,
};
use crate::ring_read::{self, RingRead};
use crate::spectate_watch::{WatchEnd, WatchPlay};
use crate::ticks::classify;
use crate::trial_summary::desync_text;

/// リングバッファの件数。約68秒分。
pub const NET_RING_LEN: u32 = 4096;
const NET_RING_MASK: u32 = NET_RING_LEN - 1;
const _: () = assert!(NET_RING_LEN.is_power_of_two());

/// 1件のワードの数。並び:
/// - 0: チケット（書き終わった件の番号 + 1。0 = 書いている途中）
/// - 1: frame
/// - 2: seg << 16 | 1P
/// - 3: delay << 16 | 2P
/// - 4: 余裕（`FrameTiming::margin_us`。なければ`NO_MARGIN`）
/// - 5: 待った時間（`wait_us`）
/// - 6: フレームの始まりで待った時間（`head_wait_us`）
const SLOT_WORDS: usize = 7;
/// 値がないことを示すワード。余裕とRTTに使う。
const NO_MARGIN: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetFrame {
    pub rec: FrameRec,
    pub timing: FrameTiming,
}

/// 使ったフレームのリングバッファ。書き手はゲームのスレッドだけ（`push`）。読み手は読み取りのスレッドだけ（`read`）。
pub struct NetFrameRing {
    slots: [[AtomicU32; SLOT_WORDS]; NET_RING_LEN as usize],
    next: AtomicU32,
}

pub type FrameRead = RingRead<NetFrame>;

impl NetFrameRing {
    pub const fn new() -> Self {
        NetFrameRing {
            slots: [const { [const { AtomicU32::new(0) }; SLOT_WORDS] }; NET_RING_LEN as usize],
            next: AtomicU32::new(0),
        }
    }

    /// 1件書く。書いている間はチケットを0にして、読み手が途中の値を使わないようにする（`feeds::FeedRing::push`と同じ順）。
    pub fn push(&self, r: &FrameRec, t: &FrameTiming) {
        let seq = self.next.load(Ordering::Relaxed);
        let slot = &self.slots[(seq & NET_RING_MASK) as usize];
        slot[0].store(0, Ordering::Relaxed);
        fence(Ordering::Release);
        slot[1].store(r.frame, Ordering::Relaxed);
        slot[2].store(u32::from(r.seg) << 16 | u32::from(r.p1), Ordering::Relaxed);
        slot[3].store(
            u32::from(t.delay) << 16 | u32::from(r.p2),
            Ordering::Relaxed,
        );
        slot[4].store(
            t.margin_us.map_or(NO_MARGIN, |m| m.min(NO_MARGIN - 1)),
            Ordering::Relaxed,
        );
        slot[5].store(t.wait_us, Ordering::Relaxed);
        slot[6].store(t.head_wait_us, Ordering::Relaxed);
        slot[0].store(seq.wrapping_add(1), Ordering::Release);
        self.next.store(seq.wrapping_add(1), Ordering::Release);
    }

    pub fn next_seq(&self) -> u32 {
        self.next.load(Ordering::Acquire)
    }

    pub fn read(&self, seq: u32) -> FrameRead {
        let slot = &self.slots[(seq & NET_RING_MASK) as usize];
        let t1 = slot[0].load(Ordering::Acquire);
        let (frame, a, b, margin, wait, head_wait) = (
            slot[1].load(Ordering::Relaxed),
            slot[2].load(Ordering::Relaxed),
            slot[3].load(Ordering::Relaxed),
            slot[4].load(Ordering::Relaxed),
            slot[5].load(Ordering::Relaxed),
            slot[6].load(Ordering::Relaxed),
        );
        fence(Ordering::Acquire);
        let t2 = slot[0].load(Ordering::Relaxed);
        FrameRead::of(classify(seq, t1, t2), || NetFrame {
            rec: FrameRec {
                seg: (a >> 16) as u16,
                frame,
                p1: a as u16,
                p2: b as u16,
            },
            timing: FrameTiming {
                delay: (b >> 16) as u8,
                margin_us: (margin != NO_MARGIN).then_some(margin),
                wait_us: wait,
                head_wait_us: head_wait,
            },
        })
    }

    /// `next`から後の件を`out`へ足す。読む前に上書きされた件は`lost`に数える。
    pub fn drain(&self, next: &mut u32, lost: &mut u64, out: &mut Vec<NetFrame>) {
        let read = |seq| self.read(seq);
        *lost += ring_read::drain(self.next_seq(), NET_RING_LEN, next, read, |r| out.push(r));
    }
}

impl Default for NetFrameRing {
    fn default() -> Self {
        Self::new()
    }
}

pub static NET_FRAMES: NetFrameRing = NetFrameRing::new();

/// ゲームのスレッドがtickごとに書く数。読み取りのスレッドがログに使う。
/// 値ごとに別のアトミック変数なので、読んだ値が全部同じtickのものとは限らない。
pub struct NetStatus {
    w: [AtomicU32; STATUS_WORDS],
}

// ---- `NetStatus`のワードの位置 ----
// `S_*`は各グループの最初の位置。説明の「+n」はそこからn番目のワード。
const STATUS_WORDS: usize = S_SPLIT + SPLIT_WORDS;
const S_PHASE: usize = 0;
const S_END: usize = 1;
const S_END_DETAIL: usize = 2;
const S_TICKS: usize = 3;
const S_PLAYED: usize = 4;
const S_ZERO: usize = 5;
const S_STALLS: usize = 6;
const S_MAX_STALL: usize = 7;
const S_HOLD: usize = 8;
const S_LOCAL_READS: usize = 9;
const S_SEGS: usize = 10;
const S_CHARGE_FAIL: usize = 11;
const S_CHECK_OK: usize = 12;
const S_DELAY: usize = 13;
// 選択の画面（難易度・キャラ・マップ）。
const S_MENU_FRAMES: usize = 14;
const S_MENU_APPLIED: usize = 15;
const S_MENU_HELD: usize = 16;
const S_MENU_ALIGN_MISS: usize = 17;
const S_MENU_LOST: usize = 18;
/// 自分のSELECT（`pack_select`の2ワード）と、両者でそろった値（`pack_agreed`の2ワード）。
const S_OWN_SELECT: usize = 19;
const S_AGREED: usize = 21;
/// 入った押下の数と、最後の`STEP_LOG_LEN`個の押下（1つ2ワード。`store_steps`）。
const S_STEP_COUNT: usize = 23;
const S_STEPS: usize = 24;
/// ディレイの切替と待ち時間:
/// - +0〜3: 切替を要求した数・前の切替が済んでおらず次のフレームへ回した数・断られた数・使った切替の数
/// - +4: 余裕が分からなかったフレームの数
/// - +5・+6: 時刻が来て待ちが終わった数と、頼んだ時刻からの遅れの最大（µs）
/// - +7〜11: その遅れの分布（`WAIT_OVER_BOUNDS_US`で区切った5枠）
const S_TIMING: usize = S_STEPS + 2 * STEP_LOG_LEN;
const TIMING_WORDS: usize = 12;
/// 接続の手順を作り直した回数と、最後の1回の内容（`restart_code`）。
const S_HS: usize = S_TIMING + TIMING_WORDS;
/// ネットワークの選択の合意がないまま場面2へ移ったtickの数。タイトルのデモなど。
const S_LOCAL_SCENE2: usize = S_HS + 2;
/// 受信の数（`link::RecvCounts`）。「来なかった」と「来たが捨てた」を見分けるため。
/// - +0〜3: 届いた数・候補にない送信元の数・タグの誤りの数・別のセッションの数
/// - +4・+5: 最後に捨てた送信元（`pack_from`）
/// - +6・+7: 候補にない送信元を学んだ候補に足した数と、上限で断った数
const S_RECV: usize = S_HS + 3;
const RECV_WORDS: usize = 8;
/// キャラ選択でカーソルを書いたとき、立ち絵も追わせた回数と追わせなかった回数。
const S_PORTRAIT: usize = S_RECV + RECV_WORDS;
/// 接続する前の選択の画面で捨てた決定の押下の数。
const S_PRE_LINK: usize = S_PORTRAIT + 2;
/// 接続の状態:
/// - +0: bit0 = 接続したかどうか、bit1 = rollbackかどうか、bit2 = 経路が学んだ候補かどうか、bit3 = `CONN_WATCHER`、bit4 = `CONN_VPN`、bit8以上 = 経路の種類（`CandKind`の値）
/// - +1: セッションを作ってから接続するまでの時間（ms）
/// - +2: 最後に測ったRTT（ms。測れていなければ`NO_MARGIN`）
/// - +3: 今までに測れたPONGの数
const S_CONN: usize = S_PRE_LINK + 1;
const CONN_WORDS: usize = 4;
/// 同期ズレが見つかったときの自分と相手のCHECK（`pack_check`の4ワードずつ）。`End::Desync`になったときだけ書く。
const S_DESYNC: usize = S_CONN + CONN_WORDS;
const DESYNC_WORDS: usize = 8;
/// 対戦の成立の手順（READY。`higanr_core::match_gate`）。`code_side = game`の実行だけで使う。
/// - +0: `gate_flags`
/// - +1〜3: READYを送った数・受けた数・そのうち重複の数
const S_GATE: usize = S_DESYNC + DESYNC_WORDS;
const GATE_WORDS: usize = 4;
/// ディレイの選択（`higanr_core::delay_pick`）:
/// - +0: bit0 = 選択の処理があるかどうか、bit1 = ホストかどうか、bit2 = 値を選択済みかどうか
/// - +1: 最後に選んだ値（9 = auto）
/// - +2: Ctrl+数字を押した回数
const S_PICK: usize = S_GATE + GATE_WORDS;
const PICK_WORDS: usize = 3;
/// INPUTの受信の数（`link::ConnCounts`）。どちらの同期方式でも書く。
/// - +0〜3: 受け入れた数・前のマッチのINPUTの数・それに前のマッチの最後のINPUTを送り返した数・別のマッチの数
/// - +4〜6: ほかの理由で捨てた数・そのうち`GuestLat`・そのうち`BadLat`
const S_INPUT: usize = S_PICK + PICK_WORDS;
const INPUT_WORDS: usize = 7;
/// フレームの始まりの待ち（`NetPlay::head_wait`）:
/// - +0: 待つ時間の上限（µs。0 = 待たない）
/// - +1・+2: 待った回数と時間の合計（µs）
/// - +3: 上限まで待っても届かなかった回数
const S_HEAD: usize = S_INPUT + INPUT_WORDS;
const HEAD_WORDS: usize = 4;
/// 接続できなかった理由を調べるための数。候補の種類ごとの4ワードは`link::kind_slot`の並び。
/// - +0〜3: 送ったHELLOの数
/// - +4〜7: 相手の候補の数
/// - +8: 今のセッションを作った時刻（ms）
/// - +9: 学んだ候補へ送ったHELLOの数。+0〜3には入らない
///
/// 自分の候補・送信の誤り・STUNの結果は受信側が持っているので、読み取りのスレッドが`NetSnapshot::diag`に足す。
const S_DIAG: usize = S_HEAD + HEAD_WORDS;
const DIAG_WORDS: usize = 2 * link::KIND_SLOTS + 2;
/// 同期ズレでマッチを止めた記録:
/// - +0: `STOP_*`のビット（`NetPlay::stop_flags`）
/// - +1: 止めている間に描画だけをしたフレームの数
/// - +2: 止めるまでに使ったフレームの数
const S_STOP: usize = S_DIAG + DIAG_WORDS;
const STOP_WORDS: usize = 3;
/// ディレイの切替の記録。値は`rollback::Stats`か`lockstep::Stats`から取る（`dsw_words`）。
/// - +0・+1: 始まりの値を渡した数と、そのうち今と同じ値だった数
/// - +2・+3: ゲストが要求した数と、通ったと分からないまま諦めた数
/// - +4・+5: ホストが要求を受け取った数と、同じ要求がまた届いた数
/// - +6: マッチの途中の予定の数（rollbackだけ）
/// - +7・+8: 増やしたときに埋めた入力の数と、減らしたときに捨てた取得の数。delay方式で書くのは捨てた数だけ
/// - +9〜11: 遅れて変えた数・使う前に取り消した数・ゲストがディレイを知るまで送らずに持った押下の数（rollbackだけ）
/// - +12・+13: マッチの始まりの値を直接変えた数とautoを使った数（rollbackだけ）
/// - +14・+15: 数字キーの押下を渡した数と、そのうち今の状態と同じだった数
/// - +16: autoの見直しで推奨値が違うのに変えなかった数
/// - +17から: 新しい方から`DSW_SHOWN`件の予定。古い順に並べる（`pack_dsw`）
const S_DSW: usize = S_STOP + STOP_WORDS;
const DSW_HEAD_SETS: usize = 12;
const DSW_AUTO: usize = 13;
const DSW_DIGITS: usize = 14;
const DSW_DIGIT_UNCHANGED: usize = 15;
const DSW_AUTO_HELD: usize = 16;
const DSW_COUNTS: usize = 17;
const _: () = assert!(DSW_AUTO_HELD < DSW_COUNTS, "数の欄の後に予定の記録を置く");
/// 本ログに出す予定の数。
const DSW_SHOWN: usize = 8;
const DSW_REC_WORDS: usize = 3;
const DSW_WORDS: usize = DSW_COUNTS + DSW_REC_WORDS * DSW_SHOWN;
const _: () = assert!(DSW_SHOWN <= higanr_core::rollback::D_SWITCH_LOG);
/// キャラ選択での同期方式の切替（Ctrl+Tab）と、ホストの表示用の状態（HOST_STATE）の数。`F_*`が位置。
/// - `F_TABS`・`F_TAB_IGNORED`・`F_ASKED`: Tabを押した数・そのうち効かなかった数・切替を求めた数
/// - `F_STEPS`・`F_REFUSED`・`F_BAD`: 切替のSTEPを適用した数・断った数・値を読めなかった数
/// - `F_FLAGS`: `FMT_ABLE` = 両者ともrollbackが使える、`FMT_ROLLBACK` = 今の同期方式がrollback
/// - `F_APPLIED`・`F_CHANGED`・`F_CORE_REFUSED`: セッションが切替を適用した数・同期方式が実際に変わった数・断った数（`link::FormatStats`）
/// - `F_HS_SENT`・`F_HS_RX`・`F_HS_STALE`: HOST_STATEを送った数・受けた数・古いので捨てた数
/// - `F_LOG`から: 最近の`FORMAT_LOG`件の切替。古い順に並べる（`pack_fmt`）
const S_FMT: usize = S_DSW + DSW_WORDS;
const F_TABS: usize = 0;
const F_TAB_IGNORED: usize = 1;
const F_ASKED: usize = 2;
const F_STEPS: usize = 3;
const F_REFUSED: usize = 4;
const F_BAD: usize = 5;
const F_FLAGS: usize = 6;
const F_APPLIED: usize = 7;
const F_CHANGED: usize = 8;
const F_CORE_REFUSED: usize = 9;
const F_HS_SENT: usize = 10;
const F_HS_RX: usize = 11;
const F_HS_STALE: usize = 12;
const F_LOG: usize = 13;
const FMT_REC_WORDS: usize = 2;
const FMT_WORDS: usize = F_LOG + FMT_REC_WORDS * higanr_core::link::FORMAT_LOG;
const FMT_ABLE: u32 = 1;
const FMT_ROLLBACK: u32 = 2;
/// 観戦者が受けた、対戦する2人の間の通信の状態（`pack_peer`）。
const S_PEER: usize = S_FMT + FMT_WORDS;
const PEER_WORDS: usize = 2;
/// キャラ選択で相手のサイドのカーソルを書いた数・カーソルの音を鳴らした数・鳴らせなかった数。
const S_SEAT_CURSOR: usize = S_PEER + PEER_WORDS;
const SEAT_CURSOR_WORDS: usize = 3;
/// - +0〜4: `S_STALLS`の内訳（時刻合わせ・先に進みすぎ・場面の境目・ほか・相手の入力待ち）
/// - +5〜8: 選択がそろった数と、ホストの値と違った数（マップ・難易度・オプションのダイジェスト）
const S_SPLIT: usize = S_SEAT_CURSOR + SEAT_CURSOR_WORDS;
const SPLIT_WORDS: usize = 9;
/// `S_CONN`の+0のビット: 観戦者の実行かどうか。
const CONN_WATCHER: u32 = 8;
/// `S_CONN`の+0のビット: VPNで開いた実行かどうか。
const CONN_VPN: u32 = 16;

fn vpn_bit(vpn: bool) -> u32 {
    if vpn { CONN_VPN } else { 0 }
}

/// 同期方式の切替1件を2ワードに詰める。
/// ワード0:
/// - bit31: いつも1。空の枠（0）と区別する
/// - bit15: 相手の押下かどうか
/// - bit14: autoかどうか
/// - bit13・bit12: 前と新しい同期方式（1 = rollback）
/// - bit0〜3: 新しいディレイ
///
/// ワード1: マッチの番号
fn pack_fmt(r: &higanr_core::link::FormatRec) -> [u32; FMT_REC_WORDS] {
    let is_rb = |m: Mode| u32::from(m == Mode::Rollback);
    [
        1 << 31
            | u32::from(r.by_peer) << 15
            | u32::from(r.value.auto) << 14
            | is_rb(r.from) << 13
            | is_rb(r.value.mode) << 12
            | u32::from(r.value.delay & 0xF),
        u32::from(r.seg),
    ]
}

fn fmt_rec_text(w: [u32; FMT_REC_WORDS]) -> Option<String> {
    if w[0] & (1 << 31) == 0 {
        return None;
    }
    let name = |b: u32| if b != 0 { "rollback" } else { "delay" };
    Some(format!(
        "seg {} で {} → {}（D {}・auto {}。{}の押下）",
        w[1],
        name(w[0] >> 13 & 1),
        name(w[0] >> 12 & 1),
        w[0] & 0xF,
        if w[0] & (1 << 14) != 0 {
            "あり"
        } else {
            "なし"
        },
        if w[0] & (1 << 15) != 0 {
            "相手"
        } else {
            "自分"
        },
    ))
}

/// `S_FMT`のワードを作る。接続する前（`conn`が`None`）はTabの数だけが入る。
fn fmt_words(
    s: &crate::netplay::Stats,
    conn: Option<&higanr_core::link::Connected>,
) -> [u32; FMT_WORDS] {
    let mut v = [0u32; FMT_WORDS];
    v[F_TABS] = s.tab_presses;
    v[F_TAB_IGNORED] = s.tab_ignored;
    v[F_ASKED] = s.format_asked;
    v[F_STEPS] = s.format_steps;
    v[F_REFUSED] = s.format_refused;
    v[F_BAD] = s.format_bad;
    let Some(c) = conn else {
        return v;
    };
    v[F_FLAGS] = if c.rollback_able() { FMT_ABLE } else { 0 }
        | if c.mode() == Mode::Rollback {
            FMT_ROLLBACK
        } else {
            0
        };
    let f = c.format_stats();
    v[F_APPLIED] = f.applied;
    v[F_CHANGED] = f.changed;
    v[F_CORE_REFUSED] = f.refused;
    let cc = c.counts();
    let sat = |x: u64| x.min(u64::from(u32::MAX)) as u32;
    v[F_HS_SENT] = sat(cc.host_state_sent);
    v[F_HS_RX] = sat(cc.host_state_rx);
    v[F_HS_STALE] = sat(cc.host_state_stale);
    let n = f.applied as usize;
    let shown = n.min(higanr_core::link::FORMAT_LOG);
    for k in 0..shown {
        let rec = f
            .log
            .get((n - shown + k) % higanr_core::link::FORMAT_LOG)
            .copied();
        if let Some(rec) = rec {
            for (j, w) in pack_fmt(&rec).into_iter().enumerate() {
                if let Some(slot) = v.get_mut(F_LOG + FMT_REC_WORDS * k + j) {
                    *slot = w;
                }
            }
        }
    }
    v
}

// `S_STOP`の+0のビット: 止めた・Escで戻った・相手が同期ズレを知らせてきたので止めた。
const STOP_HELD: u32 = 1;
const STOP_RELEASED: u32 = 2;
const STOP_BY_PEER: u32 = 4;
// `S_GATE`の+0のビット: 成立の手順がある・自分が対戦を選んだ・相手が対戦を選んだ・成立しないまま時間切れ。
const GATE_ON: u32 = 1;
const GATE_LOCAL: u32 = 2;
const GATE_PEER: u32 = 4;
const GATE_EXPIRED: u32 = 8;
/// 相手がREADYを送らないまま成立後の通信を始めたので閉じた（`NoMatch::PeerHasNoGate`）。
const GATE_NO_GATE: u32 = 16;

/// ディレイの予定1件を3ワードに詰める。
/// - ワード0: seg << 16 | 相手の押下かどうか << 12 | 前の値 << 4 | 新しい値
/// - ワード1: 自分が値を変える取得のフレーム
/// - ワード2: ホストが送ったフレーム。ゲストが遅れて受けたときはワード1より小さい。2台の記録はこの値で突き合わせる
fn pack_dsw(x: &higanr_core::rollback::DSwitch) -> [u32; DSW_REC_WORDS] {
    [
        u32::from(x.seg) << 16
            | u32::from(x.by_peer) << 12
            | u32::from(x.from & 0xF) << 4
            | u32::from(x.to & 0xF),
        x.frame,
        x.wire_frame,
    ]
}

fn unpack_dsw(w: [u32; DSW_REC_WORDS]) -> higanr_core::rollback::DSwitch {
    higanr_core::rollback::DSwitch {
        seg: (w[0] >> 16) as u16,
        frame: w[1],
        wire_frame: w[2],
        from: ((w[0] >> 4) & 0xF) as u8,
        to: (w[0] & 0xF) as u8,
        by_peer: w[0] & (1 << 12) != 0,
    }
}

/// `S_DSW`のワードを作る。rollbackなら`r`、delay方式なら`l`を渡す。接続する前は両方`None`。
fn dsw_words(
    s: &crate::netplay::Stats,
    r: Option<&higanr_core::rollback::Stats>,
    l: Option<&higanr_core::lockstep::Stats>,
) -> [u32; DSW_WORDS] {
    let mut v = [0u32; DSW_WORDS];
    v[0] = s.delay_presses;
    v[1] = s.delay_presses_unchanged;
    v[DSW_DIGITS] = s.digit_presses;
    v[DSW_DIGIT_UNCHANGED] = s.digit_unchanged;
    if let Some(r) = r {
        v[2] = r.wish_sent;
        v[3] = r.wish_expired;
        v[4] = r.wish_taken;
        v[5] = r.wish_dup;
        v[6] = r.d_switches;
        v[7] = r.d_filled;
        v[8] = r.d_dropped;
        v[9] = r.d_late;
        v[10] = r.d_cancelled;
        v[11] = r.d_held;
        v[DSW_HEAD_SETS] = r.d_head_sets;
        v[DSW_AUTO] = r.d_auto;
        v[DSW_AUTO_HELD] = r.d_auto_held;
        let n = r.d_switches as usize;
        let shown = n.min(DSW_SHOWN);
        for k in 0..shown {
            let x = r
                .d_switch_log
                .get((n - shown + k) % higanr_core::rollback::D_SWITCH_LOG)
                .copied()
                .unwrap_or_default();
            for (j, w) in pack_dsw(&x).into_iter().enumerate() {
                if let Some(slot) = v.get_mut(DSW_COUNTS + DSW_REC_WORDS * k + j) {
                    *slot = w;
                }
            }
        }
    } else if let Some(l) = l {
        v[2] = l.wish_sent;
        v[3] = l.wish_expired;
        v[4] = l.wish_taken;
        v[5] = l.wish_dup;
        v[8] = l.discarded_captures;
        v[DSW_AUTO_HELD] = l.auto_held;
    }
    v
}

fn gate_flags(g: Option<&higanr_core::match_gate::Gate>) -> u32 {
    g.map_or(0, |g| {
        GATE_ON
            | if g.local() { GATE_LOCAL } else { 0 }
            | if g.peer() { GATE_PEER } else { 0 }
            | if g.expired() { GATE_EXPIRED } else { 0 }
            | if g.closed() == Some(NoMatch::PeerHasNoGate) {
                GATE_NO_GATE
            } else {
                0
            }
    })
}

/// CHECKを4ワードに詰める。最後のワードのbit16は値があることを示す。
fn pack_check(c: &Check) -> [u32; 4] {
    [
        u32::from(c.seg) | u32::from(c.rng_state) << 16,
        c.frame,
        c.rng_count,
        u32::from(c.life_1p) | u32::from(c.life_2p) << 8 | 1 << 16,
    ]
}

/// `pack_check`の逆。値がなければ`None`。
fn unpack_check(w: [u32; 4]) -> Option<Check> {
    (w[3] & 1 << 16 != 0).then_some(Check {
        seg: w[0] as u16,
        rng_state: (w[0] >> 16) as u16,
        frame: w[1],
        rng_count: w[2],
        life_1p: w[3] as u8,
        life_2p: (w[3] >> 8) as u8,
    })
}

/// 送信元を2ワード（IPv4のアドレス, ポート）に詰める。ポートのワードのbit16は値があること、bit17はIPv6を示す。IPv6のアドレスは入れない。
/// 2ワードは別々に読むので、送信元が変わった瞬間は違う送信元のアドレスとポートの組み合わせになりうる。使うのはログだけ。
fn pack_from(a: Option<SocketAddr>) -> [u32; 2] {
    match a {
        None => [0, 0],
        Some(SocketAddr::V4(v)) => [u32::from(*v.ip()), 1 << 16 | u32::from(v.port())],
        Some(SocketAddr::V6(v)) => [0, 1 << 16 | 1 << 17 | u32::from(v.port())],
    }
}

fn from_text(ip: u32, port: u32) -> Option<String> {
    if port & 1 << 16 == 0 {
        return None;
    }
    if port & 1 << 17 != 0 {
        return Some("IPv6".to_string());
    }
    Some(format!("{}:{}", Ipv4Addr::from(ip), port & 0xFFFF))
}

/// 自分のSELECTを2ワードに詰める。2ワード目のbit16は値があることを示す。
fn pack_select(s: Option<Select>) -> [u32; 2] {
    s.map_or([0, 0], |s| {
        [
            u32::from_le_bytes([s.chara, s.color, s.life, s.charge]),
            u32::from_le_bytes([s.map, s.difficulty, 1, 0]),
        ]
    })
}

/// 両者でそろった選択を2ワードに詰める。2ワード目のbit16は値があることを示す。
/// bit24からはホストの値との食い違い: bit24 = マップ、bit25 = 難易度、bit26 = オプションのダイジェスト
fn pack_agreed(a: Option<Agreed>) -> [u32; 2] {
    a.map_or([0, 0], |a| {
        let m = &a.mismatch;
        let flags = u8::from(m.map) | u8::from(m.difficulty) << 1 | u8::from(m.option_digest) << 2;
        [
            u32::from_le_bytes([a.peer.chara, a.peer.color, a.peer.life, a.peer.charge]),
            u32::from_le_bytes([a.map, a.difficulty, 1, flags]),
        ]
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NetSnapshot {
    pub phase: u32,
    /// 終わりの種類（`END_*`。0 = まだ終わっていない）と、種類ごとの値。
    pub end: u32,
    pub end_detail: u32,
    pub ticks: u32,
    pub played: u32,
    pub zero: u32,
    pub stalls: u32,
    /// `stalls`の内訳。足すと`stalls`になる。観戦者の実行では0。
    pub stalls_sync: u32,
    pub stalls_ahead: u32,
    pub stalls_boundary: u32,
    pub stalls_other: u32,
    pub stalls_peer: u32,
    pub max_stall_run: u32,
    pub hold_frames: u32,
    pub local_reads: u32,
    pub segs_started: u32,
    pub charge_write_failures: u32,
    pub check_matches: u32,
    pub delay: u32,
    /// 接続の手順を作り直した回数と、最後の1回の内容（`restart_code`）。
    pub hs_restarts: u32,
    pub hs_restart_last: u32,
    pub local_scene2: u32,
    /// 受信の数（`link::RecvCounts`）。セッションを作り直すと0から数え直す。
    pub recv_in: u32,
    pub recv_foreign: u32,
    pub recv_bad_tag: u32,
    pub recv_wrong_session: u32,
    /// 候補にない送信元を学んだ候補に足した数と、上限で断った数。
    pub recv_learned: u32,
    pub recv_learn_refused: u32,
    /// 最後に捨てた送信元（`pack_from`）。文字列は`last_foreign_text`で取る。
    pub last_foreign_ip: u32,
    pub last_foreign_port: u32,
    /// INPUTの受信の数（`link::ConnCounts`）。
    pub input_accepted: u32,
    pub input_prev_seg: u32,
    pub input_prev_replies: u32,
    pub input_other_seg: u32,
    /// 捨てたINPUTの数。下の2つを含む。
    pub input_rejected: u32,
    pub input_guest_lat: u32,
    pub input_bad_lat: u32,
    // ---- 試験のまとめ（`trial_summary`）----
    /// 接続したことがあるかどうか。
    pub connected: bool,
    /// 同期方式がrollbackかどうか。接続する前はfalse。
    pub rollback: bool,
    pub path_kind: u32,
    /// 使った経路が、接続コードになかった送信元（学んだ候補）かどうか。
    pub path_learned: bool,
    pub connect_wait_ms: u32,
    /// 最後に測ったRTT（ms）。測れていなければ`None`。
    pub rtt_ms: Option<u32>,
    /// 今までに測れたPONGの数。読み取りのスレッドは1秒ごとに`rtt_ms`を集める。同じPONGを2度数えず、見逃した数も分かるようにする。
    pub rtt_pongs: u32,
    // ---- 接続できなかった理由を調べるための数（`diag_text`）----
    /// 今のセッションが送ったHELLOの数と相手の候補の数。候補の種類ごと（`link::kind_slot`の並び）。セッションを作る前は`peer_cands`が全部0。
    pub hello_sent: [u32; link::KIND_SLOTS],
    pub peer_cands: [u32; link::KIND_SLOTS],
    /// 学んだ候補へ送ったHELLOの数。`hello_sent`には入らない。
    pub hello_sent_learned: u32,
    /// 今のセッションを作った時刻（ネットワークを開いてからのms）。
    pub link_started_ms: u32,
    /// 受信側が持つ記録。`NetStatus`にはなく、`script_win::net_status`が足す。
    pub diag: crate::net_udp::NetDiag,
    /// 選択の画面でゲームに入れた押下の数・カーソルを合わせられなかった数・押下なしで選択を出た数・接続する前に捨てた決定の数。
    pub menu_applied: u32,
    pub menu_align_miss: u32,
    pub menu_lost: u32,
    pub menu_pre_link_decides: u32,
    /// 最後にそろった選択とホストの値の食い違い。bit0 = マップ、bit1 = 難易度、bit2 = オプションのダイジェスト。まだそろっていなければ`None`
    pub agreed_mismatch: Option<u8>,
    /// 選択がそろった数と、そのうちホストの値と違った数。
    pub selects_agreed: u32,
    pub select_diff_map: u32,
    pub select_diff_difficulty: u32,
    pub select_diff_digest: u32,
    /// 同期ズレが見つかったときの（自分のCHECK, 相手のCHECK）。
    pub desync: Option<(Check, Check)>,
    /// 同期ズレでマッチを止めた記録: `STOP_*`のビット・止めている間に描画だけをしたフレームの数・止めるまでに使ったフレームの数
    pub stop: u32,
    pub stop_ticks: u32,
    pub stop_played: u32,
    /// 対戦の成立の手順（`gate_flags`。0 = 手順がないか接続する前）と、READYを送った数・受けた数・そのうち重複の数。
    pub gate: u32,
    pub ready_sent: u32,
    pub ready_received: u32,
    pub ready_dup: u32,
    /// 接続が終わってもネットワークを開き直せるかどうか。ゲーム内のメニューの実行でtrueになる。`NetStatus`にはなく、`script_win::net_status`が足す。
    pub relink: bool,
    /// 観戦者の実行かどうか。trueならディレイとrollbackの値は対戦する側の設定ではないので使わない。
    pub watcher: bool,
    /// VPNで開いた実行かどうか。trueなら外側の候補を「VPN」と書く。
    pub vpn: bool,
    /// 観戦者の実行だけ: 対戦する2人の間の通信の状態。まだ受けていなければ`None`。
    pub peer: Option<PeerStats>,
    /// 観戦者へ配信できる実行だけ: 観戦者の数。`NetStatus`にはなく、`script_win::net_status`が足す。
    pub spectators: Option<SpectatorCounts>,
}

/// 接続ごとのログに出す観戦者の数（`spectate_host::Snapshot`から取る）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SpectatorCounts {
    /// 今接続している人数。
    pub now: u32,
    /// 観戦のホストを作ってからの数: 入った・自分で抜けた・応答がないので外した・上限で断った
    pub joined: u32,
    pub left: u32,
    pub silenced: u32,
    pub refused_full: u32,
}

/// `PeerStats`を2ワードに詰める。
/// - ワード0: bit0 = 受けたかどうか、bit1 = pingが測れているかどうか、bit2 = rollbackのマッチかどうか
/// - ワード1: ping | ディレイ << 16 | rollbackの値 << 24
fn pack_peer(p: Option<PeerStats>) -> [u32; PEER_WORDS] {
    p.map_or([0; PEER_WORDS], |p| {
        [
            1 | u32::from(p.ping_ms.is_some()) << 1 | u32::from(p.rollback.is_some()) << 2,
            u32::from(p.ping_ms.unwrap_or(0))
                | u32::from(p.latency) << 16
                | u32::from(p.rollback.unwrap_or(0)) << 24,
        ]
    })
}

fn unpack_peer(w: [u32; PEER_WORDS]) -> Option<PeerStats> {
    (w[0] & 1 != 0).then(|| PeerStats {
        ping_ms: (w[0] & 2 != 0).then_some((w[1] & 0xFFFF) as u16),
        latency: (w[1] >> 16) as u8,
        rollback: (w[0] & 4 != 0).then_some((w[1] >> 24) as u8),
    })
}

/// 接続の手順の最後の作り直しを1ワードに詰める。0 = まだ作り直していない
/// - bit0〜3: やめた理由。1 = 相手のnonceが自分と同じ、2 = 1通も届かない、3 = 届いたが接続できない、4 = ほか
/// - bit4から: 作り直し方。1 = 最初から、2 = 役割と相手の値を引き継ぐ
pub fn restart_code(last: Option<(FailReason, Restart)>) -> u32 {
    last.map_or(0, |(why, kind)| {
        let w = match why {
            FailReason::SameNonce => 1,
            FailReason::NothingReceived => 2,
            FailReason::NoHandshake => 3,
            // バージョン違いとビルド違いでは作り直さない（`Handshake::restart`が断る）のでここには来ない。
            FailReason::OtherVersion { .. } | FailReason::OtherBuild { .. } => 4,
        };
        let k = match kind {
            Restart::Fresh => 1,
            Restart::Resume => 2,
        };
        w | k << 4
    })
}

/// `S_CONN`の+0のうち、`CONN_WATCHER`と`CONN_VPN`以外を作る。
fn pack_conn(connected: bool, rollback: bool, learned: bool, kind: u32) -> u32 {
    u32::from(connected) | u32::from(rollback) << 1 | u32::from(learned) << 2 | kind << 8
}

pub(crate) fn phase_code(p: Phase) -> u32 {
    match p {
        Phase::Unconnected => 0,
        Phase::Selecting => 1,
        Phase::Holding => 2,
        Phase::Loading => 3,
        Phase::Lockstep => 4,
        Phase::Ended => 5,
    }
}

/// 接続の手順をやめた理由を終わりの値にする。`END_NO_LINK`では0〜2、`END_OTHER_VERSION`と`END_OTHER_BUILD`では相手のバージョンかビルドの識別。
fn fail_code(r: FailReason) -> u32 {
    match r {
        FailReason::SameNonce => 0,
        FailReason::NothingReceived => 1,
        FailReason::NoHandshake => 2,
        FailReason::OtherVersion { theirs } => u32::from(theirs),
        FailReason::OtherBuild { theirs } => theirs,
    }
}

// 終わりの種類（`NetSnapshot::end`）。0 = まだ終わっていない。`NetSnapshot::text`の`ENDS`と同じ順にすること。括弧の中は`end_detail`の値。
/// 接続できなかった（`fail_code`）。
pub(crate) const END_NO_LINK: u32 = 1;
/// 相手のBYEを受けた（BYEの理由の番号）。
pub(crate) const END_PEER_BYE: u32 = 2;
/// 相手から何も届かなくなった。
pub(crate) const END_DEAD: u32 = 3;
/// 同期ズレ（食い違ったCHECKのフレーム）。
pub(crate) const END_DESYNC: u32 = 4;
/// 自分から終えた（BYEの理由の番号）。
pub(crate) const END_CLOSED: u32 = 5;
/// 相手のSELECTの値が範囲の外だった（その値）。
pub(crate) const END_BAD_SELECT: u32 = 6;
/// 相手の押下をゲームに入れられないまま時間が過ぎた。2台の画面が合っていない（押下のstep）。
pub(crate) const END_MENU_STUCK: u32 = 7;
/// 対戦が成立しないまま時間切れになった。
pub(crate) const END_GATE_TIMED_OUT: u32 = 8;
/// 相手が対戦の成立の手順（READY）に対応していないので閉じた。
pub(crate) const END_PEER_NO_GATE: u32 = 9;
/// 対戦が成立する前に相手が閉じた（BYEの理由の番号）。
pub(crate) const END_GATE_PEER_LEFT: u32 = 10;
/// 相手のHiganRToolのバージョンが違うので接続しなかった（相手のバージョン）。
pub(crate) const END_OTHER_VERSION: u32 = 11;
/// 相手のHiganRToolのビルドが違うので接続しなかった（相手のビルドの識別）。
pub(crate) const END_OTHER_BUILD: u32 = 12;

/// 観戦者の終わりを対戦と同じ番号（`END_*`）にする。同じ番号がないものは近いものに当てる。
/// 例: 接続コードが貼られなかった = 接続できなかった（1通も届かない）、記録の流れが切れた = 相手から何も届かなくなった
fn watch_end_code(e: Option<WatchEnd>) -> (u32, u32) {
    match e {
        None => (0, 0),
        Some(WatchEnd::HostEnded(r)) => (END_PEER_BYE, r as u32),
        Some(WatchEnd::HostSilent | WatchEnd::Lost) => (END_DEAD, 0),
        Some(WatchEnd::GaveUp) => (END_NO_LINK, fail_code(FailReason::NothingReceived)),
        Some(WatchEnd::BadSelect(b)) => (END_BAD_SELECT, b.value as u32),
        Some(WatchEnd::Stuck(st)) => (END_MENU_STUCK, u32::from(st.step)),
        Some(WatchEnd::HoldTimeout) => (END_MENU_STUCK, 0),
        Some(WatchEnd::Quit | WatchEnd::BufferFull | WatchEnd::Broken) => {
            (END_CLOSED, ByeReason::Cancelled as u32)
        }
    }
}

/// 終わり方を（`END_*`, 種類ごとの値）にする。
pub fn end_code(e: Option<End>) -> (u32, u32) {
    match e {
        None => (0, 0),
        Some(End::HandshakeFailed(r @ FailReason::OtherVersion { .. })) => {
            (END_OTHER_VERSION, fail_code(r))
        }
        Some(End::HandshakeFailed(r @ FailReason::OtherBuild { .. })) => {
            (END_OTHER_BUILD, fail_code(r))
        }
        Some(End::HandshakeFailed(r)) => (END_NO_LINK, fail_code(r)),
        Some(End::PeerBye(r)) => (END_PEER_BYE, r as u32),
        Some(End::Dead) => (END_DEAD, 0),
        Some(End::Desync { local, .. }) => (END_DESYNC, local.frame),
        Some(End::Closed(r)) => (END_CLOSED, r as u32),
        Some(End::BadSelect(b)) => (END_BAD_SELECT, b.value as u32),
        Some(End::MenuStuck(st)) => (END_MENU_STUCK, u32::from(st.step)),
        // 成立しないまま閉じたときは値を0にする。相手が閉じたときだけBYEの理由の番号を入れる。
        Some(End::Unmatched(NoMatch::TimedOut)) => (END_GATE_TIMED_OUT, 0),
        Some(End::Unmatched(NoMatch::PeerHasNoGate)) => (END_PEER_NO_GATE, 0),
        Some(End::Unmatched(NoMatch::PeerLeft)) => {
            (END_GATE_PEER_LEFT, ByeReason::Cancelled as u32)
        }
    }
}

impl NetStatus {
    pub const fn new() -> Self {
        NetStatus {
            w: [const { AtomicU32::new(0) }; STATUS_WORDS],
        }
    }

    /// `base`から順に書く。配列からはみ出す分は書かない。
    fn put(&self, base: usize, vals: impl IntoIterator<Item = u32>) {
        for (a, v) in self.w.iter().skip(base).zip(vals) {
            a.store(v, Ordering::Relaxed);
        }
    }

    fn at(&self, i: usize) -> u32 {
        self.w.get(i).map_or(0, |a| a.load(Ordering::Relaxed))
    }

    /// 入った押下を書く。1つ2ワード:
    /// - ワード0: step << 16 | 画面 << 8 | value
    /// - ワード1: 種類 | 自分の押下かどうか << 4
    fn store_steps(&self, log: &StepLog) {
        self.put(S_STEP_COUNT, [log.count]);
        for (i, r) in log.iter().enumerate() {
            let st = r.step;
            self.put(
                S_STEPS + 2 * i,
                [
                    u32::from(st.step) << 16 | u32::from(st.screen) << 8 | u32::from(st.value),
                    u32::from(st.kind.to_u8()) | u32::from(r.own) << 4,
                ],
            );
        }
    }

    /// 対戦する側の数を書く。ゲームのスレッドで呼ぶ。確保しない。
    pub fn publish(&self, np: &NetPlay, vpn: bool) {
        let s = np.stats();
        let (end, detail) = end_code(np.end());
        let c = |v: u64| v.min(u64::from(u32::MAX)) as u32;
        // rollbackでもdelay方式でも今のディレイを書く。rollbackではマッチの途中でも変わる。
        let (check_ok, delay) = np.connected().map_or((0, 0), |c| {
            (c.counts().check_matches, u32::from(c.cur_delay()))
        });
        let vals = [
            phase_code(np.phase()),
            end,
            detail,
            c(s.ticks),
            c(s.played),
            c(s.zero_ticks),
            c(s.stalls),
            s.max_stall_run,
            c(s.hold_frames),
            c(s.local_reads),
            s.segs_started,
            s.charge_write_failures,
            check_ok,
            delay,
        ];
        self.put(S_PHASE, vals);
        let (own, agreed) = np.selects();
        let [o0, o1] = pack_select(own);
        let [a0, a1] = pack_agreed(agreed);
        let menu = [
            c(s.menu_frames),
            s.menu_applied,
            c(s.menu_held),
            s.menu_align_miss,
            s.menu_lost,
            o0,
            o1,
            a0,
            a1,
        ];
        self.put(S_MENU_FRAMES, menu);
        let [h0, h1, h2, h3, h4] = s.wait_over_hist;
        let timing = [
            s.lat_requested,
            s.lat_busy,
            s.lat_refused,
            s.switches,
            c(s.margin_unknown),
            c(s.wait_timeouts),
            s.wait_over_max_us,
            c(h0),
            c(h1),
            c(h2),
            c(h3),
            c(h4),
        ];
        self.put(S_TIMING, timing);
        self.put(S_HS, [s.hs_restarts, restart_code(s.hs_restart_last)]);
        self.put(S_LOCAL_SCENE2, [s.local_scene2]);
        self.put(
            S_PORTRAIT,
            [s.menu_portrait_called, s.menu_portrait_refused],
        );
        self.put(S_PRE_LINK, [s.menu_pre_link_decides]);
        self.put(
            S_SEAT_CURSOR,
            [
                s.menu_peer_writes,
                s.menu_cursor_se,
                s.menu_cursor_se_failed,
            ],
        );
        let conn = np.connected();
        let kind = np.link_path().map_or(0, |a| u32::from(kind_of(a).to_u8()));
        let rtt = conn
            .and_then(|c| c.liveness().rtt_ms())
            .map_or(NO_MARGIN, |m| m.min(NO_MARGIN - 1));
        self.put(
            S_CONN,
            [
                pack_conn(
                    conn.is_some(),
                    conn.is_some_and(|c| c.mode() == Mode::Rollback),
                    np.link_path_is_learned(),
                    kind,
                ) | vpn_bit(vpn),
                np.connect_wait_ms().unwrap_or(0),
                rtt,
                conn.map_or(0, |c| c.liveness().counters().pongs_received),
            ],
        );
        self.put(
            S_SPLIT,
            [
                c(s.stalls_sync),
                c(s.stalls_ahead),
                c(s.stalls_boundary),
                c(s.stalls_other),
                c(s.stalls_peer),
                s.selects_agreed,
                s.select_diff_map,
                s.select_diff_difficulty,
                s.select_diff_digest,
            ],
        );
        // 同期ズレは1回だけ起きて接続が終わるので、書いた後に変わることはない。
        if let Some(End::Desync { local, remote }) = np.end() {
            self.put(
                S_DESYNC,
                pack_check(&local).into_iter().chain(pack_check(&remote)),
            );
        }
        let gate = conn.and_then(|c| c.match_gate());
        let gc = gate.map(|g| g.counts()).unwrap_or_default();
        self.put(
            S_GATE,
            [
                gate_flags(gate),
                gc.ready_sent,
                gc.ready_received,
                gc.ready_dup,
            ],
        );
        let pick = np.delay_pick().map_or([0; PICK_WORDS], |p| {
            [
                1 | if p.is_host() { 2 } else { 0 } | if p.chosen().is_some() { 4 } else { 0 },
                p.chosen().map_or(0, u32::from),
                p.digits(),
            ]
        });
        self.put(S_PICK, pick);
        self.publish_dsw(np, &s);
        self.put(S_FMT, fmt_words(&s, np.connected()));
        // 接続する前は0。セッションを作り直すと0から数え直す。
        let ic = np.connected().map(|c| c.counts()).unwrap_or_default();
        let input = [
            c(ic.input_accepted),
            c(ic.input_prev_seg),
            c(ic.input_prev_replies),
            c(ic.input_other_seg),
            c(ic.input_rejected),
            c(ic.input_guest_lat),
            c(ic.input_bad_lat),
        ];
        self.put(S_INPUT, input);
        let head = [
            np.head_wait_cap_us(),
            c(s.head_waits),
            c(s.head_wait_us_total),
            c(s.head_wait_caps),
        ];
        self.put(S_HEAD, head);
        // 止めたことがなければ書かない。一度立ったビットは`reset`まで消えない。
        let stop = np.stop_flags();
        if stop != 0 {
            self.put(S_STOP, [stop, c(s.stop_ticks), c(s.stop_played)]);
        }
        let diag = np
            .link_hello_sent()
            .into_iter()
            .chain(np.link_peer_candidates())
            .chain([np.link_started_ms(), np.link_hello_sent_learned()]);
        self.put(S_DIAG, diag);
        let rc = np.recv_counts();
        let [ip, port] = pack_from(rc.last_foreign);
        let recv = [
            c(rc.datagrams_in),
            c(rc.foreign),
            c(rc.bad_tag),
            c(rc.wrong_session),
            ip,
            port,
            c(rc.learned),
            c(rc.learn_refused),
        ];
        self.put(S_RECV, recv);
        self.store_steps(np.step_log());
    }

    /// `S_DSW`を書く。確保しない。
    fn publish_dsw(&self, np: &NetPlay, s: &crate::netplay::Stats) {
        let conn = np.connected();
        let r = conn.and_then(|c| c.rollback()).map(|r| r.stats());
        // rollbackの実行では`lockstep`の数を使わない。
        let l = match (&r, conn) {
            (None, Some(c)) => Some(c.lockstep().stats()),
            _ => None,
        };
        self.store_dsw(dsw_words(s, r.as_ref(), l.as_ref()));
    }

    fn store_dsw(&self, v: [u32; DSW_WORDS]) {
        self.put(S_DSW, v);
    }

    /// ディレイの切替の文（ログ用）。1行目に数、2行目から予定を1件ずつ書く。
    pub fn dsw_text(&self) -> String {
        let l = |i: usize| self.at(S_DSW + i);
        let mut out = format!(
            "遅れの量の切替（Ctrl+数字キー）: 初めの値をネットワークへ渡した {}（今の値と同じ {}）・数字キーで渡した押下 {}（今の値・旗と同じ {}）/ 要求した {}・届いた印を見ずに諦めた {} / 相手の要求を取った {}・重ね {} / seg の途中の予定 {}（埋めた入力ワード {}・捨てた取得 {}・遅れて替えた {}・使われる前に取り消した {}・ゲートの前に持った押下 {}）/ seg の先頭の D を直に替えた {}・auto を使った {}（今の D と同じだった分も含む）・そのうち変わりにくくして据え置いた {}",
            l(0),
            l(1),
            l(DSW_DIGITS),
            l(DSW_DIGIT_UNCHANGED),
            l(2),
            l(3),
            l(4),
            l(5),
            l(6),
            l(7),
            l(8),
            l(9),
            l(10),
            l(11),
            l(DSW_HEAD_SETS),
            l(DSW_AUTO),
            l(DSW_AUTO_HELD)
        );
        let shown = (l(6) as usize).min(DSW_SHOWN);
        for k in 0..shown {
            let at = DSW_COUNTS + DSW_REC_WORDS * k;
            let x = unpack_dsw([l(at), l(at + 1), l(at + 2)]);
            let (what, n) = if x.to > x.from {
                ("埋めた", x.to - x.from)
            } else {
                ("捨てる取得", x.from - x.to)
            };
            // 「ネットワークの F」はホストが送ったフレームなので、同じ予定なら2台のログで同じになる。
            // 「取得のフレーム」は、ゲストが遅れて受けるとそれより大きくなる。
            out.push_str(&format!(
                "\n  seg {} の取得のフレーム {} から D {} → {}（{}。{what} {n}）ネットワークの F {}",
                x.seg,
                x.frame,
                x.from,
                x.to,
                if x.by_peer {
                    "相手の押下"
                } else {
                    "自分の押下"
                },
                x.wire_frame
            ));
        }
        out
    }

    /// 観戦者の数を書く。確保しない。書くのは`publish`と同じワードのうち観戦者にも意味があるものだけで、残りは0のまま。
    /// 観戦者だけの数は`spectate_watch::WATCH_STATUS`にある。
    pub fn publish_watch(&self, wp: &WatchPlay, vpn: bool) {
        let s = wp.stats();
        let c = |v: u64| v.min(u64::from(u32::MAX)) as u32;
        let (end, detail) = watch_end_code(wp.end());
        let joined = wp.is_joined();
        let kind = wp.host_addr().map_or(0, |a| u32::from(kind_of(a).to_u8()));
        let vals = [
            (S_PHASE, phase_code(wp.phase())),
            (S_END, end),
            (S_END_DETAIL, detail),
            (S_TICKS, c(s.ticks)),
            (S_PLAYED, c(s.played)),
            (S_ZERO, c(s.zero_ticks)),
            (S_STALLS, c(s.stalls)),
            (S_MAX_STALL, s.max_stall_run),
            (S_HOLD, c(s.hold_frames)),
            (S_SEGS, s.matches_started),
            (S_CHARGE_FAIL, s.charge_write_failures),
            (S_MENU_FRAMES, c(s.menu_frames)),
            (S_MENU_APPLIED, s.menu_applied),
            (S_MENU_HELD, c(s.menu_held)),
            (S_MENU_ALIGN_MISS, s.menu_align_miss),
            (S_LOCAL_SCENE2, s.local_scene2),
            (S_PORTRAIT, s.menu_portrait_called),
            (S_PORTRAIT + 1, s.menu_portrait_refused),
            (S_PRE_LINK, s.pre_join_decides),
            (
                S_CONN,
                u32::from(joined) | CONN_WATCHER | kind << 8 | vpn_bit(vpn),
            ),
            (S_CONN + 1, s.join_wait_ms.unwrap_or(0)),
            (S_CONN + 2, NO_MARGIN),
        ];
        for (i, v) in vals {
            self.put(i, [v]);
        }
        self.store_peer(wp.hud_facts().and_then(|f| f.stats));
        self.store_steps(wp.step_log());
    }

    fn store_peer(&self, p: Option<PeerStats>) {
        self.put(S_PEER, pack_peer(p));
    }

    pub fn menu_text(&self) -> String {
        let l = |i: usize| self.at(i);
        let count = l(S_STEP_COUNT);
        let mut out = format!(
            "ネットの選択: 選択のフレーム {} / 入れた押下 {} / 持ち越したフレーム {} / カーソルを合わせられなかった {} / 押下なしで選択を出た {} / 立ち絵を追わせた {} / 追わせなかった {} / 相手の席を位置で書いた {} / カーソルの音を積んだ {} / 積めなかった {} / 接続前に落とした決定 {} 回",
            l(S_MENU_FRAMES),
            l(S_MENU_APPLIED),
            l(S_MENU_HELD),
            l(S_MENU_ALIGN_MISS),
            l(S_MENU_LOST),
            l(S_PORTRAIT),
            l(S_PORTRAIT + 1),
            l(S_SEAT_CURSOR),
            l(S_SEAT_CURSOR + 1),
            l(S_SEAT_CURSOR + 2),
            l(S_PRE_LINK)
        );
        let shown = (count as usize).min(STEP_LOG_LEN);
        out.push_str(&format!(
            "\n入った押下（{count} 個のうち最後の {shown} 個。step 画面 種類 value 誰）:"
        ));
        for i in 0..shown {
            let (w0, w1) = (l(S_STEPS + 2 * i), l(S_STEPS + 2 * i + 1));
            let kind = match w1 & 0xF {
                1 => "決定",
                2 => "取消",
                3 => "合わせ",
                4 => "形式",
                _ => "?",
            };
            out.push_str(&format!(
                "\n  {} {} {} {} {}",
                w0 >> 16,
                (w0 >> 8) & 0xFF,
                kind,
                w0 & 0xFF,
                if w1 & 0x10 != 0 { "自分" } else { "相手" }
            ));
        }
        let sel = |base: usize| {
            let (a, b) = (l(base).to_le_bytes(), l(base + 1).to_le_bytes());
            (a, b)
        };
        let (o, om) = sel(S_OWN_SELECT);
        if om[2] != 0 {
            out.push_str(&format!(
                "\n自分の SELECT: キャラ {} 色 {} 初期ライフ {} チャージ型 {} マップ {} 難易度 {}",
                o[0], o[1], o[2], o[3], om[0] as i8, om[1]
            ));
        }
        let (a, am) = sel(S_AGREED);
        if am[2] != 0 {
            out.push_str(&format!(
                "\n揃った値: 相手のキャラ {} 色 {} 初期ライフ {} チャージ型 {} / マップ {} 難易度 {} / 食い違い（bit0 マップ・bit1 難易度・bit2 ダイジェスト） {}",
                a[0], a[1], a[2], a[3], am[0] as i8, am[1], am[3]
            ));
        }
        out
    }

    /// 同期方式の切替とHOST_STATEの文（ログ用）。切替は1件1行。
    pub fn fmt_text(&self) -> String {
        let l = |i: usize| self.at(S_FMT + i);
        let flags = l(F_FLAGS);
        let mut out = format!(
            "対戦の形式の切替（キャラセレクトの Tab）: rollback ができる組 {} / 今の形式 {} / Tab の押下 {}（効かなかった {}）・切替を求めた {} / 入れた切替の STEP {}（箱が入れ替えた {}・うち形式が替わった {}・断った {}+{}・value が読めない {}）\nホストの表示用の状態（HOST_STATE）: 送った {} / 受けた {} / 古い便として捨てた {}",
            if flags & FMT_ABLE != 0 {
                "はい"
            } else {
                "いいえ"
            },
            if flags & FMT_ROLLBACK != 0 {
                "rollback"
            } else {
                "delay"
            },
            l(F_TABS),
            l(F_TAB_IGNORED),
            l(F_ASKED),
            l(F_STEPS),
            l(F_APPLIED),
            l(F_CHANGED),
            l(F_REFUSED),
            l(F_CORE_REFUSED),
            l(F_BAD),
            l(F_HS_SENT),
            l(F_HS_RX),
            l(F_HS_STALE),
        );
        let shown = (l(F_APPLIED) as usize).min(higanr_core::link::FORMAT_LOG);
        for k in 0..shown {
            let at = F_LOG + FMT_REC_WORDS * k;
            if let Some(t) = fmt_rec_text([l(at), l(at + 1)]) {
                out.push_str("\n  ");
                out.push_str(&t);
            }
        }
        out
    }

    pub fn timing_text(&self) -> String {
        let l = |i: usize| self.at(S_TIMING + i);
        let b = WAIT_OVER_BOUNDS_US;
        let p = |i: usize| self.at(S_PICK + i);
        let pick = if p(0) & 1 == 0 {
            String::new()
        } else {
            format!(
                "遅れの量の選び: {} / 最後に作った値 {} / 数字キーを押した {} 回\n{}\n",
                if p(0) & 2 != 0 {
                    "ホスト"
                } else {
                    "ゲスト"
                },
                if p(0) & 4 != 0 {
                    p(1).to_string()
                } else {
                    "-".to_string()
                },
                p(2),
                self.dsw_text()
            )
        };
        let h = |i: usize| self.at(S_HEAD + i);
        // 相手の入力をフレームの始まりで待つ設定で動いたかどうかが分かるように、待たない実行でも1行出す。
        let head = if h(0) == 0 {
            "先頭で待つ: 無効（ini の head_wait = 0 か、ネットワークの対戦でない実行）".to_string()
        } else {
            format!(
                "先頭で待つ: 有効（上限 {} µs。ウィンドウ（b-spin / b）は格子の後、フルスクリーン（ゲーム自身の時計）はゲームがフレームを始める見込みの回だけ。rollback のモードでは待たない）/ 先頭で待った回 {} / 合計 {} µs / 上限に当たった回 {}",
                h(0),
                h(1),
                h(2),
                h(3)
            )
        };
        let fmt = self.fmt_text();
        format!(
            "{pick}latency の切替: 要求した {} / Busy で次のフレームへ回した {} / 断られた予定 {} / 使った切替 {}\n余裕が分からなかったフレーム {}（開始直後の穴埋めを含む）\n待ちが時刻で戻った {} 回。頼んだ時間からの遅れ: {} µs 未満 {} / {} 未満 {} / {} 未満 {} / {} 未満 {} / それ以上 {}（最大 {} µs）\n{head}\n{fmt}",
            l(0),
            l(1),
            l(2),
            l(3),
            l(4),
            l(5),
            b[0],
            l(7),
            b[1],
            l(8),
            b[2],
            l(9),
            b[3],
            l(10),
            l(11),
            l(6)
        )
    }

    pub fn snapshot(&self) -> NetSnapshot {
        let l = |i: usize| self.w[i].load(Ordering::Relaxed);
        let agreed = l(S_AGREED + 1).to_le_bytes();
        let check = |base: usize| unpack_check(core::array::from_fn(|i| l(base + i)));
        NetSnapshot {
            connected: l(S_CONN) & 1 != 0,
            rollback: l(S_CONN) & 2 != 0,
            path_kind: l(S_CONN) >> 8,
            path_learned: l(S_CONN) & 4 != 0,
            connect_wait_ms: l(S_CONN + 1),
            // まだ何も書いていないワードの0を「RTT 0 ms」と読まないように、接続した後だけ読む。
            rtt_ms: Some(l(S_CONN + 2)).filter(|r| *r != NO_MARGIN && l(S_CONN) & 1 != 0),
            rtt_pongs: l(S_CONN + 3),
            menu_applied: l(S_MENU_APPLIED),
            menu_align_miss: l(S_MENU_ALIGN_MISS),
            menu_lost: l(S_MENU_LOST),
            menu_pre_link_decides: l(S_PRE_LINK),
            agreed_mismatch: (agreed[2] != 0).then_some(agreed[3]),
            selects_agreed: l(S_SPLIT + 5),
            select_diff_map: l(S_SPLIT + 6),
            select_diff_difficulty: l(S_SPLIT + 7),
            select_diff_digest: l(S_SPLIT + 8),
            desync: check(S_DESYNC).zip(check(S_DESYNC + 4)),
            stop: l(S_STOP),
            stop_ticks: l(S_STOP + 1),
            stop_played: l(S_STOP + 2),
            phase: l(S_PHASE),
            end: l(S_END),
            end_detail: l(S_END_DETAIL),
            ticks: l(S_TICKS),
            played: l(S_PLAYED),
            zero: l(S_ZERO),
            stalls: l(S_STALLS),
            stalls_sync: l(S_SPLIT),
            stalls_ahead: l(S_SPLIT + 1),
            stalls_boundary: l(S_SPLIT + 2),
            stalls_other: l(S_SPLIT + 3),
            stalls_peer: l(S_SPLIT + 4),
            max_stall_run: l(S_MAX_STALL),
            hold_frames: l(S_HOLD),
            local_reads: l(S_LOCAL_READS),
            segs_started: l(S_SEGS),
            charge_write_failures: l(S_CHARGE_FAIL),
            check_matches: l(S_CHECK_OK),
            delay: l(S_DELAY),
            hs_restarts: l(S_HS),
            hs_restart_last: l(S_HS + 1),
            local_scene2: l(S_LOCAL_SCENE2),
            recv_in: l(S_RECV),
            recv_foreign: l(S_RECV + 1),
            recv_bad_tag: l(S_RECV + 2),
            recv_wrong_session: l(S_RECV + 3),
            last_foreign_ip: l(S_RECV + 4),
            last_foreign_port: l(S_RECV + 5),
            recv_learned: l(S_RECV + 6),
            recv_learn_refused: l(S_RECV + 7),
            input_accepted: l(S_INPUT),
            input_prev_seg: l(S_INPUT + 1),
            input_prev_replies: l(S_INPUT + 2),
            input_other_seg: l(S_INPUT + 3),
            input_rejected: l(S_INPUT + 4),
            input_guest_lat: l(S_INPUT + 5),
            input_bad_lat: l(S_INPUT + 6),
            gate: l(S_GATE),
            ready_sent: l(S_GATE + 1),
            ready_received: l(S_GATE + 2),
            ready_dup: l(S_GATE + 3),
            hello_sent: core::array::from_fn(|i| l(S_DIAG + i)),
            peer_cands: core::array::from_fn(|i| l(S_DIAG + link::KIND_SLOTS + i)),
            link_started_ms: l(S_DIAG + 2 * link::KIND_SLOTS),
            hello_sent_learned: l(S_DIAG + 2 * link::KIND_SLOTS + 1),
            diag: crate::net_udp::NetDiag::default(),
            relink: false,
            watcher: l(S_CONN) & CONN_WATCHER != 0,
            vpn: l(S_CONN) & CONN_VPN != 0,
            peer: unpack_peer([l(S_PEER), l(S_PEER + 1)]),
            spectators: None,
        }
    }

    /// 全部のワードを0にする。ゲーム内のメニューから接続し直すときに呼ぶ。確保しない。
    /// `publish`は同期ズレのCHECKと、押下の数より後ろの枠を上書きしない。0にしないと前の接続の値がログに残る。
    pub fn reset(&self) {
        for a in &self.w {
            a.store(0, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    pub(crate) fn fake_desync(&self, local: &Check, remote: &Check) {
        self.put(
            S_DESYNC,
            pack_check(local).into_iter().chain(pack_check(remote)),
        );
    }
}

impl Default for NetStatus {
    fn default() -> Self {
        Self::new()
    }
}

pub static NET_STATUS: NetStatus = NetStatus::new();

impl NetSnapshot {
    /// ネットワークが終わり、この起動ではもう開かないかどうか。計測を終えるかどうかの判定に使う（`observe`の`RunLen::Net`）。
    /// ゲーム内のメニューの実行（`relink`）は開き直せるのでいつもfalse。
    pub fn ended(&self) -> bool {
        self.link_ended() && !self.relink
    }

    /// 今の接続が終わったかどうか。接続に失敗したときと対戦が成立しないまま閉じたときもtrue。
    pub fn link_ended(&self) -> bool {
        self.phase == phase_code(Phase::Ended)
    }

    /// 接続の手順を作り直したときの本ログの1行。`n`は何回目か。理由は最後の1回のもの。
    pub fn restart_line(&self, n: u32) -> String {
        let why = match self.hs_restart_last & 0xF {
            2 => "10 秒のあいだ相手から 1 通も届かなかった",
            3 => "相手から届いたが 10 秒で接続できなかった",
            _ => "理由は分からない",
        };
        let kind = match self.hs_restart_last >> 4 {
            1 => "最初から作り直した",
            2 => "相手の値は引き継ぎ、自分の HELLO を送り直す",
            _ => "形は分からない",
        };
        // セッションを作る前は数が全部0。「0件」と「測っていない」が区別できないので診断を付けない。
        let diag = if self.has_link_box() {
            format!("〔{}〕", self.diag_text())
        } else {
            String::new()
        };
        format!(
            "ネットワーク: 接続の手順を作り直しました（{n} 回目。{why}。{kind}）{}{diag}",
            self.dropped_recv_text()
        )
    }

    pub fn has_link_box(&self) -> bool {
        self.peer_cands.iter().sum::<u32>() > 0
    }

    /// 接続できなかった理由を調べるための文。本ログと試験のまとめに出す。アドレスとポートは個人を特定できるので書かない。
    pub fn diag_text(&self) -> String {
        // VPNで開いた実行では、外側の候補はどれもVPNの中のアドレスになる。
        let outside = if self.vpn { "VPN" } else { "外側" };
        let kinds = |n: &[u32; link::KIND_SLOTS]| {
            format!(
                "同じ PC の中 {} / 家の中 {} / {outside} {} / IPv6 {}",
                n[0], n[1], n[2], n[3]
            )
        };
        let d = &self.diag;
        let own = if d.own_cands.iter().sum::<u32>() == 0 {
            "記録なし".to_string()
        } else {
            kinds(&d.own_cands)
        };
        let age = match (d.stun_at_ms, self.has_link_box()) {
            (Some(t), true) => self.link_started_ms.checked_sub(t).map_or_else(
                || "（時刻が前後している）".to_string(),
                |ms| format!("{:.1} 秒", f64::from(ms) / 1000.0),
            ),
            (Some(_), false) => "まだ始めていない".to_string(),
            (None, _) => "外側のアドレスを得ていない".to_string(),
        };
        format!(
            "診断: 自分の候補 [{own}] / 相手の候補 [{}] / 送った HELLO [{}]（送りの誤り [{}]） / 学んだ候補 {} 個（コードに無い送り元からタグの合う手順の 1 通が届いた。上限で断った {}・学んだアドレスへ送った HELLO {}） / {} / コードの外側のアドレスを得てから接続の手順を始めるまで: {age} / {} / {} / {}",
            kinds(&self.peer_cands),
            kinds(&self.hello_sent),
            kinds(&d.send_errors),
            self.recv_learned,
            self.recv_learn_refused,
            self.hello_sent_learned,
            d.port_text(),
            d.keep_text(),
            d.second.text(),
            d.upnp.text()
        )
    }

    pub fn last_foreign_text(&self) -> Option<String> {
        from_text(self.last_foreign_ip, self.last_foreign_port)
    }

    /// 受信で捨てた数の文。「1通も来ない」と「来たが捨てた」を見分けるため0でも出す。
    fn dropped_recv_text(&self) -> String {
        let last = self
            .last_foreign_text()
            .map_or(String::new(), |a| format!("、最後は {a}"));
        format!(
            "（受信ソケットに届いた {} 通。捨てた受信: 候補に無い送り元 {} 通{last} / タグの誤り {} 通 / 別のセッション {} 通）",
            self.recv_in, self.recv_foreign, self.recv_bad_tag, self.recv_wrong_session
        )
    }

    /// INPUTの受信の数の文。0でも出す。
    pub fn input_text(&self) -> String {
        format!(
            "INPUT の受信ソケット: 受理 {} / 前の seg {}（保存した入力を再送した {}） / 別の seg で捨てた {} / ほかの理由で捨てた {}（うち lat の取り決め違い BadLat {} ・ホストが切替つきを受けた GuestLat {}）",
            self.input_accepted,
            self.input_prev_seg,
            self.input_prev_replies,
            self.input_other_seg,
            self.input_rejected,
            self.input_bad_lat,
            self.input_guest_lat
        )
    }

    pub fn text(&self) -> String {
        const PHASES: [&str; 6] = [
            "接続前",
            "選択",
            "止める地点",
            "読み込み",
            "lockstep",
            "終えた",
        ];
        const ENDS: [&str; 13] = [
            "未終了",
            "接続不能",
            "相手の BYE を受信",
            "相手の沈黙",
            "CHECK のズレ",
            "自分から終了",
            "相手の SELECT が範囲外",
            "押下の持ち越し超過（画面が不一致）",
            "対戦不成立のまま時間切れ",
            "相手が対戦成立の手順に未対応（READY が来ないまま選択・マッチの通信が到達。相手が古いバージョンか offer / answer）",
            "対戦不成立のまま相手が終了（相手からの BYE・取消）",
            "相手の HiganRTool のバージョン不一致",
            "相手の HiganRTool のバージョン（ビルド）不一致",
        ];
        let phase = PHASES.get(self.phase as usize).copied().unwrap_or("?");
        let end = if self.end == END_OTHER_VERSION {
            other_version_text(PROTO_VER, u8::try_from(self.end_detail).unwrap_or(u8::MAX))
        } else if self.end == END_OTHER_BUILD {
            higanr_core::net_menu::other_build_text(
                higanr_core::update::wire_build(),
                self.end_detail,
            )
        } else {
            ENDS.get(self.end as usize)
                .copied()
                .unwrap_or("?")
                .to_string()
        };
        format!(
            "段階 {phase} / 終わり {end}（{}） / tick {} / 使ったフレーム {} / 0 を feed {} / stall {}（最長の連続 {}） / 止める地点で待った {} / ローカル入力を読んだ {} / 始まったマッチ {} / チャージ型を書けなかった {} / CHECK の一致 {} / delay {} / 接続の手順を作り直した {} 回 / ネットワークの選択なしで場面 2 へ移った {} / {}{}",
            self.end_detail,
            self.ticks,
            self.played,
            self.zero,
            self.stalls,
            self.max_stall_run,
            self.hold_frames,
            self.local_reads,
            self.segs_started,
            self.charge_write_failures,
            self.check_matches,
            self.delay,
            self.hs_restarts,
            self.local_scene2,
            self.dropped_recv_text(),
            self.desync_line()
                .map_or(String::new(), |l| format!(" / {l}"))
        ) + &self
            .stop_line()
            .map_or(String::new(), |l| format!(" / {l}"))
            + &self
                .gate_line()
                .map_or(String::new(), |l| format!(" / {l}"))
            + &format!(" / {}", self.input_text())
    }

    pub fn gate_line(&self) -> Option<String> {
        if self.gate & GATE_ON == 0 {
            return None;
        }
        let yes = |bit: u32| {
            if self.gate & bit != 0 {
                "選んだ"
            } else {
                "まだ"
            }
        };
        Some(format!(
            "対戦の成立: 自分 {} / 相手 {}{} / READY 送った {} 通・受けた {} 通（うち重複 {} 通）",
            yes(GATE_LOCAL),
            yes(GATE_PEER),
            if self.gate & GATE_EXPIRED != 0 {
                " / 成立しないまま時間切れ"
            } else if self.gate & GATE_NO_GATE != 0 {
                " / 相手にゲートが無いので閉じた"
            } else {
                ""
            },
            self.ready_sent,
            self.ready_received,
            self.ready_dup
        ))
    }

    /// 同期ズレでマッチを止めたときの文。止めていなければ`None`。
    pub fn stop_line(&self) -> Option<String> {
        if self.stop & STOP_HELD == 0 {
            return None;
        }
        let by = if self.stop & STOP_BY_PEER != 0 {
            "相手の BYE(同期ズレ) を受けた"
        } else {
            "自分が CHECK のズレを見つけた"
        };
        let at = self.desync.map_or(String::new(), |(l, _)| {
            format!("seg {} frame {}。", l.seg, l.frame)
        });
        Some(format!(
            "マッチを止めました（{by}。{at}方式 {}。止めるまでに使ったフレーム {}。止めた間の描画だけのフレーム {}。{}）",
            if self.rollback {
                "rollback"
            } else {
                "delay 方式"
            },
            self.stop_played,
            self.stop_ticks,
            if self.stop & STOP_RELEASED != 0 {
                "Esc で戻った"
            } else {
                "まだ止めている"
            }
        ))
    }

    /// 同期ズレが見つかったときの両者のCHECKの文。ズレていなければ`None`。
    pub fn desync_line(&self) -> Option<String> {
        self.desync
            .map(|(l, r)| format!("CHECK のズレ: {}", desync_text(&l, &r)))
    }
}

/// `_net_frames.csv`のヘッダ。`delay`までの5列はpeer_simの記録と同じ並び。
/// 後ろの3列はDLLだけが書く時間（µs）。`margin_us`は分からなければ空。意味は`FrameTiming`。
pub use higanr_core::replay_compare::NET_FRAMES_HEADER;

pub fn csv_row(f: &NetFrame) -> String {
    let (r, t) = (&f.rec, &f.timing);
    format!(
        "{},{},{:04X},{:04X},{},{},{},{}",
        r.seg,
        r.frame,
        r.p1,
        r.p2,
        t.delay,
        t.margin_us.map_or(String::new(), |m| m.to_string()),
        t.wait_us,
        t.head_wait_us
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameChecker {
    pub records: u64,
    /// 前の件から続いていなかった数。続きは、同じマッチの次のフレームか、次のマッチのフレーム0。
    pub breaks: u64,
    last: Option<(u16, u32)>,
}

impl FrameChecker {
    pub fn check(&mut self, r: &FrameRec) {
        self.records += 1;
        let ok = match self.last {
            None => r.frame == 0,
            Some((s, f)) => {
                (r.seg == s && r.frame == f.wrapping_add(1))
                    || (r.seg == s.wrapping_add(1) && r.frame == 0)
            }
        };
        if !ok {
            self.breaks += 1;
        }
        self.last = Some((r.seg, r.frame));
    }

    pub fn write_summary(&self, out: &mut dyn Write, lost: u64) {
        let _ = writeln!(
            out,
            "ネットワークのフレーム: 読んだ {} 件 / 並びが続かなかった {} 件 / 読み落とし {} 件",
            self.records, self.breaks, lost
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(seg: u16, frame: u32, p1: u16, p2: u16) -> FrameRec {
        FrameRec { seg, frame, p1, p2 }
    }

    fn tm(delay: u8, margin_us: Option<u32>, wait_us: u32) -> FrameTiming {
        tmh(delay, margin_us, wait_us, 0)
    }

    fn tmh(delay: u8, margin_us: Option<u32>, wait_us: u32, head_wait_us: u32) -> FrameTiming {
        FrameTiming {
            delay,
            margin_us,
            wait_us,
            head_wait_us,
        }
    }

    fn nf(r: FrameRec, t: FrameTiming) -> NetFrame {
        NetFrame { rec: r, timing: t }
    }

    #[test]
    fn ring_round_trip_and_overrun() {
        let ring = NetFrameRing::new();
        let (mut next, mut lost, mut out) = (0u32, 0u64, Vec::new());
        ring.drain(&mut next, &mut lost, &mut out);
        assert!(out.is_empty());
        let t1 = tmh(9, Some(0), 0xFFFF_FFFF, 0x1234);
        let t2 = tmh(0, None, 7, 0xFFFF_FFFF);
        ring.push(&rec(0xABCD, 0x1234_5678, 0xFFFF, 0x8001), &t1);
        ring.push(&rec(1, 2, 3, 4), &t2);
        ring.drain(&mut next, &mut lost, &mut out);
        assert_eq!(
            out,
            vec![
                nf(rec(0xABCD, 0x1234_5678, 0xFFFF, 0x8001), t1),
                nf(rec(1, 2, 3, 4), t2)
            ]
        );
        assert_eq!(ring.read(next), FrameRead::NotYet);
        out.clear();
        for i in 0..NET_RING_LEN + 5 {
            ring.push(&rec(0, i, 0, 0), &tm(2, Some(i), 0));
        }
        ring.drain(&mut next, &mut lost, &mut out);
        assert_eq!(lost, 5);
        assert_eq!(out.len(), NET_RING_LEN as usize);
        assert_eq!(out[0].rec.frame, 5);
        assert_eq!(out[0].timing.margin_us, Some(5));
        assert_eq!(ring.read(0), FrameRead::Overwritten);
    }

    #[test]
    fn checker_counts_breaks() {
        let mut c = FrameChecker::default();
        for r in [
            rec(0, 0, 0, 0),
            rec(0, 1, 0, 0),
            rec(1, 0, 0, 0),
            rec(1, 1, 0, 0),
            rec(1, 3, 0, 0),
            rec(1, 3, 0, 0),
            rec(3, 0, 0, 0),
        ] {
            c.check(&r);
        }
        assert_eq!((c.records, c.breaks), (7, 3));
        let mut c = FrameChecker::default();
        c.check(&rec(0, 1, 0, 0));
        assert_eq!(c.breaks, 1, "最初の件が frame 0 でない");
    }

    #[test]
    fn restarts_are_published_and_worded() {
        use crate::netplay::fake::{FRAME_US, FakeGame, FakeNet};
        use crate::netplay::{Config, NetPlay};
        use higanr_core::handshake::{self, Name};
        use higanr_core::link;
        use higanr_core::wire::Seat;
        use std::net::SocketAddr;

        assert_eq!(restart_code(None), 0);
        let a = SocketAddr::from(([127, 0, 0, 1], 1));
        let b = SocketAddr::from(([127, 0, 0, 1], 2));
        use crate::netplay::Net;
        let (mut na, mut nb, clock) = FakeNet::pair(a, b, 1_000);
        let lc = link::Config {
            handshake: handshake::Config {
                session_id: 3,
                role_nonce: 9,
                latency: 2,
                name: Name::new("x"),
                host_seat: Seat::P1,
            },
            secret: peer_sim::cli::DEFAULT_SECRET,
            peers: higanr_core::candidate::Candidates::from_addrs(&[b]).unwrap(),
            key_seed: higanr_core::seal::KeySeed([0x4B; 32]),
        };
        let mut np = NetPlay::new(lc, Config::default(), &mut na);
        let mut g = FakeGame::new(1, 10, 1, 1);
        let t0 = clock.get();
        let mut buf = [0u8; higanr_core::wire::MAX_DATAGRAM];
        while clock.get() < t0 + 25_000_000 {
            g.do_frame(&mut np, &mut na);
            clock.set(clock.get() + FRAME_US);
            while nb.recv(&mut buf).is_some() {}
        }
        let st = NetStatus::new();
        st.publish(&np, false);
        let s = st.snapshot();
        assert_eq!(s.hs_restarts, 2, "{}", s.text());
        // 診断が付くのはセッションを作った後だけ。
        assert_eq!(
            s.restart_line(2),
            format!(
                "ネットワーク: 接続の手順を作り直しました（2 回目。10 秒のあいだ相手から 1 通も届かなかった。最初から作り直した）（受信ソケットに届いた 0 通。捨てた受信: 候補に無い送り元 0 通 / タグの誤り 0 通 / 別のセッション 0 通）〔{}〕",
                s.diag_text()
            )
        );
        assert!(
            s.diag_text().contains(&format!(
                "送った HELLO [同じ PC の中 {} / 家の中 0 / 外側 0 / IPv6 0]",
                na.sent
            )),
            "{}",
            s.diag_text()
        );
        assert!(
            !s.ended(),
            "作り直している間にネットワークを終えた: {}",
            s.text()
        );
        assert!(
            s.text().contains("接続の手順を作り直した 2 回"),
            "{}",
            s.text()
        );
        let s = NetSnapshot {
            hs_restart_last: restart_code(Some((FailReason::NoHandshake, Restart::Resume))),
            ..s
        };
        assert!(
            s.restart_line(4)
                .contains("相手から届いたが 10 秒で接続できなかった。相手の値は引き継ぎ"),
            "{}",
            s.restart_line(4)
        );
        assert!(
            NetSnapshot {
                phase: phase_code(Phase::Ended),
                ..s
            }
            .ended()
        );
    }

    #[test]
    fn input_words_are_read_back_in_order() {
        let st = NetStatus::new();
        for i in 0..INPUT_WORDS {
            st.w[S_INPUT + i].store(100 + i as u32, Ordering::Relaxed);
        }
        let snap = st.snapshot();
        assert_eq!(
            snap.input_text(),
            "INPUT の受信ソケット: 受理 100 / 前の seg 101（保存した入力を再送した 102） / 別の seg で捨てた 103 / ほかの理由で捨てた 104（うち lat の取り決め違い BadLat 106 ・ホストが切替つきを受けた GuestLat 105）"
        );
        assert!(snap.text().contains(&snap.input_text()));
    }

    #[test]
    fn learned_candidates_are_published_and_worded() {
        use crate::netplay::fake::{FRAME_US, FakeGame, FakeNet};
        use crate::netplay::{Config, Net, NetPlay};
        use higanr_core::auth::AuthKey;
        use higanr_core::handshake::{self, Name};
        use higanr_core::link;
        use higanr_core::wire::{self, Message, NAME_MAX, PROTO_VER, Seat};

        let a = SocketAddr::from(([127, 0, 0, 1], 1));
        let b = SocketAddr::from(([127, 0, 0, 1], 2));
        // 文書用の予約アドレス（RFC 5737）。
        let c1 = SocketAddr::from(([192, 0, 2, 7], 4567));
        let c2 = SocketAddr::from(([198, 51, 100, 9], 40_000));
        let secret = peer_sim::cli::DEFAULT_SECRET;
        let lc = |peers: &[SocketAddr]| link::Config {
            handshake: handshake::Config {
                session_id: 3,
                role_nonce: 9,
                latency: 2,
                name: Name::new("x"),
                host_seat: Seat::P1,
            },
            secret,
            peers: higanr_core::candidate::Candidates::from_addrs(peers).unwrap(),
            key_seed: higanr_core::seal::KeySeed([0x4B; 32]),
        };
        let enc = |m: &Message| {
            let mut buf = [0u8; wire::MAX_DATAGRAM];
            let n = wire::encode(&AuthKey::derive(&secret, 3), 3, m, &mut buf);
            buf[..n].to_vec()
        };
        let hello = Message::Hello(wire::Hello {
            proto_ver: PROTO_VER,
            latency: 2,
            name_len: 0,
            mode: wire::Mode::Delay,
            can_rollback: false,
            listable: false,
            role_nonce: 77,
            name: [0; NAME_MAX],
            seat_wish: wire::SeatWish::P1,
            arrival: wire::Arrival::Unknown,
            build: higanr_core::update::wire_build(),
            public: higanr_core::seal::Ephemeral::from_seed(&higanr_core::seal::KeySeed(
                [0x77; 32],
            ))
            .public(),
            host_pick: false,
            nat: higanr_core::nat::NatMark::UNKNOWN,
            rollback_delay: 0,
        });
        // 候補にない送信元は、自分のHELLOに正しく返答（自分の公開鍵が入ったHELLO_ACK）した時点で学んだ候補になる。
        // 返答するnonce（78）をHELLOの相手（77）と変えるのは、接続を成立させずに学んだ候補へHELLOを送り続けさせるため。
        // 相手のHELLOもコードにないc1から届ける。コードの候補から届くと学んだ候補が経路に選ばれない。
        let ack = Message::HelloAck {
            echo_nonce: 9,
            role_nonce: 78,
            public: higanr_core::seal::Ephemeral::from_seed(&higanr_core::seal::KeySeed(
                [0x78; 32],
            ))
            .public(),
            echo_public: higanr_core::seal::Ephemeral::from_seed(&higanr_core::seal::KeySeed(
                [0x4B; 32],
            ))
            .public(),
        };
        let snap_after = |inject: &[(SocketAddr, Vec<u8>)]| {
            let (mut na, mut nb, clock) = FakeNet::pair(a, b, 1_000);
            let mut np = NetPlay::new(lc(&[b]), Config::default(), &mut na);
            let mut g = FakeGame::new(1, 10, 1, 1);
            for (from, bytes) in inject {
                na.inject_from(*from, bytes);
            }
            let t0 = clock.get();
            let mut rbuf = [0u8; wire::MAX_DATAGRAM];
            while clock.get() < t0 + 1_000_000 {
                g.do_frame(&mut np, &mut na);
                clock.set(clock.get() + FRAME_US);
                while nb.recv(&mut rbuf).is_some() {}
            }
            let st = NetStatus::new();
            st.publish(&np, false);
            (
                st.snapshot(),
                np.recv_counts(),
                np.link_hello_sent_learned(),
            )
        };

        let (s, rc, sent_learned) =
            snap_after(&[(c1, enc(&hello)), (c1, enc(&ack)), (c2, enc(&ack))]);
        assert_eq!((rc.learned, rc.learn_refused), (2, 0), "{rc:?}");
        assert_eq!(
            (s.recv_learned, s.recv_learn_refused),
            (2, 0),
            "{}",
            s.text()
        );
        assert!(sent_learned > 0, "学んだアドレスへ HELLO を送っていない");
        assert_eq!(s.hello_sent_learned, sent_learned);
        assert!(s.path_learned, "採った経路が学んだ候補の印が載っていない");
        let t = s.diag_text();
        assert!(
            t.contains(&format!(
                "学んだ候補 2 個（コードに無い送り元からタグの合う手順の 1 通が届いた。上限で断った 0・学んだアドレスへ送った HELLO {sent_learned}）"
            )),
            "{t}"
        );
        assert!(!t.contains("192.0.2") && !t.contains("198.51.100"), "{t}");

        let (s0, rc0, sent0) = snap_after(&[]);
        assert_eq!((rc0.learned, sent0), (0, 0));
        assert_eq!(
            (
                s0.recv_learned,
                s0.recv_learn_refused,
                s0.hello_sent_learned
            ),
            (0, 0, 0)
        );
        assert!(!s0.path_learned);
    }

    #[test]
    fn restart_line_shows_foreign_and_bad_tag_counts() {
        use crate::netplay::fake::{FRAME_US, FakeGame, FakeNet};
        use crate::netplay::{Config, Net, NetPlay};
        use higanr_core::auth::AuthKey;
        use higanr_core::handshake::{self, Name};
        use higanr_core::link;
        use higanr_core::wire::{self, Message, Seat};

        let a = SocketAddr::from(([127, 0, 0, 1], 1));
        let b = SocketAddr::from(([127, 0, 0, 1], 2));
        // 文書用の予約アドレス（RFC 5737）。
        let c1 = SocketAddr::from(([192, 0, 2, 7], 4567));
        let c2 = SocketAddr::from(([198, 51, 100, 9], 40_000));
        let (mut na, mut nb, clock) = FakeNet::pair(a, b, 1_000);
        let secret = peer_sim::cli::DEFAULT_SECRET;
        let lc = link::Config {
            handshake: handshake::Config {
                session_id: 3,
                role_nonce: 9,
                latency: 2,
                name: Name::new("x"),
                host_seat: Seat::P1,
            },
            secret,
            peers: higanr_core::candidate::Candidates::from_addrs(&[b]).unwrap(),
            key_seed: higanr_core::seal::KeySeed([0x4B; 32]),
        };
        let mut np = NetPlay::new(lc, Config::default(), &mut na);
        let mut g = FakeGame::new(1, 10, 1, 1);
        // 鍵もセッションも合っていて、送信元だけが候補にないPING。
        // HELLO・HELLO_ACK・AGREEでは送信元が学んだ候補になって捨てられないのでPINGにする。暗号化の鍵は何でもよい。
        let hello = Message::Ping { send_time: 5 };
        let mut buf = [0u8; wire::MAX_DATAGRAM];
        let dir = higanr_core::seal::DirKeys::from_raw([0x4B; 32], [0x4B; 32]);
        let n = wire::seal(
            &dir.sealer(higanr_core::seal::Sender::Link),
            &higanr_core::seal::Seq::new(),
            3,
            &hello,
            &mut buf,
        )
        .expect("封じられる");
        let good = buf[..n].to_vec();
        na.inject_from(c1, &good);
        na.inject_from(c1, &good);
        na.inject_from(c2, &good);
        // 候補からのタグの誤り。HELLO_ACKを1ビット変えて作る。暗号化したパケットは鍵交換の前に届くとタグの誤りではなく「鍵の前」に数えられる。
        let ack = Message::HelloAck {
            echo_nonce: 9,
            role_nonce: 4,
            public: [0x42; 32],
            echo_public: [0x43; 32],
        };
        let n = wire::encode(&AuthKey::derive(&secret, 3), 3, &ack, &mut buf);
        let mut bad = buf[..n].to_vec();
        *bad.last_mut().unwrap() ^= 1;
        na.inject_from(b, &bad);
        let t0 = clock.get();
        let mut rbuf = [0u8; wire::MAX_DATAGRAM];
        while clock.get() < t0 + 12_000_000 {
            g.do_frame(&mut np, &mut na);
            clock.set(clock.get() + FRAME_US);
            while nb.recv(&mut rbuf).is_some() {}
        }
        let st = NetStatus::new();
        st.publish(&np, false);
        let s = st.snapshot();
        assert_eq!(s.hs_restarts, 1, "{}", s.text());
        let line = s.restart_line(1);
        assert!(
            line.contains("10 秒のあいだ相手から 1 通も届かなかった"),
            "{line}"
        );
        assert!(
            line.contains(
                "受信ソケットに届いた 4 通。捨てた受信: 候補に無い送り元 3 通、最後は 198.51.100.9:40000 / タグの誤り 1 通"
            ),
            "{line}"
        );
        assert_eq!(s.last_foreign_text().as_deref(), Some("198.51.100.9:40000"));
        assert!(na.sent > 100, "HELLO をほとんど送っていない: {}", na.sent);
        assert_eq!(s.hello_sent, [na.sent, 0, 0, 0], "{}", s.diag_text());
        assert_eq!(s.peer_cands, [1, 0, 0, 0]);
        assert_eq!(
            s.link_started_ms, 1_000,
            "セッションを作った時刻（仮の時計の ms）"
        );
        assert!(
            line.contains(&format!(
                "〔診断: 自分の候補 [記録なし] / 相手の候補 [同じ PC の中 1 / 家の中 0 / 外側 0 / IPv6 0] / 送った HELLO [同じ PC の中 {} / 家の中 0 / 外側 0 / IPv6 0]（送りの誤り [同じ PC の中 0 / 家の中 0 / 外側 0 / IPv6 0]）",
                na.sent
            )),
            "{line}"
        );
        assert!(
            !NetSnapshot::default().restart_line(1).contains("診断"),
            "{}",
            NetSnapshot::default().restart_line(1)
        );
    }

    #[test]
    fn the_diag_text_reads_each_field_in_its_own_place_and_never_writes_an_address() {
        use crate::net_udp::{KeepDiag, NetDiag};
        let s = NetSnapshot {
            hello_sent: [1, 22, 333, 4444],
            peer_cands: [5, 6, 7, 8],
            recv_learned: 2,
            recv_learn_refused: 5,
            hello_sent_learned: 66,
            link_started_ms: 175_300,
            diag: NetDiag {
                own_cands: [0, 1, 2, 3],
                send_errors: [9, 8, 7, 6],
                port_kept: Some(false),
                stun_at_ms: Some(1_000),
                keep: KeepDiag {
                    installed: true,
                    running: false,
                    counts: higanr_core::stun::KeepCounts {
                        sent: 11,
                        answered: 10,
                        ignored: 2,
                        changed_port: 3,
                        changed_addr: 1,
                        differs_from_code: true,
                    },
                    send_errors: 4,
                },
                second: crate::net_udp::SecondStun::Compared(higanr_core::stun::Mapping::PortOnly),
                upnp: crate::upnp::Stats::default(),
            },
            ..NetSnapshot::default()
        };
        assert_eq!(
            s.diag_text(),
            "診断: 自分の候補 [同じ PC の中 0 / 家の中 1 / 外側 2 / IPv6 3] / 相手の候補 [同じ PC の中 5 / 家の中 6 / 外側 7 / IPv6 8] / 送った HELLO [同じ PC の中 1 / 家の中 22 / 外側 333 / IPv6 4444]（送りの誤り [同じ PC の中 9 / 家の中 8 / 外側 7 / IPv6 6]） / 学んだ候補 2 個（コードに無い送り元からタグの合う手順の 1 通が届いた。上限で断った 5・学んだアドレスへ送った HELLO 66） / 外側のポートは受信ソケットのポートと違う（ルーターが付け替えている） / コードの外側のアドレスを得てから接続の手順を始めるまで: 174.3 秒 / STUN の聞き直し: 休止中（観戦の配信中は再開） / 送った 11 回（送れなかった 4） / 答え 10 回（答えにならなかったもの 2） / 外側のアドレスが変わった 4 回（ポートだけ 3 / アドレスも 1）/ いまの外側のアドレスは、コードに載せたものと違う / 2 か所目の STUN: 外側のポートだけ 1 か所目と違う（宛先ごとに外側のポートを変える型。STUN で見えたアドレスは相手には使えない見込み） / UPnP: 使っていない（ini の upnp = off・scope が internet でない・受信ソケットが家の中のアドレスでないのどれか）"
        );
        let none = NetSnapshot {
            peer_cands: [1, 0, 0, 0],
            ..NetSnapshot::default()
        };
        let t = none.diag_text();
        assert!(
            t.contains("外側のポートは不明（STUN の答えが無い）")
                && t.contains("外側のアドレスを得ていない")
                && t.contains("STUN の聞き直し: していない")
                && t.contains("2 か所目の STUN: 聞いていない"),
            "{t}"
        );
        let same = NetSnapshot {
            diag: NetDiag {
                port_kept: Some(true),
                keep: KeepDiag {
                    installed: true,
                    running: true,
                    ..KeepDiag::default()
                },
                ..NetDiag::default()
            },
            ..none
        };
        let t = same.diag_text();
        assert!(
            t.contains("外側のポートは受信ソケットのポートと同じ")
                && t.contains("STUN の聞き直し: 実行中")
                && t.contains("答えがまだ無い"),
            "{t}"
        );
        assert!(
            !s.diag_text()
                .split(|c: char| !(c.is_ascii_digit() || c == '.'))
                .any(|w| w.matches('.').count() >= 3),
            "{}",
            s.diag_text()
        );
    }

    #[test]
    fn a_hello_of_another_version_ends_the_net_with_both_versions() {
        use crate::netplay::fake::{FRAME_US, FakeGame, FakeNet};
        use crate::netplay::{Config, Net, NetPlay};
        use higanr_core::auth::AuthKey;
        use higanr_core::handshake::{self, Name};
        use higanr_core::link;
        use higanr_core::net_menu::Conn;
        use higanr_core::wire::{self, Message, NAME_MAX, Seat};

        for ver in [0u8, PROTO_VER] {
            let a = SocketAddr::from(([127, 0, 0, 1], 1));
            let b = SocketAddr::from(([127, 0, 0, 1], 2));
            let (mut na, mut nb, clock) = FakeNet::pair(a, b, 1_000);
            let secret = peer_sim::cli::DEFAULT_SECRET;
            let lc = link::Config {
                handshake: handshake::Config {
                    session_id: 3,
                    role_nonce: 9,
                    latency: 2,
                    name: Name::new("x"),
                    host_seat: Seat::P1,
                },
                secret,
                peers: higanr_core::candidate::Candidates::from_addrs(&[b]).unwrap(),
                key_seed: higanr_core::seal::KeySeed([0x4B; 32]),
            };
            let mut np = NetPlay::new(lc, Config::default(), &mut na);
            let mut g = FakeGame::new(1, 10, 1, 1);
            let hello = Message::Hello(wire::Hello {
                proto_ver: PROTO_VER,
                latency: 2,
                name_len: 0,
                mode: wire::Mode::Delay,
                can_rollback: false,
                listable: false,
                role_nonce: 77,
                name: [0; NAME_MAX],
                seat_wish: wire::SeatWish::P1,
                arrival: wire::Arrival::Unknown,
                build: higanr_core::update::wire_build(),
                public: higanr_core::seal::Ephemeral::from_seed(&higanr_core::seal::KeySeed(
                    [0x77; 32],
                ))
                .public(),
                host_pick: false,
                nat: higanr_core::nat::NatMark::UNKNOWN,
                rollback_delay: 0,
            });
            let key = AuthKey::derive(&secret, 3);
            let mut buf = [0u8; wire::MAX_DATAGRAM];
            let n = wire::encode(&key, 3, &hello, &mut buf);
            let mut pkt = buf[..n - wire::TAG_LEN].to_vec();
            pkt[4] = ver;
            pkt[wire::HEADER_LEN] = ver;
            let tag = key.tag(&pkt);
            pkt.extend_from_slice(&tag);
            na.inject_from(b, &pkt);
            let t0 = clock.get();
            let mut rbuf = [0u8; wire::MAX_DATAGRAM];
            while clock.get() < t0 + 1_000_000 {
                g.do_frame(&mut np, &mut na);
                clock.set(clock.get() + FRAME_US);
                while nb.recv(&mut rbuf).is_some() {}
            }
            let st = NetStatus::new();
            st.publish(&np, false);
            let s = st.snapshot();
            if ver == PROTO_VER {
                assert_eq!(
                    np.end(),
                    None,
                    "今のバージョンの HELLO で終わった: {}",
                    s.text()
                );
                continue;
            }
            assert_eq!(
                np.end(),
                Some(End::HandshakeFailed(FailReason::OtherVersion { theirs: 0 })),
                "{}",
                s.text()
            );
            assert_eq!((s.end, s.end_detail), (END_OTHER_VERSION, 0));
            let want = format!(
                "終わり 相手とHiganRToolのバージョンが違います（自分 {PROTO_VER}・相手 0）。相手と同じzipのHiganRToolを使ってください。"
            );
            assert!(s.text().contains(&want), "{}", s.text());
            assert_eq!(s.hs_restarts, 0, "バージョン違いを作り直した");
            assert_eq!(np.ui_conn(0).0, Conn::OtherVersion { theirs: 0 });
        }
    }

    #[test]
    fn foreign_source_packing() {
        let v4 = SocketAddr::from(([203, 0, 113, 5], 65_535));
        let [ip, port] = pack_from(Some(v4));
        assert_eq!(from_text(ip, port).as_deref(), Some("203.0.113.5:65535"));
        let v6 = SocketAddr::from(([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1], 9));
        let [ip, port] = pack_from(Some(v6));
        assert_eq!(from_text(ip, port).as_deref(), Some("IPv6"));
        let [ip, port] = pack_from(None);
        assert_eq!(from_text(ip, port), None);
        // ポートが0でも「値がある」と分かる。
        let z = SocketAddr::from(([0, 0, 0, 0], 0));
        let [ip, port] = pack_from(Some(z));
        assert_eq!(from_text(ip, port).as_deref(), Some("0.0.0.0:0"));
        assert!(
            !NetSnapshot::default().restart_line(1).contains("最後は"),
            "{}",
            NetSnapshot::default().restart_line(1)
        );
    }

    #[test]
    fn check_words_round_trip_and_the_unconnected_status_is_empty() {
        let hi = Check {
            seg: u16::MAX,
            frame: u32::MAX,
            rng_state: u16::MAX,
            rng_count: u32::MAX,
            life_1p: u8::MAX,
            life_2p: u8::MAX,
        };
        let zero = Check {
            seg: 0,
            frame: 0,
            rng_state: 0,
            rng_count: 0,
            life_1p: 0,
            life_2p: 0,
        };
        let mix = Check {
            seg: 0x1234,
            frame: 7,
            rng_state: 0xABCD,
            rng_count: 99,
            life_1p: 3,
            life_2p: 200,
        };
        for c in [hi, zero, mix] {
            assert_eq!(unpack_check(pack_check(&c)), Some(c), "{c:?}");
        }
        assert_eq!(
            unpack_check([0; 4]),
            None,
            "印の無いワードを CHECK と読んだ"
        );
        assert_ne!(pack_check(&mix), pack_check(&zero));
        let s = NetStatus::new().snapshot();
        assert!(!s.connected && s.path_kind == 0 && s.rtt_ms.is_none() && s.desync.is_none());
        assert_eq!(s.agreed_mismatch, None);
        assert!(s.desync_line().is_none());
        assert!(!s.text().contains("CHECK のズレ:"), "{}", s.text());
        let s = NetSnapshot {
            desync: Some((mix, hi)),
            ..NetSnapshot::default()
        };
        assert!(
            s.text().contains("CHECK のズレ: 自分の CHECK: seg 4660 frame 7 乱数の状態 0xABCD 抽選回数 99 1P ライフ 3 2P ライフ 200 / 相手の CHECK: seg 65535 frame 4294967295"),
            "{}",
            s.text()
        );
    }

    #[test]
    fn the_logged_steps_read_back_with_their_kind_and_who_pressed() {
        use crate::netplay::StepRec;
        use higanr_core::wire::{Step, StepKind};
        let mut log = StepLog::new();
        for (step, screen, value, kind, own) in [
            (258, 7, 3, StepKind::Decide, true),
            (259, 8, 200, StepKind::Cancel, false),
        ] {
            log.push(StepRec {
                step: Step {
                    step,
                    screen,
                    value,
                    kind,
                },
                own,
            });
        }
        let s = NetStatus::new();
        s.store_steps(&log);
        let t = s.menu_text();
        assert!(
            t.contains("（2 個のうち最後の 2 個。step 画面 種類 value 誰）:\n  258 7 決定 3 自分\n  259 8 取消 200 相手"),
            "{t}"
        );
    }

    #[test]
    fn end_codes_and_csv() {
        use crate::netplay::BadValue;
        use higanr_core::wire::ByeReason;
        assert_eq!(end_code(None), (0, 0));
        assert_eq!(end_code(Some(End::Dead)), (3, 0));
        assert_eq!(end_code(Some(End::PeerBye(ByeReason::Cancelled))), (2, 4));
        assert_eq!(
            end_code(Some(End::BadSelect(BadValue {
                field: "キャラ",
                value: 16
            }))),
            (6, 16)
        );
        let s = NetSnapshot {
            end: 6,
            end_detail: 16,
            ..Default::default()
        };
        assert!(
            s.text().contains("相手の SELECT が範囲外（16）"),
            "{}",
            s.text()
        );
        assert_eq!(end_code(Some(End::Unmatched(NoMatch::TimedOut))), (8, 0));
        assert_eq!(
            end_code(Some(End::Unmatched(NoMatch::PeerHasNoGate))),
            (9, 0)
        );
        assert_eq!(end_code(Some(End::Unmatched(NoMatch::PeerLeft))), (10, 4));
        // バージョン違いは別の種類（11）で、値は相手のバージョン。
        assert_eq!(
            end_code(Some(End::HandshakeFailed(FailReason::SameNonce))),
            (1, 0)
        );
        assert_eq!(
            end_code(Some(End::HandshakeFailed(FailReason::NothingReceived))),
            (1, 1)
        );
        assert_eq!(
            end_code(Some(End::HandshakeFailed(FailReason::NoHandshake))),
            (1, 2)
        );
        assert_eq!(
            end_code(Some(End::HandshakeFailed(FailReason::OtherVersion {
                theirs: 7
            }))),
            (END_OTHER_VERSION, 7)
        );
        assert_eq!(watch_end_code(Some(WatchEnd::GaveUp)), (1, 1));
        for (end, want) in [
            (8, "対戦不成立のまま時間切れ"),
            (9, "相手が対戦成立の手順に未対応"),
            (10, "対戦不成立のまま相手が終了"),
        ] {
            let s = NetSnapshot {
                end,
                ..Default::default()
            };
            assert!(s.text().contains(want), "{end}: {}", s.text());
        }
    }

    #[test]
    fn the_gate_line_shows_who_chose_and_ready_counts() {
        assert_eq!(NetSnapshot::default().gate_line(), None);
        assert!(!NetSnapshot::default().text().contains("対戦の成立"));
        let s = NetSnapshot {
            gate: GATE_ON | GATE_LOCAL,
            ready_sent: 7,
            ready_received: 0,
            ready_dup: 0,
            ..Default::default()
        };
        assert_eq!(
            s.gate_line().as_deref(),
            Some(
                "対戦の成立: 自分 選んだ / 相手 まだ / READY 送った 7 通・受けた 0 通（うち重複 0 通）"
            )
        );
        assert!(s.text().contains("対戦の成立: 自分 選んだ"));
        let s = NetSnapshot {
            gate: GATE_ON | GATE_PEER | GATE_EXPIRED,
            ready_received: 3,
            ready_dup: 2,
            ..Default::default()
        };
        assert_eq!(
            s.gate_line().as_deref(),
            Some(
                "対戦の成立: 自分 まだ / 相手 選んだ / 成立しないまま時間切れ / READY 送った 0 通・受けた 3 通（うち重複 2 通）"
            )
        );
        let s = NetSnapshot {
            gate: GATE_ON | GATE_LOCAL | GATE_NO_GATE,
            ready_sent: 4,
            ..Default::default()
        };
        assert_eq!(
            s.gate_line().as_deref(),
            Some(
                "対戦の成立: 自分 選んだ / 相手 まだ / 相手にゲートが無いので閉じた / READY 送った 4 通・受けた 0 通（うち重複 0 通）"
            )
        );
        let st = NetStatus::new();
        assert_eq!(st.snapshot().gate, 0);
        assert_eq!(
            csv_row(&nf(rec(1, 42, 0x13, 0x2), tmh(3, Some(15_000), 12, 8_100))),
            "1,42,0013,0002,3,15000,12,8100"
        );
        assert_eq!(
            csv_row(&nf(rec(0, 0, 0, 0), tm(2, None, 0))),
            "0,0,0000,0000,2,,0,0"
        );
        assert_eq!(
            NET_FRAMES_HEADER.split(',').count(),
            csv_row(&nf(rec(0, 0, 0, 0), tm(2, None, 0)))
                .split(',')
                .count()
        );
    }

    #[test]
    fn the_agreed_shape_rides_in_the_conn_word() {
        let st = NetStatus::new();
        assert!(!st.snapshot().rollback);
        for (conn, rb, learned, kind) in [
            (true, true, false, 2),
            (true, false, false, 2),
            (true, false, true, 3),
            (true, true, true, 3),
            (false, false, false, 0),
        ] {
            st.w[S_CONN].store(pack_conn(conn, rb, learned, kind), Ordering::Relaxed);
            let s = st.snapshot();
            assert_eq!(
                (s.connected, s.rollback, s.path_learned, s.path_kind),
                (conn, rb, learned, kind)
            );
        }
    }

    #[test]
    fn the_vpn_mark_rides_in_the_conn_word_and_names_only_the_outside_column() {
        let st = NetStatus::new();
        st.w[S_CONN].store(
            pack_conn(true, false, false, 3) | vpn_bit(true),
            Ordering::Relaxed,
        );
        let s = st.snapshot();
        assert_eq!((s.vpn, s.connected, s.path_kind), (true, true, 3));
        st.w[S_CONN].store(pack_conn(true, false, false, 3), Ordering::Relaxed);
        assert!(!st.snapshot().vpn);

        let mut s = NetSnapshot {
            peer_cands: [0, 1, 1, 0],
            diag: crate::net_udp::NetDiag {
                own_cands: [0, 0, 1, 0],
                ..Default::default()
            },
            vpn: true,
            ..NetSnapshot::default()
        };
        let t = s.diag_text();
        assert!(
            t.contains("自分の候補 [同じ PC の中 0 / 家の中 0 / VPN 1 / IPv6 0]")
                && t.contains("相手の候補 [同じ PC の中 0 / 家の中 1 / VPN 1 / IPv6 0]"),
            "{t}"
        );
        s.vpn = false;
        let t = s.diag_text();
        assert!(
            t.contains("自分の候補 [同じ PC の中 0 / 家の中 0 / 外側 1 / IPv6 0]")
                && t.contains("相手の候補 [同じ PC の中 0 / 家の中 1 / 外側 1 / IPv6 0]")
                && !t.contains("VPN"),
            "{t}"
        );
    }

    #[test]
    fn local_scene2_is_published_and_worded() {
        let s = NetSnapshot {
            local_scene2: 3,
            ..NetSnapshot::default()
        };
        assert!(
            s.text()
                .contains("ネットワークの選択なしで場面 2 へ移った 3"),
            "{}",
            s.text()
        );
    }

    #[test]
    fn a_relinkable_run_is_not_over_when_one_link_ends_and_reset_clears_the_desync() {
        let ended = NetSnapshot {
            phase: phase_code(Phase::Ended),
            ..NetSnapshot::default()
        };
        assert!(ended.ended() && ended.link_ended());
        let relink = NetSnapshot {
            relink: true,
            ..ended
        };
        assert!(
            !relink.ended(),
            "つなぎ直せる実行でネットワークの実行が終わったことにした"
        );
        assert!(relink.link_ended());
        assert!(!NetSnapshot::default().link_ended());
        let st = NetStatus::new();
        let c = Check {
            seg: 1,
            frame: 2,
            rng_state: 3,
            rng_count: 4,
            life_1p: 5,
            life_2p: 6,
        };
        st.fake_desync(&c, &c);
        assert_eq!(st.snapshot().desync, Some((c, c)), "検査の前提");
        st.reset();
        assert_eq!(st.snapshot(), NetSnapshot::default(), "消し残した欄がある");
    }

    #[test]
    fn a_watchers_snapshot_carries_the_flag_and_the_players_values() {
        use crate::spectate_watch::{WATCH_MARGIN_FRAMES, WatchConfig, WatchSlot};
        let wp = WatchPlay::new(
            std::sync::Arc::new(WatchSlot::new()),
            WatchConfig {
                wait_budget_us: 0,
                margin_frames: WATCH_MARGIN_FRAMES,
                require_net_selection: true,
                ff_fps: higanr_core::spectate_pace::FF_FPS_DEFAULT,
            },
        );
        let st = NetStatus::new();
        assert!(!st.snapshot().watcher);
        st.publish_watch(&wp, false);
        let s = st.snapshot();
        assert!(s.watcher, "観戦者の印");
        assert_eq!(s.peer, None, "受けていない値は出さない");
        assert!(!s.rollback && s.delay == 0);

        for p in [
            PeerStats::from_record(14, 2, 3),
            PeerStats::from_record(999, 8, 0),
            PeerStats::from_record(
                higanr_core::wire::STATS_PING_UNKNOWN,
                0,
                higanr_core::wire::STATS_ROLLBACK_NONE,
            ),
        ] {
            st.store_peer(Some(p));
            assert_eq!(st.snapshot().peer, Some(p));
        }
        st.store_peer(None);
        assert_eq!(st.snapshot().peer, None, "前のマッチの値が残った");
        st.reset();
        assert!(!st.snapshot().watcher);
    }

    #[test]
    fn the_dsw_line_shows_head_sets_auto_and_digit_presses() {
        let s = crate::netplay::Stats {
            delay_presses: 4,
            delay_presses_unchanged: 1,
            digit_presses: 7,
            digit_unchanged: 2,
            ..Default::default()
        };
        let r = higanr_core::rollback::Stats {
            d_held: 6,
            d_head_sets: 3,
            d_auto: 5,
            d_auto_held: 2,
            ..Default::default()
        };
        let w = dsw_words(&s, Some(&r), None);
        assert_eq!((w[DSW_HEAD_SETS], w[DSW_AUTO]), (3, 5), "先頭の D・auto");
        assert_eq!(w[DSW_AUTO_HELD], 2, "変わりにくくして据え置いた数");
        assert_eq!(DSW_AUTO_HELD, DSW_DIGIT_UNCHANGED + 1, "数の欄の並び");
        assert_eq!((w[DSW_DIGITS], w[DSW_DIGIT_UNCHANGED]), (7, 2), "数字キー");
        assert_eq!((w[0], w[1], w[11]), (4, 1, 6), "← → とゲートの前の欄");
        let st = NetStatus::new();
        st.store_dsw(w);
        let text = st.dsw_text();
        assert!(
            text.contains("初めの値をネットワークへ渡した 4（今の値と同じ 1）"),
            "{text}"
        );
        assert!(
            text.contains("数字キーで渡した押下 7（今の値・旗と同じ 2）"),
            "{text}"
        );
        assert!(
            text.contains(
                "seg の先頭の D を直に替えた 3・auto を使った 5（今の D と同じだった分も含む）・そのうち変わりにくくして据え置いた 2"
            ),
            "{text}"
        );
        let mut r1 = r;
        r1.d_switches = 1;
        r1.d_switch_log[0] = higanr_core::rollback::DSwitch {
            seg: 2,
            frame: 9,
            wire_frame: 7,
            from: 1,
            to: 4,
            by_peer: true,
        };
        let w1 = dsw_words(&s, Some(&r1), None);
        assert_eq!(w1[DSW_AUTO_HELD], 2, "記録が据え置いた数の欄を壊した");
        assert_eq!(
            w1[DSW_COUNTS],
            pack_dsw(&r1.d_switch_log[0])[0],
            "記録のワード"
        );
        assert_eq!(
            (w1[DSW_DIGITS], w1[DSW_DIGIT_UNCHANGED]),
            (7, 2),
            "記録が数字の欄を壊した"
        );
        let st1 = NetStatus::new();
        st1.store_dsw(w1);
        assert!(
            st1.dsw_text().contains(
                "seg 2 の取得のフレーム 9 から D 1 → 4（相手の押下。埋めた 3）ネットワークの F 7"
            ),
            "{}",
            st1.dsw_text()
        );
        let mut r2 = r1;
        r2.d_switches = 2;
        r2.d_switch_log[1] = higanr_core::rollback::DSwitch {
            seg: 3,
            frame: 40,
            wire_frame: 31,
            from: 4,
            to: 2,
            by_peer: false,
        };
        let st2 = NetStatus::new();
        st2.store_dsw(dsw_words(&s, Some(&r2), None));
        assert!(
            st2.dsw_text().contains(
                "seg 3 の取得のフレーム 40 から D 4 → 2（自分の押下。捨てる取得 2）ネットワークの F 31"
            ),
            "{}",
            st2.dsw_text()
        );
        let l = higanr_core::lockstep::Stats {
            auto_held: 3,
            ..Default::default()
        };
        let w2 = dsw_words(&s, None, Some(&l));
        assert_eq!(w2[DSW_AUTO_HELD], 3, "delay 方式の据え置いた数");
        assert_eq!(
            (w2[DSW_HEAD_SETS], w2[DSW_AUTO]),
            (0, 0),
            "delay 方式に先頭の D は無い"
        );
        assert_eq!(
            (w2[DSW_DIGITS], w2[DSW_DIGIT_UNCHANGED]),
            (7, 2),
            "delay 方式の数字キー"
        );
    }
}
