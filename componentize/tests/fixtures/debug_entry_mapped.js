// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception
//
// `debug_entry.js` naming `debug_entry_mapped.js.map`, which maps line 7 to
// line 3 of `debug_entry_mapped.ts`. Line 7 runs for every request.

addEventListener("fetch", (event) => {
  event.respondWith(new Response(String(6 * 7)));
});
//# sourceMappingURL=debug_entry_mapped.js.map
