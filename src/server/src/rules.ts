// ルームサーバーの決まり（文字・長さ・期限・閉じる番号）と、届いた文の読み方。WorkersのAPIを使わない純粋な処理だけを置く。
// v0は実験なので値は変えてよい。

/** URLに入れるバージョン。DLLが話すバージョンと違えば404になる。 */
export const PROTO_PATH_PREFIX = "/v0/rooms/";

/**
 * ルーム名。日本語を含む好きな文字を使える。パスにはUTF-8のパーセントエンコードで載せる。
 * ルームを探すときはROOM_NAME_FOLDの順に揃える。全角と半角・大文字と小文字・前後の空白が違っても同じルームになる。揃えるのはサーバーだけ（DLLはNFKCを持たない）。
 *
 * 次の名前は断る（400 bad_room_name）:
 * - 制御文字（Cc）を含む
 * - `/`を含む。途中の機器が %2Fを`/`に戻すとパスが分かれることがある
 * - `.`か`..`。URLのパスとして読むと消える
 * - 揃えた後が0文字か33文字以上（コードポイントで数える）。上限はHELLOの名前の上限（wire::NAME_MAX = 32）に合わせた
 * - 揃える前のUTF-8が128 Bを超える。揃える手間とパスの長さに上限を付けるため
 *
 * 文字とバイト数は揃える前の名前で見る。NFKCのないDLLでも同じ判断ができる。揃えた結果として現れる`/`（全角の`／`など）は通す。
 */
export const ROOM_NAME_MIN = 1;
export const ROOM_NAME_MAX = 32;
export const ROOM_NAME_MAX_BYTES = 128;
/** 制御文字。クライアントと共通の検査データ（rules.json）のroom_name_controlsと同じ範囲。 */
const ROOM_NAME_CONTROL_RE = /\p{Cc}/u;
export const ROOM_NAME_BAD_CHARS = "/";
export const ROOM_NAME_BAD_NAMES: readonly string[] = [".", ".."];
/** 名前を揃える順。検査がrules.jsonの同じ名前の列と照合する。 */
export const ROOM_NAME_FOLD: readonly string[] = ["nfkc", "trim", "lower"];
/** パスの中のルーム名（エンコードしたまま）の文字数の上限。1 Bは最大3文字（%XX）になるのでこれを超えれば戻さなくても128 Bを超えていると分かる。 */
const ROOM_SEGMENT_MAX_CHARS = ROOM_NAME_MAX_BYTES * 3;

/**
 * 接続コードの文字数の上限。今の最長は354文字。クライアントの上限（`MAX_CODE_CHARS` = 512）の2倍にして、コードが伸びてもサーバーを出し直さずに済むようにした。
 * サーバーが見るのは文字がbase64urlかどうかだけ。
 */
export const CODE_MAX_CHARS = 1024;
const CODE_RE = /^[A-Za-z0-9_-]+$/;

/** 届く1通の上限（UTF-8のバイト数）。超えたら中を読まずに断る。一覧に載せるpost（300 Bほど）も同じ上限を使う。 */
export const MESSAGE_MAX_BYTES = 2048;

/**
 * ルームの期限。最初の人が入ってから10分。待ち合わせの間に接続コードの期限（30分）が切れないようにそれより短くした。
 * 誰も来なければルーム名の打ち間違いか相手の不在とみて閉じる。
 */
export const ROOM_TTL_MS = 10 * 60 * 1000;

/** 2人が揃ってからguestがanswerを送るまでの期限。コードを読んで返すだけなので1分あれば足りる。 */
export const ANSWER_TTL_MS = 60 * 1000;

/**
 * 成立の後の接続を最後のpingからどれだけたったら閉じるか。
 * 対戦のルームは成立の後も2人の接続を残し、ルーム名を使用中のままにする。ルームの期限では閉じず、代わりにpingで生存を確認する。
 * 数え始めはpingの自動応答の時刻（まだなければ成立の時刻）。1人を閉じるときはもう1人も閉じてルームを空ける。
 * クライアントは30秒ごとにpingを送るので3回分になる。クライアントがpongを待つ上限と同じ。
 */
export const HELD_STALE_MS = 90 * 1000;
/** 成立の後の接続のpingを調べる間隔。Durable Objectの起動を数分に1回に抑える。 */
export const HELD_SWEEP_MS = 5 * 60 * 1000;

/**
 * ルームに入れないときに返す409のerror。
 * - InUse: 対戦のルームに2人いる（成立の前も後も）
 * - Full: 観戦用のルームに空きがない。誰もいない観戦用のルームに有効なチケットのない接続が来たときもこれ
 */
