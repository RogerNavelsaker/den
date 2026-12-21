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
    let v = u64::from_str_radix(&hex, 16).unwrap_or(0);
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

pub fn hook_script(shell: &str) -> &'static str {
    match shell {
        "bash" => concat!(
            "_den_hook() {\n",
            "  local root=\"$PWD\"\n",
            "  while [ \"$root\" != \"/\" ] && [ ! -f \"$root/.den/den.toml\" ]; do root=\"$(dirname \"$root\")\"; done\n",
            "  if [ -f \"$root/.den/den.toml\" ]; then\n",
            "    if [ \"${DEN_ROOT:-}\" != \"$root\" ]; then\n",
            "      [ -n \"${DEN_ROOT:-}\" ] && eval \"$(den deactivate 2>/dev/null)\"\n",
            "      export DEN_ROOT=\"$root\"\n",
            "    fi\n",
            "    eval \"$(den activate --if-allowed --async)\"\n",
            "  elif [ -n \"${DEN_ROOT:-}\" ]; then\n",
            "    eval \"$(den deactivate 2>/dev/null)\"\n",
            "    unset DEN_ROOT\n",
            "  fi\n",
            "}\n",
            "case \";${PROMPT_COMMAND:-};\" in *\";_den_hook;\"*) ;; *) PROMPT_COMMAND=\"_den_hook;${PROMPT_COMMAND:-}\" ;; esac"
        ),
        "zsh" => concat!(
            "_den_hook() {\n",
            "  local root=\"$PWD\"\n",
            "  while [[ \"$root\" != \"/\" && ! -f \"$root/.den/den.toml\" ]]; do root=\"${root:h}\"; done\n",
            "  if [[ -f \"$root/.den/den.toml\" ]]; then\n",
            "    if [[ \"${DEN_ROOT:-}\" != \"$root\" ]]; then\n",
            "      [[ -n \"${DEN_ROOT:-}\" ]] && eval \"$(den deactivate 2>/dev/null)\"\n",
            "      export DEN_ROOT=\"$root\"\n",
            "    fi\n",
            "    eval \"$(den activate --if-allowed --async)\"\n",
            "  elif [[ -n \"${DEN_ROOT:-}\" ]]; then\n",
            "    eval \"$(den deactivate 2>/dev/null)\"\n",
            "    unset DEN_ROOT\n",
            "  fi\n",
            "}\n",
            "(( ${precmd_functions[(Ie)_den_hook]} )) || precmd_functions+=(_den_hook)"
        ),
        "fish" => concat!(
            "function _den_hook --on-variable PWD\n",
            "  set -l root $PWD\n",
            "  while test \"$root\" != \"/\"; and not test -f \"$root/.den/den.toml\"; set root (dirname $root); end\n",
            "  if test -f \"$root/.den/den.toml\"\n",
            "    if test \"$DEN_ROOT\" != \"$root\"\n",
            "      if set -q DEN_ROOT; den deactivate 2>/dev/null | source; end\n",
            "      set -gx DEN_ROOT \"$root\"\n",
            "    end\n",
            "    den activate --if-allowed --async --fish | source\n",
            "  else if set -q DEN_ROOT\n",
            "    den deactivate 2>/dev/null | source\n",
            "    set -e DEN_ROOT\n",
            "  end\n",
            "end"
        ),
        "nu" => "$env.config.hooks.env_change.PWD = ($env.config.hooks.env_change.PWD | default [] | append {|_, _| let out = (^den activate --if-allowed --async --nu | str trim); if ($out | is-not-empty) { $out | from json | load-env } })",
        _ => "",
    }
}
