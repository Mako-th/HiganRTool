//! 本ログの「ネットワークの外」に書く文を作る。ネットワークの状態と各種のカウンタと後始末した接続の記録が入る。

use core::sync::atomic::Ordering;

use super::net_close::{CODE_NOTES_ARCHIVED, LINKS_CLOSED, PAST_LINKS, PAST_WATCHES};
use super::net_open::{CODE_WATCH, INSTALL_FAILS, SPECTATE_REFUSED, SPECTATE_REQUESTS, WATCH_CODE};
use super::skip_save::save_skip_text;
use super::{
    GAME_NET_NOTES, LAZY, MATCH_FOREIGN, MATCH_NESTED, NET_PANICKED, RB_ABORT_FIRST,
    RB_ABORT_FRAME, RB_ABORTS, RB_BYPASS, RB_STRAY, RECV, RET_STATS, TYPED_DROPPED, TYPED_PUSHED,
    UI_ON, UI_STATS,
};
use crate::net_udp::RecvThread;
use crate::net_watch::{NET_STATUS, NetSnapshot};
use crate::netplay;
use crate::spectate_join;
use crate::spectate_watch::WATCH_STATUS;
use crate::state_ops::STATE_LOG;
use crate::stub;

/// 接続が終わった後にゲームをメニューへ戻す処理（`higanr_core::return_flow`）の行。0回でも書く。省くと測れていないのか0回なのか区別できない。
fn return_stats_text() -> String {
    let l = |i: usize| RET_STATS[i].load(Ordering::Relaxed);
    format!(
        "\n戻り道: 始めた {} 回 / 着いた {} 回 / 途中でやめた {} 回（最後の理由: {}）",
        l(0),
        l(1),
        l(2),
        higanr_core::return_flow::GiveUp::describe(l(3))
    )
}

/// ゲーム内のメニューのカウンタの行。メニューを使わない実行では空。
fn ui_stats_text() -> String {
    if LAZY.get().is_none() {
        return String::new();
    }
    let l = |i: usize| UI_STATS[i].load(Ordering::Relaxed);
    format!(
        "\nゲーム内のメニュー: 画面 6・7 で入力を握った {} tick / メニューを開いた {} 回（入口が決定を奪った {} 回）/ 監視への指示 {} 個 / 自動の前進の押下 {} 回 / 確かめの枠 {} 回（はい {} 回）/ ゲームのスレッドがネットワークのセッションを置けなかった {} 回\nルーム名の入力: {} / 台本の文字を入れた {} 単位・入力欄が閉じていて捨てた {} 単位（文字そのものは記録しない）",
        l(0),
        l(1),
        l(2),
        l(3),
        l(4),
        l(5),
        l(6),
        INSTALL_FAILS.load(Ordering::Relaxed),
        crate::text_input_win::install_text(),
        TYPED_PUSHED.load(Ordering::Relaxed),
        TYPED_DROPPED.load(Ordering::Relaxed)
    ) + &return_stats_text()
        + &format!("\n{}", crate::split_kb_win::status_text())
}

