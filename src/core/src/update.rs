//! 自動更新のうち通信もファイル操作もしない部分。検査を本物の通信なしで回すために分けてある。
//! - 目録（新しいバージョンのファイルの一覧）の署名の検証と読み取り
//! - 置き換えてよいファイル名の判断
//! - ビルド番号と、接続のときに相手へ伝えるビルドの識別
//! - 更新のURLの組み立てとiniの`update_check`の読み取り
//!
//! 花映塚を起動する前の更新の流れは`src/loader/src/update.rs`、遊んでいる間の知らせは`update_notice.rs`にある。
//!
//! 目録の形（UTF-8、改行はLF、項目の区切りは空白1つ）:
//! 1. `HiganRTool-manifest 1`
//! 2. `version <ビルド番号>`。今より新しいかどうかはこの数で比べる
//! 3. `display <画面に出すバージョン名>`
//! 4. `file <名前> <大きさ> <SHA-256>`をファイルの数だけ
//! 5. `signature <Ed25519 の署名>`。署名するのは4までの本文の前に[`SIGN_CONTEXT`]を付けたもの
//!
//! 偽の目録の中身を読まないよう署名を検証してから本文を読む。

use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};

// ---- 差し替える定数 ----

/// 更新を問い合わせるサーバー（ルームサーバーと同じホスト）。配布したexeはこのホストへ問い合わせ続けるので変えるなら再配布になる。
pub const UPDATE_SERVER: &str = "https://higanr-rooms.higan-re-room.workers.dev";
/// 目録のURLのパス。サーバーは配布場所にある最新の目録へ302でリダイレクトする。
pub const MANIFEST_PATH: &str = "/update/manifest";
/// ファイルのURLのパスの先頭。この後ろにファイル名を付ける。サーバーは配布場所にある同じ名前のファイルへ302でリダイレクトする。
pub const FILES_PATH: &str = "/update/files/";

/// 配布するバージョンが信頼する公開鍵（Ed25519の32バイトを小文字の16進で書いたもの）。秘密の鍵はリポジトリの外に置く。
pub const UPDATE_PUBLIC_KEY_HEX: &str =
    "5e817e7227e26e6514b4a3a1e0e9d8ff85af5a357a617083a015fee4609623b2";
/// 検査用の公開鍵。秘密の鍵の種（`test_key::SEED`）が公開されているのでこれを載せたexeには誰でも更新を署名できる。
/// `UPDATE_PUBLIC_KEY_HEX`がこれと同じなら`tools/make_dist.py`は配布用のビルドを止める。
pub const TEST_PUBLIC_KEY_HEX: &str =
    "02937f57dd46ff2563d4ecedad0546da0ec561ad38c3d316ab016de447d74fb4";

/// 署名するときに本文の前に付ける文字列。目録の署名を別の用途の署名として使い回せないようにする。
pub const SIGN_CONTEXT: &[u8] = b"HiganRTool update manifest v1\n";
pub const MANIFEST_MAGIC: &str = "HiganRTool-manifest 1";

/// 目録の大きさの上限（バイト）。ネットから来るものなので上限を決める。
pub const MAX_MANIFEST_BYTES: usize = 8 * 1024;
/// 1ファイルの大きさの上限（バイト）。署名が正しくても目録の大きさがこれを越えていれば断る。
pub const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// ローダーが目録の取得を待つ上限（ms。名前の解決から本文の受信まで）。ネットに出られないときも花映塚の起動をこれ以上遅らせない。
pub const CHECK_DEADLINE_MS: u64 = 2000;

/// 更新の直後に起動し直した新しいexeへローダーが渡す環境変数の名前。
/// あれば更新を確認しない。更新が終わらないまま起動し直しを繰り返すのを防ぐ。
pub const JUST_UPDATED_ENV: &str = "HIGANRTOOL_JUST_UPDATED";

// ---- 置き換えてよいファイル ----

/// このバージョンが配布するファイルの名前（利用者の設定は除く）。更新で残った`.old`と`.new`を消すときはこの名前だけを見る。
/// 更新で置き換えてよい名前はこの表でなく[`is_allowed_name`]で決める。目録は署名で守られているのでこの表にない名前も受ける。
pub const SHIPPED_FILES: [&str; 7] = [
    "HiganRTool.exe",
    "HiganRTool.dll",
    "HiganRTool_replay_fix.exe",
    "README.txt",
    "README_en.txt",
    "LICENSE.txt",
    "THIRD_PARTY_LICENSES.txt",
];
/// 目録に必ず載っていなければならないファイル。片方だけ更新すると組み合わせの違うexeとDLLが並ぶため。
pub const REQUIRED_FILES: [&str; 2] = ["HiganRTool.exe", "HiganRTool.dll"];
/// 動いている自分のexe。最後に置き換える。
pub const SELF_EXE: &str = "HiganRTool.exe";

/// 名前の長さの上限（文字）。名前の規則はサーバーの`isUpdatableFileName`（`src/server/src/update.ts`）とそろえる。
pub const MAX_NAME_LEN: usize = 64;
/// 更新で置き換えない名前。利用者のファイル・ツールが自分で作るもの・ゲームのexe。大文字と小文字は区別しない。
/// `manifest.txt`と`manifest.unsigned.txt`は配布する側が使う目録の名前（`tools/make_dist.py`の`MANIFEST_ASSET`と`UNSIGNED_MANIFEST`）。
const RESERVED_NAMES: [&str; 8] = [
    "HiganRTool.ini",
    "game_path.txt",
    LAUNCHED_MARK,
    "manifest.txt",
    "manifest.unsigned.txt",
    "th09.exe",
    "logs",
    "code",
];
/// 置き換えの最中だけあるファイル。中身は1行目がビルド番号、2行目から置き換えるファイルの名前（1行に1つ）。
pub const REPLACING_MARK: &str = "update_replacing.new";
/// 置き換えのときにツールが作るファイルの語尾。`.old` = 置き換える前のファイル、`.new` = ダウンロードしたファイル。
const TEMP_SUFFIXES: [&str; 2] = [".old", ".new"];

