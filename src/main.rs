use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{Shell, generate};
use clap_complete_nushell::Nushell;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

#[derive(Parser, Debug)]
#[command(name = "den", version, about = "Flox-style stacked Nix + direnv developer environment CLI.")]
struct Cli {
    /// Suppress non-essential output.
    #[arg(short, long, global = true)]
    quiet: bool,
    /// Target the default base environment (~/.config/den/den.toml).
    #[arg(short = 'D', long = "default", global = true)]
    use_default: bool,
    /// Target a specific repository directory.
    #[arg(short = 'r', long = "repo", global = true)]
    repo: Option<PathBuf>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(ValueEnum, Clone, Debug)]
enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    Nu,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Initialize .den/den.toml in the current directory and allow it.
    Init,
    /// Allow .den/den.toml in the current directory for auto-activation.
    Allow,
    /// Revoke auto-activation for .den/den.toml in the current directory.
    Revoke,
    /// Remove .den/.gc-root and .den/.cache in the current directory.
    Gc,
    /// Search for packages in nixpkgs.
    Search {
        /// Search query.
        query: String,
    },
    /// Open .den/den.toml in $EDITOR.
    Edit,
    /// Generate shell completions (bash, zsh, fish, nu).
    Completions {
        /// Shell: bash, zsh, fish, or nu.
        shell: CompletionShell,
    },
    /// Print shell hook for bash, zsh, fish, or nu (e.g. `eval "$(den hook bash)"`).
    Hook {
        /// Shell name: bash, zsh, fish, or nu.
        shell: String,
    },
    /// Show stacked manifests (default + repo), cache state, packages, scripts, and env.
    #[command(alias = "info")]
    Status {
        /// Output JSON.
        #[arg(long)]
        json: bool,
    },
    /// Build/cache the stacked Nix profile and print shell exports for direnv.
    Activate {
        /// Only activate if .den/den.toml is allowed.
        #[arg(long)]
        if_allowed: bool,
        /// Output JSON for Nushell `load-env`.
        #[arg(long)]
        nu: bool,
        /// Output Fish `set -gx` commands.
        #[arg(long)]
        fish: bool,
        /// Build in the background on cache miss so cd never blocks.
        #[arg(long = "async")]
        async_build: bool,
    },
    /// Add a package to .den/den.toml.
    Add {
        /// Package name (e.g. jq or rn:gh-ops).
        package: String,
    },
    /// Remove a package from .den/den.toml.
    Remove {
        /// Package name.
        package: String,
    },
    /// List all allowed den environments.
    Envs,
    /// Print shell commands to unset den environment variables.
    Deactivate,
    /// Pin [inputs] flake revisions into .den/den.lock.
    #[command(alias = "update")]
    Lock,
    /// Run a one-off command inside the stacked den environment.
    Exec {
        /// Command and arguments.
        #[arg(trailing_var_arg = true, required = true)]
        cmd: Vec<String>,
    },
    /// Show logs for a service started by `den up`.
    Logs {
        /// Service name.
        service: String,
        /// Follow log output.
        #[arg(short, long)]
        follow: bool,
    },
    /// Run a named script from [scripts] inside the stacked environment.
    Run {
        /// Script name.
        name: String,
        /// Extra arguments passed to the script.
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// Start background services from [services] with per-worktree DEN_HOST.
    Up,
    /// Show running/stopped status of [services].
    Ps {
        /// Output JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stop background services started by `den up`.
    Down,
    /// Diagnose direnv, nix, cache, and manifest health.
    Doctor {
        /// Output JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DenManifest {
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    inputs: BTreeMap<String, String>,
    #[serde(default)]
    packages: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    scripts: BTreeMap<String, String>,
    #[serde(default)]
    services: BTreeMap<String, String>,
    #[serde(default)]
    substituters: Vec<String>,
    #[serde(default)]
    trusted_public_keys: Vec<String>,
    #[serde(default)]
    allow_unfree: bool,
    #[serde(default)]
    on_enter: Option<String>,
    #[serde(default)]
    on_leave: Option<String>,
}

fn allow_file_path() -> Option<PathBuf> {
    env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share/den/allowed"))
}

fn stable_hash_hex(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn nix_str_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    out.push('"');
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '$' if chars.peek() == Some(&'{') => out.push_str("\\$"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

fn is_valid_nix_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '\'')
}

fn resolve_repo_root(cli: &Cli) -> Option<PathBuf> {
    if cli.use_default {
        return None;
    }
    if let Some(ref r) = cli.repo {
        return Some(r.clone());
    }
    repo_manifest_path().and_then(|p| p.parent()?.parent().map(|d| d.to_path_buf()))
}

fn den_dir(root: Option<&Path>) -> PathBuf {
    match root {
        Some(r) => r.join(".den"),
        None => PathBuf::from(".den"),
    }
}

fn manifest_allow_entry(manifest: &Path) -> Result<String, String> {
    let bytes = fs::read(manifest).map_err(|e| format!("{}: {e}", manifest.display()))?;
    let hash = stable_hash_hex(&bytes);
    Ok(format!("{}\t{hash}", manifest.display()))
}

fn allow_current_dir(cli: &Cli) -> Result<PathBuf, String> {
    let root = resolve_repo_root(cli).ok_or_else(|| ".den/den.toml not found".to_string())?;
    let manifest = root.join(".den/den.toml");
    if !manifest.exists() {
        return Err(format!("{} not found", manifest.display()));
    }
    let allow_file = allow_file_path().ok_or_else(|| "HOME not set".to_string())?;
    if let Some(parent) = allow_file.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let entry = manifest_allow_entry(&manifest)?;
    let prefix = format!("{}\t", manifest.display());
    let existing = fs::read_to_string(&allow_file).unwrap_or_default();
    let mut lines: Vec<String> = existing
        .lines()
        .filter(|l| !l.is_empty() && *l != manifest.display().to_string() && !l.starts_with(&prefix))
        .map(|s| s.to_string())
        .collect();
    lines.push(entry);
    fs::write(&allow_file, format!("{}\n", lines.join("\n"))).map_err(|e| e.to_string())?;
    Ok(manifest)
}

fn format_duration(d: std::time::Duration) -> String {
    let total_ms = d.as_secs_f64() * 1000.0;
    if total_ms < 1000.0 {
        format!("{total_ms:.1}ms")
    } else {
        let secs = d.as_secs();
        let rem_ms = d.subsec_millis();
        if secs < 60 {
            format!("{secs}s {rem_ms}ms")
        } else {
            let mins = secs / 60;
            let rem_s = secs % 60;
            format!("{mins}m {rem_s}s")
        }
    }
}

fn is_agent_or_ci() -> bool {
    for var in [
        "CI",
        "CLAUDECODE",
        "CODEX_CI",
        "PI_CODING_AGENT_DIR",
        "ANTIGRAVITY_CLI",
    ] {
        if env::var_os(var).is_some() {
            return true;
        }
    }
    env::var("TERM").map(|t| t == "dumb").unwrap_or(false)
}

fn worktree_den_host(root: Option<&Path>) -> String {
    let mut h = DefaultHasher::new();
    if let Some(r) = root {
        r.hash(&mut h);
    } else if let Ok(cwd) = env::current_dir() {
        cwd.hash(&mut h);
    }
    let v = h.finish();
    let o3 = ((v >> 8) % 250) + 1;
    let o4 = (v % 250) + 1;
    format!("127.0.{o3}.{o4}")
}

fn default_manifest_path() -> Option<PathBuf> {
    env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/den/den.toml"))
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn repo_manifest_path() -> Option<PathBuf> {
    let cwd = env::current_dir().ok()?;
    for dir in cwd.ancestors() {
        let p = dir.join(".den/den.toml");
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn target_manifest_path(cli: &Cli) -> Option<PathBuf> {
    if cli.use_default {
        return default_manifest_path();
    }
    if let Some(ref r) = cli.repo {
        return Some(r.join(".den/den.toml"));
    }
    repo_manifest_path()
}

fn load_manifest_strict(path: &Path) -> Result<DenManifest, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    toml::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))
}

fn load_manifest(path: &Path) -> DenManifest {
    load_manifest_strict(path).unwrap_or_else(|e| {
        eprintln!("den: warning: {e}");
        DenManifest::default()
    })
}

fn merged_manifest(cli: &Cli) -> (Vec<PathBuf>, DenManifest) {
    let mut sources = Vec::new();
    let mut merged = DenManifest::default();

    if let Some(def) = default_manifest_path() {
        if def.exists() {
            let m = load_manifest(&def);
            merged.inputs.extend(m.inputs);
            merged.packages.extend(m.packages);
            merged.env.extend(m.env);
            merged.scripts.extend(m.scripts);
            merged.services.extend(m.services);
            merged.substituters.extend(m.substituters);
            merged.trusted_public_keys.extend(m.trusted_public_keys);
            if m.allow_unfree {
                merged.allow_unfree = true;
            }
            if m.on_enter.is_some() {
                merged.on_enter = m.on_enter;
            }
            if m.on_leave.is_some() {
                merged.on_leave = m.on_leave;
            }
            sources.push(def);
        }
    }
    if let Some(root) = resolve_repo_root(cli) {
        let repo = root.join(".den/den.toml");
        if repo.exists() {
            let m = load_manifest(&repo);
        for inc in &m.include {
            let inc_path = PathBuf::from(inc).join(".den/den.toml");
            if inc_path.exists() {
                let im = load_manifest(&inc_path);
                merged.inputs.extend(im.inputs);
                merged.packages.extend(im.packages);
                merged.env.extend(im.env);
                merged.scripts.extend(im.scripts);
                sources.push(inc_path);
            }
        }
        merged.include.extend(m.include);
        merged.inputs.extend(m.inputs);
        merged.packages.extend(m.packages);
        merged.env.extend(m.env);
        merged.scripts.extend(m.scripts);
        merged.services.extend(m.services);
        merged.substituters.extend(m.substituters);
        merged.trusted_public_keys.extend(m.trusted_public_keys);
        if m.allow_unfree {
            merged.allow_unfree = true;
        }
        if m.on_enter.is_some() {
            merged.on_enter = m.on_enter;
        }
        if m.on_leave.is_some() {
            merged.on_leave = m.on_leave;
        }
        sources.push(repo);
        }
    }
    (sources, merged)
}

fn manifest_hash(merged: &DenManifest) -> u64 {
    let mut h = DefaultHasher::new();
    merged.packages.hash(&mut h);
    merged.inputs.hash(&mut h);
    merged.allow_unfree.hash(&mut h);
    merged.substituters.hash(&mut h);
    if let Ok(lock_raw) = fs::read_to_string(".den/den.lock") {
        lock_raw.hash(&mut h);
    }
    if let Ok(nix_raw) = fs::read_to_string(".den/den.nix") {
        nix_raw.hash(&mut h);
    }
    h.finish()
}

fn build_profile(merged: &DenManifest, root: Option<&Path>) -> Result<Option<String>, String> {
    let base_dir = den_dir(root);
    let den_nix_path = base_dir.join("den.nix");
    let has_den_nix = den_nix_path.exists();
    if merged.packages.is_empty() && !has_den_nix {
        return Ok(None);
    }
    let cache_file = base_dir.join(".cache");
    let key = format!("{:016x}", manifest_hash(merged));
    if let Ok(cached) = fs::read_to_string(&cache_file) {
        if let Some((ckey, cpath)) = cached.trim().split_once('\t') {
            if ckey == key && Path::new(cpath).exists() {
                return Ok(Some(cpath.to_string()));
            }
        }
    }

    let locked: BTreeMap<String, String> = fs::read_to_string(base_dir.join("den.lock"))
        .ok()
        .and_then(|s| toml::from_str(&s).ok())
        .unwrap_or_default();
    let mut input_lets = Vec::new();
    for (alias, url) in &merged.inputs {
        if !is_valid_nix_ident(alias) {
            return Err(format!("invalid input alias '{alias}'"));
        }
        let effective_url = locked
            .get(alias)
            .and_then(|meta| {
                meta.lines()
                    .find(|l| l.contains("\"url\""))
                    .and_then(|l| l.split('"').nth(3))
            })
            .unwrap_or(url.as_str());
        let escaped_url = nix_str_escape(effective_url);
        if alias == "mv" || effective_url.contains("multiverse") {
            input_lets.push(format!("  {alias} = (builtins.getFlake {escaped_url}).multiverse.${{builtins.currentSystem}};"));
        } else {
            input_lets.push(format!("  {alias} = (builtins.getFlake {escaped_url}).packages.${{builtins.currentSystem}};"));
        }
    }
    let mut pkg_exprs = Vec::new();
    for p in &merged.packages {
        let (base, output) = p.split_once('^').map(|(b, o)| (b, Some(o))).unwrap_or((p.as_str(), None));
        let (pkg_ref, rev) = base.split_once('@').map(|(b, r)| (b, Some(r))).unwrap_or((base, None));
        let Some((alias, name)) = pkg_ref.split_once('.').or_else(|| pkg_ref.split_once(':')) else {
            return Err(format!("package '{p}' must use '<input>.<pkg>' (e.g. 'nx.{p}')"));
        };
        if !is_valid_nix_ident(alias) {
            return Err(format!("invalid input alias '{alias}' in '{p}'"));
        }
        let expr = if alias == "mv" || merged.inputs.get(alias).map(|u| u.contains("multiverse")).unwrap_or(false) {
            match rev {
                Some(r) if r.starts_with("daysBehind:") => {
                    let rest = r.trim_start_matches("daysBehind:");
                    let (d, anchor) = rest.split_once(':').unwrap_or((rest, "2026-12-20"));
                    let escaped_anchor = nix_str_escape(anchor);
                    format!("({alias}.daysBehind {escaped_anchor} {d}).{name}")
                }
                Some(r) => {
                    let escaped_r = nix_str_escape(r);
                    format!("({alias}.at {escaped_r}).{name}")
                }
                None => format!("{alias}.tip.{name}"),
            }
        } else {
            format!("{alias}.{name}")
        };
        pkg_exprs.push(match output {
            Some(out) => format!("{expr}.{out}"),
            None => expr,
        });
    }
    let pkg_list = pkg_exprs.join(" ");
    let let_block = if input_lets.is_empty() {
        String::new()
    } else {
        format!("let\n{}\nin ", input_lets.join("\n"))
    };
    let nix_extra = if has_den_nix {
        format!(" ++ (import {} {{ inherit pkgs; }})", nix_str_escape(&den_nix_path.to_string_lossy()))
    } else {
        String::new()
    };
    let expr = format!(
        "with import <nixpkgs> {{}}; {let_block}buildEnv {{ name = \"den-env\"; paths = [ {pkg_list} ]{nix_extra}; }}"
    );
    fs::create_dir_all(&base_dir).map_err(|e| format!("{}: {e}", base_dir.display()))?;
    let gc_root = base_dir.join(".gc-root");
    let mut cmd = Command::new("nix");
    cmd.args(["build", "--impure", "--out-link"]);
    cmd.arg(&gc_root);
    cmd.args(["--print-out-paths", "--expr", &expr]);
    if merged.allow_unfree {
        cmd.env("NIXPKGS_ALLOW_UNFREE", "1");
    }
    if !merged.substituters.is_empty() {
        cmd.args(["--option", "extra-substituters", &merged.substituters.join(" ")]);
    }
    if !merged.trusted_public_keys.is_empty() {
        cmd.args(["--option", "extra-trusted-public-keys", &merged.trusted_public_keys.join(" ")]);
    }
    let out = cmd.output().map_err(|e| format!("failed to run nix: {e}"))?;
    if out.status.success() {
        let store_path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let _ = fs::write(&cache_file, format!("{key}\t{store_path}\n"));
        Ok(Some(store_path))
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(format!("nix build failed:\n{}", err.trim()))
    }
}

fn is_pid_alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let use_color = std::io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none();
    let bold = |s: &str| if use_color { format!("\x1b[1m{s}\x1b[0m") } else { s.to_string() };
    let green = |s: &str| if use_color { format!("\x1b[32m{s}\x1b[0m") } else { s.to_string() };
    let yellow = |s: &str| if use_color { format!("\x1b[33m{s}\x1b[0m") } else { s.to_string() };

    let target_path = target_manifest_path(&cli);
    match cli.command {
        Commands::Init => {
            let dir = Path::new(".den");
            let _ = fs::create_dir_all(dir);
            let manifest = dir.join("den.toml");
            if !manifest.exists() {
                let template = "packages = []\n\n[env]\n\n[scripts]\n";
                if let Err(e) = fs::write(&manifest, template) {
                    eprintln!("error writing {}: {e}", manifest.display());
                    return ExitCode::from(1);
                }
                println!("{} {}", green("created"), manifest.display());
            }
            if let Err(e) = allow_current_dir(&cli) {
                eprintln!("den: warning: {e}");
            }
            if !cli.quiet && !is_agent_or_ci() {
                println!("⚡︎ {} .den/den.toml (allowed)", green("initialized"));
                println!("\nNext:");
                println!("  $ den add <package>   Add a package to .den/den.toml");
                println!("  $ den status          Inspect stacked manifests");
                println!("  $ den up              Start background [services]");
            }
            ExitCode::SUCCESS
        }
        Commands::Allow => {
            match allow_current_dir(&cli) {
                Ok(p) => {
                    println!("{} {}", green("allowed"), p.display());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Revoke => {
            let Some(manifest) = repo_manifest_path() else {
                println!("no .den/den.toml in current directory");
                return ExitCode::SUCCESS;
            };
            if let Some(allow_file) = allow_file_path() {
                if let Ok(existing) = fs::read_to_string(&allow_file) {
                    let key = manifest.to_string_lossy();
                    let filtered: Vec<&str> = existing.lines().filter(|l| *l != key.as_ref()).collect();
                    let _ = fs::write(&allow_file, format!("{}\n", filtered.join("\n")));
                    println!("revoked {}", manifest.display());
                }
            }
            ExitCode::SUCCESS
        }
        Commands::Gc => {
            for p in [".den/.gc-root", ".den/.cache"] {
                if Path::new(p).exists() {
                    let _ = fs::remove_file(p);
                    println!("removed {p}");
                }
            }
            ExitCode::SUCCESS
        }
        Commands::Search { query } => {
            if let Ok(s) = Command::new("mvs").args(["search", &query]).status() {
                if s.success() {
                    return ExitCode::SUCCESS;
                }
            }
            let status = Command::new("nix")
                .args(["search", "nixpkgs", &query])
                .status();
            match status {
                Ok(s) => ExitCode::from(s.code().unwrap_or(1) as u8),
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Edit => {
            let Some(p) = target_path else {
                eprintln!("{} .den/den.toml not found", yellow("error:"));
                return ExitCode::from(1);
            };
            let editor = env::var("EDITOR").unwrap_or_else(|_| "vi".to_string());
            match Command::new(&editor).arg(&p).status() {
                Ok(s) => ExitCode::from(s.code().unwrap_or(1) as u8),
                Err(e) => {
                    eprintln!("error launching {editor}: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Completions { shell } => {
            let mut cmd = Cli::command();
            match shell {
                CompletionShell::Bash => generate(Shell::Bash, &mut cmd, "den", &mut std::io::stdout()),
                CompletionShell::Zsh => generate(Shell::Zsh, &mut cmd, "den", &mut std::io::stdout()),
                CompletionShell::Fish => generate(Shell::Fish, &mut cmd, "den", &mut std::io::stdout()),
                CompletionShell::Nu => generate(Nushell, &mut cmd, "den", &mut std::io::stdout()),
            }
            ExitCode::SUCCESS
        }
        Commands::Hook { shell } => {
            match shell.as_str() {
                "bash" => println!(
                    "_den_hook() {{ [ -f .den/den.toml ] && den activate --if-allowed --async 2>/dev/null | source /dev/stdin; }}\nPROMPT_COMMAND=\"_den_hook;${{PROMPT_COMMAND:-}}\""
                ),
                "zsh" => println!(
                    "_den_hook() {{ [ -f .den/den.toml ] && eval \"$(den activate --if-allowed --async 2>/dev/null)\"; }}\nprecmd_functions+=(_den_hook)"
                ),
                "fish" => println!(
                    "function _den_hook --on-variable PWD; test -f .den/den.toml; and den activate --if-allowed --async --fish 2>/dev/null | source; end"
                ),
                "nu" => println!(
                    "$env.config.hooks.env_change.PWD = ($env.config.hooks.env_change.PWD | default [] | append {{|_, _| if (\".den/den.toml\" | path exists) {{ let out = (^den activate --if-allowed --async --nu | str trim); if ($out | is-not-empty) {{ $out | from json | load-env }} }} }})"
                ),
                other => {
                    eprintln!("unsupported shell '{other}' (use bash, zsh, fish, or nu)");
                    return ExitCode::from(1);
                }
            }
            ExitCode::SUCCESS
        }
        Commands::Status { json } => {
            let (sources, merged) = merged_manifest(&cli);
            if json {
                let srcs: Vec<String> = sources.iter().map(|p| format!("{:?}", p.display().to_string())).collect();
                let pkgs: Vec<String> = merged.packages.iter().map(|p| format!("{:?}", p)).collect();
                println!("{{\"sources\":[{}],\"packages\":[{}],\"env_count\":{}}}", srcs.join(","), pkgs.join(","), merged.env.len());
            } else if !cli.quiet {
                println!("{}", bold("den status"));
                println!("  Sources ({}):", sources.len());
                for s in &sources {
                    println!("    • {}", s.display());
                }
                println!("  Packages ({}):", merged.packages.len());
                for p in &merged.packages {
                    println!("    • {p}");
                }
                if !merged.scripts.is_empty() {
                    println!("  Scripts ({}):", merged.scripts.len());
                    for k in merged.scripts.keys() {
                        println!("    • {k}");
                    }
                }
                if !merged.env.is_empty() {
                    println!("  Env ({}):", merged.env.len());
                    for k in merged.env.keys() {
                        println!("    • {k}");
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Commands::Activate { if_allowed, nu, fish, async_build } => {
            if if_allowed {
                let Some(manifest) = repo_manifest_path() else {
                    return ExitCode::SUCCESS;
                };
                let allowed = allow_file_path()
                    .and_then(|p| fs::read_to_string(p).ok())
                    .map(|s| s.lines().any(|l| l == manifest.to_string_lossy()))
                    .unwrap_or(false);
                if !allowed {
                    return ExitCode::SUCCESS;
                }
            }
            let t0 = std::time::Instant::now();
            let root = resolve_repo_root(&cli);
            let (_, merged) = merged_manifest(&cli);
            let host = worktree_den_host(root.as_deref());
            let store_path = if async_build && !merged.packages.is_empty() {
                let key = format!("{:016x}", manifest_hash(&merged));
                let cache_file = den_dir(root.as_deref()).join(".cache");
                let cached = fs::read_to_string(&cache_file).ok().and_then(|c| {
                    let (ckey, cpath) = c.trim().split_once('\t')?;
                    (ckey == key && Path::new(cpath).exists()).then(|| cpath.to_string())
                });
                if cached.is_none() {
                    if !cli.quiet && !is_agent_or_ci() {
                        eprintln!("⏳ den: building {} packages in background...", merged.packages.len());
                    }
                    if let Ok(exe) = env::current_exe() {
                        let _ = Command::new(exe)
                            .args(["activate", "--quiet"])
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .spawn();
                    }
                }
                cached
            } else {
                if !cli.quiet && !is_agent_or_ci() && !merged.packages.is_empty() {
                    eprintln!("• den: building profile ({} packages)...", merged.packages.len());
                }
                let tb = std::time::Instant::now();
                let sp = match build_profile(&merged, root.as_deref()) {
                    Ok(sp) => sp,
                    Err(e) => {
                        eprintln!("den: {e}");
                        return ExitCode::from(1);
                    }
                };
                if !cli.quiet && !is_agent_or_ci() && sp.is_some() {
                    eprintln!("✓ den: profile ready in {}", format_duration(tb.elapsed()));
                }
                sp
            };
            if !cli.quiet && !is_agent_or_ci() {
                let dur = format_duration(t0.elapsed());
                let mut vars: Vec<&str> = vec!["DEN_HOST"];
                if store_path.is_some() {
                    vars.push("PATH");
                }
                vars.extend(merged.env.keys().map(|k| k.as_str()));
                eprintln!("✓ den: activated in {dur} (+{})", vars.join(", +"));
            }
            if nu {
                let mut map = merged.env.clone();
                map.insert("DEN_HOST".to_string(), host);
                if let Some(sp) = store_path {
                    let cur_path = env::var("PATH").unwrap_or_default();
                    let bin_dir = format!("{sp}/bin");
                    if !cur_path.split(':').any(|p| p == bin_dir) {
                        map.insert("PATH".to_string(), format!("{bin_dir}:{cur_path}"));
                    }
                }
                let pairs: Vec<String> = map
                    .iter()
                    .map(|(k, v)| format!("{:?}: {:?}", k, v))
                    .collect();
                println!("{{{}}}", pairs.join(", "));
            } else if fish {
                println!("set -gx DEN_HOST {};", shell_quote(&host));
                for (k, v) in &merged.env {
                    println!("set -gx {k} {};", shell_quote(v));
                }
                if let Some(sp) = store_path {
                    println!("set -gx PATH {};", shell_quote(&format!("{sp}/bin:{}", env::var("PATH").unwrap_or_default())));
                }
                if let Some(ref hook) = merged.on_enter {
                    println!("{hook}");
                }
            } else {
                println!("export DEN_HOST={}", shell_quote(&host));
                for (k, v) in &merged.env {
                    println!("export {k}={}", shell_quote(v));
                }
                if let Some(sp) = store_path {
                    println!("export PATH={}", shell_quote(&format!("{sp}/bin:{}", env::var("PATH").unwrap_or_default())));
                }
                if let Some(ref hook) = merged.on_enter {
                    println!("{hook}");
                }
            }
            ExitCode::SUCCESS
        }
        Commands::Add { package } => {
            if !package.contains('.') && !package.contains(':') {
                eprintln!("{} package '{package}' must use '<input>.<pkg>' (e.g. 'nx.{package}')", yellow("error:"));
                return ExitCode::from(1);
            }
            let Some(p) = target_path else {
                eprintln!("{} .den/den.toml not found (run `den init` first)", yellow("error:"));
                return ExitCode::from(1);
            };
            let mut m = match load_manifest_strict(&p) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("{} {e}", yellow("error:"));
                    return ExitCode::from(1);
                }
            };
            if !m.packages.contains(&package) {
                m.packages.push(package.clone());
                if let Ok(serialized) = toml::to_string_pretty(&m) {
                    if let Err(e) = fs::write(&p, serialized) {
                        eprintln!("error writing {}: {e}", p.display());
                        return ExitCode::from(1);
                    }
                    println!("{} {package} to {}", green("added"), p.display());
                }
            } else {
                println!("{package} already in {}", p.display());
            }
            ExitCode::SUCCESS
        }
        Commands::Remove { package } => {
            let Some(p) = target_path else {
                eprintln!("{} .den/den.toml not found", yellow("error:"));
                return ExitCode::from(1);
            };
            let mut m = match load_manifest_strict(&p) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("{} {e}", yellow("error:"));
                    return ExitCode::from(1);
                }
            };
            let before = m.packages.len();
            m.packages.retain(|x| x != &package);
            if m.packages.len() < before {
                if let Ok(serialized) = toml::to_string_pretty(&m) {
                    if let Err(e) = fs::write(&p, serialized) {
                        eprintln!("error writing {}: {e}", p.display());
                        return ExitCode::from(1);
                    }
                    println!("✓ {} {package} from {}", green("removed"), p.display());
                }
            } else {
                println!("{package} not found in {}", p.display());
            }
            ExitCode::SUCCESS
        }
        Commands::Envs => {
            let Some(allow_file) = allow_file_path() else {
                return ExitCode::SUCCESS;
            };
            let raw = fs::read_to_string(&allow_file).unwrap_or_default();
            let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
            println!("Allowed environments ({}):", lines.len());
            for l in lines {
                let exists = Path::new(l).exists();
                let badge = if exists { green("ok") } else { yellow("missing") };
                println!("  [{badge}] {l}");
            }
            ExitCode::SUCCESS
        }
        Commands::Deactivate => {
            let (_, merged) = merged_manifest(&cli);
            println!("unset DEN_HOST");
            for k in merged.env.keys() {
                println!("unset {k}");
            }
            if let Some(ref hook) = merged.on_leave {
                println!("{hook}");
            }
            ExitCode::SUCCESS
        }
        Commands::Exec { ref cmd } => {
            let root = resolve_repo_root(&cli);
            let (_, merged) = merged_manifest(&cli);
            let host = worktree_den_host(root.as_deref());
            let store_path = match build_profile(&merged, root.as_deref()) {
                Ok(sp) => sp,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(1);
                }
            };
            let mut c = Command::new(&cmd[0]);
            c.args(&cmd[1..]).env("DEN_HOST", host);
            for (k, v) in &merged.env {
                c.env(k, v);
            }
            if let Some(sp) = store_path {
                let cur = env::var("PATH").unwrap_or_default();
                c.env("PATH", format!("{sp}/bin:{cur}"));
            }
            match c.status() {
                Ok(s) => ExitCode::from(s.code().unwrap_or(1) as u8),
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Lock => {
            let root = resolve_repo_root(&cli);
            let base_dir = den_dir(root.as_deref());
            let (_, merged) = merged_manifest(&cli);
            let mut locked = BTreeMap::new();
            for (alias, url) in &merged.inputs {
                match Command::new("nix").args(["flake", "metadata", "--json", url]).output() {
                    Ok(out) if out.status.success() => {
                        locked.insert(alias.clone(), String::from_utf8_lossy(&out.stdout).trim().to_string());
                    }
                    Ok(out) => {
                        eprintln!("den: lock failed for '{alias}' ({url}): {}", String::from_utf8_lossy(&out.stderr).trim());
                        return ExitCode::from(1);
                    }
                    Err(e) => {
                        eprintln!("den: failed to run nix for '{alias}': {e}");
                        return ExitCode::from(1);
                    }
                }
            }
            if let Err(e) = fs::create_dir_all(&base_dir) {
                eprintln!("den: {}: {e}", base_dir.display());
                return ExitCode::from(1);
            }
            let lock_path = base_dir.join("den.lock");
            let lock_toml = toml::to_string_pretty(&locked).unwrap_or_default();
            if let Err(e) = fs::write(&lock_path, lock_toml) {
                eprintln!("den: {}: {e}", lock_path.display());
                return ExitCode::from(1);
            }
            println!("{} {} ({} inputs)", green("wrote"), lock_path.display(), locked.len());
            ExitCode::SUCCESS
        }
        Commands::Logs { service, follow } => {
            let log_path = format!(".den/logs/{service}.log");
            if follow {
                let status = Command::new("tail").args(["-f", &log_path]).status();
                return match status {
                    Ok(s) => ExitCode::from(s.code().unwrap_or(1) as u8),
                    Err(e) => {
                        eprintln!("error tailing {log_path}: {e}");
                        ExitCode::from(1)
                    }
                };
            }
            match fs::read_to_string(&log_path) {
                Ok(content) => {
                    print!("{content}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error reading {log_path}: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Run { ref name, ref args } => {
            let root = resolve_repo_root(&cli);
            let (_, merged) = merged_manifest(&cli);
            let Some(cmd_str) = merged.scripts.get(name) else {
                eprintln!("{} script '{name}' not found in [scripts]", yellow("error:"));
                return ExitCode::from(1);
            };
            let store_path = match build_profile(&merged, root.as_deref()) {
                Ok(sp) => sp,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(1);
                }
            };
            let mut cmd = Command::new("bash");
            cmd.arg("-c").arg(cmd_str).arg("--").args(args);
            cmd.env("DEN_HOST", worktree_den_host(root.as_deref()));
            if let Some(sp) = store_path {
                let cur = env::var("PATH").unwrap_or_default();
                cmd.env("PATH", format!("{sp}/bin:{cur}"));
            }
            for (k, v) in &merged.env {
                cmd.env(k, v);
            }
            match cmd.status() {
                Ok(s) => ExitCode::from(s.code().unwrap_or(1) as u8),
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Up => {
            let root = resolve_repo_root(&cli);
            let base_dir = den_dir(root.as_deref());
            let (_, merged) = merged_manifest(&cli);
            if merged.services.is_empty() {
                println!("No [services] defined.");
                return ExitCode::SUCCESS;
            }
            let host = worktree_den_host(root.as_deref());
            let store_path = match build_profile(&merged, root.as_deref()) {
                Ok(sp) => sp,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(1);
                }
            };
            let logs_dir = base_dir.join("logs");
            if let Err(e) = fs::create_dir_all(&logs_dir) {
                eprintln!("den: {}: {e}", logs_dir.display());
                return ExitCode::from(1);
            }
            let mut pids = Vec::new();
            for (name, cmd_str) in &merged.services {
                let log_path = format!(".den/logs/{name}.log");
                let Ok(log_file) = fs::File::create(&log_path) else {
                    eprintln!("error creating {log_path}");
                    continue;
                };
                let err_file = log_file.try_clone().unwrap();
                let mut cmd = Command::new("bash");
                cmd.arg("-c")
                    .arg(cmd_str)
                    .env("DEN_HOST", &host)
                    .stdout(log_file)
                    .stderr(err_file);
                if let Some(ref sp) = store_path {
                    let cur = env::var("PATH").unwrap_or_default();
                    cmd.env("PATH", format!("{sp}/bin:{cur}"));
                }
                for (k, v) in &merged.env {
                    cmd.env(k, v);
                }
                match cmd.spawn() {
                    Ok(child) => {
                        println!("{} {name} (pid={}, DEN_HOST={host}, log={log_path})", green("started"), child.id());
                        pids.push(format!("{name}\t{}", child.id()));
                    }
                    Err(e) => eprintln!("error starting {name}: {e}"),
                }
            }
            let _ = fs::write(".den/.pids", pids.join("\n"));
            ExitCode::SUCCESS
        }
        Commands::Ps { json } => {
            let root = resolve_repo_root(&cli);
            let host = worktree_den_host(root.as_deref());
            let raw = fs::read_to_string(den_dir(root.as_deref()).join(".pids")).unwrap_or_default();
            if json {
                let items: Vec<String> = raw
                    .lines()
                    .filter_map(|l| l.split_once('\t'))
                    .map(|(n, p)| {
                        let alive = is_pid_alive(p);
                        format!("{{\"name\":{n:?},\"pid\":{p},\"running\":{alive}}}")
                    })
                    .collect();
                println!("{{\"den_host\":{host:?},\"services\":[{}]}}", items.join(","));
            } else if !cli.quiet {
                println!("DEN_HOST: {host}");
                if raw.is_empty() {
                    println!("No services running.");
                } else {
                    for line in raw.lines() {
                        if let Some((name, pid)) = line.split_once('\t') {
                            let alive = is_pid_alive(pid);
                            println!("  {name:16} pid={pid:8} {}", if alive { green("running") } else { yellow("stopped") });
                        }
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Commands::Down => {
            let Ok(raw) = fs::read_to_string(".den/.pids") else {
                println!("No services running.");
                return ExitCode::SUCCESS;
            };
            for line in raw.lines() {
                if let Some((name, pid)) = line.split_once('\t') {
                    let _ = Command::new("kill").arg(pid).output();
                    println!("stopped {name} (pid={pid})");
                }
            }
            let _ = fs::remove_file(".den/.pids");
            ExitCode::SUCCESS
        }
        Commands::Doctor { json } => {
            let nix_ok = Command::new("nix").arg("--version").output().map(|o| o.status.success()).unwrap_or(false);
            let direnv_ok = Command::new("which").arg("direnv").output().map(|o| o.status.success()).unwrap_or(false);
            let has_repo = resolve_repo_root(&cli).map(|r| r.join(".den/den.toml").exists()).unwrap_or(false);
            if json {
                println!("{{\"nix\":{nix_ok},\"direnv\":{direnv_ok},\"manifest\":{has_repo}}}");
            } else if !cli.quiet {
                println!("{}", bold("den doctor"));
                println!("  nix       : {}", if nix_ok { green("ok") } else { yellow("missing") });
                println!("  direnv    : {}", if direnv_ok { green("ok") } else { yellow("missing") });
                println!("  .den/den.toml: {}", if has_repo { green("present") } else { yellow("not initialized") });
            }
            if nix_ok { ExitCode::SUCCESS } else { ExitCode::from(1) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_format_duration() {
        assert_eq!(format_duration(Duration::from_millis(24)), "24.0ms");
        assert_eq!(format_duration(Duration::from_millis(2024)), "2s 24ms");
        assert_eq!(format_duration(Duration::from_secs(65)), "1m 5s");
    }

    #[test]
    fn test_worktree_den_host_format() {
        let h = worktree_den_host(None);
        assert!(h.starts_with("127.0."));
    }

    #[test]
    fn test_shell_quote() {
        assert_eq!(shell_quote("simple"), "'simple'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        assert_eq!(shell_quote("$(rm -rf /)"), "'$(rm -rf /)'");
    }

    #[test]
    fn test_nix_str_escape() {
        assert_eq!(nix_str_escape("hello"), "\"hello\"");
        assert_eq!(nix_str_escape("${foo}"), "\"\\${foo}\"");
        assert_eq!(nix_str_escape("a\"b\\c"), "\"a\\\"b\\\\c\"");
    }

    #[test]
    fn test_stable_hash_hex() {
        assert_eq!(stable_hash_hex(b"den"), stable_hash_hex(b"den"));
        assert_ne!(stable_hash_hex(b"den"), stable_hash_hex(b"den2"));
        assert_eq!(stable_hash_hex(b"den").len(), 16);
    }
}
