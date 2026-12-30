//! メニューのLANの項目からネットワークを開く部分。

use core::sync::atomic::{AtomicU32, Ordering};
use std::net::Ipv4Addr;
use std::sync::Arc;

use higanr_core::guard::Scope;
use higanr_core::lan_proto::Ver;
use higanr_core::net_menu::Conn;

use super::net_close::{SPECTATE_AFTER, release_slot};
use super::net_open::{
    OPEN_BUSY, OPEN_DONE, OPEN_IDLE, OPEN_STATE, default_nonce, publish_internal, request_spectate,
    spawn_open,
};
use super::{LAZY, LazyNet, Slot, game_net_note, game_net_problem};
use crate::adapters_win;
use crate::lan_link::{self, LanBridge, LanEnv, LanRole};
use crate::net_config::{Bind, DEFAULT_BIND_PORT, NetSettings};
use crate::net_udp;
use crate::net_ui::LanAsk;
use crate::spectate_join;

#[cfg(test)]
use super::initial_lan_addr;
#[cfg(test)]
use super::net_open::code_clips;
#[cfg(test)]
use crate::clipboard::Clipboard;
#[cfg(test)]
use higanr_core::lan_addr::LanAddr;

// ---- LAN ----
//
// メニューのLANの項目（「ホスト」「クライアント」「観戦」）を選ぶと、LANで接続コードを相手とやり取りする「運び手」のスレッド（`lan_link`）を作る。
// - ホスト・クライアント: 運び手が受付用受信ソケットか申し込みで相手を見つける。参加が決まってからゲームのネットワークを開かせる（`lan_open_net` → 開くスレッド → 監視の処理）
// - 観戦: 運び手が対戦のホストから観戦コードを受け、ゲームのスレッドに観戦者のネットワークを開かせる（`lan_start_watch` → `lan_watch_poll`）
//
// ゲームのスレッドがするのは、項目を決定したtickに運び手を1本作ること（`request_lan`）と、毎tickにアトミック変数を1つ読むこと（`lan_watch_poll`）だけ。

/// LANの接続でゲームのネットワークを開く頼み（運び手が出し、開くスレッドが1度だけ取る）。
pub(super) struct LanOpen {
    /// 対戦用受信ソケットを開く自分のLANのアドレス（ホストは申し込みが届いたアドレス、クライアントは申し込み先へ届くアドレス）。
    pub(super) ip: Ipv4Addr,
    /// ゲームのネットワークの範囲（`Scope::lan_via`。VPNのアドレスならそのVPNのネットワークを足した範囲）。
    pub(super) scope: Scope,
    pub(super) role: LanRole,
    pub(super) bridge: Arc<LanBridge>,
}
pub(super) static LAN_OPEN: std::sync::Mutex<Option<LanOpen>> = std::sync::Mutex::new(None);

/// 運び手が受けたLANの観戦コード。観戦者のネットワークを開くスレッドが1度だけ取る。古いもの（`LAN_WATCH_FRESH`）は使わない。
pub(super) static LAN_WATCH: std::sync::Mutex<Option<LanWatch>> = std::sync::Mutex::new(None);

pub(super) struct LanWatch {
    pub(super) code: String,
    pub(super) ip: Ipv4Addr,
    pub(super) scope: Scope,
    /// 運び手が観戦コードを置いた時刻。
    pub(super) at: std::time::Instant,
}
/// 運び手が対戦のホストから観戦コードを受けたかどうか。1ならゲームのスレッドが観戦者のネットワークを開く頼みを出して0に戻す。
static LAN_WATCH_READY: AtomicU32 = AtomicU32::new(0);
/// 運び手が観戦コードを置いてから、観戦者のネットワークを開くスレッドが取るまでの上限。過ぎたものは使わない。別の観戦に混ざらないようにするため。
pub(super) const LAN_WATCH_FRESH: std::time::Duration = std::time::Duration::from_secs(20);

/// 役割の乱数の最上位ビット。乱数の大きい方が対戦のホストになるので、LANのホストは1、クライアントは0にする。
/// LANのホストをいつも対戦のホスト（観戦コードを出す側）にするため。
const LAN_HOST_BIT: u64 = 1 << 63;

