//! 画面に文字を描く処理のうちunsafeの要らない部分。D3D8とGDIの呼び出しは`overlay_win.rs`、頂点と文字の表の計算は`higanr_core::overlay`にある。
//! - `TEXT`: 表示する文。更新スレッド（1本）が書き、ゲームのスレッド（描画の入口）が読む
//! - `TIMINGS`: 文字を描くのにかかった時間。ゲームのスレッドが書き、読み取りのスレッドが終わりに読む
//! - `Fail`・`GameFontWhy`: 描けなかった理由
//! - `probe_game_font`: ゲーム自身の文字（ascii.anm）をコピーする前のチェック
//! - `stream0_to_restore`: 描いた後にゲームへ戻す頂点バッファ
//! - `Updater`: fpsの行を作る
//! - `install`・`finish`: 設置と本ログへの集計（`session::run`が呼ぶ）
//!
//! ゲームのスレッドで走る部分は確保もロック待ちもしない。文が書きかけなら読み直し、それでも読めなければそのフレームは文を描かない。
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering, fence};
use std::io::Write;

use higanr_core::overlay::{self as ov, GAME_GLYPHS, MAX_TEXT, Rect, Status, game_index};
use higanr_core::pacing::Dist;
use higanr_core::save_skip::SCREEN_TITLE;

use crate::log_mode::detail_out;
use crate::scripted::SCENE_MENU;
use crate::th09_addr::{
    ANM_LOADED_START, ANM_LOADED_STRIDE, ANM_QUAD_VB, ANM_VTX_FORMAT, ANM_VTX_FORMAT_QUAD_VB,
    ASCII_ANM_INDEX, ASCII_ANM_NAME, LOADED_FILE, LOADED_NAME, LOADED_PROGRESS, LOADED_SPRITES,
    SPRITE_CHAR_BASE, SPRITE_H, SPRITE_STRIDE, SPRITE_TEX_H, SPRITE_TEX_W, SPRITE_TEXTURE,
    SPRITE_W, SPRITE_X0, SPRITE_X1, SPRITE_Y0, SPRITE_Y1,
};

// ---- 文のダブルバッファ ----

/// 1つの文に入るUTF-16の単位の数（= `MAX_TEXT`）。日本語（基本面）は1文字1単位なので128文字まで入る。
pub const TEXT_UNITS: usize = MAX_TEXT;
const BOX_WORDS: usize = TEXT_UNITS / 2;
const _: () = assert!(TEXT_UNITS.is_multiple_of(2) && BOX_WORDS * 2 == TEXT_UNITS);

/// 文1つ分のバッファ。
struct TextSlot {
    /// タグ。奇数なら書き込み中。読み手は中身の前と後で読み、変わっていたら中身を捨てる（seqlock）。
    seq: AtomicU32,
    len: AtomicU32,
    /// UTF-16の単位を2つずつ入れる。下位16ビットが先の単位。
    words: [AtomicU32; BOX_WORDS],
}

/// 表示する文の受け渡し。書き手は更新スレッドだけ。
/// バッファは2つあり、`generation`のbit0が読む方の番号。書き手はもう一方に書いてから`generation`を進める。
/// 読んでいる間に2回書かれると同じバッファに重なるがタグが変わるので読み手に分かる。
pub struct TextBox {
    generation: AtomicU32,
    slots: [TextSlot; 2],
}

impl TextBox {
    pub const fn new() -> TextBox {
        TextBox {
            generation: AtomicU32::new(0),
            slots: [const {
                TextSlot {
                    seq: AtomicU32::new(0),
                    len: AtomicU32::new(0),
                    words: [const { AtomicU32::new(0) }; BOX_WORDS],
                }
            }; 2],
        }
    }

    /// 文を書く。呼ぶのは1つのスレッドだけにする。`MAX_TEXT`単位に入らない分は捨てる。2単位の文字の途中では切らない。
    pub fn publish(&self, text: &str) {
        let mut units = [0u16; TEXT_UNITS];
        let len = ov::encode_utf16_capped(text, &mut units);
        let g = self.generation.load(Ordering::Relaxed).wrapping_add(1);
        let slot = &self.slots[(g & 1) as usize];
        let s = slot.seq.load(Ordering::Relaxed);
        slot.seq.store(s.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        for (w, pair) in slot.words.iter().zip(units.as_chunks::<2>().0) {
            w.store(
                u32::from(pair[0]) | u32::from(pair[1]) << 16,
                Ordering::Relaxed,
            );
        }
        slot.len.store(len as u32, Ordering::Relaxed);
        slot.seq.store(s.wrapping_add(2), Ordering::Release);
        self.generation.store(g, Ordering::Release);
    }

    /// 最後に書かれた文を`buf`にコピーする。確保しない。
    /// 戻り値: 単位の数。書きかけか長さが壊れていれば`None`
    pub fn read(&self, buf: &mut [u16; TEXT_UNITS]) -> Option<usize> {
        self.read_with(buf, || {}, || {})
    }

    /// `read`の中身。`mid`と`between`は検査が「読んでいる間に書かれた」場面を作るためのもの。本物は何もしない。
    /// `mid`: 前半をコピーした後、後半をコピーする前に呼ぶ / `between`: 全部をコピーした後、タグを読み直す前に呼ぶ
    fn read_with(
        &self,
        buf: &mut [u16; TEXT_UNITS],
        mid: impl FnOnce(),
        between: impl FnOnce(),
    ) -> Option<usize> {
        let g = self.generation.load(Ordering::Acquire);
        let slot = &self.slots[(g & 1) as usize];
        let s1 = slot.seq.load(Ordering::Acquire);
        if s1 & 1 != 0 {
            return None;
        }
        let len = slot.len.load(Ordering::Relaxed) as usize;
        let copy = |words: &[AtomicU32], out: &mut [[u16; 2]]| {
            for (w, pair) in words.iter().zip(out) {
                let v = w.load(Ordering::Relaxed);
                *pair = [v as u16, (v >> 16) as u16];
            }
        };
        let (lo, hi) = slot.words.split_at(BOX_WORDS / 2);
        let (out_lo, out_hi) = buf.as_chunks_mut::<2>().0.split_at_mut(BOX_WORDS / 2);
        copy(lo, out_lo);
        mid();
        copy(hi, out_hi);
        between();
        fence(Ordering::Acquire);
        let s2 = slot.seq.load(Ordering::Relaxed);
        if s1 != s2 || len > MAX_TEXT {
            return None;
        }
        Some(len)
    }

    /// 検査用: 次に読まれるバッファを書き込み中の状態にする。falseで元に戻す。
    #[cfg(test)]
    pub(crate) fn mark_writing(&self, writing: bool) {
        let g = self.generation.load(Ordering::SeqCst);
        let seq = &self.slots[(g & 1) as usize].seq;
        let s = seq.load(Ordering::SeqCst);
        if (s & 1 != 0) != writing {
            seq.store(s.wrapping_add(1), Ordering::SeqCst);
        }
    }
}

impl Default for TextBox {
    fn default() -> Self {
        TextBox::new()
    }
}

/// 画面に出す文。`\n`で区切って最大`MAX_LINES`行。描画の入口が読む。
pub static TEXT: TextBox = TextBox::new();

/// タイトル画面のバージョンの行を出すかどうか。ゲームのスレッドが書き（`publish_title_mark`）、描画の入口が読む（`title_mark_up`）。
/// 検査ではスレッドごとに持つ。並列に走る別の検査の値が混ざらないようにするため。
#[cfg(not(test))]
static TITLE_MARK: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
thread_local! {
    static TITLE_MARK: AtomicBool = const { AtomicBool::new(false) };
}

#[cfg(not(test))]
fn set_title_mark(on: bool) {
    TITLE_MARK.store(on, Ordering::Relaxed);
}

#[cfg(test)]
fn set_title_mark(on: bool) {
    TITLE_MARK.with(|m| m.store(on, Ordering::Relaxed));
}

#[cfg(not(test))]
pub fn title_mark_up() -> bool {
    TITLE_MARK.load(Ordering::Relaxed)
}

#[cfg(test)]
pub fn title_mark_up() -> bool {
    TITLE_MARK.with(|m| m.load(Ordering::Relaxed))
}

/// タイトル画面のバージョンの行を出すかどうかを決める。
/// `screen`: MainMenuの画面の番号（読めなければ`None`） / `board_shown`: ゲーム内のメニューの盤（画面6）が出ているかどうか。重ねて描かないために見る
/// 画面の番号はメニューの場面のときだけ信じる。MainMenuのポインタは場面2になっても0に戻らず、前の画面の番号が読めてしまう。
pub fn title_mark_visible(scene: u32, screen: Option<u32>, board_shown: bool) -> bool {
    scene == SCENE_MENU && screen == Some(SCREEN_TITLE) && !board_shown
}

pub fn hide_title_mark() {
    set_title_mark(false);
}

pub fn publish_title_mark(scene: u32, screen: Option<u32>, board_shown: bool) {
    set_title_mark(title_mark_visible(scene, screen, board_shown));
}

// ---- 1フレームの上乗せ ----

/// 残す記録の件数（60 fpsで約68秒分）。百分位は残した分から出し、最大は始めからの全部から出す。
pub const TIMING_LEN: usize = 4096;

/// 描画の入口で文字を描くのにかかった時間（QPCのカウント）。書くのはゲームのスレッドだけ。
pub struct Timings {
    /// 始めからの件数。次に書く位置もこれで決まる。
    n: AtomicU32,
    max: AtomicU32,
    ring: [AtomicU32; TIMING_LEN],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimingSnapshot {
    pub total: u32,
    pub max: u32,
    /// 最後の`min(total, TIMING_LEN)`件（順は問わない）。
    pub recent: Vec<i64>,
}

impl Timings {
    pub const fn new() -> Timings {
        Timings {
            n: AtomicU32::new(0),
            max: AtomicU32::new(0),
            ring: [const { AtomicU32::new(0) }; TIMING_LEN],
        }
    }

