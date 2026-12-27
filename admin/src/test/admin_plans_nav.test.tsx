import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createMemoryHistory, createRouter, RouterProvider } from "@tanstack/react-router";
import { render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { routeTree } from "@/routeTree.gen";
import { api, ApiError } from "@/api/client";

vi.mock("@/api/client", () => ({
  api: {
    me: vi.fn(),
    listPosts: vi.fn(),
    listCommentsPage: vi.fn(),
    mediaStats: vi.fn(),
    analyticsSummary: vi.fn(),
    myCaps: vi.fn(),
    version: vi.fn(),
    listContentTypes: vi.fn(),
    latestAdminPlan: vi.fn(),
  },
  ApiError: class ApiError extends Error {
    status: number;
    constructor(status: number, body: { message?: string } | null) {
      super(body?.message ?? `request failed with ${status}`);
      this.status = status;
    }
  },
}));

const mocked = api as unknown as Record<string, ReturnType<typeof vi.fn>>;

function open(path: string) {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const router = createRouter({
    routeTree,
    history: createMemoryHistory({ initialEntries: [path] }),
    context: { queryClient },
    basepath: "/admin",
  });
  queryClient.setQueryData(["me"], { id: "1", display_name: "Admin", role: "admin", role_name: "Administrator" });
  render(
    <QueryClientProvider client={queryClient}>
      <RouterProvider router={router} context={{ queryClient }} />
    </QueryClientProvider>,
  );
}

const nav = () => screen.findByRole("navigation", { name: "Admin" }, { timeout: 3000 });

beforeEach(() => {
  vi.clearAllMocks();
  mocked.listPosts!.mockResolvedValue({ items: [], total: 0, page: 1, per_page: 20 });
  mocked.listCommentsPage!.mockResolvedValue({ items: [], total: 0 });
  mocked.mediaStats!.mockResolvedValue({ count: 0, bytes: 0, missing_alt: 0, cap_bytes: null });
  mocked.analyticsSummary!.mockResolvedValue({ today: 0, total: 0, series: [], top_paths: [], top_referrers: [] });
  mocked.version!.mockResolvedValue({ version: "0.0.0", migration_version: null, ui_bundle: null });
  mocked.listContentTypes!.mockResolvedValue([]);
  mocked.latestAdminPlan!.mockResolvedValue({ latest: null });
});

describe("the entry for asking for a change", () => {
  it("shows to a person with one of its rights, and opens the page", async () => {
    mocked.myCaps!.mockResolvedValue(["view_admin", "moderate_comments"]);
    open("/admin/admin-plans");
    const link = await within(await nav()).findByRole("link", { name: "Ask for a change" });
    expect(link).toHaveAttribute("href", "/admin/admin-plans");
    expect(await screen.findByLabelText("What should change?")).toBeInTheDocument();
  });

  it("is not there while the assistant is off", async () => {
    mocked.myCaps!.mockResolvedValue(["view_admin", "edit_posts"]);
    mocked.latestAdminPlan!.mockRejectedValue(new ApiError(404, null));
    open("/admin");
    await within(await nav()).findByRole("link", { name: "Posts" });
    await waitFor(() => expect(mocked.latestAdminPlan).toHaveBeenCalled());
    expect(within(await nav()).queryByRole("link", { name: "Ask for a change" })).toBeNull();
  });

  it("is not there without a right, and the page stays shut without asking the server", async () => {
    mocked.myCaps!.mockResolvedValue(["view_admin", "upload_media"]);
    open("/admin/admin-plans");
    const menu = await nav();
    await within(menu).findByRole("link", { name: "Media" });
    expect(within(menu).queryByRole("link", { name: "Ask for a change" })).toBeNull();
    expect(screen.queryByLabelText("What should change?")).toBeNull();
    expect(mocked.latestAdminPlan).not.toHaveBeenCalled();
  });
});
