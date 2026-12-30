//! 起動時に動いているのが花映塚1.50aかどうかとフック地点のバイト列が期待どおりかどうかを調べて本ログに書く。読むだけ。
//! 1. exeのファイルを同定する。違えばゲームのメモリは1バイトも読まない
//! 2. exeが読み込まれた位置（image base）を調べる
//! 3. フック地点の表に誤りがないかを調べる
//! 4. 全部の地点のバイト列を照合する
//!
//! `session::run`は全部の地点が一致したときだけフックを書く。
//! 注入したスレッドで走る。ゲームのスレッドではないのでファイルの読み書きとヒープの確保をしてよい。
//! Win32の呼び出しは`Env`の先にある。
#![forbid(unsafe_code)]

use std::io::Write;

use higanr_core::ansi::Ansi;
use higanr_core::patch::AddrRange;
use higanr_core::pe::{Ident, IdentMismatch, check_ident};

use crate::log_mode::detail_out;
use crate::sites::{SiteDef, SiteOutcome, check_table, hex_bytes, judge};
use crate::trial_summary::IdentState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentOutcome {
    Match,
    Mismatch(IdentMismatch),
    /// exeのパスが取得できない・ファイルが読み取れない（理由の文）。
    Unreadable(String),
}

/// 読んだexeのファイルを同定する。
pub fn ident_of_file(read: std::io::Result<Vec<u8>>, ident: &Ident<'_>) -> IdentOutcome {
    match read {
        Err(e) => IdentOutcome::Unreadable(e.to_string()),
        Ok(bytes) => match check_ident(&bytes, ident) {
            Ok(()) => IdentOutcome::Match,
            Err(m) => IdentOutcome::Mismatch(m),
        },
    }
}

/// 照合が外から得るもの。本物は`win::RealEnv`。
pub trait Env {
    fn exe_path(&self) -> Option<String>;
    fn ident(&self) -> IdentOutcome;
    /// 自分のexeが読み込まれた位置（`GetModuleHandleW(NULL)`）。
    fn image_base(&self) -> usize;
    /// 自分のプロセスのメモリ`[addr, addr + len)`を読む（読むだけ）。コミット済みで読み取り可能なページでなければ`None`。
    fn read(&mut self, addr: u32, len: usize) -> Option<Vec<u8>>;
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Summary {
    /// フック地点の照合まで進んだかどうか。同定・image base・表の検査のどれかで止まればfalse。
    pub checked_sites: bool,
    pub total: usize,
    pub matched: usize,
    pub mismatched: usize,
    pub unreadable: usize,
    /// 同定の結果。image baseが違うか表に誤りがあって止まったときも`Match`のまま。
    pub ident: IdentState,
    /// 一致しなかったか読めなかった地点の名前。試験のまとめの「フックの設置」の行に使う。
    pub bad_sites: Vec<&'static str>,
}

/// 本ログの最初の行。簡潔なログにも残す。ビルド番号が入るのは配布バージョンだけで開発用は0。
pub fn build_line() -> String {
    format!(
        "HiganRTool: ビルド {} / プロトコル {} / {}",
        higanr_core::update::BUILD_NUMBER,
        higanr_core::wire::PROTO_VER,
        if cfg!(feature = "dist") {
            "配布バージョン"
        } else {
            "開発用"
        }
    )
}

/// OSのバージョン（`RtlGetVersion`。互換モードの影響を受けない値）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OsVersion {
    pub major: u32,
    pub minor: u32,
    pub build: u32,
}

/// 本ログの先頭に書く環境の行。簡潔なログにも残す。起動時だけ落ちるPCの原因を調べるために使う。
pub fn system_line(os: Option<OsVersion>, sse2: bool, avx2: bool) -> String {
    let yn = |b: bool| if b { "あり" } else { "なし" };
    let os = match os {
        Some(v) => format!("Windows {}.{}.{}", v.major, v.minor, v.build),
        None => "Windows（バージョン取得不能）".to_string(),
    };
    format!("環境: {os}\nCPU: SSE2 {}・AVX2 {}", yn(sse2), yn(avx2))
}

