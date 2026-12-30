//! 観戦の中継の木。ホストの上りを減らすために観戦者の一部がほかの観戦者へ配信する。
//! - 中継役: ホストから直接受けてほかの観戦者へ配信する観戦者。`RELAYS`人まで
//! - 子: 中継役から受ける観戦者。中継役1人に`RELAY_CHILDREN`人まで
//! - 元のホスト: 観戦用のコードを出した対戦者。子がいつでも戻れる先
//!
//! 流れ:
//! 1. ホストは中継できる直接の観戦者から上りの太い人を中継役に選ぶ（`promote_relays`）
//! 2. 新しい観戦者が来たら観戦者へ紹介（INTRO）を送り、中継役へ受け入れの依頼（ADMIT）を送る（`introduce`）
//! 3. 観戦者は親を中継役に替えてJOINする。中継役はホストから受けた記録を同じ番号のまま自分のリングバッファに積み、子へ配信する
//! 4. 親から何も届かなくなるかREHOMEを受けた子は続きの番号で元のホストへ戻る
//! 5. マッチの切れ目にホストは子のいない直接の観戦者を中継役の下へ移す（入れ替え。`swap_leaves`）
//!
//! 観戦者は`MAX_SPECTATORS`人まで。満員でも子が戻れるように、中継役が抜けたらその子の分の受け入れ枠を空けておく（取り置き。`Reserve`）。
//! どれも受信スレッドで走る。確保するのは作るときだけ。1回の処理で見るのは数件〜数十件の表だけ。

use super::*;
use crate::candidate::Candidate;
use crate::guard::{Scope, reach};
use crate::spectate_rate::RELAY_MIN_BPS;
use crate::wire::{SpectateAdmit, SpectateIntro};

/// ホストが中継役にする直接の観戦者の数。
pub const RELAYS: usize = 2;
/// 中継役1人の子の上限。
pub const RELAY_CHILDREN: u8 = 4;
/// ACKがこの時間届かない中継役には新しい観戦者を紹介しない（ms）。子孫の数は中継役を外すまで数え続ける。
pub const RELAY_QUIET_MS: u32 = 2_500;
// 正常な中継役でもACKは生存確認（ping）の間隔に再送の間隔の上限を足した時間まで空くことがある。
const _: () = assert!(RELAY_QUIET_MS > HEARTBEAT_MS + RESEND_MAX_MS);
/// 送る記録がない間の生存確認（ping）の間隔（ms）。ホスト → 中継役と中継役 → 子で使う。子のいない直接の観戦者へは`HEARTBEAT_MS`。
pub const RELAY_HEARTBEAT_MS: u32 = 500;
// 子も中継役も親から`REJOIN_MS`何も届かなければ途切れたとみなす。10%落ちる回線でも生存確認（ping）が5通続けて落ちなければ途切れない。
const _: () = assert!(REJOIN_MS >= 6 * RELAY_HEARTBEAT_MS);
/// 受け入れの依頼の期限（ms）。ホストが中継役の受け取りを待つ時間と中継役が子のJOINを待つ時間の両方に使う。
pub const ADMIT_TTL_MS: u32 = 10_000;
/// 紹介した子がまたJOINを送ってきたときに紹介を再送する間隔の下限（ms）。
/// 最初のJOINの送信元は本物かどうか分からない。JOINのたびに再送すると偽の送信元へ紹介を送りつける反射に使われる。
/// 本物の子は`JOIN_RESEND_MS`ごとにJOINを送るのでその半分なら毎回再送できる。
pub const CHILD_RESEND_GAP_MS: u32 = JOIN_RESEND_MS / 2;
/// 外した中継役の子孫のために受け入れ枠を空けておく時間（ms）。子は`REJOIN_MS`何も届かないかREHOMEを受けるとすぐ戻ってくる。
pub const RESERVE_MS: u32 = REJOIN_MS + 2_000;
/// 中継役のACKで子孫の数が減った後に、いなくなった子のJOINを待つ時間（ms）。`settle_relay`の前払いの期限。
/// 子が戻るには中継役 → 子（REHOME）と子 → ホスト（JOIN）の2区間かかる。ACKは1区間なのでJOINより先に着くことがある。
/// JOINの再送（`JOIN_RESEND_MS`）数回分を見込んだ。
pub const PREPAID_MS: u32 = 1_000;
/// 観戦者が`INTRO_WINDOW_MS`の間に受ける紹介の数の上限。越えたら「直接だけ」になって元のホストから受け続ける。
/// 紹介を受けた観戦者は中継役の候補（最大`MAX_CANDIDATES`個）へ`REJOIN_MS`の間JOINを送る。悪意のあるホストがこれを繰り返させるのを防ぐ。
/// 正直なホストが紹介するのは観戦者が入ったとき・中継役が抜けたとき・マッチの切れ目で入れ替えるときだけ。
/// 同じ観戦者への次の紹介は中継役の下から元のホストへ戻った後（REHOMEか中継役の`REJOIN_MS`の沈黙）にしか来ない。
pub const MAX_INTROS: u64 = 8;
/// `MAX_INTROS`を数える時間（ms）。正直なホストの下で1分に8回紹介されるのは中継役が数秒ごとに抜け続けるときだけ（推定）。
pub const INTRO_WINDOW_MS: u32 = 60_000;
/// 観戦者が受けた依頼を中継の配信側へ渡すまで持っておく数。
pub const ADMIT_QUEUE: usize = RELAY_CHILDREN as usize;
/// ホストの紹介の表（`Intro`）の大きさ。中継役2人 × 子4人の2倍。
/// 中継役が依頼を受け取った後も子が戻るか中継役を外すまで残す。埋まったら古いものから消す（`intro_slot`）。
const INTRO_CAP: usize = 2 * RELAYS * RELAY_CHILDREN as usize;
/// 取り置きの表の大きさ。1件が外した中継役1人分。中継役の入れ替わりを見込んで同時の中継役の2倍。
const RESERVE_CAP: usize = 2 * RELAYS;
/// 中継役へ回した子の記録（`Kid`）の数。紹介の表から消した子も戻ったときに見分けられるように紹介の表の2倍持つ。
/// 埋まったら最も古いものを消す。
const KIDS_CAP: usize = 2 * INTRO_CAP;

/// `a`が`b`より後のepochかどうか。u16が一周しても比べられる。
pub(super) fn epoch_after(a: u16, b: u16) -> bool {
    let d = a.wrapping_sub(b);
    d != 0 && d < 0x8000
}

/// 中継役が子へ配信するときに使う鍵と送信者`Sender::SpectateHost`の通し番号。
/// 同じ子が同じ中継役へ入り直すと同じ鍵になる。通し番号を0に戻すと暗号のnonceが重なる。そのため鍵と通し番号を一緒に持ち、続きから使う。
/// 2か所で使われないように複製できない型にした。中継の配信側（[`SpectateHost::relay_with_capacity`]）へ1回だけ渡す。
pub struct RelayKey {
    eph: Ephemeral,
    seq: Seq,
    cookie_key: [u8; 32],
}

impl RelayKey {
    /// シード（呼び出し側がOSの乱数で生成する）から作る。X25519を1回計算する。
    pub fn new(seed: &KeySeed) -> Self {
        Self {
            eph: Ephemeral::from_seed(seed),
            seq: Seq::new(),
            cookie_key: cookie_key(seed),
        }
    }

    /// JOINに載せる中継用の公開鍵。
    pub fn public(&self) -> [u8; PUBLIC_LEN] {
        self.eph.public()
    }
}

/// ホストが中継役へ回した子1人分の記録。
/// 中継役が依頼を受け取った後も残す。子が戻ってきたときにnonceと公開鍵で見分け、中継役の子孫として数えていた分と入れ替えるため。
/// 消すのは子が戻ったときと、中継役を外して`RESERVE_MS`経ったとき。表が埋まったときも古いものから消す。
#[derive(Debug, Clone, Copy)]
pub(super) struct Intro {
    child: Joiner,
    /// 子のJOINのepoch。紹介に載せる。子は紹介を受けると1進めて中継役へJOINする。
    epoch: u16,
    relay_at: usize,
    relay_nonce: u64,
    no: u16,
    start: u32,
    cands: Candidates,
    at: u32,
    admit_at: u32,
    /// 観戦者の人数に数えるかどうか。中継役が依頼を受け取ると中継役の子孫の数の方で数える。
    counted: bool,
    /// 中継役が依頼を受け取ったかどうか。受け取るまでは`counted`がfalseになっても依頼を再送する。中継役は依頼を番号の順にしか受けないため。
    admitted: bool,
    /// 子が別のepochでJOINしてきたかどうか。戻った子なので紹介は再送しない。
    child_moved: bool,
    /// 中継役を外したときに入れる。取り置きが切れる時刻。
    gone_until: Option<u32>,
    /// 入れ替え（直接の観戦者を中継役へ移す）の紹介かどうか。
    /// 移るまでは元の枠で人数に数える。中継役が依頼を受け取ったら元の枠を空ける。
    swap: bool,
    /// 子の送信元（`child.addr`）とは別のアドレスへ紹介を最後に再送した時刻。`JOIN_RESEND_MS`に1回まで。
    other_at: Option<u32>,
    /// 子の送信元へ紹介を最後に再送した時刻。`CHILD_RESEND_GAP_MS`に1回まで。
    child_at: Option<u32>,
}

/// 中継役の受け取りを待っている入れ替えの紹介かどうか（`ADMIT_TTL_MS`まで）。待っている間は中継役の空きを1つ使っているとみなし、次の入れ替えもしない。
fn swap_pending(x: &Intro, now: u32) -> bool {
    x.swap
        && !x.admitted
        && !x.child_moved
        && x.gone_until.is_none()
        && elapsed(now, x.at) < ADMIT_TTL_MS
}