export const RoomRefusal = {
  InUse: "room_in_use",
  Full: "room_full",
} as const;

/**
 * 観戦用のルームで観戦者がhostのコードを受けてからanswerを送るまでの期限。観戦者ごとに数える。
 * 観戦者のDLLは50 msごとにコードを調べ、受けたらすぐ返答を作って送る。回線の往復を足しても1秒ほどで届く（推定。測っていない）。答えない接続に早く空けてもらうため短くした。
 * 過ぎたら観戦者だけを閉じる。hostは残り、次の観戦者へ同じコードを渡す。hostの期限は最初に揃ってからANSWER_TTL_MSのまま延びない。
 */
export const WATCH_ANSWER_TTL_MS = 10 * 1000;

/**
 * チケット。対戦のルームで2人が揃ったときに両方へ渡す。サーバーの鍵SEAT_KEY（Workerのsecret）で署名してある。
 * 観戦用のルームにhostとして入るとき（URLのクエリ）と、一覧に試合を載せるとき（postのフィールド）に要る。形と検証はticket.ts。
 */
export const TICKET_PARAM = "ticket";
/** チケットの期限。発行から24時間。配信する側は対戦の間、観戦者が来るたびに観戦用のルームへ入り直すので長くした。 */
export const TICKET_TTL_SECS = 24 * 60 * 60;
/** チケットの署名に含める用途の文字列。同じ鍵で別の用途の署名を作ってもチケットとしては通らない。 */
export const TICKET_PURPOSE = "higanr-seat-v1";
/** チケットの発行と期限の桁数の上限。どちらもUNIX秒の10進で先頭に0を付けない。 */
export const TICKET_NUM_MAX_DIGITS = 12;
/** チケットのMAC（HMAC-SHA256の32 B）をbase64url（パディングなし）で書いた文字数。 */
export const TICKET_MAC_CHARS = 43;
/** SEAT_KEYの文字数の下限。これより短ければ鍵がないものとして扱う。推測できる短い鍵でチケットを作らないため。 */
export const SEAT_KEY_MIN_CHARS = 32;

/**
 * ランダムマッチの待ち列のパス`/v0/random/<ビルドの識別>`。違うビルドどうしは接続できないのでビルドの識別ごとに待ち列を分ける。
 * 値は0〜4294967295の10進。先頭に0を付けた書き方は断る。同じ値の待ち列が2つできないようにするため。
 */
export const RANDOM_PATH_PREFIX = "/v0/random/";
const RANDOM_BUILD_RE = /^(0|[1-9][0-9]{0,9})$/;
const BUILD_MAX = 4_294_967_295;

/** 待ち列の期限。ルームと同じ10分。過ぎたらクライアントが自動で入り直す。 */
export const RANDOM_QUEUE_TTL_MS = ROOM_TTL_MS;

/**
 * ランダムマッチが割り当てたルームの期限。ペアになった2人は数秒で入る前提で1分にした。
 * 片方が来なくても残った人は10分待たずに待ち列へ戻れる。
 */
export const RANDOM_ROOM_TTL_MS = 60 * 1000;

/**
 * ランダムマッチが割り当てるルーム名。`q.` ＋ 乱数120 bitの16進30文字。計32文字 = ROOM_NAME_MAX。推測できない長さにした。
 * クライアントは`q.`で始まる名前を断る（room.rsの`parse`）ので人が打つルーム名と重ならない。観戦用のルーム名（`w.`で始まる）とも重ならない。
 */
export const RANDOM_ROOM_PREFIX = "q.";
export const RANDOM_ROOM_HEX_LEN = 30;
const RANDOM_ROOM_RE = /^q\.[0-9a-f]{30}$/;

/**
 * ルーム名ごとの一覧のパス`/v0/lobby/<ビルドの識別>/<ルーム名>`（lobby.ts）。一覧を見る・待機中を載せる（create）・試合中を載せる（post）を1つのパスで受ける。
 * 待機中の1件ごとに2人用のルームを割り当てる。名前は`r.` ＋ 乱数120 bitの16進30文字（`q.`と同じ作り）。クライアントは`r.`で始まる名前も断る。
 */
