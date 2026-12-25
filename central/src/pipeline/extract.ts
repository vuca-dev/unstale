// Extraction and free-text labelling on the configured model (llm.ts). Prompts ported from ~/ati-slice2/harness/dm_ident.py (NEW: subject,
// subject_kind, facet) and ~/ati-slice0/harness/fw_spike.py (PROMPT, LABEL_PROMPT_V2). Extraction's own `breaking`
// is not asked: it is set by the classifier.
// The extraction model's output schemas are hand-written Zod.
import { z } from "zod";
import { extractCached, extractLlm, extractTruncated, parseJson } from "./llm.ts";
import type { GuideNote, ReleaseNote } from "./fetch.ts";
import type { Technology } from "./technologies.ts";
import { applyEdits, extractText, fill } from "./prompts.ts";
import { oneLine, releaseLine } from "./util.ts";
import { markViews, PREAMBLE_MARKED, unmarkQuote } from "../docs/render.ts";
import { chunk, contentFree, locate, MAX_CHUNK, MIN_SPLIT, releaseBoilerplate, splitChunk, type DocsNote } from "./notes.ts";
// The note-text helpers live in notes.ts (no model call there); re-exported for the evals and the client port fixtures.
export { chunk, contentFree, locate, MAX_CHUNK, MIN_SPLIT, releaseBoilerplate, splitChunk, type DocsNote };


// The prompts and their variants are data (schema/prompts/extract.json, read by prompts.ts).
export const EXTRACT_PROMPT = extractText.extract;

// The meaning of `requires`: applies only to projects that already use X. At the edge a record whose `requires` matches
// nothing in the repository goes to the end of the review, so a value the change has the project add (the opposite of a
// precondition) demotes a required migration (eval/rank/RESULTS.md). Its rule is the label prompt's paragraph on it.
export const LABEL_PROMPT = extractText.label;
const requiresAt = LABEL_PROMPT.indexOf('"requires" (usually [])');
export const REQUIRES_RULE = LABEL_PROMPT.slice(requiresAt, LABEL_PROMPT.indexOf("\n\n", requiresAt));

// One call per chunk (UNSTALE_EXTRACT_STRUCTURE=one-call; default: two calls): EXTRACT_PROMPT with LABEL_PROMPT's five
// fields and their rules folded into each record, so the notes are read once.
export const ONE_CALL_PROMPT = applyEdits(EXTRACT_PROMPT, extractText.variants.one_call, "variants.one_call");

// One call, records first (UNSTALE_EXTRACT_STRUCTURE=one-call-schema): one JSON object {records, labels} under a strict
// response schema; every record is listed before any label is written, and labels name their record by id, so the
// labels restate nothing.
export const SCHEMA_PROMPT = applyEdits(EXTRACT_PROMPT, extractText.variants.one_call_schema, "variants.one_call_schema");

/** The strict response schema (OpenAI `response_format: json_schema`) for SCHEMA_PROMPT. */
export const SCHEMA_RESPONSE_FORMAT = extractText.one_call_schema_response_format;

/** A records-first answer: each record with the labels that name its id (or none). */
export function parseSchemaAnswer(text: string): Array<{ record: Extracted; labels: Record<string, unknown> | undefined }> | undefined {
  const v = parseJson(text, "object") as { records?: unknown; labels?: unknown } | undefined;
  if (!v || !Array.isArray(v.records)) return undefined;
  const labels = new Map<string, Record<string, unknown>>();
  for (const l of Array.isArray(v.labels) ? v.labels : []) if (l && typeof l === "object" && typeof (l as { id?: unknown }).id === "string") labels.set((l as { id: string }).id, l as Record<string, unknown>);
  return v.records.flatMap((r) => {
    const p = Extracted.safeParse(r);
    return p.success ? [{ record: p.data, labels: labels.get(String((r as { id?: unknown }).id)) }] : [];
  });
}

export type ExtractStructure = "two-call" | "one-call" | "one-call-schema";
export const extractStructure = (): ExtractStructure => {
  const s = process.env.UNSTALE_EXTRACT_STRUCTURE;
  return s === "one-call" || s === "one-call-schema" ? s : "two-call";
};

// Evidence by unit id: the notes go to the extract call with each unit numbered (a line, or one sentence of a line
// longer than UNIT_MAX), and the record names the unit instead of copying it; the quote is rebuilt from the notes, so
// it is grounded by construction. Selected by UNSTALE_EXTRACT_EVIDENCE=ids (default: a verbatim quote).
export const UNIT_MAX = 240;
export const MAX_UNITS_PER_QUOTE = 3;
export const EXTRACT_PROMPT_IDS = applyEdits(EXTRACT_PROMPT, extractText.variants.evidence_ids, "variants.evidence_ids");

