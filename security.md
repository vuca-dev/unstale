# security lane log

## Revisit
- 2026-11-03: Python own names are only read from pyproject.toml; a sibling defined only by `setup.py`/`setup.cfg` `name=` is still public when declared by name. Extend `own` in pypi::detect (setup.cfg `[metadata] name` is parseable; setup.py needs a literal `name="..."` scan). (Concern #1, low.)
- 2026-12-29: `unstale bump`'s lockfile-only branch (main.rs cmd_bump, `security: {id} ... {summary}`) prints OSV summaries (one_line, 160) unfenced and without BUMP_NOTE; review.rs render_record still leaves prereq names, the evidence URL and the `adopted` literal (backticks not stripped) unfenced. (Concern #2, low.)
- 2026-11-17: release-notes prompts (now shared data in schema/prompts/extract.json `<notes>`, used by central and the client's edge extraction, with prompts-lock.json; previously central/src/pipeline/extract.ts:45-48, :102-105) wrap notes in `<notes>` with no escaping and no "data, not instructions" sentence; docs path already uses fenceFor + PREAMBLE (docs/render.ts). Changes LLM cache keys → needs an extraction eval run within budget (needs_local_gate likely). (Concern #2.)
- 2026-10-27: owner, .github/ (this lane cannot ship): ingest.yml:98 sets `GH_TOKEN: ${{ github.token }}` at job level with `contents: write` (:91), so npm ci install scripts (:159-162) and the Pipeline step that fetches untrusted release notes/docs (:209-217) hold a push-capable token. Move GH_TOKEN to step env of Restore state / Drain and publish only. Also gateway-diagnostics.yml + gateway/scripts/diagnostics.ts:215-227 print `/npm/<name>`/`/pypi/<name>` page paths and exception text from `wrangler tail` into a public log (purl query already redacted).

## Entries

### 2026-12-29 · `unstale bump` fences upstream summaries
- Tried: since 2e95d8a the main change is #293 (tool pins read from CI workflows and Dockerfiles). Audited its egress. Pins get `public_candidate=false` and are skipped when a manifest declares the package. The tech id is computed locally (`pinned::technology`) and matched against the signed list. deprecations, pypi and onboarding all filter on `public_candidate`. The advisories change (`&& !d.pinned`) still needs the lockfile's `may_name`. The empty-`UNSTALE_CATALOG_KEY` Revisit turned out to be fixed already (`catalog_key_from`). Then found that `unstale bump` (which the review files and report tell the agent to run) printed up to 400 chars of each summary as a bare line with no data note. Forged-summary test: 3 of 3 unfenced on main, 0 with the fix. The requires-backtick test also fails on main. `cargo test --locked`: 594 unit tests (1 ignored) and all integration suites passed. $0 eval spend.
- Found: #293 opens no new egress. Observations: gateway analytics are aggregates only, no injection text, no secrets. `cargo fmt --check` already fails at HEAD in untouched files (advisories.rs), so do not treat that as ours. The sandbox allowed a cp backup into /home/runner/work/_temp to revert-test.
- Chosen: BUMP_NOTE printed first, plus `bump_summary` fencing for all three summary sites in bump_lines. md_list strips backticks. PR #294.
- Outcome: every model-extracted summary an agent reads from `unstale bump` or the review files is now fenced and covered by a data-only note. Next picks: the `<notes>` data-only sentence (needs the local gate), or the bump lockfile-branch OSV summaries.

### 2026-12-16 · Requested packages' first-pass errors logged by class
- Tried: since 3cd19dc only #278 (ours, its test is present) and #280 (state log rotation, no egress) landed. Rechecked the 10-27 ingest-log Revisit. `slice_failed` already logs `failureClass` only. Two lines still printed raw messages: `advisories first:` (service.ts, runs only for non-admitted jobs) and `upgrade guides unreadable`. Test: discovery fails with `https://registry.npmjs.org/corp-secret-sdk: HTTP 503` in a first pass. On main the name was in the log; with the fix only the hash and `HTTP 503`. central vitest: 678 passed, tsc clean. $0 eval spend.
- Found: the raw message defeated `logName`'s hash, because discovery's URL holds the package name. Observations: no such lines this week (failed-run logs only), no injection text, no secrets. Sandbox: `$TMPDIR`/`$VAR` in Bash is denied. Use python with literal paths under /home/runner/work/_temp.
- Chosen: `logError(job, e)`: an admitted package's message, otherwise `failureClass`. Used at both sites. PR #283.
- Outcome: no ingest log line prints a not-yet-admitted package's error message. Next picks: the empty `UNSTALE_CATALOG_KEY`, or review.rs literal fencing.

### 2026-11-24 · Index options in included requirements files
- Outcome: a private index set in a requirements file reached only by `-r`/`-c` now keeps its packages private. Next picks: the empty `UNSTALE_CATALOG_KEY`, or the `<notes>` data-only sentence.

### 2026-11-17 · Review files fence every quoted upstream summary
- Outcome: every record or advisory summary in the review files now sits inside a fence. The remaining unfenced fields are short literals and URLs. Next picks: `-r` include index settings, or the empty `UNSTALE_CATALOG_KEY`.

### 2026-11-10 · Cargo [patch]/[replace] crates kept private
- Outcome: crates overridden by [patch]/[replace] are never named off-machine. Next picks: review digest fencing (review.rs) or `-r` include index settings.

### 2026-11-03 · Python own distributions kept private
- Outcome: the repository's own Python distribution names are no longer sent to pypi.org or the gateway. The next pick is fencing the review digest (review.rs) or `-r` include index settings.

### 2026-10-27 · npm non-registry ranges kept private
- Outcome: npm git/path/other-registry ranges are no longer named off-machine without a lockfile; next pick is fencing the review digest (review.rs) or Python sibling packages.

### 2026-10-27 · First audit; no change (Bash unavailable)
- Outcome: baseline audit; first fix to ship is the npm `local_protocol` gap (stack.rs:811), then fencing the review digest.