/// 中継役へ回した子の控え。戻ってきたJOINに受け入れ枠を渡してよいかの判定に使う。
#[derive(Debug, Clone, Copy)]
pub(super) struct Kid {
    relay_nonce: u64,
    nonce: u64,
    public: [u8; PUBLIC_LEN],
    at: u32,
}

/// 外した中継役の子孫が戻ってくるまで空けておく受け入れ枠。
#[derive(Debug, Clone, Copy)]
pub(super) struct Reserve {
    relay_nonce: u64,
    count: u8,
    until: u32,
}

/// `now`が`until`より前かどうか。u32が一周しても比べられる。
pub(super) fn before(now: u32, until: u32) -> bool {
    let d = until.wrapping_sub(now);
    d != 0 && d <= u32::MAX / 2
}

/// 中継役の配信側だけが持つ状態。
pub(super) struct RelaySide {
    /// 受けた依頼と受けた時刻。子のJOINが来たら消す。
    admits: [Option<(SpectateAdmit, u32)>; ADMIT_QUEUE],
    /// 記録を1つでも積んだかどうか。
    started: bool,
    /// ホストから届いているかどうか（`tend_relay`が渡す）。
    upstream_ok: bool,
    /// 配信をやめたかどうか。観戦を終えたときにtrueにし、falseには戻さない。
    stopped: bool,
    /// `admits`の同じ添字の子へ送る穴あけの予定。
    punch: [PunchPlan; ADMIT_QUEUE],
}

pub(super) struct Tree {
    relay: Option<RelaySide>,
    /// ホストの紹介の表（`INTRO_CAP`枠）。中継役では空。
    intros: Vec<Option<Intro>>,
    reserves: [Option<Reserve>; RESERVE_CAP],
    /// 外したか黙った中継役の子孫へホストが送る穴あけの予定（`INTRO_CAP`枠）。中継役では空。
    punch: Vec<PunchPlan>,
    /// 中継役へ回した子の控え（`KIDS_CAP`枠）。中継役では空。
    kids: Vec<Option<Kid>>,
}

impl Tree {
    pub(super) fn host() -> Tree {
        Tree {
            relay: None,
            intros: vec![None; INTRO_CAP],
            reserves: [None; RESERVE_CAP],
            punch: vec![PunchPlan::none(); INTRO_CAP],
            kids: vec![None; KIDS_CAP],
        }
    }

    fn relay() -> Tree {
        Tree {
            relay: Some(RelaySide {
                admits: [None; ADMIT_QUEUE],
                started: false,
                upstream_ok: true,
                stopped: false,
                punch: [PunchPlan::none(); ADMIT_QUEUE],
            }),
            intros: Vec::new(),
            reserves: [None; RESERVE_CAP],
            punch: Vec::new(),
            kids: Vec::new(),
        }
    }

    /// 中継役`relay_nonce`へ子を回したことを記録する。同じ組み合わせがあれば時刻だけ更新する。
    fn note_kid(&mut self, relay_nonce: u64, nonce: u64, public: &[u8; PUBLIC_LEN], now: u32) {
        let same =
            |k: &Kid| k.relay_nonce == relay_nonce && k.nonce == nonce && k.public == *public;
        let at = self
            .kids
            .iter()
            .position(|k| k.as_ref().is_some_and(same))
            .or_else(|| self.kids.iter().position(Option::is_none))
            .or_else(|| {
                (0..self.kids.len()).max_by_key(|&i| {
                    self.kids
                        .get(i)
                        .copied()
                        .flatten()
                        .map_or(0, |k| elapsed(now, k.at))
                })
            });
        if let Some(slot) = at.and_then(|i| self.kids.get_mut(i)) {
            *slot = Some(Kid {
                relay_nonce,
                nonce,
                public: *public,
                at: now,
            });
        }
    }

    /// 中継役`relay_nonce`へ回した子かどうか。
    fn is_kid(&self, relay_nonce: u64, j: &SpectateJoin) -> bool {
        self.kids
            .iter()
            .flatten()
            .any(|k| k.relay_nonce == relay_nonce && k.nonce == j.nonce && k.public == j.public)
    }

    /// 受け入れ枠を使った子の控えを消す。同じ子が枠を2回使うのを防ぐ。
    fn forget_kid(&mut self, relay_nonce: u64, nonce: u64, public: &[u8; PUBLIC_LEN]) {
        for k in self.kids.iter_mut() {
            if k.is_some_and(|k| {
                k.relay_nonce == relay_nonce && k.nonce == nonce && k.public == *public
            }) {
                *k = None;
            }
        }
    }

    /// `from`への穴あけを止める。`from`からJOINが届いたのでもう通信できている。
    pub(super) fn stop_punch(&mut self, from: SocketAddr) {
        let relay = self.relay.iter_mut().flat_map(|r| r.punch.iter_mut());
        for p in relay.chain(self.punch.iter_mut()) {
            p.stop_for(from);
        }
    }

    pub(super) fn is_relay(&self) -> bool {
        self.relay.is_some()
    }
}

/// 新しくJOINした観戦者を受け入れられるかどうか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Room {
    Free,
    /// 中継役から戻ってきた子。前に数えていた分（`BackSlot`）と入れ替えるので満員でも受け入れる。
    Back(BackSlot),
    Full,
}

/// 戻ってきた子の分を前にどこで数えていたか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BackSlot {
    /// 紹介の表の添字。表に子の記録が残っていた。
    Placement(usize),
    /// 中継役の枠の添字。中継役のACKで先に子孫の数が減っていた（前払い）。
    Prepaid(usize),
    /// 取り置きの添字。子のいた中継役はもう外した。
    Reserve(usize),
    /// 中継役の枠の添字。中継役が黙っていてまだ子孫として数えている。
    Quiet(usize),
}

/// `addr`への穴あけを始める。空いた予定がなければ最も送り進んだものを上書きする。
fn start_punch(plans: &mut [PunchPlan], addr: SocketAddr, now: u32) {
    let mut c = Candidates::EMPTY;
    if let Ok(x) = Candidate::guess(addr) {
        let _ = c.push(x);
    }
    let at = plans.iter().position(PunchPlan::is_done).or_else(|| {
        (0..plans.len()).max_by_key(|&i| plans.get(i).map_or(0, PunchPlan::rounds_sent))
    });
    if let Some(p) = at.and_then(|i| plans.get_mut(i)) {
        *p = PunchPlan::new(&c, now);
    }
}

/// 時刻の来た穴あけを送る。戻り値は送った通数。
fn poll_punch<O: Outlet>(plans: &mut [PunchPlan], now: u32, out: &mut O) -> u64 {
    plans.iter_mut().map(|p| p.poll(now, out) as u64).sum()
}

/// 中継役のACKに載っている子孫の数を反映する。
/// 子がホストへ戻るとき、ホストには子のJOINと子孫の数が減った中継役のACKが届く。どちらが先に着くかは決まっていない。
/// 同じ子を2回引かないように先に着いた方を覚えておいて後の方と打ち消し合わせる。
/// - JOINが先: `owed`に1足す（`owe`）。次に数が減ったときに`owed`から引く
/// - ACKが先: 減った数を`prepaid`（前払い）に`PREPAID_MS`の間持つ。JOINが来たらそこから引く
pub(super) fn settle_relay(
    w: &mut Watching,
    relay: RelayState,
    admit_ack: u16,
    now: u32,
    counts: &mut HostCounts,
) {
    if relay.descendants > RELAY_CHILDREN {
        counts.descendants_clamped += 1;
    }
    let (old, new) = (counted(&w.relay), counted(&relay));
    if new < old {
        let drop = old - new;
        let paid = drop.min(w.owed);
        w.owed -= paid;
        if drop > paid {
            w.prepaid = (prepaid(w, now) + drop - paid).min(RELAY_CHILDREN);
            w.prepaid_until = now.wrapping_add(PREPAID_MS);
        }
    } else if new > old {
        // 順が入れ替わって届いた古いACKで減ったように見えた分は次のACKで元に戻る。
        w.prepaid = prepaid(w, now).saturating_sub(new - old);
    }
    w.relay = relay;
    w.admit_ack = admit_ack;
    // 外された中継役が入り直したときはその観戦者が最後に受け取った番号の続きから依頼を出す。
    w.admit_next = w.admit_next.max(admit_ack);
}

/// ACKの子孫の数。`RELAY_CHILDREN`を越える偽りの値は切り詰める。
fn counted(r: &RelayState) -> u8 {
    r.descendants.min(RELAY_CHILDREN)
}

/// 人数に数える子孫の数。もうホストに戻った分（`owed`）は直接の観戦者として数えるので引く。
fn descendants(w: &Watching) -> u8 {
    counted(&w.relay).saturating_sub(w.owed)
}

/// 期限の切れていない前払いの数。
fn prepaid(w: &Watching, now: u32) -> u8 {
    if before(now, w.prepaid_until) {
        w.prepaid
    } else {
        0
    }
}

/// 中継役`w`の子が1人ホストへ戻って入り直したことを反映する。
/// 前払いがあればそこから引き、なければ`owed`に足す。`owed`は中継役が数えている子孫の数を越えない。
fn owe(w: &mut Watching, now: u32) {
    if prepaid(w, now) > 0 {
        w.prepaid -= 1;
    } else {
        w.owed = w.owed.saturating_add(1).min(counted(&w.relay));
    }
}

/// 紹介と依頼に載せる相手の候補。相手がJOINに載せた候補とホストに見えた相手の送信元`seen`。
/// loopbackとLANのアドレスは相手と受け手（`other_seen`）の公開アドレスが同じときだけ載せる。公開アドレスはホストに見えた送信元のIP。
/// 区分は候補の種類でなくアドレスで判定する。種類はJOINの送信者が自由に書ける。
fn tree_cands(own: &Candidates, seen: SocketAddr, other_seen: SocketAddr) -> Candidates {
    let same_public = seen.ip() == other_seen.ip();
    let mut c = Candidates::EMPTY;
    if let Ok(x) = Candidate::guess(seen) {
        let _ = c.push(x);
    }
    for x in own.as_slice() {
        if same_public || reach(x.addr.ip()) == Some(Scope::Internet) {
            let _ = c.push(*x);
        }
    }
    c
}

