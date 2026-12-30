//! OSのUIの言語を読む。画面の言語の既定を決めるために起動時に1回だけ呼ぶ。OSの設定は変えない。

/// 今のユーザーのUIの言語（LANGID）。
pub fn os_ui_langid() -> u16 {
    // SAFETY: 引数も出力用のポインタもない。ユーザーの設定を読んでLANGIDを返すだけ（失敗すると0が返ると推定）。
    unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_os_language_call_returns_a_nonzero_langid() {
        // 値は環境によって違うので0でないことだけを見る。0は言語がない値（失敗と推定）。
        assert_ne!(os_ui_langid(), 0);
    }
}
