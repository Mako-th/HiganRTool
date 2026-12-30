# src/loader

起動用のexeです（クレート`higanrtool_loader`。成果物は`higanrtool_loader.exe`で、配布するときは`HiganRTool.exe`に名前を変えます）。
花映塚（th09.exe）をサスペンド状態で起動し、`HiganRTool.dll`（`src/dll`）を読み込ませてから動かします。

- OSのキーボード・マウスの入力を送ったり、ほかのウィンドウから前面を奪ったりする呼び出しはしません。
- ゲームのフォルダに書くのは、ツールをその中に置いたときの`HiganRTool.ini`だけです。

仕組みの全体は、リポジトリの直下の`TECHNICAL.md`の「2-1. 起動と注入」と「9. 自動更新」にあります。

## 中身

- **起動と注入**: `main.rs`（全体の流れ）・`launch.rs`（サスペンド状態で起動 → DLLのパスを書き込む → `LoadLibraryW`を呼ぶスレッド → 再開の手順と、失敗したときの後始末）・`staged.rs`（手順を1つずつログに残す）・`real.rs`（本物のWin32）・`win.rs`（Win32の呼び出しをまとめたトレイト。テストでは偽物に差し替えます）・`ledger.rs`（開いたハンドルと確保した領域を数え、閉じ忘れをテストで見つけます）・`env_block.rs`・`imports.rs`（DLLが使う関数がこのWindowsにあるかどうかを先にチェックします）・`selftest.rs`（`--selftest`）・`synth.rs`（テスト用の合成のPE）。
- **花映塚の場所と多重起動**: `game_pick.rs`（初回だけ、th09.exeのあるフォルダを選んでもらって覚えます）・`folder_dialog.rs`（Windows標準のフォルダ選択）・`paths.rs`（使うファイルとフォルダの場所）・`single.rs`（花映塚がすでに動いていたら起動しません）。
- **自動更新**（配布するビルドだけ。`dist`フィーチャー）: `update.rs`（流れ・置き換え・失敗したときの戻し・ダウンロードの進み具合）・`post_update.rs`（更新して起動し直した初回だけ、`HiganRTool.ini`を新しい形に合わせて設定の値を引き継ぎ、`release_notes/`の変更点を出してEnterを待ちます）。通信は`src/http_win`、ハッシュ一覧の読み取りと署名の検証は`higanr_core::update`です。
- **接続コード**: `code_relay.rs`（ゲームの外で接続コードを受け渡すときのウィンドウ）。
- **起動の前のチェックとログ**: `writable.rs`（ツールのフォルダに書き込めるかどうか）・`freshness.rs`（開発用のビルドで、古い成果物での起動を断る）・`crash_log.rs`（ローダーのログと、落ちたときの記録）・`hold.rs`（起動に失敗したときに、ウィンドウをEnterまで残すかどうか）・`ui_lang.rs`・`cli.rs`。
- **ビルド**: `build.rs`・`manifest_link.rs`・`manifest/`（バージョン情報と、管理者の権限を求めないマニフェストをexeに付けます）。

`unsafe`を書いてよいのは`real.rs`・`folder_dialog.rs`だけで、ほかのモジュールは`#[forbid(unsafe_code)]`です。

## 自動更新

配布するビルドだけが、花映塚を起動する前に、ルームサーバーから署名つきのハッシュ一覧を取得します。
今より新しいバージョンがあれば「はい / いいえ」で尋ね、「はい」なら一覧に載ったファイルを置き換えて、同じ引数で起動し直します。
置き換えてよいファイルの名前は`higanr_core::update`の`is_allowed_name`で決めています。
途中で失敗したら元に戻します。
チェックの通信は全体で約2秒でタイムアウトし、届かなければそのまま起動します。
開発用のビルド・開発用の引数を付けた起動・ゲームのフォルダの中に置いたexe・`HiganRTool.ini`の`[loader] update_check = 0`ではチェックしません。
置き換えたファイルの古いものは`.old`として残り、新しいバージョンで花映塚を起動できた次の起動で消します。

ハッシュ一覧に署名するツールは`src/manifest_sign`です。
ツールのexeの名前には`update`や`setup`を使いません（Windowsがインストーラーとみなして、管理者の権限を求めることがあるためです）。

## ビルド

```
cargo build --release -p higanrtool_loader
```

32bitの`i686-pc-windows-msvc`向けです（`.cargo/config.toml`で指定しています）。

## 使っているパッケージ

- `windows-sys`（MIT OR Apache-2.0）: Win32の宣言だけです。有効にしている機能と、それぞれを何に使うかは`Cargo.toml`に書いています。
