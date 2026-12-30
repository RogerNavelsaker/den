//! CLI surface tests for the `den <domain> <verb>` layout. Each test runs the built `den` binary with an
//! isolated HOME and a throwaway repo, so no nix or network is needed.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

struct Sandbox {
    base: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("den-domains-cli-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home")).unwrap();
        fs::create_dir_all(base.join("work/repo/.den")).unwrap();
        fs::write(base.join("work/repo/.den/den.toml"), "packages = []\n[env]\nDEN_TEST_VAR = \"1\"\n").unwrap();
        Sandbox { base }
    }

    fn repo(&self) -> PathBuf {
        self.base.join("work/repo")
    }

    fn den(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_den"))
            .args(args)
            .current_dir(self.repo())
            .env("HOME", self.base.join("home"))
            .env_remove("DEN_DEFAULT_MANIFEST")
            .output()
            .expect("failed to run den")
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn top_level_shortcuts_are_rejected() {
    let sb = Sandbox::new("shortcuts");
    for old in [
        "init", "allow", "revoke", "deny", "reload", "gc", "show", "search", "edit", "status", "info", "activate",
        "deactivate", "add", "install", "remove", "uninstall", "envs", "exec", "lock", "logs", "run", "up",
        "ps", "down", "doctor", "services", "secrets", "tasks", "scripts", "default", "export", "build", "publish",
        "containerize", "pull", "push", "hook", "completions",
    ] {
        let out = sb.den(&[old]);
        assert!(!out.status.success(), "top-level '{old}' still accepted: {}", stdout(&out));
        assert!(stderr(&out).contains("unrecognized subcommand"), "'{old}': {}", stderr(&out));
    }
}

#[test]
fn help_lists_only_domains() {
    let sb = Sandbox::new("help");
    let out = sb.den(&["--help"]);
    assert!(out.status.success());
    let text = stdout(&out);
    for domain in ["env", "pkg", "input", "hub", "trust", "svc", "task", "secret", "shell"] {
        assert!(text.lines().any(|l| l.trim_start().starts_with(domain)), "domain '{domain}' missing:\n{text}");
    }
}

#[test]
fn base_flags_accept_old_and_new_spellings() {
    let sb = Sandbox::new("base-flags");
    for args in [
        &["--base", "trust", "list"][..],
        &["-B", "trust", "list"],
        &["--default", "trust", "list"],
        &["-D", "trust", "list"],
        &["--no-base", "trust", "list"],
        &["--no-default", "trust", "list"],
    ] {
        let out = sb.den(args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    }
}

#[test]
fn json_is_global_before_or_after_the_verb() {
    let sb = Sandbox::new("json");
    for args in [&["--format", "json", "trust", "list"][..], &["trust", "list", "--format", "json"], &["trust", "--format", "json", "list"]] {
        let out = sb.den(args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        let doc: serde_json::Value = serde_json::from_str(stdout(&out).trim()).expect("trust list --json is not JSON");
        assert_eq!(doc["schema_version"], 1, "{args:?}");
        assert!(doc["environments"].is_array(), "{args:?}");
    }
}

#[test]
fn shell_flag_is_uniform_across_env_verbs() {
    let sb = Sandbox::new("shell");
    let out = sb.den(&["env", "deactivate", "--shell", "fish"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("set -e DEN_TEST_VAR;"), "{}", stdout(&out));

    let out = sb.den(&["env", "deactivate"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("unset DEN_TEST_VAR"), "{}", stdout(&out));

    let out = sb.den(&["env", "deactivate", "--shell", "tcsh"]);
    assert!(!out.status.success(), "unknown shell accepted");
}

#[test]
fn retired_per_verb_flags_are_rejected() {
    let sb = Sandbox::new("retired-flags");
    for args in [&["env", "deactivate", "--fish"][..], &["env", "activate", "--nu"], &["env", "activate", "--fish"]] {
        let out = sb.den(args);
        assert!(!out.status.success(), "{args:?} still accepted");
    }
}

#[test]
fn shell_hook_and_completions_take_shell_kind() {
    let sb = Sandbox::new("shell-domain");
    for shell in ["bash", "zsh", "fish", "nushell"] {
        let out = sb.den(&["shell", "completions", shell]);
        assert!(out.status.success(), "{shell}: {}", stderr(&out));
        assert!(!out.stdout.is_empty(), "{shell}");
    }
    let out = sb.den(&["shell", "completions", "tcsh"]);
    assert!(!out.status.success());
}

#[test]
fn machine_output_flags_are_global_and_preserve_json() {
    let sb = Sandbox::new("machine-output");
    let json = sb.den(&["--format", "json", "trust", "list"]);
    for args in [&["--robot", "trust", "list"][..], &["trust", "list", "--robot"]] {
        let output = sb.den(args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert_eq!(output.stdout, json.stdout);
    }
    let toon = sb.den(&["trust", "list", "--format", "toon"]);
    assert!(toon.status.success(), "{}", stderr(&toon));
    let text = stdout(&toon);
    assert!(text.contains("ok: true"), "{text}");
    assert!(text.contains("environments:"), "{text}");
    let error = sb.den(&["--format", "toon", "--repo", "missing", "trust", "list"]);
    assert!(!error.status.success());
    assert!(stdout(&error).contains("ok: false"));
    let explicit_json = sb.den(&["--format", "toon", "--robot", "trust", "list"]);
    assert_eq!(explicit_json.stdout, json.stdout);
}
