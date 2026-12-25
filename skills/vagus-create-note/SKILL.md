---
name: vagus-create-note
description: "Save something to the user's notes: \"make a note\", \"jot this down\", \"save this for later\"."
argument-hint: "[title]"
allowed-tools: Bash(vagus *)
---

<!-- Source: github.com/vasovagal/vagus, skills/vagus-create-note/SKILL.md. `vagus skills install` replaces this copy, so change it there. -->

Write the finding itself, one idea, not a summary of the chat. No frontmatter; vagus adds it. If the user names another place, such as a repository's docs, write there instead. A question about their notes isn't a request to save one.

```sh
vagus add-note "<title>" --source "<url or 'chat session'>" --print-path <<'NOTE'
<markdown>
NOTE
```

Tell the user the path. If the call dies, look in `~/brain/00-Inbox/` before trying again: the note is written before it's indexed, so a retry makes a second one.
