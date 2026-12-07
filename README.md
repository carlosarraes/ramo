# Ramo

Ramo is a fast, review-first diff viewer for the terminal. It turns working-tree changes, revision ranges, patches, and direct file comparisons into one keyboard-first review surface.

It is written entirely in Rust and needs no Node.js, Bun, TypeScript, browser, or language runtime. The normal terminal workflow remains one native `ramo` executable. Ramo includes Hunk-compatible review workflows while keeping Vim-style selection, Markdown comments, tmux sending, live agent sessions, and optional Pi integration. Hunk's top menu bar and dropdowns are intentionally excluded.

```bash
# Review everything changed on the current branch since it diverged from main
ramo diff main...HEAD

# Review staged changes
ramo diff --staged

# Review GitHub PR #123 and publish new comments as one GitHub review
ramo pr 123
```

Ramo means “branch” in Portuguese—a small nod to where most reviews begin.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/carlosarraes/ramo/main/install.sh | bash
```

Or install the Rust package directly:

```bash
cargo install --git https://github.com/carlosarraes/ramo --package ramo --locked
```

On Windows PowerShell:

```powershell
Invoke-WebRequest https://raw.githubusercontent.com/carlosarraes/ramo/main/install.ps1 -OutFile install.ps1
.\install.ps1
```

The release matrix produces one archive containing `ramo` for Linux, macOS, and Windows on x86-64 and ARM64. `install.sh` selects the Linux/macOS tarball; `install.ps1` selects the Windows zip and installs `ramo.exe` under `%LOCALAPPDATA%\Programs\ramo` by default. Existing `ramo-server` installations are left in place.

After a successful Unix install, the script checks for the legacy binary in the same install directory and asks before removing it. It never removes a similarly named program elsewhere on `PATH`. For unattended migration, set `RAMO_REMOVE_LEGACY=yes` or `RAMO_REMOVE_LEGACY=no`.

### Review Maps

Ramo builds an exact Review Map locally from the diff, with file groups, paths, addition/deletion counts, and reviewed-file progress. It needs no server or AI provider.

`ramo pr N` opens the Review Map first. Use `j`/`k` or arrows to move, `h`/`l` to fold or expand, Enter to open one file, `/` to filter, and `M` to switch between map and code. Lowercase `m` keeps its hunk-header binding. Local diffs remain code-first; press `M` for their deterministic map. To open pull requests directly on code, set `[map] start_on = false` or pass `--no-start-on-map`.

### ramo map

`ramo map N` asks a model to split pull request `N` into review chapters (types and contracts first, then the core change, its callers, tests, and mechanical changes last), then opens them in the Review Map pane.

```bash
ramo map 123                      # map with pi (the ask model), open the chapter list
ramo map 123 --provider claude    # map with Claude through cs instead
ramo map 123 --provider codex     # map with Codex through cx instead
ramo map 123 --refresh            # ignore the cache and map again
ramo map 123 --json               # print the map JSON and exit
```

**Forges.** Ramo reads the current repository's remotes, preferring `origin` and otherwise the first remote, in ssh or https form. `github.com` pull requests load through the authenticated [GitHub CLI](https://cli.github.com/) (`gh`); `bitbucket.org` pull requests load through `bt` (`bt pr view N -o json` and `bt pr diff N --no-color --include-tests`, since `bt` leaves test files out by default). An SSH host alias such as `github-tenkaha` is resolved with `ssh -G` and accepted when the resolved hostname is GitHub or Bitbucket; any other host, a failed resolution, a repository without remotes, or a missing `gh`/`bt` binary exits non-zero with an error naming the problem.

**Providers.** The model never runs directly. `--provider pi` (the default) runs `pi -p --provider opencode-go --model deepseek-v4.1-flash --thinking high --no-session --no-tools --no-mcp --no-extensions`, taking the provider, model and thinking level from the `[ask]` settings, so pi has no tools, MCP servers or extensions and keeps no session while it reads untrusted PR text. The alternatives are opt-in: `--provider claude` runs `cs run -p --output-format text --tools "" --strict-mcp-config`, so Claude has no tools or MCP servers, and `--provider codex` runs `cx run -- exec --skip-git-repo-check --sandbox read-only -`, which cannot write files or reach the network. All three receive the prompt on stdin, are limited to 5 minutes and 2 MiB of output, and print `mapping … with <provider>...` on stderr while they run. Ramo sends the PR title, the description (truncated), and a hunk index capped at about 60 KB. When it is over budget, excerpts are shortened first, then dropped for the largest files. A reply that is not valid JSON gets one corrective retry. After that retry, or if the model process fails, `ramo map` exits non-zero and shows the tail of the process's stderr.

Ramo then checks the chapters: unknown hunk ids are dropped, a hunk listed twice stays in its first chapter, empty chapters disappear, mechanical chapters move to the end, and any hunk the model left out lands in a final `Other` chapter. Every hunk ends up in exactly one chapter.

**Cache.** Maps are stored in `$XDG_CACHE_HOME/ramo/maps/<owner_repo>-<N>-<head-sha>.json` (`~/.cache/ramo/maps` when `XDG_CACHE_HOME` is unset), with reviewed-chapter marks next to them in `<same name>.reviewed.json`. A later run for the same head commit reuses the map and its marks without calling the model. A new head commit, or `--refresh`, maps again and starts with no chapters marked reviewed. Switching `--provider` also needs `--refresh` while a map for that head exists.

**Keys.** The chapter list shows each chapter's title, kind, hunk count and why it exists. Mechanical chapters start collapsed. Enter on a chapter, or on one of its files, opens the diff filtered to that chapter's hunks, in chapter order; `M` returns to the list. In the list, `v` marks the selected chapter reviewed (saved immediately) and `T` hides or shows test chapters; `j`/`k`, `h`/`l`, `/` and `?` work as in the Review Map. Notes written in one chapter are kept when you switch chapters and are offered for saving as Markdown when you quit; they are not published to the forge.

**JSON schema** (`--json`, `schema_version` 1; new optional fields may be added without a version bump):

```json
{
  "schema_version": 1,
  "forge": "github",                  // "github" | "bitbucket"
  "repository": "owner/repo",
  "pull_request": 123,
  "title": "Add B",
  "head_sha": "4f1c…",                // Bitbucket reports a 12-character short hash
  "base_ref": "main",
  "provider": "claude",               // "claude" | "codex"
  "generated_at": "2026-12-01T12:00:00.000Z",
  "chapters": [
    {
      "id": "c1",
      "title": "New types",
      "why": "Adds the B struct the rest of the change uses",
      "kind": "core",                 // "core" | "support" | "tests" | "mechanical"
      "hunk_ids": ["h1", "h2"]
    }
  ],
  "hunks": [
    {
      "id": "h1",                     // h1..hN in unified-diff order
      "file": "src/model.rs",
      "previous_file": null,          // set for renames
      "hunk_index": 0,                // position within the file's hunks; null = whole file (binary, pure rename)
      "old_start": 1, "old_lines": 2,
      "new_start": 1, "new_lines": 3,
      "additions": 1, "deletions": 0
    }
  ]
}
```

Chapters are in review order, and `hunks` lists every hunk of the diff, so a consumer can join a chapter's `hunk_ids` to the diff by `file` and `hunk_index`.

Version 0.1.6 removes `ramo-server`, server-backed map enrichment, and the Android app. `ramo server ...` exits with an explicit removal error. Old `review_map_server`, `review_map_token_file`, and `ai_summaries` settings, including their `[map]` equivalents and model settings, produce warnings naming each removed key. Keep only `start_on` in `[map]`. Ask and chat continue to use Pi.

## Verified review inputs

Review patch output from any command:

```bash
git diff --no-color | ramo
git diff --cached --no-color | ramo
gh pr diff 123 --color=never | ramo
```

Review a saved patch or compare two concrete files without an external diff program:

```bash
ramo patch review.patch
ramo patch - < review.patch
ramo diff before.rs after.rs
```

Legacy patch flags remain supported:

```bash
ramo --input review.patch
ramo --input review.patch --output ramo-review.md
ramo --input review.patch --stdout
```

Native repository reviews are also verified:

```bash
ramo diff
ramo diff --staged
ramo diff main...HEAD -- src
ramo show HEAD~1
ramo stash show 'stash@{0}'
```

## GitHub pull request reviews

With the authenticated [GitHub CLI](https://cli.github.com/) installed, run
Ramo inside the target repository:

```bash
gh auth login
ramo pr 123
ramo pr 123 --with-comments
```

Ramo loads a frozen PR snapshot without checking out the branch or changing
the working tree. Language-server navigation (`K`, `gd`, `gr`) reads the head
from a separate cache worktree, so it keeps that promise. It starts on the Review Map; Enter opens the selected file
and `M` returns to the same map position. New inline notes are kept local while you review. Press `q`
to open the publication confirmation, then choose Comment only, Approve, or
Request changes. Press `o` before choosing a verdict to edit the generated
overall comment. At the first prompt, `n` or Escape returns to the review with
all notes intact; `d` explicitly discards them and quits.

By default the overall comment reads `Review submitted from Ramo with N inline
comments.` Set `review_message` in your configuration to replace it with a fixed
body for every verdict — `review_message = "approved"` — or with an empty string
to publish no overall comment at all. Editing the body with `o` always wins over
the configured value.

Immediately before publishing, Ramo checks that the PR head commit still
matches the loaded snapshot. If it changed, nothing is submitted and the notes
remain open. GitHub receives one review containing the overall body and every
new Ramo inline comment. Reviews of your own PR offer Comment only because
GitHub rejects self-approval and self-requested changes.

Add `--with-comments` to fetch one snapshot of unresolved, non-outdated GitHub
inline and file-level review threads. They appear as read-only conversation
cards from every author. Ramo maps comments to the frozen diff when possible;
anything that cannot be mapped remains visible under `Unplaced GitHub comments`.
Publishing still sends only newly created Ramo comments—imported feedback is
never copied into the outgoing review.

Press `z` to lazily fetch unchanged context from the captured base or head commit
through the authenticated GitHub CLI. Ramo does not fetch source blobs when the
review opens, and it caches each result for later expand/collapse actions. If a
snapshot file is missing, inaccessible, too large, or otherwise unavailable,
Ramo shows a dismissible message and keeps the review intact.

Imported threads are a read-only snapshot: Ramo does not reply to or resolve
them, refresh them, watch/reload the PR, or open snapshot files in the local
editor. GitLab and Bitbucket are not supported yet. The view-only generic patch
workflow remains available:

```bash
gh pr diff 123 --color=never | ramo
```

`ramo` selects the nearest Git, Jujutsu, or Sapling checkout. Set `vcs = "git"`, `vcs = "jj"`, or `vcs = "sl"` in user or `.ramo/config.toml` configuration when a checkout contains more than one marker. Jujutsu and Sapling support working-copy and show reviews, and reject staged and stash operations with an explicit diagnostic instead of silently changing semantics.

Working-copy reviews include untracked files by default; use `--exclude-untracked` to omit them. Tracked and untracked files over 1,000,000 bytes or 20,000 lines become bounded placeholders so a review cannot consume unbounded memory. Press `z` to expand collapsed unchanged context from bounded native old/new source readers.

Use `pager` when a command may produce either a diff or ordinary text:

```bash
git diff --no-color | ramo pager
RAMO_TEXT_PAGER="less -R" command-producing-text | ramo pager
```

Diff-shaped input enters the review UI. Other text is sanitized and sent directly to `RAMO_TEXT_PAGER`, then `PAGER`, then `less -R`. Pager settings are parsed into a program and literal arguments without a shell; environment assignments are supported, shell operators are not executed, and recursive `ramo pager` settings fall back safely.

See the [parity ledger](docs/parity/hunk.md) for behavior-by-behavior evidence; commands are not considered complete merely because their arguments parse.

## Performance evidence

`cargo bench --bench parity` runs descriptive, dependency-free stress scenarios for a 50,000-changed-line patch, 2,000 files, 20,000 non-ASCII changed lines, repeated navigation/resizes, and 50 native watch reload generations. It deliberately has no arbitrary timing pass/fail threshold. Retained-state tests separately enforce bounded highlight LRUs and stable controller, geometry, context-source, and watch-generation shapes. The latest local release-mode sample is recorded in [docs/performance.md](docs/performance.md).

## Agent context and inline notes

Attach bounded agent findings to any review with `--agent-context`:

```bash
ramo diff --agent-context review-context.json
ramo patch changes.patch --agent-context review-context.json
```

The sidecar is JSON. Its file order leads the review, renamed files match their current or previous path, and file-backed sidecars reload with the diff:

```json
{
  "version": 1,
  "summary": "Authentication review",
  "files": [
    {
      "path": "src/auth.rs",
      "annotations": [
        {
          "id": "auth-retry",
          "newRange": [42, 44],
          "summary": "The final retry still sleeps.",
          "rationale": "Return immediately after the last failed attempt.",
          "source": "agent",
          "author": "Pi",
          "tags": ["correctness"],
          "confidence": "high",
          "markup": "<badge color=warning>RETRY</badge> Check the <b>last attempt</b>."
        }
      ]
    }
  ]
}
```

Ranges are positive, inclusive, 1-based `[start, end]` pairs named `oldRange` and/or `newRange`. Optional note fields are `id`, `rationale`, `markup`, `tags`, `confidence`, `source`, `title`, `author`, `createdAt`, `updatedAt`, and `editable`. The sidecar is limited to 1 MiB, 2,000 files, and 10,000 annotations; each note allows 64 KiB of markup and 64 KiB of combined summary/rationale text. Text and markup are terminal-control sanitized.

Press `a` to reveal or hide AI/agent notes and `{`/`}` to move between annotated hunks. External notes marked as `source: "user"` remain visible; only notes authored interactively in this `ramo` process are exported as Markdown. Press `c` to start an inline human note, Enter or `Ctrl-S` to save, Shift-Enter for a newline, or Escape to cancel. Clicking a saved human note reopens it for editing; saving it empty removes it.

`--agent-context -` reads the sidecar from stdin only when the review itself does not consume stdin. Patch-stdin and pager-stdin reviews must use a sidecar file.

## Native terminal markup

STML is a small, tolerant terminal markup language rendered directly by Rust inside agent note cards. Preview it without entering the review UI:

```bash
ramo markup render note.stml --width 56 --color auto
printf '<badge color=success>PASS</badge> native' | ramo markup render - --json
ramo markup guide
```

It supports inline emphasis, semantic/named/hex colors, links, badges, keyboard hints, headings, lists, rules, spacers, code blocks, cards, bordered boxes, and responsive rows. Layout uses terminal-cell widths, clips code and wide glyphs safely, and returns bounded degradation notes for malformed or unknown markup. `--color` accepts `auto`, `always`, or `never`; `--theme` selects the preview theme; JSON output is stable `{ "width", "lines", "notes" }`. Parsing is limited to 64 KiB, 2,000 nodes, depth 32, and 20 diagnostics.

## Watch, reload, and editor integration

Use `--watch` with direct files or native repository reviews:

```bash
ramo diff before.rs after.rs --watch
ramo diff --watch
```

Direct files and Git working trees use native filesystem events with a quiet debounce and safety polling. Jujutsu and Sapling use bounded polling. Atomic-save bursts coalesce into one serialized reload; stale generations are rejected, and failures leave the last valid review visible. Press `r` for an immediate reload even when `--watch` is not enabled.

Press `e` to open the selected file at its selected line through `$EDITOR`. `vi`, `vim`, and `nvim` receive `+line`; VS Code and Cursor receive `--goto file:line`; Helix receives `file:line`. Commands are parsed into literal argv without a shell. Terminal editors temporarily return terminal ownership and redraw afterward. On Unix, `Ctrl-z` suspends `ramo`; resuming the job restores the review.

## Live review sessions

Every interactive review registers with a loopback broker served by the same `ramo` executable. A second terminal or an agent can inspect and control the live TUI without a browser, Node.js, Bun, or a separate MCP process:

```bash
ramo session list
ramo session get SESSION_ID
ramo session context SESSION_ID --json
ramo session review SESSION_ID --include-patch --include-notes --json
```

`list` discovers sessions. `get` returns registration metadata, `context` returns the selected file/hunk and note state, and `review` returns the structured file/hunk model. Review exports omit raw patches and notes by default; request them explicitly with `--include-patch` and `--include-notes`. Every session command has human-readable output by default and stable compact JSON with `--json`.

Select a session by its ID or canonical repository root. A repository selector must match exactly one live review:

```bash
ramo session context --repo .
ramo session navigate SESSION_ID --file src/lib.rs --hunk 2
ramo session navigate SESSION_ID --file src/lib.rs --new-line 42
ramo session navigate SESSION_ID --next-comment
```

Hunk numbers are positive and 1-based at the CLI. Navigation also accepts `--old-line`, `--new-line`, and `--prev-comment`. Session paths are a third deterministic selector in the wire protocol; reload exposes it as `--session-path PATH`. Empty, conflicting, missing, and ambiguous selectors fail instead of choosing an arbitrary terminal.

Replace a live review’s source without changing its session ID:

```bash
ramo session reload SESSION_ID -- diff main...HEAD -- src
ramo session reload --repo . -- show HEAD~1
ramo session reload --session-path /dev/pts/7 --source ./nested -- patch review.patch
```

The command after `--` is parsed by the normal typed review CLI. Pager and stdin-backed patch inputs are rejected because they cannot be repeated. Reload is transactional: loading and config resolution must succeed before the visible review or watch plan changes. Selection falls back safely if its target disappears, while human and live comments whose stable file targets remain are preserved.

Live comments use the same native note geometry and STML renderer as in-process agent notes:

```bash
ramo session comment add SESSION_ID --file src/lib.rs --new-line 42 \
  --summary "Check this retry" --rationale "The final attempt still sleeps" \
  --markup '<badge color=warning>RETRY</badge>' --author Pi --focus