// Output diet (UNSTALE_EXTRACT_DIET=1): the extract call no longer writes change_type and surface, which only became
// unread hints (the classifier labels both), and writes compact JSON (one line, no indentation).
export const dietPrompt = (p: string, mode: "full" | "compact" = "full"): string =>
  mode === "full" ? applyEdits(p, extractText.variants.diet_full, "variants.diet_full") : applyEdits(p, extractText.variants.diet_compact, "variants.diet_compact");
/** UNSTALE_EXTRACT_DIET: "1" drops the hint fields and asks for compact JSON; "compact" only asks for compact JSON. */
export const extractDiet = (): "full" | "compact" | undefined => (process.env.UNSTALE_EXTRACT_DIET === "1" ? "full" : process.env.UNSTALE_EXTRACT_DIET === "compact" ? "compact" : undefined);

export type ExtractEvidence = "quote" | "ids";
export const extractEvidence = (): ExtractEvidence => (process.env.UNSTALE_EXTRACT_EVIDENCE === "ids" ? "ids" : "quote");

/** The notes as numbered units: a line, or a sentence of a line longer than UNIT_MAX; blank lines are not numbered. */
export function numberUnits(notes: string): { text: string; units: string[] } {
  const units: string[] = [];
  const out: string[] = [];
  for (const line of notes.split("\n")) {
    if (!line.trim()) {
      out.push("");
      continue;
    }
    const parts = line.length > UNIT_MAX ? line.split(/(?<=[.!?:;])\s+(?=\S)/) : [line];
    for (const p of parts) {
      units.push(p);
      out.push(`${units.length}| ${p}`);
    }
  }
  return { text: out.join("\n"), units };
}

/** The quote evidence ids name ([12, 15], 12, "12"; a range "12-20" counts from its start), in reading order, at most
 * MAX_UNITS_PER_QUOTE units; "" when it names no unit. */
export function unitQuote(evidence: unknown, units: string[]): string {
  const ids: number[] = [];
  for (const e of Array.isArray(evidence) ? evidence : [evidence]) {
    const m = /^\s*(\d+)\s*(?:-\s*(\d+))?\s*$/.exec(String(e ?? ""));
    if (!m) continue;
    const lo = Number(m[1]);
    const hi = m[2] ? Math.min(Number(m[2]), lo + MAX_UNITS_PER_QUOTE - 1) : lo;
    for (let n = lo; n <= hi; n++) if (n >= 1 && n <= units.length && !ids.includes(n)) ids.push(n);
  }
  return ids.slice(0, MAX_UNITS_PER_QUOTE).sort((x, y) => x - y).map((n) => units[n - 1]!.trim()).join(" ");
}

/** An extract answer in the ids form: records whose evidence id is replaced by the quote it names. */
export function parseIdsAnswer(text: string, units: string[]): Extracted[] | undefined {
  const v = parseJson(text, "array");
  if (!Array.isArray(v)) return undefined;
  return v.flatMap((r) => {
    if (!r || typeof r !== "object") return [];
    const p = Extracted.safeParse({ ...(r as object), evidence: unitQuote((r as { evidence?: unknown }).evidence, units) });
    return p.success ? [p.data] : [];
  });
}

/** A one-call answer: each array element is a record and carries its own five label fields. */
export function parseOneCall(text: string): Array<{ record: Extracted; labels: Record<string, unknown> }> | undefined {
  const v = parseJson(text, "array");
  if (!Array.isArray(v)) return undefined;
  return v.flatMap((r) => {
    const p = Extracted.safeParse(r);
    return p.success ? [{ record: p.data, labels: r as Record<string, unknown> }] : [];
  });
}

export { fill };

export const Extracted = z.object({
  subject: z.string().min(1),
  subject_kind: z.string().optional().nullable(),
  facet: z.string().nullable().optional(),
  change_type: z.string().optional().nullable(),
  surface: z.string().optional().nullable(),
  summary: z.string().min(1),
  audience: z.enum(["application", "extension_author", "maintainer", "general"]).optional(),
  introduces: z.array(z.unknown()).optional().nullable(),
  evidence: z.string().optional().nullable(),
});
export type Extracted = z.infer<typeof Extracted>;

