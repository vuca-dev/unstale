// Polite HTTP: global and per-host concurrency, pinned headers, conditional requests,
// manual redirects re-validated at every hop, timeouts, size cap, and retries on
// network errors and timeouts only (never on HTTP statuses).
//
// Requests use node:http(s) rather than fetch so the address checked is the address connected to: the socket's own
// DNS lookup refuses a private, loopback or link-local answer, so a name cannot pass the check and then rebind.
import { lookup as dnsLookup, type LookupAddress } from "node:dns";
import { request as httpRequest, type IncomingMessage } from "node:http";
import { request as httpsRequest } from "node:https";
import type { LookupFunction } from "node:net";
import { pipeline } from "node:stream";
import { setTimeout as sleep } from "node:timers/promises";
import { createBrotliDecompress, createGunzip, createInflate } from "node:zlib";
import { assertFetchable, BlockedUrlError, isBlockedAddress } from "./url-safety.ts";
import type { FailureKind } from "./schema.ts";

export const DEFAULT_HEADERS: Readonly<Record<string, string>> = {
  "user-agent": "unstale-collector/0.0 (+https://github.com/vuca-dev/unstale)",
  accept: "*/*",
};

export class FetchFailure extends Error {
  readonly kind: FailureKind;
  readonly httpStatus: number | undefined;
  /** The server's Retry-After on a 429 or 503 it answered (longer than this client waits itself), in milliseconds. */
  readonly retryAfterMs: number | undefined;
  /** The host that answered with `httpStatus` (a hostname only: no scheme, credentials, port or path), for logs. */
  readonly host: string | undefined;
  /** A refusal for rate: every 429, and a 403 that says it is one (`githubRateLimit`). */
  readonly rateLimited: boolean;
  constructor(kind: FailureKind, message: string, httpStatus?: number, retryAfterMs?: number, host?: string, rateLimited = httpStatus === 429) {
    super(message);
    this.kind = kind;
    this.httpStatus = httpStatus;
    this.retryAfterMs = retryAfterMs;
    this.host = host;
    this.rateLimited = rateLimited;
  }
}

/** GitHub's REST API host, the one whose 403 can be a rate limit (`githubRateLimit`). */
export const GITHUB_API_HOST = "api.github.com";
/** The documented bodies of a GitHub rate-limit refusal: the primary limit's and the secondary limit's. */
const GITHUB_RATE_MESSAGE = /API rate limit exceeded|secondary rate limit/i;
/** GitHub's documented minimum wait after a secondary rate limit that names no time. */
const GITHUB_SECONDARY_WAIT_MS = 60_000;

/**
 * Whether a GitHub 403 is a rate limit, and the wait it asks for (GitHub REST docs, "Rate limits"): the primary limit
 * sets `x-ratelimit-remaining: 0` and `x-ratelimit-reset` (epoch seconds); a secondary limit sends `retry-after`, or
 * else only its message, after which GitHub asks for at least a minute. Undefined for any other 403 (a permission, a
 * blocked repository): that stays a failure.
 */
export function githubRateLimit(status: number, headers: Headers, body = ""): { retryAfterMs?: number } | undefined {
  if (status !== 403) return undefined;
  const retryAfter = parseRetryAfter(headers.get("retry-after"));
  if (retryAfter !== undefined) return { retryAfterMs: retryAfter };
  if (headers.get("x-ratelimit-remaining")?.trim() === "0") {
    const reset = Number(headers.get("x-ratelimit-reset"));
    const wait = Number.isFinite(reset) && reset > 0 ? serverWait(Math.max(0, reset * 1000 - Date.now())) : undefined;
    return wait === undefined ? {} : { retryAfterMs: wait };
  }
  return GITHUB_RATE_MESSAGE.test(body) ? { retryAfterMs: GITHUB_SECONDARY_WAIT_MS } : undefined;
}

