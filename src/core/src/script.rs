//! 実機テストの台本を読み取り1 tickずつ進める。
//! 台本は「この画面になったら何tick待って何を押すか」を1行に1段階ずつ書いたテキスト。
//!
//! 1段階の進み方（`Engine::step`）:
//! 1. 条件（`Cond`）が全部そろうまで待つ。`limit` tick待ってもそろわなければ台本を止める。`optional=1`の段階は止めずに飛ばす
//! 2. `wait` tick待つ
//! 3. キーがあれば`hold` tickの間押す
//! 4. 次の段階へ進む
//!
//! 無敵・ライフ・ゲージ・文字の入力などの操作は、3の最初のtick（キーのない段階は2の最後のtick）に効き始める。
//! ここで決めるのは「いつ効くか」だけ。ゲームのメモリへ書くのはDLL。
//! 無敵は後の段階で変えるまで続く。ライフとゲージは1回だけ書く値で、書けないtickの間は`Engine`が残しておく（`take_pending`）。
//!
//! `Engine::step`はゲームのスレッドで毎tick呼ばれるので確保もパニックもしない。`parse`は台本を読み込むときだけなのでヒープを使ってよい。

use crate::input_model::{MATCH_SEND_MASK, keys};
use std::collections::HashMap;
use std::fmt;

/// 台本のパスをローダー（`--script`）からゲームの中のDLLへ渡す環境変数の名前。
/// これで渡した台本はDLLが読んだ後も`logs\`へ移さない。2つのゲームがそれぞれのコピーを持てるようにするため。
pub const PATH_ENV: &str = "HIGANRTOOL_SCRIPT";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Script {
    pub steps: Vec<Step>,
    /// 画面が変わってから2枚目を撮るまでのtick（既定30。0なら撮らない）。
    pub settle: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// 台本ファイルの行番号（1始まり）。
    pub line: u32,
    pub cond: Cond,
    /// 条件を初めて満たしてから押すまでのtick（1以上。既定10）。
    pub wait: u32,
    /// 押すtick数（`p1`/`p2`がある段階だけ。1以上。既定1）。
    pub hold: u32,
    pub p1: u16,
    pub p2: u16,
    /// 条件を待つ上限のtick（既定 1200 = 20秒）。
    pub limit: u32,
    pub shot_pre: bool,
    pub shot_post: bool,
    /// ログに出す短いタグ（空白のない1〜64バイト）。
    pub note: String,
    /// `optional=1`: 条件が`limit` tickの間満たされなくても中止せず、押さずに次の段階へ進む。
    /// 押す段階は押し始めるtickにもう一度条件を見て、崩れていれば飛ばす。
    /// 会話を送るZが、会話の終わった後のメニューの別の項目を決定してしまわないため。
    pub optional: bool,
    /// 無敵にするサイドのビット（`inv=`。`INV_P1` / `INV_P2`）。`Some(0)` = 無敵を切る、`None` = 前の値のまま。
    pub inv: Option<u8>,
    // ここから下の4つは段階が効き始めたときに1回だけ使う。
    pub set: SetOnce,
    /// ルーム名の入力欄へ入力する文字（`type=` / `bs=` / `enter=`）。
    pub typed: Option<Typed>,
    /// 押したことにする数字キー・Tab・Ctrl+C（`digit=` / `tab=` / `copy=`）。
    pub keys: Option<KeyPress>,
    /// キーボードごとの押しているキー（`kbd=`）。
    pub raw: Option<RawKeys>,
}

/// `kbd=`の1台分。`dev`はキーボードの番号、`vks`は押しているキーの仮想キーコード（空 = 全部離す）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RawKeyboard {
    pub dev: u8,
    vks: [u8; RAW_KEYS_MAX],
    len: u8,
}

impl RawKeyboard {
    pub fn vks(&self) -> &[u8] {
        self.vks.get(..usize::from(self.len)).unwrap_or(&[])
    }
}

/// キーボードを複数台つないだときの検証に使う偽のRaw Inputのイベント（`kbd=0:Z,1:LEFT+X`）。
/// OSへは何も送らず、DLLが持つキーボードごとの押下の表（`split_kb::DeviceTable`）を差し替える。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RawKeys {
    boards: [RawKeyboard; RAW_BOARDS_MAX],
    len: u8,
}

impl RawKeys {
    pub fn boards(&self) -> &[RawKeyboard] {
        self.boards.get(..usize::from(self.len)).unwrap_or(&[])
    }
}

/// 1つの`kbd=`に指定できる台の数と1台に指定できるキーの数。
pub const RAW_BOARDS_MAX: usize = 4;
pub const RAW_KEYS_MAX: usize = 6;

/// 押したことにする数字キー・Tab・Ctrl+C。OSへは何も送らない。
/// DLLの`NetPlay::digit_tick`と`NetUi::copy_tick`が読む「押した瞬間」の集合を1 tickだけ差し替える。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyPress {
    /// 押した数字。0〜8 = ディレイをその値にする、9 = ディレイをautoにする。
    pub digit: Option<u8>,
    /// Tab（同期方式の切り替え）。
    pub tab: bool,
    /// Ctrl+C（観戦コードのコピー）。人のクリップボードを使わないよう`clipboard = file`の置き場へ書かせる。
    pub copy: bool,
}

/// `type=`の文字の長さの上限（ルーム名の上限`room::ROOM_NAME_MAX`と同じ）。
pub const TYPED_TEXT_MAX: usize = crate::room::ROOM_NAME_MAX;

/// ルーム名の入力欄へ入力する文字。OSへは入力を送らない。
/// 入力の順はBackspaceを`backspaces`回 → 文字 → `enter`がtrueならEnter。
/// 文字は`room::RoomName::accepts_char`を通るものだけ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Typed {
    pub backspaces: u8,
    text: [u8; TYPED_TEXT_MAX],
    text_len: u8,
    pub enter: bool,
}

impl Typed {
    pub fn text(&self) -> &str {
        // 値を作るのは`get_typed`だけ。ASCIIの文字しか入らない。
        core::str::from_utf8(self.text.get(..usize::from(self.text_len)).unwrap_or(&[]))
            .unwrap_or("")
    }

    /// 入力する文字（UTF-16の単位。`WM_CHAR`の`wParam`と同じ形）の数。
    pub fn unit_count(&self) -> usize {
        usize::from(self.backspaces) + usize::from(self.text_len) + usize::from(self.enter)
    }

    pub fn unit(&self, i: usize) -> Option<u16> {
        let bs = usize::from(self.backspaces);
        let len = usize::from(self.text_len);
        if i < bs {
            Some(crate::room_input::UNIT_BACKSPACE)
        } else if i < bs + len {
            self.text.get(i - bs).map(|&b| u16::from(b))
        } else if i == bs + len && self.enter {
            Some(crate::room_input::UNIT_ENTER)
        } else {
            None
        }
    }
}

/// 無敵にするサイドのビット。bit0 = 1P、bit1 = 2P（DLLのPlayerのアドレスの並びと同じ）。
pub const INV_P1: u8 = 1;
pub const INV_P2: u8 = 2;

/// `life1=` / `life2=`の範囲。ゲームが初期ライフに選べる1〜10と同じ（DLLの`th09_addr::LIFE_MIN` / `LIFE_MAX`）。
/// 0は断る。ゲームがライフを0にするのは負けの処理（`0x0041E5CE`）の中だけなのでここで0にするとラウンドの終わりの処理が呼ばれない恐れがある。
pub const LIFE_SET_MIN: u32 = 1;
pub const LIFE_SET_MAX: u32 = 10;
/// `gauge1=` / `gauge2=`の上限。ゲーム自身がゲージを溜めるときの上限400.0と同じ（`0x0041BCF6 movl $0x43c80000`。DLLの`th09_addr::GAUGE_MAX`）。
pub const GAUGE_SET_MAX: u32 = 400;

/// 1回だけ書くライフとゲージ（添字 0 = 1P、1 = 2P）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SetOnce {
    pub life: [Option<u8>; 2],
    pub gauge: [Option<u16>; 2],
}

impl SetOnce {
    pub fn is_empty(&self) -> bool {
        self.life.iter().all(Option::is_none) && self.gauge.iter().all(Option::is_none)
    }

    /// 後から来た値で上書きする（書いていないフィールドは残す）。
    fn merge(&mut self, newer: SetOnce) {
        for side in 0..2 {
            if let Some(v) = newer.life[side] {
                self.life[side] = Some(v);
            }
            if let Some(v) = newer.gauge[side] {
                self.gauge[side] = Some(v);
            }
        }
    }
}

