// Prints the chunks of `process.stdin`. With the argument `throw`, the first `data` listener call
// throws. With `unref`, standard input is unreferenced, and a timer keeps the event loop alive until
// the first chunk.

const mode = process.argv[2];
process.on("uncaughtException", (error) => console.log(`uncaught ${error.message}`));

const keepAlive = mode === "unref" ? setTimeout(() => console.log("no data"), 8000) : undefined;
let chunks = 0;
process.stdin.on("data", (data) => {
  console.log(`data ${data.toString().trim()}`);
  clearTimeout(keepAlive);
  if (++chunks === 1 && mode === "throw") throw new Error("listener");
});
process.stdin.on("end", () => console.log(`end ${process.stdin.bytesRead}`));
if (mode === "unref") process.stdin.unref();