export const LOBBY_PATH_PREFIX = "/v0/lobby/";
export const LOBBY_ROOM_PREFIX = "r.";
export const LOBBY_ROOM_HEX_LEN = 30;
const LOBBY_ROOM_RE = /^r\.[0-9a-f]{30}$/;
/** 一覧に載せられる件数（待機中と試合中の合計）の上限。全体と、同じ鍵（connectLimitKey）から。 */
export const LOBBY_MAX_TOTAL = 20;
export const LOBBY_MAX_PER_KEY = 2;
/** 一覧を見る接続の上限。1つの一覧の全体、同じ鍵から、接続してから閉じるまでの時間。 */
export const LOBBY_VIEW_MAX_TOTAL = 50;
export const LOBBY_VIEW_MAX_PER_KEY = 3;
export const LOBBY_VIEW_TTL_MS = 10 * 60 * 1000;
/** 一覧の1通の上限（バイト）。1件は最大260 B（名前の`"`と`\`を全部エスケープしたとき）なので20件に余裕を足した。 */
export const LOBBY_LIST_MAX_BYTES = 8 * 1024;

/**
 * 進行中のランダムマッチの一覧のパス（watch_list.ts）。違うビルドの対戦は観戦できないのでビルドの識別ごとに一覧を分ける。
 * - `/v0/watch/<ビルドの識別>/post`: 対戦のホストが試合を載せる。載せている間は接続を持ち続ける
 * - `/v0/watch/<ビルドの識別>/view`: 観戦者が一覧を見る。開いている間だけ接続を持つ
 */
export const WATCH_PATH_PREFIX = "/v0/watch/";
export const WATCH_POST_SEGMENT = "post";
export const WATCH_VIEW_SEGMENT = "view";

/** 一覧に載せられる試合の数の上限。全体と、同じIPアドレス（IPv6は /64）から。 */
export const WATCH_MAX_TOTAL = 100;
export const WATCH_MAX_PER_IP = 2;

/** 観戦用のルーム名。`w.` ＋ SHA-256(小文字にしたルーム名)の先頭8 Bの16進。作り方はspectateRoomName。 */
export const WATCH_ROOM_PREFIX = "w.";
export const WATCH_HASH_BYTES = 8;

/** サーバーが割り当てる名前と観戦用の名前の先頭。人が打つルーム名には使わせない。揃えた名前で見る。 */
export const RESERVED_ROOM_PREFIXES: readonly string[] = [WATCH_ROOM_PREFIX, RANDOM_ROOM_PREFIX, LOBBY_ROOM_PREFIX];

/** postのcap（観戦者の上限）として受け付ける最大の値。クライアントの`spectate::MAX_SPECTATORS`と同じ。 */
export const WATCH_CAP_MAX = 10;
/** 受け付けるディレイ（フレーム数）の最大。rollbackとdelay方式のどちらのディレイも収まる。 */
export const WATCH_DELAY_MAX = 15;
export const WATCH_MODES: readonly string[] = ["rollback", "delay"];

/**
 * 一覧に載せるプレイヤー名。使える文字はクライアントの名前の入力（player_name.rs）と同じ。0x20〜0x7Eのうち`/` `;` `` ` ``以外。クライアントが使えない文字の代わりに入れる`?`も通る。
 * 前後の空白は断る（クライアントが取り除いて送る）。長さの上限はHELLOの名前と同じ32文字。
 */
export const WATCH_NAME_MAX = 32;
const WATCH_NAME_RE = /^[!-.0-:<-_a-~](?:[ -.0-:<-_a-~]{0,30}[!-.0-:<-_a-~])?$/;

/**
 * 載せた接続を切れたとみなすまでの時間。最後のpingから数える。過ぎたら一覧から消す。
 * クライアントは30秒ごとにpingを送るので3回分に余裕を足した。pingには自動で返答し、Durable Objectは起動しない。
 */
export const WATCH_STALE_MS = 100 * 1000;
/** 載せる側が接続してから最初のpostを送るまでの期限。 */
export const WATCH_UNPOSTED_MS = 15 * 1000;
/** 一覧の変化を見る側へ送る最短の間隔。載せた人が連打しても見る側の全員への送信が増えないようにまとめる。 */
export const WATCH_BROADCAST_MIN_MS = 1000;
/**
 * 載せた接続がWATCH_COUNT_WINDOW_MSの間に送ってよいcountの数。クライアントには同じ値がない。
 * 観戦者10人の出入りが重なっても20通ほどなので超えたら荒らしとみて閉じる。入り直しても接続の回数の上限に当たる。
 */
export const WATCH_COUNT_BURST = 30;
export const WATCH_COUNT_WINDOW_MS = 10 * 1000;

