import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { AnswerEnginePanel } from "@/components/editor/AnswerEnginePanel";
import { TestRouter } from "./TestRouter";

vi.mock("@/api/client", async (importOriginal) => {
  const mod = await importOriginal<{ api: Record<string, unknown> }>();
  return { ...mod, api: { ...mod.api, assistantPost: vi.fn(), askAnswerEngines: vi.fn(), assistantRequest: vi.fn() } };
});

const mocked = vi.mocked(api);
const blocks = [
  { kind: "paragraph", attrs: { text: "Bake the loaf for <b>35 minutes</b>." }, children: [] },
  { kind: "paragraph", attrs: { text: "Cool it on a rack." }, children: [] },
] as never;

function Panel({ unsaved = false, client }: { unsaved?: boolean; client: QueryClient }) {
  return (
    <QueryClientProvider client={client}>
      <AnswerEnginePanel postId="7" blocks={blocks} unsaved={unsaved} />
    </QueryClientProvider>
  );
}

function open(unsaved = false) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <TestRouter>
      <Panel unsaved={unsaved} client={client} />
    </TestRouter>,
  );
}

const button = () => screen.findByRole("button", { name: "Write the missing parts" });

describe("answer engine panel", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocked.assistantPost.mockResolvedValue({ read_hash: "h1", faults: [] });
    mocked.askAnswerEngines.mockResolvedValue({ id: "42" });
  });

  it("shows each text with its source and links to the review", async () => {
    mocked.assistantRequest.mockResolvedValue({
      id: "42", status: "done", proposal_id: "9", note: null,
      result: {
        answer: { text: "Bake it for 35 minutes.", blocks: [1] },
        questions: [{ question: "How do I cool it?", answer: "On a rack.", block: 2 }],
        entry_text: null,
        left: ["llms.txt: already there"],
      },
    });
    open();
    await userEvent.click(await button());
    const result = await screen.findByTestId("answer-engine-result");
    expect(mocked.askAnswerEngines).toHaveBeenCalledWith("7", { read_hash: "h1" });
    expect(screen.getByRole("list", { name: "Sources of: Direct answer" })).toHaveTextContent("Block 1: Bake the loaf for 35 minutes.");
    expect(screen.getByRole("list", { name: "Sources of: How do I cool it?" })).toHaveTextContent("Block 2: Cool it on a rack.");
    expect(result).toHaveTextContent("llms.txt: already there");
    expect(screen.getByRole("link", { name: "Review the proposal" })).toHaveAttribute("href", "/proposals");
  });

  it("gives the reason when nothing was written", async () => {
    mocked.assistantRequest.mockResolvedValue({ id: "42", status: "done", proposal_id: null, note: "It never says how long.", result: null });
    open();
    await userEvent.click(await button());
    expect(await screen.findByTestId("answer-engine-note")).toHaveTextContent("It never says how long.");
    expect(screen.queryByRole("link")).toBeNull();
  });

  it("says why a request was refused or failed", async () => {
    mocked.askAnswerEngines.mockRejectedValueOnce(new Error("the post changed"));
    mocked.assistantRequest.mockResolvedValue({ id: "42", status: "failed", proposal_id: null, note: "no model is set up", result: null });
    open();
    await userEvent.click(await button());
    expect(await screen.findByRole("alert")).toHaveTextContent("the post changed");
    await userEvent.click(await button());
    await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent("no model is set up"));
  });

  it("keeps the texts in sight when no proposal could be stored", async () => {
    mocked.assistantRequest.mockResolvedValue({
      id: "42", status: "failed", proposal_id: null, note: "the post changed",
      result: { answer: { text: "Bake it for 35 minutes.", blocks: [1] }, questions: [], entry_text: null, left: [] },
    });
    open();
    await userEvent.click(await button());
    expect(await screen.findByTestId("answer-engine-result")).toHaveTextContent("Bake it for 35 minutes.");
    expect(screen.getByRole("alert")).toHaveTextContent("the post changed");
    expect(screen.queryByRole("link")).toBeNull();
  });

  it("stops asking for the state once that is refused", async () => {
    mocked.assistantRequest.mockRejectedValue(new Error("too many requests"));
    open();
    await userEvent.click(await button());
    expect(await screen.findByRole("alert")).toHaveTextContent("too many requests");
    await new Promise((resolve) => setTimeout(resolve, 2500));
    expect(mocked.assistantRequest).toHaveBeenCalledTimes(1);
  });

  it("asks to save first, and reads the fingerprint again after the save", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const { rerender } = render(<Panel unsaved client={client} />);
    expect(await button()).toBeDisabled();
    expect(screen.getByText(/Save the entry first/)).toBeInTheDocument();
    mocked.assistantPost.mockResolvedValue({ read_hash: "h2", faults: [] });
    mocked.assistantRequest.mockResolvedValue({ id: "42", status: "running", proposal_id: null, note: null, result: null });
    rerender(<Panel client={client} />);
    await waitFor(() => expect(mocked.assistantPost).toHaveBeenCalledTimes(2));
    await waitFor(async () => expect(await button()).toBeEnabled());
    await userEvent.click(await button());
    expect(mocked.askAnswerEngines).toHaveBeenCalledWith("7", { read_hash: "h2" });
    expect(await screen.findByRole("button", { name: "Writing…" })).toBeDisabled();
  });

  it("shows nothing where the assistant is off", async () => {
    mocked.assistantPost.mockRejectedValue(new Error("not found"));
    open();
    await waitFor(() => expect(mocked.assistantPost).toHaveBeenCalled());
    expect(screen.queryByTestId("answer-engine-panel")).toBeNull();
  });
});
