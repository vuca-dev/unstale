import { createServer } from "node:http";
import { setTimeout as sleep } from "node:timers/promises";
import { gzipSync } from "node:zlib";
import { afterEach, describe, expect, test } from "vitest";
import { assertFetchable, isBlockedAddress } from "../src/collector/url-safety.ts";
import { DEFAULT_HTTP, FetchFailure, HttpClient, parseRetryAfter } from "../src/collector/http.ts";
import { env, versioned, type TestEnv } from "./helpers.ts";

let e: TestEnv | undefined;
afterEach(async () => {
  await e?.close();
  e = undefined;
});

describe("URL safety", () => {
  test.each([
    ["127.0.0.1", true], ["10.1.2.3", true], ["172.20.0.1", true], ["192.168.1.1", true], ["169.254.169.254", true],
    ["100.64.0.1", true], ["0.0.0.0", true], ["224.0.0.1", true], ["::1", true], ["fe80::1", true], ["fd00::1", true],
    ["::ffff:10.0.0.1", true], ["64:ff9b::a00:1", true], ["8.8.8.8", false], ["172.32.0.1", false], ["2606:4700::1111", false],
    // IPv4-mapped addresses in the hex form URL parsing gives them.
    ["::ffff:7f00:1", true], ["::ffff:a9fe:a9fe", true], ["::ffff:a00:1", true], ["::ffff:c0a8:101", true], ["::ffff:808:808", false],
  ])("%s blocked=%s", (ip, blocked) => {
    expect(isBlockedAddress(ip)).toBe(blocked);
  });

  test.each(["http://[::ffff:127.0.0.1]/", "http://[::ffff:169.254.169.254]/latest/meta-data/", "http://[::FFFF:7F00:1]/"])(
    "%s is refused as written and as a redirect target",
    async (url) => {
      await expect(assertFetchable(new URL(url), false)).rejects.toThrow(/blocked address/);
      e = await env();
      e.route("/r", (_q, res) => void res.writeHead(302, { location: url }).end());
      expect((await e.collector.check(e.spec("/r", { format: "markdown" }))).outcome).toMatchObject({ failure: "blocked_url" });
    },
  );

  // Other spellings of a private IPv4 address: URL parsing writes them as dotted decimals, which were blocked already.
  test.each(["http://2130706433/", "http://0x7f.0.0.1/", "http://0177.0.0.1/", "http://127.1/"])("%s is refused", async (url) => {
    await expect(assertFetchable(new URL(url), false)).rejects.toThrow(/blocked address/);
  });

  test("private target is blocked unless allow-listed", async () => {
    e = await env({ allowHosts: [] });
    e.route("/p", versioned("text/markdown", "x").handler);
    expect((await e.collector.check(e.spec("/p", { format: "markdown" }))).outcome).toMatchObject({ failure: "blocked_url" });
  });

  test("redirect to a blocked address is refused at the hop", async () => {
    e = await env();
    e.route("/r", (_q, res) => void res.writeHead(302, { location: "http://169.254.169.254/latest/meta-data/" }).end());
    expect((await e.collector.check(e.spec("/r", { format: "markdown" }))).outcome).toMatchObject({ failure: "blocked_url" });
  });

  test("non-http scheme via redirect is refused", async () => {
    e = await env();
    e.route("/r", (_q, res) => void res.writeHead(301, { location: "file:///etc/passwd" }).end());
    expect((await e.collector.check(e.spec("/r", { format: "markdown" }))).outcome).toMatchObject({ failure: "blocked_url" });
  });
});

