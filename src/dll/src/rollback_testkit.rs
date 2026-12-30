//! 検査用の偽のゲーム（`FakeGame`）。本物の花映塚の代わりに`rollback_play::PlayMem`を実装する。
//! ゲームのメモリは「ワードのアドレス → 値」の表（`mem`）で持つ。コピーは範囲の中のワードだけを取っておく。
//! `rollback_play`と`netplay/rollback.rs`の検査が使う。
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use higanr_core::end_pick::model::EndMenu;
use higanr_core::end_pick::{Note, Show};
use higanr_core::render_reset::{self, Field as ResetField, Refused};

use crate::rollback_layout::{Layout, Region, RegionKind, Tables};
use crate::rollback_play::{Order, OutCounts, PlayMem, PlayState, SUP_FIELDS, ScanRun};
use crate::th09_addr::{
    ASCII_COUNT, EFFECT_ARRAY_COUNT, EFFECT_ARRAY_EXTRA, EFFECT_ARRAY_PTR, FPS_BASE_MS, FPS_DRAWS,
    FPS_SHOWN, RNG_ADDR, RNG_COUNT, ROLLBACK_BLOCKS, ROLLBACK_EFFECT_ARRAYS, SND_BGM_QUEUE,
    SND_SE_COUNTS, SND_SE_IDS, SND_SE_MAX_COUNT, SND_SE_PAN_SLOT_BYTES, SND_SE_PANS, SND_SE_SLOTS,
    SOUND_MANAGER, STAGE_BG_VM_COUNT, STAGE_BG_VMS, STAGE_BLOCKS, STAGE_TINT, STAGE_TINT_AFTER,
    STAGE_TINT_MODE, SUPERVISOR, UPDATE_REGISTRY, UPDATE_REGISTRY_BYTES, VM_BYTES, VM_CLOCK,
    VM_CUR_INSTR,
};
use crate::th09_addr::{
    END_MENU, INPUT_MANAGERS, MATCH_END_MENU, MENU_OBJ_FRAMES, MENU_OBJ_STATE, PAUSE,
};

/// マッチ終了時のメニューが閉じるときに書く次の場面の要求。順に再戦（10、`0x00435A24`）・キャラを変更（1、`0x00435A08`）・リプレイを保存して終了（6、`0x00435A40`）。
pub(crate) const END_MENU_REQS: [u32; 3] = [10, 1, 6];

/// 偽のDLLの領域。アドレスは検査の中だけの値で中身も`mem`に入る。
pub(crate) const ARENA_BASE: u32 = 0x2000_0000;
pub(crate) const ARENA_BYTES: u32 = 1 << 20;
/// 偽のゲームの状態のアドレス。1 tickごとに前の値と入力から計算し直す。
pub(crate) const STATE: u32 = 0x004A_8000;
/// リストの並びの計算に入るが、コピーの範囲の外にあるワード（Supervisorの中）。コピーの外のノードのつなぎの代わりに使う。
pub(crate) const LIST_OUTSIDE: u32 = SUPERVISOR + 0x10;

