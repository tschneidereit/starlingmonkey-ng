// Streams release the chunks a listener got while they read a synchronous source. Needs
// `--expose-gc`.

import { Readable } from "node:stream";
import { eq, once } from "./harness.mjs";

const COUNT = 100;

/** The number of chunks of the stream `create` returns that a `gc()` for the last one collects. */
async function collected(create) {
  let finalized = 0;
  let received = 0;
  const registry = new FinalizationRegistry(() => finalized++);
  const readable = create();
  readable.on("data", (chunk) => {
    registry.register(chunk);
    if (++received === COUNT) gc();
  });
  await once(readable, "end");
  await new Promise((resolve) => setTimeout(resolve, 20));
  eq(received, COUNT, "every chunk is received");
  return finalized;
}

const pushing = await collected(() => {
  let pushed = 0;
  return new Readable({
    objectMode: true,
    read() {
      this.push(pushed++ < COUNT ? { pushed } : null);
    },
  });
});
eq(pushing > COUNT / 2, true, `chunks of a synchronous read() are collected (${pushing})`);

// The iterator's first value is a promise, after which one loop pulls the other values.
const iterating = await collected(() =>
  Readable.from(
    (function* () {
      yield Promise.resolve({ index: 0 });
      for (let index = 1; index < COUNT; index++) yield { index };
    })(),
  ),
);
eq(iterating > COUNT / 2, true, `values of a synchronous iterator are collected (${iterating})`);
