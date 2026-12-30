//! 台本の実行で撮った画面をPNGと`_shots.csv`にして数える。
//! 1. ゲームのスレッド（`shot_win::shot_on_draw`。描画の入口`0x0042DD51`から呼ぶ）: バックバッファを共有バッファへコピーし、結果をヘッダ（`H_*`）に書く
//! 2. 読み取りのスレッド: ヘッダと画素を受け取り、形式を変換してPNGに書く。1枚ごとに`_shots.csv`へ1行足す
//!
//! PNGにする処理は遅いのでゲームのスレッドではしない。画素の変換とPNGの組み立ては`higanr_core::shot`。
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::io::Write;

use higanr_core::script::{ABORT, END, POST, PRE, SETTLE, START, TRANSITION, WAIT};
use higanr_core::shot::{bytes_per_pixel, encode_png, to_rgb};

use crate::ticks::tsc_to_us;

/// 共有バッファの枚数。
pub const SHOT_SLOTS: usize = 4;
/// 共有バッファ1枚のバイト数（640×480で1画素4バイト）。
pub const SHOT_CAP: usize = 640 * 480 * 4;
/// 1回の実行で書くPNGの上限（枚）。
pub const SHOT_FILE_LIMIT: u32 = 400;

// ---- ヘッダ。共有バッファ1枚に1つ。u32のワードの並びで、ゲームのスレッドが書いて読み取りのスレッドが読む ----
pub const HEAD_WORDS: usize = 32;
/// 撮った順の番号（1から）。
pub const H_SERIAL: usize = 0;
/// 撮影の理由のビット（`higanr_core::script`の`START`〜`WAIT`）。
pub const H_REASON: usize = 1;
/// 要求を出したときの台本の段階の番号。観戦の処理が出した要求では`spectate_watch::shot_step_code`の値。
pub const H_STEP: usize = 2;
/// 要求を出したtickの番号k。
pub const H_K: usize = 3;
/// 描画した時点の`stub::SEQ`。入力の入口は番号を取るときに`SEQ`を進めるのでtick kの後の描画なら k + 1 になる。
pub const H_DRAW_SEQ: usize = 4;
/// 同じ描画の前に重なってまとめた要求の数。2つのtickが要求を出したら1。
pub const H_MERGED: usize = 5;
/// 撮れなかった理由（`Fail::code`）。0 = コピーできた。
pub const H_FAIL: usize = 6;
/// 呼んだD3D8の関数のビット（`C_*`）。
pub const H_CALLS: usize = 7;
// 各関数の戻り値（HRESULT）。
pub const H_HR_GETBACKBUFFER: usize = 8;
pub const H_HR_GETDESC: usize = 9;
pub const H_HR_LOCKRECT: usize = 10;
pub const H_HR_UNLOCKRECT: usize = 11;
/// Releaseの戻り値（残りの参照の数）。
pub const H_RELEASE: usize = 12;
/// D3DSURFACE_DESCの8ワード（Format・Type・Usage・Pool・Size・MultiSampleType・Width・Height）。
pub const H_DESC: usize = 13;
/// present parametersの3ワード（幅・高さ・形式）。
pub const H_PP: usize = 21;
/// LockRectが返したpitch（サーフェスの1行のバイト数）。
pub const H_PITCH: usize = 24;
/// コピーした幅・高さ・形式・バイト数。コピーできたときだけ入る。共有バッファの画素は行の間を空けずに詰めてある。
pub const H_WIDTH: usize = 25;
pub const H_HEIGHT: usize = 26;
pub const H_FORMAT: usize = 27;
pub const H_BYTES: usize = 28;
/// かかった時間（TSCの差。32ビットを越えたら最大値）。順に、GetBackBufferからReleaseまで / 画素のコピーだけ。
pub const H_TSC_TOTAL: usize = 29;
pub const H_TSC_COPY: usize = 30;
/// デバイスのアドレス（`[D3D8_DEVICE_PTR]`の値）。
pub const H_DEVICE: usize = 31;
const _: () = assert!(H_DESC + 8 == H_PP && H_PP + 3 == H_PITCH && H_DEVICE < HEAD_WORDS);

