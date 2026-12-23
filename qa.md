# qa agent log

## Revisit

- 2026-12-23: Still the biggest unexplained count. Across 12 ingest logs from 12-16 to 12-23, `slice_failed` events break down as new/`Error` 524, other/`HTTP 404` 143, other/`stopped` 55, other/`Error` 38, refresh/`stopped` 29, refresh/`Error` 25, refresh/`HTTP 404` 11, refresh/`TypeError` 8. Next step as below: a bounded throw-site tag.
- 2026-12-23: Weekly agents run 49865847778 (qa, 12-16) ended at turn 1: `is_error: true`, 328 ms, $0. It is why this log has no 12-16 entry. Its cause is in the harness (`.github/`/`.claude/`), outside this lane; owner to check if it recurs.
- 2026-12-23: The state CLI prints only `e.message` (`central/src/state/cli.ts:96`), so an ingest failure showed as a bare `terminated`. Printing the step (restore, save, compact) and the error's name would have located both of this week's failures without a trace. Low cost, do it if another bare message appears.
- 2026-11-04: Rank the failing coverage slices by reason. Every `slice_failed` event in ingest 41825149122 (101 of them: 82 new, 14 other, 5 refresh) has `failureClass` `Error`, a plain `Error`, so the class tells them apart from nothing. The same jobs fail over and over (44–639 failures). First make the class say where the error came from: a bounded tag per throw site, or the first words of messages the code writes itself, never text from outside. Then rank. Likely the highest-impact bug: those packages get no coverage.
- 2026-11-04: Retried `fetch` loops elsewhere that skip network errors: `fetch.ts` `listPage`/`releaseByTag` and `ecosystems.ts` `getJson` have the same shape as the OSV loop fixed in PR #209. Count their failures in the ingest logs before changing them.
- 2026-10-27 (12-23: none this week, only 47 `clientDisconnected`; drop if still quiet): Worker `exceededResources`: 357 of 99.6k invocations this week (0.36%), in 8 separate hours, averaging about 18 subrequests and 12–14 ms CPU each (free-plan CPU kills). Successful requests also average 8–16 ms CPU. Suspects: `/coverage/status` and `/coverage/register` batches of 16 (each purl reads a bucket header, then the bucket or the static file). Needs `gateway-diagnostics` tail output to attribute; measure CPU per endpoint before changing anything.
- 2026-10-27: Ingest publish: one Cloudflare 507 ("exceeded request buffer limit while retrying upstream") on the assets-upload-session failed run 40132072964, which lost a cycle. A single deploy retry in `.github/scripts/ingest-cycles.sh` is outside this lane (`.github/` is refused), so it needs an owner change. 1 of about 74 runs.
- 2026-11-04: CI flake: `docs.test.ts` "guides come from the docs module…" timed out twice: run 40234125943 (7.7 s) and run 40763679609 (7.4 s), about 2 in 260 ci runs, both around 20–21 UTC. Its sibling tests run about 2× slower in CI than here, while this one ran about 50× slower. Traced: 36 requests, all to 127.0.0.1; no global fetch, `gh` or dynamic import; `ensureLocal`, the registry cache and locks are not involved. With the CPUs oversubscribed 3× it took 0.5–0.9 s. Next: run it under `--repeat` in CI-like conditions, or add a per-request time log to the test, to see whether one request timed out 3 × 2 s.
- 2026-10-27: Dependabot fails three times a week on undici: it needs 7.30.1, but wrangler 4.146.0 pins 7.29.1 through miniflare. wrangler 4.154.0 exists; check whether it lifts the pin (likely the security lane).

## Entries

### 2026-12-23 · State remote: a body cut off mid-read, and a failed cleanup, failed ingest runs
- Tried: read all 3 failed ingest runs (of 60 completed; the 17 cancelled are the concurrency group's, by design) and the failed agents run. Downloaded 10 successful and 2 failed ingest logs and counted `terminated`, `source unavailable` and `slice_failed` by kind/error. Reproduced both bugs against a stubbed `fetch` and a local upload server.
- Found: all 3 failures were in `GithubRemote`. In 50442591330 (restore) and 50484328661 (a save's compaction read), the log ended with a bare `terminated`: undici's mid-body abort. `ranged()` retried the request but not the body read (`arrayBuffer`/`pipeline`). In 50072309291, two curl uploads got 500, then the leftover cleanup's DELETE got 500 ×4 and threw out of the upload loop with 2 attempts left. `terminated` appears in no successful run sampled. OSV `source unavailable`: 0 in 5144 `coverage_stages` events (it was 4–16% before PR #209). The new tests fail on the old code with the production messages.
- Chosen: the body reader runs inside `ranged()`'s retry (a cut-off or short body is retried, and the final error names the asset, range and cause). The leftover cleanup is best effort. Added `central/test/state-remote.test.ts`, the first `GithubRemote` tests (4). PR #289.
- Outcome: state restore and save survive a dropped segment read and a 500ing cleanup. Next run: check that ingest failures in `state` steps are gone, and rank the 524 new/`Error` slice failures.

### 2026-11-04 · OSV lookups did not retry a dropped connection
- Outcome: OSV network errors are retried. Next run: check the `source unavailable` rate in ingest logs (it was 4–16%) and whether the remaining failures name a cause code.

### 2026-10-27 · Failed coverage slices had no reason in the run log
- Outcome: failure reasons are now in the ingest logs; next qa run should rank and fix the top reason.
