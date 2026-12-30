# src/http_win

クレート`higanr_http_win`。WinHTTPでGETを1回行う部品です。
`src/loader`のHiganRTool.exe（起動前の更新のハッシュ一覧とファイルの取得）と`src/dll`のHiganRTool.dll（遊んでいる間の新しいバージョンのチェック）の両方が使います（`unsafe`が要るので`src/core`には置けません）。

- OSのTLSとプロキシの設定をそのまま使います。HTTPのパッケージは使いません。
- 302のリダイレクト先はWinHTTPが取得します（httpsからhttpへのリダイレクトは断ります）。
- 本文は`max`バイトまでです。`Content-Length`と受信した長さが違えば`Truncated`を返します。
- タイムアウトは`Timeouts`の4つ（名前解決・接続・送信・受信）です。全体のタイムアウトは呼び出し側が決めます。
- ハッシュ一覧の読み取りと署名の検証は`higanr_core::update`が行い、ここは通信だけを受け持ちます。
