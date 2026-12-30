//! DenHub: a git repository holding named environments at `<name>/{den.toml,den.lock,den.nix}`.
//! Remote hubs are cloned into `~/.local/share/den/hubs/<sha256(hub)>`; local hub paths are used in place.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::manifest::{default_config_path, den_dir, load_manifest_strict};
use crate::shell::stable_hash_hex;

/// Files that make up a DenHub entry and its `.den/` mirror. Nothing else is ever copied.
pub const ENTRY_FILES: [&str; 3] = ["den.toml", "den.lock", "den.nix"];

pub fn configured_hub() -> Option<String> {
    let raw = fs::read_to_string(default_config_path()?).ok()?;
    let val: toml::Value = toml::from_str(&raw).ok()?;
    val.get("hub")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn is_remote(spec: &str) -> bool {
    ["github:", "https://", "http://", "git@", "ssh://", "file://"]
        .iter()
        .any(|p| spec.starts_with(p))
}

fn expand_home(spec: &str) -> PathBuf {
    match (spec.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(spec),
    }
}

fn remote_url(spec: &str) -> String {
    match spec.strip_prefix("github:") {
        Some(repo) => format!("https://github.com/{}.git", repo.trim_end_matches(".git")),
        None => spec.to_string(),
    }
}

fn cache_dir(spec: &str) -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME").ok_or("HOME not set")?;
    Ok(PathBuf::from(home)
        .join(".local/share/den/hubs")
        .join(stable_hash_hex(spec.as_bytes())))
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed in {}: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Returns the local directory for `spec`. Remote hubs are cloned on first use and
/// fast-forwarded to `origin/HEAD` only when `update` is set (the cache is read-only otherwise).
pub fn checkout_hub(spec: &str, update: bool) -> Result<PathBuf, String> {
    if !is_remote(spec) {
        let dir = expand_home(spec);
        if !dir.is_dir() {
            return Err(format!("hub {} is not a directory", dir.display()));
        }
        return Ok(dir);
    }
    let dir = cache_dir(spec)?;
    if !dir.join(".git").exists() {
        if let Some(parent) = dir.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let parent = dir.parent().unwrap_or_else(|| Path::new("."));
        let tmp_dir = parent.join(format!(
            ".tmp-clone-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let status = Command::new("git")
            .args(["clone", "--quiet", &remote_url(spec)])
            .arg(&tmp_dir)
            .status()
            .map_err(|e| {
                let _ = fs::remove_dir_all(&tmp_dir);
                format!("failed to run git: {e}")
            })?;
        if !status.success() {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(format!("git clone of {spec} failed"));
        }
        if let Err(e) = fs::rename(&tmp_dir, &dir) {
            let _ = fs::remove_dir_all(&tmp_dir);
            if !dir.join(".git").exists() {
                return Err(format!("{}: {e}", dir.display()));
            }
        }
        return Ok(dir);
    }
    if update {
        git(&dir, &["fetch", "--quiet", "origin"])?;
        if !git(&dir, &["status", "--porcelain"])?.trim().is_empty() {
            return Err(format!(
                "hub cache {} has uncommitted changes; commit or discard them before updating",
                dir.display()
            ));
        }
        git(&dir, &["merge", "--quiet", "--ff-only", "origin/HEAD"])?;
    }
    Ok(dir)
}

fn validate_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(format!("invalid hub entry name '{name}'"))
    }
}

fn is_symlink(p: &Path) -> bool {
    p.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink())
}

fn is_plain_file(p: &Path) -> bool {
    p.symlink_metadata().is_ok_and(|m| m.file_type().is_file())
}

/// Directory holding `den.toml` for entry `name`: `<hub>/<name>/` or `<hub>/<name>/.den/`.
/// Symlinked entries, `.den` dirs, and `den.toml` files are rejected so a hub cannot point outside itself.
fn entry_dir(hub_root: &Path, name: &str) -> Result<PathBuf, String> {
    validate_name(name)?;
    let direct = hub_root.join(name);
    if is_symlink(&direct) {
        return Err(format!("refusing symlink hub entry '{name}' in {}", hub_root.display()));
    }
    if is_plain_file(&direct.join("den.toml")) {
        return Ok(direct);
    }
    let nested = direct.join(".den");
    if is_symlink(&nested) {
        return Err(format!("refusing symlink .den in hub entry '{name}'"));
    }
    if is_plain_file(&nested.join("den.toml")) {
        return Ok(nested);
    }
    Err(format!("hub entry '{name}' not found in {}", hub_root.display()))
}

