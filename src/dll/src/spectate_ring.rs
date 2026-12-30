//! 観戦者へ送る記録（`wire::Record`）を対戦のホストのゲームのスレッドから受信スレッドへ渡すリングバッファ。
//! 記録は使うことが確定した入力ワード・選択の画面で入った押下・止める地点で揃ったSELECTなど。
//! 書くのはゲームのスレッドだけ、読むのは受信スレッド（`spectate_host.rs`）だけ。読んだ記録は`SpectateHost::push`へ渡る。
//!
//! 守る前提:
//! - 書く側は確保・ロック待ち・ブロッキングI/O・パニックしうる添字を使わない
//! - 書く側は枠を`Relaxed`で書いてから書いた数を`Release`で進める。読む側は書いた数を`Acquire`で読んでから枠を読む
//! - 溢れても対戦は止めない。次の`Seg`（マッチの始まり）まで記録を捨てる。途中が欠けた列を観戦者へ渡さないため
//! - 溢れた後の最初の`Seg`には`after_gap`のフラグを付ける。読む側はその前に`Record::End(Cancelled)`を挟み、記録が途切れたことを観戦者に知らせる
//!
//! `RING_LEN`は受信スレッドが1秒止まっても溢れない数にした（見積もり。測っていない）。
//! - 書く数: 1 tickに1〜2記録。1秒に最大120ほど
//! - 読む間隔: パケットを受けるたび（相手のINPUTは約16 msごと）。何も届かなければ`net_udp::RECV_POLL`（50 ms）ごと
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use higanr_core::wire::{ByeReason, CheckKind, Record, Seat, Select, Step, StepKind, WatchCheck};

pub const RING_LEN: usize = 4096;
/// 1枠のワード数。最も長い`Record::Name`が使う数（種類など1ワード ＋ 名前8ワード）。この詰め方はプロセスの中だけで使い、通信の形式とは関係ない。
pub(crate) const WORDS: usize = 9;
/// 名前以外の記録で書くワード数。その中で最も長い`Record::Select`に合わせた。
const BASE_WORDS: usize = 5;
/// ワード0のbit 8。溢れた後の最初の`Seg`に付ける。
const FLAG_AFTER_GAP: u32 = 1 << 8;

// 記録の種類。ワード0の下位8 bitに入れる。
const K_SEG: u32 = 1;
const K_SELECT: u32 = 2;
const K_STEP: u32 = 3;
const K_MENU: u32 = 4;
const K_FRAME: u32 = 5;
const K_END: u32 = 6;
const K_NAME: u32 = 7;
const K_STATS: u32 = 8;
/// 照合の記録。値の作り方（`CheckKind`）はワード0のbit 12〜15に入れる。bit 8〜10はこのリングと`WatchFeed`のフラグが使う。
const K_CHECK: u32 = 9;

