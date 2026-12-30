//! リリカの2PカラーでStoryかExtraの9面に入ると花映塚が終了する不具合を直す（iniの`[bugs] lyrica_2p_color`。既定は直す）。
//!
//! 9面に入るとき、1Pがリリカならゲームは会話に出るメルランとルナサの立ち絵を読む。ファイル名はリリカの色で選ぶ（`0x0041A054`）。
//! 2Pカラーの`pl06b_fc_s.anm`は`th09.dat`に入っていない。読み込みに失敗したゲームは自分で終了する。
//! 直し方は2段階:
//! 1. 表の2Pカラーの欄を1Pカラーの`pl06_fc_s.anm`に向ける。これで終了しなくなる
//! 2. 読み込んだ直後に、2人の画素を対戦用の`pl14b.anm`・`pl15b.anm`の同じ表情の絵に替える（`higanr_core::sister_faces`）
//!
//! 2ができないときは通常の色のまま会話を続ける。
//! 書くのはDllMainの中（`on_attach`）。期待と違うバイトがあれば書かない。アドレスと期待バイト列は`th09_addr.rs`。
//! 2の入口はANMを読み込むたびに通るが、9面のファイル以外は元の関数を呼ぶだけ。走るのはゲームの読み込みのスレッドで、試合中は通らない。

#[cfg(not(target_arch = "x86"))]
compile_error!(
    "lyrica_color_win.rs は 32 ビット（i686）専用（ゲームの関数の呼び出し規約を前提にしている）"
);

use std::ffi::{CStr, OsStr};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::time::Instant;

use higanr_core::game_bugs;
use higanr_core::ini;
use higanr_core::patch;
use higanr_core::sister_faces::{
    self, HEADER_LEN, MAX_IMAGES, NEXT_AT, THTX_AT, THTX_LEN, THTX_SIZE_AT,
};
use windows_sys::Win32::Foundation::HMODULE;

use crate::hook_win::RealHook;
use crate::net_config::{INI_FILE, locate};
use crate::startup_patch::{self, CodeMem, Fail};
use crate::th09_addr::{
    ALLOC_SITES, ANM_READ_CALL_SITE, ANM_READ_SITES, ANM_RECORD_FILE, GAME_HEAP,
    LOAD_FILE_MARK_LEN, LYRICA_FACE_1P, LYRICA_FACE_2P_SLOT, LYRICA_FACE_SITE, P1_COLOR,
};
use crate::win::read_u32;

/// ゲームの関数の型。規約は`th09_addr::ANM_READ_SITES`と`ALLOC_SITES`の`free_wrap`の説明のとおり。
type ReadFn = unsafe extern "thiscall" fn(u32, u32, u32) -> u32;
type LoadFileFn = unsafe extern "fastcall" fn(*const i8, *mut u32, u32) -> u32;
type FreeFn = unsafe extern "thiscall" fn(u32, u32);

const FREE_SITE: usize = 1;
/// 2Pカラーの色の番号（`P1_COLOR`の値）。
const COLOR_2P: u32 = 1;

/// 本ログへの1行を頼む。`problem`（iniの誤りか書けなかったとき）なら簡潔なログにも残す。
fn log(problem: bool, line: &str) {
    crate::main_log::push_when(problem, format!("リリカの2Pカラー: {line}"));
}

/// 設定を読んで直す。DLLの初期化で1回だけ呼ぶ。失敗してもDLLの読み込みは止めない。
pub fn on_attach(module: HMODULE) {
    let dll = crate::win::module_path(module);
    let env_value = std::env::var_os(ini::PATH_ENV);
    let (on, note) = load_setting(env_value.as_deref(), dll.as_deref().and_then(Path::parent));
    if let Some(why) = note {
        log(true, &why);
    }
    if !on {
        log(false, "直さない設定（[bugs] lyrica_2p_color = 0）");
        return;
    }
    let r = catch_unwind(AssertUnwindSafe(|| install_at(&mut RealHook::new())));
    let (ok, line) = startup_patch::report(r, "ゲームのまま");
    log(!ok, &line);
    let entry: extern "thiscall" fn(u32, u32, u32) -> u32 = anm_read_entry;
    let r = catch_unwind(AssertUnwindSafe(|| {
        install_recolor(&mut RealHook::new(), entry as usize as u32)
    }));
    let (ok, line) = startup_patch::report(r, "メルランとルナサは通常の色");
    log(!ok, &line);
}

