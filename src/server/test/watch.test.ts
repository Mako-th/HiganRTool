// 進行中のランダムマッチの一覧の検査。入口（index.tsの /v0/watch/<ビルドの識別>/postとview）から一覧（watch_list.ts）までを、ローカルのworkerdの上で本物のWebSocketを使って通す。
import { env } from "cloudflare:workers";
import { runDurableObjectAlarm, runInDurableObject } from "cloudflare:test";
import { describe, expect, it } from "vitest";
import spectateNamesJson from "../../../tests/fixtures/room/spectate_names.json";
import {
  CONNECT_LIMIT_PER_MINUTE,
  Close,
  MESSAGE_MAX_BYTES,
  PING_TEXT,
  WATCH_CAP_MAX,
  WATCH_MAX_PER_IP,
  WATCH_MAX_TOTAL,
  WATCH_STALE_MS,
  WATCH_VIEW_MAX_PER_KEY,
  WATCH_VIEW_MAX_TOTAL,
  WATCH_VIEW_SWEEP_MS,
  WATCH_VIEW_TTL_MS,
  newRandomRoomName,
  spectateRoomName,
} from "../src/rules";
import {
  Client,
  connect,
  connectRandom,
  connectWatch,
  freshBuild,
  freshIp,
  freshRoom,
  rawConnect,
  sameSlash64,
  sleep,
  stubFor,
  ticketFor,
} from "./helpers";

const W_RE = /^w\.[0-9a-f]{16}$/;

function listStub(build: number): DurableObjectStub {
  return env.WATCH_LIST.get(env.WATCH_LIST.idFromName(`b${build}`));
}

async function post(over: Record<string, unknown> = {}): Promise<Record<string, unknown>> {
  // チケットは、そのルーム名で対戦が成立した2人に渡るものと同じ（検査用のSEAT_KEYで作る）。roomが文字列でない誤りの検査では形だけの文字列にする。
  const room = "room" in over ? over.room : newRandomRoomName();
  const ticket = typeof room === "string" ? await ticketFor(await spectateRoomName(room)) : "0.0.x";
  return {
    t: "post",
    room,
    p1: "Alice",
    p2: "Bob",
    mode: "rollback",
    delay: 1,
    watchers: 0,
    cap: WATCH_CAP_MAX,
    ticket,
    ...over,
  };
}

/** 一覧に載せるエンドポイントに接続してpostを送り、`listed`を受けるところまで。 */
async function listed(build: number, over: Record<string, unknown> = {}, ip?: string): Promise<{ c: Client; room: string }> {
  const c = await connectWatch(build, "post", ip);
  const m = await post(over);
  c.sendJson(m);
  expect(await c.next(), JSON.stringify(over)).toEqual({ t: "listed" });
  return { c, room: m.room as string };
}

/** 一覧を見るエンドポイントに接続して最初の`list`を返す。 */
async function view(build: number, ip?: string): Promise<{ v: Client; items: any[] }> {
  const v = await connectWatch(build, "view", ip);
  const m = await v.next();
  expect(m.t).toBe("list");
  return { v, items: m.items };
}

/** 一覧に載せるエンドポイントへ送ったメッセージが断られる（error ＋ 閉じるコード）こと。 */
async function refused(build: number, msg: unknown, code: number, name: string, ip?: string): Promise<void> {
  const c = await connectWatch(build, "post", ip);
  c.sendJson(msg);
  expect(await c.next(), JSON.stringify(msg)).toEqual({ t: "error", code: name });
  expect((await c.closed).code, JSON.stringify(msg)).toBe(code);
}

