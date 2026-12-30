//! ゲームのメモリの読み書きと、ゲームの関数の呼び出し（`RealTickIo`）。

use core::sync::atomic::Ordering;

use windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use super::{ADDRS, FEED_FN, LOCAL_FN, POLL_FN, PORTRAIT_FNS, SET_STATE_FN};
use crate::feeds::IM_BYTES;
use crate::menu_watch::MemRead;
use crate::menu_watch_win::OwnProcess;
use crate::net_game::NetIo;
use crate::net_portrait::PortraitCall;
use crate::scripted::{GameAddrs, TickIo};
use crate::state_ops::StateMem;
use crate::th09_addr::RNG_ADDR;

#[cfg(test)]
use super::tests;

type FeedFn = unsafe extern "fastcall" fn(u32, u32);
type LocalFn = unsafe extern "C" fn() -> u32;
/// 素のpoll `0x0042B850`: ecx = サイド（0〜2）・スタックの引数なし・素の`ret`・戻り値ax（上位16ビットは不定）。
type PollFn = unsafe extern "fastcall" fn(u32) -> u32;
type SetStateFn = unsafe extern "thiscall" fn(u32, u32);
/// 立ち絵の3本（`0x00424EDD` / `0x00424FB0` / `0x00425233`）: thiscallで ecx = MainMenu・スタックの引数4つ・`ret 0x10`。
type PortraitFnPtr = unsafe extern "thiscall" fn(u32, u32, u32, u32, u32);

/// `TickIo`・`NetIo`・`StateMem`の本物。ゲームのメモリとゲームの関数を直に使う。ゲームのスレッドで`real_io`が作る。
pub(super) struct RealTickIo {
    feed: FeedFn,
    local: LocalFn,
    /// 素のpoll（`POLL_FN`。照合が合わなければ`None`。そのときローカル入力は`local`で読む）。
    pub(super) poll: Option<PollFn>,
    /// InputManager[0]〜[2]のアドレス（`GameAddrs::input_managers`）。pollが書く範囲をコピーして戻す先（サイドsのpollは[s]を書く）。
    ims: [u32; 3],
    set_state: u32,
    portrait: [u32; 3],
}

/// 素のpollをサイド`seat`で1回呼び、入力ワード（axの16ビット）を返す。
/// - サイド0: 1Pの設定どおりに読んだ入力。ネットワークの対戦の自分の入力に使う
/// - サイド1: 2Pの設定どおりに読んだ入力
/// - サイド2: `poll_all`が最後に読む入力。画面6など`[2]`を読む画面が使う
///
/// pollはInputManager[seat]にも書く。今の入力ワード（`+0x00`）・前の入力ワード（`+0x02`）・押した瞬間（`+0x06`）・離した瞬間（`+0x08`）・リピートのカウンタ（`+0x0A`〜`+0x29`）。
/// 書かれたままにすると、続く`feed(seat, w)`が前の入力ワードを取り違え、押した瞬間とリピートが2台で食い違う。
/// そのため`+0x00`〜`+0x29`（`IM_BYTES`バイト）は呼ぶ前にコピーし、呼んだ直後に書き戻す。
///
/// # Safety
/// `poll`は素のpoll `0x0042B850`の入口（`POLL_SITES`の照合が合ったもの）か、同じ約束の検査の関数であること。約束:
/// - ecx = サイド（0〜2。`poll_all` `0x0042E9C0`も0・1・2で呼ぶ）、スタックの引数なし、素の`ret`、戻り値ax
/// - ebx・esi・edi・ebpを保つ（`0x0042B85E`〜`0x0042B860`でpush、`0x0042BE29`〜`0x0042BE31`でpop）
/// - 書く先はInputManager[サイド]（`0x4ACE18 + サイド * 0x8E`）の`+0x00`〜`+0x29`とスタックだけ
///
/// `im`は同じサイドのInputManagerの先頭で、`IM_BYTES`バイト読み書きできること。ゲームのスレッドから呼ぶこと。
unsafe fn poll_seat_keeping_im(poll: PollFn, seat: u32, im: *mut u8) -> u32 {
    let mut saved = [0u8; IM_BYTES];
    // SAFETY: `im`は`IM_BYTES`バイト読み取り可能（呼び出し側の約束）。先はスタックの配列で重ならない。
    unsafe { core::ptr::copy_nonoverlapping(im, saved.as_mut_ptr(), IM_BYTES) };
    // SAFETY: `poll`の約束は上のSafetyの節。
    let ax = unsafe { poll(seat) };
    // SAFETY: コピーの逆向き。`im`は`IM_BYTES`バイト書き込み可能。
    // このフィールドを書くのはゲームのスレッドだけ（feedとpoll_allも同じスレッド）なので読み手が途中の値を見ることはない。
    unsafe { core::ptr::copy_nonoverlapping(saved.as_ptr(), im, IM_BYTES) };
    // 上位16ビットは不定（`0x0042BE2A mov %si,%ax`はaxだけを書く）。
    ax & 0xFFFF
}