pub(crate) struct FakeGame {
    pub(crate) mem: BTreeMap<u32, u32>,
    pub(crate) snap: Option<(BTreeMap<u32, u32>, u32)>,
    pub(crate) arena_top: u32,
    pub(crate) redirect: bool,
    pub(crate) redirect_on_calls: u32,
    pub(crate) watch: bool,
    pub(crate) watch_on_calls: u32,
    pub(crate) copy_outs: u32,
    pub(crate) copy_ins: u32,
    /// 走査を呼んだ順の (指示, 進め直しの回かどうか)。
    pub(crate) scans: Vec<(Order, bool)>,
    pub(crate) writes: Vec<(u32, u32)>,
    pub(crate) counts: OutCounts,
    pub(crate) born: u32,
    pub(crate) now: u64,
    pub(crate) ret: i32,
    pub(crate) consume: bool,
    /// p2がこの値のtickで次の場面の要求を立てる。
    pub(crate) scene_on_p2: Option<u16>,
    /// 更新の数（`RNG_COUNT`。進め直しで戻る）がこの数の倍数になるtickで次の場面の要求を立てる。対戦の両側で同じtickになる。
    pub(crate) scene_every_ticks: Option<u32>,
    /// p2がこの値のtickでリストの並びを変える。
    pub(crate) list_on_p2: Option<u16>,
    /// p2がこの値のtickで監視の間なら領域の外のブロックを確保する。
    pub(crate) alloc_on_p2: Option<u16>,
    pub(crate) se_in_resim: u32,
    /// リストの並びを本物と同じくレジストリからたどって読むかどうか。falseなら簡単な計算にする。
    pub(crate) real_lists: bool,
    /// 解放をCRTへ渡さなかったブロック。
    pub(crate) held: Vec<u32>,
    pub(crate) hold_frees: bool,
    pub(crate) node_writes: u32,
    /// ノードの書き戻しを断るかどうか。
    pub(crate) refuse_node_writes: bool,
    /// 走査を呼んだ時点の`hold_frees`の記録。
    pub(crate) hold_in_scans: Vec<bool>,
    pub(crate) pending_sets: u32,
    /// コピーのときに記録したScreenEffectの本体と、監視の外で解放がCRTへ渡った本体のアドレス。
    pub(crate) stray_bodies: Vec<u32>,
    pub(crate) freed_bodies: Vec<u32>,
    pub(crate) body_writes: u32,
    pub(crate) refuse_body_writes: bool,
    pub(crate) body_reads: u32,
    /// p2がこの値のtickでスペルカードの始まりの背景の色のパターンを立てる（1P側にパターン1、2P側にパターン2。長さは`TINT_TICKS`）。`None`なら色のフィールドに触らない。
    /// 本物の動きは`th09_addr::STAGE_TINT`にある。更新はパターンが0でない間だけ色を書き、残りが尽きたらパターンを0にする。描画は色を描画の後の値に戻す。
    pub(crate) tint_on_p2: Option<u16>,
    pub(crate) reset_calls: u32,
    /// fpsの計測（本物は`0x4316B0`）をまねるかどうか。falseならfpsのフィールドに触らない。
    /// 描画のたびに描画の回数を1足し、基準の時刻から500 ms以上経ったらfpsを計算して丸めた値を`FPS_SHOWN`に書く。
    /// 時刻は描画の回数 × 50 / 3 ms（60 fps）。
    pub(crate) fps_model: bool,
    pub(crate) draws: u32,
    /// 毎tickにid`s & 0x3F`のSEを追加するかどうか（既定はtrue）。SEの検査ではfalseにして、決まったSEだけを追加する。
    pub(crate) se_noise: bool,
    /// p2が前のtickから変わったtickに、`値 + (p2 & 0xF)`のidのSEを追加する。前のp2は`STATE + 8`に持つので書き戻しで戻る。
    /// 予測は相手の直前の入力の繰り返しなのでこのSEは予測では起きず、進め直しの確定の回で初めて起きる。
    pub(crate) se_p2_change: Option<u32>,
    /// 同じことをp1でする。前のp1は`STATE + 4`に持つ。
    pub(crate) se_p1_change: Option<u32>,
    /// p2が1つ目の値のtickで2つ目の値をidとするSEを追加する。
    pub(crate) se_p2_eq: Option<(u16, u32)>,
    /// `push_se`で追加した (id, パン)の列。
    pub(crate) se_pushed: Vec<(u32, i32)>,
    /// `push_se`を断るかどうか。関数の先頭のバイト列が合わない場合の代わり。
    pub(crate) se_refuse: bool,
    /// `play_and_draw`で鳴らしたSE: (何回目のdo_frameか, id, 回数)。
    pub(crate) se_log: Vec<(u32, u32, u32)>,
    pub(crate) se_draws: u32,
    /// `read_u32`が`None`を返すアドレス。進め直しの前の出力を記録できない場合を作る。
    pub(crate) deny_read: Option<u32>,
    /// 更新の数がこの値のtickの後にマッチ終了時のメニュー（`higanr_core::end_pick::model`）を出す。`None`なら触らない。
    /// メニューの状態・表示の印・`[2]`の前のワードは本物と同じアドレスに持つ。コピーの範囲の中なので書き戻しで戻る。
    /// メニューが閉じたら決定済みの項目の次の要求を立てる。
    pub(crate) end_open_at: Option<u32>,
    /// 入力を渡した走査ごとの (更新の数, p1, p2, `[2]`のワード)。進め直すと同じtickの行がまた増えるので確定した行は同じtickの最後の行。
    pub(crate) feeds: Vec<(u32, u16, u16, u16)>,
    /// メニューが閉じた走査の (更新の数, 決定済みの項目)。予測の走査も含む。
    pub(crate) end_closes: Vec<(u32, u8)>,
    /// 本ログへの通知。
    pub(crate) end_notes: Vec<(u16, Note, u32)>,
    /// 画面へ渡した表示。
    pub(crate) end_shows: Vec<Show>,
}

