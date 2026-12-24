//! What a run found, what of it the model was given, and the four tools it
//! works with. The model names pages by number; addresses stay here.

use std::future::Future;
use std::pin::Pin;

use serde_json::{json, Value};
use vyasa_common::AppError;

use super::meter::Meter;
use super::{check, quarter_tokens, Page, Pages, Source, RESULTS_MAX};
use crate::agent::{FinishCheck, ToolDef, Toolbox};

/// The longest page block, its wrapper included. The agent loop cuts a
/// longer tool output, and the cut would take the closing tag.
const BLOCK_CHARS: usize = 6_000;
/// The least text a page block is worth sending for.
const TEXT_MIN: usize = 200;
/// The most pages one model is given.
const GIVEN_MAX: usize = 8;
/// The most searches of a run, the host's own included.
const SEARCHES_MAX: usize = 4;
/// The pages the strong model gets.
const TOP_PAGES: usize = 3;
/// The longest search text, in bytes: the site search's own limit.
const QUERY_BYTES: usize = 256;
/// The most page numbers an answer may give.
const CITED_MAX: usize = 10;
const TITLE_CHARS: usize = 120;
const VERSION_CHARS: usize = 40;

const DONE: &str = "Done.";
const OVER: &str = "The run is over.";
const NO_FINISH: &str = "the visitor sees only what the `answer` or `not_found` tool gets; \
call one of them";

/// The pages a run found, numbered from 1 in the order they were found.
pub(super) struct Desk<'p, P: Pages> {
    pages: &'p P,
    found: Vec<Found<P::Id>>,
    searches: usize,
    complete: bool,
}

struct Found<I> {
    source: Source<I>,
    state: State,
}

enum State {
    /// The model has its title at most.
    Listed,
    /// The model was given `part` of the text of `page`.
    Given { part: String, page: Page },
    /// It is not public any more.
    Gone,
}

impl<'p, P: Pages> Desk<'p, P> {
    pub(super) fn new(pages: &'p P) -> Self {
        Self {
            pages,
            found: Vec::new(),
            searches: 0,
            complete: true,
        }
    }

    /// Whether every search covered the whole site.
    pub(super) fn complete(&self) -> bool {
        self.complete
    }

    /// Searches, and numbers the pages that are new. Gives the numbers of
    /// all hits, best first.
    pub(super) async fn search(&mut self, words: &str) -> Result<Vec<usize>, AppError> {
        self.searches += 1;
        let words = words.trim();
        let words = &words[..words.floor_char_boundary(QUERY_BYTES)];
        // Until the search is back, not all of the site was searched.
        let complete = std::mem::replace(&mut self.complete, false);
        let hits = self.pages.search(words, RESULTS_MAX).await?;
        self.complete = complete && hits.complete;
        let mut numbers = Vec::new();
        for source in hits.pages.into_iter().take(RESULTS_MAX) {
            let known = self
                .found
                .iter()
                .position(|found| found.source.page == source.page);
            let fresh = Found {
                source,
                state: State::Listed,
            };
            let index = known.unwrap_or(self.found.len());
            match self.found.get_mut(index) {
                // It is public again; the model has to read it to cite it.
                Some(found) if matches!(found.state, State::Gone) => *found = fresh,
                Some(_) => {}
                None => self.found.push(fresh),
            }
            numbers.push(index + 1);
        }
        Ok(numbers)
    }

    /// The first `count` pages that can be read, as blocks.
    pub(super) async fn give_first(&mut self, count: usize) -> Result<String, AppError> {
        let mut blocks = Vec::new();
        for index in 0..self.found.len() {
            if blocks.len() == count {
                break;
            }
            if let Read::Block(block, _) = self.give(index, BLOCK_CHARS, |_| 1).await? {
                blocks.push(block);
            }
        }
        Ok(blocks.join("\n\n"))
    }

    /// The top pages for a model that has seen none, in at most `budget`
    /// quarter tokens. What another model was given does not count for it.
    pub(super) async fn give_top(&mut self, budget: usize) -> Result<String, AppError> {
        for found in &mut self.found {
            if matches!(found.state, State::Given { .. }) {
                found.state = State::Listed;
            }
        }
        let mut left = budget;
        let mut blocks = Vec::new();
        for index in 0..self.found.len() {
            if blocks.len() == TOP_PAGES {
                break;
            }
            // An even share; what a short page leaves goes to the next.
            let room = left / (TOP_PAGES - blocks.len());
            if let Read::Block(block, cost) = self.give(index, room, quarter_tokens).await? {
                left = left.saturating_sub(cost);
                blocks.push(block);
            }
        }
        Ok(blocks.join("\n\n"))
    }

