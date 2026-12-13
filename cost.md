# cost agent log

## Revisit
- 2026-12-13: while the extraction provider refuses (HTTP 402 since 2026-11-19), every onboarding/refresh slice charges its first note's tokens to the period budget (`DailyBudget.spend`) and `job.quarter.tokens` before `synthesize` throws. Nothing is refunded, and the throw skips that slice's advisories stage, publish and docs pass. Jobs had 36-81 consecutive failures (backoff up to 6 h), and cycles charged ~1.44M phantom tokens in one run, so Q4 caps (50k) are likely spent by refusals: after recovery those technologies go check-only/tier 2 until 2027-01-01. Fix candidates: refund on failure, or run check-only slices while `providerRefused()`, guarding against a requeue loop. A qa/scheduling change; needs the gate's coverage view
- 2026-11-25: once Jev and the gateway accept calls again, read one week of Usage: the deferred extraction backlog (2,000-3,300 failed calls a day since 11-19) is paid then; if spend stays above ~$2/day, re-rank labelling's question trim and the label call as a cached second turn (labelling was ~37% of the 11-11..18 spend: Jev $5.26 + fallback ~$2.3)
- 2026-11-25: the client's choice prompt (`schema/prompts/choice.json`) puts `%STATE%` before the static questions, so ~1,550 of ~1,630 label input tokens can't be prefix-cached; it is worth doing only alongside another labels prompt change that already needs the eval and gate (it saves under $0.01 per user technology-year, and the new prompt hash re-asks pending labels once). The ledger has no per-day or dollar view (`Ledger::by_day` is unused), so users' spend can't be measured from here
- 2026-11-25: an ingest run whose model calls all fail (HTTP 402) still succeeds and logs ~150 bare `jev-disabled` strings; collapsing `usage` events to counts with the last reason would make an outage visible in one line (observability, no dollar saving)
- 2026-11-04: the 332 gateway calls a week logged with stage `unknown` (12% of calls, ~4% of gateway dollars) are advisory-apis (`advisory-apis.ts` calls `extractLlm` without attribution); attribute them only alongside another change there
- 2026-10-27: backported note items (Electron's "Also in N" lines) go through extract, label and match once per release line: Electron monitoring was 904 labelling + 866 matching Jev calls in 4 of 25 runs (6% of 29,299 Jev calls, about $0.15); Electron was not in any of 30 runs' top 10 rows on 2026-11-04
- 2026-10-27: labelling's 8 questions are 6.4 KB of each Jev request (about 75% of its ~2,100 input tokens); trimming is a prompt change (eval + gate) for at most ~$5/month at $0.042/M (now ~$3/month: labelling input 13.3M tokens in 3 days)

## Entries

### 2026-12-13 · Breaker for extraction-provider account refusals (re-derived from the lost Dec 2-9 change)
- Tried: read `extractLlm`/`postChat` (`central/src/pipeline/llm.ts`), the Jev breaker (`classify/adapter.ts`), the onboarding slice path (`service.ts` launch/work, `synthesis.ts`) and the budgets (`budget.ts`, `onboarding/limits.ts`). Counted refusals in ingest run 49119279972 (2026-12-13, 1.5 h).
- Found: the gateway still answers HTTP 402 to every extraction call (since 2026-11-19). The run made 1,284 refused calls, each logged with a 300-char body. Refresh slices: 461 started / 456 failed and 314 / 312. Pipeline step: 30 failed, 998 cached, 0 priced calls. `postChat` doesn't retry a 402 and refusals aren't billed, so the waste is ~9k requests/day (~7 runs/day) plus logs, $0. Extraction had no breaker (Jev's trips after 10). Bigger side effect: phantom budget/quarter charges and aborted slices (see Revisit).
- Chosen: after 3 consecutive 401/402, `extractLlm` skips the provider for 10 min, then probes; success resets. 403/other 4xx are not counted. `llm.refused` stat plus one `vercel-refused` usage event. 679 tests pass, $0 eval spend. PR #281
- Outcome: extraction stops hammering a refusing provider (~1,300 → ~15 requests per run during an outage); refusals don't cost dollars, so it is a request/log/observability saving

### 2026-11-25 · Spend rose to ~$2.5/day, then both model providers answered HTTP 402
- Tried: parsed the Usage step (`jev-usage`, `provider-usage vercel`) of all 140 successful/failed ingest runs 2026-11-11..25 (script over `gh api .../jobs/<id>/logs`, 6 parallel), plus `usage` by_phase (22.5 days), gateway analytics (7 days), the fallback path in `classify/adapter.ts`, and the client's model steps (`local/cli/src/pipeline`, `inference/`).
- Found: 2026-11-11..18 cost $20.49 (Jev $8.07, gateway $12.42; ~$2.5/day, 7x the 11-01..11 rate): an onboarding wave (onboarded 168 -> 1,156, $0.016 each), spread wide (largest technology litellm ~$0.64, 3%). Jev answered HTTP 402 from 2026-11-14 ~18:00 to 11-17 and again from 11-19; each cycle probes it 10 times, then the gpt-6-luna fallback labelled (16,367 labelling + 10,242 matching calls, ~1.6x Jev's cost per call, ~$0.8 extra). Those answers are cached under the `chat` classifier (uncalibrated) and are not re-asked when Jev returns (qa question). From 2026-11-19 the gateway also answers HTTP 402 (`insufficient_funds`) to every extraction call, 2,000-3,300 a day: zero priced calls since, and extraction is deferred (`synthesis.ts` schedules a retry), so the backlog is paid when access returns. Ingest runs still report success. The eval key got HTTP 401 from `GET /v1/credits`, so no model eval ran ($0 spent). Worker ~150-250 requests/hour (~5k/day of 100k); DO storage no rows. Client (edge inference on since #266): labels put `%STATE%` before the static questions (~1,550 of ~1,630 input tokens), which defeats prefix caching, but labels are $0.014 of ~$0.05 per technology-year per user, so a reorder saves under $0.01 and needs a label eval plus the gate.
- Chosen: none: spend is $0 while both providers refuse calls, nothing dominated the wave, and the remaining levers are prompt changes that can't be evaluated here
- Outcome: as of 2026-11-25 hosted model spend is $0/day because Jev (since 11-14, intermittently) and the gateway (since 11-19) answer HTTP 402; before that, onboarding drove ~$2.5/day with no technology above 3%

### 2026-11-11 · Ten-day survey: spend fell again, no lever
- Outcome: as of 2026-11-11 the hosted model spend is ~$0.34/day (~$10/month), split evenly between Jev and gateway. The next cost question is users' own model spend once client inference ships.

### 2026-11-04 · Per-stage split: spend is too small and too spread for any lever
- Outcome: as of 2026-11-04 model spend is ~$0.55/day split evenly between Jev and gateway, with no technology or stage dominating; free tiers have >10x headroom

### 2026-10-28 · Extraction spend had no stage or source
- Outcome: from PR #178, `provider-usage vercel` ranks extraction spend by stage (extraction, terms, labelling/matching fallback) and source; read it before choosing an extraction lever

### 2026-10-27 · Spend survey: no lever clears the bar
- Outcome: live model spend is ~$2.5/day (~$76/month), roughly half Jev and half flex extraction; next lead needs per-technology extraction attribution