/// 背景のVMの配列のアドレス（サイドごと）。検査の中だけの値。
pub(crate) const BG_ARRAY: [u32; 2] = [0x0E00_0000, 0x0E10_0000];

/// 背景の色のパターンが続くtick数（本物は`0x404161 mov $0x1e`）。
pub(crate) const TINT_TICKS: u32 = 0x1E;

impl FakeGame {
    pub(crate) fn new() -> Self {
        let mut mem = BTreeMap::new();
        for (i, b) in ROLLBACK_BLOCKS.iter().enumerate() {
            mem.insert(b.ptr_at, 0x1000_0000 + i as u32 * 0x0040_0000);
        }
        for (i, e) in ROLLBACK_EFFECT_ARRAYS.iter().enumerate() {
            let sys = mem[&e.sys_ptr_at];
            mem.insert(sys + EFFECT_ARRAY_PTR, 0x0C00_0000 + i as u32 * 0x0010_0000);
            mem.insert(sys + EFFECT_ARRAY_COUNT, e.count);
            mem.insert(sys + EFFECT_ARRAY_EXTRA, e.extra);
        }
        mem.insert(SUP_FIELDS[0], 2);
        mem.insert(SUP_FIELDS[1], 2);
        for i in 0..12 {
            mem.insert(SOUND_MANAGER + SND_SE_IDS + i * 4, u32::MAX);
            mem.insert(SOUND_MANAGER + SND_SE_COUNTS + i * 4, 0);
        }
        mem.insert(SOUND_MANAGER + SND_BGM_QUEUE, 0);
        mem.insert(ASCII_COUNT, 0);
        mem.insert(STATE, 1);
        mem.insert(RNG_ADDR, 0x1234);
        mem.insert(RNG_COUNT, 0);
        for off in (0..UPDATE_REGISTRY_BYTES).step_by(4) {
            mem.insert(UPDATE_REGISTRY + off, 0xA000 + off);
        }
        mem.insert(LIST_OUTSIDE, 7);
        FakeGame {
            mem,
            snap: None,
            arena_top: 0,
            redirect: false,
            redirect_on_calls: 0,
            watch: false,
            watch_on_calls: 0,
            copy_outs: 0,
            copy_ins: 0,
            scans: Vec::new(),
            writes: Vec::new(),
            counts: OutCounts::default(),
            born: 0,
            now: 0,
            ret: 30,
            consume: true,
            scene_on_p2: None,
            scene_every_ticks: None,
            list_on_p2: None,
            alloc_on_p2: None,
            se_in_resim: 0,
            real_lists: false,
            held: Vec::new(),
            hold_frees: false,
            node_writes: 0,
            refuse_node_writes: false,
            hold_in_scans: Vec::new(),
            pending_sets: 0,
            stray_bodies: Vec::new(),
            freed_bodies: Vec::new(),
            body_writes: 0,
            refuse_body_writes: false,
            body_reads: 0,
            tint_on_p2: None,
            reset_calls: 0,
            fps_model: false,
            draws: 0,
            se_noise: true,
            se_p2_change: None,
            se_p1_change: None,
            se_p2_eq: None,
            se_pushed: Vec::new(),
            se_refuse: false,
            se_log: Vec::new(),
            se_draws: 0,
            deny_read: None,
            end_open_at: None,
            feeds: Vec::new(),
            end_closes: Vec::new(),
            end_notes: Vec::new(),
            end_shows: Vec::new(),
        }
    }