const Prereq = z.object({
  ecosystem: z.string().min(1),
  name: z.string().min(1),
  min: z.union([z.string(), z.number()]).nullable().optional(),
  max: z.union([z.string(), z.number()]).nullable().optional(),
});
const Labels = z.object({
  terms: z.array(z.unknown()).optional().nullable(),
  replaces: z.array(z.unknown()).optional().nullable(),
  requires: z.array(z.unknown()).optional().nullable(),
  prerequisites: z.array(z.unknown()).optional().nullable(),
  conditions: z.array(z.unknown()).optional().nullable(),
});

export interface Prerequisite {
  ecosystem: string;
  name: string;
  min?: string;
  max?: string;
}

/** One record as extracted and labelled from one release, before classification and matching. */
export interface Incoming {
  /** `{technology}@{version}[+guide.<snap8>]#{chunk}.{index}`: what has been ingested, so a rerun skips it. */
  key: string;
  /** The evidence kind of the source document (release notes unless stated). */
  kind?: "release_notes" | "upgrade_guide" | "docs";
  /** A guide's own impact rating for the item's section (Laravel's "Likelihood Of Impact"), when it gives one. Central only. */
  impact?: string;
  technology: string;
  version: string;
  /** The release's bound when the source is a moving page (`ReleaseNote.noLaterThan`). */
  noLaterThan?: string;
  date: string;
  line: string;
  url: string;
  snapshot: string;
  subject: string;
  subject_kind: "literal" | "concept";
  facet?: string;
  hint_change_type?: string;
  hint_surface?: string;
  summary: string;
  introduces: string[];
  quote: string;
  section?: string;
  grounded: boolean;
  terms: string[];
  replaces: string[];
  requires: string[];
  prerequisites: Prerequisite[];
  conditions: string[];
}

export const strings = (v: unknown[] | null | undefined, max: number): string[] => {
  const out: string[] = [];
  for (const x of v ?? []) {
    if (typeof x !== "string") continue;
    const s = oneLine(x.replace(/`/g, ""), 200);
    if (s && !out.includes(s) && out.length < max) out.push(s);
  }
  return out;
};

const words = (s: string, max: number): string => {
  const w = oneLine(s, 400).split(" ");
  return w.length <= max ? w.join(" ") : w.slice(0, max).join(" ").replace(/[,;:]$/, "") + "…";
};

function cleanSubject(s: string): string {
  return oneLine(s.replace(/[`*]/g, "").replace(/\(\s*\)$/, ""), 200);
}