/// 段階の条件。`Some`のものが全部`Obs`と合ったら満たす。`None`は台本に書いていない条件。値の意味は`Obs`にある。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cond {
    pub scene: Option<u32>,
    pub screen: Option<u32>,
    pub cursor: Option<u32>,
    pub sub: Option<u32>,
    pub trans: Option<u32>,
    pub pause: Option<bool>,
    pub loading: Option<bool>,
    pub demo: Option<bool>,
    pub end_menu: Option<bool>,
    pub menu_flag: Option<bool>,
    /// 会話が読めない間は0と1のどちらを書いても満たさない。
    /// 読めないまま押して会話とメニューを取り違えるより、台本が止まって理由が出る方が安全なため。
    pub talk: Option<bool>,
}

/// DLLがそのtickに読んだ画面の状態。`screen`・`cursor`・`sub`・`trans`はメニュー（場面1）で読めたときだけ`Some`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Obs {
    /// 場面。1 = メニュー、2 = マッチ。
    pub scene: u32,
    /// メニューの画面の番号。1 = タイトル、6 = Match、7 = 難易度、8 = キャラ、16 = マップ。
    pub screen: Option<u32>,
    /// カーソルの位置。何を選んでいるかは画面ごとに違う（縦に並ぶメニューでは一番上が0）。
    pub cursor: Option<u32>,
    /// 画面の中の段階。0 = 画面に入る演出中（入力を読まない）、1 = 操作できる。
    pub sub: Option<u32>,
    /// 画面の切り替え中かどうか。0以外の間は操作を受け付けない。
    pub trans: Option<u32>,
    pub pause: bool,
    pub loading: bool,
    /// タイトルで放っておくと始まるデモの再生中かどうか。
    pub demo: bool,
    /// マッチ終了時のメニューが出ていて会話が走っていないかどうか。trueならZや下がメニューへ届く。
    /// `[0x4A7ECE] != 0`かつ`[[0x4A7E38]+0xE94C]`が会話中でないときにtrue。印が1になるのは場面2の中だけ。
    pub end_menu: bool,
    /// マッチ終了時のメニューの印`[0x4A7ECE]`の下位1バイトが0でないかどうか。会話中でもtrueになる。
    pub menu_flag: bool,
    /// 勝敗の会話が走っているかどうか（ゲーム自身の`0x00404980`と同じ判定）。
    /// 読むのは場面2のときだけ。ほかの場面と、Guiがない・読めないときは`None`。
    pub talk: Option<bool>,
}

/// 台本を読み取れなかった理由。`line`は1始まりの行番号。台本全体に関わる理由（段階が1つもない）なら0。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub line: u32,
    pub msg: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} 行目: {}", self.line, self.msg)
    }
}

fn err(line: u32, msg: impl Into<String>) -> ParseError {
    ParseError {
        line,
        msg: msg.into(),
    }
}

// 台本に書ける数の上限と、書かないときの既定。`MAX_TICK`は`wait`と`hold`の上限（10分）、`MAX_LIMIT`は`limit`の上限（1時間）。
const MAX_TICK: u32 = 36000;
const MAX_LIMIT: u32 = 216000;
const MAX_STEPS: usize = 1000;
const DEFAULT_WAIT: u32 = 10;
const DEFAULT_HOLD: u32 = 1;
const DEFAULT_LIMIT: u32 = 1200;
const DEFAULT_SETTLE: u32 = 30;

struct Fields<'a> {
    map: HashMap<&'a str, &'a str>,
}

impl<'a> Fields<'a> {
    fn parse(line: u32, tokens: &[&'a str]) -> Result<Self, ParseError> {
        let mut map = HashMap::new();
        for tok in tokens {
            let eq = tok
                .find('=')
                .ok_or_else(|| err(line, format!("`=` がない欄です: {tok}")))?;
            let name = &tok[..eq];
            let value = &tok[eq + 1..];
            if map.insert(name, value).is_some() {
                return Err(err(line, format!("{name} が重複しています")));
            }
        }
        Ok(Self { map })
    }

    fn get(&self, name: &str) -> Option<&'a str> {
        self.map.get(name).copied()
    }

    fn contains(&self, name: &str) -> bool {
        self.map.contains_key(name)
    }
}

fn parse_u32(s: &str) -> Option<u32> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u32>().ok()
    }
}

fn get_opt_u32(fields: &Fields, line: u32, name: &str) -> Result<Option<u32>, ParseError> {
    match fields.get(name) {
        None => Ok(None),
        Some(v) => parse_u32(v)
            .map(Some)
            .ok_or_else(|| err(line, format!("{name} の値が数値として読み取り不能: {v}"))),
    }
}

fn get_opt_bool01(fields: &Fields, line: u32, name: &str) -> Result<Option<bool>, ParseError> {
    match fields.get(name) {
        None => Ok(None),
        Some("0") => Ok(Some(false)),
        Some("1") => Ok(Some(true)),
        Some(v) => Err(err(line, format!("{name} は 0 か 1 だけです: {v}"))),
    }
}

fn get_u32_ranged(
    fields: &Fields,
    line: u32,
    name: &str,
    default: u32,
    min: u32,
    max: u32,
) -> Result<u32, ParseError> {
    let v = match fields.get(name) {
        None => default,
        Some(s) => parse_u32(s)
            .ok_or_else(|| err(line, format!("{name} の値が数値として読み取り不能: {s}")))?,
    };
    if v < min || v > max {
        return Err(err(
            line,
            format!("{name} の値が範囲外です（{min}〜{max}）: {v}"),
        ));
    }
    Ok(v)
}

/// キーの名前1つを`MATCH_SEND_MASK`の中のビットにする。peer_sim（検査用の偽の対戦相手）の選択の台本も使う。
pub fn key_by_name(name: &str) -> Option<u16> {
    match name {
        "Z" => Some(keys::Z),
        "X" => Some(keys::X),
        "SHIFT" => Some(keys::SHIFT),
        "ESC" => Some(keys::ESC),
        "CTRL" => Some(keys::CTRL),
        "UP" => Some(keys::UP),
        "DOWN" => Some(keys::DOWN),
        "LEFT" => Some(keys::LEFT),
        "RIGHT" => Some(keys::RIGHT),
        _ => None,
    }
}

/// `p1=` / `p2=`を読む。`0x`の16進かキー名を`+`で連結したもの。`MATCH_SEND_MASK`の外のビットが立っていれば断る。
fn get_keys(fields: &Fields, line: u32, name: &str) -> Result<u16, ParseError> {
    let Some(v) = fields.get(name) else {
        return Ok(0);
    };
    let value = if let Some(hex) = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
        u16::from_str_radix(hex, 16)
            .map_err(|_| err(line, format!("{name} の値が 16 進として読み取り不能: {v}")))?
    } else {
        let mut acc: u16 = 0;
        for part in v.split('+') {
            let bit = key_by_name(part)
                .ok_or_else(|| err(line, format!("{name} に不明なキー名があります: {part}")))?;
            acc |= bit;
        }
        acc
    };
    if value & !MATCH_SEND_MASK != 0 {
        return Err(err(
            line,
            format!("{name} が MATCH_SEND_MASK（{MATCH_SEND_MASK:#06x}）の範囲外です: {v}"),
        ));
    }
    Ok(value)
}

/// `kbd=`のキー名を仮想キーコードにする。`0x41`の形の16進も使える。
fn raw_vk_by_name(name: &str) -> Option<u8> {
    use crate::split_kb::vk;
    match name {
        "Z" => Some(vk::Z),
        "X" => Some(vk::X),
        "SHIFT" => Some(vk::SHIFT),
        "ESC" => Some(vk::ESCAPE),
        "CTRL" => Some(vk::CONTROL),
        "UP" => Some(vk::UP),
        "DOWN" => Some(vk::DOWN),
        "LEFT" => Some(vk::LEFT),
        "RIGHT" => Some(vk::RIGHT),
        "Q" => Some(vk::Q),
        "S" => Some(vk::S),
        "D" => Some(vk::D),
        "R" => Some(vk::R),
        "ENTER" => Some(vk::RETURN),
        "NUM8" => Some(vk::NUMPAD8),
        "NUM2" => Some(vk::NUMPAD2),
        "NUM4" => Some(vk::NUMPAD4),
        "NUM6" => Some(vk::NUMPAD6),
        hex => hex
            .strip_prefix("0x")
            .and_then(|h| u8::from_str_radix(h, 16).ok()),
    }
}

