import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { ProposalsPage } from "@/routes/_auth/proposals/index";

vi.mock("@/api/client", () => ({
  api: {
    listProposals: vi.fn(),
    getProposal: vi.fn(),
    acceptProposal: vi.fn(),
    rejectProposal: vi.fn(),
  },
}));

const mocked = api as unknown as Record<
  "listProposals" | "getProposal" | "acceptProposal" | "rejectProposal",
  ReturnType<typeof vi.fn>
>;

const proposal = {
  id: "7",
  target_kind: "post",
  target_id: "1",
  target_key: null,
  task_kind: "writing",
  summary: "Shorter title",
  change: { title: "New title" },
  base: "b",
  status: "pending",
  reject_reason: null,
  created_at: "2026-12-21T10:00:00Z",
  decided_at: null,
};

function makeApp() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return (
    <QueryClientProvider client={client}>
      <ProposalsPage />
    </QueryClientProvider>
  );
}

beforeEach(() => {
  vi.clearAllMocks();
  mocked.listProposals.mockResolvedValue({ proposals: [proposal], next: null });
});

describe("proposal review", () => {
  it("shows the change beside what is there now and accepts it", async () => {
    mocked.getProposal.mockResolvedValue({
      proposal,
      current: { title: "Old title" },
      moved: false,
    });
    mocked.acceptProposal.mockResolvedValue({});
    render(makeApp());
    await userEvent.click(
      await screen.findByRole("button", { name: "Review: Shorter title" }),
    );
    expect(await screen.findByText("Old title")).toBeInTheDocument();
    expect(screen.getByText("New title")).toBeInTheDocument();
    expect(mocked.acceptProposal).not.toHaveBeenCalled();
    await userEvent.click(screen.getByRole("button", { name: "Accept" }));
    await waitFor(() =>
      expect(mocked.acceptProposal).toHaveBeenCalledWith("7"),
    );
  });

  it("will not accept a moved proposal, and rejects only with a reason", async () => {
    mocked.getProposal.mockResolvedValue({
      proposal,
      current: { title: "Someone else's" },
      moved: true,
    });
    mocked.rejectProposal.mockResolvedValue({});
    render(makeApp());
    await userEvent.click(
      await screen.findByRole("button", { name: "Review: Shorter title" }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "can no longer be accepted",
    );
    expect(screen.getByRole("button", { name: "Accept" })).toBeDisabled();
    const reject = screen.getByRole("button", { name: "Reject" });
    expect(reject).toBeDisabled();
    await userEvent.type(
      screen.getByLabelText("Reason for rejecting"),
      " Out of date ",
    );
    await userEvent.click(reject);
    await waitFor(() =>
      expect(mocked.rejectProposal).toHaveBeenCalledWith("7", "Out of date"),
    );
  });
});

describe("search repairs", () => {
  it("shows one line per repair, and opens from a link", async () => {
    const repair = {
      ...proposal,
      task_kind: "seo",
      summary: "Describe image a.png\nLink the words to another post",
      change: { meta: { description: "d" } },
    };
    mocked.getProposal.mockResolvedValue({ proposal: repair, current: { meta: {} }, moved: false });
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(
      <QueryClientProvider client={client}>
        <ProposalsPage review="7" />
      </QueryClientProvider>,
    );
    const lines = await screen.findByRole("list", { name: "Repairs" });
    expect(within(lines).getAllByRole("listitem").map((li) => li.textContent)).toEqual([
      "Describe image a.png",
      "Link the words to another post",
    ]);
    expect(mocked.getProposal).toHaveBeenCalledWith("7");
  });
});