/** A guide's impact rating for the section holding a quote ("Likelihood Of Impact: High"), if the guide states one. */
export function impactOf(notes: string, section: string | undefined): string | undefined {
  if (!section) return undefined;
  const lines = notes.split("\n");
  const at = lines.findIndex((l) => /^#{1,6}\s+/.test(l) && l.replace(/^#{1,6}\s+/, "").replace(/[`*_]/g, "").trim().startsWith(section));
  if (at < 0) return undefined;
  for (const l of lines.slice(at + 1)) {
    if (/^#{1,6}\s+/.test(l) && !/impact/i.test(l)) break;
    const m = /likelihood of impact:?\s*\**\s*(high|medium|low|very low)/i.exec(l);
    if (m) return m[1]!.toLowerCase();
  }
  return undefined;
}


/** A model call's usage-line attribution (llm.ts), named as the classifier's lines name theirs (classify/labels.ts). */
function attribution(t: Technology, rel: ReleaseNote | GuideNote | DocsNote, stage: "extraction" | "terms") {
  const kind = "kind" in rel ? rel.kind : undefined;
  return { stage, source: kind === "upgrade_guide" ? "upgrade guide" : kind === "docs" ? "official documentation change" : "release notes", technology: t.name };
}

/** The first model call for one chunk of a note under the configured structure (what the cache is keyed on). */
function firstCall(t: Technology, rel: ReleaseNote | GuideNote | DocsNote, notes: string, part: string) {
  const structure = extractStructure();
  const base = { TECH: t.name, VERSION: rel.version, DATE: rel.noteDate ?? rel.date, PART: part };
  const a = { attribution: attribution(t, rel, "extraction") };
  if (structure === "one-call-schema") return { prompt: fill(SCHEMA_PROMPT, { ...base, NOTES: notes }), opts: { responseFormat: SCHEMA_RESPONSE_FORMAT, maxTokens: 24_000, ...a } };
  if (structure === "one-call") return { prompt: fill(ONE_CALL_PROMPT, { ...base, NOTES: notes }), opts: a };
  const numbered = extractEvidence() === "ids" ? numberUnits(notes) : undefined;
  const d = extractDiet();
  const template = numbered ? EXTRACT_PROMPT_IDS : EXTRACT_PROMPT;
  return { prompt: fill(d ? dietPrompt(template, d) : template, { ...base, NOTES: numbered ? numbered.text : notes }), opts: a, numbered };
}

const partLine = (parts: string[], ci: number) => (parts.length > 1 ? fill(extractText.part_line, { N: String(ci + 1), OF: String(parts.length) }) : "");

/** Whether every chunk's first call is answered from the cache, so extracting the note again costs no model tokens
 * (budget.ts). A cached first call implies its label call was made with it. */
export function releaseCached(t: Technology, rel: ReleaseNote | GuideNote | DocsNote): boolean {
  const parts = chunk(rel.notes);
  return parts.every((notes, ci) => chunkCached(t, rel, notes, partLine(parts, ci)));
}

function chunkCached(t: Technology, rel: ReleaseNote | GuideNote | DocsNote, notes: string, part: string): boolean {
  if (!notes.trim() || contentFree(notes)) return true;
  const c = firstCall(t, rel, notes, part);
  if (extractCached(c.prompt, c.opts)) return true;
  // A truncated answer is not asked again; a two-call chunk long enough is extracted as pieces instead.
  if (!extractTruncated(c.prompt, c.opts)) return false;
  if (extractStructure() !== "two-call" || notes.length < MIN_SPLIT) return true;
  const pieces = splitChunk(notes);
  return pieces.every((p, j) => chunkCached(t, rel, p, piecePart(part, j, pieces.length)));
}

const piecePart = (part: string, j: number, n: number): string => part + fill(extractText.piece_line, { N: String(j + 1), OF: String(n) });

export async function extractRelease(t: Technology, rel: ReleaseNote | GuideNote | DocsNote): Promise<{ incoming: Incoming[]; failed: number }> {
  const parts = chunk(rel.notes);
  const structure = extractStructure();
  const out: Incoming[] = [];
  let failed = 0;
  await Promise.all(
    parts.map(async (notes, ci) => {
      if (!notes.trim() || contentFree(notes)) return;
      if (structure === "two-call") {
        const r = await twoCall(t, rel, notes, partLine(parts, ci));
        failed += r.failed;
        r.recs.forEach((x, i) => out.push(toIncoming(t, rel, ci, i, x.record, x.labels, x.notes)));
        return;
      }
      const first = firstCall(t, rel, notes, partLine(parts, ci));
      if (structure === "one-call-schema") {
        const recs = await extractLlm(first.prompt, parseSchemaAnswer, first.opts);
        if (!recs) failed++;
        recs?.forEach((r, i) => out.push(toIncoming(t, rel, ci, i, r.record, r.labels, notes)));
        return;
      }
      const recs = await extractLlm(first.prompt, parseOneCall, first.opts);
      if (!recs) failed++;
      recs?.forEach((r, i) => out.push(toIncoming(t, rel, ci, i, r.record, r.labels, notes)));
    }),
  );
  out.sort((a, b) => a.key.localeCompare(b.key, "en", { numeric: true }));
  return { incoming: out, failed };
}

/** Two calls (extract, then label) on one chunk. An extract answer that ran out of room is not asked again: a chunk
 * of at least MIN_SPLIT characters is extracted as pieces (splitChunk), whose records follow one another in order. */
async function twoCall(
  t: Technology,
  rel: ReleaseNote | GuideNote | DocsNote,
  notes: string,
  part: string,
): Promise<{ recs: Array<{ record: Extracted; labels: unknown; notes: string }>; failed: number }> {
  if (!notes.trim() || contentFree(notes)) return { recs: [], failed: 0 };
  const first = firstCall(t, rel, notes, part);
  const numbered = first.numbered;
  let truncated = false;
  const recs = await extractLlm(
    first.prompt,
    (text) => {
      if (numbered) return parseIdsAnswer(text, numbered.units);
      const v = parseJson(text, "array");
      if (!Array.isArray(v)) return undefined;
      return v.flatMap((r) => {
        const p = Extracted.safeParse(r);
        return p.success ? [p.data] : [];
      });
    },
    { onLength: () => (truncated = true), ...first.opts },
  );
  if (!recs) {
    if (!truncated || notes.length < MIN_SPLIT) return { recs: [], failed: 1 };
    const pieces = splitChunk(notes);
    const done = await Promise.all(pieces.map((p, j) => twoCall(t, rel, p, piecePart(part, j, pieces.length))));
    return { recs: done.flatMap((d) => d.recs), failed: done.reduce((s, d) => s + d.failed, 0) };
  }
  if (!recs.length) return { recs: [], failed: 0 };
  const brief = recs.map((r, i) => ({
    id: `r${i + 1}`,
    subject: r.subject,
    facet: r.facet ?? null,
    change_type: r.change_type ?? null,
    summary: r.summary,
    introduces: strings(r.introduces, 20),
    evidence: r.evidence ?? "",
  }));
  const labels = await extractLlm(
    fill(LABEL_PROMPT, { TECH: t.name, VERSION: rel.version, RECORDS: JSON.stringify(brief, null, 1), NOTES: notes }),
    (text) => {
      const v = parseJson(text, "object");
      if (!v || typeof v !== "object" || Array.isArray(v)) return undefined;
      return v as Record<string, unknown>;
    },
    { attribution: attribution(t, rel, "terms") },
  );
  return { recs: recs.map((record, i) => ({ record, labels: labels?.[`r${i + 1}`], notes })), failed: labels ? 0 : 1 };
}

export function toIncoming(t: Technology, rel: ReleaseNote | GuideNote | DocsNote, ci: number, i: number, r: Extracted, rawLabels: unknown, notes: string): Incoming {
  const l = Labels.safeParse(rawLabels ?? {});
  const lab = l.success ? l.data : {};
  const introduces = strings(r.introduces, 20);
  const subject = cleanSubject(r.subject);
  const facet = r.facet ? cleanSubject(r.facet) : "";
  // A word-marked change (docs/render.ts, docs or guide sections) marks changed words inline: the quote is page text,
  // grounded in the text after or before the change.
  const marked = rel.notes.startsWith(PREAMBLE_MARKED);
  const quote = marked ? unmarkQuote((r.evidence ?? "").trim()).trim() : (r.evidence ?? "").trim();
  const views = marked ? markViews(notes) : undefined;
  const where = views ? [locate(views.after, quote), locate(views.before, quote)].find((w) => w.grounded) ?? { grounded: false } : locate(notes, quote);
  const prerequisites: Prerequisite[] = [];
  for (const p of lab.prerequisites ?? []) {
    const q = Prereq.safeParse(p);
    if (!q.success) continue;
    const pr: Prerequisite = { ecosystem: oneLine(q.data.ecosystem, 40).toLowerCase(), name: oneLine(q.data.name, 200) };
    if (q.data.min != null && String(q.data.min).trim()) pr.min = oneLine(String(q.data.min), 40);
    if (q.data.max != null && String(q.data.max).trim()) pr.max = oneLine(String(q.data.max), 40);
    if (!prerequisites.some((x) => x.ecosystem === pr.ecosystem && x.name === pr.name)) prerequisites.push(pr);
  }
  const guide = "kind" in rel && rel.kind === "upgrade_guide" ? rel : undefined;
  const inc: Incoming = {
    key: `${t.id}@${rel.version}${"keyTag" in rel ? rel.keyTag : ""}#${ci}.${i}`,
    technology: t.id,
    version: rel.version,
    date: rel.date,
    line: releaseLine(rel.version),
    url: rel.url,
    snapshot: rel.snapshot,
    subject,
    subject_kind: r.subject_kind === "concept" ? "concept" : r.subject_kind === "literal" ? "literal" : /[._:/()@-]|[a-z][A-Z]/.test(subject) ? "literal" : "concept",
    summary: words(r.summary, 40),
    introduces,
    quote,
    grounded: where.grounded,
    terms: strings(lab.terms, 40).filter((x) => !introduces.includes(x)).slice(0, 12),
    replaces: strings(lab.replaces, 4),
    requires: strings(lab.requires, 6),
    prerequisites,
    conditions: strings(lab.conditions, 6),
  };
  if (rel.noLaterThan) inc.noLaterThan = rel.noLaterThan;
  if (r.audience === "extension_author") inc.conditions.push("Audience: authors of custom providers, plugins, adapters or integrations.");
  if (r.audience === "maintainer") inc.conditions.push("Audience: technology maintainers; ordinary applications may not benefit.");
  if (facet) inc.facet = facet;
  if (r.change_type) inc.hint_change_type = r.change_type;
  if (r.surface) inc.hint_surface = r.surface;
  if (where.section) inc.section = where.section;
  if ("kind" in rel && rel.kind === "docs") {
    inc.kind = "docs";
    inc.conditions.push("Documentation change observed on " + rel.date + "; confirm version applicability against the linked source.");
  }
  if (guide) {
    inc.kind = "upgrade_guide";
    const impact = impactOf(notes, where.section);
    if (impact) inc.impact = impact;
  }
  return inc;
}