/// 候補のうちアドレスの区分（`guard::reach`）が`floor`以上のもの。
fn reach_at_least(c: &Candidates, floor: Scope) -> Candidates {
    let mut out = Candidates::EMPTY;
    for x in c.as_slice() {
        if reach(x.addr.ip()).is_some_and(|r| r >= floor) {
            let _ = out.push(*x);
        }
    }
    out
}

/// 候補の区分のうちいちばん広いもの（候補がなければloopback）。
fn widest(c: &Candidates) -> Scope {
    c.as_slice()
        .iter()
        .filter_map(|x| reach(x.addr.ip()))
        .max()
        .unwrap_or(Scope::Loopback)
}

impl SpectateHost {
    /// 中継役の配信側を作る。確保するのはここだけ。`cap`はリングバッファに入る記録の数。
    /// `session_id`と`secret`は観戦用のコードのものを渡す。子のJOINのタグを検証するのに使う。
    pub fn relay_with_capacity(session_id: u32, secret: Secret, key: RelayKey, cap: usize) -> Self {
        Self::build(
            session_id,
            &secret,
            key.eph,
            key.seq,
            key.cookie_key,
            cap,
            Tree::relay(),
        )
    }

    /// 中継役の配信側かどうか。
    pub fn is_relay(&self) -> bool {
        self.tree.is_relay()
    }

    /// 送信元`addr`の観戦者の上りの見積もり（B/s）を入れる。中継役を選ぶのに使う。
    pub fn note_uplink(&mut self, addr: SocketAddr, bps: u32) {
        for w in self.slots.iter_mut().flatten().filter(|w| w.addr == addr) {
            w.uplink = bps;
        }
    }

    /// 送信元`addr`の観戦者を中継役に選んでいるかどうか。
    pub fn is_relay_of(&self, addr: SocketAddr) -> bool {
        self.watching(addr).is_some_and(|w| w.relay_role)
    }

    /// 観戦者の人数に数えている紹介の数。
    pub fn pending_intros(&self) -> usize {
        self.tree
            .intros
            .iter()
            .flatten()
            .filter(|i| i.counted)
            .count()
    }

    /// 戻ってくる子のために空けている受け入れ枠の数。取り置きと前払いの合計。
    pub fn reserved(&self, now: u32) -> usize {
        let removed: usize = self
            .tree
            .reserves
            .iter()
            .flatten()
            .filter(|r| before(now, r.until))
            .map(|r| usize::from(r.count))
            .sum();
        let prepaid: usize = self.reps().map(|(_, w)| usize::from(prepaid(w, now))).sum();
        removed + prepaid
    }

    /// 中継役の配信側の状態。この観戦者がホストへ返すACKに載せる。ホストでは「紹介しないで」を返す。
    pub fn relay_state(&self) -> RelayState {
        match &self.tree.relay {
            Some(side) => RelayState {
                descendants: (self.direct_count() + side.admits.iter().flatten().count())
                    .min(usize::from(RelayState::MAX_DESCENDANTS))
                    as u8,
                no_intro: side.stopped || !side.upstream_ok,
            },
            None => RelayState::NO_INTRO,
        }
    }

    /// 中継役: ホストから受けた記録を同じ番号で積む。戻り値: 積んだかどうか。
    /// - `idx`が次の番号より先: 自分がホストに飛ばされた。持っている記録を捨てて`idx`から積み直す。続きがなくなった子は次の`poll`がREHOMEで戻す
    /// - `idx`が次の番号より前: もう過ぎた番号なので捨てる
    pub fn push_at(&mut self, idx: u32, rec: Record) -> bool {
        let Some(side) = self.tree.relay.as_mut() else {
            return false;
        };
        if side.stopped || idx == u32::MAX {
            return false;
        }
        if !side.started || idx > self.next {
            if side.started {
                self.counts.relay_jumps += 1;
            }
            side.started = true;
            self.head = idx;
            self.next = idx;
        }
        if idx < self.next {
            return false;
        }
        let cap = self.ring.len();
        if (self.next - self.head) as usize >= cap {
            self.head += 1;
        }
        if let Some(slot) = self.ring.get_mut(idx as usize % cap) {
            *slot = rec;
        }
        self.next = idx + 1;
        self.counts.pushed += 1;
        true
    }

    /// 中継役: 受け入れの依頼を覚えて子への穴あけを始める。戻り値: 受けたかどうか。
    /// 子は依頼の分も含めて`RELAY_CHILDREN`人まで。同じ子の依頼がまた来たら受けたことにする。
    pub fn admit(&mut self, a: SpectateAdmit, now: u32) -> bool {
        let children = self.direct_count();
        let Some(side) = self.tree.relay.as_mut() else {
            return false;
        };
        if side.stopped || !side.upstream_ok {
            return false;
        }
        let same =
            |x: &SpectateAdmit| x.nonce == a.nonce && x.epoch == a.epoch && x.public == a.public;
        if side.admits.iter().flatten().any(|(x, _)| same(x)) {
            return true;
        }
        if children + side.admits.iter().flatten().count() >= usize::from(RELAY_CHILDREN) {
            return false;
        }
        let at = side.admits.iter().position(Option::is_none);
        match at.and_then(|i| Some((side.admits.get_mut(i)?, side.punch.get_mut(i)?))) {
            Some((free, plan)) => {
                *free = Some((a, now));
                *plan = PunchPlan::new(&a.candidates, now);
                true
            }
            None => false,
        }
    }

    /// 中継役: 子を全員REHOMEで元のホストへ戻し、覚えている依頼を捨てる。この後も新しい依頼は受けられる。
    pub fn rehome_children<O: Outlet>(&mut self, out: &mut O) {
        self.rehome_where(|_| true, out);
        if let Some(side) = self.tree.relay.as_mut() {
            side.admits = [None; ADMIT_QUEUE];
            side.punch = [PunchPlan::none(); ADMIT_QUEUE];
        }
    }

    /// `gone`がtrueを返す子へREHOMEを送って枠を空ける。
    fn rehome_where<O: Outlet>(&mut self, gone: impl Fn(&Watching) -> bool, out: &mut O) {
        for slot in self.slots.iter_mut() {
            if let Some(w) = slot.as_ref()
                && gone(w)
            {
                emit_sealed(
                    &w.keys,
                    Sender::SpectateHost,
                    &self.seq,
                    self.session_id,
                    w.addr,
                    &Message::SpectateRehome,
                    out,
                );
                self.counts.rehomes_sent += 1;
                *slot = None;
            }
        }
    }

    /// 中継役: 観戦を終えるときに配信をやめる。子をREHOMEで戻す。もう再開しない。
    pub fn stop_relay<O: Outlet>(&mut self, out: &mut O) {
        self.rehome_children(out);
        if let Some(side) = self.tree.relay.as_mut() {
            side.stopped = true;
        }
    }

    /// 中継役: ホストから届いているかどうかを渡す。届かなくなったら子をREHOMEで戻す。
    /// 戻さないと中継役の生存確認（ping）だけが届き続け、子は記録が止まったことに気づかない。
    fn set_upstream<O: Outlet>(&mut self, ok: bool, out: &mut O) {
        let Some(side) = self.tree.relay.as_mut() else {
            return;
        };
        let was = side.upstream_ok;
        side.upstream_ok = ok;
        if was && !ok {
            self.rehome_children(out);
        }
    }

    /// 中継役が番号`idx`から子へ配信を始めてよいかどうか。
    /// 持っている範囲と、その終わりから`SEND_WINDOW`先までならよい。ホストから届いていてもまだ積んでいない記録があるため。
    /// 1つも積んでいなければいつもtrue。ホストは中継役のackまでの番号しか頼まないため。
    /// それでも最初に積んだ番号の方が先だったときは`poll`が子をREHOMEで戻す。
    fn relay_has(&self, idx: u32) -> bool {
        let Some(side) = self.tree.relay.as_ref() else {
            return false;
        };
        !side.started || (self.head <= idx && idx <= self.next.saturating_add(SEND_WINDOW))
    }

