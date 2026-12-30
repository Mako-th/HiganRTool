// ルーム名ごとの一覧。同じルーム名を打った人が待機中の人と試合中の2人をここで見つける。
// ビルドの識別と揃えたルーム名の組み合わせごとにDurable Object（`b<ビルドの識別>:<揃えた名前>`）を1つ使う。
//
// 接続した人は最初は見る側になる。すぐに一覧の全体が届き、変わるたびにまた全体が届く（1秒に1回まで）。
// 最初の1通で次のどちらかを送ると載せる側に変わり、一覧は届かなくなる:
// - create: 待機中の1件を載せる。割り当てたルーム名（`r.…`）が返る。作った人はこの接続を持ったまま、その2人用のルームで相手を待つ
// - post: 試合中の1件を載せる。対戦のホストが成立の後に送る。チケットを調べ、観戦用のルーム名（`w.…`）を載せる。同じ`r.…`の待機中の1件は外す。後から観戦者の数をcountで送る
//
// 載せた1件は接続が切れるかpingが途絶えると消える。見る側の接続は10分で閉じる。
// 試合中の1件に`r.…`とチケットは出さない。
//
// 状態はWebSocketのattachmentにだけ持つ。Durable Objectが眠って変数が消えても一覧を作り直せる。
// ログ（console）には何も書かない。

import { DurableObject } from "cloudflare:workers";
import {
  Close,
  LOBBY_MAX_PER_KEY,
  LOBBY_MAX_TOTAL,
  LOBBY_VIEW_MAX_PER_KEY,
  LOBBY_VIEW_MAX_TOTAL,
  LOBBY_VIEW_TTL_MS,
  type LobbyItem,
  PING_TEXT,
  PONG_TEXT,
  type ServerMessage,
  WATCH_BROADCAST_MIN_MS,
  WATCH_COUNT_BURST,
  WATCH_COUNT_WINDOW_MS,
  WATCH_STALE_MS,
  connectLimitKey,
  newLobbyRoomName,
  parseCreate,
  parseLobbyPost,
  spectateRoomName,
} from "./rules";
import { judgeTicket, seatKey } from "./ticket";
import { OPEN, closeWith, parseObject, send, sweepDeadline } from "./ws_util";

interface Base {
  done: boolean;
  /** `connectLimitKey`の値（IPv4のアドレスかIPv6の /64）。同じ鍵の接続と件数に上限を付けるのに使う。 */
  key: string;
  created: number;
}

interface ViewAtt extends Base {
  kind: "view";
}

interface Listed extends Base {
  /** 最後に文が届いた時刻（UNIXミリ秒）。 */
  at: number;
  /** 載せた順の番号（載っている接続の最大 + 1）。 */
  seq: number;
}

interface WaitAtt extends Listed {
  kind: "wait";
  name: string;
  /** 割り当てたルーム名（`r.…`）。 */
  room: string;
}

interface PlayItem {
  /** 観戦用のルーム名（`w.…`）。割り当てたルーム名（`r.…`）は持たない。 */
  room: string;
  p1: string;
  p2: string;
  mode: string;
  delay: number;
  watch: boolean;
  watchers: number;
  cap: number;
}

interface PlayAtt extends Listed {
  kind: "play";
  item: PlayItem;
  /** countを数える期間の始まり（UNIXミリ秒）。 */
  cw?: number;
  /** 今の期間に受けたcountの数。 */
  cn?: number;
}

type Att = ViewAtt | WaitAtt | PlayAtt;