/// 更新で置き換えてよいファイル名かどうか。次を全部満たす名前だけを許す。
/// - ASCIIの英数字と`.` `_` `-`だけで1〜[`MAX_NAME_LEN`]文字
/// - `.`で始まらず終わらず`..`を含まない
/// - `.old`でも`.new`でも終わらない
/// - [`RESERVED_NAMES`]にない
/// - Windowsのデバイス名（`CON`・`NUL`・`COM1`など）でない
pub fn is_allowed_name(name: &str) -> bool {
    let plain = (1..=MAX_NAME_LEN).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !name.contains("..");
    plain
        && !RESERVED_NAMES.iter().any(|r| name.eq_ignore_ascii_case(r))
        && !TEMP_SUFFIXES.iter().any(|s| ends_with_ignore_case(name, s))
        && !is_device_name(name)
}

fn ends_with_ignore_case(name: &str, suffix: &str) -> bool {
    name.len() >= suffix.len()
        && name.as_bytes()[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

/// Windowsのデバイス名（`CON` `PRN` `AUX` `NUL` `COM0`〜`COM9` `LPT0`〜`LPT9`）かどうか。
/// Windowsは`NUL.txt`のように拡張子が付いてもデバイスとして開くので最初の`.`より前だけを見る。
fn is_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let up = stem.to_ascii_uppercase();
    matches!(up.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((up.starts_with("COM") || up.starts_with("LPT"))
            && up.len() == 4
            && up.as_bytes()[3].is_ascii_digit())
}

/// 置き換えの前に名前を変えて取っておく先（`HiganRTool.exe` → `HiganRTool.exe.old`）。
pub fn old_name(name: &str) -> String {
    format!("{name}.old")
}

/// ダウンロードしたファイルを置き換えの前に書いておく先（`HiganRTool.exe` → `HiganRTool.exe.new`）。
pub fn new_name(name: &str) -> String {
    format!("{name}.new")
}

// ---- ビルド番号 ----

/// このビルドの番号。目録の`version`と同じ数で新しいビルドほど大きい。
/// 配布用: 2026-01-01 00:00 UTCからの経過分。`tools/make_dist.py`が環境変数`HIGANR_BUILD_NUMBER`で渡す
/// 開発用: 0（環境変数がないか読めない）。更新を確認しない
pub const BUILD_NUMBER: u32 = parse_build_number(option_env!("HIGANR_BUILD_NUMBER"));

// ビルドの識別は番号を上位24ビットに入れるので2^24以上の番号ではコンパイルを止める。
const _: () = assert!(BUILD_NUMBER < (1 << 24), "HIGANR_BUILD_NUMBER が 2^24 以上");

/// DLLのファイルを読めないときのビルドの識別。どの配布版の値とも一致しない（上位24ビットが番号でなく全部1）。
pub const WIRE_BUILD_UNKNOWN: u32 = 0xFFFF_FFFF;
/// ビルドの識別のハッシュだけに付ける文字列。ほかの用途のハッシュと同じ値にならないようにする。
const WIRE_BUILD_CONTEXT: &[u8] = b"HiganRTool wire build v1\n";

static WIRE_BUILD: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

/// ビルドの識別。接続のときに相手へ伝え、同じビルドかどうかを見分ける。開発用（番号0）は0。
/// 配布のビルドは`(番号 << 8) | DLLのファイルのハッシュの先頭1バイト`。改造したDLLは番号を同じに書いてもほとんどの場合に識別が違う（ハッシュは1バイトだけなので1/256で一致する）。
pub fn wire_build_of(build: u32, dll_sha256: &[u8; 32]) -> u32 {
    if build == 0 {
        return 0;
    }
    let mut h = Sha256::new();
    h.update(WIRE_BUILD_CONTEXT);
    h.update(build.to_le_bytes());
    h.update(dll_sha256);
    let d = h.finalize();
    (build << 8) | u32::from(d[0])
}

/// ビルドの識別からビルド番号に戻す（画面の表示用）。0は0。
pub const fn wire_build_number(wire: u32) -> u32 {
    wire >> 8
}

/// ビルドの識別を設定する。起動時に1回だけDLLのファイルから計算した値を渡す。
/// 戻り値: 設定できたかどうか。2回目からは何もしない。
/// 開発用（番号0）のビルドでは何を渡しても[`wire_build`]は0のまま。
pub fn set_wire_build(wire: u32) -> bool {
    WIRE_BUILD.set(wire).is_ok()
}

/// このプロセスのビルドの識別。開発用（番号0）は0。
/// 配布用で未設定なら[`WIRE_BUILD_UNKNOWN`]にする。計算し忘れたときに配布版の値を相手へ伝えないため。
pub fn wire_build() -> u32 {
    resolve_wire_build(BUILD_NUMBER, WIRE_BUILD.get().copied())
}

fn resolve_wire_build(build: u32, set: Option<u32>) -> u32 {
    if build == 0 {
        return 0;
    }
    set.unwrap_or(WIRE_BUILD_UNKNOWN)
}

/// 配布用のビルドでDLLのハッシュが未設定のときに鍵へ混ぜる値。計算し忘れたときに配布版と同じ鍵を作らないため。
const KEY_MIX_UNKNOWN: [u8; 32] = [0xFF; 32];

static DLL_DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();

/// 自分のDLLのファイルのSHA-256を設定する。起動時に1回だけ呼ぶ。
/// 戻り値: 設定できたかどうか。2回目からは何もしない。
pub fn set_dll_digest(digest: [u8; 32]) -> bool {
    DLL_DIGEST.set(digest).is_ok()
}

/// 通信を暗号化する鍵に混ぜる値（`seal::Ephemeral::dir_keys`が使う）。DLLのファイルが違う相手とは鍵が合わなくなる。
/// 開発用（番号0）のビルドは混ぜない。メモリを確保しない。
pub fn key_mix() -> Option<[u8; 32]> {
    resolve_key_mix(BUILD_NUMBER, DLL_DIGEST.get().copied())
}

fn resolve_key_mix(build: u32, set: Option<[u8; 32]>) -> Option<[u8; 32]> {
    if build == 0 {
        return None;
    }
    Some(set.unwrap_or(KEY_MIX_UNKNOWN))
}

/// 10進の数字だけの文字列をu32にする。空・数字以外・u32を越える値は0。`BUILD_NUMBER`をコンパイル時に計算するのでconstにしてある。
pub const fn parse_build_number(s: Option<&str>) -> u32 {
    let Some(s) = s else { return 0 };
    let mut rest = s.as_bytes();
    if rest.is_empty() {
        return 0;
    }
    let mut n: u64 = 0;
    while let [c, tail @ ..] = rest {
        if *c < b'0' || *c > b'9' {
            return 0;
        }
        n = n * 10 + (*c - b'0') as u64;
        if n > u32::MAX as u64 {
            return 0;
        }
        rest = tail;
    }
    n as u32
}

/// ビルド番号の起点（2026-01-01 00:00 UTC）。1970-01-01からの日数。
const BUILD_EPOCH_DAYS: i64 = 20_454;
/// ビルド番号を画面に出すときの時差（分）。配布するzipと更新のウィンドウのバージョン名が日本の時刻なのでそれに合わせる。
const BUILD_SHOWN_OFFSET_MIN: i64 = 9 * 60;

/// ビルド番号を日本の時刻の（年, 月, 日, 時, 分）に戻す。開発用（0）は`None`。メモリを確保しない。
pub fn build_stamp(n: u32) -> Option<(u32, u32, u32, u32, u32)> {
    if n == 0 {
        return None;
    }
    let minutes = i64::from(n) + BUILD_SHOWN_OFFSET_MIN;
    let days = BUILD_EPOCH_DAYS + minutes.div_euclid(24 * 60);
    let in_day = minutes.rem_euclid(24 * 60);
    let (year, month, day) = crate::log_days::date_of(days);
    Some((
        u32::try_from(year).unwrap_or(0),
        month,
        day,
        (in_day / 60) as u32,
        (in_day % 60) as u32,
    ))
}

/// 目録のバージョンが今のバージョンより新しいかどうか。
/// 同じか古ければ更新しない。署名の正しい古い目録を使って古いバージョンへ戻す攻撃と、同じバージョンの再配布を断るため。
pub fn is_newer(current: u32, offered: u32) -> bool {
    offered > current
}

// ---- 起動できた印 ----

/// 新しいバージョンで花映塚を起動できたことを残すファイルの名前。ローダーのexeのフォルダに書く。中身はビルド番号（10進で1行）。
/// 前のバージョンの`.old`は中身が今のビルド番号と同じになった次の起動で消す。
/// 起動できる前に消すと新しいバージョンが起動できなかったときに元のバージョンへ戻せない。
pub const LAUNCHED_MARK: &str = "update_launched.txt";

pub fn launched_mark_text(build: u32) -> String {
    format!("{build}\n")
}

/// [`LAUNCHED_MARK`]の中身が今のビルド番号と同じかどうか。読めない中身と開発用のビルド（番号0）ではfalseにして`.old`を残す。
pub fn launched_mark_matches(text: Option<&str>, build: u32) -> bool {
    build != 0 && text.and_then(|t| t.trim().parse::<u32>().ok()) == Some(build)
}

// ---- 目録 ----

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    pub size: u64,
    pub sha256: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub version: u32,
    /// 画面に出すバージョン名（`[0-9A-Za-z._-]`の1〜32文字）。
    pub display: String,
    pub files: Vec<FileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    TooLarge,
    /// 最後の行が`signature <128 文字の 16 進>`の形でない。署名がないか途中で欠けている。
    NoSignature,
    /// 公開鍵が使えない（定数の誤り）。
    BadPublicKey,
    /// 署名が合わない（書き換えられた・別の鍵）。
    SignatureMismatch,
    NotUtf8,
    /// 本文の形が違う。`line`は行番号（1から）、`why`は直し方が分かる短い文。
    BadBody {
        line: usize,
        why: String,
    },
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManifestError::TooLarge => {
                write!(f, "目録が大きすぎる（{MAX_MANIFEST_BYTES} バイトまで）")
            }
            ManifestError::NoSignature => write!(f, "目録に署名の行が無い"),
            ManifestError::BadPublicKey => write!(f, "公開鍵が使えない"),
            ManifestError::SignatureMismatch => write!(f, "目録の署名が合わない"),
            ManifestError::NotUtf8 => write!(f, "目録が UTF-8 でない"),
            ManifestError::BadBody { line, why } => write!(f, "目録の {line} 行目: {why}"),
        }
    }
}

