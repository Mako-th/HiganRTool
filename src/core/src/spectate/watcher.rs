//! 観戦者の側。
//! - `Assembler`: 届いた記録を番号順に並べて使う側へ1つずつ渡す
//! - `Watcher`: 親（元のホストか中継役）へJOINを送り、届いたSTREAMを`Assembler`に渡してACKを返す
//!
//! 親のアドレスは最初のSTREAMが来た送信元に決まる。決まるまではコードや紹介にある候補から来たパケットを受ける。
//! 候補にない送信元からはタグとsessionの合うSTREAMだけを受ける。ホストのNATが宛先ごとに外側のポートを変えると候補と違うポートから届くため。

use std::net::SocketAddr;

use super::{
    ASM_CAP, JOIN_RESEND_MS, REJOIN_MS, SEND_WINDOW, emit_sealed, emit_signed, tree, uplink,
};
use crate::auth::{AuthKey, Secret};
use crate::bits512::Bits512;
use crate::candidate::Candidates;
use crate::handshake::Name;
use crate::link::Outlet;
use crate::nat::NatMark;
use crate::rtt_probe::elapsed;
use crate::seal::{DirKeys, Ephemeral, KeySeed, PUBLIC_LEN, Sender, Seq};
use crate::spectate_pace::{FF_UPDATES_DEFAULT, FF_UPDATES_MAX, FF_UPDATES_MIN};
use crate::wire::{
    self, ByeReason, Datagram, DecodeError, MAX_STREAM_RECORDS, Message, PeekedType, Record,
    SACK_BITS, SpectateStream,
};

// ============================ 観戦者 ============================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Received {
    pub stored: u8,
    /// もう持っているか使い終わった記録の数。
    pub dup: u8,
    /// 先すぎて置き場に入らず捨てた記録の数。
    pub beyond: u8,
    /// `reset`の付いたSTREAMを受けてその番号まで飛んだかどうか。
    pub jumped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AsmCounts {
    pub stored: u64,
    pub dup: u64,
    pub beyond: u64,
    pub jumps: u64,
}

/// 届いたSTREAMの記録を番号順に並べて使う側へ1つずつ渡す。
///
/// 番号の関係: `head`（次に渡す） ≤ `run_end`（ここまで抜けなく受け取った。ACKで返す番号） ≤ `head + cap`
/// - 使う側が遅れて`cap`個たまると`run_end`を進めない。ACKが止まるのでホストも送るのを止める
/// - ホストはACKの番号から`SEND_WINDOW`個先までしか送らない。置き場を`cap + SEND_WINDOW`個にしておけば必ず入る
pub struct Assembler {
    slots: Vec<Record>,
    present: Vec<bool>,
    cap: u32,
    head: u32,
    /// 抜けなく受け取った終わりの番号。次に要る番号。
    run_end: u32,
    /// 置き場に入れたことのある最も先の番号の次。`sack`はここより先を見なくてよい。
    top: u32,
    counts: AsmCounts,
}

impl Assembler {
    pub fn new() -> Self {
        Self::with_capacity(ASM_CAP)
    }

    /// 置き場の大きさを変える。検査で小さくするのに使う。0は1にする。
    pub fn with_capacity(cap: usize) -> Self {
        let cap = cap.max(1);
        let store = cap + SEND_WINDOW as usize;
        Self {
            slots: vec![Record::FILLER; store],
            present: vec![false; store],
            cap: cap as u32,
            head: 0,
            run_end: 0,
            top: 0,
            counts: AsmCounts::default(),
        }
    }

    pub fn ack(&self) -> u32 {
        self.run_end
    }

    /// `ack()`より後ろで受け取った記録の印。ACKに載せる。ビット i = 番号`ack() + 1 + i`。確保しない。
    pub fn sack(&self) -> Bits512 {
        let store = self.store_len();
        // 置き場に入るのは`head`から`store`個先まで。
        let limit = self.head.saturating_add(store).min(self.top);
        let mut bits = Bits512::EMPTY;
        for i in 0..SACK_BITS {
            let idx = self.run_end.saturating_add(1 + i);
            if idx >= limit {
                break;
            }
            if self
                .present
                .get((idx % store) as usize)
                .copied()
                .unwrap_or(false)
            {
                bits.set(i);
            }
        }
        bits
    }

