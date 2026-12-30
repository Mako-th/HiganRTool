//! rollbackでゲームの状態をコピーして書き戻すときの範囲の表。
//! - `Tables`: 何をコピーするか。型はここ、値は`th09_addr`にある
//! - `Layout`: 範囲ごとのアドレスと長さとコピーのバッファの中の位置。`Layout::plan`が大きさと位置を決め、`fill_layout`が今のアドレスを入れる
//! - `BornSet`: DLLの領域の外にあるブロックのアドレスの集合
//!
//! ゲームのスレッドで走るので確保・ロック待ち・パニックを使わない。`Layout::plan`のエラーの文だけは確保する。
#![forbid(unsafe_code)]

use higanr_core::arena::STATE_WORDS;
use std::sync::atomic::{AtomicU32, Ordering};

// ---- 表の型（値は`th09_addr`）----

/// 大きさの決まったブロック。`ptr_at`はブロックへのポインタが入っているアドレス。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RbBlock {
    pub name: &'static str,
    pub ptr_at: u32,
    pub size: u32,
    pub source: &'static str,
}

/// EffectSysの要素の配列。`sys_ptr_at`はEffectSysへのポインタが入っているアドレス。
/// `count`と`extra`は要素の数と足し分の想定。ゲームの値と違えば`fill_layout`がエラーにする。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RbEffect {
    pub name: &'static str,
    pub sys_ptr_at: u32,
    pub count: u32,
    pub extra: u32,
    pub source: &'static str,
}

/// ブロックの中のポインタと本数で決まるANMのVMの配列（陣の背景の`bgscroll`）。
/// 読み込みのスレッドがCRTから確保するのでブロックのコピーには入らない。本数は読み込みの後に決まる。
/// バッファは`max`本分を取っておき、`[[owner]+ptr_off]`から`[[owner]+count_off]`本（i32）だけをコピーする。
/// 本数が0以下・`max`より多い・ポインタが0ならコピーしない（長さ0）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RbVmArray {
    pub name: &'static str,
    pub owner: &'static str,
    pub ptr_off: u32,
    pub count_off: u32,
    pub elem: u32,
    /// コピーする本数の上限（バッファの大きさ）。
    pub max: u32,
    pub source: &'static str,
}

/// VMの配列の今のアドレスと本数とコピーする長さ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmShape {
    /// ブロックから読んだポインタの値。コピーしないときも残す。上限を越えた陣の配列を調べる処理でも使うため。
    pub addr: u32,
    /// ブロックから読んだ本数。負のこともある。
    pub count: i32,
    /// コピーするバイト数。0ならコピーしない。
    pub len: u32,
}

impl VmShape {
    pub fn over(&self, v: &RbVmArray) -> bool {
        self.count > 0 && self.count as u32 > v.max
    }

    pub fn place(&self) -> (u32, u32) {
        if self.len == 0 {
            (0, 0)
        } else {
            (self.addr, self.len)
        }
    }
}

/// VMの配列`v`の今のアドレス・本数・コピーする長さを読む。
/// エラーにするのは、所有者のブロックのポインタが読めないか0のときだけ。
/// 配列のポインタや本数が読めない・0・上限を越えるときは長さ0（コピーしない）を返し、巻き戻しは続ける。
/// 背景のVMは見た目だけに使われ、`world*.anm`は乱数の変数を使わない。コピーしなくても進め直した分だけ背景が先へ動くだけで済む。
pub fn vm_array_shape(
    t: &Tables,
    v: &RbVmArray,
    io: &mut dyn LayoutIo,
    idx: u8,
) -> Result<VmShape, LayoutError> {
    let owner_at = t
        .blocks
        .iter()
        .find(|b| b.name == v.owner)
        .map(|b| b.ptr_at)
        .ok_or(LayoutError::Unreadable(idx))?;
    let owner = io.read_u32(owner_at).ok_or(LayoutError::Unreadable(idx))?;
    if owner == 0 {
        return Err(LayoutError::Null(idx));
    }
    let rd = |io: &mut dyn LayoutIo, off: u32| owner.checked_add(off).and_then(|a| io.read_u32(a));
    let (Some(addr), Some(count)) = (rd(io, v.ptr_off), rd(io, v.count_off)) else {
        return Ok(VmShape {
            addr: 0,
            count: 0,
            len: 0,
        });
    };
    let count = count as i32;
    let len = if addr == 0 || count <= 0 || count as u32 > v.max {
        0
    } else {
        // count ≤ maxなのでバッファの大きさ（max × elem）を越えない。この掛け算が溢れないことは`Layout::plan`が検証済み。
        count as u32 * v.elem
    };
    Ok(VmShape { addr, count, len })
}

