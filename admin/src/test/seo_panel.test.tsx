import type * as React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { SeoPanel } from "@/components/editor/SeoPanel";
import { altFindings, lengthFindings } from "@/components/editor/seo";

vi.mock("@/api/client", async (importOriginal) => {
  const mod = await importOriginal<{ api: Record<string, unknown> }>();
  return {
    ...mod,
    api: {
      ...mod.api,
      seoSignals: vi.fn().mockResolvedValue({ inbound_links: 0, keyphrase_rivals: [{ id: "9", title: "Rival post" }], redirects_here: ["/post/old"] }),
      lastLinkCheck: vi.fn().mockRejectedValue(new Error("never")),
      getMedia: vi.fn(),
    },
  };
});

const chrome = {
  slug: "sourdough-starter", excerpt: "How to keep a sourdough starter alive", seo_title: "", seo_description: "",
  status: "published", type: "post", password: "", sticky: false, lang: "", translation_of: "", translations: [], scheduled_for: "", parent_id: "", position: "", term_ids: [],
  featured_media_id: "", featured_media_url: "", featured_blurhash: "", featured_focal: "",
  seo_keyphrase: "sourdough starter", seo_canonical: "", seo_noindex: false, seo_nofollow: false,
  og_title: "", og_description: "", og_image: "", schema_type: "", product_price: "", product_currency: "", software_os: "", software_category: "",
};

describe("seo panel", () => {
  it("scores the draft and shows what the site knows about it", async () => {
    const user = userEvent.setup();
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(
      <QueryClientProvider client={client}>
        <SeoPanel
          chrome={chrome}
          onChange={vi.fn()}
          title="Sourdough starter care"
          blocks={[{ kind: "paragraph", attrs: { text: "Sourdough starter care is simple. " + "Feed it daily. ".repeat(40) }, children: [] }] as never}
          postId="1"
          isLive
          path="/post/sourdough-starter"
        />
      </QueryClientProvider>,
    );
    expect(screen.getByTestId("seo-summary")).toHaveTextContent(/to consider/);
    await user.click(screen.getByRole("button", { name: /Focus keyphrase/ }));
    expect(screen.getByTestId("keyphrase-findings")).toHaveTextContent("Keyphrase is in the title.");
    expect(await screen.findByTestId("keyphrase-rivals")).toHaveTextContent("Rival post");
    await user.click(screen.getByRole("button", { name: /^Links/ }));
    expect(await screen.findByTestId("inbound-links")).toHaveTextContent("orphan");
  });
});

const mount = (props: Partial<React.ComponentProps<typeof SeoPanel>>) => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <QueryClientProvider client={client}>
      <SeoPanel chrome={chrome} onChange={vi.fn()} title="Sourdough starter care" blocks={[]} isLive={false} path="/post/sourdough-starter" {...props} />
    </QueryClientProvider>,
  );
  return userEvent.setup();
};

describe("title and description length", () => {
  const widths = { titlePx: 300, descPx: 700 };
  const title = "Sourdough starter care for beginners";
  const description = "How to feed, store and revive a sourdough starter, with a weekly routine that fits a busy kitchen.";

  it("accepts a title and description that fit", () => {
    expect(lengthFindings(title, description, widths).map((f) => f.level)).toEqual(["ok", "ok"]);
  });

  it("flags a missing title and a missing description", () => {
    expect(lengthFindings(" ", "", widths)).toEqual([
      { level: "bad", text: "No title." },
      { level: "bad", text: "No search description; search engines will pick their own text." },
    ]);
  });

  it("flags short ones", () => {
    expect(lengthFindings("Starter", "Feeding.", widths).map((f) => f.text)).toEqual([
      "The title is short (7 characters); aim for at least 30.",
      "The description is short (8 characters); aim for at least 70.",
    ]);
  });

  it("flags ones search results would cut off", () => {
    expect(lengthFindings(title, description, { titlePx: 601, descPx: 991 }).map((f) => f.text)).toEqual([
      "The title is too wide for search results and will be cut off.",
      "The description is too wide for search results and will be cut off.",
    ]);
  });
});