describe("redirects", () => {
  test("followed, with final URL reported", async () => {
    e = await env();
    e.route("/old", (_q, res) => void res.writeHead(301, { location: "/new" }).end());
    e.route("/new", versioned("text/markdown", "# moved\n").handler);
    const r = await e.collector.check(e.spec("/old", { format: "markdown" }));
    expect(r.outcome.status).toBe("first_seen");
    expect(r.finalUrl).toBe(`${e.base}/new`);
  });

  test("loop ends as too_many_redirects", async () => {
    e = await env();
    e.route("/a", (_q, res) => void res.writeHead(302, { location: "/b" }).end());
    e.route("/b", (_q, res) => void res.writeHead(302, { location: "/a" }).end());
    expect((await e.collector.check(e.spec("/a"))).outcome).toMatchObject({ failure: "too_many_redirects" });
  });

  test("credentials stay with their origin across a redirect", async () => {
    e = await env();
    const other = await env();
    try {
      e.route("/a", (_q, res) => void res.writeHead(302, { location: `${other.base}/b` }).end());
      other.route("/b", (_q, res) => void res.writeHead(200).end("ok"));
      const client = new HttpClient({ ...DEFAULT_HTTP, allowHosts: ["127.0.0.1"] });
      await client.get(`${e.base}/a`, { authorization: "Bearer secret", cookie: "s=1", "x-keep": "1" });
      expect(e.requests[0]!.headers.authorization).toBe("Bearer secret");
      const hop = other.requests[0]!.headers;
      expect([hop.authorization, hop.cookie, hop["x-keep"]]).toEqual([undefined, undefined, "1"]);
    } finally {
      await other.close();
    }
  });

  test("a 304 or a redirect leaves its connection for the host's next request", async () => {
    const server = createServer((req, res) => {
      if (req.url === "/r") res.writeHead(301, { location: "/p", "content-length": "9" }).end("moved to\n");
      else if (req.headers["if-none-match"] === '"1"') res.writeHead(304, { etag: '"1"' }).end();
      else res.writeHead(200, { etag: '"1"' }).end("ok");
    });
    let connections = 0;
    server.on("connection", () => connections++);
    await new Promise<void>((r) => server.listen(0, "127.0.0.1", r));
    try {
      const base = `http://127.0.0.1:${(server.address() as { port: number }).port}`;
      const client = new HttpClient({ ...DEFAULT_HTTP, allowHosts: ["127.0.0.1"] });
      for (let i = 0; i < 5; i++) expect((await client.get(`${base}/p`, { "if-none-match": '"1"' })).status).toBe(304);
      for (let i = 0; i < 5; i++) expect((await client.get(`${base}/r`, {})).finalUrl).toBe(`${base}/p`);
      expect(connections).toBe(1);
    } finally {
      server.closeAllConnections();
      await new Promise<void>((r) => server.close(() => r()));
    }
  });

  test("a redirect with a large body is still followed", async () => {
    e = await env();
    e.route("/big", (_q, res) => void res.writeHead(302, { location: "/p" }).end("x".repeat(200_000)));
    e.route("/p", versioned("text/markdown", "# here\n").handler);
    const r = await e.collector.check(e.spec("/big", { format: "markdown" }));
    expect([r.outcome.status, r.finalUrl]).toEqual(["first_seen", `${e.base}/p`]);
  });

  test("a redirect that declares a large body and stalls is followed without waiting for it", async () => {
    e = await env({ timeoutMs: 5_000 });
    e.route("/stall", (_q, res) => {
      res.writeHead(302, { location: "/p", "content-length": "200000" });
      res.write("x");
    });
    e.route("/p", versioned("text/markdown", "# here\n").handler);
    const t0 = Date.now();
    const r = await e.collector.check(e.spec("/stall", { format: "markdown" }));
    expect([r.outcome.status, r.finalUrl]).toEqual(["first_seen", `${e.base}/p`]);
    expect(Date.now() - t0).toBeLessThan(2_000);
  });

  test("redirect without Location is http_status", async () => {
    e = await env();
    e.route("/a", (_q, res) => void res.writeHead(302).end());
    expect((await e.collector.check(e.spec("/a"))).outcome).toMatchObject({ failure: "http_status", httpStatus: 302 });
  });
});