describe("載せる", () => {
  it("post が通ると listed が返り、見る口の一覧には観戦用の名 w.… で載る（q.… は載らない）", async () => {
    const build = freshBuild();
    const { c, room } = await listed(build, { p1: "Alice", p2: "Bob", mode: "delay", delay: 2, watchers: 3, cap: 10 });
    const { v, items } = await view(build);
    expect(items).toHaveLength(1);
    expect(items[0]).toEqual({
      room: await spectateRoomName(room),
      p1: "Alice",
      p2: "Bob",
      mode: "delay",
      delay: 2,
      watchers: 3,
      cap: 10,
    });
    expect(items[0].room).toMatch(W_RE);
    expect(JSON.stringify(items)).not.toContain(room);
    expect(JSON.stringify(items)).not.toContain("q.");
    c.close();
    v.close();
  });

  it("観戦用の名は割り当ての名から導く: 見本（Python の hashlib で作ったもの）と全部一致する", async () => {
    const build = freshBuild();
    const v = spectateNamesJson as Record<string, string>;
    const rooms: string[] = [];
    for (let i = 0; v[`q${i}`] !== undefined; i++) {
      await listed(build, { room: v[`q${i}`] }, freshIp());
      rooms.push(v[`w${i}`]);
    }
    const { items } = await view(build);
    expect(items.map((x) => x.room)).toEqual(rooms);
  });

  it("載った順に並ぶ（入れ違いに載せても、載せた順）", async () => {
    const build = freshBuild();
    const names = ["Zed", "Amy", "Max"];
    const clients: Client[] = [];
    for (const n of names) clients.push((await listed(build, { p1: n }, freshIp())).c);
    const { items } = await view(build);
    expect(items.map((x) => x.p1)).toEqual(names);
  });

  it("2 回目の post・載る前の count・載せる口が view の文を送る・上限を越えた cap・知らない t は 4400", async () => {
    const build = freshBuild();
    const { c } = await listed(build);
    c.sendJson(await post());
    expect(await c.next()).toEqual({ t: "error", code: "bad_message" });
    expect((await c.closed).code).toBe(Close.BadMessage);
    await refused(build, { t: "count", watchers: 1 }, Close.BadMessage, "bad_message");
    await refused(build, { t: "list" }, Close.BadMessage, "bad_message");
    await refused(build, { t: "offer", code: "AAAA" }, Close.BadMessage, "bad_message");
  });

  it("バイナリの文は 4400・大きすぎる文は 4413", async () => {
    const build = freshBuild();
    const a = await connectWatch(build, "post");
    a.send(new Uint8Array([1, 2, 3]).buffer);
    expect((await a.closed).code).toBe(Close.BadMessage);
    const b = await connectWatch(build, "post");
    b.send(JSON.stringify(await post({ pad: "x".repeat(MESSAGE_MAX_BYTES) })));
    expect(await b.next()).toEqual({ t: "error", code: "too_large" });
    expect((await b.closed).code).toBe(Close.TooLarge);
    const c = await connectWatch(build, "post");
    c.send("not json");
    expect((await c.closed).code).toBe(Close.BadMessage);
  });
});

describe("割り当ての名でないものは載せない", () => {
  it("q.＋小文字の 16 進 30 字だけを通す。任意の w.… ・人が打つ名・大文字・前後の空白・長さ違いは 4400 で、一覧に載らない", async () => {
    const build = freshBuild();
    const w = await spectateRoomName(newRandomRoomName());
    const hex = newRandomRoomName().slice(2);
    const bad: unknown[] = [
      w,
      "w." + "0".repeat(16),
      "room-1",
      "q-" + hex,
      "q." + hex.slice(1),
      "q." + hex + "0",
      "Q." + hex,
      "q." + hex.toUpperCase(),
      " q." + hex,
      "q." + hex + "\n",
      "q." + "g".repeat(30),
      "",
      null,
      42,
      ["q." + hex],
    ];
    for (const room of bad) await refused(build, await post({ room }), Close.BadMessage, "bad_message");
    const { items } = await view(build);
    expect(items, "断った名が一覧に載った").toEqual([]);
    // 対照: 形が合えば載る（断るガードが全部を断っているだけではない）。
    await listed(build, { room: "q." + hex });
    expect((await view(build)).items).toHaveLength(1);
  });

  it("名前（p1・p2）の文字: 0x20〜0x7E のうち / ; ` 以外（間の空白・. \" \\ を含む）は通り、空・33 字・前後の空白・/ ; ` ・日本語・制御文字・文字列でないものは 4400", async () => {
    const build = freshBuild();
    for (const ok of ["a", "Alice-1_@", "?", "?abc?", "A".repeat(32), "a b", "a.b", "<b>", 'a"b\\c', "~ !:<_a", "A l.i@ce"]) {
      const { c } = await listed(build, { p1: ok, p2: ok }, freshIp());
      c.close();
    }
    for (const name of ["", "A".repeat(33), " ", " a", "a ", "アリス", "a/b", "a;b", "a`b", "a\n", "a\u0000", "a\u007f", 1, null]) {
      await refused(build, await post({ p1: name }), Close.BadMessage, "bad_message");
      await refused(build, await post({ p2: name }), Close.BadMessage, "bad_message");
    }
  });

  it("名前の \" と \\ は一覧にそのまま載り、見る側の JSON で元の文字に戻る", async () => {
    const build = freshBuild();
    const name = 'a"b\\c d.e';
    const { c } = await listed(build, { p1: name, p2: name }, freshIp());
    const { v, items } = await view(build);
    expect(items).toHaveLength(1);
    expect(items[0]).toMatchObject({ p1: name, p2: name });
    v.close();
    c.close();
  });

  it("方式・遅延・観戦者の数と上限: 範囲の外・整数でない・文字列は 4400", async () => {
    const build = freshBuild();
    for (const over of [
      { mode: "auto" },
      { mode: "Rollback" },
      { mode: 1 },
      { delay: -1 },
      { delay: 16 },
      { delay: 1.5 },
      { delay: "1" },
      { cap: 0 },
      { cap: WATCH_CAP_MAX + 1 },
      { cap: 2.5 },
      { watchers: -1 },
      { watchers: 11 },
      { watchers: 3, cap: 2 },
      { watchers: "0" },
    ]) {
      await refused(build, await post(over), Close.BadMessage, "bad_message");
    }
    // 端の値は通る。
    const a = await listed(build, { delay: 0, cap: 1, watchers: 1, mode: "delay" }, freshIp());
    const b = await listed(build, { delay: 15, cap: WATCH_CAP_MAX, watchers: WATCH_CAP_MAX }, freshIp());
    expect((await view(build)).items).toHaveLength(2);
    a.c.close();
    b.c.close();
  });
});