describe("image alt text", () => {
  const image = (alt: string, url = "/api/v1/media/1/raw") => ({ kind: "image", attrs: { url, alt }, children: [] });

  it("says nothing without images, and ignores unset ones", () => {
    expect(altFindings([image("", "")] as never)).toEqual([]);
  });

  it("counts images without alt text, nested ones too", () => {
    const blocks = [
      image("A loaf"),
      { kind: "gallery", attrs: {}, children: [image(" "), image("")] },
      { kind: "media_text", attrs: { url: "/a.jpg", alt: "", text: "" }, children: [] },
      { kind: "cover", attrs: { url: "/b.jpg", text: "" }, children: [] },
    ];
    expect(altFindings(blocks as never)).toEqual([{ level: "warn", text: "3 of 4 images have no alt text; describe each one unless it is decoration." }]);
  });

  it("is satisfied when every image has it", () => {
    expect(altFindings([image("A loaf")] as never)).toEqual([{ level: "ok", text: "Every image has alt text." }]);
  });

  it("shows in the panel", async () => {
    const user = mount({ blocks: [image("")] as never });
    await user.click(screen.getByRole("button", { name: /^Images/ }));
    expect(screen.getByText(/1 of 1 image has no alt text/)).toBeInTheDocument();
  });
});

describe("internal link suggestions", () => {
  const found = [
    { phrase: "rye flour", post_id: "2", title: "Rye flour", url: "/post/rye-flour" },
    { phrase: null, post_id: "3", title: "Baking days", url: "/post/baking-days" },
  ];
  const reply = (body: unknown, ok = true) => vi.fn().mockResolvedValue({ ok, json: () => Promise.resolve(body) });

  it("asks the site and applies a suggestion once", async () => {
    const fetch = reply(found);
    vi.stubGlobal("fetch", fetch);
    const onApplyLink = vi.fn().mockReturnValue(true);
    const user = mount({ document: { blocks: [] }, onApplyLink });
    await user.click(screen.getByRole("button", { name: /^Links/ }));
    await user.click(screen.getByRole("button", { name: "Suggest internal links" }));
    await user.click(await screen.findByRole("button", { name: "Link it" }));
    expect(onApplyLink).toHaveBeenCalledWith(found[0]);
    expect(screen.queryByRole("button", { name: "Link it" })).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Add link" })).toBeInTheDocument();
    expect(JSON.parse(fetch.mock.calls[0]?.[1]?.body as string)).toEqual({ content: { blocks: [] }, exclude_post_id: null });
    vi.unstubAllGlobals();
  });

  it("keeps a suggestion that could not be applied", async () => {
    vi.stubGlobal("fetch", reply(found));
    const user = mount({ document: {}, onApplyLink: () => false });
    await user.click(screen.getByRole("button", { name: /^Links/ }));
    await user.click(screen.getByRole("button", { name: "Suggest internal links" }));
    await user.click(await screen.findByRole("button", { name: "Link it" }));
    expect(screen.getByRole("button", { name: "Link it" })).toBeInTheDocument();
    vi.unstubAllGlobals();
  });

  it("says why when the site cannot answer", async () => {
    vi.stubGlobal("fetch", reply({ message: "not allowed" }, false));
    const user = mount({ document: {}, onApplyLink: () => true });
    await user.click(screen.getByRole("button", { name: /^Links/ }));
    await user.click(screen.getByRole("button", { name: "Suggest internal links" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("not allowed");
    vi.unstubAllGlobals();
  });
});

describe("software application structured data", () => {
  it("offers the type and asks for the system, category and price", async () => {
    const onChange = vi.fn();
    const user = mount({ chrome: { ...chrome, schema_type: "software" }, onChange });
    await user.click(screen.getByRole("button", { name: /^Structured data/ }));
    expect(screen.getByRole("option", { name: "Software application" })).toBeInTheDocument();
    await user.type(screen.getByLabelText("Operating system"), "L");
    expect(onChange).toHaveBeenCalledWith({ software_os: "L" });
    expect(screen.getByLabelText("Application category")).toBeInTheDocument();
    expect(screen.getByLabelText("Price")).toBeInTheDocument();
    expect(screen.getByTestId("schema-check")).toHaveTextContent(/leave the price empty/);
  });
});
