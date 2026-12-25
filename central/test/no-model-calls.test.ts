// Central makes no model calls: inference runs on the client. No entry point that ingest, the drain or an operator runs
// may load a module that can call a model, whether by a static import or a dynamic one. Type-only imports are erased
// and do not count. The model modules stay in the tree for the evals and the client port's fixtures.
import { existsSync, readFileSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

const SRC = resolve(dirname(fileURLToPath(import.meta.url)), "../src");
const ENTRY_POINTS = ["onboarding/drain.ts", "onboarding/cli.ts", "pipeline/cli.ts", "docs/cli.ts", "state/cli.ts", "collector/cli.ts"];
const MODEL_MODULES = ["pipeline/llm.ts", "pipeline/classify/adapter.ts", "pipeline/advisory-apis.ts", "pipeline/extract.ts"];

/** The relative modules a file loads at run time: static imports and re-exports that are not type-only, and dynamic
 * `import("…")` with a literal path. */
export function runtimeImports(source: string): string[] {
  const out: string[] = [];
  const text = source.replace(/\/\*[\s\S]*?\*\//g, "").replace(/^\s*\/\/.*$/gm, "");
  for (const m of text.matchAll(/^\s*(import|export)\s+([\s\S]*?)\s+from\s+["']([^"']+)["']/gm)) {
    const clause = m[2]!.trim();
    if (/^type\b/.test(clause)) continue;
    const braces = /^\{([\s\S]*)\}$/.exec(clause);
    if (braces && braces[1]!.split(",").map((x) => x.trim()).filter(Boolean).every((x) => x.startsWith("type "))) continue;
    out.push(m[3]!);
  }
  for (const m of text.matchAll(/^\s*import\s+["']([^"']+)["']/gm)) out.push(m[1]!);
  for (const m of text.matchAll(/\bimport\(\s*["']([^"']+)["']\s*\)/g)) out.push(m[1]!);
  return out.filter((p) => p.startsWith("."));
}

/** Every module reachable from `entry`, with the chain that reaches it. */
function reachable(entry: string): Map<string, string[]> {
  const seen = new Map<string, string[]>([[entry, [entry]]]);
  const queue = [entry];
  while (queue.length) {
    const file = queue.shift()!;
    for (const spec of runtimeImports(readFileSync(join(SRC, file), "utf8"))) {
      const target = relative(SRC, resolve(dirname(join(SRC, file)), spec));
      if (seen.has(target) || !existsSync(join(SRC, target))) continue;
      seen.set(target, [...seen.get(file)!, target]);
      queue.push(target);
    }
  }
  return seen;
}

describe("central makes no model calls", () => {
  it("reads runtime imports and skips type-only ones", () => {
    const src = [
      'import type { A } from "./a.ts";',
      'import { type B, type C } from "./b.ts";',
      'import { type D, e } from "./c.ts";',
      'export { f } from "./d.ts";',
      'export type { G } from "./e.ts";',
      'const x = await import("./f.ts");',
      '// import { h } from "./g.ts";',
    ].join("\n");
    expect(runtimeImports(src)).toEqual(["./c.ts", "./d.ts", "./f.ts"]);
  });

  for (const entry of ENTRY_POINTS) {
    it(`${entry} loads no module that calls a model`, () => {
      expect(existsSync(join(SRC, entry))).toBe(true);
      const graph = reachable(entry);
      const hits = MODEL_MODULES.filter((m) => graph.has(m)).map((m) => graph.get(m)!.join(" → "));
      expect(hits).toEqual([]);
    });
  }
});