export class Semaphore {
  #active = 0;
  readonly #waiting: Array<() => void> = [];
  readonly limit: number;
  /** Acquisitions that queued, and their total wait in milliseconds (the drain reports the docs pool's). */
  waits = 0;
  waitedMs = 0;
  constructor(limit: number) {
    this.limit = limit;
  }
  async acquire(): Promise<() => void> {
    if (this.#active >= this.limit) {
      const t = Date.now();
      await new Promise<void>((resolve) => this.#waiting.push(resolve));
      this.waits++;
      this.waitedMs += Date.now() - t;
    }
    this.#active++;
    let released = false;
    return () => {
      if (released) return;
      released = true;
      this.#active--;
      this.#waiting.shift()?.();
    };
  }
}

export interface HttpOptions {
  concurrency: number;
  perHost: number;
  timeoutMs: number;
  maxBytes: number;
  maxRedirects: number;
  retries: number;
  retryBaseMs: number;
  allowPrivate: boolean;
  /** Hostnames exempt from the private-address check (exact match). */
  allowHosts: readonly string[];
  /** Longest Retry-After honoured on 429/503, once per request; longer waits fail. */
  maxRetryAfterMs: number;
  /** Hosts whose 403 may be a GitHub rate limit (`githubRateLimit`); default GitHub's API host alone. */
  githubHosts?: readonly string[];
}

export const DEFAULT_HTTP: HttpOptions = {
  concurrency: 20,
  perHost: 2,
  timeoutMs: 30_000,
  maxBytes: 20 * 1024 * 1024,
  maxRedirects: 5,
  retries: 2,
  retryBaseMs: 1_000,
  allowPrivate: false,
  allowHosts: [],
  maxRetryAfterMs: 30_000,
};

export interface FetchResult {
  status: number; // 200..299 or 304
  finalUrl: string;
  headers: Headers;
  body: Uint8Array;
}

export class HttpClient {
  readonly #global: Semaphore;
  readonly #hosts = new Map<string, Semaphore>();
  readonly opts: HttpOptions;
  constructor(opts: HttpOptions = DEFAULT_HTTP) {
    this.opts = opts;
    this.#global = new Semaphore(opts.concurrency);
  }

  /** Requests that waited for a slot of the global pool (not a host's), and how long in total. */
  poolWaits(): { waits: number; waited_ms: number } {
    return { waits: this.#global.waits, waited_ms: this.#global.waitedMs };
  }

  #host(host: string): Semaphore {
    let s = this.#hosts.get(host);
    if (!s) this.#hosts.set(host, (s = new Semaphore(this.opts.perHost)));
    return s;
  }

  /**
   * GET with redirects followed manually. Credentials and conditional headers are dropped on cross-origin redirects.
   * `vet`, when given, vets each HTTP(S) redirect target before it is requested (robots.txt for a crawl; other schemes are
   * refused by the fetchability check); refused is
   * `blocked_url`.
   */
  async get(url: string, headers: Record<string, string>, vet?: (next: URL) => Promise<boolean>): Promise<FetchResult> {
    let current = new URL(url);
    const origin = current.origin;
    for (let hop = 0; hop <= this.opts.maxRedirects; hop++) {
      const sent = current.origin === origin ? headers : crossOrigin(headers);
      const res = await this.#once(current, sent);
      if (res.status >= 300 && res.status < 400 && res.status !== 304) {
        const location = res.headers.get("location");
        if (!location) throw new FetchFailure("http_status", `redirect ${res.status} without Location`, res.status);
        current = new URL(location, current);
        if (vet && /^https?:$/.test(current.protocol) && !(await vet(current))) throw new FetchFailure("blocked_url", `redirect to ${current.href} refused`);
        continue;
      }
      if (res.status === 304 || (res.status >= 200 && res.status < 300)) {
        return { status: res.status, finalUrl: current.toString(), headers: res.headers, body: res.body };
      }
      const github = (this.opts.githubHosts ?? [GITHUB_API_HOST]).includes(current.hostname) ? githubRateLimit(res.status, res.headers, Buffer.from(res.body).toString("utf8")) : undefined;
      if (github) throw new FetchFailure("http_status", `HTTP ${res.status} (rate limit)`, res.status, github.retryAfterMs, current.hostname, true);
      const retryAfter = res.status === 429 || res.status === 503 ? parseRetryAfter(res.headers.get("retry-after")) : undefined;
      throw new FetchFailure("http_status", `HTTP ${res.status}`, res.status, retryAfter, current.hostname);
    }
    throw new FetchFailure("too_many_redirects", `more than ${this.opts.maxRedirects} redirects`);
  }

