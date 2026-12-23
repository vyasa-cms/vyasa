import * as React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { api, type AccessibilityFault } from "@/api/client";
import { AccessibilityPanel, fillAlt } from "@/components/editor/AccessibilityPanel";
import type { Block } from "@/components/editor/blocks";
import { TestRouter } from "./TestRouter";

vi.mock("@/api/client", async (importOriginal) => {
  const mod = await importOriginal<{ api: Record<string, unknown> }>();
  return {
    ...mod,
    api: {
      ...mod.api,
      assistantPost: vi.fn(),
      askAccessibility: vi.fn(),
      assistantRequest: vi.fn(),
      aiAvailable: vi.fn(),
      getMedia: vi.fn(),
      generateAltText: vi.fn(),
    },
  };
});

const mocked = vi.mocked(api);
const PHOTO = "/media/55/loaf.jpg";
const heading: AccessibilityFault = { rule: "skipped_heading", path: [0], link: null, subject: "Baking", media_id: null };
const link: AccessibilityFault = { rule: "vague_link", path: [1], link: 0, subject: "/ovens", media_id: null };
const table: AccessibilityFault = { rule: "table_without_header", path: [2], link: null, subject: "", media_id: null };
const image: AccessibilityFault = { rule: "missing_alt", path: [3], link: null, subject: PHOTO, media_id: "55" };

const start = [
  { kind: "heading", attrs: { text: "Baking", level: 4 }, children: [] },
  { kind: "paragraph", attrs: { text: "About ovens." }, children: [] },
  { kind: "table", attrs: {}, children: [] },
  { kind: "image", attrs: { url: PHOTO }, children: [] },
] as unknown as Block[];

let current: Block[] = [];
let setUnsaved: (unsaved: boolean) => void = () => undefined;

function Panel(props: { unsaved: boolean }) {
  const [unsaved, set] = React.useState(props.unsaved);
  setUnsaved = set;
  const [blocks, setBlocks] = React.useState(start);
  current = blocks;
  return <AccessibilityPanel postId="7" blocks={blocks} onBlocks={setBlocks} unsaved={unsaved} />;
}

function show(unsaved = false) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <TestRouter>
      <QueryClientProvider client={client}>
        <Panel unsaved={unsaved} />
      </QueryClientProvider>
    </TestRouter>,
  );
}

async function openCard() {
  await userEvent.click(await screen.findByRole("button", { name: /^Accessibility/ }));
}

const propose = () => screen.getByRole("button", { name: "Propose fixes" });

function answers(result: unknown, rest: Record<string, unknown> = {}) {
  mocked.assistantRequest.mockResolvedValue({ id: "42", status: "done", proposal_id: "9", note: null, result, ...rest } as never);
}

