# src/dll

花映塚（th09.exe）に読み込ませるDLLです（クレート`higanrtool_dll`。成果物は`higanrtool.dll`で、配布するときは`HiganRTool.dll`に名前を変えます）。
花映塚のプロセスの中で動く本体で、フック・ゲームのメモリの読み書き・文字の描画・UDPの送受信・ルームサーバーとの通信を受け持ちます。
ゲームに触らない純粋な処理（プロトコル・同期のステートマシン・リプレイの解析）は`src/core`にあります。

仕組みの全体は、リポジトリの直下の`TECHNICAL.md`にあります。
各モジュールの細かい決まりは、そのファイルの先頭のコメント（`//!`）に書いています。

## 読み込まれてからの流れ

1. **`DllMain`**（`src/lib.rs`・`win.rs`）: ローダーロックの下で走るので、待つ処理はしません。二重に読み込まれていないかをミューテックスでチェックし、作業用のスレッドを作ります。
   ゲームのメインスレッドはまだ1命令も走っていません。この時点でないと間に合わない地点だけを、ここで書き換えます。地点ごとに期待バイト列を照合し、合わなければその機能だけを使いません。
   - ウィンドウの作成（`window_win.rs`）
   - 起動時の計測・垂直同期・デバイスが失われたときの待ち・fpsの測定（`calib_guard_win.rs`・`vsync_answer_win.rs`・`lost_sleep_win.rs`・`fps_win.rs`）
   - パッドの十字キー（`pad_extra_win.rs`）
   - メニューからのリプレイの保存（`menu_save_win.rs`）
   - マッチ終了時のメニューの縁取り（`end_outline_win.rs`）
   - リリカの2Pカラーで9面に入ると花映塚が終了する不具合の修正（`lyrica_color_win.rs`）
2. **照合**（`session.rs`・`probe.rs`）: 作業用のスレッドが、読み込まれた先が花映塚1.50aかどうかをチェックし、フック地点の表（`th09_addr.rs`）のすべての地点の期待バイト列を照合します（読むだけです）。
3. **設置**（`hook.rs`・`detour.rs`・`hook_win.rs`）: すべてが合ったときだけ、ゲームのスレッドを止めてフックを書きます。
   1地点でも合わなければ、ここでは1バイトも書かずにやめて、理由をログに書きます。
4. **動作**: 入力の地点のフック（`stub.rs`）が1フレームに1回呼ばれ、ネットワーク対戦・観戦・ゲーム内のメニューの判断（`netplay.rs`・`net_ui.rs`）を進めます。
   設定は`HiganRTool.ini`から読みます（`net_config.rs`）。

## 中身

役割ごとの、主なファイルです。
名前が`_win.rs`で終わるファイルが、Win32・ゲームのメモリ・D3D8に触る層です。
`unsafe`はその層と、`win.rs`・アセンブリの入口（`stub.rs`・`draw.rs`）・テスト用の部品に閉じ込め、1か所ずつ`// SAFETY:`で理由を書いています。
ほかのモジュールは`#![forbid(unsafe_code)]`です。