    pub fn pending(&self) -> usize {
        (self.run_end - self.head) as usize
    }

    /// 置き場にある最も先の記録の番号の次。間の抜けた記録も含めて見る。何もなければ`ack()`。
    /// `ack()`より先の記録は捨てないので`top`が`ack()`より先ならその手前の記録は置き場にある。
    pub fn stored_end(&self) -> u32 {
        self.top.max(self.run_end)
    }

    pub fn counts(&self) -> AsmCounts {
        self.counts
    }

    fn store_len(&self) -> u32 {
        self.slots.len() as u32
    }

    fn advance(&mut self) {
        let limit = self.head.saturating_add(self.cap);
        while self.run_end < limit {
            let i = (self.run_end % self.store_len()) as usize;
            if self.present.get(i).copied().unwrap_or(false) {
                self.run_end += 1;
            } else {
                break;
            }
        }
    }

    /// 届いたSTREAMの記録を置き場に入れる。
    /// - `run_end`より前の記録: 重複なので捨てる
    /// - `run_end`より先の記録: 順が入れ替わって先に届いただけかもしれないので飛ばずに置いておく。先すぎれば捨てる
    /// - `reset`付きで`first`が`run_end`より先: `first`まで飛ぶ。間の記録はもう届かない
    pub fn on_stream(&mut self, s: &SpectateStream) -> Received {
        let mut r = Received::default();
        if s.reset && s.first > self.run_end {
            // 飛び先より後ろの記録は残す。`sack`で受け取ったと知らせてあるので捨てるとホストが再送しない。
            let upto = s.first.min(self.head.saturating_add(self.store_len()));
            for idx in self.head..upto {
                let i = (idx % self.store_len()) as usize;
                if let Some(p) = self.present.get_mut(i) {
                    *p = false;
                }
            }
            self.head = s.first;
            self.run_end = s.first;
            self.counts.jumps += 1;
            r.jumped = true;
        }
        let limit = self.head.saturating_add(self.store_len());
        for (k, rec) in s
            .records
            .iter()
            .take(usize::from(s.count).min(MAX_STREAM_RECORDS))
            .enumerate()
        {
            let Some(idx) = s.first.checked_add(k as u32) else {
                r.beyond = r.beyond.saturating_add(1);
                self.counts.beyond += 1;
                continue;
            };
            if idx < self.run_end {
                r.dup = r.dup.saturating_add(1);
                self.counts.dup += 1;
                continue;
            }
            if idx >= limit {
                r.beyond = r.beyond.saturating_add(1);
                self.counts.beyond += 1;
                continue;
            }
            let i = (idx % self.store_len()) as usize;
            if self.present.get(i).copied().unwrap_or(false) {
                r.dup = r.dup.saturating_add(1);
                self.counts.dup += 1;
                continue;
            }
            if let (Some(slot), Some(p)) = (self.slots.get_mut(i), self.present.get_mut(i)) {
                *slot = *rec;
                *p = true;
                self.top = self.top.max(idx + 1);
                r.stored = r.stored.saturating_add(1);
                self.counts.stored += 1;
            }
        }
        self.advance();
        r
    }

    /// 次の記録を番号付きで1つ渡す。番号が飛ぶのは`reset`で飛んだ直後だけ。
    pub fn pop_indexed(&mut self) -> Option<(u32, Record)> {
        if self.head >= self.run_end {
            return None;
        }
        let idx = self.head;
        let i = (idx % self.store_len()) as usize;
        let rec = self.slots.get(i).copied()?;
        if let Some(p) = self.present.get_mut(i) {
            *p = false;
        }
        self.head += 1;
        self.advance();
        Some((idx, rec))
    }

