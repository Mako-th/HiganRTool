//! 花映塚がもう動いていたら起動を断る（多重起動の確認）。
//! 1. ゲームのパスから決まる名前のミューテックスを取る。取られていれば別のローダーが同じゲームを起動している途中なので断る
//! 2. 花映塚の二重起動防止のミューテックス（`GAME_MUTEX`）があれば断る。素の起動・ほかの起動ツール・普段のHiganRToolで起動した花映塚はこれで分かる
//! 3. プロセスの一覧に同じパスのth09.exeがあれば断る。台本などの開発用の起動は2のミューテックスを名前なしにする（`launch::ISOLATED_INSTANCE`）ので2では見つからない
//!
//! 1のミューテックスは起動が終わるまで持つ（`enter`から`leave`まで）。2つのローダーがほぼ同時に走ると互いのth09.exeがまだ一覧にない瞬間があるため。
//! 別のフォルダのコピーは2のミューテックスがなければ断らない。
//! 1と3はOSのエラーで調べられなければ飛ばして起動する。起動できなくなるより多重起動の方がまし。
//! Win32の呼び出しは`Host`の先（本物は`real::RealSingle`）にある。

use std::path::Path;

use higanr_core::game_running::{GAME_MUTEX, lock_name, same_name_pids, same_path};
use higanr_core::lang::Tx;

pub type ErrorCode = u32;

/// ミューテックスの取得の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lock {
    /// 取れた。値は`unlock`に渡す。
    Held(usize),
    /// 別のローダーが持っている。
    Busy,
    Failed(ErrorCode),
}

pub trait Host {
    /// 待たずに取る。前の所有者が放さずに終わっていた場合も取れたとみなす。
    fn lock(&mut self, name: &str) -> Lock;
    fn unlock(&mut self, token: usize);
    /// 全プロセスの (pid, 実行ファイル名)。
    fn processes(&mut self) -> Result<Vec<(u32, String)>, ErrorCode>;
    /// 権限などで開けなければNone。
    fn image_path(&mut self, pid: u32) -> Option<String>;
    /// 名前つきのミューテックスが今あるかどうか（開くだけで作らない）。
    fn mutex_exists(&mut self, name: &str) -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// 同じパスのth09.exeが動いている。
    Running(u32),
    /// 別のローダーが同じパスのth09.exeを起動している途中。
    Starting,
    /// 花映塚か永夜抄の二重起動防止のミューテックスがある。
    Marker,
}

/// 取っているミューテックス（取れなかったときはNone）。`leave`で放す。
#[derive(Debug, PartialEq, Eq)]
pub struct Held(Option<usize>);

pub const ALREADY_RUNNING: Tx = Tx {
    ja: "花映塚はすでに起動しています。",
    en: "Touhou 9 is already running.",
};

/// 多重起動を確認するかどうか。`--second`と台本の起動（`--script`）は開発用で同じ花映塚を続けて起動するので確認しない。
pub fn is_checked(second: bool, script: Option<&Path>) -> bool {
    !second && script.is_none()
}

/// 花映塚の二重起動防止のミューテックスを名前なしにして、使っている人の花映塚と独立させるかどうか。
/// trueになるのは開発用の起動（`--second`・`--script`・`--background`）だけ。
/// 普段の起動では名前を残す。thpracはこの名前で花映塚を見つける。素の花映塚の二重起動もこの名前で止まる。
pub fn is_isolated(second: bool, script: Option<&Path>, background: bool) -> bool {
    !is_checked(second, script) || background
}

