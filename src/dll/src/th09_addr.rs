//! 花映塚1.50a（th09.exe）のアドレス・構造体のオフセット・期待バイト列の表。
//! ゲームのアドレスは全部このファイルに書く。exeの同定に使う値だけは`higanr_core::pe::TH09_V150A`にある。
//! アドレスはimage base `0x400000`のVA。th09.exeはASLRなしなのでいつも同じ。
//!
//! 期待バイト列は書き換える前や関数を呼ぶ前にゲームの実バイトと比べる値。違えば書かず、呼ばない。
//!
//! 地点の表は使う機能ごとに分ける:
//! - `SITES`: いつも照合する。1行でも違えばこの表のフックは1つも設置しない
//! - ほかの`*_SITES`: その機能を使うときだけ照合する。違ってもやめるのはその機能だけ
//!
//! 「入口」はフックの飛び先になるこのDLLの関数、「照合だけ」は比べるだけで書き換えない行を指す。
//! 各行の`source`には値の根拠（解析のノートの節と逆アセンブルの行）を書く。ノートにない値は書かない。
#![forbid(unsafe_code)]

use higanr_core::patch::AddrRange;

use crate::rollback_layout::{RbBlock, RbCallers, RbData, RbEffect, RbVmArray};
use crate::rollback_play::RbRenderReset;
use crate::sites::{SiteDef, Use};

/// 地点の表の`source`に入れる文字列。配布のビルド（feature `dist`）では`""`にし、配布するバイナリに解析の跡を残さない。
/// マクロの定義ごと2つに分けるのは展開の段階で文字列を消すため。成果物に残るかどうかがコンパイラの最適化に左右されない。
#[cfg(not(feature = "dist"))]
macro_rules! site_source {
    ($s:literal) => {
        $s
    };
}
#[cfg(feature = "dist")]
macro_rules! site_source {
    ($s:literal) => {
        ""
    };
}

/// th09.exeのimage base。実際に読み込まれた位置がこれと違えば表のアドレスは全部使えない。
pub const IMAGE_BASE: u32 = 0x0040_0000;

/// 最初に書くフックの行の名前。`0x0043112D`のcallの飛び先を差し替える。アドレスと期待バイト列はこの名前で`SITES`から取得する。
pub const HOOK_SITE: &str = "input_wait_call";

// ---- tickごとの記録で入口が読むアドレスとオフセット（読むだけ）----

/// ウィンドウの構造体。1フレームを進める関数do_frame `0x0042DC40`のthis（`0x0042E6A1 mov $0x4b30b0,%ecx` → `0x0042E6A6 call 0x42dc40`）。
/// 入口はこの定数でなく静的変数`stub::WINDOW`から読む。検査で偽のウィンドウに替えられるようにするため。
pub const WINDOW_ADDR: u32 = 0x004B_30B0;
/// ウィンドウの今の時刻（double、秒）。do_frameが先頭で時計`0x0042CC90`を読んで書く（`0x0042DC4C fstl 0x2c(%esi)`）。同じdo_frameの中では変わらない。
pub const WINDOW_NOW: u32 = 0x2C;
/// 次のフレームを始める時刻（double、秒）。do_frameは今の時刻と比べ（`0x0042DC59 fcoml 0x3c(%esi)`）、過ぎていれば1周期ずつ進める（`0x0042DC74`〜`0x0042DC7D`）。
pub const WINDOW_DEADLINE: u32 = 0x3C;
/// 時計の分母（QueryPerformanceFrequencyの下位32ビット）。0ならゲームはtimeGetTimeで時刻を測る。
/// 書くのは`0x0042E4E2 push $0x4b30c4`の呼び出し、読むのは時計の`0x0042CC96 mov 0x4b30c4,%eax`。
pub const WINDOW_CLOCK_DIVISOR: u32 = 0x14;
/// 入口がウィンドウから読む範囲の長さ（期限のdoubleの終わりまで）。フックを設置する前にここまで読めるかを調べる。
pub const WINDOW_SPAN: u32 = WINDOW_DEADLINE + 8;
const _: () = assert!(WINDOW_NOW + 8 <= WINDOW_SPAN);
/// on_tick `0x00431110`（ゲームの1 tickの処理）のthisの中のtickごとに1増える数。描画だけのフレームでは増えない。
/// 増やすのはon_tickの終わり（`0x00431340 mov 0x454(%esi),%ecx` → `0x0043134C inc %ecx` → `0x00431355 mov %ecx,0x454(%esi)`）。
/// 入口に来た時点のesiがon_tickのthisを指す。
pub const SUP_FRAME: u32 = 0x454;
/// 今の場面（u32）。1 = メニュー、2 = マッチ（StoryとExtraも）。
/// on_tickはこの値で分岐し（`0x004311F5 mov 0x58c(%esi),%ecx` → `0x00431218 jmp *0x43145c(,%ecx,4)`）、終わりに次の場面の要求をここへコピーする（`0x0043134F mov %edx,0x58c(%esi)`）。
pub const SUP_SCENE_CUR: u32 = 0x58C;
/// 次の場面の要求（u32）。今の場面と違えばon_tickが場面を切り替える（`0x0043133A mov %edi,0x590(%esi)`、`0x00431346 mov 0x590(%esi),%edx`）。
/// マッチの場面での主な値: 1 = メニューへ、6 = リプレイの保存の画面へ、10 = 再戦。ほかは`netplay`の`REQ_*`。
pub const SUP_SCENE_REQ: u32 = 0x590;

// ---- 選択とマッチの観測（入口がコピーする範囲と、読み取りのスレッドがたどるアドレス）----
// コピーする範囲は全部th09.exeの .data（`0x004A0000`〜`0x004E41FC`）の中にある。
// このページは起動から終わりまでコミット済みで読み書き可能（Characteristics `0xC0000040`）なので入口はそのまま読む。書かない。

/// サイドのブロック2つ（1Pと2P。0x38間隔）から、選択・読み込み・マップ・一時停止のグローバルまでの範囲の始まり。
pub const SEATS_RANGE: u32 = 0x004A_7D90;
/// その長さ（`0x4A7D90`〜`0x4A7ED0`の320バイト）。
pub const SEATS_LEN: u32 = 320;
/// 初期ライフ・`START_PENDING`・`MATCH_REGISTERED`を含む範囲の始まり（`0x4A8100`〜`0x4A8130`）。
pub const MATCH_RANGE: u32 = 0x004A_8100;
pub const MATCH_LEN: u32 = 48;
/// 乱数（`0x42AE50`のthis）の12バイト。`+0x00` = 状態（u16）、`+0x04` = 抽選回数。1Pも2Pも同じ1つの乱数を使う。
pub const RNG_ADDR: u32 = 0x004A_CE0C;
pub const RNG_LEN: u32 = 12;
/// 乱数の抽選回数（u32）。マッチ中は毎tick 0に戻る（`0x004201B4`）。
pub const RNG_COUNT: u32 = 0x004A_CE10;
/// 入力を持つInputManager 3本。`[0]` = 1P、`[1]` = 2P、`[2]` = 合成。
/// 0x8E間隔なので`[1]`は4バイト境界にない。入口の`rep movsb`はバイト単位なのでそのまま読める。
pub const INPUT_MANAGERS: [u32; 3] = [0x004A_CE18, 0x004A_CEA6, 0x004A_CF34];
/// 1本からコピーする長さ（`+0x00`〜`+0x37`）。
pub const INPUT_COPY_LEN: u32 = 0x38;
// InputManagerのフィールド（どれもu16）。CUR〜UPとGAMEはキーのビットの集合（`input_model::keys`）。
// CUR = 今押している、PREV = 前のtickに押していた、REPEAT = 押し続けて繰り返しが起きた、DOWN = 押した瞬間、UP = 離した瞬間
// CHARGE = チャージ型でのショットの長押しのカウンタ、GAME = マッチ中の入力（リプレイに記録される）
pub const IM_CUR: u32 = 0x00;
pub const IM_PREV: u32 = 0x02;
pub const IM_REPEAT: u32 = 0x04;
pub const IM_DOWN: u32 = 0x06;
pub const IM_UP: u32 = 0x08;
pub const IM_CHARGE: u32 = 0x2A;
pub const IM_GAME: u32 = 0x2C;
/// ゲームがスクリーンショットを撮るかを決めるワード（合成`[2]`の押した瞬間 = `0x004ACF3A`）と、P・Homeのビット。
/// 見るのはPresentのラッパ`0x0042DB50`の中の`0x0042DBAA`（`[2]+0x06 & 0x0800`。逆アセンブルの読みで実機とは未照合）。
/// 自分のPCでP・Homeを押すと、`shot_key_win`がそのtickのラッパを呼ぶ間だけこのビットを立てて戻す。
#[cfg_attr(all(test, not(dev_assets)), allow(dead_code))] // 製品の経路だけが使う。使う検査は開発側の資料を読むものだけ
pub const SHOT_WORD: u32 = INPUT_MANAGERS[2] + IM_DOWN;
pub const SHOT_BIT: u16 = higanr_core::input_model::keys::SHOT;

// 上の範囲の中のグローバル（値はu32として読む）。
/// 1P / 2PのPlayerへのポインタ。マッチの後始末で0に戻る。ライフなどはここからたどる。
pub const P1_PLAYER_PTR: u32 = 0x004A_7D94;
pub const P2_PLAYER_PTR: u32 = 0x004A_7DCC;
/// 1P / 2Pのキャラの番号（0〜15）。
pub const P1_CHAR: u32 = 0x004A_7DB0;
pub const P2_CHAR: u32 = 0x004A_7DE8;
/// 1P / 2Pを操作するのが人かCPUか。0 = 人、1 = CPU
pub const P1_CONTROL: u32 = 0x004A_7DB8;
pub const P2_CONTROL: u32 = 0x004A_7DF0;
/// 背景の番号。読み込みのスレッドがマップの値から決める（`0x00415910`）。マップの番号と同じとは限らない。
pub const BACKGROUND: u32 = 0x004A_7E84;
/// ゲームのウィンドウが前面（アクティブ）かどうか。WM_ACTIVATEAPPのwParamをウィンドウの手続きが書く（`0x0042D425 mov %ebx,0x4b30b8`）。
/// 0の間はゲーム自身がキーボードを読まない。入力の関数`0x0042B850`は先頭の`0x0042B859`で読み、`0x0042B873 test`の後の`je`で飛ばす（`0x0042BE40`も同じ）。
/// このツールの数字キー（`digit_keys`）も同じ条件で読む。
pub const APP_ACTIVE: u32 = 0x004B_30B8;
/// ゲームのキーボードのIDirectInputDevice8へのポインタ。入力の関数`0x0042B850`は0ならGetKeyboardState、0以外ならGetDeviceState（`0x0042BAEA`）で読む。
pub const KEYBOARD_DEVICE: u32 = 0x004B_3110;
/// Matchの種類。0 = 人対人、1 = 人対CPU、2 = CPU対人、3 = CPU対CPU、4 = 「妖怪 対 妖怪」
pub const SELECT_KIND: u32 = 0x004A_7EA4;
/// ゲームモード。0 = Story、1 = Extra、2 = Match
pub const GAME_MODE: u32 = 0x004A_7EA8;
/// 難易度。0 = Easy、1 = Normal、2 = Hard、3 = Lunatic、4 = Extra
pub const DIFFICULTY: u32 = 0x004A_7EAC;
/// マッチの読み込みの状態（u32）。0 = 読み込んでいない、1 = 読み込み中、2 = ゲームを終了する。
/// 読み込み中は試合が進まず描画だけが動く。
pub const LOADING: u32 = 0x004A_7EB4;
/// マップの番号（i32）。0〜`MAP_MAX`か、`MAP_RANDOM_OF_TWO`・`MAP_RANDOM_ANY`。
pub const MAP: u32 = 0x004A_7EC8;
/// ゲームの状態のビット。bit1 = タイトルデモの再生中、bit3 = リプレイの再生中（デモの間も1）、bit13 = Storyでコンティニューした
pub const GLOBAL_STATE: u32 = 0x004A_7EC4;
/// 一時停止の状態（1バイト）。0 = 動いている、0以外 = 一時停止中。
/// `+2`は別の値（マッチ終了時のメニューの印）なので4バイトのまま比べない。
pub const PAUSE: u32 = 0x004A_7ECC;
/// マッチの開始の処理（`0x0041AB2B`）を読み込みの後の最初の更新で実行するかどうか（u32）。1 = 実行する、0 = 実行しない。
/// 1になるのは読み込みの始め。読み込みが終わったかどうかは`LOADING`で見る。
pub const START_PENDING: u32 = 0x004A_811C;
/// マッチの毎tickの処理（GameManager）を更新のリストに登録するノード。マッチに入ると`0x0041B9D0`が登録し、出ると`0x0041A827`が外す。
pub const MATCH_REGISTERED: u32 = 0x004A_8120;
/// Playerの残りライフ（`life_raw`。u32、0〜10）。画面のライフ1つが2にあたる。
pub const PLAYER_LIFE: u32 = 0xA8;

// ---- ラウンドごとの記録（リプレイの印に使う。ラウンドの境目のtickで読む）----
/// 終わったラウンドの数。ラウンドの終わりの関数`0x00415D70`が最初に増やす（`0x00415D81 incl 0x4a7e90`）。
/// 同じ関数が続けて勝者の勝ち数（`P1_WINS` / `P2_WINS`）も増やす（`0x00415D8A`〜`0x00415D92`）。そのためこの数が増えたtickには勝者が決まっている。
/// マッチの始まりに読み込みのスレッドが0に戻す（`0x0041AF4F`付近）。
pub const COMPLETED_ROUNDS: u32 = 0x004A_7E90;
/// ラウンドが始まってからのフレーム数。
pub const ROUND_FRAMES: u32 = 0x004A_7E40;
// Playerのカウンタ（u32）。Playerを作るときに0になり（`0x0041EFC7`〜`0x0041EFD3`）、ラウンドが変わっても0に戻らない。
/// C2とC3の数: `0x00404023 incl 0xb0(%eax)`。
pub const PLAYER_SPELL_ATTACKS: u32 = 0xB0;
/// ボスアタックの数: `0x00403EDF incl 0xb4(%eax)`。
pub const PLAYER_BOSS_ATTACKS: u32 = 0xB4;
/// ボスリバーサルの数（ボスアタックの数にも含まれる）: `0x00403ED3 incl 0xb8(%eax)`。
pub const PLAYER_BOSS_REVERSALS: u32 = 0xB8;
/// 1P / 2Pのスコアなどを持つブロック（0xA0バイト）へのポインタ。読み込みのスレッドが書く（`0x0041B069 mov $0x4a7dac,%esi`から0x38間隔）。
pub const P1_STATS_PTR: u32 = 0x004A_7DAC;
pub const P2_STATS_PTR: u32 = 0x004A_7DE4;
/// ブロックの中のスコア（u32）。画面に出る値の1/10。
pub const STATS_SCORE: u32 = 0x04;

// ---- 台本からの操作（無敵・ライフ・ゲージ。検査用のツール）----
// 書くのは台本の実行中だけ。Playerがいて（ポインタが0でない）`LOADING`が0のtickに、入力の地点で書く（`state_ops.rs`）。
// Playerへのポインタはマッチの後始末（`0x0041B82A`）がPlayerを解放した直後に0へ戻す（`0x0041B934 call 0x41ced0` → `0x0041B93B mov %edi,-0x4(%esi)`）。そのため0でなければ生きたPlayerを指す。
// 後始末がどのスレッドで走るかは未確認で、解放と書き込みが重なることがありうる。
// 書き込みは`WriteProcessMemory`を使う。解放済みのアドレスでも失敗が返るだけで例外は出ない。
/// Playerの無敵の残り（float、tick）。毎tickの減算`0x0042F490`はこの値を減らして下のintを作り直す。そのため無敵にするには両方に書く。
pub const PLAYER_INV_TIMER_F: u32 = 0x1B78;
/// 無敵の残り（int、tick）。被弾の判定の入口`0x0041E8BC`が読み、0以下のときだけ判定へ進む。
pub const PLAYER_INV_TIMER_I: u32 = 0x1B7C;
/// 無敵にする間は毎tick両方に書く値。減算の後も 1 > 0 なので判定を通らない。書くのをやめれば次のtickの減算で0になり無敵が終わる。
pub const INV_TIMER_VALUE: u32 = 2;
/// Playerのカードアタックのゲージ（float、0〜400）。
/// 型の根拠: 溜める関数`0x0041BC90`の`flds` / `fadds` / `fsts 0x30388(%esi)`、頭打ちの`0x0041BCF6 movl $0x43c80000,0x30388(%esi)`（= 400.0f）、クイックの処理`0x0041CAB4`〜`0x0041CABF`の`mov $0x42c80000`（= 100.0f）。
pub const PLAYER_GAUGE: u32 = 0x30388;
/// ゲージの上限（上の頭打ちの400.0f）。
pub const GAUGE_MAX: u32 = 400;
// ライフ`PLAYER_LIFE`は4バイトのint。根拠は被弾の処理`0x0041E46A mov 0xa8(%esi),%eax`・`0x0041E5FE mov %eax,0xa8(%esi)`・`0x0041E632 movl $0x1,0xa8(%esi)`と、ラウンドの初期化`0x0041ED4A mov %ecx,0xa8(%esi)`（初期ライフ`0x4A8108 + サイド × 4`から）。
// 台本で書ける範囲は初期ライフと同じ`LIFE_MIN`〜`LIFE_MAX`。

