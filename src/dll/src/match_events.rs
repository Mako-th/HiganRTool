//! マッチの始まりと終わりを本ログに1行ずつ書く。簡潔なログにもマッチごとの節目を残すため。
//! 読み取りのスレッドが1秒ごとにネットワークの数（`NetSnapshot`）を`MatchWatch::step`に渡す。
//! - 始まり: 始まったマッチの数が増えたとき
//! - 終わり: マッチの最中の段階（`Phase::Lockstep`）を出たとき
//!
//! 「N マッチ目が始まりました」には必ず同じ番号の「N マッチ目が終わりました」を対応させる。
//! 1秒ごとに見るので段階を出た所を見られないことがある。次のときは理由を付けて終わりを書く。
//! - 次のマッチがもう始まっていた
//! - 接続が終わった
//! - 接続が替わった
#![forbid(unsafe_code)]

use crate::net_watch::{NetSnapshot, phase_code};
use crate::netplay::Phase;
use crate::trial_summary::{N_END, end_item};

#[derive(Debug, Default)]
pub struct MatchWatch {
    /// 前の秒までに始まりを書いたマッチの数。この接続の中の番号になる。接続が替わったら0から数え直す。
    segs: u32,
    /// 始まりを書いて終わりをまだ書いていないマッチがあるかどうか。あればその番号は`segs`。
    open: bool,
    /// そのマッチで`Phase::Lockstep`を見たかどうか。見る前に段階が変わっても終わりとみなさない。
    seen_lockstep: bool,
    /// 前の秒の`NetSnapshot::link_started_ms`（セッションを作った時刻）。変わったら新しい接続。
    link: u32,
    /// 観戦者の実行で今のマッチの対戦する2人の同期方式とディレイを行に出したかどうか。
    peer_shown: bool,
    /// 前の秒の時点でのこの接続の合計（使ったフレーム, stall, CHECKの一致）。
    /// 見逃した終わりの行にはこの値を書く。今の秒の値には次のマッチや新しい接続の分が入っている。
    last: (u32, u32, u32),
}

/// 観戦者の実行で対戦する2人の同期方式とディレイの文を作る。観戦の流れでまだ受けていなければ`None`。
fn peer_text(snap: &NetSnapshot) -> Option<String> {
    let p = snap.peer.filter(|_| snap.watcher)?;
    Some(if p.rollback.is_some() {
        format!("対戦する2人: rollback・delay {}", p.latency)
    } else {
        format!("対戦する2人: delay 方式 {}", p.latency)
    })
}

impl MatchWatch {
    /// マッチの終わりの行を作る。
    /// `why`: 段階を出たのを見て終えたのではないときの理由 / `totals`: この接続の合計（並びは`last`と同じ） / `k`: 計測の経過秒
    fn close(&mut self, why: Option<&str>, totals: (u32, u32, u32), k: u32) -> String {
        self.open = false;
        let why = why.map_or(String::new(), |w| format!("{w}。"));
        format!(
            "マッチ: {} マッチ目が終わりました（{why}この接続の合計: 使ったフレーム {}・stall {}・CHECK の一致 {}、{k} 秒の時点）",
            self.segs, totals.0, totals.1, totals.2
        )
    }

