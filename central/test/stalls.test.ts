// Event-loop stalls: a window whose timers ran late is printed with the functions that held the thread, a quiet one
// prints nothing, and the summary names this package's own frames by path and a dependency's by name only.
import { expect, test } from "vitest";
import { stallSummary, watchStalls, type Profile } from "../src/onboarding/stalls.ts";

function holdTheLoopFor(ms: number): number {
  const end = Date.now() + ms;
  let x = 0;
  while (Date.now() < end) x += Math.sqrt(x + 1);
  return x;
}

test("a window that stalled is printed with the function that held the loop and its own caller", async () => {
  const lines: string[] = [];
  const watch = watchStalls({ tickMs: 20, windowMs: 200, minLagMs: 300, log: (l) => lines.push(l) });
  await new Promise((r) => setTimeout(r, 250));
  expect(lines).toEqual([]);
  holdTheLoopFor(600);
  await new Promise((r) => setTimeout(r, 300));
  await watch.stop();
  expect(lines).toHaveLength(1);
  const stall = JSON.parse(lines[0]!);
  expect(stall).toMatchObject({ event: "stall" });
  expect(stall.max_stall_s).toBeGreaterThanOrEqual(0);
  expect(stall.sampled_ms).toBeGreaterThan(300);
  const [first] = stall.own[0];
  expect(first).toBe("holdTheLoopFor test/stalls.test.ts");
  expect(watch.stats()).toMatchObject({ reports: 1 });
  expect(watch.stats().lag_s).toBeGreaterThanOrEqual(0);
});

test("a quiet watch prints nothing", async () => {
  const lines: string[] = [];
  const watch = watchStalls({ tickMs: 20, windowMs: 100, minLagMs: 300, log: (l) => lines.push(l) });
  await new Promise((r) => setTimeout(r, 350));
  await watch.stop();
  expect(lines).toEqual([]);
  expect(watch.stats()).toEqual({ max_stall_s: 0, lag_s: 0, reports: 0 });
});

test("the summary keeps locations to this package's paths and dependency names, and attributes native time to its caller", () => {
  const frame = (id: number, functionName: string, url: string, children: number[] = []) => ({ id, callFrame: { functionName, url, lineNumber: 9 }, children });
  const profile: Profile = {
    nodes: [
      frame(1, "(root)", "", [2, 6]),
      frame(2, "slice", "file:///repo/central/src/docs/pages.ts", [3]),
      frame(3, "parse", "file:///repo/central/node_modules/@scope/parser/dist/x.js", [4]),
      frame(4, "exec", "", []),
      frame(6, "(idle)", ""),
      frame(7, "elsewhere", "file:///home/someone/x.js"),
    ],
    samples: [4, 4, 3, 6, 6, 6, 7],
    timeDeltas: [10_000, 10_000, 10_000, 500_000, 500_000, 500_000, 10_000],
  };
  profile.nodes[0]!.children!.push(7);
  const s = stallSummary(profile, "/repo/central");
  expect(s.sampled_ms).toBe(40);
  expect(s.self).toEqual([["exec", 20], ["parse node_modules/@scope/parser:10", 10], ["elsewhere (other):10", 10]]);
  expect(s.own).toEqual([["slice src/docs/pages.ts", 30], ["(none)", 10]]);
});
