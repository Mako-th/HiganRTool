//! HiganRTool.dll。花映塚（th09.exe）に注入されるDLLの入口。
//!
//! 起動の流れ:
//! 1. `DllMain`: ゲームの主スレッドが走る前でないと間に合わない書き換えをして、読み取りのスレッドを作る
//! 2. 読み取りのスレッド: 自分が入ったexeが花映塚1.50aかどうかと、地点の表（`th09_addr.rs`）の期待バイト列を照合する。ここでは読むだけ
//! 3. 照合が全部合えば入力の地点`0x0043112D`の`call`の飛び先（rel32の4バイト）を自前の入口（`stub.rs`）へ向ける。1つでも違えば書かない
//! 4. 入口は1 tickごとの記録をリングバッファに書いて元の飛び先へ進む。台本かネットワークを使う実行ではここから`script_win::script_on_tick`も呼ぶ
//! 5. 読み取りのスレッドはリングバッファを読み、DLLと同じフォルダの`logs\`にログを書く（詳細なログではCSVも）。ファイル名は起動ごとに別
//!
//! `DllMain`はローダーロックの下で走る。待つ処理・ネットワーク・ウィンドウの作成をしない。
//! `DllMain`でゲームのコードを書くのは起動直後の書き換え（`startup_patch`を使うもの）・パッドの十字キー・メニューの保存・マッチ終了時のメニューの縁取り。
//! ローダーはゲームを`CREATE_SUSPENDED`で作り、`LoadLibraryW`が戻るまで主スレッドを走らせない。ゲームのコードを誰も実行していないと分かっているのはこの間だけ。
//!
//! unsafeは`*_win.rs`・`stub.rs`・`draw.rs`などWin32とアセンブリの層だけで使う。ほかのモジュールは`#![forbid(unsafe_code)]`。

