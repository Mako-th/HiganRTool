# src/build_res

クレート`higanr_build_res`。各クレートの`build.rs`が使う部品です。
配布するexeとDLLには入りません。

- **バージョン情報**（`emit`）: 配布するHiganRTool.exe（`src/loader`）・HiganRTool.dll（`src/dll`）・HiganRTool_replay_fix.exe（`src/replay_fix`）に付けるバージョン情報（VS_VERSIONINFO）の`.res`を作り、リンカーに渡します。
  - link.exeは`.res`をそのまま受け付けるので、rc.exeもWindows SDKの場所も要りません。MSVC以外のターゲットでは何もしません。
  - バージョンは、使う側の`CARGO_PKG_VERSION`（直下の`Cargo.toml`の`[workspace.package] version`）から作ります。
  - 製品名・会社名・著作権表示は`src/lib.rs`の定数です。ファイルごとに違う項目（説明・元のファイル名など）は各`build.rs`が渡します。
- **開発用のデータの有無**（`emit_dev_assets_cfg`）: 開発用の環境でだけ`cfg(dev_assets)`を有効にします。公開リポジトリに入っていないデータを読むテストを、公開リポジトリではビルドしないためです。

テスト: `cargo test -p higanr_build_res`。
`tests/against_llvm_rc.rs`は、作った`.res`をllvm-rcの出力とバイト単位で比べます。
llvm-rcがない環境では飛ばします（`REQUIRE_LLVM_RC=1`なら失敗にします）。