/** 一覧の1通の上限（バイト）。1件150 B前後なので100件に余裕を足した。 */
export const WATCH_LIST_MAX_BYTES = 32 * 1024;

/**
 * 一覧を見る接続の上限。全体、同じ鍵（connectLimitKey）から、接続してから閉じるまでの時間。
 * 同じ鍵の4本目が来たらその鍵の一番古い接続を閉じて受け入れる。全体が上限なら新しい接続を409 room_fullで断る。
 * 閉じる時刻はWATCH_VIEW_SWEEP_MSの単位に切り上げる。アラームの書き込みをまとめるため。
 */
export const WATCH_VIEW_MAX_TOTAL = 500;
export const WATCH_VIEW_MAX_PER_KEY = 3;
export const WATCH_VIEW_TTL_MS = 10 * 60 * 1000;
export const WATCH_VIEW_SWEEP_MS = 30 * 1000;


export interface WatchItem {
  /** 観戦用のルーム名（`w.…`）。割り当てたルーム名（`q.…`）は持たない。 */
  room: string;
  p1: string;
  p2: string;
  mode: string;
  delay: number;
  watchers: number;
  cap: number;
}

/** ルーム名ごとの一覧の1件。roomは待機中なら割り当てたルーム名（`r.…`）、試合中なら観戦用のルーム名（`w.…`）。 */
export type LobbyItem =
  | { kind: "wait"; name: string; room: string }
  | { kind: "play"; p1: string; p2: string; room: string; watch: boolean; watchers: number; cap: number; mode: string; delay: number };

/** 観戦用のルーム名を作る前に前後から除く文字。UnicodeのWhite_SpaceとU+FEFF。クライアントの`is_trimmed_space`（room.rs）と同じ。 */
const SPECTATE_TRIM_CLASS = "[\\u0009-\\u000D\\u0020\\u0085\\u00A0\\u1680\\u2000-\\u200A\\u2028\\u2029\\u202F\\u205F\\u3000\\uFEFF]";
const SPECTATE_TRIM_RE = new RegExp(`^${SPECTATE_TRIM_CLASS}+|${SPECTATE_TRIM_CLASS}+$`, "g");

/**
 * 対戦のルーム名から観戦用のルーム名を作る。クライアントの`RoomName::spectate_of`と同じ結果にすること。
 * 前後の空白を除き、ASCIIの大文字だけを小文字にして、UTF-8のバイト列をSHA-256に渡す。
 * normalizeRoomNameで揃えた名前からは作らない。NFKCとASCII以外の小文字化もするのでASCII以外の名前でクライアントと違う結果になる。
 */
export async function spectateRoomName(room: string): Promise<string> {
  const bytes = new TextEncoder().encode(room.replace(SPECTATE_TRIM_RE, ""));
  for (let i = 0; i < bytes.length; i++) {
    if (bytes[i] >= 0x41 && bytes[i] <= 0x5a) bytes[i] += 0x20;
  }
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
  let hex = "";
  for (const b of digest.slice(0, WATCH_HASH_BYTES)) hex += b.toString(16).padStart(2, "0");
  return WATCH_ROOM_PREFIX + hex;
}

export type ParsedPost =
  | { ok: true; room: string; p1: string; p2: string; mode: string; delay: number; watchers: number; cap: number; ticket: string }
  | { ok: false };

function intIn(v: unknown, lo: number, hi: number): v is number {
  return typeof v === "number" && Number.isInteger(v) && v >= lo && v <= hi;
}

/**
 * 一覧に試合を載せる文`{"t":"post",…}`を読む。ルーム名の形（roomOk。揃えずにそのまま見る）・名前の文字・同期方式・数の範囲を調べる。
 * チケットは文字列かどうかだけを見る。形と署名は一覧のDurable Objectがticket.tsで調べる。
 */
export function parsePost(o: Record<string, unknown>, roomOk: (room: string) => boolean = isRandomRoomName): ParsedPost {
  const { room, p1, p2, mode, delay, watchers, cap, ticket } = o;
  if (typeof room !== "string" || !roomOk(room)) return { ok: false };
  if (typeof ticket !== "string") return { ok: false };
  if (typeof p1 !== "string" || !WATCH_NAME_RE.test(p1)) return { ok: false };
  if (typeof p2 !== "string" || !WATCH_NAME_RE.test(p2)) return { ok: false };
  if (typeof mode !== "string" || !WATCH_MODES.includes(mode)) return { ok: false };
  if (!intIn(delay, 0, WATCH_DELAY_MAX)) return { ok: false };
  if (!intIn(cap, 1, WATCH_CAP_MAX)) return { ok: false };
  if (!intIn(watchers, 0, cap)) return { ok: false };
  return { ok: true, room, p1, p2, mode, delay, watchers, cap, ticket };
}