    /// マッチ終了時のメニューの模型を1フレーム進める。`tick`はこの走査の前の更新の数。
    fn end_menu_tick(&mut self, tick: u32, w2: u16) {
        let im2 = INPUT_MANAGERS[2];
        let pressed = w2 & !(self.get(im2) as u16);
        self.mem.insert(im2, u32::from(w2));
        let mut m = EndMenu {
            shown: (self.get(PAUSE) >> ((MATCH_END_MENU - PAUSE) * 8)) & 0xFF != 0,
            state: self.get(END_MENU + MENU_OBJ_STATE),
            frames: self.get(END_MENU + MENU_OBJ_FRAMES),
        };
        if let Some(item) = m.frame(pressed) {
            self.end_closes.push((tick, item));
            self.mem
                .insert(SUP_FIELDS[1], END_MENU_REQS[usize::from(item)]);
        }
        if self.end_open_at == Some(tick) {
            m = EndMenu::open(m.frames);
        }
        let flag = u32::from(m.shown) << ((MATCH_END_MENU - PAUSE) * 8);
        self.mem.insert(PAUSE, flag);
        self.mem.insert(END_MENU + MENU_OBJ_STATE, m.state);
        self.mem.insert(END_MENU + MENU_OBJ_FRAMES, m.frames);
    }

    /// 同じtickの行のうち最後の行（確定した入力）だけを並べる。
    pub(crate) fn final_feeds(&self) -> Vec<(u32, u16, u16, u16)> {
        let mut last: BTreeMap<u32, (u16, u16, u16)> = BTreeMap::new();
        for &(t, p1, p2, w2) in &self.feeds {
            last.insert(t, (p1, p2, w2));
        }
        last.into_iter()
            .map(|(t, (p1, p2, w2))| (t, p1, p2, w2))
            .collect()
    }

    /// SEを1つ追加する。本物の`0x43E2F0`と同じ動きにする:
    /// - 同じidの枠があれば回数を1増やしてパンを足す。回数が0x80以上なら足さない
    /// - なければ最初の空き枠に入れる。12枠が埋まっていれば捨てる
    pub(crate) fn se_queue_push(&mut self, id: u32, pan: i32) {
        for slot in 0..SND_SE_SLOTS {
            let id_at = SOUND_MANAGER + SND_SE_IDS + slot * 4;
            let count_at = SOUND_MANAGER + SND_SE_COUNTS + slot * 4;
            let cur = self.get(id_at);
            if (cur as i32) < 0 {
                self.mem.insert(id_at, id);
                self.mem.insert(
                    SOUND_MANAGER + SND_SE_PANS + slot * SND_SE_PAN_SLOT_BYTES,
                    pan as u32,
                );
                self.mem.insert(count_at, 1);
                return;
            }
            if cur == id {
                let c = self.get(count_at);
                if c < SND_SE_MAX_COUNT {
                    self.mem.insert(
                        SOUND_MANAGER + SND_SE_PANS + slot * SND_SE_PAN_SLOT_BYTES + c * 4,
                        pan as u32,
                    );
                    self.mem.insert(count_at, c + 1);
                }
                return;
            }
        }
    }

    fn se_events(&mut self, p1: u16, p2: u16) {
        if let Some(base) = self.se_p2_change {
            let prev = self.get(STATE + 8);
            if u32::from(p2) != prev {
                self.se_queue_push(base + u32::from(p2 & 0xF), 0);
            }
            self.mem.insert(STATE + 8, u32::from(p2));
        }
        if let Some(base) = self.se_p1_change {
            let prev = self.get(STATE + 4);
            if u32::from(p1) != prev {
                self.se_queue_push(base + u32::from(p1 & 0xF), 0);
            }
            self.mem.insert(STATE + 4, u32::from(p1));
        }
        if let Some((word, id)) = self.se_p2_eq
            && p2 == word
        {
            self.se_queue_push(id, 0);
        }
    }

