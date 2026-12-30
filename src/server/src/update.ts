// 更新のエンドポイント。配布バージョンのローダー（HiganRTool.exe）が花映塚を起動する前に署名つきの目録とファイルを取りに来る。
// - 目録（MANIFEST_PATH）: 配布場所から取って本文を返す。取れなければ302でリダイレクトする
// - ファイル（FILES_PREFIX + 名前）: いつも302でリダイレクトする
//
// 配布場所（GitHubのReleasesの最新）はwrangler.jsoncのvars.UPDATE_BASE_URLで決める。変えても配布したexeを作り直さなくてよい。
// 目録だけ本文を返すのは、ローダーが応答を約2秒しか待たないため。302を辿るとホストごとに名前解決とTLSの時間がかかる。
// 取った目録はMANIFEST_CACHE_MSの間だけisolateの中に残す。配布場所へ取りに行く回数は起動の回数でなく時間で決まる。
// リダイレクト先やキャッシュを改ざんされても、ローダーは署名の合わない目録と、目録のSHA-256に合わないファイルを使わない。
// パスとファイル名の規則はsrc/core/src/update.rs（MANIFEST_PATH・FILES_PATH・is_allowed_name）に合わせる。

/** 目録のエンドポイント（RustのMANIFEST_PATH）。 */
export const MANIFEST_PATH = "/update/manifest";
/** ファイルのエンドポイントの先頭（RustのFILES_PATH）。後ろにファイル名が付く。 */
export const FILES_PREFIX = "/update/files/";
/** 配布場所に用意する目録のファイル名。 */
export const MANIFEST_ASSET = "manifest.txt";
/** 目録の大きさの上限（RustのMAX_MANIFEST_BYTES）。超えたものはキャッシュも返答もしない。 */
export const MAX_MANIFEST_BYTES = 8 * 1024;
/** 取った目録をキャッシュする時間。新しいバージョンが利用者に見えるまでの遅れの上限でもある。 */
export const MANIFEST_CACHE_MS = 5 * 60 * 1000;
/** 目録を取るときのタイムアウト。ローダーが待つ時間（RustのCHECK_DEADLINE_MS = 2000）の半分にして、302に切り替える時間を残す。 */
export const MANIFEST_FETCH_TIMEOUT_MS = 1000;
/** 名前の長さの上限（RustのMAX_NAME_LEN）。 */
export const MAX_NAME_LEN = 64;
/** 更新で置き換えない名前（RustのRESERVED_NAMES）。利用者のファイル・ツールが作るもの・ゲームのexeなど。大文字と小文字は区別しない。 */
const RESERVED_NAMES: readonly string[] = [
  "HiganRTool.ini",
  "game_path.txt",
  "update_launched.txt",
  "manifest.txt",
  "manifest.unsigned.txt",
  "th09.exe",
  "logs",
  "code",
].map((n) => n.toLowerCase());

/**
 * リダイレクトしてよいファイル名かどうか（Rustのis_allowed_nameと同じ規則）。次を全部満たす名前だけを許す:
 * - ASCIIの英数字と . _ - だけで1〜64文字
 * - . で始まらず終わらず .. を含まない
 * - RESERVED_NAMESにない
 * - .oldでも .newでも終わらない
 * - Windowsのデバイス名（CON・NUL・COM1など）でない
 *
 * 配布するファイル名の一覧は持たない。どれが本物かはローダーが目録の署名で見分ける。
 */
export function isUpdatableFileName(name: string): boolean {
  if (name.length < 1 || name.length > MAX_NAME_LEN) return false;
  if (!/^[A-Za-z0-9._-]+$/.test(name)) return false;
  if (name.startsWith(".") || name.endsWith(".") || name.includes("..")) return false;
  const lower = name.toLowerCase();
  if (RESERVED_NAMES.includes(lower)) return false;
  if (lower.endsWith(".old") || lower.endsWith(".new")) return false;
  const stem = lower.split(".")[0];
  if (["con", "prn", "aux", "nul"].includes(stem) || /^(com|lpt)[0-9]$/.test(stem)) return false;
  return true;
}

export type UpdateTarget =
  | { kind: "redirect"; location: string }
  | { kind: "error"; status: number; error: string };

/**
 * 更新のエンドポイントならリダイレクト先（配布場所`base` + 名前）かエラーを返す。ほかのパスならnull（ルームのエンドポイントへ渡す）。
 * 名前はパーセント符号化を解かずに調べる。`%2e%2e`などは規則に合わないので404になる。
 */