  /**
   * One request without following redirects: what a URL answers now. Used to classify a page that dropped out of its
   * source's listing (a permanent redirect is a move, 404 or 410 a deletion). Network failures still throw.
   */
  async probe(url: string, headers: Record<string, string>): Promise<{ status: number; location?: string }> {
    const res = await this.#once(new URL(url), headers);
    const location = res.headers.get("location");
    return { status: res.status, ...(location ? { location: new URL(location, url).toString() } : {}) };
  }

  async #once(url: URL, headers: Record<string, string>) {
    try {
      await assertFetchable(url, this.opts.allowPrivate, this.opts.allowHosts);
    } catch (e) {
      if (e instanceof BlockedUrlError) throw new FetchFailure("blocked_url", e.message);
      throw new FetchFailure("network", `DNS: ${(e as Error).message}`);
    }
    let honouredRetryAfter = false;
    for (let attempt = 0; ; attempt++) {
      const releaseHost = await this.#host(url.host).acquire();
      const releaseGlobal = await this.#global.acquire();
      let waitMs = this.opts.retryBaseMs * 3 ** attempt;
      const lookup = this.opts.allowPrivate || this.opts.allowHosts.includes(url.hostname) ? undefined : guardedLookup;
      try {
        const res = await send(url, headers, this.opts.timeoutMs, lookup);
        const status = res.statusCode ?? 0;
        const responseHeaders = headersOf(res);
        const retryAfter = status === 429 || status === 503 ? parseRetryAfter(responseHeaders.get("retry-after")) : undefined;
        if (retryAfter !== undefined && !honouredRetryAfter && retryAfter <= this.opts.maxRetryAfterMs) {
          res.destroy();
          honouredRetryAfter = true;
          waitMs = retryAfter;
          attempt--; // a server-requested wait is not a failed attempt
        } else {
          const body = status >= 300 && status < 400 ? await discard(res) : await readCapped(res, responseHeaders, this.opts.maxBytes);
          return { status, headers: responseHeaders, body };
        }
      } catch (e) {
        if (e instanceof FetchFailure) throw e;
        if (e instanceof BlockedUrlError) throw new FetchFailure("blocked_url", e.message);
        const kind: FailureKind = isTimeout(e) ? "timeout" : "network";
        if (attempt >= this.opts.retries) throw new FetchFailure(kind, describe(e));
      } finally {
        releaseGlobal();
        releaseHost();
      }
      await sleep(waitMs);
    }
  }
}

/** Retry-After as delay-seconds or an HTTP date, in milliseconds. */
export function parseRetryAfter(v: string | null): number | undefined {
  if (!v) return undefined;
  const t = v.trim();
  if (/^\d+$/.test(t)) return serverWait(Number(t) * 1000);
  // An HTTP date names its weekday and month (`Wed, 21 Oct 2026 07:28:00 GMT`); `-5` or `1.5` is no wait at all.
  if (!/[A-Za-z]/.test(t)) return undefined;
  const at = Date.parse(t);
  return Number.isNaN(at) ? undefined : serverWait(Math.max(0, at - Date.now()));
}

/** The longest wait a server may ask for: an hour, GitHub's longest (its primary limit resets hourly). */
export const MAX_SERVER_WAIT_MS = 60 * 60_000;
/** A wait a server asked for, as a number of milliseconds this process can act on: capped at MAX_SERVER_WAIT_MS;
 * undefined when it is not a finite, non-negative number. */
export function serverWait(ms: number | undefined): number | undefined {
  return ms === undefined || !Number.isFinite(ms) || ms < 0 ? undefined : Math.min(ms, MAX_SERVER_WAIT_MS);
}

/** Headers for another origin: a token or cookie meant for the first host is never sent on to where it redirects. */
function crossOrigin(headers: Record<string, string>): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(headers)) {
    if (!/^(if-(none-match|modified-since)|authorization|proxy-authorization|cookie)$/i.test(k)) out[k] = v;
  }
  return out;
}

/** DNS for a socket: every answer must be a public address, checked on the answer the connection then uses. */
const guardedLookup: LookupFunction = (hostname, options, callback) => {
  dnsLookup(hostname, { ...options, all: true }, (err, addresses) => {
    if (err) return callback(err, "", 0);
    const list = addresses as unknown as LookupAddress[];
    const blocked = list.find((a) => isBlockedAddress(a.address));
    if (blocked) return callback(new BlockedUrlError(`${hostname} resolves to blocked address ${blocked.address}`), "", 0);
    if (!list[0]) return callback(Object.assign(new Error(`no address for ${hostname}`), { code: "ENOTFOUND" }), "", 0);
    if (options.all) (callback as unknown as (e: null, a: LookupAddress[]) => void)(null, list);
    else callback(null, list[0].address, list[0].family);
  });
};

