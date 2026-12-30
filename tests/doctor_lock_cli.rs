//! CLI contract tests for `den env doctor --json` and `den input lock --help`. Each test runs the built `den`
//! binary with an isolated HOME and a throwaway repo.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

struct Sandbox {
    base: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("den-doctor-cli-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home")).unwrap();
        fs::create_dir_all(base.join("work/repo")).unwrap();
        let bin = base.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for tool in ["nix", "direnv"] {
            let path = bin.join(tool);
            fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        Sandbox { base }
    }

    fn repo(&self) -> PathBuf {
        self.base.join("work/repo")
    }

    fn den(&self, args: &[&str]) -> Output {
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![self.base.join("bin")];
        paths.extend(std::env::split_paths(&path_var));
        let joined_path = std::env::join_paths(paths).unwrap();

        Command::new(env!("CARGO_BIN_EXE_den"))
            .args(args)
            .current_dir(self.repo())
            .env("HOME", self.base.join("home"))
            .env("PATH", joined_path)
            .env_remove("DEN_DEFAULT_MANIFEST")
            .output()
            .expect("failed to run den")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn check<'a>(doc: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    doc["checks"]
        .as_array()
        .expect("checks array")
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no doctor check named {name}"))
}

#[test]
fn doctor_json_reports_core_and_configured_checks() {
    let sb = Sandbox::new("json");
    fs::create_dir_all(sb.repo().join(".den")).unwrap();
    fs::write(sb.repo().join(".den/den.toml"), "packages = [\"mv.hello\"]\n").unwrap();
    fs::write(sb.repo().join("justfile"), "default:\n\techo hi\n").unwrap();

    let out = sb.den(&["--format", "json", "env", "doctor"]);
    let env: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor --json must print JSON");
    assert_eq!(env["ok"], true);
    let doc = &env["data"];

    // Existing top-level keys are kept.
    assert_eq!(doc["schema_version"], 1);
    for key in ["nix", "direnv", "direnv_instant", "mvs", "process_compose", "just", "secretspec", "manifest", "lock_ok"] {
        assert!(doc[key].is_boolean(), "missing boolean key {key}");
    }
    assert_eq!(doc["manifest"], true);

    for name in ["nix", "direnv", "direnv-instant", "mvs", "process-compose", "just", "secretspec", "den.lock"] {
        let c = check(&doc, name);
        assert!(c["ok"].is_boolean() && c["required"].is_boolean() && c["configured"].is_boolean(), "{name}: {c}");
    }
    assert_eq!(check(&doc, "nix")["required"], true);
    assert_eq!(check(&doc, "direnv-instant")["required"], false);
    // mv input and justfile configure mvs and just; nothing configures secretspec.
    assert_eq!(check(&doc, "mvs")["configured"], true);
    assert_eq!(check(&doc, "just")["configured"], true);
    assert_eq!(check(&doc, "secretspec")["configured"], false);
    assert_eq!(check(&doc, "secretspec")["status"], "not configured");

    assert!(doc["hints"].is_array());
    // Any missing tool must come with a remediation hint.
    for c in doc["checks"].as_array().unwrap() {
        if c["configured"] == true && c["ok"] == false {
            assert!(c["hint"].is_string(), "missing check without hint: {c}");
        }
    }
}

#[test]
fn doctor_json_without_manifest_hints_at_init() {
    let sb = Sandbox::new("nomanifest");
    let out = sb.den(&["--format", "json", "env", "doctor"]);
    let env: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor --json must print JSON");
    assert_eq!(env["ok"], true);
    let doc = &env["data"];
    assert_eq!(doc["manifest"], false);
    assert_eq!(check(doc, "mvs")["configured"], false);
    assert!(doc["hints"].as_array().unwrap().iter().any(|h| h.as_str().unwrap().contains(".den/den.toml")));
}

#[test]
fn lock_help_states_what_den_lock_pins() {
    let sb = Sandbox::new("lockhelp");
    let out = sb.den(&["input", "lock", "--help"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    for needle in ["packages_hash", "nixpkgs", "[envs]", "closure"] {
        assert!(text.contains(needle), "den input lock --help missing '{needle}':\n{text}");
    }
}

#[test]
fn locked_help_states_contract() {
    let sb = Sandbox::new("lockedhelp");
    let out = sb.den(&["--help"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("--locked"));
    assert!(text.contains("packages_hash"));
}
