//! Regression tests for shell output, global flags, pkg commands, doctor, and path/allow-file polish.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Sandbox {
    base: PathBuf,
}

impl Sandbox {
    fn new(name: &str, manifest: &str) -> Self {
        let base = std::env::temp_dir().join(format!("den-batch2-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home")).unwrap();
        fs::create_dir_all(base.join("work/repo/.den")).unwrap();
        fs::write(base.join("work/repo/.den/den.toml"), manifest).unwrap();
        Sandbox { base }
    }

    fn home(&self) -> PathBuf {
        self.base.join("home")
    }

    fn repo(&self) -> PathBuf {
        self.base.join("work/repo")
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_den"));
        c.args(args)
            .current_dir(self.repo())
            .env("HOME", self.home())
            .env_remove("DEN_DEFAULT_MANIFEST")
            .env_remove("EDITOR");
        c
    }

    fn den(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn allowed(&self, args: &[&str]) -> Output {
        let out = self.den(&["--quiet", "trust", "allow"]);
        assert!(out.status.success(), "{}", stderr(&out));
        self.den(args)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

const BASIC: &str = "packages = []\n[env]\nA = \"x y\"\nB = \"$HOME #c\"\nC = \"q\\\"uote\"\n";

#[test]
fn shell_hook_is_shell_specific() {
    let sb = Sandbox::new("hook", BASIC);
    assert_eq!(stdout(&sb.den(&["shell", "hook", "fish"])), "direnv hook fish | source\n");
    let nu = stdout(&sb.den(&["shell", "hook", "nu"]));
    assert!(nu.contains("pre_prompt") && !nu.contains("eval"), "{nu}");
    assert_eq!(stdout(&sb.den(&["shell", "hook", "zsh"])), "eval \"$(direnv hook zsh)\"\n");
}

#[test]
fn nu_activate_and_deactivate_emit_nushell() {
    let sb = Sandbox::new(
        "nu",
        "packages = []\n[env]\nA = \"1\"\n[hooks]\non_enter = \"echo enter\"\non_leave = \"echo leave\"\n",
    );
    let out = sb.allowed(&["--quiet", "env", "activate", "--shell", "nu"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("load-env {"), "{text}");
    assert!(text.contains("^sh -c \"echo enter\""), "{text}");
    let out = sb.den(&["env", "deactivate", "--shell", "nu"]);
    let text = stdout(&out);
    assert!(text.contains("hide-env -i \"A\"") && text.contains("hide-env -i DEN_HOST"), "{text}");
    assert!(text.contains("^sh -c \"echo leave\""), "{text}");
    assert!(!text.contains("unset"), "{text}");
}

#[test]
fn export_quotes_dotenv_and_honors_global_json() {
    let sb = Sandbox::new("export", BASIC);
    let out = sb.allowed(&["env", "export"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("A=\"x y\"\n"), "{text}");
    assert!(text.contains("B=\"\\$HOME #c\"\n"), "{text}");
    assert!(text.contains("C=\"q\\\"uote\"\n"), "{text}");
    let out = sb.den(&["--format", "json", "env", "export"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["data"]["env"]["A"], "x y");
    assert!(!sb.den(&["env", "export", "yaml"]).status.success());
}

#[test]
fn locked_only_applies_to_environment_commands() {
    let sb = Sandbox::new("locked", BASIC);
    let out = sb.den(&["--locked", "--quiet", "trust", "allow"]);
    assert!(out.status.success(), "trust allow blocked by --locked: {}", stderr(&out));
    let out = sb.den(&["--locked", "shell", "hook", "bash"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = sb.den(&["--locked", "env", "export"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("--locked failed"), "{}", stderr(&out));
    let out = sb.den(&["--locked", "--format", "json", "env", "export"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert!(v["error"]["message"].as_str().unwrap().contains("--locked failed"), "{v}");
}

#[test]
fn quiet_silences_status_and_revoke_reports_accurately() {
    let sb = Sandbox::new("quiet", BASIC);
    let out = sb.den(&["--quiet", "trust", "allow"]);
    assert!(out.status.success() && stdout(&out).is_empty(), "{}", stdout(&out));
    let out = sb.den(&["--format", "json", "trust", "revoke"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["data"]["revoked"], true);
    let out = sb.den(&["--format", "json", "trust", "revoke"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["data"]["revoked"], false);
    let out = sb.den(&["trust", "revoke"]);
    assert!(stdout(&out).contains("nothing to revoke"), "{}", stdout(&out));
    assert!(sb.den(&["--quiet", "trust", "revoke"]).stdout.is_empty());
}

#[test]
fn json_errors_for_gate_failures() {
    let sb = Sandbox::new("json-gate", BASIC);
    let out = sb.den(&["--format", "json", "pkg", "show", "nx.hello"]);
    assert_eq!(out.status.code(), Some(3));
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert!(v["error"]["message"].is_string(), "{v}");
}

#[test]
fn pkg_show_rejects_unknown_alias_and_search_needs_configured_input() {
    let sb = Sandbox::new("pkg", BASIC);
    let out = sb.allowed(&["pkg", "show", "nope.hello@abc1234"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("unknown input 'nope'"), "{}", stderr(&out));
    let out = sb.den(&["pkg", "search", "ripgrep"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("no configured input"), "{}", stderr(&out));
    let out = sb.den(&["pkg", "add", "--search", "ripgrep"]);
    assert!(stderr(&out).contains("no configured input"), "{}", stderr(&out));
}

#[test]
fn pkg_search_propagates_manifest_errors() {
    let sb = Sandbox::new("pkg-bad", BASIC);
    let out = sb.allowed(&["pkg", "search", "x"]);
    assert!(stderr(&out).contains("no configured input"));
    fs::write(sb.repo().join(".den/den.toml"), "packages = [").unwrap();
    // Trust records the broken file's digest, so the gate passes and the parse error must surface.
    let _ = sb.den(&["--quiet", "trust", "allow"]);
    let out = sb.den(&["pkg", "search", "x"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("den.toml"), "{}", stderr(&out));
}

#[test]
fn doctor_fails_when_required_tools_missing() {
    let sb = Sandbox::new("doctor", BASIC);
    let out = sb.cmd(&["--format", "json", "env", "doctor"]).env("PATH", "").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["data"]["direnv"], false);
}

#[test]
fn doctor_detects_den_dir_justfile() {
    let sb = Sandbox::new("doctor-just", BASIC);
    fs::write(sb.repo().join(".den/justfile"), "x:\n\ttrue\n").unwrap();
    let out = sb.cmd(&["--format", "json", "env", "doctor"]).env("PATH", "").output().unwrap();
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let just = v["data"]["checks"].as_array().unwrap().iter().find(|c| c["name"] == "just").unwrap();
    assert_eq!(just["configured"], true);
}

#[test]
fn repo_flag_rejects_unknown_name() {
    let sb = Sandbox::new("repo-typo", BASIC);
    let out = sb.den(&["-r", "no-such-env", "env", "status"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("neither an existing path nor a named den environment"), "{}", stderr(&out));
    let out = sb.den(&["-r", ".", "env", "status"]);
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn empty_editor_falls_back_to_vi() {
    let sb = Sandbox::new("editor", BASIC);
    let bin = sb.base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let marker = sb.base.join("vi-ran");
    let vi = bin.join("vi");
    fs::write(&vi, format!("#!/bin/sh\n: > {}\n", marker.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&vi, fs::Permissions::from_mode(0o755)).unwrap();
    // Hermetic PATH: only the temp bin dir, holding the fake `vi` and a `sh` link (den runs the editor via `sh -c`).
    std::os::unix::fs::symlink("/bin/sh", bin.join("sh")).unwrap();
    let path = bin.display().to_string();
    let out = sb.cmd(&["env", "edit"]).env("EDITOR", "").env("PATH", path).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(Path::new(&marker).exists());
}

#[test]
fn include_expands_tilde_via_home() {
    let sb = Sandbox::new("tilde", "packages = []\ninclude = [\"~/inc.toml\"]\n");
    fs::write(sb.home().join("inc.toml"), "[env]\nFROM_INC = \"yes\"\n").unwrap();
    let out = sb.allowed(&["--format", "json", "env", "export"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["data"]["env"]["FROM_INC"], "yes");
}

#[test]
fn no_default_repo_trust_ignores_global_default_edits() {
    let sb = Sandbox::new("no-default", "packages = []\nno_default = true\n");
    fs::create_dir_all(sb.home().join(".den")).unwrap();
    fs::write(sb.home().join(".den/den.toml"), "packages = []\n").unwrap();
    let out = sb.den(&["--quiet", "trust", "allow"]);
    assert!(out.status.success(), "{}", stderr(&out));
    fs::write(sb.home().join(".den/den.toml"), "packages = []\n[env]\nX = \"changed\"\n").unwrap();
    let out = sb.den(&["env", "export"]);
    assert!(!stderr(&out).contains("trust allow"), "{}", stderr(&out));
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn allow_file_is_written_without_leftover_temp_files() {
    let sb = Sandbox::new("atomic", BASIC);
    assert!(sb.den(&["--quiet", "trust", "allow"]).status.success());
    assert!(sb.den(&["--quiet", "trust", "revoke"]).status.success());
    let names: Vec<String> = fs::read_dir(sb.home().join(".config/den"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["allowed"], "{names:?}");
}
