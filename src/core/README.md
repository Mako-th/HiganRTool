# src/core

HiganRToolの中核です（クレート`higanr_core`）。
Win32にもゲームのメモリにも触らない、純粋な処理だけを置いています。
DLL（`src/dll`）・ローダー（`src/loader`）・模擬の対戦相手（`src/peer_sim`）・リプレイ修復ツール（`src/replay_fix`）などが、同じものを使います。

- `#![forbid(unsafe_code)]`で`unsafe`を禁止しています。
- ネットワークから来るバイト列は、すべてここで読みます。
- ゲームのスレッドで呼ぶ部分は、ヒープを確保せず、パニックしないように書いています（`tests/alloc_check.rs`で確保の回数を数えています）。

仕組みの全体は、リポジトリの直下の`TECHNICAL.md`にあります。
各モジュールの細かい決まりは、そのファイルの先頭のコメント（`//!`）に書いています。

## 中身

役割ごとの、主なファイルです。

- **プロトコル**: `wire.rs`（パケットのエンコードとデコード。プロトコルのバージョン`PROTO_VER`もここ）・`auth.rs`（認証タグ）・`seal.rs`（使い捨ての鍵の交換と暗号化）・`handshake.rs`（接続の手順）・`host_pick.rs`（2人のどちらをホストにするか）・`link.rs`（受信したパケットをどのステートマシンへ渡すか。DLLと`peer_sim`が共有）・`liveness.rs`と`pong.rs`（生存確認のPING・PONGと、終わりの通知）。
- **同期**: `frame.rs`（フレーム番号の式）・`lockstep.rs`（delay方式）・`rollback.rs`（rollback方式）・`word_ring.rs`（入力を置くリングバッファ）・`check.rs`（同期チェック）・`selection.rs`と`menu_model.rs`（キャラ選択などの画面の同期）・`match_gate.rs`（対戦の成立）・`delay_pick.rs`と`mode_pick.rs`（ディレイと同期方式の選び方）・`seat_pick.rs`（サイド）・`testnet.rs`（テスト用の2台のモデル）。
- **接続**: `code.rs`と`code_files.rs`（接続コード）・`candidate.rs`（候補のアドレスと経路の選び方）・`stun.rs`・`upnp.rs`・`nat.rs`（ルーターの様子と、接続できなかったときの文）・`guard.rs`（接続してよいアドレスの範囲。既定はloopbackだけ）・`lan_addr.rs`と`lan_proto.rs`と`adapter_pick.rs`（LAN対戦）・`vpn_net.rs`（Radmin VPN・Hamachi・ZeroTierのネットワークの範囲）。
- **ルームサーバーのクライアント**: `room.rs`（ルームマッチ）・`lobby.rs`（ルーム名ごとの一覧）・`room_queue.rs`（ランダムマッチ）・`watch_list.rs`（観戦の一覧）・`room_rejoin.rs`（失敗したときの入り直し）・`spectate_room.rs`（観戦用のルーム）。サーバーの側は`src/server`です。
- **観戦**: `spectate.rs`と`spectate/`（観戦のパケットと、ホストと観戦者のステートマシン）・`spectate_pace.rs`（早送りの速さ）・`spectate_rate.rs`と`rtt_probe.rs`（対戦を遅らせないための送信量の上限）・`bits512.rs`（どの記録が届いたかを表すビット集合）。
- **ゲーム内のメニュー**: `net_menu.rs`と`net_menu/`（メニューのステートマシンと、画面に出す文の表）・`ui_entry.rs`・`ui_layout.rs`・`text_field.rs`（文字の入力欄の共通の処理）・`room_input.rs`・`player_name.rs`・`overlay.rs`（文字を描くための計算）・`status_side.rs`（通信の状態を出す位置）・`end_pick.rs`と`end_outline.rs`（マッチ終了時のメニューを2人が別々に選ぶ処理と、選んでいる項目の縁取り）・`update_notice.rs`（新しいバージョンの知らせ）・`lang.rs`。
- **リプレイ**: `replay.rs`（平文の部分と、HiganRToolの印`HGRT`）・`replay_detail.rs`と`replay_rounds.rs`（印に足すマッチの記録）・`replay_decode.rs`（暗号化と圧縮の部分）・`replay_name.rs`と`replay_name_limit.rs`（自動保存のファイル名のテンプレートと長さの上限）・`autosave.rs`と`save_skip.rs`と`vault.rs`（自動保存）・`replay_menu_path.rs`（メニューから保存したリプレイに印を足してよいかどうか）・`replay_rewrite.rs`（チャージの設定を直したコピーを作る）・`replay_playcheck.rs`と`replay_mark_cmp.rs`と`replay_compare.rs`（照合）・`replay_build.rs`（テスト用の合成のリプレイ）・`ansi.rs`（パスの文字コードの変換）。
- **花映塚のモデル**: `input_model.rs`（入力の展開の規則）・`return_flow.rs`（対戦の後にメニューへ戻る手順）・`pad_dirs.rs`（パッドの十字キー）・`split_kb.rs`（キーボード2台を1Pと2Pに分ける）・`render_reset.rs`・`digest.rs`。ゲームのアドレスの表はここにはなく、`src/dll/src/th09_addr.rs`にあります。
- **花映塚の不具合の修正**: `game_bugs.rs`（直すかどうかの設定）・`sister_faces.rs`（リリカの9面の会話に出る立ち絵）。書き換えるのは`src/dll`です。
- **フックの準備**: `patch.rs`（期待バイト列の照合とdetourの組み立て）・`pe.rs`（PE32のヘッダと、ゲームのバージョンの判定）・`arena.rs`（rollbackのためのアロケータ）・`game_running.rs`（花映塚がすでに動いているかどうか）。
- **フレームペーシング**: `pacing.rs`と`pacing/`・`pacing_hybrid.rs`・`fps_meter.rs`（画面に出すfpsの計算）。
- **設定とログ**: `ini.rs`・`num_text.rs`（数の範囲の読み取り）・`ini_lenient.rs`（誤りのある行だけを捨てて読む）・`ini_edit.rs`・`ini_store.rs`・`ini_upgrade.rs`と`ini_templates/`（更新した後に、`HiganRTool.ini`を新しい形へ合わせて値を引き継ぐ）・`window_size.rs`・`log_cfg.rs`・`log_days.rs`・`log_names.rs`・`log_scrub.rs`（ログに書く前に個人を特定できる文字を伏せる）・`gzlog.rs`・`exception_names.rs`・`d3d8_module.rs`。
- **自動更新**: `update.rs`（署名つきのハッシュ一覧の読み取りと、署名の検証。公開鍵とURLはここの1か所）・`issues.rs`（不具合の報告先）。
- **その他**: `chime.rs`と`chime_lost.rs`と`chime_volume.rs`（知らせの音の合成と音量）・`shot.rs`（スクリーンショットのPNG）・`script.rs`（開発用の台本の読み方。実機の検証に使う定義ファイルの読み方は別のクレート`src/runfile`）。

