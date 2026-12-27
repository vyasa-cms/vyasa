import * as React from "react";
import { createFileRoute, Link } from "@tanstack/react-router";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowRight, ChevronRight, ListChecks } from "lucide-react";
import { api, ApiError, type AdminPlan } from "@/api/client";
import { Button } from "@/components/ui/button";
import { Chip, EmptyState, ErrorNote, Field, PageHeader, Panel, Skeleton } from "@/components/ui/primitives";
import {
  answered, countOf, groupPreview, isBusy, LATEST_PLAN, lengthOf, MAX_REQUEST, outcomes, type PlanLine, type ShownResult,
} from "@/lib/admin-plans";
import { forgetChangedContent } from "@/lib/use-admin-plan-run";
import { cn } from "@/lib/utils";

/** With more items than this the preview starts folded, one line per step. */
const FOLD_OVER = 20;

const TEXTAREA = "w-full rounded-md border bg-background px-3 py-2 text-sm";

export const Route = createFileRoute("/_auth/admin-plans/")({ component: AdminPlansPage });

/**
 * Ask for a change in plain words, see what it would do, then accept it.
 * Everything a plan holds (titles, values, reasons) is text people or a
 * model wrote, so it is only ever rendered as text.
 */
export function AdminPlansPage() {
  const queryClient = useQueryClient();
  const latest = useQuery({
    queryKey: LATEST_PLAN,
    queryFn: () => api.latestAdminPlan(),
    retry: false,
    refetchInterval: (query) => (isBusy(query.state.data?.latest) ? 2000 : false),
  });
  const plan = latest.data?.latest ?? null;

  const show = async (next: AdminPlan | null) => {
    // A poll that left before this answer must not put the old state back.
    await queryClient.cancelQueries({ queryKey: LATEST_PLAN });
    if (next !== null) queryClient.setQueryData(LATEST_PLAN, { latest: next });
    await queryClient.invalidateQueries({ queryKey: LATEST_PLAN });
  };

  const ask = useMutation({
    mutationFn: (request: string) => api.askAdminPlan(request),
    onSuccess: () => show(null),
  });
  const accept = useMutation({
    mutationFn: (v: { id: string; confirmPermanent: boolean }) => api.acceptAdminPlan(v.id, v.confirmPermanent),
    onSuccess: (next) => show(next),
    // It ended or expired meanwhile: show what it is now.
    onError: () => show(null),
  });
  const discard = useMutation({
    mutationFn: (id: string) => api.discardAdminPlan(id),
    onSettled: () => show(null),
  });

  // The run may have changed anything on the lists; editors must not open
  // on a copy from before it.
  const finished = plan !== null && (plan.status === "done" || plan.status === "stopped") ? plan.id : null;
  React.useEffect(() => {
    if (finished === null) return;
    forgetChangedContent(queryClient);
  }, [finished, queryClient]);

  const header = (
    <PageHeader
      title="Ask for a change"
      description="Say what you want changed. You see every change first, and nothing happens until you accept."
    />
  );

  if (latest.isError && plan === null) {
    const off = latest.error instanceof ApiError && latest.error.status === 404;
    return (
      <div className="space-y-4 sm:space-y-5">
        {header}
        {off ? (
          <EmptyState
            icon={ListChecks}
            title="The assistant is off"
            description="Whoever runs this site's server can turn it on."
          />
        ) : (
          <ErrorNote title="Couldn't load your last request" error={latest.error} onRetry={() => void latest.refetch()} />
        )}
      </div>
    );
  }

  const busy = isBusy(plan);
  // The request was taken, but reading it back failed: `plan` is an older one.
  const unseen = latest.isError && ask.isSuccess && plan !== null && plan.id !== ask.data.id;
  const asked = plan?.status === "question" ? plan : null;
  return (
    <div className="space-y-4 sm:space-y-5">
      {header}
      {latest.isPending ? (
        <Skeleton className="h-40 w-full" />
      ) : (
        <>
          <RequestForm
            // A new plan starts with an empty box, a failed post keeps its text.
            key={plan?.id ?? "first"}
            asked={asked}
            busy={busy || unseen || ask.isPending || accept.isPending || discard.isPending}
            error={ask.error}
            onAsk={(text) => {
              accept.reset();
              discard.reset();
              ask.mutate(text);
            }}
          />
          {unseen ? (
            <ErrorNote
              title="Your request was sent, but couldn't be loaded"
              error={latest.error}
              onRetry={() => void latest.refetch()}
            />
          ) : null}
          <p role="status" className="sr-only">{plan === null ? "" : statusText(plan)}</p>
          {plan !== null && asked === null && !unseen ? (
            <PlanView
              key={plan.id}
              plan={plan}
              working={accept.isPending || discard.isPending || ask.isPending}
              error={accept.error ?? discard.error}
              onAccept={(confirmPermanent) => accept.mutate({ id: plan.id, confirmPermanent })}
              onDiscard={() => discard.mutate(plan.id)}
            />
          ) : null}
        </>
      )}
    </div>
  );
}

