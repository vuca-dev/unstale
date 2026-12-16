import { reconcileLinkedEvidence } from "../onboarding/source-quality.ts";
// fetch → change events → deterministic record upkeep → publish, per technology. Central makes no model calls:
// extraction, labels and matching run on the client, from the change events published here. The records already in
// the store stay published and are kept up to date by deterministic steps only (advisories named by id, type-stub
// deprecations, release lines, guide bounds).
import { recordNotesLocked } from "./events.ts";
import { advisoryStage, type AttachReport } from "./advisories.ts";
import { fetchGuides, fetchReleases, foreignGuides, guideBounds, indexGuideVersions } from "./fetch.ts";
import { withTechLock } from "./lock.ts";
import { buildIndex } from "./lines.ts";
import { mergeSplitRecords } from "./match.ts";
import { catalogDir } from "./paths.ts";
import { activeTerms, publishTechnology } from "./publish.ts";
import { drawSample, sampleCounts } from "./sample.ts";
import { boundGuideRecords, loadStore, relineGuideRecords, retractForeignGuideRecords, saveStore } from "./store.ts";
import { typeStubDeprecations } from "./type-stubs.ts";
import { TECHNOLOGIES, type Technology } from "./technologies.ts";
import { DEFAULT_HTTP, HttpClient } from "../collector/http.ts";
import { dailyPass, markDocsProcessed, recordPlanned } from "../docs/extract.ts";

export interface TechReport {
  technology: string;
  releases: number;
  fetchRequests: number;
  active: number;
  stubs: number;
  shards: number;
  catalogBytes: number;
  shardsWritten: number;
  sampleN: number;
  advisories?: AttachReport;
  /** The docs pass (when due this run) and the docs section notes recorded as change events. */
  docs?: { checked?: number; events?: Record<string, number>; notes: number; held: number };
}

