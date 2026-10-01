// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import { hook } from "./hooks";

export type StepKind = "next" | "stepIn" | "stepOut";

/**
 * Steps with `onStep`, `onPop` and `onEnterFrame` hooks.
 *
 * Lines are compared by the keys that `lineKey` returns, which name a line of a file or of an
 * original source. A step doesn't stop at a position without a key, and a pause does. A step stops
 * at the first breakpoint position on a line with a key other than the one of the frame's line
 * when the hook was set. When the frame returns, throws or yields, the step continues in its
 * caller. A frame that suspends at `await` keeps its hooks and continues the step when it resumes.
 * A step that leaves a frame without an older frame, such as a timer callback, stops in the next
 * frame that is entered.
 *
 * A step that reaches a position with a breakpoint leaves the stop to that breakpoint's handler,
 * which SpiderMonkey runs after the step's hook. The handler stops for the breakpoint, or calls
 * `stopIfPending` if the breakpoint doesn't stop, such as a logpoint, so that the step stops there.
 */
export class Stepper {
  private readonly hooked = new Set<Debugger.Frame>();
  /** The position at which a step ended on a breakpoint, until the breakpoint's handler runs. */
  private pending: { frame: Debugger.Frame; offset: number; reason: string } | undefined;

  constructor(
    private readonly dbg: Debugger,
    private readonly onStop: (frame: Debugger.Frame, reason: string) => void,
    private readonly lineKey: (frame: Debugger.Frame) => string | undefined,
    private readonly isEvaluating: () => boolean,
  ) {}

  start(kind: StepKind, frame: Debugger.Frame): void {
    this.clear();
    if (kind === "stepOut") {
      this.continueInCaller(frame, true);
      return;
    }
    this.stopAtPosition(frame, this.lineKey(frame));
    this.continueInCaller(frame, false);
    if (kind === "stepIn") {
      this.stopInNextFrame("step");
    }
  }

  /**
   * Stop at the first breakpoint position of the next frame that is entered. Frames of code
   * compiled by `Debugger.Frame.eval` and `executeInGlobal`, and frames entered while
   * `isEvaluating` returns `true`, are ignored.
   */
  stopInNextFrame(reason: string): void {
    this.dbg.onEnterFrame = hook((entered: Debugger.Frame) => {
      if (entered.script?.source.introductionType === "debugger eval" || this.isEvaluating()) {
        return undefined;
      }
      this.dbg.onEnterFrame = undefined;
      if (!this.stopIfAtPosition(entered, undefined, reason)) {
        this.stopAtPosition(entered, undefined, reason);
        this.continueInCaller(entered, true, reason);
      }
      return undefined;
    });
  }

  /**
   * Stop at the next breakpoint position of the newest debuggee frame on the stack, of its callers
   * once it returns, or of the next frame that is entered.
   */
  pause(): void {
    this.stopInNextFrame("pause");
    const newest = this.dbg.getNewestFrame();
    if (newest !== null) {
      this.stopAtPosition(newest, undefined, "pause");
      this.continueInCaller(newest, true, "pause");
    }
  }

  /**
   * Stop in `frame` if a step ended at its position on a breakpoint, for a breakpoint handler that
   * doesn't stop.
   */
  stopIfPending(frame: Debugger.Frame): void {
    const pending = this.pending;
    if (pending?.frame === frame && pending.offset === frame.offset) {
      this.stop(frame, pending.reason);
    }
  }

  /** Remove every hook a step set, and forget a step that ended on a breakpoint. */
  clear(): void {
    this.pending = undefined;
    for (const frame of this.hooked) {
      if (!frame.terminated) {
        frame.onStep = undefined;
        frame.onPop = undefined;
      }
    }
    this.hooked.clear();
    this.dbg.onEnterFrame = undefined;
  }

  /**
   * Stop at the next breakpoint position of `frame`, on a line with a key other than `startLine`
   * if given.
   */
  private stopAtPosition(
    frame: Debugger.Frame,
    startLine: string | undefined,
    reason = "step",
  ): void {
    this.hooked.add(frame);
    frame.onStep = hook(() => {
      this.stopIfAtPosition(frame, startLine, reason);
      return undefined;
    });
  }

  /**
   * Stop if `frame` is at a breakpoint position on a line with a key other than `startLine`, or at
   * any breakpoint position for a pause. Returns whether the step ended, either with this stop or
   * at a breakpoint whose handler stops.
   */
  private stopIfAtPosition(
    frame: Debugger.Frame,
    startLine: string | undefined,
    reason: string,
  ): boolean {
    const script = frame.script;
    if (script === null || !script.getOffsetMetadata(frame.offset).isBreakpoint) {
      return false;
    }
    const line = this.lineKey(frame);
    if (line === undefined ? reason !== "pause" : line === startLine) {
      return false;
    }
    if (script.getBreakpoints(frame.offset).length > 0) {
      this.clear();
      this.pending = { frame, offset: frame.offset, reason };
    } else {
      this.stop(frame, reason);
    }
    return true;
  }

  /**
   * When `frame` returns, throws or yields, continue the step in its caller. The caller stops at
   * its next breakpoint position if `anyLine` is set, and otherwise on a line other than the one
   * it is on.
   */
  private continueInCaller(frame: Debugger.Frame, anyLine: boolean, reason = "step"): void {
    this.hooked.add(frame);
    frame.onPop = hook((completion: CompletionValue) => {
      if (completion !== null && "return" in completion) {
        if (completion.await) {
          return undefined;
        }
        if (completion.yield) {
          frame.onStep = undefined;
          frame.onPop = undefined;
        }
      }
      const caller = frame.older;
      if (caller !== null) {
        this.stopAtPosition(caller, anyLine ? undefined : this.lineKey(caller), reason);
        this.continueInCaller(caller, anyLine, reason);
      } else {
        this.stopInNextFrame(reason);
      }
      return undefined;
    });
  }

  private stop(frame: Debugger.Frame, reason: string): void {
    this.clear();
    this.onStop(frame, reason);
  }
}
