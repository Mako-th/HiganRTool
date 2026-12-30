//! ビルドの識別（`update::wire_build`）を自分のDLLのファイルのハッシュから計算して設定する。接続のときに相手と同じビルドかどうかを見分ける値。
//! 起動時に読み取りのスレッドがネットワークを開く前に1回だけ呼ぶ。ファイルを読むのでDllMainとゲームのスレッドでは呼ばない。

use std::path::Path;

use higanr_core::update::{self, BUILD_NUMBER, WIRE_BUILD_UNKNOWN};

/// ビルドの識別と本ログの1行を作る。`build`はビルド番号、`digest`はDLLのファイルのハッシュを計算する関数。
/// - 番号が0（開発用）: 識別は0。ファイルを読まず行もない
/// - ファイルを読めない: 識別は[`WIRE_BUILD_UNKNOWN`]（どの配布版とも一致しない）。行に理由を書く
fn compute(build: u32, digest: impl FnOnce() -> Result<[u8; 32], String>) -> (u32, Option<String>) {
    if build == 0 {
        return (0, None);
    }
    match digest() {
        Ok(d) => {
            let wire = update::wire_build_of(build, &d);
            (
                wire,
                Some(format!("ビルド: 番号 {build} / 識別 0x{wire:08x}")),
            )
        }
        Err(why) => (
            WIRE_BUILD_UNKNOWN,
            Some(format!(
                "ビルド: 番号 {build} / 識別 0x{WIRE_BUILD_UNKNOWN:08x}（DLL のファイルを読めないため、ほかのビルドとは接続できません: {why}）"
            )),
        ),
    }
}

/// DLLのファイル`dll`からビルドの識別を計算して設定する。戻り値は本ログに書く1行。開発用のビルドでは`None`。
pub fn init(dll: Option<&Path>) -> Option<String> {
    let mut digest = None;
    let (wire, line) = compute(BUILD_NUMBER, || {
        let bytes = match dll {
            Some(p) => std::fs::read(p).map_err(|e| e.to_string())?,
            None => return Err("パスの取得不能".to_string()),
        };
        Ok(*digest.insert(update::sha256(&bytes)))
    });
    update::set_wire_build(wire);
    // 通信の鍵にはハッシュの全体を混ぜる。読めなかったときは設定しない。未設定ならcoreが「不明」の値を使う。
    if let Some(d) = digest {
        update::set_dll_digest(d);
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dev_build_never_reads_the_file() {
        let (wire, line) = compute(0, || panic!("開発用はファイルを読まない"));
        assert_eq!((wire, line), (0, None));
    }

    #[test]
    fn a_readable_file_gives_the_hashed_value_and_a_line() {
        let bytes = b"fake dll bytes".to_vec();
        let want = update::wire_build_of(403_920, &update::sha256(&bytes));
        let (wire, line) = compute(403_920, || Ok(update::sha256(&bytes)));
        assert_eq!(wire, want);
        assert_eq!(wire >> 8, 403_920);
        let line = line.expect("行がある");
        assert!(line.contains(&format!("0x{want:08x}")), "{line}");
        assert!(line.contains("番号 403920"), "{line}");
    }

    #[test]
    fn a_different_file_gives_a_different_value() {
        // 識別に入るハッシュは1バイトなので内容が違っても1/256で一致する。一致しない内容が見つかることを見る。
        let (a, _) = compute(403_920, || Ok(update::sha256(b"a")));
        let differs = (0u8..=255).any(|i| compute(403_920, || Ok(update::sha256(&[i, 1]))).0 != a);
        assert!(differs);
    }

    #[test]
    fn an_unreadable_file_gives_the_unknown_value_and_says_so() {
        let (wire, line) = compute(403_920, || Err("拒否".to_string()));
        assert_eq!(wire, WIRE_BUILD_UNKNOWN);
        let line = line.expect("行がある");
        assert!(
            line.contains("0xffffffff") && line.contains("拒否"),
            "{line}"
        );
        let (wire, _) = compute(403_920, || Err("x".to_string()));
        assert_ne!(wire, update::wire_build_of(403_920, &update::sha256(b"")));
    }

    #[test]
    fn init_without_a_path_or_in_the_dev_build_leaves_the_dev_value() {
        assert_eq!(
            BUILD_NUMBER, 0,
            "検査は開発用のビルド（番号0）で実行する前提"
        );
        assert_eq!(init(None), None);
        assert_eq!(update::wire_build(), 0);
    }
}
