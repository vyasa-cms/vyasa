# Agent newsroom (skeleton)

Rules for a team of AI agents that drafts posts, checks them and proposes them to a person.

**State: skeleton.** Nothing in Vyasa uses this crate yet. It calls no model, runs no job, has no route
and publishes nothing. `manifest.toml` is not loaded either. All agents are off by default.

| Module | Holds |
|---|---|
| `agents` | the eight agents and the closed list of tools each may use |
| `settings` | switches and limits, with safe defaults |
| `draft` | a draft and the hash of its exact text |
| `handoff` | the steps from assignment to release, as a state machine without I/O |
| `store` | saved assignments and agent runs, one transaction per step |

## Rules the state machine keeps

- The order is assignment, draft, fact-check, editor, person. No step can be skipped.
- A fact-check belongs to one exact text. Any edit removes it, also an edit by a person.
- The researcher writes, the fact-checker judges, the editor proposes. None can do another's step.
- A draft needs a title, a body and at least one source.
- Only a person releases a post. The text of its AI label is `Release::LABEL`; the page that shows the post must print it.
- A failed check allows a limited number of revisions. Then the assignment stops.
- Each step names its round, so a repeated job cannot hand in a second draft.
- Model spending is reserved before a call and has a limit per post.
- A run is known by assignment, step and round. A repeated job starts no second one; a failed run may start again, 3 times in all.
- When an assignment stops, a `newsroom_notice` job is queued with it, unless somebody turned it down. Its worker (`crates/jobs`) mails every active administrator with a confirmed address. Without an SMTP relay the mail is only logged, as all mail is.
- At most 3 posts a day and 3 revisions, whatever the stored settings say.

## Not here yet

The job that runs an agent, the agents' accounts and action log, the admin pages, and
the rules that recognise a topic for a person. This crate only takes the answer of such a check (`TopicCheck`).