    /// 1秒ごとに呼ぶ。`k`は計測の経過秒。戻り値: 書く行。
    pub fn step(&mut self, snap: &NetSnapshot, k: u32) -> Vec<String> {
        let mut lines = Vec::new();
        // ネットワークの数は接続ごとに0から数え直す。セッションを作った時刻が変わったか、数が減ったら新しい接続とみなす。
        // 数だけでは次の接続の最初のマッチがもう始まっていて前と同じ数になったときに見落とす。
        if snap.link_started_ms != self.link || snap.segs_started < self.segs {
            if self.open {
                lines.push(self.close(Some("接続が替わるまで終わりを見なかった"), self.last, k));
            }
            self.link = snap.link_started_ms;
            self.segs = 0;
            self.seen_lockstep = false;
            self.peer_shown = false;
        }
        while self.segs < snap.segs_started {
            if self.open {
                lines.push(self.close(
                    Some("次のマッチが始まるまで終わりを見なかった"),
                    self.last,
                    k,
                ));
            }
            self.segs += 1;
            self.open = true;
            self.seen_lockstep = false;
            self.peer_shown = false;
            let what = if snap.watcher {
                // 観戦者の実行では`delay`と`rollback`に値が入らない。対戦する2人の値は観戦の流れで受けていれば出す。
                match peer_text(snap) {
                    Some(t) => {
                        self.peer_shown = true;
                        format!("観戦・{t}")
                    }
                    None => "観戦".to_string(),
                }
            } else {
                format!(
                    "{}・ディレイ {}",
                    if snap.rollback {
                        "rollback"
                    } else {
                        "delay 方式"
                    },
                    snap.delay
                )
            };
            lines.push(format!(
                "マッチ: {} マッチ目が始まりました（{what}、{k} 秒の時点）",
                self.segs
            ));
        }
        let now_in_match = snap.phase == phase_code(Phase::Lockstep);
        if now_in_match
            && !self.peer_shown
            && let Some(t) = peer_text(snap)
        {
            self.peer_shown = true;
            lines.push(format!("マッチ: {t}（{k} 秒の時点）"));
        }
        let totals = (snap.played, snap.stalls, snap.check_matches);
        // 接続が終わった秒は理由（中断・相手が切った・自分から終えたなど）を付けて閉じる。`Phase::Lockstep`を一度も見ないまま終わったマッチもここで閉じる。
        if self.open && snap.link_ended() {
            let reason = end_item(N_END, snap.end, snap.end_detail).text;
            lines.push(self.close(Some(&format!("接続が終わったため（{reason}）")), totals, k));
        } else if self.open && self.seen_lockstep && !now_in_match {
            lines.push(self.close(None, totals, k));
        }
        self.seen_lockstep = self.open && (self.seen_lockstep || now_in_match);
        self.last = totals;
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use higanr_core::net_menu::PeerStats;

    fn snap(segs: u32, phase: u32) -> NetSnapshot {
        NetSnapshot {
            segs_started: segs,
            phase,
            played: 100 * segs,
            ..NetSnapshot::default()
        }
    }

    #[test]
    fn a_new_link_with_the_same_match_count_still_reports_its_first_match() {
        let mut w = MatchWatch::default();
        let on = |link: u32, segs: u32, phase: u32| NetSnapshot {
            link_started_ms: link,
            ..snap(segs, phase)
        };
        w.step(&on(1000, 1, 4), 1);
        let end = w.step(&on(1000, 1, 5), 2);
        assert!(end[0].contains("1 マッチ目が終わりました"), "{end:?}");
        // 数が0に戻る秒を見逃し、新しい接続の最初のマッチ（数は1）が次の秒に見える。
        let start = w.step(&on(5000, 1, 4), 3);
        assert!(start[0].contains("1 マッチ目が始まりました"), "{start:?}");
        let end = w.step(&on(5000, 1, 1), 4);
        assert!(end[0].contains("1 マッチ目が終わりました"), "{end:?}");
    }

    #[test]
    fn one_line_at_the_start_and_one_at_the_end_of_each_match() {
        let mut w = MatchWatch::default();
        assert!(w.step(&snap(0, 1), 1).is_empty(), "選択の最中は書かない");
        let start = w.step(&snap(1, 4), 2);
        assert_eq!(start.len(), 1);
        assert!(start[0].contains("1 マッチ目が始まりました"), "{start:?}");
        assert!(w.step(&snap(1, 4), 3).is_empty(), "試合の最中は書かない");
        let end = w.step(&snap(1, 1), 4);
        assert_eq!(end.len(), 1);
        assert!(end[0].contains("1 マッチ目が終わりました"), "{end:?}");
        assert!(w.step(&snap(1, 1), 5).is_empty());
        let again = w.step(&snap(2, 4), 6);
        assert!(again[0].contains("2 マッチ目が始まりました"), "{again:?}");
    }

    fn watching(segs: u32, phase: u32, peer: Option<PeerStats>) -> NetSnapshot {
        NetSnapshot {
            watcher: true,
            peer,
            ..snap(segs, phase)
        }
    }

    #[test]
    fn a_watchers_line_has_no_format_or_delay_of_its_own() {
        let mut w = MatchWatch::default();
        let start = w.step(&watching(1, 4, None), 1);
        assert_eq!(start.len(), 1, "{start:?}");
        assert!(
            start[0].contains("1 マッチ目が始まりました（観戦、"),
            "{start:?}"
        );
        assert!(
            !start[0].contains("delay")
                && !start[0].contains("rollback")
                && !start[0].contains("ディレイ"),
            "{start:?}"
        );
        assert!(w.step(&watching(1, 4, None), 2).is_empty());
    }

    #[test]
    fn a_watcher_shows_the_players_values_once_they_arrive() {
        let rb = PeerStats::from_record(14, 2, 3);
        let dl = PeerStats::from_record(14, 1, higanr_core::wire::STATS_ROLLBACK_NONE);
        let mut w = MatchWatch::default();
        let start = w.step(&watching(1, 4, Some(rb)), 1);
        assert!(
            start[0].contains("観戦・対戦する2人: rollback・delay 2"),
            "{start:?}"
        );
        assert!(w.step(&watching(1, 4, Some(rb)), 2).is_empty());
        // 値が試合の始まりの後に届く場合は届いた秒に1行。
        let mut w = MatchWatch::default();
        assert!(w.step(&watching(1, 4, None), 1)[0].ends_with("時点）"));
        assert!(w.step(&watching(1, 4, None), 2).is_empty());
        let late = w.step(&watching(1, 4, Some(dl)), 3);
        assert_eq!(late.len(), 1, "{late:?}");
        assert!(late[0].contains("対戦する2人: delay 方式 1"), "{late:?}");
        assert!(!late[0].contains("rollback"), "{late:?}");
        assert!(w.step(&watching(1, 4, Some(dl)), 4).is_empty());
        // 次の試合ではまた出す。
        // 前の試合は終わりの段階を見ないまま次が始まったので、その終わりの行が先に出る。
        let again = w.step(&watching(2, 4, Some(rb)), 5);
        assert!(again[0].contains("1 マッチ目が終わりました"), "{again:?}");
        assert!(
            again[1].contains("対戦する2人: rollback・delay 2"),
            "{again:?}"
        );
    }

    #[test]
    fn a_player_keeps_its_own_format_and_delay() {
        let mut w = MatchWatch::default();
        let s = NetSnapshot {
            rollback: true,
            delay: 3,
            peer: Some(PeerStats::from_record(1, 9, 9)),
            ..snap(1, 4)
        };
        let start = w.step(&s, 1);
        assert_eq!(start.len(), 1, "{start:?}");
        assert!(start[0].contains("rollback・ディレイ 3"), "{start:?}");
        assert!(!start[0].contains("相手"), "{start:?}");
    }

    #[test]
    fn leaving_the_link_during_a_match_counts_as_the_end() {
        let mut w = MatchWatch::default();
        w.step(&snap(1, 4), 1);
        let end = w.step(&snap(1, 5), 2);
        assert!(end[0].contains("終わりました"), "{end:?}");
    }

    #[test]
    fn numbers_start_again_when_a_new_link_resets_the_counts() {
        let mut w = MatchWatch::default();
        w.step(&snap(2, 4), 1);
        w.step(&snap(2, 5), 2);
        let first = w.step(&snap(1, 4), 3);
        assert!(first[0].contains("1 マッチ目が始まりました"), "{first:?}");
        let end = w.step(&snap(1, 1), 4);
        assert!(end[0].contains("1 マッチ目が終わりました"), "{end:?}");
    }

    /// 「N マッチ目が始まりました」「N マッチ目が終わりました」の番号を行から取り出す。
    fn numbers(lines: &[String], word: &str) -> Vec<u32> {
        lines
            .iter()
            .filter_map(|l| {
                let rest = l.strip_prefix("マッチ: ")?;
                let (n, tail) = rest.split_once(" マッチ目が")?;
                if tail.starts_with(word) {
                    n.parse().ok()
                } else {
                    None
                }
            })
            .collect()
    }

    /// 接続が試合の最中に終わったとき、終わりに理由が付くことも見る。
    #[test]
    fn every_started_match_gets_an_end_line_with_the_same_number() {
        let mut w = MatchWatch::default();
        let mut all = Vec::new();
        // 1試合目: 段階を出て終わる。2試合目: 段階が試合の最中のまま3試合目が始まる。3試合目: 試合の最中に接続が終わる。
        let seconds = [
            snap(1, 4),
            snap(1, 1),
            snap(2, 4),
            snap(3, 4),
            NetSnapshot {
                end: 5,
                end_detail: 1,
                ..snap(3, 5)
            },
        ];
        for (k, s) in seconds.iter().enumerate() {
            all.extend(w.step(s, k as u32 + 1));
        }
        assert_eq!(numbers(&all, "始まりました"), [1, 2, 3], "{all:#?}");
        assert_eq!(numbers(&all, "終わりました"), [1, 2, 3], "{all:#?}");
        let by_next = all
            .iter()
            .find(|l| l.contains("2 マッチ目が終わりました"))
            .unwrap();
        assert!(
            by_next.contains("次のマッチが始まるまで終わりを見なかった"),
            "{by_next}"
        );
        let by_link = all
            .iter()
            .find(|l| l.contains("3 マッチ目が終わりました"))
            .unwrap();
        assert!(
            by_link.contains("接続が終わったため（自分から終えた）"),
            "{by_link}"
        );
        // 終わりの行は2度出ない。
        assert!(w.step(&snap(3, 5), 9).is_empty());
    }

    #[test]
    fn a_match_open_when_the_link_changes_is_closed_with_its_reason() {
        let mut w = MatchWatch::default();
        let on = |link: u32, segs: u32, phase: u32| NetSnapshot {
            link_started_ms: link,
            ..snap(segs, phase)
        };
        w.step(&on(1000, 1, 4), 1);
        let lines = w.step(&on(7000, 1, 1), 2);
        assert_eq!(numbers(&lines, "終わりました"), [1], "{lines:?}");
        assert!(
            lines[0].contains("接続が替わるまで終わりを見なかった"),
            "{lines:?}"
        );
        assert_eq!(
            numbers(&lines, "始まりました"),
            [1],
            "新しい接続の最初の試合: {lines:?}"
        );
    }

    #[test]
    fn a_match_still_loading_is_not_ended() {
        let mut w = MatchWatch::default();
        let start = w.step(&snap(1, 3), 1);
        assert_eq!(numbers(&start, "始まりました"), [1]);
        assert!(w.step(&snap(1, 3), 2).is_empty());
        assert!(w.step(&snap(1, 4), 3).is_empty());
        assert_eq!(numbers(&w.step(&snap(1, 1), 4), "終わりました"), [1]);
    }
}
