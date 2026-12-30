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
        let out = self.run_in(&self.path(rel), &["--quiet", "trust", "allow"]);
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
    let out = sb.run_in(&work, &["-r", "repo", "--format", "json", "task", "list"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["data"]["scripts"], serde_json::json!(["hello"]), "{v}");
    assert_eq!(v["data"]["recipes"], serde_json::json!([]));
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
    let out = sb.run_in(&work, &["-r", "repo", "--format", "json", "task", "list"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["data"]["recipes"], serde_json::json!(["build"]), "{v}");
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
    let out = sb.den(&["--format", "json", "pkg", "remove", "nx.nope"]);
    assert_eq!(out.status.code(), Some(1));
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["ok"], false, "{v}");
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
    let out = sb.den(&["--format", "json", "input", "lock", "--check"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["ok"], false, "{v}");
    let msg = v["error"]["message"].as_str().unwrap_or("");
    assert!(msg.contains("issues:"), "{v}");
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
    assert!(den_with_nix(&sb, &bin, &["--quiet", "input", "update"]).status.success());
    let first = fs::read_to_string(&log).unwrap().lines().count();
    assert!(first >= 1);
    // lock: nothing to resolve for nx or nixpkgs.
    let out = den_with_nix(&sb, &bin, &["--quiet", "input", "lock"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), first, "lock re-resolved");
    // update: resolves again.
    assert!(den_with_nix(&sb, &bin, &["--quiet", "input", "update"]).status.success());
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), first * 2);
    // changed manifest URL => lock re-resolves only that input.
    sb.add_repo("work/repo", "packages = []\n[inputs]\nnx = \"github:o/other\"\n");
    sb.allow("work/repo");
    assert!(den_with_nix(&sb, &bin, &["--quiet", "input", "lock"]).status.success());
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