describe("limits and retries", () => {
  test("per-host concurrency is enforced", async () => {
    e = await env({ perHost: 2, concurrency: 20 });
    for (let i = 0; i < 10; i++) {
      e.route(`/s${i}`, async (_q, res) => {
        await sleep(40);
        res.writeHead(200, { "content-type": "text/markdown" }).end(`page ${i}`);
      });
    }
    const specs = Array.from({ length: 10 }, (_, i) => e!.spec(`/s${i}`, { format: "markdown" }));
    await e.collector.checkAll(specs);
    expect(e.inFlight.max).toBe(2);
  });

  test("timeouts are retried, then reported as timeout", async () => {
    e = await env({ timeoutMs: 100, retries: 1 });
    e.route("/slow", async (_q, res) => {
      await sleep(400);
      res.writeHead(200).end("late");
    });
    const r = await e.collector.check(e.spec("/slow", { format: "markdown" }));
    expect(r.outcome).toMatchObject({ failure: "timeout" });
    expect(e.requests.filter((q) => q.path === "/slow").length).toBe(2);
  });

  test("a compressed body still arriving at the timeout fails as timeout, as a plain one does, and frees its slot", async () => {
    e = await env();
    const plain = Buffer.from(`<urlset>${Array.from({ length: 5000 }, (_, i) => `<url><loc>https://example.test/p/${i * 7919}</loc></url>`).join("")}</urlset>`);
    const body = gzipSync(plain);
    for (const [path, encoding] of [["/slow.gz", "gzip"], ["/slow", undefined]] as const)
      e.route(path, (_q, res) => {
        res.writeHead(200, { "content-type": "application/xml", ...(encoding ? { "content-encoding": encoding } : {}) });
        const data = encoding ? body : plain;
        let off = 0;
        const t = setInterval(() => (off < data.length ? res.write(data.subarray(off, (off += 256))) : (clearInterval(t), res.end())), 20);
        res.on("close", () => clearInterval(t));
      });
    e.route("/next", (_q, res) => void res.writeHead(200, { "content-type": "text/plain" }).end("next"));
    const client = new HttpClient({ ...DEFAULT_HTTP, allowHosts: ["127.0.0.1"], timeoutMs: 300, retries: 0, perHost: 1 });
    // Piped into the decoder, the gzip read never settled: the race's 3 s won and the host's one slot stayed taken.
    const settled = (p: Promise<unknown>) => Promise.race([p.then(() => "ok", (x: unknown) => (x instanceof FetchFailure ? x.kind : String(x))), sleep(3_000).then(() => "pending")]);
    expect(await settled(client.get(`${e.base}/slow.gz`, {}))).toBe("timeout");
    expect(await settled(client.get(`${e.base}/slow`, {}))).toBe("timeout");
    expect(await settled(client.get(`${e.base}/next`, {}))).toBe("ok");
  });

  test("HTTP errors are not retried", async () => {
    e = await env();
    e.route("/e", (_q, res) => void res.writeHead(503).end());
    await e.collector.check(e.spec("/e"));
    expect(e.requests.filter((q) => q.path === "/e").length).toBe(1);
  });

  test("429 with a short Retry-After is honoured once", async () => {
    e = await env();
    let n = 0;
    e.route("/rl", (_q, res) => (n++ === 0 ? void res.writeHead(429, { "retry-after": "0" }).end() : void res.writeHead(200, { "content-type": "text/markdown" }).end("ok")));
    expect((await e.collector.check(e.spec("/rl", { format: "markdown" }))).outcome.status).toBe("first_seen");
    expect(n).toBe(2);
  });

  test("a status failure names the host that answered (hostname only), for the rate-pause line", async () => {
    e = await env();
    e.route("/limited", (_q, res) => void res.writeHead(429, { "retry-after": "3600" }).end());
    const client = new HttpClient({ ...DEFAULT_HTTP, allowHosts: ["127.0.0.1"] });
    const failure = await client.get(`${e.base}/limited?token=abc`, {}).catch((x: unknown) => x);
    expect(failure).toBeInstanceOf(FetchFailure);
    expect(failure).toMatchObject({ httpStatus: 429, host: "127.0.0.1" });
  });

  test("429 with a long Retry-After fails without waiting", async () => {
    e = await env({ maxRetryAfterMs: 1_000 });
    e.route("/rl", (_q, res) => void res.writeHead(429, { "retry-after": "3600" }).end());
    const t = performance.now();
    expect((await e.collector.check(e.spec("/rl"))).outcome).toMatchObject({ failure: "http_status", httpStatus: 429 });
    expect(performance.now() - t).toBeLessThan(1_000);
  });

  test("oversized body via Content-Length and via stream", async () => {
    e = await env({ maxBytes: 1_000 });
    e.route("/big", (_q, res) => void res.writeHead(200, { "content-type": "text/markdown", "content-length": "5000" }).end("x".repeat(5000)));
    e.route("/stream", (_q, res) => {
      res.writeHead(200, { "content-type": "text/markdown" });
      for (let i = 0; i < 10; i++) res.write("y".repeat(500));
      res.end();
    });
    expect((await e.collector.check(e.spec("/big", { format: "markdown" }))).outcome).toMatchObject({ failure: "too_large" });
    expect((await e.collector.check(e.spec("/stream", { format: "markdown" }))).outcome).toMatchObject({ failure: "too_large" });
  });

  test("connection refused is network", async () => {
    e = await env({ retries: 0 });
    const spec = { ...e.spec("/x"), url: "http://127.0.0.1:1/x" };
    expect((await e.collector.check(spec)).outcome).toMatchObject({ failure: "network" });
  });

  test("Retry-After parsing", () => {
    expect(parseRetryAfter("5")).toBe(5000);
    expect(parseRetryAfter(null)).toBeUndefined();
    expect(parseRetryAfter("soon")).toBeUndefined();
    expect(parseRetryAfter(new Date(Date.now() + 2000).toUTCString())).toBeGreaterThan(0);
  });
});
