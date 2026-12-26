import * as React from "react";
import { api, type WritingKind } from "@/api/client";
import { Button } from "@/components/ui/button";
import type { BlockSpan } from "@/components/editor/canvas/serialize";
import { RunState, SaveFirst } from "./RunState";
import { useRequest } from "./useAssistant";

const EDITS: { kind: WritingKind; label: string; text: string }[] = [
  { kind: "rewrite", label: "Rewrite", text: "Rewrite this." },
  { kind: "shorten", label: "Shorten", text: "Make this shorter." },
  { kind: "expand", label: "Expand", text: "Expand this." },
  { kind: "fix", label: "Fix mistakes", text: "Fix spelling and grammar." },
];

/** The writing assistant's entry in the editor. */
export function WritingPanel({
  postId,
  readHash,
  dirty,
  live = false,
  visual = true,
  span,
}: {
  postId: string;
  readHash: string | undefined;
  dirty: boolean;
  /** Readers see the post, so only "Update" writes it. */
  live?: boolean;
  /** The visual editor, the only one that says which blocks are selected. */
  visual?: boolean;
  /** Null until the cursor is placed in the post. */
  span: BlockSpan | null;
}) {
  const [text, setText] = React.useState("");
  const [kind, setKind] = React.useState<WritingKind>("rewrite");
  const { run, ask, stop } = useRequest(postId);
  const busy = run.state === "running";

  if (dirty) {
    return (
      <div className="space-y-2">
        <SaveFirst live={live} />
        <RunState run={run} onStop={stop} />
      </div>
    );
  }

  const send = (chosen: WritingKind, fallback: string) => {
    if (span === null || readHash === undefined) return;
    const body = {
      kind: chosen,
      text: text.trim() === "" ? fallback : text.trim(),
      span: { start: span.start, len: span.len },
      read_hash: readHash,
    };
    ask(() => api.askWriting(postId, body));
  };
  const ready = !busy && readHash !== undefined;

  return (
    <div className="space-y-2">
      {span === null ? (
        <p className="text-xs text-muted-foreground">
          {visual
            ? "Select blocks to ask for an edit, or place the cursor to write there."
            : "Switch to the visual editor to choose where the change goes."}
        </p>
      ) : (
        <>
          <p className="text-xs text-muted-foreground">
            {span.len === 0
              ? "New text at the cursor."
              : span.len === 1
                ? "An edit to the selected block."
                : `An edit to the ${span.len} selected blocks.`}
          </p>
          <textarea
            aria-label="What you want"
            placeholder="What you want, in your own words"
            rows={3}
            maxLength={2000}
            value={text}
            onChange={(e) => setText(e.target.value)}
            className="w-full rounded-md border border-input bg-background p-2 text-sm"
          />
          {span.len === 0 ? (
            <div className="flex flex-wrap gap-2">
              <Button type="button" size="sm" disabled={!ready || text.trim() === ""} onClick={() => send("draft", "")}>
                Write here
              </Button>
              <Button type="button" size="sm" variant="outline" disabled={!ready} onClick={() => send("continue", "Continue from here.")}>
                Continue
              </Button>
            </div>
          ) : (
            <div className="flex flex-wrap items-center gap-2">
              <select
                aria-label="Kind of edit"
                value={kind}
                onChange={(e) => setKind(e.target.value as WritingKind)}
                className="h-8 rounded-md border border-input bg-background px-2 text-sm"
              >
                {EDITS.map((e) => (
                  <option key={e.kind} value={e.kind}>{e.label}</option>
                ))}
              </select>
              <Button type="button" size="sm" disabled={!ready} onClick={() => send(kind, EDITS.find((e) => e.kind === kind)?.text ?? "")}>
                Ask for an edit
              </Button>
            </div>
          )}
        </>
      )}
      <RunState run={run} onStop={stop} />
    </div>
  );
}
