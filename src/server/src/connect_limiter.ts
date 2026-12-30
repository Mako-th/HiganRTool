// 接続の回数を数えるDurable Object。鍵（`connectLimitKey`。IPv4のアドレスかIPv6の /64）ごとに1つ使う。
// 入口（index.ts）がルームなどへ渡す前に`hit()`を1回呼ぶ。数え方は`slideConnectWindow`（rules.ts）。
//
// 許した接続の時刻（最大`CONNECT_LIMIT_PER_MINUTE`個）はストレージに保存する。
// 使われていないDurable Objectは数秒で退去し、メモリの値は消える。メモリだけで数えると上限まで接続して退去を待てば60秒に上限の2倍を通せてしまう。
// - 書くのは許した接続だけ。断る接続が続いても書き込みは増えない
// - 最後に許した接続から60秒たったらアラームで全部消す
// - ログには何も書かない。鍵がIPアドレスなため

import { DurableObject } from "cloudflare:workers";
import { CONNECT_WINDOW_MS, slideConnectWindow } from "./rules";

const KEY = "t";

export class ConnectLimiter extends DurableObject<Env> {
  private stamps: number[] = [];

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    // 前の回数を読み終わるまで要求を受け付けない。
    void ctx.blockConcurrencyWhile(async () => {
      this.stamps = (await ctx.storage.get<number[]>(KEY)) ?? [];
    });
  }

  /** この鍵の接続を1回数える。戻り値: 許すかどうか。 */
  async hit(): Promise<boolean> {
    const now = Date.now();
    const r = slideConnectWindow(this.stamps, now);
    this.stamps = r.stamps;
    if (!r.allowed) return false;
    await this.ctx.storage.put(KEY, r.stamps);
    // アラームの有無は`stamps`が空かどうかで推測せず、ストレージに聞く。
    // putの後にsetAlarmが失敗すると時刻が残っているのにアラームがない状態になる。推測ではこれに気付けず、時刻が永久に残る。
    if ((await this.ctx.storage.getAlarm()) === null) await this.ctx.storage.setAlarm(now + CONNECT_WINDOW_MS);
    return true;
  }

  async alarm(): Promise<void> {
    const now = Date.now();
    const live = this.stamps.filter((t) => t > now - CONNECT_WINDOW_MS);
    this.stamps = live;
    if (live.length === 0) {
      await this.ctx.storage.deleteAll();
      return;
    }
    await this.ctx.storage.put(KEY, live);
    await this.ctx.storage.setAlarm(Math.min(...live) + CONNECT_WINDOW_MS);
  }
}