/// MainMenuへのポインタ。解放された後も0に戻らず、古いMainMenuを指していることがある。入口ではたどらず、例外を出さない読み方（`ReadProcessMemory`）でだけたどる。
pub const MAIN_MENU_PTR: u32 = 0x004A_C8C0;
// MainMenuのフィールド（`[0x004AC8C0]`からのオフセット。すべてu32）。
/// カーソル。何を選んでいるかは画面ごとに違う。
pub const MENU_CURSOR: u32 = 0x00;
/// 画面の中の段階。0 = 画面に入る演出中（入力を読まない）、1 = 操作できる
pub const MENU_SUBSTATE: u32 = 0x28;
/// 1つ前の画面の番号。
pub const MENU_PREV_SCREEN: u32 = 0x84;
/// 今の画面の番号。
/// 1 = タイトル、2 = Storyの難易度、4 = Extraの難易度、6 = Matchの種類、7 = Matchの難易度、8 = Matchのキャラ、16 = Matchのマップ
/// 11 = リプレイの選択、14 = マッチの後に最初に通る画面、15 = リプレイの保存
pub const MENU_SCREEN_ID: u32 = 0x1B228;
/// 画面に入ってからのフレーム数。毎フレーム変わるので変化の検出には使わず値だけ残す。
pub const MENU_ANIM: u32 = 0x1B230;
/// 画面の切り替え中かどうか。0以外の間は画面の処理が走らず操作を受け付けない。
pub const MENU_TRANSITIONING: u32 = 0x1B238;

// 次の3つは入口で読まず、読み取りのスレッドだけがたどる（どれもu32。ポインタは .dataの固定のアドレスにあり、指す先はヒープ）。
// 根拠は`0x00420470`〜`0x004204AA`・`0x0041B0D4`・`0x004216D4`〜`0x00421748`。
/// ReplayManagerへのポインタ。
pub const REPLAY_MANAGER_PTR: u32 = 0x004A_7E64;
/// リプレイの再生中に更新の走査1回ごとに1増える数。再生のときだけ登録される優先度6のノードが増やす。
/// 再生中の会話の早送りは、優先度27の`0x00420470`がこの値の`% 3`で決める（`0x00420490 mov (%esi),%eax`）。
/// 走査ごとに変わるので変化の検出には使わず値だけ残す。
pub const REPLAY_COUNTER: u32 = 0x000;
/// 再生かどうか（`[0x004A7E64] + 0x114`）。0 = 再生でない（Live）、1 = 再生
pub const REPLAY_MODE: u32 = 0x114;
/// Guiへのポインタ（`0x00420481 mov 0x4a7e38,%ecx`）。
pub const GUI_PTR: u32 = 0x004A_7E38;
/// Guiの会話の状態。`0x00404980`は0以上か −2なら会話中とみなす（`mov 0xe94c(%ecx),%eax`）。
pub const GUI_TALK: u32 = 0xE94C;

// ---- D3D8のデバイス ----
/// IDirect3DDevice8へのポインタ（描画の入口が読む`mov eax,[0x4B3108]`と同じアドレス）。vtableの`0x3C Present` / `0x8C EndScene`。
pub const D3D8_DEVICE_PTR: u32 = 0x004B_3108;
/// vtableの中のTestCooperativeLevel / BeginSceneのスロット（ゲームの`0x0042E69A call *0xc(%ecx)` / `0x0042F1E1 call *0x88(%ecx)`）。
pub const D3D8_TESTCOOP_SLOT: u32 = 0x0C;
pub const D3D8_BEGINSCENE_SLOT: u32 = 0x88;

// ---- 撮影（描画の入口の中で、ゲームのスレッドがバックバッファをコピーする）----
// 呼び方はゲーム自身のスクリーンショットの処理`0x0042F540`に合わせる。
/// デバイスのGetBackBuffer（引数0, 0, &サーフェス）。`0x0042F55E` `call *0x40(%ecx)`。
pub const D3D8_GETBACKBUFFER_SLOT: u32 = 0x40;
/// サーフェスのLockRect（&locked, 矩形NULL, フラグ0）。`0x0042F65C` `call *0x24(%ecx)`。
pub const D3D8_SURF_LOCKRECT_SLOT: u32 = 0x24;
/// サーフェスのUnlockRect。`0x0042F6C1` `call *0x28(%ecx)`。
pub const D3D8_SURF_UNLOCKRECT_SLOT: u32 = 0x28;
/// サーフェスのGetDesc（LockRectの1つ前）。ゲームは呼ばないのでSDKのIDirect3DSurface8のメソッドの並びから推定した。
pub const D3D8_SURF_GETDESC_SLOT: u32 = 0x20;
/// サーフェスのRelease（IUnknownの3番目。SDKの並びからの推定）。
pub const D3D8_SURF_RELEASE_SLOT: u32 = 0x08;
/// デバイスを作ったときのD3DPRESENT_PARAMETERSのコピー（13ワード。`0x0042E089`の`rep movsl`が書く）。ゲームのReset（`0x0042DB88`）もここを渡す。
/// 下の`PP_*`はこの中の位置。形式はゲームの撮影も`[Supervisor+0x358]` = `0x4B3458`として読む。
pub const D3D8_PRESENT_PARAMS: u32 = 0x004B_3450;
pub const PP_WIDTH: u32 = 0x0;
pub const PP_HEIGHT: u32 = 0x4;
pub const PP_FORMAT: u32 = 0x8;
/// PresentationInterval。垂直同期を取らないフルスクリーンでは`0x0042DE4A`がIMMEDIATEを入れる（デバイスを作る関数の`-0x14(%ebp)`）。
pub const PP_PRESENT_INTERVAL: u32 = 0x30;

// ---- `mode = auto`のとき先頭で読む画面の形（読むだけ）----
/// ウィンドウモードかどうか（u8。オプションのブロック`0x004B3488`の`+0xB1`）。0 = フルスクリーン、1 = ウィンドウモード。読み分けは`higanr_core::pacing::screen_from_flag`。
/// デバイスを作る関数が`0x0042DDC2 cmp %bl,0x4b3539`で読み、0でなければ`0x0042DEA1`でWindowedを1にする。
/// 今のデバイスに近いのはpresent parametersのコピーのWindowed（`D3D8_PRESENT_PARAMS`の`+0x1C`）だが、そのアドレスは解析の資料になく足し算で作ることになるので使わない。
pub const OPTION_WINDOWED: u32 = 0x004B_3539;

// ---- 台本（ゲームのスレッドが入力の入口の中で今の画面を読み、feedへ入力を渡す）----
/// Supervisor（on_tick `0x00431110`のthis）。今の場面は`[SUPERVISOR + SUP_SCENE_CUR]`。実機では入口のesiがいつもこの値だった。
pub const SUPERVISOR: u32 = 0x004B_3100;
/// `GLOBAL_STATE`のbit1（タイトルデモの再生中）。
pub const GLOBAL_STATE_DEMO: u32 = 0x2;
/// `GLOBAL_STATE`のbit3（リプレイ再生中。タイトルデモを含む）。
pub const GLOBAL_STATE_REPLAY: u32 = 0x8;
// リプレイの再生の速さを変えてよい状態値は再生中のビットが1でデモのビットが0の値。
const _: () = assert!(
    higanr_core::pacing::REPLAY_PLAYING_STATE as u32 & GLOBAL_STATE_REPLAY != 0
        && higanr_core::pacing::REPLAY_PLAYING_STATE as u32 & GLOBAL_STATE_DEMO == 0
);
/// InputManagerのキーごとのリピートのカウンタ（u16 × 16）の始まり。bit `b`のキーは`+0x0A + 2*b`。
pub const IM_REPEAT_COUNTERS: u32 = 0x0A;
/// feed `0x0042ACE0`が書く範囲の長さ（`+0x00`〜`+0x29`）。次のフィールド`IM_CHARGE`から先には書かない。
pub const IM_FEED_LEN: u32 = IM_CHARGE;
// 16本のカウンタの終わりがfeedが書く範囲の終わりと一致する（ビルド時に検証する）。
const _: () = assert!(IM_REPEAT_COUNTERS + 16 * 2 == IM_FEED_LEN);
/// 台本が呼ぶゲームの関数の行の名前（`SITES`の照合だけの行）。アドレスはこの名前で取得する。
/// feedはfastcall（ecx = InputManagerの番号、edx = 入力ワード）。ローカル入力は引数なしで戻り値はax。
pub const FEED_SITE: &str = "fn_feed";
pub const LOCAL_INPUT_SITE: &str = "fn_local_input";
/// キーボードとパッドを読むゲームの関数poll `0x0042B850`の行の名前（`POLL_SITES`）。ネット対戦で自分の入力を1Pの設定どおりに読むためサイド0（ecx = 0）で呼ぶ。
pub const POLL_SITE: &str = "fn_poll";

/// pollの入口の照合の表。ネット対戦のセッションを組み込めたとき（`session::run`）だけ照合し、合えば入口へ渡す。
/// 合わなければローカル入力は代わりに`fn_local_input`（`0x0042BE40`）で読む。
/// `SITES`に入れるとネット対戦を使わないときまでこの行の不一致で全部のフックが止まる。
pub const POLL_SITES: &[SiteDef] = &[SiteDef {
    name: POLL_SITE,
    addr: 0x0042_B850,
    expected: &[0x55, 0x8B, 0xEC, 0x81, 0xEC, 0x04, 0x01, 0x00],
    kind: Use::VerifyOnly { instr_lens: None },
    source: site_source!("ノート th09_input_and_wait_A0.md §8（th09_disasm.txt L55096〜55098）"),
}];

// ---- ネット対戦（両者でそろえた選択の値を書く・開始のフックでチャージ型を書く・CHECKの値を読む）----
/// 1P / 2Pの自機の色（0か1）。同じキャラどうしなら必ず別の色になる。見た目だけに使う。
pub const P1_COLOR: u32 = 0x004A_7DC0;
pub const P2_COLOR: u32 = 0x004A_7DF8;
/// 1P / 2Pの初期ライフ（1〜10。単位は`PLAYER_LIFE`と同じ）。
pub const P1_LIFE_INIT: u32 = 0x004A_8108;
pub const P2_LIFE_INIT: u32 = 0x004A_810C;
/// オプションのブロック（0xCCバイト）。終了時にゲームがth09.cfgへ書き出すので**書かない**。書くと利用者の設定が変わる。
/// 自分のチャージ型や入力機器などを読むだけ。
pub const OPTIONS_BLOCK: u32 = 0x004B_3488;
/// オプションのコピーへのポインタ。読み込みのスレッドがマッチごとに`OPTIONS_BLOCK`から作り直し、マッチ中のゲームはこちらを読む。
pub const OPTIONS_COPY_PTR: u32 = 0x004A_7E78;
/// ブロックとコピーの中のチャージ型（u8。`+0xB4` = 1P、`+0xB5` = 2P。自分の値は`+0xB4`）。0 = 通常、1 = チャージ（ショットの長押しで低速になる）
pub const OPT_CHARGE: u32 = 0xB4;
/// ブロックの中の入力機器（`+0xB7` = 1P、`+0xB8` = 2P）。0と1 = パッド、2〜4 = キーボードの配置。読むだけ。
#[cfg_attr(all(test, not(dev_assets)), allow(dead_code))] // 製品の経路だけが使う。使う検査は開発側の資料を読むものだけ
pub const OPT_INPUT_DEVICE: u32 = 0xB7;
/// 1Pの入力機器（`0x004B353F`）。
#[cfg_attr(all(test, not(dev_assets)), allow(dead_code))] // 製品の経路だけが使う。使う検査は開発側の資料を読むものだけ
pub const INPUT_DEVICE_P1: u32 = OPTIONS_BLOCK + OPT_INPUT_DEVICE;
/// ブロックの中の意味の分からないフィールドの範囲（`[始め, 終わり)`）。両者で違っていないかを見るためSELECTのダイジェストに含める。
pub const OPTION_DIGEST_RANGES: [(u32, u32); 4] =
    [(0x6C, 0xA4), (0xB3, 0xB4), (0xB6, 0xB7), (0xB9, 0xBA)];
/// マッチの開始のcall（`0x0041AB2B`。飛び先を差し替える）と、シードを設定する関数（照合してから呼ぶ）の行の名前。アドレスはこの名前で取得する。
/// シードの関数はthiscallで、ecx = `RNG_ADDR`、引数はu16が1つ。`[ecx]`にu16を書くだけで抽選回数は変えない（`0x00420160`〜`0x0042016B`）。
pub const MATCH_START_SITE: &str = "match_start_call";
pub const SET_STATE_SITE: &str = "fn_set_state";
// SELECTの値の範囲（人対人のMatchでゲーム自身が書く値）。
pub const CHARA_MAX: u8 = 15;
pub const COLOR_MAX: u8 = 1;
pub const LIFE_MIN: u8 = 1;
pub const LIFE_MAX: u8 = 10;
pub const CHARGE_MAX: u8 = 1;
pub const DIFFICULTY_MAX: u8 = 3;
/// マップは0〜この値か、一覧の最後の2項目（`MAP_RANDOM_OF_TWO`・`MAP_RANDOM_ANY`）。i8として読む。
pub const MAP_MAX: i8 = 13;
/// 2人のキャラのどちらかのマップをランダムに選ぶ。
pub const MAP_RANDOM_OF_TWO: i8 = -1;
/// 解放済みのマップからランダムに選ぶ。
pub const MAP_RANDOM_ANY: i8 = -2;

// ---- ネット対戦の選択（難易度・キャラ・マップの3画面）----
// カーソルとサイドのフラグを読み、押下をゲームの入力に追加する前にカーソルを合わせる。
// 難易度とマップのカーソルは`MENU_CURSOR`、画面の番号は`MENU_SCREEN_ID`。ゲームが押下を読むのは`MENU_SUBSTATE`が1で`MENU_TRANSITIONING`が0のときだけ。
/// キャラ選択のカーソル（0〜15）。1Pの位置で、2Pは`+4`。
pub const MENU_CHARA_CURSOR: u32 = 0x10;
/// キャラを決定したかどうか（0 = 選択中、1 = 決定済み）。1Pの位置で、2Pは`+4`。
pub const MENU_CHARA_DECIDED: u32 = 0x18;
/// マップの一覧（1項目1バイト）。マップの画面のカーソルはこの中の位置。表`0x4A1D9C`のうち出す項目だけを前から詰め、残りは0xFF。
pub const MAP_LIST: u32 = 0x004A_C8C4;
pub const MAP_LIST_LEN: u32 = 16;

// ---- 立ち絵の追随 ----
// カーソルの値を書いただけでは立ち絵とサイドの目印が動かない。そのため決定のtickにDLLがカーソルを書いた直後に、次の3つの関数を呼ぶ。
// どれもゲーム自身がカーソルを動かすときに呼ぶ関数で、引数も同じにする。
// ゲームの側の呼び出しはキャラ選択のハンドラ`0x004289DB`の中（1Pは`0x00428A5D`〜`0x00428AE3`、2Pは`0x00428BDB`〜`0x00428C61`）。
/// MainMenuの中の画面の部品の配列へのポインタ（1つ0x2A4バイト。`0x00424F0C mov 0x11b98(%edi),%eax`）。0ならANMがまだ読まれていない。立ち絵の関数も何もしない（`0x00436AC0`）ので呼ばない。
pub const MENU_PARTS_PTR: u32 = 0x11B98;
/// キャラを解放しているかどうか（1キャラ1バイトで16本。0以外 = 解放済み）。自分のPCの値なので相手と同じとは限らない（`0x0042306E` / `0x00423098 cmpb $0x0,0x4a81cc(%ecx)`）。
pub const CHARA_UNLOCK: u32 = 0x004A_81CC;
/// キャラ選択のカーソルの位置からキャラの番号を引く表。`0x00425233`の第4引数にも渡す（`0x00428A45 mov $0x4a1e2c,%edi`）。
pub const CHARA_TABLE: u32 = 0x004A_1E2C;
/// 立ち絵の部品の番号。1Pの値で、2Pは +1（`0x00428A9A push $0x5c` / `0x00428AAF push $0x3c`、2Pは`0x5d` / `0x3d`）。
pub const PORTRAIT_BASE_A: u32 = 0x5C;
pub const PORTRAIT_BASE_B: u32 = 0x3C;
/// 立ち絵の関数の第3引数（部品の数。`0x00428A42 push $0x10; pop %ebx`）と第4引数（番号の間隔。`0x00428A94 push $0x2`）。
pub const PORTRAIT_COUNT: u32 = 0x10;
pub const PORTRAIT_STRIDE: u32 = 2;
/// 立ち絵の3つの関数の行の名前（`PORTRAIT_SITES`）。アドレスはこの名前で取得する。
/// どれもthiscall（ecx = MainMenu `[0x4AC8C0]`）で引数は4つ、`ret 0x10`（`0x00424FAD` / `0x0042505C` / `0x0042538D`）。
/// - `SLIDE` = `0x00424EDD`: 立ち絵を動かす（割り込み8 / 7）。1Pのカーソルが進んだときと2Pのカーソルが戻ったとき
/// - `SLIDE_BACK` = `0x00424FB0`: 逆向きに動かす（割り込み0xF / 0xE）。1Pが戻ったときと2Pが進んだとき
/// - `MARKER` = `0x00425233`: サイドの目印を動かし、アイコンの色を補間する
pub const PORTRAIT_SLIDE_SITE: &str = "fn_portrait_slide";
pub const PORTRAIT_SLIDE_BACK_SITE: &str = "fn_portrait_slide_back";
pub const PORTRAIT_MARKER_SITE: &str = "fn_portrait_marker";