fn bad(line: usize, why: &str) -> ManifestError {
    ManifestError::BadBody {
        line,
        why: why.to_string(),
    }
}

pub fn signing_message(body: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(SIGN_CONTEXT.len() + body.len());
    m.extend_from_slice(SIGN_CONTEXT);
    m.extend_from_slice(body);
    m
}

/// 本文に署名の行を足して配布する目録を作る。署名ツールが使う。本文はLFで終わること。
pub fn compose_signed(body: &str, signature: &[u8; 64]) -> Result<String, ManifestError> {
    if !body.ends_with('\n') {
        return Err(bad(1, "本文が LF で終わっていない"));
    }
    Ok(format!("{body}signature {}\n", to_hex(signature)))
}

/// 目録を（本文, 署名）に分ける。最後の1行が署名でその前までが本文。
fn split_signed(bytes: &[u8]) -> Result<(&[u8], [u8; 64]), ManifestError> {
    let without_last_lf = bytes
        .strip_suffix(b"\n")
        .ok_or(ManifestError::NoSignature)?;
    let line_start = without_last_lf
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    let (body, line) = bytes.split_at(line_start);
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let hex = line
        .strip_prefix(b"signature ")
        .ok_or(ManifestError::NoSignature)?;
    let hex = std::str::from_utf8(hex).map_err(|_| ManifestError::NoSignature)?;
    let mut sig = [0u8; 64];
    from_hex_exact(hex, &mut sig).ok_or(ManifestError::NoSignature)?;
    Ok((body, sig))
}

/// 署名を検証してから本文を読む。検証に通らなければ本文は読まない。`public_key`はEd25519の公開鍵。
pub fn verify_and_parse(bytes: &[u8], public_key: &[u8; 32]) -> Result<Manifest, ManifestError> {
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::TooLarge);
    }
    let (body, sig) = split_signed(bytes)?;
    let key = VerifyingKey::from_bytes(public_key).map_err(|_| ManifestError::BadPublicKey)?;
    // verify_strictは同じ中身に対する別の形の署名と位数の小さい点を断る。
    key.verify_strict(&signing_message(body), &Signature::from_bytes(&sig))
        .map_err(|_| ManifestError::SignatureMismatch)?;
    let text = std::str::from_utf8(body).map_err(|_| ManifestError::NotUtf8)?;
    parse_body(text)
}