ramo session comment list SESSION_ID --type live --json
ramo session comment rm SESSION_ID COMMENT_ID
ramo session comment clear SESSION_ID --file src/lib.rs --yes
```

`comment list --type` accepts `live`, `agent`, `ai`, `user`, or `all`. `comment apply SESSION_ID --stdin` accepts a JSON array (or `{ "comments": [...] }`) of at most 100 comments; `--focus` reveals and selects the first. Clearing requires `--yes`, removes only live comments by default, and touches human notes only with `--include-user` or `--all`.

The broker binds only to loopback and validates HTTP `Host`/`Origin` authority. Configure it with `RAMO_SESSION_HOST` and `RAMO_SESSION_PORT` (default `127.0.0.1:47658`). If the port is busy or held by another service, the review still opens and prints `ramo: live session disabled: …`; only `ramo session` commands need the broker. Non-loopback hosts are rejected. HTTP bodies are limited to 256 KiB, internal frames to 1 MiB, text fields to 64 KiB, and ordinary/reload operations to 5/30-second waits.

Reload filesystem reads are confined to the initial session’s canonical repository root, including symlink resolution. `--source`, direct files, patch files, and `--agent-context` paths outside that root are rejected; `--agent-context -` is not accepted for session reload. Sessions initially opened from stdin or from files outside a repository cannot be remotely reloaded. No session input is evaluated as shell text.

The broker starts on demand, prunes sessions silent for 45 seconds, and exits after 60 idle seconds. Live TUIs reconnect after a broker restart. A stale compatible ramo broker is shut down and replaced; an unrelated service on the configured port is never killed. Normal TUI exit unregisters immediately. `ramo daemon serve` runs the broker in the foreground, and `ramo mcp serve` is a command-compatible alias; the old browser/MCP endpoint is intentionally gone in favor of these native session commands.

`ramo skill path` atomically materializes the embedded `ramo-review` agent skill in the platform data directory and prints its path. The skill instructs agents to use this same native command surface.

## Current controls

The review UI is a continuous file stream with an explicit highlighted cursor. Every file keeps a visible identity header even when the responsive sidebar is hidden. A sticky header shows the review identity, file count, and colored total additions/deletions; the footer shows monotonic changed-line review progress. Unified layout is the default. `--mode split` keeps the side-by-side view, while `--mode auto` uses split layout at 160 columns and unified layout below 160; the sidebar appears at 220 columns. The deprecated `stack` spelling remains accepted as a compatibility alias for `unified`. There is deliberately no dropdown UI.

| Key | Action |
|---|---|
| `j` / `k`, Up/Down | Move to the previous/next diff row |
| `h` / `l` | Focus the left/right side in split layout |
| `W` / `B` | Move to the next/previous symbol on the cursor line. The underlined identifier on the cursor line is the symbol `gd`, `gr` and `K` use; a click sets it too, and moving to another line starts again at that line's first identifier |
| Left/Right | Scroll code horizontally; Shift moves faster |
| `Space` / `f`, `b` | Page down/up |
| `d` / `u`, `Ctrl-d` / `Ctrl-u` | Half-page down/up |
| `gg` / `G`, Home/End | Jump to top/bottom. `g` is a prefix: `gg` jumps to the top, and `g` followed by any other key cancels without moving (a single `g` used to jump) |
| `gd` / `gr` | Go to the definition / list the references of the symbol under the cursor through a language server (see Language servers) |
| `K` | Hover: the language server's type and documentation for the symbol under the cursor; `j`/`k` scroll, `K` or Escape closes |
| `[` / `]` | Previous/next hunk |
| `,` / `.` | Previous/next file |
| `{` / `}` | Previous/next annotated hunk |
| `1` / `2` / `0` | Split/unified/auto layout |
| `s`, `n`, `w`, `m` | Sidebar, line numbers, wrapping, hunk headers |
| `i` | Reveal/hide AI and agent notes |
| `a` | Ask an AI about the change under the cursor; press it again inside the same lines to follow up (off by default; see Ask AI about the diff) |
| `o` | Jump to the next ready AI answer |
| `M` | Open the Review Map with file groups, counts, and progress. `M` again returns to the code |
| `P` | In `ramo pr`, read the pull request description; `j`/`k`, `d`/`u`, `g`/`G` scroll and `P`, `q`, or Escape returns |
| `L` | In `ramo pr`, read the Linear ticket the PR refers to. The identifier is inferred from the branch, title, or a Linear URL in the description; same scroll keys, `L` returns |
| `C` | Open chat. Type a question and press Enter; press `C` again on an empty prompt to return to the diff while the reply arrives. Read-only: the model can read the repository but cannot change anything |
| `M`/`L`/`P`/`C` | Switch straight between the map, the ticket, the PR body, and chat from any of them. Inside chat these switch only while the prompt is empty, so a half-written question still types |
| `Ctrl-Q` | Back to the code from whatever is open |
| `A` | Open the native agent-skill setup; `y`/Enter copies its prompt |
| `z` | Expand/collapse unchanged context |
| `T` | Compact or restore recognized test files |
| `v` | Mark the current file viewed: collapses it, counts toward reviewed progress, and advances to the next file. Git reviews remember it across runs (see Viewed files) |
| `Enter` / click | Expand one compacted file; on a viewed file this also clears its viewed mark, including the remembered one |
| `/` | Focus the file filter; `Tab` returns to review; Escape clears and exits |
| `t`, `?` | Theme selector and controls help |
| `Ctrl-A`/`Ctrl-E`, `Ctrl-U`/`Ctrl-K`, `Ctrl-W`, `Alt-B`/`Alt-F` | Readline editing in every text input: start/end of line, kill to start/end, delete previous word, move by word. `Ctrl-U` kills to the start of the line as it does in bash |
| `V`, `y` | Select lines and copy the plain code through OSC 52 |
| `Y` | Copy the same selection with unified-diff markers (`-` removed, `+` added, space for context) |
| `Ctrl-t`, `Ctrl-Shift-t` | Send the current line/selection to tmux / choose a new target |
| `c` | Create an inline human review note; Enter saves, Shift-Enter adds a line, `Ctrl-s` also saves |
| `e`, `r` | Open in `$EDITOR` / reload now |
| `Ctrl-z` | Suspend and return terminal ownership on Unix |
| `q` | Quit; in `ramo pr`, confirm publication and choose a verdict |

Ordinary line movement follows semantic diff rows rather than treating the viewport as the selection. Page and wheel scrolling move the viewport and place the cursor on the selectable row nearest its center. Hunk and file jumps land on their first diff row; `gg` and `G` clamp to the first and last diff rows.

### Viewed files

Files marked with `v` stay viewed when you quit and reopen the same review, like GitHub's "Viewed" checkbox. The footer counts them as `N/M viewed` next to `Reviewed N%`, dropping the count first on narrow terminals.

A review is identified by the repository, the current branch (`detached` when HEAD is detached), and the diff spec as typed, so `ramo diff origin/development...HEAD`, a plain `ramo diff`, and the same range on another branch each keep their own marks. `ramo pr <n>` is remembered per repository and pull request number. Patch files, stdin, the pager, `ramo map`, and jj or Sapling reviews are not remembered.

A file stays viewed only while its diff is the same: its path, previous path, change kind, and every hunk line's kind and text. Hunk line numbers and blob ids are ignored, so a rebase that only moves the changed lines keeps the mark. When the diff changed, the file opens expanded with `changed since viewed` in its header, also after `r`, watch, or a live reload while Ramo is open. The marker stays until you press `v` on the file again. Pressing `Enter` on a viewed file expands it and forgets the mark.

Marks are stored as one JSON file per review under `$XDG_STATE_HOME/ramo/viewed/` (default `~/.local/state/ramo/viewed/`), named after the repository and target. Set `RAMO_STATE_DIR` to use another directory in place of `$XDG_STATE_HOME/ramo`. Entries for files that left the diff are dropped on the next save, and review files untouched for 90 days are deleted. An unreadable file shows a notice and starts fresh; the next `v` replaces it.

### Language servers

`K`, `gd`, and `gr` use your own language servers: `pyright-langserver` for Python, `vtsls` for TypeScript and JavaScript (including TSX/JSX), and `rust-analyzer` for Rust. Ramo looks for them on `PATH`, then in mason's `~/.local/share/nvim/mason/bin`; a rustup proxy that reports `Unknown binary 'rust-analyzer'` is skipped. Each server starts on the first query for its language, shows `indexing…` in the footer while it initializes, and is shut down when Ramo exits. Pyright runs with `diagnosticMode = "openFilesOnly"` and `typeCheckingMode = "basic"`, and uses the project's `.venv` interpreter when there is one.

The symbol is the one you last clicked on the cursor row, otherwise the first identifier on the line. Queries ask about the head version: added and context lines map to their new line number, and a removed line is refused (`no definition on a removed line`). A definition or a single reference inside the diff moves the cursor there; anything else opens in `$EDITOR` at that line. `gr` with several results opens a list: `j`/`k` move, Enter opens, Escape closes. A missing server names the language, the binary, and the mason directory that was searched; a server that does not answer within 5 seconds (45 for startup) reports a timeout. None of these block the review.

Local diffs use the working tree. Pull request reviews (`ramo pr` and `ramo map`, GitHub or Bitbucket) never switch your branch: Ramo fetches the head into `refs/ramo/lsp/pr-<n>` (GitHub `pull/<n>/head`; Bitbucket Server `pull-requests/<n>/from`, otherwise the source branch on Bitbucket Cloud, which has no pull request refs) and checks it out as a detached worktree under `~/.cache/ramo/lsp/<repository>/<head sha>`, linking `.venv` and `node_modules` from your checkout when they exist. The worktree is reused across runs; when a pull request's head moves, the previous head's worktree is removed unless another Ramo is using it, and cache worktrees unused for 30 days or orphaned are cleaned up too.

A pull request head is someone else's code, so servers started on it are configured not to run it: rust-analyzer gets build scripts, proc macros and check-on-save turned off, and runs offline with your own rustup toolchain and no `rustc` override or wrapper. It is not started at all on a head that tracks cargo config (`.cargo/config`, `.cargo/config.toml`), rust-analyzer config or project files (`rust-analyzer.toml`, `rust-project.json`), in any letter case, or any symlink, or when your own toolchain cannot be determined; vtsls loads no tsserver plugins; pyright only ever uses a `.venv` interpreter from your own checkout. This narrows what a malicious head can do but is not a sandbox: the servers still read the head's project files (for example `pyproject.toml` or `tsconfig.json`).

Review progress counts changed lines, not screen rows. It only moves forward while you scroll, jump, filter, or compact files, so returning to earlier code never reduces the percentage. Compacting a test file marks its changed lines as reviewed; pressing Enter or clicking its summary row expands that file without changing the rest.

### Ask AI about the diff

Press `a` on any hunk to ask a question about it. The request runs in the background, so you keep reviewing while it works. When the answer arrives the footer shows an `AI n · o` badge; press `o` to jump straight to the answer, which renders as a card anchored where you asked. Up to three questions can be in flight at once. `Enter` sends, `Shift+Enter` adds a line, `Esc` cancels.

Press `a` again anywhere inside a question's lines — or on its answer card, after `o` — to ask a follow-up. The card is titled `Ask AI · follow-up` and the earlier questions and answers travel with the new one, so "why not?" works without restating anything. Asking on any other line starts a fresh conversation. A follow-up is refused while the previous answer is still pending, since there would be nothing to build on.

**This is the one part of Ramo that sends your code off this machine, and it is off by default.** Enabling it means your question, the file path, and the anchored diff hunk are sent to the configured remote provider through the `pi` CLI. Ramo never sends the rest of the repository, other files, your environment, or credentials, and it never reads or handles API keys — `pi` owns `~/.pi/agent/auth.json`. Ramo runs `pi` with `--no-tools --no-session`, so nothing executes on your machine and no transcript is stored. Follow-ups keep that guarantee: each call is still a fresh, stateless `pi -p`, and the conversation is replayed from Ramo's own in-memory cards rather than from a session file on disk. ### Chat about the pull request

Press `C` to open chat. It carries the pull request, the Linear ticket when one was opened, the
Review Map outline and open chapter under `ramo map`, the file you are reading and the hunk or
selection under the cursor, **and the review you are writing** — your inline notes, the questions
you put to Ask with their file, lines and answers, and your overall comment. Only what changed
since your last question is resent, so a long review does not resend itself every turn; the full
diff is never sent. pi's `read` tool lets the model follow code beyond the diff. It is read-only by
construction: no write, no edit, no shell, and no MCP servers or pi extensions.

Chat is full screen by default. For the older pane beside the diff:

```toml
[chat]
layout = "side"
```

**Chat keeps a transcript, unlike Ask.** A conversation needs memory, so ramo names a pi session
per review and pi stores it under `~/.pi/agent/sessions/`. That is what lets the model remember
both the thread and the files it has already read; it also means the exchange and the code it read
persist after you quit. Delete that directory to remove them.

**The conversation survives closing ramo.** Reopening the same pull request restores the thread and
resumes pi's session, so a follow-up still builds on what came before. Ramo keeps the transcript
under its own state directory, capped at the 50 most recently used conversations. pi scopes its
sessions by directory, so the same PR reviewed from two worktrees is two conversations. If pi's
session is gone — pruned, upgraded away, or deleted by you — ramo says so and replays the thread
into the next question rather than pretending the model still remembers it. A pull request's
conversation is tied to its head commit: after a push, ramo starts a fresh pi session and replays
the earlier thread with a note that the head moved. When a Review Map is cached, a copy of the
conversation is also written beside it as `~/.cache/ramo/maps/<map>.chat.json` (owner-only).

Because chat now carries your notes and Ask answers, enabling it sends those to the provider too,
alongside the code. Chat is off by default:

```toml
[chat]
enabled = true
provider = "opencode-go"
model = "deepseek-v4.1-flash"
```

The Review Map is computed locally and uses no AI provider.

Turn it on deliberately:

```toml
[ask]
enabled = true
provider = "opencode-go"
model = "deepseek-v4.1-flash"
effort = "high"
timeout_secs = 180
```

`--no-ask` disables it for a single run; `--ask` enables it for one run without editing the config. Setting `ask_provider`/`ask_model` alone does nothing: only `ask_enabled = true` grants consent. Asking is unavailable in pager mode. If the provider rejects the model, the failure card names the model and the `pi --list-models` command that lists valid ids, so a stale `ask_model` is obvious rather than silent.

The first `Ctrl-t` opens a visible tmux pane picker; `j`/`k` chooses a target, Enter sends, and Escape cancels. Ramo remembers the target for later sends, while `Ctrl-Shift-t` always asks again. Inside a draft note, `Ctrl-t` sends the selected range, bounded code context, and comment, then saves the note only after tmux accepts the payload.

The mouse wheel scrolls vertically; Shift-wheel and native horizontal-wheel events scroll code horizontally. Left-click selects sidebar files or collapsed context. The scrollbar and sidebar divider are draggable. Dragged text uses terminal-cell-aware selection, including full-width Unicode characters, and copies through the same OSC 52 path as `V`/`y`; press `Y` afterwards to copy it again with `-`/`+` markers.

## View configuration

User preferences live at the platform config path (for example `~/.config/ramo/config.toml` on Linux); repository overrides live in the nearest `.ramo/config.toml`:

```toml
[general]
prompt_save_view_preferences = true

