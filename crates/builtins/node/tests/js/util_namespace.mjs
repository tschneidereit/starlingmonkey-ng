// The module whose namespace `util.mjs` inspects.
import { inspect } from "node:util";
import * as self from "./util_namespace.mjs";

export const early = inspect(self);
export const nested = { c: 1 };
export default function f() {}