/** The one text box: a request, or the answer to the question asked back. */
function RequestForm({ asked, busy, error, onAsk }: {
  asked: AdminPlan | null;
  busy: boolean;
  error: unknown;
  onAsk: (text: string) => void;
}) {
  const [text, setText] = React.useState("");
  // The question and the request before it count towards the limit, so a long request can leave
  // no room to answer. The person can then drop the question and send a shorter request.
  const [startOver, setStartOver] = React.useState(false);
  const question = startOver ? null : (asked?.question ?? null);
  const full = asked !== null && question !== null ? answered(asked.request, question.question, text) : text.trim();
  const over = lengthOf(full) - MAX_REQUEST;
  return (
    <Panel>
      <form
        className="space-y-3"
        onSubmit={(e) => {
          e.preventDefault();
          if (text.trim() !== "" && over <= 0 && !busy) onAsk(full);
        }}
      >
        {asked !== null && question !== null ? (
          <div className="space-y-2 text-sm">
            <p className="whitespace-pre-wrap break-words text-muted-foreground">You asked: {asked.request}</p>
            <p id="plan-question" className="whitespace-pre-wrap break-words font-medium">{question.question}</p>
            {question.readings.length > 0 ? (
              <div role="group" aria-labelledby="plan-question" className="flex flex-wrap gap-2">
                {question.readings.map((reading, i) => (
                  <Button
                    key={i}
                    type="button"
                    variant="outline"
                    size="sm"
                    className="h-auto max-w-full whitespace-normal py-1.5 text-left wrap-anywhere"
                    onClick={() => setText(reading)}
                  >
                    {reading}
                  </Button>
                ))}
              </div>
            ) : null}
          </div>
        ) : null}
        <Field
          label={question === null ? "What should change?" : "Your answer"}
          htmlFor="plan-request"
          hint={question === null ? "For example: pin the sports day post, or approve the comments waiting on it." : undefined}
          error={over > 0 ? `Too long by ${over} ${over === 1 ? "character" : "characters"}.` : undefined}
        >
          <textarea
            id="plan-request"
            rows={3}
            value={text}
            onChange={(e) => setText(e.target.value)}
            className={TEXTAREA}
          />
        </Field>
        {error ? <ErrorNote title="Couldn't send your request" error={error} /> : null}
        <div className="flex flex-wrap gap-2">
          <Button type="submit" disabled={busy || text.trim() === "" || over > 0}>
            {question === null ? "Show me the changes" : "Send answer"}
          </Button>
          {question !== null && asked !== null ? (
            <Button
              type="button"
              variant="outline"
              onClick={() => {
                setStartOver(true);
                setText(asked.request);
              }}
            >
              Start a new request
            </Button>
          ) : null}
        </div>
      </form>
    </Panel>
  );
}

