// The extraction model switch (UNSTALE_EXTRACT_MODEL): provider:model parsing, and the chat-completions path's cache,
// truncation and usage logging.
import { mkdtempSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, beforeAll, describe, expect, test } from "vitest";
import { extractLlm, extractModel, extractTruncated, llmStats, providerRefused, refusal } from "../src/pipeline/llm.ts";

const prev = { ...process.env };
beforeAll(() => {
  process.env.UNSTALE_CENTRAL_DIR = mkdtempSync(join(tmpdir(), "unstale-llm-"));
  process.env.AI_GATEWAY_API_KEY = "test-key";
  process.env.UNSTALE_EXTRACT_MODEL = "vercel:openai/gpt-6-luna";
});
afterAll(() => {
  for (const k of ["UNSTALE_CENTRAL_DIR", "AI_GATEWAY_API_KEY", "UNSTALE_EXTRACT_MODEL"]) {
    if (prev[k] === undefined) delete process.env[k];
    else process.env[k] = prev[k];
  }
});

const answer = (content: string, finish = "stop") =>
  new Response(JSON.stringify({ choices: [{ message: { content }, finish_reason: finish }], usage: { prompt_tokens: 100, completion_tokens: 20, cost: 0.001 } }), { status: 200 });

describe("extractModel", () => {
  test("defaults to gpt-6-luna through the gateway at low effort, flex tier", () => {
    expect(extractModel({})).toEqual({ provider: "vercel", model: "openai/gpt-6-luna", effort: "low", tier: "flex" });
  });
  test("parses provider:model and keeps slashes in the model", () => {
    expect(extractModel({ UNSTALE_EXTRACT_MODEL: "vercel:openai/gpt-6-luna", UNSTALE_EXTRACT_EFFORT: "medium" })).toEqual({ provider: "vercel", model: "openai/gpt-6-luna", effort: "medium", tier: "flex" });
    expect(extractModel({ UNSTALE_EXTRACT_MODEL: "vercel:openai/gpt-6-luna", UNSTALE_EXTRACT_SERVICE_TIER: "default" }).tier).toBe("default");
  });
  test("rejects an unknown provider or a bare model", () => {
    expect(() => extractModel({ UNSTALE_EXTRACT_MODEL: "nope:x" })).toThrow(/unknown provider/);
    expect(() => extractModel({ UNSTALE_EXTRACT_MODEL: "gpt-6-luna" })).toThrow(/provider:model/);
  });
});

describe("extractLlm on chat completions", () => {
  test("sends model, effort and max_tokens; caches a parsed answer", async () => {
    const bodies: Record<string, unknown>[] = [];
    const f = (async (_url: string, init: RequestInit) => {
      bodies.push(JSON.parse(String(init.body)));
      return answer("[1,2]");
    }) as unknown as typeof fetch;
    const parse = (t: string) => JSON.parse(t) as number[];
    expect(await extractLlm("prompt one", parse, { fetch: f, backoffMs: 1 })).toEqual([1, 2]);
    expect(bodies[0]).toMatchObject({ model: "openai/gpt-6-luna", reasoning_effort: "low", max_tokens: 16000 });
    expect(await extractLlm("prompt one", parse, { fetch: f, backoffMs: 1 })).toEqual([1, 2]);
    expect(bodies).toHaveLength(1);
    expect(llmStats.cached).toBe(1);
    const log = readFileSync(join(process.env.UNSTALE_CENTRAL_DIR!, "usage.jsonl"), "utf8");
    expect(log).toContain("\"dollars\":0.001");
  });
  test("the gateway asks for flex, outside the cache key; a capacity refusal is retried once at the default tier", async () => {
    const tiers: unknown[] = [];
    const f = (async (_url: string, init: RequestInit) => {
      const b = JSON.parse(String(init.body)) as { providerOptions?: { gateway?: { serviceTier?: string } } };
      tiers.push(b.providerOptions?.gateway?.serviceTier);
      return b.providerOptions ? new Response("no flex capacity", { status: 429 }) : answer("[7]");
    }) as unknown as typeof fetch;
    expect(await extractLlm("prompt flex", (t) => JSON.parse(t) as number[], { fetch: f, backoffMs: 1 })).toEqual([7]);
    expect(tiers.at(0)).toBe("flex");
    expect(tiers.at(-1)).toBeUndefined();
    const before = tiers.length;
    expect(await extractLlm("prompt flex", (t) => JSON.parse(t) as number[], { fetch: f, backoffMs: 1 })).toEqual([7]);
    expect(tiers).toHaveLength(before); // cached under the tier-free key
  });
  test("a truncated answer is not retried or parsed; it is recorded, so the same request is never paid for again", async () => {
    let n = 0;
    const f = (async () => (++n === 1 ? answer("[1", "length") : answer("[3]"))) as unknown as typeof fetch;
    const seen: string[] = [];
    let lengths = 0;
    const o = { fetch: f, backoffMs: 1, onLength: () => lengths++ };
    const parse = (t: string) => {
      seen.push(t);
      return JSON.parse(t) as number[];
    };
    expect(await extractLlm("prompt two", parse, o)).toBeUndefined();
    expect(n).toBe(1);
    expect(lengths).toBe(1);
    expect(extractTruncated("prompt two")).toBe(true);
    expect(await extractLlm("prompt two", parse, o)).toBeUndefined();
    expect(n).toBe(1);
    expect(lengths).toBe(2);
    expect(seen).toEqual([]);
    expect(extractTruncated("prompt other")).toBe(false);
  });
  test("attribution goes to the usage line, never to the request or the cache key", async () => {
    const bodies: string[] = [];
    const f = (async (_url: string, init: RequestInit) => {
      bodies.push(String(init.body));
      return answer("[5]");
    }) as unknown as typeof fetch;
    const parse = (t: string) => JSON.parse(t) as number[];
    const attribution = { stage: "extraction", source: "upgrade guide", technology: "Next.js" };
    expect(await extractLlm("prompt attributed", parse, { fetch: f, backoffMs: 1, attribution })).toEqual([5]);
    expect(bodies[0]).not.toContain("upgrade guide");
    const log = readFileSync(join(process.env.UNSTALE_CENTRAL_DIR!, "usage.jsonl"), "utf8").trim().split("\n").map((l) => JSON.parse(l) as Record<string, unknown>);
    expect(log.at(-1)).toMatchObject({ api: "vercel", ...attribution, input_tokens: 100 });
    expect(await extractLlm("prompt attributed", parse, { fetch: f, backoffMs: 1, attribution: { stage: "terms" } })).toEqual([5]);
    expect(bodies).toHaveLength(1);
  });
  test("undefined after three unparseable answers", async () => {
    const f = (async () => answer("not json")) as unknown as typeof fetch;
    const before = llmStats.failed;
    expect(await extractLlm("prompt three", () => undefined, { fetch: f, backoffMs: 1 })).toBeUndefined();
    expect(llmStats.failed).toBe(before + 1);
  });
});

