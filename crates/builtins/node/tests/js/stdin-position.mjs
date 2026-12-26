// Positional reads of standard input, which is a file that contains `abcdef`. Prints the bytes
// read.

import { readSync } from "node:fs";

const read = (position) => {
  const buffer = Buffer.alloc(2);
  return buffer.toString("latin1", 0, readSync(0, buffer, 0, 2, position));
};
console.log([read(3), read(null), read(0), read(null)].join(" "));
