//! 接続の状況を知らせる文を作る。
//! - メニューの中の状況の行（`status_lines`）
//! - メニューを閉じている間の左上の行（`corner_lines`）と、接続できないときの警告（`stall_block`）
//! - 対戦の後に接続が終わったときの行（`return_lines`）
//! - 新しいバージョンの知らせ（`update_notice_lines`）と、相手とのバージョン・ビルドの違い（`other_*`）

use super::note::{push_name, push_units_within};
use super::{CodeState, Event, LAN_VISIBLE, LineBuf, Note, ROOM_UNITS, RoomNameWhy};
use super::{Conn, STATUS_ROWS};
use super::{
    T_AGAIN, T_BOTH_ANSWER, T_BOTH_ANSWER_NEXT, T_BOTH_OFFER, T_BOTH_OFFER_NEXT, T_BROKEN,
    T_BROKEN_NEXT, T_BUILD_DEV, T_CANCELLED, T_CANCELLED_NEXT, T_CHARS, T_CLIP_WRITE,
    T_CLIP_WRITE_NEXT, T_CODE_LEN_CLOSE, T_CODE_LEN_OPEN, T_CONNECTED_POST, T_CONNECTED_PRE,
    T_CONNECTED_SHAPE_CLOSE, T_CONNECTED_SHAPE_OPEN, T_DELAY, T_DESYNC, T_DESYNC_NEXT, T_ELLIPSIS,
    T_EMPTY, T_EMPTY_NEXT, T_ENDED, T_EXPIRED_CLOSE, T_EXPIRED_NEXT, T_EXPIRED_OPEN, T_FAIL_HEAD,
    T_FAIL_HEAD_NO, T_FAIL1_A, T_FAIL1_B, T_FAIL1_REF, T_FAIL2_A, T_FAIL2_B, T_FAIL2_REF,
    T_FAIL3_A, T_FAIL3_B, T_FAIL3_C, T_FAIL3_REF, T_FAIL4_A, T_FAIL4_REF, T_FINISHED, T_FOUND,
    T_FOUND_CLOSE, T_FOUND_READY, T_GAVE_UP_CLOSE, T_GAVE_UP_NEXT, T_GAVE_UP_OPEN, T_GOT, T_HOST,
    T_HOST_JOINING, T_INTERNAL, T_LAN_BUSY, T_LAN_BUSY_NEXT, T_LAN_CANCELLED_NEXT, T_LAN_LINKING,
    T_LAN_NO_ADDRESS, T_LAN_NO_ADDRESS_NEXT, T_LAN_NO_HOST, T_LAN_NO_HOST_NEXT, T_LAN_NO_LINK,
    T_LAN_NO_LINK_NEXT, T_LAN_NO_MATCH, T_LAN_NO_MATCH_NEXT, T_LAN_PEER_CLOSE, T_LAN_PEER_OPEN,
    T_LAN_PORT_BUSY_CLOSE, T_LAN_PORT_BUSY_NEXT, T_LAN_PORT_BUSY_OPEN, T_LAN_VPN_HAMACHI,
    T_LAN_VPN_RADMIN, T_LAN_VPN_ZEROTIER, T_LAN_WAITING, T_LAN_WAITING_BAND, T_LINKING,
    T_LOBBY_FULL, T_LOBBY_GONE, T_MADE, T_NAME_CLOSE_CODE, T_NAME_CLOSE_REPLY, T_NAME_OPEN,
    T_NEXT_FOUND, T_NEXT_FOUND_READY, T_NEXT_LINKING, T_NEXT_RANDOM_WAITING, T_NEXT_ROOM_WAITING,
    T_NO_GATE, T_NO_ROUTE, T_NO_ROUTE_NEXT, T_OPENING, T_OTHER_BUILD_OPEN, T_OTHER_FILES,
    T_OTHER_VER_CLOSE, T_OTHER_VER_MID, T_OTHER_VER_NEXT, T_OTHER_VER_OPEN, T_OWN, T_OWN_NEXT,
    T_PEER_LEFT, T_RANDOM_AGAIN, T_RANDOM_BUSY_NEXT, T_RANDOM_CANCELLED_NEXT, T_RANDOM_LINKING,
    T_RANDOM_PEER_CLOSE, T_RANDOM_PEER_OPEN, T_RANDOM_WAITING, T_REMAIN, T_REPLY_MADE, T_RETRY,
    T_RETURN_LOST, T_RETURN_PEER_LEFT, T_RETURN_SELF_CUT, T_ROLLBACK, T_ROOM_AGAIN,
    T_ROOM_BAD_CODE, T_ROOM_BUSY, T_ROOM_BUSY_NEXT, T_ROOM_BUSY_NEXT_OPEN, T_ROOM_CANCELLED_NEXT,
    T_ROOM_EXPIRED, T_ROOM_FIX, T_ROOM_IN_USE, T_ROOM_INPUT_EMPTY, T_ROOM_JOINING, T_ROOM_LINKING,
    T_ROOM_NAME_ASCII, T_ROOM_NAME_CHAR, T_ROOM_NAME_DOT, T_ROOM_NAME_LONG_CLOSE,
    T_ROOM_NAME_LONG_OPEN, T_ROOM_NAME_RESERVED, T_ROOM_OPEN, T_ROOM_PEER_CLOSE, T_ROOM_PEER_LEFT,
    T_ROOM_PEER_OPEN, T_ROOM_REFUSED, T_ROOM_RENAME, T_ROOM_UNRESPONSIVE, T_ROOM_UNRESPONSIVE_NEXT,
    T_ROOM_WAITING_CLOSE, T_SAME, T_SHAPE_LATE, T_SHAPE_LATE_NEXT, T_SHORT, T_SPAN_MIN, T_SPAN_SEC,
    T_SPECTATE_AGAIN, T_SPECTATE_BAD_CODE, T_SPECTATE_BUFFER_FULL, T_SPECTATE_CANCELLED,
    T_SPECTATE_CODE_BROKEN, T_SPECTATE_CODE_BROKEN_NEXT, T_SPECTATE_CODE_CLIP_WRITE_NEXT,
    T_SPECTATE_CODE_COPIED, T_SPECTATE_CODE_EMPTY_NEXT, T_SPECTATE_CODE_EXPIRED_NEXT,
    T_SPECTATE_CODE_EXPIRED_OPEN, T_SPECTATE_CODE_FULL_NEXT, T_SPECTATE_CODE_HOST_ONLY,
    T_SPECTATE_CODE_NO_LINK, T_SPECTATE_CODE_NO_LINK_NEXT, T_SPECTATE_CODE_PEER_OFF,
    T_SPECTATE_CODE_WRONG_KIND, T_SPECTATE_CODE_WRONG_KIND_NEXT, T_SPECTATE_ENDED, T_SPECTATE_FULL,
    T_SPECTATE_FULL_ENDED, T_SPECTATE_GAVE_UP_NEXT, T_SPECTATE_GAVE_UP_OPEN,
    T_SPECTATE_GAVE_UP_TAIL, T_SPECTATE_NO_LINK, T_SPECTATE_NO_LINK_NEXT, T_SPECTATE_OPEN,
    T_SPECTATE_PEER_CLOSE, T_SPECTATE_PEER_OPEN, T_SPECTATE_RENAME, T_SPECTATE_UNRESPONSIVE_NEXT,
    T_SPENT, T_STALL_CLOSE, T_STALL_NEXT_CODE, T_STALL_NEXT_RANDOM, T_STALL_NEXT_ROOM,
    T_STALL_NO_HANDSHAKE, T_STALL_REF, T_STALL_REMAIN, T_UNMATCHED_CLOSE, T_UNMATCHED_OPEN,
    T_UNREADABLE, T_UNREADABLE_NEXT, T_UPDATE_HOW, T_UPDATE_NEW_CLOSE, T_UPDATE_NEW_NO_VER,
    T_UPDATE_NEW_OPEN, T_WAITED, T_WAITING, T_WAITING_REMAIN, T_WATCH_REFUSED,
    T_WATCH_REFUSED_NEXT, T_WRONG_KIND, T_WRONG_KIND_NEXT, T_WRONG_SESSION, T_WRONG_SESSION_NEXT,
};
use crate::code::DEFAULT_TTL_SECS;
use crate::handshake::FailReason;
use crate::lang::{Lang, Tx};
use crate::link::Restarts;
use crate::match_gate::{MATCH_WAIT_MS, NoMatch};
use crate::nat::FailKind;
use crate::return_flow::Why;
use crate::spectate_room::{JOINER_GIVE_UP_MS, JoinerFailure, JoinerPhase, JoinerStatus};
use crate::ui_layout::RowStyle;
use crate::update::wire_build;
use crate::update_notice::{Found, Version};
use crate::vpn_net::VpnTool;
use crate::wire::{Mode, PROTO_VER, Seat};

