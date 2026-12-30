//! 不具合の報告先のURL（公開用リポジトリのIssues）。
//! 画面の文はURLを直接書いている。文のURLがこの定数と同じかどうかを文の側の検査で見る。

pub const ISSUES_URL: &str = "https://github.com/Mako-th/HiganRTool/issues";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_url_points_at_the_public_repository_issues() {
        assert_eq!(ISSUES_URL, "https://github.com/Mako-th/HiganRTool/issues");
        assert!(
            !ISSUES_URL.contains("-dev"),
            "開発用のリポジトリを指している"
        );
    }
}
