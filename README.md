# duo-orchestra

A Claude Code plugin that lets Opus act as a conductor and hand work to cheaper workers:
Claude subagents (Haiku / Sonnet / Opus) and Google's Gemini models (Hydrogen / Neon / Carbon, through the Antigravity CLI `agy`).

日本語の詳しい説明は [plugins/duo-orchestra/README.md](plugins/duo-orchestra/README.md)（本来の文書は日本語です）。

## What it does

- **Routing** – `agy-run.sh route <kind>` suggests who should do a task (impl, impl-repo, debug, perf, review, grade, ask, read, handoff), based on the remaining quota of each side, cost, and measured success rates. It never sends everything to one side.
- **Gemini as a worker** – `read` (answers questions about a repo), `write` (edits in a throwaway git worktree, optionally with `--test "<cmd>"` and automatic fix rounds), `review` (parallel reviews by angle, then verification), `batch`, `debate`.
- **Advisors** – when a fix keeps failing, Fable (Claude) or Carbon (Gemini) is asked once for a short diagnosis. Capped per task and per hour.
- **Safety**
  - Before anything is sent to Gemini, file names and contents are checked for secrets (keys, tokens, `.env`, …). Matches stop the run with `BLOCKED`.
  - You can add your own stop words (`--deny`, `AGY_DENY_WORDS`) and your own pre-send command (`AGY_PRESEND_CMD`).
  - Gemini runs inside a bubblewrap sandbox. It cannot see your home directory, other repos, `/run`, or the caller's environment variables, and it can only write to its worktree.
  - Tests run in the same sandbox without network access.
  - A `PreToolUse` hook only lets a few explicit, simple `agy-run.sh` call shapes through without asking; any other command that runs the plugin's scripts or touches its config asks you first. Read-only commands are left alone.
  - Checks that could not be completed (file-count limit reached, links pointing outside, special files) are never bypassed by `--allow-secrets`.
  - The write sandbox no longer allows `python3`, `pytest` or `uv` by default (add them with `AGY_WRITE_COMMANDS` if you accept the risk). The sandbox that runs your tests does not get the Gemini sign-in files.

## Requirements

- Linux (the bundled `bin/agy-run` is x86_64; elsewhere rebuild with `plugins/duo-orchestra/rust/build.sh`, needs Rust)
- Claude Code
- bubblewrap (`bwrap`, e.g. `apt install bubblewrap`). Without it the plugin refuses to run unless you set `AGY_SANDBOX=0` yourself.
- Antigravity CLI (`agy`), signed in once by running `agy`
- A Google AI Pro / Ultra plan (Neon and Carbon need a paid plan)

## Install

```bash
claude plugin marketplace add takayoshitoyoda05/duo-orchestra
claude plugin install duo-orchestra@duo-orchestra
```

Then just work as usual: the `orchestra` skill tells Opus when to delegate. Manual commands: `/duo-orchestra:ask`, `/duo-orchestra:assign`, `/duo-orchestra:debate`.

## Limits (read before using on sensitive code)

- The secret check only finds things with a recognizable shape or name. Custom secret formats, compressed or encrypted content, and the middle of files over 64 MB can slip through. For material that must never leave your machine, use stop words or keep it out of the repo.
- The sandbox shows `/` read-only and hides only where personal data usually lives (`/home`, `/mnt`, `/media`, `/srv`, `/tmp`, `/run`). `/opt`, `/var`, `/etc`, and repos stored elsewhere are visible.
- Gemini's sandbox has network access and can reach services on `localhost`. `uv sync` before a `write` may run the repo's build backend in that sandbox. Do not use it on repos you do not trust.
- The hook prevents mistakes, not deliberate evasion.
- Your prompts and Gemini's answers are kept in `.agy/` inside the repo (git-excluded, mode 0700). Remove them with `agy-run.sh clean`.
- Using Gemini through `agy` is subject to Google's terms. Using Claude is subject to Anthropic's.

## License

MIT
