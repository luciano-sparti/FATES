use crate::config::{Config, validate_group_name};
use crate::error::Error;
use crate::shell;
use crate::state::{
    ProcessState, State, StateLock, pid_is_running, pid_is_stale, supervisor_is_alive,
};
use nix::sys::signal::{self, SigHandler, Signal};
use nix::unistd::Pid;
use std::collections::{HashMap, HashSet};
use std::io::{IsTerminal, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use sysinfo::System;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_supervisor_stop(_sig: std::ffi::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

fn config_dir_of(config_path: &str) -> PathBuf {
    let p = Path::new(config_path);
    match p.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

fn resolved_group_env(
    config: &Config,
    config_dir: &Path,
    name: &str,
) -> Result<HashMap<String, String>, Error> {
    match config.groups.get(name) {
        Some(group) => group.resolved_env(config_dir),
        None => Ok(HashMap::new()),
    }
}

/// Register a group into state from its `fates.yaml` definition (cmd, cwd,
/// env_file + env, dependency-aware). Returns the command string for display.
fn register_from_config(
    state: &mut State,
    config: &Config,
    config_dir: &Path,
    name: &str,
) -> Result<String, Error> {
    validate_group_name(name).map_err(Error::command)?;
    let group = config
        .groups
        .get(name)
        .ok_or_else(|| Error::command(format!("Group '{}' not found in config", name)))?;
    let merged_env = group.resolved_env(config_dir)?;
    let args: Vec<String> = shell::split(&group.cmd)
        .into_iter()
        .map(|t| shell::expand_env(&t, &merged_env))
        .map(|t| shell::expand_tilde(&t))
        .collect();
    let cwd = group
        .cwd
        .clone()
        .map(|c| shell::expand_env(&c, &merged_env))
        .map(|c| shell::expand_tilde(&c));
    state.processes.insert(
        name.to_string(),
        ProcessState {
            pid: None,
            cmd: group.cmd.clone(),
            args,
            cwd,
            supervisor_pid: None,
            restart_count: 0,
            last_exit_code: None,
        },
    );
    Ok(group.cmd.clone())
}

pub fn spin(
    name: String,
    cmd: Vec<String>,
    config_path: &str,
    state_dir: &Path,
) -> Result<(), Error> {
    validate_group_name(&name).map_err(Error::command)?;
    let _lock = StateLock::acquire(state_dir)?;
    let mut state = State::load(state_dir);
    let config = Config::load(config_path)?;
    let config_dir = config_dir_of(config_path);

    // Validate config if a file exists
    if Path::new(config_path).exists() {
        let errors = config.validate_with_dir(Some(&config_dir));
        if !errors.is_empty() {
            let mut msg = format!("Config validation errors in '{}':", config_path);
            for e in &errors {
                msg.push_str(&format!("\n  • {}", e));
            }
            return Err(Error::command(msg));
        }
    }

    let command_str = if !cmd.is_empty() {
        let command_str = cmd.join(" ");
        let merged_env = resolved_group_env(&config, &config_dir, &name)?;
        let args: Vec<String> = cmd
            .iter()
            .map(|t| shell::expand_env(t, &merged_env))
            .map(|t| shell::expand_tilde(&t))
            .collect();
        let cwd = config
            .groups
            .get(&name)
            .and_then(|g| g.cwd.clone())
            .map(|c| shell::expand_env(&c, &merged_env))
            .map(|c| shell::expand_tilde(&c));
        state.processes.insert(
            name.clone(),
            ProcessState {
                pid: None,
                cmd: command_str.clone(),
                args,
                cwd,
                supervisor_pid: None,
                restart_count: 0,
                last_exit_code: None,
            },
        );
        command_str
    } else {
        register_from_config(&mut state, &config, &config_dir, &name)?
    };

    state.save(state_dir)?;
    println!("Spun thread '{}': {}", name, command_str);
    Ok(())
}

pub fn check(config_path: &str, json: bool) -> Result<(), Error> {
    let path = Path::new(config_path);
    if !path.exists() {
        return Err(Error::command(format!(
            "Config file '{}' not found.",
            config_path
        )));
    }
    let config = Config::load(config_path)?;
    let config_dir = config_dir_of(config_path);
    let errors = config.validate_with_dir(Some(&config_dir));
    let mut names: Vec<String> = config.groups.keys().cloned().collect();
    names.sort();
    let order = config.topological_order(&names);

    if json {
        let payload = serde_json::json!({
            "valid": errors.is_empty(),
            "config": config_path,
            "groups": names.len(),
            "startup_order": order,
            "errors": errors,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|e| Error::system(format!("Failed to serialize check output: {}", e)))?
        );
        if !errors.is_empty() {
            return Err(Error::command(format!(
                "Configuration '{}' failed validation with {} error(s).",
                config_path,
                errors.len()
            )));
        }
        return Ok(());
    }

    if !errors.is_empty() {
        let mut msg = format!("Config validation errors in '{}':", config_path);
        for e in &errors {
            msg.push_str(&format!("\n  • {}", e));
        }
        return Err(Error::command(msg));
    }

    println!(
        "Config '{}' is valid ({} group(s)).",
        config_path,
        names.len()
    );
    if !order.is_empty() {
        println!("Startup order: {}", order.join(" -> "));
    }
    Ok(())
}

pub fn draw(name: Option<String>, config_path: &str, state_dir: &Path) -> Result<(), Error> {
    let config = Config::load(config_path)?;
    let config_dir = config_dir_of(config_path);

    let targets: Vec<String> = {
        let _lock = StateLock::acquire(state_dir)?;
        let mut state = State::load(state_dir);
        match name {
            Some(n) => vec![n],
            None => {
                // Auto-register config groups that were never spun, so `draw --all`
                // can bring up the whole stack from fates.yaml alone.
                let errors = config.validate_with_dir(Some(&config_dir));
                if !errors.is_empty() {
                    let mut msg = format!("Config validation errors in '{}':", config_path);
                    for e in &errors {
                        msg.push_str(&format!("\n  • {}", e));
                    }
                    return Err(Error::command(msg));
                }
                let mut changed = false;
                let mut group_names: Vec<String> = config.groups.keys().cloned().collect();
                group_names.sort();
                for group_name in &group_names {
                    if !state.processes.contains_key(group_name) {
                        register_from_config(&mut state, &config, &config_dir, group_name)?;
                        println!("Note: registered '{}' from config.", group_name);
                        changed = true;
                    }
                }
                if changed {
                    state.save(state_dir)?;
                }
                let names: Vec<String> = state.processes.keys().cloned().collect();
                config.topological_order(&names)
            }
        }
    };

    let mut verified_healthy = HashSet::new();
    let mut first_error: Option<Error> = None;
    for n in &targets {
        if let Err(e) = draw_one(
            n,
            &config,
            config_path,
            &config_dir,
            state_dir,
            &mut verified_healthy,
        ) {
            first_error.get_or_insert(e);
        }
    }
    match first_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// The command to execute for a group: the stored args if present, otherwise
/// tokenize the command string (for state files written by older versions).
fn effective_args(process_state: &ProcessState) -> Vec<String> {
    if !process_state.args.is_empty() {
        process_state.args.clone()
    } else {
        let empty_env = HashMap::new();
        shell::split(&process_state.cmd)
            .into_iter()
            .map(|t| shell::expand_env(&t, &empty_env))
            .map(|t| shell::expand_tilde(&t))
            .collect()
    }
}

fn open_log_stdio(log_path: &Path) -> (Stdio, Stdio) {
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
    {
        Ok(file) => {
            let err_file = file.try_clone().ok();
            (
                Stdio::from(file),
                err_file.map(Stdio::from).unwrap_or_else(Stdio::null),
            )
        }
        Err(e) => {
            eprintln!("Warning: Could not open log file, using null: {}", e);
            (Stdio::null(), Stdio::null())
        }
    }
}

fn spawn_target_child(
    args: &[String],
    cwd: Option<&str>,
    env: &HashMap<String, String>,
    log_path: &Path,
) -> Result<std::process::Child, Error> {
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let (stdout_file, stderr_file) = open_log_stdio(log_path);
    cmd.stdin(Stdio::null())
        .stdout(stdout_file)
        .stderr(stderr_file);

    // Put the process into its own process group
    unsafe {
        cmd.pre_exec(|| {
            nix::unistd::setpgid(Pid::from_raw(0), Pid::from_raw(0))
                .map_err(std::io::Error::other)?;
            Ok(())
        });
    }

    cmd.spawn()
        .map_err(|e| Error::system(format!("Failed to spawn '{}': {}", args[0], e)))
}

fn resolve_group_cwd(
    name: &str,
    config: &Config,
    process_state: &ProcessState,
    merged_env: &HashMap<String, String>,
) -> Option<String> {
    config
        .groups
        .get(name)
        .and_then(|g| g.cwd.clone())
        .or_else(|| process_state.cwd.clone())
        .map(|c| shell::expand_env(&c, merged_env))
        .map(|c| shell::expand_tilde(&c))
}

fn draw_one(
    name: &str,
    config: &Config,
    config_path: &str,
    config_dir: &Path,
    state_dir: &Path,
    verified_healthy: &mut HashSet<String>,
) -> Result<(), Error> {
    let merged_env = resolved_group_env(config, config_dir, name)?;

    // Check current running status and clear any stale PID/supervisor under lock.
    let (args, cwd) = {
        let _lock = StateLock::acquire(state_dir)?;
        let mut state = State::load(state_dir);
        let process_state = match state.processes.get_mut(name) {
            Some(ps) => ps,
            None => {
                return Err(Error::command(format!(
                    "Group '{}' not spun. Run `fates spin {}` first.",
                    name, name
                )));
            }
        };

        let args = effective_args(process_state);
        if args.is_empty() {
            return Err(Error::command(format!("Empty command for '{}'", name)));
        }

        if let Some(sup_pid) = process_state.supervisor_pid {
            if supervisor_is_alive(sup_pid, name) {
                return Err(Error::command(format!(
                    "Process '{}' is already running under supervisor PID {}",
                    name, sup_pid
                )));
            }
            process_state.supervisor_pid = None;
        }

        if let Some(pid) = process_state.pid {
            let alive = pid_is_running(pid);
            if alive && !pid_is_stale(pid, &args) {
                return Err(Error::command(format!(
                    "Process '{}' is already running with PID {}",
                    name, pid
                )));
            }
            if alive && pid_is_stale(pid, &args) {
                eprintln!(
                    "Note: PID {} no longer matches '{}' — treating as stopped.",
                    pid, name
                );
            }
            process_state.pid = None;
        }

        let cwd = resolve_group_cwd(name, config, process_state, &merged_env);
        state.save(state_dir)?;
        (args, cwd)
    };

    // Await readiness of dependencies that have health checks configured
    // (skip re-probing if already verified healthy in this same `draw --all` pass).
    if let Some(group) = config.groups.get(name) {
        for dep in group.depends_names() {
            if verified_healthy.contains(&dep) {
                continue;
            }
            if let Some(hc) = config
                .groups
                .get(&dep)
                .and_then(|dg| dg.healthcheck.as_ref())
                .filter(|_| group.requires_healthy(&dep))
            {
                let dep_env = resolved_group_env(config, config_dir, &dep).ok();
                let dep_cwd = config.groups.get(&dep).and_then(|dg| {
                    dg.cwd.as_deref().map(|c| {
                        let e = dep_env.as_ref().cloned().unwrap_or_default();
                        PathBuf::from(shell::expand_tilde(&shell::expand_env(c, &e)))
                    })
                });
                println!("Awaiting healthy status for dependency '{}'...", dep);
                crate::health::wait_for_healthy_with_context(
                    &dep,
                    hc,
                    None,
                    dep_cwd.as_deref(),
                    dep_env.as_ref(),
                )?;
                verified_healthy.insert(dep);
            }
        }
    }

    let _ = std::fs::create_dir_all(state_dir);
    let log_path = State::log_file(state_dir, name);

    let should_supervise = config
        .groups
        .get(name)
        .and_then(|g| g.restart_policy.as_ref())
        .is_some_and(|rp| rp.should_supervise());

    println!("Drawing thread '{}' in background...", name);

    let pid = if should_supervise {
        let exe = std::env::current_exe()
            .map_err(|e| Error::system(format!("Failed to locate fates binary: {}", e)))?;
        let abs_config = if Path::new(config_path).exists() {
            std::fs::canonicalize(config_path).unwrap_or_else(|_| PathBuf::from(config_path))
        } else {
            PathBuf::from(config_path)
        };
        let mut sup_cmd = Command::new(exe);
        sup_cmd
            .arg("--config")
            .arg(&abs_config)
            .arg("--state-dir")
            .arg(state_dir)
            .arg("__supervise")
            .arg(name)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            sup_cmd.pre_exec(|| {
                nix::unistd::setpgid(Pid::from_raw(0), Pid::from_raw(0))
                    .map_err(std::io::Error::other)?;
                Ok(())
            });
        }
        let sup_child = sup_cmd.spawn().map_err(|e| {
            Error::system(format!("Failed to spawn supervisor for '{}': {}", name, e))
        })?;
        let sup_pid = sup_child.id();

        {
            let _lock = StateLock::acquire(state_dir)?;
            let mut state = State::load(state_dir);
            if let Some(ps) = state.processes.get_mut(name) {
                ps.supervisor_pid = Some(sup_pid);
                ps.restart_count = 0;
                ps.last_exit_code = None;
            }
            if let Err(e) = state.save(state_dir) {
                let _ = signal::kill(Pid::from_raw(-(sup_pid as i32)), Signal::SIGKILL);
                return Err(e);
            }
        }

        // Briefly wait for the supervisor to spawn the initial child and publish its PID
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut child_pid = None;
        while Instant::now() < deadline {
            {
                let _lock = StateLock::acquire(state_dir)?;
                let state = State::load(state_dir);
                if let Some(ps) = state.processes.get(name)
                    && ps.pid.is_some()
                {
                    child_pid = ps.pid;
                    break;
                }
            }
            if !supervisor_is_alive(sup_pid, name) {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }

        println!(
            "Thread '{}' drawing (supervised, supervisor PID: {}, PID: {}). Logs: {}",
            name,
            sup_pid,
            child_pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "starting".to_string()),
            log_path.display()
        );
        child_pid
    } else {
        let child = spawn_target_child(&args, cwd.as_deref(), &merged_env, &log_path)?;
        let pid = child.id();
        {
            let _lock = StateLock::acquire(state_dir)?;
            let mut state = State::load(state_dir);
            if let Some(ps) = state.processes.get_mut(name) {
                ps.pid = Some(pid);
                ps.supervisor_pid = None;
                ps.restart_count = 0;
                ps.last_exit_code = None;
            }
            if let Err(e) = state.save(state_dir) {
                let _ = signal::kill(Pid::from_raw(-(pid as i32)), Signal::SIGKILL);
                return Err(e);
            }
        }
        println!(
            "Thread '{}' drawing. PID: {}. Logs: {}",
            name,
            pid,
            log_path.display()
        );
        Some(pid)
    };

    if let Some(hc) = config.groups.get(name).and_then(|g| g.healthcheck.as_ref()) {
        println!("Performing initial health check for thread '{}'...", name);
        let cwd_path = cwd.as_deref().map(Path::new);
        match crate::health::wait_for_healthy_with_context(
            name,
            hc,
            if should_supervise { None } else { pid },
            cwd_path,
            Some(&merged_env),
        ) {
            Ok(()) => {
                verified_healthy.insert(name.to_string());
            }
            Err(e) => {
                eprintln!("Warning: Initial health check for '{}' failed: {}", name, e);
            }
        }
    }
    Ok(())
}

fn append_supervisor_log(log_path: &Path, msg: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
    {
        let _ = writeln!(f, "[fates-supervisor] {}", msg);
    }
}

/// Internal background supervisor spawned by `fates draw` when a group has a
/// `restart_policy` with `condition != "never"`.
pub fn supervise(name: String, config_path: &str, state_dir: &Path) -> Result<(), Error> {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    unsafe {
        let _ = signal::signal(Signal::SIGTERM, SigHandler::Handler(handle_supervisor_stop));
        let _ = signal::signal(Signal::SIGINT, SigHandler::Handler(handle_supervisor_stop));
    }

    let config = Config::load(config_path)?;
    let config_dir = config_dir_of(config_path);
    let merged_env = resolved_group_env(&config, &config_dir, &name)?;

    let (args, cwd) = {
        let _lock = StateLock::acquire(state_dir)?;
        let state = State::load(state_dir);
        let ps = state
            .processes
            .get(&name)
            .ok_or_else(|| Error::command(format!("Group '{}' not found in state.", name)))?;
        (
            effective_args(ps),
            resolve_group_cwd(&name, &config, ps, &merged_env),
        )
    };

    let policy = config
        .groups
        .get(&name)
        .and_then(|g| g.restart_policy.clone())
        .unwrap_or(crate::health::RestartPolicyConfig {
            condition: "never".to_string(),
            max_retries: 0,
            backoff_ms: 500,
        });
    let grace = Duration::from_millis(
        config
            .groups
            .get(&name)
            .and_then(|g| g.stop_grace_period_ms)
            .unwrap_or(5000),
    );
    let log_path = State::log_file(state_dir, &name);
    let my_pid = std::process::id();
    let mut restarts: u32 = 0;

    loop {
        if STOP_REQUESTED.load(Ordering::SeqCst) {
            break;
        }

        let mut child = match spawn_target_child(&args, cwd.as_deref(), &merged_env, &log_path) {
            Ok(c) => c,
            Err(e) => {
                append_supervisor_log(&log_path, &format!("spawn failed for '{}': {}", name, e));
                break;
            }
        };
        let child_pid = child.id();

        {
            let _lock = StateLock::acquire(state_dir)?;
            let mut state = State::load(state_dir);
            if let Some(ps) = state.processes.get_mut(&name) {
                ps.pid = Some(child_pid);
                ps.supervisor_pid = Some(my_pid);
                ps.restart_count = restarts;
            }
            let _ = state.save(state_dir);
        }

        // Wait for child exit or stop request
        let status = loop {
            if STOP_REQUESTED.load(Ordering::SeqCst) {
                let pgid = Pid::from_raw(-(child_pid as i32));
                let _ = signal::kill(pgid, Signal::SIGTERM);
                let deadline = Instant::now() + grace;
                loop {
                    if let Ok(Some(_)) = child.try_wait() {
                        break;
                    }
                    if Instant::now() >= deadline {
                        let _ = signal::kill(pgid, Signal::SIGKILL);
                        let _ = child.wait();
                        break;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                clear_supervised_state(state_dir, &name, my_pid);
                return Ok(());
            }

            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => thread::sleep(Duration::from_millis(30)),
                Err(_) => break std::process::ExitStatus::from_raw(1),
            }
        };

        let exit_code = status.code().or_else(|| status.signal().map(|s| -s));
        {
            let _lock = StateLock::acquire(state_dir)?;
            let mut state = State::load(state_dir);
            if let Some(ps) = state.processes.get_mut(&name) {
                ps.pid = None;
                ps.last_exit_code = exit_code;
            }
            let _ = state.save(state_dir);
        }

        if STOP_REQUESTED.load(Ordering::SeqCst) {
            break;
        }

        if !policy.should_restart(status.success()) {
            append_supervisor_log(
                &log_path,
                &format!(
                    "'{}' exited with code {:?}; restart policy '{}' does not restart.",
                    name, exit_code, policy.condition
                ),
            );
            break;
        }

        if restarts >= policy.max_retries {
            append_supervisor_log(
                &log_path,
                &format!(
                    "'{}' reached max_retries ({}); supervisor stopping.",
                    name, policy.max_retries
                ),
            );
            break;
        }

        restarts += 1;
        let delay = policy.backoff_for_attempt(restarts);
        append_supervisor_log(
            &log_path,
            &format!(
                "'{}' exited (code {:?}); restarting ({}/{}) in {}ms...",
                name,
                exit_code,
                restarts,
                policy.max_retries,
                delay.as_millis()
            ),
        );

        let sleep_end = Instant::now() + delay;
        while Instant::now() < sleep_end {
            if STOP_REQUESTED.load(Ordering::SeqCst) {
                clear_supervised_state(state_dir, &name, my_pid);
                return Ok(());
            }
            let rem = sleep_end.saturating_duration_since(Instant::now());
            thread::sleep(rem.min(Duration::from_millis(30)));
        }
    }

    clear_supervised_state(state_dir, &name, my_pid);
    Ok(())
}

fn clear_supervised_state(state_dir: &Path, name: &str, sup_pid: u32) {
    if let Ok(_lock) = StateLock::acquire(state_dir) {
        let mut state = State::load(state_dir);
        if let Some(ps) = state.processes.get_mut(name)
            && ps.supervisor_pid == Some(sup_pid)
        {
            ps.pid = None;
            ps.supervisor_pid = None;
        }
        let _ = state.save(state_dir);
    }
}

pub fn cut(
    name: Option<String>,
    force: bool,
    config_path: &str,
    state_dir: &Path,
) -> Result<(), Error> {
    let config = Config::load(config_path)?;

    let all = name.is_none();
    let targets: Vec<String> = {
        let _lock = StateLock::acquire(state_dir)?;
        let state = State::load(state_dir);
        match name {
            Some(n) => vec![n],
            None => {
                let names: Vec<String> = state.processes.keys().cloned().collect();
                let mut order = config.topological_order(&names);
                order.reverse();
                order
            }
        }
    };

    let mut first_error: Option<Error> = None;
    for n in &targets {
        if let Err(e) = cut_one(n, force, all, &config, state_dir) {
            first_error.get_or_insert(e);
        }
    }
    match first_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn cut_one(
    name: &str,
    force: bool,
    skip_if_stopped: bool,
    config: &Config,
    state_dir: &Path,
) -> Result<(), Error> {
    let grace = Duration::from_millis(
        config
            .groups
            .get(name)
            .and_then(|g| g.stop_grace_period_ms)
            .unwrap_or(5000),
    );

    let (pid_opt, sup_pid_opt, args) = {
        let _lock = StateLock::acquire(state_dir)?;
        let state = State::load(state_dir);
        let process_state = match state.processes.get(name) {
            Some(ps) => ps,
            None => {
                return Err(Error::command(format!(
                    "Group '{}' not found in state.",
                    name
                )));
            }
        };
        (
            process_state.pid,
            process_state.supervisor_pid,
            effective_args(process_state),
        )
    };

    // Supervised process path
    if let Some(sup_pid) = sup_pid_opt
        && supervisor_is_alive(sup_pid, name)
    {
        println!(
            "Cutting supervised thread '{}' (supervisor PID {})...",
            name, sup_pid
        );
        if force {
            println!("  Sending SIGKILL (--force)...");
            let _ = signal::kill(Pid::from_raw(sup_pid as i32), Signal::SIGKILL);
            if let Some(child_pid) = pid_opt
                && !pid_is_stale(child_pid, &args)
            {
                let _ = signal::kill(Pid::from_raw(-(child_pid as i32)), Signal::SIGKILL);
            }
        } else {
            println!("  Sending SIGTERM to supervisor...");
            let _ = signal::kill(Pid::from_raw(sup_pid as i32), Signal::SIGTERM);
            let deadline = Instant::now() + grace + Duration::from_millis(500);
            while Instant::now() < deadline && supervisor_is_alive(sup_pid, name) {
                thread::sleep(Duration::from_millis(30));
            }
            if supervisor_is_alive(sup_pid, name) {
                println!("  Grace period elapsed. Sending SIGKILL...");
                let _ = signal::kill(Pid::from_raw(sup_pid as i32), Signal::SIGKILL);
                if let Some(child_pid) = pid_opt
                    && !pid_is_stale(child_pid, &args)
                {
                    let _ = signal::kill(Pid::from_raw(-(child_pid as i32)), Signal::SIGKILL);
                }
            }
        }

        let _lock = StateLock::acquire(state_dir)?;
        let mut state = State::load(state_dir);
        if let Some(ps) = state.processes.get_mut(name) {
            ps.pid = None;
            ps.supervisor_pid = None;
        }
        state.save(state_dir)?;
        println!(
            "Thread '{}' cut{}.",
            name,
            if force { " (forced)" } else { "" }
        );
        return Ok(());
    }

    let Some(pid) = pid_opt else {
        if sup_pid_opt.is_some() {
            let _lock = StateLock::acquire(state_dir)?;
            let mut state = State::load(state_dir);
            if let Some(ps) = state.processes.get_mut(name) {
                ps.supervisor_pid = None;
            }
            state.save(state_dir)?;
        }
        if skip_if_stopped {
            println!("Thread '{}' is not running, skipping.", name);
            return Ok(());
        }
        return Err(Error::command(format!("Thread '{}' is not running.", name)));
    };

    // Never signal a PID that no longer belongs to this command: the OS may
    // have reused it for an unrelated process, and a negative-PID kill would
    // hit that process's whole group.
    if pid_is_stale(pid, &args) {
        let _lock = StateLock::acquire(state_dir)?;
        let mut state = State::load(state_dir);
        if let Some(ps) = state.processes.get_mut(name) {
            ps.pid = None;
            ps.supervisor_pid = None;
        }
        state.save(state_dir)?;
        if skip_if_stopped {
            println!(
                "Thread '{}' already exited (cleared stale PID {}), skipping.",
                name, pid
            );
            return Ok(());
        }
        return Err(Error::command(format!(
            "Thread '{}' is not running (stale PID {} no longer matches the command).",
            name, pid
        )));
    }

    // Negative PID to kill the entire process group
    let p = Pid::from_raw(-(pid as i32));

    println!("Cutting thread '{}' (PID {})...", name, pid);

    let kill_result = if force {
        println!("  Sending SIGKILL (--force)...");
        match signal::kill(p, Signal::SIGKILL) {
            Ok(_) => {
                let deadline = Instant::now() + Duration::from_millis(500);
                while Instant::now() < deadline && !pid_is_stale(pid, &args) {
                    thread::sleep(Duration::from_millis(20));
                }
                Ok(true)
            }
            Err(e) => Err(Error::system(format!(
                "Failed to send SIGKILL to PID {}: {}",
                pid, e
            ))),
        }
    } else {
        // Graceful: SIGTERM first, wait up to `stop_grace_period_ms` (default 5s), then SIGKILL
        println!("  Sending SIGTERM...");
        match signal::kill(p, Signal::SIGTERM) {
            Ok(_) => {
                let deadline = Instant::now() + grace;
                let step = Duration::from_millis(50);
                let still_alive = loop {
                    if pid_is_stale(pid, &args) || !pid_is_running(pid) {
                        break false;
                    }
                    if Instant::now() >= deadline {
                        break true;
                    }
                    let rem = deadline.saturating_duration_since(Instant::now());
                    thread::sleep(rem.min(step));
                };
                if still_alive {
                    println!("  Grace period elapsed. Sending SIGKILL...");
                    let _ = signal::kill(p, Signal::SIGKILL);
                    let kill_deadline = Instant::now() + Duration::from_millis(500);
                    while Instant::now() < kill_deadline && !pid_is_stale(pid, &args) {
                        thread::sleep(Duration::from_millis(20));
                    }
                }
                Ok(false)
            }
            Err(e) => Err(Error::system(format!(
                "Failed to send SIGTERM to PID {}: {}",
                pid, e
            ))),
        }
    };

    {
        let _lock = StateLock::acquire(state_dir)?;
        let mut state = State::load(state_dir);
        if let Some(ps) = state.processes.get_mut(name) {
            ps.pid = None;
            ps.supervisor_pid = None;
        }
        state.save(state_dir)?;
    }

    match kill_result {
        Ok(forced) => {
            println!(
                "Thread '{}' cut{}.",
                name,
                if forced { " (forced)" } else { "" }
            );
            Ok(())
        }
        Err(e) => Err(e),
    }
}

pub fn unspin(
    name: Option<String>,
    all: bool,
    stopped: bool,
    force: bool,
    logs: bool,
    config_path: &str,
    state_dir: &Path,
) -> Result<(), Error> {
    let config = Config::load(config_path)?;
    let targets: Vec<String> = {
        let _lock = StateLock::acquire(state_dir)?;
        let state = State::load(state_dir);
        if let Some(n) = name {
            if !state.processes.contains_key(&n) {
                return Err(Error::command(format!("Group '{}' not found in state.", n)));
            }
            vec![n]
        } else if all || stopped {
            let mut names: Vec<String> = state.processes.keys().cloned().collect();
            names.sort();
            names
        } else {
            return Err(Error::command("Specify a group name, --all, or --stopped."));
        }
    };

    if targets.is_empty() {
        println!("No process groups found in state.");
        return Ok(());
    }

    let mut removed = Vec::new();
    for target in &targets {
        let is_active = {
            let _lock = StateLock::acquire(state_dir)?;
            let state = State::load(state_dir);
            state.processes.get(target).is_some_and(|ps| {
                let args = effective_args(ps);
                let child_alive = ps
                    .pid
                    .is_some_and(|pid| pid_is_running(pid) && !pid_is_stale(pid, &args));
                let sup_alive = ps
                    .supervisor_pid
                    .is_some_and(|sup| supervisor_is_alive(sup, target));
                child_alive || sup_alive
            })
        };

        if is_active {
            if stopped && !all {
                continue;
            }
            if !force {
                return Err(Error::command(format!(
                    "Group '{}' is still running. Stop it with `fates cut {}` or pass `--force`.",
                    target, target
                )));
            }
            cut_one(target, true, true, &config, state_dir)?;
        }

        {
            let _lock = StateLock::acquire(state_dir)?;
            let mut state = State::load(state_dir);
            state.processes.remove(target);
            state.save(state_dir)?;
        }

        if logs {
            remove_group_logs(state_dir, target);
        }
        removed.push(target.clone());
    }

    if removed.is_empty() {
        println!("No stopped groups to remove.");
    } else {
        for r in &removed {
            println!(
                "Unspun thread '{}'{}",
                r,
                if logs { " (and removed logs)" } else { "" }
            );
        }
    }
    Ok(())
}

fn remove_group_logs(state_dir: &Path, name: &str) {
    let base = State::log_file(state_dir, name);
    let _ = std::fs::remove_file(&base);
    if let (Some(prefix), Ok(entries)) = (
        base.file_name().and_then(|n| n.to_str()),
        std::fs::read_dir(state_dir),
    ) {
        let backup_prefix = format!("{}.", prefix);
        for entry in entries.flatten() {
            let fname = entry.file_name();
            if fname.to_string_lossy().starts_with(&backup_prefix) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

struct ProcInfo {
    status: &'static str,
    pid: Option<u32>,
    cpu: Option<f32>,
    memory_bytes: Option<u64>,
    uptime_seconds: Option<u64>,
}

/// Gather live process info for a group, clearing stale PIDs. Shared by the
/// `loom` table and `loom --json` views.
fn collect_proc_info(
    name: &str,
    proc_state: &mut ProcessState,
    sys: &System,
    state_changed: &mut bool,
) -> ProcInfo {
    let mut status = "STOPPED";
    let mut pid = None;
    let mut cpu = None;
    let mut memory_bytes = None;
    let mut uptime_seconds = None;

    let sup_alive = proc_state
        .supervisor_pid
        .is_some_and(|sup| supervisor_is_alive(sup, name));
    if proc_state.supervisor_pid.is_some() && !sup_alive {
        proc_state.supervisor_pid = None;
        *state_changed = true;
    }

    if let Some(p) = proc_state.pid {
        let sys_pid = sysinfo::Pid::from_u32(p);
        if let Some(proc) = sys.process(sys_pid) {
            if pid_is_stale(p, &effective_args(proc_state)) {
                proc_state.pid = None;
                *state_changed = true;
            } else {
                status = "RUNNING";
                pid = Some(p);
                cpu = Some(proc.cpu_usage());
                memory_bytes = Some(proc.memory());
                uptime_seconds = Some(proc.run_time());
            }
        } else {
            proc_state.pid = None;
            *state_changed = true;
        }
    }

    if status == "STOPPED" && sup_alive {
        status = "RESTARTING";
    }

    ProcInfo {
        status,
        pid,
        cpu,
        memory_bytes,
        uptime_seconds,
    }
}

pub fn loom(json: bool, watch: Option<u64>, state_dir: &Path) -> Result<(), Error> {
    match watch {
        Some(interval) => {
            let interval = Duration::from_millis(interval.saturating_mul(1000));
            if json {
                // JSON watch: just re-print the payload every interval.
                loop {
                    loom_once(json, state_dir)?;
                    thread::sleep(interval);
                }
            } else if std::io::stdout().is_terminal() {
                crate::dashboard::run_watch(interval, state_dir)
            } else {
                // Not a terminal (pipe, script, test): clear + re-print the
                // plain dashboard so the loop still refreshes visibly.
                loop {
                    print!("\x1b[2J\x1b[H");
                    loom_once(json, state_dir)?;
                    std::io::stdout().flush().ok();
                    thread::sleep(interval);
                }
            }
        }
        None => loom_once(json, state_dir),
    }
}

/// Collect live rows and totals for the dashboard, clearing stale PIDs. Empty
/// state returns `None`. Shared by the table, `--json`, and interactive watch.
pub(crate) fn loom_rows(
    state_dir: &Path,
) -> Result<Option<(Vec<crate::dashboard::Row>, crate::dashboard::Totals, bool)>, Error> {
    let _lock = StateLock::acquire(state_dir)?;
    let mut state = State::load(state_dir);
    if state.processes.is_empty() {
        return Ok(None);
    }

    let mut sys = System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    thread::sleep(Duration::from_millis(50));
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);

    let mut state_changed = false;
    let mut names: Vec<String> = state.processes.keys().cloned().collect();
    names.sort();

    let mut rows = Vec::new();
    let mut totals = crate::dashboard::Totals::default();
    for name in &names {
        let proc_state = state.processes.get_mut(name).unwrap();
        let info = collect_proc_info(name, proc_state, &sys, &mut state_changed);
        let running = info.status == "RUNNING" || info.status == "RESTARTING";
        if running {
            totals.running += 1;
            totals.total_cpu += info.cpu.unwrap_or(0.0);
            totals.total_memory_bytes += info.memory_bytes.unwrap_or(0);
        }
        rows.push(crate::dashboard::Row {
            name: name.clone(),
            running,
            pid: info.pid,
            cpu: info.cpu,
            memory_bytes: info.memory_bytes,
            uptime_seconds: info.uptime_seconds,
            cmd: proc_state.cmd.clone(),
            cwd: proc_state.cwd.clone(),
        });
    }

    if state_changed {
        state.save(state_dir)?;
    }
    Ok(Some((rows, totals, state_changed)))
}

fn loom_once(json: bool, state_dir: &Path) -> Result<(), Error> {
    let Some((rows, totals, _)) = loom_rows(state_dir)? else {
        if json {
            println!("[]");
        } else {
            println!("No process groups found in state.");
        }
        return Ok(());
    };

    if json {
        let entries: Vec<serde_json::Value> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "name": r.name,
                    "status": if r.running { "RUNNING" } else { "STOPPED" },
                    "pid": r.pid,
                    "cmd": r.cmd,
                    "cwd": r.cwd,
                    "cpu_percent": r.cpu,
                    "memory_bytes": r.memory_bytes,
                    "uptime_seconds": r.uptime_seconds,
                })
            })
            .collect();
        let output = serde_json::to_string_pretty(&entries)
            .map_err(|e| Error::system(format!("Failed to serialize loom output: {}", e)))?;
        println!("{}", output);
    } else if std::io::stdout().is_terminal() {
        print!("{}", crate::dashboard::render_colored(&rows, &totals, None));
    } else {
        print!("{}", crate::dashboard::render_plain(&rows, &totals));
    }
    std::io::stdout().flush().ok();
    Ok(())
}

pub fn weave(name: String, config_path: &str) -> Result<(), Error> {
    let config = Config::load(config_path)?;

    if !config.groups.contains_key(&name) {
        return Err(Error::command(format!(
            "Group '{}' not found in '{}'",
            name, config_path
        )));
    }

    println!("{}", name);
    let mut visited = HashSet::new();
    visited.insert(name.clone());

    if let Some(group) = config.groups.get(&name) {
        let deps = group.depends_names();
        let len = deps.len();
        for (i, dep) in deps.iter().enumerate() {
            let dep_is_last = i == len - 1;
            print_tree(dep, &config, "", dep_is_last, &mut visited);
        }
    }
    Ok(())
}

fn print_tree(
    name: &str,
    config: &Config,
    prefix: &str,
    is_last: bool,
    visited: &mut HashSet<String>,
) {
    let marker = if is_last { "└── " } else { "├── " };
    println!("{}{}{}", prefix, marker, name);

    if visited.contains(name) {
        println!(
            "{}{} [CYCLE DETECTED]",
            prefix,
            if is_last { "    " } else { "│   " }
        );
        return;
    }
    visited.insert(name.to_string());

    if let Some(group) = config.groups.get(name) {
        let child_prefix = format!("{}{}", prefix, if is_last { "    " } else { "│   " });
        let deps = group.depends_names();
        let len = deps.len();
        for (i, dep) in deps.iter().enumerate() {
            let dep_is_last = i == len - 1;
            print_tree(dep, config, &child_prefix, dep_is_last, visited);
        }
    }
    visited.remove(name);
}

pub fn omen(
    name: String,
    json: bool,
    tail: usize,
    config_path: &str,
    state_dir: &Path,
) -> Result<(), Error> {
    let config = Config::load(config_path).unwrap_or_default();
    let config_dir = config_dir_of(config_path);
    let group_cfg = config.groups.get(&name);

    let (
        cmd,
        cwd,
        status,
        pid,
        supervisor_pid,
        restart_count,
        last_exit_code,
        cpu,
        memory_bytes,
        uptime_seconds,
        executable,
        stale_note,
    ) = {
        let _lock = StateLock::acquire(state_dir)?;
        let mut state = State::load(state_dir);
        let proc_state = match state.processes.get_mut(&name) {
            Some(ps) => ps,
            None => {
                return Err(Error::command(format!(
                    "Group '{}' not found in state.",
                    name
                )));
            }
        };

        let mut state_changed = false;
        let sup_alive = proc_state
            .supervisor_pid
            .is_some_and(|sup| supervisor_is_alive(sup, &name));
        if proc_state.supervisor_pid.is_some() && !sup_alive {
            proc_state.supervisor_pid = None;
            state_changed = true;
        }

        let mut status = "STOPPED";
        let mut live_pid = None;
        let mut cpu = None;
        let mut memory_bytes = None;
        let mut uptime_seconds = None;
        let mut executable = None;
        let mut stale_note = None;

        if let Some(p) = proc_state.pid {
            let mut sys = System::new_all();
            sys.refresh_all();
            thread::sleep(Duration::from_millis(80));
            sys.refresh_all();

            let sys_pid = sysinfo::Pid::from_u32(p);
            if let Some(proc) = sys.process(sys_pid) {
                if pid_is_stale(p, &effective_args(proc_state)) {
                    stale_note = Some(p);
                    proc_state.pid = None;
                    state_changed = true;
                } else {
                    status = "RUNNING";
                    live_pid = Some(p);
                    cpu = Some(proc.cpu_usage());
                    memory_bytes = Some(proc.memory());
                    uptime_seconds = Some(proc.run_time());
                    executable = proc.exe().map(|e| e.display().to_string());
                }
            } else {
                stale_note = Some(p);
                proc_state.pid = None;
                state_changed = true;
            }
        }

        if status == "STOPPED" && sup_alive {
            status = "RESTARTING";
        }

        let snapshot = (
            proc_state.cmd.clone(),
            proc_state.cwd.clone(),
            status,
            live_pid,
            proc_state.supervisor_pid,
            proc_state.restart_count,
            proc_state.last_exit_code,
            cpu,
            memory_bytes,
            uptime_seconds,
            executable,
            stale_note,
        );

        if state_changed {
            state.save(state_dir)?;
        }
        snapshot
    };

    // Live health check when running and configured
    let health_status = if status == "RUNNING" {
        if let Some(hc) = group_cfg.and_then(|g| g.healthcheck.as_ref()) {
            let env = resolved_group_env(&config, &config_dir, &name).ok();
            let cwd_path = cwd.as_deref().map(Path::new);
            if crate::health::probe_with_context(hc, cwd_path, env.as_ref()) {
                Some("HEALTHY")
            } else {
                Some("UNHEALTHY")
            }
        } else {
            None
        }
    } else {
        None
    };

    let deps: Vec<String> = group_cfg.map(|g| g.depends_names()).unwrap_or_default();
    let restart_policy = group_cfg.and_then(|g| g.restart_policy.as_ref());

    let log_path = State::log_file(state_dir, &name);
    let recent_logs: Vec<String> = if tail > 0 && log_path.exists() {
        tail_bytes(&log_path, tail)
            .ok()
            .map(|buf| {
                String::from_utf8_lossy(&buf)
                    .lines()
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    if json {
        let payload = serde_json::json!({
            "name": name,
            "cmd": cmd,
            "cwd": cwd,
            "status": status,
            "pid": pid,
            "supervisor_pid": supervisor_pid,
            "restart_count": restart_count,
            "last_exit_code": last_exit_code,
            "health": health_status,
            "depends": deps,
            "restart_policy": restart_policy,
            "cpu_percent": cpu,
            "memory_bytes": memory_bytes,
            "uptime_seconds": uptime_seconds,
            "executable": executable,
            "log_file": log_path.display().to_string(),
            "recent_logs": recent_logs,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|e| Error::system(format!("Failed to serialize omen output: {}", e)))?
        );
        return Ok(());
    }

    println!("========================================");
    println!(" OMEN: {}", name);
    println!("========================================");
    println!("Command:     {}", cmd);
    println!("CWD:         {}", cwd.as_deref().unwrap_or("[Default]"));
    if let Some(stale_pid) = stale_note {
        println!("Status:      {} (Stale PID {})", status, stale_pid);
    } else {
        println!("Status:      {}", status);
    }
    if let Some(p) = pid {
        println!("PID:         {}", p);
    }
    if let Some(sup) = supervisor_pid {
        println!("Supervisor:  PID {}", sup);
    }
    if let Some(h) = health_status {
        println!("Health:      {}", h);
    }
    if let Some(rp) = restart_policy {
        println!(
            "Restart:     {} (restarts: {}/{}, backoff: {}ms)",
            rp.condition, restart_count, rp.max_retries, rp.backoff_ms
        );
    } else if restart_count > 0 {
        println!("Restarts:    {}", restart_count);
    }
    if let Some(code) = last_exit_code {
        println!("Last Exit:   {}", code);
    }
    if !deps.is_empty() {
        println!("Depends On:  {}", deps.join(", "));
    }
    if let Some(c) = cpu {
        println!("CPU Usage:   {:.1}%", c);
    }
    if let Some(mem) = memory_bytes {
        println!(
            "Memory:      {:.1} MB ({} bytes)",
            mem as f64 / 1024.0 / 1024.0,
            mem
        );
    }
    if let Some(secs) = uptime_seconds {
        let hours = secs / 3600;
        let mins = (secs % 3600) / 60;
        let rem = secs % 60;
        println!(
            "Uptime:      {}h {}m {}s ({} seconds)",
            hours, mins, rem, secs
        );
    }
    if let Some(exe) = executable {
        println!("Executable:  {}", exe);
    }
    if !recent_logs.is_empty() {
        println!("----------------------------------------");
        println!("Recent Logs (last {} line(s)):", recent_logs.len());
        for line in &recent_logs {
            println!("  {}", line);
        }
    }
    println!("========================================");
    Ok(())
}

/// Return the last `n` lines of the file, reading only from the end of the
/// file instead of loading the whole thing into memory. Uses a reverse scan
/// in chunks so `--tail` stays cheap even on very large logs.
pub(crate) fn tail_bytes(path: &Path, n: usize) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};

    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    if n == 0 || len == 0 {
        return Ok(Vec::new());
    }

    const CHUNK: u64 = 8192;
    let mut pos = len;
    let mut newlines_seen = 0;
    let mut start = 0;
    let mut skip_trailing_newline = true;

    'scan: loop {
        if pos == 0 {
            break;
        }
        let read_from = pos.saturating_sub(CHUNK);
        f.seek(SeekFrom::Start(read_from))?;
        let mut chunk = vec![0u8; (pos - read_from) as usize];
        f.read_exact(&mut chunk)?;

        for (i, &b) in chunk.iter().enumerate().rev() {
            if b != b'\n' {
                skip_trailing_newline = false;
                continue;
            }
            if skip_trailing_newline {
                skip_trailing_newline = false;
                continue;
            }
            newlines_seen += 1;
            if newlines_seen >= n {
                start = read_from + i as u64 + 1;
                break 'scan;
            }
        }
        pos = read_from;
    }

    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(buf)
}

/// Follow the log file, printing newly appended bytes until interrupted.
/// Re-opens the file if it shrinks (rotation), so a rotated log is followed
/// seamlessly. When `tail` is given, the last `n` lines are printed first
/// (like `tail -f -n N`) before following from where they ended.
fn follow_log(log_path: &Path, tail: Option<usize>) -> Result<(), Error> {
    use std::io::{Read, Seek, SeekFrom};

    let mut f = std::fs::File::open(log_path).map_err(|e| {
        Error::system(format!(
            "Failed to open log file '{}': {}",
            log_path.display(),
            e
        ))
    })?;
    let mut offset = match tail {
        Some(0) | None => f.metadata().map(|m| m.len()).unwrap_or(0),
        Some(n) => {
            let buf = tail_bytes(log_path, n).map_err(|e| {
                Error::system(format!(
                    "Failed to read tail of log file '{}': {}",
                    log_path.display(),
                    e
                ))
            })?;
            print!("{}", String::from_utf8_lossy(&buf));
            std::io::stdout().flush().ok();
            std::fs::metadata(log_path)
                .map(|m| m.len())
                .unwrap_or(buf.len() as u64)
        }
    };

    loop {
        let current_len = std::fs::metadata(log_path).map(|m| m.len()).unwrap_or(0);
        if current_len < offset {
            // The log was rotated: reopen the new file and start from the top.
            f = std::fs::File::open(log_path).map_err(|e| {
                Error::system(format!(
                    "Failed to reopen rotated log file '{}': {}",
                    log_path.display(),
                    e
                ))
            })?;
            offset = 0;
        }

        f.seek(SeekFrom::Start(offset)).ok();
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).map_err(|e| {
            Error::system(format!(
                "Failed to read log file '{}': {}",
                log_path.display(),
                e
            ))
        })?;
        if !buf.is_empty() {
            print!("{}", String::from_utf8_lossy(&buf));
            std::io::stdout().flush().ok();
            offset += buf.len() as u64;
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn format_log_prefix(name: &str, color: &str, use_color: bool) -> String {
    if use_color {
        format!("\x1b[{}m[{}]\x1b[0m", color, name)
    } else {
        format!("[{}]", name)
    }
}

fn follow_all_logs(state_dir: &Path, tail: Option<usize>) -> Result<(), Error> {
    use std::io::{Read, Seek, SeekFrom};

    let mut names: Vec<String> = {
        let _lock = StateLock::acquire(state_dir)?;
        State::load(state_dir).processes.keys().cloned().collect()
    };
    names.sort();

    if names.is_empty() {
        println!("No process groups found in state.");
        return Ok(());
    }

    let use_color = std::io::stdout().is_terminal();
    let colors = ["36", "35", "32", "33", "34", "31"]; // Cyan, Magenta, Green, Yellow, Blue, Red

    struct Streamer {
        name: String,
        color: &'static str,
        file: Option<std::fs::File>,
        offset: u64,
        log_path: PathBuf,
        line_buf: String,
    }

    let mut streamers: Vec<Streamer> = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let color = colors[i % colors.len()];
        let log_path = State::log_file(state_dir, name);
        let mut file = std::fs::File::open(&log_path).ok();
        let mut offset = 0;
        if let Some(ref mut f) = file {
            if let Some(n) = tail
                && n > 0
            {
                if let Ok(buf) = tail_bytes(&log_path, n) {
                    let s = String::from_utf8_lossy(&buf);
                    let prefix = format_log_prefix(name, color, use_color);
                    for line in s.lines() {
                        println!("{} {}", prefix, line);
                    }
                    std::io::stdout().flush().ok();
                    offset = f.metadata().map(|m| m.len()).unwrap_or(0);
                }
            } else {
                offset = f.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        streamers.push(Streamer {
            name: name.clone(),
            color,
            file,
            offset,
            log_path,
            line_buf: String::new(),
        });
    }

    loop {
        let mut any_activity = false;
        for s in &mut streamers {
            if s.file.is_none() && s.log_path.exists() {
                s.file = std::fs::File::open(&s.log_path).ok();
                s.offset = 0;
            }

            if let Some(ref mut f) = s.file {
                let current_len = std::fs::metadata(&s.log_path).map(|m| m.len()).unwrap_or(0);
                if current_len < s.offset {
                    // Rotated
                    if let Ok(new_f) = std::fs::File::open(&s.log_path) {
                        *f = new_f;
                        s.offset = 0;
                    }
                }

                if f.seek(SeekFrom::Start(s.offset)).is_ok() {
                    let mut buf = Vec::new();
                    if f.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                        s.offset += buf.len() as u64;
                        any_activity = true;
                        let text = String::from_utf8_lossy(&buf);
                        s.line_buf.push_str(&text);

                        let prefix = format_log_prefix(&s.name, s.color, use_color);
                        while let Some(idx) = s.line_buf.find('\n') {
                            let line = s.line_buf[..idx].to_string();
                            s.line_buf.drain(..=idx);
                            println!("{} {}", prefix, line);
                            std::io::stdout().flush().ok();
                        }
                    }
                }
            }
        }

        if !any_activity {
            thread::sleep(Duration::from_millis(150));
        }
    }
}

fn print_all_logs(state_dir: &Path, tail: Option<usize>) -> Result<(), Error> {
    let mut names: Vec<String> = {
        let _lock = StateLock::acquire(state_dir)?;
        State::load(state_dir).processes.keys().cloned().collect()
    };
    names.sort();

    if names.is_empty() {
        println!("No process groups found in state.");
        return Ok(());
    }

    for name in &names {
        let log_path = State::log_file(state_dir, name);
        if !log_path.exists() {
            continue;
        }
        println!("==> {}.log <==", name);
        if let Some(n) = tail {
            if let Ok(buf) = tail_bytes(&log_path, n) {
                print!("{}", String::from_utf8_lossy(&buf));
                if !buf.is_empty() && !buf.ends_with(b"\n") {
                    println!();
                }
            }
        } else if let Ok(content) = std::fs::read_to_string(&log_path) {
            print!("{}", content);
            if !content.is_empty() && !content.ends_with('\n') {
                println!();
            }
        }
    }
    Ok(())
}

pub fn logs(
    name: Option<String>,
    all: bool,
    tail: Option<usize>,
    follow: bool,
    state_dir: &Path,
) -> Result<(), Error> {
    if all || name.is_none() {
        if follow {
            return follow_all_logs(state_dir, tail);
        } else {
            return print_all_logs(state_dir, tail);
        }
    }

    let name = name.unwrap();
    let log_path = State::log_file(state_dir, &name);

    if !log_path.exists() {
        return Err(Error::command(format!(
            "No log file found for '{}'. Has it been drawn yet? (expected: {})",
            name,
            log_path.display()
        )));
    }

    if follow {
        return follow_log(&log_path, tail);
    }

    if let Some(n) = tail {
        let buf = tail_bytes(&log_path, n).map_err(|e| {
            Error::system(format!(
                "Failed to read tail of log file '{}': {}",
                log_path.display(),
                e
            ))
        })?;
        print!("{}", String::from_utf8_lossy(&buf));
        if !buf.is_empty() && !buf.ends_with(b"\n") {
            println!();
        }
    } else {
        let content = std::fs::read_to_string(&log_path).map_err(|e| {
            Error::system(format!(
                "Failed to read log file '{}': {}",
                log_path.display(),
                e
            ))
        })?;
        print!("{}", content);
    }
    Ok(())
}

/// Reel a group's log file: copy the current contents to `<name>.log.1`,
/// shift older backups down by one, and truncate the live file.
pub fn reel(name: String, keep: usize, state_dir: &Path) -> Result<(), Error> {
    let _lock = StateLock::acquire(state_dir)?;
    let keep = keep.max(1);
    let log_path = State::log_file(state_dir, &name);

    if !log_path.exists() {
        return Err(Error::command(format!(
            "No log file found for '{}'. Has it been drawn yet? (expected: {})",
            name,
            log_path.display()
        )));
    }

    // Shift existing backups down: .log.1 -> .log.2, .log.2 -> .log.3, ...
    for i in (1..keep).rev() {
        let src = log_path.with_extension(format!("log.{}", i));
        let dst = log_path.with_extension(format!("log.{}", i + 1));
        if src.exists() {
            if dst.exists() {
                std::fs::remove_file(&dst).map_err(|e| {
                    Error::system(format!(
                        "Failed to remove old backup '{}': {}",
                        dst.display(),
                        e
                    ))
                })?;
            }
            std::fs::rename(&src, &dst).map_err(|e| {
                Error::system(format!(
                    "Failed to reel backup '{}' -> '{}': {}",
                    src.display(),
                    dst.display(),
                    e
                ))
            })?;
        }
    }

    // Archive the current contents and truncate the live file.
    if let Some(len) = std::fs::metadata(&log_path)
        .map(|m| m.len())
        .ok()
        .filter(|&l| l > 0)
    {
        let one = log_path.with_extension("log.1");
        std::fs::copy(&log_path, &one).map_err(|e| {
            Error::system(format!(
                "Failed to archive '{}' to '{}': {}",
                log_path.display(),
                one.display(),
                e
            ))
        })?;
        println!(
            "Archived {} ({} bytes) to {}",
            log_path.display(),
            len,
            one.display()
        );
    }

    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(&log_path)
        .map_err(|e| {
            Error::system(format!(
                "Failed to open '{}' for truncation: {}",
                log_path.display(),
                e
            ))
        })?;
    f.set_len(0).map_err(|e| {
        Error::system(format!(
            "Failed to truncate '{}': {}",
            log_path.display(),
            e
        ))
    })?;

    println!("Reeled log for '{}' (keeping {} backup(s)).", name, keep);
    Ok(())
}

/// Block until the given group's process (and any active supervisor) has exited.
/// A stopped group (or one that already exited) returns immediately.
pub fn wait(name: String, timeout: Option<u64>, state_dir: &Path) -> Result<(), Error> {
    let (pid, sup_pid, args) = {
        let _lock = StateLock::acquire(state_dir)?;
        let state = State::load(state_dir);
        let proc_state = state
            .processes
            .get(&name)
            .ok_or_else(|| Error::command(format!("Group '{}' not found in state.", name)))?;
        (
            proc_state.pid,
            proc_state.supervisor_pid,
            effective_args(proc_state),
        )
    };

    if pid.is_none() && sup_pid.is_none() {
        return Ok(());
    }

    let deadline = timeout.map(|t| Instant::now() + Duration::from_secs(t));
    loop {
        let still_active = if let Some(sup) = sup_pid {
            supervisor_is_alive(sup, &name)
        } else if let Some(p) = pid {
            !pid_is_stale(p, &args)
        } else {
            false
        };

        if !still_active {
            return Ok(());
        }
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            return Err(Error::command(format!(
                "Timed out waiting for '{}' to exit after {}s.",
                name,
                timeout.unwrap_or(0)
            )));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

const STARTER_CONFIG: &str = r#"# FATES starter config
#
# Validate with:
#   fates check
#
# Bring up the whole stack with:
#   fates draw --all
#
# Per-group options:
#   cmd:                  shell command to run (required)
#   cwd:                  working directory (optional)
#   depends:              groups to start first (optional)
#   env:                  inline environment variables (optional)
#   env_file:             path or list of .env files (optional)
#   healthcheck:          tcp / http / exec_cmd readiness probe (optional)
#   restart_policy:       auto-restart supervisor settings (optional)
#   stop_grace_period_ms: graceful SIGTERM timeout in ms (default: 5000)

groups:
  web:
    cmd: python3 -m http.server 8000
    cwd: ~

  # db:
  #   cmd: postgres -D ~/data/pgdata
  #   healthcheck:
  #     tcp: "127.0.0.1:5432"
  #     interval_ms: 500
  #     timeout_ms: 2000
  #     retries: 10
  #   restart_policy:
  #     condition: on_failure
  #     max_retries: 5
  #     backoff_ms: 1000
  #   env:
  #     PGDATA: ~/data/pgdata
"#;

/// Write a starter `fates.yaml` template. Refuses to overwrite an existing
/// file.
pub fn init(path: &str) -> Result<(), Error> {
    let target = Path::new(path);
    if target.exists() {
        return Err(Error::command(format!(
            "'{}' already exists. Refusing to overwrite.",
            path
        )));
    }
    std::fs::write(target, STARTER_CONFIG)
        .map_err(|e| Error::system(format!("Failed to write '{}': {}", path, e)))?;
    println!("Wrote starter config to '{}'.", path);
    Ok(())
}

/// Stop a group if it is running, otherwise leave it alone. Unlike `cut`, a
/// stopped group is not an error here: respin draws a fresh instance either
/// way. Stale PIDs are cleared so the draw phase can start cleanly.
fn stop_if_running(
    name: &str,
    force: bool,
    config: &Config,
    state_dir: &Path,
) -> Result<(), Error> {
    let should_cut = {
        let _lock = StateLock::acquire(state_dir)?;
        let mut state = State::load(state_dir);
        let Some(ps) = state.processes.get_mut(name) else {
            return Ok(());
        };
        let args = effective_args(ps);
        let sup_alive = ps
            .supervisor_pid
            .is_some_and(|sup| supervisor_is_alive(sup, name));
        if sup_alive {
            true
        } else if let Some(pid) = ps.pid {
            if pid_is_stale(pid, &args) {
                ps.pid = None;
                ps.supervisor_pid = None;
                state.save(state_dir)?;
                false
            } else {
                true
            }
        } else {
            if ps.supervisor_pid.is_some() {
                ps.supervisor_pid = None;
                state.save(state_dir)?;
            }
            false
        }
    };

    if should_cut {
        cut_one(name, force, true, config, state_dir)
    } else {
        Ok(())
    }
}

pub fn respin(
    name: Option<String>,
    force: bool,
    config_path: &str,
    state_dir: &Path,
) -> Result<(), Error> {
    let config = Config::load(config_path)?;
    let config_dir = config_dir_of(config_path);

    let forward_targets: Vec<String> = {
        let _lock = StateLock::acquire(state_dir)?;
        let state = State::load(state_dir);
        match name {
            Some(n) => vec![n],
            None => {
                let names: Vec<String> = state.processes.keys().cloned().collect();
                config.topological_order(&names)
            }
        }
    };

    // Phase 1: stop dependents first (reverse topological order)
    let mut first_error: Option<Error> = None;
    let mut failed_stop: HashSet<String> = HashSet::new();
    for n in forward_targets.iter().rev() {
        if let Err(e) = stop_if_running(n, force, &config, state_dir) {
            failed_stop.insert(n.clone());
            first_error.get_or_insert(e);
        }
    }

    // Phase 2: start dependencies first (forward topological order)
    let mut verified_healthy = HashSet::new();
    for n in &forward_targets {
        if failed_stop.contains(n) {
            continue;
        }
        if let Err(e) = draw_one(
            n,
            &config,
            config_path,
            &config_dir,
            state_dir,
            &mut verified_healthy,
        ) {
            first_error.get_or_insert(e);
        }
    }

    match first_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}
