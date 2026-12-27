import * as React from "react";
import { describe, expect, it } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { BlockEditor } from "@/components/editor/BlockEditor";
import { altForFile, libraryIdOf, withAlt, withDecorative, withLayout } from "@/components/editor/marks";
import type { Block } from "@/components/editor/blocks";

describe("marks", () => {
  it("typing an alt text takes the decorative mark off, blanks do not", () => {
    const marked = withDecorative({ url: "/a.png", alt: "old" }, true);
    expect(marked).toEqual({ url: "/a.png", alt: "", decorative: true });
    expect(withAlt(marked, "  ")).toHaveProperty("decorative", true);
    expect(withAlt(marked, "A bee")).toEqual({ url: "/a.png", alt: "A bee" });
  });

  it("removes a mark instead of writing false", () => {
    expect(withDecorative({ alt: "", decorative: true }, false)).toEqual({ alt: "" });
    expect(withLayout({ rows: [], layout: true }, false)).toEqual({ rows: [] });
  });

  it("keeps what the author decided when the file changes", () => {
    expect(altForFile({ alt: "" }, "From the library")).toBe("From the library");
    expect(altForFile({ alt: "Mine" }, "From the library")).toBe("Mine");
    expect(altForFile({ alt: "", decorative: true }, "From the library")).toBe("");
    expect(altForFile({}, null)).toBe("");
  });

  it("reads the library id only from a library url", () => {
    expect(libraryIdOf("/api/v1/media/42/raw")).toBe("42");
    expect(libraryIdOf("https://example.com/a.png")).toBeNull();
    expect(libraryIdOf(undefined)).toBeNull();
  });
});

function Classic({ initial, seen }: { initial: Block[]; seen: (b: Block[]) => void }) {
  const [blocks, setBlocks] = React.useState(initial);
  return (
    <QueryClientProvider client={new QueryClient()}>
      <BlockEditor
        value={blocks}
        onChange={(next: Block[]) => {
          setBlocks(next);
          seen(next);
        }}
      />
    </QueryClientProvider>
  );
}

describe("the classic editor", () => {
  it("marks a picture as decorative, and typing an alt text unmarks it", () => {
    let last: Block[] = [];
    render(
      <Classic
        initial={[{ kind: "image", attrs: { url: "/a.png", alt: "" }, children: [] }]}
        seen={(b) => { last = b; }}
      />,
    );
    fireEvent.click(screen.getByLabelText(/^Decorative/));
    expect(last[0]?.attrs["decorative"]).toBe(true);
    expect(screen.queryByText(/No alt text yet/)).toBeNull();
    fireEvent.change(screen.getByLabelText("Alt text"), { target: { value: "A bee" } });
    expect(last[0]?.attrs).toEqual({ url: "/a.png", alt: "A bee" });
  });

  it("offers the layout mark only while a table has no header row", () => {
    let last: Block[] = [];
    render(
      <Classic
        initial={[{ kind: "table", attrs: { rows: [["a", "b"]] }, children: [] }]}
        seen={(b) => { last = b; }}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "Layout only" }));
    expect(last[0]?.attrs["layout"]).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Add header row" }));
    expect(last[0]?.attrs).not.toHaveProperty("layout");
    expect(screen.queryByRole("button", { name: "Layout only" })).toBeNull();
  });
});