describe("account refusals", () => {
  const parse = (t: string) => JSON.parse(t) as number[];
  test("three 402s in a row stop calls for a while; a probe after the pause that succeeds clears it", async () => {
    let n = 0;
    let credit = false;
    const f = (async () => (n++, credit ? answer("[9]") : new Response('{"error":"insufficient_funds"}', { status: 402 }))) as unknown as typeof fetch;
    const failed = llmStats.failed;
    for (let i = 0; i < 3; i++) expect(await extractLlm(`refused ${i}`, parse, { fetch: f, backoffMs: 1 })).toBeUndefined();
    expect(n).toBe(3);
    expect(providerRefused()).toBe(true);
    const log = readFileSync(join(process.env.UNSTALE_CENTRAL_DIR!, "usage.jsonl"), "utf8");
    expect(log).toContain("\"event\":\"vercel-refused\"");
    // Skipped without a request, counted as failed and refused (the caller retries the note on a later run).
    const refused = llmStats.refused;
    for (let i = 3; i < 10; i++) expect(await extractLlm(`refused ${i}`, parse, { fetch: f, backoffMs: 1 })).toBeUndefined();
    expect(n).toBe(3);
    expect(llmStats.refused).toBe(refused + 7);
    expect(llmStats.failed).toBe(failed + 10);
    // After the pause one call probes: still refused, so the pause starts again after that one request.
    refusal.until = Date.now() - 1;
    expect(await extractLlm("refused 10", parse, { fetch: f, backoffMs: 1 })).toBeUndefined();
    expect(n).toBe(4);
    expect(providerRefused()).toBe(true);
    // Credit is back: the next probe answers and calls flow again.
    credit = true;
    refusal.until = Date.now() - 1;
    expect(await extractLlm("refused 11", parse, { fetch: f, backoffMs: 1 })).toEqual([9]);
    expect(await extractLlm("refused 12", parse, { fetch: f, backoffMs: 1 })).toEqual([9]);
    expect(n).toBe(6);
    expect(providerRefused()).toBe(false);
    expect(refusal.consecutive).toBe(0);
  });
  test("a 403 or a 400 is one request's answer: never counted as an account refusal", async () => {
    let n = 0;
    const f = (async () => (n++, new Response("no", { status: n % 2 ? 403 : 400 }))) as unknown as typeof fetch;
    for (let i = 0; i < 6; i++) expect(await extractLlm(`forbidden ${i}`, parse, { fetch: f, backoffMs: 1 })).toBeUndefined();
    expect(n).toBe(6);
    expect(providerRefused()).toBe(false);
  });
  test("a success between refusals resets the count", async () => {
    let n = 0;
    const f = (async () => (++n % 3 === 0 ? answer("[1]") : new Response("", { status: 401 }))) as unknown as typeof fetch;
    for (let i = 0; i < 9; i++) await extractLlm(`mixed ${i}`, parse, { fetch: f, backoffMs: 1 });
    expect(n).toBe(9);
    expect(providerRefused()).toBe(false);
  });
});
