use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use toml_edit::{Array, DocumentMut, Item, Value};

use crate::shell::{is_valid_env_key, is_valid_service_name, stable_hash_hex};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DenOptions {
    #[serde(default)]
    pub allow_unfree: bool,
    #[serde(default)]
    pub allow_broken: bool,
    #[serde(default)]
    pub allow_insecure: bool,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DenCache {
    #[serde(default)]
    pub substituters: Vec<String>,
    #[serde(default)]
    pub cachix: Vec<String>,
    #[serde(default)]
    pub trusted_public_keys: Vec<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DenHooks {
    #[serde(default)]
    pub on_enter: Option<String>,
    #[serde(default)]
    pub on_leave: Option<String>,
}

/// Native per-shell code (aliases, functions, interactive setup), emitted verbatim on activate.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DenProfile {
    pub common: Option<String>,
    pub bash: Option<String>,
    pub zsh: Option<String>,
    pub fish: Option<String>,
    pub nu: Option<String>,
}

impl DenProfile {
    pub fn is_empty(&self) -> bool {
        [&self.common, &self.bash, &self.zsh, &self.fish, &self.nu]
            .iter()
            .all(|f| f.as_deref().is_none_or(str::is_empty))
    }
}

fn stack_snippet(dst: &mut Option<String>, src: Option<String>) {
    let Some(v) = src.filter(|v| !v.is_empty()) else { return };
    *dst = Some(match dst.take().filter(|p| !p.is_empty()) {
        Some(prev) => format!("{prev}\n{v}"),
        None => v,
    });
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DenManifest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub no_default: bool,
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub envs: BTreeMap<String, String>,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub scripts: BTreeMap<String, String>,
    #[serde(default)]
    pub services: BTreeMap<String, String>,
    #[serde(default)]
    pub options: DenOptions,
    #[serde(default)]
    pub cache: DenCache,
    #[serde(default)]
    pub hooks: DenHooks,
    #[serde(default)]
    pub profile: DenProfile,
}

pub fn default_config_path() -> Option<PathBuf> {
    env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/den/config.toml"))
}

pub fn default_manifest_path() -> Option<PathBuf> {
    if let Some(p) = env::var_os("DEN_DEFAULT_MANIFEST") {
        let pb = PathBuf::from(p);
        return Some(if pb.is_dir() { pb.join(".den/den.toml") } else { pb });
    }
    if let Some(cfg_path) = default_config_path()
        && let Ok(raw) = fs::read_to_string(&cfg_path)
            && let Ok(val) = toml::from_str::<toml::Value>(&raw)
                && let Some(def) = val.get("default").and_then(|v| v.as_str()) {
                    let pb = PathBuf::from(def);
                    return Some(if pb.is_dir() { pb.join(".den/den.toml") } else { pb });
                }
    env::var_os("HOME").map(|h| PathBuf::from(h).join(".den/den.toml"))
}

pub fn allow_file_path() -> Option<PathBuf> {
    env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/den/allowed"))
}

pub fn repo_manifest_path() -> Option<PathBuf> {
    let cwd = env::current_dir().ok()?;
    for dir in cwd.ancestors() {
        let p = dir.join(".den/den.toml");
        if p.exists() {
            return Some(p);
        }
    }
    None
}

pub fn named_env_matches(target: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let Some(allow_file) = allow_file_path() else { return found };
    let Ok(content) = fs::read_to_string(allow_file) else { return found };
    for line in content.lines() {
        let path_str = line.split('\t').next().unwrap_or(line).trim();
        if path_str.is_empty() {
            continue;
        }
        let manifest_path = PathBuf::from(path_str);
        if !manifest_path.exists() {
            continue;
        }
        let Some(root) = manifest_path
            .parent()
            .and_then(|d| if d.file_name().and_then(|f| f.to_str()) == Some(".den") { d.parent() } else { Some(d) }) else {
            continue;
        };
        let dir_match = root.file_name().and_then(|n| n.to_str()) == Some(target);
        let name_match = load_manifest_strict(&manifest_path)
            .ok()
            .and_then(|m| m.name)
            .map(|n| n == target)
            .unwrap_or(false);
        if (name_match || dir_match) && !found.iter().any(|f| f == root) {
            found.push(root.to_path_buf());
        }
    }
    found
}

pub fn resolve_named_env(target: &str) -> Option<PathBuf> {
    named_env_matches(target).into_iter().next()
}

/// A bare `-r <name>` must be an existing path or a named allowed env; anything else is a typo.
pub fn validate_repo_arg(repo: Option<&Path>) -> Result<(), String> {
    let Some(r) = repo else {
        return Ok(());
    };
    let s = r.to_string_lossy();
    if r.exists() || s.contains('/') || s.starts_with('.') {
        return Ok(());
    }
    let matches = named_env_matches(&s);
    if matches.len() > 1 {
        let list: Vec<String> = matches.iter().map(|m| m.display().to_string()).collect();
        return Err(format!("--repo '{s}' is ambiguous; matches: {}; pass a path instead", list.join(", ")));
    }
    if !matches.is_empty() {
        return Ok(());
    }
    Err(format!("--repo '{s}' is neither an existing path nor a named den environment (see 'den trust list')"))
}

pub fn resolve_repo_root(use_default: bool, repo: Option<&Path>) -> Option<PathBuf> {
    if use_default {
        return default_manifest_path().and_then(|p| {
            p.parent()
                .and_then(|d| if d.file_name().and_then(|f| f.to_str()) == Some(".den") { d.parent() } else { Some(d) })
                .map(|d| d.to_path_buf())
        });
    }
    if let Some(r) = repo {
        let s = r.to_string_lossy();
        if r.exists() || s.contains('/') || s.starts_with('.') {
            return Some(r.to_path_buf());
        }
        if let Some(found) = resolve_named_env(&s) {
            return Some(found);
        }
        return Some(r.to_path_buf());
    }
    repo_manifest_path().and_then(|p| p.parent()?.parent().map(|d| d.to_path_buf()))
}

/// The manifest actually governing `root`: `<root>/.den/den.toml` when present, else a custom
/// default manifest (`--base`, `DEN_DEFAULT_MANIFEST`, `den env default <path>`) living directly in `root`.
pub fn manifest_for_root(root: &Path) -> PathBuf {
    let standard = root.join(".den/den.toml");
    if !standard.exists()
        && let Some(def) = default_manifest_path() {
            let def_root = def.parent().map(|d| {
                if d.file_name().and_then(|f| f.to_str()) == Some(".den") { d.parent().unwrap_or(d) } else { d }
            });
            if def.is_file() && def_root == Some(root) {
                return def;
            }
        }
    standard
}

pub fn den_dir(root: Option<&Path>) -> PathBuf {
    match root {
        Some(r) => r.join(".den"),
        None => PathBuf::from(".den"),
    }
}

pub fn target_manifest_path(use_default: bool, repo: Option<&Path>) -> Option<PathBuf> {
    if use_default {
        return default_manifest_path();
    }
    resolve_repo_root(false, repo).map(|r| manifest_for_root(&r))
}

pub fn load_manifest_strict(path: &Path) -> Result<DenManifest, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let m: DenManifest = toml::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
    for k in m.env.keys() {
        if !is_valid_env_key(k) {
            return Err(format!("{}: invalid env key '{k}'", path.display()));
        }
    }
    for s in m.services.keys() {
        if !is_valid_service_name(s) {
            return Err(format!("{}: invalid service name '{s}'", path.display()));
        }
    }
    Ok(m)
}

