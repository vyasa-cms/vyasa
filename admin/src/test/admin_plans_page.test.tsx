import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { api, ApiError, type AdminPlan } from "@/api/client";
import { canVisit } from "@/lib/capabilities";
import { AdminPlansPage } from "@/routes/_auth/admin-plans/index";
import { TestRouter } from "./TestRouter";

vi.mock("@/api/client", () => ({
  api: {
    latestAdminPlan: vi.fn(),
    askAdminPlan: vi.fn(),
    acceptAdminPlan: vi.fn(),
    discardAdminPlan: vi.fn(),
  },
  ApiError: class ApiError extends Error {
    status: number;
    constructor(status: number, body: { message?: string } | null) {
      super(body?.message ?? `request failed with ${status}`);
      this.status = status;
    }
  },
}));
const mocked = vi.mocked(api);

type Line = AdminPlan["preview"][number];
type Result = AdminPlan["results"][number];

const line = (id: string, over: Partial<Line> = {}): Line => ({
  kind: "post", id, new_in_step: null, title: `Post ${id}`, now: "draft", will_be: "published",
  note: null, cannot_be_undone: false, ...over,
});
const result = (step: number, id: string, over: Partial<Result> = {}): Result => ({
  step, kind: "post", id, new_in_step: null, outcome: "waiting", error: null, ...over,
});
const plan = (over: Partial<AdminPlan> = {}): AdminPlan => ({
  id: "7", request: "publish the drafts", status: "ready", reason: null, question: null,
  preview: [line("1"), line("2"), line("3")],
  results: [result(1, "1"), result(1, "2"), result(1, "3")],
  created_at: "2026-12-23T10:00:00Z", expires_at: "2026-12-23T10:30:00Z", ...over,
});

function mount(latest: AdminPlan | null) {
  mocked.latestAdminPlan.mockResolvedValue({ latest });
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <QueryClientProvider client={client}>
      <TestRouter><AdminPlansPage /></TestRouter>
    </QueryClientProvider>,
  );
  return client;
}

beforeEach(() => vi.resetAllMocks());

