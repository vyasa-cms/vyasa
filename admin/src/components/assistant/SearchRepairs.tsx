import { api } from "@/api/client";
import { Button } from "@/components/ui/button";
import { RunState } from "./RunState";
import { useRequest } from "./useAssistant";

/** "Suggest repairs" for the post being edited. */
export function SearchRepairs({
  postId,
  readHash,
  dirty,
}: {
  postId: string;
  readHash: string | undefined;
  dirty: boolean;
}) {
  const { run, ask, stop } = useRequest(postId);
  return (
    <div className="space-y-2">
      {dirty ? (
        <p className="text-xs">Save the post first: the assistant reads the saved post.</p>
      ) : (
        <Button
          type="button"
          size="sm"
          variant="outline"
          disabled={readHash === undefined || run.state === "running"}
          onClick={() => ask(() => api.askSearchRepairs(postId, readHash as string))}
        >
          Suggest repairs
        </Button>
      )}
      <RunState run={run} onStop={stop} />
    </div>
  );
}
