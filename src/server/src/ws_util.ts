// 一覧のDurable Object（watch_list.ts・lobby.ts）が共有するWebSocketの関数。
// どちらも状態をattachmentにだけ持つ。その`done`がtrueの接続は閉じたものとして扱う。

import { CLOSE_NAME, Close, MESSAGE_MAX_BYTES, type ServerMessage, WATCH_VIEW_SWEEP_MS } from "./rules";

/** WebSocketのreadyStateの「開いている」。 */
export const OPEN = 1;

/** 接続の期限。作ってからttlMs後をWATCH_VIEW_SWEEP_MSの単位に切り上げる。期限がそろうのでアラームの書き込みが減る。 */
export function sweepDeadline(created: number, ttlMs: number): number {
  return Math.ceil((created + ttlMs) / WATCH_VIEW_SWEEP_MS) * WATCH_VIEW_SWEEP_MS;
}

/** 届いた1通をJSONのオブジェクトとして読む。読めなければ閉じるコードを返す。大きなものを解析しないように先に大きさを見る。 */
export function parseObject(data: string | ArrayBuffer): Record<string, unknown> | typeof Close.TooLarge | typeof Close.BadMessage {
  if (typeof data !== "string") return Close.BadMessage;
  if (new TextEncoder().encode(data).byteLength > MESSAGE_MAX_BYTES) return Close.TooLarge;
  let v: unknown;
  try {
    v = JSON.parse(data);
  } catch {
    return Close.BadMessage;
  }
  if (typeof v !== "object" || v === null || Array.isArray(v)) return Close.BadMessage;
  return v as Record<string, unknown>;
}

export function send(ws: WebSocket, m: ServerMessage): void {
  try {
    ws.send(JSON.stringify(m));
  } catch {
    // 相手が先に切れていた。
  }
}

/** attachmentのdoneをtrueにしてから閉じる。withErrorなら閉じる前にerrorを1通送る。Close.Doneで閉じるときは送らない。 */
export function closeWith(ws: WebSocket, code: number, withError: boolean): void {
  const a = ws.deserializeAttachment() as { done: boolean };
  a.done = true;
  try {
    ws.serializeAttachment(a);
  } catch {
    // 閉じたWebSocketには書き込めないことがある。
  }
  const name = CLOSE_NAME[code] ?? "bad_message";
  if (withError && name !== "done") send(ws, { t: "error", code: name });
  try {
    ws.close(code, name);
  } catch {
    // すでに閉じている。
  }
}