    /// 中継役: 子のJOINを処理する。依頼にある子（nonce・epoch・公開鍵が一致）だけを受け入れる。
    /// 子が載せた続きの番号から配信する。それを持っていなければ依頼に書かれた番号から始める。
    /// どちらも持っていなければREHOMEを返す。途中から始めると子の記録が抜けるため。
    /// 同じ子がIPv4とIPv6の両方からJOINすると2つ目の枠を作る。2つ目は1つ目と同じ番号から配信する。
    pub(super) fn relay_join<O: Outlet>(
        &mut self,
        from: SocketAddr,
        j: &SpectateJoin,
        known: Option<usize>,
        now: u32,
        out: &mut O,
    ) -> Result<HostEvent, DropReason> {
        let Some(side) = self.tree.relay.as_ref() else {
            return Err(DropReason::Unexpected);
        };
        if side.stopped || !side.upstream_ok {
            return Err(DropReason::NotAdmitted);
        }
        let admit = side.admits.iter().position(|a| {
            a.as_ref().is_some_and(|(a, _)| {
                a.nonce == j.nonce && a.epoch == j.tree.epoch && a.public == j.public
            })
        });
        let admitted = admit
            .and_then(|i| side.admits.get(i).copied().flatten())
            .map(|(a, _)| a);
        let same = |w: &&Watching| w.addr != from && w.nonce == j.nonce && w.public == j.public;
        // もう片方の経路の枠に最近ACKが返っていれば（`REJOIN_MS`以内）子はそちらの経路を選んでいる。2つ目の枠は作らない（ホストの`twin_is_live`と同じ）。
        // JOINは誰でも再送できるのでACKで判定する。
        let twin_live = self
            .slots
            .iter()
            .flatten()
            .any(|w| same(&w) && acked_recently(w, now));
        let twin_ack = self.slots.iter().flatten().find(|w| same(w)).map(|w| w.ack);
        let start = match (admitted, twin_ack) {
            (Some(a), _) => j
                .tree
                .resume_from
                .filter(|&r| self.relay_has(r))
                .or(Some(a.start).filter(|&s| self.relay_has(s))),
            (None, Some(t)) if known.is_none() && !twin_live => Some(t),
            _ => {
                if known.is_none() && twin_ack.is_some() {
                    self.counts.twin_refused += 1;
                }
                return Err(DropReason::NotAdmitted);
            }
        };
        // この送信元の枠は作り直すので数えない。ほかの経路の枠だけで上限なら断る。
        if self.slots.iter().flatten().filter(|w| same(w)).count() >= SLOTS_PER_IDENTITY {
            self.counts.twin_refused += 1;
            return Err(DropReason::NotAdmitted);
        }
        if self.hold_known(known, now) {
            return Ok(HostEvent::Throttled);
        }
        let keys = match self.join_keys(&j.public, now) {
            Ok(k) => k,
            Err(r) => return r,
        };
        if let Some(side) = self.tree.relay.as_mut()
            && let Some(i) = admit
            && let (Some(a), Some(plan)) = (side.admits.get_mut(i), side.punch.get_mut(i))
        {
            *a = None;
            *plan = PunchPlan::none();
        }
        let Some(start) = start else {
            emit_sealed(
                &keys,
                Sender::SpectateHost,
                &self.seq,
                self.session_id,
                from,
                &Message::SpectateRehome,
                out,
            );
            self.counts.rehomes_sent += 1;
            return Ok(HostEvent::Rehomed);
        };
        let cookie = self.next_cookie();
        let fresh = Self::fresh(Joiner::new(from, j, keys), j, start, cookie, now);
        let slot = match known {
            Some(i) => self.slots.get_mut(i),
            None => self.slots.iter_mut().find(|w| w.is_none()),
        };
        let Some(slot) = slot else {
            return Err(DropReason::NotAdmitted);
        };
        *slot = Some(fresh);
        if admitted.is_some() {
            self.counts.joined += 1;
        }
        Ok(HostEvent::Joined)
    }

    /// 中継役の子孫と、人数に数えている紹介の数。`spectator_count`のうち直接の観戦者でない分。
    pub(super) fn tree_count(&self) -> usize {
        let descendants: usize = self.reps().map(|(_, w)| usize::from(descendants(w))).sum();
        descendants + self.pending_intros()
    }

    /// JOINしてきた観戦者を受け入れられるかどうか。
    /// 中継役から戻ってきた子は前に数えていた分と入れ替えるので満員でも受け入れる。次の順に探す:
    /// 1. 紹介の表にある子（nonceと公開鍵が一致）
    /// 2. 表から消えた子。続きの番号があり、親を替えたことがあり、子を持たないJOINだけ。前払い → 取り置き → 黙っている中継役の子孫の順に探す
    ///
    /// 新しい観戦者は取り置きと前払いも数に入れて満員かどうかを決める。
    pub(super) fn room(&self, j: &SpectateJoin, now: u32) -> Room {
        let placed = self
            .tree
            .intros
            .iter()
            .enumerate()
            .filter_map(|(i, x)| x.as_ref().map(|x| (i, x)))
            .filter(|(_, x)| {
                x.child_moved && x.child.nonce == j.nonce && x.child.public == j.public
            })
            .max_by_key(|(_, x)| x.at);
        if let Some((i, _)) = placed {
            return Room::Back(BackSlot::Placement(i));
        }
        // JOINの木のフィールドは送信者が自由に書ける。その中継役へ回した記録（`kids`）のある子にだけ枠を渡す。
        let t = &j.tree;
        if t.resume_from.is_some() && t.epoch != 0 && !t.has_children {
            let kid = |relay_nonce: u64| self.tree.is_kid(relay_nonce, j);
            if let Some((i, _)) = self
                .reps()
                .find(|(_, w)| prepaid(w, now) > 0 && kid(w.nonce))
            {
                return Room::Back(BackSlot::Prepaid(i));
            }
            if let Some(i) = self.tree.reserves.iter().position(|r| {
                r.is_some_and(|r| r.count > 0 && before(now, r.until) && kid(r.relay_nonce))
            }) {
                return Room::Back(BackSlot::Reserve(i));
            }
            if let Some((i, _)) = self.reps().find(|(_, w)| {
                elapsed(now, w.last_ack_at) > RELAY_QUIET_MS && descendants(w) > 0 && kid(w.nonce)
            }) {
                return Room::Back(BackSlot::Quiet(i));
            }
        }
        if self.spectator_count() + self.reserved(now) < MAX_SPECTATORS {
            Room::Free
        } else {
            Room::Full
        }
    }

    /// 戻った子がいた中継役のnonce。戻った子でなければ`None`。
    pub(super) fn came_from(&self, room: Room) -> Option<u64> {
        let Room::Back(back) = room else {
            return None;
        };
        match back {
            BackSlot::Placement(i) => self
                .tree
                .intros
                .get(i)
                .copied()
                .flatten()
                .map(|x| x.relay_nonce),
            BackSlot::Prepaid(i) | BackSlot::Quiet(i) => {
                self.slots.get(i).and_then(Option::as_ref).map(|w| w.nonce)
            }
            BackSlot::Reserve(i) => self
                .tree
                .reserves
                .get(i)
                .copied()
                .flatten()
                .map(|r| r.relay_nonce),
        }
    }

    /// 戻った子を受け入れたときに前に数えていた分を1つ減らす。
    pub(super) fn take_room(
        &mut self,
        room: Room,
        nonce: u64,
        public: &[u8; PUBLIC_LEN],
        now: u32,
    ) {
        let Room::Back(back) = room else {
            return;
        };
        if let Some(r) = self.came_from(room) {
            self.tree.forget_kid(r, nonce, public);
        }
        self.counts.reserved_used += 1;
        match back {
            BackSlot::Placement(i) => self.take_placement(i, now),
            BackSlot::Prepaid(i) => {
                if let Some(w) = self.slots.get_mut(i).and_then(Option::as_mut) {
                    w.prepaid = w.prepaid.saturating_sub(1);
                }
            }
            BackSlot::Reserve(i) => self.take_reserve(None, Some(i), now),
            BackSlot::Quiet(i) => {
                if let Some(w) = self.slots.get_mut(i).and_then(Option::as_mut) {
                    owe(w, now);
                }
            }
        }
    }

    /// 紹介の表の`i`番目の子が戻ったときに数えていた分を1つ減らす。
    /// - 中継役を外した後: 取り置きから引く
    /// - 中継役が依頼を受け取っている: その子孫の数から引く
    /// - まだ受け取っていない: ここでは引かず、受け取ったときに引く（`drop_admitted`）
    ///
    /// 同じ子の古い記録で中継役が受け取り済みのものも消す。その中継役はやがて子を外し、そのときに前払いで数え直す。
    fn take_placement(&mut self, i: usize, now: u32) {
        let Some(x) = self.tree.intros.get(i).copied().flatten() else {
            return;
        };
        for (k, y) in self.tree.intros.iter_mut().enumerate() {
            if k != i
                && y.is_some_and(|y| {
                    y.admitted && y.child.nonce == x.child.nonce && y.child.public == x.child.public
                })
            {
                *y = None;
            }
        }
        if x.gone_until.is_some() {
            if let Some(slot) = self.tree.intros.get_mut(i) {
                *slot = None;
            }
            self.take_reserve(Some(x.relay_nonce), None, now);
        } else if x.admitted {
            if let Some(slot) = self.tree.intros.get_mut(i) {
                *slot = None;
            }
            if let Some(w) = self
                .slots
                .get_mut(x.relay_at)
                .and_then(Option::as_mut)
                .filter(|w| w.nonce == x.relay_nonce)
            {
                owe(w, now);
            }
        }
    }

    /// 取り置きを1つ使う。添字`at` → 中継役`nonce`のもの → 期限内のどれかの順に探す。
    fn take_reserve(&mut self, nonce: Option<u64>, at: Option<usize>, now: u32) {
        let pick = at
            .filter(|&i| {
                self.tree
                    .reserves
                    .get(i)
                    .is_some_and(|r| r.is_some_and(|r| before(now, r.until)))
            })
            .or_else(|| {
                self.tree.reserves.iter().position(|r| {
                    r.is_some_and(|r| Some(r.relay_nonce) == nonce && before(now, r.until))
                })
            })
            .or_else(|| {
                self.tree
                    .reserves
                    .iter()
                    .position(|r| r.is_some_and(|r| r.count > 0 && before(now, r.until)))
            });
        if let Some(r) = pick.and_then(|i| self.tree.reserves.get_mut(i)) {
            if let Some(v) = r.as_mut() {
                v.count = v.count.saturating_sub(1);
            }
            if r.is_some_and(|v| v.count == 0) {
                *r = None;
            }
        }
    }