/// Local checkout of a hub without cloning or fetching: local dirs always, remote hubs only once cached.
pub fn cached_hub_dir(spec: &str) -> Option<PathBuf> {
    if !is_remote(spec) {
        let dir = expand_home(spec);
        return dir.is_dir().then_some(dir);
    }
    let dir = cache_dir(spec).ok()?;
    dir.join(".git").exists().then_some(dir)
}

/// Resolves `include = ["<env-alias>.<name>"]` against the hub for that `[envs]` URL.
/// With `fetch`, the hub is cloned if missing. Without it, an uncached remote hub yields `Ok(None)`.
pub fn resolve_hub_include(name: &str, hub_url: &str, fetch: bool) -> Result<Option<PathBuf>, String> {
    let root = if fetch {
        checkout_hub(hub_url, false)?
    } else {
        match cached_hub_dir(hub_url) {
            Some(root) => root,
            None => return Ok(None),
        }
    };
    Ok(Some(entry_dir(&root, name)?.join("den.toml")))
}

/// Entry names in a hub checkout that `pull` would accept, sorted.
pub fn list_entries(hub_root: &Path) -> Vec<String> {
    let Ok(read) = fs::read_dir(hub_root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = read
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| entry_dir(hub_root, n).is_ok())
        .collect();
    names.sort();
    names
}

/// A `<hub-alias>.<env>` reference to an entry in a `[envs]` hub.
#[derive(Debug, PartialEq)]
pub struct HubEnv {
    pub hub: String,
    pub name: String,
}

impl HubEnv {
    pub fn reference(&self) -> String {
        format!("{}.{}", self.hub, self.name)
    }
}

/// Keeps entries whose name contains `query`. No query keeps everything.
pub fn filter_hub_envs(hub: &str, names: &[String], query: Option<&str>) -> Vec<HubEnv> {
    names
        .iter()
        .filter(|n| query.is_none_or(|q| n.contains(q)))
        .map(|n| HubEnv { hub: hub.to_string(), name: n.clone() })
        .collect()
}

/// Scans every `[envs]` hub. Untrusted repos never clone or fetch, so only already-cached hubs are read.
/// With `fetch` and Core trust, a hub is cloned or updated. A failing hub is warned about and skipped.
pub fn scan_hub_envs(envs: &BTreeMap<String, String>, core_ok: bool, fetch: bool, query: Option<&str>) -> Vec<HubEnv> {
    let mut out = Vec::new();
    for (alias, url) in envs {
        if !core_ok || !(fetch || cached_hub_dir(url).is_some()) {
            continue;
        }
        match checkout_hub(url, fetch) {
            Ok(root) => out.extend(filter_hub_envs(alias, &list_entries(&root), query)),
            Err(e) => eprintln!("den: skipping hub '{alias}': {e}"),
        }
    }
    out
}

/// Resolves `<env-alias>.<name>` through `[envs]` first, then `<hub>:<name>` or a bare `<name>` via `split_target`.
pub fn resolve_pull_target(target: &str, envs: &BTreeMap<String, String>) -> Result<(String, String), String> {
    if let Some((alias, name)) = target.split_once('.')
        && let Some(url) = envs.get(alias) {
            return Ok((url.clone(), name.to_string()));
        }
    split_target(target)
}

/// Splits `<hub>:<name>` on the last colon. A bare `<name>` uses the configured hub.
pub fn split_target(target: &str) -> Result<(String, String), String> {
    if let Some((hub, name)) = target.rsplit_once(':')
        && !hub.is_empty() && !name.contains('/') {
            return Ok((hub.to_string(), name.to_string()));
        }
    let hub = configured_hub()
        .ok_or("no hub configured: set hub in ~/.config/den/config.toml or pass <hub>:<name>")?;
    Ok((hub, target.to_string()))
}

