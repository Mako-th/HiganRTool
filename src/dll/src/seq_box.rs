//! 固定長のワードの列をあるスレッドから別のスレッドへロックなしで渡す（seqlock）。
//! 複数のワードを1つずつ書くと、読み手が新しい値と古い値の混ざったものを見ることがある。番号`seq`でそれを見分ける。
//! - 0: まだ書かれていない
//! - 奇数: 書いている途中
//! - 偶数: 書き終えた。1回書くと2進む。この値をバージョンと呼ぶ
//!
//! 読み手は待たない。読む前と後で`seq`が違えば読んだ値を捨てる。読み直すか前の値を使うかは呼び手が決める。
//! メモリの確保もパニックしうる添字もないのでゲームのスレッドから呼べる。例外は`write_if`で、ほかの書き手を待つことがある。
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU32, Ordering, fence};

pub struct SeqBox<const N: usize> {
    seq: AtomicU32,
    words: [AtomicU32; N],
}

#[derive(Debug, PartialEq, Eq)]
pub enum Read<T> {
    /// まだ書かれていないか、バージョンが`seen`から変わっていない。
    Old,
    /// 書いている途中か、読んでいる間に書き手が動いた。
    Busy,
    /// 読めたバージョンと値。
    New(u32, T),
}

impl<const N: usize> SeqBox<N> {
    pub const fn new() -> Self {
        SeqBox {
            seq: AtomicU32::new(0),
            words: [const { AtomicU32::new(0) }; N],
        }
    }

    /// 最後に書き終えたバージョン。
    pub fn version(&self) -> u32 {
        self.seq.load(Ordering::Acquire) & !1
    }

    /// 全部のワードを書く。書き手は同時に1つのスレッドだけ。
    pub fn store(&self, w: [u32; N]) {
        self.write_with(|d| store_words(d, &w));
    }

    /// 書くワードを`fill`が選ぶ`store`。書かなかったワードは前の値のまま残る。書き手は同時に1つのスレッドだけ。
    pub fn write_with(&self, fill: impl FnOnce(&[AtomicU32; N])) {
        let s = self.seq.load(Ordering::Relaxed);
        self.seq.store(s.wrapping_add(1), Ordering::Relaxed);
        self.fill_and_finish(s, fill);
    }