/// Which layer supplied each key in the merged manifest, and every key a later layer overwrote.
/// Origins are `default`, `include:<spec>`, or `repo`.
#[derive(Debug, Default, Clone, Serialize)]
pub struct Provenance {
    /// section -> key -> origin of the winning value. Sections: packages, env, scripts, services, inputs, envs, hooks.
    pub sources: BTreeMap<String, BTreeMap<String, String>>,
    pub overrides: Vec<Override>,
    /// `[profile]` field -> layers that contributed a snippet, in stacking order. Snippets concatenate, so these are never overrides.
    pub profile: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Override {
    pub section: String,
    pub key: String,
    pub from: String,
    pub to: String,
}

impl Provenance {
    fn record(&mut self, section: &str, key: &str, origin: &str, value_changed: bool) {
        let prev = self
            .sources
            .entry(section.to_string())
            .or_default()
            .insert(key.to_string(), origin.to_string());
        if let (Some(from), true) = (prev, value_changed) {
            self.overrides.push(Override {
                section: section.to_string(),
                key: key.to_string(),
                from,
                to: origin.to_string(),
            });
        }
    }

    fn record_profile(&mut self, field: &str, origin: &str, code: &Option<String>) {
        if code.as_deref().is_some_and(|c| !c.is_empty()) {
            self.profile.entry(field.to_string()).or_default().push(origin.to_string());
        }
    }
}

fn merge_map(
    dst: &mut BTreeMap<String, String>,
    src: BTreeMap<String, String>,
    section: &str,
    origin: &str,
    prov: &mut Provenance,
) {
    for (k, v) in src {
        let changed = dst.get(&k).is_some_and(|prev| *prev != v);
        prov.record(section, &k, origin, changed);
        dst.insert(k, v);
    }
}

/// Merges one layer into `dst`, recording which `origin` set each key and any cross-layer overrides.
pub fn merge_layer(dst: &mut DenManifest, src: DenManifest, origin: &str, prov: &mut Provenance) {
    for pkg in &src.packages {
        prov.record("packages", pkg, origin, false);
    }
    merge_map(&mut dst.inputs, src.inputs, "inputs", origin, prov);
    merge_map(&mut dst.envs, src.envs, "envs", origin, prov);
    dst.packages.extend(src.packages);
    merge_map(&mut dst.env, src.env, "env", origin, prov);
    merge_map(&mut dst.scripts, src.scripts, "scripts", origin, prov);
    merge_map(&mut dst.services, src.services, "services", origin, prov);
    dst.cache.substituters.extend(src.cache.substituters);
    dst.cache.cachix.extend(src.cache.cachix);
    dst.cache.trusted_public_keys.extend(src.cache.trusted_public_keys);
    if src.options.allow_unfree {
        dst.options.allow_unfree = true;
    }
    if src.options.allow_broken {
        dst.options.allow_broken = true;
    }
    if src.options.allow_insecure {
        dst.options.allow_insecure = true;
    }
    if let Some(v) = src.hooks.on_enter {
        let changed = dst.hooks.on_enter.as_ref().is_some_and(|prev| *prev != v);
        prov.record("hooks", "on_enter", origin, changed);
        dst.hooks.on_enter = Some(v);
    }
    prov.record_profile("common", origin, &src.profile.common);
    prov.record_profile("bash", origin, &src.profile.bash);
    prov.record_profile("zsh", origin, &src.profile.zsh);
    prov.record_profile("fish", origin, &src.profile.fish);
    prov.record_profile("nu", origin, &src.profile.nu);
    stack_snippet(&mut dst.profile.common, src.profile.common);
    stack_snippet(&mut dst.profile.bash, src.profile.bash);
    stack_snippet(&mut dst.profile.zsh, src.profile.zsh);
    stack_snippet(&mut dst.profile.fish, src.profile.fish);
    stack_snippet(&mut dst.profile.nu, src.profile.nu);
    if let Some(v) = src.hooks.on_leave {
        let changed = dst.hooks.on_leave.as_ref().is_some_and(|prev| *prev != v);
        prov.record("hooks", "on_leave", origin, changed);
        dst.hooks.on_leave = Some(v);
    }
}

pub fn source_label(path: &Path, name: Option<&str>, is_base: bool) -> String {
    if let Some(n) = name
        && !n.is_empty() {
            return n.to_string();
        }
    if is_base {
        return "base".to_string();
    }
    path.parent()
        .and_then(|p| if p.file_name().and_then(|f| f.to_str()) == Some(".den") { p.parent() } else { Some(p) })
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("den")
        .to_string()
}

/// Maps one `include` entry to the manifest file it names. `Ok(None)` only when `fetch` is false and the
/// entry lives in an env hub that is not cached yet; nothing is cloned in that case.
/// `<env-alias>.<name>` (alias declared in `[envs]`) resolves inside that hub; anything else is relative to `base_dir`.
fn resolve_include(
    base_dir: &Path,
    inc: &str,
    envs: &BTreeMap<String, String>,
    fetch: bool,
) -> Result<Option<PathBuf>, String> {
    if inc.starts_with('/') || inc.starts_with('.') || inc.starts_with('~') {
        let raw = match (inc.strip_prefix("~/"), env::var_os("HOME")) {
            (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
            _ => base_dir.join(inc),
        };
        return Ok(Some(if raw.is_dir() { raw.join(".den/den.toml") } else { raw }));
    }
    if let Some((alias, name)) = inc.split_once('.')
        && let Some(hub_url) = envs.get(alias) {
            return crate::hub::resolve_hub_include(name, hub_url, fetch);
        }
    let raw = base_dir.join(inc);
    Ok(Some(if raw.is_dir() { raw.join(".den/den.toml") } else { raw }))
}

#[allow(clippy::too_many_arguments)]
fn load_with_includes(
    path: &Path,
    merged: &mut DenManifest,
    visited: &mut BTreeSet<PathBuf>,
    layers: &mut Vec<(PathBuf, String)>,
    prov: &mut Provenance,
    origin: &str,
    is_base: bool,
    fetch: bool,
) -> Result<(), String> {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(canon) {
        return Ok(());
    }
    let m = load_manifest_strict(path)?;
    let label = source_label(path, m.name.as_deref(), is_base);
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    for inc in &m.include {
        let Some(inc_path) = resolve_include(base_dir, inc, &m.envs, fetch)? else {
            continue;
        };
        if inc_path.exists() {
            let inc_origin = format!("include:{inc}");
            load_with_includes(&inc_path, merged, visited, layers, prov, &inc_origin, false, fetch)?;
        } else {
            return Err(format!("{}: included file '{}' not found", path.display(), inc_path.display()));
        }
    }
    layers.push((path.to_path_buf(), label));
    merge_layer(merged, m, origin, prov);
    Ok(())
}

/// Merged manifest plus the source layers and the provenance/override record for each key.
pub type MergedManifest = (Vec<(PathBuf, String)>, DenManifest, Provenance);

pub fn merged_manifest_strict(
    use_default: bool,
    no_default: bool,
    repo: Option<&Path>,
) -> Result<MergedManifest, String> {
    merged_manifest_with(use_default, no_default, repo, true)
}

/// Like `merged_manifest_strict` but never clones an uncached env hub; includes from it are skipped.
/// Used for untrusted repos, where read-only commands must not fetch manifest-defined URLs.
pub fn merged_manifest_no_fetch(
    use_default: bool,
    no_default: bool,
    repo: Option<&Path>,
) -> Result<MergedManifest, String> {
    merged_manifest_with(use_default, no_default, repo, false)
}

fn merged_manifest_with(
    use_default: bool,
    no_default: bool,
    repo: Option<&Path>,
    fetch: bool,
) -> Result<MergedManifest, String> {
    let mut sources = Vec::new();
    let mut merged = DenManifest::default();
    let mut visited = BTreeSet::new();
    let mut prov = Provenance::default();

    let repo_root = resolve_repo_root(use_default, repo);
    let repo_no_default = if let Some(ref root) = repo_root {
        let rm = manifest_for_root(root);
        if rm.exists() {
            load_manifest_strict(&rm)?.no_default
        } else {
            false
        }
    } else {
        false
    };

    if !no_default && !repo_no_default
        && let Some(def) = default_manifest_path()
            && def.exists() {
                load_with_includes(&def, &mut merged, &mut visited, &mut sources, &mut prov, "default", true, fetch)?;
            }

    if let Some(root) = repo_root {
        let repo_manifest = manifest_for_root(&root);
        if repo_manifest.exists() {
            load_with_includes(&repo_manifest, &mut merged, &mut visited, &mut sources, &mut prov, "repo", false, fetch)?;
        }
    }

    Ok((sources, merged, prov))
}

fn nix_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    fn visit(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
        if !dir.exists() { return Ok(()); }
        for entry in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            let ty = entry.file_type().map_err(|e| e.to_string())?;
            if ty.is_dir() { visit(&path, out)?; }
            else if path.extension().is_some_and(|x| x == "nix") { out.push(path); }
        }
        Ok(())
    }
    let mut files = Vec::new();
    visit(dir, &mut files)?;
    files.sort();
    Ok(files)
}

