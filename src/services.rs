#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::fs;
use std::path::Path;
use std::process::Command;

#[cfg(unix)]
unsafe extern "C" {
    fn setsid() -> i32;
}

use crate::manifest::{build_env, den_dir, DenManifest};

pub fn is_pid_alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn list_services(root: Option<&Path>) -> Vec<(String, String, bool)> {
    let pids_path = den_dir(root).join(".pids");
    let raw = fs::read_to_string(pids_path).unwrap_or_default();
    raw.lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(n, p)| (n.to_string(), p.to_string(), is_pid_alive(p)))
        .collect()
}

pub fn start_services(
    merged: &DenManifest,
    root: Option<&Path>,
    host: &str,
    store_path: Option<&str>,
) -> Result<Vec<(String, u32, String)>, String> {
    let base_dir = den_dir(root);
    let pids_path = base_dir.join(".pids");
    if pids_path.exists() {
        let live: Vec<String> = list_services(root)
            .into_iter()
            .filter(|(_, _, alive)| *alive)
            .map(|(n, p, _)| format!("{n}({p})"))
            .collect();
        if !live.is_empty() {
            return Err(format!(
                "services already running: {}; run 'den down' first",
                live.join(", ")
            ));
        }
    }

    let logs_dir = base_dir.join("logs");
    fs::create_dir_all(&logs_dir).map_err(|e| format!("{}: {e}", logs_dir.display()))?;
    let env_map = build_env(merged, host, store_path);

    let mut started = Vec::new();
    let mut pid_lines = Vec::new();
    for (name, cmd_str) in &merged.services {
        let log_path = logs_dir.join(format!("{name}.log"));
        let log_file =
            fs::File::create(&log_path).map_err(|e| format!("{}: {e}", log_path.display()))?;
        let err_file = log_file.try_clone().map_err(|e| e.to_string())?;
        let mut cmd = Command::new("bash");
        cmd.arg("-c")
            .arg(cmd_str)
            .envs(&env_map)
            .stdout(log_file)
            .stderr(err_file);
        #[cfg(unix)]
        unsafe {
            cmd.pre_exec(|| {
                setsid();
                Ok(())
            });
        }
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                for (_, prev_pid, _) in &started {
                    let _ = Command::new("kill").args(["--", &format!("-{prev_pid}")]).output();
                }
                return Err(format!("error starting {name}: {e}"));
            }
        };
        let pid = child.id();
        pid_lines.push(format!("{name}\t{pid}"));
        started.push((name.clone(), pid, log_path.display().to_string()));
    }

    fs::write(&pids_path, pid_lines.join("\n"))
        .map_err(|e| format!("{}: {e}", pids_path.display()))?;
    Ok(started)
}

pub fn stop_services(root: Option<&Path>) -> Result<Vec<(String, String, bool)>, String> {
    let pids_path = den_dir(root).join(".pids");
    if !pids_path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&pids_path).map_err(|e| format!("{}: {e}", pids_path.display()))?;
    let mut results = Vec::new();
    let mut remaining = Vec::new();
    for line in raw.lines() {
        if let Some((name, pid)) = line.split_once('\t') {
            if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
                remaining.push(line.to_string());
                results.push((name.to_string(), pid.to_string(), false));
                continue;
            }
            let ok = Command::new("kill")
                .args(["--", &format!("-{pid}")])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
                || Command::new("kill")
                    .arg(pid)
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false);
            if !ok {
                remaining.push(line.to_string());
            }
            results.push((name.to_string(), pid.to_string(), ok));
        }
    }
    if remaining.is_empty() {
        fs::remove_file(&pids_path).map_err(|e| format!("{}: {e}", pids_path.display()))?;
    } else {
        fs::write(&pids_path, remaining.join("\n"))
            .map_err(|e| format!("{}: {e}", pids_path.display()))?;
    }
    Ok(results)
}
