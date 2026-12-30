// 1つのルーム。ルーム名ごとにDurable Object（名前ごとに1つだけ動くサーバー側のオブジェクト）を1つ使う。
// 入れるのは2人まで。先に入った人がhost、後から入った人がguest。
//
// 対戦のルームの流れ:
// 1. hostが接続コードを送る（offer）
// 2. guestが揃ったらguestへhostのコードを渡し（peer）、hostへ相手が来たことを知らせる（matched）
// 3. guestが返答コードを送る（answer）。それをhostへ渡したら成立
// 4. 成立の後も2人の接続を残してルーム名を使用中にする。3人目は断る
//
// 観戦用のルーム（名前が`w.`で始まる）では、対戦の2人のうち観戦者へ配信する側がhost、観戦者がguestになる。
// hostになれるのはチケット（ticket.ts）を持つ人だけ。どちらが配信してもよいように、対戦の2人が揃ったときに両方へ渡す。
//
// 状態はWebSocketのattachmentにだけ持つ。Durable Objectは暇になると眠り、変数は消えるがattachmentは残る。
// 接続コードは認証用の秘密を含むのでストレージには書かない。書くのは期限のアラームだけ。
// ログ（console）にはコードもルーム名もチケットも出さない。

import { DurableObject } from "cloudflare:workers";
import {
  ANSWER_TTL_MS,
  CLIENT_ID_PARAM,
  CLOSE_NAME,
  Close,
  HELD_STALE_MS,
  HELD_SWEEP_MS,
  PING_TEXT,
  PONG_TEXT,
  RoomRefusal,
  type ServerMessage,
  TICKET_PARAM,
  WATCH_ANSWER_TTL_MS,
  decodedRoomNameOfPath,
  isWatchRoomPath,
  normalizedRoomNameOfPath,
  parseClientId,
  parseClientMessage,
  roomTtlForPath,
  spectateRoomName,
} from "./rules";
import { type TicketVerdict, judgeTicket, mintTicket, seatKey } from "./ticket";

type Role = "host" | "guest";

/** コードは1024文字までなので1.1 KBほど。attachmentの上限は同梱のworkerd（1.20260815）で16384 B（ローカルで測った。本番は未確認）。 */
interface Att {
  role: Role;
  /** ルームの期限（UNIXミリ秒）。hostとguestで同じ値。 */
  deadline: number;
  /** hostだけ: 保存している始める側のコード。 */
  code: string | null;
  /** guestだけ: hostのコードを渡したか。 */
  gotPeer: boolean;
  /** こちらから閉じた（または相手のcloseを受けた）印。二重に後始末しないため。 */
  done: boolean;
  /** クライアントの起動ごとの乱数（クエリのcid）。付けない古いクライアントはnull（古いattachmentでは未定義）。 */
  cid: string | null;
  /** hostだけ: 相手が揃ったことを知らせた（matchedを送った）。guestが入れ替わっても2度は送らない。 */
  matched: boolean;
  /** hostだけ: 観戦を断った（refuseを受けた）。断ったhostはルームに残し、来るguestを断り続ける。 */
  refused?: boolean;
  /** 観戦用のルームか（`w.`の名）。refuseは観戦用のルームのhostだけが送れる。 */
  watch?: boolean;
  /** 対戦のルームだけ: この接続が打った名から導いた観戦用のルーム名（チケットに署名する名）。SEAT_KEYがなければ持たない。 */
  wname?: string;
  /** 対戦のルームのhostだけ: 最初に揃ったときに発行したチケットのUNIX秒（入れ替わったguestにも同じ発行のチケットを渡す）。 */
  issued?: number;
  /** 観戦用のルームのhostだけ: ホスト枠を取ったチケットの発行のUNIX秒（より新しいチケットのhostが来たらホスト枠を渡す）。 */
  seat?: number;
  /** 対戦のルームだけ: 成立した（hostへanswerを渡した）UNIXミリ秒。以後はdeadlineでは閉じず生存確認（ping）で調べる。 */
  held?: number;
}

const OPEN = 1;