/// `kbd=`を読む。`キーボードの番号:キー+キー`を`,`で並べる。`none`はそのキーボードのキーを全部離す。
/// 同じ番号は1回だけ。不明なキー名は断る。書き間違えると何も起きないだけで誤りに気付けないため。
fn get_raw_keys(fields: &Fields, line: u32) -> Result<Option<RawKeys>, ParseError> {
    let Some(v) = fields.get("kbd") else {
        return Ok(None);
    };
    let mut raw = RawKeys::default();
    for item in v.split(',') {
        let (dev, keys) = item
            .split_once(':')
            .ok_or_else(|| err(line, format!("kbd は 台の番号:キー の形です: {item}")))?;
        let last = crate::split_kb::DEVICES - 1;
        let dev = dev
            .parse::<u8>()
            .ok()
            .filter(|&d| usize::from(d) <= last)
            .ok_or_else(|| err(line, format!("kbd の台の番号は 0〜{last} です: {dev}")))?;
        let mut board = RawKeyboard {
            dev,
            ..RawKeyboard::default()
        };
        if keys != "none" {
            for name in keys.split('+') {
                let vk = raw_vk_by_name(name)
                    .ok_or_else(|| err(line, format!("kbd に不明なキー名があります: {name}")))?;
                let at = usize::from(board.len);
                let slot = board.vks.get_mut(at).ok_or_else(|| {
                    err(
                        line,
                        format!("kbd の 1 台のキーは {RAW_KEYS_MAX} つまでです"),
                    )
                })?;
                *slot = vk;
                board.len += 1;
            }
        }
        if raw.boards().iter().any(|b| b.dev == dev) {
            return Err(err(line, format!("kbd の台 {dev} が重複しています")));
        }
        let at = usize::from(raw.len);
        let slot = raw
            .boards
            .get_mut(at)
            .ok_or_else(|| err(line, format!("kbd の台は {RAW_BOARDS_MAX} つまでです")))?;
        *slot = board;
        raw.len += 1;
    }
    Ok(Some(raw))
}

const KNOWN_STEP_FIELDS: &[&str] = &[
    "scene", "screen", "cursor", "sub", "trans", "pause", "loading", "demo", "endmenu", "menuflag",
    "talk", "optional", "p1", "p2", "hold", "wait", "limit", "shot", "note", "inv", "life1",
    "life2", "gauge1", "gauge2", "type", "bs", "enter", "digit", "tab", "copy", "kbd",
];

/// `digit=` / `tab=` / `copy=`を読む。`digit`は0〜9の1桁だけ、`tab`と`copy`は1だけ。
fn get_keys_press(fields: &Fields, line: u32) -> Result<Option<KeyPress>, ParseError> {
    if !(fields.contains("digit") || fields.contains("tab") || fields.contains("copy")) {
        return Ok(None);
    }
    let mut k = KeyPress::default();
    if let Some(v) = fields.get("digit") {
        let b = v.as_bytes();
        match b {
            [d @ b'0'..=b'9'] => k.digit = Some(d - b'0'),
            _ => {
                return Err(err(
                    line,
                    format!("digit は 0〜9 の 1 桁だけです（0〜8 が遅れの値・9 が auto）: {v}"),
                ));
            }
        }
    }
    match fields.get("tab") {
        None => {}
        Some("1") => k.tab = true,
        Some(v) => return Err(err(line, format!("tab は 1 だけです: {v}"))),
    }
    match fields.get("copy") {
        None => {}
        Some("1") => k.copy = true,
        Some(v) => return Err(err(line, format!("copy は 1 だけです: {v}"))),
    }
    Ok(Some(k))
}

/// `type=` / `bs=` / `enter=`を読む。
/// `type`に入力欄で使えない文字があれば断る。入力欄はその文字を黙って捨てるので書き間違いに気付けないため。
fn get_typed(fields: &Fields, line: u32) -> Result<Option<Typed>, ParseError> {
    if !(fields.contains("type") || fields.contains("bs") || fields.contains("enter")) {
        return Ok(None);
    }
    let mut t = Typed::default();
    if let Some(v) = fields.get("type") {
        let n = v.chars().count();
        if !(1..=TYPED_TEXT_MAX).contains(&n) {
            return Err(err(
                line,
                format!("type の長さが範囲外です（1〜{TYPED_TEXT_MAX} 文字）: {n}"),
            ));
        }
        if let Some(bad) = v.chars().find(|&c| !crate::room::RoomName::accepts_char(c)) {
            return Err(err(
                line,
                format!(
                    "type に入力できない文字があります（半角の英数字と記号だけ。` ; / は不可）: {bad:?}"
                ),
            ));
        }
        for (d, s) in t.text.iter_mut().zip(v.bytes()) {
            *d = s;
        }
        t.text_len = n as u8;
    }
    if fields.contains("bs") {
        t.backspaces = get_u32_ranged(fields, line, "bs", 1, 1, TYPED_TEXT_MAX as u32)? as u8;
    }
    match fields.get("enter") {
        None => {}
        Some("1") => t.enter = true,
        Some(v) => return Err(err(line, format!("enter は 1 だけです: {v}"))),
    }
    Ok(Some(t))
}

/// `inv=`を読む。書き間違いで黙って無敵になったり切れなかったりしないよう`p1` / `p2` / `p1+p2` / `0`の4つだけを受ける。
fn get_inv(fields: &Fields, line: u32) -> Result<Option<u8>, ParseError> {
    match fields.get("inv") {
        None => Ok(None),
        Some("0") => Ok(Some(0)),
        Some("p1") => Ok(Some(INV_P1)),
        Some("p2") => Ok(Some(INV_P2)),
        Some("p1+p2") => Ok(Some(INV_P1 | INV_P2)),
        Some(v) => Err(err(
            line,
            format!("inv は p1 / p2 / p1+p2 / 0 のどれか: {v}"),
        )),
    }
}

fn get_opt_u32_ranged(
    fields: &Fields,
    line: u32,
    name: &str,
    min: u32,
    max: u32,
) -> Result<Option<u32>, ParseError> {
    if !fields.contains(name) {
        return Ok(None);
    }
    get_u32_ranged(fields, line, name, min, min, max).map(Some)
}

fn get_set_once(fields: &Fields, line: u32) -> Result<SetOnce, ParseError> {
    let mut s = SetOnce::default();
    for (side, (life, gauge)) in [("life1", "gauge1"), ("life2", "gauge2")]
        .into_iter()
        .enumerate()
    {
        // 範囲はu8 / u16に収まる。
        s.life[side] =
            get_opt_u32_ranged(fields, line, life, LIFE_SET_MIN, LIFE_SET_MAX)?.map(|v| v as u8);
        s.gauge[side] =
            get_opt_u32_ranged(fields, line, gauge, 0, GAUGE_SET_MAX)?.map(|v| v as u16);
    }
    Ok(s)
}

fn parse_step_line(line: u32, tokens: &[&str]) -> Result<Step, ParseError> {
    let fields = Fields::parse(line, tokens)?;

    if fields.contains("settle") {
        return Err(err(
            line,
            "settle はほかの欄と同じ行に書けません（全体の設定は settle だけの行にしてください）",
        ));
    }
    for name in fields.map.keys() {
        if !KNOWN_STEP_FIELDS.contains(name) {
            return Err(err(line, format!("不明な名前です: {name}")));
        }
    }

    let cond = Cond {
        scene: get_opt_u32(&fields, line, "scene")?,
        screen: get_opt_u32(&fields, line, "screen")?,
        cursor: get_opt_u32(&fields, line, "cursor")?,
        sub: get_opt_u32(&fields, line, "sub")?,
        trans: get_opt_u32(&fields, line, "trans")?,
        pause: get_opt_bool01(&fields, line, "pause")?,
        loading: get_opt_bool01(&fields, line, "loading")?,
        demo: get_opt_bool01(&fields, line, "demo")?,
        end_menu: get_opt_bool01(&fields, line, "endmenu")?,
        menu_flag: get_opt_bool01(&fields, line, "menuflag")?,
        talk: get_opt_bool01(&fields, line, "talk")?,
    };
    let optional = get_opt_bool01(&fields, line, "optional")?.unwrap_or(false);

    let p1 = get_keys(&fields, line, "p1")?;
    let p2 = get_keys(&fields, line, "p2")?;
    let has_keys = p1 != 0 || p2 != 0;

    if fields.contains("hold") && !has_keys {
        return Err(err(line, "p1 も p2 もない行に hold は書けません"));
    }

    let wait = get_u32_ranged(&fields, line, "wait", DEFAULT_WAIT, 1, MAX_TICK)?;
    let hold = if fields.contains("hold") {
        get_u32_ranged(&fields, line, "hold", DEFAULT_HOLD, 1, MAX_TICK)?
    } else {
        DEFAULT_HOLD
    };
    let limit = get_u32_ranged(&fields, line, "limit", DEFAULT_LIMIT, 1, MAX_LIMIT)?;

    let (shot_pre, shot_post) = match fields.get("shot").unwrap_or("both") {
        "pre" => (true, false),
        "post" => (false, true),
        "both" => (true, true),
        "none" => (false, false),
        other => return Err(err(line, format!("shot の値が不明です: {other}"))),
    };

    let note = match fields.get("note") {
        None => String::new(),
        Some(v) => {
            let len = v.len();
            if !(1..=64).contains(&len) {
                return Err(err(
                    line,
                    format!("note の長さが範囲外です（1〜64 バイト）: {len}"),
                ));
            }
            v.to_string()
        }
    };

    let inv = get_inv(&fields, line)?;
    let set = get_set_once(&fields, line)?;
    let typed = get_typed(&fields, line)?;
    let keys = get_keys_press(&fields, line)?;
    let raw = get_raw_keys(&fields, line)?;

    Ok(Step {
        line,
        cond,
        wait,
        hold,
        p1,
        p2,
        limit,
        shot_pre,
        shot_post,
        note,
        optional,
        inv,
        set,
        typed,
        keys,
        raw,
    })
}