describe("席の札（本物の対戦なしに載せない）", () => {
  it("否定: 札が無い・文字列でない・別の割り当ての名の札・観戦用の名でなく割り当ての名に作った札・期限切れ・形の悪い札は 4400 で、一覧に載らない", async () => {
    const build = freshBuild();
    const room = newRandomRoomName();
    const w = await spectateRoomName(room);
    const nowSecs = Math.floor(Date.now() / 1000);
    const valid = await ticketFor(w);
    for (const ticket of [
      undefined,
      null,
      42,
      await ticketFor(await spectateRoomName(newRandomRoomName())),
      await ticketFor(room),
      await ticketFor(w, nowSecs - 100, nowSecs - 1),
      valid.slice(0, -1),
      `${valid}x`,
      "",
    ]) {
      const m = await post({ room });
      if (ticket === undefined) delete m.ticket;
      else m.ticket = ticket;
      await refused(build, m, Close.BadMessage, "bad_message");
    }
    expect((await view(build)).items, "断った札で一覧に載った").toEqual([]);
    // 対照: 同じ名の正しいチケットなら載る。
    await listed(build, { room, ticket: valid });
    expect((await view(build)).items).toHaveLength(1);
  });

  it("ランダム対戦で揃った host が matched で受けた札で載せられる（札は導いた観戦用の名に効く）", async () => {
    const qb = freshBuild();
    const a = await connectRandom(qb);
    await a.next();
    const b = await connectRandom(qb);
    await b.next();
    const { room } = await a.next();
    await b.next();
    const ha = await connect(room);
    await ha.next();
    ha.sendJson({ t: "offer", code: "AAAAhost" });
    const hb = await connect(room);
    await hb.next();
    const peer = await hb.next();
    const matched = await ha.next();
    expect(matched.t).toBe("matched");
    const build = freshBuild();
    // host（matchedのチケット）とguest（peerのチケット）のどちらが載せても通る（観戦を配信するのはどちらのPCにもなりうる）。
    const one = await listed(build, { room, ticket: matched.ticket });
    one.c.close();
    await one.c.closed;
    await sleep(50);
    const two = await listed(build, { room, ticket: peer.ticket });
    expect((await view(build)).items.map((x) => x.room)).toEqual([await spectateRoomName(room)]);
    two.c.close();
    ha.close();
    hb.close();
  });
});