/// 立ち絵の3つの関数の入口の照合の表。ネット対戦を組み込んだとき（`session::run`）に照合し、全部合ったときだけ呼ぶ。合わなければ立ち絵の追随だけをやめる。
/// スライドの2つは先頭32バイトまで同じで、33バイト目（`jge`の飛び幅。`0x62`と`0x4E`）で見分ける。
pub const PORTRAIT_SITES: &[SiteDef] = &[
    SiteDef {
        name: PORTRAIT_SLIDE_SITE,
        addr: 0x0042_4EDD,
        expected: &[
            0x55, 0x8B, 0xEC, 0x51, 0x8B, 0x45, 0x0C, 0x53, 0x8B, 0x5D, 0x14, 0x56, 0x57, 0x8B,
            0xF9, 0x8B, 0x4D, 0x10, 0x0F, 0xAF, 0xCB, 0x03, 0xC8, 0x3B, 0xC1, 0x89, 0x45, 0xFC,
            0x89, 0x4D, 0x10, 0x7D, 0x62,
        ],
        kind: Use::VerifyOnly { instr_lens: None },
        source: site_source!(
            "ノート th09_select_portrait_M2-3.md §1（th09_disasm.txt L47120〜47135）"
        ),
    },
    SiteDef {
        name: PORTRAIT_SLIDE_BACK_SITE,
        addr: 0x0042_4FB0,
        expected: &[
            0x55, 0x8B, 0xEC, 0x51, 0x8B, 0x45, 0x0C, 0x53, 0x8B, 0x5D, 0x14, 0x56, 0x57, 0x8B,
            0xF9, 0x8B, 0x4D, 0x10, 0x0F, 0xAF, 0xCB, 0x03, 0xC8, 0x3B, 0xC1, 0x89, 0x45, 0xFC,
            0x89, 0x4D, 0x10, 0x7D, 0x4E,
        ],
        kind: Use::VerifyOnly { instr_lens: None },
        source: site_source!(
            "ノート th09_select_portrait_M2-3.md §1（th09_disasm.txt L47187〜47202）"
        ),
    },
    SiteDef {
        name: PORTRAIT_MARKER_SITE,
        addr: 0x0042_5233,
        expected: &[
            0x55, 0x8B, 0xEC, 0x83, 0xEC, 0x10, 0x53, 0x56, 0x57, 0x8B, 0xF9, 0x8B, 0x4D, 0x08,
            0x81, 0xC1, 0xBD, 0x00, 0x00, 0x00, 0x69, 0xC9, 0xA4, 0x02, 0x00, 0x00,
        ],
        kind: Use::VerifyOnly { instr_lens: None },
        source: site_source!(
            "ノート th09_select_portrait_M2-3.md §1（th09_disasm.txt L47372〜47382）"
        ),
    },
];

/// いつも照合する地点の表。全行が一致したときだけフックを設置する。
pub const SITES: &[SiteDef] = &[
    // on_tickの中で入力をまとめて読むcall（`0x0042E9C0` poll_all）。入力の差し込みと相手の待ちをここに入れる。
    SiteDef {
        name: "input_wait_call",
        addr: 0x0043_112D,
        expected: &[0xE8, 0x8E, 0xD8, 0xFF, 0xFF],
        kind: Use::CallRel32 {
            original_target: 0x0042_E9C0,
        },
        source: site_source!("ノート §1-1（th09_disasm.txt L62819〜L62828）"),
    },
    // EndSceneの直前の`mov 0x4b3108,%eax`。描画のフックを入れる。
    SiteDef {
        name: "draw_before_endscene",
        addr: 0x0042_DD51,
        expected: &[0xA1, 0x08, 0x31, 0x4B, 0x00],
        kind: Use::Detour { instr_lens: &[5] },
        source: site_source!("ノート §1-2（th09_disasm.txt L58512〜L58521）"),
    },
    // タイトルの一番下の項目で下を押したとき（`xor %ebx,%ebx; push %ebx; push $0xc`）。
    SiteDef {
        name: "title_down_at_edge",
        addr: 0x0042_45D5,
        expected: &[0x33, 0xDB, 0x53, 0x6A, 0x0C],
        kind: Use::Detour {
            instr_lens: &[2, 1, 2],
        },
        source: site_source!("ノート §1-3（th09_disasm.txt L46341〜L46346）"),
    },
    // タイトルの一番上の項目で上を押したとき。上の行と同じバイト列。
    SiteDef {
        name: "title_up_at_top",
        addr: 0x0042_45A2,
        expected: &[0x33, 0xDB, 0x53, 0x6A, 0x0C],
        kind: Use::Detour {
            instr_lens: &[2, 1, 2],
        },
        source: site_source!("ノート §1-4（th09_disasm.txt L46321〜L46326）"),
    },
    // タイトルで決定を押したかどうかの判定（`testw $0x1001,0x4acf3a`。接頭辞66込みで1命令9バイト）。
    SiteDef {
        name: "title_decide",
        addr: 0x0042_A1C8,
        expected: &[0x66, 0xF7, 0x05, 0x3A, 0xCF, 0x4A, 0x00, 0x01, 0x10],
        kind: Use::Detour { instr_lens: &[9] },
        source: site_source!("ノート §1-5（th09_disasm.txt L53113〜L53119）"),
    },
    // pollの中で今の入力を読む所（`xor %eax,%eax; mov (%edi),%ax`）。観測専用で書かない。
    SiteDef {
        name: "poll_cur_read",
        addr: 0x0042_BE0B,
        expected: &[0x33, 0xC0, 0x66, 0x8B, 0x07],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[2, 3]),
        },
        source: site_source!("ノート §1-6（th09_disasm.txt L55535〜L55541）"),
    },
    // リプレイの保存の検知。`push %ebx`（1バイト）と`call *0x48e05c`（6バイト、絶対アドレスの間接call）。5バイトでは命令の途中で切れるので7バイトにする。
    SiteDef {
        name: "replay_saved",
        addr: 0x0042_1124,
        expected: &[0x53, 0xFF, 0x15, 0x5C, 0xE0, 0x48, 0x00],
        kind: Use::Detour {
            instr_lens: &[1, 6],
        },
        source: site_source!("ノート §1-7（th09_disasm.txt L41934〜L41944）"),
    },
    // マッチの開始のcall `0x43bf30`。オペコードは`0x0041AB2B`、rel32は`0x0041AB2C`。
    SiteDef {
        name: "match_start_call",
        addr: 0x0041_AB2B,
        expected: &[0xE8, 0x00, 0x14, 0x02, 0x00],
        kind: Use::CallRel32 {
            original_target: 0x0043_BF30,
        },
        source: site_source!("ノート §1-8（th09_disasm.txt L33589〜L33596）"),
    },
    // 読み込みのスレッドを作る直前のcall `0x431ae0`（予備）。オペコードは`0x0041B811`、rel32は`0x0041B812`。
    SiteDef {
        name: "loader_thread_call",
        addr: 0x0041_B811,
        expected: &[0xE8, 0xCA, 0x62, 0x01, 0x00],
        kind: Use::CallRel32 {
            original_target: 0x0043_1AE0,
        },
        source: site_source!("ノート §1-9（th09_disasm.txt L34473〜L34480）"),
    },
    // 描画だけのフレームの出口（pop %esi; mov $0x3,%eax; pop %ebx; ret）。戻りアドレスとして照合だけ。
    SiteDef {
        name: "render_only_exit",
        addr: 0x0043_1259,
        expected: &[0x5E, 0xB8, 0x03, 0x00, 0x00, 0x00, 0x5B, 0xC3],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[1, 5, 1, 1]),
        },
        source: site_source!("ノート §1-10（th09_disasm.txt L62894〜L62900）"),
    },
    // 呼ぶ前に照合する関数の入口の先頭8バイト（4行）。末尾は命令の途中で切れる。
    SiteDef {
        name: "fn_feed",
        addr: 0x0042_ACE0,
        expected: &[0x55, 0x8B, 0xEC, 0x51, 0x69, 0xC9, 0x8E, 0x00],
        kind: Use::VerifyOnly { instr_lens: None },
        source: site_source!("ノート §1-11（th09_disasm.txt L53995〜54000）"),
    },
    SiteDef {
        name: "fn_local_input",
        addr: 0x0042_BE40,
        expected: &[0x55, 0x8B, 0xEC, 0x81, 0xEC, 0x00, 0x01, 0x00],
        kind: Use::VerifyOnly { instr_lens: None },
        source: site_source!("ノート §1-11（th09_disasm.txt L55570〜55573）"),
    },
    SiteDef {
        name: "fn_poll_all",
        addr: 0x0042_E9C0,
        expected: &[0x33, 0xC9, 0xE8, 0x89, 0xCE, 0xFF, 0xFF, 0xB9],
        kind: Use::VerifyOnly { instr_lens: None },
        source: site_source!("ノート §1-11（th09_disasm.txt L59478〜59480）"),
    },
    SiteDef {
        name: "fn_set_state",
        addr: 0x0042_0160,
        expected: &[0x55, 0x8B, 0xEC, 0x66, 0x8B, 0x45, 0x08, 0x66],
        kind: Use::VerifyOnly { instr_lens: None },
        source: site_source!("ノート §1-11（th09_disasm.txt L40635〜40638）"),
    },
];

/// フックを書かない範囲（半開区間`[start, end)`）。フレームのペースを変えるほかのツールのパッチとそれが飛ばす範囲、tickの戻り値のジャンプ表の手前。
/// パッチの範囲は書き始める位置から書くバイト数の分（`0x0047D5DF`はcallのrel32の位置で、オペコード`E8`は入れていない）。残る飛ばす範囲は未確定。
/// 同じツールのパッチのうち次の2つは、このツールのフックが使うので入れていない。先に書き換えられていればそれぞれの表の照合が断る。
/// - `0x0042DC45`（7バイト）と飛ばす範囲`0x0042DC4C`〜`0x0042DC8C`: `PACING_SITES`
/// - `0x004316C2`（6バイト）: `FPS_SITES`
pub const FORBIDDEN: &[AddrRange] = &[
    // パッチ`0x0042DB59`: 7バイト。
    AddrRange {
        start: 0x0042_DB59,
        end: 0x0042_DB60,
    },
    // 上のパッチが飛ばす範囲`0x0042DB60`〜`0x0042DB99`（両端を含む。続きは`0x0042DB9A`から）。
    AddrRange {
        start: 0x0042_DB60,
        end: 0x0042_DB9A,
    },
    // パッチ`0x0042F7F7`: 5バイト。
    AddrRange {
        start: 0x0042_F7F7,
        end: 0x0042_F7FC,
    },
    // パッチ`0x0047D5DF`: 4バイト。
    AddrRange {
        start: 0x0047_D5DF,
        end: 0x0047_D5E3,
    },
    // tickの`ret`（`0x0042C7B5`）・整列の`8B FF`・戻り値のジャンプ表（`0x0042C7B8`〜`0x0042C7D3`の28バイト）。`ret`へ5バイトのJMPを書くと表の先頭を壊す。
    AddrRange {
        start: 0x0042_C7B5,
        end: 0x0042_C7D4,
    },
];

// ---- メモリの確保・解放の入口（rollback）----
// rollbackを使う実行だけ照合して書く（`rollback_play::install_play`）。

/// 確保・解放の関数の入口。inline detourを書くのは`crt_malloc`・`op_new`・`crt_free`だけで、ラッパの2つは書かない。
/// どれも関数の先頭なので`[esp]`は戻りアドレス。入口はこれを呼び出し元とみなす。
/// 並びは`rollback_play::SITE_*`の番号と同じ。
pub const ALLOC_SITES: &[SiteDef] = &[
    // 確保のラッパ（ecx = 0x4AD018、引数は大きさとタグ、`ret 8`）。中でmalloc `0x47B151`を呼ぶ（そのときの戻りアドレスは`0x0040134C`）。
    SiteDef {
        name: "alloc_wrap",
        addr: 0x0040_1340,
        expected: &[0x55, 0x8B, 0xEC, 0x8B, 0x45, 0x08],
        kind: Use::Detour {
            instr_lens: &[1, 2, 3],
        },
        source: site_source!("ノート §9（th09_disasm.txt L390〜392）"),
    },
    // 解放のラッパ（`ret 4`）。中でfree `0x47B163`を呼ぶ（そのときの戻りアドレスは`0x0040136C`）。
    SiteDef {
        name: "free_wrap",
        addr: 0x0040_1360,
        expected: &[0x55, 0x8B, 0xEC, 0x8B, 0x45, 0x08],
        kind: Use::Detour {
            instr_lens: &[1, 2, 3],
        },
        source: site_source!("ノート §9（th09_disasm.txt L411〜413）"),
    },
    // CRTのmalloc（`push [0x4E2ADC]`（newの扱いのフラグ）; `push [esp+8]`; `call 0x47B125`）。トランポリンへ移すのは1命令目だけ。
    SiteDef {
        name: "crt_malloc",
        addr: 0x0047_B151,
        expected: &[0xFF, 0x35, 0xDC, 0x2A, 0x4E, 0x00],
        kind: Use::Detour { instr_lens: &[6] },
        source: site_source!("ノート §9（th09_disasm.txt L164770）"),
    },
    // operator newと見られる（`push 1`; `push [esp+8]`の後に`0x47B125`をフラグ1で呼ぶ）。
    // 移す命令に`[esp+8]`があるので入口はespを入ったときの値に戻してからトランポリンへ飛ぶ。
    SiteDef {
        name: "op_new",
        addr: 0x0047_B24E,
        expected: &[0x6A, 0x01, 0xFF, 0x74, 0x24, 0x08],
        kind: Use::Detour {
            instr_lens: &[2, 4],
        },
        source: site_source!("ノート §9（th09_disasm.txt L164853〜164854）"),
    },
    // CRTのfree（SEHの前置き`push 0xC`; `push 0x4953F0`の後に`call 0x47F0B0`）。
    // `0x47B249`（`jmp 0x47B163`の1命令）から来た呼び出しも`[esp]`は元の呼び出し元のまま。
    SiteDef {
        name: "crt_free",
        addr: 0x0047_B163,
        expected: &[0x6A, 0x0C, 0x68, 0xF0, 0x53, 0x49, 0x00],
        kind: Use::Detour {
            instr_lens: &[2, 5],
        },
        source: site_source!("ノート §9（th09_disasm.txt L164776〜164777）"),
    },
];

/// 1P / 2Pの勝ったラウンドの数（u32）。
pub const P1_WINS: u32 = 0x004A_7E98;
pub const P2_WINS: u32 = 0x004A_7E9C;
/// マッチ終了時のメニューが出ているかどうか（u8。1 = 出ている）。Matchだけで、StoryとExtraは`0x4A7ECD`。
/// 書くのは`movb`の4か所（1にする`0x4170A8` / `0x4178BE`、0にする`0x43560C` / `0x435A4A`）。
pub const MATCH_END_MENU: u32 = 0x004A_7ECE;

// ---- 対戦が終わった後の戻り道（`higanr_core::return_flow`）が読むメニューの状態（読むだけ）----
// AsciiManager（`0x4CE458`）のon_tick `0x00435B00`が出ているメニューの処理を呼ぶ。
// - 一時停止のメニュー: `PAUSE`が0でないとき（`0x00435BA8 lea 0x82a0(%esi),%ecx` → `call 0x434740`）
// - マッチ終了時のメニュー: `MATCH_END_MENU`が0でないとき（`0x00435BD4 lea 0xa7a8(%esi),%ecx` → `call 0x4355F0`）
// どちらも`+0x00`が状態、`+0x04`がフレームのカウンタ（関数の先頭の`mov %ecx,%esi`の後の`(%esi)` / `0x4(%esi)`）。実機で値を検証していない。
// 状態の値の意味は`return_flow`の`pause`と`end_menu`。
/// 一時停止のメニュー（`0x4D66F8`）。
pub const PAUSE_MENU: u32 = 0x004C_E458 + 0x82A0;
/// マッチ終了時のメニュー（`0x4D8C00`）。
pub const END_MENU: u32 = 0x004C_E458 + 0xA7A8;
pub const MENU_OBJ_STATE: u32 = 0x00;
pub const MENU_OBJ_FRAMES: u32 = 0x04;
// 足し算の書き誤りをビルド時に見つける。2つのメニューはascii.anmのスロット（`+0x8288`）より後ろにあり、重ならない。
const _: () = assert!(
    PAUSE_MENU == 0x004D_66F8
        && END_MENU == 0x004D_8C00
        && PAUSE_MENU > ASCII_ANM_LOADED_PTR
        && END_MENU > PAUSE_MENU + MENU_OBJ_FRAMES
);

// ---- マッチ終了時のメニューの項目の縁取り（`end_outline_win`）----
// メニューの`+0x08`から項目の絵の状態を持つAnmVM（0x2A4バイト）が3つ並ぶ（コンストラクタ`0x435DA0`）。
// i番目の項目はascii.anmのスクリプト 0x0D + i で動く（`0x00435640 lea 0xd(%edi)` → `0x00435651 call 0x403e00`）。
// メニューの描画`0x435A90`は項目ごとに1 VMの描画を呼ぶ（`0x00435AD2 call 0x43a950`。thiscall、ecx = `[0x4DC550]`、引数vm、`ret 4`）。メニューの中でこれを呼ぶのはここだけなのでこのcallを差し替える。
// 1 VMの描画は四角形をまとめ描きに積むだけ。実際に描くのは`0x4396A0`（thiscall、ecx = AnmManager）。
/// 3項目のAnmVMの先頭と大きさ。
pub const END_MENU_VMS: u32 = END_MENU + 0x08;
pub const ANM_VM_SIZE: u32 = 0x2A4;
/// AnmVMのフィールド: 色1（ARGB）・色2（flagsの`0x20000`のとき使う）・位置x / y（f32）。
pub const ANM_VM_COLOR1: u32 = 0x1F0;
pub const ANM_VM_COLOR2: u32 = 0x1F4;
pub const ANM_VM_POS_X: u32 = 0x208;
pub const ANM_VM_POS_Y: u32 = 0x20C;
/// AnmManagerの1 VMの描画と、まとめ描きを描く関数。
pub const ANM_DRAW_VM_FN: u32 = 0x0043_A950;
pub const ANM_FLUSH_FN: u32 = 0x0043_96A0;
/// マッチ終了時のメニューの描画のループが1 VMの描画を呼ぶcall（`E8`の位置）。
pub const END_MENU_DRAW_CALL: u32 = 0x0043_5AD2;
const _: () = assert!(END_MENU_VMS == 0x004D_8C08 && ANM_VM_SIZE * 3 == 0x7EC);