/// 直すかどうかと、設定を読めずに既定にしたときの理由を返す。iniがないだけなら理由は`None`。
fn load_setting(env_value: Option<&OsStr>, dll_dir: Option<&Path>) -> (bool, Option<String>) {
    let read = || -> Result<(bool, Option<String>), String> {
        let loc = locate(ini::PATH_ENV, env_value, dll_dir, INI_FILE)?;
        let Some(c) = crate::script_win::read_ini_cleaned(&loc, None)? else {
            return Ok((true, None));
        };
        let on = game_bugs::lyrica_from_ini(&ini::parse(&c.text).map_err(|e| e.to_string())?)?;
        let notes: Vec<String> = c
            .notes
            .iter()
            .filter(|n| n.section == game_bugs::SECTION)
            .map(|n| n.log_text())
            .collect();
        Ok((on, (!notes.is_empty()).then(|| notes.join(""))))
    };
    read().unwrap_or_else(|e| {
        (
            true,
            Some(format!("ini 読み込み不能（{e}）。既定値を使います")),
        )
    })
}

/// 表の2つの欄を照合し、2Pカラーの欄へ1Pカラーのファイル名のアドレスを書く。
fn install_at(env: &mut dyn CodeMem) -> Result<String, Fail> {
    let new = LYRICA_FACE_1P.to_le_bytes();
    let done = startup_patch::replace(
        env,
        &LYRICA_FACE_SITE,
        LYRICA_FACE_2P_SLOT,
        &new,
        startup_patch::OTHER_TOOL,
    )?;
    Ok(format!(
        "{LYRICA_FACE_2P_SLOT:#010X} を pl06_fc_s.anm に向けました（{}）",
        startup_patch::done_text(&done)
    ))
}

/// 呼ぶ関数の入口を全部照合してから、ANMを読む関数の呼び出しを`entry`へ向ける。
fn install_recolor(env: &mut dyn CodeMem, entry: u32) -> Result<String, Fail> {
    for site in ANM_READ_SITES.iter().chain([&ALLOC_SITES[FREE_SITE]]) {
        startup_patch::verify_site(env, site, startup_patch::OTHER_TOOL)?;
    }
    let at = ANM_READ_CALL_SITE.addr;
    let new = patch::call_rel32(at, entry);
    let done = startup_patch::replace(
        env,
        &ANM_READ_CALL_SITE,
        at,
        &new,
        startup_patch::OTHER_TOOL,
    )?;
    Ok(format!(
        "{at:#010X} の呼び出しを入口 {entry:#010X} に差し替えました（{}）",
        startup_patch::done_text(&done)
    ))
}

/// ANMを読む関数の代わりの入口。元の関数を呼び、リリカ（2Pカラー）の9面のファイルなら画素を替える。
/// 戻り値は元の関数のまま。パニックは外へ出さない。
extern "thiscall" fn anm_read_entry(this: u32, slot: u32, name: u32) -> u32 {
    // SAFETY: 差し替えた呼び出しの元の飛び先。設置のときに入口を照合した。引数は受け取ったまま渡す。
    let read: ReadFn = unsafe { core::mem::transmute(ANM_READ_SITES[0].addr as usize) };
    // SAFETY: 同上。
    let record = unsafe { read(this, slot, name) };
    // SAFETY: `P1_COLOR`はゲームの.dataの4バイト。
    if record != 0 && name == LYRICA_FACE_1P && unsafe { read_u32(P1_COLOR) } == COLOR_2P {
        let t = Instant::now();
        // SAFETY: `record`は元の関数が作ったばかりの記録。先頭から4バイト目はファイルの中身へのポインタ。
        let file = unsafe { read_u32(record.wrapping_add(ANM_RECORD_FILE)) };
        let r = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: `file`は元の関数がヘッダを最後までたどったANMの中身。主スレッドへテクスチャの作成を頼む前なのでほかに読み書きする所はない。
            unsafe { recolor_loaded(file) }
        }));
        let _ = catch_unwind(AssertUnwindSafe(|| match r {
            Ok(Ok(n)) => log(
                false,
                &format!(
                    "メルランとルナサの立ち絵 {n} 枚を2Pカラーに変更（{} ms）",
                    t.elapsed().as_millis()
                ),
            ),
            Ok(Err(why)) => log(true, &format!("メルランとルナサは通常の色で表示: {why}")),
            Err(_) => log(
                true,
                "メルランとルナサは通常の色で表示: パニックを受けました",
            ),
        }));
    }
    record
}

