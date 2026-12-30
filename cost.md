# cost agent log

## Revisit
- 2026-12-30: read the `slice_failed` lines with `"error":"stopped"` (field `stage` from PR #296). If stops still happen after the word-diff bound and the stage is "Monitoring official docs" or "Checking the official documentation", bound the line-level diffs (`lineDiff`, `sectionDiff`, block `diffArrays`; 0.6-0.9 s at 2,000 rewritten lines, ~25x that at 10k) with a "whole page replaced" fallback, or move docs diffs off the event loop. If the stage is "Checking security advisories", look at `advisories.ts` whole-store scans (`itemAtQuote`, `findTwins`). Stalled cycles were 27-32% of drain wall time on 2026-12-29
- 2026-11-25: the client's choice prompt (`schema/prompts/choice.json`) puts `%STATE%` before the static questions, so ~1,550 of ~1,630 label input tokens can't be prefix-cached; it is worth doing only alongside another labels prompt change that already needs the eval and gate (it saves under $0.01 per user technology-year, and the new prompt hash re-asks pending labels once). The ledger has no per-day or dollar view (`Ledger::by_day` is unused), so users' spend can't be measured from here
- 2026-10-27: backported note items (Electron's "Also in N" lines) go through extract, label and match once per release line: Electron monitoring was 904 labelling + 866 matching Jev calls in 4 of 25 runs (6% of 29,299 Jev calls, about $0.15); Electron was not in any of 30 runs' top 10 rows on 2026-11-04
- 2026-10-27: labelling's 8 questions are 6.4 KB of each Jev request (about 75% of its ~2,100 input tokens); trimming is a prompt change (eval + gate) for at most ~$5/month at $0.042/M (now ~$3/month: labelling input 13.3M tokens in 3 days). Since #285 (2026-12-16) labels run on the client, so this is users' spend; still needs eval + gate

## Entries

### 2026-12-30 · Central makes no model calls; drain cycles stall on synchronous CPU work
- Tried: read #285 (central has made no model calls since 2026-12-16: the Usage step now reports only the old ledger, hosted spend is $0). Checked gateway analytics (140,518 Worker requests in 7 days, ~20k/day of 100k; no DO storage rows) and the client's agent-context output (one session line, 80-130 chars, capped at 600: no lever). Parsed the cycle lines of ingest runs 52639899280 and 52574506356. Benchmarked the docs diff helpers on a synthetic reference page rewritten throughout.
- Found:
  - Cycles are designed to last 1,200 s, yet ran 1,406-3,083 s. Stalled cycles start 7-10 slices with 6 of 6 slots held, and `cpu_s` is about equal to wall time. The gateway calls also log timeouts in those cycles. That points to a blocked event loop. Overrun was 27-32% of drain wall time.
  - Slices stopped at 40 minutes: claude-agent-sdk (36 failures), anthropic (100), firebase-tools (80), @msagl/* (25), typer, langchain-core, @tabler/icons.
  - The unbounded word diff (`markWords`/`editKind`) took 10.7 s / 4.5 s at 1,000 lines and 52 s / 19 s at 2,000 lines; the line diffs took 0.15-0.9 s.
  - The state asset (draft release) returns 403 to the read token, so the stage of the stopped slices is unknown.
  - The ~100 jobs failing 100-326 times each fail in under a second (qa lane).
- Chosen: jsdiff `maxEditLength` 2,000 on `wordDiff` (both functions then take about 0.37 s). Past the bound a run keeps its `-`/`+` lines and `editKind` returns substantive (recall can't fall). The stopped `slice_failed` line now carries its stage. 680 tests pass, $0 eval spend, needs_local_gate (docs replay). PR #296
- Outcome: as of 2026-12-30 central's cost is runner time, not model dollars; synchronous docs word diffs were bounded, and the stopped-slice stage log tells whether the stalls (27-32% of drain time) are gone

### 2026-12-13 · Breaker for extraction-provider account refusals (re-derived from the lost Dec 2-9 change)
- Tried: read `extractLlm`/`postChat` (`central/src/pipeline/llm.ts`), the Jev breaker (`classify/adapter.ts`), the onboarding slice path (`service.ts` launch/work, `synthesis.ts`) and the budgets (`budget.ts`, `onboarding/limits.ts`). Counted refusals in ingest run 49119279972 (2026-12-13, 1.5 h).
- Found: the gateway still answers HTTP 402 to every extraction call (since 2026-11-19). The run made 1,284 refused calls, each logged with a 300-char body. Refresh slices: 461 started / 456 failed and 314 / 312. Pipeline step: 30 failed, 998 cached, 0 priced calls. `postChat` doesn't retry a 402 and refusals aren't billed, so the waste is ~9k requests/day (~7 runs/day) plus logs, $0. Extraction had no breaker (Jev's trips after 10). Bigger side effect: phantom budget/quarter charges and aborted slices (see Revisit).
- Chosen: after 3 consecutive 401/402, `extractLlm` skips the provider for 10 min, then probes; success resets. 403/other 4xx are not counted. `llm.refused` stat plus one `vercel-refused` usage event. 679 tests pass, $0 eval spend. PR #281
- Outcome: extraction stops hammering a refusing provider (~1,300 → ~15 requests per run during an outage); refusals don't cost dollars, so it is a request/log/observability saving

### 2026-11-25 · Spend rose to ~$2.5/day, then both model providers answered HTTP 402
- Outcome: as of 2026-11-25 hosted model spend is $0/day because Jev (since 11-14, intermittently) and the gateway (since 11-19) answer HTTP 402; before that, onboarding drove ~$2.5/day with no technology above 3%

### 2026-11-11 · Ten-day survey: spend fell again, no lever
- Outcome: as of 2026-11-11 the hosted model spend is ~$0.34/day (~$10/month), split evenly between Jev and gateway. The next cost question is users' own model spend once client inference ships.

### 2026-11-04 · Per-stage split: spend is too small and too spread for any lever
- Outcome: as of 2026-11-04 model spend is ~$0.55/day split evenly between Jev and gateway, with no technology or stage dominating; free tiers have >10x headroom

### 2026-10-28 · Extraction spend had no stage or source
- Outcome: from PR #178, `provider-usage vercel` ranks extraction spend by stage (extraction, terms, labelling/matching fallback) and source; read it before choosing an extraction lever

### 2026-10-27 · Spend survey: no lever clears the bar
- Outcome: live model spend is ~$2.5/day (~$76/month), roughly half Jev and half flex extraction; next lead needs per-technology extraction attribution