// ネットワークアダプターの一覧。`bind = auto`で経路を取得できないときと、LANのホストが自分のアドレスを見せるときに使う。
mod adapters_win;
// 確保・解放の入口にdetourを書くための部品。rollbackが使う。
mod alloc_sites;
// 起動直後のリフレッシュレートの計測の書き換え。デバイスが失われていたら計測を打ち切る。
mod calib_guard_win;
// ゲーム内メニューで接続コードをコピーする・貼る部分。
mod clipboard;
mod clipboard_win;
mod copies;
mod crash_win;
// 読み込まれているd3d8.dllの場所とバージョン情報（本ログの1行）。
mod d3d8_info_win;
mod detour;
// ディレイや同期方式を変えるキー（Ctrl+数字など）。
mod digit_keys;
mod digit_keys_win;
mod draw;
// マッチ終了時のメニューの項目に付ける1P・2Pの縁取り。描き方は`higanr_core::end_outline`。
mod end_outline_win;
mod feeds;
// メニューの入力欄のコピーと貼り付け。クリップボードは短命のスレッドで読み書きする。
mod field_clip;
// fpsの表示の測り方の差し替え。フレームを始めた時刻で測る。
mod fps_win;
mod hook;
mod hook_win;
// LAN対戦の接続コードを相手と受け渡すスレッド。
mod lan_link;
// 接続1回ごとの本ログの行（接続・stallの内訳・RTT・観戦者の出入り）。
mod link_log;
// 一覧の画面の接続を受け持つスレッドの共通の部分。
mod list_feed;
// ルーム名ごとの一覧の画面の接続。
mod lobby_feed;
// ルーム名ごとの一覧へ試合中の1件を載せるスレッド。
mod lobby_post;
mod log_mode;
mod menu_watch;
// ゲームのメニューから保存するリプレイ。長い試合で落ちる不具合を避け、HiganRToolの印を足す。
mod menu_save;
mod menu_save_win;
mod menu_watch_win;
mod names;
mod net_code;
// ゲーム内メニューの監視の処理（`code_side = game`）。
mod net_code_game;
mod net_config;
mod net_game;
mod net_portrait;
mod net_ring;
// ルームサーバーとの送受信。
// 製品のビルドでは使わない関数が残るのでdead_codeを許す。
#[cfg_attr(not(test), allow(dead_code))]
mod net_room;
mod net_select;
mod net_udp;
// ゲーム内メニューのうちゲームのスレッドで動く部分と、描く行の受け渡し。
mod net_ui;
mod net_watch;
mod net_win;
mod netplay;
// 接続したときの知らせ（音とタスクバーの点滅）。
mod notify_win;
mod observe;
// 文字の描画。D3D8とGDIの呼び出しは`overlay_win.rs`。
mod overlay;
mod overlay_win;
// フレームの進め方（60 fpsの待ち）と、入力から画面の差し替え（Present）までの時刻の記録。
mod pacing;
mod pacing_win;
// デバイスが失われている間メインループを10 msずつ寝させる書き換え。
mod lost_sleep_win;
// リリカの2Pカラーで9面に入ると終了する花映塚の不具合の修正（iniの`[bugs]`）。
mod lyrica_color_win;
mod main_log;
mod match_events;
// パッドの十字キー（POVハット）を方向の入力に足す。
mod pad_extra;
mod pad_extra_win;
mod probe;
mod record_win;
// 自分のPCのVPNのネットワークのスナップショット。LANのアドレスの入力が使う。
mod vpn_snap;
// リプレイの自動保存。
mod replay_save;
mod replay_save_win;
// 素の花映塚でのリプレイの再生の監視。
mod replay_watch;
mod replay_watch_win;
// rollbackでコピーして書き戻す範囲の表。
mod rollback_layout;
// rollbackを本物のゲームで動かす部品。Win32とゲームのメモリは`rollback_play_win.rs`。
// ステートマシンは`netplay/rollback.rs`が進める。`script_win.rs`が走査のラッパのフック・入力の地点・Presentの後から呼ぶ。
mod rollback_play;
mod rollback_play_win;
#[cfg(test)]
mod rollback_testkit;
// 番号つきのリングバッファから新しい件を順に読む。
mod ring_read;
// 進め直しの間の出力（SE・BGM・文字の数）の扱い。
mod rollback_resim;
mod rollback_win;
// ルームサーバーのWebSocket（WinHTTP）。`net_room`が使う。dead_codeを許す理由も`net_room`と同じ。
#[cfg_attr(not(test), allow(dead_code))]
mod room_win;
// 配布するバージョンでiniがなければ配布用のiniと同じ中身をDLLのフォルダへ書き出す（起動時に1回）。
mod ini_seed;
// メニューで決定した設定をiniの該当の1行へ書き戻す。以前のバージョンの別ファイルも引き継ぐ。
mod ini_save;
mod script_watch;
mod script_win;
mod scripted;
// スレッドの間で固定長の値を渡すバッファ（seqlock）。
mod seq_box;
mod session;
// 自分のPCにだけゲーム自身のスクリーンショットを撮らせるキー（P・Home）。
mod shot_key;
mod shot_key_win;
mod shot_win;
mod shots;
// ローダーのウィンドウ（status.txt）に出す文の日本語と英語。
mod show_text;
mod sites;
// 対戦のホストから観戦者への配信。ゲームのスレッドがリングバッファに書き、受信スレッドが観戦者へ送る。
mod spectate_host;
// インターネット越しの観戦（観戦者の側）。観戦の「ルームマッチ」を選んだ人のゲームが観戦用のルームへ入る。
// 対戦のホストの観戦用のコードを受け取り、返答を出してJOINを始めさせる。
mod spectate_join;
// インターネット越しの観戦（配信する側）。対戦のホストが観戦用のルームで観戦者の返答を待ち、受信スレッドに穴あけを頼む。
mod spectate_offer;
// 2人のどちらかが観戦を許可していないルームマッチで対戦のホストが観戦用のルームの観戦者に断りを返す。
mod spectate_refuse;
mod spectate_ring;
#[cfg(test)]
mod spectate_testkit;
// 観戦者の側。受けた試合の記録を組み立てて自分のゲームへ渡す判断と、観戦用のコードを読む監視の処理。
mod spectate_watch;
mod spectate_watch_code;
// `DllMain`の中でゲームのコードを書き換えるときの共通の手順。
mod startup_patch;
// 台本のマッチの状態の操作（無敵・ライフ・ゲージ）。
mod state_ops;
mod stub;
#[cfg(test)]
mod test_alloc;
// 検査用の`HookEnv`。実行できるメモリの偽のコードへ書く。
#[cfg(test)]
mod test_code;
// 検査の一時フォルダ。
#[cfg(test)]
mod test_dir;
// キーボード2台を分ける入力の受け取り（Raw Inputの登録と、台ごとの押下の表）。
mod split_kb_win;
// ルーム名の入力でウィンドウから文字を受ける（ウィンドウプロシージャの差し替えとIME）。
mod text_input_win;
mod th09_addr;
mod ticks;
// 画面の言語（日本語・英語）の今の値とiniへの書き戻し。OSのUIの言語の読みは`ui_lang_win.rs`。
mod ui_lang;
mod ui_lang_win;
// 試験のまとめ（本ログの最後の節）。
mod trial_summary;
// 遊んでいる間の新しいバージョンの確認。専用のスレッドが署名つきの目録を取得する。
mod update_check;
// 家のルーターへUPnPでポートの割り当てを頼む。通信はLANの中だけ。
mod upnp;
// 待つ時間に上限を付けてUDPを受信する型（オーバーラップ受信）。`net_udp`の受信スレッドが使う。
mod udp_recv_win;
// ゲームがcustom.exeの「垂直同期を取らない」を読む2か所の答えの差し替え（iniの`[pacing] vsync`）。
mod vsync_answer_win;
mod watch_feed;
mod win;
// ビルドの識別の初期化。DLLのファイルのハッシュを起動時に1回計算する。
mod wire_build_init;
// ウィンドウモードのウィンドウを作る呼び出しの差し替え（iniの`[window]`）。
mod window_win;