/// 読み込み済みの`pl06_fc_s.anm`の画素を2Pカラーに替える。
///
/// # Safety
/// `file`はANMの中身の先頭で、最後の`THTX`ブロックの終わりまで読み書き可能。ほかのスレッドが触らない間に呼ぶ。
unsafe fn recolor_loaded(file: u32) -> Result<usize, String> {
    let merlin = GameFile::load(c"pl14b.anm")?;
    let lunasa = GameFile::load(c"pl15b.anm")?;
    // SAFETY: 呼び手の約束のとおり。
    let len = unsafe { anm_len(file) }.ok_or("pl06_fc_s.anm の構造が想定外")?;
    // SAFETY: `len`は最後の`THTX`ブロックの終わりまで。読み書きできることは呼び手の約束のとおり。
    let story = unsafe { core::slice::from_raw_parts_mut(file as usize as *mut u8, len) };
    sister_faces::recolor(story, merlin.bytes(), lunasa.bytes())
}

/// ANMの中身の長さ（最後の`THTX`ブロックの終わりまで）。元の関数は長さを返さないのでヘッダをたどって求める。
///
/// # Safety
/// `file`はANMの中身の先頭で、最後の`THTX`ブロックの終わりまで読み取り可能。ヘッダとブロックは4の倍数の位置にある。
unsafe fn anm_len(file: u32) -> Option<usize> {
    let mut at = 0u32;
    for _ in 0..MAX_IMAGES {
        let word = |off: u32| {
            // SAFETY: 呼び手の約束のとおり。読むのはヘッダと`THTX`のブロックの先頭だけ。
            unsafe { read_u32(file.wrapping_add(off)) }
        };
        let next = word(at.checked_add(NEXT_AT as u32)?);
        if next != 0 {
            at = at.checked_add(next)?;
            continue;
        }
        let thtx = word(at.checked_add(THTX_AT as u32)?);
        if (thtx as usize) < HEADER_LEN {
            return None;
        }
        let head = at.checked_add(thtx)?;
        if word(head).to_le_bytes() != *b"THTX" {
            return None;
        }
        let end = head.checked_add(THTX_LEN as u32)?;
        let size = word(head.checked_add(THTX_SIZE_AT as u32)?);
        return Some(end.checked_add(size)? as usize);
    }
    None
}

/// ゲームの関数で`th09.dat`から読んだファイル。捨てるときにゲームのヒープへ返す。
struct GameFile {
    at: u32,
    len: usize,
}

impl GameFile {
    fn load(name: &CStr) -> Result<GameFile, String> {
        // SAFETY: 設置のときに入口を照合した。ゲームの読み込みのスレッドで、ゲーム自身が同じ関数を呼んだ直後に走る。
        let load: LoadFileFn = unsafe { core::mem::transmute(ANM_READ_SITES[1].addr as usize) };
        let mut size = 0u32;
        // SAFETY: 名前は0で終わる文字列。`size`は呼び出しの間生きている4バイト。
        let at = unsafe { load(name.as_ptr(), &mut size, 0) };
        if at == 0 {
            return Err(format!("{} が読み込み不能", name.to_string_lossy()));
        }
        Ok(GameFile {
            at,
            len: size.saturating_sub(LOAD_FILE_MARK_LEN) as usize,
        })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: ゲームが読んだ中身。大きさは同じ呼び出しが返した値から目印の分を引いたもの。解放は`Drop`だけ。
        unsafe { core::slice::from_raw_parts(self.at as usize as *const u8, self.len) }
    }
}