/// ファイルの保存先の問題を調べるための環境。取得できなかった項目は`None`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessInfo {
    /// ANSIコードページの番号（`GetACP`）。
    pub code_page: Option<u32>,
    /// 管理者として実行しているかどうか（トークンの`TokenElevation`）。
    pub elevated: Option<bool>,
    /// VirtualStoreへの差し替えが有効かどうか（トークンの`TokenVirtualizationEnabled`）。
    pub virtualization: Option<bool>,
    /// ゲームのフォルダのパスにASCII以外の文字があるかどうか。
    pub game_dir_non_ascii: Option<bool>,
    /// ゲームのフォルダのパスをANSIコードページで表せるかどうか。表せないとゲームの`CreateFileA`がファイルを開けない。
    pub game_dir_in_ansi: Option<bool>,
}

/// ゲームのフォルダのパスにASCII以外の文字があるかどうか。exeのパスが分からなければ`None`。
/// UTF-16として不正な部分は置換文字（ASCII以外）になるのでそのときもtrueになる。
pub fn dir_has_non_ascii(exe: Option<&std::path::Path>) -> Option<bool> {
    let dir = exe?.parent()?;
    Some(!dir.to_string_lossy().is_ascii())
}

/// ゲームのフォルダのパスを`ansi`で表せるかどうか。exeのパスが分からなければ`None`。
pub fn dir_fits_ansi(exe: Option<&std::path::Path>, ansi: &dyn Ansi) -> Option<bool> {
    let dir = exe?.parent()?;
    Some(ansi.encode(&dir.to_string_lossy()).is_some())
}

/// 本ログの先頭に書く保存先に関わる環境の2行。簡潔なログにも残す。取得できなかった項目は「取得不能」。
pub fn access_line(a: &AccessInfo) -> String {
    let yn = |b: Option<bool>, yes: &str, no: &str| match b {
        Some(true) => yes.to_string(),
        Some(false) => no.to_string(),
        None => "取得不能".to_string(),
    };
    let code_page = a
        .code_page
        .map_or_else(|| "取得不能".to_string(), |c| c.to_string());
    format!(
        "ゲームのフォルダ名: ASCII 以外の文字 {}・ANSI（コードページ {code_page}）で表せる {}\n権限: 管理者として実行 {}・VirtualStore への差し替え {}",
        yn(a.game_dir_non_ascii, "あり", "なし"),
        yn(a.game_dir_in_ansi, "はい", "いいえ"),
        yn(a.elevated, "はい", "いいえ"),
        yn(a.virtualization, "有効", "無効"),
    )
}

/// 先頭の説明の1〜4を順に行い、結果を`out`に書く。書けなくても続ける。スレッドの終わりを示す最後の行は呼ぶ側が書く。
pub fn run(
    env: &mut dyn Env,
    sites: &[SiteDef],
    forbidden: &[AddrRange],
    expected_image_base: u32,
    out: &mut dyn Write,
) -> Summary {
    let mut summary = Summary::default();
    let _ = writeln!(out, "{}", build_line());
    let _ = writeln!(
        detail_out(out),
        "exe: {}",
        env.exe_path().as_deref().unwrap_or("（取れなかった）")
    );

    match env.ident() {
        IdentOutcome::Match => {
            summary.ident = IdentState::Match;
            let _ = writeln!(out, "同定: 一致（花映塚 1.50a）");
        }
        IdentOutcome::Mismatch(m) => {
            summary.ident = IdentState::Mismatch;
            let _ = writeln!(out, "同定: 不一致（項目: {:?}）", m.fields);
            let _ = writeln!(out, "フック地点の照合: 未実行（同定不能）");
            return summary;
        }
        IdentOutcome::Unreadable(why) => {
            summary.ident = IdentState::Unreadable;
            let _ = writeln!(out, "同定: exe の読み取り不能（{why}）");
            let _ = writeln!(out, "フック地点の照合: 未実行（同定不能）");
            return summary;
        }
    }

    let base = env.image_base();
    let base_ok = base == expected_image_base as usize;
    // 合っていれば詳細なログだけに書く。違えば照合しなかった理由として簡潔なログにも残す。
    let _ = if base_ok {
        writeln!(
            detail_out(out),
            "image base: 0x{base:08X}（期待 0x{expected_image_base:08X}）"
        )
    } else {
        writeln!(
            out,
            "image base: 0x{base:08X}（期待 0x{expected_image_base:08X}）"
        )
    };
    if !base_ok {
        let _ = writeln!(out, "フック地点の照合: 未実行（image base が不一致）");
        return summary;
    }

    // 表は検査でも調べているが、読み込まれたDLLの表も正しいことをここで調べて本ログに残す。
    if let Err(e) = check_table(sites, forbidden) {
        let _ = writeln!(out, "表の検査: 失敗（{e:?}）");
        let _ = writeln!(out, "フック地点の照合: 未実行（表が破損している）");
        return summary;
    }
    let _ = writeln!(
        detail_out(out),
        "表の検査: 通過（{} 行、禁止の範囲 {} 個）",
        sites.len(),
        forbidden.len()
    );

    summary.checked_sites = true;
    for def in sites {
        let actual = env.read(def.addr, def.expected.len());
        let outcome = judge(def, actual.as_deref());
        summary.total += 1;
        let head = format!(
            "フック地点 {} 0x{:08X} {} バイト（{}）",
            def.name,
            def.addr,
            def.expected.len(),
            def.use_label()
        );
        let _ = match &outcome {
            SiteOutcome::Match => {
                summary.matched += 1;
                writeln!(detail_out(out), "{head}: 一致")
            }
            SiteOutcome::Mismatch { actual } => {
                summary.mismatched += 1;
                summary.bad_sites.push(def.name);
                writeln!(
                    out,
                    "{head}: 不一致 実際 = {} / 期待 = {}{}",
                    hex_bytes(actual),
                    hex_bytes(def.expected),
                    // 配布のビルドでは出典が空。空の括弧を出さない
                    if def.source.is_empty() {
                        String::new()
                    } else {
                        format!("（{}）", def.source)
                    }
                )
            }
            SiteOutcome::Unreadable => {
                summary.unreadable += 1;
                summary.bad_sites.push(def.name);
                writeln!(
                    out,
                    "{head}: 読み取り不能（コミット済みの読めるページではない）"
                )
            }
        };
    }
    let _ = writeln!(
        out,
        "集計: {} 地点のうち 一致 {} / 不一致 {} / 読み取り不能 {}",
        summary.total, summary.matched, summary.mismatched, summary.unreadable
    );
    summary
}