/// コピーする .dataの範囲`[start, end)`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RbData {
    pub name: &'static str,
    pub start: u32,
    pub end: u32,
    pub source: &'static str,
}

/// 確保をDLLの領域へ向けない呼び出し元の範囲`[start, end)`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RbCallers {
    pub start: u32,
    pub end: u32,
    pub why: &'static str,
}

/// コピーする範囲の表。本物は`Tables::th09_play()`。検査では小さな偽物を使う。
#[derive(Debug, Clone, Copy)]
pub struct Tables {
    pub blocks: &'static [RbBlock],
    pub effects: &'static [RbEffect],
    /// ブロックの中のポインタと本数で決まるVMの配列。
    pub vm_arrays: &'static [RbVmArray],
    pub data: &'static [RbData],
    /// EffectSysの中の要素の配列のポインタ・数・足し分の位置と要素の大きさ。
    pub effect_ptr: u32,
    pub effect_count: u32,
    pub effect_extra: u32,
    pub effect_elem: u32,
}

impl Tables {
    /// `th09_addr`の表。
    /// .data（`ROLLBACK_PLAY_DATA`）には更新のリストの先頭の2つのノード（0x40 B）が入り、fpsの計測の6ワードは入らない。
    pub fn th09_play() -> Self {
        use crate::th09_addr as a;
        Tables {
            blocks: a::ROLLBACK_BLOCKS,
            effects: a::ROLLBACK_EFFECT_ARRAYS,
            vm_arrays: a::ROLLBACK_VM_ARRAYS,
            data: a::ROLLBACK_PLAY_DATA,
            effect_ptr: a::EFFECT_ARRAY_PTR,
            effect_count: a::EFFECT_ARRAY_COUNT,
            effect_extra: a::EFFECT_ARRAY_EXTRA,
            effect_elem: a::EFFECT_ELEM_BYTES,
        }
    }

    fn effect_bytes(&self, e: &RbEffect) -> Option<u32> {
        e.count
            .checked_add(e.extra)?
            .checked_add(1)?
            .checked_mul(self.effect_elem)
    }
}

// ---- 範囲の表 ----

/// 範囲の数の上限。今の表でちょうど埋まる（ブロック20・要素の配列3・陣の背景のVMの配列2・.data 8・領域・アロケータの状態 = 35）。
/// 越えると`Layout::plan`がエラーを返し、rollbackは有効にならない。黙って範囲を落とすと巻き戻らない状態が残るため。
pub const MAX_REGIONS: usize = 35;
pub const STATE_BYTES: u32 = STATE_WORDS as u32 * 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionKind {
    Block(u8),
    Effect(u8),
    /// `Tables::vm_arrays`の番号。長さは表を埋めるたびに変わる。0ならコピーしない。
    VmArray(u8),
    Data(u8),
    Arena,
    ArenaState,
}

/// 1つの範囲。`cap`はバッファに取っておく大きさ、`len`は今の表でコピーする長さ、`buf_off`はバッファの中の位置。
/// `cap`と`buf_off`は`Layout::plan`で決まり、後から変わらない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub kind: RegionKind,
    pub addr: u32,
    pub len: u32,
    pub cap: u32,
    pub buf_off: u32,
}

const EMPTY_REGION: Region = Region {
    kind: RegionKind::Arena,
    addr: 0,
    len: 0,
    cap: 0,
    buf_off: 0,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub n: usize,
    pub regions: [Region; MAX_REGIONS],
}

/// 範囲の表を作れなかった理由（`u8`は範囲の番号）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutError {
    /// ポインタが0。
    Null(u8),
    /// ポインタ・EffectSysのフィールドが読めない。
    Unreadable(u8),
    /// EffectSysの要素の数・足し分が想定と違う。
    EffectShape { region: u8, count: u32, extra: u32 },
    /// 範囲がコミット済みで書き込み可能なページではない。
    NotWritable(u8),
}

