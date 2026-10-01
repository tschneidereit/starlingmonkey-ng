// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

addEventListener("fetch", (event) => event.respondWith(new Response(String(6 * 7))));
