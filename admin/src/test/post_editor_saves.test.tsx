import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { api, ApiError } from "@/api/client";
import { PostEditor } from "@/components/editor/PostEditor";
import { TestRouter } from "./TestRouter";

const post = {
  id: "12",
  title: "Hello",
  content: { schema_version: 1, blocks: [] },
  excerpt: "",
  slug: "hello",
  status: "draft",
  type: "post",
  updated_at: "2026-09-01T00:00:00Z",
  created_at: "2026-09-01T00:00:00Z",
  layout: [],
  scheduled_for: null,
  parent_id: null,
  meta: {},
  author_id: "1",
};

function mount() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <QueryClientProvider client={client}>
      <TestRouter>
        <PostEditor mode={{ kind: "edit", id: "12" }} />
      </TestRouter>
    </QueryClientProvider>,
  );
  return client;
}

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

beforeEach(() => {
  vi.restoreAllMocks();
  localStorage.setItem("vyasa-editor-mode", "classic");
  vi.spyOn(api, "me").mockResolvedValue({ id: "1" } as never);
  vi.spyOn(api, "myCaps").mockResolvedValue(["edit_posts", "edit_others", "publish_posts"] as never);
  vi.spyOn(api, "getPost").mockResolvedValue(structuredClone(post) as never);
  vi.spyOn(api, "listRevisions").mockResolvedValue([] as never);
  vi.spyOn(api, "postTerms").mockResolvedValue([] as never);
  vi.spyOn(api, "getOptions").mockResolvedValue({} as never);
  vi.spyOn(api, "listTerms").mockResolvedValue([] as never);
  vi.spyOn(api, "lockPost").mockResolvedValue({ mine: true, holder_name: null, seen_ago_secs: null });
  vi.spyOn(api, "unlockPost").mockResolvedValue(undefined);
  vi.spyOn(api, "aiAvailable").mockResolvedValue({ text: false, vision: false, image: false, transcription: false, speech: false });
  vi.spyOn(api, "autosave").mockResolvedValue({});
});

afterEach(() => {
  vi.useRealTimers();
  localStorage.clear();
});

describe("newsletter texts", () => {
  it("loads them, saves them in meta and drops an emptied one", async () => {
    const user = userEvent.setup();
    vi.mocked(api.getPost).mockResolvedValue({
      ...structuredClone(post),
      meta: { kept: "yes", newsletter_subject: "Old subject", newsletter_preview: "Old preview" },
    } as never);
    const update = vi.spyOn(api, "updatePost").mockResolvedValue({ ...post, updated_at: "2026-09-02T00:00:00Z" } as never);
    mount();
    await user.click(await screen.findByRole("button", { name: "Show settings" }));
    await user.click(await screen.findByRole("button", { name: /^Newsletter/ }));
    const subject = await screen.findByLabelText("Subject");
    await waitFor(() => expect(subject).toHaveValue("Old subject"));
    expect(subject).toHaveAttribute("maxlength", "60");
    await user.clear(subject);
    await user.click(subject);
    await user.paste("New subject");
    await user.clear(screen.getByLabelText("Preview line"));
    await user.click(screen.getByLabelText("Email summary"));
    await user.paste("One.\nTwo.");
    await user.click(screen.getAllByRole("button", { name: "Save draft" })[0]!);
    await waitFor(() => expect(update).toHaveBeenCalledTimes(1));
    expect(update.mock.calls[0]?.[1]?.meta).toEqual({
      kept: "yes",
      newsletter_subject: "New subject",
      newsletter_summary: "One.\nTwo.",
      // These two are always sent, empty or not.
      seo_title: "",
      seo_description: "",
    });
    await user.click(screen.getByLabelText("Preview line"));
    await user.paste("New preview");
    await user.click(screen.getAllByRole("button", { name: "Save draft" })[0]!);
    await waitFor(() => expect(update).toHaveBeenCalledTimes(2));
    expect(update.mock.calls[1]?.[1]?.meta).toMatchObject({
      newsletter_subject: "New subject",
      newsletter_preview: "New preview",
      newsletter_summary: "One.\nTwo.",
    });
  });
});

