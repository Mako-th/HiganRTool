// 検査で共通に使う関数。ルームへのWebSocketの接続と、届いた文を順に待つClientなど。
import { env, exports } from "cloudflare:workers";
import { expect } from "vitest";
import { TICKET_MAC_CHARS, normalizeRoomName } from "../src/rules";
import { mintTicket, seatKey } from "../src/ticket";

// 接続元のIPは文書用のIPv6（RFC 3849の2001:db8::/32）だけを使う。
// 接続の回数は /64ごとに制限されるのでファイルごと（fileTag）と検査ごと（ipSeq）に別の /64にして前の回数を持ち越さない。
const fileTag = Math.floor(Math.random() * 0xffff).toString(16);
let ipSeq = 0;
/** 呼ぶたびに別の接続元（別の /64）を返す。 */
export function freshIp(): string {
  ipSeq += 1;
  return `2001:db8:${fileTag}:${ipSeq.toString(16)}::1`;
}

export function sameSlash64(ip: string, host: number): string {
  return ip.replace(/::1$/, `::${host.toString(16)}`);
}

let roomSeq = 0;
export function freshRoom(prefix = "r"): string {
  roomSeq += 1;
  return `${prefix}-${fileTag}-${roomSeq}`;
}

export function stubFor(name: string): DurableObjectStub {
  const key = normalizeRoomName(name);
  if (key === null) throw new Error(`部屋名の決まりの外: ${JSON.stringify(name)}`);
  return env.ROOMS.get(env.ROOMS.idFromName(key));
}

export function rawConnect(
  path: string,
  init: { ip?: string; upgrade?: boolean; method?: string } = {},
): Promise<Response> {
  const headers: Record<string, string> = { "CF-Connecting-IP": init.ip ?? freshIp() };
  if (init.upgrade !== false) headers.Upgrade = "websocket";
  return exports.default.fetch(`http://rooms.test${path}`, {
    method: init.method ?? "GET",
    headers,
  });
}

export interface Closed {
  code: number;
  reason: string;
}

export class Client {
  private queue: unknown[] = [];
  private waiters: ((m: unknown) => void)[] = [];
  readonly closed: Promise<Closed>;
  private closedFlag = false;

  constructor(readonly ws: WebSocket) {
    let resolveClosed!: (c: Closed) => void;
    this.closed = new Promise((r) => (resolveClosed = r));
    ws.accept();
    ws.addEventListener("message", (e: MessageEvent) => {
      const m = typeof e.data === "string" ? JSON.parse(e.data) : e.data;
      const w = this.waiters.shift();
      if (w) w(m);
      else this.queue.push(m);
    });
    ws.addEventListener("close", (e: CloseEvent) => {
      this.closedFlag = true;
      resolveClosed({ code: e.code, reason: e.reason });
    });
  }

  get isClosed(): boolean {
    return this.closedFlag;
  }

  /** 次の1通。ms待っても来なければ失敗する。 */
  next(ms = 2000): Promise<any> {
    const m = this.queue.shift();
    if (m !== undefined) return Promise.resolve(m);
    return new Promise((resolve, reject) => {
      const t = setTimeout(() => reject(new Error(`no message within ${ms} ms`)), ms);
      this.waiters.push((v) => {
        clearTimeout(t);
        resolve(v);
      });
    });
  }

  async silentFor(ms = 200): Promise<unknown | null> {
    await sleep(ms);
    return this.queue.length > 0 ? this.queue[0] : null;
  }

  sendJson(v: unknown): void {
    this.ws.send(JSON.stringify(v));
  }

  send(v: string | ArrayBuffer): void {
    this.ws.send(v);
  }

  close(): void {
    this.ws.close(1000, "client bye");
  }
}

/** ルームに入るパス。ticketは観戦用のルームのhostになるときに付ける。 */
export function roomPath(room: string, cid?: string, ticket?: string): string {
  const q: string[] = [];
  if (cid !== undefined) q.push(`cid=${cid}`);
  if (ticket !== undefined) q.push(`ticket=${encodeURIComponent(ticket)}`);
  return `/v0/rooms/${encodeURIComponent(room)}${q.length === 0 ? "" : `?${q.join("&")}`}`;
}