    /// 枠`i`を空ける（観戦者がBYEを送ったか黙ったとき）。
    /// 中継役だったときは子孫・前払い・人数に数えている紹介の合計を`RESERVE_MS`の間取り置く。戻ってくる子への穴あけも始める。
    /// 取り置きの表が埋まっていれば最も新しい取り置きに足す。捨てると満員のときに子が戻れない。
    pub(super) fn release(&mut self, i: usize, now: u32) {
        let Some(slot) = self.slots.get_mut(i) else {
            return;
        };
        let Some((nonce, held)) = slot
            .as_ref()
            .map(|w| (w.nonce, descendants(w) + prepaid(w, now)))
        else {
            return;
        };
        *slot = None;
        if self.tree.is_relay() {
            return;
        }
        let until = now.wrapping_add(RESERVE_MS);
        let mut held = usize::from(held);
        let Tree { intros, punch, .. } = &mut self.tree;
        for x in intros.iter_mut().flatten() {
            if x.relay_at == i && x.relay_nonce == nonce && x.gone_until.is_none() {
                if x.counted {
                    held += 1;
                }
                if !x.child_moved {
                    start_punch(punch, x.child.addr, now);
                }
                x.counted = false;
                x.gone_until = Some(until);
            }
        }
        if held == 0 {
            return;
        }
        let held = held.min(MAX_SPECTATORS) as u8;
        let free = self
            .tree
            .reserves
            .iter()
            .position(|r| r.is_none_or(|x| !before(now, x.until)));
        match free {
            Some(k) => {
                if let Some(r) = self.tree.reserves.get_mut(k) {
                    *r = Some(Reserve {
                        relay_nonce: nonce,
                        count: held,
                        until,
                    });
                }
            }
            None => {
                let newest = self
                    .tree
                    .reserves
                    .iter_mut()
                    .flatten()
                    .max_by_key(|r| r.until.wrapping_sub(now));
                if let Some(r) = newest {
                    r.count = r.count.saturating_add(held).min(MAX_SPECTATORS as u8);
                    r.until = until;
                }
            }
        }
    }

    /// 紹介した子からまたJOINが来たときの処理。`None`なら呼び手が新しいJOINとして扱う。
    /// - epochが同じで`ADMIT_TTL_MS`以内: 紹介が届いていない。鍵の計算をせずに紹介を再送する
    /// - epochが違う・期限を過ぎた・中継役を外したのどれか: 子が戻ってきた。人数に数えるのをやめて`None`を返す（受け入れ枠は`room`が入れ替える）
    ///
    /// 中継役が依頼を受け取った後も再送する。再送しないと子を直接受け入れることになり、中継役は来ない子を期限まで数えてしまう。
    /// JOINは誰でも送信元を偽って再送できるので再送の間隔に下限を付ける。
    /// 子の送信元へは`CHILD_RESEND_GAP_MS`に1回、それ以外（子のもう1つの経路など）へは`JOIN_RESEND_MS`に1回まで。
    pub(super) fn intro_rejoin<O: Outlet>(
        &mut self,
        from: SocketAddr,
        j: &SpectateJoin,
        now: u32,
        out: &mut O,
    ) -> Option<HostEvent> {
        let at = self.tree.intros.iter().position(|x| {
            x.is_some_and(|x| {
                !x.child_moved && x.child.nonce == j.nonce && x.child.public == j.public
            })
        })?;
        let intro = self.tree.intros.get_mut(at).and_then(Option::as_mut)?;
        if intro.gone_until.is_some()
            || intro.epoch != j.tree.epoch
            || elapsed(now, intro.at) >= ADMIT_TTL_MS
        {
            intro.child_moved = true;
            intro.counted = false;
            return None;
        }
        let (last, gap) = if from == intro.child.addr {
            (&mut intro.child_at, CHILD_RESEND_GAP_MS)
        } else {
            (&mut intro.other_at, JOIN_RESEND_MS)
        };
        if last.is_some_and(|t| elapsed(now, t) < gap) {
            self.counts.join_throttled += 1;
            return Some(HostEvent::Throttled);
        }
        *last = Some(now);
        let intro = *intro;
        let relay = self
            .slots
            .get(intro.relay_at)
            .and_then(Option::as_ref)
            .filter(|w| w.nonce == intro.relay_nonce)?;
        let msg = Message::SpectateIntro(SpectateIntro {
            nonce: intro.child.nonce,
            epoch: intro.epoch,
            relay_public: relay.tree.relay_public?,
            relay: tree_cands(&relay.tree.candidates, relay.addr, from),
        });
        emit_sealed(
            &intro.child.keys,
            Sender::SpectateHost,
            &self.seq,
            self.session_id,
            from,
            &msg,
            out,
        );
        self.counts.intro_resends += 1;
        Some(HostEvent::Introduced)
    }

    /// 中継役にできる直接の観戦者かどうか。次の全部を満たすとき:
    /// - ACKを返していて中継を許可している（中継用の公開鍵を載せている）
    /// - ほかの観戦者からの通信が届く種類のネットワークにいる
    /// - 上りが`RELAY_MIN_BPS`以上
    /// - ACKで「紹介しないで」と言っていない
    pub(super) fn fit_for_relay(w: &Watching) -> bool {
        w.acked
            && w.tree.relay_public.is_some()
            && w.tree.nat.reachable() == Some(true)
            && w.uplink >= RELAY_MIN_BPS
            && !w.relay.no_intro
    }

    /// 中継役が`RELAYS`人に足りない分を、中継役にできる観戦者から上りの太い順に選ぶ。
    fn promote_relays(&mut self) {
        for _ in 0..RELAYS {
            let active = self.slots.iter().flatten().filter(|w| w.relay_role).count();
            if active >= RELAYS {
                return;
            }
            let mut best: Option<(usize, u32)> = None;
            for (i, w) in self.reps() {
                if !w.relay_role && Self::fit_for_relay(w) && best.is_none_or(|(_, u)| w.uplink > u)
                {
                    best = Some((i, w.uplink));
                }
            }
            match best.and_then(|(i, _)| self.slots.get_mut(i).and_then(Option::as_mut)) {
                Some(w) => w.relay_role = true,
                None => return,
            }
        }
    }

    /// 中継役`i`がまだ受け取っていない紹介の数。人数に数えているものと、受け取り待ちの入れ替え。
    fn pending_for(&self, i: usize, nonce: u64, now: u32) -> u8 {
        self.tree
            .intros
            .iter()
            .flatten()
            .filter(|x| {
                (x.counted || swap_pending(x, now)) && x.relay_at == i && x.relay_nonce == nonce
            })
            .count() as u8
    }

    /// 新しい観戦者に紹介する中継役を選ぶ。`start`はその観戦者に最初に配信する記録の番号。
    /// 「直接だけ」の観戦者と子のいる観戦者には紹介しない。
    /// 次の全部を満たす中継役のうち上りの最も太い人を選ぶ:
    /// - 最後のACKから`RELAY_QUIET_MS`以内で「紹介しないで」と言っていない
    /// - 子孫と返事待ちの紹介の合計が`RELAY_CHILDREN`未満
    /// - `start`の記録を持っている（中継役の`base` ≤ `start` ≤ ホストが知っている中継役のack）
    /// - `avoid`（戻ってきた子が元いた中継役のnonce）でない。その中継役が抜けたBYEより子のJOINが先に着くことがある
    fn pick_relay(
        &mut self,
        tree: &JoinTree,
        start: u32,
        avoid: Option<u64>,
        now: u32,
    ) -> Option<usize> {
        if tree.direct_only || tree.has_children {
            return None;
        }
        self.promote_relays();
        let mut best: Option<(usize, u32)> = None;
        for (i, w) in self.reps() {
            let ok = w.relay_role
                && avoid != Some(w.nonce)
                && !w.relay.no_intro
                && w.tree.relay_public.is_some()
                && elapsed(now, w.last_ack_at) <= RELAY_QUIET_MS
                && counted(&w.relay) + self.pending_for(i, w.nonce, now) < RELAY_CHILDREN
                && w.base <= start
                && start <= w.ack;
            if ok && best.is_none_or(|(_, u)| w.uplink > u) {
                best = Some((i, w.uplink));
            }
        }
        best.map(|(i, _)| i)
    }

    /// 紹介の表の空き。なければ、中継役が受け取り済みで子がまだ戻っていないもののうち最も古い記録を消して空ける。
    /// 消した子は後で戻っても紹介の表では見分けられず、控え（`kids`）で見分ける。
    fn intro_slot(&mut self) -> Option<usize> {
        if let Some(i) = self.tree.intros.iter().position(Option::is_none) {
            return Some(i);
        }
        let (i, _) = self
            .tree
            .intros
            .iter()
            .enumerate()
            .filter_map(|(i, x)| x.as_ref().map(|x| (i, x)))
            .filter(|(_, x)| x.admitted && x.gone_until.is_none() && !x.child_moved)
            .min_by_key(|(_, x)| x.at)?;
        if let Some(x) = self.tree.intros.get_mut(i) {
            *x = None;
        }
        Some(i)
    }

    /// 中継役を選んで紹介する。戻り値: 紹介したかどうか。falseなら呼び手が直接受け入れる。
    pub(super) fn introduce<O: Outlet>(
        &mut self,
        child: Joiner,
        j: &SpectateJoin,
        start: u32,
        avoid: Option<u64>,
        now: u32,
        out: &mut O,
    ) -> bool {
        if self.tree.is_relay() {
            return false;
        }
        let Some(at) = self.pick_relay(&j.tree, start, avoid, now) else {
            return false;
        };
        if !self.send_intro(child, &j.tree, at, start, false, now, out) {
            return false;
        }
        self.counts.intros += 1;
        true
    }

