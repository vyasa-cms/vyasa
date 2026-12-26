import * as React from "react";
import { createFileRoute } from "@tanstack/react-router";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ListChecks } from "lucide-react";
import { api, type ProposalResponse } from "@/api/client";
import { Button } from "@/components/ui/button";
import { DataList, type Column } from "@/components/ui/data-list";
import { Modal } from "@/components/ui/dialog";
import {
  Chip,
  EmptyState,
  Field,
  PageHeader,
} from "@/components/ui/primitives";
import { notify } from "@/components/ui/toast";
import { formatRelative } from "@/routes/_auth/index";
import { cn } from "@/lib/utils";

export const Route = createFileRoute("/_auth/proposals/")({
  // `?review=12` opens that proposal, for links from where it was asked for.
  validateSearch: (search: Record<string, unknown>): { review?: string } =>
    typeof search.review === "string" || typeof search.review === "number"
      ? { review: String(search.review) }
      : {},
  component: ReviewRoute,
});

function ReviewRoute() {
  const { review } = Route.useSearch();
  return <ProposalsPage key={review} review={review} />;
}

type Status = "pending" | "accepted" | "rejected";

const TABS: { value: Status; label: string }[] = [
  { value: "pending", label: "Pending" },
  { value: "accepted", label: "Accepted" },
  { value: "rejected", label: "Rejected" },
];

const TASKS: Record<string, string> = {
  writing: "Writing",
  seo: "SEO",
  aeo: "Answer engines",
  access: "Accessibility",
  audit: "Audit",
  docs_sync: "Docs sync",
  analytics: "Analytics",
};

function targetLabel(p: ProposalResponse): string {
  if (p.target_kind === "option") return `Setting ${p.target_key ?? ""}`;
  return `${p.target_kind === "term" ? "Term" : "Post"} #${p.target_id ?? ""}`;
}

function show(value: unknown): string {
  if (value === null || value === undefined) return "(empty)";
  return typeof value === "string" ? value : JSON.stringify(value, null, 2);
}

export function ProposalsPage({ review }: { review?: string } = {}) {
  const queryClient = useQueryClient();
  const [status, setStatus] = React.useState<Status>("pending");
  // The `before` cursor of each page visited; the last one is shown.
  const [cursors, setCursors] = React.useState<(string | undefined)[]>([
    undefined,
  ]);
  const [open, setOpen] = React.useState<{ id: string; summary?: string } | null>(
    review === undefined ? null : { id: review },
  );
  const before = cursors[cursors.length - 1];

  const list = useQuery({
    queryKey: ["proposals", status, before],
    queryFn: () => api.listProposals({ status, before }),
  });
  const rows = list.data?.proposals ?? [];
  const next = list.data?.next;

  const columns: Column<ProposalResponse>[] = [
    {
      key: "summary",
      header: "Change",
      primary: true,
      render: (p) => (
        <button
          type="button"
          onClick={() => setOpen(p)}
          className="block w-full min-w-0 text-left"
        >
          <span className="block truncate hover:underline">{p.summary}</span>
        </button>
      ),
    },
    {
      key: "target",
      header: "On",
      width: "11rem",
      hideBelow: "sm",
      render: (p) => (
        <span className="truncate text-muted-foreground">{targetLabel(p)}</span>
      ),
    },
    {
      key: "task",
      header: "Task",
      width: "8rem",
      hideBelow: "md",
      render: (p) => (
        <Chip dot={false}>{TASKS[p.task_kind] ?? p.task_kind}</Chip>
      ),
    },
    {
      key: "when",
      header: "Proposed",
      width: "8rem",
      hideBelow: "md",
      render: (p) => (
        <span className="text-muted-foreground">
          {formatRelative(p.created_at)}
        </span>
      ),
    },
  ];

  return (
    <div className="space-y-4 sm:space-y-5">
      <PageHeader
        title="Proposals"
        description="Changes suggested to your site. Nothing is written until you accept it."
      />

      <div
        role="group"
        aria-label="Proposal status"
        className="scrollbar-thin -mx-3 flex gap-1 overflow-x-auto px-3 sm:mx-0 sm:px-0"
      >
        {TABS.map((tab) => (
          <button
            key={tab.value}
            type="button"
            aria-pressed={status === tab.value}
            onClick={() => {
              setStatus(tab.value);
              setCursors([undefined]);
            }}
            className={cn(
              "touch-target shrink-0 rounded-md px-3 py-1.5 text-sm transition-colors",
              status === tab.value
                ? "bg-primary text-primary-foreground font-medium"
                : "text-muted-foreground hover:bg-accent hover:text-foreground",
            )}
          >
            {tab.label}
          </button>
        ))}
      </div>

      <DataList
        rows={rows}
        columns={columns}
        rowKey={(p) => p.id}
        isLoading={list.isPending}
        error={list.error}
        rowActions={(p) => (
          <Button
            size="sm"
            variant="outline"
            onClick={() => setOpen(p)}
            aria-label={`Review: ${p.summary}`}
          >
            Review
          </Button>
        )}
        empty={
          <EmptyState
            icon={ListChecks}
            title={
              // Rows the user may not review are left out of a page.
              next != null
                ? "Nothing on this page for you, see older"
                : status === "pending"
                  ? "Nothing waiting for review"
                  : `No ${status} proposals`
            }
          />
        }
      />

      {cursors.length > 1 || next != null ? (
        <div className="flex justify-end gap-2">
          <Button
            size="sm"
            variant="outline"
            disabled={cursors.length === 1}
            onClick={() => setCursors(cursors.slice(0, -1))}
          >
            Newer
          </Button>
          <Button
            size="sm"
            variant="outline"
            disabled={next == null}
            onClick={() => setCursors([...cursors, String(next)])}
          >
            Older
          </Button>
        </div>
      ) : null}

      {open === null ? null : (
        <Review
          key={open.id}
          id={open.id}
          summary={open.summary}
          onClose={() => setOpen(null)}
          onDecided={() => {
            // A slow decision must not close a proposal opened since.
            setOpen((now) => (now?.id === open.id ? null : now));
            // An accepted change must not be overwritten by an editor or a
            // settings form that opens on what it had cached before.
            for (const queryKey of [["post"], ["options"], ["terms"]]) {
              queryClient.removeQueries({ queryKey });
            }
            for (const queryKey of [["posts"], ["post-tree"], ["proposals"]]) {
              void queryClient.invalidateQueries({ queryKey });
            }
          }}
        />
      )}
    </div>
  );
}

