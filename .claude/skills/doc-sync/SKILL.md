---
name: doc-sync
description: Bring ARCHITECTURE.md and ROADMAP.md back in line with recent code changes. Use after adding/removing routes, changing DB schema, stream or job semantics, error codes, timeouts, or whenever a code change might contradict the docs. Also invoked explicitly as /doc-sync after a coding session.
---

# Doc sync

Docs are the contract (see AGENTS.md). This procedure reconciles
ARCHITECTURE.md and ROADMAP.md with the code after a change. It runs **after**
code work, never instead of it.

## Step 1 — inventory the change

```sh
git diff --stat
git diff -- bmcloud-server/src/lib.rs bmcloud-server/src/db.rs
git diff -- bmcloud-server/src
```

List every change that is **externally observable**: new/removed routes,
status codes, auth model, payload shape, protocol semantics (cursor, busy,
hex), timeouts and limits with behavioral meaning, schema tables/columns
that API consumers can see.

Skip internal-only changes: renames, private helpers, refactors. They are
not doc changes. If the only diff is internal, say so and stop.

## Step 2 — map change → doc sections

| Code change | Where it must be reflected |
|---|---|
| route added/removed/renamed | ARCHITECTURE.md "Level 1 — pure REST" endpoint list |
| stream semantics (cursor, busy, chunking, hex) | "Diagram 3" section + streams subsection |
| channel/protocol split (REST vs WSS, HTTPS for blobs) | main diagram, "Three channels" table, "Everything in one table" |
| error codes / auth behavior | "Common rules for all levels" |
| timeouts, history limits, perf constants | "Performance and limits" |
| milestone completed | ROADMAP.md checkbox for that stage |
| new device-facing endpoint | "Diagram 1/2" sequences if the connection flow changed |

## Step 3 — grep for every stale mention

One fact usually lives in several places (diagram + table + summary). Update
ALL of them or none.

```sh
grep -n "<keyword>" ARCHITECTURE.md ROADMAP.md
```

Keywords to grep for, taken from the diff: endpoint path, status code, error
name (`StreamBusy`, …), timeout value, protocol name (WSS, socketcand, hex),
table/column name exposed to devices.

## Step 4 — edit

- Keep the document's format: diagrams and tables, minimal prose; numbers
  only with a source or an explicit "estimate" label.
- Do not renumber or reorder sections.
- Verify structure afterwards: `grep -n '^## ' ARCHITECTURE.md` — the outline
  must be intact.

## Deviations — docs describe the target state

ARCHITECTURE.md is the state to strive for, not a chronicle of workarounds.
Never write «сейчас это сделано», «временно», «пока сделано так» or any other
"current hack" wording about temporary or unfinished solutions into the docs.
If a fact is only true today and contradicts the target architecture, it does
not belong in the docs as an excuse — it is a code problem.

When the code deviates from the docs, do not edit the docs to match the code
and do not "fix" the code on your own. Stop and ask the user which way to
resolve it:

1. bring the code in line with the architecture (default), or
2. accept the deviation as a deliberate decision — only then it becomes the
   new documented contract.

Proceed with the sync only after the user picks one.

## Step 5 — report

In the final message, state:

1. what code change triggered the sync,
2. which doc sections were updated,
3. any code-vs-docs deviation found, and the user's decision on it (code
   brought in line, or deviation accepted as the new contract).

## When NOT to sync

- Internal refactors (see Step 1).
- Architecture decisions that do not exist in code yet: those go the other
   way — propose the change to ARCHITECTURE.md first, ask the user, then code.