    /// 子へ中継役`at`の紹介を送り、中継役へ受け入れの依頼を送り、紹介の表に入れる。
    /// 入れ替え（`swap`）なら人数に数えない。その観戦者はまだ直接の枠で数えているため。
    #[allow(clippy::too_many_arguments)] // 紹介の表の1行を作る値をそのまま受ける。
    fn send_intro<O: Outlet>(
        &mut self,
        child: Joiner,
        tree: &JoinTree,
        at: usize,
        start: u32,
        swap: bool,
        now: u32,
        out: &mut O,
    ) -> bool {
        let Some(free) = self.intro_slot() else {
            return false;
        };
        let Some(r) = self.slots.get_mut(at).and_then(Option::as_mut) else {
            return false;
        };
        let (Some(relay_public), Some(no)) = (r.tree.relay_public, r.admit_next.checked_add(1))
        else {
            return false;
        };
        r.admit_next = no;
        let intro = Intro {
            child,
            epoch: tree.epoch,
            relay_at: at,
            relay_nonce: r.nonce,
            no,
            start,
            cands: tree_cands(&tree.candidates, child.addr, r.addr),
            at: now,
            admit_at: now,
            counted: !swap,
            admitted: false,
            child_moved: false,
            gone_until: None,
            swap,
            other_at: None,
            child_at: None,
        };
        let to_child = Message::SpectateIntro(SpectateIntro {
            nonce: child.nonce,
            epoch: tree.epoch,
            relay_public,
            relay: tree_cands(&r.tree.candidates, r.addr, child.addr),
        });
        let (rkeys, raddr) = (r.keys, r.addr);
        emit_sealed(
            &child.keys,
            Sender::SpectateHost,
            &self.seq,
            self.session_id,
            child.addr,
            &to_child,
            out,
        );
        emit_sealed(
            &rkeys,
            Sender::SpectateHost,
            &self.seq,
            self.session_id,
            raddr,
            &admit_msg(&intro),
            out,
        );
        if let Some(slot) = self.tree.intros.get_mut(free) {
            *slot = Some(intro);
        }
        self.tree
            .note_kid(intro.relay_nonce, child.nonce, &child.public, now);
        true
    }

    /// マッチの切れ目なら始まったマッチの`Seg`の番号。
    /// 切れ目は`Seg`を積んでから最初の`Frame`か`End`を積むまで。名前と選択の記録は積んでいてもよい。
    fn cut_point(&self) -> Option<u32> {
        let seg = self.preamble_start.checked_sub(1)?;
        if seg < self.head || seg >= self.next {
            return None;
        }
        let rec = self.ring.get(seg as usize % self.ring.len())?;
        matches!(rec, Record::Seg { .. }).then_some(seg)
    }

    /// この観戦者への紹介が表にあるかどうか。戻ってきた子の記録は数えない。
    fn has_intro(&self, nonce: u64, public: &[u8; PUBLIC_LEN]) -> bool {
        self.tree
            .intros
            .iter()
            .flatten()
            .any(|x| !x.child_moved && x.child.nonce == nonce && x.child.public == *public)
    }

    /// 入れ替え。マッチの切れ目に直接の観戦者が`RELAYS`人を越えていれば1人を中継役の下へ移す。
    /// 前に移した人の依頼を中継役が受け取るか`ADMIT_TTL_MS`経つまで次の人は移さない。
    /// 枠の番号の小さい方から探す。次の人は移さない:
    /// - 中継役・中継役にできる人
    /// - 子がいる人・「直接だけ」の人
    /// - 上りを測っている途中の人
    /// - もう紹介が表にある人
    /// - 前のマッチの記録をまだ受け取り終えていない人（ackが切れ目の`Seg`より前）
    /// - `RELAY_QUIET_MS`黙っている人
    fn swap_leaves<O: Outlet>(&mut self, now: u32, out: &mut O) {
        let Some(seg) = self.cut_point() else {
            return;
        };
        if self.direct_count() <= RELAYS
            || self
                .tree
                .intros
                .iter()
                .flatten()
                .any(|x| swap_pending(x, now))
        {
            return;
        }
        let measuring = self.measuring();
        for i in 0..SLOT_CAP {
            if !self.is_representative(i) {
                continue;
            }
            let Some(w) = self.slots.get(i).and_then(Option::as_ref) else {
                continue;
            };
            let leaf = w.acked
                && !w.relay_role
                && !Self::fit_for_relay(w)
                && w.relay.descendants == 0
                && measuring != Some(w.addr)
                && w.ack >= seg
                && elapsed(now, w.last_ack_at) <= RELAY_QUIET_MS;
            if !leaf || self.has_intro(w.nonce, &w.public) {
                continue;
            }
            let child = Joiner {
                addr: w.addr,
                nonce: w.nonce,
                public: w.public,
                keys: w.keys,
            };
            let (tree, start, avoid) = (w.tree, w.ack, w.avoid_relay);
            let Some(at) = self.pick_relay(&tree, start, avoid, now) else {
                continue;
            };
            if self.send_intro(child, &tree, at, start, true, now, out) {
                self.counts.swaps += 1;
            }
            return;
        }
    }

    /// 中継役`i`が`upto`番までの依頼を受け取ったことを反映する。紹介の分は中継役の子孫の数で数えるようになる。
    /// - 子がもう戻ってきていた: 子孫の数から1引いて表から消す
    /// - 入れ替え: 移った観戦者の直接の枠を空ける
    pub(super) fn drop_admitted(&mut self, i: usize, nonce: u64, upto: u16, now: u32) {
        let Some(w) = self
            .slots
            .get_mut(i)
            .and_then(Option::as_mut)
            .filter(|w| w.nonce == nonce)
        else {
            return;
        };
        let mut moved = [None; INTRO_CAP];
        for (x, m) in self.tree.intros.iter_mut().zip(moved.iter_mut()) {
            if let Some(intro) = x.as_mut()
                && intro.relay_at == i
                && intro.relay_nonce == nonce
                && intro.gone_until.is_none()
                && !intro.admitted
                && intro.no <= upto
            {
                intro.admitted = true;
                intro.counted = false;
                if intro.child_moved {
                    owe(w, now);
                    *x = None;
                } else if intro.swap {
                    *m = Some((intro.child.nonce, intro.child.public));
                }
            }
        }
        for (nonce, public) in moved.into_iter().flatten() {
            for k in 0..SLOT_CAP {
                if self
                    .slots
                    .get(k)
                    .and_then(Option::as_ref)
                    .is_some_and(|v| v.nonce == nonce && v.public == public)
                {
                    self.release(k, now);
                    self.counts.swap_freed += 1;
                }
            }
        }
    }

    /// 直接の枠が残っている観戦者が、入れ替えで移った先の中継役から戻ってきたときの処理（epochの進んだJOIN）。
    /// 紹介の表に「戻った」と記録する。中継役が依頼を受け取っていれば数えていた分も減らす（`take_placement`）。
    pub(super) fn back_while_direct(&mut self, nonce: u64, public: &[u8; PUBLIC_LEN], now: u32) {
        for k in 0..INTRO_CAP {
            let Some(x) = self.tree.intros.get_mut(k).and_then(Option::as_mut) else {
                continue;
            };
            if x.child_moved || x.child.nonce != nonce || x.child.public != *public {
                continue;
            }
            x.child_moved = true;
            x.counted = false;
            if x.admitted {
                self.take_placement(k, now);
            }
        }
    }

    /// `RELAY_QUIET_MS`黙っている中継役の子孫へホストから穴あけを始める。
    /// 中継役が落ちると、子はホストのNATの穴が閉じた後にJOINを送ってくる。先に穴を開けて届くようにする。次にACKが来るまで1回だけ。
    fn punch_quiet_relays(&mut self, now: u32) {
        for (i, slot) in self.slots.iter_mut().enumerate() {
            let Some(w) = slot.as_mut() else {
                continue;
            };
            if !w.relay_role || w.quiet_punched || elapsed(now, w.last_ack_at) <= RELAY_QUIET_MS {
                continue;
            }
            w.quiet_punched = true;
            let Tree { intros, punch, .. } = &mut self.tree;
            for x in intros.iter().flatten() {
                if x.relay_at == i
                    && x.relay_nonce == w.nonce
                    && x.gone_until.is_none()
                    && !x.child_moved
                {
                    start_punch(punch, x.child.addr, now);
                }
            }
        }
    }

    /// `poll`の最初の処理。戻り値: 続けてよいかどうか。配信をやめた中継役ならfalse。
    /// - 中継役: 期限の切れた依頼を捨てる。穴あけを送る。続きを持っていない子を元のホストへ戻す
    /// - ホスト: 期限の切れた取り置きと紹介を片付ける。穴あけと依頼の再送を送る。入れ替えをする
    pub(super) fn tree_poll<O: Outlet>(&mut self, now: u32, out: &mut O) -> bool {
        if let Some(side) = self.tree.relay.as_mut() {
            if side.stopped {
                return false;
            }
            for (a, plan) in side.admits.iter_mut().zip(side.punch.iter_mut()) {
                if a.is_some_and(|(_, t)| elapsed(now, t) >= ADMIT_TTL_MS) {
                    *a = None;
                    *plan = PunchPlan::none();
                }
            }
            self.counts.punches_sent += poll_punch(&mut side.punch, now, out);
            // 自分がホストに飛ばされたかリングバッファからあふれて続きの記録がなくなった子を元のホストへ戻す。
            let head = self.head;
            self.rehome_where(|w| w.ack < head, out);
            return true;
        }
        for r in self.tree.reserves.iter_mut() {
            if r.is_some_and(|x| !before(now, x.until)) {
                *r = None;
            }
        }
        self.punch_quiet_relays(now);
        self.counts.punches_sent += poll_punch(&mut self.tree.punch, now, out);
        let mut admitted = [None; INTRO_CAP];
        for (k, x) in self.tree.intros.iter_mut().enumerate() {
            let Some(intro) = x.as_mut() else {
                continue;
            };
            if let Some(g) = intro.gone_until {
                if !before(now, g) {
                    *x = None;
                }
                continue;
            }
            let Some(relay) = self
                .slots
                .get(intro.relay_at)
                .and_then(Option::as_ref)
                .filter(|w| w.nonce == intro.relay_nonce)
            else {
                *x = None;
                continue;
            };
            if !intro.admitted && relay.admit_ack >= intro.no {
                // 中継役が受け取ったことはACKで分かっているが`drop_admitted`がまだ反映していない。下でまとめて反映する。
                if let Some(a) = admitted.get_mut(k) {
                    *a = Some((intro.relay_at, intro.relay_nonce, intro.no));
                }
                continue;
            }
            if intro.counted && elapsed(now, intro.at) >= ADMIT_TTL_MS {
                intro.counted = false;
                self.counts.intros_expired += 1;
            }
            if !intro.admitted && elapsed(now, intro.admit_at) >= relay.rtt.rto() {
                emit_sealed(
                    &relay.keys,
                    Sender::SpectateHost,
                    &self.seq,
                    self.session_id,
                    relay.addr,
                    &admit_msg(intro),
                    out,
                );
                intro.admit_at = now;
                self.counts.admit_resends += 1;
            }
        }
        for (i, nonce, no) in admitted.into_iter().flatten() {
            self.drop_admitted(i, nonce, no, now);
        }
        self.swap_leaves(now, out);
        true
    }
}

