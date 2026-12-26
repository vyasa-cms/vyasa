import * as React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { BulkRepairs } from "@/components/assistant/BulkRepairs";
import { SearchRepairs } from "@/components/assistant/SearchRepairs";
import { useAssistant } from "@/components/assistant/useAssistant";
import { WritingPanel } from "@/components/assistant/WritingPanel";
import { TestRouter } from "./TestRouter";

vi.mock("@/api/client", () => ({
  api: {
    assistantState: vi.fn(),
    askWriting: vi.fn(),
    askSearchRepairs: vi.fn(),
    assistantRequest: vi.fn(),
  },
}));

const mocked = api as unknown as Record<
  "assistantState" | "askWriting" | "askSearchRepairs" | "assistantRequest",
  ReturnType<typeof vi.fn>
>;

function show(ui: React.ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <TestRouter>{ui}</TestRouter>
    </QueryClientProvider>,
  );
}

beforeEach(() => {
  vi.resetAllMocks();
  mocked.askWriting.mockResolvedValue({ id: "3" });
  mocked.askSearchRepairs.mockResolvedValue({ id: "4" });
  mocked.assistantState.mockResolvedValue({ read_hash: "h" });
  mocked.assistantRequest.mockResolvedValue({ id: "3", status: "done", proposal_id: "9", note: null });
});

describe("WritingPanel", () => {
  it("asks for an edit of the selected blocks and links to the proposal", async () => {
    show(<WritingPanel postId="1" readHash="h" dirty={false} span={{ start: 1, len: 2 }} />);
    await userEvent.selectOptions(await screen.findByLabelText("Kind of edit"), "shorten");
    await userEvent.click(screen.getByRole("button", { name: "Ask for an edit" }));
    expect(mocked.askWriting).toHaveBeenCalledWith("1", {
      kind: "shorten",
      text: "Make this shorter.",
      span: { start: 1, len: 2 },
      read_hash: "h",
    });
    const link = await screen.findByRole("link", { name: "Review the proposal" });
    expect(link).toHaveAttribute("href", expect.stringContaining("review="));
  });

  it("needs words to write at a caret, but not to continue", async () => {
    show(<WritingPanel postId="1" readHash="h" dirty={false} span={{ start: 2, len: 0 }} />);
    expect(await screen.findByRole("button", { name: "Write here" })).toBeDisabled();
    await userEvent.click(screen.getByRole("button", { name: "Continue" }));
    expect(mocked.askWriting).toHaveBeenCalledWith("1", expect.objectContaining({ kind: "continue" }));
  });

  it("asks for a save first", async () => {
    show(<WritingPanel postId="1" readHash="h" dirty span={{ start: 0, len: 1 }} />);
    expect(await screen.findByText(/Save the post first/)).toBeInTheDocument();
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
  });

  it("can stop waiting for a running request", async () => {
    mocked.assistantRequest.mockResolvedValue({ id: "3", status: "running", proposal_id: null, note: null });
    show(<WritingPanel postId="1" readHash="h" dirty={false} span={{ start: 0, len: 1 }} />);
    await userEvent.click(await screen.findByRole("button", { name: "Ask for an edit" }));
    await userEvent.click(await screen.findByRole("button", { name: "Stop waiting" }));
    expect(screen.queryByText("Working…")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Ask for an edit" })).toBeEnabled();
  });
});

describe("WritingPanel, when it cannot ask", () => {
  it("asks for an update of a live post", async () => {
    show(<WritingPanel postId="1" readHash="h" dirty live span={null} />);
    expect(await screen.findByText(/Update the post first/)).toBeInTheDocument();
  });

  it("points to the visual editor", async () => {
    show(<WritingPanel postId="1" readHash="h" dirty={false} visual={false} span={null} />);
    expect(await screen.findByText(/Switch to the visual editor/)).toBeInTheDocument();
  });

  it("forgets a request stopped while it was still being sent", async () => {
    let answer: (v: { id: string }) => void = () => {};
    mocked.askWriting.mockReturnValue(new Promise((resolve) => (answer = resolve)));
    show(<WritingPanel postId="1" readHash="h" dirty={false} span={{ start: 0, len: 1 }} />);
    await userEvent.click(await screen.findByRole("button", { name: "Ask for an edit" }));
    await userEvent.click(await screen.findByRole("button", { name: "Stop waiting" }));
    await act(async () => answer({ id: "3" }));
    expect(screen.queryByText("Working…")).not.toBeInTheDocument();
    expect(mocked.assistantRequest).not.toHaveBeenCalled();
  });
});

describe("SearchRepairs", () => {
  it("says why there is nothing to repair", async () => {
    mocked.assistantRequest.mockResolvedValue({ id: "4", status: "done", proposal_id: null, note: "no findings" });
    show(<SearchRepairs postId="1" readHash="h" dirty={false} />);
    await userEvent.click(await screen.findByRole("button", { name: "Suggest repairs" }));
    expect(await screen.findByText("Nothing to change: no findings")).toBeInTheDocument();
  });

  it("shows why a request was refused", async () => {
    mocked.askSearchRepairs.mockRejectedValue(new Error("the post changed"));
    show(<SearchRepairs postId="1" readHash="h" dirty={false} />);
    await userEvent.click(await screen.findByRole("button", { name: "Suggest repairs" }));
    expect(await screen.findByText("the post changed")).toBeInTheDocument();
  });
});

describe("BulkRepairs", () => {
  it("asks once for each post, even in strict mode", async () => {
    show(
      <React.StrictMode>
        <BulkRepairs posts={[{ id: "1", title: "One" }, { id: "2", title: "Two" }]} onClose={() => {}} />
      </React.StrictMode>,
    );
    await waitFor(() =>
      expect(screen.getAllByRole("link", { name: "Review the proposal" })).toHaveLength(2),
    );
    expect(mocked.askSearchRepairs.mock.calls).toEqual([["1", "h"], ["2", "h"]]);
  });
});

function Probe({ saved }: { saved: string }) {
  const a = useAssistant("1", saved);
  return <p>{a.available ? `on ${a.readHash}` : "off"}</p>;
}

describe("useAssistant", () => {
  it("is off where the routes refuse", async () => {
    mocked.assistantState.mockRejectedValue(new Error("not found"));
    show(<Probe saved="a" />);
    expect(await screen.findByText("off")).toBeInTheDocument();
  });
});