// `H_CALLS`のビット。GetBackBufferが成功したらReleaseをちょうど1回呼んだかを後から調べる（`release_balanced`）。
pub const C_GETBACKBUFFER: u32 = 1;
pub const C_GETDESC: u32 = 2;
pub const C_LOCKRECT: u32 = 4;
pub const C_UNLOCKRECT: u32 = 8;
pub const C_RELEASE: u32 = 16;

/// 撮れなかった理由（`H_FAIL`）。撮れなくてもヘッダは読み取りのスレッドへ渡す。そのときはヘッダだけに意味がある。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fail {
    Ok,
    /// `[D3D8_DEVICE_PTR]`が0。
    NoDevice,
    GetBackBuffer,
    /// GetBackBufferは成功したがサーフェスがNULL。
    NullSurface,
    GetDesc,
    /// 幅・高さがpresent parametersと違う。
    SizeMismatch,
    /// 幅か高さが0。
    ZeroSize,
    /// PNGにできない画素の形式。
    UnknownFormat,
    /// 共有バッファに収まらない。
    TooBig,
    /// 共有バッファを確保していない。
    NoBuffer,
    LockRect,
    /// LockRectは成功したが、pBitsがNULLかpitchが1行のバイト数より小さい。
    BadLock,
}

impl Fail {
    pub fn code(self) -> u32 {
        match self {
            Fail::Ok => 0,
            Fail::NoDevice => 1,
            Fail::GetBackBuffer => 2,
            Fail::NullSurface => 3,
            Fail::GetDesc => 4,
            Fail::SizeMismatch => 5,
            Fail::ZeroSize => 6,
            Fail::UnknownFormat => 7,
            Fail::TooBig => 8,
            Fail::NoBuffer => 9,
            Fail::LockRect => 10,
            Fail::BadLock => 11,
        }
    }

    pub fn from_code(c: u32) -> Option<Self> {
        let all = [
            Fail::Ok,
            Fail::NoDevice,
            Fail::GetBackBuffer,
            Fail::NullSurface,
            Fail::GetDesc,
            Fail::SizeMismatch,
            Fail::ZeroSize,
            Fail::UnknownFormat,
            Fail::TooBig,
            Fail::NoBuffer,
            Fail::LockRect,
            Fail::BadLock,
        ];
        all.into_iter().find(|f| f.code() == c)
    }

