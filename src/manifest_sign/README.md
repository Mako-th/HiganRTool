# src/manifest_sign

自動更新で配布するファイルのハッシュ一覧（マニフェスト）に署名するツールです（クレート`higanr_manifest_sign`。成果物は`manifest_sign.exe`）。
配布する側だけが使い、配布するzipには入りません。

```text
manifest_sign keygen --key <秘密鍵のファイル>     鍵を作ります（既にあれば断ります）。公開鍵を表示します。
manifest_sign pubkey --key <秘密鍵のファイル>     公開鍵を表示します。
manifest_sign sign   --key <秘密鍵のファイル> --in <署名なしの一覧> --out <署名つきの一覧>
manifest_sign verify --pub <公開鍵の16進> --in <署名つきの一覧>
```

- 署名はEd25519です。一覧の形と検証のしかたは`higanr_core::update`にあります。
- 秘密鍵のファイルは、gitで追跡しない場所に置いてください。リポジトリの中で`.gitignore`に入っていない場所と、`dist`フォルダの下では、読むのも書くのも断ります。
- 配布するexeが信頼する公開鍵は、`src/core/src/update.rs`の`UPDATE_PUBLIC_KEY_HEX`の1か所に書きます。
- exeの名前に`update`や`setup`を使いません（Windowsがインストーラーとみなして、管理者の権限を求めることがあるためです）。

## 配布の手順

1. 配布物を作るときに、zipと一緒に、更新で置き換えるファイルと署名なしの一覧（`manifest.unsigned.txt`）を作ります。
2. `sign`で、署名つきの一覧`manifest.txt`を作ります。
3. `manifest.txt`と置き換えるファイルを、GitHubのReleasesの最新に載せます。
4. ルームサーバーの`/update/manifest`が一覧を返し、`/update/files/<名前>`がファイルへリダイレクトします（`src/server/src/update.ts`）。

## 使っているパッケージ

- `ed25519-dalek`（BSD-3-Clause）: 署名。
- `getrandom`（MIT OR Apache-2.0）: 鍵の種にする乱数。