export type ParsedLobbyPost =
  | { ok: true; room: string; p1: string; p2: string; mode: string; delay: number; watch: boolean; watchers: number; cap: number; ticket: string }
  | { ok: false };

/** ルーム名ごとの一覧のpostを読む。parsePostとの違いはroomが`r.…`の形であることと、watch（観戦を許可しているかどうか）が要ること。 */
export function parseLobbyPost(o: Record<string, unknown>): ParsedLobbyPost {
  const p = parsePost(o, isLobbyRoomName);
  if (!p.ok || typeof o.watch !== "boolean") return { ok: false };
  return { ...p, watch: o.watch };
}

/** ルーム名ごとの一覧のcreateを読む。nameは一覧に載せるプレイヤー名。文字の決まりはpostと同じ。 */
export function parseCreate(o: Record<string, unknown>): { ok: true; name: string } | { ok: false } {
  const { name } = o;
  if (typeof name !== "string" || !WATCH_NAME_RE.test(name)) return { ok: false };
  return { ok: true, name };
}

export type LobbyPath =
  | { kind: "ok"; build: number; name: string }
  | { kind: "not_found" }
  | { kind: "bad_build" }
  | { kind: "bad_room_name" };

/**
 * パス`/v0/lobby/<ビルドの識別>/<ルーム名>`を読む。nameは揃えたルーム名。ok以外のkindは入口（index.ts）がそのままerrorとして返す（not_foundは404、ほかは400）。
 * 揃えた名前がRESERVED_ROOM_PREFIXESのどれかで始まればbad_room_name。
 */
export function parseLobbyPath(pathname: string): LobbyPath {
  if (!pathname.startsWith(LOBBY_PATH_PREFIX)) return { kind: "not_found" };
  const parts = pathname.slice(LOBBY_PATH_PREFIX.length).split("/");
  if (parts.length !== 2 || parts[1].length === 0) return { kind: "not_found" };
  const build = parseBuildSegment(parts[0]);
  if (build === null) return { kind: "bad_build" };
  const decoded = decodeRoomName(parts[1]);
  const name = decoded === null ? null : normalizeRoomName(decoded);
  if (name === null || RESERVED_ROOM_PREFIXES.some((p) => name.startsWith(p))) return { kind: "bad_room_name" };
  return { kind: "ok", build, name };
}

/** パス`/v0/watch/<ビルドの識別>/<post|view>`を読む。決まりに合わない部分はnull。 */
export function parseWatchPath(pathname: string): { build: number | null; kind: "post" | "view" | null } {
  const rest = pathname.slice(WATCH_PATH_PREFIX.length);
  const parts = rest.split("/");
  if (parts.length !== 2) return { build: null, kind: null };
  const kind = parts[1] === WATCH_POST_SEGMENT ? "post" : parts[1] === WATCH_VIEW_SEGMENT ? "view" : null;
  return { build: parseBuildSegment(parts[0]), kind };
}

/** パスの中のビルドの識別を読む。決まりに合わなければnull（入口が400 bad_buildを返す）。 */
export function parseBuildSegment(seg: string): number | null {
  if (!RANDOM_BUILD_RE.test(seg)) return null;
  const n = Number(seg);
  return n <= BUILD_MAX ? n : null;
}

function randomHexName(prefix: string, hexLen: number, random: (buf: Uint8Array) => void): string {
  const bytes = new Uint8Array(hexLen / 2);
  random(bytes);
  let hex = "";
  for (const b of bytes) hex += b.toString(16).padStart(2, "0");
  return prefix + hex;
}

const osRandom = (b: Uint8Array): void => {
  crypto.getRandomValues(b);
};

/** ランダムマッチで割り当てるルーム名（`q.…`）を作る。randomは検査で差し替える。 */
export function newRandomRoomName(random: (buf: Uint8Array) => void = osRandom): string {
  return randomHexName(RANDOM_ROOM_PREFIX, RANDOM_ROOM_HEX_LEN, random);
}

/** ルーム名ごとの一覧で待機中の1件に割り当てるルーム名（`r.…`）を作る。 */
export function newLobbyRoomName(random: (buf: Uint8Array) => void = osRandom): string {
  return randomHexName(LOBBY_ROOM_PREFIX, LOBBY_ROOM_HEX_LEN, random);
}