#[test]
fn service_logs_passes_configuration_before_subcommand() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new("logs-args", "packages = []\n");
    let bin = sb.path("bin");
    fs::create_dir_all(&bin).unwrap();
    let exe = bin.join("process-compose");
    fs::write(&exe, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
    fs::set_permissions(exe, fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_den"))
        .args(["svc", "logs", "web", "--follow"]).current_dir(sb.path("work/repo"))
        .env("HOME", sb.path("home")).env("PATH", bin).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let lines: Vec<_> = stdout(&out).lines().map(str::to_string).collect();
    assert_eq!(lines[0], "-f");
    assert!(lines[1].ends_with(".den/process-compose.yaml"));
    assert_eq!(&lines[2..], ["process", "logs", "--", "web", "--follow"]);
}

#[test]
fn fish_path_and_recorded_keys_survive_manifest_changes() {
    let sb = Sandbox::new("fish-path-keys", "packages = []\n[env]\nPATH = '/first:/second'\nFOO = 'x'\n");
    sb.allow("work/repo");
    let out = sb.den(&["env", "activate", "--shell", "fish"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("set -gx PATH '/first' '/second';"), "{}", stdout(&out));
    let out = Command::new(env!("CARGO_BIN_EXE_den"))
        .args(["env", "deactivate", "--shell", "fish"]).current_dir(sb.path("work/repo"))
        .env("HOME", sb.path("home")).env("DEN_KEYS", "OLD:PATH").output().unwrap();
    assert!(stdout(&out).contains("set -e OLD;"));
    assert!(!stdout(&out).contains("set -e PATH;"));
}

#[test]
fn locked_run_uses_the_locked_multiverse_executable() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new("locked-run", "packages = []\n[inputs]\nnx = 'github:o/multiverse'\n");
    let bin = sb.path("bin");
    fs::create_dir_all(&bin).unwrap();
    let exe = bin.join("nix");
    let log = sb.path("nix-args");
    fs::write(&exe, format!("#!/bin/sh\nif [ \"$1\" = flake ]; then echo '{{\"locked\":{{\"url\":\"github:o/multiverse/abc\",\"rev\":\"abc\"}}}}'; else printf '%s\\n' \"$@\" > '{}'; fi\n", log.display())).unwrap();
    fs::set_permissions(exe, fs::Permissions::from_mode(0o755)).unwrap();
    sb.allow("work/repo");
    let invoke = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_den"))
        .args(args).current_dir(sb.path("work/repo")).env("HOME", sb.path("home"))
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display())).env_remove("DEN_DEFAULT_MANIFEST").output().unwrap();
    let lock = invoke(&["input", "lock"]);
    assert!(lock.status.success(), "{}", stderr(&lock));
    let out = invoke(&["--locked", "pkg", "run", "nx.hello"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let args = fs::read_to_string(log).unwrap();
    assert!(args.contains("github:o/multiverse/abc#mvs\n"), "{args}");
    assert!(args.contains("run\nhello\n"), "{args}");
}

#[test]
fn default_rejects_malformed_config_without_overwriting_it() {
    let sb = Sandbox::new("bad-config", "packages = []\n");
    let cfg = sb.path("home/.config/den/config.toml");
    fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    fs::write(&cfg, "[broken\n").unwrap();
    let out = sb.den(&["--format", "json", "env", "default", "."]);
    assert!(!out.status.success());
    assert_eq!(fs::read_to_string(cfg).unwrap(), "[broken\n");
    assert!(serde_json::from_slice::<serde_json::Value>(&out.stdout).is_ok() || serde_json::from_slice::<serde_json::Value>(&out.stderr).is_ok());
}

#[test]
fn locked_hub_pull_checks_pulled_lock_before_build() {
    let sb = Sandbox::new("hub-locked-pull", "packages = []\n");
    let entry = sb.path("hub/demo");
    fs::create_dir_all(&entry).unwrap();
    fs::write(entry.join("den.toml"), "packages = []\n").unwrap();
    let target = format!("{}:demo", sb.path("hub").display());
    let out = sb.den(&["--locked", "hub", "pull", &target, "--force", "--allow"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("--locked failed"), "{}", stderr(&out));
    assert!(sb.path("work/repo/.den/den.toml").exists());
}

#[test]
fn lock_rejects_failed_and_unpinned_nix_metadata() {
    use std::os::unix::fs::PermissionsExt;
    for (name, script) in [("failed", "#!/bin/sh\nexit 1\n"), ("unpinned", "#!/bin/sh\necho '{\"locked\":{\"url\":\"github:o/r\"}}'\n")] {
        let sb = Sandbox::new(name, "packages = []\n");
        sb.allow("work/repo");
        let bin = sb.path("bin");
        fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("nix");
        fs::write(&exe, script).unwrap();
        fs::set_permissions(exe, fs::Permissions::from_mode(0o755)).unwrap();
        let out = den_with_nix(&sb, &bin, &["input", "lock"]);
        assert!(!out.status.success(), "{name}");
        assert!(!sb.path("work/repo/.den/den.lock").exists());
    }
}

#[test]
fn profile_is_emitted_natively_per_shell_and_in_json() {
    let dir = std::env::temp_dir().join(format!("den-profile-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::create_dir_all(dir.join("repo/.den")).unwrap();
    std::fs::write(
        dir.join("repo/.den/den.toml"),
        "packages = []\n[profile]\ncommon = \"alias c=1\"\nbash = \"alias b=1\"\nzsh = \"alias z=1\"\nfish = \"alias f 1\"\nnu = \"alias n = 1\"\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_den"))
            .args(args)
            .current_dir(dir.join("repo"))
            .env("HOME", dir.join("home"))
            .env_remove("DEN_DEFAULT_MANIFEST")
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    run(&["--quiet", "trust", "allow"]);
    let bash = run(&["--quiet", "env", "activate", "--shell", "bash"]);
    assert!(bash.ends_with("alias c=1\nalias b=1\n") && !bash.contains("sh -c") && !bash.contains("alias z"), "{bash}");
    let zsh = run(&["--quiet", "env", "activate", "--shell", "zsh"]);
    assert!(zsh.ends_with("alias c=1\nalias z=1\n"), "{zsh}");
    let fish = run(&["--quiet", "env", "activate", "--shell", "fish"]);
    assert!(fish.ends_with("alias f 1\n") && !fish.contains("sh -c"), "{fish}");
    let nu = run(&["--quiet", "env", "activate", "--shell", "nu"]);
    assert!(nu.ends_with("alias n = 1\n"), "{nu}");
    let json: serde_json::Value = serde_json::from_str(&run(&["--format", "json", "--quiet", "env", "activate"])).unwrap();
    assert_eq!(json["data"]["profile"]["bash"], "alias b=1");
    assert_eq!(json["data"]["profile"]["nu"], "alias n = 1");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hooks_are_sh_wrapped_everywhere_and_in_json_and_status_lists_profile_layers() {
    let sb = Sandbox::new(
        "lifecycle",
        "packages = []\n[hooks]\non_enter = \"echo it's on\"\non_leave = \"echo bye\"\n[profile]\nbash = \"alias b=1\"\n",
    );
    sb.allow("work/repo");
    for shell in ["bash", "zsh"] {
        let act = stdout(&sb.den(&["--quiet", "env", "activate", "--shell", shell]));
        assert!(act.contains("sh -c 'echo it'\\''s on'\n"), "{act}");
        let de = stdout(&sb.den(&["env", "deactivate", "--shell", shell]));
        assert!(de.contains("sh -c 'echo bye'\n") && !de.lines().any(|l| l == "echo bye"), "{de}");
    }
    let json: serde_json::Value = serde_json::from_str(&stdout(&sb.den(&["--format", "json", "--quiet", "env", "activate"]))).unwrap();
    assert_eq!(json["data"]["hooks"]["on_enter"], "echo it's on");
    assert_eq!(json["data"]["hooks"]["on_leave"], "echo bye");
    let st: serde_json::Value = serde_json::from_str(&stdout(&sb.den(&["--format", "json", "env", "status"]))).unwrap();
    assert_eq!(st["data"]["profile_layers"]["bash"], serde_json::json!(["repo"]));
    assert!(st["data"]["overrides"].as_array().unwrap().is_empty());
    let txt = stdout(&sb.den(&["env", "status"]));
    assert!(txt.contains("Profile:") && txt.contains("bash"), "{txt}");
}

#[test]
fn activate_json_omits_hooks_when_unset() {
    let sb = Sandbox::new("nohooks", "packages = []\n");
    sb.allow("work/repo");
    let json: serde_json::Value = serde_json::from_str(&stdout(&sb.den(&["--format", "json", "--quiet", "env", "activate"]))).unwrap();
    assert!(json.get("hooks").is_none(), "{json}");
}

#[test]
fn env_shell_applies_hook_and_profile_per_shell() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new(
        "envshell",
        "packages = []\n[hooks]\non_enter = \"echo HOOK\"\n[profile]\ncommon = \"COMMON\"\nbash = \"BASH\"\nzsh = \"ZSH\"\nfish = \"FISH\"\nnu = \"NU\"\n",
    );
    sb.allow("work/repo");
    let bin = sb.path("bin");
    fs::create_dir_all(&bin).unwrap();
    let run_as = |name: &str| -> String {
        let script = bin.join(name);
        // Fake shell: dump args, the rcfile (bash) or $ZDOTDIR/.zshrc (zsh), and whether they exist.
        fs::write(
            &script,
            "#!/bin/sh\nprintf 'ARGS:%s\\n' \"$*\"\nif [ \"$1\" = --rcfile ]; then cat \"$2\"; fi\nif [ -n \"$ZDOTDIR\" ]; then cat \"$ZDOTDIR/.zshrc\"; echo \"ZD:$ZDOTDIR\"; fi\nif [ \"$1\" = --rcfile ]; then echo \"RC:$2\"; fi\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_den"))
            .args(["env", "shell"])
            .current_dir(sb.path("work/repo"))
            .env("HOME", sb.path("home"))
            .env("SHELL", &script)
            .env_remove("ZDOTDIR")
            .env_remove("DEN_DEFAULT_MANIFEST")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        stdout(&out)
    };
    let tmp_path = |out: &str, prefix: &str| PathBuf::from(out.lines().find_map(|l| l.strip_prefix(prefix)).unwrap());

    let bash = run_as("bash");
    assert!(bash.contains("--rcfile") && bash.contains("sh -c 'echo HOOK'\nCOMMON\nBASH\n"), "{bash}");
    assert!(bash.contains(&format!("{}/.bashrc", sb.path("home").display())), "{bash}");
    assert!(!tmp_path(&bash, "RC:").exists(), "bash temp rcfile not cleaned");

    let zsh = run_as("zsh");
    assert!(zsh.contains("sh -c 'echo HOOK'\nCOMMON\nZSH\n") && !zsh.contains("BASH"), "{zsh}");
    assert!(!tmp_path(&zsh, "ZD:").exists(), "zsh temp ZDOTDIR not cleaned");

    let fish = run_as("fish");
    assert!(fish.contains("ARGS:-C sh -c 'echo HOOK'; FISH"), "{fish}");
    let nu = run_as("nu");
    assert!(nu.contains("ARGS:-e ^sh -c \"echo HOOK\"; NU"), "{nu}");
}

#[test]
fn gc_removes_env_symlink_even_when_dangling_but_keeps_real_dir() {
    let sb = Sandbox::new("gc-env", "packages = []\n");
    sb.allow("work/repo");
    let repo = sb.path("work/repo");
    let link = repo.join(".den/env");
    std::os::unix::fs::symlink("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-gone", &link).unwrap();
    assert!(!link.exists() && link.symlink_metadata().is_ok());
    let out = sb.run_in(&repo, &["env", "gc"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(link.symlink_metadata().is_err(), "env symlink survived gc");

    fs::create_dir_all(link.join("bin")).unwrap();
    let out = sb.run_in(&repo, &["env", "gc"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(link.join("bin").is_dir(), "gc removed a user directory");
}

#[test]
fn deactivate_strips_den_dir_env_bin_in_all_shells() {
    let sb = Sandbox::new("deact-env-link", "packages = []\n");
    sb.allow("work/repo");
    let added = format!("{}/work/repo/.den/env/bin", sb.base.display());
    for shell in ["bash", "zsh", "fish", "nu"] {
        let out = Command::new(env!("CARGO_BIN_EXE_den"))
            .args(["env", "deactivate", "--shell", shell])
            .current_dir(sb.path("work/repo"))
            .env("HOME", sb.path("home"))
            .env("PATH", format!("{added}:/usr/bin"))
            .env("DEN_PATH_ADDED", &added)
            .output()
            .unwrap();
        assert!(out.status.success(), "{shell}: {}", stderr(&out));
        let o = stdout(&out);
        assert!(!o.contains(&added), "{shell}: {o}");
        assert!(o.contains("/usr/bin"), "{shell}: {o}");
        assert!(o.contains("DEN_PATH_ADDED"), "{shell}: {o}");
    }
}