pub fn parse(text: &str) -> Result<Script, ParseError> {
    let mut steps = Vec::new();
    let mut settle: Option<u32> = None;

    for (idx, raw_line) in text.lines().enumerate() {
        let line = (idx + 1) as u32;
        let content = match raw_line.find('#') {
            Some(p) => &raw_line[..p],
            None => raw_line,
        };
        let content = content.trim();
        if content.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = content.split_whitespace().collect();

        if tokens.len() == 1 && tokens[0].starts_with("settle=") {
            let value = &tokens[0]["settle=".len()..];
            let v = parse_u32(value).ok_or_else(|| {
                err(
                    line,
                    format!("settle の値が数値として読み取り不能: {value}"),
                )
            })?;
            if settle.is_some() {
                return Err(err(line, "settle が重複しています"));
            }
            settle = Some(v);
            continue;
        }

        let step = parse_step_line(line, &tokens)?;
        if steps.len() >= MAX_STEPS {
            return Err(err(line, format!("段は {MAX_STEPS} までです")));
        }
        steps.push(step);
    }

    if steps.is_empty() {
        return Err(ParseError {
            line: 0,
            msg: "台本に段が 1 つもありません".to_string(),
        });
    }

    Ok(Script {
        steps,
        settle: settle.unwrap_or(DEFAULT_SETTLE),
    })
}

// ---- ステートマシン（Engine） ----

// 撮影する理由のビット。1つのtickに複数立つことがある（`Out::shot`）。
/// 台本の最初のtick。
pub const START: u8 = 1;
/// 押し始める直前のtick。
pub const PRE: u8 = 2;
/// 押す最後のtick。
pub const POST: u8 = 4;
/// 場面・メニューの画面・一時停止のどれかが変わったtick。
pub const TRANSITION: u8 = 8;
/// `TRANSITION`から`settle` tick後（画面が落ち着いた2枚目）。
pub const SETTLE: u8 = 16;
/// 条件が満たされずに台本が止まったtick。
pub const ABORT: u8 = 32;
/// 台本が終わったtick。
pub const END: u8 = 64;
/// キーのない段階の待ちの最後のtick。
pub const WAIT: u8 = 128;

/// 1 tick分の出力。`feed`はゲームへ渡す1Pと2Pの入力ワード。
/// 台本が終わるか止まると`feed`は`None`になる。その後は元のpoll_allに戻してゲーム自身に入力を読ませる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Out {
    pub feed: Option<(u16, u16)>,
    pub shot: u8,
    pub step: u16,
    /// このtickに無敵にするサイド。台本が終わるか止まったtickからは0。
    pub inv: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running { step: u16 },
    Done,
    Aborted { step: u16, line: u32 },
}

/// 段階の中の今の位置。`fails`は条件を満たさなかったtickの数。`remaining`は今のtickを含む残りのtick数（1以上）。
/// 始まったtickの番号ではなく残りの数で持つので桁あふれしない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    WaitCond { fails: u32 },
    Waiting { remaining: u32 },
    Holding { remaining: u32 },
}

enum Terminal {
    Done,
    Aborted { step: u16, line: u32 },
}

pub struct Engine {
    script: Script,
    index: usize,
    phase: Phase,
    first_tick: bool,
    /// 前のtickの (scene, screen, pause)。画面が変わったかどうかを見る。
    prev_key: (u32, Option<u32>, bool),
    /// 2枚目（`SETTLE`）を撮るまでの残りのtick数。1なら次のtickで撮る。
    settle_pending: Option<u32>,
    terminal: Option<Terminal>,
    inv: u8,
    /// 効き始めたがDLLがまだ書いていないライフとゲージ。
    pending: SetOnce,
    // 下の3つは効き始めたがDLLがまだ取り出していない操作。取り出す前に次の段階の操作が効き始めたら置き換わる。
    typed: Option<Typed>,
    keys: Option<KeyPress>,
    raw: Option<RawKeys>,
}

impl Engine {
    pub fn new(script: Script) -> Self {
        Self {
            index: 0,
            phase: Phase::WaitCond { fails: 0 },
            first_tick: true,
            prev_key: (0, None, false),
            settle_pending: None,
            terminal: None,
            inv: 0,
            pending: SetOnce::default(),
            typed: None,
            keys: None,
            raw: None,
            script,
        }
    }

    /// 効き始めた数字キー・Tab・Ctrl+Cの押下を1回だけ取り出す。
    pub fn take_keys(&mut self) -> Option<KeyPress> {
        if self.terminal.is_some() {
            return None;
        }
        self.keys.take()
    }

    /// 効き始めたキーボードごとの押下を1回だけ取り出す。
    pub fn take_raw(&mut self) -> Option<RawKeys> {
        if self.terminal.is_some() {
            return None;
        }
        self.raw.take()
    }

    /// 効き始めた文字を1回だけ取り出す。
    pub fn take_typed(&mut self) -> Option<Typed> {
        if self.terminal.is_some() {
            return None;
        }
        self.typed.take()
    }

    /// 今無敵にするサイド。台本が終わるか止まったら0。
    pub fn inv(&self) -> u8 {
        if self.terminal.is_some() { 0 } else { self.inv }
    }

    pub fn pending(&self) -> SetOnce {
        self.pending
    }

    /// ライフとゲージを書けるサイド（`writable[0]` = 1P、`[1]` = 2P）の分だけ取り出す。書けないサイドの分は次のtickへ残す。
    pub fn take_pending(&mut self, writable: [bool; 2]) -> SetOnce {
        let mut out = SetOnce::default();
        if self.terminal.is_some() {
            return out;
        }
        for (side, ok) in writable.into_iter().enumerate() {
            if ok {
                out.life[side] = self.pending.life[side].take();
                out.gauge[side] = self.pending.gauge[side].take();
            }
        }
        out
    }

    /// 残っているライフとゲージを全部捨てて返す。書けないまま台本が終わった分をログに残すため。
    pub fn discard_pending(&mut self) -> SetOnce {
        core::mem::take(&mut self.pending)
    }

    /// 今の段階の操作（無敵・ライフ・文字など）を効かせる。
    /// 呼ぶのはキーを押し始めるtick。キーのない段階では`wait`の最後のtick。
    fn activate(&mut self) {
        let Some(st) = self.script.steps.get(self.index) else {
            return;
        };
        if let Some(v) = st.inv {
            self.inv = v;
        }
        let set = st.set;
        let typed = st.typed;
        let keys = st.keys;
        let raw = st.raw;
        self.pending.merge(set);
        if typed.is_some() {
            self.typed = typed;
        }
        if keys.is_some() {
            self.keys = keys;
        }
        if raw.is_some() {
            self.raw = raw;
        }
    }

    pub fn status(&self) -> Status {
        match &self.terminal {
            Some(Terminal::Done) => Status::Done,
            Some(Terminal::Aborted { step, line }) => Status::Aborted {
                step: *step,
                line: *line,
            },
            None => Status::Running {
                step: self.index.min(self.script.steps.len()) as u16,
            },
        }
    }

    /// 画面が変わったかどうかを見て`START`・`TRANSITION`・`SETTLE`のビットを作る。
    /// 2枚目の予約は先に1 tick進める。後にするとこのtickに画面が変わって作った予約まで進めてしまう。
    fn screen_bits(&mut self, obs: &Obs) -> u8 {
        let mut shot = 0u8;
        let cur_key = (obs.scene, obs.screen, obs.pause);

        if let Some(n) = self.settle_pending {
            if n <= 1 {
                shot |= SETTLE;
                self.settle_pending = None;
            } else {
                self.settle_pending = Some(n - 1);
            }
        }

        if self.first_tick {
            shot |= START;
            self.first_tick = false;
        } else if cur_key != self.prev_key {
            shot |= TRANSITION;
            self.settle_pending = if self.script.settle > 0 {
                Some(self.script.settle)
            } else {
                None
            };
        }
        self.prev_key = cur_key;
        shot
    }

