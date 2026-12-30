# src/prng_shim

クレート`higanr_prng_shim`。古いWineでも、HiganRTool.exeとHiganRTool.dllが動くようにする部品です。

Rustの標準ライブラリは、`HashMap`の乱数の種を作るときに`bcryptprimitives.dll`の`ProcessPrng`を通常のimportで呼びます。
古いWineには、このDLLがないもの・`ProcessPrng`がないもの・スタブ（呼ぶと中断する、中身のない関数）だけのものがあり、そのままではexeとDLLが動き出す前後に落ちます。
`src/loader`と`src/dll`の両方が使います（`unsafe`が要るので`src/core`には置けません）。

- 各クレートの`build.rs`が`/DELAYLOAD:`（DLLの名前は`PRNG_DLL`）と`delayimp.lib`をリンカーに渡し、DLLの読み込みを`ProcessPrng`の最初の呼び出しまで遅らせます。
- DLLを読み込めないときと関数がないときは、遅延読み込みの失敗のフック（`__pfnDliFailureHook2`）が、代わりの関数`process_prng_fallback`に差し替えます。
- スタブだけのときは`GetProcAddress`が成功し、失敗のフックが呼ばれません。そのためWineの上でだけ、通知のフック（`__pfnDliNotifyHook2`）が先に差し替えます。
- `process_prng_fallback`は、`advapi32.dll`の`SystemFunction036`（RtlGenRandom）で乱数を取得します。取得できないときだけ、暗号用でない乱数で代用します。この種は`HashMap`のためだけに使い、暗号の鍵には使いません。
- フックの変数は、使う側のクレートの中に`install_delay_load_hook!`で置きます（リンカーが確実に自分の定義を選ぶため）。置けているかどうかは`assert_delay_load_hooks_installed!`でテストします。

Windowsでは本物の`ProcessPrng`を使います。

テスト: `cargo test -p higanr_prng_shim`。
判定の単体テストと、本物の遅延読み込みを使うテスト（`tests/delay_load.rs`）があります。
後者は、DLLがない・関数がない・関数があってWineの上・関数があってWineでない、の4つの場合を検証します。