    pub(crate) fn se_queue(&self) -> Vec<(u32, u32)> {
        (0..SND_SE_SLOTS)
            .map(|s| {
                (
                    self.get(SOUND_MANAGER + SND_SE_IDS + s * 4),
                    self.get(SOUND_MANAGER + SND_SE_COUNTS + s * 4),
                )
            })
            .take_while(|(id, _)| (*id as i32) >= 0)
            .collect()
    }

    pub(crate) fn played_ids(&self) -> Vec<u32> {
        self.se_log.iter().map(|&(_, id, _)| id).collect()
    }

    /// 両サイドに背景のVMの配列（`n`本）を用意する。どのVMも動いている（今の命令が0でない）ことにする。本物では読み込みのときに用意される。
    pub(crate) fn set_bg(&mut self, n: u32) {
        for (side, &arr) in BG_ARRAY.iter().enumerate() {
            let s = self.stage(side);
            self.mem.insert(s + STAGE_BG_VMS, arr);
            self.mem.insert(s + STAGE_BG_VM_COUNT, n);
            for i in 0..n {
                let vm = arr + i * VM_BYTES;
                self.mem.insert(vm + VM_CUR_INSTR, 0x0070_0000 + i);
                self.mem.insert(vm + VM_CLOCK, 0);
            }
        }
    }

    pub(crate) fn bg_clock(&self, side: usize, i: u32) -> u32 {
        self.get(BG_ARRAY[side] + i * VM_BYTES + VM_CLOCK)
    }

    /// 背景の更新（本物は`Stage::on_tick 0x402350` → `0x4011D0`）。動いているVMの時計を1進める（本物はrun_vmの末尾`0x4393A1`）。
    /// 本数はStageのフィールドから読むので書き戻した後は戻った本数で動く。
    fn bg_tick(&mut self) {
        for side in 0..2 {
            let s = self.stage(side);
            let (arr, n) = (self.get(s + STAGE_BG_VMS), self.get(s + STAGE_BG_VM_COUNT));
            if arr == 0 {
                continue;
            }
            for i in 0..n {
                let vm = arr + i * VM_BYTES;
                if self.get(vm + VM_CUR_INSTR) != 0 {
                    self.mem.insert(vm + VM_CLOCK, self.get(vm + VM_CLOCK) + 1);
                }
            }
        }
    }

    /// fpsの計測（本物は`0x4316B0`）。描画のたびに呼ぶ。
    fn fps_draw(&mut self) {
        self.draws += 1;
        let now = self.draws * 50 / 3;
        let count = self.get(FPS_DRAWS) + 1;
        self.mem.insert(FPS_DRAWS, count);
        let base = self.get(FPS_BASE_MS);
        if now.wrapping_sub(base) >= 500 {
            // 本物は`0x43171D cmp $0x1f4`で500 ms経ったかを見て、回数 ÷ 経った秒に0.5を足して切り捨てる（`0x4318B8` / `0x4318BE`）。
            let fps = (count * 1000 + (now - base) / 2) / (now - base);
            self.mem.insert(FPS_BASE_MS, now);
            self.mem.insert(FPS_DRAWS, 0);
            self.mem.insert(FPS_SHOWN, fps & 0xFFFF);
        }
    }

    pub(crate) fn get(&self, a: u32) -> u32 {
        self.mem.get(&a).copied().unwrap_or(0)
    }

    pub(crate) fn stage(&self, side: usize) -> u32 {
        let ptr_at = ROLLBACK_BLOCKS
            .iter()
            .find(|b| b.name == STAGE_BLOCKS[side])
            .map(|b| b.ptr_at)
            .expect("Stage の塊が表にある");
        self.get(ptr_at)
    }

