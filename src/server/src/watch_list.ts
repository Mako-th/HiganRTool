// 進行中のランダムマッチの一覧。ビルドの識別ごとにDurable Objectを1つ使う（idFromName("b<識別>")）。
//
// 接続は2種類:
// - post（載せる接続）: 対戦のホストが持ち続ける。最初の1通`post`で対戦の情報とチケットを送る。切れたら一覧から消す
// - view（見る接続）: 観戦者が一覧を開いている間だけ持つ。開いたときと一覧が変わるたびに一覧の全体を送る。期限（WATCH_VIEW_TTL_MS）が来たら閉じ、クライアントが接続し直す
//
// 載せるときの制限:
// - 送ってもらうのは割り当てのルーム名q.…。観戦用のルーム名w.…はサーバーが計算する。ルーム対戦の観戦用のルームを勝手に載せられないようにするため
// - そのw.…の正しいチケットがなければ断る。対戦していない人に一覧の枠を埋めさせないため
// - q.…は保存せず一覧にも出さない
// - 載せる接続も見る接続も、同じIP（IPv6は /64）の数と全体の数に上限がある（rules.tsのWATCH_…）
//
// 状態はWebSocketのattachmentにだけ持つ。Durable Objectが眠って変数が消えても一覧を作り直せる。ログ（console）には何も書かない。

import { DurableObject } from "cloudflare:workers";
import {
  Close,
  PING_TEXT,
  PONG_TEXT,
  type ServerMessage,
  WATCH_BROADCAST_MIN_MS,
  WATCH_COUNT_BURST,
  WATCH_COUNT_WINDOW_MS,
  WATCH_MAX_PER_IP,
  WATCH_MAX_TOTAL,
  WATCH_STALE_MS,
  WATCH_UNPOSTED_MS,
  WATCH_VIEW_MAX_PER_KEY,
  WATCH_VIEW_MAX_TOTAL,
  WATCH_VIEW_TTL_MS,
  type WatchItem,
  connectLimitKey,
  parsePost,
  parseWatchPath,
  spectateRoomName,
} from "./rules";
import { judgeTicket, seatKey } from "./ticket";
import { OPEN, closeWith, parseObject, send, sweepDeadline } from "./ws_util";

interface PostAtt {
  kind: "post";
  /** IPから作った鍵（connectLimitKey。IPv6は /64）。同じIPから載せた件数を数える。 */
  key: string;
  created: number;
  /** 最後にメッセージが届いた時刻（ms）。 */
  at: number;
  /** 一覧に並べる順。載せたときに、開いている接続の最大 + 1にする。 */
  seq: number;
  /** 一覧に載せた対戦。まだ載せていなければnull。 */
  item: WatchItem | null;
  done: boolean;
  /** countを数える期間の始まり（ms）と、その期間に受けた数。 */
  cw?: number;
  cn?: number;
}

interface ViewAtt {
  kind: "view";
  done: boolean;
  /** IPから作った鍵。同じIPの接続の数を数える。期限はcreatedから数える。古いattachmentにはどちらもない。 */
  key?: string;
  created?: number;
}

type Att = PostAtt | ViewAtt;

