use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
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
}

pub fn default_config_path() -> Option<PathBuf> {
    env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/den/config.toml"))
}

pub fn default_manifest_path() -> Option<PathBuf> {
    if let Some(p) = env::var_os("DEN_DEFAULT_MANIFEST") {
        let pb = PathBuf::from(p);
        return Some(if pb.is_dir() { pb.join(".den/den.toml") } else { pb });
    }
    if let Some(cfg_path) = default_config_path() {
        if let Ok(raw) = fs::read_to_string(&cfg_path) {
            if let Ok(val) = toml::from_str::<toml::Value>(&raw) {
                if let Some(def) = val.get("default").and_then(|v| v.as_str()) {
                    let pb = PathBuf::from(def);
                    return Some(if pb.is_dir() { pb.join(".den/den.toml") } else { pb });
                }
            }
        }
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

pub fn resolve_named_env(target: &str) -> Option<PathBuf> {
    let allow_file = allow_file_path()?;
    let content = fs::read_to_string(allow_file).ok()?;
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
        if name_match || dir_match {
            return Some(root.to_path_buf());
        }
    }
    None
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
    resolve_repo_root(false, repo).map(|r| r.join(".den/den.toml"))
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

pub fn merge_into(dst: &mut DenManifest, src: DenManifest) {
    dst.inputs.extend(src.inputs);
    dst.envs.extend(src.envs);
    dst.packages.extend(src.packages);
    dst.env.extend(src.env);
    dst.scripts.extend(src.scripts);
    dst.services.extend(src.services);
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
    if src.hooks.on_enter.is_some() {
        dst.hooks.on_enter = src.hooks.on_enter;
    }
    if src.hooks.on_leave.is_some() {
        dst.hooks.on_leave = src.hooks.on_leave;
    }
}

pub fn source_label(path: &Path, name: Option<&str>, is_base: bool) -> String {
    if let Some(n) = name {
        if !n.is_empty() {
            return n.to_string();
        }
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

/// Maps one `include` entry to the manifest file it names.
/// `hub:<name>` resolves inside the DenHub cache; anything else is relative to `base_dir`.
fn resolve_include(
    base_dir: &Path,
    inc: &str,
    envs: &BTreeMap<String, String>,
) -> Result<PathBuf, String> {
    if inc.starts_with('/') || inc.starts_with('.') || inc.starts_with('~') {
        let raw = base_dir.join(inc);
        return Ok(if raw.is_dir() { raw.join(".den/den.toml") } else { raw });
    }
    if let Some((alias, name)) = inc.split_once('.').or_else(|| inc.split_once(':')) {
        if alias == "hub" {
            return crate::hub::resolve_hub_include(name, None);
        }
        if let Some(hub_url) = envs.get(alias) {
            return crate::hub::resolve_hub_include(name, Some(hub_url));
        }
    }
    let raw = base_dir.join(inc);
    Ok(if raw.is_dir() { raw.join(".den/den.toml") } else { raw })
}

fn load_with_includes(
    path: &Path,
    merged: &mut DenManifest,
    visited: &mut BTreeSet<PathBuf>,
    layers: &mut Vec<(PathBuf, String)>,
    is_base: bool,
) -> Result<(), String> {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(canon) {
        return Ok(());
    }
    let m = load_manifest_strict(path)?;
    let label = source_label(path, m.name.as_deref(), is_base);
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    for inc in &m.include {
        let inc_path = resolve_include(base_dir, inc, &m.envs)?;
        if inc_path.exists() {
            load_with_includes(&inc_path, merged, visited, layers, false)?;
        } else {
            return Err(format!("{}: included file '{}' not found", path.display(), inc_path.display()));
        }
    }
    layers.push((path.to_path_buf(), label));
    merge_into(merged, m);
    Ok(())
}

pub fn merged_manifest_strict(
    use_default: bool,
    no_default: bool,
    repo: Option<&Path>,
) -> Result<(Vec<(PathBuf, String)>, DenManifest), String> {
    let mut sources = Vec::new();
    let mut merged = DenManifest::default();
    let mut visited = BTreeSet::new();

    let repo_root = resolve_repo_root(use_default, repo);
    let repo_no_default = if let Some(ref root) = repo_root {
        let rm = root.join(".den/den.toml");
        if rm.exists() {
            load_manifest_strict(&rm).map(|m| m.no_default).unwrap_or(false)
        } else {
            false
        }
    } else {
        false
    };

    if !no_default && !repo_no_default {
        if let Some(def) = default_manifest_path() {
            if def.exists() {
                load_with_includes(&def, &mut merged, &mut visited, &mut sources, true)?;
            }
        }
    }

    if let Some(root) = repo_root {
        let repo_manifest = root.join(".den/den.toml");
        if repo_manifest.exists() {
            load_with_includes(&repo_manifest, &mut merged, &mut visited, &mut sources, false)?;
        }
    }

    Ok((sources, merged))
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
    stable_hash_hex(buf.as_bytes())
}

pub fn build_env(
    merged: &DenManifest,
    host: &str,
    store_path: Option<&str>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in &merged.env {
        out.insert(k.clone(), v.clone());
    }
    out.insert("DEN_HOST".to_string(), host.to_string());
    if let Some(sp) = store_path {
        let cur_path = env::var("PATH").unwrap_or_default();
        let bin_dir = format!("{sp}/bin");
        if cur_path.is_empty() {
            out.insert("PATH".to_string(), bin_dir);
        } else if !cur_path.split(':').any(|p| p == bin_dir) {
            out.insert("PATH".to_string(), format!("{bin_dir}:{cur_path}"));
        }
    }
    out
}

fn append_allow_bytes(
    manifest: &Path,
    buf: &mut Vec<u8>,
    visited: &mut BTreeSet<PathBuf>,
) -> Result<(), String> {
    let canon = fs::canonicalize(manifest).unwrap_or_else(|_| manifest.to_path_buf());
    if !visited.insert(canon) {
        return Ok(());
    }
    let bytes = fs::read(manifest).map_err(|e| format!("{}: {e}", manifest.display()))?;
    buf.extend_from_slice(&bytes);
    if let Ok(m) = load_manifest_strict(manifest) {
        let base_dir = manifest.parent().unwrap_or_else(|| Path::new("."));
        for inc in &m.include {
            let inc_path = resolve_include(base_dir, inc, &m.envs)?;
            buf.extend_from_slice(b"\n--inc--\n");
            append_allow_bytes(&inc_path, buf, visited)?;
        }
        let den_nix = base_dir.join("den.nix");
        if den_nix.exists() {
            let b = fs::read(&den_nix).map_err(|e| format!("{}: {e}", den_nix.display()))?;
            buf.extend_from_slice(b"\n--nix--\n");
            buf.extend_from_slice(&b);
        }
        let den_lock = base_dir.join("den.lock");
        if den_lock.exists() {
            let b = fs::read(&den_lock).map_err(|e| format!("{}: {e}", den_lock.display()))?;
            buf.extend_from_slice(b"\n--lock--\n");
            buf.extend_from_slice(&b);
        }
        for rel in ["justfile", "process-compose.yaml", "secretspec.toml"] {
            let p = base_dir.join(rel);
            if p.exists() {
                let b = fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
                buf.extend_from_slice(b"\n--den-extra--\n");
                buf.extend_from_slice(&b);
            }
        }
        if let Some(repo_root) = base_dir.parent() {
            for name in ["justfile", "Justfile", "process-compose.yaml", "process-compose.yml", "secretspec.toml", ".envrc"] {
                let path = repo_root.join(name);
                if path.exists() {
                    let b = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                    buf.extend_from_slice(b"\n--repo-file--\n");
                    buf.extend_from_slice(name.as_bytes());
                    buf.extend_from_slice(b"\n");
                    buf.extend_from_slice(&b);
                }
            }
        }
    }
    Ok(())
}

pub fn manifest_allow_entry(manifest: &Path) -> Result<String, String> {
    let mut buf = Vec::new();
    let mut visited = BTreeSet::new();
    if let Some(def) = default_manifest_path() {
        if def.exists() && def != manifest {
            append_allow_bytes(&def, &mut buf, &mut visited)?;
            buf.extend_from_slice(b"\n--repo--\n");
        }
    }
    append_allow_bytes(manifest, &mut buf, &mut visited)?;
    let hash = stable_hash_hex(&buf);
    Ok(format!("{}\t{hash}", manifest.display()))
}

pub fn ensure_repo_allowed(root: Option<&Path>) -> Result<(), String> {
    let Some(r) = root else {
        return Ok(());
    };
    let manifest = r.join(".den/den.toml");
    if !manifest.exists() {
        return Ok(());
    }
    if is_manifest_allowed(&manifest)? {
        Ok(())
    } else {
        Err(format!(
            "{} is not allowed or changed; run 'den allow' to trust",
            manifest.display()
        ))
    }
}

pub fn allow_current_dir(use_default: bool, repo: Option<&Path>) -> Result<PathBuf, String> {
    let root = resolve_repo_root(use_default, repo)
        .ok_or_else(|| ".den/den.toml not found".to_string())?;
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
    let manifest_str = manifest.display().to_string();
    let existing = fs::read_to_string(&allow_file).unwrap_or_default();
    let mut lines: Vec<String> = existing
        .lines()
        .filter(|l| !l.is_empty() && *l != manifest_str && !l.starts_with(&prefix))
        .map(|s| s.to_string())
        .collect();
    lines.push(entry);
    fs::write(&allow_file, format!("{}\n", lines.join("\n"))).map_err(|e| e.to_string())?;
    Ok(manifest)
}

pub fn is_manifest_allowed(manifest: &Path) -> Result<bool, String> {
    let allow_file = match allow_file_path() {
        Some(p) => p,
        None => return Ok(false),
    };
    let content = fs::read_to_string(&allow_file).unwrap_or_default();
    let expected = manifest_allow_entry(manifest)?;
    Ok(content.lines().any(|l| l == expected))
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
    arr.push(package);
    for item in arr.iter_mut() {
        item.decor_mut().set_prefix("\n  ");
    }
    arr.set_trailing("\n");
    arr.set_trailing_comma(true);
    fs::write(path, doc.to_string()).map_err(|e| format!("{}: {e}", path.display()))?;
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
    fs::write(path, doc.to_string()).map_err(|e| format!("{}: {e}", path.display()))?;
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
    fs::write(path, doc.to_string()).map_err(|e| format!("{}: {e}", path.display()))?;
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
        fs::write(path, doc.to_string()).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(removed)
}