    /// do_frameの走査の後の部分。溜まったSEを鳴らして空にし、描画で文字の数を0にする。
    /// 背景の色を使う検査では描画（本物は`0x403680`）と同じく色を描画の後の値に戻す。
    pub(crate) fn play_and_draw(&mut self) {
        self.se_draws += 1;
        let n = self.se_draws;
        let queued = self.se_queue();
        self.se_log
            .extend(queued.into_iter().map(|(id, c)| (n, id, c)));
        for i in 0..12 {
            self.mem
                .insert(SOUND_MANAGER + SND_SE_IDS + i * 4, u32::MAX);
            self.mem.insert(SOUND_MANAGER + SND_SE_COUNTS + i * 4, 0);
        }
        self.mem.insert(ASCII_COUNT, 0);
        if self.fps_model {
            self.fps_draw();
        }
        if self.tint_on_p2.is_some() {
            for side in 0..2 {
                let s = self.stage(side);
                self.mem
                    .insert(s + STAGE_TINT, u32::from_le_bytes(STAGE_TINT_AFTER));
            }
        }
    }

    /// 背景の色の更新（本物は`Stage::on_tick 0x402350`の一部）。
    /// `p2`が`tint_on_p2`ならパターンを立てる（本物はスペルカードの始まり`0x403E50`）。
    /// 本物でも更新の中で立つのでここではそのtickの色の更新より前に立てる。本物の順は読んでいない。
    fn tint_tick(&mut self, p2: u16) {
        let Some(trigger) = self.tint_on_p2 else {
            return;
        };
        for side in 0..2 {
            let s = self.stage(side);
            if p2 == trigger {
                self.mem.insert(s + STAGE_TINT_MODE, side as u32 + 1);
                self.mem.insert(s + STAGE_TINT_MODE + 4, TINT_TICKS);
            }
            let mode = self.get(s + STAGE_TINT_MODE);
            if mode == 0 {
                continue;
            }
            let left = self.get(s + STAGE_TINT_MODE + 4).saturating_sub(1);
            self.mem.insert(s + STAGE_TINT_MODE + 4, left);
            if left == 0 {
                self.mem.insert(s + STAGE_TINT_MODE, 0);
                continue;
            }
            let tint = if mode == 1 { 0x80F0_0000 } else { 0x8030_3040 };
            self.mem.insert(s + STAGE_TINT, tint);
        }
    }

    pub(crate) fn outputs(&self) -> Vec<u32> {
        let mut v = Vec::new();
        for i in 0..12 {
            v.push(self.get(SOUND_MANAGER + SND_SE_IDS + i * 4));
            v.push(self.get(SOUND_MANAGER + SND_SE_COUNTS + i * 4));
        }
        v.push(self.get(SOUND_MANAGER + SND_BGM_QUEUE));
        v.push(self.get(ASCII_COUNT));
        v
    }

    pub(crate) fn registry(&self) -> Vec<u32> {
        (0..UPDATE_REGISTRY_BYTES)
            .step_by(4)
            .map(|off| self.get(UPDATE_REGISTRY + off))
            .collect()
    }

    pub(crate) fn in_regions(l: &Layout, a: u32) -> bool {
        l.regions().iter().any(|r| {
            r.kind != RegionKind::ArenaState
                && (r.addr..r.addr.saturating_add(r.len.min(r.cap))).contains(&a)
        })
    }
}

