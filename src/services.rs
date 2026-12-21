use std::fs;
use std::path::Path;
use std::process::Command;

use crate::manifest::den_dir;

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
