//! 動いているゲームのコードを書き換える手順。callの飛び先の差し替えはこのファイル、inline detourは`detour.rs`にある。どちらも`run_attempts`で書く。
//!
//! 1回の試み:
//! 1. 自分以外のスレッドを全部止める
//! 2. 書き換える命令の中にいるスレッドがないかをEIPで見る。いれば全部再開し、少し待ってからやり直す
//! 3. 止めたまま読み直し、期待どおりのときだけ書く
//! 4. 全部再開する。`Stopped`の`Drop`がするのでパニックしても止めたままにならない
//!
//! 止めている間はヒープを使わない。止めたスレッドがヒープのロックを持っていると自分も止まってしまうため。
//! この間のコードは固定長の配列（`CodeBytes`）と数だけで書き、`format!`・`Vec`の伸長・`unwrap`・範囲外になりうる添字を使わない。
//!
//! このファイルが持つのは順番と判定だけ。スレッドの停止やコードの読み書きなどのWin32は`HookEnv`の先（`hook_win::RealHook`）にある。
#![forbid(unsafe_code)]

use std::io::Write;

use higanr_core::patch::{self, MAX_PATCH_LEN};

use crate::sites::{SiteDef, Use, hex_bytes};
use crate::ticks::CopyRow;

/// 試みの上限。書き換える命令の中にスレッドがいたときと止められないスレッドがあったときにやり直す。
pub const RETRY_LIMIT: u32 = 50;
/// 全部再開してから次の試みまで待つ時間。実際はOSのタイマーの間隔（既定で約15.6 ms）まで延びることがある。
pub const RETRY_WAIT_MS: u32 = 2;

/// スレッドのハンドル。数として持つだけ。中身を使うのは`HookEnv`の実装。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadRef(pub usize);

/// 書いた後の後始末の結果。ページの保護を戻せたかどうかと命令キャッシュをフラッシュできたかどうか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteDone {
    pub protect_restored: bool,
    pub flushed: bool,
}

/// コードのバイト列（最大16バイト）。書き換える命令・書く中身・読み直した中身に使う。
/// 固定長の配列なので止めている間に作ってもヒープを使わない。
#[derive(Clone, Copy)]
pub struct CodeBytes {
    buf: [u8; MAX_PATCH_LEN],
    len: u8,
}

impl CodeBytes {
    /// `b`をコピーする。`MAX_PATCH_LEN`より長ければ`None`。
    pub fn new(b: &[u8]) -> Option<Self> {
        if b.len() > MAX_PATCH_LEN {
            return None;
        }
        let mut buf = [0u8; MAX_PATCH_LEN];
        buf[..b.len()].copy_from_slice(b);
        Some(CodeBytes {
            buf,
            len: b.len() as u8,
        })
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len as usize]
    }

    pub fn len(&self) -> usize {
        self.len as usize
    }

    // clippyの`len_without_is_empty`のため`len`と対にして用意する（検査でだけ使う読み取り）。
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 先頭の5バイト（`E8 rel32`か`E9 rel32`）。5バイトに満たなければ`None`。
    pub fn head5(&self) -> Option<[u8; 5]> {
        self.as_slice().get(..5)?.try_into().ok()
    }
}

impl<const N: usize> From<[u8; N]> for CodeBytes {
    fn from(b: [u8; N]) -> Self {
        // 長さはコンパイル時に決まる。16を超える配列からは作れない。
        const { assert!(N <= MAX_PATCH_LEN) };
        let mut buf = [0u8; MAX_PATCH_LEN];
        buf[..N].copy_from_slice(&b);
        CodeBytes { buf, len: N as u8 }
    }
}

impl PartialEq for CodeBytes {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}
impl Eq for CodeBytes {}

impl core::fmt::Debug for CodeBytes {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "[{}]", hex_bytes(self.as_slice()))
    }
}

/// フックの設置に要る操作。本物は`hook_win::RealHook`。
/// `suspend`・`resume`・`eip`・`read_code`・`write_code`はほかのスレッドを止めている間に呼ばれる。実装はヒープを使ってはいけない。
pub trait HookEnv {
    /// 自分以外のスレッドを列挙し、停止・再開・EIPの読み取りができるハンドルを開く。ヒープを使うので止める前に呼ぶ。
    /// 開いたハンドルは`close`で閉じる。失敗したら`GetLastError`の値を返す。
    fn open_other_threads(&mut self) -> Result<Vec<ThreadRef>, u32>;
    fn suspend(&mut self, t: ThreadRef) -> bool;
    fn resume(&mut self, t: ThreadRef) -> bool;
    fn close(&mut self, t: ThreadRef);
    /// 止めたスレッドのEIP（次に実行する命令のアドレス）。取れなければ`None`。
    fn eip(&mut self, t: ThreadRef) -> Option<u32>;
    /// 自分のプロセスのコードを`addr`から`buf`に読む。
    /// 戻り値: 読めたかどうか。コミット済みで読み取り可能なページでなければfalse。そのときの`buf`の中身は使わない
    fn read_code(&mut self, addr: u32, buf: &mut [u8]) -> bool;
    /// コードを書く。ページの保護を書き込み可能にする → 書く → 保護を戻す → 命令キャッシュをフラッシュする の順。
    /// 保護を変えられなければ1バイトも書かずに`GetLastError`の値を返す。
    fn write_code(&mut self, addr: u32, bytes: &[u8]) -> Result<WriteDone, u32>;
    // 下の4つは入口（`stub.rs`）が読む値を設定する。入口へ向くcallを書く前に呼ぶ。
    /// 元の飛び先。入口は処理の後ここへ`jmp`する。
    fn set_original_target(&mut self, target: u32);
    /// tickごとの記録で読むウィンドウの構造体のアドレス。0 = 読まない
    fn set_window(&mut self, addr: u32);
    /// tickごとの記録にコピーするメモリの表。0行 = コピーしない
    /// 元が読み取り可能かどうかは呼び手（`session`）が先に調べる。
    fn set_copy_table(&mut self, rows: &[CopyRow]);
    /// 描画だけのフレームの出口（花映塚では`0x00431259`）。0 = 入口は戻りアドレスを替えない
    /// 呼び手は`render_only_exit`の行の照合が一致したときだけアドレスを渡す。
    fn set_render_only_exit(&mut self, addr: u32);
    fn entry_address(&self) -> u32;
    /// マッチの開始のcall（`0x0041AB2B`）を向ける入口のアドレス。
    fn match_entry_address(&self) -> u32;
    fn set_match_original(&mut self, target: u32);
    fn sleep_ms(&mut self, ms: u32);
    fn now_ms(&self) -> u64;
    /// tickの入口を通った回数。
    fn counter(&self) -> u32;
}

/// 書く中身を作れない理由。表の行か入口のアドレスの誤りで起きる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanError {
    /// 表の行がcall先の差し替え（`Use::CallRel32`）でない。
    NotCallRow,
    /// 期待バイト列が`E8 rel32`の5バイトでない。
    Shape,
    /// 期待バイト列から計算した飛び先が表にある元の飛び先と違う。
    TableTarget { computed: u32, table: u32 },
    /// 作ったrel32から計算し直した飛び先が入口にならない。計算の誤りを見つけるための検算。
    Encode { computed: u32, entry: u32 },
    /// 入口のアドレスが0。
    NoEntry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallPlan {
    pub addr: u32,
    pub expected: [u8; 5],
    pub original_target: u32,
    pub entry: u32,
    /// 書いた後の5バイト（`E8` ＋ 入口へのrel32）。実際に書くのは後ろの4バイトだけ。
    pub patched: [u8; 5],
}