    /// The numbers and titles of the pages the model was not given.
    pub(super) fn others(&self) -> String {
        let lines: Vec<String> = (1..)
            .zip(&self.found)
            .filter(|(_, found)| matches!(found.state, State::Listed))
            .map(|(number, found)| line(number, &found.source))
            .collect();
        lines.join("\n")
    }

    /// The cited pages, read once more. `None` when one of them is not
    /// public now, or anything in it changed since the model was given it:
    /// a correction can stand below the part the model has.
    pub(super) async fn sources(
        &mut self,
        cited: &[usize],
    ) -> Result<Option<Vec<Source<P::Id>>>, AppError> {
        let mut sources = Vec::new();
        let mut whole = !cited.is_empty();
        for &number in cited {
            let Some(found) = self.found.get_mut(number.wrapping_sub(1)) else {
                whole = false;
                continue;
            };
            let now = self.pages.read(&found.source.page).await?;
            match (&found.state, now) {
                (State::Given { page, .. }, Some(now)) if *page == now => {
                    sources.push(found.source.clone());
                }
                (_, Some(_)) => whole = false,
                (_, None) => {
                    found.state = State::Gone;
                    whole = false;
                }
            }
        }
        Ok(whole.then_some(sources))
    }

    /// The pages found, without those that are gone.
    pub(super) fn results(&self) -> Vec<Source<P::Id>> {
        self.found
            .iter()
            .filter(|found| !matches!(found.state, State::Gone))
            .take(RESULTS_MAX)
            .map(|found| found.source.clone())
            .collect()
    }

    /// Reads a page for the model, in at most `room`, counted with `cost`.
    async fn give(
        &mut self,
        index: usize,
        room: usize,
        cost: fn(char) -> usize,
    ) -> Result<Read, AppError> {
        let Some(found) = self.found.get_mut(index) else {
            return Ok(Read::Unknown);
        };
        let Some(page) = self.pages.read(&found.source.page).await? else {
            found.state = State::Gone;
            return Ok(Read::Gone);
        };
        // The search may have an older title or address.
        found.source.url.clone_from(&page.url);
        if !page.title.trim().is_empty() {
            found.source.title.clone_from(&page.title);
        }
        let text = as_data(page.text.trim());
        let open = opening(index + 1, &found.source);
        let close = "\n</page>";
        // The two characters part this block from the next.
        let around = count(&open, cost) + count(close, cost) + 2 * cost('\n');
        let room = room.saturating_sub(around);
        if text.is_empty() || room < TEXT_MIN {
            return Ok(Read::Empty);
        }
        let part = cut(&text, room, cost);
        let used = around + count(part, cost);
        let block = format!("{open}{part}{close}");
        found.state = State::Given {
            part: part.to_owned(),
            page,
        };
        Ok(Read::Block(block, used))
    }

    fn state(&self, number: usize) -> Option<&State> {
        Some(&self.found.get(number.checked_sub(1)?)?.state)
    }

    fn given(&self) -> usize {
        self.found
            .iter()
            .filter(|found| matches!(found.state, State::Given { .. }))
            .count()
    }

    /// The titles and given texts of `numbers`; `None` when the model was
    /// not given one of them.
    fn given_texts(&self, numbers: &[usize]) -> Option<Vec<&str>> {
        let mut texts = Vec::new();
        for number in numbers {
            let found = self.found.get(number.checked_sub(1)?)?;
            let State::Given { part, .. } = &found.state else {
                return None;
            };
            texts.push(found.source.title.as_str());
            texts.push(part.as_str());
        }
        Some(texts)
    }
}

/// What reading a page for the model gave.
enum Read {
    /// The block, and what it costs.
    Block(String, usize),
    /// The page has no text, or there is no room for it.
    Empty,
    Gone,
    Unknown,
}

/// How one model's run ended.
pub(super) enum Verdict {
    /// The answer passed the checks; its pages are not read again yet.
    Answer { text: String, cited: Vec<usize> },
    /// The model says the pages do not answer the question.
    NotFound,
    /// The answer did not pass the checks.
    Refused,
    /// The model used its calls without a result.
    OutOfTurns,
    /// The site could not be searched or read.
    Broken,
    /// A model call failed.
    Failed,
}