/// Copies `<hub>/<name>/` into `<dest_root>/.den/`. Refuses to overwrite an existing `den.toml`
/// unless `force`; with `force`, entry files missing from the hub are removed from `.den/`.
pub fn pull(target: &str, dest_root: &Path, force: bool, envs: &BTreeMap<String, String>) -> Result<PathBuf, String> {
    let (hub, name) = resolve_pull_target(target, envs)?;
    let hub_root = checkout_hub(&hub, true)?;
    let src = entry_dir(&hub_root, &name)?;
    let dest = den_dir(Some(dest_root));
    if is_symlink(&dest) { return Err(format!("refusing symlink {}", dest.display())); }
    if dest.join("den.toml").exists() && !force {
        return Err(format!(
            "{} exists; pass --force to overwrite",
            dest.join("den.toml").display()
        ));
    }
    for f in ENTRY_FILES {
        preflight_file(&src.join(f), &dest.join(f))?;
    }
    fs::create_dir_all(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let pid = std::process::id();
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut to_remove: Vec<PathBuf> = Vec::new();
    for f in ENTRY_FILES {
        let src_file = src.join(f);
        let dst_file = dest.join(f);
        if src_file.is_file() {
            let tmp_file = dest.join(format!(".tmp-{f}-{pid}"));
            if let Err(e) = fs::copy(&src_file, &tmp_file) {
                for (t, _) in &staged {
                    let _ = fs::remove_file(t);
                }
                let _ = fs::remove_file(&tmp_file);
                return Err(format!("{} -> {}: {e}", src_file.display(), dst_file.display()));
            }
            staged.push((tmp_file, dst_file));
        } else if force && dst_file.exists() {
            to_remove.push(dst_file);
        }
    }
    for (tmp_file, dst_file) in staged {
        fs::rename(&tmp_file, &dst_file)
            .map_err(|e| format!("{} -> {}: {e}", tmp_file.display(), dst_file.display()))?;
    }
    for dst_file in to_remove {
        fs::remove_file(&dst_file).map_err(|e| format!("{}: {e}", dst_file.display()))?;
    }
    Ok(dest)
}

/// Copies `<repo_root>/.den/{den.toml,den.lock,den.nix}` into `<hub>/<name>/`, commits, and pushes.
/// Returns `false` when the hub already matches (nothing committed).
pub fn push(target: Option<&str>, repo_root: &Path) -> Result<bool, String> {
    let src = den_dir(Some(repo_root));
    if !src.join("den.toml").is_file() {
        return Err(format!("{} not found", src.join("den.toml").display()));
    }
    let (hub, name) = match target {
        Some(t) => split_target(t)?,
        None => {
            let name = load_manifest_strict(&src.join("den.toml"))?
                .name
                .ok_or("no name in .den/den.toml; pass <hub>:<name> to den hub push")?;
            let hub = configured_hub().ok_or("no hub configured in ~/.config/den/config.toml")?;
            (hub, name)
        }
    };
    validate_name(&name)?;
    let hub_root = checkout_hub(&hub, true)?;
    let dest = hub_root.join(&name);
    for p in [dest.clone(), dest.join(".den")] {
        if is_symlink(&p) {
            return Err(format!("refusing to write through symlink {}", p.display()));
        }
    }
    fs::create_dir_all(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;

    let mut specs = Vec::new();
    for f in ENTRY_FILES {
        sync_file(&src.join(f), &dest.join(f), true)?;
        let rel = format!("{name}/{f}");
        let tracked = !git(&hub_root, &["ls-files", "--", rel.as_str()])?.trim().is_empty();
        if dest.join(f).exists() || tracked {
            specs.push(rel);
        }
    }
    if specs.is_empty() {
        return Ok(false);
    }
    let specs: Vec<&str> = specs.iter().map(String::as_str).collect();

    let mut add = vec!["add", "-A", "--"];
    add.extend(&specs);
    git(&hub_root, &add)?;

    let mut staged = vec!["diff", "--cached", "--name-only", "--"];
    staged.extend(&specs);
    if git(&hub_root, &staged)?.trim().is_empty() {
        return Ok(false);
    }

    let message = format!("den hub push {name}");
    let mut commit = vec!["commit", "--quiet", "-m", message.as_str(), "--"];
    commit.extend(&specs);
    git(&hub_root, &commit)?;
    git(&hub_root, &["push", "--quiet", "origin", "HEAD"])?;
    Ok(true)
}

fn preflight_file(src: &Path, dst: &Path) -> Result<(), String> {
    for path in [src, dst] {
        match path.symlink_metadata() {
            Ok(meta) if !meta.is_file() => return Err(format!("refusing non-file {}", path.display())),
            Ok(_) => {},
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    Ok(())
}

fn sync_file(src: &Path, dst: &Path, remove_missing: bool) -> Result<(), String> {
    if let Ok(meta) = src.symlink_metadata()
        && meta.file_type().is_symlink() {
            return Err(format!("refusing to copy symlink {}", src.display()));
        }
    if let Ok(meta) = dst.symlink_metadata()
        && meta.file_type().is_symlink() {
            return Err(format!("refusing to overwrite symlink {}", dst.display()));
        }
    if src.is_file() {
        fs::copy(src, dst).map_err(|e| format!("{} -> {}: {e}", src.display(), dst.display()))?;
    } else if remove_missing && dst.exists() {
        fs::remove_file(dst).map_err(|e| format!("{}: {e}", dst.display()))?;
    }
    Ok(())
}

/// Piped stdout: `<hub-alias>.<env>` refs, one per line.
pub fn render_envs_plain(hubs: &[HubEnv]) -> String {
    let mut out = String::new();
    for h in hubs {
        out.push_str(&h.reference());
        out.push('\n');
    }
    out
}

/// TTY stdout: each line tagged `hub` so `<hub-alias>.<env>` can be copied into `include` or `den hub pull`.
pub fn render_envs_table(hubs: &[HubEnv]) -> String {
    let mut out = String::new();
    for h in hubs {
        out.push_str(&format!("hub    {}\n", h.reference()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(_label: &str) -> PathBuf {
        tempfile::tempdir_in(".").unwrap().keep()
    }

    fn write(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    #[test]
    fn split_target_explicit_hub() {
        assert_eq!(
            split_target("github:o/r:rust").unwrap(),
            ("github:o/r".to_string(), "rust".to_string())
        );
        assert_eq!(
            split_target("/srv/hub:rust").unwrap(),
            ("/srv/hub".to_string(), "rust".to_string())
        );
    }

    #[test]
    fn names_are_validated() {
        assert!(validate_name("rust-dev").is_ok());
        assert!(validate_name("../x").is_err());
        assert!(validate_name("a/b").is_err());
        assert!(validate_name(".hidden").is_err());
        assert!(validate_name("").is_err());
    }

    #[test]
    fn github_spec_becomes_https_url() {
        assert_eq!(remote_url("github:o/r"), "https://github.com/o/r.git");
        assert_eq!(remote_url("https://x/y.git"), "https://x/y.git");
    }

    #[test]
    fn entry_dir_prefers_top_level_then_dot_den() {
        let hub = scratch("entry");
        write(&hub.join("top/den.toml"), "");
        write(&hub.join("nested/.den/den.toml"), "");
        assert_eq!(entry_dir(&hub, "top").unwrap(), hub.join("top"));
        assert_eq!(entry_dir(&hub, "nested").unwrap(), hub.join("nested/.den"));
        assert!(entry_dir(&hub, "missing").is_err());
    }

    #[test]
    fn pull_refuses_overwrite_and_copies_only_entry_files() {
        let hub = scratch("pull-hub");
        write(&hub.join("rust/den.toml"), "name = \"rust\"\n");
        write(&hub.join("rust/den.lock"), "lock\n");
        write(&hub.join("rust/secretspec.toml"), "secret\n");
        write(&hub.join("rust/build.log"), "log\n");
        let target = format!("{}:rust", hub.display());
        let repo = scratch("pull-repo");

        pull(&target, &repo, false, &BTreeMap::new()).unwrap();
        let dest = repo.join(".den");
        assert!(dest.join("den.toml").is_file());
        assert!(dest.join("den.lock").is_file());
        assert!(!dest.join("den.nix").exists());
        assert!(!dest.join("secretspec.toml").exists());
        assert!(!dest.join("build.log").exists());

        assert!(pull(&target, &repo, false, &BTreeMap::new()).is_err());
        write(&hub.join("rust/den.toml"), "name = \"rust\"\npackages = [\"jq\"]\n");
        pull(&target, &repo, true, &BTreeMap::new()).unwrap();
        assert!(fs::read_to_string(dest.join("den.toml")).unwrap().contains("jq"));
        assert_eq!(fs::read_to_string(dest.join("den.lock")).unwrap(), "lock\n");
    }

    #[cfg(unix)]
    #[test]
    fn pull_preflights_symlinks_before_copying() {
        use std::os::unix::fs::symlink;
        let hub = scratch("preflight-hub");
        let repo = scratch("preflight-repo");
        write(&hub.join("x/den.toml"), "new");
        write(&hub.join("x/den.lock"), "new lock");
        write(&repo.join(".den/den.toml"), "old");
        symlink(repo.join("outside"), repo.join(".den/den.lock")).unwrap();
        let target = format!("{}:x", hub.display());
        assert!(pull(&target, &repo, true, &BTreeMap::new()).is_err());
        assert_eq!(fs::read_to_string(repo.join(".den/den.toml")).unwrap(), "old");
        let other = scratch("preflight-link");
        symlink(repo.join(".den"), other.join(".den")).unwrap();
        assert!(pull(&target, &other, true, &BTreeMap::new()).is_err());
    }

    fn git_plain(dir: &Path, args: &[&str]) {
        let st = Command::new("git").arg("-C").arg(dir).args(args).status().unwrap();
        assert!(st.success(), "git {args:?} failed");
    }

    #[test]
    fn push_commits_only_entry_files_and_is_idempotent() {
        let base = scratch("push");
        let remote = base.join("remote.git");
        let hub = base.join("hub");
        let repo = base.join("repo");
        let st = Command::new("git").args(["init", "--quiet", "--bare"]).arg(&remote).status().unwrap();
        assert!(st.success());
        let st = Command::new("git").args(["clone", "--quiet"]).arg(&remote).arg(&hub).status().unwrap();
        assert!(st.success());
        git_plain(&hub, &["config", "user.name", "den-test"]);
        git_plain(&hub, &["config", "user.email", "den-test@example.invalid"]);

        write(&repo.join(".den/den.toml"), "name = \"rust\"\n");
        write(&repo.join(".den/den.lock"), "lock\n");
        write(&repo.join(".den/secretspec.toml"), "secret\n");
        write(&repo.join(".den/build.log"), "log\n");
        let target = format!("{}:rust", hub.display());

        assert!(push(Some(&target), &repo).unwrap());
        let tree = Command::new("git")
            .arg("--git-dir")
            .arg(&remote)
            .args(["ls-tree", "-r", "--name-only", "HEAD"])
            .output()
            .unwrap();
        let files = String::from_utf8_lossy(&tree.stdout).into_owned();
        assert!(files.contains("rust/den.toml"));
        assert!(files.contains("rust/den.lock"));
        assert!(!files.contains("secretspec.toml"));
        assert!(!files.contains("build.log"));

        assert!(!push(Some(&target), &repo).unwrap());
    }

    fn make_origin_and_cache(label: &str) -> (PathBuf, PathBuf, String) {
        let base = scratch(label);
        let origin = base.join("origin");
        fs::create_dir_all(&origin).unwrap();
        git_plain(&origin, &["init", "--quiet", "-b", "main"]);
        git_plain(&origin, &["config", "user.name", "den-test"]);
        git_plain(&origin, &["config", "user.email", "den-test@example.invalid"]);
        write(&origin.join("rust/den.toml"), "name = \"rust\"\n");
        git_plain(&origin, &["add", "-A"]);
        git_plain(&origin, &["commit", "--quiet", "-m", "one"]);
        let spec = format!("file://{}", origin.display());
        let home = base.join("home");
        fs::create_dir_all(&home).unwrap();
        (base, origin, spec)
    }

    #[test]
    fn checkout_hub_update_refuses_dirty_cache_and_fast_forwards_clean_one() {
        let _g = crate::manifest::trust_tests::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (base, origin, spec) = make_origin_and_cache("checkout");
        let old_home = std::env::var_os("HOME");
        // SAFETY: serialized by ENV_LOCK.
        unsafe { std::env::set_var("HOME", base.join("home")) };
        let cache = checkout_hub(&spec, true).unwrap();

        write(&origin.join("rust/den.toml"), "name = \"rust\"\npackages = [\"jq\"]\n");
        git_plain(&origin, &["commit", "--quiet", "-am", "two"]);
        write(&cache.join("local-note"), "mine\n");
        git_plain(&cache, &["add", "local-note"]);
        let err = checkout_hub(&spec, true).unwrap_err();
        assert!(err.contains("uncommitted changes"), "{err}");
        assert_eq!(fs::read_to_string(cache.join("local-note")).unwrap(), "mine\n");

        git_plain(&cache, &["reset", "--quiet", "--hard"]);
        let _ = fs::remove_file(cache.join("local-note"));
        checkout_hub(&spec, true).unwrap();
        assert!(fs::read_to_string(cache.join("rust/den.toml")).unwrap().contains("jq"));
        // SAFETY: still holding ENV_LOCK.
        unsafe {
            match old_home {
                Some(h) => std::env::set_var("HOME", h),
                None => std::env::remove_var("HOME"),
            }
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn push_refuses_symlinked_destination_entry() {
        let base = scratch("push-symlink");
        let hub = base.join("hub");
        let repo = base.join("repo");
        fs::create_dir_all(&hub).unwrap();
        git_plain(&hub, &["init", "--quiet"]);
        let outside = base.join("outside");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, hub.join("rust")).unwrap();
        write(&repo.join(".den/den.toml"), "name = \"rust\"\n");
        let err = push(Some(&format!("{}:rust", hub.display())), &repo).unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert!(!outside.join("den.toml").exists());

        fs::remove_file(hub.join("rust")).unwrap();
        fs::create_dir_all(hub.join("rust")).unwrap();
        std::os::unix::fs::symlink(&outside, hub.join("rust/.den")).unwrap();
        let err = push(Some(&format!("{}:rust", hub.display())), &repo).unwrap_err();
        assert!(err.contains("symlink"), "{err}");
    }

    #[test]
    fn entry_dir_rejects_symlinks() {
        let root = scratch("entry-symlink");
        fs::create_dir_all(root.join("real")).unwrap();
        fs::write(root.join("real/den.toml"), "packages = []\n").unwrap();
        assert_eq!(entry_dir(&root, "real").unwrap(), root.join("real"));

        std::os::unix::fs::symlink(root.join("real"), root.join("linked")).unwrap();
        assert!(entry_dir(&root, "linked").is_err(), "symlinked entry dir accepted");

        fs::create_dir_all(root.join("filelink")).unwrap();
        std::os::unix::fs::symlink(root.join("real/den.toml"), root.join("filelink/den.toml")).unwrap();
        assert!(entry_dir(&root, "filelink").is_err(), "symlinked den.toml accepted");

        fs::create_dir_all(root.join("dotlink")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("dotlink/.den")).unwrap();
        assert!(entry_dir(&root, "dotlink").is_err(), "symlinked .den accepted");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_env_refs_filter_by_query_and_keep_hub_alias() {
        let names = vec!["rust".to_string(), "python".to_string(), "rust-web".to_string()];
        let all = filter_hub_envs("site", &names, None);
        assert_eq!(all.iter().map(HubEnv::reference).collect::<Vec<_>>(), ["site.rust", "site.python", "site.rust-web"]);
        let some = filter_hub_envs("site", &names, Some("rust"));
        assert_eq!(some, vec![
            HubEnv { hub: "site".into(), name: "rust".into() },
            HubEnv { hub: "site".into(), name: "rust-web".into() },
        ]);
        assert!(filter_hub_envs("site", &names, Some("zig")).is_empty());
    }

    #[test]
    fn envs_plain_output_lists_hub_refs() {
        let hubs = vec![HubEnv { hub: "site".into(), name: "rust".into() }];
        assert_eq!(render_envs_plain(&hubs), "site.rust\n");
        assert_eq!(render_envs_plain(&[]), "");
    }

    #[test]
    fn envs_table_tags_hub_entries() {
        let hubs = vec![HubEnv { hub: "site".into(), name: "rust".into() }];
        assert_eq!(render_envs_table(&hubs), "hub    site.rust\n");
    }

    #[test]
    fn list_entries_matches_pull_validation() {
        let hub = scratch("list");
        write(&hub.join("rust/den.toml"), "");
        write(&hub.join("nested/.den/den.toml"), "");
        write(&hub.join("empty/readme.md"), "");
        write(&hub.join(".git/den.toml"), "");
        assert_eq!(list_entries(&hub), vec!["nested".to_string(), "rust".to_string()]);
    }

    #[test]
    fn pull_target_resolves_envs_alias_before_hub_syntax() {
        let mut envs = BTreeMap::new();
        envs.insert("site".to_string(), "/srv/hub".to_string());
        assert_eq!(resolve_pull_target("site.rust", &envs).unwrap(), ("/srv/hub".to_string(), "rust".to_string()));
        assert_eq!(resolve_pull_target("/srv/hub:rust", &envs).unwrap(), ("/srv/hub".to_string(), "rust".to_string()));
    }
}