fn got_line(line: &mut LineBuf, lang: Lang, len: u32) {
    line.push_str(T_GOT.get(lang))
        .push_u32(len)
        .push_str(T_CHARS.get(lang));
}

fn code_summary(line: &mut LineBuf, lang: Lang, note: &Note) {
    line.push_ascii(&note.head)
        .push_str(T_ELLIPSIS.get(lang))
        .push_ascii(&note.tail)
        .push_str(T_CODE_LEN_OPEN.get(lang))
        .push_u32(note.code_len)
        .push_str(T_CODE_LEN_CLOSE.get(lang));
}

fn time_line(line: &mut LineBuf, lang: Lang, note: &Note, now: u64) {
    let (waited, remain) = times(note, now);
    line.push_str(T_WAITED.get(lang))
        .push_clock(waited)
        .push_str(T_REMAIN.get(lang))
        .push_clock(remain);
}

/// 自分のコードを作ってから経った秒数と有効期限までの残りの秒数。経った秒数が1日を超えていたら時計が戻ったとみなして0にする。
pub(super) fn times(note: &Note, now: u64) -> (u64, u64) {
    // `since`はUNIX秒の下位32ビット。差も32ビットで取るので桁があふれても正しい。
    let waited = u64::from((now as u32).wrapping_sub(note.since));
    let waited = if waited > 86_400 { 0 } else { waited };
    (waited, DEFAULT_TTL_SECS.saturating_sub(waited))
}

/// イベントごとの決まった文（上の行から順）。
type Fixed = [Option<Tx>; 2];
const NO_FIXED: Fixed = [None, None];
const fn one(a: Tx) -> Fixed {
    [Some(a), None]
}
const fn two(a: Tx, b: Tx) -> Fixed {
    [Some(a), Some(b)]
}