    pub fn pop(&mut self) -> Option<Record> {
        self.pop_indexed().map(|(_, r)| r)
    }
}

impl Default for Assembler {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WatcherConfig {
    /// 観戦用のコード（`code::Side::Spectate`）のsessionと秘密の乱数。
    pub session_id: u32,
    pub secret: Secret,
    /// 起動ごとに変える乱数。coreは乱数を作らないので呼び手が渡す。
    pub nonce: u64,
    pub name: Name,
    /// 元のホストの候補アドレス（観戦用のコードのもの）。JOINはここへ送る。どこから来たパケットを受けるかは先頭の説明を参照。
    pub host: Candidates,
    /// ホストの観戦用の公開鍵（観戦用のコードから）。
    pub host_public: [u8; PUBLIC_LEN],
    /// 観戦者の使い捨ての鍵の種。`Watcher`を作るたびに呼び手がOSの乱数で作る。
    pub key_seed: KeySeed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WatcherCounts {
    pub joins_sent: u64,
    pub acks_sent: u64,
    pub streams: u64,
    pub foreign: u64,
    pub not_hgrt: u64,
    /// `not_hgrt`のうちIPv6で届いた数。ホストの穴あけのパケットがIPv6で届いたかどうかを見る。
    pub not_hgrt_v6: u64,
    pub wrong_session: u64,
    pub bad_tag: u64,
    pub undecodable: u64,
    /// タグは合うがヘッダのバージョンが違うパケットの数。普通は来ない。
    pub other_version: u64,
    pub unexpected: u64,
    pub byes: u64,
    /// ホストの公開鍵が弱い点なので鍵を作れず、暗号化されたパケットを開けなかった数。壊れたコードでしか起きない。
    pub no_keys: u64,
    /// 候補にない送信元から最初のSTREAMが来てそこをホストと決めた回数（0か1）。
    pub learned_host: u64,
}

pub struct Watcher {
    pub(super) session_id: u32,
    pub(super) key: AuthKey,
    pub(super) public: [u8; PUBLIC_LEN],
    /// 使い捨ての鍵。中継役の公開鍵と合わせて中継役との鍵を作るために持っておく。
    pub(super) eph: Ephemeral,
    /// 元のホストとの鍵。ホストの公開鍵が弱い点なら`None`。
    pub(super) keys: Option<DirKeys>,
    /// 送信者`Sender::Spectator`の通し番号。鍵と同じだけ使い続ける。
    pub(super) seq: Seq,
    /// 自分のビルドの識別。JOINに載せる。
    pub(super) build: u32,
    /// 早送りの速さ（1表示あたりの更新の数）。JOINに載せる。
    pub(super) ff_max: u8,
    /// ネットワーク種別のフラグ。JOINに載せる。
    pub(super) nat: NatMark,
    pub(super) nonce: u64,
    pub(super) name: Name,
    pub(super) host: Candidates,
    /// 元のホストのアドレス。最初のSTREAMが来た送信元に決まり、以後はここだけを使う。
    pub(super) host_addr: Option<SocketAddr>,
    /// 元のホストから最後にSTREAMかBYEを受けた時刻。親が元のホストのとき、JOINを再送するかどうかの判定に使う。
    pub(super) home_heard: Option<u32>,
    pub(super) asm: Assembler,
    pub(super) last_join: Option<u32>,
    pub(super) last_heard: Option<u32>,
    /// 最後にACKで返した番号。使う側が記録を使って`ack()`が進んだらまた返す。
    last_ack_sent: u32,
    /// 元のホストが最後に送ったBYEの理由。次のSTREAMが来たら消す。
    host_bye: Option<ByeReason>,
    /// 今の親が最後のSTREAMに載せたクッキー。ACKでそのまま返す。親を替えたら捨てる。
    pub(super) cookie: Option<u64>,
    pub(super) counts: WatcherCounts,
    /// 中継の木の状態。
    pub(super) tree: tree::WatchTree,
    /// 上りの測定の状態。
    pub(super) meter: uplink::WatchMeter,
}

impl Watcher {
    pub fn new(cfg: WatcherConfig) -> Self {
        Self::with_assembler(cfg, Assembler::new())
    }