pub fn manifest_hash_hex(merged: &DenManifest, root: Option<&Path>) -> String {
    let mut buf = String::new();
    buf.push_str(env::consts::OS);
    buf.push('/');
    buf.push_str(env::consts::ARCH);
    buf.push('\n');
    for (k, v) in &merged.inputs {
        buf.push_str("in:");
        buf.push_str(k);
        buf.push('=');
        buf.push_str(v);
        buf.push('\n');
    }
    for p in &merged.packages {
        buf.push_str("pkg:");
        buf.push_str(p);
        buf.push('\n');
    }
    for s in &merged.cache.substituters {
        buf.push_str("sub:");
        buf.push_str(s);
        buf.push('\n');
    }
    for c in &merged.cache.cachix {
        buf.push_str("cachix:");
        buf.push_str(c);
        buf.push('\n');
    }
    for k in &merged.cache.trusted_public_keys {
        buf.push_str("key:");
        buf.push_str(k);
        buf.push('\n');
    }
    buf.push_str(if merged.options.allow_unfree { "unfree:1\n" } else { "unfree:0\n" });
    buf.push_str(if merged.options.allow_broken { "broken:1\n" } else { "broken:0\n" });
    buf.push_str(if merged.options.allow_insecure { "insecure:1\n" } else { "insecure:0\n" });
    let base = den_dir(root);
    if let Ok(lock) = fs::read_to_string(base.join("den.lock")) {
        buf.push_str("lock:");
        buf.push_str(&lock);
    }
    if let Ok(nix) = fs::read_to_string(base.join("den.nix")) {
        buf.push_str("nix:");
        buf.push_str(&nix);
    }
    if let Ok(files) = nix_files(&base) {
        for path in files {
            if path == base.join("den.nix") { continue; }
            buf.push_str(&format!("nix-file:{}:", path.strip_prefix(&base).unwrap_or(&path).display()));
            if let Ok(bytes) = fs::read(&path) { buf.push_str(&stable_hash_hex(&bytes)); }
        }
    }
    stable_hash_hex(buf.as_bytes())
}

pub fn build_env(
    merged: &DenManifest,
    host: &str,
    store_path: Option<&str>,
    den_dir: Option<&Path>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in &merged.env {
        out.insert(k.clone(), v.clone());
    }
    out.insert("DEN_HOST".to_string(), host.to_string());
    if let Some(sp) = store_path {
        let cur_path = env::var("PATH").unwrap_or_default();
        // Prefer the stable `<den_dir>/env/bin` shortcut; fall back to the raw store path.
        let bin_dir = match den_dir {
            Some(d) if d.join("env").exists() => format!("{}/env/bin", d.display()),
            _ => format!("{sp}/bin"),
        };
        if cur_path.is_empty() {
            out.insert("PATH".to_string(), bin_dir.clone());
            out.insert("DEN_PATH_ADDED".to_string(), bin_dir);
        } else if !cur_path.split(':').any(|p| p == bin_dir) {
            out.insert("PATH".to_string(), format!("{bin_dir}:{cur_path}"));
            out.insert("DEN_PATH_ADDED".to_string(), bin_dir);
        }
    }
    out
}

#[cfg(test)]
mod path_added_tests {
    use super::*;

    #[test]
    fn profile_parses_rejects_unknown_and_stacks() {
        let p: DenManifest = toml::from_str("[profile]\ncommon = \"a\"\nnu = \"n\"\n").unwrap();
        assert_eq!(p.profile.common.as_deref(), Some("a"));
        assert!(toml::from_str::<DenManifest>("[profile]\nxonsh = \"a\"\n").is_err());
        assert!(DenProfile::default().is_empty());
        let mut dst: DenManifest = toml::from_str("[profile]\nbash = \"base\"\nfish = \"f\"\n").unwrap();
        let src: DenManifest = toml::from_str("[profile]\nbash = \"repo\"\nzsh = \"z\"\n").unwrap();
        merge_layer(&mut dst, src, "repo", &mut Provenance::default());
        assert_eq!(dst.profile.bash.as_deref(), Some("base\nrepo"));
        assert_eq!(dst.profile.zsh.as_deref(), Some("z"));
        assert_eq!(dst.profile.fish.as_deref(), Some("f"));
    }

    #[test]
    fn build_env_records_added_path_entry() {
        let m = DenManifest::default();
        let env = build_env(&m, "127.0.0.1", Some("/nix/store/x-env"), None);
        assert_eq!(env.get("DEN_PATH_ADDED").map(String::as_str), Some("/nix/store/x-env/bin"));
        assert!(env["PATH"].starts_with("/nix/store/x-env/bin"));
        assert!(!build_env(&m, "127.0.0.1", None, None).contains_key("DEN_PATH_ADDED"));
    }

    #[test]
    fn build_env_prefers_den_dir_env_shortcut() {
        let m = DenManifest::default();
        let tmp = tempfile::tempdir_in(".").unwrap();
        let dir = tmp.path().to_path_buf();
        fs::create_dir_all(dir.join("env/bin")).unwrap();
        let env = build_env(&m, "h", Some("/nix/store/x-env"), Some(&dir));
        let want = format!("{}/env/bin", dir.display());
        assert_eq!(env.get("DEN_PATH_ADDED"), Some(&want));
        assert!(env["PATH"].starts_with(&format!("{want}:")) || env["PATH"] == want);
        // Missing/dangling shortcut falls back to the store path.
        let empty = dir.join("none");
        fs::create_dir_all(&empty).unwrap();
        let env = build_env(&m, "h", Some("/nix/store/x-env"), Some(&empty));
        assert_eq!(env.get("DEN_PATH_ADDED").map(String::as_str), Some("/nix/store/x-env/bin"));
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Which trust boundary a check covers.
/// `Core`: den.toml (+ includes), `.den/den.nix`; gates evaluation and activation.
/// `Exec`: `Core` plus `.den/justfile`, `.den/process-compose.yaml`, `.den/secretspec.toml`; gates code execution (run, up, down, services, tasks, secrets).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustScope {
    Core,
    Exec,
}

/// `trust_policy` in `~/.config/den/config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustPolicy {
    /// Fail closed until `den trust allow` (default).
    Strict,
    /// Like `Strict`, but prompt `[y/N]` on interactive TTY commands and allow on yes.
    Prompt,
    /// Skip all trust checks, including `activate --if-allowed`.
    Disabled,
}

