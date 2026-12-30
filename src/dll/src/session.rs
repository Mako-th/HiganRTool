//! 読み取りのスレッドの本体（`run`）。ゲームを照合してフックを書き、台本とネットワークを動かして終わりまで計測する。
//! 1. ゲームのexeとフック地点のバイト列を照合する（`probe::run`）。1つでも合わなければ何も書かずに終わる
//! 2. 入口が読むウィンドウとコピーの表を調べ、台本とiniを読む
//! 3. 入力の地点のcallの飛び先を差し替える（`hook::install_call_hook`）
//! 4. 描画の地点にinline detourを書く
//! 5. 文字の描画・フレームの待ち・ネットワークを組み込む
//! 6. ネットワークと自動保存を動かし、`SCRIPT_ON`を1にする
//! 7. 計測する（`observe::run_len`）。終わったら試験のまとめを書く
//!
//! `SCRIPT_ON`を1にすることを「分岐を開く」と呼ぶ。入力の入口（`stub.rs`）は`SCRIPT_ON`が1の間だけ毎tick台本とネットワークの処理を呼ぶ。
//! ゲームのメモリとWin32は引数のtraitの先にある。検査では偽物を渡し、条件が欠けたら何も書かないことを見る。
#![forbid(unsafe_code)]

use std::io::Write;

use higanr_core::lang::LangSetting;
use higanr_core::patch::AddrRange;
use higanr_core::script::{Script, parse};

use crate::copies::{check_copy_table, row_text};
use crate::detour::{self, DetourEnv};
use crate::hook;
use crate::log_mode::detail_out;
use crate::net_config::{self, AfterScript, INI_FILE, NetSettings, SECTION};
use crate::observe::{self, RecordEnv, RunLen, SCRIPT_MAX_SECONDS, SCRIPT_TAIL_SECONDS};
use crate::pacing::Installed;
use crate::probe::{self, Env, Summary};
use crate::sites::{SiteDef, SiteOutcome, hex_bytes, judge};
use crate::th09_addr::{
    FEED_SITE, LOCAL_INPUT_SITE, MATCH_START_SITE, POLL_SITE, POLL_SITES, PORTRAIT_MARKER_SITE,
    PORTRAIT_SITES, PORTRAIT_SLIDE_BACK_SITE, PORTRAIT_SLIDE_SITE, SET_STATE_SITE, WINDOW_DEADLINE,
    WINDOW_NOW, WINDOW_SPAN,
};
use crate::ticks::CopyRow;
use crate::trial_summary::{self, GameFacts, PaceEnd, PaceKind, Pacing, Setup, Stage, Wrote};

/// 台本・ネットワーク・自動保存などを準備して動かすインターフェース。本物は`script_win::RealScriptHost`。
/// 呼ぶ順は`run`が決める。
/// 台本のある実行: `read_script` → `move_script` → `prepare_shots` → `arm` → フックを書く → `shots_on` → `start`
pub trait ScriptHost {
    /// 台本のファイルを読む。ファイルがなければ`Ok(None)`。
    fn read_script(&mut self) -> Result<Option<Vec<u8>>, String>;
    /// `script.txt`を本ログの隣の`<回の名前>_script.txt`へ移す。同じ名前のファイルがあれば上書きしない。戻り値は移した先の名前。
    fn move_script(&mut self) -> Result<String, String>;
    /// 撮影のバッファ4枚を確保し、デバイスとpresent parametersのアドレスを保存する。撮影は`shots_on`まで始まらない。
    fn prepare_shots(&mut self) -> Result<(), String>;
    /// 台本と、入口が呼ぶゲームの関数のアドレスを登録する。
    /// `feed_fn`: 入力ワードをInputManagerへ渡す関数（`0x0042ACE0`） / `local_fn`: 人の入力を読む関数（`0x0042BE40`）
    fn arm(&mut self, script: Script, feed_fn: u32, local_fn: u32) -> Result<(), String>;
    /// 台本のないネットワーク実行で`arm`の代わりに呼ぶ。アドレスだけを登録し、台本の状態は空にする。
    fn arm_io(&mut self, _feed_fn: u32, _local_fn: u32) -> Result<(), String> {
        Err("台本の無い走りの口が無い".to_string())
    }
    fn shots_on(&mut self);
    /// 分岐を開く（`SCRIPT_ON`を1にする）。
    fn start(&mut self) -> Result<(), String>;

    // ---- ネットワーク（既定は「ネットワークなし」。本物は`script_win::RealScriptHost`）----
    /// iniを読む。ローダーの`--ini`が渡したパスがあればそのファイル、なければDLLのフォルダの`HiganRTool.ini`。台本と違って移さない。ファイルがなければ`Ok(None)`。
    fn read_net_ini(&mut self) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// iniの本文と注を返す。注は読めずに捨てた行とShift_JISとして読み直したことの記録。本文では捨てた行が空行になっている。
    fn read_net_ini_noted(
        &mut self,
    ) -> Result<Option<(String, Vec<higanr_core::ini_lenient::IniNote>)>, String> {
        Ok(self.read_net_ini()?.map(|t| (t, Vec::new())))
    }
    /// iniの場所の説明。本ログの「ini: …」の行に出す。
    fn ini_origin(&self) -> String {
        format!("DLL のフォルダの {INI_FILE}")
    }
    /// ローダーの`--script`が渡した台本ならその場所の説明。`Some`なら台本を読んだ後に移さない。
    fn explicit_script(&self) -> Option<String> {
        None
    }
    /// ソケットと受信スレッドを作り、ゲームのスレッドが使うセッションを組み込む。動き出すのは`start_net`から。
    /// ゲーム内のメニューを使う設定ではソケットを開かず、メニューだけを組み込む。
    /// `set_state_fn`: 乱数のシードを設定するゲームの関数のアドレス。戻り値は本ログに出す説明。
    fn arm_net(&mut self, _s: &NetSettings, _set_state_fn: u32) -> Result<String, String> {
        Err("ネットワークの実装が無い".to_string())
    }
    /// ネットワークを動かす（`NET_ON`を1にする）。
    fn start_net(&mut self) -> Result<(), String> {
        Err("ネットワークの実装が無い".to_string())
    }
    /// 立ち絵を動かすゲームの関数3つのアドレスを渡す（`th09_addr::PORTRAIT_SITES`の順）。3つとも入口のバイト列が合ったときだけ呼ばれる。
    /// 既定の実装は何もしない。DLLがカーソルを書き換えたときに立ち絵が付いて動かないだけで選択はできる。
    fn arm_portrait(&mut self, _fns: [u32; 3]) {}
    /// キーボードとパッドを読むゲームの関数poll（`0x0042B850`）のアドレスを渡す。入口のバイト列（`th09_addr::POLL_SITES`）が合ったときだけ呼ばれる。
    /// 既定の実装は何もしない。自分の入力は`0x0042BE40`で読む。
    fn arm_poll(&mut self, _addr: u32) {}
    /// rollbackに要るフックを書く（メモリの確保・解放・calloc・走査のcall・画面の差し替えの後の入口）。戻り値: 全部書けたかどうか。
    /// どの実行で書くかは`install_wish`が決める。
    /// **`arm_net`より先に呼ぶ。** 全部書けたときだけ、相手にrollbackができると伝える（HELLO）ため。
    /// 書けていないのに伝えると相手は予測で進むのにこちらは待つことになる。
    /// 既定の実装は何も書かずにfalseを返す。
    fn arm_rollback(
        &mut self,
        _s: &NetSettings,
        _hook_env: &mut dyn DetourEnv,
        _forbidden: &[AddrRange],
        _out: &mut dyn Write,
    ) -> bool {
        false
    }

    // ---- ペースと時刻のインターフェース（既定は「無し」）----
    /// フレームの待ちと時刻の記録のインターフェース（`pacing::install`から`pacing::finish`まで`run`が持つ）。
    fn pacing_host(&mut self) -> Option<Box<dyn crate::pacing::PacingHost>> {
        None
    }

    // ---- 文字の描画（既定は「無し」）----
    /// 文字の描画のインターフェース（`overlay::install`から`overlay::finish`まで`run`が持つ）。
    fn overlay_host(&mut self) -> Option<Box<dyn crate::overlay::OverlayHost>> {
        None
    }

    // ---- リプレイの自動保存（既定は「有効にしない」）----
    /// iniの`[replay]`が`enable = 1`なら自動保存を有効にする。戻り値は本ログに出す説明。設定がなければ`Ok(None)`。
    fn arm_replay(&mut self, _net: Option<&NetSettings>) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// 以前のバージョンが別のファイルに保存していた名前とルーム名をiniへ移す。`load_net`がiniを読む前に1回呼ぶ。戻り値は本ログに出す説明（名前とルーム名そのものは含めない）。
    fn migrate_legacy(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// OSのUIの言語（LANGID）。既定は日本語。
    fn os_langid(&mut self) -> u16 {
        0x0411
    }
}

/// 画面の言語を決めて保存する。iniの`[ui] lang`に従い、`auto`か読めないときはOSのUIの言語にする。
fn decide_lang(host: &mut dyn ScriptHost, text: &str, out: &mut dyn Write) {
    let setting = match higanr_core::ini::parse(text)
        .map_err(|e| e.to_string())
        .and_then(|i| higanr_core::lang::setting_in_ini(&i))
    {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(
                out,
                "言語: {INI_FILE} の [ui] 読み込み不能（{e}）。OS の言語に従います。"
            );
            LangSetting::Auto
        }
    };
    let lang = higanr_core::lang::resolve(setting, host.os_langid());
    crate::ui_lang::set(lang);
    let from = match setting {
        LangSetting::Fixed(_) => "ini の [ui] lang",
        LangSetting::Auto => "OS の UI の言語",
    };
    let _ = writeln!(detail_out(out), "言語: {}（{from}）", lang.word());
}

/// ネットワークの設定を読む。`None`ならネットワークなしで実行する。
/// `None`になるのは次のどれか: iniがない・`[netplay]`がない・`enable = 0`・読めない。理由は本ログに書く。
fn load_net(host: &mut dyn ScriptHost, out: &mut dyn Write) -> Option<NetSettings> {
    let _ = writeln!(detail_out(out), "ini: {}", host.ini_origin());
    for line in host.migrate_legacy() {
        let _ = writeln!(out, "設定: {line}");
    }
    let (text, host_notes) = match host.read_net_ini_noted() {
        Ok(None) => {
            let _ = writeln!(
                out,
                "ネットワーク: {INI_FILE} が無い（ネットワークなしで実行する）。"
            );
            return None;
        }
        Ok(Some(t)) => t,
        Err(why) => {
            let _ = writeln!(
                out,
                "ネットワーク: {INI_FILE} 読み込み不能（{why}）。ネットワークなしで実行します。"
            );
            return None;
        }
    };
    let log_notes = |out: &mut dyn Write, notes: &[higanr_core::ini_lenient::IniNote]| {
        for n in notes {
            let _ = writeln!(out, "ネットワーク: {}", n.log_text());
        }
    };
    match net_config::from_text(&text) {
        Ok(None) => {
            log_notes(out, &host_notes);
            let _ = writeln!(
                out,
                "ネットワーク: {INI_FILE} に [{SECTION}] が無いか enable = 1 でない（ネットワークなしで実行する）。"
            );
            None
        }
        Ok(Some(mut s)) => {
            // 前処理で捨てた行と、読むときに既定の値へ戻した行をまとめてメニューとログの両方に出す。
            let mut notes = host_notes;
            notes.append(&mut s.ini_notes);
            notes.sort_by_key(|n| n.line);
            log_notes(out, &notes);
            s.ini_notes = notes;
            decide_lang(host, &text, out);
            let _ = writeln!(out, "ネットワーク: 設定を読み込みました（{}）", s.text());
            let _ = writeln!(
                out,
                "通知音の音量: {}",
                crate::notify_win::set_volume(s.chime_volume)
            );
            Some(s)
        }
        Err(e) => {
            log_notes(out, &host_notes);
            let _ = writeln!(
                out,
                "ネットワーク: {INI_FILE} の [{SECTION}] 読み込み不能（{e}）。ネットワークなしで実行します。"
            );
            None
        }
    }
}

