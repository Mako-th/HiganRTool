//! 偽の対戦相手。花映塚を使わずにHiganRToolのプロトコルだけを話す。
//! 2つを同じPCで接続すると、`higanr_core`のステートマシン（接続 → 選択 → マッチ、接続後の生存確認）が本物のUDPの上で通して動くかを見られる。
//!
//! プロトコルの決まりは`higanr_core`にある。ここにあるのはツールとしての決め事（時計の進め方・台本の書式・わざと壊す・記録・いつ終えるか）だけ。
//! 本体は`sim::run_opts`。`main.rs`が引数を読み、ソケットを開いて呼び、記録を書く。
//! 宛先と受信ソケットは`--scope`の範囲（既定はloopback）の外なら断る（`higanr_core::guard`）。

#![forbid(unsafe_code)]

pub mod cli;
pub mod compare;
pub mod compare2;
pub mod compare_spectate;
pub mod csv_input;
pub mod fault;
pub mod keys;
pub mod menu_plan;
pub mod record;
pub mod shape;
pub mod sim;
pub mod spectate_code;
pub mod spectate_host;
pub mod stun_fake;
pub mod watch;

#[cfg(test)]
mod dev_assets_guard {
    use std::path::Path;

    /// 資料の有無は`cfg`を決める処理を使わずに調べる。同じ処理を使うと、それがいつもfalseになっても気付けない。
    #[test]
    fn dev_asset_checks_are_compiled_when_the_dev_files_exist() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        assert_eq!(
            cfg!(dev_assets),
            root.join("analysis").join("notes").is_dir(),
            "cfg dev_assets と資料の有無が食い違う"
        );
    }
}
