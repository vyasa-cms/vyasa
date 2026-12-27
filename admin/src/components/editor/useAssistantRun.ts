import * as React from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api, type AssistantPost, type AssistantRequest } from "@/api/client";

/** The server limits how often one address may read. */
const POLL_MS = 1000;

export interface AssistantRun<R> {
  /** The post as the assistant sees it; undefined where there is no assistant. */
  post: AssistantPost | undefined;
  request: AssistantRequest<R> | undefined;
  running: boolean;
  ended: boolean;
  /** The entry was saved after the request was sent. */
  outdated: boolean;
  /** A request can be sent now. */
  ready: boolean;
  error: Error | null;
  start: () => void;
}

/**
 * One request to the post's assistant at a time: sends it with the
 * fingerprint of the saved post and follows it until it ends.
 */
export function useAssistantRun<R>(postId: string, unsaved: boolean, send: (readHash: string) => Promise<{ id: string }>): AssistantRun<R> {
  const client = useQueryClient();
  const post = useQuery({
    queryKey: ["post-assistant", postId],
    queryFn: () => api.assistantPost(postId),
    retry: false,
  });

  // A save changes the fingerprint a request must carry.
  const wasUnsaved = React.useRef(unsaved);
  React.useEffect(() => {
    if (wasUnsaved.current && !unsaved) void client.invalidateQueries({ queryKey: ["post-assistant", postId] });
    wasUnsaved.current = unsaved;
  }, [unsaved, client, postId]);

  const ask = useMutation({ mutationFn: send });
  const request = useQuery({
    queryKey: ["assistant-request", postId, ask.data?.id],
    queryFn: () => api.assistantRequest<R>(postId, ask.data?.id ?? ""),
    enabled: ask.data !== undefined,
    refetchInterval: (query) => {
      if (query.state.status === "error") return false;
      const status = query.state.data?.status;
      return status === "done" || status === "failed" ? false : POLL_MS;
    },
  });

  const ended = request.data?.status === "done" || request.data?.status === "failed";
  const running = ask.isPending || (ask.data !== undefined && !ended && !request.isError);
  const readHash = post.data?.read_hash;
  return {
    post: post.data,
    request: request.data,
    running,
    ended,
    outdated: ask.variables !== undefined && readHash !== undefined && ask.variables !== readHash,
    ready: !running && !unsaved && !post.isFetching && readHash !== undefined,
    error: ask.error ?? request.error,
    start: () => {
      if (readHash !== undefined) ask.mutate(readHash);
    },
  };
}