    /// 書き手が2つ以上のスレッドになりうるときの`write_with`。`seq`を奇数にできたスレッドだけが書く。
    /// 奇数にした後で`allowed`を呼び、falseなら何も書かない。戻り値: 書いたかどうか
    /// ほかの書き手を待つことがあるのでゲームのスレッドからは呼ばない。
    pub fn write_if(
        &self,
        allowed: impl FnOnce() -> bool,
        fill: impl FnOnce(&[AtomicU32; N]),
    ) -> bool {
        let s = loop {
            let s = self.seq.load(Ordering::Relaxed);
            if s & 1 == 0
                && self
                    .seq
                    .compare_exchange_weak(
                        s,
                        s.wrapping_add(1),
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                    .is_ok()
            {
                break s;
            }
            std::thread::yield_now();
        };
        if !allowed() {
            // 中身を変えていないので元の番号に戻す。この間に読んでいた読み手の値も正しいまま。
            self.seq.store(s, Ordering::Release);
            return false;
        }
        self.fill_and_finish(s, fill);
        true
    }

    /// `seq`を奇数にした後の書き込み。`s`は奇数にする前の番号。
    fn fill_and_finish(&self, s: u32, fill: impl FnOnce(&[AtomicU32; N])) {
        // `seq`が奇数になるより先に中身の書き込みが見えないようにする。
        fence(Ordering::Release);
        fill(&self.words);
        self.seq.store(s.wrapping_add(2), Ordering::Release);
    }

    /// 全部のワードを読む。まだ書かれていなければ`Some(None)`、書いている途中なら`None`。
    pub fn read(&self) -> Option<Option<[u32; N]>> {
        match self.read_with(0, load_words) {
            Read::Old => Some(None),
            Read::Busy => None,
            Read::New(_, w) => Some(Some(w)),
        }
    }

    /// バージョンが`seen`から変わっていれば`f`で読む。
    /// `f`には書いている途中のワードが見えることがある。`f`の結果は`New`で返ったときだけ正しい。
    pub fn read_with<T>(&self, seen: u32, f: impl FnOnce(&[AtomicU32; N]) -> T) -> Read<T> {
        let s = self.seq.load(Ordering::Acquire);
        if s & 1 != 0 {
            return Read::Busy;
        }
        if s == 0 || s == seen {
            return Read::Old;
        }
        let v = f(&self.words);
        // 中身の読み取りが2回目に`seq`を読むより後にならないようにする。
        fence(Ordering::Acquire);
        if self.seq.load(Ordering::Relaxed) == s {
            Read::New(s, v)
        } else {
            Read::Busy
        }
    }

    #[cfg(test)]
    pub fn set_seq(&self, seq: u32) {
        self.seq.store(seq, Ordering::SeqCst);
    }
}

impl<const N: usize> Default for SeqBox<N> {
    fn default() -> Self {
        SeqBox::new()
    }
}

/// ワードの列をアトミック変数へ`Relaxed`で書く。ほかのスレッドへ見える順序は呼び手が決める。
pub fn store_words<const N: usize>(d: &[AtomicU32; N], w: &[u32; N]) {
    for (d, v) in d.iter().zip(w) {
        d.store(*v, Ordering::Relaxed);
    }
}

/// `store_words`の逆。
pub fn load_words<const N: usize>(w: &[AtomicU32; N]) -> [u32; N] {
    let mut out = [0u32; N];
    for (d, v) in out.iter_mut().zip(w) {
        *d = v.load(Ordering::Relaxed);
    }
    out
}

/// バイト列を4バイトずつリトルエンディアンのワードに詰める。最後のワードの余りは0。`d`に収まらない分は捨てる。
pub fn pack_bytes(d: &mut [u32], bytes: &[u8]) {
    for (w, chunk) in d.iter_mut().zip(bytes.chunks(4)) {
        let mut b = [0u8; 4];
        for (x, s) in b.iter_mut().zip(chunk) {
            *x = *s;
        }
        *w = u32::from_le_bytes(b);
    }
}

/// `pack_bytes`の逆。
pub fn unpack_bytes(d: &mut [u8], words: &[u32]) {
    for (chunk, w) in d.chunks_mut(4).zip(words) {
        for (x, s) in chunk.iter_mut().zip(w.to_le_bytes()) {
            *x = s;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn a_value_is_read_back_and_a_half_written_one_is_refused() {
        let b = SeqBox::<3>::new();
        assert_eq!((b.read(), b.version()), (Some(None), 0));
        b.write_with(|w| {
            store_words(w, &[1, 2, 3]);
            assert_eq!(b.read(), None, "書いている途中の値を渡した");
        });
        assert_eq!((b.read(), b.version()), (Some(Some([1, 2, 3])), 2));
        assert_eq!(b.read_with(2, load_words), Read::Old);
        // 読んでいる間に書き手が書き終えた。
        let torn = b.read_with(0, |w| {
            let first = w[0].load(Ordering::Relaxed);
            b.store([4, 5, 6]);
            [first, w[1].load(Ordering::Relaxed)]
        });
        assert_eq!(torn, Read::Busy, "ちぎれた値を渡した");
        assert_eq!(b.read_with(2, load_words), Read::New(4, [4, 5, 6]));
    }

    #[test]
    fn a_refused_write_changes_neither_the_words_nor_the_version() {
        let b = SeqBox::<2>::new();
        b.store([7, 8]);
        assert!(!b.write_if(
            || {
                assert_eq!(b.read(), None, "権利を取る前に許可を調べた");
                false
            },
            |w| store_words(w, &[0, 0])
        ));
        assert_eq!(b.read_with(0, load_words), Read::New(2, [7, 8]));
        assert!(b.write_if(|| true, |w| store_words(w, &[9, 10])));
        assert_eq!(b.read_with(0, load_words), Read::New(4, [9, 10]));
    }

    #[test]
    fn a_reader_on_another_thread_never_sees_a_torn_value() {
        const WRITES: u32 = 20_000;
        let b = SeqBox::<64>::new();
        let done = AtomicBool::new(false);
        let mut last = 0;
        std::thread::scope(|s| {
            s.spawn(|| {
                for v in 1..=WRITES {
                    b.store([v; 64]);
                    // 読み手が1回読み切れる長さの間も読み切れない長さの間も作る。
                    for _ in 0..v % 64 {
                        core::hint::spin_loop();
                    }
                }
                done.store(true, Ordering::Release);
            });
            loop {
                let end = done.load(Ordering::Acquire);
                if let Some(Some(w)) = b.read() {
                    assert!(w.iter().all(|&x| x == w[0]), "ちぎれた値: {w:?}");
                    assert!(w[0] >= last, "古い値へ戻った: {last} → {}", w[0]);
                    last = w[0];
                }
                if end {
                    break;
                }
            }
        });
        assert_eq!(last, WRITES);
    }

    #[test]
    fn bytes_round_trip_through_words() {
        let mut w = [u32::MAX; 3];
        pack_bytes(&mut w, b"abcdef");
        assert_eq!(w, [0x6463_6261, 0x0000_6665, u32::MAX]);
        let mut b = [0u8; 6];
        unpack_bytes(&mut b, &w);
        assert_eq!(&b, b"abcdef");
    }
}