function Review({
  id,
  summary,
  onClose,
  onDecided,
}: {
  id: string;
  summary?: string;
  onClose: () => void;
  onDecided: () => void;
}) {
  const [reason, setReason] = React.useState("");
  const detail = useQuery({
    queryKey: ["proposals", "detail", id],
    queryFn: () => api.getProposal(id),
    staleTime: 0,
  });
  const accept = useMutation({
    mutationFn: () => api.acceptProposal(id),
    onSuccess: () => {
      notify.success("Change accepted");
      onDecided();
    },
    onError: (e) => {
      notify.error("Couldn't accept the change", e);
      // A refusal usually means the target moved: show it as it is now.
      void detail.refetch();
    },
  });
  const reject = useMutation({
    mutationFn: () => api.rejectProposal(id, reason.trim()),
    onSuccess: () => {
      notify.success("Proposal rejected");
      onDecided();
    },
    onError: (e) => {
      notify.error("Couldn't reject the proposal", e);
      // It may have been decided by someone else.
      void detail.refetch();
    },
  });

  const proposal = detail.data?.proposal;
  const pending = proposal?.status === "pending";
  const moved = detail.data?.moved === true;
  const current = (detail.data?.current ?? null) as Record<
    string,
    unknown
  > | null;
  const change = (proposal?.change ?? {}) as Record<string, unknown>;
  const busy = accept.isPending || reject.isPending;
  const fields = Object.entries(change).map(([name, value]) => (
    <section key={name} aria-label={name} className="space-y-1">
      <h3 className="font-medium">{name}</h3>
      <div className="grid gap-2 md:grid-cols-2">
        {pending ? <Value label="Now" value={current?.[name]} /> : null}
        <Value label="Proposed" value={value} />
      </div>
    </section>
  ));

  return (
    <Modal
      open
      onClose={onClose}
      title={
        proposal?.task_kind === "seo" ? "Search repairs" : (summary ?? proposal?.summary ?? "Proposal")
      }
      description={
        proposal === undefined
          ? undefined
          : `${targetLabel(proposal)} · ${TASKS[proposal.task_kind] ?? proposal.task_kind}`
      }
      size="lg"
      footer={
        pending ? (
          <>
            <Button
              variant="outline"
              disabled={busy || reason.trim() === ""}
              onClick={() => reject.mutate()}
            >
              Reject
            </Button>
            <Button disabled={busy || moved} onClick={() => accept.mutate()}>
              Accept
            </Button>
          </>
        ) : null
      }
    >
      {detail.isPending ? (
        <p className="text-sm text-muted-foreground">Loading…</p>
      ) : null}
      {detail.error ? (
        <p role="alert" className="text-sm text-destructive">
          Couldn't load this proposal.
        </p>
      ) : null}
      {proposal === undefined ? null : (
        <div className="space-y-4 text-sm">
          {pending && moved ? (
            <p
              role="alert"
              className="rounded-md border border-warning bg-warning-subtle px-3 py-2"
            >
              {current === null
                ? "What this would change no longer exists."
                : "This changed after the proposal was made, so it can no longer be accepted. Reject it and ask for a new one."}
            </p>
          ) : null}
          {proposal.task_kind === "seo" ? (
            <>
              <ul aria-label="Repairs" className="list-disc space-y-1 pl-5">
                {proposal.summary.split("\n").map((line, i) => (
                  <li key={i} className="break-words">{line}</li>
                ))}
              </ul>
              <details>
                <summary className="cursor-pointer text-muted-foreground">Full change</summary>
                <div className="mt-2 space-y-4">{fields}</div>
              </details>
            </>
          ) : (
            fields
          )}
          {pending ? (
            <Field label="Reason for rejecting" htmlFor="reject-reason">
              <textarea
                id="reject-reason"
                value={reason}
                onChange={(e) => setReason(e.target.value)}
                rows={2}
                className="w-full rounded-md border bg-background px-3 py-2 text-sm"
              />
            </Field>
          ) : null}
          {proposal.reject_reason ? (
            <p>Rejected: {proposal.reject_reason}</p>
          ) : null}
        </div>
      )}
    </Modal>
  );
}

function Value({ label, value }: { label: string; value: unknown }) {
  return (
    <div className="min-w-0 rounded-md border">
      <p className="border-b px-3 py-1 text-xs text-muted-foreground">
        {label}
      </p>
      <pre className="max-h-48 overflow-auto whitespace-pre-wrap break-words px-3 py-2 font-sans">
        {show(value)}
      </pre>
    </div>
  );
}
