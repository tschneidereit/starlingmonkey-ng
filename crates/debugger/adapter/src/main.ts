// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import type { DebugProtocol } from "@vscode/debugprotocol";
import { Adapter } from "./adapter";

const adapter = new Adapter(new Debugger(), contentGlobal);

globalThis.handleMessage = (json) => {
  let message: DebugProtocol.ProtocolMessage;
  try {
    message = JSON.parse(json) as DebugProtocol.ProtocolMessage;
  } catch (error) {
    const reason = error instanceof Error ? error.message : String(error);
    adapter.output("important", `Debug adapter error: a client message isn't JSON: ${reason}\n`);
    return;
  }
  adapter.handle(message);
};

globalThis.handleConsole = (category, output, group) => {
  adapter.consoleOutput(category, output, group);
};
