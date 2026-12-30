// 検査はWorkersの実行環境（このPCで動くminiflare / workerd）の中で走る。外へは接続しない。
import { cloudflareTest } from "@cloudflare/vitest-pool-workers";
import { defineConfig } from "vitest/config";

/** 検査用のSEAT_KEY。本物の鍵はwrangler secretで設定し、リポジトリには書かない。 */
const TEST_SEAT_KEY = "test-only-seat-key-not-for-deploy-0123456789";

/** SEAT_KEYがないときの動きを見る検査。別の実行環境で走らせる。 */
const NO_KEY_TESTS = "test/no_seat_key.test.ts";

function workers(bindings: Record<string, string>) {
  return cloudflareTest({
    wrangler: { configPath: "./wrangler.jsonc" },
    // Cloudflare上の本物のサービスには接続しない。全部このPCの中で動かす。
    remoteBindings: false,
    miniflare: { bindings },
  });
}

export default defineConfig({
  test: {
    projects: [
      {
        plugins: [workers({ SEAT_KEY: TEST_SEAT_KEY })],
        // 数十本の接続を使う検査がある。ファイルを並列に走らせると既定の5秒では間に合わない。
        test: { name: "seat-key", include: ["test/**/*.test.ts"], exclude: [NO_KEY_TESTS], testTimeout: 20_000 },
      },
      {
        plugins: [workers({})],
        test: { name: "no-seat-key", include: [NO_KEY_TESTS], testTimeout: 20_000 },
      },
    ],
  },
});