    pub fn with_assembler(cfg: WatcherConfig, asm: Assembler) -> Self {
        let key = AuthKey::derive(&cfg.secret, cfg.session_id);
        // ホストの公開鍵は観戦用のコードにあるのでJOINの前に鍵を作れる。X25519とHKDFを1回計算する。
        let eph = Ephemeral::from_seed(&cfg.key_seed);
        let keys = eph.dir_keys(&cfg.host_public, false, cfg.session_id, &key);
        Self {
            session_id: cfg.session_id,
            key,
            public: eph.public(),
            eph,
            keys,
            seq: Seq::new(),
            build: crate::update::wire_build(),
            ff_max: FF_UPDATES_DEFAULT as u8,
            nat: NatMark::UNKNOWN,
            nonce: cfg.nonce,
            name: cfg.name,
            host: cfg.host,
            host_addr: None,
            home_heard: None,
            asm,
            last_join: None,
            last_heard: None,
            last_ack_sent: 0,
            host_bye: None,
            cookie: None,
            counts: WatcherCounts::default(),
            tree: tree::WatchTree::new(),
            meter: uplink::WatchMeter::new(),
        }
    }

    /// 観戦を始めたかどうか。親からSTREAMを1つでも受けたらtrue。親を替えてもfalseに戻らない。
    pub fn is_joined(&self) -> bool {
        self.tree.joined_once
    }

    /// ビルドの識別を変える。違うビルドの観戦者を作る検査に使う。
    pub fn set_build(&mut self, build: u32) {
        self.build = build;
    }

    /// 早送りの速さ（1表示あたりの更新の数）を設定する。`spectate_pace::join_updates`の値を渡す。1〜16に収める。
    /// JOINに載せ、ホストは追いつきの送信の上限を決めるのに使う。
    pub fn set_ff_max(&mut self, ff_max: u32) {
        self.ff_max = ff_max.clamp(FF_UPDATES_MIN, FF_UPDATES_MAX) as u8;
    }

    pub fn ff_max(&self) -> u8 {
        self.ff_max
    }

    /// JOINに載せるネットワーク種別のフラグを設定する。ホストが中継役を選ぶのに使う。
    pub fn set_nat(&mut self, nat: NatMark) {
        self.nat = nat;
    }

    pub fn public_key(&self) -> [u8; PUBLIC_LEN] {
        self.public
    }

    /// 元のホストとの鍵。**検査と診断のためだけ**: 観戦者の送ったパケットを開くときと、ホスト役が観戦者へ送るパケットを暗号化するときに使う。
    #[doc(hidden)]
    pub fn dir_keys(&self) -> Option<DirKeys> {
        self.keys
    }

    pub fn next_seq(&self) -> u64 {
        self.seq.next()
    }

    /// 今の親のアドレス。親を替えた直後は新しい親からSTREAMが来るまで`None`。
    pub fn host_addr(&self) -> Option<SocketAddr> {
        self.parent_link().0
    }

    /// 元のホストが最後に送ったBYEの理由（JOINを断られたときなど）。次のSTREAMを受けると消える。
    pub fn host_bye(&self) -> Option<ByeReason> {
        self.host_bye
    }

    /// 最後に何かを聞いてからのms。何も聞いていなければ`None`。使う側はホストが黙ったかどうかをこれで判定する。
    pub fn silent_ms(&self, now: u32) -> Option<u32> {
        self.last_heard.map(|t| elapsed(now, t))
    }

    /// 最後に何かを聞いた時刻（ms）。何も聞いていなければ`None`。受信スレッドがほかのスレッドに渡し、そのスレッドの時計で経過を測らせる。
    pub fn last_heard(&self) -> Option<u32> {
        self.last_heard
    }

