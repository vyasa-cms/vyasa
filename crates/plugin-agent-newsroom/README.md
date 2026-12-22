# Agent newsroom (skeleton)

Rules for a team of AI agents that drafts posts, checks them and proposes them to a person.

**State: skeleton.** Nothing in Vyasa uses this crate yet. It calls no model, starts no job, has no route and no
table, and publishes nothing. All agents are off by default.

| Module | Holds |
|---|---|
| `agents` | the eight agents and the closed list of tools each may use |
| `settings` | switches and limits, with safe defaults |
| `draft` | a draft and the hash of its exact text |
| `handoff` | the steps from assignment to release, as a state machine without I/O |

## Rules the state machine keeps

- The order is assignment, draft, fact-check, editor, person. No step can be skipped.
- A fact-check belongs to one exact text. Any edit removes it, also an edit by a person.
- The researcher writes, the fact-checker judges, the editor proposes. None can do another's step.
- Only a person releases a post, and it always carries the AI label.
- A failed check allows a limited number of revisions. Then the assignment stops.
- Each step names its round, so a repeated job cannot hand in a second draft.
- Model spending is reserved before a call and has a limit per post.

## Not here yet

Storage (SQL belongs in `vyasa-db`), the job that runs an agent, the agents' accounts and action log, the admin pages, and
the rules that recognise a topic for a person. This crate only takes the answer of such a check (`TopicCheck`).