impl CallPlan {
    pub fn rel32_write(&self) -> (u32, [u8; 4]) {
        let p = self.patched;
        (self.addr.wrapping_add(1), [p[1], p[2], p[3], p[4]])
    }

    /// スレッドを止めている間の手順へ渡す形。EIPを見る範囲と読み直す範囲は命令の全長の5バイト、書くのはrel32の4バイト。
    pub fn rewrite(&self) -> Rewrite {
        let (at, rel32) = self.rel32_write();
        Rewrite {
            addr: self.addr,
            expected: CodeBytes::from(self.expected),
            write_at: at,
            write: CodeBytes::from(rel32),
        }
    }
}

/// 表の行と入口のアドレスから書く中身を作る。ゲームのメモリには触らない。
pub fn plan_call_patch(def: &SiteDef, entry: u32) -> Result<CallPlan, PlanError> {
    let Use::CallRel32 { original_target } = def.kind else {
        return Err(PlanError::NotCallRow);
    };
    if entry == 0 {
        return Err(PlanError::NoEntry);
    }
    let expected: [u8; 5] = def.expected.try_into().map_err(|_| PlanError::Shape)?;
    let computed = patch::call_target(def.addr, &expected).ok_or(PlanError::Shape)?;
    if computed != original_target {
        return Err(PlanError::TableTarget {
            computed,
            table: original_target,
        });
    }
    let patched = patch::call_rel32(def.addr, entry);
    let back = patch::call_target(def.addr, &patched).ok_or(PlanError::Shape)?;
    if back != entry {
        return Err(PlanError::Encode {
            computed: back,
            entry,
        });
    }
    Ok(CallPlan {
        addr: def.addr,
        expected,
        original_target,
        entry,
        patched,
    })
}

/// 書き換え1回ぶんの指示。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rewrite {
    pub addr: u32,
    /// いまあるはずのバイト列（書き換える命令の全長）。EIPを見る範囲と止めた後に読み直す範囲もこの長さ。
    pub expected: CodeBytes,
    /// 書く位置と中身。callの差し替えは`addr + 1`からrel32の4バイト、inline detourは`addr`から全長。
    pub write_at: u32,
    pub write: CodeBytes,
}

/// EIPが命令`[addr, addr + len)`の中かどうか。`addr + len`を計算しないので32ビットの端でも回り込まない。
pub fn eip_in_range(eip: u32, addr: u32, len: usize) -> bool {
    eip >= addr && ((eip - addr) as usize) < len
}

/// スレッドを止める前に断った理由。1バイトも書いていない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Plan(PlanError),
    Unreadable,
    /// いまの5バイトが期待と違う。
    Mismatch(CodeBytes),
}