export class Lobby extends DurableObject<Env> {
  /** 最後に一覧を送った時刻（UNIXミリ秒）。眠って起きた後は0に戻るので次の変化はすぐ送る。 */
  private lastSent = 0;
  /** まだ送っていない変化があるかどうか。眠ると失うが、起きた後の最初のアラームで全体を送るのでストレージには書かない。 */
  private flushPending = false;
  /** 掛けてあるアラームの時刻。null = 掛けていない、undefined = 分からない（起きた直後か、掛けるのに失敗した後）。 */
  private alarmAt: number | null | undefined;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair(PING_TEXT, PONG_TEXT));
  }

  async fetch(req: Request): Promise<Response> {
    const now = Date.now();
    const key = connectLimitKey(req.headers.get("CF-Connecting-IP"));
    const views = this.views();
    const mine = views.filter((w) => att(w).key === key);
    if (mine.length >= LOBBY_VIEW_MAX_PER_KEY) {
      // 同じ鍵の一番古い接続を閉じて受け入れる。ほかの鍵の接続は閉じない。数は増えないので全体の上限は見ない。
      const oldest = mine.reduce((o, w) => (att(w).created < att(o).created ? w : o));
      closeWith(oldest, Close.Done, false);
    } else if (views.length >= LOBBY_VIEW_MAX_TOTAL) {
      return Response.json({ error: "room_full" }, { status: 409 });
    }
    const pair = new WebSocketPair();
    const client = pair[0];
    const server = pair[1];
    this.ctx.acceptWebSocket(server);
    const a: ViewAtt = { kind: "view", done: false, key, created: now };
    server.serializeAttachment(a);
    send(server, this.listMessage());
    await this.scheduleAlarm();
    return new Response(null, { status: 101, webSocket: client });
  }

  async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    const a = att(ws);
    if (a.done) return;
    const now = Date.now();
    const o = parseObject(message);
    if (o === Close.TooLarge || o === Close.BadMessage) {
      closeWith(ws, o, true);
      await this.changedIfListed(a);
      return;
    }
    if (a.kind === "view" && o.t === "create") {
      await this.onCreate(ws, a, o, now);
      return;
    }
    if (a.kind === "view" && o.t === "post") {
      await this.onPost(ws, a, o, now);
      return;
    }
    if (a.kind === "play" && o.t === "count") {
      await this.onCount(ws, a, o, now);
      return;
    }
    closeWith(ws, Close.BadMessage, true);
    await this.changedIfListed(a);
  }

  private async onCreate(ws: WebSocket, a: ViewAtt, o: Record<string, unknown>, now: number): Promise<void> {
    const c = parseCreate(o);
    if (!c.ok) {
      closeWith(ws, Close.BadMessage, true);
      return;
    }
    const live = this.items();
    if (isFull(live, a.key)) {
      closeWith(ws, Close.ListFull, true);
      return;
    }
    const room = newLobbyRoomName();
    const next: WaitAtt = { kind: "wait", done: false, key: a.key, created: a.created, at: now, seq: nextSeq(live), name: c.name, room };
    ws.serializeAttachment(next);
    send(ws, { t: "created", room });
    await this.changed(now);
  }

  private async onPost(ws: WebSocket, a: ViewAtt, o: Record<string, unknown>, now: number): Promise<void> {
    const p = parseLobbyPost(o);
    if (!p.ok) {
      closeWith(ws, Close.BadMessage, true);
      return;
    }
    // awaitの間は別の文が割り込みうる。件数を数えてから書くまでに割り込まれないようawaitが要る計算はここで済ませる。
    const room = await spectateRoomName(p.room);
    // 正しいチケットはこのルームで本当に対戦が成立した証拠になる。なければ載せない。SEAT_KEYがなければ全部断る。
    const ticket = await judgeTicket(await seatKey(this.env.SEAT_KEY), room, p.ticket, Math.floor(now / 1000));
    if (ticket.kind !== "valid") {
      closeWith(ws, Close.BadMessage, true);
      return;
    }
    // 上のawaitの間に同じ接続の別の文が先に載せたか閉じていたら断る。
    if (att(ws).kind !== "view" || att(ws).done) {
      closeWith(ws, Close.BadMessage, true);
      return;
    }
    const live = this.items();
    // 同じ`r.…`の待機中の1件を外す。作った人が誰でもよい。
    const wait = live.find((w) => {
      const x = att(w);
      return x.kind === "wait" && x.room === p.room;
    });
    const same = live.find((w) => {
      const x = att(w);
      return x.kind === "play" && x.item.room === room;
    });
    // 前の接続が切れたことをサーバーがまだ知らないうちの載せ直しなら前の1件を置き換える。別の鍵から同じ試合を載せようとしたら断る。
    if (same !== undefined && att(same).key !== a.key) {
      closeWith(ws, Close.BadMessage, true);
      return;
    }
    const rest = live.filter((w) => w !== wait && w !== same);
    if (isFull(rest, a.key)) {
      closeWith(ws, Close.ListFull, true);
      return;
    }
    if (wait !== undefined) closeWith(wait, Close.Done, false);
    if (same !== undefined) closeWith(same, Close.Done, false);
    const item: PlayItem = { room, p1: p.p1, p2: p.p2, mode: p.mode, delay: p.delay, watch: p.watch, watchers: p.watchers, cap: p.cap };
    const next: PlayAtt = { kind: "play", done: false, key: a.key, created: a.created, at: now, seq: nextSeq(live), item };
    ws.serializeAttachment(next);
    send(ws, { t: "listed" });
    await this.changed(now);
  }

  private async onCount(ws: WebSocket, a: PlayAtt, o: Record<string, unknown>, now: number): Promise<void> {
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
    for (const w of this.items()) {
      if (now >= this.deadline(w, att(w) as WaitAtt | PlayAtt)) {
        closeWith(w, Close.Expired, true);
        changed = true;
      }
    }
    for (const w of this.views()) {
      if (now >= viewDeadline(att(w) as ViewAtt)) closeWith(w, Close.Expired, true);
    }
    // lastSentが0なら起きた直後でflushPendingも失っている。変化が残っていたかもしれないので送る。
    const flush = this.flushPending || this.lastSent === 0;
    this.flushPending = false;
    this.alarmAt = null;
    if (flush || changed) this.broadcast(now);
    await this.scheduleAlarm();
  }

  private live(): WebSocket[] {
    return this.ctx.getWebSockets().filter((w) => w.readyState === OPEN && !att(w).done);
  }

  /** 一覧に載っている接続（待機中と試合中）。 */
  private items(): WebSocket[] {
    return this.live().filter((w) => att(w).kind !== "view");
  }

  private views(): WebSocket[] {
    return this.live().filter((w) => att(w).kind === "view");
  }

  /** 一覧の全体。待機中を先、試合中を後に置き、それぞれ載せた順に並べる。 */
  private listMessage(): ServerMessage {
    const all = this.items().map((w) => att(w) as WaitAtt | PlayAtt);
    const bySeq = (x: Listed, y: Listed) => x.seq - y.seq;
    const waits = all.filter((a): a is WaitAtt => a.kind === "wait").sort(bySeq);
    const plays = all.filter((a): a is PlayAtt => a.kind === "play").sort(bySeq);
    const items: LobbyItem[] = [
      ...waits.map((a): LobbyItem => ({ kind: "wait", name: a.name, room: a.room })),
      ...plays.map(
        (a): LobbyItem => ({
          kind: "play",
          p1: a.item.p1,
          p2: a.item.p2,
          room: a.item.room,
          watch: a.item.watch,
          watchers: a.item.watchers,
          cap: a.item.cap,
          mode: a.item.mode,
          delay: a.item.delay,
        }),
      ),
    ];
    return { t: "list", items };
  }

  /** 接続が切れたときの後始末。一覧に載っていた接続なら見る側へ新しい一覧を送る。 */
  private async gone(ws: WebSocket): Promise<void> {
    const a = att(ws);
    if (a.done) return;
    a.done = true;
    try {
      ws.serializeAttachment(a);
    } catch {
      // 閉じたWebSocketには書けないことがある。その接続はlive()がreadyStateで除く。
    }
    try {
      ws.close(1000, "bye");
    } catch {
      // 閉じた後の二重のclose。
    }
    await this.changedIfListed(a);
  }

  private async changedIfListed(a: Att): Promise<void> {
    if (a.kind !== "view") await this.changed(Date.now());
    else await this.scheduleAlarm();
  }

  /** 一覧が変わったときに呼ぶ。前の送信から最短の間隔が空いていればすぐ送り、空いていなければアラームでまとめて送る。 */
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
    for (const v of this.views()) send(v, m);
  }

  /** 載せた接続を切れたとみなす時刻。最後の文と最後のping（自動応答の時刻）の新しい方から数える。 */
  private deadline(ws: WebSocket, a: WaitAtt | PlayAtt): number {
    let last = a.at;
    try {
      const auto = this.ctx.getWebSocketAutoResponseTimestamp(ws);
      if (auto !== null) last = Math.max(last, auto.getTime());
    } catch {
      // 取得できなければ最後の文の時刻から数える。
    }
    return last + WATCH_STALE_MS;
  }

  /**
   * 次に接続を閉じるか一覧を送る時刻にアラームを掛ける。setAlarmは書き込みに数えられるので今の予定より早めるときだけ掛け直す。
   * 失敗しても例外を出さず、接続や載せる操作は成功にする。期限切れの後始末が次の操作かアラームまで遅れるだけで済む。
   */
  private async scheduleAlarm(): Promise<void> {
    try {
      const times: number[] = this.items().map((w) => this.deadline(w, att(w) as WaitAtt | PlayAtt));
      for (const w of this.views()) times.push(viewDeadline(att(w) as ViewAtt));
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

/** 一覧の件数が上限（全体か同じ鍵から）に達しているかどうか。restは数える接続。 */
function isFull(rest: WebSocket[], key: string): boolean {
  return rest.length >= LOBBY_MAX_TOTAL || rest.filter((w) => att(w).key === key).length >= LOBBY_MAX_PER_KEY;
}

/** 載せた順の次の番号。liveは一覧に載っている接続だけ。 */
function nextSeq(live: WebSocket[]): number {
  return live.reduce((m, w) => Math.max(m, (att(w) as WaitAtt | PlayAtt).seq), -1) + 1;
}

function viewDeadline(a: ViewAtt): number {
  return sweepDeadline(a.created, LOBBY_VIEW_TTL_MS);
}

function att(ws: WebSocket): Att {
  return ws.deserializeAttachment() as Att;
}