/// イベントの文を`out`に書く。貼り付けた文字数・起きたこと・次にすることの最大3行。戻り値は行数。
pub(super) fn event_lines(
    note: &Note,
    lang: Lang,
    out: &mut [LineBuf],
    warn: &mut [bool],
) -> usize {
    let ev = note.event;
    let mut n = 0;
    let mut line = |f: &mut dyn FnMut(&mut LineBuf)| {
        if let (Some(l), Some(w)) = (out.get_mut(n), warn.get_mut(n)) {
            l.clear();
            f(l);
            *w = ev.is_trouble();
            n += 1;
        }
    };
    if ev.shows_got() {
        line(&mut |l| got_line(l, lang, note.paste_len));
    }
    let who = |l: &mut LineBuf, open: Tx, close: Tx| {
        l.push_str(open.get(lang));
        push_name(l, &note.name);
        l.push_str(close.get(lang));
    };
    let again = if note.random {
        T_RANDOM_AGAIN
    } else {
        T_ROOM_AGAIN
    };
    let rename = if note.random {
        T_RANDOM_AGAIN
    } else {
        T_ROOM_RENAME
    };
    // 名前や数字の入る行はこの中で書く。決まった文はその後に続ける。
    let fixed = match ev {
        Event::None | Event::RoomWaiting => NO_FIXED,
        Event::Made => one(T_MADE),
        Event::ReplyMade => {
            line(&mut |l| who(l, T_NAME_OPEN, T_NAME_CLOSE_CODE));
            one(T_REPLY_MADE)
        }
        Event::PeerRead => {
            line(&mut |l| who(l, T_NAME_OPEN, T_NAME_CLOSE_REPLY));
            one(T_LINKING)
        }
        Event::Short => one(T_SHORT),
        Event::Empty => two(T_EMPTY, T_EMPTY_NEXT),
        Event::Same => one(T_SAME),
        Event::Broken => two(T_BROKEN, T_BROKEN_NEXT),
        Event::OwnCode => two(T_OWN, T_OWN_NEXT),
        Event::BothOffer => two(T_BOTH_OFFER, T_BOTH_OFFER_NEXT),
        Event::BothAnswer => two(T_BOTH_ANSWER, T_BOTH_ANSWER_NEXT),
        Event::Expired => {
            line(&mut |l| {
                l.push_str(T_EXPIRED_OPEN.get(lang));
                // 期限の長さは定数から作る。文に数字を書くと期限を変えたときに文だけ古いままになる。
                push_span(l, lang, DEFAULT_TTL_SECS);
                l.push_str(T_EXPIRED_CLOSE.get(lang));
            });
            one(T_EXPIRED_NEXT)
        }
        Event::WrongSession => two(T_WRONG_SESSION, T_WRONG_SESSION_NEXT),
        Event::WrongKind => two(T_WRONG_KIND, T_WRONG_KIND_NEXT),
        Event::NoRoute => two(T_NO_ROUTE, T_NO_ROUTE_NEXT),
        Event::Internal => two(T_INTERNAL, T_RETRY),
        Event::Unreadable => two(T_UNREADABLE, T_UNREADABLE_NEXT),
        Event::ClipWrite => two(T_CLIP_WRITE, T_CLIP_WRITE_NEXT),
        Event::ShapeLate => two(T_SHAPE_LATE, T_SHAPE_LATE_NEXT),
        Event::GaveUp => {
            line(&mut |l| {
                l.push_str(T_GAVE_UP_OPEN.get(lang));
                l.push_clock(DEFAULT_TTL_SECS);
                l.push_str(T_GAVE_UP_CLOSE.get(lang));
            });
            one(T_GAVE_UP_NEXT)
        }
        Event::Ended => two(T_ENDED, T_AGAIN),
        Event::Spent => two(T_SPENT, T_EXPIRED_NEXT),
        Event::Cancelled => two(T_CANCELLED, T_CANCELLED_NEXT),
        Event::RoomCancelled => two(T_CANCELLED, T_ROOM_CANCELLED_NEXT),
        Event::RandomCancelled => two(T_CANCELLED, T_RANDOM_CANCELLED_NEXT),
        Event::OtherVersion | Event::SpectateOtherVersion => {
            line(&mut |l| other_version_line(l, lang, PROTO_VER, note.peer_ver));
            one(T_OTHER_VER_NEXT)
        }
        Event::OtherBuild | Event::SpectateOtherBuild => {
            line(&mut |l| other_build_line(l, lang, wire_build(), note.peer_build));
            one(T_OTHER_VER_NEXT)
        }
        Event::RoomJoining => one(T_ROOM_JOINING),
        Event::RoomPeer => {
            line(&mut |l| {
                if note.random {
                    who(l, T_RANDOM_PEER_OPEN, T_RANDOM_PEER_CLOSE)
                } else {
                    who(l, T_ROOM_PEER_OPEN, T_ROOM_PEER_CLOSE)
                }
            });
            one(T_LINKING)
        }
        Event::RoomNameBad => {
            line(&mut |l| room_name_why_line(l, lang, note.room_why));
            one(T_ROOM_FIX)
        }
        Event::RoomUnresponsive => two(T_ROOM_UNRESPONSIVE, T_ROOM_UNRESPONSIVE_NEXT),
        Event::RoomBusy => {
            line(&mut |l| {
                l.push_str(T_ROOM_BUSY.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_ROOM_BUSY_NEXT_OPEN.get(lang))
                    .push_u32(u32::from(note.retry_secs))
                    .push_str(if note.random {
                        T_RANDOM_BUSY_NEXT.get(lang)
                    } else {
                        T_ROOM_BUSY_NEXT.get(lang)
                    });
            });
            NO_FIXED
        }
        Event::RoomInUse => two(T_ROOM_IN_USE, rename),
        Event::RoomRefused => two(T_ROOM_REFUSED, rename),
        Event::LobbyFull => two(T_LOBBY_FULL, rename),
        Event::RoomExpired => two(T_ROOM_EXPIRED, again),
        Event::RoomPeerLeft => two(T_ROOM_PEER_LEFT, again),
        Event::RoomBadCode => two(T_ROOM_BAD_CODE, again),
        // 観戦者のイベント。ルーム名は出さない。
        Event::SpectatePeer => {
            line(&mut |l| spectate_peer_line(l, lang, note));
            NO_FIXED
        }
        Event::SpectateUnresponsive => two(T_ROOM_UNRESPONSIVE, T_SPECTATE_UNRESPONSIVE_NEXT),
        Event::SpectateRefused => two(T_ROOM_REFUSED, T_SPECTATE_RENAME),
        Event::SpectateBadCode => two(T_SPECTATE_BAD_CODE, T_SPECTATE_AGAIN),
        Event::SpectateGaveUp => {
            line(&mut |l| {
                // 期限と同じ理由で、長さは定数から作る。
                l.push_str(T_SPECTATE_GAVE_UP_OPEN.get(lang));
                push_span(l, lang, JOINER_GIVE_UP_MS / 1000);
                l.push_str(T_SPECTATE_GAVE_UP_TAIL.get(lang));
            });
            one(T_SPECTATE_GAVE_UP_NEXT)
        }
        Event::SpectateNoLink => two(T_SPECTATE_NO_LINK, T_SPECTATE_NO_LINK_NEXT),
        Event::SpectateEnded => one(T_SPECTATE_ENDED),
        Event::SpectateCancelled => one(T_SPECTATE_CANCELLED),
        Event::SpectateBufferFull => one(T_SPECTATE_BUFFER_FULL),
        Event::SpectateFullEnded => one(T_SPECTATE_FULL_ENDED),
        Event::SpectateFull => two(T_SPECTATE_FULL, T_SPECTATE_UNRESPONSIVE_NEXT),
        Event::SpectateCodeFull => two(T_SPECTATE_FULL, T_SPECTATE_CODE_FULL_NEXT),
        Event::LobbyGone => one(T_LOBBY_GONE),
        Event::SpectateCodeCopied => one(T_SPECTATE_CODE_COPIED),
        Event::SpectateCodeHostOnly => one(T_SPECTATE_CODE_HOST_ONLY),
        Event::SpectateCodePeerOff => one(T_SPECTATE_CODE_PEER_OFF),
        Event::SpectateCodeNoLink => two(T_SPECTATE_CODE_NO_LINK, T_SPECTATE_CODE_NO_LINK_NEXT),
        Event::SpectateCodeEmpty => two(T_EMPTY, T_SPECTATE_CODE_EMPTY_NEXT),
        Event::SpectateCodeBroken => two(T_SPECTATE_CODE_BROKEN, T_SPECTATE_CODE_BROKEN_NEXT),
        Event::SpectateCodeWrongKind => {
            two(T_SPECTATE_CODE_WRONG_KIND, T_SPECTATE_CODE_WRONG_KIND_NEXT)
        }
        Event::SpectateCodeExpired => {
            line(&mut |l| {
                l.push_str(T_SPECTATE_CODE_EXPIRED_OPEN.get(lang));
                push_span(l, lang, DEFAULT_TTL_SECS);
                l.push_str(T_EXPIRED_CLOSE.get(lang));
            });
            one(T_SPECTATE_CODE_EXPIRED_NEXT)
        }
        Event::SpectateCodeClipWrite => two(T_CLIP_WRITE, T_SPECTATE_CODE_CLIP_WRITE_NEXT),
        Event::LanPeer => {
            line(&mut |l| {
                if note.name.first().copied().unwrap_or(0) == 0 {
                    l.push_str(T_LAN_LINKING.get(lang));
                } else {
                    who(l, T_LAN_PEER_OPEN, T_LAN_PEER_CLOSE);
                }
            });
            one(T_NEXT_LINKING)
        }
        Event::LanNoAddress => two(T_LAN_NO_ADDRESS, T_LAN_NO_ADDRESS_NEXT),
        Event::LanPortBusy => {
            line(&mut |l| {
                l.push_str(T_LAN_PORT_BUSY_OPEN.get(lang))
                    .push_u32(u32::from(note.lan_port))
                    .push_str(T_LAN_PORT_BUSY_CLOSE.get(lang));
            });
            one(T_LAN_PORT_BUSY_NEXT)
        }
        Event::LanNoHost => two(T_LAN_NO_HOST, T_LAN_NO_HOST_NEXT),
        Event::LanBusy => two(T_LAN_BUSY, T_LAN_BUSY_NEXT),
        Event::LanNoMatch => two(T_LAN_NO_MATCH, T_LAN_NO_MATCH_NEXT),
        Event::WatchRefused => two(T_WATCH_REFUSED, T_WATCH_REFUSED_NEXT),
        Event::LanNoLink => two(T_LAN_NO_LINK, T_LAN_NO_LINK_NEXT),
        Event::LanCancelled => two(T_CANCELLED, T_LAN_CANCELLED_NEXT),
    };
    for t in fixed.into_iter().flatten() {
        line(&mut |l| {
            l.push_str(t.get(lang));
        });
    }
    n
}