#[cfg(test)]
pub(crate) mod tests {
    //! 偽の`Env`で手順を見る。見たいのは「どの条件で読むか・読まないか」とログの配線。
    use super::*;
    use crate::th09_addr::{FORBIDDEN, IMAGE_BASE, SITES};
    use higanr_core::pe::IdentField;
    use std::collections::HashMap;

    /// OSのバージョンの並び・SSE2とAVX2の取り違え・取得できなかったときの文を調べる。
    #[test]
    fn system_line_names_the_os_build_and_cpu_features() {
        let v = OsVersion {
            major: 10,
            minor: 0,
            build: 19045,
        };
        assert_eq!(
            system_line(Some(v), true, false),
            "環境: Windows 10.0.19045\nCPU: SSE2 あり・AVX2 なし"
        );
        assert_eq!(
            system_line(None, false, true),
            "環境: Windows（バージョン取得不能）\nCPU: SSE2 なし・AVX2 あり"
        );
    }

    #[test]
    fn access_line_names_each_item_and_marks_the_missing_ones() {
        let all = AccessInfo {
            code_page: Some(936),
            elevated: Some(false),
            virtualization: Some(true),
            game_dir_non_ascii: Some(true),
            game_dir_in_ansi: Some(false),
        };
        assert_eq!(
            access_line(&all),
            "ゲームのフォルダ名: ASCII 以外の文字 あり・ANSI（コードページ 936）で表せる いいえ\n権限: 管理者として実行 いいえ・VirtualStore への差し替え 有効"
        );
        let flipped = AccessInfo {
            elevated: Some(true),
            virtualization: Some(false),
            game_dir_non_ascii: Some(false),
            game_dir_in_ansi: Some(true),
            ..all
        };
        assert_eq!(
            access_line(&flipped),
            "ゲームのフォルダ名: ASCII 以外の文字 なし・ANSI（コードページ 936）で表せる はい\n権限: 管理者として実行 はい・VirtualStore への差し替え 無効"
        );
        // 取れなかった項目は既定値（なし・いいえ）にせず「取得不能」と出す。
        let none = AccessInfo {
            code_page: None,
            elevated: None,
            virtualization: None,
            game_dir_non_ascii: None,
            game_dir_in_ansi: None,
        };
        let line = access_line(&none);
        assert_eq!(line.matches("取得不能").count(), 5, "{line}");
        assert!(!line.contains("あり") && !line.contains("なし"), "{line}");
        assert!(!line.contains("はい") && !line.contains("いいえ"), "{line}");
        assert!(!line.contains("有効") && !line.contains("無効"), "{line}");
    }