export async function runTechnology(
  t: Technology,
  opts: { limit?: number; refresh?: boolean; offline?: boolean; publish?: boolean; sample?: boolean; guides?: boolean; advisories?: boolean; docs?: boolean },
): Promise<TechReport> {
  const fetched = await fetchReleases(t, { refresh: !!opts.refresh, offline: !!opts.offline });
  const releases = opts.limit ? fetched.notes.slice(0, opts.limit) : fetched.notes;
  console.log(`${t.id}: ${releases.length} releases (${fetched.stats.requests} list requests)`);
  // Change events (events.ts) for every note read: a client's own steps read them.
  await recordNotesLocked(t, "releases", fetched.notes);

  // The docs module's daily pass: when due, check the technology's docs pages and record change events. Off for a trial
  // (`limit`), offline, or opts.docs === false.
  const docsOn = opts.docs !== false && !opts.limit;
  const http = new HttpClient(DEFAULT_HTTP);
  const pass = docsOn && !opts.offline ? await dailyPass(t, { http, log: (s) => console.error(`${t.id} docs: ${s}`) }) : undefined;
  if (pass) console.log(`${t.id}: docs ${pass.checked} pages checked, events ${JSON.stringify(pass.events)}, ${pass.sections.publishable} versioned sections`);

  // Upgrade guides: recorded as change events like release notes (opts.guides === false skips them).
  const guides = opts.guides === false ? [] : await fetchGuides(t, fetched.notes, { refresh: !!opts.refresh, offline: !!opts.offline, http, ...(pass ? { checked: true } : {}) });
  if (opts.guides !== false) await recordNotesLocked(t, "guides", guides);
  if (guides.length) console.log(`${t.id}: ${guides.length} upgrade guide(s) (${guides.map((g) => `${g.url} @ ${g.snapshot.slice(7, 19)}`).join(", ")})`);
  // Versioned docs changes as section notes, recorded as change events (each docs event once).
  const docsNotes = docsOn ? await recordPlanned(t) : undefined;

  // From loading the store to publishing it, this process is the technology's only writer (lock.ts).
  return withTechLock(t.id, "pipeline", async () => {
    const store = loadStore(t.id);
    if (!opts.limit) reconcileLinkedEvidence(t, fetched.notes, store);
    // Release lines derived from the release index (lines.ts), before anything combines releases.
    if (!opts.limit) store.releaseIndex = buildIndex(fetched.notes);
    if (!opts.limit) {
      // Records cut from one release-note item (one per API it names, same quote, summary and labels) become one.
      const split = mergeSplitRecords(store);
      if (split.length) console.log(`${t.id}: ${split.length} records cut from the same release-note item merged`);
      // Deprecations the technology's type stubs state in their declarations (no release notes say them).
      const typed = await typeStubDeprecations(t, store, { refresh: !!opts.refresh, offline: !!opts.offline });
      if (typed.length) console.log(`${t.id}: ${typed.length} deprecations from its type stubs' declarations`);
      // Guides for a version the technology never published (a sibling's line): their records move to the release that
      // shipped with it, or lose that release, before bounds are given (the registry was read by fetchGuides: cached).
      const moved = opts.guides === false ? new Map() : await indexGuideVersions(t, { offline: !!opts.offline });
      const relined = relineGuideRecords(store, moved);
      if (relined.moved || relined.dropped || relined.retracted.length)
        console.log(`${t.id}: records read from a guide for a version it never published: ${relined.moved} moved to the release that shipped with it, ${relined.dropped} lost that release, ${relined.retracted.length} retracted`);
      const bounded = boundGuideRecords(store, guideBounds(t, fetched.notes, moved));
      if (bounded) console.log(`${t.id}: ${bounded} records from a moving upgrade guide given a release bound`);
      const foreign = retractForeignGuideRecords(store, foreignGuides(t));
      if (foreign.length) console.log(`${t.id}: ${foreign.length} records read only from another technology's upgrade guide retracted`);
    }
    saveStore(store);
    // Docs events extracted in earlier runs are not planned again: their ledger marks them.
    if (docsOn) markDocsProcessed(t.id);
    // Security advisories (OSV): attached by id to the records that name them, else published as records of their own.
    let advisoryReport: AttachReport | undefined;
    if (opts.advisories !== false && !opts.limit) {
      advisoryReport = await advisoryStage(t, store, fetched.notes, { refresh: !!opts.refresh, offline: !!opts.offline });
      saveStore(store);
    }
    const recs = Object.values(store.records);
    const report: TechReport = {
      technology: t.id,
      releases: releases.length,
      fetchRequests: fetched.stats.requests,
      active: recs.filter((r) => r.status === "active").length,
      stubs: recs.filter((r) => r.status !== "active").length,
      shards: 0,
      catalogBytes: 0,
      shardsWritten: 0,
      sampleN: 0,
      ...(advisoryReport ? { advisories: advisoryReport } : {}),
      ...(docsNotes ? { docs: { ...(pass ? { checked: pass.checked, events: pass.events } : {}), ...docsNotes } } : {}),
    };
    // The rarity sample is drawn only on request (the catalog ships with the edge's fallback rarity, since no selection
    // rule beat it); a sample in the store (`sample.json`) is still counted and published.
    if (opts.sample === true) await drawSample(t, store);
    if (opts.publish !== false) {
      const sample = sampleCounts(t.id, activeTerms(store));
      report.sampleN = sample?.n ?? 0;
      const p = publishTechnology(store, fetched.checked, catalogDir(), sample);
      report.shards = p.index.shards.length;
      report.catalogBytes = p.bytes;
      report.shardsWritten = p.written;
    }
    return report;
  });
}

export function technologies(filter?: string): Technology[] {
  if (!filter) return Object.values(TECHNOLOGIES);
  const t = TECHNOLOGIES[filter];
  if (!t) throw new Error(`unknown technology ${filter}; known: ${Object.keys(TECHNOLOGIES).join(", ")}`);
  return [t];
}