describe("数の上限", () => {
  it("1 IP から載せられるのは 2 件まで: 3 件目は list_full（4429）で断り、一覧にも載らない", async () => {
    const build = freshBuild();
    const ip = freshIp();
    await listed(build, {}, ip);
    await listed(build, {}, ip);
    const third = await connectWatch(build, "post", ip);
    third.sendJson(await post());
    expect(await third.next()).toEqual({ t: "error", code: "list_full" });
    expect((await third.closed).code).toBe(Close.ListFull);
    expect((await view(build)).items).toHaveLength(WATCH_MAX_PER_IP);
    // 別のIPからは載る。
    await listed(build, {}, freshIp());
    expect((await view(build)).items).toHaveLength(WATCH_MAX_PER_IP + 1);
  });

  it("IPv6 は /64 で数える（同じ /64 の別の端末も同じ 1 IP）", async () => {
    const build = freshBuild();
    const ip = freshIp();
    await listed(build, {}, ip);
    await listed(build, {}, sameSlash64(ip, 2));
    await refused(build, await post(), Close.ListFull, "list_full", sameSlash64(ip, 3));
  });

  it("載せていた 1 件が切れれば、同じ IP からまた載せられる", async () => {
    const build = freshBuild();
    const ip = freshIp();
    const a = await listed(build, {}, ip);
    await listed(build, {}, ip);
    a.c.close();
    await a.c.closed;
    await sleep(50);
    await listed(build, {}, ip);
  });

  it("全体は 100 件まで: 101 件目は list_full。ビルドの識別が違う一覧とは数えない", async () => {
    const build = freshBuild();
    const open: Client[] = [];
    for (let i = 0; i < WATCH_MAX_TOTAL; i++) open.push((await listed(build, {}, freshIp())).c);
    await refused(build, await post(), Close.ListFull, "list_full", freshIp());
    const { items } = await view(build);
    expect(items).toHaveLength(WATCH_MAX_TOTAL);
    await listed(freshBuild(), {}, freshIp());
    for (const c of open) c.close();
  }, 30_000);

  it("載せる前に繋ぎっぱなしの口は件数に入らない（載せていない接続を 3 つ開いても、2 件は載る）", async () => {
    const build = freshBuild();
    const ip = freshIp();
    const idle = [await connectWatch(build, "post", ip), await connectWatch(build, "post", ip), await connectWatch(build, "post", ip)];
    await listed(build, {}, ip);
    await listed(build, {}, ip);
    for (const c of idle) c.close();
  });

  it("同じ部屋: 別の IP からの同じ名は断り、同じ IP からの載せ直しは前の接続を 1000 で閉じて置き換える（一覧は 1 件のまま）", async () => {
    const build = freshBuild();
    const room = newRandomRoomName();
    const ip = freshIp();
    const first = await listed(build, { room, p1: "Old" }, ip);
    await refused(build, await post({ room, p1: "Other" }), Close.BadMessage, "bad_message", freshIp());
    expect((await view(build)).items.map((x) => x.p1)).toEqual(["Old"]);
    const again = await listed(build, { room, p1: "New" }, ip);
    expect((await first.c.closed).code).toBe(Close.Done);
    const { items } = await view(build);
    expect(items.map((x) => x.p1)).toEqual(["New"]);
    again.c.close();
  });
});

describe("見る口", () => {
  it("開いたときに一覧の全体が届き、載る・数が変わる・切れるたびに全体が届く", async () => {
    const build = freshBuild();
    const { v, items } = await view(build);
    expect(items).toEqual([]);
    const host = await listed(build, { watchers: 0 });
    const afterPost = await v.next();
    expect(afterPost.t).toBe("list");
    expect(afterPost.items).toHaveLength(1);
    expect(afterPost.items[0].watchers).toBe(0);
    // 数の変化: 前の送信から1秒以内なのでまとめて遅れて届く（待たずにアラームを回す）。
    host.c.sendJson({ t: "count", watchers: 4 });
    await sleep(100);
    expect(await v.silentFor(0), "1 秒以内の変化がすぐ届いた").toBeNull();
    expect(await runDurableObjectAlarm(listStub(build))).toBe(true);
    expect((await v.next()).items[0].watchers).toBe(4);
    // 切れる: 一覧から消える。
    host.c.close();
    await host.c.closed;
    const gone = await v.next();
    expect(gone).toEqual({ t: "list", items: [] });
  });

  it("まとめて遅れて届く変化は、アラームを回さなくても 1 秒ほどで自然に届く", async () => {
    const build = freshBuild();
    const { v } = await view(build);
    const host = await listed(build);
    await v.next();
    host.c.sendJson({ t: "count", watchers: 2 });
    const m = await v.next(3000);
    expect(m.items[0].watchers).toBe(2);
  });

  it("同じ数の count では何も送らない・範囲外の count は 4400 で閉じて一覧から消える", async () => {
    const build = freshBuild();
    const { v } = await view(build);
    const host = await listed(build, { watchers: 2, cap: 5 });
    await v.next();
    host.c.sendJson({ t: "count", watchers: 2 });
    expect(await v.silentFor(150)).toBeNull();
    host.c.sendJson({ t: "count", watchers: 6 });
    expect(await host.c.next()).toEqual({ t: "error", code: "bad_message" });
    expect((await host.c.closed).code).toBe(Close.BadMessage);
    expect(await v.next()).toEqual({ t: "list", items: [] });
  });

  it("ビルドの識別が違う一覧は混ざらない", async () => {
    const x = freshBuild();
    const y = freshBuild();
    const a = await listed(x, { p1: "OnX" });
    const b = await listed(y, { p1: "OnY" });
    const vx = await view(x);
    const vy = await view(y);
    expect(vx.items.map((i) => i.p1)).toEqual(["OnX"]);
    expect(vy.items.map((i) => i.p1)).toEqual(["OnY"]);
    // xの変化はyの観戦者へ届かない。
    a.c.close();
    expect(await vx.v.next()).toEqual({ t: "list", items: [] });
    expect(await vy.v.silentFor(150)).toBeNull();
    b.c.close();
  });

  it("見る口が ping 以外を送ると 4400 で閉じる。PING には PONG が返る", async () => {
    const build = freshBuild();
    const { v } = await view(build);
    v.send(PING_TEXT);
    expect(await v.next()).toEqual({ t: "pong" });
    v.sendJson({ t: "post" });
    expect(await v.next()).toEqual({ t: "error", code: "bad_message" });
    expect((await v.closed).code).toBe(Close.BadMessage);
  });

  it("観戦者が何人いても一覧は同じ全体で、観戦者が抜けても載せた人には影響しない", async () => {
    const build = freshBuild();
    const host = await listed(build);
    const vs = [await view(build), await view(build), await view(build)];
    for (const x of vs) expect(x.items).toHaveLength(1);
    vs[0].v.close();
    await vs[0].v.closed;
    await sleep(50);
    expect((await view(build)).items).toHaveLength(1);
    expect(host.c.isClosed).toBe(false);
  });
});