use core::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};

use windows_sys::Win32::Foundation::HINSTANCE;
use windows_sys::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows_sys::core::BOOL;

const TRUE: BOOL = 1;
const FALSE: BOOL = 0;

/// DLLの入口。OSのローダーだけが呼ぶ。`extern "system"`は32bitのWindowsではstdcall。
/// パニックは外へ出さずにFALSEを返す。起動exeは`LoadLibraryW`の戻り値が0なのを見て、ゲームを始めずに終わる。
#[unsafe(no_mangle)]
#[allow(non_snake_case)] // 名前はWin32が決めたもの
pub extern "system" fn DllMain(module: HINSTANCE, reason: u32, _reserved: *mut c_void) -> BOOL {
    if reason != DLL_PROCESS_ATTACH {
        return TRUE;
    }
    match catch_unwind(AssertUnwindSafe(|| win::on_process_attach(module))) {
        Ok(true) => {
            // 次の4つはゲームの主スレッドがまだ走っていない今のうちに書く。
            // 失敗してもその機能が働かないだけ。読み取りのスレッドはもう作ってあるのでDLLの読み込みは成功として返す。
            let _ = catch_unwind(AssertUnwindSafe(|| pad_extra_win::on_attach(module)));
            let _ = catch_unwind(AssertUnwindSafe(|| menu_save_win::on_attach(module)));
            let _ = catch_unwind(AssertUnwindSafe(end_outline_win::on_attach));
            let _ = catch_unwind(AssertUnwindSafe(|| lyrica_color_win::on_attach(module)));
            TRUE
        }
        Ok(false) | Err(_) => FALSE,
    }
}

#[cfg(test)]
mod dev_assets_guard {
    use std::path::Path;

    /// 資料があるかどうかは判定の関数を使わずに解析のメモのフォルダを見て決める。判定がいつも偽になったときに気付けるようにするため。
    #[test]
    fn dev_asset_checks_are_compiled_when_the_dev_files_exist() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        assert_eq!(
            cfg!(dev_assets),
            root.join("analysis").join("notes").is_dir(),
            "cfg dev_assets と資料の有無が食い違う"
        );
    }
}
