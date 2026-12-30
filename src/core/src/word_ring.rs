//! 対戦の入力ワードを`apply_frame`ごとに置く固定長のリング（`Ring`）。受け取ってよいINPUTの範囲（`in_window`）もこのファイルで決める。
//! `lockstep.rs`と`rollback.rs`が使う。
//!
//! 枠ごとに`apply_frame`をタグとして持つ。タグが違う枠は空として扱うので上書きされる前の古いワードを取り違えない。
//! ゲームのスレッドで呼ぶのでヒープもパニックしうる添字も使わない。

/// 枠の数。同じ枠になる`apply_frame`は128フレーム離れている。
/// 自分のワード: 相手がまだ受け取っていない分だけを置く。delay方式で30以下、rollbackでD + R（9 + 16以下）程度なので溢れない
/// 相手のワード: 使っているフレーム + `RING`より手前だけを置く。まだ使っていない枠を上書きしない
pub(crate) const RING: usize = 128;

/// 受け取ってよいINPUTの範囲の半分の幅（フレーム）。
pub(crate) const WINDOW: u32 = 64;

/// 空の枠のタグ。`apply_frame`は接続の間にこの値まで進まない。
const EMPTY: u32 = u32::MAX;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Ring {
    tag: [u32; RING],
    word: [u16; RING],
}

impl Ring {
    pub(crate) const fn new() -> Self {
        Ring {
            tag: [EMPTY; RING],
            word: [0; RING],
        }
    }

    fn slot(x: u32) -> usize {
        // `RING`で割った余りなので添字は必ず範囲に収まる。
        (x as usize) % RING
    }

    /// `apply_frame`が`x`のワード。なければ`None`。
    pub(crate) fn get(&self, x: u32) -> Option<u16> {
        let s = Self::slot(x);
        if self.tag[s] == x && x != EMPTY {
            Some(self.word[s])
        } else {
            None
        }
    }

    pub(crate) fn put(&mut self, x: u32, w: u16) {
        if x == EMPTY {
            return;
        }
        let s = Self::slot(x);
        self.tag[s] = x;
        self.word[s] = w;
    }

    pub(crate) fn clear(&mut self) {
        self.tag = [EMPTY; RING];
    }
}

/// INPUTの最初の`apply_frame`（`base`）が次に要る`apply_frame`（`e`）の前後`WINDOW`フレームに入っているかどうか。
pub(crate) fn in_window(base: u32, e: u32) -> bool {
    base >= e.saturating_sub(WINDOW) && base <= e.saturating_add(WINDOW)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_answers_only_for_its_own_apply_frame() {
        let mut r = Ring::new();
        assert_eq!(r.get(0), None, "作った直後は空");
        r.put(5, 0x55);
        assert_eq!(r.get(5), Some(0x55));
        assert_eq!(r.get(5 + RING as u32), None);
        r.put(5 + RING as u32, 0x66);
        assert_eq!(r.get(5), None, "上書きされた古いワードを返さない");
        assert_eq!(r.get(5 + RING as u32), Some(0x66));
        r.put(u32::MAX, 0x77);
        assert_eq!(r.get(u32::MAX), None);
        r.clear();
        assert_eq!(r.get(5 + RING as u32), None);
    }

    #[test]
    fn window_edges() {
        assert!(in_window(100 - 64, 100));
        assert!(in_window(100 + 64, 100));
        assert!(!in_window(100 - 65, 100));
        assert!(!in_window(100 + 65, 100));
        assert!(in_window(0, 10));
    }
}