describe("announcement texts", () => {
  it("use_fills_the_form_and_does_not_save", async () => {
    const user = userEvent.setup();
    vi.spyOn(api, "assistantPost").mockResolvedValue({ read_hash: "h1" });
    vi.spyOn(api, "askSocial").mockResolvedValue({ id: "42" });
    vi.spyOn(api, "assistantRequest").mockResolvedValue({
      id: "42", status: "done", proposal_id: null, note: null,
      result: {
        drafts: { x: "On X", linkedin: "On LinkedIn", newsletter: { subject: "Drafted subject", preview: "", summary: "" }, card: { title: "", label: "" } },
        left: [],
        address: "https://example.com/hello",
      },
    } as never);
    const update = vi.spyOn(api, "updatePost").mockResolvedValue({ ...post, updated_at: "2026-09-02T00:00:00Z" } as never);
    mount();
    await user.click(await screen.findByRole("button", { name: "Show settings" }));
    await user.click(await screen.findByRole("button", { name: /^Announcement texts/ }));
    await user.click(await screen.findByRole("button", { name: "Write the texts" }));
    await user.click(await screen.findByRole("button", { name: "Use: Newsletter subject" }));
    await user.click(screen.getByRole("button", { name: /^Newsletter/ }));
    expect(await screen.findByLabelText("Subject")).toHaveValue("Drafted subject");
    expect(screen.getByText("Unsaved changes")).toBeInTheDocument();
    expect(update).not.toHaveBeenCalled();
    // Using a text is not a change to what the texts are about.
    expect(screen.queryByTestId("social-outdated")).toBeNull();
    await user.click(screen.getAllByRole("button", { name: "Save draft" })[0]!);
    await waitFor(() => expect(update).toHaveBeenCalledTimes(1));
    expect(update.mock.calls[0]?.[1]?.meta).toEqual({
      newsletter_subject: "Drafted subject",
      seo_title: "",
      seo_description: "",
    });
    await user.type(screen.getByPlaceholderText("Post title"), " again");
    expect(await screen.findByTestId("social-outdated")).toBeInTheDocument();
  });
});

