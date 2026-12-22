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

fn is_date_or_git_rev(s: &str) -> bool {
    let b = s.as_bytes();
    let is_date = b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit);
    let is_git_rev = s.len() >= 7 && s.chars().all(|c| c.is_ascii_hexdigit());
    is_date || is_git_rev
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

pub fn extract_locked_url(meta_json: &str) -> Option<String> {
    let v: Value = serde_json::from_str(meta_json).ok()?;
    let base = v
        .get("locked")
        .and_then(|l| l.get("url"))
        .and_then(|u| u.as_str())
        .or_else(|| v.get("url").and_then(|u| u.as_str()))?;
    if let Some(rev) = v.get("locked").and_then(|l| l.get("rev")).and_then(|r| r.as_str()) {
        if !base.contains(rev) {
            let sep = if base.contains('?') { '&' } else { '?' };
            return Some(format!("{base}{sep}rev={rev}"));
        }
    }
    Some(base.to_string())
}

fn extract_original_url(meta_json: &str) -> Option<String> {
    let v: Value = serde_json::from_str(meta_json).ok()?;
    v.get("original")
        .and_then(|o| o.get("url"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| extract_locked_url(meta_json))
}

pub fn read_cached_profile(merged: &DenManifest, root: Option<&Path>) -> Option<String> {
    let base_dir = den_dir(root);
    let cache_file = base_dir.join(".cache");
    let key = manifest_hash_hex(merged, root);
    let cached = fs::read_to_string(&cache_file).ok()?;
    let (ckey, cpath) = cached.trim().split_once('\t')?;
    (ckey == key && cpath.starts_with("/nix/store/") && Path::new(cpath).exists()).then(|| cpath.to_string())
}

pub fn build_profile(merged: &DenManifest, root: Option<&Path>) -> Result<Option<String>, String> {
    let base_dir = den_dir(root);
    let den_nix_path = base_dir.join("den.nix");
    let has_den_nix = den_nix_path.exists();
    if merged.packages.is_empty() && !has_den_nix {
        return Ok(None);
    }
    if let Some(cpath) = read_cached_profile(merged, root) {
        return Ok(Some(cpath));
    }

    let lock_path = base_dir.join("den.lock");
    let locked: BTreeMap<String, String> = if lock_path.exists() {
        let raw = fs::read_to_string(&lock_path)
            .map_err(|e| format!("{}: {e}", lock_path.display()))?;
        toml::from_str(&raw).map_err(|e| format!("{}: {e}", lock_path.display()))?
    } else {
        BTreeMap::new()
    };

    let mut input_lets = Vec::new();
    for (alias, url) in &merged.inputs {
        if !is_valid_nix_ident(alias) {
            return Err(format!("invalid input alias '{alias}'"));
        }
        let locked_url = locked.get(alias).and_then(|m| extract_locked_url(m));
        let effective_url = locked_url.as_deref().unwrap_or(url.as_str());
        let escaped_url = nix_str_escape(effective_url);
        if alias == "mv" || effective_url.contains("multiverse") {
            input_lets.push(format!(
                "  {alias} = (builtins.getFlake {escaped_url}).multiverse.${{builtins.currentSystem}};"
            ));
        } else {
            input_lets.push(format!(
                "  {alias} = (builtins.getFlake {escaped_url}).packages.${{builtins.currentSystem}};"
            ));
        }
    }

    let mut pkg_exprs = Vec::new();
    for p in &merged.packages {
        let (base, output) = p
            .split_once('^')
            .map(|(b, o)| (b, Some(o)))
            .unwrap_or((p.as_str(), None));
        let (pkg_ref, rev) = base
            .split_once('@')
            .map(|(b, r)| (b, Some(r)))
            .unwrap_or((base, None));
        let Some((alias, name)) = split_pkg_ref(pkg_ref) else {
            return Err(format!("package '{p}' must use '<input>.<pkg>' (e.g. 'nx.{p}')"));
        };
        if !is_valid_nix_ident(alias) {
            return Err(format!("invalid input alias '{alias}' in '{p}'"));
        }
        if !name.split('.').all(is_valid_nix_ident) {
            return Err(format!("invalid package attribute '{name}' in '{p}'"));
        }
        if let Some(out) = output {
            if !is_valid_nix_ident(out) {
                return Err(format!("invalid output '{out}' in '{p}'"));
            }
        }
        let is_mv = alias == "mv"
            || merged
                .inputs
                .get(alias)
                .map(|u| u.contains("multiverse"))
                .unwrap_or(false);
        let expr = if is_mv {
            match rev {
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
                    format!("({alias}.daysBehind {escaped_anchor} {d}).{name}")
                }
                Some(r) => {
                    let escaped_r = nix_str_escape(r);
                    if is_date_or_git_rev(r) {
                        format!("({alias}.at {escaped_r}).{name}")
                    } else {
                        format!("({alias}.version {escaped_r}).{name}")
                    }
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
        format!(
            " ++ (import {} {{ inherit pkgs; }})",
            nix_str_escape(&den_nix_path.to_string_lossy())
        )
    } else {
        String::new()
    };

    let base_pkgs = if let Some(np_url) = locked.get("nixpkgs").and_then(|m| extract_locked_url(m)) {
        format!(
            "let pkgs = (builtins.getFlake {}).legacyPackages.${{builtins.currentSystem}}; in with pkgs; ",
            nix_str_escape(&np_url)
        )
    } else {
        "let pkgs = import <nixpkgs> {}; in with pkgs; ".to_string()
    };

    let expr = format!(
        "{base_pkgs}{let_block}buildEnv {{ name = \"den-env\"; paths = [ {pkg_list} ]{nix_extra}; }}"
    );

    fs::create_dir_all(&base_dir).map_err(|e| format!("{}: {e}", base_dir.display()))?;
    let gc_root = base_dir.join(".gc-root");
    let mut cmd = Command::new("nix");
    cmd.args(["build", "--impure", "--out-link"]);
    cmd.arg(&gc_root);
    cmd.args(["--print-out-paths", "--expr", &expr]);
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
        fs::write(&cache_file, format!("{key}\t{store_path}\n"))
            .map_err(|e| format!("{}: {e}", cache_file.display()))?;
        Ok(Some(store_path))
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(format!("nix build failed:\n{}", err.trim()))
    }
}

pub fn try_acquire_build_lock(root: Option<&Path>) -> Option<std::path::PathBuf> {
    let base_dir = den_dir(root);
    let _ = fs::create_dir_all(&base_dir);
    let lock_path = base_dir.join("build.lock");
    if lock_path.exists() {
        if let Ok(pid) = fs::read_to_string(&lock_path) {
            let pid = pid.trim();
            if !pid.is_empty() && !crate::shell::is_pid_alive(pid) {
                let _ = fs::remove_file(&lock_path);
            }
        }
    }
    match OpenOptions::new().write(true).create_new(true).open(&lock_path) {
        Ok(mut f) => {
            use std::io::Write;
            let _ = write!(f, "{}", std::process::id());
            Some(lock_path)
        }
        Err(_) => None,
    }
}

pub fn lock_inputs(merged: &DenManifest, root: Option<&Path>) -> Result<(std::path::PathBuf, usize), String> {
    let base_dir = den_dir(root);
    let mut locked = BTreeMap::new();
    for (alias, url) in &merged.inputs {
        let out = Command::new("nix")
            .args(["flake", "metadata", "--json", url])
            .output()
            .map_err(|e| format!("failed to run nix for '{alias}': {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "lock failed for '{alias}' ({url}): {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        locked.insert(
            alias.clone(),
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        );
        locked.insert(format!("url:{alias}"), url.clone());
    }
    if !locked.contains_key("nixpkgs") {
        if let Ok(out) = Command::new("nix")
            .args(["flake", "metadata", "--json", "nixpkgs"])
            .output()
        {
            if out.status.success() {
                locked.insert(
                    "nixpkgs".to_string(),
                    String::from_utf8_lossy(&out.stdout).trim().to_string(),
                );
            }
        }
    }
    if !merged.packages.is_empty() {
        let mut solve = Command::new("mvs");
        solve.arg("solve");
        for p in &merged.packages {
            let base = p.split('^').next().unwrap_or(p);
            let pkg_ref = base.split('@').next().unwrap_or(base);
            if let Some((_, name)) = split_pkg_ref(pkg_ref) {
                solve.arg(name);
            }
        }
        if let Ok(out) = solve.output() {
            if out.status.success() {
                locked.insert(
                    "mvs_solve".to_string(),
                    String::from_utf8_lossy(&out.stdout).trim().to_string(),
                );
            }
        }
    }
    locked.insert(
        "packages_hash".to_string(),
        crate::shell::stable_hash_hex(merged.packages.join("\n").as_bytes()),
    );
    fs::create_dir_all(&base_dir).map_err(|e| format!("{}: {e}", base_dir.display()))?;
    let lock_path = base_dir.join("den.lock");
    let tmp_path = base_dir.join("den.lock.tmp");
    let lock_toml = toml::to_string_pretty(&locked).map_err(|e| e.to_string())?;
    fs::write(&tmp_path, lock_toml).map_err(|e| format!("{}: {e}", tmp_path.display()))?;
    fs::rename(&tmp_path, &lock_path).map_err(|e| format!("{}: {e}", lock_path.display()))?;
    Ok((lock_path, locked.len()))
}

pub fn check_lock(merged: &DenManifest, root: Option<&Path>) -> Result<Vec<String>, String> {
    let lock_path = den_dir(root).join("den.lock");
    if !lock_path.exists() {
        return Err(format!("{} not found; run 'den lock'", lock_path.display()));
    }
    let raw = fs::read_to_string(&lock_path).map_err(|e| format!("{}: {e}", lock_path.display()))?;
    let locked: BTreeMap<String, String> =
        toml::from_str(&raw).map_err(|e| format!("{}: {e}", lock_path.display()))?;
    let mut issues: Vec<String> = merged
        .inputs
        .keys()
        .filter(|k| !locked.contains_key(*k))
        .map(|k| format!("missing:{k}"))
        .collect();
    for (alias, url) in &merged.inputs {
        if let Some(locked_url) = locked.get(alias).and_then(|meta| extract_original_url(meta)) {
            if &locked_url != url {
                issues.push(format!("drift:{alias}"));
            }
        }
    }
    for k in locked.keys() {
        if k != "nixpkgs"
            && k != "mvs_solve"
            && k != "packages_hash"
            && !k.starts_with("url:")
            && !merged.inputs.contains_key(k)
        {
            issues.push(format!("stale:{k}"));
        }
    }
    if let Some(saved_pkg_hash) = locked.get("packages_hash") {
        let cur_pkg_hash = crate::shell::stable_hash_hex(merged.packages.join("\n").as_bytes());
        if saved_pkg_hash != &cur_pkg_hash {
            issues.push("drift:packages".to_string());
        }
    }
    if !locked.contains_key("nixpkgs") {
        issues.push("missing:nixpkgs".to_string());
    }
    Ok(issues)
}
