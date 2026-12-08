# ramo

A fast, keyboard-first diff viewer for the terminal: review local changes, revision ranges, patches and pull requests.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/carlosarraes/ramo/main/install.sh | bash
```

Prebuilt binaries for Linux, macOS and Windows (x86-64 and ARM64). On Windows PowerShell, use [`install.ps1`](install.ps1) instead. Or build from source: `cargo install --git https://github.com/carlosarraes/ramo --package ramo --locked`.

## Quick start

```bash
ramo diff                  # working-tree changes, untracked files included
ramo diff --staged         # staged changes
ramo diff main...HEAD      # current branch since it diverged from main
ramo show HEAD~1           # one commit
ramo pr 123                # review a GitHub pull request; q offers Comment / Approve / Request changes
ramo map 123               # AI chapter map of a GitHub or Bitbucket pull request (needs pi)
git diff --no-color | ramo # review a patch from stdin
```

Pull requests are read through your logged-in `gh` (GitHub) or, for `ramo map`, `bt` (Bitbucket).

## Keys

| Key | Action |
|---|---|
| `j` / `k` | move down / up |
| `[` / `]` | previous / next hunk |
| `,` / `.` | previous / next file |
| `v` | mark the file viewed and go to the next one |
| `Enter` | expand a collapsed or viewed file |
| `c` | add an inline comment |
| `M` | toggle the Review Map |
| `e` | open the file in `$EDITOR` |
| `?` | all controls |
| `q` | quit |

Files marked with `v` stay viewed when you reopen the same git review or pull request, unless that file's diff changed since. Pressing `Enter` on a viewed file clears its mark.

See `ramo --help` for every command and flag.
