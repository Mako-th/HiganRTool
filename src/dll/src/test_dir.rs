//! 検査の一時フォルダ。
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// 空の一時フォルダを作る。名前にプロセス番号と通し番号を入れるので、検査どうしも同時に走るプログラムどうしも重ならない。
/// 通し番号の桁はそろえる。フォルダの名前の長さで、中に付けられるファイル名の上限が変わるため。
pub(crate) fn temp_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let d = std::env::temp_dir().join(format!(
        "higanr_dll_{tag}_{}_{:05}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}