impl PlayMem for FakeGame {
    fn read_u32(&mut self, addr: u32) -> Option<u32> {
        (self.deny_read != Some(addr)).then(|| self.get(addr))
    }
    fn write_u32(&mut self, addr: u32, v: u32) -> bool {
        self.writes.push((addr, v));
        self.mem.insert(addr, v);
        true
    }
    fn check_rw(&mut self, _addr: u32, _len: u32) -> bool {
        true
    }
    fn arena_top(&mut self) -> u32 {
        self.arena_top
    }
    fn copy_out(&mut self, l: &Layout) {
        self.copy_outs += 1;
        let s: BTreeMap<u32, u32> = self
            .mem
            .iter()
            .filter(|(a, _)| Self::in_regions(l, **a))
            .map(|(a, v)| (*a, *v))
            .collect();
        self.snap = Some((s, self.arena_top));
    }
    fn copy_in(&mut self, l: &Layout) {
        self.copy_ins += 1;
        let Some((s, top)) = self.snap.clone() else {
            return;
        };
        self.mem.retain(|a, _| !Self::in_regions(l, *a));
        self.mem.extend(s);
        self.arena_top = top;
    }
    /// コピー（ワードの表）の範囲`r`をバイト列に組み直し、本物と同じ`render_reset::apply`で置き換える。
    /// コピーへ戻すのは置き換えるフィールドのワードだけ（ワードのアドレスは4の倍数）。
    fn reset_in_snap(&mut self, r: &Region, fields: &[ResetField<'_>]) -> Result<u32, Refused> {
        self.reset_calls += 1;
        let len = r.len.min(r.cap);
        let Some((s, _)) = self.snap.as_mut() else {
            return Ok(0);
        };
        let mut block = vec![0u8; len as usize];
        for (&a, &v) in s.range(r.addr..r.addr.saturating_add(len)) {
            for (k, b) in v.to_le_bytes().into_iter().enumerate() {
                if let Some(x) = block.get_mut((a - r.addr) as usize + k) {
                    *x = b;
                }
            }
        }
        let n = render_reset::apply(&mut block, fields)?;
        for f in fields {
            let end = f.off + f.after.len() as u32;
            let mut w = f.off & !3;
            while w < end {
                let mut v = [0u8; 4];
                for (k, x) in v.iter_mut().enumerate() {
                    *x = block.get(w as usize + k).copied().unwrap_or(0);
                }
                s.insert(r.addr + w, u32::from_le_bytes(v));
                w += 4;
            }
        }
        Ok(n)
    }
    fn list_signature(&mut self) -> u64 {
        if self.real_lists {
            let m = &self.mem;
            return crate::rollback_play::list_signature_with(&mut |a| {
                Some(m.get(&a).copied().unwrap_or(0))
            });
        }
        let mut h = higanr_core::digest::FNV_BASIS;
        for w in self.registry().into_iter().chain([self.get(LIST_OUTSIDE)]) {
            h = (h ^ u64::from(w)).wrapping_mul(higanr_core::digest::FNV_PRIME);
        }
        h
    }
    fn run_scan(&mut self, order: Order, resim: bool) -> ScanRun {
        self.scans.push((order, resim));
        self.hold_in_scans.push(self.hold_frees);
        if let Order::Feed { p1, p2, w2 } = order {
            if self.end_open_at.is_some() {
                let tick = self.get(RNG_COUNT);
                self.feeds.push((tick, p1, p2, w2));
                self.end_menu_tick(tick, w2);
            }
            let s = self
                .get(STATE)
                .wrapping_mul(31)
                .wrapping_add(u32::from(p1) * 7 + u32::from(p2) + 1);
            self.mem.insert(STATE, s);
            self.mem.insert(RNG_ADDR, s & 0xFFFF);
            self.mem.insert(RNG_COUNT, self.get(RNG_COUNT) + 1);
            // SE・BGM・文字を追加する。本物も走査の中で追加する（SEは`0x43E2F0`、BGMは`0x43EE40`、文字は`0x4342A0`）。
            if self.se_noise {
                self.se_queue_push(s & 0x3F, 0);
            }
            self.se_events(p1, p2);
            self.mem.insert(
                SOUND_MANAGER + SND_BGM_QUEUE,
                self.get(SOUND_MANAGER + SND_BGM_QUEUE) + 1,
            );
            self.mem.insert(ASCII_COUNT, self.get(ASCII_COUNT) + 1);
            if resim {
                self.se_in_resim += 1;
            }
            if self.scene_on_p2 == Some(p2)
                || self
                    .scene_every_ticks
                    .is_some_and(|n| self.get(RNG_COUNT).is_multiple_of(n))
            {
                self.mem.insert(SUP_FIELDS[1], self.get(SUP_FIELDS[0]) + 1);
            }
            if self.list_on_p2 == Some(p2) {
                self.mem
                    .insert(UPDATE_REGISTRY + 0x14, self.get(UPDATE_REGISTRY + 0x14) + 1);
            }
            if self.alloc_on_p2 == Some(p2) && self.watch {
                self.counts.allocs += 1;
                self.born += 1;
            }
            self.tint_tick(p2);
            self.bg_tick();
            self.arena_top += 16;
        }
        ScanRun {
            ret: if order == Order::RenderOnly {
                1
            } else {
                self.ret
            },
            consumed: self.consume,
        }
    }
    fn now_us(&mut self) -> u64 {
        self.now += 10;
        self.now
    }
    fn set_redirect(&mut self, on: bool) {
        self.redirect = on;
        if on {
            self.redirect_on_calls += 1;
        }
    }
    fn set_watch(&mut self, on: bool) {
        self.watch = on;
        if on {
            self.watch_on_calls += 1;
        }
    }
    fn out_counts(&mut self) -> OutCounts {
        self.counts
    }
    fn born_len(&mut self) -> u32 {
        self.born
    }
    fn clear_born(&mut self) {
        self.born = 0;
        self.held.clear();
    }
    fn list_chain(&mut self, out: &mut crate::rollback_play::ListChain) -> u64 {
        if !self.real_lists {
            *out = crate::rollback_play::ListChain::EMPTY;
            return self.list_signature();
        }
        let m = &self.mem;
        crate::rollback_play::list_chain_with(&mut |a| Some(m.get(&a).copied().unwrap_or(0)), out)
    }
    fn set_pending(&mut self) {
        self.pending_sets += 1;
    }
    fn set_hold_frees(&mut self, on: bool) {
        self.hold_frees = on;
    }
    fn freed_held(&mut self, addr: u32) -> bool {
        self.held.contains(&addr)
    }
    fn write_node(&mut self, addr: u32, w: &[u32; crate::rollback_play::NODE_WORDS]) -> bool {
        if self.refuse_node_writes {
            return false;
        }
        for (i, v) in w.iter().enumerate() {
            self.mem.insert(addr + 4 * i as u32, *v);
        }
        self.node_writes += 1;
        true
    }
    fn set_stray_refs(&mut self, _frame: u32, _nodes: &[u32], _blocks: &[u32], bodies: &[u32]) {
        self.stray_bodies = bodies.to_vec();
        self.freed_bodies.clear();
    }
    fn read_body(&mut self, addr: u32) -> Option<[u32; crate::rollback_play::BODY_WORDS]> {
        self.body_reads += 1;
        let mut w = [0u32; crate::rollback_play::BODY_WORDS];
        for (i, v) in w.iter_mut().enumerate() {
            *v = self.get(addr + 4 * i as u32);
        }
        Some(w)
    }
    fn write_body(&mut self, addr: u32, w: &[u32; crate::rollback_play::BODY_WORDS]) -> bool {
        if self.refuse_body_writes {
            return false;
        }
        for (i, v) in w.iter().enumerate() {
            self.mem.insert(addr + 4 * i as u32, *v);
        }
        self.body_writes += 1;
        true
    }
    /// 記録していない本体は解放されていないと言い切れないのでtrue（本物と同じ）。
    fn body_freed(&mut self, addr: u32) -> bool {
        !self.stray_bodies.contains(&addr) || self.freed_bodies.contains(&addr)
    }
    fn end_show(&mut self, show: &Show) {
        self.end_shows.push(*show);
    }
    fn end_note(&mut self, seg: u16, note: Note, frame: u32) {
        self.end_notes.push((seg, note, frame));
    }
    /// `se_refuse`なら追加せずにfalseを返す。本物も関数の先頭のバイト列が合わなければ同じ。
    fn push_se(&mut self, id: u32, pan: i32) -> bool {
        if self.se_refuse {
            return false;
        }
        self.se_pushed.push((id, pan));
        self.se_queue_push(id, pan);
        true
    }
}

pub(crate) fn play_state() -> PlayState {
    PlayState::new(Tables::th09_play(), ARENA_BASE, ARENA_BYTES).expect("表を作れる")
}