function PlanView({ plan, working, error, onAccept, onDiscard }: {
  plan: AdminPlan;
  working: boolean;
  error: unknown;
  onAccept: (confirmPermanent: boolean) => void;
  onDiscard: () => void;
}) {
  const [confirmed, setConfirmed] = React.useState(false);
  const permanent = plan.preview.filter((line) => line.cannot_be_undone).length;
  const ready = plan.status === "ready";
  const ran = plan.status === "running" || plan.status === "done" || plan.status === "stopped";
  return (
    <Panel title="Your last request" testId="plan">
      <div className="space-y-4 text-sm">
        <p className="whitespace-pre-wrap break-words text-muted-foreground">{plan.request}</p>
        {/* Screen readers get this from the status line of the page. */}
        <p aria-hidden="true" className="font-medium">{statusText(plan)}</p>
        {plan.reason ? (
          <p
            data-testid="plan-reason"
            className={cn(
              "whitespace-pre-wrap break-words",
              ready && "rounded-md border border-warning bg-warning-subtle px-3 py-2",
            )}
          >
            {ready ? "The last try did not run: " : ""}{plan.reason}
          </p>
        ) : null}
        {ready ? <Preview plan={plan} /> : null}
        {ran ? <Results plan={plan} /> : null}
        {error ? <ErrorNote title="That did not go through" error={error} /> : null}
        {ready ? (
          <div className="space-y-3 border-t pt-4">
            {permanent > 0 ? (
              <label className="flex items-start gap-2">
                <input
                  type="checkbox"
                  className="mt-0.5 h-4 w-4 shrink-0 accent-primary"
                  checked={confirmed}
                  onChange={(e) => setConfirmed(e.target.checked)}
                />
                <span>
                  I understand that {permanent === 1 ? "one of these changes" : `${permanent} of these changes`} cannot be undone.
                </span>
              </label>
            ) : null}
            <div className="flex flex-wrap gap-2">
              {/* Outside any form, so Enter in the text box never presses it. */}
              <Button
                type="button"
                disabled={working || (permanent > 0 && !confirmed)}
                onClick={() => onAccept(permanent > 0 && confirmed)}
              >
                Change {countOf(plan.preview)}
              </Button>
              <Button type="button" variant="outline" disabled={working} onClick={onDiscard}>Discard</Button>
            </div>
            <p className="text-xs text-muted-foreground">
              You can accept until {new Date(plan.expires_at).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}.
            </p>
          </div>
        ) : null}
      </div>
    </Panel>
  );
}

function Preview({ plan }: { plan: AdminPlan }) {
  const groups = groupPreview(plan);
  const folds = plan.preview.length > FOLD_OVER;
  const [open, setOpen] = React.useState<ReadonlySet<number>>(new Set());
  const allOpen = groups.every((g) => open.has(g.step));
  const toggle = (step: number) => {
    const next = new Set(open);
    if (!next.delete(step)) next.add(step);
    setOpen(next);
  };
  return (
    <div className="space-y-3">
      {folds ? (
        <div className="flex flex-wrap items-center justify-between gap-2">
          <p>{countOf(plan.preview)} in {groups.length} {groups.length === 1 ? "step" : "steps"}</p>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => setOpen(allOpen ? new Set() : new Set(groups.map((g) => g.step)))}
          >
            {allOpen ? "Close all" : "Open all"}
          </Button>
        </div>
      ) : null}
      <ol className="space-y-3">
        {groups.map((group) => {
          const shown = !folds || open.has(group.step);
          const heading = `Step ${group.step}: ${countOf(group.lines.map((l) => l.line))}`;
          const permanent = group.lines.some((l) => l.line.cannot_be_undone);
          return (
            <li key={group.step} className="rounded-md border">
              {folds ? (
                <button
                  type="button"
                  aria-expanded={shown}
                  onClick={() => toggle(group.step)}
                  className="flex min-h-11 w-full items-center gap-2 px-3 py-2 text-left font-medium"
                >
                  <ChevronRight aria-hidden="true" className={cn("h-4 w-4 shrink-0", shown && "rotate-90")} />
                  {heading}
                  {permanent ? <Chip tone="danger" className="shrink-0">Cannot be undone</Chip> : null}
                </button>
              ) : (
                <h3 className="px-3 py-2 font-medium">{heading}</h3>
              )}
              {shown ? (
                <ul className="divide-y border-t">
                  {group.lines.map(({ key, line, alsoIn }) => <PreviewLine key={key} line={line} alsoIn={alsoIn} />)}
                </ul>
              ) : null}
            </li>
          );
        })}
      </ol>
    </div>
  );
}

