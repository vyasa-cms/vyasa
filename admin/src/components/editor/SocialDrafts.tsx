import * as React from "react";
import { skipToken, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api, type SocialResult } from "@/api/client";
import { Button } from "@/components/ui/button";
import { notify } from "@/components/ui/toast";
import type { ChromeValue } from "./PostChromeSidebar";

/** The server limits how often one address may read. */
const POLL_MS = 1000;

type FormField = "newsletter_subject" | "newsletter_preview" | "newsletter_summary" | "og_title";

/** Every text, in the order shown. One without a field is for elsewhere: it can only be copied. */
const TEXTS: { part: string; title: string; of: (d: SocialResult["drafts"]) => string; field?: FormField }[] = [
  { part: "x", title: "Post for X", of: (d) => d.x },
  { part: "linkedin", title: "Post for LinkedIn", of: (d) => d.linkedin },
  { part: "newsletter.subject", title: "Newsletter subject", of: (d) => d.newsletter.subject, field: "newsletter_subject" },
  { part: "newsletter.preview", title: "Newsletter preview line", of: (d) => d.newsletter.preview, field: "newsletter_preview" },
  { part: "newsletter.summary", title: "Newsletter summary", of: (d) => d.newsletter.summary, field: "newsletter_summary" },
  { part: "card.title", title: "Card title", of: (d) => d.card.title, field: "og_title" },
  { part: "card.label", title: "Card label", of: (d) => d.card.label },
];

/** A request, and what the entry said when it was made. */
interface Asked {
  id: string;
  about: string;
}

/**
 * Asks the assistant for the texts that announce the entry and shows them.
 * "Use" fills the open form; the entry changes when the person saves it.
 */
export function SocialDrafts({
  postId,
  about,
  unsaved,
  value,
  onChange,
}: {
  postId: string;
  /** All the texts depend on: title, content and address. Not the fields "Use" fills. */
  about: string;
  unsaved: boolean;
  value: ChromeValue;
  onChange: (patch: Partial<ChromeValue>) => void;
}) {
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

  // Kept outside the component: closing the section must not lose a paid run.
  const askedKey = ["social-asked", postId];
  const asked = useQuery<Asked>({ queryKey: askedKey, queryFn: skipToken, staleTime: Infinity, gcTime: Infinity });
  const ask = useMutation({
    mutationFn: async (input: { readHash: string; about: string }) => {
      const queued = await api.askSocial(postId, { read_hash: input.readHash });
      return { id: queued.id, about: input.about };
    },
    onSuccess: (made) => client.setQueryData<Asked>(askedKey, made),
  });
  const id = asked.data?.id;
  const request = useQuery({
    queryKey: ["assistant-request", postId, id],
    queryFn: () => api.assistantRequest<SocialResult>(postId, id ?? ""),
    enabled: id !== undefined,
    refetchInterval: (query) => {
      if (query.state.status === "error") return false;
      const status = query.state.data?.status;
      return status === "done" || status === "failed" ? false : POLL_MS;
    },
  });

  if (!post.data) return null;

  const state = request.data?.status;
  const ended = state === "done" || state === "failed";
  const running = ask.isPending || (id !== undefined && !ended && !request.isError);
  const error = ask.error ?? request.error;
  const readHash = post.data.read_hash;
  const result = request.data?.result;

  return (
    <div className="space-y-2" data-testid="social-drafts">
      <p className="text-xs text-muted-foreground">
        The assistant can write the texts that announce this entry, from what it already says. Nothing is sent or posted.
      </p>
      <Button
        type="button"
        size="sm"
        variant="outline"
        disabled={running || unsaved || post.isFetching}
        onClick={() => ask.mutate({ readHash, about })}
      >
        {running ? "Writing…" : result ? "Write them again" : "Write the texts"}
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
      {!ask.isPending && state === "failed" ? (
        <p role="alert" className="text-xs text-destructive">
          {request.data?.note ?? "The assistant could not finish."}
        </p>
      ) : null}
      {state === "done" && !result ? (
        <p className="whitespace-pre-line text-xs" data-testid="social-note">
          {request.data?.note ?? "Nothing was written."}
        </p>
      ) : null}
      {result ? (
        <>
          {asked.data && asked.data.about !== about ? (
            <p className="text-xs font-medium" data-testid="social-outdated">
              The title, text or address changed after these were written. Check them, or write them again.
            </p>
          ) : null}
          <Texts result={result} value={value} onChange={onChange} />
        </>
      ) : null}
    </div>
  );
}

function Texts({ result, value, onChange }: { result: SocialResult; value: ChromeValue; onChange: (patch: Partial<ChromeValue>) => void }) {
  return (
    <ul className="space-y-3 text-xs">
      {TEXTS.map(({ part, title, of, field }) => {
        const text = of(result.drafts);
        const why = result.left.find((l) => l.part === part)?.why;
        return (
          <li key={part} aria-label={title}>
            <p className="font-medium">{title}</p>
            {text === "" ? (
              <p className="text-muted-foreground">Not written{why ? `: ${why}` : ""}</p>
            ) : (
              <>
                <p className="whitespace-pre-line break-words">{text}</p>
                <div className="mt-1 flex gap-2">
                  {field ? (
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      aria-label={`${buttonLabel(value[field], text)}: ${title}`}
                      disabled={value[field] === text}
                      onClick={() => onChange({ [field]: text })}
                    >
                      {buttonLabel(value[field], text)}
                    </Button>
                  ) : null}
                  <Button type="button" size="sm" variant="outline" aria-label={`Copy: ${title}`} onClick={() => void copy(title, text)}>
                    Copy
                  </Button>
                </div>
              </>
            )}
          </li>
        );
      })}
    </ul>
  );
}

/** Says beforehand that a text already in the field would go. */
function buttonLabel(current: string, text: string): string {
  if (current === text) return "In the form";
  return current.trim() === "" ? "Use" : "Replace";
}

async function copy(title: string, text: string) {
  try {
    await navigator.clipboard.writeText(text);
    notify.success(`${title} copied`);
  } catch (e) {
    // Also when there is no clipboard, as on a site without https.
    notify.error("Couldn't copy; select the text instead", e);
  }
}