impl Drop for GameFile {
    fn drop(&mut self) {
        // SAFETY: 設置のときに入口を照合した解放の関数。`at`は`load_file`が返したアドレスで、ゲームも同じ関数で返す（`0x0043CAB1`）。
        unsafe {
            let free: FreeFn = core::mem::transmute(ALLOC_SITES[FREE_SITE].addr as usize);
            free(GAME_HEAP, self.at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_code::{MapCode, hook_holding, refuses_every_changed_byte};
    use crate::test_dir::temp_dir;

    #[test]
    fn only_the_2p_slot_changes_and_only_when_both_slots_match() {
        refuses_every_changed_byte(&LYRICA_FACE_SITE, |f| install_at(f));
        let mut f = hook_holding(&LYRICA_FACE_SITE);
        let msg = install_at(&mut f).expect("全部合えば書く");
        assert!(msg.contains("0x004A19C8"), "{msg}");
        assert_eq!(f.writes, 1);
        let one = &LYRICA_FACE_SITE.expected[..4];
        assert_eq!(&f.mem[..8], [one, one].concat(), "2つの欄が同じ絵を指す");
    }

    #[test]
    fn the_read_call_is_redirected_only_when_every_function_it_uses_matches() {
        const ENTRY: u32 = 0x1000_0000;
        let rows = || {
            ANM_READ_SITES
                .iter()
                .chain([&ANM_READ_CALL_SITE, &ALLOC_SITES[FREE_SITE]])
        };
        assert_eq!(ALLOC_SITES[FREE_SITE].name, "free_wrap");
        for d in rows() {
            for i in 0..d.expected.len() as u32 {
                let mut m = MapCode::new(rows(), 0, 0);
                *m.mem.get_mut(&(d.addr + i)).unwrap() ^= 0xFF;
                assert!(install_recolor(&mut m, ENTRY).is_err(), "{} {i}", d.name);
                assert!(m.writes.is_empty(), "{} {i}", d.name);
            }
        }
        let mut m = MapCode::new(rows(), 0, 0);
        install_recolor(&mut m, ENTRY).expect("全部合えば書く");
        // rel32 = 0x10000000 - 0x0043C7B1
        let call = vec![0xE8, 0x4F, 0x38, 0xBC, 0x0F];
        assert_eq!(m.writes, vec![(0x0043_C7AC, call)]);
    }

    #[test]
    fn the_length_reaches_the_end_of_the_last_image() {
        // 1枚目は次へのオフセットだけ、2枚目は画素が8バイト。
        let mut b = vec![0u8; HEADER_LEN * 2 + THTX_LEN + 8];
        let mut put = |at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put(NEXT_AT, HEADER_LEN as u32);
        put(HEADER_LEN + THTX_AT, HEADER_LEN as u32);
        put(HEADER_LEN * 2, u32::from_le_bytes(*b"THTX"));
        put(HEADER_LEN * 2 + THTX_SIZE_AT, 8);
        let len = |b: &[u8]| {
            // SAFETY: 上で作った2枚分のヘッダとブロックの中だけを読む。
            unsafe { anm_len(b.as_ptr() as usize as u32) }
        };
        assert_eq!(len(&b), Some(b.len()));
        b[HEADER_LEN * 2] = b'X';
        assert_eq!(len(&b), None, "目印が違う");
    }

    #[test]
    fn the_ini_turns_it_off_and_a_broken_value_falls_back_to_on_with_a_reason() {
        let dir = temp_dir("lyrica_color");
        let read = || load_setting(None, Some(&dir));
        assert_eq!(read(), (true, None), "iniがない");
        let put = |t: &str| std::fs::write(dir.join(INI_FILE), t).unwrap();
        put("[netplay]\nenable = 1\n");
        assert_eq!(read(), (true, None), "カテゴリがない");
        put("[bugs]\nlyrica_2p_color = 0\n");
        assert_eq!(read(), (false, None));
        put("[bugs]\nlyrica_2p_color = no\n");
        let (on, why) = read();
        assert!(on);
        assert!(why.unwrap().contains("lyrica_2p_color"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