/// ネットワークの状態と本ログの「ネットワークの外」に書く文を返す。読み取りのスレッドが呼ぶ。
/// 1秒ごとに呼ばれるのでマッチ終了時のメニューで何を選んだかの記録もここで本ログへ渡す（`flush_notes`）。
pub fn net_status() -> (NetSnapshot, String) {
    crate::end_outline_win::flush_notes();
    let (recv, spec, spectators, diag) = {
        let g = RECV.lock().unwrap_or_else(|e| e.into_inner());
        // 観戦のホストの集計。`[spectate] enable = 1`のときだけある。
        let host = g.as_ref().and_then(RecvThread::spectate_snapshot);
        (
            g.as_ref().map_or("受信スレッドなし".to_string(), |t| {
                format!("受信 {:?}", t.stats())
            }),
            host.map(|s| format!("\n{}", s.lines(crate::log_mode::detail())))
                .unwrap_or_default(),
            host.map(|s| {
                let c = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
                crate::net_watch::SpectatorCounts {
                    now: s.spectators,
                    joined: c(s.host.joined),
                    left: c(s.host.left),
                    silenced: c(s.host.silenced),
                    refused_full: c(s.host.refused_full),
                }
            }),
            // 受信側の診断（STUNの聞き直し・送信の誤り・自分の候補）。受信スレッドがなければ全部0か「なし」。
            g.as_ref().map(RecvThread::diag).unwrap_or_default(),
        )
    };
    // 後始末した接続の監視の文は「n 回目の接続」の節にもう入っている。ここでは出さない。
    let code = if CODE_NOTES_ARCHIVED.load(Ordering::SeqCst) {
        String::new()
    } else {
        CODE_WATCH
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|w| {
                w.notes()
                    .iter()
                    .map(|l| format!("\n{l}"))
                    .collect::<String>()
            })
            .unwrap_or_default()
    };
    // ネットワークを開く処理の文とメニューのカウンタ。ゲーム内のメニューの実行（`code_side = game`）だけにある。
    let code = GAME_NET_NOTES
        .lock()
        .map(|g| g.iter().map(|l| format!("\n{l}")).collect::<String>())
        .unwrap_or_default()
        + &code
        + &ui_stats_text()
        + &crate::end_outline_win::stats_text();
    // 観戦者の監視の文（`code_side = spectate`の実行だけ）と観戦者の集計。
    let code = code
        + &WATCH_CODE
            .get()
            .map(|w| {
                w.notes()
                    .iter()
                    .map(|l| format!("\n{l}"))
                    .collect::<String>()
            })
            .unwrap_or_default()
        + &if WATCH_STATUS.published() {
            format!("\n{}", WATCH_STATUS.text())
        } else {
            String::new()
        }
        // 「ルームで観戦」の依頼の数、観戦者のルームのイベントの数、後始末した観戦の節。使っていなければ空。
        + &spectate_requests_text()
        + &spectate_join::stats_text()
        + &PAST_WATCHES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .concat();
    // ゲーム内のメニューの実行では接続が終わってもネットワークを開き直せる。`relink`をtrueにすると接続が1本終わっただけでは計測を終えない（`NetSnapshot::ended`）。
    // パニックでネットワークとメニューを止めた後は`UI_ON`が0。もう開き直せない。
    let mut snap = NET_STATUS.snapshot();
    snap.relink = UI_ON.load(Ordering::SeqCst) != 0;
    snap.diag = diag;
    snap.spectators = spectators;
    // 接続できなかった理由を調べるための診断。セッションを作った後かSTUNを使った実行だけに出す。人を特定する値は書かない。
    let diag_line = if snap.has_link_box() || diag.keep.installed || diag.port_kept.is_some() {
        format!("\n{}", snap.diag_text())
    } else {
        String::new()
    };
    (
        snap,
        format!(
            "{recv} / 開始のフックを通った {} 回（ゲームのスレッドでないので触らなかった {} 回） / ネットワークの経路のパニック {}\n{}",
            stub::MATCH_CALLS.load(Ordering::Relaxed),
            MATCH_FOREIGN.load(Ordering::Relaxed),
            if NET_PANICKED.load(Ordering::Relaxed) != 0 {
                "あり（ネットワークを止めた）"
            } else {
                "なし"
            },
            NET_STATUS.menu_text(),
        ) + "\n"
            + &NET_STATUS.timing_text()
            + "\n"
            + &STATE_LOG.text()
            + &code
            + &diag_line
            + &spec
            + &rollback_text()
            + &save_skip_text()
            + &past_links_text(),
    )
}

/// 観戦者のネットワークを開く依頼の数の行。依頼が一度もなければ空。
fn spectate_requests_text() -> String {
    let (n, refused) = (
        SPECTATE_REQUESTS.load(Ordering::Relaxed),
        SPECTATE_REFUSED.load(Ordering::Relaxed),
    );
    if n == 0 {
        return String::new();
    }
    format!(
        "\n観戦の開始の要求: {n} 回（ルームと LAN の合計。セッションが使われていて断った {refused} 回。観戦者のネットワークを開いた回数は「観戦: …観戦者のネットワークを開いた」の行）"
    )
}

/// 後始末した接続の節。上のネットワークの行が何回目の接続のものかも1行で書く。後始末した接続がなければ空。
fn past_links_text() -> String {
    let past = PAST_LINKS.lock().unwrap_or_else(|e| e.into_inner());
    if past.is_empty() {
        return String::new();
    }
    let closed = LINKS_CLOSED.load(Ordering::SeqCst);
    let now = if CODE_NOTES_ARCHIVED.load(Ordering::SeqCst) {
        format!(
            "（上の「ネットワーク:」の行とネットワークの数は {closed} 回目の接続の最後の値です。次の接続はまだ開いていません）"
        )
    } else {
        format!(
            "（上の「ネットワーク:」の行とネットワークの数は {} 回目の接続のぶんです。前回の接続は下の節）",
            closed + 1
        )
    };
    format!("\n{now}{}", past.concat())
}