    pub fn step(&mut self, obs: &Obs) -> Out {
        if self.terminal.is_some() {
            return Out {
                feed: None,
                shot: 0,
                step: self.status_step(),
                inv: 0,
            };
        }

        let mut shot = self.screen_bits(obs);

        if self.index >= self.script.steps.len() {
            // 最後の段階が終わった次のtickで台本を終える。
            shot |= END;
            self.terminal = Some(Terminal::Done);
            return Out {
                feed: None,
                shot,
                step: self.script.steps.len() as u16,
                inv: 0,
            };
        }

        let i = self.index;
        let cond = self.script.steps[i].cond;
        let wait = self.script.steps[i].wait;
        let hold = self.script.steps[i].hold;
        let limit = self.script.steps[i].limit;
        let p1 = self.script.steps[i].p1;
        let p2 = self.script.steps[i].p2;
        let shot_pre = self.script.steps[i].shot_pre;
        let shot_post = self.script.steps[i].shot_post;
        let line = self.script.steps[i].line;
        let optional = self.script.steps[i].optional;
        let has_keys = p1 != 0 || p2 != 0;

        let feed;
        match self.phase {
            Phase::WaitCond { fails } => {
                if matches_cond(&cond, obs) {
                    feed = Some((0u16, 0u16));
                    if wait == 1 {
                        shot |= self.finish_wait(has_keys, hold, shot_pre, shot_post);
                    } else {
                        self.phase = Phase::Waiting {
                            remaining: wait - 1,
                        };
                    }
                } else {
                    let fails = fails.saturating_add(1);
                    if fails >= limit && optional {
                        // `optional`の段階は飛ばす（会話が出ないマッチでも台本が止まらないように）。このtickは何も押さない。
                        self.advance_step();
                    } else if fails >= limit {
                        shot |= ABORT;
                        self.terminal = Some(Terminal::Aborted {
                            step: i as u16,
                            line,
                        });
                        return Out {
                            feed: None,
                            shot,
                            step: i as u16,
                            inv: 0,
                        };
                    } else {
                        self.phase = Phase::WaitCond { fails };
                    }
                    feed = Some((0u16, 0u16));
                }
            }
            Phase::Waiting { remaining } => {
                feed = Some((0u16, 0u16));
                if remaining > 1 {
                    self.phase = Phase::Waiting {
                        remaining: remaining - 1,
                    };
                } else {
                    shot |= self.finish_wait(has_keys, hold, shot_pre, shot_post);
                }
            }
            Phase::Holding { remaining } => {
                let first = remaining == hold;
                if first && optional && !matches_cond(&cond, obs) {
                    // 待っている間に条件が崩れたので押さずに飛ばす（会話が終わってメニューだけになったときなど）。
                    feed = Some((0u16, 0u16));
                    self.advance_step();
                } else {
                    if first {
                        self.activate();
                    }
                    feed = Some((p1 & MATCH_SEND_MASK, p2 & MATCH_SEND_MASK));
                    if remaining > 1 {
                        self.phase = Phase::Holding {
                            remaining: remaining - 1,
                        };
                    } else {
                        if shot_post {
                            shot |= POST;
                        }
                        self.advance_step();
                    }
                }
            }
        }

        Out {
            feed,
            shot,
            step: i as u16,
            inv: self.inv,
        }
    }

    /// `wait`の最後のtickの処理。キーがある段階は次のtickから押す。ない段階は次の段階へ進む。
    fn finish_wait(&mut self, has_keys: bool, hold: u32, shot_pre: bool, shot_post: bool) -> u8 {
        let mut shot = 0u8;
        if has_keys {
            if shot_pre {
                shot |= PRE;
            }
            self.phase = Phase::Holding { remaining: hold };
        } else {
            if shot_post {
                shot |= WAIT;
            }
            // `activate`は今の段階を見るので段階を進める前に呼ぶ。
            self.activate();
            self.advance_step();
        }
        shot
    }

    fn advance_step(&mut self) {
        self.index = self.index.saturating_add(1);
        self.phase = Phase::WaitCond { fails: 0 };
    }

    fn status_step(&self) -> u16 {
        match &self.terminal {
            Some(Terminal::Done) => self.script.steps.len() as u16,
            Some(Terminal::Aborted { step, .. }) => *step,
            None => self.index.min(self.script.steps.len()) as u16,
        }
    }
}