export class Room extends DurableObject<Env> {
  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    // pingには自動で返答する。Durable Objectが動いた時間だけ課金されるので、pingのたびに動かさないため。
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair(PING_TEXT, PONG_TEXT));
  }

  async fetch(req: Request): Promise<Response> {
    const now = Date.now();
    // アラームは遅れることがあるので、期限の過ぎた接続とpingの途絶えた接続を先に閉じてから人を入れる。
    this.expireIfDue(now);
    this.closeStaleHeld(now);

    const url = new URL(req.url);
    const cid = parseClientId(url.searchParams.get(CLIENT_ID_PARAM));
    // 観戦用のルームならチケットを検証する。誤ったチケットはここで断る。
    // 今いる人を調べてから受け入れるまでの間にawaitがあると別の人が割り込みうる。awaitが要る計算はここで済ませる。
    const watch = isWatchRoomPath(url.pathname);
    const key = await seatKey(this.env.SEAT_KEY);
    let ticket: TicketVerdict = { kind: "none" };
    let wname: string | undefined;
    if (watch) {
      // 入口で名前を検証済みなのでnullにはならないはず。
      const name = normalizedRoomNameOfPath(url.pathname) ?? "";
      ticket = await judgeTicket(key, name, url.searchParams.get(TICKET_PARAM), toSecs(now));
      if (ticket.kind === "bad") return Response.json({ error: "bad_ticket" }, { status: 400 });
    } else if (key !== null) {
      // チケットは観戦用のルーム名に対して発行する。その名前は打ったルーム名から作る。
      // 全角で打つか半角で打つかで違う名前になるので接続ごとに作る。
      wname = await spectateRoomName(decodedRoomNameOfPath(url.pathname) ?? "");
    }
    const fresh = ticket.kind === "valid" ? ticket.issued : null;
    // 同じ人が入り直したら前の接続を閉じる。閉じないと入り直した人が3人目に数えられることがある。
    if (cid !== null) await this.dropStale(cid);

    const live = this.live();
    const seated = live.find((w) => att(w).role === "host");
    let role: Role;
    let deadline: number;
    if (watch && seated !== undefined && fresh !== null && fresh > (att(seated).seat ?? -1)) {
      // より新しいチケットの人が来たのでhostを入れ替える。前のhostと、そのコードを受けた観戦者を閉じる。
      for (const w of live) closeWith(w, Close.PeerLeft, true);
      role = "host";
      deadline = now + roomTtlForPath(url.pathname);
    } else if (live.length === 0) {
      if (watch && fresh === null) return Response.json({ error: RoomRefusal.Full }, { status: 409 });
      role = "host";
      deadline = now + roomTtlForPath(url.pathname);
    } else if (live.length === 1 && att(live[0]).role === "host" && att(live[0]).held === undefined) {
      role = "guest";
      deadline = att(live[0]).deadline;
    } else {
      // 3人目は断る。WebSocketをつなぐ前に断ると課金される時間が短い。
      return Response.json({ error: watch ? RoomRefusal.Full : RoomRefusal.InUse }, { status: 409 });
    }

    const pair = new WebSocketPair();
    const client = pair[0];
    const server = pair[1];
    this.ctx.acceptWebSocket(server, [role]);
    const a: Att = {
      role,
      deadline,
      code: null,
      gotPeer: false,
      done: false,
      cid,
      matched: false,
      watch,
    };
    if (wname !== undefined) a.wname = wname;
    if (watch && role === "host" && fresh !== null) a.seat = fresh;
    server.serializeAttachment(a);
    send(server, { t: "room", role, expires_at: toSecs(deadline) });
    if (role === "guest" && att(live[0]).refused === true) {
      // 観戦を断っているhostのルーム。guestにはコードを渡さずに閉じる。hostは残す。
      await this.fail(server, Close.Refused);
      return new Response(null, { status: 101, webSocket: client });
    }
    if (role === "guest") await this.tryMatch(now);
    await this.scheduleAlarm();
    return new Response(null, { status: 101, webSocket: client });
  }

  async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    const a = att(ws);
    if (a.done) return;
    if (a.held !== undefined) {
      // 成立の後に送ってよいのはpingだけ。pingは自動で返答するのでここへは来ない。ほかが来たら2人とも閉じる。
      await this.fail(ws, Close.BadMessage);
      return;
    }
    const p = parseClientMessage(message);
    if (p.kind === "error") {
      await this.fail(ws, p.close);
      return;
    }
    if (p.kind === "offer") {
      // offerはhostが1回だけ送る。guestの返答コードはhostのコードから作る鍵を使うのでofferが先に要る。
      // 観戦を断ったhostはofferを送れない。
      if (a.role !== "host" || a.code !== null || a.refused === true) {
        await this.fail(ws, Close.BadMessage);
        return;
      }
      a.code = p.code;
      ws.serializeAttachment(a);
      await this.tryMatch(Date.now());
      await this.scheduleAlarm();
      return;
    }
    if (p.kind === "refuse") {
      // refuseは「観戦を断る」。観戦用のルームのhostがofferの前に1回だけ送れる。
      if (a.role !== "host" || a.watch !== true || a.code !== null || a.refused === true) {
        await this.fail(ws, Close.BadMessage);
        return;
      }
      a.refused = true;
      ws.serializeAttachment(a);
      // 待っているguestを閉じる。hostは残して、期限まで後から来るguestも断る。
      for (const w of this.live()) {
        if (att(w).role === "guest") closeWith(w, Close.Refused, true);
      }
      await this.scheduleAlarm();
      return;
    }
    if (a.role !== "guest" || !a.gotPeer) {
      await this.fail(ws, Close.BadMessage);
      return;
    }
    const host = this.live().find((w) => att(w).role === "host");
    if (host === undefined) {
      // hostが抜けるとguestも閉じるのでここへは来ないはず。
      await this.fail(ws, Close.PeerLeft);
      return;
    }
    send(host, { t: "peer", code: p.code });
    if (a.watch === true) {
      closeWith(host, Close.Done, false);
      closeWith(ws, Close.Done, false);
      await this.ctx.storage.deleteAlarm();
      return;
    }
    // 対戦のルームは2人を残す。空けると同じルーム名で別の2人が成立し、観戦用のルームのhostを取り合うことになる。
    const at = Date.now();
    for (const w of [host, ws]) {
      const x = att(w);
      x.held = at;
      w.serializeAttachment(x);
    }
    await this.scheduleAlarm();
  }

  async webSocketClose(ws: WebSocket, _code: number, _reason: string, _wasClean: boolean): Promise<void> {
    await this.gone(ws);
  }

  async webSocketError(ws: WebSocket, _error: unknown): Promise<void> {
    await this.gone(ws);
  }

  /** 期限の過ぎた接続とpingの途絶えた接続を閉じ、次のアラームを掛ける。前にいた人の古いアラームで起きたときは期限前なので誰も閉じない。 */
  async alarm(): Promise<void> {
    const now = Date.now();
    this.expireIfDue(now);
    this.closeStaleHeld(now);
    await this.scheduleAlarm();
  }

  private live(): WebSocket[] {
    return this.ctx.getWebSockets().filter((w) => w.readyState === OPEN && !att(w).done);
  }

  private async tryMatch(now: number): Promise<void> {
    const live = this.live();
    const host = live.find((w) => att(w).role === "host");
    const guest = live.find((w) => att(w).role === "guest");
    if (host === undefined || guest === undefined) return;
    const h = att(host);
    const g = att(guest);
    if (h.code === null || g.gotPeer) return;
    // 2人が揃ったら期限をanswerの期限まで縮める（ルームの期限の方が早ければそのまま）。対戦のルームでは2人とも同じ期限にする。
    // guestが入れ替わって2度目に揃ったときはhostにmatchedを送らず期限も延ばさない。hostのクライアントは2度目のmatchedを順番の誤りとして扱うため。
    const first = h.matched !== true;
    if (first) {
      h.deadline = Math.min(h.deadline, now + ANSWER_TTL_MS);
      h.matched = true;
      if (h.watch !== true) h.issued = toSecs(now);
      host.serializeAttachment(h);
    }
    // 観戦用のルームでは観戦者ごとに短い期限を付ける。過ぎたら観戦者だけを閉じ、hostは次の観戦者を待つ（expireIfDue）。
    g.deadline = h.watch === true ? Math.min(h.deadline, now + WATCH_ANSWER_TTL_MS) : h.deadline;
    g.gotPeer = true;
    guest.serializeAttachment(g);
    // チケットを作る間（await）に次のイベントが来ても同じ成立を2度処理しないよう状態を先に書いておく。
    const code = h.code;
    const deadline = h.deadline;
    const [gt, ht] = await Promise.all([this.ticketOf(g, h.issued), first ? this.ticketOf(h, h.issued) : undefined]);
    send(guest, gt === undefined ? { t: "peer", code } : { t: "peer", code, ticket: gt });
    if (first) send(host, ht === undefined ? { t: "matched", expires_at: toSecs(deadline) } : { t: "matched", expires_at: toSecs(deadline), ticket: ht });
  }

  /** 接続aへ渡すチケット。issuedは発行の時刻（UNIX秒）。観戦用のルーム・SEAT_KEYがないとき・wnameのない古いattachmentでは作らない。 */
  private async ticketOf(a: Att, issued: number | undefined): Promise<string | undefined> {
    if (a.wname === undefined || issued === undefined) return undefined;
    const key = await seatKey(this.env.SEAT_KEY);
    return key === null ? undefined : mintTicket(key, a.wname, issued);
  }

  /**
   * 同じ人（cid）の前の接続を閉じる。
   * - hostだったとき: そのコードはもう使えないのでguestも閉じる
   * - 成立の前のguestだったとき: hostはそのまま待つ。同じ人なのでhostのコードを知っていても害はない
   * - 成立の後: 相手も閉じてルームを空ける。1人だけ残るとルーム名が使用中のままになる
   */
  private async dropStale(cid: string): Promise<void> {
    for (const w of this.live()) {
      const a = att(w);
      if (a.cid !== cid) continue;
      closeWith(w, Close.Done, false);
      if (a.role === "host" || a.held !== undefined) await this.afterLeave(w);
    }
  }

  /** 期限の過ぎた接続を閉じる。成立の後の接続は対象にしない（closeStaleHeldがpingで調べる）。 */
  private expireIfDue(now: number): void {
    const live = this.live().filter((w) => att(w).held === undefined);
    if (live.length === 0) return;
    const host = live.find((w) => att(w).role === "host");
    if (host !== undefined && att(host).watch === true && now < att(host).deadline) {
      // 観戦用のルームでhostの期限がまだなら期限の過ぎた観戦者だけを閉じる。hostは残し、次の観戦者へ同じコードを渡す。
      for (const w of live) {
        if (w !== host && now >= att(w).deadline) closeWith(w, Close.Expired, true);
      }
      return;
    }
    const deadline = Math.min(...live.map((w) => att(w).deadline));
    if (now < deadline) return;
    for (const w of live) closeWith(w, Close.Expired, true);
  }

  /**
   * 成立の後の接続のうち、最後のpingがHELD_STALE_MSより古いものを閉じる。1人でも閉じたらもう1人も閉じてルームを空ける。
   * pingの時刻は自動応答の記録で見る（Durable Objectを起動しなくても残る）。まだ1度もなければ成立の時刻から数える。
   */
  private closeStaleHeld(now: number): void {
    const held = this.live().filter((w) => att(w).held !== undefined);
    const stale = held.filter((w) => now - this.lastSign(w) > HELD_STALE_MS);
    if (stale.length === 0) return;
    for (const w of held) closeWith(w, stale.includes(w) ? Close.Expired : Close.PeerLeft, true);
  }

  private lastSign(ws: WebSocket): number {
    let last = att(ws).held ?? 0;
    try {
      const auto = this.ctx.getWebSocketAutoResponseTimestamp(ws);
      if (auto !== null) last = Math.max(last, auto.getTime());
    } catch {
      // 取得できなければ成立の時刻だけで数える。
    }
    return last;
  }

  /** 次に期限が来る時刻にアラームを掛ける。失敗しても（無料枠の使い切りなど）入室は断らない。期限の過ぎた接続は次の入室か次のアラームで閉じる。 */
  private async scheduleAlarm(): Promise<void> {
    try {
      const live = this.live();
      if (live.length === 0) {
        await this.ctx.storage.deleteAlarm();
        return;
      }
      // 成立の後の接続には期限がないのでHELD_SWEEP_MSごとに起きてpingを調べる。
      const sweep = Date.now() + HELD_SWEEP_MS;
      await this.ctx.storage.setAlarm(Math.min(...live.map((w) => att(w).held === undefined ? att(w).deadline : sweep)));
    } catch {
      // ここで例外を出すと受け付けたWebSocketがルームに残ったまま500を返すことになる。期限が遅れる方がよい。
    }
  }

  private async fail(ws: WebSocket, code: number): Promise<void> {
    closeWith(ws, code, true);
    await this.afterLeave(ws);
  }

  private async gone(ws: WebSocket): Promise<void> {
    const a = att(ws);
    if (a.done) return; // こちらから閉じた接続は後始末が済んでいる。
    a.done = true;
    trySerialize(ws, a);
    try {
      // 互換日付によってはcloseの返事が自動で送られないので自分で返す。二重になっても害はない。
      ws.close(1000, "bye");
    } catch {
    }
    await this.afterLeave(ws);
  }

  /**
   * 1人が抜けた後の処理。次のときは残った人も閉じる:
   * - hostが抜けた
   * - 対戦のルームでhostのコードを受けたguestが抜けた。抜けた人がコードの中の秘密の乱数を知っているので同じコードを次のguestに渡さない
   * - 成立の後にどちらかが抜けた。ルーム名の使用中を解く
   *
   * 対戦のルームでコードを受ける前のguestが抜けたときはhostを残す。
   * 観戦用のルームでも成立の前にguestが抜けたときはhostを残す。観戦用のコードは元からどの観戦者にも同じものを渡すので配信する側を入り直させなくてよい。
   */
  private async afterLeave(ws: WebSocket): Promise<void> {
    const a = att(ws);
    const closeOthers = a.role === "host" || (a.gotPeer && a.watch !== true) || a.held !== undefined;
    for (const other of this.live()) {
      if (other === ws) continue;
      if (closeOthers) closeWith(other, Close.PeerLeft, true);
    }
    await this.scheduleAlarm();
  }
}

function att(ws: WebSocket): Att {
  return ws.deserializeAttachment() as Att;
}

function trySerialize(ws: WebSocket, a: Att): void {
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
  }
}

function toSecs(ms: number): number {
  return Math.floor(ms / 1000);
}