/** ルーム名で接続する。DLLと同じく、ルーム名をUTF-8のパーセント符号化でパスに入れる。 */
export async function connect(room: string, ip?: string, cid?: string, ticket?: string): Promise<Client> {
  const res = await rawConnect(roomPath(room, cid, ticket), { ip });
  if (res.status !== 101 || res.webSocket === null) {
    throw new Error(`expected 101, got ${res.status}: ${await res.text()}`);
  }
  return new Client(res.webSocket);
}

let buildSeq = 0;
/** 呼ぶたびに別のビルドの識別を返す。待ち列はビルドの識別ごとに別なのでほかの検査の人とペアにならない。 */
export function freshBuild(): number {
  buildSeq += 1;
  return 1_000_000 + parseInt(fileTag, 16) * 1000 + buildSeq;
}

/** ランダムマッチの待ち列へ接続する（パス`/v0/random/<ビルドの識別>`）。 */
export async function connectRandom(build: number, ip?: string, cid?: string): Promise<Client> {
  const query = cid === undefined ? "" : `?cid=${cid}`;
  const res = await rawConnect(`/v0/random/${build}${query}`, { ip });
  if (res.status !== 101 || res.webSocket === null) {
    throw new Error(`expected 101, got ${res.status}: ${await res.text()}`);
  }
  return new Client(res.webSocket);
}

/** 進行中のランダムマッチの一覧へ接続する。post = 載せる接続、view = 見る接続。 */
export async function connectWatch(build: number, kind: "post" | "view", ip?: string): Promise<Client> {
  const res = await rawConnect(`/v0/watch/${build}/${kind}`, { ip });
  if (res.status !== 101 || res.webSocket === null) {
    throw new Error(`expected 101, got ${res.status}: ${await res.text()}`);
  }
  return new Client(res.webSocket);
}

/** ルーム名ごとの一覧へ接続する（パス`/v0/lobby/<ビルドの識別>/<ルーム名>`。ルーム名は符号化して載せる）。 */
export async function connectLobby(build: number, name: string, ip?: string): Promise<Client> {
  const res = await rawConnect(`/v0/lobby/${build}/${encodeURIComponent(name)}`, { ip });
  if (res.status !== 101 || res.webSocket === null) {
    throw new Error(`expected 101, got ${res.status}: ${await res.text()}`);
  }
  return new Client(res.webSocket);
}

/** ルーム名ごとの一覧のDurable Object。名前は入口（index.ts）と同じ`b<ビルドの識別>:<正規化したルーム名>`。 */
export function lobbyStub(build: number, name: string): DurableObjectStub {
  const key = normalizeRoomName(name);
  if (key === null) throw new Error(`部屋名の決まりの外: ${JSON.stringify(name)}`);
  return env.LOBBY.get(env.LOBBY.idFromName(`b${build}:${key}`));
}

let cidSeq = 0;
/** クライアントが起動ごとに作る乱数（cid。16進32文字）の代わり。呼ぶたびに別の値を返す。 */
export function freshCid(): string {
  cidSeq += 1;
  return `${fileTag.padStart(4, "0")}${cidSeq.toString(16).padStart(4, "0")}`.padEnd(32, "c");
}

export function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

/** チケットの形（発行.期限.MAC）。 */
export const TICKET_RE = new RegExp(`^\\d+\\.\\d+\\.[A-Za-z0-9_-]{${TICKET_MAC_CHARS}}$`);

/** guestに届くpeer。対戦のルームなのでチケットも入っている。 */
export function peerWithTicket(code: string): unknown {
  return { t: "peer", code, ticket: expect.stringMatching(TICKET_RE) };
}

/** 観戦用のルームwのチケットを検査用のSEAT_KEYで作る。期限を省くと発行から24時間。 */
export async function ticketFor(w: string, issued = Math.floor(Date.now() / 1000), expires?: number): Promise<string> {
  const key = await seatKey(env.SEAT_KEY);
  if (key === null) throw new Error("検査の SEAT_KEY が無い");
  return mintTicket(key, w, issued, expires);
}

/** 合成の接続コード（base64urlの文字だけ）。 */
export function fakeCode(tag: string, len = 80): string {
  const base = `AAE${tag}`.replace(/[^A-Za-z0-9_-]/g, "x");
  return (base + "Q".repeat(len)).slice(0, len);
}