describe("期限（載せた人が生きているか）", () => {
  async function forceAtPast(build: number, field: "at" | "created", ms: number): Promise<void> {
    await runInDurableObject(listStub(build), (_inst, state) => {
      for (const ws of state.getWebSockets()) {
        const a = ws.deserializeAttachment() as Record<string, number>;
        a[field] = Date.now() - ms;
        ws.serializeAttachment(a);
      }
    });
  }

  it("最後の文から WATCH_STALE_MS を越えた載せる口は、アラームで 4408 になり一覧から消える。観戦者へも届く", async () => {
    const build = freshBuild();
    const host = await listed(build);
    const { v } = await view(build);
    await forceAtPast(build, "at", WATCH_STALE_MS + 1000);
    expect(await runDurableObjectAlarm(listStub(build))).toBe(true);
    expect(await host.c.next()).toEqual({ t: "error", code: "expired" });
    expect((await host.c.closed).code).toBe(Close.Expired);
    expect(await v.next()).toEqual({ t: "list", items: [] });
  });

  it("否定: 期限の前にアラームが走っても（古いアラーム）消さない", async () => {
    const build = freshBuild();
    const host = await listed(build);
    const { v, items } = await view(build);
    expect(items).toHaveLength(1);
    await runDurableObjectAlarm(listStub(build));
    expect(await host.c.silentFor(100)).toBeNull();
    expect(host.c.isClosed).toBe(false);
    expect(await v.silentFor(50)).toBeNull();
  });

  it("繋いだまま post を送らない口は、締め切りを過ぎるとアラームで 4408 になる。載せ終えた口は影響を受けない", async () => {
    const build = freshBuild();
    const host = await listed(build);
    const idle = await connectWatch(build, "post");
    await runInDurableObject(listStub(build), (_inst, state) => {
      for (const ws of state.getWebSockets()) {
        const a = ws.deserializeAttachment() as { item: unknown; created: number };
        if (a.item === null) {
          a.created = Date.now() - 60_000;
          ws.serializeAttachment(a);
        }
      }
    });
    expect(await runDurableObjectAlarm(listStub(build))).toBe(true);
    expect(await idle.next()).toEqual({ t: "error", code: "expired" });
    expect((await idle.closed).code).toBe(Close.Expired);
    expect(host.c.isClosed).toBe(false);
  });
});

describe("入口で断るもの", () => {
  it("GET 以外は 405・WebSocket でなければ 426・知らないパスは 404・ビルドの識別が悪ければ 400", async () => {
    for (const method of ["POST", "PUT", "DELETE"]) {
      const r = await rawConnect("/v0/watch/1/view", { method, upgrade: false });
      expect(r.status, method).toBe(405);
      expect(await r.json(), method).toEqual({ error: "method_not_allowed" });
    }
    const plain = await rawConnect("/v0/watch/1/view", { upgrade: false });
    expect(plain.status).toBe(426);
    expect(await plain.json()).toEqual({ error: "upgrade_required" });
    for (const path of ["/v0/watch/1/other", "/v0/watch/1", "/v0/watch/1/", "/v0/watch/1/view/x", "/v0/watch/"]) {
      const r = await rawConnect(path);
      expect(r.status, path).toBe(404);
    }
    for (const bad of ["01", "-1", "abc", "4294967296", "1.5"]) {
      const r = await rawConnect(`/v0/watch/${bad}/view`);
      expect(r.status, bad).toBe(400);
      expect(await r.json(), bad).toEqual({ error: "bad_build" });
    }
  });

  it("1 IP あたりの回数は待ち列・ルームと同じ数えに入る: 見る口を上限回つなぐと 429、ルームへも 429", async () => {
    const ip = freshIp();
    const opened: Client[] = [];
    for (let i = 0; i < CONNECT_LIMIT_PER_MINUTE; i++) {
      const res = await rawConnect(`/v0/watch/${freshBuild()}/view`, { ip });
      expect(res.status, `${i} 回目`).toBe(101);
      opened.push(new Client(res.webSocket!));
    }
    const over = await rawConnect(`/v0/watch/${freshBuild()}/view`, { ip });
    expect(over.status).toBe(429);
    expect(await over.json()).toMatchObject({ error: "rate_limited" });
    const room = await rawConnect("/v0/rooms/limit-shared-watch", { ip });
    expect(room.status).toBe(429);
    const post429 = await rawConnect(`/v0/watch/${freshBuild()}/post`, { ip });
    expect(post429.status).toBe(429);
    for (const c of opened) c.close();
  });

  it("一覧の Durable Object はビルドの識別ごと", () => {
    const build = freshBuild();
    expect(listStub(build).id.equals(listStub(build).id)).toBe(true);
    expect(listStub(build).id.equals(listStub(build + 1).id)).toBe(false);
  });
});

