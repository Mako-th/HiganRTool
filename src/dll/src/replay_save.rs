//! マッチが終わったときにリプレイを自動で保存する。ゲーム自身の保存関数をゲームのスレッドで呼ぶ。
//! ファイルの準備は遅いので別のスレッド（ワーカー）でする。
//! 1. ワーカー（`Worker::step`、50 msごと）: フォルダを作り、空いている名前で空のファイルを作る。保存関数と同じ開き方で開けるかを検証してからパスを渡す
//! 2. ゲームのスレッド（`Driver::tick`）: マッチ終了時のメニューが出たら条件を調べて保存関数を呼ぶ
//! 3. ワーカー: 保存されたファイルの末尾に、このツールで遊んだ印（`higanr_core::replay`）を足す
//!
//! 保存関数は乱数を3回使う。片方だけが保存すると再戦がずれるので、呼ぶ前の乱数を取っておいて後で書き戻す。
//! 受け渡しは`Handoff`（アトミック変数だけ）。ゲームのメモリとWin32は`SaveIo`と`VaultOs`の先にある。
//! `Driver`はゲームのスレッドで走るので確保・ファイル・ロック待ち・パニックしうる添字を使わない。
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use higanr_core::ansi::Ansi;
use higanr_core::autosave::{
    self, ANSI_PATH_MAX, ChargeSync, GateScene, NAME_BUF, SaveGate, SaveKind, VAULT_DIR,
    clock_name, exe_dir_of, result_of,
};
use higanr_core::handshake::Name;
use higanr_core::replay::{self, Mark, MarkRead, MarkRole, MatchResult, Side, Timestamp};
use higanr_core::replay_name::{
    self, DEFAULT_TEMPLATE, DUP_LIMIT, Facts, NameError, NameSpan, Template, candidate_file,
    mask_spans,
};
use higanr_core::replay_name_limit::{
    FitError, NameLimit, fit, name_limit, saved_line, virtual_copy, virtual_store_dir,
};
use higanr_core::replay_rounds::{
    Boundary, MatchLog, MatchSummary, NetSample, NetTotals, SUMMARY_WORDS, SideSnap,
};
use higanr_core::update::BUILD_NUMBER;
use higanr_core::vault::{self, Folder, Split};
use higanr_core::wire::{NAME_MAX, Seat};

use crate::menu_watch::MemRead;
use crate::names::is_same_or_inside;
use crate::netplay::{NetPlay, SCENE_MATCH};
use crate::seq_box::{Read, SeqBox, load_words, pack_bytes, store_words, unpack_bytes};
use crate::th09_addr::{
    GAME_MODE_MATCH, PLAYER_BOSS_ATTACKS, PLAYER_BOSS_REVERSALS, PLAYER_LIFE, PLAYER_SPELL_ATTACKS,
    REPLAY_HEADER_CHARGE, REPLAY_HEADER_LEN, RNG_LEN, SAVE_EST_BASE, SAVE_EST_PER_CHUNK,
    SAVE_EST_PER_STAGE, SAVE_EST_STAGES, STATS_SCORE,
};

/// メニューが出てから保存を呼ぶまでに待つtick数。
/// メニューは最初の4フレームは入力を見ない。何かを選んでも次の場面へ移るまで20フレームある。6 tick待っても選んだ操作より先に保存できる。
pub const MENU_SETTLE_TICKS: u32 = 6;
/// ネット対戦でないときの名前。自分は1P。
pub const STANDALONE_P1: &str = "1P";
pub const STANDALONE_P2: &str = "2P";
pub const LOG_SUFFIX: &str = "_replay.log";
/// ワーカーが動く間隔（ms）。`MENU_SETTLE_TICKS`（約100 ms）の間に1回は動く。
pub const WORKER_PERIOD_MS: u64 = 50;
/// リプレイのデータのかたまり（チャンク）をたどる数の上限。1チャンクは約1分なので、超えたら壊れているとみなす。
pub const CHAIN_LIMIT: u32 = 10_000;
/// 取っておく乱数のバイト数（12）。乱数の状態と、乱数を使った回数。
pub const RNG_BYTES: usize = RNG_LEN as usize;
pub const PATH_BUF: usize = ANSI_PATH_MAX + 1;
pub const STAGES: usize = SAVE_EST_STAGES;

/// ゲームの保存関数が確保するメモリのバイト数。ゲームのコード（`0x00420CA0`〜`0x00420CC8`）と同じ計算をする。
/// `flags`: 面ごとに使ったかどうか（0 = 使っていない） / `chunks`: 面ごとのチャンクの数
/// ゲーム自身の計算には誤りがある。使った面の印を、まだ値の入っていない変数から読む。
/// そのため長いマッチではメモリが足りずに落ちる（推定）。
pub fn game_estimate(base: u32, flags: &[u32; STAGES], chunks: &[u32; STAGES]) -> u32 {
    let mut est = base;
    for (f, c) in flags.iter().zip(chunks) {
        if *f != 0 {
            est = est
                .wrapping_add(SAVE_EST_PER_STAGE)
                .wrapping_add(c.wrapping_mul(SAVE_EST_PER_CHUNK));
        }
    }
    est
}

/// 本当に必要なバイト数（推定）。確保する量がこれより少なければ保存関数を呼ばない。
/// u32に入らないときは`u32::MAX`を返す。保存関数を呼ばないことになるので安全。
pub fn need_bound(real_flags: &[u32; STAGES], chunks: &[u32; STAGES]) -> u32 {
    let mut need = u64::from(REPLAY_HEADER_LEN);
    for (f, c) in real_flags.iter().zip(chunks) {
        if *f != 0 {
            need += u64::from(SAVE_EST_PER_STAGE) + u64::from(*c) * u64::from(SAVE_EST_PER_CHUNK);
        }
    }
    u32::try_from(need).unwrap_or(u32::MAX)
}

/// 保存しなかった理由。並びは`SKIP_NAMES`と同じ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    Disabled = 0,
    NotMatch = 1,
    Loading = 2,
    NoManager = 3,
    Playback = 4,
    ModeUnreadable = 5,
    Signature = 6,
    EstimateUnreadable = 7,
    NotReady = 8,
    /// 観戦しているマッチの2人の名前がまだ届いていない。
    WatchNoNames = 9,
    /// マッチが途中で終わった（Escからタイトルへ戻った・相手が抜けたなど）。途中までのリプレイは残さない。
    Unfinished = 10,
    /// 同期ズレで止めたマッチ。Escで戻って最後まで遊んでも2人のゲームはずれたままなので残さない。
    Desynced = 11,
}

pub const SKIP_KINDS: usize = 12;
pub const SKIP_NAMES: [&str; SKIP_KINDS] = [
    "止めた後",
    "Match でない",
    "読み込み中",
    "ReplayManager が無い",
    "再生の側",
    "+0x114 が読めない",
    "保存関数の署名が合わない",
    "見積もりの材料が読めない",
    "パスの準備が間に合わない",
    "観戦のマッチの名前をまだ受けていない",
    "途中で終わったマッチ（保存しない）",
    "同期ズレで止めたマッチ（保存しない）",
];

/// 印とフォルダの名前に使うネット対戦の情報。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetView {
    pub seat: Seat,
    /// 自分の名前。接続したときに相手へ送った名前を使う。後からメニューで変えても変わらない。
    pub own_name: Name,
    pub peer_name: Name,
    /// 今のディレイ。リプレイの印にはマッチの中で最も長く使った値を書く（`DTally`）。
    pub delay: u8,
    pub rtt_ms: Option<u32>,
    /// 同期ズレで止めたかどうか。Escで戻った後もtrueのまま。
    pub desynced: bool,
    /// rollbackでマッチを進めているかどうか。
    /// trueの間はラウンドの終わりを予測のtickで拾わないよう、確定したtickの後で見る（`Driver::note_confirmed_tick`）。
    pub rb_ready: bool,
    /// 今の同期方式がrollbackかどうか。
    pub rollback: bool,
    /// この接続で何マッチ目か。
    pub match_no: u32,
    /// 接続してからの待った回数と進め直した回数。マッチの分は始まりとの差で出す。
    pub totals: NetTotals,
}

impl NetView {
    pub fn of(np: &NetPlay) -> Option<NetView> {
        np.connected().map(|c| {
            let st = np.stats();
            let rb = np.rollback_core_stats();
            let totals = match rb {
                Some(r) => NetTotals {
                    stalls: u64::from(r.waits_ahead) + u64::from(r.waits_boundary),
                    rewinds: u64::from(r.resims),
                    resim_ticks: u64::from(r.resim_confirmed_ticks)
                        + u64::from(r.resim_predicted_ticks),
                },
                None => NetTotals {
                    stalls: st.stalls,
                    rewinds: 0,
                    resim_ticks: 0,
                },
            };
            NetView {
                seat: c.seat(),
                own_name: c.established().own_name,
                peer_name: c.established().peer_name,
                delay: c.cur_delay(),
                rtt_ms: c.liveness().rtt_ms(),
                desynced: np.stop_flags() != 0,
                rb_ready: np.rollback_ready(),
                rollback: rb.is_some(),
                match_no: st.segs_started,
                totals,
            }
        })
    }

    fn sample(&self) -> NetSample {
        NetSample {
            rollback: self.rollback,
            match_no: self.match_no,
            totals: self.totals,
        }
    }
}

/// 観戦者かどうかと観戦しているマッチの2人の名前。ゲームのスレッドが毎tick渡す。
/// 観戦者は対戦の接続を持たないので`NetView`がない。フォルダと印に使う名前はホストが配信する`Name`の記録から受け取る。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Watching {
    /// 観戦者ではない。
    No,
    /// 観戦者だが2人の名前がまだ届いていない。この間は保存しない。
    WaitingForNames,
    /// 1P・2Pの順。
    Names([Name; 2]),
}

/// フォルダと印の名前に使う情報。ゲームのスレッドが内容の変わったときだけ出し、ワーカーが読む。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchInfo {
    /// 対戦の相手と接続しているかどうか。
    pub net: bool,
    /// 自分のサイド。接続していないときと観戦者は1P。
    pub seat: Seat,
    /// 相手の名前。接続していないときと観戦者は空。
    pub peer: Name,
    /// 接続したときに相手へ送った自分の名前。接続していないときと観戦者は空。
    /// 接続しているのに空ならワーカーは起動時の設定の名前を使う（`Worker::self_name`）。
    pub own: Name,
    pub watching: Watching,
}

impl MatchInfo {
    pub fn of(net: Option<NetView>, watching: Watching) -> MatchInfo {
        match net {
            Some(n) => MatchInfo {
                net: true,
                seat: n.seat,
                peer: n.peer_name,
                own: n.own_name,
                watching,
            },
            None => MatchInfo {
                net: false,
                seat: Seat::P1,
                peer: Name::EMPTY,
                own: Name::EMPTY,
                watching,
            },
        }
    }
}

fn side_of(seat: Seat) -> Side {
    match seat {
        Seat::P1 => Side::P1,
        Seat::P2 => Side::P2,
    }
}

/// 1Pと2Pの今のtickのライフ・カウンタ・スコアを読む。ラウンドが終わったtickに使う。
/// `players` / `stats`: Playerとスコアのブロックへのポインタが入っているアドレス（1P・2Pの順）
/// ポインタが0のサイド（マッチの外・後始末の後）と1つでも読み取れない値があるサイドは`None`になる。
/// 読み取れないアドレスでも例外を出さない`MemRead`だけを使う。
pub fn read_sides(
    m: &mut dyn MemRead,
    players: [u32; 2],
    stats: [u32; 2],
) -> [Option<SideSnap>; 2] {
    core::array::from_fn(|i| {
        let player = m.u32_at(*players.get(i)?).filter(|p| *p != 0)?;
        let st = m.u32_at(*stats.get(i)?).filter(|p| *p != 0)?;
        let mut field = |base: u32, off: u32| m.u32_at(base.checked_add(off)?);
        Some(SideSnap {
            life: field(player, PLAYER_LIFE)?,
            c23: field(player, PLAYER_SPELL_ATTACKS)?,
            boss: field(player, PLAYER_BOSS_ATTACKS)?,
            rev: field(player, PLAYER_BOSS_REVERSALS)?,
            score: field(st, STATS_SCORE)?,
        })
    })
}

/// 保存を1回試みた記録。ゲームのスレッドが書き、ワーカーが印とログに使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaveRecord {
    pub kind: SaveKind,
    pub called: bool,
    pub rng_restored: bool,
    pub result: MatchResult,
    pub side: Side,
    /// 印に書くディレイ。マッチの中で最も長く使った値（`DTally`）。
    pub lat: u8,
    pub ping_ms: u32,
    pub at: Timestamp,
    /// 保存関数の呼び出しにかかった時間（µs）。トランポリンの中の見積もりも含む。
    pub duration_us: u32,
    pub base: u32,
    /// 本当の印を書いた後にトランポリンが計算したゲームの見積もり（バイト）。これが`need`以上のときだけ保存関数を呼ぶ。
    pub game_est: u32,
    pub need: u32,
    /// ゲームの見積もりが読む10ワードに元から入っていた値。呼び出し側のスタックの残り。
    pub seen: [u32; STAGES],
    /// ヘッダにある本当の印（`EstimateReal::flags`）。
    pub real: [u32; STAGES],
    /// 同じ10ワードに本当の印を書いて読み戻した値。ゲームの見積もりはこれを読む。
    pub written: [u32; STAGES],
    pub chunks: [u32; STAGES],
    /// 乱数の12バイト: 呼ぶ前・呼んだ後（書き戻す前）・書き戻した後。
    pub rng: [[u8; RNG_BYTES]; 3],
    pub manager: u32,
    /// 1Pの勝ち数・2Pの勝ち数・勝ちに要る数。
    pub wins: [u32; 3],
    /// 保存の直前にヘッダのチャージ型を直した結果。
    pub charge: ChargeSync,
}

/// `STAGES`ワードの配列の数（`seen`・`real`・`written`・`chunks`）。
const RECORD_ARRAYS: usize = 4;
/// 記録のワード数。先頭の13ワード、`STAGES`ワードの配列4つ、乱数の12バイト（3ワード）3回分。
pub const RECORD_WORDS: usize = 13 + RECORD_ARRAYS * STAGES + 9;

fn result_code(r: MatchResult) -> u32 {
    match r {
        MatchResult::Win => 0,
        MatchResult::Lose => 1,
        MatchResult::Draw => 2,
        MatchResult::Abort => 3,
    }
}

fn result_from_code(c: u32) -> Option<MatchResult> {
    [
        MatchResult::Win,
        MatchResult::Lose,
        MatchResult::Draw,
        MatchResult::Abort,
    ]
    .get(c as usize)
    .copied()
}

impl SaveRecord {
    /// アトミック変数に入れるためのワードの列にする。読む側の`from_words`と並びをそろえる。
    pub fn to_words(self) -> [u32; RECORD_WORDS] {
        let mut w = [0u32; RECORD_WORDS];
        let (leaving, menu_seen) = match self.kind {
            SaveKind::MenuShown => (false, false),
            SaveKind::Leaving { menu_seen } => (true, menu_seen),
        };
        // bit0 = 場面2を抜けるtickの保存、bit1 = メニューを見た、bit2 = 保存関数を呼んだ、bit3 = 乱数を戻せた
        // bit8〜15 = 結果（`result_code`）、bit16 = 自分が2P、bit24〜31 = ディレイ
        w[0] = u32::from(leaving)
            | u32::from(menu_seen) << 1
            | u32::from(self.called) << 2
            | u32::from(self.rng_restored) << 3
            | result_code(self.result) << 8
            | u32::from(self.side == Side::P2) << 16
            | u32::from(self.lat) << 24;
        w[1] = self.ping_ms;
        let a = &self.at;
        w[2] = u32::from(a.year) << 16 | u32::from(a.month) << 8 | u32::from(a.day);
        w[3] = u32::from(a.hour) << 16 | u32::from(a.minute) << 8 | u32::from(a.second);
        w[4] = self.duration_us;
        w[5] = self.base;
        w[6] = self.game_est;
        w[7] = self.need;
        w[8] = self.manager;
        w[9..12].copy_from_slice(&self.wins);
        w[12] = self.charge.to_word();
        let mut i = 13;
        for arr in [&self.seen, &self.real, &self.written, &self.chunks] {
            w[i..i + STAGES].copy_from_slice(arr);
            i += STAGES;
        }
        for r in &self.rng {
            pack_bytes(&mut w[i..], r);
            i += RNG_BYTES / 4;
        }
        w
    }

    pub fn from_words(w: &[u32; RECORD_WORDS]) -> Option<SaveRecord> {
        let f = w[0];
        let kind = if f & 1 == 0 {
            SaveKind::MenuShown
        } else {
            SaveKind::Leaving {
                menu_seen: f & 2 != 0,
            }
        };
        let at = Timestamp {
            year: (w[2] >> 16) as u16,
            month: (w[2] >> 8) as u8,
            day: w[2] as u8,
            hour: (w[3] >> 16) as u8,
            minute: (w[3] >> 8) as u8,
            second: w[3] as u8,
        };
        let arr = |start: usize| -> [u32; STAGES] {
            let mut a = [0u32; STAGES];
            a.copy_from_slice(&w[start..start + STAGES]);
            a
        };
        let base = 13 + RECORD_ARRAYS * STAGES;
        let mut rng = [[0u8; RNG_BYTES]; 3];
        for (k, r) in rng.iter_mut().enumerate() {
            unpack_bytes(r, &w[base + k * RNG_BYTES / 4..]);
        }
        Some(SaveRecord {
            kind,
            called: f & 4 != 0,
            rng_restored: f & 8 != 0,
            result: result_from_code((f >> 8) & 0xFF)?,
            side: if (f >> 16) & 1 != 0 {
                Side::P2
            } else {
                Side::P1
            },
            lat: (f >> 24) as u8,
            ping_ms: w[1],
            at,
            duration_us: w[4],
            base: w[5],
            game_est: w[6],
            need: w[7],
            manager: w[8],
            wins: [w[9], w[10], w[11]],
            charge: ChargeSync::from_word(w[12])?,
            seen: arr(13),
            real: arr(13 + STAGES),
            written: arr(13 + 2 * STAGES),
            chunks: arr(13 + 3 * STAGES),
            rng,
        })
    }
}

// `Handoff::state`の値。パスのバッファと記録を今どちらのスレッドが使ってよいかを表す。
// 保存できたときの流れは`ST_EMPTY` → `ST_PREPARING` → `ST_READY` → `ST_CALLING` → `ST_USED` → `ST_EMPTY`。
// 保存関数を呼ばなかったときとファイルが書かれなかったときは`ST_USED`から`ST_READY`に戻って同じパスを使う。
/// 空き。パスが要るならワーカーが準備を始める。
pub const ST_EMPTY: u32 = 0;
/// ワーカーがパスを準備している。
pub const ST_PREPARING: u32 = 1;
/// パスの準備が済んだ。ゲームのスレッドが保存に使うか、ワーカーが取り下げる。
pub const ST_READY: u32 = 2;
/// ゲームのスレッドがパスを使って保存を試みている。
pub const ST_CALLING: u32 = 3;
/// ゲームのスレッドが記録を書き終えた。ワーカーが読んで後始末する。
pub const ST_USED: u32 = 4;

const NAME_WORDS: usize = 1 + NAME_MAX / 4;
/// `MatchInfo`を渡すワード数。1ワード目は状態、続きは名前4つ（相手・観戦の1P・観戦の2P・自分）。
const INFO_WORDS: usize = 1 + 4 * NAME_WORDS;
/// 1ワード目の中の観戦の状態の位置。
/// bit0 = 接続しているか、bit1 = 自分が2Pか、bit2〜3 = 観戦の状態（0 = 観戦者でない、1 = 名前の受信待ち、2 = 名前を受信済み）
const INFO_WATCH_SHIFT: u32 = 2;

fn name_to_words(n: &Name) -> [u32; NAME_WORDS] {
    let mut w = [0u32; NAME_WORDS];
    let name = n.as_bytes();
    w[0] = name.len() as u32;
    pack_bytes(&mut w[1..], name);
    w
}

fn name_from_words(w: &[u32]) -> Name {
    let mut bytes = [0u8; NAME_MAX];
    unpack_bytes(&mut bytes, &w[1..]);
    let len = (w[0] as usize).min(NAME_MAX);
    Name::new(std::str::from_utf8(&bytes[..len]).unwrap_or(""))
}

/// ワーカーが調べた保存の結果。種類ごとに数える。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Saved = 0,
    /// ゲームが確保するメモリが足りない見込みだったので保存関数を呼ばなかった。
    NotCalled = 1,
    /// 保存関数を呼んだがファイルが0バイトのまま。
    EmptyFile = 2,
    /// 保存できたが印を足せなかった。
    MarkFailed = 3,
    /// 保存先を準備できなかった。2秒ごとに試し直すたびに1増える。
    PrepFailed = 4,
}

pub const OUTCOME_KINDS: usize = 5;

/// ゲームのスレッドとワーカーの受け渡し。アトミック変数だけで作り、ロックを使わない。
/// `path`・`record`・`summary`に触ってよいのは`state`が表す側だけ。
/// `state`はReleaseで書くか比較交換で替え、Acquireで読む。そのため渡された側からは前の側が書いた中身が見える。
/// `info`は`SeqBox`で渡す。書くのはゲームのスレッドだけ。
pub struct Handoff {
    state: AtomicU32,
    path: [AtomicU8; PATH_BUF],
    info: SeqBox<INFO_WORDS>,
    record: [AtomicU32; RECORD_WORDS],
    /// マッチの記録（`MatchSummary`）。`record`と一緒に渡す。
    summary: [AtomicU32; SUMMARY_WORDS],
    /// 保存を諦めたマッチの数（理由ごと）。
    skips: [AtomicU32; SKIP_KINDS],
    /// 次のtickに試し直すことにした回数（理由ごと）。
    retries: [AtomicU32; SKIP_KINDS],
    attempts: AtomicU32,
    outcomes: [AtomicU32; OUTCOME_KINDS],
    /// パスが要るかどうか。Matchの最中でまだ保存していなければ1。ゲームのスレッドが毎tick書く。
    /// 0の間はワーカーが新しい名前を確保しない。マッチをしない実行に0バイトのファイルを残さないため。
    want: AtomicU32,
}

impl Default for Handoff {
    fn default() -> Self {
        Self::new()
    }
}

impl Handoff {
    pub const fn new() -> Self {
        Handoff {
            state: AtomicU32::new(ST_EMPTY),
            path: [const { AtomicU8::new(0) }; PATH_BUF],
            info: SeqBox::new(),
            record: [const { AtomicU32::new(0) }; RECORD_WORDS],
            summary: [const { AtomicU32::new(0) }; SUMMARY_WORDS],
            skips: [const { AtomicU32::new(0) }; SKIP_KINDS],
            retries: [const { AtomicU32::new(0) }; SKIP_KINDS],
            attempts: AtomicU32::new(0),
            outcomes: [const { AtomicU32::new(0) }; OUTCOME_KINDS],
            want: AtomicU32::new(0),
        }
    }

    pub fn wanted(&self) -> bool {
        self.want.load(Ordering::Relaxed) != 0
    }

    pub fn state(&self) -> u32 {
        self.state.load(Ordering::Acquire)
    }

    fn cas(&self, from: u32, to: u32) -> bool {
        self.state
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// パスのバッファのアドレス。ゲームの保存関数へ渡す。`AtomicU8`の並びは`u8`と同じなのでそのまま文字列として読める。
    pub fn path_addr(&self) -> u32 {
        self.path.as_ptr() as usize as u32
    }

    /// 保存関数へ渡すパスを書く。ワーカーが`ST_PREPARING`の間だけ呼ぶ。
    /// 戻り値: 書いたかどうか。途中にNULがあるか、終端のNULを足すとバッファに収まらなければ書かない。
    fn put_path(&self, ansi: &[u8]) -> bool {
        if ansi.len() >= PATH_BUF || ansi.contains(&0) {
            return false;
        }
        for (i, a) in self.path.iter().enumerate() {
            a.store(ansi.get(i).copied().unwrap_or(0), Ordering::Relaxed);
        }
        true
    }

    #[cfg(test)]
    pub fn path_bytes(&self) -> Vec<u8> {
        self.path
            .iter()
            .map(|a| a.load(Ordering::Relaxed))
            .take_while(|&b| b != 0)
            .collect()
    }

    fn publish_info(&self, info: &MatchInfo) {
        let (watch_state, p1, p2) = match info.watching {
            Watching::No => (0u32, Name::EMPTY, Name::EMPTY),
            Watching::WaitingForNames => (1, Name::EMPTY, Name::EMPTY),
            Watching::Names([a, b]) => (2, a, b),
        };
        let mut w = [0u32; INFO_WORDS];
        w[0] = u32::from(info.net)
            | u32::from(info.seat == Seat::P2) << 1
            | watch_state << INFO_WATCH_SHIFT;
        for (d, n) in w[1..]
            .as_chunks_mut::<NAME_WORDS>()
            .0
            .iter_mut()
            .zip([info.peer, p1, p2, info.own])
        {
            *d = name_to_words(&n);
        }
        self.info.store(w);
    }

    /// ワーカーが情報を読む。戻り値: (何回目に出した情報か, 情報)。
    /// まだ出ていないか、ゲームのスレッドが書いている途中で100回とも読めなければ`None`。
    pub fn read_info(&self) -> Option<(u32, MatchInfo)> {
        for _ in 0..100 {
            let (version, w) = match self.info.read_with(0, load_words) {
                Read::Old => return None,
                Read::Busy => {
                    std::hint::spin_loop();
                    continue;
                }
                Read::New(version, w) => (version, w),
            };
            let name_at = |k: usize| {
                let base = 1 + k * NAME_WORDS;
                name_from_words(&w[base..base + NAME_WORDS])
            };
            let watching = match (w[0] >> INFO_WATCH_SHIFT) & 3 {
                1 => Watching::WaitingForNames,
                2 => Watching::Names([name_at(1), name_at(2)]),
                _ => Watching::No,
            };
            return Some((
                version / 2,
                MatchInfo {
                    net: w[0] & 1 != 0,
                    seat: if w[0] & 2 != 0 { Seat::P2 } else { Seat::P1 },
                    peer: name_at(0),
                    own: name_at(3),
                    watching,
                },
            ));
        }
        None
    }

    fn bump(&self, table: &[AtomicU32; SKIP_KINDS], s: Skip) {
        table[s as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// 戻り値: (保存を諦めたマッチの数, 次のtickに試し直すことにした回数)。どちらも理由ごと。
    pub fn skip_counts(&self) -> ([u32; SKIP_KINDS], [u32; SKIP_KINDS]) {
        let l =
            |t: &[AtomicU32; SKIP_KINDS]| core::array::from_fn(|i| t[i].load(Ordering::Relaxed));
        (l(&self.skips), l(&self.retries))
    }

    pub fn attempts(&self) -> u32 {
        self.attempts.load(Ordering::Relaxed)
    }

    fn note_outcome(&self, o: Outcome) {
        self.outcomes[o as usize].fetch_add(1, Ordering::Relaxed);
    }

    pub fn outcome_counts(&self) -> [u32; OUTCOME_KINDS] {
        core::array::from_fn(|i| self.outcomes[i].load(Ordering::Relaxed))
    }

    fn publish_record(&self, r: &SaveRecord) {
        store_words(&self.record, &r.to_words());
        self.attempts.fetch_add(1, Ordering::Relaxed);
        self.state.store(ST_USED, Ordering::Release);
    }

    pub fn read_record(&self) -> Option<SaveRecord> {
        SaveRecord::from_words(&load_words(&self.record))
    }

    /// マッチの記録を書く。ゲームのスレッドで`publish_record`より先に呼ぶ。ワーカーは`ST_USED`になってから読むため。
    fn publish_summary(&self, s: &MatchSummary) {
        store_words(&self.summary, &s.to_words());
    }

    pub fn read_summary(&self) -> MatchSummary {
        MatchSummary::from_words(&load_words(&self.summary))
    }
}

/// ゲームが確保する量の見積もりに使う値。ゲームのメモリから読む。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EstimateReal {
    /// 見積もりの初めの値。ゲームのコード`0x420C8F`の`mov $imm32,%ecx`（先頭が`B9`）の即値を読む。ほかのツールが書き換えていることがある。
    pub base: u32,
    /// 面を使ったかどうかの本当の印（0 = 使っていない）。ヘッダ`[rm + 8]`の`+0x20`からの10ワード。
    pub flags: [u32; STAGES],
    /// 面ごとのチャンクの数（先頭のチャンクを含む）。
    pub chunks: [u32; STAGES],
}

/// トランポリンが保存関数を呼んだ結果（`SaveIo::call_save`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallOut {
    pub called: bool,
    /// ゲームの見積もりが読む10ワードに元から入っていた値。保存の名前をスタックに積んだ直後に読む。
    pub seen: [u32; STAGES],
    /// 同じ10ワードに本当の印を書いて読み戻した値。
    pub written: [u32; STAGES],
    pub game_est: u32,
}

/// ゲームのメモリの読み書きとゲームの関数の呼び出し。本物は`replay_save_win::RealSaveIo`。
/// ゲームのスレッドで呼ぶのでどれも確保もパニックもしない。
pub trait SaveIo {
    /// 戻り値: (今の場面, 次の場面の要求)。2 = マッチ。マッチの間に要求が2以外になったら場面を抜ける。
    fn scenes(&mut self) -> (u32, u32);
    /// マッチ終了時のメニューが出ているかどうか。0 = 出ていない
    fn menu_flag(&mut self) -> u8;
    /// 読み込み中かどうか。0 = 読み込み中でない
    fn loading(&mut self) -> u32;
    fn game_mode(&mut self) -> u32;
    /// ReplayManagerのアドレス（`rm`）。0ならない。
    fn replay_manager(&mut self) -> u32;
    /// リプレイを再生しているかどうか（`[rm + 0x114]`）。0 = 再生でない。読み取れなければ`None`。
    fn replay_mode(&mut self, rm: u32) -> Option<u32>;
    /// ヘッダ`[rm + 8]`の日付と名前。再生の監視の処理がどのリプレイかをログに書くのに使う。読み取れなければ`None`。
    fn replay_ident(&mut self, _rm: u32) -> Option<crate::replay_watch::HeaderIdent> {
        None
    }
    /// 保存関数の先頭のバイト列が期待したものかどうか。
    fn signature_ok(&mut self) -> bool;
    fn estimate_real(&mut self, rm: u32) -> Option<EstimateReal>;
    /// 戻り値: [1Pの勝ち数, 2Pの勝ち数, 勝ちに要る数]。
    fn wins(&mut self) -> [u32; 3];
    fn read_rng(&mut self) -> [u8; RNG_BYTES];
    fn write_rng(&mut self, v: &[u8; RNG_BYTES]);
    fn local_time(&mut self) -> Timestamp;
    fn now_us(&mut self) -> u64;
    /// 今のUTCのUNIX秒。マッチの開始時刻として印に書く。マッチごとに1回呼ぶ。
    fn unix_secs(&mut self) -> u64;
    /// 終わったラウンドの数。毎tick読み、増えたかどうかでラウンドの終わりを見つける。
    fn completed_rounds(&mut self) -> u32;
    /// ラウンドが終わったtickの値を読む。`completed_rounds`が変わったtickにだけ呼ぶ。読み取れないサイドは`None`になる。
    fn read_boundary(&mut self) -> Boundary;
    /// ヘッダ`[[0x4A7E64]+8]`のチャージ型（`+0x190` = 1P、`+0x191` = 2P）をマッチで使った値に直す。
    /// マッチで使った値はゲームの設定のコピー`[0x4A7E78]`の`+0xB4` / `+0xB5`にある。違うまま保存すると素の花映塚で再生したときにずれる。
    /// 保存関数を呼ぶ直前に呼ぶ。ポインタが0か読み取れないときは書かない。
    fn sync_header_charge(&mut self, rm: u32) -> ChargeSync;
    /// トランポリンでゲームの保存関数を呼ぶ。
    /// 1. ゲームの見積もりが読む10ワードへ本当の印（`est.flags`）を書く
    /// 2. ゲームと同じ式で見積もりを計算する
    /// 3. 見積もりが`need`より小さければ呼ばない。そのまま呼ぶとメモリが足りずに落ちるおそれがある
    fn call_save(
        &mut self,
        rm: u32,
        path_addr: u32,
        name: &[u8; NAME_BUF],
        est: &EstimateReal,
        need: u32,
    ) -> CallOut;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attempt {
    /// 記録を出した。見積もりが足りずに保存関数を呼ばなかったときも含む。
    Recorded,
    /// 保存を諦めた。このマッチではもう試みない。
    Skipped(Skip),
    /// 次のtickにもう1回試みる。マッチ終了時のメニューが出ている間だけ。
    Retry(Skip),
}

/// 数えるディレイの値の数。使う値は0〜9（`frame::MAX_DELAY`）。配列に入らない値は最後の枠に数える。
const D_BUCKETS: usize = 16;

/// マッチの中でそれぞれのディレイを何フレーム使ったか。
/// 印の`lat`には最も長く使った値を書く。マッチの始まりの値を書くと途中でディレイを変えたマッチで実際と合わなくなるため。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DTally {
    frames: [u32; D_BUCKETS],
}

impl DTally {
    const fn new() -> Self {
        DTally {
            frames: [0; D_BUCKETS],
        }
    }

