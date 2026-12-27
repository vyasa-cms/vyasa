import * as React from "react";
import { Link } from "@tanstack/react-router";
import { api, type AnswerEngineResult } from "@/api/client";
import { Button } from "@/components/ui/button";
import { plainTextOf, type Block } from "./blocks";
import { useAssistantRun } from "./useAssistantRun";

const SOURCE_CHARS = 140;

/**
 * Asks the assistant for the parts answer engines quote: a direct answer,
 * questions with answers, and the line for llms.txt. The texts are shown
 * with the blocks they come from; the entry changes only when someone
 * accepts the proposal.
 */
export function AnswerEnginePanel({ postId, blocks, unsaved }: { postId: string; blocks: Block[]; unsaved: boolean }) {
  const run = useAssistantRun<AnswerEngineResult>(postId, unsaved, (readHash) => api.askAnswerEngines(postId, { read_hash: readHash }));
  // The run numbers the blocks as they were when it was asked; later edits move them.
  const [asked, setAsked] = React.useState<Block[]>([]);

  // Off for this site, or not this person's entry to edit: nothing to offer.
  if (!run.post) return null;
  const { request, running, ended, error } = run;

  return (
    <div className="space-y-2 border-t pt-2" data-testid="answer-engine-panel">
      <p className="text-xs text-muted-foreground">
        The assistant can write a direct answer, questions with answers and the line above, from what the entry already says. You review them before anything changes.
      </p>
      <Button
        type="button"
        size="sm"
        variant="outline"
        disabled={!run.ready}
        onClick={() => {
          setAsked(blocks);
          run.start();
        }}
      >
        {running ? "Writing…" : "Write the missing parts"}
      </Button>
      {unsaved ? <p className="text-xs text-muted-foreground">Save the entry first: the assistant reads the saved version.</p> : null}
      <p role="status" className="sr-only">
        {running ? "The assistant is writing." : ended ? "The assistant has finished." : ""}
      </p>
      {error ? (
        <p role="alert" className="text-xs text-destructive">
          {error.message}
        </p>
      ) : null}
      {request?.status === "failed" ? (
        <p role="alert" className="text-xs text-destructive">
          {request.note ?? "The assistant could not finish."}
        </p>
      ) : null}
      {/* Written, but no proposal could be stored: the texts are still there to copy. */}
      {request?.status === "failed" && request.result ? <Written result={request.result} blocks={asked} /> : null}
      {request?.status === "done" ? (
        <>
          {request.proposal_id ? (
            <>
              {request.result ? <Written result={request.result} blocks={asked} /> : null}
              <Link to="/proposals" className="text-xs underline">
                Review the proposal
              </Link>
            </>
          ) : (
            <p className="whitespace-pre-line text-xs" data-testid="answer-engine-note">
              {request.note ?? "Nothing to add."}
            </p>
          )}
        </>
      ) : null}
    </div>
  );
}

/** Each text with its source beside it, so it can be checked at a glance. */
function Written({ result, blocks }: { result: AnswerEngineResult; blocks: Block[] }) {
  return (
    <div className="space-y-3 text-xs" data-testid="answer-engine-result">
      {result.answer ? <Part title="Direct answer" text={result.answer.text} sources={result.answer.blocks} blocks={blocks} /> : null}
      {result.questions.map((q) => (
        <Part key={q.question} title={q.question} text={q.answer} sources={[q.block]} blocks={blocks} />
      ))}
      {result.entry_text ? <Part title="Text for llms.txt" text={result.entry_text.text} sources={result.entry_text.blocks} blocks={blocks} /> : null}
      {result.left.length > 0 ? (
        <div>
          <p className="font-medium">Not written</p>
          <ul className="list-disc pl-4 text-muted-foreground">
            {result.left.map((reason) => (
              <li key={reason}>{reason}</li>
            ))}
          </ul>
        </div>
      ) : null}
    </div>
  );
}

function Part({ title, text, sources, blocks }: { title: string; text: string; sources: number[]; blocks: Block[] }) {
  return (
    <div>
      <p className="font-medium">{title}</p>
      <p>{text}</p>
      <ul aria-label={`Sources of: ${title}`} className="mt-1 border-l-2 pl-2 text-muted-foreground">
        {sources.map((number) => (
          <li key={number}>
            Block {number}: {excerpt(blocks[number - 1])}
          </li>
        ))}
      </ul>
    </div>
  );
}

function excerpt(block: Block | undefined): string {
  const text = block ? plainTextOf([block]).replace(/\s+/g, " ").trim() : "";
  if (text === "") return "(no text)";
  return text.length > SOURCE_CHARS ? `${text.slice(0, SOURCE_CHARS).trimEnd()}…` : text;
}