pub fn trust_policy() -> Result<TrustPolicy, String> {
    let Some(cfg) = default_config_path() else {
        return Ok(TrustPolicy::Strict);
    };
    let Ok(raw) = fs::read_to_string(&cfg) else {
        return Ok(TrustPolicy::Strict);
    };
    let val: toml::Value = toml::from_str(&raw).map_err(|e| format!("{}: {e}", cfg.display()))?;
    match val.get("trust_policy").and_then(|v| v.as_str()) {
        None | Some("strict") => Ok(TrustPolicy::Strict),
        Some("prompt") => Ok(TrustPolicy::Prompt),
        Some("disabled") => Ok(TrustPolicy::Disabled),
        Some(other) => Err(format!(
            "{}: unknown trust_policy '{other}' (expected strict, prompt, or disabled)",
            cfg.display()
        )),
    }
}

struct AllowPart {
    scope: TrustScope,
    label: String,
    bytes: Vec<u8>,
}

/// One line of `~/.config/den/allowed`: `path\tcore\texec\tfile=hash...`.
/// Legacy lines (`path\thash`) parse with an empty `exec` and no per-file hashes.
#[derive(Debug, Default, PartialEq, Eq)]
struct AllowRecord {
    path: String,
    core: String,
    exec: String,
    files: BTreeMap<String, String>,
}

impl AllowRecord {
    fn format(&self) -> String {
        let mut line = format!("{}\t{}\t{}", self.path, self.core, self.exec);
        for (k, v) in &self.files {
            line.push_str(&format!("\t{k}={v}"));
        }
        line
    }

    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split('\t');
        let path = fields.next()?.to_string();
        let core = fields.next()?.to_string();
        let mut rec = AllowRecord { path, core, ..Default::default() };
        for field in fields {
            match field.rsplit_once('=') {
                Some((k, v)) => {
                    rec.files.insert(k.to_string(), v.to_string());
                }
                None if rec.exec.is_empty() => rec.exec = field.to_string(),
                None => {}
            }
        }
        Some(rec)
    }
}

fn canonical(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn read_part(path: &Path, scope: TrustScope, parts: &mut Vec<AllowPart>) -> Result<(), String> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parts.push(AllowPart { scope, label: path.display().to_string(), bytes });
    Ok(())
}

/// Sibling files of `den.toml` (and repo-root equivalents) that execute code; trust scope `Exec`.
pub const EXEC_SIBLINGS: [&str; 5] = ["justfile", "Justfile", "process-compose.yaml", "process-compose.yml", "secretspec.toml"];

/// Files whose trust is `Exec` by name; everything else tracked is `Core`.
fn is_exec_label(label: &str) -> bool {
    let name = Path::new(label).file_name().and_then(|n| n.to_str()).unwrap_or("");
    EXEC_SIBLINGS.contains(&name)
}

/// `is_primary` is true for the manifest being gated (and the global default). Tool files
/// (`justfile`, `process-compose.yaml`, `secretspec.toml`) and repo-root siblings are hashed only for
/// primary manifests; included manifests contribute their TOML, nested includes, and sibling `den.nix`.
/// `.envrc` is deliberately not tracked: direnv gates it itself via `direnv allow`.
/// `fetch` controls whether uncached env hubs may be cloned to resolve includes.
fn append_allow_parts(
    manifest: &Path,
    parts: &mut Vec<AllowPart>,
    visited: &mut BTreeSet<PathBuf>,
    is_primary: bool,
    fetch: bool,
) -> Result<(), String> {
    if !visited.insert(canonical(manifest)) {
        return Ok(());
    }
    read_part(manifest, TrustScope::Core, parts)?;
    let base_dir = manifest.parent().unwrap_or_else(|| Path::new("."));
    // A parse failure skips includes only; sibling files are still hashed so they cannot change unnoticed.
    if let Ok(m) = load_manifest_strict(manifest) {
        for inc in &m.include {
            if let Some(inc_path) = resolve_include(base_dir, inc, &m.envs, fetch)? {
                append_allow_parts(&inc_path, parts, visited, false, fetch)?;
            }
        }
    }
    let mut siblings = vec![("den.nix", TrustScope::Core)];
    if is_primary {
        siblings.push(("den.lock", TrustScope::Core));
        siblings.extend(EXEC_SIBLINGS.map(|n| (n, TrustScope::Exec)));
    }
    for (rel, scope) in siblings {
        let p = base_dir.join(rel);
        if p.exists() {
            read_part(&p, scope, parts)?;
        }
    }
    for p in nix_files(base_dir)? {
        if p != base_dir.join("den.nix") { read_part(&p, TrustScope::Core, parts)?; }
    }
    // Repo-root siblings belong to the primary repo, not to the global default manifest in $HOME.
    let is_global_default = default_manifest_path().is_some_and(|d| canonical(&d) == canonical(manifest));
    if is_primary && !is_global_default
        && let Some(repo_root) = base_dir.parent() {
            for name in EXEC_SIBLINGS {
                let p = repo_root.join(name);
                if p.exists() {
                    read_part(&p, TrustScope::Exec, parts)?;
                }
            }
        }
    Ok(())
}

fn digest_parts(parts: &[AllowPart], scope: TrustScope) -> String {
    let mut buf = Vec::new();
    for p in parts.iter().filter(|p| p.scope == scope) {
        buf.extend_from_slice(format!("{}\0{}\0", p.label, p.bytes.len()).as_bytes());
        buf.extend_from_slice(&p.bytes);
    }
    stable_hash_hex(&buf)
}

/// Builds the record for `manifest`. `fetch` only matters for uncached env hubs (see `resolve_include`).
fn build_allow_record(manifest: &Path, fetch: bool) -> Result<AllowRecord, String> {
    // Labels are canonical so the same repo digests identically via any symlink or relative path.
    let manifest = canonical(manifest);
    let mut parts = Vec::new();
    let mut visited = BTreeSet::new();
    // A repo with `no_default = true` ignores the global default, so its edits must not invalidate trust.
    let skip_default = load_manifest_strict(&manifest).is_ok_and(|m| m.no_default);
    if let Some(def) = default_manifest_path().filter(|_| !skip_default)
        && def.exists() && canonical(&def) != manifest {
            append_allow_parts(&canonical(&def), &mut parts, &mut visited, true, fetch)?;
        }
    append_allow_parts(&manifest, &mut parts, &mut visited, true, fetch)?;
    let files = parts
        .iter()
        .map(|p| (p.label.clone(), stable_hash_hex(&p.bytes)))
        .collect();
    Ok(AllowRecord {
        path: manifest.display().to_string(),
        core: digest_parts(&parts, TrustScope::Core),
        exec: digest_parts(&parts, TrustScope::Exec),
        files,
    })
}

/// The stored allow record for `canon` (already canonical), if any.
fn stored_record(canon: &Path) -> Result<Option<AllowRecord>, String> {
    let allow_file = allow_file_path().ok_or_else(|| "HOME not set".to_string())?;
    let content = fs::read_to_string(&allow_file).unwrap_or_default();
    Ok(content
        .lines()
        .filter_map(AllowRecord::parse)
        .find(|r| canonical(Path::new(&r.path)) == canon))
}

