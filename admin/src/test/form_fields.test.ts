import { describe, expect, it } from "vitest";
import type { FormField } from "@/api/client";
import { kindChange } from "@/lib/form-fields";

const field = (patch: Partial<FormField>): FormField => ({ key: "k", label: "K", kind: "text", required: false, options: [], ...patch });

describe("kindChange", () => {
  it("makes a consent field required and drops the choices it had", () => {
    expect(kindChange(field({ kind: "select", options: ["a", "b"] }), "consent")).toEqual({ kind: "consent", required: true, options: [] });
  });
  it("drops the privacy link when a consent field becomes another kind", () => {
    expect(kindChange(field({ kind: "consent", required: true, options: ["/privacy"] }), "select")).toEqual({ kind: "select", options: [] });
  });
  it("keeps everything else for other kinds", () => {
    expect(kindChange(field({ kind: "text", options: ["x"] }), "select")).toEqual({ kind: "select" });
  });
});