    pub fn ack(&self) -> u32 {
        self.asm.ack()
    }

    pub fn sack(&self) -> Bits512 {
        self.asm.sack()
    }

    pub fn pending(&self) -> usize {
        self.asm.pending()
    }

    /// `Assembler::stored_end`。
    pub fn stored_end(&self) -> u32 {
        self.asm.stored_end()
    }

    pub fn counts(&self) -> WatcherCounts {
        self.counts
    }

    pub fn assembler_counts(&self) -> AsmCounts {
        self.asm.counts()
    }

    pub fn pop_indexed(&mut self) -> Option<(u32, Record)> {
        self.asm.pop_indexed()
    }

    pub fn pop(&mut self) -> Option<Record> {
        self.asm.pop()
    }

    /// 親へBYEを1通送って観戦をやめる。親はこの観戦者の枠を空ける。
    /// 親のアドレスが決まる前（最初のSTREAMが来る前）は何も送らない。
    pub fn bye<O: Outlet>(&mut self, reason: ByeReason, out: &mut O) {
        if let (Some(a), Some(k)) = self.parent_addr_keys() {
            emit_sealed(
                &k,
                Sender::Spectator,
                &self.seq,
                self.session_id,
                a,
                &Message::Bye(reason),
                out,
            );
        }
    }

    /// 今の親のアドレスと鍵。
    fn parent_addr_keys(&self) -> (Option<SocketAddr>, Option<DirKeys>) {
        match &self.tree.parent {
            Some(p) => (p.addr, Some(p.keys)),
            None => (self.host_addr, self.keys),
        }
    }

    /// 今の親のアドレスと最後に聞いた時刻。
    pub(super) fn parent_link(&self) -> (Option<SocketAddr>, Option<u32>) {
        match &self.tree.parent {
            Some(p) => (p.addr, p.heard),
            None => (self.host_addr, self.home_heard),
        }
    }

    fn send_ack<O: Outlet>(&mut self, to: SocketAddr, out: &mut O) {
        let next = self.asm.ack();
        let Some(k) = self.parent_addr_keys().1 else {
            return;
        };
        emit_sealed(
            &k,
            Sender::Spectator,
            &self.seq,
            self.session_id,
            to,
            &Message::SpectateAck {
                nonce: self.nonce,
                next,
                relay: self.ack_relay_state(),
                admit_ack: self.tree.admit_no,
                cookie: self.cookie,
                sack: self.asm.sack(),
            },
            out,
        );
        self.last_ack_sent = next;
        self.counts.acks_sent += 1;
    }