describe("asking for a change", () => {
  it("sends the request and then shows its preview", async () => {
    const user = userEvent.setup();
    mount(null);
    const box = await screen.findByLabelText("What should change?");
    expect(screen.getByRole("button", { name: "Show me the changes" })).toBeDisabled();
    await user.type(box, "publish the drafts");
    mocked.askAdminPlan.mockResolvedValue({ id: "7" });
    mocked.latestAdminPlan.mockResolvedValue({ latest: plan() });
    await user.click(screen.getByRole("button", { name: "Show me the changes" }));
    expect(await screen.findByRole("button", { name: "Change 3 posts" })).toBeEnabled();
    expect(mocked.askAdminPlan).toHaveBeenCalledExactlyOnceWith("publish the drafts");
    expect(screen.getByLabelText("What should change?")).toHaveValue("");
  });

  it("keeps the text when the request could not be sent", async () => {
    const user = userEvent.setup();
    mount(null);
    await user.type(await screen.findByLabelText("What should change?"), "pin it");
    mocked.askAdminPlan.mockRejectedValue(new Error("too many requests"));
    await user.click(screen.getByRole("button", { name: "Show me the changes" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("too many requests");
    expect(screen.getByLabelText("What should change?")).toHaveValue("pin it");
  });

  it("refuses a text over the limit, counted in characters", async () => {
    const user = userEvent.setup();
    mount(null);
    const box = await screen.findByLabelText("What should change?");
    await user.click(box);
    await user.paste("😀".repeat(2000));
    expect(screen.getByRole("button", { name: "Show me the changes" })).toBeEnabled();
    await user.paste("a");
    expect(screen.getByText("Too long by 1 character.")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Show me the changes" })).toBeDisabled();
  });

  it("says a sent request could not be loaded and holds back the older plan", async () => {
    const user = userEvent.setup();
    mount(plan());
    await user.type(await screen.findByLabelText("What should change?"), "pin it");
    mocked.askAdminPlan.mockResolvedValue({ id: "8" });
    mocked.latestAdminPlan.mockRejectedValue(new Error("offline"));
    await user.click(screen.getByRole("button", { name: "Show me the changes" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("Your request was sent, but couldn't be loaded");
    expect(screen.queryByRole("button", { name: "Change 3 posts" })).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Show me the changes" })).toBeDisabled();
  });

  it("starts a new request instead of answering a question", async () => {
    const user = userEvent.setup();
    mount(plan({
      status: "question", preview: [], results: [],
      question: { question: "Which sports day?", readings: ["The one in May"] },
    }));
    await user.click(await screen.findByRole("button", { name: "Start a new request" }));
    expect(screen.getByLabelText("What should change?")).toHaveValue("publish the drafts");
  });

  it("answers a question with both texts", async () => {
    const user = userEvent.setup();
    mount(plan({
      status: "question", preview: [], results: [],
      question: { question: "Which sports day?", readings: ["The one in May", "The one in June"] },
    }));
    expect(await screen.findByText("Which sports day?")).toBeInTheDocument();
    mocked.askAdminPlan.mockResolvedValue({ id: "8" });
    await user.click(screen.getByRole("button", { name: "The one in June" }));
    expect(mocked.askAdminPlan).not.toHaveBeenCalled();
    expect(screen.getByLabelText("Your answer")).toHaveValue("The one in June");
    await user.click(screen.getByRole("button", { name: "Send answer" }));
    await waitFor(() => expect(mocked.askAdminPlan).toHaveBeenCalledExactlyOnceWith(
      "publish the drafts\n\nYou asked: Which sports day?\nMy answer: The one in June",
    ));
  });

  it("shows a refusal with its reason and nothing to accept", async () => {
    mount(plan({ status: "refused", reason: "You may not publish posts.", preview: [], results: [] }));
    expect(await screen.findByText("You may not publish posts.")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /^Change/ })).toBeNull();
  });
});

describe("the preview", () => {
  it("shows a title with markup as text", async () => {
    const title = "<script>window.hacked = true</script><img src=x onerror=alert(1)>";
    mount(plan({ preview: [line("1", { title, now: "<b>old</b>", note: "<i>note</i>" })], results: [result(1, "1")] }));
    const link = await screen.findByRole("link", { name: title });
    expect(link).toHaveAttribute("href", "/posts/1");
    expect(screen.getByText("<b>old</b>")).toBeInTheDocument();
    expect(screen.getByText("<i>note</i>")).toBeInTheDocument();
    expect(document.querySelector("script, img, b, i")).toBeNull();
  });

  it("is not accepted with the Enter key in the text box", async () => {
    const user = userEvent.setup();
    mount(plan());
    const button = await screen.findByRole("button", { name: "Change 3 posts" });
    expect(button.closest("form")).toBeNull();
    expect(button).not.toHaveFocus();
    await user.click(screen.getByLabelText("What should change?"));
    await user.keyboard("{Enter}");
    expect(mocked.acceptAdminPlan).not.toHaveBeenCalled();
    expect(mocked.askAdminPlan).not.toHaveBeenCalled();
  });

  it("accepts with the keyboard and follows the run", async () => {
    const user = userEvent.setup();
    mount(plan());
    const running = plan({ status: "running", results: [result(1, "1", { outcome: "changed" }), result(1, "2"), result(1, "3")] });
    mocked.acceptAdminPlan.mockResolvedValue(running);
    const button = await screen.findByRole("button", { name: "Change 3 posts" });
    mocked.latestAdminPlan.mockResolvedValue({ latest: running });
    button.focus();
    await user.keyboard("{Enter}");
    expect(await within(screen.getByTestId("plan")).findByText("Making the changes: 1 of 3 done…")).toBeInTheDocument();
    expect(mocked.acceptAdminPlan).toHaveBeenCalledExactlyOnceWith("7", false);
    expect(screen.queryByRole("button", { name: /^Change/ })).toBeNull();
  });

  it("names mixed items, and wants a second tick when a change is for good", async () => {
    const user = userEvent.setup();
    mount(plan({
      preview: [line("1"), line("9", { kind: "term", title: "Sport", cannot_be_undone: true })],
      results: [result(1, "1"), result(2, "9", { kind: "term" })],
    }));
    const button = await screen.findByRole("button", { name: "Change 2 items" });
    expect(button).toBeDisabled();
    await user.click(screen.getByRole("checkbox", { name: /cannot be undone/ }));
    mocked.acceptAdminPlan.mockResolvedValue(plan({ status: "running" }));
    await user.click(button);
    await waitFor(() => expect(mocked.acceptAdminPlan).toHaveBeenCalledExactlyOnceWith("7", true));
  });

  it("folds more than 20 items by step, and all of it opens", async () => {
    const user = userEvent.setup();
    const ids = Array.from({ length: 21 }, (_, i) => String(i + 1));
    mount(plan({
      preview: ids.map((id) => line(id)),
      // Post 1 changes in step 1 and again in step 2.
      results: [...ids.map((id) => result(Number(id) <= 15 ? 1 : 2, id)), result(2, "1")],
    }));
    const first = await screen.findByRole("button", { name: "Step 1: 15 posts" });
    expect(first).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByRole("link", { name: "Post 1" })).toBeNull();
    expect(screen.getByText("21 posts in 2 steps")).toBeInTheDocument();
    await user.click(first);
    expect(screen.getByRole("link", { name: "Post 1" })).toBeInTheDocument();
    expect(screen.getByText("Also changed in step 2.")).toBeInTheDocument();
    expect(screen.queryByRole("link", { name: "Post 16" })).toBeNull();
    await user.click(screen.getByRole("button", { name: "Open all" }));
    expect(screen.getAllByRole("link")).toHaveLength(21);
    expect(screen.getByRole("button", { name: "Change 21 posts" })).toBeEnabled();
  });

  it("does not fold 20 items", async () => {
    const ids = Array.from({ length: 20 }, (_, i) => String(i + 1));
    mount(plan({ preview: ids.map((id) => line(id)), results: ids.map((id) => result(1, id)) }));
    expect(await screen.findByRole("link", { name: "Post 20" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Open all" })).toBeNull();
  });

  it("discards", async () => {
    const user = userEvent.setup();
    mount(plan());
    await user.click(await screen.findByRole("button", { name: "Discard" }));
    await waitFor(() => expect(mocked.discardAdminPlan).toHaveBeenCalledExactlyOnceWith("7"));
  });

  it("says why it did not run, and shows what the plan is now", async () => {
    const user = userEvent.setup();
    mount(plan());
    const button = await screen.findByRole("button", { name: "Change 3 posts" });
    mocked.acceptAdminPlan.mockRejectedValue(new Error("this plan has expired"));
    mocked.latestAdminPlan.mockResolvedValue({ latest: plan({ status: "expired" }) });
    await user.click(button);
    expect(await screen.findByRole("alert")).toHaveTextContent("this plan has expired");
    await waitFor(() => expect(screen.queryByRole("button", { name: /^Change/ })).toBeNull());
  });
});

describe("after the run", () => {
  it("lists changed, failed and not tried, each with a link", async () => {
    const client = mount(plan({
      status: "stopped", reason: "A change failed.",
      preview: [line("1"), line("4", { kind: "comment", title: "Nice post" }), line("", { kind: "term", id: null, new_in_step: 3, title: "Sport" })],
      results: [
        result(1, "1", { outcome: "changed" }),
        result(2, "4", { kind: "comment", outcome: "failed", error: "it was removed" }),
        result(3, "", { kind: "term", id: null, new_in_step: 3, outcome: "not_tried" }),
      ],
    }));
    const invalidated = vi.spyOn(client, "invalidateQueries");
    const failed = await screen.findByRole("region", { name: "Failed" });
    expect(within(failed).getByRole("link", { name: "Nice post" })).toHaveAttribute("href", "/comments");
    expect(within(failed).getByText("it was removed")).toBeInTheDocument();
    expect(within(screen.getByRole("region", { name: "Changed" })).getByRole("link", { name: "Post 1" })).toHaveAttribute("href", "/posts/1");
    expect(within(screen.getByRole("region", { name: "Not tried" })).getByRole("link", { name: "Sport" })).toHaveAttribute("href", "/taxonomy");
    expect(invalidated).toHaveBeenCalledWith({ queryKey: ["posts"] });
  });
});

describe("who sees it", () => {
  it("opens with any one of the rights a plan can use", () => {
    for (const cap of ["edit_posts", "publish_posts", "manage_categories", "moderate_comments"]) {
      expect(canVisit("/admin-plans", [cap]), cap).toBe(true);
    }
    expect(canVisit("/admin-plans", ["view_admin", "upload_media", "manage_options"])).toBe(false);
  });

  it("says so when the assistant is off", async () => {
    // Before the page asks for the first time.
    mocked.latestAdminPlan.mockRejectedValueOnce(new ApiError(404, null));
    mount(null);
    expect(await screen.findByText("The assistant is off")).toBeInTheDocument();
    expect(screen.queryByRole("textbox")).toBeNull();
  });
});