/// LANの接続で使う設定。この接続だけのもので、iniは書き換えない。
/// 自分のLANのアドレス`ip`で開き、ポートはOSが選ぶ。STUN・UPnP・IPv6・ルームサーバーは使わない。
/// `scope`: 通信の範囲。lanか、VPNのネットワークを足したlan / `role`: あれば役割の乱数をこの役に合わせて決める
pub(super) fn lan_net_settings(
    mut s: NetSettings,
    ip: Ipv4Addr,
    scope: Scope,
    role: Option<LanRole>,
) -> NetSettings {
    s.scope = scope;
    s.bind = Bind::Fixed(std::net::SocketAddr::new(std::net::IpAddr::V4(ip), 0));
    s.stun = None;
    s.stun2 = None;
    s.upnp = false;
    s.ipv6 = false;
    s.room_server = None;
    s.room = None;
    match role {
        Some(LanRole::Host) => s.role_nonce = Some(default_nonce() | LAN_HOST_BIT),
        Some(LanRole::Client) => s.role_nonce = Some(default_nonce() & !LAN_HOST_BIT),
        None => {}
    }
    s
}

/// 運び手に渡す材料を作る。ゲームのスレッドで呼ぶ。メモリを確保するが、項目を決定したtickに1回だけ。
fn lan_env(lazy: &'static LazyNet) -> LanEnv {
    let s = lazy.settings_now();
    // 待ち受けのポートはiniの`bind`のポート（`auto:ポート`か、ポートを書いた固定のアドレス）。なければ既定。
    let port = match s.bind {
        Bind::Auto(p) => p,
        Bind::Fixed(a) if a.port() != 0 => a.port(),
        Bind::Fixed(_) => DEFAULT_BIND_PORT,
    };
    LanEnv {
        link: Arc::clone(&lazy.link),
        ver: Ver {
            proto: higanr_core::wire::PROTO_VER,
            build: higanr_core::update::wire_build(),
        },
        watch_ok: s.spectate.is_some(),
        port,
        reply_wait_ms: higanr_core::lan_proto::HOST_WAIT_REPLY_MS,
        addresses: Box::new(|| {
            adapters_win::list().map(|l| higanr_core::adapter_pick::host_addresses(&l))
        }),
        vpn_links: Box::new(|| {
            adapters_win::list()
                .map(|l| higanr_core::adapter_pick::vpn_links(&l))
                .unwrap_or_default()
        }),
        net_free: Box::new(|| OPEN_STATE.load(Ordering::SeqCst) == OPEN_IDLE),
        open_net: Box::new(lan_open_net),
        start_watch: Box::new(lan_start_watch),
        note: Box::new(lan_note),
        id: default_nonce() as u32,
        unix: net_udp::now_unix,
        stop: Arc::new(core::sync::atomic::AtomicBool::new(false)),
    }
}

/// 運び手の文を本ログと「ネットワーク」の詳細に書く。
pub(super) fn lan_note(line: String) {
    crate::main_log::push(line.clone());
    game_net_note(line);
}

/// 運び手が呼ぶ。ゲームのネットワークをLANの設定で開くスレッドを作って戻る。開き終わるとゲームのスレッドが次のtickで組み込む。
/// ネットワークがほかの用で使われていれば断る。
fn lan_open_net(
    ip: Ipv4Addr,
    scope: Scope,
    role: LanRole,
    bridge: Arc<LanBridge>,
) -> Result<(), String> {
    let lazy = LAZY
        .get()
        .ok_or("ゲーム内のメニューが置かれていない".to_string())?;
    if OPEN_STATE
        .compare_exchange(OPEN_IDLE, OPEN_BUSY, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("ネットワークがほかの用で使われている".to_string());
    }
    SPECTATE_AFTER.store(0, Ordering::SeqCst);
    *LAN_OPEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(LanOpen {
        ip,
        scope,
        role,
        bridge,
    });
    spawn_open(lazy, false);
    Ok(())
}

