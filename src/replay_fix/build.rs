//! リプレイ修復ツールのexeにバージョン情報と、コモンコントロールv6を使うマニフェストを付ける。
//! このマニフェストがないとWindows標準の部品（BUTTON・COMBOBOX）が古い灰色の立体の見た目になる。
//! マニフェストはlink.exeの`/MANIFEST:EMBED`と`/MANIFESTDEPENDENCY`で作る。ほかの設定はlink.exeの既定のまま（requestedExecutionLevelはasInvoker）。
//! Linuxでの検査に使うmingwはリンカーが違うので何も渡さない。v6でなくてもウィンドウは動く。

use higanr_build_res::{Artifact, FileKind, VersionInfo, emit};

fn main() {
    emit(
        &VersionInfo {
            file_description: "HiganRTool Replay Repair Tool",
            internal_name: "HiganRTool_replay_fix",
            original_filename: "HiganRTool_replay_fix.exe",
            kind: FileKind::App,
        },
        Artifact::Bins,
    );
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" && target_env == "msvc" {
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
        );
    }
}