/// 記録をワードに詰める。戻り値は（ワードの列, 書くワードの数）。元に戻すのは`unpack`。
pub(crate) fn pack(rec: &Record) -> ([u32; WORDS], usize) {
    let mut w = [0u32; WORDS];
    match rec {
        Record::Seg { seg } => {
            w[0] = K_SEG;
            w[1] = u32::from(*seg);
        }
        Record::Select { seat, sel } => {
            w[0] = K_SELECT | (*seat as u32) << 16 | u32::from(sel.chara) << 24;
            w[1] = u32::from(sel.color)
                | u32::from(sel.life) << 8
                | u32::from(sel.charge) << 16
                | u32::from(sel.map) << 24;
            w[2] = u32::from(sel.difficulty)
                | u32::from(sel.cpu_1p) << 8
                | u32::from(sel.cpu_2p) << 16
                | u32::from(sel.background) << 24;
            w[3] = u32::from(sel.match_no) | u32::from(sel.rng_seed) << 16;
            w[4] = sel.option_digest;
        }
        Record::Step(s) => {
            w[0] = K_STEP | (s.kind as u32) << 16 | u32::from(s.value) << 24;
            w[1] = u32::from(s.step) | u32::from(s.screen) << 16;
        }
        Record::Menu { p1, p2 } => {
            w[0] = K_MENU;
            w[1] = u32::from(*p1) | u32::from(*p2) << 16;
        }
        Record::Frame { frame, p1, p2 } => {
            w[0] = K_FRAME;
            w[1] = *frame;
            w[2] = u32::from(*p1) | u32::from(*p2) << 16;
        }
        Record::End(r) => {
            w[0] = K_END;
            w[1] = *r as u32;
        }
        Record::Stats {
            ping_ms,
            latency,
            rollback,
        } => {
            w[0] = K_STATS | u32::from(*latency) << 16 | u32::from(*rollback) << 24;
            w[1] = u32::from(*ping_ms);
        }
        Record::Check { kind, check } => {
            w[0] = K_CHECK
                | (*kind as u32) << 12
                | u32::from(check.life_1p) << 16
                | u32::from(check.life_2p) << 24;
            w[1] = check.frame;
            w[2] = check.rng_count;
            w[3] = u32::from(check.rng_state);
        }
        Record::Name { seat, len, bytes } => {
            w[0] = K_NAME | (*seat as u32) << 16 | u32::from(*len) << 24;
            for (dst, c) in w[1..].iter_mut().zip(bytes.as_chunks::<4>().0) {
                *dst = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            }
            return (w, WORDS);
        }
    }
    (w, BASE_WORDS)
}

fn seat_of(v: u32) -> Option<Seat> {
    match v {
        0 => Some(Seat::P1),
        1 => Some(Seat::P2),
        _ => None,
    }
}

/// STEPの種類を元に戻す。同期方式の切替（`StepKind::Format`）は観戦者へ送らない記録なので入っていても`None`にする。
fn kind_of(v: u32) -> Option<StepKind> {
    u8::try_from(v)
        .ok()
        .and_then(StepKind::from_u8)
        .filter(|k| *k != StepKind::Format)
}

fn byte(v: u32, shift: u32) -> u8 {
    (v >> shift) as u8
}

fn half(v: u32, shift: u32) -> u16 {
    (v >> shift) as u16
}

