// The classifier's question and answer types, shared by matching (match.ts), labels (labels.ts) and the advisories
// stage. No model call here: the classifiers that answer them are in adapter.ts, which central's ingest does not use.
/** `openai-decisions` and `codex` stay known names: records labelled by them (before 16 October 2026) keep them. */
export type ClassifierName = "jev" | "openai-decisions" | "codex" | "chat";

/** A closed choice: option → description. Yes/no judgements are choices over `yes` and `no`. */
export interface ChoiceQuestion {
  instructions: string;
  options: Record<string, string>;
}
export type Questions = Record<string, ChoiceQuestion>;

export interface Answer {
  choice: string;
  confidence: number;
  probabilities: Record<string, number>;
}

export interface Classification {
  classifier: ClassifierName;
  model: string;
  answers: Record<string, Answer>;
  /** False when the answers come from a text generator: its probabilities are the choice alone (1 for the chosen
   * option, 0 for the rest), not a calibrated score, so thresholds and probability-gated guards must not trust them. */
  calibrated?: false;
}

export interface Classifier {
  readonly name: ClassifierName;
  readonly model: string;
  classify(state: Record<string, unknown>, questions: Questions): Promise<Classification>;
}

const evidenceByState = new WeakMap<object, string>();
/** Keep matching evidence out of serialized prompts and cache keys. */
export function attributeEvidence(state: object, quote: string): void {
  evidenceByState.set(state, quote);
}
/** The matching evidence attributed to a request's state, if any. */
export const evidenceOf = (state: object): string | undefined => evidenceByState.get(state);
