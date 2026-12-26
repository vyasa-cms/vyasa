import * as React from "react";
import { api } from "@/api/client";
import { Button } from "@/components/ui/button";
import { Modal } from "@/components/ui/dialog";
import { RunState } from "./RunState";
import { useRequest } from "./useAssistant";

export const BULK_REPAIRS_MAX = 20;

/** Search repairs for several posts: one request and one proposal each. */
export function BulkRepairs({
  posts,
  onClose,
}: {
  posts: { id: string; title: string }[];
  onClose: () => void;
}) {
  return (
    <Modal
      open
      onClose={onClose}
      title="Suggest repairs"
      description="Closing this does not stop the requests; their changes appear under Proposals."
      footer={<Button variant="outline" onClick={onClose}>Close</Button>}
    >
      <ul className="space-y-3 text-sm">
        {posts.map((post) => (
          <Row key={post.id} id={post.id} title={post.title || "(untitled)"} />
        ))}
      </ul>
    </Modal>
  );
}

function Row({ id, title }: { id: string; title: string }) {
  const { run, ask } = useRequest(id);
  const asked = React.useRef(false);
  React.useEffect(() => {
    // Each request costs money: asked once, even if the effect runs twice.
    if (asked.current) return;
    asked.current = true;
    ask(async () => {
      const { read_hash } = await api.assistantState(id);
      return api.askSearchRepairs(id, read_hash);
    });
  }, [ask, id]);
  return (
    <li aria-label={title} className="space-y-1">
      <p className="truncate font-medium">{title}</p>
      <RunState run={run} />
    </li>
  );
}