describe("post editor saves", () => {
  it("marks only what a save sent as saved, not text typed while it was in flight", async () => {
    const user = userEvent.setup();
    const pending = deferred<unknown>();
    const update = vi.spyOn(api, "updatePost").mockReturnValue(pending.promise as never);
    mount();
    const titleField = await screen.findByPlaceholderText("Post title");
    await waitFor(() => expect(titleField).toHaveValue("Hello"));
    await user.type(titleField, " one");
    await user.click(screen.getAllByRole("button", { name: "Save draft" })[0]!);
    await waitFor(() => expect(update).toHaveBeenCalledTimes(1));
    expect(update.mock.calls[0]?.[1]).toMatchObject({ title: "Hello one" });
    // Typed while the save is on the wire.
    await user.type(titleField, " two");
    await act(async () => {
      pending.resolve({ ...post, title: "Hello one", updated_at: "2026-09-02T00:00:00Z" });
    });
    // " two" was never sent, so it is still unsaved and autosave picks it up.
    expect(await screen.findByText("Unsaved changes")).toBeInTheDocument();
    await waitFor(
      () => expect(vi.mocked(api.autosave)).toHaveBeenCalledWith("12", expect.objectContaining({ title: "Hello one two" })),
      { timeout: 4000 },
    );
  });

  it("lets the assistant ask only about what the post itself holds", async () => {
    const user = userEvent.setup();
    const state = vi.spyOn(api, "assistantState").mockResolvedValue({ read_hash: "h" });
    vi.spyOn(api, "updatePost").mockResolvedValue({
      ...post,
      title: "Hello one",
      updated_at: "2026-09-02T00:00:00Z",
    } as never);
    mount();
    const titleField = await screen.findByPlaceholderText("Post title");
    await waitFor(() => expect(titleField).toHaveValue("Hello"));
    // The assistant's cards are in the sidebar.
    await user.click(screen.getAllByRole("button", { name: "Show settings" })[0]!);
    await screen.findByText(/Switch to the visual editor/);
    await user.type(titleField, " one");
    await waitFor(() => expect(vi.mocked(api.autosave)).toHaveBeenCalled(), { timeout: 4000 });
    // Autosaved, but the post still holds the old text.
    expect(screen.getAllByText(/Save the post first/).length).toBeGreaterThan(0);
    const asked = state.mock.calls.length;
    await user.click(screen.getAllByRole("button", { name: "Save draft" })[0]!);
    await waitFor(() => expect(screen.queryByText(/Save the post first/)).not.toBeInTheDocument());
    await waitFor(() => expect(state.mock.calls.length).toBeGreaterThan(asked));
  });

  it("keeps the author's text as an autosave before reloading theirs after a conflict", async () => {
    const user = userEvent.setup();
    vi.spyOn(api, "updatePost").mockRejectedValue(
      new ApiError(409, { code: "conflict", message: "post changed since you loaded it" }),
    );
    mount();
    const titleField = await screen.findByPlaceholderText("Post title");
    await waitFor(() => expect(titleField).toHaveValue("Hello"));
    const order: string[] = [];
    vi.mocked(api.autosave).mockImplementation(async (_id, body) => {
      order.push(`autosave:${body.title}`);
      return {};
    });
    vi.mocked(api.getPost).mockImplementation(async () => {
      order.push("reload");
      return { ...structuredClone(post), title: "Theirs", updated_at: "2026-09-03T00:00:00Z" } as never;
    });
    vi.mocked(api.listRevisions).mockResolvedValue([
      {
        id: "r9",
        title: "Hello mine",
        content: { schema_version: 1, blocks: [] },
        is_autosave: true,
        created_at: "2026-09-04T00:00:00Z",
      },
    ] as never);
    await user.type(titleField, " mine");
    // Outside a confirm provider the dialog answers "no": reload theirs.
    await user.click(screen.getAllByRole("button", { name: "Save draft" })[0]!);
    await waitFor(() => expect(titleField).toHaveValue("Theirs"));
    expect(order[0]).toBe("autosave:Hello mine");
    expect(order).toContain("reload");
    // The kept text is offered back.
    expect(await screen.findByTestId("draft-offer")).toBeInTheDocument();
  });

  it("stops autosaving after five consecutive failures", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime });
    vi.mocked(api.autosave).mockRejectedValue(new Error("offline"));
    mount();
    const titleField = await screen.findByPlaceholderText("Post title");
    await waitFor(() => expect(titleField).toHaveValue("Hello"));
    await user.type(titleField, "!");
    for (let i = 0; i < 8; i++) {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(16_000);
      });
    }
    expect(vi.mocked(api.autosave)).toHaveBeenCalledTimes(5);
  });

  it("stops autosaving at once when the session has ended", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime });
    vi.mocked(api.autosave).mockRejectedValue(new ApiError(401, { code: "unauthorized", message: "sign in" }));
    mount();
    const titleField = await screen.findByPlaceholderText("Post title");
    await waitFor(() => expect(titleField).toHaveValue("Hello"));
    await user.type(titleField, "!");
    for (let i = 0; i < 4; i++) {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(16_000);
      });
    }
    expect(vi.mocked(api.autosave)).toHaveBeenCalledTimes(1);
  });
  it("sends the chosen parent and position for an entry of a hierarchical type", async () => {
    const user = userEvent.setup();
    vi.mocked(api.getPost).mockResolvedValue({ ...structuredClone(post), type: "guide", slug: "install" } as never);
    vi.spyOn(api, "listContentTypes").mockResolvedValue([
      { slug: "guide", singular: "Guide", plural: "Guides", public: true, has_archive: true, hierarchical: true, base: "guide", plugin: false, owner: "admin", description: "", count: 2 },
    ] as never);
    vi.spyOn(api, "getPostTree").mockResolvedValue({
      type: "guide",
      hierarchical: true,
      truncated: false,
      nodes: [
        { id: "1", parent_id: null, position: 10, title: "Intro", slug: "intro", path: "intro", url: "/guide/intro", status: "published", depth: 1 },
        { id: "12", parent_id: null, position: 20, title: "Install", slug: "install", path: "install", url: "/guide/install", status: "published", depth: 1 },
      ],
    } as never);
    const update = vi.spyOn(api, "updatePost").mockResolvedValue({ ...post, type: "guide" } as never);
    mount();
    const titleField = await screen.findByPlaceholderText("Post title");
    await waitFor(() => expect(titleField).toHaveValue("Hello"));
    await user.click(screen.getByRole("button", { name: "Show settings" }));
    await user.click(await screen.findByRole("button", { name: /Address/ }));
    const parent = await screen.findByLabelText("Parent");
    // The entry itself is not offered as its own parent.
    await waitFor(() => expect(screen.getByRole("option", { name: "Intro" })).toBeInTheDocument());
    expect(screen.queryByRole("option", { name: "Install" })).not.toBeInTheDocument();
    await user.selectOptions(parent, "1");
    await user.type(screen.getByLabelText("Position"), "15");
    expect(await screen.findByTestId("tree-path")).toHaveTextContent("Path: intro/install");
    await user.click(screen.getAllByRole("button", { name: "Save draft" })[0]!);
    await waitFor(() => expect(update).toHaveBeenCalled());
    expect(update.mock.calls[0]?.[1]).toMatchObject({ parent_id: "1", position: 15 });
  });

  it("shows a synced entry as read-only with an edit-at-source link, and detaches on request", async () => {
    const user = userEvent.setup();
    vi.mocked(api.getPost).mockResolvedValue({
      ...structuredClone(post),
      managed: { plugin: "docs-sync", key: "docs/a.md", edit_url: "https://github.com/o/r/edit/main/docs/a.md", detached: false },
    } as never);
    const detach = vi.spyOn(api, "detachPost").mockResolvedValue({ ...post } as never);
    mount();
    const banner = await screen.findByTestId("managed-banner");
    expect(banner).toHaveTextContent("Synced from docs-sync");
    expect(screen.getByRole("link", { name: "Edit source" })).toHaveAttribute("href", "https://github.com/o/r/edit/main/docs/a.md");
    expect(screen.getByTestId("save-post")).toBeDisabled();
    await user.click(screen.getByRole("button", { name: "Detach" }));
    await waitFor(() => expect(detach).toHaveBeenCalledWith("12"));
  });
});