/// LANで待っている間の状況の行。説明の1行と自分のアドレスを1行に1つずつ書く。
/// アドレスが`LAN_VISIBLE`個を超えるときは説明だけを書く。アドレスの行は`Menu::render_with`がスクロールできる形で足す。
fn lan_waiting_lines(
    note: &Note,
    lang: Lang,
    out: &mut [LineBuf],
    warn: &mut [bool],
    n: &mut usize,
) {
    if let (Some(l), Some(w)) = (out.get_mut(*n), warn.get_mut(*n)) {
        l.clear().push_str(T_LAN_WAITING.get(lang));
        *w = false;
        *n += 1;
    }
    if usize::from(note.lan_n) > LAN_VISIBLE {
        return;
    }
    for (ip, tool) in note
        .lan_ips
        .iter()
        .zip(note.lan_tools)
        .take(usize::from(note.lan_n))
    {
        if let (Some(l), Some(w)) = (out.get_mut(*n), warn.get_mut(*n)) {
            l.clear().push_str("  ");
            push_lan_addr(l, ip, note.lan_port, tool, lang);
            *w = false;
            *n += 1;
        }
    }
}

/// 「192.168.0.10:17723」の形でアドレスを書く。VPNのツールのアドレスには名前を付ける（「26.1.2.3:17723（Radmin）」）。
pub(super) fn push_lan_addr(
    l: &mut LineBuf,
    ip: &[u8; 4],
    port: u16,
    tool: Option<VpnTool>,
    lang: Lang,
) {
    for (i, o) in ip.iter().enumerate() {
        if i > 0 {
            l.push_char('.');
        }
        l.push_u32(u32::from(*o));
    }
    l.push_char(':').push_u32(u32::from(port));
    if let Some(t) = tool {
        l.push_str(
            match t {
                VpnTool::Radmin => T_LAN_VPN_RADMIN,
                VpnTool::Hamachi => T_LAN_VPN_HAMACHI,
                VpnTool::ZeroTier => T_LAN_VPN_ZEROTIER,
            }
            .get(lang),
        );
    }
}

pub(super) fn room_name_why_line(l: &mut LineBuf, lang: Lang, why: RoomNameWhy) {
    match why {
        RoomNameWhy::Empty => {
            l.push_str(T_ROOM_INPUT_EMPTY.get(lang));
        }
        RoomNameWhy::Long => {
            l.push_str(T_ROOM_NAME_LONG_OPEN.get(lang))
                .push_u32(crate::room::ROOM_NAME_MAX as u32)
                .push_str(T_ROOM_NAME_LONG_CLOSE.get(lang));
        }
        RoomNameWhy::BadChar => {
            l.push_str(T_ROOM_NAME_CHAR.get(lang));
        }
        RoomNameWhy::Dot => {
            l.push_str(T_ROOM_NAME_DOT.get(lang));
        }
        RoomNameWhy::NotAscii => {
            l.push_str(T_ROOM_NAME_ASCII.get(lang));
        }
        RoomNameWhy::Reserved => {
            l.push_str(T_ROOM_NAME_RESERVED.get(lang));
        }
    }
}

/// 文字列の幅（枠）。ASCIIは1、ほかは2と数える。`overlay::glyph_cells`と違って半角カナも2と数えるので多めになる。定数の計算に使うため`const`にした。
pub(super) const fn cells_of(s: &str) -> u32 {
    let b = s.as_bytes();
    let mut i = 0;
    let mut n = 0;
    while i < b.len() {
        if b[i] < 0x80 {
            n += 1;
        } else if b[i] >= 0xC0 {
            n += 2;
        }
        i += 1;
    }
    n
}

/// 左上の待機中の行で名前に使える幅（枠。半角1・全角2）。行全体の幅から前後の決まった文・空白1つ・時計（`clock`枠）を引いた残り。
/// 行全体の幅はマッチ中の行と同じ（`ui_layout::HUD_TEXT_MAX_W` = 282画素で半角40枠）。決まった文の長さが違うので言語ごとに変わる。
const fn band_name_cells(open: Tx, close: Tx, clock: u32, lang: Lang) -> u32 {
    crate::ui_layout::HUD_TEXT_MAX_W / crate::ui_layout::HUD_CELL_W
        - cells_of(open.get(lang))
        - cells_of(close.get(lang))
        - 1
        - clock
}

/// 待機中の時計の上限（9999:59 = 約166時間）。時計が7文字を超えて行の幅からはみ出すのを防ぐ。
const WAIT_CLOCK_MAX_SECS: u64 = 9999 * 60 + 59;
/// 「ルーム 名前 で待機中 12:34」の名前に使える幅（枠）。ASCIIのルーム名は`ROOM_UNITS`（16文字）まで切れずに出る。
pub(super) const fn room_band_cells(lang: Lang) -> u32 {
    band_name_cells(T_ROOM_OPEN, T_ROOM_WAITING_CLOSE, 7, lang)
}

/// 「ルーム 名前 で待機中 12:34」。時計は待った時間。
/// 名前が`name_cells`枠を超えるときは末尾を「…」にする。左上の行は幅が狭いので切る。メニューの中は幅に余裕があるので`u32::MAX`を渡して全部出す。
fn room_waiting_line(line: &mut LineBuf, lang: Lang, note: &Note, now: u64, name_cells: u32) {
    line.clear().push_str(T_ROOM_OPEN.get(lang));
    push_units_within(line, &note.room, name_cells);
    line.push_str(T_ROOM_WAITING_CLOSE.get(lang))
        .push_char(' ')
        .push_clock(room_waited(note, now));
}

/// 「ランダムマッチで待機中 12:34」。
fn random_waiting_line(line: &mut LineBuf, lang: Lang, note: &Note, now: u64) {
    line.clear()
        .push_str(T_RANDOM_WAITING.get(lang))
        .push_char(' ')
        .push_clock(room_waited(note, now));
}

/// 観戦の待機中の時計の上限（99:59）。観戦者は30分（`JOINER_GIVE_UP_MS`）で諦めるので超えることはない。
/// 観戦の行は決まった文が長い。時計を7文字でなく5文字にして、名前に使える幅を確保する。
const SPECTATE_CLOCK_MAX_SECS: u64 = 99 * 60 + 59;
/// 「観戦 名前 で待機中 12:34」の名前に使える幅（枠）。
pub(super) const fn spectate_band_cells(lang: Lang) -> u32 {
    band_name_cells(T_SPECTATE_OPEN, T_ROOM_WAITING_CLOSE, 5, lang)
}

// どの言語でもルーム名（`ROOM_UNITS`文字）と時計が行の幅に収まることを確認する。
const _: () = {
    let mut i = 0;
    while i < Lang::ALL.len() {
        assert!(
            room_band_cells(Lang::ALL[i]) >= ROOM_UNITS as u32,
            "待機中の行の固定の文字が長く、ルーム名が試合中の行の幅に収まらない"
        );
        assert!(
            spectate_band_cells(Lang::ALL[i]) >= ROOM_UNITS as u32,
            "観戦の待機中の行の固定の文字が長く、ルーム名が試合中の行の幅に収まらない"
        );
        assert!(
            cells_of(T_RANDOM_WAITING.get(Lang::ALL[i])) + 1 + 7
                <= crate::ui_layout::HUD_TEXT_MAX_W / crate::ui_layout::HUD_CELL_W,
            "ランダムマッチの待機中の行が試合中の行の幅に収まらない"
        );
        i += 1;
    }
};

