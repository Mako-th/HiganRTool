//! フック地点の表の型・表そのものの検査・実物のバイト列との照合。
//! アドレスと期待するバイト列は`th09_addr.rs`にだけ書く。
//!
//! 表の検査（`check_table`）は地点の使い方（`Use`）ごとに違う:
//! - inline detourで書く地点: `higanr_core::patch::check_site`の全部の条件
//! - callの飛び先を差し替える地点: `E8 rel32`の形と元の飛び先が表と合うこと。相対の分岐を断る`check_site`は通らないので使わない
//! - 照合だけの地点: 命令の長さの合計（書いてある行だけ）
//!
//! どの地点も書いてはいけない範囲やほかの地点と重なってはいけない。
#![forbid(unsafe_code)]

use higanr_core::patch::{self, AddrRange, DisjointError, Site, SiteError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Use {
    /// inline detour（5バイトの`jmp`とトランポリン）で書く。`instr_lens`は期待するバイト列の命令ごとの長さ。
    Detour { instr_lens: &'static [u8] },
    /// callの飛び先を差し替える。`addr`は **オペコード`E8`の位置**。期待するバイト列は`E8 rel32`の5バイト。
    /// 書き換えるのはrel32（`addr + 1`から4バイト）だけ。
    /// `original_target`: 元の飛び先。rel32から計算した値と一致するかを調べる。
    CallRel32 { original_target: u32 },
    /// 書かずに照合だけをする。読むだけの所・戻りアドレス・呼ぶ関数の入口に使う。
    /// `instr_lens`は期待するバイト列が命令の区切りで終わるときだけ入れる。関数の入口の先頭8バイトのように命令の途中で切れるなら`None`。
    VerifyOnly { instr_lens: Option<&'static [u8]> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SiteDef {
    pub name: &'static str,
    /// アドレス。image base `0x400000`に読み込まれた前提。
    pub addr: u32,
    pub expected: &'static [u8],
    pub kind: Use,
    /// 期待バイト列の出典（逆アセンブルの行）。
    pub source: &'static str,
}

impl SiteDef {
    pub fn range(&self) -> AddrRange {
        AddrRange {
            start: self.addr,
            end: self.addr.wrapping_add(self.expected.len() as u32),
        }
    }

    /// `check_disjoint`に渡すcoreの`Site`にする。
    /// `check_disjoint`はアドレスと長さしか見ないので命令の長さがない行は空のままでよい。`check_site`には渡さない。
    fn as_core_site(&self) -> Site {
        let instr_lens: &'static [u8] = match self.kind {
            Use::Detour { instr_lens } => instr_lens,
            Use::CallRel32 { .. } => &[5],
            Use::VerifyOnly { instr_lens } => instr_lens.unwrap_or(&[]),
        };
        Site {
            name: self.name,
            addr: self.addr,
            expected: self.expected,
            instr_lens,
        }
    }

    pub fn use_label(&self) -> &'static str {
        match self.kind {
            Use::Detour { .. } => "inline detour の予定",
            Use::CallRel32 { .. } => "call 先の差し替えの予定",
            Use::VerifyOnly { .. } => "照合だけ",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableError {
    /// inline detourの行が`check_site`の条件に合わない。
    Detour { name: &'static str, err: SiteError },
    /// 照合だけの行で命令の長さの合計が期待するバイト列の長さと違う。
    LenSumMismatch {
        name: &'static str,
        sum: usize,
        expected_len: usize,
    },
    /// callの行が`E8 rel32`の5バイトの形ではない。
    CallShape { name: &'static str },
    /// callの行でrel32から計算した飛び先が表の元の飛び先と違う。
    CallTarget {
        name: &'static str,
        computed: u32,
        original_target: u32,
    },
    /// inline detour以外の行が書いてはいけない範囲と重なった。inline detourの行なら`Detour`になる。
    Forbidden {
        name: &'static str,
        range: AddrRange,
    },
    /// 2つの行が重なった。
    Overlap(DisjointError),
}

/// 表そのものを検査する。最初に見つけた誤りを返す。
pub fn check_table(sites: &[SiteDef], forbidden: &[AddrRange]) -> Result<(), TableError> {
    for def in sites {
        match def.kind {
            Use::Detour { instr_lens } => {
                let site = Site {
                    name: def.name,
                    addr: def.addr,
                    expected: def.expected,
                    instr_lens,
                };
                patch::check_site(&site, forbidden).map_err(|err| TableError::Detour {
                    name: def.name,
                    err,
                })?;
            }
            Use::CallRel32 { original_target } => {
                let bytes: [u8; 5] = def
                    .expected
                    .try_into()
                    .map_err(|_| TableError::CallShape { name: def.name })?;
                let computed = patch::call_target(def.addr, &bytes)
                    .ok_or(TableError::CallShape { name: def.name })?;
                if computed != original_target {
                    return Err(TableError::CallTarget {
                        name: def.name,
                        computed,
                        original_target,
                    });
                }
                check_forbidden(def, forbidden)?;
            }
            Use::VerifyOnly { instr_lens } => {
                if let Some(lens) = instr_lens {
                    let sum: usize = lens.iter().map(|&l| l as usize).sum();
                    if sum != def.expected.len() {
                        return Err(TableError::LenSumMismatch {
                            name: def.name,
                            sum,
                            expected_len: def.expected.len(),
                        });
                    }
                }
                check_forbidden(def, forbidden)?;
            }
        }
    }
    // 照合だけの行も重なりを調べる。書く地点と重なっていると書いた後の照合が必ず合わなくなる。
    let core_sites: Vec<Site> = sites.iter().map(SiteDef::as_core_site).collect();
    let refs: Vec<&Site> = core_sites.iter().collect();
    patch::check_disjoint(&refs).map_err(TableError::Overlap)
}

fn check_forbidden(def: &SiteDef, forbidden: &[AddrRange]) -> Result<(), TableError> {
    let r = def.range();
    match forbidden.iter().find(|f| r.overlaps(f)) {
        Some(f) => Err(TableError::Forbidden {
            name: def.name,
            range: *f,
        }),
        None => Ok(()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiteOutcome {
    Match,
    /// 違っていた。`actual`は実際のバイト列（期待するバイト列と同じ長さ）。
    Mismatch {
        actual: Vec<u8>,
    },
    /// 読めなかった。コミット済みで読み取り可能なページではない。
    Unreadable,
}

/// 実物のバイト列を照合する。`actual`は読めなかったら`None`。
pub fn judge(def: &SiteDef, actual: Option<&[u8]>) -> SiteOutcome {
    match actual {
        None => SiteOutcome::Unreadable,
        Some(bytes) => match patch::verify(bytes, def.expected) {
            Ok(()) => SiteOutcome::Match,
            Err(_) => SiteOutcome::Mismatch {
                actual: bytes.to_vec(),
            },
        },
    }
}

/// `A1 08 31 4B 00`の形（ログと検査で使う）。
pub fn hex_bytes(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        s.push_str(&format!("{b:02X}"));
    }
    s
}

#[cfg(test)]
mod tests {
    //! 表の型の検査（合成の値）。実物の表の検査は`th09_addr.rs`の側にある。
    use super::*;

    #[test]
    fn judge_distinguishes_match_mismatch_and_unreadable() {
        let def = SiteDef {
            name: "synthetic",
            addr: 0x0060_1000,
            expected: &[0x55, 0x8B, 0xEC, 0x51, 0x90],
            kind: Use::VerifyOnly {
                instr_lens: Some(&[1, 2, 1, 1]),
            },
            source: "合成",
        };
        assert_eq!(
            judge(&def, Some(&[0x55, 0x8B, 0xEC, 0x51, 0x90])),
            SiteOutcome::Match
        );
        assert_eq!(
            judge(&def, Some(&[0x55, 0x8B, 0xEC, 0x51, 0x91])),
            SiteOutcome::Mismatch {
                actual: vec![0x55, 0x8B, 0xEC, 0x51, 0x91]
            }
        );
        assert_eq!(judge(&def, None), SiteOutcome::Unreadable);
    }

    #[test]
    fn hex_bytes_uses_the_same_form_as_the_notes() {
        assert_eq!(hex_bytes(&[0xA1, 0x08, 0x31, 0x4B, 0x00]), "A1 08 31 4B 00");
        assert_eq!(hex_bytes(&[]), "");
    }
}