/** ランダムマッチが割り当てる形（`q.` ＋ 小文字の16進30文字）かどうか。 */
export function isRandomRoomName(name: string): boolean {
  return RANDOM_ROOM_RE.test(name);
}

/** ルーム名ごとの一覧が割り当てる形（`r.` ＋ 小文字の16進30文字）かどうか。 */
export function isLobbyRoomName(name: string): boolean {
  return LOBBY_ROOM_RE.test(name);
}

/** パス`/v0/rooms/<ルーム名>`から、クライアントが打ったままのルーム名を取り出す。戻せなければnull。 */
export function decodedRoomNameOfPath(pathname: string): string | null {
  const raw = roomNameFromPath(pathname);
  return raw === null ? null : decodeRoomName(raw);
}

/** パス`/v0/rooms/<ルーム名>`から、揃えたルーム名を取り出す。使えない名前ならnull。 */
export function normalizedRoomNameOfPath(pathname: string): string | null {
  const decoded = decodedRoomNameOfPath(pathname);
  return decoded === null ? null : normalizeRoomName(decoded);
}

/** パス`/v0/rooms/<ルーム名>`からルームの期限を決める。ランダムマッチが割り当てたルームだけ短い。 */
export function roomTtlForPath(pathname: string): number {
  const name = normalizedRoomNameOfPath(pathname);
  return name !== null && isRandomRoomName(name) ? RANDOM_ROOM_TTL_MS : ROOM_TTL_MS;
}

/**
 * 観戦用のルーム（`w.`で始まる）かどうか。大文字や全角で書いても同じルームになるので揃えた名前で見る。
 * クライアントは`w.`で始まる名前を断る（room.rsの`parse`）ので対戦のルームとは重ならない。
 */
export function isWatchRoomPath(pathname: string): boolean {
  const name = normalizedRoomNameOfPath(pathname);
  return name !== null && name.startsWith(WATCH_ROOM_PREFIX);
}

/**
 * 生存確認（ping）の文と返答。クライアントは接続している間（ルームでは成立の後も）30秒ごとに送る。ルームの期限は延びない。
 * setWebSocketAutoResponseは完全に同じ文にだけDurable Objectを起動せずに返答する。空白やキーの順を変えないこと。
 */
export const PING_TEXT = '{"t":"ping"}';
export const PONG_TEXT = '{"t":"pong"}';

/**
 * 同じ鍵（connectLimitKey）から接続できる回数。60秒に30回まで。超えたら429を返す。ふつうは1マッチに1〜2回。
 * 同じ家の複数台が1つのIPv4を分け合っても足りる値にした。観戦の入り直しだけで10回を超えることがある。
 * 数えるのはDurable Object（ConnectLimiter）。Rate Limitingのバインディングは場所ごとに数え、結果がそろうのも遅れるのでこれだけでは実際に上限を超えて通った。
 */
export const CONNECT_LIMIT_PER_MINUTE = 30;
/**
 * Durable Objectの前で大まかに断る上限（Rate LimitingのバインディングCONNECT_LIMIT）。60秒に120回。正確でなくてよい。
 * 大量の接続でDurable Objectへの要求（無料枠は1日10万）を使い切られるのを防ぐ。wrangler.jsoncのratelimitsのlimitと同じ値にする。
 */
export const CONNECT_PRELIMIT_PER_MINUTE = 120;
export const RETRY_AFTER_SECS = 60;
/** 回数を数える期間の長さ（待たせる秒数と同じ60秒）。 */
export const CONNECT_WINDOW_MS = RETRY_AFTER_SECS * 1000;

/**
 * 接続を1回数える。stampsは直近windowMsの間に許した時刻の全部。決まった区切りごとに数え直すと区切りの前後を合わせて60秒に上限の2倍を通してしまう。
 * 断った回は残さないので送り続けても待つ時間は延びない。ちょうどwindowMs前の時刻は数えない。
 */
export function slideConnectWindow(
  stamps: readonly number[],
  now: number,
  limit: number = CONNECT_LIMIT_PER_MINUTE,
  windowMs: number = CONNECT_WINDOW_MS,
): { allowed: boolean; stamps: number[] } {
  const live = stamps.filter((t) => t > now - windowMs);
  if (live.length >= limit) return { allowed: false, stamps: live };
  return { allowed: true, stamps: [...live, now] };
}

const IPV4_RE = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/;