/// 「相手「名前」に接続しています。」。メニューの状況の行と左上の行の両方で使う。
fn spectate_peer_line(line: &mut LineBuf, lang: Lang, note: &Note) {
    line.clear().push_str(T_SPECTATE_PEER_OPEN.get(lang));
    push_name(line, &note.name);
    line.push_str(T_SPECTATE_PEER_CLOSE.get(lang));
}

/// 「観戦 名前 で待機中 12:34」。観戦者がルームで配信する側（対戦する側）を待っている間に出す。`name_cells`は`room_waiting_line`と同じ。
fn spectate_waiting_line(line: &mut LineBuf, lang: Lang, note: &Note, now: u64, name_cells: u32) {
    line.clear().push_str(T_SPECTATE_OPEN.get(lang));
    push_units_within(line, &note.room, name_cells);
    line.push_str(T_ROOM_WAITING_CLOSE.get(lang))
        .push_char(' ')
        .push_clock(room_waited(note, now).min(SPECTATE_CLOCK_MAX_SECS));
}

/// 観戦者の状態（`spectate_room::Joiner::status`）をメニューが読む状態に変換する。監視の処理が`Note::state`に書く。
/// - 配信する側がルームにいないので入り直しを待っている: `SpectateWaiting`
/// - 観戦用のコードを受け取る前: `SpectateJoining`
/// - 返答を送った後と成功: `SpectateLinking`。成功した後も接続が成立するまではこの状態
/// - 失敗と中止: `SpectateIdle`。セッションを対戦のものへ戻せたときは呼び手が`Idle`にする
pub fn spectate_state_of(s: &JoinerStatus) -> CodeState {
    if s.waiting_for_caster() {
        return CodeState::SpectateWaiting;
    }
    match s.phase {
        JoinerPhase::Waiting | JoinerPhase::Joining | JoinerPhase::InRoom => {
            CodeState::SpectateJoining
        }
        JoinerPhase::AnswerSent | JoinerPhase::Succeeded => CodeState::SpectateLinking,
        JoinerPhase::Failed(_) | JoinerPhase::Stopped => CodeState::SpectateIdle,
    }
}

/// 観戦者の失敗の理由を画面のイベントに変換する。監視の処理が`Note`に書く。
/// 戻り値は（イベント、相手のバージョン、相手のビルドの識別）。バージョン違いとビルド違い以外では2つ目と3つ目は0。
pub fn spectate_failure_event(f: JoinerFailure) -> (Event, u8, u32) {
    use crate::code::CodeError;
    match f {
        JoinerFailure::Unresponsive(_) => (Event::SpectateUnresponsive, 0, 0),
        JoinerFailure::BadRoomName => (Event::SpectateRefused, 0, 0),
        JoinerFailure::CodeUnreadable(CodeError::BadVersion(v)) => {
            (Event::SpectateOtherVersion, v, 0)
        }
        JoinerFailure::CodeUnreadable(CodeError::OtherBuild { theirs }) => {
            (Event::SpectateOtherBuild, 0, theirs)
        }
        JoinerFailure::CodeUnreadable(_) => (Event::SpectateBadCode, 0, 0),
        JoinerFailure::ReplyNotSent => (Event::SpectateNoLink, 0, 0),
        JoinerFailure::GaveUp => (Event::SpectateGaveUp, 0, 0),
        JoinerFailure::Refused => (Event::WatchRefused, 0, 0),
    }
}

/// ルームなどで待ち始めてからの秒数。上限は`WAIT_CLOCK_MAX_SECS`。
/// 自動で入り直しながら何日でも待てるので`times`と違って1日を超えても0にしない。
/// `since`との差が32ビットの半分を超えたときは時計が戻ったとみなして0にする。
pub(super) fn room_waited(note: &Note, now: u64) -> u64 {
    let waited = (now as u32).wrapping_sub(note.since);
    let waited = if waited > i32::MAX as u32 {
        0
    } else {
        u64::from(waited)
    };
    waited.min(WAIT_CLOCK_MAX_SECS)
}

/// 新しいバージョンの知らせの行数。
pub const UPDATE_NOTICE_LINES: usize = 2;

/// 新しいバージョンの知らせを`out`に書く。戻り値は行数。見つかっていなければ0。
pub fn update_notice_lines(
    found: Found,
    lang: Lang,
    out: &mut [LineBuf; UPDATE_NOTICE_LINES],
) -> usize {
    let Found::Newer(version) = found else {
        return 0;
    };
    let [first, second] = out;
    first.clear();
    match version.map(Version::parts) {
        Some((major, minor, patch)) => {
            first
                .push_str(T_UPDATE_NEW_OPEN.get(lang))
                .push_u32(major)
                .push_char('.')
                .push_u32(minor)
                .push_char('.')
                .push_u32(patch)
                .push_str(T_UPDATE_NEW_CLOSE.get(lang));
        }
        None => {
            first.push_str(T_UPDATE_NEW_NO_VER.get(lang));
        }
    }
    second.clear().push_str(T_UPDATE_HOW.get(lang));
    UPDATE_NOTICE_LINES
}

/// 「相手とHiganRToolのバージョンが違います（自分 2・相手 1）。」。`mine`が自分のバージョン。
pub fn other_version_line(line: &mut LineBuf, lang: Lang, mine: u8, theirs: u8) {
    line.clear()
        .push_str(T_OTHER_VER_OPEN.get(lang))
        .push_u32(u32::from(mine))
        .push_str(T_OTHER_VER_MID.get(lang))
        .push_u32(u32::from(theirs))
        .push_str(T_OTHER_VER_CLOSE.get(lang));
}

/// バージョン違いの2行を1つの文字列にする。`String`を確保するのでゲームのスレッドでは呼ばない。
pub fn other_version_text_in(lang: Lang, mine: u8, theirs: u8) -> String {
    let mut l = LineBuf::new();
    other_version_line(&mut l, lang, mine, theirs);
    format!("{}{}", l.as_str(), T_OTHER_VER_NEXT.get(lang))
}

/// `other_version_text_in`の日本語。ログと記録に使う。ログは言語を切り替えない。
pub fn other_version_text(mine: u8, theirs: u8) -> String {
    other_version_text_in(Lang::Ja, mine, theirs)
}

/// ビルドの識別を「20261008-2100」の形で足す。日時はビルド番号を日本の時刻に直したもの（`update::build_stamp`）。0（開発用のビルド）なら「開発版」。
pub fn push_build(line: &mut LineBuf, lang: Lang, wire: u32) {
    let Some((y, mo, d, h, mi)) =
        crate::update::build_stamp(crate::update::wire_build_number(wire))
    else {
        line.push_str(T_BUILD_DEV.get(lang));
        return;
    };
    line.push_u32(y);
    for v in [mo, d] {
        if v < 10 {
            line.push_char('0');
        }
        line.push_u32(v);
    }
    line.push_char('-');
    for v in [h, mi] {
        if v < 10 {
            line.push_char('0');
        }
        line.push_u32(v);
    }
}

/// 「相手とバージョンが違います（自分 20261008-2100・相手 開発版）。」。`mine`と`theirs`はビルドの識別（`update::wire_build`）。
/// 識別にはビルド番号とDLLの中身のハッシュが入っている。番号が同じなら「相手とファイルの中身が違います。」にする。
pub fn other_build_line(line: &mut LineBuf, lang: Lang, mine: u32, theirs: u32) {
    use crate::update::wire_build_number as number;
    if number(mine) == number(theirs) {
        line.clear().push_str(T_OTHER_FILES.get(lang));
        return;
    }
    line.clear().push_str(T_OTHER_BUILD_OPEN.get(lang));
    push_build(line, lang, mine);
    line.push_str(T_OTHER_VER_MID.get(lang));
    push_build(line, lang, theirs);
    line.push_str(T_OTHER_VER_CLOSE.get(lang));
}

