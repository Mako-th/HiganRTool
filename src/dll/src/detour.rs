//! ゲームのコードの途中に自前の処理を割り込ませる（inline detour）。命令の先頭に`E9 rel32`（jmp）を書いて自前の入口へ飛ばす。
//! 上書きする元の命令はトランポリン（別に確保したページ）へコピーしておく。入口がトランポリンへ飛ぶと元の命令を実行して続きへ戻る。
//!
//! 設置の手順（`install_detour`）:
//! 1. 表の行といまのバイト列を照合する。合わなければ何も書かない
//! 2. トランポリンを確保し、元の命令と戻りの`E9`を書いて実行可能にする。スレッドを止めた後は確保できないので先に済ませる
//! 3. トランポリンのアドレスを入口の静的変数に設定する。`E9`を書いた直後から入口が呼ばれうるため
//! 4. ほかのスレッドを止めて`E9`を書く。命令が5バイトより長ければ残りをNOPで埋める。止め方はcallの差し替えと共通（`hook::run_attempts`）
//! 5. 読み返して飛び先が入口になったかをログに書く
//!
//! 一度書いたら元に戻さない。
//! バイト列の組み立てと照合は`higanr_core::patch`、Win32の呼び出しは`DetourEnv`の先（`hook_win::RealHook`）にある。
#![forbid(unsafe_code)]

use std::io::Write;

use higanr_core::patch::{self, PatchBuf, SiteError, TrampolineBuf};

use crate::hook::{
    Abort, CodeBytes, HookEnv, ReadBack, Rewrite, Tried, Tries, WriteDone, abort_text,
    gave_up_text, run_attempts, site_text, tries_line, written_text, wrote_cleanly,
};
use crate::sites::{SiteDef, Use, hex_bytes};

