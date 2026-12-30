//! ネット対戦の後に「リプレイを保存して終了」を選んだときにゲーム自身の保存の画面を飛ばしてタイトルへ戻す。
//! 対戦した人のリプレイは自動保存が済んでいて、観戦者には保存の画面を出さないため。
//!
//! ゲームには「何も保存せずにタイトルへ戻る」分岐が元からあるので、それを使う。ゲームのコードは書き換えない。
//! 1. 「保存して終了」が決まったtickにグローバル状態ワード`0x4A7EC4`のbit13を1にする（`mark`）。このビットは「Storyでコンティニューしたかどうか」
//! 2. ゲームは保存の画面の最初のフレームでbit13を見て、1ならタイトルへ移る（`0x00429B5E`）
//! 3. タイトルに着いたらbit13を0に戻す（`Watch`と`clear`）
//!
//! 0に戻し損ねても、メニューから新しく始めればゲームが0にする（`0x0041B062`）。
//! その処理を通らないのは場面の要求が3・10・12のとき。そのまま保存の画面へ来ると、保存できずにタイトルへ戻ってしまう。
//! アドレスと期待するバイト列はDLLの`th09_addr`が持つ。
#![forbid(unsafe_code)]

// MainMenuの画面の番号（`[0x4AC8C0]`の先の`+0x1B228`、u32）。
pub const SCREEN_TITLE: u32 = 1;
/// マッチの後に最初に通る画面。処理は`0x0042929C`。
pub const SCREEN_AFTER_MATCH: u32 = 14;
/// リプレイの保存の画面。Matchモードなら画面14からここへ移る（`0x004295C1`）。処理は`0x00429662`。
pub const SCREEN_SAVE: u32 = 15;

/// 分岐のバイト列を読むバッファの大きさ。
pub const SITE_MAX: usize = 16;

/// `mark`と`clear`が読み書きするゲームのメモリ。本物は`script_win`。検査は偽物を使う。ゲームのスレッドで走るので確保もパニックもしない。
pub trait SkipMem {
    /// 分岐のバイト列を`out`へ読む。戻り値: 読めたかどうか
    fn read_site(&mut self, out: &mut [u8]) -> bool;
    fn read_state(&mut self) -> Option<u32>;
    fn write_state(&mut self, v: u32) -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refuse {
    /// このマッチは自動保存をしていない。飛ばすとリプレイが残らないのでいつもの保存の画面を出す。
    NotSaved,
    SiteUnreadable,
    /// 分岐のバイト列が期待と違う。別のバージョンのexeか、ほかのツールが書き換えている。
    SiteMismatch,
    /// 分岐が見る場所とこれから書く場所が違う。書いても画面は飛ばない。
    SiteTarget,
    StateUnreadable,
    WriteFailed,
}

impl Refuse {
    pub const ALL: [Refuse; 6] = [
        Refuse::NotSaved,
        Refuse::SiteUnreadable,
        Refuse::SiteMismatch,
        Refuse::SiteTarget,
        Refuse::StateUnreadable,
        Refuse::WriteFailed,
    ];

