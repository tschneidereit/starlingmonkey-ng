// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import type { DebugProtocol } from "@vscode/debugprotocol";
import { EXCEPTION_FILTERS } from "./exceptions";

/** The capabilities the `initialize` response advertises. */
export const CAPABILITIES: DebugProtocol.Capabilities = {
  exceptionBreakpointFilters: EXCEPTION_FILTERS,
  supportsExceptionInfoRequest: true,
  supportsConditionalBreakpoints: true,
  supportsHitConditionalBreakpoints: true,
  supportsLogPoints: true,
  supportsConfigurationDoneRequest: true,
  supportsTerminateRequest: true,
  supportTerminateDebuggee: true,
  supportsBreakpointLocationsRequest: true,
  supportsSetVariable: true,
  supportsEvaluateForHovers: true,
  supportsLoadedSourcesRequest: true,
  supportsClipboardContext: true,
  supportsFunctionBreakpoints: true,
  supportsCompletionsRequest: true,
  completionTriggerCharacters: ["."],
  supportsSetExpression: true,
  supportsDelayedStackTraceLoading: true,
};
