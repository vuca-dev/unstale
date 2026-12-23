// The GitHub state remote's retries. A connection dropped mid-body (undici's "terminated") failed ingest twice in a
// week, at a restore's segment download and at a save's compaction read: the retry covered the request, not the body.
// A leftover-asset cleanup answering 500 ended an upload's retries with attempts still left.
import { createServer, type Server } from "node:http";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { GithubRemote } from "../src/state/remote.ts";

vi.mock("../src/pipeline/util.ts", async (orig) => ({ ...(await orig<typeof import("../src/pipeline/util.ts")>()), sleep: async () => {} }));

const API = "https://api.github.test";
const BLOB = "https://objects.github.test/blob";
const DATA = Buffer.from("0123456789abcdefghijklmnopqrstuvwxyz");
const asset = { id: "7", name: "state-x.seg00", size: DATA.length };

/** A 206 whose body sends its first bytes, then fails as undici does when the connection closes. */
function dropped(bytes: Buffer): Response {
  const body = new ReadableStream<Uint8Array>({
    start(c) {
      c.enqueue(bytes.subarray(0, 4));
      c.error(new TypeError("terminated"));
    },
  });
  return new Response(body, { status: 206 });
}

/** The asset API redirects to a signed URL; the blob answers ranges, the first `drops` of them cut off mid-body. */
function github(drops: number) {
  const seen = { blob: 0 };
  vi.stubGlobal("fetch", async (input: string | URL, init: RequestInit = {}) => {
    const url = String(input);
    if (url === `${API}/repos/o/r/releases/assets/7`) return new Response(null, { status: 302, headers: { location: BLOB } });
    if (url === BLOB) {
      seen.blob++;
      const [, a, b] = /bytes=(\d+)-(\d+)/.exec(new Headers(init.headers).get("range")!)!;
      const bytes = DATA.subarray(Number(a), Number(b) + 1);
      return seen.blob <= drops ? dropped(bytes) : new Response(bytes, { status: 206 });
    }
    return new Response("not found", { status: 404 });
  });
  return seen;
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("GithubRemote reads", () => {
  test("a body cut off mid-read is read again", async () => {
    const seen = github(2);
    const remote = new GithubRemote("o/r", "1", "token", API);
    expect((await remote.read(asset, 3, 20)).toString()).toBe(DATA.subarray(3, 20).toString());
    expect(seen.blob).toBe(3);
  });

  test("a download cut off mid-body is downloaded again, whole", async () => {
    const seen = github(1);
    const file = join(mkdtempSync(join(tmpdir(), "unstale-remote-")), "seg");
    await new GithubRemote("o/r", "1", "token", API).download(asset, file, 10, 30);
    expect(readFileSync(file).toString()).toBe(DATA.subarray(10, 30).toString());
    expect(seen.blob).toBe(2);
  });

  test("a body that keeps failing ends in an error that says so, after four reads", async () => {
    const seen = github(10);
    await expect(new GithubRemote("o/r", "1", "token", API).read(asset, 0, 8)).rejects.toThrow("state-x.seg00 bytes 0-8: 206, body: terminated");
    expect(seen.blob).toBe(4);
  });
});

describe("GithubRemote uploads", () => {
  let server: Server;
  let uploads: number;
  let origin: string;
  beforeEach(async () => {
    uploads = 0;
    server = createServer((req, res) => {
      req.resume();
      req.on("end", () => {
        uploads++;
        res.writeHead(uploads === 1 ? 500 : 201).end();
      });
    });
    await new Promise<void>((r) => server.listen(0, "127.0.0.1", r));
    const port = (server.address() as { port: number }).port;
    origin = `http://127.0.0.1:${port}`;
  });
  afterEach(async () => {
    await new Promise((r) => server.close(r));
  });

  test("a leftover cleanup answering 500 does not end the upload's retries", async () => {
    const deletes: string[] = [];
    vi.stubGlobal("fetch", async (input: string | URL, init: RequestInit = {}) => {
      const url = String(input);
      if (url === `${API}/repos/o/r/releases/1`) return Response.json({ upload_url: `${origin}/upload{?name,label}` });
      if (url.startsWith(`${API}/repos/o/r/releases/1/assets`)) return Response.json([{ id: 9, name: "state-x.json", size: 3, state: "starter" }]);
      if (init.method === "DELETE") {
        deletes.push(url);
        return new Response("", { status: 500, statusText: "Internal Server Error" });
      }
      return new Response("not found", { status: 404 });
    });
    const file = join(mkdtempSync(join(tmpdir(), "unstale-remote-")), "state-x.json");
    writeFileSync(file, "{}\n");
    await new GithubRemote("o/r", "1", "token", API).upload(file, "state-x.json");
    expect(uploads).toBe(2);
    expect(deletes).toHaveLength(4);
  });
});
