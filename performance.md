# performance agent log

## Revisit
- 2026-11-24: once the model gateway answers again (no `HTTP 402` lines), re-sum docs/releases/advisories stage times on a healthy run before choosing a lead; this week's are outage-skewed
- 2026-11-24: model refusals (402, 429 after retries) are swallowed by `extractLlm` (returns undefined) so slices fail as "Error" with exponential job backoff (up to 256 min); surfacing them as `HttpError` would let 429 use the rate pause and 402 skip the backoff (~2 h mean recovery per outage; contract change across extract.ts, classify/adapter.ts, advisory-apis.ts)
- 2026-11-17: docs_ms now 2,248 s (posthog-node 194, tanstack-eslint-plugin-query 175, aws-sdk clients 115-154 each): aws-sdk clients share one docs site; check whether each refetches it
- 2026-11-10: shared docs page cache (docs/pages.ts) keeps only 200s: a 304 to technology A is not kept, so technology B on the same site (langchain-openai 1,045 s then langgraph 782 s docs_ms in the same run, likely both docs.langchain.com) fetches again; keeping the validated etag/last-modified would answer B's matching conditional request locally (unmeasured: needs the same-site share of 304s)
- 2026-11-03: docs pass outcome mix (not_modified / unchanged / changed per pass) is not logged; adding it to `coverage_stages` would size the PR #207 gain fleet-wide and show which hosts answer 200 to conditional requests (django, expo, builder.io did): those pay a full body per page every pass
- 2026-11-03: advisories stage is 17% of stage time with outliers (@types/react 299 s, @types/react-dom 119 s in run 41674492178); look at what it fetches for type-stub packages
- 2026-10-27: per-path breakdown of gateway subrequests (diagnostics.ts groups only by hour and status); lower priority now: exceededResources 357 -> 56 a week after PR #174
- 2026-10-27: ingest cycles: per-cycle times are in the run log (`[hh:mm:ss] cycle N` lines): ~20 min drain + 66-140 s publish per cycle, 7 cycles a run

## Entries

### 2026-12-13 · First save of a month rotated logs in quadratic time (ingest down 2026-12-01..04)
- Tried: ingest runs 2026-12-01..04: 7 failures (46586540363 ... 47361267915), each `cycle 1 drained` then silence until the 190-min `Drain and publish` timeout; 47439885591 got through: save started 22:48:28, first `[state] compacted` 01:49:33, `rotated` usage-2026-11 + timeline-2026-11, step 188/190 min. Benchmarked `rotateLogs` with past-month lines: 10k 55 ms, 25k 663 ms, 50k 3.0 s, 100k 13.4 s before; 8/19/32/61 ms after, 1M 588 ms, 2M 1.2 s.
- Found: `old.set(m, [...(old.get(m) ?? []), l])` copied the month's lines on every line; only the first save of a month has past lines, so it hits once a month, after cycle 1, and a timed-out run never saves, so every retry repeats it. The Dec 2-9 runs of this lane found the same fix, but its patch was lost when publishing failed. Local sandbox: `cd` + git in one command and `git checkout` were denied, so the A/B was done by editing the line.
- Chosen: append in place; regression test (100k lines, < 4 s; the old code takes 6.0 s under vitest); 677 central tests pass, typecheck clean; $0 model spend. PR #280
- Outcome: the first save of a month costs ~0.6 s per million past-month log lines instead of ~3 h; check the 2027-01-01 ingest runs

