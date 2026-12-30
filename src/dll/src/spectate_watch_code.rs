//! 観戦用のコードをファイルから読んで観戦を始める（iniの`code_side = spectate`）。
//! ゲーム内のメニューから観戦するときは`spectate_join.rs`が`Reader`だけを使う。
//!
//! 監視のスレッドがコードのフォルダを`POLL`（250 ms）ごとに見る:
//! 1. 利用者がホストの`spectate_code.txt`の中身を`peer_code.txt`に貼って保存する
//! 2. 中身が前に見たものと違えば観戦用のコード（種別3）として読む
//! 3. 読めたら観戦者の設定（session・秘密の乱数・ホストの候補）を`WatchSlot`へ渡す。観戦者はホストへJOINを送るだけなので返答コードは書かない
//! 4. 観戦が終わるまで待つ
//!
//! 状態は`status.txt`に書く。ローダーのウィンドウが「状態」に出す。
//!
//! 使わないコード:
//! - 対戦用のコード（種別1・2）は断り、理由を`status.txt`に書く（`CodeError::WrongSide`）
//! - ホストの候補のうちiniの`scope`の範囲の外のものは除く（`guard::check_peer`）。1つも残らなければ断る
//!
//! 期間（`HANDSHAKE_RETRY_MS` = 30分）の間に使えるコードが1つも貼られなければ諦める。
//! ゲームのスレッドはファイルに触らない。受け渡しは`WatchSlot`のアトミック変数と待たないロックだけ。
#![forbid(unsafe_code)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use higanr_core::candidate::Candidates;
use higanr_core::code::{self, CodeError};
use higanr_core::handshake::Name;
use higanr_core::spectate::WatcherConfig;

use crate::net_code::{
    PEER_CODE_FILE, STATUS_FILE, Timing, addrs_text, gate, read_small_file, replace_file,
    status_text, text_of,
};
use crate::net_config::{CodeSide, NetSettings};
use crate::show_text as st;
use crate::spectate_watch::WatchSlot;
use crate::trial_summary::{CodeFacts, Refusal};
use crate::ui_lang;

const NOTES_MAX: usize = 64;

/// 監視の処理が出す文。`log`は本ログに書く詳しい文（日本語）。`show`は`status.txt`に書く文（画面の言語）。
struct Line {
    log: String,
    show: String,
}

/// 観戦用のコードのファイルを読めなかったときの文。
/// `e`は日本語の誤りの文。本ログには必ず残し、ウィンドウには言語に合う文だけを出す。
fn file_error_line(lang: higanr_core::lang::Lang, e: &str) -> Line {
    Line {
        log: e.to_string(),
        show: st::watch_file_unreadable(lang, e),
    }
}

#[derive(Debug)]
struct Shared {
    notes: Mutex<Vec<String>>,
    stop: AtomicBool,
    facts: Mutex<CodeFacts>,
}

impl Shared {
    fn note(&self, line: String) {
        let mut n = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        if n.len() >= NOTES_MAX {
            n.remove(0);
        }
        n.push(line);
    }
}

/// 監視の処理のハンドル。破棄すると監視を止め、そのスレッドが終わるのを待つ。
pub struct WatchCode {
    shared: Arc<Shared>,
    join: Option<JoinHandle<()>>,
}

