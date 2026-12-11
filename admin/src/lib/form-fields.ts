import type { FormField } from "@/api/client";

/** The patch for a field whose kind changes. A consent field is always
 * required and its options hold only its privacy link, so choices do not
 * carry over into it, and its link does not carry over out of it. */
export function kindChange(f: FormField, kind: FormField["kind"]): Partial<FormField> {
  if (kind === "consent") return { kind, required: true, options: [] };
  if (f.kind === "consent") return { kind, options: [] };
  return { kind };
}