/// The tools of one model's run.
pub(super) struct AskTools<'d, 'p, P: Pages> {
    desk: &'d mut Desk<'p, P>,
    meter: Meter,
    /// Whether the model may search and read, and gets a correction.
    looking: bool,
    finish: FinishCheck,
    refused: bool,
    verdict: Option<Verdict>,
}

impl<'d, 'p, P: Pages> AskTools<'d, 'p, P> {
    pub(super) fn new(desk: &'d mut Desk<'p, P>, meter: Meter, looking: bool) -> Self {
        let finish = FinishCheck::default();
        finish.set(Some(NO_FINISH.to_owned()));
        Self {
            desk,
            meter,
            looking,
            finish,
            refused: false,
            verdict: None,
        }
    }

    /// The verdict, if the model gave one, and whether it was corrected.
    pub(super) fn end(self) -> (Option<Verdict>, bool) {
        let corrected = self.refused || self.finish.state().retried;
        (self.verdict, corrected)
    }

    fn settle(&mut self, verdict: Verdict) {
        self.verdict = Some(verdict);
        self.finish.set(None);
        self.meter.settle();
    }

    async fn run(&mut self, name: &str, input: &Value) -> Result<String, String> {
        if self.verdict.is_some() {
            return Err(OVER.to_owned());
        }
        match name {
            "answer" => self.answer(input),
            "not_found" => {
                self.settle(Verdict::NotFound);
                Ok(DONE.to_owned())
            }
            "search" if self.looking => self.search(input).await,
            "read_page" if self.looking => self.read_page(input).await,
            _ => Err("There is no such tool.".to_owned()),
        }
    }

    async fn search(&mut self, input: &Value) -> Result<String, String> {
        let words = input.get("words").and_then(Value::as_str).unwrap_or("");
        if words.trim().is_empty() {
            return Err("Give the words to search for.".to_owned());
        }
        if self.desk.searches >= SEARCHES_MAX {
            return Err("No more searches in this run.".to_owned());
        }
        let Ok(numbers) = self.desk.search(words).await else {
            self.settle(Verdict::Broken);
            return Err(OVER.to_owned());
        };
        let lines: Vec<String> = numbers
            .into_iter()
            .filter_map(|number| {
                let found = self.desk.found.get(number - 1)?;
                let line = line(number, &found.source);
                match found.state {
                    State::Listed => Some(line),
                    State::Given { .. } => Some(format!("{line} - you have it")),
                    State::Gone => None,
                }
            })
            .collect();
        if lines.is_empty() {
            return Ok("No page matches these words.".to_owned());
        }
        Ok(lines.join("\n"))
    }

    async fn read_page(&mut self, input: &Value) -> Result<String, String> {
        let Some(number) = input.get("page").and_then(page_number) else {
            return Err("Give the number of a page that was found.".to_owned());
        };
        if matches!(self.desk.state(number), Some(State::Given { .. })) {
            return Err(format!("You already have page {number}."));
        }
        if self.desk.given() >= GIVEN_MAX {
            return Err("No more pages in this run.".to_owned());
        }
        let Some(index) = number.checked_sub(1) else {
            return Err("No page has this number.".to_owned());
        };
        match self.desk.give(index, BLOCK_CHARS, |_| 1).await {
            Ok(Read::Block(block, _)) => Ok(block),
            Ok(Read::Empty) => Err("This page has no text.".to_owned()),
            Ok(Read::Gone) => Err("This page is no longer available.".to_owned()),
            Ok(Read::Unknown) => Err("No page has this number.".to_owned()),
            Err(_) => {
                self.settle(Verdict::Broken);
                Err(OVER.to_owned())
            }
        }
    }

    fn answer(&mut self, input: &Value) -> Result<String, String> {
        match self.checked(input) {
            Ok((text, cited)) => {
                self.settle(Verdict::Answer { text, cited });
                Ok(DONE.to_owned())
            }
            Err(reason) => {
                // One correction in a run: for an answer, or for a finish
                // without one.
                if !self.looking || self.refused || self.finish.state().retried {
                    self.settle(Verdict::Refused);
                    return Err(OVER.to_owned());
                }
                self.refused = true;
                self.finish.set(None);
                Err(format!(
                    "Not shown: {reason}. Correct it once, or call `not_found`."
                ))
            }
        }
    }