/// 署名の行を除いた本文を読む。形が違えば断る。署名ツールも署名の前に呼び、壊れた目録に署名しないようにする。
pub fn parse_body(text: &str) -> Result<Manifest, ManifestError> {
    if !text.ends_with('\n') {
        return Err(bad(1, "本文が LF で終わっていない"));
    }
    let mut lines = text.split('\n');
    // 最後のLFの後にできる空の要素を捨てる。ほかの空行は下で断る。
    let mut all: Vec<&str> = lines.by_ref().collect();
    all.pop();
    let mut it = all.into_iter().enumerate().map(|(i, l)| (i + 1, l));

    let (n, l) = it.next().ok_or_else(|| bad(1, "空の本文"))?;
    if l != MANIFEST_MAGIC {
        return Err(bad(
            n,
            "1 行目が HiganRTool-manifest 1 でない（知らないバージョンの目録）",
        ));
    }
    let (n, l) = it.next().ok_or_else(|| bad(2, "version の行が無い"))?;
    let version = l
        .strip_prefix("version ")
        .ok_or_else(|| bad(n, "version の行でない"))
        .and_then(|v| {
            parse_decimal_u32(v).ok_or_else(|| bad(n, "version が 1 以上の整数でない"))
        })?;
    let (n, l) = it.next().ok_or_else(|| bad(3, "display の行が無い"))?;
    let display = l
        .strip_prefix("display ")
        .ok_or_else(|| bad(n, "display の行でない"))?;
    if !is_display_text(display) {
        return Err(bad(n, "display は 1〜32 文字の [0-9A-Za-z._-]"));
    }
    let mut files: Vec<FileEntry> = Vec::new();
    for (n, l) in it {
        let rest = l
            .strip_prefix("file ")
            .ok_or_else(|| bad(n, "file の行でない"))?;
        let parts: Vec<&str> = rest.split(' ').collect();
        let [name, size, hash] = parts[..] else {
            return Err(bad(n, "file の行は「file 名前 大きさ SHA-256」の 4 つ"));
        };
        if !is_allowed_name(name) {
            return Err(bad(n, "置き換えてよいファイル名でない"));
        }
        // Windowsは大文字と小文字を区別しないのでその違いしかない名前は同じファイルとみなす。
        if files.iter().any(|f| f.name.eq_ignore_ascii_case(name)) {
            return Err(bad(n, "同じファイルが 2 回ある"));
        }
        let size = parse_decimal_u64(size)
            .filter(|s| (1..=MAX_FILE_BYTES).contains(s))
            .ok_or_else(|| bad(n, "大きさが 1 以上、上限以下の整数でない"))?;
        let mut sha256 = [0u8; 32];
        from_hex_exact(hash, &mut sha256)
            .ok_or_else(|| bad(n, "SHA-256 が小文字の 16 進 64 文字でない"))?;
        files.push(FileEntry {
            name: name.to_string(),
            size,
            sha256,
        });
    }
    for need in REQUIRED_FILES {
        if !files.iter().any(|f| f.name == need) {
            return Err(bad(files.len() + 4, &format!("{need} が載っていない")));
        }
    }
    Ok(Manifest {
        version,
        display: display.to_string(),
        files,
    })
}

fn is_display_text(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// 先頭が0でない10進の整数だけを読む。0・先頭の0・`+`・空白は断る。
fn parse_decimal_u32(s: &str) -> Option<u32> {
    parse_decimal_u64(s).and_then(|v| u32::try_from(v).ok())
}

fn parse_decimal_u64(s: &str) -> Option<u64> {
    let mut chars = s.bytes();
    if !matches!(chars.next(), Some(b'1'..=b'9')) || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

// ---- ハッシュと16進 ----

pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from(DIGITS[usize::from(b >> 4)]));
        s.push(char::from(DIGITS[usize::from(b & 15)]));
    }
    s
}

/// 小文字の16進を`out`の長さちょうどに読む。長さ違い・大文字・16進でない文字は`None`。
pub fn from_hex_exact(s: &str, out: &mut [u8]) -> Option<()> {
    let b = s.as_bytes();
    if b.len() != out.len() * 2 {
        return None;
    }
    let val = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    // 長さは上で調べてあるので端数（`_`）は空。
    let (pairs, _) = b.as_chunks::<2>();
    for (o, [hi, lo]) in out.iter_mut().zip(pairs) {
        *o = (val(*hi)? << 4) | val(*lo)?;
    }
    Some(())
}

/// 配布するバージョンが信頼する公開鍵。定数が16進として読めなければ`None`（検査で見つかる）。
pub fn update_public_key() -> Option<[u8; 32]> {
    let mut k = [0u8; 32];
    from_hex_exact(UPDATE_PUBLIC_KEY_HEX, &mut k)?;
    Some(k)
}

// ---- URL ----

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub secure: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

/// `http://ホスト[:ポート]/パス`か`https://…`を分ける。ホストはASCIIの英数字と`.`・`-`だけ（括弧つきのIPv6は使わない）。
/// 渡すのは定数のURLと検査のloopbackのURLだけ。ネットから来る文字列には使わない。
pub fn parse_url(url: &str) -> Option<Endpoint> {
    let (secure, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else {
        (false, url.strip_prefix("http://")?)
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok().filter(|&p| p != 0)?),
        None => (authority, if secure { 443 } else { 80 }),
    };
    let ok_host = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    ok_host.then(|| Endpoint {
        secure,
        host: host.to_string(),
        port,
        path: path.to_string(),
    })
}

/// 目録のURL。`server`の末尾の`/`はあってもなくてもよい。
pub fn manifest_url(server: &str) -> String {
    format!("{}{MANIFEST_PATH}", server.trim_end_matches('/'))
}

/// ファイルのURL。置き換えてよい名前でなければ`None`。呼ぶ側が名前を調べ忘れても取りに行かないようにする。
pub fn file_url(server: &str, name: &str) -> Option<String> {
    is_allowed_name(name).then(|| format!("{}{FILES_PATH}{name}", server.trim_end_matches('/')))
}