pub const END_OUTLINE_SITES: &[SiteDef] = &[
    SiteDef {
        name: "end_menu_draw_args",
        addr: END_MENU_DRAW_CALL - 7,
        expected: &[0x8B, 0x0D, 0x50, 0xC5, 0x4D, 0x00, 0x56],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[6, 1]),
        },
        source: site_source!("th09_disasm.txt L69354〜L69355（mov 0x4dc550,%ecx / push %esi）"),
    },
    SiteDef {
        name: "end_menu_draw_call",
        addr: END_MENU_DRAW_CALL,
        expected: &[0xE8, 0x79, 0x4E, 0x00, 0x00],
        kind: Use::CallRel32 {
            original_target: ANM_DRAW_VM_FN,
        },
        source: site_source!("th09_disasm.txt L69356（call 0x43a950）"),
    },
    SiteDef {
        name: "anm_draw_vm_head",
        addr: ANM_DRAW_VM_FN,
        expected: &[0x55, 0x8B, 0xEC, 0x56, 0x8B, 0x75, 0x08, 0x57],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[1, 2, 1, 3, 1]),
        },
        source: site_source!("th09_disasm.txt L76100〜（0x43a950 の先頭）"),
    },
    SiteDef {
        name: "anm_flush_head",
        addr: ANM_FLUSH_FN,
        expected: &[0x56, 0x8B, 0xF1, 0x8B, 0x86, 0xE4, 0x28, 0x01, 0x00],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[1, 2, 6]),
        },
        source: site_source!("th09_disasm.txt L74613〜（0x4396a0 の先頭）"),
    },
];

// ---- rollbackでコピーする範囲と、確保をDLLの領域へ向ける条件 ----
// 確保・解放の入口は上の`ALLOC_SITES`を使う。

/// 大きさの決まったブロック。`ptr_at`はブロックへのポインタが入っているアドレス。
/// サイドのブロックは読み込みのスレッドが1回ずつoperator newで確保し、ポインタをzGameManagerのサイドのフィールドへ書く（`0x0041B209 mov $0x4a7dc4,%esi`から`add $0x38`で回り、書く先は`esi-0x34`〜`esi-0x1C`）。大きさは各newの`push $imm32`。
pub const ROLLBACK_BLOCKS: &[RbBlock] = &[
    RbBlock {
        name: "p1_stage",
        ptr_at: 0x004A_7D90,
        size: 0x65C4,
        source: site_source!("0x0041B22B -0x34(%esi) / 0x00403AFC push"),
    },
    RbBlock {
        name: "p1_player",
        ptr_at: 0x004A_7D94,
        size: 0x30F70,
        source: site_source!("0x0041B242 -0x30(%esi) / 0x0041F18D push"),
    },
    RbBlock {
        name: "p1_bullets",
        ptr_at: 0x004A_7D98,
        size: 0x25E1C0,
        source: site_source!("0x0041B254 -0x2c(%esi) / 0x004150EB push"),
    },
    RbBlock {
        name: "p1_effects",
        ptr_at: 0x004A_7D9C,
        size: 0x2DC,
        source: site_source!("0x0041B26D -0x28(%esi) / 0x0040D326 push"),
    },
    RbBlock {
        name: "p1_enemies",
        ptr_at: 0x004A_7DA0,
        size: 0x2AC450,
        source: site_source!("0x0041B27F -0x24(%esi) / 0x0041225C push"),
    },
    RbBlock {
        name: "p1_spellcard",
        ptr_at: 0x004A_7DA4,
        size: 0x1368,
        source: site_source!("0x0041B291 -0x20(%esi) / 0x0040461B push"),
    },
    RbBlock {
        name: "p1_gui_side",
        ptr_at: 0x004A_7DA8,
        size: 0xABE8,
        source: site_source!("0x0041B2A3 -0x1c(%esi) / 0x0041A5EB push"),
    },
    // stats（スコア・残機など）。画面の数字の絵（GuiSide）はここのスコアから作る。
    // ほかのブロックは読み込みのスレッドのループで確保するが、これはマッチの初期化`0x0041AF2D`の「新規開始」の分岐で確保する。マッチの前なのでCRTのヒープにあり、DLLの領域の外になる。
    // `0x0041B082 call 0x47B24E`で確保し、`0x0041B09A rep stos`で0を埋める。`0x0041B090 add $0x38,%esi`と`cmp $0x4a7e1c`で2サイド分を回る。
    RbBlock {
        name: "p1_stats",
        ptr_at: 0x004A_7DAC,
        size: 0xA0,
        source: site_source!(
            "0x0041B069 mov $0x4a7dac,%esi / 0x0041B07D push $0xa0 / 0x0041B08A mov %edi,(%esi)"
        ),
    },
    RbBlock {
        name: "p2_stage",
        ptr_at: 0x004A_7DC8,
        size: 0x65C4,
        source: site_source!("p1_stage の欄 + 0x38"),
    },
    RbBlock {
        name: "p2_player",
        ptr_at: 0x004A_7DCC,
        size: 0x30F70,
        source: site_source!("p1_player の欄 + 0x38"),
    },
    RbBlock {
        name: "p2_bullets",
        ptr_at: 0x004A_7DD0,
        size: 0x25E1C0,
        source: site_source!("p1_bullets の欄 + 0x38"),
    },
    RbBlock {
        name: "p2_effects",
        ptr_at: 0x004A_7DD4,
        size: 0x2DC,
        source: site_source!("p1_effects の欄 + 0x38"),
    },
    RbBlock {
        name: "p2_enemies",
        ptr_at: 0x004A_7DD8,
        size: 0x2AC450,
        source: site_source!("p1_enemies の欄 + 0x38"),
    },
    RbBlock {
        name: "p2_spellcard",
        ptr_at: 0x004A_7DDC,
        size: 0x1368,
        source: site_source!("p1_spellcard の欄 + 0x38"),
    },
    RbBlock {
        name: "p2_gui_side",
        ptr_at: 0x004A_7DE0,
        size: 0xABE8,
        source: site_source!("p1_gui_side の欄 + 0x38"),
    },
    RbBlock {
        name: "p2_stats",
        ptr_at: 0x004A_7DE4,
        size: 0xA0,
        source: site_source!("p1_stats の欄 + 0x38（0x0041B090 add $0x38,%esi のループの 2 周目）"),
    },
    RbBlock {
        name: "effects_3",
        ptr_at: 0x004A_7E0C,
        size: 0x2DC,
        source: site_source!("0x0041B2D1 mov %eax,0x4a7e0c（0x0041B2CA call 0x40D320）"),
    },
    RbBlock {
        name: "gui",
        ptr_at: 0x004A_7E38,
        size: 0x1293C,
        source: site_source!("0x0041B1F7 mov %eax,0x4a7e38 / 0x00418859 push"),
    },
    RbBlock {
        name: "ex_attack",
        ptr_at: 0x004A_7E3C,
        size: 0x4C80,
        source: site_source!("0x0041B2E3 mov %eax,0x4a7e3c / 0x004157E9 push"),
    },
    RbBlock {
        name: "replay_manager",
        ptr_at: REPLAY_MANAGER_PTR,
        size: 0x164,
        source: site_source!("0x0041B102 / 0x0041B11E mov %eax,0x4a7e64 / 0x00421677 push"),
    },
];

/// EffectSysが持つポインタの先にある要素の配列。読み込みのときにCRTから確保されるのでブロックとは別にコピーする。
/// 配列の大きさは`(count + extra + 1) * 0xD8`バイト（`0x0040D398 lea 0x1(%edi,%eax,1),%edi` / `0x0040D39C imul $0xd8`）。
pub const ROLLBACK_EFFECT_ARRAYS: &[RbEffect] = &[
    RbEffect {
        name: "p1_effect_array",
        sys_ptr_at: 0x004A_7D9C,
        count: 0x100,
        extra: 7,
        source: site_source!("0x0041B25D push $0x7 / 0x0041B25F mov $0x100,%edx"),
    },
    RbEffect {
        name: "p2_effect_array",
        sys_ptr_at: 0x004A_7DD4,
        count: 0x100,
        extra: 7,
        source: site_source!("p1 と同じ呼び出し（陣のループ）"),
    },
    RbEffect {
        name: "effect_array_3",
        sys_ptr_at: 0x004A_7E0C,
        count: 0x320,
        extra: 1,
        source: site_source!("0x0041B2BF push %esi（= 1）/ 0x0041B2C3 mov $0x320,%edx"),
    },
];
/// EffectSysの中: 要素の配列のポインタ・数・足し分（`0x0040D3B9` / `0x0040D395` / `0x0040D3AD`）と要素の大きさ。
pub const EFFECT_ARRAY_PTR: u32 = 0x30;
pub const EFFECT_ARRAY_COUNT: u32 = 0x34;
pub const EFFECT_ARRAY_EXTRA: u32 = 0x38;
pub const EFFECT_ELEM_BYTES: u32 = 0xD8;

/// コピーする .dataの範囲（ゲーム自身のコードだけが参照する所）。次の所は除く:
/// - CRTの初期化の表: `0x4A0000`〜`0x4A009C`
/// - ライブラリ（D3DX・CRT）の .data: `0x4A3000`〜`0x4A7B10`と`0x4E28BC`から後
/// - 更新のリストのレジストリ: `0x4ACFC8`〜`0x4AD018`（先頭だけは`ROLLBACK_PLAY_DATA`で足す）
/// - ウィンドウとSupervisor: `0x4B30B0`〜`0x4B38B0`
/// - FPSの文字: `0x4B41B8`〜`0x4B42B8`
/// - SoundManagerから後: `0x4DC698`〜
pub const ROLLBACK_DATA: &[RbData] = &[
    RbData {
        name: "data_tables",
        start: 0x004A_00C0,
        end: 0x004A_2200,
        source: site_source!(
            "ゲームが引く最初 0x4A00C4（0x00403F64）〜最後 0x4A21DC（0x00431973）"
        ),
    },
    RbData {
        name: "game_globals",
        start: 0x004A_7C80,
        end: 0x004A_CE0C,
        source: site_source!(
            "ゲームが引く最初 0x4A7C80（0x0040E881）。ライブラリが引く最後は 0x4A7B10"
        ),
    },
    RbData {
        name: "rng_input",
        start: 0x004A_CE0C,
        end: 0x004A_CFC8,
        source: site_source!(
            "乱数 0x4ACE0C・抽選回数 0x4ACE10・InputManager 3 本（0x4ACE18 + 3 × 0x8E）"
        ),
    },
    RbData {
        name: "globals_b",
        start: 0x004A_D018,
        end: 0x004B_30B0,
        source: site_source!("レジストリの後（0x4AD018）〜窓（0x4B30B0）の前"),
    },
    RbData {
        name: "static_vms",
        start: 0x004B_38B0,
        end: 0x004B_41B8,
        source: site_source!(
            "statics.json の STATIC_VM 0x4B38B0 / 0x4B3B54 / 0x4B3DF8 〜 FPS の文字の前"
        ),
    },
    RbData {
        name: "globals_c",
        start: 0x004B_42B8,
        end: 0x004C_E438,
        source: site_source!("FPS の文字（0x100）の後 〜 AsciiManager の更新の欄の前"),
    },
    RbData {
        name: "ascii",
        start: 0x004C_E438,
        end: 0x004D_C698,
        source: site_source!(
            "AsciiManager 0x4CE458 と更新・描画の欄・AnmManager* 0x4DC550 〜 SoundManager の前"
        ),
    },
];

/// ANMのVM 1本の大きさ。エフェクトとExのVMの配列もこの大きさで確保する（`0x0040CB01 imul $0x2a4,%eax,%eax`、戻りアドレス`0x0040CB17` / `0x00440D9D imul $0x2a4,%ebx,%ebx`、戻りアドレス`0x00440DB9`）。
pub const VM_BYTES: u32 = ANM_VM_SIZE;

/// ゲーム自身のコードの範囲。戻りアドレスがここにある確保だけをDLLの領域へ向ける。
/// `0x0044E5A0`から後はD3DX・CRT（最初の関数はimportの`jmp *0x48e010`）。
pub const GAME_CODE_START: u32 = 0x0040_1000;
pub const GAME_CODE_END: u32 = 0x0044_E5A0;
/// 確保のラッパ`0x00401340`の中の`call 0x47B151`の戻りアドレス。mallocの呼び出し元がここならラッパを呼んだ所を本当の呼び出し元とみなす。
/// ラッパの戻りアドレスはmallocの入口で`[esp + 12]`にある（mallocの戻りアドレス・大きさ・ラッパの`push ebp`の上）。
pub const ALLOC_WRAP_RET: u32 = 0x0040_134C;
pub const ALLOC_WRAP_OUTER: u32 = 12;
/// ゲームのコードの中でもDLLの領域へ向けない呼び出し元（巻き戻すゲームの状態ではない確保）。
pub const ROLLBACK_EXCLUDED_CALLERS: &[RbCallers] = &[
    RbCallers {
        start: 0x0043_BE50,
        end: 0x0043_CCC6,
        // 範囲の中の確保は`0x43C6E9` / `0x43C715`（call `0x401340`）で、どちらもANMの読み込み`0x43C610`の中。読み込みのときだけ通る（preload_anm `0x43C7A0`とAnmManagerの構築`0x43CFA0`から）。
        // 文字の絵の関数`0x43BE50`も範囲に入るが、その確保はD3DXの中（`0x4524AE`から先）で起きる。領域へ向けないのは`GAME_CODE_END`の外だからで、この行によるのではない。
        why: "ANM の読み込み（0x43C610。0x43C6E9 / 0x43C715 の確保）と、文字の絵の関数 0x43BE50 を含む範囲",
    },
    RbCallers {
        start: 0x0043_F890,
        end: 0x0043_F9E6,
        why: "BGM のストリームの通知の配列（DirectSound。0x43F8EC / 0x43F94C の new）",
    },
    // ゲームのスクリーンショット`0x42F540`は確保のラッパ`0x401340`を2回呼ぶ（`0x42F5D2` 0x2C B・`0x42F60E` 0xE1000 B）。
    // P・Homeの押下は相手へ送らず、押したPCだけで撮る（`shot_key_win`）。DLLの領域へ向けるとそのPCだけ領域のtopと空きの並びが変わる。
    // 終わりは`0x0042F75C ret $0x4`（3 B）の次。
    RbCallers {
        start: 0x0042_F540,
        end: 0x0042_F75F,
        why: "ゲームのスクリーンショット（0x42F5D2 / 0x42F60E の確保。片側の PC だけで起きる）",
    },
];

/// 毎フレーム呼ぶ関数のリストのレジストリ。先頭が更新のリスト（`0x0042DCA4 mov $0x4acfc8,%ecx` → tick）、`+0x20`が描画のリスト（`0x0042C7EB lea 0x20(%ecx),%esi`）。
/// ノードのフィールド: `+0x04` = 呼ぶ関数（`0x0042C73A`）、`+0x14` = 次のノード（`0x0042C77D`）、`+0x1C` = 関数に渡すthis（`0x0042C737`）
pub const UPDATE_REGISTRY: u32 = 0x004A_CFC8;
pub const UPDATE_DRAW_HEAD: u32 = 0x20;
pub const UPDATE_NEXT: u32 = 0x14;
pub const UPDATE_FN: u32 = 0x04;
pub const UPDATE_ARG: u32 = 0x1C;

/// ScreenEffectの本体の大きさ（`0x422D2A push $0x38` → operator new `0x422D35`。`0x422D6B`〜`0x422D72`の`rep stos`も14ワードを0で埋める）。
/// 作るのは`0x422D20`だけ。それを呼ぶのは6か所（`0x416E53` / `0x417A51` / `0x417A6F` / `0x41ABED` / `0x424BA8` / `0x430521`）。
pub const SCREEN_EFFECT_BYTES: u32 = 0x38;
/// 本体が持つ自分の更新のノードと描画のノードへのポインタ（`0x422ED1 mov %esi,0x8(%ebx)` / `0x422ECE mov %edi,0xc(%ebx)`）。種類1・7は描画のノードがなく`+0x0C`は0。
/// 後始末`0x422900`は次の順に進む:
/// 1. 更新のノードの`+0x0C`を0にする（`0x422906`）
/// 2. `0x42C8C0([本体+0x0C])`で描画のノードを外す（`0x422916`）
/// 3. 本体の`+0x0C`を0にする（`0x42291C`）
/// 4. 本体を解放する（`0x422923`）
pub const SCREEN_EFFECT_UPDATE_NODE: u32 = 0x08;
pub const SCREEN_EFFECT_DRAW_NODE: u32 = 0x0C;

/// ScreenEffectの種類1つの更新の関数と描画の関数。`draw`が0の種類は描画のノードを作らない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenEffectKind {
    pub kind: u8,
    pub update: u32,
    pub draw: u32,
}

