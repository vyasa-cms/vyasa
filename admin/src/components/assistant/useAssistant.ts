import * as React from "react";
import { useMutation, useQuery } from "@tanstack/react-query";
import { api, type AssistantRequest } from "@/api/client";

/**
 * The fingerprint of the saved post, asked for again whenever `saved` changes.
 * The routes answer 404 where the assistant is off and 403 to someone who may
 * not edit the post, so no answer means no assistant.
 */
export function useAssistant(postId: string | undefined, saved: unknown) {
  const [version, setVersion] = React.useState(0);
  const last = React.useRef(saved);
  React.useEffect(() => {
    if (last.current === saved) return;
    last.current = saved;
    setVersion((v) => v + 1);
  }, [saved]);
  const state = useQuery({
    queryKey: ["assistant", postId, version],
    enabled: postId !== undefined,
    queryFn: () => api.assistantState(postId as string),
    retry: false,
    staleTime: Infinity,
    gcTime: 0,
    placeholderData: (previous) => previous,
  });
  return {
    available: state.data !== undefined,
    readHash: state.isPlaceholderData ? undefined : state.data?.read_hash,
  };
}

export type Run =
  | { state: "idle" }
  | { state: "running" }
  | { state: "proposed"; proposalId: string }
  | { state: "nothing"; reason: string }
  | { state: "failed"; reason: string };

function outcome(row: AssistantRequest): Run {
  if (row.status === "failed") return { state: "failed", reason: row.note ?? "The request failed." };
  if (row.status !== "done") return { state: "running" };
  return row.proposal_id === null
    ? { state: "nothing", reason: row.note ?? "The assistant made no change." }
    : { state: "proposed", proposalId: String(row.proposal_id) };
}

/** One request about a post, from asking to its outcome. */
export function useRequest(postId: string) {
  const [id, setId] = React.useState<number | string | null>(null);
  // Counts asks and stops, so an answer nobody waits for is dropped.
  const current = React.useRef(0);
  const ask = useMutation({
    mutationFn: async (send: () => Promise<{ id: number | string }>) => {
      const mine = current.current;
      const queued = await send();
      return { id: queued.id, mine };
    },
    onSuccess: ({ id: queued, mine }) => {
      if (mine === current.current) setId(queued);
    },
  });
  const poll = useQuery({
    queryKey: ["assistant-request", postId, String(id)],
    enabled: id !== null,
    queryFn: () => api.assistantRequest(postId, id as number | string),
    refetchInterval: (query) => {
      const status = query.state.data?.status;
      return status === "done" || status === "failed" ? false : 2000;
    },
  });

  let run: Run = { state: "idle" };
  if (ask.isPending) run = { state: "running" };
  else if (ask.isError) run = { state: "failed", reason: ask.error.message };
  else if (id !== null) {
    if (poll.data !== undefined) run = outcome(poll.data);
    else run = poll.isError ? { state: "failed", reason: poll.error.message } : { state: "running" };
  }

  return {
    run,
    ask: (send: () => Promise<{ id: number | string }>) => {
      current.current += 1;
      setId(null);
      ask.mutate(send);
    },
    /** Forgets the request. The server has no way to stop one. */
    stop: () => {
      current.current += 1;
      setId(null);
      ask.reset();
    },
  };
}