function isIpv4(s: string): boolean {
  const m = IPV4_RE.exec(s);
  return m !== null && m.slice(1).every((o) => Number(o) <= 255);
}

/** IPv6アドレスを16 bitずつ8個に分ける。読めなければnull。ゾーン（%eth0）と末尾のIPv4表記も読める。 */
function parseIpv6(input: string): number[] | null {
  let t = input.split("%")[0].toLowerCase();
  const tail4 = /(\d{1,3}(?:\.\d{1,3}){3})$/.exec(t);
  if (tail4 !== null) {
    if (!isIpv4(tail4[1])) return null;
    const o = tail4[1].split(".").map(Number);
    t = `${t.slice(0, -tail4[1].length)}${((o[0] << 8) | o[1]).toString(16)}:${((o[2] << 8) | o[3]).toString(16)}`;
  }
  const halves = t.split("::");
  if (halves.length > 2) return null;
  const parse = (h: string): number[] | null => {
    if (h === "") return [];
    const out: number[] = [];
    for (const g of h.split(":")) {
      if (!/^[0-9a-f]{1,4}$/.test(g)) return null;
      out.push(parseInt(g, 16));
    }
    return out;
  };
  const head = parse(halves[0]);
  const rest = halves.length === 2 ? parse(halves[1]) : [];
  if (head === null || rest === null) return null;
  if (halves.length === 1) return head.length === 8 ? head : null;
  const fill = 8 - head.length - rest.length;
  if (fill < 1) return null;
  return [...head, ...new Array<number>(fill).fill(0), ...rest];
}

/**
 * 接続の回数を数える鍵。
 * - IPv4: アドレスそのもの。IPv4射影のIPv6もIPv4として数える
 * - IPv6: 上位64 bit（/64）だけ。端末は /64を丸ごと持つのでアドレスを変えて上限を逃れられないようにする
 * - ヘッダがない: 全部で1つの鍵。ローカルで試すときだけ起きる
 * - 読めない文字: その文字のまま
 */
export function connectLimitKey(ip: string | null): string {
  if (ip === null) return "no-ip";
  const s = ip.trim();
  if (isIpv4(s)) return `v4:${s}`;
  const g = parseIpv6(s);
  if (g === null) return `raw:${s.toLowerCase().slice(0, 64)}`;
  if (g.slice(0, 5).every((x) => x === 0) && g[5] === 0xffff) {
    return `v4:${g[6] >> 8}.${g[6] & 255}.${g[7] >> 8}.${g[7] & 255}`;
  }
  return `v6:${g.slice(0, 4).map((x) => x.toString(16)).join(":")}`;
}

/**
 * WebSocketを閉じる番号。4000〜4999はアプリが決めてよい番号。下3桁は意味の近いHTTPの番号に揃えた。
 * 誤りで閉じるときは先に{"t":"error","code":<名前>}を1通送る。閉じる番号を読めない作りのクライアントのため。
 */
export const Close = {
  Done: 1000,
  /** JSONでない・知らないt・送ってよい役割や順番でない・バイナリ。 */
  BadMessage: 4400,
  Expired: 4408,
  PeerLeft: 4410,
  /** 1通がMESSAGE_MAX_BYTESを超えたか、コードがCODE_MAX_CHARSを超えた。 */
  TooLarge: 4413,
  /** hostが観戦を断っている。後から来た観戦者にも、待っていた観戦者にも使う。 */
  Refused: 4403,
  BadCode: 4422,
  /** 一覧に載せられる数（全体か同じ鍵から）を超えた。 */
  ListFull: 4429,
} as const;

export type CloseName =
  | "done"
  | "bad_message"
  | "expired"
  | "peer_left"
  | "too_large"
  | "refused"
  | "bad_code"
  | "list_full";

export const CLOSE_NAME: Record<number, CloseName> = {
  [Close.Done]: "done",
  [Close.BadMessage]: "bad_message",
  [Close.Expired]: "expired",
  [Close.PeerLeft]: "peer_left",
  [Close.TooLarge]: "too_large",
  [Close.Refused]: "refused",
  [Close.BadCode]: "bad_code",
  [Close.ListFull]: "list_full",
};

/**
 * 入室のURLのクエリ`?cid=<16進32文字>`。クライアントが起動ごとに作る乱数。同じ人の入り直しを見分ける。
 * 同じcidの前の接続は新しい接続に置き換える。置き換えないと届かなかった入室が残って3人目として断られ続けることがある。
 * ないときと形が違うときは、付けない古いクライアントと同じに扱う。
 */