### 2026-11-24 · Model gateway out of credit since >= 2026-11-21: no perf change
- Tried: summed `coverage_stages`/cycle lines of ingest runs 44941428241 (11-21, pre-#277), 45063165061 (11-22), 45182517415 (11-23), 45409070816 and 45464809252 (11-24). Every run logs `vercel/openai/gpt-6-luna: HTTP 402 ... insufficient_funds` (319, 533, 193, 267, 65 lines). Run 45409070816 cycle 1: 360 slices started, 347 failed (new 91/91, refresh 256/264), all within 5 min, then idle 14 min; 2 coverage_stages in the cycle. Run 45464809252 (still 402 at 19:19 UTC): 229 of 262 refreshes finished (no model needed), 47 failed. Gateway: 66,628 requests/week, 2 errors, ~2.4 ms CPU avg. CLI release build: `notify` in an un-initialised repo 3 ms; `init` not timed (would register packages with the public service).
- Found: PR #277 worked: advisories 2,375 s -> 168 s summed per run (aws-sdk clients gone from the top; worst now @types/phoenix 25 s, tanstack-* ~10 s). A model 402 (and a model 429 after retries) is invisible to the drain: `extractLlm` logs it and returns undefined (llm.ts:286-288), so the slice throws a plain Error -> `failureClass` "Error", `job.failures++`, backoff up to 256 min. Refresh jobs reached failures 21-26 and new jobs fail as `failed`. A run-wide rate pause on 402 would block the model-free refreshes that still finish (229/run), so it is wrong. Per-job no-backoff hold would save ~2 h mean recovery once credit returns, at the cost of hourly pre-model GitHub reads for ~300 jobs, and needs a change to `extractLlm`'s contract (undefined vs throw) across extract/classifier/advisory-apis. Stage timings this week are skewed by the outage, so they cannot rank docs/releases leads.
- Chosen: none: the bottleneck is the provider credit (an owner action); the code-side fix is a pipeline-wide contract change for a one-time ~2 h recovery gain
- Outcome: 2026-11-21..24 ingest did almost no model-backed coverage (HTTP 402 insufficient_funds from the extraction gateway); #277 cut advisories ~14x

### 2026-11-17 · Advisories stage queried OSV one package at a time, siblings included
- Tried: run 44165070416 (327 coverage_stages): drain cpu_s 52-280 per 1,200 s cycle (was 541-1,519 before PR #219: CPU no longer the bound); stages advisories 2,375 s, docs 2,248, extraction 787; advisories outliers fontsource-libre-barcode-128-text 330 s, 11 aws-sdk clients 89-114 s each, 44 techs >10 s = 2,013 s. OSV query ~130 ms each on this runner; querybatch 60 packages 184 ms. A/B fetchAdvisories(refresh) on real OSV: 846 @aws-sdk/client-* 123.7 s/846 req -> 1.3 s/1; 242 @babel/* 30.4 s/242 -> 1.5 s/8, same 4 GHSA ids.
- Found: fetchAdvisories looped `await osvQuery(p)` over every package of the repo (@aws-sdk scope 1,067, @fontsource 2,129) every 12 h. querybatch returned the same ids as query for 10 packages (0-324 vulns, npm/PyPI/cargo). In this sandbox curl, env-prefixed commands and `>` redirects are denied; Node scripts in _temp/scripts with top-level await need `.mts`.
- Chosen: querybatch (1,000 a request) names the due packages with no vulns; the others are queried whole as before; only when >1 package is due; 1 test; 676 central tests pass; $0 model spend. PR #277
- Outcome: a monorepo technology's OSV refresh costs ~1 request per 1,000 packages plus one per package with advisories

### 2026-11-10 · Docs page cache compressed every page at Brotli quality 11
- Outcome: a docs page's cache write costs ~10 ms, not ~0.5 s; fleet-wide gain to be read from the next ingest run's cpu_s and docs_ms

### 2026-11-03 · HTTP client closed the connection on every 304 and redirect
- Outcome: 304s and redirects reuse connections (~40% less time per 304 on Mintlify/posthog-style hosts); fleet share of 304s still unmeasured

### 2026-10-27 · Gateway packed-asset reads: one bucket read per hit, shared probes
- Outcome: packed status reads cost one bucket fetch per hit plus one probe per isolate; the remaining miss cost is the static 404 (rejected: skipping it moves pack policy into the Worker and breaks unpacked previews)
