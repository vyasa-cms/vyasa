import * as React from "react";
import { Link } from "@tanstack/react-router";
import { Accessibility } from "lucide-react";
import { api, type AccessibilityFault, type AccessibilityLeft, type AccessibilityRepair, type AccessibilityResult } from "@/api/client";
import { Button } from "@/components/ui/button";
import { Chip } from "@/components/ui/primitives";
import { notify } from "@/components/ui/toast";
import type { Block } from "./blocks";
import { isDecorative, libraryIdOf, withAlt } from "./marks";
import { useAiAvailable } from "./useAiAvailable";
import { useAssistantRun } from "./useAssistantRun";

const RULES: Record<AccessibilityFault["rule"], string> = {
  skipped_heading: "Heading skips a level",
  vague_link: "Link words do not say where it goes",
  table_without_header: "Table without a header row",
  missing_alt: "Image without alt text",
};

const placeOf = (fault: AccessibilityFault): string => `Block ${fault.path.map((n) => n + 1).join(".")}`;
const keyOf = (fault: AccessibilityFault): string => `${fault.rule} ${fault.path.join(".")} ${fault.link ?? ""}`;

function blockAt(blocks: Block[], path: number[]): Block | undefined {
  let list = blocks;
  let found: Block | undefined;
  for (const index of path) {
    found = list[index];
    if (!found) return undefined;
    list = found.children;
  }
  return found;
}

const waitsForAlt = (block: Block | undefined, url: string): boolean => {
  if (!block || block.attrs["url"] !== url || isDecorative(block.attrs)) return false;
  const alt = block.attrs["alt"];
  return typeof alt !== "string" || alt.trim() === "";
};

function findPath(blocks: Block[], test: (block: Block) => boolean): number[] | null {
  for (const [index, block] of blocks.entries()) {
    if (test(block)) return [index];
    const below = findPath(block.children, test);
    if (below) return [index, ...below];
  }
  return null;
}

/**
 * The blocks with this alt text on the image at `path`, or on the first one
 * with that address when edits have moved it: the text describes the picture,
 * so it fits any image that shows it. Null when no such image waits
 * for a text any more.
 */
export function fillAlt(blocks: Block[], path: number[], url: string, alt: string): Block[] | null {
  const target = waitsForAlt(blockAt(blocks, path), url) ? path : findPath(blocks, (b) => waitsForAlt(b, url));
  if (!target) return null;
  const put = (list: Block[], [index, ...rest]: number[]): Block[] =>
    list.map((b, i) => {
      if (i !== index) return b;
      return rest.length === 0 ? { ...b, attrs: withAlt(b.attrs, alt) } : { ...b, children: put(b.children, rest) };
    });
  return put(blocks, target);
}

/**
 * The accessibility faults of the saved entry, and one request that repairs
 * them. Old and new stand side by side; the entry changes only when someone
 * accepts the proposal. Shows nothing where there is no assistant.
 */