    pub fn name(self) -> &'static str {
        match self {
            Fail::Ok => "ok",
            Fail::NoDevice => "no_device",
            Fail::GetBackBuffer => "getbackbuffer",
            Fail::NullSurface => "null_surface",
            Fail::GetDesc => "getdesc",
            Fail::SizeMismatch => "size_mismatch",
            Fail::ZeroSize => "zero_size",
            Fail::UnknownFormat => "unknown_format",
            Fail::TooBig => "too_big",
            Fail::NoBuffer => "no_buffer",
            Fail::LockRect => "lockrect",
            Fail::BadLock => "bad_lock",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyPlan {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    /// 1行のバイト数（幅 × 1画素のバイト数）。
    pub row: u32,
    pub total: u32,
}

/// コピーしてよいかを決める。`desc`は`H_DESC`、`pp`は`H_PP`の並び。
/// 幅と高さがpresent parametersと同じで、形式が分かり、`cap`バイトに収まるときだけコピーしてよい。
pub fn plan_copy(desc: &[u32; 8], pp: &[u32; 3], cap: usize) -> Result<CopyPlan, Fail> {
    let (format, width, height) = (desc[0], desc[6], desc[7]);
    if (width, height) != (pp[0], pp[1]) {
        return Err(Fail::SizeMismatch);
    }
    if width == 0 || height == 0 {
        return Err(Fail::ZeroSize);
    }
    let bpp = bytes_per_pixel(format).ok_or(Fail::UnknownFormat)?;
    let row = width.checked_mul(bpp).ok_or(Fail::TooBig)?;
    let total = row.checked_mul(height).ok_or(Fail::TooBig)?;
    if total as usize > cap {
        return Err(Fail::TooBig);
    }
    Ok(CopyPlan {
        width,
        height,
        format,
        row,
        total,
    })
}

/// 撮影の理由の名前（ファイル名と`_shots.csv`に使う）。複数あればビットの小さい順に`+`でつなぐ（`pre+post`）。
pub fn reason_name(bits: u32) -> String {
    let names = [
        (START as u32, "start"),
        (PRE as u32, "pre"),
        (POST as u32, "post"),
        (TRANSITION as u32, "trans"),
        (SETTLE as u32, "settle"),
        (ABORT as u32, "abort"),
        (END as u32, "end"),
        (WAIT as u32, "wait"),
    ];
    let parts: Vec<&str> = names
        .iter()
        .filter(|(b, _)| bits & b != 0)
        .map(|(_, n)| *n)
        .collect();
    if parts.is_empty() {
        "none".to_string()
    } else {
        parts.join("+")
    }
}

pub fn shot_suffix(n: u32, k: u32, reason: u32) -> String {
    format!("_shot_{n:04}_k{k}_{}.png", reason_name(reason))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShotHead(pub [u32; HEAD_WORDS]);

impl ShotHead {
    pub fn get(&self, i: usize) -> u32 {
        self.0.get(i).copied().unwrap_or(0)
    }
    pub fn fail(&self) -> Option<Fail> {
        Fail::from_code(self.get(H_FAIL))
    }
    pub fn desc(&self) -> [u32; 8] {
        core::array::from_fn(|i| self.get(H_DESC + i))
    }
    pub fn pp(&self) -> [u32; 3] {
        core::array::from_fn(|i| self.get(H_PP + i))
    }
    /// Releaseを正しく呼んだかどうか。GetBackBufferがサーフェスを返したときは呼び、返さなかったときは呼んでいなければtrue。
    pub fn release_balanced(&self) -> bool {
        let c = self.get(H_CALLS);
        let gbb_ok = c & C_GETBACKBUFFER != 0 && (self.get(H_HR_GETBACKBUFFER) as i32) >= 0;
        let released = c & C_RELEASE != 0;
        let null_surface = self.fail() == Some(Fail::NullSurface);
        released == (gbb_ok && !null_surface)
    }

    /// 共有バッファの画素`pixels`をPNGにする。コピーできていなければ`Err`。
    pub fn to_png(self, pixels: &[u8]) -> Result<Vec<u8>, String> {
        if self.fail() != Some(Fail::Ok) {
            return Err("コピーできていない".to_string());
        }
        let (w, h, f) = (self.get(H_WIDTH), self.get(H_HEIGHT), self.get(H_FORMAT));
        let bpp = bytes_per_pixel(f).ok_or_else(|| format!("知らない形式 {f}"))?;
        let rgb = to_rgb(f, w, h, w.saturating_mul(bpp), pixels).map_err(|e| e.to_string())?;
        encode_png(w, h, &rgb).map_err(|e| e.to_string())
    }
}

/// ゲームのスレッドの側の数。
/// `placed`: 要求 / `merged`: 前の要求とまとめた要求 / `dropped_off`: 撮影が無効で捨てた要求
/// `taken`: 描画の入口が取り出した要求 / `no_free`: 共有バッファに空きがなく撮れなかった要求
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShotCounters {
    pub placed: u32,
    pub merged: u32,
    pub dropped_off: u32,
    pub taken: u32,
    pub no_free: u32,
    /// 撮影の中でパニックした回数。1回で撮影を止める。
    pub panicked: u32,
}

pub const SHOTS_CSV_HEADER: &str = "n,serial,k,draw_seq,reason,step,merged,result,width,height,format,pitch,hr_getbackbuffer,hr_getdesc,hr_lockrect,hr_unlockrect,release_ref,calls,device,desc_format,desc_type,desc_usage,desc_pool,desc_size,desc_multisample,desc_width,desc_height,pp_width,pp_height,pp_format,total_tsc,copy_tsc,total_us,copy_us,file";

fn hex(v: u32) -> String {
    format!("0x{v:08X}")
}

fn us_text(tsc: u32, freq: Option<f64>) -> String {
    freq.map_or(String::new(), |f| {
        format!("{:.1}", tsc_to_us(tsc as u64, f))
    })
}

/// 読み取りのスレッドの側の数。
#[derive(Debug, Clone, Default)]
pub struct ShotStats {
    /// 受け取った数（撮れなかったものも含む）。`_shots.csv`の通し番号になる。
    pub taken: u32,
    pub ok: u32,
    pub written: u32,
    /// PNGにできないかファイルに書けなかった数。
    pub write_failed: u32,
    /// 上限（`SHOT_FILE_LIMIT`）を越えたので書かなかった数。
    pub over_limit: u32,
    /// 撮れなかった数（理由ごと）。
    pub fails: BTreeMap<&'static str, u32>,
    pub unlock_failed: u32,
    /// `release_balanced`がfalseだった数。
    pub release_unbalanced: u32,
    pub total_tsc: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Taken {
    /// PNGに書く。中身はファイル名の後ろの部分で、本ログの名前に続ける。
    Write(String),
    /// 撮れたが上限（`SHOT_FILE_LIMIT`）を越えたので書かない。
    OverLimit,
    /// 撮れなかった。
    Failed,
}

impl ShotStats {
    /// 1枚分を数え、通し番号とどうするかを返す。書けたかどうかは呼び手が`written`か`write_failed`に足す。
    pub fn take(&mut self, head: &ShotHead) -> (u32, Taken) {
        self.taken += 1;
        let n = self.taken;
        let fail = head.fail();
        if !head.release_balanced() {
            self.release_unbalanced += 1;
        }
        if (head.get(H_CALLS) & C_UNLOCKRECT != 0) && (head.get(H_HR_UNLOCKRECT) as i32) < 0 {
            self.unlock_failed += 1;
        }
        match fail {
            Some(Fail::Ok) => {
                self.ok += 1;
                self.total_tsc.push(head.get(H_TSC_TOTAL));
                if self.written + self.write_failed >= SHOT_FILE_LIMIT {
                    self.over_limit += 1;
                    return (n, Taken::OverLimit);
                }
                (
                    n,
                    Taken::Write(shot_suffix(n, head.get(H_K), head.get(H_REASON))),
                )
            }
            Some(f) => {
                *self.fails.entry(f.name()).or_default() += 1;
                (n, Taken::Failed)
            }
            None => {
                *self.fails.entry("unknown_code").or_default() += 1;
                (n, Taken::Failed)
            }
        }
    }

    /// `_shots.csv`の1行。`file`は書いたPNGの名前。書かなければ空、上限を越えたなら`over_limit`。
    pub fn row(n: u32, head: &ShotHead, freq: Option<f64>, file: &str) -> String {
        let result = head.fail().map_or("unknown_code", Fail::name);
        let d = head.desc();
        let pp = head.pp();
        format!(
            "{n},{},{},{},{},{},{},{result},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{file}",
            head.get(H_SERIAL),
            head.get(H_K),
            head.get(H_DRAW_SEQ),
            reason_name(head.get(H_REASON)),
            head.get(H_STEP),
            head.get(H_MERGED),
            head.get(H_WIDTH),
            head.get(H_HEIGHT),
            head.get(H_FORMAT),
            head.get(H_PITCH) as i32,
            hex(head.get(H_HR_GETBACKBUFFER)),
            hex(head.get(H_HR_GETDESC)),
            hex(head.get(H_HR_LOCKRECT)),
            hex(head.get(H_HR_UNLOCKRECT)),
            head.get(H_RELEASE),
            head.get(H_CALLS),
            hex(head.get(H_DEVICE)),
            d[0],
            d[1],
            d[2],
            d[3],
            d[4],
            d[5],
            d[6],
            d[7],
            pp[0],
            pp[1],
            pp[2],
            head.get(H_TSC_TOTAL),
            head.get(H_TSC_COPY),
            us_text(head.get(H_TSC_TOTAL), freq),
            us_text(head.get(H_TSC_COPY), freq),
        )
    }

    pub fn write_summary(&self, out: &mut dyn Write, c: &ShotCounters, freq: Option<f64>) {
        let _ = writeln!(
            out,
            "撮影: 要求 {}（まとめた {}・撮影が無効で捨てた {}）/ 描画の入口が取り出した {} / 空きなし {} / 撮影のパニック {}",
            c.placed, c.merged, c.dropped_off, c.taken, c.no_free, c.panicked
        );
        let fails = if self.fails.is_empty() {
            "なし".to_string()
        } else {
            self.fails
                .iter()
                .map(|(k, v)| format!("{k} {v}"))
                .collect::<Vec<_>>()
                .join(" / ")
        };
        let _ = writeln!(
            out,
            "撮影: 読み取りのスレッドが受け取った {} / 撮れた {} / 書いた {} / 書けなかった {} / 上限（{SHOT_FILE_LIMIT} 枚）で書かなかった {} / 撮れなかった（理由ごと）{fails} / UnlockRect の失敗 {} / Release の数の崩れ {}",
            self.taken,
            self.ok,
            self.written,
            self.write_failed,
            self.over_limit,
            self.unlock_failed,
            self.release_unbalanced
        );
        let _ = match (freq, self.total_tsc.is_empty()) {
            (_, true) => writeln!(
                out,
                "撮影: コピーにかかった時間は測れていない（撮れた 0 枚）"
            ),
            (None, false) => writeln!(
                out,
                "撮影: コピーにかかった時間は TSC の周波数が求まらないので出しません（撮れた {} 枚）",
                self.total_tsc.len()
            ),
            (Some(f), false) => {
                let mut v = self.total_tsc.clone();
                v.sort_unstable();
                let us = |t: u32| tsc_to_us(t as u64, f);
                writeln!(
                    out,
                    "撮影: コピーにかかった時間（GetBackBuffer から Release まで。{} 枚）最小 {:.1} µs / 中央 {:.1} µs / 最大 {:.1} µs",
                    v.len(),
                    us(v[0]),
                    us(v[v.len() / 2]),
                    us(v[v.len() - 1])
                )
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use higanr_core::shot::{D3DFMT_R5G6B5, D3DFMT_X8R8G8B8};

    fn desc(format: u32, w: u32, h: u32) -> [u32; 8] {
        // Sizeは判断に使わないフィールド。桁あふれの件（幅0x8000_0000）でも作れるようwrappingで。
        [format, 1, 1, 0, w.wrapping_mul(h).wrapping_mul(4), 0, w, h]
    }

    #[test]
    fn plan_copy_decides_like_the_design() {
        let pp = [640, 480, D3DFMT_X8R8G8B8];
        assert_eq!(
            plan_copy(&desc(D3DFMT_X8R8G8B8, 640, 480), &pp, SHOT_CAP),
            Ok(CopyPlan {
                width: 640,
                height: 480,
                format: D3DFMT_X8R8G8B8,
                row: 2560,
                total: SHOT_CAP as u32
            })
        );
        assert_eq!(
            plan_copy(&desc(D3DFMT_R5G6B5, 640, 480), &pp, SHOT_CAP).map(|p| p.row),
            Ok(1280)
        );
        assert_eq!(
            plan_copy(&desc(D3DFMT_X8R8G8B8, 641, 480), &pp, SHOT_CAP),
            Err(Fail::SizeMismatch)
        );
        assert_eq!(
            plan_copy(&desc(D3DFMT_X8R8G8B8, 640, 479), &pp, SHOT_CAP),
            Err(Fail::SizeMismatch)
        );
        assert_eq!(
            plan_copy(&desc(99, 640, 480), &pp, SHOT_CAP),
            Err(Fail::UnknownFormat)
        );
        assert_eq!(
            plan_copy(&desc(D3DFMT_X8R8G8B8, 0, 480), &[0, 480, 22], SHOT_CAP),
            Err(Fail::ZeroSize)
        );
        assert_eq!(
            plan_copy(&desc(D3DFMT_X8R8G8B8, 640, 480), &pp, SHOT_CAP - 1),
            Err(Fail::TooBig)
        );
        assert_eq!(
            plan_copy(
                &desc(D3DFMT_X8R8G8B8, 0x8000_0000, 2),
                &[0x8000_0000, 2, 22],
                SHOT_CAP
            ),
            Err(Fail::TooBig)
        );
    }

    #[test]
    fn reason_names_and_file_suffix() {
        assert_eq!(reason_name((PRE | POST) as u32), "pre+post");
        assert_eq!(reason_name((TRANSITION | START) as u32), "start+trans");
        assert_eq!(reason_name(WAIT as u32), "wait");
        assert_eq!(
            reason_name((SETTLE | ABORT | END) as u32),
            "settle+abort+end"
        );
        assert_eq!(reason_name(0), "none");
        assert_eq!(
            shot_suffix(7, 1234, POST as u32),
            "_shot_0007_k1234_post.png"
        );
        for f in [Fail::Ok, Fail::NoDevice, Fail::BadLock, Fail::NoBuffer] {
            assert_eq!(Fail::from_code(f.code()), Some(f));
        }
        assert_eq!(Fail::from_code(99), None);
    }

    fn ok_head() -> ShotHead {
        let mut h = [0u32; HEAD_WORDS];
        h[H_FAIL] = Fail::Ok.code();
        h[H_CALLS] = C_GETBACKBUFFER | C_GETDESC | C_LOCKRECT | C_UNLOCKRECT | C_RELEASE;
        h[H_K] = 50;
        h[H_REASON] = PRE as u32;
        h[H_WIDTH] = 2;
        h[H_HEIGHT] = 1;
        h[H_FORMAT] = D3DFMT_X8R8G8B8;
        h[H_TSC_TOTAL] = 3000;
        ShotHead(h)
    }

    #[test]
    fn release_balance_is_judged_from_the_calls() {
        assert!(ok_head().release_balanced());
        let mut h = ok_head();
        h.0[H_CALLS] &= !C_RELEASE;
        assert!(!h.release_balanced(), "Release を抜いた道");
        let mut g = ShotHead([0; HEAD_WORDS]);
        g.0[H_FAIL] = Fail::GetBackBuffer.code();
        g.0[H_CALLS] = C_GETBACKBUFFER;
        g.0[H_HR_GETBACKBUFFER] = 0x8876_086C; // D3DERR_INVALIDCALL
        assert!(g.release_balanced());
        g.0[H_CALLS] |= C_RELEASE;
        assert!(
            !g.release_balanced(),
            "失敗した GetBackBuffer の後に Release"
        );
        let mut n = ShotHead([0; HEAD_WORDS]);
        n.0[H_FAIL] = Fail::NullSurface.code();
        n.0[H_CALLS] = C_GETBACKBUFFER;
        assert!(n.release_balanced());
    }

    #[test]
    fn stats_limit_fails_and_rows() {
        let mut s = ShotStats::default();
        for i in 0..SHOT_FILE_LIMIT {
            let (n, what) = s.take(&ok_head());
            assert_eq!(n, i + 1);
            assert_eq!(what, Taken::Write(shot_suffix(n, 50, PRE as u32)));
            s.written += 1;
        }
        let (n, what) = s.take(&ok_head());
        assert_eq!((n, what), (SHOT_FILE_LIMIT + 1, Taken::OverLimit));
        assert_eq!(s.over_limit, 1);
        let mut f = ShotHead([0; HEAD_WORDS]);
        f.0[H_FAIL] = Fail::LockRect.code();
        f.0[H_CALLS] = C_GETBACKBUFFER | C_GETDESC | C_LOCKRECT | C_RELEASE;
        f.0[H_TSC_TOTAL] = 999_999;
        let (_, what) = s.take(&f);
        assert_eq!(what, Taken::Failed);
        assert_eq!(s.fails.get("lockrect"), Some(&1));
        assert_eq!(
            s.total_tsc.len(),
            SHOT_FILE_LIMIT as usize + 1,
            "撮れなかったものの時間を取った"
        );
        let row = ShotStats::row(3, &ok_head(), Some(1e9), "x.png");
        assert!(
            row.starts_with("3,0,50,0,pre,0,0,ok,2,1,22,0,0x00000000"),
            "{row}"
        );
        assert!(row.ends_with(",3.0,0.0,x.png"), "{row}");
        assert_eq!(row.split(',').count(), SHOTS_CSV_HEADER.split(',').count());
        let mut out = Vec::new();
        s.write_summary(&mut out, &ShotCounters::default(), Some(1e9));
        let log = String::from_utf8(out).unwrap();
        assert!(log.contains("撮れなかった（理由ごと）lockrect 1"), "{log}");
        assert!(
            log.contains("最小 3.0 µs / 中央 3.0 µs / 最大 3.0 µs"),
            "{log}"
        );
    }

    #[test]
    fn to_png_roundtrips_a_two_pixel_picture() {
        let h = ok_head();
        // B,G,R,X: 赤・青。
        let px = [0, 0, 0xFF, 0, 0xFF, 0, 0, 0];
        let png_bytes = h.to_png(&px).expect("PNG");
        let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
        let mut reader = decoder.read_info().expect("read_info");
        let mut buf = vec![0u8; reader.output_buffer_size().expect("size")];
        let info = reader.next_frame(&mut buf).expect("frame");
        assert_eq!((info.width, info.height), (2, 1));
        assert_eq!(&buf[..6], &[255, 0, 0, 0, 0, 255]);
        let mut bad = ok_head();
        bad.0[H_FAIL] = Fail::TooBig.code();
        assert!(bad.to_png(&px).is_err());
    }
}