/// ビルド違いの2行を1つの文字列にする。`String`を確保するのでゲームのスレッドでは呼ばない。
pub fn other_build_text_in(lang: Lang, mine: u32, theirs: u32) -> String {
    let mut l = LineBuf::new();
    other_build_line(&mut l, lang, mine, theirs);
    format!("{}{}", l.as_str(), T_OTHER_VER_NEXT.get(lang))
}

/// `other_build_text_in`の日本語。ログと記録に使う。
pub fn other_build_text(mine: u32, theirs: u32) -> String {
    other_build_text_in(Lang::Ja, mine, theirs)
}

/// 「30分」。毎tick作る行にも使うので確保しない。文字は`String`を作る`code::span_text`と同じにする。
pub(super) fn push_span(line: &mut LineBuf, lang: Lang, secs: u64) {
    if secs >= 60 && secs.is_multiple_of(60) {
        line.push_u32(u32::try_from(secs / 60).unwrap_or(u32::MAX))
            .push_str(T_SPAN_MIN.get(lang));
    } else {
        line.push_u32(u32::try_from(secs).unwrap_or(u32::MAX))
            .push_str(T_SPAN_SEC.get(lang));
    }
}

/// 閉じるまでの残り時間と閉じ括弧を足す。
fn push_left(line: &mut LineBuf, lang: Lang, left_secs: u32) {
    line.push_clock(u64::from(left_secs))
        .push_str(T_FOUND_CLOSE.get(lang));
}

fn unmatched_line(line: &mut LineBuf, lang: Lang, why: NoMatch) {
    line.clear();
    match why {
        NoMatch::TimedOut => {
            line.push_str(T_UNMATCHED_OPEN.get(lang));
            push_span(line, lang, u64::from(MATCH_WAIT_MS / 1000));
            line.push_str(T_UNMATCHED_CLOSE.get(lang));
        }
        NoMatch::PeerHasNoGate => {
            line.push_str(T_NO_GATE.get(lang));
        }
        NoMatch::PeerLeft => {
            line.push_str(T_PEER_LEFT.get(lang));
        }
    }
}

/// 接続が終わった後の2行（理由と次にすること）。戻り値は行数。終わった状態でなければ0。
fn end_lines(conn: Conn, lang: Lang, out: &mut [LineBuf]) -> usize {
    let [first, second, ..] = out else {
        return 0;
    };
    let next = match conn {
        Conn::Unmatched(why) => {
            unmatched_line(first, lang, why);
            T_AGAIN
        }
        Conn::OtherVersion { theirs } => {
            other_version_line(first, lang, PROTO_VER, theirs);
            T_OTHER_VER_NEXT
        }
        Conn::OtherBuild { theirs } => {
            other_build_line(first, lang, wire_build(), theirs);
            T_OTHER_VER_NEXT
        }
        Conn::Desynced => {
            first.clear().push_str(T_DESYNC.get(lang));
            T_DESYNC_NEXT
        }
        Conn::Ended => {
            first.clear().push_str(T_ENDED.get(lang));
            T_AGAIN
        }
        Conn::Finished => {
            first.clear().push_str(T_FINISHED.get(lang));
            T_AGAIN
        }
        Conn::Waiting | Conn::Connected { .. } | Conn::Found { .. } => return 0,
    };
    second.clear().push_str(next.get(lang));
    2
}

/// メニューの下の状況の行を書く。戻り値は行数（最大`STATUS_ROWS`）。
/// 接続する前はイベントの文と待ちの行、接続した後と終わった後はその状態の行だけを出す。
pub(super) fn status_lines(
    conn: Conn,
    note: &Note,
    now: u64,
    opening: bool,
    lang: Lang,
    out: &mut [LineBuf; STATUS_ROWS],
    warn: &mut [bool; STATUS_ROWS],
) -> usize {
    match conn {
        Conn::Connected {
            seat, host, shape, ..
        } => {
            connected_line(&mut out[0], lang, seat, host, shape);
            warn[0] = false;
            1
        }
        Conn::Found {
            ready, left_secs, ..
        } => {
            found_line(&mut out[0], lang, ready, left_secs);
            warn[0] = false;
            1
        }
        Conn::Waiting => {
            let mut n = event_lines(note, lang, out, warn);
            if opening && let (Some(l), Some(w)) = (out.get_mut(n), warn.get_mut(n)) {
                l.clear().push_str(T_OPENING.get(lang));
                *w = false;
                n += 1;
            }
            if note.state == CodeState::RoomWaiting {
                if let (Some(l), Some(w)) = (out.get_mut(n), warn.get_mut(n)) {
                    if note.random {
                        random_waiting_line(l, lang, note, now);
                    } else {
                        room_waiting_line(l, lang, note, now, u32::MAX);
                    }
                    *w = false;
                    n += 1;
                }
                if let (Some(l), Some(w)) = (out.get_mut(n), warn.get_mut(n)) {
                    l.clear().push_str(if note.random {
                        T_NEXT_RANDOM_WAITING.get(lang)
                    } else {
                        T_NEXT_ROOM_WAITING.get(lang)
                    });
                    *w = false;
                    n += 1;
                }
            } else if note.state == CodeState::SpectateWaiting {
                if let (Some(l), Some(w)) = (out.get_mut(n), warn.get_mut(n)) {
                    spectate_waiting_line(l, lang, note, now, u32::MAX);
                    *w = false;
                    n += 1;
                }
            } else if note.state == CodeState::LanWaiting {
                lan_waiting_lines(note, lang, out, warn, &mut n);
            } else if note.state != CodeState::Idle && !note.state.is_room() && !note.state.is_lan()
            {
                if let (Some(l), Some(w)) = (out.get_mut(n), warn.get_mut(n)) {
                    l.clear();
                    code_summary(l, lang, note);
                    *w = false;
                    n += 1;
                }
                if let (Some(l), Some(w)) = (out.get_mut(n), warn.get_mut(n)) {
                    l.clear();
                    time_line(l, lang, note, now);
                    *w = false;
                    n += 1;
                }
            }
            n
        }
        _ => {
            let n = end_lines(conn, lang, out);
            for w in warn.iter_mut().take(n) {
                *w = true;
            }
            n
        }
    }
}

pub fn connected_line(
    line: &mut LineBuf,
    lang: Lang,
    seat: Seat,
    host: bool,
    shape: Option<(Mode, u8)>,
) {
    line.clear();
    line.push_str(T_CONNECTED_PRE.get(lang))
        .push_str(match seat {
            Seat::P1 => "1P",
            Seat::P2 => "2P",
        });
    if host {
        line.push_str(T_HOST.get(lang))
            .push_str(T_CONNECTED_POST.get(lang).trim_start());
    } else {
        line.push_str(T_CONNECTED_POST.get(lang));
    }
    match shape {
        Some((Mode::Rollback, d)) => {
            line.push_str(T_CONNECTED_SHAPE_OPEN.get(lang))
                .push_str(T_ROLLBACK.get(lang))
                .push_u32(u32::from(d))
                .push_str(T_CONNECTED_SHAPE_CLOSE.get(lang));
        }
        Some((Mode::Delay, d)) => {
            line.push_str(T_CONNECTED_SHAPE_OPEN.get(lang))
                .push_str(T_DELAY.get(lang))
                .push_u32(u32::from(d))
                .push_str(T_CONNECTED_SHAPE_CLOSE.get(lang));
        }
        None => {}
    }
}

