use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_den")
}

struct TempEnv {
    base: PathBuf,
    home: PathBuf,
    repo: PathBuf,
}

impl TempEnv {
    fn new(name: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("den-harden-s2-{name}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("home");
        let repo = base.join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(repo.join(".den")).unwrap();
        Self { base, home, repo }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(bin());
        c.args(args)
            .current_dir(&self.repo)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("DEN_TEST_NO_PROMPT", "1");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }
}

impl Drop for TempEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[test]
fn allowed_file_concurrent_allow_and_revoke_preserves_records() {
    let env = TempEnv::new("concurrent-allow");
    let mut repos = Vec::new();
    for i in 0..8 {
        let r = env.base.join(format!("r{i}"));
        fs::create_dir_all(r.join(".den")).unwrap();
        fs::write(r.join(".den/den.toml"), "packages = []\n").unwrap();
        repos.push(r);
    }

    std::thread::scope(|s| {
        for r in &repos {
            let home = env.home.clone();
            s.spawn(move || {
                let out = Command::new(bin())
                    .args(["trust", "allow"])
                    .current_dir(r)
                    .env("HOME", &home)
                    .env("XDG_CONFIG_HOME", home.join(".config"))
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            });
        }
    });

    let allowed = fs::read_to_string(env.home.join(".config/den/allowed")).unwrap();
    let lines: Vec<&str> = allowed.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 8, "expected 8 allow records, got:\n{allowed}");
}

#[test]
fn hub_pull_partial_failure_leaves_den_unchanged() {
    let env = TempEnv::new("hub-rollback");
    let orig_toml = "packages = [\"nx.hello\"]\n";
    fs::write(env.repo.join(".den/den.toml"), orig_toml).unwrap();

    let hub_dir = env.base.join("hub");
    let entry_dir = hub_dir.join("myenv");
    fs::create_dir_all(&entry_dir).unwrap();
    fs::write(entry_dir.join("den.toml"), "packages = [\"nx.changed\"]\n").unwrap();
    // Create a symlink for den.lock so preflight_file fails before any file is overwritten.
    #[cfg(unix)]
    std::os::unix::fs::symlink("/nonexistent/target", entry_dir.join("den.lock")).unwrap();

    let target = format!("{}:myenv", hub_dir.display());
    let out = env.run(&["hub", "pull", "--force", &target]);
    assert!(!out.status.success(), "expected hub pull to fail on symlink");
    let after = fs::read_to_string(env.repo.join(".den/den.toml")).unwrap();
    assert_eq!(after, orig_toml, "den.toml should remain unchanged on partial failure");
}

#[test]
fn format_json_emits_envelope_on_env_input_and_hub_commands() {
    let env = TempEnv::new("json-envelopes");
    // env init
    let _ = fs::remove_dir_all(env.repo.join(".den"));
    let out = env.run(&["--format", "json", "env", "init"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], true, "{v}");

    // env gc
    let out = env.run(&["--format", "json", "env", "gc"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], true, "{v}");

    // input add
    let out = env.run(&["--format", "json", "input", "add", "extra", "github:nixos/nixpkgs"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["data"]["alias"], "extra");

    // hub pull (local hub)
    let hub_dir = env.base.join("hub");
    let entry_dir = hub_dir.join("sample");
    fs::create_dir_all(&entry_dir).unwrap();
    fs::write(entry_dir.join("den.toml"), "packages = []\n").unwrap();
    let target = format!("{}:sample", hub_dir.display());
    let out = env.run(&["--format", "json", "hub", "pull", "--force", &target]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["data"]["allowed"], false);

    // hub push (local git repo with bare origin)
    let bare = env.base.join("bare.git");
    assert!(Command::new("git").args(["init", "--bare"]).arg(&bare).output().unwrap().status.success());
    let push_repo = env.base.join("push_hub");
    fs::create_dir_all(&push_repo).unwrap();
    assert!(Command::new("git").args(["init", "-b", "main"]).current_dir(&push_repo).output().unwrap().status.success());
    assert!(Command::new("git").args(["config", "user.email", "t@t"]).current_dir(&push_repo).output().unwrap().status.success());
    assert!(Command::new("git").args(["config", "user.name", "t"]).current_dir(&push_repo).output().unwrap().status.success());
    assert!(Command::new("git").args(["remote", "add", "origin"]).arg(&bare).current_dir(&push_repo).output().unwrap().status.success());
    let push_target = format!("{}:sample", push_repo.display());
    let out = env.run(&["--format", "json", "hub", "push", &push_target]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], true, "{v}");
}

#[test]
fn rejects_leading_dash_svc_and_cache_and_respects_quiet_on_error() {
    let env = TempEnv::new("dash-and-quiet");
    fs::write(env.repo.join(".den/den.toml"), "packages = []\n").unwrap();

    // svc logs -- -bad
    let out = env.run(&["svc", "logs", "--", "-bad"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("invalid service name"), "{err}");

    // --quiet suppresses error output on stderr
    let out = env.run(&["--quiet", "svc", "logs", "--", "-bad"]);
    assert!(!out.status.success());
    assert!(out.stderr.is_empty(), "expected empty stderr with --quiet, got: {}", String::from_utf8_lossy(&out.stderr));

    // hub push --publish with leading-dash cache name in [cache].cachix
    let bare = env.base.join("bare2.git");
    assert!(Command::new("git").args(["init", "--bare"]).arg(&bare).output().unwrap().status.success());
    let push_repo = env.base.join("push_hub");
    fs::create_dir_all(&push_repo).unwrap();
    assert!(Command::new("git").args(["init", "-b", "main"]).current_dir(&push_repo).output().unwrap().status.success());
    assert!(Command::new("git").args(["config", "user.email", "t@t"]).current_dir(&push_repo).output().unwrap().status.success());
    assert!(Command::new("git").args(["config", "user.name", "t"]).current_dir(&push_repo).output().unwrap().status.success());
    assert!(Command::new("git").args(["remote", "add", "origin"]).arg(&bare).current_dir(&push_repo).output().unwrap().status.success());
    fs::write(
        env.repo.join(".den/den.toml"),
        "packages = []\n[cache]\ncachix = [\"-badcache\"]\n",
    )
    .unwrap();
    assert!(env.run(&["trust", "allow"]).status.success());
    let push_target = format!("{}:sample", push_repo.display());
    let out = env.run(&["hub", "push", "--publish", &push_target]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("invalid cache name"), "{err}");
}
