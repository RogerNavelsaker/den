//! Regression tests for shell contracts, task paths, pkg/input validation, fs polish.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Sandbox {
    base: PathBuf,
}

impl Sandbox {
    fn new(name: &str, manifest: &str) -> Self {
        let base = std::env::temp_dir().join(format!("den-batch3-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home")).unwrap();
        let sb = Sandbox { base };
        sb.add_repo("work/repo", manifest);
        sb
    }

    fn add_repo(&self, rel: &str, manifest: &str) {
        fs::create_dir_all(self.base.join(rel).join(".den")).unwrap();
        fs::write(self.base.join(rel).join(".den/den.toml"), manifest).unwrap();
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.base.join(rel)
    }

    fn run_in(&self, dir: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_den"))
            .args(args)
            .current_dir(dir)
            .env("HOME", self.base.join("home"))
            .env_remove("DEN_DEFAULT_MANIFEST")
            .env_remove("EDITOR")
            .output()
            .unwrap()
    }

    fn den(&self, args: &[&str]) -> Output {
        self.run_in(&self.path("work/repo"), args)
    }

    fn allow(&self, rel: &str) {
        let out = self.run_in(&self.path(rel), &["trust", "allow", "-q"]);
        assert!(out.status.success(), "{}", stderr(&out));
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

const HOOKS: &str = "packages = []\n[env]\nA = \"1\"\n[hooks]\non_enter = \"echo it's on\"\non_leave = \"echo bye\"\n";

#[test]
fn fish_wraps_hooks_in_sh() {
    let sb = Sandbox::new("fish", HOOKS);
    sb.allow("work/repo");
    let out = sb.den(&["env", "activate", "--shell", "fish"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let o = stdout(&out);
    assert!(o.contains("sh -c 'echo it'\\''s on';"), "{o}");
    let out = sb.den(&["env", "deactivate", "--shell", "fish"]);
    let o = stdout(&out);
    assert!(o.contains("sh -c 'echo bye';"), "{o}");
    assert!(!o.lines().any(|l| l == "echo bye"), "{o}");
}

#[test]
fn task_with_relative_repo_runs_scripts_and_justfile_and_lists() {
    let sb = Sandbox::new("task", "packages = []\n[scripts]\nhello = \"echo script-ran\"\n");
    sb.allow("work/repo");
    let work = sb.path("work");
    let out = sb.run_in(&work, &["-r", "repo", "task", "run", "hello"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("script-ran"));

    // `just --list` is only consulted when a justfile exists; scripts listed otherwise.
    let out = sb.run_in(&work, &["-r", "repo", "task", "list", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["scripts"], serde_json::json!(["hello"]), "{v}");
    assert_eq!(v["recipes"], serde_json::json!([]));
    let out = sb.run_in(&work, &["-r", "repo", "task", "list"]);
    assert!(stdout(&out).contains("hello"), "{}", stdout(&out));
}

#[test]
fn task_with_relative_repo_finds_justfile_once() {
    if Command::new("just").arg("--version").output().is_err() {
        return;
    }
    let sb = Sandbox::new("task-just", "packages = []\n");
    fs::write(sb.path("work/repo/.den/justfile"), "build:\n\t@echo just-ran\n").unwrap();
    sb.allow("work/repo");
    let work = sb.path("work");
    let out = sb.run_in(&work, &["-r", "repo", "task", "run", "build"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("just-ran"));
    let out = sb.run_in(&work, &["-r", "repo", "task", "list", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["recipes"], serde_json::json!(["build"]), "{v}");
}

#[test]
fn pkg_add_validates_input_alias_and_input_add_validates_args() {
    let sb = Sandbox::new("add", "packages = []\n[inputs]\nnx = \"github:o/multiverse\"\n");
    let out = sb.den(&["pkg", "add", "bogus.hello"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("unknown input 'bogus'"), "{}", stderr(&out));
    assert!(sb.den(&["pkg", "add", "nx.hello"]).status.success());

    let out = sb.den(&["input", "add", "ok", ""]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("invalid input URL"), "{}", stderr(&out));
    let out = sb.den(&["input", "add", "x", "--", "-bad"]);
    assert!(!out.status.success());
    let out = sb.den(&["input", "add", "bad alias", "github:o/r"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("invalid input alias"), "{}", stderr(&out));
}

#[test]
fn pkg_add_keeps_existing_array_comments() {
    let sb = Sandbox::new(
        "comments",
        "packages = [\n  # keep me\n  \"nx.a\", # trailing\n  \"nx.b\",\n]\n[inputs]\nnx = \"github:o/multiverse\"\n",
    );
    assert!(sb.den(&["pkg", "add", "nx.c"]).status.success());
    let raw = fs::read_to_string(sb.path("work/repo/.den/den.toml")).unwrap();
    assert!(raw.contains("  # keep me\n  \"nx.a\", # trailing\n  \"nx.b\","), "{raw}");
    assert!(raw.contains("\"nx.c\""), "{raw}");
}

#[test]
fn pkg_remove_not_found_exits_1_in_json_and_text() {
    let sb = Sandbox::new("rm", "packages = []\n");
    let out = sb.den(&["pkg", "remove", "nx.nope"]);
    assert_eq!(out.status.code(), Some(1));
    let out = sb.den(&["--json", "pkg", "remove", "nx.nope"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stdout(&out).contains("\"removed\":false"), "{}", stdout(&out));
}

#[test]
fn gc_removes_broken_gc_root_symlink() {
    let sb = Sandbox::new("gc", "packages = []\n");
    let link = sb.path("work/repo/.den/.gc-root");
    std::os::unix::fs::symlink("/nonexistent/den-target", &link).unwrap();
    let out = sb.den(&["env", "gc"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(link.symlink_metadata().is_err());
}

#[test]
fn ambiguous_named_env_is_an_error() {
    let sb = Sandbox::new("amb", "packages = []\n");
    sb.add_repo("a/proj", "packages = []\n");
    sb.add_repo("b/proj", "packages = []\n");
    sb.allow("a/proj");
    sb.allow("b/proj");
    let out = sb.run_in(&sb.base, &["-r", "proj", "env", "status"]);
    assert!(!out.status.success());
    let e = stderr(&out);
    assert!(e.contains("ambiguous") && e.contains("a/proj") && e.contains("b/proj"), "{e}");
}

#[test]
fn lock_check_reports_issues() {
    let sb = Sandbox::new("lock", "packages = []\n[inputs]\nnx = \"github:o/multiverse\"\n");
    fs::write(sb.path("work/repo/.den/den.lock"), "stale_key = \"x\"\n").unwrap();
    sb.allow("work/repo");
    let out = sb.den(&["--json", "input", "lock", "--check"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert!(v["issues"].is_array() && v["missing"].is_array(), "{v}");
    let out = sb.den(&["input", "lock", "--check"]);
    let e = stderr(&out);
    assert!(e.contains("issues:") && !e.contains("missing inputs:"), "{e}");
}

fn fake_nix(sb: &Sandbox) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let bin = sb.path("fakebin");
    fs::create_dir_all(&bin).unwrap();
    let log = sb.path("nix-calls");
    let nix = bin.join("nix");
    let script = format!(
        "#!/bin/sh\necho \"$*\" >> {}\necho '{{\"locked\":{{\"type\":\"github\",\"rev\":\"abc\",\"narHash\":\"sha256-x\",\"url\":\"github:o/r/abc\"}}}}'\n",
        log.display()
    );
    fs::write(&nix, script).unwrap();
    fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

fn den_with_nix(sb: &Sandbox, bin: &Path, args: &[&str]) -> Output {
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    Command::new(env!("CARGO_BIN_EXE_den"))
        .args(args)
        .current_dir(sb.path("work/repo"))
        .env("HOME", sb.path("home"))
        .env("PATH", path)
        .env_remove("DEN_DEFAULT_MANIFEST")
        .output()
        .unwrap()
}

#[test]
fn input_lock_preserves_matching_entries_but_update_reresolves() {
    let sb = Sandbox::new("lockupd", "packages = []\n[inputs]\nnx = \"github:o/r\"\n");
    sb.allow("work/repo");
    let (bin, log) = fake_nix(&sb);
    assert!(den_with_nix(&sb, &bin, &["-q", "input", "update"]).status.success());
    let first = fs::read_to_string(&log).unwrap().lines().count();
    assert!(first >= 1);
    // lock: nothing to resolve for nx or nixpkgs.
    let out = den_with_nix(&sb, &bin, &["-q", "input", "lock"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), first, "lock re-resolved");
    // update: resolves again.
    assert!(den_with_nix(&sb, &bin, &["-q", "input", "update"]).status.success());
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), first * 2);
    // changed manifest URL => lock re-resolves only that input.
    sb.add_repo("work/repo", "packages = []\n[inputs]\nnx = \"github:o/other\"\n");
    sb.allow("work/repo");
    assert!(den_with_nix(&sb, &bin, &["-q", "input", "lock"]).status.success());
    let calls = fs::read_to_string(&log).unwrap();
    assert_eq!(calls.lines().count(), first * 2 + 1);
    assert!(calls.lines().last().unwrap().contains("github:o/other"));
}

#[test]
fn base_conflicts_with_no_base() {
    let sb = Sandbox::new("conflict", "packages = []\n");
    let out = sb.den(&["--base", "--no-base", "env", "status"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("cannot be used with"), "{}", stderr(&out));
}

#[test]
fn deactivate_removes_activated_path_entry() {
    let sb = Sandbox::new("deact", "packages = []\n");
    sb.allow("work/repo");
    let out = Command::new(env!("CARGO_BIN_EXE_den"))
        .args(["env", "deactivate", "--shell", "bash"])
        .current_dir(sb.path("work/repo"))
        .env("HOME", sb.path("home"))
        .env("PATH", "/nix/store/x-env/bin:/usr/bin")
        .env("DEN_PATH_ADDED", "/nix/store/x-env/bin")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let o = stdout(&out);
    assert!(o.contains("export PATH='/usr/bin'") || o.contains("export PATH=/usr/bin"), "{o}");
    assert!(o.contains("unset DEN_PATH_ADDED"), "{o}");
}
