// Release-note text helpers with no model call: chunking, content-free notes, quote location. Central's change events
// (events.ts) and source checks use them; the client's port mirrors them (local/cli/src/pipeline/).
import type { ReleaseNote } from "./fetch.ts";
import { PREAMBLE, PREAMBLE_MARKED } from "../docs/render.ts";

export const MAX_CHUNK = 30_000;

export interface DocsNote extends ReleaseNote { kind: "docs"; keyTag: string }

/** Splits notes into chunks of at most `max` characters, preferring heading boundaries, then line boundaries. */
export function chunk(notes: string, max = MAX_CHUNK): string[] {
  if (notes.length <= max) return [notes];
  const lines = notes.split("\n");
  const out: string[] = [];
  let cur: string[] = [];
  let size = 0;
  for (const line of lines) {
    const heading = /^#{1,4}\s/.test(line);
    if (cur.length && (size + line.length + 1 > max || (heading && size > max * 0.6))) {
      out.push(cur.join("\n"));
      cur = [];
      size = 0;
    }
    // A single line longer than the chunk is cut.
    for (let s = line; ; s = s.slice(max)) {
      if (s.length <= max) {
        cur.push(s);
        size += s.length + 1;
        break;
      }
      out.push(s.slice(0, max));
    }
  }
  if (cur.length) out.push(cur.join("\n"));
  return out;
}

/** A chunk whose extract answer was truncated is split into pieces of about half its length; one shorter than this is
 * not split again (its answer would fit unless the model loops). */
export const MIN_SPLIT = 2_000;

/** The pieces of a chunk whose extract answer ran out of room: two or more, at headings or lines, losing nothing. A
 * rendered docs change (docs/render.ts) keeps its instructions in every piece: each later piece starts with the
 * preamble and page line, and, when it begins inside a section's fence, with that section line and fence. */
