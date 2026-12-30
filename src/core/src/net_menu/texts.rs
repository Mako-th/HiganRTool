//! 画面に出す固定の文の表（日本語と英語）と、キーボード2台を分けるときの案内の行。
//!
//! 文を書くときの決まり:
//! - このツールがしたことと、画面から読み取れない数値（文字数・時間・サイド・同期方式）を書く。ゲームの仕様は説明しない
//! - 状態の文には次にすることを1つ添える
//! - 2台の食い違いはプレイヤーに通じる語（「同期ズレ」）で書く

use crate::lang::{Lang, Tx};
use crate::ui_layout::RowStyle;

/// 文の定数を作り、全部を並べた表`TEXTS`も一緒に作る。定数だけ足して表に入れ忘れることがない。
/// 1項目は日本語と英語のペア（`lang::Tx`）。語順が違うので数や名前を挟む文では前か後ろが空のことがある。
macro_rules! texts {
    ($($(#[$m:meta])* $name:ident = $ja:expr, $en:expr;)*) => {
        $($(#[$m])* pub const $name: Tx = Tx { ja: $ja, en: $en };)*
        /// 画面に出す固定の文の全部。文字を描くためのテクスチャはここから使う文字を集めて作る（`overlay::ui_glyphs`）。ここにない文字は`?`で描かれる。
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
    /// ホストのアドレスを打つ画面。LANの「クライアント」か「観戦」を選ぶと出る。題は`T_GROUP_LAN`と項目名。
    T_LAN_ADDR_LABEL = "ホストのアドレス: ", "Host address: ";
    T_LAN_ADDR_KEYS = "使用可能な文字は「数字」「.」「:」です　Enterで決定　Escでもどる", "Allowed: 0-9 . :   Enter: Confirm   Esc: Back";
    T_LAN_ADDR_EMPTY = "アドレスが空です。", "The address is empty.";
    T_LAN_ADDR_FORM = "アドレスは「192.168.0.2:17723」の形で入力してください。", "Enter the address like \"192.168.0.2:17723\".";
    T_LAN_ADDR_PORT = "ポートは1から65535の数で入力してください。", "The port must be a number from 1 to 65535.";
    T_LAN_ADDR_NOT_LAN = "入力されたアドレスはLANのものではありません。", "That is not a LAN address.";
    T_LAN_ADDR_DROPPED = "アドレスに使用可能な文字は「数字」「.」「:」です。", "Only 0-9, . and : can be used.";
    /// LANのホストの待機。この行の下に自分のLANのアドレスとポートを1行に1つずつ全部並べる（4つ以上は↑↓でスクロールする）。
    T_LAN_WAITING = "待機しています。相手に次のアドレスを入力してもらってください。", "Waiting. Ask your opponent to enter one of these addresses:";
    /// アドレスの行の末尾に付けるVPNのツールの名前。
    T_LAN_VPN_RADMIN = "（Radmin）", " (Radmin)";
    T_LAN_VPN_HAMACHI = "（Hamachi）", " (Hamachi)";
    T_LAN_VPN_ZEROTIER = "（ZeroTier）", " (ZeroTier)";
    /// 左上の行の始まり。後ろに待った時間が付く（「LANで待機中 0:42」）。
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
    /// 観戦者に出す（LANとルームマッチ）。対戦する2人のどちらかが観戦を許可していない。どちらなのかは書かない。
    T_WATCH_REFUSED = "この試合は観戦できません（2人のどちらかが観戦を許可していません）。", "This match cannot be watched (one player does not allow watching).";
    T_WATCH_REFUSED_NEXT = "2人にHiganRTool.iniの[spectate]のenableを1にしてもらってください。", "Ask both players to set [spectate] enable to 1 in HiganRTool.ini.";
    T_LAN_NO_LINK = "相手と接続できませんでした。", "Could not connect to the opponent.";
    T_LAN_NO_LINK_NEXT = "ファイアウォールでth09.exeが許可されているかチェックしてください。", "Check that th09.exe is allowed in the firewall.";
    T_LAN_CANCELLED_NEXT = "もう一度接続するときは「LAN」の項目を選んでください。", "To connect again, choose an item under LAN.";
    /// プレイヤー名が既定のままの間メニューの下に出す案内。「設定」は`T_GROUP_SETTINGS`と同じ語にする。
    T_NAME_FIRST = "はじめに「設定」でプレイヤー名を決めてください。", "Set your player name under \"Settings\" first.";
    /// 新しいバージョンの知らせの2行（`update_notice_lines`）。1行目は「…リリースされています（v1.2.3）」の形。バージョンが読めなければ`T_UPDATE_NEW_NO_VER`にする。
    T_UPDATE_NEW_OPEN = "新しいバージョンがリリースされています（v", "A new version has been released (v";
    T_UPDATE_NEW_CLOSE = "）", ")";
    T_UPDATE_NEW_NO_VER = "新しいバージョンがリリースされています", "A new version has been released";
    T_UPDATE_HOW = "更新する場合は開いている花映塚を閉じ、HiganRTool.exeから起動しなおしてください。", "To update, close the game and restart it from HiganRTool.exe.";
    T_CREATE = "対戦コード作成", "Create play code";
    T_PASTE = "対戦コード入力", "Paste play code";
    T_PASTE_REPLY = "返答コード入力", "Paste reply code";
    /// 「設定」の2行。「同期方式 ◀ rollback ▶」（既定はrollback）と「ディレイ ◀ auto ▶」（値はauto・0F〜8Fの順）の形。
    T_FORMAT = "同期方式", "Netcode";
    T_DELAY_ROW = "ディレイ", "Delay";
    /// フレーム数の値の後ろに付ける1文字（ディレイの値と左下の行）。日英で同じ。
    T_FRAMES_MARK = "F", "F";
    /// 「同期方式」の値。通信の状態の行（`T_HUD_*`）と同じくASCIIだけで書く。
    T_FORMAT_ROLLBACK = "rollback", "rollback";
    T_FORMAT_DELAY = "delay", "delay";
    /// キャラセレクトの左下の行に出す。2人のどちらかがrollbackを使えないのでCtrl+Tabを押してもdelayのまま変わらない。
    T_FORMAT_DELAY_ONLY = "delay only", "delay only";
    T_DELAY_AUTO = "auto", "auto";
    /// 「言語」の行。値はそれぞれの言語での名前（`T_LANG_JA`・`T_LANG_EN`）で、どちらの言語の画面でも同じ文字を出す。
    T_LANG = "言語", "Language";
    /// 「ラベル　◀ 値 ▶」の行のラベルと矢印の間（日本語は全角の空白、英語は同じ幅の半角2つ）。
    T_ROW_SEP = "　", "  ";
    T_LANG_JA = "日本語", "日本語";
    T_LANG_EN = "English", "English";
    T_CANCEL = "待機をやめる", "Stop waiting";
    T_BACK = "もどる", "Back";
    T_ARROWS = "◀▶", "◀▶";
    /// 接続した後の左上の行（`connected_line`）に出す同期方式とディレイ。後ろにディレイの数が付く。
    T_ROLLBACK = "rollback・delay ", "rollback, delay ";
    T_DELAY = "delay方式・delay ", "delay mode, delay ";
    /// 操作の案内。パッドだけでも操作できるのでキーボードのキーの名前（ZやX）は書かずに「決定」「キャンセル」と書く。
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
    /// HiganRTool.iniの読めない行の知らせ（`IniNotice`）。
    /// 1か所なら「HiganRTool.iniの12行目（[netplay]のupnp）を読み込めません。」と`T_INI_DEFAULT`の2行にする。1行では画面の幅を越えることがあるため。複数なら件数を出す。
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
    /// 準備に失敗したときの次にすること。
    T_RETRY = "もう一度選び直し、直らなければゲームを起動し直してください。", "Try again. If it still fails, restart the game.";
    /// 接続が終わった・成立しないまま閉じた・接続できないまま終わったときに次にすること。ゲーム内のメニューを使っているときだけ出す。
    /// マッチの外へ戻ると通信を後始末してメニューが接続する前に戻るのでもう一度選んでもらう。
    /// キーの名前は書かない。ゲームの項目の名前は英語の文でもゲームの画面の文字のまま書く。
    T_AGAIN = "もう一度接続するときは「妖怪 対 妖怪」を選んでください。", "To connect again, choose 妖怪 対 妖怪 in Match Mode.";
    /// この起動の間に前の接続で使ったコードを貼った（`Event::Spent`）。次にすることは`T_EXPIRED_NEXT`。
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
    /// 対戦の後に接続が終わった理由（`return_flow::Why`）。「妖怪 対 妖怪」へ戻す間とその後に左上の1行目に出す（`return_lines`）。
    T_RETURN_PEER_LEFT = "相手が対戦をやめました。", "The opponent left the match.";
    T_RETURN_LOST = "相手との接続が切れました。", "The connection to the opponent was lost.";
    T_RETURN_SELF_CUT = "切断しました。", "Disconnected.";
    /// 同期ズレ（CHECKの食い違い）でマッチを止めている間の左上の2行（`Conn::Desynced`）。
    /// 2行目はゲームの文字で描いて左上の幅（640 − 2 × 6 = 628画素）に収まるよう「メニューへ」と短くした。
    T_DESYNC = "同期がずれたため、試合を終了しました。", "Desync detected. This match was stopped.";
    T_DESYNC_NEXT = "zipにしたlogsフォルダを添えて、開発者に伝えてください（Escでメニューへ）。", "Post the logs folder as a zip to GitHub Issues (Esc: menu).";
    /// 相手の入力が約2秒届かない間の左上の1行（`NetPlay::peer_wait_shown`）。選択の画面・両者の選択がそろうのを待ってマッチへ移る前に止めている間・マッチの中のどれでも出す。届けば消える。
    T_PEER_WAIT = "相手の応答を待っています（Escを3秒長押しで切断）。", "Waiting for the opponent... (hold Esc for 3 s to disconnect)";
    T_CANCELLED = "待機をやめました。", "Stopped waiting.";
    T_CANCELLED_NEXT = "接続し直すときは「対戦コード作成」か「対戦コード入力」を選んでください。", "Connect again with \"Create play code\" or \"Paste play code\".";
    T_ROOM_CANCELLED_NEXT = "接続し直すときは「ルームマッチ」を選んでください。", "To connect again, choose \"Room match\".";
    T_RANDOM_CANCELLED_NEXT = "接続し直すときは「ランダムマッチ」を選んでください。", "To connect again, choose \"Random match\".";
    /// 「相手「名前」のコードを読みました。」。
    T_NAME_OPEN = "相手「", "Read the code from \"";
    T_NAME_CLOSE_CODE = "」のコードを読みました。", "\".";
    T_NAME_CLOSE_REPLY = "」の返答コードを読みました。", "\" (reply).";
    T_CONNECTED_PRE = "接続しました。あなたは", "Connected. You are ";
    /// ホスト役のサイドの後ろに付ける。ディレイはホストが決めるのでどちらが決める側かが分かるようにする。
    T_HOST = "（ホスト）", " (host)";
    T_CONNECTED_POST = "です。", ".";
    T_CONNECTED_SHAPE_OPEN = "（", " (";
    T_CONNECTED_SHAPE_CLOSE = "）", ")";
    /// 接続コードで待つ間の左上の1行（`corner_is_band`）。「接続コードで待機中 0:42 残り 29:18」の形で、通信の状態の行と同じGDIの文字で描く。
    /// 次にすることはメニューを開けば分かるので書かない。
    T_WAITING = "接続コードで待機中 ", "Waiting with code ";
    T_WAITING_REMAIN = " 残り ", "  left ";
    /// 待ちを始めた項目の右に出す印（「ランダムマッチ  待機中 0:42」）。時計は待った時間。
    T_WAITING_MARK = "  待機中 ", "  waiting ";
    T_NEXT_LINKING = "接続するまでお待ちください。", "Please wait until connected.";
    /// 接続したが対戦はまだ成立していない（`Conn::Found`）。2人とも「妖怪 対 妖怪」を選ぶと成立する。後ろに接続を閉じるまでの残り時間が付く。
    T_FOUND = "相手が見つかりました（閉じるまで ", "Opponent found (closes in ";
    T_FOUND_READY = "相手が「妖怪 対 妖怪」を選ぶのを待っています（閉じるまで ", "Waiting for the opponent to start (closes in ";
    T_FOUND_CLOSE = "）", ")";
    T_NEXT_FOUND = "「妖怪 対 妖怪」を選んでください。", "Choose 妖怪 対 妖怪 in Match Mode.";
    T_NEXT_FOUND_READY = "やめるときはキャンセルで抜けてください。", "To quit, press Cancel.";
    /// 成立しないまま時間切れで閉じた（`Conn::Unmatched(NoMatch::TimedOut)`）。間に入る長さは`match_gate::MATCH_WAIT_MS`から作る（`push_span`）。
    T_UNMATCHED_OPEN = "対戦が始まらないまま", "No match started for ";
    T_UNMATCHED_CLOSE = "たったので、接続を閉じました。", ", so the connection was closed.";
    /// 対戦の成立をそろえる手順に相手が対応していないとみて閉じた（`NoMatch::PeerHasNoGate`）。相手が古いバージョンかゲーム内のメニューを使わず`offer` / `answer`で接続している。
    /// 画面の幅（全角45文字分）に近いので「メニューを使っていない」と短く書く。
    T_NO_GATE = "相手のHiganRToolが古いか、ゲーム内のメニューを使っていないので接続を閉じました。", "Closed: the opponent's HiganRTool is old or not in the game menu.";
    /// 成立の前に相手がBYE（取消）で接続を閉じた（`NoMatch::PeerLeft`）。相手の10分の待ちが先に切れたか相手が抜けた。
    T_PEER_LEFT = "相手が対戦を始めないまま抜けたので、接続を閉じました。", "The opponent closed the connection before starting.";
    /// 相手とプロトコルのバージョン（`wire::PROTO_VER`）が違う（`Conn::OtherVersion`・`Event::OtherVersion`）。間に2人のビルド番号が入る。
    /// 本ログと試験のまとめも同じ文を使う（`other_version_text`）。
    T_OTHER_VER_OPEN = "相手とHiganRToolのバージョンが違います（自分 ", "HiganRTool version differs from the opponent (you ";
    T_OTHER_VER_MID = "・相手 ", ", them ";
    T_OTHER_VER_CLOSE = "）。", ").";
    T_OTHER_VER_NEXT = "相手と同じzipのHiganRToolを使ってください。", "Use the same HiganRTool zip as your opponent.";
    /// 相手とビルド（`update::wire_build()`。配布したzipごとの番号）が違う（`Conn::OtherBuild`・`Event::OtherBuild`・`Event::SpectateOtherBuild`）。
    /// 間に2人のビルドが入る（`push_build`）。区切りから後ろと2行目は上の`T_OTHER_VER_*`を使う。
    T_OTHER_BUILD_OPEN = "相手とバージョンが違います（自分 ", "Version mismatch (you ";
    /// ビルド番号は同じだがビルドの識別が違う（ファイルを改変したビルド）。2人の番号や日時は同じ値になるので書かない。
    T_OTHER_FILES = "相手とファイルの中身が違います。", "Your files differ from the opponent's.";
    /// ビルド番号0（配布用のツールを通さずにビルドした開発用のもの）の書き方（`push_build`）。
    T_BUILD_DEV = "開発版", "dev";
    /// マッチ中の通信の状態の行（`hud_line`）に出す語。全部ASCIIで、項目の間は空白2つ。
    /// ゲームの文字（1文字9画素）では幅に収まらないのでGDIの文字（半角7画素。`ui_layout::push_text_plain`）で描く。
    T_HUD_DELAY = "Delay", "Delay";
    T_HUD_PING = "  Ping ", "  Ping ";
    T_HUD_MS = "ms", "ms";
    T_HUD_REWIND = "  Rollback ", "  Rollback ";
    /// ディレイの後ろに付ける推奨値の括弧（「Delay 2F (3F)」）。推奨値は往復の時間から決まる（`Connected::recommend_now`）。往復の時間が測れていなければ括弧ごと出さない。
    T_HUD_RECOMMEND_OPEN = " (", " (";
    T_HUD_RECOMMEND_CLOSE = ")", ")";
    /// ディレイがautoのとき推奨値の代わりに括弧に入れる文字（「Delay 2F (A)」）。autoではディレイそのものが推奨値なので同じ数を並べない。
    T_HUD_AUTO_MARK = "A", "A";
    /// キャラセレクトの間だけ行の先頭に出す同期方式とその後ろのディレイの間の区切り（`hud_line`の`format`）。
    T_HUD_FORMAT_SEP = "・", ", ";
    /// 試合中に画面の上の左右に出す名前の帯のサイド（`name_band_line`）。左は「1P 名前」、右は「名前 2P」。
    T_HUD_SEAT_1 = "1P", "1P";
    T_HUD_SEAT_2 = "2P", "2P";
    /// 観戦者の通信の状態の行（`watch_hud_line`）に出す語。「Ping 14ms Delay 1F Rollback 2 Watch delay 3」の形。全部ASCIIで、項目の間は空白1つ。
    /// - `Ping`・`Delay`・`Rollback`: 対戦する2人の間の値。ホストが1秒ごとに`Stats`の記録で送る。観戦者とホストの間の往復ではない
    /// - `Watch delay`: 観戦者の手元に届いてまだ使っていないフレームの数
    /// - `>>`: 途中から入った観戦者が溜まった分を追いつく間（画面が速く進む）
    ///
    /// ふつうの文字では幅に収まらないので小さい文字で描く（`overlay::SMALL_CELL_H`）。
    T_HUD_WATCH_PING = "Ping ", "Ping ";
    T_HUD_WATCH_DELAY = " Delay ", " Delay ";
    T_HUD_WATCH_ROLLBACK = " Rollback ", " Rollback ";
    T_HUD_WATCH = " Watch delay ", " Watch delay ";
    T_HUD_WATCH_FF = " >>", " >>";
    /// ルームのサーバーを使う対戦の項目。iniの`room_server`があるときだけ出す（`RoomItem`）。
    T_ROOM = "ルームマッチ", "Room match";
    /// 「ルーム名　<今のルーム名>」の行。ここで決めておくと「ルームマッチ」はその名前ですぐ始まる。空なら「ルームマッチ」を選んだときに入力の画面を出す。
    T_ROOM_NAME = "ルーム名", "Room name";
    T_ROOM_UNSET = "未設定", "(not set)";
    /// ルーム名を打つ画面（`Menu::render`）。キーボードで文字を打つ画面なのでほかの画面と違ってキーの名前（EnterとEsc）を書く。
    T_ROOM_INPUT_LABEL = "ルーム名: ", "Room name: ";
    /// 打つ文字の位置の印。
    T_ROOM_CURSOR = "|", "|";
    T_ROOM_INPUT_KEYS = "英数字と記号が使えます（「`」「;」「/」は使えません）　Enterで決定　Escでもどる", "Letters, digits, symbols except ` ; /   Enter: Confirm   Esc: Back";
    /// 空のままEnterを押した（`RoomNameWhy::Empty`）。ほかの理由で断る文は`T_ROOM_NAME_*`。
    T_ROOM_INPUT_EMPTY = "ルーム名が空です。", "The room name is empty.";
    /// キーボードの文字を受け取る仕組み（`text_input_win`）を用意できなかった（ゲームのウィンドウが見つからないなど）。ルーム名を打てないので接続コードを案内する。
    T_ROOM_INPUT_NO_KEYS = "キーボードの文字が受け取れません（詳細はログを確認してください）。", "Cannot receive keyboard input (details in the log).";
    T_ROOM_INPUT_NO_KEYS_NEXT = "Escでもどり、「接続コード」から接続してください。", "Press Esc and use \"Connect code\".";
    /// 使えない文字を打ったので捨てた（`Edit::Rejected`）。打った文字は`?`でしか描けないことがあるので何が起きたかを文で知らせる。
    T_ROOM_INPUT_DROPPED = "ルーム名に「`」「;」「/」は使えません。", "` ; / cannot be used in room names.";
    /// 貼り付けた文字の一部が入力欄に入らなかった。3つの入力欄で共通に使う。`*_OPEN`と`*_CLOSE`の間に欄の上限の文字数が入る。
    T_PASTE_LONG_OPEN = "字数が", "The text was over ";
    T_PASTE_LONG_CLOSE = "文字を超えているので後ろの字を削りました。", " characters, so the end was cut off.";
    T_PASTE_UNUSABLE = "使えない文字を削りました。", "Characters that cannot be used were removed.";
    T_PASTE_BOTH_OPEN = "使えない文字と、", "Unusable characters and those past ";
    T_PASTE_BOTH_CLOSE = "文字を超えた後ろの字を削りました。", " characters were removed.";
    T_PASTE_NOTHING = "貼り付けられる文字がありません。", "There is no text that can be pasted here.";
    /// プレイヤー名の行とプレイヤー名を打つ画面（`Item::Name`）。使える文字はルーム名と同じ（`player_name::accepts_char`）。
    T_NAME = "プレイヤー名", "Player name";
    /// 「サイド」の行。自分の希望するサイドを選ぶ（`seat_pick.rs`）。1Pと2Pの値は`T_HUD_SEAT_1`と`T_HUD_SEAT_2`を使う。
    T_SEAT = "サイド", "Side";
    /// 「サイド」の値。1人だけがこれなら相手の希望に合わせ、2人ともこれなら乱数で決める。いつも乱数ではないので「ランダム」とは書かない。
    T_SEAT_ANY = "おまかせ", "Any";
    T_NAME_INPUT_LABEL = "プレイヤー名: ", "Player name: ";
    T_NAME_INPUT_KEYS = "英数字と記号が使えます（「`」「;」「/」は使えません）　Enterで決定　Escでもどる", "Letters, digits, symbols except ` ; /   Enter: Confirm   Esc: Back";
    T_NAME_INPUT_EMPTY = "プレイヤー名が空です。", "The player name is empty.";
    T_NAME_INPUT_DROPPED = "プレイヤー名に「`」「;」「/」は使えません。", "` ; / cannot be used in player names.";
    /// プレイヤー名の画面で`T_ROOM_INPUT_NO_KEYS`の後に出す。名前は変えなくても遊べるのでもどる案内だけにする。
    T_NAME_INPUT_NO_KEYS_NEXT = "Escでもどってください。", "Press Esc to go back.";
    T_ROOM_JOINING = "ルームのサーバーに接続しています。", "Connecting to the room server.";
    /// 観戦者が観戦コードかLANで接続する途中（ルームのサーバーは使わない）。
    T_HOST_JOINING = "ホストに接続しています。", "Connecting to the host.";
    /// 「ルーム 名前 で待機中 12:34」。期限が切れても自動で入り直して待ち続けるので残りではなく待った時間を出す。
    /// 左上の1行に収めるため幅を取る鉤括弧は使わずに空白で区切る。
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
    /// 4408（`FailureKind::Expired`）。ルームの期限（10分）か相手がコードを返す期限（60秒）が切れた。どちらかは分からないので長さは書かない。
    T_ROOM_EXPIRED = "ルームの期限が切れました。", "The room has expired.";
    T_ROOM_PEER_LEFT = "ルームの相手が途中で抜けました。", "The opponent left the room.";
    /// ルームの相手のコードが読めなかった。バージョン違い・範囲の外・作りの誤りにはそれぞれの文（`Event::OtherVersion`など）を使う。
    T_ROOM_BAD_CODE = "ルームの相手から届いたコードを読めませんでした。", "Could not read the code from the opponent in the room.";
    T_ROOM_AGAIN = "「ルームマッチ」を選び直してください。", "Choose \"Room match\" again.";
    /// ランダムマッチ。ルーム名を決めずに来た人どうしで対戦する。内部で割り当てたルーム名は画面にもログにも出さない。
    /// 待機の状態と左上の行の形はルームと同じ。時計は待ち始めてからの時間で、期限が切れて自動で入り直しても0に戻さない。
    T_RANDOM = "ランダムマッチ", "Random match";
    T_RANDOM_WAITING = "ランダムマッチで待機中", "Random match  waiting";
    T_NEXT_RANDOM_WAITING = "相手が来るまでお待ちください。", "Please wait for an opponent.";
    /// 「相手が見つかりました「名前」」。
    T_RANDOM_PEER_OPEN = "相手が見つかりました「", "Opponent found: \"";
    T_RANDOM_PEER_CLOSE = "」", "\"";
    T_RANDOM_LINKING = "見つかった相手と接続しています。", "Connecting to the opponent.";
    T_RANDOM_BUSY_NEXT = "秒ほど待ってから、「ランダムマッチ」を選び直してください。", " seconds, then choose \"Random match\" again.";
    T_RANDOM_AGAIN = "「ランダムマッチ」を選び直してください。", "Choose \"Random match\" again.";
    /// ルーム名がこのツールの決まり（`room::RoomName::parse`）に合わなかった。画面に描けない文字が入っていることがあるので名前そのものは出さない。
    /// 入力の画面は使える文字しか受け付けないので使えない文字の文はふつう出ない。
    T_ROOM_NAME_LONG_OPEN = "ルーム名が長すぎます（", "The room name is too long (max ";
    T_ROOM_NAME_LONG_CLOSE = "文字まで）。", " chars).";
    T_ROOM_NAME_CHAR = "ルーム名に使えない文字（改行や / など）があります。", "The room name has a character not allowed (newline, / etc.).";
    T_ROOM_NAME_DOT = "ルーム名を「.」や「..」にはできません。", "The room name cannot be \".\" or \"..\".";
    /// 使える文字（`RoomName::accepts_char`）の外の文字がある。漢字などは「?」で描かれて相手と同じ名前かを画面で見分けられないので使えない。
    T_ROOM_NAME_ASCII = "ルーム名に「`」「;」「/」は使えません。", "` ; / cannot be used in room names.";
    /// 前後の空白を除いた名前が`w.`・`q.`・`r.`で始まる。観戦用のルーム・ランダムマッチ・ルーム名ごとの一覧に内部で割り当てる名前と重なる。
    T_ROOM_NAME_RESERVED = "「w.」「q.」「r.」で始まるルーム名は使えません。", "Room names starting with \"w.\", \"q.\" or \"r.\" cannot be used.";
    T_ROOM_FIX = "ルーム名を直して、「ルームマッチ」を選び直してください。", "Fix the room name and choose \"Room match\" again.";
    /// 観戦の項目。観戦の「ルームマッチ」は対戦と同じルーム名の入力の画面を使い、題だけをこの文にする。待つ間に選べるのは「観戦をやめる」だけ。
    /// 接続の途中と失敗の1行目は対戦と同じ文（`T_ROOM_JOINING`・`T_ROOM_UNRESPONSIVE`・`T_ROOM_REFUSED`・`other_version_line`）を使い、次にすることだけ観戦用の文にする。
    T_SPECTATE = "観戦", "Watch";
    T_SPECTATE_CANCEL = "観戦をやめる", "Stop watching";
    /// 進行中のランダムマッチの一覧から観戦する試合を選ぶ画面。1行は「1P 名 vs 2P 名　観戦者の数/上限」の形。
    /// 8行に入らない分は上下に「ほか N 件」と出す。満員の行は灰色で選べない。
    T_WATCH_DASH = " ─ ", " ─ ";
    T_WATCH_VS = " vs ", " vs ";
    T_WATCH_EMPTY = "いま観戦できるランダムマッチはありません。", "There are no random matches to watch";
    T_WATCH_LOADING = "一覧を取得しています。", "Loading the list...";
    T_WATCH_FAILED = "一覧を取得できませんでした。もどってやり直してください。", "Could not get the list. Go back and try again.";
    T_WATCH_MORE_UP = "▲ ほか ", "▲ ";
    T_WATCH_MORE_DOWN = "▼ ほか ", "▼ ";
    T_WATCH_MORE_CLOSE = " 件", " more";
    T_KEYS_WATCH = "↑↓ メニューの移動　決定で観戦　キャンセルでもどる", "↑↓ Move   Confirm: Watch   Cancel: Back";
    /// ルーム名ごとの一覧の画面。待機中の人と試合中のペアを並べる。
    /// - 待機中の行: 観戦者の数の列に`T_LOBBY_WAITING`を右寄せで出す
    /// - 試合中の行: ランダムマッチの一覧と同じ形。観戦を許可していないペアは観戦者の数の代わりに`T_LOBBY_NO_WATCH`を出して灰色にする
    ///
    /// 操作の案内はカーソルのある行で替わる（試合中の行は`T_KEYS_WATCH`、「もどる」は`T_KEYS_LOBBY_BACK`）。
    T_LOBBY_WAITING = "待機中", "Waiting";
    T_LOBBY_NO_WATCH = "観戦不可", "No watching";
    T_LOBBY_CREATE = "対戦を募集する", "Host a match";
    /// 観戦で試合中のペアがない。「ルーム「名」で試合中の組はありません。」
    T_LOBBY_NONE_OPEN = "ルーム「", "No matches are being played in room \"";
    T_LOBBY_NONE_CLOSE = "」で試合中の組はありません。", "\".";
    /// 入室に失敗して一覧へ戻したとき（`Menu::return_to_lobby`）の警告。
    T_LOBBY_GONE = "選んだ相手はもう待機していません。", "That player is no longer waiting.";
    /// 一覧の件数の上限（サーバーの`list_full`）。次にすることは`T_ROOM_RENAME`。
    T_LOBBY_FULL = "このルーム名ではこれ以上作成できません。", "No more can be created with this room name.";
    T_KEYS_LOBBY_JOIN = "↑↓ メニューの移動　決定で対戦　キャンセルでもどる", "↑↓ Move   Confirm: Play   Cancel: Back";
    T_KEYS_LOBBY_CREATE = "↑↓ メニューの移動　決定で作成　キャンセルでもどる", "↑↓ Move   Confirm: Create   Cancel: Back";
    T_KEYS_LOBBY_BACK = "↑↓ メニューの移動　決定で確定　キャンセルでもどる", "↑↓ Move   Confirm: Select   Cancel: Back";
    /// 「観戦 名前 で待機中 12:34」。配信する側がルームに来るまで入り直しながら待つ間に出す（`JoinerStatus::waiting_for_caster`）。時計は待った時間。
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
    /// 観戦者が返答を送れなかったか接続しようとして届かなかった。原因は画面から分からないのでログを送ってもらう。
    T_SPECTATE_NO_LINK = "相手と接続できませんでした。", "Could not connect to the player.";
    T_SPECTATE_NO_LINK_NEXT = "zipにしたlogsフォルダを添えて、開発者に伝えてください。", "Please post the logs folder as a zip to GitHub Issues.";
    /// 再戦が続いている途中で観戦に入り、対戦のホストが最後のキャラ選択まで遡って送れなかった（`WatchPlay::awaiting_select`）。
    T_SPECTATE_NEXT_SELECT = "次のキャラ選択から試合が映ります。", "Spectating will start from the next character select.";
    /// 観戦者がEscで止めた。ゲームのポーズを開けない間（ホストのポーズの再現中とマッチ終了時のメニュー）は描画だけのフレームで止め、この文を出す。
    T_SPECTATE_PAUSED = "一時停止中（Escで再開・3秒長押しで観戦を終了）", "Paused (Esc to resume, hold 3s to stop watching)";
    /// マッチの外で観戦者がEscを押している間と、離してから3秒間出す。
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
    /// 接続した直後にホストの左上に出す案内。コピーはメニューの項目ではなくCtrl+Cでする。
    T_SPECTATE_CODE_HINT = "Ctrl+Cで観戦コードをコピーできます。", "Press Ctrl+C to copy the watch code.";
    /// 自分は観戦を許可しているが相手が許可していないとき`T_SPECTATE_CODE_HINT`の代わりに出す案内と、Ctrl+Cを押したときの結果。
    T_SPECTATE_PEER_OFF = "相手が観戦を許可していないので、この試合は観戦できません。", "Your opponent does not allow watching this match.";
    T_SPECTATE_CODE_PEER_OFF = "相手が観戦を許可していないので、観戦コードは作成できません。", "Your opponent does not allow watching, so no watch code was made.";
    T_SPECTATE_CODE_COPIED = "観戦コードをコピーしました。", "Copied the watch code.";
    T_SPECTATE_CODE_HOST_ONLY = "観戦コードはホストの画面でコピーできます。", "Only the host can copy the watch code.";
    /// 観戦コードをクリップボードへ書けなかった（1行目は`T_CLIP_WRITE`）。
    T_SPECTATE_CODE_CLIP_WRITE_NEXT = "もう一度Ctrl+Cを押してください。", "Press Ctrl+C again.";
    /// 同じ失敗を左上の1行に収めた形（接続している間の知らせ。`copy_notice`）。
    T_SPECTATE_CODE_COPY_FAILED = "コピーできませんでした。もう一度Ctrl+Cを押してください。", "Could not copy. Press Ctrl+C again.";
    /// 観戦コードで接続しようとして届かなかった。原因は画面から分からないのでありうる2つ（LANの外・ポートが閉じている）をチェックしてもらう。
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
    /// 相手から届いているのに接続できず、接続の手順が時間切れで作り直された後の左上の3行（`stall_pair`）。理由・次にすること・READMEの項の順。
    /// 1行目には待った時間が入る。接続コードなら期限の残りも入る。ルームは期限が切れても自動で入り直すので残りはない。
    T_STALL_NO_HANDSHAKE = "相手からパケットは届いていますが、接続できません（", "Receiving from opponent, cannot connect (";
    T_STALL_REMAIN = "・残り ", ", left ";
    T_STALL_CLOSE = "）", ")";
    T_STALL_NEXT_CODE = "2人とも待機をやめ、片方が新しいコードを作って、すぐ送ってください。", "Both stop waiting; one creates a new code and sends it at once.";
    T_STALL_NEXT_ROOM = "待機をやめ、「接続コード」の「対戦コード作成」に切り替えてください。", "Stop waiting and switch to \"Create play code\" under \"Connect code\".";
    T_STALL_NEXT_RANDOM = "待機をやめ、「ランダムマッチ」を選び直してください。", "Stop waiting and choose \"Random match\" again.";
    T_STALL_REF = "（README「接続できないとき」5）", "(README \"When you cannot connect\" 5)";
    /// 接続できなかった理由の文（`fail_block`）。ネットワーク種別からの判定（`nat::FailKind`）ごとに違う。日本語の文面は変えない。
    /// 最後の行の番号はREADMEの「接続できないとき」の項。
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

/// キーボード2台を分けるときの左上の行。戻り値: （行数、行）
/// 1行目は次に押してもらうキーの案内、2行目は分けずに遊ぶ操作の案内。キーを離すのを待つ間は離す案内の1行だけ。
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