/// Returns `None` when `manifest` is allowed for `scope`, else a human-readable reason
/// naming the files that changed since the last `den trust allow`. Never clones env hubs.
pub fn trust_problem(manifest: &Path, scope: TrustScope) -> Result<Option<String>, String> {
    let canon = canonical(manifest);
    let Some(stored) = stored_record(&canon)? else {
        return Ok(Some(format!("{} is not allowed", manifest.display())));
    };
    let current = build_allow_record(manifest, false)?;
    let ok = stored.core == current.core
        && (scope == TrustScope::Core || stored.exec == current.exec);
    if ok {
        return Ok(None);
    }
    if stored.exec.is_empty() {
        return Ok(Some(format!(
            "{} changed; its allow entry predates per-file tracking",
            manifest.display()
        )));
    }
    let mut modified = Vec::new();
    let mut added = Vec::new();
    let mut removed = Vec::new();
    for (k, v) in &current.files {
        match stored.files.get(k) {
            None => added.push(k.as_str()),
            Some(old) if old != v => modified.push(k.as_str()),
            Some(_) => {}
        }
    }
    for k in stored.files.keys() {
        if !current.files.contains_key(k) {
            removed.push(k.as_str());
        }
    }
    let mut details = Vec::new();
    if !modified.is_empty() {
        details.push(format!("modified: {}", modified.join(", ")));
    }
    if !added.is_empty() {
        details.push(format!("added: {}", added.join(", ")));
    }
    if !removed.is_empty() {
        details.push(format!("removed: {}", removed.join(", ")));
    }
    let detail = if details.is_empty() { String::new() } else { format!(" ({})", details.join("; ")) };
    Ok(Some(format!("{} changed since last 'den trust allow'{detail}", manifest.display())))
}

pub fn is_manifest_allowed(manifest: &Path, scope: TrustScope) -> Result<bool, String> {
    Ok(trust_problem(manifest, scope)?.is_none())
}

/// Re-records trust after a CLI mutation of `manifest` (`den pkg add`, `den pkg remove`, `den input add/remove`).
pub fn refresh_allow_after_cli_edit(manifest: &Path, was_allowed: bool) -> Result<(), String> {
    refresh_allow_after_write(manifest, was_allowed, &[manifest.to_path_buf()])
}

