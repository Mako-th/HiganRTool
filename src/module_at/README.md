# src/module_at

クレート`higanr_module_at`。アドレスを含むモジュール（exeかDLL）のファイル名と、モジュールの先頭からの位置（RVA）を調べる部品です。
`src/loader`のHiganRTool.exeと`src/dll`のHiganRTool.dllの両方が、落ちたときの記録に使います（`unsafe`が要るので`src/core`には置けません）。

- 例外で壊れたプロセスの中で走るので、ヒープを確保せず、ローダーロックを取ることがある`GetModuleFileNameW`も使いません。
- 返すのはファイル名だけです。フォルダはユーザー名を含むことがあるので入れません。

テスト: `cargo test -p higanr_module_at`。