/// ScreenEffectの種類の表。作る関数`0x422D20`が`0x422D85 jmp *0x422ee0(,%edi,4)`で8つに分岐し、枝ごとに更新と描画の関数を`0x42B300`へ渡す。
/// 枝は種類0から順に`0x422D8C` / `0x422D93` / `0x422D9D` / `0x422DED` / `0x422DC5` / `0x422E12` / `0x422E37` / `0x422E5C`。
/// 下の11個の関数は`.text`では`0x422D20`だけが参照する（`.rdata`の表は未確認）。ノードの関数がここにあればScreenEffectとみなす（`is_screen_effect_fn`）。
pub const SCREEN_EFFECT_KINDS: [ScreenEffectKind; 8] = [
    ScreenEffectKind {
        kind: 0,
        update: 0x0042_22C0,
        draw: 0x0042_2B70,
    },
    ScreenEffectKind {
        kind: 1,
        update: 0x0042_2660,
        draw: 0,
    },
    ScreenEffectKind {
        kind: 2,
        update: 0x0042_2470,
        draw: 0x0042_2BD0,
    },
    ScreenEffectKind {
        kind: 3,
        update: 0x0042_25B0,
        draw: 0x0042_2CD0,
    },
    ScreenEffectKind {
        kind: 4,
        update: 0x0042_2470,
        draw: 0x0042_2B70,
    },
    ScreenEffectKind {
        kind: 5,
        update: 0x0042_24F0,
        draw: 0x0042_2C10,
    },
    ScreenEffectKind {
        kind: 6,
        update: 0x0042_24F0,
        draw: 0x0042_2C50,
    },
    ScreenEffectKind {
        kind: 7,
        update: 0x0042_27A0,
        draw: 0,
    },
];

/// ノードの関数`f`（ノードの`+0x04`）がScreenEffectのものかどうか。
pub fn is_screen_effect_fn(f: u32) -> bool {
    f != 0
        && SCREEN_EFFECT_KINDS
            .iter()
            .any(|k| k.update == f || k.draw == f)
}

// ---- 1回の描画の中で更新の走査を n + 1回回す ----
// 使うのはrollbackの進め直し（書き戻した状態から今のtickまで計算し直すこと）・観戦者の早送り・リプレイの高速再生（`rollback_play.rs`）。

/// do_frameが更新の走査を呼ぶcallの行の名前。
pub const RESIM_SCAN_SITE: &str = "resim_scan_call";
/// do_frame `0x0042DC40`が更新の走査を呼ぶcall（`0x0042DCA4 mov $0x4acfc8,%ecx` → `0x0042DCA9 call 0x42c700`）。exeの中でここだけ。
/// 差し替え先は走査を包み、普段は1回呼んで戻り値をそのまま返す。
/// do_frameは走査の戻り値で次の動きを決める（`0x0042DCB3 mov %eax,%edi` → `0x0042DCBA test %edi,%edi`）。
/// 0 = `0x0042DCC3 call 0x430230`を呼んで1を返す、−1 = 2を返す、それ以外 = 描画へ進む
pub const RESIM_SITES: &[SiteDef] = &[SiteDef {
    name: RESIM_SCAN_SITE,
    addr: 0x0042_DCA9,
    expected: &[0xE8, 0x52, 0xEA, 0xFF, 0xFF],
    kind: Use::CallRel32 {
        original_target: 0x0042_C700,
    },
    source: site_source!("ノート §15（th09_disasm.txt L58470〜L58474）"),
}];

/// SoundManager（`0x0042DCAE mov $0x4dc698,%ecx` → `0x0042DCB5 call 0x43f1f0`）。
/// `ROLLBACK_DATA`のコピーに入らないので下のフィールドは進め直しの後に進め直しの前の値へ戻す。
pub const SOUND_MANAGER: u32 = 0x004D_C698;
/// 鳴らすSEの待ち行列。idの12枠（i32。−1 = 空き）の始まりと、枠ごとの回数（i32）の始まり。
/// 追加する`0x43E2F0` / `0x43E380`は枠を探し（`lea 0x620(%ecx)`）、空きならidを書いて回数を増やす（`incl 0x650(%ecx,%eax,4)`、`0x0043E36E`）。枠の数は`cmp $0xc`（`0x0043E31E`）。
/// 鳴らす`0x43F1F0`は後半（`0x0043F660`〜`0x0043F68B`）で枠を読み、idを −1、回数を0に戻す。
/// 空きかどうかはidだけで決まるのでidを −1・回数を0にすれば追加したSEは鳴らない。パン（`+0x680`）は回数の分しか読まれないので消さなくてよい。
pub const SND_SE_IDS: u32 = 0x620;
pub const SND_SE_COUNTS: u32 = 0x650;
pub const SND_SE_SLOTS: u32 = 12;
/// SEのパン。枠`s`の`k`個目は`+0x680 + s × 0x200 + k × 4`（追加する`0x43E2F0`の`0x0043E33B shl $0x7` / `mov %edx,0x680(%ecx,%esi,4)`、空き枠なら`0x0043E35D shl $0x9`）。
/// 回数が増えるのは0x80未満のときだけ（`0x0043E331 cmp $0x80`）なので1枠のパンは0x80個（0x200バイト）まで。
/// 鳴らす`0x43F1F0`は回数の分のパンを平均する（`0x0043F689 idivl (%edi)`）。
pub const SND_SE_PANS: u32 = 0x680;
pub const SND_SE_PAN_SLOT_BYTES: u32 = 0x200;
pub const SND_SE_MAX_COUNT: u32 = 0x80;
/// SEを待ち行列に追加するゲームの関数（thiscall、ecx = `SOUND_MANAGER`、引数 (id, パン)、`ret $0x8`）と、その先頭25バイト（`0x0043E2F0`〜`0x0043E308`。`push %ebp`〜`lea 0x620(%ecx),%edx`）。
/// 進め直しで初めて起きたSEを後から追加するために呼ぶ。呼ぶ前に先頭を照合し、合わなければ呼ばずに数だけ数える。
/// 呼び方はゲーム自身と同じ（`0x00403FBC push $0x35`・`0x0040407F push $0xe` → `0x00404081 mov $0x4dc698,%ecx` → `0x00404086 call 0x43e2f0`）。
/// 待ち行列のほかに書くのは枠にないidのときの`+0x408 + id × 4`だけ（値は表`0x4A1F86 + id × 8`の定数）。
pub const SE_PUSH_FN: u32 = 0x0043_E2F0;
pub const SE_PUSH_HEAD: [u8; 25] = [
    0x55, 0x8B, 0xEC, 0x53, 0x56, 0x57, 0x8B, 0x7D, 0x08, 0x0F, 0xBF, 0x1C, 0xFD, 0x86, 0x1F, 0x4A,
    0x00, 0x33, 0xC0, 0x8D, 0x91, 0x20, 0x06, 0x00, 0x00,
];
/// カットインのSEのid（announce_attack `0x403E50`）。通常は`0x0040407F push $0xe`、種類2は`0x00403FBC push $0x35`。
/// 進め直しで初めて起きたSEを本ログでid別に数えるときに使う。
pub const SE_ID_CUTIN: u32 = 0x0E;
pub const SE_ID_CUTIN_SPELL: u32 = 0x35;
/// 選択の画面でカーソルが動いたときのSEのidとパン。
/// ゲームはカーソルを ±1する`0x0042474A`の中で鳴らす（`0x004247D6 push $0x0`・`0x004247D8 push $0xc` → `0x004247DA mov $0x4dc698,%ecx` → `0x004247DF call 0x43e2f0`）。
/// キャラ選択で相手のサイドのカーソルをDLLが書いたときも同じ音を鳴らす。「ランダム」の経路（`0x00428B48`〜 / `0x00428CC6`〜）では鳴らさない。
pub const SE_ID_MENU_CURSOR: u32 = 0x0C;
pub const SE_PAN_MENU_CURSOR: i32 = 0;
/// マッチ終了時のメニューでカーソルが動いたときのSEのidとパン（`0x0043570C push $0x0`・`0x0043570E push $0x0` → `0x00435710 mov $0x4dc698,%ecx` → `0x0043571B call 0x43e2f0`。`0x00435731`〜`0x00435740`も同じ）。
/// このツールが出す2人分のカーソルが動いたときに鳴らす。
pub const SE_ID_END_MENU_CURSOR: u32 = 0x00;
pub const SE_PAN_END_MENU_CURSOR: i32 = 0;
/// マッチ終了時のメニューの決定のSEのid。パンは0（`0x00435759 push $0x0`・`0x0043575B push $0xa` → `0x0043575D mov $0x4dc698,%ecx` → `0x00435762 call 0x43e2f0`。状態2・3の決定`0x004358AF`・`0x004359CE`も同じ）。
/// サイドが項目を確定したときに鳴らす。
pub const SE_ID_END_MENU_DECIDE: u32 = 0x0A;
/// マッチ終了時のメニューで決定を取り消したときのSEのid。パンは0。
/// ゲームのこのメニューには取り消しのキーがないのでキャラ選択で決定を取り消すときの音を使う（`0x00428F6C push %edi`（0）・`0x00428F6D push $0xb` → `0x00428F74 call 0x422f17`。`0x422F17`は`0x43E2F0`を`0x4DC698`で呼ぶだけ）。
pub const SE_ID_END_MENU_CANCEL: u32 = 0x0B;

/// マッチ終了時のメニューの音の種類に対応するSEの (id, パン)。パンはゲーム自身の呼び出しと同じでどれも0。
pub const fn end_menu_se(se: higanr_core::end_pick::Se) -> (u32, i32) {
    use higanr_core::end_pick::Se;
    match se {
        Se::Cursor => (SE_ID_END_MENU_CURSOR, SE_PAN_END_MENU_CURSOR),
        Se::Decide => (SE_ID_END_MENU_DECIDE, SE_PAN_END_MENU_CURSOR),
        Se::Cancel => (SE_ID_END_MENU_CANCEL, SE_PAN_END_MENU_CURSOR),
    }
}
/// BGMの命令の待ち行列。0x10Cバイトの枠が31個で、枠の先頭のワードが0なら空き（`0x43EE40`の`0x0043EE45 lea 0x1f88(%ecx)`・`0x0043EE50`〜`0x0043EE5F`）。
/// 命令は更新の走査の中で追加され、走査の外の`0x43F1F0`が処理して前へ詰める（`0x0043F51D mov $0x43,%ecx`の`rep movsl` = 0x10Cバイト）。
/// 進め直しの間は追加だけが進んで溜まるので進め直しの前にバックアップして後で戻す。
pub const SND_BGM_QUEUE: u32 = 0x1F88;
pub const SND_BGM_SLOT_BYTES: u32 = 0x10C;
pub const SND_BGM_SLOTS: u32 = 31;
/// 描画を待っている文字列の本数（AsciiManager `0x4CE458`の`+0x8264`）。
/// `0x4342A0`が1本ごとに増やし（`0x004342A3 mov 0x8264(%ecx)` / `0x004342C0`で書き戻し）、256本を超えた分は捨てる（`0x004342A9 cmp $0x100` → `jge`）。
/// 描画`0x434540`の後の`0x00431611 call 0x430220`（`movl $0x0,0x8264(%ecx)`）で0に戻る。描画しない進め直しの間は溜まる。コピーの範囲（`ascii`）の中にある。
pub const ASCII_COUNT: u32 = 0x004D_66BC;

// ---- `ALLOC_SITES`・`ROLLBACK_DATA`に足す分（rollback）----

/// callocの行の名前。
pub const CALLOC_SITE: &str = "crt_calloc";
/// callocと見られる`0x0047DE66`（SEHの前置き`push $0x10`; `push $0x495640`の後に`call 0x47F0B0`。`0x0047DE72`から`imul 0xc(%ebp),%esi`で2つの引数を掛ける）。トランポリンへ移すのは先頭の2命令（どちらも即値のpush）。
/// ヒープから直接確保する（`0x0047DEE8 call *0x48e18c`）ので監視しているmalloc `0x47B151`とoperator new `0x47B24E`を通らない。一方で解放は監視しているfree `0x47B163`を通る。
/// ここも監視しないと、監視の間に確保して解放したブロックを「前からあるブロックの解放」と数えてしまう。
/// 呼び出し元の8か所はどれも`0x0047_7BCB`より後（`GAME_CODE_END`の外）なのでDLLの領域へは向けず数えるだけ。
pub const CALLOC_SITES: &[SiteDef] = &[SiteDef {
    name: CALLOC_SITE,
    addr: 0x0047_DE66,
    expected: &[0x6A, 0x10, 0x68, 0x40, 0x56, 0x49, 0x00],
    kind: Use::Detour {
        instr_lens: &[2, 5],
    },
    source: site_source!("ノート §30（th09_disasm.txt L168927〜168928）"),
}];

/// レジストリのうちコピーするバイト数。更新のリストの先頭のノード（0x20 B。`0x0042C716 mov -0x4(%ebp),%esi`）と、`+0x20`の描画のリストの先頭のノード（0x20 B。`0x0042C7EB lea 0x20(%ecx),%esi`）。
/// 予測で進めたtickにラウンドが終わるとリストにノードが足されることがあるのでコピーする。
/// 残りの`+0x40`〜`+0x4F`（`0x4AD008`〜`0x4AD018`）はリストではない（`REGISTRY_TAIL_OBJ`）のでコピーしない。
pub const UPDATE_REGISTRY_BYTES: u32 = 0x40;
/// レジストリの後ろの16 B。ファイルの読み込みの処理のオブジェクトと見られる。
/// `mov $0x4ad008,%ecx`でthisにして`0x433290` / `0x4331C0` / `0x4335E0` / `0x4333B0`を呼ぶ所が6か所ある。`0x4333B0`は`+0x08`をimport `*0x48e05c`へ渡して0にし、`+0x00`は`0x433160`で、`+0x0C`はvtableの`+0x1C`で後始末して0にする。
/// コピーはしない。マッチのtickの中で変わる所は見つかっておらず、持っているハンドルを書き戻すと閉じた物を指すことがありうるため。
pub const REGISTRY_TAIL_OBJ: u32 = 0x004A_D008;
const _: () = assert!(UPDATE_REGISTRY + UPDATE_REGISTRY_BYTES == REGISTRY_TAIL_OBJ);

/// rollbackで実際にコピーする .dataの範囲。`ROLLBACK_DATA`に更新のリストの先頭を足し、`globals_c`からfpsの計測の6ワード（`FPS_TIMING_START`〜`FPS_TIMING_END`）を除く。
pub const ROLLBACK_PLAY_DATA: &[RbData] = &ROLLBACK_PLAY_DATA_ROWS;
const ROLLBACK_PLAY_DATA_ROWS: [RbData; ROLLBACK_DATA.len() + 1] = {
    let mut rows = [RbData {
        name: "update_registry",
        start: UPDATE_REGISTRY,
        end: UPDATE_REGISTRY + UPDATE_REGISTRY_BYTES,
        source: site_source!(
            "更新のリストの先頭のノード 0x4ACFC8・描画のリストの先頭のノード +0x20（0x0042C716 / 0x0042C7EB）"
        ),
    }; ROLLBACK_DATA.len() + 1];
    let mut i = 0;
    while i < ROLLBACK_DATA.len() {
        rows[i] = ROLLBACK_DATA[i];
        i += 1;
    }
    rows[GLOBALS_C_ROW] = RbData {
        name: "globals_c",
        start: FPS_TIMING_END,
        end: ROLLBACK_DATA[GLOBALS_C_ROW].end,
        source: site_source!(
            "足す前の表の globals_c から fps の計測の 6 ワード（0x4B42B8〜0x4B42CF。読み書きは 0x004316C2〜0x004317F3 だけ）を除いた残り"
        ),
    };
    rows
};
// 更新のリストは`rng_input`の直後から始まる。`ROLLBACK_DATA`が除いた隙間0x50 Bのうち除いたままにするのは後ろの16 B（`REGISTRY_TAIL_OBJ`）だけ。
const _: () = assert!(
    ROLLBACK_DATA[2].end == UPDATE_REGISTRY && ROLLBACK_DATA[3].start == REGISTRY_TAIL_OBJ + 0x10
);

// ---- rollbackのマッチのfpsの表示と、サイドの背景（Stage）のVM ----

/// fpsの計測の6ワード（`[FPS_TIMING_START, FPS_TIMING_END)`）。rollbackのコピーと書き戻しから外す。
/// - `0x4B42B8`: もう1つの時計の経路（`[0x4B3844]` ≠ 0。import `*0x48e098`）で計算し直した回数
/// - `0x4B42BC`〜`0x4B42C0`: もう1つの時計の経路で使う値
/// - `0x4B42C4`: 基準の時刻（timeGetTime）
/// - `0x4B42C8`: 初回のフラグ
/// - `0x4B42CC`: 描画の回数
///
/// 書き戻すと描画の回数も基準の時刻も古い値になり、500 ms経ったかの判定（`0x43171D cmp $0x1f4`）が毎フレーム成り立つ。
/// 少ない回数でfpsを計算し直すことになり、右下の表示とリプレイに記録される値（記録の処理`0x420348`が`FPS_SHOWN`をコピーする）が狂う。
/// 読み書きするのはfpsの計測と表示`0x4316B0`の`0x004316C2`〜`0x004317F3`だけ（呼ぶのは描画の優先度31のノード`0x431B30`と読み込みのスレッドの`0x41B566`）。更新の側は読まないので書き戻さなくてもマッチの決定性は変わらない。
/// 更新が読む`FPS_SHOWN`はもともとコピーの範囲の外（ウィンドウとSupervisorの範囲`0x4B30B0`〜`0x4B38B0`）。
pub const FPS_TIMING_START: u32 = 0x004B_42B8;
pub const FPS_TIMING_END: u32 = 0x004B_42D0;
/// 描画の回数（u32。`0x4316C2 mov 0x4b42cc,%ecx` / `0x4316D5 mov %edx,0x4b42cc` / `0x4317F3 movl $0x0,0x4b42cc`）。
pub const FPS_DRAWS: u32 = 0x004B_42CC;
/// fpsの表示の丸めた値（i16。`0x4318C3 mov %ax,0x4b36c8`。記録の処理`0x00420348 mov 0x4b36c8,%al`がリプレイへコピーする）。
#[cfg(test)]
pub const FPS_SHOWN: u32 = 0x004B_36C8;
/// 基準の時刻（timeGetTimeの値。`0x4316FA` / `0x43170D` / `0x43173F mov %eax,0x4b42c4`）。検査の偽のゲーム（`FakeGame`）のfpsの真似だけが使う。
#[cfg(test)]
pub const FPS_BASE_MS: u32 = 0x004B_42C4;
/// `ROLLBACK_DATA`の`globals_c`の行の番号（`ROLLBACK_PLAY_DATA`では始まりを`FPS_TIMING_END`にする）。
const GLOBALS_C_ROW: usize = 5;
const _: () = assert!(
    ROLLBACK_DATA[GLOBALS_C_ROW].start == FPS_TIMING_START
        && ROLLBACK_DATA[GLOBALS_C_ROW].end > FPS_TIMING_END
        && FPS_TIMING_START <= FPS_DRAWS
        && FPS_DRAWS + 4 <= FPS_TIMING_END
);

