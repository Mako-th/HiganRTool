//! 開発側の資料があるときだけcfg `dev_assets`を有効にする。資料を読む検査を資料のない公開側で外すため。

fn main() {
    higanr_build_res::emit_dev_assets_cfg();
}
