use crate::error::Error;
use crate::state::pid_is_running;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct HealthCheckConfig {
    pub http: Option<String>,
    pub tcp: Option<String>,
    #[serde(alias = "cmd", alias = "exec")]
    pub exec_cmd: Option<String>,
    #[serde(default = "default_interval_ms")]
    pub interval_ms: u64,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_retries")]
    pub retries: u32,
}

fn default_interval_ms() -> u64 {
    500
}

fn default_timeout_ms() -> u64 {
    2000
}

fn default_retries() -> u32 {
    10
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct RestartPolicyConfig {
    #[serde(default = "default_restart_condition")]
    pub condition: String, // "always", "on_failure", "never"
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default = "default_backoff_ms")]
    pub backoff_ms: u64,
}

impl RestartPolicyConfig {
    pub fn should_supervise(&self) -> bool {
        !self.condition.eq_ignore_ascii_case("never")
    }

    pub fn should_restart(&self, exit_success: bool) -> bool {
        match self.condition.to_lowercase().as_str() {
            "always" => true,
            "on_failure" => !exit_success,
            _ => false,
        }
    }

    /// Capped exponential backoff (base * 2^(attempt-1), capped at 30s).
    pub fn backoff_for_attempt(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(16);
        let factor = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
        let ms = self.backoff_ms.saturating_mul(factor).min(30_000);
        Duration::from_millis(ms)
    }
}

fn default_restart_condition() -> String {
    "on_failure".to_string()
}

fn default_max_retries() -> u32 {
    5
}

fn default_backoff_ms() -> u64 {
    1000
}

pub fn check_tcp(addr_str: &str, timeout: Duration) -> bool {
    let addrs: Vec<_> = match addr_str.to_socket_addrs() {
        Ok(iter) => iter.collect(),
        Err(_) => return false,
    };
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            return true;
        }
    }
    false
}

pub fn check_http(url: &str, timeout: Duration) -> bool {
    // Basic parser for http://host:port/path
    let stripped = url.strip_prefix("http://").unwrap_or(url);
    let (host_port, path) = match stripped.split_once('/') {
        Some((hp, p)) => (hp, format!("/{}", p)),
        None => (stripped, "/".to_string()),
    };
    let host_port_with_default = if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{}:80", host_port)
    };

    let addrs: Vec<_> = match host_port_with_default.to_socket_addrs() {
        Ok(iter) => iter.collect(),
        Err(_) => return false,
    };

    for addr in addrs {
        if let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) {
            stream.set_read_timeout(Some(timeout)).ok();
            stream.set_write_timeout(Some(timeout)).ok();
            let req = format!(
                "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: fates/{}\r\nConnection: close\r\n\r\n",
                path,
                host_port,
                env!("CARGO_PKG_VERSION")
            );
            if stream.write_all(req.as_bytes()).is_ok() {
                let mut resp = [0u8; 512];
                if let Ok(n) = stream.read(&mut resp) {
                    let resp_str = String::from_utf8_lossy(&resp[..n]);
                    // e.g. HTTP/1.1 200 OK
                    if let Some(first_line) = resp_str.lines().next() {
                        let status_opt = first_line
                            .split_whitespace()
                            .nth(1)
                            .and_then(|s| s.parse::<u16>().ok());
                        if matches!(status_opt, Some(200..400)) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Runs a shell probe command with silenced stdio, optional `cwd`/`env`, and
/// strict `timeout` enforcement (killing timed-out probe processes).
pub fn check_exec_with_context(
    cmd_str: &str,
    timeout: Duration,
    cwd: Option<&Path>,
    env: Option<&HashMap<String, String>>,
) -> bool {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(cmd_str)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    if let Some(vars) = env {
        for (k, v) in vars {
            cmd.env(k, v);
        }
    }

    let Ok(mut child) = cmd.spawn() else {
        return false;
    };

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

pub fn probe_with_context(
    hc: &HealthCheckConfig,
    cwd: Option<&Path>,
    env: Option<&HashMap<String, String>>,
) -> bool {
    let timeout = Duration::from_millis(hc.timeout_ms.max(1));
    if let Some(ref tcp) = hc.tcp {
        return check_tcp(tcp, timeout);
    }
    if let Some(ref http) = hc.http {
        return check_http(http, timeout);
    }
    if let Some(ref exec_cmd) = hc.exec_cmd {
        return check_exec_with_context(exec_cmd, timeout, cwd, env);
    }
    true
}

pub fn wait_for_healthy_with_context(
    name: &str,
    hc: &HealthCheckConfig,
    target_pid: Option<u32>,
    cwd: Option<&Path>,
    env: Option<&HashMap<String, String>>,
) -> Result<(), Error> {
    let retries = hc.retries.max(1);
    let interval = Duration::from_millis(hc.interval_ms);

    for attempt in 1..=retries {
        if let Some(pid) = target_pid
            && !pid_is_running(pid)
        {
            return Err(Error::command(format!(
                "Thread '{}' (PID {}) exited before becoming healthy",
                name, pid
            )));
        }
        if probe_with_context(hc, cwd, env) {
            println!(
                "Thread '{}' is healthy (attempt {}/{})",
                name, attempt, retries
            );
            return Ok(());
        }
        if attempt < retries {
            thread::sleep(interval);
        }
    }

    Err(Error::command(format!(
        "Thread '{}' failed health check after {} retries",
        name, retries
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn check_tcp_succeeds_on_loopback_listener() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        assert!(check_tcp(&addr, Duration::from_millis(200)));
        drop(listener);
        assert!(!check_tcp(&addr, Duration::from_millis(100)));
    }

    #[test]
    fn check_http_handles_200_and_500() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for response in [
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 3\r\n\r\nerr",
            ] {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut req = [0u8; 512];
                    let _ = stream.read(&mut req);
                    let _ = stream.write_all(response.as_bytes());
                }
            }
        });

        let url = format!("http://{}/health", addr);
        assert!(check_http(&url, Duration::from_millis(500)));
        assert!(!check_http(&url, Duration::from_millis(500)));
        handle.join().unwrap();
    }

    #[test]
    fn check_exec_enforces_timeout_and_passes_env() {
        let mut env = HashMap::new();
        env.insert("PROBE_TOKEN".to_string(), "ok".to_string());
        assert!(check_exec_with_context(
            "test \"$PROBE_TOKEN\" = ok",
            Duration::from_millis(500),
            None,
            Some(&env)
        ));

        let start = Instant::now();
        assert!(!check_exec_with_context(
            "sleep 10",
            Duration::from_millis(120),
            None,
            None
        ));
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "exec healthcheck should abort on timeout"
        );
    }

    #[test]
    fn restart_policy_backoff_caps_at_30s() {
        let rp = RestartPolicyConfig {
            condition: "on_failure".to_string(),
            max_retries: 5,
            backoff_ms: 1000,
        };
        assert_eq!(rp.backoff_for_attempt(1), Duration::from_millis(1000));
        assert_eq!(rp.backoff_for_attempt(2), Duration::from_millis(2000));
        assert_eq!(rp.backoff_for_attempt(3), Duration::from_millis(4000));
        assert_eq!(rp.backoff_for_attempt(10), Duration::from_millis(30_000));
    }
}