    /// 受信した1通を処理する。STREAMは組み立てに渡してすぐACKを返す。
    /// 紹介（INTRO）・受け入れの依頼（ADMIT）・上りの測定（MEASURE）は送信元のアドレスを見ずに元のホストの鍵で開けたものだけを受ける。
    pub fn on_datagram<O: Outlet>(
        &mut self,
        from: SocketAddr,
        bytes: &[u8],
        now: u32,
        out: &mut O,
    ) {
        if wire::classify(bytes) != Datagram::Hgrt {
            self.counts.not_hgrt += 1;
            if from.is_ipv6() {
                self.counts.not_hgrt_v6 += 1;
            }
            return;
        }
        if matches!(
            wire::peek_type(bytes),
            PeekedType::SpectateIntro | PeekedType::SpectateAdmit | PeekedType::SpectateMeasure
        ) {
            self.on_home_control(from, bytes, now);
            return;
        }
        let home = self.tree.parent.is_none();
        let (paddr, keys) = self.parent_addr_keys();
        let known = match &self.tree.parent {
            Some(p) => p.cands.contains(from),
            None => self.host.contains(from),
        };
        let c = &mut self.counts;
        // 親のアドレスが決まっていればそこから来たものだけを受ける。
        // 決まる前に候補にない送信元（`probation`）から来たら、タグの合うSTREAMだけを受けてそこを親のアドレスにする。ほかは`foreign`に数えて捨てる。
        if paddr.is_some_and(|a| a != from) {
            c.foreign += 1;
            return;
        }
        let probation = paddr.is_none() && !known;
        if wire::peek_session(bytes).is_some_and(|s| s != self.session_id) {
            if probation {
                c.foreign += 1;
            } else {
                c.wrong_session += 1;
            }
            return;
        }
        let open = keys.map(|k| k.opener());
        let pkt = match wire::decode(&self.key, open.as_ref(), bytes) {
            Ok(p) => p,
            Err(e) => {
                if probation {
                    c.foreign += 1;
                } else {
                    match e {
                        DecodeError::BadTag => c.bad_tag += 1,
                        DecodeError::BadVersion(_) => c.other_version += 1,
                        DecodeError::NotKeyed => c.no_keys += 1,
                        _ => c.undecodable += 1,
                    }
                }
                return;
            }
        };
        match pkt.msg {
            Message::SpectateStream(s) => {
                c.streams += 1;
                if probation && home {
                    c.learned_host += 1;
                }
                match self.tree.parent.as_mut() {
                    Some(p) => {
                        p.addr = Some(from);
                        p.heard = Some(now);
                    }
                    None => {
                        self.host_addr = Some(from);
                        self.home_heard = Some(now);
                    }
                }
                self.tree.joined_once = true;
                self.last_heard = Some(now);
                self.cookie = s.cookie;
                self.host_bye = None;
                self.tree.refused = false;
                self.asm.on_stream(&s);
                self.send_ack(from, out);
            }
            _ if probation => c.foreign += 1,
            Message::Bye(r) if home => {
                c.byes += 1;
                self.last_heard = Some(now);
                self.home_heard = Some(now);
                self.host_bye = Some(r);
                // 観戦を始めた後の取消は、入り直そうとしたら満員だったということ。観戦を終える。
                // 始める前の取消は枠が空くのを待っているだけなのでJOINを送り続ける。
                if r == ByeReason::Cancelled && self.tree.joined_once {
                    self.tree.refused = true;
                }
            }
            Message::SpectateRehome if !home => {
                self.tree.counts.rehomes += 1;
                self.go_home(false, now);
            }
            _ => c.unexpected += 1,
        }
    }

    /// 受信スレッドの1周ごとに呼ぶ。呼ぶ間隔は一定でない。
    /// - 親の中継役から届いていなければ元のホストへ戻る（`check_parent`）
    /// - 親からSTREAMが来ていなければJOINを再送する
    /// - 使う側が記録を使って`ack()`が進んでいればACKを返す
    /// - 上りを測っている間は測定のペアを送る
    pub fn poll<O: Outlet>(&mut self, now: u32, out: &mut O) {
        self.check_parent(now);
        let (paddr, heard) = self.parent_link();
        // STREAMがまだ来ないか途切れている。親がこの観戦者を外したかもしれないのでJOINを送る。
        let wants_join = match (paddr, heard) {
            (Some(_), Some(t)) => elapsed(now, t) >= REJOIN_MS,
            _ => true,
        };
        if wants_join
            && self
                .last_join
                .is_none_or(|t| elapsed(now, t) >= JOIN_RESEND_MS)
        {
            let join = self.join_message();
            let cands = match &self.tree.parent {
                Some(p) => &p.cands,
                None => &self.host,
            };
            match paddr {
                Some(a) => emit_signed(&self.key, self.session_id, a, &join, out),
                None => {
                    for c in cands.as_slice() {
                        emit_signed(&self.key, self.session_id, c.addr, &join, out);
                    }
                }
            }
            self.last_join = Some(now);
            self.counts.joins_sent += 1;
        }
        // 記録が使われて置き場が空いた。ホストが止めていた送信を再開できるようにACKを返す。
        if let Some(a) = paddr
            && self.asm.ack() != self.last_ack_sent
        {
            self.send_ack(a, out);
        }
        self.send_pairs(now, out);
    }
}
