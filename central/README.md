# central

The central pipeline: the **collector**, which checks upstream docs, feeds and pricing pages and reports what changed, and the **catalog pipeline**, which publishes official release notes, docs changes and upgrade guides as signed change events. Central makes no model calls: extraction, labels and matching run on the client, on the user's own key or plan. The records already in the catalog stay published and are kept up to date by deterministic steps only (advisories named by id, type-stub deprecations, release lines).

```sh
npm install
npm test                      # unit and local-server tests
npm run typecheck
npm run collect -- test/fixtures/live-sources.json --store .store   # check 103 live sources
npm run replay:node           # acceptance test (needs the Slice 2 corpus in ~/Library/Caches/ati-slice2)
```

## Catalog pipeline

```sh
npm run pipeline                         # fetch → change events → deterministic upkeep → publish, all technologies
npm run pipeline -- --tech next --limit 3   # smoke run: one technology, its 3 oldest releases in the window
npm run pipeline -- --refresh            # re-list GitHub releases even inside the 12-hour freshness window
npm run catalog -- show <id>
npm run catalog -- correct <id> change_type=removal replaces=a,b [--claim] [--note text]
npm run catalog -- merge <from-id> <into-id>
npm run catalog -- retract <id> [--note text]
npm run catalog -- publish [--tech next]
npm run catalog -- dedupe [--tech next | --all]   # merge records cut from one release-note item
npm run catalog -- type-stubs [--tech next | --all]   # backfill deprecations from the type stubs' declarations
npm run catalog -- usage                 # model calls and tokens in the usage log (from before inference moved to the client)
npm run catalog -- prune [--dry-run]     # delete shards no index has referenced for 7 days (history in catalog/history/)
npm run catalog -- export <dir>          # prune, then a static copy of v1/ (with components, .nojekyll) for GitHub Pages
```

State and caches live in `../.store/central/` (override the root with `UNSTALE_STORE`); the catalog is written to
`../.store/catalog/v1/` (root, per-technology index, content-addressed shards). A rerun with nothing new upstream
writes byte-identical files.

The model modules (`extract.ts`, `llm.ts`, `classify/adapter.ts`, `advisory-apis.ts`) stay as the reference the evals
and the client port's fixtures run against; no central entry point loads them (`test/no-model-calls.test.ts`).