export const CLIENT_ID_PARAM = "cid";
export const CLIENT_ID_LEN = 32;
const CLIENT_ID_RE = /^[0-9a-f]{32}$/;

export function parseClientId(raw: string | null): string | null {
  return raw !== null && CLIENT_ID_RE.test(raw) ? raw : null;
}

/** パスの中のルーム名のエンコードを戻す。戻せないか長すぎればnull（入口が400を返す）。`+`は空白に戻さない。 */
export function decodeRoomName(segment: string): string | null {
  if (segment.length > ROOM_SEGMENT_MAX_CHARS) return null;
  try {
    return decodeURIComponent(segment);
  } catch {
    return null;
  }
}

/** ルーム名をROOM_NAME_FOLDの順に揃える。使えない名前ならnull（入口が400を返す）。 */
export function normalizeRoomName(raw: string): string | null {
  // 片方だけのサロゲートを断る。decodeRoomNameを通った名前には出ないが、直接呼ばれることもある。
  if (!raw.isWellFormed()) return null;
  if (utf8Length(raw) > ROOM_NAME_MAX_BYTES) return null;
  if (ROOM_NAME_CONTROL_RE.test(raw)) return null;
  for (const c of ROOM_NAME_BAD_CHARS) {
    if (raw.includes(c)) return null;
  }
  if (ROOM_NAME_BAD_NAMES.includes(raw)) return null;
  const key = raw.normalize("NFKC").trim().toLowerCase();
  const chars = [...key].length;
  if (chars < ROOM_NAME_MIN || chars > ROOM_NAME_MAX) return null;
  return key;
}

/** ルームのパスからルーム名の部分をエンコードしたまま取り出す。ルームのパスでなければnull。 */
export function roomNameFromPath(pathname: string): string | null {
  if (!pathname.startsWith(PROTO_PATH_PREFIX)) return null;
  const rest = pathname.slice(PROTO_PATH_PREFIX.length);
  if (rest.length === 0 || rest.includes("/")) return null;
  return rest;
}

export type Parsed =
  | { kind: "offer"; code: string }
  | { kind: "answer"; code: string }
  /** 観戦を断る。観戦用のルームのhostが1回だけ送れる。 */
  | { kind: "refuse" }
  | { kind: "error"; close: number };

/** 届いた1通を読む。順番と役割はRoomが調べる。大きな文をJSONとして解かないように大きさを最初に見る。 */
export function parseClientMessage(data: string | ArrayBuffer): Parsed {
  if (typeof data !== "string") return { kind: "error", close: Close.BadMessage };
  if (utf8Length(data) > MESSAGE_MAX_BYTES) return { kind: "error", close: Close.TooLarge };
  let v: unknown;
  try {
    v = JSON.parse(data);
  } catch {
    return { kind: "error", close: Close.BadMessage };
  }
  if (typeof v !== "object" || v === null || Array.isArray(v)) {
    return { kind: "error", close: Close.BadMessage };
  }
  const o = v as Record<string, unknown>;
  if (o.t === "refuse") return { kind: "refuse" };
  if (o.t !== "offer" && o.t !== "answer") return { kind: "error", close: Close.BadMessage };
  const c = checkCode(o.code);
  if (c !== null) return { kind: "error", close: c };
  return { kind: o.t, code: o.code as string };
}

export function checkCode(code: unknown): number | null {
  if (typeof code !== "string") return Close.BadMessage;
  if (code.length > CODE_MAX_CHARS) return Close.TooLarge;
  // 前後の空白も断る。空白はDLLが取り除いて送る決まり。サーバーは1通りの形だけを渡す。
  if (!CODE_RE.test(code)) return Close.BadCode;
  return null;
}

function utf8Length(s: string): number {
  return new TextEncoder().encode(s).byteLength;
}

export type ServerMessage =
  | { t: "room"; role: "host" | "guest"; expires_at: number }
  | { t: "queue"; expires_at: number }
  | { t: "paired"; room: string; order: "first" | "second" }
  /** ticketは対戦のルームで最初に揃ったときにSEAT_KEYがあれば付く。 */
  | { t: "matched"; expires_at: number; ticket?: string }
  /** ticketは対戦のルームのguestへ渡すときにSEAT_KEYがあれば付く。 */
  | { t: "peer"; code: string; ticket?: string }
  | { t: "listed" }
  | { t: "list"; items: WatchItem[] | LobbyItem[] }
  | { t: "created"; room: string }
  | { t: "error"; code: CloseName };
