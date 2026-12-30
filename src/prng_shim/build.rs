//! 遅延読み込みの検査（tests/delay_load.rs）のexeにだけリンカーの引数を渡す。
//! 製品のexeとDLLの引数はloaderとdllのbuild.rsが渡す。

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" && target_env == "msvc" {
        // 上から順に、存在しないDLL・関数がないDLL・関数もあるDLL。名前はtests/delay_load.rsと同じにする。
        println!("cargo:rustc-link-arg-tests=/DELAYLOAD:higanr_absent_prng.dll");
        println!("cargo:rustc-link-arg-tests=/DELAYLOAD:version.dll");
        println!("cargo:rustc-link-arg-tests=/DELAYLOAD:shlwapi.dll");
        println!("cargo:rustc-link-arg-tests=delayimp.lib");
    }
}