/// サイドの背景（ゲームの中の名前はStage）のANMのVMの配列`bgscroll`へのポインタ（Stage `+0x24`）と本数（Stage `+0x824`。i32）。
/// 読み込み`0x402570`がstdの先頭のi16（`0x4025B2 movswl 0x2(%eax)`）から本数を決めて確保する（`0x402611`〜`0x402633`の`imul $0x2a4` → `push $0x48e2cc`（"bgscroll"）→ `call 0x401340` → `mov %eax,0x24(%edi)`）。
/// CRTのブロックになるのでブロックのコピーにもDLLの領域にも入らない。
/// 更新`Stage::on_tick 0x402350`が毎tick物体ごとのVMを1 tick進める（`0x401241 call 0x436f30`、run_vm）。コピーしないと進め直したtickの分だけ背景の動きが先へ進む。
pub const STAGE_BG_VMS: u32 = 0x24;
pub const STAGE_BG_VM_COUNT: u32 = 0x824;
/// コピーするVMの本数の上限（サイドごと）。この本数の分の領域を取っておく。th09.datの背景の本数は最大でも54。
pub const BG_VM_MAX: u32 = 128;
/// VMの時計（`zAnmVm.current_time_in_script`の`current`。zTimer `+0x38`の`+0x08`）。
/// run_vmが先頭で読み（`0x436F86 lea 0x38(%edi),%ebx` → `0x436F8B call 0x435F00`）、末尾で1 tick進める（`0x43939E lea 0x38(%edi),%ecx` → `0x4393A1 call 0x401510` → `0x4014B0`）。
#[cfg(test)]
pub const VM_CLOCK: u32 = 0x40;
/// VMの今の命令（`zAnmVm.current_instr`）。0 = 終わったVM。run_vmは何もせず1を返す（`0x436F3D`〜`0x436F56`）。
#[cfg(test)]
pub const VM_CUR_INSTR: u32 = 0x220;

/// rollbackでコピーするVMの配列（サイドごとに1行。`Tables::th09_play`が使う）。
pub const ROLLBACK_VM_ARRAYS: &[RbVmArray] = &[
    RbVmArray {
        name: "p1_bgscroll",
        owner: STAGE_BLOCKS[0],
        ptr_off: STAGE_BG_VMS,
        count_off: STAGE_BG_VM_COUNT,
        elem: VM_BYTES,
        max: BG_VM_MAX,
        source: site_source!(
            "0x402611 mov 0x824(%edi) / 0x402617 imul $0x2a4 / 0x402628 call 0x401340 / 0x402633 mov %eax,0x24(%edi)"
        ),
    },
    RbVmArray {
        name: "p2_bgscroll",
        owner: STAGE_BLOCKS[1],
        ptr_off: STAGE_BG_VMS,
        count_off: STAGE_BG_VM_COUNT,
        elem: VM_BYTES,
        max: BG_VM_MAX,
        source: site_source!("p1_bgscroll と同じ（Stage は陣ごとに読み込む）"),
    },
];

/// th09.exeの .dataの範囲。起動から終わりまで読み書き可能なので更新のリストのノードがこの中にあれば直接読む。外にあればシステムの関数で読む。
/// 分けるのはリストの並びの監視を毎tick行うので軽くするため。
pub const IMAGE_DATA_START: u32 = 0x004A_0000;
pub const IMAGE_DATA_END: u32 = 0x004E_41FC;

// ---- 描画が消すフィールド（カットインの赤い点滅の修正）----
// 更新が値を入れ、描画が使ってから消すフィールドがある。進め直しの途中は描画しないのでそこで取ったコピーには値が残り、書き戻すたびに戻ってしまう。
// そのためコピーを取るたびにコピーの中のそのフィールドだけを描画の後の値に置き換える（`higanr_core::render_reset`）。ゲームのメモリには書かない。

/// Stageの背景に掛ける色（4 B。`+0x642C`〜`+0x642E` = RGB、`+0x642F` = α）。描画は α が0でなければAnmManagerの色`0x401620`に渡す。
/// 値を入れるのは更新`Stage::on_tick 0x402350`（優先度8 + サイド）だけ:
/// - `0x80f00000`（赤）: 色のパターン1（`0x402384`）
/// - `0x80303040`（暗）: 色のパターン2（`0x402378`）
/// - `0x40303030`: `[+0x10]+0x34`のbit 0が1のとき。パターンによらない（`0x4023A6`）
///
/// 描画`0x403680`が使った後で α を0、RGBを0x80に戻す（`0x4036ED`〜`0x403700`）。
/// 読むのは描画の`0x4033E0`（`0x403459` / `0x403463`）と`0x403680`（`0x4036CF` / `0x4036D9`）だけ。
pub const STAGE_TINT: u32 = 0x642C;
/// Stageの色のパターン（u32）。0 = なし、1 = 赤、2 = 暗。更新`0x402353`が読み、0なら色を書かない（`0x40235B je`）。
/// 0でなければ残りのtick（`+0x20`）を1減らし、尽きたらパターンと残りを0にする（`0x40236A` / `0x40236D`）。
/// スペルカードの始まり`0x403E50`が片方のサイドに1（`0x404155 movl $0x1`）、もう片方に2（`0x40416E movl $0x2`）を入れる。残りは0x1E tick（`0x404161`）。
#[cfg(test)]
pub const STAGE_TINT_MODE: u32 = 0x1C;
/// 描画`0x403680`がStageの色を戻す命令（`0x4036EB`〜`0x403700`）。`STAGE_TINT_AFTER`の根拠なので照合する。書かない。
pub const STAGE_TINT_RESET_AT: u32 = 0x0040_36EB;
pub const STAGE_TINT_RESET_CODE: &[u8] = &[
    0xB0, 0x80, // mov $0x80,%al
    0xC6, 0x87, 0x2F, 0x64, 0x00, 0x00, 0x00, // movb $0x0,0x642f(%edi)
    0x88, 0x87, 0x2E, 0x64, 0x00, 0x00, // mov %al,0x642e(%edi)
    0x88, 0x87, 0x2D, 0x64, 0x00, 0x00, // mov %al,0x642d(%edi)
    0x88, 0x87, 0x2C, 0x64, 0x00, 0x00, // mov %al,0x642c(%edi)
];
/// `STAGE_TINT_RESET_CODE`の命令の長さ（検査が1命令ずつ読んでノートと突き合わせる）。
#[cfg(all(test, dev_assets))]
pub const STAGE_TINT_RESET_LENS: &[usize] = &[2, 7, 6, 6, 6];
/// 描画の後のStageの色（`+0x642C`〜`+0x642F`の順）。
pub const STAGE_TINT_AFTER: [u8; 4] = [0x80, 0x80, 0x80, 0x00];
/// Stageのブロックの名前（`ROLLBACK_BLOCKS`の`name`。1P・2Pの順）。
pub const STAGE_BLOCKS: [&str; 2] = ["p1_stage", "p2_stage"];

/// 描画が消すフィールドの表。**追加する条件**: 更新が値を入れ、描画だけが使って消す（描画がゲームのほかの状態へ渡さない）。
/// 条件に合わず追加しないもの:
/// - Stage `+0xCD4`: 描画`0x4033E0`が読んで（`0x403425`）0にする（`0x40344F`）が、更新の側で書く所が見つからなかった
/// - エフェクト`+0xC9`: 描画`0x40DC70`が1のときだけ頂点を作り直して0にする印。同じ種別の更新`0x40D470`が毎tick無条件に1を書く（`0x40D4C0`）のでコピーの中の値によらず描画は同じになる
pub const RENDER_RESETS: &[RbRenderReset] = &[
    RbRenderReset {
        block: STAGE_BLOCKS[0],
        offset: STAGE_TINT,
        after: &STAGE_TINT_AFTER,
        code_at: STAGE_TINT_RESET_AT,
        code: STAGE_TINT_RESET_CODE,
        source: site_source!(
            "更新 0x402378 / 0x402384 / 0x4023A6 が立て、描画 0x403680 の 0x4036ED〜0x403700 が α 0・RGB 0x80 に戻す"
        ),
    },
    RbRenderReset {
        block: STAGE_BLOCKS[1],
        offset: STAGE_TINT,
        after: &STAGE_TINT_AFTER,
        code_at: STAGE_TINT_RESET_AT,
        code: STAGE_TINT_RESET_CODE,
        source: site_source!("p1_stage と同じ（描画 0x403680 は陣ごとに登録される）"),
    },
];

// ---- リプレイの自動保存（マッチ終了時のメニューの間に入力の地点から保存関数を直接呼ぶ）----
// 自動保存を有効にするとき（`replay_save_win::arm`）と呼ぶ直前（`RealSaveIo::signature_ok`）に照合する。
/// 保存関数`ReplayManager::save`（`__fastcall(this = ecx, path = edx, name = [esp+4])`、`0x00421133 ret $0x4`）。
pub const REPLAY_SAVE_FN: u32 = 0x0042_0C60;
/// その先頭の12バイト（`push ebp; mov ebp,esp; sub esp,0x618; push edi; mov edi,ecx`）。
pub const REPLAY_SAVE_SIG: [u8; 12] = [
    0x55, 0x8B, 0xEC, 0x81, 0xEC, 0x18, 0x06, 0x00, 0x00, 0x57, 0x8B, 0xF9,
];
/// 保存関数の中のebpは呼ぶ`call`の時点のespより8小さい（戻りアドレスと`0x00420C60 push ebp`）。
pub const REPLAY_SAVE_FRAME_SHIFT: u32 = 8;
/// exeのフォルダのパス（`char[0x104]`。末尾は`/`）。起動時に`0x0042E3C9`の`GetModuleFileNameA`で埋まる。
pub const EXE_DIR: u32 = 0x004A_CD08;
pub const EXE_DIR_LEN: u32 = 0x104;
/// `GAME_MODE`のMatchの値。
pub const GAME_MODE_MATCH: u32 = 2;
/// マッチに勝つのに要るラウンドの数（u32）。Match = 2、StoryとExtra = 1（`0x0041AFBA`）
/// ラウンドの終わりに、ゲームは勝ち数を1増やしてからこの値と比べる（`0x00415D8A mov 0x4a7e98(,%edi,4),%edx` → `0x00415D92` → `0x00415D99 mov 0x4a7e94,%ecx`）。
pub const ROUNDS_REQUIRED: u32 = 0x004A_7E94;
// 保存関数は使う作業領域の大きさを見積もってから確保する。`SAVE_EST_*`はその式の値（式は`replay_save::game_estimate`）。
/// 見積もりの初めの値を入れる`mov $imm32,%ecx`（`B9 EC 01 01 00`）の位置と、その値。
pub const SAVE_EST_BASE_SITE: u32 = 0x0042_0C8F;
pub const SAVE_EST_BASE: u32 = 0x0001_01EC;
/// 見積もりのループが面を使ったかどうかの印を読む位置（ebpから引く値。`0x00420CA0 mov -0x1f8(%ebp,%esi,4),%eax`）。まだ値の入っていないローカル変数を読むゲームの誤り。
pub const SAVE_EST_FLAGS_EBP: u32 = 0x1F8;
/// 面の数（`0x00420CC5 cmp $0xa,%esi`）。
pub const SAVE_EST_STAGES: usize = 10;
/// 印が0でない面ごとに足すバイト数（`0x00420CAB add $0x60,%ecx`）と、チャンクごとに足すバイト数（`0x00420CB7 add $0x54d9,%ecx`）。
pub const SAVE_EST_PER_STAGE: u32 = 0x60;
pub const SAVE_EST_PER_CHUNK: u32 = 0x54D9;
/// ReplayManagerの中のヘッダへのポインタ（`0x00420CDA mov 0x8(%edi),%esi`）。
pub const REPLAY_HEADER_PTR: u32 = 0x08;
/// ヘッダの長さ（`0x00420CDD mov $0x7b,%ecx`の0x7Bワード）。
pub const REPLAY_HEADER_LEN: u32 = 0x1EC;
/// ヘッダの中の、面を使ったかどうかの印の位置（ローカルのヘッダ`-0x218`から見た`-0x1F8`）。
pub const REPLAY_HEADER_STAGE_FLAGS: u32 = 0x20;
/// ヘッダの中のオプションのコピー（0xCCバイト。並びは`OPTIONS_BLOCK`と同じ）。読み込みのスレッドが1回だけコピーする（`0x00421266`〜`0x00421271`）。
/// 値は`higanr_core::replay_rewrite::OPTIONS_OFFSET`と同じ。
pub const REPLAY_HEADER_OPTIONS: u32 = 0xDC;
/// ヘッダの中のチャージ型（`+0x190` = 1P、`+0x191` = 2P）。マッチで使った値と違うと素の花映塚で再生したときにずれる。
pub const REPLAY_HEADER_CHARGE: u32 = REPLAY_HEADER_OPTIONS + OPT_CHARGE;
/// 面ごとのチャンクのリストの先頭（`0x00420C8C lea 0x1c(%edi),%edx`）・面の間隔（`0x00420CC2 add $0x18,%edx`）・チャンクの中の次のチャンクへのポインタ（`0x00420CB4 mov 0x14(%eax),%eax`）。
pub const REPLAY_STAGE_NODES: u32 = 0x1C;
pub const REPLAY_STAGE_STRIDE: u32 = 0x18;
pub const REPLAY_NODE_NEXT: u32 = 0x14;

// ---- ゲームのメニューが保存関数を呼ぶ2か所 ----
// 保存の画面（Story・Extra・Match）と、内蔵のネット対戦の自動保存。
// `menu_save_win::on_attach`が照合し、全部合えば2つのcallの飛び先を入口へ向ける。1行でも合わなければ何も書かない。
/// 保存の画面の呼び出し（`0x004297F1 call 0x420c60`）。ecx = `[0x4A7E64]`、edx = `replay/th9_%.2d.rpy` のパス、`push %edi`が名前。
pub const MENU_SAVE_CALL_UI: u32 = 0x0042_97F1;
/// 内蔵のネット対戦の自動保存の呼び出し（`0x00429BF6 call 0x420c60`）。edx = `./replay/th9_udn%.3d.rpy` のパス、`push $0x4a8174`が名前。
pub const MENU_SAVE_CALL_UDN: u32 = 0x0042_9BF6;
/// 保存関数の見積もりのループが面の印を読む命令（`0x00420CA0 mov -0x1f8(%ebp,%esi,4),%eax`）。DLLのトランポリンはこの命令が読む場所に正しい印を書く。
pub const MENU_SAVE_EST_LOOP: u32 = 0x0042_0CA0;

/// 2つのcallと、保存関数の先頭・見積もりのループの照合。
pub const MENU_SAVE_SITES: &[SiteDef] = &[
    SiteDef {
        name: "menu_save_call_ui",
        addr: MENU_SAVE_CALL_UI,
        expected: &[0xE8, 0x6A, 0x74, 0xFF, 0xFF],
        kind: Use::CallRel32 {
            original_target: REPLAY_SAVE_FN,
        },
        source: site_source!("ノート th09_replay_save_M5b.md §12（th09_disasm.txt L52418）"),
    },
    SiteDef {
        name: "menu_save_call_udn",
        addr: MENU_SAVE_CALL_UDN,
        expected: &[0xE8, 0x65, 0x70, 0xFF, 0xFF],
        kind: Use::CallRel32 {
            original_target: REPLAY_SAVE_FN,
        },
        source: site_source!("ノート th09_replay_save_M5b.md §12（th09_disasm.txt L52701）"),
    },
    SiteDef {
        name: "menu_save_fn_head",
        addr: REPLAY_SAVE_FN,
        expected: &REPLAY_SAVE_SIG,
        kind: Use::VerifyOnly {
            instr_lens: Some(&[1, 2, 6, 1, 2]),
        },
        source: site_source!(
            "ノート th09_replay_save_M5b.md §1 / §12（th09_disasm.txt L41565〜L41571）"
        ),
    },
    SiteDef {
        name: "menu_save_est_loop",
        addr: MENU_SAVE_EST_LOOP,
        expected: &[0x8B, 0x84, 0xB5, 0x08, 0xFE, 0xFF, 0xFF],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[7]),
        },
        source: site_source!("ノート th09_replay_save_M5b.md §5 / §12（th09_disasm.txt L41579）"),
    },
];

#[cfg(test)]
mod end_menu_se_tests;

#[cfg(all(test, dev_assets))]
mod menu_save_tests;