/// 開始のフックを書き、ネットワークのセッションを組み込む（まだ動かさない）。`Err`ならネットワークなしで実行する。
/// `start_hook`には開始のフックを書けたかどうかを入れる。
/// `Err`でも開始のフックは残ることがある。`NET_ON`が0の間は回数を数えて元の飛び先へ飛ぶだけ。
fn install_net(
    hook_env: &mut dyn DetourEnv,
    host: &mut dyn ScriptHost,
    sites: &[SiteDef],
    forbidden: &[AddrRange],
    s: &NetSettings,
    start_hook: &mut Wrote,
    out: &mut dyn Write,
) -> Result<(), String> {
    let find = |name: &str| sites.iter().find(|d| d.name == name);
    let (Some(mdef), Some(sdef)) = (find(MATCH_START_SITE), find(SET_STATE_SITE)) else {
        let _ = writeln!(
            out,
            "ネットワーク: 表に {MATCH_START_SITE} か {SET_STATE_SITE} の行が無いので開きません。"
        );
        return Err(format!(
            "表に {MATCH_START_SITE} か {SET_STATE_SITE} の行が無い"
        ));
    };
    let r = hook::install_match_hook(hook_env, mdef);
    hook::write_report(out, mdef, &r);
    if !r.written() {
        *start_hook = Wrote::Refused;
        let _ = writeln!(
            out,
            "ネットワーク: 開始のフックが書けなかったので開きません。"
        );
        return Err("開始のフックが書けませんでした".to_string());
    }
    *start_hook = Wrote::Written;
    // `arm_net`より先に書く。相手に伝える同期方式が書けたかどうかで変わる。
    host.arm_rollback(s, hook_env, forbidden, out);
    match host.arm_net(s, sdef.addr) {
        Ok(desc) => {
            // 観戦の準備に失敗したことは簡潔なログにも残す。
            let o: &mut dyn Write = if crate::spectate_host::note_has_problem(&desc) {
                out
            } else {
                &mut detail_out(out)
            };
            let _ = writeln!(
                o,
                "ネットワーク: {desc}。set_state 0x{:08X}。動かすのは分岐を開く直前です。",
                sdef.addr
            );
            Ok(())
        }
        Err(why) => {
            let _ = writeln!(
                out,
                "ネットワーク: 開けませんでした（{why}）。ネットワークなしで実行します。"
            );
            Err(why)
        }
    }
}

/// フック地点のバイト列を照合する。合えば`None`、合わないか読めなければその理由。
fn site_refusal(env: &mut dyn Env, def: &SiteDef) -> Option<String> {
    let actual = env.read(def.addr, def.expected.len());
    match judge(def, actual.as_deref()) {
        SiteOutcome::Match => None,
        SiteOutcome::Mismatch { actual } => Some(format!(
            "0x{:08X} が不一致 実際 = {} / 期待 = {}",
            def.addr,
            hex_bytes(&actual),
            hex_bytes(def.expected)
        )),
        SiteOutcome::Unreadable => Some(format!("0x{:08X} が読めない", def.addr)),
    }
}

/// 立ち絵を動かすゲームの関数3つの入口を照合し、全部合ったときだけ`host`へ渡す。`arm_net`の後`start_net`の前に呼ぶ。
/// 1つでも合わなければ理由をログに書く。DLLがカーソルを書き換えたときに立ち絵が付いて動かないだけで選択はできる。
/// `SITES`は1行でも合わないとフックを全部やめる表なので、立ち絵の関数は入れない。ここでやめたいのは立ち絵だけ。
fn arm_portrait(env: &mut dyn Env, host: &mut dyn ScriptHost, out: &mut dyn Write) {
    let mut fns = [0u32; 3];
    for (slot, name) in fns.iter_mut().zip([
        PORTRAIT_SLIDE_SITE,
        PORTRAIT_SLIDE_BACK_SITE,
        PORTRAIT_MARKER_SITE,
    ]) {
        let Some(def) = PORTRAIT_SITES.iter().find(|d| d.name == name) else {
            let _ = writeln!(out, "立ち絵の追随: 入れません（表に {name} の行が無い）。");
            return;
        };
        if let Some(why) = site_refusal(env, def) {
            let _ = writeln!(
                out,
                "立ち絵の追随: 入れません（{name} {why}）。選択そのものは今までどおりです。"
            );
            return;
        }
        *slot = def.addr;
    }
    host.arm_portrait(fns);
    let _ = writeln!(
        detail_out(out),
        "立ち絵の追随: 設置しました（決定の tick にカーソルを書いたとき、立ち絵 0x{:08X} / 0x{:08X} と席の目印 0x{:08X} を呼びます。3 本の入口のバイト列が一致）",
        fns[0],
        fns[1],
        fns[2]
    );
}

/// ゲームの関数pollの入口を照合し、合ったときだけ`host`へ渡す。`arm_net`の後`start_net`の前に呼ぶ。
/// 合わなければ理由をログに書き、自分の入力は`0x0042BE40`で読む。ネットワークは開いたままにする。
/// 両者とも自分で読んだ入力ワードを送るので読み方が違っても同期はずれない。
/// 別の表（`POLL_SITES`）にする理由は`th09_addr::POLL_SITES`にある。
fn arm_poll(env: &mut dyn Env, host: &mut dyn ScriptHost, out: &mut dyn Write) {
    let Some(def) = POLL_SITES.iter().find(|d| d.name == POLL_SITE) else {
        let _ = writeln!(
            out,
            "poll: 未使用（表に {POLL_SITE} の行が無い）。ローカル入力は 0x0042BE40 のままです。"
        );
        return;
    };
    if let Some(why) = site_refusal(env, def) {
        let _ = writeln!(
            out,
            "poll: 未使用（{why}）。ローカル入力は 0x0042BE40 のままです。"
        );
        return;
    }
    host.arm_poll(def.addr);
    let _ = writeln!(
        detail_out(out),
        "poll: 使用します（0x{:08X} の先頭 {} バイトが一致）。自分の入力は 1P の設定どおりに、席 0 の poll で読みます",
        def.addr,
        def.expected.len()
    );
}

/// 台本を読む。使えなければ理由をログに書いて`None`を返す（台本なしで実行する）。本文もログに書く。
/// `script.txt`は中身を調べる前に移す。残すと次の実行でも読まれてキーを押してしまう。移せなければ使わない。
/// ローダーの`--script`が渡した台本は移さない。同じPCで動かす2つのゲームがそれぞれ自分の分を持つため。
pub fn load_script(host: &mut dyn ScriptHost, out: &mut dyn Write) -> Option<Script> {
    let bytes = match host.read_script() {
        Ok(None) => {
            let _ = writeln!(
                detail_out(out),
                "台本: script.txt がありません（台本なしで実行します）"
            );
            return None;
        }
        Ok(Some(b)) => b,
        Err(why) => {
            let _ = writeln!(
                out,
                "台本: script.txt 読み込み不能（{why}）。台本なしで実行します。"
            );
            return None;
        }
    };
    if let Some(from) = host.explicit_script() {
        let _ = writeln!(
            detail_out(out),
            "台本: {from}（{} バイト）を読み込みました（ローダーが渡した台本なので移動しません）",
            bytes.len()
        );
    } else {
        match host.move_script() {
            Ok(name) => {
                let _ = writeln!(
                    detail_out(out),
                    "台本: script.txt（{} バイト）を読み込み、{name} へ移動しました",
                    bytes.len()
                );
            }
            Err(why) => {
                let _ = writeln!(
                    out,
                    "台本: script.txt の移行不能（{why}）。使いません（台本なしで実行する）。"
                );
                return None;
            }
        }
    }
    let text = match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(e) => {
            let _ = writeln!(
                out,
                "台本: UTF-8 でない（先頭から {} バイトの後）ので使いません（台本なしで実行する）。",
                e.utf8_error().valid_up_to()
            );
            return None;
        }
    };
    // 先頭のBOM（メモ帳が付けることがある）は読まない。
    let body = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    let _ = writeln!(
        detail_out(out),
        "台本の本文（{} 行）:",
        body.lines().count()
    );
    for (i, l) in body.lines().enumerate() {
        let _ = writeln!(detail_out(out), "  {:>4}| {l}", i + 1);
    }
    match parse(body) {
        Ok(s) => {
            let _ = writeln!(
                detail_out(out),
                "台本: 読み込み成功（{} 段、settle = {} tick）",
                s.steps.len(),
                s.settle
            );
            Some(s)
        }
        Err(e) => {
            let _ = writeln!(out, "台本: 読み込み不能（{e}）。台本なしで実行します。");
            None
        }
    }
}

/// 台本を読んで登録する。フックを書く前に呼ぶ。戻り値は台本の段階の数と撮影のバッファを確保できたかどうか。
fn arm_script(
    host: &mut dyn ScriptHost,
    sites: &[SiteDef],
    out: &mut dyn Write,
) -> Option<(usize, bool)> {
    let script = load_script(host, out)?;
    let steps = script.steps.len();
    let addr_of = |name: &str| sites.iter().find(|d| d.name == name).map(|d| d.addr);
    let (Some(feed), Some(local)) = (addr_of(FEED_SITE), addr_of(LOCAL_INPUT_SITE)) else {
        let _ = writeln!(
            out,
            "台本: 表に {FEED_SITE} か {LOCAL_INPUT_SITE} の行が無いので使いません。"
        );
        return None;
    };
    let shots = match host.prepare_shots() {
        Ok(()) => {
            let _ = writeln!(detail_out(out), "撮影: 保存用のバッファ 4 枚を確保しました");
            true
        }
        Err(why) => {
            let _ = writeln!(
                out,
                "撮影: 置き場の用意不可（{why}）。台本は動かしますが撮影はしません。"
            );
            false
        }
    };
    if let Err(why) = host.arm(script, feed, local) {
        let _ = writeln!(out, "台本: 用意不可（{why}）、使いません。");
        return None;
    }
    let _ = writeln!(
        detail_out(out),
        "台本: 入れ物とアドレスを設定しました（feed 0x{feed:08X} / ローカル入力 0x{local:08X}）。分岐は 2 つのフックを書いた後に開きます"
    );
    Some((steps, shots))
}

/// 台本のないネットワーク実行で入力の入口が使うアドレスだけを登録する。`Err`ならネットワークを開かない。
fn arm_io(host: &mut dyn ScriptHost, sites: &[SiteDef], out: &mut dyn Write) -> Result<(), String> {
    let addr_of = |name: &str| sites.iter().find(|d| d.name == name).map(|d| d.addr);
    let (Some(feed), Some(local)) = (addr_of(FEED_SITE), addr_of(LOCAL_INPUT_SITE)) else {
        let _ = writeln!(
            out,
            "ネットワーク: 表に {FEED_SITE} か {LOCAL_INPUT_SITE} の行が無いので開きません。"
        );
        return Err(format!("表に {FEED_SITE} か {LOCAL_INPUT_SITE} の行が無い"));
    };
    match host.arm_io(feed, local) {
        Ok(()) => {
            let _ = writeln!(
                detail_out(out),
                "ネットワーク: 台本なしで開きます（自分のワードはローカル入力 0x{local:08X}、選択の画面は人の押下を送ります）。アドレスを設定しました（feed 0x{feed:08X}）"
            );
            Ok(())
        }
        Err(why) => {
            let _ = writeln!(
                out,
                "ネットワーク: アドレスの設定不能（{why}）。開きません。"
            );
            Err(format!("アドレスの設定不能（{why}）"))
        }
    }
}

/// ネットワークを動かし、自動保存を有効にする。分岐を開く直前に呼ぶ。戻り値: ネットワークを動かせたかどうか。
/// どちらの結果も試験のまとめに使う`game`へ書く。
fn start_net_and_replay(
    host: &mut dyn ScriptHost,
    net: Option<&NetSettings>,
    game: &mut GameFacts,
    out: &mut dyn Write,
) -> bool {
    // `NET_ON`は分岐を開く前に1にする。開始のフックは`NET_ON`を、入力の入口は`SCRIPT_ON`を見る。
    let mut net_on = false;
    if game.net == Setup::On {
        match host.start_net() {
            Ok(()) => {
                net_on = true;
                let _ = writeln!(
                    detail_out(out),
                    "ネットワーク: 動かしました（NET_ON = 1）。接続したら止める地点で SELECT を送り合い、マッチは lockstep で進みます"
                );
            }
            Err(why) => {
                let _ = writeln!(out, "ネットワーク: 動かせません（{why}）。");
                game.net = Setup::Failed(format!("動かせませんでした（{why}）"));
            }
        }
    }
    // リプレイの自動保存。iniの`[replay]`に`enable = 1`があるときだけ有効になる。
    match host.arm_replay(net) {
        Ok(Some(desc)) => {
            let _ = writeln!(detail_out(out), "自動保存: {desc}");
            game.replay = Setup::On;
        }
        Ok(None) => {
            let _ = writeln!(
                detail_out(out),
                "自動保存: 未設置（ini の [replay] に enable = 1 がありません）"
            );
            game.replay = Setup::NotConfigured;
        }
        Err(why) => {
            let _ = writeln!(out, "自動保存: 入れられません（{why}）。");
            game.replay = Setup::Failed(why);
        }
    }
    net_on
}