// ---- 設定（HiganRTool.iniの[loader] update_check）----

/// iniの`[loader]`の`update_check`を読む。0 = 確認しない、1か無記入 = 確認する。iniがなければ確認する。
/// 解釈できないiniとほかの値は`Err`。このとき呼ぶ側は確認する。書き損じたせいで更新が黙って止まるのを防ぐため。
pub fn update_check_enabled(ini_text: Option<&str>) -> Result<bool, String> {
    let Some(text) = ini_text else {
        return Ok(true);
    };
    let ini = crate::ini::parse(text).map_err(|e| format!("HiganRTool.ini が読めない（{e}）"))?;
    match ini.get("loader", "update_check") {
        None | Some("1") => Ok(true),
        Some("0") => Ok(false),
        Some(v) => Err(format!(
            "[loader] の update_check の値 {v:?} が読めない（0 か 1）"
        )),
    }
}

/// 検査用の鍵で目録に署名する。coreの検査と、cargoの機能`test_key`を有効にした検査にだけ含まれる。
#[cfg(any(test, feature = "test_key"))]
pub mod test_key {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    /// 検査用の秘密の鍵の種（公開してよい）。
    pub const SEED: [u8; 32] = *b"HiganRTool-update-TEST-KEY-0001!";

    pub fn public_key() -> [u8; 32] {
        SigningKey::from_bytes(&SEED).verifying_key().to_bytes()
    }

    pub fn sign_with(seed: &[u8; 32], body: &str) -> String {
        let sig = SigningKey::from_bytes(seed).sign(&signing_message(body.as_bytes()));
        compose_signed(body, &sig.to_bytes()).expect("本文が LF で終わっている")
    }

    pub fn sign(body: &str) -> String {
        sign_with(&SEED, body)
    }

    /// 合成の目録の本文。ファイルはexe・DLL・README.txtの3つで中身は`file_bytes`で作る。
    pub fn sample_body(version: u32) -> String {
        let mut s = format!("{MANIFEST_MAGIC}\nversion {version}\ndisplay 20261008-abcdef0\n");
        for name in ["HiganRTool.exe", "HiganRTool.dll", "README.txt"] {
            let data = file_bytes(name, version);
            s.push_str(&format!(
                "file {name} {} {}\n",
                data.len(),
                to_hex(&sha256(&data))
            ));
        }
        s
    }

    pub fn file_bytes(name: &str, version: u32) -> Vec<u8> {
        format!("synthetic {name} for build {version}\n")
            .repeat(40)
            .into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::test_key::{self, sample_body, sign, sign_with};
    use super::*;

    fn key() -> [u8; 32] {
        test_key::public_key()
    }

    #[test]
    fn build_stamp_is_the_japanese_time_of_the_minute_count() {
        assert_eq!(build_stamp(0), None);
        assert_eq!(build_stamp(1), Some((2026, 1, 1, 9, 1)));
        assert_eq!(build_stamp(403_920), Some((2026, 10, 8, 21, 0)));
        assert_eq!(build_stamp(403_920 + 180), Some((2026, 10, 9, 0, 0)));
        assert_eq!(build_stamp(403_920 + 179), Some((2026, 10, 8, 23, 59)));
        assert_eq!(build_stamp(1_136_160), Some((2028, 2, 29, 9, 0)));
        assert!(build_stamp(u32::MAX).is_some());
    }

    fn hash_with_h8(build: u32, want: impl Fn(u8) -> bool) -> [u8; 32] {
        (0..=255u8)
            .map(|i| sha256(&[i]))
            .find(|h| want(wire_build_of(build, h) as u8))
            .expect("条件に合うハッシュがある")
    }

    #[test]
    fn wire_build_is_deterministic_and_keeps_the_number_in_the_upper_24_bits() {
        let h = sha256(b"dll");
        let w = wire_build_of(403_920, &h);
        assert_eq!(w, wire_build_of(403_920, &h));
        assert_eq!(w >> 8, 403_920);
        assert_eq!(wire_build_number(w), 403_920);
        assert_eq!(wire_build_number(wire_build_of(1, &h)), 1);
        assert_eq!(
            wire_build_number(wire_build_of((1 << 24) - 1, &h)),
            (1 << 24) - 1
        );
        let w2 = wire_build_of(403_921, &h);
        assert_ne!(w >> 8, w2 >> 8);
    }

    #[test]
    fn wire_build_matches_values_computed_outside_this_code() {
        // Pythonのhashlibで`sha256(文脈 || build LE4 || sha256(dll))`の先頭1バイトから求めた値。
        assert_eq!(
            wire_build_of(403_920, &sha256(b"HiganRTool dll sample")),
            0x0629_d045
        );
        assert_eq!(wire_build_of(1, &sha256(b"")), 0x0000_016a);
    }

    #[test]
    fn wire_build_changes_when_the_dll_hash_differs() {
        // 先頭の1バイトが違うハッシュの組で下位の1バイトが違うことを見る。
        let a = sha256(b"dll a");
        let wa = wire_build_of(500_000, &a);
        let other = hash_with_h8(500_000, |b| b != wa as u8);
        assert_ne!(other, a);
        let wb = wire_build_of(500_000, &other);
        assert_ne!(wa, wb);
        assert_eq!(wa >> 8, wb >> 8);
        // 混ぜ方がハッシュ全体を使うなら1ビットだけ違うハッシュのどれかで下位の1バイトが変わる。
        let changed = (0..256).any(|bit| {
            let mut x = a;
            x[bit / 8] ^= 1 << (bit % 8);
            wire_build_of(500_000, &x) != wa
        });
        assert!(changed, "ハッシュの内容が識別に効いていない");
    }

    #[test]
    fn wire_build_depends_on_the_build_in_the_hash_too() {
        // 番号違いで下位の1バイトが同じになる確率は1/256。全ハッシュの先頭を見て番号を混ぜていることを見る。
        let differs = (0..=255u8).any(|i| {
            let h = sha256(&[i]);
            wire_build_of(1, &h) as u8 != wire_build_of(2, &h) as u8
        });
        assert!(differs, "番号がハッシュに混ざっていない");
    }

    #[test]
    fn wire_build_of_zero_is_zero_and_unset_is_never_a_real_value() {
        let h = sha256(b"x");
        assert_eq!(wire_build_of(0, &h), 0);
        assert_eq!(resolve_wire_build(0, None), 0);
        assert_eq!(resolve_wire_build(0, Some(0x1234_5678)), 0);
        assert_eq!(resolve_wire_build(403_920, None), WIRE_BUILD_UNKNOWN);
        assert_eq!(resolve_wire_build(403_920, Some(7)), 7);
        assert_ne!(wire_build_of(403_920, &h), WIRE_BUILD_UNKNOWN);
    }

    #[test]
    fn key_mix_is_absent_in_the_dev_build_and_never_empty_in_a_released_one() {
        let d = sha256(b"dll");
        assert_eq!(resolve_key_mix(0, None), None);
        assert_eq!(resolve_key_mix(0, Some(d)), None);
        assert_eq!(resolve_key_mix(403_920, Some(d)), Some(d));
        assert_eq!(resolve_key_mix(403_920, None), Some(KEY_MIX_UNKNOWN));
        assert_ne!(d, KEY_MIX_UNKNOWN);
        assert_eq!(wire_build_number(0), 0);
    }

    #[test]
    fn wire_build_of_the_dev_build_is_zero() {
        assert_eq!(
            BUILD_NUMBER, 0,
            "検査は開発用のビルド（番号0）で実行する前提"
        );
        assert_eq!(wire_build(), 0);
        let _ = set_wire_build(0x1234_5600);
        assert_eq!(wire_build(), 0);
    }

    #[test]
    fn launched_mark_matches_only_the_same_nonzero_build() {
        let t = launched_mark_text(403_920);
        assert_eq!(t, "403920\n");
        assert!(launched_mark_matches(Some(&t), 403_920));
        assert!(!launched_mark_matches(Some(&t), 403_921));
        assert!(!launched_mark_matches(None, 403_920));
        assert!(!launched_mark_matches(Some("0\n"), 0));
        assert!(!launched_mark_matches(Some(""), 0));
        assert!(!launched_mark_matches(Some("garbage"), 403_920));
        assert!(!launched_mark_matches(Some("-1"), 403_920));
    }

    #[test]
    fn public_key_constants_are_well_formed() {
        assert_eq!(TEST_PUBLIC_KEY_HEX, to_hex(&key()));
        let k = update_public_key().expect("32 バイトの 16 進");
        assert!(VerifyingKey::from_bytes(&k).is_ok(), "曲線の点でない");
    }

    #[test]
    fn a_signed_manifest_is_read() {
        let body = sample_body(777);
        let m = verify_and_parse(sign(&body).as_bytes(), &key()).expect("読める");
        assert_eq!(m.version, 777);
        assert_eq!(m.display, "20261008-abcdef0");
        let names: Vec<&str> = m.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["HiganRTool.exe", "HiganRTool.dll", "README.txt"]);
        let exe = test_key::file_bytes("HiganRTool.exe", 777);
        assert_eq!(m.files[0].size, exe.len() as u64);
        assert_eq!(m.files[0].sha256, sha256(&exe));
    }