    pub fn record(&self, ticks: u32) {
        let i = self.n.load(Ordering::Relaxed);
        self.ring[i as usize % TIMING_LEN].store(ticks, Ordering::Relaxed);
        if ticks > self.max.load(Ordering::Relaxed) {
            self.max.store(ticks, Ordering::Relaxed);
        }
        self.n.store(i.wrapping_add(1), Ordering::Release);
    }

    /// 今の記録をコピーする（読み取りのスレッド用）。ゲームのスレッドが書いている最中でも1件ずつは新しい値か1周前の値になる。
    pub fn snapshot(&self) -> TimingSnapshot {
        let total = self.n.load(Ordering::Acquire);
        let k = (total as usize).min(TIMING_LEN);
        TimingSnapshot {
            total,
            max: self.max.load(Ordering::Relaxed),
            recent: self.ring[..k]
                .iter()
                .map(|a| a.load(Ordering::Relaxed) as i64)
                .collect(),
        }
    }

    #[cfg(test)]
    pub fn reset(&self) {
        self.n.store(0, Ordering::SeqCst);
        self.max.store(0, Ordering::SeqCst);
    }
}

impl Default for Timings {
    fn default() -> Self {
        Timings::new()
    }
}

pub static TIMINGS: Timings = Timings::new();

// ---- 描けなかった理由と回数 ----

/// 描くのを止めた理由。最初の1つだけを残す（`overlay_win::FAIL`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fail {
    None = 0,
    /// 文字の表が用意されていない（設置の順の誤り）。
    NoAtlas = 1,
    /// CreateTextureが失敗した。
    CreateTexture = 2,
    /// テクスチャのLockRectが失敗したか画素の領域が返らなかった。
    LockTexture = 3,
    /// 描画の状態を読む`Get*`が失敗した。描いた後に元へ戻せないので描かない。
    GetState = 4,
    /// デバイスが作り直された（アドレスがテクスチャを作ったときと違う）。前のテクスチャは使えない。
    DeviceChanged = 5,
    /// ゲームのスレッドでパニックを受けた。
    Panic = 6,
}

impl Fail {
    pub fn from_code(c: u32) -> Option<Fail> {
        Some(match c {
            0 => Fail::None,
            1 => Fail::NoAtlas,
            2 => Fail::CreateTexture,
            3 => Fail::LockTexture,
            4 => Fail::GetState,
            5 => Fail::DeviceChanged,
            6 => Fail::Panic,
            _ => return None,
        })
    }

    pub fn text(self) -> &'static str {
        match self {
            Fail::None => "なし",
            Fail::NoAtlas => "文字の表が置かれていない",
            Fail::CreateTexture => "CreateTexture が失敗した",
            Fail::LockTexture => "テクスチャの LockRect が失敗した",
            Fail::GetState => "状態を読む Get* が失敗した（戻せないので描かない）",
            Fail::DeviceChanged => "デバイスが作り直された（前のデバイスのテクスチャは使わない）",
            Fail::Panic => "ゲームのスレッドでパニックを受けた",
        }
    }
}

// `Fail::GetState`のときに失敗した呼び出しの番号（`stop_detail`の`call`）。
pub const GET_RENDER_STATE: u32 = 1;
pub const GET_TEXTURE_STAGE_STATE: u32 = 2;
pub const GET_VERTEX_SHADER: u32 = 3;
pub const GET_VIEWPORT: u32 = 4;

/// 失敗した呼び出しを1つの値にまとめる。上位16ビット = 呼び出しの番号、下位16ビット = 引数（`GET_TEXTURE_STAGE_STATE`では ステージ << 8 | 種類）。
pub fn stop_detail(call: u32, arg: u32) -> u32 {
    call << 16 | (arg & 0xFFFF)
}

fn stop_detail_text(detail: u32) -> Option<String> {
    let arg = detail & 0xFFFF;
    Some(match detail >> 16 {
        GET_RENDER_STATE => format!("GetRenderState({arg})"),
        GET_TEXTURE_STAGE_STATE => {
            format!("GetTextureStageState(段 {}, 種類 {})", arg >> 8, arg & 0xFF)
        }
        GET_VERTEX_SHADER => "GetVertexShader".to_string(),
        GET_VIEWPORT => "GetViewport".to_string(),
        _ => return None,
    })
}

/// 描画を止めたときの本ログの1行。
/// `fail`: `Fail`の番号 / `hr`: 失敗した呼び出しのHRESULT。0なら呼び出しの失敗ではない / `detail`: `stop_detail`の値。0ならなし
pub fn stop_line(fail: u32, hr: u32, detail: u32) -> String {
    let why = Fail::from_code(fail).map_or_else(
        || format!("知らない理由の番号 {fail}"),
        |f| f.text().to_string(),
    );
    let call = stop_detail_text(detail).map_or(String::new(), |c| format!(" / 呼び出し: {c}"));
    let hr = if hr == 0 {
        "HRESULT: 無し".to_string()
    } else {
        format!("HRESULT: 0x{hr:08X}")
    };
    format!("文字の描画: 描画を止めました。以後は文字を描きません（{why}{call} / {hr}）")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OverlayCounters {
    /// 描いたフレーム。
    pub drawn: u32,
    /// `TestCooperativeLevel`がD3D_OKでなく描かなかったフレーム（デバイスが失われている間）。
    pub lost: u32,
    /// デバイスのアドレスが0で描かなかったフレーム。
    pub no_device: u32,
    /// 文が書きかけで読めず、右下の行を描かなかったフレーム。
    pub torn: u32,
    /// `DrawPrimitiveUP`が失敗したフレーム。
    pub draw_failed: u32,
    /// 描画の状態を設定する`Set*`か元に戻す`Set*`が失敗した回数。
    pub set_failed: u32,
    pub panics: u32,
    /// 止めた理由（`Fail`の番号）とそのときのHRESULT。
    pub fail: u32,
    pub fail_hr: u32,
    /// 準備（テクスチャを作って文字の表をコピーする・ゲームの文字をコピーする）にかかった時間（QPCのカウント）。準備をするたびに上書きする。
    pub setup_ticks: u32,
}

// ---- ゲームの文字（ascii.anm）を読み取る前のチェック ----

/// ゲームの文字をコピーできていない理由。`overlay_win`が最後の1つを覚え、本ログに書く。
/// - 1〜10: まだ読み込み前かもしれないので試し直す
/// - 20〜27: 直らないのでもう試さない。`LockFailed`だけは`GF_LOCK_FAIL_LIMIT`回失敗するまで試し直す
/// - 30: コピーした後に更新スレッドが失敗した
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameFontWhy {
    None = 0,
    // ---- 試し直す ----
    /// AsciiManagerが持つ読み込みスロットへのポインタが0か読めない。ゲームの初期化の前。
    NoLoadedPtr = 1,
    /// AnmManagerのポインタが0か読めない。
    NoAnmManager = 2,
    /// 読み込みスロットのアドレスが`[AnmManager] + 0x144`と違う。別のものを指している。
    PtrMismatch = 3,
    /// ascii.anmを読み込み中。ファイルの中身がないか読み込みの進みが0でない。
    NotLoaded = 4,
    /// 読み込みスロットの名前が`ascii.anm`でない。
    NameMismatch = 5,
    /// スプライトの配列のポインタが0か、スプライトが読めない。
    SpriteUnreadable = 6,
    /// スプライトのフィールドが不正（テクスチャのポインタが0・矩形が空か画素の整数でない・テクスチャの大きさと合わない）。
    SpriteBad = 7,
    /// 文字によってテクスチャのポインタや大きさが違う。
    TextureDiffers = 8,
    /// 自分のテクスチャかコピー先の作業場がまだない。
    NoOwnTexture = 9,
    /// ゲームのテクスチャのvtableが自分のテクスチャと違う。`IDirect3DTexture8`ではなさそうなので触らない。
    VtableMismatch = 10,
    // ---- 試さない ----
    /// GetLevelDescが失敗した。
    LevelDescFailed = 20,
    /// コピーできない画素の形式。
    FormatUnsupported = 21,
    /// GetLevelDescの大きさがスプライトのフィールドの大きさと違う。
    DimsMismatch = 22,
    /// 文字の絵が予約した枠（16×16）より大きい。
    GlyphTooBig = 23,
    /// LockRectが失敗した。試し直している間もこの理由になる。
    LockFailed = 24,
    /// 画素を切り出せなかった。呼ぶ前のチェックを通っていれば起きないはず。
    ExtractFailed = 25,
    /// `GF_MAX_ATTEMPTS`回試してもコピーできる状態にならなかった。
    GaveUp = 26,
    /// 文字の絵の指紋が元の花映塚の値（`KNOWN_GAME_FONT_HASHES`）にない。英語パッチなどで差し替わっている。
    Differs = 27,
    // ---- 更新スレッド ----
    /// 更新スレッドがコピーした後の文字の表を作れなかった。
    ApplyFailed = 30,
}

impl GameFontWhy {
    pub fn from_code(c: u32) -> Option<GameFontWhy> {
        use GameFontWhy::*;
        [
            None,
            NoLoadedPtr,
            NoAnmManager,
            PtrMismatch,
            NotLoaded,
            NameMismatch,
            SpriteUnreadable,
            SpriteBad,
            TextureDiffers,
            NoOwnTexture,
            VtableMismatch,
            LevelDescFailed,
            FormatUnsupported,
            DimsMismatch,
            GlyphTooBig,
            LockFailed,
            ExtractFailed,
            GaveUp,
            Differs,
            ApplyFailed,
        ]
        .into_iter()
        .find(|w| *w as u32 == c)
    }

    pub fn text(self) -> &'static str {
        match self {
            GameFontWhy::None => "なし",
            GameFontWhy::NoLoadedPtr => {
                "AsciiManager の読み込み口のポインタが 0 か読めない（ゲームの初期化の前）"
            }
            GameFontWhy::NoAnmManager => "AnmManager のポインタが 0 か読めない",
            GameFontWhy::PtrMismatch => "読み込み口が AnmManager の窓 1 の位置（+0x144）と違う",
            GameFontWhy::NotLoaded => {
                "ascii.anm を読み込み中（ファイルの中身が無いか、読み込みの進みが 0 でない）"
            }
            GameFontWhy::NameMismatch => "読み込み口の名前が ascii.anm でない",
            GameFontWhy::SpriteUnreadable => "スプライトの配列が読めない",
            GameFontWhy::SpriteBad => {
                "スプライトの欄が変（テクスチャ 0・矩形が空か整数でない・テクスチャの大きさと合わない）"
            }
            GameFontWhy::TextureDiffers => "文字によってテクスチャが違う",
            GameFontWhy::NoOwnTexture => "自分のテクスチャがまだ無い",
            GameFontWhy::VtableMismatch => "ゲームのテクスチャの vtable が自分のテクスチャと違う",
            GameFontWhy::LevelDescFailed => "GetLevelDesc が失敗した",
            GameFontWhy::FormatUnsupported => "コピーできない画素の形式",
            GameFontWhy::DimsMismatch => "GetLevelDesc の大きさがスプライトの欄と違う",
            GameFontWhy::GlyphTooBig => "文字の絵が予約した枠より大きい",
            GameFontWhy::LockFailed => "LockRect が失敗した",
            GameFontWhy::ExtractFailed => "画素の切り出しが断られた",
            GameFontWhy::GaveUp => "試す回数の上限を越えたので、もう試さない",
            GameFontWhy::Differs => "元の花映塚と異なるため不使用（パッチの可能性）",
            GameFontWhy::ApplyFailed => "更新スレッドがコピーした後の文字の表を作れなかった",
        }
    }
}