/// 自分の入力にキーボードを足すかどうか。1Pの入力機器がパッド（0 = PAD1、1 = PAD2）のときだけ足す。
/// `device_word`は`INPUT_DEVICE_P1`から読んだ4バイトで、下位1バイトが機器。読み取れなかった（`None`）ときは足さない。
fn keyboard_joins_pad(device_word: Option<u32>) -> bool {
    device_word.is_some_and(|w| w & 0xFF < 2)
}

/// 1Pの入力機器を含む4バイト（`INPUT_DEVICE_P1`）。読み取れなければ`None`。
/// `ReadProcessMemory`で読むので無効なアドレスでも例外は出ない。確保もロック待ちもしない。
fn input_device_word() -> Option<u32> {
    #[cfg(test)]
    {
        fake_mem::input_device()
    }
    #[cfg(not(test))]
    {
        OwnProcess.u32_at(crate::th09_addr::INPUT_DEVICE_P1)
    }
}

impl TickIo for RealTickIo {
    fn data_u32(&mut self, addr: u32) -> u32 {
        #[cfg(test)]
        if let Some(v) = fake_mem::get(addr) {
            return v;
        }
        // SAFETY: `addr`は`GameAddrs::direct_ranges`のアドレス（`arm`が読み取り可能と検証した。花映塚ではth09.exeの .dataでプロセスが終わるまでコミット済みで読み取り可能）。
        // `scripted::read_obs`はそれ以外を直接は読まない。
        unsafe { (addr as usize as *const u32).read_unaligned() }
    }
    fn safe_u32(&mut self, addr: u32) -> Option<u32> {
        #[cfg(test)]
        if let Some(v) = fake_mem::get(addr) {
            return Some(v);
        }
        OwnProcess.u32_at(addr)
    }
    fn read_im(&mut self, addr: u32, out: &mut [u8; IM_BYTES]) {
        // 検査: ゲームのInputManagerの本物のアドレスが渡されたら偽の3本から読む。
        #[cfg(test)]
        if fake_mem::on()
            && let Some(i) = crate::th09_addr::INPUT_MANAGERS
                .iter()
                .position(|&a| a == addr)
        {
            for (o, a) in out.iter_mut().zip(tests::FAKE_IMS[i].iter()) {
                *o = a.load(Ordering::SeqCst);
            }
            return;
        }
        // SAFETY: `addr`はInputManagerの3本のアドレス（`arm`が`IM_BYTES`バイト読み取り可能と検証した。花映塚では .data）。
        // 先はスタックの配列で重ならない。
        unsafe {
            core::ptr::copy_nonoverlapping(addr as usize as *const u8, out.as_mut_ptr(), IM_BYTES)
        };
    }
    fn local_input(&mut self) -> u32 {
        // 人の入力はサイドが2Pでも1Pの設定どおりに読む。素のpollのサイド0を、InputManager[0]を変えずに呼ぶ。
        // pollの入口の照合が合わなかった実行（`POLL_FN` = 0）は下の`local`で読む。
        if let Some(poll) = self.poll
            && self.ims[0] != 0
        {
            // SAFETY: `poll`は`POLL_SITES`の`fn_poll`行（`session::arm_poll`が実バイトと照合して一致したときだけ設定した入口）。
            // `ims[0]`は`arm_io`が設定したInputManager[0]。ゲームのスレッドから呼ぶ。
            let own = unsafe { poll_seat_keeping_im(poll, 0, self.ims[0] as usize as *mut u8) };
            // 1Pがパッドのとき、サイド0はキーボードの移動・ショットを読まない。サイド2を足してキーボードでも動かせるようにする。
            // サイド2はFULLの配置のキーボードと両方のパッドを合わせた入力。2Pの入力機器もパッドならその入力も混ざる。
            // 設定は毎tick読むので、遊びながらキー設定を変えても効く。読み取れなければサイド0だけを使う。
            if self.ims[2] != 0 && keyboard_joins_pad(input_device_word()) {
                // SAFETY: サイド0と同じ約束。サイド2は`poll_all`も呼ぶサイドで`ims[2]`は`arm_io`が設定したInputManager[2]。
                return own
                    | unsafe { poll_seat_keeping_im(poll, 2, self.ims[2] as usize as *mut u8) };
            }
            return own;
        }
        // SAFETY: `local`は`fn_local_input`行の照合で一致した入口。引数なし・戻り値ax・素の`ret`。ebxとediに触らず、esiとebpを保つ。
        // そのためcdeclの引数なしの関数として呼んでよい。ゲームのスレッドから呼ぶ。
        unsafe { (self.local)() }
    }
    fn feed(&mut self, index: u32, word: u32) {
        // SAFETY: `feed`は`fn_feed`行の照合で一致した入口。ecx = 番号（0〜2）、edx = 入力ワード、スタックの引数なし。esi・ediを保ち、ebx・ebpに触らない。
        // そのためfastcallの2引数の関数として呼んでよい（fastcallとの対応は推定）。番号は`scripted::tick`が0・1・2だけを渡す。
        unsafe { (self.feed)(index, word) }
    }
}