    #[test]
    fn tampered_or_foreign_signatures_are_refused() {
        let body = sample_body(5);
        let good = sign(&body);
        assert!(verify_and_parse(good.as_bytes(), &key()).is_ok());
        let evil = good.replacen("version 5\n", "version 6\n", 1);
        assert_eq!(
            verify_and_parse(evil.as_bytes(), &key()),
            Err(ManifestError::SignatureMismatch)
        );
        let other = sign_with(&[7u8; 32], &body);
        assert_eq!(
            verify_and_parse(other.as_bytes(), &key()),
            Err(ManifestError::SignatureMismatch)
        );
        let mut bytes = good.clone().into_bytes();
        let i = bytes.len() - 5;
        bytes[i] = if bytes[i] == b'0' { b'1' } else { b'0' };
        assert!(verify_and_parse(&bytes, &key()).is_err());
        use ed25519_dalek::{Signer, SigningKey};
        let raw = SigningKey::from_bytes(&test_key::SEED).sign(body.as_bytes());
        let no_ctx = compose_signed(&body, &raw.to_bytes()).unwrap();
        assert_eq!(
            verify_and_parse(no_ctx.as_bytes(), &key()),
            Err(ManifestError::SignatureMismatch)
        );
    }

    #[test]
    fn missing_or_malformed_signature_lines_are_refused() {
        let body = sample_body(5);
        for bad in [
            body.clone(),
            format!("{body}signature \n"),
            format!("{body}signature {}\n", "A".repeat(128)),
            format!("{body}signature {}\n", "a".repeat(127)),
            format!("{body}signature {}", "a".repeat(128)),
            format!("{body}sig {}\n", "a".repeat(128)),
            String::new(),
            "\n".to_string(),
        ] {
            assert_eq!(
                verify_and_parse(bad.as_bytes(), &key()),
                Err(ManifestError::NoSignature),
                "{bad:?}"
            );
        }
        let tail = format!("{}file HiganRTool.ini 1 {}\n", sign(&body), "0".repeat(64));
        assert!(verify_and_parse(tail.as_bytes(), &key()).is_err());
        let huge = format!("{}{}", "x\n".repeat(MAX_MANIFEST_BYTES), sign(&body));
        assert_eq!(
            verify_and_parse(huge.as_bytes(), &key()),
            Err(ManifestError::TooLarge)
        );
    }

