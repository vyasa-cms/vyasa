import * as React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactNodeViewProps } from "@tiptap/react";
import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { ImageView } from "@/components/editor/canvas/ImageView";
import { notify } from "@/components/ui/toast";

vi.mock("@/api/client", async (importOriginal) => {
  const original = await importOriginal<{ api: typeof api }>();
  return { ...original, api: { ...original.api, aiAvailable: vi.fn(), getMedia: vi.fn(), generateAltText: vi.fn() } };
});
vi.mock("@/components/ui/toast", () => ({
  notify: { success: vi.fn(), error: vi.fn(), info: vi.fn(), undo: vi.fn() },
}));

const mocked = vi.mocked(api);
const ai = { text: true, vision: true, image: true, transcription: true, speech: true };

type Attrs = Record<string, unknown>;
const PICTURE: Attrs = { url: "/api/v1/media/7/raw", alt: "", pending: null, extra: { caption: "Kept" } };

/** The view with its attributes in state, as the editor keeps them. */
let attrs: Attrs;
let setAttrs: (next: Attrs) => void;

function Harness({ start }: { start: Attrs }) {
  const [now, set] = React.useState(start);
  attrs = now;
  setAttrs = (next) => set((before) => ({ ...before, ...next }));
  const props = {
    node: { attrs: now },
    editor: { commands: { focus: () => true } },
    getPos: () => 0,
    selected: true,
    updateAttributes: setAttrs,
    deleteNode: () => undefined,
  } as unknown as ReactNodeViewProps;
  return <ImageView {...props} />;
}

async function open(start: Attrs = PICTURE) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(<QueryClientProvider client={client}><Harness start={start} /></QueryClientProvider>);
  await userEvent.click(screen.getByRole("button", { name: /alt text/i }));
}

const write = () => screen.findByRole("button", { name: "Write alt text for me" });

beforeEach(() => {
  vi.clearAllMocks();
  mocked.aiAvailable.mockResolvedValue(ai);
  mocked.getMedia.mockResolvedValue({ id: "7", alt: null } as never);
  mocked.generateAltText.mockResolvedValue({ alt: "A red kite" });
});

describe("the image's alt text button", () => {
  it("takes the library's own alt text and asks no model", async () => {
    mocked.getMedia.mockResolvedValue({ id: "7", alt: "A kite over a field" } as never);
    await open();
    await userEvent.click(await write());
    await waitFor(() => expect(attrs["alt"]).toBe("A kite over a field"));
    expect(mocked.getMedia).toHaveBeenCalledWith("7");
    expect(mocked.generateAltText).not.toHaveBeenCalled();
    expect(attrs["extra"]).toEqual({ caption: "Kept" });
  });

  it("asks the vision model when the library has none", async () => {
    await open();
    await userEvent.click(await write());
    await waitFor(() => expect(attrs["alt"]).toBe("A red kite"));
    expect(mocked.generateAltText).toHaveBeenCalledWith("7");
    // With alt text there is nothing left to write.
    expect(screen.queryByRole("button", { name: "Write alt text for me" })).toBeNull();
  });

  it.each<[string, Attrs]>([
    ["the author wrote alt text", { alt: "Mine" }],
    ["the picture was marked decorative", { extra: { decorative: true } }],
    ["another file took its place", { url: "/api/v1/media/8/raw" }],
  ])("changes nothing if meanwhile %s", async (_, change) => {
    let answer!: (value: { alt: string }) => void;
    mocked.generateAltText.mockReturnValue(new Promise((resolve) => { answer = resolve; }));
    await open();
    await userEvent.click(await write());
    await waitFor(() => expect(mocked.generateAltText).toHaveBeenCalled());
    act(() => setAttrs(change));
    await act(async () => answer({ alt: "A red kite" }));
    expect(attrs).toEqual({ ...PICTURE, ...change });
  });

  it("says so when no text or an error comes back", async () => {
    mocked.generateAltText.mockResolvedValueOnce({ alt: null }).mockRejectedValueOnce(new Error("down"));
    await open();
    await userEvent.click(await write());
    await waitFor(() => expect(notify.info).toHaveBeenCalled());
    await userEvent.click(await write());
    await waitFor(() => expect(notify.error).toHaveBeenCalled());
    expect(attrs).toEqual(PICTURE);
  });

  it("is not offered without a vision model", async () => {
    mocked.aiAvailable.mockResolvedValue({ ...ai, vision: false });
    await open();
    await waitFor(() => expect(screen.queryByRole("button", { name: "Write alt text for me" })).toBeNull());
  });

  it.each<[string, Attrs]>([
    ["a decorative picture", { extra: { decorative: true } }],
    ["a file from elsewhere", { url: "https://example.com/kite.jpg" }],
  ])("is not offered for %s", async (_, change) => {
    await open({ ...PICTURE, ...change });
    expect(screen.queryByRole("button", { name: "Write alt text for me" })).toBeNull();
  });
});