impl NetIo for RealTickIo {
    fn poll_words(&mut self) -> Option<[u32; 3]> {
        let poll = self.poll?;
        if self.ims.contains(&0) {
            return None;
        }
        // SAFETY: `poll`と`ims`は`local_input`と同じ（サイド0の代わりに0・1・2。`poll_all` `0x0042E9C0`も同じ3つのサイドで呼ぶ）。
        // 3本とも`IM_BYTES`バイト読み取り可能と検証してある。ゲームのスレッドから呼ぶ。
        Some([0u32, 1, 2].map(|s| unsafe {
            poll_seat_keeping_im(poll, s, self.ims[s as usize] as usize as *mut u8)
        }))
    }
    fn text_gate(&mut self, open: bool) -> bool {
        crate::text_input_win::set_gate(open)
    }
    fn typed_units(&mut self, out: &mut [u16]) -> usize {
        crate::text_input_win::drain(out)
    }
    fn write_data_u32(&mut self, addr: u32, v: u32) {
        // SAFETY: `addr`は`net_game::direct_ranges`のアドレス（`arm_net`が読み取り可能と検証したth09.exeの .data）。`NetGame`はそれ以外へは直接書かない。
        // 検証したのは読み取りだけだが、.dataは起動から終わりまでコミット済みで読み書きできるページなので書き込める。
        // 書き込むのはゲームのスレッドから。ゲーム自身も同じスレッドでそのフィールドを書く。
        unsafe { (addr as usize as *mut u32).write_unaligned(v) }
    }
    fn safe_write_u8(&mut self, addr: u32, v: u8) -> bool {
        write_own(addr, &[v])
    }
    fn safe_write_u32(&mut self, addr: u32, v: u32) -> bool {
        write_own_u32(addr, v)
    }
    fn set_rng_state(&mut self, seed: u16) {
        if self.set_state == 0 {
            return;
        }
        // SAFETY: `set_state`は`fn_set_state`行の照合で一致した入口。関数のアドレスと整数は32ビットで同じ大きさ。
        // thiscallで ecx = 乱数のアドレス`RNG_ADDR`、スタックの引数は1つ（u16を32ビットに広げて積む）。引数のスタックは関数が`ret $0x4`で取り除く。
        // ゲーム自身の呼び出し（`0x00420A41`〜`0x00420A47`）も`push %edx`で積む。
        // ゲームのスレッドから呼ぶ（ゲーム自身も起動のスレッドで呼ぶ）。
        unsafe {
            let f = core::mem::transmute::<usize, SetStateFn>(self.set_state as usize);
            f(RNG_ADDR, u32::from(seed))
        }
    }
    fn read_data(&mut self, addr: u32, out: &mut [u8]) {
        #[cfg(test)]
        if fake_mem::on() {
            for (i, chunk) in out.chunks_mut(4).enumerate() {
                let v = fake_mem::get(addr.wrapping_add(4 * i as u32)).unwrap_or(0);
                let n = chunk.len();
                chunk.copy_from_slice(&v.to_le_bytes()[..n]);
            }
            return;
        }
        // SAFETY: `[addr, addr + out.len())`は`net_game::direct_ranges`の範囲の中（`arm_net`が読み取り可能と検証した .data）。
        // 先はスタックの配列で重ならない。
        unsafe {
            core::ptr::copy_nonoverlapping(addr as usize as *const u8, out.as_mut_ptr(), out.len())
        };
    }
    fn portrait_armed(&mut self) -> bool {
        self.portrait.iter().all(|&a| a != 0)
    }
    fn call_portrait(&mut self, m: u32, call: PortraitCall) {
        let a = self.portrait[call.f.index()];
        if a == 0 || m == 0 {
            return;
        }
        let [a0, a1, a2, a3] = call.args;
        // SAFETY: `a`は`PORTRAIT_FNS`の1つ。`session::arm_portrait`が実バイトと照合して合ったときだけ設定した入口。関数のアドレスと整数は32ビットで同じ大きさ。
        // thiscallで ecx = MainMenu（`[0x4AC8C0]`）、スタックの引数は4つ。引数のスタックは関数が`ret $0x10`で取り除く（`0x00424FAD` / `0x0042505C` / `0x0042538D`）。ebx・esi・edi・ebpは保存して戻る。
        // MainMenuと部品の配列（`[m+0x11B98]`）が0でないことは`PortraitGate::ready`が直前に検証した。
        // 引数は`net_portrait::plan`が作った4つ。カーソル（0〜15に絞り済み）から表で取得したキャラと、ゲーム自身が渡すのと同じ定数。
        // ゲームのスレッドから呼ぶ。ゲーム自身もMainMenuのハンドラから同じスレッドで呼ぶ。
        unsafe {
            let f = core::mem::transmute::<usize, PortraitFnPtr>(a as usize);
            f(m, a0, a1, a2, a3)
        }
    }
    fn push_se(&mut self, id: u32, pan: i32) -> bool {
        #[cfg(test)]
        if fake_mem::on() {
            return false;
        }
        crate::rollback_play_win::push_se_checked(id, pan)
    }
    fn end_show(&mut self, show: &higanr_core::end_pick::Show) {
        crate::end_outline_win::show(show);
    }
    fn end_note(&mut self, seg: u16, note: higanr_core::end_pick::Note, frame: u32) {
        crate::end_outline_win::note(seg, note, frame);
    }
    fn end_shadow(&mut self) -> bool {
        crate::end_outline_win::shadow()
    }
}