    #[test]
    fn signed_but_malformed_bodies_are_refused() {
        let good = sample_body(9);
        let sha = to_hex(&sha256(b"x"));
        let exe = format!("file HiganRTool.exe 10 {sha}\n");
        let dll = format!("file HiganRTool.dll 10 {sha}\n");
        let head = format!("{MANIFEST_MAGIC}\nversion 9\ndisplay v1\n");
        let cases: Vec<(String, &str)> = vec![
            (
                good.replace("manifest 1", "manifest 2"),
                "知らないバージョン",
            ),
            (good.replace("version 9", "version 0"), "version 0"),
            (good.replace("version 9", "version 09"), "先頭 0"),
            (good.replace("version 9", "version +9"), "符号"),
            (good.replace("version 9", "version 4294967296"), "u32 超え"),
            (
                good.replace("display 20261008", "display a b"),
                "表示に空白",
            ),
            (
                good.replace("display 20261008-abcdef0", "display "),
                "表示が空",
            ),
            (
                good.replace("display 20261008", "display \u{3042}"),
                "表示に非 ASCII",
            ),
            (format!("{head}{exe}{dll}{exe}"), "同じファイル"),
            (
                format!("{head}file HiganRTool.exe 0 {sha}\n{dll}"),
                "大きさ 0",
            ),
            (
                format!(
                    "{head}file HiganRTool.exe {} {sha}\n{dll}",
                    MAX_FILE_BYTES + 1
                ),
                "上限超え",
            ),
            (
                format!("{head}file HiganRTool.exe 10 {}\n{dll}", sha.to_uppercase()),
                "大文字",
            ),
            (
                format!("{head}file HiganRTool.exe 10 {}\n{dll}", &sha[1..]),
                "短い",
            ),
            (format!("{head}{exe}"), "dll が無い"),
            (format!("{head}{dll}"), "exe が無い"),
            (format!("{head}{exe}{dll}\n"), "空行"),
            (format!("{head}{exe}{dll}extra 1\n"), "知らない行"),
            (
                format!("{head}file  HiganRTool.exe 10 {sha}\n{dll}"),
                "空白が 2 つ",
            ),
            (good.replace('\n', "\r\n"), "CR"),
            (
                format!("version 9\n{MANIFEST_MAGIC}\ndisplay v1\n{exe}{dll}"),
                "行の順",
            ),
        ];
        for (body, what) in cases {
            let signed = sign(&body);
            assert!(
                matches!(
                    verify_and_parse(signed.as_bytes(), &key()),
                    Err(ManifestError::BadBody { .. })
                ),
                "{what}: 通った/別の誤り {:?}",
                verify_and_parse(signed.as_bytes(), &key())
            );
        }
        // 上の誤りがheadやexe・dllの行のせいでないことを見る。
        assert!(verify_and_parse(sign(&format!("{head}{exe}{dll}")).as_bytes(), &key()).is_ok());
    }

    #[test]
    fn names_that_follow_the_rule_pass_and_the_rest_are_refused_even_when_signed() {
        let sha = to_hex(&sha256(b"x"));
        let exe = format!("file HiganRTool.exe 10 {sha}\n");
        let dll = format!("file HiganRTool.dll 10 {sha}\n");
        let manifest_with = |name: &str| {
            let body = format!(
                "{MANIFEST_MAGIC}\nversion 9\ndisplay v1\n{exe}{dll}file {name} 10 {sha}\n"
            );
            verify_and_parse(sign(&body).as_bytes(), &key())
        };
        for ok in NAME_RULE_ACCEPT {
            assert!(is_allowed_name(ok), "{ok:?}");
            // 配布する表にない名前（NOTICE.txtなど）も署名つきの目録なら受ける。
            let m = manifest_with(ok);
            if ok == "HiganRTool.exe" || ok == "HiganRTool.dll" {
                assert!(m.is_err(), "{ok}: 同じ名前が 2 回あるのに通した");
            } else {
                assert!(m.is_ok(), "{ok}: {m:?}");
            }
            assert!(file_url("https://s.example", ok).is_some(), "{ok:?}");
        }
        for bad in NAME_RULE_REJECT {
            assert!(!is_allowed_name(bad), "{bad:?}");
            assert_eq!(file_url("https://s.example", bad), None, "{bad:?}");
            if !bad.contains(' ') && !bad.is_empty() {
                assert!(
                    matches!(manifest_with(bad), Err(ManifestError::BadBody { .. })),
                    "署名つきの目録で {bad:?} を通した（または別の誤り）"
                );
            }
        }
        assert_eq!(
            file_url("https://s.example/", "README.txt").as_deref(),
            Some("https://s.example/update/files/README.txt")
        );
    }

    /// サーバー（`src/server/test/update.test.ts`の`ACCEPT` / `REJECT`）と同じ表。`tools/make_dist.py`が2つの一致を見る。
    const NAME_RULE_ACCEPT: [&str; 18] = [
        "HiganRTool.exe",
        "HiganRTool.dll",
        "HiganRTool_replay_fix.exe",
        "README.txt",
        "README_en.txt",
        "LICENSE.txt",
        "THIRD_PARTY_LICENSES.txt",
        "NOTICE.txt",
        "a",
        "A-b_c.d",
        "x.y.z",
        "logs.txt",
        "extra_notes.txt",
        "oldfile",
        "x.older",
        "console.txt",
        "COM10.txt",
        "COM.txt",
    ];
    const NAME_RULE_REJECT: [&str; 40] = [
        "",
        ".",
        "..",
        ".hidden",
        "x.",
        "a..b",
        "a/b",
        "a\\b",
        "..\\HiganRTool.exe",
        "../HiganRTool.exe",
        "C:x.dll",
        "x:y",
        "HiganRTool.exe:stream",
        "HiganRTool.exe ",
        "a b",
        "日本語.txt",
        "Ａ.txt",
        "%2e%2e",
        "HiganRTool.ini",
        "HIGANRTOOL.INI",
        "higanrtool.Ini",
        "game_path.txt",
        "update_launched.txt",
        "manifest.txt",
        "Manifest.unsigned.txt",
        "x.old",
        "HiganRTool.exe.old",
        "HiganRTool.dll.new",
        "x.NEW",
        "logs",
        "LOGS",
        "Code",
        "th09.exe",
        "TH09.EXE",
        "NUL",
        "con",
        "Aux.txt",
        "COM1",
        "lpt9.log",
        "logs\\x.csv",
    ];

    #[test]
    fn the_name_length_limit_is_64_characters() {
        assert!(is_allowed_name(&"a".repeat(MAX_NAME_LEN)));
        assert!(!is_allowed_name(&"a".repeat(MAX_NAME_LEN + 1)));
    }

