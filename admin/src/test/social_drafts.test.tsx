import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { api, type SocialResult } from "@/api/client";
import type { ChromeValue } from "@/components/editor/PostChromeSidebar";
import { SocialDrafts } from "@/components/editor/SocialDrafts";
import { notify } from "@/components/ui/toast";

vi.mock("@/api/client", async (importOriginal) => {
  const mod = await importOriginal<{ api: Record<string, unknown> }>();
  return { ...mod, api: { ...mod.api, assistantPost: vi.fn(), askSocial: vi.fn(), assistantRequest: vi.fn() } };
});

const mocked = vi.mocked(api);
const result: SocialResult = {
  drafts: {
    x: "Bake it for 35 minutes. https://example.com/loaf",
    linkedin: "",
    newsletter: { subject: "A loaf in 35 minutes", preview: "Bake, then cool.", summary: "Bake it.\nCool it." },
    card: { title: "A loaf", label: "Baking" },
  },
  left: [{ part: "linkedin", why: "a number is not in the post" }],
  address: "https://example.com/loaf",
};
const done = { id: "42", status: "done", proposal_id: null, note: null, result } as never;
const empty = { newsletter_subject: "", newsletter_preview: "", newsletter_summary: "", og_title: "" } as ChromeValue;
const change = vi.fn();

function Panel({ client, ...over }: { client: QueryClient; unsaved?: boolean; about?: string; value?: ChromeValue }) {
  return (
    <QueryClientProvider client={client}>
      <SocialDrafts postId="7" about="a" unsaved={false} value={empty} onChange={change} {...over} />
    </QueryClientProvider>
  );
}

const newClient = () => new QueryClient({ defaultOptions: { queries: { retry: false } } });
const button = () => screen.findByRole("button", { name: /^Write the/ });

describe("social drafts", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocked.assistantPost.mockResolvedValue({ read_hash: "h1" });
    mocked.askSocial.mockResolvedValue({ id: "42" });
    mocked.assistantRequest.mockResolvedValue(done);
  });

  it("shows each text, and the reason for one that was left out", async () => {
    render(<Panel client={newClient()} />);
    await userEvent.click(await button());
    expect(await screen.findByRole("listitem", { name: "Post for X" })).toHaveTextContent("Bake it for 35 minutes.");
    expect(mocked.askSocial).toHaveBeenCalledWith("7", { read_hash: "h1" });
    const left = screen.getByRole("listitem", { name: "Post for LinkedIn" });
    expect(left).toHaveTextContent("Not written: a number is not in the post");
    expect(within(left).queryByRole("button")).toBeNull();
    // There is no field for these in the form.
    expect(screen.queryByRole("button", { name: "Use: Post for X" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Use: Card label" })).toBeNull();
  });

  it("fills one field at a time, and says when a text would be replaced", async () => {
    const value = { ...empty, newsletter_subject: "Mine", newsletter_preview: "Bake, then cool." };
    render(<Panel client={newClient()} value={value} />);
    await userEvent.click(await button());
    await userEvent.click(await screen.findByRole("button", { name: "Use: Newsletter summary" }));
    expect(change).toHaveBeenLastCalledWith({ newsletter_summary: "Bake it.\nCool it." });
    await userEvent.click(screen.getByRole("button", { name: "Use: Card title" }));
    expect(change).toHaveBeenLastCalledWith({ og_title: "A loaf" });
    expect(screen.getByRole("button", { name: "Replace: Newsletter subject" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "In the form: Newsletter preview line" })).toBeDisabled();
  });

  it("copies a text, and says so when it could not", async () => {
    const user = userEvent.setup();
    const good = vi.spyOn(notify, "success").mockReturnValue(undefined as never);
    const bad = vi.spyOn(notify, "error").mockReturnValue(undefined as never);
    render(<Panel client={newClient()} />);
    await user.click(await button());
    const copy = await screen.findByRole("button", { name: "Copy: Post for X" });
    const write = vi.spyOn(navigator.clipboard, "writeText").mockResolvedValueOnce(undefined).mockRejectedValueOnce(new Error("no"));
    await user.click(copy);
    expect(write).toHaveBeenCalledWith(result.drafts.x);
    await waitFor(() => expect(good).toHaveBeenCalledTimes(1));
    await user.click(copy);
    await waitFor(() => expect(bad).toHaveBeenCalledTimes(1));
    expect(good).toHaveBeenCalledTimes(1);
  });

  it("keeps the texts when the section is closed and opened again", async () => {
    const client = newClient();
    const first = render(<Panel client={client} />);
    await userEvent.click(await button());
    await screen.findByRole("listitem", { name: "Post for X" });
    first.unmount();
    render(<Panel client={client} about="b" />);
    expect(await screen.findByRole("listitem", { name: "Post for X" })).toBeInTheDocument();
    expect(screen.getByTestId("social-outdated")).toBeInTheDocument();
    expect(mocked.askSocial).toHaveBeenCalledTimes(1);
  });

  it("gives the reason when nothing was written, or the run was refused or failed", async () => {
    mocked.askSocial.mockRejectedValueOnce(new Error("the post changed"));
    mocked.assistantRequest.mockResolvedValueOnce({ id: "42", status: "failed", proposal_id: null, note: "no model is set up", result: null });
    render(<Panel client={newClient()} />);
    await userEvent.click(await button());
    expect(await screen.findByRole("alert")).toHaveTextContent("the post changed");
    await userEvent.click(await button());
    await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent("no model is set up"));
    mocked.askSocial.mockResolvedValue({ id: "43" });
    mocked.assistantRequest.mockResolvedValue({ id: "43", status: "done", proposal_id: null, note: "The post is too short.", result: null });
    await userEvent.click(await button());
    expect(await screen.findByTestId("social-note")).toHaveTextContent("The post is too short.");
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("asks to save first, and reads the fingerprint again after the save", async () => {
    const client = newClient();
    const { rerender } = render(<Panel unsaved client={client} />);
    expect(await button()).toBeDisabled();
    expect(screen.getByText(/Save the entry first/)).toBeInTheDocument();
    mocked.assistantPost.mockResolvedValue({ read_hash: "h2" });
    rerender(<Panel client={client} />);
    await waitFor(() => expect(mocked.assistantPost).toHaveBeenCalledTimes(2));
    await waitFor(async () => expect(await button()).toBeEnabled());
    await userEvent.click(await button());
    expect(mocked.askSocial).toHaveBeenCalledWith("7", { read_hash: "h2" });
  });
});