function PreviewLine({ line, alsoIn }: { line: PlanLine; alsoIn: number[] }) {
  return (
    <li className="space-y-1 px-3 py-2">
      <div className="flex flex-wrap items-center gap-2">
        <ItemLink kind={line.kind} id={line.id ?? null} title={line.title} />
        {line.cannot_be_undone ? <Chip tone="danger">Cannot be undone</Chip> : null}
      </div>
      <p className="flex flex-wrap items-center gap-x-2 break-words">
        <span className="sr-only">Now: </span>
        <span className="min-w-0 break-words text-muted-foreground">{line.now || "nothing"}</span>
        <ArrowRight aria-hidden="true" className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
        <span className="sr-only">Will be: </span>
        <span className="min-w-0 break-words">{line.will_be || "nothing"}</span>
      </p>
      {line.note ? <p className="break-words text-xs text-muted-foreground">{line.note}</p> : null}
      {alsoIn.length > 0 ? (
        <p className="text-xs text-muted-foreground">
          Also changed in {alsoIn.length === 1 ? "step" : "steps"} {alsoIn.join(", ")}.
        </p>
      ) : null}
    </li>
  );
}

function Results({ plan }: { plan: AdminPlan }) {
  return (
    <div className="space-y-4">
      {outcomes(plan).map((group) => (
        <section key={group.outcome} aria-label={group.label} className="space-y-1">
          <h3><Chip tone={group.tone}>{group.label}: {group.results.length}</Chip></h3>
          <ul className="divide-y rounded-md border">
            {group.results.map((shown, i) => <ResultLine key={i} shown={shown} />)}
          </ul>
        </section>
      ))}
    </div>
  );
}

function ResultLine({ shown: { result, title } }: { shown: ShownResult }) {
  return (
    <li className="space-y-1 px-3 py-2">
      <div className="flex flex-wrap items-center gap-x-2">
        <ItemLink kind={result.kind} id={result.id ?? null} title={title} />
        <span className="text-xs text-muted-foreground">Step {result.step}</span>
      </div>
      {result.error ? <p className="break-words text-destructive">{result.error}</p> : null}
    </li>
  );
}

/** Where the item is worked on. Terms and comments have only their list. */
function ItemLink({ kind, id, title }: { kind: string; id: string | null; title: string }) {
  const text = title.trim() === "" ? "(no title)" : title;
  const className = "min-w-0 break-words font-medium underline underline-offset-2";
  if (kind === "post" && id !== null) {
    return <Link to="/posts/$postId" params={{ postId: id }} className={className}>{text}</Link>;
  }
  if (kind === "comment") return <Link to="/comments" className={className}>{text}</Link>;
  if (kind === "term") return <Link to="/taxonomy" className={className}>{text}</Link>;
  return <span className="min-w-0 break-words font-medium">{text}</span>;
}

function statusText(plan: AdminPlan): string {
  switch (plan.status) {
    case "queued":
    case "asking":
      return "Working out the changes…";
    case "ready":
      return `Ready for you to check: ${countOf(plan.preview)}. Nothing has changed yet.`;
    case "question":
      return "There is a question for you.";
    case "refused":
      return "This cannot be done. Nothing was changed.";
    case "nothing":
      return "There is nothing to change.";
    case "failed":
      return "Your request could not be worked out. Nothing was changed.";
    case "running": {
      const left = plan.results.filter((r) => r.outcome === "waiting" || r.outcome === "changing").length;
      return `Making the changes: ${plan.results.length - left} of ${plan.results.length} done…`;
    }
    case "done":
      return plan.results.every((r) => r.outcome === "changed") ? "All changes were made." : "Finished, but not every change was made.";
    case "stopped":
      return "Stopped before the end. Check the list below.";
    case "discarded":
      return "You discarded this. Nothing was changed.";
    case "expired":
      return "This was not accepted in time. Nothing was changed; ask again to get a new preview.";
    default:
      return plan.status;
  }
}