/// 試験のまとめを本ログに書く。`run`のどの出口でも本ログの最後の行の前に1回呼ぶ。
fn write_final_trial(
    out: &mut dyn Write,
    rec: &mut dyn RecordEnv,
    game: &GameFacts,
    pace_end: Option<PaceEnd>,
) {
    let net = rec.net_status().map(|(s, _)| s);
    let facts = observe::trial_facts(game, rec, net, pace_end, Stage::Final);
    let _ = write!(out, "{}", trial_summary::render(&facts));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// 何も書いていない。
    NotInstalled,
    /// rel32を書いた（フックは残る）。
    Installed,
}

/// フックを書いてよいかどうかを照合の結果から決める。
/// `checked_sites`がtrueなのはexeの同定・image base・表の検査が全部通ったとき。さらに表の全行が一致している必要がある。
pub fn ready_to_install(s: &Summary, sites: &[SiteDef]) -> Result<(), &'static str> {
    if !s.checked_sites {
        return Err("同定・image base・表の検査が全通過でない");
    }
    if sites.is_empty() || s.total != sites.len() {
        return Err("表の全行を照合していない");
    }
    if s.matched != s.total || s.mismatched != 0 || s.unreadable != 0 {
        return Err("一致しないフック地点がある");
    }
    Ok(())
}

/// 入口に読ませるウィンドウのアドレスを決める。入口は`+0x2C`（現在時刻）と`+0x3C`（期限）から8バイトずつ読む。
/// 読めなければログに書いて0を返す。0なら入口はウィンドウを読まずに0を記録する。
fn checked_window(env: &mut dyn Env, window: u32, out: &mut dyn Write) -> u32 {
    if window == 0 {
        let _ = writeln!(
            out,
            "ウィンドウ: アドレスが 0 です。ウィンドウの 2 欄は 0 を書きます。"
        );
        return 0;
    }
    let Some(b) = env.read(window, WINDOW_SPAN as usize) else {
        let _ = writeln!(
            out,
            "ウィンドウ: 0x{window:08X} から 0x{WINDOW_SPAN:X} バイトを読めません。入口にはウィンドウを読ませず（ウィンドウの 2 欄は 0 を書く）。"
        );
        return 0;
    };
    let f = |off: u32| {
        let o = off as usize;
        b.get(o..o + 8)
            .and_then(|s| s.try_into().ok())
            .map(f64::from_le_bytes)
    };
    let _ = writeln!(
        detail_out(out),
        "ウィンドウ: 0x{window:08X}（設置前の値: 現在時刻 +0x{WINDOW_NOW:X} = {:?} / 期限 +0x{WINDOW_DEADLINE:X} = {:?}）",
        f(WINDOW_NOW),
        f(WINDOW_DEADLINE)
    );
    window
}

/// コピーの表を調べ、使える表を返す。1行でも使えなければログに書いて0行を返す。0行なら入口は何もコピーしない。
/// 0行でもフックは書く。tickの時刻などの記録はコピーがなくても取れる。
fn checked_copies(env: &mut dyn Env, rows: &[CopyRow], out: &mut dyn Write) -> Vec<CopyRow> {
    match check_copy_table(rows, |a, len| env.read(a, len as usize).is_some()) {
        Ok(()) => {
            let _ = writeln!(
                detail_out(out),
                "コピーの表: {} 行（合計 {} バイト）が枠に収まり、元が読めることを設置前にチェックしました: {}",
                rows.len(),
                rows.iter().map(|r| r.len).sum::<u32>(),
                rows.iter().map(row_text).collect::<Vec<_>>().join(" / ")
            );
            rows.to_vec()
        }
        Err(e) => {
            let _ = writeln!(
                out,
                "★★★ コピーの表の作成不能（{}）。入口は何もコピーしません（件数 0）。_ticks.csv のコピーの列と _changes.csv は空になります。フックの設置は続けます。 ★★★",
                e.text()
            );
            Vec::new()
        }
    }
}

/// `run`が使うフック地点の名前（`th09_addr::SITES`の行）。
#[derive(Debug, Clone, Copy)]
pub struct Sites<'a> {
    /// callの飛び先を差し替える行。ゲームの`on_tick`が`poll_all`（入力と待ち）を呼ぶ所（`th09_addr::HOOK_SITE`）。
    pub hook_site: &'a str,
    /// inline detourを書く描画の行（`draw_before_endscene`）。
    pub draw_site: &'a str,
    /// 描画だけのフレームの出口の行（`render_only_exit`）。書き換えずに照合だけをしてアドレスを入口に渡す。
    pub exit_site: &'a str,
}

/// 描画だけのフレームの出口のアドレス。表に行がなければ0（入口は戻りアドレスを替えない）。
/// 全地点の一致は`ready_to_install`が先に調べているのでここでは照合しない。
fn render_only_exit(sites: &[SiteDef], exit_site: &str, out: &mut dyn Write) -> u32 {
    match sites.iter().find(|d| d.name == exit_site) {
        Some(d) => {
            let _ = writeln!(
                detail_out(out),
                "描画だけのフレームの出口: 0x{:08X}（{} が照合で一致。入口に設定します）",
                d.addr,
                exit_site
            );
            d.addr
        }
        None => {
            let _ = writeln!(
                out,
                "描画だけのフレームの出口: 非設置（表に {exit_site} の行が無い。入口は戻りアドレスを替えない）。"
            );
            0
        }
    }
}

