// ルームサーバーの入口（Worker）。要求を調べ、パスごとのDurable Objectへ渡す。
// - `/update/…`: 自動更新のファイル（update.ts）
// - `/v0/random/<ビルドの識別>`: ランダムマッチの待ち列
// - `/v0/watch/<ビルドの識別>/post`と`/view`: 進行中のランダムマッチの一覧
// - `/v0/lobby/<ビルドの識別>/<ルーム名>`: ルーム名ごとの一覧
// - `/v0/rooms/<ルーム名>`: ルーム
//
// Durable Objectへの要求は無料枠に数えられる。使えない名前や多すぎる接続は渡す前にここで断る。

import {
  LOBBY_PATH_PREFIX,
  RANDOM_PATH_PREFIX,
  RETRY_AFTER_SECS,
  WATCH_PATH_PREFIX,
  connectLimitKey,
  decodeRoomName,
  normalizeRoomName,
  parseBuildSegment,
  parseLobbyPath,
  parseWatchPath,
  roomNameFromPath,
} from "./rules";

import { handleUpdate } from "./update";

export { ConnectLimiter } from "./connect_limiter";
export { Lobby } from "./lobby";
export { RandomQueue } from "./random_queue";
export { Room } from "./room";
export { WatchList } from "./watch_list";

export default {
  async fetch(req: Request, env: Env): Promise<Response> {
    // 更新はDurable Objectも接続の回数も使わないので最初に見る。
    const update = await handleUpdate(req, env.UPDATE_BASE_URL);
    if (update !== null) return update;
    const url = new URL(req.url);

    // ランダムマッチの待ち列。
    if (url.pathname.startsWith(RANDOM_PATH_PREFIX)) {
      if (req.method !== "GET") return Response.json({ error: "method_not_allowed" }, { status: 405 });
      const build = parseBuildSegment(url.pathname.slice(RANDOM_PATH_PREFIX.length));
      if (build === null) return Response.json({ error: "bad_build" }, { status: 400 });
      if (req.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
        return Response.json({ error: "upgrade_required" }, { status: 426 });
      }
      const limited = await overLimit(req, env);
      if (limited !== null) return limited;
      return env.RANDOM_QUEUE.get(env.RANDOM_QUEUE.idFromName(`b${build}`)).fetch(req);
    }

    // 進行中のランダムマッチの一覧。
    if (url.pathname.startsWith(WATCH_PATH_PREFIX)) {
      if (req.method !== "GET") return Response.json({ error: "method_not_allowed" }, { status: 405 });
      const { build, kind } = parseWatchPath(url.pathname);
      if (kind === null) return Response.json({ error: "not_found" }, { status: 404 });
      if (build === null) return Response.json({ error: "bad_build" }, { status: 400 });
      if (req.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
        return Response.json({ error: "upgrade_required" }, { status: 426 });
      }
      const limited = await overLimit(req, env);
      if (limited !== null) return limited;
      return env.WATCH_LIST.get(env.WATCH_LIST.idFromName(`b${build}`)).fetch(req);
    }

    // ルーム名ごとの一覧。名前はルームと同じ決まりで揃え、揃えた名前ごとのDurable Objectへ渡す。
    // サーバーが割り当てる名前と観戦用の名前（`q.`・`r.`・`w.`で始まる）は断る。人が打った名前と割り当てたルームが混ざらないようにするため。
    if (url.pathname.startsWith(LOBBY_PATH_PREFIX)) {
      if (req.method !== "GET") return Response.json({ error: "method_not_allowed" }, { status: 405 });
      const path = parseLobbyPath(url.pathname);
      if (path.kind !== "ok") {
        return Response.json({ error: path.kind }, { status: path.kind === "not_found" ? 404 : 400 });
      }
      if (req.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
        return Response.json({ error: "upgrade_required" }, { status: 426 });
      }
      const limited = await overLimit(req, env);
      if (limited !== null) return limited;
      return env.LOBBY.get(env.LOBBY.idFromName(`b${path.build}:${path.name}`)).fetch(req);
    }

    const raw = roomNameFromPath(url.pathname);
    if (raw === null) return Response.json({ error: "not_found" }, { status: 404 });
    if (req.method !== "GET") return Response.json({ error: "method_not_allowed" }, { status: 405 });
    // ルーム名はUTF-8のパーセントエンコードで来る。戻せないときは使えない文字と同じ400を返す。
    // 名前は利用者が打った文字なのでログに出さない。
    const decoded = decodeRoomName(raw);
    const name = decoded === null ? null : normalizeRoomName(decoded);
    if (name === null) return Response.json({ error: "bad_room_name" }, { status: 400 });
    if (req.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
      return Response.json({ error: "upgrade_required" }, { status: 426 });
    }
    const limited = await overLimit(req, env);
    if (limited !== null) return limited;

    const stub = env.ROOMS.get(env.ROOMS.idFromName(name));
    return stub.fetch(req);
  },
} satisfies ExportedHandler<Env>;

/**
 * 同じ鍵（`connectLimitKey`。IPv4のアドレスかIPv6の /64）からの接続が多すぎないかを調べる。多すぎれば429の返答、よければnullを返す。
 * 1. Rate Limitingのバインディングで大まかに断る。場所ごとに数えるので正確ではない
 * 2. 通ったものだけをDurable Object（ConnectLimiter）で正確に数える
 *
 * Durable Objectへの要求は断る接続の分も無料枠（1日10万）に数えられる。1がないと大量の接続で使い切られる。
 * 増えるのはルームや待ち列に入るときの1往復だけ。対戦の通信（P2P）は遅くならない。
 * CF-Connecting-IPはCloudflareの入口が付け直すので利用者は偽れない。
 */
async function overLimit(req: Request, env: Env): Promise<Response | null> {
  const key = connectLimitKey(req.headers.get("CF-Connecting-IP"));
  let limited = false;
  try {
    limited = !(await env.CONNECT_LIMIT.limit({ key })).success;
  } catch {
    // 1が失敗したときは通し、2の正確な数え方に任せる。
  }
  if (!limited) {
    try {
      limited = !(await env.CONNECT_LIMITER.get(env.CONNECT_LIMITER.idFromName(key)).hit());
    } catch {
      // 数えられなかったときは通す。ここの故障で全員が接続できなくなるより制限なしで動く方がよい。
      // 失敗した件数が分かるように固定の文だけをログに出す（wrangler tailで数えられる）。鍵・IPアドレス・ルーム名は出さない。
      console.warn("connect_limiter_failed");
    }
  }
  if (!limited) return null;
  return Response.json(
    { error: "rate_limited", retry_after: RETRY_AFTER_SECS },
    { status: 429, headers: { "Retry-After": String(RETRY_AFTER_SECS) } },
  );
}
