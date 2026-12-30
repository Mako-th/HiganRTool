//! 検証の台本があるときだけcfg `dev_assets`を有効にする。台本を読むテストを台本のない公開側で外すため。

fn main() {
    higanr_build_res::emit_dev_assets_cfg();
}