/// 多重起動を確認する。動いていなければミューテックスを持ったまま返すので起動が終わったら`leave`に渡す。
/// `game`: 起動する花映塚の絶対パス / `log`: ローダーのログに1行書く関数
/// `check_marker`: 花映塚の二重起動防止のミューテックスも調べるかどうか。独立させる開発用の起動ではfalse。使っている人の花映塚があっても起動できるようにするため
pub fn enter<H: Host>(
    h: &mut H,
    game: &Path,
    own_pid: u32,
    check_marker: bool,
    log: &dyn Fn(&str),
) -> Result<Held, Refusal> {
    // 短い名前（8.3形式）と大文字小文字を実際のファイルの綴りにそろえる。ファイルがなければ渡されたまま使う。
    let real = std::fs::canonicalize(game).unwrap_or_else(|_| game.to_path_buf());
    let target = real.to_string_lossy();

    let held = match h.lock(&lock_name(&target)) {
        Lock::Held(t) => Some(t),
        Lock::Busy => {
            log("多重起動の確認: 別のローダーが同じゲームを起動している途中のため、起動しない");
            return Err(Refusal::Starting);
        }
        Lock::Failed(e) => {
            log(&format!(
                "多重起動の確認: ミューテックスを取れなかった（GetLastError {e}）。確認だけ行う"
            ));
            None
        }
    };

    if check_marker && h.mutex_exists(GAME_MUTEX) {
        if let Some(t) = held {
            h.unlock(t);
        }
        log(&format!(
            "多重起動の確認: 二重起動の印「{GAME_MUTEX}」がある（花映塚か永夜抄が動いている）ので、起動しない"
        ));
        return Err(Refusal::Marker);
    }

    let running = match h.processes() {
        Ok(list) => same_name_pids(&list, &target, own_pid)
            .into_iter()
            .find(|&pid| {
                h.image_path(pid)
                    .is_some_and(|image| same_path(&image, &target))
            }),
        Err(e) => {
            log(&format!(
                "多重起動の確認: プロセスの一覧を取れなかった（GetLastError {e}）。確認せずに起動する"
            ));
            None
        }
    };
    if let Some(pid) = running {
        if let Some(t) = held {
            h.unlock(t);
        }
        log(&format!(
            "多重起動の確認: 同じパスの th09.exe が動いている（pid {pid}）ので、起動しない"
        ));
        return Err(Refusal::Running(pid));
    }
    log("多重起動の確認: 同じパスの th09.exe は動いていない");
    Ok(Held(held))
}

