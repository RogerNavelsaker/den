use std::env;
use std::path::Path;
use std::process::{ExitCode, ExitStatus};
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;

use sha2::{Digest, Sha256};

pub fn stable_hash_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let res = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in res {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn is_valid_env_key(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn is_valid_service_name(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn format_duration(d: Duration) -> String {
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

pub fn is_agent_or_ci() -> bool {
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

pub fn worktree_den_host(root: Option<&Path>) -> String {
    let path_str = match root {
        Some(r) => r.to_string_lossy().into_owned(),
        None => env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };
    let hex = stable_hash_hex(path_str.as_bytes());
    let v = u64::from_str_radix(&hex[..16], 16).unwrap_or(0);
    let o3 = ((v >> 8) % 250) + 1;
    let o4 = (v % 250) + 1;
    format!("127.0.{o3}.{o4}")
}

pub fn exit_code_from_status(status: ExitStatus) -> ExitCode {
    if let Some(code) = status.code() {
        return ExitCode::from((code & 0xff) as u8);
    }
    #[cfg(unix)]
    if let Some(sig) = status.signal() {
        return ExitCode::from(((128 + sig) & 0xff) as u8);
    }
    ExitCode::from(1)
}

/// `pid` must be decimal digits for a non-zero `u32` (never `0`/`-1`, which `kill` treats as groups).
pub fn parse_pid(pid: &str) -> Option<u32> {
    let pid = pid.trim();
    if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    pid.parse::<u32>().ok().filter(|p| *p != 0)
}

pub fn is_pid_alive(pid: &str) -> bool {
    let Some(pid) = parse_pid(pid) else {
        return false;
    };
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// First executable named `name` on `PATH`, if any.
pub fn find_in_path(name: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let paths = env::var_os("PATH")?;
    env::split_paths(&paths).map(|d| d.join(name)).find(|p| {
        p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

/// Nushell double-quoted string literal.
pub fn nu_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Nushell: set the env record, then run `on_enter` (a POSIX snippet) through `sh`.
/// Native `[profile].nu` code is appended verbatim.
pub fn render_activate_nu(env: &std::collections::BTreeMap<String, String>, on_enter: Option<&str>, profile_nu: Option<&str>) -> String {
    // Nushell wants PATH as a list; split the colon-joined value on the platform separator.
    let fields: Vec<String> = env
        .iter()
        .map(|(k, v)| {
            if k == "PATH" {
                format!("{}: ({} | split row (char esep))", nu_quote(k), nu_quote(v))
            } else {
                format!("{}: {}", nu_quote(k), nu_quote(v))
            }
        })
        .collect();
    let mut out = format!("load-env {{{}}}\n", fields.join(", "));
    if let Some(hook) = on_enter {
        out.push_str(&format!("^sh -c {}\n", nu_quote(hook)));
    }
    push_native(&mut out, profile_nu);
    out
}

/// Append native shell code verbatim, newline-terminated; no-op for `None`/empty.
pub fn push_native(out: &mut String, code: Option<&str>) {
    if let Some(code) = code.filter(|c| !c.is_empty()) {
        out.push_str(code);
        if !code.ends_with('\n') {
            out.push('\n');
        }
    }
}

/// rc script body: source `orig_rc` if it exists, run `on_enter` through `sh`, then native profile snippets.
fn rc_script(orig_rc: &str, on_enter: Option<&str>, natives: &[Option<&str>]) -> String {
    let mut out = format!("[ -f {q} ] && . {q}\n", q = shell_quote(orig_rc));
    if let Some(h) = on_enter.filter(|h| !h.is_empty()) {
        out.push_str(&format!("sh -c {}\n", shell_quote(h)));
    }
    for n in natives {
        push_native(&mut out, *n);
    }
    out
}

/// `--rcfile` body for an interactive bash spawned by `den env shell`.
pub fn bash_rcfile(home: &str, on_enter: Option<&str>, common: Option<&str>, bash: Option<&str>) -> String {
    rc_script(&format!("{home}/.bashrc"), on_enter, &[common, bash])
}

/// `.zshrc` body under a temporary `ZDOTDIR`; `orig_zdotdir` falls back to `home`.
pub fn zsh_rcfile(orig_zdotdir: Option<&str>, home: &str, on_enter: Option<&str>, common: Option<&str>, zsh: Option<&str>) -> String {
    let dir = orig_zdotdir.filter(|d| !d.is_empty()).unwrap_or(home);
    rc_script(&format!("{dir}/.zshrc"), on_enter, &[common, zsh])
}

/// fish `-C` init command: `on_enter` through `sh`, then native fish code.
pub fn fish_init(on_enter: Option<&str>, fish: Option<&str>) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(h) = on_enter.filter(|h| !h.is_empty()) {
        parts.push(format!("sh -c {}", shell_quote(h)));
    }
    if let Some(f) = fish.filter(|f| !f.is_empty()) {
        parts.push(f.to_string());
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// nu `-e` init command: `on_enter` through `^sh`, then native nu code.
pub fn nu_init(on_enter: Option<&str>, nu: Option<&str>) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(h) = on_enter.filter(|h| !h.is_empty()) {
        parts.push(format!("^sh -c {}", nu_quote(h)));
    }
    if let Some(n) = nu.filter(|n| !n.is_empty()) {
        parts.push(n.to_string());
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// `path` with every entry equal to `added` removed; `None` when nothing needs changing.
pub fn path_without_added(path: Option<&str>, added: Option<&str>) -> Option<String> {
    let (path, added) = (path?, added.filter(|a| !a.is_empty())?);
    path.split(':').any(|p| p == added).then(|| path.split(':').filter(|p| *p != added).collect::<Vec<_>>().join(":"))
}

/// Nushell: hide each key, then run `on_leave` through `sh` when allowed.
pub fn render_deactivate_nu<'a>(keys: impl Iterator<Item = &'a String>, restored_path: Option<&str>, on_leave: Option<&str>) -> String {
    let mut out = String::new();
    if let Some(p) = restored_path {
        out.push_str(&format!("load-env {{\"PATH\": ({} | split row (char esep))}}\n", nu_quote(p)));
    }
    out.push_str("hide-env -i DEN_PATH_ADDED\nhide-env -i DEN_HOST\nhide-env -i DEN_KEYS\n");
    for k in keys {
        out.push_str(&format!("hide-env -i {}\n", nu_quote(k)));
    }
    if let Some(hook) = on_leave {
        out.push_str(&format!("^sh -c {}\n", nu_quote(hook)));
    }
    out
}

/// Shell snippet that installs the direnv hook for `shell` (`bash`, `zsh`, `fish`, `nu`).
pub fn direnv_hook_snippet(shell: &str) -> String {
    match shell {
        "fish" => "direnv hook fish | source\n".to_string(),
        "nu" => concat!(
            "$env.config = ($env.config | upsert hooks.pre_prompt (\n",
            "    ($env.config.hooks?.pre_prompt? | default []) | append {||\n",
            "        if (which direnv | is-empty) { return }\n",
            "        let d = (direnv export json | from json | default {})\n",
            "        for k in ($d | columns) { if ($d | get $k) == null { hide-env -i $k } }\n",
            "        let keep = ($d | columns | where {|k| ($d | get $k) != null })\n",
            "        if not ($keep | is-empty) {\n",
            "            mut values = ($d | select ...$keep)\n",
            "            if 'PATH' in $keep { $values = ($values | update PATH ($values.PATH | split row (char esep))) }\n",
            "            load-env $values\n",
            "        }\n",
            "    }\n",
            "))\n"
        )
        .to_string(),
        other => format!("eval \"$(direnv hook {other})\"\n"),
    }
}

/// One dotenv line value: bare when safe, else double-quoted with `\\`, `"`, `$`, backtick and newlines escaped.
pub fn dotenv_value(v: &str) -> String {
    let safe = !v.is_empty()
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b));
    if safe {
        return v.to_string();
    }
    let mut out = String::with_capacity(v.len() + 2);
    out.push('"');
    for c in v.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '$' => out.push_str("\\$"),
            '`' => out.push_str("\\`"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn pid_parsing_rejects_zero_negative_and_garbage() {
        assert_eq!(parse_pid("1234\n"), Some(1234));
        for bad in ["", "0", "-1", "12 3", "1;ls", "99999999999"] {
            assert_eq!(parse_pid(bad), None, "{bad}");
        }
        assert!(!is_pid_alive("0"));
    }

    #[test]
    fn dotenv_values_are_escaped() {
        assert_eq!(dotenv_value("plain/path-1.2"), "plain/path-1.2");
        assert_eq!(dotenv_value("a b"), "\"a b\"");
        assert_eq!(dotenv_value("x#y"), "\"x#y\"");
        assert_eq!(dotenv_value("$HOME"), "\"\\$HOME\"");
        assert_eq!(dotenv_value("say \"hi\"\nbye"), "\"say \\\"hi\\\"\\nbye\"");
        assert_eq!(dotenv_value(""), "\"\"");
    }

    #[test]
    fn nu_output_loads_env_and_runs_hooks() {
        let mut env = BTreeMap::new();
        env.insert("A".to_string(), "x \"y\"\n".to_string());
        let out = render_activate_nu(&env, Some("echo hi"), None);
        assert_eq!(out, "load-env {\"A\": \"x \\\"y\\\"\\n\"}\n^sh -c \"echo hi\"\n");
        let keys = vec!["A".to_string()];
        let out = render_deactivate_nu(keys.iter(), None, Some("echo bye"));
        assert!(out.contains("hide-env -i DEN_HOST\n"));
        assert!(out.contains("hide-env -i \"A\"\n"));
        assert!(out.ends_with("^sh -c \"echo bye\"\n"));
        assert!(!out.contains("unset"));
    }

    #[test]
    fn nu_profile_is_emitted_verbatim_after_hook() {
        let env = BTreeMap::new();
        let out = render_activate_nu(&env, Some("echo hi"), Some("alias ll = ls -l"));
        assert!(out.ends_with("^sh -c \"echo hi\"\nalias ll = ls -l\n"), "{out}");
        let mut s = String::new();
        push_native(&mut s, Some("a\n"));
        push_native(&mut s, Some(""));
        push_native(&mut s, None);
        assert_eq!(s, "a\n");
    }

    #[test]
    fn path_without_added_strips_only_the_added_entry() {
        assert_eq!(path_without_added(Some("/s/bin:/usr/bin"), Some("/s/bin")).as_deref(), Some("/usr/bin"));
        assert_eq!(path_without_added(Some("/usr/bin"), Some("/s/bin")), None);
        assert_eq!(path_without_added(Some("/s/bin:/usr/bin"), None), None);
    }

    #[test]
    fn nu_deactivate_restores_path() {
        let out = render_deactivate_nu(std::iter::empty(), Some("/usr/bin"), None);
        assert!(out.starts_with("load-env {\"PATH\": (\"/usr/bin\" | split row (char esep))}\n"));
        assert!(out.contains("hide-env -i DEN_PATH_ADDED\n"));
    }

    #[test]
    fn rc_and_init_snippets_run_hook_via_sh_then_profile() {
        let b = bash_rcfile("/h", Some("echo 'x'"), Some("C"), Some("B"));
        assert_eq!(b, "[ -f '/h/.bashrc' ] && . '/h/.bashrc'\nsh -c 'echo '\\''x'\\'''\nC\nB\n");
        let z = zsh_rcfile(Some("/z"), "/h", None, None, Some("Z"));
        assert_eq!(z, "[ -f '/z/.zshrc' ] && . '/z/.zshrc'\nZ\n");
        assert!(zsh_rcfile(None, "/h", None, None, None).contains("'/h/.zshrc'"));
        assert_eq!(fish_init(Some("a"), Some("set -x A 1")).as_deref(), Some("sh -c 'a'; set -x A 1"));
        assert_eq!(nu_init(Some("a"), Some("$env.A = 1")).as_deref(), Some("^sh -c \"a\"; $env.A = 1"));
        assert_eq!(fish_init(None, Some("")), None);
        assert_eq!(nu_init(None, None), None);
    }

    #[test]
    fn nu_path_is_a_list() {
        let mut env = BTreeMap::new();
        env.insert("PATH".to_string(), "/a/bin:/usr/bin".to_string());
        let out = render_activate_nu(&env, None, None);
        assert_eq!(out, "load-env {\"PATH\": (\"/a/bin:/usr/bin\" | split row (char esep))}\n");
    }

    #[test]
    fn nu_hook_hides_null_vars() {
        let h = direnv_hook_snippet("nu");
        assert!(h.contains("hide-env -i $k"), "{h}");
        assert!(h.contains("== null"), "{h}");
    }

    #[test]
    fn nu_hook_loads_only_nonempty_records_and_splits_path() {
        let hook = direnv_hook_snippet("nu");
        assert!(hook.contains("if not ($keep | is-empty)"));
        assert!(hook.contains("$values.PATH | split row (char esep)"));
    }

    #[test]
    fn hook_snippets_are_shell_specific() {
        assert_eq!(direnv_hook_snippet("fish"), "direnv hook fish | source\n");
        assert!(direnv_hook_snippet("nu").contains("pre_prompt"));
        assert!(!direnv_hook_snippet("nu").contains("eval"));
        assert_eq!(direnv_hook_snippet("zsh"), "eval \"$(direnv hook zsh)\"\n");
    }
}
