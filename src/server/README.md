# src/server

ルームサーバーです。
Cloudflare WorkersとDurable Objectで動く、TypeScriptの小さなサーバーです。
公開しているHiganRToolは、このサーバーをデプロイしたものを使います。

受け持つのは、相手を見つけるまでのことと、更新ファイルの案内だけです。

- **ルームマッチ**: 2人の間で接続コードを1往復だけ受け渡します。その後の通信は2人のPCの間で直接行います。ルームへの接続は、ルームを使用中にしておくために試合の間も保ちます。
- **ルーム名ごとの一覧**: 同じルーム名を入れた人に、待機中の人と試合中のペアを見せます。待機中の人を選ぶと対戦し、試合中のペアを選ぶと観戦します。
- **ランダムマッチ**: 待っている人を来た順に2人ずつ組にし、推測できないルーム名を2人へ返します。その後はルームマッチと同じです。
- **観戦の一覧**: 進行中のランダムマッチを観戦者に見せます。
- **席のチケット**: 対戦が成立した2人に渡します。観戦用のルームにホストとして入るときと、試合を一覧に載せるときに使います。
- **観戦の断り**: 観戦を許可していないホストは、観戦用のルームで`refuse`を送ります。ルームに残り、入ってくる観戦者を`refused`（4403）で閉じ続けます。
- **自動更新**: ローダーが起動の前に取りに来る署名つきのハッシュ一覧を返します。更新ファイルは、配布している場所（GitHubのReleasesの最新）へリダイレクトします。

試合の通信はこのサーバーを通りません。
接続コードをコピーして渡す接続は、サーバーなしで動きます。
エンドポイントと、記録しないものは、リポジトリの直下の`TECHNICAL.md`の「6. ルームサーバー」にあります。

## 中身

- `src/index.ts`: 入口のWorkerです。パス・バージョン・ルーム名の文字・WebSocketかどうか・接続の回数をチェックし、それぞれのDurable Objectへ渡します。
- `src/room.ts`: ルーム（1つのルームが1つのDurable Object）。役割（host / guest）・接続コードの受け渡し・観戦の断り・期限・相手の切断。
- `src/lobby.ts`: ルーム名ごとの一覧（ビルドの識別とルーム名の組み合わせごとに1つ）。
- `src/random_queue.ts`: ランダムマッチのキュー（ビルドの識別ごとに1つ）。
- `src/watch_list.ts`: 観戦の一覧（ビルドの識別ごとに1つ）。
- `src/ws_util.ts`: `lobby.ts`と`watch_list.ts`が共有するWebSocketの関数。
- `src/ticket.ts`: 席のチケットの作成と検証。
- `src/connect_limiter.ts`: IPアドレス（IPv6は/64）ごとに接続の回数を数えます。前段にCloudflareのRate Limitingも置いています。
- `src/update.ts`: ハッシュ一覧の返答と、更新ファイルのリダイレクト。
- `src/rules.ts`: 文字・長さ・期限・閉じる番号・回数の数え方などの決まりと、届いたメッセージの読み方（Workersの機能を使わない純粋な部分）。
- `src/env.d.ts`: 秘密の値（`SEAT_KEY`）の型。
- `test/`: テストです（vitest。Workersの実行環境の中で、本物のWebSocketを使います）。
- `wrangler.jsonc`: Workerの設定です（Durable Objectのバインディング・回数の制限・更新ファイルの配布場所）。

状態はWebSocketのattachmentに置いています。
ストレージに書くのは、接続の回数の記録と期限のアラームだけです。

## 動かし方（ローカル）

Node.js 22.19以上が必要です。

```
npm --prefix src/server ci             # 初回と、パッケージを更新したとき
npm --prefix src/server test           # テスト
npm --prefix src/server run dev        # ローカルで動かす（http://127.0.0.1:8787）
npm --prefix src/server run types      # エディターが使う型の定義（worker-configuration.d.ts）を作る
```

- テストは外へ接続しません。
- `test/fixture.test.ts`は、Rustの側と共有する見本のファイル（`tests/fixtures/room/`）を読み、両方の決まりが一致することを検証します。
- `wrangler.jsonc`の`"send_metrics": false`で、wrangler自身の利用状況の送信を切っています。
- 観戦を使うには、秘密の値`SEAT_KEY`（32文字以上）を`wrangler secret put SEAT_KEY`で登録します。登録しなくても対戦はできますが、観戦はできません。

## 使っているパッケージ

どれも開発用（テストとローカルの実行）で、デプロイするWorkerには入りません。
Workerに入るのは`src/`のファイルだけで、外のパッケージは使っていません。
バージョンは`package.json`にあります。

- `wrangler`（MIT OR Apache-2.0）: Workersの開発・ローカルの実行・デプロイのツール。
- `vitest`（MIT）: テストの実行。
- `@cloudflare/vitest-plugin`（MIT）: vitestのテストを、Workersの実行環境の中で動かします。

これらが使うパッケージの中に、LGPL-3.0-or-later（`@img/sharp-*`）とMPL-2.0（`lightningcss*`）のものがあります。
どちらも開発用で、配布するもの（Worker・DLL・exe）には入りません。
GPLのものはありません。
