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

## Package Specs

`packages = [...]` entries and `den pkg add|show|run` take `<[alias.]name>[@rev][^outputs]`:

- `nx.hello` — default output
- `nx.hello@<rev>` / `nx.hello@daysBehind:<days>:<YYYY-MM-DD>` — revision pin; multiverse inputs only
- `nx.openssl^dev` — one output
- `nx.openssl@<rev>^dev,pi` — comma-separated outputs; one `@rev` pin covers all of them, and each output is installed from the same revision
- `nx.openssl^*` — every output the package exposes (resolved by nix at build time); must stand alone, so `^*,dev` is rejected

Output selection follows flox's `outputs` semantics: omitting `^` installs the package's default outputs (`meta.outputsToInstall`), a list installs only those outputs, and `^*` installs all of them. `^*` uses the slow (eval) path so the output list is read from the derivation, and it composes with `@rev` pins and non-multiverse (mkFake) inputs.

Empty or invalid output names are rejected before any nix call, e.g. `nx.hello^dev,` or `nx.hello^bad!`.
`den pkg run` executes one derivation, so it takes one named output (`^bin`) or the default; `^*` is rejected there. `den pkg show` validates the spec and reports package metadata for the whole package. Its `outputs` line marks each output installed by default (an entry without `^`, i.e. `meta.outputsToInstall`, or `out` when meta is absent) with `*`, e.g. `out, bin*, man*, dev`; json and toon add a `default_outputs` array and leave `outputs` unchanged.
Omitted outputs and `^*` read the output list from the eval path (e.g. `nx.ventoy` resolves through `nx.tip.ventoy`), because the multiverse `fast` index has no `meta.outputsToInstall`. Packages that need `allow_unfree` / `allow_insecure` still need those options set.
An installable for a plain nixpkgs name (`hello^dev,pi`) passes the output list through to nix unchanged.

## Output & Global Flags

- `--format table|json|toon` — select output format (`table` for humans, `json` for structured envelopes, `toon` for compact token-oriented output)
- `--robot` — non-interactive machine mode override (forces JSON envelope output)
- `--quiet` — suppress interactive status messages
- `--repo <path>` (`--target <path>`, `-r <path>`) — target a specific repo path or named den environment
- `--base` (`-B`) / `--no-base` — target or skip the global base den (`~/.den/den.toml`)
- `--locked` — fail unless `.den/den.lock` exists and matches the manifest
