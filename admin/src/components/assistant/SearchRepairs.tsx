import { api } from "@/api/client";
import { Button } from "@/components/ui/button";
import { RunState, SaveFirst } from "./RunState";
import { useRequest } from "./useAssistant";

/** "Suggest repairs" for the post being edited. */
export function SearchRepairs({
  postId,
  readHash,
  dirty,
  live = false,
}: {
  postId: string;
  readHash: string | undefined;
  dirty: boolean;
  live?: boolean;
}) {
  const { run, ask, stop } = useRequest(postId);
  return (
    <div className="space-y-2">
      {dirty ? (
        <SaveFirst live={live} />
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