// ---- ゲームの文字のコピーと文字の表の差し替えを試し直す決まり（`overlay_win`が使う）----

/// ゲームの文字のコピーを試す間隔（描画の入口を通った回数）。60 fpsで約0.5秒。
/// 1回の試しはVirtualQueryで確認しながら数か所を読むだけで軽いが読み込みを長く待つ間に毎フレーム試す必要はない。
pub const GF_EVERY: u32 = 30;
/// 試す回数の上限。600回 × 30フレーム = 5分。越えたらもう試さず、GDIの文字で描き続ける。
/// ゲームはascii.anmを起動時に読み込む（`0x004344ED`〜`0x00434503`のAsciiManagerの初期化）ので描画が始まってから長くはかからないはず（読み込みにかかる時間は測っていない）。
/// 5分を越えても読み込み前ならゲームの作りが想定と違う（別のバージョンなど）。
pub const GF_MAX_ATTEMPTS: u32 = 600;
/// LockRectがこの回数失敗したらあきらめる。
pub const GF_LOCK_FAIL_LIMIT: u32 = 5;

/// 今のフレームでゲームの文字のコピーを試すかどうか（`gf_gate`の結果）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GfGate {
    /// 試す間隔ではないので何もしない。
    Skip,
    /// 試す。
    Try,
    /// 試す間隔だが回数の上限を越えた。もう試さない。
    GiveUp,
}

/// `frame`: 描画の入口を通った番号（0から） / `attempts`: これまでに試した回数
pub fn gf_gate(frame: u32, attempts: u32) -> GfGate {
    if !frame.is_multiple_of(GF_EVERY) {
        GfGate::Skip
    } else if attempts >= GF_MAX_ATTEMPTS {
        GfGate::GiveUp
    } else {
        GfGate::Try
    }
}

pub fn gf_lock_gives_up(fails: u32) -> bool {
    fails >= GF_LOCK_FAIL_LIMIT
}

/// 文字の表を差し替えるときにテクスチャを作り直す回数の上限（最初の1回を含む）。失敗している間もあきらめた後も差し替え前のテクスチャで描き続ける。
pub const SWAP_MAX_TRIES: u32 = 3;
/// 失敗してから次に試すまでに描画の入口を通る回数（60 fpsで約1秒）。失敗した後に毎フレームCreateTextureを呼ばないようにする。
pub const SWAP_RETRY_EVERY: u32 = 60;

/// 差し替えのテクスチャを今作るかどうか。最初の1回はすぐ作る。
/// `tries`: これまでに試した回数 / `frames_since`: 最後の失敗の後に描画の入口を通った回数
pub fn swap_should_try(tries: u32, frames_since: u32) -> bool {
    tries == 0 || (tries < SWAP_MAX_TRIES && frames_since >= SWAP_RETRY_EVERY)
}

/// `probe_game_font`が読み始めるアドレス。本物は`th09_addr`の定数、検査は偽のメモリのアドレス。
#[derive(Debug, Clone, Copy)]
pub struct GameAddrs {
    /// AsciiManagerが持つ読み込みスロットへのポインタのアドレス（`ASCII_ANM_LOADED_PTR`）。
    pub loaded_ptr: u32,
    /// AnmManagerのポインタが入っているアドレス（`ANM_MANAGER_PTR`）。
    pub anm_manager_ptr: u32,
}

/// 1文字分のスプライト。`rect`はテクスチャの上の矩形（画素）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpriteInfo {
    pub rect: Rect,
    /// 画面に描く幅と高さ（`+0x34`と`+0x30`を四捨五入）。読めなければ0。0なら`apply_game_font`は絵の大きさで描く。
    pub quad_w: u32,
    pub quad_h: u32,
}

/// `probe_game_font`のチェックが通った結果。どの文字の絵も同じ1枚のテクスチャに載っている。
#[derive(Debug, Clone, Copy)]
pub struct Probed {
    pub texture: u32,
    pub tex_w: u32,
    pub tex_h: u32,
    /// 枠の番号は`game_index`。`` ` ``の枠は`None`。
    pub sprites: [Option<SpriteInfo>; GAME_GLYPHS],
}

/// ゲームのメモリを読む関数。`addr`から`buf.len()`バイトを読む。ヒープを使わない。戻り値: 読めたかどうか
pub type ReadMem<'a> = &'a mut dyn FnMut(u32, &mut [u8]) -> bool;

fn rd32(read: ReadMem, addr: u32) -> Option<u32> {
    let mut b = [0u8; 4];
    read(addr, &mut b).then(|| u32::from_le_bytes(b))
}