    /// ANSIで表せるかは親のフォルダのパスで決める（exe名は数えない）。分からなければ`None`。
    #[test]
    fn game_dir_fits_ansi_depends_on_the_code_page() {
        use higanr_core::ansi::EncodingAnsi;
        use std::path::Path;
        let sj = EncodingAnsi::shift_jis();
        let gb = EncodingAnsi::gbk();
        let f = |p: &str, a: &dyn Ansi| dir_fits_ansi(Some(Path::new(p)), a);
        assert_eq!(f(r"C:\Synthetic\Game\th09.exe", &sj), Some(true));
        assert_eq!(f(r"C:\Synthetic\ゲーム\th09.exe", &sj), Some(true));
        assert_eq!(f(r"C:\Synthetic\戏\th09.exe", &sj), Some(false));
        assert_eq!(f(r"C:\Synthetic\戏\th09.exe", &gb), Some(true));
        assert_eq!(f(r"C:\Synthetic\😀\th09.exe", &gb), Some(false));
        assert_eq!(f(r"C:\Synthetic\Game\戏.exe", &sj), Some(true));
        assert_eq!(dir_fits_ansi(None, &sj), None);
        assert_eq!(f("", &sj), None);
    }

    /// パスそのものは出さず、親のフォルダだけを見る（exe名の文字は数えない）。
    #[test]
    fn game_dir_non_ascii_looks_at_the_folder_not_the_exe_name() {
        use std::path::Path;
        let d = |p: &str| dir_has_non_ascii(Some(Path::new(p)));
        assert_eq!(d(r"C:\Synthetic\Game\th09.exe"), Some(false));
        assert_eq!(d(r"C:\Synthetic\ゲーム\th09.exe"), Some(true));
        assert_eq!(d(r"C:\Synthetic\游戏\th09.exe"), Some(true));
        assert_eq!(d(r"C:\Synthetic\Game\花映塚.exe"), Some(false));
        assert_eq!(dir_has_non_ascii(None), None);
        assert_eq!(d(""), None);
    }

    pub(crate) struct Fake {
        pub(crate) ident: IdentOutcome,
        pub(crate) base: usize,
        pub(crate) mem: HashMap<u32, Vec<u8>>,
        pub(crate) reads: usize,
    }

    impl Fake {
        pub(crate) fn all_match() -> Self {
            Fake {
                ident: IdentOutcome::Match,
                base: IMAGE_BASE as usize,
                mem: SITES
                    .iter()
                    .map(|d| (d.addr, d.expected.to_vec()))
                    .collect(),
                reads: 0,
            }
        }
    }

    impl Env for Fake {
        fn exe_path(&self) -> Option<String> {
            Some(r"C:\Synthetic\サンプル\game.exe".to_string())
        }
        fn ident(&self) -> IdentOutcome {
            self.ident.clone()
        }
        fn image_base(&self) -> usize {
            self.base
        }
        fn read(&mut self, addr: u32, len: usize) -> Option<Vec<u8>> {
            self.reads += 1;
            let v = self.mem.get(&addr)?;
            assert_eq!(
                v.len(),
                len,
                "0x{addr:08X} を期待バイト列の長さで読んでいない"
            );
            Some(v.clone())
        }
    }

    fn run_fake(f: &mut Fake) -> (Summary, String) {
        let mut out = Vec::new();
        let s = run(f, SITES, FORBIDDEN, IMAGE_BASE, &mut out);
        (s, String::from_utf8(out).expect("ログは UTF-8"))
    }

    #[test]
    fn ident_of_file_maps_read_errors_and_mismatches() {
        use higanr_core::pe::TH09_V150A;
        let err = std::io::Error::new(std::io::ErrorKind::NotFound, "合成");
        assert!(matches!(
            ident_of_file(Err(err), &TH09_V150A),
            IdentOutcome::Unreadable(_)
        ));
        assert_eq!(
            ident_of_file(Ok(b"not a PE".to_vec()), &TH09_V150A),
            IdentOutcome::Mismatch(IdentMismatch {
                fields: vec![
                    IdentField::TimeDateStamp,
                    IdentField::TextSizeOfRawData,
                    IdentField::EntryBytes
                ]
            })
        );
        let me = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        match ident_of_file(Ok(me), &TH09_V150A) {
            IdentOutcome::Mismatch(m) => assert!(m.fields.contains(&IdentField::TimeDateStamp)),
            other => panic!("検査の exe が {other:?}"),
        }
    }

