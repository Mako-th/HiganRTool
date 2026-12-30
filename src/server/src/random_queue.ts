// ランダムマッチの待ち列。ビルドの識別ごとにDurable Object（`b<ビルドの識別>`）を1つ使う。
// 1. 2人目が来たらすぐペアにする。そのため待っている人は多くても1人
// 2. 推測できない新しいルーム名（`newRandomRoomName`）を2人へ送り、接続を閉じる
// 3. 2人はそのルーム（room.ts）へ入り直し、接続コードを渡し合う
//
// 状態はroom.tsと同じくWebSocketのattachmentにだけ持つ。
// ログ（console）には何も書かない。ルーム名・IPアドレス・cidを出さないため。

import { DurableObject } from "cloudflare:workers";
import {
  CLIENT_ID_PARAM,
  CLOSE_NAME,
  Close,
  PING_TEXT,
  PONG_TEXT,
  RANDOM_QUEUE_TTL_MS,
  type ServerMessage,
  newRandomRoomName,
  parseClientId,
} from "./rules";

interface QueueAtt {
  /** 待ち列に入った順の番号（待っている接続の最大 + 1）。小さい方がfirstになる。 */
  seq: number;
  deadline: number;
  cid: string | null;
  done: boolean;
}

const OPEN = 1;

export class RandomQueue extends DurableObject<Env> {
  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair(PING_TEXT, PONG_TEXT));
  }

  async fetch(req: Request): Promise<Response> {
    const now = Date.now();
    this.expireIfDue(now);

    // 同じ人が入り直したら前の接続を閉じる。閉じないと自分自身とペアになることがある。
    const cid = parseClientId(new URL(req.url).searchParams.get(CLIENT_ID_PARAM));
    if (cid !== null) {
      for (const w of this.live()) {
        if (att(w).cid === cid) closeWith(w, Close.Done, false);
      }
    }

    const live = this.live();
    const seq = live.reduce((m, w) => Math.max(m, att(w).seq), -1) + 1;
    const deadline = now + RANDOM_QUEUE_TTL_MS;
    const pair = new WebSocketPair();
    const client = pair[0];
    const server = pair[1];
    this.ctx.acceptWebSocket(server);
    const a: QueueAtt = { seq, deadline, cid, done: false };
    server.serializeAttachment(a);
    send(server, { t: "queue", expires_at: Math.floor(deadline / 1000) });
    this.tryPair();
    await this.scheduleAlarm();
    return new Response(null, { status: 101, webSocket: client });
  }

  /** 待っている人が送ってよいのはpingだけ。pingは自動で返答するのでここへは来ない。ほかが来たら閉じる。 */
  async webSocketMessage(ws: WebSocket, _message: string | ArrayBuffer): Promise<void> {
    if (att(ws).done) return;
    closeWith(ws, Close.BadMessage, true);
    await this.scheduleAlarm();
  }

  async webSocketClose(ws: WebSocket, _code: number, _reason: string, _wasClean: boolean): Promise<void> {
    await this.gone(ws);
  }

  async webSocketError(ws: WebSocket, _error: unknown): Promise<void> {
    await this.gone(ws);
  }

  async alarm(): Promise<void> {
    this.expireIfDue(Date.now());
    await this.scheduleAlarm();
  }

  private live(): WebSocket[] {
    return this.ctx.getWebSockets().filter((w) => w.readyState === OPEN && !att(w).done);
  }

  /** 先に入った2人から順にペアにする。 */
  private tryPair(): void {
    const waiting = this.live().sort((x, y) => att(x).seq - att(y).seq);
    while (waiting.length >= 2) {
      const first = waiting.shift() as WebSocket;
      const second = waiting.shift() as WebSocket;
      const room = newRandomRoomName();
      send(first, { t: "paired", room, order: "first" });
      send(second, { t: "paired", room, order: "second" });
      closeWith(first, Close.Done, false);
      closeWith(second, Close.Done, false);
    }
  }

  private expireIfDue(now: number): void {
    for (const w of this.live()) {
      if (now >= att(w).deadline) closeWith(w, Close.Expired, true);
    }
  }

  /** 次に期限が来る時刻にアラームを掛ける。失敗しても（無料枠の使い切りなど）入室は断らない。期限の過ぎた接続は次の入室か次のアラームで閉じる。 */
  private async scheduleAlarm(): Promise<void> {
    try {
      const live = this.live();
      if (live.length === 0) {
        await this.ctx.storage.deleteAlarm();
        return;
      }
      await this.ctx.storage.setAlarm(Math.min(...live.map((w) => att(w).deadline)));
    } catch {
      // ここで例外を出すと受け付けたWebSocketが待ち列に残ったまま500を返すことになる。期限が遅れる方がよい。
    }
  }

  private async gone(ws: WebSocket): Promise<void> {
    const a = att(ws);
    if (a.done) return;
    a.done = true;
    trySerialize(ws, a);
    try {
      ws.close(1000, "bye");
    } catch {
      // 閉じた後の二重のclose。
    }
    await this.scheduleAlarm();
  }
}

function att(ws: WebSocket): QueueAtt {
  return ws.deserializeAttachment() as QueueAtt;
}

function trySerialize(ws: WebSocket, a: QueueAtt): void {
  try {
    ws.serializeAttachment(a);
  } catch {
    // 閉じたWebSocketには書けないことがある。その接続はlive()がreadyStateで除く。
  }
}

function send(ws: WebSocket, m: ServerMessage): void {
  try {
    ws.send(JSON.stringify(m));
  } catch {
    // 相手が先に切れた。
  }
}

function closeWith(ws: WebSocket, code: number, withError: boolean): void {
  const a = att(ws);
  a.done = true;
  trySerialize(ws, a);
  const name = CLOSE_NAME[code] ?? "bad_message";
  if (withError && name !== "done") send(ws, { t: "error", code: name });
  try {
    ws.close(code, name);
  } catch {
    // 二重のclose。
  }
}