/// 「相手が見つかりました（閉じるまで 9:59）」。
/// 自分がもう選んでいれば（`ready`）相手が選ぶのを待っているという文になる。
pub(super) fn found_line(line: &mut LineBuf, lang: Lang, ready: bool, left_secs: u32) {
    line.clear().push_str(if ready {
        T_FOUND_READY.get(lang)
    } else {
        T_FOUND.get(lang)
    });
    push_left(line, lang, left_secs);
}

/// 左上の行をマッチ中の行と同じ場所と文字（上の枠の左。GDIの小さい文字）で描くかどうか。相手を待っている間の1行がそうなる。
/// trueなら`corner_lines`は1行だけを返す。`stall_block`の警告が出る場面ではfalse。
pub fn corner_is_band(conn: Conn, note: &Note, stall: Option<Stall>) -> bool {
    conn == Conn::Waiting
        && matches!(
            note.state,
            CodeState::RoomWaiting
                | CodeState::SpectateWaiting
                | CodeState::LanWaiting
                | CodeState::Offered
                | CodeState::Replied
                | CodeState::Linking
        )
        && stall_route(note, stall).is_none()
}

/// 接続の警告を出す理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallWhy {
    /// 10秒の間に相手から1通も届かなかった。自分が送ったものが跳ね返ってきただけのとき（`FailReason::SameNonce`）も含める。
    NothingReceived,
    /// 相手から届いてはいるが、10秒で接続の手順が終わらなかった。
    NoHandshake,
    /// 時間切れの前に出す予告。相手のコードを読んで両方とも直接接続できないネットワーク種別だと分かったときに出す。
    /// 予測は外れることがあるので接続の手順は続ける。
    Predicted,
}

/// 接続に手間取っているときに左上へ出す警告の材料（`stall_block`）。
/// 作るのは次のどちらかのとき:
/// - 接続の手順が時間切れで1回以上作り直された
/// - 両方とも直接接続できないネットワーク種別だと分かった
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stall {
    pub why: StallWhy,
    /// 警告の文の種類。自分と相手のネットワーク種別から`nat::choose`が選ぶ。
    pub fail: FailKind,
}

impl Stall {
    /// 作り直しの回数と理由（`Link::restarts()`）から作る。まだ作り直していなければ`None`。
    /// バージョン違いとビルド違いも`None`。作り直さずに終わり、`Conn::OtherVersion`か`Conn::OtherBuild`の行を出す。
    pub fn from_restarts(r: Restarts, fail: FailKind) -> Option<Stall> {
        if r.count == 0 {
            return None;
        }
        let why = match r.last?.0 {
            FailReason::SameNonce | FailReason::NothingReceived => StallWhy::NothingReceived,
            FailReason::NoHandshake => StallWhy::NoHandshake,
            FailReason::OtherVersion { .. } | FailReason::OtherBuild { .. } => return None,
        };
        Some(Stall { why, fail })
    }

    /// 時間切れの前の予告を作る。両方ともシンメトリックNATのときだけ`Some`。ほかの組み合わせは時間切れになるまで待つ。
    pub fn predicted(fail: FailKind) -> Option<Stall> {
        (fail == FailKind::BothSymmetric).then_some(Stall {
            why: StallWhy::Predicted,
            fail,
        })
    }
}

/// 相手との接続の方法。警告の次にすることの文が変わる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StallRoute {
    /// 接続コード。
    Code,
    /// ルームマッチかランダムマッチ。
    Room,
}

/// 警告を出す場面なら`stall`と接続の方法を返す。出すのは今の相手へ接続しに行っている間だけ。
/// 相手を待っているだけの間（`Offered`・`RoomWaiting`など）は出さない。このとき作り直しの回数が残っていても候補のないセッションか前の相手のセッションのもの。
fn stall_route(note: &Note, stall: Option<Stall>) -> Option<(Stall, StallRoute)> {
    let st = stall?;
    match note.state {
        CodeState::Replied | CodeState::Linking => Some((st, StallRoute::Code)),
        CodeState::RoomLinking => Some((st, StallRoute::Room)),
        // 観戦者は対戦する側のセッションの作り直しの回数を持たない。
        CodeState::Offered
        | CodeState::RoomWaiting
        | CodeState::LanWaiting
        | CodeState::LanLinking
        | CodeState::Idle
        | CodeState::RoomJoining
        | CodeState::SpectateJoining
        | CodeState::SpectateWaiting
        | CodeState::SpectateLinking
        | CodeState::SpectateIdle => None,
    }
}

/// 相手から届いているのに接続できず、ネットワーク種別からも原因が分からないときの3行（理由と待った時間・次にすること・READMEの項）。
fn stall_pair(out: &mut [LineBuf], lang: Lang, note: &Note, now: u64, route: StallRoute) -> usize {
    let [l0, l1, l2, ..] = out else {
        return 0;
    };
    l0.push_str(T_STALL_NO_HANDSHAKE.get(lang));
    l0.push_str(T_WAITED.get(lang));
    match route {
        StallRoute::Code => {
            let (waited, remain) = times(note, now);
            l0.push_clock(waited)
                .push_str(T_STALL_REMAIN.get(lang))
                .push_clock(remain);
        }
        StallRoute::Room => {
            l0.push_clock(room_waited(note, now));
        }
    }
    l0.push_str(T_STALL_CLOSE.get(lang));
    let next = match route {
        StallRoute::Room if note.random => T_STALL_NEXT_RANDOM,
        StallRoute::Room => T_STALL_NEXT_ROOM,
        StallRoute::Code => T_STALL_NEXT_CODE,
    };
    l1.push_str(next.get(lang));
    l2.push_str(T_STALL_REF.get(lang));
    3
}

/// 接続できない理由の文を書く。見出し・理由・次にすること・READMEの項の順。戻り値は行数。
pub(super) fn fail_block(out: &mut [LineBuf; STALL_ROWS], lang: Lang, fail: FailKind) -> usize {
    let (head, lines, reference): (Tx, [Option<Tx>; 3], Tx) = match fail {
        FailKind::Unknown => (
            T_FAIL_HEAD,
            [Some(T_FAIL1_A), Some(T_FAIL1_B), None],
            T_FAIL1_REF,
        ),
        FailKind::PeerSymmetricNoUpnp => (
            T_FAIL_HEAD,
            [Some(T_FAIL2_A), Some(T_FAIL2_B), None],
            T_FAIL2_REF,
        ),
        FailKind::OwnSymmetric => (
            T_FAIL_HEAD,
            [Some(T_FAIL3_A), Some(T_FAIL3_B), Some(T_FAIL3_C)],
            T_FAIL3_REF,
        ),
        FailKind::BothSymmetric => (T_FAIL_HEAD_NO, [Some(T_FAIL4_A), None, None], T_FAIL4_REF),
    };
    let mut n = 0;
    for t in [Some(head)]
        .into_iter()
        .chain(lines)
        .chain([Some(reference)])
        .flatten()
    {
        if let Some(l) = out.get_mut(n) {
            l.push_str(t.get(lang));
            n += 1;
        }
    }
    n
}

