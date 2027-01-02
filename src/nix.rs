use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::process::Command;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::manifest::{den_dir, manifest_hash_hex, DenManifest};
use crate::shell::{format_duration, is_agent_or_ci};

pub fn nix_str_escape(s: &str) -> String {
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

pub fn is_valid_nix_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '\'')
}

pub fn split_pkg_ref(pkg_ref: &str) -> Option<(&str, &str)> {
    let dot = pkg_ref.find('.');
    let colon = pkg_ref.find(':');
    let idx = match (dot, colon) {
        (Some(d), Some(c)) => d.min(c),
        (Some(d), None) => d,
        (None, Some(c)) => c,
        (None, None) => return None,
    };
    Some((&pkg_ref[..idx], &pkg_ref[idx + 1..]))
}

/// Multiverse inputs: the conventional `mv` alias, or any flake URL naming `multiverse`.
pub fn is_multiverse_input(alias: &str, url: &str) -> bool {
    alias == "mv" || url.contains("multiverse")
}

/// All identifiers of a package ref (`alias`, dotted `name`, every `outputs` entry) are valid Nix identifiers.
pub fn valid_pkg_idents(alias: Option<&str>, name: &str, outputs: &[&str]) -> bool {
    alias.is_none_or(is_valid_nix_ident) && name.split('.').all(is_valid_nix_ident) && outputs.iter().all(|o| *o == "*" || is_valid_nix_ident(o))
}

/// Rejects a malformed spec with a message naming it, before any nix call.
/// `^*` (every output) is valid only alone; it cannot be combined with named outputs.
pub fn check_spec(spec: &str) -> Result<(), String> {
    let pkg = PkgRef::parse(spec);
    if pkg.base.is_empty() {
        return Err(format!("empty package name in '{spec}'"));
    }
    let outputs = pkg.outputs();
    if outputs.contains(&"*") && outputs.len() > 1 {
        return Err(format!("'^*' in '{spec}' must stand alone; use '^*' for all outputs or list names like '^dev,pi'"));
    }
    if outputs.contains(&"") {
        return Err(format!("empty output name in '{spec}'; list outputs as '^dev,pi' with no blanks or trailing comma"));
    }
    if let Some(bad) = outputs.iter().find(|o| **o != "*" && !is_valid_nix_ident(o)) {
        return Err(format!("invalid output name '{bad}' in '{spec}'"));
    }
    Ok(())
}

/// A package spec `<[alias.]name>[@rev][^out1,out2,..]` split into its parts.
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct PkgRef<'a> {
    /// `<[alias.]name>` without selectors.
    pub base: &'a str,
    /// `@rev` / `@daysBehind:..` selector; empty selectors are `None`.
    pub rev: Option<&'a str>,
    /// Raw text after `^`, e.g. `dev,pi`; use [`PkgRef::outputs`] for the names.
    pub output: Option<&'a str>,
}

impl<'a> PkgRef<'a> {
    pub fn parse(spec: &'a str) -> Self {
        let (base, output) = match spec.split_once('^') {
            Some((b, o)) => (b, Some(o)),
            None => (spec, None),
        };
        let (base, rev) = match base.split_once('@') {
            Some((b, r)) => (b, Some(r).filter(|r| !r.is_empty())),
            None => (base, None),
        };
        PkgRef { base, rev, output }
    }

    /// Output names in spec order (`^dev,pi` -> `["dev", "pi"]`); empty when there is no `^` selector.
    pub fn outputs(&self) -> Vec<&'a str> {
        self.output.map_or_else(Vec::new, |o| o.split(',').collect())
    }

    /// `^*`: every output the package exposes, resolved by nix at build time.
    pub fn all_outputs(&self) -> bool {
        self.outputs() == ["*"]
    }

    /// `(alias, name)` when the base is `<alias>.<name>` or `<alias>:<name>`.
    pub fn split_input(&self) -> Option<(&'a str, &'a str)> {
        split_pkg_ref(self.base)
    }

    /// Every identifier in the spec is a valid Nix identifier.
    pub fn idents_valid(&self) -> bool {
        let outputs = self.outputs();
        match self.split_input() {
            Some((alias, name)) => valid_pkg_idents(Some(alias), name, &outputs),
            None => valid_pkg_idents(None, self.base, &outputs),
        }
    }
}

pub fn extract_locked_url(meta_json: &str) -> Option<String> {
    let v: Value = serde_json::from_str(meta_json).ok()?;
    let base = v
        .get("locked")
        .and_then(|l| l.get("url"))
        .and_then(|u| u.as_str())
        .or_else(|| v.get("url").and_then(|u| u.as_str()))?;
    if let Some(rev) = v.get("locked").and_then(|l| l.get("rev")).and_then(|r| r.as_str()) {
        if let Some(repo) = base.strip_prefix("github:") {
            let (path, query) = repo.split_once('?').map_or((repo, ""), |(p, q)| (p, q));
            let segments: Vec<_> = path.split('/').collect();
            if segments.len() == 3 && segments[2] != rev {
                let suffix = if query.is_empty() { String::new() } else { format!("?{query}") };
                return Some(format!("github:{}/{}/{rev}{suffix}", segments[0], segments[1]));
            }
        }
        if !base.contains(rev) {
            let sep = if base.contains('?') { '&' } else { '?' };
            return Some(format!("{base}{sep}rev={rev}"));
        }
    }
    if let Some(hash) = v.get("locked").and_then(|l| l.get("narHash")).and_then(|h| h.as_str()).filter(|h| !h.is_empty())
        && !base.contains("narHash=") && v.get("locked").and_then(|l| l.get("rev")).and_then(|r| r.as_str()).is_none_or(|r| r.is_empty()) {
            let sep = if base.contains('?') { '&' } else { '?' };
            return Some(format!("{base}{sep}narHash={}", hash.replace('+', "%2B").replace('/', "%2F").replace('=', "%3D")));
        }
    Some(base.to_string())
}

/// Checks that `nix flake metadata --json` output is well-formed and carries an
/// immutable locked reference. Err value is the issue prefix (`invalid` / `unpinned`).
fn validate_locked_metadata(meta_json: &str) -> Result<(), &'static str> {
    let v: Value = serde_json::from_str(meta_json).map_err(|_| "invalid")?;
    let locked = v.get("locked").and_then(Value::as_object).ok_or("invalid")?;
    let non_empty = |k: &str| locked.get(k).and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    if !non_empty("rev") && !non_empty("narHash") {
        return Err("unpinned");
    }
    if !non_empty("url") && !non_empty("path") && !non_empty("type") {
        return Err("invalid");
    }
    if extract_locked_url(meta_json).is_none() { return Err("invalid"); }
    Ok(())
}

