---
name: vagus-search
description: "Find something in the user's own notes: \"what did I write about X\", \"find that idea\", \"look up a note\"."
argument-hint: "[query]"
allowed-tools: Bash(vagus *), Read
---

<!-- Source: github.com/vasovagal/vagus, skills/vagus-search/SKILL.md. `vagus skills install` replaces this copy, so change it there. -->

```sh
vagus search '<query>' --json --full --rerank --exact --limit 10 --tick-provenance
```

Grade each hit from its `body`, 3 for a direct answer down to 0; the scores are only hints. Answer first, then the one to six notes graded 2 or 3 that back it, each as `path › heading` with the line that matters. One good note is enough, so never pad.

- **A time window** goes in the command: `--since <duration>` (`10h`, `5d`, `3m`, `1y`), without `--tick-provenance`, which it can't be combined with. It goes by when a note was made, not by dates written in it. "Recent" means `1m`; say so.
- **Nothing useful?** One retry in the same window: `--mode bm25` for a name or an error string, `--mode vec --exact` for an idea in other words. Then say there's no match. Don't go on with `find` or `grep`.
- **The code folder you're in can hide notes** (`.vagus/config.json`). `--all` searches everything.

After the first search, record only the notes you showed, so later searches rank better: `vagus tick --events '{"run":<run>,"events":[{"path":…,"provenance":…}]}'`, or `vagus tick '<path>'` after a `--since` search. Don't record a retry. If it fails, move on.
