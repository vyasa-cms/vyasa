import type { AdminPlan } from "@/api/client";

/** The query of the caller's newest request; the navigation reads it too. */
export const LATEST_PLAN = ["admin-plans", "latest"] as const;

/** The longest request the server takes, in characters. */
export const MAX_REQUEST = 2000;

export type PlanLine = AdminPlan["preview"][number];
export type PlanResult = AdminPlan["results"][number];

/** A result with the title its preview line has; the server sends none. */
export interface ShownResult {
  result: PlanResult;
  title: string;
}

export interface PlanStep {
  step: number;
  lines: { key: string; line: PlanLine; alsoIn: number[] }[];
}

export interface OutcomeGroup {
  outcome: string;
  label: string;
  tone: "neutral" | "success" | "warning" | "danger" | "info";
  results: ShownResult[];
}

type Item = Pick<PlanLine, "kind" | "id" | "new_in_step">;

/** What names one item in both the preview and the results. */
function keyOf(item: Item): string {
  return `${item.kind}:${item.id ?? ""}:${item.new_in_step ?? ""}`;
}

/** Whether the server is still working on it, so it is worth asking again. */
export function isBusy(plan: AdminPlan | null | undefined): boolean {
  return plan?.status === "queued" || plan?.status === "asking" || plan?.status === "running";
}

/** Length as the server counts it: characters, not UTF-16 units. */
export function lengthOf(text: string): number {
  return [...text].length;
}

/** The new request an answer makes: the first one, the question and the answer. */
export function answered(request: string, question: string, answer: string): string {
  return `${request}\n\nYou asked: ${question}\nMy answer: ${answer.trim()}`;
}

const NOUNS: Record<string, [string, string]> = {
  post: ["post", "posts"],
  term: ["category or tag", "categories and tags"],
  comment: ["comment", "comments"],
};

/** "3 posts", or "3 items" when they are not all of one kind. */
export function countOf(lines: readonly Item[]): string {
  const kinds = new Set(lines.map((line) => line.kind));
  const kind = kinds.size === 1 ? lines[0]?.kind : undefined;
  const [one, many] = (kind === undefined ? undefined : NOUNS[kind]) ?? ["item", "items"];
  return `${lines.length} ${lines.length === 1 ? one : many}`;
}

/**
 * The preview by step. It has one line per item, so an item changed in
 * several steps stands under the first and names the others.
 */
export function groupPreview(plan: AdminPlan): PlanStep[] {
  const stepsOf = new Map<string, number[]>();
  for (const result of plan.results) {
    const key = keyOf(result);
    const steps = stepsOf.get(key) ?? [];
    if (!steps.includes(result.step)) steps.push(result.step);
    stepsOf.set(key, steps);
  }
  const groups = new Map<number, PlanStep>();
  for (const line of plan.preview) {
    const key = keyOf(line);
    const [step = 1, ...alsoIn] = [...(stepsOf.get(key) ?? [])].sort((a, b) => a - b);
    const group = groups.get(step) ?? { step, lines: [] };
    group.lines.push({ key, line, alsoIn });
    groups.set(step, group);
  }
  return [...groups.values()].sort((a, b) => a.step - b.step);
}

/** What needs a look comes first. */
const OUTCOMES: Omit<OutcomeGroup, "results">[] = [
  { outcome: "failed", label: "Failed", tone: "danger" },
  { outcome: "unsure", label: "May have changed, please check", tone: "warning" },
  { outcome: "not_tried", label: "Not tried", tone: "neutral" },
  { outcome: "changing", label: "Changing now", tone: "info" },
  { outcome: "waiting", label: "Waiting", tone: "neutral" },
  { outcome: "changed", label: "Changed", tone: "success" },
];

export function outcomes(plan: AdminPlan): OutcomeGroup[] {
  const titles = new Map(plan.preview.map((line) => [keyOf(line), line.title]));
  return OUTCOMES.map((group) => ({
    ...group,
    results: plan.results
      .filter((result) => result.outcome === group.outcome)
      .map((result) => ({ result, title: titles.get(keyOf(result)) ?? "" })),
  })).filter((group) => group.results.length > 0);
}
