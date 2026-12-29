import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { Glob } from "bun";
import ts from "typescript";
import { resolveMessages } from "./messages";

const SRC = join(import.meta.dir, "../..");

/** The literal keys an argument can evaluate to; dynamic ones are skipped. */
function literalKeys(node: ts.Expression): string[] {
  if (ts.isStringLiteralLike(node)) return [node.text];
  if (ts.isParenthesizedExpression(node)) return literalKeys(node.expression);
  if (ts.isConditionalExpression(node)) {
    return [...literalKeys(node.whenTrue), ...literalKeys(node.whenFalse)];
  }
  return [];
}

// `TranslationKey` is a plain string, so the compiler accepts a key with its
// namespace missing and production renders the key itself.
test("every literal t() key exists in the English catalogue", () => {
  const messages = resolveMessages("en");
  const missing: string[] = [];
  let checked = 0;

  for (const file of new Glob("**/*.{ts,tsx}").scanSync(SRC)) {
    if (/\.test\.tsx?$/.test(file)) continue;
    const source = ts.createSourceFile(
      file,
      readFileSync(join(SRC, file), "utf8"),
      ts.ScriptTarget.Latest,
      true,
      file.endsWith("x") ? ts.ScriptKind.TSX : ts.ScriptKind.TS,
    );
    const visit = (node: ts.Node): void => {
      if (
        ts.isCallExpression(node) &&
        ts.isIdentifier(node.expression) &&
        node.expression.text === "t" &&
        node.arguments[0]
      ) {
        for (const key of literalKeys(node.arguments[0])) {
          checked++;
          const value = key
            .split(".")
            .reduce<unknown>(
              (level, segment) =>
                (level as Record<string, unknown> | undefined)?.[segment],
              messages,
            );
          if (typeof value !== "string") {
            const { line } = source.getLineAndCharacterOfPosition(node.getStart());
            missing.push(`${file}:${line + 1} ${key}`);
          }
        }
      }
      ts.forEachChild(node, visit);
    };
    visit(source);
  }

  expect(checked).toBeGreaterThan(0);
  expect(missing).toEqual([]);
});