| File | Role |
|---|---|
| `src/pipeline/fetch.ts` | Stable GitHub releases since 2025-10-15 (`GITHUB_TOKEN`, else `gh auth token`), stored raw with a `sha256:` snapshot; a body that only links its notes is read through the link once; a package with no GitHub release is read from its changelog file |
| `src/pipeline/changelog.ts` | Changelog sections per version (ATX and setext headings), pointer-body detection, publisher-site pages |
| `src/pipeline/notes.ts` | Note text with no model call: chunks, content-free notes, quote location |
| `src/pipeline/extract.ts`, `llm.ts` | Reference extraction and free-text labels (evals and client port fixtures only) |
| `src/pipeline/usage.ts` | The usage log by phase: each line carries `phase` (onboarding, monitoring, other; set per job in util.ts `withUsagePhase`), totals and dollars (reported, else estimated from `eval/select/prices.json`) per phase and provider, onboarded and monitored technologies, monitoring per technology-year |
| `src/pipeline/classify/adapter.ts` | Reference classifier adapter (evals only); the question and answer types are in `classify/questions.ts` |
| `src/pipeline/packs.ts` | The content-hash caches (classifier, model, registry, the day's docs pages) as append-only pack files, a few thousand instead of one file per entry |
| `src/pipeline/classify/labels.ts`, `vocab.ts`, `thresholds.ts` | change_type, surface, breaking and benefit questions; thresholds |
| `src/pipeline/prompts.ts`, `../schema/prompts/*.json` | Every model-facing text (prompts, response schema, label questions, rubrics, judge rules) and the thresholds as versioned data, read by central and the client alike; `test/prompt-snapshot.test.ts` holds the request bytes and cache keys they produce |
| `src/pipeline/type-stubs.ts` | Deprecations a technology's type stubs (`@types/<pkg>`) state as `@deprecated` in their published declarations, diffed per release line, as records released in the stub; registry and tarball reads, no model call |
| `src/pipeline/advisory-apis.ts` | Reference: each advisory's affected APIs from its text (evals only); the APIs already stored stay published |
| `src/pipeline/match.ts`, `store.ts` | Id minting, revision and label counters, merge and retraction |
| `src/pipeline/publish.ts` | Shards per technology and release line, index, root; every line validated by the generated Zod |
| `src/pipeline/prune.ts` | Shard history (`catalog/history/<tech>.json`, outside `v1/`) and the 7-day grace-period prune |
| `src/pipeline/export.ts` | Static export: verified copy of `v1/` with the served `components`, built aside and swapped in |
| `src/state/` | Store snapshots for the ingest workflow: content-addressed members in segments, incremental saves, a technology's docs store and files restored on first use (`npm run state -- restore\|save\|serve\|hydrate\|caches\|stats`) |

## Operator environment

Every variable is optional; the defaults suit a developer machine.

| Variable | Default | What it does |
|---|---|---|
| `UNSTALE_STORE` | `<repo>/.store` | Root of the central state (`central/`) and the published catalog (`catalog/`) |
| `UNSTALE_CENTRAL_DIR` | `$UNSTALE_STORE/central` | Central state and caches alone (a rebuild into a side store) |
| `UNSTALE_CATALOG_DIR` | `$UNSTALE_STORE/catalog` | The published catalog alone |
| `UNSTALE_NOTICE` | `central/notice.json` | Optional notice for when every user must do something by a date: `{"id", "until": "YYYY-MM-DD", "text"}`, where `text` says what and `until` is the date. Clients print it at most once a day until that day; anything a user would not act on does not belong here. Publishing and `drain` copy it into `v1/root.json` (signed), beside `latest_client` (from `local/cli/Cargo.toml`); absent, the root carries no notice |
| `UNSTALE_HOST` | `127.0.0.1` | `serve`: listen address (`0.0.0.0` in a container) |
| `UNSTALE_PORT` | `47831` | `serve`: listen port |
| `GITHUB_TOKEN` | output of `gh auth token` | GitHub API token for release lists, docs resolution, admission signals and the sample |
| `UNSTALE_RATE_PER_HOUR` | `250` | `serve`: new technologies one client address may register per hour (a known one is never refused) |
| `UNSTALE_VOTES_PER_HOUR` | `1000` | `serve`: votes (requests for a known technology) one client address may cast per hour, a bucket apart from new technologies; over it a vote is not counted |
| `UNSTALE_RUNS_PER_DAY` | unset (no cap) | Coverage job runs (first analysis, retries, refreshes) started per UTC day; `0` starts none; there is no count of new technologies |
| `UNSTALE_TRUST_PROXY` | `0` | `serve`: number of proxies in front whose `X-Forwarded-For` entry is trusted (`true` = 1); 0 uses the socket address |
| `UNSTALE_NO_ADVISORIES` | unset | `1` skips the advisories stage of each slice, and the first pass below |
| `UNSTALE_ADVISORIES_FIRST` | `2` | `drain`: token-free first passes at once, beside the job slots: a waiting new technology's advisories (OSV, resolved against its release list) are published before its first slice, and it keeps its place in the queue; `0` turns them off |
| `UNSTALE_LOCK_TIMEOUT_MS` | `1200000` (20 minutes) | How long a writer waits for a technology's lock before failing |
| `UNSTALE_PROMPTS_DIR` | `<repo>/schema/prompts` | The shared prompt data (`src/pipeline/prompts.ts`); the image keeps it at the default place |
| `UNSTALE_BIN` | `<repo>/local/target/release/unstale` | Client binary used for `count-terms` by the rarity sample |
| `UNSTALE_GATEWAY_URL`, `UNSTALE_GATEWAY_TOKEN` | unset | `drain`: the gateway whose held registrations are pulled and acknowledged; unset, only the saved queue is worked |
| `UNSTALE_STATE_REMOTE` | unset | `state`: where snapshots live, `github:<owner>/<repo>#<release id>` (with `GH_TOKEN`) or `dir:<path>` |
| `UNSTALE_STATE_SOCKET` | unset | The state server's socket: a store restored from a snapshot restores a technology's docs store and files through it on first use |

## Deploy

```sh
docker build -f central/Dockerfile -t unstale-central .
docker run -d -p 47831:47831 -v unstale-store:/data -e GITHUB_TOKEN unstale-central
```

Node 24 runs `src/` directly (type stripping), so there is no build step. The image runs as `node` (uid 1000) with
`UNSTALE_STORE=/data` on a volume and `UNSTALE_HOST=0.0.0.0`; the healthcheck calls `GET /health`. Coverage jobs
need `GITHUB_TOKEN`; serving the catalog needs no secrets.

Without an always-on host, coverage runs in batches (`.github/workflows/ingest.yml`): `npm run drain -- [--minutes
240] [--taken <file>]` pulls the gateway's registrations, works the queue until nothing more can start or the
deadline passes, and writes each job's status for `catalog export`; `npm run drain -- ack <file>` acknowledges them
after the deploy. The gateway (`gateway/`) is the public address in that setup.

## How a check works

1. Fetch with pinned headers (`Accept` per format), a conditional request when a snapshot exists, and per-host and global concurrency limits. Redirects are followed manually and every hop is checked against private and reserved addresses.
2. Skip if the raw bytes match the last run and the watch config is unchanged.
3. Extract text by format: HTML to Markdown (content selector or `main`, chrome removed), Markdown and plain text as-is, JSON with sorted keys, feeds as one block per item, and sitemaps as sorted URLs. A response in the wrong format is a failure, not a change.
4. Normalize (per-watch drop and replace rules; canonical Markdown for generated copies), store content-addressed, and diff against the previous snapshot.

Outcomes: `first_seen`, `not_modified`, `unchanged`, `changed` (with the line diff, flagged when it reverts to an earlier snapshot), `rebaseline` (watch config changed), or `failed` with a closed failure kind. A failure keeps the last good snapshot.

`discover.ts` finds a docs page's Markdown copy and accepts it only if it covers at least 90% of the page's content words. `template.ts` groups identical diffs on several pages of one host into one template event.

## Layout

| File | Role |
|---|---|
| `src/collector/schema.ts` | Watch specs, outcomes and state (Zod) |
| `src/collector/http.ts`, `url-safety.ts`, `decode.ts` | Fetching |
| `src/collector/extract.ts`, `normalize.ts`, `diff.ts` | Text and comparison |
| `src/collector/store.ts` | Snapshot and state store (filesystem; interface for object storage) |
| `src/collector/collector.ts` | The check loop and worker pool |
| `src/collector/discover.ts`, `template.ts` | Markdown copy discovery; template events |
| `scripts/` | Replay acceptance, scale test, discovery and archive analysis |
