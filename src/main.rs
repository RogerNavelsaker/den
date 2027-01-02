mod hub;
mod manifest;
mod nix;
mod search;
mod shell;

use std::env;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::collections::BTreeMap;
use std::process::{Command, ExitCode, Stdio};

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use rhizome::completions::{CompletionShell, generate_completions};
use rhizome::ui::{diagnostic, DiagnosticLevel, Icon, Style};
use rhizome::output::{emit_failure, Envelope, ErrorCode, ExitCode as RhizomeExitCode, OutputArgs, OutputMode};
use serde_json::json;

use crate::manifest::{
    DenManifest, MergedManifest, Provenance, add_input_preserving_comments, add_package_preserving_comments, allow_current_dir,
    allow_file_path, build_env, EXEC_SIBLINGS, default_config_path, default_manifest_path, den_dir,
    manifest_for_root, ensure_repo_allowed, is_manifest_allowed, merged_manifest_no_fetch, merged_manifest_strict, refresh_allow_after_cli_edit, refresh_allow_after_write,
    record_allow, revoke_allow, validate_repo_arg, TrustScope,
    remove_input_preserving_comments, remove_package_preserving_comments, resolve_repo_root, target_manifest_path,
};
use crate::nix::{build_profile, check_lock, lock_inputs, read_cached_profile, release_build_lock, hand_off_build_lock, try_acquire_build_lock};
use crate::search::{
    multiverse_alias, parse_mvs_search, parse_nix_search, qualified_query, render_json, render_plain, render_table, Hit,
};
use crate::shell::{
    exit_code_from_status, format_duration, is_agent_or_ci, shell_quote, worktree_den_host,
};

#[derive(Clone, Copy, ValueEnum)]
enum ShellKind {
    Bash,
    Zsh,
    Fish,
    Nu,
}