impl StateMem for RealTickIo {
    fn loading(&mut self) -> bool {
        // 読み込みのアドレスは`GameAddrs::loading`（`arm_io`が4バイト読み取り可能と検証した .data）。
        let a = ADDRS[2].load(Ordering::Relaxed);
        TickIo::data_u32(self, a) != 0
    }
    fn read_u32(&mut self, addr: u32) -> Option<u32> {
        OwnProcess.u32_at(addr)
    }
    fn write_u32(&mut self, addr: u32, v: u32) -> bool {
        // Playerはヒープなので直接は書かず、例外を出さない書き方で書く（アドレスが確保されていなければ失敗で返る）。
        NetIo::safe_write_u32(self, addr, v)
    }
}

pub(super) fn load_addrs() -> GameAddrs {
    let l = |i: usize| ADDRS[i].load(Ordering::Relaxed);
    GameAddrs {
        supervisor: l(0),
        pause: l(1),
        loading: l(2),
        global_state: l(3),
        main_menu_ptr: l(4),
        input_managers: [l(5), l(6), l(7)],
        match_end_menu: l(8),
        gui_ptr: l(9),
    }
}

pub(super) fn real_io() -> Option<RealTickIo> {
    let (f, l) = (
        FEED_FN.load(Ordering::Acquire),
        LOCAL_FN.load(Ordering::Acquire),
    );
    if f == 0 || l == 0 {
        return None;
    }
    // SAFETY: `f`と`l`は`arm`が設定した関数の入口のアドレス（0でないことを上で見た）。関数のアドレスと整数は32ビットで同じ大きさ。
    // `p`は`arm_poll`が照合の後に設定したpollの入口で、0なら`None`にする。呼ぶときの約束は`RealTickIo`の各関数の注。
    Some(unsafe {
        let p = POLL_FN.load(Ordering::Acquire);
        RealTickIo {
            feed: core::mem::transmute::<usize, FeedFn>(f as usize),
            local: core::mem::transmute::<usize, LocalFn>(l as usize),
            poll: (p != 0).then(|| core::mem::transmute::<usize, PollFn>(p as usize)),
            ims: [5, 6, 7].map(|i| ADDRS[i].load(Ordering::Relaxed)),
            set_state: SET_STATE_FN.load(Ordering::Acquire),
            portrait: [0, 1, 2].map(|i| PORTRAIT_FNS[i].load(Ordering::Acquire)),
        }
    })
}