    fn checked(&self, input: &Value) -> Result<(String, Vec<usize>), &'static str> {
        let text = input.get("text").and_then(Value::as_str).unwrap_or("");
        let mut cited: Vec<usize> = Vec::new();
        for value in input
            .get("pages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let number = page_number(value).ok_or("`pages` takes page numbers")?;
            if !cited.contains(&number) {
                cited.push(number);
            }
        }
        if cited.is_empty() {
            return Err("give the numbers of the pages the answer was taken from");
        }
        if cited.len() > CITED_MAX {
            return Err("give only the pages the answer was taken from");
        }
        let Some(given) = self.desk.given_texts(&cited) else {
            return Err("you were not given the text of one of these pages");
        };
        let text = check::answer(text, &given)?;
        Ok((text, cited))
    }
}

impl<P: Pages> Toolbox for AskTools<'_, '_, P> {
    fn tools(&self) -> Vec<ToolDef> {
        tool_defs(self.looking)
    }

    fn call<'a>(
        &'a mut self,
        name: &str,
        input: &Value,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        let name = name.to_owned();
        let input = input.clone();
        Box::pin(async move { self.run(&name, &input).await })
    }

    fn finish_check(&self) -> Option<FinishCheck> {
        self.looking.then(|| self.finish.clone())
    }
}

/// The tools of a run; only a model that may look around gets the first two.
pub(super) fn tool_defs(looking: bool) -> Vec<ToolDef> {
    let mut tools = Vec::new();
    if looking {
        tools.push(ToolDef {
            name: "search",
            description: "Search the site's public pages. Gives numbered titles.",
            input_schema: json!({
                "type": "object",
                "properties": {"words": {"type": "string"}},
                "required": ["words"]
            }),
        });
        tools.push(ToolDef {
            name: "read_page",
            description: "Read a found page by its number.",
            input_schema: json!({
                "type": "object",
                "properties": {"page": {"type": "integer"}},
                "required": ["page"]
            }),
        });
    }
    tools.push(ToolDef {
        name: "answer",
        description: "Answer the visitor. `pages`: the numbers of only the pages the answer \
was taken from.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "text": {"type": "string"},
                "pages": {"type": "array", "items": {"type": "integer"}}
            },
            "required": ["text", "pages"]
        }),
    });
    tools.push(ToolDef {
        name: "not_found",
        description: "The pages do not answer the question.",
        input_schema: json!({"type": "object", "properties": {}}),
    });
    tools
}

/// `text` with no tag of the prompt's own in it, character for character.
pub(super) fn as_data(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let tag = rest.trim_start();
        let tag = tag.strip_prefix('/').unwrap_or(tag).trim_start();
        let own = ["page", "question"].iter().any(|name| {
            tag.get(..name.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(name))
        });
        out.push(if own { '‹' } else { '<' });
    }
    out.push_str(rest);
    out
}

/// A number, also when the model wrote it as a string.
fn page_number(value: &Value) -> Option<usize> {
    match value {
        Value::String(text) => text.trim().parse().ok(),
        value => usize::try_from(value.as_u64()?).ok(),
    }
}

fn opening<I>(number: usize, source: &Source<I>) -> String {
    let title = label(&source.title, TITLE_CHARS);
    let version = source.version.as_deref().map_or_else(String::new, |v| {
        format!(" version=\"{}\"", label(v, VERSION_CHARS))
    });
    format!("<page number=\"{number}\" title=\"{title}\"{version}>\n")
}

fn line<I>(number: usize, source: &Source<I>) -> String {
    let title = label(&source.title, TITLE_CHARS);
    match &source.version {
        Some(version) => format!("{number}. {title} ({})", label(version, VERSION_CHARS)),
        None => format!("{number}. {title}"),
    }
}

/// A title or version on one line, with nothing that ends an attribute.
fn label(text: &str, max: usize) -> String {
    let text: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .map(|c| match c {
            '"' => '\'',
            '<' => '‹',
            '>' => '›',
            c => c,
        })
        .take(max)
        .collect();
    text
}

fn count(text: &str, cost: fn(char) -> usize) -> usize {
    text.chars().map(cost).sum()
}

/// The start of `text` that fits in `room`: up to the end of a paragraph,
/// or of a word when that would leave out most of it.
fn cut(text: &str, room: usize, cost: fn(char) -> usize) -> &str {
    let mut used = 0;
    let Some((end, _)) = text.char_indices().find(|(_, c)| {
        used += cost(*c);
        used > room
    }) else {
        return text;
    };
    let start = &text[..end];
    let end = start
        .rfind("\n\n")
        .filter(|at| *at >= end / 2)
        .or_else(|| start.rfind(char::is_whitespace))
        .unwrap_or(end);
    start[..end].trim_end()
}
