//! 本ログの簡潔と詳細の切り替え（iniの`[log] detail`）。
//! - 簡潔: 本ログ1本だけ。起動・ネットワーク・試合の節目・異常・終わりのまとめを書く
//! - 詳細: 全部の行とCSVを書く
//!
//! どちらにするかは読み取りのスレッドの始まりで決まる。それより前に頼まれた行は書くときの値で選ぶ（`main_log`）。
//! 詳細だけの行は`writeln!(detail_out(out), ...)`、異常と節目の行は`writeln!(out, ...)`で書く。迷う行は簡潔に残す。

#![forbid(unsafe_code)]

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

/// iniに指定がないときに詳細にするかどうか。配布するバージョンは簡潔、開発用は詳細。開発用は実機の検証の解析にCSVを使うため。
pub const fn default_detail(dist: bool) -> bool {
    !dist
}

/// 詳細かどうか。検査のビルドは詳細のまま動く（詳細の行を見る検査が多いため）。簡潔を見る検査は`with_detail(false, ..)`で包む。
static DETAIL: AtomicBool = AtomicBool::new(true);

#[cfg(test)]
thread_local! {
    static OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// いま詳細かどうか。
pub fn detail() -> bool {
    #[cfg(test)]
    if let Some(v) = OVERRIDE.with(std::cell::Cell::get) {
        return v;
    }
    DETAIL.load(Ordering::Relaxed)
}

/// 読み取りのスレッドの始まりで1回設定する。
pub fn set_detail(on: bool) {
    DETAIL.store(on, Ordering::Relaxed);
}

/// 検査用。`f`の間だけこのスレッドから見える値を`on`にする。検査は並列に走るので全体の値は変えない。
#[cfg(test)]
pub fn with_detail<R>(on: bool, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            OVERRIDE.with(|o| o.set(self.0));
        }
    }
    let _restore = Restore(OVERRIDE.with(|o| o.replace(Some(on))));
    f()
}

/// パスの最後の1要素。ログにフォルダの並びを書かないために使う。
pub fn leaf(path: &str) -> &str {
    path.trim_end_matches(['\\', '/'])
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
}

/// 詳細のときだけ書く書き込み先。簡潔のときは書いたことにして捨てる。
pub struct DetailOut<'a> {
    inner: &'a mut dyn Write,
    on: bool,
}

pub fn detail_out(out: &mut dyn Write) -> DetailOut<'_> {
    DetailOut {
        inner: out,
        on: detail(),
    }
}

impl Write for DetailOut<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.on {
            self.inner.write(buf)
        } else {
            Ok(buf.len())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.on { self.inner.flush() } else { Ok(()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dist_defaults_to_brief_and_dev_to_detail() {
        assert!(!default_detail(true));
        assert!(default_detail(false));
        // このビルドで`[log]`のないini（古いini）のときに実際に決まる値は、配布バージョンなら簡潔、開発バージョンなら詳細。
        let c = higanr_core::log_cfg::choose(
            Some("[netplay]\nenable = 1\n"),
            default_detail(cfg!(feature = "dist")),
        );
        assert_eq!(c.detail, !cfg!(feature = "dist"));
        assert_eq!(c.note, None);
    }

    #[test]
    fn detail_out_drops_lines_in_brief_and_passes_them_in_detail() {
        let mut buf = Vec::new();
        with_detail(false, || {
            writeln!(detail_out(&mut buf), "詳細だけ").unwrap();
        });
        assert!(buf.is_empty());
        with_detail(true, || {
            writeln!(detail_out(&mut buf), "詳細だけ").unwrap();
        });
        assert_eq!(String::from_utf8(buf).unwrap(), "詳細だけ\n");
    }

    #[test]
    fn leaf_keeps_only_the_last_component() {
        assert_eq!(leaf(r"D:\games\alice\code_a"), "code_a");
        assert_eq!(leaf("code"), "code");
        assert_eq!(leaf("a/b/"), "b");
        assert_eq!(leaf(""), "");
    }

    #[test]
    fn override_is_per_thread_and_restored() {
        with_detail(false, || {
            assert!(!detail());
            std::thread::spawn(|| assert!(detail())).join().unwrap();
            with_detail(true, || assert!(detail()));
            assert!(!detail());
        });
        assert!(detail());
    }
}