pub(super) fn write_own_u32(addr: u32, v: u32) -> bool {
    write_own(addr, &v.to_le_bytes())
}

/// 自分のプロセスのメモリに例外を出さない書き方で書く。戻り値: 全部書けたかどうか。アドレスが確保されていないか書き込めなければfalse
pub(super) fn write_own(addr: u32, bytes: &[u8]) -> bool {
    let mut n: usize = 0;
    // SAFETY: 自分のプロセスの擬似ハンドル・書き込み先のアドレス・書き込み元・長さ・書き込めたバイト数の格納先を渡すだけ。
    // アドレスが確保されていないか書き込めないときはOSが失敗を返す。
    let ok = unsafe {
        WriteProcessMemory(
            GetCurrentProcess(),
            addr as usize as *const core::ffi::c_void,
            bytes.as_ptr() as *const core::ffi::c_void,
            bytes.len(),
            &mut n,
        )
    };
    ok != 0 && n == bytes.len()
}

/// 検査用のゲームのメモリ（アドレス → 値の表）。有効な間は`RealTickIo`がゲームのメモリの代わりにこの表を読む。表にないアドレスは0。
/// 本物の入口を偽のゲームの画面で通すために使う。
#[cfg(test)]
pub(crate) mod fake_mem {
    use core::sync::atomic::{AtomicU32, Ordering};

    const N: usize = 48;
    static ON: AtomicU32 = AtomicU32::new(0);
    static KEYS: [AtomicU32; N] = [const { AtomicU32::new(0) }; N];
    static VALS: [AtomicU32; N] = [const { AtomicU32::new(0) }; N];

    pub fn enable() {
        clear();
        ON.store(1, Ordering::SeqCst);
    }

    pub fn on() -> bool {
        ON.load(Ordering::SeqCst) != 0
    }

    static DEVICE: AtomicU32 = AtomicU32::new(u32::MAX);

    /// 1Pの入力機器の偽の読み取り。設定していなければ読み取れなかったことにする（検査のプロセスの`0x004B353F`には別のものが入っているため）。
    pub fn input_device() -> Option<u32> {
        match DEVICE.load(Ordering::SeqCst) {
            u32::MAX => None,
            d => Some(d),
        }
    }

    pub fn set_input_device(device: Option<u32>) {
        DEVICE.store(device.unwrap_or(u32::MAX), Ordering::SeqCst);
    }

    pub fn clear() {
        ON.store(0, Ordering::SeqCst);
        for k in KEYS.iter().chain(VALS.iter()) {
            k.store(0, Ordering::SeqCst);
        }
    }

    pub fn set(addr: u32, v: u32) {
        assert_ne!(addr, 0);
        let i = KEYS
            .iter()
            .position(|k| k.load(Ordering::SeqCst) == addr)
            .or_else(|| KEYS.iter().position(|k| k.load(Ordering::SeqCst) == 0))
            .expect("偽のメモリの表が一杯");
        KEYS[i].store(addr, Ordering::SeqCst);
        VALS[i].store(v, Ordering::SeqCst);
    }

    /// 無効なら`None`（本物の読みへ）。有効なら表の値（なければ0）。
    pub fn get(addr: u32) -> Option<u32> {
        if ON.load(Ordering::SeqCst) == 0 {
            return None;
        }
        Some(
            KEYS.iter()
                .position(|k| k.load(Ordering::SeqCst) == addr)
                .map_or(0, |i| VALS[i].load(Ordering::SeqCst)),
        )
    }
}