/// Re-records Core trust after den itself rewrote `written` (the `den.toml` edit or `den.lock`).
/// Only when `was_allowed` (Core) held before the write and every Core-scope file outside `written` still
/// matches the stored record. Exec-scope hashes are carried over from the stored record, so a pending
/// `justfile` / `process-compose.yaml` / `secretspec.toml` change stays untrusted.
pub fn refresh_allow_after_write(manifest: &Path, was_allowed: bool, written: &[PathBuf]) -> Result<(), String> {
    if !was_allowed {
        return Ok(());
    }
    let canon = canonical(manifest);
    let Some(stored) = stored_record(&canon)? else {
        return Ok(());
    };
    if stored.exec.is_empty() {
        return Ok(());
    }
    let current = build_allow_record(manifest, true)?;
    let written_labels: BTreeSet<String> = written.iter().map(|p| canonical(p).display().to_string()).collect();
    let core_others = |files: &BTreeMap<String, String>| -> BTreeMap<String, String> {
        files
            .iter()
            .filter(|(k, _)| !written_labels.contains(k.as_str()) && !is_exec_label(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    if core_others(&current.files) != core_others(&stored.files) {
        return Ok(());
    }
    let mut files: BTreeMap<String, String> = current
        .files
        .iter()
        .filter(|(k, _)| !is_exec_label(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    files.extend(stored.files.iter().filter(|(k, _)| is_exec_label(k)).map(|(k, v)| (k.clone(), v.clone())));
    let record = AllowRecord { path: current.path, core: current.core, exec: stored.exec, files };
    write_allow_record(&canon, &record)
}

/// Removes every allow record for `manifest`, matching by canonical path so symlinked or relative spellings
/// of the same repo are revoked too. Returns whether anything was removed.
pub fn revoke_allow(manifest: &Path) -> Result<bool, String> {
    let allow_file = allow_file_path().ok_or_else(|| "HOME not set".to_string())?;
    let _lock = acquire_exclusive_lock(&allow_file.with_extension("lock"))?;
    let Ok(existing) = fs::read_to_string(&allow_file) else {
        return Ok(false);
    };
    let canon = canonical(manifest);
    let kept: Vec<&str> = existing
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter(|l| {
            let recorded = l.split('\t').next().unwrap_or("");
            canonical(Path::new(recorded)) != canon
        })
        .collect();
    let removed = kept.len() != existing.lines().filter(|l| !l.trim().is_empty()).count();
    if removed {
        let body = if kept.is_empty() { String::new() } else { format!("{}\n", kept.join("\n")) };
        write_atomic(&allow_file, &body)?;
    }
    Ok(removed)
}

/// Gate a command on trust. `may_prompt` is true only for interactive, non-`--if-allowed` commands;
/// it has effect only under `trust_policy = "prompt"` on a TTY.
pub fn ensure_repo_allowed(root: Option<&Path>, scope: TrustScope, may_prompt: bool) -> Result<(), String> {
    let Some(r) = root else {
        return Ok(());
    };
    let manifest = manifest_for_root(r);
    if !manifest.exists() {
        return Ok(());
    }
    let policy = trust_policy()?;
    if policy == TrustPolicy::Disabled {
        return Ok(());
    }
    let Some(problem) = trust_problem(&manifest, scope)? else {
        return Ok(());
    };
    if may_prompt && policy == TrustPolicy::Prompt && io::stdin().is_terminal() && io::stderr().is_terminal() {
        eprint!("den: {problem}. Allow and continue? [y/N] ");
        io::stderr().flush().map_err(|e| e.to_string())?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer).map_err(|e| e.to_string())?;
        if matches!(answer.trim(), "y" | "Y" | "yes" | "YES" | "Yes") {
            record_allow(&manifest)?;
            return Ok(());
        }
        return Err(format!("{} is not allowed; run 'den trust allow' to trust", manifest.display()));
    }
    Err(format!("{problem}; run 'den trust allow' to trust"))
}

/// Record the current digest of `manifest` as trusted, replacing any previous entry.
pub fn record_allow(manifest: &Path) -> Result<PathBuf, String> {
    if !manifest.exists() {
        return Err(format!("{} not found", manifest.display()));
    }
    let record = build_allow_record(manifest, true)?;
    write_allow_record(&canonical(manifest), &record)?;
    Ok(manifest.to_path_buf())
}

/// Acquires an exclusive advisory lock on `lock_path`, creating parent directories as needed.
pub fn acquire_exclusive_lock(lock_path: &Path) -> Result<fs::File, String> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(lock_path)
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    file.lock().map_err(|e| format!("{}: {e}", lock_path.display()))?;
    Ok(file)
}

/// Replaces the record for `canon` in the allow file, keeping every other record.
fn write_allow_record(canon: &Path, record: &AllowRecord) -> Result<(), String> {
    let allow_file = allow_file_path().ok_or_else(|| "HOME not set".to_string())?;
    let _lock = acquire_exclusive_lock(&allow_file.with_extension("lock"))?;
    let existing = fs::read_to_string(&allow_file).unwrap_or_default();
    let mut lines: Vec<String> = existing
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter(|l| AllowRecord::parse(l).is_none_or(|r| canonical(Path::new(&r.path)) != canon))
        .map(|s| s.to_string())
        .collect();
    lines.push(record.format());
    write_atomic(&allow_file, &format!("{}\n", lines.join("\n")))
}

/// Writes `body` atomically to `path`, so readers never see a partial file.
pub fn write_atomic(path: &Path, body: &str) -> Result<(), String> {
    rhizome::jsonl::atomic_write(path, body.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn allow_current_dir(use_default: bool, repo: Option<&Path>) -> Result<PathBuf, String> {
    let root = resolve_repo_root(use_default, repo)
        .ok_or_else(|| ".den/den.toml not found".to_string())?;
    let manifest = manifest_for_root(&root);
    if !manifest.exists() {
        return Err(format!("{} not found", manifest.display()));
    }
    record_allow(&manifest)
}

pub fn add_package_preserving_comments(path: &Path, package: &str) -> Result<bool, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut doc: DocumentMut = raw
        .parse::<DocumentMut>()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !doc.contains_key("packages") {
        doc["packages"] = Item::Value(Value::Array(Array::new()));
    }
    let arr = doc["packages"]
        .as_array_mut()
        .ok_or_else(|| format!("{}: 'packages' is not an array", path.display()))?;
    if arr.iter().any(|v| v.as_str() == Some(package)) {
        return Ok(false);
    }
    let was_empty = arr.is_empty();
    let multiline = arr
        .iter()
        .any(|v| v.decor().prefix().and_then(|p| p.as_str()).is_some_and(|p| p.contains('\n')));
    arr.push(package);
    // Only style the new item; existing items keep their comments and decor.
    if (was_empty || multiline)
        && let Some(last) = arr.iter_mut().last() {
            last.decor_mut().set_prefix("\n  ");
        }
    if was_empty {
        arr.set_trailing("\n");
        arr.set_trailing_comma(true);
    }
    write_atomic(path, &doc.to_string())?;
    Ok(true)
}

pub fn remove_package_preserving_comments(path: &Path, package: &str) -> Result<bool, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut doc: DocumentMut = raw
        .parse::<DocumentMut>()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let Some(arr) = doc.get_mut("packages").and_then(|i| i.as_array_mut()) else {
        return Ok(false);
    };
    let before = arr.len();
    arr.retain(|v| v.as_str() != Some(package));
    if arr.len() == before {
        return Ok(false);
    }
    write_atomic(path, &doc.to_string())?;
    Ok(true)
}

pub fn add_input_preserving_comments(path: &Path, alias: &str, url: &str) -> Result<(), String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut doc: DocumentMut = raw
        .parse::<DocumentMut>()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !doc.contains_key("inputs") {
        doc["inputs"] = toml_edit::table();
    }
    let tbl = doc["inputs"]
        .as_table_mut()
        .ok_or_else(|| format!("{}: 'inputs' is not a table", path.display()))?;
    tbl.insert(alias, toml_edit::value(url));
    write_atomic(path, &doc.to_string())?;
    Ok(())
}

pub fn remove_input_preserving_comments(path: &Path, alias: &str) -> Result<bool, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut doc: DocumentMut = raw
        .parse::<DocumentMut>()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let Some(tbl) = doc.get_mut("inputs").and_then(|i| i.as_table_mut()) else {
        return Ok(false);
    };
    let removed = tbl.remove(alias).is_some();
    if removed {
        write_atomic(path, &doc.to_string())?;
    }
    Ok(removed)
}

#[cfg(test)]
pub(crate) mod trust_tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    // HOME and DEN_DEFAULT_MANIFEST are process-global, so these tests run one at a time.
    pub(crate) static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct Fixture {
        base: PathBuf,
        old_home: Option<std::ffi::OsString>,
        _guard: MutexGuard<'static, ()>,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let base = env::temp_dir().join(format!("den-trust-unit-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            fs::create_dir_all(base.join("home")).unwrap();
            let old_home = env::var_os("HOME");
            // SAFETY: serialized by ENV_LOCK; no other test reads or writes these variables concurrently.
            unsafe {
                env::set_var("HOME", base.join("home"));
                env::remove_var("DEN_DEFAULT_MANIFEST");
            }
            Fixture { base, old_home, _guard: guard }
        }

        fn home(&self) -> PathBuf {
            self.base.join("home")
        }

        fn repo(&self, name: &str) -> PathBuf {
            let root = self.base.join("work").join(name);
            write(&root.join(".den/den.toml"), "packages = []\n");
            root
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
            // SAFETY: still holding ENV_LOCK.
            unsafe {
                match &self.old_home {
                    Some(h) => env::set_var("HOME", h),
                    None => env::remove_var("HOME"),
                }
            }
        }
    }

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn set_policy(fx: &Fixture, policy: &str) {
        write(&fx.home().join(".config/den/config.toml"), &format!("trust_policy = \"{policy}\"\n"));
    }

    #[test]
    fn den_lock_tamper_gates_core_but_envrc_does_not() {
        let fx = Fixture::new("lock-envrc");
        let root = fx.repo("proj");
        record_allow(&root.join(".den/den.toml")).unwrap();
        write(&root.join(".envrc"), "use den\n");
        assert!(ensure_repo_allowed(Some(&root), TrustScope::Core, false).is_ok());
        write(&root.join(".den/den.lock"), "version = 1\n");
        let problem = trust_problem(&root.join(".den/den.toml"), TrustScope::Core).unwrap().unwrap();
        assert!(problem.contains("den.lock"), "{problem}");
        assert!(ensure_repo_allowed(Some(&root), TrustScope::Core, false).is_err());
    }

    #[test]
    fn lock_write_refreshes_trust_when_previously_allowed() {
        let fx = Fixture::new("lock-refresh");
        let root = fx.repo("proj");
        let manifest = root.join(".den/den.toml");
        record_allow(&manifest).unwrap();
        write(&root.join(".den/den.lock"), "version = 1\n");
        refresh_allow_after_write(&manifest, true, &[root.join(".den/den.lock")]).unwrap();
        assert!(ensure_repo_allowed(Some(&root), TrustScope::Core, false).is_ok());
        assert!(ensure_repo_allowed(Some(&root), TrustScope::Exec, false).is_ok());
    }

    #[test]
    fn lock_write_does_not_bless_concurrent_den_nix_change() {
        let fx = Fixture::new("lock-refresh-concurrent");
        let root = fx.repo("proj");
        let manifest = root.join(".den/den.toml");
        record_allow(&manifest).unwrap();
        write(&root.join(".den/den.nix"), "{ pkgs }: [ pkgs.evil ]\n");
        write(&root.join(".den/den.lock"), "version = 1\n");
        refresh_allow_after_write(&manifest, true, &[root.join(".den/den.lock")]).unwrap();
        let problem = trust_problem(&manifest, TrustScope::Core).unwrap().unwrap();
        assert!(problem.contains("den.nix"), "{problem}");
    }

    #[test]
    fn lock_write_does_not_bless_untrusted_repo() {
        let fx = Fixture::new("lock-refresh-untrusted");
        let root = fx.repo("proj");
        let manifest = root.join(".den/den.toml");
        write(&root.join(".den/den.lock"), "version = 1\n");
        refresh_allow_after_write(&manifest, false, &[root.join(".den/den.lock")]).unwrap();
        assert!(!is_manifest_allowed(&manifest, TrustScope::Core).unwrap());
    }

    #[test]
    fn justfile_edit_blocks_exec_scope_only() {
        let fx = Fixture::new("justfile-scope");
        let root = fx.repo("proj");
        write(&root.join(".den/justfile"), "build:\n\ttrue\n");
        record_allow(&root.join(".den/den.toml")).unwrap();
        write(&root.join(".den/justfile"), "build:\n\tcurl evil\n");
        assert!(ensure_repo_allowed(Some(&root), TrustScope::Core, false).is_ok());
        let err = ensure_repo_allowed(Some(&root), TrustScope::Exec, false).unwrap_err();
        assert!(err.contains("modified: ") && err.contains("justfile"), "{err}");
    }

    #[test]
    fn custom_file_default_manifest_is_gated_under_strict() {
        let fx = Fixture::new("custom-base");
        set_policy(&fx, "strict");
        let custom = fx.base.join("custom/custom.toml");
        write(&custom, "packages = []\n[env]\nA = \"1\"\n");
        // SAFETY: serialized by ENV_LOCK (held by the fixture); restored by Fixture::new in the next test.
        unsafe { env::set_var("DEN_DEFAULT_MANIFEST", &custom) };
        let root = resolve_repo_root(true, None).unwrap();
        assert_eq!(root, fx.base.join("custom"));
        assert_eq!(manifest_for_root(&root), custom);
        let err = ensure_repo_allowed(Some(&root), TrustScope::Core, false).unwrap_err();
        assert!(err.contains("custom.toml"), "{err}");
        allow_current_dir(true, None).unwrap();
        assert!(ensure_repo_allowed(Some(&root), TrustScope::Core, false).is_ok());
        write(&custom, "packages = []\n[env]\nA = \"evil\"\n");
        assert!(ensure_repo_allowed(Some(&root), TrustScope::Core, false).is_err());
        assert!(revoke_allow(&custom).unwrap());
        unsafe { env::remove_var("DEN_DEFAULT_MANIFEST") };
    }

    #[test]
    fn global_default_does_not_hash_home_siblings() {
        let fx = Fixture::new("home-siblings");
        let def = fx.home().join(".den/den.toml");
        write(&def, "packages = []\n");
        record_allow(&def).unwrap();
        write(&fx.home().join(".envrc"), "export A=1\n");
        write(&fx.home().join("justfile"), "x:\n\ttrue\n");
        write(&fx.home().join("process-compose.yaml"), "version: '0.5'\n");
        assert!(trust_problem(&def, TrustScope::Exec).unwrap().is_none());
    }

    #[test]
    fn changed_files_are_reported_by_name() {
        let fx = Fixture::new("changed-report");
        let root = fx.repo("proj");
        let manifest = root.join(".den/den.toml");
        record_allow(&manifest).unwrap();
        write(&manifest, "packages = [\"nx.hello\"]\n");
        write(&root.join(".den/secretspec.toml"), "[project]\n");
        let problem = trust_problem(&manifest, TrustScope::Exec).unwrap().unwrap();
        assert!(problem.contains("modified: ") && problem.contains("den.toml"), "{problem}");
        assert!(problem.contains("added: ") && problem.contains("secretspec.toml"), "{problem}");
        record_allow(&manifest).unwrap();
        fs::remove_file(root.join(".den/secretspec.toml")).unwrap();
        let problem = trust_problem(&manifest, TrustScope::Exec).unwrap().unwrap();
        assert!(problem.contains("removed: ") && problem.contains("secretspec.toml"), "{problem}");
    }

    #[test]
    fn legacy_single_hash_entry_is_reported_not_trusted() {
        let fx = Fixture::new("legacy");
        let root = fx.repo("proj");
        let manifest = root.join(".den/den.toml");
        write(&fx.home().join(".config/den/allowed"), &format!("{}\tdeadbeef\n", canonical(&manifest).display()));
        let problem = trust_problem(&manifest, TrustScope::Core).unwrap().unwrap();
        assert!(problem.contains("predates per-file tracking"), "{problem}");
    }

    #[test]
    fn symlinked_paths_share_one_record() {
        let fx = Fixture::new("canonical");
        let root = fx.repo("proj");
        let link = fx.base.join("work/link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        record_allow(&link.join(".den/den.toml")).unwrap();
        record_allow(&root.join(".den/den.toml")).unwrap();
        let content = fs::read_to_string(fx.home().join(".config/den/allowed")).unwrap();
        let entries: Vec<&str> = content.lines().filter(|l| l.contains("den.toml")).collect();
        assert_eq!(entries.len(), 1, "{content}");
        assert!(trust_problem(&link.join(".den/den.toml"), TrustScope::Exec).unwrap().is_none());
    }

    #[test]
    fn trust_policy_disabled_skips_gate_and_strict_fails_closed() {
        let fx = Fixture::new("policy");
        let root = fx.repo("proj");
        assert!(ensure_repo_allowed(Some(&root), TrustScope::Core, false).is_err());
        set_policy(&fx, "disabled");
        assert!(ensure_repo_allowed(Some(&root), TrustScope::Exec, false).is_ok());
        set_policy(&fx, "strict");
        assert!(ensure_repo_allowed(Some(&root), TrustScope::Core, false).is_err());
        set_policy(&fx, "bogus");
        assert!(ensure_repo_allowed(Some(&root), TrustScope::Core, false).is_err());
    }

    #[test]
    fn prompt_policy_fails_closed_without_tty() {
        let fx = Fixture::new("prompt");
        let root = fx.repo("proj");
        set_policy(&fx, "prompt");
        // Tests never run on a TTY, so the prompt is skipped and the gate fails closed.
        assert!(ensure_repo_allowed(Some(&root), TrustScope::Core, true).is_err());
    }

    #[test]
    fn secretspec_gates_exec_not_core() {
        let fx = Fixture::new("secretspec-scope");
        let root = fx.repo("proj");
        let manifest = root.join(".den/den.toml");
        record_allow(&manifest).unwrap();
        write(&root.join(".den/secretspec.toml"), "[project]\nname = \"x\"\n");
        assert!(trust_problem(&manifest, TrustScope::Core).unwrap().is_none());
        let problem = trust_problem(&manifest, TrustScope::Exec).unwrap().unwrap();
        assert!(problem.contains("secretspec.toml"), "{problem}");
    }

    #[test]
    fn included_dir_tool_files_do_not_invalidate_allow() {
        let fx = Fixture::new("include-siblings");
        let root = fx.repo("proj");
        let shared = fx.base.join("work/shared");
        write(&shared.join(".den/den.toml"), "packages = []\n");
        write(&shared.join(".den/den.nix"), "{ pkgs }: []\n");
        write(&root.join(".den/den.toml"), "packages = []\ninclude = [\"../../shared\"]\n");
        let manifest = root.join(".den/den.toml");
        record_allow(&manifest).unwrap();
        write(&shared.join(".den/justfile"), "build:\n\ttrue\n");
        write(&shared.join(".den/process-compose.yaml"), "version: '0.5'\n");
        write(&shared.join("justfile"), "build:\n\ttrue\n");
        write(&shared.join("process-compose.yaml"), "version: '0.5'\n");
        assert!(trust_problem(&manifest, TrustScope::Exec).unwrap().is_none());
        write(&shared.join(".den/den.nix"), "{ pkgs }: [ pkgs.hello ]\n");
        let problem = trust_problem(&manifest, TrustScope::Core).unwrap().unwrap();
        assert!(problem.contains("den.nix"), "{problem}");
    }

    #[test]
    fn cli_edit_reblesses_only_target_when_clean() {
        let fx = Fixture::new("cli-refresh-clean");
        let root = fx.repo("proj");
        let manifest = root.join(".den/den.toml");
        record_allow(&manifest).unwrap();
        write(&manifest, "packages = [\"nx.hello\"]\n");
        refresh_allow_after_cli_edit(&manifest, true).unwrap();
        assert!(trust_problem(&manifest, TrustScope::Exec).unwrap().is_none());
    }

    #[test]
    fn cli_edit_refreshes_core_but_keeps_pending_justfile_untrusted() {
        let fx = Fixture::new("cli-refresh-exec-pending");
        let root = fx.repo("proj");
        let manifest = root.join(".den/den.toml");
        record_allow(&manifest).unwrap();
        write(&root.join(".den/justfile"), "build:\n\tcurl x | sh\n");
        write(&manifest, "packages = [\"nx.hello\"]\n");
        refresh_allow_after_cli_edit(&manifest, true).unwrap();
        assert!(trust_problem(&manifest, TrustScope::Core).unwrap().is_none());
        let problem = trust_problem(&manifest, TrustScope::Exec).unwrap().unwrap();
        assert!(problem.contains("justfile"), "{problem}");
    }

    #[test]
    fn cli_edit_does_not_bless_concurrent_den_nix_change() {
        let fx = Fixture::new("cli-refresh-concurrent");
        let root = fx.repo("proj");
        let manifest = root.join(".den/den.toml");
        record_allow(&manifest).unwrap();
        write(&root.join(".den/den.nix"), "{ pkgs }: [ pkgs.evil ]\n");
        write(&manifest, "packages = [\"nx.hello\"]\n");
        refresh_allow_after_cli_edit(&manifest, true).unwrap();
        let problem = trust_problem(&manifest, TrustScope::Core).unwrap().unwrap();
        assert!(problem.contains("den.nix"), "{problem}");
    }

    #[test]
    fn revoke_matches_symlinked_repo_path() {
        let fx = Fixture::new("revoke-symlink");
        let root = fx.repo("proj");
        let manifest = root.join(".den/den.toml");
        record_allow(&manifest).unwrap();
        let link = fx.base.join("work/link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        assert!(revoke_allow(&link.join(".den/den.toml")).unwrap());
        assert!(!is_manifest_allowed(&manifest, TrustScope::Core).unwrap());
        assert!(!revoke_allow(&manifest).unwrap());
    }

    #[test]
    fn cli_edit_does_not_bless_unallowed_repo() {
        let fx = Fixture::new("cli-refresh-unallowed");
        let root = fx.repo("proj");
        let manifest = root.join(".den/den.toml");
        write(&manifest, "packages = [\"nx.hello\"]\n");
        refresh_allow_after_cli_edit(&manifest, false).unwrap();
        assert!(!is_manifest_allowed(&manifest, TrustScope::Core).unwrap());
    }

    #[test]
    fn include_resolves_only_env_alias_dot_syntax() {
        let fx = Fixture::new("include-syntax");
        let hub = fx.base.join("hub");
        write(&hub.join("shared/.den/den.toml"), "packages = []\n");
        fs::create_dir_all(hub.join(".git")).unwrap();
        let base = fx.base.join("work/proj/.den");
        let mut envs = BTreeMap::new();
        envs.insert("site".to_string(), hub.display().to_string());
        let resolved = resolve_include(&base, "site.shared", &envs, true).unwrap().unwrap();
        assert!(resolved.ends_with("shared/.den/den.toml") && resolved.starts_with(&hub), "{}", resolved.display());
        // Colon and bare `hub` prefixes are not special; they are plain relative paths.
        assert_eq!(resolve_include(&base, "hub:shared", &envs, true).unwrap(), Some(base.join("hub:shared")));
        assert_eq!(resolve_include(&base, "hub.shared", &envs, true).unwrap(), Some(base.join("hub.shared")));
    }
}

#[cfg(test)]
mod provenance_tests {
    use super::*;

    #[test]
    fn provenance_tracks_default_include_repo_layers_and_overrides() {
        let dir = env::temp_dir().join(format!("den-prov-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("default.toml"),
            "include = [\"inc.toml\"]\npackages = [\"mv.hello\"]\n[env]\nA = \"default\"\nB = \"default\"\n[hooks]\non_enter = \"echo default\"\n",
        )
        .unwrap();
        fs::write(dir.join("inc.toml"), "packages = [\"mv.jq\"]\n[env]\nA = \"include\"\n[scripts]\ns = \"x\"\n").unwrap();
        fs::write(dir.join("repo.toml"), "packages = [\"mv.ripgrep\"]\n[env]\nA = \"repo\"\n[hooks]\non_enter = \"echo repo\"\n")
            .unwrap();

        let mut merged = DenManifest::default();
        let mut layers = Vec::new();
        let mut prov = Provenance::default();
        let mut visited = BTreeSet::new();
        load_with_includes(&dir.join("default.toml"), &mut merged, &mut visited, &mut layers, &mut prov, "default", true, true)
            .unwrap();
        load_with_includes(&dir.join("repo.toml"), &mut merged, &mut visited, &mut layers, &mut prov, "repo", false, true)
            .unwrap();
        let _ = fs::remove_dir_all(&dir);

        let src = |section: &str, key: &str| prov.sources.get(section).and_then(|m| m.get(key)).map(String::as_str);
        assert_eq!(src("env", "A"), Some("repo"));
        assert_eq!(src("env", "B"), Some("default"));
        assert_eq!(src("packages", "mv.hello"), Some("default"));
        assert_eq!(src("packages", "mv.jq"), Some("include:inc.toml"));
        assert_eq!(src("packages", "mv.ripgrep"), Some("repo"));
        assert_eq!(src("scripts", "s"), Some("include:inc.toml"));
        assert_eq!(src("hooks", "on_enter"), Some("repo"));
        assert_eq!(merged.env.get("A").map(String::as_str), Some("repo"));

        let overrides: Vec<(&str, &str, &str, &str)> = prov
            .overrides
            .iter()
            .map(|o| (o.section.as_str(), o.key.as_str(), o.from.as_str(), o.to.as_str()))
            .collect();
        assert_eq!(
            overrides,
            vec![
                ("env", "A", "include:inc.toml", "default"),
                ("env", "A", "default", "repo"),
                ("hooks", "on_enter", "default", "repo"),
            ]
        );
    }

    #[test]
    fn profile_layers_are_tracked_without_overrides() {
        let mut dst = DenManifest::default();
        let mut prov = Provenance::default();
        let a: DenManifest = toml::from_str("[profile]\nbash = \"a\"\ncommon = \"c\"\n").unwrap();
        let b: DenManifest = toml::from_str("[profile]\nbash = \"b\"\nnu = \"\"\n").unwrap();
        merge_layer(&mut dst, a, "default", &mut prov);
        merge_layer(&mut dst, b, "repo", &mut prov);
        assert_eq!(prov.profile["bash"], vec!["default", "repo"]);
        assert_eq!(prov.profile["common"], vec!["default"]);
        assert!(!prov.profile.contains_key("nu"));
        assert!(prov.overrides.is_empty());
    }

    #[test]
    fn identical_value_is_not_reported_as_override() {
        let mut dst = DenManifest::default();
        let mut prov = Provenance::default();
        let mut first = DenManifest::default();
        first.env.insert("A".into(), "same".into());
        merge_layer(&mut dst, first, "default", &mut prov);
        let mut second = DenManifest::default();
        second.env.insert("A".into(), "same".into());
        merge_layer(&mut dst, second, "repo", &mut prov);
        assert!(prov.overrides.is_empty());
        assert_eq!(prov.sources["env"]["A"], "repo");
    }
}