/** One GET; the response's headers are in, its body still to read. Times out as a whole, like AbortSignal.timeout. */
function send(url: URL, headers: Record<string, string>, timeoutMs: number, lookup: LookupFunction | undefined): Promise<IncomingMessage> {
  return new Promise((resolve, reject) => {
    const request = url.protocol === "https:" ? httpsRequest : httpRequest;
    const req = request(url, { method: "GET", headers: { "accept-encoding": "gzip, deflate, br", ...headers }, ...(lookup ? { lookup } : {}) }, resolve);
    const timer = setTimeout(() => req.destroy(Object.assign(new Error(`no answer within ${timeoutMs} ms`), { name: "TimeoutError" })), timeoutMs);
    timer.unref();
    req.on("close", () => clearTimeout(timer));
    req.on("error", (e) => reject((e as { cause?: unknown }).cause instanceof BlockedUrlError ? (e as { cause: BlockedUrlError }).cause : e));
    req.end();
  });
}

function headersOf(res: IncomingMessage): Headers {
  const h = new Headers();
  for (const [k, v] of Object.entries(res.headers)) {
    if (v === undefined) continue;
    for (const x of Array.isArray(v) ? v : [v]) h.append(k, x);
  }
  return h;
}

/**
 * A 304's or a redirect's body, read to its end and dropped: the connection then goes back to the pool for the host's
 * next request. Destroying the unread response closes its socket, so every 304 of a docs pass cost a new TCP and TLS
 * handshake. A body over `max` (declared or read) is not worth the connection.
 */
async function discard(res: IncomingMessage, max = 64 * 1024): Promise<Uint8Array> {
  if (Number(res.headers["content-length"] ?? "NaN") > max) {
    res.destroy();
    return new Uint8Array();
  }
  let total = 0;
  try {
    for await (const chunk of res as AsyncIterable<Buffer>) if ((total += chunk.byteLength) > max) break;
  } catch {
    res.destroy();
  }
  return new Uint8Array();
}

/** The body, decoded per Content-Encoding, capped at `max` bytes after decoding (a small gzip cannot fill memory). */
async function readCapped(res: IncomingMessage, headers: Headers, max: number): Promise<Uint8Array> {
  const declared = Number(headers.get("content-length") ?? "NaN");
  const encoding = (headers.get("content-encoding") ?? "").trim().toLowerCase();
  if (declared > max && !encoding) {
    res.destroy();
    throw new FetchFailure("too_large", `content-length ${declared} > ${max}`);
  }
  const decoder = encoding === "gzip" || encoding === "x-gzip" ? createGunzip() : encoding === "br" ? createBrotliDecompress() : encoding === "deflate" ? createInflate() : undefined;
  // `pipeline`, not `pipe`: a response destroyed mid-body (the request's timeout) must end the decoder's read with its
  // error. Piped, the decoder waited for an end that never came, and the request and its slots were held for good.
  const stream = decoder ? pipeline(res, decoder, () => {}) : res;
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    for await (const chunk of stream as AsyncIterable<Buffer>) {
      total += chunk.byteLength;
      if (total > max) throw new FetchFailure("too_large", `body exceeds ${max} bytes`);
      chunks.push(chunk);
    }
  } finally {
    res.destroy();
  }
  const out = new Uint8Array(total);
  let off = 0;
  for (const c of chunks) {
    out.set(c, off);
    off += c.byteLength;
  }
  return out;
}

function isTimeout(e: unknown): boolean {
  const err = e as { name?: string; cause?: { name?: string; code?: string } };
  return err?.name === "TimeoutError" || err?.cause?.name === "TimeoutError" || err?.cause?.code === "UND_ERR_HEADERS_TIMEOUT" || err?.cause?.code === "UND_ERR_BODY_TIMEOUT";
}

function describe(e: unknown): string {
  const err = e as { message?: string; cause?: { code?: string; message?: string } };
  return [err?.message, err?.cause?.code ?? err?.cause?.message].filter(Boolean).join(": ").slice(0, 300);
}