    fn note(&mut self, d: u8) {
        let i = usize::from(d).min(D_BUCKETS - 1);
        self.frames[i] = self.frames[i].saturating_add(1);
    }

    /// 最も長く使ったディレイ。同じ長さなら大きい方にする。遅れが大きい方が体感に影響するため。1フレームも数えていなければ`None`。
    fn most_used(&self) -> Option<u8> {
        let mut best: Option<(u32, usize)> = None;
        for (d, &n) in self.frames.iter().enumerate() {
            if n > 0 && best.is_none_or(|(m, _)| n >= m) {
                best = Some((n, d));
            }
        }
        best.map(|(_, d)| d as u8)
    }
}

/// 自動保存のうちゲームのスレッドで動く側。マッチの記録を集め、時機が来たら保存関数を呼ぶ。
#[derive(Debug)]
pub struct Driver {
    gate: SaveGate,
    last_info: Option<MatchInfo>,
    /// 保存関数の署名が合わなかったかどうか。trueなら以後のマッチでも呼ばない。
    disabled: bool,
    /// 今のマッチの記録（ラウンドの終わりの値・ping・止まった数）。`gate.epoch()`が変わったら捨てる。
    log: MatchLog,
    /// 今のマッチのディレイごとのフレーム数。`log`と一緒に捨てる。
    d_tally: DTally,
    /// `log`と`d_tally`がどのマッチのものか（`SaveGate::epoch`の値）。
    epoch: u32,
}

impl Default for Driver {
    fn default() -> Self {
        Self::new()
    }
}

impl Driver {
    pub const fn new() -> Self {
        Driver {
            gate: SaveGate::new(MENU_SETTLE_TICKS),
            last_info: None,
            disabled: false,
            log: MatchLog::new(),
            d_tally: DTally::new(),
            epoch: 0,
        }
    }

    /// マッチの記録（検査が見る）。
    #[cfg(test)]
    pub fn summary(&self) -> MatchSummary {
        self.log.summary()
    }

    /// マッチの記録を1 tick分進める。新しいマッチに入っていたら前の記録を捨てる。
    /// 集めるのはMatchの読み込みが済んでから。開始時刻・ping・止まった数・ディレイ・ラウンドの終わりの値を集める。
    /// ラウンドの終わりは`completed_rounds`の変化で見つける。サイドの値を読むのは変わったtickだけ。
    ///
    /// rollbackで進めている間（`rb_ready`）はここでラウンドの終わりを見ない。
    /// ここに来るのは予測のtickの後。そこで見つけたラウンドの終わりは巻き戻しで消えることがある。代わりに`note_confirmed_tick`が見る。
    ///
    /// ゲームのスレッドで毎tick呼ぶので確保しない。
    fn update_log(&mut self, io: &mut dyn SaveIo, net: Option<NetView>, scene: GateScene) {
        let epoch = self.gate.epoch();
        if epoch != self.epoch {
            self.epoch = epoch;
            self.log.begin_seg();
            self.d_tally = DTally::new();
        }
        if !scene.in_match || scene.loading || io.game_mode() != GAME_MODE_MATCH {
            return;
        }
        if !self.log.is_started() {
            let completed = io.completed_rounds();
            self.log
                .start(io.unix_secs(), completed, net.map(|n| n.sample()));
        }
        if let Some(n) = net {
            self.log.sample(n.rtt_ms, Some(n.sample()));
            self.d_tally.note(n.delay);
        }
        if !net.is_some_and(|n| n.rb_ready) {
            let completed = io.completed_rounds();
            self.log.observe_rounds(completed, || io.read_boundary());
        }
    }

    /// rollbackで確定したtickの直後にゲームのスレッドで呼ぶ。この状態はもう巻き戻らないのでラウンドの終わりの値をここで読む。
    pub fn note_confirmed_tick(&mut self, io: &mut dyn SaveIo) {
        if !self.log.is_started() {
            return;
        }
        let completed = io.completed_rounds();
        self.log.observe_rounds(completed, || io.read_boundary());
    }

    /// このマッチで保存関数を呼んだかどうか。試みても見積もりや準備の遅れで呼ばなかったマッチはfalse。
    /// ネット対戦の「リプレイを保存して終了」でゲームの保存の画面を飛ばしてよいかの判断に使う。
    /// ゲームがファイルを書けたかどうかは含まない。それはワーカーが後で調べる。
    pub fn saved_this_seg(&self) -> bool {
        self.gate.called()
    }

    /// 観戦者でない実行の形（検査が使う。本物の経路は`tick_watching`）。
    #[cfg(test)]
    pub fn tick(
        &mut self,
        h: &Handoff,
        io: &mut dyn SaveIo,
        net: Option<NetView>,
    ) -> Option<Attempt> {
        self.tick_watching(h, io, net, Watching::No)
    }

    /// ゲームのスレッドで毎tick呼ぶ。保存する時機なら保存を試みてその結果を返す。
    /// `net`: 対戦の接続。接続していないときと観戦者は`None` / `watching`: 観戦者なら観戦しているマッチの名前
    pub fn tick_watching(
        &mut self,
        h: &Handoff,
        io: &mut dyn SaveIo,
        net: Option<NetView>,
        watching: Watching,
    ) -> Option<Attempt> {
        let info = MatchInfo::of(net, watching);
        if self.last_info != Some(info) {
            h.publish_info(&info);
            self.last_info = Some(info);
        }
        let (cur, req) = io.scenes();
        let in_match = cur == SCENE_MATCH;
        let scene = GateScene {
            in_match,
            leaving: in_match && req != SCENE_MATCH,
            menu: in_match && io.menu_flag() != 0,
            loading: in_match && io.loading() != 0,
        };
        let due = self.gate.tick(scene);
        // 今のtickの値を先に記録へ加える。このtickに保存するときも印に入れるため。
        self.update_log(io, net, scene);
        let out = due.map(|kind| {
            let a = self.attempt(kind, h, io, net);
            match a {
                Attempt::Recorded => self.gate.finish(),
                Attempt::Skipped(s) => {
                    h.bump(&h.skips, s);
                    self.gate.finish();
                }
                Attempt::Retry(s) => h.bump(&h.retries, s),
            }
            a
        });
        let want = in_match && !self.gate.done() && io.game_mode() == GAME_MODE_MATCH;
        h.want.store(u32::from(want), Ordering::Relaxed);
        out
    }

    fn attempt(
        &mut self,
        kind: SaveKind,
        h: &Handoff,
        io: &mut dyn SaveIo,
        net: Option<NetView>,
    ) -> Attempt {
        // メニューが出ている間は次のtickにまた試せる。場面2を抜けるtickは1回だけなので諦める。
        let later = |s: Skip| match kind {
            SaveKind::MenuShown => Attempt::Retry(s),
            SaveKind::Leaving { .. } => Attempt::Skipped(s),
        };
        if self.disabled {
            return Attempt::Skipped(Skip::Disabled);
        }
        // 保存するのは最後まで遊んだマッチだけ。マッチ終了時のメニューを見ずに抜けたマッチは途中で終わっている。
        // メニューを見たのに抜けるtickまで残るのはメニューの間に保存できなかったマッチ。理由は次のどれか:
        // メニューが`MENU_SETTLE_TICKS`より早く閉じた・パスの準備が間に合わなかった・観戦のマッチの名前が届かなかった
        if kind == (SaveKind::Leaving { menu_seen: false }) {
            return Attempt::Skipped(Skip::Unfinished);
        }
        if net.is_some_and(|n| n.desynced) {
            return Attempt::Skipped(Skip::Desynced);
        }
        if io.game_mode() != GAME_MODE_MATCH {
            return Attempt::Skipped(Skip::NotMatch);
        }
        if io.loading() != 0 {
            return later(Skip::Loading);
        }
        let rm = io.replay_manager();
        if rm == 0 {
            return Attempt::Skipped(Skip::NoManager);
        }
        match io.replay_mode(rm) {
            Some(0) => {}
            Some(_) => return Attempt::Skipped(Skip::Playback),
            None => return Attempt::Skipped(Skip::ModeUnreadable),
        }
        if !io.signature_ok() {
            // 花映塚の保存関数ではないので呼ばない。以後のマッチでも呼ばない。
            self.disabled = true;
            return Attempt::Skipped(Skip::Signature);
        }
        let Some(est) = io.estimate_real(rm) else {
            return Attempt::Skipped(Skip::EstimateUnreadable);
        };
        let need = need_bound(&est.flags, &est.chunks);
        // 観戦しているマッチの名前が届いていないとパスも準備されない。準備の遅れ（`NotReady`）と区別するため先に調べる。
        if self
            .last_info
            .is_some_and(|i| i.watching == Watching::WaitingForNames)
        {
            return later(Skip::WatchNoNames);
        }
        if !h.cas(ST_READY, ST_CALLING) {
            return later(Skip::NotReady);
        }
        let t = io.local_time();
        let name = clock_name(&t);
        let wins = io.wins();
        let seat = net.map_or(Seat::P1, |n| n.seat);
        let side = side_of(seat);
        let result = result_of(kind, side, wins[0], wins[1], wins[2]);
        // ヘッダのチャージ型は読み込みのスレッドがこのPCのcfgからコピーした値なのでマッチで使った値に直す。
        let charge = io.sync_header_charge(rm);
        let before = io.read_rng();
        let t0 = io.now_us();
        let out = io.call_save(rm, h.path_addr(), &name, &est, need);
        if out.called {
            self.gate.mark_called();
        }
        let t1 = io.now_us();
        let after_call = io.read_rng();
        io.write_rng(&before);
        let after_restore = io.read_rng();
        // マッチの記録を先に書く。`publish_record`が`ST_USED`にするとワーカーが両方を読む。
        h.publish_summary(&self.log.summary());
        h.publish_record(&SaveRecord {
            kind,
            called: out.called,
            rng_restored: after_restore == before,
            result,
            side,
            lat: net.map_or(0, |n| self.d_tally.most_used().unwrap_or(n.delay)),
            ping_ms: net.and_then(|n| n.rtt_ms).unwrap_or(0),
            at: t,
            duration_us: u32::try_from(t1.saturating_sub(t0)).unwrap_or(u32::MAX),
            base: est.base,
            game_est: out.game_est,
            need,
            seen: out.seen,
            real: est.flags,
            written: out.written,
            chunks: est.chunks,
            rng: [before, after_call, after_restore],
            manager: rm,
            wins,
            charge,
        });
        Attempt::Recorded
    }
}

/// ファイルを見分ける番号（ボリュームの番号, ファイルの番号の上位, 下位）。NTFSでは全部同じなら同じファイル。
pub type FileId = (u32, u32, u32);

/// ワーカーが使うWin32の呼び出しとゲームのメモリの読み取り。本物は`replay_save_win::RealVaultOs`。
pub trait VaultOs {
    /// ゲームが持つexeのフォルダのパス（`0x4ACD08`から0x104バイト。ANSI）。読み取れなければ`None`。
    fn exe_dir_box(&mut self) -> Option<Vec<u8>>;
    /// ゲームのプロセスのANSIコードページ。ゲームの`CreateFileA`もこれでパスを読む。
    fn ansi(&self) -> &dyn Ansi;
    /// ANSIのパス`ansi`を保存関数と同じ`CreateFileA`で開くと`file`と同じファイルになるかどうか。
    fn same_file_ansi(&mut self, ansi: &[u8], file: &fs::File) -> Result<bool, String>;
    /// `path`を開いたファイルの番号。開けなければ理由を返す。
    /// ゲームのプロセスの中で開くのでVirtualStoreへの差し替えが有効ならWindowsは差し替え先を開く。
    fn file_id(&mut self, path: &Path) -> Result<FileId, String>;
    fn now(&mut self) -> Timestamp;
    /// 予約の更新時刻を今にする。中身は変えない。
    /// ゲームが同時に開いて保存しようとしても妨げない開き方をする（本物は属性を書く権利だけで開く）。
    fn touch(&mut self, file: &Path) -> Result<(), String>;
}

/// 準備の済んだ予約と準備したときの情報。
#[derive(Debug, Clone)]
struct Prepared {
    info_gen: u32,
    info: MatchInfo,
    date: (u16, u8, u8),
    file: PathBuf,
    /// この準備で新しく作ったフォルダ（既にあったものは`None`）。予約を使わずに消すときに空ならフォルダも消す。
    made_dir: Option<PathBuf>,
    /// このフォルダの何本目か（pack50でテンプレートを使うときだけ）。`{num}`の値になる。
    slot: Option<u16>,
}

/// 作ったばかりの予約。`file`は保存関数へ渡すパスが同じファイルを指すかを検証するまで開いておく。
struct Reserved {
    folder: Option<String>,
    name: String,
    path: PathBuf,
    file: fs::File,
    slot: Option<u16>,
}

/// 番号を使い切ったフォルダの続き（`<名前>_2`, `<名前>_3` …）を探す数の上限。
const BRANCH_LIMIT: u32 = 1000;

/// リプレイ名の長さの上限を決めるための環境。ワーカーのスレッドで読む。ゲームのスレッドでは読まない。
#[derive(Debug, Clone, Default)]
pub struct NameEnv {
    /// Wine / Proton上かどうか。trueなら長さをUTF-8のバイト数でも数える。
    pub wine: bool,
    /// Windowsが書き込みをVirtualStoreへ差し替えることがある場所（Program Filesなど）。
    pub protected_roots: Vec<String>,
    /// `%LOCALAPPDATA%`。VirtualStoreの置き場。
    pub local_app_data: String,
}

/// 保存先の準備と保存の後始末をするワーカー。
/// 使う名前は0バイトのファイルを先に作って確保する。このファイルを予約と呼ぶ。
pub struct Worker {
    pub split: Split,
    /// 起動時の設定にある自分の名前（HELLOと同じく32バイトに切ったもの）。
    /// 対戦では接続したときに送った名前（`MatchInfo::own`）が優先。空のときだけこれを使う。
    /// 観戦者の印の「自分」にはこれを使う。ネット対戦が無効の実行では使わない。
    pub self_name: String,
    /// ネット対戦を有効にした実行かどうか（iniの`[netplay]`が`enable = 1`）。
    /// trueなら相手と接続して名前が分かっている間だけ予約を作る（`may_reserve`）。falseなら`1P vs 2P`の名前で作る。
    pub net_run: bool,
    out: Box<dyn Write + Send>,
    /// 失敗の行などを本ログへも渡す関数。簡潔なログの設定ではワーカーのログを作らないのでこれがないと失敗の理由が残らない。
    problem_sink: Box<dyn Fn(String) + Send>,
    prepared: Option<Prepared>,
    last_skips: ([u32; SKIP_KINDS], [u32; SKIP_KINDS]),
    last_error: Option<String>,
    watch_logged: Watching,
    /// 準備に失敗してから次に試すまでの残りの回数（1回50 ms）。
    backoff: u32,
    saves: u32,
    marks: u32,
    /// ヘッダのチャージ型を直せなかった保存の数。
    charge_failures: u32,
    /// このワーカーが作った予約。古い予約の掃除（`sweep_stale`）で消さないように覚えておく。
    mine: Vec<PathBuf>,
    since_touch: u32,
    touch_error: Option<String>,
    /// 今の`prepare`で作ったフォルダ。準備に失敗したら空のときに消す。
    made_dir: Option<PathBuf>,
    /// 保存の後に付けるファイル名のテンプレート。`None`（既定）なら予約の名前（`th9_udNNNN`）のまま。
    template: Option<Template>,
    /// フォルダごとの次の予約に使う番号の下限。
    /// テンプレートの名前に変えると予約の番号が空く。空いた番号をまた使うと`{num}`が毎回同じになるので使った番号の次から選ぶ。
    /// フォルダを最初に使うときは既にあるファイルの名前から番号を求める。再起動しても続きの番号になる。
    /// テンプレートを使わなければ1のまま。
    ud_floor: HashMap<PathBuf, u16>,
    /// テンプレートの記法が不適切という通知を出したかどうか。1回だけ出す。
    name_notified: bool,
    /// リプレイ名の上限の計算に使う環境。
    pub name_env: NameEnv,
}

/// 準備に失敗した後に待つ回数（50 ms × 40 = 2秒）。
const BACKOFF_STEPS: u32 = 40;

/// 予約を前の実行の残りとみなして消すまでの秒数。更新時刻から数える。
/// ゲームが終わるとワーカーのスレッドも一緒に消えるので使わなかった予約が0バイトのまま残る。
/// 同じPCで動いているもう1つのゲームの予約は消してはいけない。動いているワーカーは`TOUCH_STEPS`ごとに更新時刻を新しくするのでそれより十分長くする。
pub const STALE_RESERVATION_SECS: u64 = 10 * 60;
/// 予約の更新時刻を新しくする間隔（回。50 ms × 1,200 = 60秒）。
pub const TOUCH_STEPS: u32 = 1_200;

/// ファイル名の変更に失敗したときに試し直す回数と間隔。ウイルス対策などがファイルを一瞬開いているだけなら待てば成功する（推定）。
/// 待つのはワーカーのスレッドだけ。ゲームのスレッドでは使わない。
const RENAME_RETRIES: u32 = 3;
const RENAME_RETRY_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// `op`を実行し、失敗したら`wait`だけ待って試し直す。試し直しは最大`retries`回。
fn retry_io(
    retries: u32,
    wait: std::time::Duration,
    mut op: impl FnMut() -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut result = op();
    for _ in 0..retries {
        if result.is_ok() {
            break;
        }
        std::thread::sleep(wait);
        result = op();
    }
    result
}

fn is_ud_reservation_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("th9_ud") && lower.ends_with(".rpy")
}

fn date_of(t: &Timestamp) -> (u16, u8, u8) {
    (t.year, t.month, t.day)
}

