// The coverage service publishes a new package's change events before any extraction: when a new package's first run
// reaches its first note's extraction, the release notes' events are already in the catalog and no model has been
// called. Every request is stubbed, so nothing can reach a model.
import { mkdtempSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { gunzipSync } from "node:zlib";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { CoverageService } from "../src/onboarding/service.ts";
import { catalogDir } from "../src/pipeline/paths.ts";
import { EventLine, TechIndex } from "../src/schema/catalog.ts";

let dir: string;
const previous = process.env.UNSTALE_STORE;
beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), "unstale-onboarding-events-"));
  process.env.UNSTALE_STORE = dir;
  vi.stubEnv("UNSTALE_NOTICE", join(dir, "no-notice.json"));
});
afterEach(() => {
  if (previous === undefined) delete process.env.UNSTALE_STORE;
  else process.env.UNSTALE_STORE = previous;
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.unstubAllEnvs();
});

test("a new package's run publishes its change events and makes no model call", async () => {
  const discovery = await import("../src/onboarding/discovery.ts");
  const fetching = await import("../src/pipeline/fetch.ts");
  const docs = await import("../src/docs/extract.ts");
  const t = {
    discovery_version: 1,
    purl: "pkg:npm/example",
    id: "example",
    name: "Example",
    latest: "1.2.0",
    repo: "example/example",
    tag: "^v(\\d+\\.\\d+\\.\\d+)$",
    components: ["pkg:npm/example"],
  };
  vi.spyOn(discovery, "discoverTechnology").mockResolvedValue(t);
  const body = (v: string) => `## Features\n- Adds \`example.option${v.replaceAll(".", "")}\`\n\n**Full Changelog**: https://github.com/example/example/compare/v1.0.0...v${v}`;
  vi.spyOn(fetching, "fetchReleases").mockResolvedValue({
    checked: "2026-11-10T00:00:00Z",
    stats: { requests: 1, newReleases: 2 },
    notes: ["1.1.0", "1.2.0"].map((version) => ({
      technology: t.id,
      tag: `v${version}`,
      version,
      date: "2026-11-01",
      url: `https://github.com/example/example/releases/tag/v${version}`,
      snapshot: `sha256:${version.replaceAll(".", "").repeat(22).slice(0, 64)}`,
      notes: body(version),
    })),
  });
  vi.spyOn(fetching, "fetchGuides").mockResolvedValue([]);
  vi.spyOn(docs, "dailyPass").mockResolvedValue(undefined);
  // Any request leaving the process, answered here (the advisories database with none).
  const asked: string[] = [];
  vi.stubGlobal("fetch", async (url: string | URL) => {
    asked.push(String(url));
    return new Response(JSON.stringify({ vulns: [] }));
  });
  const service = new CoverageService(1, {
    admission: async () => ({ admit: true, why: "test" }),
  });
  try {
    service.submit(t.purl);
    await vi.waitFor(() => expect(service.status(t.purl)?.state).toBe("monitoring"), { timeout: 3000 });
    const index = TechIndex.parse(JSON.parse(readFileSync(join(catalogDir(), "v1", "tech", "example.json"), "utf8")));
    expect(index.shards).toEqual([]);
    expect(index.events?.map((e) => [e.line, e.records])).toEqual([["1", 2]]);
    const events = gunzipSync(readFileSync(join(catalogDir(), index.events![0]!.path))).toString().trim().split("\n").map((l) => EventLine.parse(JSON.parse(l)));
    expect(events.map((e) => [e.id, e.name, e.kind, e.chunks.map((c) => c.id)])).toEqual([
      ["example@1.1.0", "Example", "release_notes", ["example@1.1.0#0"]],
      ["example@1.2.0", "Example", "release_notes", ["example@1.2.0#0"]],
    ]);
    expect(events[1]!.chunks[0]!.text).toBe(body("1.2.0"));
    expect(events.every((e) => e.freshness.first_seen && e.freshness.first_published && e.freshness.backfilled)).toBe(true);
    // Not one request to a model provider over the whole run.
    expect(asked.filter((u) => /typesafe|openai|vercel\.sh|anthropic|completions/i.test(u))).toEqual([]);
  } finally {
    service.stop();
  }
});
