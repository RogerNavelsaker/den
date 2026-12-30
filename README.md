# den

Flox-style stacked Nix + direnv developer environment CLI.

## Commands

- `den env` — manage the den environment for the current repo (`init`, `status`, `activate`, `deactivate`, `export`, `exec`, `doctor`, `build`, `gc`, `default`, `edit`, `reload`, `containerize`)
- `den pkg` — manage packages (`add`, `remove`, `search`, `show`)
- `den input` — manage flake inputs and lockfiles (`add`, `remove`, `list`, `lock`, `update`)
- `den hub` — share and reuse environments (`list`, `pull`, `push`)
- `den svc` — manage services (`up`, `down`, `ps`, `logs`, `exec`)
- `den task` — list and run tasks (`list`, `run`)
- `den secret` — manage secrets (`list`, `exec`, `check`)
- `den trust` — manage repo trust (`allow`, `revoke`, `list`)
- `den shell` — shell integration (`hook`, `completions`)
- `den completions <shell>` — generate shell completions (`bash`, `zsh`, `fish`, `nushell`)
- `den capabilities` — print CLI capabilities schema

## Output & Global Flags

- `--format table|json|toon` — select output format (`table` for humans, `json` for structured envelopes, `toon` for compact token-oriented output)
- `--robot` — non-interactive machine mode override (forces JSON envelope output)
- `--quiet` — suppress interactive status messages
- `--repo <path>` (`--target <path>`, `-r <path>`) — target a specific repo path or named den environment
- `--base` (`-B`) / `--no-base` — target or skip the global base den (`~/.den/den.toml`)
- `--locked` — fail unless `.den/den.lock` exists and matches the manifest