/// rollbackのカウンタの行。rollbackのフックを入れていない実行とカウンタを一度もコピーしていない実行では空。
pub(super) fn rollback_text() -> String {
    rollback_text_with(
        crate::rollback_play_win::summary_text(),
        RbCounts {
            nested: MATCH_NESTED.load(Ordering::Relaxed),
            stray: RB_STRAY.load(Ordering::Relaxed),
            aborts: RB_ABORTS.load(Ordering::Relaxed),
            first: RB_ABORT_FIRST.load(Ordering::Relaxed),
            first_frame: RB_ABORT_FRAME.load(Ordering::Relaxed),
            bypass: RB_BYPASS.load(Ordering::Relaxed),
        },
    )
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct RbCounts {
    /// フックがセッションと台本を持っている間に来た開始のフックの回数と指示のない入力の入口の回数（どちらも来ない見込み）。
    pub(super) nested: u32,
    pub(super) stray: u32,
    /// マッチをやめた回数、最初にやめた経路（`abort_code`の値。0 = やめていない）、そのときまでに確定したフレームの数。
    pub(super) aborts: u32,
    pub(super) first: u32,
    pub(super) first_frame: u32,
    /// rollbackのマッチの間にフックがコンテナを借りられず、更新の走査を普段どおりに回した回数。
    pub(super) bypass: u32,
}

/// マッチをやめた経路の番号。アトミック変数`RB_ABORT_FIRST`に入れるために使う。0はやめていないことを表すので使わない。
pub(super) fn abort_code(a: netplay::RbAbort) -> u32 {
    match a {
        netplay::RbAbort::CoreFault => 1,
        netplay::RbAbort::ScanBroken => 2,
        netplay::RbAbort::PostBroken => 3,
        netplay::RbAbort::Stray => 4,
    }
}

fn abort_of_code(c: u32) -> Option<netplay::RbAbort> {
    [
        netplay::RbAbort::CoreFault,
        netplay::RbAbort::ScanBroken,
        netplay::RbAbort::PostBroken,
        netplay::RbAbort::Stray,
    ]
    .into_iter()
    .find(|&a| abort_code(a) == c)
}

/// マッチをやめたことを書く行の先頭。読み取りのスレッドはこの文字列で行を見つけて簡潔なログにも書く。
pub const ROLLBACK_ABORT_HEAD: &str = "巻き戻し（フック）: マッチをやめた";

pub(super) fn rollback_text_with(summary: Option<String>, c: RbCounts) -> String {
    let RbCounts {
        nested,
        stray,
        aborts,
        first,
        first_frame,
        bypass,
    } = c;
    let Some(t) = summary else {
        return String::new();
    };
    let mut s = format!("\n{t}");
    if aborts != 0 {
        let why = abort_of_code(first).map_or("?", |a| a.text());
        s += &format!(
            "\n{ROLLBACK_ABORT_HEAD} {aborts} 回。最初は「{why}」（確定したフレーム {first_frame} の後）"
        );
    }
    if bypass != 0 {
        s += &format!(
            "\n巻き戻し（フック）: rollback のマッチの間に、フックが入れ物を借りられず走査を普段どおりに回した {bypass} 回"
        );
    }
    if nested != 0 {
        s += &format!(
            "\n巻き戻し（製品の処理フロー）: フックが入れ物を持っている間に来た開始のフック {nested} 回（触らなかった）"
        );
    }
    if stray != 0 {
        s += &format!(
            "\n巻き戻し（製品の処理フロー）: フックが入れ物を持っている間に、指図が無いまま来た入力の入口 {stray} 回（poll_all を呼ばずに戻した）"
        );
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_text_names_the_abort_path() {
        for a in [
            netplay::RbAbort::CoreFault,
            netplay::RbAbort::ScanBroken,
            netplay::RbAbort::PostBroken,
            netplay::RbAbort::Stray,
        ] {
            assert_eq!(abort_of_code(abort_code(a)), Some(a));
            let t = rollback_text_with(
                Some("S".into()),
                RbCounts {
                    aborts: 1,
                    first: abort_code(a),
                    first_frame: 1259,
                    ..RbCounts::default()
                },
            );
            assert!(
                t.contains(&format!(
                    "マッチをやめた 1 回。最初は「{}」（確定したフレーム 1259 の後）",
                    a.text()
                )),
                "{t}"
            );
        }
        assert_eq!(abort_of_code(0), None);
        let quiet = rollback_text_with(Some("S".into()), RbCounts::default());
        assert!(
            !quiet.contains("やめた") && !quiet.contains("借りられず"),
            "{quiet}"
        );
        let t = rollback_text_with(
            Some("S".into()),
            RbCounts {
                bypass: 3,
                ..RbCounts::default()
            },
        );
        assert!(t.contains("走査を普段どおりに回した 3 回"), "{t}");
    }
}
