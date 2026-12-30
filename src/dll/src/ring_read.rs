//! 番号つきのリングバッファから新しいレコードを順に読む共通の処理（読み取りのスレッド用）。
//! 1件が書き終わっているかどうかは中身の前後で読んだ2つのチケットから`ticks::classify`が決める（seqlock）。
#![forbid(unsafe_code)]

use crate::ticks::SlotState;

/// 1件を読んだ結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RingRead<T> {
    Record(T),
    NotYet,
    Overwritten,
}

impl<T> RingRead<T> {
    /// `record`は書き終えた件のときだけ呼ぶ。
    pub fn of(state: SlotState, record: impl FnOnce() -> T) -> Self {
        match state {
            SlotState::Complete => RingRead::Record(record()),
            SlotState::NotYet => RingRead::NotYet,
            SlotState::Overwritten => RingRead::Overwritten,
        }
    }
}

/// 番号`next`から`end`（書き手が次に書く番号）の手前までを読んで`take`へ渡し、読んだ分だけ`next`を進める。
/// 戻り値: 読み落とした件数。
/// - リングバッファの長さ`len`を越えて遅れていたら上書き済みの分は読まずに飛ばして読み落としに数える
/// - 読む前に上書きされた件も読み落としに数えて進む
/// - まだ書き終わっていない件で止まり、次に呼ばれたときその件から読み直す
pub fn drain<T>(
    end: u32,
    len: u32,
    next: &mut u32,
    read: impl Fn(u32) -> RingRead<T>,
    mut take: impl FnMut(T),
) -> u64 {
    let skip = end.wrapping_sub(*next).saturating_sub(len);
    let mut lost = u64::from(skip);
    *next = next.wrapping_add(skip);
    while *next != end {
        match read(*next) {
            RingRead::Record(r) => take(r),
            RingRead::Overwritten => lost += 1,
            RingRead::NotYet => break,
        }
        *next = next.wrapping_add(1);
    }
    lost
}