/// 1回の実行。手順はファイルの先頭にある。ログの行は`out`に書く（書けなくても続ける）。
/// `window`: 入口がtickごとに読むウィンドウのアドレス / `copies`: 入口が記録へコピーする表 / `seconds`: 台本もネットワークもない実行の計測の秒数
///
/// 途中でできないことがあったとき:
/// - 設置の条件が通らない（花映塚でない・自己検査など）: 何も書かない。`script.txt`にも触らない
/// - 入力の地点のcallを書けない: 分岐を開かずに終わる
/// - 描画のdetourを書けない: callのフックは残し、撮影なしで続ける
///
/// 計測の長さ:
/// - 台本のある実行: 台本が終わるか止まってから10秒。上限は`SCRIPT_MAX_SECONDS`
/// - 台本のないネットワーク実行: ネットワークが終わってから10秒。上限を付けると人が長く遊んだときに本ログが途中で止まるので付けない
/// - 台本があり`after_script = keep`: 台本の後もネットワークを閉じない。両方が終わってから10秒。上限は台本のある実行と同じ
#[allow(clippy::too_many_arguments)] // 実行の入力を1か所で渡す
pub fn run(
    env: &mut dyn Env,
    hook_env: &mut dyn DetourEnv,
    rec: &mut dyn RecordEnv,
    script: &mut dyn ScriptHost,
    sites: &[SiteDef],
    forbidden: &[AddrRange],
    expected_image_base: u32,
    sites_used: Sites<'_>,
    window: u32,
    copies: &[CopyRow],
    seconds: u32,
    out: &mut dyn Write,
) -> End {
    let summary = probe::run(env, sites, forbidden, expected_image_base, out);
    // 試験のまとめに書く材料。設置までに分かったことから入れる。
    let mut game = GameFacts {
        ident: summary.ident,
        sites_checked: summary.checked_sites,
        sites_total: summary.total,
        sites_matched: summary.matched,
        sites_bad: summary.bad_sites.clone(),
        ..GameFacts::default()
    };
    if let Err(why) = ready_to_install(&summary, sites) {
        let _ = writeln!(out, "フックの設置: 未実行（{why}）。");
        let _ = writeln!(
            detail_out(out),
            "台本: 非設置のため script.txt には触りません"
        );
        write_final_trial(out, rec, &game, None);
        return End::NotInstalled;
    }
    let Some(def) = sites.iter().find(|d| d.name == sites_used.hook_site) else {
        let _ = writeln!(
            out,
            "フックの設置: 未実行（表に {} の行が無い）。",
            sites_used.hook_site
        );
        // 表に行がないのはビルドの誤り。何も書いていないのでまとめの「フックの設置」は断ったときと同じ×にする。
        game.input_hook = Wrote::Refused;
        write_final_trial(out, rec, &game, None);
        return End::NotInstalled;
    };
    let window = checked_window(env, window, out);
    let copies = checked_copies(env, copies, out);
    let exit = render_only_exit(sites, sites_used.exit_site, out);
    let armed = arm_script(script, sites, out);
    let net_settings = load_net(script, out);
    // 計測で最初に読む記録の番号。フックを書く前に取るので書いてから計測が始まるまでの記録も読める。
    let first_seq = rec.next_seq();
    let report = hook::install_call_hook(hook_env, def, window, &copies, exit);
    hook::write_report(out, def, &report);
    if !report.written() {
        if armed.is_some() {
            let _ = writeln!(
                out,
                "台本: フックの設置が断られたので動かしません（分岐は開かない）。"
            );
        }
        game.input_hook = Wrote::Refused;
        write_final_trial(out, rec, &game, None);
        return End::NotInstalled;
    }
    game.input_hook = Wrote::Written;
    let mut draw_written = false;
    match sites.iter().find(|d| d.name == sites_used.draw_site) {
        Some(draw_def) => {
            let dr = detour::install_detour(hook_env, draw_def, forbidden);
            detour::write_report(out, draw_def, &dr);
            draw_written = dr.written();
            game.draw_hook = if draw_written {
                Wrote::Written
            } else {
                Wrote::Refused
            };
            if !dr.written() {
                let _ = writeln!(
                    out,
                    "inline detour: 描画のフック地点が書けませんでした（描画のリングバッファは空です。計測は続けます）。"
                );
            }
        }
        None => {
            let _ = writeln!(
                out,
                "inline detour: 非設置（表に {} の行が無い。描画のリングバッファは空）。",
                sites_used.draw_site
            );
        }
    }
    // 文字の描画。iniの`[overlay]`が`enable = 1`で描画のdetourを書けたときだけ有効になる。
    let mut overlay = script.overlay_host();
    let overlay_on = overlay
        .as_deref_mut()
        .is_some_and(|o| crate::overlay::install(o, draw_written, out));
    // フレームの待ちと時刻の記録。どう待つかは`pacing.rs`の先頭にある。フックを書けなくても計測は続ける。
    let mut pacing = script.pacing_host();
    if let Some(p) = pacing.as_deref_mut() {
        let pi = crate::pacing::install(hook_env, p, out);
        game.pacing = Pacing {
            kind: match pi.installed {
                Installed::Nothing => PaceKind::Nothing,
                Installed::Stamps => PaceKind::Stamps,
                Installed::Paced => PaceKind::Paced,
            },
            requested: pi.requested.map(|m| m.name()),
            used: pi.used.map(|m| m.name()),
        };
    }
    // ネットワークの組み込み。入力の関数のアドレスは台本があれば`arm_script`が登録済み。なければここで`arm_io`が登録する。
    // 台本のない実行では選択の画面もマッチも人の入力を使う。
    game.net = match &net_settings {
        None => Setup::NotConfigured,
        Some(s) => {
            let placed = if armed.is_some() {
                Ok(())
            } else {
                arm_io(script, sites, out)
            };
            match placed.and_then(|()| {
                install_net(
                    hook_env,
                    script,
                    sites,
                    forbidden,
                    s,
                    &mut game.start_hook,
                    out,
                )
            }) {
                Ok(()) => Setup::On,
                Err(why) => Setup::Failed(why),
            }
        }
    };
    // 立ち絵の関数とpollを渡す。ネットワークを使わない実行の入力の読み方は変えない。
    if game.net == Setup::On {
        arm_portrait(env, script, out);
        arm_poll(env, script, out);
    }
    // ネットワークのある実行の長さ。上限（`max`）を付けるのは台本があるとき（検査と実機の検証）だけ。
    let net_len = |steps: usize, feed_first: u32, max: Option<u32>| RunLen::Net {
        tail: SCRIPT_TAIL_SECONDS,
        max,
        steps,
        feed_first,
    };
    let keep = net_settings
        .as_ref()
        .is_some_and(|s| s.after_script == AfterScript::Keep);
    let len = match armed {
        None if net_settings.is_none() => RunLen::Fixed(seconds),
        None => {
            // ネットワークを動かせたときだけ分岐を開く。
            let feed_first = rec.feed_next_seq();
            if start_net_and_replay(script, net_settings.as_ref(), &mut game, out) {
                match script.start() {
                    Ok(()) => {
                        let _ = writeln!(
                            detail_out(out),
                            "ネットワーク: 分岐を開きました（SCRIPT_ON = 1）。台本はありません。人の入力で選択を押し、マッチをします"
                        );
                    }
                    Err(why) => {
                        let _ = writeln!(out, "ネットワーク: 分岐を開けません（{why}）。");
                    }
                }
            } else {
                let _ = writeln!(out, "ネットワーク: 開けなかったので分岐は開きません。");
            }
            net_len(0, feed_first, None)
        }
        Some((steps, shots_ready)) => {
            if draw_written && shots_ready {
                script.shots_on();
                let _ = writeln!(
                    detail_out(out),
                    "撮影: 有効にしました（描画の入口でコピーします）"
                );
            } else {
                let _ = writeln!(
                    detail_out(out),
                    "撮影: 未実行（描画の detour を{}・バッファを{}）。台本は動かします",
                    if draw_written {
                        "書けました"
                    } else {
                        "書けませんでした"
                    },
                    if shots_ready {
                        "確保しました"
                    } else {
                        "確保できませんでした"
                    }
                );
            }
            let net_on = start_net_and_replay(script, net_settings.as_ref(), &mut game, out);
            // 計測で最初に読むfeedの記録の番号。分岐を開く前に取る。
            let feed_first = rec.feed_next_seq();
            match script.start() {
                Ok(()) => {
                    let _ = writeln!(
                        detail_out(out),
                        "台本: 分岐を開きました（SCRIPT_ON = 1）。ここから台本で押し、人の入力はゲームに届きません{}",
                        if net_on && keep {
                            "（after_script = keep: 台本が最後の段まで押した後はネットワークを閉じず、人の入力で続きます）"
                        } else {
                            ""
                        }
                    );
                    if net_on && keep {
                        net_len(steps, feed_first, Some(SCRIPT_MAX_SECONDS))
                    } else {
                        RunLen::Script {
                            tail: SCRIPT_TAIL_SECONDS,
                            max: SCRIPT_MAX_SECONDS,
                            steps,
                            feed_first,
                        }
                    }
                }
                Err(why) => {
                    let _ = writeln!(
                        out,
                        "台本: 分岐を開けません（{why}）。台本なしで計測します。"
                    );
                    if net_settings.is_some() {
                        net_len(steps, feed_first, Some(SCRIPT_MAX_SECONDS))
                    } else {
                        RunLen::Fixed(seconds)
                    }
                }
            }
        }
    };
    observe::run_len(hook_env, rec, first_seq, out, len, &game);
    let pace_end = pacing
        .as_deref_mut()
        .and_then(|p| crate::pacing::finish(p, out));
    if let (true, Some(o)) = (overlay_on, overlay.as_deref_mut()) {
        crate::overlay::finish(o, out);
    }
    write_final_trial(out, rec, &game, pace_end);
    End::Installed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hook::tests::FakeHook;
    use crate::observe::tests::FakeRecord;
    use crate::probe::IdentOutcome;
    use crate::probe::tests::Fake;
    use crate::th09_addr::{FORBIDDEN, HOOK_SITE, IMAGE_BASE, SITES, WINDOW_ADDR};
    use crate::ticks::COPY_TABLE;
    use higanr_core::lang::Lang;
    use higanr_core::pe::{IdentField, IdentMismatch};

    fn with_copies(env: &mut Fake) {
        for r in COPY_TABLE {
            env.mem.insert(r.src, vec![0u8; r.len as usize]);
        }
    }

    fn with_window(env: &mut Fake) {
        let mut b = vec![0u8; WINDOW_SPAN as usize];
        b[WINDOW_NOW as usize..WINDOW_NOW as usize + 8].copy_from_slice(&1.5f64.to_le_bytes());
        b[WINDOW_DEADLINE as usize..WINDOW_DEADLINE as usize + 8]
            .copy_from_slice(&(1.5f64 + 1.0 / 60.0).to_le_bytes());
        env.mem.insert(WINDOW_ADDR, b);
    }

    fn fake_hook_for_real_row() -> FakeHook {
        let def = SITES.iter().find(|d| d.name == HOOK_SITE).unwrap();
        let mut h = FakeHook::new(2);
        h.mem_base = def.addr;
        h.mem[..5].copy_from_slice(def.expected);
        h.counter_fn = |now| (now / 1000 * 60) as u32;
        h
    }

    fn run_both(env: &mut Fake, h: &mut FakeHook, sites: &[SiteDef]) -> (End, String) {
        run_with(env, h, sites, &mut FakeScript::default())
    }

    /// 偽の台本のインターフェース。呼ばれた順を`events`に残す。
    #[derive(Default)]
    pub(crate) struct FakeScript {
        pub file: Option<Vec<u8>>,
        pub read_fail: bool,
        pub move_fail: bool,
        pub shots_fail: bool,
        pub arm_fail: bool,
        pub events: Vec<String>,
        pub armed: Option<(usize, u32, u32)>,
        pub ini: Option<String>,
        /// trueなら本物と同じように誤りの行を空行にする前処理（`ini_lenient::clean`）をしてから返す。
        pub clean_ini: bool,
        pub ini_reads: u32,
        pub net_arm_fail: bool,
        /// `arm_net`が返す文（Noneなら既定の合成の文）。
        pub net_desc: Option<String>,
        /// ネットワークのセッションを組み込んだときの設定とset_stateのアドレス。
        pub net_armed: Option<(NetSettings, u32)>,
        /// ローダーが渡した台本の場所とiniの場所の説明。Noneなら既定（DLLのフォルダ）。
        pub explicit: Option<String>,
        pub ini_from: Option<String>,
        pub io_fail: bool,
        /// 台本なしで設定した関数のアドレス（feed, ローカル入力）。
        pub io_armed: Option<(u32, u32)>,
        pub net_start_fail: bool,
        pub portrait_armed: Option<[u32; 3]>,
        /// 素のpollの入口を渡されたとき（`events`には入れない）。
        pub poll_armed: Option<u32>,
        /// `migrate_legacy`が返す文。
        pub migrate_logs: Vec<String>,
        /// `migrate_legacy`を呼んだ回数と、iniを最初に読んだときのその回数。
        pub migrate_calls: u32,
        pub migrate_calls_at_read: Option<u32>,
        /// OSのUIの言語（LANGID）。Noneなら日本語（0x0411）。
        pub os_langid: Option<u16>,
    }

    impl ScriptHost for FakeScript {
        fn migrate_legacy(&mut self) -> Vec<String> {
            self.migrate_calls += 1;
            self.migrate_logs.clone()
        }
        fn os_langid(&mut self) -> u16 {
            self.os_langid.unwrap_or(0x0411)
        }
        fn read_script(&mut self) -> Result<Option<Vec<u8>>, String> {
            self.events.push("read".to_string());
            if self.read_fail {
                return Err("合成の失敗".to_string());
            }
            Ok(self.file.clone())
        }
        fn move_script(&mut self) -> Result<String, String> {
            self.events.push("move".to_string());
            if self.move_fail {
                return Err("合成の失敗".to_string());
            }
            Ok("synthetic_script.txt".to_string())
        }
        fn prepare_shots(&mut self) -> Result<(), String> {
            self.events.push("prepare".to_string());
            if self.shots_fail {
                return Err("合成の失敗".to_string());
            }
            Ok(())
        }
        fn arm(&mut self, script: Script, feed_fn: u32, local_fn: u32) -> Result<(), String> {
            self.events.push("arm".to_string());
            if self.arm_fail {
                return Err("合成の失敗".to_string());
            }
            self.armed = Some((script.steps.len(), feed_fn, local_fn));
            Ok(())
        }
        fn arm_io(&mut self, feed_fn: u32, local_fn: u32) -> Result<(), String> {
            self.events.push("arm_io".to_string());
            if self.io_fail {
                return Err("合成の失敗".to_string());
            }
            self.io_armed = Some((feed_fn, local_fn));
            Ok(())
        }
        fn shots_on(&mut self) {
            self.events.push("shots_on".to_string());
        }
        fn start(&mut self) -> Result<(), String> {
            self.events.push("start".to_string());
            Ok(())
        }
        fn read_net_ini(&mut self) -> Result<Option<String>, String> {
            self.ini_reads += 1;
            self.migrate_calls_at_read.get_or_insert(self.migrate_calls);
            Ok(self.ini.clone())
        }
        fn read_net_ini_noted(
            &mut self,
        ) -> Result<Option<(String, Vec<higanr_core::ini_lenient::IniNote>)>, String> {
            let text = self.read_net_ini()?;
            Ok(text.map(|t| {
                if self.clean_ini {
                    let c = higanr_core::ini_lenient::clean(&t);
                    (c.text, c.notes)
                } else {
                    (t, Vec::new())
                }
            }))
        }
        fn arm_net(&mut self, s: &NetSettings, set_state_fn: u32) -> Result<String, String> {
            self.events.push("arm_net".to_string());
            if self.net_arm_fail {
                return Err("合成の失敗".to_string());
            }
            self.net_armed = Some((s.clone(), set_state_fn));
            Ok(self.net_desc.clone().unwrap_or_else(|| {
                "受信ソケット 127.0.0.1:1 を開き、箱を置いた（合成）".to_string()
            }))
        }
        fn start_net(&mut self) -> Result<(), String> {
            self.events.push("start_net".to_string());
            if self.net_start_fail {
                return Err("合成の失敗".to_string());
            }
            Ok(())
        }
        fn arm_portrait(&mut self, fns: [u32; 3]) {
            self.events.push("arm_portrait".to_string());
            self.portrait_armed = Some(fns);
        }
        fn arm_poll(&mut self, addr: u32) {
            self.poll_armed = Some(addr);
        }
        fn ini_origin(&self) -> String {
            self.ini_from
                .clone()
                .unwrap_or_else(|| "DLL のフォルダの HiganRTool.ini（合成）".to_string())
        }
        fn explicit_script(&self) -> Option<String> {
            self.explicit.clone()
        }
    }

    fn run_with(
        env: &mut Fake,
        h: &mut FakeHook,
        sites: &[SiteDef],
        script: &mut FakeScript,
    ) -> (End, String) {
        let mut rec = FakeRecord::new(Vec::new(), 0);
        let mut out = Vec::new();
        let end = run(
            env,
            h,
            &mut rec,
            script,
            sites,
            FORBIDDEN,
            IMAGE_BASE,
            Sites {
                hook_site: HOOK_SITE,
                draw_site: "draw_before_endscene",
                exit_site: "render_only_exit",
            },
            WINDOW_ADDR,
            &COPY_TABLE,
            60,
            &mut out,
        );
        (end, String::from_utf8(out).unwrap())
    }

    #[test]
    fn installs_and_observes_when_everything_matches() {
        let def = SITES.iter().find(|d| d.name == HOOK_SITE).unwrap();
        let crate::sites::Use::CallRel32 { original_target } = def.kind else {
            panic!("{HOOK_SITE} が call 先の差し替えの行でない");
        };
        let mut env = Fake::all_match();
        with_window(&mut env);
        with_copies(&mut env);
        let mut h = fake_hook_for_real_row();
        let (end, log) = run_both(&mut env, &mut h, SITES);
        assert_eq!(end, End::Installed);
        assert_eq!(h.writes, 1);
        assert_eq!(h.set_original, Some(original_target));
        assert_eq!(h.set_window, Some(WINDOW_ADDR));
        assert_eq!(h.set_copies, Some(COPY_TABLE.to_vec()));
        assert!(
            log.contains(
                "コピーの表: 6 行（合計 548 バイト）が枠に収まり、元が読めることを設置前にチェックしました"
            ),
            "{log}"
        );
        assert_eq!(h.writes_before_setup, 0);
        assert_eq!(h.written_at, Some(def.addr + 1));
        assert!(
            log.contains(&format!(
                "ウィンドウ: 0x{WINDOW_ADDR:08X}（設置前の値: 現在時刻 +0x2C = Some(1.5) / 期限 +0x3C = Some({:?})）",
                1.5f64 + 1.0 / 60.0
            )),
            "{log}"
        );
        let want = format!(
            "フックの設置: フック地点 {HOOK_SITE} 0x{:08X}（call 先の差し替えの予定）の call の飛び先を 0x{original_target:08X} から入口 0x{:08X} へ向けました。",
            def.addr,
            crate::hook::tests::ENTRY
        );
        assert!(log.contains(&want), "{log}");
        assert!(log.contains("計測の集計: 60 回、合計の増分 3600"), "{log}");
        assert!(log.contains("tick の集計: 取れた 0 件"), "{log}");
        let head = log.rfind("==== 試験のまとめ ====\n").expect(&log);
        assert_eq!(log[head..].lines().count(), 15, "{}", &log[head..]);
        assert!(log.find("計測の集計: 60 回").unwrap() < head, "{log}");
        let block = &log[head..];
        assert!(
            block.contains("〇 花映塚のバージョン: 花映塚 1.50a と一致した"),
            "{block}"
        );
        assert!(block.contains("〇 フックの設置: "), "{block}");
        assert!(
            block.contains("－ ネットワークを開けたか: 対戦の通信を使わない設定"),
            "{block}"
        );
        assert!(
            block.contains("－ 自動保存: この実行では設定を読んでいない"),
            "{block}"
        );
        assert!(block.contains("〇 パニック: 受けていない"), "{block}");
        assert!(
            log.contains("==== 試験のまとめ（途中経過。計測 1 秒の時点） ===="),
            "1 秒目の途中経過が無い: {log}"
        );
    }

    #[test]
    fn the_summary_names_why_the_net_did_not_open() {
        let go = |hook: FakeHook, s: FakeScript| {
            let mut env = Fake::all_match();
            with_window(&mut env);
            with_copies(&mut env);
            let (mut h, mut s) = (hook, s);
            let (_, log) = run_with(&mut env, &mut h, SITES, &mut s);
            let head = log.rfind("==== 試験のまとめ ====\n").expect(&log);
            log[head..].to_string()
        };
        let block = go(
            fake_hook_both_writable(),
            FakeScript {
                ini: Some(NET_INI.to_string()),
                ..FakeScript::default()
            },
        );
        assert!(
            block.contains("× フックの設置: 14 地点が全部一致し、入力のフックは書いたが、マッチの開始のフックを書けなかった"),
            "{block}"
        );
        assert!(
            block
                .contains("× ネットワークを開けたか: 開けなかった: 開始のフックが書けませんでした"),
            "{block}"
        );
        assert!(
            block.contains("－ STUN の答え: 対戦の通信を開いていない"),
            "{block}"
        );
        assert!(
            block.contains("－ 接続できたか: 対戦の通信を使っていない"),
            "{block}"
        );
        let block = go(
            fake_hook_three_writable(),
            FakeScript {
                ini: Some(NET_INI.to_string()),
                net_arm_fail: true,
                ..FakeScript::default()
            },
        );
        assert!(block.contains("〇 フックの設置: "), "{block}");
        assert!(
            block.contains("× ネットワークを開けたか: 開けなかった: 合成の失敗"),
            "{block}"
        );
        let block = go(
            fake_hook_three_writable(),
            FakeScript {
                ini: Some(NET_INI.to_string()),
                net_start_fail: true,
                ..FakeScript::default()
            },
        );
        assert!(
            block.contains(
                "× ネットワークを開けたか: 開けなかった: 動かせませんでした（合成の失敗）"
            ),
            "{block}"
        );
        let block = go(
            fake_hook_three_writable(),
            FakeScript {
                ini: Some(NET_INI.to_string()),
                ..FakeScript::default()
            },
        );
        assert!(
            block.contains("〇 ネットワークを開けたか: 受信ソケットを開いた"),
            "{block}"
        );
        assert!(
            block.contains("－ 接続できたか: 対戦の通信を使っていない"),
            "{block}"
        );
    }

    #[test]
    fn unreadable_copy_source_means_zero_rows() {
        let mut env = Fake::all_match();
        with_window(&mut env);
        with_copies(&mut env);
        env.mem.remove(&COPY_TABLE[4].src); // InputManagerの2本目（4バイト境界にない元）
        let mut h = fake_hook_for_real_row();
        let (end, log) = run_both(&mut env, &mut h, SITES);
        assert_eq!(end, End::Installed);
        assert_eq!(h.set_copies, Some(Vec::new()));
        assert!(
            log.contains("★★★ コピーの表の作成不能（5 行目の元の範囲が読み取り不能）"),
            "{log}"
        );
    }

    #[test]
    fn unreadable_window_is_replaced_by_zero() {
        let mut env = Fake::all_match();
        let mut h = fake_hook_for_real_row();
        let (end, log) = run_both(&mut env, &mut h, SITES);
        assert_eq!(end, End::Installed);
        assert_eq!(h.set_window, Some(0));
        assert!(
            log.contains(&format!(
                "ウィンドウ: 0x{WINDOW_ADDR:08X} から 0x44 バイトを読めません。入口にはウィンドウを読ませず"
            )),
            "{log}"
        );
    }

    #[test]
    fn any_missing_condition_means_zero_install_calls() {
        type Breaker = fn(&mut Fake) -> Vec<SiteDef>;
        let cases: [(&str, Breaker, &str); 7] = [
            (
                "同定の不一致",
                |e| {
                    e.ident = IdentOutcome::Mismatch(IdentMismatch {
                        fields: vec![IdentField::TimeDateStamp],
                    });
                    SITES.to_vec()
                },
                "同定・image base・表の検査が全通過でない",
            ),
            (
                "exe が読めない",
                |e| {
                    e.ident = IdentOutcome::Unreadable("合成".to_string());
                    SITES.to_vec()
                },
                "同定・image base・表の検査が全通過でない",
            ),
            (
                "image base の違い",
                |e| {
                    e.base = 0x0100_0000;
                    SITES.to_vec()
                },
                "同定・image base・表の検査が全通過でない",
            ),
            (
                "表の破損",
                |_| {
                    let mut t = SITES.to_vec();
                    t[1].addr = t[2].addr;
                    t
                },
                "同定・image base・表の検査が全通過でない",
            ),
            (
                "1 地点の不一致",
                |e| {
                    let d = SITES.iter().find(|d| d.name == "fn_set_state").unwrap();
                    let mut b = d.expected.to_vec();
                    b[0] ^= 0xFF;
                    e.mem.insert(d.addr, b);
                    SITES.to_vec()
                },
                "一致しないフック地点がある",
            ),
            (
                "1 地点が読めない",
                |e| {
                    let d = SITES.iter().find(|d| d.name == "replay_saved").unwrap();
                    e.mem.remove(&d.addr);
                    SITES.to_vec()
                },
                "一致しないフック地点がある",
            ),
            (
                "差し替える行が表に無い",
                |_| {
                    SITES
                        .iter()
                        .filter(|d| d.name != HOOK_SITE)
                        .copied()
                        .collect()
                },
                "表に input_wait_call の行が無い",
            ),
        ];
        for (label, breaker, why) in cases {
            let mut env = Fake::all_match();
            let table = breaker(&mut env);
            let mut h = fake_hook_for_real_row();
            let (end, log) = run_both(&mut env, &mut h, &table);
            assert_eq!(end, End::NotInstalled, "{label}");
            assert_eq!(h.called_any, 0, "{label}: 設置の呼び出しがあった");
            assert_eq!(h.set_original, None, "{label}");
            assert!(
                log.contains(&format!("フックの設置: 未実行（{why}）。")),
                "{label}: {log}"
            );
            let head = log
                .find("==== 試験のまとめ ====\n")
                .unwrap_or_else(|| panic!("{label}: まとめが無い: {log}"));
            let block = &log[head..];
            assert_eq!(
                block.lines().count(),
                15,
                "{label}: まとめが本ログの最後でない: {block}"
            );
            let line = |name: &str| {
                block
                    .lines()
                    .find(|l| l[l.find(' ').unwrap_or(0)..].trim_start().starts_with(name))
                    .unwrap_or_else(|| panic!("{label}: {name} の行が無い: {block}"))
            };
            match label {
                "同定の不一致" | "exe が読めない" => {
                    assert!(
                        line("花映塚のバージョン").starts_with("× "),
                        "{label}: {block}"
                    );
                }
                "1 地点の不一致" => assert!(
                    line("フックの設置").starts_with("× ")
                        && line("フックの設置").contains("fn_set_state"),
                    "{label}: {block}"
                ),
                "1 地点が読めない" => assert!(
                    line("フックの設置").starts_with("× ")
                        && line("フックの設置").contains("replay_saved"),
                    "{label}: {block}"
                ),
                _ => assert!(line("フックの設置").starts_with("× "), "{label}: {block}"),
            }
            if !label.starts_with("同定") && label != "exe が読めない" {
                assert!(
                    line("花映塚のバージョン").starts_with("〇 "),
                    "{label}: {block}"
                );
            }
        }
    }

    #[test]
    fn ready_to_install_needs_every_row() {
        let full = Summary {
            checked_sites: true,
            total: SITES.len(),
            matched: SITES.len(),
            ..Summary::default()
        };
        assert_eq!(ready_to_install(&full, SITES), Ok(()));
        let short = Summary {
            total: SITES.len() - 1,
            matched: SITES.len() - 1,
            ..full
        };
        assert!(ready_to_install(&short, SITES).is_err());
        assert!(ready_to_install(&Summary::default(), &[]).is_err());
    }

    #[test]
    fn refused_install_does_not_observe() {
        let mut env = Fake::all_match();
        let mut h = fake_hook_for_real_row();
        h.eip = Box::new(|_, _| None);
        let (end, log) = run_both(&mut env, &mut h, SITES);
        assert_eq!(end, End::NotInstalled);
        assert_eq!(h.sleeps.len() as u32, crate::hook::RETRY_LIMIT - 1);
        assert!(h.sleeps.iter().all(|&ms| ms == crate::hook::RETRY_WAIT_MS));
        assert!(!log.contains("計測"));
        let block = &log[log.find("==== 試験のまとめ ====\n").expect(&log)..];
        assert!(
            block.contains(
                "× フックの設置: 14 地点は全部一致したが、入力のフックの書き込みを断った"
            ),
            "{block}"
        );
        assert!(
            block.contains("－ パニック: フックを入れていないので見ていない"),
            "{block}"
        );
    }

    const GOOD_SCRIPT: &[u8] = b"settle=5\nscene=1 wait=3 p1=Z note=a\nwait=2 note=b\n";

    fn site_addr(name: &str) -> u32 {
        SITES.iter().find(|d| d.name == name).unwrap().addr
    }

    fn fake_hook_both_writable() -> FakeHook {
        let mut h = fake_hook_for_real_row();
        let d = SITES
            .iter()
            .find(|d| d.name == "draw_before_endscene")
            .unwrap();
        h.mem2_base = d.addr;
        h.mem2[..d.expected.len()].copy_from_slice(d.expected);
        h
    }

    #[test]
    fn no_script_runs_as_before() {
        let mut env = Fake::all_match();
        let mut h = fake_hook_both_writable();
        let mut s = FakeScript::default();
        let (end, log) = run_with(&mut env, &mut h, SITES, &mut s);
        assert_eq!(end, End::Installed);
        assert_eq!(s.events, vec!["read"]);
        assert!(
            log.contains("台本: script.txt がありません（台本なしで実行します）"),
            "{log}"
        );
        assert!(log.contains("計測の集計: 60 回"), "{log}");
        assert!(!log.contains("==== 台本"), "{log}");
        assert_eq!(h.writes, 2, "call 先の差し替えと描画の detour");
    }

    #[test]
    fn script_starts_after_both_hooks() {
        for draw_ok in [true, false] {
            let mut env = Fake::all_match();
            let mut h = if draw_ok {
                fake_hook_both_writable()
            } else {
                fake_hook_for_real_row()
            };
            let mut s = FakeScript {
                file: Some(GOOD_SCRIPT.to_vec()),
                ..Default::default()
            };
            let (end, log) = run_with(&mut env, &mut h, SITES, &mut s);
            assert_eq!(end, End::Installed);
            let want: Vec<&str> = if draw_ok {
                vec!["read", "move", "prepare", "arm", "shots_on", "start"]
            } else {
                vec!["read", "move", "prepare", "arm", "start"]
            };
            assert_eq!(s.events, want, "draw_ok={draw_ok}");
            assert_eq!(
                s.armed,
                Some((2, site_addr(FEED_SITE), site_addr(LOCAL_INPUT_SITE)))
            );
            assert_eq!(h.writes, if draw_ok { 2 } else { 1 });
            assert!(
                log.contains("台本: 読み込み成功（2 段、settle = 5 tick）"),
                "{log}"
            );
            assert!(log.contains("     2| scene=1 wait=3 p1=Z note=a"), "{log}");
            assert!(log.contains("==== 台本 ===="), "{log}");
            assert!(
                log.contains("台本: 進まなくなりました（1 秒の時点"),
                "{log}"
            );
            assert!(log.contains("計測の集計: 11 回"), "{log}");
            if !draw_ok {
                assert!(
                    log.contains(
                        "撮影: 未実行（描画の detour を書けませんでした・バッファを確保しました）"
                    ),
                    "{log}"
                );
            }
        }
    }

    const NET_INI: &str = "[netplay]\nenable = 1\nbind = 127.0.0.1:0\npeer = 127.0.0.1:7002\nsession = 0x48475254\ncheck = digest\n";

    fn fake_hook_three_writable() -> FakeHook {
        let mut h = fake_hook_both_writable();
        let d = SITES.iter().find(|d| d.name == MATCH_START_SITE).unwrap();
        h.mem3_base = d.addr;
        h.mem3[..d.expected.len()].copy_from_slice(d.expected);
        h
    }

    fn net_script() -> FakeScript {
        FakeScript {
            file: Some(GOOD_SCRIPT.to_vec()),
            ini: Some(NET_INI.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn net_opens_after_the_three_hooks_and_starts_before_the_gate() {
        let mut env = Fake::all_match();
        let mut h = fake_hook_three_writable();
        let mut s = net_script();
        let (end, log) = run_with(&mut env, &mut h, SITES, &mut s);
        assert_eq!(end, End::Installed);
        assert_eq!(
            s.events,
            vec![
                "read",
                "move",
                "prepare",
                "arm",
                "arm_net",
                "shots_on",
                "start_net",
                "start"
            ]
        );
        assert_eq!(h.writes, 3, "入力・描画・開始の 3 つ");
        let m = SITES.iter().find(|d| d.name == MATCH_START_SITE).unwrap();
        assert_eq!(
            h.written_at,
            Some(m.addr + 1),
            "最後に書いたのが開始のフックの rel32"
        );
        assert_eq!(h.set_match, Some(0x0043_BF30), "開始のフックの元の飛び先");
        assert_eq!(h.writes_before_setup, 0);
        let (settings, set_state) = s
            .net_armed
            .clone()
            .expect("ネットワークのセッションを置いていない");
        assert_eq!(set_state, site_addr(SET_STATE_SITE));
        assert_eq!(settings.peer, Some("127.0.0.1:7002".parse().unwrap()));
        assert_eq!(settings.check, crate::netplay::CheckSource::InputDigest);
        for w in [
            "ネットワーク: 設定を読み込みました",
            "ネットワーク: 受信ソケット",
            "ネットワーク: 動かしました（NET_ON = 1）",
        ] {
            assert!(log.contains(w), "{w}: {log}");
        }
    }

    #[test]
    fn legacy_files_are_moved_into_the_ini_before_it_is_read_and_the_name_comes_only_from_the_ini()
    {
        let ini = format!("{NET_INI}name = ini-name\n");
        let mut env = Fake::all_match();
        let mut h = fake_hook_three_writable();
        let mut s = FakeScript {
            ini: Some(ini),
            migrate_logs: vec!["x を ini へ移した".to_string()],
            ..net_script()
        };
        let (_, log) = run_with(&mut env, &mut h, SITES, &mut s);
        assert_eq!(s.migrate_calls, 1, "{log}");
        assert_eq!(
            s.migrate_calls_at_read,
            Some(1),
            "ini を読んだ後に引き継いだ"
        );
        assert!(log.contains("設定: x を ini へ移した"), "{log}");
        let (settings, _) = s
            .net_armed
            .clone()
            .expect("ネットワークのセッションを置いていない");
        assert_eq!(settings.name, "ini-name", "{log}");
    }

    const DIST_INI: &str = include_str!("../../../scripts/dist/HiganRTool.ini");

    /// 利用者へ配布するini（`code_side = game`）を`edit`で書き換えてネットワークを開くところまで走らせる。
    fn run_dist_with(edit: impl Fn(&str) -> String) -> (FakeScript, String) {
        let dist = DIST_INI.replace("\r\n", "\n");
        let mut env = Fake::all_match();
        let mut h = fake_hook_three_writable();
        let mut s = FakeScript {
            ini: Some(edit(&dist)),
            clean_ini: true,
            ..net_script()
        };
        let (_, log) = run_with(&mut env, &mut h, SITES, &mut s);
        (s, log)
    }

    /// `[section]`の中の最初の`from`を`to`に替える。
    fn edit_in(dist: &str, section: &str, from: &str, to: &str) -> String {
        let at = dist.find(&format!("\n[{section}]\n")).unwrap() + 1;
        let (head, tail) = dist.split_at(at);
        assert!(tail.contains(from), "{from:?}");
        format!("{head}{}", tail.replacen(from, to, 1))
    }

    #[test]
    fn the_shipped_ini_runs_with_no_ini_notes() {
        let (s, log) = run_dist_with(str::to_string);
        let (armed, _) = s.net_armed.as_ref().expect(&log);
        assert_eq!(armed.ini_notes, vec![], "{log}");
        assert!(!log.contains("HiganRTool.ini の"), "{log}");
    }

    #[test]
    fn every_bad_line_of_the_shipped_ini_is_dropped_alone_with_one_note() {
        type Edit = fn(&str) -> String;
        let cases: [(&str, Edit, &str, &str); 5] = [
            (
                "unknown_key = 1",
                |d| {
                    edit_in(
                        d,
                        "netplay",
                        "enable = 1\n",
                        "enable = 1\nunknown_key = 1\n",
                    )
                },
                "netplay",
                "unknown_key",
            ),
            (
                "upnp = yes",
                |d| edit_in(d, "netplay", "upnp = on", "upnp = yes"),
                "netplay",
                "upnp",
            ),
            (
                "host_seat = 3",
                |d| edit_in(d, "netplay", "; host_seat = 1", "host_seat = 3"),
                "netplay",
                "host_seat",
            ),
            (
                "ipv6 =",
                |d| edit_in(d, "netplay", "ipv6 = on", "ipv6 ="),
                "netplay",
                "ipv6",
            ),
            (
                "[spectate] enable = off",
                |d| edit_in(d, "spectate", "enable = 1", "enable = off"),
                "spectate",
                "enable",
            ),
        ];
        for (label, edit, section, key) in cases {
            let text = edit(&DIST_INI.replace("\r\n", "\n"));
            let (s, log) = run_dist_with(edit);
            let (armed, _) = s
                .net_armed
                .as_ref()
                .unwrap_or_else(|| panic!("{label}: {log}"));
            let got: Vec<(&str, &str)> = armed
                .ini_notes
                .iter()
                .map(|n| (n.section.as_str(), n.key.as_str()))
                .collect();
            assert_eq!(got, vec![(section, key)], "{label}: {log}");
            // 書き換えた行の番号。そのカテゴリで最初にそのキーを書いた行。
            let at = text.find(&format!("\n[{section}]\n")).unwrap() + 1;
            let before = text[..at].lines().count();
            let in_section = text[at..]
                .lines()
                .position(|l| l.starts_with(&format!("{key} =")))
                .map(|i| before + i + 1);
            assert_eq!(armed.ini_notes[0].line, in_section.unwrap(), "{label}");
            assert!(
                log.contains(&format!(
                    "ネットワーク: HiganRTool.ini の {} 行目 [{section}] {key}",
                    armed.ini_notes[0].line
                )),
                "{label}: {log}"
            );
        }
    }

    #[test]
    fn an_unreadable_line_does_not_change_the_other_settings() {
        let (s, log) = run_dist_with(|d| edit_in(d, "netplay", "upnp = on", "upnp = yes"));
        let (armed, _) = s.net_armed.as_ref().expect(&log);
        let (base, _) = run_dist_with(str::to_string);
        let base = base.net_armed.unwrap().0;
        assert!(armed.upnp, "読めない upnp は既定の on");
        let mut same = armed.clone();
        same.ini_notes = vec![];
        assert_eq!(same, base);
    }

    #[test]
    fn a_comment_after_a_value_is_not_part_of_the_value() {
        let (s, log) = run_dist_with(|d| {
            edit_in(d, "netplay", "upnp = on", "upnp = off ; ルーターが古いので")
        });
        let (armed, _) = s.net_armed.as_ref().expect(&log);
        assert!(!armed.upnp);
        assert_eq!(armed.ini_notes, vec![], "{log}");
    }

    #[test]
    fn a_line_without_equals_and_a_double_key_are_dropped_with_their_line_numbers() {
        let (s, log) = run_dist_with(|d| {
            edit_in(
                d,
                "netplay",
                "upnp = on",
                "upnp = on\nthis is not a setting\nupnp = off",
            )
        });
        let (armed, _) = s.net_armed.as_ref().expect(&log);
        assert!(armed.upnp, "最初の行を採る");
        let lines: Vec<usize> = armed.ini_notes.iter().map(|n| n.line).collect();
        assert_eq!(lines.len(), 2, "{log}");
        assert_eq!(lines[1], lines[0] + 1);
    }

    #[test]
    fn the_screen_language_comes_from_the_ini_and_auto_follows_the_os() {
        const JA_OS: u16 = 0x0411;
        const EN_OS: u16 = 0x0409;
        for (ini_lang, os, want) in [
            (None, JA_OS, Lang::Ja),
            (None, EN_OS, Lang::En),
            (Some("auto"), EN_OS, Lang::En),
            (Some("auto"), JA_OS, Lang::Ja),
            (Some("ja"), EN_OS, Lang::Ja),
            (Some("en"), JA_OS, Lang::En),
        ] {
            let ini = match ini_lang {
                Some(l) => format!("{NET_INI}\n[ui]\nlang = {l}\n"),
                None => NET_INI.to_string(),
            };
            let mut env = Fake::all_match();
            let mut h = fake_hook_three_writable();
            let mut s = FakeScript {
                ini: Some(ini),
                os_langid: Some(os),
                ..net_script()
            };
            crate::ui_lang::set(Lang::Ja);
            let (_, log) = run_with(&mut env, &mut h, SITES, &mut s);
            assert_eq!(
                crate::ui_lang::current(),
                want,
                "{ini_lang:?} {os:#x}: {log}"
            );
            assert!(log.contains(&format!("言語: {}（", want.word())), "{log}");
            assert!(
                s.net_armed.is_some(),
                "言語の決め方がネットワークを止めた: {log}"
            );
        }
    }

    #[test]
    fn the_chime_volume_from_the_ini_is_passed_on_and_logged() {
        for (line, want) in [("", 100), ("chime_volume = 35\n", 35)] {
            let mut env = Fake::all_match();
            let mut h = fake_hook_three_writable();
            let mut s = FakeScript {
                ini: Some(format!("{NET_INI}\n[ui]\n{line}")),
                ..net_script()
            };
            let (_, log) = run_with(&mut env, &mut h, SITES, &mut s);
            assert!(
                log.contains(&format!("通知音の音量: {want}\n")),
                "{line:?}: {log}"
            );
        }
    }

    #[test]
    fn a_broken_ui_section_is_reported_and_the_run_goes_on_with_the_os_language() {
        for bad in ["lang = klingon", "language = en", "lang ="] {
            let mut env = Fake::all_match();
            let mut h = fake_hook_three_writable();
            let mut s = FakeScript {
                ini: Some(format!("{NET_INI}\n[ui]\n{bad}\n")),
                os_langid: Some(0x0409),
                ..net_script()
            };
            crate::ui_lang::set(Lang::Ja);
            let (_, log) = run_with(&mut env, &mut h, SITES, &mut s);
            assert!(
                log.contains("言語: HiganRTool.ini の [ui] 読み込み不能"),
                "{bad}: {log}"
            );
            assert_eq!(
                crate::ui_lang::current(),
                Lang::En,
                "{bad}: OS の言語に従う"
            );
            assert!(s.net_armed.is_some(), "{bad}: ネットワークは開く: {log}");
        }
    }

    #[test]
    fn net_stays_closed_unless_everything_is_in_place() {
        let mut env = Fake::all_match();
        let mut h = fake_hook_both_writable();
        let mut s = net_script();
        let (_, log) = run_with(&mut env, &mut h, SITES, &mut s);
        assert_eq!(
            s.events,
            vec!["read", "move", "prepare", "arm", "shots_on", "start"]
        );
        assert!(
            log.contains("ネットワーク: 開始のフックが書けなかったので開きません。"),
            "{log}"
        );
        let mut env = Fake::all_match();
        let mut h = fake_hook_three_writable();
        let mut s = FakeScript {
            net_arm_fail: true,
            ..net_script()
        };
        let (_, log) = run_with(&mut env, &mut h, SITES, &mut s);
        assert_eq!(
            s.events,
            vec![
                "read", "move", "prepare", "arm", "arm_net", "shots_on", "start"
            ]
        );
        assert!(
            log.contains("ネットワーク: 開けませんでした（合成の失敗）"),
            "{log}"
        );
        for (ini, want) in [
            (
                Some(format!("{NET_INI}after_script = 1\n")),
                "ネットワーク: HiganRTool.ini の [netplay] 読み込み不能",
            ),
            (
                None,
                "ネットワーク: HiganRTool.ini が無い（ネットワークなしで実行する）。",
            ),
            (
                Some("[netplay]\nenable = 0\n".to_string()),
                "enable = 1 でない",
            ),
        ] {
            let mut env = Fake::all_match();
            let mut h = fake_hook_three_writable();
            let mut s = FakeScript {
                ini,
                ..net_script()
            };
            let (_, log) = run_with(&mut env, &mut h, SITES, &mut s);
            assert_eq!(
                s.events,
                vec!["read", "move", "prepare", "arm", "shots_on", "start"]
            );
            assert_eq!(s.ini_reads, 1);
            assert_eq!(h.writes, 2);
            assert!(log.contains(want), "{want}: {log}");
        }
    }

    fn with_portrait_fns(env: &mut Fake) {
        for d in PORTRAIT_SITES {
            env.mem.insert(d.addr, d.expected.to_vec());
        }
    }

    #[test]
    fn portrait_fns_are_armed_only_when_all_three_match() {
        let addr_of = |name: &str| PORTRAIT_SITES.iter().find(|d| d.name == name).unwrap().addr;
        let run_net = |env: &mut Fake, s: &mut FakeScript| {
            let mut h = fake_hook_three_writable();
            run_with(env, &mut h, SITES, s)
        };
        let fresh = || FakeScript {
            ini: Some(NET_INI.to_string()),
            ..Default::default()
        };
        let mut env = Fake::all_match();
        with_portrait_fns(&mut env);
        let mut s = fresh();
        let (end, log) = run_net(&mut env, &mut s);
        assert_eq!(end, End::Installed);
        assert_eq!(
            s.events,
            vec![
                "read",
                "arm_io",
                "arm_net",
                "arm_portrait",
                "start_net",
                "start"
            ]
        );
        assert_eq!(
            s.portrait_armed,
            Some([
                addr_of(PORTRAIT_SLIDE_SITE),
                addr_of(PORTRAIT_SLIDE_BACK_SITE),
                addr_of(PORTRAIT_MARKER_SITE)
            ])
        );
        assert!(log.contains("立ち絵の追随: 設置しました"), "{log}");
        for d in PORTRAIT_SITES {
            for unreadable in [false, true] {
                let mut env = Fake::all_match();
                with_portrait_fns(&mut env);
                if unreadable {
                    env.mem.remove(&d.addr);
                } else {
                    let mut b = d.expected.to_vec();
                    let last = b.len() - 1;
                    b[last] ^= 0xFF;
                    env.mem.insert(d.addr, b);
                }
                let mut s = fresh();
                let (end, log) = run_net(&mut env, &mut s);
                let why = format!(
                    "{} {}",
                    d.name,
                    if unreadable {
                        "読めない"
                    } else {
                        "不一致"
                    }
                );
                assert_eq!(end, End::Installed, "{why}");
                assert_eq!(s.portrait_armed, None, "{why}: 渡した");
                assert_eq!(
                    s.events,
                    vec!["read", "arm_io", "arm_net", "start_net", "start"],
                    "{why}"
                );
                assert!(log.contains("立ち絵の追随: 入れません"), "{why}: {log}");
                assert!(log.contains(d.name), "{why}: {log}");
            }
        }
        let mut env = Fake::all_match();
        with_portrait_fns(&mut env);
        let mut s = FakeScript {
            net_arm_fail: true,
            ..fresh()
        };
        let (_, log) = run_net(&mut env, &mut s);
        assert_eq!(s.portrait_armed, None);
        assert!(!log.contains("立ち絵の追随"), "{log}");
    }

    #[test]
    fn poll_fn_is_armed_only_when_the_head_matches() {
        let d = POLL_SITES[0];
        let run_net = |env: &mut Fake, s: &mut FakeScript| {
            let mut h = fake_hook_three_writable();
            run_with(env, &mut h, SITES, s)
        };
        let fresh = || FakeScript {
            ini: Some(NET_INI.to_string()),
            ..Default::default()
        };
        let mut env = Fake::all_match();
        env.mem.insert(d.addr, d.expected.to_vec());
        let mut s = fresh();
        let (end, log) = run_net(&mut env, &mut s);
        assert_eq!(end, End::Installed);
        assert_eq!(s.poll_armed, Some(0x0042_B850));
        assert_eq!(
            s.events,
            vec!["read", "arm_io", "arm_net", "start_net", "start"]
        );
        assert!(log.contains("poll: 使用します"), "{log}");
        for i in 0..d.expected.len() {
            let mut env = Fake::all_match();
            let mut b = d.expected.to_vec();
            b[i] ^= 0xFF;
            env.mem.insert(d.addr, b);
            let mut s = fresh();
            let (end, log) = run_net(&mut env, &mut s);
            assert_eq!(end, End::Installed, "{i} 番目");
            assert_eq!(s.poll_armed, None, "{i} 番目: 不一致なのに渡した");
            assert_eq!(
                s.events,
                vec!["read", "arm_io", "arm_net", "start_net", "start"],
                "{i} 番目"
            );
            assert!(log.contains("poll: 未使用（"), "{i} 番目: {log}");
            assert!(log.contains("不一致"), "{i} 番目: {log}");
            assert!(log.contains("0x0042BE40"), "{i} 番目: {log}");
        }
        let mut env = Fake::all_match();
        env.mem.remove(&d.addr);
        let mut s = fresh();
        let (end, log) = run_net(&mut env, &mut s);
        assert_eq!(end, End::Installed);
        assert_eq!(s.poll_armed, None);
        assert!(log.contains("読めない"), "{log}");
        let mut env = Fake::all_match();
        env.mem.insert(d.addr, d.expected.to_vec());
        let mut s = FakeScript {
            net_arm_fail: true,
            ..fresh()
        };
        let (_, log) = run_net(&mut env, &mut s);
        assert_eq!(s.poll_armed, None);
        assert!(!log.contains("poll:"), "{log}");
        let mut env = Fake::all_match();
        env.mem.insert(d.addr, d.expected.to_vec());
        let mut s = FakeScript::default();
        let (_, log) = run_net(&mut env, &mut s);
        assert_eq!(s.poll_armed, None);
        assert!(!log.contains("poll:"), "{log}");
    }

    const NET_INI_KEEP: &str = "[netplay]\nenable = 1\nbind = 127.0.0.1:0\npeer = 127.0.0.1:7002\nsession = 0x48475254\ncheck = digest\nafter_script = keep\n";

    #[test]
    fn net_opens_without_a_script() {
        let mut env = Fake::all_match();
        let mut h = fake_hook_three_writable();
        let mut s = FakeScript {
            ini: Some(NET_INI.to_string()),
            ..Default::default()
        };
        let (end, log) = run_with(&mut env, &mut h, SITES, &mut s);
        assert_eq!(end, End::Installed);
        assert_eq!(
            s.events,
            vec!["read", "arm_io", "arm_net", "start_net", "start"]
        );
        assert_eq!(
            s.io_armed,
            Some((site_addr(FEED_SITE), site_addr(LOCAL_INPUT_SITE)))
        );
        assert_eq!(h.writes, 3, "入力・描画・開始の 3 つ");
        let (settings, set_state) = s
            .net_armed
            .clone()
            .expect("ネットワークのセッションを置いていない");
        assert_eq!(set_state, site_addr(SET_STATE_SITE));
        assert_eq!(settings.session_id, Some(0x4847_5254));
        for w in [
            "ネットワーク: 台本なしで開きます（自分のワードは",
            "ネットワーク: 動かしました（NET_ON = 1）",
            "ネットワーク: 分岐を開きました（SCRIPT_ON = 1）。台本はありません",
            "ネットワーク: 終わっていました（1 秒の時点。ネットワークのセッションを置いていない）",
            "計測の集計: 11 回",
            "ネットワークが開いている間は計測の上限で止めません",
            "計測 1/上限なし: ",
        ] {
            assert!(log.contains(w), "{w}: {log}");
        }
        assert!(
            !log.contains("秒。ネットワークは計測の後も続きます"),
            "{log}"
        );
    }

    #[test]
    fn a_scriptless_net_that_cannot_open_keeps_the_gate_closed() {
        type Setup = fn(&mut FakeScript, &mut FakeHook);
        let cases: [(&str, Setup, &[&str], &str); 4] = [
            (
                "アドレスを置けない",
                |s, _| s.io_fail = true,
                &["read", "arm_io"],
                "ネットワーク: アドレスの設定不能（合成の失敗）。開きません。",
            ),
            (
                "開始のフックが書けない",
                |_, h| *h = fake_hook_both_writable(),
                &["read", "arm_io"],
                "ネットワーク: 開始のフックが書けなかったので開きません。",
            ),
            (
                "ネットワークのセッションを置けない",
                |s, _| s.net_arm_fail = true,
                &["read", "arm_io", "arm_net"],
                "ネットワーク: 開けませんでした（合成の失敗）",
            ),
            (
                "ネットワークを動かせない",
                |s, _| s.net_start_fail = true,
                &["read", "arm_io", "arm_net", "start_net"],
                "ネットワーク: 動かせません（合成の失敗）",
            ),
        ];
        for (label, setup, events, why) in cases {
            let mut env = Fake::all_match();
            let mut h = fake_hook_three_writable();
            let mut s = FakeScript {
                ini: Some(NET_INI.to_string()),
                ..Default::default()
            };
            setup(&mut s, &mut h);
            let (end, log) = run_with(&mut env, &mut h, SITES, &mut s);
            assert_eq!(end, End::Installed, "{label}");
            assert_eq!(s.events, events.to_vec(), "{label}");
            assert!(log.contains(why), "{label}: {log}");
            assert!(
                log.contains("ネットワーク: 開けなかったので分岐は開きません"),
                "{label}: {log}"
            );
            assert!(log.contains("計測の集計: 11 回"), "{label}: {log}");
        }
    }

    #[test]
    fn keep_after_script_waits_for_the_net() {
        let mut env = Fake::all_match();
        let mut h = fake_hook_three_writable();
        let mut s = FakeScript {
            ini: Some(NET_INI_KEEP.to_string()),
            ..net_script()
        };
        let (_, log) = run_with(&mut env, &mut h, SITES, &mut s);
        assert_eq!(
            s.events,
            vec![
                "read",
                "move",
                "prepare",
                "arm",
                "arm_net",
                "shots_on",
                "start_net",
                "start"
            ]
        );
        let (settings, _) = s.net_armed.clone().unwrap();
        assert_eq!(settings.after_script, AfterScript::Keep);
        for w in [
            "after_script = keep: 台本が最後の段まで押した後はネットワークを閉じず",
            "台本（あれば）とネットワークが終わってから 10 秒で終了します",
            &format!("（上限 {SCRIPT_MAX_SECONDS} 秒。ネットワークは計測の後も続きます）"),
            &format!("計測 1/{SCRIPT_MAX_SECONDS}: "),
        ] {
            assert!(log.contains(w), "{w}: {log}");
        }
        assert!(!log.contains("上限なし"), "{log}");
        assert!(
            !log.contains("台本が終わるか止まってから 10 秒で終了します"),
            "{log}"
        );
        let mut env = Fake::all_match();
        let mut h = fake_hook_three_writable();
        let mut s = net_script();
        let (_, log) = run_with(&mut env, &mut h, SITES, &mut s);
        assert!(
            log.contains(&format!(
                "台本が終わるか止まってから 10 秒で終了します（上限 {SCRIPT_MAX_SECONDS} 秒）"
            )),
            "{log}"
        );
        assert!(!log.contains("上限なし"), "{log}");
        assert!(!log.contains("after_script = keep"), "{log}");
    }

    #[test]
    fn mismatched_run_does_not_read_the_ini() {
        let mut env = Fake::all_match();
        env.ident = crate::probe::IdentOutcome::Unreadable("合成".to_string());
        let mut h = fake_hook_three_writable();
        let mut s = net_script();
        let (end, _) = run_with(&mut env, &mut h, SITES, &mut s);
        assert_eq!(end, End::NotInstalled);
        assert_eq!(s.ini_reads, 0);
        assert!(s.events.is_empty());
    }

    #[test]
    fn refused_install_keeps_the_script_closed() {
        let mut env = Fake::all_match();
        let mut h = fake_hook_for_real_row();
        h.eip = Box::new(|_, _| None);
        let mut s = FakeScript {
            file: Some(GOOD_SCRIPT.to_vec()),
            ..Default::default()
        };
        let (end, log) = run_with(&mut env, &mut h, SITES, &mut s);
        assert_eq!(end, End::NotInstalled);
        assert_eq!(s.events, vec!["read", "move", "prepare", "arm"]);
        assert!(
            log.contains("フックの設置が断られたので動かしません"),
            "{log}"
        );
    }

    #[test]
    fn bad_scripts_are_not_used_and_install_goes_on() {
        type Setup = fn(&mut FakeScript);
        let cases: [(&str, Setup, &[&str], &str); 5] = [
            (
                "読めない行",
                |s| s.file = Some(b"scene=1\nscene=1 p1=ENTER\n".to_vec()),
                &["read", "move"],
                "台本: 読み込み不能（2 行目: p1 に不明なキー名があります: ENTER）",
            ),
            (
                "移せない",
                |s| {
                    s.file = Some(GOOD_SCRIPT.to_vec());
                    s.move_fail = true;
                },
                &["read", "move"],
                "台本: script.txt の移行不能（合成の失敗）。使いません",
            ),
            (
                "読めないファイル",
                |s| s.read_fail = true,
                &["read"],
                "台本: script.txt 読み込み不能（合成の失敗）",
            ),
            (
                "UTF-8 でない",
                |s| s.file = Some(vec![b's', 0xFF, b'\n']),
                &["read", "move"],
                "台本: UTF-8 でない（先頭から 1 バイトの後）",
            ),
            (
                "置けない",
                |s| {
                    s.file = Some(GOOD_SCRIPT.to_vec());
                    s.arm_fail = true;
                },
                &["read", "move", "prepare", "arm"],
                "台本: 用意不可（合成の失敗）、使いません。",
            ),
        ];
        for (label, setup, events, why) in cases {
            let mut env = Fake::all_match();
            let mut h = fake_hook_both_writable();
            let mut s = FakeScript::default();
            setup(&mut s);
            let (end, log) = run_with(&mut env, &mut h, SITES, &mut s);
            assert_eq!(end, End::Installed, "{label}");
            assert_eq!(s.events, events.to_vec(), "{label}");
            assert!(log.contains(why), "{label}: {log}");
            assert!(log.contains("計測の集計: 60 回"), "{label}: 台本なしの長さ");
        }
    }

    #[test]
    fn mismatched_run_does_not_touch_the_script() {
        let mut env = Fake::all_match();
        env.ident = crate::probe::IdentOutcome::Unreadable("合成".to_string());
        let mut h = fake_hook_for_real_row();
        let mut s = FakeScript {
            file: Some(GOOD_SCRIPT.to_vec()),
            ..Default::default()
        };
        let (end, log) = run_with(&mut env, &mut h, SITES, &mut s);
        assert_eq!(end, End::NotInstalled);
        assert!(s.events.is_empty(), "{:?}", s.events);
        assert!(
            log.contains("台本: 非設置のため script.txt には触りません"),
            "{log}"
        );
    }

    #[test]
    fn explicit_script_is_read_but_not_moved_and_ini_origin_is_logged() {
        let mut env = Fake::all_match();
        let mut h = fake_hook_three_writable();
        let mut s = FakeScript {
            explicit: Some(
                r"環境の変数 HIGANRTOOL_SCRIPT で渡された C:\s\two_01_host.txt".to_string(),
            ),
            ini_from: Some(r"環境の変数 HIGANRTOOL_INI で渡された C:\s\two_host.ini".to_string()),
            ..net_script()
        };
        let (end, log) = run_with(&mut env, &mut h, SITES, &mut s);
        assert_eq!(end, End::Installed);
        assert_eq!(
            s.events,
            vec![
                "read",
                "prepare",
                "arm",
                "arm_net",
                "shots_on",
                "start_net",
                "start"
            ],
            "渡された台本を移した"
        );
        for w in [
            r"台本: 環境の変数 HIGANRTOOL_SCRIPT で渡された C:\s\two_01_host.txt（",
            "を読み込みました（ローダーが渡した台本なので移動しません）",
            r"ini: 環境の変数 HIGANRTOOL_INI で渡された C:\s\two_host.ini",
            "ネットワーク: 設定を読み込みました",
        ] {
            assert!(log.contains(w), "{w}: {log}");
        }
        let mut env = Fake::all_match();
        let mut h = fake_hook_three_writable();
        let mut s = net_script();
        let (_, log) = run_with(&mut env, &mut h, SITES, &mut s);
        assert_eq!(s.events.get(1).map(String::as_str), Some("move"));
        assert!(
            log.contains("ini: DLL のフォルダの HiganRTool.ini"),
            "{log}"
        );
    }

    fn brief<T>(f: impl FnOnce() -> T) -> T {
        crate::log_mode::with_detail(false, f)
    }

    fn detailed<T>(f: impl FnOnce() -> T) -> T {
        crate::log_mode::with_detail(true, f)
    }

    #[test]
    fn a_brief_run_keeps_the_start_lines_and_the_summary_but_not_the_detail_lines() {
        let run = || {
            let mut env = Fake::all_match();
            with_window(&mut env);
            with_copies(&mut env);
            let mut h = fake_hook_both_writable();
            let (end, log) = run_both(&mut env, &mut h, SITES);
            assert_eq!(end, End::Installed);
            log
        };
        let (b, d) = (brief(run), detailed(run));
        for want in [
            "HiganRTool: ビルド",
            "同定: 一致（花映塚 1.50a）",
            "集計: 14 地点のうち 一致 14 / 不一致 0 / 読み取り不能 0",
            "==== 状態の変化（1 秒の時点） ====",
            "〇 フックの設置: ",
            "==== 試験のまとめ ====",
        ] {
            assert!(b.contains(want), "簡潔に {want:?} が無い:\n{b}");
        }
        for detail_only in [
            "exe: ",
            "image base: ",
            "表の検査: 通過",
            "地点 input_wait_call",
            "コピーの表: 6 行",
            "ウィンドウ: 0x",
            "フックの設置: フック地点 ",
            "フックの設置の試み: ",
            "読み返し: ",
            "inline detour: ",
            "TSC: invariant",
            "計測 1/",
            "==== 集計",
        ] {
            assert!(
                !b.contains(detail_only),
                "簡潔に {detail_only:?} が出た:\n{b}"
            );
            assert!(
                d.contains(detail_only),
                "詳細に {detail_only:?} が無い:\n{d}"
            );
        }
        assert!(
            b.lines().count() * 4 < d.lines().count(),
            "簡潔 {} 行 / 詳細 {} 行",
            b.lines().count(),
            d.lines().count()
        );
        assert!(!b.contains("==== 試験のまとめ（途中経過"));
    }

    #[test]
    fn a_brief_run_still_says_why_something_was_refused_or_failed() {
        // 照合が合わない地点の行と、設置しない理由。
        let log = brief(|| {
            let mut env = Fake::all_match();
            let d = SITES.iter().find(|d| d.name == "fn_set_state").unwrap();
            let mut b = d.expected.to_vec();
            b[0] ^= 0xFF;
            env.mem.insert(d.addr, b);
            let mut h = fake_hook_for_real_row();
            run_both(&mut env, &mut h, SITES).1
        });
        for want in [
            "地点 fn_set_state",
            "不一致 実際 = ",
            "集計: 14 地点のうち 一致 13 / 不一致 1 / 読み取り不能 0",
            "フックの設置: 未実行（一致しないフック地点がある）。",
            "× フックの設置: 照合が合わなかった地点: fn_set_state",
        ] {
            assert!(log.contains(want), "{want:?}:\n{log}");
        }
        // 同定が合わない。
        let log = brief(|| {
            let mut env = Fake::all_match();
            env.ident = IdentOutcome::Mismatch(IdentMismatch {
                fields: vec![IdentField::TimeDateStamp],
            });
            let mut h = fake_hook_for_real_row();
            run_both(&mut env, &mut h, SITES).1
        });
        assert!(log.contains("同定: 不一致（項目: "), "{log}");
        assert!(
            log.contains("フック地点の照合: 未実行（同定不能）"),
            "{log}"
        );
        // 書き込みを断った。
        let log = brief(|| {
            let mut env = Fake::all_match();
            let mut h = fake_hook_for_real_row();
            h.eip = Box::new(|_, _| None);
            run_both(&mut env, &mut h, SITES).1
        });
        for want in [
            "フックの設置: フック地点 input_wait_call",
            "フックの設置: 書きません（",
            "フックの設置の試み: ",
        ] {
            assert!(log.contains(want), "{want:?}:\n{log}");
        }
        assert!(log.contains("× フックの設置: "), "{log}");
        // ネットワークを開けない・iniが読めない・開始のフックが書けない。
        let log = brief(|| {
            let mut env = Fake::all_match();
            let mut h = fake_hook_three_writable();
            let mut s = FakeScript {
                net_arm_fail: true,
                ..net_script()
            };
            run_with(&mut env, &mut h, SITES, &mut s).1
        });
        assert!(
            log.contains("ネットワーク: 開けませんでした（合成の失敗）"),
            "{log}"
        );
        for (ini, want) in [
            (
                Some(format!("{NET_INI}after_script = 1\n")),
                "ネットワーク: HiganRTool.ini の [netplay] 読み込み不能",
            ),
            (
                None,
                "ネットワーク: HiganRTool.ini が無い（ネットワークなしで実行する）。",
            ),
        ] {
            let log = brief(|| {
                let mut env = Fake::all_match();
                let mut h = fake_hook_three_writable();
                let mut s = FakeScript {
                    ini,
                    ..net_script()
                };
                run_with(&mut env, &mut h, SITES, &mut s).1
            });
            assert!(log.contains(want), "{want}:\n{log}");
        }
        let log = brief(|| {
            let mut env = Fake::all_match();
            let mut h = fake_hook_both_writable();
            run_with(&mut env, &mut h, SITES, &mut net_script()).1
        });
        assert!(
            log.contains("ネットワーク: 開始のフックが書けなかったので開きません。"),
            "{log}"
        );
        // 壊れた台本。
        let log = brief(|| {
            let mut env = Fake::all_match();
            let mut h = fake_hook_both_writable();
            let mut s = FakeScript {
                file: Some(b"scene=1 nonsense\n".to_vec()),
                ..Default::default()
            };
            run_with(&mut env, &mut h, SITES, &mut s).1
        });
        assert!(log.contains("台本: 読み込み不能（"), "{log}");
    }

    #[test]
    fn neither_mode_writes_the_net_name_an_ip_address_or_a_user_folder() {
        const INI: &str = "[netplay]\nenable = 1\nscope = internet\nbind = 127.0.0.1:0\npeer = 198.51.100.9:7002\nsession = 0x48475254\ncheck = digest\nname = SecretPlayer\n";
        // 公開用の走査が拾わないよう、ユーザーのフォルダのパスは組み立てて作る。
        let home = format!("C:{0}Users{0}bob", '\\');
        let run = || {
            let mut env = Fake::all_match();
            let mut h = fake_hook_three_writable();
            let mut s = FakeScript {
                ini: Some(INI.to_string()),
                migrate_logs: vec!["引き継ぎの文".to_string()],
                ini_from: Some(format!(
                    "環境の変数 HIGANRTOOL_INI で渡された {home}\\Downloads\\HiganRTool\\HiganRTool.ini"
                )),
                ..Default::default()
            };
            let (_, log) = run_with(&mut env, &mut h, SITES, &mut s);
            // 本物の書き込み関数と同じに、1行ずつ伏せる処理を通す。
            let mut out = Vec::new();
            {
                use higanr_core::log_scrub::{Scrub, ScrubWrite};
                use std::io::Write;
                let mut w = ScrubWrite::new(&mut out, Scrub::new());
                w.write_all(log.as_bytes()).unwrap();
            }
            String::from_utf8(out).unwrap()
        };
        for (mode, log) in [("簡潔", brief(run)), ("詳細", detailed(run))] {
            for secret in ["SecretPlayer", "198.51.100.9", "bob"] {
                assert!(!log.contains(secret), "{mode}: {secret} が出た:\n{log}");
            }
        }
        // 詳細には、伏せた形の設定の行が残る。
        let d = detailed(run);
        assert!(d.contains("名前は記録しない"), "{d}");
        assert!(d.contains("外:7002"), "{d}");
        assert!(
            d.contains(&format!("C:{0}Users{0}<user>{0}Downloads", '\\')),
            "{d}"
        );
    }

    /// 成功の文は簡潔なログに出ない。
    #[test]
    fn a_spectate_setup_failure_in_the_net_note_reaches_the_brief_log() {
        let run = |desc: &str| {
            brief(|| {
                let mut env = Fake::all_match();
                let mut h = fake_hook_three_writable();
                let mut s = FakeScript {
                    net_desc: Some(desc.to_string()),
                    ..net_script()
                };
                run_with(&mut env, &mut h, SITES, &mut s).1
            })
        };
        let ok = run("受信ソケットを開いた / 観戦の配信側を用意しました");
        assert!(!ok.contains("観戦の配信側を用意しました"), "{ok}");
        for bad in [
            " / 観戦は使いません: 部屋サーバーが無い",
            " / 観戦の配信を開始できませんでした（送り手の登録が重複）",
            " / 観戦用の部屋。ただし、コードを書けませんでした: 書けない",
        ] {
            let log = run(&format!("受信ソケットを開いた{bad}"));
            assert!(log.contains(bad), "{bad}:\n{log}");
        }
    }

    #[test]
    fn bom_is_skipped() {
        let mut s = FakeScript {
            file: Some("\u{FEFF}scene=1 p1=Z\n".as_bytes().to_vec()),
            ..Default::default()
        };
        let mut out = Vec::new();
        let got = load_script(&mut s, &mut out);
        assert_eq!(
            got.map(|x| x.steps.len()),
            Some(1),
            "{}",
            String::from_utf8_lossy(&out)
        );
    }
}
