mod manifest;
mod nix;
mod services;
mod shell;

use std::env;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{generate, Shell};
use clap_complete_nushell::Nushell;
use serde_json::json;

use crate::manifest::{
    add_package_preserving_comments, allow_current_dir, allow_file_path, build_env,
    default_config_path, default_manifest_path, den_dir, ensure_repo_allowed,
    merged_manifest_strict, remove_package_preserving_comments, resolve_repo_root,
    target_manifest_path,
};
use crate::nix::{build_profile, check_lock, lock_inputs, read_cached_profile, try_acquire_build_lock};
use crate::services::{list_services, stop_services};
use crate::shell::{
    exit_code_from_status, format_duration, is_agent_or_ci, shell_quote, worktree_den_host,
};

#[derive(Clone, Copy, ValueEnum)]
enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    Nu,
}

impl CompletionShell {
    fn as_str(self) -> &'static str {
        match self {
            CompletionShell::Bash => "bash",
            CompletionShell::Zsh => "zsh",
            CompletionShell::Fish => "fish",
            CompletionShell::Nu => "nu",
        }
    }
}

#[derive(Parser)]
#[command(name = "den", version, about = "Flox-style stacked Nix + direnv developer environment CLI")]
struct Cli {
    /// Target the global default den (~/.config/den/den.toml) instead of the repo den.
    #[arg(short = 'D', long = "default", global = true)]
    use_default: bool,
    /// Target a specific repo path or named den environment.
    #[arg(short = 'r', short_alias = 'e', long = "repo", alias = "env", global = true)]
    repo: Option<PathBuf>,
    /// Suppress interactive status messages.
    #[arg(short = 'q', long = "quiet", global = true)]
    quiet: bool,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize .den/den.toml and allow it for direnv/den.
    Init,
    /// Allow the current directory's .den/den.toml.
    Allow {
        #[arg(long)]
        json: bool,
    },
    /// Revoke allow-list trust for the current directory's .den/den.toml.
    #[command(alias = "deny")]
    Revoke,
    /// Clear cached profile and rebuild.
    Reload,
    /// Remove .den/.gc-root and .den/.cache to free Nix store space.
    Gc,
    /// Search Nix packages (via mvs or nix search).
    Search {
        query: String,
        #[arg(long)]
        json: bool,
    },
    /// Open the target den.toml in $EDITOR.
    Edit,
    /// Generate shell completions (bash, zsh, fish, nu).
    Completions { shell: CompletionShell },
    /// Print shell hook for bash, zsh, fish, or nu.
    Hook { shell: CompletionShell },
    /// Show stacked manifests (default + repo), cache state, packages, scripts, and env.
    #[command(alias = "info")]
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Build/cache the stacked Nix profile and print shell exports.
    Activate {
        #[arg(long)]
        if_allowed: bool,
        #[arg(long)]
        nu: bool,
        #[arg(long)]
        fish: bool,
        #[arg(long)]
        json: bool,
        #[arg(long = "async")]
        async_build: bool,
    },
    /// Add a package to .den/den.toml.
    Add {
        package: String,
        #[arg(long)]
        search: bool,
        #[arg(long)]
        json: bool,
    },
    /// Remove a package from .den/den.toml.
    Remove {
        package: String,
        #[arg(long)]
        json: bool,
    },
    /// List all allowed den environments.
    Envs {
        #[arg(long)]
        json: bool,
    },
    /// Deactivate: print unset commands and on_leave hook.
    Deactivate {
        #[arg(long)]
        fish: bool,
    },
    /// Run a command inside the stacked den environment.
    Exec {
        #[arg(trailing_var_arg = true, required = true)]
        cmd: Vec<String>,
    },
    /// Pin flake inputs to .den/den.lock.
    Lock {
        #[arg(long)]
        check: bool,
        #[arg(long)]
        json: bool,
    },
    /// View logs for a background service.
    Logs {
        service: String,
        #[arg(short = 'f', long)]
        follow: bool,
    },
    /// Run a named [scripts] command from den.toml.
    Run {
        name: String,
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// Start [services] in the background.
    Up,
    /// List background [services] status.
    Ps {
        #[arg(long)]
        json: bool,
    },
    /// Stop background [services].
    Down,
    /// Check nix, direnv, and .den/den.toml health.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Pass-through to process-compose (-f .den/process-compose.yaml).
    Services {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Pass-through to secretspec.
    Secrets {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Pass-through to just (-f .den/justfile).
    #[command(alias = "scripts")]
    Tasks {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Get or set the default/base den manifest (~/.config/den/config.toml).
    Default {
        /// Path to a den.toml or directory containing .den/den.toml.
        path: Option<PathBuf>,
    },
}

fn emit_err(use_json: bool, msg: &str, code: u8) -> ExitCode {
    if use_json {
        println!("{}", json!({ "schema_version": 1, "error": msg }));
    } else {
        eprintln!("den: {msg}");
    }
    ExitCode::from(code)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let use_color = std::io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none();
    let bold = |s: &str| if use_color { format!("\x1b[1m{s}\x1b[0m") } else { s.to_string() };
    let green = |s: &str| if use_color { format!("\x1b[32m{s}\x1b[0m") } else { s.to_string() };
    let yellow = |s: &str| if use_color { format!("\x1b[33m{s}\x1b[0m") } else { s.to_string() };

    let root = resolve_repo_root(cli.use_default, cli.repo.as_deref());
    let target_path = target_manifest_path(cli.use_default, cli.repo.as_deref());

    match cli.command {
        Commands::Init => {
            let base_dir = den_dir(root.as_deref());
            let manifest = base_dir.join("den.toml");
            if !manifest.exists() {
                if let Err(e) = fs::create_dir_all(&base_dir) {
                    eprintln!("error creating {}: {e}", base_dir.display());
                    return ExitCode::from(1);
                }
                let template = "packages = []\n\n[inputs]\nnx = \"github:fzakaria/nixpkgs-multiverse\"\n";
                if let Err(e) = fs::write(&manifest, template) {
                    eprintln!("error writing {}: {e}", manifest.display());
                    return ExitCode::from(1);
                }
                println!("{} {}", green("created"), manifest.display());
            }
            let envrc = root.as_deref().unwrap_or_else(|| Path::new(".")).join(".envrc");
            if !envrc.exists() {
                if let Err(e) = fs::write(&envrc, "eval \"$(den activate --if-allowed --async)\"\n") {
                    eprintln!("den: warning: {}: {e}", envrc.display());
                } else {
                    println!("{} {}", green("created"), envrc.display());
                }
            }
            if let Err(e) = allow_current_dir(cli.use_default, cli.repo.as_deref()) {
                eprintln!("den: warning: {e}");
            }
            if envrc.exists() {
                let _ = Command::new("direnv").arg("allow").arg(&envrc).output();
            }
            if !cli.quiet && !is_agent_or_ci() {
                println!("⚡︎ {} {} (allowed)", green("initialized"), manifest.display());
            }
            ExitCode::SUCCESS
        }
        Commands::Allow { json } => match allow_current_dir(cli.use_default, cli.repo.as_deref()) {
            Ok(p) => {
                let envrc = p.parent().and_then(|d| d.parent()).map(|r| r.join(".envrc"));
                if let Some(ref e) = envrc {
                    if e.exists() {
                        let _ = Command::new("direnv").arg("allow").arg(e).output();
                    }
                }
                if json {
                    println!("{}", json!({ "schema_version": 1, "allowed": p.display().to_string() }));
                } else {
                    println!("{} {}", green("allowed"), p.display());
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::from(1)
            }
        },
        Commands::Revoke => {
            let Some(manifest) = target_path else {
                eprintln!("error: no target den.toml");
                return ExitCode::from(1);
            };
            let Some(allow_file) = allow_file_path() else {
                eprintln!("error: HOME not set");
                return ExitCode::from(1);
            };
            let key = manifest.display().to_string();
            let prefix = format!("{key}\t");
            if let Ok(existing) = fs::read_to_string(&allow_file) {
                let updated: Vec<&str> = existing
                    .lines()
                    .filter(|l| *l != key && !l.starts_with(&prefix))
                    .collect();
                let body = if updated.is_empty() {
                    String::new()
                } else {
                    format!("{}\n", updated.join("\n"))
                };
                if let Err(e) = fs::write(&allow_file, body) {
                    eprintln!("error writing {}: {e}", allow_file.display());
                    return ExitCode::from(1);
                }
            }
            let envrc = manifest.parent().and_then(|d| d.parent()).map(|r| r.join(".envrc"));
            if let Some(ref e) = envrc {
                if e.exists() {
                    let _ = Command::new("direnv").arg("deny").arg(e).output();
                }
            }
            println!("{} {}", yellow("revoked"), manifest.display());
            ExitCode::SUCCESS
        }
        Commands::Reload => {
            if let Err(e) = ensure_repo_allowed(root.as_deref()) {
                eprintln!("den: {e}");
                return ExitCode::from(3);
            }
            let cache_file = den_dir(root.as_deref()).join(".cache");
            if cache_file.exists() {
                if let Err(e) = fs::remove_file(&cache_file) {
                    eprintln!("error removing {}: {e}", cache_file.display());
                    return ExitCode::from(1);
                }
            }
            let (_, merged) = match merged_manifest_strict(cli.use_default, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(1);
                }
            };
            match build_profile(&merged, root.as_deref()) {
                Ok(sp) => {
                    println!("{} {}", green("reloaded"), sp.as_deref().unwrap_or("empty profile"));
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("den: {e}");
                    ExitCode::from(2)
                }
            }
        }
        Commands::Gc => {
            let base_dir = den_dir(root.as_deref());
            for rel in [".gc-root", ".cache"] {
                let p = base_dir.join(rel);
                if p.exists() {
                    if let Err(e) = fs::remove_file(&p) {
                        eprintln!("error removing {}: {e}", p.display());
                        return ExitCode::from(1);
                    }
                }
            }
            println!("{} {} gc-root and cache", green("removed"), base_dir.display());
            ExitCode::SUCCESS
        }
        Commands::Search { query, json } => {
            let mut mvs_cmd = Command::new("mvs");
            mvs_cmd.args(["query", "search", &query]);
            if json {
                mvs_cmd.arg("--json");
            }
            if let Ok(s) = mvs_cmd.status() {
                if s.success() {
                    return ExitCode::SUCCESS;
                }
            }
            let mut nix_cmd = Command::new("nix");
            nix_cmd.args(["search", "nixpkgs", &query]);
            if json {
                nix_cmd.arg("--json");
            }
            match nix_cmd.status() {
                Ok(s) => exit_code_from_status(s),
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Edit => {
            let Some(p) = target_path else {
                eprintln!("error: no target den.toml");
                return ExitCode::from(1);
            };
            let editor = env::var("EDITOR").unwrap_or_else(|_| "vi".to_string());
            let status = Command::new("sh")
                .arg("-c")
                .arg(format!("{editor} \"$1\""))
                .arg("sh")
                .arg(&p)
                .status();
            match status {
                Ok(s) => exit_code_from_status(s),
                Err(e) => {
                    eprintln!("error: {e}");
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
            println!("eval \"$({} hook {})\"", "direnv", shell.as_str());
            ExitCode::SUCCESS
        }
        Commands::Status { json } => {
            let (sources, merged) = match merged_manifest_strict(cli.use_default, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(1);
                }
            };
            let cached = read_cached_profile(&merged, root.as_deref());
            if json {
                let srcs: Vec<String> = sources.iter().map(|(p, _)| p.display().to_string()).collect();
                let layers: Vec<String> = sources.iter().map(|(_, n)| n.clone()).collect();
                println!(
                    "{}",
                    json!({
                        "schema_version": 1,
                        "layers": layers,
                        "sources": srcs,
                        "packages": merged.packages,
                        "env_count": merged.env.len(),
                        "cached_profile": cached,
                    })
                );
            } else if !cli.quiet {
                println!("{}", bold("den status"));
                println!("  Sources ({}):", sources.len());
                for (s, name) in &sources {
                    println!("    • {} ({})", bold(name), s.display());
                }
                println!("  Cache: {}", cached.as_deref().unwrap_or("miss"));
                println!("  Packages ({}):", merged.packages.len());
                for p in &merged.packages {
                    println!("    • {p}");
                }
            }
            ExitCode::SUCCESS
        }
        Commands::Activate {
            if_allowed,
            nu,
            fish,
            json,
            async_build,
        } => {
            if let Err(e) = ensure_repo_allowed(root.as_deref()) {
                if !if_allowed {
                    eprintln!("den: {e}");
                }
                return ExitCode::from(3);
            }
            let t0 = std::time::Instant::now();
            let (sources, merged) = match merged_manifest_strict(cli.use_default, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(1);
                }
            };
            let host = worktree_den_host(root.as_deref());
            let has_profile_inputs =
                !merged.packages.is_empty() || den_dir(root.as_deref()).join("den.nix").exists();
            let store_path = if async_build && has_profile_inputs {
                let cached = read_cached_profile(&merged, root.as_deref());
                if cached.is_none() {
                    if let Some(lock_path) = try_acquire_build_lock(root.as_deref()) {
                        if !cli.quiet && !is_agent_or_ci() {
                            eprintln!("⏳ den: building {} packages in background...", merged.packages.len());
                        }
                        if let Ok(exe) = env::current_exe() {
                            let mut bg = Command::new(exe);
                            if cli.use_default {
                                bg.arg("--default");
                            }
                            if let Some(ref r) = cli.repo {
                                bg.arg("--repo").arg(r);
                            }
                            let log_file = fs::File::create(den_dir(root.as_deref()).join("build.log")).ok();
                            let stderr_cfg = log_file
                                .map(std::process::Stdio::from)
                                .unwrap_or_else(std::process::Stdio::null);
                            if let Ok(child) = bg
                                .args(["activate", "--quiet"])
                                .stdout(std::process::Stdio::null())
                                .stderr(stderr_cfg)
                                .spawn()
                            {
                                let _ = fs::write(&lock_path, child.id().to_string());
                            } else {
                                let _ = fs::remove_file(&lock_path);
                            }
                        } else {
                            let _ = fs::remove_file(&lock_path);
                        }
                    }
                }
                cached
            } else {
                let tb = std::time::Instant::now();
                let sp = match build_profile(&merged, root.as_deref()) {
                    Ok(sp) => sp,
                    Err(e) => {
                        let _ = fs::remove_file(den_dir(root.as_deref()).join("build.lock"));
                        eprintln!("den: {e}");
                        return ExitCode::from(2);
                    }
                };
                let _ = fs::remove_file(den_dir(root.as_deref()).join("build.lock"));
                if !cli.quiet && !is_agent_or_ci() && sp.is_some() {
                    eprintln!("✓ den: profile ready in {}", format_duration(tb.elapsed()));
                }
                sp
            };
            if !cli.quiet && !is_agent_or_ci() {
                let dur = format_duration(t0.elapsed());
                let layer_names: Vec<&str> = sources.iter().map(|(_, n)| n.as_str()).collect();
                if layer_names.is_empty() {
                    eprintln!("✓ den: activated in {dur}");
                } else {
                    eprintln!("✓ den: activated [{}] in {dur}", layer_names.join(" → "));
                }
            }
            let env_map = build_env(&merged, &host, store_path.as_deref());
            if json {
                println!("{}", json!({ "schema_version": 1, "env": env_map }));
            } else if nu {
                println!("{}", serde_json::to_string(&env_map).unwrap_or_else(|_| "{}".to_string()));
            } else if fish {
                for (k, v) in &env_map {
                    println!("set -gx {k} {};", shell_quote(v));
                }
                if let Some(ref hook) = merged.on_enter {
                    println!("{hook}");
                }
            } else {
                for (k, v) in &env_map {
                    println!("export {k}={}", shell_quote(v));
                }
                if let Some(ref hook) = merged.on_enter {
                    println!("{hook}");
                }
            }
            ExitCode::SUCCESS
        }
        Commands::Add { package, search, json } => {
            if search {
                let mut mvs_cmd = Command::new("mvs");
                mvs_cmd.args(["query", "search", &package]);
                if json {
                    mvs_cmd.arg("--json");
                }
                if let Ok(s) = mvs_cmd.status() {
                    if s.success() {
                        return ExitCode::SUCCESS;
                    }
                }
                let mut nix_cmd = Command::new("nix");
                nix_cmd.args(["search", "nixpkgs", &package]);
                if json {
                    nix_cmd.arg("--json");
                }
                return match nix_cmd.status() {
                    Ok(s) => exit_code_from_status(s),
                    Err(e) => emit_err(json, &e.to_string(), 1),
                };
            }
            if !package.contains('.') && !package.contains(':') {
                return emit_err(
                    json,
                    &format!("package '{package}' must use '<input>.<pkg>' (e.g. 'nx.{package}')"),
                    1,
                );
            }
            let Some(p) = target_path else {
                return emit_err(json, "no target den.toml", 1);
            };
            match add_package_preserving_comments(&p, &package) {
                Ok(added) => {
                    if json {
                        println!(
                            "{}",
                            json!({ "schema_version": 1, "package": package, "added": added, "path": p.display().to_string() })
                        );
                    } else if added {
                        println!("{} {package} to {}", green("added"), p.display());
                    } else {
                        println!("{package} already in {}", p.display());
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Remove { package, json } => {
            let Some(p) = target_path else {
                eprintln!("error: no target den.toml");
                return ExitCode::from(1);
            };
            match remove_package_preserving_comments(&p, &package) {
                Ok(removed) => {
                    if json {
                        println!(
                            "{}",
                            json!({ "schema_version": 1, "package": package, "removed": removed, "path": p.display().to_string() })
                        );
                    } else if removed {
                        println!("{} {package} from {}", green("removed"), p.display());
                    } else {
                        eprintln!("{package} not found in {}", p.display());
                        return ExitCode::from(1);
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Envs { json } => {
            let Some(allow_file) = allow_file_path() else {
                eprintln!("error: HOME not set");
                return ExitCode::from(1);
            };
            let content = fs::read_to_string(&allow_file).unwrap_or_default();
            let envs: Vec<String> = content
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.split('\t').next().unwrap_or(l).to_string())
                .collect();
            if json {
                println!("{}", json!({ "schema_version": 1, "environments": envs }));
            } else {
                for e in envs {
                    println!("{e}");
                }
            }
            ExitCode::SUCCESS
        }
        Commands::Deactivate { fish } => {
            if let Err(e) = ensure_repo_allowed(root.as_deref()) {
                eprintln!("den: {e}");
                return ExitCode::from(3);
            }
            let (_, merged) = match merged_manifest_strict(cli.use_default, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(1);
                }
            };
            if fish {
                println!("set -e DEN_HOST;");
                for k in merged.env.keys() {
                    println!("set -e {k};");
                }
            } else {
                println!("unset DEN_HOST");
                for k in merged.env.keys() {
                    println!("unset {k}");
                }
            }
            if let Some(ref hook) = merged.on_leave {
                println!("{hook}");
            }
            ExitCode::SUCCESS
        }
        Commands::Exec { ref cmd } => {
            if let Err(e) = ensure_repo_allowed(root.as_deref()) {
                eprintln!("den: {e}");
                return ExitCode::from(3);
            }
            let (_, merged) = match merged_manifest_strict(cli.use_default, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(1);
                }
            };
            let host = worktree_den_host(root.as_deref());
            let store_path = match build_profile(&merged, root.as_deref()) {
                Ok(sp) => sp,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(2);
                }
            };
            let env_map = build_env(&merged, &host, store_path.as_deref());
            let has_secretspec = den_dir(root.as_deref()).join("secretspec.toml").exists();
            let mut c = if has_secretspec {
                let mut sc = Command::new("secretspec");
                sc.arg("run").arg("--").arg(&cmd[0]).args(&cmd[1..]);
                sc
            } else {
                let mut cc = Command::new(&cmd[0]);
                cc.args(&cmd[1..]);
                cc
            };
            c.envs(&env_map);
            match c.status() {
                Ok(s) => exit_code_from_status(s),
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Lock { check, json } => {
            if let Err(e) = ensure_repo_allowed(root.as_deref()) {
                return emit_err(json, &e, 3);
            }
            let (_, merged) = match merged_manifest_strict(cli.use_default, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(json, &e, 1),
            };
            if check {
                return match check_lock(&merged, root.as_deref()) {
                    Ok(missing) if missing.is_empty() => {
                        if json {
                            println!("{}", json!({ "schema_version": 1, "ok": true, "missing": [] }));
                        } else {
                            println!("{} den.lock is up to date", green("ok"));
                        }
                        ExitCode::SUCCESS
                    }
                    Ok(missing) => {
                        if json {
                            println!("{}", json!({ "schema_version": 1, "ok": false, "missing": missing }));
                        } else {
                            eprintln!("den: den.lock is missing inputs: {}", missing.join(", "));
                        }
                        ExitCode::from(1)
                    }
                    Err(e) => emit_err(json, &e, 1),
                };
            }
            match lock_inputs(&merged, root.as_deref()) {
                Ok((lock_path, count)) => {
                    if json {
                        println!(
                            "{}",
                            json!({ "schema_version": 1, "lock_file": lock_path.display().to_string(), "inputs": count })
                        );
                    } else {
                        println!("{} {} ({count} inputs)", green("wrote"), lock_path.display());
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => emit_err(json, &e, 1),
            }
        }
        Commands::Logs { service, follow } => {
            let log_path = den_dir(root.as_deref()).join("logs").join(format!("{service}.log"));
            if follow {
                let status = Command::new("tail").arg("-f").arg(&log_path).status();
                return match status {
                    Ok(s) => exit_code_from_status(s),
                    Err(e) => {
                        eprintln!("error: {e}");
                        ExitCode::from(1)
                    }
                };
            }
            match fs::read_to_string(&log_path) {
                Ok(s) => {
                    print!("{s}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error reading {}: {e}", log_path.display());
                    ExitCode::from(1)
                }
            }
        }
        Commands::Run { ref name, ref args } => {
            if let Err(e) = ensure_repo_allowed(root.as_deref()) {
                eprintln!("den: {e}");
                return ExitCode::from(3);
            }
            let (_, merged) = match merged_manifest_strict(cli.use_default, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(1);
                }
            };
            let base_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            let den_just = den_dir(root.as_deref()).join("justfile");
            let just_file = den_just.exists().then_some(den_just);
            let script_cmd = merged.scripts.get(name);
            if script_cmd.is_none() && just_file.is_none() {
                eprintln!("{} script '{name}' not found in [scripts]", yellow("error:"));
                return ExitCode::from(1);
            }
            let host = worktree_den_host(root.as_deref());
            let store_path = match build_profile(&merged, root.as_deref()) {
                Ok(sp) => sp,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(2);
                }
            };
            let env_map = build_env(&merged, &host, store_path.as_deref());
            let mut cmd = if let Some(cmd_str) = script_cmd {
                let mut c = Command::new("bash");
                c.arg("-c").arg(cmd_str).arg("--").args(args);
                c
            } else {
                let mut c = Command::new("just");
                c.arg("-f").arg(just_file.unwrap()).arg(name).args(args);
                c
            };
            cmd.current_dir(base_dir).envs(&env_map);
            match cmd.status() {
                Ok(s) => exit_code_from_status(s),
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Up => {
            if let Err(e) = ensure_repo_allowed(root.as_deref()) {
                eprintln!("den: {e}");
                return ExitCode::from(3);
            }
            let (_, merged) = match merged_manifest_strict(cli.use_default, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(1);
                }
            };
            let base_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            if merged.services.is_empty() {
                println!("No [services] defined.");
                return ExitCode::SUCCESS;
            }
            let host = worktree_den_host(root.as_deref());
            let store_path = match build_profile(&merged, root.as_deref()) {
                Ok(sp) => sp,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(2);
                }
            };
            let env_map = build_env(&merged, &host, store_path.as_deref());
            let pc_file = den_dir(root.as_deref()).join("process-compose.yaml");
            let mut yaml = String::from("version: \"0.5\"\nprocesses:\n");
            for (name, cmd_str) in &merged.services {
                let q = serde_json::to_string(cmd_str).unwrap_or_else(|_| format!("{cmd_str:?}"));
                yaml.push_str(&format!("  {name}:\n    command: {q}\n"));
            }
            if let Err(e) = fs::create_dir_all(den_dir(root.as_deref())) {
                eprintln!("den: {e}");
                return ExitCode::from(1);
            }
            if let Err(e) = fs::write(&pc_file, yaml) {
                eprintln!("den: {}: {e}", pc_file.display());
                return ExitCode::from(1);
            }
            let mut pc = Command::new("process-compose");
            pc.args(["up", "-D", "-f"]).arg(&pc_file).current_dir(base_dir);
            return match pc.envs(&env_map).status() {
                Ok(s) => exit_code_from_status(s),
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            };
        }
        Commands::Ps { json } => {
            let base_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            let den_pc = den_dir(root.as_deref()).join("process-compose.yaml");
            if den_pc.exists() {
                let mut pc = Command::new("process-compose");
                pc.args(["process", "list", "-f"]).arg(&den_pc).current_dir(base_dir);
                if json {
                    pc.args(["--output", "json"]);
                }
                return match pc.status() {
                    Ok(s) => exit_code_from_status(s),
                    Err(e) => {
                        eprintln!("error: {e}");
                        ExitCode::from(1)
                    }
                };
            }
            let host = worktree_den_host(root.as_deref());
            let svcs = list_services(root.as_deref());
            if json {
                let items: Vec<_> = svcs
                    .iter()
                    .map(|(n, p, alive)| json!({ "name": n, "pid": p, "running": alive }))
                    .collect();
                println!("{}", json!({ "schema_version": 1, "den_host": host, "services": items }));
            } else if !cli.quiet {
                println!("DEN_HOST: {host}");
                if svcs.is_empty() {
                    println!("No services running.");
                } else {
                    for (name, pid, alive) in svcs {
                        println!(
                            "  {name:16} pid={pid:8} {}",
                            if alive { green("running") } else { yellow("stopped") }
                        );
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Commands::Down => {
            let base_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            let den_pc = den_dir(root.as_deref()).join("process-compose.yaml");
            if den_pc.exists() {
                let mut pc = Command::new("process-compose");
                pc.args(["down", "-f"]).arg(&den_pc).current_dir(base_dir);
                return match pc.status() {
                    Ok(s) => exit_code_from_status(s),
                    Err(e) => {
                        eprintln!("error: {e}");
                        ExitCode::from(1)
                    }
                };
            }
            match stop_services(root.as_deref()) {
                Ok(stopped) => {
                    let mut all_ok = true;
                    if stopped.is_empty() {
                        println!("No services running.");
                    } else {
                        for (name, pid, ok) in stopped {
                            if ok {
                                println!("stopped {name} (pid={pid})");
                            } else {
                                all_ok = false;
                                eprintln!("{} failed to stop {name} (pid={pid})", yellow("warning:"));
                            }
                        }
                    }
                    if all_ok { ExitCode::SUCCESS } else { ExitCode::from(1) }
                }
                Err(e) => {
                    eprintln!("den: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Doctor { json } => {
            let nix_ok = Command::new("nix")
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            let direnv_ok = Command::new("which")
                .arg("direnv")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            let has_repo = root.as_ref().map(|r| r.join(".den/den.toml").exists()).unwrap_or(false);
            if json {
                println!(
                    "{}",
                    json!({ "schema_version": 1, "nix": nix_ok, "direnv": direnv_ok, "manifest": has_repo })
                );
            } else if !cli.quiet {
                println!("{}", bold("den doctor"));
                println!("  nix       : {}", if nix_ok { green("ok") } else { yellow("missing") });
                println!("  direnv    : {}", if direnv_ok { green("ok") } else { yellow("missing") });
                println!(
                    "  .den/den.toml: {}",
                    if has_repo { green("present") } else { yellow("not initialized") }
                );
            }
            if nix_ok { ExitCode::SUCCESS } else { ExitCode::from(1) }
        }
        Commands::Services { args } => {
            if let Err(e) = ensure_repo_allowed(root.as_deref()) {
                eprintln!("den: {e}");
                return ExitCode::from(3);
            }
            let (_, merged) = match merged_manifest_strict(cli.use_default, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(1);
                }
            };
            let base_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            let host = worktree_den_host(root.as_deref());
            let store_path = match build_profile(&merged, root.as_deref()) {
                Ok(sp) => sp,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(2);
                }
            };
            let env_map = build_env(&merged, &host, store_path.as_deref());
            let pc_file = den_dir(root.as_deref()).join("process-compose.yaml");
            match Command::new("process-compose")
                .arg("-f")
                .arg(&pc_file)
                .args(&args)
                .current_dir(base_dir)
                .envs(&env_map)
                .status()
            {
                Ok(s) => exit_code_from_status(s),
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Secrets { args } => {
            if let Err(e) = ensure_repo_allowed(root.as_deref()) {
                eprintln!("den: {e}");
                return ExitCode::from(3);
            }
            let (_, merged) = match merged_manifest_strict(cli.use_default, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(1);
                }
            };
            let base_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            let host = worktree_den_host(root.as_deref());
            let store_path = match build_profile(&merged, root.as_deref()) {
                Ok(sp) => sp,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(2);
                }
            };
            let env_map = build_env(&merged, &host, store_path.as_deref());
            match Command::new("secretspec")
                .args(&args)
                .current_dir(base_dir)
                .envs(&env_map)
                .status()
            {
                Ok(s) => exit_code_from_status(s),
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Tasks { args } => {
            if let Err(e) = ensure_repo_allowed(root.as_deref()) {
                eprintln!("den: {e}");
                return ExitCode::from(3);
            }
            let (_, merged) = match merged_manifest_strict(cli.use_default, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(1);
                }
            };
            let base_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            let host = worktree_den_host(root.as_deref());
            let store_path = match build_profile(&merged, root.as_deref()) {
                Ok(sp) => sp,
                Err(e) => {
                    eprintln!("den: {e}");
                    return ExitCode::from(2);
                }
            };
            let env_map = build_env(&merged, &host, store_path.as_deref());
            let just_file = den_dir(root.as_deref()).join("justfile");
            if !merged.scripts.is_empty() {
                let mut jf = String::new();
                for (k, v) in &merged.scripts {
                    jf.push_str(&format!("{k} *args:\n    {v}\n\n"));
                }
                let _ = fs::create_dir_all(den_dir(root.as_deref()));
                if let Err(e) = fs::write(&just_file, jf) {
                    eprintln!("den: {}: {e}", just_file.display());
                    return ExitCode::from(1);
                }
            }
            match Command::new("just")
                .arg("-f")
                .arg(&just_file)
                .args(&args)
                .current_dir(base_dir)
                .envs(&env_map)
                .status()
            {
                Ok(s) => exit_code_from_status(s),
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Default { path } => {
            if let Some(p) = path {
                let Some(cfg) = default_config_path() else {
                    eprintln!("error: HOME not set");
                    return ExitCode::from(1);
                };
                if let Some(parent) = cfg.parent() {
                    if let Err(e) = fs::create_dir_all(parent) {
                        eprintln!("error: {e}");
                        return ExitCode::from(1);
                    }
                }
                let abs = fs::canonicalize(&p).unwrap_or(p);
                let body = format!("default = {:?}\n", abs.display().to_string());
                if let Err(e) = fs::write(&cfg, body) {
                    eprintln!("error writing {}: {e}", cfg.display());
                    return ExitCode::from(1);
                }
                println!("{} default base den -> {}", green("set"), abs.display());
                ExitCode::SUCCESS
            } else {
                match default_manifest_path() {
                    Some(p) => {
                        println!("{}", p.display());
                        ExitCode::SUCCESS
                    }
                    None => {
                        eprintln!("error: HOME not set");
                        ExitCode::from(1)
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{merge_into, DenManifest};
    use crate::nix::{extract_locked_url, is_valid_nix_ident, nix_str_escape, split_pkg_ref};
    use crate::shell::{is_valid_env_key, is_valid_service_name, stable_hash_hex};
    use std::time::Duration;

    #[test]
    fn test_format_duration() {
        assert_eq!(format_duration(Duration::from_millis(24)), "24.0ms");
        assert_eq!(format_duration(Duration::from_millis(2024)), "2s 24ms");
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
        assert_eq!(stable_hash_hex(b"den").len(), 64);
    }

    #[test]
    fn test_split_pkg_ref() {
        assert_eq!(split_pkg_ref("nx.jq"), Some(("nx", "jq")));
        assert_eq!(split_pkg_ref("rn:gh.ops"), Some(("rn", "gh.ops")));
    }

    #[test]
    fn test_extract_locked_url() {
        let meta = r#"{"url":"github:NixOS/nixpkgs/abc123","locked":{"url":"github:NixOS/nixpkgs/abc123"}}"#;
        assert_eq!(extract_locked_url(meta).as_deref(), Some("github:NixOS/nixpkgs/abc123"));
    }

    #[test]
    fn test_validators() {
        assert!(is_valid_env_key("FOO_BAR_1"));
        assert!(!is_valid_env_key("1BAD"));
        assert!(!is_valid_env_key("A=B"));
        assert!(is_valid_service_name("web-api_1"));
        assert!(!is_valid_service_name("../evil"));
        assert!(is_valid_nix_ident("nx_1"));
        assert!(!is_valid_nix_ident("1bad"));
    }

    #[test]
    fn test_merge_into_and_build_env() {
        let mut dst = DenManifest::default();
        let mut src = DenManifest::default();
        src.services.insert("web".into(), "echo hi".into());
        src.env.insert("FOO".into(), "bar".into());
        merge_into(&mut dst, src);
        assert_eq!(dst.services.get("web").map(String::as_str), Some("echo hi"));
        let env_map = build_env(&dst, "127.0.1.2", Some("/nix/store/xyz"));
        assert_eq!(env_map.get("DEN_HOST").map(String::as_str), Some("127.0.1.2"));
        assert_eq!(env_map.get("FOO").map(String::as_str), Some("bar"));
        assert!(env_map.get("PATH").unwrap().starts_with("/nix/store/xyz/bin"));
    }
}
