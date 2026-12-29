// Event-loop stalls, named. Drain cycles have run 25-35 minutes against their 20 (15 of drain, 5 of grace) with the log
// silent for up to 18 minutes and the gateway's 10 s request timeout firing 5 minutes late: synchronous work held the
// main thread, and nothing said whose. This samples the process with V8's profiler (in process, every 10 ms) in
// windows of a minute; a window whose timers ran late by `minLagMs` in all is printed as one `stall` line with the
// functions that held the thread, by self time and by the nearest function of this package's own source on the stack
// (what called into a parser, a regular expression or a dependency). Only function names and source locations are
// printed (paths in this package, a dependency's name), never data. Bounded: at most `maxReports` lines a process,
// `top` functions each. A quiet window's profile is dropped.
import { Session } from "node:inspector";
import { dirname, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";

interface ProfileNode {
  id: number;
  callFrame: { functionName: string; url: string; lineNumber: number };
  children?: number[];
}
export interface Profile {
  nodes: ProfileNode[];
  samples?: number[];
  timeDeltas?: number[];
}

/** The package's root (central/): frames under it outside node_modules are its own source. */
const ROOT = dirname(dirname(dirname(fileURLToPath(import.meta.url))));

/** Where a frame's code is: a path in this package, `node_modules/<name>`, `node:` built-ins, or nothing (native). */
function where(url: string, root: string): { at?: string; own: boolean } {
  if (!url) return { own: false };
  if (url.startsWith("node:")) return { at: url, own: false };
  let path = url;
  try {
    if (url.startsWith("file:")) path = fileURLToPath(url);
  } catch {
    return { at: "(other)", own: false };
  }
  const nm = path.lastIndexOf(`${sep}node_modules${sep}`);
  if (nm >= 0) {
    const parts = path.slice(nm + 14).split(sep);
    return { at: `node_modules/${parts[0]?.startsWith("@") ? parts.slice(0, 2).join("/") : parts[0]}`, own: false };
  }
  const rel = relative(root, path);
  if (!rel || rel.startsWith("..")) return { at: "(other)", own: false };
  return { at: rel.split(sep).join("/"), own: true };
}

/** Sampled time by function (self time) and by its nearest own caller, the `top` of each in ms, idle time left out. */
export function stallSummary(profile: Profile, root = ROOT, top = 10): { sampled_ms: number; self: [string, number][]; own: [string, number][] } {
  const nodes = new Map(profile.nodes.map((n) => [n.id, n]));
  const parent = new Map<number, number>();
  for (const n of profile.nodes) for (const c of n.children ?? []) parent.set(c, n.id);
  // A TypeScript file's line is the transpiled code's (tsx), not the source's: only the file is named.
  const label = (n: ProfileNode, at: string | undefined) =>
    `${n.callFrame.functionName || "(anonymous)"}${at ? ` ${at}${/\.[cm]?ts$/.test(n.callFrame.url) ? "" : `:${n.callFrame.lineNumber + 1}`}` : ""}`.slice(0, 160);
  const owners = new Map<number, string>();
  const owner = (id: number): string => {
    const known = owners.get(id);
    if (known !== undefined) return known;
    const n = nodes.get(id);
    let found = "(none)";
    if (n) {
      const w = where(n.callFrame.url, root);
      const up = parent.get(id);
      found = w.own ? label(n, w.at) : up === undefined ? "(none)" : owner(up);
    }
    owners.set(id, found);
    return found;
  };
  const self = new Map<string, number>();
  const own = new Map<string, number>();
  let sampled = 0;
  const samples = profile.samples ?? [];
  for (let i = 0; i < samples.length; i++) {
    const n = nodes.get(samples[i]!);
    if (!n || n.callFrame.functionName === "(idle)") continue;
    const us = profile.timeDeltas?.[i] ?? 0;
    sampled += us;
    const s = label(n, where(n.callFrame.url, root).at);
    self.set(s, (self.get(s) ?? 0) + us);
    const o = owner(n.id);
    own.set(o, (own.get(o) ?? 0) + us);
  }
  const ranked = (m: Map<string, number>) =>
    [...m].sort((a, b) => b[1] - a[1]).slice(0, top).map(([k, us]) => [k, Math.round(us / 1000)] as [string, number]);
  return { sampled_ms: Math.round(sampled / 1000), self: ranked(self), own: ranked(own) };
}

export interface StallStats {
  /** The longest single gap between timer ticks, beyond the tick interval. */
  max_stall_s: number;
  /** Summed lateness of the timer ticks over the watch. */
  lag_s: number;
  reports: number;
}

/** Watches the event loop until `stop`, printing a `stall` line for each window that ran late (see the header). */
export function watchStalls(opts: { tickMs?: number; windowMs?: number; minLagMs?: number; maxReports?: number; top?: number; log?: (line: string) => void } = {}): {
  stats(): StallStats;
  stop(): Promise<void>;
} {
  const { tickMs = 1000, windowMs = 60_000, minLagMs = 30_000, maxReports = 20, top = 10, log = (l: string) => console.error(l) } = opts;
  const session = new Session();
  session.connect();
  const post = <T>(method: string, params?: object) =>
    new Promise<T>((resolve, reject) => session.post(method, params, (e, r) => (e ? reject(e) : resolve(r as T))));
  let profiling: Promise<unknown> = post("Profiler.enable")
    .then(() => post("Profiler.setSamplingInterval", { interval: 10_000 }))
    .then(() => post("Profiler.start"))
    .catch(() => undefined);
  // A monotonic clock: a wall-clock adjustment during a drain is not a stall.
  let last = performance.now();
  let windowStart = last;
  let windowLag = 0;
  let windowMax = 0;
  let maxStall = 0;
  let lag = 0;
  let reports = 0;
  let rotating = false;
  // Ends the window: prints its profile when it ran late, then starts the next.
  const rotate = (restart: boolean) => {
    const [ms, late, longest] = [performance.now() - windowStart, windowLag, windowMax];
    windowStart = performance.now();
    windowLag = windowMax = 0;
    rotating = true;
    profiling = profiling
      .then(() => post<{ profile: Profile }>("Profiler.stop"))
      .then(({ profile }) => {
        if (late < minLagMs || reports >= maxReports) return;
        reports++;
        log(JSON.stringify({ event: "stall", window_s: Math.round(ms / 1000), lag_s: Math.round(late / 1000), max_stall_s: Math.round(longest / 1000), ...stallSummary(profile, ROOT, top) }));
      })
      .then(() => (restart ? post("Profiler.start") : undefined))
      .catch(() => undefined)
      .finally(() => (rotating = false));
  };
  const tick = () => {
    const now = performance.now();
    const late = Math.max(0, now - last - tickMs);
    last = now;
    windowLag += late;
    windowMax = Math.max(windowMax, late);
    lag += late;
    maxStall = Math.max(maxStall, late);
    return now;
  };
  const timer = setInterval(() => {
    if (tick() - windowStart >= windowMs && !rotating) rotate(true);
  }, tickMs);
  timer.unref();
  return {
    stats: () => ({ max_stall_s: Math.round(maxStall / 1000), lag_s: Math.round(lag / 1000), reports }),
    async stop() {
      clearInterval(timer);
      // A stall the last tick has not seen yet (one that ends with the watch) counts too.
      tick();
      await profiling;
      rotate(false);
      await profiling;
      await post("Profiler.disable").catch(() => undefined);
      session.disconnect();
    },
  };
}