fn extract_original_url(meta_json: &str) -> Option<String> {
    let v: Value = serde_json::from_str(meta_json).ok()?;
    v.get("original")
        .and_then(|o| o.get("url"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| extract_locked_url(meta_json))
}

/// Parses `<base_dir>/den.lock` into `alias -> metadata`; a missing file is an empty map.
pub(crate) fn read_lock_map(base_dir: &Path) -> Result<BTreeMap<String, String>, String> {
    let lock_path = base_dir.join("den.lock");
    match fs::read_to_string(&lock_path) {
        Ok(raw) => toml::from_str(&raw).map_err(|e| format!("{}: {e}", lock_path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(format!("{}: {e}", lock_path.display())),
    }
}

/// Locked URL for `alias` recorded in `<root>/.den/den.lock`, if any.
pub fn locked_input_url(root: Option<&Path>, alias: &str) -> Option<String> {
    read_lock_map(&den_dir(root)).ok()?.get(alias).and_then(|m| extract_locked_url(m))
}

pub fn read_cached_profile(merged: &DenManifest, root: Option<&Path>) -> Option<String> {
    let base_dir = den_dir(root);
    let cache_file = base_dir.join(".cache");
    let key = manifest_hash_hex(merged, root);
    let cached = fs::read_to_string(&cache_file).ok()?;
    let (ckey, cpath) = cached.trim().split_once('\t')?;
    if ckey != key || !is_valid_store_path_shape(cpath) {
        return None;
    }
    // The resolved path must still live directly under /nix/store (no symlink escape).
    let real = fs::canonicalize(cpath).ok()?;
    (real.parent() == Some(Path::new("/nix/store"))).then(|| cpath.to_string())
}

/// `/nix/store/<32-char nix base32 hash>-<name>`: exactly one segment, no `..`/`/` in the name.
fn is_valid_store_path_shape(p: &str) -> bool {
    let Some(rest) = p.strip_prefix("/nix/store/") else {
        return false;
    };
    let Some((hash, name)) = rest.split_once('-') else {
        return false;
    };
    hash.len() == 32
        && hash.bytes().all(|b| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&b))
        && !name.is_empty()
        && !name.contains('/')
        && name != "."
        && name != ".."
        && !name.starts_with("../")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
}

/// Renders the Nix attribute expression for one `<input>.<pkg>[@<rev>]` selector.
/// `@rev` / `@daysBehind:` pins are only valid on multiverse inputs; on any other
/// input they are rejected instead of silently installing the tip.
/// Nix helper: use the multiverse `fast` attr when it evaluates, else the slow one.
/// The whole probe sits inside `tryEval`: forcing `f` itself can throw (fast index throws for some entries).
pub(crate) const DEN_FAST_LET: &str =
    "_denFast = f: s: let t = builtins.tryEval (f != null && f.outPath != null); in if t.success && t.value then f else s;";

/// Package selection as nix exprs, one per explicit output (`^dev,pi` -> two, all sharing the `@rev` pin).
/// Omitted outputs and `^*` resolve to a list read from the derivation (`meta.outputsToInstall` / `outputs`), so they
/// return one list expr. The list is read from the eval path: fast fake derivations carry `outputs` but no `meta`.
pub(crate) fn pkg_expr(
    p: &str,
    alias: &str,
    name: &str,
    rev: Option<&str>,
    outputs: &[&str],
    is_mv: bool,
) -> Result<Vec<String>, String> {
    check_spec(p)?;
    if !valid_pkg_idents(Some(alias), name, outputs) {
        return Err(format!("invalid package identifier in '{p}'"));
    }
    if outputs.is_empty() || outputs == ["*"] {
        let base = render_one(p, alias, name, rev, "", is_mv, false)?;
        let names = if outputs.is_empty() { "(d.meta.outputsToInstall or [ \"out\" ])" } else { "d.outputs" };
        return Ok(vec![format!("(let d = {base}; in builtins.map (o: d.${{o}}) {names})")]);
    }
    outputs.iter().map(|o| render_one(p, alias, name, rev, &format!(".{o}"), is_mv, false)).collect()
}

/// Single derivation expr for one package (no output selector). `fast` reads the multiverse fast index via `_denFast`
/// (needs [`DEN_FAST_LET`] in scope); `nix run` needs `fast = false`, since it rejects fast fake derivations.
pub(crate) fn pkg_drv_expr(p: &str, alias: &str, name: &str, rev: Option<&str>, is_mv: bool, fast: bool) -> Result<String, String> {
    check_spec(p)?;
    if !valid_pkg_idents(Some(alias), name, &[]) {
        return Err(format!("invalid package identifier in '{p}'"));
    }
    render_one(p, alias, name, rev, "", is_mv, fast)
}

/// Expression for one output selector `out` (`""` or `.<output>`).
fn render_one(p: &str, alias: &str, name: &str, rev: Option<&str>, out: &str, is_mv: bool, fast: bool) -> Result<String, String> {
    // The fast index holds a plain string (not a set) for many entries, so `fast.<name>.<out>` throws
    // instead of falling back; output selectors therefore always take the slow `at` attrs.
    let fast = fast && out.is_empty();
    if !is_mv {
        if let Some(r) = rev {
            return Err(format!(
                "cannot pin '@{r}' on non-multiverse input '{alias}'; use a multiverse input or pin '{alias}' in [inputs] / den.lock"
            ));
        }
        return Ok(format!("{alias}.{name}{out}"));
    }
    Ok(match rev {
        Some(r) if r.starts_with("daysBehind:") => {
            let rest = r.trim_start_matches("daysBehind:");
            let Some((d, anchor)) = rest.split_once(':') else {
                return Err(format!(
                    "package '{p}': daysBehind requires an explicit anchor date (daysBehind:<days>:<YYYY-MM-DD>)"
                ));
            };
            if d.is_empty() || !d.chars().all(|c| c.is_ascii_digit()) {
                return Err(format!("package '{p}': daysBehind days '{d}' must be a non-negative integer"));
            }
            let escaped_anchor = nix_str_escape(anchor);
            format!("({alias}.daysBehind {escaped_anchor} {d}).{name}{out}")
        }
        Some(r) if !fast => format!("(({alias}.at {}).{name}{out})", nix_str_escape(r)),
        Some(r) => {
            let escaped_r = nix_str_escape(r);
            format!(
                "(_denFast (({alias}.fast.at {escaped_r}).\"{name}\"{out} or null) (({alias}.at {escaped_r}).{name}{out}))"
            )
        }
        None if !fast => format!("({alias}.tip.{name}{out})"),
        None => format!(
            "(_denFast ({alias}.fast.tip.\"{name}\"{out} or null) ({alias}.tip.{name}{out}))"
        ),
    })
}

/// Atomically points `<base_dir>/env` at `store_path`. Refuses to replace a real directory.
pub fn link_env_shortcut(base_dir: &Path, store_path: &str) -> Result<std::path::PathBuf, String> {
    let link = base_dir.join("env");
    if let Ok(md) = link.symlink_metadata()
        && !md.file_type().is_symlink() && md.is_dir() {
            return Err(format!("{} is a directory; refusing to replace it with the env symlink", link.display()));
        }
    fs::create_dir_all(base_dir).map_err(|e| format!("{}: {e}", base_dir.display()))?;
    let tmp = base_dir.join(format!(".env.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    std::os::unix::fs::symlink(store_path, &tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, &link) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {e}", link.display()));
    }
    Ok(link)
}

pub fn build_profile(merged: &DenManifest, root: Option<&Path>) -> Result<Option<String>, String> {
    let base_dir = den_dir(root);
    let den_nix_path = base_dir.join("den.nix");
    let has_den_nix = den_nix_path.exists();
    if merged.packages.is_empty() && !has_den_nix {
        return Ok(None);
    }
    if let Some(cpath) = read_cached_profile(merged, root) {
        link_env_shortcut(&base_dir, &cpath)?;
        return Ok(Some(cpath));
    }

    let locked = read_lock_map(&base_dir)?;

    let mut input_lets = Vec::new();
    for (alias, url) in &merged.inputs {
        if !is_valid_nix_ident(alias) {
            return Err(format!("invalid input alias '{alias}'"));
        }
        let locked_url = locked.get(alias).and_then(|m| extract_locked_url(m));
        let effective_url = locked_url.as_deref().unwrap_or(url.as_str());
        let escaped_url = nix_str_escape(effective_url);
        if is_multiverse_input(alias, effective_url) {
            input_lets.push(format!(
                "  {alias} = (builtins.getFlake {escaped_url}).multiverse.${{builtins.currentSystem}};"
            ));
        } else {
            input_lets.push(format!(
                "  {alias} = {};",
                non_multiverse_binding(&escaped_url)
            ));
        }
    }

    let mut pkg_exprs = Vec::new();
    // Omitted outputs and `^*` yield a Nix list per package; those are spliced with `++` so buildEnv sees flat derivations.
    let mut list_exprs = Vec::new();
    for p in &merged.packages {
        let pkg = PkgRef::parse(p);
        let Some((alias, name)) = pkg.split_input() else {
            return Err(format!("package '{p}' must use '<input>.<pkg>' (e.g. 'nx.{p}')"));
        };
        check_spec(p)?;
        if !pkg.idents_valid() {
            return Err(format!("invalid package identifier in '{p}'"));
        }
        let is_mv = merged.inputs.get(alias).is_some_and(|u| is_multiverse_input(alias, u)) || alias == "mv";
        let exprs = pkg_expr(p, alias, name, pkg.rev, &pkg.outputs(), is_mv)?;
        let is_list = pkg.outputs().is_empty() || pkg.all_outputs();
        if is_list { list_exprs.extend(exprs) } else { pkg_exprs.extend(exprs) }
    }

    let pkg_list = pkg_exprs.join(" ");
    let spliced: String = list_exprs.iter().map(|e| format!(" ++ {e}")).collect();
    let let_block = if input_lets.is_empty() {
        String::new()
    } else {
        format!("let\n{}\nin ", input_lets.join("\n"))
    };
    let nix_extra = if has_den_nix {
        format!(
            " ++ (import {} {{ inherit pkgs; }})",
            nix_str_escape(&den_nix_path.to_string_lossy())
        )
    } else {
        String::new()
    };

    let base_pkgs = format!("{}with pkgs; ", nixpkgs_prelude(&locked));

    let expr = format!(
        "{base_pkgs}{let_block}buildEnv {{ name = \"den-env\"; paths = [ {pkg_list} ]{spliced}{nix_extra}; }}"
    );

    fs::create_dir_all(&base_dir).map_err(|e| format!("{}: {e}", base_dir.display()))?;
    let gc_root = base_dir.join(".gc-root");
    let mut cmd = Command::new("nix");
    cmd.args(["build", "--impure", "--out-link"]);
    cmd.arg(&gc_root);
    cmd.args(["--print-out-paths", "--expr", &expr]);
    apply_nix_options(&mut cmd, merged);
    let done = Arc::new(AtomicBool::new(false));
    let show_spinner = std::io::IsTerminal::is_terminal(&std::io::stderr()) && !is_agent_or_ci();
    let spinner_handle = if show_spinner {
        let done_flag = Arc::clone(&done);
        let count = merged.packages.len();
        Some(thread::spawn(move || {
            let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let start = Instant::now();
            let mut idx = 0usize;
            while !done_flag.load(Ordering::Relaxed) {
                eprint!(
                    "\r{} den: building {} packages ({})...",
                    frames[idx % frames.len()],
                    count,
                    format_duration(start.elapsed())
                );
                idx += 1;
                thread::sleep(Duration::from_millis(100));
            }
            eprint!("\r\x1b[2K");
            let _ = std::io::Write::flush(&mut std::io::stderr());
        }))
    } else {
        None
    };

    let out = cmd.output().map_err(|e| format!("failed to run nix: {e}"));
    done.store(true, Ordering::Relaxed);
    if let Some(h) = spinner_handle {
        let _ = h.join();
    }
    let out = out?;
    if out.status.success() {
        let store_path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let key = manifest_hash_hex(merged, root);
        let cache_file = base_dir.join(".cache");
        rhizome::jsonl::atomic_write(&cache_file, format!("{key}\t{store_path}\n").as_bytes())
            .map_err(|e| format!("{}: {e}", cache_file.display()))?;
        let _ = fs::remove_file(base_dir.join("build.log"));
        link_env_shortcut(&base_dir, &store_path)?;
        Ok(Some(store_path))
    } else {
        Err(write_build_log_and_format_error(&base_dir, &out.stderr))
    }
}

/// Runs `f` holding an exclusive `flock` on the `.den` directory. Every `build.lock` mutation goes
/// through here, so stale-lock reclaim, acquisition and hand-off cannot interleave across processes.
fn with_build_guard<T>(base_dir: &Path, f: impl FnOnce() -> T) -> Result<T, String> {
    fs::create_dir_all(base_dir).map_err(|e| format!("{}: {e}", base_dir.display()))?;
    let guard = fs::File::open(base_dir).map_err(|e| format!("{}: {e}", base_dir.display()))?;
    guard.lock().map_err(|e| format!("flock {}: {e}", base_dir.display()))?;
    let out = f();
    let _ = guard.unlock();
    Ok(out)
}

fn lock_holder_pid(lock_path: &Path) -> Option<String> {
    fs::read_to_string(lock_path).ok().map(|s| s.trim().to_string())
}

/// Takes `.den/build.lock` for this process. A lock whose recorded pid is dead (or unreadable) is
/// reclaimed; a live holder makes this return `None`.
pub fn try_acquire_build_lock(root: Option<&Path>) -> Option<std::path::PathBuf> {
    let base_dir = den_dir(root);
    let lock_path = base_dir.join("build.lock");
    match with_build_guard(&base_dir, || {
        if let Some(pid) = lock_holder_pid(&lock_path) {
            if crate::shell::is_pid_alive(&pid) {
                return Ok(None);
            }
            fs::remove_file(&lock_path).map_err(|e| format!("{}: {e}", lock_path.display()))?;
        }
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .map_err(|e| format!("{}: {e}", lock_path.display()))?;
        use std::io::Write;
        write!(f, "{}", std::process::id()).map_err(|e| format!("{}: {e}", lock_path.display()))?;
        Ok(Some(lock_path.clone()))
    }) {
        Ok(Ok(res)) => res,
        Ok(Err(e)) | Err(e) => {
            eprintln!("den: build lock error: {e}");
            None
        }
    }
}

/// Gives the lock this process holds to the background `child`. A child that already exited (fast
/// failure) just releases the lock instead of leaving its dead pid behind.
pub fn hand_off_build_lock(root: Option<&Path>, child_pid: u32) {
    let base_dir = den_dir(root);
    let lock_path = base_dir.join("build.lock");
    let me = std::process::id().to_string();
    with_build_guard(&base_dir, || {
        if lock_holder_pid(&lock_path).as_deref() != Some(me.as_str()) {
            return;
        }
        let child = child_pid.to_string();
        if !crate::shell::is_pid_alive(&child) {
            let _ = fs::remove_file(&lock_path);
            return;
        }
        let _ = rhizome::jsonl::atomic_write(&lock_path, child.as_bytes());
    });
}

/// Removes `.den/build.lock` if this process owns it.
pub fn release_build_lock(root: Option<&Path>) {
    let base_dir = den_dir(root);
    let lock_path = base_dir.join("build.lock");
    with_build_guard(&base_dir, || {
        if lock_holder_pid(&lock_path).as_deref() == Some(std::process::id().to_string().as_str()) {
            let _ = fs::remove_file(&lock_path);
        }
    });
}

/// Writes den.lock. `update` re-resolves every input and nixpkgs; otherwise existing entries whose
/// recorded `url:<alias>` matches the manifest and whose metadata validates are kept as-is.
pub fn lock_inputs(merged: &DenManifest, root: Option<&Path>, update: bool) -> Result<(std::path::PathBuf, usize), String> {
    let repo_layer = if let Some(r) = root.filter(|r| crate::manifest::manifest_for_root(r).exists()) {
        Some(crate::manifest::merged_manifest_strict(false, true, Some(r))?.1)
    } else { None };
    let merged = repo_layer.as_ref().unwrap_or(merged);
    let base_dir = den_dir(root);
    let previous: BTreeMap<String, String> = if update {
        BTreeMap::new()
    } else {
        read_lock_map(&base_dir).unwrap_or_default()
    };
    let mut locked = BTreeMap::new();
    for (alias, url) in &merged.inputs {
        if let Some(meta) = previous.get(alias)
            && previous.get(&format!("url:{alias}")) == Some(url) && validate_locked_metadata(meta).is_ok() {
                locked.insert(alias.clone(), meta.clone());
                locked.insert(format!("url:{alias}"), url.clone());
                continue;
            }
        let out = Command::new("nix")
            .args(["flake", "metadata", "--json", "--", url])
            .output()
            .map_err(|e| format!("failed to run nix for '{alias}': {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "lock failed for '{alias}' ({url}): {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let metadata = String::from_utf8_lossy(&out.stdout).trim().to_string();
        validate_locked_metadata(&metadata).map_err(|e| format!("lock failed for '{alias}': {e} metadata"))?;
        locked.insert(alias.clone(), metadata);
        locked.insert(format!("url:{alias}"), url.clone());
    }
    if let Some(meta) = previous.get("nixpkgs").filter(|m| validate_locked_metadata(m).is_ok()) {
        locked.entry("nixpkgs".to_string()).or_insert_with(|| meta.clone());
    }
    if !locked.contains_key("nixpkgs") {
        let out = Command::new("nix")
            .args(["flake", "metadata", "--json", "--", "nixpkgs"])
            .output().map_err(|e| format!("lock failed for 'nixpkgs': {e}"))?;
        if !out.status.success() {
            return Err(format!("lock failed for 'nixpkgs': {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        let metadata = String::from_utf8_lossy(&out.stdout).trim().to_string();
        validate_locked_metadata(&metadata).map_err(|e| format!("lock failed for 'nixpkgs': {e} metadata"))?;
        locked.insert("nixpkgs".to_string(), metadata);
    }
    locked.insert(
        "packages_hash".to_string(),
        crate::shell::stable_hash_hex(merged.packages.join("\n").as_bytes()),
    );
    for (alias, url) in &merged.envs {
        let hub_dir = crate::hub::checkout_hub(url, true)
            .map_err(|e| format!("lock failed for hub '{alias}' ({url}): {e}"))?;
        let rev = hub_rev(&hub_dir).map_err(|e| format!("lock failed for hub '{alias}' ({url}): {e}"))?;
        locked.insert(format!("env:{alias}"), rev);
        locked.insert(format!("env_url:{alias}"), url.clone());
    }
    fs::create_dir_all(&base_dir).map_err(|e| format!("{}: {e}", base_dir.display()))?;
    let lock_path = base_dir.join("den.lock");
    let lock_toml = toml::to_string_pretty(&locked).map_err(|e| e.to_string())?;
    rhizome::jsonl::atomic_write(&lock_path, lock_toml.as_bytes())
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    Ok((lock_path, locked.len()))
}

/// Revision recorded for a hub checkout: git HEAD, or the marker `local` for a plain local directory.
fn hub_rev(hub_dir: &Path) -> Result<String, String> {
    if hub_dir.join(".git").exists() {
        hub_head(hub_dir)
    } else {
        Ok(LOCAL_HUB_REV.to_string())
    }
}

const LOCAL_HUB_REV: &str = "local";

fn env_checkout(url: &str, fetch: bool) -> Result<std::path::PathBuf, String> {
    if fetch {
        crate::hub::checkout_hub(url, false)
    } else {
        crate::hub::cached_hub_dir(url).ok_or_else(|| format!("hub {url} is not cached"))
    }
}

/// `git rev-parse HEAD` of a hub checkout.
fn hub_head(hub_dir: &Path) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(hub_dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|e| format!("failed to run git in {}: {e}", hub_dir.display()))?;
    if !out.status.success() {
        return Err(format!(
            "{} is not a git checkout: {}",
            hub_dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Verifies den.lock against the manifest. `fetch` allows cloning an uncached remote hub to check its rev;
/// without it an uncached hub is reported as `unavailable:env:<alias>` and nothing is cloned.
pub fn check_lock(merged: &DenManifest, root: Option<&Path>, fetch: bool) -> Result<Vec<String>, String> {
    let repo_layer = if let Some(r) = root.filter(|r| crate::manifest::manifest_for_root(r).exists()) {
        Some(if fetch { crate::manifest::merged_manifest_strict(false, true, Some(r))? } else { crate::manifest::merged_manifest_no_fetch(false, true, Some(r))? }.1)
    } else { None };
    let merged = repo_layer.as_ref().unwrap_or(merged);
    let lock_path = den_dir(root).join("den.lock");
    if !lock_path.exists() {
        return Err(format!("{} not found; run 'den input lock'", lock_path.display()));
    }
    let locked = read_lock_map(&den_dir(root))?;
    let mut issues: Vec<String> = merged
        .inputs
        .keys()
        .filter(|k| !locked.contains_key(*k))
        .map(|k| format!("missing:{k}"))
        .collect();
    for (alias, url) in &merged.inputs {
        if let Some(meta) = locked.get(alias)
            && let Err(why) = validate_locked_metadata(meta) {
                issues.push(format!("{why}:{alias}"));
            }
        // Compare against the manifest URL recorded at lock time; only legacy locks
        // without `url:<alias>` fall back to the flake metadata's original URL.
        let recorded = locked
            .get(&format!("url:{alias}"))
            .cloned()
            .or_else(|| locked.get(alias).and_then(|meta| extract_original_url(meta)));
        if let Some(locked_url) = recorded
            && &locked_url != url {
                issues.push(format!("drift:{alias}"));
            }
    }
    for k in locked.keys() {
        if let Some(alias) = k.strip_prefix("env:").or_else(|| k.strip_prefix("env_url:")) {
            if !merged.envs.contains_key(alias) {
                issues.push(format!("stale:{k}"));
            }
            continue;
        }
        if k != "nixpkgs"
            && k != "packages_hash"
            && !k.starts_with("url:")
            && !merged.inputs.contains_key(k)
        {
            issues.push(format!("stale:{k}"));
        }
    }
    match locked.get("packages_hash") {
        Some(saved_pkg_hash) => {
            let cur_pkg_hash = crate::shell::stable_hash_hex(merged.packages.join("\n").as_bytes());
            if saved_pkg_hash != &cur_pkg_hash {
                issues.push("drift:packages".to_string());
            }
        }
        None => issues.push("missing:packages_hash".to_string()),
    }
    for (alias, url) in &merged.envs {
        match locked.get(&format!("env_url:{alias}")) {
            Some(locked_url) if locked_url != url => issues.push(format!("drift:env:{alias}")),
            Some(_) => {}
            None => issues.push(format!("missing:env_url:{alias}")),
        }
        match locked.get(&format!("env:{alias}")) {
            None => issues.push(format!("missing:env:{alias}")),
            Some(locked_rev) => match env_checkout(url, fetch).and_then(|d| hub_rev(&d)) {
                Ok(head) if &head == locked_rev => {}
                Ok(_) => issues.push(format!("drift:env-rev:{alias}")),
                Err(_) => issues.push(format!("unavailable:env:{alias}")),
            },
        }
    }
    match locked.get("nixpkgs") {
        None => issues.push("missing:nixpkgs".to_string()),
        Some(meta) => {
            if let Err(why) = validate_locked_metadata(meta) {
                issues.push(format!("{why}:nixpkgs"));
            }
        }
    }
    Ok(issues)
}

/// Attrset of packages for a non-multiverse flake: `legacyPackages`, `packages`, else `packages` merged with `nixpkgs` (mkFake) outputs.
pub fn non_multiverse_binding(escaped_url: &str) -> String {
    format!(
        "(let f = builtins.getFlake {escaped_url}; in if f ? legacyPackages.${{builtins.currentSystem}} then f.legacyPackages.${{builtins.currentSystem}} else (f.packages.${{builtins.currentSystem}} or {{}}) // (f.nixpkgs.${{builtins.currentSystem}} or {{}}))"
    )
}

/// Single package from a non-multiverse flake, with `.original` preferred for `nixpkgs.<system>` mkFake entries.
/// `output` is one output name; mkFake exposes each output as `<pkg>.<output>`.
pub fn non_multiverse_pkg_expr(escaped_url: &str, name: &str, output: Option<&str>) -> String {
    let out = output.map(|o| format!(".{o}")).unwrap_or_default();
    format!(
        "let f = builtins.getFlake {escaped_url}; s = builtins.currentSystem; in f.legacyPackages.${{s}}.{name}{out} or f.packages.${{s}}.{name}{out} or (f.nixpkgs.${{s}}.{name}.original or f.nixpkgs.${{s}}.{name}){out}"
    )
}

/// `let pkgs = ...; in ` prelude: the locked nixpkgs when pinned in den.lock, else `<nixpkgs>`.
fn nixpkgs_prelude(locked: &BTreeMap<String, String>) -> String {
    if let Some(np_url) = locked.get("nixpkgs").and_then(|m| extract_locked_url(m)) {
        format!(
            "let pkgs = (builtins.getFlake {}).legacyPackages.${{builtins.currentSystem}}; in ",
            nix_str_escape(&np_url)
        )
    } else {
        "let pkgs = import <nixpkgs> {}; in ".to_string()
    }
}

/// Applies `[options]` env vars and `[cache]` substituters to a `nix build` command.
fn apply_nix_options(cmd: &mut Command, merged: &DenManifest) {
    if merged.options.allow_unfree {
        cmd.env("NIXPKGS_ALLOW_UNFREE", "1");
    }
    if merged.options.allow_broken {
        cmd.env("NIXPKGS_ALLOW_BROKEN", "1");
    }
    if merged.options.allow_insecure {
        cmd.env("NIXPKGS_ALLOW_INSECURE", "1");
    }
    let mut subs = merged.cache.substituters.clone();
    for c in &merged.cache.cachix {
        subs.push(format!("https://{c}.cachix.org"));
    }
    if !subs.is_empty() {
        cmd.args(["--option", "extra-substituters", &subs.join(" ")]);
    }
    if !merged.cache.trusted_public_keys.is_empty() {
        cmd.args([
            "--option",
            "extra-trusted-public-keys",
            &merged.cache.trusted_public_keys.join(" "),
        ]);
    }
}

/// Splits `name[:tag]`; a trailing `:segment` containing `/` is a registry port, not a tag.
pub fn parse_image_ref(image: &str) -> Result<(String, String), String> {
    let (name, tag) = match image.rsplit_once(':') {
        Some((n, t)) if !t.is_empty() && !t.contains('/') => (n, t),
        _ => (image, "latest"),
    };
    if name.is_empty() || name.chars().any(|c| c.is_whitespace() || c == '"') {
        return Err(format!("invalid image name '{image}'"));
    }
    if !tag.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')) {
        return Err(format!("invalid image tag '{tag}'"));
    }
    Ok((name.to_string(), tag.to_string()))
}

/// Nix expression for a streamLayeredImage whose only content is the built profile `store_path`.
/// Deliberately sets no host env (no DEN_HOST, no build_env()).
pub fn container_expr(prelude: &str, store_path: &str, name: &str, tag: &str) -> String {
    format!(
        "{prelude}pkgs.dockerTools.streamLayeredImage {{ name = {}; tag = {}; contents = [ (builtins.storePath {}) ]; config.Env = [ \"PATH=/bin\" ]; }}",
        nix_str_escape(name),
        nix_str_escape(tag),
        nix_str_escape(store_path),
    )
}

/// Builds the profile, then a streamLayeredImage script for it. Returns `(stream_script_path)`.
pub fn containerize(merged: &DenManifest, root: Option<&Path>, image: &str) -> Result<String, String> {
    let (name, tag) = parse_image_ref(image)?;
    let store_path = match build_profile(merged, root)? {
        Some(sp) => sp,
        None => return Err("empty profile (no packages or den.nix)".to_string()),
    };
    let locked = read_lock_map(&den_dir(root))?;
    let expr = container_expr(&nixpkgs_prelude(&locked), &store_path, &name, &tag);
    let mut cmd = Command::new("nix");
    cmd.args(["build", "--impure", "--no-link", "--print-out-paths", "--expr", &expr]);
    apply_nix_options(&mut cmd, merged);
    let out = cmd.output().map_err(|e| format!("failed to run nix: {e}"))?;
    let base_dir = den_dir(root);
    if !out.status.success() {
        return Err(write_build_log_and_format_error(&base_dir, &out.stderr));
    }
    let _ = fs::remove_file(base_dir.join("build.log"));
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Pipes `stream_script`'s tarball into `docker load`, or `podman load` when docker is absent.
/// Returns the loader used.
pub fn load_image(stream_script: &str) -> Result<&'static str, String> {
    let loader = if Command::new("docker").arg("--version").output().is_ok() {
        "docker"
    } else {
        "podman"
    };
    let mut stream = Command::new(stream_script)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("{stream_script}: {e}"))?;
    let pipe = stream.stdout.take().ok_or("stream script has no stdout")?;
    let load = Command::new(loader)
        .arg("load")
        .stdin(pipe)
        .status()
        .map_err(|e| format!("failed to run {loader} load: {e}"))?;
    let stream_status = stream.wait().map_err(|e| format!("stream script: {e}"))?;
    if !stream_status.success() {
        return Err("stream script failed".to_string());
    }
    if !load.success() {
        return Err(format!("{loader} load failed"));
    }
    Ok(loader)
}

fn write_build_log_and_format_error(base_dir: &Path, stderr: &[u8]) -> String {
    let _ = fs::create_dir_all(base_dir);
    let log_path = base_dir.join("build.log");
    let log_hint = if fs::write(&log_path, stderr).is_ok() {
        Some(log_path)
    } else {
        None
    };
    let err = String::from_utf8_lossy(stderr);
    format_nix_build_error(&err, log_hint.as_deref())
}

/// Formats a concise `nix build failed:` error message from Nix's stderr,
/// extracting the root `error:` line and pointing to `log_path` when available.
pub fn format_nix_build_error(stderr: &str, log_path: Option<&Path>) -> String {
    let trimmed = stderr.trim();
    let hint = log_path
        .map(|p| format!("\nsee '{}' for full nix output", p.display()))
        .unwrap_or_default();

    if trimmed.is_empty() {
        return format!("nix build failed (no output){hint}");
    }

    let lines: Vec<&str> = trimmed.lines().collect();
    let mut root_idx: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("error:")
            && !rest.trim().is_empty()
        {
            root_idx = Some(i);
        }
    }

    let summary = if let Some(idx) = root_idx {
        let root_line = lines[idx].trim();
        if let Some(next) = lines.get(idx + 1).map(|l| l.trim()) {
            if next.starts_with("at ") && next.len() <= 120 {
                format!("{root_line}\n{next}")
            } else {
                root_line.to_string()
            }
        } else {
            root_line.to_string()
        }
    } else {
        let tail: Vec<String> = lines
            .iter()
            .rev()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|l| {
                if l.chars().count() > 200 {
                    format!("{}...", l.chars().take(200).collect::<String>())
                } else {
                    l.to_string()
                }
            })
            .collect();
        tail.join("\n")
    };

    format!("nix build failed:\n{summary}{hint}")
}

#[cfg(test)]
mod container_tests {
    use super::*;

    #[test]
    fn parse_image_ref_splits_tag_and_defaults_latest() {
        assert_eq!(parse_image_ref("app:1.2").unwrap(), ("app".into(), "1.2".into()));
        assert_eq!(parse_image_ref("app").unwrap(), ("app".into(), "latest".into()));
        assert_eq!(
            parse_image_ref("reg.io:5000/app").unwrap(),
            ("reg.io:5000/app".into(), "latest".into())
        );
        assert_eq!(
            parse_image_ref("reg.io:5000/app:v2").unwrap(),
            ("reg.io:5000/app".into(), "v2".into())
        );
        assert!(parse_image_ref("").is_err());
        assert!(parse_image_ref("a b:tag").is_err());
        assert!(parse_image_ref("app:bad tag").is_err());
    }

    #[test]
    fn container_expr_uses_only_profile_and_pure_path_env() {
        let expr = container_expr(
            "let pkgs = import <nixpkgs> {}; in ",
            "/nix/store/abc-den-env",
            "app",
            "v1",
        );
        assert!(expr.contains("pkgs.dockerTools.streamLayeredImage"));
        assert!(expr.contains("name = \"app\";"));
        assert!(expr.contains("tag = \"v1\";"));
        assert!(expr.contains("contents = [ (builtins.storePath \"/nix/store/abc-den-env\") ];"));
        assert!(expr.contains("config.Env = [ \"PATH=/bin\" ];"));
        assert!(!expr.contains("DEN_HOST"));
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    /// Creates a git-backed hub under `base` and returns `(hub_dir, HEAD rev)`.
    fn make_hub(base: &Path) -> (std::path::PathBuf, String) {
        let hub = base.join("hub");
        fs::create_dir_all(&hub).unwrap();
        for args in [
            &["init", "-q"][..],
            &["-c", "user.name=den-test", "-c", "user.email=den-test@example.invalid", "commit", "-q", "--allow-empty", "-m", "init"],
        ] {
            let st = Command::new("git").arg("-C").arg(&hub).args(args).status().unwrap();
            assert!(st.success(), "git {args:?} failed");
        }
        let head = hub_head(&hub).unwrap();
        (hub, head)
    }

    const GITHUB_META: &str = r#"{"original":{"type":"indirect","id":"nixpkgs"},"locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"0123456789abcdef0123456789abcdef01234567","narHash":"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=","lastModified":1700000000},"url":"github:NixOS/nixpkgs/0123456789abcdef0123456789abcdef01234567"}"#;
    const INDIRECT_META: &str = r#"{"original":{"type":"indirect","id":"nixpkgs"},"resolved":{"type":"github","owner":"NixOS","repo":"nixpkgs"},"locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"0123456789abcdef0123456789abcdef01234567","narHash":"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="},"originalUrl":"flake:nixpkgs","url":"github:NixOS/nixpkgs/0123456789abcdef0123456789abcdef01234567"}"#;
    const PATH_META: &str = r#"{"original":{"type":"path","path":"/home/u/flake"},"locked":{"type":"path","path":"/home/u/flake","narHash":"sha256-BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB="},"originalUrl":"path:/home/u/flake","url":"path:/home/u/flake?narHash=sha256-BBBB"}"#;
    const UNPINNED_META: &str = r#"{"original":{"type":"github","owner":"NixOS","repo":"nixpkgs"},"locked":{"type":"github","owner":"NixOS","repo":"nixpkgs"}}"#;

    fn input_fixture(_name: &str, alias_meta: &str, lock_extra: &[(&str, &str)], url: &str) -> Vec<String> {
        let tmp = tempfile::tempdir_in(".").unwrap();
        let base = tmp.path();
        let mut merged = DenManifest::default();
        merged.inputs.insert("np".to_string(), url.to_string());
        let root = base.join("repo");
        let mut entries = lock_entries("", "", lock_extra);
        entries.remove("env:site");
        entries.remove("env_url:site");
        entries.insert("np".to_string(), alias_meta.to_string());
        write_lock(&root, entries);
        check_lock(&merged, Some(&root), true).unwrap()
    }

    #[test]
    fn check_lock_no_false_drift_for_indirect_and_path_inputs() {
        // `url:<alias>` is authoritative: indirect `flake:nixpkgs` metadata has no matching original.url.
        let i = input_fixture("indirect", INDIRECT_META, &[("url:np", "flake:nixpkgs")], "flake:nixpkgs");
        assert!(i.is_empty(), "{i:?}");
        let i = input_fixture("github", GITHUB_META, &[("url:np", "github:NixOS/nixpkgs")], "github:NixOS/nixpkgs");
        assert!(i.is_empty(), "{i:?}");
        let i = input_fixture("path", PATH_META, &[("url:np", "path:/home/u/flake")], "path:/home/u/flake");
        assert!(i.is_empty(), "{i:?}");
    }

    #[test]
    fn check_lock_detects_drift_via_recorded_url() {
        let i = input_fixture("drift", GITHUB_META, &[("url:np", "github:NixOS/nixpkgs")], "github:NixOS/nixpkgs/nixos-24.05");
        assert!(i.contains(&"drift:np".to_string()), "{i:?}");
    }

    #[test]
    fn check_lock_legacy_lock_falls_back_to_original_url() {
        let meta = r#"{"original":{"type":"github","url":"github:a/b"},"locked":{"type":"github","rev":"abc1234","url":"github:a/b/abc1234"}}"#;
        assert!(input_fixture("legacy-ok", meta, &[], "github:a/b").is_empty());
        let i = input_fixture("legacy-drift", meta, &[], "github:a/c");
        assert!(i.contains(&"drift:np".to_string()), "{i:?}");
    }

    #[test]
    fn check_lock_rejects_malformed_and_unpinned_metadata() {
        let i = input_fixture("malformed", "not json", &[("url:np", "u")], "u");
        assert!(i.contains(&"invalid:np".to_string()), "{i:?}");
        let i = input_fixture("no-locked", "{}", &[("url:np", "u")], "u");
        assert!(i.contains(&"invalid:np".to_string()), "{i:?}");
        let i = input_fixture("unpinned", UNPINNED_META, &[("url:np", "u")], "u");
        assert!(i.contains(&"unpinned:np".to_string()), "{i:?}");
        let i = input_fixture("bad-nixpkgs", GITHUB_META, &[("url:np", "u"), ("nixpkgs", "{}")], "u");
        assert!(i.contains(&"invalid:nixpkgs".to_string()), "{i:?}");
        let i = input_fixture("unpinned-nixpkgs", GITHUB_META, &[("url:np", "u"), ("nixpkgs", UNPINNED_META)], "u");
        assert!(i.contains(&"unpinned:nixpkgs".to_string()), "{i:?}");
    }

    #[test]
    fn cached_profile_path_validation() {
        let good = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-den-env";
        assert!(is_valid_store_path_shape(good));
        for bad in [
            "/nix/store/../../evil",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-den-env/bin",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-../x",
            "/nix/store/short-name",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyE-name",
            "/etc/passwd",
        ] {
            assert!(!is_valid_store_path_shape(bad), "{bad}");
        }
    }

    #[test]
    fn lock_check_uses_repo_layer_instead_of_personal_base() {
        let tmp = tempfile::tempdir_in(".").unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join(".den")).unwrap();
        fs::write(root.join(".den/den.toml"), "packages = []\n").unwrap();
        let mut entries = BTreeMap::new();
        entries.insert("nixpkgs".to_string(), GITHUB_META.to_string());
        entries.insert("packages_hash".to_string(), crate::shell::stable_hash_hex(b""));
        write_lock(root, entries);
        let mut personal = DenManifest::default();
        personal.packages.push("personal".to_string());
        personal.inputs.insert("personal".to_string(), "github:personal/base".to_string());
        assert_eq!(super::check_lock(&personal, Some(root), false).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn nar_hash_is_carried_into_locked_url() {
        let meta = r#"{"locked":{"url":"https://example.test/archive","narHash":"sha256-a+b/="}}"#;
        assert!(super::validate_locked_metadata(meta).is_ok());
        assert_eq!(super::extract_locked_url(meta).unwrap(), "https://example.test/archive?narHash=sha256-a%2Bb%2F%3D");
        assert!(super::validate_locked_metadata(r#"{"locked":{"type":"github","narHash":"x"}}"#).is_err());
    }

    fn write_lock(root: &Path, entries: BTreeMap<String, String>) {
        fs::create_dir_all(root.join(".den")).unwrap();
        fs::write(root.join(".den/den.lock"), toml::to_string_pretty(&entries).unwrap()).unwrap();
    }

    /// Fixture: one `[envs]` alias `site` pointing at a git hub, and a lock that matches it.
    fn fixture(name: &str) -> (std::path::PathBuf, DenManifest, String, String) {
        let base = std::env::temp_dir().join(format!("den-lock-unit-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (hub, head) = make_hub(&base);
        let hub_url = hub.display().to_string();
        let mut merged = DenManifest::default();
        merged.envs.insert("site".to_string(), hub_url.clone());
        (base, merged, head, hub_url)
    }

    /// A lock matching `head`/`url`, with `extra` keys merged in (overriding on collision).
    fn lock_entries(head: &str, url: &str, extra: &[(&str, &str)]) -> BTreeMap<String, String> {
        let mut m: BTreeMap<String, String> = [
            ("nixpkgs", GITHUB_META),
            ("env:site", head),
            ("env_url:site", url),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        m.insert("packages_hash".to_string(), crate::shell::stable_hash_hex(b""));
        m.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        m
    }

    #[test]
    fn check_lock_clean_env_lock_has_no_issues() {
        let (base, merged, head, url) = fixture("clean");
        let root = base.join("repo");
        write_lock(&root, lock_entries(&head, &url, &[]));
        let issues = check_lock(&merged, Some(&root), true).unwrap();
        assert!(issues.is_empty(), "{issues:?}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn check_lock_catches_env_rev_mismatch() {
        let (base, merged, _head, url) = fixture("rev-mismatch");
        let root = base.join("repo");
        let stale_rev = "0".repeat(40);
        write_lock(&root, lock_entries(&stale_rev, &url, &[]));
        let issues = check_lock(&merged, Some(&root), true).unwrap();
        assert!(issues.contains(&"drift:env-rev:site".to_string()), "{issues:?}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn check_lock_catches_env_url_drift() {
        let (base, merged, head, _url) = fixture("url-drift");
        let root = base.join("repo");
        write_lock(&root, lock_entries(&head, "/some/other/hub", &[]));
        let issues = check_lock(&merged, Some(&root), true).unwrap();
        assert!(issues.contains(&"drift:env:site".to_string()), "{issues:?}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn check_lock_flags_missing_env_url_from_older_lock() {
        let (base, merged, head, url) = fixture("missing-env-url");
        let root = base.join("repo");
        let mut entries = lock_entries(&head, &url, &[]);
        entries.remove("env_url:site");
        write_lock(&root, entries);
        let issues = check_lock(&merged, Some(&root), true).unwrap();
        assert!(issues.contains(&"missing:env_url:site".to_string()), "{issues:?}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn check_lock_flags_orphaned_env_keys_as_stale() {
        let (base, merged, head, url) = fixture("orphan");
        let root = base.join("repo");
        write_lock(
            &root,
            lock_entries(&head, &url, &[("env:gone", &head), ("env_url:gone", "/old/hub")]),
        );
        let issues = check_lock(&merged, Some(&root), true).unwrap();
        assert!(issues.contains(&"stale:env:gone".to_string()), "{issues:?}");
        assert!(issues.contains(&"stale:env_url:gone".to_string()), "{issues:?}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn check_lock_accepts_local_non_git_hub() {
        let base = std::env::temp_dir().join(format!("den-lock-unit-local-hub-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let hub = base.join("hub");
        fs::create_dir_all(hub.join("shared/.den")).unwrap();
        fs::write(hub.join("shared/.den/den.toml"), "packages = []\n").unwrap();
        let url = hub.display().to_string();
        let mut merged = DenManifest::default();
        merged.envs.insert("site".to_string(), url.clone());
        let root = base.join("repo");
        write_lock(&root, lock_entries(LOCAL_HUB_REV, &url, &[]));
        let issues = check_lock(&merged, Some(&root), true).unwrap();
        assert!(issues.is_empty(), "{issues:?}");
        // The url drift check still applies to local hubs.
        write_lock(&root, lock_entries(LOCAL_HUB_REV, "/elsewhere", &[]));
        let issues = check_lock(&merged, Some(&root), true).unwrap();
        assert!(issues.contains(&"drift:env:site".to_string()), "{issues:?}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn check_lock_without_fetch_does_not_clone_uncached_remote_hub() {
        let base = std::env::temp_dir().join(format!("den-lock-unit-nofetch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("home");
        fs::create_dir_all(&home).unwrap();
        let old_home = std::env::var_os("HOME");
        let _env = crate::manifest::trust_tests::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: serialized with other HOME-mutating tests by ENV_LOCK.
        unsafe { std::env::set_var("HOME", &home) };
        let url = "file:///nonexistent/den-test-hub.git".to_string();
        let mut merged = DenManifest::default();
        merged.envs.insert("site".to_string(), url.clone());
        let root = base.join("repo");
        write_lock(&root, lock_entries("abc1234", &url, &[]));
        let issues = check_lock(&merged, Some(&root), false).unwrap();
        assert!(issues.contains(&"unavailable:env:site".to_string()), "{issues:?}");
        assert!(!home.join(".local").exists(), "uncached hub was cloned without fetch");
        // SAFETY: still holding ENV_LOCK.
        unsafe {
            match old_home {
                Some(h) => std::env::set_var("HOME", h),
                None => std::env::remove_var("HOME"),
            }
        }
        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod pin_tests {
    use super::*;

    #[test]
    fn rejects_invalid_nix_identifiers() {
        for (alias, name, outputs) in [("bad!", "hello", &[][..]), ("nx", "hello.bad!", &[]), ("nx", "hello", &["bad!"])] {
            assert!(pkg_expr("test", alias, name, None, outputs, true).is_err());
        }
    }

    #[test]
    fn locked_url_keeps_existing_ref_and_hash() {
        assert_eq!(extract_locked_url(r#"{"locked":{"url":"github:o/r/main","rev":"abc"}}"#).as_deref(), Some("github:o/r/abc"));
        assert_eq!(extract_locked_url(r#"{"locked":{"url":"https://x?narHash=existing","narHash":"sha256-abc"}}"#).as_deref(), Some("https://x?narHash=existing"));
    }

    #[test]
    fn pins_work_on_multiverse_inputs() {
        assert_eq!(pkg_expr("mv.hello@abc1234", "mv", "hello", Some("abc1234"), &[], true).unwrap()[0], "(let d = ((mv.at \"abc1234\").hello); in builtins.map (o: d.${o}) (d.meta.outputsToInstall or [ \"out\" ]))");
        assert_eq!(
            pkg_expr("mv.hello@daysBehind:3:2026-01-02", "mv", "hello", Some("daysBehind:3:2026-01-02"), &[], true).unwrap()[0],
            "(let d = (mv.daysBehind \"2026-01-02\" 3).hello; in builtins.map (o: d.${o}) (d.meta.outputsToInstall or [ \"out\" ]))"
        );
        assert_eq!(pkg_expr("mv.hello", "mv", "hello", None, &[], true).unwrap()[0], "(let d = (mv.tip.hello); in builtins.map (o: d.${o}) (d.meta.outputsToInstall or [ \"out\" ]))");
    }

    #[test]
    fn pins_rejected_on_non_multiverse_inputs() {
        let rev = pkg_expr("nx.hello@abc1234", "nx", "hello", Some("abc1234"), &[], false).unwrap_err();
        assert_eq!(
            rev,
            "cannot pin '@abc1234' on non-multiverse input 'nx'; use a multiverse input or pin 'nx' in [inputs] / den.lock"
        );
        let days = pkg_expr("nx.hello@daysBehind:3:2026-01-02", "nx", "hello", Some("daysBehind:3:2026-01-02"), &[], false)
            .unwrap_err();
        assert!(days.contains("cannot pin '@daysBehind:3:2026-01-02' on non-multiverse input 'nx'"));
        assert_eq!(pkg_expr("nx.hello", "nx", "hello", None, &[], false).unwrap()[0], "(let d = nx.hello; in builtins.map (o: d.${o}) (d.meta.outputsToInstall or [ \"out\" ]))");
    }

    #[test]
    fn multiverse_tip_and_rev_emit_fast_with_fallback_and_output() {
        assert_eq!(
            pkg_expr("nx.jetbrains.idea", "nx", "jetbrains.idea", None, &[], true).unwrap()[0],
            "(let d = (nx.tip.jetbrains.idea); in builtins.map (o: d.${o}) (d.meta.outputsToInstall or [ \"out\" ]))"
        );
        assert_eq!(
            pkg_expr("nx.jetbrains.idea@abc", "nx", "jetbrains.idea", Some("abc"), &[], true).unwrap()[0],
            "(let d = ((nx.at \"abc\").jetbrains.idea); in builtins.map (o: d.${o}) (d.meta.outputsToInstall or [ \"out\" ]))"
        );
        assert_eq!(pkg_expr("nx.hello^dev", "nx", "hello", None, &["dev"], true).unwrap()[0], "(nx.tip.hello.dev)");
        assert_eq!(pkg_expr("nx.hello@abc^dev", "nx", "hello", Some("abc"), &["dev"], true).unwrap()[0], "((nx.at \"abc\").hello.dev)");
    }

    #[test]
    fn days_behind_stays_slow_and_output_applies() {
        let e = pkg_expr("nx.hello@daysBehind:3:2026-01-02^dev", "nx", "hello", Some("daysBehind:3:2026-01-02"), &["dev"], true)
            .unwrap()
            .remove(0);
        assert_eq!(e, "(nx.daysBehind \"2026-01-02\" 3).hello.dev");
        assert!(!e.contains("fast"));
    }

    #[test]
    fn non_multiverse_applies_output() {
        assert_eq!(pkg_expr("nx.hello^dev", "nx", "hello", None, &["dev"], false).unwrap()[0], "nx.hello.dev");
    }

    #[test]
    fn non_multiverse_binding_falls_back_to_nixpkgs_attr() {
        let b = non_multiverse_binding("\"github:x/y\"");
        assert!(b.contains("if f ? legacyPackages.${builtins.currentSystem} then f.legacyPackages.${builtins.currentSystem} else (f.packages.${builtins.currentSystem} or {}) // (f.nixpkgs.${builtins.currentSystem} or {})"));
    }

    #[test]
    fn non_multiverse_pkg_expr_prefers_original() {
        let e = non_multiverse_pkg_expr("\"u\"", "gh-ops", Some("dev"));
        assert!(e.contains("f.nixpkgs.${s}.gh-ops.original or f.nixpkgs.${s}.gh-ops).dev"));
        assert!(e.contains("f.legacyPackages.${s}.gh-ops.dev or f.packages.${s}.gh-ops.dev or"));
    }

    #[test]
    fn build_profile_defines_den_fast_helper() {
        assert!(DEN_FAST_LET.contains("let t = builtins.tryEval (f != null && f.outPath != null); in if t.success && t.value then f else s;"));
    }

    /// Regression: `nx.ventoy` (omitted outputs) hard-failed because `_denFast` forced a throwing fast attr outside tryEval.
    /// Evaluates the real helper with a throwing fast attr; skipped when no `nix` is on PATH.
    #[test]
    fn den_fast_falls_back_when_fast_attr_throws() {
        if Command::new("nix").arg("--version").output().is_err() {
            eprintln!("skipping: nix not on PATH");
            return;
        }
        let expr = format!(
            "let {DEN_FAST_LET} fast = {{ tip = {{ ventoy = throw \"multiverse: fast has no store path for ventoy 1.1.18\"; }}; }}; tip = {{ ventoy = \"slow\"; }}; in _denFast (fast.tip.\"ventoy\" or null) tip.ventoy"
        );
        let out = Command::new("nix")
            .args(["eval", "--raw", "--expr", &expr])
            .output()
            .expect("run nix eval");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "slow");
    }

    #[test]
    fn all_outputs_expands_to_every_output_on_slow_path() {
        let tip = pkg_expr("nx.openssl^*", "nx", "openssl", None, &["*"], true).unwrap();
        assert_eq!(tip, ["(let d = (nx.tip.openssl); in builtins.map (o: d.${o}) d.outputs)"]);
        let at = pkg_expr("nx.openssl@abc^*", "nx", "openssl", Some("abc"), &["*"], true).unwrap();
        assert!(at[0].contains("(nx.at \"abc\")") && !at[0].contains("fast"), "{}", at[0]);
        let nonmv = pkg_expr("rn.gh-ops^*", "rn", "gh-ops", None, &["*"], false).unwrap();
        assert!(nonmv[0].contains("(let d = rn.gh-ops;"), "{}", nonmv[0]);
        assert!(!tip[0].contains(".*"), "{}", tip[0]);
    }

    #[test]
    fn all_outputs_must_stand_alone() {
        assert!(check_spec("nx.hello^*").is_ok());
        assert!(PkgRef::parse("nx.hello^*").all_outputs());
        assert!(!PkgRef::parse("nx.hello^dev").all_outputs());
        let e = check_spec("nx.hello^*,dev").unwrap_err();
        assert!(e.contains("must stand alone"), "{e}");
    }

    #[test]
    fn build_lock_reclaims_dead_holder_and_respects_live_one() {
        let dir = std::env::temp_dir().join(format!("den-buildlock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".den")).unwrap();
        let lock = dir.join(".den/build.lock");
        // Dead holder (pid 0 is never alive) is reclaimed.
        fs::write(&lock, "0").unwrap();
        assert_eq!(try_acquire_build_lock(Some(&dir)), Some(lock.clone()));
        assert_eq!(fs::read_to_string(&lock).unwrap(), std::process::id().to_string());
        // Live holder (this process) blocks a second acquire.
        assert_eq!(try_acquire_build_lock(Some(&dir)), None);
        // Hand-off to a dead child releases instead of recording its pid.
        hand_off_build_lock(Some(&dir), 0);
        assert!(!lock.exists());
        // Release only removes a lock this process owns.
        fs::write(&lock, "0").unwrap();
        release_build_lock(Some(&dir));
        assert!(lock.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn link_env_shortcut_creates_updates_and_refuses_dir() {
        let dir = std::env::temp_dir().join(format!("den-link-env-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let link = link_env_shortcut(&dir, "/nix/store/aaa-den-env").unwrap();
        assert_eq!(link, dir.join("env"));
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("/nix/store/aaa-den-env"));
        link_env_shortcut(&dir, "/nix/store/bbb-den-env").unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("/nix/store/bbb-den-env"));
        assert!(!dir.join(format!(".env.tmp.{}", std::process::id())).exists());
        fs::remove_file(&link).unwrap();
        fs::create_dir(&link).unwrap();
        let err = link_env_shortcut(&dir, "/nix/store/ccc-den-env").unwrap_err();
        assert!(err.contains("directory"), "{err}");
        assert!(link.is_dir() && !link.symlink_metadata().unwrap().file_type().is_symlink());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod error_tests {
    use super::*;

    #[test]
    fn summarizes_attribute_missing_without_stack_trace() {
        let long_paths = format!("5| paths = [ {} ];", "pkgs.foo ".repeat(100));
        let stderr = format!(
            "error:\n\
             \x20      … while calling the 'derivationStrict' builtin\n\
             \x20        at <nix/derivation-internal.nix>:9:12:\n\
             \x20      … while evaluating derivation 'den-env'\n\
             \x20        whose name attribute is located at /nix/store/abc-source/pkgs/stdenv/generic/make-derivation.nix:336:7\n\
             \x20      … from call site\n\
             \x20        at «string»:5:10:\n\
             \x20           {long_paths}\n\
             \x20      error: attribute 'nonexistent_pkg' missing\n\
             \x20      at «string»:5:19:"
        );
        let msg = format_nix_build_error(&stderr, Some(Path::new(".den/build.log")));
        assert!(msg.contains("error: attribute 'nonexistent_pkg' missing"), "{msg}");
        assert!(msg.contains("at «string»:5:19:"), "{msg}");
        assert!(msg.contains("see '.den/build.log' for full nix output"), "{msg}");
        assert!(!msg.contains("derivationStrict"), "{msg}");
        assert!(!msg.contains("paths = ["), "{msg}");
    }

    #[test]
    fn falls_back_to_last_lines_when_no_error_line() {
        let stderr = "line one\nline two\nline three\nline four\n";
        let msg = format_nix_build_error(stderr, None);
        assert!(!msg.contains("line one"), "{msg}");
        assert!(msg.contains("line two\nline three\nline four"), "{msg}");
        assert!(!msg.contains("build.log"), "{msg}");
    }

    #[test]
    fn handles_empty_stderr() {
        let msg = format_nix_build_error("   \n  ", Some(Path::new(".den/build.log")));
        assert_eq!(msg, "nix build failed (no output)\nsee '.den/build.log' for full nix output");
    }

    #[test]
    fn truncates_long_multibyte_lines_safely() {
        let long_utf8 = "é".repeat(250);
        let msg = format_nix_build_error(&long_utf8, None);
        assert!(msg.ends_with("..."), "{msg}");
        assert_eq!(msg.chars().count(), "nix build failed:\n".chars().count() + 203);
    }
}

#[cfg(test)]
mod multi_output_tests {
    use super::*;

    #[test]
    fn pkg_ref_splits_output_list() {
        let p = PkgRef::parse("nx.hello@abc^dev,pi");
        assert_eq!((p.base, p.rev), ("nx.hello", Some("abc")));
        assert_eq!(p.outputs(), ["dev", "pi"]);
        assert!(p.idents_valid());
        assert!(PkgRef::parse("nx.hello").outputs().is_empty());
    }

    #[test]
    fn one_pin_expands_to_one_expr_per_output() {
        let multi = pkg_expr("nx.hello@abc^dev,pi", "nx", "hello", Some("abc"), &["dev", "pi"], true).unwrap();
        let dev = pkg_expr("nx.hello@abc^dev", "nx", "hello", Some("abc"), &["dev"], true).unwrap().remove(0);
        let pi = pkg_expr("nx.hello@abc^pi", "nx", "hello", Some("abc"), &["pi"], true).unwrap().remove(0);
        assert_eq!(multi, [dev, pi]);
        assert_eq!(
            pkg_expr("nx.hello^dev,pi", "nx", "hello", None, &["dev", "pi"], false).unwrap(),
            ["nx.hello.dev", "nx.hello.pi"]
        );
    }

    #[test]
    fn check_spec_accepts_output_lists_and_rejects_bad_ones_clearly() {
        assert!(check_spec("nx.hello").is_ok());
        assert!(check_spec("nx.hello@abc^dev,pi").is_ok());
        for (spec, needle) in [
            ("nx.hello^", "empty output name"),
            ("nx.hello^dev,", "empty output name"),
            ("nx.hello^,pi", "empty output name"),
            ("nx.hello^*,dev", "must stand alone"),
            ("nx.hello^dev,bad!", "invalid output name 'bad!'"),
            ("nx.hello^dev^pi", "invalid output name 'dev^pi'"),
            ("@abc^dev", "empty package name"),
        ] {
            let e = check_spec(spec).unwrap_err();
            assert!(e.contains(needle), "{spec}: {e}");
        }
    }

    #[test]
    fn pkg_expr_rejects_bad_output_before_rendering() {
        let e = pkg_expr("nx.hello^dev,", "nx", "hello", None, &["dev", ""], true).unwrap_err();
        assert!(e.contains("empty output name"), "{e}");
    }

    #[test]
    fn output_selector_never_reads_fast_index() {
        // `fast.<name>.<out>` throws on string fast entries; an output selector must not reach it, even when fast is requested.
        let tip = pkg_expr("nx.openssl^bin,dev", "nx", "openssl", None, &["bin", "dev"], true).unwrap();
        let at = pkg_expr("nx.openssl@abc^bin,dev", "nx", "openssl", Some("abc"), &["bin", "dev"], true).unwrap();
        for e in tip.iter().chain(at.iter()) {
            assert!(!e.contains("fast"), "{e}");
        }
        assert_eq!(tip, ["(nx.tip.openssl.bin)", "(nx.tip.openssl.dev)"]);
        assert_eq!(at, ["((nx.at \"abc\").openssl.bin)", "((nx.at \"abc\").openssl.dev)"]);
        // Omitted outputs read meta.outputsToInstall from the eval path; fast fakes carry no meta.
        let omitted = pkg_expr("nx.openssl", "nx", "openssl", None, &[], true).unwrap();
        assert!(!omitted[0].contains("fast"), "{}", omitted[0]);
        assert!(omitted[0].contains("d.meta.outputsToInstall"), "{}", omitted[0]);
    }
}
