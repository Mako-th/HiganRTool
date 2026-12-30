// チケットを作って検証する。チケットは対戦が成立した2人に渡す。
// 観戦用のルームのhostになるときと、対戦を一覧に載せるときに要る。対戦していない人にさせないため。
//
// 形: `<発行のUNIX秒>.<期限のUNIX秒>.<MAC>`
// MACはSEAT_KEY（UTF-8）を鍵にしたHMAC-SHA256。base64url（パディングなし。TICKET_MAC_CHARS文字）で書く。
// 署名する文は、用途のタグ・観戦用のルーム名（w.…）・発行・期限を改行でつないだもの。
// チケットも鍵もログ（console）に出さない。

import { SEAT_KEY_MIN_CHARS, TICKET_MAC_CHARS, TICKET_NUM_MAX_DIGITS, TICKET_PURPOSE, TICKET_TTL_SECS } from "./rules";

const TICKET_NUM = `(0|[1-9][0-9]{0,${TICKET_NUM_MAX_DIGITS - 1}})`;
const TICKET_RE = new RegExp(`^${TICKET_NUM}\\.${TICKET_NUM}\\.([A-Za-z0-9_-]{${TICKET_MAC_CHARS}})$`);

/** 前に作った鍵。SEAT_KEYが変わらない間は使い回す。 */
let cached: { raw: string; key: Promise<CryptoKey> } | null = null;

/** SEAT_KEYからHMACの鍵を作る。設定がないかSEAT_KEY_MIN_CHARSより短ければnull。nullのときはチケットを作らず、チケットが要る操作を断る。 */
export function seatKey(raw: string | undefined): Promise<CryptoKey> | null {
  if (typeof raw !== "string" || raw.length < SEAT_KEY_MIN_CHARS) return null;
  if (cached === null || cached.raw !== raw) {
    const key = crypto.subtle.importKey("raw", new TextEncoder().encode(raw), { name: "HMAC", hash: "SHA-256" }, false, [
      "sign",
      "verify",
    ]);
    cached = { raw, key };
  }
  return cached.key;
}

function signedText(watchName: string, issued: number, expires: number): Uint8Array {
  return new TextEncoder().encode(`${TICKET_PURPOSE}\n${watchName}\n${issued}\n${expires}`);
}

function toBase64Url(bytes: Uint8Array): string {
  let s = "";
  for (const b of bytes) s += String.fromCharCode(b);
  return btoa(s).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function fromBase64Url(text: string): Uint8Array | null {
  try {
    const s = atob(text.replace(/-/g, "+").replace(/_/g, "/"));
    const out = new Uint8Array(s.length);
    for (let i = 0; i < s.length; i++) out[i] = s.charCodeAt(i);
    return out;
  } catch {
    return null;
  }
}

/** 観戦用のルーム名watchNameについてissuedに発行したチケットを作る。 */
export async function mintTicket(
  key: CryptoKey,
  watchName: string,
  issued: number,
  expires: number = issued + TICKET_TTL_SECS,
): Promise<string> {
  const mac = new Uint8Array(await crypto.subtle.sign("HMAC", key, signedText(watchName, issued, expires)));
  return `${issued}.${expires}.${toBase64Url(mac)}`;
}

/**
 * チケットを検証した結果。
 * - none: チケットがない。鍵がなくて検証できないときも含む
 * - bad: 形かMACが合わない。別のルームのチケットもここに入る
 * - expired: MACは正しいが期限を過ぎた
 * - valid: 正しくて期限内。issuedは発行のUNIX秒
 */
export type TicketVerdict = { kind: "none" } | { kind: "bad" } | { kind: "expired" } | { kind: "valid"; issued: number };

/** チケットが観戦用のルームwatchNameのものでnowSecs（UNIX秒）の時点で期限内かを調べる。 */
export async function judgeTicket(
  key: CryptoKey | null,
  watchName: string,
  ticket: string | null,
  nowSecs: number,
): Promise<TicketVerdict> {
  if (ticket === null) return { kind: "none" };
  const m = TICKET_RE.exec(ticket);
  if (m === null) return { kind: "bad" };
  if (key === null) return { kind: "none" };
  const issued = Number(m[1]);
  const expires = Number(m[2]);
  const mac = fromBase64Url(m[3]);
  // base64urlの最後の文字には使わないビットがあり、そこだけが違う文字も同じMACに戻る。1つのチケットの書き方を1通りにするため断る。
  if (mac === null || toBase64Url(mac) !== m[3]) return { kind: "bad" };
  if (!(await crypto.subtle.verify("HMAC", key, mac, signedText(watchName, issued, expires)))) return { kind: "bad" };
  if (nowSecs >= expires) return { kind: "expired" };
  return { kind: "valid", issued };
}
