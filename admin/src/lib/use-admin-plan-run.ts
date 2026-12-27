import * as React from "react";
import { useQueryClient, type QueryClient } from "@tanstack/react-query";
import type { AdminPlan } from "@/api/client";

/** A run changes posts and comments, so what was loaded before it is old. */
export function forgetChangedContent(queryClient: QueryClient) {
  for (const key of ["post", "post-terms", "terms"]) queryClient.removeQueries({ queryKey: [key] });
  for (const key of ["posts", "post-tree", "comments"]) void queryClient.invalidateQueries({ queryKey: [key] });
}

/**
 * Forgets the changed content when a run seen here finishes. For the layout,
 * which stays mounted when the user leaves the page during a run.
 */
export function useForgetAfterRun(plan: AdminPlan | null) {
  const queryClient = useQueryClient();
  const running = React.useRef<string | null>(null);
  React.useEffect(() => {
    if (plan?.status === "running") running.current = plan.id;
    else if (plan && running.current === plan.id && (plan.status === "done" || plan.status === "stopped")) {
      running.current = null;
      forgetChangedContent(queryClient);
    }
  }, [plan, queryClient]);
}