impl WatchCode {
    pub fn notes(&self) -> Vec<String> {
        self.shared
            .notes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn facts(&self) -> CodeFacts {
        self.shared
            .facts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn finished(&self) -> bool {
        self.join.as_ref().is_none_or(JoinHandle::is_finished)
    }

    fn halt(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for WatchCode {
    fn drop(&mut self) {
        self.halt();
    }
}

/// ファイルを1回見た結果。文は（本ログの文, `status.txt`の文）の順。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// 前に見た中身と同じかファイルがない。
    Same,
    /// 使えない中身。最後は試験のまとめに出す分類。まだ貼られていないだけ（空のファイル）なら`None`。
    Refused(String, String, Option<Refusal>),
    /// 読めた。最初は`WatchSlot`へ渡す設定。
    Ready(Box<WatcherConfigEq>, String, String),
}

/// `WatcherConfig`を比べられるようにする包み。`WatcherConfig`は`PartialEq`を持たない。
/// 比べるのはsession・秘密の乱数・nonce・ホストの候補だけ。
#[derive(Debug, Clone)]
pub struct WatcherConfigEq(pub WatcherConfig);

impl PartialEq for WatcherConfigEq {
    fn eq(&self, o: &Self) -> bool {
        let (a, b) = (&self.0, &o.0);
        a.session_id == b.session_id
            && a.secret.0 == b.secret.0
            && a.nonce == b.nonce
            && a.host.as_slice() == b.host.as_slice()
    }
}

impl Eq for WatcherConfigEq {}

/// 貼られたコードを読んで観戦者の設定にする。ファイルの読み書きは監視のスレッドがする。
#[derive(Debug, Clone)]
pub struct Reader {
    scope: higanr_core::guard::Scope,
    name: Name,
    nonce: u64,
    /// IPv6のソケットを開いているかどうか。既定はfalse。開く側の`script_win::open_watch_net`だけが`with_v6`で設定する。
    /// falseでIPv4の候補が残るならIPv6の候補へはJOINを送らない。送ってもエラーになるだけなため。
    v6: bool,
    /// 前に見たファイルの中身。
    seen: Option<Vec<u8>>,
}

impl Reader {
    pub fn new(s: &NetSettings, nonce: u64) -> Reader {
        Reader {
            scope: s.scope,
            name: Name::new(&s.name),
            nonce,
            v6: false,
            seen: None,
        }
    }

    pub fn with_v6(mut self, v6: bool) -> Reader {
        self.v6 = v6;
        self
    }

    /// ホストの候補から自分が送れないIPv6を除く。
    /// IPv6しかなければ除かずに返す。届かないことは時間切れで分かる。
    fn sendable(&self, cands: &Candidates) -> Candidates {
        if self.v6 {
            return *cands;
        }
        let mut out = Candidates::EMPTY;
        for c in cands.as_slice().iter().filter(|c| c.addr.is_ipv4()) {
            let _ = out.push(*c);
        }
        if out.is_empty() { *cands } else { out }
    }

    /// `peer_code.txt`の中身を1回調べる。`bytes`はファイルがなければ`None`。`now`は期限を調べるためのUNIX時刻（秒）。
    pub fn on_peer_file(&mut self, bytes: Option<&[u8]>, now: u64) -> Step {
        // ファイルが消えても前に見た中身は忘れない。同じコードを貼り直しても読み直さない。
        let Some(b) = bytes else {
            return Step::Same;
        };
        if self.seen.as_deref() == Some(b) {
            return Step::Same;
        }
        self.seen = Some(b.to_vec());
        let text = match text_of(b) {
            Ok(t) => t,
            Err(why) => {
                return Step::Refused(
                    format!("{PEER_CODE_FILE} を読めない: {why}"),
                    st::WATCH_UNREADABLE.get(ui_lang::current()).to_string(),
                    Some(Refusal::Unreadable),
                );
            }
        };
        if text.trim().trim_start_matches('\u{FEFF}').trim().is_empty() {
            return Step::Refused(
                format!("{PEER_CODE_FILE} が空（観戦用のコードを貼って保存する）"),
                st::WATCH_EMPTY.get(ui_lang::current()).to_string(),
                None,
            );
        }
        let (c, host_public) = match code::read_spectate(text, now) {
            Ok(s) => (s.code, s.host_public),
            Err(e) => {
                let (log, show, why) = refusal(e);
                return Step::Refused(format!("{PEER_CODE_FILE} を読めない: {log}"), show, why);
            }
        };
        let host = match gate(&self.sendable(&c.candidates), self.scope) {
            Ok(h) => h,
            Err(say) => return Step::Refused(say.log, say.show, Some(Refusal::NoRoute)),
        };
        let Some(secret) = c.secret else {
            // 観戦用のコードは必ず秘密の乱数を持つ（`code::read_spectate`が検証する）。ここに来たら実装の誤り。
            return Step::Refused(
                "観戦用のコードに秘密が無い".to_string(),
                st::INTERNAL.get(ui_lang::current()).to_string(),
                Some(Refusal::Internal),
            );
        };
        // 観戦者の使い捨ての鍵の種。コードを読むたびにOSの乱数で作る。作れなければ接続しない。
        let key_seed = match crate::net_udp::draw_key_seed() {
            Ok(k) => k,
            Err(e) => {
                return Step::Refused(
                    e,
                    st::INTERNAL.get(ui_lang::current()).to_string(),
                    Some(Refusal::Internal),
                );
            }
        };
        let who = String::from_utf8_lossy(c.name.as_bytes()).into_owned();
        let addrs = addrs_text(&host);
        Step::Ready(
            Box::new(WatcherConfigEq(WatcherConfig {
                session_id: c.session_id,
                secret,
                nonce: self.nonce,
                name: self.name,
                host,
                host_public,
                key_seed,
            })),
            format!(
                "{PEER_CODE_FILE} の観戦用のコード（session 0x{:08X}）を読んだ。ホストの候補 {addrs} へ JOIN を送る（返しのコードは書かない）",
                c.session_id
            ),
            st::watch_read(ui_lang::current(), &who),
        )
    }
}

/// 観戦用のコードを読めなかった理由を（本ログの文, `status.txt`の文, 試験のまとめの分類）にする。
fn refusal(e: CodeError) -> (String, String, Option<Refusal>) {
    let lang = ui_lang::current();
    match e {
        CodeError::WrongSide(k @ (1 | 2)) => (
            format!(
                "対戦用のコード（種別 {k}）が貼られた。観戦には観戦用のコード（ホストの spectate_code.txt の中身。種別 3）が要る"
            ),
            st::WATCH_NOT_MATCH_CODE.get(lang).to_string(),
            Some(Refusal::WrongKind),
        ),
        CodeError::WrongSide(k) => (
            format!("知らない種別のコード（{k}）"),
            st::WATCH_BROKEN.get(lang).to_string(),
            Some(Refusal::Broken),
        ),
        // ホストのHiganRToolのバージョンが違う。
        CodeError::BadVersion(theirs) => {
            let log =
                higanr_core::net_menu::other_version_text(higanr_core::wire::PROTO_VER, theirs);
            let show = higanr_core::net_menu::other_version_text_in(
                lang,
                higanr_core::wire::PROTO_VER,
                theirs,
            );
            (log, show, Some(Refusal::OtherVersion { theirs }))
        }
        // ホストのビルドが違う。
        CodeError::OtherBuild { theirs } => {
            let log =
                higanr_core::net_menu::other_build_text(higanr_core::update::wire_build(), theirs);
            let show = higanr_core::net_menu::other_build_text_in(
                lang,
                higanr_core::update::wire_build(),
                theirs,
            );
            (log, show, Some(Refusal::OtherBuild { theirs }))
        }
        CodeError::Expired { .. } => (
            "期限切れ（ホストに新しい観戦用のコードを頼む）".to_string(),
            st::watch_expired(lang, code::DEFAULT_TTL_SECS),
            Some(Refusal::Expired),
        ),
        e => (
            format!("文字が壊れている（{e:?}。保存の途中なら、保存し終わったときに読み直す）"),
            st::WATCH_BROKEN.get(lang).to_string(),
            Some(Refusal::Broken),
        ),
    }
}

/// コードのフォルダと監視のスレッドを作る。ネットワークを動かす前に`script_win::open_net`から呼ぶ。
/// 戻り値の文は本ログの「ネットワーク: 開いた」の行に足す。
pub fn start(
    s: &NetSettings,
    dir: PathBuf,
    nonce: u64,
    slot: Arc<WatchSlot>,
    timing: Timing,
) -> Result<(WatchCode, String), String> {
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("接続コードの場所 {} の作成不能: {e}", dir.display()))?;
    let shared = Arc::new(Shared {
        notes: Mutex::new(Vec::new()),
        stop: AtomicBool::new(false),
        facts: Mutex::new(CodeFacts::new(CodeSide::Spectate)),
    });
    let note = format!(
        " / 観戦者（見るだけの側 spectate）: {} に観戦用のコードが貼られるのを待つ（返しのコードは書かない）",
        dir.join(PEER_CODE_FILE).display()
    );
    let mut w = Runner {
        reader: Reader::new(s, nonce),
        dir,
        slot,
        shared: Arc::clone(&shared),
        timing,
        t0: Instant::now(),
        last_error: None,
    };
    w.say(
        &Line {
            log: format!("{PEER_CODE_FILE} に観戦用のコードが貼られて保存されるのを待っている"),
            show: st::WATCH_WAITING.get(ui_lang::current()).to_string(),
        },
        Kind::Info,
    );
    let join = std::thread::Builder::new()
        .name("higanr-watch-code".into())
        .spawn(move || {
            // パニックをスレッドの外へ出さない。受けたら監視をやめる。
            let _ = catch_unwind(AssertUnwindSafe(|| w.run()));
        })
        .map_err(|e| format!("観戦用のコードの監視の開始不能: {e}"))?;
    Ok((
        WatchCode {
            shared,
            join: Some(join),
        },
        note,
    ))
}

/// 文を出すときに試験のまとめ（`CodeFacts`）にも残すイベントの種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Info,
    PeerRead,
    Refused(Option<Refusal>),
    Connected,
    EndedUnconnected,
    GaveUp,
}

struct Runner {
    reader: Reader,
    dir: PathBuf,
    slot: Arc<WatchSlot>,
    shared: Arc<Shared>,
    timing: Timing,
    t0: Instant,
    last_error: Option<String>,
}

impl Runner {
    /// 文を本ログと`status.txt`に書き、試験のまとめにも残す。
    fn say(&mut self, s: &Line, kind: Kind) {
        let secs = self.t0.elapsed().as_secs_f32();
        {
            let mut f = self.shared.facts.lock().unwrap_or_else(|e| e.into_inner());
            match kind {
                Kind::Info => {}
                Kind::PeerRead => {
                    f.peer_read_at.get_or_insert(secs);
                }
                Kind::Refused(r) => {
                    f.refused = f.refused.saturating_add(1);
                    if r.is_some() {
                        f.last_refusal = r;
                    }
                }
                Kind::Connected => {
                    f.connected_at.get_or_insert(secs);
                }
                Kind::EndedUnconnected => f.ended_unconnected = true,
                Kind::GaveUp => f.gave_up = true,
            }
        }
        self.shared
            .note(format!("観戦用のコード（{secs:.1} 秒）: {}", s.log));
        let _ = replace_file(
            &self.dir,
            STATUS_FILE,
            &status_text(CodeSide::Spectate, secs, &s.show),
        );
    }

