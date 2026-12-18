//! OS process identity helpers (PID liveness + start-time verification).

/// Return the OS process start-time token for `pid`, or `None` if the process
/// does not exist or is a zombie.
///
/// On Linux this reads `/proc/<pid>/stat` field 22 (`starttime`, clock ticks
/// since boot), which is immutable for the lifetime of the process and guards
/// against PID reuse.
#[cfg(target_os = "linux")]
pub fn process_start_time(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    let stat_path = format!("/proc/{pid}/stat");
    let raw = std::fs::read_to_string(stat_path).ok()?;
    parse_linux_proc_stat_start_time(&raw)
}

#[cfg(target_os = "linux")]
fn parse_linux_proc_stat_start_time(raw: &str) -> Option<u64> {
    // Field 2 (comm) is enclosed in parentheses and may contain spaces or ')'.
    // Find the last ')' and index from field 3 (state) at index 0.
    let close_paren = raw.rfind(')')?;
    let rest = raw.get(close_paren + 1..)?.trim_start();
    let mut fields = rest.split_whitespace();
    let state = fields.next()?;
    if state == "Z" || state == "X" {
        return None;
    }
    // Field 3 is index 0; field 22 (starttime) is index 19 (18th after state).
    let start_field = fields.nth(18)?;
    start_field.parse::<u64>().ok()
}

#[cfg(any(not(target_os = "linux"), test))]
fn parse_ps_state_and_lstart(output: &str) -> Option<String> {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return None;
    }
    let split_idx = trimmed.find(char::is_whitespace)?;
    let state = &trimmed[..split_idx];
    if state.starts_with('Z') || state.starts_with('X') {
        return None;
    }
    let lstart = trimmed[split_idx..].trim();
    if lstart.is_empty() {
        return None;
    }
    Some(lstart.to_string())
}

#[cfg(not(target_os = "linux"))]
pub fn process_start_time(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EPERM) {
            return None;
        }
    }
    let out = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "state=,lstart="])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let s = parse_ps_state_and_lstart(&stdout)?;
    // FNV-1a 64-bit hash of the lstart string as a stable per-process token.
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Some(hash)
}

/// Verify that `pid` is alive AND its process start time matches `expected`.
pub fn is_pid_alive_with_start_time(pid: u32, expected: Option<u64>) -> bool {
    let Some(expected_ts) = expected else {
        return false;
    };
    process_start_time(pid) == Some(expected_ts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_has_consistent_start_time() {
        let pid = std::process::id();
        let start = process_start_time(pid).expect("current process start time");
        assert!(is_pid_alive_with_start_time(pid, Some(start)));
        assert!(!is_pid_alive_with_start_time(
            pid,
            Some(start.wrapping_add(1))
        ));
        assert!(!is_pid_alive_with_start_time(pid, None));
        assert!(!is_pid_alive_with_start_time(0, Some(start)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parses_proc_stat_with_parens_in_comm_and_rejects_zombie() {
        let alive = "1234 (my (weird) proc) S 1 1234 1234 0 -1 4194304 100 0 0 0 10 5 0 0 20 0 1 0 987654 1024 10 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0";
        assert_eq!(parse_linux_proc_stat_start_time(alive), Some(987654));

        let zombie = "1234 (oab-client) Z 1 1234 1234 0 -1 4194304 100 0 0 0 10 5 0 0 20 0 1 0 987654 1024 10 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0";
        assert_eq!(parse_linux_proc_stat_start_time(zombie), None);
    }

    #[test]
    fn parses_ps_state_and_lstart_and_rejects_zombie_dead_or_malformed() {
        assert_eq!(
            parse_ps_state_and_lstart("S    Fri Dec 18 14:43:29 2026\n"),
            Some("Fri Dec 18 14:43:29 2026".to_string())
        );
        assert_eq!(
            parse_ps_state_and_lstart("R Fri Dec 18 14:43:29 2026"),
            Some("Fri Dec 18 14:43:29 2026".to_string())
        );
        assert_eq!(
            parse_ps_state_and_lstart("  Ss+  Fri Dec 18 14:43:29 2026  \n"),
            Some("Fri Dec 18 14:43:29 2026".to_string())
        );
        assert_eq!(
            parse_ps_state_and_lstart("Z    Fri Dec 18 14:43:29 2026\n"),
            None
        );
        assert_eq!(
            parse_ps_state_and_lstart("Z+   Fri Dec 18 14:43:29 2026\n"),
            None
        );
        assert_eq!(
            parse_ps_state_and_lstart("X    Fri Dec 18 14:43:29 2026\n"),
            None
        );
        assert_eq!(parse_ps_state_and_lstart(""), None);
        assert_eq!(parse_ps_state_and_lstart("   \n"), None);
        assert_eq!(parse_ps_state_and_lstart("S"), None);
        assert_eq!(parse_ps_state_and_lstart("S   \n"), None);
    }
}