[view]
mode = "unified"
show_sidebar = true
line_numbers = true
wrap_lines = false
hunk_headers = true
agent_notes = false
copy_decorations = false
transparent_background = false

[theme]
name = "auto"

[review]
message = "approved"        # optional; replaces the generated PR review body
tests_last = true
test_file_patterns = ["qa/**", "**/*_snapshot.*"]

[ask]
enabled = false             # opt in; see Ask AI about the diff

[map]
enabled = false             # opt in; sends whole patches to a remote provider
```

Configuration is organized into sections. A pre-0.1.0 flat config is **migrated automatically on
first run**: the user config is rewritten into sections, the original is kept beside it as
`config.toml.bak`, and a startup notice lists exactly what moved. A repository `.ramo/config.toml`
is version-controlled and shared with your team, so it is read in either shape and never rewritten.
Both spellings keep working, so an un-migrated file never blocks startup.

Press `t` to preview embedded or custom themes. When interactive view settings change, `q` offers save, discard, never-ask, and cancel choices. Saving edits only changed user-global keys and preserves unrelated TOML comments, command sections, and custom-theme tables. Pager mode never persists view changes.

`copy_decorations = true` includes the rendered line-number/change-marker gutter in full-line copies; the default copies code only. `transparentBackground` remains accepted as Hunk's compatibility alias for `transparent_background`. Deprecated `[custom_theme.syntax]` semantic colors are translated to approximate TextMate scopes and surfaced as a startup notice; exact `[custom_theme.syntax_scopes]` entries override translated values.

Ramo recognizes common test paths and names such as `tests/**`, `test/**`, `__tests__/**`, `test_*`, `*_test.*`, `*.test.*`, and `*.spec.*`. `test_file_patterns` adds project-specific glob patterns; patterns from user and repository configuration accumulate.

`tests_last = true` (the default) orders recognized test files after authored files while keeping each group in diff order, so reviews open on production code. Set `tests_last = false` or pass `--no-tests-last` to keep the order the diff provided.

After an installed-version change, `ramo` shows a one-time local reminder to refresh any copied agent skill with `ramo skill path`. It also performs an opportunistic, nonblocking `git ls-remote` query for newer GitHub release tags: the first check is delayed 1.2 seconds, the child is killed after five seconds, failures or a missing optional Git executable are ignored, and a long-running review checks again every six hours. Notices are deduplicated, queued for seven seconds each, and suppressed in pager mode. Set `RAMO_DISABLE_UPDATE_NOTICE=1` (or Hunk's compatibility name `HUNK_DISABLE_UPDATE_NOTICE=1`) to disable both update notices. This adds no TLS library or mandatory runtime dependency to the `ramo` executable.

The default `theme = "auto"` reads `COLORFGBG` when available, uses GitHub Light for a light terminal, and otherwise selects Tokyo Night, whose dark blue palette is close to tmux-recife. Startup never sends an active terminal background query, so terminal responses cannot be mistaken for keyboard input. Explicit and custom themes skip auto resolution.

All of this ships in the same Rust executable. Syntax highlighting uses Syntect's pure-Rust regex backend; the dependency graph contains no Oniguruma C implementation. `ramo` does not invoke Node.js, Bun, TypeScript, a browser, or Hunk at runtime.

## Comment output

On quit, `ramo` can write comments to `ramo-review.md`, an explicit `--output` path, or stdout:

```markdown
## Review Comments

### src/auth.rs:L10 → R10
> +    token.len() > 0

Should use proper JWT validation.
```

## Pi integration

```bash
ramo install pi
ramo uninstall pi
```

The installed `/ramo` prompt accepts `staged`, `branch <name>`, or `commit <sha>`, then directs Pi to run this native executable and return its Markdown review comments. Installation writes `~/.pi/agent/prompts/ramo.md`; it installs no TypeScript extension or runtime helper.

## Development

```bash
cargo fmt --all -- --check
cargo test --all-targets
cargo build --release
```

The approved architecture and execution plans are in:

- [`docs/superpowers/specs/2026-07-20-hunk-feature-parity-design.md`](docs/superpowers/specs/2026-07-20-hunk-feature-parity-design.md)
- [`docs/superpowers/plans/2026-07-20-foundation-cli-implementation-plan.md`](docs/superpowers/plans/2026-07-20-foundation-cli-implementation-plan.md)
- [`docs/superpowers/plans/2026-07-20-vcs-pager-implementation-plan.md`](docs/superpowers/plans/2026-07-20-vcs-pager-implementation-plan.md)
- [`docs/superpowers/plans/2026-07-21-watch-process-implementation-plan.md`](docs/superpowers/plans/2026-07-21-watch-process-implementation-plan.md)
- [`docs/superpowers/plans/2026-07-21-notes-markup-implementation-plan.md`](docs/superpowers/plans/2026-07-21-notes-markup-implementation-plan.md)