/** ストレージへの書き込み（put / delete / setAlarm / deleteAlarm）を数える。 */
async function countWrites(stub: DurableObjectStub): Promise<{ read: () => Promise<Record<string, number>> }> {
  await runInDurableObject(stub, (_inst, state) => {
    const s = state.storage as unknown as Record<string, any>;
    const c: Record<string, number> = { put: 0, delete: 0, setAlarm: 0, deleteAlarm: 0 };
    for (const k of Object.keys(c)) {
      const orig = s[k].bind(s);
      s[k] = (...args: unknown[]) => {
        c[k] += 1;
        return orig(...args);
      };
    }
    (state as any).__writes = c;
  });
  return { read: () => runInDurableObject(stub, (_inst, state) => ({ ...(state as any).__writes })) };
}

describe("書き込みの回数（無料枠を荒らしに使わせない）", () => {
  it("count を 0 と 1 で交互に 100 通送っても、put は 0 回・setAlarm は数回まで。窓の上限を越えた載せ手は閉じられる", async () => {
    const build = freshBuild();
    const host = await listed(build, { watchers: 0, cap: 5 });
    await view(build);
    const w = await countWrites(listStub(build));
    for (let i = 0; i < 100; i++) host.c.sendJson({ t: "count", watchers: (i + 1) % 2 });
    expect((await host.c.closed).code).toBe(Close.BadMessage);
    const n = await w.read();
    expect(n.put, JSON.stringify(n)).toBe(0);
    expect(n.setAlarm, JSON.stringify(n)).toBeLessThanOrEqual(3);
  });

  it("荒らしでない連打（20 通）は閉じられず、put は 0 回・setAlarm は数回で、最後の数が 2 秒以内に一覧へ届く", async () => {
    const build = freshBuild();
    const host = await listed(build, { watchers: 0, cap: 5 });
    const { v } = await view(build);
    const w = await countWrites(listStub(build));
    for (let i = 0; i < 20; i++) host.c.sendJson({ t: "count", watchers: i % 2 ? 2 : 3 });
    let last = -1;
    const until = Date.now() + 2500;
    while (Date.now() < until && last !== 2) {
      const m = await v.next(2500).catch(() => null);
      if (m === null) break;
      last = m.items[0]?.watchers;
    }
    expect(last, "最後の数（2）が一覧に届かない").toBe(2);
    expect(host.c.isClosed).toBe(false);
    const n = await w.read();
    expect(n.put, JSON.stringify(n)).toBe(0);
    expect(n.setAlarm, JSON.stringify(n)).toBeLessThanOrEqual(3);
  });

  it("起こされ直して印を失っても、次のアラームで全体が届く（lastSent が 0 のとき）", async () => {
    const build = freshBuild();
    const host = await listed(build, { watchers: 0 });
    const { v } = await view(build);
    host.c.sendJson({ t: "count", watchers: 3 });
    await sleep(100);
    expect(await v.silentFor(0)).toBeNull();
    await runInDurableObject(listStub(build), (inst) => {
      (inst as any).flushPending = false;
      (inst as any).lastSent = 0;
    });
    expect(await runDurableObjectAlarm(listStub(build))).toBe(true);
    expect((await v.next()).items[0].watchers).toBe(3);
  });
});