export class WatchList extends DurableObject<Env> {
  /** 最後に観戦者へ一覧を送った時刻。眠りから戻ると0になり、次の変化をすぐ送る。 */
  private lastSent = 0;
  /**
   * まだ送っていない変化があるかどうか。ストレージには書かない。変化を連打されると書き込みの枠を使い切られるため。
   * 眠って値が消えても、戻って最初のアラームで必ず全体を送る（alarm）ので観戦者の表示が古いままにはならない。
   */
  private flushPending = false;
  /** 設定してあるアラームの時刻。null = 設定していない、undefined = 分からない（眠りから戻った直後か、設定に失敗した後）。 */
  private alarmAt: number | null | undefined;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair(PING_TEXT, PONG_TEXT));
  }

  async fetch(req: Request): Promise<Response> {
    const now = Date.now();
    const { kind } = parseWatchPath(new URL(req.url).pathname);
    if (kind === null) return Response.json({ error: "not_found" }, { status: 404 });
    const key = connectLimitKey(req.headers.get("CF-Connecting-IP"));
    if (kind === "view") {
      const views = this.liveViews();
      const mine = views.filter((w) => (att(w) as ViewAtt).key === key);
      if (mine.length >= WATCH_VIEW_MAX_PER_KEY) {
        // 同じIPの一番古い接続を閉じて入れ替える。ほかのIPの接続は閉じない。1本減って1本増えるので全体の上限は見ない。
        const oldest = mine.reduce((o, w) => ((att(w) as ViewAtt).created ?? 0) < ((att(o) as ViewAtt).created ?? 0) ? w : o);
        closeWith(oldest, Close.Done, false);
      } else if (views.length >= WATCH_VIEW_MAX_TOTAL) {
        return Response.json({ error: "room_full" }, { status: 409 });
      }
    }
    const pair = new WebSocketPair();
    const client = pair[0];
    const server = pair[1];
    this.ctx.acceptWebSocket(server);
    if (kind === "post") {
      const a: PostAtt = { kind: "post", key, created: now, at: now, seq: 0, item: null, done: false };
      server.serializeAttachment(a);
      await this.scheduleAlarm();
    } else {
      const a: ViewAtt = { kind: "view", done: false, key, created: now };
      server.serializeAttachment(a);
      send(server, this.listMessage());
      await this.scheduleAlarm();
    }
    return new Response(null, { status: 101, webSocket: client });
  }

  async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    const a = att(ws);
    if (a.done) return;
    if (a.kind === "view") {
      // 見る接続が送ってよいのはpingだけ。pingには自動で応答するのでここには来ない。
      closeWith(ws, Close.BadMessage, true);
      return;
    }
    const now = Date.now();
    const o = parseObject(message);
    if (o === Close.TooLarge || o === Close.BadMessage) {
      closeWith(ws, o, true);
      await this.changedIfListed(a);
      return;
    }
    if (o.t === "post" && a.item === null) {
      const p = parsePost(o);
      if (!p.ok) {
        closeWith(ws, Close.BadMessage, true);
        return;
      }
      // awaitは件数を数える前に済ませる。数えてから書くまでの間にawaitがあると別のメッセージが割り込む。
      const room = await spectateRoomName(p.room);
      // 正しいチケットは、そのルーム名で本当に対戦が成立した証拠になる。SEAT_KEYがないときは全部断る。
      const ticket = await judgeTicket(await seatKey(this.env.SEAT_KEY), room, p.ticket, Math.floor(now / 1000));
      if (ticket.kind !== "valid") {
        closeWith(ws, Close.BadMessage, true);
        return;
      }
      const live = this.livePosts().filter((w) => w !== ws);
      const same = live.find((w) => (att(w) as PostAtt).item?.room === room);
      // 同じIPからなら載せ直しとみなして前のものと入れ替える。前の接続が切れたことをサーバーがまだ知らないときに起きる。別のIPからなら断る。
      if (same !== undefined && (att(same) as PostAtt).key !== a.key) {
        closeWith(ws, Close.BadMessage, true);
        return;
      }
      const rest = live.filter((w) => w !== same && (att(w) as PostAtt).item !== null);
      const mine = rest.filter((w) => (att(w) as PostAtt).key === a.key).length;
      if (rest.length >= WATCH_MAX_TOTAL || mine >= WATCH_MAX_PER_IP) {
        closeWith(ws, Close.ListFull, true);
        return;
      }
      if (same !== undefined) closeWith(same, Close.Done, false);
      const seq = live.reduce((m, w) => Math.max(m, (att(w) as PostAtt).seq), -1) + 1;
      a.item = { room, p1: p.p1, p2: p.p2, mode: p.mode, delay: p.delay, watchers: p.watchers, cap: p.cap };
      a.seq = seq;
      a.at = now;
      ws.serializeAttachment(a);
      send(ws, { t: "listed" });
      await this.changed(now);
      return;
    }
    if (o.t === "count" && a.item !== null) {
      const w = o.watchers;
      if (typeof w !== "number" || !Number.isInteger(w) || w < 0 || w > a.item.cap) {
        closeWith(ws, Close.BadMessage, true);
        await this.changed(now);
        return;
      }
      if (a.cw === undefined || now - a.cw >= WATCH_COUNT_WINDOW_MS) {
        a.cw = now;
        a.cn = 0;
      }
      a.cn = (a.cn ?? 0) + 1;
      if (a.cn > WATCH_COUNT_BURST) {
        closeWith(ws, Close.BadMessage, true);
        await this.changed(now);
        return;
      }
      a.at = now;
      const differs = a.item.watchers !== w;
      a.item.watchers = w;
      ws.serializeAttachment(a);
      if (differs) await this.changed(now);
      return;
    }
    closeWith(ws, Close.BadMessage, true);
    await this.changedIfListed(a);
  }

  async webSocketClose(ws: WebSocket, _code: number, _reason: string, _wasClean: boolean): Promise<void> {
    await this.gone(ws);
  }

  async webSocketError(ws: WebSocket, _error: unknown): Promise<void> {
    await this.gone(ws);
  }

  async alarm(): Promise<void> {
    const now = Date.now();
    let changed = false;
    for (const w of this.livePosts()) {
      const a = att(w) as PostAtt;
      if (now >= this.deadline(w, a)) {
        closeWith(w, Close.Expired, true);
        changed ||= a.item !== null;
      }
    }
    for (const w of this.liveViews()) {
      if (now >= viewDeadline(att(w) as ViewAtt)) closeWith(w, Close.Expired, true);
    }
    // lastSentが0なら眠りから戻った後で、flushPendingが消えているかもしれない。念のため全体を送る。
    const flush = this.flushPending || this.lastSent === 0;
    this.flushPending = false;
    this.alarmAt = null;
    if (flush || changed) this.broadcast(now);
    await this.scheduleAlarm();
  }

  private livePosts(): WebSocket[] {
    return this.ctx.getWebSockets().filter((w) => w.readyState === OPEN && att(w).kind === "post" && !att(w).done);
  }

  private liveViews(): WebSocket[] {
    return this.ctx.getWebSockets().filter((w) => w.readyState === OPEN && att(w).kind === "view" && !att(w).done);
  }

  private listMessage(): ServerMessage {
    const items = this.livePosts()
      .map((w) => att(w) as PostAtt)
      .filter((a) => a.item !== null)
      .sort((x, y) => x.seq - y.seq)
      .map((a) => ({ ...(a.item as WatchItem) }));
    return { t: "list", items };
  }

  /** 接続が切れたときの後始末。一覧に載っていたなら観戦者へ知らせる。 */
  private async gone(ws: WebSocket): Promise<void> {
    const a = att(ws);
    if (a.done) return;
    a.done = true;
    try {
      ws.serializeAttachment(a);
    } catch {
      // 閉じたWebSocketには書き込めないことがある。
    }
    try {
      ws.close(1000, "bye");
    } catch {
      // すでに閉じている。
    }
    await this.changedIfListed(a);
  }

  private async changedIfListed(a: Att): Promise<void> {
    if (a.kind === "post" && a.item !== null) await this.changed(Date.now());
    else await this.scheduleAlarm();
  }

  /** 一覧が変わったときに呼ぶ。前に送ってからWATCH_BROADCAST_MIN_MSが過ぎていればすぐ送る。まだならアラームで後からまとめて送る。 */
  private async changed(now: number): Promise<void> {
    if (now - this.lastSent >= WATCH_BROADCAST_MIN_MS) {
      this.broadcast(now);
    } else {
      this.flushPending = true;
    }
    await this.scheduleAlarm();
  }

  private broadcast(now: number): void {
    this.lastSent = now;
    const m = this.listMessage();
    for (const v of this.liveViews()) send(v, m);
  }

  /** 載せる接続を閉じる時刻。pingはDurable Objectを起動せずに自動で応答するので最後のpingの時刻は自動応答の記録から取る。 */
  private deadline(ws: WebSocket, a: PostAtt): number {
    if (a.item === null) return a.created + WATCH_UNPOSTED_MS;
    let last = a.at;
    try {
      const auto = this.ctx.getWebSocketAutoResponseTimestamp(ws);
      if (auto !== null) last = Math.max(last, auto.getTime());
    } catch {
      // 取れなければ最後に届いたメッセージの時刻だけで決める。
    }
    return last + WATCH_STALE_MS;
  }

  /**
   * 一番早い期限にアラームを設定する。setAlarmは書き込みに数えられるので今の予定より早めるときだけ設定し直す。
   * 予定が早すぎても、鳴ったときにalarmが設定し直す。
   * 設定に失敗しても、接続や載せる操作は失敗にしない。期限切れの掃除が次の操作かアラームまで遅れるだけで済む。
   */
  private async scheduleAlarm(): Promise<void> {
    try {
      const times: number[] = this.livePosts().map((w) => this.deadline(w, att(w) as PostAtt));
      for (const w of this.liveViews()) times.push(viewDeadline(att(w) as ViewAtt));
      if (this.flushPending) times.push(this.lastSent + WATCH_BROADCAST_MIN_MS);
      if (this.alarmAt === undefined) this.alarmAt = await this.ctx.storage.getAlarm();
      if (times.length === 0) {
        if (this.alarmAt !== null) {
          await this.ctx.storage.deleteAlarm();
          this.alarmAt = null;
        }
        return;
      }
      const at = Math.min(...times);
      if (this.alarmAt === null || at < this.alarmAt) {
        await this.ctx.storage.setAlarm(at);
        this.alarmAt = at;
      }
    } catch {
      this.alarmAt = undefined;
    }
  }
}

/** 見る接続を閉じる時刻。createdがない古いattachmentは次のアラームで閉じる。 */
function viewDeadline(a: ViewAtt): number {
  return sweepDeadline(a.created ?? 0, WATCH_VIEW_TTL_MS);
}

function att(ws: WebSocket): Att {
  return ws.deserializeAttachment() as Att;
}
