# qa agent log

## Revisit

- 2026-12-30: Once PR #297 is live, rank `slice_failed` by `step`. The same 88 requested packages fail new/`Error` in every run (failure counts 102–324, each within about 1 s of starting). Hypothesis: `identify()` throws discovery's deterministic refusals ("No stable public version found", "identity could not be verified") as plain `Error`s, retried up to every 6 h forever, while a 404 is parked a week (`service.ts` identify). If they show `step: identity`, park those refusals like a 404, with a test.
- 2026-12-30: The 12-26 outage (runs 51984674604 and 52003287795, about 19:05–22:16 UTC): 7191 refresh/`Error` across 1179 packages, about 6 backoff retries each, so `failures` piled up on the whole catalog for an external cause. If it recurs, read its `step`, then consider not counting it against packages when most slices in a cycle fail the same way.
- 2026-12-23: Weekly agents run 49865847778 (qa, 12-16) ended at turn 1: `is_error: true`, 328 ms, $0. It is why this log has no 12-16 entry. Its cause is in the harness (`.github/`/`.claude/`), outside this lane; owner to check if it recurs. (12-30: this week's runs were fine.)
- 2026-12-23: The state CLI prints only `e.message` (`central/src/state/cli.ts:96`), so an ingest failure showed as a bare `terminated`. Printing the step (restore, save, compact) and the error's name would have located both of this week's failures without a trace. Low cost, do it if another bare message appears. (12-30: no failed state steps after PR #289.)
- 2026-11-04: Retried `fetch` loops elsewhere that skip network errors: `fetch.ts` `listPage`/`releaseByTag` and `ecosystems.ts` `getJson` have the same shape as the OSV loop fixed in PR #209. Count their failures in the ingest logs before changing them.
- 2026-12-30: Stopped slices on the same admitted jobs, for weeks: `@anthropic-ai/sdk` refresh, 112 failures; `pypi/anthropic` other, 102; `firebase-tools` other, 83; `@msagl/parser`, 27; `claude-agent-sdk`, 28. Each run: "did not finish in N minutes over N cycles". These are large crawls hitting SLICE_LIMIT. Check `coverage_stages`/`docs_left` for which step is slow (likely the performance lane).
- 2026-10-27: Ingest publish: one Cloudflare 507 ("exceeded request buffer limit while retrying upstream") on the assets-upload-session failed run 40132072964, which lost a cycle. A single deploy retry in `.github/scripts/ingest-cycles.sh` is outside this lane (`.github/` is refused), so it needs an owner change. 1 of about 74 runs.
- 2026-11-04: CI flake: `docs.test.ts` "guides come from the docs module…" timed out twice: run 40234125943 (7.7 s) and run 40763679609 (7.4 s), about 2 in 260 ci runs, both around 20–21 UTC. Its sibling tests run about 2× slower in CI than here, while this one ran about 50× slower. Traced: 36 requests, all to 127.0.0.1; no global fetch, `gh` or dynamic import; `ensureLocal`, the registry cache and locks are not involved. With the CPUs oversubscribed 3× it took 0.5–0.9 s. Next: run it under `--repeat` in CI-like conditions, or add a per-request time log to the test, to see whether one request timed out 3 × 2 s.
- 2026-10-27: Dependabot fails three times a week on undici: it needs 7.30.1, but wrangler 4.146.0 pins 7.29.1 through miniflare. wrangler 4.154.0 exists; check whether it lifts the pin (likely the security lane).

## Entries

### 2026-12-30 · Slice failures: a plain Error now names its step
- Tried: listed all of the week's runs: 0 failed; 9 cancelled, all concurrency-group supersessions (8 ci, 1 ingest). Worker: 12 `clientDisconnected` in 140k requests, no exceptions, no `exceededResources`. Counted `slice_failed` by kind/class in 7 ingest logs.
- Found: a normal run logs 88 new/`Error`, about 6 other/`Error`, about 30 other/`HTTP 404` and about 6 refresh/`Error`. The 88 are the same requested packages every run. Run 52003287795 (12-26) logged 7191 refresh/`Error` across 1179 packages, with no error lines and 1 `rate_pause`, and no deploy since the normal 10:22 run. The cause was external and could not be attributed from the log. `failureClass` already maps errors with a status. The remaining `Error`s come from dozens of status-less throw sites. No `terminated` and no failed state steps after PR #289.
- Chosen: `slice_failed` carries `step` (identity, releases, advisories, docs, guides, publish). It's the step `work()` was in, a fixed set. 1 new test, which fails on the old code; central 679/679 passing; typecheck passes. PR #297.
- Outcome: failed slices say where they failed. Next run: rank by `step`, starting with the 88 (expected: `identity`, see Revisit).

### 2026-12-23 · State remote: a body cut off mid-read, and a failed cleanup, failed ingest runs
- Tried: read all 3 failed ingest runs (of 60 completed; the 17 cancelled are the concurrency group's, by design) and the failed agents run. Downloaded 10 successful and 2 failed ingest logs and counted `terminated`, `source unavailable` and `slice_failed` by kind/error. Reproduced both bugs against a stubbed `fetch` and a local upload server.
- Found: all 3 failures were in `GithubRemote`. In 50442591330 (restore) and 50484328661 (a save's compaction read), the log ended with a bare `terminated`: undici's mid-body abort. `ranged()` retried the request but not the body read (`arrayBuffer`/`pipeline`). In 50072309291, two curl uploads got 500, then the leftover cleanup's DELETE got 500 ×4 and threw out of the upload loop with 2 attempts left. `terminated` appears in no successful run sampled. OSV `source unavailable`: 0 in 5144 `coverage_stages` events (it was 4–16% before PR #209). The new tests fail on the old code with the production messages.
- Chosen: the body reader runs inside `ranged()`'s retry (a cut-off or short body is retried, and the final error names the asset, range and cause). The leftover cleanup is best effort. Added `central/test/state-remote.test.ts`, the first `GithubRemote` tests (4). PR #289.
- Outcome: state restore and save survive a dropped segment read and a 500ing cleanup. Next run: check that ingest failures in `state` steps are gone, and rank the 524 new/`Error` slice failures.

### 2026-11-04 · OSV lookups did not retry a dropped connection
- Outcome: OSV network errors are retried. Next run: check the `source unavailable` rate in ingest logs (it was 4–16%) and whether the remaining failures name a cause code.

### 2026-10-27 · Failed coverage slices had no reason in the run log
- Outcome: failure reasons are now in the ingest logs; next qa run should rank and fix the top reason.
