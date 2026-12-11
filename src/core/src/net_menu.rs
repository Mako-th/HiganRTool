//! ゲーム内メニューのステートマシンと画面に出す固定の文の表（pure。確保しない）。入口は`ui_entry`（Matchの「妖怪 対 妖怪」の決定を借りる）。
//! - ステートマシン`Menu`: ゲームのスレッドで1 tickに1回進める（カーソルの反応を遅らせないため）。入力はゲームへ渡さない（呼び手が0をfeedする）。自分のワード（`0x0042BE40` / pollのサイド0の値）の押した瞬間で動く。閉じるときはローカルのワードが0になるまで0を渡し続けてからゲームへ返す（押したままのキーをゲームが「押した瞬間」と読まないため）。
//! - 監視のスレッドから来る状態`Note`: 文字列でなく「種類（`Event` / `CodeState`）＋数」。メニューが下の固定の文から文を選ぶので画面に出る文字は全部この表の文字と数字・ASCIIだけになる（文字の表`overlay::ui_glyphs`に無い文字を出さない）。相手の名前だけは表に無い文字がありうるので書き手（監視のスレッド）が`sanitize_name`で`?`に直してから渡す。
//! - 描く行`LineBuf`: スタックの固定の配列（確保しない）。
//!
//! 文言の規律: このツールが何をどう描いたか・画面から読めない数値（文字数・時間・サイド・形）は書く。ゲームの仕様は説明しない。状態の文には次にすることを1つ添える。adonisの語（「同期ズレ」）に合わせる。
#![forbid(unsafe_code)]

use crate::code::DEFAULT_TTL_SECS;
use crate::delay_pick::DelayChoice;
use crate::handshake::FailReason;
use crate::input_model::keys;
use crate::lan_addr::{AddrBuf, AddrInput, AddrWhy, LanAddr};
use crate::lang::{Lang, Tx};
use crate::link::Restarts;
use crate::lobby::{LobbyRoom, LobbyRow, LobbySnapshot};
use crate::match_gate::{MATCH_WAIT_MS, NoMatch};
use crate::menu_model::{CANCEL_BITS, DECIDE_BITS};
use crate::mode_pick::{MAX_PICK_DELAY, Pick, Shape};
use crate::nat::FailKind;
use crate::player_name::{NameBuf, NameInput, NameWhy};
use crate::return_flow::Why;
use crate::room_input::{Edit, RoomBuf, RoomInput};
use crate::spectate_room::{JOINER_GIVE_UP_MS, JoinerFailure, JoinerPhase, JoinerStatus};
use crate::ui_layout::RowStyle;
use crate::update::wire_build;
use crate::update_notice::{Found, Version};
use crate::vpn_net::{VpnSet, VpnTool};
use crate::watch_list::{ListStatus, WATCH_NAME_MAX, WatchRow, WatchSnapshot};
use crate::wire::{Mode, PROTO_VER, Seat, SeatWish};

/// 文の定数とその全部を並べた表`TEXTS`を1つの書き方から作る（定数を足して表に入れ忘れることが無い）。
/// 1項目は日本語と英語のペア（`lang::Tx`）。語順が違うので数や名前を挟む文は前後の片方が空のことがある。
macro_rules! texts {
    ($($(#[$m:meta])* $name:ident = $ja:expr, $en:expr;)*) => {
        $($(#[$m])* pub const $name: Tx = Tx { ja: $ja, en: $en };)*
        /// 画面に出す固定の文の全部（両方の言語）。ここに無い文字は文字の表に無く、`?`で描かれる。
        pub const TEXTS: &[Tx] = &[$($name),*];
    };
}

texts! {
    T_GROUP_PLAY = "対戦", "Play";
    T_GROUP_WATCH = "観戦", "Watch";
    T_GROUP_CODE = "接続コード", "Connect code";
    T_GROUP_LAN = "LAN", "LAN";
    T_GROUP_SETTINGS = "設定", "Settings";
    /// LANの見出しの下の3項目（対戦のホスト・クライアントと観戦）。
    T_LAN_HOST = "ホスト", "Host";
    T_LAN_CLIENT = "クライアント", "Client";
    T_LAN_WATCH = "観戦", "Watch";
    /// LANのホストのアドレスの入力の画面（「クライアント」「観戦」を決めた後。ルーム名の入力と同じ作り）。題は`T_GROUP_LAN` ＋ 項目名。
    T_LAN_ADDR_LABEL = "ホストのアドレス: ", "Host address: ";
    T_LAN_ADDR_KEYS = "使用可能な文字は「数字」「.」「:」です　Enterで決定　Escでもどる", "Allowed: 0-9 . :   Enter: Confirm   Esc: Back";
    T_LAN_ADDR_EMPTY = "アドレスが空です。", "The address is empty.";
    T_LAN_ADDR_FORM = "アドレスは「192.168.0.2:17723」の形で入力してください。", "Enter the address like \"192.168.0.2:17723\".";
    T_LAN_ADDR_PORT = "ポートは1から65535の数で入力してください。", "The port must be a number from 1 to 65535.";
    T_LAN_ADDR_NOT_LAN = "入力されたアドレスはLANのものではありません。", "That is not a LAN address.";
    T_LAN_ADDR_DROPPED = "アドレスに使用可能な文字は「数字」「.」「:」です。", "Only 0-9, . and : can be used.";
    /// LANのホストの待機。1行目の後ろに自分のLANのアドレスとポートを1行ずつ並べる（全部。4つ以上は↑↓でスクロール）。
    T_LAN_WAITING = "待機しています。相手に次のアドレスを入力してもらってください。", "Waiting. Ask your opponent to enter one of these addresses:";
    /// 待機のアドレスの行のポートの後ろに添えるVPNのツールの名前。
    T_LAN_VPN_RADMIN = "（Radmin）", " (Radmin)";
    T_LAN_VPN_HAMACHI = "（Hamachi）", " (Hamachi)";
    T_LAN_VPN_ZEROTIER = "（ZeroTier）", " (ZeroTier)";
    /// 左上の帯（待機時間の前）。「LANで待機中 0:42」。
    T_LAN_WAITING_BAND = "LANで待機中", "LAN waiting";
    T_LAN_LINKING = "相手と接続しています。", "Connecting to the opponent.";
    /// 相手の名前が分かったとき: 「相手「名前」に接続しています。」。
    T_LAN_PEER_OPEN = "相手「", "Connecting to \"";
    T_LAN_PEER_CLOSE = "」に接続しています。", "\".";
    T_LAN_NO_ADDRESS = "LANのアドレスが見つかりません。", "No LAN address was found.";
    T_LAN_NO_ADDRESS_NEXT = "ケーブルかWi-Fiの接続をチェックしてください。", "Check the cable or the Wi-Fi connection.";
    /// 「ポート 17723 を使えません（ほかのプログラムが使用しています）。」。数は待ち受けのポート。
    T_LAN_PORT_BUSY_OPEN = "ポート", "Port ";
    T_LAN_PORT_BUSY_CLOSE = "を使えません（ほかのプログラムが使用しています）。", " is in use by another program.";
    T_LAN_PORT_BUSY_NEXT = "ほかのHiganRToolがLANで待機していないかチェックしてください。", "Check that no other HiganRTool is waiting on the LAN.";
    T_LAN_NO_HOST = "ホストから返事がありません。", "The host did not answer.";
    T_LAN_NO_HOST_NEXT = "アドレスと、ホストが待機中かをチェックしてください。", "Check the address and that the host is waiting.";
    T_LAN_BUSY = "ホストにはもう相手がいます。", "The host already has an opponent.";
    T_LAN_BUSY_NEXT = "ホストに待機し直してもらってください。", "Ask the host to start waiting again.";
    T_LAN_NO_MATCH = "ホストとクライアントがまだ接続していません。", "The host and the client have not connected yet.";
    T_LAN_NO_MATCH_NEXT = "2人が接続してから、もう一度「観戦」を選んでください。", "Choose \"Watch\" again after they have connected.";
    /// 観戦者（LAN・ルームマッチ）: 対戦する2人のどちらかが観戦を許可していない。どちらかは出さない。
    T_WATCH_REFUSED = "この試合は観戦できません（2人のどちらかが観戦を許可していません）。", "This match cannot be watched (one player does not allow watching).";
    T_WATCH_REFUSED_NEXT = "2人にHiganRTool.iniの[spectate]のenableを1にしてもらってください。", "Ask both players to set [spectate] enable to 1 in HiganRTool.ini.";
    T_LAN_NO_LINK = "相手と接続できませんでした。", "Could not connect to the opponent.";
    T_LAN_NO_LINK_NEXT = "ファイアウォールでth09.exeが許可されているかチェックしてください。", "Check that th09.exe is allowed in the firewall.";
    T_LAN_CANCELLED_NEXT = "もう一度接続するときは「LAN」の項目を選んでください。", "To connect again, choose an item under LAN.";
    /// プレイヤー名が既定のままの間メニューの下に出す案内（設定の項目名は`T_GROUP_SETTINGS`）。
    T_NAME_FIRST = "はじめに「設定」でプレイヤー名を決めてください。", "Set your player name under \"Settings\" first.";
    /// 新しいバージョンの知らせの2行（`update_notice_lines`）。1行目は「新しいバージョンがリリースされています（v1.2.3）」の前後（バージョンが読めなければ`T_UPDATE_NEW_NO_VER`）。
    T_UPDATE_NEW_OPEN = "新しいバージョンがリリースされています（v", "A new version has been released (v";
    T_UPDATE_NEW_CLOSE = "）", ")";
    T_UPDATE_NEW_NO_VER = "新しいバージョンがリリースされています", "A new version has been released";
    T_UPDATE_HOW = "更新する場合は開いている花映塚を閉じ、HiganRTool.exeから起動しなおしてください。", "To update, close the game and restart it from HiganRTool.exe.";
    T_CREATE = "対戦コード作成", "Create play code";
    T_PASTE = "対戦コード入力", "Paste play code";
    T_PASTE_REPLY = "返答コード入力", "Paste reply code";
    /// 設定の2行「同期方式 ◀ rollback ▶」（rollbackが既定・← → でdelay）と「ディレイ ◀ auto ▶」（並びはauto, 0F, 1F, …, 8F）。
    T_FORMAT = "同期方式", "Netcode";
    T_DELAY_ROW = "ディレイ", "Delay";
    /// フレーム数の値の後ろに付ける1文字（ディレイの値と左下の行）。日英で同じ。
    T_FRAMES_MARK = "F", "F";
    /// 「同期方式」の値。マッチ中の行の語（`T_HUD_*`）と同じASCII。
    T_FORMAT_ROLLBACK = "rollback", "rollback";
    T_FORMAT_DELAY = "delay", "delay";
    /// キャラセレクトの左下の行の形式の語: このペアはrollbackへ替えられない（片方がrollbackを使えない）のでCtrl+Tabを押しても効かない。画面から読み取れない事実なのでdelayの語に添えて出す。
    T_FORMAT_DELAY_ONLY = "delay only", "delay only";
    T_DELAY_AUTO = "auto", "auto";
    /// 設定の「言語」の行。値は言語ごとの自分の名前（`T_LANG_JA` / `T_LANG_EN`）で、どちらの言語でも同じ文字。
    T_LANG = "言語", "Language";
    /// 「ラベル　◀ 値 ▶」の行のラベルと矢印の間（日本語は全角の空白、英語は同じ幅の半角2つ）。
    T_ROW_SEP = "　", "  ";
    T_LANG_JA = "日本語", "日本語";
    T_LANG_EN = "English", "English";
    T_CANCEL = "待機をやめる", "Stop waiting";
    T_BACK = "もどる", "Back";
    T_ARROWS = "◀▶", "◀▶";
    /// 接続した後の左上の行（`connected_line`）の文字: 「rollback・delay 1」「delay 方式」。
    T_ROLLBACK = "rollback・delay ", "rollback, delay ";
    T_DELAY = "delay方式・delay ", "delay mode, delay ";
    /// キーの行。パッドだけでも操作できるのでキーボードのキーの名前（Z・X）は出さず「決定」「キャンセル」と書く。
    T_KEYS = "↑↓ メニューの移動　← → 値の変更　決定で確定　キャンセルでもどる", "↑↓ Move   ← → Change value   Confirm: Select   Cancel: Back";
    T_KEYS_CONFIRM = "↑↓ メニューの移動　決定で確定　キャンセルでいいえ", "↑↓ Move   Confirm: Select   Cancel: No";
    T_OPENING = "ネットワークの準備をしています。しばらくお待ちください。", "Preparing the network. Please wait.";
    T_LEAVE_TITLE = "対戦から抜けますか？", "Leave the match?";
    T_YES = "はい", "Yes";
    T_NO = "いいえ", "No";
    T_MADE = "クリップボードにコピーしました。相手に送ってください。", "Copied to the clipboard. Send it to your opponent.";
    T_REPLY_MADE = "返答コードをクリップボードにコピーしました。相手に送ってください。", "Copied the reply code. Send it to your opponent.";
    T_LINKING = "接続しています。接続するまでお待ちください。", "Connecting. Please wait.";
    T_GOT = "貼り付けたコードの文字数 ", "Pasted code: ";
    T_CHARS = " 文字", " chars";
    T_CODE_LEN_OPEN = "（", " (";
    T_CODE_LEN_CLOSE = " 文字）", " chars)";
    T_ELLIPSIS = "…", "...";
    T_WAITED = "待機時間 ", "Waited ";
    T_REMAIN = "　有効期限の残り ", "   expires in ";
    T_SHORT = "コードが短すぎます。相手のコードを全部コピーしてから、もう一度貼り直してください。", "Too short. Copy the whole code and paste it again.";
    T_EMPTY = "クリップボードが空です。", "The clipboard was empty.";
    T_EMPTY_NEXT = "相手から届いたコードをコピーしてから、もう一度貼り直してください。", "Copy the code from your opponent, then paste again.";
    T_SAME = "もう読み込んだコードです。接続するまでお待ちください。", "This code was already read. Please wait.";
    T_BROKEN = "相手のコードが欠けているか、間違っているようです。", "The opponent's code is incomplete or wrong.";
    T_BROKEN_NEXT = "全部をコピーし直して、貼り直してください。", "Copy the whole code again and paste it.";
    T_OWN = "貼られたのは自分の接続コードです。", "You pasted your own connection code.";
    T_OWN_NEXT = "相手から届いたコードをコピーしてから、もう一度貼り直してください。", "Copy the code from your opponent, then paste again.";
    T_BOTH_OFFER = "貼られたのは相手が作った接続コードです。", "You pasted a code your opponent created.";
    T_BOTH_OFFER_NEXT = "「待機をやめる」を選んでから、もう一度貼り直してください。", "Choose \"Stop waiting\", then paste it again.";
    T_BOTH_ANSWER = "貼られたのは相手の返答コードです。", "You pasted your opponent's reply code.";
    T_BOTH_ANSWER_NEXT = "先に「対戦コード作成」を選んで、相手に送ってください。", "Choose \"Create play code\" first and send it to your opponent.";
    T_EXPIRED_OPEN = "相手のコードは期限（", "The opponent's code has expired (";
    T_EXPIRED_CLOSE = "）が切れています。", ").";
    T_EXPIRED_NEXT = "相手に新しいコードを作ってもらってください。", "Ask your opponent for a new code.";
    T_WRONG_SESSION = "これは前回使用した返答コードです。", "This is the reply code from last time.";
    T_WRONG_SESSION_NEXT = "「対戦コード作成」を選び直して、相手に送ってください。", "Choose \"Create play code\" again and send it to your opponent.";
    T_WRONG_KIND = "相手のコードが今回のものと合いません。", "The opponent's code does not match this session.";
    T_WRONG_KIND_NEXT = "相手に今のコードを送り直してもらってください。", "Ask your opponent to send the current code again.";
    T_NO_ROUTE = "今の設定では相手に接続できません。", "Cannot reach the opponent with the current settings.";
    T_NO_ROUTE_NEXT = "HiganRTool.iniのscopeを直して、起動し直してください。", "Fix scope in HiganRTool.ini and restart the game.";
    T_INTERNAL = "接続の準備に失敗しました（詳細はログを確認してください）。", "Failed to prepare the connection (details in the log).";
    /// HiganRTool.iniの読めない行の注（`IniNotice`）。1か所は「HiganRTool.ini の 12 行目（[netplay] の upnp）を読み込めません。」+「読み込めなかった部分は既定値で動かしています。」の2行（1行にすると上限の幅を越えうる）、複数は件数。
    T_INI_LINE_A = "HiganRTool.iniの", "HiganRTool.ini line ";
    T_INI_LINE_B = "行目", " ";
    T_INI_WHERE_A = "（[", "([";
    T_INI_WHERE_B = "]", "]";
    T_INI_KEY_SEP = "の", " ";
    T_INI_WHERE_C = "）", ")";
    T_INI_UNREADABLE = "を読み込めません。", " is invalid.";
    T_INI_PART = "HiganRTool.iniの一部を読み込めません。", "Part of HiganRTool.ini could not be read.";
    T_INI_MANY_A = "HiganRTool.iniの", "Could not read ";
    T_INI_MANY_B = "か所を読み込めません。", " places in HiganRTool.ini.";
    T_INI_DEFAULT = "読み込めなかった部分は既定の設定で動かしています。", "The default is used for that part.";
    T_INI_DEFAULT_MANY = "読み込めなかった部分は既定の設定で動かしています（詳細はログを確認してください）。", "Those lines are ignored; defaults are used (see the log).";
    T_INI_SJIS = "HiganRTool.iniはUTF-8でないので、Shift_JISとして読みました。", "HiganRTool.ini is not UTF-8, so it was read as Shift_JIS.";
    /// 起動し直さないと直らないとき（準備に失敗した）だけの次にすること。接続が終わっただけならこのツールがネットワーク一式を後始末して「接続する前」へ戻すので`T_AGAIN`。
    T_RESTART = "ゲームを閉じて起動し直してください。", "Close the game and start it again.";
    /// 接続が終わった・成立しないまま閉じた・接続できないまま終わった後の次にすること（ゲーム内のメニューの実行だけ。マッチの外へ戻るとネットワーク一式を後始末し、メニューが「接続する前」に戻る）。キーの名前は出さない。
    /// ゲームの項目の名前は、どの言語でもゲームの画面の文字のまま書く。
    T_AGAIN = "もう一度接続するときは「妖怪 対 妖怪」を選んでください。", "To connect again, choose 妖怪 対 妖怪 in Match Mode.";
    /// 前の接続（この起動の中で接続した回）で使ったコードを貼った（`Event::Spent`。次にすることは`T_EXPIRED_NEXT`）。
    T_SPENT = "このコードは前回の接続で使ったものです。", "This code was used for a previous connection.";
    T_UNREADABLE = "クリップボードが読み込めません。", "Could not read the clipboard text.";
    T_UNREADABLE_NEXT = "もう一度コピー＆ペーストしてください。", "Copy it again, then paste.";
    T_CLIP_WRITE = "クリップボードにコピーできませんでした。", "Could not copy to the clipboard.";
    T_CLIP_WRITE_NEXT = "「対戦コード作成」を選び直してください。", "Choose \"Create play code\" again.";
    T_SHAPE_LATE = "同期方式とディレイの設定はこの接続では変わりません。", "Netcode and delay do not change for this connection.";
    T_SHAPE_LATE_NEXT = "設定を変える場合「待機をやめる」を選んでから、もう一度接続してください。", "To change them, choose \"Stop waiting\" and connect again.";
    T_GAVE_UP_OPEN = "待機をやめました（待機時間 ", "Stopped waiting (waited ";
    T_GAVE_UP_CLOSE = "）。", ").";
    T_GAVE_UP_NEXT = "「対戦コード作成」を選び直してください。", "Choose \"Create play code\" again.";
    T_ENDED = "相手と接続できないまま終わりました。", "Ended without connecting.";
    T_FINISHED = "接続が終わりました。", "The connection has ended.";
    /// 対戦の後に接続が終わり、「妖怪 対 妖怪」へ戻す間とその後の左上の1行目（`return_lines`。理由は`return_flow::Why`）。
    T_RETURN_PEER_LEFT = "相手が対戦をやめました。", "The opponent left the match.";
    T_RETURN_LOST = "相手との接続が切れました。", "The connection to the opponent was lost.";
    T_RETURN_SELF_CUT = "切断しました。", "Disconnected.";
    /// 同期ズレ（CHECKの食い違い）でマッチを止めている間の左上の2行（`Conn::Desynced`）。次にすること1つは「ログを GitHub の Issues へ送る」で、戻り方は括弧に添える。
    /// 2行目は左上の幅（ゲームの文字で描く幅は 640 − 2 × 6 = 628画素）に収まるよう「メニューへ」に縮めた。
    T_DESYNC = "同期がずれたため、試合を終了しました。", "Desync detected. This match was stopped.";
    T_DESYNC_NEXT = "zipにしたlogsフォルダを添えて、開発者に伝えてください（Escでメニューへ）。", "Post the logs folder as a zip to GitHub Issues (Esc: menu).";
    /// 選択・止める地点・マッチで相手の入力が届かないまま約2秒たった間の左上の1行（`NetPlay::peer_wait_shown`）。届けば消える。
    T_PEER_WAIT = "相手の応答を待っています（Escを3秒長押しで切断）。", "Waiting for the opponent... (hold Esc for 3 s to disconnect)";
    T_CANCELLED = "待機をやめました。", "Stopped waiting.";
    T_CANCELLED_NEXT = "接続し直すときは「対戦コード作成」か「対戦コード入力」を選んでください。", "Connect again with \"Create play code\" or \"Paste play code\".";
    /// 「相手「名前」のコードを読みました。」。
    T_NAME_OPEN = "相手「", "Read the code from \"";
    T_NAME_CLOSE_CODE = "」のコードを読みました。", "\".";
    T_NAME_CLOSE_REPLY = "」の返答コードを読みました。", "\" (reply).";
    T_CONNECTED_PRE = "接続しました。あなたは", "Connected. You are ";
    /// サイドの後ろに添える（ホスト役の側だけ）。遅れの量はホストが決めるのでどちらが決める側かを画面に出す。
    T_HOST = "（ホスト）", " (host)";
    T_CONNECTED_POST = "です。", ".";
    T_CONNECTED_SHAPE_OPEN = "（", " (";
    T_CONNECTED_SHAPE_CLOSE = "）", ")";
    /// 接続コードで待つ間の左上の行（`corner_is_band`）: 「接続コードで待機中 0:42 残り 29:18」。マッチ中の行と同じGDIの小さい文字の1行。次にすることの2行目は付けない（メニューを開けば項目が並ぶ）。
    T_WAITING = "接続コードで待機中 ", "Waiting with code ";
    T_WAITING_REMAIN = " 残り ", "  left ";
    /// 待ちを始めた項目の右に出す印（「ランダムマッチ  待機中 0:42」）。時計は待った時間。
    T_WAITING_MARK = "  待機中 ", "  waiting ";
    T_NEXT_LINKING = "接続するまでお待ちください。", "Please wait until connected.";
    /// 接続したが、対戦はまだ成立していない（`Conn::Found`。両者が「妖怪 対 妖怪」を選ぶまで）。閉じるまでの残りは画面から読めない数なので出す。
    T_FOUND = "相手が見つかりました（閉じるまで ", "Opponent found (closes in ";
    T_FOUND_READY = "相手が「妖怪 対 妖怪」を選ぶのを待っています（閉じるまで ", "Waiting for the opponent to start (closes in ";
    T_FOUND_CLOSE = "）", ")";
    T_NEXT_FOUND = "「妖怪 対 妖怪」を選んでください。", "Choose 妖怪 対 妖怪 in Match Mode.";
    T_NEXT_FOUND_READY = "やめるときはキャンセルで抜けてください。", "To quit, press Cancel.";
    /// 成立しないまま時間切れで閉じた（`Conn::Unmatched(NoMatch::TimedOut)`）。長さは`match_gate::MATCH_WAIT_MS`から作る（`push_span`）。
    T_UNMATCHED_OPEN = "対戦が始まらないまま", "No match started for ";
    T_UNMATCHED_CLOSE = "たったので、接続を閉じました。", ", so the connection was closed.";
    /// 相手に成立のゲートが無いと見て閉じた（`NoMatch::PeerHasNoGate`）。相手が古いバージョンか、`offer` / `answer`でつないだ。キーの名前・内部の語は出さない。
    /// 画面の幅（全角45文字ぶん）に近いので「メニューからつないでいない」を「メニューを使っていない」に縮めた（幅は`each_unmatched_reason_has_its_own_line_and_fits`が見る）。
    T_NO_GATE = "相手のHiganRToolが古いか、ゲーム内のメニューを使っていないので接続を閉じました。", "Closed: the opponent's HiganRTool is old or not in the game menu.";
    /// 成立の前に、相手がBYE(取消)で閉じた（`NoMatch::PeerLeft`。相手の10分が先に切れた・相手が抜けた）。
    T_PEER_LEFT = "相手が対戦を始めないまま抜けたので、接続を閉じました。", "The opponent closed the connection before starting.";
    /// 相手のHiganRToolのバージョン（プロトコルのバージョン`wire::PROTO_VER`）が違う（`Conn::OtherVersion`・`Event::OtherVersion`）。2つのビルド番号は画面から読めないので出す。
    /// 内部の語は出さない。本ログと試験のまとめも同じ文字（`other_version_text`）。
    T_OTHER_VER_OPEN = "相手とHiganRToolのバージョンが違います（自分 ", "HiganRTool version differs from the opponent (you ";
    T_OTHER_VER_MID = "・相手 ", ", them ";
    T_OTHER_VER_CLOSE = "）。", ").";
    T_OTHER_VER_NEXT = "相手と同じzipのHiganRToolを使ってください。", "Use the same HiganRTool zip as your opponent.";
    /// 相手のHiganRToolのビルド（`update::wire_build()`。配ったzipごとの数）が違う（`Conn::OtherBuild`・`Event::OtherBuild`・`Event::SpectateOtherBuild`）。
    /// プロトコルのバージョンの違いと並べ、2行目・区切り・閉じは同じ文字を使う。2つのビルドは画面から読めないので出す（書き方は`push_build`）。
    T_OTHER_BUILD_OPEN = "相手とバージョンが違います（自分 ", "Version mismatch (you ";
    /// ビルド番号は同じでビルドの識別だけが違う（ファイルを改変したビルド）。日時を並べても同じ値になるので出さない。
    T_OTHER_FILES = "相手とファイルの中身が違います。", "Your files differ from the opponent's.";
    /// 開発用のビルド（ビルド番号0。配布用のツールを通さずに建てた物）の書き方（`push_build`）。
    T_BUILD_DEV = "開発版", "dev";
    /// マッチ中の行の語（`hud_line`）。全部ASCII。項目の区切りは空白2つ。
    /// 行は上の枠の左（タイマーの手前。`ui_layout::HUD_TEXT_MAX_W`）に収める必要がある。
    /// ゲームの文字（9画素送り）では2つ空けの形が収まらない。
    /// そのためこの行だけGDIの文字（半角7画素。`ui_layout::push_text_plain`）で描く。幅は`every_match_line_fits_before_the_timer`が数える。
    T_HUD_DELAY = "Delay", "Delay";
    T_HUD_PING = "  ping ", "  ping ";
    T_HUD_MS = "ms", "ms";
    T_HUD_REWIND = "  rollback ", "  rollback ";
    /// 遅れの推奨値（`Connected::recommend_now`。RTTから決まる、画面から読めない数）を今の遅れの値の横に括弧で添える。「推奨」の文字は出さない。RTTが測れていなければ括弧ごと出さない。
    T_HUD_RECOMMEND_OPEN = " (", " (";
    T_HUD_RECOMMEND_CLOSE = ")", ")";
    /// autoのとき推奨値の代わりに括弧の中へ出す1文字（「Delay 2F (A)」）。autoの間は遅れの値そのものが推奨値なので括弧の推奨値と並べない。
    T_HUD_AUTO_MARK = "A", "A";
    /// キャラセレクトの左下の行の先頭に出す「形式・」の区切り（`hud_line`の`format`。マッチ中の行にはこれは付かない）。
    T_HUD_FORMAT_SEP = "・", ", ";
    /// 試合中の上の枠の左右の名前の帯のサイドの文字（`name_band_line`。左は「1P 名前」、右は「名前 2P」）。
    T_HUD_SEAT_1 = "1P", "1P";
    T_HUD_SEAT_2 = "2P", "2P";
    /// 観戦者のマッチ中の通信の状態の行の語（`watch_hud_line`: 「ping 14ms Delay 1F Rollback 2 Watch delay 3」）。
    /// 前半の「ping・Delay・Rollback」は対戦する2人の間の値（ホストが1秒ごとに観戦の流れの`Stats`の記録で送る。定義は`hud_line`と同じ。pingは観戦者からホストへの往復ではない）。
    /// 後半の「Watch delay」は観戦者自身の遅れ（手元に届いてまだ使っていないマッチのフレームの数。画面から読めない数）。
    /// 区切りは空白1つ。ふつうの文字では収まらないので、観戦者の行だけ小さい文字で描く（`overlay::SMALL_CELL_H`）。
    /// 全部ASCII。「>>」は遅れて入った観戦者が溜まりを追いつく間（画面が速く進む）。
    T_HUD_WATCH_PING = "ping ", "ping ";
    T_HUD_WATCH_DELAY = " Delay ", " Delay ";
    T_HUD_WATCH_ROLLBACK = " Rollback ", " Rollback ";
    T_HUD_WATCH = " Watch delay ", " Watch delay ";
    T_HUD_WATCH_FF = " >>", " >>";
    /// ルームサーバーの項目。iniの`room_server`があるときだけ出す（`RoomItem`）。選ぶとルーム名の入力になる。
    T_ROOM = "ルームマッチ", "Room match";
    /// 「ルーム名　<今のルーム名>」（対戦の中）。決めてあれば「ルームマッチ」はその名で入力なしに始まる（空なら入力の画面から）。
    T_ROOM_NAME = "ルーム名", "Room name";
    T_ROOM_UNSET = "未設定", "(not set)";
    /// ルーム名の入力の画面（`Menu::render`。打った文字の後ろに`T_ROOM_CURSOR`）。この画面だけキーの名前（Enter・Esc）を出す:
    /// ルーム名はキーボードで打つので文字を打つキーと決めるキーの名前を書かないと何を押すのか読み取れない。
    T_ROOM_INPUT_LABEL = "ルーム名: ", "Room name: ";
    /// 打つ文字の位置の印。
    T_ROOM_CURSOR = "|", "|";
    T_ROOM_INPUT_KEYS = "英数字と記号が使えます（「`」「;」「/」は使えません）　Enterで決定　Escでもどる", "Letters, digits, symbols except ` ; /   Enter: Confirm   Esc: Back";
    /// 空のままEnter（`RoomNameWhy::Empty`。文字の決まりの外はほかの`T_ROOM_NAME_*`）。
    T_ROOM_INPUT_EMPTY = "ルーム名が空です。", "The room name is empty.";
    /// ウィンドウから文字を受ける仕組み（`text_input_win`）が設定できなかった（ゲームのウィンドウが見つからない・差し替えを断られた）。ルームの入力は何も打てないので次の1手（接続コード）を添える。
    T_ROOM_INPUT_NO_KEYS = "キーボードの文字が受け取れません（詳細はログを確認してください）。", "Cannot receive keyboard input (details in the log).";
    T_ROOM_INPUT_NO_KEYS_NEXT = "Escでもどり、「接続コード」から接続してください。", "Press Esc and use \"Connect code\".";
    /// 使えない文字（半角カナ・日本語・`` ` `` `;` `/` など）を打って捨てたとき（`Edit::Rejected`）。文字の表に無い文字は `?` で描かれるので何が起きたかをここで言う。
    T_ROOM_INPUT_DROPPED = "ルーム名に「`」「;」「/」は使えません。", "` ; / cannot be used in room names.";
    /// プレイヤー名の項目と入力の画面（`Item::Name`）。項目の行は「名前　<今の名前>」（全角の空白で区切る）。入力の画面の題は項目と同じ文字。
    /// 打てる文字はルーム名と同じ（`player_name::accepts_char`）。この画面もキーの名前を出す（ルーム名の入力と同じ理由）。
    T_NAME = "プレイヤー名", "Player name";
    /// 「サイド」の行（サイドの希望。`seat_pick.rs`）。1P・2Pは`T_HUD_SEAT_1` / `T_HUD_SEAT_2`を使う。
    T_SEAT = "サイド", "Side";
    /// 「サイド」の値の「おまかせ」。片方だけなら相手の希望に合わせる。両方のときだけ乱数。「ランダム」と書くと片方のときに読み違える。
    T_SEAT_ANY = "おまかせ", "Any";
    T_NAME_INPUT_LABEL = "プレイヤー名: ", "Player name: ";
    T_NAME_INPUT_KEYS = "英数字と記号が使えます（「`」「;」「/」は使えません）　Enterで決定　Escでもどる", "Letters, digits, symbols except ` ; /   Enter: Confirm   Esc: Back";
    T_NAME_INPUT_EMPTY = "プレイヤー名が空です。", "The player name is empty.";
    T_NAME_INPUT_DROPPED = "プレイヤー名に「`」「;」「/」は使えません。", "` ; / cannot be used in player names.";
    /// ウィンドウから文字を受けられないとき（`T_ROOM_INPUT_NO_KEYS`の次の1手）。名前は変えなくても使える。
    T_NAME_INPUT_NO_KEYS_NEXT = "Escでもどってください。", "Press Esc to go back.";
    T_ROOM_JOINING = "ルームのサーバーに接続しています。", "Connecting to the room server.";
    /// 「ルーム 名前 で待機中 12:34」。時計は待った時間（期限が切れると自動で入り直して待ち続けるので残りでなく待った時間を出す）。
    /// 左上ではマッチ中の行と同じGDIの小さい文字の1行なので鉤括弧（全角で2枠）は使わず空白で区切る。
    T_ROOM_OPEN = "ルーム ", "Room ";
    T_ROOM_WAITING_CLOSE = " で待機中", "  waiting";
    T_NEXT_ROOM_WAITING = "相手に同じルーム名で「ルームマッチ」を選んでもらってください。", "Ask your opponent to choose \"Room match\" with the same room name.";
    /// 「相手「名前」がルームに来ました。」。
    T_ROOM_PEER_OPEN = "相手「", "Opponent \"";
    T_ROOM_PEER_CLOSE = "」がルームに来ました。", "\" joined the room.";
    T_ROOM_LINKING = "ルームで会えた相手と接続しています。", "Connecting to the opponent in the room.";
    /// サーバーが応答しない（`room::FailureKind::Unresponsive`）。
    T_ROOM_UNRESPONSIVE = "サーバーが応答しません。", "The server is not responding.";
    T_ROOM_UNRESPONSIVE_NEXT = "「対戦コード作成」か「対戦コード入力」で接続してください。", "Connect with \"Create play code\" or \"Paste play code\".";
    /// 429（`FailureKind::WaitThenRetry`）。待つ秒はサーバーの`retry_after`（画面から読めない数）から作る。
    T_ROOM_BUSY = "サーバーが混み合っています。", "The server is busy.";
    /// 秒の数（`retry_after`）の前と後ろ。分に直さない（文字の表に入る文字を固定するため）。
    T_ROOM_BUSY_NEXT_OPEN = "", "Wait about ";
    T_ROOM_BUSY_NEXT = "秒ほど待ってから、「ルームマッチ」を選び直してください。", " seconds, then choose \"Room match\" again.";
    /// 409（`room_in_use`。同じルーム名で2人が待っているか試合中）。
    T_ROOM_IN_USE = "このルーム名は使用されています。", "This room name is in use.";
    /// 400（`FailureKind::ChangeRoomName`。文字の決まりは通ったが、サーバーが揃えた後の長さなどで断った）。
    T_ROOM_REFUSED = "サーバーがこのルーム名を受け付けませんでした。", "The server did not accept this room name.";
    T_ROOM_RENAME = "別のルーム名で「ルームマッチ」を選び直してください。", "Choose \"Room match\" again with another room name.";
    /// 4408（`FailureKind::Expired`。ルームの期限10分か、相手のコードを返す期限60秒。どちらかは分からないので長さは書かない）。
    T_ROOM_EXPIRED = "ルームの期限が切れました。", "The room has expired.";
    T_ROOM_PEER_LEFT = "ルームの相手が途中で抜けました。", "The opponent left the room.";
    /// ルームで受けた相手のコードが読めなかった（バージョン違い・範囲の外・作りの誤りは`Event::OtherVersion`ほかの既存の文）。
    T_ROOM_BAD_CODE = "ルームの相手から届いたコードを読めませんでした。", "Could not read the code from the opponent in the room.";
    T_ROOM_AGAIN = "「ルームマッチ」を選び直してください。", "Choose \"Room match\" again.";
    /// ランダムマッチ（メニューの一番上。ルーム名を決めずに来た人どうしで対戦する）。ルーム名は割り当てられるが、画面にもログにも出さない。
    /// 待機の間はルームの待機と同じ状態・同じ左上の行の形（「ランダムマッチで待機中 12:34」）。時計は待ち始めてからの時間で、期限が切れて自動で入り直しても変えない。
    T_RANDOM = "ランダムマッチ", "Random match";
    T_RANDOM_WAITING = "ランダムマッチで待機中", "Random match  waiting";
    T_NEXT_RANDOM_WAITING = "相手が来るまでお待ちください。", "Please wait for an opponent.";
    /// 「相手が見つかりました「名前」」。
    T_RANDOM_PEER_OPEN = "相手が見つかりました「", "Opponent found: \"";
    T_RANDOM_PEER_CLOSE = "」", "\"";
    T_RANDOM_LINKING = "見つかった相手と接続しています。", "Connecting to the opponent.";
    T_RANDOM_BUSY_NEXT = "秒ほど待ってから、「ランダムマッチ」を選び直してください。", " seconds, then choose \"Random match\" again.";
    T_RANDOM_AGAIN = "「ランダムマッチ」を選び直してください。", "Choose \"Random match\" again.";
    /// こちらの文字の決まり（`room::RoomName::parse`）で断ったルーム名。名そのものは出さない（断った文字は表に無いことがある）。入力の画面は使える文字だけを受けるので文字の断りはふつうは来ない（`w.` `q.` `r.`の断りは来る）。
    T_ROOM_NAME_LONG_OPEN = "ルーム名が長すぎます（", "The room name is too long (max ";
    T_ROOM_NAME_LONG_CLOSE = "文字まで）。", " chars).";
    T_ROOM_NAME_CHAR = "ルーム名に使えない文字（改行や / など）があります。", "The room name has a character not allowed (newline, / etc.).";
    T_ROOM_NAME_DOT = "ルーム名を「.」や「..」にはできません。", "The room name cannot be \".\" or \"..\".";
    /// 使える文字（`RoomName::accepts_char`）の外（`` ` `` `;` と日本語・全角）。文字の表に無い漢字は「?」で描かれ、相手と同じ名かを画面で見分けられないため。
    T_ROOM_NAME_ASCII = "ルーム名に「`」「;」「/」は使えません。", "` ; / cannot be used in room names.";
    /// 前後の空白を除いた名が`w.` `q.` `r.`で始まる（観戦用のルームとランダムマッチ・ルーム名ごとの一覧の割り当ての名と重なる）。
    T_ROOM_NAME_RESERVED = "「w.」「q.」「r.」で始まるルーム名は使えません。", "Room names starting with \"w.\", \"q.\" or \"r.\" cannot be used.";
    T_ROOM_FIX = "ルーム名を直して、「ルームマッチ」を選び直してください。", "Fix the room name and choose \"Room match\" again.";
    /// 観戦者の入口。観戦の「ルームマッチ」は対戦の「ルームマッチ」と同じルーム名の入力へ入る（題だけがこの文字）。待ちの間の項目は「観戦をやめる」だけ。
    /// 接続する途中は`T_ROOM_JOINING`、失敗の1行目のうち応答しない・400は`T_ROOM_UNRESPONSIVE`・`T_ROOM_REFUSED`、バージョン違いは`other_version_line`を使い、次にすることだけ「観戦」に替える。
    T_SPECTATE = "観戦", "Watch";
    T_SPECTATE_CANCEL = "観戦をやめる", "Stop watching";
    /// 観戦の「ランダムマッチ」（進行中のランダムマッチの一覧から選ぶ画面）。題は「観戦 ─ ランダムマッチ」。1行は「1P 名 vs 2P 名　観戦者の数/上限」の形。
    /// 8行を越える分は上下の「ほか N 件」で知らせる。満員の行は灰色で選べない。
    T_WATCH_DASH = " ─ ", " ─ ";
    T_WATCH_VS = " vs ", " vs ";
    T_WATCH_EMPTY = "いま観戦できるランダムマッチはありません。", "There are no random matches to watch";
    T_WATCH_LOADING = "一覧を取得しています。", "Loading the list...";
    T_WATCH_FAILED = "一覧を取得できませんでした。もどってやり直してください。", "Could not get the list. Go back and try again.";
    T_WATCH_MORE_UP = "▲ ほか ", "▲ ";
    T_WATCH_MORE_DOWN = "▼ ほか ", "▼ ";
    T_WATCH_MORE_CLOSE = " 件", " more";
    T_KEYS_WATCH = "↑↓ メニューの移動　決定で観戦　キャンセルでもどる", "↑↓ Move   Confirm: Watch   Cancel: Back";
    /// ルーム名ごとの一覧の画面。題は対戦「ルームマッチ ─ 名」・観戦「観戦 ─ ルームマッチ ─ 名」。待機中の行は名前の右（観戦者数の列）に`T_LOBBY_WAITING`を右寄せで出す。
    /// 試合中の行は観戦の「ランダムマッチ」の一覧と同じ形（観戦を許可していないペアは観戦者数の代わりに`T_LOBBY_NO_WATCH`で灰色）。キーの行はカーソルの行で替わる（試合中の行は`T_KEYS_WATCH`・「もどる」は`T_KEYS_LOBBY_BACK`）。
    T_LOBBY_WAITING = "待機中", "Waiting";
    T_LOBBY_NO_WATCH = "観戦不可", "No watching";
    T_LOBBY_CREATE = "対戦を募集する", "Host a match";
    /// 観戦で試合中のペアが無い。「ルーム「名」で試合中の組はありません。」
    T_LOBBY_NONE_OPEN = "ルーム「", "No matches are being played in room \"";
    T_LOBBY_NONE_CLOSE = "」で試合中の組はありません。", "\".";
    /// 入室に失敗して一覧へ戻したとき（`Menu::return_to_lobby`）の警告。
    T_LOBBY_GONE = "選んだ相手はもう待機していません。", "That player is no longer waiting.";
    /// 一覧の件数の上限（サーバーの`list_full`）。次にすることは`T_ROOM_RENAME`。
    T_LOBBY_FULL = "このルーム名ではこれ以上作成できません。", "No more can be created with this room name.";
    T_KEYS_LOBBY_JOIN = "↑↓ メニューの移動　決定で対戦　キャンセルでもどる", "↑↓ Move   Confirm: Play   Cancel: Back";
    T_KEYS_LOBBY_CREATE = "↑↓ メニューの移動　決定で作成　キャンセルでもどる", "↑↓ Move   Confirm: Create   Cancel: Back";
    T_KEYS_LOBBY_BACK = "↑↓ メニューの移動　決定で確定　キャンセルでもどる", "↑↓ Move   Confirm: Select   Cancel: Back";
    /// 「観戦 名前 で待機中 12:34」（`T_SPECTATE_OPEN` ＋ 名前 ＋ `T_ROOM_WAITING_CLOSE` ＋ 時計）。配信する側がルームに来るまでの入り直しの間（`JoinerStatus::waiting_for_caster`）。時計は待った時間。
    T_SPECTATE_OPEN = "観戦 ", "Watch ";
    /// 「相手「名前」に接続しています。」。観戦用のコードを受け、対戦する側へ接続しに行く間。
    T_SPECTATE_PEER_OPEN = "相手「", "Connecting to player \"";
    T_SPECTATE_PEER_CLOSE = "」に接続しています。", "\".";
    T_SPECTATE_UNRESPONSIVE_NEXT = "時間をおいて観戦の「ルームマッチ」を選び直してください。", "Wait a while, then choose \"Room match\" under Watch again.";
    T_SPECTATE_RENAME = "別のルーム名で観戦の「ルームマッチ」を選び直してください。", "Choose \"Room match\" under Watch again with another room name.";
    T_SPECTATE_BAD_CODE = "相手から届いたコードを読めませんでした。", "Could not read the code from the player.";
    T_SPECTATE_AGAIN = "観戦の「ルームマッチ」を選び直してください。", "Choose \"Room match\" under Watch again.";
    /// 「30分経ちましたが相手がルームに来ませんでした。」（「30分」は`spectate_room::JOINER_GIVE_UP_MS`から作る）。
    T_SPECTATE_GAVE_UP_OPEN = "", "No player came to the room in ";
    T_SPECTATE_GAVE_UP_TAIL = "経ちましたが相手がルームに来ませんでした。", ".";
    T_SPECTATE_GAVE_UP_NEXT = "ルーム名をチェックして、観戦の「ルームマッチ」を選び直してください。", "Check the room name and choose \"Room match\" under Watch again.";
    /// 観戦者が対戦する側へ返答を送れなかった・接続しに行って届かない。原因は画面から読めないので次にすることはログをGitHubのIssuesへ送ること。
    T_SPECTATE_NO_LINK = "相手と接続できませんでした。", "Could not connect to the player.";
    T_SPECTATE_NO_LINK_NEXT = "zipにしたlogsフォルダを添えて、開発者に伝えてください。", "Please post the logs folder as a zip to GitHub Issues.";
    /// 再戦が続いている間に入り、対戦のホストが最後のキャラ選択まで遡れなかったとき（`WatchPlay::awaiting_select`）。
    T_SPECTATE_NEXT_SELECT = "次のキャラ選択から試合が映ります。", "Spectating will start from the next character select.";
    /// 観戦者がマッチの中でゲームのポーズを開けない間（ホストのポーズの再現中・マッチ終了時のメニュー）にEscで止めた（描画だけのフレーム）。
    T_SPECTATE_PAUSED = "一時停止中（Escで再開・3秒長押しで観戦を終了）", "Paused (Esc to resume, hold 3s to stop watching)";
    /// 観戦者がマッチの外でEscを押している間と、離してから3秒（3秒押し続けると観戦をやめる）。
    T_SPECTATE_ESC_HOLD = "Escを3秒長押しすると観戦を終了します。", "Hold Esc for 3 seconds to stop watching.";
    T_SPECTATE_ENDED = "観戦を終えました。", "Finished watching.";
    T_SPECTATE_CANCELLED = "観戦をやめました。", "Stopped watching.";
    /// 観戦者の手元に溜めた記録（ゲームが止まっている間も受け続ける分）が上限に達して観戦をやめた。
    T_SPECTATE_BUFFER_FULL = "手元に溜めた試合の記録が上限（約1時間分）に達したため、観戦を終了しました。", "Stopped watching: your match buffer is full (about 1 hour).";
    /// 接続した後ホストの観戦者が満員になって断られ、観戦を終えた。
    T_SPECTATE_FULL_ENDED = "観戦者が満員になったため、観戦を終了しました。", "The spectator slots became full, so watching ended.";
    /// 接続する前にホストの観戦者が満員で入れないまま待ちの上限が来た（ルームの経路・観戦コードの経路とも）。
    T_SPECTATE_FULL = "観戦者が満員のため、観戦できませんでした。", "The spectator slots are full, so you could not watch.";
    T_SPECTATE_CODE_FULL_NEXT = "時間をおいて「観戦コード入力」を選び直してください。", "Wait a while, then choose \"Paste watch code\" again.";
    /// 観戦コード（ルームを使わない観戦。種別3のコードをクリップボードで渡す）の項目の名前と、対戦のホストの側の文。
    T_SPECTATE_CODE_PASTE = "観戦コード入力", "Paste watch code";
    /// ホストへの案内（接続した直後の左上）。コピーはメニューの項目でなくCtrl+Cで頼む。
    T_SPECTATE_CODE_HINT = "Ctrl+Cで観戦コードをコピーできます。", "Press Ctrl+C to copy the watch code.";
    /// 自分は観戦を許可し、相手が許可していない対戦者へ`T_SPECTATE_CODE_HINT`の代わりに出す案内とCtrl+Cの結果。
    T_SPECTATE_PEER_OFF = "相手が観戦を許可していないので、この試合は観戦できません。", "Your opponent does not allow watching this match.";
    T_SPECTATE_CODE_PEER_OFF = "相手が観戦を許可していないので、観戦コードは作成できません。", "Your opponent does not allow watching, so no watch code was made.";
    T_SPECTATE_CODE_COPIED = "観戦コードをコピーしました。", "Copied the watch code.";
    T_SPECTATE_CODE_HOST_ONLY = "観戦コードはホストの画面でコピーできます。", "Only the host can copy the watch code.";
    /// 観戦コードをクリップボードへ書けなかった（1行目は`T_CLIP_WRITE`）。
    T_SPECTATE_CODE_CLIP_WRITE_NEXT = "もう一度Ctrl+Cを押してください。", "Press Ctrl+C again.";
    /// 同じ失敗を左上の1行に収めた形（接続している間の知らせ。`copy_notice`）。
    T_SPECTATE_CODE_COPY_FAILED = "コピーできませんでした。もう一度Ctrl+Cを押してください。", "Could not copy. Press Ctrl+C again.";
    /// 観戦コードで接続しに行って届かない。理由は画面から読めないので届かない形（LANの外・ポートが閉じている）をチェックさせる。
    T_SPECTATE_CODE_NO_LINK = "ホストに接続できませんでした。", "Could not connect to the host.";
    T_SPECTATE_CODE_NO_LINK_NEXT = "同じLANにいるか、ホストのポートが開いているかをチェックしてください。", "Check you are on the same LAN or the host's port is open.";
    T_SPECTATE_CODE_EMPTY_NEXT = "ホストの観戦コードをコピーしてから、「観戦コード入力」を選んでください。", "Copy the host's watch code, then choose \"Paste watch code\".";
    T_SPECTATE_CODE_BROKEN = "観戦コードが欠けているか、間違っているようです。", "The watch code is incomplete or wrong.";
    T_SPECTATE_CODE_BROKEN_NEXT = "全部をコピーし直して、「観戦コード入力」を選び直してください。", "Copy the whole code again and choose \"Paste watch code\".";
    T_SPECTATE_CODE_WRONG_KIND = "貼られたのは対戦用の接続コードです。", "This is a code for playing, not for watching.";
    T_SPECTATE_CODE_WRONG_KIND_NEXT = "ホストにCtrl+Cで観戦コードをコピーしてもらってください。", "Ask the host to copy the watch code with Ctrl+C.";
    /// 「観戦コードの期限（30 分）が切れています。」（閉じは`T_EXPIRED_CLOSE`）。
    T_SPECTATE_CODE_EXPIRED_OPEN = "観戦コードの期限（", "The watch code has expired (";
    T_SPECTATE_CODE_EXPIRED_NEXT = "ホストに新しい観戦コードをコピーしてもらってください。", "Ask the host to copy a new watch code.";
    /// 時間の長さの単位（`push_span`）。
    T_SPAN_MIN = "分", " min";
    T_SPAN_SEC = "秒", " s";
    /// 接続の手順が時間切れで作り直された後、相手から届いているのに接続できないときの左上の3行（`stall_pair`）。
    /// 1行目は理由＋「待機時間 0:42」（接続コードの経路は「・残り 29:18」も。ルームの経路はルームの期限が自動で入り直すので残りが無い）。
    /// 2行目は次にすること1つ。3行目はREADMEの項。
    T_STALL_NO_HANDSHAKE = "相手からパケットは届いていますが、接続できません（", "Receiving from opponent, cannot connect (";
    T_STALL_REMAIN = "・残り ", ", left ";
    T_STALL_CLOSE = "）", ")";
    T_STALL_NEXT_CODE = "2人とも待機をやめ、片方が新しいコードを作って、すぐ送ってください。", "Both stop waiting; one creates a new code and sends it at once.";
    T_STALL_NEXT_ROOM = "待機をやめ、「接続コード」の「対戦コード作成」に切り替えてください。", "Stop waiting and switch to \"Create play code\" under \"Connect code\".";
    T_STALL_REF = "（README「接続できないとき」5）", "(README \"When you cannot connect\" 5)";
    /// 接続できなかったときの複数行の文（`fail_block`。ネットワーク種別は`nat::FailKind`）。文字は日本語の文面を変えない。最後の行の番号はREADMEの「接続できないとき」の項。
    T_FAIL_HEAD = "接続失敗：", "Connection failed:";
    T_FAIL_HEAD_NO = "接続不可：", "Cannot connect:";
    T_FAIL1_A = "不明な原因で相手からのUDPパケットが届きません。", "UDP packets from the opponent do not arrive (unknown cause).";
    T_FAIL1_B = "iniをdetail=1にして再度試し、zipにしたlogsフォルダを添えて開発者に伝えてください。", "Set detail=1 in the ini, retry and post zipped logs to GitHub Issues.";
    T_FAIL1_REF = "（README「接続できないとき」1）", "(README \"When you cannot connect\" 1)";
    T_FAIL2_A = "相手がシンメトリックNATであり、こちらはUPnPが使用不可です。", "The opponent is on a symmetric NAT and UPnP is unavailable here.";
    T_FAIL2_B = "ルーターのUPnPをオンにするか、ポート開放してください。", "Turn on UPnP on your router, or open a port.";
    T_FAIL2_REF = "（README「接続できないとき」2）", "(README \"When you cannot connect\" 2)";
    T_FAIL3_A = "こちらがシンメトリックNATです。", "Your network is a symmetric NAT.";
    T_FAIL3_B = "相手側のポート開放が必要です。", "The opponent needs to open a port.";
    T_FAIL3_C = "相手もシンメトリックNATなら通信できません。", "If the opponent is also on a symmetric NAT, you cannot connect.";
    T_FAIL3_REF = "（README「接続できないとき」3）", "(README \"When you cannot connect\" 3)";
    T_FAIL4_A = "こちらも相手もシンメトリックNATのため、直接接続できません。", "Both sides are symmetric NATs, so a direct connection is impossible.";
    T_FAIL4_REF = "（README「接続できないとき」4）", "(README \"When you cannot connect\" 4)";
    /// 人間 対 人間でキーボード2台を分けるときの左上の案内（`split_ask_lines`）。
    T_SPLIT_1P_Z = "1PのキーボードでZを押してください。（1/7）", "Press Z on the 1P keyboard. (1/7)";
    T_SPLIT_1P_X = "1PのキーボードでXを押してください。（2/7）", "Press X on the 1P keyboard. (2/7)";
    T_SPLIT_1P_SHIFT = "1PのキーボードでShiftを押してください。（3/7）", "Press Shift on the 1P keyboard. (3/7)";
    T_SPLIT_1P_UP = "1Pのキーボードで↑を押してください。（4/7）", "Press ↑ on the 1P keyboard. (4/7)";
    T_SPLIT_1P_DOWN = "1Pのキーボードで↓を押してください。（5/7）", "Press ↓ on the 1P keyboard. (5/7)";
    T_SPLIT_1P_LEFT = "1Pのキーボードで←を押してください。（6/7）", "Press ← on the 1P keyboard. (6/7)";
    T_SPLIT_1P_RIGHT = "1Pのキーボードで→を押してください。（7/7）", "Press → on the 1P keyboard. (7/7)";
    T_SPLIT_2P_Z = "2PのキーボードでZを押してください。（1/7）", "Press Z on the 2P keyboard. (1/7)";
    T_SPLIT_2P_X = "2PのキーボードでXを押してください。（2/7）", "Press X on the 2P keyboard. (2/7)";
    T_SPLIT_2P_SHIFT = "2PのキーボードでShiftを押してください。（3/7）", "Press Shift on the 2P keyboard. (3/7)";
    T_SPLIT_2P_UP = "2Pのキーボードで↑を押してください。（4/7）", "Press ↑ on the 2P keyboard. (4/7)";
    T_SPLIT_2P_DOWN = "2Pのキーボードで↓を押してください。（5/7）", "Press ↓ on the 2P keyboard. (5/7)";
    T_SPLIT_2P_LEFT = "2Pのキーボードで←を押してください。（6/7）", "Press ← on the 2P keyboard. (6/7)";
    T_SPLIT_2P_RIGHT = "2Pのキーボードで→を押してください。（7/7）", "Press → on the 2P keyboard. (7/7)";
    T_SPLIT_SKIP = "パッドのボタンかEscでキーボードを分けずに遊ぶ", "Pad button or Esc to play without splitting the keyboards";
    T_SPLIT_RELEASE = "キーを離してください。", "Release the keys.";
}

/// 1P・2Pに押してもらうキーの案内。順は`split_kb::ASK_KEYS`。
const SPLIT_ASK_1P: [Tx; 7] = [
    T_SPLIT_1P_Z,
    T_SPLIT_1P_X,
    T_SPLIT_1P_SHIFT,
    T_SPLIT_1P_UP,
    T_SPLIT_1P_DOWN,
    T_SPLIT_1P_LEFT,
    T_SPLIT_1P_RIGHT,
];
const SPLIT_ASK_2P: [Tx; 7] = [
    T_SPLIT_2P_Z,
    T_SPLIT_2P_X,
    T_SPLIT_2P_SHIFT,
    T_SPLIT_2P_UP,
    T_SPLIT_2P_DOWN,
    T_SPLIT_2P_LEFT,
    T_SPLIT_2P_RIGHT,
];

/// キーボード2台を分ける間の左上の行とその行数。1行目は1P・2Pに押してもらうキーを聞く文（何番目か付き）か離す案内、2行目（聞く間だけ）は分けずに遊ぶ操作。
pub fn split_ask_lines(
    prompt: crate::split_kb::Prompt,
    lang: Lang,
) -> (usize, [(&'static str, RowStyle); 2]) {
    let ask = match prompt {
        crate::split_kb::Prompt::P1(i) => SPLIT_ASK_1P.get(usize::from(i)),
        crate::split_kb::Prompt::P2(i) => SPLIT_ASK_2P.get(usize::from(i)),
        crate::split_kb::Prompt::Release => {
            let line = (T_SPLIT_RELEASE.get(lang), RowStyle::Normal);
            return (1, [line, line]);
        }
    };
    let ask = ask.map_or("", |t| t.get(lang));
    (
        2,
        [
            (ask, RowStyle::Normal),
            (T_SPLIT_SKIP.get(lang), RowStyle::Hint),
        ],
    )
}

/// `LineBuf`の大きさ（バイト）。全角1文字3バイトで53文字、半角だけなら160文字。1行は画面の幅（640画素 = 全角45文字）に収まる。
pub const LINE_BYTES: usize = 160;

/// 固定の長さの1行（UTF-8）。確保しない・パニックしない: 入りきらない分は文字の境界で切り捨てる。
#[derive(Clone, Copy)]
pub struct LineBuf {
    buf: [u8; LINE_BYTES],
    len: usize,
}

impl Default for LineBuf {
    fn default() -> Self {
        LineBuf::new()
    }
}

impl core::fmt::Debug for LineBuf {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:?}", self.as_str())
    }
}

impl PartialEq for LineBuf {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for LineBuf {}

impl LineBuf {
    pub const fn new() -> LineBuf {
        LineBuf {
            buf: [0; LINE_BYTES],
            len: 0,
        }
    }

    pub fn clear(&mut self) -> &mut Self {
        self.len = 0;
        self
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_str(&self) -> &str {
        // 書くのは`push_char`だけ。文字の境界で追加するので常に正しいUTF-8。
        core::str::from_utf8(self.buf.get(..self.len).unwrap_or(&[])).unwrap_or("")
    }

    pub fn push_char(&mut self, c: char) -> &mut Self {
        let n = c.len_utf8();
        if let Some(dst) = self.buf.get_mut(self.len..self.len + n) {
            c.encode_utf8(dst);
            self.len += n;
        }
        self
    }

    pub fn push_str(&mut self, s: &str) -> &mut Self {
        for c in s.chars() {
            let n = c.len_utf8();
            if self.len + n > LINE_BYTES {
                break;
            }
            self.push_char(c);
        }
        self
    }

    pub fn push_u32(&mut self, mut v: u32) -> &mut Self {
        let mut digits = [0u8; 10];
        let mut n = 0;
        loop {
            if let Some(d) = digits.get_mut(n) {
                *d = b'0' + (v % 10) as u8;
            }
            n += 1;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        while n > 0 {
            n -= 1;
            self.push_char(digits.get(n).copied().map_or('0', char::from));
        }
        self
    }

    pub fn push_clock(&mut self, secs: u64) -> &mut Self {
        let m = u32::try_from(secs / 60).unwrap_or(u32::MAX);
        let s = (secs % 60) as u32;
        self.push_u32(m).push_char(':');
        if s < 10 {
            self.push_char('0');
        }
        self.push_u32(s)
    }

    /// ASCIIのバイト列（接続コードの先頭と末尾）。ASCIIでないバイトは`?`。
    pub fn push_ascii(&mut self, bytes: &[u8]) -> &mut Self {
        for &b in bytes {
            self.push_char(if (0x20..0x7F).contains(&b) {
                char::from(b)
            } else {
                '?'
            });
        }
        self
    }
}

pub const NAME_UNITS: usize = 12;

/// 相手の名前（接続コードの`name`。UTF-8の0〜32 B）を画面に出せる形にする: 文字の表に無い文字（`in_table`が偽）・基本面の外の文字・制御文字は`?`にする。
/// `NAME_UNITS`文字までをUTF-16の単位で返す（0は「ここで終わり」）。書き手（監視のスレッド）が呼ぶ。
pub fn sanitize_name(raw: &[u8], in_table: impl Fn(char) -> bool) -> [u16; NAME_UNITS] {
    let mut out = [0u16; NAME_UNITS];
    let text = String::from_utf8_lossy(raw);
    for (slot, c) in out.iter_mut().zip(text.chars()) {
        let ok = c.len_utf16() == 1 && !c.is_control() && in_table(c);
        let shown = if ok { c } else { '?' };
        *slot = shown as u32 as u16;
    }
    out
}

fn push_name(line: &mut LineBuf, name: &[u16; NAME_UNITS]) {
    push_units(line, name);
}

/// 自分のコードの状態（続く状態。`Note::state`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CodeState {
    #[default]
    Idle,
    /// 始める側: 自分のコードを作って相手の返すコードを待っている。
    Offered,
    /// 返す側: 相手のコードを読んで返すコードをクリップボードへコピーした（利用者が相手へ送る）。接続するのを待っている。
    Replied,
    /// 始める側: 相手の返すコードを読んで接続している。
    Linking,
    RoomJoining,
    /// ルームに入って相手を待っている（期限は`Note::until`）。
    RoomWaiting,
    /// ルームで相手のコードを受け取り、セッションを設定した（接続するのを待っている）。始める側も返す側もこれ。
    RoomLinking,
    SpectateJoining,
    /// 観戦用のルームで配信する側（対戦する側）が来るのを待っている（期限は30分）。
    SpectateWaiting,
    SpectateLinking,
    /// 観戦者のセッションを設定したまま待ちは終わっている（取りやめた・失敗した・観戦を終えた後で、セッションを対戦のセッションへ戻さない実行）。項目は「観戦」と「戻る」だけ。
    /// セッションを元へ戻せた実行は`Idle`にする。どちらにするかは観戦者のセッションを設定する側が決める。
    SpectateIdle,
    /// LANのホスト: 参加者を待っている（`Note::lan_*`に自分のLANのアドレスとポート）。
    LanWaiting,
    /// LAN: 参加の申し込みから接続の成立まで（ホストの参加者を受けた後・クライアントの申し込み・観戦の申し込み）。
    LanLinking,
}

impl CodeState {
    pub fn code(self) -> u32 {
        match self {
            CodeState::Idle => 0,
            CodeState::Offered => 1,
            CodeState::Replied => 2,
            CodeState::Linking => 3,
            CodeState::RoomJoining => 4,
            CodeState::RoomWaiting => 5,
            CodeState::RoomLinking => 6,
            CodeState::SpectateJoining => 7,
            CodeState::SpectateWaiting => 8,
            CodeState::SpectateLinking => 9,
            CodeState::SpectateIdle => 10,
            CodeState::LanWaiting => 11,
            CodeState::LanLinking => 12,
        }
    }

    pub fn from_code(c: u32) -> CodeState {
        match c {
            1 => CodeState::Offered,
            2 => CodeState::Replied,
            3 => CodeState::Linking,
            4 => CodeState::RoomJoining,
            5 => CodeState::RoomWaiting,
            6 => CodeState::RoomLinking,
            7 => CodeState::SpectateJoining,
            8 => CodeState::SpectateWaiting,
            9 => CodeState::SpectateLinking,
            10 => CodeState::SpectateIdle,
            11 => CodeState::LanWaiting,
            12 => CodeState::LanLinking,
            _ => CodeState::Idle,
        }
    }

    pub fn is_room(self) -> bool {
        matches!(
            self,
            CodeState::RoomJoining | CodeState::RoomWaiting | CodeState::RoomLinking
        ) || self.is_spectate()
    }

    pub fn is_spectate(self) -> bool {
        matches!(
            self,
            CodeState::SpectateJoining
                | CodeState::SpectateWaiting
                | CodeState::SpectateLinking
                | CodeState::SpectateIdle
        )
    }

    /// LANの待ち・接続の途中かどうか。この間のメニューの項目は「設定」「待機をやめる」「もどる」だけ。
    pub fn is_lan(self) -> bool {
        matches!(self, CodeState::LanWaiting | CodeState::LanLinking)
    }

    /// 観戦の待ちの間かどうか（接続する途中・配信する側を待つ・接続しに行く。`SpectateIdle`は含まない）。この間のメニューの項目は「観戦をやめる」だけ。
    pub fn is_spectate_busy(self) -> bool {
        matches!(
            self,
            CodeState::SpectateJoining | CodeState::SpectateWaiting | CodeState::SpectateLinking
        )
    }
}

/// こちらの文字の決まりでルーム名を断った理由（`Note::room_why`。`room::RoomNameError`を画面の文の種類へ寄せたもの）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RoomNameWhy {
    #[default]
    Empty,
    Long,
    BadChar,
    Dot,
    /// 使える文字の外の文字がある（`` ` `` `;` と日本語・全角）。
    NotAscii,
    /// `w.` `q.` `r.`で始まる。
    Reserved,
}

impl RoomNameWhy {
    const ALL: [RoomNameWhy; 6] = [
        RoomNameWhy::Empty,
        RoomNameWhy::Long,
        RoomNameWhy::BadChar,
        RoomNameWhy::Dot,
        RoomNameWhy::NotAscii,
        RoomNameWhy::Reserved,
    ];

    fn code(self) -> u32 {
        RoomNameWhy::ALL
            .iter()
            .position(|w| *w == self)
            .unwrap_or(0) as u32
    }

    fn from_code(c: u32) -> RoomNameWhy {
        RoomNameWhy::ALL
            .get(c as usize)
            .copied()
            .unwrap_or_default()
    }

    pub fn of(e: crate::room::RoomNameError) -> RoomNameWhy {
        use crate::room::RoomNameError as E;
        match e {
            E::Empty | E::Blank => RoomNameWhy::Empty,
            E::TooManyBytes { .. } | E::TooLong { .. } => RoomNameWhy::Long,
            E::BadChar { .. } => RoomNameWhy::BadChar,
            E::DotName => RoomNameWhy::Dot,
            E::NotAscii { .. } => RoomNameWhy::NotAscii,
            E::ReservedPrefix => RoomNameWhy::Reserved,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Event {
    #[default]
    None,
    Made,
    ReplyMade,
    PeerRead,
    /// 貼った文字が短すぎる（`code::MIN_CODE_CHARS`より少ない）。
    Short,
    Empty,
    /// 同じコードをもう読んでいる。
    Same,
    Broken,
    OwnCode,
    BothOffer,
    BothAnswer,
    Expired,
    WrongSession,
    WrongKind,
    NoRoute,
    Internal,
    Unreadable,
    ClipWrite,
    /// 対戦の形を、接続し始めた後に変えた（この接続では変わらない）。
    ShapeLate,
    /// 使えるコードが届かないまま待つ長さが切れた。
    GaveUp,
    /// 相手と接続できないままネットワークが終わった。
    Ended,
    Cancelled,
    /// 相手のコードのバージョンが違う。相手のバージョンは`Note::peer_ver`。
    OtherVersion,
    /// ルームサーバーへ接続し始めた（以下`Room*`はルームの経路）。
    RoomJoining,
    RoomWaiting,
    /// ルームで相手のコードを受け取り、接続し始めた（相手の名前は`Note::name`）。
    RoomPeer,
    /// ルーム名をこちらの文字の決まりで断った（理由は`Note::room_why`）。
    RoomNameBad,
    RoomUnresponsive,
    /// 429（待つ秒は`Note::retry_secs`）。
    RoomBusy,
    /// 409。ルーム名を2人が使っている（`room_in_use`。古いサーバーの`room_full`も）。
    RoomInUse,
    RoomRefused,
    RoomExpired,
    RoomPeerLeft,
    RoomBadCode,
    /// 貼られたコードはこの起動の前の接続で使ったもの（sessionが同じ）。読まない（クリップボードに残った前の相手のコードを貼っても前の相手へ接続しに行かない）。
    Spent,
    /// 観戦者: 観戦用のコードを受け、対戦する側へ接続しに行く（対戦する側の名前は`Note::name`）。
    SpectatePeer,
    SpectateUnresponsive,
    SpectateRefused,
    SpectateBadCode,
    /// 観戦者: 観戦用のコードのバージョンが違う（相手のバージョンは`Note::peer_ver`）。
    SpectateOtherVersion,
    SpectateGaveUp,
    /// 観戦者: 対戦する側への返答を送れなかった・接続しに行って届かなかった。
    SpectateNoLink,
    SpectateEnded,
    SpectateCancelled,
    /// 相手のコードのビルドが違う（相手のビルドは`Note::peer_build`）。
    OtherBuild,
    /// 観戦者: 観戦用のコードのビルドが違う（相手のビルドは`Note::peer_build`）。
    SpectateOtherBuild,
    /// 対戦のホスト: 観戦コードをクリップボードへ書いた。
    SpectateCodeCopied,
    /// ゲスト: 観戦コードを頼まれたが、配るのはホスト。
    SpectateCodeHostOnly,
    /// 観戦コードの経路の観戦者: ホストへJOINを送ったが、答えが来ないまま`spectate_join::CODE_LINK_TIMEOUT_MS`が過ぎた。
    SpectateCodeNoLink,
    /// 観戦コードの経路の観戦者: クリップボードが空。
    SpectateCodeEmpty,
    /// 観戦コードの経路の観戦者: 観戦コードとして読めない（欠け・検算の誤り・短すぎる）。
    SpectateCodeBroken,
    /// 観戦コードの経路の観戦者: 貼られたのは対戦用の接続コード（種別1・2）。
    SpectateCodeWrongKind,
    /// 観戦コードの経路の観戦者: 期限の切れた観戦コードで接続しに行き、答えが来なかった。
    SpectateCodeExpired,
    /// 対戦のホスト: 観戦コードをクリップボードへ書けなかった。
    SpectateCodeClipWrite,
    /// LAN: 申し込み・参加を受けて接続の手順に入った（相手の名前が分かれば`Note::name`）。
    LanPeer,
    /// LANのホスト: 待ち受けられるLANのアドレスが無い。
    LanNoAddress,
    /// LANのホスト: 待ち受けのポートが使えない（`Note::lan_port`）。
    LanPortBusy,
    /// LANのクライアント・観戦: ホストが返事をしない。
    LanNoHost,
    /// LANのクライアント: ホストにはもう相手がいる。
    LanBusy,
    /// LANの観戦: ホストの対戦がまだ始まっていない。
    LanNoMatch,
    /// 観戦者（LAN・ルームマッチ）: 対戦する2人のどちらかが観戦を許可していないので断られた。
    WatchRefused,
    /// LAN: 手順は済んだが、接続が成立しなかった（時間切れ）。
    LanNoLink,
    /// LANの待ち・接続の途中をやめた。
    LanCancelled,
    /// 観戦コードを頼まれたが、自分は観戦を許可し、相手が許可していない。
    SpectateCodePeerOff,
    /// 観戦者: 溜めた記録が上限（約1時間分）に達したので観戦をやめた。
    SpectateBufferFull,
    /// 観戦者: 接続した後、ホストの観戦者が満員で断られて観戦を終えた。
    SpectateFullEnded,
    /// 観戦者（ルームの経路）: 接続する前に、ホストの観戦者が満員で入れないまま待ちの上限が来た。
    SpectateFull,
    /// 観戦コードの経路の観戦者: 同上。
    SpectateCodeFull,
    /// ルーム名ごとの一覧の件数の上限で「対戦を募集する」を断られた（`list_full`）。
    LobbyFull,
    /// 一覧から選んだ相手がもう待っていない（`room_in_use`か自分がhostになった）。呼び手は`Menu::return_to_lobby`で一覧へ戻す。
    LobbyGone,
}

/// イベントの番号の表（番号 = 並びの位置。アトミック変数で渡すので足すときは末尾に足す）。
const EVENTS: [Event; 70] = [
    Event::None,
    Event::Made,
    Event::ReplyMade,
    Event::PeerRead,
    Event::Short,
    Event::Empty,
    Event::Same,
    Event::Broken,
    Event::OwnCode,
    Event::BothOffer,
    Event::BothAnswer,
    Event::Expired,
    Event::WrongSession,
    Event::WrongKind,
    Event::NoRoute,
    Event::Internal,
    Event::Unreadable,
    Event::ClipWrite,
    Event::ShapeLate,
    Event::GaveUp,
    Event::Ended,
    Event::Cancelled,
    Event::OtherVersion,
    Event::RoomJoining,
    Event::RoomWaiting,
    Event::RoomPeer,
    Event::RoomNameBad,
    Event::RoomUnresponsive,
    Event::RoomBusy,
    Event::RoomInUse,
    Event::RoomRefused,
    Event::RoomExpired,
    Event::RoomPeerLeft,
    Event::RoomBadCode,
    Event::Spent,
    Event::SpectatePeer,
    Event::SpectateUnresponsive,
    Event::SpectateRefused,
    Event::SpectateBadCode,
    Event::SpectateOtherVersion,
    Event::SpectateGaveUp,
    Event::SpectateNoLink,
    Event::SpectateEnded,
    Event::SpectateCancelled,
    Event::OtherBuild,
    Event::SpectateOtherBuild,
    Event::SpectateCodeCopied,
    Event::SpectateCodeHostOnly,
    Event::SpectateCodeNoLink,
    Event::SpectateCodeEmpty,
    Event::SpectateCodeBroken,
    Event::SpectateCodeWrongKind,
    Event::SpectateCodeExpired,
    Event::SpectateCodeClipWrite,
    Event::LanPeer,
    Event::LanNoAddress,
    Event::LanPortBusy,
    Event::LanNoHost,
    Event::LanBusy,
    Event::LanNoMatch,
    Event::WatchRefused,
    Event::LanNoLink,
    Event::LanCancelled,
    Event::SpectateCodePeerOff,
    Event::SpectateBufferFull,
    Event::SpectateFullEnded,
    Event::SpectateFull,
    Event::SpectateCodeFull,
    Event::LobbyFull,
    Event::LobbyGone,
];

impl Event {
    pub fn code(self) -> u32 {
        EVENTS.iter().position(|e| *e == self).unwrap_or(0) as u32
    }

    pub fn from_code(c: u32) -> Event {
        EVENTS.get(c as usize).copied().unwrap_or(Event::None)
    }

    /// 貼った文字数を最初の行に出すイベント（貼って読もうとした結果。読めたときも出す）。
    fn shows_got(self) -> bool {
        matches!(
            self,
            Event::ReplyMade
                | Event::PeerRead
                | Event::Short
                | Event::Same
                | Event::Broken
                | Event::OwnCode
                | Event::BothOffer
                | Event::BothAnswer
                | Event::Expired
                | Event::WrongSession
                | Event::WrongKind
                | Event::NoRoute
                | Event::OtherVersion
                | Event::OtherBuild
                | Event::Spent
        )
    }

    pub fn is_trouble(self) -> bool {
        !matches!(
            self,
            Event::None
                | Event::Made
                | Event::ReplyMade
                | Event::PeerRead
                | Event::Cancelled
                | Event::Same
                | Event::RoomJoining
                | Event::RoomWaiting
                | Event::RoomPeer
                | Event::SpectatePeer
                | Event::SpectateEnded
                | Event::SpectateCancelled
                | Event::SpectateBufferFull
                | Event::SpectateFullEnded
                | Event::SpectateCodeCopied
                | Event::SpectateCodeHostOnly
                | Event::SpectateCodePeerOff
                | Event::LanPeer
                | Event::LanCancelled
                | Event::LobbyGone
        )
    }

    /// ルームの経路の断り・失敗かどうか。左上の行は待ちが終わった（状態が`Idle`）後もこれを出す（ルームで待つ間に別のモードで遊んでいた側がなぜ待ちが終わったかを知る）。
    /// コードの経路の断りはメニューを開いて操作した直後にしか起きないので出さない。観戦の失敗と「観戦を終えました。」も同じ。観戦を取りやめた行は取りやめたのが自分なので左上へは残さない（メニューの状況の行にだけ出る）。
    fn is_room_trouble(self) -> bool {
        matches!(
            self,
            Event::RoomNameBad
                | Event::RoomUnresponsive
                | Event::RoomBusy
                | Event::RoomInUse
                | Event::LobbyFull
                | Event::RoomRefused
                | Event::RoomExpired
                | Event::RoomPeerLeft
                | Event::RoomBadCode
                | Event::SpectateUnresponsive
                | Event::SpectateRefused
                | Event::SpectateBadCode
                | Event::SpectateOtherVersion
                | Event::SpectateOtherBuild
                | Event::SpectateGaveUp
                | Event::SpectateNoLink
                | Event::SpectateEnded
                | Event::SpectateBufferFull
                | Event::SpectateFullEnded
                | Event::SpectateFull
                | Event::SpectateCodeFull
                | Event::SpectateCodeNoLink
                | Event::SpectateCodeExpired
                | Event::LanNoAddress
                | Event::LanPortBusy
                | Event::LanNoHost
                | Event::LanBusy
                | Event::LanNoMatch
                | Event::WatchRefused
                | Event::LanNoLink
        )
    }

    /// 接続している間の観戦コードのコピー（Ctrl+C）の結果かどうか。メニューの状況の行ではなく左上の知らせ（`copy_notice`）に出す。
    pub fn is_copy_result(self) -> bool {
        matches!(
            self,
            Event::SpectateCodeCopied
                | Event::SpectateCodeHostOnly
                | Event::SpectateCodeClipWrite
                | Event::SpectateCodePeerOff
        )
    }
}

/// 接続している間（見つかった・接続した・マッチの中）に左上へ出す観戦コードのコピーの結果の1行。結果でないイベントは`None`。
pub fn copy_notice(event: Event, lang: Lang) -> Option<(&'static str, RowStyle)> {
    match event {
        Event::SpectateCodeCopied => Some((T_SPECTATE_CODE_COPIED.get(lang), RowStyle::Normal)),
        Event::SpectateCodeHostOnly => {
            Some((T_SPECTATE_CODE_HOST_ONLY.get(lang), RowStyle::Normal))
        }
        Event::SpectateCodeClipWrite => {
            Some((T_SPECTATE_CODE_COPY_FAILED.get(lang), RowStyle::Warn))
        }
        Event::SpectateCodePeerOff => Some((T_SPECTATE_CODE_PEER_OFF.get(lang), RowStyle::Normal)),
        _ => None,
    }
}

/// ホストへの案内の1行（「Ctrl+C で観戦コードをコピーできます。」）。
pub fn copy_hint(lang: Lang) -> &'static str {
    T_SPECTATE_CODE_HINT.get(lang)
}

/// 自分は観戦を許可し、相手が許可していない対戦者へ`copy_hint`の代わりに出す1行（`Conn::Connected::watch_off`）。
pub fn watch_off_hint(lang: Lang) -> &'static str {
    T_SPECTATE_PEER_OFF.get(lang)
}

/// ルーム名を画面に出す文字数（UTF-16の単位）。ルーム名は揃えて32文字までだが左上の行の幅に収めるため16文字で切り、切ったら最後の文字を`…`にする（`sanitize_room`）。
pub const ROOM_UNITS: usize = 16;

/// ルーム名を画面に出せる形にする（`sanitize_name`と同じく、文字の表に無い文字・制御文字は`?`）。`ROOM_UNITS`文字より長ければ最後の文字を`…`にする。書き手（監視のスレッド）が呼ぶ。ルーム名は画面にだけ出し、本ログには書かない。
pub fn sanitize_room(raw: &str, in_table: impl Fn(char) -> bool) -> [u16; ROOM_UNITS] {
    let mut out = [0u16; ROOM_UNITS];
    let n = raw.chars().count();
    for (i, (slot, c)) in out.iter_mut().zip(raw.chars()).enumerate() {
        let ok = c.len_utf16() == 1 && !c.is_control() && in_table(c);
        let shown = if n > ROOM_UNITS && i == ROOM_UNITS - 1 {
            '…'
        } else if ok {
            c
        } else {
            '?'
        };
        *slot = shown as u32 as u16;
    }
    out
}

fn push_units(line: &mut LineBuf, units: &[u16]) {
    for &u in units.iter().take_while(|&&u| u != 0) {
        line.push_char(char::from_u32(u32::from(u)).unwrap_or('?'));
    }
}

/// `push_units`の別の形。文字の枠の数（`overlay::glyph_cells`）が`max_cells`を越えるなら収まるところまでで切り、末尾に「…」（2枠）を付ける。名前は`max_cells`枠に収まる。
fn push_units_within(line: &mut LineBuf, units: &[u16], max_cells: u32) {
    let chars = || {
        units
            .iter()
            .take_while(|&&u| u != 0)
            .map(|&u| char::from_u32(u32::from(u)).unwrap_or('?'))
    };
    let total: u32 = chars().map(crate::overlay::glyph_cells).sum();
    if total <= max_cells {
        push_units(line, units);
        return;
    }
    let ellipsis = '…';
    let room = max_cells.saturating_sub(crate::overlay::glyph_cells(ellipsis));
    let mut used = 0u32;
    for c in chars() {
        used += crate::overlay::glyph_cells(c);
        if used > room {
            break;
        }
        line.push_char(c);
    }
    line.push_char(ellipsis);
}

/// LANのホストが受付用受信ソケットを開き、画面に出す自分のアドレスの数の上限。有線・無線に仮想アダプター（VMwareのVMnetなど）が加わっても足りる数。
pub const LAN_IPS_MAX: usize = 8;
/// 待機の画面に一度に出すアドレスの行の数。これを越える分は↑↓でスクロールする。
pub const LAN_VISIBLE: usize = 3;

/// `Note`をアトミック変数のワードに詰めた長さ（`to_words`）。
/// 内訳は先頭の7ワード・名前・ルームの1ワード（断りの理由と待つ秒）・ルーム名・相手のビルド・LANの1ワード（数とポート）・アドレス`LAN_IPS_MAX`ワードと、アドレスごとのVPNのツールの1ワード。
pub const NOTE_WORDS: usize = 7 + NAME_UNITS / 2 + 1 + ROOM_UNITS / 2 + 1 + 1 + LAN_IPS_MAX + 1;
const _: () = assert!(NAME_UNITS.is_multiple_of(2));
const _: () = assert!(ROOM_UNITS.is_multiple_of(2));
const W_ROOM_DETAIL: usize = 7 + NAME_UNITS / 2;
const W_ROOM_NAME: usize = W_ROOM_DETAIL + 1;
const W_PEER_BUILD: usize = W_ROOM_NAME + ROOM_UNITS / 2;
const W_LAN: usize = W_PEER_BUILD + 1;
/// アドレスごとのVPNのツールの番号（2 bitずつ。`VpnTool::code`）を詰めたワード。
const W_LAN_TOOLS: usize = W_LAN + 1 + LAN_IPS_MAX;
const _: () = assert!(LAN_IPS_MAX * 2 <= 32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Note {
    pub seq: u32,
    pub event: Event,
    pub state: CodeState,
    pub paste_len: u32,
    /// 自分のコードの文字数と、先頭・末尾の4文字（ASCII）。
    pub code_len: u32,
    pub head: [u8; 4],
    pub tail: [u8; 4],
    /// 自分のコードを作った時刻（UNIX秒の下位32ビット。有効期限`DEFAULT_TTL_SECS`はここから）。
    /// ルームの経路ではルームで待ち始めた時刻（自動で入り直しても変えない。左上の「待った時間」の起点）。
    pub since: u32,
    pub name: [u16; NAME_UNITS],
    /// 貼られた相手のコードのバージョン（`Event::OtherVersion`のときだけ意味がある。ワード1のbit 16〜23に詰める）。
    pub peer_ver: u8,
    /// ルーム名を断った理由（`Event::RoomNameBad`のときだけ）。
    pub room_why: RoomNameWhy,
    /// 429で待つ秒（`Event::RoomBusy`のときだけ。サーバーの`retry_after`）。
    pub retry_secs: u16,
    pub room: [u16; ROOM_UNITS],
    /// 貼られた・ルームで受けた相手のコードのビルド番号（`Event::OtherBuild`・`Event::SpectateOtherBuild`のときだけ）。
    pub peer_build: u32,
    /// ランダムマッチの経路にいる（待ち列でも割り当てられたルームでも）。
    /// ルーム名は画面に出さない（`room`は空）。文の次にすることが「ランダムマッチ」になる。
    /// ワード1のbit 24。
    pub random: bool,
    /// LANのホストが待つ自分のLANのアドレス（IPv4の4 B。使うのは先頭の`lan_n`個）と待ち受けのポート。
    pub lan_ips: [[u8; 4]; LAN_IPS_MAX],
    /// `lan_ips`のアドレスごとのVPNのツール（画面のアドレスの行に名前を添える。本物のLANのアドレスは`None`）。
    pub lan_tools: [Option<VpnTool>; LAN_IPS_MAX],
    pub lan_n: u8,
    pub lan_port: u16,
}

fn pack_units(dst: &mut [u32], units: &[u16]) {
    for (d, pair) in dst.iter_mut().zip(units.chunks(2)) {
        let lo = pair.first().copied().unwrap_or(0);
        let hi = pair.get(1).copied().unwrap_or(0);
        *d = u32::from(lo) | u32::from(hi) << 16;
    }
}

fn unpack_units(dst: &mut [u16], src: &[u32]) {
    for (pair, s) in dst.chunks_mut(2).zip(src) {
        if let Some(lo) = pair.first_mut() {
            *lo = *s as u16;
        }
        if let Some(hi) = pair.get_mut(1) {
            *hi = (*s >> 16) as u16;
        }
    }
}

impl Note {
    pub fn to_words(&self) -> [u32; NOTE_WORDS] {
        let mut w = [0u32; NOTE_WORDS];
        w[0] = self.seq;
        w[1] = self.event.code()
            | self.state.code() << 8
            | u32::from(self.peer_ver) << 16
            | u32::from(self.random) << 24;
        w[2] = self.paste_len;
        w[3] = self.code_len;
        w[4] = u32::from_le_bytes(self.head);
        w[5] = u32::from_le_bytes(self.tail);
        w[6] = self.since;
        pack_units(&mut w[7..W_ROOM_DETAIL], &self.name);
        w[W_ROOM_DETAIL] = u32::from(self.retry_secs) | self.room_why.code() << 16;
        pack_units(&mut w[W_ROOM_NAME..W_PEER_BUILD], &self.room);
        w[W_PEER_BUILD] = self.peer_build;
        w[W_LAN] = u32::from(self.lan_n) | u32::from(self.lan_port) << 8;
        for (d, ip) in w[W_LAN + 1..W_LAN_TOOLS].iter_mut().zip(self.lan_ips) {
            *d = u32::from_le_bytes(ip);
        }
        w[W_LAN_TOOLS] = self.lan_tools.iter().enumerate().fold(0, |acc, (i, t)| {
            acc | u32::from(t.map_or(0, VpnTool::code)) << (2 * i)
        });
        w
    }

    pub fn from_words(w: &[u32; NOTE_WORDS]) -> Note {
        let mut name = [0u16; NAME_UNITS];
        unpack_units(&mut name, &w[7..W_ROOM_DETAIL]);
        let mut room = [0u16; ROOM_UNITS];
        unpack_units(&mut room, &w[W_ROOM_NAME..W_PEER_BUILD]);
        let detail = w[W_ROOM_DETAIL];
        let mut lan_ips = [[0u8; 4]; LAN_IPS_MAX];
        for (ip, word) in lan_ips.iter_mut().zip(&w[W_LAN + 1..W_LAN_TOOLS]) {
            *ip = word.to_le_bytes();
        }
        let mut lan_tools = [None; LAN_IPS_MAX];
        for (i, t) in lan_tools.iter_mut().enumerate() {
            *t = VpnTool::from_code(((w[W_LAN_TOOLS] >> (2 * i)) & 3) as u8);
        }
        Note {
            seq: w[0],
            event: Event::from_code(w[1] & 0xFF),
            state: CodeState::from_code((w[1] >> 8) & 0xFF),
            peer_ver: (w[1] >> 16) as u8,
            paste_len: w[2],
            code_len: w[3],
            head: w[4].to_le_bytes(),
            tail: w[5].to_le_bytes(),
            since: w[6],
            name,
            retry_secs: detail as u16,
            room_why: RoomNameWhy::from_code((detail >> 16) & 0xFF),
            room,
            peer_build: w[W_PEER_BUILD],
            random: (w[1] >> 24) & 1 != 0,
            lan_ips,
            lan_tools,
            lan_n: ((w[W_LAN] & 0xFF) as u8).min(LAN_IPS_MAX as u8),
            lan_port: (w[W_LAN] >> 8) as u16,
        }
    }

    /// 自分のコードの先頭と末尾をメニューへ渡す形にする（`code`はASCII。4文字に満たなければ空白で埋める）。
    pub fn edges_of(code: &str) -> ([u8; 4], [u8; 4]) {
        let b = code.as_bytes();
        let mut head = [b' '; 4];
        let mut tail = [b' '; 4];
        for (d, s) in head.iter_mut().zip(b.iter()) {
            *d = *s;
        }
        let start = b.len().saturating_sub(4);
        for (d, s) in tail.iter_mut().zip(b.get(start..).unwrap_or(&[])) {
            *d = *s;
        }
        (head, tail)
    }
}

/// 節・キーの名前（小文字の英数字と`_`だけ。それ以外の文字が混ざる・長いものは空にして出さない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tag {
    buf: [u8; Tag::MAX],
    len: u8,
}

impl Tag {
    const MAX: usize = 15;

    fn of(s: &str) -> Tag {
        let mut t = Tag {
            buf: [0; Tag::MAX],
            len: 0,
        };
        let ok = s.len() <= Tag::MAX
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if ok && let Some(dst) = t.buf.get_mut(..s.len()) {
            dst.copy_from_slice(s.as_bytes());
            t.len = s.len() as u8;
        }
        t
    }

    fn as_str(&self) -> &str {
        self.buf
            .get(..usize::from(self.len))
            .and_then(|b| core::str::from_utf8(b).ok())
            .unwrap_or("")
    }
}

/// `HiganRTool.ini`の読めない行を捨てて既定値で動かしたことを、メニューの下に1か所だけ出すための要約。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IniNotice {
    /// 捨てた行の数（Shift_JISとして読み直したことは数えない）。
    lines: u32,
    /// 1か所のときの行・節・キー。
    line: u32,
    section: Tag,
    key: Tag,
    /// UTF-8でなかったのでShift_JISとして読み直した。
    sjis: bool,
}

impl IniNotice {
    /// 画面に出す行の番号の上限（桁を5に収める）。
    const LINE_MAX: usize = 99_999;

    /// 節とキーを合わせた文字数の上限。
    /// 1行目が「…を読み込めません。」で閉じるので、2つとも15文字だと箱の幅（ゲームの文字はASCIIが9画素）を越える。
    /// 超えるときはキーを出さない（配布するiniの節とキーは全部この中）。
    const TAGS_MAX: usize = 23;

    /// 注が無ければ`None`。
    pub fn from_notes(notes: &[crate::ini_lenient::IniNote]) -> Option<IniNotice> {
        use crate::ini_lenient::NoteKind;
        let mut ignored = notes.iter().filter(|n| n.kind == NoteKind::Ignored);
        let first = ignored.next();
        let lines = u32::from(first.is_some()) + u32::try_from(ignored.count()).unwrap_or(u32::MAX);
        let sjis = notes.iter().any(|n| n.kind == NoteKind::Encoding);
        if lines == 0 && !sjis {
            return None;
        }
        let section = Tag::of(first.map_or("", |n| n.section.as_str()));
        let mut key = Tag::of(first.map_or("", |n| n.key.as_str()));
        if usize::from(section.len) + usize::from(key.len) > Self::TAGS_MAX {
            key = Tag::of("");
        }
        Some(IniNotice {
            lines,
            line: first.map_or(0, |n| {
                u32::try_from(n.line.min(Self::LINE_MAX)).unwrap_or(0)
            }),
            section,
            key,
            sjis,
        })
    }

    /// メニューの下の行（最大2行）。戻りは行数。
    fn lines(&self, lang: Lang, out: &mut [LineBuf]) -> usize {
        let [a, b, ..] = out else { return 0 };
        a.clear();
        match (self.lines, self.line) {
            (0, _) => {
                a.push_str(T_INI_SJIS.get(lang));
                return 1;
            }
            (1, 1..) => {
                a.push_str(T_INI_LINE_A.get(lang))
                    .push_u32(self.line)
                    .push_str(T_INI_LINE_B.get(lang));
                let (sec, key) = (self.section.as_str(), self.key.as_str());
                if !sec.is_empty() {
                    a.push_str(T_INI_WHERE_A.get(lang))
                        .push_str(sec)
                        .push_str(T_INI_WHERE_B.get(lang));
                    if !key.is_empty() {
                        a.push_str(T_INI_KEY_SEP.get(lang)).push_str(key);
                    }
                    a.push_str(T_INI_WHERE_C.get(lang));
                }
                a.push_str(T_INI_UNREADABLE.get(lang));
            }
            (1, _) => {
                a.push_str(T_INI_PART.get(lang));
            }
            (n, _) => {
                a.push_str(T_INI_MANY_A.get(lang))
                    .push_u32(n)
                    .push_str(T_INI_MANY_B.get(lang));
            }
        }
        b.clear().push_str(if self.lines == 1 {
            T_INI_DEFAULT.get(lang)
        } else {
            T_INI_DEFAULT_MANY.get(lang)
        });
        2
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conn {
    /// まだ接続していない。
    Waiting,
    /// 接続した（対戦が成立した。`code_side = game`以外の実行は接続したときに成立している）。
    /// 持つ値はサイド・ホスト役かどうか（遅れの量を決める側）・形（モードと、rollbackならD、delay方式なら今の遅れ。ホストの画面ではホストが選んだ値。無ければNone）。
    /// `watch_off`は自分は観戦を許可しているが相手が許可していない状態（この試合は観戦できない）。
    Connected {
        seat: Seat,
        host: bool,
        shape: Option<(Mode, u8)>,
        watch_off: bool,
    },
    /// 接続したが対戦はまだ成立していない（両者が「妖怪 対 妖怪」を選ぶまで。`match_gate`。`code_side = game`の実行だけ）。
    /// `ready`は自分がもう選んだかどうか。`left_secs`は成立しないまま閉じるまでの残り（秒）。
    Found {
        seat: Seat,
        shape: Option<(Mode, u8)>,
        ready: bool,
        left_secs: u32,
    },
    /// 接続できないままネットワークが終わった。マッチの外へ戻るとネットワーク一式を後始末して「接続する前」（`Waiting`）へ戻る（起動し直さずに接続し直せる。下の3つも同じ）。
    Ended,
    /// 接続して遊んだ後、ネットワークが終わった（相手が抜けた・沈黙）。
    Finished,
    /// 接続したが、成立しないまま閉じた。理由は`match_gate::NoMatch`。
    Unmatched(NoMatch),
    /// 相手のHiganRToolのバージョンが違うので接続する前にネットワークが終わった（`handshake::FailReason::OtherVersion`。`theirs`は相手のバージョン、自分のバージョンは`wire::PROTO_VER`）。
    OtherVersion { theirs: u8 },
    /// 相手のビルドが違うので接続する前にネットワークが終わった（`handshake::FailReason::OtherBuild`。`theirs`は相手のビルド番号、自分は`update::wire_build()`）。
    OtherBuild { theirs: u32 },
    /// マッチの最中にCHECKが食い違い、そのマッチを止めている状態（自分が見つけた場合と相手のBYE(同期ズレ)を受けた場合）。
    /// ゲームの更新は進めずEscを待つ。
    /// Escを押すと止めたままネットワークを閉じてゲームの入力へ戻す（戻った後は`Finished`）。
    /// `is_end`は偽: 後始末した後のメニューの場面に「Esc でメニューへ」を残さない。
    Desynced,
}

impl Conn {
    pub fn is_linked(self) -> bool {
        matches!(self, Conn::Connected { .. } | Conn::Found { .. })
    }

    /// ネットワークが終わった状態かどうか（接続できないまま・遊んだ後・成立しないまま・バージョン違い）。
    /// ゲーム内のメニューはネットワーク一式を後始末した後もこの行を左上に残す。
    pub fn is_end(self) -> bool {
        matches!(
            self,
            Conn::Ended
                | Conn::Finished
                | Conn::Unmatched(_)
                | Conn::OtherVersion { .. }
                | Conn::OtherBuild { .. }
        )
    }
}

const FORMATS: [Mode; 2] = [Mode::Rollback, Mode::Delay];

/// メニューの「同期方式」と「ディレイ」の選択中の値。
/// 形式はiniの`mode`、遅延はiniの`delay`から始まり、← → で変える（並びは`DelayChoice::step`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShapeSel {
    pub mode: Mode,
    pub delay: DelayChoice,
    /// iniの`delay`から作ったD（autoなら`rollback::DEFAULT_DELAY`）。
    /// 遅延がautoのときrollbackのAGREEのDになる（autoは接続する前にDを決めない。接続の始まりにホストがフラグを立て、最初の取得で推奨値にする）。
    ini_delay: u8,
    /// メニューで変えたかどうか（変えていなければ監視の処理へ指示を出さずiniの形のまま）。
    pub touched: bool,
}

impl ShapeSel {
    fn from_ini(ini: Shape) -> ShapeSel {
        let d = ini.delay.min(MAX_PICK_DELAY);
        ShapeSel {
            mode: ini.mode,
            delay: DelayChoice::Fixed(d),
            ini_delay: d,
            touched: false,
        }
    }

    /// 監視の処理へ渡す名乗る形（`Cmd::Shape`の前半）。
    /// delay方式なら`Pick::Delay`。rollbackならD（遅延が固定ならその値、autoならiniの値）。
    pub fn pick(self) -> Pick {
        match self.mode {
            Mode::Delay => Pick::Delay,
            Mode::Rollback => Pick::Rollback(match self.delay {
                DelayChoice::Fixed(d) => d,
                DelayChoice::Auto => self.ini_delay,
            }),
        }
    }

    fn mode_text(self, lang: Lang) -> &'static str {
        match self.mode {
            Mode::Rollback => T_FORMAT_ROLLBACK.get(lang),
            Mode::Delay => T_FORMAT_DELAY.get(lang),
        }
    }

    fn delay_text(self, line: &mut LineBuf, lang: Lang) {
        match self.delay {
            DelayChoice::Auto => {
                line.push_str(T_DELAY_AUTO.get(lang));
            }
            DelayChoice::Fixed(d) => {
                line.push_u32(u32::from(d))
                    .push_str(T_FRAMES_MARK.get(lang));
            }
        }
    }
}

/// メニューの「サイド」で選べる希望（左から1P・2P・おまかせ。← → で端に止まる）。
const SEATS: [SeatWish; 3] = [SeatWish::P1, SeatWish::P2, SeatWish::Any];

fn seat_text(w: SeatWish, lang: Lang) -> &'static str {
    match w {
        SeatWish::P1 => T_HUD_SEAT_1.get(lang),
        SeatWish::P2 => T_HUD_SEAT_2.get(lang),
        SeatWish::Any => T_SEAT_ANY.get(lang),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    /// 「ランダムマッチ」（対戦の先頭。起動して最初に開いたときのカーソルはここ。ルームサーバーがあるときだけ）。
    Random,
    /// 対戦の「ルームマッチ」。
    Room,
    /// 観戦の「ランダムマッチ」（進行中のランダムマッチの一覧の画面へ入る。観戦の先頭。待ちが何も動いていない間だけ）。
    SpectateRandom,
    /// 観戦の「観戦コード入力」（ルームサーバーを使わずクリップボードの観戦コードでホストへ直に接続する。`room_server`が無くても出す）。
    SpectateCode,
    /// 観戦の「ルームマッチ」（待ちが何も動いていない間だけ）。
    Spectate,
    /// 「観戦をやめる」（観戦の待ちの間の唯一の項目）。
    SpectateCancel,
    Create,
    Paste,
    /// 「ルーム名　<今のルーム名>」（対戦の「ルームマッチ」の下。決めると対戦・観戦の「ルームマッチ」がその名で入力なしに始まる。待ちの最中は出さない）。
    RoomName,
    /// 「同期方式　◀ rollback ▶」（設定）。
    Format,
    /// 「ディレイ　◀ auto ▶」（設定。並びはauto, 0F, 1F, …, 8F）。
    Delay,
    /// 「サイド　◀ 1P ▶」（サイドの希望。待ち・接続の最中は出さない。名乗る希望は相手のコードを読んだときに決まるので、待ちの最中に変えると効くかどうかが相手の来る時刻で揺れる）。
    Seat,
    /// 「プレイヤー名　<今の名前>」（プレイヤー名の入力へ入る。待ち・接続の最中は出さない）。
    Name,
    /// 「言語　◀ 日本語 ▶」（設定。← → で替わるとそのtickから画面の文字が替わる）。
    Lang,
    Cancel,
    Back,
    /// LANの「ホスト」（自分のLANのアドレスを見せて来る相手を待つ）。
    LanHost,
    /// LANの「クライアント」（ホストのアドレスを打って参加する）。
    LanClient,
    /// LANの「観戦」（ホストのアドレスを打って観戦する）。
    LanWatch,
    /// 「設定　<今のプレイヤー名>」（1つ下の階層の画面へ入る）。
    Settings,
}

impl Item {
    /// 対戦・観戦の待機や接続を始める項目かどうか。
    fn starts_link(self) -> bool {
        matches!(
            self,
            Item::Random
                | Item::Room
                | Item::SpectateRandom
                | Item::SpectateCode
                | Item::Spectate
                | Item::Create
                | Item::Paste
                | Item::LanHost
                | Item::LanClient
                | Item::LanWatch
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    Play,
    Watch,
    Code,
    Lan,
    Settings,
}

impl Group {
    fn text(self, lang: Lang) -> &'static str {
        match self {
            Group::Play => T_GROUP_PLAY.get(lang),
            Group::Watch => T_GROUP_WATCH.get(lang),
            Group::Code => T_GROUP_CODE.get(lang),
            Group::Lan => T_GROUP_LAN.get(lang),
            Group::Settings => T_GROUP_SETTINGS.get(lang),
        }
    }
}

impl Item {
    /// 「ラベル　値」の形の行のラベル（値の列を見出しごとに揃える相手）。値の無い行は`None`。
    fn value_label(self) -> Option<Tx> {
        match self {
            Item::RoomName => Some(T_ROOM_NAME),
            Item::Name => Some(T_NAME),
            Item::Seat => Some(T_SEAT),
            Item::Format => Some(T_FORMAT),
            Item::Delay => Some(T_DELAY_ROW),
            Item::Lang => Some(T_LANG),
            Item::Settings => Some(T_GROUP_SETTINGS),
            Item::Random
            | Item::Room
            | Item::SpectateRandom
            | Item::SpectateCode
            | Item::Spectate
            | Item::SpectateCancel
            | Item::Create
            | Item::Paste
            | Item::Cancel
            | Item::LanHost
            | Item::LanClient
            | Item::LanWatch
            | Item::Back => None,
        }
    }

    fn group(self) -> Option<Group> {
        match self {
            Item::Random | Item::Room | Item::RoomName => Some(Group::Play),
            Item::SpectateRandom | Item::Spectate => Some(Group::Watch),
            Item::Create | Item::Paste | Item::SpectateCode => Some(Group::Code),
            Item::LanHost | Item::LanClient | Item::LanWatch => Some(Group::Lan),
            Item::Name | Item::Seat | Item::Format | Item::Delay | Item::Lang => {
                Some(Group::Settings)
            }
            Item::SpectateCancel | Item::Cancel | Item::Settings | Item::Back => None,
        }
    }
}

/// 「ランダムマッチ」「ルームマッチ」の項目を出すかどうか（iniの`room_server`から決まる。呼び手が`Menu::with_room`で渡す）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RoomItem {
    #[default]
    Off,
    /// 出す。選ぶとルーム名の入力になる。
    /// 入力は持っている名（初めの値）から始まる（`room_input::initial`: iniの`room` → 空）。
    On(RoomBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    /// ランダムマッチ: サーバーの待ち列に入る。来た人とペアになる（ルーム名は決めない。割り当てられたルームへは受け取る側が入る）。
    Random,
    /// ルームサーバーのルームで相手を待つ（ルーム名は入力で決めた名。文字の決まり`RoomName::parse`を通っている）。
    Room(RoomBuf),
    /// 観戦者として観戦用のルームで待つ。
    /// 対戦する側が同じ名で対戦の「ルームマッチ」を選んで接続すると、そのマッチを観戦に配信する側がこの観戦用のルームに入る。
    /// 観戦者のセッションを設定してルームへ入るのは受け取る側。
    Spectate(RoomBuf),
    /// 観戦の「ランダムマッチ」の一覧から選んだ行。観戦用のルーム名は行のハッシュから導く。
    /// 受け取る側は一覧の接続を閉じる。そして`Spectate`と同じように観戦者のセッションを設定する。
    SpectateListed(WatchRow),
    /// ルーム名ごとの一覧（`Menu::with_lobby`）から「対戦を募集する」を決定した。最初の一覧が空で画面を出さずに作る場合も同じ。
    /// 受け取る側は一覧へ`create`を送って待機中の1件として載り、割り当てのルームで待つ（`Room`の待つ側と同じ状態）。
    LobbyCreate(RoomBuf),
    /// ルーム名ごとの一覧の待機中の行を決定した。受け取る側は一覧の接続を閉じ、その2席のルームへguestとして入る。
    /// 先に別の人が入っていた（`room_in_use`）か自分がhostになったら`Menu::return_to_lobby`で一覧へ戻す。
    /// 前は打ったルーム名（画面の待機の行とiniの`room`に使う。割り当てのルーム名は出さない）。
    LobbyJoin(RoomBuf, LobbyRoom),
    /// 設定の「ルーム名」を決定した（ルームへは入らない）。受け取る側はiniの`room`へ書く（次の起動時のルーム名の初めの値になる。ゲームのスレッドでは書かない）。
    RoomSet(RoomBuf),
    /// LANのホストとして待つ（アドレスはホストが自分のLANのアドレスを全部見せる）。
    /// 受け取る側はネットワークを開かず、申し込みの受付用受信ソケットだけを開く。
    LanHost,
    /// LANのクライアント: 打ったホストのアドレスへ参加を申し込む。受け取る側はiniの`lan_host`へ書く（次に打つときの初めの値になる）。
    LanClient(LanAddr),
    /// LANの観戦: 打ったホストのアドレスへ観戦を申し込む（`LanClient`と同じにiniへ書く）。
    LanWatch(LanAddr),
    /// 観戦の待機をやめる。
    /// 受け取る側は観戦の待ちをやめる。セッションを元へ戻せるなら`CodeState::Idle`を、戻さないなら`CodeState::SpectateIdle`を状態にする。
    SpectateCancel,
    /// 観戦コード入力: クリップボードの観戦コード（種別3）を読んでルームを使わずホストへ直に接続する。観戦者のセッションを設定するのは受け取る側。
    SpectateCode,
    /// 観戦コードをコピーする（Ctrl+C。見つかった・接続した間に`NetUi::copy_tick`が押した瞬間に1回送る）。
    /// ホストなら観戦コードを作り直してクリップボードへ書く。ゲストは書かない（`Event::SpectateCodeHostOnly`）。
    CopySpectateCode,
    Create,
    /// クリップボードを読む。自分のコードがまだ無ければ返答する側として読み、あれば相手の返答コードとして読む。
    Paste,
    Cancel,
    /// プレイヤー名を決定した（文字の決まり`NameBuf::parse`を通っている）。
    /// 受け取る側は次に開くネットワークと次に作る接続コードからこの名前で名乗る。そしてiniの`name`へ書く（ゲームのスレッドでは書かない）。
    Name(NameBuf),
    /// 同期方式か遅延を変えた（接続し始める前なら次の接続に効く）。
    /// 前半は名乗る形（rollbackのDも入る）。後半は遅延の選択（autoか0〜8。接続の始まりにホストが押下にする）。
    /// どちらの行を変えても両方を送る（指示は1 tickに1つ）。
    Shape(Pick, DelayChoice),
    /// サイドの希望を変えた（次の接続に効く。受け取る側は相手のコードを読んでセッションを設定するときに読む）。
    Seat(SeatWish),
    /// 画面の言語を替えた。受け取る側は今の言語を更新する。
    /// 次の起動のためにiniの`[ui] lang`へ書く（ゲームのスレッドでは書かない）。
    Lang(Lang),
}

/// 閉じ始めてからローダーのワードが0にならなくてもゲームへ返すまでのtickの数（約2秒）。
/// 押しっぱなしのワード（パッドの傾きなど）でゲームが固まらないための上限。
/// 上限で返すと押したままのキーがゲームに「押した瞬間」と読まれうる。
pub const CLOSE_MAX_TICKS: u32 = 120;

/// 1 tickに受ける文字（UTF-16の単位）の数の上限。
/// 人が打つ速さに十分。台本が一度に入力する長い名前とEnter（最大33単位）は3 tickで受けきる。
pub const TEXT_PER_TICK: usize = 16;

/// 1 tickの間にウィンドウへ打たれた文字（`WM_CHAR`の`wParam`）。ルーム名の入力の間だけ意味がある。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TextIn {
    pub units: [u16; TEXT_PER_TICK],
    pub len: usize,
}

impl TextIn {
    pub const NONE: TextIn = TextIn {
        units: [0; TEXT_PER_TICK],
        len: 0,
    };

    pub fn as_slice(&self) -> &[u16] {
        self.units.get(..self.len).unwrap_or(&[])
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TickIn {
    /// 自分のワード（キーボード・パッドを読んだ生のワード。ゲームへ渡すワードではない）。
    pub word: u16,
    pub note: Note,
    pub conn: Conn,
    /// このtickにウィンドウへ打たれた文字（ルーム名の入力の間だけ読む）。
    pub text: TextIn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// はい: 対戦を終える（呼び手がBYEを相手へ送る）。
    /// 飲み込んでいたキャンセルの入力は、メニューを閉じた後でゲームへ通す（`Menu::take_pending_cancel`）。
    Leave,
    Stay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TickOut {
    pub cmd: Option<Cmd>,
    /// このメニューがゲームの入力を占有している（呼び手はゲームへ0を3本feedする）。
    pub hold_game: bool,
    pub answer: Option<Answer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Closed,
    Open,
    /// 確認の枠「対戦から抜けますか？」（`open_confirm`。接続した後に難易度の画面より前へ戻ろうとしたとき）。
    Confirm,
    /// 「設定」の画面（プレイヤー名・サイド・同期方式・ディレイ・言語。入口のメニューの1つ下の階層）。
    Settings,
    /// ルーム名の入力（「ルームマッチ」を決めた後。ウィンドウへ打たれた文字を受ける）。
    RoomName,
    /// 観戦の「ランダムマッチ」の一覧（進行中のランダムマッチから選ぶ。一覧は呼び手が毎tick渡す）。
    WatchList,
    /// ルーム名ごとの一覧（`with_lobby`。「ルームマッチ」「観戦のルームマッチ」でルーム名を決定した後。一覧は呼び手が毎tick渡す）。
    Lobby,
    /// 閉じ始めた。ワードが0になるまで（か`CLOSE_MAX_TICKS`まで）呼び手がゲームへ0を渡す。数は経ったtick。
    Closing(u32),
}

/// ルーム名の入力が何のためか（決定したときの指示と入力の画面の題が変わる。文字の受け方・初めの値・決まりは同じ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditFor {
    Wait,
    Spectate,
    /// プレイヤー名（`Cmd::Name`。使える文字はルーム名に空白を足したもの）。
    Name,
    /// 設定の「ルーム名」（決めるだけ。指示は出さない。次の「ルームマッチ」がこの名で始まる）。
    RoomSet,
    /// LANの「クライアント」のホストのアドレス（`Cmd::LanClient`）。
    LanClient,
    /// LANの「観戦」のホストのアドレス（`Cmd::LanWatch`）。
    LanWatch,
}

impl EditFor {
    fn is_lan(self) -> bool {
        matches!(self, EditFor::LanClient | EditFor::LanWatch)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Menu {
    state: State,
    cursor: usize,
    shape: ShapeSel,
    /// サイドの希望（`with_seat`。渡さなければ「サイド」の項目を出さない）。
    seat: Option<SeatWish>,
    prev: u16,
    /// 確認の枠で「はい」と答えた後、メニューを閉じ終えたらゲームへ通すキャンセルの入力が残っているかどうか。
    pending_cancel: bool,
    /// 監視の処理のネットワークがまだ開いていない（最初の操作で開く。開く間は「準備しています」を出す。呼び手が毎tick設定する）。
    opening: bool,
    /// 「ルームマッチ」の項目（`with_room`。`On`の中身は入力の初めの値）。
    room: RoomItem,
    edit: RoomInput,
    edit_for: EditFor,
    edit_err: Option<RoomNameWhy>,
    /// 使えない文字を捨てた直後かどうか（入力の画面に`T_ROOM_INPUT_DROPPED`を出す。次に使える文字かEnter・Backspaceを受けると消える）。
    edit_dropped: bool,
    /// Enterの文字（`WM_CHAR`の0x0D）を決定として読んでよいかどうか。
    /// 入力を開いたときはfalse。ゲームのワードの決定のビット（`DECIDE_BITS`）が0のtickを1回見たらtrueにする（決定したEnterを離したのを見てから）。
    /// 「ルームマッチ」を決定したEnterの文字が遅れて届くのも、押したままのキーの自動繰り返しの文字も、そのEnterが押されている間に来る。
    /// そこでtickの数の猶予でなく、離したことを1つの条件にして両方を塞ぐ。
    /// 文字そのもの（Enter以外）はarmedでなくても受ける。
    enter_armed: bool,
    /// ウィンドウから文字を受ける仕組みが使えない（呼び手が設定する。入力の画面に断りの行を出す）。
    text_unavailable: bool,
    /// 入力から戻った後はゲームのワードが全部離れるまで押下を読まない。
    /// 決定したEnterのワードの立ち上がりが遅れて届き、戻った先の項目「ルームマッチ」をもう一度決定してしまうのを避けるため。
    /// 数は待ったtick（`CLOSE_MAX_TICKS`で切る）。
    quiet: Option<u32>,
    /// 今のプレイヤー名（`with_player_name`。`None`なら「名前」の項目を出さない）。
    /// 打てない文字があれば`?`に直した表示用の形（`NameBuf::lossy`）。
    /// 決定すると今決定した名前へ替わる。
    name: Option<NameBuf>,
    name_edit: NameInput,
    name_err: Option<NameWhy>,
    /// LANのホストのアドレスの入力（初めの値は`lan_addr`。決定するたびに今決定したアドレスへ替わる）。
    lan_addr: AddrBuf,
    addr_edit: AddrInput,
    addr_err: Option<AddrWhy>,
    /// 自分のPCのVPNのネットワーク。打ったアドレスがこの中ならLANのアドレスとして受ける（呼び手が入力の間に設定する）。
    vpn: VpnSet,
    /// 画面の言語（呼び手が`with_lang`で渡す。「言語」の行で替えると自分で更新して`Cmd::Lang`を返す）。
    lang: Lang,
    /// 開いた直後でカーソルをまだ初めの項目（`last`があればその項目。無ければ先頭）へ合わせていない。
    home: bool,
    /// 入口のメニューで最後に決定した接続の項目（`Item::starts_link`）。次に開いたときのカーソルをここへ合わせる。起動中だけ覚える。
    last: Option<Item>,
    /// `home`のときカーソルを初めの項目でなく「設定」へ合わせる（プレイヤー名が既定のまま起動して最初に開いたときだけ）。
    land_on_settings: bool,
    /// 一度でも開いた（`open`を呼んだ）かどうか。
    opened_before: bool,
    /// カーソルが前のtickに指していた項目。ルーム名・名前・サイドの行が出入りしても同じ項目に残すために覚える。
    at: Option<Item>,
    /// 観戦の「ランダムマッチ」の一覧の画面のカーソル（行の中身で覚える。一覧が入れ替わっても別の行を選ばない）と表示の先頭の行の番号。
    watch_sel: WatchSel,
    watch_top: usize,
    /// ルーム名ごとの一覧を使うかどうか（`with_lobby`）。偽なら「ルームマッチ」の決定が`Cmd::Room` / `Cmd::Spectate`をすぐ返す。
    use_lobby: bool,
    /// 一覧の画面の状態。何のための一覧か・打ったルーム名・カーソル（行の中身で覚える）・表示の先頭の行。
    lobby_kind: LobbyKind,
    lobby_name: RoomBuf,
    lobby_sel: LobbySel,
    lobby_top: usize,
    /// 自分が一覧へ作って待っている割り当てのルーム（呼び手が`set_own_lobby`で渡す）。その待機中の行は灰色で選べない。
    own_lobby: Option<LobbyRoom>,
    /// 最初の一覧が届いたかどうか（対戦で最初の一覧が空なら画面を出さずに作る。入り直しで戻ったときは作らない）。
    lobby_seen: bool,
    /// 入室に失敗して戻った警告の行を出す（カーソルを動かすか画面を出たら消す）。
    lobby_gone: bool,
    /// LANの待機でアドレスが`LAN_VISIBLE`を越えるときの、カーソルが指しているアドレスの行（項目の並びの次に回る。`None`は項目側）と表示の先頭の行。
    lan_row: Option<usize>,
    lan_top: usize,
    /// iniの読めない行の注。ほかに状況の行が無い間だけ、メニューの下に出す。
    ini_notice: Option<IniNotice>,
    /// 見つかった新しいバージョン（呼び手が`set_update`で渡す）。メニューの一番下に知らせる。
    update: Found,
}

/// 一覧の画面のカーソルの位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchSel {
    /// 動かしていない。選べる最初の行（無ければ「もどる」）。
    Auto,
    /// この観戦用のルームの行（ハッシュで覚える）。
    Row([u8; 8]),
    Back,
}

/// ルーム名ごとの一覧が何のためか。観戦では「対戦を募集する」を出さず、待機中の行は選べない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LobbyKind {
    Play,
    Watch,
}

/// ルーム名ごとの一覧のカーソルの位置（行の中身で覚える。一覧が入れ替わっても別の行を選ばない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LobbySel {
    /// 動かしていない。選べる最初の行（無ければ「対戦を募集する」、それも無ければ「もどる」）。
    Auto,
    /// 待機中の行（割り当てのルームで覚える）。
    Wait(LobbyRoom),
    /// 試合中の行（観戦用のルームのハッシュで覚える）。
    Play([u8; 8]),
    Create,
    Back,
}

/// 一覧の画面に出す行の数（これを越える分はスクロールして上下の「ほか N 件」で知らせる）。
pub const WATCH_VISIBLE: usize = 8;
/// 一覧の1行の名前のフィールドの幅（文字）。越える名前は切って出す。
const WATCH_NAME_CELLS: usize = 12;
/// 観戦で試合中のペアが無い文に出すルーム名の文字数の上限（英語の文が枠の幅に収まる長さ）。
const LOBBY_NONE_NAME_MAX: usize = 22;

/// 項目の数の上限。入口のメニューは最大13（ランダムマッチ・ルームマッチ・ルーム名・観戦のランダムマッチ・観戦のルームマッチ・対戦コード作成・対戦コード入力・観戦コード入力・ホスト・クライアント・観戦・設定・もどる）。
/// 待ちの間は観戦・LAN・ルーム名が無く、代わりに「待機をやめる」が1つ加わる。
/// 設定の画面は最大6（プレイヤー名・サイド・同期方式・ディレイ・言語・もどる）。
/// 余裕を2つ足して15。
const ITEMS_MAX: usize = 15;

type Items = ([Item; ITEMS_MAX], usize);

/// メニューの行の数の上限（隙間の行も数える）。
/// 待ちの外のIdleで全部の項目が出る組み合わせが最大になる。内訳は見出し4・項目13・隙間4（見出しの前に中3・設定の前に小）・状況の前後の隙間2・状況3（貼った文字数・文2行）・キー 1 = 27。
/// 待ちの間は項目が最大7（ランダムマッチ・ルームマッチ・対戦コード作成・対戦コード入力・設定・待機をやめる・もどる）・見出し2・隙間2・状況5行・その前後の隙間2・キー 1 = 19 で届かない。設定の画面は最大14行。
/// 検査`every_menu_row_fits_the_box_and_the_screen`が数えて`tallest == MENU_ROWS`（27）で縛る。
/// 枠の高さ（隙間は行の高さより低い。見出しの前は中くらいの隙間が3か所。設定の前は小さく詰める）は同じ検査が画面の480画素と比べる。
pub const MENU_ROWS: usize = 27;
const STATUS_ROWS: usize = 5;

#[derive(Debug, Clone, Copy)]
pub struct MenuRows {
    pub lines: [LineBuf; MENU_ROWS],
    pub styles: [RowStyle; MENU_ROWS],
    pub len: usize,
}

impl MenuRows {
    pub fn new() -> MenuRows {
        MenuRows {
            lines: [LineBuf::new(); MENU_ROWS],
            styles: [RowStyle::Normal; MENU_ROWS],
            len: 0,
        }
    }

    fn next(&mut self, style: RowStyle) -> &mut LineBuf {
        let i = self.len.min(MENU_ROWS - 1);
        if self.len < MENU_ROWS {
            self.len += 1;
        }
        if let Some(s) = self.styles.get_mut(i) {
            *s = style;
        }
        self.lines[i].clear();
        &mut self.lines[i]
    }
}

impl Default for MenuRows {
    fn default() -> Self {
        MenuRows::new()
    }
}

impl Menu {
    /// `ini`はiniの形（メニューの「同期方式」「ディレイ」の初めの値）。
    pub fn new(ini: Shape) -> Menu {
        Menu {
            state: State::Closed,
            cursor: 0,
            shape: ShapeSel::from_ini(ini),
            seat: None,
            prev: 0,
            pending_cancel: false,
            opening: false,
            room: RoomItem::Off,
            edit: RoomInput::default(),
            edit_for: EditFor::Wait,
            edit_err: None,
            edit_dropped: false,
            enter_armed: false,
            text_unavailable: false,
            quiet: None,
            name: None,
            name_edit: NameInput::default(),
            name_err: None,
            lan_addr: AddrBuf::new(),
            addr_edit: AddrInput::default(),
            addr_err: None,
            vpn: VpnSet::NONE,
            lang: Lang::default(),
            home: false,
            land_on_settings: false,
            opened_before: false,
            last: None,
            at: None,
            watch_sel: WatchSel::Auto,
            watch_top: 0,
            use_lobby: false,
            lobby_kind: LobbyKind::Play,
            lobby_name: RoomBuf::new(),
            lobby_sel: LobbySel::Auto,
            lobby_top: 0,
            own_lobby: None,
            lobby_seen: false,
            lobby_gone: false,
            lan_row: None,
            lan_top: 0,
            ini_notice: None,
            update: Found::None,
        }
    }

    pub fn set_update(&mut self, found: Found) {
        self.update = found;
    }

    /// 自分が一覧へ作って待っている割り当てのルームを渡す（待っていなければ`None`）。一覧の画面の間は毎tick渡す。
    pub fn set_own_lobby(&mut self, room: Option<LobbyRoom>) {
        self.own_lobby = room;
    }

    pub fn with_ini_notice(mut self, notice: Option<IniNotice>) -> Menu {
        self.ini_notice = notice;
        self
    }

    pub fn with_lang(mut self, lang: Lang) -> Menu {
        self.lang = lang;
        self
    }

    /// LANのホストのアドレスの入力の初めの値（前回打ったアドレス。iniの`lan_host`）。
    pub fn with_lan_addr(mut self, addr: AddrBuf) -> Menu {
        self.lan_addr = addr;
        self
    }

    /// 自分のPCのVPNのネットワークを設定する（打ったアドレスを受けるかどうかの判定が使う）。
    pub fn set_vpn(&mut self, vpn: VpnSet) {
        self.vpn = vpn;
    }

    /// LANのホストのアドレスの入力の間かどうか（呼び手がこの間だけVPNのネットワークを取得して`set_vpn`に渡す）。
    pub fn wants_lan_addr(&self) -> bool {
        self.state == State::RoomName && self.edit_for.is_lan()
    }

    pub fn lang(&self) -> Lang {
        self.lang
    }

    pub fn with_seat(mut self, wish: SeatWish) -> Menu {
        self.seat = Some(wish);
        self
    }

    pub fn seat(&self) -> Option<SeatWish> {
        self.seat
    }

    pub fn with_player_name(mut self, name: NameBuf) -> Menu {
        self.name = Some(name);
        self
    }

    pub fn with_room(mut self, room: RoomItem) -> Menu {
        self.room = room;
        self
    }

    /// ルーム名ごとの一覧を使う。偽（初期値）ならルーム名を決定するとすぐ`Cmd::Room` / `Cmd::Spectate`を返す。
    pub fn with_lobby(mut self, on: bool) -> Menu {
        self.use_lobby = on;
        self
    }

    pub fn set_text_available(&mut self, ok: bool) {
        self.text_unavailable = !ok;
    }

    /// ルーム名の入力の間かどうか（呼び手がこれを見てウィンドウから文字を貯めるゲートを開け閉めする）。
    pub fn wants_text(&self) -> bool {
        self.state == State::RoomName
    }

    fn room_initial(&self) -> RoomBuf {
        match self.room {
            RoomItem::On(b) => b,
            RoomItem::Off => RoomBuf::new(),
        }
    }

    fn begin_room_input(&mut self, for_: EditFor) {
        self.state = State::RoomName;
        self.edit_for = for_;
        self.edit = RoomInput::new(self.room_initial());
        self.edit_err = None;
        self.edit_dropped = false;
        self.enter_armed = false;
    }

    /// 「ルームマッチ」を決定した。
    /// ルーム名が決まっていれば（設定の「ルーム名」・iniの`room`）その名で始まる指示を返す。
    /// 空か文字の決まりの外ならルーム名の入力の画面へ入る（入力で決定するとそのまま始まる）。
    fn start_room(&mut self, for_: EditFor) -> Option<Cmd> {
        match self.room {
            RoomItem::On(name) if name.parse().is_ok() => match for_ {
                EditFor::Wait | EditFor::Spectate if self.use_lobby => {
                    self.begin_lobby(for_, name);
                    None
                }
                EditFor::Spectate => Some(Cmd::Spectate(name)),
                EditFor::Wait
                | EditFor::Name
                | EditFor::RoomSet
                | EditFor::LanClient
                | EditFor::LanWatch => Some(Cmd::Room(name)),
            },
            RoomItem::On(_) | RoomItem::Off => {
                self.begin_room_input(for_);
                None
            }
        }
    }

    /// LANのホストのアドレスの入力へ入る（初めの値は前回打ったアドレス）。
    fn begin_addr_input(&mut self, for_: EditFor) {
        self.state = State::RoomName;
        self.edit_for = for_;
        self.addr_edit = AddrInput::new(self.lan_addr);
        self.addr_err = None;
        self.edit_dropped = false;
        self.enter_armed = false;
    }

    fn begin_name_input(&mut self) {
        self.state = State::RoomName;
        self.edit_for = EditFor::Name;
        let now = self.name.unwrap_or_default();
        self.name_edit = NameInput::new(if now.is_editable() {
            now
        } else {
            NameBuf::new()
        });
        self.name_err = None;
        self.edit_dropped = false;
        self.enter_armed = false;
    }

    /// 入力を終えて入った画面へ戻る（プレイヤー名は「設定」の画面から入り、ほかは入口のメニューから入る）。
    fn end_room_input(&mut self) {
        self.state = if self.edit_for == EditFor::Name {
            State::Settings
        } else {
            State::Open
        };
        self.quiet = Some(0);
    }

    fn enter_settings(&mut self) {
        self.state = State::Settings;
        self.home = true;
        self.land_on_settings = false;
        self.at = None;
        self.cursor = 0;
    }

    /// 「設定」の画面から入口のメニューへ戻る。カーソルは「設定」の行に合わせる。
    fn leave_settings(&mut self) {
        self.state = State::Open;
        self.home = false;
        self.at = Some(Item::Settings);
    }

    /// プレイヤー名が既定のまま（未決定）かどうか。名前の項目を出さない呼び手（`with_player_name`なし）は決める場所が無いので偽。
    fn name_is_default(&self) -> bool {
        self.name.is_some_and(|n| n.is_default())
    }

    /// 確認の枠を開く（接続した後に難易度の画面より前へ戻ろうとしたキャンセルの入力を飲み込んだとき）。
    /// 初めの項目は「いいえ」（間違えて決定しても何も起きない側）。
    /// `held`は開くtickのワード。
    pub fn open_confirm(&mut self, held: u16) {
        self.state = State::Confirm;
        self.cursor = 1;
        self.prev = held;
        self.pending_cancel = false;
    }

    pub fn is_confirm(&self) -> bool {
        self.state == State::Confirm
    }

    pub fn has_pending_cancel(&self) -> bool {
        self.pending_cancel
    }

    pub fn take_pending_cancel(&mut self) -> bool {
        core::mem::take(&mut self.pending_cancel)
    }

    pub fn set_opening(&mut self, on: bool) {
        self.opening = on;
    }

    /// 入口（`ui_entry::leaks`）で呼ぶ。`held`はそのときの自分のワード（押したままのキーを押した瞬間と読まない）。
    pub fn open(&mut self, held: u16) {
        self.state = State::Open;
        self.cursor = 0;
        self.home = true;
        self.land_on_settings = !self.opened_before && self.name_is_default();
        self.opened_before = true;
        self.at = None;
        self.prev = held;
        self.pending_cancel = false;
        self.quiet = None;
        self.lan_row = None;
        self.lan_top = 0;
    }

    pub fn is_active(&self) -> bool {
        self.state != State::Closed
    }

    /// 入口のメニューが開いているかどうか（閉じ始め・確認の枠は含まない）。接続した瞬間にこれが真の側は「妖怪 対 妖怪」を選んだものとして待つ。
    pub fn is_open(&self) -> bool {
        matches!(
            self.state,
            State::Open | State::Settings | State::RoomName | State::WatchList | State::Lobby
        )
    }

    /// 観戦の「ランダムマッチ」の一覧の画面かどうか。
    /// 呼び手はこれが真の間だけ一覧の接続を持つ（偽になったら閉じる）。毎tickの一覧を`tick_with` / `render_with`へ渡す。
    pub fn wants_watch_list(&self) -> bool {
        self.state == State::WatchList
    }

    fn begin_watch_list(&mut self) {
        self.state = State::WatchList;
        self.watch_sel = WatchSel::Auto;
        self.watch_top = 0;
    }

    /// 一覧の画面のカーソルの位置（0..行数。行数と同じ値は「もどる」）と表示の先頭の行。
    /// 副作用なし（`tick`が結果を覚え`render`が同じ値を使う）。
    fn watch_view(&self, rows: &[WatchRow]) -> (usize, usize) {
        let n = rows.len();
        let cursor = match self.watch_sel {
            WatchSel::Back => n,
            WatchSel::Row(h) => rows
                .iter()
                .position(|r| r.hash == h)
                .unwrap_or_else(|| watch_first_selectable(rows)),
            WatchSel::Auto => watch_first_selectable(rows),
        };
        let last_top = n.saturating_sub(WATCH_VISIBLE);
        let mut top = self.watch_top.min(last_top);
        if cursor == n {
            // 「もどる」は最後の行の下。最後の行が見える位置まで送る。
            top = last_top;
        } else if cursor < top {
            top = cursor;
        } else if cursor >= top + WATCH_VISIBLE {
            top = cursor + 1 - WATCH_VISIBLE;
        }
        (cursor, top)
    }

    /// 一覧の画面の行を作る。題・（8行を越えるときだけ）上の「ほか N 件」・行・下の「ほか N 件」・「もどる」・キーの行。
    /// 8行を越える一覧は上下の行を空の行でも残す。スクロールしても枠の高さが変わらないようにするため。
    fn render_watch_list(&self, rows: &mut MenuRows, watch: &WatchSnapshot) {
        let lang = self.lang;
        let list = watch.rows();
        let n = list.len();
        let (cursor, top) = self.watch_view(list);
        rows.next(RowStyle::Title)
            .push_str(T_SPECTATE.get(lang))
            .push_str(T_WATCH_DASH.get(lang))
            .push_str(T_RANDOM.get(lang));
        if n == 0 {
            match watch.status {
                ListStatus::Loading => {
                    rows.next(RowStyle::Hint)
                        .push_str("  ")
                        .push_str(T_WATCH_LOADING.get(lang));
                }
                ListStatus::Ready => {
                    rows.next(RowStyle::Hint)
                        .push_str("  ")
                        .push_str(T_WATCH_EMPTY.get(lang));
                }
                ListStatus::Failed => {
                    rows.next(RowStyle::Warn)
                        .push_str("  ")
                        .push_str(T_WATCH_FAILED.get(lang));
                }
            }
        } else {
            let scroll = n > WATCH_VISIBLE;
            let more = |line: &mut LineBuf, open: Tx, count: usize| {
                push_more(line, lang, open, count);
            };
            if scroll {
                more(rows.next(RowStyle::Hint), T_WATCH_MORE_UP, top);
            }
            for (i, r) in list.iter().enumerate().skip(top).take(WATCH_VISIBLE) {
                let sel = i == cursor;
                let style = if sel {
                    RowStyle::Selected
                } else if r.is_full() {
                    RowStyle::Hint
                } else {
                    RowStyle::Normal
                };
                let line = rows.next(style);
                line.push_str(if sel { "> " } else { "  " });
                watch_row_text(line, r, lang);
            }
            if scroll {
                let below = n.saturating_sub(top + WATCH_VISIBLE);
                more(rows.next(RowStyle::Hint), T_WATCH_MORE_DOWN, below);
            }
        }
        rows.next(RowStyle::GapMedium);
        let back = cursor == n;
        rows.next(if back {
            RowStyle::Selected
        } else {
            RowStyle::Normal
        })
        .push_str(if back { "> " } else { "  " })
        .push_str(T_BACK.get(lang));
        rows.next(RowStyle::GapMedium);
        rows.next(RowStyle::Hint).push_str(T_KEYS_WATCH.get(lang));
    }

    /// 一覧の画面を1 tick進める。↑↓ は選べる行（満員でない行と「もどる」）だけを回る。
    fn tick_watch_list(&mut self, pressed: u16, rows: &[WatchRow], out: &mut TickOut) {
        let n = rows.len();
        let (cursor, top) = self.watch_view(rows);
        self.watch_top = top;
        // 動かしていない間は一覧が変わっても「選べる最初の行」を指し続ける。動かしたら行の中身で覚える。
        let sel_of = |idx: usize| match rows.get(idx) {
            Some(r) => WatchSel::Row(r.hash),
            None => WatchSel::Back,
        };
        if pressed & CANCEL_BITS != 0 {
            self.state = State::Open;
            return;
        }
        let step = |from: usize, forward: bool| {
            let mut i = from;
            for _ in 0..=n {
                i = if forward {
                    (i + 1) % (n + 1)
                } else {
                    (i + n) % (n + 1)
                };
                if rows.get(i).is_none_or(|r| !r.is_full()) {
                    return i;
                }
            }
            n
        };
        if pressed & keys::UP != 0 {
            let to = step(cursor, false);
            self.watch_sel = sel_of(to);
            self.watch_top = self.watch_view(rows).1;
        } else if pressed & keys::DOWN != 0 {
            let to = step(cursor, true);
            self.watch_sel = sel_of(to);
            self.watch_top = self.watch_view(rows).1;
        } else if pressed & DECIDE_BITS != 0 {
            match rows.get(cursor) {
                // 満員の行は選べない（満員になった行の上にカーソルが残っていても何も起きない）。
                Some(r) if r.is_full() => {}
                Some(r) => {
                    out.cmd = Some(Cmd::SpectateListed(*r));
                    self.state = State::Open;
                }
                None => self.state = State::Open,
            }
        }
    }

    /// ルーム名ごとの一覧の画面かどうか。
    /// 呼び手はこれが`Some`の間だけそのルーム名の一覧の接続を持つ（`None`になったら閉じる）。毎tickの一覧を`tick_with` / `render_with`へ渡す。
    pub fn wants_lobby(&self) -> Option<(RoomBuf, LobbyKind)> {
        (self.state == State::Lobby).then_some((self.lobby_name, self.lobby_kind))
    }

    /// 入室に失敗した（選んだ相手が先に別の人と入った・自分がhostになった）ときに一覧の画面へ戻す。
    /// 画面の上に警告の1行を出す（カーソルを動かすか画面を出たら消える）。打ったルーム名はメニューが覚えている。
    /// 一覧の画面から`Cmd::LobbyJoin`を出した後（入口のメニューが開いている間）だけ効く。
    pub fn return_to_lobby(&mut self) {
        if self.state == State::Open && self.use_lobby && !self.lobby_name.is_empty() {
            self.state = State::Lobby;
            self.lobby_seen = true;
            self.lobby_gone = true;
        }
    }

    fn begin_lobby(&mut self, for_: EditFor, name: RoomBuf) {
        self.state = State::Lobby;
        self.lobby_kind = if for_ == EditFor::Spectate {
            LobbyKind::Watch
        } else {
            LobbyKind::Play
        };
        self.lobby_name = name;
        self.lobby_sel = LobbySel::Auto;
        self.lobby_top = 0;
        self.lobby_seen = false;
        self.lobby_gone = false;
        // 決定したEnterのワードが遅れて届いて最初の行を決定しないよう全部離れるまで押下を読まない。
        self.quiet = Some(0);
    }

    fn leave_lobby(&mut self) {
        self.state = State::Open;
        self.lobby_gone = false;
    }

    /// 一覧の画面に出す行。読み込み中・失敗の間と観戦で試合中のペアが無い間は空（観戦では待機中の行だけを出さない）。
    fn lobby_shown<'a>(&self, snap: &'a LobbySnapshot) -> &'a [LobbyRow] {
        let rows = snap.rows();
        let any_play = rows.iter().any(|r| matches!(r, LobbyRow::Play(_)));
        if snap.status != ListStatus::Ready || (self.lobby_kind == LobbyKind::Watch && !any_play) {
            &[]
        } else {
            rows
        }
    }

    /// 「対戦を募集する」を出すかどうか（対戦で一覧が届いている間だけ）。
    fn lobby_has_create(&self, snap: &LobbySnapshot) -> bool {
        self.lobby_kind == LobbyKind::Play && snap.status == ListStatus::Ready
    }

    /// 一覧の画面のカーソルの位置（行 → 「対戦を募集する」 → 「もどる」の順の番号）と表示の先頭の行。
    /// 副作用なし（`tick`が結果を覚え`render`が同じ値を使う）。
    fn lobby_view(&self, snap: &LobbySnapshot) -> LobbyView {
        let rows = self.lobby_shown(snap);
        let n = rows.len();
        let create = self.lobby_has_create(snap);
        let back = n + usize::from(create);
        let first = rows
            .iter()
            .position(|r| lobby_row_ok(self.lobby_kind, self.own_lobby, r))
            .unwrap_or(if create { n } else { back });
        let cursor = match self.lobby_sel {
            LobbySel::Auto => first,
            LobbySel::Back => back,
            LobbySel::Create if create => n,
            LobbySel::Create => first,
            LobbySel::Wait(room) => rows
                .iter()
                .position(|r| matches!(r, LobbyRow::Wait(w) if w.room == room))
                .unwrap_or(first),
            LobbySel::Play(h) => rows
                .iter()
                .position(|r| matches!(r, LobbyRow::Play(p) if p.row.hash == h))
                .unwrap_or(first),
        };
        let last_top = n.saturating_sub(WATCH_VISIBLE);
        let mut top = self.lobby_top.min(last_top);
        if cursor >= n {
            // 「対戦を募集する」「もどる」は最後の行の下。最後の行が見える位置まで送る。
            top = last_top;
        } else if cursor < top {
            top = cursor;
        } else if cursor >= top + WATCH_VISIBLE {
            top = cursor + 1 - WATCH_VISIBLE;
        }
        LobbyView {
            cursor,
            top,
            n,
            create,
        }
    }

    /// 一覧の画面の行を作る。題・警告・（8行を越えるときだけ）上の「ほか N 件」・行・下の「ほか N 件」・「対戦を募集する」・「もどる」・キーの行。
    /// 8行を越える一覧は上下の行を空の行でも残す（スクロールしても枠の高さが変わらない）。
    fn render_lobby(&self, rows: &mut MenuRows, snap: &LobbySnapshot) {
        let lang = self.lang;
        let list = self.lobby_shown(snap);
        let v = self.lobby_view(snap);
        let title = rows.next(RowStyle::Title);
        if self.lobby_kind == LobbyKind::Watch {
            title
                .push_str(T_SPECTATE.get(lang))
                .push_str(T_WATCH_DASH.get(lang));
        }
        title
            .push_str(T_ROOM.get(lang))
            .push_str(T_WATCH_DASH.get(lang))
            .push_str(self.lobby_name.as_str());
        if self.lobby_gone {
            rows.next(RowStyle::Warn)
                .push_str("  ")
                .push_str(T_LOBBY_GONE.get(lang));
        }
        if v.n == 0 {
            match snap.status {
                ListStatus::Loading => {
                    rows.next(RowStyle::Hint)
                        .push_str("  ")
                        .push_str(T_WATCH_LOADING.get(lang));
                }
                ListStatus::Failed => {
                    rows.next(RowStyle::Warn)
                        .push_str("  ")
                        .push_str(T_WATCH_FAILED.get(lang));
                }
                ListStatus::Ready if self.lobby_kind == LobbyKind::Watch => {
                    // 英語の文は32文字の名前だと枠に収まらないので長い名前は切る（ルーム名はASCIIだけ）。
                    let name = self.lobby_name.as_str();
                    let shown = name.get(..LOBBY_NONE_NAME_MAX).unwrap_or(name);
                    let line = rows.next(RowStyle::Hint);
                    line.push_str("  ")
                        .push_str(T_LOBBY_NONE_OPEN.get(lang))
                        .push_str(shown);
                    if shown.len() < name.len() {
                        line.push_str("...");
                    }
                    line.push_str(T_LOBBY_NONE_CLOSE.get(lang));
                }
                ListStatus::Ready => {}
            }
        } else {
            let scroll = v.n > WATCH_VISIBLE;
            if scroll {
                push_more(rows.next(RowStyle::Hint), lang, T_WATCH_MORE_UP, v.top);
            }
            for (i, r) in list.iter().enumerate().skip(v.top).take(WATCH_VISIBLE) {
                let sel = i == v.cursor;
                let style = if sel {
                    RowStyle::Selected
                } else if lobby_row_ok(self.lobby_kind, self.own_lobby, r) {
                    RowStyle::Normal
                } else {
                    RowStyle::Hint
                };
                let line = rows.next(style);
                line.push_str(if sel { "> " } else { "  " });
                lobby_row_text(line, r, lang);
            }
            if scroll {
                let below = v.n.saturating_sub(v.top + WATCH_VISIBLE);
                push_more(rows.next(RowStyle::Hint), lang, T_WATCH_MORE_DOWN, below);
            }
        }
        rows.next(RowStyle::GapMedium);
        if v.create {
            let sel = v.cursor == v.n;
            rows.next(if sel {
                RowStyle::Selected
            } else {
                RowStyle::Normal
            })
            .push_str(if sel { "> " } else { "  " })
            .push_str(T_LOBBY_CREATE.get(lang));
        }
        let back = v.cursor == v.n + usize::from(v.create);
        rows.next(if back {
            RowStyle::Selected
        } else {
            RowStyle::Normal
        })
        .push_str(if back { "> " } else { "  " })
        .push_str(T_BACK.get(lang));
        rows.next(RowStyle::GapMedium);
        let keys = match list.get(v.cursor) {
            Some(LobbyRow::Wait(_)) => T_KEYS_LOBBY_JOIN,
            Some(LobbyRow::Play(_)) => T_KEYS_WATCH,
            None if v.create && v.cursor == v.n => T_KEYS_LOBBY_CREATE,
            None => T_KEYS_LOBBY_BACK,
        };
        rows.next(RowStyle::Hint).push_str(keys.get(lang));
    }

    /// 一覧の画面を1 tick進める。↑↓ は選べる行（待機中の行は対戦のとき（自分が待っている行を除く）・試合中の行は観戦を許可していて満員でないとき）と「対戦を募集する」「もどる」だけを回る。
    fn tick_lobby(&mut self, pressed: u16, snap: &LobbySnapshot, out: &mut TickOut) {
        // 対戦で最初の一覧が空なら画面を出さずに作る。
        if !self.lobby_seen && snap.status == ListStatus::Ready {
            self.lobby_seen = true;
            if self.lobby_kind == LobbyKind::Play && snap.is_empty() {
                out.cmd = Some(Cmd::LobbyCreate(self.lobby_name));
                self.leave_lobby();
                return;
            }
        }
        let rows = self.lobby_shown(snap);
        let v = self.lobby_view(snap);
        self.lobby_top = v.top;
        if pressed & CANCEL_BITS != 0 {
            self.leave_lobby();
            return;
        }
        let kind = self.lobby_kind;
        let own = self.own_lobby;
        let total = v.n + usize::from(v.create) + 1;
        // 動かしていない間は一覧が変わっても「選べる最初の行」を指し続ける。動かしたら行の中身で覚える。
        let sel_of = |idx: usize| match rows.get(idx) {
            Some(LobbyRow::Wait(w)) => LobbySel::Wait(w.room),
            Some(LobbyRow::Play(p)) => LobbySel::Play(p.row.hash),
            None if v.create && idx == v.n => LobbySel::Create,
            None => LobbySel::Back,
        };
        let step = |from: usize, forward: bool| {
            let mut i = from;
            for _ in 0..total {
                i = if forward {
                    (i + 1) % total
                } else {
                    (i + total - 1) % total
                };
                if rows.get(i).is_none_or(|r| lobby_row_ok(kind, own, r)) {
                    return i;
                }
            }
            total - 1
        };
        if pressed & (keys::UP | keys::DOWN) != 0 {
            self.lobby_gone = false;
            // 同時に押したら ↑ が勝つ（観戦の一覧と同じ）。
            let to = step(v.cursor, pressed & keys::UP == 0);
            self.lobby_sel = sel_of(to);
            self.lobby_top = self.lobby_view(snap).top;
        } else if pressed & DECIDE_BITS != 0 {
            match rows.get(v.cursor) {
                // 選べない行は決定しても何も起きない（選んだ後に満員になった行の上にカーソルが残っている場合）。
                Some(r) if !lobby_row_ok(kind, own, r) => {}
                Some(LobbyRow::Wait(w)) => {
                    out.cmd = Some(Cmd::LobbyJoin(self.lobby_name, w.room));
                    self.leave_lobby();
                }
                Some(LobbyRow::Play(p)) => {
                    out.cmd = Some(Cmd::SpectateListed(p.row));
                    self.leave_lobby();
                }
                None if v.create && v.cursor == v.n => {
                    out.cmd = Some(Cmd::LobbyCreate(self.lobby_name));
                    self.leave_lobby();
                }
                None => self.leave_lobby(),
            }
        }
    }

    pub fn shape(&self) -> ShapeSel {
        self.shape
    }

    /// 遅延の初めの値をautoにする（iniの`delay = auto`か書いていない）。
    /// メニューで変えたことにはしない（監視の処理へ指示は出さない。名乗る形はiniのまま）。
    pub fn with_start_auto(mut self, auto: bool) -> Menu {
        if auto {
            self.shape.delay = DelayChoice::Auto;
        }
        self
    }

    pub fn reset(&mut self) {
        self.state = State::Closed;
        self.pending_cancel = false;
        self.quiet = None;
    }

    fn items(&self, conn: Conn, state: CodeState) -> Items {
        let mut v = [Item::Back; ITEMS_MAX];
        if conn != Conn::Waiting {
            return (v, 1);
        }
        let mut n = 0;
        let mut push = |it: Item| {
            if let Some(s) = v.get_mut(n) {
                *s = it;
                n += 1;
            }
        };
        // プレイヤー名・サイドは何も待っていない間だけ（待ちの中に変えてもその待ちには効かない）。ネットワークを開いている最中も出さない。
        let idle = state == CodeState::Idle && !self.opening;
        // 「設定」の画面。並びは プレイヤー名・サイド・同期方式・ディレイ・言語・もどる。待ちの間も開ける。
        if self.state == State::Settings {
            if self.name.is_some() && idle {
                push(Item::Name);
            }
            if self.seat.is_some() && idle {
                push(Item::Seat);
            }
            push(Item::Format);
            push(Item::Delay);
            push(Item::Lang);
            push(Item::Back);
            return (v, n);
        }
        // LANの待ち・接続の途中は「設定」「待機をやめる」「もどる」だけ（待ちを動かしたまま別の経路を始める半端な状態を作らない）。
        if state.is_lan() {
            push(Item::Settings);
            push(Item::Cancel);
            push(Item::Back);
            return (v, n);
        }
        // 観戦の待ちの間は「観戦をやめる」だけ（作る・貼る・ルームで待つ・対戦の形は観戦者のセッションでは使えない）。
        if state.is_spectate_busy() {
            push(Item::SpectateCancel);
            return (v, n);
        }
        if state == CodeState::SpectateIdle {
            if self.room != RoomItem::Off {
                push(Item::SpectateRandom);
                push(Item::Spectate);
            }
            push(Item::SpectateCode);
            push(Item::LanWatch);
            push(Item::Back);
            return (v, n);
        }
        // 対戦の「ランダムマッチ」「ルームマッチ」と観戦の「ルームマッチ」はiniに`room_server`があるときだけ。対戦の2つは待っている間も出すので選び直せる。
        // 観戦・LANは何かを待っている間は出さない。項目が増えて枠が480画素の画面を越えるのを避けるためと、待ちを動かしたまま観戦者のセッションへ替わる半端な状態を作らないため。
        // ルーム名の行は対戦の「ルームマッチ」の下。何も待っていない間だけ。
        if self.room != RoomItem::Off {
            push(Item::Random);
            push(Item::Room);
            if idle {
                push(Item::RoomName);
            }
            if state == CodeState::Idle {
                push(Item::SpectateRandom);
                push(Item::Spectate);
            }
        }
        push(Item::Create);
        push(Item::Paste);
        // 観戦コードとLANはルームサーバーを使わない（サーバーに接続できないときの代わりの手段）ので`room_server`が無くても出す。
        if state == CodeState::Idle {
            push(Item::SpectateCode);
        }
        // LANはネットワークを開いている最中は出さない（LANの接続は自分でネットワークを開くので開き終えるのを待つ）。
        if idle {
            push(Item::LanHost);
            push(Item::LanClient);
            push(Item::LanWatch);
        }
        push(Item::Settings);
        if state != CodeState::Idle {
            push(Item::Cancel);
        }
        push(Item::Back);
        (v, n)
    }

    /// 今の項目の並びに合わせたカーソルの位置。開いた直後は前回決定した接続の項目へ合わせる（プレイヤー名が既定のまま最初に開いたときだけ「設定」）。
    /// その項目が並びに無ければ先頭。
    /// 行が出入りしたときは前に指していた項目の今の位置へ動かして同じ項目に残す（その項目が消えたら元の位置の近く）。
    fn settled_cursor(&self, items: &Items) -> usize {
        let (list, n) = items;
        let last = n.saturating_sub(1);
        if self.home {
            let want = if self.land_on_settings {
                Some(Item::Settings)
            } else {
                self.last
            };
            return want
                .and_then(|w| list.iter().take(*n).position(|&it| it == w))
                .unwrap_or(0);
        }
        if let Some(at) = self.at
            && let Some(i) = list.iter().take(*n).position(|&it| it == at)
        {
            return i;
        }
        self.cursor.min(last)
    }

    /// 一覧の無い呼び手（一覧の画面を開く項目を使わない検査）用。
    pub fn tick(&mut self, i: &TickIn) -> TickOut {
        self.tick_with(i, &WatchSnapshot::EMPTY, &LobbySnapshot::EMPTY)
    }

    /// 全部の押下を無視する猶予（`quiet`）が続いていれば0、終わっていれば`pressed`をそのまま返す。
    fn take_quiet(&mut self, word: u16, pressed: u16) -> u16 {
        match self.quiet {
            Some(n) => {
                self.quiet = if word == 0 || n >= CLOSE_MAX_TICKS {
                    None
                } else {
                    Some(n + 1)
                };
                0
            }
            None => pressed,
        }
    }

    /// `watch`は観戦の「ランダムマッチ」の一覧・`lobby`はルーム名ごとの一覧（それぞれの一覧の画面の間だけ読む）。
    pub fn tick_with(
        &mut self,
        i: &TickIn,
        watch: &WatchSnapshot,
        lobby: &LobbySnapshot,
    ) -> TickOut {
        let word = i.word;
        let pressed = word & !self.prev;
        self.prev = word;
        match self.state {
            State::Closed => TickOut::default(),
            State::Lobby => {
                let mut out = TickOut {
                    cmd: None,
                    hold_game: true,
                    answer: None,
                };
                if i.conn.is_linked() {
                    self.state = State::Closing(0);
                    return out;
                }
                let pressed = self.take_quiet(word, pressed);
                self.tick_lobby(pressed, lobby, &mut out);
                out
            }
            State::WatchList => {
                let mut out = TickOut {
                    cmd: None,
                    hold_game: true,
                    answer: None,
                };
                if i.conn.is_linked() {
                    self.state = State::Closing(0);
                    return out;
                }
                self.tick_watch_list(pressed, watch.rows(), &mut out);
                out
            }
            State::Closing(n) => {
                self.state = if word == 0 || n >= CLOSE_MAX_TICKS {
                    State::Closed
                } else {
                    State::Closing(n + 1)
                };
                TickOut {
                    cmd: None,
                    hold_game: true,
                    answer: None,
                }
            }
            State::Confirm => {
                let mut out = TickOut {
                    cmd: None,
                    hold_game: true,
                    answer: None,
                };
                if !i.conn.is_linked() {
                    self.state = State::Closing(0);
                    return out;
                }
                if pressed & CANCEL_BITS != 0 {
                    out.answer = Some(Answer::Stay);
                    self.state = State::Closing(0);
                } else if pressed & (keys::UP | keys::DOWN) != 0 {
                    self.cursor = usize::from(self.cursor == 0);
                } else if pressed & DECIDE_BITS != 0 {
                    if self.cursor == 0 {
                        out.answer = Some(Answer::Leave);
                        self.pending_cancel = true;
                    } else {
                        out.answer = Some(Answer::Stay);
                    }
                    self.state = State::Closing(0);
                }
                out
            }
            State::RoomName => {
                let mut out = TickOut {
                    cmd: None,
                    hold_game: true,
                    answer: None,
                };
                if i.conn.is_linked() {
                    self.state = State::Closing(0);
                    return out;
                }
                // やめる（Esc。パッドのEscのボタンも同じワード）。Z・Xは文字なので決定にもキャンセルにもしない。
                // 文字（`i.text`）より先に見る。同じtickにEscと文字が来ても「やめる」が勝つ。
                if pressed & keys::ESC != 0 {
                    self.end_room_input();
                    return out;
                }
                // このtickの文字は前のtickまでに離したのを見たEnterだけを決定にする（離したtickに届く文字は押している間に生まれた文字の最後の1つかもしれない）。
                let armed = self.enter_armed;
                if word & DECIDE_BITS == 0 {
                    self.enter_armed = true;
                }
                for &unit in i.text.as_slice() {
                    let edit = match self.edit_for {
                        EditFor::Name => self.name_edit.feed(unit),
                        EditFor::LanClient | EditFor::LanWatch => self.addr_edit.feed(unit),
                        EditFor::Wait | EditFor::Spectate | EditFor::RoomSet => {
                            self.edit.feed(unit)
                        }
                    };
                    // 使えない文字の通知は次に何か受けたら消す。同じtickの中は後に来たものが勝つ。
                    self.edit_dropped = edit == Edit::Rejected;
                    match edit {
                        Edit::Nothing | Edit::Rejected => {}
                        Edit::Changed => {
                            self.edit_err = None;
                            self.name_err = None;
                            self.addr_err = None;
                        }
                        Edit::Enter if self.edit_for.is_lan() => {
                            if !armed {
                                continue;
                            }
                            match self.addr_edit.text().parse_with(&self.vpn) {
                                Ok(addr) => {
                                    // 次に打つときの初めの値は今決定したアドレス（iniの値より新しい）。
                                    self.lan_addr = addr.to_buf();
                                    out.cmd = Some(if self.edit_for == EditFor::LanClient {
                                        Cmd::LanClient(addr)
                                    } else {
                                        Cmd::LanWatch(addr)
                                    });
                                    self.end_room_input();
                                    return out;
                                }
                                Err(e) => self.addr_err = Some(e),
                            }
                        }
                        Edit::Enter if self.edit_for == EditFor::Name => {
                            if !armed {
                                continue;
                            }
                            match self.name_edit.text().parse() {
                                Ok(n) => {
                                    self.name = Some(n);
                                    out.cmd = Some(Cmd::Name(n));
                                    self.end_room_input();
                                    return out;
                                }
                                Err(e) => self.name_err = Some(e),
                            }
                        }
                        Edit::Enter => {
                            if !armed {
                                // 入力を開いたEnter（まだ押されている）の文字またはその自動繰り返し。
                                continue;
                            }
                            match self.edit.text().parse() {
                                Ok(decided) => {
                                    // 前後の空白は除いた名を持ち回る（iniにも空白が残らない）。
                                    let name = RoomBuf::from_name(decided.as_str())
                                        .unwrap_or(*self.edit.text());
                                    // 次の「ルームマッチ」の名は今決定した名（iniや前回の名より新しい）。
                                    self.room = RoomItem::On(name);
                                    // 一覧を使うときはコマンドを出さず、一覧の画面へ入る（一覧の画面が決定を出す）。
                                    if self.use_lobby
                                        && matches!(
                                            self.edit_for,
                                            EditFor::Wait | EditFor::Spectate
                                        )
                                    {
                                        self.begin_lobby(self.edit_for, name);
                                        return out;
                                    }
                                    out.cmd = match self.edit_for {
                                        // 名前の入力のEnterは上の枠が先に受ける（ここへは来ない）。
                                        EditFor::Wait | EditFor::Name => Some(Cmd::Room(name)),
                                        // アドレスの入力のEnterは上の枠が先に受ける（ここへは来ない）。
                                        EditFor::LanClient | EditFor::LanWatch => None,
                                        EditFor::Spectate => Some(Cmd::Spectate(name)),
                                        // 設定の「ルーム名」はルームへは入らない。決定した名を覚える指示だけ出す。
                                        EditFor::RoomSet => Some(Cmd::RoomSet(name)),
                                    };
                                    self.end_room_input();
                                    return out;
                                }
                                Err(e) => self.edit_err = Some(RoomNameWhy::of(e)),
                            }
                        }
                    }
                }
                out
            }
            State::Open | State::Settings => {
                let mut out = TickOut {
                    cmd: None,
                    hold_game: true,
                    answer: None,
                };
                if i.conn.is_linked() {
                    self.state = State::Closing(0);
                    return out;
                }
                let pressed = self.take_quiet(word, pressed);
                let (items, n) = self.items(i.conn, i.note.state);
                self.cursor = self.settled_cursor(&(items, n));
                self.home = false;
                let cur = items.get(self.cursor).copied().unwrap_or(Item::Back);
                if pressed & CANCEL_BITS != 0 {
                    if self.state == State::Settings {
                        self.leave_settings();
                    } else {
                        self.state = State::Closing(0);
                    }
                    return out;
                }
                // アドレスの行は項目の並びの次に回る（項目の先頭で↑・末尾で↓を押すと入る）。そこでは決定も左右も何もしない。
                let addrs = if self.state == State::Open {
                    lan_scroll_len(i.conn, &i.note)
                } else {
                    0
                };
                if addrs == 0 {
                    self.lan_row = None;
                }
                let on_addr = self.lan_row.is_some();
                if pressed & keys::UP != 0 && addrs > 0 && (on_addr || self.cursor == 0) {
                    self.lan_row = match self.lan_row {
                        None => Some(addrs - 1),
                        Some(0) => None,
                        Some(r) => Some(r - 1),
                    };
                    if self.lan_row.is_none() {
                        self.cursor = n.saturating_sub(1);
                    }
                    self.lan_top = lan_view(addrs, self.lan_row, self.lan_top);
                } else if pressed & keys::DOWN != 0
                    && addrs > 0
                    && (on_addr || self.cursor + 1 >= n)
                {
                    self.lan_row = match self.lan_row {
                        None => Some(0),
                        Some(r) if r + 1 < addrs => Some(r + 1),
                        Some(_) => None,
                    };
                    if self.lan_row.is_none() {
                        self.cursor = 0;
                    }
                    self.lan_top = lan_view(addrs, self.lan_row, self.lan_top);
                } else if on_addr {
                    // 決定・左右は何もしない。
                } else if pressed & keys::UP != 0 {
                    self.cursor = (self.cursor + n - 1) % n.max(1);
                } else if pressed & keys::DOWN != 0 {
                    self.cursor = (self.cursor + 1) % n.max(1);
                } else if pressed & (keys::LEFT | keys::RIGHT) != 0 {
                    let by: i8 = if pressed & keys::LEFT != 0 { -1 } else { 1 };
                    if cur == Item::Format {
                        let idx = FORMATS
                            .iter()
                            .position(|&m| m == self.shape.mode)
                            .unwrap_or(0);
                        let next = if by < 0 {
                            idx.saturating_sub(1)
                        } else {
                            (idx + 1).min(FORMATS.len() - 1)
                        };
                        if next != idx {
                            self.shape.mode = FORMATS[next];
                            self.shape.touched = true;
                            out.cmd = Some(Cmd::Shape(self.shape.pick(), self.shape.delay));
                        }
                    } else if cur == Item::Delay {
                        let next = self.shape.delay.step(by);
                        if next != self.shape.delay {
                            self.shape.delay = next;
                            self.shape.touched = true;
                            out.cmd = Some(Cmd::Shape(self.shape.pick(), self.shape.delay));
                        }
                    } else if cur == Item::Lang {
                        self.lang = self.lang.next();
                        out.cmd = Some(Cmd::Lang(self.lang));
                    } else if cur == Item::Seat
                        && let Some(now) = self.seat
                    {
                        let idx = SEATS.iter().position(|&w| w == now).unwrap_or(0);
                        let next = if pressed & keys::LEFT != 0 {
                            idx.saturating_sub(1)
                        } else {
                            (idx + 1).min(SEATS.len() - 1)
                        };
                        if next != idx {
                            self.seat = Some(SEATS[next]);
                            out.cmd = Some(Cmd::Seat(SEATS[next]));
                        }
                    }
                } else if pressed & DECIDE_BITS != 0 {
                    if cur.starts_link() {
                        self.last = Some(cur);
                    }
                    match cur {
                        Item::Random => out.cmd = Some(Cmd::Random),
                        Item::Room => out.cmd = self.start_room(EditFor::Wait),
                        Item::LanHost => out.cmd = Some(Cmd::LanHost),
                        Item::LanClient => self.begin_addr_input(EditFor::LanClient),
                        Item::LanWatch => self.begin_addr_input(EditFor::LanWatch),
                        Item::SpectateRandom => self.begin_watch_list(),
                        Item::SpectateCode => out.cmd = Some(Cmd::SpectateCode),
                        Item::Spectate => out.cmd = self.start_room(EditFor::Spectate),
                        Item::RoomName => self.begin_room_input(EditFor::RoomSet),
                        Item::Name => self.begin_name_input(),
                        Item::SpectateCancel => out.cmd = Some(Cmd::SpectateCancel),
                        Item::Create => out.cmd = Some(Cmd::Create),
                        Item::Paste => out.cmd = Some(Cmd::Paste),
                        Item::Cancel => out.cmd = Some(Cmd::Cancel),
                        Item::Settings => {
                            self.enter_settings();
                            return out;
                        }
                        Item::Back if self.state == State::Settings => {
                            self.leave_settings();
                            return out;
                        }
                        Item::Back => self.state = State::Closing(0),
                        Item::Format | Item::Delay | Item::Seat | Item::Lang => {}
                    }
                }
                self.at = items.get(self.cursor).copied();
                out
            }
        }
    }

    /// 開いているメニューの行を作る（毎tickか行が変わりうるときに呼ぶ）。`now`はUNIX秒。
    pub fn render(&self, conn: Conn, note: &Note, now: u64, rows: &mut MenuRows) {
        self.render_with(
            conn,
            note,
            now,
            rows,
            &WatchSnapshot::EMPTY,
            &LobbySnapshot::EMPTY,
        );
    }

    /// `watch`は観戦の「ランダムマッチ」の一覧・`lobby`はルーム名ごとの一覧（それぞれの一覧の画面の間だけ読む）。
    pub fn render_with(
        &self,
        conn: Conn,
        note: &Note,
        now: u64,
        rows: &mut MenuRows,
        watch: &WatchSnapshot,
        lobby: &LobbySnapshot,
    ) {
        let lang = self.lang;
        rows.len = 0;
        if self.state == State::Lobby {
            self.render_lobby(rows, lobby);
            return;
        }
        if self.state == State::WatchList {
            self.render_watch_list(rows, watch);
            return;
        }
        if self.state == State::Confirm {
            rows.next(RowStyle::Title).push_str(T_LEAVE_TITLE.get(lang));
            rows.next(RowStyle::Normal);
            for (i, label) in [T_YES.get(lang), T_NO.get(lang)].into_iter().enumerate() {
                let sel = i == self.cursor.min(1);
                let line = rows.next(if sel {
                    RowStyle::Selected
                } else {
                    RowStyle::Normal
                });
                line.push_str(if sel { "> " } else { "  " }).push_str(label);
            }
            rows.next(RowStyle::Normal);
            rows.next(RowStyle::Hint).push_str(T_KEYS_CONFIRM.get(lang));
            return;
        }
        if self.state == State::RoomName && self.edit_for.is_lan() {
            rows.next(RowStyle::Title)
                .push_str(T_GROUP_LAN.get(lang))
                .push_str(T_WATCH_DASH.get(lang))
                .push_str(if self.edit_for == EditFor::LanClient {
                    T_LAN_CLIENT.get(lang)
                } else {
                    T_LAN_WATCH.get(lang)
                });
            rows.next(RowStyle::Normal);
            rows.next(RowStyle::Selected)
                .push_str(T_LAN_ADDR_LABEL.get(lang))
                .push_str(self.addr_edit.text().as_str())
                .push_str(T_ROOM_CURSOR.get(lang));
            if let Some(why) = self.addr_err {
                rows.next(RowStyle::Warn).push_str(
                    match why {
                        AddrWhy::Empty => T_LAN_ADDR_EMPTY,
                        AddrWhy::Form => T_LAN_ADDR_FORM,
                        AddrWhy::Port => T_LAN_ADDR_PORT,
                        AddrWhy::NotLan => T_LAN_ADDR_NOT_LAN,
                    }
                    .get(lang),
                );
            }
            if self.edit_dropped {
                rows.next(RowStyle::Warn)
                    .push_str(T_LAN_ADDR_DROPPED.get(lang));
            }
            if self.text_unavailable {
                rows.next(RowStyle::Warn)
                    .push_str(T_ROOM_INPUT_NO_KEYS.get(lang));
                rows.next(RowStyle::Warn)
                    .push_str(T_NAME_INPUT_NO_KEYS_NEXT.get(lang));
            }
            rows.next(RowStyle::Normal);
            rows.next(RowStyle::Hint)
                .push_str(T_LAN_ADDR_KEYS.get(lang));
            return;
        }
        if self.state == State::RoomName && self.edit_for == EditFor::Name {
            rows.next(RowStyle::Title).push_str(T_NAME.get(lang));
            rows.next(RowStyle::Normal);
            rows.next(RowStyle::Selected)
                .push_str(T_NAME_INPUT_LABEL.get(lang))
                .push_str(self.name_edit.text().as_str())
                .push_str(T_ROOM_CURSOR.get(lang));
            if self.name_err.is_some() {
                rows.next(RowStyle::Warn)
                    .push_str(T_NAME_INPUT_EMPTY.get(lang));
            }
            if self.edit_dropped {
                rows.next(RowStyle::Warn)
                    .push_str(T_NAME_INPUT_DROPPED.get(lang));
            }
            if self.text_unavailable {
                rows.next(RowStyle::Warn)
                    .push_str(T_ROOM_INPUT_NO_KEYS.get(lang));
                rows.next(RowStyle::Warn)
                    .push_str(T_NAME_INPUT_NO_KEYS_NEXT.get(lang));
            }
            rows.next(RowStyle::Normal);
            rows.next(RowStyle::Hint)
                .push_str(T_NAME_INPUT_KEYS.get(lang));
            return;
        }
        if self.state == State::RoomName {
            rows.next(RowStyle::Title).push_str(match self.edit_for {
                EditFor::Wait => T_ROOM.get(lang),
                EditFor::Spectate => T_SPECTATE.get(lang),
                EditFor::RoomSet => T_ROOM_NAME.get(lang),
                EditFor::Name => T_NAME.get(lang),
                // LANのアドレスの入力は上で描いて戻る（ここへは来ない）。
                EditFor::LanClient | EditFor::LanWatch => T_GROUP_LAN.get(lang),
            });
            rows.next(RowStyle::Normal);
            rows.next(RowStyle::Selected)
                .push_str(T_ROOM_INPUT_LABEL.get(lang))
                .push_str(self.edit.text().as_str())
                .push_str(T_ROOM_CURSOR.get(lang));
            if let Some(why) = self.edit_err {
                room_name_why_line(rows.next(RowStyle::Warn), lang, why);
            }
            if self.edit_dropped {
                rows.next(RowStyle::Warn)
                    .push_str(T_ROOM_INPUT_DROPPED.get(lang));
            }
            if self.text_unavailable {
                rows.next(RowStyle::Warn)
                    .push_str(T_ROOM_INPUT_NO_KEYS.get(lang));
                rows.next(RowStyle::Warn)
                    .push_str(T_ROOM_INPUT_NO_KEYS_NEXT.get(lang));
            }
            rows.next(RowStyle::Normal);
            rows.next(RowStyle::Hint)
                .push_str(T_ROOM_INPUT_KEYS.get(lang));
            return;
        }
        let (items, n) = self.items(conn, note.state);
        let cursor = self.settled_cursor(&(items, n));
        let addr_row = if self.state == State::Open {
            self.lan_row
        } else {
            None
        };
        let waiting_on = if conn == Conn::Waiting {
            wait_origin(note, now)
        } else {
            None
        };
        let mut group = None;
        for (i, item) in items.iter().take(n).enumerate() {
            if item.group() != group {
                group = item.group();
                match group {
                    // 見出しの前は上に項目があるときだけ中くらいの隙間で離す。
                    Some(g) => {
                        if i > 0 {
                            rows.next(RowStyle::GapMedium);
                        }
                        rows.next(RowStyle::Title).push_str(g.text(lang));
                    }
                    // 見出しの付かない項目（待機をやめる・もどる）は上に項目があるときだけ小さい隙間で離す。
                    // 観戦コードの行を足しても枠が画面の高さに収まるよう、中くらいから詰めた。
                    None if i > 0 => {
                        rows.next(RowStyle::GapSmall);
                    }
                    None => {}
                }
            }
            // 同じ見出しの「ラベル　値」の行は値の始まりを揃える。
            let label_cells = items
                .iter()
                .take(n)
                .filter(|o| o.group() == item.group())
                .filter_map(|o| o.value_label())
                .map(|t| cells_of(t.get(lang)))
                .max()
                .unwrap_or(0);
            let sel = i == cursor && addr_row.is_none();
            let style = if sel {
                RowStyle::Selected
            } else {
                RowStyle::Normal
            };
            let line = rows.next(style);
            line.push_str(if sel { "> " } else { "  " });
            match item {
                Item::Random => {
                    line.push_str(T_RANDOM.get(lang));
                }
                Item::Room => {
                    line.push_str(T_ROOM.get(lang));
                }
                Item::SpectateRandom => {
                    line.push_str(T_RANDOM.get(lang));
                }
                Item::SpectateCode => {
                    line.push_str(T_SPECTATE_CODE_PASTE.get(lang));
                }
                Item::Spectate => {
                    line.push_str(T_ROOM.get(lang));
                }
                Item::SpectateCancel => {
                    line.push_str(T_SPECTATE_CANCEL.get(lang));
                }
                Item::Create => {
                    line.push_str(T_CREATE.get(lang));
                }
                Item::Paste => {
                    line.push_str(
                        if matches!(note.state, CodeState::Offered | CodeState::Linking) {
                            T_PASTE_REPLY.get(lang)
                        } else {
                            T_PASTE.get(lang)
                        },
                    );
                }
                Item::Format => {
                    push_choice(line, lang, T_FORMAT, label_cells, |l| {
                        l.push_str(self.shape.mode_text(lang));
                    });
                }
                Item::Delay => {
                    push_choice(line, lang, T_DELAY_ROW, label_cells, |l| {
                        self.shape.delay_text(l, lang);
                    });
                }
                Item::Seat => {
                    push_choice(line, lang, T_SEAT, label_cells, |l| {
                        l.push_str(seat_text(self.seat.unwrap_or(SeatWish::P1), lang));
                    });
                }
                Item::Lang => {
                    push_choice(line, lang, T_LANG, label_cells, |l| {
                        l.push_str(
                            match self.lang {
                                Lang::Ja => T_LANG_JA,
                                Lang::En => T_LANG_EN,
                            }
                            .get(lang),
                        );
                    });
                }
                Item::Name => {
                    push_label(line, lang, T_NAME, label_cells);
                    line.push_str(self.name.unwrap_or_default().as_str());
                }
                Item::RoomName => {
                    push_label(line, lang, T_ROOM_NAME, label_cells);
                    let name = self.room_initial();
                    line.push_str(if name.is_empty() {
                        T_ROOM_UNSET.get(lang)
                    } else {
                        name.as_str()
                    });
                }
                Item::Cancel => {
                    line.push_str(T_CANCEL.get(lang));
                }
                Item::Back => {
                    line.push_str(T_BACK.get(lang));
                }
                Item::LanHost => {
                    line.push_str(T_LAN_HOST.get(lang));
                }
                Item::LanClient => {
                    line.push_str(T_LAN_CLIENT.get(lang));
                }
                Item::LanWatch => {
                    line.push_str(T_LAN_WATCH.get(lang));
                }
                Item::Settings => match self.name {
                    Some(name) => {
                        push_label(line, lang, T_GROUP_SETTINGS, label_cells);
                        line.push_str(name.as_str());
                    }
                    None => {
                        line.push_str(T_GROUP_SETTINGS.get(lang));
                    }
                },
            }
            if let Some((from, secs)) = waiting_on
                && from == *item
            {
                line.push_str(T_WAITING_MARK.get(lang)).push_clock(secs);
            }
        }
        let mut status = [LineBuf::new(); STATUS_ROWS];
        let mut warn = [false; STATUS_ROWS];
        let mut k = status_lines(conn, note, now, self.opening, lang, &mut status, &mut warn);
        // 注と案内は、ほかの状況の行が無いときだけ出す。
        if k == 0 {
            if let Some(n) = &self.ini_notice {
                k = n.lines(lang, &mut status);
                warn.iter_mut().take(k).for_each(|w| *w = true);
            }
            // 名前が未決定の間は入口のメニューの下に案内を出し続ける。
            if conn == Conn::Waiting
                && self.state != State::Settings
                && self.name_is_default()
                && let (Some(l), Some(w)) = (status.get_mut(k), warn.get_mut(k))
            {
                l.clear().push_str(T_NAME_FIRST.get(lang));
                *w = false;
                k += 1;
            }
        }
        if k > 0 {
            rows.next(RowStyle::GapMedium);
            for (l, w) in status.iter().zip(warn).take(k) {
                let style = if w { RowStyle::Warn } else { RowStyle::Normal };
                rows.next(style).push_str(l.as_str());
            }
            // スクロールしても枠の高さが変わらないよう上下の行は0件でも空のまま残す。
            let n = lan_scroll_len(conn, note);
            if n > 0 {
                let top = lan_view(n, addr_row, self.lan_top);
                push_more(rows.next(RowStyle::Hint), lang, T_WATCH_MORE_UP, top);
                for (i, ip) in note.lan_ips.iter().enumerate().skip(top).take(LAN_VISIBLE) {
                    let sel = addr_row == Some(i);
                    let line = rows.next(if sel {
                        RowStyle::Selected
                    } else {
                        RowStyle::Normal
                    });
                    line.push_str(if sel { "> " } else { "  " });
                    push_lan_addr(line, ip, note.lan_port, note.lan_tools[i], lang);
                }
                let below = n.saturating_sub(top + LAN_VISIBLE);
                push_more(rows.next(RowStyle::Hint), lang, T_WATCH_MORE_DOWN, below);
            }
        }
        rows.next(RowStyle::GapMedium);
        rows.next(RowStyle::Hint).push_str(T_KEYS.get(lang));
        // 行が全部埋まる場合（枠が画面の高さに近い）には出さない。
        let mut notice = [LineBuf::new(); UPDATE_NOTICE_LINES];
        if rows.len + 1 + UPDATE_NOTICE_LINES <= MENU_ROWS {
            let k = update_notice_lines(self.update, lang, &mut notice);
            if k > 0 {
                rows.next(RowStyle::GapMedium);
                for l in notice.iter().take(k) {
                    rows.next(RowStyle::Notice).push_str(l.as_str());
                }
            }
        }
    }
}

/// 上下の「▲ ほか N 件」の行（0件なら空のまま。枠の高さを変えないために呼び手は行そのものを残す）。
fn push_more(line: &mut LineBuf, lang: Lang, open: Tx, count: usize) {
    if count > 0 {
        line.push_str("  ")
            .push_str(open.get(lang))
            .push_u32(count as u32)
            .push_str(T_WATCH_MORE_CLOSE.get(lang));
    }
}

/// LANの待機のアドレスの行が`LAN_VISIBLE`を越えてスクロールになるときの、アドレスの数。越えなければ0。
fn lan_scroll_len(conn: Conn, note: &Note) -> usize {
    let n = usize::from(note.lan_n);
    if conn == Conn::Waiting && note.state == CodeState::LanWaiting && n > LAN_VISIBLE {
        n
    } else {
        0
    }
}

/// アドレス`n`個のウィンドウの先頭の行。カーソルの行がウィンドウに入るようにする。
fn lan_view(n: usize, row: Option<usize>, top: usize) -> usize {
    let mut top = top.min(n.saturating_sub(LAN_VISIBLE));
    if let Some(r) = row {
        if r < top {
            top = r;
        } else if r >= top + LAN_VISIBLE {
            top = r + 1 - LAN_VISIBLE;
        }
    }
    top
}

/// 一覧の中で選べる（満員でない）最初の行の番号。無ければ行数（「もどる」）。
fn watch_first_selectable(rows: &[WatchRow]) -> usize {
    rows.iter().position(|r| !r.is_full()).unwrap_or(rows.len())
}

/// ルーム名ごとの一覧の画面のカーソルと表示（`Menu::lobby_view`の結果）。行の後ろに「対戦を募集する」（`create`のとき）・「もどる」が続く。
struct LobbyView {
    cursor: usize,
    top: usize,
    /// 出す行の数。
    n: usize,
    create: bool,
}

/// 一覧の行を選べるかどうか。待機中の行は対戦のときだけ（自分が待っている行は除く）・試合中の行は観戦を許可していて満員でないときだけ。
fn lobby_row_ok(kind: LobbyKind, own: Option<LobbyRoom>, r: &LobbyRow) -> bool {
    match r {
        LobbyRow::Wait(w) => kind == LobbyKind::Play && own != Some(w.room),
        LobbyRow::Play(p) => p.can_watch(),
    }
}

/// ルーム名ごとの一覧の1行の本文。試合中の行は観戦の「ランダムマッチ」の一覧と同じ（観戦を許可していないペアは観戦者数の代わりに`T_LOBBY_NO_WATCH`）。
/// 待機中の行は名前（`WATCH_NAME_CELLS`文字に詰める）の右に`T_LOBBY_WAITING`を行の右端へ寄せる。
fn lobby_row_text(line: &mut LineBuf, r: &LobbyRow, lang: Lang) {
    match r {
        LobbyRow::Wait(w) => {
            push_name_field(line, w.name.as_str());
            push_right_aligned(line, WATCH_NAME_CELLS as u32, T_LOBBY_WAITING.get(lang));
        }
        LobbyRow::Play(p) if p.watch => watch_row_text(line, &p.row, lang),
        LobbyRow::Play(p) => {
            push_row_names(line, &p.row, lang);
            let used = (2 * WATCH_NAME_CELLS) as u32 + cells_of(T_WATCH_VS.get(lang));
            push_right_aligned(line, used, T_LOBBY_NO_WATCH.get(lang));
        }
    }
}

/// 一覧の1行の幅（枠。名前2つ・` vs `・空白2・数5）。
const WATCH_ROW_CELLS: u32 = (2 * WATCH_NAME_CELLS + 4 + 2 + 5) as u32;

/// 左が`used`枠の行へ`text`を`WATCH_ROW_CELLS`枠の右端に合わせて置く（収まらなければ空白1つで続ける）。
/// 全角の文字は描くと半角2つ分の幅にならない。収まるときは`ui_layout::ALIGN_RIGHT`の印を入れ、描く側で画素単位で揃える。
/// 収まらないときは印を入れない（入れると全角の分だけ右へ押し出される）。
fn push_right_aligned(line: &mut LineBuf, used: u32, text: &str) {
    let fits = used + cells_of(text) < WATCH_ROW_CELLS;
    let pad = WATCH_ROW_CELLS.saturating_sub(used + cells_of(text)).max(1);
    for _ in 0..pad {
        line.push_char(' ');
    }
    if fits {
        line.push_char(crate::ui_layout::ALIGN_RIGHT);
    }
    line.push_str(text);
}

/// 名前を`WATCH_NAME_CELLS`文字のフィールドに左寄せで置く（越える分は切る）。
/// 名前はASCIIだけ（`WatchName`）なので、フィールドの幅は文字数のままで揃う。
fn push_name_field(line: &mut LineBuf, s: &str) {
    let shown = s.get(..WATCH_NAME_CELLS.min(WATCH_NAME_MAX)).unwrap_or(s);
    line.push_str(shown);
    for _ in shown.len()..WATCH_NAME_CELLS {
        line.push_char(' ');
    }
}

/// 一覧の1行の名前の部分: 「1P 名 vs 2P 名」。
fn push_row_names(line: &mut LineBuf, r: &WatchRow, lang: Lang) {
    for (i, name) in [r.p1, r.p2].into_iter().enumerate() {
        if i == 1 {
            line.push_str(T_WATCH_VS.get(lang));
        }
        push_name_field(line, name.as_str());
    }
}

/// 一覧の1行の本文: 「1P 名 vs 2P 名　観戦者の数/上限」。名前は`WATCH_NAME_CELLS`文字のフィールドに左寄せ（越える分は切る）。
/// 数は右寄せで5文字（「10/10」）。
fn watch_row_text(line: &mut LineBuf, r: &WatchRow, lang: Lang) {
    push_row_names(line, r, lang);
    line.push_str("  ");
    let digits = |n: u8| {
        if n >= 100 {
            3
        } else if n >= 10 {
            2
        } else {
            1
        }
    };
    let width = digits(r.watchers) + 1 + digits(r.cap);
    for _ in width..5 {
        line.push_char(' ');
    }
    line.push_u32(u32::from(r.watchers))
        .push_char('/')
        .push_u32(u32::from(r.cap));
}

/// 待ちを始めた行（その行の右に「待機中 0:42」を出す）と待った秒。対象はランダムマッチ・ルームマッチ・コード作成（返答する側はコード入力）。
/// 観戦の行は待ちの間は出ないので観戦の待ちは対象にしない。時計は左上の行と同じ値。
fn wait_origin(note: &Note, now: u64) -> Option<(Item, u64)> {
    match note.state {
        CodeState::RoomJoining | CodeState::RoomWaiting | CodeState::RoomLinking => {
            let from = if note.random {
                Item::Random
            } else {
                Item::Room
            };
            Some((from, room_waited(note, now)))
        }
        CodeState::Offered | CodeState::Linking => Some((Item::Create, times(note, now).0)),
        CodeState::Replied => Some((Item::Paste, times(note, now).0)),
        CodeState::LanWaiting => Some((Item::LanHost, room_waited(note, now))),
        CodeState::Idle
        | CodeState::LanLinking
        | CodeState::SpectateJoining
        | CodeState::SpectateWaiting
        | CodeState::SpectateLinking
        | CodeState::SpectateIdle => None,
    }
}

/// 「ラベル」の後ろに見出しの中でいちばん長いラベル（`widest`枠）との差を空白で埋めて、区切りを追加する。
/// 全角の文字のラベルは全角の空白（2枠）で埋め、半角のラベルは半角の空白（1枠）で埋める。
/// どちらも文字と同じ幅で進むので、ゲームの文字（半角9画素）でもGDIの文字（半角7画素）でも値の始まりが揃う。
fn push_label(line: &mut LineBuf, lang: Lang, label: Tx, widest: u32) {
    let text = label.get(lang);
    line.push_str(text);
    let gap = widest.saturating_sub(cells_of(text));
    if text.is_ascii() {
        for _ in 0..gap {
            line.push_char(' ');
        }
    } else {
        for _ in 0..gap / 2 {
            line.push_char('　');
        }
        if gap % 2 == 1 {
            line.push_char(' ');
        }
    }
    line.push_str(T_ROW_SEP.get(lang));
}

/// 「ラベル　◀ 値 ▶」（← → で選ぶ行）。
fn push_choice(
    line: &mut LineBuf,
    lang: Lang,
    label: Tx,
    widest: u32,
    value: impl FnOnce(&mut LineBuf),
) {
    let mut arrows = T_ARROWS.get(lang).chars();
    push_label(line, lang, label, widest);
    line.push_char(arrows.next().unwrap_or('<')).push_char(' ');
    value(line);
    line.push_char(' ').push_char(arrows.next().unwrap_or('>'));
}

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

/// （自分のコードを作ってから経った秒, 有効期限までの残りの秒）。時計が戻っても0で止める。
fn times(note: &Note, now: u64) -> (u64, u64) {
    // `since`はUNIX秒の下位32ビット。差は32ビットで取る（2106年の桁あふれを跨いでも差は合う）。
    let waited = u64::from((now as u32).wrapping_sub(note.since));
    let waited = if waited > 86_400 { 0 } else { waited };
    (waited, DEFAULT_TTL_SECS.saturating_sub(waited))
}

/// イベントの文（最大3行。貼った文字数・文・次にすること）を`out`の先頭から書く。戻りは行数。
fn event_lines(note: &Note, lang: Lang, out: &mut [LineBuf], warn: &mut [bool]) -> usize {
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
    match ev {
        Event::None => {}
        Event::Made => line(&mut |l| {
            l.push_str(T_MADE.get(lang));
        }),
        Event::ReplyMade => {
            line(&mut |l| who(l, T_NAME_OPEN, T_NAME_CLOSE_CODE));
            line(&mut |l| {
                l.push_str(T_REPLY_MADE.get(lang));
            });
        }
        Event::PeerRead => {
            line(&mut |l| who(l, T_NAME_OPEN, T_NAME_CLOSE_REPLY));
            line(&mut |l| {
                l.push_str(T_LINKING.get(lang));
            });
        }
        Event::Short => line(&mut |l| {
            l.push_str(T_SHORT.get(lang));
        }),
        Event::Empty => {
            line(&mut |l| {
                l.push_str(T_EMPTY.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_EMPTY_NEXT.get(lang));
            });
        }
        Event::Same => line(&mut |l| {
            l.push_str(T_SAME.get(lang));
        }),
        Event::Broken => {
            line(&mut |l| {
                l.push_str(T_BROKEN.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_BROKEN_NEXT.get(lang));
            });
        }
        Event::OwnCode => {
            line(&mut |l| {
                l.push_str(T_OWN.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_OWN_NEXT.get(lang));
            });
        }
        Event::BothOffer => {
            line(&mut |l| {
                l.push_str(T_BOTH_OFFER.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_BOTH_OFFER_NEXT.get(lang));
            });
        }
        Event::BothAnswer => {
            line(&mut |l| {
                l.push_str(T_BOTH_ANSWER.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_BOTH_ANSWER_NEXT.get(lang));
            });
        }
        Event::Expired => {
            line(&mut |l| {
                l.push_str(T_EXPIRED_OPEN.get(lang));
                // 期限の長さは`DEFAULT_TTL_SECS`から作る（数字を文字にコピーすると期限を変えたときに文だけ古いままになる）。
                push_span(l, lang, DEFAULT_TTL_SECS);
                l.push_str(T_EXPIRED_CLOSE.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_EXPIRED_NEXT.get(lang));
            });
        }
        Event::WrongSession => {
            line(&mut |l| {
                l.push_str(T_WRONG_SESSION.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_WRONG_SESSION_NEXT.get(lang));
            });
        }
        Event::WrongKind => {
            line(&mut |l| {
                l.push_str(T_WRONG_KIND.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_WRONG_KIND_NEXT.get(lang));
            });
        }
        Event::NoRoute => {
            line(&mut |l| {
                l.push_str(T_NO_ROUTE.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_NO_ROUTE_NEXT.get(lang));
            });
        }
        Event::Internal => {
            line(&mut |l| {
                l.push_str(T_INTERNAL.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_RESTART.get(lang));
            });
        }
        Event::Unreadable => {
            line(&mut |l| {
                l.push_str(T_UNREADABLE.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_UNREADABLE_NEXT.get(lang));
            });
        }
        Event::ClipWrite => {
            line(&mut |l| {
                l.push_str(T_CLIP_WRITE.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_CLIP_WRITE_NEXT.get(lang));
            });
        }
        Event::ShapeLate => {
            line(&mut |l| {
                l.push_str(T_SHAPE_LATE.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_SHAPE_LATE_NEXT.get(lang));
            });
        }
        Event::GaveUp => {
            line(&mut |l| {
                l.push_str(T_GAVE_UP_OPEN.get(lang));
                l.push_clock(DEFAULT_TTL_SECS);
                l.push_str(T_GAVE_UP_CLOSE.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_GAVE_UP_NEXT.get(lang));
            });
        }
        Event::Ended => {
            line(&mut |l| {
                l.push_str(T_ENDED.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_AGAIN.get(lang));
            });
        }
        Event::Spent => {
            line(&mut |l| {
                l.push_str(T_SPENT.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_EXPIRED_NEXT.get(lang));
            });
        }
        Event::Cancelled => {
            line(&mut |l| {
                l.push_str(T_CANCELLED.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_CANCELLED_NEXT.get(lang));
            });
        }
        Event::OtherVersion => {
            line(&mut |l| other_version_line(l, lang, PROTO_VER, note.peer_ver));
            line(&mut |l| {
                l.push_str(T_OTHER_VER_NEXT.get(lang));
            });
        }
        Event::OtherBuild | Event::SpectateOtherBuild => {
            line(&mut |l| other_build_line(l, lang, wire_build(), note.peer_build));
            line(&mut |l| {
                l.push_str(T_OTHER_VER_NEXT.get(lang));
            });
        }
        Event::RoomJoining => line(&mut |l| {
            l.push_str(T_ROOM_JOINING.get(lang));
        }),
        Event::RoomWaiting => {}
        Event::RoomPeer => {
            line(&mut |l| {
                if note.random {
                    who(l, T_RANDOM_PEER_OPEN, T_RANDOM_PEER_CLOSE)
                } else {
                    who(l, T_ROOM_PEER_OPEN, T_ROOM_PEER_CLOSE)
                }
            });
            line(&mut |l| {
                l.push_str(T_LINKING.get(lang));
            });
        }
        Event::RoomNameBad => {
            line(&mut |l| room_name_why_line(l, lang, note.room_why));
            line(&mut |l| {
                l.push_str(T_ROOM_FIX.get(lang));
            });
        }
        Event::RoomUnresponsive => {
            line(&mut |l| {
                l.push_str(T_ROOM_UNRESPONSIVE.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_ROOM_UNRESPONSIVE_NEXT.get(lang));
            });
        }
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
        }
        Event::RoomInUse | Event::RoomRefused | Event::LobbyFull => {
            line(&mut |l| {
                l.push_str(match ev {
                    Event::RoomInUse => T_ROOM_IN_USE.get(lang),
                    Event::LobbyFull => T_LOBBY_FULL.get(lang),
                    _ => T_ROOM_REFUSED.get(lang),
                });
            });
            line(&mut |l| {
                l.push_str(if note.random {
                    T_RANDOM_AGAIN.get(lang)
                } else {
                    T_ROOM_RENAME.get(lang)
                });
            });
        }
        Event::RoomExpired | Event::RoomPeerLeft | Event::RoomBadCode => {
            line(&mut |l| {
                l.push_str(match ev {
                    Event::RoomExpired => T_ROOM_EXPIRED.get(lang),
                    Event::RoomPeerLeft => T_ROOM_PEER_LEFT.get(lang),
                    _ => T_ROOM_BAD_CODE.get(lang),
                });
            });
            line(&mut |l| {
                l.push_str(if note.random {
                    T_RANDOM_AGAIN.get(lang)
                } else {
                    T_ROOM_AGAIN.get(lang)
                });
            });
        }
        // 観戦者の失敗は2行（理由と次にすること1つ）。ルーム名は出さない。
        Event::SpectatePeer => line(&mut |l| spectate_peer_line(l, lang, note)),
        Event::SpectateUnresponsive => {
            line(&mut |l| {
                l.push_str(T_ROOM_UNRESPONSIVE.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_SPECTATE_UNRESPONSIVE_NEXT.get(lang));
            });
        }
        Event::SpectateRefused => {
            line(&mut |l| {
                l.push_str(T_ROOM_REFUSED.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_SPECTATE_RENAME.get(lang));
            });
        }
        Event::SpectateBadCode => {
            line(&mut |l| {
                l.push_str(T_SPECTATE_BAD_CODE.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_SPECTATE_AGAIN.get(lang));
            });
        }
        Event::SpectateOtherVersion => {
            line(&mut |l| other_version_line(l, lang, PROTO_VER, note.peer_ver));
            line(&mut |l| {
                l.push_str(T_OTHER_VER_NEXT.get(lang));
            });
        }
        Event::SpectateGaveUp => {
            line(&mut |l| {
                // 長さは待つ上限（`JOINER_GIVE_UP_MS`）から作る（数字を文字にコピーすると上限を変えたときに文だけ古いままになる）。
                l.push_str(T_SPECTATE_GAVE_UP_OPEN.get(lang));
                push_span(l, lang, JOINER_GIVE_UP_MS / 1000);
                l.push_str(T_SPECTATE_GAVE_UP_TAIL.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_SPECTATE_GAVE_UP_NEXT.get(lang));
            });
        }
        Event::SpectateNoLink => {
            line(&mut |l| {
                l.push_str(T_SPECTATE_NO_LINK.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_SPECTATE_NO_LINK_NEXT.get(lang));
            });
        }
        Event::SpectateEnded => line(&mut |l| {
            l.push_str(T_SPECTATE_ENDED.get(lang));
        }),
        Event::SpectateCancelled => line(&mut |l| {
            l.push_str(T_SPECTATE_CANCELLED.get(lang));
        }),
        Event::SpectateBufferFull => line(&mut |l| {
            l.push_str(T_SPECTATE_BUFFER_FULL.get(lang));
        }),
        Event::SpectateFullEnded => line(&mut |l| {
            l.push_str(T_SPECTATE_FULL_ENDED.get(lang));
        }),
        Event::SpectateFull => {
            line(&mut |l| {
                l.push_str(T_SPECTATE_FULL.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_SPECTATE_UNRESPONSIVE_NEXT.get(lang));
            });
        }
        Event::SpectateCodeFull => {
            line(&mut |l| {
                l.push_str(T_SPECTATE_FULL.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_SPECTATE_CODE_FULL_NEXT.get(lang));
            });
        }
        Event::LobbyGone => line(&mut |l| {
            l.push_str(T_LOBBY_GONE.get(lang));
        }),
        Event::SpectateCodeCopied => line(&mut |l| {
            l.push_str(T_SPECTATE_CODE_COPIED.get(lang));
        }),
        Event::SpectateCodeHostOnly => line(&mut |l| {
            l.push_str(T_SPECTATE_CODE_HOST_ONLY.get(lang));
        }),
        Event::SpectateCodePeerOff => line(&mut |l| {
            l.push_str(T_SPECTATE_CODE_PEER_OFF.get(lang));
        }),
        Event::SpectateCodeNoLink => {
            line(&mut |l| {
                l.push_str(T_SPECTATE_CODE_NO_LINK.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_SPECTATE_CODE_NO_LINK_NEXT.get(lang));
            });
        }
        Event::SpectateCodeEmpty => {
            line(&mut |l| {
                l.push_str(T_EMPTY.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_SPECTATE_CODE_EMPTY_NEXT.get(lang));
            });
        }
        Event::SpectateCodeBroken => {
            line(&mut |l| {
                l.push_str(T_SPECTATE_CODE_BROKEN.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_SPECTATE_CODE_BROKEN_NEXT.get(lang));
            });
        }
        Event::SpectateCodeWrongKind => {
            line(&mut |l| {
                l.push_str(T_SPECTATE_CODE_WRONG_KIND.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_SPECTATE_CODE_WRONG_KIND_NEXT.get(lang));
            });
        }
        Event::SpectateCodeExpired => {
            line(&mut |l| {
                l.push_str(T_SPECTATE_CODE_EXPIRED_OPEN.get(lang));
                push_span(l, lang, DEFAULT_TTL_SECS);
                l.push_str(T_EXPIRED_CLOSE.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_SPECTATE_CODE_EXPIRED_NEXT.get(lang));
            });
        }
        Event::SpectateCodeClipWrite => {
            line(&mut |l| {
                l.push_str(T_CLIP_WRITE.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_SPECTATE_CODE_CLIP_WRITE_NEXT.get(lang));
            });
        }
        Event::LanPeer => {
            line(&mut |l| {
                if note.name.first().copied().unwrap_or(0) == 0 {
                    l.push_str(T_LAN_LINKING.get(lang));
                } else {
                    who(l, T_LAN_PEER_OPEN, T_LAN_PEER_CLOSE);
                }
            });
            line(&mut |l| {
                l.push_str(T_NEXT_LINKING.get(lang));
            });
        }
        Event::LanNoAddress => {
            line(&mut |l| {
                l.push_str(T_LAN_NO_ADDRESS.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_LAN_NO_ADDRESS_NEXT.get(lang));
            });
        }
        Event::LanPortBusy => {
            line(&mut |l| {
                l.push_str(T_LAN_PORT_BUSY_OPEN.get(lang))
                    .push_u32(u32::from(note.lan_port))
                    .push_str(T_LAN_PORT_BUSY_CLOSE.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_LAN_PORT_BUSY_NEXT.get(lang));
            });
        }
        Event::LanNoHost
        | Event::LanBusy
        | Event::LanNoMatch
        | Event::WatchRefused
        | Event::LanNoLink => {
            let (first, next) = match ev {
                Event::LanNoHost => (T_LAN_NO_HOST, T_LAN_NO_HOST_NEXT),
                Event::LanBusy => (T_LAN_BUSY, T_LAN_BUSY_NEXT),
                Event::LanNoMatch => (T_LAN_NO_MATCH, T_LAN_NO_MATCH_NEXT),
                Event::WatchRefused => (T_WATCH_REFUSED, T_WATCH_REFUSED_NEXT),
                _ => (T_LAN_NO_LINK, T_LAN_NO_LINK_NEXT),
            };
            line(&mut |l| {
                l.push_str(first.get(lang));
            });
            line(&mut |l| {
                l.push_str(next.get(lang));
            });
        }
        Event::LanCancelled => {
            line(&mut |l| {
                l.push_str(T_CANCELLED.get(lang));
            });
            line(&mut |l| {
                l.push_str(T_LAN_CANCELLED_NEXT.get(lang));
            });
        }
    }
    n
}

/// LANのホストの待機の状況の行: 説明1行と自分のLANのアドレス（1つにつき1行）。
/// アドレスが`LAN_VISIBLE`を越えるときは説明だけを出す。アドレスの行は`Menu::render_with`がスクロールの形で足す。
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

/// `192.168.0.10:17723`。VPNのツールのアドレスはポートの後ろにツールの名前（`26.1.2.3:17723（Radmin）`）。
fn push_lan_addr(l: &mut LineBuf, ip: &[u8; 4], port: u16, tool: Option<VpnTool>, lang: Lang) {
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

fn room_name_why_line(l: &mut LineBuf, lang: Lang, why: RoomNameWhy) {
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

/// 文字の枠の数（`overlay::glyph_cells`のconstの形。ASCIIは1・ほかは2と多めに見積もる）。
const fn cells_of(s: &str) -> u32 {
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

/// 左上の「待機中」の行（マッチ中の行と同じ置き場。`ui_layout::HUD_TEXT_MAX_W` = 282画素 = 半角40枠）でルーム名に残る文字の枠の数（半角1・全角2）。
/// 固定の文字（先頭`open`・尾`close`・空白1・時計`clock`枠）を引いた残りで言語ごとに違う。
const fn band_name_cells(open: Tx, close: Tx, clock: u32, lang: Lang) -> u32 {
    crate::ui_layout::HUD_TEXT_MAX_W / crate::ui_layout::HUD_CELL_W
        - cells_of(open.get(lang))
        - cells_of(close.get(lang))
        - 1
        - clock
}

/// 待機中の時計の上限（9999:59。7文字）。これを越えて待っても行が幅を越えないので時計の末尾は切れない（約166時間）。
const WAIT_CLOCK_MAX_SECS: u64 = 9999 * 60 + 59;
/// 「ルーム 名前 で待機中 12:34」の名前に残る枠の数。ふつうのルーム名（ASCII。`ROOM_UNITS` = 16文字）は全部出る。
const fn room_band_cells(lang: Lang) -> u32 {
    band_name_cells(T_ROOM_OPEN, T_ROOM_WAITING_CLOSE, 7, lang)
}

/// 「ルーム 名前 で待機中 12:34」（ルームで待ち始めてから経った時間`Note::since`から。時計が戻っても0で止める）。
/// 名前が`name_cells`枠を越えるときは末尾を「…」にする。
/// 左上の1行は幅が狭いので切り、メニューの中は幅に余裕があるので全部出す（`u32::MAX`）。
fn room_waiting_line(line: &mut LineBuf, lang: Lang, note: &Note, now: u64, name_cells: u32) {
    line.clear().push_str(T_ROOM_OPEN.get(lang));
    push_units_within(line, &note.room, name_cells);
    line.push_str(T_ROOM_WAITING_CLOSE.get(lang))
        .push_char(' ')
        .push_clock(room_waited(note, now));
}

/// 「ランダムマッチで待機中 12:34」（時計は待ち始めてから経った時間`Note::since`。ルーム名は無いので左上の幅に収まる）。
fn random_waiting_line(line: &mut LineBuf, lang: Lang, note: &Note, now: u64) {
    line.clear()
        .push_str(T_RANDOM_WAITING.get(lang))
        .push_char(' ')
        .push_clock(room_waited(note, now));
}

/// 観戦の待ちの行の時計の上限（99:59。5文字）。観戦者は30分（`JOINER_GIVE_UP_MS`）で諦めるので越えない。
/// 観戦の行は`ROOM_BAND_CELLS`の行より幅を取る。
/// そのため時計の文字数を7から5に絞って名前の枠を確保する。
const SPECTATE_CLOCK_MAX_SECS: u64 = 99 * 60 + 59;
/// 左上の「観戦 名前 で待機中 m:ss」の行の名前に残る枠の数（長い名前は「…」で切る。メニューの中は全部出す）。
const fn spectate_band_cells(lang: Lang) -> u32 {
    band_name_cells(T_SPECTATE_OPEN, T_ROOM_WAITING_CLOSE, 5, lang)
}

/// 言語ごとに名前の枠にルーム名（`ROOM_UNITS`文字）が収まる。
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

/// 「相手「名前」に接続しています。」（メニューの状況の行と左上の行が同じ文字）。
fn spectate_peer_line(line: &mut LineBuf, lang: Lang, note: &Note) {
    line.clear().push_str(T_SPECTATE_PEER_OPEN.get(lang));
    push_name(line, &note.name);
    line.push_str(T_SPECTATE_PEER_CLOSE.get(lang));
}

/// 「観戦 名前 で待機中 12:34」（配信側（対戦する側）がルームに来るのを観戦者が待つ間。時計は待った時間`Note::since`から）。名前の切り方は`room_waiting_line`と同じ。
fn spectate_waiting_line(line: &mut LineBuf, lang: Lang, note: &Note, now: u64, name_cells: u32) {
    line.clear().push_str(T_SPECTATE_OPEN.get(lang));
    push_units_within(line, &note.room, name_cells);
    line.push_str(T_ROOM_WAITING_CLOSE.get(lang))
        .push_char(' ')
        .push_clock(room_waited(note, now).min(SPECTATE_CLOCK_MAX_SECS));
}

/// 観戦者の状態（`spectate_room::Joiner::status`）を、メニューが読む状態にする（監視の処理が`Note::state`に書く）。
/// 配信側（対戦する側）がまだルームにいなくて入り直しを待つ間は`SpectateWaiting`。
/// 観戦用のコードを受けて配信側へ返答を出した後と成功（セッションが対戦する側へ接続しに行く間）は`SpectateLinking`。
/// それまでは`SpectateJoining`。
/// 終わった後（失敗・中止）は`SpectateIdle`（セッションを元へ戻せたなら呼び手が`Idle`に戻す）。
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

/// 観戦者が失敗で終わった理由を、画面のイベントと相手のバージョン・ビルドにする。
/// バージョン違いのときは相手のバージョン（`Note::peer_ver`）、ビルド違いのときは相手のビルド（`Note::peer_build`）。違い以外は0。
/// 監視の処理が`Note::event`に書く。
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

/// ルームで待ち始めてから経った秒（`WAIT_CLOCK_MAX_SECS`で止める）。`since`はUNIX秒の下位32ビット。差は32ビットで取る。
/// 待つ長さに上限は無い（自動で入り直して待ち続ける）。そのため1日を越えても0にしない。
/// 時計が戻った（差が32ビットの半分を越える）ときだけ0。
fn room_waited(note: &Note, now: u64) -> u64 {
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

/// 新しいバージョンの知らせの文を`out`へ作る。見つかっていなければ0、あれば`UPDATE_NOTICE_LINES`。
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

/// 「相手と HiganRTool のバージョンが違います（自分 2・相手 1）。」（`mine`は自分のバージョン）。
pub fn other_version_line(line: &mut LineBuf, lang: Lang, mine: u8, theirs: u8) {
    line.clear()
        .push_str(T_OTHER_VER_OPEN.get(lang))
        .push_u32(u32::from(mine))
        .push_str(T_OTHER_VER_MID.get(lang))
        .push_u32(u32::from(theirs))
        .push_str(T_OTHER_VER_CLOSE.get(lang));
}

/// バージョン違いの2行を1つの文字列にしたもの。ゲームのスレッドでは呼ばない（`String`を作る）。
pub fn other_version_text_in(lang: Lang, mine: u8, theirs: u8) -> String {
    let mut l = LineBuf::new();
    other_version_line(&mut l, lang, mine, theirs);
    format!("{}{}", l.as_str(), T_OTHER_VER_NEXT.get(lang))
}

/// `other_version_text_in`の日本語（本ログ・試験のまとめ・peer_simの記録。ログは言語を切り替えない）。
pub fn other_version_text(mine: u8, theirs: u8) -> String {
    other_version_text_in(Lang::Ja, mine, theirs)
}

/// ビルドの識別（`update::wire_build`）を画面の形で足す: 番号に戻した日本の時刻の`YYYYMMDD-HHMM`（`update::build_stamp`）。0（開発用）は「開発版」。確保しない。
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

/// 「相手とバージョンが違います（自分 20261008-2100・相手 開発版）。」（`mine`・`theirs`はビルドの識別。`mine`が自分）。
/// ビルド番号が同じなら「相手とファイルの中身が違います。」。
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

/// ビルド違いの2行を1つの文字列にしたもの。ゲームのスレッドでは呼ばない。
pub fn other_build_text_in(lang: Lang, mine: u32, theirs: u32) -> String {
    let mut l = LineBuf::new();
    other_build_line(&mut l, lang, mine, theirs);
    format!("{}{}", l.as_str(), T_OTHER_VER_NEXT.get(lang))
}

/// `other_build_text_in`の日本語（`other_version_text`と同じ使い方）。
pub fn other_build_text(mine: u32, theirs: u32) -> String {
    other_build_text_in(Lang::Ja, mine, theirs)
}

/// 「30 分」（`code::span_text`と同じ文字。ASCIIの数字と「分」「秒」）。毎tick組む行にも使うので確保しない。
/// 2つが同じ文字を出すことは`the_span_matches_the_code_text`が検査する。
fn push_span(line: &mut LineBuf, lang: Lang, secs: u64) {
    if secs >= 60 && secs.is_multiple_of(60) {
        line.push_u32(u32::try_from(secs / 60).unwrap_or(u32::MAX))
            .push_str(T_SPAN_MIN.get(lang));
    } else {
        line.push_u32(u32::try_from(secs).unwrap_or(u32::MAX))
            .push_str(T_SPAN_SEC.get(lang));
    }
}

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

/// メニューの下半分の状況の行（最大`STATUS_ROWS`）。接続済み・終了済みの状態はその行だけ。戻り値は行数。
fn status_lines(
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
        Conn::Unmatched(why) => {
            unmatched_line(&mut out[0], lang, why);
            out[1].clear().push_str(T_AGAIN.get(lang));
            warn[0] = true;
            warn[1] = true;
            2
        }
        Conn::OtherVersion { theirs } => {
            other_version_line(&mut out[0], lang, PROTO_VER, theirs);
            out[1].clear().push_str(T_OTHER_VER_NEXT.get(lang));
            warn[0] = true;
            warn[1] = true;
            2
        }
        Conn::OtherBuild { theirs } => {
            other_build_line(&mut out[0], lang, wire_build(), theirs);
            out[1].clear().push_str(T_OTHER_VER_NEXT.get(lang));
            warn[0] = true;
            warn[1] = true;
            2
        }
        Conn::Desynced => {
            out[0].clear().push_str(T_DESYNC.get(lang));
            out[1].clear().push_str(T_DESYNC_NEXT.get(lang));
            warn[0] = true;
            warn[1] = true;
            2
        }
        Conn::Ended | Conn::Finished => {
            out[0].clear().push_str(if conn == Conn::Ended {
                T_ENDED.get(lang)
            } else {
                T_FINISHED.get(lang)
            });
            out[1].clear().push_str(T_AGAIN.get(lang));
            warn[0] = true;
            warn[1] = true;
            2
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
/// 自分が選択済みなら「相手が「妖怪 対 妖怪」を選ぶのを待っています（閉じるまで9:59）」。
fn found_line(line: &mut LineBuf, lang: Lang, ready: bool, left_secs: u32) {
    line.clear().push_str(if ready {
        T_FOUND_READY.get(lang)
    } else {
        T_FOUND.get(lang)
    });
    push_left(line, lang, left_secs);
}

/// 左上の行が、マッチ中の行と同じ置き場・文字（GDIの小さい文字。上の枠の左）で描く1行かどうか。
/// 待っている間（ルームで待つ・接続コードで待つ）の行がそうなる。
/// 真のとき`corner_lines`は1行だけ返し、その行が帯の行。
/// 接続の手順が時間切れで作り直されている間（`stall`が`Some`）は偽（ゲームの文字の警告。`stall_block`）。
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallWhy {
    /// 10秒のあいだ相手から1通も届かなかった（`FailReason::NothingReceived`）。自分のコードへの跳ね返り（`FailReason::SameNonce`）も相手からは何も届いていないので同じ扱いにする。
    NothingReceived,
    NoHandshake,
    /// 作り直しの前に出す予告（`Stall::predicted`）。相手のコードを読んだ時点で両方が直接接続できないネットワーク種別と分かったときに出す。手順は止めずに続ける（予測が外れることがある）。
    Predicted,
}

/// 接続の手順が1回以上時間切れになって作り直されている間（または両方が直接接続できないネットワーク種別と分かった間）に左上へ出す警告の材料（`stall_block`）。
/// 作り直しが0回の間は`None`（今の小さい文字の1行のまま）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stall {
    pub why: StallWhy,
    /// 出す文の種類（自分と相手のネットワーク種別から。`nat::choose`）。
    pub fail: FailKind,
}

impl Stall {
    /// `Link::restarts()`から。作り直しが1回以上で理由が作り直す種類のときだけ`Some`（バージョン違いは作り直さず`Conn::OtherVersion`の行へ行く）。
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

    /// 作り直しの前の予告。両方がシンメトリックと分かったときだけ`Some`（ほかのネットワーク種別は作り直しを待つ）。
    pub fn predicted(fail: FailKind) -> Option<Stall> {
        (fail == FailKind::BothSymmetric).then_some(Stall {
            why: StallWhy::Predicted,
            fail,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StallRoute {
    Code,
    Room,
}

/// 警告を出す場面かどうか。セッションが今の相手へ接続しに行っている場面だけ（接続コードの経路は`Replied`・`Linking`、ルームの経路は`RoomLinking`）。
/// コードを作って返事を待つ間（`Offered`）とルームで相手を待つ間（`RoomWaiting`）は、セッションが今の相手に接続しに行っていない。
/// 候補の無いセッションや前の相手のセッションの作り直しの数が残っているだけなので、偽の警告を出さず帯の1行のままにする。
/// 取りやめた後（`Idle`）とルームに入る前（`RoomJoining`）も出さない。
fn stall_route(note: &Note, stall: Option<Stall>) -> Option<(Stall, StallRoute)> {
    let st = stall?;
    match note.state {
        CodeState::Replied | CodeState::Linking => Some((st, StallRoute::Code)),
        CodeState::RoomLinking => Some((st, StallRoute::Room)),
        // 観戦者は対戦する側のセッションの「作り直しの数」を持たない。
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

/// 相手から届いているのに接続できず（`StallWhy::NoHandshake`）ネットワーク種別からは原因が言えないときの3行（理由・次にすること・READMEの項）。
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
    l1.push_str(if route == StallRoute::Room {
        T_STALL_NEXT_ROOM.get(lang)
    } else {
        T_STALL_NEXT_CODE.get(lang)
    });
    l2.push_str(T_STALL_REF.get(lang));
    3
}

/// 接続できなかったときの文（見出し・理由・次にすること・READMEの項の行）。戻り値は行数。
fn fail_block(out: &mut [LineBuf; STALL_ROWS], lang: Lang, fail: FailKind) -> usize {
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

/// 警告の最大の行数（見出し・理由・次にすること2行・READMEの項）。
pub const STALL_ROWS: usize = 5;

/// 接続の手順が時間切れで作り直されている間（または両方が直接接続できないと分かった間）の左上の警告。ゲームの文字の最大`STALL_ROWS`行で、全部`RowStyle::Warn`。
/// 戻り値は行数。警告の場面でなければ0で、そのとき左上は`corner_lines`が決める（`corner_lines`はこの場面で0を返す）。
///
/// 文は`nat::FailKind`の4通り。
/// ただし相手から届いているのに接続できず（`StallWhy::NoHandshake`）型から原因が言えないときは、「届きません」と言うと事実と違う。
/// そのため別の3行（理由・待った時間と次にすること・READMEの5）にする。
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

/// 対戦の後に接続が終わって「妖怪 対 妖怪」へ戻す間とその後の左上の2行（`Conn::Finished`の2行の1行目を理由にしたもの）。
/// 戻した先で次にすることは今までどおり`T_AGAIN`。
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

/// 左上に出す行（メニューを閉じている間。最大2行）。戻り値は行数。
/// 成立していれば1行（接続した行）。成立したら両者が自動で難易度の画面まで進む（`ui_entry::advance`）ので次にすることは出さない。
/// 接続したが成立の前なら2行（見つかった・待っている行と次にすること）。待っているなら1行（待った時間。置き場は`corner_is_band`）。終わっていれば2行。何も無ければ0。
/// 待っている間でも接続の手順が時間切れで作り直されていれば（`stall`が`Some`）警告の2行（`stall_lines`）。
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
        Conn::Unmatched(why) => {
            unmatched_line(&mut out[0], lang, why);
            out[1].push_str(T_AGAIN.get(lang));
            styles[0] = RowStyle::Warn;
            styles[1] = RowStyle::Warn;
            2
        }
        Conn::OtherVersion { theirs } => {
            other_version_line(&mut out[0], lang, PROTO_VER, theirs);
            out[1].push_str(T_OTHER_VER_NEXT.get(lang));
            styles[0] = RowStyle::Warn;
            styles[1] = RowStyle::Warn;
            2
        }
        Conn::OtherBuild { theirs } => {
            other_build_line(&mut out[0], lang, wire_build(), theirs);
            out[1].push_str(T_OTHER_VER_NEXT.get(lang));
            styles[0] = RowStyle::Warn;
            styles[1] = RowStyle::Warn;
            2
        }
        Conn::Desynced => {
            out[0].push_str(T_DESYNC.get(lang));
            out[1].push_str(T_DESYNC_NEXT.get(lang));
            styles[0] = RowStyle::Warn;
            styles[1] = RowStyle::Warn;
            2
        }
        Conn::Ended | Conn::Finished => {
            out[0].push_str(if conn == Conn::Ended {
                T_ENDED.get(lang)
            } else {
                T_FINISHED.get(lang)
            });
            out[1].push_str(T_AGAIN.get(lang));
            styles[0] = RowStyle::Warn;
            styles[1] = RowStyle::Warn;
            2
        }
        Conn::Waiting => {
            // 接続の手順が時間切れで作り直されている間は小さい1行でなくゲームの文字の警告になる（`stall_block`。複数行なのでここでは返さない）。
            if stall_route(note, stall).is_some() {
                return 0;
            }
            match note.state {
                CodeState::Idle | CodeState::SpectateIdle => {
                    // ルームの待ちが断り・失敗で終わった後はその理由と次にすることを出す（ルームで待つ間に別のモードで遊んでいた側が知る）。コードの経路の断りは出さない。観戦が終わった後の理由も同じ。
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
                    out[0].push_str(match (note.state == CodeState::RoomLinking, note.random) {
                        (true, true) => T_RANDOM_LINKING.get(lang),
                        (true, false) => T_ROOM_LINKING.get(lang),
                        (false, _) => T_ROOM_JOINING.get(lang),
                    });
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
                // 待っている間の行は1行だけ（次にすることの2行目は付けない）。描くときはマッチ中の行と同じ置き場・文字（`corner_is_band`）。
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
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HudView {
    /// 遅れ（rollbackなら今のD・delay方式なら今の遅れ。自分か相手がCtrl＋数字で変えて決まった値・要求している値があればそれ）。
    pub latency: Option<u8>,
    pub rtt_ms: Option<u32>,
    /// 推奨値（`Connected::recommend_now`。RTTが測れていなければ`None`で出さない）。
    pub recommend: Option<u8>,
    pub rewind: Option<u32>,
    /// autoのフラグが立っているかどうか。立っていれば括弧の中を推奨値でなく`A`にする。ホストは自分のフラグ・ゲストはホストのフラグか自分の要求（`Connected::shown_auto`）。
    pub auto: bool,
    /// キャラセレクトの行のとき先頭に出す同期方式（「rollback・Delay 2F (A)  ping 33ms」）。マッチ中は `None`（形式は右端の `rollback N` で分かる。delay 方式のマッチは出さない）。
    pub format: Option<Mode>,
    /// キャラセレクトの行で、このペアがrollbackへ切り替えられない（片方がrollbackができない）。
    /// `format`がdelay方式のときは表記を「delay only」にする（Tabが効かないことが画面から分かるように）。
    pub delay_only: bool,
}

/// 「Delay NF (推奨F)  ping NNms  rollback N」。一時停止の間も同じ形。
/// autoのフラグが立っていれば括弧の中は`A`（推奨値は出さない。pingが測れていなくても出す）。
/// キャラセレクトの行は先頭に「rollback・」か「delay・」が付き、末尾の`rollback N`は無い。
/// 推奨はRTTが測れていなければ括弧ごと出さない。
/// `rewind`が`None`（delay方式）なら`rollback`は出さない。pingが測れていなければ`ping -`。
/// 描くときはASCIIだけの行をGDIの文字で描く（`ui_layout::push_text_plain`。幅は`every_match_line_fits_before_the_timer`）。
pub fn hud_line(line: &mut LineBuf, lang: Lang, h: &HudView) {
    line.clear();
    if let Some(m) = h.format {
        line.push_str(match (m, h.delay_only) {
            (Mode::Rollback, _) => T_FORMAT_ROLLBACK.get(lang),
            (Mode::Delay, false) => T_FORMAT_DELAY.get(lang),
            (Mode::Delay, true) => T_FORMAT_DELAY_ONLY.get(lang),
        })
        .push_str(T_HUD_FORMAT_SEP.get(lang));
    }
    line.push_str(T_HUD_DELAY.get(lang));
    line.push_char(' ');
    match h.latency {
        Some(d) => {
            line.push_u32(u32::from(d))
                .push_str(T_FRAMES_MARK.get(lang));
        }
        None => {
            line.push_char('-');
        }
    }
    if h.auto {
        line.push_str(T_HUD_RECOMMEND_OPEN.get(lang))
            .push_str(T_HUD_AUTO_MARK.get(lang))
            .push_str(T_HUD_RECOMMEND_CLOSE.get(lang));
    } else if let Some(r) = h.recommend {
        line.push_str(T_HUD_RECOMMEND_OPEN.get(lang))
            .push_u32(u32::from(r))
            .push_str(T_FRAMES_MARK.get(lang))
            .push_str(T_HUD_RECOMMEND_CLOSE.get(lang));
    }
    line.push_str(T_HUD_PING.get(lang));
    match h.rtt_ms {
        Some(r) => {
            line.push_u32(r).push_str(T_HUD_MS.get(lang));
        }
        None => {
            line.push_char('-');
        }
    }
    if let Some(r) = h.rewind {
        line.push_str(T_HUD_REWIND.get(lang)).push_u32(r);
    }
}

/// 対戦する2人の間の状態（観戦の流れの`Stats`の記録の最新の値）。観戦者の行に出す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerStats {
    pub ping_ms: Option<u16>,
    pub latency: u8,
    pub rollback: Option<u8>,
}

impl PeerStats {
    pub fn from_record(ping_ms: u16, latency: u8, rollback: u8) -> PeerStats {
        PeerStats {
            ping_ms: (ping_ms != crate::wire::STATS_PING_UNKNOWN).then_some(ping_ms),
            latency,
            rollback: (rollback != crate::wire::STATS_ROLLBACK_NONE).then_some(rollback),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WatchHudView {
    /// ホストが送信した対戦する2人の間の状態（最新の値。まだ受けていなければ`None`で前半を出さない）。
    pub stats: Option<PeerStats>,
    /// 使う直前に溜まっていたマッチのフレームの数（直近の期間の最大）。
    pub delay_frames: u32,
    pub fast_forward: bool,
}

/// 画面の行に出す値の頭打ち（これで桁の数が決まり行の最長の文字数も決まる）。pingは999 msまで・ほかは99まで。
pub const WATCH_PING_MAX: u32 = 999;
pub const WATCH_COUNT_MAX: u32 = 99;

/// 観戦者のマッチ中の通信の状態の行: 「ping 14ms Delay 1F Rollback 2 Watch delay 3」。`stats`を受けるまでは「Watch delay 3」だけ（先頭の空白は落とす）。
/// delay方式のマッチは`Rollback`を出さない。pingが測れていなければ`ping -`（`hud_line`と同じ）。早送りの間は後ろに「 >>」。
/// 値は桁が増えて行が下の枠の左から溢れないよう頭打ちする（ping 999・ほかは99）。
/// ふつうの文字では収まらないので小さい文字（`ui_layout::push_text_small`）で描く。
/// 幅の検査は`the_watch_line_fits_the_bottom_band_in_the_small_font`。
pub fn watch_hud_line(line: &mut LineBuf, lang: Lang, h: &WatchHudView) {
    line.clear();
    if let Some(s) = h.stats {
        line.push_str(T_HUD_WATCH_PING.get(lang));
        match s.ping_ms {
            Some(p) => {
                line.push_u32(u32::from(p).min(WATCH_PING_MAX))
                    .push_str(T_HUD_MS.get(lang));
            }
            None => {
                line.push_char('-');
            }
        }
        line.push_str(T_HUD_WATCH_DELAY.get(lang))
            .push_u32(u32::from(s.latency).min(WATCH_COUNT_MAX))
            .push_str(T_FRAMES_MARK.get(lang));
        if let Some(r) = s.rollback {
            line.push_str(T_HUD_WATCH_ROLLBACK.get(lang))
                .push_u32(u32::from(r).min(WATCH_COUNT_MAX));
        }
        line.push_str(T_HUD_WATCH.get(lang));
    } else {
        // 先頭の空白（区切り）は前半があるときだけ。
        line.push_str(T_HUD_WATCH.get(lang).trim_start());
    }
    line.push_u32(h.delay_frames.min(WATCH_COUNT_MAX));
    if h.fast_forward {
        line.push_str(T_HUD_WATCH_FF.get(lang));
    }
}
/// 試合中の名前の帯の1行: 1Pは「1P 名前」（上の枠の左）、2Pは「名前 2P」（上の枠の右。右寄せ）。`name`はHELLOで交換した名前（UTF-8の32バイトまで）。制御文字は`?`にする。
/// 長さは文字の枠の数（半角1・全角2。`overlay::glyph_cells`）で数え`HUD_NAME_CELLS`までに切る。
/// ラベルは残す。右の帯は右寄せなので後ろ（ラベル）を切るとサイドが読めなくなる。
/// 表に無い全角の文字は描くと1枠の`?`になる。そのため枠の数は多めに見積もる側に寄せている。
pub fn name_band_line(line: &mut LineBuf, lang: Lang, seat: Seat, name: &[u8]) {
    line.clear();
    let label = match seat {
        Seat::P1 => T_HUD_SEAT_1.get(lang),
        Seat::P2 => T_HUD_SEAT_2.get(lang),
    };
    if seat == Seat::P1 {
        line.push_str(label).push_char(' ');
    }
    let mut cells = 0u32;
    for c in core::str::from_utf8(name).unwrap_or("").chars() {
        let c = if c.is_control() { '?' } else { c };
        cells += crate::overlay::glyph_cells(c);
        if cells > crate::ui_layout::HUD_NAME_CELLS {
            break;
        }
        line.push_char(c);
    }
    if seat == Seat::P2 {
        line.push_char(' ').push_str(label);
    }
}

/// `name_band_line`が作った行`line`の中のサイドの表記（「1P」「2P」）のバイトの範囲。1Pの帯は先頭・2Pの帯は末尾。
/// 色を付ける2文字を描く側が取り出すのに使う。表記は日英で同じ（検査で保証する）ので言語は取らない。
pub fn name_band_label_range(seat: Seat, line: &str) -> Option<core::ops::Range<usize>> {
    match seat {
        Seat::P1 => line
            .starts_with(T_HUD_SEAT_1.ja)
            .then(|| 0..T_HUD_SEAT_1.ja.len()),
        Seat::P2 => line
            .ends_with(T_HUD_SEAT_2.ja)
            .then(|| line.len() - T_HUD_SEAT_2.ja.len()..line.len()),
    }
}

/// 直近`REWIND_WINDOW`フレームのうち1フレームでいちばん長く巻き戻したフレーム数（「戻し」）。1フレームごとに`push`する。60フレーム = 約1秒。
pub const REWIND_WINDOW: usize = 60;

#[derive(Debug, Clone, Copy)]
pub struct RewindWindow {
    ring: [u8; REWIND_WINDOW],
    next: usize,
}

impl Default for RewindWindow {
    fn default() -> Self {
        RewindWindow::new()
    }
}

impl RewindWindow {
    pub const fn new() -> RewindWindow {
        RewindWindow {
            ring: [0; REWIND_WINDOW],
            next: 0,
        }
    }

    pub fn push(&mut self, frames: u32) {
        if let Some(s) = self.ring.get_mut(self.next) {
            *s = u8::try_from(frames).unwrap_or(u8::MAX);
        }
        self.next = (self.next + 1) % REWIND_WINDOW;
    }

    pub fn max(&self) -> u32 {
        self.ring.iter().copied().max().map_or(0, u32::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::{AtlasSpec, ui_glyphs};
    use crate::ui_layout::ALIGN_RIGHT;

    const Z: u16 = 0x0001;
    const X: u16 = 0x0002;
    const ESC: u16 = 0x0008;
    const UP: u16 = 0x0010;
    const DOWN: u16 = 0x0020;
    const LEFT: u16 = 0x0040;
    const RIGHT: u16 = 0x0080;

    fn ini() -> Shape {
        Shape {
            mode: Mode::Rollback,
            delay: 1,
        }
    }

    #[test]
    fn split_ask_lines_name_the_seat_and_the_key_with_the_count_in_both_languages_and_draw_in_the_glyph_table()
     {
        use crate::split_kb::Prompt;
        let glyphs = ui_glyphs();
        let names = ["Z", "X", "Shift", "↑", "↓", "←", "→"];
        for lang in [Lang::Ja, Lang::En] {
            let mut all = Vec::new();
            for (i, name) in names.iter().enumerate() {
                let i = i as u8;
                let (n1, p1) = split_ask_lines(Prompt::P1(i), lang);
                let (n2, p2) = split_ask_lines(Prompt::P2(i), lang);
                assert_eq!((n1, n2), (2, 2), "聞く間は 2 行");
                assert!(
                    p1[0].0.contains("1P") && !p1[0].0.contains("2P"),
                    "{lang:?}"
                );
                assert!(
                    p2[0].0.contains("2P") && !p2[0].0.contains("1P"),
                    "{lang:?}"
                );
                for line in [p1[0].0, p2[0].0] {
                    assert!(line.contains(name), "{lang:?}: {line}");
                    assert!(
                        line.contains(&format!("({}/7)", i + 1))
                            || line.contains(&format!("（{}/7）", i + 1)),
                        "{lang:?}: {line}"
                    );
                }
                assert_eq!(p1[1], p2[1], "2 行目は 1P・2P で同じ");
                assert!(p1[1].0.contains("Esc"));
                all.push(p1[0].0);
                all.push(p2[0].0);
            }
            all.sort_unstable();
            all.dedup();
            assert_eq!(all.len(), 14, "{lang:?}: 全部の段の文が違う");
            let (nr, rel) = split_ask_lines(Prompt::Release, lang);
            assert_eq!(nr, 1, "離す案内は 1 行");
            assert!(!all.contains(&rel[0].0));
            all.push(rel[0].0);
            all.push(split_ask_lines(Prompt::P1(0), lang).1[1].0);
            for text in all {
                assert!(
                    text.chars().all(|c| glyphs.contains(&c)),
                    "文字の表に無い文字: {text}"
                );
            }
        }
        assert_eq!(
            split_ask_lines(Prompt::P1(0), Lang::Ja).1[0].0,
            "1PのキーボードでZを押してください。（1/7）"
        );
        assert_eq!(
            split_ask_lines(Prompt::P2(6), Lang::Ja).1[0].0,
            "2Pのキーボードで→を押してください。（7/7）"
        );
        assert_eq!(
            split_ask_lines(Prompt::P1(2), Lang::En).1[0].0,
            "Press Shift on the 1P keyboard. (3/7)"
        );
        assert_eq!(
            split_ask_lines(Prompt::P1(0), Lang::Ja).1[1].0,
            "パッドのボタンかEscでキーボードを分けずに遊ぶ"
        );
        assert_eq!(
            split_ask_lines(Prompt::Release, Lang::Ja).1[0].0,
            "キーを離してください。"
        );
        // 範囲外の添字でも例外を出さない。
        assert_eq!(split_ask_lines(Prompt::P1(9), Lang::Ja).1[0].0, "");
    }

    fn input(word: u16, note: Note, conn: Conn) -> TickIn {
        TickIn {
            word,
            note,
            conn,
            text: TextIn::NONE,
        }
    }

    fn quiet() -> Note {
        Note::default()
    }

    /// 設定の「ラベル　値」の行のラベル部分（見出しの中でいちばん長い「プレイヤー名」に値の始まりを揃えた形）。
    fn lab(label: Tx, lang: Lang) -> String {
        let mut l = LineBuf::new();
        push_label(&mut l, lang, label, cells_of(T_NAME.get(lang)));
        l.as_str().to_string()
    }

    /// 名前の行が無いとき（いちばん長いのが「同期方式」）の`lab`。
    fn lab8(label: Tx, lang: Lang) -> String {
        let mut l = LineBuf::new();
        push_label(&mut l, lang, label, cells_of(T_FORMAT.get(lang)));
        l.as_str().to_string()
    }

    struct Driver {
        m: Menu,
        note: Note,
        conn: Conn,
        cmds: Vec<Cmd>,
    }

    impl Driver {
        fn new() -> Driver {
            let mut m = Menu::new(ini());
            m.open(0);
            Driver {
                m,
                note: quiet(),
                conn: Conn::Waiting,
                cmds: Vec::new(),
            }
        }

        fn tap(&mut self, key: u16) -> TickOut {
            let down = self.m.tick(&input(key, self.note, self.conn));
            self.cmds.extend(down.cmd);
            let up = self.m.tick(&input(0, self.note, self.conn));
            self.cmds.extend(up.cmd);
            down
        }

        fn rows(&self) -> MenuRows {
            let mut r = MenuRows::new();
            self.m.render(self.conn, &self.note, 1_000_000, &mut r);
            r
        }

        fn text(&self) -> Vec<String> {
            let r = self.rows();
            r.lines[..r.len]
                .iter()
                .map(|l| l.as_str().to_string())
                .collect()
        }
    }

    #[test]
    fn opening_ignores_the_held_key_and_holds_the_game() {
        let mut m = Menu::new(ini());
        assert!(!m.is_active());
        assert!(
            !m.tick(&input(Z, quiet(), Conn::Waiting)).hold_game,
            "閉じている間は握らない"
        );
        m.open(Z);
        assert!(m.is_active());
        let out = m.tick(&input(Z, quiet(), Conn::Waiting));
        assert_eq!(
            out,
            TickOut {
                cmd: None,
                hold_game: true,
                answer: None
            }
        );
        m.tick(&input(0, quiet(), Conn::Waiting));
        let out = m.tick(&input(Z, quiet(), Conn::Waiting));
        assert_eq!(out.cmd, Some(Cmd::Create));
    }

    #[test]
    fn up_down_and_decide_choose_items() {
        let mut d = Driver::new();
        assert_eq!(d.m.cursor, 0);
        d.tap(DOWN);
        assert_eq!(d.m.cursor, 1);
        for _ in 0..6 {
            d.tap(DOWN);
        }
        assert_eq!(d.m.cursor, 7, "戻る");
        d.tap(DOWN);
        assert_eq!(d.m.cursor, 0, "下の端で折り返す");
        d.tap(UP);
        assert_eq!(d.m.cursor, 7, "上の端で折り返す");
        for _ in 0..6 {
            d.tap(UP);
        }
        assert_eq!(d.m.cursor, 1);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::Paste]);
        d.tap(UP);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::Paste, Cmd::Create]);
        d.tap(0x1000);
        assert_eq!(d.cmds.last(), Some(&Cmd::Create));
        assert!(!d.text().iter().any(|l| l.contains(T_CANCEL.ja)));
        d.note.state = CodeState::Offered;
        assert!(d.text().iter().any(|l| l.contains(T_CANCEL.ja)));
        for _ in 0..3 {
            d.tap(DOWN);
        }
        d.tap(Z);
        assert_eq!(d.cmds.last(), Some(&Cmd::Cancel));
        d.tap(DOWN);
        assert!(d.m.is_active());
        d.tap(Z);
        assert!(!d.m.is_active());
        for key in [X, ESC] {
            let mut d = Driver::new();
            d.tap(key);
            assert!(!d.m.is_active(), "key {key:#x}");
        }
    }

    #[test]
    fn closing_feeds_zero_until_the_word_is_zero() {
        let mut m = Menu::new(ini());
        m.open(0);
        assert!(m.tick(&input(X, quiet(), Conn::Waiting)).hold_game);
        for _ in 0..10 {
            let out = m.tick(&input(X, quiet(), Conn::Waiting));
            assert!(out.hold_game && m.is_active(), "X を押している間は返さない");
        }
        let out = m.tick(&input(0, quiet(), Conn::Waiting));
        assert!(out.hold_game, "語が 0 になった tick も 0 を流す");
        assert!(!m.is_active());
        assert!(!m.tick(&input(0, quiet(), Conn::Waiting)).hold_game);
        let mut m = Menu::new(ini());
        m.open(0);
        m.tick(&input(X, quiet(), Conn::Waiting));
        let mut held = 1;
        while m.is_active() {
            held += 1;
            assert!(held < 1000, "上限で返らない");
            m.tick(&input(0x0010, quiet(), Conn::Waiting));
        }
        assert_eq!(
            held,
            CLOSE_MAX_TICKS + 2,
            "閉じ始めてから上限の tick 後に返す"
        );
    }

    #[test]
    fn connecting_closes_the_menu_and_a_connected_menu_has_only_back() {
        let mut d = Driver::new();
        d.conn = Conn::Connected {
            seat: Seat::P1,
            host: false,
            shape: Some((Mode::Rollback, 1)),
            watch_off: false,
        };
        let out = d.m.tick(&input(Z, quiet(), d.conn));
        assert!(out.hold_game, "つながった tick もゲームへ返さない");
        assert_eq!(out.cmd, None, "つながった tick の決定は指示にしない");
        d.m.tick(&input(0, quiet(), d.conn));
        assert!(!d.m.is_active());
        let mut d2 = Driver::new();
        d2.conn = d.conn;
        let mut m = Menu::new(ini());
        m.open(0);
        let mut rows = MenuRows::new();
        m.render(d2.conn, &quiet(), 0, &mut rows);
        let texts: Vec<_> = rows.lines[..rows.len].iter().map(LineBuf::as_str).collect();
        assert!(texts.iter().any(|l| l.contains(T_BACK.ja)));
        assert!(
            !texts
                .iter()
                .any(|l| l.contains(T_CREATE.ja) || l.contains(T_PASTE.ja))
        );
        assert!(
            texts
                .iter()
                .any(|l| l.contains("接続しました。あなたは1Pです。"))
        );
        let mut m = Menu::new(ini());
        m.open(0);
        m.render(Conn::Ended, &quiet(), 0, &mut rows);
        let texts: Vec<_> = rows.lines[..rows.len].iter().map(LineBuf::as_str).collect();
        assert!(texts.iter().any(|l| l.contains(T_ENDED.ja)));
        assert!(texts.contains(&T_AGAIN.ja), "{texts:?}");
        assert!(!texts.contains(&T_RESTART.ja), "{texts:?}");
        assert!(!texts.iter().any(|l| l.contains(T_CREATE.ja)));
    }

    #[test]
    fn ended_lines_say_connect_again_and_only_setup_failures_say_restart() {
        let mut out = [LineBuf::new(); 2];
        let mut st = [RowStyle::Normal; 2];
        for conn in [
            Conn::Ended,
            Conn::Finished,
            Conn::Unmatched(NoMatch::TimedOut),
            Conn::Unmatched(NoMatch::PeerHasNoGate),
            Conn::Unmatched(NoMatch::PeerLeft),
        ] {
            let n = corner_lines(conn, &quiet(), 0, None, Lang::Ja, &mut out, &mut st);
            assert_eq!(n, 2, "{conn:?}");
            assert_eq!(out[1].as_str(), T_AGAIN.ja, "{conn:?}");
            assert!(conn.is_end(), "{conn:?}");
        }
        assert!(Conn::OtherVersion { theirs: 0 }.is_end());
        for conn in [
            Conn::Waiting,
            Conn::Connected {
                seat: Seat::P1,
                host: false,
                shape: None,
                watch_off: false,
            },
            Conn::Found {
                seat: Seat::P1,
                shape: None,
                ready: false,
                left_secs: 1,
            },
        ] {
            assert!(!conn.is_end(), "{conn:?}");
        }
        let mut lines = [LineBuf::new(); STATUS_ROWS];
        let mut warn = [false; STATUS_ROWS];
        let note = |event| Note {
            event,
            paste_len: 77,
            ..quiet()
        };
        let k = event_lines(&note(Event::Ended), Lang::Ja, &mut lines, &mut warn);
        assert_eq!(lines[k - 1].as_str(), T_AGAIN.ja);
        let k = event_lines(&note(Event::Internal), Lang::Ja, &mut lines, &mut warn);
        assert_eq!(
            lines[k - 1].as_str(),
            T_RESTART.ja,
            "準備の失敗は起動し直し"
        );
        let k = event_lines(&note(Event::Spent), Lang::Ja, &mut lines, &mut warn);
        let got: Vec<&str> = lines[..k].iter().map(LineBuf::as_str).collect();
        assert_eq!(
            got,
            [
                "貼り付けたコードの文字数 77 文字",
                T_SPENT.ja,
                T_EXPIRED_NEXT.ja
            ],
            "前のつながりのコードの断り"
        );
        assert!(warn[..k].iter().all(|w| *w));
    }

    #[test]
    fn left_right_change_the_format_and_the_delay_only_on_their_rows() {
        use crate::delay_pick::DelayChoice::{Auto, Fixed};
        let mut d = Driver::new();
        d.tap(RIGHT);
        d.tap(LEFT);
        assert!(d.cmds.is_empty());
        let sel = d.m.shape();
        assert_eq!(
            (sel.mode, sel.delay, sel.touched),
            (Mode::Rollback, Fixed(1), false)
        );
        d.cursor_to(Item::Format);
        let t = d.text().join("\n");
        assert!(t.contains("同期方式　◀ rollback ▶"), "{t}");
        assert!(t.contains("ディレイ　◀ 1F ▶"), "{t}");
        d.tap(LEFT);
        assert!(d.cmds.is_empty(), "{:?}", d.cmds);
        d.tap(RIGHT);
        d.tap(RIGHT);
        assert_eq!(d.cmds, vec![Cmd::Shape(Pick::Delay, Fixed(1))]);
        assert!(d.text().join("\n").contains("同期方式　◀ delay ▶"));
        d.tap(LEFT);
        assert_eq!(d.cmds[1], Cmd::Shape(Pick::Rollback(1), Fixed(1)));
        d.cmds.clear();
        d.tap(DOWN);
        for _ in 0..4 {
            d.tap(LEFT);
        }
        assert_eq!(
            d.cmds,
            vec![
                Cmd::Shape(Pick::Rollback(0), Fixed(0)),
                Cmd::Shape(Pick::Rollback(1), Auto),
            ]
        );
        assert!(d.text().join("\n").contains("ディレイ　◀ auto ▶"));
        d.cmds.clear();
        for _ in 0..12 {
            d.tap(RIGHT);
        }
        let seen: Vec<(Pick, crate::delay_pick::DelayChoice)> = d
            .cmds
            .iter()
            .map(|c| match c {
                Cmd::Shape(p, c) => (*p, *c),
                other => panic!("{other:?}"),
            })
            .collect();
        let want: Vec<_> = (0..=8u8).map(|k| (Pick::Rollback(k), Fixed(k))).collect();
        assert_eq!(seen, want, "auto → 0 → … → 8");
        assert_eq!(d.m.shape().delay, Fixed(8));
        assert!(d.text().join("\n").contains("ディレイ　◀ 8F ▶"));
        d.cmds.clear();
        d.tap(UP);
        d.tap(RIGHT);
        d.tap(DOWN);
        d.tap(LEFT);
        assert_eq!(
            d.cmds,
            vec![
                Cmd::Shape(Pick::Delay, Fixed(8)),
                Cmd::Shape(Pick::Delay, Fixed(7))
            ]
        );
        assert!(d.m.shape().touched);
    }

    #[test]
    fn left_right_change_the_seat_wish_only_on_its_row_and_only_while_idle() {
        let d = Driver::new();
        assert!(!d.text().iter().any(|l| l.contains("サイド　")));
        assert_eq!(d.m.seat(), None);
        let mut d = Driver::new();
        d.m = Menu::new(ini()).with_seat(SeatWish::P1);
        d.m.open(0);
        d.tap(RIGHT);
        d.cursor_to(Item::Seat);
        let t = d.text().join("\n");
        assert!(
            t.contains(&format!("{}◀ 1P ▶", lab8(T_SEAT, Lang::Ja))),
            "{t}"
        );
        d.cursor_to(Item::Format);
        d.tap(LEFT);
        assert!(d.cmds.iter().all(|c| !matches!(c, Cmd::Seat(_))));
        assert_eq!(d.m.seat(), Some(SeatWish::P1));
        d.cmds.clear();
        d.tap(UP);
        for _ in 0..3 {
            d.tap(RIGHT);
        }
        assert_eq!(
            d.cmds,
            vec![Cmd::Seat(SeatWish::P2), Cmd::Seat(SeatWish::Any)]
        );
        let t = d.text().join("\n");
        assert!(
            t.contains(&format!("{}◀ おまかせ ▶", lab8(T_SEAT, Lang::Ja))),
            "{t}"
        );
        for _ in 0..4 {
            d.tap(LEFT);
        }
        assert_eq!(
            d.cmds[2..],
            [Cmd::Seat(SeatWish::P2), Cmd::Seat(SeatWish::P1)]
        );
        assert_eq!(d.m.seat(), Some(SeatWish::P1));
        d.note.state = CodeState::Offered;
        assert!(
            !d.text().iter().any(|l| l.contains("サイド　")),
            "{:?}",
            d.text()
        );
        assert_eq!(d.m.seat(), Some(SeatWish::P1));
        d.note.state = CodeState::Idle;
        assert!(d.text().iter().any(|l| l.contains("サイド　")));
    }

    #[test]
    fn the_rows_start_from_the_ini_shape() {
        use crate::delay_pick::DelayChoice::{Auto, Fixed};
        let rows_of = |shape: Shape| {
            let mut m = Menu::new(shape);
            m.open(0);
            let mut d = Driver::new();
            d.m = m;
            d.cursor_to(Item::Format);
            d.text()
        };
        for (shape, fmt, delay) in [
            (
                Shape {
                    mode: Mode::Delay,
                    delay: 1,
                },
                "同期方式　◀ delay ▶",
                "ディレイ　◀ 1F ▶",
            ),
            (
                Shape {
                    mode: Mode::Rollback,
                    delay: 5,
                },
                "同期方式　◀ rollback ▶",
                "ディレイ　◀ 5F ▶",
            ),
            (
                Shape {
                    mode: Mode::Rollback,
                    delay: 0,
                },
                "同期方式　◀ rollback ▶",
                "ディレイ　◀ 0F ▶",
            ),
            (
                Shape {
                    mode: Mode::Rollback,
                    delay: 9,
                },
                "同期方式　◀ rollback ▶",
                "ディレイ　◀ 8F ▶",
            ),
        ] {
            let t = rows_of(shape);
            assert!(t.iter().any(|l| l.contains(fmt)), "{fmt}: {t:?}");
            assert!(t.iter().any(|l| l.contains(delay)), "{delay}: {t:?}");
        }
        let at_delay_row = |shape: Shape, key: u16| {
            let mut d = Driver::new();
            d.m = Menu::new(shape);
            d.m.open(0);
            d.cursor_to(Item::Delay);
            d.tap(key);
            d.cmds
        };
        let rb5 = Shape {
            mode: Mode::Rollback,
            delay: 5,
        };
        assert_eq!(
            at_delay_row(rb5, LEFT),
            vec![Cmd::Shape(Pick::Rollback(4), Fixed(4))]
        );
        assert_eq!(
            at_delay_row(rb5, RIGHT),
            vec![Cmd::Shape(Pick::Rollback(6), Fixed(6))]
        );
        let mut d = Driver::new();
        d.m = Menu::new(rb5).with_start_auto(true);
        d.m.open(0);
        d.cursor_to(Item::Format);
        assert!(d.text().iter().any(|l| l.contains("ディレイ　◀ auto ▶")));
        assert!(d.cmds.is_empty() && !d.m.shape().touched);
        d.tap(RIGHT);
        assert_eq!(
            d.cmds,
            vec![Cmd::Shape(Pick::Delay, Auto)],
            "auto のまま形式だけ変える"
        );
        d.tap(LEFT);
        assert_eq!(d.cmds[1], Cmd::Shape(Pick::Rollback(5), Auto));
    }

    fn made_note() -> Note {
        let (head, tail) =
            Note::edges_of("AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_AbCdEfGhIjKlMnOpQrSt");
        Note {
            seq: 1,
            event: Event::Made,
            state: CodeState::Offered,
            code_len: 58,
            head,
            tail,
            since: 1_000_000 - 42,
            ..Note::default()
        }
    }

    #[test]
    fn after_creating_the_menu_shows_the_code_edges_and_the_clock() {
        let mut d = Driver::new();
        d.note = made_note();
        let t = d.text();
        assert!(
            t.contains(&"クリップボードにコピーしました。相手に送ってください。".to_string()),
            "{t:?}"
        );
        assert!(t.contains(&"AbCd…QrSt（58 文字）".to_string()), "{t:?}");
        assert!(
            t.contains(&"待機時間 0:42　有効期限の残り 29:18".to_string()),
            "{t:?}"
        );
        assert!(
            t.iter().any(|l| l.contains(T_PASTE_REPLY.ja)),
            "貼るが返すコードの名前になる"
        );
        assert!(
            !t.iter()
                .any(|l| l.contains(T_PASTE.ja) && !l.contains(T_PASTE_REPLY.ja))
        );
        let mut n = made_note();
        n.state = CodeState::Replied;
        n.event = Event::ReplyMade;
        d.note = n;
        let t = d.text();
        assert!(
            t.iter()
                .any(|l| l.contains(T_PASTE.ja) && !l.contains("返す"))
        );
    }

    /// 観戦コードのイベントの文: ホスト側は1行（断りの色でない）。観戦者の失敗は2行（理由と次にすること。項目の名前は「」で囲む）。
    #[test]
    fn the_watch_code_events_say_one_thing_and_the_next_step() {
        let lines = |ev: Event, lang: Lang| {
            let mut n = quiet();
            n.event = ev;
            let mut out = [LineBuf::new(); STATUS_ROWS];
            let mut w = [false; STATUS_ROWS];
            let k = event_lines(&n, lang, &mut out, &mut w);
            (
                out[..k]
                    .iter()
                    .map(|l| l.as_str().to_string())
                    .collect::<Vec<_>>(),
                w[..k].to_vec(),
            )
        };
        assert_eq!(
            lines(Event::SpectateCodeCopied, Lang::Ja),
            (
                vec!["観戦コードをコピーしました。".to_string()],
                vec![false]
            )
        );
        assert_eq!(
            lines(Event::SpectateCodeHostOnly, Lang::Ja),
            (
                vec!["観戦コードはホストの画面でコピーできます。".to_string()],
                vec![false]
            )
        );
        assert_eq!(
            lines(Event::SpectateCodePeerOff, Lang::Ja),
            (
                vec!["相手が観戦を許可していないので、観戦コードは作成できません。".to_string()],
                vec![false]
            )
        );
        // 観戦者への断り（LAN・ルームマッチで同じ文。どちらが許可していないかは出さない）。
        assert_eq!(
            lines(Event::WatchRefused, Lang::Ja),
            (
                vec![
                    "この試合は観戦できません（2人のどちらかが観戦を許可していません）。"
                        .to_string(),
                    "2人にHiganRTool.iniの[spectate]のenableを1にしてもらってください。"
                        .to_string()
                ],
                vec![true, true]
            )
        );
        assert_eq!(
            lines(Event::WatchRefused, Lang::En).0,
            [
                "This match cannot be watched (one player does not allow watching).",
                "Ask both players to set [spectate] enable to 1 in HiganRTool.ini."
            ]
        );
        assert_eq!(
            lines(Event::SpectateCodeNoLink, Lang::Ja).0,
            [
                "ホストに接続できませんでした。",
                "同じLANにいるか、ホストのポートが開いているかをチェックしてください。"
            ]
        );
        assert_eq!(
            lines(Event::SpectateCodeExpired, Lang::Ja).0,
            [
                "観戦コードの期限（30分）が切れています。",
                "ホストに新しい観戦コードをコピーしてもらってください。"
            ]
        );
        assert_eq!(
            lines(Event::SpectateCodeExpired, Lang::En).0[0],
            "The watch code has expired (30 min)."
        );
        const COPY_KEY: Tx = Tx {
            ja: "Ctrl+C",
            en: "Ctrl+C",
        };
        for (ev, item) in [
            (Event::SpectateCodeEmpty, T_SPECTATE_CODE_PASTE),
            (Event::SpectateCodeBroken, T_SPECTATE_CODE_PASTE),
            // ホストがコピーするキー（コピーはメニューの項目でなくCtrl+C）。
            (Event::SpectateCodeWrongKind, COPY_KEY),
            (Event::SpectateCodeClipWrite, COPY_KEY),
        ] {
            for lang in Lang::ALL {
                let (l, w) = lines(ev, lang);
                assert_eq!(l.len(), 2, "{ev:?}");
                assert!(w.iter().all(|x| *x), "{ev:?} が断りの色でない");
                assert!(l[1].contains(item.get(lang)), "{ev:?} {lang:?}: {l:?}");
            }
        }
        // 接続しに行った後の失敗だけを待ちが終わった後の左上へ残す（貼った直後の断りはメニューの中で読める）。
        assert!(Event::SpectateCodeNoLink.is_room_trouble());
        assert!(Event::SpectateCodeExpired.is_room_trouble());
        assert!(!Event::SpectateCodeBroken.is_room_trouble());
        assert!(!Event::SpectateCodeCopied.is_room_trouble());
        // 番号は末尾に足したもの（アトミック変数で渡す番号を前のイベントと取り違えない）。
        assert_eq!(Event::SpectateCodeCopied.code(), 46);
        assert_eq!(Event::from_code(52), Event::SpectateCodeExpired);
    }

    #[test]
    fn a_paste_shows_how_many_characters_arrived_and_why_it_was_refused() {
        let mut d = Driver::new();
        let mut n = quiet();
        n.event = Event::Short;
        n.paste_len = 7;
        d.note = n;
        let t = d.text();
        assert!(
            t.contains(&"貼り付けたコードの文字数 7 文字".to_string()),
            "{t:?}"
        );
        assert!(t.iter().any(|l| l.contains("短すぎます")), "{t:?}");
        let mut troubles = 0;
        for ev in EVENTS {
            let mut n = quiet();
            n.event = ev;
            n.paste_len = 100;
            let mut out = [LineBuf::new(); STATUS_ROWS];
            let mut w = [false; STATUS_ROWS];
            let k = event_lines(&n, Lang::Ja, &mut out, &mut w);
            if ev.is_trouble() {
                troubles += 1;
                assert!(k >= 2, "{ev:?} の文が {k} 行");
                assert!(w[..k].iter().all(|x| *x), "{ev:?} が断りの色でない");
            }
            if ev == Event::None {
                assert_eq!(k, 0);
            }
        }
        // イベントの数。足したら`EVENTS`と合わせて直す。
        assert_eq!(
            troubles, 50,
            "断り・失敗の出来事の数（増減したら文を見直す）"
        );
        let name = sanitize_name("テスト名".as_bytes(), |c| c != '名');
        let mut n = quiet();
        n.event = Event::ReplyMade;
        n.state = CodeState::Replied;
        n.paste_len = 100;
        n.name = name;
        d.note = n;
        let t = d.text();
        assert!(
            t.contains(&"相手「テスト?」のコードを読みました。".to_string()),
            "{t:?}"
        );
        assert!(t.contains(&"貼り付けたコードの文字数 100 文字".to_string()));
    }

    #[test]
    fn corner_lines_show_waiting_and_connected() {
        let mut out = [LineBuf::new(); 2];
        let mut st = [RowStyle::Normal; 2];
        assert_eq!(
            corner_lines(
                Conn::Waiting,
                &quiet(),
                0,
                None,
                Lang::Ja,
                &mut out,
                &mut st
            ),
            0
        );
        let n = corner_lines(
            Conn::Waiting,
            &made_note(),
            1_000_000,
            None,
            Lang::Ja,
            &mut out,
            &mut st,
        );
        assert_eq!(
            n, 1,
            "待っている間は 1 行だけ（次にすることの 2 行目は出さない）"
        );
        assert_eq!(out[0].as_str(), "接続コードで待機中 0:42 残り 29:18");
        assert!(out[1].is_empty());
        assert!(corner_is_band(Conn::Waiting, &made_note(), None));
        let conn = Conn::Connected {
            seat: Seat::P1,
            host: true,
            shape: Some((Mode::Rollback, 1)),
            watch_off: false,
        };
        let n = corner_lines(conn, &quiet(), 0, None, Lang::Ja, &mut out, &mut st);
        assert_eq!(n, 1);
        assert_eq!(
            out[0].as_str(),
            "接続しました。あなたは1P（ホスト）です。（rollback・delay 1）"
        );
        assert!(out[1].is_empty());
        let conn2 = Conn::Connected {
            seat: Seat::P2,
            host: false,
            shape: Some((Mode::Delay, 3)),
            watch_off: false,
        };
        corner_lines(conn2, &quiet(), 0, None, Lang::Ja, &mut out, &mut st);
        assert_eq!(
            out[0].as_str(),
            "接続しました。あなたは2Pです。（delay方式・delay 3）"
        );
        let conn3 = Conn::Connected {
            seat: Seat::P2,
            host: true,
            shape: Some((Mode::Delay, 2)),
            watch_off: false,
        };
        corner_lines(conn3, &quiet(), 0, None, Lang::Ja, &mut out, &mut st);
        assert_eq!(
            out[0].as_str(),
            "接続しました。あなたは2P（ホスト）です。（delay方式・delay 2）"
        );
        let n = corner_lines(Conn::Ended, &quiet(), 0, None, Lang::Ja, &mut out, &mut st);
        assert_eq!(n, 2);
        assert_eq!(st[0], RowStyle::Warn);
    }

    #[test]
    fn corner_lines_show_found_ready_and_unmatched() {
        let mut out = [LineBuf::new(); 2];
        let mut st = [RowStyle::Normal; 2];
        let found = |ready, left_secs| Conn::Found {
            seat: Seat::P2,
            shape: Some((Mode::Rollback, 1)),
            ready,
            left_secs,
        };
        let n = corner_lines(
            found(false, 599),
            &made_note(),
            0,
            None,
            Lang::Ja,
            &mut out,
            &mut st,
        );
        assert_eq!(n, 2);
        assert_eq!(out[0].as_str(), "相手が見つかりました（閉じるまで 9:59）");
        assert_eq!(out[1].as_str(), "「妖怪 対 妖怪」を選んでください。");
        assert_eq!(st, [RowStyle::Normal, RowStyle::Hint]);
        corner_lines(
            found(true, 61),
            &quiet(),
            0,
            None,
            Lang::Ja,
            &mut out,
            &mut st,
        );
        assert_eq!(
            out[0].as_str(),
            "相手が「妖怪 対 妖怪」を選ぶのを待っています（閉じるまで 1:01）"
        );
        assert_eq!(out[1].as_str(), "やめるときはキャンセルで抜けてください。");
        let n = corner_lines(
            Conn::Unmatched(NoMatch::TimedOut),
            &quiet(),
            0,
            None,
            Lang::Ja,
            &mut out,
            &mut st,
        );
        assert_eq!(n, 2);
        assert_eq!(
            out[0].as_str(),
            "対戦が始まらないまま10分たったので、接続を閉じました。"
        );
        assert_eq!(out[1].as_str(), T_AGAIN.ja);
        assert_eq!(st, [RowStyle::Warn, RowStyle::Warn]);
        let mut m = Menu::new(ini());
        m.open(0);
        let mut rows = MenuRows::new();
        m.render(found(false, 5), &quiet(), 0, &mut rows);
        assert!(
            rows.lines[..rows.len]
                .iter()
                .any(|l| l.as_str() == "相手が見つかりました（閉じるまで 0:05）"),
            "{:?}",
            &rows.lines[..rows.len]
        );
    }

    #[test]
    fn each_unmatched_reason_has_its_own_line_and_fits() {
        for lang in Lang::ALL {
            each_unmatched_reason_has_its_own_line_and_fits_in(lang);
        }
    }

    fn each_unmatched_reason_has_its_own_line_and_fits_in(lang: Lang) {
        let spec = game_font_spec("");
        let limit = 640
            - 2 * crate::ui_layout::SCREEN_MARGIN
            - 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
        let mut seen = Vec::new();
        for (why, ja, en) in [
            (
                NoMatch::TimedOut,
                "対戦が始まらないまま10分たったので、接続を閉じました。",
                "No match started for 10 min, so the connection was closed.",
            ),
            (
                NoMatch::PeerHasNoGate,
                "相手のHiganRToolが古いか、ゲーム内のメニューを使っていないので接続を閉じました。",
                "Closed: the opponent's HiganRTool is old or not in the game menu.",
            ),
            (
                NoMatch::PeerLeft,
                "相手が対戦を始めないまま抜けたので、接続を閉じました。",
                "The opponent closed the connection before starting.",
            ),
        ] {
            let want = match lang {
                Lang::Ja => ja,
                Lang::En => en,
            };
            let mut out = [LineBuf::new(); 2];
            let mut st = [RowStyle::Normal; 2];
            let n = corner_lines(
                Conn::Unmatched(why),
                &quiet(),
                0,
                None,
                lang,
                &mut out,
                &mut st,
            );
            assert_eq!(n, 2, "{why:?}");
            assert_eq!(out[0].as_str(), want, "{why:?}");
            assert_eq!(out[1].as_str(), T_AGAIN.get(lang), "{why:?}");
            assert_eq!(st, [RowStyle::Warn, RowStyle::Warn], "{why:?}");
            for l in &out {
                let w = crate::ui_layout::text_width(&spec, l.as_str());
                assert!(w <= limit, "{why:?}: {w} 画素 > {limit}（{}）", l.as_str());
                assert!(l.as_str().chars().count() <= crate::overlay::MAX_TEXT);
                for bad in ["READY", "code_side", "offer", "answer", " Z", " X"] {
                    assert!(!l.as_str().contains(bad), "{why:?}: {bad}");
                }
            }
            let mut m = Menu::new(ini()).with_lang(lang);
            m.open(0);
            let mut rows = MenuRows::new();
            m.render(Conn::Unmatched(why), &quiet(), 0, &mut rows);
            let lines: Vec<&str> = rows.lines[..rows.len].iter().map(|l| l.as_str()).collect();
            assert!(
                lines.contains(&want) && lines.contains(&T_AGAIN.get(lang)),
                "{lines:?}"
            );
            seen.push(out[0].as_str().to_string());
        }
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), 3, "理由の行が重なった");
    }

    #[test]
    fn the_span_matches_the_code_text() {
        for secs in [0u64, 1, 59, 60, 61, 119, 120, 600, 1800, 3599, 3600] {
            let mut l = LineBuf::new();
            push_span(&mut l, Lang::Ja, secs);
            assert_eq!(l.as_str(), crate::code::span_text(secs), "{secs} 秒");
        }
    }

    #[test]
    fn the_menu_treats_found_as_linked() {
        let found = Conn::Found {
            seat: Seat::P1,
            shape: None,
            ready: true,
            left_secs: 100,
        };
        let mut m = Menu::new(ini());
        m.open(0);
        assert!(m.is_open());
        let o = m.tick(&input(0, quiet(), found));
        assert!(o.hold_game);
        assert!(!m.is_open(), "見つかったら閉じ始める");
        m.tick(&input(0, quiet(), found));
        assert!(!m.is_active());
        m.open_confirm(0);
        m.tick(&input(0, quiet(), found));
        assert!(m.is_confirm(), "答える前に閉じない");
        m.tick(&input(UP, quiet(), found));
        m.tick(&input(0, quiet(), found));
        let o = m.tick(&input(Z, quiet(), found));
        assert_eq!(o.answer, Some(Answer::Leave));
        let mut m = Menu::new(ini());
        m.open_confirm(0);
        m.tick(&input(0, quiet(), Conn::Unmatched(NoMatch::TimedOut)));
        assert!(!m.is_confirm());
    }

    #[test]
    fn the_match_line_has_latency_ping_recommend_and_rollback() {
        let mut l = LineBuf::new();
        let v = |latency, rtt_ms, recommend, rewind| HudView {
            latency,
            rtt_ms,
            recommend,
            rewind,
            ..HudView::default()
        };
        hud_line(&mut l, Lang::Ja, &v(Some(1), Some(33), Some(0), Some(3)));
        assert_eq!(l.as_str(), "Delay 1F (0F)  ping 33ms  rollback 3");
        hud_line(&mut l, Lang::Ja, &v(Some(3), Some(16), Some(1), None));
        assert_eq!(l.as_str(), "Delay 3F (1F)  ping 16ms");
        hud_line(&mut l, Lang::Ja, &v(Some(1), Some(120), Some(4), None));
        assert_eq!(l.as_str(), "Delay 1F (4F)  ping 120ms");
        hud_line(&mut l, Lang::Ja, &v(Some(2), None, None, None));
        assert_eq!(
            l.as_str(),
            "Delay 2F  ping -",
            "測れていない間は括弧を出さない"
        );
        hud_line(&mut l, Lang::Ja, &v(None, None, None, Some(0)));
        assert_eq!(l.as_str(), "Delay -  ping -  rollback 0");
        assert!(!l.as_str().contains('*'), "印が戻った");
    }

    #[test]
    fn auto_shows_a_in_the_parentheses_and_the_select_row_starts_with_the_format() {
        let mut l = LineBuf::new();
        let mut line = |v: HudView| {
            hud_line(&mut l, Lang::Ja, &v);
            l.as_str().to_string()
        };
        let base = HudView {
            latency: Some(2),
            rtt_ms: Some(33),
            recommend: Some(2),
            ..HudView::default()
        };
        let auto = HudView { auto: true, ..base };
        assert_eq!(line(base), "Delay 2F (2F)  ping 33ms");
        assert_eq!(line(auto), "Delay 2F (A)  ping 33ms");
        assert_eq!(
            line(HudView {
                rewind: Some(1),
                ..auto
            }),
            "Delay 2F (A)  ping 33ms  rollback 1"
        );
        assert_eq!(
            line(HudView {
                latency: Some(1),
                rtt_ms: None,
                recommend: None,
                rewind: Some(0),
                ..auto
            }),
            "Delay 1F (A)  ping -  rollback 0",
            "推奨値が無くても auto の印は出る"
        );
        assert_eq!(
            line(HudView {
                latency: Some(3),
                ..base
            }),
            "Delay 3F (2F)  ping 33ms"
        );
        assert_eq!(
            line(auto).len() + 1,
            line(base).len(),
            "(A) は (2F) より 1 文字短い"
        );
        assert_eq!(
            line(HudView {
                format: Some(Mode::Rollback),
                ..auto
            }),
            "rollback・Delay 2F (A)  ping 33ms"
        );
        assert_eq!(
            line(HudView {
                format: Some(Mode::Delay),
                ..base
            }),
            "delay・Delay 2F (2F)  ping 33ms"
        );
        assert_eq!(
            line(HudView {
                format: Some(Mode::Delay),
                delay_only: true,
                ..base
            }),
            "delay only・Delay 2F (2F)  ping 33ms"
        );
        assert_eq!(
            line(HudView {
                format: Some(Mode::Rollback),
                delay_only: true,
                ..auto
            }),
            "rollback・Delay 2F (A)  ping 33ms",
            "rollback で走っている組は替えられる組"
        );
        assert_eq!(
            line(HudView {
                delay_only: true,
                ..base
            }),
            "Delay 2F (2F)  ping 33ms",
            "試合中の行に形式の語は付かない"
        );
    }

    #[test]
    fn the_watch_line_has_peer_stats_and_delay() {
        let mut l = LineBuf::new();
        let line = |l: &mut LineBuf, stats, delay_frames, fast_forward| {
            watch_hud_line(
                l,
                Lang::Ja,
                &WatchHudView {
                    stats,
                    delay_frames,
                    fast_forward,
                },
            );
            l.as_str().to_string()
        };
        let st = |p, lat, rb| Some(PeerStats::from_record(p, lat, rb));
        assert_eq!(
            line(&mut l, st(14, 1, 2), 3, false),
            "ping 14ms Delay 1F Rollback 2 Watch delay 3"
        );
        assert_eq!(
            line(&mut l, st(14, 1, 0), 3, false),
            "ping 14ms Delay 1F Rollback 0 Watch delay 3"
        );
        assert_eq!(
            line(
                &mut l,
                st(14, 3, crate::wire::STATS_ROLLBACK_NONE),
                3,
                false
            ),
            "ping 14ms Delay 3F Watch delay 3"
        );
        assert_eq!(
            line(&mut l, st(crate::wire::STATS_PING_UNKNOWN, 1, 2), 3, false),
            "ping - Delay 1F Rollback 2 Watch delay 3"
        );
        assert_eq!(line(&mut l, None, 3, false), "Watch delay 3");
        assert_eq!(line(&mut l, None, 41, true), "Watch delay 41 >>");
        assert_eq!(
            line(&mut l, st(14, 1, 2), 41, true),
            "ping 14ms Delay 1F Rollback 2 Watch delay 41 >>"
        );
        assert_eq!(
            line(&mut l, st(60_000, 255, 254), u32::MAX, false),
            "ping 999ms Delay 99F Rollback 99 Watch delay 99"
        );
    }

    #[test]
    fn the_watch_line_fits_the_bottom_band_in_the_small_font() {
        use crate::overlay::{SMALL_CELL_W, small_key};
        use crate::ui_layout::{HUD_BOTTOM_TEXT_MAX_W, text_width_plain, text_width_small};
        let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        let mut longest = (0, String::new());
        let mut l = LineBuf::new();
        for (lang, stats) in Lang::ALL.into_iter().flat_map(|lang| {
            [
                None,
                Some(PeerStats::from_record(999, 99, 99)),
                Some(PeerStats::from_record(65_534, 255, 254)),
                Some(PeerStats::from_record(
                    1,
                    0,
                    crate::wire::STATS_ROLLBACK_NONE,
                )),
            ]
            .map(|s| (lang, s))
        }) {
            for delay_frames in [0, 9, 99, u32::MAX] {
                for fast_forward in [false, true] {
                    watch_hud_line(
                        &mut l,
                        lang,
                        &WatchHudView {
                            stats,
                            delay_frames,
                            fast_forward,
                        },
                    );
                    let s = l.as_str();
                    assert!(s.is_ascii() && !s.contains("  "), "{s}");
                    assert!(
                        s.chars()
                            .all(|c| c == ' '
                                || small_key(c).and_then(|k| spec.slot_of(k)).is_some()),
                        "文字の表に小さい文字が無い: {s}"
                    );
                    let w = text_width_small(&spec, s);
                    assert_eq!(w, s.chars().count() as u32 * SMALL_CELL_W, "{s}");
                    assert!(w <= HUD_BOTTOM_TEXT_MAX_W, "「{s}」{w} 画素");
                    if w > longest.0 {
                        longest = (w, s.to_string());
                    }
                }
            }
        }
        assert_eq!(
            longest.1,
            "ping 999ms Delay 99F Rollback 99 Watch delay 99 >>"
        );
        assert_eq!(longest.0, 50 * SMALL_CELL_W);
        watch_hud_line(
            &mut l,
            Lang::Ja,
            &WatchHudView {
                stats: Some(PeerStats::from_record(14, 1, 2)),
                delay_frames: 3,
                fast_forward: false,
            },
        );
        assert_eq!(l.as_str().len(), 43);
        assert!(text_width_plain(&spec, l.as_str()) > HUD_BOTTOM_TEXT_MAX_W);
    }

    /// ゲームの文字（ascii.anm）をコピーした表: 英数字と空白が`GAME_ADVANCE`（9画素）ずつ進む。文字の絵の大きさは文字送りに効かないので仮の8×12の一色にした。`extra`は文字の表に足す文字。
    fn game_font_spec(extra: &str) -> AtlasSpec {
        use crate::overlay::{GAME_ADVANCE, GameGlyphSrc, apply_game_font, texels};
        let mut glyphs = ui_glyphs();
        glyphs.extend(extra.chars());
        glyphs.sort_unstable();
        glyphs.dedup();
        let base = AtlasSpec::fit_game(7, 14, &glyphs).unwrap();
        let t = texels(&base, &vec![0u8; base.texel_count()]).unwrap();
        let px = vec![0xFFFF_FFFFu32; 8 * 12];
        let srcs: Vec<GameGlyphSrc> = (0x21u8..=0x7E)
            .filter(|&b| b != b'`')
            .map(|b| GameGlyphSrc {
                c: b as char,
                w: 8,
                h: 12,
                pixels: &px,
                quad_w: 8,
                quad_h: 12,
            })
            .collect();
        apply_game_font(&base, &t, &srcs, GAME_ADVANCE).unwrap().0
    }

    #[test]
    fn every_match_line_fits_before_the_timer() {
        use crate::frame::MAX_DELAY;
        use crate::overlay::MAX_TEXT;
        use crate::ui_layout::{HUD_TEXT_MAX_W, HUD_X, TIMER_LEFT, text_width, text_width_plain};
        let game = game_font_spec("");
        assert_eq!(
            text_width(&game, "a "),
            18,
            "英数字と空白は 9 画素（ゲームの文字）"
        );
        assert_eq!(
            text_width_plain(&game, "a "),
            14,
            "この行は 7 画素（GDI の文字）。空白も 7"
        );
        let plain = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        const { assert!(HUD_X + HUD_TEXT_MAX_W < TIMER_LEFT) };
        let mut l = LineBuf::new();
        let mut checked = 0u32;
        let mut widest = (0u32, String::new());
        for (lang, rewind) in Lang::ALL
            .into_iter()
            .flat_map(|lang| [None, Some(0), Some(99), Some(255)].map(|r| (lang, r)))
        {
            for rtt in [None, Some(0), Some(9), Some(99), Some(999), Some(9_999u32)] {
                for (latency, auto) in [
                    (None, false),
                    (Some(0), false),
                    (Some(MAX_DELAY), false),
                    (Some(MAX_DELAY), true),
                ] {
                    hud_line(
                        &mut l,
                        lang,
                        &HudView {
                            latency,
                            rtt_ms: rtt,
                            recommend: rtt.map(|_| MAX_DELAY),
                            rewind,
                            auto,
                            ..HudView::default()
                        },
                    );
                    let s = l.as_str();
                    assert!(s.chars().count() <= MAX_TEXT, "{s}");
                    assert!(s.is_ascii(), "全角が混ざった: {s}");
                    assert!(!s.contains("   "), "区切りが 3 つ空き以上: {s}");
                    for spec in [&game, &plain] {
                        let w = text_width_plain(spec, s);
                        assert!(
                            w <= HUD_TEXT_MAX_W,
                            "「{s}」が {w} 画素（上限 {HUD_TEXT_MAX_W}）"
                        );
                        if w > widest.0 {
                            widest = (w, s.to_string());
                        }
                    }
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 2 * 4 * 6 * 4, "言語 × 戻し × RTT × 遅れ");
        println!(
            "いちばん広い試合中の行: 「{}」 {} 画素 / 上限 {HUD_TEXT_MAX_W}",
            widest.1, widest.0
        );
        assert!(
            text_width(&game, &widest.1) > HUD_TEXT_MAX_W,
            "{}",
            widest.1
        );
        let olds = [
            "Latency ◀ 3 ▶  ping 16ms  推奨 1",
            "Latency 1（ホストが決める）  ping 0ms  推奨 1",
        ];
        let then = game_font_spec(&olds.concat());
        for old in olds {
            assert!(old.chars().all(|c| then.slot_of(c).is_some()), "{old}");
            assert!(text_width(&then, old) > HUD_TEXT_MAX_W, "{old}");
        }
    }

    #[test]
    fn the_match_line_is_drawn_in_gdi_glyphs_seven_pixels_apart() {
        use crate::overlay::{GAME_ADVANCE, Vertex};
        use crate::ui_layout::{push_text, push_text_plain};
        let game = game_font_spec("");
        let mut l = LineBuf::new();
        hud_line(
            &mut l,
            Lang::Ja,
            &HudView {
                latency: Some(3),
                rtt_ms: Some(16),
                recommend: Some(1),
                rewind: None,
                ..HudView::default()
            },
        );
        let text = l.as_str();
        let mut out = [Vertex::default(); 6 * 64];
        let (x0, y0) = (6u32, 1u32);
        let rects = |out: &[Vertex], n: usize| -> Vec<(f32, f32, f32)> {
            (0..n / 6)
                .map(|q| {
                    let (tl, bl) = (out[q * 6], out[q * 6 + 2]);
                    (tl.x + 0.5, tl.y + 0.5, bl.y + 0.5)
                })
                .collect()
        };
        let glyphs: Vec<(usize, char)> = text
            .chars()
            .enumerate()
            .filter(|&(_, c)| c != ' ')
            .collect();
        let (n, used) = push_text_plain(&mut out, 0, &game, (x0, y0), text, 0xFFFF_FFFF, 1000);
        let quads = rects(&out, n);
        assert_eq!(quads.len(), glyphs.len(), "空白は四角を置かない: {text}");
        for (&(x, top, bottom), &(i, c)) in quads.iter().zip(&glyphs) {
            assert_eq!(x, (x0 + 7 * i as u32) as f32, "{c:?}（{i} 文字目）の左端");
            assert_eq!(
                (top, bottom),
                (y0 as f32, (y0 + 14) as f32),
                "{c:?} の高さ（枠 14）"
            );
        }
        assert_eq!(used, 7 * text.chars().count() as u32);
        let (n, used) = push_text(&mut out, 0, &game, (x0, y0), text, 0xFFFF_FFFF, 1000);
        let quads = rects(&out, n);
        assert_eq!(quads.len(), glyphs.len());
        for (&(x, top, bottom), &(i, c)) in quads.iter().zip(&glyphs) {
            assert_eq!(
                x,
                (x0 + GAME_ADVANCE * i as u32) as f32,
                "{c:?}（{i} 文字目）の左端"
            );
            assert_eq!(bottom - top, 12.0, "{c:?} はゲームの文字の高さ");
        }
        assert_eq!(used, GAME_ADVANCE * text.chars().count() as u32);
    }

    #[test]
    fn the_rewind_window_is_the_max_of_the_last_sixty_frames() {
        let mut w = RewindWindow::new();
        assert_eq!(w.max(), 0);
        w.push(5);
        w.push(2);
        w.push(0);
        assert_eq!(w.max(), 5, "合計でも直近でもなく最大");
        for _ in 0..(REWIND_WINDOW - 3) {
            w.push(1);
        }
        assert_eq!(w.max(), 5, "ちょうど 60 フレーム前の値はまだ入っている");
        w.push(1);
        assert_eq!(w.max(), 2, "61 フレーム前の 5 は出ていき、次は 2");
        w.push(1);
        w.push(1);
        assert_eq!(w.max(), 1);
        w.push(100_000);
        assert_eq!(w.max(), 255);
    }

    #[test]
    fn a_note_round_trips_through_words() {
        let mut n = made_note();
        n.name = sanitize_name(b"Abc", |_| true);
        n.paste_len = 99;
        n.event = Event::Expired;
        let back = Note::from_words(&n.to_words());
        assert_eq!(back, n);
        let mut w = n.to_words();
        w[1] = 0xFFFF;
        let odd = Note::from_words(&w);
        assert_eq!((odd.event, odd.state), (Event::None, CodeState::Idle));
        let (h, t) = Note::edges_of("ab");
        assert_eq!((&h, &t), (b"ab  ", b"ab  "));
        let (h, t) = Note::edges_of("");
        assert_eq!((&h, &t), (b"    ", b"    "));
        for (i, e) in EVENTS.iter().enumerate() {
            assert_eq!(Event::from_code(e.code()), *e);
            assert_eq!(e.code() as usize, i);
        }
    }

    #[test]
    fn names_are_cut_to_known_glyphs() {
        let known = |c: char| c.is_ascii() || c == 'あ';
        let show = |raw: &[u8]| {
            let mut l = LineBuf::new();
            push_name(&mut l, &sanitize_name(raw, known));
            l.as_str().to_string()
        };
        assert_eq!(show("Abc".as_bytes()), "Abc");
        assert_eq!(show("あaい".as_bytes()), "あa?");
        assert_eq!(show("😀x".as_bytes()), "?x");
        assert_eq!(show(b"a\x07b"), "a?b");
        assert_eq!(show(&[0xFF, b'a']), "?a", "UTF-8 でない");
        assert_eq!(show(b""), "");
        assert_eq!(show(&[b'z'; 32]).chars().count(), NAME_UNITS);
    }

    #[test]
    fn every_drawn_character_is_in_the_glyph_table() {
        for lang in Lang::ALL {
            every_drawn_character_is_in_the_glyph_table_in(lang);
        }
    }

    fn every_drawn_character_is_in_the_glyph_table_in(lang: Lang) {
        let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        let known = |c: char| spec.slot_of(c).is_some();
        for tx in TEXTS {
            for t in [tx.ja, tx.en] {
                for c in t.chars() {
                    assert!(known(c), "TEXTS の文字 {c:?} が文字の表に無い（{t}）");
                }
            }
        }
        for t in [
            T_HUD_DELAY.get(lang),
            T_HUD_PING.get(lang),
            T_HUD_MS.get(lang),
            T_HUD_REWIND.get(lang),
            T_HUD_RECOMMEND_OPEN.get(lang),
            T_HUD_RECOMMEND_CLOSE.get(lang),
            T_HUD_AUTO_MARK.get(lang),
            T_HUD_FORMAT_SEP.get(lang),
            T_FORMAT.get(lang),
            T_DELAY_ROW.get(lang),
            T_FORMAT_ROLLBACK.get(lang),
            T_FORMAT_DELAY.get(lang),
            T_DELAY_AUTO.get(lang),
            T_HUD_WATCH_PING.get(lang),
            T_HUD_WATCH_DELAY.get(lang),
            T_HUD_WATCH_ROLLBACK.get(lang),
            T_HUD_WATCH.get(lang),
            T_HUD_WATCH_FF.get(lang),
        ] {
            for c in t.chars() {
                assert!(known(c), "文字 {c:?}（{t}）");
            }
        }
        for (rtt, rewind) in [(Some(999), Some(255)), (None, None)] {
            let mut l = LineBuf::new();
            hud_line(
                &mut l,
                lang,
                &HudView {
                    latency: Some(9),
                    rtt_ms: rtt,
                    recommend: rtt.map(|_| 9),
                    rewind,
                    ..HudView::default()
                },
            );
            for c in l.as_str().chars() {
                assert!(known(c), "試合中の行の文字 {c:?}（{}）", l.as_str());
            }
        }
        let conns = [
            Conn::Waiting,
            Conn::Ended,
            Conn::Finished,
            Conn::Connected {
                seat: Seat::P1,
                host: true,
                shape: Some((Mode::Rollback, 2)),
                watch_off: false,
            },
            Conn::Connected {
                seat: Seat::P2,
                host: false,
                shape: Some((Mode::Delay, 9)),
                watch_off: false,
            },
            Conn::Connected {
                host: true,
                seat: Seat::P2,
                shape: None,
                watch_off: false,
            },
            Conn::Found {
                seat: Seat::P1,
                shape: Some((Mode::Rollback, 1)),
                ready: false,
                left_secs: 599,
            },
            Conn::Found {
                seat: Seat::P2,
                shape: None,
                ready: true,
                left_secs: 0,
            },
            Conn::Unmatched(NoMatch::TimedOut),
            Conn::Unmatched(NoMatch::PeerHasNoGate),
            Conn::Unmatched(NoMatch::PeerLeft),
            Conn::OtherVersion { theirs: 255 },
            Conn::OtherBuild { theirs: 0 },
            Conn::OtherBuild { theirs: 20_261_008 },
            Conn::Desynced,
        ];
        let mut checked = 0usize;
        for (k, ev) in EVENTS.into_iter().enumerate() {
            for st in [
                CodeState::Idle,
                CodeState::Offered,
                CodeState::Replied,
                CodeState::Linking,
                CodeState::RoomJoining,
                CodeState::RoomWaiting,
                CodeState::RoomLinking,
                CodeState::SpectateJoining,
                CodeState::SpectateWaiting,
                CodeState::SpectateLinking,
                CodeState::SpectateIdle,
            ] {
                for conn in conns {
                    for (shape, room) in [
                        (
                            Shape {
                                mode: Mode::Rollback,
                                delay: 1,
                            },
                            RoomItem::On(RoomBuf::from_name("Abc-_09").unwrap()),
                        ),
                        (
                            Shape {
                                mode: Mode::Delay,
                                delay: 0,
                            },
                            RoomItem::Off,
                        ),
                    ] {
                        let mut note = made_note();
                        note.event = ev;
                        note.state = st;
                        note.paste_len = 12345;
                        note.name = sanitize_name("鬱abc".as_bytes(), known);
                        note.room = sanitize_room("鬱の部屋room", known);
                        note.room_why = RoomNameWhy::ALL[k % RoomNameWhy::ALL.len()];
                        note.retry_secs = 65_535;
                        note.since = 1_000_000 - 599;
                        let mut m = Menu::new(shape).with_room(room).with_lang(lang);
                        m.open(0);
                        let mut rows = MenuRows::new();
                        m.render(conn, &note, 1_000_000, &mut rows);
                        let mut corner = [LineBuf::new(); 2];
                        let mut cs = [RowStyle::Normal; 2];
                        let nc =
                            corner_lines(conn, &note, 1_000_000, None, lang, &mut corner, &mut cs);
                        for l in rows.lines[..rows.len].iter().chain(&corner[..nc]) {
                            for c in l.as_str().chars() {
                                assert!(
                                    known(c),
                                    "文字 {c:?} が文字の表に無い（{:?}, {ev:?}, {st:?}, {conn:?}）",
                                    l.as_str()
                                );
                                checked += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(checked > 10_000, "文字を見た数 {checked}");
        assert!(spec.slot_of('鬱').is_none());
    }

    #[test]
    fn the_desync_lines_are_the_two_warning_lines_the_user_asked_for() {
        for lang in Lang::ALL {
            the_desync_lines_are_the_two_warning_lines_the_user_asked_for_in(lang);
        }
    }

    fn the_desync_lines_are_the_two_warning_lines_the_user_asked_for_in(lang: Lang) {
        let spec = game_font_spec("");
        let limit = 640 - 2 * 6;
        let mut out = [LineBuf::new(); 2];
        let mut st = [RowStyle::Normal; 2];
        let n = corner_lines(Conn::Desynced, &quiet(), 0, None, lang, &mut out, &mut st);
        assert_eq!(n, 2);
        let (first, second) = match lang {
            Lang::Ja => (
                "同期がずれたため、試合を終了しました。",
                "zipにしたlogsフォルダを添えて、開発者に伝えてください（Escでメニューへ）。",
            ),
            Lang::En => (
                "Desync detected. This match was stopped.",
                "Post the logs folder as a zip to GitHub Issues (Esc: menu).",
            ),
        };
        assert_eq!(out[0].as_str(), first);
        assert_eq!(out[1].as_str(), second);
        assert_eq!(st, [RowStyle::Warn, RowStyle::Warn]);
        for l in &out {
            let w = crate::ui_layout::text_width(&spec, l.as_str());
            assert!(w <= limit, "{w} 画素 > {limit}（{}）", l.as_str());
        }
        assert!(!corner_is_band(Conn::Desynced, &quiet(), None));
        assert!(!Conn::Desynced.is_end());
        assert!(!Conn::Desynced.is_linked());
        let mut m = Menu::new(ini()).with_lang(lang);
        m.open(0);
        let mut rows = MenuRows::new();
        m.render(Conn::Desynced, &quiet(), 0, &mut rows);
        let texts: Vec<_> = rows.lines[..rows.len].iter().map(LineBuf::as_str).collect();
        assert!(texts.contains(&first), "{texts:?}");
        assert!(texts.contains(&second), "{texts:?}");
    }

    #[test]
    fn the_other_version_lines_name_both_versions_everywhere() {
        for lang in Lang::ALL {
            the_other_version_lines_name_both_versions_everywhere_in(lang);
        }
    }

    fn the_other_version_lines_name_both_versions_everywhere_in(lang: Lang) {
        let spec = game_font_spec("");
        let limit = 640
            - 2 * crate::ui_layout::SCREEN_MARGIN
            - 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
        for theirs in [0u8, 8] {
            assert_ne!(theirs, PROTO_VER);
            let (want, next) = match lang {
                Lang::Ja => (
                    format!(
                        "相手とHiganRToolのバージョンが違います（自分 {PROTO_VER}・相手 {theirs}）。"
                    ),
                    "相手と同じzipのHiganRToolを使ってください。",
                ),
                Lang::En => (
                    format!(
                        "HiganRTool version differs from the opponent (you {PROTO_VER}, them {theirs})."
                    ),
                    "Use the same HiganRTool zip as your opponent.",
                ),
            };
            let conn = Conn::OtherVersion { theirs };
            assert!(!conn.is_linked());
            let mut out = [LineBuf::new(); 2];
            let mut st = [RowStyle::Normal; 2];
            let n = corner_lines(conn, &quiet(), 0, None, lang, &mut out, &mut st);
            assert_eq!(
                (n, out[0].as_str(), out[1].as_str()),
                (2, want.as_str(), next)
            );
            assert_eq!(st, [RowStyle::Warn, RowStyle::Warn]);
            for l in &out {
                let w = crate::ui_layout::text_width(&spec, l.as_str());
                assert!(w <= limit, "{w} 画素 > {limit}（{}）", l.as_str());
                for bad in ["proto_", "PROTO", "HELLO", "READY", " Z", " X"] {
                    assert!(!l.as_str().contains(bad), "{bad}");
                }
            }
            let mut m = Menu::new(ini()).with_lang(lang);
            m.open(0);
            let mut rows = MenuRows::new();
            m.render(conn, &quiet(), 0, &mut rows);
            let lines: Vec<&str> = rows.lines[..rows.len].iter().map(|l| l.as_str()).collect();
            assert!(
                lines.contains(&want.as_str()) && lines.contains(&next),
                "{lines:?}"
            );
            let mut note = made_note();
            note.event = Event::OtherVersion;
            note.peer_ver = theirs;
            let note = Note::from_words(&note.to_words());
            assert_eq!(
                note.peer_ver, theirs,
                "状態の入れ物の往復で相手のバージョンが落ちた"
            );
            let mut m = Menu::new(ini()).with_lang(lang);
            m.open(0);
            let mut rows = MenuRows::new();
            m.render(Conn::Waiting, &note, 1_000_000, &mut rows);
            let lines: Vec<&str> = rows.lines[..rows.len].iter().map(|l| l.as_str()).collect();
            assert!(
                lines.contains(&want.as_str()) && lines.contains(&next),
                "{lines:?}"
            );
            assert_eq!(
                other_version_text_in(lang, PROTO_VER, theirs),
                format!("{want}{next}")
            );
            if lang == Lang::Ja {
                assert_eq!(
                    other_version_text(PROTO_VER, theirs),
                    format!("{want}{next}")
                );
            }
        }
    }

    #[test]
    fn every_menu_row_fits_the_box_and_the_screen() {
        let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        let known = |c: char| spec.slot_of(c).is_some();
        let mut widest = 0;
        let mut tallest = 0;
        let mut tallest_px = 0;
        let mut widest_corner = 0;
        let game = game_font_spec("");
        let mut widest_game = [0u32; 2];
        for lang in Lang::ALL {
            for ev in EVENTS {
                for st in ALL_STATES {
                    for (room, with_name) in [
                        (RoomItem::Off, None),
                        (RoomItem::On(RoomBuf::new()), None),
                        (RoomItem::On(RoomBuf::new()), Some("W".repeat(32))),
                        (
                            RoomItem::On(RoomBuf::from_name(&"W".repeat(32)).unwrap()),
                            Some("W".repeat(32)),
                        ),
                        (
                            RoomItem::On(RoomBuf::new()),
                            Some(crate::player_name::DEFAULT_NAME.to_string()),
                        ),
                    ] {
                        for opening in [false, true] {
                            let mut note = made_note();
                            note.event = ev;
                            note.state = st;
                            note.paste_len = 4_294_967_295;
                            note.code_len = 304;
                            note.name = sanitize_name(&[b'W'; 32], known);
                            note.room = sanitize_room(&"部".repeat(40), known);
                            note.retry_secs = u16::MAX;
                            // LANのホストの待機でいちばん長くなるアドレスの行（上限の数。3つを越える分はスクロール）。
                            note.lan_ips = [[255; 4]; LAN_IPS_MAX];
                            note.lan_n = LAN_IPS_MAX as u8;
                            note.lan_port = u16::MAX;
                            note.since = 1_000_000u32.wrapping_sub(86_399 * 100);
                            let mut m = Menu::new(ini())
                                .with_room(room)
                                .with_lang(lang)
                                .with_ini_notice(worst_ini_notice());
                            if let Some(name) = &with_name {
                                m = m
                                    .with_player_name(NameBuf::lossy(name))
                                    .with_seat(SeatWish::Any);
                            }
                            m.open(0);
                            m.set_opening(opening);
                            let mut rows = MenuRows::new();
                            m.render(Conn::Waiting, &note, 1_000_000, &mut rows);
                            assert!(rows.len <= MENU_ROWS);
                            tallest = tallest.max(rows.len);
                            tallest_px = tallest_px.max(crate::ui_layout::rows_height(
                                &spec,
                                &rows.styles[..rows.len],
                            ));
                            assert_eq!(
                                rows.lines[rows.len - 1].as_str(),
                                T_KEYS.get(lang),
                                "{lang:?} {ev:?} {st:?}"
                            );
                            assert_eq!(
                                rows.lines[rows.len - 2].as_str(),
                                "",
                                "{ev:?} {st:?}: 行が `MENU_ROWS` を越えて最後の行を潰した"
                            );
                            for l in &rows.lines[..rows.len] {
                                assert!(l.as_str().chars().count() <= crate::overlay::MAX_TEXT);
                                widest =
                                    widest.max(crate::ui_layout::text_width(&spec, l.as_str()));
                                let g = &mut widest_game[lang.index()];
                                *g = (*g).max(crate::ui_layout::text_width(&game, l.as_str()));
                            }
                            let mut corner = [LineBuf::new(); 2];
                            let mut cs = [RowStyle::Normal; 2];
                            let nc = corner_lines(
                                Conn::Waiting,
                                &note,
                                1_000_000,
                                None,
                                lang,
                                &mut corner,
                                &mut cs,
                            );
                            for l in &corner[..nc] {
                                widest_corner = widest_corner
                                    .max(crate::ui_layout::text_width(&spec, l.as_str()));
                            }
                        }
                    }
                }
            }
        }
        let limit = 640
            - 2 * crate::ui_layout::SCREEN_MARGIN
            - 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
        assert!(widest <= limit, "いちばん広い行 {widest} 画素 > {limit}");
        // 実機は英数字がゲームの文字（9画素送り）になるので、そちらでも枠に収める。
        for lang in Lang::ALL {
            let g = widest_game[lang.index()];
            assert!(
                g > 0 && g <= limit,
                "{lang:?}: ゲームの文字でいちばん広い行 {g} 画素 > {limit}"
            );
        }
        assert!(
            widest_corner <= limit,
            "いちばん広い左上の行 {widest_corner} 画素 > {limit}"
        );
        assert_eq!(tallest, MENU_ROWS, "行が全部埋まる組が無い");
        let h = tallest_px + 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
        assert!(
            h <= 480 - 2 * crate::ui_layout::SCREEN_MARGIN,
            "枠の高さ {h} 画素"
        );
    }

    #[test]
    fn the_update_notice_text_names_the_version_or_says_only_that_one_is_out() {
        let lines = |found: Found, lang: Lang| {
            let mut out = [LineBuf::new(); UPDATE_NOTICE_LINES];
            let n = update_notice_lines(found, lang, &mut out);
            (n, out[0].as_str().to_string(), out[1].as_str().to_string())
        };
        let v = Found::Newer(Version::new(1, 2, 3));
        assert_eq!(
            lines(v, Lang::Ja),
            (
                2,
                "新しいバージョンがリリースされています（v1.2.3）".to_string(),
                "更新する場合は開いている花映塚を閉じ、HiganRTool.exeから起動しなおしてください。"
                    .to_string()
            )
        );
        assert_eq!(
            lines(v, Lang::En),
            (
                2,
                "A new version has been released (v1.2.3)".to_string(),
                "To update, close the game and restart it from HiganRTool.exe.".to_string()
            )
        );
        let big = Found::Newer(Version::new(1023, 0, 17));
        assert_eq!(
            lines(big, Lang::En).1,
            "A new version has been released (v1023.0.17)"
        );
        let none = Found::Newer(None);
        assert_eq!(
            lines(none, Lang::Ja).1,
            "新しいバージョンがリリースされています"
        );
        assert_eq!(lines(none, Lang::En).1, "A new version has been released");
        assert_eq!(lines(none, Lang::En).0, 2);
        assert_eq!(
            lines(Found::None, Lang::Ja),
            (0, String::new(), String::new())
        );
    }

    fn update_probe_note(st: CodeState, ev: Event) -> Note {
        let known = |c: char| ui_glyphs().contains(&c);
        let mut note = made_note();
        note.event = ev;
        note.state = st;
        note.paste_len = 4_294_967_295;
        note.code_len = 304;
        note.name = sanitize_name(&[b'W'; 32], known);
        note.room = sanitize_room(&"部".repeat(40), known);
        note.retry_secs = u16::MAX;
        note.lan_ips = [[255; 4]; LAN_IPS_MAX];
        note.lan_n = LAN_IPS_MAX as u8;
        note.lan_port = u16::MAX;
        note.since = 1_000_000u32.wrapping_sub(86_399 * 100);
        note
    }

    #[test]
    fn the_update_notice_sits_under_the_keys_row_and_is_left_out_when_the_menu_is_full() {
        let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        let game = game_font_spec("");
        let limit = 640
            - 2 * crate::ui_layout::SCREEN_MARGIN
            - 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
        let found = Found::Newer(Version::new(1023, 1023, 1023));
        let (mut shown, mut left_out, mut tallest_px) = (0u32, 0u32, 0u32);
        for lang in Lang::ALL {
            let mut want = [LineBuf::new(); UPDATE_NOTICE_LINES];
            update_notice_lines(found, lang, &mut want);
            for ev in EVENTS {
                for st in ALL_STATES {
                    for opening in [false, true] {
                        let note = update_probe_note(st, ev);
                        let mut m = Menu::new(ini())
                            .with_lang(lang)
                            .with_room(RoomItem::On(RoomBuf::new()))
                            .with_ini_notice(worst_ini_notice())
                            .with_player_name(NameBuf::lossy(&"W".repeat(32)))
                            .with_seat(SeatWish::Any);
                        m.open(0);
                        m.set_opening(opening);
                        let mut plain = MenuRows::new();
                        m.render(Conn::Waiting, &note, 1_000_000, &mut plain);
                        m.set_update(found);
                        let mut rows = MenuRows::new();
                        m.render(Conn::Waiting, &note, 1_000_000, &mut rows);
                        assert!(rows.len <= MENU_ROWS, "{ev:?} {st:?}");
                        if plain.len + 1 + UPDATE_NOTICE_LINES <= MENU_ROWS {
                            shown += 1;
                            assert_eq!(rows.len, plain.len + 1 + UPDATE_NOTICE_LINES);
                            assert_eq!(
                                rows.lines[plain.len - 1].as_str(),
                                T_KEYS.get(lang),
                                "知らせはキーの行の下"
                            );
                            assert_eq!(rows.styles[plain.len], RowStyle::GapMedium);
                            for (i, w) in want.iter().enumerate() {
                                assert_eq!(rows.lines[plain.len + 1 + i], *w);
                                assert_eq!(rows.styles[plain.len + 1 + i], RowStyle::Notice);
                            }
                        } else {
                            left_out += 1;
                            assert_eq!(rows.len, plain.len, "{ev:?} {st:?}: 満杯なのに足した");
                            assert!(plain.len + 1 + UPDATE_NOTICE_LINES > MENU_ROWS);
                        }
                        tallest_px = tallest_px.max(crate::ui_layout::rows_height(
                            &spec,
                            &rows.styles[..rows.len],
                        ));
                        for l in &rows.lines[..rows.len] {
                            for s in [&spec, &game] {
                                let w = crate::ui_layout::text_width(s, l.as_str());
                                assert!(w <= limit, "{lang:?}: {w} 画素 > {limit}: {}", l.as_str());
                            }
                        }
                    }
                }
            }
        }
        assert!(
            shown > 0 && left_out > 0,
            "足した {shown} 回・見送った {left_out} 回"
        );
        let h = tallest_px + 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
        assert!(
            h <= 480 - 2 * crate::ui_layout::SCREEN_MARGIN,
            "枠の高さ {h} 画素"
        );
    }

    #[test]
    fn the_update_notice_is_not_drawn_on_the_sub_screens() {
        let found = Found::Newer(Version::new(1, 2, 3));
        let note = made_note();
        let mut m = Menu::new(ini()).with_player_name(NameBuf::lossy("Name"));
        m.set_update(found);
        m.open(0);
        let mut r = MenuRows::new();
        m.render(Conn::Waiting, &note, 1_000_000, &mut r);
        assert!(
            r.styles[..r.len].contains(&RowStyle::Notice),
            "入口のメニューに出ない"
        );
        m.open_confirm(0);
        m.render(Conn::Waiting, &note, 1_000_000, &mut r);
        assert!(
            !r.styles[..r.len].contains(&RowStyle::Notice),
            "確認の枠に出た"
        );
    }

    fn ini_note(line: usize, section: &str, key: &str) -> crate::ini_lenient::IniNote {
        crate::ini_lenient::IniNote::ignored(line, section, key, "理由".to_string())
    }

    /// いちばん長くなる1か所の注（行の番号が5桁・節とキーが合わせて上限の長さ）。
    fn worst_ini_notice() -> Option<IniNotice> {
        let sec = "a".repeat(IniNotice::TAGS_MAX - Tag::MAX);
        let key = "a".repeat(Tag::MAX);
        IniNotice::from_notes(&[ini_note(IniNotice::LINE_MAX, &sec, &key)])
    }

    fn notice_text(notes: &[crate::ini_lenient::IniNote], lang: Lang) -> Vec<String> {
        let mut m = Menu::new(ini())
            .with_lang(lang)
            .with_ini_notice(IniNotice::from_notes(notes));
        m.open(0);
        let mut r = MenuRows::new();
        m.render(Conn::Waiting, &Note::default(), 1_000_000, &mut r);
        let at = r.lines[..r.len]
            .iter()
            .position(|l| l.as_str().contains("HiganRTool.ini"));
        let Some(at) = at else { return Vec::new() };
        r.lines[at..r.len]
            .iter()
            .take_while(|l| !l.is_empty())
            .map(|l| l.as_str().trim_end().to_string())
            .collect()
    }

    #[test]
    fn the_ini_notice_names_the_line_when_one_is_dropped_and_counts_when_many() {
        let one = [ini_note(12, "netplay", "upnp")];
        assert_eq!(
            notice_text(&one, Lang::Ja),
            [
                "HiganRTool.iniの12行目（[netplay]のupnp）を読み込めません。",
                "読み込めなかった部分は既定の設定で動かしています。"
            ]
        );
        assert_eq!(
            notice_text(&one, Lang::En),
            [
                "HiganRTool.ini line 12 ([netplay] upnp) is invalid.",
                "The default is used for that part."
            ]
        );
        let no_key = [ini_note(3, "pad", "")];
        assert_eq!(
            notice_text(&no_key, Lang::Ja)[0],
            "HiganRTool.iniの3行目（[pad]）を読み込めません。"
        );
        // 節もキーも分からない・ASCIIの小文字でないキー（読めない文字を出さない）は行の番号だけ。
        for (sec, key) in [
            ("", ""),
            ("", "upnp"),
            ("netplay", "ＵＰＮＰ"),
            ("netplay", "Up-NP"),
        ] {
            let text = notice_text(&[ini_note(7, sec, key)], Lang::Ja);
            let want = if sec.is_empty() {
                "HiganRTool.iniの7行目を読み込めません。"
            } else {
                "HiganRTool.iniの7行目（[netplay]）を読み込めません。"
            };
            assert_eq!(text[0], want, "{sec:?} {key:?}");
        }
        let many = [
            ini_note(3, "netplay", "upnp"),
            ini_note(9, "pad", "pov"),
            ini_note(11, "ui", "lang"),
        ];
        assert_eq!(
            notice_text(&many, Lang::Ja),
            [
                "HiganRTool.iniの3か所を読み込めません。",
                "読み込めなかった部分は既定の設定で動かしています（詳細はログを確認してください）。"
            ]
        );
        assert_eq!(
            notice_text(&many, Lang::En)[0],
            "Could not read 3 places in HiganRTool.ini."
        );
    }

    #[test]
    fn the_one_place_ini_notice_ends_its_first_line_like_the_many_places_one() {
        let close = T_INI_MANY_B.ja.split_once("か所").unwrap().1;
        assert_eq!(close, "を読み込めません。");
        // 最後の1つは行の番号が分からない注（`T_INI_PART`）。
        for (line, sec, key) in [
            (12, "netplay", "upnp"),
            (3, "pad", ""),
            (7, "", ""),
            (0, "", ""),
        ] {
            let first = &notice_text(&[ini_note(line, sec, key)], Lang::Ja)[0];
            assert!(first.ends_with(close), "{first}");
            assert!(!first.ends_with("行目を"), "{first}");
        }
    }

    #[test]
    fn the_ini_notice_drops_the_key_when_section_and_key_together_are_too_long() {
        let sec = "a".repeat(IniNotice::TAGS_MAX - Tag::MAX);
        let key = "b".repeat(Tag::MAX);
        let kept = notice_text(&[ini_note(5, &sec, &key)], Lang::Ja);
        assert!(kept[0].contains(&format!("[{sec}]の{key}")), "{kept:?}");
        let name = "a".repeat(Tag::MAX);
        let dropped = notice_text(&[ini_note(5, &name, &key)], Lang::Ja);
        assert_eq!(
            dropped[0],
            format!("HiganRTool.iniの5行目（[{name}]）を読み込めません。")
        );
    }

    #[test]
    fn the_ini_notice_for_a_shift_jis_file_is_one_line_and_yields_to_dropped_lines() {
        let sjis = [crate::ini_lenient::IniNote::encoding()];
        assert_eq!(
            notice_text(&sjis, Lang::Ja),
            ["HiganRTool.iniはUTF-8でないので、Shift_JISとして読みました。"]
        );
        let both = [
            crate::ini_lenient::IniNote::encoding(),
            ini_note(5, "netplay", "ipv6"),
        ];
        assert_eq!(notice_text(&both, Lang::Ja).len(), 2);
        assert_eq!(
            notice_text(&both, Lang::Ja)[0],
            "HiganRTool.iniの5行目（[netplay]のipv6）を読み込めません。"
        );
        assert_eq!(IniNotice::from_notes(&[]), None);
        assert!(notice_text(&[], Lang::Ja).is_empty());
    }

    #[test]
    fn the_ini_notice_gives_way_to_any_other_status_line() {
        let mut m = Menu::new(ini())
            .with_ini_notice(IniNotice::from_notes(&[ini_note(2, "netplay", "upnp")]));
        m.open(0);
        let note = Note {
            event: Event::Empty,
            ..Note::default()
        };
        let mut r = MenuRows::new();
        m.render(Conn::Waiting, &note, 1_000_000, &mut r);
        assert!(
            r.lines[..r.len]
                .iter()
                .all(|l| !l.as_str().contains("HiganRTool.ini")),
            "状況の行があるのに注が出た"
        );
        let mut r = MenuRows::new();
        m.render(Conn::Ended, &Note::default(), 1_000_000, &mut r);
        assert!(
            r.lines[..r.len]
                .iter()
                .all(|l| !l.as_str().contains("HiganRTool.ini"))
        );
    }

    #[test]
    fn the_longest_ini_notices_fit_the_box_in_both_fonts() {
        let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        let game = game_font_spec("");
        let limit = 640
            - 2 * crate::ui_layout::SCREEN_MARGIN
            - 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
        let name = "a".repeat(Tag::MAX);
        let sec = "a".repeat(IniNotice::TAGS_MAX - Tag::MAX);
        let big = IniNotice::LINE_MAX;
        let worst = [
            vec![ini_note(big, &sec, &name)],
            // 節とキーが合わせて上限を越えるときはキーを出さずに幅に収める。
            vec![ini_note(big, &name, &name)],
            (0..3).map(|_| ini_note(big, &name, &name)).collect(),
            vec![crate::ini_lenient::IniNote::encoding()],
        ];
        for notes in &worst {
            for lang in Lang::ALL {
                let text = notice_text(notes, lang);
                assert!(!text.is_empty());
                for l in &text {
                    for font in [&spec, &game] {
                        let w = crate::ui_layout::text_width(font, l);
                        assert!(w <= limit, "{lang:?} {l}: {w} 画素 > {limit}");
                    }
                    assert!(l.chars().all(|c| spec.slot_of(c).is_some()), "{l}");
                }
            }
        }
    }

    #[test]
    fn the_line_buffer_never_overflows_or_splits_a_character() {
        let mut l = LineBuf::new();
        for _ in 0..200 {
            l.push_str("あ");
        }
        assert!(l.as_str().chars().all(|c| c == 'あ'));
        assert_eq!(l.as_str().len() % 3, 0);
        assert!(l.as_str().len() <= LINE_BYTES);
        let mut l = LineBuf::new();
        l.push_u32(0)
            .push_char(' ')
            .push_u32(4_294_967_295)
            .push_char(' ');
        l.push_clock(0)
            .push_char(' ')
            .push_clock(59)
            .push_char(' ')
            .push_clock(61)
            .push_char(' ')
            .push_clock(1789);
        assert_eq!(l.as_str(), "0 4294967295 0:00 0:59 1:01 29:49");
    }

    #[test]
    fn times_clamp_a_clock_that_went_backwards() {
        let n = Note {
            since: 5_000,
            ..Note::default()
        };
        assert_eq!(times(&n, 5_042), (42, DEFAULT_TTL_SECS - 42));
        assert_eq!(
            times(&n, 5_000 + DEFAULT_TTL_SECS + 10),
            (DEFAULT_TTL_SECS + 10, 0)
        );
        assert_eq!(times(&n, 100), (0, DEFAULT_TTL_SECS), "時計が戻った");
    }

    fn connected() -> Conn {
        Conn::Connected {
            seat: Seat::P2,
            host: false,
            shape: Some((Mode::Rollback, 1)),
            watch_off: false,
        }
    }

    struct ConfirmDriver {
        m: Menu,
        answers: Vec<Answer>,
        conn: Conn,
    }

    impl ConfirmDriver {
        fn new() -> ConfirmDriver {
            let mut m = Menu::new(ini());
            m.open_confirm(0);
            ConfirmDriver {
                m,
                answers: Vec::new(),
                conn: connected(),
            }
        }

        fn tap(&mut self, key: u16) {
            for w in [key, 0] {
                let out = self.m.tick(&input(w, quiet(), self.conn));
                assert!(out.hold_game, "確かめの枠の間はゲームの入力を握る");
                assert_eq!(out.cmd, None);
                self.answers.extend(out.answer);
            }
        }

        fn text(&self) -> Vec<String> {
            let mut r = MenuRows::new();
            self.m.render(self.conn, &quiet(), 0, &mut r);
            r.lines[..r.len]
                .iter()
                .map(|l| l.as_str().to_string())
                .collect()
        }
    }

    #[test]
    fn the_leave_confirmation_defaults_to_no_and_passes_a_cancel_only_after_yes() {
        let mut d = ConfirmDriver::new();
        assert!(d.m.is_active() && d.m.is_confirm());
        let t = d.text();
        assert_eq!(t[0], "対戦から抜けますか？", "{t:?}");
        assert!(
            t.contains(&"  はい".to_string()) && t.contains(&"> いいえ".to_string()),
            "{t:?}"
        );
        assert_eq!(t.last().map(String::as_str), Some(T_KEYS_CONFIRM.ja));
        let mut held = ConfirmDriver::new();
        held.m.open_confirm(Z);
        let out = held.m.tick(&input(Z, quiet(), held.conn));
        assert_eq!(out.answer, None);
        d.tap(Z);
        assert_eq!(d.answers, vec![Answer::Stay]);
        assert!(!d.m.is_active() && !d.m.take_pending_cancel());
        for key in [X, ESC] {
            let mut d = ConfirmDriver::new();
            d.tap(key);
            assert_eq!(d.answers, vec![Answer::Stay], "key {key:#x}");
            assert!(!d.m.take_pending_cancel());
        }
        let mut d = ConfirmDriver::new();
        d.tap(UP);
        assert!(d.text().contains(&"> はい".to_string()));
        d.tap(Z);
        assert_eq!(d.answers, vec![Answer::Leave]);
        assert!(!d.m.is_active(), "語が 0 になった tick で閉じ終わる");
        assert!(d.m.take_pending_cancel());
        assert!(!d.m.take_pending_cancel(), "取消は 1 回だけ");
        let mut d = ConfirmDriver::new();
        d.tap(DOWN);
        assert!(d.text().contains(&"> はい".to_string()));
        d.tap(DOWN);
        assert!(d.text().contains(&"> いいえ".to_string()));
        let mut d = ConfirmDriver::new();
        d.tap(UP);
        d.tap(0x1000);
        assert_eq!(d.answers, vec![Answer::Leave]);
    }

    #[test]
    fn the_confirmation_closes_without_an_answer_when_the_link_is_gone() {
        let mut d = ConfirmDriver::new();
        d.conn = Conn::Finished;
        let out = d.m.tick(&input(Z, quiet(), d.conn));
        assert_eq!(out.answer, None);
        assert!(out.hold_game, "閉じ終わるまで 0 を流す");
        d.m.tick(&input(0, quiet(), d.conn));
        assert!(!d.m.is_active());
        assert!(!d.m.take_pending_cancel());
        let mut d = ConfirmDriver::new();
        d.tap(UP);
        d.m.tick(&input(Z, quiet(), d.conn));
        d.m.reset();
        assert!(!d.m.take_pending_cancel());
    }

    #[test]
    fn the_opening_line_shows_only_while_the_net_is_opening() {
        let mut m = Menu::new(ini());
        m.open(0);
        let mut rows = MenuRows::new();
        m.render(Conn::Waiting, &quiet(), 0, &mut rows);
        let plain: Vec<String> = rows.lines[..rows.len]
            .iter()
            .map(|l| l.as_str().to_string())
            .collect();
        assert!(!plain.iter().any(|l| l.contains("準備")), "{plain:?}");
        m.set_opening(true);
        m.render(Conn::Waiting, &quiet(), 0, &mut rows);
        let t: Vec<String> = rows.lines[..rows.len]
            .iter()
            .map(|l| l.as_str().to_string())
            .collect();
        assert!(t.contains(&T_OPENING.ja.to_string()), "{t:?}");
        assert!(
            t.iter().any(|l| l.contains(T_CREATE.ja)) && t.iter().any(|l| l.contains(T_PASTE.ja))
        );
        m.set_opening(false);
        m.render(Conn::Waiting, &quiet(), 0, &mut rows);
        let t2: Vec<String> = rows.lines[..rows.len]
            .iter()
            .map(|l| l.as_str().to_string())
            .collect();
        assert_eq!(t2, plain);
    }

    #[test]
    fn texts_name_buttons_not_keys_and_say_delay_not_okure() {
        for line in [T_KEYS.ja, T_KEYS_CONFIRM.ja] {
            assert!(
                line.contains("決定") && line.contains("キャンセル"),
                "{line}"
            );
            for key in [" Z ", " X ", " V ", "Z ", "X ", "Zキー", "Xキー", "Vキー"] {
                assert!(!line.contains(key), "{line} に {key:?}");
            }
        }
        for t in TEXTS.iter().map(|t| t.ja) {
            assert!(!t.contains("遅れ"), "「遅れ」は「delay」に替えた: {t}");
            assert!(!t.contains("フレーム"), "{t}");
        }
    }

    fn texts_of(m: &Menu, note: &Note) -> Vec<String> {
        let mut r = MenuRows::new();
        m.render(Conn::Waiting, note, 1_000_000, &mut r);
        r.lines[..r.len]
            .iter()
            .map(|l| l.as_str().to_string())
            .collect()
    }

    #[test]
    fn the_room_item_shows_only_with_a_room_server_and_sits_above_create() {
        let off = Menu::new(ini());
        let mut m = off;
        m.open(0);
        let t = texts_of(&m, &quiet());
        assert!(
            !t.iter()
                .any(|l| l.trim_start_matches(['>', ' ']) == T_ROOM.ja),
            "{t:?}"
        );
        assert!(!t.iter().any(|l| l == T_GROUP_PLAY.ja), "{t:?}");
        assert_eq!(t[0], T_GROUP_CODE.ja, "{t:?}");
        assert_eq!(t[1], format!("> {}", T_CREATE.ja), "{t:?}");
        let mut d = Driver::new();
        d.m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
        d.m.open(0);
        let t = d.text();
        assert_eq!(t[0], T_GROUP_PLAY.ja, "{t:?}");
        assert_eq!(t[1], format!("> {}", T_RANDOM.ja), "{t:?}");
        assert_eq!(
            t[2],
            format!("  {}", T_ROOM.ja),
            "ランダムマッチとルームマッチの間は詰める"
        );
        assert!(t[3].starts_with(&format!("  {}", T_ROOM_NAME.ja)), "{t:?}");
        assert_eq!(t[4], "");
        assert_eq!(t[5], T_GROUP_WATCH.ja, "{t:?}");
        assert_eq!(
            t[6],
            format!("  {}", T_RANDOM.ja),
            "観戦の先頭はランダムマッチ"
        );
        assert_eq!(t[7], format!("  {}", T_ROOM.ja), "観戦の中のルームマッチ");
        assert_eq!(t[8], "");
        assert_eq!(t[9], T_GROUP_CODE.ja, "{t:?}");
        assert_eq!(t[10], format!("  {}", T_CREATE.ja), "{t:?}");
        d.cursor_to(Item::Room);
        d.tap(Z);
        assert_eq!(d.cmds, vec![], "入力を経ずに指示が出た");
        assert!(d.m.wants_text(), "入力の状態にならない");
        d.tap(ESC);
        assert!(!d.m.wants_text() && d.m.is_active());
        for _ in 0..4 {
            d.tap(DOWN);
        }
        d.tap(Z);
        assert_eq!(d.cmds.last(), Some(&Cmd::Create));
        for _ in 0..4 {
            d.tap(UP);
        }
        assert_eq!(d.m.cursor, 1, "ランダムマッチの下はルームマッチ");
        d.tap(UP);
        assert_eq!(d.m.cursor, 0, "先頭はランダムマッチ");
        d.tap(UP);
        assert_eq!(d.m.cursor, 12, "上の端で折り返して戻る");
        d.note.state = CodeState::RoomWaiting;
        let t = d.text();
        assert!(t.iter().any(|l| l.contains(T_CANCEL.ja)), "{t:?}");
        assert_eq!(t[1], format!("  {}", T_RANDOM.ja), "待ちの間も選び直せる");
        d.cursor_to(Item::Random);
        for _ in 0..7 {
            d.tap(DOWN);
        }
        assert_eq!(d.m.cursor, 0, "7 つで 1 周");
        for _ in 0..5 {
            d.tap(DOWN);
        }
        d.tap(Z);
        assert_eq!(d.cmds.last(), Some(&Cmd::Cancel));
        let mut m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
        m.open(0);
        let mut rows = MenuRows::new();
        m.render(connected(), &quiet(), 0, &mut rows);
        assert!(
            !rows.lines[..rows.len]
                .iter()
                .any(|l| l.as_str().contains(T_ROOM.ja))
        );
    }

    /// 名前・サイド・ルーム名（空）が全部ある待ちの外のメニュー（項目が最大の組み合わせ）。
    fn full_menu_driver() -> Driver {
        let mut d = Driver::new();
        d.m = Menu::new(ini())
            .with_room(RoomItem::On(RoomBuf::new()))
            .with_player_name(NameBuf::lossy("Alice"))
            .with_seat(SeatWish::P1);
        d.m.open(0);
        d
    }

    #[test]
    fn group_headings_come_once_before_their_first_item_and_the_cursor_never_rests_on_them() {
        let d = full_menu_driver();
        assert_eq!(
            d.text(),
            [
                T_GROUP_PLAY.ja.to_string(),
                format!("> {}", T_RANDOM.ja),
                format!("  {}", T_ROOM.ja),
                format!("  {}　{}", T_ROOM_NAME.ja, T_ROOM_UNSET.ja),
                String::new(),
                T_GROUP_WATCH.ja.to_string(),
                format!("  {}", T_RANDOM.ja),
                format!("  {}", T_ROOM.ja),
                String::new(),
                T_GROUP_CODE.ja.to_string(),
                format!("  {}", T_CREATE.ja),
                format!("  {}", T_PASTE.ja),
                format!("  {}", T_SPECTATE_CODE_PASTE.ja),
                String::new(),
                T_GROUP_LAN.ja.to_string(),
                format!("  {}", T_LAN_HOST.ja),
                format!("  {}", T_LAN_CLIENT.ja),
                format!("  {}", T_LAN_WATCH.ja),
                String::new(),
                format!("  {}　Alice", T_GROUP_SETTINGS.ja),
                format!("  {}", T_BACK.ja),
                String::new(),
                T_KEYS.ja.to_string(),
            ]
        );
        let styles: Vec<RowStyle> = d.rows().styles[..d.rows().len].to_vec();
        assert_eq!(
            styles[..18],
            [
                RowStyle::Title,
                RowStyle::Selected,
                RowStyle::Normal,
                RowStyle::Normal,
                RowStyle::GapMedium,
                RowStyle::Title,
                RowStyle::Normal,
                RowStyle::Normal,
                RowStyle::GapMedium,
                RowStyle::Title,
                RowStyle::Normal,
                RowStyle::Normal,
                RowStyle::Normal,
                RowStyle::GapMedium,
                RowStyle::Title,
                RowStyle::Normal,
                RowStyle::Normal,
                RowStyle::Normal,
            ]
        );
        assert_eq!(
            styles[18],
            RowStyle::GapSmall,
            "設定の前は小さい隙間（中くらいだと枠が画面の高さを越える）"
        );
        let r = d.rows();
        let styles: Vec<(&str, RowStyle)> = r.lines[..r.len]
            .iter()
            .zip(&r.styles[..r.len])
            .filter(|(l, _)| {
                [
                    T_GROUP_PLAY.ja,
                    T_GROUP_WATCH.ja,
                    T_GROUP_CODE.ja,
                    T_GROUP_LAN.ja,
                ]
                .contains(&l.as_str())
            })
            .map(|(l, s)| (l.as_str(), *s))
            .collect();
        assert_eq!(
            styles,
            [
                (T_GROUP_PLAY.ja, RowStyle::Title),
                (T_GROUP_WATCH.ja, RowStyle::Title),
                (T_GROUP_CODE.ja, RowStyle::Title),
                (T_GROUP_LAN.ja, RowStyle::Title)
            ]
        );
        let mut m = Menu::new(ini());
        m.open(0);
        assert_eq!(
            texts_of(&m, &quiet())[..12],
            [
                T_GROUP_CODE.ja.to_string(),
                format!("> {}", T_CREATE.ja),
                format!("  {}", T_PASTE.ja),
                // サーバーが無くても観戦コードとLANの行は出る（開いたときのカーソルは接続コードの先頭）。
                format!("  {}", T_SPECTATE_CODE_PASTE.ja),
                String::new(),
                T_GROUP_LAN.ja.to_string(),
                format!("  {}", T_LAN_HOST.ja),
                format!("  {}", T_LAN_CLIENT.ja),
                format!("  {}", T_LAN_WATCH.ja),
                String::new(),
                format!("  {}", T_GROUP_SETTINGS.ja),
                format!("  {}", T_BACK.ja),
            ]
        );
        let mut d = full_menu_driver();
        d.note.state = CodeState::RoomWaiting;
        d.note.since = 1_000_000 - 42;
        let t = d.text();
        assert_eq!(
            t[..11],
            [
                T_GROUP_PLAY.ja.to_string(),
                format!("> {}", T_RANDOM.ja),
                format!("  {}{}0:42", T_ROOM.ja, T_WAITING_MARK.ja),
                String::new(),
                T_GROUP_CODE.ja.to_string(),
                format!("  {}", T_CREATE.ja),
                format!("  {}", T_PASTE.ja),
                String::new(),
                format!("  {}　Alice", T_GROUP_SETTINGS.ja),
                format!("  {}", T_CANCEL.ja),
                format!("  {}", T_BACK.ja),
            ],
            "{t:?}"
        );
        let mut d = full_menu_driver();
        d.note.state = CodeState::SpectateIdle;
        assert_eq!(
            d.text()[..11],
            [
                T_GROUP_WATCH.ja.to_string(),
                format!("> {}", T_RANDOM.ja),
                format!("  {}", T_ROOM.ja),
                String::new(),
                T_GROUP_CODE.ja.to_string(),
                format!("  {}", T_SPECTATE_CODE_PASTE.ja),
                String::new(),
                T_GROUP_LAN.ja.to_string(),
                format!("  {}", T_LAN_WATCH.ja),
                String::new(),
                format!("  {}", T_BACK.ja),
            ]
        );
        let mut d = full_menu_driver();
        d.conn = connected();
        assert_eq!(d.text()[0], format!("> {}", T_BACK.ja));
        let mut d = full_menu_driver();
        d.note = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
        assert_eq!(d.text()[0], format!("> {}", T_SPECTATE_CANCEL.ja));
        let mut m = Menu::new(ini());
        m.open(0);
        let note = spectate_note(CodeState::SpectateIdle, Event::None);
        assert_eq!(
            texts_of(&m, &note)[..7],
            [
                T_GROUP_CODE.ja.to_string(),
                format!("> {}", T_SPECTATE_CODE_PASTE.ja),
                String::new(),
                T_GROUP_LAN.ja.to_string(),
                format!("  {}", T_LAN_WATCH.ja),
                String::new(),
                format!("  {}", T_BACK.ja),
            ]
        );
        let mut d = full_menu_driver();
        let (items, n) = d.m.items(d.conn, d.note.state);
        assert_eq!(n, 13, "{:?}", &items[..n]);
        for i in 0..2 * n {
            let r = d.rows();
            let marked: Vec<&str> = r.lines[..r.len]
                .iter()
                .map(LineBuf::as_str)
                .filter(|l| l.starts_with("> "))
                .collect();
            assert_eq!(marked.len(), 1, "{i} 回目: {marked:?}");
            let selected: Vec<RowStyle> = r.styles[..r.len]
                .iter()
                .copied()
                .filter(|s| *s == RowStyle::Selected)
                .collect();
            assert_eq!(selected.len(), 1, "{i} 回目");
            for (l, s) in r.lines[..r.len].iter().zip(&r.styles[..r.len]) {
                if *s == RowStyle::Title {
                    assert!(!l.as_str().starts_with("> "), "見出しに印: {}", l.as_str());
                }
            }
            let at = d.m.settled_cursor(&d.m.items(d.conn, d.note.state));
            assert_eq!(
                at,
                i % n,
                "{i} 回目: 見出しや隙間の行を数えて動いた（開いたときは「ランダムマッチ」から）"
            );
            d.tap(DOWN);
        }
        assert_eq!(d.m.cursor, 0, "2 周して戻る");
        d.tap(UP);
        assert_eq!(d.m.cursor, n - 1);
        assert!(d.text().contains(&format!("> {}", T_BACK.ja)));
    }

    #[test]
    fn settings_run_name_seat_then_shape_on_their_own_screen() {
        let screen = |m: &Menu, state: CodeState| {
            let mut m = *m;
            m.state = State::Settings;
            items_of(&m, Conn::Waiting, state)
        };
        let full = full_menu_driver().m;
        assert_eq!(
            items_of(&full, Conn::Waiting, CodeState::Idle),
            [
                Item::Random,
                Item::Room,
                Item::RoomName,
                Item::SpectateRandom,
                Item::Spectate,
                Item::Create,
                Item::Paste,
                Item::SpectateCode,
                Item::LanHost,
                Item::LanClient,
                Item::LanWatch,
                Item::Settings,
                Item::Back
            ]
        );
        assert!(items_of(&full, Conn::Waiting, CodeState::Idle).len() <= ITEMS_MAX);
        assert_eq!(
            screen(&full, CodeState::Idle),
            [
                Item::Name,
                Item::Seat,
                Item::Format,
                Item::Delay,
                Item::Lang,
                Item::Back
            ]
        );
        for (name, room, seat) in (0..8).map(|b| (b & 1 != 0, b & 2 != 0, b & 4 != 0)) {
            let mut m = Menu::new(ini());
            if name {
                m = m.with_player_name(NameBuf::lossy("Alice"));
            }
            if room {
                m = m.with_room(RoomItem::On(RoomBuf::new()));
            }
            if seat {
                m = m.with_seat(SeatWish::P1);
            }
            let want: Vec<Item> = [
                (name, Item::Name),
                (seat, Item::Seat),
                (true, Item::Format),
                (true, Item::Delay),
                (true, Item::Lang),
                (true, Item::Back),
            ]
            .into_iter()
            .filter(|(on, _)| *on)
            .map(|(_, i)| i)
            .collect();
            assert_eq!(screen(&m, CodeState::Idle), want, "{name} {room} {seat}");
            assert_eq!(
                items_of(&m, Conn::Waiting, CodeState::Idle).contains(&Item::RoomName),
                room,
                "ルーム名の行は入口のメニューに出る: {name} {room} {seat}"
            );
        }
        for st in [
            CodeState::Offered,
            CodeState::RoomWaiting,
            CodeState::Linking,
        ] {
            assert_eq!(
                screen(&full, st),
                [Item::Format, Item::Delay, Item::Lang, Item::Back],
                "待ちの間も設定の画面は開け、形は変えられる: {st:?}"
            );
        }
        let mut opening = full_menu_driver();
        opening.m.set_opening(true);
        assert_eq!(
            screen(&opening.m, CodeState::Idle),
            [Item::Format, Item::Delay, Item::Lang, Item::Back]
        );
        let t = full_menu_driver().text();
        let pos = |label: &str| {
            t.iter()
                .position(|l| l.trim_start_matches(['>', ' ']).starts_with(label))
                .unwrap_or_else(|| panic!("{label} の行が無い: {t:?}"))
        };
        assert!(pos(T_ROOM.ja) < pos(T_ROOM_NAME.ja), "{t:?}");
        let mut d = full_menu_driver();
        d.cursor_to(Item::Name);
        let t = d.text();
        let pos = |label: &str| {
            t.iter()
                .position(|l| l.trim_start_matches(['>', ' ']).starts_with(label))
                .unwrap_or_else(|| panic!("{label} の行が無い: {t:?}"))
        };
        assert!(pos(T_NAME.ja) < pos(T_SEAT.ja), "{t:?}");
        assert!(pos(T_SEAT.ja) < pos(T_FORMAT.ja), "{t:?}");
        assert!(pos(T_FORMAT.ja) < pos(T_DELAY_ROW.ja), "{t:?}");
        assert!(pos(T_DELAY_ROW.ja) < pos(T_LANG.ja), "{t:?}");
        assert!(pos(T_GROUP_SETTINGS.ja) < pos(T_NAME.ja), "{t:?}");
    }

    #[test]
    fn a_decided_room_name_starts_without_the_input_and_an_empty_one_opens_it() {
        let abc = RoomBuf::from_name("abc").unwrap();
        let with_name = |name: RoomBuf| {
            let mut d = Driver::new();
            d.m = Menu::new(ini()).with_room(RoomItem::On(name));
            d.m.open(0);
            d.cursor_to(Item::Room);
            d
        };
        let mut d = with_name(abc);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::Room(abc)]);
        assert!(!d.m.wants_text(), "決まった名なのに入力が開いた");
        assert!(d.m.is_active(), "メニューが閉じた");
        d.cursor_to(Item::Spectate);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::Room(abc), Cmd::Spectate(abc)]);
        assert!(!d.m.wants_text(), "決まった名なのに観戦の入力が開いた");
        let mut d = with_name(RoomBuf::new());
        d.tap(Z);
        assert_eq!(d.cmds, vec![], "空の名で指示が出た");
        assert!(d.m.wants_text(), "空なのに入力が開かない");
        assert_eq!(d.m.edit_for, EditFor::Wait);
        d.tick_text(ESC, "");
        d.idle(2);
        assert!(!d.m.wants_text() && d.m.is_active());
        d.cursor_to(Item::Spectate);
        d.tap(Z);
        assert_eq!(d.cmds, vec![], "空の名で観戦の指示が出た");
        assert!(d.m.wants_text(), "空なのに観戦の入力が開かない");
        assert_eq!(d.m.edit_for, EditFor::Spectate);
        d.tick_text(0, "xyz");
        let out = d.tick_text(0, ENTER);
        let xyz = RoomBuf::from_name("xyz").unwrap();
        assert_eq!(out.cmd, Some(Cmd::Spectate(xyz)));
        d.idle(3);
        d.tap(Z);
        assert!(!d.m.wants_text());
        assert_eq!(d.cmds.last(), Some(&Cmd::Spectate(xyz)));
        assert_eq!(d.cmds.len(), 2, "{:?}", d.cmds);
    }

    #[test]
    fn deciding_the_room_name_setting_only_asks_to_remember_it_and_the_next_start_uses_it() {
        let row = |d: &Driver, name: &str| {
            d.text()
                .iter()
                .any(|l| l.trim_start_matches(['>', ' ']) == format!("{}　{name}", T_ROOM_NAME.ja))
        };
        let mut d = Driver::open_room_set_input("");
        assert_eq!(d.text()[0], T_ROOM_NAME.ja);
        d.tick_text(0, "my-room");
        let out = d.tick_text(0, ENTER);
        let mine = RoomBuf::from_name("my-room").unwrap();
        assert_eq!(
            out.cmd,
            Some(Cmd::RoomSet(mine)),
            "設定の Enter の指示が違う"
        );
        assert_eq!(d.cmds, vec![Cmd::RoomSet(mine)]);
        assert!(
            !d.m.wants_text() && d.m.is_active(),
            "決めても入力が閉じない"
        );
        d.idle(2);
        assert!(row(&d, "my-room"), "{:?}", d.text());
        d.cursor_to(Item::Room);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::RoomSet(mine), Cmd::Room(mine)]);
        d.cursor_to(Item::Spectate);
        d.tap(Z);
        assert_eq!(
            d.cmds,
            vec![Cmd::RoomSet(mine), Cmd::Room(mine), Cmd::Spectate(mine)]
        );
        assert!(!d.m.wants_text());
        d.cursor_to(Item::RoomName);
        d.tap(Z);
        assert_eq!(d.input_line(), "ルーム名: my-room|");
        d.tick_text(0, "\u{8}".repeat(7).as_str());
        d.tick_text(0, "new");
        let out = d.tick_text(0, ENTER);
        let new = RoomBuf::from_name("new").unwrap();
        assert_eq!(out.cmd, Some(Cmd::RoomSet(new)));
        d.idle(2);
        assert!(row(&d, "new") && !row(&d, "my-room"), "{:?}", d.text());
        d.cursor_to(Item::Room);
        d.tap(Z);
        assert_eq!(d.cmds.last(), Some(&Cmd::Room(new)));
        assert_eq!(d.cmds.len(), 5, "{:?}", d.cmds);
        d.cursor_to(Item::RoomName);
        d.tap(Z);
        d.tick_text(0, "zzz");
        d.tick_text(ESC, "");
        d.idle(3);
        assert!(!d.m.wants_text() && d.m.is_active());
        assert!(row(&d, "new"), "{:?}", d.text());
        assert_eq!(d.cmds.len(), 5, "Esc で指示が出た");
        d.tap(Z);
        d.tick_text(0, "\u{8}".repeat(3).as_str());
        let out = d.tick_text(0, ENTER);
        assert_eq!(out.cmd, None);
        assert!(d.m.wants_text(), "空の名で入力が閉じた");
        assert!(d.text().iter().any(|l| l == T_ROOM_INPUT_EMPTY.ja));
    }

    #[test]
    fn the_two_rows_use_the_hud_wording() {
        let value = |d: &Driver, label: Tx| {
            let want = format!("{}◀ ", lab8(label, Lang::Ja));
            d.text()
                .iter()
                .find_map(|l| {
                    l.trim_start_matches(['>', ' '])
                        .strip_prefix(&want)
                        .and_then(|v| v.strip_suffix(" ▶"))
                        .map(str::to_string)
                })
                .unwrap_or_else(|| panic!("{} の行が無い: {:?}", label.ja, d.text()))
        };
        for (mode, delay, fmt, dl) in [
            (Mode::Rollback, 0u8, T_FORMAT_ROLLBACK.ja, "0F"),
            (Mode::Rollback, 5, T_FORMAT_ROLLBACK.ja, "5F"),
            (Mode::Delay, 1, T_FORMAT_DELAY.ja, "1F"),
        ] {
            let mut d = Driver::new();
            d.m = Menu::new(Shape { mode, delay });
            d.m.open(0);
            d.cursor_to(Item::Format);
            assert_eq!(value(&d, T_FORMAT), fmt, "{mode:?}");
            assert_eq!(value(&d, T_DELAY_ROW), dl, "{mode:?}");
        }
        assert_eq!(
            (T_FORMAT_ROLLBACK.ja, T_FORMAT_DELAY.ja),
            ("rollback", "delay")
        );
        let mut d = Driver::new();
        d.cursor_to(Item::Delay);
        let mut seen = vec![value(&d, T_DELAY_ROW)];
        for key in [LEFT, LEFT, LEFT, RIGHT] {
            d.tap(key);
            seen.push(value(&d, T_DELAY_ROW));
        }
        assert_eq!(seen, ["1F", "0F", "auto", "auto", "0F"]);
        let t = d.text().join("\n");
        for old in ["通信方式", "Rollback（", "Delay", "delay 方式"] {
            assert!(!t.contains(old), "{old}: {t}");
        }
    }

    /// `CodeState`の全部（番号0〜12）。
    const ALL_STATES: [CodeState; 13] = [
        CodeState::Idle,
        CodeState::Offered,
        CodeState::Replied,
        CodeState::Linking,
        CodeState::RoomJoining,
        CodeState::RoomWaiting,
        CodeState::RoomLinking,
        CodeState::SpectateJoining,
        CodeState::SpectateWaiting,
        CodeState::SpectateLinking,
        CodeState::SpectateIdle,
        CodeState::LanWaiting,
        CodeState::LanLinking,
    ];

    fn spectate_note(state: CodeState, event: Event) -> Note {
        Note {
            seq: 1,
            event,
            state,
            room: sanitize_room("abc", |_| true),
            name: sanitize_name(b"peer", |_| true),
            since: 1_000_000 - 552,
            ..Note::default()
        }
    }

    fn items_of(m: &Menu, conn: Conn, state: CodeState) -> Vec<Item> {
        let (v, n) = m.items(conn, state);
        v[..n].to_vec()
    }

    #[test]
    fn the_spectate_item_follows_the_wait_state() {
        let on = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
        let off = Menu::new(ini());
        let w = Conn::Waiting;
        for st in ALL_STATES {
            let its = items_of(&off, w, st);
            assert!(
                !its.contains(&Item::Spectate)
                    && !its.contains(&Item::SpectateRandom)
                    && !its.contains(&Item::Room)
                    && !its.contains(&Item::Random),
                "{st:?}: {its:?}"
            );
            // 観戦コード入力はサーバーを使わないのでサーバーが無くても出る（何も待っていない間だけ）。
            assert_eq!(
                its.contains(&Item::SpectateCode),
                matches!(st, CodeState::Idle | CodeState::SpectateIdle),
                "{st:?}: {its:?}"
            );
        }
        assert_eq!(
            items_of(&off, w, CodeState::Idle),
            [
                Item::Create,
                Item::Paste,
                Item::SpectateCode,
                Item::LanHost,
                Item::LanClient,
                Item::LanWatch,
                Item::Settings,
                Item::Back
            ]
        );
        assert_eq!(
            items_of(&on, w, CodeState::Idle),
            [
                Item::Random,
                Item::Room,
                Item::RoomName,
                Item::SpectateRandom,
                Item::Spectate,
                Item::Create,
                Item::Paste,
                Item::SpectateCode,
                Item::LanHost,
                Item::LanClient,
                Item::LanWatch,
                Item::Settings,
                Item::Back
            ]
        );
        for st in [
            CodeState::Offered,
            CodeState::Replied,
            CodeState::Linking,
            CodeState::RoomJoining,
            CodeState::RoomWaiting,
            CodeState::RoomLinking,
        ] {
            assert_eq!(
                items_of(&on, w, st),
                [
                    Item::Random,
                    Item::Room,
                    Item::Create,
                    Item::Paste,
                    Item::Settings,
                    Item::Cancel,
                    Item::Back
                ],
                "{st:?}"
            );
        }
        for st in [
            CodeState::SpectateJoining,
            CodeState::SpectateWaiting,
            CodeState::SpectateLinking,
        ] {
            assert_eq!(items_of(&on, w, st), [Item::SpectateCancel], "{st:?}");
            assert_eq!(items_of(&off, w, st), [Item::SpectateCancel], "{st:?}");
        }
        assert_eq!(
            items_of(&on, w, CodeState::SpectateIdle),
            [
                Item::SpectateRandom,
                Item::Spectate,
                Item::SpectateCode,
                Item::LanWatch,
                Item::Back
            ]
        );
        assert_eq!(
            items_of(&off, w, CodeState::SpectateIdle),
            [Item::SpectateCode, Item::LanWatch, Item::Back]
        );
        for st in ALL_STATES {
            let its = items_of(&on, w, st);
            assert_eq!(
                its.contains(&Item::LanHost) && its.contains(&Item::LanClient),
                st == CodeState::Idle,
                "ホストとクライアントは何も待っていない間だけ: {st:?}"
            );
            assert_eq!(
                its.contains(&Item::LanWatch),
                matches!(st, CodeState::Idle | CodeState::SpectateIdle),
                "LAN の観戦は待っていない間と観戦者の待ちの後だけ: {st:?}"
            );
        }
        for st in ALL_STATES {
            if !matches!(st, CodeState::Idle | CodeState::SpectateIdle) {
                assert!(
                    !items_of(&on, w, st).contains(&Item::SpectateCode),
                    "{st:?}"
                );
            }
        }
        for st in ALL_STATES {
            assert_eq!(items_of(&on, connected(), st), [Item::Back], "{st:?}");
        }
        for st in ALL_STATES {
            assert!(items_of(&on, w, st).len() <= ITEMS_MAX, "{st:?}");
        }
        let mut d = Driver::new();
        d.m = on;
        d.m.open(0);
        d.note = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
        let t = d.text();
        assert_eq!(t[0], format!("> {}", T_SPECTATE_CANCEL.ja), "{t:?}");
        for gone in [
            T_CREATE.ja,
            T_PASTE.ja,
            T_FORMAT.ja,
            T_DELAY_ROW.ja,
            T_RANDOM.ja,
            T_ROOM.ja,
            T_ROOM_NAME.ja,
            T_CANCEL.ja,
        ] {
            assert!(!t.iter().any(|l| l.contains(gone)), "{gone}: {t:?}");
        }
        for heading in [
            T_GROUP_PLAY.ja,
            T_GROUP_WATCH.ja,
            T_GROUP_CODE.ja,
            T_GROUP_SETTINGS.ja,
        ] {
            assert!(!t.iter().any(|l| l == heading), "{heading}: {t:?}");
        }
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::SpectateCancel]);
        d.tap(DOWN);
        d.tap(UP);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::SpectateCancel, Cmd::SpectateCancel]);
    }

    #[test]
    fn the_watch_code_row_decides_to_watch_by_code_with_or_without_a_room_server() {
        for room in [RoomItem::Off, RoomItem::On(RoomBuf::new())] {
            let mut d = Driver::new();
            d.m = Menu::new(ini()).with_room(room);
            d.m.open(0);
            d.cursor_to(Item::SpectateCode);
            let t = d.text();
            assert!(
                t.contains(&format!("> {}", T_SPECTATE_CODE_PASTE.ja)),
                "{t:?}"
            );
            d.tap(Z);
            assert_eq!(d.cmds, vec![Cmd::SpectateCode], "{room:?}");
            assert!(!d.m.wants_text(), "観戦コードはルーム名を打たない");
        }
        // ルームの行を決定しても観戦コードの指示は出ない（行の取り違え）。
        let mut d = Driver::new();
        d.m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::from_name("abc").unwrap()));
        d.m.open(0);
        d.cursor_to(Item::Spectate);
        d.tap(Z);
        assert!(!d.cmds.contains(&Cmd::SpectateCode), "{:?}", d.cmds);
    }

    #[test]
    fn the_copy_notices_are_one_line_each_fit_the_top_left_and_only_results_have_one() {
        let game = game_font_spec("");
        // 左上の行は画面の幅から左右の余白（6画素）を除いた幅まで（`net_ui`の`TL_X`）。
        let limit = 640 - 2 * 6;
        for lang in Lang::ALL {
            let hint = copy_hint(lang);
            assert!(hint.contains("Ctrl+C"), "{hint}");
            assert!(crate::ui_layout::text_width(&game, hint) <= limit, "{hint}");
            for ev in EVENTS {
                let n = copy_notice(ev, lang);
                assert_eq!(n.is_some(), ev.is_copy_result(), "{ev:?}");
                if let Some((text, _)) = n {
                    let w = crate::ui_layout::text_width(&game, text);
                    assert!(w <= limit, "{lang:?} {ev:?}: {w} 画素 > {limit}");
                    assert!(!text.is_empty() && !text.contains('\n'));
                }
            }
            assert_eq!(
                copy_notice(Event::SpectateCodeCopied, lang).map(|n| n.1),
                Some(RowStyle::Normal)
            );
            assert_eq!(
                copy_notice(Event::SpectateCodeHostOnly, lang).map(|n| n.1),
                Some(RowStyle::Normal)
            );
            let (failed, style) = copy_notice(Event::SpectateCodeClipWrite, lang).unwrap();
            assert_eq!(style, RowStyle::Warn);
            assert!(failed.contains("Ctrl+C"), "やり直す手段を言う: {failed}");
            let off = watch_off_hint(lang);
            assert!(crate::ui_layout::text_width(&game, off) <= limit, "{off}");
        }
        assert_eq!(copy_hint(Lang::Ja), "Ctrl+Cで観戦コードをコピーできます。");
        assert_eq!(copy_hint(Lang::En), "Press Ctrl+C to copy the watch code.");
        assert_eq!(
            watch_off_hint(Lang::Ja),
            "相手が観戦を許可していないので、この試合は観戦できません。"
        );
        assert_eq!(
            watch_off_hint(Lang::En),
            "Your opponent does not allow watching this match."
        );
        for (lang, want) in [
            (
                Lang::Ja,
                "相手が観戦を許可していないので、観戦コードは作成できません。",
            ),
            (
                Lang::En,
                "Your opponent does not allow watching, so no watch code was made.",
            ),
        ] {
            assert_eq!(
                copy_notice(Event::SpectateCodePeerOff, lang),
                Some((want, RowStyle::Normal))
            );
        }
    }

    #[test]
    fn no_text_names_a_copy_menu_row_because_copying_is_the_ctrl_c_key() {
        // 観戦コードのコピーはメニューの項目でなくキー。画面の文に古い項目名（「観戦コードをコピー」）を残さない。
        for tx in TEXTS {
            for lang in Lang::ALL {
                let t = tx.get(lang);
                assert!(!t.contains("観戦コードをコピー」"), "{t}");
                assert!(!t.contains("Copy watch code"), "{t}");
            }
        }
    }

    #[test]
    fn a_spectate_cancel_returns_to_the_old_items_or_keeps_the_watcher_items() {
        let mut d = Driver::new();
        d.m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
        d.m.open(0);
        d.note = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::SpectateCancel]);
        d.note = spectate_note(CodeState::Idle, Event::SpectateCancelled);
        let t = d.text();
        assert_eq!(t[0], T_GROUP_PLAY.ja, "{t:?}");
        assert_eq!(t[1], format!("> {}", T_RANDOM.ja), "{t:?}");
        assert!(t.iter().any(|l| l.contains(T_CREATE.ja)), "{t:?}");
        assert!(t.contains(&T_SPECTATE_CANCELLED.ja.to_string()), "{t:?}");
        assert_eq!(corner(&d.note).0, 0, "取りやめた行が左上に残った");
        d.note = spectate_note(CodeState::SpectateIdle, Event::SpectateCancelled);
        let t = d.text();
        assert_eq!(t[0], T_GROUP_WATCH.ja, "{t:?}");
        assert_eq!(t[1], format!("> {}", T_RANDOM.ja), "{t:?}");
        assert_eq!(t[2], format!("  {}", T_ROOM.ja), "{t:?}");
        assert!(!t.iter().any(|l| l.contains(T_CREATE.ja)), "{t:?}");
        d.m.cursor = 5;
        let t = d.text();
        assert_eq!(
            t.iter().filter(|l| l.starts_with("> ")).collect::<Vec<_>>(),
            [&format!("> {}", T_BACK.ja)]
        );
        d.tap(Z);
        assert!(!d.m.wants_text() && !d.m.is_active(), "戻るで閉じない");
        assert_eq!(d.cmds, vec![Cmd::SpectateCancel], "決定が別の指示になった");
        d.m.open(0);
        d.cursor_to(Item::Spectate);
        d.tap(Z);
        assert!(d.m.wants_text());
        assert_eq!(d.m.edit_for, EditFor::Spectate);
    }

    /// ルーム名が空のメニューで観戦の「ルームマッチ」を決定して入力を開く。
    fn open_spectate_input() -> Driver {
        let mut d = Driver::new();
        d.m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
        d.m.open(0);
        d.cursor_to(Item::Spectate);
        d.tap(Z);
        assert!(d.m.wants_text(), "観戦の入力が開かない");
        assert_eq!(d.m.edit_for, EditFor::Spectate);
        d
    }

    #[test]
    fn spectate_input_is_the_room_input_with_its_own_title_and_command() {
        let mut d = open_spectate_input();
        let t = d.text();
        assert_eq!(t[0], T_SPECTATE.ja, "{t:?}");
        assert_eq!(d.input_line(), "ルーム名: |");
        assert_eq!(t.last().unwrap(), T_ROOM_INPUT_KEYS.ja);
        let w = Driver::open_room_input();
        assert_eq!(w.text()[0], T_ROOM.ja);
        assert_eq!(w.input_line(), d.input_line(), "初めの値が違う");
        d.tick_text(0, "last-room");
        assert_eq!(d.input_line(), "ルーム名: last-room|");
        d.tick_text(0, "\u{8}".repeat(TEXT_PER_TICK).as_str());
        let out = d.tick_text(0, ENTER);
        assert_eq!((out.cmd, d.m.wants_text()), (None, true));
        assert!(d.text().iter().any(|l| l == T_ROOM_INPUT_EMPTY.ja));
        d.tick_text(0, "ＡＢ-あ");
        assert_eq!(d.input_line(), "ルーム名: AB-|");
        let mut e = open_spectate_input();
        e.tick_text(0, "keep");
        e.tick_text(ESC, "");
        assert_eq!(
            (e.cmds.len(), e.m.wants_text(), e.m.is_active()),
            (0, false, true)
        );
        let out = d.tick_text(0, &format!("x{ENTER}"));
        let want = RoomBuf::from_name("AB-x").unwrap();
        assert_eq!(out.cmd, Some(Cmd::Spectate(want)));
        assert!(out.hold_game && !d.m.wants_text());
        d.idle(3);
        d.cursor_to(Item::Room);
        d.cmds.clear();
        d.tap(Z);
        assert!(!d.m.wants_text());
        assert_eq!(d.cmds, vec![Cmd::Room(want)]);
        d.idle(2);
        d.cursor_to(Item::RoomName);
        d.tap(Z);
        assert_eq!(d.m.edit_for, EditFor::RoomSet);
        assert_eq!(d.text()[0], T_ROOM_NAME.ja);
        assert_eq!(d.input_line(), "ルーム名: AB-x|");
    }

    fn event_text(ev: Event, f: impl Fn(&mut Note)) -> Vec<(String, bool)> {
        let mut n = spectate_note(CodeState::SpectateIdle, ev);
        n.room = sanitize_room("secretroom", |_| true);
        f(&mut n);
        let mut out = [LineBuf::new(); STATUS_ROWS];
        let mut w = [false; STATUS_ROWS];
        let k = event_lines(&n, Lang::Ja, &mut out, &mut w);
        (0..k)
            .map(|i| (out[i].as_str().to_string(), w[i]))
            .collect()
    }

    #[test]
    fn each_spectate_failure_has_the_decided_two_lines() {
        let none = |_: &mut Note| {};
        let tx = |v: Vec<(String, bool)>| v.into_iter().map(|(l, _)| l).collect::<Vec<_>>();
        assert_eq!(
            tx(event_text(Event::SpectateUnresponsive, none)),
            [
                "サーバーが応答しません。",
                "時間をおいて観戦の「ルームマッチ」を選び直してください。"
            ]
        );
        assert_eq!(
            tx(event_text(Event::SpectateRefused, none)),
            [
                "サーバーがこのルーム名を受け付けませんでした。",
                "別のルーム名で観戦の「ルームマッチ」を選び直してください。"
            ]
        );
        assert_eq!(
            tx(event_text(Event::SpectateBadCode, none)),
            [
                "相手から届いたコードを読めませんでした。",
                "観戦の「ルームマッチ」を選び直してください。"
            ]
        );
        for theirs in [0u8, 8] {
            let got = tx(event_text(Event::SpectateOtherVersion, |n| {
                n.peer_ver = theirs
            }));
            assert_eq!(got.len(), 2);
            assert_eq!(
                got.concat(),
                other_version_text(PROTO_VER, theirs),
                "バージョン違いの文が既存と違う"
            );
            assert!(got[0].contains(&format!("相手 {theirs}")), "{got:?}");
        }
        assert_eq!(JOINER_GIVE_UP_MS, 30 * 60 * 1000);
        assert_eq!(
            tx(event_text(Event::SpectateGaveUp, none)),
            [
                "30分経ちましたが相手がルームに来ませんでした。",
                "ルーム名をチェックして、観戦の「ルームマッチ」を選び直してください。"
            ]
        );
        assert_eq!(
            tx(event_text(Event::SpectateNoLink, none)),
            [
                "相手と接続できませんでした。",
                "zipにしたlogsフォルダを添えて、開発者に伝えてください。"
            ]
        );
        for ev in [
            Event::SpectateUnresponsive,
            Event::SpectateRefused,
            Event::SpectateBadCode,
            Event::SpectateOtherVersion,
            Event::SpectateGaveUp,
            Event::SpectateNoLink,
        ] {
            let v = event_text(ev, none);
            assert!(ev.is_trouble() && ev.is_room_trouble(), "{ev:?}");
            assert_eq!(v.len(), 2, "{ev:?}");
            assert!(v.iter().all(|(l, warn)| *warn && !l.contains("secretroom")));
            if !matches!(ev, Event::SpectateOtherVersion | Event::SpectateNoLink) {
                assert!(
                    v[1].0.contains("観戦の「ルームマッチ」"),
                    "{ev:?}: {}",
                    v[1].0
                );
                assert!(!v[1].0.contains("「対戦」"), "{ev:?}: {}", v[1].0);
            }
        }
        assert_eq!(
            event_text(Event::SpectateEnded, none),
            [("観戦を終えました。".to_string(), false)]
        );
        assert_eq!(
            event_text(Event::SpectateCancelled, none),
            [("観戦をやめました。".to_string(), false)]
        );
        assert_eq!(
            event_text(Event::SpectatePeer, none),
            [("相手「peer」に接続しています。".to_string(), false)]
        );
        assert_eq!(
            event_text(Event::RoomJoining, none),
            [("ルームのサーバーに接続しています。".to_string(), false)]
        );
    }

    /// 満員の断りは接続した後（1行・断りの色でない）と接続する前（ルームの経路・観戦コードの経路とも理由と次にすること）で文が違う。
    #[test]
    fn a_full_host_is_told_apart_before_and_after_joining() {
        let none = |_: &mut Note| {};
        let tx = |v: Vec<(String, bool)>| v.into_iter().map(|(l, _)| l).collect::<Vec<_>>();
        assert_eq!(
            event_text(Event::SpectateFullEnded, none),
            [(
                "観戦者が満員になったため、観戦を終了しました。".to_string(),
                false
            )]
        );
        assert!(!Event::SpectateFullEnded.is_trouble());
        assert!(Event::SpectateFullEnded.is_room_trouble());
        assert_eq!(
            tx(event_text(Event::SpectateFull, none)),
            [
                "観戦者が満員のため、観戦できませんでした。",
                "時間をおいて観戦の「ルームマッチ」を選び直してください。"
            ]
        );
        assert_eq!(
            tx(event_text(Event::SpectateCodeFull, none)),
            [
                "観戦者が満員のため、観戦できませんでした。",
                "時間をおいて「観戦コード入力」を選び直してください。"
            ]
        );
        for ev in [Event::SpectateFull, Event::SpectateCodeFull] {
            assert!(ev.is_trouble() && ev.is_room_trouble(), "{ev:?}");
            assert!(event_text(ev, none).iter().all(|(_, warn)| *warn), "{ev:?}");
        }
        for (ev, first) in [
            (
                Event::SpectateFullEnded,
                "The spectator slots became full, so watching ended.",
            ),
            (
                Event::SpectateFull,
                "The spectator slots are full, so you could not watch.",
            ),
            (
                Event::SpectateCodeFull,
                "The spectator slots are full, so you could not watch.",
            ),
        ] {
            let mut n = spectate_note(CodeState::SpectateIdle, ev);
            n.room = sanitize_room("abc", |_| true);
            let mut out = [LineBuf::new(); STATUS_ROWS];
            let mut w = [false; STATUS_ROWS];
            let k = event_lines(&n, Lang::En, &mut out, &mut w);
            assert!(k >= 1, "{ev:?}");
            assert_eq!(out[0].as_str(), first, "{ev:?}");
        }
        for ev in [
            Event::SpectateFullEnded,
            Event::SpectateFull,
            Event::SpectateCodeFull,
        ] {
            assert_eq!(Event::from_code(ev.code()), ev);
        }
    }

    #[test]
    fn the_spectate_corner_lines_follow_the_state() {
        let waiting = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
        let (n, l, st) = corner(&waiting);
        assert_eq!(
            (n, l[0].as_str(), l[1].as_str()),
            (1, "観戦 abc で待機中 9:12", "")
        );
        assert_eq!(st[0], RowStyle::Normal);
        assert!(corner_is_band(Conn::Waiting, &waiting, None));
        let joining = spectate_note(CodeState::SpectateJoining, Event::RoomJoining);
        let (n, l, _) = corner(&joining);
        assert_eq!(
            (n, l[0].as_str(), l[1].as_str()),
            (
                2,
                "ルームのサーバーに接続しています。",
                "接続するまでお待ちください。"
            )
        );
        assert!(!corner_is_band(Conn::Waiting, &joining, None));
        let linking = spectate_note(CodeState::SpectateLinking, Event::SpectatePeer);
        let (n, l, st) = corner(&linking);
        assert_eq!(
            (n, l[0].as_str(), l[1].as_str()),
            (1, "相手「peer」に接続しています。", "")
        );
        assert_eq!(st[0], RowStyle::Normal);
        assert!(!corner_is_band(Conn::Waiting, &linking, None));
        for st in ALL_STATES {
            let band = matches!(
                st,
                CodeState::RoomWaiting
                    | CodeState::SpectateWaiting
                    | CodeState::LanWaiting
                    | CodeState::Offered
                    | CodeState::Replied
                    | CodeState::Linking
            );
            assert_eq!(
                corner_is_band(Conn::Waiting, &spectate_note(st, Event::None), None),
                band,
                "{st:?}"
            );
        }
        for (ago, want) in [
            (0u32, "0:00"),
            (601, "10:01"),
            (1_799, "29:59"),
            (86_400 * 3, "99:59"),
        ] {
            let mut n = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
            n.since = 1_000_000u32.wrapping_sub(ago);
            assert_eq!(
                corner(&n).1[0],
                format!("観戦 abc で待機中 {want}"),
                "{ago} 秒前"
            );
        }
        for st in [CodeState::Idle, CodeState::SpectateIdle] {
            let (n, l, s) = corner(&spectate_note(st, Event::SpectateGaveUp));
            assert_eq!(
                (n, l[0].as_str(), l[1].as_str(), s),
                (
                    2,
                    "30分経ちましたが相手がルームに来ませんでした。",
                    "ルーム名をチェックして、観戦の「ルームマッチ」を選び直してください。",
                    [RowStyle::Warn, RowStyle::Warn]
                ),
                "{st:?}"
            );
            let (n, l, s) = corner(&spectate_note(st, Event::SpectateEnded));
            assert_eq!(
                (n, l[0].as_str(), s[0]),
                (1, "観戦を終えました。", RowStyle::Normal),
                "{st:?}"
            );
            assert_eq!(
                corner(&spectate_note(st, Event::SpectateCancelled)).0,
                0,
                "{st:?}"
            );
            assert_eq!(corner(&spectate_note(st, Event::None)).0, 0, "{st:?}");
        }
        let stall = Some(Stall {
            why: StallWhy::NothingReceived,
            fail: FailKind::Unknown,
        });
        let mut out = [LineBuf::new(); 2];
        let mut sty = [RowStyle::Normal; 2];
        let mut blk = [LineBuf::new(); STALL_ROWS];
        let mut bsty = [RowStyle::Normal; STALL_ROWS];
        for st in [
            CodeState::SpectateJoining,
            CodeState::SpectateWaiting,
            CodeState::SpectateLinking,
        ] {
            let note = spectate_note(st, Event::None);
            assert_eq!(
                corner_is_band(Conn::Waiting, &note, None),
                st == CodeState::SpectateWaiting
            );
            corner_lines(
                Conn::Waiting,
                &note,
                1_000_000,
                stall,
                Lang::Ja,
                &mut out,
                &mut sty,
            );
            assert!(
                !out[0].as_str().contains("接続失敗"),
                "{st:?}: {}",
                out[0].as_str()
            );
            let k = stall_block(
                Conn::Waiting,
                &note,
                1_000_000,
                stall,
                Lang::Ja,
                &mut blk,
                &mut bsty,
            );
            assert_eq!(k, 0, "{st:?}: 観戦者に対戦者の警告は出ない");
        }
        let note = spectate_note(CodeState::RoomLinking, Event::RoomPeer);
        let n = corner_lines(
            Conn::Waiting,
            &note,
            1_000_000,
            stall,
            Lang::Ja,
            &mut out,
            &mut sty,
        );
        assert_eq!(n, 0, "警告の場面の左上は stall_block が決める");
        let k = stall_block(
            Conn::Waiting,
            &note,
            1_000_000,
            stall,
            Lang::Ja,
            &mut blk,
            &mut bsty,
        );
        assert_eq!(k, 4);
        assert_eq!(blk[0].as_str(), "接続失敗：");
    }

    #[test]
    fn the_spectate_waiting_line_fits_the_match_line_width() {
        for lang in Lang::ALL {
            the_spectate_waiting_line_fits_the_match_line_width_in(lang);
        }
    }

    fn the_spectate_waiting_line_fits_the_match_line_width_in(lang: Lang) {
        use crate::ui_layout::{HUD_TEXT_MAX_W, text_width_plain};
        let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        let known = |c: char| spec.slot_of(c).is_some();
        let mut widest = (0u32, String::new());
        for room in [
            "W".repeat(ROOM_UNITS),
            "部".repeat(ROOM_UNITS),
            "a".to_string(),
        ] {
            for ago in [0u32, 59, 1_799, 86_399, 7 * 86_400 + 1, i32::MAX as u32] {
                let mut n = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
                n.room = sanitize_room(&room, known);
                n.since = 1_000_000u32.wrapping_sub(ago);
                let l = corner_in(lang, &n).1[0].clone();
                assert!(l.chars().all(known), "{l}");
                let w = text_width_plain(&spec, &l);
                assert!(w <= HUD_TEXT_MAX_W, "「{l}」 {w} 画素 > {HUD_TEXT_MAX_W}");
                if w > widest.0 {
                    widest = (w, l);
                }
            }
        }
        std::eprintln!(
            "いちばん広い観戦の待機中の行({lang:?}): 「{}」 {} 画素 / 上限 {HUD_TEXT_MAX_W}",
            widest.1,
            widest.0
        );
        // 全角の名前は2枠単位で切れるので半角の枠の余りが1枠まで出る。
        assert!(widest.0 + 2 * 7 > HUD_TEXT_MAX_W, "{widest:?}");
        let open = T_SPECTATE_OPEN.get(lang);
        let close = T_ROOM_WAITING_CLOSE.get(lang);
        let starts = |n: &Note, name: &str| {
            let l = corner_in(lang, n).1[0].clone();
            assert!(l.starts_with(&format!("{open}{name}{close}")), "{l}");
        };
        let mut n = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
        n.room = sanitize_room("abcdefghijklmnop", known);
        starts(&n, "abcdefghijklmnop");
        n.room = sanitize_room("abcdefghijklmnopq", known);
        starts(&n, "abcdefghijklmno…");
        n.room = sanitize_room(&"部".repeat(ROOM_UNITS), known);
        let kept = match lang {
            Lang::Ja => 9,
            Lang::En => 8,
        };
        starts(&n, &format!("{}…", "部".repeat(kept)));
        let mut m = Menu::new(ini()).with_lang(lang);
        m.open(0);
        let mut rows = MenuRows::new();
        m.render(Conn::Waiting, &n, 1_000_000, &mut rows);
        let all: Vec<&str> = rows.lines[..rows.len].iter().map(LineBuf::as_str).collect();
        let full = format!("{open}{}{close} 9:12", "部".repeat(ROOM_UNITS));
        assert!(all.contains(&full.as_str()), "{all:?}");
    }

    #[test]
    fn the_joiner_status_maps_to_the_menu_state_and_failure_lines() {
        use crate::code::CodeError;
        use crate::room::{Failure, Role, Why};
        use crate::spectate_room::{JOINER_RETRY_MS, Joiner, JoinerAction};
        let t0 = 1_000_000u64;
        let st = |j: &Joiner, now| spectate_state_of(&j.status(now));
        let mut j = Joiner::new(t0);
        assert_eq!(st(&j, t0), CodeState::SpectateJoining, "始まり");
        assert_eq!(j.poll(t0), Some(JoinerAction::Connect));
        assert_eq!(st(&j, t0), CodeState::SpectateJoining, "つなぐ途中");
        assert_eq!(j.on_joined(t0, Role::Offer), Some(JoinerAction::Close));
        assert_eq!(st(&j, t0), CodeState::SpectateWaiting);
        let t1 = t0 + JOINER_RETRY_MS;
        assert_eq!(j.poll(t1), Some(JoinerAction::Connect));
        assert_eq!(st(&j, t1), CodeState::SpectateWaiting);
        j.on_failed(t1, Failure::RoomFull);
        assert_eq!(
            st(&j, t1),
            CodeState::SpectateWaiting,
            "配る側が来る前の観戦用のルームの断り（409 room_full）も待機中"
        );
        let t1 = t1 + JOINER_RETRY_MS;
        assert_eq!(j.poll(t1), Some(JoinerAction::Connect));
        assert_eq!(j.on_joined(t1, Role::Answer), None);
        assert_eq!(st(&j, t1), CodeState::SpectateJoining);
        assert_eq!(
            j.on_peer_code("x".into()),
            Some(JoinerAction::SpectateCode("x".into()))
        );
        j.on_answer_sent();
        assert_eq!(st(&j, t1), CodeState::SpectateLinking);
        j.on_done();
        assert_eq!(st(&j, t1), CodeState::SpectateLinking);
        let mut k = Joiner::new(t0);
        k.poll(t0);
        k.on_failed(t0, Failure::Unresponsive(Why::NoAnswer));
        assert_eq!(st(&k, t0), CodeState::SpectateIdle);
        let mut s = Joiner::new(t0);
        s.poll(t0);
        s.stop();
        assert_eq!(st(&s, t0), CodeState::SpectateIdle);
        for (f, want) in [
            (
                JoinerFailure::Unresponsive(Why::NoAnswer),
                (Event::SpectateUnresponsive, 0, 0),
            ),
            (
                JoinerFailure::Unresponsive(Why::NoRoom),
                (Event::SpectateUnresponsive, 0, 0),
            ),
            (JoinerFailure::BadRoomName, (Event::SpectateRefused, 0, 0)),
            (
                JoinerFailure::CodeUnreadable(CodeError::BadVersion(8)),
                (Event::SpectateOtherVersion, 8, 0),
            ),
            (
                JoinerFailure::CodeUnreadable(CodeError::OtherBuild { theirs: 403_920 }),
                (Event::SpectateOtherBuild, 0, 403_920),
            ),
            (
                JoinerFailure::CodeUnreadable(CodeError::BadTag),
                (Event::SpectateBadCode, 0, 0),
            ),
            (
                JoinerFailure::CodeUnreadable(CodeError::Expired { expires: 1, now: 2 }),
                (Event::SpectateBadCode, 0, 0),
            ),
            (JoinerFailure::ReplyNotSent, (Event::SpectateNoLink, 0, 0)),
            (JoinerFailure::GaveUp, (Event::SpectateGaveUp, 0, 0)),
            (JoinerFailure::Refused, (Event::WatchRefused, 0, 0)),
        ] {
            assert_eq!(spectate_failure_event(f), want, "{f:?}");
        }
        let mut g = Joiner::new(t0);
        g.poll(t0);
        let give_up = g.status(t0).give_up_at;
        assert_eq!(give_up - t0, 30 * 60 * 1000);
        assert_eq!(g.poll(give_up), Some(JoinerAction::Close));
        let JoinerPhase::Failed(f) = g.status(give_up).phase else {
            unreachable!("30 分で諦めていない: {:?}", g.status(give_up));
        };
        assert_eq!(st(&g, give_up), CodeState::SpectateIdle);
        let (ev, ver, _) = spectate_failure_event(f);
        let mut note = spectate_note(CodeState::SpectateIdle, ev);
        note.peer_ver = ver;
        let (n, l, s) = corner(&note);
        assert_eq!(
            (n, l[0].as_str(), s),
            (
                2,
                "30分経ちましたが相手がルームに来ませんでした。",
                [RowStyle::Warn; 2]
            )
        );
    }

    #[test]
    fn spectate_states_round_trip_through_the_note_box() {
        for (i, st) in ALL_STATES.into_iter().enumerate() {
            assert_eq!(st.code() as usize, i, "番号が並びと違う: {st:?}");
            assert_eq!(CodeState::from_code(st.code()), st);
        }
        assert_eq!(CodeState::from_code(13), CodeState::Idle, "知らない番号");
        for st in ALL_STATES {
            let spectate = (7..=10).contains(&st.code());
            assert_eq!(st.is_spectate(), spectate, "{st:?}");
            assert_eq!(
                st.is_spectate_busy(),
                (7..=9).contains(&st.code()),
                "{st:?}"
            );
            if spectate {
                assert!(st.is_room(), "{st:?}");
            }
        }
        assert!(!CodeState::Offered.is_room() && !CodeState::Idle.is_room());
        for st in ALL_STATES.into_iter().filter(|s| s.is_spectate()) {
            let mut m = Menu::new(ini());
            m.open(0);
            let mut n = made_note();
            n.state = st;
            n.event = Event::None;
            let t = texts_of(&m, &n);
            assert!(
                !t.iter().any(|l| l.contains("有効期限") || l.contains("…")),
                "{st:?}: {t:?}"
            );
        }
        for (ev, ver) in [(Event::SpectateOtherVersion, 7u8), (Event::SpectatePeer, 0)] {
            let n = Note {
                seq: 4,
                event: ev,
                state: CodeState::SpectateLinking,
                peer_ver: ver,
                since: 0xCAFE_F00D,
                room: sanitize_room("部屋XYZ", |_| true),
                name: sanitize_name(b"peerpeer", |_| true),
                ..made_note()
            };
            assert_eq!(Note::from_words(&n.to_words()), n);
        }
    }

    fn text_of(s: &str) -> TextIn {
        let mut t = TextIn::NONE;
        for (d, u) in t.units.iter_mut().zip(s.encode_utf16()) {
            *d = u;
            t.len += 1;
        }
        t
    }

    const ENTER: &str = "\r";

    impl Driver {
        fn tick_text(&mut self, word: u16, typed: &str) -> TickOut {
            let out = self.m.tick(&TickIn {
                text: text_of(typed),
                ..input(word, self.note, self.conn)
            });
            self.cmds.extend(out.cmd);
            out
        }

        fn idle(&mut self, n: u32) {
            for _ in 0..n {
                self.tick_text(0, "");
            }
        }

        /// ルーム名が空のメニューで対戦の「ルームマッチ」を決定して入力を開く。
        /// ルーム名が設定済みだと指示を出すので、空の名前から始める。
        /// 初めの値つきで開けるのは設定の「ルーム名」だけ。
        fn open_room_input() -> Driver {
            let mut d = Driver::new();
            d.m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
            d.m.open(0);
            d.cursor_to(Item::Room);
            d.tap(Z);
            assert!(d.m.wants_text(), "入力が開かない");
            assert_eq!(d.m.edit_for, EditFor::Wait);
            d
        }

        /// 項目へカーソルを動かす。「設定」の画面の項目なら先に「設定」を開く。
        fn cursor_to(&mut self, item: Item) {
            let in_settings = matches!(
                item,
                Item::Name | Item::Seat | Item::Format | Item::Delay | Item::Lang
            );
            if in_settings && !matches!(self.m.state, State::Settings | State::RoomName) {
                self.cursor_to(Item::Settings);
                self.tap(Z);
                assert_eq!(self.m.state, State::Settings, "設定の画面が開かない");
            }
            for _ in 0..ITEMS_MAX {
                let (v, n) = self.m.items(self.conn, self.note.state);
                if v[..n].get(self.m.settled_cursor(&(v, n))) == Some(&item) {
                    return;
                }
                self.tap(DOWN);
            }
            panic!("{item:?} へ動けない");
        }

        fn open_room_set_input(initial: &str) -> Driver {
            let mut d = Driver::new();
            d.m = Menu::new(ini()).with_room(RoomItem::On(
                RoomBuf::from_name(initial).unwrap_or_default(),
            ));
            d.m.open(0);
            d.cursor_to(Item::RoomName);
            d.tap(Z);
            assert!(d.m.wants_text(), "ルーム名の入力が開かない");
            assert_eq!(d.m.edit_for, EditFor::RoomSet);
            d
        }

        fn input_line(&self) -> String {
            self.text()[2].clone()
        }
    }

    #[test]
    fn room_input_starts_from_the_initial_value_and_decides_with_enter() {
        let mut d = Driver::open_room_input();
        let t = d.text();
        assert_eq!(t[0], T_ROOM.ja, "{t:?}");
        assert_eq!(d.input_line(), "ルーム名: |", "{t:?}");
        assert_eq!(t.last().unwrap(), T_ROOM_INPUT_KEYS.ja);
        d.tick_text(0, "2");
        d.tick_text(0, "ＡＢ-.あ/;`");
        assert_eq!(d.input_line(), "ルーム名: 2AB-.|");
        d.tick_text(0, "\u{8}\u{8}\u{8}\u{8}");
        assert_eq!(d.input_line(), "ルーム名: 2|");
        let out = d.tick_text(0, &format!("x{ENTER}"));
        let want = RoomBuf::from_name("2x").unwrap();
        assert_eq!(out.cmd, Some(Cmd::Room(want)));
        assert!(out.hold_game, "決めた tick にゲームへ入力を返した");
        assert!(!d.m.wants_text(), "決めても入力が閉じない");
        assert!(d.m.is_active());
        d.idle(3);
        d.cursor_to(Item::RoomName);
        d.tap(Z);
        assert!(d.m.wants_text());
        assert_eq!(d.text()[0], T_ROOM_NAME.ja);
        assert_eq!(d.input_line(), "ルーム名: 2x|");
        let mut d = Driver::open_room_set_input("last-room");
        let t = d.text();
        assert_eq!(t[0], T_ROOM_NAME.ja, "{t:?}");
        assert_eq!(d.input_line(), "ルーム名: last-room|", "{t:?}");
        assert_eq!(t.last().unwrap(), T_ROOM_INPUT_KEYS.ja);
        d.tick_text(0, "ＡＢ-.あ/");
        assert_eq!(d.input_line(), "ルーム名: last-roomAB-.|");
    }

    #[test]
    fn room_input_ignores_z_and_x_as_keys_and_esc_leaves_it() {
        let mut d = Driver::open_room_input();
        for w in [Z, X, UP, DOWN, LEFT, RIGHT, Z | X] {
            d.tick_text(w, "");
            d.tick_text(0, "");
        }
        d.tick_text(Z, "zZ");
        d.tick_text(X, "xX");
        assert!(d.m.wants_text(), "Z・X・方向で入力が閉じた");
        assert_eq!(d.input_line(), "ルーム名: zZxX|");
        assert_eq!(d.cmds, vec![], "指示が出た");
        let out = d.tick_text(ESC, "");
        assert!(out.hold_game && out.cmd.is_none());
        assert!(!d.m.wants_text() && d.m.is_active());
        d.tick_text(ESC, "");
        d.tick_text(ESC, "");
        assert!(d.m.is_active(), "Esc の押しっぱなしでメニューごと閉じた");
        d.idle(2);
        d.tap(Z);
        assert!(d.m.wants_text());
        assert_eq!(d.input_line(), "ルーム名: |", "やめた入力の文字が残った");
        d.tap(ESC);
        assert!(!d.m.wants_text() && d.m.is_active());
        d.idle(2);
        d.tap(ESC);
        assert!(!d.m.is_active(), "一覧の Esc がメニューを閉じない");
    }

    #[test]
    fn room_input_refuses_empty_enter_and_skips_the_opening_enter() {
        const ENTER_WORD: u16 = 0x1000;
        let has_empty_line =
            |d: &Driver| d.text().iter().any(|l| l.contains(T_ROOM_INPUT_EMPTY.ja));
        let mut d = Driver::new();
        d.m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
        d.m.open(0);
        d.cursor_to(Item::Room);
        d.tick_text(ENTER_WORD, "");
        assert!(d.m.wants_text(), "入力が開かない");
        for _ in 0..30 {
            let out = d.tick_text(ENTER_WORD, "\r\r\r");
            assert_eq!(out.cmd, None, "押している間に決まった");
        }
        assert!(d.m.wants_text());
        assert!(!has_empty_line(&d), "押している間の Enter に断りを出した");
        assert_eq!(d.input_line(), "ルーム名: |");
        let out = d.tick_text(0, ENTER);
        assert_eq!(out.cmd, None, "離した tick の文字で決まった");
        assert!(!has_empty_line(&d), "離した tick の Enter に断りを出した");
        d.tick_text(0, "kept");
        let out = d.tick_text(0, ENTER);
        assert_eq!(
            out.cmd,
            Some(Cmd::Room(RoomBuf::from_name("kept").unwrap()))
        );
        d.idle(3);
        d.cursor_to(Item::RoomName);
        d.tap(Z);
        assert_eq!(d.input_line(), "ルーム名: kept|");
        d.tick_text(0, "\u{8}\u{8}\u{8}\u{8}\u{8}");
        assert_eq!(d.input_line(), "ルーム名: |");
        let out = d.tick_text(0, ENTER);
        assert_eq!(out.cmd, None, "空の名で決まった");
        assert!(d.m.wants_text(), "断った後は入力に留まる");
        let t = d.text();
        assert!(t.iter().any(|l| l == T_ROOM_INPUT_EMPTY.ja), "{t:?}");
        d.tick_text(0, "a");
        let t = d.text();
        assert!(!t.iter().any(|l| l == T_ROOM_INPUT_EMPTY.ja), "{t:?}");
        assert_eq!(d.input_line(), "ルーム名: a|");
        d.tick_text(ESC, "");
        d.idle(3);
        d.tick_text(ENTER_WORD, "");
        assert!(d.m.wants_text(), "開き直せない");
        let out = d.tick_text(ENTER_WORD, ENTER);
        assert_eq!(out.cmd, None, "前の入力の「離した」を持ち越した");
        assert!(d.m.wants_text());
    }

    #[test]
    fn room_input_says_why_a_character_was_dropped_and_clears_it_on_the_next_input() {
        let has = |d: &Driver, s: &str| d.text().iter().any(|l| l == s);
        let mut d = Driver::open_room_input();
        assert!(!has(&d, T_ROOM_INPUT_DROPPED.ja), "打つ前から出ている");
        for dropped in ["ｱ", "あ", "/", ";", "`"] {
            d.tick_text(0, dropped);
            assert!(has(&d, T_ROOM_INPUT_DROPPED.ja), "{dropped:?}");
            assert_eq!(d.input_line(), "ルーム名: |", "捨てた文字が名前に入った");
            d.tick_text(0, "a");
            assert!(!has(&d, T_ROOM_INPUT_DROPPED.ja), "使える文字で消えない");
            d.tick_text(0, "\u{8}");
        }
        d.tick_text(0, "ｱ");
        d.tick_text(0, "\u{8}");
        assert!(!has(&d, T_ROOM_INPUT_DROPPED.ja), "Backspace で消えない");
        d.tick_text(0, "ｱ");
        d.tick_text(0, ENTER);
        assert!(!has(&d, T_ROOM_INPUT_DROPPED.ja), "Enter で消えない");
        assert!(has(&d, T_ROOM_INPUT_EMPTY.ja));
        d.tick_text(0, "\u{1B}\t");
        assert!(!has(&d, T_ROOM_INPUT_DROPPED.ja));
        d.tick_text(0, "ｱa");
        assert!(!has(&d, T_ROOM_INPUT_DROPPED.ja));
        d.tick_text(0, "bｱ");
        assert!(has(&d, T_ROOM_INPUT_DROPPED.ja));
        assert_eq!(d.input_line(), "ルーム名: ab|");
        d.tick_text(ESC, "");
        d.idle(3);
        d.tap(Z);
        assert!(!has(&d, T_ROOM_INPUT_DROPPED.ja), "開き直しても残った");
        d.m.set_text_available(false);
        assert!(has(&d, T_ROOM_INPUT_NO_KEYS.ja));
        assert!(has(&d, T_ROOM_INPUT_NO_KEYS_NEXT.ja));
        assert!(
            T_ROOM_INPUT_NO_KEYS_NEXT.ja.contains("Esc")
                && T_ROOM_INPUT_NO_KEYS_NEXT.ja.contains("接続コード")
        );
    }

    #[test]
    fn a_late_enter_word_does_not_reopen_the_input() {
        let mut d = Driver::open_room_input();
        d.tick_text(0, "abc");
        let out = d.tick_text(0, ENTER);
        assert!(out.cmd.is_some());
        let want = RoomBuf::from_name("abc").unwrap();
        assert_eq!(d.cmds, vec![Cmd::Room(want)]);
        d.tick_text(0x1000, "");
        d.tick_text(0x1000, "");
        assert!(
            !d.m.wants_text(),
            "遅れて届いた Enter の語で入力が開き直った"
        );
        assert_eq!(
            d.cmds,
            vec![Cmd::Room(want)],
            "遅れて届いた Enter の語で「ルームマッチ」を決め直した"
        );
        d.tick_text(0, "");
        d.tick_text(Z, "");
        assert_eq!(
            d.cmds,
            vec![Cmd::Room(want), Cmd::Room(want)],
            "語が離れた後の決定が効かない"
        );
    }

    #[test]
    fn room_input_closes_with_the_menu_and_holds_the_game() {
        let mut d = Driver::open_room_input();
        assert!(d.tick_text(0, "x").hold_game);
        let mut m = d.m;
        m.reset();
        assert!(!m.wants_text() && !m.is_active());
        let mut d = Driver::open_room_input();
        d.conn = Conn::Found {
            seat: Seat::P1,
            shape: None,
            ready: false,
            left_secs: 100,
        };
        let out = d.tick_text(0, "");
        assert!(out.hold_game);
        assert!(!d.m.wants_text(), "つながっても入力が残った");
        let mut d = Driver::new();
        d.m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
        d.m.open(0);
        let out = d.tick_text(0, "abc\r");
        assert_eq!((out.cmd, d.m.wants_text()), (None, false));
    }

    #[test]
    fn room_input_rows_use_only_known_glyphs_and_fit() {
        for lang in Lang::ALL {
            room_input_rows_use_only_known_glyphs_and_fit_in(lang);
        }
    }

    fn room_input_rows_use_only_known_glyphs_and_fit_in(lang: Lang) {
        let spec = game_font_spec("");
        let limit = 640
            - 2 * crate::ui_layout::SCREEN_MARGIN
            - 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
        let mut widest = 0;
        let mut tallest = 0;
        for why in RoomNameWhy::ALL {
            for unavailable in [false, true] {
                let mut d = Driver::open_room_set_input(&"W".repeat(32));
                d.m.lang = lang;
                d.m.set_text_available(!unavailable);
                d.m.edit_err = Some(why);
                d.m.edit_dropped = true;
                let t = d.text();
                assert_eq!(t.last().unwrap(), T_ROOM_INPUT_KEYS.get(lang));
                let mut r = MenuRows::new();
                d.m.render(d.conn, &d.note, 1_000_000, &mut r);
                tallest = tallest.max(r.len);
                assert!(r.len <= MENU_ROWS);
                for l in &r.lines[..r.len] {
                    for c in l.as_str().chars() {
                        assert!(spec.slot_of(c).is_some(), "文字 {c:?} が文字の表に無い");
                    }
                    widest = widest.max(crate::ui_layout::text_width(&spec, l.as_str()));
                }
            }
        }
        assert!(
            widest <= limit,
            "{lang:?}: いちばん広い行 {widest} 画素 > {limit}"
        );
        // 断りの行が4つ出る組み合わせの高さを測れている（出ていなければ上の幅・高さの検査が空振りになる）。
        assert_eq!(tallest, 9, "見出し・空き・入力・断り 4・空き・キー");
        let mut d = Driver::new();
        d.m.lang = lang;
        for l in &d.text() {
            for key in ["Enter", "Esc", "Backspace"] {
                assert!(!l.contains(key), "一覧の行にキー名 {key}: {l}");
            }
        }
        assert!(!T_KEYS.get(lang).contains("Enter") && !T_KEYS_CONFIRM.get(lang).contains("Enter"));
    }

    fn room_note(state: CodeState, event: Event) -> Note {
        Note {
            seq: 1,
            event,
            state,
            room: sanitize_room("abc", |_| true),
            since: 1_000_000 - 552,
            ..Note::default()
        }
    }

    fn corner(note: &Note) -> (usize, [String; 2], [RowStyle; 2]) {
        corner_in(Lang::Ja, note)
    }

    fn corner_in(lang: Lang, note: &Note) -> (usize, [String; 2], [RowStyle; 2]) {
        let mut out = [LineBuf::new(); 2];
        let mut st = [RowStyle::Normal; 2];
        let n = corner_lines(
            Conn::Waiting,
            note,
            1_000_000,
            None,
            lang,
            &mut out,
            &mut st,
        );
        (
            n,
            [out[0].as_str().to_string(), out[1].as_str().to_string()],
            st,
        )
    }

    #[test]
    fn room_corner_lines_show_the_room_the_time_waited_and_the_failure() {
        let waiting = room_note(CodeState::RoomWaiting, Event::RoomWaiting);
        let (n, l, st) = corner(&waiting);
        assert_eq!(n, 1);
        assert_eq!(l[0], "ルーム abc で待機中 9:12");
        assert!(!l[0].contains("残り"), "待った時間のはずが残りを出した");
        assert_eq!(l[1], "", "2 行目が出た");
        assert_eq!(st[0], RowStyle::Normal);
        assert!(corner_is_band(Conn::Waiting, &waiting, None));
        for (state, event) in [
            (CodeState::RoomJoining, Event::RoomJoining),
            (CodeState::RoomLinking, Event::RoomPeer),
            (CodeState::Idle, Event::RoomExpired),
            (CodeState::Idle, Event::None),
        ] {
            assert!(
                !corner_is_band(Conn::Waiting, &room_note(state, event), None),
                "{state:?}"
            );
        }
        for st in [CodeState::Offered, CodeState::Replied, CodeState::Linking] {
            assert!(corner_is_band(
                Conn::Waiting,
                &room_note(st, Event::Made),
                None
            ));
        }
        assert!(!corner_is_band(Conn::Ended, &waiting, None));
        for (ago, want) in [(0u32, "0:00"), (601, "10:01"), (3 * 86_400 + 61, "4321:01")] {
            let mut n = room_note(CodeState::RoomWaiting, Event::RoomWaiting);
            n.since = 1_000_000u32.wrapping_sub(ago);
            assert_eq!(
                corner(&n).1[0],
                format!("ルーム abc で待機中 {want}"),
                "{ago} 秒前から"
            );
        }
        let mut late = room_note(CodeState::RoomWaiting, Event::RoomWaiting);
        late.since = 1_000_000 + 5;
        assert_eq!(corner(&late).1[0], "ルーム abc で待機中 0:00");
        let (n, l, _) = corner(&room_note(CodeState::RoomJoining, Event::RoomJoining));
        assert_eq!(
            (n, l[0].as_str(), l[1].as_str()),
            (2, T_ROOM_JOINING.ja, T_NEXT_LINKING.ja)
        );
        let (n, l, _) = corner(&room_note(CodeState::RoomLinking, Event::RoomPeer));
        assert_eq!(
            (n, l[0].as_str(), l[1].as_str()),
            (2, T_ROOM_LINKING.ja, T_NEXT_LINKING.ja)
        );
        for st in [
            CodeState::RoomJoining,
            CodeState::RoomWaiting,
            CodeState::RoomLinking,
        ] {
            let (_, l, _) = corner(&room_note(st, Event::None));
            assert!(!l[0].contains("接続コードで"), "{st:?}: {}", l[0]);
        }
        let (n, l, st) = corner(&room_note(CodeState::Idle, Event::RoomExpired));
        assert_eq!(
            (n, l[0].as_str(), l[1].as_str()),
            (
                2,
                "ルームの期限が切れました。",
                "「ルームマッチ」を選び直してください。"
            )
        );
        assert_eq!(st, [RowStyle::Warn, RowStyle::Warn]);
        assert_eq!(corner(&room_note(CodeState::Idle, Event::Broken)).0, 0);
    }

    #[test]
    fn every_waiting_band_line_fits_the_match_line_width() {
        for lang in Lang::ALL {
            every_waiting_band_line_fits_the_match_line_width_in(lang);
        }
    }

    fn every_waiting_band_line_fits_the_match_line_width_in(lang: Lang) {
        use crate::ui_layout::{HUD_TEXT_MAX_W, text_width_plain};
        let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        let known = |c: char| spec.slot_of(c).is_some();
        let widest_room = "W".repeat(ROOM_UNITS);
        let wide_room = "部".repeat(ROOM_UNITS);
        let mut widest = (0u32, String::new());
        for room in [widest_room.as_str(), wide_room.as_str(), "a"] {
            for ago in [0u32, 59, 3_599, 86_399, 7 * 86_400 + 1, i32::MAX as u32] {
                let mut n = room_note(CodeState::RoomWaiting, Event::RoomWaiting);
                n.room = sanitize_room(room, known);
                n.since = 1_000_000u32.wrapping_sub(ago);
                let l = corner_in(lang, &n).1[0].clone();
                assert!(l.chars().all(known), "{l}");
                let w = text_width_plain(&spec, &l);
                assert!(w <= HUD_TEXT_MAX_W, "「{l}」 {w} 画素 > {HUD_TEXT_MAX_W}");
                if w > widest.0 {
                    widest = (w, l);
                }
            }
        }
        for ago in [0u32, 1_799, 86_399, 86_400] {
            let mut n = made_note();
            n.since = 1_000_000u32.wrapping_sub(ago);
            for st in [CodeState::Offered, CodeState::Replied, CodeState::Linking] {
                n.state = st;
                let l = corner_in(lang, &n).1[0].clone();
                let w = text_width_plain(&spec, &l);
                assert!(w <= HUD_TEXT_MAX_W, "「{l}」 {w} 画素");
                if w > widest.0 {
                    widest = (w, l);
                }
            }
        }
        std::eprintln!(
            "いちばん広い待機中の行({lang:?}): 「{}」 {} 画素 / 上限 {HUD_TEXT_MAX_W}",
            widest.1,
            widest.0
        );
        assert!(widest.0 + 3 * 7 > HUD_TEXT_MAX_W, "{widest:?}");
        let open = T_ROOM_OPEN.get(lang);
        let close = T_ROOM_WAITING_CLOSE.get(lang);
        let mut n = room_note(CodeState::RoomWaiting, Event::RoomWaiting);
        n.room = sanitize_room(&widest_room, known);
        assert!(corner_in(lang, &n).1[0].starts_with(&format!("{open}{widest_room}{close}")));
        n.room = sanitize_room(&wide_room, known);
        let l = corner_in(lang, &n).1[0].clone();
        let keep = ((room_band_cells(lang) - 1) / 2) as usize;
        assert!(
            l.starts_with(&format!("{open}{}…", "部".repeat(keep))),
            "{l}"
        );
        let mut m = Menu::new(ini()).with_lang(lang);
        m.open(0);
        let mut rows = MenuRows::new();
        m.render(Conn::Waiting, &n, 1_000_000, &mut rows);
        let all: Vec<&str> = rows.lines[..rows.len].iter().map(LineBuf::as_str).collect();
        let full = format!("{open}{}{close} 9:12", "部".repeat(ROOM_UNITS));
        assert!(all.contains(&full.as_str()), "{all:?}");
    }

    #[test]
    fn each_room_failure_has_its_own_line_and_one_next_step() {
        let lines = |ev: Event, f: &dyn Fn(&mut Note)| {
            let mut n = room_note(CodeState::Idle, ev);
            f(&mut n);
            let mut out = [LineBuf::new(); STATUS_ROWS];
            let mut w = [false; STATUS_ROWS];
            let k = event_lines(&n, Lang::Ja, &mut out, &mut w);
            assert!(w[..k].iter().all(|x| *x), "{ev:?} の色");
            out[..k]
                .iter()
                .map(|l| l.as_str().to_string())
                .collect::<Vec<_>>()
        };
        let none = |_: &mut Note| {};
        assert_eq!(
            lines(Event::RoomUnresponsive, &none),
            [
                "サーバーが応答しません。",
                "「対戦コード作成」か「対戦コード入力」で接続してください。"
            ]
        );
        assert_eq!(
            lines(Event::RoomBusy, &|n| n.retry_secs = 60),
            [
                "サーバーが混み合っています。",
                "60秒ほど待ってから、「ルームマッチ」を選び直してください。"
            ]
        );
        assert_eq!(
            lines(Event::RoomBusy, &|n| n.retry_secs = 7)[1],
            "7秒ほど待ってから、「ルームマッチ」を選び直してください。"
        );
        assert_eq!(
            lines(Event::RoomInUse, &none),
            [
                "このルーム名は使用されています。",
                "別のルーム名で「ルームマッチ」を選び直してください。"
            ]
        );
        assert_eq!(
            lines(Event::RoomRefused, &none),
            [
                "サーバーがこのルーム名を受け付けませんでした。",
                "別のルーム名で「ルームマッチ」を選び直してください。"
            ]
        );
        assert_eq!(
            lines(Event::LobbyFull, &none),
            [
                "このルーム名ではこれ以上作成できません。",
                "別のルーム名で「ルームマッチ」を選び直してください。"
            ]
        );
        // 一覧へ戻すときの知らせ。一覧の画面が警告の行を出すので断りの扱いにはしない。
        let n = Note {
            event: Event::LobbyGone,
            ..Note::default()
        };
        let mut out = [LineBuf::new(); STATUS_ROWS];
        let mut w = [false; STATUS_ROWS];
        let k = event_lines(&n, Lang::Ja, &mut out, &mut w);
        assert_eq!(
            (k, out[0].as_str()),
            (1, "選んだ相手はもう待機していません。")
        );
        for ev in [Event::LobbyFull, Event::LobbyGone] {
            assert_eq!(Event::from_code(ev.code()), ev);
        }
        assert!(Event::LobbyFull.is_room_trouble(), "左上に残らない");
        assert!(
            !Event::LobbyGone.is_room_trouble() && !Event::LobbyGone.is_trouble(),
            "一覧へ戻した後も左上に残る"
        );
        assert_eq!(
            lines(Event::RoomPeerLeft, &none),
            [
                "ルームの相手が途中で抜けました。",
                "「ルームマッチ」を選び直してください。"
            ]
        );
        assert_eq!(
            lines(Event::RoomBadCode, &none)[0],
            "ルームの相手から届いたコードを読めませんでした。"
        );
        for (why, want) in [
            (RoomNameWhy::Empty, "ルーム名が空です。"),
            (RoomNameWhy::Long, "ルーム名が長すぎます（32文字まで）。"),
            (
                RoomNameWhy::BadChar,
                "ルーム名に使えない文字（改行や / など）があります。",
            ),
            (RoomNameWhy::Dot, "ルーム名を「.」や「..」にはできません。"),
            (
                RoomNameWhy::NotAscii,
                "ルーム名に「`」「;」「/」は使えません。",
            ),
            (
                RoomNameWhy::Reserved,
                "「w.」「q.」「r.」で始まるルーム名は使えません。",
            ),
        ] {
            let got = lines(Event::RoomNameBad, &|n| n.room_why = why);
            assert_eq!(
                got,
                [
                    want,
                    "ルーム名を直して、「ルームマッチ」を選び直してください。"
                ],
                "{why:?}"
            );
            assert!(!got.concat().contains("abc"), "ルーム名を出した");
            let mut l = LineBuf::new();
            room_name_why_line(&mut l, Lang::Ja, why);
            assert_eq!(l.as_str(), want);
        }
        for gone in ["クリップボード", "HiganRTool.ini", "起動し直"] {
            for ev in [Event::RoomInUse, Event::RoomRefused, Event::RoomNameBad] {
                assert!(!lines(ev, &none).concat().contains(gone), "{ev:?} {gone}");
            }
        }
        assert_eq!(crate::room::ROOM_NAME_MAX, 32, "上の文の 32 の出どころ");
        use crate::room::RoomNameError as E;
        for (e, want) in [
            (E::Empty, RoomNameWhy::Empty),
            (E::Blank, RoomNameWhy::Empty),
            (E::TooManyBytes { bytes: 129 }, RoomNameWhy::Long),
            (E::TooLong { len: 33 }, RoomNameWhy::Long),
            (E::BadChar { pos: 0 }, RoomNameWhy::BadChar),
            (E::DotName, RoomNameWhy::Dot),
            (E::NotAscii { pos: 0 }, RoomNameWhy::NotAscii),
            (E::ReservedPrefix, RoomNameWhy::Reserved),
        ] {
            assert_eq!(RoomNameWhy::of(e), want, "{e:?}");
        }
    }

    #[test]
    fn room_fields_round_trip_and_long_names_are_cut() {
        for why in [
            RoomNameWhy::Dot,
            RoomNameWhy::NotAscii,
            RoomNameWhy::Reserved,
        ] {
            let n = Note {
                seq: 9,
                event: Event::RoomBusy,
                state: CodeState::RoomWaiting,
                since: 0xDEAD_BEEF,
                retry_secs: 0xABCD,
                room_why: why,
                room: sanitize_room("部屋XYZ", |_| true),
                name: sanitize_name(b"peer", |_| true),
                ..made_note()
            };
            assert_eq!(Note::from_words(&n.to_words()), n);
        }
        for st in [
            CodeState::RoomJoining,
            CodeState::RoomWaiting,
            CodeState::RoomLinking,
        ] {
            assert_eq!(CodeState::from_code(st.code()), st);
            assert!(st.is_room());
        }
        assert!(!CodeState::Offered.is_room());
        let show = |raw: &str| {
            let mut l = LineBuf::new();
            push_units(&mut l, &sanitize_room(raw, |c| c.is_ascii() || c == '部'));
            l.as_str().to_string()
        };
        assert_eq!(show("abc"), "abc");
        assert_eq!(show("部屋a"), "部?a");
        assert_eq!(
            show(&"x".repeat(16)),
            "x".repeat(16),
            "ちょうど 16 文字は切らない"
        );
        assert_eq!(show(&"x".repeat(17)), format!("{}…", "x".repeat(15)));
        assert_eq!(show("a\u{7}b"), "a?b");
    }

    fn restarts(count: u32, why: FailReason) -> Restarts {
        Restarts {
            count,
            last: Some((why, crate::handshake::Restart::Fresh)),
        }
    }

    fn stall_of(why: StallWhy, fail: FailKind) -> Stall {
        Stall { why, fail }
    }

    const ALL_FAILS: [FailKind; 4] = [
        FailKind::Unknown,
        FailKind::PeerSymmetricNoUpnp,
        FailKind::OwnSymmetric,
        FailKind::BothSymmetric,
    ];

    /// 接続できなかったときの文（日本語）。複数行の区切りと文字は決まった文面のまま（READMEの項の番号を末尾の行に持つ）。
    fn want_fail_ja(fail: FailKind) -> Vec<&'static str> {
        match fail {
            FailKind::Unknown => vec![
                "接続失敗：",
                "不明な原因で相手からのUDPパケットが届きません。",
                "iniをdetail=1にして再度試し、zipにしたlogsフォルダを添えて開発者に伝えてください。",
                "（README「接続できないとき」1）",
            ],
            FailKind::PeerSymmetricNoUpnp => vec![
                "接続失敗：",
                "相手がシンメトリックNATであり、こちらはUPnPが使用不可です。",
                "ルーターのUPnPをオンにするか、ポート開放してください。",
                "（README「接続できないとき」2）",
            ],
            FailKind::OwnSymmetric => vec![
                "接続失敗：",
                "こちらがシンメトリックNATです。",
                "相手側のポート開放が必要です。",
                "相手もシンメトリックNATなら通信できません。",
                "（README「接続できないとき」3）",
            ],
            FailKind::BothSymmetric => vec![
                "接続不可：",
                "こちらも相手もシンメトリックNATのため、直接接続できません。",
                "（README「接続できないとき」4）",
            ],
        }
    }

    fn want_fail_en(fail: FailKind) -> Vec<&'static str> {
        match fail {
            FailKind::Unknown => vec![
                "Connection failed:",
                "UDP packets from the opponent do not arrive (unknown cause).",
                "Set detail=1 in the ini, retry and post zipped logs to GitHub Issues.",
                "(README \"When you cannot connect\" 1)",
            ],
            FailKind::PeerSymmetricNoUpnp => vec![
                "Connection failed:",
                "The opponent is on a symmetric NAT and UPnP is unavailable here.",
                "Turn on UPnP on your router, or open a port.",
                "(README \"When you cannot connect\" 2)",
            ],
            FailKind::OwnSymmetric => vec![
                "Connection failed:",
                "Your network is a symmetric NAT.",
                "The opponent needs to open a port.",
                "If the opponent is also on a symmetric NAT, you cannot connect.",
                "(README \"When you cannot connect\" 3)",
            ],
            FailKind::BothSymmetric => vec![
                "Cannot connect:",
                "Both sides are symmetric NATs, so a direct connection is impossible.",
                "(README \"When you cannot connect\" 4)",
            ],
        }
    }

    /// `stall_block`を呼んで、出た行を取り出す。
    fn block(
        note: &Note,
        stall: Option<Stall>,
        lang: Lang,
    ) -> (usize, [LineBuf; STALL_ROWS], [RowStyle; STALL_ROWS]) {
        let mut out = [LineBuf::new(); STALL_ROWS];
        let mut sty = [RowStyle::Normal; STALL_ROWS];
        let n = stall_block(
            Conn::Waiting,
            note,
            1_000_000,
            stall,
            lang,
            &mut out,
            &mut sty,
        );
        (n, out, sty)
    }

    #[test]
    fn a_stall_needs_one_restart_and_maps_each_reason() {
        use crate::handshake::Restart;
        assert_eq!(
            Stall::from_restarts(Restarts::default(), FailKind::Unknown),
            None,
            "作り直し 0 回"
        );
        assert_eq!(
            Stall::from_restarts(
                Restarts {
                    count: 0,
                    last: Some((FailReason::NoHandshake, Restart::Fresh)),
                },
                FailKind::Unknown
            ),
            None,
            "count が 0 なら last があっても出さない"
        );
        assert_eq!(
            Stall::from_restarts(
                Restarts {
                    count: 1,
                    last: None
                },
                FailKind::Unknown
            ),
            None,
            "理由が無ければ出さない（count だけでは出さない）"
        );
        for (why, want) in [
            (FailReason::NothingReceived, StallWhy::NothingReceived),
            (FailReason::SameNonce, StallWhy::NothingReceived),
            (FailReason::NoHandshake, StallWhy::NoHandshake),
        ] {
            for count in [1, 2, 30] {
                for fail in ALL_FAILS {
                    assert_eq!(
                        Stall::from_restarts(restarts(count, why), fail),
                        Some(stall_of(want, fail)),
                        "{why:?} {count} 回 {fail:?}"
                    );
                }
            }
        }
        assert_eq!(
            Stall::from_restarts(
                Restarts {
                    count: 1,
                    last: Some((FailReason::NoHandshake, Restart::Resume)),
                },
                FailKind::Unknown
            ),
            Some(stall_of(StallWhy::NoHandshake, FailKind::Unknown)),
            "Resume の作り直しも Fresh と同じに変換する"
        );
        assert_eq!(
            Stall::from_restarts(
                restarts(1, FailReason::OtherVersion { theirs: 1 }),
                FailKind::Unknown
            ),
            None,
            "バージョン違いは今の Conn::OtherVersion の行のまま"
        );
    }

    #[test]
    fn only_both_symmetric_is_predicted_before_any_restart() {
        for fail in ALL_FAILS {
            let want = (fail == FailKind::BothSymmetric)
                .then_some(stall_of(StallWhy::Predicted, FailKind::BothSymmetric));
            assert_eq!(Stall::predicted(fail), want, "{fail:?}");
        }
    }

    #[test]
    fn a_stalled_wait_shows_the_chosen_text_for_each_kind_and_route() {
        let code = made_note();
        let room = room_note(CodeState::RoomLinking, Event::RoomPeer);
        let mut checked = 0;
        for (lang, want_of) in [
            (Lang::Ja, want_fail_ja as fn(FailKind) -> Vec<&'static str>),
            (Lang::En, want_fail_en),
        ] {
            for note in [
                Note {
                    state: CodeState::Replied,
                    ..code
                },
                Note {
                    state: CodeState::Linking,
                    ..code
                },
                room,
            ] {
                for fail in ALL_FAILS {
                    // 相手から1通も届かない場合と予告は、ネットワーク種別で選んだ文。相手から届いている（NoHandshake）場合もネットワーク種別が分かっていれば同じ文。
                    let mut whys = vec![StallWhy::NothingReceived, StallWhy::NoHandshake];
                    if fail == FailKind::BothSymmetric {
                        whys.push(StallWhy::Predicted);
                    }
                    for why in whys {
                        if why == StallWhy::NoHandshake && fail == FailKind::Unknown {
                            continue; // 別の3行（下の別の検査）
                        }
                        let st = stall_of(why, fail);
                        let (n, out, sty) = block(&note, Some(st), lang);
                        let want = want_of(fail);
                        assert_eq!(n, want.len(), "{lang:?} {:?} {st:?}", note.state);
                        for (i, w) in want.iter().enumerate() {
                            assert_eq!(out[i].as_str(), *w, "{lang:?} {:?} {st:?}", note.state);
                        }
                        for l in &out[n..] {
                            assert_eq!(l.as_str(), "", "余った行は空");
                        }
                        assert!(sty[..n].iter().all(|s| *s == RowStyle::Warn));
                        assert!(!corner_is_band(Conn::Waiting, &note, Some(st)));
                        checked += 1;
                    }
                }
            }
        }
        assert_eq!(checked, 2 * 3 * (1 + 2 + 2 + 3));
    }

    #[test]
    fn the_japanese_texts_are_the_decided_wording() {
        // 製品の文（`fail_block`）の行をつないで1つの文字列にし、決まった4通りの文と突き合わせる。
        // 行の区切りは「／」。
        let joined = |f: FailKind| {
            let mut out = [LineBuf::new(); STALL_ROWS];
            let n = fail_block(&mut out, Lang::Ja, f);
            out[..n]
                .iter()
                .map(LineBuf::as_str)
                .collect::<Vec<_>>()
                .join("／")
        };
        assert_eq!(
            joined(FailKind::Unknown),
            "接続失敗：／不明な原因で相手からのUDPパケットが届きません。／iniをdetail=1にして再度試し、zipにしたlogsフォルダを添えて開発者に伝えてください。／（README「接続できないとき」1）"
        );
        assert_eq!(
            joined(FailKind::PeerSymmetricNoUpnp),
            "接続失敗：／相手がシンメトリックNATであり、こちらはUPnPが使用不可です。／ルーターのUPnPをオンにするか、ポート開放してください。／（README「接続できないとき」2）"
        );
        assert_eq!(
            joined(FailKind::OwnSymmetric),
            "接続失敗：／こちらがシンメトリックNATです。／相手側のポート開放が必要です。／相手もシンメトリックNATなら通信できません。／（README「接続できないとき」3）"
        );
        assert_eq!(
            joined(FailKind::BothSymmetric),
            "接続不可：／こちらも相手もシンメトリックNATのため、直接接続できません。／（README「接続できないとき」4）"
        );
    }

    #[test]
    fn handshake_stalls_with_no_known_cause_show_three_lines() {
        let code = made_note();
        let room = room_note(CodeState::RoomLinking, Event::RoomPeer);
        const CODE_NEXT: &str =
            "2人とも待機をやめ、片方が新しいコードを作って、すぐ送ってください。";
        const ROOM_NEXT: &str =
            "待機をやめ、「接続コード」の「対戦コード作成」に切り替えてください。";
        const NO_HS: &str = "相手からパケットは届いていますが、接続できません（待機時間 ";
        const REF: &str = "（README「接続できないとき」5）";
        let st = Some(stall_of(StallWhy::NoHandshake, FailKind::Unknown));
        for state in [CodeState::Replied, CodeState::Linking] {
            let n = Note { state, ..code };
            let (k, out, sty) = block(&n, st, Lang::Ja);
            assert_eq!(k, 3, "{state:?}");
            assert_eq!(out[0].as_str(), format!("{NO_HS}0:42・残り 29:18）"));
            assert_eq!(out[1].as_str(), CODE_NEXT);
            assert_eq!(out[2].as_str(), REF);
            assert_eq!(sty[..3], [RowStyle::Warn; 3]);
            assert!(out[3..].iter().all(|l| l.as_str().is_empty()));
            assert!(!corner_is_band(Conn::Waiting, &n, st));
        }
        let (k, out, _) = block(&room, st, Lang::Ja);
        assert_eq!(k, 3);
        assert_eq!(out[0].as_str(), format!("{NO_HS}9:12）"));
        assert!(
            !out[0].as_str().contains("残り"),
            "ルームの経路に残りは無い"
        );
        assert_eq!(out[1].as_str(), ROOM_NEXT);
        assert_eq!(out[2].as_str(), REF);
        let (_, out, _) = block(&room, st, Lang::En);
        assert_eq!(out[2].as_str(), "(README \"When you cannot connect\" 5)");
        // 待った時間と残りは別の値。
        let n = Note {
            state: CodeState::Linking,
            since: 1_000_000 - 600,
            ..code
        };
        let (_, out, _) = block(&n, st, Lang::Ja);
        assert_eq!(out[0].as_str(), format!("{NO_HS}10:00・残り 20:00）"));
        // 左上の行の幅（ゲームの文字で 640 − 2 × 6画素）にいちばん長い時計の組み合わせでも収まる。
        let game = game_font_spec("");
        let n = Note {
            state: CodeState::Linking,
            since: 1_000_000 - 86_399,
            ..code
        };
        for lang in Lang::ALL {
            let (k, out, _) = block(&n, st, lang);
            for l in &out[..k] {
                let w = crate::ui_layout::text_width(&game, l.as_str());
                assert!(w <= 640 - 2 * 6, "{lang:?}: 「{}」{w} 画素", l.as_str());
            }
        }
    }

    #[test]
    fn the_stall_block_stays_out_of_the_way_while_offering_or_room_waiting() {
        let st = Some(stall_of(StallWhy::NothingReceived, FailKind::OwnSymmetric));
        for note in [
            made_note(),
            room_note(CodeState::RoomWaiting, Event::RoomPeer),
        ] {
            let (k, _, _) = block(&note, st, Lang::Ja);
            assert_eq!(k, 0, "{:?}", note.state);
            let mut a = [LineBuf::new(); 2];
            let mut sa = [RowStyle::Normal; 2];
            let mut b = [LineBuf::new(); 2];
            let mut sb = [RowStyle::Normal; 2];
            let ka = corner_lines(
                Conn::Waiting,
                &note,
                1_000_000,
                st,
                Lang::Ja,
                &mut a,
                &mut sa,
            );
            let kb = corner_lines(
                Conn::Waiting,
                &note,
                1_000_000,
                None,
                Lang::Ja,
                &mut b,
                &mut sb,
            );
            assert_eq!(ka, 1, "{:?}", note.state);
            assert_eq!((ka, a, sa), (kb, b, sb), "{:?}", note.state);
            assert!(corner_is_band(Conn::Waiting, &note, st), "{:?}", note.state);
        }
    }

    #[test]
    fn the_stall_block_goes_away_when_the_wait_ends() {
        let st = Some(stall_of(StallWhy::NothingReceived, FailKind::Unknown));
        let mut out = [LineBuf::new(); 2];
        let mut sty = [RowStyle::Normal; 2];
        for state in [CodeState::Idle, CodeState::RoomJoining] {
            let n = Note {
                state,
                event: Event::Cancelled,
                ..made_note()
            };
            assert_eq!(block(&n, st, Lang::Ja).0, 0, "{state:?}");
            let k = corner_lines(
                Conn::Waiting,
                &n,
                1_000_000,
                st,
                Lang::Ja,
                &mut out,
                &mut sty,
            );
            let want = corner_lines(
                Conn::Waiting,
                &n,
                1_000_000,
                None,
                Lang::Ja,
                &mut out,
                &mut sty,
            );
            assert_eq!(k, want, "{state:?}");
            assert!(!corner_is_band(Conn::Waiting, &n, st), "{state:?}");
        }
        let n = Note {
            state: CodeState::Linking,
            ..made_note()
        };
        for conn in [
            Conn::Connected {
                seat: Seat::P1,
                host: true,
                shape: Some((Mode::Rollback, 1)),
                watch_off: false,
            },
            Conn::Found {
                seat: Seat::P2,
                shape: None,
                ready: false,
                left_secs: 599,
            },
            Conn::Ended,
            Conn::Finished,
            Conn::OtherVersion { theirs: 1 },
        ] {
            let mut b = [LineBuf::new(); STALL_ROWS];
            let mut bs = [RowStyle::Normal; STALL_ROWS];
            assert_eq!(
                stall_block(conn, &n, 1_000_000, st, Lang::Ja, &mut b, &mut bs),
                0,
                "{conn:?}"
            );
            let with = corner_lines(conn, &n, 1_000_000, st, Lang::Ja, &mut out, &mut sty);
            let first = (out[0], out[1], sty);
            let without = corner_lines(conn, &n, 1_000_000, None, Lang::Ja, &mut out, &mut sty);
            assert_eq!(with, without, "{conn:?}");
            assert_eq!(first, (out[0], out[1], sty), "{conn:?}");
            assert!(!corner_is_band(conn, &n, st), "{conn:?}");
        }
    }

    #[test]
    fn the_stall_block_fits_the_screen_and_uses_known_glyphs() {
        let game = game_font_spec("");
        let glyphs = ui_glyphs();
        // ゲームの文字で左上に描く（`net_ui::draw_board`の左上の行）: 画面の幅から左右の余白を引いた幅に収まる。
        let limit = 640 - 2 * 6;
        let mut checked = 0u32;
        let mut widest = (0u32, String::new());
        for lang in Lang::ALL {
            for (state, ago) in [
                (CodeState::Linking, 86_399),
                (CodeState::Replied, 0),
                (CodeState::RoomLinking, 1_000_000),
            ] {
                for why in [StallWhy::NothingReceived, StallWhy::NoHandshake] {
                    for fail in ALL_FAILS {
                        let mut note = made_note();
                        note.state = state;
                        note.since = 1_000_000u32.wrapping_sub(ago);
                        let (n, out, _) = block(&note, Some(stall_of(why, fail)), lang);
                        assert!((3..=STALL_ROWS).contains(&n), "{n}");
                        for l in &out[..n] {
                            let s = l.as_str();
                            let w = crate::ui_layout::text_width(&game, s);
                            if w > widest.0 {
                                widest = (w, s.to_string());
                            }
                            assert!(w <= limit, "{lang:?}: 「{s}」{w} 画素 > {limit}");
                            assert!(s.len() + 4 <= LINE_BYTES, "{lang:?}: 「{s}」");
                            assert!(s.chars().count() <= crate::overlay::MAX_TEXT, "{s}");
                            for c in s.chars() {
                                assert!(glyphs.contains(&c), "文字の表に無い文字 {c:?}（{s}）");
                            }
                            checked += 1;
                        }
                    }
                }
            }
        }
        assert!(checked > 100, "{checked}");
        assert!(widest.0 > 0, "{widest:?}");
    }

    /// 「zipにしたlogs」を頼む3文（同期ズレ・観戦の接続不能・接続失敗の1行目）を言語ごとに左上の幅（628画素）で測る。
    /// 上の検査はjaで止まるとenを測らないので、この3文だけ両言語で見る。
    #[test]
    fn the_logs_requests_fit_the_corner_in_both_languages() {
        let game = game_font_spec("");
        let limit = 640 - 2 * 6;
        for lang in Lang::ALL {
            for s in [
                T_DESYNC_NEXT.get(lang),
                T_SPECTATE_NO_LINK_NEXT.get(lang),
                T_FAIL1_B.get(lang),
            ] {
                let w = crate::ui_layout::text_width(&game, s);
                assert!(w <= limit, "{lang:?}: 「{s}」{w} 画素 > {limit}");
            }
        }
    }

    /// 「名前」の項目のあるメニュー（ルームサーバーなし）。`now`は今の名前。
    fn name_driver(now: &str) -> Driver {
        let mut d = Driver::new();
        d.m = Menu::new(ini()).with_player_name(NameBuf::lossy(now));
        d.m.open(0);
        d
    }

    fn open_name_input(now: &str) -> Driver {
        let mut d = name_driver(now);
        d.cursor_to(Item::Name);
        d.tap(Z);
        assert!(d.m.wants_text(), "名前の入力が開かない");
        d
    }

    #[test]
    fn the_name_item_shows_only_while_nothing_is_pending_and_leads_the_settings_screen() {
        let mut off = Driver::new();
        off.cursor_to(Item::Format);
        assert!(
            !off.text().iter().any(|l| l.contains(T_NAME.ja)),
            "{:?}",
            off.text()
        );
        let mut d = name_driver("Alice-2");
        let t = d.text();
        assert_eq!(
            t[0..12],
            [
                T_GROUP_CODE.ja.to_string(),
                format!("> {}", T_CREATE.ja),
                format!("  {}", T_PASTE.ja),
                format!("  {}", T_SPECTATE_CODE_PASTE.ja),
                String::new(),
                T_GROUP_LAN.ja.to_string(),
                format!("  {}", T_LAN_HOST.ja),
                format!("  {}", T_LAN_CLIENT.ja),
                format!("  {}", T_LAN_WATCH.ja),
                String::new(),
                format!("  {}　Alice-2", T_GROUP_SETTINGS.ja),
                format!("  {}", T_BACK.ja),
            ],
            "{t:?}"
        );
        d.cursor_to(Item::Name);
        let t = d.text();
        assert_eq!(
            t[0..7],
            [
                T_GROUP_SETTINGS.ja.to_string(),
                format!("> {}Alice-2", lab(T_NAME, Lang::Ja)),
                format!("  {}◀ rollback ▶", lab(T_FORMAT, Lang::Ja)),
                format!("  {}◀ 1F ▶", lab(T_DELAY_ROW, Lang::Ja)),
                format!("  {}◀ 日本語 ▶", lab(T_LANG, Lang::Ja)),
                String::new(),
                format!("  {}", T_BACK.ja),
            ],
            "{t:?}"
        );
        d.tap(Z);
        assert!(d.m.wants_text());
        assert_eq!(d.cmds, vec![], "入力を経ずに指示が出た");
        for st in ALL_STATES {
            if st == CodeState::Idle {
                continue;
            }
            let mut d = name_driver("Alice");
            d.m.state = State::Settings;
            d.note.state = st;
            assert!(
                !d.text().iter().any(|l| l.contains(T_NAME.ja)),
                "{st:?} で名前の項目が出た"
            );
        }
        let mut d = name_driver("Alice");
        d.m.state = State::Settings;
        d.m.set_opening(true);
        assert!(
            !d.text().iter().any(|l| l.contains(T_NAME.ja)),
            "準備中に出た"
        );
        let mut d = name_driver("Alice");
        d.m.state = State::Settings;
        d.conn = connected();
        assert!(
            !d.text().iter().any(|l| l.contains(T_NAME.ja)),
            "つながった後に出た"
        );
        let mut d = name_driver("Alice");
        d.cursor_to(Item::Format);
        d.note.state = CodeState::Offered;
        d.note.state = CodeState::Idle;
        assert!(d.text().iter().any(|l| l.contains(T_NAME.ja)));
    }

    // ---- LAN ----

    fn lan_note(state: CodeState, event: Event) -> Note {
        Note {
            seq: 1,
            state,
            event,
            since: 1_000_000 - 42,
            lan_ips: {
                let mut a = [[0; 4]; LAN_IPS_MAX];
                a[0] = [192, 168, 0, 10];
                a[1] = [192, 168, 0, 20];
                a
            },
            lan_n: 2,
            lan_port: 17723,
            name: sanitize_name(b"peer", |_| true),
            ..Note::default()
        }
    }

    #[test]
    fn the_lan_rows_send_the_host_order_at_once_and_ask_for_an_address_for_the_others() {
        let mut d = Driver::new();
        d.cursor_to(Item::LanHost);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::LanHost]);
        assert!(!d.m.wants_text(), "ホストはアドレスを打たない");
        for (item, cmd_of, title) in [
            (
                Item::LanClient,
                (|a| Cmd::LanClient(a)) as fn(LanAddr) -> Cmd,
                "LAN ─ クライアント",
            ),
            (Item::LanWatch, |a| Cmd::LanWatch(a), "LAN ─ 観戦"),
        ] {
            let mut d = Driver::new();
            d.cursor_to(item);
            d.tap(Z);
            assert!(d.m.wants_text(), "{item:?}");
            assert_eq!(d.cmds, vec![], "入力を経ずに指示が出た");
            let t = d.text();
            assert_eq!(t[0], title, "{t:?}");
            assert_eq!(d.input_line(), "ホストのアドレス: |");
            assert_eq!(t.last().unwrap(), T_LAN_ADDR_KEYS.ja);
            // 断る: 空・形・ポート・LANの外。入力に留まって理由を出す。
            let out = d.tick_text(0, ENTER);
            assert_eq!((out.cmd, d.m.wants_text()), (None, true));
            assert!(d.text().iter().any(|l| l == T_LAN_ADDR_EMPTY.ja));
            for (typed, why) in [
                ("192.168.0", T_LAN_ADDR_FORM.ja),
                ("192.168.0.2:0", T_LAN_ADDR_PORT.ja),
                ("8.8.8.8", T_LAN_ADDR_NOT_LAN.ja),
            ] {
                d.tick_text(0, "\u{8}".repeat(TEXT_PER_TICK).as_str());
                d.tick_text(0, typed);
                let out = d.tick_text(0, ENTER);
                assert_eq!(out.cmd, None, "{typed}");
                assert!(d.text().iter().any(|l| l == why), "{typed}: {:?}", d.text());
                assert!(d.m.wants_text());
            }
            // 使えない文字を出す。打つと断りは消える。
            d.tick_text(0, "x");
            assert!(d.text().iter().any(|l| l == T_LAN_ADDR_DROPPED.ja));
            d.tick_text(0, "\u{8}".repeat(TEXT_PER_TICK).as_str());
            // 1 tickに受ける文字は`TEXT_PER_TICK`単位までなので2回に分ける。
            d.tick_text(0, "192.168.0.2:1900");
            d.tick_text(0, "0");
            assert!(!d.text().iter().any(|l| l == T_LAN_ADDR_PORT.ja));
            let out = d.tick_text(0, ENTER);
            let want = cmd_of(LanAddr {
                ip: core::net::Ipv4Addr::new(192, 168, 0, 2),
                port: 19000,
            });
            assert_eq!(out.cmd, Some(want));
            assert!(!d.m.wants_text() && d.m.is_active());
            // 次に開く入力の初めの値は今決定したアドレス。
            d.idle(3);
            d.cursor_to(item);
            d.tap(Z);
            assert_eq!(d.input_line(), "ホストのアドレス: 192.168.0.2:19000|");
        }
    }

    #[test]
    fn the_address_input_starts_from_the_remembered_address_and_esc_leaves_it_alone() {
        let mut d = Driver::new();
        d.m = Menu::new(ini()).with_lan_addr(AddrBuf::from_ini(Some("10.0.0.5:19001")));
        d.m.open(0);
        d.cursor_to(Item::LanClient);
        d.tap(Z);
        assert_eq!(d.input_line(), "ホストのアドレス: 10.0.0.5:19001|");
        d.tick_text(ESC, "");
        d.idle(3);
        assert_eq!(d.m.state, State::Open);
        assert_eq!(d.cmds, vec![]);
        let mut d = Driver::new();
        d.m = Menu::new(ini()).with_lan_addr(AddrBuf::from_ini(Some("8.8.8.8")));
        d.m.open(0);
        d.cursor_to(Item::LanWatch);
        d.tap(Z);
        assert_eq!(
            d.input_line(),
            "ホストのアドレス: |",
            "決まりの外の値は空から"
        );
    }

    fn vpn_set_of(nets: &[(&str, u8)]) -> VpnSet {
        VpnSet::from_nets(
            nets.iter()
                .map(|(a, p)| crate::vpn_net::Net4::new(a.parse().unwrap(), *p).unwrap()),
        )
    }

    /// 断る理由は今までの「LANのものではありません」のまま・`wants_lan_addr`はルーム名・名前の入力では立たない。
    #[test]
    fn the_address_input_takes_a_vpn_address_only_inside_the_set_network() {
        for item in [Item::LanClient, Item::LanWatch] {
            let mut d = Driver::new();
            assert!(!d.m.wants_lan_addr());
            d.cursor_to(item);
            d.tap(Z);
            assert!(d.m.wants_lan_addr() && d.m.wants_text(), "{item:?}");
            let enter = |d: &mut Driver, typed: &str| {
                d.tick_text(0, "\u{8}".repeat(TEXT_PER_TICK).as_str());
                d.tick_text(0, typed);
                d.tick_text(0, ENTER)
            };
            // ネットワークを設定する前: 今までどおり断る。
            let out = enter(&mut d, "26.12.34.56");
            assert_eq!(out.cmd, None);
            assert!(d.text().iter().any(|l| l == T_LAN_ADDR_NOT_LAN.ja));
            d.m.set_vpn(vpn_set_of(&[("26.1.2.3", 8)]));
            for outside in ["27.0.0.1", "26.255.255.255", "26.0.0.0", "8.8.8.8"] {
                let out = enter(&mut d, outside);
                assert_eq!(out.cmd, None, "{outside}");
                assert!(
                    d.text().iter().any(|l| l == T_LAN_ADDR_NOT_LAN.ja),
                    "{outside}"
                );
                assert!(d.m.wants_lan_addr());
            }
            let out = enter(&mut d, "26.12.34.56:1900");
            let addr = LanAddr {
                ip: core::net::Ipv4Addr::new(26, 12, 34, 56),
                port: 1900,
            };
            let want = if item == Item::LanClient {
                Cmd::LanClient(addr)
            } else {
                Cmd::LanWatch(addr)
            };
            assert_eq!(out.cmd, Some(want), "{item:?}");
            assert!(!d.m.wants_lan_addr());
        }
        // 名前の入力はLANのアドレスの入力ではない。
        let d = open_name_input("Alice");
        assert!(d.m.wants_text() && !d.m.wants_lan_addr());
    }

    #[test]
    fn the_lan_address_rows_name_the_vpn_tool_of_that_address_in_both_layouts_and_languages() {
        // ツールの並びはアドレスの並びとわざと食い違わせる（0番は無し・1番はZeroTier・2番はRadmin・3番はHamachi）。
        let tools = [
            None,
            Some(VpnTool::ZeroTier),
            Some(VpnTool::Radmin),
            Some(VpnTool::Hamachi),
            None,
        ];
        let mut note = lan_waiting_with(5);
        note.lan_tools[..5].copy_from_slice(&tools);
        assert_eq!(Note::from_words(&note.to_words()), note);
        for (lang, label) in [
            (
                Lang::Ja,
                ["", "（ZeroTier）", "（Radmin）", "（Hamachi）", ""],
            ),
            (Lang::En, ["", " (ZeroTier)", " (Radmin)", " (Hamachi)", ""]),
        ] {
            let mut d = name_driver("Alice");
            d.m.lang = lang;
            // 5つ: スクロールの形（先頭の3つが見え、↓で残りが見える）。
            d.note = note;
            let at = |n: usize| format!("192.168.0.{}:17723{}", n + 1, label[n]);
            let t = d.text();
            let from = t.iter().position(|l| l == T_LAN_WAITING.get(lang)).unwrap();
            for n in 0..3 {
                assert_eq!(t[from + 2 + n], format!("  {}", at(n)), "{lang:?} {n}");
            }
            // 3つ以下: 平らな形。
            let mut three = note;
            three.lan_n = 3;
            d.note = three;
            let t = d.text();
            let from = t.iter().position(|l| l == T_LAN_WAITING.get(lang)).unwrap();
            for n in 0..3 {
                assert_eq!(t[from + 1 + n], format!("  {}", at(n)), "{lang:?} {n}");
            }
            // Noteのワードではツールが2 bitずつ: 4番目のアドレス（Hamachi）を見るためにスクロールのウィンドウを動かす。
            d.note = note;
            for _ in 0..6 {
                d.tap(DOWN);
            }
            let shown = d.text();
            assert!(
                shown.iter().any(|l| *l == format!("> {}", at(3))),
                "{lang:?}: {shown:?}"
            );
        }
        // 全部のアドレスに別々のツールを載せてもワードへ変換して戻すと失われない（最後のアドレスまで）。
        let mut full = note;
        full.lan_n = LAN_IPS_MAX as u8;
        for (i, t) in full.lan_tools.iter_mut().enumerate() {
            *t = [
                None,
                Some(VpnTool::Radmin),
                Some(VpnTool::Hamachi),
                Some(VpnTool::ZeroTier),
            ][i % 4];
        }
        assert_eq!(Note::from_words(&full.to_words()), full);
        // ツールの番号のワードの全ビットが立っていれば全部ZeroTier、どのビットも立っていなければ全部「無し」になる。
        let mut w = full.to_words();
        w[W_LAN_TOOLS] = u32::MAX;
        assert!(
            Note::from_words(&w)
                .lan_tools
                .iter()
                .all(|t| *t == Some(VpnTool::ZeroTier))
        );
        w[W_LAN_TOOLS] = 0;
        assert!(Note::from_words(&w).lan_tools.iter().all(Option::is_none));
    }

    #[test]
    fn the_longest_labelled_lan_address_row_fits_the_box() {
        let spec = game_font_spec("");
        let limit = 640
            - 2 * crate::ui_layout::SCREEN_MARGIN
            - 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
        for lang in Lang::ALL {
            let mut note = lan_waiting_with(LAN_IPS_MAX);
            note.lan_ips = [[255; 4]; LAN_IPS_MAX];
            note.lan_port = u16::MAX;
            note.lan_tools = [Some(VpnTool::ZeroTier); LAN_IPS_MAX];
            let mut d = name_driver("Alice");
            d.m.lang = lang;
            d.note = note;
            let mut labelled = 0;
            for _ in 0..(3 + LAN_IPS_MAX) {
                let r = d.rows();
                let h = crate::ui_layout::rows_height(&spec, &r.styles[..r.len]);
                assert!(
                    h + 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER) <= 480,
                    "{lang:?}: 枠の高さ {h}"
                );
                for l in r.lines[..r.len].iter().map(LineBuf::as_str) {
                    let w = crate::ui_layout::text_width(&spec, l);
                    assert!(w <= limit, "{lang:?}: 「{l}」 {w} 画素 > {limit}");
                    if l.contains("255.255.255.255:65535") {
                        assert!(l.ends_with(T_LAN_VPN_ZEROTIER.get(lang)), "{l}");
                        labelled += 1;
                    }
                }
                d.tap(DOWN);
            }
            assert!(labelled > 0, "{lang:?}: ツール付きの行を測っていない");
        }
    }

    #[test]
    fn lan_states_show_only_settings_cancel_and_back_with_the_addresses_in_the_status() {
        let waiting = lan_note(CodeState::LanWaiting, Event::None);
        let mut d = name_driver("Alice");
        d.note = waiting;
        assert_eq!(
            items_of(&d.m, Conn::Waiting, CodeState::LanWaiting),
            [Item::Settings, Item::Cancel, Item::Back]
        );
        assert_eq!(
            items_of(&d.m, Conn::Waiting, CodeState::LanLinking),
            [Item::Settings, Item::Cancel, Item::Back]
        );
        let t = d.text();
        let from = t
            .iter()
            .position(|l| l == T_LAN_WAITING.ja)
            .expect("説明の行");
        assert_eq!(t[from + 1], "  192.168.0.10:17723");
        assert_eq!(t[from + 2], "  192.168.0.20:17723");
        assert_eq!(t[from + 3], "", "アドレスは 2 つだけ");
        // 「ホスト」の項目の印は無い（待ちの間は項目が出ない）。左上は帯の1行。
        let mut o = [LineBuf::new(); 2];
        let mut st = [RowStyle::Normal; 2];
        let n = corner_lines(
            Conn::Waiting,
            &waiting,
            1_000_000,
            None,
            Lang::Ja,
            &mut o,
            &mut st,
        );
        assert_eq!((n, o[0].as_str()), (1, "LANで待機中 0:42"));
        assert!(corner_is_band(Conn::Waiting, &waiting, None));
        // 接続の途中: 左上は帯ではなく2行。
        let linking = lan_note(CodeState::LanLinking, Event::LanPeer);
        let n = corner_lines(
            Conn::Waiting,
            &linking,
            1_000_000,
            None,
            Lang::Ja,
            &mut o,
            &mut st,
        );
        assert_eq!(
            (n, o[0].as_str(), o[1].as_str()),
            (2, "相手と接続しています。", "接続するまでお待ちください。")
        );
        assert!(!corner_is_band(Conn::Waiting, &linking, None));
        // 状況の行: 相手の名前が分かれば名前つき。
        d.note = linking;
        let t = d.text();
        assert!(
            t.contains(&"相手「peer」に接続しています。".to_string()),
            "{t:?}"
        );
        d.note = lan_note(CodeState::LanLinking, Event::LanPeer);
        d.note.name = [0; NAME_UNITS];
        assert!(d.text().contains(&T_LAN_LINKING.ja.to_string()));
        // 英語。
        d.m.lang = Lang::En;
        d.note = waiting;
        assert!(d.text().contains(&"  192.168.0.10:17723".to_string()));
        assert!(d.text().iter().any(|l| l == T_LAN_WAITING.en));
    }

    /// `n`個のアドレス（192.168.0.1〜）を待機で並べるNote。
    fn lan_waiting_with(n: usize) -> Note {
        let mut note = lan_note(CodeState::LanWaiting, Event::None);
        for i in 0..n {
            note.lan_ips[i] = [192, 168, 0, i as u8 + 1];
        }
        note.lan_n = n as u8;
        note
    }

    /// 待機の説明の次から上の行・アドレス3行・下の行（スクロールの形）。
    fn lan_block(d: &Driver) -> Vec<String> {
        let t = d.text();
        let from = t
            .iter()
            .position(|l| l == T_LAN_WAITING.ja)
            .expect("説明の行");
        t[from + 1..from + 6].to_vec()
    }

    #[test]
    fn more_than_three_lan_addresses_scroll_like_the_watch_list() {
        let mut d = name_driver("Alice");
        d.note = lan_waiting_with(5);
        assert_eq!(
            lan_block(&d),
            [
                "",
                "  192.168.0.1:17723",
                "  192.168.0.2:17723",
                "  192.168.0.3:17723",
                "  ▼ ほか 2 件"
            ]
        );
        // 項目（設定・待機をやめる・もどる）を回りきるとカーソルがアドレスの行に入る。
        for _ in 0..3 {
            d.tap(DOWN);
        }
        assert_eq!(lan_block(&d)[1], "> 192.168.0.1:17723");
        for _ in 0..3 {
            d.tap(DOWN);
        }
        assert_eq!(
            lan_block(&d),
            [
                "  ▲ ほか 1 件",
                "  192.168.0.2:17723",
                "  192.168.0.3:17723",
                "> 192.168.0.4:17723",
                "  ▼ ほか 1 件"
            ]
        );
        d.tap(DOWN);
        assert_eq!(
            lan_block(&d),
            [
                "  ▲ ほか 2 件",
                "  192.168.0.3:17723",
                "  192.168.0.4:17723",
                "> 192.168.0.5:17723",
                ""
            ]
        );
        // 最後の次は項目の先頭へ戻り、↑で最後のアドレスへ戻る。
        d.tap(DOWN);
        assert!(
            d.text()
                .iter()
                .any(|l| l.starts_with("> ") && l.contains("設定"))
        );
        assert_eq!(
            lan_block(&d)[3],
            "  192.168.0.5:17723",
            "選びが項目へ移った"
        );
        d.tap(UP);
        assert_eq!(lan_block(&d)[3], "> 192.168.0.5:17723");
        assert!(
            !d.text()
                .iter()
                .any(|l| l.starts_with("> ") && l.contains("設定"))
        );
        for _ in 0..4 {
            d.tap(UP);
        }
        assert_eq!(lan_block(&d)[1], "> 192.168.0.1:17723");
        assert_eq!(lan_block(&d)[0], "", "先頭では上の行は空");
        d.tap(UP);
        assert!(
            d.text()
                .iter()
                .any(|l| l.starts_with("> ") && l.contains("もどる"))
        );
    }

    #[test]
    fn the_lan_address_rows_decide_nothing_and_three_or_fewer_do_not_scroll() {
        let mut d = name_driver("Alice");
        d.note = lan_waiting_with(4);
        for _ in 0..3 {
            d.tap(DOWN);
        }
        assert_eq!(lan_block(&d)[1], "> 192.168.0.1:17723");
        let before = d.text();
        for key in [Z, LEFT, RIGHT] {
            d.tap(key);
        }
        assert_eq!(d.cmds, vec![], "アドレスの行で何も決まらない");
        assert!(d.m.is_open() && !d.m.wants_watch_list());
        assert_eq!(d.text(), before, "画面が変わらない");
        // 3つ以下: 説明・アドレスだけで、↓は項目の中を回る。
        for n in [1, 2, 3] {
            let mut d = name_driver("Alice");
            d.note = lan_waiting_with(n);
            for _ in 0..4 {
                d.tap(DOWN);
            }
            assert_eq!(d.m.lan_row, None, "{n}");
            assert_eq!(d.m.cursor, 1, "{n}: 3 つの項目を回って 2 つ目");
            let t = d.text();
            assert!(
                !t.iter().any(|l| l.contains('▲') || l.contains('▼')),
                "{n}: {t:?}"
            );
            let from = t.iter().position(|l| l == T_LAN_WAITING.ja).unwrap();
            assert_eq!(t[from + 1 + n], "", "{n}: アドレスは {n} 行");
        }
    }

    #[test]
    fn eight_lan_addresses_fit_the_box() {
        let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        let mut note = lan_waiting_with(LAN_IPS_MAX);
        note.lan_ips = [[255; 4]; LAN_IPS_MAX];
        note.lan_port = u16::MAX;
        let mut d = name_driver("Alice");
        d.note = note;
        for _ in 0..(3 + LAN_IPS_MAX) {
            let r = d.rows();
            assert_eq!(r.lines[r.len - 1].as_str(), T_KEYS.ja);
            let h = crate::ui_layout::rows_height(&spec, &r.styles[..r.len]);
            assert!(
                h + 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER) <= 480,
                "枠の高さ {h}"
            );
            d.tap(DOWN);
        }
    }

    #[test]
    fn every_lan_event_has_a_reason_and_a_next_step_and_survives_the_note_box() {
        let all = [
            Event::LanPeer,
            Event::LanNoAddress,
            Event::LanPortBusy,
            Event::LanNoHost,
            Event::LanBusy,
            Event::LanNoMatch,
            Event::WatchRefused,
            Event::LanNoLink,
            Event::LanCancelled,
        ];
        let mut troubles = 0;
        for ev in all {
            assert_eq!(Event::from_code(ev.code()), ev, "{ev:?}");
            let n = lan_note(CodeState::Idle, ev);
            let mut out = [LineBuf::new(); STATUS_ROWS];
            let mut w = [false; STATUS_ROWS];
            let k = event_lines(&n, Lang::Ja, &mut out, &mut w);
            assert_eq!(k, 2, "{ev:?}");
            assert_eq!(w[0], ev.is_trouble(), "{ev:?}");
            if ev.is_trouble() {
                troubles += 1;
                // 待っている間にメニューを閉じていても左上に理由が残る。
                assert!(ev.is_room_trouble(), "{ev:?}");
            }
        }
        assert_eq!(troubles, 7);
        assert!(!Event::LanPeer.is_trouble() && !Event::LanCancelled.is_trouble());
        // 待ちのポートは文に含まれる。
        let mut n = lan_note(CodeState::Idle, Event::LanPortBusy);
        n.lan_port = 19000;
        let mut out = [LineBuf::new(); STATUS_ROWS];
        let mut w = [false; STATUS_ROWS];
        event_lines(&n, Lang::Ja, &mut out, &mut w);
        assert_eq!(
            out[0].as_str(),
            "ポート19000を使えません（ほかのプログラムが使用しています）。"
        );
        // アドレスの並びはワードへ変換して戻しても失われない。
        let a = lan_note(CodeState::LanWaiting, Event::None);
        assert_eq!(Note::from_words(&a.to_words()), a);
        let mut three = a;
        three.lan_ips[..3].copy_from_slice(&[[10, 0, 0, 1], [172, 16, 5, 6], [169, 254, 1, 2]]);
        three.lan_n = 3;
        three.lan_port = 65535;
        assert_eq!(Note::from_words(&three.to_words()), three);
        let mut full = three;
        for (i, ip) in full.lan_ips.iter_mut().enumerate() {
            *ip = [10, 1, i as u8, 200 + i as u8];
        }
        full.lan_n = LAN_IPS_MAX as u8;
        assert_eq!(
            Note::from_words(&full.to_words()),
            full,
            "最後のアドレスまで落ちない"
        );
        // 壊れた数は上限に切る。
        let mut w = three.to_words();
        w[W_LAN] = 200 | (17723 << 8);
        assert_eq!(usize::from(Note::from_words(&w).lan_n), LAN_IPS_MAX);
    }

    /// 既定の名前（`DEFAULT_NAME`）のままのメニュー。
    fn default_name_driver() -> Driver {
        name_driver(crate::player_name::DEFAULT_NAME)
    }

    fn hint_shown(d: &Driver) -> bool {
        d.text().iter().any(|l| l == T_NAME_FIRST.ja)
    }

    #[test]
    fn the_name_hint_shows_only_while_the_name_is_the_default_and_nothing_else_is_said() {
        let d = default_name_driver();
        assert!(hint_shown(&d), "{:?}", d.text());
        let r = d.rows();
        let at = r.lines[..r.len]
            .iter()
            .position(|l| l.as_str() == T_NAME_FIRST.ja)
            .unwrap();
        assert_eq!(r.styles[at], RowStyle::Normal);
        assert_eq!(r.lines[at - 1].as_str(), "", "案内の前は隙間");
        assert!(!hint_shown(&name_driver("Alice")), "決めた名前で案内が出た");
        // 名前の項目を持たない呼び手には設定する場所が無いので出さない。
        assert!(!hint_shown(&Driver::new()));
        // 状況の行（イベント・準備中・接続した後）があればそちらを優先する。
        let mut d = default_name_driver();
        d.note.event = Event::Empty;
        assert!(!hint_shown(&d));
        let mut d = default_name_driver();
        d.m.set_opening(true);
        assert!(!hint_shown(&d));
        let mut d = default_name_driver();
        d.conn = connected();
        assert!(!hint_shown(&d));
        // 設定の画面の中では案内しない。名前を設定すると消える。
        let mut d = default_name_driver();
        d.cursor_to(Item::Name);
        assert!(!hint_shown(&d));
        d.tap(Z);
        d.tick_text(0, "\u{8}".repeat(TEXT_PER_TICK).as_str());
        d.tick_text(0, "Neo");
        d.tick_text(0, ENTER);
        d.idle(3);
        d.tap(X);
        assert!(!hint_shown(&d), "名前を決めたのに案内が残る");
        assert_eq!(d.m.name, Some(NameBuf::from_name("Neo").unwrap()));
    }

    #[test]
    fn only_the_first_open_of_a_default_named_menu_rests_on_settings() {
        let mut d = default_name_driver();
        let at = |d: &Driver| {
            let (v, n) = d.m.items(d.conn, d.note.state);
            v[d.m.settled_cursor(&(v, n))]
        };
        assert_eq!(at(&d), Item::Settings, "最初に開いたとき");
        let t = d.text();
        assert!(
            t.iter()
                .any(|l| l.starts_with("> ") && l.contains(T_GROUP_SETTINGS.ja)),
            "{t:?}"
        );
        d.tap(DOWN);
        assert_eq!(at(&d), Item::Back);
        d.tap(X);
        d.idle(3);
        d.m.open(0);
        assert_eq!(at(&d), Item::Create, "2 回目は先頭");
        // 名前が設定済み（既定でない）のときは最初でも先頭。
        let d = name_driver("Alice");
        let (v, n) = d.m.items(d.conn, d.note.state);
        assert_eq!(v[d.m.settled_cursor(&(v, n))], Item::Create);
        // 名前の項目を持たない呼び手も先頭。
        let d = Driver::new();
        let (v, n) = d.m.items(d.conn, d.note.state);
        assert_eq!(v[d.m.settled_cursor(&(v, n))], Item::Create);
        // 最初に開いたときが「設定」の無い状態（接続した後）なら先頭のままで、次に開くときも先頭。
        let mut m =
            Menu::new(ini()).with_player_name(NameBuf::lossy(crate::player_name::DEFAULT_NAME));
        m.open(0);
        let (v, n) = m.items(connected(), CodeState::Idle);
        assert_eq!(v[m.settled_cursor(&(v, n))], Item::Back);
    }

    #[test]
    fn the_settings_screen_opens_under_the_entry_menu_and_cancel_goes_back_one_level() {
        let mut d = name_driver("Alice");
        d.cursor_to(Item::Settings);
        d.tap(Z);
        assert_eq!(d.m.state, State::Settings);
        assert!(d.m.is_open() && d.m.is_active() && !d.m.wants_text());
        assert_eq!(d.text()[0], T_GROUP_SETTINGS.ja);
        // 先頭の項目から。
        assert!(d.text()[1].starts_with("> "), "{:?}", d.text());
        // キャンセルすると入口のメニューへ戻り「設定」の行にカーソルが残る。
        d.tap(X);
        assert_eq!(d.m.state, State::Open);
        assert!(
            d.text()
                .iter()
                .any(|l| l.starts_with("> ") && l.contains(T_GROUP_SETTINGS.ja))
        );
        // 入口のメニューでキャンセルを押すと閉じる。
        d.tap(X);
        assert!(!d.m.is_active());
        // 「もどる」も同じく1つ上へ。
        let mut d = name_driver("Alice");
        d.cursor_to(Item::Format);
        d.cursor_to(Item::Back);
        d.tap(Z);
        assert_eq!((d.m.state, d.m.is_active()), (State::Open, true));
        assert!(
            d.text()
                .iter()
                .any(|l| l.starts_with("> ") && l.contains(T_GROUP_SETTINGS.ja))
        );
        // 設定の画面を開いたまま入口のメニューをもう一度開くと入口のメニューから始まる。
        let mut d = name_driver("Alice");
        d.cursor_to(Item::Format);
        d.m.open(0);
        assert_eq!(d.m.state, State::Open);
    }

    #[test]
    fn the_settings_screen_opens_while_waiting_and_changes_the_shape() {
        for st in [
            CodeState::Offered,
            CodeState::RoomWaiting,
            CodeState::Linking,
        ] {
            let mut d = name_driver("Alice");
            d.note.state = st;
            d.cursor_to(Item::Settings);
            d.tap(Z);
            assert_eq!(d.m.state, State::Settings, "{st:?}");
            let t = d.text().join("\n");
            assert!(
                !t.contains(T_NAME.ja) && t.contains(T_FORMAT.ja),
                "{st:?}: {t}"
            );
            d.cursor_to(Item::Format);
            d.tap(RIGHT);
            assert_eq!(
                d.cmds,
                vec![Cmd::Shape(
                    Pick::Delay,
                    crate::delay_pick::DelayChoice::Fixed(1)
                )],
                "{st:?}"
            );
        }
    }

    #[test]
    fn leaving_the_name_input_returns_to_the_settings_screen() {
        let mut d = open_name_input("Alice");
        d.tick_text(ESC, "");
        d.idle(3);
        assert_eq!(d.m.state, State::Settings);
        let mut d = open_name_input("Alice");
        d.tick_text(0, "x");
        d.tick_text(0, ENTER);
        d.idle(3);
        assert_eq!(d.m.state, State::Settings);
        // ルーム名の入力は入口のメニューへ戻る。
        let mut d = Driver::open_room_input();
        d.tick_text(ESC, "");
        d.idle(3);
        assert_eq!(d.m.state, State::Open);
    }

    #[test]
    fn name_input_starts_from_the_current_name_and_decides_with_enter() {
        let mut d = open_name_input("Alice");
        let t = d.text();
        assert_eq!(t[0], T_NAME.ja, "{t:?}");
        assert_eq!(d.input_line(), "プレイヤー名: Alice|", "{t:?}");
        assert_eq!(t.last().unwrap(), T_NAME_INPUT_KEYS.ja);
        d.tick_text(0, "_ 2");
        d.tick_text(0, "ＡＢ-.あ/;`");
        assert_eq!(
            d.input_line(),
            "プレイヤー名: Alice_ 2AB-.|",
            "間の空白と . は入り、あ / ; ` は入らない"
        );
        d.tick_text(0, "\u{8}\u{8}\u{8}\u{8}");
        assert_eq!(d.input_line(), "プレイヤー名: Alice_ 2|");
        let out = d.tick_text(0, &format!("x{ENTER}"));
        let want = NameBuf::from_name("Alice_ 2x").unwrap();
        assert_eq!(out.cmd, Some(Cmd::Name(want)));
        assert!(out.hold_game);
        assert!(!d.m.wants_text(), "決めても入力が閉じない");
        assert!(d.m.is_active());
        d.idle(3);
        assert!(
            d.text()
                .iter()
                .any(|l| l == &format!("> {}Alice_ 2x", lab(T_NAME, Lang::Ja))),
            "{:?}",
            d.text()
        );
        d.tap(Z);
        assert!(d.m.wants_text());
        assert_eq!(d.input_line(), "プレイヤー名: Alice_ 2x|");
    }

    #[test]
    fn name_input_refuses_empty_says_why_a_character_was_dropped_and_esc_keeps_the_old_name() {
        let has = |d: &Driver, s: &str| d.text().iter().any(|l| l == s);
        let mut d = open_name_input("Bob");
        for w in [Z, X, UP, DOWN, LEFT, RIGHT] {
            d.tick_text(w, "");
            d.tick_text(0, "");
        }
        assert!(d.m.wants_text());
        assert_eq!(d.cmds, vec![], "指示が出た");
        d.tick_text(0, "\u{8}\u{8}\u{8}");
        assert_eq!(d.input_line(), "プレイヤー名: |");
        let out = d.tick_text(0, ENTER);
        assert_eq!(out.cmd, None, "空の名前で決まった");
        assert!(d.m.wants_text(), "断った後は入力に留まる");
        assert!(has(&d, T_NAME_INPUT_EMPTY.ja));
        d.tick_text(0, " ");
        assert_eq!(d.input_line(), "プレイヤー名:  |", "空白は打てる");
        let out = d.tick_text(0, ENTER);
        assert_eq!(out.cmd, None, "空白だけの名前で決まった");
        assert!(has(&d, T_NAME_INPUT_EMPTY.ja));
        d.tick_text(0, "\u{8}a");
        assert!(
            !has(&d, T_NAME_INPUT_EMPTY.ja),
            "文字を打っても断りが消えない"
        );
        for dropped in ["ｱ", "あ", "/", ";", "`"] {
            d.tick_text(0, dropped);
            assert!(has(&d, T_NAME_INPUT_DROPPED.ja), "{dropped:?}");
            d.tick_text(0, "b");
            assert!(!has(&d, T_NAME_INPUT_DROPPED.ja));
            d.tick_text(0, "\u{8}");
        }
        d.tick_text(0, "\u{1B}\t");
        assert!(!has(&d, T_NAME_INPUT_DROPPED.ja));
        assert_eq!(d.input_line(), "プレイヤー名: a|");
        let out = d.tick_text(ESC, "");
        assert!(out.hold_game && out.cmd.is_none());
        assert!(!d.m.wants_text() && d.m.is_active());
        d.idle(3);
        assert!(
            d.text()
                .iter()
                .any(|l| l == &format!("> {}Bob", lab(T_NAME, Lang::Ja)))
        );
        assert_eq!(d.cmds, vec![]);
        const ENTER_WORD: u16 = 0x1000;
        d.tick_text(ENTER_WORD, "");
        assert!(d.m.wants_text());
        let out = d.tick_text(ENTER_WORD, "\r\r");
        assert_eq!(out.cmd, None, "押している間に決まった");
        d.m.set_text_available(false);
        assert!(has(&d, T_ROOM_INPUT_NO_KEYS.ja));
        assert!(has(&d, T_NAME_INPUT_NO_KEYS_NEXT.ja));
    }

    #[test]
    fn a_name_with_unusable_characters_is_shown_with_question_marks_and_edited_from_empty() {
        let mut d = open_name_input("テスト");
        assert_eq!(d.input_line(), "プレイヤー名: |", "{:?}", d.text());
        d.tick_text(0, "Neo");
        let out = d.tick_text(0, ENTER);
        assert_eq!(out.cmd, Some(Cmd::Name(NameBuf::from_name("Neo").unwrap())));
        let mut d = name_driver("テスト");
        assert!(
            d.text()
                .iter()
                .any(|l| l == &format!("  {}　???", T_GROUP_SETTINGS.ja)),
            "{:?}",
            d.text()
        );
        d.cursor_to(Item::Format);
        assert!(
            d.text()
                .iter()
                .any(|l| l == &format!("  {}???", lab(T_NAME, Lang::Ja))),
            "{:?}",
            d.text()
        );
    }

    #[test]
    fn name_input_rows_use_only_known_glyphs_and_fit() {
        for lang in Lang::ALL {
            name_input_rows_use_only_known_glyphs_and_fit_in(lang);
        }
    }

    fn name_input_rows_use_only_known_glyphs_and_fit_in(lang: Lang) {
        let spec = game_font_spec("");
        let limit = 640
            - 2 * crate::ui_layout::SCREEN_MARGIN
            - 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
        let mut widest = 0;
        let mut tallest = 0;
        for unavailable in [false, true] {
            let mut d = open_name_input(&"W".repeat(32));
            d.m.lang = lang;
            d.m.set_text_available(!unavailable);
            d.m.name_err = Some(NameWhy::Empty);
            d.m.edit_dropped = true;
            let mut r = MenuRows::new();
            d.m.render(d.conn, &d.note, 1_000_000, &mut r);
            tallest = tallest.max(r.len);
            assert!(r.len <= MENU_ROWS);
            assert_eq!(r.lines[r.len - 1].as_str(), T_NAME_INPUT_KEYS.get(lang));
            for l in &r.lines[..r.len] {
                for c in l.as_str().chars() {
                    assert!(spec.slot_of(c).is_some(), "文字 {c:?} が文字の表に無い");
                }
                widest = widest.max(crate::ui_layout::text_width(&spec, l.as_str()));
            }
        }
        assert!(widest <= limit, "いちばん広い行 {widest} 画素 > {limit}");
        assert_eq!(tallest, 9, "見出し・空き・入力・断り 4・空き・キー");
        let mut d = name_driver(&"W".repeat(32));
        d.m.lang = lang;
        for screen in 0..2 {
            if screen == 1 {
                d.cursor_to(Item::Name);
            }
            let rows = d.text();
            assert!(rows.iter().any(|l| l.contains(&"W".repeat(32))), "{rows:?}");
            for l in rows {
                assert!(crate::ui_layout::text_width(&spec, &l) <= limit, "{l}");
                for key in ["Enter", "Esc", "Backspace"] {
                    assert!(!l.contains(key), "一覧の行にキー名 {key}: {l}");
                }
            }
        }
    }

    #[test]
    fn name_bands_put_the_seat_label_on_the_outer_side_and_never_pass_the_timer() {
        use crate::overlay::glyph_cells;
        use crate::ui_layout::{HUD_CELL_W, HUD_NAME_CELLS, HUD_NAME_MAX_W, text_width_plain};
        let mut l = LineBuf::new();
        name_band_line(&mut l, Lang::Ja, Seat::P1, b"Alice");
        assert_eq!(l.as_str(), "1P Alice");
        name_band_line(&mut l, Lang::Ja, Seat::P2, b"Bob x");
        assert_eq!(l.as_str(), "Bob x 2P");
        name_band_line(&mut l, Lang::Ja, Seat::P2, b"a\nb\x07");
        assert_eq!(l.as_str(), "a?b? 2P", "制御文字は ? にする");
        name_band_line(&mut l, Lang::Ja, Seat::P1, &[0xFF, 0xFE]);
        assert_eq!(l.as_str(), "1P ");
        let long = "あ".repeat(60);
        for seat in [Seat::P1, Seat::P2] {
            name_band_line(&mut l, Lang::Ja, seat, long.as_bytes());
            let s = l.as_str();
            let label = if seat == Seat::P1 { "1P " } else { " 2P" };
            assert!(
                s.starts_with(label) || s.ends_with(label),
                "ラベルが切れた: {s}"
            );
            let name: String = s.replace(label, "");
            assert!(name.chars().all(|c| c == 'あ'));
            let cells: u32 = name.chars().map(glyph_cells).sum();
            assert!(cells <= HUD_NAME_CELLS, "{cells}");
            assert!(cells + 2 > HUD_NAME_CELLS, "切りすぎ: {cells} 枠");
        }
        let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        assert_eq!(spec.cell_w, HUD_CELL_W, "文字の枠の幅が定数とずれた");
        let mut widest = 0;
        let names = [
            "W".repeat(32),
            "あ".repeat(10),
            "é".repeat(16),
            "ｱ".repeat(10),
            "a".repeat(32),
            "😀".repeat(8),
        ];
        for n in &names {
            assert!(n.len() <= crate::wire::NAME_MAX, "{n}");
            for seat in [Seat::P1, Seat::P2] {
                name_band_line(&mut l, Lang::Ja, seat, n.as_bytes());
                let w = text_width_plain(&spec, l.as_str());
                assert!(w <= HUD_NAME_MAX_W, "{} が {w} 画素", l.as_str());
                widest = widest.max(w);
            }
        }
        // 母数が0のまま通らないように: いちばん広いのは半角32文字（`1P ` ＋ 32 × 7 = 245）。
        assert_eq!(widest, 35 * 7);
    }

    #[test]
    fn the_seat_label_range_is_exactly_the_two_label_characters_at_the_outer_end() {
        assert_eq!(
            T_HUD_SEAT_1.ja, T_HUD_SEAT_1.en,
            "語が日英で違うと範囲がずれる"
        );
        assert_eq!(T_HUD_SEAT_2.ja, T_HUD_SEAT_2.en);
        let mut l = LineBuf::new();
        let long = "あ".repeat(60);
        let mut n = 0;
        for lang in Lang::ALL {
            for (seat, label) in [(Seat::P1, "1P"), (Seat::P2, "2P")] {
                for name in ["Alice", "", "1P 2P", "2P", long.as_str()] {
                    name_band_line(&mut l, lang, seat, name.as_bytes());
                    let line = l.as_str();
                    let r = name_band_label_range(seat, line).unwrap();
                    assert_eq!(&line[r.clone()], label, "{line}");
                    match seat {
                        Seat::P1 => assert_eq!(r.start, 0),
                        Seat::P2 => assert_eq!(r.end, line.len()),
                    }
                    n += 1;
                }
            }
        }
        assert_eq!(n, 2 * 2 * 5);
        assert_eq!(name_band_label_range(Seat::P1, "Alice 2P"), None);
        assert_eq!(name_band_label_range(Seat::P2, "1P Alice"), None);
        assert_eq!(name_band_label_range(Seat::P1, ""), None);
        assert_eq!(name_band_label_range(Seat::P2, "P"), None);
    }

    #[test]
    fn the_status_line_at_the_bottom_stops_before_the_fps_text() {
        for lang in Lang::ALL {
            the_status_line_at_the_bottom_stops_before_the_fps_text_in(lang);
        }
    }

    fn the_status_line_at_the_bottom_stops_before_the_fps_text_in(lang: Lang) {
        use crate::frame::MAX_DELAY;
        use crate::ui_layout::{
            FPS_LEFT, FPS_RIGHT, GAME_SCREEN_W, HUD_BOTTOM_LEFT_MIN, HUD_BOTTOM_RIGHT,
            HUD_BOTTOM_TEXT_MAX_W, HUD_CELL_W, HUD_EDGE_X, HUD_TEXT_MAX_W, PAD, hud_bottom_cap,
            hud_right_text_x, text_width_plain,
        };
        const { assert!(HUD_BOTTOM_RIGHT + HUD_CELL_W <= FPS_LEFT) };
        const { assert!(HUD_BOTTOM_TEXT_MAX_W < HUD_TEXT_MAX_W) };
        assert_eq!(HUD_EDGE_X + HUD_BOTTOM_TEXT_MAX_W + PAD, HUD_BOTTOM_RIGHT);
        let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        let mut l = LineBuf::new();
        let mut widest = (0u32, String::new());
        let mut checked = 0u32;
        for rewind in [None, Some(0), Some(9), Some(99)] {
            for rtt in [None, Some(0), Some(9), Some(99), Some(999u32)] {
                for (latency, auto) in [
                    (None, false),
                    (Some(0), false),
                    (Some(MAX_DELAY), false),
                    (Some(MAX_DELAY), true),
                ] {
                    hud_line(
                        &mut l,
                        lang,
                        &HudView {
                            latency,
                            rtt_ms: rtt,
                            recommend: rtt.map(|_| MAX_DELAY),
                            rewind,
                            auto,
                            ..HudView::default()
                        },
                    );
                    let w = text_width_plain(&spec, l.as_str());
                    assert!(
                        w <= HUD_BOTTOM_TEXT_MAX_W,
                        "「{}」が {w} 画素（下の帯の上限 {HUD_BOTTOM_TEXT_MAX_W}）",
                        l.as_str()
                    );
                    if w > widest.0 {
                        widest = (w, l.as_str().to_string());
                    }
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 4 * 5 * 4);
        println!(
            "いちばん広い下の帯の行: 「{}」 {} 画素 / 上限 {HUD_BOTTOM_TEXT_MAX_W}",
            widest.1, widest.0
        );
        let mut widest_select = (0u32, String::new());
        for format in [Mode::Rollback, Mode::Delay] {
            for rtt in [None, Some(0), Some(9), Some(99), Some(999u32), Some(9_999)] {
                for latency in [None, Some(0), Some(8)] {
                    for auto in [false, true] {
                        hud_line(
                            &mut l,
                            lang,
                            &HudView {
                                latency,
                                rtt_ms: rtt,
                                recommend: rtt.map(|_| 8),
                                auto,
                                format: Some(format),
                                ..HudView::default()
                            },
                        );
                        let w = text_width_plain(&spec, l.as_str());
                        assert!(
                            w <= HUD_BOTTOM_TEXT_MAX_W,
                            "「{}」が {w} 画素（下の帯の上限 {HUD_BOTTOM_TEXT_MAX_W}）",
                            l.as_str()
                        );
                        if w > widest_select.0 {
                            widest_select = (w, l.as_str().to_string());
                        }
                    }
                }
            }
        }
        println!(
            "いちばん広いキャラセレクトの行: 「{}」 {} 画素 / 上限 {HUD_BOTTOM_TEXT_MAX_W}",
            widest_select.1, widest_select.0
        );
        hud_line(
            &mut l,
            lang,
            &HudView {
                latency: Some(MAX_DELAY),
                rtt_ms: Some(9_999),
                recommend: Some(MAX_DELAY),
                rewind: Some(255),
                ..HudView::default()
            },
        );
        assert!(text_width_plain(&spec, l.as_str()) > HUD_BOTTOM_TEXT_MAX_W);
        // 右下（右寄せ）に置いてもいちばん広い行の下地の左端がfpsの文字の右の縁の手前に入らない。
        for w in [widest.0, widest_select.0] {
            let left = hud_right_text_x(GAME_SCREEN_W, w).saturating_sub(PAD);
            assert!(w > 0 && w <= hud_bottom_cap(GAME_SCREEN_W, true));
            assert!(
                left >= HUD_BOTTOM_LEFT_MIN,
                "右下の下地の左端 {left} が fps（右の縁 {FPS_RIGHT}）に近すぎる"
            );
        }
    }

    // ---- 言語（日本語・英語） ----

    use crate::lang::is_japanese_char as is_japanese;

    #[test]
    fn a_new_menu_speaks_japanese_until_told_otherwise() {
        let m = Menu::new(ini());
        assert_eq!(m.lang(), Lang::Ja);
        assert_eq!(m.with_lang(Lang::En).lang(), Lang::En);
    }

    #[test]
    fn english_menu_rows_are_english_and_japanese_rows_are_not() {
        let rows_in = |lang: Lang| {
            let mut d = full_menu_driver();
            d.m.lang = lang;
            let mut rows = d.text();
            d.cursor_to(Item::Name);
            rows.extend(d.text());
            rows
        };
        let en = rows_in(Lang::En);
        for want in [
            "Play".to_string(),
            "> Random match".to_string(),
            "  Room match".to_string(),
            "Watch".to_string(),
            "Connect code".to_string(),
            "  Create play code".to_string(),
            "  Paste play code".to_string(),
            "  Paste watch code".to_string(),
            "LAN".to_string(),
            "  Host".to_string(),
            "  Client".to_string(),
            "  Watch".to_string(),
            "  Settings  Alice".to_string(),
            "Settings".to_string(),
            format!("> {}Alice", lab(T_NAME, Lang::En)),
            "  Room name  (not set)".to_string(),
            format!("  {}◀ 1P ▶", lab(T_SEAT, Lang::En)),
            format!("  {}◀ rollback ▶", lab(T_FORMAT, Lang::En)),
            format!("  {}◀ 1F ▶", lab(T_DELAY_ROW, Lang::En)),
            format!("  {}◀ English ▶", lab(T_LANG, Lang::En)),
            "  Back".to_string(),
            T_KEYS.en.to_string(),
        ] {
            assert!(en.contains(&want), "{want:?} が無い: {en:?}");
        }
        assert!(
            en.iter().all(|l| !l.chars().any(is_japanese)),
            "英語の一覧に日本語: {en:?}"
        );
        assert_eq!(
            en.iter().filter(|l| *l == "  Room match").count(),
            2,
            "対戦と観戦の両方にルームマッチ: {en:?}"
        );
        let ja = rows_in(Lang::Ja);
        assert!(
            ja.contains(&format!("  {}◀ 日本語 ▶", lab(T_LANG, Lang::Ja))),
            "{ja:?}"
        );
        assert!(ja.contains(&format!("> {}", T_RANDOM.ja)), "{ja:?}");
        assert!(ja.contains(&format!("  {}", T_ROOM.ja)), "{ja:?}");
        assert_ne!(en, ja);
    }

    #[test]
    fn the_language_row_flips_the_language_and_asks_to_remember_it_once() {
        let mut d = Driver::new();
        d.cursor_to(Item::Lang);
        assert_eq!(d.m.lang(), Lang::Ja);
        d.tap(RIGHT);
        assert_eq!(d.cmds, vec![Cmd::Lang(Lang::En)], "1 回押して 1 回");
        assert_eq!(d.m.lang(), Lang::En);
        let t = d.text();
        assert!(
            t.contains(&format!("> {}◀ English ▶", lab8(T_LANG, Lang::En))),
            "{t:?}"
        );
        assert!(
            t.contains(&T_KEYS.en.to_string()),
            "その tick から英語: {t:?}"
        );
        d.tap(LEFT);
        assert_eq!(d.cmds, vec![Cmd::Lang(Lang::En), Cmd::Lang(Lang::Ja)]);
        assert_eq!(d.m.lang(), Lang::Ja);
        let t = d.text();
        assert!(
            t.contains(&format!("> {}◀ 日本語 ▶", lab8(T_LANG, Lang::Ja))),
            "{t:?}"
        );
        // 押しっぱなしでは繰り返さない（押した瞬間だけ）。
        let mut m = Menu::new(ini());
        m.open(0);
        let mut held = 0;
        for _ in 0..5 {
            held += usize::from(m.tick(&input(DOWN, quiet(), Conn::Waiting)).cmd.is_some());
        }
        assert_eq!(held, 0);
        // 他の行の ← → は言語に触らない。
        let mut d = Driver::new();
        d.cursor_to(Item::Delay);
        d.tap(RIGHT);
        assert_eq!(d.m.lang(), Lang::Ja);
        assert!(
            d.cmds.iter().all(|c| !matches!(c, Cmd::Lang(_))),
            "{:?}",
            d.cmds
        );
    }

    #[test]
    fn every_text_has_an_english_that_is_not_a_leftover_japanese() {
        // 日本語に残る語: ゲームの項目の名前（訳さない）と言語の行の自分の名前。
        let allowed = ["妖怪", "対", "日本語"];
        let mut empty_ja = Vec::new();
        for tx in TEXTS {
            if tx.ja.is_empty() {
                empty_ja.push(tx.en);
            }
            assert!(!tx.en.is_empty(), "英語が空: {tx:?}");
            let mut rest = tx.en.to_string();
            for a in allowed {
                rest = rest.replace(a, "");
            }
            assert!(
                !rest.chars().any(is_japanese),
                "英語に日本語が残っている: {:?}",
                tx.en
            );
        }
        // 日本語が空なのは、語順の違いで英語にだけ先頭の文字がある2つだけ。
        assert_eq!(
            empty_ja,
            [T_ROOM_BUSY_NEXT_OPEN.en, T_SPECTATE_GAVE_UP_OPEN.en]
        );
        let same: Vec<_> = TEXTS
            .iter()
            .filter(|t| t.ja == t.en && t.ja.chars().any(is_japanese))
            .collect();
        assert_eq!(
            same.len(),
            1,
            "同じ文字が両方にある日本語の文は言語の行の値だけ: {same:?}"
        );
    }

    fn event_strings(lang: Lang, note: &Note) -> Vec<String> {
        let mut out = [LineBuf::new(); STATUS_ROWS];
        let mut warn = [false; STATUS_ROWS];
        let n = event_lines(note, lang, &mut out, &mut warn);
        out[..n].iter().map(|l| l.as_str().to_string()).collect()
    }

    #[test]
    fn english_sentences_put_names_and_numbers_in_english_order() {
        let en = |ev: Event, f: &dyn Fn(&mut Note)| {
            let mut n = room_note(CodeState::Idle, ev);
            n.name = sanitize_name(b"Bob", |_| true);
            f(&mut n);
            event_strings(Lang::En, &n)
        };
        assert_eq!(
            en(Event::RoomPeer, &|_| {}),
            [
                "Opponent \"Bob\" joined the room.",
                "Connecting. Please wait."
            ]
        );
        assert_eq!(
            en(Event::ReplyMade, &|n| n.paste_len = 7),
            [
                "Pasted code: 7 chars",
                "Read the code from \"Bob\".",
                "Copied the reply code. Send it to your opponent."
            ]
        );
        assert_eq!(
            en(Event::PeerRead, &|n| n.paste_len = 7)[1],
            "Read the code from \"Bob\" (reply)."
        );
        assert_eq!(
            en(Event::RoomBusy, &|n| n.retry_secs = 5),
            [
                "The server is busy.",
                "Wait about 5 seconds, then choose \"Room match\" again."
            ]
        );
        assert_eq!(
            en(Event::SpectateGaveUp, &|_| {}),
            [
                "No player came to the room in 30 min.",
                "Check the room name and choose \"Room match\" under Watch again."
            ]
        );
        assert_eq!(
            en(Event::RoomNameBad, &|n| n.room_why = RoomNameWhy::Long)[0],
            format!(
                "The room name is too long (max {} chars).",
                crate::room::ROOM_NAME_MAX
            )
        );
        assert_eq!(
            en(Event::GaveUp, &|_| {})[0],
            "Stopped waiting (waited 30:00)."
        );
        assert_eq!(
            en(Event::Expired, &|n| n.paste_len = 3)[1],
            "The opponent's code has expired (30 min)."
        );
        let mut line = LineBuf::new();
        connected_line(
            &mut line,
            Lang::En,
            Seat::P1,
            true,
            Some((Mode::Rollback, 2)),
        );
        assert_eq!(
            line.as_str(),
            "Connected. You are 1P (host). (rollback, delay 2)"
        );
        connected_line(&mut line, Lang::En, Seat::P2, false, Some((Mode::Delay, 1)));
        assert_eq!(
            line.as_str(),
            "Connected. You are 2P. (delay mode, delay 1)"
        );
        found_line(&mut line, Lang::En, false, 599);
        assert_eq!(line.as_str(), "Opponent found (closes in 9:59)");
        other_build_line(&mut line, Lang::En, 404_000 << 8, 0);
        assert!(line.as_str().ends_with(", them dev)."), "{}", line.as_str());
        // ビルド番号が同じで識別だけ違うときは日時を並べない。
        other_build_line(&mut line, Lang::En, 404_000 << 8, (404_000 << 8) | 1);
        assert_eq!(line.as_str(), "Your files differ from the opponent's.");
        other_build_line(
            &mut line,
            Lang::Ja,
            (404_000 << 8) | 0x6a,
            (404_000 << 8) | 0xf5,
        );
        assert_eq!(line.as_str(), "相手とファイルの中身が違います。");
        assert_eq!(
            other_build_text((404_000 << 8) | 0x6a, (404_000 << 8) | 0xf5),
            "相手とファイルの中身が違います。相手と同じzipのHiganRToolを使ってください。"
        );
        other_build_line(&mut line, Lang::Ja, 404_000 << 8, 404_001 << 8);
        assert!(
            line.as_str()
                .starts_with("相手とバージョンが違います（自分 "),
            "{}",
            line.as_str()
        );
        hud_line(
            &mut line,
            Lang::En,
            &HudView {
                latency: Some(2),
                format: Some(Mode::Delay),
                delay_only: true,
                ..HudView::default()
            },
        );
        assert_eq!(line.as_str(), "delay only, Delay 2F  ping -");
    }

    #[test]
    fn corner_lines_fit_the_screen_in_both_languages() {
        let game = game_font_spec("");
        let plain = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        let limit = 640 - 2 * 6;
        let menu_limit = 640
            - 2 * crate::ui_layout::SCREEN_MARGIN
            - 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
        let mut checked = 0u32;
        let conns = [
            Conn::Waiting,
            Conn::Ended,
            Conn::Finished,
            Conn::Connected {
                seat: Seat::P2,
                host: true,
                shape: Some((Mode::Rollback, 8)),
                watch_off: false,
            },
            Conn::Connected {
                seat: Seat::P2,
                host: true,
                shape: Some((Mode::Delay, 8)),
                watch_off: false,
            },
            Conn::Found {
                seat: Seat::P2,
                shape: None,
                ready: true,
                left_secs: 599,
            },
            Conn::Found {
                seat: Seat::P1,
                shape: None,
                ready: false,
                left_secs: 599,
            },
            Conn::Unmatched(NoMatch::TimedOut),
            Conn::Unmatched(NoMatch::PeerHasNoGate),
            Conn::Unmatched(NoMatch::PeerLeft),
            Conn::OtherVersion { theirs: 255 },
            Conn::OtherBuild {
                theirs: 404_000 << 8,
            },
            Conn::OtherBuild { theirs: 0 },
            Conn::Desynced,
        ];
        for lang in Lang::ALL {
            // 配布するバージョンでは自分も相手も日付と時刻（20261008-2100の形）で出るので、いちばん長い組み合わせを直接測る。
            let mut line = LineBuf::new();
            for (mine, theirs) in [
                (404_000 << 8, 405_000 << 8),
                (404_000 << 8, (404_000 << 8) | 1),
                (404_000 << 8, 0),
                (0, 404_000 << 8),
            ] {
                other_build_line(&mut line, lang, mine, theirs);
                let w = crate::ui_layout::text_width(&game, line.as_str());
                assert!(
                    w <= limit,
                    "{lang:?}: 「{}」{w} 画素 > {limit}",
                    line.as_str()
                );
            }
            for conn in conns {
                for (ev, st) in EVENTS.into_iter().flat_map(|e| ALL_STATES.map(|s| (e, s))) {
                    let mut note = made_note();
                    note.event = ev;
                    note.state = st;
                    note.name = sanitize_name(&[b'W'; 32], |_| true);
                    note.room = sanitize_room(&"W".repeat(40), |_| true);
                    note.retry_secs = u16::MAX;
                    note.since = 1_000_000 - 86_399;
                    let mut out = [LineBuf::new(); 2];
                    let mut sty = [RowStyle::Normal; 2];
                    let n = corner_lines(conn, &note, 1_000_000, None, lang, &mut out, &mut sty);
                    let mut m = Menu::new(ini()).with_lang(lang);
                    m.open(0);
                    let mut rows = MenuRows::new();
                    m.render(conn, &note, 1_000_000, &mut rows);
                    for l in &rows.lines[..rows.len] {
                        // 行のバッファ（`LINE_BYTES`）で黙って切れていない（切れるのは満杯のときだけ）。
                        assert!(
                            l.as_str().len() + 4 <= LINE_BYTES,
                            "{lang:?}: 「{}」",
                            l.as_str()
                        );
                        let w = crate::ui_layout::text_width(&game, l.as_str());
                        assert!(
                            w <= menu_limit,
                            "{lang:?} {conn:?} {ev:?}: メニューの「{}」{w} 画素 > {menu_limit}",
                            l.as_str()
                        );
                        checked += 1;
                    }
                    let band = corner_is_band(conn, &note, None);
                    for l in &out[..n] {
                        let s = l.as_str();
                        assert!(s.len() + 4 <= LINE_BYTES, "{lang:?}: 「{s}」");
                        if band {
                            let w = crate::ui_layout::text_width_plain(&plain, s);
                            assert!(
                                w <= crate::ui_layout::HUD_TEXT_MAX_W,
                                "{lang:?} 帯の行「{s}」{w} 画素"
                            );
                        } else {
                            let w = crate::ui_layout::text_width(&game, s);
                            assert!(
                                w <= limit,
                                "{lang:?} {conn:?} {ev:?}: 「{s}」{w} 画素 > {limit}"
                            );
                        }
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 2_000, "見た行 {checked}");
    }

    #[test]
    fn the_name_is_never_cut_shorter_than_a_room_name_in_either_language() {
        for lang in Lang::ALL {
            assert!(room_band_cells(lang) >= ROOM_UNITS as u32, "{lang:?}");
            assert!(spectate_band_cells(lang) >= ROOM_UNITS as u32, "{lang:?}");
        }
        assert_eq!(room_band_cells(Lang::Ja), 16);
        assert_eq!(spectate_band_cells(Lang::Ja), 20);
        assert_eq!(spectate_band_cells(Lang::En), 19);
        for (i, t) in [("a", 1), ("あ", 2), ("Room ", 5), (" で待機中", 9)] {
            assert_eq!(cells_of(i), t, "{i}");
        }
    }

    /// 名前に打てる`@`がGDIの文字の表にもゲームの文字の表にも入っているので、入力の画面の行が`?`にならずに収まる。
    #[test]
    fn the_at_sign_is_drawn_in_both_glyph_tables() {
        let plain = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        let game = game_font_spec("");
        assert!(plain.slot_of('@').is_some());
        assert!(game.slot_of('@').is_some() && game.game_glyph('@').is_some());
        for spec in [&plain, &game] {
            assert_eq!(
                crate::ui_layout::text_width(spec, "a@b"),
                crate::ui_layout::text_width(spec, "aab"),
                "@ が別の幅で描かれる"
            );
        }
        let mut d = Driver::open_room_input();
        d.tick_text(0, "a@b");
        assert_eq!(d.input_line(), "ルーム名: a@b|");
    }

    /// 値の始まりのx（画素）: 「◀」のある行は◀の手前までの幅。名前の行は`value`の手前までの幅。
    fn value_x(spec: &AtlasSpec, row: &str, value: &str) -> Option<u32> {
        let at = row.find('◀').or_else(|| row.find(value))?;
        Some(crate::ui_layout::text_width(spec, &row[..at]))
    }

    #[test]
    fn values_start_at_the_same_x_within_a_heading() {
        let plain = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        let game = game_font_spec("");
        let mut measured = 0;
        for lang in Lang::ALL {
            let mut d = full_menu_driver();
            d.m.lang = lang;
            d.cursor_to(Item::Name);
            let t = d.text();
            let from = t
                .iter()
                .position(|l| l == T_GROUP_SETTINGS.get(lang))
                .unwrap();
            let rows: Vec<&String> = t[from + 1..].iter().take_while(|l| !l.is_empty()).collect();
            assert_eq!(rows.len(), 5, "{lang:?}: {t:?}");
            for spec in [&plain, &game] {
                let xs: Vec<u32> = rows
                    .iter()
                    .map(|r| value_x(spec, r, "Alice").unwrap())
                    .collect();
                measured += xs.len();
                assert!(
                    xs.iter().all(|&x| x == xs[0]),
                    "{lang:?}: 値の始まりが揃わない {xs:?} {rows:?}"
                );
            }
        }
        assert_eq!(measured, 20);
    }

    #[test]
    fn items_without_a_heading_are_set_apart_by_one_blank_row_only_when_something_is_above() {
        let blank_before = |d: &Driver, item: &str| {
            let t = d.text();
            let at = t
                .iter()
                .position(|l| l.trim_start_matches(['>', ' ']).starts_with(item))
                .unwrap();
            (at > 0).then(|| t[at - 1].is_empty())
        };
        let d = full_menu_driver();
        assert_eq!(blank_before(&d, T_GROUP_SETTINGS.ja), Some(true));
        assert_eq!(
            blank_before(&d, T_BACK.ja),
            Some(false),
            "設定ともどるの間には空行を置かない"
        );
        let mut d = full_menu_driver();
        d.note.state = CodeState::RoomWaiting;
        assert_eq!(blank_before(&d, T_GROUP_SETTINGS.ja), Some(true));
        assert_eq!(
            blank_before(&d, T_CANCEL.ja),
            Some(false),
            "設定とやめるの間には空行を置かない"
        );
        assert_eq!(
            blank_before(&d, T_BACK.ja),
            Some(false),
            "やめるともどるの間には空行を置かない"
        );
        let mut d = full_menu_driver();
        d.conn = connected();
        assert_eq!(blank_before(&d, T_BACK.ja), None, "もどるだけの形");
        let mut d = full_menu_driver();
        d.note = spectate_note(CodeState::SpectateWaiting, Event::RoomWaiting);
        assert_eq!(blank_before(&d, T_SPECTATE_CANCEL.ja), None);
        let mut d = full_menu_driver();
        d.note = spectate_note(CodeState::SpectateIdle, Event::None);
        assert_eq!(blank_before(&d, T_BACK.ja), Some(true));
    }

    #[test]
    fn the_menu_opens_on_random_match_right_under_the_play_heading() {
        let mut d = full_menu_driver();
        let t = d.text();
        assert_eq!(t[0], T_GROUP_PLAY.ja, "先頭は対戦の見出し");
        assert_eq!(t[1], format!("> {}", T_RANDOM.ja), "開いたときのカーソル");
        let r = d.rows();
        assert_eq!(r.styles[0], RowStyle::Title);
        assert_eq!(r.styles[1], RowStyle::Selected);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::Random], "ランダムマッチを決めた指示");
        assert!(!d.m.wants_text(), "ランダムマッチはルーム名を打たない");
        assert!(d.m.is_active());
        d.tap(DOWN);
        d.tap(DOWN);
        let t = d.text();
        assert!(t[3].starts_with(&format!("> {}", T_ROOM_NAME.ja)), "{t:?}");
        d.tap(Z);
        assert!(d.m.wants_text());
        assert_eq!(d.m.edit_for, EditFor::RoomSet);
        let mut d = Driver::new();
        assert_eq!(
            d.text()[1],
            format!("> {}", T_CREATE.ja),
            "ルームサーバー無し"
        );
        d.m.open(0);
        d.tap(UP);
        assert_eq!(d.m.cursor, d.m.items(d.conn, d.note.state).1 - 1);
    }

    /// 待機中の印が付いた行（項目の名前の後ろに印が続く行）の項目の名前。
    fn rows_with_waiting_mark(d: &Driver, lang: Lang) -> Vec<String> {
        d.text()
            .into_iter()
            .filter(|l| {
                (l.starts_with("> ") || l.starts_with("  ")) && l.contains(T_WAITING_MARK.get(lang))
            })
            .collect()
    }

    #[test]
    fn the_waiting_mark_sits_on_the_row_that_started_the_wait_with_the_corner_clock() {
        // (状態, ランダムの印, 印の付く行)。時計は待った時間（552秒 = 9:12）で左上の行と同じ値。
        for (state, random, row) in [
            (CodeState::RoomJoining, true, T_RANDOM),
            (CodeState::RoomWaiting, true, T_RANDOM),
            (CodeState::RoomLinking, true, T_RANDOM),
            (CodeState::RoomJoining, false, T_ROOM),
            (CodeState::RoomWaiting, false, T_ROOM),
            (CodeState::RoomLinking, false, T_ROOM),
            (CodeState::Offered, false, T_CREATE),
            (CodeState::Linking, false, T_CREATE),
            (CodeState::Replied, false, T_PASTE),
        ] {
            for lang in Lang::ALL {
                let mut d = full_menu_driver();
                d.m = d.m.with_lang(lang);
                d.note = room_note(state, Event::None);
                d.note.random = random;
                let got: Vec<String> = rows_with_waiting_mark(&d, lang)
                    .iter()
                    .map(|l| l.trim_start_matches(['>', ' ']).to_string())
                    .collect();
                let want = format!("{}{}9:12", row.get(lang), T_WAITING_MARK.get(lang));
                assert_eq!(got, [want], "{state:?} {random} {lang:?}");
            }
        }
        // 待っていない・観戦の待ち・接続した後は、どの行にも付かない。
        for state in [
            CodeState::Idle,
            CodeState::SpectateJoining,
            CodeState::SpectateWaiting,
            CodeState::SpectateLinking,
            CodeState::SpectateIdle,
        ] {
            let mut d = full_menu_driver();
            d.note = room_note(state, Event::None);
            assert_eq!(rows_with_waiting_mark(&d, Lang::Ja), Vec::<String>::new());
        }
        let mut d = full_menu_driver();
        d.note = room_note(CodeState::RoomWaiting, Event::None);
        d.conn = connected();
        assert_eq!(rows_with_waiting_mark(&d, Lang::Ja), Vec::<String>::new());
        // 日本語の見本。
        let mut d = full_menu_driver();
        d.note = room_note(CodeState::Offered, Event::None);
        assert!(
            d.text()
                .contains(&"  対戦コード作成  待機中 9:12".to_string()),
            "{:?}",
            d.text()
        );
    }

    #[test]
    fn waiting_hides_the_watch_rows_and_the_paste_row_turns_into_the_reply_row_while_offered() {
        for state in [
            CodeState::RoomWaiting,
            CodeState::Offered,
            CodeState::Linking,
        ] {
            let mut d = full_menu_driver();
            d.note = room_note(state, Event::None);
            let t = d.text();
            assert!(
                !t.contains(&T_GROUP_WATCH.ja.to_string()),
                "{state:?}: {t:?}"
            );
            assert_eq!(
                t.iter()
                    .filter(|l| l.starts_with("  ") && l.trim_start().starts_with(T_ROOM.ja))
                    .count(),
                1,
                "{state:?}: 観戦のルームマッチが待ちの間に出た: {t:?}"
            );
        }
        for (state, reply) in [
            (CodeState::Idle, false),
            (CodeState::Offered, true),
            (CodeState::Linking, true),
            (CodeState::Replied, false),
        ] {
            let mut d = full_menu_driver();
            d.note = room_note(state, Event::None);
            let t = d.text();
            assert_eq!(
                t.contains(&format!("  {}", T_PASTE_REPLY.ja)),
                reply,
                "{state:?}: {t:?}"
            );
            assert_eq!(
                t.iter().any(|l| l.trim_start().starts_with(T_PASTE.ja)),
                !reply,
                "{state:?}: {t:?}"
            );
        }
    }

    #[test]
    fn a_closed_menu_opens_on_random_match_again_after_the_cursor_moved() {
        let mut d = full_menu_driver();
        d.cursor_to(Item::Lang);
        d.tap(ESC);
        assert!(
            d.m.is_active(),
            "設定の画面のキャンセルは入口のメニューへ戻る"
        );
        d.tap(ESC);
        d.idle(3);
        assert!(!d.m.is_active());
        d.m.open(0);
        let t = d.text();
        assert_eq!(t[1], format!("> {}", T_RANDOM.ja), "{t:?}");
    }

    /// 開いた直後のカーソルが指す項目。
    fn landing(d: &Driver) -> Item {
        let (v, n) = d.m.items(d.conn, d.note.state);
        v[d.m.settled_cursor(&(v, n))]
    }

    #[test]
    fn a_reopened_menu_puts_the_cursor_on_the_link_item_decided_last() {
        for item in [
            Item::Random,
            Item::Room,
            Item::SpectateRandom,
            Item::Spectate,
            Item::Create,
            Item::Paste,
            Item::SpectateCode,
            Item::LanHost,
            Item::LanClient,
            Item::LanWatch,
        ] {
            let mut d = full_menu_driver();
            d.cursor_to(item);
            d.tap(Z);
            // 接続が終わった後の戻り道と同じ閉じ方。
            d.m.reset();
            d.m.open(0);
            assert_eq!(landing(&d), item);
        }
    }

    #[test]
    fn deciding_an_item_that_starts_no_link_does_not_move_where_the_menu_opens() {
        for item in [Item::RoomName, Item::Settings, Item::Back] {
            let mut d = full_menu_driver();
            d.cursor_to(item);
            d.tap(Z);
            d.m.reset();
            d.m.open(0);
            assert_eq!(landing(&d), Item::Random, "{item:?}");
            // 接続の項目を決定した後も、ほかの項目の決定では変わらない。
            d.cursor_to(Item::Room);
            d.tap(Z);
            d.m.reset();
            d.m.open(0);
            d.cursor_to(item);
            d.tap(Z);
            d.m.reset();
            d.m.open(0);
            assert_eq!(landing(&d), Item::Room, "{item:?}");
        }
    }

    #[test]
    fn a_reopened_menu_opens_on_the_top_when_the_item_decided_last_is_not_listed() {
        let mut d = full_menu_driver();
        d.cursor_to(Item::SpectateRandom);
        d.tap(Z);
        d.m.reset();
        // 待機中は観戦の項目が並ばない。
        d.note.state = CodeState::Offered;
        d.m.open(0);
        assert_eq!(landing(&d), Item::Random);
        let mut d = full_menu_driver();
        d.cursor_to(Item::Room);
        d.tap(Z);
        d.m.reset();
        d.m.open(0);
        d.cursor_to(Item::Settings);
        d.tap(Z);
        assert_eq!(landing(&d), Item::Name, "設定の画面は先頭から");
    }

    #[test]
    fn the_cursor_stays_on_the_same_item_when_the_room_name_row_comes_and_goes() {
        // 待ちの間も残る項目はルーム名・観戦・名前・サイドの行が出入りしても同じ項目に残る。
        for start in [
            Item::Random,
            Item::Room,
            Item::Create,
            Item::Paste,
            Item::Format,
            Item::Delay,
            Item::Lang,
            Item::Back,
        ] {
            let mut d = full_menu_driver();
            d.cursor_to(start);
            let at = |d: &Driver| {
                let (v, n) = d.m.items(d.conn, d.note.state);
                v[d.m.settled_cursor(&(v, n))]
            };
            assert_eq!(at(&d), start);
            d.note.state = CodeState::Offered;
            d.tap(0);
            assert_eq!(at(&d), start, "{start:?}: 行が消えても同じ項目");
            d.note.state = CodeState::Idle;
            d.tap(0);
            assert_eq!(at(&d), start, "{start:?}: 行が戻っても同じ項目");
        }
    }

    #[test]
    fn random_match_items_are_shown_with_the_room_server_only_and_chosen_while_waiting() {
        for st in [
            CodeState::RoomJoining,
            CodeState::RoomWaiting,
            CodeState::RoomLinking,
        ] {
            let mut d = full_menu_driver();
            d.note.state = st;
            d.note.random = true;
            let t = d.text();
            assert!(t.iter().any(|l| l.contains(T_RANDOM.ja)), "{st:?}: {t:?}");
            d.cursor_to(Item::Random);
            d.tap(Z);
            assert_eq!(d.cmds, vec![Cmd::Random], "{st:?}");
        }
        let mut m = Menu::new(ini());
        m.open(0);
        let t = texts_of(&m, &quiet());
        assert!(!t.iter().any(|l| l.contains(T_RANDOM.ja)), "{t:?}");
        let mut d = Driver::new();
        d.tap(Z);
        assert_eq!(
            d.cmds,
            vec![Cmd::Create],
            "ルームサーバー無しの先頭はコード作成"
        );
    }

    #[test]
    fn the_random_waiting_lines_never_show_a_room_name_and_name_the_random_match() {
        for lang in Lang::ALL {
            let mut note = room_note(CodeState::RoomWaiting, Event::RoomWaiting);
            note.random = true;
            note.room = [0; ROOM_UNITS];
            note.since = 1_000_000 - 83;
            let mut out = [LineBuf::new(); 2];
            let mut st = [RowStyle::Normal; 2];
            let n = corner_lines(
                Conn::Waiting,
                &note,
                1_000_000,
                None,
                lang,
                &mut out,
                &mut st,
            );
            assert_eq!(n, 1);
            assert_eq!(
                out[0].as_str(),
                format!("{} 1:23", T_RANDOM_WAITING.get(lang))
            );
            assert!(corner_is_band(Conn::Waiting, &note, None));
            let mut rows = MenuRows::new();
            let mut m = Menu::new(ini()).with_room(RoomItem::On(RoomBuf::new()));
            m.lang = lang;
            m.open(0);
            m.render(Conn::Waiting, &note, 1_000_000, &mut rows);
            let t: Vec<&str> = rows.lines[..rows.len].iter().map(LineBuf::as_str).collect();
            assert!(
                t.contains(&format!("{} 1:23", T_RANDOM_WAITING.get(lang)).as_str()),
                "{t:?}"
            );
            assert!(t.contains(&T_NEXT_RANDOM_WAITING.get(lang)), "{t:?}");
            assert!(!t.contains(&T_NEXT_ROOM_WAITING.get(lang)), "{t:?}");
            // 同じ状態でルームの待機ならルーム名の行になる（randomの印だけが違いを作る）。
            note.random = false;
            note.room = sanitize_room("abc", |_| true);
            let room_line = corner_text(&note, lang);
            assert!(room_line.contains("abc"), "{room_line}");
            assert!(!room_line.contains(T_RANDOM_WAITING.get(lang)));
        }
    }

    fn corner_text(note: &Note, lang: Lang) -> String {
        let mut out = [LineBuf::new(); 2];
        let mut st = [RowStyle::Normal; 2];
        corner_lines(
            Conn::Waiting,
            note,
            1_000_000,
            None,
            lang,
            &mut out,
            &mut st,
        );
        out[0].as_str().to_string()
    }

    #[test]
    fn random_failures_say_to_choose_random_match_again_and_never_the_room_words() {
        for lang in Lang::ALL {
            for ev in [
                Event::RoomBusy,
                Event::RoomInUse,
                Event::RoomRefused,
                Event::RoomExpired,
                Event::RoomPeerLeft,
                Event::RoomBadCode,
            ] {
                let mut n = room_note(CodeState::Idle, ev);
                n.retry_secs = 45;
                n.random = false;
                let plain = event_strings(lang, &n);
                n.random = true;
                let random = event_strings(lang, &n);
                assert_eq!(plain.len(), 2, "{ev:?}");
                assert_eq!(random.len(), 2, "{ev:?}");
                assert_eq!(plain[0], random[0], "{ev:?}: 1 行目は同じ");
                assert_ne!(plain[1], random[1], "{ev:?}: 次にすることが替わる");
                assert!(random[1].contains(T_RANDOM.get(lang)), "{ev:?}: {random:?}");
                assert!(
                    !random[1].contains("「ルームマッチ」"),
                    "{ev:?}: {random:?}"
                );
                if ev == Event::RoomBusy {
                    assert!(random[1].contains("45"), "{random:?}");
                }
            }
            let mut n = room_note(CodeState::RoomLinking, Event::RoomPeer);
            n.name = sanitize_name(b"Bob", |_| true);
            n.random = true;
            let peer = event_strings(lang, &n);
            assert!(
                peer[0].contains("Bob") && peer[0].contains("Bob"),
                "{peer:?}"
            );
            assert!(!peer[0].contains(T_ROOM_PEER_CLOSE.get(lang)), "{peer:?}");
            let want = match lang {
                Lang::Ja => "相手が見つかりました「Bob」",
                Lang::En => "Opponent found: \"Bob\"",
            };
            assert_eq!(peer[0], want);
            assert_eq!(corner_text(&n, lang), T_RANDOM_LINKING.get(lang));
            n.random = false;
            assert_eq!(corner_text(&n, lang), T_ROOM_LINKING.get(lang));
        }
    }

    #[test]
    fn the_random_flag_round_trips_through_the_note_box_and_is_off_by_default() {
        assert!(!Note::default().random);
        let mut n = Note {
            random: true,
            event: Event::RoomWaiting,
            state: CodeState::RoomWaiting,
            peer_ver: 200,
            ..Note::default()
        };
        assert_eq!(Note::from_words(&n.to_words()), n);
        n.random = false;
        assert!(!Note::from_words(&n.to_words()).random);
    }

    // ---------------- 観戦の「ランダムマッチ」の一覧の画面 ----------------

    fn wrow(i: u8, p1: &str, p2: &str, watchers: u8, cap: u8) -> WatchRow {
        WatchRow {
            hash: [i; 8],
            p1: crate::watch_list::WatchName::parse(p1).unwrap(),
            p2: crate::watch_list::WatchName::parse(p2).unwrap(),
            mode: Mode::Rollback,
            delay: 1,
            watchers,
            cap,
        }
    }

    fn snap(status: ListStatus, rows: &[WatchRow]) -> Box<WatchSnapshot> {
        let mut s = Box::new(WatchSnapshot::EMPTY);
        s.set(status, rows);
        s
    }

    /// 観戦の「ランダムマッチ」を決定して一覧の画面を開いた状態。
    struct ListDriver {
        m: Menu,
        w: Box<WatchSnapshot>,
        cmds: Vec<Cmd>,
        conn: Conn,
    }

    impl ListDriver {
        fn with(lang: Lang, w: Box<WatchSnapshot>) -> ListDriver {
            let mut m = Menu::new(ini())
                .with_room(RoomItem::On(RoomBuf::new()))
                .with_lang(lang);
            m.open(0);
            let mut d = ListDriver {
                m,
                w,
                cmds: Vec::new(),
                conn: Conn::Waiting,
            };
            // 対戦の3項目（ランダムマッチ・ルームマッチ・ルーム名）の下が観戦のランダムマッチ。
            for _ in 0..3 {
                d.tap(DOWN);
            }
            d.tap(Z);
            assert!(d.m.wants_watch_list(), "一覧の画面が開かない");
            d
        }

        fn new(rows: &[WatchRow]) -> ListDriver {
            ListDriver::with(Lang::Ja, snap(ListStatus::Ready, rows))
        }

        fn tap(&mut self, key: u16) -> TickOut {
            let down = self.m.tick_with(
                &input(key, quiet(), self.conn),
                &self.w,
                &LobbySnapshot::EMPTY,
            );
            self.cmds.extend(down.cmd);
            let up = self.m.tick_with(
                &input(0, quiet(), self.conn),
                &self.w,
                &LobbySnapshot::EMPTY,
            );
            self.cmds.extend(up.cmd);
            down
        }

        fn rows(&self) -> MenuRows {
            let mut r = MenuRows::new();
            self.m.render_with(
                self.conn,
                &quiet(),
                1_000_000,
                &mut r,
                &self.w,
                &LobbySnapshot::EMPTY,
            );
            r
        }

        fn text(&self) -> Vec<String> {
            let r = self.rows();
            r.lines[..r.len]
                .iter()
                .map(|l| l.as_str().to_string())
                .collect()
        }

        fn marked(&self) -> Vec<String> {
            self.text()
                .into_iter()
                .filter(|l| l.starts_with("> "))
                .collect()
        }
    }

    fn row_line(r: &WatchRow) -> String {
        let cut = |s: &str| s.chars().take(12).collect::<String>();
        format!(
            "{:<12} vs {:<12}  {:>5}",
            cut(r.p1.as_str()),
            cut(r.p2.as_str()),
            format!("{}/{}", r.watchers, r.cap)
        )
    }

    #[test]
    fn the_watch_random_item_opens_the_list_without_a_command_and_back_leaves_it() {
        let mut d = ListDriver::new(&[wrow(1, "Alice", "Bob", 3, 10)]);
        assert_eq!(d.cmds, vec![], "一覧を開くだけでは指示を出さない");
        assert!(d.m.is_active() && d.m.is_open() && !d.m.wants_text());
        let t = d.text();
        assert_eq!(
            t[0],
            format!("{}{}{}", T_SPECTATE.ja, T_WATCH_DASH.ja, T_RANDOM.ja)
        );
        assert_eq!(*t.last().unwrap(), T_KEYS_WATCH.ja);
        // キャンセルで元のメニューへ（閉じない。観戦のランダムマッチの項目にカーソルが残る）。
        d.tap(X);
        assert!(!d.m.wants_watch_list() && d.m.is_active());
        assert_eq!(d.cmds, vec![]);
        let mut rows = MenuRows::new();
        d.m.render(Conn::Waiting, &quiet(), 0, &mut rows);
        let t: Vec<&str> = rows.lines[..rows.len].iter().map(LineBuf::as_str).collect();
        assert!(t.contains(&format!("> {}", T_RANDOM.ja).as_str()), "{t:?}");
        // 「もどる」の項目を決定しても元のメニューへ。
        let mut d = ListDriver::new(&[]);
        assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
        d.tap(Z);
        assert!(!d.m.wants_watch_list() && d.m.is_active());
        assert_eq!(d.cmds, vec![]);
    }

    #[test]
    fn a_list_row_reads_names_versus_names_and_the_watcher_count() {
        let rows = [
            wrow(1, "Alice", "Bob", 3, 10),
            wrow(2, "Carol-12345678", "Dave", 0, 10),
            wrow(3, "Erin", "Frank", 10, 10),
        ];
        let d = ListDriver::new(&rows);
        let t = d.text();
        assert_eq!(t[1], format!("> {}", row_line(&rows[0])));
        // 名前のフィールドは12文字まで（越える分は切る）。
        assert_eq!(t[2], format!("  {}", row_line(&rows[1])));
        assert!(t[2].starts_with("  Carol-123456 vs Dave"), "{:?}", t[2]);
        assert_eq!(t[3], format!("  {}", row_line(&rows[2])));
        assert!(t[3].ends_with("10/10") && t[1].ends_with(" 3/10"), "{t:?}");
        let r = d.rows();
        assert_eq!(
            r.styles[1..4],
            [RowStyle::Selected, RowStyle::Normal, RowStyle::Hint],
            "満員の行は灰色"
        );
    }

    #[test]
    fn eight_rows_show_and_the_rest_scroll_with_more_lines_above_and_below() {
        let rows: Vec<WatchRow> = (0..12)
            .map(|i| wrow(i + 1, &format!("P{i}"), &format!("Q{i}"), 0, 10))
            .collect();
        let mut d = ListDriver::new(&rows);
        let shown = |d: &ListDriver| -> Vec<String> {
            d.text()
                .into_iter()
                .filter(|l| l.contains(" vs "))
                .map(|l| l[2..].split_whitespace().next().unwrap().to_string())
                .collect()
        };
        assert_eq!(shown(&d), ["P0", "P1", "P2", "P3", "P4", "P5", "P6", "P7"]);
        let t = d.text();
        assert_eq!(
            t[0],
            format!("{}{}{}", T_SPECTATE.ja, T_WATCH_DASH.ja, T_RANDOM.ja)
        );
        assert_eq!(t[1], "", "先頭では上の行は空");
        assert_eq!(t[10], "  ▼ ほか 4 件", "{t:?}");
        let len_top = d.rows().len;
        // 8行目を越えて下へ: 先頭が送られ、上に ▲ が出る。
        for _ in 0..8 {
            d.tap(DOWN);
        }
        assert_eq!(shown(&d), ["P1", "P2", "P3", "P4", "P5", "P6", "P7", "P8"]);
        let t = d.text();
        assert_eq!(t[1], "  ▲ ほか 1 件");
        assert_eq!(t[10], "  ▼ ほか 3 件");
        assert_eq!(
            d.rows().len,
            len_top,
            "スクロールしても行数（枠の高さ）が変わらない"
        );
        // 一番下まで進むと「もどる」。最後の行が見える。
        for _ in 0..4 {
            d.tap(DOWN);
        }
        assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
        assert_eq!(shown(&d)[7], "P11");
        let t = d.text();
        assert_eq!(t[1], "  ▲ ほか 4 件");
        assert_eq!(t[10], "");
        // 「もどる」から下へ進むと先頭へ折り返し、先頭から上へ進むと「もどる」へ戻る。
        d.tap(DOWN);
        assert_eq!(d.marked(), [format!("> {}", row_line(&rows[0]))]);
        assert_eq!(shown(&d)[0], "P0");
        d.tap(UP);
        assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
        // 8行以下なら「ほか」の行は出ない。
        let d = ListDriver::new(&rows[..8]);
        let t = d.text();
        assert!(!t.iter().any(|l| l.contains("ほか")), "{t:?}");
        assert_eq!(d.rows().len, len_top - 2);
    }

    #[test]
    fn deciding_a_row_sends_that_row_and_leaves_the_list() {
        let rows = [
            wrow(1, "Alice", "Bob", 3, 10),
            wrow(2, "Carol", "Dave", 0, 10),
        ];
        let mut d = ListDriver::new(&rows);
        d.tap(DOWN);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::SpectateListed(rows[1])]);
        assert!(!d.m.wants_watch_list() && d.m.is_active());
        let mut d = ListDriver::new(&rows);
        d.tap(Z);
        assert_eq!(
            d.cmds,
            vec![Cmd::SpectateListed(rows[0])],
            "最初に決めれば最初の行"
        );
    }

    #[test]
    fn full_rows_are_greyed_skipped_and_never_chosen() {
        let rows = [
            wrow(1, "Full-A", "Full-B", 10, 10),
            wrow(2, "Open-A", "Open-B", 9, 10),
            wrow(3, "Full-C", "Full-D", 1, 1),
            wrow(4, "Open-C", "Open-D", 0, 10),
        ];
        let mut d = ListDriver::new(&rows);
        assert_eq!(
            d.marked(),
            [format!("> {}", row_line(&rows[1]))],
            "最初は選べる最初の行"
        );
        d.tap(DOWN);
        assert_eq!(
            d.marked(),
            [format!("> {}", row_line(&rows[3]))],
            "満員の行を飛ばす"
        );
        d.tap(DOWN);
        assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
        d.tap(DOWN);
        assert_eq!(
            d.marked(),
            [format!("> {}", row_line(&rows[1]))],
            "折り返しでも満員の先頭を飛ばす"
        );
        d.tap(UP);
        assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
        d.tap(UP);
        assert_eq!(d.marked(), [format!("> {}", row_line(&rows[3]))]);
        d.tap(UP);
        assert_eq!(
            d.marked(),
            [format!("> {}", row_line(&rows[1]))],
            "満員の行を飛ばして戻る"
        );
        assert_eq!(d.cmds, vec![]);
        // 全部満員ならカーソルは「もどる」にあり、決定すると一覧を出るだけ。
        let all_full = [wrow(1, "A", "B", 10, 10), wrow(2, "C", "D", 5, 5)];
        let mut d = ListDriver::new(&all_full);
        assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
        d.tap(DOWN);
        assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)], "動ける所が無い");
        d.tap(Z);
        assert_eq!(d.cmds, vec![], "満員の行を観戦する指示が出た");
        assert!(!d.m.wants_watch_list());
    }

    #[test]
    fn a_row_that_fills_up_under_the_cursor_cannot_be_decided() {
        let rows = [
            wrow(1, "Alice", "Bob", 9, 10),
            wrow(2, "Carol", "Dave", 0, 10),
        ];
        let mut d = ListDriver::new(&rows);
        // 動かした後のカーソルは行を覚えており、その行が満員になっても動かない。
        d.tap(DOWN);
        d.tap(UP);
        assert_eq!(d.marked(), [format!("> {}", row_line(&rows[0]))]);
        let mut full = rows;
        full[0].watchers = 10;
        d.w.set(ListStatus::Ready, &full);
        assert_eq!(d.marked(), [format!("> {}", row_line(&full[0]))]);
        d.tap(Z);
        assert_eq!(d.cmds, vec![], "満員になった行を観戦する指示が出た");
        assert!(d.m.wants_watch_list(), "一覧を出てしまった");
        // 満員の行の上からも↓ で次の選べる行へ動ける。
        d.tap(DOWN);
        assert_eq!(d.marked(), [format!("> {}", row_line(&full[1]))]);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::SpectateListed(full[1])]);
    }

    #[test]
    fn the_cursor_keeps_its_row_when_the_list_changes_and_never_slides_onto_another() {
        let rows = [
            wrow(1, "Alice", "Bob", 0, 10),
            wrow(2, "Carol", "Dave", 0, 10),
            wrow(3, "Erin", "Frank", 0, 10),
        ];
        let mut d = ListDriver::new(&rows);
        d.tap(DOWN);
        d.tap(DOWN);
        assert_eq!(d.marked(), [format!("> {}", row_line(&rows[2]))]);
        // 上の行が消えてもカーソルは同じ行（行の番号が2 → 1に変わる）。
        d.w.set(ListStatus::Ready, &rows[1..]);
        assert_eq!(d.marked(), [format!("> {}", row_line(&rows[2]))]);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::SpectateListed(rows[2])]);
        // 行の入れ替わり（先頭に新しい行が割り込む）でも同じ。
        let mut d = ListDriver::new(&rows);
        d.tap(DOWN);
        let fresh = wrow(9, "New", "One", 0, 10);
        d.w.set(ListStatus::Ready, &[fresh, rows[0], rows[1], rows[2]]);
        assert_eq!(d.marked(), [format!("> {}", row_line(&rows[1]))]);
        // 選択中の行そのものが消えたら、別の行を指したままにせず選べる最初の行へ戻る（動きが見える）。
        d.w.set(ListStatus::Ready, &[fresh, rows[0], rows[2]]);
        assert_eq!(d.marked(), [format!("> {}", row_line(&fresh))]);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::SpectateListed(fresh)]);
        // 動かしていない間は最初に来た行ではなく「選べる最初の行」を指し続ける。
        let mut d = ListDriver::with(Lang::Ja, snap(ListStatus::Loading, &[]));
        assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
        d.w.set(ListStatus::Ready, &rows);
        assert_eq!(d.marked(), [format!("> {}", row_line(&rows[0]))]);
        // 「もどる」へ動かしたら一覧が変わっても「もどる」に留まる。
        d.tap(UP);
        assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
        d.w.set(ListStatus::Ready, &[fresh, rows[0]]);
        assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
    }

    #[test]
    fn an_empty_loading_and_failed_list_say_so_and_offer_only_back() {
        for (status, text, style) in [
            (ListStatus::Ready, T_WATCH_EMPTY, RowStyle::Hint),
            (ListStatus::Loading, T_WATCH_LOADING, RowStyle::Hint),
            (ListStatus::Failed, T_WATCH_FAILED, RowStyle::Warn),
        ] {
            for lang in Lang::ALL {
                let d = ListDriver::with(lang, snap(status, &[]));
                let t = d.text();
                assert_eq!(t[1], format!("  {}", text.get(lang)), "{status:?} {lang:?}");
                assert_eq!(d.rows().styles[1], style);
                assert_eq!(d.marked(), [format!("> {}", T_BACK.get(lang))]);
                assert_eq!(*t.last().unwrap(), T_KEYS_WATCH.get(lang));
            }
        }
        // 空の一覧で ↑↓ しても「もどる」のまま。決定すると出る。
        let mut d = ListDriver::new(&[]);
        d.tap(DOWN);
        d.tap(UP);
        assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
        d.tap(Z);
        assert!(!d.m.wants_watch_list());
        assert_eq!(d.cmds, vec![]);
    }

    #[test]
    fn the_english_list_screen_uses_the_english_texts() {
        let rows: Vec<WatchRow> = (0..10)
            .map(|i| wrow(i + 1, "Alice", "Bob", 1, 10))
            .collect();
        let d = ListDriver::with(Lang::En, snap(ListStatus::Ready, &rows));
        let t = d.text();
        assert_eq!(t[0], "Watch ─ Random match");
        assert!(t.contains(&"  ▼ 2 more".to_string()), "{t:?}");
        assert_eq!(
            *t.last().unwrap(),
            "↑↓ Move   Confirm: Watch   Cancel: Back"
        );
        assert!(d.marked()[0].starts_with("> Alice"));
        let e = ListDriver::with(Lang::En, snap(ListStatus::Ready, &[]));
        assert_eq!(e.text()[1], "  There are no random matches to watch");
    }

    #[test]
    fn the_list_screen_ends_when_the_link_is_made_and_a_hundred_rows_scroll_to_the_end() {
        let rows = [wrow(1, "Alice", "Bob", 0, 10)];
        let mut d = ListDriver::new(&rows);
        d.conn = connected();
        d.tap(Z);
        assert_eq!(d.cmds, vec![], "つながった後に観戦の指示が出た");
        assert!(!d.m.wants_watch_list());
        let many: Vec<WatchRow> = (0..100)
            .map(|i| wrow(i + 1, "Alice", "Bob", i % 10, 10))
            .collect();
        let mut d = ListDriver::new(&many);
        // 満員でない行を全部たどって「もどる」へ進む。
        // 観戦者数は0/10〜9/10を繰り返し、10行に1行は9/10。満員なのは「1/1」ではなく10/10だけ。
        let selectable = many.iter().filter(|r| !r.is_full()).count();
        for _ in 0..selectable {
            d.tap(DOWN);
            assert_eq!(d.marked().len(), 1);
        }
        assert_eq!(d.marked(), [format!("> {}", T_BACK.ja)]);
        d.tap(DOWN);
        assert_eq!(d.marked(), [format!("> {}", row_line(&many[0]))]);
    }

    #[test]
    fn every_list_screen_row_fits_the_box_and_the_screen() {
        let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        let game = game_font_spec("");
        let limit = 640
            - 2 * crate::ui_layout::SCREEN_MARGIN
            - 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
        let longest = "W".repeat(32);
        let rows: Vec<WatchRow> = (0..40)
            .map(|i| wrow(i + 1, &longest, &longest, 10, 10))
            .collect();
        let mut tallest = 0;
        for lang in Lang::ALL {
            for (status, list) in [
                (ListStatus::Ready, &rows[..]),
                (ListStatus::Ready, &rows[..3]),
                (ListStatus::Ready, &rows[..0]),
                (ListStatus::Loading, &rows[..0]),
                (ListStatus::Failed, &rows[..0]),
            ] {
                let mut d = ListDriver::with(lang, snap(status, list));
                for step in 0..6 {
                    let r = d.rows();
                    assert!(r.len <= MENU_ROWS);
                    tallest = tallest.max(crate::ui_layout::rows_height(&spec, &r.styles[..r.len]));
                    for l in &r.lines[..r.len] {
                        assert!(l.as_str().chars().count() <= crate::overlay::MAX_TEXT);
                        for s in [&spec, &game] {
                            let w = crate::ui_layout::text_width(s, l.as_str());
                            assert!(
                                w <= limit,
                                "{lang:?} {step}: {w} 画素 > {limit}: {}",
                                l.as_str()
                            );
                        }
                    }
                    d.tap(DOWN);
                }
            }
        }
        let h = tallest + 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
        assert!(
            h <= 480 - 2 * crate::ui_layout::SCREEN_MARGIN,
            "枠の高さ {h} 画素"
        );
    }

    // ---------------- ルーム名ごとの一覧の画面 ----------------

    use crate::lobby::{PlayRow, WaitRow};
    use crate::watch_list::WatchName;

    fn lroom(i: u8) -> LobbyRoom {
        LobbyRoom::parse(&format!("r.{:030x}", u128::from(i))).unwrap()
    }

    fn wait_row(i: u8, name: &str) -> LobbyRow {
        LobbyRow::Wait(WaitRow {
            name: WatchName::parse(name).unwrap(),
            room: lroom(i),
        })
    }

    fn play_row(i: u8, p1: &str, p2: &str, watchers: u8, cap: u8, watch: bool) -> LobbyRow {
        LobbyRow::Play(PlayRow {
            row: wrow(i, p1, p2, watchers, cap),
            watch,
        })
    }

    fn lsnap(status: ListStatus, rows: &[LobbyRow]) -> Box<LobbySnapshot> {
        let mut s = Box::new(LobbySnapshot::EMPTY);
        s.set(status, rows);
        s
    }

    fn abc() -> RoomBuf {
        RoomBuf::from_name("abc").unwrap()
    }

    /// 待機中の行の本文（名前を12枠に詰め、`T_LOBBY_WAITING`を35枠の右端へ寄せる）。
    fn wait_line(name: &str, lang: Lang) -> String {
        let st = T_LOBBY_WAITING.get(lang);
        let pad = 35 - 12 - cells_of(st) as usize;
        format!("{name:<12}{}{ALIGN_RIGHT}{st}", " ".repeat(pad))
    }

    /// 観戦を許可していないペアの行の本文（観戦者数の代わりに`T_LOBBY_NO_WATCH`）。
    fn nowatch_line(p1: &str, p2: &str, lang: Lang) -> String {
        format!("{p1:<12} vs {p2:<12} {}", T_LOBBY_NO_WATCH.get(lang))
    }

    /// ルーム名「abc」の「ルームマッチ」（対戦か観戦）を決定して一覧の画面を開いた状態。最初の一覧は読み込み中。
    struct LobbyDriver {
        m: Menu,
        l: Box<LobbySnapshot>,
        cmds: Vec<Cmd>,
        conn: Conn,
    }

    impl LobbyDriver {
        fn open(kind: LobbyKind, lang: Lang) -> LobbyDriver {
            let m = Menu::new(ini())
                .with_room(RoomItem::On(abc()))
                .with_lang(lang)
                .with_lobby(true);
            let mut d = LobbyDriver {
                m,
                l: lsnap(ListStatus::Loading, &[]),
                cmds: Vec::new(),
                conn: Conn::Waiting,
            };
            d.m.open(0);
            // 項目はランダムマッチ・ルームマッチ・ルーム名・観戦のランダムマッチ・観戦のルームマッチの順。
            let downs = if kind == LobbyKind::Play { 1 } else { 4 };
            for _ in 0..downs {
                d.tap(DOWN);
            }
            d.tap(Z);
            assert_eq!(
                d.m.wants_lobby(),
                Some((abc(), kind)),
                "一覧の画面が開かない"
            );
            assert_eq!(d.cmds, vec![], "一覧を待つ間は指示を出さない");
            d
        }

        /// 一覧を届けて1 tick進める。
        fn with(kind: LobbyKind, lang: Lang, rows: &[LobbyRow]) -> LobbyDriver {
            let mut d = LobbyDriver::open(kind, lang);
            d.feed(ListStatus::Ready, rows);
            d
        }

        fn feed(&mut self, status: ListStatus, rows: &[LobbyRow]) {
            self.l.set(status, rows);
            self.tap(0);
        }

        fn tap(&mut self, key: u16) {
            for w in [key, 0] {
                let out = self.m.tick_with(
                    &input(w, quiet(), self.conn),
                    &WatchSnapshot::EMPTY,
                    &self.l,
                );
                assert!(out.hold_game);
                self.cmds.extend(out.cmd);
            }
        }

        fn rows(&self) -> MenuRows {
            let mut r = MenuRows::new();
            self.m.render_with(
                self.conn,
                &quiet(),
                1_000_000,
                &mut r,
                &WatchSnapshot::EMPTY,
                &self.l,
            );
            r
        }

        fn text(&self) -> Vec<String> {
            let r = self.rows();
            r.lines[..r.len]
                .iter()
                .map(|l| l.as_str().to_string())
                .collect()
        }

        fn marked(&self) -> Vec<String> {
            self.text()
                .into_iter()
                .filter(|l| l.starts_with("> "))
                .collect()
        }

        fn at_back(&self) -> Vec<String> {
            vec![format!("> {}", T_BACK.ja)]
        }
    }

    #[test]
    fn a_play_lobby_with_an_empty_first_list_creates_without_showing_the_screen() {
        let mut d = LobbyDriver::open(LobbyKind::Play, Lang::Ja);
        let t = d.text();
        assert_eq!(t[0], format!("{}{}abc", T_ROOM.ja, T_WATCH_DASH.ja));
        assert_eq!(t[1], format!("  {}", T_WATCH_LOADING.ja));
        d.tap(0);
        assert_eq!(d.cmds, vec![], "一覧が届く前に作った");
        d.l.set(ListStatus::Ready, &[]);
        // このtickで作る。画面の行を作る前に抜けるので「対戦を募集する」の画面は出ない。
        let out =
            d.m.tick_with(&input(0, quiet(), d.conn), &WatchSnapshot::EMPTY, &d.l);
        assert_eq!(out.cmd, Some(Cmd::LobbyCreate(abc())));
        assert!(d.m.wants_lobby().is_none() && d.m.is_open() && d.m.is_active());
        d.tap(0);
        d.tap(0);
        assert_eq!(
            d.cmds,
            vec![],
            "作った後に一覧の画面が戻った・指示が重なった"
        );
        assert!(d.m.wants_lobby().is_none());
    }

    #[test]
    fn a_failed_or_loading_first_list_never_creates_and_offers_only_back() {
        for (status, text, style) in [
            (ListStatus::Loading, T_WATCH_LOADING, RowStyle::Hint),
            (ListStatus::Failed, T_WATCH_FAILED, RowStyle::Warn),
        ] {
            for kind in [LobbyKind::Play, LobbyKind::Watch] {
                for lang in Lang::ALL {
                    let mut d = LobbyDriver::open(kind, lang);
                    // 古い行が残っていても読み込み中・失敗の間は出さない。
                    d.feed(
                        status,
                        &[wait_row(1, "Alice"), play_row(2, "A", "B", 0, 10, true)],
                    );
                    let t = d.text();
                    assert_eq!(t[1], format!("  {}", text.get(lang)), "{status:?} {kind:?}");
                    assert_eq!(d.rows().styles[1], style);
                    assert_eq!(d.marked(), [format!("> {}", T_BACK.get(lang))]);
                    assert_eq!(t.len(), 6, "{t:?}");
                    assert_eq!(*t.last().unwrap(), T_KEYS_LOBBY_BACK.get(lang));
                    assert!(!t.iter().any(|l| l.contains(T_LOBBY_CREATE.get(lang))));
                    d.tap(Z);
                    assert_eq!(d.cmds, vec![]);
                    assert!(d.m.wants_lobby().is_none(), "もどるで出ない");
                }
            }
        }
    }

    /// ゲームの文字は英数字9画素・全角14画素なので空白で詰めただけでは「待機中」が観戦者数の右端より左で終わる。
    /// 「観戦不可」は列に収まらず空白1つで続ける行なので印を入れない（入れると右へ押し出される）。
    #[test]
    fn lobby_waiting_ends_where_the_watcher_count_ends() {
        let game = game_font_spec("");
        let plain = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        let rows = [
            wait_row(1, "Alice"),
            play_row(2, "P1", "P2", 3, 10, true),
            play_row(3, "P3", "P4", 0, 10, false),
        ];
        let mut measured = 0;
        for lang in Lang::ALL {
            let t = LobbyDriver::with(LobbyKind::Play, lang, &rows).text();
            assert!(t[1].contains(ALIGN_RIGHT), "{lang:?}: {t:?}");
            assert!(
                t[3].contains(T_LOBBY_NO_WATCH.get(lang)) && !t[3].contains(ALIGN_RIGHT),
                "{lang:?}: {t:?}"
            );
            for spec in [&game, &plain] {
                let w = |l: &str| crate::ui_layout::text_width(spec, l);
                assert_eq!(w(&t[1]), w(&t[2]), "{lang:?}: {t:?}");
                measured += 1;
            }
        }
        assert_eq!(measured, 2 * Lang::ALL.len());
    }

    #[test]
    fn a_play_lobby_lists_rows_then_create_then_back_and_each_decision_sends_its_command() {
        let rows = [
            wait_row(1, "Alice"),
            play_row(2, "P1", "P2", 3, 10, true),
            wait_row(3, "Bob"),
        ];
        let d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
        let t = d.text();
        assert_eq!(t.len(), 9, "{t:?}");
        assert_eq!(t[0], format!("{}{}abc", T_ROOM.ja, T_WATCH_DASH.ja));
        assert_eq!(t[1], format!("> {}", wait_line("Alice", Lang::Ja)));
        assert_eq!(t[2], format!("  {}", row_line(&wrow(2, "P1", "P2", 3, 10))));
        assert_eq!(t[3], format!("  {}", wait_line("Bob", Lang::Ja)));
        assert_eq!(t[4], "", "行と「対戦を募集する」の間は空ける");
        assert_eq!(t[5], format!("  {}", T_LOBBY_CREATE.ja));
        assert_eq!(
            t[6],
            format!("  {}", T_BACK.ja),
            "「対戦を募集する」と「もどる」は続ける"
        );
        assert_eq!(t[8], T_KEYS_LOBBY_JOIN.ja);
        // 待機中の行 → LobbyJoin。
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::LobbyJoin(abc(), lroom(1))]);
        assert!(d.m.wants_lobby().is_none() && d.m.is_open());
        // 試合中の行 → SpectateListed。
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
        d.tap(DOWN);
        d.tap(Z);
        assert_eq!(
            d.cmds,
            vec![Cmd::SpectateListed(wrow(2, "P1", "P2", 3, 10))]
        );
        assert!(d.m.wants_lobby().is_none());
        // 「対戦を募集する」 → LobbyCreate（打ったルーム名つき）。
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
        for _ in 0..3 {
            d.tap(DOWN);
        }
        assert_eq!(d.marked(), [format!("> {}", T_LOBBY_CREATE.ja)]);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::LobbyCreate(abc())]);
        assert!(d.m.wants_lobby().is_none() && d.m.is_open());
        // 「もどる」とキャンセルは指示を出さずに入口のメニューへ。
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
        for _ in 0..4 {
            d.tap(DOWN);
        }
        assert_eq!(d.marked(), d.at_back());
        d.tap(Z);
        assert_eq!(d.cmds, vec![]);
        assert!(d.m.wants_lobby().is_none() && d.m.is_active());
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
        d.tap(X);
        assert_eq!(d.cmds, vec![]);
        assert!(d.m.wants_lobby().is_none() && d.m.is_active());
    }

    #[test]
    fn a_play_lobby_greys_full_and_unwatchable_matches_and_the_key_line_follows_the_cursor() {
        let rows = [
            wait_row(1, "Alice"),
            play_row(2, "Full-A", "Full-B", 10, 10, true),
            play_row(3, "No-A", "No-B", 0, 10, false),
            play_row(4, "Open-A", "Open-B", 2, 10, true),
        ];
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
        let t = d.text();
        assert_eq!(
            t[3],
            format!("  {}", nowatch_line("No-A", "No-B", Lang::Ja))
        );
        let r = d.rows();
        assert_eq!(
            r.styles[1..7],
            [
                RowStyle::Selected,
                RowStyle::Hint,
                RowStyle::Hint,
                RowStyle::Normal,
                RowStyle::GapMedium,
                RowStyle::Normal
            ]
        );
        assert_eq!(*t.last().unwrap(), T_KEYS_LOBBY_JOIN.ja);
        // 灰色の2行を飛ばす。キーの行は試合中の行 → 作成 → もどるの順で替わる。
        d.tap(DOWN);
        assert_eq!(
            d.marked(),
            [format!(
                "> {}",
                row_line(&wrow(4, "Open-A", "Open-B", 2, 10))
            )]
        );
        assert_eq!(*d.text().last().unwrap(), T_KEYS_WATCH.ja);
        d.tap(DOWN);
        assert_eq!(d.marked(), [format!("> {}", T_LOBBY_CREATE.ja)]);
        assert_eq!(*d.text().last().unwrap(), T_KEYS_LOBBY_CREATE.ja);
        d.tap(DOWN);
        assert_eq!(d.marked(), d.at_back());
        assert_eq!(*d.text().last().unwrap(), T_KEYS_LOBBY_BACK.ja);
        d.tap(DOWN);
        assert_eq!(d.marked(), [format!("> {}", wait_line("Alice", Lang::Ja))]);
        d.tap(UP);
        assert_eq!(d.marked(), d.at_back(), "↑ も灰色を飛ばして折り返す");
        d.tap(UP);
        d.tap(UP);
        d.tap(UP);
        assert_eq!(d.marked(), [format!("> {}", wait_line("Alice", Lang::Ja))]);
        assert_eq!(d.cmds, vec![]);
        // 英語。
        let e = LobbyDriver::with(LobbyKind::Play, Lang::En, &rows);
        let t = e.text();
        assert_eq!(t[0], "Room match ─ abc");
        assert_eq!(t[1], format!("> {}", wait_line("Alice", Lang::En)));
        assert!(t[1].ends_with("Waiting"), "{t:?}");
        assert_eq!(
            t[3],
            format!("  {}", nowatch_line("No-A", "No-B", Lang::En))
        );
        assert!(t[3].ends_with("No watching"), "{t:?}");
        assert_eq!(t[6], "  Host a match");
        assert_eq!(*t.last().unwrap(), "↑↓ Move   Confirm: Play   Cancel: Back");
    }

    #[test]
    fn the_row_of_the_room_i_am_waiting_in_is_grey_with_my_name_and_cannot_be_joined() {
        let rows = [
            wait_row(1, "Me"),
            wait_row(2, "Bob"),
            play_row(3, "Open-A", "Open-B", 2, 10, true),
        ];
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
        d.m.set_own_lobby(Some(lroom(1)));
        d.tap(0);
        let t = d.text();
        assert_eq!(t[1], format!("  {}", wait_line("Me", Lang::Ja)));
        let r = d.rows();
        assert_eq!(
            r.styles[1..4],
            [RowStyle::Hint, RowStyle::Selected, RowStyle::Normal],
            "自分の行は灰色・カーソルは次の待機中の行"
        );
        // ↓ も ↑ も自分の行へ止まらない。
        let bob = format!("> {}", wait_line("Bob", Lang::Ja));
        for _ in 0..3 {
            d.tap(DOWN);
        }
        assert_eq!(d.marked(), d.at_back());
        d.tap(DOWN);
        assert_eq!(d.marked(), [bob], "もどるの次は Bob（自分の行を飛ばす）");
        d.tap(UP);
        assert_eq!(d.marked(), d.at_back(), "↑ も自分の行を飛ばす");
        d.tap(DOWN);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::LobbyJoin(abc(), lroom(2))]);

        // カーソルが自分の行に残っていても決定は何も出さない。画面も出ない。
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows[..2]);
        // 動かした後は行の中身で覚えるので自分の行だと分かってもカーソルは残る。
        d.tap(DOWN);
        d.tap(UP);
        assert_eq!(
            d.marked(),
            [format!("> {}", wait_line("Me", Lang::Ja))],
            "前提: 自分の行にカーソルがある"
        );
        d.m.set_own_lobby(Some(lroom(1)));
        d.tap(Z);
        assert_eq!(d.cmds, vec![]);
        assert!(d.m.wants_lobby().is_some());

        // 自分の行だけならカーソルは「対戦を募集する」から始まる。
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows[..1]);
        d.m.set_own_lobby(Some(lroom(1)));
        d.tap(0);
        assert_eq!(d.marked(), [format!("> {}", T_LOBBY_CREATE.ja)]);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::LobbyCreate(abc())]);
    }

    #[test]
    fn without_a_room_of_mine_in_the_list_every_waiting_row_stays_selectable() {
        let rows = [wait_row(1, "Alice"), wait_row(2, "Bob")];
        for own in [None, Some(lroom(9))] {
            let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
            d.m.set_own_lobby(own);
            d.tap(0);
            let r = d.rows();
            assert_eq!(r.styles[1..3], [RowStyle::Selected, RowStyle::Normal]);
            d.tap(Z);
            assert_eq!(d.cmds, vec![Cmd::LobbyJoin(abc(), lroom(1))], "{own:?}");
        }
    }

    #[test]
    fn a_watch_lobby_has_no_create_and_skips_waiting_unwatchable_and_full_rows() {
        let rows = [
            wait_row(1, "Alice"),
            wait_row(2, "Bob"),
            play_row(3, "Open-A", "Open-B", 2, 10, true),
            play_row(4, "Full-A", "Full-B", 10, 10, true),
            play_row(5, "No-A", "No-B", 0, 10, false),
            play_row(6, "Open-C", "Open-D", 0, 10, true),
        ];
        let mut d = LobbyDriver::with(LobbyKind::Watch, Lang::Ja, &rows);
        let t = d.text();
        assert_eq!(
            t[0],
            format!(
                "{}{}{}{}abc",
                T_SPECTATE.ja, T_WATCH_DASH.ja, T_ROOM.ja, T_WATCH_DASH.ja
            )
        );
        assert_eq!(
            t[1],
            format!("  {}", wait_line("Alice", Lang::Ja)),
            "待機中の行は出す"
        );
        assert!(!t.iter().any(|l| l.contains(T_LOBBY_CREATE.ja)), "{t:?}");
        let r = d.rows();
        assert_eq!(
            r.styles[1..7],
            [
                RowStyle::Hint,
                RowStyle::Hint,
                RowStyle::Selected,
                RowStyle::Hint,
                RowStyle::Hint,
                RowStyle::Normal
            ],
            "待機中・満員・観戦不可は灰色。選べる最初の行にカーソル"
        );
        assert_eq!(
            d.marked(),
            [format!(
                "> {}",
                row_line(&wrow(3, "Open-A", "Open-B", 2, 10))
            )]
        );
        d.tap(DOWN);
        assert_eq!(
            d.marked(),
            [format!(
                "> {}",
                row_line(&wrow(6, "Open-C", "Open-D", 0, 10))
            )]
        );
        d.tap(DOWN);
        assert_eq!(d.marked(), d.at_back());
        d.tap(DOWN);
        assert_eq!(
            d.marked(),
            [format!(
                "> {}",
                row_line(&wrow(3, "Open-A", "Open-B", 2, 10))
            )],
            "折り返しで待機中の行に止まらない"
        );
        d.tap(UP);
        assert_eq!(d.marked(), d.at_back());
        assert_eq!(d.cmds, vec![]);
        d.tap(UP);
        d.tap(Z);
        assert_eq!(
            d.cmds,
            vec![Cmd::SpectateListed(wrow(6, "Open-C", "Open-D", 0, 10))]
        );
        // 選べる試合中の行が無い（全部満員か観戦不可）ならカーソルは「もどる」にある。決定しても観戦しない。
        let only_grey = [
            wait_row(1, "Alice"),
            play_row(4, "Full-A", "Full-B", 10, 10, true),
            play_row(5, "No-A", "No-B", 0, 10, false),
        ];
        let mut d = LobbyDriver::with(LobbyKind::Watch, Lang::Ja, &only_grey);
        assert_eq!(d.marked(), d.at_back());
        d.tap(Z);
        assert_eq!(d.cmds, vec![]);
        assert!(d.m.wants_lobby().is_none());
    }

    #[test]
    fn a_watch_lobby_without_a_match_says_so_hides_waiting_rows_and_never_creates() {
        for lang in Lang::ALL {
            for rows in [vec![], vec![wait_row(1, "Alice"), wait_row(2, "Bob")]] {
                let mut d = LobbyDriver::with(LobbyKind::Watch, lang, &rows);
                let t = d.text();
                let msg = format!(
                    "  {}abc{}",
                    T_LOBBY_NONE_OPEN.get(lang),
                    T_LOBBY_NONE_CLOSE.get(lang)
                );
                assert_eq!(t[1], msg, "{lang:?} {}", rows.len());
                assert_eq!(d.rows().styles[1], RowStyle::Hint);
                assert_eq!(t.len(), 6, "待機中の行を出さない: {t:?}");
                assert_eq!(d.marked(), [format!("> {}", T_BACK.get(lang))]);
                d.tap(0);
                assert_eq!(d.cmds, vec![], "ルームを作った");
                assert!(d.m.wants_lobby().is_some());
                // 試合中のペアが現れたら行を出す（待機中の行も一緒に）。
                let mut with_play = rows.clone();
                with_play.push(play_row(3, "Open-A", "Open-B", 0, 10, true));
                d.feed(ListStatus::Ready, &with_play);
                let t = d.text();
                assert!(!t.iter().any(|l| l.contains(&msg[2..])), "{t:?}");
                assert!(t.iter().any(|l| l.contains("Open-A")), "{t:?}");
                d.tap(DOWN);
                d.tap(DOWN);
                d.tap(Z);
                assert_eq!(
                    d.cmds,
                    vec![Cmd::SpectateListed(wrow(3, "Open-A", "Open-B", 0, 10))]
                );
            }
        }
        let d = LobbyDriver::with(LobbyKind::Watch, Lang::En, &[]);
        assert_eq!(
            d.text()[1],
            "  No matches are being played in room \"abc\"."
        );
    }

    #[test]
    fn the_lobby_cursor_follows_the_row_content_when_the_list_changes() {
        let (w1, p2, w3, p4) = (
            wait_row(1, "Alice"),
            play_row(2, "P1", "P2", 0, 10, true),
            wait_row(3, "Bob"),
            play_row(4, "P3", "P4", 0, 10, true),
        );
        let line = |r: &LobbyRow| match r {
            LobbyRow::Wait(w) => wait_line(w.name.as_str(), Lang::Ja),
            LobbyRow::Play(p) => row_line(&p.row),
        };
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &[w1, p2, w3, p4]);
        d.tap(DOWN);
        d.tap(DOWN);
        assert_eq!(d.marked(), [format!("> {}", line(&w3))]);
        // 上の行が消えても同じ待機中の行（番号は2 → 1）。
        d.feed(ListStatus::Ready, &[p2, w3, p4]);
        assert_eq!(d.marked(), [format!("> {}", line(&w3))]);
        // 先頭に新しい行が割り込んでも同じ。
        let fresh = wait_row(9, "New");
        d.feed(ListStatus::Ready, &[fresh, p2, w3, p4]);
        assert_eq!(d.marked(), [format!("> {}", line(&w3))]);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::LobbyJoin(abc(), lroom(3))]);
        // 試合中の行も中身で覚える。
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &[w1, p2, w3, p4]);
        d.tap(DOWN);
        assert_eq!(d.marked(), [format!("> {}", line(&p2))]);
        d.feed(ListStatus::Ready, &[fresh, w1, p2, w3, p4]);
        assert_eq!(d.marked(), [format!("> {}", line(&p2))]);
        // 選んでいた行が消えたら別の行を指したままにせず選べる最初の行へ戻る。
        d.feed(ListStatus::Ready, &[fresh, w1, w3, p4]);
        assert_eq!(d.marked(), [format!("> {}", line(&fresh))]);
        // 動かしていない間は選べる最初の行を指し続ける。
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &[w1]);
        d.feed(ListStatus::Ready, &[fresh, w1]);
        assert_eq!(d.marked(), [format!("> {}", line(&fresh))]);
        // 「対戦を募集する」「もどる」に動かしたら一覧が変わってもそこに留まる。
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &[w1, p2]);
        d.tap(UP);
        assert_eq!(d.marked(), d.at_back());
        d.feed(ListStatus::Ready, &[fresh, w1, p2]);
        assert_eq!(d.marked(), d.at_back());
        d.tap(UP);
        assert_eq!(d.marked(), [format!("> {}", T_LOBBY_CREATE.ja)]);
        d.feed(ListStatus::Ready, &[fresh, w1, p2, w3]);
        assert_eq!(d.marked(), [format!("> {}", T_LOBBY_CREATE.ja)]);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::LobbyCreate(abc())]);
    }

    #[test]
    fn a_row_that_fills_up_under_the_lobby_cursor_cannot_be_decided() {
        let ok = play_row(2, "Open-A", "Open-B", 9, 10, true);
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &[wait_row(1, "Alice"), ok]);
        d.tap(DOWN);
        let full = play_row(2, "Open-A", "Open-B", 10, 10, true);
        d.feed(ListStatus::Ready, &[wait_row(1, "Alice"), full]);
        d.tap(Z);
        assert_eq!(d.cmds, vec![], "満員になった行を観戦する指示が出た");
        assert!(d.m.wants_lobby().is_some());
    }

    #[test]
    fn returning_to_the_lobby_shows_a_warning_until_the_cursor_moves_or_the_screen_ends() {
        let rows = [wait_row(1, "Alice"), wait_row(3, "Bob")];
        let gone = format!("  {}", T_LOBBY_GONE.ja);
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
        d.tap(Z);
        assert_eq!(d.cmds, vec![Cmd::LobbyJoin(abc(), lroom(1))]);
        assert!(d.m.wants_lobby().is_none());
        d.m.return_to_lobby();
        assert_eq!(
            d.m.wants_lobby(),
            Some((abc(), LobbyKind::Play)),
            "ルーム名を覚えている"
        );
        let t = d.text();
        assert_eq!(t[0], format!("{}{}abc", T_ROOM.ja, T_WATCH_DASH.ja));
        assert_eq!(t[1], gone);
        assert_eq!(d.rows().styles[1], RowStyle::Warn);
        // 何もしなければ残る。
        d.tap(0);
        assert_eq!(d.text()[1], gone);
        // 戻った後に一覧が空になっても作らない（一覧を見せる）。
        d.feed(ListStatus::Ready, &[]);
        assert_eq!(d.cmds.len(), 1, "戻った後に作った");
        assert!(d.text().contains(&format!("> {}", T_LOBBY_CREATE.ja)));
        d.feed(ListStatus::Ready, &rows);
        // カーソルを動かすと消える。
        d.tap(DOWN);
        assert_ne!(d.text()[1], gone);
        assert_eq!(d.text().len(), 8, "{:?}", d.text());
        // 画面を出たら消える（次に戻ったときの警告は新しい）。
        d.m.return_to_lobby();
        assert!(!d.m.lobby_gone, "一覧の画面にいる間は何も変えない");
        d.tap(X);
        assert!(!d.m.lobby_gone && d.m.wants_lobby().is_none());
        // 英語。
        let mut e = LobbyDriver::with(LobbyKind::Play, Lang::En, &rows);
        e.tap(Z);
        e.m.return_to_lobby();
        assert_eq!(e.text()[1], "  That player is no longer waiting.");
    }

    #[test]
    fn return_to_lobby_does_nothing_outside_the_open_menu_after_a_lobby_entry() {
        let mut m = Menu::new(ini()).with_lobby(true);
        m.return_to_lobby();
        assert!(
            m.wants_lobby().is_none() && !m.is_active(),
            "閉じているメニューを開いた"
        );
        m.open(0);
        m.return_to_lobby();
        assert!(
            m.wants_lobby().is_none(),
            "一覧に入っていないのに画面が出た"
        );
        // 一覧を使わない呼び手では効かない。
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &[wait_row(1, "Alice")]);
        d.tap(Z);
        d.m = d.m.with_lobby(false);
        d.m.return_to_lobby();
        assert!(d.m.wants_lobby().is_none());
    }

    #[test]
    fn a_lobby_of_twenty_rows_scrolls_eight_at_a_time_with_more_lines_above_and_below() {
        let rows: Vec<LobbyRow> = (0..20)
            .map(|i| {
                if i % 2 == 0 {
                    wait_row(i + 1, &format!("W{i}"))
                } else {
                    play_row(i + 1, &format!("P{i}"), "Q", 0, 10, true)
                }
            })
            .collect();
        assert_eq!(rows.len(), crate::lobby::LOBBY_ROWS_MAX);
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows);
        let first_name = |t: &[String]| t[2][2..].split_whitespace().next().unwrap().to_string();
        let t = d.text();
        assert_eq!(t[1], "", "先頭では上の行は空");
        assert_eq!(first_name(&t), "W0");
        assert_eq!(t[10], "  ▼ ほか 12 件", "{t:?}");
        let len = d.rows().len;
        for _ in 0..8 {
            d.tap(DOWN);
        }
        let t = d.text();
        assert_eq!(first_name(&t), "P1");
        assert_eq!(t[1], "  ▲ ほか 1 件");
        assert_eq!(t[10], "  ▼ ほか 11 件");
        assert_eq!(d.rows().len, len, "スクロールしても枠の高さが変わらない");
        // 最後の行を越えて「対戦を募集する」へ。最後の行が見える。
        for _ in 0..12 {
            d.tap(DOWN);
        }
        assert_eq!(d.marked(), [format!("> {}", T_LOBBY_CREATE.ja)]);
        let t = d.text();
        assert_eq!(t[1], "  ▲ ほか 12 件");
        assert_eq!(t[10], "");
        assert!(t[9].contains("Q"), "最後の行が見える: {t:?}");
        d.tap(DOWN);
        assert_eq!(d.marked(), d.at_back());
        d.tap(DOWN);
        assert_eq!(d.marked(), [format!("> {}", wait_line("W0", Lang::Ja))]);
        assert_eq!(d.text()[1], "");
        // 8行以下なら「ほか」の行は出ない。
        let d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &rows[..8]);
        assert!(!d.text().iter().any(|l| l.contains("ほか")));
        assert_eq!(d.rows().len, len - 2);
        // 英語。
        let mut e = LobbyDriver::with(LobbyKind::Play, Lang::En, &rows);
        assert_eq!(e.text()[10], "  ▼ 12 more");
        e.tap(UP);
        e.tap(UP);
        assert_eq!(e.text()[1], "  ▲ 12 more");
    }

    #[test]
    fn the_lobby_screen_ends_when_the_link_is_made() {
        let mut d = LobbyDriver::with(LobbyKind::Play, Lang::Ja, &[wait_row(1, "Alice")]);
        d.conn = connected();
        d.tap(Z);
        assert_eq!(d.cmds, vec![], "つながった後に指示が出た");
        assert!(d.m.wants_lobby().is_none());
    }

    #[test]
    fn without_with_lobby_the_room_decision_sends_the_old_commands_immediately() {
        // 設定済みのルーム名（iniの`room`）で決定する。
        for (downs, want) in [(1, Cmd::Room(abc())), (4, Cmd::Spectate(abc()))] {
            // ↓の回数は先頭から数えるのでメニューは毎回作り直す。
            let mut m = Menu::new(ini()).with_room(RoomItem::On(abc()));
            m.open(0);
            let mut cmds = Vec::new();
            for key in std::iter::repeat_n(DOWN, downs).chain([Z]) {
                for w in [key, 0] {
                    cmds.extend(m.tick(&input(w, quiet(), Conn::Waiting)).cmd);
                }
            }
            assert_eq!(cmds.last(), Some(&want));
            assert!(m.wants_lobby().is_none());
        }
        // 入力で決定する。
        let mut d = Driver::open_room_input();
        d.idle(2);
        let out = d.tick_text(0, &format!("abc{ENTER}"));
        assert_eq!(out.cmd, Some(Cmd::Room(abc())));
        assert!(d.m.wants_lobby().is_none());
    }

    #[test]
    fn a_typed_room_name_opens_the_lobby_and_the_held_enter_does_not_decide_a_row() {
        for (kind, for_) in [
            (LobbyKind::Play, EditFor::Wait),
            (LobbyKind::Watch, EditFor::Spectate),
        ] {
            let mut d = Driver::new();
            d.m = Menu::new(ini())
                .with_room(RoomItem::On(RoomBuf::new()))
                .with_lobby(true);
            d.m.open(0);
            d.cursor_to(if for_ == EditFor::Wait {
                Item::Room
            } else {
                Item::Spectate
            });
            d.tap(Z);
            assert!(d.m.wants_text());
            d.idle(2);
            let out = d.tick_text(0, &format!("abc{ENTER}"));
            assert_eq!(out.cmd, None, "一覧を使うときは決定がすぐ指示にならない");
            assert_eq!(d.m.wants_lobby(), Some((abc(), kind)));
            assert!(out.hold_game);
            // 遅れて立ち上がった決定のワードが最初の「もどる」を決定しない。
            let w = LobbySnapshot::EMPTY;
            for _ in 0..3 {
                let o =
                    d.m.tick_with(&input(Z, quiet(), Conn::Waiting), &WatchSnapshot::EMPTY, &w);
                assert_eq!(o.cmd, None);
                assert!(
                    d.m.wants_lobby().is_some(),
                    "{kind:?}: 押したままのEnterで一覧を出た"
                );
            }
            // 離すと一覧が操作できる。
            d.m.tick_with(&input(0, quiet(), Conn::Waiting), &WatchSnapshot::EMPTY, &w);
            d.m.tick_with(&input(X, quiet(), Conn::Waiting), &WatchSnapshot::EMPTY, &w);
            assert!(d.m.wants_lobby().is_none() && d.m.is_active());
            // 次に同じ項目を決定すると入力は前に打った名で始まる（一覧の使用有無に関わらず覚える）。
            d.idle(2);
            d.cursor_to(Item::RoomName);
            d.tap(Z);
            assert_eq!(d.input_line(), "ルーム名: abc|");
        }
    }

    #[test]
    fn every_lobby_screen_row_fits_the_box_and_the_screen() {
        let spec = AtlasSpec::fit(7, 14, &ui_glyphs()).unwrap();
        let game = game_font_spec("");
        let limit = 640
            - 2 * crate::ui_layout::SCREEN_MARGIN
            - 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
        let longest = "W".repeat(32);
        let rows: Vec<LobbyRow> = (0..crate::lobby::LOBBY_ROWS_MAX as u8)
            .map(|i| match i % 3 {
                0 => wait_row(i + 1, &longest),
                1 => play_row(i + 1, &longest, &longest, 10, 10, true),
                _ => play_row(i + 1, &longest, &longest, 0, 10, false),
            })
            .collect();
        let long_room = RoomBuf::from_name(&"W".repeat(32)).unwrap();
        let mut tallest = 0;
        for lang in Lang::ALL {
            for kind in [LobbyKind::Play, LobbyKind::Watch] {
                for (status, list) in [
                    (ListStatus::Ready, &rows[..]),
                    (ListStatus::Ready, &rows[..3]),
                    (ListStatus::Ready, &rows[..0]),
                    (ListStatus::Loading, &rows[..0]),
                    (ListStatus::Failed, &rows[..0]),
                ] {
                    for warn in [false, true] {
                        let mut d = LobbyDriver::open(kind, lang);
                        d.m.lobby_name = long_room;
                        d.feed(status, list);
                        if warn {
                            d.m.lobby_gone = true;
                        }
                        for step in 0..8 {
                            let r = d.rows();
                            assert!(r.len <= MENU_ROWS);
                            tallest = tallest
                                .max(crate::ui_layout::rows_height(&spec, &r.styles[..r.len]));
                            for l in &r.lines[..r.len] {
                                assert!(l.as_str().chars().count() <= crate::overlay::MAX_TEXT);
                                for s in [&spec, &game] {
                                    let w = crate::ui_layout::text_width(s, l.as_str());
                                    assert!(
                                        w <= limit,
                                        "{lang:?} {kind:?} {step}: {w} 画素 > {limit}: {}",
                                        l.as_str()
                                    );
                                }
                            }
                            d.tap(DOWN);
                        }
                    }
                }
            }
        }
        let h = tallest + 2 * (crate::ui_layout::BOX_MARGIN + crate::ui_layout::BORDER);
        assert!(
            h <= 480 - 2 * crate::ui_layout::SCREEN_MARGIN,
            "枠の高さ {h} 画素"
        );
    }
}