impl ShellKind {
    fn as_str(self) -> &'static str {
        match self {
            ShellKind::Bash => "bash",
            ShellKind::Zsh => "zsh",
            ShellKind::Fish => "fish",
            ShellKind::Nu => "nu",
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum ExportFormat {
    Dotenv,
    Json,
}

fn emit_json_str(mode: OutputMode, text: &str) {
    let value: serde_json::Value = serde_json::from_str(text).expect("JSON output must be valid");
    emit_json(mode, value);
}

fn emit_json(mode: OutputMode, value: serde_json::Value) {
    let serialized = Envelope::success(value)
        .serialize(mode)
        .expect("JSON value serializes");
    println!("{serialized}");
}

#[derive(Parser)]
#[command(name = "den", version, about = "Flox-style stacked Nix + direnv developer environment CLI")]
struct Cli {
    /// Target the global base den (~/.den/den.toml) instead of the repo den.
    #[arg(short = 'B', short_alias = 'D', long = "base", alias = "default", global = true, conflicts_with = "no_base")]
    base: bool,
    /// Do not stack the global base den.
    #[arg(long = "no-base", alias = "no-default", global = true)]
    no_base: bool,
    /// Target a specific repo path or named den environment.
    #[arg(short = 'r', short_alias = 'e', long = "repo", visible_alias = "target", alias = "env", global = true)]
    repo: Option<PathBuf>,
    /// Fail unless .den/den.lock exists and matches the manifest: flake input revisions, the nixpkgs
    /// revision, the packages_hash declaration digest, and [envs] hub URLs and revisions. It does not
    /// pin a per-system closure graph. Run 'den input lock' to refresh the file.
    #[arg(long = "locked", global = true)]
    locked: bool,
    #[command(flatten)]
    output: OutputArgs,
    #[command(subcommand)]
    command: Domain,
}

#[derive(Subcommand)]
enum Domain {
    /// Manage the den environment for the current repo.
    Env {
        #[command(subcommand)]
        cmd: EnvCmd,
    },
    /// Search, show, and edit packages in den.toml.
    Pkg {
        #[command(subcommand)]
        cmd: PkgCmd,
    },
    /// Manage flake [inputs] and .den/den.lock.
    Input {
        #[command(subcommand)]
        cmd: InputCmd,
    },
    /// Browse, pull, and push dens through [envs] hubs.
    Hub {
        #[command(subcommand)]
        cmd: HubCmd,
    },
    /// Manage allow-list trust for den manifests.
    Trust {
        #[command(subcommand)]
        cmd: TrustCmd,
    },
    /// Manage background [services] through process-compose.
    Svc {
        #[command(subcommand)]
        cmd: SvcCmd,
    },
    /// Run [scripts] and justfile tasks.
    Task {
        #[command(subcommand)]
        cmd: TaskCmd,
    },
    /// Pass-through to secretspec.
    Secret {
        #[command(subcommand)]
        cmd: SecretCmd,
    },
    /// Shell integration: hooks and completions.
    Shell {
        #[command(subcommand)]
        cmd: ShellCmd,
    },
    /// Generate shell completions (bash, zsh, fish, nushell).
    Completions {
        /// Target shell.
        #[arg(value_enum)]
        shell: CompletionShell,
    },
    /// Print CLI capability schema.
    Capabilities,
}

#[derive(Subcommand)]
enum EnvCmd {
    /// Initialize .den/den.toml, write .envrc, and allow it for direnv/den.
    Init,
    /// Show stacked manifests (default + repo), cache state, packages, scripts, and env.
    #[command(alias = "info")]
    Status,
    /// Check nix, direnv, and the tools your config uses (mvs, process-compose, just, secretspec),
    /// plus .den/den.toml and den.lock. Each failing check prints a remediation hint.
    Doctor,
    /// Open the target den.toml in $EDITOR.
    Edit,
    /// Clear cached profile and rebuild.
    Reload,
    /// Remove .den/.gc-root and .den/.cache (and optionally run nix store gc).
    Gc {
        #[arg(long)]
        store: bool,
    },
    /// Get or set the default/base den manifest (~/.config/den/config.toml).
    Default {
        /// Path to a den.toml or directory containing .den/den.toml.
        path: Option<PathBuf>,
    },
    /// Build/cache the stacked Nix profile and print shell exports.
    Activate {
        #[arg(long)]
        if_allowed: bool,
        /// Output syntax for the environment.
        #[arg(long, value_enum, default_value = "bash")]
        shell: ShellKind,
        #[arg(long = "async")]
        async_build: bool,
    },
    /// Deactivate: print unset commands and on_leave hook.
    Deactivate {
        #[arg(long, value_enum, default_value = "bash")]
        shell: ShellKind,
    },
    /// Launch an interactive subshell inside the stacked den environment.
    Shell,
    /// Run a command inside the stacked den environment.
    Exec {
        #[arg(trailing_var_arg = true, required = true)]
        cmd: Vec<String>,
    },
    /// Export the stacked environment as dotenv or json.
    Export {
        /// Output format (the global --json forces json).
        #[arg(value_enum, default_value = "dotenv")]
        format: ExportFormat,
    },
    /// Build the stacked Nix profile and link ./result (or --out).
    Build {
        /// Output symlink path (defaults to ./result).
        #[arg(short = 'o', long = "out", default_value = "result")]
        out: PathBuf,
    },
    /// Build and push the profile closure to Cachix.
    Publish {
        /// Cachix cache name (defaults to first entry in [cache].cachix).
        #[arg(short = 'c', long = "cache")]
        cache: Option<String>,
    },
    /// Build an OCI image (streamLayeredImage) of the profile; `./result` links the stream script.
    Containerize {
        /// Image reference `name[:tag]` (tag defaults to `latest`).
        #[arg(long, default_value = "den-env:latest")]
        tag: String,
        /// Pipe the image into `docker load` (or `podman load` if docker is absent).
        #[arg(long)]
        load: bool,
    },
}

#[derive(Subcommand)]
enum PkgCmd {
    /// Search Nix packages (via mvs or nix search).
    Search { query: String },
    /// Show package metadata (version, description, outputs) via mvs or nix eval.
    Show { package: String },
    /// Run a package's main program via mvs run (multiverse) or nix run.
    Run {
        package: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Add a package to .den/den.toml.
    #[command(alias = "install")]
    Add {
        package: String,
        #[arg(long)]
        search: bool,
    },
    /// Remove a package from .den/den.toml.
    #[command(alias = "uninstall")]
    Remove { package: String },
}

#[derive(Subcommand)]
enum InputCmd {
    /// Add or update a flake input in den.toml (e.g. `den input add rn github:RogerNavelsaker/nixpkgs`).
    Add { alias: String, url: String },
    /// Remove a flake input from den.toml.
    Remove { alias: String },
    /// Update lockfile for [inputs].
    Update,
    /// List configured [inputs].
    List,
    /// Pin .den/den.lock: flake input revisions, the nixpkgs revision, the packages_hash declaration
    /// digest, and [envs] hub URLs and revisions. It does not pin a per-system closure graph.
    /// With --check, verify the lock without rewriting it.
    Lock {
        #[arg(long)]
        check: bool,
    },
}

#[derive(Subcommand)]
enum HubCmd {
    /// List `[envs]` hub entries as `<hub-alias>.<env>`.
    List {
        /// Only show entries whose path or name contains this text.
        query: Option<String>,
        /// Clone or update `[envs]` hubs (needs Core trust; uncached hubs are never cloned otherwise).
        #[arg(long)]
        fetch: bool,
    },
    /// Copy a DenHub entry (<hub>:<name> or <name> with configured hub) into .den/. Never builds unless --allow.
    Pull {
        /// Hub entry: `<hub>:<name>`, or `<name>` for the configured hub.
        target: String,
        /// Overwrite an existing .den/den.toml.
        #[arg(long)]
        force: bool,
        /// Trust the pulled den (den trust allow), then build ./result.
        #[arg(long)]
        allow: bool,
    },
    /// Copy .den/{den.toml,den.lock,den.nix} into a DenHub entry, commit, and push.
    Push {
        /// Hub entry: `<hub>:<name>` or `<name>`. Defaults to the configured hub and .den/den.toml name.
        target: Option<String>,
        /// Also build and `cachix push` the profile (opt-in).
        #[arg(long)]
        publish: bool,
    },
}

#[derive(Subcommand)]
enum TrustCmd {
    /// Allow the current directory's .den/den.toml.
    Allow,
    /// Revoke allow-list trust for the current directory's .den/den.toml.
    #[command(alias = "deny")]
    Revoke,
    /// List allowed local den manifests.
    List {
        /// Only show entries whose path contains this text.
        query: Option<String>,
    },
}

#[derive(Subcommand)]
enum SvcCmd {
    /// Start [services] in the background.
    Up,
    /// Stop background [services].
    Down,
    /// List background [services] status.
    Ps,
    /// View logs for a background service (or --build for async build log).
    Logs {
        service: Option<String>,
        #[arg(long)]
        build: bool,
        #[arg(short = 'f', long)]
        follow: bool,
    },
    /// Pass-through to process-compose (-f .den/process-compose.yaml).
    Exec {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Subcommand)]
enum TaskCmd {
    /// Run a named [scripts] command from den.toml.
    Run {
        name: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List justfile recipes (just -f .den/justfile --list).
    List,
    /// Pass-through to just (-f .den/justfile).
    Exec {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Subcommand)]
enum SecretCmd {
    /// Pass-through to secretspec.
    Exec {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Subcommand)]
enum ShellCmd {
    /// Print shell hook for bash, zsh, fish, or nu.
    Hook { shell: ShellKind },
    /// Generate shell completions (bash, zsh, fish, nu).
    Completions {
        #[arg(value_enum)]
        shell: CompletionShell,
    },
}

/// Removes `out` only when it is a symlink; errors on any other existing file type.
fn clear_link_target(out: &Path) -> Result<(), String> {
    match out.symlink_metadata() {
        Err(_) => Ok(()),
        Ok(m) if m.file_type().is_symlink() => fs::remove_file(out).map_err(|e| format!("{}: {e}", out.display())),
        Ok(_) => Err(format!("{} exists and is not a symlink; refusing to overwrite", out.display())),
    }
}

/// Builds the merged profile and points `out` at the resulting store path.
fn build_and_link(merged: &DenManifest, root: Option<&Path>, out: &Path) -> Result<String, (u8, String)> {
    let sp = match build_profile(merged, root) {
        Ok(Some(sp)) => sp,
        Ok(None) => return Err((1, "empty profile (no packages or den.nix)".to_string())),
        Err(e) => return Err((2, e)),
    };
    clear_link_target(out).map_err(|e| (1, e))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&sp, out).map_err(|e| (1, format!("{}: {e}", out.display())))?;
    Ok(sp)
}

/// Builds the merged profile and pushes it to `cache` (or the first `[cache].cachix` entry).
/// Returns `(cache_name, store_path)`.
fn publish_profile(merged: &DenManifest, root: Option<&Path>, cache: Option<String>) -> Result<(String, String), (u8, String)> {
    let cache_name = cache
        .or_else(|| merged.cache.cachix.first().cloned())
        .ok_or((1, "no cachix cache specified (pass --cache or set [cache].cachix)".to_string()))?;
    if cache_name.starts_with('-') || cache_name.is_empty() {
        return Err((1, format!("invalid cache name '{cache_name}'")));
    }
    let sp = match build_profile(merged, root) {
        Ok(Some(sp)) => sp,
        Ok(None) => return Err((1, "empty profile (no packages or den.nix)".to_string())),
        Err(e) => return Err((2, e)),
    };
    match Command::new("cachix").args(["push", "--", &cache_name, &sp]).status() {
        Ok(s) if s.success() => Ok((cache_name, sp)),
        Ok(s) => Err((s.code().map_or(1, |c| (c & 0xff) as u8), "cachix push failed".to_string())),
        Err(e) => Err((1, format!("failed to run cachix: {e}"))),
    }
}

/// Runs `cmd`, returning stdout on success. Stderr is inherited so tool diagnostics still reach the user.
fn capture_stdout(cmd: &mut Command) -> Option<String> {
    let out = cmd.stdout(Stdio::piped()).stderr(Stdio::inherit()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `<alias>.<q>` searches that input (mvs when multiverse, else `nix search <url>`).
/// A bare query searches the configured multiverse input via mvs, then a configured `nixpkgs` input.
/// Only refs for configured `[inputs]` are advertised, since `den pkg add` rejects anything else.
fn search_hits(inputs: &BTreeMap<String, String>, query: &str) -> Result<Vec<Hit>, String> {
    if let Some((alias, q)) = qualified_query(query, inputs) {
        let url = &inputs[alias];
        if nix::is_multiverse_input(alias, url)
            && let Some(raw) = capture_stdout(Command::new("mvs").args(["query", "search", "--json", "--", q])) {
                return parse_mvs_search(&raw, alias);
            }
        let mut hits = capture_stdout(Command::new("nix").args(["search", "--json", "--", url, q]))
            .and_then(|raw| parse_nix_search(&raw, alias).ok())
            .unwrap_or_default();
        let expr = search::nixpkgs_attr_names_expr(&nix::nix_str_escape(url));
        let extra = capture_stdout(Command::new("nix").args(["eval", "--json", "--impure", "--expr", &expr]))
            .and_then(|raw| search::parse_attr_names_hits(&raw, alias, q).ok())
            .unwrap_or_default();
        hits.extend(extra);
        let mut seen = std::collections::BTreeSet::new();
        hits.retain(|h| seen.insert(h.reference()));
        if hits.is_empty() {
            return Err(format!("nix search {url} failed or found nothing"));
        }
        return Ok(hits);
    }
    if inputs.iter().any(|(a, u)| nix::is_multiverse_input(a, u)) {
        let alias = multiverse_alias(inputs);
        if let Some(raw) = capture_stdout(Command::new("mvs").args(["query", "search", "--json", "--", query]))
            && let Ok(hits) = parse_mvs_search(&raw, &alias) {
                return Ok(hits);
            }
    }
    if let Some(url) = inputs.get("nixpkgs") {
        let raw = capture_stdout(Command::new("nix").args(["search", "--json", "--", url, query]))
            .ok_or("nix search nixpkgs failed")?;
        return parse_nix_search(&raw, "nixpkgs");
    }
    Err(format!(
        "no configured input can search '{query}'; add one with 'den input add' or use '<alias>.<query>'"
    ))
}

/// Prints search hits as json, a table (TTY), or one ref per line.
fn print_hits(hits: &[Hit], mode: OutputMode) {
    if matches!(mode, OutputMode::Json | OutputMode::Robot | OutputMode::Toon) {
        emit_json_str(mode, &render_json(hits).to_string());
    } else if std::io::stdout().is_terminal() {
        print!("{}", render_table(hits));
    } else {
        print!("{}", render_plain(hits));
    }
}

/// `.den` dir as an absolute path, so it stays valid when a child runs with `current_dir(base_dir)`.
fn abs_den_dir(root: Option<&Path>) -> PathBuf {
    let d = den_dir(root);
    std::path::absolute(&d).unwrap_or(d)
}

fn justfile_path(root: Option<&Path>) -> PathBuf {
    abs_den_dir(root).join("justfile")
}

/// Trust gate + strict manifest load. Err = (message, exit code).
fn gated_merged(use_default: bool, no_default: bool, repo: Option<&Path>, trust_root: Option<&Path>, scope: TrustScope, may_prompt: bool) -> Result<DenManifest, (String, u8)> {
    ensure_repo_allowed(trust_root, scope, may_prompt).map_err(|e| (e, 3))?;
    let (_, merged, _) = merged_manifest_strict(use_default, no_default, repo).map_err(|e| (e, 1))?;
    Ok(merged)
}

/// Builds the profile and the process environment for `merged`. Err = (message, exit code).
fn env_for(merged: &DenManifest, root: Option<&Path>) -> Result<BTreeMap<String, String>, (String, u8)> {
    let host = worktree_den_host(root);
    let store_path = build_profile(merged, root).map_err(|e| (e, 2))?;
    Ok(build_env(merged, &host, store_path.as_deref(), Some(&abs_den_dir(root))))
}

fn exit_code_from_u8(code: u8) -> RhizomeExitCode {
    match code {
        0 => RhizomeExitCode::Success,
        2 => RhizomeExitCode::Usage,
        3 => RhizomeExitCode::NotFound,
        4 => RhizomeExitCode::Conflict,
        _ => RhizomeExitCode::General,
    }
}

fn error_code_from_u8(code: u8) -> ErrorCode {
    match code {
        3 => ErrorCode::NotFound,
        4 => ErrorCode::Conflict,
        _ => ErrorCode::General,
    }
}

fn emit_err_q(mode: OutputMode, msg: &str, code: u8, quiet: bool) -> ExitCode {
    let _ = emit_failure(mode, error_code_from_u8(code), msg, quiet);
    ExitCode::from(exit_code_from_u8(code))
}

/// Whether `p` was Core-trusted before a CLI-mediated edit. Core only, so a pending justfile or
/// process-compose change does not block refreshing Core trust; Exec-scope hashes are carried over unchanged.
fn was_trusted(p: &Path) -> bool {
    is_manifest_allowed(p, TrustScope::Core).unwrap_or(false)
}

/// Loads the merged manifest. An untrusted repo uses the no-fetch loader, so uncached env hubs are never cloned.
fn load_merged(
    use_default: bool,
    no_default: bool,
    repo: Option<&Path>,
    trusted: bool,
) -> Result<MergedManifest, String> {
    if trusted {
        merged_manifest_strict(use_default, no_default, repo)
    } else {
        merged_manifest_no_fetch(use_default, no_default, repo)
    }
}

/// One `den env doctor` row. Unconfigured optional checks are informational and never count as failures.
struct DoctorCheck {
    name: &'static str,
    required: bool,
    configured: bool,
    ok: bool,
    note: String,
    hint: Option<String>,
}

impl DoctorCheck {
    fn to_json(&self) -> serde_json::Value {
        json!({
            "name": self.name,
            "required": self.required,
            "configured": self.configured,
            "ok": self.ok,
            "status": doctor_status(self),
            "note": self.note,
            "hint": self.hint,
        })
    }
}

fn doctor_status(c: &DoctorCheck) -> &'static str {
    match (c.configured, c.ok, c.required) {
        (false, _, _) => "not configured",
        (true, true, _) => "ok",
        (true, false, true) => "missing (required)",
        (true, false, false) => "missing",
    }
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

/// Origin label (`default`, `include:<spec>`, `repo`) of the layer that set `key` in `section`.
fn provenance_origin<'a>(prov: &'a Provenance, section: &str, key: &str) -> &'a str {
    prov.sources.get(section).and_then(|m| m.get(key)).map(String::as_str).unwrap_or("?")
}

/// `.envrc` next to a `<root>/.den/den.toml`; none for custom manifests outside a `.den` directory.
fn envrc_for_manifest(manifest: &Path) -> Option<PathBuf> {
    let dir = manifest.parent()?;
    if dir.file_name().and_then(|f| f.to_str()) != Some(".den") {
        return None;
    }
    dir.parent().map(|r| r.join(".envrc"))
}

/// `--locked` applies only to commands that evaluate, build, activate, run, export, publish, or containerize
/// the environment; lock/trust/init/doctor/edit/default/gc/shell-integration commands must stay usable.
fn command_needs_lock(c: &Domain) -> bool {
    match c {
        Domain::Env { cmd } => matches!(
            cmd,
            EnvCmd::Activate { .. }
                | EnvCmd::Reload
                | EnvCmd::Shell
                | EnvCmd::Exec { .. }
                | EnvCmd::Export { .. }
                | EnvCmd::Build { .. }
                | EnvCmd::Publish { .. }
                | EnvCmd::Containerize { .. }
        ),
        Domain::Svc { cmd } => matches!(cmd, SvcCmd::Up | SvcCmd::Exec { .. }),
        Domain::Task { cmd } => matches!(cmd, TaskCmd::Run { .. } | TaskCmd::Exec { .. } | TaskCmd::List),
        Domain::Secret { cmd: SecretCmd::Exec { .. } } => true,
        Domain::Pkg { cmd: PkgCmd::Run { .. } } => true,
        _ => false,
    }
}

/// Whether the Core gate passes for `root`; the same check the gated commands use.
fn core_gate_passes(root: Option<&Path>) -> bool {
    ensure_repo_allowed(root, TrustScope::Core, false).is_ok()
}

/// Whether `root`'s manifest passes the Core gate. Read before den rewrites `den.lock`.
fn core_trusted(root: Option<&Path>) -> bool {
    root.is_some_and(|r| is_manifest_allowed(&manifest_for_root(r), TrustScope::Core).unwrap_or(false))
}

/// Re-records trust after `den input lock` or `den input update` wrote `lock_path`, only if Core trust held before.
fn refresh_allow_after_lock(root: Option<&Path>, was_trusted: bool, lock_path: &Path) -> Result<(), String> {
    match root {
        Some(r) => refresh_allow_after_write(&manifest_for_root(r), was_trusted, &[lock_path.to_path_buf()]),
        None => Ok(()),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let mode = cli.output.resolve_for_terminal(true);
    let emit_err = |m, msg: &str, code: u8| emit_err_q(m, msg, code, cli.output.quiet);
    let json = matches!(mode, OutputMode::Json | OutputMode::Robot | OutputMode::Toon);
    let style = Style::for_stdout();
    let bold = |s: &str| style.heading(s);
    let green = |s: &str| style.ok(s);
    let yellow = |s: &str| style.warn(s);

    if !cli.base
        && let Err(e) = validate_repo_arg(cli.repo.as_deref()) {
            return emit_err(mode, &e, 1);
        }
    let root = resolve_repo_root(cli.base, cli.repo.as_deref());
    let trust_root = root.clone().or_else(|| if cli.no_base { None } else {
        default_manifest_path().filter(|p| p.exists()).and_then(|p| {
            let dir = p.parent()?;
            Some(if dir.file_name().is_some_and(|n| n == ".den") { dir.parent()?.to_path_buf() } else { dir.to_path_buf() })
        })
    });
    let target_path = target_manifest_path(cli.base, cli.repo.as_deref());

    if cli.locked && command_needs_lock(&cli.command) {
        let scope = match &cli.command {
            Domain::Task { .. } | Domain::Secret { .. } | Domain::Svc { cmd: SvcCmd::Exec { .. } } => TrustScope::Exec,
            Domain::Env { cmd: EnvCmd::Exec { .. } } if den_dir(root.as_deref()).join("secretspec.toml").exists() => TrustScope::Exec,
            _ => TrustScope::Core,
        };
        if let Err(e) = ensure_repo_allowed(trust_root.as_deref(), scope, false) {
            if matches!(&cli.command, Domain::Env { cmd: EnvCmd::Activate { if_allowed: true, .. } }) { return ExitCode::from(3); }
            return emit_err(mode, &e, 3);
        }
        let trusted = core_gate_passes(trust_root.as_deref());
        let (_, merged, _) = match load_merged(cli.base, cli.no_base, cli.repo.as_deref(), trusted) {
            Ok(v) => v,
            Err(e) => return emit_err(mode, &format!("--locked failed: {e}"), 1),
        };
        match check_lock(&merged, root.as_deref(), trusted) {
            Ok(issues) if issues.is_empty() => {}
            Ok(issues) => return emit_err(mode, &format!("--locked failed: {}", issues.join(", ")), 1),
            Err(e) => return emit_err(mode, &format!("--locked failed: {e}"), 1),
        }
    }

    match cli.command {
        Domain::Env { cmd: EnvCmd::Init } => {
            let base_dir = den_dir(root.as_deref());
            let manifest = base_dir.join("den.toml");
            if let Err(e) = fs::create_dir_all(&base_dir) {
                return emit_err(mode, &format!("error creating {}: {e}", base_dir.display()), 1);
            }
            let gitignore = base_dir.join(".gitignore");
            if !gitignore.exists()
                && let Err(e) = fs::write(&gitignore, ".cache\n.gc-root\nbuild.log\nbuild.lock\nenv\n") {
                    eprintln!("den: {}", diagnostic(DiagnosticLevel::Warning, &format!("{}: {e}", gitignore.display()), Style::for_stderr()));
                }
            // Only files this command creates are auto-trusted; pre-existing ones need explicit review.
            let repo_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            let siblings_exist = ["den.nix", "den.lock"].iter().chain(EXEC_SIBLINGS.iter()).any(|f| base_dir.join(f).symlink_metadata().is_ok())
                || EXEC_SIBLINGS.iter().any(|f| repo_dir.join(f).symlink_metadata().is_ok());
            let manifest_created = !manifest.exists();
            if manifest_created {
                let template = "packages = []\n\n[inputs]\nnx = \"github:fzakaria/nixpkgs-multiverse\"\n";
                if let Err(e) = fs::write(&manifest, template) {
                    return emit_err(mode, &format!("error writing {}: {e}", manifest.display()), 1);
                }
                if !cli.output.quiet && !json {
                    println!("{} {}", green("created"), manifest.display());
                }
            } else if !cli.output.quiet && !json {
                println!("{} exists; review and run 'den trust allow'", manifest.display());
            }
            let envrc = root.as_deref().unwrap_or_else(|| Path::new(".")).join(".envrc");
            let envrc_created = !envrc.exists();
            if envrc_created {
                if let Err(e) = fs::write(&envrc, "eval \"$(den env activate --if-allowed --async)\"\n") {
                    eprintln!("den: {}", diagnostic(DiagnosticLevel::Warning, &format!("{}: {e}", envrc.display()), Style::for_stderr()));
                } else {
                    if !cli.output.quiet && !json {
                        println!("{} {}", green("created"), envrc.display());
                    }
                }
            } else if !cli.output.quiet && !json {
                println!("{} exists; review and run 'direnv allow'", envrc.display());
            }
            if manifest_created && !siblings_exist
                && let Err(e) = record_allow(&manifest) {
                    return emit_err(mode, &e.to_string(), 1);
                }
            if siblings_exist { eprintln!("den: existing configuration requires review; run 'den trust allow'"); }
            if envrc_created && envrc.exists() {
                let _ = Command::new("direnv").arg("allow").arg(&envrc).output();
            }
            if !cli.output.quiet && !json && !is_agent_or_ci() {
                let state = if manifest_created && !siblings_exist { "allowed" } else { "not allowed" };
                println!("⚡︎ {} {} ({state})", green("initialized"), manifest.display());
            }
            if json {
                emit_json(mode, json!({
                    "schema_version": 1,
                    "manifest": manifest.display().to_string(),
                    "created": manifest_created,
                    "allowed": manifest_created && !siblings_exist,
                }));
            }
            ExitCode::SUCCESS
        }
        Domain::Trust { cmd: TrustCmd::Allow } => match allow_current_dir(cli.base, cli.repo.as_deref()) {
            Ok(p) => {
                let envrc = envrc_for_manifest(&p);
                if let Some(ref e) = envrc
                    && e.exists() {
                        let _ = Command::new("direnv").arg("allow").arg(e).output();
                    }
                if json {
                    emit_json(mode, json!({ "schema_version": 1, "allowed": p.display().to_string() }));
                } else if !cli.output.quiet {
                    println!("{} {}", green("allowed"), p.display());
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                emit_err(mode, &e.to_string(), 1)
            }
        },
        Domain::Trust { cmd: TrustCmd::Revoke } => {
            let Some(manifest) = target_path else {
                return emit_err(mode, "no target den.toml", 1);
            };
            let removed = match revoke_allow(&manifest) {
                Ok(r) => r,
                Err(e) => return emit_err(mode, &e.to_string(), 1),
            };
            let envrc = envrc_for_manifest(&manifest);
            if let Some(ref e) = envrc
                && e.exists() {
                    let _ = Command::new("direnv").arg("deny").arg(e).output();
                }
            if json {
                emit_json_str(mode, &format!(
                    "{}",
                    json!({ "schema_version": 1, "revoked": removed, "path": manifest.display().to_string() })
                ));
            } else if !cli.output.quiet {
                if removed {
                    println!("{} {}", yellow("revoked"), manifest.display());
                } else {
                    println!("{} was not allowed; nothing to revoke", manifest.display());
                }
            }
            ExitCode::SUCCESS
        }
        Domain::Env { cmd: EnvCmd::Reload } => {
            if let Err(e) = ensure_repo_allowed(trust_root.as_deref(), TrustScope::Core, false) {
                return emit_err(mode, &e, 3);
            }
            let cache_file = den_dir(root.as_deref()).join(".cache");
            if cache_file.exists()
                && let Err(e) = fs::remove_file(&cache_file) {
                    return emit_err(mode, &format!("error removing {}: {e}", cache_file.display()), 1);
                }
            let (_, merged, _) = match merged_manifest_strict(cli.base, cli.no_base, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e, 1),
            };
            match build_profile(&merged, root.as_deref()) {
                Ok(sp) => {
                    if json {
                        emit_json(mode, json!({ "schema_version": 1, "reloaded": true, "store_path": sp }));
                    } else if !cli.output.quiet {
                        println!("{} {}", green("reloaded"), sp.as_deref().unwrap_or("empty profile"));
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    emit_err(mode, &e.to_string(), 2)
                }
            }
        }
        Domain::Env { cmd: EnvCmd::Gc { store } } => {
            let base_dir = den_dir(root.as_deref());
            for rel in [".gc-root", ".cache", "env"] {
                let p = base_dir.join(rel);
                if let Ok(md) = p.symlink_metadata() {
                    if rel == "env" && md.is_dir() {
                        continue; // user directory, not our symlink
                    }
                    if let Err(e) = fs::remove_file(&p) {
                        return emit_err(mode, &format!("removing {}: {e}", p.display()), 1);
                    }
                }
            }
            if !cli.output.quiet && !json {
                println!("{} {} gc-root, cache and env link", green("removed"), base_dir.display());
            }
            if store {
                match Command::new("nix").args(["store", "gc"]).status() {
                    Ok(s) if !s.success() => return exit_code_from_status(s),
                    Ok(_) => {}
                    Err(e) => {
                        return emit_err(mode, &format!("error running nix store gc: {e}"), 1);
                    }
                }
            }
            if json {
                emit_json(mode, json!({ "schema_version": 1, "gc": true, "store": store, "den_dir": base_dir.display().to_string() }));
            }
            ExitCode::SUCCESS
        }
        Domain::Pkg { cmd: PkgCmd::Show { package } } => {
            if let Err(e) = ensure_repo_allowed(trust_root.as_deref(), TrustScope::Core, false) {
                return emit_err(mode, &e, 3);
            }
            let pkg = nix::PkgRef::parse(&package);
            let base = pkg.base;
            if base.starts_with("pkgs.") { return emit_err(mode, "pkgs.* package references are unsupported; use a configured input or an unqualified name", 1); }
            if let Err(e) = nix::check_spec(&package) { return emit_err(mode, &e, 1); }
            if !pkg.idents_valid() { return emit_err(mode, &format!("invalid package identifier in '{package}'"), 1); }
            let mut mv_select: Option<String> = None;
            let mut nonmv_expr: Option<String> = None;
            let attr = match pkg.split_input() {
                Some((alias, name)) => {
                    let inputs = match merged_manifest_strict(cli.base, cli.no_base, cli.repo.as_deref()) {
                        Ok((_, m, _)) => m.inputs,
                        Err(e) => return emit_err(mode, &e, 1),
                    };
                    let Some(url) = inputs.get(alias) else {
                        return emit_err(mode, &format!("unknown input '{alias}' in '{package}'; see 'den input list'"), 1);
                    };
                    let url = nix::locked_input_url(root.as_deref(), alias).unwrap_or_else(|| url.clone());
                    if nix::is_multiverse_input(alias, &url) {
                        let expr = match nix::pkg_drv_expr(&package, "m", name, pkg.rev, true, false) {
                            Ok(e) => e,
                            Err(e) => return emit_err(mode, &e, 1),
                        };
                        mv_select = Some(expr);
                        format!("{url}#multiverse.{}", search::system_attr())
                    } else {
                        if pkg.rev.is_some() { return emit_err(mode, "revision selectors require a multiverse input", 1); }
                        nonmv_expr = Some(nix::non_multiverse_pkg_expr(&nix::nix_str_escape(&url), name, None));
                        String::new()
                    }
                }
                None => { if pkg.rev.is_some() { return emit_err(mode, "revision selectors require a multiverse input", 1); } format!("nixpkgs#{base}") },
            };
            let inner = search::PKG_SHOW_INNER;
            let apply = match &mv_select {
                Some(sel) => format!("m: let {} in ({inner}) ({sel})", nix::DEN_FAST_LET),
                None => inner.to_string(),
            };
            let apply = apply.as_str();
            let mut eval = Command::new("nix");
            eval.args(["eval", "--json"]);
            match &nonmv_expr {
                Some(e) => eval.args(["--impure", "--expr", &format!("({inner}) ({e})")]),
                None => eval.args(["--apply", apply, "--", &attr]),
            };
            let out = match eval.output() {
                Ok(o) => o,
                Err(e) => return emit_err(mode, &e.to_string(), 1),
            };
            if !out.status.success() {
                return emit_err(mode, String::from_utf8_lossy(&out.stderr).trim(), 1);
            }
            let info = match search::parse_pkg_info(&String::from_utf8_lossy(&out.stdout)) {
                Ok(i) => i,
                Err(e) => return emit_err(mode, &e, 1),
            };
            if json {
                emit_json_str(mode, &format!(
                    "{}",
                    json!({
                        "schema_version": 1,
                        "package": package,
                        "version": info.version,
                        "outputs": info.outputs,
                        "default_outputs": info.default_outputs,
                        "description": info.description,
                        "homepage": info.homepage,
                    })
                ));
            } else {
                println!("{}", bold(&package));
                if !info.version.is_empty() {
                    println!("  version    : {}", info.version);
                }
                if !info.outputs.is_empty() {
                    println!("  outputs    : {}", search::outputs_with_default_marks(&info));
                    if info.outputs.iter().any(|o| info.default_outputs.contains(o)) {
                        println!("               (* = default, installed without ^)");
                    }
                }
                if !info.description.is_empty() {
                    println!("  description: {}", info.description);
                }
                if !info.homepage.is_empty() {
                    println!("  homepage   : {}", info.homepage.join(", "));
                }
            }
            ExitCode::SUCCESS
        }
        Domain::Env { cmd: EnvCmd::Shell } => {
            let merged = match gated_merged(cli.base, cli.no_base, cli.repo.as_deref(), trust_root.as_deref(), TrustScope::Core, true) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
            let env_map = match env_for(&merged, root.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
            let shell = env::var("SHELL").unwrap_or_else(|_| "bash".to_string());
            let mut shell_cmd = Command::new(&shell);
            shell_cmd.envs(&env_map);
            let shell_name = Path::new(&shell).file_name().and_then(|n| n.to_str()).unwrap_or("");
            let hook = merged.hooks.on_enter.as_deref();
            let prof = &merged.profile;
            let home = env::var("HOME").unwrap_or_default();
            let mut tmp_dir: Option<PathBuf> = None;
            let mk_tmp = || -> Result<PathBuf, String> {
                use std::os::unix::fs::DirBuilderExt;
                let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
                let dir = env::temp_dir().join(format!("den-shell-{}-{nanos}", std::process::id()));
                std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|e| format!("tmp dir {}: {e}", dir.display()))?;
                Ok(dir)
            };
            let has = |o: &Option<String>| o.as_deref().is_some_and(|c| !c.is_empty());
            let has_hook = hook.is_some_and(|h| !h.is_empty());
            let setup: Result<(), String> = match shell_name {
                "bash" if has_hook || has(&prof.common) || has(&prof.bash) => mk_tmp().and_then(|dir| {
                    let rc = dir.join("bashrc");
                    tmp_dir = Some(dir);
                    std::fs::write(&rc, shell::bash_rcfile(&home, hook, prof.common.as_deref(), prof.bash.as_deref())).map_err(|e| e.to_string())?;
                    shell_cmd.arg("--rcfile").arg(rc);
                    Ok(())
                }),
                "zsh" if has_hook || has(&prof.common) || has(&prof.zsh) => mk_tmp().and_then(|dir| {
                    let rc = dir.join(".zshrc");
                    tmp_dir = Some(dir.clone());
                    let orig = env::var("ZDOTDIR").ok();
                    std::fs::write(&rc, shell::zsh_rcfile(orig.as_deref(), &home, hook, prof.common.as_deref(), prof.zsh.as_deref())).map_err(|e| e.to_string())?;
                    shell_cmd.env("ZDOTDIR", dir);
                    Ok(())
                }),
                "fish" => {
                    if let Some(code) = shell::fish_init(hook, prof.fish.as_deref()) {
                        shell_cmd.arg("-C").arg(code);
                    }
                    Ok(())
                }
                "nu" => {
                    if let Some(code) = shell::nu_init(hook, prof.nu.as_deref()) {
                        shell_cmd.arg("-e").arg(code);
                    }
                    Ok(())
                }
                _ => Ok(()),
            };
            if let Err(e) = setup {
                if let Some(d) = &tmp_dir { let _ = std::fs::remove_dir_all(d); }
                return emit_err(mode, &e, 1);
            }
            let status = shell_cmd.status();
            if let Some(d) = &tmp_dir { let _ = std::fs::remove_dir_all(d); }
            match status {
                Ok(s) => exit_code_from_status(s),
                Err(e) => {
                    emit_err(mode, &e.to_string(), 1)
                }
            }
        }
        Domain::Pkg { cmd: PkgCmd::Run { package, args } } => {
            if let Err(e) = ensure_repo_allowed(trust_root.as_deref(), TrustScope::Core, true) {
                return emit_err(mode, &e, 3);
            }
            let mut inputs = match merged_manifest_strict(cli.base, cli.no_base, cli.repo.as_deref()) {
                Ok((_, m, _)) => m.inputs,
                Err(e) => return emit_err(mode, &e, 1),
            };
            let mut pinned_multiverse = std::collections::BTreeMap::new();
            for (alias, url) in inputs.iter_mut() {
                if let Some(locked) = nix::locked_input_url(root.as_deref(), alias) {
                    if nix::is_multiverse_input(alias, url) { pinned_multiverse.insert(alias.clone(), locked.clone()); }
                    *url = locked;
                }
            }
            let plan = match search::plan_run(&package, &inputs) {
                Ok(p) => p,
                Err(e) => return emit_err(mode, &e, 1),
            };
            if let Some(spec) = &plan.mvs_spec {
                let selected = nix::PkgRef::parse(&package).split_input()
                    .filter(|(alias, _)| inputs.contains_key(*alias))
                    .map(|(alias, _)| alias.to_string())
                    .unwrap_or_else(|| search::multiverse_alias(&inputs));
                let pinned = pinned_multiverse.get(&selected);
                let mut c = if let Some(url) = pinned {
                    let mut cmd = Command::new("nix");
                    cmd.args(["run", "--extra-experimental-features", "nix-command flakes", "--", &format!("{url}#mvs"), "--", "run", spec]);
                    cmd
                } else {
                    let mut cmd = Command::new("mvs");
                    cmd.args(["run", spec]);
                    cmd
                };
                if !args.is_empty() {
                    c.arg("--").args(&args);
                }
                match c.status() {
                    Ok(s) => return exit_code_from_status(s),
                    // Only a missing mvs falls back; a failing program must not be re-run.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return emit_err(mode, &format!("mvs run: {e}"), 1),
                }
            }
            let mut c = Command::new("nix");
            c.args(["run", "--extra-experimental-features", "nix-command flakes"]);
            match &plan.nix {
                search::NixTarget::Installable(i) => {
                    c.arg("--").arg(i);
                }
                search::NixTarget::Expr(x) => {
                    c.args(["--impure", "--expr", x]);
                }
            }
            if !args.is_empty() {
                c.arg("--").args(&args);
            }
            match c.status() {
                Ok(s) => exit_code_from_status(s),
                Err(e) => emit_err(mode, &format!("nix run: {e}"), 1),
            }
        }
        Domain::Pkg { cmd: PkgCmd::Search { query } } => {
            if let Err(e) = ensure_repo_allowed(trust_root.as_deref(), TrustScope::Core, false) {
                return emit_err(mode, &e, 3);
            }
            let inputs = match merged_manifest_strict(cli.base, cli.no_base, cli.repo.as_deref()) {
                Ok((_, m, _)) => m.inputs,
                Err(e) => return emit_err(mode, &e, 1),
            };
            match search_hits(&inputs, &query) {
                Ok(hits) => print_hits(&hits, mode),
                Err(e) => return emit_err(mode, &e, 1),
            }
            ExitCode::SUCCESS
        }
        Domain::Env { cmd: EnvCmd::Edit } => {
            let Some(p) = target_path else {
                return emit_err(mode, "no target den.toml", 1);
            };
            let editor = env::var("EDITOR").ok().filter(|e| !e.trim().is_empty()).unwrap_or_else(|| "vi".to_string());
            let status = Command::new("sh")
                .arg("-c")
                .arg(format!("{editor} \"$1\""))
                .arg("sh")
                .arg(&p)
                .status();
            // Editor output is never auto-allowed: arbitrary pasted hooks or scripts need an explicit 'den trust allow'.
            match status {
                Ok(s) if s.success() => ExitCode::SUCCESS,
                Ok(s) => exit_code_from_status(s),
                Err(e) => {
                    emit_err(mode, &e.to_string(), 1)
                }
            }
        }
        Domain::Capabilities => {
            let schema = rhizome::capabilities::from_clap("den", &Cli::command());
            match rhizome::capabilities::format_capabilities(&schema, mode) {
                Ok(rendered) => {
                    println!("{rendered}");
                    ExitCode::SUCCESS
                }
                Err(e) => emit_err(mode, &e.to_string(), 1),
            }
        }
        Domain::Completions { shell }
        | Domain::Shell { cmd: ShellCmd::Completions { shell } } => {
            let mut cmd = Cli::command();
            generate_completions(&mut cmd, shell, &mut std::io::stdout());
            ExitCode::SUCCESS
        }
        Domain::Shell { cmd: ShellCmd::Hook { shell } } => {
            print!("{}", shell::direnv_hook_snippet(shell.as_str()));
            ExitCode::SUCCESS
        }
        Domain::Env { cmd: EnvCmd::Status } => {
            let (sources, merged, prov) = match load_merged(cli.base, cli.no_base, cli.repo.as_deref(), core_gate_passes(trust_root.as_deref())) {
                Ok(v) => v,
                Err(e) => {
                    return emit_err(mode, &e.to_string(), 1);
                }
            };
            let cached = read_cached_profile(&merged, root.as_deref());
            if json {
                let srcs: Vec<String> = sources.iter().map(|(p, _)| p.display().to_string()).collect();
                let layers: Vec<String> = sources.iter().map(|(_, n)| n.clone()).collect();
                emit_json_str(mode, &format!(
                    "{}",
                    json!({
                        "schema_version": 1,
                        "layers": layers,
                        "sources": srcs,
                        "packages": merged.packages,
                        "env_count": merged.env.len(),
                        "cached_profile": cached,
                        "provenance": prov.sources,
                        "overrides": prov.overrides,
                        "profile_layers": prov.profile,
                    })
                ));
            } else if !cli.output.quiet {
                println!("{}", bold("den env status"));
                println!("  Sources ({}):", sources.len());
                for (s, name) in &sources {
                    println!("    • {} ({})", bold(name), s.display());
                }
                println!("  Cache: {}", cached.as_deref().unwrap_or("miss"));
                println!("  Packages ({}):", merged.packages.len());
                for p in &merged.packages {
                    println!("    • {p}  [{}]", provenance_origin(&prov, "packages", p));
                }
                if !merged.env.is_empty() {
                    println!("  Env ({}):", merged.env.len());
                    for (k, v) in &merged.env {
                        println!("    • {k}={v}  [{}]", provenance_origin(&prov, "env", k));
                    }
                }
                if !prov.profile.is_empty() {
                    println!("  Profile:");
                    for (field, layers) in &prov.profile {
                        println!("    • {field}  [{}]", layers.join(" + "));
                    }
                }
                if !prov.overrides.is_empty() {
                    println!("  overrides ({}):", prov.overrides.len());
                    for o in &prov.overrides {
                        println!("    ! {}.{}: {} -> {}", o.section, o.key, o.from, o.to);
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Domain::Env { cmd: EnvCmd::Activate { if_allowed, shell, async_build } } => {
            if let Err(e) = ensure_repo_allowed(trust_root.as_deref(), TrustScope::Core, !if_allowed) {
                if !if_allowed { return emit_err(mode, &e, 3); }
                return ExitCode::from(3);
            }
            let t0 = std::time::Instant::now();
            let (sources, merged, _) = match merged_manifest_strict(cli.base, cli.no_base, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e, 1),
            };
            let host = worktree_den_host(root.as_deref());
            let has_profile_inputs =
                !merged.packages.is_empty() || den_dir(root.as_deref()).join("den.nix").exists();
            let store_path = if async_build && has_profile_inputs {
                let cached = read_cached_profile(&merged, root.as_deref());
                if cached.is_none() {
                    let build_log = den_dir(root.as_deref()).join("build.log");
                    if let Ok(meta) = fs::metadata(&build_log)
                        && meta.len() > 0 && !cli.output.quiet && !is_agent_or_ci() {
                            eprintln!("den: last background build failed, see 'den svc logs --build'");
                        }
                    if try_acquire_build_lock(root.as_deref()).is_some() {
                        if !cli.output.quiet && !json && !is_agent_or_ci() {
                            eprintln!("⏳ den: building {} packages in background...", merged.packages.len());
                        }
                        if let Ok(exe) = env::current_exe() {
                            let mut bg = Command::new(exe);
                            if cli.base {
                                bg.arg("--base");
                            }
                            if cli.no_base {
                                bg.arg("--no-base");
                            }
                            if cli.locked {
                                bg.arg("--locked");
                            }
                            if let Some(ref r) = cli.repo {
                                bg.arg("--repo").arg(r);
                            }
                            let log_file = fs::File::create(den_dir(root.as_deref()).join("build.log")).ok();
                            let stderr_cfg = log_file
                                .map(std::process::Stdio::from)
                                .unwrap_or_else(std::process::Stdio::null);
                            if let Ok(child) = bg
                                .args(["env", "activate", "--quiet"])
                                .stdout(std::process::Stdio::null())
                                .stderr(stderr_cfg)
                                .spawn()
                            {
                                hand_off_build_lock(root.as_deref(), child.id());
                            } else {
                                release_build_lock(root.as_deref());
                            }
                        } else {
                            release_build_lock(root.as_deref());
                        }
                    }
                }
                cached
            } else {
                let tb = std::time::Instant::now();
                let sp = match build_profile(&merged, root.as_deref()) {
                    Ok(sp) => sp,
                    Err(e) => {
                        release_build_lock(root.as_deref());
                        return emit_err(mode, &e, 2);
                    }
                };
                release_build_lock(root.as_deref());
                if !cli.output.quiet && !is_agent_or_ci() && sp.is_some() {
                    eprintln!("{} den: profile ready in {}", Style::for_stderr().icon(Icon::Ok), format_duration(tb.elapsed()));
                }
                sp
            };
            if !cli.output.quiet && !json && !is_agent_or_ci() {
                let dur = format_duration(t0.elapsed());
                let layer_names: Vec<&str> = sources.iter().map(|(_, n)| n.as_str()).collect();
                if layer_names.is_empty() {
                    eprintln!("{} den: activated in {dur}", Style::for_stderr().icon(Icon::Ok));
                } else {
                    eprintln!("{} den: activated [{}] in {dur}", Style::for_stderr().icon(Icon::Ok), layer_names.join(" → "));
                }
            }
            let mut env_map = build_env(&merged, &host, store_path.as_deref(), Some(&abs_den_dir(root.as_deref())));
            env_map.insert("DEN_KEYS".into(), merged.env.keys().filter(|k| k.as_str() != "PATH").cloned().collect::<Vec<_>>().join(":"));
            if json {
                let mut payload = json!({ "schema_version": 1, "env": env_map });
                if !merged.profile.is_empty() {
                    payload["profile"] = json!(merged.profile);
                }
                if merged.hooks.on_enter.is_some() || merged.hooks.on_leave.is_some() {
                    payload["hooks"] = json!(merged.hooks);
                }
                emit_json_str(mode, &format!("{payload}"));
            } else if matches!(shell, ShellKind::Nu) {
                print!("{}", shell::render_activate_nu(&env_map, merged.hooks.on_enter.as_deref(), merged.profile.nu.as_deref()));
            } else if matches!(shell, ShellKind::Fish) {
                for (k, v) in &env_map {
                    let value = if k == "PATH" { v.split(':').map(shell_quote).collect::<Vec<_>>().join(" ") } else { shell_quote(v) };
                    println!("set -gx {k} {value};");
                }
                if let Some(ref hook) = merged.hooks.on_enter {
                    println!("sh -c {};", shell_quote(hook));
                }
                let mut native = String::new();
                shell::push_native(&mut native, merged.profile.fish.as_deref());
                print!("{native}");
            } else {
                for (k, v) in &env_map {
                    println!("export {k}={}", shell_quote(v));
                }
                if let Some(ref hook) = merged.hooks.on_enter {
                    println!("sh -c {}", shell_quote(hook));
                }
                let mut native = String::new();
                shell::push_native(&mut native, merged.profile.common.as_deref());
                let own = if matches!(shell, ShellKind::Zsh) { merged.profile.zsh.as_deref() } else { merged.profile.bash.as_deref() };
                shell::push_native(&mut native, own);
                print!("{native}");
            }
            ExitCode::SUCCESS
        }
        Domain::Pkg { cmd: PkgCmd::Add { package, search } } => {
            if search {
                if let Err(e) = ensure_repo_allowed(trust_root.as_deref(), TrustScope::Core, false) {
                    return emit_err(mode, &e, 3);
                }
                let inputs = match merged_manifest_strict(cli.base, cli.no_base, cli.repo.as_deref()) {
                    Ok((_, m, _)) => m.inputs,
                    Err(e) => return emit_err(mode, &e, 1),
                };
                return match search_hits(&inputs, &package) {
                    Ok(hits) => {
                        print_hits(&hits, mode);
                        ExitCode::SUCCESS
                    }
                    Err(e) => emit_err(mode, &e, 1),
                };
            }
            if !package.contains('.') && !package.contains(':') {
                return emit_err(
                    mode,
                    &format!("package '{package}' must use '<input>.<pkg>' (e.g. 'nx.{package}')"),
                    1,
                );
            }
            let Some(p) = target_path else {
                return emit_err(mode, "no target den.toml", 1);
            };
            if package.starts_with('-') {
                return emit_err(mode, &format!("invalid package '{package}'"), 1);
            }
            if let Err(e) = nix::check_spec(&package) {
                return emit_err(mode, &e, 1);
            }
            if let Some((alias, _)) = nix::PkgRef::parse(&package).split_input() {
                let inputs = match load_merged(cli.base, cli.no_base, cli.repo.as_deref(), core_gate_passes(trust_root.as_deref())) {
                    Ok((_, m, _)) => m.inputs,
                    Err(e) => return emit_err(mode, &e, 1),
                };
                if alias != "pkgs" && !inputs.contains_key(alias) {
                    return emit_err(mode, &format!("unknown input '{alias}' in '{package}'; see 'den input list'"), 1);
                }
            }
            let trusted = was_trusted(&p);
            match add_package_preserving_comments(&p, &package) {
                Ok(added) => {
                    if let Err(e) = refresh_allow_after_cli_edit(&p, trusted) {
                        return emit_err(mode, &e, 1);
                    }
                    if json {
                        emit_json_str(mode, &format!(
                            "{}",
                            json!({ "schema_version": 1, "package": package, "added": added, "path": p.display().to_string() })
                        ));
                    } else if cli.output.quiet {
                    } else if added {
                        println!("{} {package} to {}", green("added"), p.display());
                    } else {
                        println!("{package} already in {}", p.display());
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    emit_err(mode, &e.to_string(), 1)
                }
            }
        }
        Domain::Pkg { cmd: PkgCmd::Remove { package } } => {
            let Some(p) = target_path else {
                return emit_err(mode, "no target den.toml", 1);
            };
            let trusted = was_trusted(&p);
            match remove_package_preserving_comments(&p, &package) {
                Ok(removed) => {
                    if let Err(e) = refresh_allow_after_cli_edit(&p, trusted) {
                        return emit_err(mode, &e.to_string(), 1);
                    }
                    if !removed {
                        return emit_err(mode, &format!("{package} not found in {}", p.display()), 1);
                    }
                    if json {
                        emit_json(mode, json!({ "schema_version": 1, "package": package, "removed": true, "path": p.display().to_string() }));
                    } else if !cli.output.quiet {
                        println!("{} {package} from {}", green("removed"), p.display());
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    emit_err(mode, &e.to_string(), 1)
                }
            }
        }
        Domain::Input { cmd } => match cmd {
            InputCmd::Add { alias, url } => {
                let Some(p) = target_path else {
                    return emit_err(mode, "no target den.toml", 1);
                };
                if alias.is_empty() || alias.starts_with('-') || !nix::is_valid_nix_ident(&alias) {
                    return emit_err(mode, &format!("invalid input alias '{alias}'"), 1);
                }
                if url.trim().is_empty() || url.starts_with('-') {
                    return emit_err(mode, &format!("invalid input URL '{url}'"), 1);
                }
                let trusted = was_trusted(&p);
                if let Err(e) = add_input_preserving_comments(&p, &alias, &url) {
                    return emit_err(mode, &e.to_string(), 1);
                }
                if let Err(e) = refresh_allow_after_cli_edit(&p, trusted) {
                    return emit_err(mode, &e.to_string(), 1);
                }
                if json {
                    emit_json(mode, json!({ "schema_version": 1, "alias": alias, "url": url, "path": p.display().to_string() }));
                } else if !cli.output.quiet {
                    println!("{} input {alias} = {url} in {}", green("added"), p.display());
                }
                ExitCode::SUCCESS
            }
            InputCmd::Remove { alias } => {
                let Some(p) = target_path else {
                    return emit_err(mode, "no target den.toml", 1);
                };
                let trusted = was_trusted(&p);
                match remove_input_preserving_comments(&p, &alias) {
                    Ok(true) => {
                        if let Err(e) = refresh_allow_after_cli_edit(&p, trusted) {
                            return emit_err(mode, &e.to_string(), 1);
                        }
                        if json {
                            emit_json(mode, json!({ "schema_version": 1, "alias": alias, "removed": true, "path": p.display().to_string() }));
                        } else if !cli.output.quiet {
                            println!("{} input {alias} from {}", green("removed"), p.display());
                        }
                        ExitCode::SUCCESS
                    }
                    Ok(false) => {
                        emit_err(mode, &format!("input '{alias}' not found in {}", p.display()), 1)
                    }
                    Err(e) => {
                        emit_err(mode, &e.to_string(), 1)
                    }
                }
            }
            InputCmd::Update => {
                let merged = match gated_merged(cli.base, cli.no_base, cli.repo.as_deref(), trust_root.as_deref(), TrustScope::Core, false) {
                    Ok(v) => v,
                    Err(e) => return emit_err(mode, &e.0, e.1),
                };
                let trusted = core_trusted(root.as_deref());
                match lock_inputs(&merged, root.as_deref(), true) {
                    Ok((lock_path, count)) => {
                        if let Err(e) = refresh_allow_after_lock(root.as_deref(), trusted, &lock_path) {
                            return emit_err(mode, &e.to_string(), 1);
                        }
                        if json {
                            emit_json(mode, json!({ "schema_version": 1, "lock_file": lock_path.display().to_string(), "inputs": count }));
                        } else if !cli.output.quiet {
                            println!("{} {} ({count} inputs)", green("updated"), lock_path.display());
                        }
                        ExitCode::SUCCESS
                    }
                    Err(e) => {
                        emit_err(mode, &e.to_string(), 1)
                    }
                }
            }
            InputCmd::List => {
                let (_, merged, _) = match load_merged(cli.base, cli.no_base, cli.repo.as_deref(), core_gate_passes(trust_root.as_deref())) {
                    Ok(v) => v,
                    Err(e) => return emit_err(mode, &e, 1),
                };
                if json {
                    emit_json(mode, json!({ "schema_version": 1, "inputs": merged.inputs }));
                } else {
                    for (k, v) in &merged.inputs {
                        println!("{k} = {v}");
                    }
                }
                ExitCode::SUCCESS
            }
            InputCmd::Lock { check } => {
                if !check
                    && let Err(e) = ensure_repo_allowed(trust_root.as_deref(), TrustScope::Core, false) {
                        return emit_err(mode, &e, 3);
                    }
                let trusted = core_gate_passes(trust_root.as_deref());
                let (_, merged, _) = match load_merged(cli.base, cli.no_base, cli.repo.as_deref(), trusted) {
                    Ok(v) => v,
                    Err(e) => return emit_err(mode, &e, 1),
                };
                if check {
                    return match check_lock(&merged, root.as_deref(), trusted) {
                        Ok(missing) if missing.is_empty() => {
                            if json {
                                emit_json(mode, json!({ "schema_version": 1, "ok": true, "missing": [], "issues": [] }));
                            } else {
                                println!("{} den.lock is up to date", green("ok"));
                            }
                            ExitCode::SUCCESS
                        }
                        Ok(missing) => {
                            return emit_err(mode, &format!("den.lock issues: {}", missing.join(", ")), 1);
                        }
                        Err(e) => emit_err(mode, &e, 1),
                    };
                }
                let trusted = core_trusted(root.as_deref());
                match lock_inputs(&merged, root.as_deref(), false) {
                    Ok((lock_path, count)) => {
                        if let Err(e) = refresh_allow_after_lock(root.as_deref(), trusted, &lock_path) {
                            return emit_err(mode, &e, 1);
                        }
                        if json {
                            emit_json_str(mode, &format!(
                                "{}",
                                json!({ "schema_version": 1, "lock_file": lock_path.display().to_string(), "inputs": count })
                            ));
                        } else if !cli.output.quiet {
                            println!("{} {} ({count} inputs)", green("wrote"), lock_path.display());
                        }
                        ExitCode::SUCCESS
                    }
                    Err(e) => emit_err(mode, &e, 1),
                }
            }
        }
        Domain::Hub { cmd: HubCmd::List { query, fetch } } => {
            let core_ok = core_gate_passes(trust_root.as_deref());
            let hub_urls = match merged_manifest_no_fetch(cli.base, cli.no_base, cli.repo.as_deref()) {
                Ok((_, m, _)) => m.envs,
                Err(e) => {
                    eprintln!("den: [envs] hubs skipped: {e}");
                    BTreeMap::new()
                }
            };
            let hubs = hub::scan_hub_envs(&hub_urls, core_ok, fetch, query.as_deref());
            if json {
                let hub_envs: Vec<_> = hubs
                    .iter()
                    .map(|h| json!({ "ref": h.reference(), "hub": h.hub, "name": h.name }))
                    .collect();
                emit_json(mode, json!({ "schema_version": 1, "hub_envs": hub_envs }));
            } else if std::io::stdout().is_terminal() {
                print!("{}", hub::render_envs_table(&hubs));
            } else {
                print!("{}", hub::render_envs_plain(&hubs));
            }
            ExitCode::SUCCESS
        }
        Domain::Trust { cmd: TrustCmd::List { query } } => {
            let Some(allow_file) = allow_file_path() else {
                return emit_err(mode, "HOME not set", 1);
            };
            let content = fs::read_to_string(&allow_file).unwrap_or_default();
            let local: Vec<String> = content
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.split('\t').next().unwrap_or(l).to_string())
                .filter(|p| query.as_deref().is_none_or(|q| p.contains(q)))
                .collect();
            if json {
                emit_json(mode, json!({ "schema_version": 1, "environments": local }));
            } else {
                for p in &local {
                    println!("{p}");
                }
            }
            ExitCode::SUCCESS
        }
        Domain::Env { cmd: EnvCmd::Deactivate { shell } } => {
            let (_, merged, _) = match load_merged(cli.base, cli.no_base, cli.repo.as_deref(), core_gate_passes(trust_root.as_deref())) {
                Ok(v) => v,
                Err(e) => {
                    return emit_err(mode, &e.to_string(), 1);
                }
            };
            // Env unsets always run; on_leave is code, so it needs Core trust.
            let on_leave = match merged.hooks.on_leave.as_deref() {
                Some(hook) => match ensure_repo_allowed(trust_root.as_deref(), TrustScope::Core, false) {
                    Ok(()) => Some(hook),
                    Err(e) => {
                        eprintln!("den: on_leave hook suppressed: {e}");
                        None
                    }
                },
                None => None,
            };
            let restored_path = shell::path_without_added(
                std::env::var("PATH").ok().as_deref(),
                std::env::var("DEN_PATH_ADDED").ok().as_deref(),
            );
            let keys: Vec<String> = std::env::var("DEN_KEYS").ok().map(|s| s.split(':').filter(|k| *k != "PATH" && shell::is_valid_env_key(k)).map(str::to_string).collect()).unwrap_or_else(|| merged.env.keys().filter(|k| k.as_str() != "PATH").cloned().collect());
            match shell {
                ShellKind::Nu => print!("{}", shell::render_deactivate_nu(keys.iter(), restored_path.as_deref(), on_leave)),
                ShellKind::Fish => {
                    if let Some(p) = &restored_path {
                        println!("set -gx PATH {};", p.split(':').map(shell_quote).collect::<Vec<_>>().join(" "));
                    }
                    println!("set -e DEN_PATH_ADDED;");
                    println!("set -e DEN_HOST;");
                    println!("set -e DEN_KEYS;");
                    for k in &keys {
                        println!("set -e {k};");
                    }
                    if let Some(hook) = on_leave {
                        println!("sh -c {};", shell_quote(hook));
                    }
                }
                _ => {
                    if let Some(p) = &restored_path {
                        println!("export PATH={}", shell_quote(p));
                    }
                    println!("unset DEN_PATH_ADDED");
                    println!("unset DEN_HOST");
                    println!("unset DEN_KEYS");
                    for k in &keys {
                        println!("unset {k}");
                    }
                    if let Some(hook) = on_leave {
                        println!("sh -c {}", shell_quote(hook));
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Domain::Env { cmd: EnvCmd::Exec { ref cmd } } => {
            // `secretspec` runs on .den/secretspec.toml when present, so that file needs Exec trust.
            let scope = if den_dir(root.as_deref()).join("secretspec.toml").exists() {
                TrustScope::Exec
            } else {
                TrustScope::Core
            };
            let merged = match gated_merged(cli.base, cli.no_base, cli.repo.as_deref(), trust_root.as_deref(), scope, true) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
            let env_map = match env_for(&merged, root.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
            let secretspec_file = abs_den_dir(root.as_deref()).join("secretspec.toml");
            let mut c = if secretspec_file.exists() {
                let mut sc = Command::new("secretspec");
                sc.arg("-c")
                    .arg(&secretspec_file)
                    .arg("run")
                    .arg("--")
                    .arg(&cmd[0])
                    .args(&cmd[1..]);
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
                    emit_err(mode, &e.to_string(), 1)
                }
            }
        }
        Domain::Svc { cmd: SvcCmd::Logs { service, build, follow } } => {
            let base_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            if build {
                let log_path = den_dir(root.as_deref()).join("build.log");
                if follow {
                    return match Command::new("tail").arg("-f").arg(&log_path).status() {
                        Ok(s) => exit_code_from_status(s),
                        Err(e) => {
                            emit_err(mode, &e.to_string(), 1)
                        }
                    };
                }
                return match fs::read_to_string(&log_path) {
                    Ok(s) => {
                        print!("{s}");
                        ExitCode::SUCCESS
                    }
                    Err(e) => {
                        emit_err(mode, &format!("error reading {}: {e}", log_path.display()), 1)
                    }
                };
            }
            let Some(svc) = service else {
                return emit_err(mode, "specify a service name or --build", 1);
            };
            if svc.starts_with('-') || !shell::is_valid_service_name(&svc) {
                return emit_err(mode, &format!("invalid service name '{svc}'"), 1);
            }
            let pc_file = abs_den_dir(root.as_deref()).join("process-compose.yaml");
            let mut pc = Command::new("process-compose");
            pc.arg("-f").arg(&pc_file).args(["process", "logs", "--", &svc]).current_dir(base_dir);
            if follow {
                pc.arg("--follow");
            }
            match pc.status() {
                Ok(s) => exit_code_from_status(s),
                Err(e) => {
                    emit_err(mode, &e.to_string(), 1)
                }
            }
        }
        Domain::Task { cmd: TaskCmd::Run { ref name, ref args } } => {
            let merged = match gated_merged(cli.base, cli.no_base, cli.repo.as_deref(), trust_root.as_deref(), TrustScope::Exec, true) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
            let base_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            let env_map = match env_for(&merged, root.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
            if let Some(script) = merged.scripts.get(name.as_str()) {
                // `sh -c <script> den-task <args...>`: args become $1.. and "$@".
                return match Command::new("sh")
                    .arg("-c")
                    .arg(script)
                    .arg(name)
                    .args(args)
                    .current_dir(base_dir)
                    .envs(&env_map)
                    .status()
                {
                    Ok(s) => exit_code_from_status(s),
                    Err(e) => {
                        emit_err(mode, &e.to_string(), 1)
                    }
                };
            }
            let just_file = justfile_path(root.as_deref());
            match Command::new("just")
                .arg("-f")
                .arg(&just_file)
                .arg(name)
                .args(args)
                .current_dir(base_dir)
                .envs(&env_map)
                .status()
            {
                Ok(s) => exit_code_from_status(s),
                Err(e) => {
                    emit_err(mode, &e.to_string(), 1)
                }
            }
        }
        Domain::Svc { cmd: SvcCmd::Up } => {
            let merged = match gated_merged(cli.base, cli.no_base, cli.repo.as_deref(), trust_root.as_deref(), TrustScope::Exec, true) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
            let base_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            let env_map = match env_for(&merged, root.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
            let pc_file = abs_den_dir(root.as_deref()).join("process-compose.yaml");
            match Command::new("process-compose")
                .args(["up", "-D", "-f"])
                .arg(&pc_file)
                .current_dir(base_dir)
                .envs(&env_map)
                .status()
            {
                Ok(s) => exit_code_from_status(s),
                Err(e) => {
                    emit_err(mode, &e.to_string(), 1)
                }
            }
        }
        Domain::Svc { cmd: SvcCmd::Ps } => {
            let base_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            let pc_file = abs_den_dir(root.as_deref()).join("process-compose.yaml");
            let mut pc = Command::new("process-compose");
            pc.args(["process", "list", "-f"]).arg(&pc_file).current_dir(base_dir);
            if json {
                pc.args(["--output", "json"]);
            }
            match pc.status() {
                Ok(s) => exit_code_from_status(s),
                Err(e) => emit_err(mode, &e.to_string(), 1),
            }
        }
        Domain::Svc { cmd: SvcCmd::Down } => {
            if let Err(e) = ensure_repo_allowed(trust_root.as_deref(), TrustScope::Exec, false) {
                return emit_err(mode, &e, 3);
            }
            let base_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            let pc_file = abs_den_dir(root.as_deref()).join("process-compose.yaml");
            match Command::new("process-compose")
                .args(["down", "-f"])
                .arg(&pc_file)
                .current_dir(base_dir)
                .status()
            {
                Ok(s) => exit_code_from_status(s),
                Err(e) => {
                    emit_err(mode, &e.to_string(), 1)
                }
            }
        }
        Domain::Env { cmd: EnvCmd::Doctor } => {
            let has_bin = |b: &str| shell::find_in_path(b).is_some();
            let nix_ok = Command::new("nix")
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            let direnv_ok = has_bin("direnv");
            let direnv_instant_ok = has_bin("direnv-instant");
            let mvs_ok = has_bin("mvs");
            let pc_ok = has_bin("process-compose");
            let just_ok = has_bin("just");
            let secretspec_ok = has_bin("secretspec");
            let has_repo = root.as_ref().map(|r| manifest_for_root(r).exists()).unwrap_or(false);
            let base = root.as_deref().unwrap_or_else(|| Path::new("."));

            // Configured-feature detection: optional tools are only required when the repo uses them.
            let trusted = core_gate_passes(trust_root.as_deref());
            let manifest = load_merged(cli.base, cli.no_base, cli.repo.as_deref(), false)
                .ok()
                .map(|(_, m, _)| m);
            let lock_ok = trusted
                && manifest
                    .as_ref()
                    .and_then(|m| check_lock(m, root.as_deref(), false).ok())
                    .is_some_and(|issues| issues.is_empty());
            let uses_mv = manifest.as_ref().is_some_and(|m| {
                m.packages.iter().any(|p| p.starts_with("mv."))
                    || m.inputs.iter().any(|(a, u)| nix::is_multiverse_input(a, u))
            });
            let uses_services = manifest.as_ref().is_some_and(|m| !m.services.is_empty())
                || base.join(".den/process-compose.yaml").exists();
            let just_names = || EXEC_SIBLINGS.iter().filter(|n| n.eq_ignore_ascii_case("justfile"));
            let uses_just = just_names().any(|n| base.join(n).exists() || den_dir(root.as_deref()).join(n).exists());
            let uses_secretspec = base.join(".den/secretspec.toml").exists();
            let envrc_uses_instant = fs::read_to_string(base.join(".envrc")).is_ok_and(|s| s.contains("direnv-instant"));

            let checks = [
                DoctorCheck {
                    name: "nix",
                    required: true,
                    configured: true,
                    ok: nix_ok,
                    note: String::new(),
                    hint: (!nix_ok).then(|| "install Nix: https://nixos.org/download".to_string()),
                },
                DoctorCheck {
                    name: "direnv",
                    required: true,
                    configured: true,
                    ok: direnv_ok,
                    note: "den's shell hook runs 'direnv hook'".to_string(),
                    hint: (!direnv_ok).then(|| "install direnv (https://direnv.net)".to_string()),
                },
                DoctorCheck {
                    name: "direnv-instant",
                    required: false,
                    configured: direnv_instant_ok || envrc_uses_instant,
                    ok: direnv_instant_ok,
                    note: format!(
                        "installed={}, .envrc uses it={}, den's hook uses direnv",
                        yes_no(direnv_instant_ok),
                        yes_no(envrc_uses_instant)
                    ),
                    hint: (envrc_uses_instant && !direnv_instant_ok)
                        .then(|| "install direnv-instant (.envrc references it)".to_string()),
                },
                DoctorCheck {
                    name: "mvs",
                    required: false,
                    configured: uses_mv,
                    ok: mvs_ok,
                    note: "needed by the multiverse input".to_string(),
                    hint: (uses_mv && !mvs_ok).then(|| "install mvs on PATH (multiverse inputs need it)".to_string()),
                },
                DoctorCheck {
                    name: "process-compose",
                    required: false,
                    configured: uses_services,
                    ok: pc_ok,
                    note: "needed by [services]".to_string(),
                    hint: (uses_services && !pc_ok)
                        .then(|| "install process-compose on PATH (or remove [services])".to_string()),
                },
                DoctorCheck {
                    name: "just",
                    required: false,
                    configured: uses_just,
                    ok: just_ok,
                    note: "needed by justfile".to_string(),
                    hint: (uses_just && !just_ok).then(|| "install just on PATH (a justfile exists)".to_string()),
                },
                DoctorCheck {
                    name: "secretspec",
                    required: false,
                    configured: uses_secretspec,
                    ok: secretspec_ok,
                    note: "needed by .den/secretspec.toml".to_string(),
                    hint: (uses_secretspec && !secretspec_ok)
                        .then(|| "install secretspec on PATH (.den/secretspec.toml exists)".to_string()),
                },
                DoctorCheck {
                    name: "den.lock",
                    required: false,
                    configured: has_repo,
                    ok: lock_ok,
                    note: "pins inputs, nixpkgs, packages_hash, and [envs] hubs".to_string(),
                    hint: (has_repo && !lock_ok).then(|| {
                        if trusted {
                            "run 'den input lock' to write or refresh .den/den.lock".to_string()
                        } else {
                            "run 'den trust allow' to trust this repo, then 'den input lock'".to_string()
                        }
                    }),
                },
            ];
            let build_log_errors = fs::metadata(den_dir(root.as_deref()).join("build.log"))
                .map(|m| m.len() > 0)
                .unwrap_or(false);
            let mut hints: Vec<String> = checks.iter().filter_map(|c| c.hint.clone()).collect();
            if !has_repo {
                hints.push("create .den/den.toml in the repo to configure den".to_string());
            }
            if build_log_errors {
                hints.push("inspect the failed async build with 'den svc logs --build'".to_string());
            }

            let required_missing = checks.iter().any(|c| c.required && !c.ok);
            if json {
                if required_missing {
                    let missing: Vec<&str> = checks.iter().filter(|c| c.required && !c.ok).map(|c| c.name).collect();
                    return emit_err(mode, &format!("required tools missing: {}", missing.join(", ")), 1);
                }
                emit_json_str(mode, &format!(
                    "{}",
                    json!({
                        "schema_version": 1,
                        "nix": nix_ok,
                        "direnv": direnv_ok,
                        "direnv_instant": direnv_instant_ok,
                        "mvs": mvs_ok,
                        "process_compose": pc_ok,
                        "just": just_ok,
                        "secretspec": secretspec_ok,
                        "manifest": has_repo,
                        "lock_ok": lock_ok,
                        "build_log_errors": build_log_errors,
                        "checks": checks.iter().map(DoctorCheck::to_json).collect::<Vec<_>>(),
                        "hints": hints,
                    })
                ));
            } else if !cli.output.quiet {
                println!("{}", bold("den env doctor"));
                for c in &checks {
                    let status = doctor_status(c);
                    let painted = if !c.configured {
                        status.to_string()
                    } else if c.ok {
                        green(status)
                    } else {
                        yellow(status)
                    };
                    let note = if c.note.is_empty() { String::new() } else { format!("  ({})", c.note) };
                    println!("  {:<16}: {painted}{note}", c.name);
                }
                println!(
                    "  {:<16}: {}",
                    ".den/den.toml",
                    if has_repo { green("present") } else { yellow("not initialized") }
                );
                if build_log_errors {
                    println!("  {:<16}: {}", "build.log", yellow("has errors (see 'den svc logs --build')"));
                }
                if !hints.is_empty() {
                    println!("  {}", bold("hints:"));
                    for h in &hints {
                        println!("    • {h}");
                    }
                }
            }
            if checks.iter().any(|c| c.required && !c.ok) { ExitCode::from(1) } else { ExitCode::SUCCESS }
        }
        Domain::Svc { cmd: SvcCmd::Exec { args } } => {
            let merged = match gated_merged(cli.base, cli.no_base, cli.repo.as_deref(), trust_root.as_deref(), TrustScope::Exec, false) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
            let base_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            let env_map = match env_for(&merged, root.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
            let pc_file = abs_den_dir(root.as_deref()).join("process-compose.yaml");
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
                    emit_err(mode, &e.to_string(), 1)
                }
            }
        }
        Domain::Secret { cmd: SecretCmd::Exec { args } } => {
            let merged = match gated_merged(cli.base, cli.no_base, cli.repo.as_deref(), trust_root.as_deref(), TrustScope::Exec, false) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
            let base_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            let env_map = match env_for(&merged, root.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
            let secretspec_file = abs_den_dir(root.as_deref()).join("secretspec.toml");
            let mut cmd = Command::new("secretspec");
            if secretspec_file.exists() {
                cmd.arg("-c").arg(&secretspec_file);
            }
            match cmd
                .args(&args)
                .current_dir(base_dir)
                .envs(&env_map)
                .status()
            {
                Ok(s) => exit_code_from_status(s),
                Err(e) => {
                    emit_err(mode, &e.to_string(), 1)
                }
            }
        }
        Domain::Task { cmd: cmd @ (TaskCmd::Exec { .. } | TaskCmd::List) } => {
            let list = matches!(cmd, TaskCmd::List);
            let args = match cmd {
                TaskCmd::Exec { args } => args,
                _ => vec!["--list".to_string()],
            };
            let merged = match gated_merged(cli.base, cli.no_base, cli.repo.as_deref(), trust_root.as_deref(), TrustScope::Exec, false) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
            let base_dir = root.as_deref().unwrap_or_else(|| Path::new("."));
            let just_file = justfile_path(root.as_deref());
            let has_just = just_file.exists();
            if list {
                let scripts: Vec<&String> = merged.scripts.keys().collect();
                let mut recipes: Vec<String> = Vec::new();
                if has_just {
                    match Command::new("just").arg("-f").arg(&just_file).arg("--summary").current_dir(base_dir).output() {
                        Ok(o) if o.status.success() => {
                            recipes = String::from_utf8_lossy(&o.stdout).split_whitespace().map(str::to_string).collect();
                        }
                        Ok(o) => return emit_err(mode, String::from_utf8_lossy(&o.stderr).trim(), 1),
                        Err(e) => return emit_err(mode, &e.to_string(), 1),
                    }
                }
                if json {
                    emit_json(mode, json!({ "schema_version": 1, "scripts": scripts, "recipes": recipes }));
                } else {
                    if !scripts.is_empty() {
                        println!("scripts:");
                        for n in &scripts {
                            println!("    {n}");
                        }
                    }
                    if !recipes.is_empty() {
                        println!("recipes:");
                        for n in &recipes {
                            println!("    {n}");
                        }
                    }
                }
                return ExitCode::SUCCESS;
            }
            let env_map = match env_for(&merged, root.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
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
                    emit_err(mode, &e.to_string(), 1)
                }
            }
        }
        Domain::Env { cmd: EnvCmd::Export { format } } => {
            let merged = match gated_merged(cli.base, cli.no_base, cli.repo.as_deref(), trust_root.as_deref(), TrustScope::Core, false) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
            let env_map = match env_for(&merged, root.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e.0, e.1),
            };
            match if json { ExportFormat::Json } else { format } {
                ExportFormat::Json => emit_json(mode, json!({ "schema_version": 1, "env": env_map })),
                ExportFormat::Dotenv => {
                    for (k, v) in &env_map {
                        println!("{k}={}", shell::dotenv_value(v));
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Domain::Env { cmd: EnvCmd::Build { out } } => {
            if let Err(e) = ensure_repo_allowed(trust_root.as_deref(), TrustScope::Core, true) {
                return emit_err(mode, &e, 3);
            }
            let (_, merged, _) = match merged_manifest_strict(cli.base, cli.no_base, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e, 1),
            };
            match build_and_link(&merged, root.as_deref(), &out) {
                Ok(sp) => {
                    if json {
                        emit_json_str(mode, &format!(
                            "{}",
                            json!({ "schema_version": 1, "store_path": sp, "out": out.display().to_string() })
                        ));
                    } else {
                        println!("{} {} -> {sp}", green("built"), out.display());
                    }
                    ExitCode::SUCCESS
                }
                Err((code, msg)) => emit_err(mode, &msg, code),
            }
        }
        Domain::Env { cmd: EnvCmd::Publish { cache } } => {
            if let Err(e) = ensure_repo_allowed(trust_root.as_deref(), TrustScope::Core, false) {
                return emit_err(mode, &e, 3);
            }
            let (_, merged, _) = match merged_manifest_strict(cli.base, cli.no_base, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e, 1),
            };
            match publish_profile(&merged, root.as_deref(), cache) {
                Ok((cache_name, sp)) => {
                    if json {
                        emit_json_str(mode, &format!(
                            "{}",
                            json!({ "schema_version": 1, "cache": cache_name, "store_path": sp })
                        ));
                    } else {
                        println!("{} {sp} -> {cache_name}", green("published"));
                    }
                    ExitCode::SUCCESS
                }
                Err((code, msg)) => emit_err(mode, &msg, code),
            }
        }
        Domain::Env { cmd: EnvCmd::Containerize { tag, load } } => {
            if let Err(e) = ensure_repo_allowed(trust_root.as_deref(), TrustScope::Core, false) {
                return emit_err(mode, &e, 3);
            }
            let (_, merged, _) = match merged_manifest_strict(cli.base, cli.no_base, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e, 1),
            };
            let stream_script = match nix::containerize(&merged, root.as_deref(), &tag) {
                Ok(p) => p,
                Err(e) => return emit_err(mode, &e, 2),
            };
            let result = root.as_deref().unwrap_or_else(|| Path::new(".")).join("result");
            if let Err(e) = clear_link_target(&result) {
                return emit_err(mode, &e, 1);
            }
            #[cfg(unix)]
            if let Err(e) = std::os::unix::fs::symlink(&stream_script, &result) {
                return emit_err(mode, &format!("result: {e}"), 1);
            }
            let loader = if load {
                match nix::load_image(&stream_script) {
                    Ok(l) => Some(l),
                    Err(e) => return emit_err(mode, &e, 2),
                }
            } else {
                None
            };
            if json {
                emit_json_str(mode, &format!(
                    "{}",
                    json!({ "schema_version": 1, "image": tag, "stream_script": stream_script })
                ));
            } else if let Some(l) = loader {
                println!("{} {tag} via {l} -> {stream_script}", green("loaded"));
            } else {
                println!("{} {tag} -> {}", green("containerized"), result.display());
            }
            ExitCode::SUCCESS
        }
        Domain::Hub { cmd: HubCmd::Pull { target, force, allow } } => {
            let dest_root = root.clone().unwrap_or_else(|| PathBuf::from("."));
            let envs = merged_manifest_no_fetch(cli.base, cli.no_base, cli.repo.as_deref())
                .map(|(_, m, _)| m.envs)
                .unwrap_or_default();
            // A manifest-defined [envs] URL is untrusted input: gate before cloning it.
            let via_alias = target.split_once('.').is_some_and(|(alias, _)| envs.contains_key(alias));
            if via_alias
                && let Err(e) = ensure_repo_allowed(trust_root.as_deref(), TrustScope::Core, false) {
                    return emit_err(mode, &e, 3);
                }
            let dest = match hub::pull(&target, &dest_root, force, &envs) {
                Ok(d) => d,
                Err(e) => {
                    return emit_err(mode, &e.to_string(), 1);
                }
            };
            if !cli.output.quiet && !json {
                println!("{} {} from {target}", green("pulled"), dest.display());
            }
            if !allow {
                if json {
                    emit_json(mode, json!({ "schema_version": 1, "target": target, "dest": dest.display().to_string(), "allowed": false }));
                } else if !cli.output.quiet {
                    println!("not allowed or built; run 'den trust allow' then 'den env build' (or pass --allow)");
                }
                return ExitCode::SUCCESS;
            }
            // --allow is an explicit opt-in; show exactly what is being trusted and built.
            eprintln!("den: --allow trusting pulled files in {}:", dest.display());
            for f in hub::ENTRY_FILES {
                if let Ok(bytes) = fs::read(dest.join(f)) {
                    eprintln!("  {f}  {} bytes  {}", bytes.len(), shell::stable_hash_hex(&bytes));
                }
            }
            let (_, merged_no_fetch, _) = match merged_manifest_no_fetch(cli.base, cli.no_base, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e, 1),
            };
            if cli.locked {
                match check_lock(&merged_no_fetch, Some(&dest_root), false) {
                    Ok(issues) if issues.is_empty() => {},
                    Ok(issues) => return emit_err(mode, &format!("--locked failed: {}", issues.join(", ")), 1),
                    Err(e) => return emit_err(mode, &format!("--locked failed: {e}"), 1),
                }
            }
            if let Err(e) = allow_current_dir(cli.base, cli.repo.as_deref()) {
                return emit_err(mode, &e, 3);
            }
            let (_, merged, _) = match merged_manifest_strict(cli.base, cli.no_base, cli.repo.as_deref()) {
                Ok(v) => v,
                Err(e) => return emit_err(mode, &e, 1),
            };
            match build_and_link(&merged, Some(&dest_root), &dest_root.join("result")) {
                Ok(sp) => {
                    if json {
                        emit_json(mode, json!({ "schema_version": 1, "target": target, "dest": dest.display().to_string(), "allowed": true, "store_path": sp }));
                    } else if !cli.output.quiet {
                        println!("{} {} -> {sp}", green("built"), dest_root.join("result").display());
                    }
                    ExitCode::SUCCESS
                }
                Err((code, msg)) => {
                    emit_err(mode, &msg, code)
                }
            }
        }
        Domain::Hub { cmd: HubCmd::Push { target, publish } } => {
            let Some(repo_root) = root.clone() else {
                return emit_err(mode, ".den/den.toml not found", 1);
            };
            if publish
                && let Err(e) = ensure_repo_allowed(Some(&repo_root), TrustScope::Core, false) {
                    return emit_err(mode, &e, 3);
                }
            let pushed = match hub::push(target.as_deref(), &repo_root) {
                Ok(v) => {
                    if !json && !cli.output.quiet {
                        if v {
                            println!("{} {}", green("pushed"), target.as_deref().unwrap_or("(configured hub)"));
                        } else {
                            println!("unchanged; nothing to push");
                        }
                    }
                    v
                }
                Err(e) => {
                    return emit_err(mode, &e.to_string(), 1);
                }
            };
            if publish {
                let (_, merged, _) = match merged_manifest_strict(cli.base, cli.no_base, cli.repo.as_deref()) {
                    Ok(v) => v,
                    Err(e) => return emit_err(mode, &e, 1),
                };
                match publish_profile(&merged, Some(&repo_root), None) {
                    Ok((cache_name, sp)) => {
                        if json {
                            emit_json(mode, json!({ "schema_version": 1, "pushed": pushed, "published": { "cache": cache_name, "store_path": sp } }));
                        } else if !cli.output.quiet {
                            println!("{} {sp} -> {cache_name}", green("published"));
                        }
                    }
                    Err((code, msg)) => {
                        return emit_err(mode, &msg, code);
                    }
                }
            } else if json {
                emit_json(mode, json!({ "schema_version": 1, "pushed": pushed }));
            }
            ExitCode::SUCCESS
        }
        Domain::Env { cmd: EnvCmd::Default { path } } => {
            if let Some(p) = path {
                let Some(cfg) = default_config_path() else {
                    return emit_err(mode, "HOME not set", 1);
                };
                if let Some(parent) = cfg.parent()
                    && let Err(e) = fs::create_dir_all(parent) {
                        return emit_err(mode, &e.to_string(), 1);
                    }
                let _lock = match crate::manifest::acquire_exclusive_lock(&cfg.with_extension("lock")) {
                    Ok(f) => f,
                    Err(e) => return emit_err(mode, &e, 1),
                };
                let abs = fs::canonicalize(&p).unwrap_or(p);
                let existing = match fs::read_to_string(&cfg) {
                    Ok(text) => text,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                    Err(e) => return emit_err(mode, &format!("{}: {e}", cfg.display()), 1),
                };
                let mut doc = match existing.parse::<toml_edit::DocumentMut>() { Ok(doc) => doc, Err(e) => return emit_err(mode, &format!("{}: {e}", cfg.display()), 1) };
                doc["default"] = toml_edit::value(abs.display().to_string());
                if let Err(e) = crate::manifest::write_atomic(&cfg, &doc.to_string()) {
                    return emit_err(mode, &format!("error writing {}: {e}", cfg.display()), 1);
                }
                if json { emit_json(mode, json!({"schema_version": 1, "default": abs})); } else if !cli.output.quiet { println!("{} default base den -> {}", green("set"), abs.display()); }
                ExitCode::SUCCESS
            } else {
                match default_manifest_path() {
                    Some(p) => {
                        if json { emit_json(mode, json!({"schema_version": 1, "default": p})); } else if !cli.output.quiet { println!("{}", p.display()); }
                        ExitCode::SUCCESS
                    }
                    None => {
                        emit_err(mode, "HOME not set", 1)
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_link_target_only_removes_symlinks() {
        let d = std::env::temp_dir().join(format!("den-clear-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("dir")).unwrap();
        fs::write(d.join("file"), "x").unwrap();
        std::os::unix::fs::symlink("/nonexistent", d.join("link")).unwrap();
        assert!(clear_link_target(&d.join("link")).is_ok());
        assert!(d.join("link").symlink_metadata().is_err());
        assert!(clear_link_target(&d.join("missing")).is_ok());
        assert!(clear_link_target(&d.join("file")).is_err());
        assert!(clear_link_target(&d.join("dir")).is_err());
        assert!(d.join("file").exists() && d.join("dir").exists());
        let _ = fs::remove_dir_all(&d);
    }
    use crate::manifest::{merge_layer, DenManifest, Provenance};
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
    fn pkg_run_parses_trailing_args() {
        let cli = Cli::try_parse_from(["den", "pkg", "run", "nx.hello", "--", "--version", "-x"]).unwrap();
        match cli.command {
            Domain::Pkg { cmd: PkgCmd::Run { package, args } } => {
                assert_eq!(package, "nx.hello");
                assert_eq!(args, vec!["--version", "-x"]);
            }
            _ => panic!("expected pkg run"),
        }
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
        merge_layer(&mut dst, src, "default", &mut Provenance::default());
        assert_eq!(dst.services.get("web").map(String::as_str), Some("echo hi"));
        let env_map = build_env(&dst, "127.0.1.2", Some("/nix/store/xyz"), None);
        assert_eq!(env_map.get("DEN_HOST").map(String::as_str), Some("127.0.1.2"));
        assert_eq!(env_map.get("FOO").map(String::as_str), Some("bar"));
        assert!(env_map.get("PATH").unwrap().starts_with("/nix/store/xyz/bin"));
    }
}