fn matches_cond(cond: &Cond, obs: &Obs) -> bool {
    if let Some(x) = cond.scene
        && obs.scene != x
    {
        return false;
    }
    if let Some(x) = cond.screen
        && obs.screen != Some(x)
    {
        return false;
    }
    if let Some(x) = cond.cursor
        && obs.cursor != Some(x)
    {
        return false;
    }
    if let Some(x) = cond.sub
        && obs.sub != Some(x)
    {
        return false;
    }
    if let Some(x) = cond.trans
        && obs.trans != Some(x)
    {
        return false;
    }
    if let Some(b) = cond.pause
        && obs.pause != b
    {
        return false;
    }
    if let Some(b) = cond.loading
        && obs.loading != b
    {
        return false;
    }
    if let Some(b) = cond.demo
        && obs.demo != b
    {
        return false;
    }
    if let Some(b) = cond.end_menu
        && obs.end_menu != b
    {
        return false;
    }
    if let Some(b) = cond.menu_flag
        && obs.menu_flag != b
    {
        return false;
    }
    // 読めないとき（`None`）は0と1のどちらの条件も満たさない。
    if let Some(b) = cond.talk
        && obs.talk != Some(b)
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs_scene(scene: u32) -> Obs {
        Obs {
            scene,
            screen: None,
            cursor: None,
            sub: None,
            trans: None,
            pause: false,
            loading: false,
            demo: false,
            end_menu: false,
            menu_flag: false,
            talk: None,
        }
    }

    // ---- parse: 正常系 ----

    #[test]
    fn parse_defaults() {
        let s = parse("scene=1\n").expect("parse");
        assert_eq!(s.settle, 30);
        assert_eq!(s.steps.len(), 1);
        let st = &s.steps[0];
        assert_eq!(st.wait, 10);
        assert_eq!(st.hold, 1);
        assert_eq!(st.limit, 1200);
        assert!(st.shot_pre && st.shot_post);
        assert_eq!(st.p1, 0);
        assert_eq!(st.p2, 0);
        assert_eq!(st.note, "");
    }

    #[test]
    fn parse_strips_comments_and_blank_lines() {
        let text = "\n  # comment only\nscene=1 note=a # trailing comment\n\n";
        let s = parse(text).expect("parse");
        assert_eq!(s.steps.len(), 1);
        assert_eq!(s.steps[0].note, "a");
        assert_eq!(s.steps[0].line, 3);
    }

    #[test]
    fn parse_key_combo() {
        let s = parse("scene=1 p1=Z+DOWN\n").expect("parse");
        assert_eq!(s.steps[0].p1, keys::Z | keys::DOWN);
    }

    #[test]
    fn parse_settle_line() {
        let s = parse("settle=5\nscene=1\n").expect("parse");
        assert_eq!(s.settle, 5);
        assert_eq!(s.steps.len(), 1);
    }

    #[test]
    fn parse_endmenu_condition() {
        let s = parse("scene=2 endmenu=1 p1=DOWN\nscene=2 endmenu=0\nscene=2\n").expect("parse");
        let v: Vec<_> = s.steps.iter().map(|st| st.cond.end_menu).collect();
        assert_eq!(v, vec![Some(true), Some(false), None]);
    }

    // ---- parse: 否定系 ----

    #[test]
    fn parse_rejects_bad_lines_at_their_line_number() {
        // (名前, 台本, エラーの行番号)
        let rows = [
            ("endmenu=2", "scene=2\nendmenu=2\n", 2),
            ("endmenu=true", "scene=2\nendmenu=true\n", 2),
            ("endmenuの値が空", "scene=2\nendmenu=\n", 2),
            ("endmenu=-1", "scene=2\nendmenu=-1\n", 2),
            ("送れないビット（ENTER）", "scene=1 p1=0x1000\n", 1),
            ("送れないビット（P・Home）", "scene=1 p2=0x0800\n", 1),
            ("wait=0", "scene=1 wait=0\n", 1),
            ("キーの無いhold", "scene=1 hold=2\n", 1),
            ("知らないフィールド名", "scene=1 scean=1\n", 1),
            ("settleとほかのフィールド", "settle=5 scene=1\n", 1),
            ("settleが2回", "settle=5\nsettle=6\nscene=1\n", 2),
            ("ステップが0個", "settle=5\n# comment only\n", 0),
            ("=が無い", "scene\n", 1),
            ("フィールドの重複", "scene=1 scene=2\n", 1),
            ("limit=0", "scene=1 limit=0\n", 1),
        ];
        for (name, text, line) in rows {
            let e = parse(text).expect_err(name);
            assert_eq!(e.line, line, "{name}: {e}");
        }
    }

    #[test]
    fn parse_accepts_ctrl_by_name_and_hex() {
        let s = parse("scene=1 p1=CTRL+Z\nscene=1 p2=0x0100\n").expect("parse");
        assert_eq!(s.steps[0].p1, keys::CTRL | keys::Z);
        assert_eq!(s.steps[1].p2, keys::CTRL);
    }

    // ---- Engine: 進み方 ----

    #[test]
    fn engine_waits_until_condition_then_enters_wait_phase() {
        let script = parse("scene=2 wait=3\n").unwrap();
        let mut eng = Engine::new(script);

        let out1 = eng.step(&obs_scene(1)); // 条件を満たさない
        assert_eq!(out1.feed, Some((0, 0)));
        assert_eq!(out1.shot, START);
        assert_eq!(out1.step, 0);

        let out2 = eng.step(&obs_scene(1)); // まだ満たさない
        assert_eq!(out2.feed, Some((0, 0)));
        assert_eq!(out2.shot, 0);

        let out3 = eng.step(&obs_scene(2)); // 満たす（t0）。wait=3なのでWait区間へ
        assert_eq!(out3.feed, Some((0, 0)));
        assert_eq!(out3.shot, TRANSITION); // sceneが1→2で変わった
    }

    #[test]
    fn engine_pre_and_post_fire_at_exact_ticks() {
        let script = parse("scene=1 p1=Z wait=3 hold=2\n").unwrap();
        let mut eng = Engine::new(script);
        let o = obs_scene(1); // 最初から条件を満たす（t0 = tick1）

        let out1 = eng.step(&o);
        assert_eq!(out1.feed, Some((0, 0)));
        assert_eq!(out1.shot, START);

        let out2 = eng.step(&o);
        assert_eq!(out2.feed, Some((0, 0)));
        assert_eq!(out2.shot, 0);

        let out3 = eng.step(&o);
        assert_eq!(out3.feed, Some((0, 0)));
        assert_eq!(out3.shot, PRE);

        let out4 = eng.step(&o);
        assert_eq!(out4.feed, Some((keys::Z, 0)));
        assert_eq!(out4.shot, 0);

        let out5 = eng.step(&o);
        assert_eq!(out5.feed, Some((keys::Z, 0)));
        assert_eq!(out5.shot, POST);

        let out6 = eng.step(&o);
        assert_eq!(out6.feed, None);
        assert_eq!(out6.shot, END);
        assert_eq!(eng.status(), Status::Done);
    }

    #[test]
    fn engine_aborts_when_limit_reached() {
        let script = parse("scene=99 limit=3\n").unwrap();
        let mut eng = Engine::new(script);

        let out1 = eng.step(&obs_scene(1));
        assert_eq!(out1.feed, Some((0, 0)));
        let out2 = eng.step(&obs_scene(1));
        assert_eq!(out2.feed, Some((0, 0)));
        let out3 = eng.step(&obs_scene(1)); // 3回目の不一致でlimitに達する
        assert_eq!(out3.feed, None);
        assert_eq!(out3.shot, ABORT);
        assert_eq!(out3.step, 0);
        assert_eq!(eng.status(), Status::Aborted { step: 0, line: 1 });

        let out4 = eng.step(&obs_scene(99));
        assert_eq!(out4.feed, None);
        assert_eq!(out4.shot, 0);
    }

    #[test]
    fn engine_keyless_step_shoots_wait_then_advances() {
        let script = parse("scene=1 wait=2\nscene=1 wait=1 note=b\n").unwrap();
        let mut eng = Engine::new(script);
        let o = obs_scene(1);

        let out1 = eng.step(&o); // t0 (段階0)
        assert_eq!(out1.feed, Some((0, 0)));
        let out2 = eng.step(&o); // t0+wait-1 (段階0)。WAITが立ち、段階1へ。
        assert_eq!(out2.feed, Some((0, 0)));
        assert_eq!(out2.shot, WAIT);
        assert_eq!(out2.step, 0);

        let out3 = eng.step(&o); // 段階1: wait=1なのでこのtickがそのまま最後。
        assert_eq!(out3.feed, Some((0, 0)));
        assert_eq!(out3.shot, WAIT);
        assert_eq!(out3.step, 1);
    }

    #[test]
    fn engine_settle_reservation_is_replaced_by_new_transition() {
        let script = parse("settle=3\nscene=1 wait=1000\n").unwrap();
        let mut eng = Engine::new(script);

        eng.step(&obs_scene(1)); // tick1: START（t0）
        let a = eng.step(&obs_scene(2)); // tick2: scene 1→2でTRANSITION。settle_pending=3
        assert_eq!(a.shot, TRANSITION);
        let b = eng.step(&obs_scene(2)); // tick3: 変化なし。settle_pending=2
        assert_eq!(b.shot, 0);
        // 本来はtick4でSETTLEが立つ。ここで新しい遷移が来て置き換わる。
        let c = eng.step(&obs_scene(3)); // tick4: scene 2→3でTRANSITION。旧予約は消える。
        assert_eq!(c.shot, TRANSITION);
        assert_eq!(
            c.shot & SETTLE,
            0,
            "古い予約の SETTLE が紛れ込んではいけない"
        );

        let d = eng.step(&obs_scene(3)); // tick5
        assert_eq!(d.shot, 0);
        let e = eng.step(&obs_scene(3)); // tick6
        assert_eq!(e.shot, 0);
        let f = eng.step(&obs_scene(3)); // tick7 = tick4(遷移) + settle(3)
        assert_eq!(f.shot, SETTLE);
    }

    #[test]
    fn engine_end_fires_exactly_once_and_step_is_len_after_done() {
        let script = parse("scene=1 wait=1\n").unwrap();
        let mut eng = Engine::new(script);
        let o = obs_scene(1);

        eng.step(&o); // 段階0完了（wait=1なのでこのtickで完了、キーなしなので即次へ）
        let end_out = eng.step(&o); // Doneへのtick
        assert_eq!(end_out.shot, END);
        assert_eq!(end_out.feed, None);
        assert_eq!(end_out.step, 1);

        let after = eng.step(&o); // Doneの後
        assert_eq!(after.shot, 0);
        assert_eq!(after.feed, None);
        assert_eq!(after.step, 1);
        assert_eq!(eng.status(), Status::Done);
    }

    #[test]
    fn cond_some_does_not_match_obs_none() {
        let cond = Cond {
            screen: Some(1),
            ..Default::default()
        };
        let obs = Obs {
            scene: 1,
            screen: None,
            cursor: None,
            sub: None,
            trans: None,
            pause: false,
            loading: false,
            demo: false,
            end_menu: false,
            menu_flag: false,
            talk: None,
        };
        assert!(!matches_cond(&cond, &obs));
    }

    #[test]
    fn engine_endmenu_gates_the_press() {
        let script =
            parse("scene=2 endmenu=1 wait=2 p1=DOWN\nscene=2 endmenu=0 wait=1 p1=Z\n").unwrap();
        let mut eng = Engine::new(script);
        let with = |end_menu: bool| Obs {
            end_menu,
            ..obs_scene(2)
        };
        for _ in 0..5 {
            let o = eng.step(&with(false));
            assert_eq!((o.feed, o.step), (Some((0, 0)), 0));
        }
        assert_eq!(eng.step(&with(true)).feed, Some((0, 0)));
        assert_eq!(eng.step(&with(true)).feed, Some((0, 0)));
        let o = eng.step(&with(true));
        assert_eq!(o.feed, Some((keys::DOWN, 0)));
        let o = eng.step(&with(true));
        assert_eq!((o.feed, o.step), (Some((0, 0)), 1));
        let o = eng.step(&with(false)); // wait=1: 条件を満たしたtickがPRE、次がZ
        assert_eq!(o.feed, Some((0, 0)));
        assert_eq!(eng.step(&with(false)).feed, Some((keys::Z, 0)));
    }

    #[test]
    fn parse_talk_menuflag_and_optional() {
        let s = parse(
            "scene=2 talk=1 optional=1 p1=Z\nscene=2 talk=0 menuflag=1\nscene=2 optional=0\nscene=2\n",
        )
        .expect("parse");
        let v: Vec<_> = s
            .steps
            .iter()
            .map(|st| (st.cond.talk, st.cond.menu_flag, st.optional))
            .collect();
        assert_eq!(
            v,
            vec![
                (Some(true), None, true),
                (Some(false), Some(true), false),
                (None, None, false),
                (None, None, false)
            ]
        );
        for bad in [
            "talk=2",
            "talk=",
            "menuflag=yes",
            "optional=-1",
            "optional=2",
        ] {
            let e = parse(&format!("scene=2\n{bad}\n")).expect_err(bad);
            assert_eq!(e.line, 2, "{bad}: {e}");
        }
    }

    #[test]
    fn cond_talk_is_never_true_when_unreadable() {
        let with = |talk: Option<bool>, menu_flag: bool| Obs {
            talk,
            menu_flag,
            ..obs_scene(2)
        };
        let talk1 = Cond {
            talk: Some(true),
            ..Default::default()
        };
        let talk0 = Cond {
            talk: Some(false),
            ..Default::default()
        };
        assert!(matches_cond(&talk1, &with(Some(true), false)));
        assert!(!matches_cond(&talk1, &with(Some(false), true)));
        assert!(
            !matches_cond(&talk1, &with(None, true)),
            "読めないのに talk=1"
        );
        assert!(matches_cond(&talk0, &with(Some(false), false)));
        assert!(!matches_cond(&talk0, &with(Some(true), false)));
        assert!(
            !matches_cond(&talk0, &with(None, false)),
            "読めないのに talk=0"
        );
        let flag = Cond {
            menu_flag: Some(true),
            ..Default::default()
        };
        assert!(matches_cond(&flag, &with(Some(true), true)));
        assert!(matches_cond(&flag, &with(None, true)));
        assert!(!matches_cond(&flag, &with(Some(false), false)));
    }

    #[test]
    fn engine_optional_step_skips_instead_of_aborting_and_rechecks_at_press() {
        let talk = |on: bool| Obs {
            talk: Some(on),
            ..obs_scene(2)
        };
        let script =
            parse("scene=2 talk=1 optional=1 limit=3 p1=DOWN\nscene=2 wait=1 p1=Z\n").unwrap();
        let mut eng = Engine::new(script);
        for k in 0..3 {
            let o = eng.step(&talk(false));
            assert_eq!(o.feed, Some((0, 0)), "k={k}");
            assert_eq!(o.shot & ABORT, 0, "k={k}: 中止した");
        }
        assert_eq!(eng.status(), Status::Running { step: 1 });
        eng.step(&talk(false)); // 段階1のwait=1（PRE）
        assert_eq!(eng.step(&talk(false)).feed, Some((keys::Z, 0)));
        let script = parse("scene=2 talk=1 optional=1 wait=2 p1=Z\nscene=2 wait=1\n").unwrap();
        let mut eng = Engine::new(script);
        eng.step(&talk(true));
        eng.step(&talk(true));
        assert_eq!(eng.step(&talk(true)).feed, Some((keys::Z, 0)));
        let mut eng =
            Engine::new(parse("scene=2 talk=1 optional=1 wait=2 p1=Z\nscene=2 wait=1\n").unwrap());
        eng.step(&talk(true)); // t0
        eng.step(&talk(true)); // waitの最後
        let o = eng.step(&talk(false)); // 押し始めるtickに条件が崩れている
        assert_eq!(o.feed, Some((0, 0)), "崩れたのに押した");
        assert_eq!(eng.status(), Status::Running { step: 1 });
        let mut eng = Engine::new(parse("scene=2 talk=1 limit=2 p1=Z\n").unwrap());
        eng.step(&talk(false));
        let o = eng.step(&talk(false));
        assert_eq!(o.shot & ABORT, ABORT);
        assert!(matches!(eng.status(), Status::Aborted { .. }));
    }

    // ---- マッチの状態の操作（inv / life / gauge） ----

    #[test]
    fn parse_state_ops() {
        let s = parse(
            "inv=p1\ninv=p2\ninv=p1+p2 life1=1 gauge2=400\ninv=0 life2=10 gauge1=0\nscene=1\n",
        )
        .expect("parse");
        let inv: Vec<_> = s.steps.iter().map(|st| st.inv).collect();
        assert_eq!(inv, vec![Some(1), Some(2), Some(3), Some(0), None]);
        assert_eq!(s.steps[2].set.life, [Some(1), None]);
        assert_eq!(s.steps[2].set.gauge, [None, Some(400)]);
        assert_eq!(s.steps[3].set.life, [None, Some(10)]);
        assert_eq!(s.steps[3].set.gauge, [Some(0), None]);
        assert!(s.steps[4].set.is_empty());
    }

    #[test]
    fn parse_rejects_bad_state_ops() {
        for bad in [
            "inv=p3",
            "inv=",
            "inv=p2+p1",
            "inv=P1",
            "inv=1",
            "life1=11",
            "life1=0",
            "life2=",
            "gauge1=401",
            "gauge2=-1",
            "gauge1=1.5",
            "lif1=3",
            "gauge3=1",
            "life1=3 life1=4",
        ] {
            let text = format!("scene=1\n{bad}\n");
            let e = parse(&text).expect_err(bad);
            assert_eq!(e.line, 2, "{bad}: {e}");
        }
        parse("life1=10 life2=1 gauge1=400 gauge2=0\n").expect("境目の内側");
    }

    #[test]
    fn engine_inv_starts_at_the_press_tick_and_lasts_until_changed() {
        let script =
            parse("scene=1 wait=2 p1=Z hold=2 inv=p1+p2\nscene=1 wait=2\nscene=1 wait=1 inv=0\n")
                .unwrap();
        let mut eng = Engine::new(script);
        let o = obs_scene(1);
        let invs: Vec<u8> = (0..8).map(|_| eng.step(&o).inv).collect();
        // tick 0〜1: 段階0のwait。tick 2〜3: 押す。tick 4〜5: 段階1のwait。tick 6: 段階2はwait=1なのでそのtickにinv=0が効く。tick 7: Done。
        assert_eq!(invs, vec![0, 0, 3, 3, 3, 3, 0, 0]);
        assert_eq!(eng.status(), Status::Done);
        assert_eq!(eng.inv(), 0);
    }

    #[test]
    fn engine_keyless_inv_starts_at_the_end_of_wait_and_stops_on_abort() {
        let script = parse("scene=1 wait=3 inv=p2\nscene=9 limit=2\n").unwrap();
        let mut eng = Engine::new(script);
        let a = eng.step(&obs_scene(1)).inv; // t0
        let b = eng.step(&obs_scene(1)).inv;
        let c = eng.step(&obs_scene(1)).inv; // t0 + wait − 1
        assert_eq!((a, b, c), (0, 0, INV_P2));
        assert_eq!(eng.step(&obs_scene(1)).inv, INV_P2); // 段階1の条件待ち（1回目の不一致）
        assert_eq!(eng.inv(), INV_P2);
        let stop = eng.step(&obs_scene(1)); // 2回目の不一致で止まる
        assert_eq!((stop.shot & ABORT, stop.inv), (ABORT, 0));
        assert_eq!(eng.inv(), 0);
    }

    #[test]
    fn engine_one_shot_values_are_taken_once_and_carried_over() {
        let script = parse(
            "scene=1 wait=1 life1=1 gauge2=300\nscene=1 wait=1 gauge2=400\nscene=1 wait=50\n",
        )
        .unwrap();
        let mut eng = Engine::new(script);
        let o = obs_scene(1);
        eng.step(&o); // 段階0のwait=1のtickに効く
        assert_eq!(eng.pending().life, [Some(1), None]);
        assert_eq!(eng.pending().gauge, [None, Some(300)]);
        let t = eng.take_pending([true, false]);
        assert_eq!((t.life, t.gauge), ([Some(1), None], [None, None]));
        assert_eq!(eng.pending().gauge, [None, Some(300)]);
        assert!(eng.take_pending([true, false]).is_empty());
        eng.step(&o);
        assert_eq!(eng.pending().gauge, [None, Some(400)]);
        eng.step(&o);
        let t = eng.take_pending([true, true]);
        assert_eq!((t.life, t.gauge), ([None, None], [None, Some(400)]));
        assert!(eng.take_pending([true, true]).is_empty(), "2 回取り出せた");
        assert!(eng.pending().is_empty());
    }

    #[test]
    fn engine_pending_is_not_taken_after_done_but_can_be_discarded() {
        let script = parse("scene=1 wait=1 life2=3\n").unwrap();
        let mut eng = Engine::new(script);
        let o = obs_scene(1);
        eng.step(&o);
        assert!(eng.take_pending([false, false]).is_empty());
        eng.step(&o); // Done
        assert_eq!(eng.status(), Status::Done);
        assert!(eng.take_pending([true, true]).is_empty());
        assert_eq!(eng.discard_pending().life, [None, Some(3)]);
        assert!(eng.pending().is_empty());
    }

    #[test]
    fn typed_fields_parse_and_are_taken_once_when_the_step_takes_effect() {
        let s = parse(
            "scene=1 wait=2 bs=2 type=Ab-_9 enter=1\nscene=1 wait=1 type=x\nscene=1 wait=1\n",
        )
        .unwrap();
        let t = s.steps[0].typed.unwrap();
        assert_eq!((t.backspaces, t.text(), t.enter), (2, "Ab-_9", true));
        let units: Vec<u16> = (0..t.unit_count()).filter_map(|i| t.unit(i)).collect();
        assert_eq!(units, vec![0x08, 0x08, 0x41, 0x62, 0x2D, 0x5F, 0x39, 0x0D]);
        assert_eq!(t.unit(t.unit_count()), None);
        assert_eq!(s.steps[2].typed, None, "文字の欄が無い段");
        for (line, bs, text, enter) in [
            ("bs=3", 3u8, "", false),
            ("type=abc", 0, "abc", false),
            ("enter=1", 0, "", true),
        ] {
            let t = parse(&format!("scene=1 {line}\n")).unwrap().steps[0]
                .typed
                .unwrap();
            assert_eq!(
                (t.backspaces, t.text(), t.enter),
                (bs, text, enter),
                "{line}"
            );
        }
        let long = "a".repeat(TYPED_TEXT_MAX + 1);
        for bad in [
            "type=",
            "type=a;b",
            "type=a/b",
            "type=a`b",
            "type=a_b_c d",
            "type=部屋",
            "type=ＡＢ",
            &format!("type={long}"),
            "bs=0",
            "bs=33",
            "bs=x",
            "enter=0",
            "enter=yes",
        ] {
            assert!(parse(&format!("scene=1 {bad}\n")).is_err(), "{bad}");
        }
        assert!(parse(&format!("scene=1 type={}\n", "a".repeat(TYPED_TEXT_MAX))).is_ok());
        let dotted = parse("scene=1 type=a.b@\"c\\\n").unwrap().steps[0]
            .typed
            .unwrap();
        assert_eq!(dotted.text(), "a.b@\"c\\", "`.` `@` `\"` `\\` は打てる");
        let mut eng = Engine::new(s);
        let o = obs_scene(1);
        eng.step(&o);
        assert_eq!(eng.take_typed(), None, "効き始める前に出た");
        eng.step(&o);
        assert_eq!(eng.take_typed().unwrap().text(), "Ab-_9");
        assert_eq!(eng.take_typed(), None, "2 回取り出せた");
        eng.step(&o);
        assert_eq!(eng.take_typed().unwrap().text(), "x");
        let mut eng = Engine::new(parse("scene=1 wait=1 type=zz\n").unwrap());
        eng.step(&o);
        eng.step(&o);
        assert_eq!(eng.status(), Status::Done);
        assert_eq!(eng.take_typed(), None, "台本が終わった後に出た");
    }

    #[test]
    fn digit_and_tab_fields_parse_and_are_taken_once_when_the_step_takes_effect() {
        let s = parse("scene=1 wait=2 digit=5 tab=1\nscene=1 wait=1 digit=9\nscene=1 wait=1 tab=1\nscene=1 wait=1\n")
            .unwrap();
        assert_eq!(
            s.steps[0].keys,
            Some(KeyPress {
                digit: Some(5),
                tab: true,
                ..KeyPress::default()
            })
        );
        assert_eq!(
            s.steps[1].keys,
            Some(KeyPress {
                digit: Some(9),
                tab: false,
                ..KeyPress::default()
            })
        );
        assert_eq!(
            s.steps[2].keys,
            Some(KeyPress {
                digit: None,
                tab: true,
                ..KeyPress::default()
            })
        );
        assert_eq!(s.steps[3].keys, None, "押下の欄が無い段");
        for d in 0..=9u8 {
            let k = parse(&format!("scene=1 digit={d}\n")).unwrap().steps[0].keys;
            assert_eq!(k.and_then(|k| k.digit), Some(d), "digit={d}");
        }
        for bad in [
            "digit=10",
            "digit=",
            "digit=-1",
            "digit=x",
            "digit=０",
            "digit=0x1",
            "digit=+1",
            "tab=0",
            "tab=yes",
            "tab=",
        ] {
            assert!(parse(&format!("scene=1 {bad}\n")).is_err(), "{bad}");
        }
        let mut eng = Engine::new(s);
        let o = obs_scene(1);
        eng.step(&o);
        assert_eq!(eng.take_keys(), None, "効き始める前に出た");
        eng.step(&o);
        assert_eq!(
            eng.take_keys(),
            Some(KeyPress {
                digit: Some(5),
                tab: true,
                ..KeyPress::default()
            })
        );
        assert_eq!(eng.take_keys(), None, "2 回取り出せた");
        eng.step(&o);
        assert_eq!(eng.take_keys().and_then(|k| k.digit), Some(9));
        eng.step(&o);
        let k = eng.take_keys().unwrap();
        assert_eq!((k.digit, k.tab), (None, true), "前の段の数字が残った");
        eng.step(&o);
        assert_eq!(eng.take_keys(), None, "押下を持たない段が前の押下を出した");
        let mut eng = Engine::new(parse("scene=1 wait=1 tab=1\n").unwrap());
        eng.step(&o);
        eng.step(&o);
        assert_eq!(eng.status(), Status::Done);
        assert_eq!(eng.take_keys(), None, "台本が終わった後に出た");
    }

    #[test]
    fn copy_field_parses_and_is_taken_once_with_the_other_keys() {
        let s = parse("scene=1 wait=2 copy=1\nscene=1 wait=1 digit=3 copy=1\nscene=1 wait=1\n")
            .unwrap();
        assert_eq!(
            s.steps[0].keys,
            Some(KeyPress {
                copy: true,
                ..KeyPress::default()
            })
        );
        assert_eq!(
            s.steps[1].keys,
            Some(KeyPress {
                digit: Some(3),
                copy: true,
                ..KeyPress::default()
            })
        );
        assert_eq!(s.steps[2].keys, None);
        for bad in ["copy=0", "copy=", "copy=yes", "copy=11"] {
            assert!(parse(&format!("scene=1 {bad}\n")).is_err(), "{bad}");
        }
        let mut eng = Engine::new(s);
        let o = obs_scene(1);
        eng.step(&o);
        assert_eq!(eng.take_keys(), None, "効き始める前に出た");
        eng.step(&o);
        assert!(eng.take_keys().is_some_and(|k| k.copy));
        assert_eq!(eng.take_keys(), None, "2 回取り出せた");
    }

    #[test]
    fn kbd_field_parses_per_device_key_sets_and_is_taken_once_when_the_step_takes_effect() {
        use crate::split_kb::vk;
        let s = parse(
            "scene=1 wait=2 kbd=0:Z,1:LEFT+X\nscene=1 wait=1 kbd=1:none\nscene=1 wait=1 kbd=2:0x41\nscene=1 wait=1\n",
        )
        .unwrap();
        let r = s.steps[0].raw.unwrap();
        assert_eq!(r.boards().len(), 2);
        assert_eq!((r.boards()[0].dev, r.boards()[0].vks()), (0, &[vk::Z][..]));
        assert_eq!(
            (r.boards()[1].dev, r.boards()[1].vks()),
            (1, &[vk::LEFT, vk::X][..])
        );
        assert_eq!(s.steps[1].raw.unwrap().boards()[0].vks(), &[] as &[u8]);
        assert_eq!(s.steps[2].raw.unwrap().boards()[0].vks(), &[0x41]);
        assert_eq!(s.steps[3].raw, None);
        for bad in [
            "kbd=",
            "kbd=0",
            "kbd=8:Z",
            "kbd=x:Z",
            "kbd=0:Q2",
            "kbd=0:Z,0:X",
            "kbd=0:Z+X+Q+S+D+R+UP",
            "kbd=0:Z,1:Z,2:Z,3:Z,4:Z",
            "kbd=0:0x100",
        ] {
            assert!(parse(&format!("scene=1 {bad}\n")).is_err(), "{bad}");
        }
        let mut eng = Engine::new(s);
        let o = obs_scene(1);
        eng.step(&o);
        assert_eq!(eng.take_raw(), None, "効き始める前に出た");
        eng.step(&o);
        assert_eq!(eng.take_raw(), Some(r));
        assert_eq!(eng.take_raw(), None, "2 回取り出せた");
    }

    // `Engine::step`が確保しないことの検査は`src/core/tests/alloc_check.rs`にある。
    // 割り当てを数えるには`unsafe impl GlobalAlloc`が要る。
    // このクレートは`forbid(unsafe_code)`だが、integration testは別クレートなので書ける。
}