impl Layout {
    /// 範囲ごとの大きさとバッファの中の位置を決める。.dataの範囲とDLLの領域はアドレスもここで決まる。
    /// ブロックと配列のアドレスは`fill_layout`が入れる。
    pub fn plan(t: &Tables, arena_base: u32, arena_bytes: u32) -> Result<Layout, String> {
        let mut l = Layout {
            n: 0,
            regions: [EMPTY_REGION; MAX_REGIONS],
        };
        let mut off = 0u32;
        let mut push = |l: &mut Layout, kind, addr, cap: u32| -> Result<(), String> {
            if l.n == MAX_REGIONS {
                return Err(format!("範囲が {MAX_REGIONS} を超えます"));
            }
            l.regions[l.n] = Region {
                kind,
                addr,
                len: cap,
                cap,
                buf_off: off,
            };
            l.n += 1;
            off = off
                .checked_add(cap)
                .ok_or("コピー用の領域が 4 GiB を超えます")?;
            Ok(())
        };
        for (i, b) in t.blocks.iter().enumerate() {
            push(&mut l, RegionKind::Block(i as u8), 0, b.size)?;
        }
        for (i, e) in t.effects.iter().enumerate() {
            let cap = t
                .effect_bytes(e)
                .ok_or_else(|| format!("{} の大きさがオーバーフローします", e.name))?;
            push(&mut l, RegionKind::Effect(i as u8), 0, cap)?;
        }
        for (i, v) in t.vm_arrays.iter().enumerate() {
            if !t.blocks.iter().any(|b| b.name == v.owner) {
                return Err(format!(
                    "{} の所有者のブロック {} が表にありません",
                    v.name, v.owner
                ));
            }
            let cap = v
                .max
                .checked_mul(v.elem)
                .ok_or_else(|| format!("{} の大きさがオーバーフローします", v.name))?;
            push(&mut l, RegionKind::VmArray(i as u8), 0, cap)?;
        }
        for (i, d) in t.data.iter().enumerate() {
            if d.end <= d.start {
                return Err(format!("{} の範囲が空か逆順です", d.name));
            }
            push(&mut l, RegionKind::Data(i as u8), d.start, d.end - d.start)?;
        }
        push(&mut l, RegionKind::Arena, arena_base, arena_bytes)?;
        push(&mut l, RegionKind::ArenaState, 0, STATE_BYTES)?;
        Ok(l)
    }

    pub fn regions(&self) -> &[Region] {
        &self.regions[..self.n]
    }

    pub fn buffer_bytes(&self) -> u32 {
        self.regions().iter().map(|r| r.cap).sum()
    }
}

/// 範囲の表を埋めるのに要るインターフェース（`fill_layout`）。
pub trait LayoutIo {
    /// 例外を出さない読み方で4バイト。
    fn read_u32(&mut self, addr: u32) -> Option<u32>;
    /// `[addr, addr + len)`がコミット済みで書き込み可能なページかどうか。
    fn check_rw(&mut self, addr: u32, len: u32) -> bool;
}

