// Requires itself, a module in a cycle with it, and a module that imports it.
import { createRequire } from "node:module";
import attempt from "./attempt.cjs";
import "./evaluating-peer.mjs";
const require = createRequire(import.meta.url);
export const results = ["./evaluating.mjs", "./evaluating-peer.mjs", "./imports-evaluating.mjs"].map(
  (specifier) => attempt(require, specifier),
);
