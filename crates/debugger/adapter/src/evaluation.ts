// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

// These functions handle the completions of evaluations that run debuggee code. A `null`
// completion means the evaluation was interrupted: a `pause`, `terminate` or `disconnect` request,
// or the closed connection, ended it uncatchably.

/** The message of a request that fails because its evaluation was interrupted. */
export const INTERRUPTED = "Evaluation interrupted";

/**
 * Returns the value of `completion`. Throws an `Error` with the message `INTERRUPTED` if the
 * evaluation was interrupted, and an `Error` with the message `Uncaught` and the text that
 * `describe` returns for the thrown value if it threw.
 */
export function completionValue(
  completion: CompletionValue,
  describe: (thrown: unknown) => string,
): unknown {
  if (completion === null) {
    throw new Error(INTERRUPTED);
  }
  if ("throw" in completion) {
    throw new Error(`Uncaught ${describe(completion.throw)}`);
  }
  return completion.return;
}

/**
 * Whether a breakpoint condition with `completion` counts a hit, which it does if its value is
 * truthy. An object value is truthy. `failure` explains why a condition that threw or was
 * interrupted doesn't count a hit, with `format` returning the text of a thrown value.
 */
export function conditionHit(
  completion: CompletionValue,
  format: (value: unknown) => string,
): { hit: boolean; failure: string | undefined } {
  if (completion === null) {
    return { hit: false, failure: "was interrupted" };
  }
  if ("throw" in completion) {
    return { hit: false, failure: `threw ${format(completion.throw)}` };
  }
  const value = completion.return;
  return { hit: value instanceof Debugger.Object || Boolean(value), failure: undefined };
}

/**
 * Returns the logpoint `message` with each `{expression}` replaced by the text `format` returns
 * for its value, `<` and `>` around the text of a thrown value, or `<interrupted>`. An expression
 * ends at the `}` that balances its `{`, and braces in string and template literals don't count.
 * `{{` and `}}` outside expressions are replaced by single braces. An empty expression and a `{`
 * without a balancing `}` are kept as they are.
 */
export function interpolate(
  message: string,
  evaluate: (expression: string) => CompletionValue,
  format: (value: unknown) => string,
): string {
  let text = "";
  let index = 0;
  while (index < message.length) {
    const char = message[index];
    if ((char === "{" || char === "}") && message[index + 1] === char) {
      text += char;
      index += 2;
      continue;
    }
    if (char !== "{") {
      text += char;
      index++;
      continue;
    }
    const end = expressionEnd(message, index + 1);
    if (end === -1) {
      return text + message.slice(index);
    }
    const expression = message.slice(index + 1, end);
    text +=
      expression.trim() === ""
        ? message.slice(index, end + 1)
        : valueText(evaluate(expression), format);
    index = end + 1;
  }
  return text;
}

function valueText(completion: CompletionValue, format: (value: unknown) => string): string {
  if (completion === null) {
    return "<interrupted>";
  }
  if ("throw" in completion) {
    return `<${format(completion.throw)}>`;
  }
  return format(completion.return);
}

/**
 * Returns the index of the `}` that ends the expression starting at `start`, or -1 if there is
 * none. Braces in string literals and in the text of template literals are skipped.
 */
function expressionEnd(text: string, start: number): number {
  // The characters that close the open braces, template literals and substitutions, innermost
  // last.
  const closers: string[] = [];
  let index = start;
  while (index < text.length) {
    const char = text[index];
    if (closers[closers.length - 1] === "`") {
      if (char === "\\") {
        index += 2;
      } else if (char === "`") {
        closers.pop();
        index++;
      } else if (char === "$" && text[index + 1] === "{") {
        closers.push("}");
        index += 2;
      } else {
        index++;
      }
      continue;
    }
    if (char === "'" || char === '"') {
      index = stringEnd(text, index);
      continue;
    }
    if (char === "`" || char === "{") {
      closers.push(char === "`" ? "`" : "}");
    } else if (char === "}") {
      if (closers.length === 0) {
        return index;
      }
      closers.pop();
    }
    index++;
  }
  return -1;
}

/** Returns the index after the string literal that starts at `start`, or the length of `text`. */
function stringEnd(text: string, start: number): number {
  const quote = text[start];
  let index = start + 1;
  while (index < text.length && text[index] !== quote) {
    index += text[index] === "\\" ? 2 : 1;
  }
  return Math.min(index + 1, text.length);
}