    fn run(&mut self) {
        let mut connected = false;
        loop {
            if connected {
                // 接続した後は観戦の終わりだけを待つ。溜めた記録が上限に達して終わったときだけ理由を「状態」に出す。
                if self.shared.stop.load(Ordering::Relaxed) {
                    return;
                }
                if self.slot.is_done() {
                    if self.slot.buffer_full() {
                        self.say(
                            &Line {
                                log: "観戦を終了しました（手元に溜めたマッチの記録が上限に到達。約 1 時間分）"
                                    .to_string(),
                                show: higanr_core::net_menu::T_SPECTATE_BUFFER_FULL
                                    .get(ui_lang::current())
                                    .to_string(),
                            },
                            Kind::Info,
                        );
                    }
                    return;
                }
                std::thread::sleep(self.timing.poll);
                continue;
            }
            if self.shared.stop.load(Ordering::Relaxed) {
                self.say(
                    &Line {
                        log: "監視を止めた（ネットワークを開けなかった）".to_string(),
                        show: crate::net_code::show_not_started().to_string(),
                    },
                    Kind::Info,
                );
                return;
            }
            if self.slot.is_joined() {
                self.say(
                    &Line {
                        log: "接続しました（ホストの最初の STREAM を受信）".to_string(),
                        show: st::WATCH_CONNECTED.get(ui_lang::current()).to_string(),
                    },
                    Kind::Connected,
                );
                connected = true;
                continue;
            }
            if self.slot.is_done() {
                self.say(
                    &Line {
                        log: "観戦が終わりました（接続できずに終了）".to_string(),
                        show: st::WATCH_ENDED_UNCONNECTED
                            .get(ui_lang::current())
                            .to_string(),
                    },
                    Kind::EndedUnconnected,
                );
                return;
            }
            // 諦めるのは使えるコードを1つも読めていないときだけ。読めた後は接続を待ち続ける。
            if self.slot.generation() == 0 && self.t0.elapsed() >= self.timing.window {
                self.slot.give_up();
                let secs = self.timing.window.as_secs();
                self.say(
                    &Line {
                        log: format!("{secs} 秒の間に使えるコードを読めなかったので、観戦をやめた"),
                        show: st::gave_up(ui_lang::current(), secs),
                    },
                    Kind::GaveUp,
                );
                return;
            }
            self.poll_once();
            std::thread::sleep(self.timing.poll);
        }
    }

    fn poll_once(&mut self) {
        let bytes = match read_small_file(&self.dir, PEER_CODE_FILE) {
            Ok(b) => {
                self.last_error = None;
                b
            }
            Err(e) => {
                // 同じエラーが続く間は最初の1回だけ書く。
                if self.last_error.as_deref() != Some(e.as_str()) {
                    self.say(
                        &file_error_line(ui_lang::current(), &e),
                        Kind::Refused(Some(Refusal::Unreadable)),
                    );
                    self.last_error = Some(e);
                }
                return;
            }
        };
        match self
            .reader
            .on_peer_file(bytes.as_deref(), crate::net_udp::now_unix())
        {
            Step::Same => {}
            Step::Refused(log, show, why) => {
                self.say(&Line { log, show }, Kind::Refused(why));
            }
            Step::Ready(cfg, log, show) => {
                self.slot.offer(cfg.0);
                self.say(&Line { log, show }, Kind::PeerRead);
            }
        }
    }
}

#[cfg(test)]
mod tests;