export function AccessibilityPanel({
  postId,
  blocks,
  onBlocks,
  unsaved,
}: {
  postId: string;
  blocks: Block[];
  onBlocks: (next: Block[]) => void;
  unsaved: boolean;
}) {
  const [open, setOpen] = React.useState(false);
  const run = useAssistantRun<AccessibilityResult>(postId, unsaved, (readHash) => api.askAccessibility(postId, { read_hash: readHash }));
  const { request } = run;

  if (!run.post) return null;
  const faults = run.post.faults;

  return (
    <div className="overflow-hidden rounded-lg border bg-card" data-testid="accessibility-panel">
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        aria-expanded={open}
        className="flex w-full items-center gap-2 px-4 py-3 text-left text-sm font-medium hover:bg-muted/50"
      >
        <Accessibility className="h-4 w-4 text-muted-foreground" aria-hidden="true" />
        Accessibility
        {faults.length > 0 ? (
          <Chip tone="neutral" dot={false} className="ml-auto">
            {faults.length}
            <span className="sr-only"> found in the saved entry</span>
          </Chip>
        ) : null}
      </button>
      {open ? (
        <div className="space-y-2 px-4 pb-4">
          {faults.length === 0 ? (
            <p className="text-xs text-muted-foreground">The check finds nothing to fix in the saved entry.</p>
          ) : (
            <>
              <ul aria-label="Found in the saved entry" className="space-y-1 text-xs">
                {faults.map((fault) => (
                  <li key={keyOf(fault)}>
                    <Place fault={fault} />
                  </li>
                ))}
              </ul>
              <p className="text-xs text-muted-foreground">
                The assistant can propose repairs from what the page already says. You review them before anything changes.
              </p>
              <Button type="button" size="sm" variant="outline" disabled={!run.ready} onClick={run.start}>
                {run.running ? "Looking for fixes…" : "Propose fixes"}
              </Button>
            </>
          )}
          {unsaved ? <p className="text-xs text-muted-foreground">Save the entry first: the assistant reads the saved version.</p> : null}
          <p role="status" className="sr-only">
            {run.running ? "The assistant is looking for fixes." : run.ended ? "The assistant has finished." : ""}
          </p>
          {run.error ? (
            <p role="alert" className="text-xs text-destructive">
              {run.error.message}
            </p>
          ) : null}
          {request?.status === "failed" ? (
            <p role="alert" className="text-xs text-destructive">
              {request.note ?? "The assistant could not finish."}
            </p>
          ) : null}
          {request?.status === "done" && !request.proposal_id ? <p className="text-xs">{request.note ?? "Nothing could be fixed."}</p> : null}
          {run.ended && request?.result ? (
            <>
              {run.outdated ? <p className="text-xs text-muted-foreground">You have saved the entry since; this is about the version before.</p> : null}
              <Found result={request.result} proposed={Boolean(request.proposal_id)} blocks={blocks} onBlocks={onBlocks} />
            </>
          ) : null}
          {request?.status === "done" && request.proposal_id ? (
            <Link to="/proposals" className="text-xs underline">
              Review the proposal
            </Link>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

function Place({ fault }: { fault: AccessibilityFault }) {
  return (
    <>
      <span className="font-medium">{RULES[fault.rule] ?? fault.rule}</span>{" "}
      <span className="break-all text-muted-foreground">
        {placeOf(fault)}
        {fault.subject !== "" ? `: ${fault.subject}` : ""}
      </span>
    </>
  );
}

function Found({
  result,
  proposed,
  blocks,
  onBlocks,
}: {
  result: AccessibilityResult;
  /** The repairs are in a stored proposal. */
  proposed: boolean;
  blocks: Block[];
  onBlocks: (next: Block[]) => void;
}) {
  const repairsTitle = proposed ? "Proposed fixes" : "Fixes that were not saved";
  return (
    <div className="space-y-3 text-xs" data-testid="accessibility-result">
      {result.repairs.length > 0 ? (
        <div>
          <p className="font-medium">{repairsTitle}</p>
          <ul aria-label={repairsTitle} className="space-y-3">
            {result.repairs.map((repair) => (
              <li key={keyOf(repair)} className="space-y-1">
                <p>
                  <Place fault={repair} />
                </p>
                <Repair repair={repair} />
              </li>
            ))}
          </ul>
        </div>
      ) : null}
      {result.left.length > 0 ? (
        <div>
          <p className="font-medium">Left for you</p>
          <ul aria-label="Left for you" className="space-y-3">
            {result.left.map((left) => (
              <li key={keyOf(left)} className="space-y-1">
                <p>
                  <Place fault={left} />
                </p>
                <p>{reasonOf(left)}</p>
                {left.rule === "missing_alt" ? (
                  <>
                    <Picture url={left.subject} />
                    {left.why === "no_facts" ? <DescribeButton left={left} blocks={blocks} onBlocks={onBlocks} /> : null}
                  </>
                ) : null}
              </li>
            ))}
          </ul>
        </div>
      ) : null}
    </div>
  );
}

function reasonOf(left: AccessibilityLeft): string {
  if (left.why === "next_run") return "Too many for one run; ask again after this proposal.";
  if (left.why === "no_facts") {
    return left.rule === "missing_alt" ? "Nothing on the page says what this image shows." : "The page does not say enough to fix this.";
  }
  return left.reason ?? "The assistant found no fix that holds.";
}

function Repair({ repair }: { repair: AccessibilityRepair }) {
  const { before, after } = repair;
  switch (repair.how) {
    case "level":
      return <Sides before={`Heading ${String(before)}`} after={`Heading ${String(after)}`} />;
    case "words":
      return <Sides before={textOf(before)} after={textOf(after)} />;
    case "moved":
      return <Sides before={textOf(before)} after={`${textOf(after)} (the link moves to these words)`} />;
    case "first_row":
      return <Sides before="No header" after={`The first row becomes the header: ${textOf(after)}`} />;
    case "header":
      return <Sides before="No header" after={textOf(after)} />;
    case "layout":
      return <Sides before="No header" after="Marked as a layout table" />;
    case "alt":
    case "decorative":
      return (
        <div className="flex items-start gap-2">
          <Picture url={repair.subject} />
          <Sides before="No alt text" after={repair.how === "alt" ? textOf(after) : "Marked as decorative"} />
        </div>
      );
  }
}

const textOf = (value: AccessibilityRepair["before"]): string => (Array.isArray(value) ? value.join(" | ") : String(value ?? ""));

function Sides({ before, after }: { before: string; after: string }) {
  return (
    <dl className="grid flex-1 grid-cols-2 gap-2">
      <div>
        <dt className="text-muted-foreground">Now</dt>
        <dd className="break-words">{before}</dd>
      </div>
      <div>
        <dt className="text-muted-foreground">Proposed</dt>
        <dd className="break-words">{after}</dd>
      </div>
    </dl>
  );
}

/** Beside a text that names its block, so it has nothing to add for a screen reader. */
function Picture({ url }: { url: string }) {
  return <img src={url} alt="" loading="lazy" className="h-16 w-16 shrink-0 rounded border object-cover" />;
}

/**
 * Describes an image nothing on the page speaks of: the library's own text
 * first, the vision model's if it has none. The text goes into the open entry
 * as an unsaved edit.
 */
function DescribeButton({ left, blocks, onBlocks }: { left: AccessibilityLeft; blocks: Block[]; onBlocks: (next: Block[]) => void }) {
  const ai = useAiAvailable();
  const [state, setState] = React.useState<"idle" | "writing" | "filled">("idle");
  // The author keeps writing while the model looks at the picture.
  const latest = React.useRef({ blocks, onBlocks });
  React.useEffect(() => {
    latest.current = { blocks, onBlocks };
  });
  const libraryId = left.media_id ?? libraryIdOf(left.subject);
  if (libraryId === null || !ai.vision) return null;

  const describe = async () => {
    setState("writing");
    let next: "idle" | "filled" = "idle";
    try {
      const saved = (await api.getMedia(libraryId)).alt ?? "";
      const text = saved.trim() !== "" ? saved : ((await api.generateAltText(libraryId)).alt ?? "");
      if (text.trim() === "") {
        notify.info("No alt text came back", "Describe the image yourself.");
        return;
      }
      const filled = fillAlt(latest.current.blocks, left.path, left.subject, text);
      if (filled === null) {
        notify.info("This image changed", "It has a text already, or it is no longer there.");
        return;
      }
      latest.current.onBlocks(filled);
      next = "filled";
    } catch (e) {
      notify.error("Couldn't write alt text", e);
    } finally {
      setState(next);
    }
  };

  if (state === "filled") return <p role="status">Alt text filled in. Check it and save the entry to keep it.</p>;
  return (
    <Button type="button" size="sm" variant="outline" disabled={state === "writing"} onClick={() => void describe()} aria-label={`Write alt text for the image in ${placeOf(left).toLowerCase()}`}>
      {state === "writing" ? "Writing…" : "Write alt text"}
    </Button>
  );
}