export function splitChunk(notes: string): string[] {
  const pieces = chunk(notes, Math.ceil(notes.length / 2));
  const page = notes.startsWith(PREAMBLE_MARKED) || notes.startsWith(PREAMBLE) ? /^[\s\S]*?\nPage: [^\n]*/.exec(notes)?.[0] : undefined;
  if (!page) return pieces;
  let section = "";
  let fence: string | undefined;
  let opener = "";
  const led = pieces.map((p, j) => {
    const lead = j === 0 ? "" : [page, "", ...(fence ? [section, opener] : [])].join("\n") + "\n";
    for (const line of p.split("\n")) {
      if (fence) {
        if (line === fence) fence = undefined;
        continue;
      }
      if (line.startsWith("Section: ")) section = line;
      const f = /^(`{3,})(diff)?$/.exec(line);
      if (f) [fence, opener] = [f[1], line];
    }
    return lead + p;
  });
  // Every piece must be shorter than the chunk, or splitting would not end.
  return led.every((p) => p.length < notes.length) ? led : pieces;
}

/** A heading that only frames a release: a version, date or `pkg@version`, or a changesets / GitHub section label.
 * Any other heading ("Node.js 20 is now required") is content. */
const STRUCTURAL_HEADING = /^(?:(?:patch|minor|major) changes|what'?s changed|changelog|release notes|view changes on github)?$/i;

/** Notes with nothing a change record could come from, so no model call is made: once structural headings, links,
 * bare URLs, "Full Changelog" and "View changes on GitHub" lines, "No (significant) changes" and a changesets "Updated
 * dependencies" list (its header and `pkg@version` lines) are set aside, no letter or digit is left (on the production
 * store, 17 October 2026, 224 of 4,814 cached extract answers were for such notes, and every one was `[]`); or every
 * line is release boilerplate (`releaseBoilerplate`). */
export function contentFree(notes: string): boolean {
  return noText(notes) || releaseBoilerplate(notes);
}

function noText(notes: string): boolean {
  let deps = false;
  for (const raw of notes.split("\n")) {
    const line = raw.trim();
    if (!line) continue;
    const text = line.replace(/!?\[([^\]]*)\]\([^)]*\)/g, "$1").replace(/https?:\/\/\S+/g, "").replace(/&nbsp;/g, "");
    const heading = /^#{1,6}\s+(.*)$/.exec(text);
    if (heading) {
      const label = heading[1]!.replace(/@?[\w./-]*@\d[\w.+-]*|\bv?\d[\w.+-]*/g, "").replace(/[^\p{L}\p{N}' ]+/gu, " ").replace(/\s+/g, " ").trim();
      if (STRUCTURAL_HEADING.test(label)) continue;
      return false;
    }
    // The changesets header only: "Updated dependencies", optionally with its commit hashes or PR numbers.
    if (/^[-*]?\s*Updated dependencies[\s.,:;()#`\\[\]0-9a-f]*$/.test(text)) {
      deps = true;
      continue;
    }
    if (deps && /^\s*[-*]\s*@?[\w./-]+@[\w.+-]+\s*$/.test(raw)) continue;
    deps = false;
    if (/^\**\s*Full Changelog\**:?\s*\S*\s*$/i.test(text)) continue;
    if (/^[#\s]*View changes on GitHub\s*$/i.test(text)) continue;
    if (/^[*_\s]*No (significant )?changes[.!]?[*_\s]*$/i.test(text)) continue;
    if (/[\p{L}\p{N}]/u.test(text)) return false;
  }
  return true;
}

/** Section labels changelog generators write, once emoji, `:shortcodes:`, counts and versions are removed. */
const SECTION_LABEL = /^(?:(?:patch|minor|major) changes|what'?s changed|changelog|release notes|bug ?fix(?:es)?|fix(?:es)?|features?|new features|enhancements?|improvements?|chores?|miscellaneous(?: chores)?|misc|other changes|others?|internal|maintenance|refactor(?:ing)?|documentation|docs|dependencies|dependency updates|deps|build(?: system)?|ci|tests?|performance(?: improvements)?|thank you|thanks|authors?|committers?|contributors|new contributors|credits|install(?:ation)?|reverts?)$/i;
/** Section labels whose list items are people, not changes. */
const CREDITS_LABEL = /^(?:thank you|thanks|authors?|committers?|contributors|new contributors|credits)$/i;
const VERSION_TOKEN = /@?[\w./-]*@\d[\w.+-]*|\bv?\d[\w.+-]*/g;
const unlink = (s: string): string => s.replace(/!?\[([^\]]*)\]\([^)]*\)/g, "$1");
const sectionLabel = (heading: string): string =>
  unlink(heading)
    .replace(/:[a-z_+-]+:/g, " ")
    .replace(VERSION_TOKEN, " ")
    .replace(/[^\p{L}' ]+/gu, " ")
    .replace(/\s+/g, " ")
    .trim();

/** Notes whose every line is release boilerplate, the shapes changelog generators write around no change of the
 * technology itself: section labels (Bug Fixes, Patch Changes, Thank You, …) and the credits under them; "version bump
 * only" lines; dependency-update lists; items that only move a dependency to a version ("bump x from 1 to 2", "update
 * dependency x to v3"); "Release v1.2.3", "Initial release", "No changes in this release"; a heading that is one token
 * (a package name or version); fences, HTML comments, anchors and table rules. Any other line is content, including
 * pointers elsewhere ("see the changelog for details") and `chore:` items, which do carry changes. Slice 8
 * (eval/select/slice8): on the production state of 20 October 2026 these chunks were answered `[]` on every one, a
 * quarter of the step-A spend on `[]` answers, with no record lost on held-out technologies or gold-labelled notes. */
export function releaseBoilerplate(notes: string): boolean {
  let credits = false;
  let fence = false;
  for (const raw of notes.split("\n")) {
    const line = raw.trim();
    if (!line) continue;
    const text = unlink(line).replace(/https?:\/\/\S+/g, "").replace(/&nbsp;/g, "").trim();
    // Fence lines carry nothing; the lines between them are judged like any other.
    if (/^(`{3,}|~{3,})[\w-]*$/.test(line)) {
      fence = !fence;
      continue;
    }
    const bold = /^\*\*([^*]+)\*\*:?$/.exec(text);
    if (bold && SECTION_LABEL.test(sectionLabel(bold[1]!))) {
      credits = CREDITS_LABEL.test(sectionLabel(bold[1]!));
      continue;
    }
    const heading = /^#{1,6}\s+(.*)$/.exec(text);
    if (heading && !fence) {
      const label = sectionLabel(heading[1]!);
      if (!label || SECTION_LABEL.test(label)) {
        credits = CREDITS_LABEL.test(label);
        continue;
      }
      if (!/\s/.test(unlink(heading[1]!).trim())) continue;
      return false;
    }
    if (credits && /^[-*+]\s/.test(line)) continue;
    credits = false;
    if (!/[\p{L}\p{N}]/u.test(text)) continue;
    if (/^\**\s*Full Changelog\**:?\s*\S*\s*$/i.test(text)) continue;
    if (/^[*_\s]*No (significant )?changes[.!]?[*_\s]*$/i.test(text)) continue;
    if (/\bversion bump only\b/i.test(text)) continue;
    if (/^<!--.*-->$/.test(line) || /^<a\s+(name|id)=[^>]*>\s*<\/a>$/i.test(line) || /^[-|:\s]+$/.test(line)) continue;
    // The changesets header with its hashes or PR numbers, or with the packages inline; never a sentence.
    if (/^[-*+]?\s*(?:[0-9a-f]{7,40}:?\s*)?Updated dependencies(?:[\s.,:;()#`\\[\]0-9a-f]*|:?\s*(?:`?@?[\w./-]+@[\w.^~+-]+`?,?\s*)+)$/i.test(text)) continue;
    if (/^[-*+]\s*`?@?[\w./-]+@[\w.^~+-]+`?,?\s*$/.test(text)) continue;
    if (/^[-*+]?\s*The following workspace dependencies were updated\s*$/i.test(text)) continue;
    if (/^[-*+]?\s*(?:dev|peer)?[Dd]ependencies\s*$/.test(text)) continue;
    // The item itself: no list marker, commit hash, changesets "#123 `abc1234` Thanks @user! -" lead, or trailing
    // "by @user in <url>", "(#123)", "(abc1234)" references.
    const item = text
      .replace(/^[-*+]\s*/, "")
      .replace(/^(?:#\d+\s+)?`?[0-9a-f]{7,40}`?:?\s*(?:Thanks\s+@[\w-]+!?\s*-\s*)?/, "")
      .replace(/\s+by\s+@[\w[\]-]+(?:\s+in\s*#?\d*)?\s*$/, "")
      .replace(/(?:\s*\((?:#\d+|[0-9a-f]{7,40})\))+\s*$/g, "")
      .replace(/\s*#\d+\s*$/, "")
      .trim();
    // A dependency moved to a version and nothing else said, optionally under a deps scope ("**deps:**",
    // "chore(deps):", "build(deps-dev):").
    const bare = item.replace(/^(?:\*\*)?(?:(?:chore|build|fix)\()?deps(?:-dev)?\)?:?(?:\*\*)?:?\s*/i, "").replace(/^(?:chore|build)(?:\([^)]*\))?:\s*/i, "");
    if (/^bump(?:ed|s)?\s+`?[@\w./-]+`?\s+(?:from\s+`?v?\d[\w.+-]*`?\s+)?to\s+`?v?\d[\w.+-]*`?$/i.test(bare)) continue;
    if (/^update(?:d|s)?\s+(?:dependency\s+)?`?[@\w./-]+`?\s+(?:from\s+`?v?\d[\w.+-]*`?\s+)?to\s+`?v?\d[\w.+-]*`?$/i.test(bare)) continue;
    if (/^(?:(?:release|version|v)\s*:?\s*v?\d[\w.+-]*|(?:initial|first) release|no updates|nothing to (?:see|report)|no (?:significant |notable |user[- ]facing )?changes(?: in this (?:release|version))?)[.!]?$/i.test(item)) continue;
    return false;
  }
  return true;
}

const norm = (s: string): string => s.replace(/[`*_\\]/g, "").replace(/\s+/g, " ").trim().toLowerCase();

/** Where a quote sits in the notes: whether it is verbatim (after whitespace and markup folding) and its heading. */
export function locate(notes: string, quote: string): { grounded: boolean; section?: string } {
  const q = norm(quote);
  if (!q) return { grounded: false };
  const lines = notes.split("\n");
  let heading: string | undefined;
  // Search line by line first (keeps the heading), then the whole text for quotes spanning lines.
  for (const line of lines) {
    const h = /^#{1,6}\s+(.*)$/.exec(line);
    if (h) heading = h[1]!.replace(/[`*_]/g, "").trim().slice(0, 120) || heading;
    if (norm(line).includes(q)) return heading ? { grounded: true, section: heading } : { grounded: true };
  }
  return { grounded: norm(notes).includes(q) };
}