/// 運び手が呼ぶ。対戦のホストから受けた観戦コードを保存し、ゲームのスレッドに観戦者のネットワークを開かせる（`lan_watch_poll`）。
fn lan_start_watch(code: String, ip: Ipv4Addr, scope: Scope) -> Result<(), String> {
    *LAN_WATCH.lock().unwrap_or_else(|e| e.into_inner()) = Some(LanWatch {
        code,
        ip,
        scope,
        at: std::time::Instant::now(),
    });
    LAN_WATCH_READY.store(1, Ordering::SeqCst);
    Ok(())
}

/// ゲームのスレッドが毎tick呼ぶ。運び手が観戦コードを受けていれば観戦者のネットワークを開く頼みを出す。受けていなければアトミック変数を1つ読むだけ。
pub(super) fn lan_watch_poll() {
    if LAN_WATCH_READY.load(Ordering::Relaxed) != 0
        && LAN_WATCH_READY.swap(0, Ordering::SeqCst) != 0
    {
        request_spectate();
    }
}

fn lan_done(end: lan_link::End) {
    game_net_note(format!("LAN: 運び手の務めを終えた（{end:?}）"));
}

/// メニューのLANの項目が決定されたときにゲームのスレッドが呼ぶ。運び手のスレッドを作る。もう動いていれば頼みを捨てる。
/// 相手を待っているだけの対戦か終わった観戦のセッションが残っていれば手放す。対戦のホストの受信ポートを空けるため。
/// 運び手は後始末が済むのを待ってから受信ポートを開く。
pub(super) fn request_lan(ask: LanAsk) {
    let Some(lazy) = LAZY.get() else {
        return;
    };
    if lan_link::is_active() {
        game_net_note("LAN: 動いている運び手があるので、頼みを読み捨てた".to_string());
        return;
    }
    if OPEN_STATE.load(Ordering::SeqCst) == OPEN_DONE {
        release_slot(|s| match s {
            Slot::Play(p) => matches!(p.np.ui_conn(0).0, Conn::Waiting),
            Slot::Watch(w) => w.wp.is_ended() && spectate_join::finished(),
        });
    }
    let env = lan_env(lazy);
    let spawned = match ask {
        LanAsk::Host => lan_link::spawn("higanr-lan", env, lan_link::run_host, lan_done),
        LanAsk::Client(a) => lan_link::spawn(
            "higanr-lan",
            env,
            move |e| lan_link::run_client(e, a),
            lan_done,
        ),
        LanAsk::Watch(a) => lan_link::spawn(
            "higanr-lan",
            env,
            move |e| lan_link::run_watch(e, a),
            lan_done,
        ),
    };
    match spawned {
        Ok(true) => {}
        Ok(false) => game_net_note("LAN: 動いている運び手があるので、頼みを読み捨てた".to_string()),
        Err(e) => {
            game_net_problem(e);
            let seq = lazy.link.note().map_or(1, |n| n.seq.wrapping_add(1));
            publish_internal(&lazy.link, seq);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_connections_open_on_the_lan_address_with_no_internet_helpers() {
        let base = crate::net_config::from_text(
            "[netplay]\nenable = 1\nscope = internet\nbind = auto:17723\ncode_side = game\nclipboard = file\nroom_server = https://rooms.example\nstun = stun.example.test:3478\nstun2 = stun.example.test:3479\nupnp = on\nipv6 = on\n",
        )
        .unwrap()
        .unwrap();
        assert!(base.stun.is_some() && base.upnp && base.ipv6 && base.room_server.is_some());
        let ip = Ipv4Addr::new(192, 168, 7, 20);
        let h = lan_net_settings(base.clone(), ip, Scope::Lan, Some(LanRole::Host));
        let c = lan_net_settings(base.clone(), ip, Scope::Lan, Some(LanRole::Client));
        for s in [&h, &c] {
            assert_eq!(s.scope, Scope::Lan);
            assert_eq!(
                s.bind,
                Bind::Fixed(std::net::SocketAddr::new(std::net::IpAddr::V4(ip), 0))
            );
            assert!(s.stun.is_none() && s.stun2.is_none(), "STUN を使う");
            assert!(!s.upnp && !s.ipv6, "UPnP か IPv6 を使う");
            assert!(s.room_server.is_none(), "ルームサーバーを使う");
            // それ以外の設定（名前・形）はそのまま。
            assert_eq!(s.name, base.name);
            assert_eq!(s.mode, base.mode);
        }
        for _ in 0..50 {
            let h = lan_net_settings(base.clone(), ip, Scope::Lan, Some(LanRole::Host));
            let c = lan_net_settings(base.clone(), ip, Scope::Lan, Some(LanRole::Client));
            assert!(
                h.role_nonce.unwrap() > c.role_nonce.unwrap(),
                "ホストが役割の乱数で勝てない"
            );
        }
        // 観戦者の設定は役割の乱数を替えない。
        let w = lan_net_settings(base.clone(), ip, Scope::Lan, None);
        assert_eq!(w.role_nonce, base.role_nonce);
        assert_eq!(w.scope, Scope::Lan);
        // VPNの接続は運び手が決めた範囲（VPNのネットワークを足したlan）で開く。ほかの設定は同じ。
        let vpn_ip = Ipv4Addr::new(26, 12, 34, 56);
        let wide = Scope::LanVpn(higanr_core::vpn_net::Net4::new(vpn_ip, 8).unwrap());
        for role in [Some(LanRole::Host), Some(LanRole::Client), None] {
            let v = lan_net_settings(base.clone(), vpn_ip, wide, role);
            assert_eq!(v.scope, wide);
            assert_eq!(
                v.bind,
                Bind::Fixed(std::net::SocketAddr::new(std::net::IpAddr::V4(vpn_ip), 0))
            );
            assert!(v.stun.is_none() && !v.upnp && !v.ipv6 && v.room_server.is_none());
        }
    }

    // VPNのネットワークは検査するPCによって違うので、LANの中の値とどのVPNにもない値だけを見る。
    #[test]
    fn the_remembered_lan_address_starts_the_input_only_when_it_is_usable() {
        let at = |s: &str| {
            Some(LanAddr {
                ip: s.parse().unwrap(),
                port: 19000,
            })
        };
        assert!(initial_lan_addr(None).is_empty());
        assert_eq!(
            initial_lan_addr(at("192.168.0.2")).as_str(),
            "192.168.0.2:19000"
        );
        assert_eq!(initial_lan_addr(at("10.9.8.7")).as_str(), "10.9.8.7:19000");
        // このPCのVPNにあるはずのないグローバルアドレスは初期値にしない。
        assert!(initial_lan_addr(at("8.8.8.8")).is_empty());
    }

    #[test]
    fn a_lan_connection_trades_codes_through_the_carrier_and_copies_the_watch_code_for_people() {
        use crate::clipboard::fake::FakeClipboard;
        let human = FakeClipboard::default();
        let h = human.clone();
        let bridge = LanBridge::new();
        let (mut clip, spectate) =
            code_clips(Some(&bridge), move || Ok(Box::new(h) as Box<dyn Clipboard>)).unwrap();
        clip.write("CONNECT-CODE").unwrap();
        assert_eq!(bridge.take_outgoing().as_deref(), Some("CONNECT-CODE"));
        assert!(
            human.writes().is_empty(),
            "接続コードを人のクリップボードへ書いた"
        );
        spectate
            .expect("観戦コードの書き先が無い")
            .write("WATCH-CODE")
            .unwrap();
        assert_eq!(human.writes(), vec!["WATCH-CODE".to_string()]);
        assert!(bridge.take_outgoing().is_none());
        // 人のクリップボードを開けなくてもLANの接続は開く（観戦コードのコピーだけができない）。
        let (_, none) = code_clips(Some(&bridge), || Err("開けない".to_string())).unwrap();
        assert!(none.is_none());
        // LANでない接続: 運び先は人のクリップボード。観戦コードも同じ所へ書く。
        let other = FakeClipboard::default();
        let o = other.clone();
        let (mut clip, spectate) =
            code_clips(None, move || Ok(Box::new(o) as Box<dyn Clipboard>)).unwrap();
        clip.write("CODE").unwrap();
        assert_eq!(other.writes(), vec!["CODE".to_string()]);
        assert!(spectate.is_none());
        assert!(code_clips(None, || Err("開けない".to_string())).is_err());
    }
}
