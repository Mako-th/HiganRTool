//! 配布用のHiganRTool.dllにバージョン情報を付け、乱数のDLLを遅延読み込みにする。

use higanr_build_res::{Artifact, FileKind, VersionInfo, emit};

fn main() {
    emit(
        &VersionInfo {
            file_description: "HiganRTool netplay module",
            internal_name: "HiganRTool",
            original_filename: "HiganRTool.dll",
            kind: FileKind::Dll,
        },
        Artifact::Cdylib,
    );
    higanr_build_res::emit_dev_assets_cfg();
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" && target_env == "msvc" {
        // 標準ライブラリの乱数が使うProcessPrng（bcryptprimitives.dll）は最初に呼ばれるまで読み込まない。普通に読み込むと古いWineではHiganRTool.dllの読み込みが失敗する。
        // 遅延読み込みに失敗したときの代わりの処理はhiganr_prng_shimが持つ（win.rsのinstall_delay_load_hook!で登録）。
        println!(
            "cargo:rustc-link-arg-cdylib=/DELAYLOAD:{}",
            higanr_prng_shim::PRNG_DLL
        );
        println!("cargo:rustc-link-arg-cdylib=delayimp.lib");
    }
}