/// 試みの途中でやめた理由。止めたスレッドは再開してある。1バイトも書いていない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Abort {
    /// スレッドの一覧が取れない（`GetLastError`）。
    ListFailed(u32),
    /// 止められないスレッドがあった。`index`は何本目か（0始まり）。
    SuspendFailed { index: usize },
    /// EIPを取れないスレッドがあった。`index`は何本目か（0始まり）。
    EipUnavailable { index: usize },
    /// 止めた後に読み直せない。
    RereadUnreadable,
    /// 止めた後に読み直したら期待と違う。止める前の照合との間に誰かが書いた。
    RereadMismatch(CodeBytes),
    /// ページの保護を変えられない（`GetLastError`）。
    WriteFailed(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tried {
    Aborted(Abort),
    /// 最後の試みでも書き換える命令の中にスレッドがいた。`last_eip`はそのEIP。
    GaveUp {
        last_eip: u32,
    },
    Written(WriteDone),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Refused(Refusal),
    Aborted(Abort),
    /// 最後の試みでも書き換える命令の中にスレッドがいた。`last_eip`はそのEIP。
    GaveUp {
        last_eip: u32,
    },
    Written(WriteDone),
}

impl From<Tried> for Outcome {
    fn from(t: Tried) -> Self {
        match t {
            Tried::Aborted(a) => Outcome::Aborted(a),
            Tried::GaveUp { last_eip } => Outcome::GaveUp { last_eip },
            Tried::Written(d) => Outcome::Written(d),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tries {
    pub attempts: u32,
    /// 書き換える命令の中にスレッドがいてやり直した回数。
    pub in_range: u32,
    pub threads: usize,
    /// 全部の試みで止めたのべ数と再開したのべ数。必ず同じになる。
    pub suspended_total: u32,
    pub resumed_total: u32,
    pub resume_failures: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstallReport {
    pub outcome: Outcome,
    pub plan: Option<CallPlan>,
    pub tries: Tries,
    pub readback: Option<CodeBytes>,
}

impl InstallReport {
    pub fn written(&self) -> bool {
        matches!(self.outcome, Outcome::Written(_))
    }
}

/// 止めたスレッドの一覧。`Drop`で全部再開してからハンドルを閉じる。パニックで抜けるときも通る。
struct Stopped<'a> {
    env: &'a mut dyn HookEnv,
    threads: Vec<ThreadRef>,
    /// 止めた数。先頭から順に止めるので`threads[..suspended]`が止めたスレッド。
    suspended: usize,
    suspended_total: u32,
    resumed_total: u32,
    resume_failures: u32,
}

impl<'a> Stopped<'a> {
    fn new(env: &'a mut dyn HookEnv, threads: Vec<ThreadRef>) -> Self {
        Stopped {
            env,
            threads,
            suspended: 0,
            suspended_total: 0,
            resumed_total: 0,
            resume_failures: 0,
        }
    }

    /// 先頭から順に止める。`Err`は止められなかったスレッドの番号。
    fn suspend_all(&mut self) -> Result<(), usize> {
        for &t in &self.threads {
            if !self.env.suspend(t) {
                return Err(self.suspended);
            }
            self.suspended += 1;
            self.suspended_total += 1;
        }
        Ok(())
    }

    /// 止めた分を後ろから再開する。ヒープを使わない。
    fn resume_all(&mut self) {
        while self.suspended > 0 {
            self.suspended -= 1;
            if let Some(&t) = self.threads.get(self.suspended) {
                self.resumed_total += 1;
                if !self.env.resume(t) {
                    self.resume_failures += 1;
                }
            }
        }
    }

    fn close_all(&mut self) {
        for &t in &self.threads {
            self.env.close(t);
        }
        self.threads.clear();
    }

    fn finish(mut self) -> (u32, u32, u32) {
        self.resume_all();
        self.close_all();
        (
            self.suspended_total,
            self.resumed_total,
            self.resume_failures,
        )
    }
}

impl Drop for Stopped<'_> {
    fn drop(&mut self) {
        // 閉じたハンドルでは再開できないので先に再開する。`finish`の後なら何もしない。
        self.resume_all();
        self.close_all();
    }
}

enum Attempt {
    InRange(u32),
    Stop(Abort),
    Wrote(WriteDone),
}

/// 1回の試みのうちスレッドを止めて書くまで。呼び手が`Stopped`を手放すまでヒープを使わない。
fn attempt_while_stopped(s: &mut Stopped<'_>, rw: &Rewrite) -> Attempt {
    if let Err(index) = s.suspend_all() {
        return Attempt::Stop(Abort::SuspendFailed { index });
    }
    let len = rw.expected.len();
    // SuspendThreadは相手が止まるのを待たずに戻る。GetThreadContextは相手が止まってから戻る。
    // 全部のスレッドのEIPを読めば全部止まったことも分かる。
    for (index, &t) in s.threads.iter().enumerate() {
        match s.env.eip(t) {
            None => return Attempt::Stop(Abort::EipUnavailable { index }),
            Some(eip) if eip_in_range(eip, rw.addr, len) => return Attempt::InRange(eip),
            Some(_) => {}
        }
    }
    // `len`は`CodeBytes`の長さなので16以下。
    let mut now = CodeBytes {
        buf: [0u8; MAX_PATCH_LEN],
        len: rw.expected.len,
    };
    if !s.env.read_code(rw.addr, &mut now.buf[..len]) {
        return Attempt::Stop(Abort::RereadUnreadable);
    }
    if now != rw.expected {
        return Attempt::Stop(Abort::RereadMismatch(now));
    }
    match s.env.write_code(rw.write_at, rw.write.as_slice()) {
        Ok(done) => Attempt::Wrote(done),
        Err(code) => Attempt::Stop(Abort::WriteFailed(code)),
    }
}

/// スレッドを止めて書く。最大`RETRY_LIMIT`回試す。1回の手順はファイルの先頭にある。
/// 表の形の照合・いまのバイト列の照合・入口が読む値の設定は呼び手が先に済ませる。回数は`tries`に足す。
pub fn run_attempts(env: &mut dyn HookEnv, rw: &Rewrite, tries: &mut Tries) -> Tried {
    let mut last_eip = 0;
    for attempt in 1..=RETRY_LIMIT {
        tries.attempts = attempt;
        let threads = match env.open_other_threads() {
            Ok(t) => t,
            Err(code) => return Tried::Aborted(Abort::ListFailed(code)),
        };
        tries.threads = threads.len();
        let mut stopped = Stopped::new(env, threads);
        let result = attempt_while_stopped(&mut stopped, rw);
        let (s, r, f) = stopped.finish();
        tries.suspended_total += s;
        tries.resumed_total += r;
        tries.resume_failures += f;
        match result {
            Attempt::InRange(eip) => {
                tries.in_range += 1;
                last_eip = eip;
                if attempt < RETRY_LIMIT {
                    env.sleep_ms(RETRY_WAIT_MS);
                }
            }
            // 止められない・EIPを取れないスレッドは一覧を取った後に終わったのかもしれない。一覧を取り直してやり直す。
            // 最後の試みでも同じなら諦める。
            Attempt::Stop(Abort::SuspendFailed { .. } | Abort::EipUnavailable { .. })
                if attempt < RETRY_LIMIT =>
            {
                env.sleep_ms(RETRY_WAIT_MS);
            }
            Attempt::Stop(a) => return Tried::Aborted(a),
            Attempt::Wrote(done) => return Tried::Written(done),
        }
    }
    Tried::GaveUp { last_eip }
}

/// callの飛び先を入口`HookEnv::entry_address`へ変える。
/// exeの同定・image base・表・全地点の照合は呼び手が先に済ませる（`session::ready_to_install`）。
/// `window`・`copies`・`render_only_exit`: 入口が読む値。意味は`HookEnv`の`set_window`・`set_copy_table`・`set_render_only_exit`
pub fn install_call_hook(
    env: &mut dyn HookEnv,
    def: &SiteDef,
    window: u32,
    copies: &[CopyRow],
    render_only_exit: u32,
) -> InstallReport {
    let entry = env.entry_address();
    // 設定する前に入口へ来ると0アドレスへ飛ぶか前のウィンドウ・表・出口で動いてしまう。callを書く前に全部設定する。
    install_call_hook_at(env, def, entry, &mut |e, original| {
        e.set_original_target(original);
        e.set_window(window);
        e.set_copy_table(copies);
        e.set_render_only_exit(render_only_exit);
    })
}

/// マッチの開始のcall（`0x0041AB2B`）の飛び先を`HookEnv::match_entry_address`へ変える。手順は`install_call_hook`と同じ。
/// この入口が読む値は元の飛び先だけ。
pub fn install_match_hook(env: &mut dyn HookEnv, def: &SiteDef) -> InstallReport {
    let entry = env.match_entry_address();
    install_call_hook_at(env, def, entry, &mut |e, original| {
        e.set_match_original(original);
    })
}

/// callの飛び先を1地点で変える共通の手順。
/// `prepare`: 入口が読む値（少なくとも元の飛び先）を設定する。照合してからスレッドを止めるまでの間に呼ばれる
pub fn install_call_hook_at(
    env: &mut dyn HookEnv,
    def: &SiteDef,
    entry: u32,
    prepare: &mut dyn FnMut(&mut dyn HookEnv, u32),
) -> InstallReport {
    let mut report = InstallReport {
        outcome: Outcome::Refused(Refusal::Unreadable),
        plan: None,
        tries: Tries::default(),
        readback: None,
    };
    let plan = match plan_call_patch(def, entry) {
        Ok(p) => p,
        Err(e) => {
            report.outcome = Outcome::Refused(Refusal::Plan(e));
            return report;
        }
    };
    report.plan = Some(plan);
    let mut now = [0u8; 5];
    if !env.read_code(plan.addr, &mut now) {
        report.outcome = Outcome::Refused(Refusal::Unreadable);
        return report;
    }
    if now != plan.expected {
        report.outcome = Outcome::Refused(Refusal::Mismatch(CodeBytes::from(now)));
        return report;
    }
    // スレッドを止める前に設定する。止めている間の処理を増やさないため。
    prepare(env, plan.original_target);

    let tried = run_attempts(env, &plan.rewrite(), &mut report.tries);
    report.outcome = tried.into();
    if report.written() {
        let mut back = [0u8; 5];
        report.readback = env
            .read_code(plan.addr, &mut back)
            .then_some(CodeBytes::from(back));
    }
    report
}

fn plan_error_text(e: &PlanError) -> String {
    match e {
        PlanError::NotCallRow => "表の行が call 先の差し替えではない".to_string(),
        PlanError::Shape => "期待バイト列が E8 rel32 の 5 バイトではない".to_string(),
        PlanError::TableTarget { computed, table } => format!(
            "rel32 から計算した飛び先 0x{computed:08X} が表の元の飛び先 0x{table:08X} と違う"
        ),
        PlanError::Encode { computed, entry } => {
            format!("新しい rel32 の飛び先 0x{computed:08X} が入口 0x{entry:08X} にならない")
        }
        PlanError::NoEntry => "差し替え先の入口のアドレスが 0".to_string(),
    }
}

/// 試みの途中でやめた理由の文（`expected`は期待バイト列）。
pub fn abort_text(a: &Abort, expected: &[u8]) -> String {
    match a {
        Abort::ListFailed(code) => {
            format!("書きません（スレッドの一覧が取れない。GetLastError = {code}）")
        }
        Abort::SuspendFailed { index } => format!(
            "書きません（{} 本目のスレッドを止められない。止めた分は再開した）",
            index + 1
        ),
        Abort::EipUnavailable { index } => format!(
            "書きません（{} 本目のスレッドの EIP が取れない。全部再開した）",
            index + 1
        ),
        Abort::RereadUnreadable => {
            "書きません（止めた後の読み直しが読めない。全部再開した）".to_string()
        }
        Abort::RereadMismatch(now) => format!(
            "書きません（止めた後の読み直し {} が期待 {} と違う。全部再開した）",
            hex_bytes(now.as_slice()),
            hex_bytes(expected)
        ),
        Abort::WriteFailed(code) => {
            format!("書きません（ページの保護を変えられない。GetLastError = {code}。全部再開した）")
        }
    }
}

/// 残りの回は、スレッドを止められなかったかEIPを取れなかったのでやり直した回。
pub fn gave_up_text(last_eip: u32, tries: &Tries) -> String {
    format!(
        "書きません（{} 回のうち {} 回は EIP が書き換える範囲にあった。最後の EIP = 0x{last_eip:08X}）",
        tries.attempts, tries.in_range
    )
}

/// 書いたときの文。`what`は書いた中身の説明。
pub fn written_text(done: &WriteDone, what: &str) -> String {
    format!(
        "書きました（{what}。保護の戻し = {}、命令キャッシュ = {}）",
        if done.protect_restored {
            "できた"
        } else {
            "できなかった"
        },
        if done.flushed {
            "流した"
        } else {
            "流せなかった"
        }
    )
}

pub fn tries_line(label: &str, t: &Tries) -> String {
    format!(
        "{label}の試み: {} 回（EIP が範囲にあって見送った {} 回）、最後の試みのスレッド {} 本、止めたのべ {} / 再開したのべ {} / 再開に失敗 {}",
        t.attempts, t.in_range, t.threads, t.suspended_total, t.resumed_total, t.resume_failures
    )
}

/// フック地点の名前・アドレス・用途の文。
pub fn site_text(def: &SiteDef) -> String {
    format!(
        "フック地点 {} 0x{:08X}（{}）",
        def.name,
        def.addr,
        def.use_label()
    )
}

/// 書いた後に読み返した先頭の5バイトとその飛び先。
pub struct ReadBack {
    head: Option<[u8; 5]>,
    target: Option<u32>,
    entry: u32,
}

impl ReadBack {
    /// `target_of`は書いた地点`addr`の5バイトから飛び先を求める関数。`entry`は差し替え先の入口。
    pub fn new(
        bytes: Option<CodeBytes>,
        addr: u32,
        entry: u32,
        target_of: fn(u32, &[u8; 5]) -> Option<u32>,
    ) -> Self {
        let head = bytes.and_then(|b| b.head5());
        ReadBack {
            head,
            target: head.and_then(|b| target_of(addr, &b)),
            entry,
        }
    }

    fn is_entry(&self) -> bool {
        self.target == Some(self.entry)
    }

    /// `opcode`は書いた命令の先頭のバイト。`to`は飛び先の呼び名。
    pub fn text(&self, opcode: &str, to: &str) -> String {
        let Some(head) = self.head else {
            return "読み返し: 読み取り不能".to_string();
        };
        let bytes = hex_bytes(&head);
        let verdict = if self.is_entry() {
            "入口と一致"
        } else {
            "入口と不一致"
        };
        match self.target {
            Some(t) => format!("読み返し: {bytes} → {to} 0x{t:08X}（{verdict}）"),
            None => format!("読み返し: {bytes}（{opcode} で始まらない。{verdict}）"),
        }
    }
}

/// 書き込みと後始末が全部済み、読み返した飛び先も入口になっているかどうか。
pub fn wrote_cleanly(done: &WriteDone, tries: &Tries, back: &ReadBack) -> bool {
    done.protect_restored && done.flushed && tries.resume_failures == 0 && back.is_entry()
}

/// 設置の結果をログに書く。ヒープを使うのでスレッドを再開した後に呼ぶ。
/// 問題なく書けたときは詳細のログだけに書く。断ったとき・後始末や再開に失敗したとき・読み返しが入口と合わないときは簡潔なログにも残す。
pub fn write_report(out: &mut dyn Write, def: &SiteDef, r: &InstallReport) {
    if report_is_clean(r) {
        write_report_all(&mut crate::log_mode::detail_out(out), def, r);
    } else {
        write_report_all(out, def, r);
    }
}

fn read_back(r: &InstallReport, p: &CallPlan) -> ReadBack {
    ReadBack::new(r.readback, p.addr, p.entry, patch::call_target)
}

fn report_is_clean(r: &InstallReport) -> bool {
    match (&r.outcome, &r.plan) {
        (Outcome::Written(done), Some(p)) => wrote_cleanly(done, &r.tries, &read_back(r, p)),
        _ => false,
    }
}

fn write_report_all(out: &mut dyn Write, def: &SiteDef, r: &InstallReport) {
    let site = site_text(def);
    let _ = match &r.plan {
        Some(p) => writeln!(
            out,
            "フックの設置: {site}の call の飛び先を 0x{:08X} から入口 0x{:08X} へ向けました。",
            p.original_target, p.entry
        ),
        None => writeln!(out, "フックの設置: {site}"),
    };
    let head = match &r.outcome {
        Outcome::Refused(Refusal::Plan(e)) => {
            format!("書きません（止める前に断った: {}）", plan_error_text(e))
        }
        Outcome::Refused(Refusal::Unreadable) => {
            "書きません（止める前に断った: いまの 5 バイトが読めない）".to_string()
        }
        Outcome::Refused(Refusal::Mismatch(now)) => format!(
            "書きません（止める前に断った: いまの 5 バイト {} が期待 {} と違う）",
            hex_bytes(now.as_slice()),
            hex_bytes(def.expected)
        ),
        Outcome::Aborted(a) => abort_text(a, def.expected),
        Outcome::GaveUp { last_eip } => gave_up_text(*last_eip, &r.tries),
        Outcome::Written(done) => written_text(done, "rel32 の 4 バイト"),
    };
    let _ = writeln!(out, "フックの設置: {head}");
    let _ = writeln!(out, "{}", tries_line("フックの設置", &r.tries));
    if let (Outcome::Written(_), Some(p)) = (&r.outcome, &r.plan) {
        let _ = writeln!(out, "{}", read_back(r, p).text("E8", "飛び先"));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    //! 偽の`HookEnv`で手順を見る。止めている間にヒープを使っていないかどうかも、数えるアロケータ（`test_alloc`）で見る。
    use super::*;
    use crate::test_alloc;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    /// 偽物が持つスレッドの数の上限（止めた深さを固定長の配列で数えるため）。
    const MAX_FAKE_THREADS: usize = 8;
    /// 試みの上限を外した変異で検査が永久に回らないための歯止め（`RETRY_LIMIT`より十分大きい）。
    const RUNAWAY_OPENS: u32 = 10_000;

    pub(crate) const SITE_ADDR: u32 = 0x0060_1000;
    pub(crate) const ORIGINAL: u32 = 0x0060_0800;
    pub(crate) const ENTRY: u32 = 0x1000_2000;
    pub(crate) const WINDOW: u32 = 0x0070_0B00;
    pub(crate) const COPIES: [CopyRow; 2] = [
        CopyRow {
            src: 0x0070_1000,
            len: 16,
            dst: 64,
        },
        CopyRow {
            src: 0x0070_2002,
            len: 8,
            dst: 80,
        },
    ];

    pub(crate) fn synthetic_def() -> SiteDef {
        let bytes = patch::call_rel32(SITE_ADDR, ORIGINAL);
        SiteDef {
            name: "synthetic_call",
            addr: SITE_ADDR,
            expected: Box::leak(Box::new(bytes)),
            kind: Use::CallRel32 {
                original_target: ORIGINAL,
            },
            source: "合成",
        }
    }

    type EipScript = Box<dyn FnMut(u32, usize) -> Option<u32>>;

    pub(crate) const EXIT: u32 = 0x0060_1259;

    pub(crate) struct FakeHook {
        pub mem_base: u32,
        pub mem: [u8; 16],
        /// 偽のメモリの2つ目の範囲。callの差し替えとinline detourを1回の実行で両方書く検査用。
        pub mem2_base: u32,
        pub mem2: [u8; 16],
        /// 偽のメモリの3つ目の範囲。マッチの開始のフックも同じ実行で書く検査用。ここへの4バイトの書き込みは元の飛び先（`set_match`）を設定した後でなければならない。
        pub mem3_base: u32,
        pub mem3: [u8; 16],
        pub match_entry: u32,
        pub set_match: Option<u32>,
        pub threads: usize,
        pub eip: EipScript,
        pub suspend_fail: Option<(u32, usize)>,
        /// 最初に止めたとき`mem`の中身をこれに替える。止める前の照合と止めた後の間に誰かが書いた場合を作る。
        pub mutate_on_first_suspend: Option<[u8; 5]>,
        pub panic_in_eip: bool,
        pub write_fail: Option<u32>,
        /// 書けたときに返す保護の戻しと命令キャッシュのフラッシュの結果。
        pub write_done: WriteDone,
        pub entry: u32,
        pub now: u64,
        pub counter_fn: fn(u64) -> u32,

        pub opens: u32,
        pub suspends: u32,
        pub resumes: u32,
        pub closes: u32,
        pub opened_handles: u32,
        pub eip_calls: u32,
        pub writes: u32,
        pub written_at: Option<u32>,
        pub set_original: Option<u32>,
        pub set_window: Option<u32>,
        pub set_copies: Option<Vec<CopyRow>>,
        pub set_exit: Option<u32>,
        /// 入口の静的変数を設定する前に書いた回数（手順の順の誤り）。
        pub writes_before_setup: u32,
        pub tramp_addr: u32,
        pub tramp_alloc_fail: Option<u32>,
        pub tramp_commit_fail: Option<u32>,
        pub tramp_allocs: u32,
        pub tramp_committed: Option<(u32, Vec<u8>)>,
        pub tramp_released: Vec<u32>,
        pub tramp_set: Vec<u32>,
        /// 止めている間にトランポリンを確保・書き・返した回数（手順の順の誤り）。
        pub tramp_while_stopped: u32,
        pub detour_entry: u32,
        pub sleeps: Vec<u32>,
        pub depth: [u32; MAX_FAKE_THREADS],
        pub stopped_now: u32,
        alloc_at_stop: u64,
        /// 止めている間に割り当て・解放があった回数（全部再開したときに数える）。
        pub alloc_violations: u32,
        /// 止めていない間にEIP・読み直し・書き込みが呼ばれた回数（手順の順の誤り）。
        pub unstopped_ops: u32,
        pub called_any: u32,
    }

    impl FakeHook {
        pub(crate) fn new(threads: usize) -> Self {
            assert!(threads <= MAX_FAKE_THREADS);
            let def = synthetic_def();
            let mut mem = [0x90u8; 16];
            mem[..5].copy_from_slice(def.expected);
            FakeHook {
                mem_base: SITE_ADDR,
                mem,
                mem2_base: 0,
                mem2: [0x90; 16],
                mem3_base: 0,
                mem3: [0x90; 16],
                match_entry: 0x1000_4000,
                set_match: None,
                threads,
                eip: Box::new(|_, i| Some(0x0070_0000 + i as u32 * 0x100)),
                suspend_fail: None,
                mutate_on_first_suspend: None,
                panic_in_eip: false,
                write_fail: None,
                write_done: WriteDone {
                    protect_restored: true,
                    flushed: true,
                },
                entry: ENTRY,
                now: 1_000_000,
                counter_fn: |_| 0,
                opens: 0,
                suspends: 0,
                resumes: 0,
                closes: 0,
                opened_handles: 0,
                eip_calls: 0,
                writes: 0,
                written_at: None,
                set_original: None,
                set_window: None,
                set_copies: None,
                set_exit: None,
                writes_before_setup: 0,
                tramp_addr: 0x0080_0000,
                tramp_alloc_fail: None,
                tramp_commit_fail: None,
                tramp_allocs: 0,
                tramp_committed: None,
                tramp_released: Vec::new(),
                tramp_set: Vec::new(),
                tramp_while_stopped: 0,
                detour_entry: 0x1000_3000,
                sleeps: Vec::new(),
                depth: [0; MAX_FAKE_THREADS],
                stopped_now: 0,
                alloc_at_stop: 0,
                alloc_violations: 0,
                unstopped_ops: 0,
                called_any: 0,
            }
        }

        fn region(&mut self, addr: u32, len: usize) -> Option<&mut [u8]> {
            let inside = |base: u32| {
                let off = addr.checked_sub(base)? as usize;
                (off + len <= 16).then_some(off)
            };
            if let Some(off) = inside(self.mem_base) {
                return Some(&mut self.mem[off..off + len]);
            }
            if self.mem2_base != 0
                && let Some(off) = inside(self.mem2_base)
            {
                return Some(&mut self.mem2[off..off + len]);
            }
            if self.mem3_base != 0
                && let Some(off) = inside(self.mem3_base)
            {
                return Some(&mut self.mem3[off..off + len]);
            }
            None
        }

        /// 書く前に設定すべき値が設定されているかどうか。`bytes_len`が4ならcallの差し替え、5以上ならinline detour。`mem3`の範囲は開始のフック。
        fn setup_done(&self, addr: u32, bytes_len: usize) -> bool {
            if self.mem3_base != 0 && addr.wrapping_sub(self.mem3_base) < 16 {
                self.set_match.is_some()
            } else if bytes_len == 4 {
                self.set_window.is_some()
                    && self.set_original.is_some()
                    && self.set_copies.is_some()
                    && self.set_exit.is_some()
            } else {
                let committed = self.tramp_committed.as_ref().map(|(a, _)| *a);
                self.tramp_set
                    .last()
                    .is_some_and(|&t| t != 0 && Some(t) == committed)
            }
        }

        fn thread_index(t: ThreadRef) -> usize {
            t.0 - 1
        }

        pub(crate) fn all_resumed(&self) -> bool {
            self.depth.iter().all(|&d| d == 0) && self.stopped_now == 0
        }
    }

    impl HookEnv for FakeHook {
        fn open_other_threads(&mut self) -> Result<Vec<ThreadRef>, u32> {
            self.called_any += 1;
            self.opens += 1;
            assert!(
                self.opens <= RUNAWAY_OPENS,
                "試みが止まらない（上限が効いていない）"
            );
            self.opened_handles += self.threads as u32;
            Ok((1..=self.threads).map(ThreadRef).collect())
        }
        fn suspend(&mut self, t: ThreadRef) -> bool {
            self.called_any += 1;
            let i = Self::thread_index(t);
            if self.suspend_fail == Some((self.opens, i)) || self.suspend_fail == Some((0, i)) {
                return false;
            }
            if self.stopped_now == 0 {
                self.alloc_at_stop = test_alloc::count();
                if let Some(bytes) = self.mutate_on_first_suspend.take() {
                    self.mem[..5].copy_from_slice(&bytes);
                }
            }
            self.stopped_now += 1;
            self.suspends += 1;
            if let Some(d) = self.depth.get_mut(i) {
                *d += 1;
            }
            true
        }
        fn resume(&mut self, t: ThreadRef) -> bool {
            self.called_any += 1;
            let i = Self::thread_index(t);
            if let Some(d) = self.depth.get_mut(i) {
                *d = d.saturating_sub(1);
            }
            self.resumes += 1;
            self.stopped_now = self.stopped_now.saturating_sub(1);
            if self.stopped_now == 0 && test_alloc::count() != self.alloc_at_stop {
                self.alloc_violations += 1;
            }
            true
        }
        fn close(&mut self, _t: ThreadRef) {
            self.called_any += 1;
            self.closes += 1;
        }
        fn eip(&mut self, t: ThreadRef) -> Option<u32> {
            self.called_any += 1;
            self.eip_calls += 1;
            if self.stopped_now == 0 || self.stopped_now as usize != self.threads {
                self.unstopped_ops += 1;
            }
            if self.panic_in_eip {
                panic!("偽物: 止めている間のパニック");
            }
            (self.eip)(self.opens, Self::thread_index(t))
        }
        fn read_code(&mut self, addr: u32, buf: &mut [u8]) -> bool {
            self.called_any += 1;
            match self.region(addr, buf.len()) {
                Some(r) => {
                    buf.copy_from_slice(r);
                    true
                }
                None => false,
            }
        }
        fn write_code(&mut self, addr: u32, bytes: &[u8]) -> Result<WriteDone, u32> {
            self.called_any += 1;
            if self.stopped_now as usize != self.threads {
                self.unstopped_ops += 1;
            }
            if !self.setup_done(addr, bytes.len()) {
                self.writes_before_setup += 1;
            }
            if let Some(code) = self.write_fail {
                return Err(code);
            }
            self.region(addr, bytes.len())
                .expect("偽物: 窓の外に書いた")
                .copy_from_slice(bytes);
            self.writes += 1;
            self.written_at = Some(addr);
            Ok(self.write_done)
        }
        fn set_original_target(&mut self, target: u32) {
            self.called_any += 1;
            assert_eq!(self.writes, 0, "元の飛び先を書いた後に置いた");
            self.set_original = Some(target);
        }
        fn set_window(&mut self, addr: u32) {
            self.called_any += 1;
            self.set_window = Some(addr);
        }
        fn set_copy_table(&mut self, rows: &[CopyRow]) {
            self.called_any += 1;
            self.set_copies = Some(rows.to_vec());
        }
        fn set_render_only_exit(&mut self, addr: u32) {
            self.called_any += 1;
            self.set_exit = Some(addr);
        }
        fn entry_address(&self) -> u32 {
            self.entry
        }
        fn match_entry_address(&self) -> u32 {
            self.match_entry
        }
        fn set_match_original(&mut self, target: u32) {
            self.called_any += 1;
            self.set_match = Some(target);
        }
        fn sleep_ms(&mut self, ms: u32) {
            self.sleeps.push(ms);
            self.now += ms as u64;
        }
        fn now_ms(&self) -> u64 {
            self.now
        }
        fn counter(&self) -> u32 {
            (self.counter_fn)(self.now)
        }
    }

    fn log_of(def: &SiteDef, r: &InstallReport) -> String {
        let mut out = Vec::new();
        write_report(&mut out, def, r);
        String::from_utf8(out).expect("ログは UTF-8")
    }

    /// どの経路でも守ること: 止めた数と再開した数が同じ・開いたハンドルを全部閉じた・止めている間にヒープを使っていない・止めていない間にEIPを読んだり書いたりしていない。
    fn assert_balanced(f: &FakeHook, r: &InstallReport) {
        assert_eq!(f.suspends, f.resumes, "止めた数と再開した数");
        assert!(f.all_resumed(), "止めたままのスレッドがある: {:?}", f.depth);
        assert_eq!(f.opened_handles, f.closes, "開いたハンドルと閉じた数");
        assert_eq!(r.tries.suspended_total, f.suspends);
        assert_eq!(r.tries.resumed_total, f.resumes);
        assert_eq!(f.alloc_violations, 0, "止めている間にヒープを使った");
        assert_eq!(f.unstopped_ops, 0, "全部を止めずに EIP を読んだ・書いた");
        assert_eq!(
            f.writes_before_setup, 0,
            "窓のアドレス・元の飛び先・コピーの表・出口を置く前に書いた"
        );
    }

    #[test]
    fn read_back_text_and_the_clean_check_follow_the_five_bytes() {
        let back = |b: Option<CodeBytes>| ReadBack::new(b, SITE_ADDR, ENTRY, patch::call_target);
        let ok = CodeBytes::from(patch::call_rel32(SITE_ADDR, ENTRY));
        let other = CodeBytes::from(patch::call_rel32(SITE_ADDR, ORIGINAL));
        let not_call = CodeBytes::from([0xE9, 0, 0, 0, 0]);
        let text = |b| back(b).text("E8", "飛び先");
        assert_eq!(
            text(Some(ok)),
            format!(
                "読み返し: {} → 飛び先 0x10002000（入口と一致）",
                hex_bytes(ok.as_slice())
            )
        );
        assert_eq!(
            text(Some(other)),
            format!(
                "読み返し: {} → 飛び先 0x00600800（入口と不一致）",
                hex_bytes(other.as_slice())
            )
        );
        assert_eq!(
            text(Some(not_call)),
            format!(
                "読み返し: {}（E8 で始まらない。入口と不一致）",
                hex_bytes(not_call.as_slice())
            )
        );
        assert_eq!(text(None), "読み返し: 読み取り不能");

        let done = |protect_restored, flushed| WriteDone {
            protect_restored,
            flushed,
        };
        let failed_resume = Tries {
            resume_failures: 1,
            ..Tries::default()
        };
        let t = Tries::default();
        assert!(wrote_cleanly(&done(true, true), &t, &back(Some(ok))));
        assert!(!wrote_cleanly(&done(false, true), &t, &back(Some(ok))));
        assert!(!wrote_cleanly(&done(true, false), &t, &back(Some(ok))));
        assert!(!wrote_cleanly(
            &done(true, true),
            &failed_resume,
            &back(Some(ok))
        ));
        assert!(!wrote_cleanly(&done(true, true), &t, &back(Some(other))));
        assert!(!wrote_cleanly(&done(true, true), &t, &back(None)));
    }

    #[test]
    fn plan_encodes_rel32_forward_and_backward() {
        let def = synthetic_def();
        let p = plan_call_patch(&def, 0x1000_2000).unwrap();
        assert_eq!(p.patched, [0xE8, 0xFB, 0x0F, 0xA0, 0x0F]);
        assert_eq!(p.rel32_write(), (SITE_ADDR + 1, [0xFB, 0x0F, 0xA0, 0x0F]));
        let p = plan_call_patch(&def, 0x0001_0000).unwrap();
        assert_eq!(p.patched, [0xE8, 0xFB, 0xEF, 0xA0, 0xFF]);
        assert_eq!(p.rel32_write(), (SITE_ADDR + 1, [0xFB, 0xEF, 0xA0, 0xFF]));
        assert_eq!(p.original_target, ORIGINAL);
        assert_eq!(p.expected, [0xE8, 0xFB, 0xF7, 0xFF, 0xFF]);
    }

    #[test]
    fn plan_rejects_bad_shapes_and_target_mismatch() {
        let def = synthetic_def();
        let e9 = SiteDef {
            expected: &[0xE9, 0xFB, 0xF7, 0xFF, 0xFF],
            ..def
        };
        assert_eq!(plan_call_patch(&e9, ENTRY), Err(PlanError::Shape));
        let short = SiteDef {
            expected: &[0xE8, 0xFB, 0xF7, 0xFF],
            ..def
        };
        assert_eq!(plan_call_patch(&short, ENTRY), Err(PlanError::Shape));
        let long = SiteDef {
            expected: &[0xE8, 0xFB, 0xF7, 0xFF, 0xFF, 0x90],
            ..def
        };
        assert_eq!(plan_call_patch(&long, ENTRY), Err(PlanError::Shape));
        let detour = SiteDef {
            kind: Use::VerifyOnly { instr_lens: None },
            ..def
        };
        assert_eq!(plan_call_patch(&detour, ENTRY), Err(PlanError::NotCallRow));
        let wrong = SiteDef {
            kind: Use::CallRel32 {
                original_target: ORIGINAL + 1,
            },
            ..def
        };
        assert_eq!(
            plan_call_patch(&wrong, ENTRY),
            Err(PlanError::TableTarget {
                computed: ORIGINAL,
                table: ORIGINAL + 1
            })
        );
    }

    #[test]
    fn eip_range_is_the_whole_length_of_the_rewrite() {
        assert!(eip_in_range(SITE_ADDR, SITE_ADDR, 5));
        assert!(eip_in_range(SITE_ADDR + 4, SITE_ADDR, 5));
        assert!(!eip_in_range(SITE_ADDR + 5, SITE_ADDR, 5));
        assert!(!eip_in_range(SITE_ADDR - 1, SITE_ADDR, 5));
        assert!(!eip_in_range(0, SITE_ADDR, 5));
        assert!(!eip_in_range(u32::MAX, 0xFFFF_FFF0, 5));
        assert!(eip_in_range(u32::MAX, 0xFFFF_FFFC, 5));
        assert!(eip_in_range(SITE_ADDR + 5, SITE_ADDR, 9));
        assert!(eip_in_range(SITE_ADDR + 8, SITE_ADDR, 9));
        assert!(!eip_in_range(SITE_ADDR + 9, SITE_ADDR, 9));
    }

    #[test]
    fn writes_rel32_when_no_eip_is_in_range() {
        let def = synthetic_def();
        let mut f = FakeHook::new(3);
        let r = install_call_hook(&mut f, &def, WINDOW, &COPIES, EXIT);
        assert_eq!(
            r.outcome,
            Outcome::Written(WriteDone {
                protect_restored: true,
                flushed: true
            })
        );
        assert_eq!(f.writes, 1);
        assert_eq!(f.written_at, Some(SITE_ADDR + 1));
        assert_eq!(f.set_original, Some(ORIGINAL));
        assert_eq!(f.set_window, Some(WINDOW));
        assert_eq!(f.set_copies, Some(COPIES.to_vec()));
        assert_eq!(r.tries.attempts, 1);
        assert_eq!(r.tries.threads, 3);
        let want = patch::call_rel32(SITE_ADDR, ENTRY);
        assert_eq!(f.mem[..5], want);
        assert_eq!(r.readback, Some(CodeBytes::from(want)));
        assert_eq!(f.suspends, 3);
        assert_balanced(&f, &r);
        let log = log_of(&def, &r);
        assert!(
            log.contains("フックの設置: 書きました（rel32 の 4 バイト。保護の戻し = できた、命令キャッシュ = 流した）"),
            "{log}"
        );
        assert!(
            log.contains(&format!(
                "読み返し: {} → 飛び先 0x{ENTRY:08X}（入口と一致）",
                hex_bytes(&want)
            )),
            "{log}"
        );
        assert!(log.contains(
            "フックの設置の試み: 1 回（EIP が範囲にあって見送った 0 回）、最後の試みのスレッド 3 本、止めたのべ 3 / 再開したのべ 3 / 再開に失敗 0"
        ));
    }

    #[test]
    fn match_hook_points_at_its_own_entry() {
        const MSITE: u32 = 0x0060_2000;
        const MORIG: u32 = 0x0060_2800;
        let bytes = patch::call_rel32(MSITE, MORIG);
        let def = SiteDef {
            name: "synthetic_match",
            addr: MSITE,
            expected: Box::leak(Box::new(bytes)),
            kind: Use::CallRel32 {
                original_target: MORIG,
            },
            source: "合成",
        };
        let mut f = FakeHook::new(2);
        f.mem3_base = MSITE;
        f.mem3[..5].copy_from_slice(&bytes);
        let r = install_match_hook(&mut f, &def);
        assert!(r.written(), "{:?}", r.outcome);
        assert_eq!(f.written_at, Some(MSITE + 1));
        assert_eq!(f.mem3[..5], patch::call_rel32(MSITE, f.match_entry));
        assert_eq!(f.set_match, Some(MORIG));
        assert_eq!(f.set_original, None, "入力の入口の元の飛び先に触った");
        assert_balanced(&f, &r);
        let mut f = FakeHook::new(2);
        f.mem3_base = MSITE;
        f.mem3[..5].copy_from_slice(&bytes);
        f.match_entry = 0;
        let r = install_match_hook(&mut f, &def);
        assert_eq!(
            r.outcome,
            Outcome::Refused(Refusal::Plan(PlanError::NoEntry))
        );
        assert_eq!((f.writes, f.suspends), (0, 0));
        assert!(log_of(&def, &r).contains("差し替え先の入口のアドレスが 0"));
    }

    #[test]
    fn retries_while_an_eip_is_in_range_then_writes() {
        let def = synthetic_def();
        let mut f = FakeHook::new(3);
        f.eip = Box::new(|attempt, i| {
            if i == 1 && attempt <= 3 {
                Some(SITE_ADDR + 2)
            } else {
                Some(0x0070_0000)
            }
        });
        let r = install_call_hook(&mut f, &def, WINDOW, &COPIES, EXIT);
        assert!(r.written());
        assert_eq!(r.tries.attempts, 4);
        assert_eq!(r.tries.in_range, 3);
        assert_eq!(f.writes, 1);
        assert_eq!(f.sleeps, vec![RETRY_WAIT_MS; 3]);
        assert_eq!(f.opens, 4);
        assert_eq!(f.suspends, 12);
        assert_balanced(&f, &r);
    }

    #[test]
    fn gives_up_after_the_retry_limit_without_writing() {
        let def = synthetic_def();
        let mut f = FakeHook::new(2);
        f.eip = Box::new(|_, i| Some(if i == 0 { SITE_ADDR } else { 0x0070_0000 }));
        let r = install_call_hook(&mut f, &def, WINDOW, &COPIES, EXIT);
        assert_eq!(
            r.outcome,
            Outcome::GaveUp {
                last_eip: SITE_ADDR
            }
        );
        assert_eq!(f.writes, 0);
        assert_eq!(f.opens, RETRY_LIMIT);
        assert_eq!(r.tries.attempts, RETRY_LIMIT);
        assert_eq!(r.tries.in_range, RETRY_LIMIT);
        assert_eq!(f.sleeps.len() as u32, RETRY_LIMIT - 1);
        assert_eq!(f.mem[..5], *def.expected);
        assert_balanced(&f, &r);
        assert!(log_of(&def, &r).contains(&format!(
            "書きません（50 回のうち 50 回は EIP が書き換える範囲にあった。最後の EIP = 0x{SITE_ADDR:08X}）"
        )));
    }

    #[test]
    fn eip_unavailable_aborts_without_writing() {
        let def = synthetic_def();
        let mut f = FakeHook::new(3);
        f.eip = Box::new(|_, i| if i == 2 { None } else { Some(0x0070_0000) });
        let r = install_call_hook(&mut f, &def, WINDOW, &COPIES, EXIT);
        assert_eq!(
            r.outcome,
            Outcome::Aborted(Abort::EipUnavailable { index: 2 })
        );
        assert_eq!(f.writes, 0);
        assert_eq!(f.opens, RETRY_LIMIT);
        assert_eq!(f.mem[..5], *def.expected);
        assert_balanced(&f, &r);
        assert!(
            log_of(&def, &r)
                .contains("書きません（3 本目のスレッドの EIP が取れない。全部再開した）")
        );
    }

    #[test]
    fn reread_mismatch_after_stopping_aborts_without_writing() {
        let def = synthetic_def();
        let mut f = FakeHook::new(2);
        let other = patch::call_rel32(SITE_ADDR, 0x0055_0000);
        f.mutate_on_first_suspend = Some(other);
        let r = install_call_hook(&mut f, &def, WINDOW, &COPIES, EXIT);
        assert_eq!(
            r.outcome,
            Outcome::Aborted(Abort::RereadMismatch(CodeBytes::from(other)))
        );
        assert_eq!(f.writes, 0);
        assert_eq!(f.mem[..5], other);
        assert_balanced(&f, &r);
        assert!(log_of(&def, &r).contains(&format!(
            "書きません（止めた後の読み直し {} が期待 {} と違う。全部再開した）",
            hex_bytes(&other),
            hex_bytes(def.expected)
        )));
    }

    #[test]
    fn mismatch_before_stopping_touches_nothing() {
        let def = synthetic_def();
        let mut f = FakeHook::new(2);
        f.mem[3] ^= 0x01;
        let r = install_call_hook(&mut f, &def, WINDOW, &COPIES, EXIT);
        assert!(matches!(r.outcome, Outcome::Refused(Refusal::Mismatch(_))));
        assert_eq!((f.opens, f.suspends, f.writes), (0, 0, 0));
        assert_eq!(f.set_original, None);
        assert_eq!(f.set_window, None, "書かないのに窓のアドレスを置いた");
        assert_eq!(f.set_copies, None, "書かないのにコピーの表を置いた");
        assert_eq!(f.set_exit, None, "書かないのに出口を置いた");
        assert_eq!(r.tries.attempts, 0);
    }

    #[test]
    fn window_and_copies_are_set_before_the_rel32_is_written() {
        let def = synthetic_def();
        for (w, c, x) in [(WINDOW, &COPIES[..], EXIT), (0, &[][..], 0)] {
            let mut f = FakeHook::new(2);
            let r = install_call_hook(&mut f, &def, w, c, x);
            assert!(r.written());
            assert_eq!(f.set_window, Some(w));
            assert_eq!(f.set_copies.as_deref(), Some(c));
            assert_eq!(f.set_exit, Some(x));
            assert_eq!(f.writes, 1);
            assert_eq!(
                f.writes_before_setup, 0,
                "窓のアドレス・コピーの表・出口を置く前に書いた"
            );
        }
    }

    #[test]
    fn suspend_failure_resumes_and_retries_with_a_fresh_list() {
        let def = synthetic_def();
        let mut f = FakeHook::new(4);
        f.suspend_fail = Some((1, 2));
        let r = install_call_hook(&mut f, &def, WINDOW, &COPIES, EXIT);
        assert!(matches!(r.outcome, Outcome::Written(_)), "{:?}", r.outcome);
        assert_eq!(f.writes, 1);
        assert_eq!(f.opens, 2);
        assert_eq!(r.tries.attempts, 2);
        // 1回目: 0と1を止めて2で止まる。2回目: 4本とも止める。
        assert_eq!(f.suspends, 2 + 4);
        assert_balanced(&f, &r);
    }

    #[test]
    fn suspend_failure_every_time_gives_up_without_writing() {
        let def = synthetic_def();
        let mut f = FakeHook::new(4);
        f.suspend_fail = Some((0, 2));
        let r = install_call_hook(&mut f, &def, WINDOW, &COPIES, EXIT);
        assert_eq!(
            r.outcome,
            Outcome::Aborted(Abort::SuspendFailed { index: 2 })
        );
        assert_eq!(f.writes, 0);
        assert_eq!(f.opens, RETRY_LIMIT);
        assert_eq!(f.mem[..5], *def.expected);
        assert_balanced(&f, &r);
    }

    #[test]
    fn write_failure_is_reported_and_threads_resume() {
        let def = synthetic_def();
        let mut f = FakeHook::new(2);
        f.write_fail = Some(5);
        let r = install_call_hook(&mut f, &def, WINDOW, &COPIES, EXIT);
        assert_eq!(r.outcome, Outcome::Aborted(Abort::WriteFailed(5)));
        assert_eq!(r.readback, None);
        assert_balanced(&f, &r);
    }

    #[test]
    fn panic_while_stopped_still_resumes_everything() {
        let def = synthetic_def();
        let mut f = FakeHook::new(3);
        f.panic_in_eip = true;
        let r = catch_unwind(AssertUnwindSafe(|| {
            install_call_hook(&mut f, &def, WINDOW, &COPIES, EXIT)
        }));
        assert!(r.is_err());
        assert_eq!(f.suspends, 3);
        assert_eq!(f.resumes, 3);
        assert!(f.all_resumed());
        assert_eq!(f.opened_handles, f.closes);
        assert_eq!(f.writes, 0);
    }
}