describe("setAlarm が失敗しても入室・載せる操作は通る", () => {
  async function breakAlarm(stub: DurableObjectStub): Promise<void> {
    await runInDurableObject(stub, (_inst, state) => {
      const s = state.storage as unknown as Record<string, any>;
      s.setAlarm = async () => {
        throw new Error("storage quota exceeded");
      };
    });
  }

  it("一覧: 載せる口の接続も post も count も通る", async () => {
    const build = freshBuild();
    await breakAlarm(listStub(build));
    const { c } = await listed(build);
    c.sendJson({ t: "count", watchers: 1 });
    expect(await c.silentFor(100)).toBeNull();
    expect(c.isClosed).toBe(false);
  });

  it("ルーム: 入室は 101 で host が入り、次の人が guest として入れる", async () => {
    const name = freshRoom("alarmfail");
    await breakAlarm(stubFor(name));
    const a = await connect(name);
    expect(await a.next()).toMatchObject({ t: "room", role: "host" });
    const b = await connect(name);
    expect(await b.next()).toMatchObject({ t: "room", role: "guest" });
  });

  it("待ち列: 入室は 101 で、2 人目が来れば組になる", async () => {
    const build = freshBuild();
    await breakAlarm(env.RANDOM_QUEUE.get(env.RANDOM_QUEUE.idFromName(`b${build}`)));
    const a = await connectRandom(build);
    expect(await a.next()).toMatchObject({ t: "queue" });
    await connectRandom(build);
    expect(await a.next()).toMatchObject({ t: "paired", order: "first" });
  });
});