    #[test]
    fn ident_mismatch_reads_nothing() {
        let mut f = Fake::all_match();
        f.ident = IdentOutcome::Mismatch(IdentMismatch {
            fields: vec![IdentField::TimeDateStamp, IdentField::EntryBytes],
        });
        let (s, log) = run_fake(&mut f);
        assert_eq!(f.reads, 0);
        assert!(!s.checked_sites);
        assert!(log.contains("同定: 不一致（項目: [TimeDateStamp, EntryBytes]）"));
        assert!(log.contains("フック地点の照合: 未実行（同定不能）"));
        assert!(!log.contains("地点 "));
    }

    #[test]
    fn unreadable_exe_reads_nothing() {
        let mut f = Fake::all_match();
        f.ident = IdentOutcome::Unreadable("合成の理由".to_string());
        let (s, log) = run_fake(&mut f);
        assert_eq!(f.reads, 0);
        assert!(!s.checked_sites);
        assert!(log.contains("同定: exe の読み取り不能（合成の理由）"));
    }

    #[test]
    fn wrong_image_base_reads_nothing() {
        let mut f = Fake::all_match();
        f.base = 0x0100_0000;
        let (s, log) = run_fake(&mut f);
        assert_eq!(f.reads, 0);
        assert!(!s.checked_sites);
        assert!(log.contains(&format!(
            "image base: 0x01000000（期待 0x{IMAGE_BASE:08X}）"
        )));
    }

    #[test]
    fn broken_table_reads_nothing() {
        let mut f = Fake::all_match();
        let mut table: Vec<SiteDef> = SITES.to_vec();
        table[1].addr = table[2].addr; // 2行を重ねる
        let mut out = Vec::new();
        let s = run(&mut f, &table, FORBIDDEN, IMAGE_BASE, &mut out);
        assert_eq!(f.reads, 0);
        assert!(!s.checked_sites);
        assert!(String::from_utf8(out).unwrap().contains("表の検査: 失敗"));
    }

    #[test]
    fn all_sites_match_when_memory_is_original() {
        let mut f = Fake::all_match();
        let (s, log) = run_fake(&mut f);
        assert_eq!(f.reads, SITES.len());
        assert_eq!(
            s,
            Summary {
                checked_sites: true,
                total: SITES.len(),
                matched: SITES.len(),
                mismatched: 0,
                unreadable: 0,
                ident: IdentState::Match,
                bad_sites: vec![],
            }
        );
        assert!(!log.contains("時刻: "));
        assert!(!log.contains("PID: "));
        assert!(log.contains(r"exe: C:\Synthetic\サンプル\game.exe"));
        assert!(log.contains("同定: 一致"));
        assert_eq!(log.matches(": 一致\n").count(), SITES.len());
        assert!(log.contains(&format!(
            "集計: {} 地点のうち 一致 {} / 不一致 0 / 読み取り不能 0",
            SITES.len(),
            SITES.len()
        )));
    }

    /// 配布するバージョンのビルドでは走らせない（行の末尾の出典は開発用のビルドだけが持つ）。
    #[cfg(not(feature = "dist"))]
    #[test]
    fn mismatch_and_unreadable_are_reported_and_the_rest_still_checked() {
        let mut f = Fake::all_match();
        let draw = SITES
            .iter()
            .find(|d| d.name == "draw_before_endscene")
            .unwrap();
        let mut bytes = draw.expected.to_vec();
        bytes[2] ^= 0xFF;
        f.mem.insert(draw.addr, bytes.clone());
        let decide = SITES.iter().find(|d| d.name == "title_decide").unwrap();
        f.mem.remove(&decide.addr);

        let (s, log) = run_fake(&mut f);
        assert_eq!(f.reads, SITES.len());
        assert_eq!(s.matched, SITES.len() - 2);
        assert_eq!(s.mismatched, 1);
        assert_eq!(s.unreadable, 1);
        let want_mismatch = format!(
            "フック地点 draw_before_endscene 0x{:08X} {} バイト（inline detour の予定）: 不一致 実際 = {} / 期待 = {}（ノート §1-2",
            draw.addr,
            draw.expected.len(),
            hex_bytes(&bytes),
            hex_bytes(draw.expected)
        );
        assert!(log.contains(&want_mismatch), "{log}");
        let want_unreadable = format!(
            "フック地点 title_decide 0x{:08X} {} バイト（inline detour の予定）: 読み取り不能",
            decide.addr,
            decide.expected.len()
        );
        assert!(log.contains(&want_unreadable), "{log}");
    }
}
