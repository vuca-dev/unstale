// OpenAI-compatible chat-completions calls, and the extraction model switch (steps A+B). UNSTALE_EXTRACT_MODEL is
// `provider:model`, default `vercel:openai/gpt-6-luna` through the AI gateway (slice 3b's pick, reasoning `low`);
// `openai:<model>` calls the OpenAI API directly. The same model answers the classifier's fallback
// (classify/adapter.ts, ChatClassifier). No step calls the Codex CLI. UNSTALE_EXTRACT_EFFORT sets reasoning_effort
// (default low). UNSTALE_EXTRACT_SERVICE_TIER (default flex on the gateway) asks for the provider's flex tier: the same
// model at 50% of list price, slower (verified 16 October 2026 on openai/gpt-6-luna: billed at 0.50×); a flex call the
// provider refuses for capacity is retried once at the default tier, and the tier is not part of the cache key (same
// model, same answer distribution). Answers are cached by sha256(provider + request body), only when they parse, so a
// failed or unparseable call is retried on the next run. A truncated answer (finish_reason `length`) is not retried:
// the same request would run out of room again. It is recorded beside the answers (`<key>.length`), so a later run
// does not pay for it again, and the caller is told (`onLength`): extraction splits the chunk (extract.ts).
import { homedir } from "node:os";
import { join } from "node:path";
import { keyFromEnvFile } from "./classify/adapter.ts";
import { hashedPacks } from "./packs.ts";
import { centralDir } from "./paths.ts";
import { canonical, logUsage, sha256, sleep } from "./util.ts";

const keyDir = join(homedir(), ".config", "ati");

/** The first JSON value of the expected kind in a model answer (fenced or not); undefined when none parses. */
export function parseJson(text: string, kind: "array" | "object"): unknown {
  const re = kind === "array" ? /\[[\s\S]*\]/ : /\{[\s\S]*\}/;
  const m = re.exec(text.replace(/^```(?:json)?\s*|\s*```$/g, ""));
  if (!m) return undefined;
  try {
    return JSON.parse(m[0]);
  } catch {
    return undefined;
  }
}

export interface Provider {
  name: string;
  /** `{VAR}` is filled from the key file (Cloudflare's account id). */
  baseUrl: string;
  keyFile: string;
  keyVar: string;
}

export const PROVIDERS: Record<string, Provider> = {
  openai: { name: "openai", baseUrl: "https://api.openai.com/v1", keyFile: join(keyDir, "openai.env"), keyVar: "OPENAI_API_KEY" },
  vercel: { name: "vercel", baseUrl: "https://ai-gateway.vercel.sh/v1", keyFile: join(keyDir, "vercel.env"), keyVar: "AI_GATEWAY_API_KEY" },
  cloudflare: {
    name: "cloudflare",
    baseUrl: "https://api.cloudflare.com/client/v4/accounts/{CLOUDFLARE_ACCOUNT_ID}/ai/v1",
    keyFile: join(keyDir, "cloudflare.env"),
    keyVar: "CLOUDFLARE_API_TOKEN",
  },
};

export function baseUrlOf(p: Provider): string {
  return p.baseUrl.replace(/\{([A-Z_]+)\}/g, (_, v: string) => keyFromEnvFile(p.keyFile, v)());
}

export interface Usage {
  input_tokens: number;
  cached_input_tokens: number;
  output_tokens: number;
  /** Included in output_tokens (completion_tokens counts them); null when the API does not report them. */
  reasoning_tokens: number | null;
}

/** Usage from a chat-completions response (`prompt_tokens_details.cached_tokens`, `completion_tokens_details.reasoning_tokens`). */
export function parseUsage(u: unknown): Usage | undefined {
  const x = u as {
    prompt_tokens?: number;
    completion_tokens?: number;
    prompt_tokens_details?: { cached_tokens?: number } | null;
    completion_tokens_details?: { reasoning_tokens?: number } | null;
  } | null | undefined;
  if (!x || typeof x.prompt_tokens !== "number") return undefined;
  const reasoning = x.completion_tokens_details?.reasoning_tokens;
  return {
    input_tokens: x.prompt_tokens,
    cached_input_tokens: x.prompt_tokens_details?.cached_tokens ?? 0,
    output_tokens: x.completion_tokens ?? 0,
    reasoning_tokens: typeof reasoning === "number" ? reasoning : null,
  };
}