    #[test]
    fn a_manifest_without_the_exe_or_the_dll_is_refused_even_with_new_names() {
        let sha = to_hex(&sha256(b"x"));
        let line = |n: &str| format!("file {n} 10 {sha}\n");
        let head = format!("{MANIFEST_MAGIC}\nversion 9\ndisplay v1\n");
        for body in [
            format!("{head}{}{}", line("HiganRTool.exe"), line("NOTICE.txt")),
            format!("{head}{}{}", line("HiganRTool.dll"), line("NOTICE.txt")),
            format!("{head}{}", line("NOTICE.txt")),
        ] {
            assert!(
                matches!(
                    verify_and_parse(sign(&body).as_bytes(), &key()),
                    Err(ManifestError::BadBody { .. })
                ),
                "{body}"
            );
        }
        let ok = format!(
            "{head}{}{}{}",
            line("HiganRTool.exe"),
            line("HiganRTool.dll"),
            line("NOTICE.txt")
        );
        let m = verify_and_parse(sign(&ok).as_bytes(), &key()).expect("新しい名前を含む目録");
        assert_eq!(m.files.len(), 3);
    }

    #[test]
    fn names_that_differ_only_in_case_count_as_the_same_file() {
        let sha = to_hex(&sha256(b"x"));
        let line = |n: &str| format!("file {n} 10 {sha}\n");
        let body = format!(
            "{MANIFEST_MAGIC}\nversion 9\ndisplay v1\n{}{}{}{}",
            line("HiganRTool.exe"),
            line("HiganRTool.dll"),
            line("NOTICE.txt"),
            line("notice.TXT")
        );
        assert!(verify_and_parse(sign(&body).as_bytes(), &key()).is_err());
    }

    #[test]
    fn shipped_files_all_follow_the_rule() {
        for n in SHIPPED_FILES {
            assert!(is_allowed_name(n), "{n}");
        }
        for n in REQUIRED_FILES {
            assert!(SHIPPED_FILES.contains(&n));
        }
    }

    #[test]
    fn only_a_strictly_newer_version_counts() {
        assert!(is_newer(10, 11));
        assert!(is_newer(0, 1));
        assert!(!is_newer(10, 10), "同じバージョンを新しいと言った");
        assert!(!is_newer(10, 9));
        assert!(!is_newer(u32::MAX, u32::MAX));
    }

    #[test]
    fn build_number_parser() {
        assert_eq!(parse_build_number(None), 0);
        assert_eq!(parse_build_number(Some("")), 0);
        assert_eq!(parse_build_number(Some("399360")), 399_360);
        assert_eq!(parse_build_number(Some("4294967295")), u32::MAX);
        for bad in [
            "4294967296",
            "12a",
            "-1",
            " 1",
            "1 ",
            "+1",
            "9999999999999999999999",
        ] {
            assert_eq!(parse_build_number(Some(bad)), 0, "{bad:?}");
        }
    }

    #[test]
    fn hex_round_trip_and_strictness() {
        let d = sha256(b"abc");
        assert_eq!(
            to_hex(&d),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut back = [0u8; 32];
        assert!(from_hex_exact(&to_hex(&d), &mut back).is_some());
        assert_eq!(back, d);
        for bad in [
            "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD",
            "ba78",
            &format!("{}g", "a".repeat(63)),
        ] {
            assert!(from_hex_exact(bad, &mut back).is_none(), "{bad}");
        }
    }

    #[test]
    fn url_parts() {
        assert_eq!(
            parse_url("https://a.example/update/manifest"),
            Some(Endpoint {
                secure: true,
                host: "a.example".into(),
                port: 443,
                path: "/update/manifest".into()
            })
        );
        assert_eq!(
            parse_url("http://127.0.0.1:8123"),
            Some(Endpoint {
                secure: false,
                host: "127.0.0.1".into(),
                port: 8123,
                path: "/".into()
            })
        );
        for bad in [
            "ftp://a/",
            "a.example/x",
            "http://",
            "http://:80/",
            "http://a:0/",
            "http://a:99999/",
            "http://a b/",
        ] {
            assert_eq!(parse_url(bad), None, "{bad}");
        }
        assert_eq!(
            manifest_url("https://s.example/"),
            "https://s.example/update/manifest"
        );
        assert!(manifest_url(UPDATE_SERVER).ends_with(MANIFEST_PATH));
        assert!(parse_url(&manifest_url(UPDATE_SERVER)).is_some_and(|e| e.secure));
    }

    #[test]
    fn update_check_setting() {
        assert_eq!(update_check_enabled(None), Ok(true));
        assert_eq!(
            update_check_enabled(Some("[netplay]\nenable = 1\n")),
            Ok(true)
        );
        assert_eq!(
            update_check_enabled(Some("[loader]\nupdate_check = 1\n")),
            Ok(true)
        );
        assert_eq!(
            update_check_enabled(Some("[loader]\nupdate_check = 0\n")),
            Ok(false)
        );
        assert_eq!(
            update_check_enabled(Some("[Loader]\nUpdate_Check = 0\n")),
            Ok(false)
        );
        assert_eq!(
            update_check_enabled(Some("[netplay]\nupdate_check = 0\n")),
            Ok(true)
        );
        assert!(update_check_enabled(Some("[loader]\nupdate_check = off\n")).is_err());
        assert!(update_check_enabled(Some("[loader\nupdate_check = 0\n")).is_err());
    }

    #[test]
    fn the_body_made_by_make_dist_is_read() {
        let text =
            include_str!("../../../tests/fixtures/update/manifest_body.txt").replace("\r\n", "\n");
        let m = parse_body(&text).expect("make_dist の本文が読める");
        assert_eq!(m.version, 399_360);
        assert_eq!(m.display, "20261008-abcdef0");
        assert_eq!(m.files.len(), 3);
        for (f, size) in m.files.iter().zip([25u64, 25, 21]) {
            let data = format!("synthetic {}\n", f.name).into_bytes();
            assert_eq!(f.size, size, "{}", f.name);
            assert_eq!(f.size, data.len() as u64);
            assert_eq!(f.sha256, sha256(&data), "{}", f.name);
        }
        assert!(verify_and_parse(sign(&text).as_bytes(), &key()).is_ok());
    }

    #[test]
    fn compose_requires_a_lf_terminated_body() {
        assert!(compose_signed("abc", &[0u8; 64]).is_err());
        let s = compose_signed("abc\n", &[0xabu8; 64]).unwrap();
        assert_eq!(s, format!("abc\nsignature {}\n", "ab".repeat(64)));
    }
}
