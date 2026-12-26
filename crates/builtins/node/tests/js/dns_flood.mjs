// A resolver query to the name server on `DNS_FLOOD_PORT`, which truncates its UDP responses and
// sends messages for other queries over TCP without end.

import { promises as dns } from "node:dns";
import { eq } from "./harness.mjs";

const resolver = new dns.Resolver({ timeout: 250, tries: 1 });
resolver.setServers([`127.0.0.1:${globalThis.DNS_FLOOD_PORT}`]);

let ticks = 0;
const interval = setInterval(() => ticks++, 10);
const code = await resolver.resolve4("example.com").then(() => "resolved", (error) => error.code);
clearInterval(interval);
eq(code, "ETIMEOUT", "a server that never stops sending");
eq(ticks > 0, true, "timers run during the query");
