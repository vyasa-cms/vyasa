/**
 * The two marks that say an empty field is a decision: `decorative` on a
 * picture without alt text, `layout` on a table without a header row. A mark is
 * `true` or absent, and the server refuses a block that has both the mark and
 * the field it speaks for, so filling the field always takes the mark off.
 */
type Attrs = Record<string, unknown>;

const isBlank = (v: unknown): boolean => typeof v !== "string" || v.trim() === "";

function without(attrs: Attrs, key: string): Attrs {
  const { [key]: _dropped, ...rest } = attrs;
  return rest;
}

export const isDecorative = (attrs: Attrs): boolean => attrs["decorative"] === true;

/** A picture's attributes with this alt text. */
export function withAlt(attrs: Attrs, alt: string): Attrs {
  const next = { ...attrs, alt };
  return isBlank(alt) ? next : without(next, "decorative");
}

export function withDecorative(attrs: Attrs, on: boolean): Attrs {
  return on ? { ...attrs, alt: "", decorative: true } : without(attrs, "decorative");
}

/** The alt text after choosing another file: what the author decided stays. */
export function altForFile(attrs: Attrs, fileAlt: string | null | undefined): string {
  if (isDecorative(attrs)) return "";
  return isBlank(attrs["alt"]) ? (fileAlt ?? "") : String(attrs["alt"]);
}

export const isLayoutTable = (attrs: Attrs): boolean => attrs["layout"] === true;

export function withLayout(attrs: Attrs, on: boolean): Attrs {
  return on ? { ...attrs, layout: true } : without(attrs, "layout");
}

/** The library id in a media url, or null for a file from elsewhere. */
export function libraryIdOf(url: unknown): string | null {
  if (typeof url !== "string") return null;
  return /\/api\/v1\/media\/(\d+)\/raw/.exec(url)?.[1] ?? null;
}