describe("accessibility panel", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocked.assistantPost.mockResolvedValue({ read_hash: "h1", faults: [heading, link, table, image] });
    mocked.askAccessibility.mockResolvedValue({ id: "42" });
    mocked.aiAvailable.mockResolvedValue({ text: true, vision: true } as never);
    mocked.getMedia.mockResolvedValue({ alt: null } as never);
    mocked.generateAltText.mockResolvedValue({ alt: "A loaf on a rack" } as never);
  });

  it("lists what the check finds before any run", async () => {
    show();
    await openCard();
    const found = within(screen.getByRole("list", { name: "Found in the saved entry" }));
    expect(found.getByText("Heading skips a level").closest("li")).toHaveTextContent("Block 1: Baking");
    expect(found.getByText("Table without a header row").closest("li")).toHaveTextContent("Block 3");
    expect(mocked.askAccessibility).not.toHaveBeenCalled();
  });

  it("offers no request when there is nothing to fix", async () => {
    mocked.assistantPost.mockResolvedValue({ read_hash: "h1", faults: [] });
    show();
    await openCard();
    expect(screen.getByText("The check finds nothing to fix in the saved entry.")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Propose fixes" })).toBeNull();
  });

  it("asks for a save first", async () => {
    show(true);
    await openCard();
    expect(propose()).toBeDisabled();
    expect(screen.getByText(/Save the entry first/)).toBeInTheDocument();
  });

  it("stays away where there is no assistant", async () => {
    mocked.assistantPost.mockRejectedValue(new Error("not found"));
    show();
    await waitFor(() => expect(mocked.assistantPost).toHaveBeenCalled());
    expect(screen.queryByTestId("accessibility-panel")).toBeNull();
  });

  it("shows old and new side by side and links to the review", async () => {
    answers({
      repairs: [
        { ...heading, how: "level", before: 4, after: 2 },
        { ...link, how: "words", before: "here", after: "our ovens" },
        { ...table, how: "header", before: null, after: ["Flour", "Water"] },
        { ...image, how: "alt", before: null, after: "A loaf" },
      ],
      left: [],
    });
    show();
    await openCard();
    await userEvent.click(propose());
    const fixes = within(await screen.findByRole("list", { name: "Proposed fixes" })).getAllByRole("listitem");
    expect(mocked.askAccessibility).toHaveBeenCalledWith("7", { read_hash: "h1" });
    expect(fixes[0]).toHaveTextContent("NowHeading 4ProposedHeading 2");
    expect(fixes[1]).toHaveTextContent("NowhereProposedour ovens");
    expect(fixes[2]).toHaveTextContent("Flour | Water");
    expect(fixes[3]?.querySelector("img")).toHaveAttribute("src", PHOTO);
    expect(screen.getByRole("link", { name: "Review the proposal" })).toHaveAttribute("href", "/proposals");
  });

  it("says why a request was refused or failed", async () => {
    mocked.askAccessibility.mockRejectedValueOnce(new Error("the post changed"));
    answers(null, { status: "failed", proposal_id: null, note: "no model is set up" });
    show();
    await openCard();
    await userEvent.click(propose());
    expect(await screen.findByRole("alert")).toHaveTextContent("the post changed");
    await userEvent.click(propose());
    await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent("no model is set up"));
  });

  it("does not call repairs proposed when no proposal was stored", async () => {
    answers({ repairs: [{ ...heading, how: "level", before: 4, after: 2 }], left: [] }, { status: "failed", proposal_id: null, note: "the post changed" });
    show();
    await openCard();
    await userEvent.click(propose());
    expect(await screen.findByRole("list", { name: "Fixes that were not saved" })).toHaveTextContent("Heading 2");
    expect(screen.queryByRole("list", { name: "Proposed fixes" })).toBeNull();
    expect(screen.queryByRole("link", { name: "Review the proposal" })).toBeNull();
  });

  it("says when a result is about an earlier version", async () => {
    answers({ repairs: [{ ...heading, how: "level", before: 4, after: 2 }], left: [] });
    show();
    await openCard();
    await userEvent.click(propose());
    await screen.findByRole("list", { name: "Proposed fixes" });
    expect(screen.queryByText(/saved the entry since/)).toBeNull();
    mocked.assistantPost.mockResolvedValue({ read_hash: "h2", faults: [link] });
    act(() => setUnsaved(true));
    act(() => setUnsaved(false));
    expect(await screen.findByText(/saved the entry since/)).toBeInTheDocument();
  });

  describe("an image nothing speaks of", () => {
    const write = () => screen.findByRole("button", { name: "Write alt text for the image in block 4" });

    beforeEach(async () => {
      answers({ repairs: [], left: [{ ...image, why: "no_facts", reason: null }] }, { proposal_id: null, note: "nothing could be fixed; see what is left" });
    });

    async function run() {
      show();
      await openCard();
      await userEvent.click(propose());
    }

    it("is described into the open entry", async () => {
      await run();
      expect(await screen.findByText("Nothing on the page says what this image shows.")).toBeInTheDocument();
      await userEvent.click(await write());
      expect(await screen.findByText(/Alt text filled in/)).toBeInTheDocument();
      expect(mocked.generateAltText).toHaveBeenCalledWith("55");
      expect(current[3]?.attrs["alt"]).toBe("A loaf on a rack");
    });

    it("takes the library's own text before asking a model", async () => {
      mocked.getMedia.mockResolvedValue({ alt: "Our loaf" } as never);
      await run();
      await userEvent.click(await write());
      await waitFor(() => expect(current[3]?.attrs["alt"]).toBe("Our loaf"));
      expect(mocked.generateAltText).not.toHaveBeenCalled();
    });

    it("has no button without a vision model", async () => {
      mocked.aiAvailable.mockResolvedValue({ text: true, vision: false } as never);
      await run();
      expect(await screen.findByText("Nothing on the page says what this image shows.")).toBeInTheDocument();
      expect(screen.queryByRole("button", { name: /Write alt text/ })).toBeNull();
    });
  });
});

describe("fillAlt", () => {
  const pic = (attrs: Record<string, unknown>) => ({ kind: "image", attrs, children: [] }) as unknown as Block;
  const group = (children: Block[]) => ({ kind: "group", attrs: {}, children }) as unknown as Block;

  it("follows an image that edits have moved", () => {
    const next = fillAlt([pic({ url: "/b.jpg" }), group([pic({ url: "/a.jpg" })])], [0], "/a.jpg", "A");
    expect(next?.[1]?.children[0]?.attrs["alt"]).toBe("A");
    expect(next?.[0]?.attrs["alt"]).toBeUndefined();
  });

  it("leaves an image that has a text by now", () => {
    expect(fillAlt([pic({ url: "/a.jpg", alt: "Mine" })], [0], "/a.jpg", "A")).toBeNull();
  });
});
