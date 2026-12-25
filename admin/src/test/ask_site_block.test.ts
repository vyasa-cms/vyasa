import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const runtime = readFileSync(resolve(process.cwd(), "../crates/themes/src/components.js"), "utf8");
const AI_NOTICE = "This answer was written by AI from pages on this site and may be wrong";

// The markup the `ask-site` section renders.
const BOX = `<div class="vy-ask"><form class="vy-ask-form" action="/search" method="get">
  <label class="vy-ask-field"><span>Your question</span><input type="search" name="s" maxlength="500" required autocomplete="off"></label>
  <button type="submit" class="vy-button">Ask</button></form>
  <div class="vy-ask-answer" role="group" aria-label="Answer" aria-live="polite"></div></div>`;

const fetched = vi.fn();
let native: ReturnType<typeof vi.spyOn>;

function reply(status: number, body: unknown = {}) {
  return new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });
}
function region() {
  return document.querySelector(".vy-ask-answer") as HTMLElement;
}
function links() {
  return Array.from(region().querySelectorAll("a")).map((a) => [a.textContent, a.getAttribute("href")]);
}
async function ask(question: string) {
  const user = userEvent.setup();
  await user.type(screen.getByLabelText("Your question"), `${question}{Enter}`);
}

beforeEach(() => {
  document.body.innerHTML = BOX;
  fetched.mockReset();
  vi.stubGlobal("fetch", fetched);
  native = vi.spyOn(HTMLFormElement.prototype, "submit").mockImplementation(() => undefined);
  new Function(runtime)();
});
afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  document.body.innerHTML = "";
});

describe("Ask this site box", () => {
  it("asks from the keyboard and shows the answer, the AI notice and then the links", async () => {
    fetched.mockResolvedValue(reply(200, {
      outcome: "answered", text: "Open until six.", links: [{ title: "Opening hours", path: "/hours" }], results: [],
    }));
    await ask("When are you open?");
    await screen.findByText("Open until six.");
    expect(fetched).toHaveBeenCalledTimes(1);
    const [address, sent] = fetched.mock.calls[0] as [string, RequestInit];
    expect(address).toBe("/api/v1/ask");
    expect(sent.method).toBe("POST");
    expect(JSON.parse(String(sent.body))).toEqual({ question: "When are you open?" });
    expect(Array.from(region().children).map((c) => c.textContent)).toEqual(["Open until six.", AI_NOTICE, "Opening hours"]);
    expect(links()).toEqual([["Opening hours", "/hours"]]);
    expect(region()).toHaveAttribute("aria-live", "polite");
    expect(native).not.toHaveBeenCalled();
  });

  it("marks the form busy while it waits, and names the region the answer comes into", async () => {
    let arrive: (r: Response) => void = () => undefined;
    fetched.mockReturnValue(new Promise<Response>((done) => { arrive = done; }));
    await ask("q");
    const form = document.querySelector(".vy-ask-form");
    expect(form).toHaveAttribute("aria-busy", "true");
    expect(screen.getByRole("group", { name: "Answer" })).toHaveTextContent("Looking through this site…");
    arrive(reply(200, { outcome: "answered", text: "Yes.", links: [], results: [] }));
    await screen.findByText("Yes.");
    await waitFor(() => expect(form).not.toHaveAttribute("aria-busy"));
  });

  it("sets the answer and the page titles as text, never as HTML", async () => {
    const bad = "<script>window.hit = 1</script><img src=x onerror=alert(1)>";
    fetched.mockResolvedValue(reply(200, { outcome: "answered", text: bad, links: [{ title: bad, path: "/a" }], results: [] }));
    await ask("q");
    await screen.findByText(AI_NOTICE);
    expect(region().querySelector("script, img")).toBeNull();
    expect(region().querySelector(".vy-ask-text")?.textContent).toBe(bad);
    expect(links()).toEqual([[bad, "/a"]]);
  });

  it("draws only links to this site", async () => {
    const paths = ["https://evil.example/", "//evil.example", "/\\evil.example", "/\t/evil.example", "javascript:alert(1)", "", null, "/fine"];
    fetched.mockResolvedValue(reply(200, { outcome: "answered", text: "A.", links: paths.map((path) => ({ title: "t", path })), results: [] }));
    await ask("q");
    await screen.findByText("A.");
    expect(links()).toEqual([["t", "/fine"]]);
  });

  it("shows the search results when the site has no answer, without the AI notice", async () => {
    fetched.mockResolvedValue(reply(200, { outcome: "not_found", text: "", links: [], results: [{ title: "Contact", path: "/contact" }] }));
    await ask("q");
    await screen.findByText("The pages of this site do not seem to answer this. These pages may help:");
    expect(links()).toEqual([["Contact", "/contact"]]);
    expect(region()).not.toHaveTextContent(AI_NOTICE);
  });

  it("links to the search page when there is no answer and no result", async () => {
    fetched.mockResolvedValue(reply(200, { outcome: "unavailable", text: "", links: [], results: [] }));
    await ask("a & b");
    await screen.findByText("There is no answer right now.");
    expect(links()).toEqual([["Search this site for these words", "/search?s=a%20%26%20b"]]);
  });

  it("says to try later when there were too many questions", async () => {
    fetched.mockResolvedValue(reply(429));
    await ask("q");
    await screen.findByText("Too many questions for now. Please try again later.");
    expect(links()).toEqual([["Search this site for these words", "/search?s=q"]]);
    expect(native).not.toHaveBeenCalled();
  });

  it.each([
    ["the route is off", () => Promise.resolve(reply(404))],
    ["the server fails", () => Promise.resolve(reply(500))],
    ["the network fails", () => Promise.reject(new TypeError("offline"))],
  ])("falls back to the site's search when %s", async (_name, answer) => {
    fetched.mockImplementation(answer);
    await ask("q");
    await waitFor(() => expect(native).toHaveBeenCalledTimes(1));
    expect(region()).toBeEmptyDOMElement();
    expect(screen.getByLabelText("Your question")).toHaveValue("q");
  });

  it("sends one question at a time and says that it is looking", async () => {
    let finish: (r: Response) => void = () => undefined;
    fetched.mockImplementation(() => new Promise<Response>((done) => { finish = done; }));
    const user = userEvent.setup();
    await user.type(screen.getByLabelText("Your question"), "q{Enter}{Enter}");
    await user.click(screen.getByRole("button", { name: "Ask" }));
    expect(fetched).toHaveBeenCalledTimes(1);
    expect(region()).toHaveTextContent("Looking through this site…");
    finish(reply(200, { outcome: "answered", text: "One.", links: [], results: [] }));
    await screen.findByText("One.");
    fetched.mockResolvedValue(reply(200, { outcome: "answered", text: "Two.", links: [], results: [] }));
    await user.click(screen.getByRole("button", { name: "Ask" }));
    await screen.findByText("Two.");
    expect(fetched).toHaveBeenCalledTimes(2);
  });

  it("does not ask an empty question", async () => {
    await ask("   ");
    expect(fetched).not.toHaveBeenCalled();
  });
});