/// 起動が終わったら成功でも失敗でも呼ぶ。起動できたth09.exeはもう一覧に載っているので次のローダーから見える。
pub fn leave<H: Host>(h: &mut H, held: Held) {
    if let Some(t) = held.0 {
        h.unlock(t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    const GAME: &str = r"C:\fake\a\th09.exe";
    const OTHER: &str = r"C:\fake\b\th09.exe";

    #[derive(Default)]
    struct Fake {
        procs: Vec<(u32, String)>,
        images: HashMap<u32, String>,
        list_error: Option<ErrorCode>,
        lock: Option<Lock>,
        locked: Vec<String>,
        unlocked: Vec<usize>,
        mutexes: Vec<String>,
    }

    impl Fake {
        fn with(mut self, pid: u32, name: &str, image: Option<&str>) -> Self {
            self.procs.push((pid, name.to_string()));
            if let Some(i) = image {
                self.images.insert(pid, i.to_string());
            }
            self
        }
    }

    impl Host for Fake {
        fn lock(&mut self, name: &str) -> Lock {
            self.locked.push(name.to_string());
            self.lock.unwrap_or(Lock::Held(7))
        }
        fn unlock(&mut self, token: usize) {
            self.unlocked.push(token);
        }
        fn processes(&mut self) -> Result<Vec<(u32, String)>, ErrorCode> {
            match self.list_error {
                Some(e) => Err(e),
                None => Ok(self.procs.clone()),
            }
        }
        fn image_path(&mut self, pid: u32) -> Option<String> {
            self.images.get(&pid).cloned()
        }
        fn mutex_exists(&mut self, name: &str) -> bool {
            self.mutexes.iter().any(|m| m == name)
        }
    }

    #[test]
    fn the_game_marker_refuses_even_for_a_copy_in_another_folder() {
        let mut h = Fake {
            mutexes: vec!["Touhou 08 App".to_string()],
            ..Fake::default()
        };
        let (r, lines) = enter_logged(&mut h, GAME);
        assert_eq!(r, Err(Refusal::Marker));
        assert_eq!(h.unlocked, vec![7]);
        assert!(
            lines.iter().any(|l| l.contains("Touhou 08 App")),
            "{lines:?}"
        );
        let mut h = Fake {
            mutexes: vec!["Touhou 07 App".to_string(), "Touhou 08 App2".to_string()],
            ..Fake::default()
        };
        assert_eq!(enter_logged(&mut h, GAME).0, Ok(Held(Some(7))));
    }

    fn enter_logged(h: &mut Fake, game: &str) -> (Result<Held, Refusal>, Vec<String>) {
        enter_with(h, game, true)
    }

    fn enter_with(
        h: &mut Fake,
        game: &str,
        check_marker: bool,
    ) -> (Result<Held, Refusal>, Vec<String>) {
        let lines = RefCell::new(Vec::new());
        let r = enter(h, Path::new(game), 1, check_marker, &|s| {
            lines.borrow_mut().push(s.to_string())
        });
        (r, lines.into_inner())
    }

    #[test]
    fn only_dev_launches_are_isolated() {
        let s = Path::new("x.txt");
        assert!(!is_isolated(false, None, false), "普段の起動");
        assert!(is_isolated(true, None, false), "--second");
        assert!(is_isolated(false, Some(s), false), "--script");
        assert!(is_isolated(false, None, true), "--background");
    }

    #[test]
    fn a_launch_that_does_not_check_the_marker_ignores_it() {
        let mut h = Fake {
            mutexes: vec!["Touhou 08 App".to_string()],
            ..Fake::default()
        };
        assert_eq!(enter_with(&mut h, GAME, false).0, Ok(Held(Some(7))));
        let mut h = Fake::default().with(50, "th09.exe", Some(GAME));
        assert_eq!(
            enter_with(&mut h, GAME, false).0,
            Err(Refusal::Running(50)),
            "同じパスは見る"
        );
    }

    #[test]
    fn the_same_path_is_refused_and_a_copy_in_another_folder_is_not() {
        let mut h = Fake::default().with(50, "th09.exe", Some(GAME));
        let (r, _) = enter_logged(&mut h, GAME);
        assert_eq!(r, Err(Refusal::Running(50)));
        assert_eq!(h.unlocked, vec![7], "断るときはミューテックスを放す");

        let mut h = Fake::default().with(50, "th09.exe", Some(OTHER));
        let (r, _) = enter_logged(&mut h, GAME);
        assert_eq!(r, Ok(Held(Some(7))));
        assert!(h.unlocked.is_empty());
    }

    #[test]
    fn the_path_compare_ignores_case_and_the_extended_prefix() {
        let mut h = Fake::default().with(50, "TH09.EXE", Some(r"\\?\c:\FAKE\A\Th09.exe"));
        assert_eq!(enter_logged(&mut h, GAME).0, Err(Refusal::Running(50)));
    }

    #[test]
    fn a_process_we_cannot_open_is_skipped_and_a_later_one_still_counts() {
        let mut h = Fake::default()
            .with(50, "th09.exe", None)
            .with(51, "th09.exe", Some(GAME));
        assert_eq!(enter_logged(&mut h, GAME).0, Err(Refusal::Running(51)));

        let mut h = Fake::default().with(50, "th09.exe", None);
        assert!(enter_logged(&mut h, GAME).0.is_ok());
    }

    #[test]
    fn our_own_pid_and_other_programs_do_not_count() {
        let mut h =
            Fake::default()
                .with(1, "th09.exe", Some(GAME))
                .with(2, "notepad.exe", Some(GAME));
        assert!(enter_logged(&mut h, GAME).0.is_ok());
    }

    #[test]
    fn a_busy_lock_refuses_before_looking_at_processes() {
        let mut h = Fake {
            lock: Some(Lock::Busy),
            list_error: Some(5),
            ..Fake::default()
        };
        let (r, lines) = enter_logged(&mut h, GAME);
        assert_eq!(r, Err(Refusal::Starting));
        assert!(h.unlocked.is_empty());
        assert!(
            lines.iter().any(|l| l.contains("起動している途中")),
            "{lines:?}"
        );
    }

    #[test]
    fn the_lock_name_follows_the_game_path() {
        let mut a = Fake::default();
        let mut b = Fake::default();
        let mut a2 = Fake::default();
        let _ = enter_logged(&mut a, GAME);
        let _ = enter_logged(&mut b, OTHER);
        let _ = enter_logged(&mut a2, &GAME.to_uppercase());
        assert_ne!(a.locked, b.locked, "別のフォルダは別のミューテックス");
        assert_eq!(a.locked, a2.locked, "大文字・小文字は同じミューテックス");
    }

    #[test]
    fn an_unreadable_list_or_lock_does_not_stop_the_launch() {
        let mut h = Fake {
            list_error: Some(5),
            ..Fake::default()
        };
        let (r, lines) = enter_logged(&mut h, GAME);
        assert_eq!(r, Ok(Held(Some(7))));
        assert!(
            lines.iter().any(|l| l.contains("一覧を取れなかった")),
            "{lines:?}"
        );

        let mut h = Fake {
            lock: Some(Lock::Failed(5)),
            ..Fake::default()
        };
        let (r, lines) = enter_logged(&mut h, GAME);
        assert_eq!(r, Ok(Held(None)));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("ミューテックスを取れなかった")),
            "{lines:?}"
        );
        // 取れていないものは放さない。
        leave(&mut h, r.unwrap());
        assert!(h.unlocked.is_empty());
    }

    #[test]
    fn only_a_plain_launch_is_checked() {
        assert!(is_checked(false, None));
        assert!(!is_checked(true, None));
        assert!(!is_checked(false, Some(Path::new(r"C:\s\a.txt"))));
        assert!(!is_checked(true, Some(Path::new(r"C:\s\a.txt"))));
    }

    #[test]
    fn leave_releases_the_lock_it_holds() {
        let mut h = Fake::default();
        let held = enter_logged(&mut h, GAME).0.unwrap();
        leave(&mut h, held);
        assert_eq!(h.unlocked, vec![7]);
    }

    #[test]
    fn the_real_list_finds_this_test_process_by_path() {
        let mut real = crate::real::RealSingle;
        let me = std::process::id();
        let exe = std::env::current_exe().unwrap();
        let list = real.processes().expect("一覧が取れるはず");
        let name = exe.file_name().unwrap().to_string_lossy().to_lowercase();
        assert!(
            list.iter()
                .any(|(pid, n)| *pid == me && n.to_lowercase() == name),
            "自分が一覧に無い"
        );
        let image = real.image_path(me).expect("自分のパスは読めるはず");
        assert!(same_path(&image, &exe.to_string_lossy()), "{image}");
    }

    #[test]
    fn the_real_mutex_lets_only_one_thread_in_until_it_is_released() {
        let name = lock_name(&format!(r"C:\single_test\{}\th09.exe", std::process::id()));
        let mut real = crate::real::RealSingle;
        let Lock::Held(token) = real.lock(&name) else {
            panic!("最初は取れるはず");
        };
        let other = |n: String| {
            std::thread::spawn(move || {
                let mut r = crate::real::RealSingle;
                let got = r.lock(&n);
                if let Lock::Held(t) = got {
                    r.unlock(t);
                }
                got
            })
            .join()
            .unwrap()
        };
        assert_eq!(other(name.clone()), Lock::Busy);
        real.unlock(token);
        assert!(matches!(other(name), Lock::Held(_)));
    }

    #[test]
    fn the_refusal_text_is_in_both_languages() {
        assert!(ALREADY_RUNNING.ja.contains("すでに起動しています。"));
        assert!(ALREADY_RUNNING.en.contains("already running"));
        assert!(!higanr_core::lang::has_japanese(ALREADY_RUNNING.en));
    }
}