fn u32_at(b: &[u8], off: u32) -> Option<u32> {
    let o = off as usize;
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

fn f32_at(b: &[u8], off: u32) -> Option<f32> {
    let o = off as usize;
    Some(f32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

/// 画素の座標を整数にする。整数から0.01を越えてずれているか0〜65536の外なら`None`。
fn pixel_of(f: f32) -> Option<u32> {
    (f.is_finite() && (0.0..=65536.0).contains(&f) && (f - f.round()).abs() <= 0.01)
        .then(|| f.round() as u32)
}

/// ゲームがascii.anmを読み終えているかを調べ、英数字のスプライトを読む。ゲームのメモリは読むだけ。確保しない。次の順に調べる。
/// 1. 読み込みスロットのアドレスL = `[loaded_ptr]`とAnmManagerのアドレスM = `[anm_manager_ptr]`が0でない
/// 2. `L == M + 0x120 × 1 + 0x24`。ゲームが番号1の読み込みスロットを返す式と同じ（`0x0043C640`〜`0x0043C682`）
/// 3. ファイルの中身`[L+4]`が0でなく、読み込みの進み`[L+0x18]`が0。ゲームも進みが0になるまで待つ（`0x0043C7D0`〜）
/// 4. 名前`L+0x20`が`"ascii.anm\0"`
/// 5. スプライトの配列`[L+0x0C]`が0でなく、文字`0x21`〜`0x7E`（`` ` ``を除く）の0x44バイトずつが読める
/// 6. どの文字もテクスチャ（`+4`）が0でなく同じ
/// 7. どの文字も矩形（`+8`〜`+0x14`）が整数の画素で空でなく、テクスチャの大きさ（幅`+0x1C`・高さ`+0x18`）に収まる
pub fn probe_game_font(read: ReadMem, a: GameAddrs) -> Result<Probed, GameFontWhy> {
    let l = rd32(read, a.loaded_ptr)
        .filter(|&v| v != 0)
        .ok_or(GameFontWhy::NoLoadedPtr)?;
    let m = rd32(read, a.anm_manager_ptr)
        .filter(|&v| v != 0)
        .ok_or(GameFontWhy::NoAnmManager)?;
    let want = m
        .checked_add(ANM_LOADED_STRIDE * ASCII_ANM_INDEX + ANM_LOADED_START)
        .ok_or(GameFontWhy::PtrMismatch)?;
    if l != want {
        return Err(GameFontWhy::PtrMismatch);
    }
    let field = |off: u32| l.checked_add(off);
    let file = field(LOADED_FILE)
        .and_then(|at| rd32(read, at))
        .ok_or(GameFontWhy::NotLoaded)?;
    let progress = field(LOADED_PROGRESS)
        .and_then(|at| rd32(read, at))
        .ok_or(GameFontWhy::NotLoaded)?;
    if file == 0 || progress != 0 {
        return Err(GameFontWhy::NotLoaded);
    }
    let mut name = [0u8; ASCII_ANM_NAME.len()];
    if !field(LOADED_NAME).is_some_and(|at| read(at, &mut name)) || name != *ASCII_ANM_NAME {
        return Err(GameFontWhy::NameMismatch);
    }
    let sprites = field(LOADED_SPRITES)
        .and_then(|at| rd32(read, at))
        .filter(|&v| v != 0)
        .ok_or(GameFontWhy::SpriteUnreadable)?;
    let mut out = Probed {
        texture: 0,
        tex_w: 0,
        tex_h: 0,
        sprites: [None; GAME_GLYPHS],
    };
    for code in ov_range() {
        let Some(index) = char::from_u32(code).and_then(game_index) else {
            continue;
        };
        let at = (code - SPRITE_CHAR_BASE)
            .checked_mul(SPRITE_STRIDE)
            .and_then(|o| sprites.checked_add(o))
            .ok_or(GameFontWhy::SpriteUnreadable)?;
        let mut b = [0u8; SPRITE_STRIDE as usize];
        if !read(at, &mut b) {
            return Err(GameFontWhy::SpriteUnreadable);
        }
        let tex = u32_at(&b, SPRITE_TEXTURE)
            .filter(|&t| t != 0)
            .ok_or(GameFontWhy::SpriteBad)?;
        let px = |off: u32| f32_at(&b, off).and_then(pixel_of);
        let (Some(x0), Some(y0), Some(x1), Some(y1), Some(tw), Some(th)) = (
            px(SPRITE_X0),
            px(SPRITE_Y0),
            px(SPRITE_X1),
            px(SPRITE_Y1),
            px(SPRITE_TEX_W),
            px(SPRITE_TEX_H),
        ) else {
            return Err(GameFontWhy::SpriteBad);
        };
        if x1 <= x0 || y1 <= y0 || x1 > tw || y1 > th || tw == 0 || th == 0 {
            return Err(GameFontWhy::SpriteBad);
        }
        if out.texture == 0 {
            (out.texture, out.tex_w, out.tex_h) = (tex, tw, th);
        } else if (out.texture, out.tex_w, out.tex_h) != (tex, tw, th) {
            return Err(GameFontWhy::TextureDiffers);
        }
        let q = |off: u32| {
            f32_at(&b, off)
                .filter(|f| f.is_finite() && (0.0..=65536.0).contains(f))
                .map_or(0, |f| f.round() as u32)
        };
        out.sprites[index] = Some(SpriteInfo {
            rect: Rect {
                x: x0,
                y: y0,
                w: x1 - x0,
                h: y1 - y0,
            },
            quad_w: q(SPRITE_W),
            quad_h: q(SPRITE_H),
        });
    }
    Ok(out)
}

/// 文字を描いた後に頂点のストリーム0へ戻すゲームの頂点バッファ。戻さなくてよければ`None`。ゲームのメモリは読むだけ。
/// DrawPrimitiveUPはストリーム0をNULLにする。ゲームは頂点形式のキャッシュ`[AnmManager+0x12886]`が2なら前に設定したままだと思ってSetStreamSourceを飛ばして描く（`0x0043B4BB`）。
/// そのためキャッシュが2のときだけゲームの頂点バッファ`[AnmManager+0x12890]`を返す。2でなければゲームが描く前に自分で設定する。
/// AnmManagerがまだない・読めない・頂点バッファが0のときも`None`。
/// GetStreamSourceで読まない理由は`overlay_win`の先頭にある。
pub fn stream0_to_restore(read: ReadMem, anm_manager_ptr: u32) -> Option<u32> {
    let m = rd32(read, anm_manager_ptr).filter(|&m| m != 0)?;
    // キャッシュ（1バイト）から頂点バッファ（4バイト）までを1回で読む。
    let mut b = [0u8; (ANM_QUAD_VB + 4 - ANM_VTX_FORMAT) as usize];
    if !read(m.checked_add(ANM_VTX_FORMAT)?, &mut b) || b[0] != ANM_VTX_FORMAT_QUAD_VB {
        return None;
    }
    u32_at(&b, ANM_QUAD_VB - ANM_VTX_FORMAT).filter(|&vb| vb != 0)
}

fn ov_range() -> core::ops::RangeInclusive<u32> {
    ov::GAME_FIRST..=ov::GAME_LAST
}

// ---- 文の更新スレッド ----

/// fpsの計算に使うサンプルの数。250 msごとに1つ取るので約1秒分。
const FPS_SPAN: usize = 5;

/// 画面の右下に出す行を作る。更新スレッドが250 msごとに呼ぶ。fpsは約1秒前からの描画の回数で出す。
#[derive(Debug, Clone, Default)]
pub struct Updater {
    /// QPCの時刻と描画の入口を通った回数。
    samples: std::collections::VecDeque<(u64, u32)>,
}

impl Updater {
    /// `now`はQPC、`draws`は描画の入口を通った回数（`draw::draw_calls`）、`qpf`はQPCの周波数。
    pub fn step(&mut self, now: u64, draws: u32, qpf: u64) -> String {
        self.samples.push_back((now, draws));
        while self.samples.len() > FPS_SPAN {
            self.samples.pop_front();
        }
        let fps_centi = match (self.samples.front(), self.samples.back()) {
            (Some(&(t0, d0)), Some(&(t1, d1))) if self.samples.len() > 1 => {
                ov::fps_centi(d1.wrapping_sub(d0), t1.saturating_sub(t0), qpf)
            }
            _ => None,
        };
        ov::status_line(&Status { fps_centi })
    }
}

// ---- 設置と集計（`session::run`から）----

/// 文字の描画のうちWin32とD3D8を使う部分。本物は`overlay_win::RealOverlayHost`。
pub trait OverlayHost {
    /// DLLのフォルダの`HiganRTool.ini`を読む。ファイルは動かさない。なければ`Ok(None)`。
    fn read_ini(&mut self) -> Result<Option<String>, String>;
    /// GDIで文字の表を描き、ゲームのスレッドが読むバッファに置く。1回だけ呼ぶ。戻り値: 文字の枠の大きさなどの説明（本ログ用）
    fn build_atlas(&mut self) -> Result<String, String>;
    /// デバイスとpresent parametersのアドレスを検証して保存し、文の更新スレッドを作る。描画はまだ始めない。
    fn arm(&mut self) -> Result<(), String>;
    /// 描画を始める（`OVERLAY_ON`を1にする）。
    fn on(&mut self);
    /// 右下のfpsの行を出さないようにする。`[overlay] enable = 1`がなく、ゲーム内のメニューのためだけに描画を始めるときに使う。`arm`の前に呼ぶ。
    fn set_quiet(&mut self, _on: bool) {}
    /// ゲームの文字のコピーがどうなったかの説明（本ログ用）。ゲームの文字を使わない実装は空。
    fn game_font_report(&self) -> String {
        String::new()
    }
    /// 簡潔なログにも残す文字の行（絵の指紋・パッチによる不使用・代わりの字体）。改行で区切る。なければ空。
    fn game_font_notes(&self) -> String {
        String::new()
    }
    fn counters(&self) -> OverlayCounters;
    fn timings(&self) -> TimingSnapshot;
    /// QPCの周波数。
    fn qpf(&self) -> u64;
}

/// 文字の描画を有効にする（`session::run`が描画のdetourの後に1回呼ぶ）。
/// iniの`[overlay]`に`enable = 1`があるかゲーム内のメニューを使う設定で、描画のdetourを書き込み済みで、文字の表とアドレスが用意できたときだけ開いてtrueを返す。ログは「文字の描画: 」で始まる行。
pub fn install(host: &mut dyn OverlayHost, draw_written: bool, out: &mut dyn Write) -> bool {
    let text = match host.read_ini() {
        Ok(Some(t)) => t,
        Ok(None) => {
            let _ = writeln!(out, "文字の描画: HiganRTool.ini が無い（描かない）。");
            return false;
        }
        Err(why) => {
            let _ = writeln!(
                out,
                "文字の描画: HiganRTool.ini 読み込み不能（{why}）。描きません。"
            );
            return false;
        }
    };
    let quiet = match higanr_core::ini::parse(&text)
        .map_err(|e| e.to_string())
        .and_then(|ini| Ok((ov::enabled_in_ini(&ini)?, ov::game_ui_in_ini(&ini))))
    {
        Ok((true, _)) => false,
        // ゲーム内のメニュー（`code_side = game`）は文字が出ないと使えないので`[overlay] enable`がなくても開く。右下の行は出さない。
        Ok((false, true)) => true,
        Ok((false, false)) => {
            let _ = writeln!(
                detail_out(out),
                "文字の描画: ini の [{}] に enable = 1 がありません（描きません）",
                ov::SECTION
            );
            return false;
        }
        Err(e) => {
            let _ = writeln!(
                out,
                "文字の描画: ini の [{}] 読み込み不能（{e}）。描きません。",
                ov::SECTION
            );
            return false;
        }
    };
    if !draw_written {
        let _ = writeln!(
            out,
            "文字の描画: 描画のフック地点の detour が書けていないので描きません。"
        );
        return false;
    }
    if quiet {
        host.set_quiet(true);
        let _ = writeln!(
            detail_out(out),
            "文字の描画: [{}] に enable = 1 がありませんが、ゲーム内のメニュー（code_side = game）のために開きます（右下の行は出しません）",
            ov::SECTION
        );
    }
    match host.build_atlas() {
        Ok(desc) => {
            let _ = writeln!(
                detail_out(out),
                "文字の描画: 文字の表を作成しました（{desc}）"
            );
        }
        Err(why) => {
            let _ = writeln!(out, "文字の描画: 文字の表の作成不能（{why}）。描きません。");
            return false;
        }
    }
    if let Err(why) = host.arm() {
        let _ = writeln!(out, "文字の描画: 用意不可（{why}）。描きません。");
        return false;
    }
    host.on();
    let _ = writeln!(
        detail_out(out),
        "文字の描画: 有効にしました（描画の入口で、画面の右下に 1 行。状態は描くたびに読んで戻します）"
    );
    true
}

pub fn finish(host: &mut dyn OverlayHost, out: &mut dyn Write) {
    finish_stats(host, out);
    // 利用者の報告から原因を追えるように簡潔なログにも残す。
    for line in host.game_font_notes().lines() {
        let _ = writeln!(out, "文字の描画: {line}");
    }
}

fn finish_stats(host: &mut dyn OverlayHost, out: &mut dyn Write) {
    let c = host.counters();
    let qpf = host.qpf().max(1);
    let us = |t: u32| t as f64 * 1_000_000.0 / qpf as f64;
    // 描画の失敗・パニック・止まった理由があるときだけ簡潔なログにも残す。
    let abnormal = c.draw_failed > 0
        || c.set_failed > 0
        || c.panics > 0
        || !matches!(Fail::from_code(c.fail), Some(Fail::None));
    let out: &mut dyn Write = if abnormal { out } else { &mut detail_out(out) };
    let _ = writeln!(
        out,
        "==== 文字の描画 ====\n文字の描画: 描いた {} フレーム / デバイスが失われていて描かなかった {} / デバイスが 0 で描かなかった {} / 文が書きかけで描かなかった {} / DrawPrimitiveUP の失敗 {} / Set* の失敗 {} / パニック {}",
        c.drawn, c.lost, c.no_device, c.torn, c.draw_failed, c.set_failed, c.panics
    );
    let _ = writeln!(
        out,
        "文字の描画: 最初の 1 回（テクスチャを作ってコピーする）{:.1} µs",
        us(c.setup_ticks)
    );
    let gf = host.game_font_report();
    if !gf.is_empty() {
        let _ = writeln!(out, "文字の描画: ゲームの文字: {gf}");
    }
    match Fail::from_code(c.fail) {
        Some(Fail::None) => {}
        Some(f) => {
            let _ = writeln!(
                out,
                "文字の描画: 止めました（{}。HRESULT 0x{:08X}）。",
                f.text(),
                c.fail_hr
            );
        }
        None => {
            let _ = writeln!(
                out,
                "文字の描画: 止めました（知らない理由の番号 {}）。",
                c.fail
            );
        }
    }
    let t = host.timings();
    match Dist::of(t.recent) {
        Some(d) => {
            let _ = writeln!(
                out,
                "文字の描画: 1 フレームの上乗せ（描画の入口の中。最初の 1 回を除く。最後の {} 件、QPC）{}。全 {} 件の最大 {:.1} µs",
                d.n,
                d.text(qpf),
                t.total,
                us(t.max)
            );
        }
        None => {
            let _ = writeln!(out, "文字の描画: 1 フレームの上乗せ: 描いた件が 0 件");
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn read_string(b: &TextBox) -> Option<String> {
        let mut units = [0u16; TEXT_UNITS];
        let n = b.read(&mut units)?;
        let mut utf8 = [0u8; ov::MAX_TEXT_UTF8];
        let m = ov::utf16_to_utf8(&units[..n], &mut utf8);
        Some(String::from_utf8(utf8[..m].to_vec()).unwrap())
    }

    #[test]
    fn title_mark_shows_only_on_the_title_screen_without_a_board() {
        assert!(title_mark_visible(SCENE_MENU, Some(SCREEN_TITLE), false));
        // メニューのほかの画面（Matchの画面6）。
        assert!(!title_mark_visible(SCENE_MENU, Some(6), false));
        // 場面2（試合・リプレイ・タイトルのデモ）ではMainMenuの画面番号が1のまま残っていても出さない。
        assert!(!title_mark_visible(2, Some(SCREEN_TITLE), false));
        assert!(!title_mark_visible(SCENE_MENU, Some(SCREEN_TITLE), true));
        assert!(!title_mark_visible(SCENE_MENU, None, false));
    }

    #[test]
    fn text_box_round_trip_and_truncation() {
        let b = TextBox::new();
        let mut buf = [0u16; TEXT_UNITS];
        assert_eq!(b.read(&mut buf), Some(0), "まだ書いていないバッファは空");
        b.publish("HiganRTool 60.00fps");
        assert_eq!(read_string(&b).as_deref(), Some("HiganRTool 60.00fps"));
        b.publish("second");
        assert_eq!(read_string(&b).as_deref(), Some("second"));
        let mixed = "接続コード\n接続しました。あなたは 1P です。\n遅延 2 😀";
        b.publish(mixed);
        let n = b.read(&mut buf).unwrap();
        assert_eq!(n, mixed.encode_utf16().count());
        assert_eq!(read_string(&b).as_deref(), Some(mixed));
        let ja = "あ".repeat(MAX_TEXT);
        assert!(ja.len() > 63 * 5, "この文は旧いバッファに入らない大きさ");
        b.publish(&ja);
        assert_eq!(b.read(&mut buf), Some(MAX_TEXT));
        assert_eq!(read_string(&b).as_deref(), Some(ja.as_str()));
        // 上限を越える分は落とす。最後が基本面の外の文字（2単位）にまたがるときはその文字ごと落とす。
        b.publish(&format!("{ja}あ"));
        assert_eq!(b.read(&mut buf), Some(MAX_TEXT));
        let tail = format!("{}😀", "x".repeat(MAX_TEXT - 1));
        b.publish(&tail);
        assert_eq!(b.read(&mut buf), Some(MAX_TEXT - 1));
        assert_eq!(read_string(&b), Some("x".repeat(MAX_TEXT - 1)));
        b.publish("ab");
        assert_eq!(read_string(&b).as_deref(), Some("ab"));
    }

    #[test]
    fn text_box_rejects_torn_reads() {
        let b = TextBox::new();
        b.publish("abc");
        let g = b.generation.load(Ordering::SeqCst);
        let slot = &b.slots[(g & 1) as usize];
        let s = slot.seq.load(Ordering::SeqCst);
        slot.seq.store(s + 1, Ordering::SeqCst);
        let mut buf = [0u16; TEXT_UNITS];
        assert_eq!(b.read(&mut buf), None, "書いている途中を読んだ");
        slot.seq.store(s, Ordering::SeqCst);
        assert_eq!(b.read(&mut buf), Some(3));
        let got = b.read_with(
            &mut buf,
            || {},
            || {
                b.publish("xyz1");
                b.publish("xyz2");
            },
        );
        assert_eq!(
            got, None,
            "読んでいる間に書き換わったバッファを読めたことにした"
        );
        assert_eq!(read_string(&b).as_deref(), Some("xyz2"));
        let g = b.generation.load(Ordering::SeqCst);
        let len = &b.slots[(g & 1) as usize].len;
        len.store(MAX_TEXT as u32 + 1, Ordering::SeqCst);
        assert_eq!(b.read(&mut buf), None);
        len.store(MAX_TEXT as u32, Ordering::SeqCst);
        assert_eq!(b.read(&mut buf), Some(MAX_TEXT));
    }

    #[test]
    fn text_box_never_returns_a_mix_of_two_texts() {
        let b = TextBox::new();
        let (a, c) = ("あ".repeat(MAX_TEXT), "い".repeat(MAX_TEXT));
        b.publish(&a);
        let mut buf = [0u16; TEXT_UNITS];
        let got = b.read_with(
            &mut buf,
            || {
                b.publish(&c);
                b.publish(&c);
            },
            || {},
        );
        assert_eq!(buf[0], 0x3042);
        assert_eq!(
            buf[TEXT_UNITS - 1],
            0x3044,
            "検査が半々の中身を作れていない"
        );
        assert_eq!(got, None, "2 つの文が混ざった中身を読めたことにした");
        assert_eq!(b.read(&mut buf), Some(MAX_TEXT));
        assert!(buf.iter().all(|&u| u == 0x3044));
    }

    #[test]
    fn game_font_gate_skips_tries_and_gives_up() {
        assert_eq!(gf_gate(0, 0), GfGate::Try);
        assert_eq!(gf_gate(1, 0), GfGate::Skip);
        assert_eq!(gf_gate(29, 0), GfGate::Skip);
        assert_eq!(gf_gate(30, 1), GfGate::Try);
        assert_eq!(gf_gate(60, GF_MAX_ATTEMPTS - 1), GfGate::Try, "最後の 1 回");
        assert_eq!(gf_gate(90, GF_MAX_ATTEMPTS), GfGate::GiveUp);
        assert_eq!(gf_gate(90, GF_MAX_ATTEMPTS + 7), GfGate::GiveUp);
        // 間隔でないフレームは上限を越えていても何もしない。
        assert_eq!(gf_gate(91, GF_MAX_ATTEMPTS), GfGate::Skip);
        assert!(!gf_lock_gives_up(GF_LOCK_FAIL_LIMIT - 1));
        assert!(gf_lock_gives_up(GF_LOCK_FAIL_LIMIT));
    }

    #[test]
    fn swap_retry_is_spaced_and_bounded() {
        assert!(swap_should_try(0, 0), "最初の 1 回はすぐ");
        assert!(swap_should_try(0, 12345));
        assert!(!swap_should_try(1, 0), "失敗の直後は待つ");
        assert!(!swap_should_try(1, SWAP_RETRY_EVERY - 1));
        assert!(swap_should_try(1, SWAP_RETRY_EVERY));
        assert!(swap_should_try(SWAP_MAX_TRIES - 1, SWAP_RETRY_EVERY));
        assert!(
            !swap_should_try(SWAP_MAX_TRIES, u32::MAX),
            "上限の回数を越えて試す"
        );
    }

    #[test]
    fn gave_up_reason_is_a_refusal() {
        assert_eq!(GameFontWhy::from_code(26), Some(GameFontWhy::GaveUp));
        assert!(GameFontWhy::GaveUp as u32 >= GameFontWhy::LevelDescFailed as u32);
        assert!(GameFontWhy::GaveUp.text().contains("上限"));
    }

    #[test]
    fn timings_keep_recent_and_overall_max() {
        let t = Timings::new();
        t.record(500);
        for i in 0..(TIMING_LEN as u32 + 10) {
            t.record(i % 7);
        }
        let s = t.snapshot();
        assert_eq!(s.total, TIMING_LEN as u32 + 11);
        assert_eq!(s.max, 500);
        assert_eq!(s.recent.len(), TIMING_LEN);
        assert!(
            s.recent.iter().all(|&v| v < 7),
            "リングバッファの外の古い 500 が残っている"
        );
    }

    #[test]
    fn updater_makes_the_line() {
        let mut u = Updater::default();
        let qpf = 10_000_000;
        assert_eq!(u.step(0, 0, qpf), "HiganRTool");
        let mut line = String::new();
        for i in 1..=8u64 {
            line = u.step(i * 2_500_000, (i * 15) as u32, qpf);
        }
        assert_eq!(line, "HiganRTool 60.00fps");
        assert_eq!(u.samples.len(), FPS_SPAN);
    }

    #[derive(Default)]
    pub(crate) struct FakeOverlay {
        pub ini: Option<String>,
        pub atlas_fail: bool,
        pub arm_fail: bool,
        pub events: Vec<&'static str>,
        pub counters: OverlayCounters,
        pub recent: Vec<i64>,
        pub report: String,
        pub notes: String,
    }

    impl OverlayHost for FakeOverlay {
        fn read_ini(&mut self) -> Result<Option<String>, String> {
            self.events.push("ini");
            Ok(self.ini.clone())
        }
        fn set_quiet(&mut self, on: bool) {
            assert!(on, "旗が立っていないときは呼ばない");
            self.events.push("quiet");
        }
        fn game_font_report(&self) -> String {
            self.report.clone()
        }
        fn game_font_notes(&self) -> String {
            self.notes.clone()
        }
        fn build_atlas(&mut self) -> Result<String, String> {
            self.events.push("atlas");
            if self.atlas_fail {
                return Err("合成の失敗".to_string());
            }
            Ok("合成".to_string())
        }
        fn arm(&mut self) -> Result<(), String> {
            self.events.push("arm");
            if self.arm_fail {
                return Err("合成の失敗".to_string());
            }
            Ok(())
        }
        fn on(&mut self) {
            self.events.push("on");
        }
        fn counters(&self) -> OverlayCounters {
            self.counters
        }
        fn timings(&self) -> TimingSnapshot {
            TimingSnapshot {
                total: self.recent.len() as u32,
                max: self.recent.iter().copied().max().unwrap_or(0) as u32,
                recent: self.recent.clone(),
            }
        }
        fn qpf(&self) -> u64 {
            10_000_000
        }
    }

    fn run(f: &mut FakeOverlay, draw_written: bool) -> (bool, String) {
        let mut out = Vec::new();
        let r = install(f, draw_written, &mut out);
        (r, String::from_utf8(out).unwrap())
    }

    #[test]
    fn the_game_menu_opens_the_overlay_quietly_without_an_overlay_section() {
        let mk = |ini: &str| FakeOverlay {
            ini: Some(ini.to_string()),
            ..Default::default()
        };
        let game = "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = game\n";
        let mut f = mk(game);
        let (r, log) = run(&mut f, true);
        assert!(r, "{log}");
        assert_eq!(f.events, vec!["ini", "quiet", "atlas", "arm", "on"]);
        assert!(log.contains("ゲーム内のメニュー"), "{log}");
        let mut f = mk(&format!("{game}[overlay]\nenable = 1\n"));
        let (r, _) = run(&mut f, true);
        assert!(r);
        assert_eq!(f.events, vec!["ini", "atlas", "arm", "on"]);
        for ini in [
            "[netplay]\nenable = 1\nbind = 127.0.0.1:0\ncode_side = offer\n",
            "[netplay]\nenable = 0\ncode_side = game\n",
            "[netplay]\ncode_side = game\n",
            "[pacing]\nenable = 1\n",
        ] {
            let mut f = mk(ini);
            let (r, log) = run(&mut f, true);
            assert!(!r, "{ini:?}: {log}");
            assert_eq!(f.events, vec!["ini"], "{ini:?}");
        }
        let mut f = mk(game);
        let (r, _) = run(&mut f, false);
        assert!(!r);
        assert!(!f.events.contains(&"atlas"));
    }

    #[test]
    fn finish_writes_the_game_font_report_only_when_there_is_one() {
        let mut f = FakeOverlay {
            report: "写した（テスト）".to_string(),
            recent: vec![10, 20],
            ..Default::default()
        };
        let mut out = Vec::new();
        finish(&mut f, &mut out);
        let log = String::from_utf8(out).unwrap();
        assert!(
            log.contains("文字の描画: ゲームの文字: 写した（テスト）"),
            "{log}"
        );
        f.report.clear();
        let mut out = Vec::new();
        finish(&mut f, &mut out);
        assert!(!String::from_utf8(out).unwrap().contains("ゲームの文字:"));
    }

    #[test]
    fn finish_writes_the_game_font_notes_even_in_brief_mode() {
        let mut f = FakeOverlay {
            notes: "ゲームの文字の指紋: 0x1（テスト）\nゲームの文字: 不使用".to_string(),
            ..Default::default()
        };
        for detail in [false, true] {
            let mut out = Vec::new();
            crate::log_mode::with_detail(detail, || finish(&mut f, &mut out));
            let log = String::from_utf8(out).unwrap();
            assert!(
                log.contains("文字の描画: ゲームの文字の指紋: 0x1（テスト）\n")
                    && log.contains("文字の描画: ゲームの文字: 不使用\n"),
                "詳細 {detail}: {log}"
            );
        }
        f.notes.clear();
        let mut out = Vec::new();
        crate::log_mode::with_detail(false, || finish(&mut f, &mut out));
        assert!(!String::from_utf8(out).unwrap().contains("ゲームの文字"));
    }

    // ---- ゲームの文字を読む前のチェック（偽のメモリ）----

    struct Mem {
        regions: Vec<(u32, Vec<u8>)>,
        reads: Vec<(u32, usize)>,
    }

    impl Mem {
        fn read(&mut self, addr: u32, buf: &mut [u8]) -> bool {
            self.reads.push((addr, buf.len()));
            for (base, bytes) in &self.regions {
                if addr >= *base && (addr - base) as usize + buf.len() <= bytes.len() {
                    let at = (addr - base) as usize;
                    buf.copy_from_slice(&bytes[at..at + buf.len()]);
                    return true;
                }
            }
            false
        }
        fn put(&mut self, addr: u32, bytes: &[u8]) {
            for (base, data) in &mut self.regions {
                if addr >= *base && (addr - *base) as usize + bytes.len() <= data.len() {
                    let at = (addr - *base) as usize;
                    data[at..at + bytes.len()].copy_from_slice(bytes);
                    return;
                }
            }
            panic!("区画の外 {addr:#X}");
        }
    }

    const P_LOADED: u32 = 0x1000;
    const P_MGR: u32 = 0x1004;
    const L: u32 = 0x2000;
    const SPRITES: u32 = 0x3000;
    const TEX: u32 = 0xAAAA_0000;
    const ADDRS: GameAddrs = GameAddrs {
        loaded_ptr: P_LOADED,
        anm_manager_ptr: P_MGR,
    };

    fn sprite_at(c: u32) -> u32 {
        SPRITES + (c - 0x20) * 0x44
    }

    fn put_sprite(
        m: &mut Mem,
        c: u32,
        tex: u32,
        r: [f32; 4],
        tex_wh: (f32, f32),
        quad_wh: (f32, f32),
    ) {
        let mut b = [0u8; 0x44];
        b[4..8].copy_from_slice(&tex.to_le_bytes());
        for (i, v) in [r[0], r[1], r[2], r[3], tex_wh.1, tex_wh.0]
            .iter()
            .enumerate()
        {
            b[8 + i * 4..12 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        b[0x30..0x34].copy_from_slice(&quad_wh.1.to_le_bytes());
        b[0x34..0x38].copy_from_slice(&quad_wh.0.to_le_bytes());
        m.put(sprite_at(c), &b);
    }

    /// ascii.anmを読み込み終えた偽のメモリ。k番目の文字の絵は7 × 9画素で位置は（`(k % 16) × 8`, `(k / 16) × 10`）。テクスチャは128 × 128。
    fn loaded_world() -> Mem {
        let mut m = Mem {
            regions: vec![
                (P_LOADED, vec![0; 8]),
                (L, vec![0; 0x40]),
                (SPRITES, vec![0; 0x60 * 0x44]),
            ],
            reads: Vec::new(),
        };
        m.put(P_LOADED, &L.to_le_bytes());
        m.put(P_MGR, &(L - 0x144).to_le_bytes());
        m.put(L + 4, &0x1234u32.to_le_bytes());
        m.put(L + 0x0C, &SPRITES.to_le_bytes());
        m.put(L + 0x20, b"ascii.anm\0");
        for c in 0x21u32..=0x7E {
            let k = (c - 0x21) as f32;
            let (x0, y0) = ((k % 16.0) * 8.0, (k / 16.0).floor() * 10.0);
            put_sprite(
                &mut m,
                c,
                TEX,
                [x0, y0, x0 + 7.0, y0 + 9.0],
                (128.0, 128.0),
                (7.0, 9.0),
            );
        }
        m
    }

    fn probe(m: &mut Mem) -> Result<Probed, GameFontWhy> {
        probe_game_font(&mut |a, b| m.read(a, b), ADDRS)
    }

    #[test]
    fn probe_reads_the_loaded_sprites() {
        let mut m = loaded_world();
        let p = probe(&mut m).expect("読み込み済み");
        assert_eq!((p.texture, p.tex_w, p.tex_h), (TEX, 128, 128));
        assert_eq!(p.sprites.iter().flatten().count(), 93);
        let a = p.sprites[ov::game_index('A').unwrap()].unwrap();
        let k = 'A' as u32 - 0x21;
        assert_eq!(
            a,
            SpriteInfo {
                rect: Rect {
                    x: (k % 16) * 8,
                    y: (k / 16) * 10,
                    w: 7,
                    h: 9
                },
                quad_w: 7,
                quad_h: 9
            }
        );
        assert!(p.sprites[0x60 - 0x21].is_none(), "` の枠は欠番");
        let bt = sprite_at(0x60);
        assert!(
            m.reads
                .iter()
                .all(|&(a, n)| !(a < bt + 0x44 && a + n as u32 > bt)),
            "` のスプライトを読んだ"
        );
        assert_eq!(m.reads.iter().filter(|r| r.1 == 0x44).count(), 93);
        assert!(m.reads.iter().all(|&(a, n)| {
            [(P_LOADED, 8), (L, 0x40), (SPRITES, 0x60 * 0x44)]
                .iter()
                .any(|&(base, len)| a >= base && a + n as u32 <= base + len)
        }));
        put_sprite(
            &mut m,
            'A' as u32,
            TEX,
            [0.0, 0.0, 7.0, 9.0],
            (128.0, 128.0),
            (9.6, 13.4),
        );
        let a = probe(&mut m).unwrap().sprites[ov::game_index('A').unwrap()].unwrap();
        assert_eq!((a.quad_w, a.quad_h), (10, 13), "四捨五入");
        put_sprite(
            &mut m,
            'A' as u32,
            TEX,
            [0.0, 0.0, 7.0, 9.0],
            (128.0, 128.0),
            (f32::NAN, -3.0),
        );
        let a = probe(&mut m).unwrap().sprites[ov::game_index('A').unwrap()].unwrap();
        assert_eq!((a.quad_w, a.quad_h), (0, 0));
    }

    #[test]
    fn probe_refuses_each_unready_state() {
        let a_at = |off: u32| sprite_at('M' as u32) + off;
        type Edit = Box<dyn Fn(&mut Mem)>;
        let cases: Vec<(&str, Edit, GameFontWhy)> = vec![
            (
                "L が 0",
                Box::new(|m| m.put(P_LOADED, &0u32.to_le_bytes())),
                GameFontWhy::NoLoadedPtr,
            ),
            (
                "置き場が読めない",
                Box::new(|m| m.regions.retain(|r| r.0 != P_LOADED)),
                GameFontWhy::NoLoadedPtr,
            ),
            (
                "M が 0",
                Box::new(|m| m.put(P_MGR, &0u32.to_le_bytes())),
                GameFontWhy::NoAnmManager,
            ),
            (
                "M が窓 1 の式と違う",
                Box::new(|m| m.put(P_MGR, &(L - 0x148).to_le_bytes())),
                GameFontWhy::PtrMismatch,
            ),
            (
                "M が窓 0 の式（L − 0x24）",
                Box::new(|m| m.put(P_MGR, &(L - 0x24).to_le_bytes())),
                GameFontWhy::PtrMismatch,
            ),
            (
                "ファイル 0",
                Box::new(|m| m.put(L + 4, &0u32.to_le_bytes())),
                GameFontWhy::NotLoaded,
            ),
            (
                "進み 1",
                Box::new(|m| m.put(L + 0x18, &1u32.to_le_bytes())),
                GameFontWhy::NotLoaded,
            ),
            (
                "名前",
                Box::new(|m| m.put(L + 0x20, b"ascii.ang\0")),
                GameFontWhy::NameMismatch,
            ),
            (
                "名前の終わりの 0 が無い",
                Box::new(|m| m.put(L + 0x20, b"ascii.anmx")),
                GameFontWhy::NameMismatch,
            ),
            (
                "スプライトの配列 0",
                Box::new(|m| m.put(L + 0x0C, &0u32.to_le_bytes())),
                GameFontWhy::SpriteUnreadable,
            ),
            (
                "スプライトの配列が範囲の外",
                Box::new(|m| m.put(L + 0x0C, &0x9000u32.to_le_bytes())),
                GameFontWhy::SpriteUnreadable,
            ),
            (
                "テクスチャ 0",
                Box::new(move |m| m.put(a_at(4), &0u32.to_le_bytes())),
                GameFontWhy::SpriteBad,
            ),
            (
                "x0 が整数でない",
                Box::new(move |m| m.put(a_at(8), &0.5f32.to_le_bytes())),
                GameFontWhy::SpriteBad,
            ),
            (
                "x1 が NaN",
                Box::new(move |m| m.put(a_at(0x10), &f32::NAN.to_le_bytes())),
                GameFontWhy::SpriteBad,
            ),
            (
                "y1 が負",
                Box::new(move |m| m.put(a_at(0x14), &(-1.0f32).to_le_bytes())),
                GameFontWhy::SpriteBad,
            ),
            (
                "矩形が空",
                Box::new(move |m| m.put(a_at(0x10), &0.0f32.to_le_bytes())),
                GameFontWhy::SpriteBad,
            ),
            (
                "矩形がテクスチャの外",
                Box::new(move |m| m.put(a_at(0x14), &129.0f32.to_le_bytes())),
                GameFontWhy::SpriteBad,
            ),
            (
                "テクスチャの幅 0",
                Box::new(move |m| m.put(a_at(0x1C), &0.0f32.to_le_bytes())),
                GameFontWhy::SpriteBad,
            ),
            (
                "別のテクスチャ",
                Box::new(move |m| m.put(a_at(4), &0xBBBB_0000u32.to_le_bytes())),
                GameFontWhy::TextureDiffers,
            ),
            (
                "別のテクスチャの大きさ",
                Box::new(move |m| m.put(a_at(0x18), &256.0f32.to_le_bytes())),
                GameFontWhy::TextureDiffers,
            ),
        ];
        for (label, edit, want) in cases {
            let mut m = loaded_world();
            edit(&mut m);
            assert_eq!(probe(&mut m).err(), Some(want), "{label}");
        }
        let mut m = loaded_world();
        m.regions
            .iter_mut()
            .find(|r| r.0 == SPRITES)
            .unwrap()
            .1
            .truncate(0x5E * 0x44);
        assert_eq!(probe(&mut m).err(), Some(GameFontWhy::SpriteUnreadable));
        assert!(probe(&mut loaded_world()).is_ok());
    }

    #[test]
    fn game_font_why_round_trips() {
        for code in 0..40u32 {
            if let Some(w) = GameFontWhy::from_code(code) {
                assert_eq!(w as u32, code);
                assert!(!w.text().is_empty());
            }
        }
        assert_eq!(GameFontWhy::from_code(0), Some(GameFontWhy::None));
        assert_eq!(GameFontWhy::from_code(27), Some(GameFontWhy::Differs));
        assert!(GameFontWhy::Differs as u32 >= GameFontWhy::LevelDescFailed as u32);
        assert_eq!(GameFontWhy::from_code(30), Some(GameFontWhy::ApplyFailed));
        assert_eq!(GameFontWhy::from_code(11), None);
        assert!(
            GameFontWhy::NoOwnTexture as u32 <= 10 && GameFontWhy::LevelDescFailed as u32 >= 20
        );
    }

    #[test]
    fn install_opens_only_when_everything_is_ready() {
        let on = "[overlay]\nenable = 1\n".to_string();
        let cases: [(&str, FakeOverlay, bool, bool, &[&str]); 7] = [
            ("ini が無い", FakeOverlay::default(), true, false, &["ini"]),
            (
                "enable = 0",
                FakeOverlay {
                    ini: Some("[overlay]\nenable = 0\n".into()),
                    ..Default::default()
                },
                true,
                false,
                &["ini"],
            ),
            (
                "読めない値",
                FakeOverlay {
                    ini: Some("[overlay]\nenable = 2\n".into()),
                    ..Default::default()
                },
                true,
                false,
                &["ini"],
            ),
            (
                "detour が無い",
                FakeOverlay {
                    ini: Some(on.clone()),
                    ..Default::default()
                },
                false,
                false,
                &["ini"],
            ),
            (
                "文字の表が作れない",
                FakeOverlay {
                    ini: Some(on.clone()),
                    atlas_fail: true,
                    ..Default::default()
                },
                true,
                false,
                &["ini", "atlas"],
            ),
            (
                "置けない",
                FakeOverlay {
                    ini: Some(on.clone()),
                    arm_fail: true,
                    ..Default::default()
                },
                true,
                false,
                &["ini", "atlas", "arm"],
            ),
            (
                "そろった",
                FakeOverlay {
                    ini: Some(on.clone()),
                    ..Default::default()
                },
                true,
                true,
                &["ini", "atlas", "arm", "on"],
            ),
        ];
        for (label, mut f, draw, want, events) in cases {
            let (r, log) = run(&mut f, draw);
            assert_eq!(r, want, "{label}: {log}");
            assert_eq!(f.events, events, "{label}");
            assert!(log.starts_with("文字の描画: "), "{label}: {log}");
        }
    }

    // ---- 読み取りのスレッドの実行（`session::run`）への配線 ----

    type Events = std::rc::Rc<core::cell::RefCell<Vec<&'static str>>>;

    /// 呼ばれた順だけを外に残す偽の実装（`session::run`が中身を持つので中を後から覗けない）。
    struct SpyOverlay(Events);

    impl OverlayHost for SpyOverlay {
        fn read_ini(&mut self) -> Result<Option<String>, String> {
            self.0.borrow_mut().push("read_ini");
            Ok(Some("[overlay]\nenable = 1\n".to_string()))
        }
        fn build_atlas(&mut self) -> Result<String, String> {
            self.0.borrow_mut().push("atlas");
            Ok("合成".to_string())
        }
        fn arm(&mut self) -> Result<(), String> {
            self.0.borrow_mut().push("arm");
            Ok(())
        }
        fn on(&mut self) {
            self.0.borrow_mut().push("on");
        }
        fn counters(&self) -> OverlayCounters {
            self.0.borrow_mut().push("counters");
            OverlayCounters::default()
        }
        fn timings(&self) -> TimingSnapshot {
            TimingSnapshot {
                total: 0,
                max: 0,
                recent: Vec::new(),
            }
        }
        fn qpf(&self) -> u64 {
            10_000_000
        }
    }

    struct OverlayOnlyScript(Events);

    impl crate::session::ScriptHost for OverlayOnlyScript {
        fn read_script(&mut self) -> Result<Option<Vec<u8>>, String> {
            Ok(None)
        }
        fn move_script(&mut self) -> Result<String, String> {
            unreachable!()
        }
        fn prepare_shots(&mut self) -> Result<(), String> {
            unreachable!()
        }
        fn arm(&mut self, _s: higanr_core::script::Script, _f: u32, _l: u32) -> Result<(), String> {
            unreachable!()
        }
        fn shots_on(&mut self) {}
        fn start(&mut self) -> Result<(), String> {
            unreachable!()
        }
        fn overlay_host(&mut self) -> Option<Box<dyn OverlayHost>> {
            self.0.borrow_mut().push("overlay_host");
            Some(Box::new(SpyOverlay(std::rc::Rc::clone(&self.0))))
        }
    }

    #[test]
    fn session_opens_the_overlay_after_the_draw_detour_and_finishes_it() {
        use crate::hook::tests::FakeHook;
        use crate::observe::tests::FakeRecord;
        use crate::probe::tests::Fake;
        use crate::th09_addr::{FORBIDDEN, HOOK_SITE, IMAGE_BASE, SITES, WINDOW_ADDR};
        for (installs, draw_ok) in [(true, true), (true, false), (false, true)] {
            let events: Events = Default::default();
            let mut env = Fake::all_match();
            if !installs {
                env.ident = crate::probe::IdentOutcome::Unreadable("合成".to_string());
            }
            let def = SITES.iter().find(|d| d.name == HOOK_SITE).unwrap();
            let mut h = FakeHook::new(2);
            h.mem_base = def.addr;
            h.mem[..5].copy_from_slice(def.expected);
            if draw_ok {
                let d = SITES
                    .iter()
                    .find(|d| d.name == "draw_before_endscene")
                    .unwrap();
                h.mem2_base = d.addr;
                h.mem2[..d.expected.len()].copy_from_slice(d.expected);
            }
            let mut rec = FakeRecord::new(Vec::new(), 0);
            let mut script = OverlayOnlyScript(std::rc::Rc::clone(&events));
            let mut out = Vec::new();
            let end = crate::session::run(
                &mut env,
                &mut h,
                &mut rec,
                &mut script,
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
                2,
                &mut out,
            );
            let log = String::from_utf8(out).unwrap();
            let label = format!("installs={installs} draw_ok={draw_ok}");
            match (installs, draw_ok) {
                (true, true) => {
                    assert_eq!(end, crate::session::End::Installed, "{log}");
                    assert_eq!(
                        *events.borrow(),
                        vec!["overlay_host", "read_ini", "atlas", "arm", "on", "counters"],
                        "{label}"
                    );
                    let on_at = log
                        .find("文字の描画: 有効にしました")
                        .expect("有効にした行");
                    let summary_at = log.find("計測の集計").expect("計測の行");
                    let finish_at = log.find("==== 文字の描画").expect("集計の行");
                    assert!(on_at < summary_at && summary_at < finish_at, "{log}");
                }
                (true, false) => {
                    assert_eq!(
                        *events.borrow(),
                        vec!["overlay_host", "read_ini"],
                        "{label}"
                    );
                    assert!(log.contains("detour が書けていないので描きません"), "{log}");
                    assert!(!log.contains("==== 文字の描画"), "{log}");
                }
                _ => {
                    assert_eq!(end, crate::session::End::NotInstalled);
                    assert!(events.borrow().is_empty(), "{:?}", events.borrow());
                }
            }
        }
    }

    #[test]
    fn finish_writes_counts_reason_and_distribution() {
        let mut f = FakeOverlay {
            counters: OverlayCounters {
                drawn: 120,
                lost: 3,
                fail: Fail::DeviceChanged as u32,
                fail_hr: 0x8876_086C,
                setup_ticks: 12_345,
                ..Default::default()
            },
            recent: (1..=100).map(|i| i * 10).collect(),
            ..Default::default()
        };
        let mut out = Vec::new();
        finish(&mut f, &mut out);
        let log = String::from_utf8(out).unwrap();
        assert!(log.contains("描いた 120 フレーム"), "{log}");
        assert!(log.contains("失われていて描かなかった 3"), "{log}");
        assert!(log.contains("1234.5 µs"), "{log}");
        assert!(log.contains("デバイスが作り直された"), "{log}");
        assert!(log.contains("0x8876086C"), "{log}");
        assert!(log.contains("p50 50.0"), "{log}");
        assert!(log.contains("p99 99.0"), "{log}");
        assert!(log.contains("最大 100.0 µs"), "{log}");
        let mut empty = FakeOverlay::default();
        let mut out = Vec::new();
        finish(&mut empty, &mut out);
        assert!(String::from_utf8(out).unwrap().contains("描いた件が 0 件"));
    }

    #[test]
    fn stop_line_names_the_reason_the_call_and_the_hresult() {
        assert_eq!(
            stop_line(Fail::CreateTexture as u32, 0x8876_086C, 0),
            "文字の描画: 描画を止めました。以後は文字を描きません（CreateTexture が失敗した / HRESULT: 0x8876086C）"
        );
        let get = stop_line(
            Fail::GetState as u32,
            0x8876_0866,
            stop_detail(GET_RENDER_STATE, 28),
        );
        assert!(get.contains("状態を読む Get*"), "{get}");
        assert!(get.contains("呼び出し: GetRenderState(28)"), "{get}");
        assert!(get.contains("HRESULT: 0x88760866"), "{get}");
        let ss = stop_line(
            Fail::GetState as u32,
            0x8876_0866,
            stop_detail(GET_TEXTURE_STAGE_STATE, 1 << 8 | 4),
        );
        assert!(ss.contains("GetTextureStageState(段 1, 種類 4)"), "{ss}");
    }

    #[test]
    fn stop_line_handles_reasons_without_an_hresult_and_unknown_codes() {
        let p = stop_line(Fail::Panic as u32, 0, 0);
        assert!(p.contains("パニック") && p.contains("HRESULT: 無し"), "{p}");
        assert!(!p.contains("呼び出し:"), "{p}");
        let u = stop_line(99, 5, stop_detail(77, 0));
        assert!(
            u.contains("知らない理由の番号 99") && !u.contains("呼び出し:"),
            "{u}"
        );
        for (call, arg, want) in [
            (GET_VERTEX_SHADER, 0, "GetVertexShader"),
            (GET_VIEWPORT, 0, "GetViewport"),
        ] {
            let l = stop_line(Fail::GetState as u32, 1, stop_detail(call, arg));
            assert!(l.contains(&format!("呼び出し: {want}")), "{l}");
        }
    }

    const P_ANM: u32 = 0x1000;
    const ANM: u32 = 0x0010_0000;
    const VB: u32 = 0xBBBB_0000;

    /// AnmManagerのポインタとキャッシュから頂点バッファまでの範囲だけを持つ偽のメモリ。
    /// アドレス0からの範囲も持つ。ポインタが0なのに 0 + 0x12886 を読むと「キャッシュ2・頂点バッファあり」に見えるので0の確認が抜けたときに検査で分かる。
    fn anm_world(mgr: u32, flag: u8, vb: u32) -> Mem {
        let mut m = Mem {
            regions: vec![(P_ANM, vec![0; 4])],
            reads: Vec::new(),
        };
        m.put(P_ANM, &mgr.to_le_bytes());
        for base in [ANM, 0] {
            let mut b = vec![0u8; 0x10];
            b[0] = flag;
            b[0xA..0xE].copy_from_slice(&vb.to_le_bytes());
            m.regions.push((base + 0x12886, b));
        }
        m
    }

    fn stream0(m: &mut Mem, at: u32) -> Option<u32> {
        stream0_to_restore(&mut |a, b| m.read(a, b), at)
    }

    #[test]
    fn stream0_is_restored_only_when_the_game_skips_setstreamsource() {
        let mut m = anm_world(ANM, 2, VB);
        assert_eq!(stream0(&mut m, P_ANM), Some(VB));
        assert_eq!(
            m.reads,
            vec![(P_ANM, 4), (ANM + 0x12886, 14)],
            "読みは 2 回"
        );
        for flag in [0u8, 1, 3, 4, 0xFF] {
            assert_eq!(
                stream0(&mut anm_world(ANM, flag, VB), P_ANM),
                None,
                "覚え {flag}"
            );
        }
        assert_eq!(
            stream0(&mut anm_world(ANM, 2, 0), P_ANM),
            None,
            "バッファ 0"
        );
    }

    #[test]
    fn stream0_is_left_alone_without_an_anm_manager() {
        let mut m = anm_world(0, 2, VB);
        assert_eq!(stream0(&mut m, P_ANM), None);
        assert_eq!(m.reads, vec![(P_ANM, 4)], "0 のポインタの先を読んだ");
        assert_eq!(
            stream0(&mut anm_world(ANM, 2, VB), 0x10),
            None,
            "読めない置き場"
        );
        assert_eq!(
            stream0(&mut anm_world(u32::MAX - 4, 2, VB), P_ANM),
            None,
            "溢れるアドレス"
        );
    }
}