/// inline detourの設置に要る操作。`HookEnv`にトランポリンのページの操作と入口の設定を足す。
pub trait DetourEnv: HookEnv {
    /// トランポリンのページを確保する。スレッドを止める前に呼ぶ。戻り値: ページの先頭のアドレス。失敗したら`GetLastError`の値
    fn alloc_trampoline(&mut self, len: usize) -> Result<u32, u32>;
    /// 確保したページに`bytes`を書いて実行可能な保護にする。
    /// 戻りの`E9`の中身は置くアドレスで変わるので`bytes`は確保の後に作る。
    fn write_and_seal_trampoline(&mut self, addr: u32, bytes: &[u8]) -> Result<(), u32>;
    /// ページを解放する。このページへ飛ぶ命令がまだないときだけ呼ぶ。
    fn free_trampoline(&mut self, addr: u32);
    /// 入口が飛ぶトランポリンのアドレスを設定する。`E9`を書く前に呼ぶ。0のままだと入口が0アドレスへ飛ぶ。
    fn set_trampoline(&mut self, addr: u32);
    /// `E9`の飛び先になる入口のアドレス。`HookEnv::entry_address`はcallの差し替えに使う入口なので別に持つ。
    fn detour_entry_address(&self) -> u32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrampError {
    /// ページを確保できない（`GetLastError`）。
    Alloc(u32),
    /// 書き込めない・実行可能な保護にできない（`GetLastError`）。
    Commit(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetourRefusal {
    /// 表の行がinline detour（`Use::Detour`）でない。
    NotDetourRow,
    /// 署名の照合（`check_site`）で断られた（長さ不足・相対の分岐・書き換え禁止の範囲・命令ごとの長さの和の違い）。
    Site(SiteError),
    /// 命令の全長が5〜16バイトでないので`E9 rel32`を書けない。
    PatchShape,
    /// トランポリンが長すぎる（元の命令 ＋ 5バイトが上限を超える）。
    TrampolineTooLong,
    /// いまのバイト列が読み取れない。
    Unreadable,
    /// いまのバイト列が期待と違う。
    Mismatch(CodeBytes),
    /// トランポリンを用意できない。
    Trampoline(TrampError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetourOutcome {
    Refused(DetourRefusal),
    Aborted(Abort),
    GaveUp { last_eip: u32 },
    Written(WriteDone),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetourPlan {
    pub addr: u32,
    /// いまあるはずのバイト列。書き換える命令の全長ぶん。
    pub expected: &'static [u8],
    /// 入口のアドレス（`E9 rel32`の飛び先）。
    pub entry: u32,
    /// `addr`に書くバイト列。`E9 rel32`と残りを埋めるNOPで`expected`と同じ長さ。
    pub patch: PatchBuf,
}

impl DetourPlan {
    /// アドレス`tramp_at`に置くトランポリンの中身を作る。
    pub fn trampoline(&self, tramp_at: u32) -> Option<TrampolineBuf> {
        let site = self.core_site();
        patch::trampoline_bytes(&site, tramp_at)
    }

    fn core_site(&self) -> patch::Site {
        patch::Site {
            name: "detour",
            addr: self.addr,
            expected: self.expected,
            // `trampoline_bytes`は`expected`の長さだけを見る。命令ごとの長さは空でよい。
            instr_lens: &[],
        }
    }

    /// スレッドを止めている間の手順（`run_attempts`）へ渡す形。EIPを見る範囲・読み直す範囲・書く範囲はどれも命令の全長。
    pub fn rewrite(&self) -> Rewrite {
        // `plan_detour`を通ったので全長は5〜16。`CodeBytes`に必ず収まる。
        let expected = CodeBytes::new(self.expected).unwrap_or(CodeBytes::from([0u8; 5]));
        let write = CodeBytes::new(&self.patch.bytes[..self.patch.len]).unwrap_or(expected);
        Rewrite {
            addr: self.addr,
            expected,
            write_at: self.addr,
            write,
        }
    }
}

/// 表の行を照合し（`higanr_core::patch::check_site`）、書くバイト列を作る。ゲームのメモリには触らない。
pub fn plan_detour(
    def: &SiteDef,
    entry: u32,
    forbidden: &[patch::AddrRange],
) -> Result<DetourPlan, DetourRefusal> {
    let Use::Detour { instr_lens } = def.kind else {
        return Err(DetourRefusal::NotDetourRow);
    };
    let site = patch::Site {
        name: def.name,
        addr: def.addr,
        expected: def.expected,
        instr_lens,
    };
    patch::check_site(&site, forbidden).map_err(DetourRefusal::Site)?;
    let patch = patch::patch_bytes(&site, entry).ok_or(DetourRefusal::PatchShape)?;
    // トランポリンの長さは置くアドレスによらない。長すぎないかをページを確保する前に見る。
    if patch::trampoline_bytes(&site, 0).is_none() {
        return Err(DetourRefusal::TrampolineTooLong);
    }
    Ok(DetourPlan {
        addr: def.addr,
        expected: def.expected,
        entry,
        patch,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetourReport {
    pub outcome: DetourOutcome,
    pub plan: Option<DetourPlan>,
    pub trampoline: Option<u32>,
    pub tries: Tries,
    /// 書いた後に読み返した命令の全長。書いたときだけ。
    pub readback: Option<CodeBytes>,
}

impl DetourReport {
    pub fn written(&self) -> bool {
        matches!(self.outcome, DetourOutcome::Written(_))
    }
}

/// inline detourを1地点に設置する。exeの同定・image base・表・全地点の照合は呼び手が先に済ませる。
pub fn install_detour(
    env: &mut dyn DetourEnv,
    def: &SiteDef,
    forbidden: &[patch::AddrRange],
) -> DetourReport {
    let mut report = DetourReport {
        outcome: DetourOutcome::Refused(DetourRefusal::Unreadable),
        plan: None,
        trampoline: None,
        tries: Tries::default(),
        readback: None,
    };
    let plan = match plan_detour(def, env.detour_entry_address(), forbidden) {
        Ok(p) => p,
        Err(e) => {
            report.outcome = DetourOutcome::Refused(e);
            return report;
        }
    };
    report.plan = Some(plan);
    let mut now = [0u8; higanr_core::patch::MAX_PATCH_LEN];
    let n = plan.expected.len();
    if !env.read_code(plan.addr, &mut now[..n]) {
        report.outcome = DetourOutcome::Refused(DetourRefusal::Unreadable);
        return report;
    }
    if &now[..n] != plan.expected {
        report.outcome = DetourOutcome::Refused(DetourRefusal::Mismatch(
            CodeBytes::new(&now[..n]).unwrap_or(CodeBytes::from([0u8; 5])),
        ));
        return report;
    }
    // 確保はスレッドを止める前にする。戻りの`E9`はアドレスが決まってから作る。
    let tramp_len = n + 5;
    let tramp_at = match env.alloc_trampoline(tramp_len) {
        Ok(a) => a,
        Err(code) => {
            report.outcome =
                DetourOutcome::Refused(DetourRefusal::Trampoline(TrampError::Alloc(code)));
            return report;
        }
    };
    report.trampoline = Some(tramp_at);
    let Some(tbytes) = plan.trampoline(tramp_at) else {
        env.free_trampoline(tramp_at);
        report.outcome = DetourOutcome::Refused(DetourRefusal::TrampolineTooLong);
        return report;
    };
    if let Err(code) = env.write_and_seal_trampoline(tramp_at, &tbytes.bytes[..tbytes.len]) {
        env.free_trampoline(tramp_at);
        report.outcome =
            DetourOutcome::Refused(DetourRefusal::Trampoline(TrampError::Commit(code)));
        return report;
    }
    env.set_trampoline(tramp_at);

    let tried = run_attempts(env, &plan.rewrite(), &mut report.tries);
    match tried {
        Tried::Written(done) => {
            report.outcome = DetourOutcome::Written(done);
            let mut back = [0u8; higanr_core::patch::MAX_PATCH_LEN];
            if env.read_code(plan.addr, &mut back[..n]) {
                report.readback = CodeBytes::new(&back[..n]);
            }
        }
        Tried::Aborted(a) => {
            report.outcome = DetourOutcome::Aborted(a);
            // `E9`を書いていないのでトランポリンへ飛ぶ命令はない。解放してよい。
            env.free_trampoline(tramp_at);
        }
        Tried::GaveUp { last_eip } => {
            report.outcome = DetourOutcome::GaveUp { last_eip };
            env.free_trampoline(tramp_at);
        }
    }
    report
}

fn refusal_text(e: &DetourRefusal, expected: &[u8]) -> String {
    match e {
        DetourRefusal::NotDetourRow => "表の行が inline detour ではない".to_string(),
        DetourRefusal::Site(s) => format!("署名の照合に失敗した（{s:?}）"),
        DetourRefusal::PatchShape => {
            "全長が 5〜16 バイトでないので E9 rel32 を置けない".to_string()
        }
        DetourRefusal::TrampolineTooLong => "トランポリンが長すぎる".to_string(),
        DetourRefusal::Unreadable => "いまのバイト列が読めない".to_string(),
        DetourRefusal::Mismatch(now) => format!(
            "いまのバイト列 {} が期待 {} と違う",
            hex_bytes(now.as_slice()),
            hex_bytes(expected)
        ),
        DetourRefusal::Trampoline(TrampError::Alloc(code)) => {
            format!("トランポリンのページを確保できない（GetLastError = {code}）")
        }
        DetourRefusal::Trampoline(TrampError::Commit(code)) => {
            format!("トランポリンに書けない・実行できる保護にできない（GetLastError = {code}）")
        }
    }
}

/// 設置の結果をログに書く。問題なく書けたときは詳細のログだけに書く（`hook::write_report`と同じ）。
pub fn write_report(out: &mut dyn Write, def: &SiteDef, r: &DetourReport) {
    if report_is_clean(r) {
        write_report_all(&mut crate::log_mode::detail_out(out), def, r);
    } else {
        write_report_all(out, def, r);
    }
}

fn read_back(r: &DetourReport, p: &DetourPlan) -> ReadBack {
    ReadBack::new(r.readback, p.addr, p.entry, patch::jmp_target)
}

fn report_is_clean(r: &DetourReport) -> bool {
    match (&r.outcome, &r.plan) {
        (DetourOutcome::Written(done), Some(p)) => wrote_cleanly(done, &r.tries, &read_back(r, p)),
        _ => false,
    }
}

fn write_report_all(out: &mut dyn Write, def: &SiteDef, r: &DetourReport) {
    let site = site_text(def);
    let _ = match (&r.plan, r.trampoline) {
        (Some(p), Some(t)) => writeln!(
            out,
            "inline detour: {site}に E9 で入口 0x{:08X} へ向けました。トランポリン 0x{t:08X}（盗んだ {} バイト ＋ 戻り）",
            p.entry,
            p.expected.len()
        ),
        _ => writeln!(out, "inline detour: {site}"),
    };
    let head = match &r.outcome {
        DetourOutcome::Refused(e) => format!(
            "書きません（止める前に断った: {}）",
            refusal_text(e, def.expected)
        ),
        DetourOutcome::Aborted(a) => abort_text(a, def.expected),
        DetourOutcome::GaveUp { last_eip } => gave_up_text(*last_eip, &r.tries),
        DetourOutcome::Written(done) => written_text(
            done,
            &format!(
                "E9 rel32 ＋ {} バイトの NOP",
                r.plan.map_or(0, |p| p.patch.len - 5)
            ),
        ),
    };
    let _ = writeln!(out, "inline detour: {head}");
    let _ = writeln!(out, "{}", tries_line("inline detour の設置", &r.tries));
    if let (DetourOutcome::Written(_), Some(p)) = (&r.outcome, &r.plan) {
        let _ = writeln!(out, "{}", read_back(r, p).text("E9", "E9 の飛び先"));
    }
}

#[cfg(test)]
mod tests {
    //! 偽の`DetourEnv`で手順を見る。実物の入口・トランポリンは`real_*`の検査で、検査のプロセス自身に当てる。
    use super::*;
    use crate::hook::tests::{ENTRY, FakeHook, ORIGINAL, SITE_ADDR};

    /// 合成のinline detourの行（`A1 abs32` = `mov eax,[abs]`。相対命令を含まない5バイト）。
    fn detour_def() -> SiteDef {
        SiteDef {
            name: "synthetic_detour",
            addr: SITE_ADDR,
            expected: &[0xA1, 0x08, 0x31, 0x4B, 0x00],
            kind: Use::Detour { instr_lens: &[5] },
            source: "合成",
        }
    }

    /// `FakeHook`にdetourの入口とトランポリンの模型を足す。
    fn fake_for_detour() -> FakeHook {
        let mut f = FakeHook::new(3);
        let def = detour_def();
        f.mem = [0x90; 16];
        f.mem[..5].copy_from_slice(def.expected);
        f
    }

    impl DetourEnv for FakeHook {
        fn alloc_trampoline(&mut self, _len: usize) -> Result<u32, u32> {
            if self.stopped_now != 0 {
                self.tramp_while_stopped += 1;
            }
            if let Some(code) = self.tramp_alloc_fail {
                return Err(code);
            }
            self.tramp_allocs += 1;
            Ok(self.tramp_addr)
        }
        fn write_and_seal_trampoline(&mut self, addr: u32, bytes: &[u8]) -> Result<(), u32> {
            if self.stopped_now != 0 {
                self.tramp_while_stopped += 1;
            }
            if let Some(code) = self.tramp_commit_fail {
                return Err(code);
            }
            self.tramp_committed = Some((addr, bytes.to_vec()));
            Ok(())
        }
        fn free_trampoline(&mut self, addr: u32) {
            if self.stopped_now != 0 {
                self.tramp_while_stopped += 1;
            }
            self.tramp_released.push(addr);
            if self.tramp_committed.as_ref().map(|(a, _)| *a) == Some(addr) {
                self.tramp_committed = None;
            }
        }
        fn set_trampoline(&mut self, addr: u32) {
            self.tramp_set.push(addr);
        }
        fn detour_entry_address(&self) -> u32 {
            self.detour_entry
        }
    }

    // ---- 計画 ----

    #[test]
    fn plan_encodes_jmp_and_trampoline() {
        let def = detour_def();
        let p = plan_detour(&def, ENTRY, &[]).expect("計画できる");
        // E9 rel32: ENTRY - (SITE_ADDR + 5) = 0x10002000 - 0x00601005 = 0x0FA00FFB。
        assert_eq!(&p.patch.bytes[..5], &[0xE9, 0xFB, 0x0F, 0xA0, 0x0F]);
        assert_eq!(p.patch.len, 5);
        let rw = p.rewrite();
        assert_eq!(rw.expected.len(), 5);
        assert_eq!(rw.write_at, SITE_ADDR);
        assert_eq!(rw.write.len(), 5);
        assert!(!rw.write.is_empty());
        // トランポリン（アドレス0x00800000）: 盗んだ5バイト ＋ 戻りE9（0x00800005 → SITE_ADDR+5 = 0x00601005）。
        let t = p.trampoline(0x0080_0000).expect("トランポリン");
        assert_eq!(&t.bytes[..5], def.expected);
        // rel = 0x00601005 - (0x00800005 + 5) = -0x1FF005 = 0xFFE00FFB。
        assert_eq!(&t.bytes[5..10], &[0xE9, 0xFB, 0x0F, 0xE0, 0xFF]);
        assert_eq!(t.len, 10);
    }

    #[test]
    fn plan_rejects_bad_rows() {
        let call = SiteDef {
            name: "c",
            addr: SITE_ADDR,
            expected: &[0xE8, 0, 0, 0, 0],
            kind: Use::CallRel32 {
                original_target: ORIGINAL,
            },
            source: "合成",
        };
        assert_eq!(
            plan_detour(&call, ENTRY, &[]),
            Err(DetourRefusal::NotDetourRow)
        );
        let rel = SiteDef {
            expected: &[0xE9, 0, 0, 0, 0],
            kind: Use::Detour { instr_lens: &[5] },
            ..call
        };
        assert!(matches!(
            plan_detour(&rel, ENTRY, &[]),
            Err(DetourRefusal::Site(_))
        ));
        let forbidden = [patch::AddrRange {
            start: SITE_ADDR,
            end: SITE_ADDR + 4,
        }];
        assert!(matches!(
            plan_detour(&detour_def(), ENTRY, &forbidden),
            Err(DetourRefusal::Site(_))
        ));
    }

    // ---- 手順（偽物） ----

    /// どの経路でも守ること: 止めた数と再開した数が同じ。開いたハンドルを全部閉じた。
    /// 止めている間にヒープ・確保をしていない。トランポリンのアドレスをJMPより前に設定した。
    fn assert_detour_balanced(f: &FakeHook, r: &DetourReport) {
        assert_eq!(f.suspends, f.resumes, "止めた数と再開した数");
        assert!(f.all_resumed(), "止めたままのスレッドがある");
        assert_eq!(f.opened_handles, f.closes, "開いたハンドルと閉じた数");
        assert_eq!(f.alloc_violations, 0, "止めている間にヒープを使った");
        assert_eq!(
            f.tramp_while_stopped, 0,
            "止めている間にトランポリンを確保・書き・返した"
        );
        assert_eq!(r.tries.suspended_total, f.suspends);
    }

    #[test]
    fn detour_writes_jmp_and_prepares_trampoline() {
        let def = detour_def();
        let mut f = fake_for_detour();
        let r = install_detour(&mut f, &def, &[]);
        assert!(r.written(), "{r:?}");
        assert_eq!(
            r.outcome,
            DetourOutcome::Written(WriteDone {
                protect_restored: true,
                flushed: true,
            })
        );
        assert_eq!(f.mem[0], 0xE9, "オペコードが E9 でない");
        assert_eq!(
            patch::jmp_target(SITE_ADDR, &f.mem[..5].try_into().unwrap()),
            Some(f.detour_entry)
        );
        assert_eq!(f.tramp_allocs, 1);
        assert_eq!(f.tramp_set, vec![f.tramp_addr]);
        assert_eq!(r.trampoline, Some(f.tramp_addr));
        assert_eq!(
            f.writes_before_setup, 0,
            "トランポリンのアドレスを置く前に JMP を書いた"
        );
        let (addr, bytes) = f
            .tramp_committed
            .clone()
            .expect("トランポリンを書いていない");
        assert_eq!(addr, f.tramp_addr);
        assert_eq!(&bytes[..5], def.expected, "盗んだ命令をコピーしていない");
        assert!(f.tramp_released.is_empty(), "書いたのに返した");
        let back = r.readback.and_then(|b| b.head5()).unwrap();
        assert_eq!(patch::jmp_target(SITE_ADDR, &back), Some(f.detour_entry));
        assert_detour_balanced(&f, &r);
    }

    #[test]
    fn detour_report_keeps_what_failed_after_the_write_even_in_brief_mode() {
        let def = detour_def();
        let cases = [
            (true, true, None),
            (false, true, Some("保護の戻し = できなかった")),
            (true, false, Some("命令キャッシュ = 流せなかった")),
        ];
        for (protect_restored, flushed, want) in cases {
            let mut f = fake_for_detour();
            f.write_done = WriteDone {
                protect_restored,
                flushed,
            };
            let r = install_detour(&mut f, &def, &[]);
            assert!(r.written(), "{r:?}");
            let mut out = Vec::new();
            crate::log_mode::with_detail(false, || write_report(&mut out, &def, &r));
            let text = String::from_utf8(out).unwrap();
            match want {
                Some(w) => assert!(text.contains(w), "{w} が無い: {text:?}"),
                None => assert!(text.is_empty(), "問題の無い報告は詳細だけ: {text}"),
            }
        }
    }

    #[test]
    fn detour_alloc_fail_writes_nothing() {
        let def = detour_def();
        let mut f = fake_for_detour();
        f.tramp_alloc_fail = Some(8);
        let r = install_detour(&mut f, &def, &[]);
        assert_eq!(
            r.outcome,
            DetourOutcome::Refused(DetourRefusal::Trampoline(TrampError::Alloc(8)))
        );
        assert_eq!(f.writes, 0, "確保できないのに書いた");
        assert!(f.tramp_set.is_empty(), "確保できないのにアドレスを置いた");
        assert_eq!(f.opens, 0, "確保できないのにスレッドを止めた");
        assert_eq!(f.mem[0], 0xA1, "書き換えた");
    }

    #[test]
    fn detour_commit_fail_frees_and_writes_nothing() {
        let def = detour_def();
        let mut f = fake_for_detour();
        f.tramp_commit_fail = Some(9);
        let r = install_detour(&mut f, &def, &[]);
        assert_eq!(
            r.outcome,
            DetourOutcome::Refused(DetourRefusal::Trampoline(TrampError::Commit(9)))
        );
        assert_eq!(f.writes, 0);
        assert_eq!(
            f.tramp_released,
            vec![f.tramp_addr],
            "書けないのに頁を返さない"
        );
        assert!(f.tramp_set.is_empty());
        assert_eq!(f.opens, 0);
    }

    #[test]
    fn detour_mismatch_before_stopping_touches_nothing() {
        let def = detour_def();
        let mut f = fake_for_detour();
        f.mem[2] ^= 0xFF;
        let r = install_detour(&mut f, &def, &[]);
        assert!(matches!(
            r.outcome,
            DetourOutcome::Refused(DetourRefusal::Mismatch(_))
        ));
        assert_eq!(f.tramp_allocs, 0);
        assert_eq!(f.writes, 0);
        assert_eq!(f.opens, 0);
    }

    #[test]
    fn detour_retries_while_eip_in_range_then_writes() {
        let def = detour_def();
        let mut f = fake_for_detour();
        f.eip = Box::new(|attempt, i| {
            if i == 1 && attempt <= 3 {
                Some(SITE_ADDR + 4) // 全長5の中（決め打ち4でなくaddr+4）
            } else {
                Some(0x0070_0000)
            }
        });
        let r = install_detour(&mut f, &def, &[]);
        assert!(r.written());
        assert_eq!(r.tries.attempts, 4);
        assert_eq!(r.tries.in_range, 3);
        assert_eq!(f.writes, 1);
        assert_detour_balanced(&f, &r);
    }

    #[test]
    fn detour_reread_mismatch_frees_and_writes_nothing() {
        let def = detour_def();
        let mut f = fake_for_detour();
        f.mutate_on_first_suspend = Some([0xB8, 0, 0, 0, 0]); // mov eax,imm32
        let r = install_detour(&mut f, &def, &[]);
        assert!(matches!(
            r.outcome,
            DetourOutcome::Aborted(crate::hook::Abort::RereadMismatch(_))
        ));
        assert_eq!(f.writes, 0);
        assert_eq!(
            f.tramp_released,
            vec![f.tramp_addr],
            "断ったのに頁を返さない"
        );
        assert_detour_balanced(&f, &r);
    }

    #[test]
    fn detour_gives_up_and_frees() {
        let def = detour_def();
        let mut f = fake_for_detour();
        f.eip = Box::new(|_, i| Some(if i == 0 { SITE_ADDR } else { 0x0070_0000 }));
        let r = install_detour(&mut f, &def, &[]);
        assert!(matches!(r.outcome, DetourOutcome::GaveUp { .. }));
        assert_eq!(f.writes, 0);
        assert_eq!(f.tramp_released, vec![f.tramp_addr]);
        assert_detour_balanced(&f, &r);
    }
    // 本物のWin32でdetourを付ける検査は`hook_win.rs`のtestsにある（`real_install_detour_redirects_through_draw_entry`）。
}
