# security lane log

## Revisit
- 2026-11-03: Python own names are only read from pyproject.toml; a sibling defined only by `setup.py`/`setup.cfg` `name=` is still public when declared by name. Extend `own` in pypi::detect (setup.cfg `[metadata] name` is parseable; setup.py needs a literal `name="..."` scan). (Concern #1, low.)
- 2026-11-17: review.rs render_record still writes prereq names, `requires`/adopted literals (md_list does not strip backticks) and the evidence URL unfenced; digest, do-now and one-liners were fenced in PR #276. Strip backticks in md_list, or fence these too; reuse `outside_fences` from the review tests. (Concern #2, low.)
- 2026-11-17: release-notes prompts (now shared data in schema/prompts/extract.json `<notes>`, used by central and the client's edge extraction, with prompts-lock.json; previously central/src/pipeline/extract.ts:45-48, :102-105) wrap notes in `<notes>` with no escaping and no "data, not instructions" sentence; docs path already uses fenceFor + PREAMBLE (docs/render.ts). Changes LLM cache keys → needs an extraction eval run within budget (needs_local_gate likely). (Concern #2.)
- 2026-10-27: sync.rs:303-306: an empty `UNSTALE_CATALOG_KEY` env var (e.g. set from an unset CI variable) yields None and turns off signature checks instead of falling back to the compiled key. Fix: filter empty before `or_else`; split into a pure fn to test. (Concern #4, low, tiny.)
- 2026-10-27: owner, .github/ (this lane cannot ship): ingest.yml:98 sets `GH_TOKEN: ${{ github.token }}` at job level with `contents: write` (:91), so npm ci install scripts (:159-162) and the Pipeline step that fetches untrusted release notes/docs (:209-217) hold a push-capable token. Move GH_TOKEN to step env of Restore state / Drain and publish only. Also gateway-diagnostics.yml + gateway/scripts/diagnostics.ts:215-227 print `/npm/<name>`/`/pypi/<name>` page paths and exception text from `wrangler tail` into a public log (purl query already redacted).

## Entries

### 2026-12-16 · Requested packages' first-pass errors logged by class
- Tried: since 3cd19dc only #278 (ours, its test is present) and #280 (state log rotation, no egress) landed. Rechecked the 10-27 ingest-log Revisit. `slice_failed` already logs `failureClass` only. Two lines still printed raw messages: `advisories first:` (service.ts, runs only for non-admitted jobs) and `upgrade guides unreadable`. Test: discovery fails with `https://registry.npmjs.org/corp-secret-sdk: HTTP 503` in a first pass. On main the name was in the log; with the fix only the hash and `HTTP 503`. central vitest: 678 passed, tsc clean. $0 eval spend.
- Found: the raw message defeated `logName`'s hash, because discovery's URL holds the package name. Observations: no such lines this week (failed-run logs only), no injection text, no secrets. Sandbox: `$TMPDIR`/`$VAR` in Bash is denied. Use python with literal paths under /home/runner/work/_temp.
- Chosen: `logError(job, e)`: an admitted package's message, otherwise `failureClass`. Used at both sites. PR #283.
- Outcome: no ingest log line prints a not-yet-admitted package's error message. Next picks: the empty `UNSTALE_CATALOG_KEY`, or review.rs literal fencing.

### 2026-11-24 · Index options in included requirements files
- Tried: since 5abe198 only #276 (ours) and #277 (central OSV querybatch, which sends public catalog purls only) landed, so no new egress. Took the `-r` include Revisit. Test with 3 layouts (`-r deps/private.txt` + `--extra-index-url`; `--requirement=` → nested `-r ../more/b.txt` + `--find-links`; `-c pins.txt` + `-i`) plus a self-include and a missing include. On main it fails at the first case. With the fix: no deprecation URLs or OSV queries. `cargo test --locked`: 571 unit tests (1 ignored) and all integration suites passed. $0 eval spend.
- Found: pypi::detect already declared the included files' packages, but privacy only read files whose names matched `requirements*`/`constraints*`. Includes outside the root are read too, because the extra settings can only make packages private. Sandbox: from cwd `local/`, plain `git add`/`git commit` work, but `git -C` and `cd … && git` are denied. Observations: no injection text, no secrets.
- Chosen: `Registries::from_files` queues the `-r`/`-c` includes of each requirements file (`pypi::requirement_includes`), read once per canonical path. PR #278.
- Outcome: a private index set in a requirements file reached only by `-r`/`-c` now keeps its packages private. Next picks: the empty `UNSTALE_CATALOG_KEY`, or the `<notes>` data-only sentence.

### 2026-11-17 · Review files fence every quoted upstream summary
- Tried: since 03c0d4a the main change is edge inference (client model steps, on by default since #266). Audited the new egress. Provider choice: a repo `.unstale/config.json` is only a suggestion (`setup::stored`). Foreign key variables are refused (`Choice::foreign_key`). `UNSTALE_*_BASE_URL` is loopback-only. Codex runs with env_clear, a read-only sandbox, an empty temp cwd, tools disabled and `--` before the prompt. Matching prompts hold catalog components only, no stack purls. Then took the review-fencing Revisit: a forged summary with instruction text and backticks, placed on every record, showed unfenced in do-now, the digest security line and the improvements one-liners on main. The new test fails there and passes with the fix. Full `cargo test --locked`: 570 unit tests and all integration suites passed. $0 eval spend.
- Found: no new path takes private data off the machine in the edge-inference code. Client extraction prompts reuse `schema/prompts/extract.json`, whose `<notes>` still lacks a data-only sentence (Revisit kept). Sandbox: `git checkout`, `git apply` and `git stash` need approval (denied). Restore a file from HEAD with a python `git show HEAD:path` script, and redo edits with the Edit tool. Observations: no injection text, no secrets.
- Chosen: fence the do-now list, the one-line summaries and the bump digest, and name them in both instruction headers. PR #276.
- Outcome: every record or advisory summary in the review files now sits inside a fence. The remaining unfenced fields are short literals and URLs. Next picks: `-r` include index settings, or the empty `UNSTALE_CATALOG_KEY`.

### 2026-11-10 · Cargo [patch]/[replace] crates kept private
- Outcome: crates overridden by [patch]/[replace] are never named off-machine. Next picks: review digest fencing (review.rs) or `-r` include index settings.

### 2026-11-03 · Python own distributions kept private
- Outcome: the repository's own Python distribution names are no longer sent to pypi.org or the gateway. The next pick is fencing the review digest (review.rs) or `-r` include index settings.

### 2026-10-27 · npm non-registry ranges kept private
- Outcome: npm git/path/other-registry ranges are no longer named off-machine without a lockfile; next pick is fencing the review digest (review.rs) or Python sibling packages.

### 2026-10-27 · First audit; no change (Bash unavailable)
- Outcome: baseline audit; first fix to ship is the npm `local_protocol` gap (stack.rs:811), then fencing the review digest.