/// ブロックと配列の今のアドレスと長さを表に入れ、書き込めるページかどうかを検証する。
/// `arena_top`: DLLの領域のうちコピーする長さ（先頭から）。領域そのものは検証しない。
pub fn fill_layout(
    l: &mut Layout,
    t: &Tables,
    io: &mut dyn LayoutIo,
    arena_top: u32,
) -> Result<(), LayoutError> {
    for i in 0..l.n {
        let idx = i as u8;
        let r = &mut l.regions[i];
        match r.kind {
            RegionKind::Block(b) => {
                let p = io
                    .read_u32(t.blocks[b as usize].ptr_at)
                    .ok_or(LayoutError::Unreadable(idx))?;
                if p == 0 {
                    return Err(LayoutError::Null(idx));
                }
                r.addr = p;
                r.len = r.cap;
            }
            RegionKind::Effect(e) => {
                let e = &t.effects[e as usize];
                let sys = io
                    .read_u32(e.sys_ptr_at)
                    .ok_or(LayoutError::Unreadable(idx))?;
                if sys == 0 {
                    return Err(LayoutError::Null(idx));
                }
                let mut rd = |off: u32| {
                    sys.checked_add(off)
                        .and_then(|a| io.read_u32(a))
                        .ok_or(LayoutError::Unreadable(idx))
                };
                let (p, count, extra) =
                    (rd(t.effect_ptr)?, rd(t.effect_count)?, rd(t.effect_extra)?);
                if count != e.count || extra != e.extra {
                    return Err(LayoutError::EffectShape {
                        region: idx,
                        count,
                        extra,
                    });
                }
                if p == 0 {
                    return Err(LayoutError::Null(idx));
                }
                r.addr = p;
                r.len = r.cap;
            }
            RegionKind::VmArray(v) => {
                let s = vm_array_shape(t, &t.vm_arrays[v as usize], io, idx)?;
                // コピーしないときはアドレスも0にする。古い配列のアドレスが残ると範囲の中かどうかの判定や記録の表に使われてしまう。
                r.addr = s.place().0;
                r.len = s.len;
            }
            RegionKind::Data(_) => {}
            RegionKind::Arena => r.len = arena_top.min(r.cap),
            RegionKind::ArenaState => continue,
        }
        if !matches!(r.kind, RegionKind::Arena) && !io.check_rw(r.addr, r.len) {
            return Err(LayoutError::NotWritable(idx));
        }
    }
    Ok(())
}

/// `BornSet`の枠の数。領域の外の確保はあった期間でも1期間に10回（実測）なので25倍の余裕がある。
pub const BORN_CAP: usize = 256;

/// DLLの領域の外にあるブロックのアドレスの集合。監視の間にCRTへ回した確保のアドレスを入れておき、解放のときに監視の間に生まれたブロックかどうかを見分ける。監視を始めるたびに空にする。
/// 確保と解放の入口（ゲームのスレッド）から呼ぶのでヒープを使わずパニックしない。
/// `static`に置くため中身はアトミック変数にする。触るのは1本のスレッドだけなので`Relaxed`でよい。
pub struct BornSet {
    v: [AtomicU32; BORN_CAP],
    len: AtomicU32,
}

impl BornSet {
    pub const fn new() -> Self {
        BornSet {
            v: [const { AtomicU32::new(0) }; BORN_CAP],
            len: AtomicU32::new(0),
        }
    }

    pub fn clear(&self) {
        self.len.store(0, Ordering::Relaxed);
    }

    /// アドレスを記録する。戻り値: 満杯でなかったかどうか。
    /// NULL（確保の失敗）は記録せずにtrueを返す。解放の入口もNULLは数えないため。
    /// 同じアドレスが2回来たら枠を2つ使う。そうなるのはCRTのfreeを通らずに解放されたときだけ。
    /// 1回の確保で2回記録することはない。operator new `0x47B24E`はmallocの入口`0x47B151`を通らず、同じ`0x47B125`を呼ぶ。
    pub fn add(&self, p: u32) -> bool {
        if p == 0 {
            return true;
        }
        let n = self.len.load(Ordering::Relaxed) as usize;
        if n >= BORN_CAP {
            return false;
        }
        self.v[n].store(p, Ordering::Relaxed);
        self.len.store(n as u32 + 1, Ordering::Relaxed);
        true
    }

    /// アドレスを取り除く。戻り値: 記録してあったかどうか。同じアドレスが2つの枠にあっても1回で全部取り除く。
    pub fn take(&self, p: u32) -> bool {
        let mut n = self.len.load(Ordering::Relaxed) as usize;
        let mut found = false;
        let mut i = 0;
        while i < n {
            if self.v[i].load(Ordering::Relaxed) == p {
                found = true;
                n -= 1;
                self.v[i].store(self.v[n].load(Ordering::Relaxed), Ordering::Relaxed);
            } else {
                i += 1;
            }
        }
        self.len.store(n as u32, Ordering::Relaxed);
        found
    }

    pub fn len(&self) -> usize {
        self.len.load(Ordering::Relaxed) as usize
    }

    pub fn contains(&self, p: u32) -> bool {
        let n = self.len().min(BORN_CAP);
        self.v[..n].iter().any(|v| v.load(Ordering::Relaxed) == p)
    }
}