    pub fn text(self) -> &'static str {
        match self {
            Refuse::NotSaved => "このマッチの自動保存が保存関数を呼んでいない",
            Refuse::SiteUnreadable => "分岐のバイト列が読めない",
            Refuse::SiteMismatch => "分岐のバイト列が期待と違う",
            Refuse::SiteTarget => "分岐が見るアドレス・ビットが書くワードと違う",
            Refuse::StateUnreadable => "グローバル状態のワードが読めない",
            Refuse::WriteFailed => "グローバル状態のワードを書けなかった",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Player,
    /// 観戦者。対戦のホストの操作に従って「保存して終了」になった。
    Watcher,
}

/// 保存の画面を飛ばしてよいかどうか（`mark`の`saved`に渡す）。
/// - 対戦した人: このマッチを自動保存したときだけ飛ばす
/// - 観戦者: いつも飛ばす
pub fn may_skip(side: Side, saved_this_seg: bool) -> bool {
    match side {
        Side::Player => saved_this_seg,
        Side::Watcher => true,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marked {
    Set,
    /// bit13は元から1だった。ゲームが1にしたものなので後で0に戻さない。保存の画面は飛ぶ。
    AlreadySet,
    /// 何も書いていない。いつもの保存の画面が出る。
    Refused(Refuse),
}

/// 分岐の命令がアドレス`state_at`のワードのビット`bit`を見ているかどうか。
/// 期待するバイト列と書くアドレスは別々の定数なので、食い違っていないかを書く前に調べる。
/// 命令の形は`F6 05 <アドレス4バイト> <即値1バイト>`（1バイトを読んで即値とANDを取る）。
/// 1.50aではアドレスが`0x4A7EC5`、即値が`0x20`。`0x4A7EC4`のワードで見るとbit13になる。
pub fn site_reads_bit(site: &[u8], state_at: u32, bit: u32) -> bool {
    // `05`は「32ビットの絶対アドレスを読む」の意味。
    let [0xF6, 0x05, a0, a1, a2, a3, imm, ..] = *site else {
        return false;
    };
    let off = u32::from_le_bytes([a0, a1, a2, a3]).wrapping_sub(state_at);
    off < 4 && u32::from(imm) << (8 * off) == bit
}

/// bit13を1にする。「保存して終了」が決まったtickに1回だけ呼ぶ。
/// 分岐のバイト列が`site`と違うか別の場所を見ていれば何も書かない。
/// `saved`: `may_skip`の戻り値 / `site`: 分岐の期待するバイト列
pub fn mark(m: &mut dyn SkipMem, saved: bool, site: &[u8], state_at: u32, bit: u32) -> Marked {
    if !saved {
        return Marked::Refused(Refuse::NotSaved);
    }
    let mut buf = [0u8; SITE_MAX];
    let Some(got) = buf.get_mut(..site.len()) else {
        // 期待するバイト列がバッファより長い。定数の誤りなので何も書かない。
        return Marked::Refused(Refuse::SiteUnreadable);
    };
    if site.is_empty() || !m.read_site(got) {
        return Marked::Refused(Refuse::SiteUnreadable);
    }
    if got != site {
        return Marked::Refused(Refuse::SiteMismatch);
    }
    if !site_reads_bit(site, state_at, bit) {
        return Marked::Refused(Refuse::SiteTarget);
    }
    let Some(word) = m.read_state() else {
        return Marked::Refused(Refuse::StateUnreadable);
    };
    if word & bit != 0 {
        return Marked::AlreadySet;
    }
    if !m.write_state(word | bit) {
        return Marked::Refused(Refuse::WriteFailed);
    }
    Marked::Set
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Watch {
    #[default]
    Idle,
    /// bit13を1にした。まだマッチの場面にいる。
    Leaving,
    /// マッチの場面を出た。画面14も15もまだ見ていない。
    Away,
    /// 画面14か15を見た。次にタイトルへ着いたらbit13を0に戻す。
    Passed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clear {
    Title,
    /// タイトルを見ないまま次のマッチに入った。
    MatchAgain,
}

impl Watch {
    /// 監視を始める。bit13を1にしたのがこのツールのときだけ。
    pub fn after(m: Marked) -> Watch {
        match m {
            Marked::Set => Watch::Leaving,
            Marked::AlreadySet | Marked::Refused(_) => Watch::Idle,
        }
    }

    /// 1 tickに1回呼ぶ。bit13を0に戻すときが来たら理由を返す。
    /// `in_match`: 今の場面がマッチかどうか / `screen`: MainMenuの画面の番号（読めなければ`None`）
    ///
    /// タイトルは画面14か15を見た後だけ信じる。
    /// メニューに戻った最初のtickは解放済みの古いMainMenuを読んで「タイトル」と見えることがあるため。
    /// タイトルを見逃したら次のマッチに入ったときに0に戻す。
    pub fn step(self, in_match: bool, screen: Option<u32>) -> (Watch, Option<Clear>) {
        match self {
            Watch::Idle => (Watch::Idle, None),
            Watch::Leaving if in_match => (Watch::Leaving, None),
            Watch::Leaving | Watch::Away | Watch::Passed if in_match => {
                (self, Some(Clear::MatchAgain))
            }
            Watch::Leaving | Watch::Away => match screen {
                Some(SCREEN_AFTER_MATCH | SCREEN_SAVE) => (Watch::Passed, None),
                _ => (Watch::Away, None),
            },
            Watch::Passed => match screen {
                Some(SCREEN_TITLE) => (Watch::Passed, Some(Clear::Title)),
                _ => (Watch::Passed, None),
            },
        }
    }
}

/// bit13を0に戻す。戻り値: 0になったかどうか。falseなら次のtickにもう一度呼ぶ。
pub fn clear(m: &mut dyn SkipMem, bit: u32) -> bool {
    let Some(word) = m.read_state() else {
        return false;
    };
    if word & bit == 0 {
        return true;
    }
    m.write_state(word & !bit)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SITE: [u8; 9] = [0xF6, 0x05, 0xC5, 0x7E, 0x4A, 0x00, 0x20, 0x74, 0x13];
    const BIT: u32 = 0x2000;
    /// グローバル状態ワードのアドレス（`th09_addr::GLOBAL_STATE`。`SITE`の`testb`に埋まった`0x4A7EC5`の1つ前）。
    const AT: u32 = 0x004A_7EC4;

    struct Mem {
        site: Option<Vec<u8>>,
        state: Option<u32>,
        writable: bool,
        writes: Vec<u32>,
    }

    impl Mem {
        fn good() -> Mem {
            Mem {
                site: Some(SITE.to_vec()),
                // 関係のない上のビットを生のMatchの値に足し、書き戻しで他のビットを落とさないかを見る。
                state: Some(0x0001_0804),
                writable: true,
                writes: Vec::new(),
            }
        }
    }

    impl SkipMem for Mem {
        fn read_site(&mut self, out: &mut [u8]) -> bool {
            match &self.site {
                Some(s) if s.len() >= out.len() => {
                    out.copy_from_slice(&s[..out.len()]);
                    true
                }
                _ => false,
            }
        }
        fn read_state(&mut self) -> Option<u32> {
            self.state
        }
        fn write_state(&mut self, v: u32) -> bool {
            if !self.writable {
                return false;
            }
            self.writes.push(v);
            self.state = Some(v);
            true
        }
    }

    #[test]
    fn marks_only_the_bit_when_saved_and_the_site_matches() {
        let mut m = Mem::good();
        assert_eq!(mark(&mut m, true, &SITE, AT, BIT), Marked::Set);
        assert_eq!(m.writes, vec![0x0001_2804]);
        let mut m = Mem::good();
        m.state = Some(0x0000_2004);
        assert_eq!(mark(&mut m, true, &SITE, AT, BIT), Marked::AlreadySet);
        assert!(m.writes.is_empty());
        assert_eq!(Watch::after(Marked::AlreadySet), Watch::Idle);
        assert_eq!(Watch::after(Marked::Set), Watch::Leaving);
    }

    #[test]
    fn a_watcher_skips_the_save_screen_even_without_an_autosave_but_a_player_does_not() {
        assert!(!may_skip(Side::Player, false));
        assert!(may_skip(Side::Player, true));
        assert!(may_skip(Side::Watcher, false));
        assert!(may_skip(Side::Watcher, true));
        let mut m = Mem::good();
        assert_eq!(
            mark(&mut m, may_skip(Side::Player, false), &SITE, AT, BIT),
            Marked::Refused(Refuse::NotSaved)
        );
        assert!(m.writes.is_empty(), "呼んでいない対戦者の試合で書いた");
        let mut m = Mem::good();
        assert_eq!(
            mark(&mut m, may_skip(Side::Watcher, false), &SITE, AT, BIT),
            Marked::Set
        );
        assert_eq!(m.writes, vec![0x0001_2804], "観戦者で立てない");
        // 観戦者でも分岐の照合は外さない。
        let mut m = Mem::good();
        let mut s = SITE.to_vec();
        s[0] ^= 0x01;
        m.site = Some(s);
        assert_eq!(
            mark(&mut m, may_skip(Side::Watcher, false), &SITE, AT, BIT),
            Marked::Refused(Refuse::SiteMismatch)
        );
        assert!(m.writes.is_empty());
    }

    #[test]
    fn refuses_without_writing() {
        let mut m = Mem::good();
        assert_eq!(
            mark(&mut m, false, &SITE, AT, BIT),
            Marked::Refused(Refuse::NotSaved)
        );
        assert!(m.writes.is_empty());
        for i in 0..SITE.len() {
            let mut m = Mem::good();
            let mut s = SITE.to_vec();
            s[i] ^= 0x01;
            m.site = Some(s);
            assert_eq!(
                mark(&mut m, true, &SITE, AT, BIT),
                Marked::Refused(Refuse::SiteMismatch),
                "位置 {i}"
            );
            assert!(m.writes.is_empty(), "位置 {i} で書いた");
        }
        let mut m = Mem::good();
        m.site = None;
        assert_eq!(
            mark(&mut m, true, &SITE, AT, BIT),
            Marked::Refused(Refuse::SiteUnreadable)
        );
        let mut m = Mem::good();
        m.site = Some(SITE[..8].to_vec());
        assert_eq!(
            mark(&mut m, true, &SITE, AT, BIT),
            Marked::Refused(Refuse::SiteUnreadable)
        );
        let mut m = Mem::good();
        assert_eq!(
            mark(&mut m, true, &[], AT, BIT),
            Marked::Refused(Refuse::SiteUnreadable)
        );
        let mut m = Mem::good();
        m.state = None;
        assert_eq!(
            mark(&mut m, true, &SITE, AT, BIT),
            Marked::Refused(Refuse::StateUnreadable)
        );
        assert!(m.writes.is_empty());
        let mut m = Mem::good();
        m.writable = false;
        assert_eq!(
            mark(&mut m, true, &SITE, AT, BIT),
            Marked::Refused(Refuse::WriteFailed)
        );
        for r in Refuse::ALL {
            assert_eq!(Watch::after(Marked::Refused(r)), Watch::Idle);
        }
    }

    #[test]
    fn refuses_when_the_site_does_not_read_the_word_it_would_write() {
        for (at, bit) in [
            (AT + 1, BIT),
            (AT - 1, BIT),
            (AT + 4, BIT),
            (AT - 4, BIT),
            (0, BIT),
            (AT, 0x20),
            (AT, 0x0020_0000),
        ] {
            let mut m = Mem::good();
            assert_eq!(
                mark(&mut m, true, &SITE, at, bit),
                Marked::Refused(Refuse::SiteTarget),
                "アドレス {at:#x} ビット {bit:#x}"
            );
            assert!(
                m.writes.is_empty(),
                "アドレス {at:#x} ビット {bit:#x} で書いた"
            );
        }
        // 照合する期待バイト列が`testb $imm8, abs32`でない（表の誤り）: 合っていても書かない。
        let mut other = SITE;
        other[1] = 0x04;
        let mut m = Mem::good();
        m.site = Some(other.to_vec());
        assert_eq!(
            mark(&mut m, true, &other, AT, BIT),
            Marked::Refused(Refuse::SiteTarget)
        );
        assert!(m.writes.is_empty());
        // ワードの他のバイトを見る分岐ならそのバイトへずらした即値で合う（ずらし方の式そのものを見る）。
        let mut b3 = SITE;
        b3[2..6].copy_from_slice(&(AT + 3).to_le_bytes());
        assert!(site_reads_bit(&b3, AT, 0x2000_0000));
        assert!(!site_reads_bit(&b3, AT, BIT));
        assert!(site_reads_bit(&SITE, AT, BIT));
        assert!(!site_reads_bit(&SITE[..6], AT, BIT), "即値の無い短い列");
    }

    #[test]
    fn watch_clears_after_the_save_screen_or_on_the_next_match() {
        let mut w = Watch::after(Marked::Set);
        let path = [
            (true, None, None),
            (false, Some(SCREEN_TITLE), None), // 前のMainMenuの残りを読んだ形。
            (false, Some(SCREEN_AFTER_MATCH), None),
            (false, Some(SCREEN_AFTER_MATCH), None),
            (false, None, None),
            (false, Some(SCREEN_SAVE), None),
            (false, Some(SCREEN_TITLE), Some(Clear::Title)),
        ];
        for (i, (in_match, screen, want)) in path.into_iter().enumerate() {
            let (next, c) = w.step(in_match, screen);
            assert_eq!(c, want, "手 {i}");
            w = next;
        }
        let mut w = Watch::Leaving;
        for (s, want) in [
            (SCREEN_AFTER_MATCH, None),
            (SCREEN_TITLE, Some(Clear::Title)),
        ] {
            let (n, c) = w.step(false, Some(s));
            assert_eq!(c, want);
            w = n;
        }
        // タイトルを見ないまま場面2へ入り直した: 落とす。立てたtickの場面2では落とさない。
        let (w, c) = Watch::Leaving.step(true, None);
        assert_eq!((w, c), (Watch::Leaving, None));
        let (w, c) = w.step(false, None);
        assert_eq!((w, c), (Watch::Away, None));
        assert_eq!(w.step(true, None).1, Some(Clear::MatchAgain));
        assert_eq!(Watch::Passed.step(true, None).1, Some(Clear::MatchAgain));
        for (m, s) in [(true, None), (false, Some(SCREEN_TITLE))] {
            assert_eq!(Watch::Idle.step(m, s), (Watch::Idle, None));
        }
    }

    #[test]
    fn clear_drops_only_the_bit() {
        let mut m = Mem::good();
        m.state = Some(0x0001_2804);
        assert!(clear(&mut m, BIT));
        assert_eq!(m.writes, vec![0x0001_0804]);
        let mut m = Mem::good();
        assert!(clear(&mut m, BIT));
        assert!(m.writes.is_empty(), "落ちているのに書いた");
        let mut m = Mem::good();
        m.state = None;
        assert!(!clear(&mut m, BIT));
        let mut m = Mem::good();
        m.state = Some(0x2000);
        m.writable = false;
        assert!(!clear(&mut m, BIT));
    }
}