// ---- ネット対戦の「リプレイを保存して終了」で保存の画面を飛ばす（`higanr_core::save_skip`）----
/// 保存の画面（画面15）の副状態0の最初のフレームの分岐（`0x00429B5E testb $0x20,0x4a7ec5` → `0x00429B65 je 0x429b7a`）。`CONTINUED_BIT`が1なら何も保存せず、`0x00429B6E`のset_screen(1)でタイトルへ移る。
/// 照合だけ。ビットを立てるtickに`script_win`が照合し、合わなければ立てない（いつもの保存の画面になる）。
pub const SAVE_SKIP_SITE: SiteDef = SiteDef {
    name: "save_skip_branch",
    addr: 0x0042_9B5E,
    expected: &[0xF6, 0x05, 0xC5, 0x7E, 0x4A, 0x00, 0x20, 0x74, 0x13],
    kind: Use::VerifyOnly {
        instr_lens: Some(&[7, 2]),
    },
    source: site_source!("ノート th09_replay_save_M5b.md §11-1（th09_disasm.txt L52661〜L52662）"),
};
/// 上の分岐が見る`GLOBAL_STATE`のbit13（`testb $0x20`は2バイト目`0x4A7EC5`のbit5）。Storyでコンティニューしたかどうか。
/// ゲームが立てるのはStoryのコンティニュー（`0x00435268 orl $0x2000,0x4a7ec4`）だけで、読むのは上の分岐だけ。
pub const CONTINUED_BIT: u32 = 0x2000;

#[cfg(all(test, dev_assets))]
mod save_skip_tests;

#[cfg(test)]
mod tests;

// ---- フレームのペース（`pacing.rs`）と時刻の記録 ----
// iniの`[pacing]`で組み込むときだけ`pacing::install`が照合する。ほかのツールが`0x0042DC44`を書き換えていることがあり、`SITES`に入れるとそのとき全部のフックが止まる。

/// ゲームの計算が前提にするx87の制御ワード（精度24ビット・最近接・例外は全部マスク）。このツールが待って「始める」ときに`fldcw`でセットし直す。
/// ゲームはD3D8のCreateDeviceをFPU_PRESERVEなしで呼ぶのでD3Dがこの値にする。
pub const GAME_FPU_CW: u16 = 0x007F;

/// do_frameの先頭（照合だけ）。下のcallに来たときのスタックの形の根拠。
pub const PACING_ENTRY_SITE: &str = "pacing_frame_entry";
/// do_frameが先頭で時計を読むcall。このツールが待つときだけ飛び先を差し替える。
pub const PACING_HEAD_SITE: &str = "pacing_head_call";
/// このツールが待つときに飛ばすゲーム自身の待ちの計算（照合だけ）。
pub const PACING_SKIPPED_SITE: &str = "pacing_skipped";
/// このツールが待って「始める」ときに戻る位置（照合だけ）。アドレスはこの行から取得する。
pub const PACING_RESUME_SITE: &str = "pacing_resume";
/// 「まだ」のときに戻る位置（照合だけ）。do_frameは0を返す。アドレスはこの行から取得する。
pub const PACING_EARLY_EXIT_SITE: &str = "pacing_early_exit";
/// Presentのラッパのcall。時刻の記録に使うのでゲーム自身が待つときも飛び先を差し替える。
pub const PRESENT_SITE: &str = "present_call";

/// ペースと時刻の記録の地点の表。
pub const PACING_SITES: &[SiteDef] = &[
    SiteDef {
        name: PACING_ENTRY_SITE,
        addr: 0x0042_DC40,
        expected: &[0x56, 0x57, 0x8B, 0xF1],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[1, 1, 2]),
        },
        source: site_source!("M7 ノート §8-1（th09_disasm.txt L58438〜L58440）"),
    },
    SiteDef {
        name: PACING_HEAD_SITE,
        addr: 0x0042_DC44,
        expected: &[0xE8, 0x47, 0xF0, 0xFF, 0xFF],
        kind: Use::CallRel32 {
            original_target: 0x0042_CC90,
        },
        source: site_source!("M7 ノート §8-1（th09_disasm.txt L58441）"),
    },
    SiteDef {
        name: PACING_SKIPPED_SITE,
        addr: 0x0042_DC49,
        expected: &[
            0xDC, 0x56, 0x34, 0xDD, 0x56, 0x2C, 0xDF, 0xE0, 0xF6, 0xC4, 0x05, 0x7A, 0x03, 0xDD,
            0x56, 0x3C, 0xDC, 0x56, 0x3C, 0xDD, 0x56, 0x34, 0xDF, 0xE0, 0xF6, 0xC4, 0x41, 0x0F,
            0x85, 0x0D, 0x01, 0x00, 0x00, 0xDC, 0x5E, 0x3C, 0xDF, 0xE0, 0xF6, 0xC4, 0x41, 0x75,
            0x19, 0xDD, 0x46, 0x3C, 0xDC, 0x05, 0x78, 0x02, 0x49, 0x00, 0xDD, 0x5E, 0x3C, 0xDD,
            0x46, 0x3C, 0xDC, 0x5E, 0x2C, 0xDF, 0xE0, 0xF6, 0xC4, 0x05, 0x7B, 0xE7,
        ],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[
                3, 3, 2, 3, 2, 3, 3, 3, 2, 3, 6, 3, 2, 3, 2, 3, 6, 3, 3, 3, 2, 3, 2,
            ]),
        },
        source: site_source!("M7 ノート §8-1（th09_disasm.txt L58442〜L58464）"),
    },
    SiteDef {
        name: PACING_RESUME_SITE,
        addr: 0x0042_DC8D,
        expected: &[0x8B, 0x0D, 0x50, 0xC5, 0x4D, 0x00],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[6]),
        },
        source: site_source!("M7 ノート §8-1（th09_disasm.txt L58465）"),
    },
    SiteDef {
        name: PACING_EARLY_EXIT_SITE,
        addr: 0x0042_DD81,
        expected: &[0x5F, 0x33, 0xC0, 0x5E, 0xC3],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[1, 2, 1, 1]),
        },
        source: site_source!("M7 ノート §8-1（th09_disasm.txt L58534〜L58537）"),
    },
    SiteDef {
        name: PRESENT_SITE,
        addr: 0x0042_DD6D,
        expected: &[0xE8, 0xDE, 0xFD, 0xFF, 0xFF],
        kind: Use::CallRel32 {
            original_target: 0x0042_DB50,
        },
        source: site_source!("M7 ノート §8-1（th09_disasm.txt L58526）"),
    },
];

// ---- 画面の文字を花映塚のascii.anmの文字の絵にする（読むだけ）----
// 読むのは`overlay.rs`の`probe_game_font`、画素の変換は`higanr_core::overlay`。根拠にしたゲームの関数:
// - AsciiManagerの初期化: `0x004344E0`〜`0x00434538`
// - 文字列の描画: `0x00434540`〜
// - 文字の番号からスプライトを引く: `0x00434390`
// - 読み込みスロットを返す・読み込みを待つ: `0x0043C610` / `0x0043C7A0`
// - スプライトのUVと大きさ: `0x0043BCB0`
// - テクスチャを作る: `0x0043C4C0`〜`0x0043C58B`
// - スプライトの描画: `0x0043A0F0` / `0x0043A950`
/// ascii.anmの読み込みスロットへのポインタ（AsciiManager `0x004CE458`の`+0x8288`）。初期化で入る（`0x004344ED push $0x490f2c`（`"ascii.anm"`）→ `0x004344FA push $1` → `0x004344FC call 0x43c7a0` → `0x00434503 mov %eax,0x8288(%esi)`）。
pub const ASCII_ANM_LOADED_PTR: u32 = 0x004C_E458 + 0x8288;
/// AnmManagerへのポインタが入っているアドレス（`mov 0x4dc550,%ecx`が`0x004344F4`ほか多数）。
pub const ANM_MANAGER_PTR: u32 = 0x004D_C550;
/// AnmManagerの中の読み込みスロットの間隔（`0x0043C640` `lea (%ebx,%ebx,8),%eax; shl $5,%eax` = 番号 × 0x120）と、最初のスロットの位置（`0x0043C682 add $0x24,%esi`）。
/// ascii.anmは番号1（`push $1`）なので`[ANM_MANAGER_PTR] + 0x144`にある。`ASCII_ANM_LOADED_PTR`の値がこれと違えば読み込みスロットではない何かを指している。
pub const ANM_LOADED_STRIDE: u32 = 0x120;
pub const ANM_LOADED_START: u32 = 0x24;
pub const ASCII_ANM_INDEX: u32 = 1;
// 読み込みスロットのフィールド。
/// ファイルの中身へのポインタ。0 = 未読み込み（`0x0043C69F mov %eax,0x4(%esi)`）
pub const LOADED_FILE: u32 = 0x04;
/// スプライトの配列へのポインタ（1つ0x44バイト。`0x0043C71A mov %eax,0xc(%esi)`）。
pub const LOADED_SPRITES: u32 = 0x0C;
/// 読み込みの進み。読み込みを頼むと1になり（`0x0043C7C3 movl $1,0x18(%esi)`）、読み込みのスレッドが0に戻す。ゲームは`0x0043C7D0`〜 で0になるまで待つ。
pub const LOADED_PROGRESS: u32 = 0x18;
/// ファイル名（`0x0043C6A2`〜 で文字列をコピーする）。
pub const LOADED_NAME: u32 = 0x20;
/// 読み込みスロットの名前の期待値（`0x00490F2C`の文字列）。
pub const ASCII_ANM_NAME: &[u8] = b"ascii.anm\0";
/// スプライト1つの大きさ（`0x00434399 imul $0x44,%eax`）。文字`c`のスプライトは番号`c − 0x20`（`0x00434619 sub $0x20,%ecx`）。
pub const SPRITE_STRIDE: u32 = 0x44;
pub const SPRITE_CHAR_BASE: u32 = 0x20;
// スプライトのフィールド。
/// IDirect3DTexture8へのポインタ。
pub const SPRITE_TEXTURE: u32 = 0x04;
/// テクスチャの上の矩形（画素、f32）。ゲームはこれをテクスチャの大きさで割って`+0x20`〜`+0x2C`のUVを作る（`0x0043BCD6`〜）。
pub const SPRITE_X0: u32 = 0x08;
pub const SPRITE_Y0: u32 = 0x0C;
pub const SPRITE_X1: u32 = 0x10;
pub const SPRITE_Y1: u32 = 0x14;
/// テクスチャの高さと幅（画素、f32）。
pub const SPRITE_TEX_H: u32 = 0x18;
pub const SPRITE_TEX_W: u32 = 0x1C;
/// 絵の高さと幅（ANMの上の画素、f32）。描く大きさはこれに文字列の拡大を掛けたもの（`0x0043A982`〜 がVMの`+0x28` × `+0x18`を半分にして使う）。
pub const SPRITE_H: u32 = 0x30;
pub const SPRITE_W: u32 = 0x34;
/// IDirect3DTexture8のGetLevelDesc（引数は段階0と&desc）。ゲーム自身も呼ぶ（`0x0043C8A6 call *0x38(%ecx)`）。
pub const TEX_GETLEVELDESC_SLOT: u32 = 0x38;
/// D3DSURFACE_DESC（8ワード）の中の位置（SDKの並び: Format・Type・Usage・Pool・Size・MultiSampleType・Width・Height）。
pub const SURFACE_DESC_FORMAT: usize = 0;
pub const SURFACE_DESC_WIDTH: usize = 6;
pub const SURFACE_DESC_HEIGHT: usize = 7;

// ---- 文字の描画の後で頂点ストリーム0を戻す（読むだけ）----
// ゲームは頂点の形のキャッシュが2ならストリーム0に自分の頂点バッファが入っているものとして描く。SetVertexShader（0x102）・SetStreamSource・ステージ0の2つの設定を飛ばし（`0x0043B449`〜`0x0043B4A6`）、`0x0043B4BB`のDrawPrimitiveへ進む。
// そのためこのツールが描いてストリーム0が変わったら元へ戻す（`overlay::stream0_to_restore`）。
// ゲーム自身にもDrawPrimitiveUPの後でキャッシュを0xFFにする所がある（`0x00417447`のDrawPrimitiveUP → `0x00417453 call 0x40e380`）。
/// AnmManagerの頂点の形のキャッシュ（1バイト。`0x0043B449 cmpb $0x2,0x12886(%esi)`・`0x0043B4A6 movb $0x2`・`0x0040E380 movb $0xff`）。
pub const ANM_VTX_FORMAT: u32 = 0x12886;
/// キャッシュがこの値ならゲームはストリーム0に`[AnmManager + ANM_QUAD_VB]`が入っているものとして描く。
pub const ANM_VTX_FORMAT_QUAD_VB: u8 = 2;
/// ゲームの頂点バッファへのポインタ。`0x0043BB4E`のCreateVertexBuffer（長さ0x50・FVF 0x102・MANAGED）が書き、`0x0043B465`が読んで`0x0043B478`でSetStreamSourceに渡す。`0x0042F3D0`がReleaseして0にする。
pub const ANM_QUAD_VB: u32 = 0x12890;
/// そのstride（`0x0043B472 push $0x14`。作った直後の`0x0043BB8B`のSetStreamSourceも同じ）。
pub const ANM_QUAD_VB_STRIDE: u32 = 0x14;
// `stream0_to_restore`はキャッシュから頂点バッファまでを1回で読む。そのためこの順に並び、バッファが4バイトの境界にあること。
const _: () = assert!(ANM_VTX_FORMAT < ANM_QUAD_VB && ANM_QUAD_VB.is_multiple_of(4));

#[cfg(all(test, dev_assets))]
mod pacing_tests;

#[cfg(all(test, dev_assets))]
mod resim_tests;

#[cfg(test)]
mod game_font_tests;

#[cfg(all(test, dev_assets))]
mod screen_effect_tests;

#[cfg(test)]
mod render_reset_tests;

// ---- rollbackで確定するまで鳴らすのを待つSE（被弾音）----

/// 被弾のSEのid。被弾の処理`0x41E420`が`0x0041E449 push $0x4` → `0x0041E450 call 0x43e380`で待ち行列へ追加する（`0x43E2F0`と同じ`SOUND_MANAGER +0x620`）。
/// idを変数で渡す呼び出し（`0x40ACC5`・`0x41F45A`）もあるので被弾のほかでid 4が鳴らないとは言い切れない。
pub const SE_ID_HIT: u32 = 0x04;
/// ラストライフになる被弾のとき、被弾のSEに続けて追加するSEのid（`0x0041E61A push $0x30` → `0x0041E621 call 0x43e2f0`）。警報音かどうかは耳で未確認。
pub const SE_ID_LAST_LIFE: u32 = 0x30;

// ---- ウィンドウを作る呼び出し（iniの`[window]`で大きさ・位置・枠・最前面を決める）----
// DllMainの中（メインスレッドが走り出す前。`window_win::install`）で照合して書く。合わなければ何も書かず、ウィンドウはゲームのままになる。
// 対象はウィンドウモードの呼び出しだけ。フルスクリーンの呼び出し`0x42D56E`は変えない。

/// ウィンドウモードのときに`CreateWindowExA`を呼ぶ命令（`call *0x48e1fc`。6バイト`FF 15 FC E1 48 00`）。
pub const WINDOW_CREATE_CALL: u32 = 0x0042_D5C2;
/// `CreateWindowExA`のIAT（`.rdata`）。差し替えた関数は呼ぶ時点でここに入っているアドレスで元の関数を呼ぶ。
pub const WINDOW_CREATE_IAT: u32 = 0x0048_E1FC;
/// 照合する行の名前。範囲は引数を積む命令の全部と最後の`call`。
pub const WINDOW_CREATE_SITE: &str = "window_create_call";
/// 照合する範囲の先頭から`WINDOW_CREATE_CALL`までのバイト数。
pub const WINDOW_CREATE_CALL_OFFSET: usize = 43;
/// ウィンドウを作る呼び出しの照合の表（49バイト）。
pub const WINDOW_CREATE_SITES: &[SiteDef] = &[SiteDef {
    name: WINDOW_CREATE_SITE,
    addr: 0x0042_D597,
    expected: &[
        0x6A, 0x00, 0x53, 0x6A, 0x00, 0x6A, 0x00, 0x8D, 0x84, 0x48, 0xE0, 0x01, 0x00, 0x00, 0x50,
        0x57, 0x68, 0x00, 0x00, 0x00, 0x80, 0x68, 0x00, 0x00, 0x00, 0x80, 0x68, 0x00, 0x00, 0x0A,
        0x10, 0x68, 0xE4, 0x01, 0x49, 0x00, 0x68, 0x1C, 0x02, 0x49, 0x00, 0x6A, 0x00, 0xFF, 0x15,
        0xFC, 0xE1, 0x48, 0x00,
    ],
    kind: Use::VerifyOnly {
        instr_lens: Some(&[2, 1, 2, 2, 7, 1, 1, 5, 5, 5, 5, 5, 2, 6]),
    },
    source: site_source!("ノート th09_window_size.md §2（th09_disasm.txt L57870〜L57883）"),
}];
// 照合する範囲の最後の6バイトが差し替えるcallそのもの（ビルド時に検証する）。
const _: () =
    assert!(WINDOW_CREATE_SITES[0].addr + WINDOW_CREATE_CALL_OFFSET as u32 == WINDOW_CREATE_CALL);
const _: () = assert!(WINDOW_CREATE_SITES[0].expected.len() == WINDOW_CREATE_CALL_OFFSET + 6);

#[cfg(all(test, dev_assets))]
mod window_size_tests;

// ---- 起動の計測の守り（起動直後のリフレッシュレートの計測`0x42F1A0`のBeginScene）----
// ゲームの計測はPresentが失敗するとResetの戻り値を見ずに次のBeginSceneへ進む。デバイスが失われているとsystemのd3d8.dllの中で落ちる。
// そこでBeginSceneの呼び出しの14バイトを差し替え、デバイスが失われていれば計測の終わりの判定へ抜ける。
// DllMainの中で照合して書く（`calib_guard_win::install`）。合わなければ何も書かず、計測はゲームのままになる。