/** The provider's own charge for a call, when the response reports one (gateway `usage.cost` or provider metadata). */
export function reportedCost(j: unknown): number | undefined {
  const x = j as { usage?: { cost?: unknown }; providerMetadata?: { gateway?: { cost?: unknown } }; provider_metadata?: { gateway?: { cost?: unknown } } } | undefined;
  for (const v of [x?.usage?.cost, x?.providerMetadata?.gateway?.cost, x?.provider_metadata?.gateway?.cost]) {
    const n = typeof v === "string" ? Number(v) : v;
    if (typeof n === "number" && Number.isFinite(n)) return n;
  }
  return undefined;
}

export class HttpError extends Error {
  readonly status: number;
  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

export class Limiter {
  private active = 0;
  private readonly waiting: Array<() => void> = [];
  private readonly n: number;
  constructor(n: number) {
    this.n = n;
  }
  async run<T>(fn: () => Promise<T>): Promise<T> {
    if (this.active >= this.n) await new Promise<void>((r) => this.waiting.push(r));
    this.active++;
    try {
      return await fn();
    } finally {
      this.active--;
      this.waiting.shift()?.();
    }
  }
}

export type ChatBody = { model: string; messages: Array<{ role: string; content: string }> } & Record<string, unknown>;

export interface Answer {
  text: string;
  usage?: Usage;
  cost?: number;
  finish?: string;
}

export interface PostOptions {
  fetch?: typeof fetch;
  apiKey: () => string;
  backoffMs: number;
  timeoutMs: number;
  /** Retries on 429, 5xx and network errors. */
  retries: number;
}

/** One chat-completions round trip with timeout and retries on 429/5xx/network; another 4xx fails at once. */
export async function postChat(p: Provider, body: ChatBody, o: PostOptions): Promise<Answer> {
  const key = o.apiKey();
  const base = baseUrlOf(p);
  const f = o.fetch ?? fetch;
  for (let attempt = 0; ; attempt++) {
    const ctrl = new AbortController();
    const timer = setTimeout(() => ctrl.abort(), o.timeoutMs);
    let res: Response;
    try {
      res = await f(`${base}/chat/completions`, {
        method: "POST",
        headers: { Authorization: `Bearer ${key}`, "Content-Type": "application/json" },
        body: JSON.stringify(body),
        signal: ctrl.signal,
      });
    } catch (e) {
      clearTimeout(timer);
      if (attempt < o.retries) {
        await sleep(o.backoffMs * 2 ** attempt);
        continue;
      }
      throw new HttpError(0, ctrl.signal.aborted ? `no answer within ${o.timeoutMs} ms` : String(e));
    }
    clearTimeout(timer);
    if (res.status === 429 || res.status >= 500) {
      if (attempt < o.retries) {
        const after = Number(res.headers.get("retry-after"));
        await sleep(Number.isFinite(after) && after > 0 ? after * 1000 : o.backoffMs * 2 ** attempt);
        continue;
      }
      throw new HttpError(res.status, `HTTP ${res.status} after ${o.retries} retries`);
    }
    if (!res.ok) throw new HttpError(res.status, `HTTP ${res.status}: ${(await res.text()).slice(0, 300)}`);
    const j = (await res.json()) as { choices?: Array<{ message?: { content?: string | null }; finish_reason?: string }>; usage?: unknown };
    const usage = parseUsage(j.usage);
    const cost = reportedCost(j);
    const finish = j.choices?.[0]?.finish_reason;
    return {
      text: j.choices?.[0]?.message?.content ?? "",
      ...(usage ? { usage } : {}),
      ...(cost !== undefined ? { cost } : {}),
      ...(finish ? { finish } : {}),
    };
  }
}

export interface ExtractModel {
  provider: string;
  model: string;
  effort: string;
  /** Gateway service tier (`flex`, `default`); applies to chat-completions providers that support it. */
  tier: string;
}

export function extractModel(env: NodeJS.ProcessEnv = process.env): ExtractModel {
  const spec = env.UNSTALE_EXTRACT_MODEL ?? "vercel:openai/gpt-6-luna";
  const i = spec.indexOf(":");
  if (i <= 0) throw new Error(`UNSTALE_EXTRACT_MODEL must be provider:model, got ${spec}`);
  const provider = spec.slice(0, i);
  if (!PROVIDERS[provider]) throw new Error(`UNSTALE_EXTRACT_MODEL: unknown provider ${provider}`);
  return { provider, model: spec.slice(i + 1), effort: env.UNSTALE_EXTRACT_EFFORT ?? "low", tier: env.UNSTALE_EXTRACT_SERVICE_TIER ?? (provider === "vercel" ? "flex" : "default") };
}

/** `refused`: calls not made because the provider is refusing the account (`refusal`); each is also `failed`. */
export const llmStats = { calls: 0, cached: 0, failed: 0, truncated: 0, refused: 0, input_tokens: 0, cached_input_tokens: 0, output_tokens: 0, reasoning_tokens: 0, dollars: 0 };

const MAX_TOKENS = 16_000;
const chatLimit = new Limiter(5);

// An account refusal (401: the key; 402: the account's credit) answers every request alike, so after REFUSALS in a
// row the provider is not called for REFUSAL_PAUSE_MS: those calls fail at once, as the refused ones would have. Then
// one call probes it; a success clears the count, another refusal pauses again. A 403 can be one request's (a policy
// refusal), so it is not counted. The gateway answered 402 to every call from 2026-11-19 (1,284 in one 1.5 h ingest
// run on 2026-12-13); none of them is billed, so this saves requests and log lines, not dollars.
const REFUSALS = 3;
const REFUSAL_PAUSE_MS = 10 * 60 * 1000;
export const refusal = { consecutive: 0, until: 0, last: "" };

/** Whether the provider is being skipped for account refusals now. */
export const providerRefused = (now = Date.now()): boolean => refusal.until > now;

function noteRefusal(e: unknown, provider: string): void {
  if (!(e instanceof HttpError) || (e.status !== 401 && e.status !== 402)) return;
  refusal.last = e.message.slice(0, 120);
  if (++refusal.consecutive < REFUSALS) return;
  const first = refusal.until === 0;
  refusal.until = Date.now() + REFUSAL_PAUSE_MS;
  if (first) {
    console.error(`\n*** ${provider} refused ${refusal.consecutive} calls in a row (${refusal.last}); not called for ${REFUSAL_PAUSE_MS / 60000} min at a time until it answers ***\n`);
    logUsage({ event: `${provider}-refused`, reason: refusal.last });
  }
}

/** Runs an extraction or label prompt on the configured model; the parsed answer, or undefined after three failed attempts. */
/** `responseFormat` is a chat-completions `response_format`. */
export interface CallOptions {
  responseFormat?: unknown;
  maxTokens?: number;
  /** What the call is spent on (stage, source, technology), written to its usage line only: never part of the request
   * or the cache key, so `provider-usage` ranks extraction's spend by step as `jev-usage` does Jev's. */
  attribution?: Record<string, unknown>;
}

/** The model cache: an answer under its request's key, a truncated answer's usage under `<key>.length` (packs.ts). */
const llmCache = () => hashedPacks(join(centralDir(), "cache", "llm"), 3);

function chatRequest(m: ExtractModel, prompt: string, o: CallOptions): { body: ChatBody; key: string } {
  const p = PROVIDERS[m.provider]!;
  const body: ChatBody = { model: m.model, messages: [{ role: "user", content: prompt }], max_tokens: o.maxTokens ?? MAX_TOKENS, reasoning_effort: m.effort };
  if (o.responseFormat) body.response_format = o.responseFormat;
  const key = sha256(`${p.name}\n${canonical(body)}`);
  return { body, key };
}

/** The key the configured model's answer to this prompt is cached under. */
export function extractCacheKey(prompt: string, o: CallOptions = {}): string {
  return chatRequest(extractModel(), prompt, o).key;
}

/** Caches an answer for the configured model (tests). */
export function putExtractCache(prompt: string, text: string, o: CallOptions = {}): void {
  llmCache().put(extractCacheKey(prompt, o), JSON.stringify({ text }));
}

/** Whether the configured model already has a parsed answer to this prompt cached (a call would be free). */
export function extractCached(prompt: string, o: CallOptions = {}): boolean {
  return llmCache().has(extractCacheKey(prompt, o));
}

/** Whether the configured model's answer to this prompt was truncated (finish_reason `length`): extractLlm will not ask again. */
export function extractTruncated(prompt: string, o: CallOptions = {}): boolean {
  return llmCache().has(`${extractCacheKey(prompt, o)}.length`);
}

export async function extractLlm<T>(
  prompt: string,
  parse: (text: string) => T | undefined,
  o: { fetch?: typeof fetch; backoffMs?: number; onLength?: () => void } & CallOptions = {},
): Promise<T | undefined> {
  const m = extractModel();
  const p = PROVIDERS[m.provider]!;
  const { body, key } = chatRequest(m, prompt, o);
  const cache = llmCache();
  const cached = cache.get(key);
  const hit = cached && (JSON.parse(cached.toString("utf8")) as { text: string });
  if (hit) {
    const v = parse(hit.text);
    if (v !== undefined) {
      llmStats.cached++;
      return v;
    }
  }
  if (cache.has(`${key}.length`)) {
    llmStats.truncated++;
    o.onLength?.();
    return undefined;
  }
  const backoffMs = o.backoffMs ?? 2000;
  return chatLimit.run(async () => {
    for (let attempt = 0; attempt < 3; attempt++) {
      // Checked inside the limiter, so calls queued behind the ones that tripped it are skipped too.
      if (providerRefused()) {
        llmStats.refused++;
        break;
      }
      let r: Answer;
      try {
        const post = (b: ChatBody) => postChat(p, b, { apiKey: keyFromEnvFile(p.keyFile, p.keyVar), backoffMs, timeoutMs: 10 * 60 * 1000, retries: 4, ...(o.fetch ? { fetch: o.fetch } : {}) });
        if (m.tier === "default") r = await post(body);
        else {
          try {
            r = await post({ ...body, providerOptions: { gateway: { serviceTier: m.tier } } });
          } catch (e) {
            if (!(e instanceof HttpError) || (e.status !== 429 && e.status < 500)) throw e;
            console.error(`${p.name}/${m.model}: ${m.tier} tier unavailable (${e.message}); retrying at the default tier`);
            r = await post(body);
          }
        }
      } catch (e) {
        console.error(`${p.name}/${m.model}: ${e instanceof Error ? e.message : String(e)}`);
        noteRefusal(e, p.name);
        break;
      }
      refusal.consecutive = 0;
      refusal.until = 0;
      if (r.usage) {
        llmStats.calls++;
        llmStats.input_tokens += r.usage.input_tokens;
        llmStats.cached_input_tokens += r.usage.cached_input_tokens;
        llmStats.output_tokens += r.usage.output_tokens;
        llmStats.reasoning_tokens += r.usage.reasoning_tokens ?? 0;
        llmStats.dollars += r.cost ?? 0;
        logUsage({ api: p.name, model: m.model, effort: m.effort, tier: m.tier, ...o.attribution, ...r.usage, ...(r.cost !== undefined ? { dollars: r.cost } : {}), finish: r.finish });
      }
      if (r.finish === "length") {
        console.error(`${p.name}/${m.model}: attempt ${attempt + 1} truncated; not retried`);
        cache.put(`${key}.length`, JSON.stringify({ provider: p.name, model: m.model, finish: r.finish, usage: r.usage }) + "\n");
        llmStats.truncated++;
        llmStats.failed++;
        o.onLength?.();
        return undefined;
      }
      const v = parse(r.text);
      if (v !== undefined) {
        cache.put(key, JSON.stringify({ provider: p.name, model: m.model, text: r.text, usage: r.usage }) + "\n");
        return v;
      }
      console.error(`${p.name}/${m.model}: attempt ${attempt + 1} unparseable`);
      await sleep(backoffMs * (attempt + 1));
    }
    llmStats.failed++;
    return undefined;
  });
}