/// ワードを記録に戻す。戻せなければ`None`。中身は`pack`が作った値だけなので起きないはず。起きたら読む側が`bad`に数える。
pub(crate) fn unpack(w: &[u32; WORDS]) -> Option<Record> {
    let kind = w[0] & 0xFF;
    Some(match kind {
        K_SEG => Record::Seg { seg: w[1] as u16 },
        K_SELECT => Record::Select {
            seat: seat_of(u32::from(byte(w[0], 16)))?,
            sel: Select {
                match_no: half(w[3], 0),
                chara: byte(w[0], 24),
                color: byte(w[1], 0),
                life: byte(w[1], 8),
                charge: byte(w[1], 16),
                map: byte(w[1], 24),
                difficulty: byte(w[2], 0),
                cpu_1p: byte(w[2], 8),
                cpu_2p: byte(w[2], 16),
                background: byte(w[2], 24),
                rng_seed: half(w[3], 16),
                option_digest: w[4],
            },
        },
        K_STEP => Record::Step(Step {
            step: half(w[1], 0),
            kind: kind_of(u32::from(byte(w[0], 16)))?,
            value: byte(w[0], 24),
            screen: byte(w[1], 16),
        }),
        K_MENU => Record::Menu {
            p1: half(w[1], 0),
            p2: half(w[1], 16),
        },
        K_FRAME => Record::Frame {
            frame: w[1],
            p1: half(w[2], 0),
            p2: half(w[2], 16),
        },
        K_END => Record::End(ByeReason::from_u32(w[1])?),
        K_STATS => Record::Stats {
            ping_ms: half(w[1], 0),
            latency: byte(w[0], 16),
            rollback: byte(w[0], 24),
        },
        K_CHECK => Record::Check {
            kind: CheckKind::from_u8(byte(w[0], 12) & 0xF)?,
            check: WatchCheck {
                frame: w[1],
                rng_state: half(w[3], 0),
                rng_count: w[2],
                life_1p: byte(w[0], 16),
                life_2p: byte(w[0], 24),
            },
        },
        K_NAME => {
            let len = byte(w[0], 24);
            if usize::from(len) > higanr_core::wire::NAME_MAX {
                return None;
            }
            let mut bytes = [0u8; higanr_core::wire::NAME_MAX];
            for (dst, v) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(&w[1..]) {
                *dst = v.to_le_bytes();
            }
            Record::Name {
                seat: seat_of(u32::from(byte(w[0], 16)))?,
                len,
                bytes,
            }
        }
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Popped {
    pub rec: Record,
    /// この記録の直前で溢れて記録を捨てたかどうか。trueになるのは溢れた後の最初の`Seg`だけ。
    pub after_gap: bool,
}

/// ログに出す数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RingCounts {
    pub pushed: u32,
    /// 満杯で書けなかった記録の数。
    pub dropped_full: u32,
    /// 溢れた後に次の`Seg`が来るまでに捨てた記録の数。
    pub dropped_gap: u32,
    /// 溢れた回数。
    pub gaps: u32,
    /// 記録に戻せなかった枠の数。起きないはず。
    pub bad: u32,
}

pub struct SpectateRing {
    cells: Box<[[AtomicU32; WORDS]]>,
    written: AtomicU32,
    read: AtomicU32,
    /// 溢れた後で次の`Seg`を待っているかどうか。trueの間は`Seg`以外を捨てる。書くのは書く側だけ。
    gap: AtomicBool,
    pushed: AtomicU32,
    dropped_full: AtomicU32,
    dropped_gap: AtomicU32,
    gaps: AtomicU32,
    bad: AtomicU32,
}

impl SpectateRing {
    /// 確保するのは作るときの1回だけ。
    pub fn new() -> Self {
        Self::with_len(RING_LEN)
    }

    /// 枠の数を指定して作る。0なら1にする。
    pub fn with_len(len: usize) -> Self {
        Self {
            cells: (0..len.max(1))
                .map(|_| [const { AtomicU32::new(0) }; WORDS])
                .collect(),
            written: AtomicU32::new(0),
            read: AtomicU32::new(0),
            gap: AtomicBool::new(false),
            pushed: AtomicU32::new(0),
            dropped_full: AtomicU32::new(0),
            dropped_gap: AtomicU32::new(0),
            gaps: AtomicU32::new(0),
            bad: AtomicU32::new(0),
        }
    }

    /// 記録を1つ書く。ゲームのスレッドだけが呼ぶ。確保も待ちもしない。戻り値: 書けたかどうか。
    pub fn push(&self, rec: Record) -> bool {
        let is_seg = matches!(rec, Record::Seg { .. });
        let gap = self.gap.load(Ordering::Relaxed);
        if gap && !is_seg {
            bump(&self.dropped_gap);
            return false;
        }
        let w = self.written.load(Ordering::Relaxed);
        let r = self.read.load(Ordering::Acquire);
        if w.wrapping_sub(r) as usize >= self.cells.len() {
            bump(&self.dropped_full);
            if !gap {
                bump(&self.gaps);
                self.gap.store(true, Ordering::Relaxed);
            }
            return false;
        }
        let Some(cell) = self.cells.get(w as usize % self.cells.len()) else {
            return false;
        };
        let (mut words, used) = pack(&rec);
        if gap {
            words[0] |= FLAG_AFTER_GAP;
            self.gap.store(false, Ordering::Relaxed);
        }
        for (dst, v) in cell.iter().zip(words).take(used) {
            dst.store(v, Ordering::Relaxed);
        }
        self.written.store(w.wrapping_add(1), Ordering::Release);
        bump(&self.pushed);
        true
    }

    /// 記録を1つ取り出す。受信スレッドだけが呼ぶ。空なら`None`。
    pub fn pop(&self) -> Option<Popped> {
        loop {
            let r = self.read.load(Ordering::Relaxed);
            let w = self.written.load(Ordering::Acquire);
            if r == w {
                return None;
            }
            let cell = self.cells.get(r as usize % self.cells.len())?;
            let mut words = [0u32; WORDS];
            for (dst, src) in words.iter_mut().zip(cell.iter()) {
                *dst = src.load(Ordering::Relaxed);
            }
            // 枠を読み終えてから進める。書く側は進んだのを見てその枠を上書きする。
            self.read.store(r.wrapping_add(1), Ordering::Release);
            match unpack(&words) {
                Some(rec) => {
                    return Some(Popped {
                        rec,
                        after_gap: words[0] & FLAG_AFTER_GAP != 0,
                    });
                }
                None => bump(&self.bad),
            }
        }
    }

    pub fn counts(&self) -> RingCounts {
        let l = |a: &AtomicU32| a.load(Ordering::Relaxed);
        RingCounts {
            pushed: l(&self.pushed),
            dropped_full: l(&self.dropped_full),
            dropped_gap: l(&self.dropped_gap),
            gaps: l(&self.gaps),
            bad: l(&self.bad),
        }
    }
}

impl Default for SpectateRing {
    fn default() -> Self {
        Self::new()
    }
}

/// カウンタを1進める。1つのカウンタを進めるスレッドは1本だけなので排他の命令（`fetch_add`）は要らない。
fn bump(a: &AtomicU32) {
    a.store(a.load(Ordering::Relaxed).wrapping_add(1), Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples() -> Vec<Record> {
        let sel = |seed: u16| Select {
            match_no: 0xA1B2,
            chara: 0xC3,
            color: 0xD4,
            life: 0xE5,
            charge: 0xF6,
            map: 0x17,
            difficulty: 0x28,
            cpu_1p: 0x39,
            cpu_2p: 0x4A,
            background: 0x5B,
            rng_seed: seed,
            option_digest: 0xDEAD_BEEF,
        };
        let mut v = vec![
            Record::Seg { seg: 0 },
            Record::Seg { seg: u16::MAX },
            Record::Select {
                seat: Seat::P1,
                sel: sel(0xFFFF),
            },
            Record::Select {
                seat: Seat::P2,
                sel: sel(0),
            },
            Record::Menu {
                p1: 0xFFFF,
                p2: 0x0001,
            },
            Record::Frame {
                frame: u32::MAX,
                p1: 0x8001,
                p2: 0x7FFE,
            },
            Record::Frame {
                frame: 0,
                p1: 0,
                p2: 0,
            },
        ];
        v.push(Record::name(Seat::P1, b""));
        v.push(Record::name(Seat::P2, "テスト".as_bytes()));
        v.push(Record::name(Seat::P1, &[b'z'; 32]));
        v.push(Record::Stats {
            ping_ms: 0xA1B2,
            latency: 0xC3,
            rollback: 0xD4,
        });
        v.push(Record::stats(None, 0, None));
        v.push(Record::stats(Some(0), 0, Some(0)));
        v.push(Record::stats(Some(u32::MAX), u8::MAX, Some(u32::MAX)));
        for (kind, f) in [(CheckKind::Game, u32::MAX), (CheckKind::InputDigest, 0)] {
            v.push(Record::Check {
                kind,
                check: WatchCheck {
                    frame: f,
                    rng_state: 0xFEDC,
                    rng_count: 0x8765_4321,
                    life_1p: 0xFF,
                    life_2p: 0x01,
                },
            });
        }
        for kind in [StepKind::Decide, StepKind::Cancel, StepKind::Align] {
            v.push(Record::Step(Step {
                step: 0xFFFE,
                kind,
                value: 0xFF,
                screen: 0x10,
            }));
        }
        for r in [
            ByeReason::Finished,
            ByeReason::Disconnected,
            ByeReason::Desync,
            ByeReason::Cancelled,
        ] {
            v.push(Record::End(r));
        }
        v
    }

    #[test]
    fn every_kind_of_record_survives_the_round_trip() {
        let ring = SpectateRing::with_len(64);
        for rec in samples() {
            assert!(ring.push(rec), "{rec:?}");
            assert_eq!(
                ring.pop(),
                Some(Popped {
                    rec,
                    after_gap: false
                })
            );
        }
        assert_eq!(ring.pop(), None);
        assert_eq!(ring.counts().pushed as usize, samples().len());
    }

    #[test]
    fn a_format_switch_step_is_never_read_back_from_the_ring() {
        let ring = SpectateRing::with_len(8);
        let step = |kind| {
            Record::Step(Step {
                step: 3,
                kind,
                value: 0x0F,
                screen: 8,
            })
        };
        let frame = Record::Frame {
            frame: 1,
            p1: 2,
            p2: 3,
        };
        assert!(ring.push(step(StepKind::Decide)));
        assert!(ring.push(step(StepKind::Format)));
        assert!(ring.push(frame));
        assert_eq!(ring.pop().map(|p| p.rec), Some(step(StepKind::Decide)));
        assert_eq!(
            ring.pop().map(|p| p.rec),
            Some(frame),
            "形式の切替が読めた、または後ろの記録まで失った"
        );
        assert_eq!(ring.counts().bad, 1, "読めない記録を数えない");
        assert_eq!(ring.pop(), None);
    }

    #[test]
    fn a_short_record_reuses_a_cell_that_held_a_name() {
        let ring = SpectateRing::with_len(1);
        let name = Record::name(Seat::P2, &[b'q'; 32]);
        let frame = Record::Frame {
            frame: 7,
            p1: 0x8001,
            p2: 2,
        };
        for _ in 0..3 {
            assert!(ring.push(name));
            assert_eq!(ring.pop().map(|p| p.rec), Some(name));
            assert!(ring.push(frame));
            assert_eq!(ring.pop().map(|p| p.rec), Some(frame));
        }
        // 長い名前を入れた枠に短い名前を書いても前の名前の残りが混ざらない。
        let short = Record::name(Seat::P1, b"a");
        assert!(ring.push(short));
        assert_eq!(ring.pop().map(|p| p.rec), Some(short));
        assert_eq!(ring.counts().bad, 0);
    }

    #[test]
    fn a_full_ring_drops_until_the_next_seg_and_marks_it() {
        let ring = SpectateRing::with_len(5);
        let f = |n: u32| Record::Frame {
            frame: n,
            p1: 1,
            p2: 2,
        };
        assert!(ring.push(Record::Seg { seg: 0 }));
        for n in 0..4 {
            assert!(ring.push(f(n)));
        }
        // 満杯。次のSegまで捨て続ける。読む側が枠を空けてもSeg以外は書かない。
        assert!(!ring.push(f(4)));
        assert_eq!(ring.pop().map(|p| p.rec), Some(Record::Seg { seg: 0 }));
        assert!(!ring.push(f(5)), "溢れの後の Seg でない記録を入れた");
        assert!(!ring.push(Record::End(ByeReason::Finished)));
        assert!(ring.push(Record::Seg { seg: 1 }));
        assert_eq!(ring.pop().map(|p| p.rec), Some(f(0)));
        assert!(ring.push(f(9)));
        let mut got = Vec::new();
        while let Some(p) = ring.pop() {
            got.push((p.rec, p.after_gap));
        }
        assert_eq!(
            got,
            vec![
                (f(1), false),
                (f(2), false),
                (f(3), false),
                (Record::Seg { seg: 1 }, true),
                (f(9), false),
            ]
        );
        let c = ring.counts();
        assert_eq!(
            (c.gaps, c.dropped_full, c.dropped_gap, c.bad),
            (1, 1, 2, 0),
            "{c:?}"
        );
        assert!(ring.push(Record::Seg { seg: 2 }));
        assert_eq!(
            ring.pop(),
            Some(Popped {
                rec: Record::Seg { seg: 2 },
                after_gap: false
            })
        );
    }

    #[test]
    fn the_writer_never_allocates() {
        let ring = SpectateRing::with_len(64);
        assert!(ring.push(Record::Seg { seg: 0 }));
        let _ = ring.pop();
        let before = crate::test_alloc::count();
        for n in 0..200u32 {
            ring.push(Record::Frame {
                frame: n,
                p1: 1,
                p2: 2,
            });
            let _ = ring.pop();
        }
        assert_eq!(
            crate::test_alloc::count() - before,
            0,
            "リングバッファで確保した"
        );
    }
}