## 開発用のツール（`src/bin`）

ゲームを動かさずに、ログやリプレイを読むツールです。
配布するzipには入りません。

- `replay_playcheck`: 素の花映塚でリプレイを再生したときのログと、リプレイの印を比べて、元の試合どおりに再生できたかどうかを検証します。
- `replay_mark_cmp`: 同じ対戦を保存した2〜3台のリプレイの印から、ラウンドの記録を並べて比べます。
- `replay_inputs`: リプレイからフレームごとの入力をCSVに書き出します。
- `pacing_sum`: フレームペーシングの記録を集計します。
- `return_obs`: 対戦の後にメニューへ戻る処理が使うアドレスと状態の意味を、実機の記録と照らし合わせます。
- `chime_wav`: 知らせの音をWAVに書き出します。

## ビルドとテスト

```
cargo build --release -p higanr_core
cargo test -p higanr_core
```

Win32に依存しないので、Windows以外でも`cargo test`できます。
リプレイとログを読むテストは、合成のデータだけを使います。
開発用の環境にだけあるデータを読むテストは、公開リポジトリには入っていません（`TECHNICAL.md`の「12. ビルドとテスト」）。

## 使っているパッケージ

- `hmac`・`sha2`・`hkdf`・`chacha20poly1305`（RustCrypto。MIT OR Apache-2.0）: 認証タグ・鍵の導出・暗号化。
- `x25519-dalek`・`ed25519-dalek`（BSD-3-Clause）: 使い捨ての鍵の交換と、更新ファイルのハッシュ一覧に付いた署名の検証。
- `flate2`（MIT OR Apache-2.0）: 大きなログのgzip。
- `png`（MIT OR Apache-2.0）: スクリーンショット。
- `encoding_rs`（(Apache-2.0 OR MIT) AND BSD-3-Clause）: `HiganRTool.ini`とファイル名のShift_JIS。

暗号は自作していません。