- **照合と設置**: `th09_addr.rs`（花映塚のアドレスと期待バイト列。この値はここの1か所にだけ置きます）・`sites.rs`・`probe.rs`・`session.rs`・`hook.rs`・`detour.rs`・`hook_win.rs`・`startup_patch.rs`（`DllMain`の中で書き換えるときの共通の手順）・`stub.rs`・`win.rs`。
- **ネットワーク**: `net_udp.rs`（UDPのソケット・受信スレッド・接続してよいアドレスの範囲）・`net_ring.rs`（受信スレッドからゲームのスレッドへの受け渡し）・`net_win.rs`（ゲームのスレッドが相手の入力を待つ処理）・`udp_recv_win.rs`（待つ時間に上限を付けたUDPの受信）・`upnp.rs`・`adapters_win.rs`・`lan_link.rs`・`vpn_snap.rs`（自分のPCが参加しているVPNのネットワークを調べる）・`wire_build_init.rs`（相手と同じビルドかどうかを見分ける値の計算）。
- **対戦**: `netplay.rs`と`netplay/`（入力の地点の判断。delay方式とrollback方式・相手を待つ間の切断）・`net_game.rs`（ゲームのメモリの読み書き）・`net_select.rs`と`net_portrait.rs`（キャラ選択などの画面の同期）・`rollback_play.rs`と`rollback_play_win.rs`と`rollback_layout.rs`と`rollback_resim.rs`と`rollback_win.rs`と`alloc_sites.rs`（rollbackのための状態の保存と再シミュレーション）・`digit_keys.rs`と`digit_keys_win.rs`（Ctrl+数字などのキー）・`shot_key.rs`と`shot_key_win.rs`（ネット対戦の間も自分のPCだけで撮るスクリーンショット）・`end_outline_win.rs`（マッチ終了時のメニューの縁取り）・`match_events.rs`。
- **接続コードとルームサーバー**: `net_code.rs`・`net_code_game.rs`・`clipboard.rs`と`clipboard_win.rs`・`net_room.rs`と`room_win.rs`（WinHTTPのWebSocket）・`list_feed.rs`と`lobby_feed.rs`と`watch_feed.rs`（ルーム名ごとの一覧と観戦の一覧の受信）・`lobby_post.rs`（自分たちの試合を一覧に載せる）。
- **観戦**: `spectate_host.rs`と`spectate_ring.rs`と`spectate_offer.rs`（配信する側）・`spectate_refuse.rs`（2人のどちらかが観戦を許可していないルームマッチで、観戦者に断りを返す）・`spectate_watch.rs`と`spectate_watch/`と`spectate_join.rs`と`spectate_watch_code.rs`（観戦者の側）。
- **ゲーム内のメニューと描画**: `net_ui.rs`と`net_ui/`（メニューのうちゲームのスレッドで動く部分。ステートマシンは`higanr_core::net_menu`）・`overlay.rs`と`overlay_win.rs`（文字の描画）・`draw.rs`・`text_input_win.rs`（文字の入力）・`field_clip.rs`（入力欄のコピーと貼り付け）・`ui_lang.rs`と`ui_lang_win.rs`・`notify_win.rs`（接続したときの音とタスクバーの点滅。ウィンドウを前面には出しません）・`update_check.rs`（遊んでいる間の新しいバージョンのチェック）。
- **ウィンドウと入力機器**: `window_win.rs`（ウィンドウの大きさと位置）・`pad_extra.rs`と`pad_extra_win.rs`（パッドの十字キー）・`split_kb_win.rs`（ローカルの対戦で、キーボード2台を1Pと2Pに分ける）。
- **リプレイ**: `replay_save.rs`と`replay_save_win.rs`（自動保存と印）・`menu_save.rs`と`menu_save_win.rs`（ゲームのメニューから保存したリプレイへ印を足す。長い試合の保存で落ちる不具合も防ぎます）・`replay_watch.rs`と`replay_watch_win.rs`（素の花映塚での再生を見て、照合に使う1行をログに書く）。
- **フレームペーシングと表示**: `pacing.rs`と`pacing_win.rs`（フレームの間隔）・`fps_win.rs`（画面のfpsの表示）・`vsync_answer_win.rs`（フルスクリーンの垂直同期）・`calib_guard_win.rs`と`lost_sleep_win.rs`（フルスクリーンでデバイスが失われたときに落ちるのと、処理が重くなるのを防ぐ）。
- **花映塚の不具合の修正**: `lyrica_color_win.rs`（リリカの2Pカラーの9面）。
- **設定とログ**: `net_config.rs`（`HiganRTool.ini`。誤りのある行は既定値で読みます）・`ini_seed.rs`・`ini_save.rs`・`main_log.rs`・`log_mode.rs`・`names.rs`・`observe.rs`と`record_win.rs`・`net_watch.rs`と`link_log.rs`・`seq_box.rs`（スレッドの間の受け渡し）・`crash_win.rs`と`crash_win/`（落ちたときの記録）・`d3d8_info_win.rs`・`show_text.rs`（ローダーのウィンドウに出す文）。
- **開発用の計測とテスト**: `script_win.rs`と`script_win/`と`scripted.rs`と`script_watch.rs`（開発用の台本でゲームに入力を渡す）・`state_ops.rs`・`menu_watch.rs`と`menu_watch_win.rs`・`ticks.rs`・`ring_read.rs`（リングバッファの読み取り）・`copies.rs`・`feeds.rs`・`shots.rs`と`shot_win.rs`・`trial_summary.rs`・`test_alloc.rs`・`test_dir.rs`・`rollback_testkit.rs`・`spectate_testkit.rs`・`test_code.rs`（テスト用の機械語の置き場）。

## ビルド

```
cargo build --release -p higanrtool_dll
```

32bitの`i686-pc-windows-msvc`向けです（`.cargo/config.toml`で指定しています）。
64bitのDLLは花映塚に読み込めません。

- `dist`フィーチャーは、配布するzipのビルドだけで有効にします。有効にすると、フック地点の表に書いた出典の文字列を成果物に入れず、配布する`HiganRTool.ini`の中身を持ちます。
- テストの一部は、開発用の環境にだけあるデータを読むので、公開リポジトリではビルドされません（`TECHNICAL.md`の「12. ビルドとテスト」）。

## 使っているパッケージ

- `windows-sys`（MIT OR Apache-2.0）: Win32の宣言だけです。有効にしている機能と、それぞれを何に使うかは`Cargo.toml`に書いています。

TLS・WebSocket・HTTPは、Windowsの機能（WinHTTP）をそのまま使います。