/// 紹介`intro`についての中継役への依頼。epochは子が紹介を受けて1進めた後の値。子はこの値で中継役へJOINする。
fn admit_msg(intro: &Intro) -> Message {
    Message::SpectateAdmit(SpectateAdmit {
        no: intro.no,
        start: intro.start,
        nonce: intro.child.nonce,
        epoch: intro.epoch.wrapping_add(1),
        public: intro.child.public,
        candidates: intro.cands,
    })
}

// ============================ 観戦者 ============================

/// 観戦者が親にしている中継役。
#[derive(Debug, Clone, Copy)]
pub(super) struct RelayParent {
    pub(super) cands: Candidates,
    pub(super) keys: DirKeys,
    /// 最初のSTREAMを送ってきた送信元。
    pub(super) addr: Option<SocketAddr>,
    /// 最後にSTREAMを受けた時刻。まだなら`None`。
    pub(super) heard: Option<u32>,
    /// 紹介を受けた時刻。
    pub(super) since: u32,
}

/// 観戦者の側の中継の木のカウンタ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TreeCounts {
    /// 紹介を受けて親を中継役に替えた数。
    pub intros_taken: u64,
    /// 受けなかった紹介。epochが違う・親がもう中継役・「直接だけ」・子がいる・紹介が多すぎる・使える候補がない・鍵を作れない。
    pub intros_ignored: u64,
    pub admits_taken: u64,
    /// 受けなかった依頼。番号が前の次でない・中継できない・空きがない。
    pub admits_ignored: u64,
    /// 開けなかったか種類の違う紹介・依頼・測定の依頼。元のホストのふりをした偽物など。
    pub control_dropped: u64,
    /// 中継役から受けたREHOMEの数。
    pub rehomes: u64,
    /// 紹介から`REJOIN_MS`経っても中継役からSTREAMが来ず、「直接だけ」になって戻った数。
    pub unreached: u64,
    /// 中継役のSTREAMが`REJOIN_MS`途切れて戻った数。
    pub parent_silent: u64,
    /// 始めた上りの測定の数。同じ番号のMEASUREの再送は数えない。
    pub measures_taken: u64,
    /// 受けなかった測定の数。中継できない・親が中継役・子がいる・前の測定から間がない。
    pub measures_ignored: u64,
    /// 送った測定のパケット（PAIR）の数。1ペアで2。
    pub pairs_sent: u64,
    /// CHECKの照合が合わず、中継役の下から「直接だけ」になって戻った数（[`Watcher::return_on_mismatch`]）。
    pub mismatch_returns: u64,
}

/// 観戦者の側の中継の木の状態。
pub(super) struct WatchTree {
    /// 親の中継役。`None`なら親は元のホスト。
    pub(super) parent: Option<RelayParent>,
    /// 今の親に替えた時刻。一度も替えていなければ`None`。
    parent_at: Option<u32>,
    pub(super) epoch: u16,
    relay_public: Option<[u8; PUBLIC_LEN]>,
    /// 自分の中継の配信側の状態（`set_relay_state`で受け取る）。
    relay_state: RelayState,
    own: Candidates,
    direct_only: bool,
    /// 最近`MAX_INTROS`回の紹介を受けた時刻（リングバッファ）。最も古いのは`counts.intros_taken % MAX_INTROS`の位置。
    intro_at: [u32; MAX_INTROS as usize],
    admits: [Option<SpectateAdmit>; ADMIT_QUEUE],
    /// 最後に受けた依頼の番号。ACKに載せてホストに知らせる。
    pub(super) admit_no: u16,
    pub(super) joined_once: bool,
    /// 観戦を始めた後に元のホストからBYE（取消）を受けたかどうか。
    pub(super) refused: bool,
    pub(super) counts: TreeCounts,
}

impl WatchTree {
    pub(super) fn new() -> WatchTree {
        WatchTree {
            parent: None,
            parent_at: None,
            epoch: 0,
            relay_public: None,
            relay_state: RelayState::NO_INTRO,
            own: Candidates::EMPTY,
            direct_only: false,
            intro_at: [0; MAX_INTROS as usize],
            admits: [None; ADMIT_QUEUE],
            admit_no: 0,
            joined_once: false,
            refused: false,
            counts: TreeCounts::default(),
        }
    }

    fn queued(&self) -> usize {
        self.admits.iter().flatten().count()
    }

    /// `INTRO_WINDOW_MS`の間に`MAX_INTROS`回の紹介を受けているかどうか。
    fn intros_crowded(&self, now: u32) -> bool {
        let taken = self.counts.intros_taken;
        taken >= MAX_INTROS
            && self
                .intro_at
                .get((taken % MAX_INTROS) as usize)
                .is_some_and(|&at| elapsed(now, at) < INTRO_WINDOW_MS)
    }

    fn note_intro(&mut self, now: u32) {
        if let Some(at) = self
            .intro_at
            .get_mut((self.counts.intros_taken % MAX_INTROS) as usize)
        {
            *at = now;
        }
        self.counts.intros_taken += 1;
    }
}

impl Watcher {
    /// 中継用の公開鍵（[`RelayKey::public`]）を設定する。JOINに載せて中継できることをホストに知らせる。`None`なら中継しない。
    pub fn set_relay_public(&mut self, public: Option<[u8; PUBLIC_LEN]>) {
        self.tree.relay_public = public;
    }

    /// 自分の中継の配信側の状態（[`SpectateHost::relay_state`]）を渡す。ACKに載せる。子がいる間は紹介を受けない。
    pub fn set_relay_state(&mut self, state: RelayState) {
        self.tree.relay_state = state;
    }

    /// JOINに載せる自分の候補を設定する。ホストはこれを中継役に渡し、中継役は穴あけの宛先に使う。
    pub fn set_candidates(&mut self, own: Candidates) {
        self.tree.own = own;
    }

    /// 受けた依頼を1つ取り出す。呼び手が中継の配信側の[`SpectateHost::admit`]へ渡す。
    pub fn take_admit(&mut self) -> Option<SpectateAdmit> {
        self.tree.admits.iter_mut().find_map(Option::take)
    }

    /// 親を替えるたびに1進む番号。紹介を断って「直接だけ」になったときも進む。
    pub fn epoch(&self) -> u16 {
        self.tree.epoch
    }

    /// 今の親が元のホストかどうか。
    pub fn parent_is_home(&self) -> bool {
        self.tree.parent.is_none()
    }

    /// ホストのために上りを測ってよいかどうか。中継できて、親が元のホストで、子も受け入れ待ちの子もいないとき。
    pub(super) fn measurable(&self) -> bool {
        let t = &self.tree;
        t.relay_public.is_some()
            && t.parent.is_none()
            && t.relay_state.descendants == 0
            && t.queued() == 0
    }

    /// 「直接だけ」かどうか。元のホストからだけ受けて紹介も入れ替えも受けない。
    pub fn direct_only(&self) -> bool {
        self.tree.direct_only
    }

    /// 観戦を始めた後に元のホストに満員で断られたかどうか。trueなら観戦を終える。
    pub fn refused_after_join(&self) -> bool {
        self.tree.refused
    }

    /// 今の親から最後に聞いてからのms。まだ何も聞いていなければ`None`。
    /// 中継役からはSTREAM、元のホストからはSTREAMとBYEを数える。
    pub fn parent_silent_ms(&self, now: u32) -> Option<u32> {
        self.parent_link().1.map(|t| elapsed(now, t))
    }

    pub fn tree_counts(&self) -> TreeCounts {
        self.tree.counts
    }

    /// ACKに載せる中継の状態。まだ配信側へ渡していない依頼も子孫に数える。中継しない観戦者は「紹介しないで」を返す。
    pub(super) fn ack_relay_state(&self) -> RelayState {
        if self.tree.relay_public.is_none() {
            return RelayState::NO_INTRO;
        }
        let s = self.tree.relay_state;
        RelayState {
            descendants: (usize::from(s.descendants) + self.tree.queued())
                .min(usize::from(RelayState::MAX_DESCENDANTS)) as u8,
            no_intro: s.no_intro,
        }
    }

    /// JOINの木のフィールド。
    /// 続きの番号を載せるのは、STREAMを1つ以上受けていて、中継できるか親を替えたことのある観戦者だけ。
    pub(super) fn join_tree(&self) -> JoinTree {
        let t = &self.tree;
        let resume = t.joined_once && (t.epoch != 0 || t.relay_public.is_some());
        // 中継役より狭い区分の候補は知らせない。インターネット越しの中継役にLANのアドレスを教えないため。
        let candidates = match &t.parent {
            Some(p) => reach_at_least(&t.own, widest(&p.cands)),
            None => t.own,
        };
        JoinTree {
            relay_public: t.relay_public,
            direct_only: t.parent.is_none() && t.direct_only,
            has_children: t.relay_state.descendants > 0 || t.queued() > 0,
            resume_from: resume.then(|| self.asm.ack()),
            nat: self.nat,
            epoch: t.epoch,
            candidates,
        }
    }