/// 計測がBeginSceneを呼ぶ所の行の名前。
pub const CALIB_GUARD_SITE: &str = "calib_begin_scene";
/// 抜ける先（計測の終わりの判定。`0x42F2A8 mov $0x4b3100,%ecx`）。esiには取れたサンプルの数が入ったまま。
pub const CALIB_ABORT_TARGET: u32 = 0x0042_F2A8;
/// 照合して書く範囲の長さ（`call rel32` 5 + `test eax,eax` 2 + `jnz rel32` 6 + `nop` 1）。
pub const CALIB_GUARD_LEN: usize = 14;
/// 計測がBeginSceneを呼ぶ所の照合の表（14バイト）。
pub const CALIB_GUARD_SITES: &[SiteDef] = &[SiteDef {
    name: CALIB_GUARD_SITE,
    addr: 0x0042_F1D9,
    expected: &[
        0xA1, 0x08, 0x31, 0x4B, 0x00, 0x8B, 0x08, 0x50, 0xFF, 0x91, 0x88, 0x00, 0x00, 0x00,
    ],
    kind: Use::VerifyOnly {
        instr_lens: Some(&[5, 2, 1, 6]),
    },
    source: site_source!("ノート th09_calib_guard.md §2（th09_disasm.txt L60261〜L60264）"),
}];
const _: () = assert!(CALIB_GUARD_SITES[0].expected.len() == CALIB_GUARD_LEN);

#[cfg(all(test, dev_assets))]
mod calib_guard_tests;

// ---- フルスクリーンの垂直同期（`[pacing] vsync`）と、デバイスが失われている間のメインループ ----
// どちらもDllMainの中で照合して書く（`vsync_answer_win::install`・`lost_sleep_win::install`）。合わなければ何も書かない。

/// custom.exeの設定「垂直同期を取らない」を返す関数（ecx = Supervisor。`[ecx+0x450]`のbit 5）。
pub const VSYNC_FLAG_FN: u32 = 0x0042_ED50;
/// 設定が入っているワード（Supervisor `0x4B3100`の`+0x450`）とビット。1 = 垂直同期を取らない
#[cfg_attr(all(test, not(dev_assets)), allow(dead_code))] // 製品の経路だけが使う。使う検査は開発側の資料を読むものだけ
pub const VSYNC_OFF_WORD: u32 = 0x004B_3550;
pub const VSYNC_OFF_BIT: u32 = 0x20;
/// `call 0x42ed50`の2か所の照合の表（起動時の設定の読み込みと、起動の計測の終わりの判定）。
/// 書くのは各行の`VSYNC_ANSWER_CALL_AT`の5バイトだけ。答えをiniの値に替える。
pub const VSYNC_ANSWER_SITES: &[SiteDef] = &[
    SiteDef {
        name: "vsync_answer_startup",
        addr: 0x0042_FB4B,
        expected: &[
            0x8B, 0xCB, 0xE8, 0xFE, 0xF1, 0xFF, 0xFF, 0x85, 0xC0, 0x74, 0x1C,
        ],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[2, 5, 2, 2]),
        },
        source: site_source!(
            "ノート th09_fullscreen_vsync.md §2（th09_disasm.txt L61017〜L61020）"
        ),
    },
    SiteDef {
        name: "vsync_answer_calib",
        // 起動の計測の守りの抜け先と同じ命令（`mov $0x4b3100,%ecx`）。
        addr: CALIB_ABORT_TARGET,
        expected: &[
            0xB9, 0x00, 0x31, 0x4B, 0x00, 0xE8, 0x9E, 0xFA, 0xFF, 0xFF, 0x85, 0xC0, 0x0F, 0x85,
            0xE2, 0x00, 0x00, 0x00,
        ],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[5, 5, 2, 6]),
        },
        source: site_source!(
            "ノート th09_fullscreen_vsync.md §2（th09_disasm.txt L60327〜L60330）"
        ),
    },
];
/// 各行の`call 0x42ed50`のアドレス（`VSYNC_ANSWER_SITES`と同じ順）。
pub const VSYNC_ANSWER_CALL_AT: [u32; 2] = [0x0042_FB4D, 0x0042_F2AD];

/// メインループがデバイスの状態を聞く所（TestCooperativeLevel。`mov 0x4b3108,%eax` 〜 `call *0xc(%ecx)`の11バイト）。`call 入口` ＋ `nop` × 6 に替える。
/// デバイスが失われている間、ゲームはここを待たずに呼び続けてCPUのコアを1つ使い続ける。入口は失敗のときだけ少し寝る。
pub const LOST_SLEEP_LEN: usize = 11;
pub const LOST_SLEEP_SITES: &[SiteDef] = &[SiteDef {
    name: "lost_sleep_testcoop",
    addr: 0x0042_E692,
    expected: &[
        0xA1, 0x08, 0x31, 0x4B, 0x00, 0x8B, 0x08, 0x50, 0xFF, 0x51, 0x0C,
    ],
    kind: Use::VerifyOnly {
        instr_lens: Some(&[5, 2, 1, 3]),
    },
    source: site_source!("ノート th09_fullscreen_vsync.md §3（th09_disasm.txt L59184〜L59187）"),
}];
const _: () = assert!(LOST_SLEEP_SITES[0].expected.len() == LOST_SLEEP_LEN);

// ---- リリカの9面の会話に出るメルランとルナサの立ち絵のファイル名の表（.data）----
// 1Pがリリカ（キャラ6）で9面（`[0x4A7E8C]` = 8）に入るとき、ゲームは`0x0041A05A mov 0x4a19c4(,%edx,4),%eax`で1Pの色（0 = 1Pカラー、1 = 2Pカラー）から引く。
// 2Pカラーの欄が指す`pl06b_fc_s.anm`は`th09.dat`に入っていない。

/// 1Pカラーのファイル名`pl06_fc_s.anm`のアドレス（表の1つ目の欄の値）。
pub const LYRICA_FACE_1P: u32 = 0x0048_EF24;
/// 2Pカラーの欄のアドレス。ここへ`LYRICA_FACE_1P`を書く。
pub const LYRICA_FACE_2P_SLOT: u32 = LYRICA_FACE_SITE.addr + 4;
/// 表の2つの欄（1Pカラー・2Pカラーのファイル名のアドレス）。
pub const LYRICA_FACE_SITE: SiteDef = SiteDef {
    name: "lyrica_face_table",
    addr: 0x004A_19C4,
    expected: &[0x24, 0xEF, 0x48, 0x00, 0x14, 0xEF, 0x48, 0x00],
    kind: Use::VerifyOnly { instr_lens: None },
    source: site_source!("Lyrica_2P_Color_Crash_20261214_WIP.md §1"),
};

/// ANMを読み込む関数`0x0043C7A0`の中で、ファイルを読んで記録を作る`0x0043C610`を呼ぶ所。
/// 戻った時点では画素はまだメモリの上にある。この後`0x0043C7C3`が立てる依頼を見て主スレッドがテクスチャを作る。
pub const ANM_READ_CALL_SITE: SiteDef = SiteDef {
    name: "anm_read_call",
    addr: 0x0043_C7AC,
    expected: &[0xE8, 0x5F, 0xFE, 0xFF, 0xFF],
    kind: Use::CallRel32 {
        original_target: ANM_READ_SITES[0].addr,
    },
    source: site_source!("Lyrica_2P_Color_Crash_20261214_WIP.md §2-1"),
};
/// ANMの記録の中で、ファイルの中身へのポインタの位置（`0x0043C69F mov %eax,0x4(%esi)`）。
pub const ANM_RECORD_FILE: u32 = 0x04;
/// 呼ぶ関数の入口（照合だけ）。解放の関数は`ALLOC_SITES`の`free_wrap`。
/// - `anm_read`: thiscall。引数はスロットとファイル名。戻り値は記録のアドレス（失敗は0）
/// - `load_file`: fastcall。ecx = ファイル名、edx = 大きさの書き込み先、スタックに0（`th09.dat`から読む）。戻り値は中身のアドレス（失敗は0）
pub const ANM_READ_SITES: &[SiteDef] = &[
    SiteDef {
        name: "anm_read",
        addr: 0x0043_C610,
        expected: &[0x55, 0x8B, 0xEC, 0x83, 0xEC, 0x08, 0x53],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[1, 2, 3, 1]),
        },
        source: site_source!("Lyrica_2P_Color_Crash_20261214_WIP.md §2-1"),
    },
    SiteDef {
        name: "load_file",
        addr: 0x0042_C970,
        expected: &[0x55, 0x8B, 0xEC, 0x51, 0x53, 0x56, 0x57, 0x8B, 0xF1],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[1, 2, 1, 1, 1, 1, 2]),
        },
        source: site_source!("Lyrica_2P_Color_Crash_20261214_WIP.md §2-1"),
    },
];
/// `load_file`が書く大きさは先頭の目印4バイトを含む。中身はその分短い（`0x0042C347 add $0xfffffffc,%edx`）。
pub const LOAD_FILE_MARK_LEN: u32 = 4;
/// ゲームのヒープのオブジェクト。解放の関数のecxに渡す。
pub const GAME_HEAP: u32 = 0x004A_D018;

#[cfg(all(test, dev_assets))]
mod fullscreen_vsync_tests;

// ---- fpsの表示の測り（`0x4316B0`）----
// ゲームは描画した時刻をtimeGetTimeのmsで読んでfpsを測る。描画の回数を足す`0x4316C2`をinline detourで差し替え、フレームを始めた時刻（QPC）で測ったfpsを出す（`fps_win`）。
// 差し替え先は次のどちらかへ飛ぶ:
// - 表示を作る`0x431805`: st(0) = fps、`-0x4(%ebp)` = floatのfps、espを8下げ、`[0x4B42CC]` = 0 にして入る
// - 表示を作らない`0x4318E5`
//
// DllMainの中で照合して書く。ほかのツールが同じ地点を書いていれば先頭の行の照合が断る。

/// 描画の回数を足す命令の行の名前（`FPS_SITES[0]`）。
pub const FPS_HOOK_SITE: &str = "fps_draw_count";
/// 描画を飛ばす設定（u8）。関数の先頭の`0x4316B6 movzbl 0x4b353a,%eax`で読まれ、差し替える命令の時点で`eax`にゼロ拡張で入っている。
#[cfg(test)]
pub const FPS_SKIP_WORD: u32 = 0x004B_353A;
/// 0以外ならゲームはtimeGetTimeの代わりにもう1つの時計（`*0x48e098`）で測る（`0x4316CC mov 0x4b3844,%eax`・`0x4316D3 cmp %ebx,%eax`・`0x4316DB jne 0x431749`）。そのときこのツールの測りは使わない。
/// 書く命令は逆アセンブルになく、初期値のない .dataにあるので0のまま。
pub const FPS_QPC_FLAG: u32 = 0x004B_3844;
/// 表示を作る側の入口（`fstpl (%esp)`）。st(0)にfpsを積んで入る。
pub const FPS_SHOW_AT: u32 = 0x0043_1805;
/// 表示を作らない側の入口（`mov 0x4b36a8,%eax`）。
pub const FPS_NO_SHOW_AT: u32 = 0x0043_18E5;

/// fpsの測りの照合の表。書くのは先頭の1行（`Detour`）だけ。
/// ほかの行で照合する前提: 関数の先頭（`edi` = this、`eax` = 描画を飛ばす設定）、差し替える命令の次の2命令（`ecx`・`edx`・`ebx`の値は後で使われない）、2つの飛び先
pub const FPS_SITES: &[SiteDef] = &[
    SiteDef {
        name: FPS_HOOK_SITE,
        addr: 0x0043_16C2,
        expected: &[0x8B, 0x0D, 0xCC, 0x42, 0x4B, 0x00],
        kind: Use::Detour { instr_lens: &[6] },
        source: site_source!("th09_disasm.txt L63282（0x4316B0 の関数の中）"),
    },
    SiteDef {
        name: "fps_fn_head",
        addr: 0x0043_16B0,
        expected: &[
            0x55, 0x8B, 0xEC, 0x83, 0xEC, 0x0C, 0x0F, 0xB6, 0x05, 0x3A, 0x35, 0x4B, 0x00, 0x53,
            0x56, 0x57, 0x8B, 0xF9,
        ],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[1, 2, 3, 7, 1, 1, 1, 2]),
        },
        source: site_source!("th09_disasm.txt L63274〜L63281"),
    },
    SiteDef {
        name: "fps_after_count",
        addr: 0x0043_16C8,
        expected: &[
            0x8D, 0x54, 0x01, 0x01, 0xA1, 0x44, 0x38, 0x4B, 0x00, 0x33, 0xDB,
        ],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[4, 5, 2]),
        },
        source: site_source!("th09_disasm.txt L63283〜L63285"),
    },
    SiteDef {
        name: "fps_show_target",
        addr: FPS_SHOW_AT,
        expected: &[0xDD, 0x1C, 0x24, 0x68, 0x08, 0x0B, 0x49, 0x00],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[3, 5]),
        },
        source: site_source!("th09_disasm.txt L63369〜L63370"),
    },
    SiteDef {
        name: "fps_no_show_target",
        addr: FPS_NO_SHOW_AT,
        expected: &[0xA1, 0xA8, 0x36, 0x4B, 0x00, 0x85, 0xC0],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[5, 2]),
        },
        source: site_source!("th09_disasm.txt L63423〜L63424"),
    },
];

#[cfg(test)]
mod fps_tests;

// ---- パッドの十字キー（POVハット）を方向のビットに足す入口 ----
// ゲームは十字キーを読まないのでパッド1台を読む関数`0x0042B410`の戻り値に十字キーの方向をORする。
// DLLの初期化（`pad_extra_win::on_attach`）で照合して書く。1行でも合わなければ何も書かない。

/// パッド1台を読む関数（ecx = サイド、edx = デバイス番号、スタックに1ワード、`ret 4`）。スタックのワードにパッドの入力をORして返す。入口は元のこの関数を同じ引数で呼ぶ。
pub const PAD_READ_FN: u32 = 0x0042_B410;
/// パッドのIDirectInputDevice8へのポインタの表。`[PAD_DEVICE_SLOTS + 4 × デバイス番号]`（`0x0042B419 mov 0x4b3114,%eax`・`0x0042B43C mov 0x4b3118,%eax`・`0x0042B449 mov 0x4b3114(,%esi,4),%eax`）。
/// ゲームは2つとも0でなければDirectInputで読み、どちらかが0ならwinmm（`joyGetPosEx`）で読む。パッドが1台のときはwinmmになる。
pub const PAD_DEVICE_SLOTS: u32 = 0x004B_3114;
/// 上の表の2つ目（1つ目の4バイト後）。
pub const PAD_DEVICE_SLOT_1: u32 = PAD_DEVICE_SLOTS + 4;
/// IDirectInputDevice8のvtableのGetDeviceStateの位置（バイト）。ゲームの`0x0042B4BF call *0x24(%edx)`。
pub const DI_GET_DEVICE_STATE_OFFSET: u32 = 0x24;

/// パッドを読む4つのcallと、呼び先の先頭・最後の`ret 4`。書くのはcallの4行の飛び先だけ。
/// 先頭（`push ebp; mov ebp,esp; sub esp,0x148`）と最後（`mov esp,ebp; pop ebp; ret 4`）は引数の渡し方が想定と同じかを見る照合に使う。
pub const PAD_SITES: &[SiteDef] = &[
    SiteDef {
        name: "pad_call_poll_merged_1p",
        addr: 0x0042_BD7F,
        expected: &[0xE8, 0x8C, 0xF6, 0xFF, 0xFF],
        kind: Use::CallRel32 {
            original_target: PAD_READ_FN,
        },
        source: site_source!("ノート th09_pad_pov.md §2（th09_disasm.txt L55495）"),
    },
    SiteDef {
        name: "pad_call_poll",
        addr: 0x0042_BDB2,
        expected: &[0xE8, 0x59, 0xF6, 0xFF, 0xFF],
        kind: Use::CallRel32 {
            original_target: PAD_READ_FN,
        },
        source: site_source!("ノート th09_pad_pov.md §2（th09_disasm.txt L55514）"),
    },
    SiteDef {
        name: "pad_call_local_1p",
        addr: 0x0042_C140,
        expected: &[0xE8, 0xCB, 0xF2, 0xFF, 0xFF],
        kind: Use::CallRel32 {
            original_target: PAD_READ_FN,
        },
        source: site_source!("ノート th09_pad_pov.md §2（th09_disasm.txt L55815）"),
    },
    SiteDef {
        name: "pad_call_local_2p",
        addr: 0x0042_C161,
        expected: &[0xE8, 0xAA, 0xF2, 0xFF, 0xFF],
        kind: Use::CallRel32 {
            original_target: PAD_READ_FN,
        },
        source: site_source!("ノート th09_pad_pov.md §2（th09_disasm.txt L55816）"),
    },
    SiteDef {
        name: "pad_fn_head",
        addr: PAD_READ_FN,
        expected: &[0x55, 0x8B, 0xEC, 0x81, 0xEC, 0x48, 0x01, 0x00, 0x00],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[1, 2, 6]),
        },
        source: site_source!("ノート th09_pad_pov.md §1（th09_disasm.txt L54743〜54745）"),
    },
    SiteDef {
        name: "pad_fn_ret",
        addr: 0x0042_B732,
        expected: &[0x8B, 0xE5, 0x5D, 0xC2, 0x04, 0x00],
        kind: Use::VerifyOnly {
            instr_lens: Some(&[2, 1, 3]),
        },
        source: site_source!("ノート th09_pad_pov.md §1（th09_disasm.txt L54986〜54988）"),
    },
];

#[cfg(all(test, dev_assets))]
mod pad_tests;