describe("見る口の接続の数と寿命", () => {
  /** 一覧を見る接続の作成時刻だけを過去へずらす（寿命の検査用。一覧に載せる接続は動かさない）。 */
  async function ageViews(build: number, ms: number): Promise<void> {
    await runInDurableObject(listStub(build), (_inst, state) => {
      for (const ws of state.getWebSockets()) {
        const a = ws.deserializeAttachment() as { kind: string; created: number };
        if (a.kind === "view") {
          a.created = Date.now() - ms;
          ws.serializeAttachment(a);
        }
      }
    });
  }

  it("決まりの値: 全体 500 本・同じ鍵 3 本・寿命 10 分", () => {
    expect([WATCH_VIEW_MAX_TOTAL, WATCH_VIEW_MAX_PER_KEY, WATCH_VIEW_TTL_MS]).toEqual([500, 3, 600_000]);
  });

  it("同じ鍵（IPv6 は /64）の 4 本目は、その鍵の一番古い接続を 1000 で閉じて入る。ほかの鍵の接続は閉じない", async () => {
    const build = freshBuild();
    const ip = freshIp();
    const other = await connectWatch(build, "view", freshIp());
    await other.next();
    const mine: Client[] = [];
    for (let i = 0; i < WATCH_VIEW_MAX_PER_KEY; i++) {
      mine.push(await connectWatch(build, "view", sameSlash64(ip, i + 1)));
      await mine[i].next();
      await sleep(5);
    }
    for (const c of mine) expect(c.isClosed).toBe(false);
    const fourth = await connectWatch(build, "view", sameSlash64(ip, 9));
    expect((await fourth.next()).t).toBe("list");
    expect((await mine[0].closed).code).toBe(Close.Done);
    await sleep(50);
    expect(mine[1].isClosed).toBe(false);
    expect(mine[2].isClosed).toBe(false);
    expect(other.isClosed).toBe(false);
    expect(fourth.isClosed).toBe(false);
    // 5本目は2番目に古い接続を閉じる（順に入れ替わる）。
    const fifth = await connectWatch(build, "view", ip);
    await fifth.next();
    expect((await mine[1].closed).code).toBe(Close.Done);
    await sleep(50);
    expect(mine[2].isClosed).toBe(false);
    for (const c of [other, mine[2], fourth, fifth]) c.close();
  });

  it("全体は 500 本まで: 501 本目は 409 room_full で WebSocket を張らずに断る。同じ鍵が自分の古い接続を閉じて入るのは 500 本でも通る。空きができれば入れる", async () => {
    const build = freshBuild();
    const shared = freshIp();
    const mine: Client[] = [];
    for (let i = 0; i < WATCH_VIEW_MAX_PER_KEY; i++) {
      mine.push(await connectWatch(build, "view", sameSlash64(shared, i + 1)));
      await sleep(5);
    }
    const spare = await connectWatch(build, "view", freshIp());
    // 残りはDurable Objectの中で直に作る（500本を入口から開くと遅い）。
    const fake = WATCH_VIEW_MAX_TOTAL - WATCH_VIEW_MAX_PER_KEY - 1;
    await runInDurableObject(listStub(build), (_inst, state) => {
      for (let i = 0; i < fake; i++) {
        const server = new WebSocketPair()[1];
        state.acceptWebSocket(server);
        server.serializeAttachment({ kind: "view", done: false, key: `fake:${i}`, created: Date.now() });
      }
    });
    const over = await rawConnect(`/v0/watch/${build}/view`, { ip: freshIp() });
    expect(over.status).toBe(409);
    expect(await over.json()).toEqual({ error: "room_full" });
    expect(over.webSocket).toBeNull();
    // 一覧に載せる接続は一覧を見る接続の本数に数えない。
    const poster = await connectWatch(build, "post", freshIp());
    poster.close();
    // 同じ鍵の4本目: 自分の一番古い接続が閉じるので全体は増えない。
    const fourth = await connectWatch(build, "view", shared);
    expect((await fourth.next()).t).toBe("list");
    expect((await mine[0].closed).code).toBe(Close.Done);
    expect(spare.isClosed).toBe(false);
    // 空きができれば別の鍵も接続できる。
    spare.close();
    await spare.closed;
    await sleep(50);
    const again = await connectWatch(build, "view", freshIp());
    expect((await again.next()).t).toBe("list");
    for (const c of [...mine, fourth, again]) c.close();
  });

  it("作ってから WATCH_VIEW_TTL_MS で、アラームが expired（4408）で閉じる。期限の前のアラームは閉じない。閉じた後は入り直せる", async () => {
    const build = freshBuild();
    const ip = freshIp();
    const v = await connectWatch(build, "view", ip);
    await v.next();
    // 期限の前（寿命の手前）のアラームでは閉じない。
    await ageViews(build, WATCH_VIEW_TTL_MS - 60_000);
    await runDurableObjectAlarm(listStub(build));
    await sleep(100);
    expect(v.isClosed).toBe(false);
    // 寿命を過ぎたら閉じる。アラームは寿命と関係なく一覧の全体を1通送ることがあるのでerrorまで読み飛ばす。
    await ageViews(build, WATCH_VIEW_TTL_MS + WATCH_VIEW_SWEEP_MS);
    expect(await runDurableObjectAlarm(listStub(build))).toBe(true);
    let m = await v.next();
    while (m.t === "list") m = await v.next();
    expect(m).toEqual({ t: "error", code: "expired" });
    expect((await v.closed).code).toBe(Close.Expired);
    const again = await connectWatch(build, "view", ip);
    expect((await again.next()).t).toBe("list");
    again.close();
  });

  it("見る口を作ると寿命の時刻にアラームが掛かる（載せる口が無くても自然に閉じる）: 作った時刻から TTL 以上 TTL＋刻み以内", async () => {
    const build = freshBuild();
    const before = Date.now();
    const v = await connectWatch(build, "view");
    await v.next();
    const at = await runInDurableObject(listStub(build), (_inst, state) => state.storage.getAlarm());
    expect(at).not.toBeNull();
    expect(at as number).toBeGreaterThanOrEqual(before + WATCH_VIEW_TTL_MS);
    expect(at as number).toBeLessThanOrEqual(Date.now() + WATCH_VIEW_TTL_MS + WATCH_VIEW_SWEEP_MS);
    v.close();
  });

  it("寿命が来た見る口だけが閉じ、載せる口と寿命の来ていない見る口は残る", async () => {
    const build = freshBuild();
    const host = await listed(build);
    const old = await connectWatch(build, "view");
    await old.next();
    await ageViews(build, WATCH_VIEW_TTL_MS + WATCH_VIEW_SWEEP_MS);
    const young = await connectWatch(build, "view");
    await young.next();
    await runDurableObjectAlarm(listStub(build));
    expect((await old.closed).code).toBe(Close.Expired);
    await sleep(50);
    expect(young.isClosed).toBe(false);
    expect(host.c.isClosed).toBe(false);
    host.c.close();
    young.close();
  });

  it("時刻の無い古い attachment の見る口も、次のアラームで閉じる（期限なしで残らない）", async () => {
    const build = freshBuild();
    const v = await connectWatch(build, "view");
    await v.next();
    await runInDurableObject(listStub(build), (_inst, state) => {
      for (const ws of state.getWebSockets()) ws.serializeAttachment({ kind: "view", done: false });
    });
    expect(await runDurableObjectAlarm(listStub(build))).toBe(true);
    expect((await v.closed).code).toBe(Close.Expired);
  });
});

describe("既存の口は変わらない", () => {
  it("ルームと待ち列は今までどおり（ルームの host / guest・待ち列の queue）", async () => {
    const r = await rawConnect("/v0/rooms/watch-regress");
    expect(r.status).toBe(101);
    expect(await new Client(r.webSocket!).next()).toMatchObject({ t: "room", role: "host" });
    const q = await rawConnect(`/v0/random/${freshBuild()}`);
    expect(q.status).toBe(101);
    expect(await new Client(q.webSocket!).next()).toMatchObject({ t: "queue" });
  });
});
