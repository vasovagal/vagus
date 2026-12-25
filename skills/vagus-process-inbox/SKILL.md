---
name: vagus-process-inbox
description: "File the notes in the vagus inbox into Projects, Areas, Resources and Archive, one yes at a time. Only when the user starts it."
allowed-tools: Bash(vagus *), Read
disable-model-invocation: true
---

<!-- Source: github.com/vasovagal/vagus, skills/vagus-process-inbox/SKILL.md. `vagus skills install` replaces this copy, so change it there. -->

1. `vagus inbox --json` lists it. A time window goes in the command: `--since 5d` (`h`, `d`, `m`, `y`).
2. For each note, read `~/brain/<path>` and run `vagus file "<path>" --suggest --json`, which ranks folders by the notes already in them.
3. Propose one folder, and a clearer title if it needs one. **Move nothing without a yes for that note.** Then `vagus file "<path>" --to "<folder>"`.
4. Say what was filed and what's left, inside the window and outside it.

File by what the note is for: `10-Projects/<name>` has an end, `20-Areas/<name>` is an ongoing duty, `30-Resources/<topic>` is worth knowing, `40-Archive/<name>` is over. In doubt, take the earlier one.