/// 警告の行数の上限（見出し1・理由と次にすること3・READMEの項1）。
pub const STALL_ROWS: usize = 5;

/// 接続に手間取っているときの左上の警告を書く。ゲームの文字で描く。戻り値は行数。
/// 警告の場面でなければ0を返し、左上には`corner_lines`の行を出す。警告の場面では`corner_lines`が0を返すので両方が出ることはない。
///
/// 文は`nat::FailKind`の4種類。
/// 相手から届いているのにネットワーク種別から原因が分からないときだけは`stall_pair`の文にする。`FailKind`の文は「届かない」という内容で事実と違ってしまうため。
pub fn stall_block(
    conn: Conn,
    note: &Note,
    now: u64,
    stall: Option<Stall>,
    lang: Lang,
    out: &mut [LineBuf; STALL_ROWS],
    styles: &mut [RowStyle; STALL_ROWS],
) -> usize {
    for l in out.iter_mut() {
        l.clear();
    }
    if conn != Conn::Waiting {
        return 0;
    }
    let Some((st, route)) = stall_route(note, stall) else {
        return 0;
    };
    let n = if st.why == StallWhy::NoHandshake && st.fail == FailKind::Unknown {
        stall_pair(out, lang, note, now, route)
    } else {
        fail_block(out, lang, st.fail)
    };
    for s in styles.iter_mut().take(n) {
        *s = RowStyle::Warn;
    }
    n
}

/// 対戦の後に接続が終わり、「妖怪 対 妖怪」の画面へ戻す間とその後に左上へ出す2行。
/// `Conn::Finished`の行と違うのは1行目だけで、終わった理由を詳しく書く。
pub fn return_lines(
    why: Why,
    lang: Lang,
    out: &mut [LineBuf; 2],
    styles: &mut [RowStyle; 2],
) -> usize {
    out[0].clear().push_str(
        match why {
            Why::PeerLeft => T_RETURN_PEER_LEFT,
            Why::Lost => T_RETURN_LOST,
            Why::SelfCut => T_RETURN_SELF_CUT,
        }
        .get(lang),
    );
    out[1].clear().push_str(T_AGAIN.get(lang));
    *styles = [RowStyle::Warn; 2];
    2
}

/// メニューを閉じている間に左上へ出す行を書く。戻り値は行数。
/// - 成立した: 1行。両者とも自動で難易度の画面まで進む（`ui_entry::advance`）ので次にすることは出さない
/// - 接続したが成立の前: 2行（状況と次にすること）
/// - 相手を待っている: 1行（待った時間）。描く場所は`corner_is_band`で決まる
/// - ルームなどに入る途中・接続の途中: 2行（観戦者が接続している間は1行）
/// - 待ちが失敗で終わった・接続が終わった: 理由と次にすることの最大2行
/// - 出すものがない・`stall_block`の警告が出る場面: 0行
pub fn corner_lines(
    conn: Conn,
    note: &Note,
    now: u64,
    stall: Option<Stall>,
    lang: Lang,
    out: &mut [LineBuf; 2],
    styles: &mut [RowStyle; 2],
) -> usize {
    out[0].clear();
    out[1].clear();
    match conn {
        Conn::Connected {
            seat, host, shape, ..
        } => {
            connected_line(&mut out[0], lang, seat, host, shape);
            styles[0] = RowStyle::Normal;
            1
        }
        Conn::Found {
            ready, left_secs, ..
        } => {
            found_line(&mut out[0], lang, ready, left_secs);
            styles[0] = RowStyle::Normal;
            out[1].push_str(if ready {
                T_NEXT_FOUND_READY.get(lang)
            } else {
                T_NEXT_FOUND.get(lang)
            });
            styles[1] = RowStyle::Hint;
            2
        }
        Conn::Waiting => {
            // 警告は複数行なので`stall_block`が書く。
            if stall_route(note, stall).is_some() {
                return 0;
            }
            match note.state {
                CodeState::Idle | CodeState::SpectateIdle => {
                    // ルームなどで待つ間は別のモードで遊べる。待ちが失敗で終わったら、その理由と次にすることを左上にも出す（`Event::is_room_trouble`）。
                    if !note.event.is_room_trouble() {
                        return 0;
                    }
                    let mut warn = [false; 2];
                    let k = event_lines(note, lang, out, &mut warn);
                    for (s, w) in styles.iter_mut().zip(warn) {
                        *s = if w { RowStyle::Warn } else { RowStyle::Normal };
                    }
                    return k;
                }
                CodeState::RoomJoining | CodeState::RoomLinking | CodeState::SpectateJoining => {
                    let text = match note.state {
                        CodeState::RoomLinking if note.random => T_RANDOM_LINKING,
                        CodeState::RoomLinking => T_ROOM_LINKING,
                        // 観戦コードとLANの経路ではこの間`Event::None`のまま。ルームには入らないので文を変える。
                        CodeState::SpectateJoining if note.event == Event::None => T_HOST_JOINING,
                        _ => T_ROOM_JOINING,
                    };
                    out[0].push_str(text.get(lang));
                    out[1].push_str(T_NEXT_LINKING.get(lang));
                    styles[0] = RowStyle::Normal;
                    styles[1] = RowStyle::Hint;
                    return 2;
                }
                CodeState::LanLinking => {
                    out[0].push_str(T_LAN_LINKING.get(lang));
                    out[1].push_str(T_NEXT_LINKING.get(lang));
                    styles[0] = RowStyle::Normal;
                    styles[1] = RowStyle::Hint;
                    return 2;
                }
                CodeState::LanWaiting => {
                    out[0]
                        .push_str(T_LAN_WAITING_BAND.get(lang))
                        .push_char(' ')
                        .push_clock(room_waited(note, now));
                    styles[0] = RowStyle::Normal;
                    return 1;
                }
                CodeState::SpectateLinking => {
                    spectate_peer_line(&mut out[0], lang, note);
                    styles[0] = RowStyle::Normal;
                    return 1;
                }
                CodeState::SpectateWaiting => {
                    spectate_waiting_line(&mut out[0], lang, note, now, spectate_band_cells(lang));
                    styles[0] = RowStyle::Normal;
                    return 1;
                }
                // 1行だけにする。`corner_is_band`の場所には2行目を置けない。
                CodeState::RoomWaiting => {
                    if note.random {
                        random_waiting_line(&mut out[0], lang, note, now);
                    } else {
                        room_waiting_line(&mut out[0], lang, note, now, room_band_cells(lang));
                    }
                    styles[0] = RowStyle::Normal;
                    return 1;
                }
                CodeState::Offered | CodeState::Replied | CodeState::Linking => {}
            }
            let (waited, remain) = times(note, now);
            out[0]
                .push_str(T_WAITING.get(lang))
                .push_clock(waited)
                .push_str(T_WAITING_REMAIN.get(lang))
                .push_clock(remain);
            styles[0] = RowStyle::Normal;
            1
        }
        _ => {
            let n = end_lines(conn, lang, out);
            for s in styles.iter_mut().take(n) {
                *s = RowStyle::Warn;
            }
            n
        }
    }
}
