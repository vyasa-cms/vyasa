import { Link } from "@tanstack/react-router";
import { Button } from "@/components/ui/button";
import type { Run } from "./useAssistant";

/** Why nothing can be asked yet: the post is behind the editor. */
export function SaveFirst({ live }: { live: boolean }) {
  return (
    <p className="text-xs">
      {live
        ? "Update the post first: the assistant reads what readers see."
        : "Save the post first: the assistant reads the saved post."}
    </p>
  );
}

export function RunState({ run, onStop }: { run: Run; onStop?: () => void }) {
  return (
    <div role="status" className="space-y-1 text-xs">
      {run.state === "running" ? (
        <>
          <p>Working…</p>
          {onStop ? (
            <>
              <Button type="button" size="sm" variant="outline" onClick={onStop}>
                Stop waiting
              </Button>
              <p className="text-muted-foreground">
                The request still runs; a change it makes appears under Proposals.
              </p>
            </>
          ) : null}
        </>
      ) : null}
      {run.state === "proposed" ? (
        <p>
          Ready.{" "}
          <Link to="/proposals" search={{ review: run.proposalId }} className="underline">
            Review the proposal
          </Link>
        </p>
      ) : null}
      {run.state === "nothing" ? <p>Nothing to change: {run.reason}</p> : null}
      {run.state === "failed" ? <p className="text-destructive">{run.reason}</p> : null}
    </div>
  );
}