fn hex_words(a: &[u32]) -> String {
    a.iter()
        .map(|v| format!("{v:X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// ログに書くファイル名。フォルダの名前には相手の名前が入るので書かない。
fn shown_file(p: &Path) -> String {
    p.file_name()
        .map_or(String::new(), |n| n.to_string_lossy().into_owned())
}

/// ログに書くフォルダ名。保管庫の下のフォルダは名前に相手の名前が入るので伏せる。
fn shown_dir(p: &Path) -> String {
    if p.file_name().is_some_and(|n| n == VAULT_DIR) {
        VAULT_DIR.to_string()
    } else {
        "保存先のフォルダ".to_string()
    }
}

/// 保存したファイルの最終的なパスとログで伏せる名前の範囲（`Worker::rename_saved`の結果）。
struct SavedAs {
    path: PathBuf,
    /// ファイル名の中で`{1Pname}`・`{2Pname}`が入った範囲。テンプレートの名前に変えなかったときは空。
    spans: Vec<NameSpan>,
    /// 長さの上限で切った後に残った文字数。`spans`のうち残った分だけを伏せるのに使う。
    kept: usize,
}

/// 保存成功の行に書く保存先。保管庫の下のフォルダは名前に相手の名前が入るので伏せる。
fn saved_place(dir: &Path) -> String {
    if shown_dir(dir) == VAULT_DIR {
        VAULT_DIR.to_string()
    } else {
        format!("{VAULT_DIR} の下のフォルダ")
    }
}

fn hex_bytes(a: &[u8]) -> String {
    a.iter()
        .map(|v| format!("{v:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn list_names(dir: &Path, dirs: bool) -> Result<Vec<String>, String> {
    let rd = fs::read_dir(dir).map_err(|e| format!("{} 読み込み不能: {e}", shown_dir(dir)))?;
    let mut out = Vec::new();
    for e in rd.flatten() {
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_dir == dirs
            && let Ok(n) = e.file_name().into_string()
        {
            out.push(n);
        }
    }
    Ok(out)
}

impl Worker {
    pub fn new(
        split: Split,
        self_name: String,
        net_run: bool,
        out: Box<dyn Write + Send>,
    ) -> Worker {
        Worker {
            split,
            self_name,
            net_run,
            out,
            problem_sink: Box::new(|_| {}),
            prepared: None,
            last_skips: ([0; SKIP_KINDS], [0; SKIP_KINDS]),
            last_error: None,
            watch_logged: Watching::No,
            backoff: 0,
            saves: 0,
            marks: 0,
            charge_failures: 0,
            mine: Vec::new(),
            since_touch: 0,
            touch_error: None,
            made_dir: None,
            template: None,
            ud_floor: HashMap::new(),
            name_notified: false,
            name_env: NameEnv::default(),
        }
    }

    /// 失敗の行などを渡す先を決める。本物は本ログへ渡す。
    pub fn with_problem_sink(mut self, sink: Box<dyn Fn(String) + Send>) -> Worker {
        self.problem_sink = sink;
        self
    }

    /// `[replay] name`のテンプレートを決める。記法が不適切なら予約の名前のまま保存し、その旨を本ログへ渡す。
    /// 渡す先を使うので`with_problem_sink`の後に呼ぶ。
    pub fn with_name_template(mut self, raw: &str) -> Worker {
        match Template::parse(raw) {
            Ok(t) if t.is_default() => {}
            Ok(t) => self.template = Some(t),
            Err(e) => self.notify_bad_template(&e),
        }
        self
    }

    fn notify_bad_template(&mut self, e: &NameError) {
        if !self.name_notified {
            self.name_notified = true;
            self.notice(format!(
                "リプレイのファイル名: 記法が不適切です（{}）。{DEFAULT_TEMPLATE} で保存します。",
                e.reason()
            ));
        }
    }

    /// 失敗の行をワーカーのログと本ログの両方へ書く。本ログでは先頭に「自動保存: 」を付ける。
    fn problem(&mut self, line: String) {
        let _ = writeln!(self.out, "{line}");
        (self.problem_sink)(format!("自動保存: {line}"));
    }

    /// `problem`と同じ2つのログへ、本ログでも先頭に何も付けずに書く。
    fn notice(&mut self, line: String) {
        let _ = writeln!(self.out, "{line}");
        (self.problem_sink)(line);
    }

    /// ゲームのスレッドが使うのを待っている予約の更新時刻を`TOUCH_STEPS`回ごとに新しくする。ほかのゲームに古い予約とみなされないため。
    fn keep_reservation_fresh(&mut self, h: &Handoff, os: &mut dyn VaultOs) {
        let Some(p) = self.prepared.as_ref() else {
            self.since_touch = 0;
            return;
        };
        if h.state() != ST_READY {
            return;
        }
        self.since_touch += 1;
        if self.since_touch < TOUCH_STEPS {
            return;
        }
        self.since_touch = 0;
        match os.touch(&p.file) {
            Ok(()) => self.touch_error = None,
            Err(why) => {
                if self.touch_error.as_deref() != Some(why.as_str()) {
                    let _ = writeln!(
                        self.out,
                        "準備: 押さえた {} の更新時刻を新しくできない（{why}）",
                        shown_file(&p.file)
                    );
                    self.touch_error = Some(why);
                }
            }
        }
    }

    /// フォルダ`dir`に残っている古い予約を消す。戻り値: (消した名前, 消せなかった数)。
    /// 消すのは次の全部に当てはまるファイルだけ:
    /// - 名前が`th9_ud*.rpy`で0バイト
    /// - 更新時刻から`STALE_RESERVATION_SECS`以上経っている
    /// - このワーカーが作った予約ではない
    /// - 保管庫`root`の中にある
    fn sweep_stale(
        &self,
        dir: &Path,
        root: &Path,
        now: std::time::SystemTime,
    ) -> (Vec<String>, u32) {
        let mut gone = Vec::new();
        let mut failed = 0u32;
        let Ok(rd) = fs::read_dir(dir) else {
            return (gone, failed);
        };
        for e in rd.flatten() {
            // `DirEntry`の種類と大きさはリンクの先のものではない。そのためリンクは消さない。
            let Ok(t) = e.file_type() else { continue };
            let Ok(name) = e.file_name().into_string() else {
                continue;
            };
            if !t.is_file() || !is_ud_reservation_name(&name) {
                continue;
            }
            let Ok(m) = e.metadata() else { continue };
            let old = m
                .modified()
                .ok()
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|age| age.as_secs() >= STALE_RESERVATION_SECS);
            if m.len() != 0 || !old {
                continue;
            }
            let path = dir.join(&name);
            let p = path.to_string_lossy();
            if self
                .mine
                .iter()
                .any(|x| x.to_string_lossy().eq_ignore_ascii_case(&p))
            {
                continue;
            }
            // 消してよいのは保管庫の中だけ。
            if p.eq_ignore_ascii_case(&root.to_string_lossy())
                || !is_same_or_inside(&p, &root.to_string_lossy())
            {
                continue;
            }
            match fs::remove_file(&path) {
                Ok(()) => gone.push(name),
                Err(_) => failed += 1,
            }
        }
        gone.sort();
        (gone, failed)
    }

    /// 今の時刻で`sweep_stale`を実行し、消したものか消せなかったものがあればワーカーのログに書く。
    fn sweep_and_log(&mut self, dir: &Path, root: &Path) {
        let (gone, failed) = self.sweep_stale(dir, root, std::time::SystemTime::now());
        if !gone.is_empty() || failed > 0 {
            let _ = writeln!(
                self.out,
                "準備: {} の、前の走りが残した 0 バイトの予約（{} 分より古い th9_ud*.rpy）を {} 件消した（{}）、消せなかった {} 件",
                shown_dir(dir),
                STALE_RESERVATION_SECS / 60,
                gone.len(),
                gone.join(" "),
                failed
            );
        }
    }

    /// ワーカーのスレッドで50 msごとに呼ぶ。
    /// 1. 保存の記録が出ていれば後始末をする（`finish_save`）
    /// 2. 情報が変わって使えなくなった予約を消す
    /// 3. 待っている予約の更新時刻を新しくする
    /// 4. パスが要るのに予約がなければ作る（`prepare`）
    pub fn step(&mut self, h: &Handoff, os: &mut dyn VaultOs) {
        if h.state() == ST_USED {
            self.finish_save(h, os);
        }
        self.log_skips(h);
        let Some((info_gen, info)) = h.read_info() else {
            return;
        };
        if info.watching != self.watch_logged {
            self.watch_logged = info.watching;
            match info.watching {
                Watching::No => {}
                Watching::WaitingForNames => {
                    let _ = writeln!(
                        self.out,
                        "観戦者の走り: 観戦のマッチの名前をまだ受けていない（受けるまで保存しない）"
                    );
                }
                Watching::Names(_) => {
                    let _ = writeln!(
                        self.out,
                        "観戦者の走り: 観戦のマッチの名前を受けた（名前は記録しない）"
                    );
                }
            }
        }
        let today = date_of(&os.now());
        let may = self.may_reserve(&info);
        if h.state() == ST_READY {
            // 名前などの情報が変わったときと`date`の区切り方で日付が変わったときは予約を消して作り直す。
            // 接続が終わったときも情報が変わるので（`net`がfalse、名前が空）、使わなかった予約はここで消える。
            let stale = self.prepared.as_ref().is_none_or(|p| {
                (p.info_gen != info_gen && p.info != info)
                    || (self.split == Split::Date && p.date != today)
            });
            if stale && h.cas(ST_READY, ST_PREPARING) {
                self.release_reservation(if may {
                    "情報が変わった"
                } else {
                    "ネットワークの実行で、接続が終わった（相手の名前が無い）"
                });
                h.state.store(ST_EMPTY, Ordering::Release);
            }
        }
        self.keep_reservation_fresh(h, os);
        // ネット対戦を有効にした実行で接続していない間は予約を作らない。
        // 接続が終わった後にも`want`が立つことがあり、作ると`1P vs 2P`のフォルダに0バイトの予約が残る。
        if h.state() == ST_EMPTY && h.wanted() && may {
            if self.backoff > 0 {
                self.backoff -= 1;
                return;
            }
            if !h.cas(ST_EMPTY, ST_PREPARING) {
                return;
            }
            match self.prepare(h, os, info_gen, info, today) {
                Ok(()) => {
                    self.last_error = None;
                    h.state.store(ST_READY, Ordering::Release);
                }
                Err(why) => {
                    h.note_outcome(Outcome::PrepFailed);
                    if self.last_error.as_deref() != Some(why.as_str()) {
                        self.problem(format!("準備: 不可（{why}）。2 秒ごとに試し直します。"));
                        self.last_error = Some(why);
                    }
                    self.backoff = BACKOFF_STEPS;
                    h.state.store(ST_EMPTY, Ordering::Release);
                }
            }
        }
    }

    /// この情報で予約を作ってよいかどうか。
    /// - 観戦者: 観戦しているマッチの2人の名前が届いていればよい
    /// - ネット対戦を有効にした実行: 相手と接続していて名前が分かっていればよい。接続していない間のマッチは保管庫に残さない
    /// - それ以外: いつでもよい
    fn may_reserve(&self, info: &MatchInfo) -> bool {
        match info.watching {
            Watching::Names(_) => true,
            Watching::WaitingForNames => false,
            Watching::No => !self.net_run || (info.net && !info.peer.as_str().is_empty()),
        }
    }

    /// 戻り値: (自分の名前, 相手の名前)。接続していなければ「1P」と「2P」。観戦者では使わない。
    /// 自分の名前は接続したときに送ったもの。空なら起動時の設定の名前。
    fn names(&self, info: &MatchInfo) -> (String, String) {
        if info.net {
            let own = match info.own.as_str() {
                "" => self.self_name.clone(),
                n => n.to_string(),
            };
            (own, info.peer.as_str().to_string())
        } else {
            (STANDALONE_P1.to_string(), STANDALONE_P2.to_string())
        }
    }

    /// 戻り値: (1Pの名前, 2Pの名前)。`peer`の区切り方のフォルダ名`<1P> vs <2P>`に使う。
    /// 対戦した人は自分のサイドに合わせて並べる。観戦者は`Name`の記録で受けた並びのまま。
    fn pair(&self, info: &MatchInfo) -> (String, String) {
        if let Watching::Names([a, b]) = info.watching {
            return (a.as_str().to_string(), b.as_str().to_string());
        }
        let (me, peer) = self.names(info);
        match info.seat {
            Seat::P1 => (me, peer),
            Seat::P2 => (peer, me),
        }
    }

    /// 予約を作る（`prepare_in`）。失敗したら途中で作ったフォルダを空のときに消す。
    fn prepare(
        &mut self,
        h: &Handoff,
        os: &mut dyn VaultOs,
        info_gen: u32,
        info: MatchInfo,
        today: (u16, u8, u8),
    ) -> Result<(), String> {
        self.made_dir = None;
        let r = self.prepare_in(h, os, info_gen, info, today);
        if let Some(d) = self.made_dir.take()
            && r.is_err()
        {
            let _ = fs::remove_dir(d);
        }
        r
    }

    /// 区切り方に合うフォルダを選んで予約を1つ作る。フォルダがいっぱいなら続きのフォルダへ進む。
    /// - `peer` / `date` / `flat`: `th9_ud0001`〜`th9_ud9999`を使い切ったら同じ名前に`_2`, `_3` … を付けたフォルダ
    /// - `pack50`: 最後のフォルダが満杯なら次の番号のフォルダ。9999の次は`9999_2`
    fn choose_and_reserve(
        &mut self,
        ansi: &dyn Ansi,
        exe_dir: &Path,
        root: &Path,
        names: (&str, &str),
        stamp: &Timestamp,
    ) -> Result<Reserved, String> {
        let base = match vault::folder_for(ansi, self.split, names.0, names.1, stamp) {
            Folder::Root => None,
            Folder::Sub(s) => Some(s),
            Folder::Pack50 => {
                fs::create_dir_all(root)
                    .map_err(|e| format!("{} の作成不能: {e}", shown_dir(root)))?;
                let last = vault::pack50_last(&list_names(root, true)?);
                // 残っている古い予約を1本と数えないよう先に消してから数える。
                let in_last = match last {
                    Some(f) => {
                        let dir = root.join(f.name());
                        self.sweep_and_log(&dir, root);
                        list_names(&dir, false).unwrap_or_default()
                    }
                    None => Vec::new(),
                };
                let (folder, fixed_file, slot) = if self.template.is_some() {
                    let (f, slot) = vault::pack50_counted_next(last, &in_last);
                    (f.name(), None, Some(slot))
                } else {
                    let (f, file) = vault::pack50_next_in(last, &in_last);
                    (f.name(), Some(file), None)
                };
                return self
                    .reserve_in(exe_dir, root, Some(folder), fixed_file, slot)?
                    .ok_or_else(|| "pack50 のフォルダに空いている名前がありません".to_string());
            }
        };
        // 続きのフォルダへ進むのは`{num}`を使うとき（既定の名前を含む）だけ。`{num}`がなければ名前を変えるたびに予約の番号が空くので使い切ることを考えない。
        let branches = self.template.as_ref().is_none_or(Template::has_num);
        for k in 1..=if branches { BRANCH_LIMIT } else { 1 } {
            let folder = vault::branch_name(base.as_deref(), k);
            if let Some(r) = self.reserve_in(exe_dir, root, folder, None, None)? {
                return Ok(r);
            }
        }
        Err(if branches {
            format!("th9_ud9999.rpy まで使用済みのフォルダが {BRANCH_LIMIT} 個続いています")
        } else {
            "th9_ud9999.rpy まで使用済みです".to_string()
        })
    }

    /// `folder`に予約を作る。番号を使い切っていれば`Ok(None)`。
    /// `fixed_file`: 使う名前。`None`なら空いている`th9_udNNNN`を使う
    /// `slot`: pack50でテンプレートを使うときの`{num}`の値。このとき予約の番号は`{num}`にならないので下限を既にある名前から求めない
    fn reserve_in(
        &mut self,
        exe_dir: &Path,
        root: &Path,
        folder: Option<String>,
        fixed_file: Option<String>,
        slot: Option<u16>,
    ) -> Result<Option<Reserved>, String> {
        if let Some(f) = &folder
            && !autosave::is_single_part(f)
        {
            return Err("フォルダ名が 1 つの要素ではありません".to_string());
        }
        let dir = match &folder {
            Some(f) => root.join(f),
            None => root.to_path_buf(),
        };
        // 書いてよいのは保管庫の中だけ。
        if !is_same_or_inside(&dir.to_string_lossy(), &root.to_string_lossy())
            || !is_same_or_inside(&root.to_string_lossy(), &exe_dir.to_string_lossy())
        {
            return Err(format!("{} が保管庫の中ではありません", shown_dir(&dir)));
        }
        let existed = dir.is_dir();
        fs::create_dir_all(&dir).map_err(|e| format!("{} の作成不能: {e}", shown_dir(&dir)))?;
        if !existed && folder.is_some() {
            self.made_dir = Some(dir.clone());
        }
        // 前の実行が残した予約を先に消す。残すと番号が1つずつ飛び、0バイトのファイルが溜まる。
        self.sweep_and_log(&dir, root);
        // 選んだ名前のファイルをほかのゲームが先に作っていたら選び直す。
        for _ in 0..5 {
            let name = match &fixed_file {
                Some(f) => f.clone(),
                None => {
                    let names = list_names(&dir, false)?;
                    // 起動してから初めて使うフォルダでは既にあるファイルの最大の`{num}`の次から始める。
                    if !self.ud_floor.contains_key(&dir) {
                        let start = match (&self.template, slot) {
                            (Some(t), None) => t.next_floor(&names, Some(&self.limit_for(&dir))),
                            _ => None,
                        };
                        self.ud_floor.insert(dir.clone(), start.unwrap_or(1));
                    }
                    let floor = self.ud_floor.get(&dir).copied().unwrap_or(1);
                    // `{num}`を使うテンプレートでは下限より後ろに空きがなければ続きのフォルダへ進む。空いている小さい番号に戻ると同じ`{num}`をまた使うことになる。
                    let numbered =
                        slot.is_none() && self.template.as_ref().is_some_and(Template::has_num);
                    let next = vault::next_ud_name_from(&names, floor).or_else(|| {
                        if numbered {
                            None
                        } else {
                            vault::next_ud_name(&names)
                        }
                    });
                    let Some(n) = next else {
                        return Ok(None);
                    };
                    n
                }
            };
            let path = dir.join(&name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    self.mine.push(path.clone());
                    return Ok(Some(Reserved {
                        folder,
                        name,
                        path,
                        file,
                        slot,
                    }));
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists && fixed_file.is_none() => {
                    continue;
                }
                Err(e) => return Err(format!("{} を確保できません: {e}", shown_file(&path))),
            }
        }
        Err("空いている名前を確保できません（5 回）".to_string())
    }

    /// 予約を作り、保存関数へ渡すANSIのパスを`h`に書く。
    /// 書く前に、そのパスを保存関数と同じ開き方で開いて予約と同じファイルになるかを検証する。違えば予約を消して失敗にする。
    fn prepare_in(
        &mut self,
        h: &Handoff,
        os: &mut dyn VaultOs,
        info_gen: u32,
        info: MatchInfo,
        today: (u16, u8, u8),
    ) -> Result<(), String> {
        let bx = os
            .exe_dir_box()
            .ok_or("ゲームの exe のフォルダ（0x4ACD08）が読み取り不能")?;
        let exe = exe_dir_of(&bx, os.ansi())
            .map_err(|e| format!("ゲームの exe のフォルダの形式が不正（{e:?}）"))?
            .to_vec();
        let exe_str = os
            .ansi()
            .decode(&exe[..exe.len() - 1])
            .ok_or("exe のフォルダが ANSI コードページで読み取り不能")?;
        let exe_dir = PathBuf::from(&exe_str);
        let root = exe_dir.join(VAULT_DIR);
        let (p1, p2) = self.pair(&info);
        let now = os.now();
        let stamp = Timestamp {
            year: today.0,
            month: today.1,
            day: today.2,
            ..now
        };
        let Reserved {
            folder,
            name,
            path,
            file,
            slot,
        } = self.choose_and_reserve(os.ansi(), &exe_dir, &root, (&p1, &p2), &stamp)?;
        let give_up = |why: String| {
            let _ = fs::remove_file(&path);
            Err(why)
        };
        let ansi = match autosave::ansi_vault_path(os.ansi(), &exe, folder.as_deref(), &name) {
            Ok(a) => a,
            Err(e) => return give_up(format!("保存関数へ渡すパスを作成できません（{e:?}）")),
        };
        match os.same_file_ansi(&ansi, &file) {
            Ok(true) => {}
            Ok(false) => {
                return give_up(format!(
                    "ANSI のパス（{} バイト）で開くと、確保した {} と別のファイルになります",
                    ansi.len(),
                    shown_file(&path)
                ));
            }
            Err(e) => return give_up(format!("ANSI のパスを開けません（{e}）")),
        }
        drop(file);
        if !h.put_path(&ansi) {
            return give_up("パスが入れ物に収まりません".to_string());
        }
        let _ = writeln!(
            self.out,
            "準備: {}（ANSI で {} バイト。CreateFileA の経路で同じファイルと確かめた）",
            shown_file(&path),
            ansi.len()
        );
        self.prepared = Some(Prepared {
            info_gen,
            info,
            date: today,
            file: path,
            made_dir: self.made_dir.take(),
            slot,
        });
        self.since_touch = 0;
        Ok(())
    }

    /// 使わなくなった予約を消す。消すのは0バイトのままのときだけ。保存済みのファイルは残す。
    fn release_reservation(&mut self, why: &str) {
        if let Some(p) = self.prepared.take() {
            if fs::metadata(&p.file).is_ok_and(|m| m.len() == 0) {
                let _ = fs::remove_file(&p.file);
                let _ = writeln!(self.out, "準備: {why}ので {} を放した", shown_file(&p.file));
            }
            // 予約のために作ったフォルダも消す。残すと相手の名前が変わるたびに空のフォルダが増える。空でなければ消えない。
            if let Some(d) = &p.made_dir {
                let _ = fs::remove_dir(d);
            }
        }
    }

    /// 保存の記録を読んで後始末する。保存できていれば印を足し、テンプレートの名前に変える。
    /// 保存関数を呼ばなかったときとファイルが0バイトのときは`ST_READY`に戻して同じ予約を次にも使う。
    fn finish_save(&mut self, h: &Handoff, os: &mut dyn VaultOs) {
        let Some(r) = h.read_record() else {
            self.problem("★ 保存の記録の読み取り不能（結果の番号が範囲の外）".to_string());
            h.state.store(ST_READY, Ordering::Release);
            return;
        };
        self.saves += 1;
        self.log_record(&r, h.attempts());
        let Some(p) = self.prepared.clone() else {
            self.problem("★ 準備のデータが無いのに、保存の記録が来ました。".to_string());
            h.state.store(ST_EMPTY, Ordering::Release);
            return;
        };
        if !r.called {
            h.note_outcome(Outcome::NotCalled);
            h.state.store(ST_READY, Ordering::Release);
            return;
        }
        let len = fs::metadata(&p.file).map(|m| m.len()).unwrap_or(0);
        if len == 0 {
            h.note_outcome(Outcome::EmptyFile);
            self.problem(format!(
                "★ ゲームが {} に書きませんでした（0 バイト。開けなかった見込み）。同じ名前を次にも使います。",
                shown_file(&p.file)
            ));
            h.state.store(ST_READY, Ordering::Release);
            return;
        }
        let summary = h.read_summary();
        let mark = self.mark_of(&p.info, &r, &summary);
        match self.append_mark(&p.file, &mark) {
            Ok(n) => {
                self.marks += 1;
                h.note_outcome(Outcome::Saved);
                let _ = writeln!(
                    self.out,
                    "印: {}（{len} バイト）の末尾に {n} バイトを足した（result = {:?}、ラウンドの記録 {} 件・捨てた {} 件）",
                    shown_file(&p.file),
                    r.result,
                    summary.rounds.iter().map_while(|b| *b).count(),
                    summary.rounds_dropped
                );
                let saved = self.rename_saved(&p.file, r.at, p.slot);
                self.log_saved(&saved, os);
            }
            Err(why) => {
                h.note_outcome(Outcome::MarkFailed);
                self.problem(format!("★ 印の追加不能（{why}）: {}", shown_file(&p.file)));
            }
        }
        self.prepared = None;
        h.state.store(ST_EMPTY, Ordering::Release);
    }

    /// 保存成功の行を本ログへ出す。利用者のログから保存先が分かるようWindowsがVirtualStoreへ差し替えたかどうかも調べて書く。
    fn log_saved(&mut self, saved: &SavedAs, os: &mut dyn VaultOs) {
        let (Some(dir), Some(name)) = (
            saved.path.parent(),
            saved
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned()),
        ) else {
            return;
        };
        let shown = mask_spans(&name, &saved.spans, saved.kept);
        let copy = virtual_copy(
            &saved.path.to_string_lossy(),
            &self.name_env.local_app_data,
            |v| Path::new(v).try_exists().ok(),
            |v| Some(os.file_id(&saved.path).ok()? == os.file_id(Path::new(v)).ok()?),
        );
        self.notice(saved_line(&shown, &saved_place(dir), copy));
    }

    /// 保存先のフォルダ`dir`のリプレイ名の上限。
    fn limit_for(&self, dir: &Path) -> NameLimit {
        let dir_text = dir.to_string_lossy();
        let virtual_dir = virtual_store_dir(
            &dir_text,
            &self.name_env.protected_roots,
            &self.name_env.local_app_data,
        );
        name_limit(&dir_text, virtual_dir.as_deref(), self.name_env.wine)
    }

    /// 印を足し終えたファイルをテンプレートの名前に変える。戻り値: 最終的なパス。
    /// テンプレートがないとき（既定）と名前を変えられないときは予約の名前のまま。
    /// Windowsの`rename`は既存のファイルを上書きする。別のファイルを消さないように変える先の名前を`create_new`で確保してから置き換える。もう1つのゲームが同時に同じ名前を使うときも守れる。
    fn rename_saved(&mut self, file: &Path, at: Timestamp, slot: Option<u16>) -> SavedAs {
        let plain = SavedAs {
            path: file.to_path_buf(),
            spans: Vec::new(),
            kept: 0,
        };
        let Some(tpl) = self.template.clone() else {
            return plain;
        };
        let (Some(dir), Some(name)) = (file.parent(), file.file_name().and_then(|n| n.to_str()))
        else {
            return plain;
        };
        let Some(reserved_num) = vault::ud_number(name) else {
            return plain;
        };
        let limit = self.limit_for(dir);
        self.notice(limit.describe());
        let num = slot.unwrap_or(reserved_num);
        let file_facts = if tpl.needs_file() {
            match fs::read(file) {
                Ok(b) => Some(replay_name::read_file_facts(&b)),
                Err(e) => {
                    self.problem(format!(
                        "リプレイのファイル名: {} を読めません（{e}）。名前は変えません。",
                        shown_file(file)
                    ));
                    return plain;
                }
            }
        } else {
            None
        };
        let facts = Facts {
            num,
            at,
            file: file_facts,
        };
        let (fitted, spans) = match tpl
            .expand_spans(&facts)
            .map_err(FitError::Name)
            .and_then(|(b, spans)| fit(&b, &limit).map(|f| (f, spans)))
        {
            Ok(f) => f,
            // 保存先のフォルダが長すぎて切っても使える名前にならない。
            Err(e @ FitError::TooNarrow { .. }) => {
                self.notice(format!(
                    "リプレイ名: {}。{DEFAULT_TEMPLATE} で保存します。",
                    e.reason()
                ));
                return plain;
            }
            // 展開した名前が使えない（読み取れない値・Windowsの予約名）。この保存だけの問題。テンプレートの記法の誤りは`with_name_template`が知らせる。
            Err(e) => {
                self.problem(format!(
                    "リプレイのファイル名: {}。{} の名前は変えません。",
                    e.reason(),
                    shown_file(file)
                ));
                return plain;
            }
        };
        if let Some(line) = fitted.describe() {
            self.notice(line);
        }
        let base = fitted.name;
        let kept = base.chars().count();
        // ログでは1P・2Pの名前を伏せる。
        let hide = |n: &str| mask_spans(n, &spans, kept);
        for k in 1..=DUP_LIMIT {
            let cand = candidate_file(&base, k);
            if cand.eq_ignore_ascii_case(name) {
                return plain;
            }
            let dst = dir.join(&cand);
            match OpenOptions::new().write(true).create_new(true).open(&dst) {
                Ok(f) => {
                    drop(f);
                    match retry_io(RENAME_RETRIES, RENAME_RETRY_WAIT, || fs::rename(file, &dst)) {
                        Ok(()) => {
                            self.ud_floor
                                .insert(dir.to_path_buf(), reserved_num.saturating_add(1));
                            let shown = hide(&cand);
                            let _ = writeln!(self.out, "名前: {name} を {shown} に変えた");
                            return SavedAs {
                                path: dst,
                                spans,
                                kept,
                            };
                        }
                        Err(e) => {
                            let _ = fs::remove_file(&dst);
                            self.problem(format!(
                                "リプレイのファイル名: {name} を {} に変えられません（{e}）。",
                                hide(&cand)
                            ));
                        }
                    }
                    return plain;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => {
                    self.problem(format!(
                        "リプレイのファイル名: {} を作れません（{e}）。名前は変えません。",
                        hide(&cand)
                    ));
                    return plain;
                }
            }
        }
        self.problem(format!(
            "リプレイのファイル名: {} の重複が {DUP_LIMIT} 件を越えました。名前は変えません。",
            hide(&base)
        ));
        plain
    }

    /// 保存の記録とマッチの記録から印を作る。
    /// 観戦者の印は`role=watch`で1P・2Pの名前を持つ。`self` = 観戦した人の名前、`peer` = 空、`side` = 1、結果 = 1Pから見たもの、`lat`・`ping` = 0
    /// ネット対戦でなければ同期方式・通信の要約・何マッチ目かは付かない。
    fn mark_of(&self, info: &MatchInfo, r: &SaveRecord, summary: &MatchSummary) -> Mark {
        let mut detail = summary.detail(BUILD_NUMBER);
        // 印に書くのはヘッダへ書けた値だけ。書けなかったときは項目ごと出さない。
        if let ChargeSync::Written { p1, p2 } = r.charge {
            detail.charge = Some([p1, p2]);
        }
        let detail = Some(detail);
        if let Watching::Names([a, b]) = info.watching {
            return Mark {
                peer: String::new(),
                self_name: self.self_name.clone(),
                side: Side::P1,
                lat: 0,
                ping_ms: 0,
                result: r.result,
                at: r.at,
                role: MarkRole::Watch {
                    p1: a.as_str().to_string(),
                    p2: b.as_str().to_string(),
                },
                detail,
            };
        }
        let (me, peer) = self.names(info);
        Mark {
            peer,
            self_name: me,
            side: r.side,
            lat: r.lat,
            ping_ms: r.ping_ms,
            result: r.result,
            at: r.at,
            role: MarkRole::Play,
            detail,
        }
    }

    /// ファイルの末尾に印を足す。読み戻して元の中身が変わっていないことと同じ印が読めることを検証する。戻り値: 足したバイト数。
    fn append_mark(&mut self, file: &Path, mark: &Mark) -> Result<usize, String> {
        let bytes = fs::read(file).map_err(|e| format!("読み込み不能: {e}"))?;
        let chunk = replay::chunk_to_append(&bytes, mark).map_err(|e| format!("{e:?}"))?;
        let mut f = OpenOptions::new()
            .append(true)
            .open(file)
            .map_err(|e| format!("追記するファイルを開けません: {e}"))?;
        f.write_all(&chunk)
            .map_err(|e| format!("書き込み不能: {e}"))?;
        drop(f);
        let back = fs::read(file).map_err(|e| format!("読み戻し不能: {e}"))?;
        match replay::read_back(&bytes, &chunk, &back) {
            Some(MarkRead::Found(m)) if &m == mark => Ok(chunk.len()),
            other => Err(format!("読み戻した内容が追記の前後と不一致（{other:?}）")),
        }
    }

    fn log_record(&mut self, r: &SaveRecord, attempts: u32) {
        let kind = match r.kind {
            SaveKind::MenuShown => "マッチの終わりのメニュー".to_string(),
            SaveKind::Leaving { menu_seen } => format!(
                "場面 2 を抜ける tick（保険。メニューを{}）",
                if menu_seen {
                    "見た"
                } else {
                    "見ていない"
                }
            ),
        };
        let t = &r.at;
        let _ = writeln!(
            self.out,
            "保存 {}（ゲームのスレッドの試み {attempts} 回目）: 訳 = {kind}、呼んだ = {}、所要 = {} µs、結果 = {:?}、席 = {:?}、lat = {}、ping = {} ms、名前 = {:02}:{:02}:{:02}、ReplayManager = 0x{:08X}、勝ち数 1P/2P/要る数 = {}/{}/{}",
            self.saves,
            if r.called {
                "はい"
            } else {
                "いいえ（越える見込み）"
            },
            r.duration_us,
            r.result,
            r.side,
            r.lat,
            r.ping_ms,
            t.hour,
            t.minute,
            t.second,
            r.manager,
            r.wins[0],
            r.wins[1],
            r.wins[2],
        );
        self.log_charge(r.charge);
        let _ = writeln!(
            self.out,
            "  乱数: 前 [{}] / 呼んだ後 [{}] / 戻した後 [{}]（前と同じ = {}）",
            hex_bytes(&r.rng[0]),
            hex_bytes(&r.rng[1]),
            hex_bytes(&r.rng[2]),
            if r.rng_restored {
                "はい"
            } else {
                "★いいえ"
            }
        );
        let before = game_estimate(r.base, &r.seen, &r.chunks);
        let _ = writeln!(
            self.out,
            "  見積もり: 初めの値 0x{:X}、ゲームが読む 10 ワード（書く前）[{}]、書く前のゲームの見積もり 0x{before:X}、本当の印 [{}]、書いた 10 ワード（読み戻し）[{}]、チャンクの数 [{}]、書いた後のゲームの見積もり 0x{:X}、要る上限 0x{:X}（{}）",
            r.base,
            hex_words(&r.seen),
            hex_words(&r.real),
            hex_words(&r.written),
            hex_words(&r.chunks),
            r.game_est,
            r.need,
            if r.game_est < r.need {
                "★足りない"
            } else {
                "足りる"
            }
        );
        // 次のどれかに当てはまれば食い違いとして書く:
        // - トランポリン（アセンブリ）の見積もりが、同じ式をRustで計算した値と違う
        // - 読み戻した10ワードが本当の印と違う。書く位置か読み戻しが誤っている
        // - 初めの値が1.50aの値と違う。th09saverpyfixなどで書き換えたexe
        let mirror = game_estimate(r.base, &r.written, &r.chunks);
        if mirror != r.game_est || r.written != r.real || r.base != SAVE_EST_BASE {
            let _ = writeln!(
                self.out,
                "  ★ 見積もりの食い違い: トランポリン 0x{:X} / Rust の式 0x{mirror:X}、書いた 10 ワードが本当の印と{}、初めの値 0x{:X}（1.50a の素の値は 0x{SAVE_EST_BASE:X}）",
                r.game_est,
                if r.written == r.real {
                    "同じ"
                } else {
                    "★違う"
                },
                r.base
            );
        }
    }

    /// ヘッダのチャージ型を直した結果を書く。直せなかったときは回数を数え、★を付けて理由を書く。
    fn log_charge(&mut self, c: ChargeSync) {
        let why = match c {
            ChargeSync::Written { p1, p2 } => {
                let _ = writeln!(
                    self.out,
                    "  見出しのチャージ型: 1P = {p1} / 2P = {p2} を設定の写しから見出し（+0x{REPLAY_HEADER_CHARGE:X} / +0x{:X}）へ書いた",
                    REPLAY_HEADER_CHARGE + 1
                );
                return;
            }
            ChargeSync::NotTried => "試みていない",
            ChargeSync::NoCopy => "設定の写しのポインタが 0 か読めない",
            ChargeSync::NoHeader => "見出しのポインタが 0 か読めない",
            ChargeSync::CopyUnreadable => "設定の写しの中のチャージ型が読めない",
            ChargeSync::WriteFailed => "見出しへ書けなかった",
        };
        self.charge_failures += 1;
        let _ = writeln!(
            self.out,
            "  ★ 見出しのチャージ型を合わせられなかった（{why}。この実行で {} 回目）。見出しは手元の cfg の値のまま",
            self.charge_failures
        );
    }

    fn log_skips(&mut self, h: &Handoff) {
        let now = h.skip_counts();
        if now == self.last_skips {
            return;
        }
        for (label, cur, prev) in [
            ("呼ばなかった", &now.0, &self.last_skips.0),
            ("次の tick にもう 1 回", &now.1, &self.last_skips.1),
        ] {
            for i in 0..SKIP_KINDS {
                if cur[i] != prev[i] {
                    let _ = writeln!(self.out, "{label}: {}（累計 {} 回）", SKIP_NAMES[i], cur[i]);
                }
            }
        }
        self.last_skips = now;
    }

    #[cfg(test)]
    pub fn counts(&self) -> (u32, u32) {
        (self.saves, self.marks)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    pub(crate) use crate::test_dir::temp_dir;
    #[cfg(dev_assets)]
    use crate::th09_addr::{
        EXE_DIR, GAME_MODE, LOADING, MATCH_END_MENU, MENU_SAVE_EST_LOOP, P1_WINS, P2_WINS,
        REPLAY_HEADER_PTR, REPLAY_HEADER_STAGE_FLAGS, REPLAY_MANAGER_PTR, REPLAY_MODE,
        REPLAY_NODE_NEXT, REPLAY_SAVE_FN, REPLAY_SAVE_FRAME_SHIFT, REPLAY_SAVE_SIG,
        REPLAY_STAGE_NODES, REPLAY_STAGE_STRIDE, ROUNDS_REQUIRED, SAVE_EST_BASE_SITE,
        SAVE_EST_FLAGS_EBP,
    };
    use crate::th09_addr::{EXE_DIR_LEN, SAVE_EST_BASE};
    use higanr_core::ansi::EncodingAnsi;
    use higanr_core::autosave::NAME_LEN;
    use higanr_core::replay_detail::{SyncKind, Winner};
    use std::sync::{Arc, Mutex};

    pub(crate) struct FakeGame {
        pub cur: u32,
        pub req: u32,
        pub menu: u8,
        pub loading: u32,
        pub mode: u32,
        pub rm: u32,
        pub replay_mode: Option<u32>,
        /// `replay_mode`を読まれた回数。
        pub mode_reads: u32,
        pub ident: Option<crate::replay_watch::HeaderIdent>,
        pub sig_ok: bool,
        pub est: Option<EstimateReal>,
        pub seen: [u32; STAGES],
        pub wins: [u32; 3],
        pub rng: [u8; RNG_BYTES],
        pub calls: u32,
        pub names: Vec<[u8; NAME_BUF]>,
        pub paths: Vec<u32>,
        pub time: Timestamp,
        pub clock: u64,
        /// ラウンドの記録の材料: `completed_rounds`・`round_frames`・サイドのブロック・UTCの秒・境目を読んだ回数。
        pub completed: u32,
        pub round_frames: u32,
        pub sides: [Option<SideSnap>; 2],
        pub utc: u64,
        pub boundary_reads: u32,
        /// `sync_header_charge`が返す値・呼ばれた回数・保存関数より先に呼ばれていたかどうか。
        pub charge: ChargeSync,
        pub syncs: u32,
        pub synced_at_call: Option<bool>,
    }

    impl Default for FakeGame {
        fn default() -> Self {
            FakeGame {
                cur: SCENE_MATCH,
                req: SCENE_MATCH,
                menu: 0,
                loading: 0,
                mode: GAME_MODE_MATCH,
                rm: 0x0123_4560,
                replay_mode: Some(0),
                mode_reads: 0,
                ident: None,
                sig_ok: true,
                est: Some(EstimateReal {
                    base: SAVE_EST_BASE,
                    flags: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0x1EC],
                    chunks: [1; STAGES],
                }),
                seen: [0; STAGES],
                wins: [0, 2, 2],
                rng: [0x11, 0x22, 0, 0, 0, 0, 0, 0, 0x33, 0x44, 0x55, 0x66],
                calls: 0,
                names: Vec::new(),
                paths: Vec::new(),
                time: Timestamp {
                    year: 2026,
                    month: 9,
                    day: 28,
                    hour: 7,
                    minute: 8,
                    second: 9,
                },
                clock: 1_000,
                completed: 0,
                round_frames: 0,
                sides: [None; 2],
                utc: 1_790_000_000,
                boundary_reads: 0,
                charge: ChargeSync::Written { p1: 1, p2: 0 },
                syncs: 0,
                synced_at_call: None,
            }
        }
    }

    impl SaveIo for FakeGame {
        fn scenes(&mut self) -> (u32, u32) {
            (self.cur, self.req)
        }
        fn menu_flag(&mut self) -> u8 {
            self.menu
        }
        fn loading(&mut self) -> u32 {
            self.loading
        }
        fn game_mode(&mut self) -> u32 {
            self.mode
        }
        fn replay_manager(&mut self) -> u32 {
            self.rm
        }
        fn replay_mode(&mut self, _rm: u32) -> Option<u32> {
            self.mode_reads += 1;
            self.replay_mode
        }
        fn replay_ident(&mut self, _rm: u32) -> Option<crate::replay_watch::HeaderIdent> {
            self.ident
        }
        fn signature_ok(&mut self) -> bool {
            self.sig_ok
        }
        fn estimate_real(&mut self, _rm: u32) -> Option<EstimateReal> {
            self.est
        }
        fn wins(&mut self) -> [u32; 3] {
            self.wins
        }
        fn read_rng(&mut self) -> [u8; RNG_BYTES] {
            self.rng
        }
        fn write_rng(&mut self, v: &[u8; RNG_BYTES]) {
            self.rng = *v;
        }
        fn local_time(&mut self) -> Timestamp {
            self.time
        }
        fn now_us(&mut self) -> u64 {
            self.clock += 700;
            self.clock
        }
        fn unix_secs(&mut self) -> u64 {
            self.utc
        }
        fn completed_rounds(&mut self) -> u32 {
            self.completed
        }
        fn read_boundary(&mut self) -> Boundary {
            self.boundary_reads += 1;
            Boundary {
                frames: self.round_frames,
                wins: [self.wins[0], self.wins[1]],
                side: self.sides,
            }
        }
        fn sync_header_charge(&mut self, _rm: u32) -> ChargeSync {
            self.syncs += 1;
            self.charge
        }
        fn call_save(
            &mut self,
            _rm: u32,
            path_addr: u32,
            name: &[u8; NAME_BUF],
            est: &EstimateReal,
            need: u32,
        ) -> CallOut {
            self.synced_at_call = Some(self.syncs > 0);
            // 本物のトランポリンと同じ手順。本当の印を書いた後の10ワードで見積もり、`seen`には書く前の値を返す。
            let written = est.flags;
            let game_est = game_estimate(est.base, &written, &est.chunks);
            if game_est < need {
                return CallOut {
                    called: false,
                    seen: self.seen,
                    written,
                    game_est,
                };
            }
            self.calls += 1;
            self.names.push(*name);
            self.paths.push(path_addr);
            // 本物の保存関数は乱数を3回使う。状態が変わり、`+4`の抽選回数が3増える。
            self.rng[0] ^= 0x5A;
            self.rng[4] = self.rng[4].wrapping_add(3);
            CallOut {
                called: true,
                seen: self.seen,
                written,
                game_est,
            }
        }
    }

    pub(crate) fn ready(h: &Handoff) {
        h.state.store(ST_EMPTY, Ordering::SeqCst);
        assert!(h.cas(ST_EMPTY, ST_PREPARING));
        assert!(h.put_path(b"C:\\G/Replay_HiganRTool\\x\\th9_ud0001.rpy"));
        h.state.store(ST_READY, Ordering::SeqCst);
    }

    fn menu_ticks(d: &mut Driver, h: &Handoff, g: &mut FakeGame, n: u32) -> Vec<Attempt> {
        g.menu = 1;
        (0..n).filter_map(|_| d.tick(h, g, None)).collect()
    }

    #[test]
    fn signature_mismatch_means_no_call() {
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame {
            sig_ok: false,
            ..FakeGame::default()
        };
        let a = menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS + 10);
        assert_eq!(a, vec![Attempt::Skipped(Skip::Signature)]);
        assert_eq!(g.calls, 0);
        assert_eq!(h.state(), ST_READY, "パスを取った");
        g.req = 10;
        d.tick(&h, &mut g, None);
        g.req = SCENE_MATCH;
        g.sig_ok = true;
        let a = menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS);
        assert_eq!(a, vec![Attempt::Skipped(Skip::Disabled)]);
        assert_eq!(g.calls, 0);
        assert_eq!(h.skip_counts().0[Skip::Signature as usize], 1);
        let mut d = Driver::new();
        let a = menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS);
        assert_eq!(a, vec![Attempt::Recorded]);
        assert_eq!(g.calls, 1);
    }

    #[test]
    fn the_header_charge_is_synced_right_before_the_call_and_only_when_calling() {
        let h = Handoff::new();
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        // パスの準備が済んでいない間は保存を試みてもヘッダを書き換えない。
        let a = menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS);
        assert_eq!(a, vec![Attempt::Retry(Skip::NotReady)]);
        assert_eq!((g.syncs, g.synced_at_call), (0, None));
        ready(&h);
        let a = menu_ticks(&mut d, &h, &mut g, 1);
        assert_eq!(a, vec![Attempt::Recorded]);
        assert_eq!((g.syncs, g.synced_at_call), (1, Some(true)));
        let r = h.read_record().unwrap();
        assert_eq!(r.charge, ChargeSync::Written { p1: 1, p2: 0 });
    }

    #[test]
    fn the_mark_keeps_the_charge_that_was_written_and_a_failure_is_counted() {
        for (charge, want, failed) in [
            (ChargeSync::Written { p1: 1, p2: 0 }, Some([1, 0]), false),
            (ChargeSync::Written { p1: 0, p2: 1 }, Some([0, 1]), false),
            (ChargeSync::NoCopy, None, true),
            (ChargeSync::NoHeader, None, true),
            (ChargeSync::CopyUnreadable, None, true),
            (ChargeSync::WriteFailed, None, true),
        ] {
            let dir = temp_dir("charge_mark");
            let h = Handoff::new();
            let mut d = Driver::new();
            let mut g = FakeGame {
                charge,
                ..FakeGame::default()
            };
            d.tick(&h, &mut g, None);
            let (mut w, log) = worker(Split::Peer);
            let mut os = FakeOs::at(&dir);
            w.step(&h, &mut os);
            assert_eq!(h.state(), ST_READY, "{}", log.text());
            menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS);
            assert_eq!(h.state(), ST_USED);
            let f = dir.join(VAULT_DIR).join("1P vs 2P").join("th9_ud0001.rpy");
            fs::write(&f, synthetic_replay()).unwrap();
            w.step(&h, &mut os);
            let text = log.text();
            let (_, det) = read_detail(&f);
            assert_eq!(det.charge, want, "{charge:?}\n{text}");
            assert_eq!(
                text.contains("★ 見出しのチャージ型を合わせられなかった"),
                failed,
                "{charge:?}\n{text}"
            );
            if let ChargeSync::Written { p1, p2 } = charge {
                assert!(
                    text.contains(&format!("見出しのチャージ型: 1P = {p1} / 2P = {p2} を")),
                    "{text}"
                );
                assert!(text.contains("+0x190 / +0x191"), "{text}");
            } else {
                assert!(text.contains("この実行で 1 回目"), "{text}");
            }
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn rng_is_restored_after_the_call() {
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        let before = g.rng;
        menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS);
        assert_eq!(g.calls, 1);
        assert_eq!(g.rng, before, "書き戻していない");
        let r = h.read_record().unwrap();
        assert!(r.rng_restored);
        assert_eq!(r.rng[0], before);
        assert_ne!(r.rng[1], before, "呼んだ後の値が残っていない");
        assert_eq!(r.rng[1][4], before[4] + 3);
        assert_eq!(r.rng[2], before);
        assert_eq!(h.state(), ST_USED);
    }

    #[test]
    fn name_is_hh_mm_ss_and_path_is_the_box() {
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS);
        let n = g.names[0];
        assert_eq!(&n[..NAME_LEN + 1], b"07:08:09\0");
        assert_eq!(n.iter().position(|&b| b == 0), Some(NAME_LEN));
        assert_eq!(g.paths, vec![h.path_addr()]);
        let r = h.read_record().unwrap();
        assert_eq!(r.at, g.time);
    }

    #[test]
    fn one_call_per_seg() {
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        menu_ticks(&mut d, &h, &mut g, 200);
        assert_eq!(g.calls, 1);
        ready(&h);
        g.menu = 0;
        g.req = 10; // 再戦の切替のtick
        assert_eq!(d.tick(&h, &mut g, None), None);
        assert_eq!(
            d.tick(&h, &mut g, None),
            None,
            "描画だけのフレームの繰り返し"
        );
        assert_eq!(g.calls, 1, "保険がもう 1 回呼んだ");
        g.req = SCENE_MATCH;
        g.loading = 1;
        d.tick(&h, &mut g, None);
        g.loading = 0;
        for _ in 0..100 {
            d.tick(&h, &mut g, None);
        }
        menu_ticks(&mut d, &h, &mut g, 50);
        assert_eq!(g.calls, 2, "2 マッチ目");
    }

    #[test]
    fn saved_this_seg_is_true_only_after_the_save_function_ran() {
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS - 1);
        assert!(!d.saved_this_seg(), "呼ぶ前に真");
        menu_ticks(&mut d, &h, &mut g, 1);
        assert_eq!(g.calls, 1);
        assert!(d.saved_this_seg());
        g.menu = 0;
        g.req = 6;
        assert_eq!(d.tick(&h, &mut g, None), None);
        assert!(d.saved_this_seg(), "抜ける tick に偽");
        g.req = 10;
        d.tick(&h, &mut g, None);
        g.req = SCENE_MATCH;
        d.tick(&h, &mut g, None);
        assert!(!d.saved_this_seg(), "再戦の後に前のマッチの真が残った");
        ready(&h);
        menu_ticks(&mut d, &h, &mut g, 2);
        g.menu = 0;
        g.req = 6;
        assert_eq!(d.tick(&h, &mut g, None), Some(Attempt::Recorded));
        assert!(d.saved_this_seg(), "保険で呼んだ tick に偽");
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame {
            est: Some(EstimateReal {
                base: 0x100,
                flags: [0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
                chunks: [1, 1, 1, 1, 1, 1, 1, 1, 1, 4],
            }),
            ..FakeGame::default()
        };
        assert_eq!(
            menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS),
            vec![Attempt::Recorded]
        );
        assert_eq!(g.calls, 0);
        assert!(!d.saved_this_seg(), "呼ばなかったのに真");
        let h = Handoff::new();
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS + 3);
        g.menu = 0;
        g.req = 6;
        d.tick(&h, &mut g, None);
        assert_eq!(g.calls, 0);
        assert!(!d.saved_this_seg(), "準備が間に合わなかったのに真");
    }

    #[test]
    fn leaving_insurance_and_its_refusals() {
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        for _ in 0..30 {
            d.tick(&h, &mut g, None);
        }
        g.req = 1;
        assert_eq!(
            d.tick(&h, &mut g, None),
            Some(Attempt::Skipped(Skip::Unfinished)),
            "メニューを見ない抜けは保存しない"
        );
        assert_eq!(g.calls, 0);
        assert_eq!(h.state(), ST_READY, "記録が出た（保存の試みに入った）");
        assert_eq!(h.state(), ST_READY, "予約が壊れた");
        assert_eq!(h.skip_counts().0[Skip::Unfinished as usize], 1);
        assert!(!d.saved_this_seg());
        // 描画だけのフレームで同じ抜けるtickが繰り返されても1回しか数えない。
        assert_eq!(d.tick(&h, &mut g, None), None);
        assert_eq!(h.skip_counts().0[Skip::Unfinished as usize], 1);
        // メニューが`MENU_SETTLE_TICKS`より早く閉じたマッチは抜けるtickで保存する。結果は勝ち数で決まる。
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        for _ in 0..30 {
            d.tick(&h, &mut g, None);
        }
        let a = menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS - 1);
        assert!(a.is_empty());
        g.menu = 0;
        g.req = 1;
        assert_eq!(d.tick(&h, &mut g, None), Some(Attempt::Recorded));
        let r = h.read_record().unwrap();
        assert_eq!(r.kind, SaveKind::Leaving { menu_seen: true });
        assert_eq!(r.result, MatchResult::Lose, "勝ち数 0/2/2 の 1P");
        assert_eq!(g.calls, 1);
        h.state.store(ST_EMPTY, Ordering::SeqCst);
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        d.tick(&h, &mut g, None);
        menu_ticks(&mut d, &h, &mut g, 2);
        g.menu = 0;
        g.req = 1;
        assert_eq!(
            d.tick(&h, &mut g, None),
            Some(Attempt::Skipped(Skip::NotReady))
        );
        ready(&h);
        g.cur = 1;
        for _ in 0..10 {
            assert_eq!(d.tick(&h, &mut g, None), None);
        }
        assert_eq!(g.calls, 0);
        type Break = fn(&mut FakeGame);
        let cases: [(Break, Skip); 5] = [
            (|g| g.mode = 0, Skip::NotMatch),
            (|g| g.replay_mode = Some(1), Skip::Playback),
            (|g| g.replay_mode = None, Skip::ModeUnreadable),
            (|g| g.rm = 0, Skip::NoManager),
            (|g| g.est = None, Skip::EstimateUnreadable),
        ];
        for (brk, want) in cases {
            let h = Handoff::new();
            ready(&h);
            let mut d = Driver::new();
            let mut g = FakeGame::default();
            brk(&mut g);
            let a = menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS + 5);
            assert_eq!(a, vec![Attempt::Skipped(want)], "{want:?}");
            assert_eq!(g.calls, 0, "{want:?}");
            assert_eq!(h.state(), ST_READY, "{want:?}");
        }
    }

    #[test]
    fn menu_retries_until_the_path_is_ready() {
        let h = Handoff::new();
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        let a = menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS + 2);
        assert_eq!(a, vec![Attempt::Retry(Skip::NotReady); 3]);
        ready(&h);
        g.loading = 1;
        // 読み込み中のtickはメニューが出ていても数えない。読み込みが済んでから数え直す。
        assert!(menu_ticks(&mut d, &h, &mut g, 3).is_empty());
        g.loading = 0;
        let a = menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS);
        assert_eq!(a, vec![Attempt::Recorded]);
        assert_eq!(g.calls, 1);
        assert_eq!(h.skip_counts().1[Skip::NotReady as usize], 3);
    }

    #[test]
    fn long_match_is_saved_and_a_short_estimate_is_still_refused() {
        let long = EstimateReal {
            base: SAVE_EST_BASE,
            flags: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0x0BB4_79F8],
            chunks: [1, 1, 1, 1, 1, 1, 1, 1, 1, 4],
        };
        for base in [SAVE_EST_BASE, 0x801EC] {
            let h = Handoff::new();
            ready(&h);
            let mut d = Driver::new();
            let mut g = FakeGame {
                est: Some(EstimateReal { base, ..long }),
                ..FakeGame::default()
            };
            let a = menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS);
            assert_eq!(a, vec![Attempt::Recorded]);
            assert_eq!(g.calls, 1, "0x{base:X}: 4 チャンクのマッチを呼ばない");
            let r = h.read_record().unwrap();
            assert!(r.called);
            assert_eq!(r.seen, [0; STAGES], "書く前の 10 ワード");
            assert_eq!(r.written, long.flags, "書いた 10 ワード");
            assert_eq!(r.game_est, base + 0x60 + 4 * 0x54D9);
            assert_eq!(r.need, 0x1EC + 0x60 + 4 * 0x54D9);
            assert_eq!(game_estimate(r.base, &r.seen, &r.chunks), base, "書く前");
        }
        // 本当の印を書いても見積もりが足りないとき（初めの値がヘッダより小さい）は保存関数を呼ばずに記録だけ出す。
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame {
            est: Some(EstimateReal {
                base: 0x100,
                ..long
            }),
            ..FakeGame::default()
        };
        let a = menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS);
        assert_eq!(a, vec![Attempt::Recorded]);
        assert_eq!(g.calls, 0, "足りないのに呼んだ");
        let r = h.read_record().unwrap();
        assert!(!r.called);
        assert!(r.game_est < r.need);
        assert_eq!(r.written, long.flags);
    }

    #[test]
    fn estimate_formulas() {
        let mut flags = [0u32; STAGES];
        let mut chunks = [1u32; STAGES];
        assert_eq!(game_estimate(0x101EC, &flags, &chunks), 0x101EC);
        flags[9] = 1;
        chunks[9] = 5;
        assert_eq!(
            game_estimate(0x101EC, &flags, &chunks),
            0x101EC + 0x60 + 5 * 0x54D9
        );
        flags[0] = 7;
        assert_eq!(
            game_estimate(0x101EC, &flags, &chunks),
            0x101EC + 2 * 0x60 + 6 * 0x54D9
        );
        assert_eq!(need_bound(&flags, &chunks), 0x1EC + 2 * 0x60 + 6 * 0x54D9);
        chunks[3] = u32::MAX;
        flags[3] = 1;
        let wrapped = 0x101EC_u32
            .wrapping_add(3 * 0x60)
            .wrapping_add((6u32).wrapping_mul(0x54D9))
            .wrapping_add(u32::MAX.wrapping_mul(0x54D9));
        assert_eq!(game_estimate(0x101EC, &flags, &chunks), wrapped);
        assert_eq!(need_bound(&flags, &chunks), u32::MAX);
    }

    #[test]
    fn record_words_round_trip() {
        let r = SaveRecord {
            kind: SaveKind::Leaving { menu_seen: true },
            called: true,
            rng_restored: false,
            result: MatchResult::Lose,
            side: Side::P2,
            lat: 7,
            ping_ms: 123_456,
            at: Timestamp {
                year: 2031,
                month: 12,
                day: 30,
                hour: 23,
                minute: 1,
                second: 59,
            },
            duration_us: 98_765,
            base: 0x801EC,
            game_est: 0xABCDE,
            need: 0x12345,
            seen: core::array::from_fn(|i| 0x1000 + i as u32),
            real: core::array::from_fn(|i| 0x2000 + i as u32 * 3),
            written: core::array::from_fn(|i| 0x3000 + i as u32 * 5),
            chunks: core::array::from_fn(|i| 1 + i as u32 * 7),
            rng: [
                core::array::from_fn(|i| i as u8),
                core::array::from_fn(|i| 0x40 + i as u8),
                core::array::from_fn(|i| 0x80 + i as u8),
            ],
            manager: 0x0BAD_F00D,
            wins: [1, 2, 3],
            charge: ChargeSync::Written { p1: 0, p2: 1 },
        };
        assert_eq!(SaveRecord::from_words(&r.to_words()), Some(r));
        let mut w = r.to_words();
        w[0] = (w[0] & !0xFF00) | 9 << 8;
        assert_eq!(SaveRecord::from_words(&w), None, "範囲の外の結果");
    }

    #[test]
    fn info_is_published_on_change() {
        let h = Handoff::new();
        assert_eq!(h.read_info(), None);
        let mut d = Driver::new();
        let mut g = FakeGame {
            cur: 1,
            ..FakeGame::default()
        };
        d.tick(&h, &mut g, None);
        d.tick(&h, &mut g, None);
        let (gen1, i1) = h.read_info().unwrap();
        assert_eq!(gen1, 1);
        assert!(!i1.net);
        let nv = NetView {
            seat: Seat::P2,
            own_name: Name::new("じぶん"),
            peer_name: Name::new("あいて"),
            delay: 3,
            rtt_ms: Some(40),
            desynced: false,
            rb_ready: false,
            rollback: false,
            match_no: 1,
            totals: NetTotals::default(),
        };
        d.tick(&h, &mut g, Some(nv));
        d.tick(
            &h,
            &mut g,
            Some(NetView {
                rtt_ms: Some(41),
                desynced: false,
                delay: 4,
                ..nv
            }),
        );
        let (gen2, i2) = h.read_info().unwrap();
        assert_eq!(gen2, 2, "lat と ping だけの変化で出し直した");
        assert!(i2.net);
        assert_eq!(i2.seat, Seat::P2);
        assert_eq!(i2.peer.as_str(), "あいて");
    }

    #[test]
    fn game_thread_path_does_not_allocate() {
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        g.names.reserve(4);
        g.paths.reserve(4);
        let nv = NetView {
            seat: Seat::P1,
            own_name: Name::new("o"),
            peer_name: Name::new("p"),
            delay: 2,
            rtt_ms: None,
            desynced: false,
            rb_ready: false,
            rollback: false,
            match_no: 1,
            totals: NetTotals::default(),
        };
        let a0 = crate::test_alloc::count();
        g.menu = 1;
        for _ in 0..(MENU_SETTLE_TICKS + 3) {
            d.tick(&h, &mut g, Some(nv));
        }
        g.req = 10;
        d.tick(&h, &mut g, None);
        let a1 = crate::test_alloc::count();
        assert_eq!(g.calls, 1, "保存の経路を通っていない");
        assert_eq!(a1, a0, "ゲームのスレッドの経路で確保した");
    }

    fn net_view_at(delay: u8) -> NetView {
        NetView {
            seat: Seat::P1,
            own_name: Name::new("o"),
            peer_name: Name::new("p"),
            delay,
            rtt_ms: None,
            desynced: false,
            rb_ready: false,
            rollback: false,
            match_no: 1,
            totals: NetTotals::default(),
        }
    }

    #[test]
    fn d_tally_picks_the_most_frames_and_the_larger_on_a_tie() {
        let mut t = DTally::new();
        assert_eq!(t.most_used(), None);
        for _ in 0..3 {
            t.note(1);
        }
        t.note(4);
        assert_eq!(t.most_used(), Some(1));
        t.note(4);
        t.note(4);
        assert_eq!(t.most_used(), Some(4));
        // 同数なら大きいD。
        let mut t = DTally::new();
        for d in [2, 5, 2, 5] {
            t.note(d);
        }
        assert_eq!(t.most_used(), Some(5));
        // 配列に入らないディレイでもパニックしない。
        t.note(200);
        assert!(t.most_used().is_some());
    }

    // 保存するtickのディレイ（5）はマッチの大半で使った値（3）と違う値にしてある。
    #[test]
    fn lat_is_the_d_used_for_most_of_the_match() {
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        for _ in 0..5 {
            d.tick(&h, &mut g, Some(net_view_at(1)));
        }
        for _ in 0..50 {
            d.tick(&h, &mut g, Some(net_view_at(3)));
        }
        g.menu = 1;
        for _ in 0..MENU_SETTLE_TICKS {
            d.tick(&h, &mut g, Some(net_view_at(5)));
        }
        assert_eq!(h.state(), ST_USED);
        assert_eq!(h.read_record().expect("記録").lat, 3);
    }

    #[test]
    fn the_d_tally_starts_over_with_each_seg() {
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        for _ in 0..20 {
            d.tick(&h, &mut g, Some(net_view_at(2)));
        }
        assert_eq!(d.d_tally.most_used(), Some(2));
        // 場面2を抜けて戻る = 次のマッチ。
        g.req = 10;
        d.tick(&h, &mut g, Some(net_view_at(2)));
        g.req = SCENE_MATCH;
        for _ in 0..3 {
            d.tick(&h, &mut g, Some(net_view_at(7)));
        }
        assert_eq!(d.d_tally.most_used(), Some(7), "前の seg の数が残った");
    }

    #[test]
    fn the_watcher_path_on_the_game_thread_does_not_allocate() {
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        g.names.reserve(4);
        g.paths.reserve(4);
        let waiting = Watching::WaitingForNames;
        let named = names_of("いちろう", "じろう");
        let a0 = crate::test_alloc::count();
        g.menu = 1;
        for _ in 0..(MENU_SETTLE_TICKS + 2) {
            d.tick_watching(&h, &mut g, None, waiting);
        }
        for _ in 0..(MENU_SETTLE_TICKS + 3) {
            d.tick_watching(&h, &mut g, None, named);
        }
        g.req = 10;
        d.tick_watching(&h, &mut g, None, named);
        let a1 = crate::test_alloc::count();
        assert_eq!(g.calls, 1, "保存の経路を通っていない");
        assert_eq!(a1, a0, "観戦者の経路でゲームのスレッドが確保した");
    }

    /// 検査の「exeのフォルダ」（一時フォルダ）と保存関数の`CreateFileA`の代わり。
    pub(crate) struct FakeOs {
        ansi: EncodingAnsi,
        exe_box: Option<Vec<u8>>,
        same: Result<bool, String>,
        now: Timestamp,
        asked: Vec<Vec<u8>>,
        touched: Vec<PathBuf>,
        /// `file_id`が返す値。ここにないパスは開けなかったことにする。
        ids: Vec<(PathBuf, FileId)>,
    }

    impl FakeOs {
        pub(crate) fn at(dir: &Path) -> FakeOs {
            FakeOs::at_with(dir, EncodingAnsi::shift_jis())
        }

        /// `dir`を`ansi`のバイト列にしてexeのフォルダとする。
        pub(crate) fn at_with(dir: &Path, ansi: EncodingAnsi) -> FakeOs {
            let mut b = vec![0u8; EXE_DIR_LEN as usize];
            let s = ansi.encode(&format!("{}/", dir.display())).unwrap();
            b[..s.len()].copy_from_slice(&s);
            FakeOs {
                ansi,
                exe_box: Some(b),
                same: Ok(true),
                now: Timestamp {
                    year: 2026,
                    month: 9,
                    day: 28,
                    hour: 1,
                    minute: 2,
                    second: 3,
                },
                asked: Vec::new(),
                touched: Vec::new(),
                ids: Vec::new(),
            }
        }
    }

    impl VaultOs for FakeOs {
        fn ansi(&self) -> &dyn Ansi {
            &self.ansi
        }
        fn exe_dir_box(&mut self) -> Option<Vec<u8>> {
            self.exe_box.clone()
        }
        fn same_file_ansi(&mut self, ansi: &[u8], _file: &fs::File) -> Result<bool, String> {
            self.asked.push(ansi.to_vec());
            self.same.clone()
        }
        fn file_id(&mut self, path: &Path) -> Result<FileId, String> {
            self.ids
                .iter()
                .find(|(p, _)| p == path)
                .map(|(_, id)| *id)
                .ok_or_else(|| "開けません".to_string())
        }
        fn now(&mut self) -> Timestamp {
            self.now
        }
        fn touch(&mut self, file: &Path) -> Result<(), String> {
            self.touched.push(file.to_path_buf());
            set_age(file, 0);
            Ok(())
        }
    }

    pub(crate) fn set_age(file: &Path, secs: u64) {
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        OpenOptions::new()
            .write(true)
            .open(file)
            .and_then(|f| f.set_modified(t))
            .unwrap();
    }

    #[derive(Clone, Default)]
    pub(crate) struct Log(Arc<Mutex<Vec<u8>>>);
    impl Write for Log {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Log {
        pub(crate) fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    /// 合成のリプレイ（平文の部分とUSERが1つ。`replay.rs`の検査と同じ形を組み立てる）。
    pub(crate) fn synthetic_replay() -> Vec<u8> {
        let comp = 0xC0u32;
        let mut b = vec![0u8; comp as usize];
        b[..4].copy_from_slice(b"T9RP");
        b[0x0C..0x10].copy_from_slice(&comp.to_le_bytes());
        for (i, x) in b.iter_mut().enumerate().skip(0x18) {
            *x = (i * 7) as u8;
        }
        let body = b"GAME\0\0";
        b.extend_from_slice(b"USER");
        b.extend_from_slice(&((12 + body.len()) as u32).to_le_bytes());
        b.extend_from_slice(&[0, 0, 0, 0]);
        b.extend_from_slice(body);
        b
    }

    fn worker(split: Split) -> (Worker, Log) {
        let log = Log::default();
        (
            Worker::new(split, "じぶん".to_string(), false, Box::new(log.clone())),
            log,
        )
    }

    pub(crate) fn worker_net(split: Split) -> (Worker, Log) {
        let log = Log::default();
        (
            Worker::new(split, "じぶん".to_string(), true, Box::new(log.clone())),
            log,
        )
    }

    fn publish(h: &Handoff, net: Option<NetView>) {
        Driver::new().tick(h, &mut FakeGame::default(), net);
        assert!(h.wanted());
    }

    #[test]
    fn worker_reserves_only_for_a_match_seg() {
        let dir = temp_dir("want");
        let h = Handoff::new();
        let (mut w, _) = worker(Split::Flat);
        let mut os = FakeOs::at(&dir);
        let mut d = Driver::new();
        let mut g = FakeGame {
            cur: 1,
            ..FakeGame::default()
        };
        d.tick(&h, &mut g, None);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_EMPTY, "タイトルで押さえた");
        g.cur = SCENE_MATCH;
        g.mode = 0;
        d.tick(&h, &mut g, None);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_EMPTY, "Story で押さえた");
        assert!(!dir.join(VAULT_DIR).exists());
        g.mode = GAME_MODE_MATCH;
        d.tick(&h, &mut g, None);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY, "Match で押さえない");
        menu_ticks(&mut d, &h, &mut g, MENU_SETTLE_TICKS);
        assert_eq!(h.state(), ST_USED);
        fs::write(
            dir.join(VAULT_DIR).join("th9_ud0001.rpy"),
            synthetic_replay(),
        )
        .unwrap();
        w.step(&h, &mut os);
        d.tick(&h, &mut g, None);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_EMPTY, "済んだ seg で次を押さえた");
        assert_eq!(list_names(&dir.join(VAULT_DIR), false).unwrap().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_reserves_the_first_free_name() {
        let dir = temp_dir("free");
        let folder = dir.join(VAULT_DIR).join("1P vs 2P");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("th9_ud0001.rpy"), b"x").unwrap();
        fs::write(folder.join("TH9_UD0002.RPY"), b"x").unwrap();
        fs::write(folder.join("th9_ud0004.rpy"), b"x").unwrap();
        let h = Handoff::new();
        publish(&h, None);
        let (mut w, log) = worker(Split::Peer);
        let mut os = FakeOs::at(&dir);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY, "{}", log.text());
        let want = format!(
            "{}/Replay_HiganRTool\\1P vs 2P\\th9_ud0003.rpy",
            dir.display()
        );
        assert_eq!(h.path_bytes(), want.as_bytes());
        assert_eq!(os.asked, vec![want.as_bytes().to_vec()]);
        let f = folder.join("th9_ud0003.rpy");
        assert_eq!(fs::metadata(&f).unwrap().len(), 0, "押さえていない");
        assert_eq!(fs::read(folder.join("th9_ud0001.rpy")).unwrap(), b"x");
        w.step(&h, &mut os);
        assert_eq!(h.path_bytes(), want.as_bytes());
        assert_eq!(os.asked.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_refuses_mismatched_paths() {
        let dir = temp_dir("mismatch");
        let h = Handoff::new();
        publish(&h, None);
        let (mut w, log) = worker(Split::Flat);
        let mut os = FakeOs::at(&dir);
        os.same = Ok(false);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_EMPTY);
        assert!(
            log.text().contains("別のファイルになります"),
            "{}",
            log.text()
        );
        assert_eq!(h.outcome_counts()[Outcome::PrepFailed as usize], 1);
        assert_eq!(h.outcome_counts()[Outcome::Saved as usize], 0);
        assert!(
            list_names(&dir.join(VAULT_DIR), false).unwrap().is_empty(),
            "押さえた名前を残した"
        );
        for bx in [b"./\0".to_vec(), vec![0u8; 8]] {
            let h = Handoff::new();
            publish(&h, None);
            let (mut w, log) = worker(Split::Flat);
            let d2 = temp_dir("relative");
            let mut os = FakeOs::at(&d2);
            os.exe_box = Some(bx);
            w.step(&h, &mut os);
            assert_eq!(h.state(), ST_EMPTY);
            assert!(log.text().contains("形式が不正"), "{}", log.text());
            assert!(!d2.join(VAULT_DIR).exists());
            let _ = fs::remove_dir_all(&d2);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_marks_after_the_save() {
        let dir = temp_dir("mark");
        let h = Handoff::new();
        let nv = NetView {
            seat: Seat::P2,
            own_name: Name::new("じぶん"),
            peer_name: Name::new("あいて"),
            delay: 3,
            rtt_ms: Some(42),
            desynced: false,
            rb_ready: false,
            rollback: false,
            match_no: 1,
            totals: NetTotals::default(),
        };
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        d.tick(&h, &mut g, Some(nv));
        let (mut w, log) = worker_net(Split::Peer);
        let mut os = FakeOs::at(&dir);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY, "{}", log.text());
        let folder = dir.join(VAULT_DIR).join("あいて vs じぶん");
        let f1 = folder.join("th9_ud0001.rpy");
        g.menu = 1;
        for _ in 0..MENU_SETTLE_TICKS {
            d.tick(&h, &mut g, Some(nv));
        }
        assert_eq!(h.state(), ST_USED);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY);
        assert!(log.text().contains("書きませんでした"), "{}", log.text());
        assert_eq!(h.path_bytes(), os.asked[0], "同じ名前を次にも使う");
        g.menu = 0;
        g.req = 10;
        d.tick(&h, &mut g, Some(nv));
        g.req = SCENE_MATCH;
        g.wins = [2, 1, 2];
        g.menu = 1;
        for _ in 0..MENU_SETTLE_TICKS {
            d.tick(&h, &mut g, Some(nv));
        }
        fs::write(&f1, synthetic_replay()).unwrap();
        w.step(&h, &mut os);
        let text = log.text();
        assert!(text.contains("印: "), "{text}");
        let m = match replay::read_mark(&fs::read(&f1).unwrap()).unwrap() {
            MarkRead::Found(m) => m,
            other => panic!("{other:?}"),
        };
        assert_eq!(m.peer, "あいて");
        assert_eq!(m.self_name, "じぶん");
        assert_eq!(m.side, Side::P2);
        assert_eq!(m.result, MatchResult::Lose, "2P から見て 1P の 2 勝");
        assert_eq!((m.lat, m.ping_ms), (3, 42));
        assert_eq!(m.at, g.time);
        // 平文の部分は1バイトも変えない。
        assert_eq!(&fs::read(&f1).unwrap()[..0xC0], &synthetic_replay()[..0xC0]);
        assert_eq!(h.state(), ST_EMPTY);
        g.menu = 0;
        g.req = 10;
        d.tick(&h, &mut g, Some(nv));
        g.req = SCENE_MATCH;
        d.tick(&h, &mut g, Some(nv));
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY);
        assert!(h.path_bytes().ends_with(b"th9_ud0002.rpy"));
        assert_eq!(w.counts(), (2, 1));
        let mut want = [0u32; OUTCOME_KINDS];
        want[Outcome::Saved as usize] = 1;
        want[Outcome::EmptyFile as usize] = 1;
        assert_eq!(h.outcome_counts(), want);
        assert!(text.contains("乱数: 前 [11 22 00"), "{text}");
        assert!(text.contains("見積もり: 初めの値 0x101EC"), "{text}");
        assert!(
            text.contains("書いた 10 ワード（読み戻し）[0 0 0 0 0 0 0 0 0 1EC]"),
            "{text}"
        );
        assert!(
            text.contains("書く前のゲームの見積もり 0x101EC、"),
            "{text}"
        );
        assert!(!text.contains("★ 見積もりの食い違い"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_failures_go_to_the_problem_sink_as_well_as_the_worker_log() {
        use std::sync::{Arc, Mutex};
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (w, log) = worker(Split::Peer);
        let sink = Arc::clone(&seen);
        let mut w = w.with_problem_sink(Box::new(move |l| sink.lock().unwrap().push(l)));
        w.problem("★ 印の追加不能（理由）: th9_ud0001.rpy".to_string());
        assert!(
            log.text().contains("★ 印の追加不能（理由）"),
            "{}",
            log.text()
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["自動保存: ★ 印の追加不能（理由）: th9_ud0001.rpy".to_string()]
        );
        // 失敗の10か所が全部この入口を通る。準備の失敗・記録が読めない・準備のデータがない・0バイト・印を足せない・ファイル名を変えられない（5か所）。
        let src = include_str!("replay_save.rs");
        let body = src
            .split("\n#[cfg(test)]\npub(crate) mod tests")
            .next()
            .unwrap();
        assert_eq!(body.matches("self.problem(").count(), 10);
        assert!(
            !body.contains("writeln!(self.out, \"★"),
            "★ の行を入口を通さずに書いている"
        );
    }

    fn watch_tick(
        d: &mut Driver,
        h: &Handoff,
        g: &mut FakeGame,
        watching: Watching,
    ) -> Option<Attempt> {
        d.tick_watching(h, g, None, watching)
    }

    /// 合成の名前（実在の名前でない）。
    fn names_of(p1: &str, p2: &str) -> Watching {
        Watching::Names([Name::new(p1), Name::new(p2)])
    }

    fn vault_dirs(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(dir.join(VAULT_DIR))
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.path().is_dir())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    }

    #[test]
    fn changing_names_leave_no_empty_folders_but_a_saved_folder_stays() {
        let dir = temp_dir("watch_churn");
        let h = Handoff::new();
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        let (mut w, log) = worker_net(Split::Peer);
        let mut os = FakeOs::at(&dir);
        watch_tick(&mut d, &h, &mut g, names_of("keep", "b"));
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY, "{}", log.text());
        fs::write(
            dir.join(VAULT_DIR).join("keep vs b").join("th9_ud0001.rpy"),
            synthetic_replay(),
        )
        .unwrap();
        for i in 0..30 {
            watch_tick(&mut d, &h, &mut g, names_of(&format!("a{i}"), "b"));
            w.step(&h, &mut os);
            assert_eq!(h.state(), ST_READY, "{i}: {}", log.text());
        }
        assert_eq!(
            vault_dirs(&dir),
            vec!["a29 vs b", "keep vs b"],
            "名前を変えるたびに空のフォルダが残った"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_watcher_saves_into_the_1p_vs_2p_folder_with_a_watch_mark() {
        let dir = temp_dir("watch_save");
        let h = Handoff::new();
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        let watching = names_of("いちろう", "じろう");
        watch_tick(&mut d, &h, &mut g, watching);
        let (mut w, log) = worker_net(Split::Peer);
        let mut os = FakeOs::at(&dir);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY, "{}", log.text());
        assert_eq!(vault_files(&dir), vec!["いちろう vs じろう/th9_ud0001.rpy"]);
        let text = log.text();
        assert!(text.contains("観戦のマッチの名前を受けた"), "{text}");
        // ワーカーのログに名前は書かない。名前を含むフォルダも書かない。
        assert!(
            !text.contains("いちろう") && !text.contains("じろう"),
            "{text}"
        );
        g.wins = [1, 2, 2];
        g.menu = 1;
        let a: Vec<_> = (0..MENU_SETTLE_TICKS)
            .filter_map(|_| watch_tick(&mut d, &h, &mut g, watching))
            .collect();
        assert_eq!(a, vec![Attempt::Recorded]);
        assert_eq!(g.calls, 1);
        let f1 = dir
            .join(VAULT_DIR)
            .join("いちろう vs じろう")
            .join("th9_ud0001.rpy");
        fs::write(&f1, synthetic_replay()).unwrap();
        w.step(&h, &mut os);
        assert!(log.text().contains("印: "), "{}", log.text());
        let MarkRead::Found(m) = replay::read_mark(&fs::read(&f1).unwrap()).unwrap() else {
            panic!("印が読めない");
        };
        assert_eq!(
            m.role,
            MarkRole::Watch {
                p1: "いちろう".to_string(),
                p2: "じろう".to_string()
            }
        );
        assert_eq!(m.self_name, "じぶん", "観戦した人の名前");
        assert_eq!(m.peer, "");
        assert_eq!((m.side, m.lat, m.ping_ms), (Side::P1, 0, 0));
        assert_eq!(m.result, MatchResult::Lose, "1P から見た結果（2P の 2 勝）");
        // 再戦（次のマッチ）でも名前はそのまま次のパスを準備する（2本目は同じフォルダのth9_ud0002）。
        g.menu = 0;
        g.req = 10;
        watch_tick(&mut d, &h, &mut g, watching);
        g.req = SCENE_MATCH;
        watch_tick(&mut d, &h, &mut g, watching);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY, "{}", log.text());
        assert!(h.path_bytes().ends_with(b"th9_ud0002.rpy"));
        assert_eq!(
            vault_files(&dir),
            vec![
                "いちろう vs じろう/th9_ud0001.rpy",
                "いちろう vs じろう/th9_ud0002.rpy"
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_watcher_without_names_skips_for_the_real_reason_and_saves_once_names_arrive() {
        let dir = temp_dir("watch_nonames");
        let h = Handoff::new();
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        let (mut w, log) = worker_net(Split::Peer);
        let mut os = FakeOs::at(&dir);
        g.menu = 1;
        let a: Vec<_> = (0..MENU_SETTLE_TICKS + 1)
            .filter_map(|_| watch_tick(&mut d, &h, &mut g, Watching::WaitingForNames))
            .collect();
        for _ in 0..3 {
            w.step(&h, &mut os);
        }
        assert_eq!(a, vec![Attempt::Retry(Skip::WatchNoNames); 2]);
        assert_eq!(g.calls, 0, "名前の無いマッチで保存関数を呼んだ");
        assert_eq!(h.state(), ST_EMPTY, "名前が無いのに名前を押さえた");
        assert!(vault_files(&dir).is_empty(), "{:?}", vault_files(&dir));
        let (skips, retries) = h.skip_counts();
        assert_eq!(retries[Skip::WatchNoNames as usize], 2);
        assert_eq!(
            retries[Skip::NotReady as usize],
            0,
            "本当の訳でなく準備の遅れと数えた"
        );
        assert_eq!(skips, [0; SKIP_KINDS]);
        let text = log.text();
        assert!(
            text.contains(
                "次の tick にもう 1 回: 観戦のマッチの名前をまだ受けていない（累計 2 回）"
            ),
            "{text}"
        );
        assert!(!text.contains("パスの準備が間に合わない"), "{text}");
        assert!(
            text.contains("観戦者の走り: 観戦のマッチの名前をまだ受けていない"),
            "{text}"
        );
        let watching = names_of("A", "B");
        watch_tick(&mut d, &h, &mut g, watching);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY, "{}", log.text());
        let a: Vec<_> = (0..MENU_SETTLE_TICKS)
            .filter_map(|_| watch_tick(&mut d, &h, &mut g, watching))
            .collect();
        assert_eq!(a, vec![Attempt::Recorded]);
        assert_eq!(g.calls, 1);
        let h2 = Handoff::new();
        let mut d2 = Driver::new();
        let mut g2 = FakeGame::default();
        let a = menu_ticks(&mut d2, &h2, &mut g2, MENU_SETTLE_TICKS);
        assert_eq!(a, vec![Attempt::Retry(Skip::NotReady)]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn info_carries_the_watch_state_and_both_names() {
        let h = Handoff::new();
        let long = "あいうえおかきくけこ12"; // 30 + 2 = 32バイト
        assert_eq!(long.len(), 32);
        for watching in [
            Watching::No,
            Watching::WaitingForNames,
            names_of("一", "ツー"),
            names_of(long, ""),
            names_of("", long),
        ] {
            for net in [None, Some(net_view("あいて"))] {
                let info = MatchInfo::of(net, watching);
                h.publish_info(&info);
                let (_, got) = h.read_info().unwrap();
                assert_eq!(got, info, "{watching:?} {net:?}");
            }
        }
    }

    #[test]
    fn worker_reprepares_when_names_change_and_pack50() {
        let dir = temp_dir("reprep");
        let h = Handoff::new();
        publish(&h, None);
        let (mut w, log) = worker(Split::Peer);
        let mut os = FakeOs::at(&dir);
        w.step(&h, &mut os);
        let old = dir.join(VAULT_DIR).join("1P vs 2P").join("th9_ud0001.rpy");
        assert!(old.exists());
        let nv = NetView {
            seat: Seat::P1,
            own_name: Name::new("じぶん"),
            peer_name: Name::new("B"),
            delay: 2,
            rtt_ms: None,
            desynced: false,
            rb_ready: false,
            rollback: false,
            match_no: 1,
            totals: NetTotals::default(),
        };
        publish(&h, Some(nv));
        w.step(&h, &mut os);
        assert!(!old.exists(), "放していない: {}", log.text());
        let want = EncodingAnsi::shift_jis()
            .encode("Replay_HiganRTool\\じぶん vs B\\th9_ud0001.rpy")
            .unwrap();
        assert!(
            h.path_bytes().ends_with(&want),
            "{:?}",
            String::from_utf8_lossy(&h.path_bytes())
        );
        let d2 = temp_dir("pack50");
        let h = Handoff::new();
        publish(&h, None);
        let (mut w, _) = worker(Split::Pack50);
        let mut os = FakeOs::at(&d2);
        w.step(&h, &mut os);
        assert!(
            h.path_bytes()
                .ends_with(b"Replay_HiganRTool\\0001\\th9_01.rpy")
        );
        assert!(d2.join(VAULT_DIR).join("0001").join("th9_01.rpy").exists());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&d2);
    }

    // 中国語のWindowsではexeのフォルダがCP936のバイト列になる。CP932で読んで文字化けしたフォルダを作らず、保存関数にも元のバイト列を渡す。
    #[test]
    fn a_chinese_exe_dir_saves_into_that_folder_and_hands_over_its_gbk_bytes() {
        let base = temp_dir("gbk_exe");
        let dir = base.join("东方");
        fs::create_dir_all(&dir).unwrap();
        let gbk = EncodingAnsi::gbk();
        let h = Handoff::new();
        publish(&h, None);
        let (mut w, log) = worker(Split::Peer);
        let mut os = FakeOs::at_with(&dir, gbk);
        w.step(&h, &mut os);
        let saved = dir.join(VAULT_DIR).join("1P vs 2P").join("th9_ud0001.rpy");
        assert!(saved.exists(), "{}", log.text());
        let mut want = gbk.encode(&format!("{}/", dir.display())).unwrap();
        want.extend_from_slice(b"Replay_HiganRTool\\1P vs 2P\\th9_ud0001.rpy");
        assert!(want.windows(4).any(|w| w == [0xB6, 0xAB, 0xB7, 0xBD]));
        assert_eq!(h.path_bytes(), want);
        assert_eq!(os.asked.last(), Some(&want));
        let entries: Vec<_> = fs::read_dir(&base).unwrap().flatten().collect();
        assert_eq!(entries.len(), 1, "化けた名前のフォルダができた");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn chinese_player_names_make_the_peer_folder_in_gbk() {
        let dir = temp_dir("gbk_names");
        let gbk = EncodingAnsi::gbk();
        let h = Handoff::new();
        let mut nv = net_view("东方");
        nv.own_name = Name::new("a");
        publish(&h, Some(nv));
        let (mut w, log) = worker_net(Split::Peer);
        let mut os = FakeOs::at_with(&dir, gbk);
        w.step(&h, &mut os);
        let want = gbk
            .encode("Replay_HiganRTool\\a vs 东方\\th9_ud0001.rpy")
            .unwrap();
        assert!(
            h.path_bytes().ends_with(&want),
            "{:?} / {}",
            String::from_utf8_lossy(&h.path_bytes()),
            log.text()
        );
        assert!(
            dir.join(VAULT_DIR)
                .join("a vs 东方")
                .join("th9_ud0001.rpy")
                .exists()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_exe_dir_the_code_page_cannot_read_is_refused_with_a_reason() {
        let dir = temp_dir("bad_exe");
        let h = Handoff::new();
        publish(&h, None);
        let (mut w, log) = worker(Split::Peer);
        let mut os = FakeOs::at(&dir);
        let b = os.exe_box.as_mut().unwrap();
        b[..4].copy_from_slice(b"C:\\\x81");
        b[4] = b'/';
        b[5] = 0;
        w.step(&h, &mut os);
        assert!(!dir.join(VAULT_DIR).exists());
        assert!(log.text().contains("NotAnsi"), "{}", log.text());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_sweeps_stale_reservations_before_choosing() {
        let dir = temp_dir("sweep");
        let folder = dir.join(VAULT_DIR).join("1P vs 2P");
        fs::create_dir_all(&folder).unwrap();
        let old = STALE_RESERVATION_SECS + 60;
        let put = |name: &str, body: &[u8], age: u64| {
            let p = folder.join(name);
            fs::write(&p, body).unwrap();
            set_age(&p, age);
        };
        put("th9_ud0001.rpy", b"", old);
        put("TH9_UD0002.RPY", b"", old);
        put("th9_ud0003.rpy", b"", STALE_RESERVATION_SECS - 300);
        put("th9_ud0004.rpy", b"x", old);
        put("th9_05.rpy", b"", old);
        put("other.txt", b"", old);
        fs::create_dir_all(folder.join("th9_ud0006.rpy")).unwrap();
        let outside = dir.join("th9_ud0001.rpy");
        fs::write(&outside, b"").unwrap();
        set_age(&outside, old);
        let h = Handoff::new();
        publish(&h, None);
        let (mut w, log) = worker(Split::Peer);
        let mut os = FakeOs::at(&dir);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY, "{}", log.text());
        let text = log.text();
        assert!(
            text.contains("を 2 件消した（TH9_UD0002.RPY th9_ud0001.rpy）、消せなかった 0 件"),
            "{text}"
        );
        assert!(h.path_bytes().ends_with(b"\\1P vs 2P\\th9_ud0001.rpy"));
        assert_eq!(
            fs::metadata(folder.join("th9_ud0001.rpy")).unwrap().len(),
            0
        );
        assert!(!folder.join("TH9_UD0002.RPY").exists());
        for kept in [
            "th9_ud0003.rpy",
            "th9_ud0004.rpy",
            "th9_05.rpy",
            "other.txt",
        ] {
            assert!(folder.join(kept).exists(), "{kept} を消した");
        }
        assert!(folder.join("th9_ud0006.rpy").is_dir());
        assert!(outside.exists(), "保管庫の外を消した");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_spares_its_own_and_stays_inside_the_vault() {
        let dir = temp_dir("sweep_own");
        let h = Handoff::new();
        publish(&h, None);
        let (mut w, _) = worker(Split::Flat);
        let mut os = FakeOs::at(&dir);
        w.step(&h, &mut os);
        let root = dir.join(VAULT_DIR);
        let own = root.join("th9_ud0001.rpy");
        assert!(own.exists());
        set_age(&own, STALE_RESERVATION_SECS + 60);
        let now = std::time::SystemTime::now();
        assert_eq!(w.sweep_stale(&root, &root, now), (Vec::new(), 0));
        assert!(own.exists(), "自分が押さえた名前を消した");
        let other = Worker::new(Split::Flat, String::new(), false, Box::new(Log::default()));
        assert_eq!(
            other.sweep_stale(&root, &root, now),
            (vec!["th9_ud0001.rpy".to_string()], 0)
        );
        let outside = dir.join("elsewhere");
        fs::create_dir_all(&outside).unwrap();
        let f = outside.join("th9_ud0009.rpy");
        fs::write(&f, b"").unwrap();
        set_age(&f, STALE_RESERVATION_SECS + 60);
        assert_eq!(other.sweep_stale(&outside, &root, now), (Vec::new(), 0));
        assert!(f.exists(), "保管庫の外を消した");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_keeps_its_reservation_fresh() {
        let dir = temp_dir("touch");
        let h = Handoff::new();
        publish(&h, None);
        let (mut w, _) = worker(Split::Flat);
        let mut os = FakeOs::at(&dir);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY);
        for _ in 1..TOUCH_STEPS {
            w.step(&h, &mut os);
        }
        assert!(os.touched.is_empty(), "{} 回で新しくした", os.touched.len());
        w.step(&h, &mut os);
        assert_eq!(os.touched, vec![dir.join(VAULT_DIR).join("th9_ud0001.rpy")]);
        for _ in 0..TOUCH_STEPS {
            w.step(&h, &mut os);
        }
        assert_eq!(os.touched.len(), 2);
        let d2 = temp_dir("touch_none");
        let h2 = Handoff::new();
        let (mut w2, _) = worker(Split::Flat);
        let mut os2 = FakeOs::at(&d2);
        for _ in 0..=TOUCH_STEPS {
            w2.step(&h2, &mut os2);
        }
        assert!(os2.touched.is_empty());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&d2);
    }

    pub(crate) fn vault_files(dir: &Path) -> Vec<String> {
        fn walk(d: &Path, base: &Path, out: &mut Vec<String>) {
            let Ok(rd) = fs::read_dir(d) else { return };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, base, out);
                } else {
                    out.push(
                        p.strip_prefix(base)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/"),
                    );
                }
            }
        }
        let root = dir.join(VAULT_DIR);
        let mut out = Vec::new();
        walk(&root, &root, &mut out);
        out.sort();
        out
    }

    fn sample_record() -> SaveRecord {
        SaveRecord {
            kind: SaveKind::Leaving { menu_seen: true },
            called: true,
            rng_restored: true,
            result: MatchResult::Win,
            side: Side::P1,
            lat: 1,
            ping_ms: 10,
            at: Timestamp {
                year: 2031,
                month: 1,
                day: 2,
                hour: 3,
                minute: 4,
                second: 5,
            },
            duration_us: 0,
            base: 0,
            game_est: 0,
            need: 0,
            seen: [0; STAGES],
            real: [0; STAGES],
            written: [0; STAGES],
            chunks: [0; STAGES],
            rng: [[0; RNG_BYTES]; 3],
            manager: 0,
            wins: [2, 0, 2],
            charge: ChargeSync::Written { p1: 1, p2: 0 },
        }
    }

    #[test]
    fn the_folder_and_mark_use_the_name_given_in_the_hello_not_the_startup_name() {
        let dir = temp_dir("own_name");
        let h = Handoff::new();
        let mut nv = net_view("あいて");
        nv.own_name = Name::new("かえた");
        publish(&h, Some(nv));
        let (_, i) = h.read_info().unwrap();
        assert_eq!(
            (i.own.as_str(), i.peer.as_str()),
            ("かえた", "あいて"),
            "情報の出し入れ"
        );
        let (mut w, log) = worker_net(Split::Peer);
        let mut os = FakeOs::at(&dir);
        w.step(&h, &mut os);
        let want = EncodingAnsi::shift_jis()
            .encode("Replay_HiganRTool\\かえた vs あいて\\th9_ud0001.rpy")
            .unwrap();
        assert!(
            h.path_bytes().ends_with(&want),
            "{:?} / {}",
            String::from_utf8_lossy(&h.path_bytes()),
            log.text()
        );
        nv.seat = Seat::P2;
        let info = MatchInfo::of(Some(nv), Watching::No);
        assert_eq!(w.pair(&info), ("あいて".to_string(), "かえた".to_string()));
        assert_eq!(
            w.mark_of(&info, &sample_record(), &MatchSummary::EMPTY)
                .self_name,
            "かえた"
        );
        nv.own_name = Name::EMPTY;
        let info = MatchInfo::of(Some(nv), Watching::No);
        assert_eq!(w.pair(&info), ("あいて".to_string(), "じぶん".to_string()));
        // 観戦者: 1P・2Pの名前のまま。印の「自分」は起動時の名前。
        let names = [Name::new("いち"), Name::new("に")];
        let info = MatchInfo::of(None, Watching::Names(names));
        assert_eq!(w.pair(&info), ("いち".to_string(), "に".to_string()));
        assert_eq!(
            w.mark_of(&info, &sample_record(), &MatchSummary::EMPTY)
                .self_name,
            "じぶん"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn net_view(peer: &str) -> NetView {
        NetView {
            seat: Seat::P1,
            own_name: Name::new("じぶん"),
            peer_name: Name::new(peer),
            delay: 1,
            rtt_ms: Some(1),
            desynced: false,
            rb_ready: false,
            rollback: false,
            match_no: 1,
            totals: NetTotals::default(),
        }
    }

    #[test]
    fn a_watcher_does_not_save_a_match_that_ended_before_the_menu() {
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        let watching = names_of("いちろう", "じろう");
        for _ in 0..30 {
            watch_tick(&mut d, &h, &mut g, watching);
        }
        g.req = 1;
        assert_eq!(
            watch_tick(&mut d, &h, &mut g, watching),
            Some(Attempt::Skipped(Skip::Unfinished))
        );
        assert_eq!(g.calls, 0);
        assert_eq!(h.skip_counts().0[Skip::Unfinished as usize], 1);
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame {
            menu: 1,
            ..FakeGame::default()
        };
        let a: Vec<_> = (0..MENU_SETTLE_TICKS)
            .filter_map(|_| watch_tick(&mut d, &h, &mut g, watching))
            .collect();
        assert_eq!(a, vec![Attempt::Recorded]);
        assert_eq!(g.calls, 1);
    }

    #[test]
    fn a_desynced_match_is_not_saved_even_after_the_menu() {
        let stopped = NetView {
            desynced: true,
            ..net_view("あいて")
        };
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame {
            menu: 1,
            ..FakeGame::default()
        };
        let a: Vec<_> = (0..MENU_SETTLE_TICKS + 3)
            .filter_map(|_| d.tick(&h, &mut g, Some(stopped)))
            .collect();
        assert_eq!(a, vec![Attempt::Skipped(Skip::Desynced)]);
        assert_eq!(g.calls, 0);
        assert_eq!(h.state(), ST_READY, "記録が出た");
        assert_eq!(h.skip_counts().0[Skip::Desynced as usize], 1);
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame {
            menu: 1,
            ..FakeGame::default()
        };
        d.tick(&h, &mut g, Some(stopped));
        g.menu = 0;
        g.req = 1;
        assert_eq!(
            d.tick(&h, &mut g, Some(stopped)),
            Some(Attempt::Skipped(Skip::Desynced))
        );
        assert_eq!(g.calls, 0);
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = FakeGame {
            menu: 1,
            ..FakeGame::default()
        };
        let ok = net_view("あいて");
        let a: Vec<_> = (0..MENU_SETTLE_TICKS)
            .filter_map(|_| d.tick(&h, &mut g, Some(ok)))
            .collect();
        assert_eq!(a, vec![Attempt::Recorded]);
        assert_eq!(g.calls, 1);
    }

    #[test]
    fn net_run_reserves_only_while_connected_with_a_peer_name() {
        let dir = temp_dir("net_gate");
        let h = Handoff::new();
        let (mut w, log) = worker_net(Split::Peer);
        let mut os = FakeOs::at(&dir);
        publish(&h, None);
        for _ in 0..3 {
            w.step(&h, &mut os);
        }
        assert_eq!(h.state(), ST_EMPTY, "つながっていないのに押さえた");
        assert!(vault_files(&dir).is_empty(), "{:?}", vault_files(&dir));
        assert!(os.asked.is_empty());
        publish(&h, Some(net_view("")));
        for _ in 0..3 {
            w.step(&h, &mut os);
        }
        assert_eq!(h.state(), ST_EMPTY, "相手の名前が無いのに押さえた");
        assert!(vault_files(&dir).is_empty(), "{:?}", vault_files(&dir));
        publish(&h, Some(net_view("B")));
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY, "{}", log.text());
        assert_eq!(vault_files(&dir), vec!["じぶん vs B/th9_ud0001.rpy"]);
        let d2 = temp_dir("solo_gate");
        let h2 = Handoff::new();
        publish(&h2, None);
        let (mut w2, _) = worker(Split::Peer);
        let mut os2 = FakeOs::at(&d2);
        w2.step(&h2, &mut os2);
        assert_eq!(h2.state(), ST_READY);
        assert_eq!(vault_files(&d2), vec!["1P vs 2P/th9_ud0001.rpy"]);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&d2);
    }

    #[test]
    fn net_run_releases_the_unused_reservation_when_the_link_ends() {
        let dir = temp_dir("net_end");
        let h = Handoff::new();
        let (mut w, log) = worker_net(Split::Peer);
        let mut os = FakeOs::at(&dir);
        publish(&h, Some(net_view("B")));
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY, "{}", log.text());
        let folder = dir.join(VAULT_DIR).join("じぶん vs B");
        let own = folder.join("th9_ud0001.rpy");
        assert_eq!(fs::metadata(&own).unwrap().len(), 0);
        fs::write(folder.join("th9_ud0002.rpy"), synthetic_replay()).unwrap();
        fs::write(folder.join("th9_ud0003.rpy"), b"").unwrap();
        publish(&h, None);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_EMPTY);
        assert!(!own.exists(), "使われなかった予約を残した: {}", log.text());
        assert!(
            log.text()
                .contains("接続が終わった（相手の名前が無い）ので"),
            "{}",
            log.text()
        );
        for _ in 0..3 {
            w.step(&h, &mut os);
        }
        assert_eq!(
            vault_files(&dir),
            vec!["じぶん vs B/th9_ud0002.rpy", "じぶん vs B/th9_ud0003.rpy"],
            "放した後に押さえた・自分のでないものを消した"
        );
        assert_eq!(
            fs::read(folder.join("th9_ud0002.rpy")).unwrap(),
            synthetic_replay()
        );
        let d2 = temp_dir("net_end_written");
        let h2 = Handoff::new();
        let (mut w2, _) = worker_net(Split::Peer);
        let mut os2 = FakeOs::at(&d2);
        publish(&h2, Some(net_view("B")));
        w2.step(&h2, &mut os2);
        let own2 = d2
            .join(VAULT_DIR)
            .join("じぶん vs B")
            .join("th9_ud0001.rpy");
        fs::write(&own2, synthetic_replay()).unwrap();
        publish(&h2, None);
        w2.step(&h2, &mut os2);
        assert_eq!(h2.state(), ST_EMPTY);
        assert_eq!(
            fs::read(&own2).unwrap(),
            synthetic_replay(),
            "書いた後を消した"
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&d2);
    }

    #[test]
    fn net_run_after_save_and_teardown_leaves_no_empty_file() {
        let dir = temp_dir("net_flow");
        let h = Handoff::new();
        let nv = net_view("B");
        let mut d = Driver::new();
        let mut g = FakeGame::default();
        let (mut w, log) = worker_net(Split::Peer);
        let mut os = FakeOs::at(&dir);
        d.tick(&h, &mut g, Some(nv));
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY, "{}", log.text());
        g.menu = 1;
        for _ in 0..MENU_SETTLE_TICKS {
            d.tick(&h, &mut g, Some(nv));
        }
        assert_eq!(g.calls, 1);
        let f = dir
            .join(VAULT_DIR)
            .join("じぶん vs B")
            .join("th9_ud0001.rpy");
        fs::write(&f, synthetic_replay()).unwrap();
        w.step(&h, &mut os);
        assert_eq!(
            h.outcome_counts()[Outcome::Saved as usize],
            1,
            "{}",
            log.text()
        );
        g.menu = 0;
        g.req = 1;
        d.tick(&h, &mut g, None);
        g.cur = 1;
        d.tick(&h, &mut g, None);
        g.cur = SCENE_MATCH;
        g.req = SCENE_MATCH;
        d.tick(&h, &mut g, None);
        assert!(h.wanted(), "検査の前提: パスが要ると立っている");
        for _ in 0..5 {
            w.step(&h, &mut os);
            d.tick(&h, &mut g, None);
        }
        assert_eq!(h.state(), ST_EMPTY);
        assert_eq!(
            vault_files(&dir),
            vec!["じぶん vs B/th9_ud0001.rpy"],
            "{}",
            log.text()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// 偽の台本の入口（`session`の検査の偽物と同じ形の最小のもの）。自動保存の入口を上書きする。
    struct ReplayHost {
        script: Option<Vec<u8>>,
        replay: Result<Option<String>, String>,
        events: Vec<&'static str>,
    }

    impl crate::session::ScriptHost for ReplayHost {
        fn read_script(&mut self) -> Result<Option<Vec<u8>>, String> {
            self.events.push("read");
            Ok(self.script.clone())
        }
        fn move_script(&mut self) -> Result<String, String> {
            self.events.push("move");
            Ok("synthetic_script.txt".to_string())
        }
        fn prepare_shots(&mut self) -> Result<(), String> {
            self.events.push("prepare");
            Ok(())
        }
        fn arm(
            &mut self,
            _s: higanr_core::script::Script,
            _feed: u32,
            _local: u32,
        ) -> Result<(), String> {
            self.events.push("arm");
            Ok(())
        }
        fn shots_on(&mut self) {
            self.events.push("shots_on");
        }
        fn start(&mut self) -> Result<(), String> {
            self.events.push("start");
            Ok(())
        }
        fn arm_replay(
            &mut self,
            _net: Option<&crate::net_config::NetSettings>,
        ) -> Result<Option<String>, String> {
            self.events.push("arm_replay");
            self.replay.clone()
        }
    }

    fn run_session(host: &mut ReplayHost) -> String {
        use crate::th09_addr::{FORBIDDEN, HOOK_SITE, IMAGE_BASE, SITES, WINDOW_ADDR};
        let def = SITES.iter().find(|d| d.name == HOOK_SITE).unwrap();
        let mut env = crate::probe::tests::Fake::all_match();
        let mut h = crate::hook::tests::FakeHook::new(2);
        h.mem_base = def.addr;
        h.mem[..5].copy_from_slice(def.expected);
        h.counter_fn = |now| (now / 1000 * 60) as u32;
        let mut rec = crate::observe::tests::FakeRecord::new(Vec::new(), 0);
        let mut out = Vec::new();
        crate::session::run(
            &mut env,
            &mut h,
            &mut rec,
            host,
            SITES,
            FORBIDDEN,
            IMAGE_BASE,
            crate::session::Sites {
                hook_site: HOOK_SITE,
                draw_site: "draw_before_endscene",
                exit_site: "render_only_exit",
            },
            WINDOW_ADDR,
            &crate::ticks::COPY_TABLE,
            60,
            &mut out,
        );
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn session_arms_replay_before_the_gate_and_only_with_a_script() {
        let script = b"settle=5\nscene=1 wait=3 p1=Z\n".to_vec();
        let mut host = ReplayHost {
            script: Some(script.clone()),
            replay: Ok(Some("合成で入れた".to_string())),
            events: Vec::new(),
        };
        let log = run_session(&mut host);
        assert_eq!(
            host.events,
            vec!["read", "move", "prepare", "arm", "arm_replay", "start"]
        );
        assert!(log.contains("自動保存: 合成で入れた"), "{log}");
        let mut host = ReplayHost {
            script: Some(script),
            replay: Err("合成の失敗".to_string()),
            events: Vec::new(),
        };
        let log = run_session(&mut host);
        assert_eq!(host.events.last(), Some(&"start"));
        assert!(
            log.contains("自動保存: 入れられません（合成の失敗）"),
            "{log}"
        );
        let mut host = ReplayHost {
            script: None,
            replay: Ok(Some("x".to_string())),
            events: Vec::new(),
        };
        run_session(&mut host);
        assert_eq!(host.events, vec!["read"]);
    }

    // ---- ラウンドごとの記録・同期方式・通信の要約（印の`r1`〜 / `sync` / `net` …）----

    /// 勝ち数が0対0の状態から始まる偽のゲーム（`FakeGame::default()`は2Pが2勝している）。
    fn fresh_game() -> FakeGame {
        FakeGame {
            wins: [0, 0, 2],
            ..FakeGame::default()
        }
    }

    fn snap(life: u32, c23: u32, boss: u32, rev: u32, score: u32) -> Option<SideSnap> {
        Some(SideSnap {
            life,
            c23,
            boss,
            rev,
            score,
        })
    }

    /// 1ラウンドを`len` tick進める。最後のtickで`completed_rounds`と勝ち数を増やし、サイドの値を`at_end`にする。
    /// 続けて結果の演出の`after` tickを進める。この間も`round_frames`と1Pの C2 + C3 が増えるので読むtickが遅れると値が変わる。
    #[allow(clippy::too_many_arguments)]
    fn play_round(
        d: &mut Driver,
        h: &Handoff,
        g: &mut FakeGame,
        net: Option<NetView>,
        len: u32,
        winner: usize,
        at_end: [Option<SideSnap>; 2],
        after: u32,
    ) {
        for t in 1..=len {
            g.round_frames = t;
            if t == len {
                g.completed += 1;
                g.wins[winner] += 1;
                g.sides = at_end;
            }
            d.tick(h, g, net);
        }
        for t in 1..=after {
            g.round_frames = len + t;
            if let Some(s) = g.sides[0].as_mut() {
                s.c23 += 1;
            }
            d.tick(h, g, net);
        }
        g.round_frames = 0;
    }

    #[test]
    fn a_boundary_is_read_on_the_tick_the_count_rose_and_not_later() {
        let h = Handoff::new();
        let mut d = Driver::new();
        let mut g = FakeGame {
            sides: [snap(7, 0, 0, 0, 100), snap(3, 0, 0, 0, 40)],
            ..fresh_game()
        };
        d.tick(&h, &mut g, None);
        play_round(
            &mut d,
            &h,
            &mut g,
            None,
            100,
            0,
            [snap(7, 0, 0, 0, 100), snap(0, 0, 0, 0, 40)],
            60,
        );
        assert_eq!(g.boundary_reads, 1, "増えた tick の 1 回だけ読む");
        let s = d.summary();
        let b = s.rounds[0].unwrap();
        assert_eq!(b.frames, 100, "境目の tick の round_frames");
        assert_eq!(b.wins, [1, 0]);
        assert_eq!(
            b.side[0].unwrap().c23,
            0,
            "境目の後に動いたカウンタを読んだ"
        );
        assert_eq!(b.side[1].unwrap().life, 0, "負けた側の終わりのライフ");
        assert_eq!(s.rounds[1], None);
    }

    #[test]
    fn counters_in_the_summary_are_cumulative_and_the_detail_turns_them_into_differences() {
        let h = Handoff::new();
        let mut d = Driver::new();
        let mut g = fresh_game();
        d.tick(&h, &mut g, None);
        let rounds = [
            (1000, 0, [snap(4, 2, 1, 0, 100), snap(0, 1, 0, 0, 40)]),
            (800, 1, [snap(0, 5, 3, 1, 250), snap(6, 1, 2, 1, 190)]),
            (600, 0, [snap(2, 6, 3, 1, 310), snap(0, 4, 2, 1, 200)]),
        ];
        for (len, winner, at_end) in rounds {
            play_round(&mut d, &h, &mut g, None, len, winner, at_end, 30);
        }
        let s = d.summary();
        assert_eq!(s.rounds.iter().flatten().count(), 3);
        assert_eq!(s.rounds[1].unwrap().side[0].unwrap().c23, 5, "境目の累計");
        let det = s.detail(7);
        let r = &det.rounds;
        assert_eq!(
            r.iter().map(|x| x.frames).collect::<Vec<_>>(),
            [1000, 800, 600]
        );
        assert_eq!(
            r.iter().map(|x| x.winner).collect::<Vec<_>>(),
            [Winner::P1, Winner::P2, Winner::P1]
        );
        assert_eq!(r[0].c23, [Some(2), Some(1)]);
        assert_eq!(r[1].c23, [Some(3), Some(0)]);
        assert_eq!(r[2].c23, [Some(1), Some(3)]);
        assert_eq!(r[1].boss, [Some(2), Some(2)]);
        assert_eq!(r[1].rev, [Some(1), Some(1)]);
        assert_eq!(r[2].rev, [Some(0), Some(0)]);
        assert_eq!(r[0].life, [Some(4), Some(0)]);
        assert_eq!(
            r[2].score,
            [Some(3100), Some(2000)],
            "画面のスコア = 内部 × 10"
        );
    }

    #[test]
    fn under_rollback_only_confirmed_ticks_record_a_boundary() {
        let h = Handoff::new();
        let mut d = Driver::new();
        let mut g = fresh_game();
        let nv = NetView {
            rb_ready: true,
            rollback: true,
            ..net_view("あいて")
        };
        d.tick(&h, &mut g, Some(nv));
        // フレームの始まりに見えるのは予測のtickの後の状態。ここで終わっていたラウンドは巻き戻しで消えることがあるので記録しない。
        g.round_frames = 500;
        g.completed = 1;
        g.wins = [1, 0, 2];
        g.sides = [snap(5, 1, 0, 0, 10), snap(0, 0, 0, 0, 5)];
        d.tick(&h, &mut g, Some(nv));
        assert_eq!(g.boundary_reads, 0, "予測の状態の境目を読んだ");
        assert_eq!(d.summary().rounds[0], None);
        // 巻き戻して確定した状態に戻った。
        g.completed = 0;
        g.wins = [0, 0, 2];
        g.round_frames = 480;
        d.tick(&h, &mut g, Some(nv));
        assert_eq!(d.summary().rounds[0], None);
        // 本物の入力で進め直すと別のtickに別の勝者でラウンドが終わった。確定したtickの後に読む。
        g.round_frames = 503;
        g.completed = 1;
        g.wins = [0, 1, 2];
        g.sides = [snap(0, 2, 0, 0, 12), snap(4, 0, 0, 0, 5)];
        d.note_confirmed_tick(&mut g);
        assert_eq!(g.boundary_reads, 1);
        let b = d.summary().rounds[0].unwrap();
        assert_eq!((b.frames, b.wins), (503, [0, 1]));
        // その先の予測の状態は次のラウンドが終わっていても記録しない。確定した値も上書きしない。
        g.round_frames = 520;
        g.sides = [snap(0, 9, 0, 0, 99), snap(4, 9, 0, 0, 99)];
        d.tick(&h, &mut g, Some(nv));
        g.completed = 2;
        d.tick(&h, &mut g, Some(nv));
        g.completed = 1;
        d.tick(&h, &mut g, Some(nv));
        assert_eq!(g.boundary_reads, 1);
        assert_eq!(d.summary().rounds[0], Some(b));
        assert_eq!(d.summary().rounds[1], None);
        // 2ラウンド目も確定したtickの後に記録する。
        g.round_frames = 700;
        g.completed = 2;
        d.note_confirmed_tick(&mut g);
        assert_eq!(d.summary().rounds[1].unwrap().frames, 700);
        assert_eq!(d.summary().rounds[0], Some(b));
    }

    #[test]
    fn a_confirmed_tick_before_the_match_started_records_nothing() {
        let mut d = Driver::new();
        let mut g = FakeGame {
            completed: 1,
            ..fresh_game()
        };
        d.note_confirmed_tick(&mut g);
        assert_eq!(g.boundary_reads, 0);
        assert_eq!(d.summary(), MatchSummary::EMPTY);
    }

    #[test]
    fn a_boundary_that_disappears_in_the_frame_start_path_is_dropped_and_a_replayed_one_overwrites()
    {
        let h = Handoff::new();
        let mut d = Driver::new();
        let mut g = fresh_game();
        d.tick(&h, &mut g, None);
        g.completed = 1;
        g.round_frames = 100;
        d.tick(&h, &mut g, None);
        g.completed = 2;
        g.round_frames = 220;
        d.tick(&h, &mut g, None);
        assert_eq!(d.summary().rounds.iter().flatten().count(), 2);
        // 2ラウンド目の終わりが巻き戻しで消えた。もう一度終わるまで記録は残らない。
        g.completed = 1;
        d.tick(&h, &mut g, None);
        assert_eq!(d.summary().rounds.iter().flatten().count(), 1);
        // 別のtickでもう一度終わったらその値で置き換わる。
        g.completed = 2;
        g.round_frames = 231;
        d.tick(&h, &mut g, None);
        assert_eq!(d.summary().rounds[1].unwrap().frames, 231);
    }

    #[test]
    fn the_match_log_starts_after_loading_and_is_cleared_for_a_rematch() {
        let h = Handoff::new();
        let mut d = Driver::new();
        let mut g = FakeGame {
            loading: 1,
            utc: 1_790_000_000,
            ..fresh_game()
        };
        for _ in 0..3 {
            d.tick(&h, &mut g, None);
        }
        assert_eq!(d.summary().start_utc, None, "読み込み中に開始にした");
        g.loading = 0;
        g.utc = 1_790_000_100;
        d.tick(&h, &mut g, None);
        g.utc = 1_790_009_999;
        d.tick(&h, &mut g, None);
        assert_eq!(
            d.summary().start_utc,
            Some(1_790_000_100),
            "開始時刻はマッチの始まりの 1 回"
        );
        play_round(
            &mut d,
            &h,
            &mut g,
            None,
            50,
            0,
            [snap(1, 0, 0, 0, 1), snap(0, 0, 0, 0, 1)],
            5,
        );
        assert_eq!(d.summary().rounds.iter().flatten().count(), 1);
        // 再戦では場面2を抜けるtickの後も場面2のまま読み込みが始まる。前のマッチの記録は残らない。
        g.req = 10;
        d.tick(&h, &mut g, None);
        g.req = SCENE_MATCH;
        g.loading = 1;
        g.completed = 0;
        g.wins = [0, 0, 2];
        d.tick(&h, &mut g, None);
        assert_eq!(d.summary(), MatchSummary::EMPTY);
        g.loading = 0;
        g.utc = 1_790_000_300;
        d.tick(&h, &mut g, None);
        let s = d.summary();
        assert_eq!(s.start_utc, Some(1_790_000_300));
        assert_eq!(s.rounds.iter().flatten().count(), 0);
        // StoryなどMatch以外では記録しない。
        let mut d = Driver::new();
        let mut g = FakeGame {
            mode: 0,
            ..fresh_game()
        };
        d.tick(&h, &mut g, None);
        assert_eq!(d.summary().start_utc, None);
    }

    fn mk_net(rtt: u32, stalls: u64, rollback: bool) -> NetView {
        NetView {
            rtt_ms: Some(rtt),
            match_no: 3,
            rollback,
            totals: NetTotals {
                stalls,
                rewinds: if rollback { stalls * 10 } else { 0 },
                resim_ticks: if rollback { stalls * 30 } else { 0 },
            },
            ..net_view("あいて")
        }
    }

    fn read_detail(f: &Path) -> (Mark, higanr_core::replay_detail::MatchDetail) {
        let MarkRead::Found(m) = replay::read_mark(&fs::read(f).unwrap()).unwrap() else {
            panic!("印が読めない");
        };
        let det = m.detail.clone().expect("マッチの情報が無い");
        (m, det)
    }

    #[test]
    fn the_mark_carries_the_rounds_and_the_match_facts_of_a_net_match() {
        for rollback in [false, true] {
            let dir = temp_dir(if rollback {
                "detail_rb"
            } else {
                "detail_delay"
            });
            let h = Handoff::new();
            let mut d = Driver::new();
            let mut g = fresh_game();
            d.tick(&h, &mut g, Some(mk_net(30, 5, rollback)));
            let (mut w, log) = worker_net(Split::Peer);
            let mut os = FakeOs::at(&dir);
            w.step(&h, &mut os);
            assert_eq!(h.state(), ST_READY, "{}", log.text());
            // 1Pが2本取る。pingは30 → 50 → 40 ms、止まった数は5 → 6 → 7。
            let plan = [
                (
                    mk_net(30, 5, rollback),
                    120,
                    [snap(4, 2, 1, 1, 100), snap(0, 0, 0, 0, 50)],
                ),
                (
                    mk_net(50, 6, rollback),
                    90,
                    [snap(3, 3, 1, 1, 220), snap(0, 1, 0, 0, 60)],
                ),
            ];
            for (nv, len, at_end) in plan {
                if rollback {
                    // 確定したtickの後に記録する。フレームの始まりではラウンドの終わりを見ない。
                    let nv = Some(NetView {
                        rb_ready: true,
                        ..nv
                    });
                    for t in 1..=len {
                        g.round_frames = t;
                        d.tick(&h, &mut g, nv);
                        if t == len {
                            g.completed += 1;
                            g.wins[0] += 1;
                            g.sides = at_end;
                            d.note_confirmed_tick(&mut g);
                        }
                    }
                    g.round_frames = 0;
                } else {
                    play_round(&mut d, &h, &mut g, Some(nv), len, 0, at_end, 10);
                }
            }
            g.menu = 1;
            for _ in 0..MENU_SETTLE_TICKS {
                d.tick(&h, &mut g, Some(mk_net(40, 7, rollback)));
            }
            assert_eq!(h.state(), ST_USED);
            let f = dir
                .join(VAULT_DIR)
                .join("じぶん vs あいて")
                .join("th9_ud0001.rpy");
            fs::write(&f, synthetic_replay()).unwrap();
            w.step(&h, &mut os);
            assert!(log.text().contains("ラウンドの記録 2 件"), "{}", log.text());
            let (m, det) = read_detail(&f);
            assert_eq!(m.result, MatchResult::Win);
            assert_eq!(
                det.sync,
                Some(if rollback {
                    SyncKind::Rollback
                } else {
                    SyncKind::Delay
                })
            );
            assert_eq!(det.build, Some(BUILD_NUMBER));
            assert_eq!(det.start_utc, Some(1_790_000_000));
            assert_eq!(det.match_no, Some(3));
            let c = det.comm.expect("通信の要約");
            // 最初の1 tickから数える。ping 30は121+、50は90+、40は6のサンプル。中央値は30、最大は50。
            assert_eq!((c.ping_median_ms, c.ping_max_ms), (Some(30), Some(50)));
            assert_eq!(c.stalls, 2, "7 − 5（マッチの始まりの累計との差）");
            assert_eq!(
                (c.rewinds, c.resim_ticks),
                if rollback { (20, 60) } else { (0, 0) }
            );
            assert_eq!(det.rounds.len(), 2);
            assert_eq!(det.rounds[0].frames, 120);
            assert_eq!(det.rounds[1].frames, 90);
            assert_eq!(det.rounds[0].winner, Winner::P1);
            assert_eq!(det.rounds[1].c23, [Some(1), Some(1)], "差");
            assert_eq!(det.rounds_dropped, 0);
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_standalone_mark_has_the_rounds_but_no_net_keys() {
        let dir = temp_dir("detail_alone");
        let h = Handoff::new();
        let mut d = Driver::new();
        let mut g = fresh_game();
        d.tick(&h, &mut g, None);
        let (mut w, log) = worker(Split::Peer);
        let mut os = FakeOs::at(&dir);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY, "{}", log.text());
        play_round(
            &mut d,
            &h,
            &mut g,
            None,
            60,
            1,
            [snap(0, 0, 0, 0, 1), snap(3, 0, 0, 0, 2)],
            5,
        );
        g.wins = [0, 2, 2];
        g.menu = 1;
        for _ in 0..MENU_SETTLE_TICKS {
            d.tick(&h, &mut g, None);
        }
        let f = dir.join(VAULT_DIR).join("1P vs 2P").join("th9_ud0001.rpy");
        fs::write(&f, synthetic_replay()).unwrap();
        w.step(&h, &mut os);
        let (_, det) = read_detail(&f);
        assert_eq!((det.sync, det.match_no, det.comm), (None, None, None));
        assert_eq!(det.build, Some(BUILD_NUMBER));
        assert_eq!(det.start_utc, Some(1_790_000_000));
        assert_eq!(det.rounds.len(), 1);
        assert_eq!(det.rounds[0].winner, Winner::P2);
        let bytes = fs::read(&f).unwrap();
        let tail = String::from_utf8_lossy(&bytes[0xC0..]).into_owned();
        for k in ["\tsync=", "\tn=", "\tnet="] {
            assert!(!tail.contains(k), "{k}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_watcher_mark_has_the_rounds_of_the_watched_match_and_no_net_keys() {
        let dir = temp_dir("detail_watch");
        let h = Handoff::new();
        let mut d = Driver::new();
        let mut g = fresh_game();
        let watching = names_of("いちろう", "じろう");
        watch_tick(&mut d, &h, &mut g, watching);
        let (mut w, log) = worker_net(Split::Peer);
        let mut os = FakeOs::at(&dir);
        w.step(&h, &mut os);
        assert_eq!(h.state(), ST_READY, "{}", log.text());
        // 観戦者のゲームは配信された入力から同じマッチを再現するので対戦した2人と同じtickでラウンドが終わる。
        for (len, winner) in [(70, 1), (80, 1)] {
            for t in 1..=len {
                g.round_frames = t;
                if t == len {
                    g.completed += 1;
                    g.wins[winner] += 1;
                    g.sides = [snap(0, 0, 0, 0, 1), snap(2, 0, 0, 0, 1)];
                }
                watch_tick(&mut d, &h, &mut g, watching);
            }
        }
        g.menu = 1;
        for _ in 0..MENU_SETTLE_TICKS {
            watch_tick(&mut d, &h, &mut g, watching);
        }
        let f = dir
            .join(VAULT_DIR)
            .join("いちろう vs じろう")
            .join("th9_ud0001.rpy");
        fs::write(&f, synthetic_replay()).unwrap();
        w.step(&h, &mut os);
        let (m, det) = read_detail(&f);
        assert!(matches!(m.role, MarkRole::Watch { .. }));
        assert_eq!(det.rounds.len(), 2);
        assert_eq!(det.rounds[1].frames, 80);
        assert_eq!((det.sync, det.match_no, det.comm), (None, None, None));
        assert_eq!(det.start_utc, Some(1_790_000_000));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_game_thread_path_with_round_boundaries_does_not_allocate() {
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = fresh_game();
        g.names.reserve(4);
        g.paths.reserve(4);
        let nv = mk_net(33, 1, true);
        d.tick(
            &h,
            &mut g,
            Some(NetView {
                rb_ready: false,
                ..nv
            }),
        );
        let a0 = crate::test_alloc::count();
        for (len, winner) in [(40, 0usize), (30, 1), (20, 0)] {
            play_round(
                &mut d,
                &h,
                &mut g,
                Some(NetView {
                    rb_ready: false,
                    ..nv
                }),
                len,
                winner,
                [snap(1, 1, 1, 1, 1), snap(2, 2, 2, 2, 2)],
                3,
            );
        }
        let rb = NetView {
            rb_ready: true,
            ..nv
        };
        d.tick(&h, &mut g, Some(rb));
        g.completed += 1;
        d.note_confirmed_tick(&mut g);
        g.menu = 1;
        for _ in 0..(MENU_SETTLE_TICKS + 2) {
            d.tick(&h, &mut g, Some(nv));
        }
        let a1 = crate::test_alloc::count();
        assert_eq!(g.calls, 1, "保存の経路を通っていない");
        assert!(g.boundary_reads >= 4, "境目を読んでいない");
        assert_eq!(a1, a0, "ラウンドの記録でゲームのスレッドが確保した");
    }

    /// サイドのブロックの読み取り: 例外を出さない読み方（`MemRead`）だけを使う。ポインタが0のサイド・フィールドが読み取れないサイドは`None`。
    #[test]
    fn read_sides_reads_four_fields_and_the_score_and_gives_none_for_what_it_cannot_read() {
        use std::collections::HashMap;
        #[derive(Default)]
        struct Mem(HashMap<u32, u32>);
        impl MemRead for Mem {
            fn u32_at(&mut self, addr: u32) -> Option<u32> {
                self.0.get(&addr).copied()
            }
        }
        let (pp, sp) = ([0x100, 0x104], [0x108, 0x10C]);
        let (p1, p2, s1, s2) = (0x1000, 0x2000, 0x3000, 0x4000);
        let mut m = Mem::default();
        m.0.extend([(pp[0], p1), (pp[1], p2), (sp[0], s1), (sp[1], s2)]);
        for (base, v) in [(p1, 4), (p2, 9)] {
            m.0.extend([
                (base + PLAYER_LIFE, v),
                (base + PLAYER_SPELL_ATTACKS, v + 1),
                (base + PLAYER_BOSS_ATTACKS, v + 2),
                (base + PLAYER_BOSS_REVERSALS, v + 3),
            ]);
        }
        m.0.extend([(s1 + STATS_SCORE, 777), (s2 + STATS_SCORE, 888)]);
        let got = read_sides(&mut m, pp, sp);
        assert_eq!(got, [snap(4, 5, 6, 7, 777), snap(9, 10, 11, 12, 888)]);
        // 2PのPlayerが後始末済み（ポインタ0）なら2Pだけ読み取れない。
        m.0.insert(pp[1], 0);
        let got = read_sides(&mut m, pp, sp);
        assert_eq!((got[0], got[1]), (snap(4, 5, 6, 7, 777), None));
        // 1Pのカウンタのフィールドが1つ読み取れなければ1Pだけ読み取れない。
        m.0.insert(pp[1], p2);
        m.0.remove(&(p1 + PLAYER_BOSS_REVERSALS));
        let got = read_sides(&mut m, pp, sp);
        assert_eq!((got[0], got[1]), (None, snap(9, 10, 11, 12, 888)));
        // スコアのブロックが読み取れなければそのサイドは読み取れない（ライフだけを返すことはしない）。
        m.0.insert(p1 + PLAYER_BOSS_REVERSALS, 7);
        m.0.remove(&sp[0]);
        let got = read_sides(&mut m, pp, sp);
        assert_eq!(got[0], None);
        // アドレスの足し算があふれるポインタは読まない。
        m.0.insert(sp[0], s1);
        m.0.insert(pp[0], u32::MAX - 4);
        assert_eq!(read_sides(&mut m, pp, sp)[0], None);
    }

    #[test]
    fn the_summary_reaches_the_worker_through_the_handoff() {
        let h = Handoff::new();
        ready(&h);
        let mut d = Driver::new();
        let mut g = fresh_game();
        let nv = mk_net(61, 2, true);
        d.tick(&h, &mut g, Some(nv));
        play_round(
            &mut d,
            &h,
            &mut g,
            Some(NetView {
                rb_ready: false,
                ..nv
            }),
            55,
            1,
            [snap(1, 2, 3, 4, 5), snap(6, 7, 8, 9, 10)],
            0,
        );
        menu_ticks_net(&mut d, &h, &mut g, nv);
        assert_eq!(h.state(), ST_USED);
        let got = h.read_summary();
        assert_eq!(got, d.summary());
        assert_eq!(got.rounds[0].unwrap().frames, 55);
        assert_eq!(got.net.unwrap().match_no, 3);
        assert!(got.net.unwrap().rollback);
    }

    fn menu_ticks_net(d: &mut Driver, h: &Handoff, g: &mut FakeGame, nv: NetView) {
        g.menu = 1;
        for _ in 0..MENU_SETTLE_TICKS {
            d.tick(h, g, Some(nv));
        }
    }

    #[cfg(dev_assets)]
    #[test]
    fn addresses_appear_in_the_note() {
        const NOTE: &str = include_str!("../../../analysis/notes/th09_replay_save_M5b.md");
        let sig = REPLAY_SAVE_SIG
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(" ");
        let base = SAVE_EST_BASE.to_le_bytes();
        let want = [
            format!("`0x{REPLAY_SAVE_FN:08X}`"),
            format!("`{sig}`"),
            format!("`0x{MATCH_END_MENU:X}`"),
            format!("`0x{EXE_DIR:X}`（`char[0x{EXE_DIR_LEN:X}]`）"),
            format!(
                "`0x{:X}` の 5 バイトが `B9 {:02X} {:02X} {:02X} {:02X}`",
                SAVE_EST_BASE_SITE, base[0], base[1], base[2], base[3]
            ),
            format!(
                "`0x{:X} mov -0x{SAVE_EST_FLAGS_EBP:x}(%ebp,%esi,4),%eax`",
                MENU_SAVE_EST_LOOP
            ),
            format!("`0x00420CAB add $0x{SAVE_EST_PER_STAGE:x},%ecx`"),
            format!("`0x00420CB7 add $0x{SAVE_EST_PER_CHUNK:x},%ecx`"),
            format!("`0x00420CC5 cmp $0x{STAGES:x},%esi`"),
            format!("`0x00420CDA mov 0x{REPLAY_HEADER_PTR:x}(%edi),%esi`"),
            format!("0x{:X} 語", REPLAY_HEADER_LEN / 4),
            format!("= `+0x{REPLAY_HEADER_STAGE_FLAGS:X}`"),
            format!("`0x00420C8C lea 0x{REPLAY_STAGE_NODES:x}(%edi),%edx`"),
            format!("`0x00420CC2 add $0x{REPLAY_STAGE_STRIDE:x},%edx`"),
            format!("`0x00420CB4 mov 0x{REPLAY_NODE_NEXT:x}(%eax),%eax`"),
            format!("`0x00415D8A mov 0x{P1_WINS:x}(,%edi,4),%edx`"),
            format!("`0x00415D99 mov 0x{ROUNDS_REQUIRED:x},%ecx`"),
            format!("2P `0x{P2_WINS:X}`"),
            format!(
                "`[E − 0x{:X} + 4i]`",
                REPLAY_SAVE_FRAME_SHIFT + SAVE_EST_FLAGS_EBP
            ),
            format!("`[esi+4]+1 == {MENU_SETTLE_TICKS}`"),
            format!("`0x{GAME_MODE:X}` が {GAME_MODE_MATCH}（Match"),
            format!("`[0x{REPLAY_MANAGER_PTR:X}]` が 0 でない / `+0x{REPLAY_MODE:X}` が 0"),
            format!("読み込み `0x{LOADING:X}`"),
        ];
        for w in want {
            assert!(NOTE.contains(&w), "ノートに {w} が無い");
        }
        // 署名の先頭はpush ebp; mov ebp,esp（ebp = call の時点の esp − 8 の根拠）。
        assert_eq!(REPLAY_SAVE_SIG[..3], [0x55, 0x8B, 0xEC]);
        assert_eq!(REPLAY_SAVE_FRAME_SHIFT, 8);
        assert_eq!(P2_WINS - P1_WINS, 4);
        assert_eq!(RNG_BYTES, 12);
    }

    /// 単独の実行（保管庫の直下に保存する）で1マッチずつ保存していく検査の一式。
    struct NameRig {
        dir: PathBuf,
        h: Handoff,
        d: Driver,
        g: FakeGame,
        os: FakeOs,
        w: Worker,
        log: Log,
        notices: Arc<Mutex<Vec<String>>>,
        /// 名前を変えるときに失敗させるかどうか。trueなら`save`が予約を削除の共有なしで開いておき、ワーカーが終わったら閉じる。
        hold: bool,
    }

    impl NameRig {
        fn new(tag: &str, split: Split, template: &str) -> NameRig {
            NameRig::at(temp_dir(tag), split, template)
        }

        /// 既存のフォルダで始める（`dir`は消さない）。
        fn at(dir: PathBuf, split: Split, template: &str) -> NameRig {
            let log = Log::default();
            let notices = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&notices);
            let w = Worker::new(split, "じぶん".to_string(), false, Box::new(log.clone()))
                .with_problem_sink(Box::new(move |s| sink.lock().unwrap().push(s)))
                .with_name_template(template);
            let mut r = NameRig {
                os: FakeOs::at(&dir),
                dir,
                h: Handoff::new(),
                d: Driver::new(),
                g: fresh_game(),
                w,
                log,
                notices,
                hold: false,
            };
            r.d.tick(&r.h, &mut r.g, None);
            r.w.step(&r.h, &mut r.os);
            assert_eq!(r.h.state(), ST_READY, "{}", r.log.text());
            r
        }

        /// 1ラウンドのマッチ（2Pの勝ち）を保存し、次のマッチの予約ができるまで進める。
        /// ゲームの代わりに`bytes`を予約へ書く。戻り値: 書いた予約の名前（テンプレートの名前に変える前）。
        fn save(&mut self, bytes: &[u8]) -> String {
            play_round(
                &mut self.d,
                &self.h,
                &mut self.g,
                None,
                60,
                1,
                [snap(0, 0, 0, 0, 1), snap(3, 0, 0, 0, 2)],
                5,
            );
            self.g.wins = [0, 2, 2];
            self.g.menu = 1;
            for _ in 0..MENU_SETTLE_TICKS {
                self.d.tick(&self.h, &mut self.g, None);
            }
            assert_eq!(self.h.state(), ST_USED, "{}", self.log.text());
            let path = self.w.prepared.as_ref().unwrap().file.clone();
            fs::write(&path, bytes).unwrap();
            let name = shown_file(&path);
            let held = self.hold.then(|| {
                use std::os::windows::fs::OpenOptionsExt;
                OpenOptions::new()
                    .read(true)
                    .share_mode(1 | 2)
                    .open(&path)
                    .unwrap()
            });
            self.w.step(&self.h, &mut self.os);
            drop(held);
            self.g.menu = 0;
            self.g.req = 10;
            self.d.tick(&self.h, &mut self.g, None);
            self.g.req = SCENE_MATCH;
            self.g.completed = 0;
            self.g.wins = [0, 0, 2];
            self.d.tick(&self.h, &mut self.g, None);
            self.w.step(&self.h, &mut self.os);
            assert_eq!(self.h.state(), ST_READY, "{}", self.log.text());
            name
        }

        fn files(&self) -> Vec<String> {
            vault_files(&self.dir)
        }

        /// ゲームの再起動の代わりに新しい`Worker`・`Handoff`・`Driver`で同じフォルダから始める。
        /// 前の実行の予約は本物では古くなってから掃除される。ここでは待たずに消す。
        fn restart(self, template: &str) -> NameRig {
            let reserved = self.w.prepared.as_ref().unwrap().file.clone();
            let _ = fs::remove_file(reserved);
            let (dir, split) = (self.dir.clone(), self.w.split);
            std::mem::forget(self);
            NameRig::at(dir, split, template)
        }

        /// 次に確保している予約の名前。
        fn reserved(&self) -> String {
            shown_file(&self.w.prepared.as_ref().unwrap().file)
        }

        /// 本ログへ出た行のうち保存のたびに出る上限の行と保存成功の行を除いたもの。
        fn notices(&self) -> Vec<String> {
            let all = self.notices.lock().unwrap().clone();
            all.into_iter()
                .filter(|l| !is_limit_line(l) && !is_saved_line(l))
                .collect()
        }

        /// 保存のたびに出る保存成功の行。
        fn saved_lines(&self) -> Vec<String> {
            let all = self.notices.lock().unwrap().clone();
            all.into_iter().filter(|l| is_saved_line(l)).collect()
        }

        /// 保存のたびに出る上限の行。
        fn limit_lines(&self) -> Vec<String> {
            let all = self.notices.lock().unwrap().clone();
            all.into_iter().filter(|l| is_limit_line(l)).collect()
        }

        /// 単独の実行（`Split::Flat`）・既定の環境での名前の上限。
        fn limit(&self) -> higanr_core::replay_name_limit::NameLimit {
            let dir = format!("{}/{VAULT_DIR}", self.dir.display());
            name_limit(&dir, None, false)
        }
    }

    fn is_limit_line(l: &str) -> bool {
        l.starts_with("リプレイ名の上限:")
    }

    fn is_saved_line(l: &str) -> bool {
        l.starts_with("自動保存: ") && l.contains(" を保存しました（")
    }

    impl Drop for NameRig {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn match_replay(p1: u8, p2: u8, frames: usize) -> Vec<u8> {
        use higanr_core::replay_build::{BuildSpec, build_replay};
        let mut spec = BuildSpec::match_replay(0x60, vec![0; frames], vec![0; frames]);
        spec.stages[0].p1_character = p1;
        spec.stages[0].p2_character = p2;
        build_replay(&spec)
    }

    #[test]
    fn the_default_name_template_saves_exactly_as_before() {
        for template in ["th9_ud{num}", "TH9_UD{NUM}.rpy"] {
            let mut r = NameRig::new("name_default", Split::Flat, template);
            assert_eq!(r.save(&match_replay(0, 1, 30)), "th9_ud0001.rpy");
            assert_eq!(r.reserved(), "th9_ud0002.rpy");
            assert_eq!(r.save(&match_replay(0, 1, 31)), "th9_ud0002.rpy");
            assert_eq!(
                r.files(),
                ["th9_ud0001.rpy", "th9_ud0002.rpy", "th9_ud0003.rpy"]
            );
            assert!(!r.log.text().contains("名前:"), "{}", r.log.text());
            assert!(r.notices().is_empty(), "{:?}", r.notices());
        }
    }

    #[test]
    fn a_template_renames_the_saved_file_from_the_finished_replay() {
        let mut r = NameRig::new(
            "name_full",
            Split::Flat,
            "th9_ud{date}-{time}_{1Pchara}VS{2Pchara}_{round}R_{winner}win",
        );
        let bytes = match_replay(4, 15, 30);
        let reserved = r.save(&bytes);
        assert_eq!(reserved, "th9_ud0001.rpy");
        let want = "th9_ud20260928-0708_ReisenVSLunasa_1R_2Pwin.rpy";
        let files = r.files();
        assert!(files.contains(&want.to_string()), "{files:?}");
        assert!(!files.contains(&reserved), "予約の名前が残った: {files:?}");
        let saved = fs::read(r.dir.join(VAULT_DIR).join(want)).unwrap();
        assert_eq!(&saved[..bytes.len()], &bytes[..], "中身は変えない");
        assert!(matches!(
            replay::read_mark(&saved).unwrap(),
            MarkRead::Found(_)
        ));
        assert!(r.notices().is_empty(), "{:?}", r.notices());
    }

    #[test]
    fn num_does_not_repeat_after_a_rename() {
        let mut r = NameRig::new("name_num", Split::Flat, "{num}-a");
        assert_eq!(r.save(&match_replay(0, 1, 30)), "th9_ud0001.rpy");
        assert_eq!(r.reserved(), "th9_ud0002.rpy", "付け替えた番号の次");
        assert_eq!(r.save(&match_replay(0, 1, 31)), "th9_ud0002.rpy");
        assert_eq!(r.save(&match_replay(0, 1, 32)), "th9_ud0003.rpy");
        assert_eq!(
            r.files(),
            ["0001-a.rpy", "0002-a.rpy", "0003-a.rpy", "th9_ud0004.rpy"]
        );
    }

    #[test]
    fn num_continues_after_a_restart_from_the_names_already_in_the_folder() {
        let mut r = NameRig::new("name_restart", Split::Flat, "{num}-a");
        r.save(&match_replay(0, 1, 30));
        r.save(&match_replay(0, 1, 31));
        let mut r = r.restart("{num}-a");
        assert_eq!(r.reserved(), "th9_ud0003.rpy", "前の走りの最大の次");
        assert_eq!(r.save(&match_replay(0, 1, 32)), "th9_ud0003.rpy");
        assert_eq!(
            r.files(),
            ["0001-a.rpy", "0002-a.rpy", "0003-a.rpy", "th9_ud0004.rpy"]
        );
        // 別のテンプレートで始めればそのテンプレートで作った名前だけを数える。
        let r = r.restart("{num}-b");
        assert_eq!(r.reserved(), "th9_ud0001.rpy");
    }

    #[test]
    fn num_continues_after_a_restart_when_the_names_were_cut_after_the_number() {
        let template = format!("{{num}}{}", "a".repeat(300));
        let mut r = NameRig::new("name_restart_cut", Split::Flat, &template);
        r.save(&match_replay(0, 1, 30));
        r.save(&match_replay(0, 1, 31));
        let tail = "a".repeat(r.limit().units - 4);
        let mut r = r.restart(&template);
        assert_eq!(r.reserved(), "th9_ud0003.rpy", "切られた名前の番号の次");
        r.save(&match_replay(0, 1, 32));
        assert_eq!(
            r.files(),
            [
                format!("0001{tail}.rpy"),
                format!("0002{tail}.rpy"),
                format!("0003{tail}.rpy"),
                "th9_ud0004.rpy".to_string(),
            ]
        );
    }

    #[test]
    fn the_default_template_still_fills_the_lowest_free_number_after_a_restart() {
        let mut r = NameRig::new("name_restart_default", Split::Flat, "th9_ud{num}");
        r.save(&match_replay(0, 1, 30));
        r.save(&match_replay(0, 1, 31));
        fs::remove_file(r.dir.join(VAULT_DIR).join("th9_ud0001.rpy")).unwrap();
        let r = r.restart("th9_ud{num}");
        assert_eq!(r.reserved(), "th9_ud0001.rpy", "穴を埋める従来の動き");
    }

    #[test]
    fn a_duplicate_name_gets_a_suffix_and_never_overwrites() {
        let mut r = NameRig::new("name_dup", Split::Flat, "same");
        let first = match_replay(0, 1, 30);
        let second = match_replay(0, 1, 40);
        r.save(&first);
        r.save(&second);
        r.save(&match_replay(0, 1, 50));
        assert_eq!(
            r.files(),
            ["same.rpy", "same_2.rpy", "same_3.rpy", "th9_ud0004.rpy"]
        );
        let read = |n: &str| fs::read(r.dir.join(VAULT_DIR).join(n)).unwrap();
        assert_eq!(&read("same.rpy")[..first.len()], &first[..]);
        assert_eq!(&read("same_2.rpy")[..second.len()], &second[..]);
    }

    #[test]
    fn an_existing_unrelated_file_is_not_replaced() {
        let mut r = NameRig::new("name_keep", Split::Flat, "x");
        let other = r.dir.join(VAULT_DIR).join("x.rpy");
        fs::write(&other, b"someone else's").unwrap();
        r.save(&match_replay(0, 1, 30));
        assert_eq!(fs::read(&other).unwrap(), b"someone else's");
        assert!(
            r.files().contains(&"x_2.rpy".to_string()),
            "{:?}",
            r.files()
        );
    }

    #[test]
    fn a_bad_template_saves_under_the_default_and_says_so_once() {
        for (template, why) in [
            ("a{foo}", "不明な置き換え {foo}"),
            ("a}b", "対応する { の無い }"),
            ("a{num", "閉じていない {"),
        ] {
            let mut r = NameRig::new("name_bad", Split::Flat, template);
            r.save(&match_replay(0, 1, 30));
            r.save(&match_replay(0, 1, 31));
            assert_eq!(
                r.files(),
                ["th9_ud0001.rpy", "th9_ud0002.rpy", "th9_ud0003.rpy"]
            );
            assert_eq!(
                r.notices(),
                [format!(
                    "リプレイのファイル名: 記法が不適切です（{why}）。th9_ud{{num}} で保存します。"
                )]
            );
        }
    }

    /// 上限を越えたら切って保存する。`{num}`は切られて残らない。そのため2回目は同じ名前になり`_2`で重ねる（上書きしない）。
    #[test]
    fn a_name_over_the_limit_is_cut_and_a_later_save_does_not_overwrite() {
        let mut r = NameRig::new(
            "name_long",
            Split::Flat,
            &format!("{}{{num}}", "a".repeat(300)),
        );
        let limit = r.limit();
        assert!(limit.units >= 100, "{limit:?}");
        r.save(&match_replay(0, 1, 30));
        r.save(&match_replay(0, 1, 31));
        let cut = "a".repeat(limit.units);
        let files = r.files();
        assert_eq!(files.len(), 3, "{files:?}");
        assert!(files.contains(&format!("{cut}.rpy")), "{files:?}");
        assert!(files.contains(&format!("{cut}_2.rpy")), "{files:?}");
        assert!(files.contains(&"th9_ud0003.rpy".to_string()), "{files:?}");
        let cut_line = format!(
            "リプレイ名: 304 文字を {} 文字に切り捨てました。",
            limit.units
        );
        assert_eq!(r.notices(), [cut_line.clone(), cut_line]);
    }

    /// 保存のたびに上限を1行ずつ出す。パスそのものは書かない。
    #[test]
    fn every_save_with_a_template_logs_the_limit_without_the_path() {
        let mut r = NameRig::new("name_limit_log", Split::Flat, "x{num}");
        r.save(&match_replay(0, 1, 30));
        r.save(&match_replay(0, 1, 31));
        let want = r.limit().describe();
        assert_eq!(r.limit_lines(), [want.clone(), want.clone()]);
        assert!(want.starts_with("リプレイ名の上限: "), "{want}");
        let dir = r.dir.to_string_lossy().to_string();
        assert!(r.limit_lines().iter().all(|l| !l.contains(&dir)));
        assert!(r.notices().is_empty(), "{:?}", r.notices());
    }

    /// 既定の名前（テンプレートなし）は付け替えないので上限の行は出ない。
    #[test]
    fn the_default_template_logs_no_limit() {
        let mut r = NameRig::new("name_limit_default", Split::Flat, "th9_ud{num}");
        r.save(&match_replay(0, 1, 30));
        assert!(r.limit_lines().is_empty());
    }

    /// VirtualStoreの置き場として`r.dir\local`を使い、`file_name`の保存先と差し替え先のパスを返す。
    fn with_virtual_env(r: &mut NameRig, file_name: &str) -> (PathBuf, PathBuf) {
        let local = r.dir.join("local").to_string_lossy().to_string();
        let dir = r.dir.to_string_lossy().to_string();
        r.w.name_env = NameEnv {
            wine: false,
            protected_roots: vec![dir.clone()],
            local_app_data: local.clone(),
        };
        let v = virtual_store_dir(&format!("{dir}\\{VAULT_DIR}"), &[dir], &local).unwrap();
        (
            r.dir.join(VAULT_DIR).join(file_name),
            PathBuf::from(v).join(file_name),
        )
    }

    /// 差し替え先にファイルを作る。
    fn make_virtual_copy(v: &Path) {
        fs::create_dir_all(v.parent().unwrap()).unwrap();
        fs::write(v, b"copy").unwrap();
    }

    fn last_saved_line(r: &NameRig) -> String {
        r.saved_lines().pop().unwrap_or_default()
    }

    #[test]
    fn a_save_logs_one_line_per_match_in_the_agreed_form() {
        let mut r = NameRig::new("saved_form", Split::Flat, "th9_ud{num}");
        r.save(&match_replay(0, 1, 30));
        r.save(&match_replay(0, 1, 31));
        // 環境の指定がないので差し替え先を調べられない。
        let want = "自動保存: th9_ud0001.rpy を保存しました（保存先 Replay_HiganRTool・VirtualStore への差し替え 確認不能）";
        assert_eq!(r.saved_lines()[0], want);
        assert_eq!(r.saved_lines().len(), 2, "マッチごとに1行");
    }

    /// 差し替え先になければ「なし」。ほかの名前のファイルがあっても「あり」にならない。
    #[test]
    fn no_virtual_copy_is_reported_as_none() {
        let mut r = NameRig::new("saved_vs_none", Split::Flat, "x");
        let (_, v) = with_virtual_env(&mut r, "x.rpy");
        make_virtual_copy(&v.with_file_name("other.rpy"));
        r.save(&match_replay(0, 1, 30));
        let line = last_saved_line(&r);
        assert!(line.contains("自動保存: x.rpy を保存しました（"), "{line}");
        assert!(line.ends_with("VirtualStore への差し替え なし）"), "{line}");
    }

    /// 保存したパスと差し替え先が同じファイルなら「あり」、別のファイルなら「同名の別のファイルあり」。
    #[test]
    fn a_virtual_copy_is_present_only_when_it_is_the_saved_file() {
        for (same, tail) in [
            (true, "VirtualStore への差し替え あり）"),
            (
                false,
                "VirtualStore への差し替え なし・VirtualStore に同名の別のファイルあり）",
            ),
        ] {
            let mut r = NameRig::new("saved_vs_id", Split::Flat, "x");
            let (real, v) = with_virtual_env(&mut r, "x.rpy");
            make_virtual_copy(&v);
            r.os.ids.push((real, (7, 0, 1)));
            r.os.ids.push((v, (7, 0, if same { 1 } else { 2 })));
            r.save(&match_replay(0, 1, 30));
            let line = last_saved_line(&r);
            assert!(line.ends_with(tail), "{same}: {line}");
        }
    }

    /// 差し替え先にあっても保存したパスか差し替え先が開けなければ確認不能。
    #[test]
    fn an_unopenable_path_makes_the_virtual_copy_unknown() {
        for open_real in [false, true] {
            let mut r = NameRig::new("saved_vs_open", Split::Flat, "x");
            let (real, v) = with_virtual_env(&mut r, "x.rpy");
            make_virtual_copy(&v);
            if open_real {
                r.os.ids.push((real, (7, 0, 1)));
            } else {
                r.os.ids.push((v, (7, 0, 1)));
            }
            r.save(&match_replay(0, 1, 30));
            let line = last_saved_line(&r);
            assert!(
                line.ends_with("VirtualStore への差し替え 確認不能）"),
                "{line}"
            );
        }
    }

    /// 名前のテンプレートで付けたファイル名の中の1P・2Pの名前は伏せる。
    #[test]
    fn the_saved_line_masks_player_names_in_the_file_name() {
        let mut r = NameRig::new("saved_mask", Split::Flat, "{1Pname}vs{2Pname}_{num}");
        r.save(&match_replay(0, 1, 30));
        assert!(r.files().contains(&"1Pvs2P_0001.rpy".to_string()));
        let line = &r.saved_lines()[0];
        assert!(
            line.starts_with("自動保存: <1P の名前>vs<2P の名前>_0001.rpy を保存しました（"),
            "{line}"
        );
        assert!(!line.contains("1Pvs"), "{line}");
    }

    /// 名前と同じ文字が名前以外の所にあっても名前が入った位置だけを伏せる。
    #[test]
    fn the_saved_line_masks_by_position_not_by_text() {
        let mut r = NameRig::new("saved_mask_pos", Split::Flat, "1P{1Pname}-{num}");
        r.save(&match_replay(0, 1, 30));
        assert!(r.files().contains(&"1P1P-0001.rpy".to_string()));
        let line = &r.saved_lines()[0];
        assert!(
            line.starts_with("自動保存: 1P<1P の名前>-0001.rpy を保存しました（"),
            "{line}"
        );
    }

    /// 上限で名前の途中が切れて末尾に残った分も伏せる。
    #[test]
    fn the_saved_line_masks_a_player_name_cut_by_the_limit() {
        let r = NameRig::new("saved_mask_cut", Split::Flat, "x");
        let limit = r.limit();
        drop(r);
        let template = format!("{}{{1Pname}}", "a".repeat(limit.units - 1));
        let mut r = NameRig::new("saved_mask_cut", Split::Flat, &template);
        r.save(&match_replay(0, 1, 30));
        let cut = format!("{}1", "a".repeat(limit.units - 1));
        assert!(r.files().contains(&format!("{cut}.rpy")), "{:?}", r.files());
        let line = &r.saved_lines()[0];
        assert!(
            line.starts_with(&format!(
                "自動保存: {}<1P の名前>.rpy を保存しました（",
                "a".repeat(limit.units - 1)
            )),
            "{line}"
        );
    }

    /// 重複の`_2`などは名前の範囲に入らないので伏せずに残る。
    #[test]
    fn the_saved_line_keeps_the_duplicate_suffix() {
        let mut r = NameRig::new("saved_mask_dup", Split::Flat, "{1Pname}");
        r.save(&match_replay(0, 1, 30));
        r.save(&match_replay(0, 1, 31));
        let lines = r.saved_lines();
        assert!(
            lines[0].starts_with("自動保存: <1P の名前>.rpy を"),
            "{lines:?}"
        );
        assert!(
            lines[1].starts_with("自動保存: <1P の名前>_2.rpy を"),
            "{lines:?}"
        );
    }

    /// 付け替えの失敗の行のファイル名も名前を伏せる（重複が上限を越えた場合）。
    #[test]
    fn the_duplicate_overflow_line_masks_player_names() {
        let mut r = NameRig::new("saved_dup_over", Split::Flat, "{1Pname}vs{2Pname}");
        let vault = r.dir.join(VAULT_DIR);
        fs::create_dir_all(&vault).unwrap();
        for k in 1..=DUP_LIMIT {
            fs::write(vault.join(candidate_file("1Pvs2P", k)), b"x").unwrap();
        }
        r.save(&match_replay(0, 1, 30));
        let notices = r.notices();
        let over = format!(
            "自動保存: リプレイのファイル名: <1P の名前>vs<2P の名前> の重複が {DUP_LIMIT} 件を越えました。名前は変えません。"
        );
        assert!(notices.contains(&over), "{notices:?}");
        assert!(notices.iter().all(|l| !l.contains("1Pvs2P")), "{notices:?}");
    }

    /// 付け替えの失敗の行のファイル名も名前を伏せる（付け替え先を作れない場合）。
    #[test]
    fn the_cannot_create_line_masks_player_names() {
        let mut r = NameRig::new("saved_create_fail", Split::Flat, "{1Pname}vs{2Pname}");
        // 同じ名前のフォルダがあると付け替え先のファイルを作れない。
        fs::create_dir_all(r.dir.join(VAULT_DIR).join("1Pvs2P.rpy")).unwrap();
        r.save(&match_replay(0, 1, 30));
        let notices = r.notices();
        let line = notices
            .iter()
            .find(|l| l.contains("を作れません"))
            .unwrap_or_else(|| panic!("{notices:?}"));
        assert!(
            line.contains("リプレイのファイル名: <1P の名前>vs<2P の名前>.rpy を作れません"),
            "{line}"
        );
        assert!(!line.contains("1Pvs2P"), "{line}");
    }

    /// 付け替えの失敗の行のファイル名も名前を伏せる（付け替えの失敗）。
    #[test]
    fn the_rename_failure_line_masks_player_names() {
        let mut r = NameRig::new("saved_rename_fail", Split::Flat, "{1Pname}vs{2Pname}");
        // 予約の名前を共有の削除を許さずに開いておくと付け替えが断られる。
        r.hold = true;
        r.save(&match_replay(0, 1, 30));
        let notices = r.notices();
        let line = notices
            .iter()
            .find(|l| l.contains("に変えられません"))
            .unwrap_or_else(|| panic!("{notices:?}"));
        assert!(
            line.contains(" を <1P の名前>vs<2P の名前>.rpy に変えられません"),
            "{line}"
        );
        assert!(!line.contains("1Pvs2P"), "{line}");
        assert!(r.saved_lines().iter().all(|l| !l.contains("1Pvs2P")));
    }

    /// 付け替えたことを書く詳しい記録（`_replay.log`）の行も名前を伏せる。
    #[test]
    fn the_renamed_line_of_the_detail_log_masks_player_names() {
        let mut r = NameRig::new("renamed_mask", Split::Flat, "{1Pname}vs{2Pname}_{num}");
        r.save(&match_replay(0, 1, 30));
        assert!(r.files().contains(&"1Pvs2P_0001.rpy".to_string()));
        let text = r.log.text();
        assert!(
            text.contains(" を <1P の名前>vs<2P の名前>_0001.rpy に変えた"),
            "{text}"
        );
        assert!(!text.contains("1Pvs2P"), "{text}");
    }

    /// 保存先の名前（相手の名前が入る）は書かない。
    #[test]
    fn the_saved_line_does_not_name_a_peer_folder() {
        let mut r = NameRig::new("saved_place", Split::Peer, "th9_ud{num}");
        r.save(&match_replay(0, 1, 30));
        let line = &r.saved_lines()[0];
        assert!(
            line.contains("保存先 Replay_HiganRTool の下のフォルダ・"),
            "{line}"
        );
        assert!(!line.contains("vs"), "{line}");
    }

    /// 保護された場所では差し替え先のパスの方が長いのでそちらで数える。
    #[test]
    fn a_protected_folder_is_counted_by_its_virtual_store_path() {
        let mut r = NameRig::new(
            "name_limit_virtual",
            Split::Flat,
            &format!("{}{{num}}", "a".repeat(300)),
        );
        let plain = r.limit();
        r.w.name_env = NameEnv {
            wine: false,
            protected_roots: vec![r.dir.to_string_lossy().to_string()],
            local_app_data: format!("C:\\{}", "L".repeat(30)),
        };
        r.save(&match_replay(0, 1, 30));
        let lines = r.limit_lines();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("VirtualStore で計算"), "{lines:?}");
        let dir = r.dir.to_string_lossy().to_string();
        let rest = &dir[2..];
        let v = format!("C:\\{}\\VirtualStore{rest}\\{VAULT_DIR}", "L".repeat(30));
        let want = name_limit(&v, None, false);
        assert!(want.units < plain.units, "{want:?} {plain:?}");
        let cut = "a".repeat(want.units);
        assert!(r.files().contains(&format!("{cut}.rpy")), "{:?}", r.files());
    }

    /// Wineでは名前をUTF-8のバイト数でも数え、文字の途中では切らない。
    #[test]
    fn on_wine_the_name_is_also_cut_by_utf8_bytes() {
        let mut r = NameRig::new(
            "name_limit_wine",
            Split::Flat,
            &format!("{}{{num}}", "全".repeat(200)),
        );
        r.w.name_env.wine = true;
        let limit = r.limit();
        r.save(&match_replay(0, 1, 30));
        let chars = limit.units.min(247 / 3);
        let cut = "全".repeat(chars);
        assert!(cut.len() <= 247);
        assert!(r.files().contains(&format!("{cut}.rpy")), "{:?}", r.files());
        let line = &r.limit_lines()[0];
        assert!(line.contains("UTF-8 で 247 バイト"), "{line}");
        assert!(line.contains("Wine でバイト数も計算"), "{line}");
    }

    /// 保存先のフォルダが長すぎて名前が`MIN_BODY`文字に満たないときはテンプレートを使わず予約の名前のまま保存する。
    #[test]
    fn a_folder_that_leaves_no_room_keeps_the_reserved_name_and_says_so() {
        let mut r = NameRig::new(
            "name_limit_narrow",
            Split::Flat,
            &format!("{}{{num}}", "a".repeat(300)),
        );
        r.w.name_env = NameEnv {
            wine: false,
            protected_roots: vec![r.dir.to_string_lossy().to_string()],
            local_app_data: format!("C:\\{}", "L".repeat(250)),
        };
        r.save(&match_replay(0, 1, 30));
        assert_eq!(r.files(), ["th9_ud0001.rpy", "th9_ud0002.rpy"]);
        let notices = r.notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            notices[0].starts_with("リプレイ名: 保存先のフォルダが長すぎます（名前の上限 "),
            "{notices:?}"
        );
        assert!(
            notices[0].ends_with("th9_ud{num} で保存します。"),
            "{notices:?}"
        );
    }

    #[test]
    fn forbidden_characters_become_a_hyphen_and_the_name_is_still_used() {
        let mut r = NameRig::new("name_forbidden", Split::Flat, "a:b*{num}日本");
        r.save(&match_replay(0, 1, 30));
        let files = r.files();
        assert!(files.contains(&"a-b-0001日本.rpy".to_string()), "{files:?}");
        assert!(r.notices().is_empty(), "{:?}", r.notices());
    }

    #[test]
    fn a_reserved_windows_name_keeps_the_reserved_name_and_says_so_every_save() {
        let mut r = NameRig::new("name_reserved", Split::Flat, "con");
        r.save(&match_replay(0, 1, 30));
        r.save(&match_replay(0, 1, 31));
        assert_eq!(
            r.files(),
            ["th9_ud0001.rpy", "th9_ud0002.rpy", "th9_ud0003.rpy"]
        );
        assert_eq!(
            r.notices(),
            [
                "自動保存: リプレイのファイル名: Windows の予約名。th9_ud0001.rpy の名前は変えません。",
                "自動保存: リプレイのファイル名: Windows の予約名。th9_ud0002.rpy の名前は変えません。"
            ]
        );
    }

    #[test]
    fn a_replay_that_cannot_be_read_keeps_its_name_and_is_logged() {
        let mut r = NameRig::new("name_unread", Split::Flat, "{1Pchara}");
        r.save(&synthetic_replay());
        assert_eq!(r.files(), ["th9_ud0001.rpy", "th9_ud0002.rpy"]);
        let n = r.notices();
        assert_eq!(n.len(), 1, "{n:?}");
        assert!(n[0].contains("{1Pchara} をリプレイから読めない"), "{n:?}");
        assert!(n[0].contains("名前は変えません"), "{n:?}");
        // 読む必要がないテンプレートは読み取れないリプレイでも付け替える。
        let mut r = NameRig::new("name_unread2", Split::Flat, "{num}_{date}-{time}");
        r.save(&synthetic_replay());
        assert_eq!(r.files(), ["0001_20260928-0708.rpy", "th9_ud0002.rpy"]);
    }

    #[test]
    fn a_templated_pack50_counts_files_by_rpy_and_moves_on_after_50() {
        let mut r = NameRig::new("name_pack", Split::Pack50, "{num}-a");
        assert!(r.notices().is_empty(), "{:?}", r.notices());
        for i in 0..51 {
            r.save(&match_replay(0, 1, 30 + i));
        }
        let files = r.files();
        let in_folder = |f: &str| files.iter().filter(|n| n.starts_with(f)).count();
        assert_eq!(in_folder("0001/"), 50, "{files:?}");
        for n in [1, 25, 26, 50] {
            let want = format!("0001/{n:04}-a.rpy");
            assert!(files.contains(&want), "{want} が無い: {files:?}");
        }
        assert!(
            files.contains(&"0002/0001-a.rpy".to_string()),
            "51 本目が次のフォルダの 1 本目: {files:?}"
        );
        assert_eq!(in_folder("0002/"), 2, "51 本目と、次の予約: {files:?}");
        assert!(
            files.contains(&"0002/th9_ud0002.rpy".to_string()),
            "{files:?}"
        );
    }

    #[test]
    fn a_templated_pack50_num_is_the_place_in_the_folder_not_the_reserved_number() {
        let dir = temp_dir("name_pack_place");
        let folder = dir.join(VAULT_DIR).join("0001");
        fs::create_dir_all(&folder).unwrap();
        for n in ["old1.rpy", "old2.rpy", "old3.rpy", "memo.txt"] {
            fs::write(folder.join(n), b"x").unwrap();
        }
        let mut r = NameRig::at(dir, Split::Pack50, "{num}-a");
        assert_eq!(r.reserved(), "th9_ud0001.rpy");
        r.save(&match_replay(0, 1, 30));
        assert!(folder.join("0004-a.rpy").is_file(), "{:?}", r.files());
    }

    #[test]
    fn the_default_pack50_is_unchanged() {
        let mut r = NameRig::new("name_pack_default", Split::Pack50, "th9_ud{num}");
        assert_eq!(r.reserved(), "th9_01.rpy");
        assert_eq!(r.save(&match_replay(0, 1, 30)), "th9_01.rpy");
        assert_eq!(r.reserved(), "th9_02.rpy", "枠の名前の空きで数える");
        for i in 0..49 {
            r.save(&match_replay(0, 1, 31 + i));
        }
        let files = r.files();
        assert_eq!(files.iter().filter(|n| n.starts_with("0001/")).count(), 50);
        assert!(
            files.contains(&"0001/th9_ud0025.rpy".to_string()),
            "{files:?}"
        );
        assert_eq!(r.reserved(), "th9_01.rpy");
        assert!(
            files.contains(&"0002/th9_01.rpy".to_string()),
            "51 本目の予約は次のフォルダ: {files:?}"
        );
        assert!(r.notices().is_empty());
    }

    /// `th9_ud0001`〜`th9_ud9999`を0バイトで置いて番号を使い切ったフォルダにする。
    fn fill_ud(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        for n in 1..=9999 {
            fs::File::create(dir.join(format!("th9_ud{n:04}.rpy"))).unwrap();
        }
    }

    #[test]
    fn an_exhausted_folder_goes_on_in_a_numbered_branch_of_the_same_name() {
        let dir = temp_dir("name_branch");
        let vault = dir.join(VAULT_DIR);
        fill_ud(&vault.join("1P vs 2P"));
        fill_ud(&vault.join("1P vs 2P_2"));
        let mut r = NameRig::at(dir, Split::Peer, "{num}-a");
        assert_eq!(
            r.w.prepared.as_ref().unwrap().file,
            vault.join("1P vs 2P_3").join("th9_ud0001.rpy")
        );
        r.save(&match_replay(0, 1, 30));
        assert!(vault.join("1P vs 2P_3").join("0001-a.rpy").is_file());
        assert_eq!(r.reserved(), "th9_ud0002.rpy", "枝のフォルダで数え直す");
        assert!(!vault.join("1P vs 2P").join("0001-a.rpy").exists());
    }

    #[test]
    fn a_flat_vault_branches_into_an_underscore_folder() {
        let dir = temp_dir("name_branch_flat");
        let vault = dir.join(VAULT_DIR);
        fill_ud(&vault);
        let mut r = NameRig::at(dir, Split::Flat, "th9_ud{num}");
        assert_eq!(
            r.w.prepared.as_ref().unwrap().file,
            vault.join("_2").join("th9_ud0001.rpy")
        );
        assert_eq!(r.save(&match_replay(0, 1, 30)), "th9_ud0001.rpy");
        assert_eq!(r.reserved(), "th9_ud0002.rpy");
    }

    #[test]
    fn the_mark_placeholders_come_from_the_mark_the_worker_just_wrote() {
        let mut r = NameRig::new(
            "name_mark",
            Split::Flat,
            "{1Pname}vs{2Pname}_{wins}_{side}_{result}_{sync}_{delay}_{ping}_{length}_{rlifes}",
        );
        r.save(&match_replay(0, 1, 30));
        assert_eq!(
            r.files(),
            [
                "1Pvs2P_0vs1_1P_lose_none_0F_0ms_0m01s_0vs3.rpy",
                "th9_ud0002.rpy"
            ]
        );
        assert!(r.notices().is_empty(), "{:?}", r.notices());
    }

    /// 印の値で上限を越えても切って保存する。
    #[test]
    fn a_mark_placeholder_that_overflows_the_limit_is_cut() {
        let r = NameRig::new("name_mark_long", Split::Flat, "x");
        let limit = r.limit();
        drop(r);
        let template = format!("{}{{wins}}", "a".repeat(limit.units - 3));
        let mut r = NameRig::new("name_mark_long", Split::Flat, &template);
        r.save(&match_replay(0, 1, 30));
        let cut = format!("{}0vs", "a".repeat(limit.units - 3));
        assert_eq!(
            r.files(),
            [format!("{cut}.rpy"), "th9_ud0002.rpy".to_string()]
        );
        assert_eq!(
            r.notices(),
            [format!(
                "リプレイ名: {} 文字を {} 文字に切り捨てました。",
                limit.units + 1,
                limit.units
            )]
        );
    }

    #[test]
    fn a_template_without_num_never_branches_and_stops_with_the_old_message() {
        let dir = temp_dir("name_branch_nonum");
        let vault = dir.join(VAULT_DIR);
        fill_ud(&vault);
        let h = Handoff::new();
        publish(&h, None);
        let (w, log) = worker(Split::Flat);
        let mut w = w.with_name_template("fixed-name");
        let mut os = FakeOs::at(&dir);
        w.step(&h, &mut os);
        assert_ne!(h.state(), ST_READY);
        assert!(!vault.join("_2").exists(), "{{num}} が無いのに枝を作った");
        assert!(
            log.text().contains("th9_ud9999.rpy まで使用済みです"),
            "{}",
            log.text()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// `{num}-a`の形に付け替え済みの名前を1〜`last`まで置く。
    fn fill_renamed(dir: &Path, last: u16) {
        fs::create_dir_all(dir).unwrap();
        for n in 1..=last {
            fs::File::create(dir.join(format!("{n:04}-a.rpy"))).unwrap();
        }
    }

    #[test]
    fn a_numbered_template_goes_on_in_a_branch_when_its_renamed_files_reach_9999() {
        let dir = temp_dir("name_branch_renamed");
        let vault = dir.join(VAULT_DIR);
        fill_renamed(&vault, 9999);
        // 起動の直後（下限の記録が空）。予約の`th9_ud`は全部空いているが小さい番号へ戻らない。
        let mut r = NameRig::at(dir, Split::Flat, "{num}-a");
        assert_eq!(
            r.w.prepared.as_ref().unwrap().file,
            vault.join("_2").join("th9_ud0001.rpy")
        );
        r.save(&match_replay(0, 1, 30));
        assert!(vault.join("_2").join("0001-a.rpy").is_file());
        assert!(!vault.join("th9_ud0001.rpy").exists());
        assert_eq!(r.reserved(), "th9_ud0002.rpy");
    }

    #[test]
    fn a_numbered_template_moves_to_a_branch_in_the_same_run_after_9999() {
        let dir = temp_dir("name_branch_renamed_run");
        let vault = dir.join(VAULT_DIR);
        fill_renamed(&vault, 9998);
        let mut r = NameRig::at(dir, Split::Flat, "{num}-a");
        assert_eq!(r.reserved(), "th9_ud9999.rpy");
        r.save(&match_replay(0, 1, 30));
        assert!(vault.join("9999-a.rpy").is_file());
        assert_eq!(
            r.w.prepared.as_ref().unwrap().file,
            vault.join("_2").join("th9_ud0001.rpy")
        );
    }

    #[test]
    fn a_template_without_num_still_reuses_a_freed_number_after_9999() {
        let dir = temp_dir("name_branch_nonum_reuse");
        let vault = dir.join(VAULT_DIR);
        fs::create_dir_all(&vault).unwrap();
        for n in 1..=9998 {
            fs::File::create(vault.join(format!("th9_ud{n:04}.rpy"))).unwrap();
        }
        let mut r = NameRig::at(dir, Split::Flat, "same");
        assert_eq!(r.reserved(), "th9_ud9999.rpy");
        r.save(&match_replay(0, 1, 30));
        assert!(vault.join("same.rpy").is_file());
        assert_eq!(r.reserved(), "th9_ud9999.rpy", "付け替えで空いた番号");
        assert!(!vault.join("_2").exists());
    }

    #[test]
    fn a_templated_pack50_does_not_count_the_stale_empty_reservations() {
        let dir = temp_dir("name_pack_stale");
        let folder = dir.join(VAULT_DIR).join("0001");
        fs::create_dir_all(&folder).unwrap();
        for i in 1..=49 {
            fs::write(folder.join(format!("old{i}.rpy")), b"x").unwrap();
        }
        let stale = folder.join("th9_ud0001.rpy");
        fs::write(&stale, b"").unwrap();
        set_age(&stale, STALE_RESERVATION_SECS + 60);
        let r = NameRig::at(dir, Split::Pack50, "{num}-a");
        let p = r.w.prepared.as_ref().unwrap();
        assert_eq!(p.file.parent(), Some(folder.as_path()));
        assert_eq!(p.slot, Some(50));
    }

    #[test]
    fn retry_io_tries_again_until_the_operation_works() {
        use std::io::Error;
        let wait = std::time::Duration::from_millis(5);
        let mut calls = 0;
        let t = std::time::Instant::now();
        let r = retry_io(3, wait, || {
            calls += 1;
            if calls < 3 {
                Err(Error::other("busy"))
            } else {
                Ok(())
            }
        });
        assert!(r.is_ok());
        assert_eq!(calls, 3);
        assert!(t.elapsed() >= wait * 2, "試し直しの前に待つ");
        let mut calls = 0;
        assert!(
            retry_io(3, std::time::Duration::ZERO, || {
                calls += 1;
                Err(Error::other("busy"))
            })
            .is_err()
        );
        assert_eq!(calls, 4, "初回と試し直し 3 回");
        let mut calls = 0;
        assert!(
            retry_io(3, std::time::Duration::ZERO, || {
                calls += 1;
                Ok(())
            })
            .is_ok()
        );
        assert_eq!(calls, 1, "成功したら試し直さない");
    }

    #[test]
    fn a_branch_is_chosen_only_when_the_numbers_are_used_up() {
        let dir = temp_dir("name_branch_not_yet");
        let vault = dir.join(VAULT_DIR);
        fs::create_dir_all(&vault).unwrap();
        for n in 1..=9998 {
            fs::File::create(vault.join(format!("th9_ud{n:04}.rpy"))).unwrap();
        }
        let r = NameRig::at(dir, Split::Flat, "th9_ud{num}");
        assert_eq!(r.reserved(), "th9_ud9999.rpy");
        assert!(!vault.join("_2").exists());
    }
}