impl Default for BornSet {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(dev_assets)]
    const NOTE: &str = include_str!("../../../analysis/notes/th09_rollback_E1.md");

    #[cfg(dev_assets)]
    #[test]
    fn rollback_values_appear_in_the_note() {
        use crate::th09_addr as a;
        let start = NOTE.find("## 11. ").expect("ノートに §11 が無い");
        let sec = &NOTE[start..];
        let row = |name: &str| {
            sec.lines()
                .find(|l| l.starts_with(&format!("| `{name}` ")))
                .unwrap_or_else(|| panic!("ノート §11 の表に {name} の行が無い"))
        };
        let hex = |v: u32| format!("`0x{v:08X}`");
        for b in a::ROLLBACK_BLOCKS {
            let l = row(b.name);
            assert!(l.contains(&hex(b.ptr_at)), "{}: {l}", b.name);
            assert!(l.contains(&format!("`0x{:X}`", b.size)), "{}: {l}", b.name);
        }
        for e in a::ROLLBACK_EFFECT_ARRAYS {
            let l = row(e.name);
            assert!(l.contains(&hex(e.sys_ptr_at)), "{}: {l}", e.name);
            assert!(
                l.contains(&format!("`0x{:X}` ＋ {}", e.count, e.extra)),
                "{}: {l}",
                e.name
            );
        }
        for d in a::ROLLBACK_DATA {
            let l = row(d.name);
            assert!(l.contains(&hex(d.start)), "{}: {l}", d.name);
            assert!(l.contains(&hex(d.end)), "{}: {l}", d.name);
        }
        for c in a::ROLLBACK_EXCLUDED_CALLERS {
            assert!(
                sec.contains(&format!("{}〜{}", hex(c.start), hex(c.end))),
                "除く呼び出し元 {:08X}",
                c.start
            );
        }
        for v in [
            a::GAME_CODE_START,
            a::GAME_CODE_END,
            a::ALLOC_WRAP_RET,
            a::UPDATE_REGISTRY,
        ] {
            assert!(sec.contains(&hex(v)), "{v:08X} が §11 に無い");
        }
        for (part, size) in [
            ("Stage", 0x65C4),
            ("Player", 0x30F70),
            ("BulletManager", 0x25E1C0),
            ("EnemyManager", 0x2AC450),
            ("Spellcard", 0x1368),
            ("GuiSide", 0xABE8),
            ("ExAttackManager", 0x4C80),
            ("Gui", 0x1293C),
            ("ReplayManager", 0x164),
        ] {
            let l = NOTE
                .lines()
                .find(|l| l.starts_with(&format!("| {part} |")))
                .unwrap_or_else(|| panic!("§1-3 に {part} が無い"));
            assert!(l.contains(&format!("0x{size:X}")), "{part}: {l}");
            assert!(
                a::ROLLBACK_BLOCKS.iter().any(|b| b.size == size),
                "{part} の大きさが表に無い"
            );
        }
    }

    #[test]
    fn data_ranges_avoid_what_must_not_be_restored() {
        use crate::th09_addr as a;
        let mut rs: Vec<(u32, u32)> = a::ROLLBACK_DATA.iter().map(|d| (d.start, d.end)).collect();
        rs.sort_unstable();
        for w in rs.windows(2) {
            assert!(w[0].1 <= w[1].0, "{w:?} が重なる");
        }
        let must_not = [
            (0x004A_0000, 0x004A_00A0, "CRT の初期化の表"),
            (0x004A_3000, 0x004A_7B14, "ライブラリの .data"),
            (0x004A_CFC8, 0x004A_D018, "レジストリ"),
            (0x004B_30B0, 0x004B_38B0, "ウィンドウと Supervisor"),
            (0x004B_41B8, 0x004B_42B8, "FPS の文字"),
            (0x004D_C698, 0x004E_5000, "SoundManager から後"),
        ];
        for (lo, hi, what) in must_not {
            for &(s, e) in &rs {
                assert!(e <= lo || s >= hi, "{what} をコピーする: {s:08X}〜{e:08X}");
            }
        }
        for x in [
            a::RNG_ADDR,
            a::RNG_COUNT,
            a::INPUT_MANAGERS[0],
            a::INPUT_MANAGERS[2] + 0x8D,
        ] {
            assert!(
                rs.iter().any(|&(s, e)| s <= x && x < e),
                "{x:08X} をコピーしない"
            );
        }
        for c in a::ROLLBACK_EXCLUDED_CALLERS {
            assert!(a::GAME_CODE_START <= c.start && c.end <= a::GAME_CODE_END);
        }
        let l = Layout::plan(&Tables::th09_play(), 0x1000_0000, 16 << 20).unwrap();
        assert_eq!(l.n, 35);
        let fixed: u32 = l
            .regions()
            .iter()
            .filter(|r| matches!(r.kind, RegionKind::Block(_)))
            .map(|r| r.cap)
            .sum();
        assert_eq!(
            fixed,
            2 * 5_561_712 + 2 * 0xA0 + 0x2DC + 76_092 + 19_584 + 356
        );
    }

    #[test]
    fn stats_blocks_are_copied_for_both_sides() {
        use crate::th09_addr as a;
        let find = |n: &str| {
            a::ROLLBACK_BLOCKS
                .iter()
                .find(|b| b.name == n)
                .unwrap_or_else(|| panic!("{n} がコピーする範囲に無い"))
        };
        let (p1, p2) = (find("p1_stats"), find("p2_stats"));
        assert_eq!((p1.ptr_at, p1.size), (0x004A_7DAC, 0xA0));
        assert_eq!((p2.ptr_at, p2.size), (p1.ptr_at + 0x38, 0xA0));
        assert_eq!(p1.ptr_at, find("p1_gui_side").ptr_at + 4);
        assert_eq!(p2.ptr_at, find("p2_gui_side").ptr_at + 4);
    }

    const T_BLOCKS: &[RbBlock] = &[
        RbBlock {
            name: "blk_a",
            ptr_at: 0x100,
            size: 64,
            source: "",
        },
        RbBlock {
            name: "blk_b",
            ptr_at: 0x104,
            size: 32,
            source: "",
        },
    ];
    const T_EFFECTS: &[RbEffect] = &[RbEffect {
        name: "fx",
        sys_ptr_at: 0x108,
        count: 2,
        extra: 1,
        source: "",
    }];
    const T_DATA: &[RbData] = &[RbData {
        name: "globals",
        start: 0x100,
        end: 0x140,
        source: "",
    }];
    const T: Tables = Tables {
        blocks: T_BLOCKS,
        effects: T_EFFECTS,
        vm_arrays: &[],
        data: T_DATA,
        effect_ptr: 0x0,
        effect_count: 0x4,
        effect_extra: 0x8,
        effect_elem: 8,
    };
    const ARENA_BASE: u32 = 0x8000;
    const ARENA_BYTES: u32 = 0x10000;

    #[test]
    fn born_set_takes_each_address_once_and_reports_when_full() {
        let b = BornSet::new();
        assert!(b.add(0x1000) && b.add(0x2000) && b.add(0x1000));
        assert!(b.add(0));
        assert_eq!(b.len(), 3);
        assert!(b.take(0x1000));
        assert_eq!(b.len(), 1, "同じアドレスの 2 枠が 1 回で消えていない");
        assert!(!b.take(0x1000));
        assert!(!b.take(0x3000));
        assert!(b.take(0x2000));
        assert_eq!(b.len(), 0);
        for i in 0..BORN_CAP as u32 {
            assert!(b.add(0x10_0000 + i * 16));
        }
        assert!(!b.add(0x9999_0000), "満ちたのに記録したと言った");
        assert!(b.take(0x10_0000 + 5 * 16));
        assert!(b.add(0x9999_0000));
        b.clear();
        assert_eq!(b.len(), 0);
        assert!(!b.take(0x9999_0000), "空にした後に前のアドレスが残った");
    }

    #[test]
    fn plan_places_regions_back_to_back() {
        let l = Layout::plan(&T, ARENA_BASE, ARENA_BYTES).unwrap();
        let kinds: Vec<RegionKind> = l.regions().iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                RegionKind::Block(0),
                RegionKind::Block(1),
                RegionKind::Effect(0),
                RegionKind::Data(0),
                RegionKind::Arena,
                RegionKind::ArenaState
            ]
        );
        let mut off = 0;
        for r in l.regions() {
            assert_eq!(r.buf_off, off);
            off += r.cap;
        }
        assert_eq!(
            l.buffer_bytes(),
            64 + 32 + 32 + 0x40 + ARENA_BYTES + STATE_BYTES
        );
    }

    /// `T`が指す偽のメモリ（ワードの表）。`ro`のアドレスを含む範囲は書き込めないと答える。
    #[derive(Clone)]
    struct FillMem {
        w: std::collections::BTreeMap<u32, u32>,
        ro: Option<u32>,
        checked: Vec<(u32, u32)>,
    }

    impl FillMem {
        fn new() -> Self {
            FillMem {
                w: [
                    (0x100, 0x200),
                    (0x104, 0x300),
                    (0x108, 0x400),
                    (0x400, 0x500),
                    (0x404, 2),
                    (0x408, 1),
                ]
                .into(),
                ro: None,
                checked: Vec::new(),
            }
        }

        fn fill(&mut self, arena_top: u32) -> (Layout, Result<(), LayoutError>) {
            let mut l = Layout::plan(&T, ARENA_BASE, ARENA_BYTES).unwrap();
            let r = fill_layout(&mut l, &T, self, arena_top);
            (l, r)
        }
    }

    impl LayoutIo for FillMem {
        fn read_u32(&mut self, addr: u32) -> Option<u32> {
            self.w.get(&addr).copied()
        }
        fn check_rw(&mut self, addr: u32, len: u32) -> bool {
            self.checked.push((addr, len));
            !self.ro.is_some_and(|a| (addr..addr + len).contains(&a))
        }
    }

    #[test]
    fn fill_layout_reads_the_places_and_checks_every_range_but_the_arena() {
        let mut m = FillMem::new();
        let (l, r) = m.fill(0x1230);
        assert_eq!(r, Ok(()));
        let places: Vec<(u32, u32)> = l.regions().iter().map(|r| (r.addr, r.len)).collect();
        assert_eq!(
            places,
            [
                (0x200, 64),
                (0x300, 32),
                (0x500, 32),
                (0x100, 0x40),
                (ARENA_BASE, 0x1230),
                (0, STATE_BYTES)
            ]
        );
        assert_eq!(m.checked, places[..4], "書き込めるかを見た範囲");
        let (l, r) = FillMem::new().fill(ARENA_BYTES + 4);
        assert_eq!(r, Ok(()));
        assert_eq!(l.regions()[4].len, ARENA_BYTES, "バッファの大きさで切る");
    }

    #[test]
    fn fill_layout_names_the_reason_and_the_region_of_each_failure() {
        use LayoutError::{EffectShape, NotWritable, Null, Unreadable};
        let with = |edit: &dyn Fn(&mut FillMem)| {
            let mut m = FillMem::new();
            edit(&mut m);
            m.fill(0).1
        };
        for (at, idx) in [(0x100, 0), (0x104, 1), (0x108, 2), (0x400, 2)] {
            let r = with(&|m| {
                m.w.insert(at, 0);
            });
            assert_eq!(r, Err(Null(idx)), "[{at:#x}] = 0");
        }
        for (at, idx) in [
            (0x100, 0),
            (0x104, 1),
            (0x108, 2),
            (0x400, 2),
            (0x404, 2),
            (0x408, 2),
        ] {
            let r = with(&|m| {
                m.w.remove(&at);
            });
            assert_eq!(r, Err(Unreadable(idx)), "[{at:#x}] が読めない");
        }
        let wrapped = with(&|m| {
            m.w.insert(0x108, u32::MAX - 3);
            m.w.insert(u32::MAX - 3, 0x500);
            m.w.insert(0, 2);
            m.w.insert(4, 1);
        });
        assert_eq!(wrapped, Err(Unreadable(2)), "フィールドが 4 GiB を越える");
        for (at, v, count, extra) in [(0x404, 3, 3, 1), (0x404, 0, 0, 1), (0x408, 0, 2, 0)] {
            let r = with(&|m| {
                m.w.insert(at, v);
            });
            assert_eq!(
                r,
                Err(EffectShape {
                    region: 2,
                    count,
                    extra
                })
            );
        }
        for (at, idx) in [(0x200, 0), (0x31F, 1), (0x500, 2), (0x13F, 3)] {
            let r = with(&|m| m.ro = Some(at));
            assert_eq!(r, Err(NotWritable(idx)), "{at:#x} が書けない");
        }
    }
}
