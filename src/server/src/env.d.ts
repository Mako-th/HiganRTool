// SEAT_KEYは`wrangler secret put SEAT_KEY`で登録する秘密の値。wrangler.jsoncには書かない。wrangler typesが作る型に入らないのでここで足す。
interface Env {
  SEAT_KEY?: string;
}