export function updateTarget(pathname: string, base: string | undefined): UpdateTarget | null {
  if (pathname !== "/update" && !pathname.startsWith("/update/")) return null;
  const name = pathname.startsWith(FILES_PREFIX) ? pathname.slice(FILES_PREFIX.length) : null;
  let asset: string;
  if (pathname === MANIFEST_PATH) {
    asset = MANIFEST_ASSET;
  } else if (name !== null && isUpdatableFileName(name)) {
    asset = name;
  } else {
    return { kind: "error", status: 404, error: "not_found" };
  }
  const root = normalizeBase(base);
  if (root === null) return { kind: "error", status: 503, error: "update_not_configured" };
  return { kind: "redirect", location: root + asset };
}

/** 配布場所のURLの末尾を / にそろえる。設定がない・URLでない・httpsでない・? や # が付いているならnull。 */
export function normalizeBase(base: string | undefined): string | null {
  if (!base) return null;
  let url: URL;
  try {
    url = new URL(base);
  } catch {
    return null;
  }
  if (url.protocol !== "https:" || url.search !== "" || url.hash !== "") return null;
  const s = url.toString();
  return s.endsWith("/") ? s : s + "/";
}

export interface UpdateDeps {
  fetch: (input: string, init?: RequestInit) => Promise<Response>;
  now: () => number;
}

const realDeps: UpdateDeps = {
  // globalThis.fetchは呼ぶたびに見る。検査が差し替えられるようにするため。
  fetch: (input, init) => globalThis.fetch(input, init),
  now: () => Date.now(),
};

/** 目録のキャッシュ（URL → 本文と期限）。isolateごとに別。取れなかったことは記録しない。 */
const manifestCache = new Map<string, { body: Uint8Array; expires: number }>();

export function clearManifestCache(): void {
  manifestCache.clear();
}

/** 本文を読む。maxバイトを超えるか本文がなければnull。 */
async function readCapped(res: Response, max: number): Promise<Uint8Array | null> {
  const declared = Number(res.headers.get("Content-Length"));
  if (Number.isFinite(declared) && declared > max) return null;
  if (res.body === null) return null;
  const reader = res.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    total += value.byteLength;
    if (total > max) {
      await reader.cancel();
      return null;
    }
    chunks.push(value);
  }
  const out = new Uint8Array(total);
  let at = 0;
  for (const c of chunks) {
    out.set(c, at);
    at += c.byteLength;
  }
  return out;
}

/**
 * 配布場所の目録の本文。期限内のキャッシュがあればそれを返し、なければ取りに行く。
 * リダイレクトを辿った先が200でない・本文が空か大きすぎる・時間切れのときはnull。
 * Cloudflareのキャッシュ層には任せない。新しいバージョンが利用者に見えるまでの遅れがMANIFEST_CACHE_MSに収まらなくなるため。
 */
async function manifestBody(url: string, deps: UpdateDeps): Promise<Uint8Array | null> {
  const hit = manifestCache.get(url);
  if (hit !== undefined && deps.now() < hit.expires) return hit.body;
  try {
    const res = await deps.fetch(url, { signal: AbortSignal.timeout(MANIFEST_FETCH_TIMEOUT_MS) });
    if (res.status !== 200) return null;
    const body = await readCapped(res, MAX_MANIFEST_BYTES);
    if (body === null || body.byteLength === 0) return null;
    manifestCache.set(url, { body, expires: deps.now() + MANIFEST_CACHE_MS });
    return body;
  } catch {
    return null;
  }
}

/** 更新のエンドポイントの応答。ほかのパスならnull。受けるのはGETとHEADだけ。 */
export async function handleUpdate(
  req: Request,
  base: string | undefined,
  deps: UpdateDeps = realDeps,
): Promise<Response | null> {
  const pathname = new URL(req.url).pathname;
  const t = updateTarget(pathname, base);
  if (t === null) return null;
  if (req.method !== "GET" && req.method !== "HEAD") {
    return Response.json({ error: "method_not_allowed" }, { status: 405, headers: { Allow: "GET, HEAD" } });
  }
  if (t.kind === "error") return Response.json({ error: t.error }, { status: t.status });
  // HEADは本文が要らないので配布場所へ取りに行かずにリダイレクトする。
  if (pathname === MANIFEST_PATH && req.method === "GET") {
    const body = await manifestBody(t.location, deps);
    if (body !== null) {
      // no-storeは途中のキャッシュ層に古い目録を残させないため。
      return new Response(body, {
        headers: { "Content-Type": "text/plain; charset=utf-8", "Cache-Control": "no-store" },
      });
    }
  }
  return new Response(null, {
    status: 302,
    headers: { Location: t.location, "Cache-Control": "no-store" },
  });
}