    /// JOINを作る。再送でも`announce`でも同じ中身。
    pub(super) fn join_message(&self) -> Message {
        let mut name = [0u8; NAME_MAX];
        let bytes = self.name.as_bytes();
        for (d, s) in name.iter_mut().zip(bytes.iter()) {
            *d = *s;
        }
        Message::SpectateJoin(SpectateJoin {
            name_len: bytes.len().min(NAME_MAX) as u8,
            ff_max: self.ff_max,
            nonce: self.nonce,
            name,
            build: self.build,
            public: self.public,
            tree: self.join_tree(),
        })
    }

    /// 木のフィールド（候補やネットワーク種別のフラグ）が変わったことを元のホストに知らせるためにJOINを送る。ホストは観戦中の人のJOINから木のフィールドを読み直す。
    /// 親が元のホストでそのアドレスが決まっているときだけ送る。戻り値: 送ったかどうか。
    pub fn announce<O: Outlet>(&mut self, out: &mut O) -> bool {
        let Some(a) = self.host_addr.filter(|_| self.tree.parent.is_none()) else {
            return false;
        };
        let join = self.join_message();
        emit_signed(&self.key, self.session_id, a, &join, out);
        self.counts.joins_sent += 1;
        true
    }

    /// 今の親に替えた時刻（ms）。最初から元のホストのままなら`None`。`poll`と`on_datagram`に渡す`now`と同じ時計。
    /// 検査と診断用。DLLが食い違った記録の送り主を調べるときは時刻ではなく受け渡しのリングバッファの位置を使う。
    pub fn parent_since(&self) -> Option<u32> {
        self.tree.parent_at
    }

    /// CHECKの照合が合わなかったときに呼ぶ。中継役が違う記録を流したかもしれないので中継役へBYEを送って元のホストへ戻る。
    /// 「直接だけ」になり、もう紹介も入れ替えもされない。戻り値: 戻ったかどうか。親が元のホストなら何もしない。
    pub fn return_on_mismatch<O: Outlet>(&mut self, now: u32, out: &mut O) -> bool {
        if self.tree.parent.is_none() {
            return false;
        }
        self.bye(ByeReason::Cancelled, out);
        self.tree.counts.mismatch_returns += 1;
        self.go_home(true, now);
        true
    }

    /// 親を元のホストに戻す。epochを1進め、次の`poll`ですぐJOINする。
    pub(super) fn go_home(&mut self, direct_only: bool, now: u32) {
        self.tree.parent = None;
        self.tree.parent_at = Some(now);
        self.tree.epoch = self.tree.epoch.wrapping_add(1);
        self.tree.direct_only |= direct_only;
        self.home_heard = None;
        self.last_join = None;
        self.cookie = None;
    }

    /// これ以上紹介を受けないことをホストに知らせる。紹介が多すぎるときと使える候補がないときに呼ぶ。
    /// 「直接だけ」にしてepochを進め、次の`poll`ですぐJOINする。ホストはepochの違うJOINを見て返事待ちの紹介を捨てる。
    /// 「直接だけ」の観戦者は中継役へ回されないので元のホストからの配信が続く。
    fn decline_intros(&mut self) {
        self.tree.epoch = self.tree.epoch.wrapping_add(1);
        self.tree.direct_only = true;
        self.home_heard = None;
        self.last_join = None;
    }

    /// 元のホストのアドレスの区分。観戦用のコードの候補と`from`（紹介や依頼の送信元）のうち最も広いもの。
    /// インターネット越しのホストが渡したloopbackやLANの候補には送らない。ホストの選んだ宛先へこの観戦者のPCからパケットを送らされるのを防ぐ。
    fn home_floor(&self, from: SocketAddr) -> Scope {
        widest(&self.host).max(reach(from.ip()).unwrap_or(Scope::Loopback))
    }

    /// 親の中継役から届いていなければ元のホストへ戻る。
    /// - 紹介から`REJOIN_MS`経っても1通も来ない: 「直接だけ」になって戻る。この中継役とは通信できない
    /// - 届いていたSTREAMが`REJOIN_MS`途切れた: 戻るだけ。また紹介を受けられる
    pub(super) fn check_parent(&mut self, now: u32) {
        let Some(p) = &self.tree.parent else {
            return;
        };
        match p.heard {
            None if elapsed(now, p.since) >= REJOIN_MS => {
                self.tree.counts.unreached += 1;
                self.go_home(true, now);
            }
            Some(t) if elapsed(now, t) >= REJOIN_MS => {
                self.tree.counts.parent_silent += 1;
                self.go_home(false, now);
            }
            _ => {}
        }
    }

    /// 元のホストからの紹介・依頼・測定の依頼を処理する。元のホストの鍵で開けたものだけを受け、送信元のアドレスは見ない。
    /// ホストのアドレスが決まる前と、ホストのNATが宛先ごとにポートを変える型のときにも受けられるようにするため。
    /// ほかの観戦者はこの鍵を持たないので偽の紹介で行き先を変えさせることはできない。
    pub(super) fn on_home_control(&mut self, from: SocketAddr, bytes: &[u8], now: u32) {
        let Some(keys) = self.keys else {
            self.tree.counts.control_dropped += 1;
            return;
        };
        if wire::peek_session(bytes).is_some_and(|s| s != self.session_id) {
            self.tree.counts.control_dropped += 1;
            return;
        }
        let Ok(pkt) = wire::decode(&self.key, Some(&keys.opener()), bytes) else {
            self.tree.counts.control_dropped += 1;
            return;
        };
        let floor = self.home_floor(from);
        match pkt.msg {
            Message::SpectateIntro(i) => self.on_intro(&i, floor, now),
            Message::SpectateAdmit(a) => self.on_admit(a, floor),
            Message::SpectateMeasure { turn } => self.on_measure(turn, now),
            _ => self.tree.counts.control_dropped += 1,
        }
    }

    /// 紹介を受けて親を中継役に替える。次の全部を満たすときだけ:
    /// - nonceとepochが今の自分のJOINと同じ
    /// - 親が元のホストで「直接だけ」でない
    /// - 子も受け入れ待ちの子もいない
    ///
    /// 中継役の候補のうち元のホストの区分`floor`以上のものだけを使う。使える候補がないか紹介が多すぎるときは断る（`decline_intros`）。
    /// 鍵は中継役の公開鍵で作り直す。組み立てた記録と通し番号はそのまま続ける。
    fn on_intro(&mut self, i: &SpectateIntro, floor: Scope, now: u32) {
        let t = &self.tree;
        let fits = i.nonce == self.nonce
            && i.epoch == t.epoch
            && t.parent.is_none()
            && !t.direct_only
            && t.relay_state.descendants == 0
            && t.queued() == 0;
        let cands = reach_at_least(&i.relay, floor);
        if fits && (t.intros_crowded(now) || cands.as_slice().is_empty()) {
            self.tree.counts.intros_ignored += 1;
            self.decline_intros();
            return;
        }
        let keys = if fits {
            self.eph
                .dir_keys(&i.relay_public, false, self.session_id, &self.key)
        } else {
            None
        };
        let Some(keys) = keys else {
            self.tree.counts.intros_ignored += 1;
            return;
        };
        self.tree.epoch = self.tree.epoch.wrapping_add(1);
        self.tree.parent_at = Some(now);
        self.tree.parent = Some(RelayParent {
            cands,
            keys,
            addr: None,
            heard: None,
            since: now,
        });
        self.last_heard = Some(now);
        self.last_join = None;
        self.cookie = None;
        self.tree.note_intro(now);
    }

    /// 受け入れの依頼を受ける。中継できる・親が元のホスト・子と依頼の合計が`RELAY_CHILDREN`未満・番号が前の次、の全部を満たすときだけ。
    /// 空きがなければ番号を受け取ったことにしない。ホストは返事待ちのまま数え、期限が来ると数えるのをやめる。
    /// 子の候補（穴あけの宛先）は元のホストの区分`floor`以上のものだけを残す。
    fn on_admit(&mut self, mut a: SpectateAdmit, floor: Scope) {
        a.candidates = reach_at_least(&a.candidates, floor);
        let t = &mut self.tree;
        let fits = t.relay_public.is_some()
            && t.parent.is_none()
            && !t.relay_state.no_intro
            && usize::from(t.relay_state.descendants) + t.queued() < usize::from(RELAY_CHILDREN)
            && a.no != 0
            && a.no == t.admit_no.wrapping_add(1);
        match t.admits.iter_mut().find(|x| x.is_none()) {
            Some(free) if fits => {
                *free = Some(a);
                t.admit_no = a.no;
                t.counts.admits_taken += 1;
            }
            _ => t.counts.admits_ignored += 1,
        }
    }
}

/// 中継役の受信スレッドで1周ごとに観戦者`w`と中継の配信側`relay`をつなぐ。`w`が組み立てた記録を`push_at`で積んだ後に呼ぶ。
/// 1. 元のホストから`REJOIN_MS`届いていないか親が元のホストでなければ子をREHOMEで戻す
/// 2. 受けた依頼を配信側へ渡す。1の状態の間は配信側が受けない
/// 3. 配信側の状態を`w`のACKに載せる
pub fn tend_relay<O: Outlet>(w: &mut Watcher, relay: &mut SpectateHost, now: u32, out: &mut O) {
    let quiet = !w.parent_is_home() || w.parent_silent_ms(now).is_some_and(|ms| ms >= REJOIN_MS);
    relay.set_upstream(!quiet, out);
    while let Some(a) = w.take_admit() {
        relay.admit(a, now);
    }
    w.set_relay_state(relay.relay_state());
}

/// 観戦を終えるときに親へBYEを送ってから子へREHOMEを送る。
/// この順ならホストは先に中継役を外して受け入れ枠を取り置く。戻ってきた子が満員で断られない。
pub fn leave_tree<O: Outlet>(
    w: &mut Watcher,
    relay: Option<&mut SpectateHost>,
    reason: ByeReason,
    out: &mut O,
) {
    w.bye(reason, out);
    if let Some(r) = relay {
        r.stop_relay(out);
    }
}
