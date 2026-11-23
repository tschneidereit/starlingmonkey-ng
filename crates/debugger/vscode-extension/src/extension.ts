// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import * as vscode from "vscode";
import { ProcessAdapter } from "./adapters.ts";
import {
  DEBUG_TYPE,
  problem,
  runtimePath,
  sessionKind,
  workingDirectory,
  type StarlingConfiguration,
} from "./configuration.ts";
import {
  CURRENT_FILE_CONFIGURATIONS,
  DYNAMIC_CONFIGURATIONS,
  PendingDebuggees,
  currentFileConfiguration,
  debuggeeConfiguration,
  supervisorOptions,
} from "./launch.ts";
import { stopAll } from "./processes.ts";
import { Supervisor } from "./supervisor.ts";

const pending = new PendingDebuggees();

export function activate(context: vscode.ExtensionContext): void {
  const log = vscode.window.createOutputChannel("StarlingMonkey Debug");
  context.subscriptions.push(
    log,
    vscode.debug.registerDebugConfigurationProvider(DEBUG_TYPE, {
      resolveDebugConfiguration: resolveWithoutLaunchJson,
      resolveDebugConfigurationWithSubstitutedVariables: validate,
    }),
    vscode.debug.registerDebugConfigurationProvider(
      DEBUG_TYPE,
      { provideDebugConfigurations: () => DYNAMIC_CONFIGURATIONS.map((config) => ({ ...config })) },
      vscode.DebugConfigurationProviderTriggerKind.Dynamic,
    ),
    vscode.debug.registerDebugAdapterDescriptorFactory(DEBUG_TYPE, {
      createDebugAdapterDescriptor: (session) => descriptor(session),
    }),
    vscode.debug.registerDebugAdapterTrackerFactory(DEBUG_TYPE, {
      createDebugAdapterTracker: (session) => (session.configuration.trace ? tracker(session, log) : undefined),
    }),
  );
}

/** Closes the connections of debuggees whose sessions haven't started, and stops every host. */
export async function deactivate(): Promise<void> {
  pending.dispose();
  await stopAll();
}

/**
 * When there is no launch configuration, asks which of `CURRENT_FILE_CONFIGURATIONS` to start for
 * the active JavaScript file.
 */
async function resolveWithoutLaunchJson(
  folder: vscode.WorkspaceFolder | undefined,
  config: vscode.DebugConfiguration,
): Promise<vscode.DebugConfiguration | undefined> {
  if (config.type !== undefined || config.request !== undefined || config.name !== undefined) {
    return config;
  }
  if (vscode.window.activeTextEditor?.document.languageId !== "javascript") {
    void vscode.window.showErrorMessage("Open a JavaScript file or add a StarlingMonkey launch configuration.");
    return undefined;
  }
  const picked = await vscode.window.showQuickPick(
    CURRENT_FILE_CONFIGURATIONS.map(({ configuration, detail }) => ({ label: configuration.name, detail, configuration })),
    { placeHolder: "Select how to run the current file in StarlingMonkey" },
  );
  return picked === undefined ? undefined : currentFileConfiguration(picked.configuration, folder !== undefined);
}

function validate(
  folder: vscode.WorkspaceFolder | undefined,
  config: vscode.DebugConfiguration,
): vscode.DebugConfiguration | undefined {
  const reason = problem(config as StarlingConfiguration, folder?.uri.fsPath);
  if (reason !== undefined) {
    void vscode.window.showErrorMessage(reason);
    return undefined;
  }
  return config;
}

function descriptor(session: vscode.DebugSession): vscode.DebugAdapterDescriptor {
  const config = session.configuration as StarlingConfiguration;
  const folder = session.workspaceFolder?.uri.fsPath;
  switch (sessionKind(config)) {
    case "debuggee": {
      const adapter = pending.take(config.__starlingConnection!);
      if (adapter === undefined) {
        throw new Error("The debuggee's connection is closed.");
      }
      return new vscode.DebugAdapterInlineImplementation(adapter);
    }
    case "native":
      return new vscode.DebugAdapterInlineImplementation(
        new ProcessAdapter(
          runtimePath(config, folder),
          [...(config.runtimeArgs ?? []), "--debug=stdio", config.program!],
          workingDirectory(config, folder),
          config.env ?? {},
        ),
      );
    case "connect":
      return new vscode.DebugAdapterServer(config.port!, config.address ?? "127.0.0.1");
    case "supervisor":
      return new vscode.DebugAdapterInlineImplementation(
        new Supervisor(
          supervisorOptions(config, folder, (adapter, index) => {
            const id = pending.add(adapter);
            const child = debuggeeConfiguration(config, folder, `${session.name} (debuggee ${index})`, id);
            vscode.debug
              .startDebugging(session.workspaceFolder, child as vscode.DebugConfiguration, {
                parentSession: session,
                lifecycleManagedByParent: true,
                compact: true,
              })
              .then(
                (started) => {
                  if (!started) {
                    pending.discard(id);
                  }
                },
                () => pending.discard(id),
              );
          }),
        ),
      );
  }
}

/** Logs the messages of `session` to `log`. */
function tracker(session: vscode.DebugSession, log: vscode.OutputChannel): vscode.DebugAdapterTracker {
  return {
    onWillReceiveMessage: (message) => log.appendLine(`${session.name} → ${JSON.stringify(message)}`),
    onDidSendMessage: (message) => log.appendLine(`${session.name} ← ${JSON.stringify(message)}`),
    onError: (error) => log.appendLine(`${session.name} error: ${error.message}`),
  };
}
