use crate::output_model::{
    Acknowledgment, Changes, Outcome, Rename, Scale, ServiceOutcome, ServiceResult,
};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use interprocess::local_socket::ListenerOptions;
use interprocess::local_socket::tokio::Stream;
use interprocess::local_socket::traits::tokio::Listener as _;
use regex::Regex;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command as TokioCommand;
use tokio::sync::{Mutex, watch};
use tokio::time::sleep;

use crate::cli::DaemonArgs;
use crate::config::{build_process_instances, collect_process_subset, load_project};
use crate::ipc::{Request, Response, to_socket_name};
use crate::model::{
    DependencyCondition, ExitMode, ProcessRuntime, ProcessSnapshot, ProcessStatus, RestartPolicy,
    RuntimePaths,
};
#[cfg(unix)]
use crate::paths::FILE_MODE;
use crate::paths::{create_dir_secure, runtime_paths_for};

/// Compile a `ready_log_line` pattern, falling back to a literal (escaped)
/// match if the user-supplied pattern isn't a valid regex. The escaped
/// fallback is guaranteed-valid regex, so this never panics.
fn compile_ready_pattern(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|_| {
        // `regex::escape` returns a string of literal characters only, which
        // is always a valid regex. If this somehow fails, fall back to a
        // never-matching pattern rather than panicking.
        Regex::new(&regex::escape(pattern))
            .unwrap_or_else(|_| Regex::new("$.^").expect("never-matching pattern is valid regex"))
    })
}

/// Open a file with restrictive 0o600 permissions on Unix, and defensively
/// tighten the mode if the file already existed with looser permissions.
#[cfg(unix)]
fn open_secure_append(path: &Path) -> std::io::Result<fs::File> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(FILE_MODE)
        .open(path)?;
    // If the file existed before this call, `mode` is ignored and we must
    // tighten it explicitly.
    fs::set_permissions(path, fs::Permissions::from_mode(FILE_MODE))?;
    Ok(file)
}

#[cfg(not(unix))]
fn open_secure_append(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new().create(true).append(true).open(path)
}

/// Truncate (or create) a file with 0o600 permissions, dropping the handle
/// immediately. Used to reset the daemon log at the start of a session
/// without disturbing the append-mode handle passed to the child process.
#[cfg(unix)]
fn truncate_secure(path: &Path) -> std::io::Result<()> {
    let _ = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(FILE_MODE)
        .open(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(FILE_MODE))?;
    Ok(())
}

#[cfg(not(unix))]
fn truncate_secure(path: &Path) -> std::io::Result<()> {
    let _ = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    Ok(())
}

#[cfg(unix)]
fn open_secure_lock(path: &Path) -> std::io::Result<fs::File> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(FILE_MODE)
        .open(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(FILE_MODE))?;
    Ok(file)
}

#[cfg(not(unix))]
fn open_secure_lock(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
}

/// Write a file atomically-ish with 0o600 permissions.
#[cfg(unix)]
fn write_secure(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(FILE_MODE)
        .open(path)?;
    file.write_all(contents)?;
    fs::set_permissions(path, fs::Permissions::from_mode(FILE_MODE))?;
    Ok(())
}

#[cfg(not(unix))]
fn write_secure(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    fs::write(path, contents)
}

#[derive(Debug)]
pub(crate) struct DaemonState {
    instance: String,
    processes: BTreeMap<String, ProcessRuntime>,
    controllers: BTreeMap<String, watch::Sender<bool>>,
    shutdown_requested: bool,
    exit_mode: ExitMode,
    /// CLI-level override for shutdown timeout (from `down --timeout`).
    shutdown_timeout_override: Option<u64>,
    /// Original daemon-launch arguments kept so the `Reload` IPC handler can
    /// re-read config from the same paths the daemon was launched with.
    cwd: std::path::PathBuf,
    config_files: Vec<std::path::PathBuf>,
    env_files: Vec<std::path::PathBuf>,
    disable_dotenv: bool,
    /// Persistent stop intent, retained until an explicit start or recreate.
    stopping: BTreeSet<String>,
    stop_versions: BTreeMap<String, u64>,
    stop_errors: BTreeMap<String, crate::diagnostic::Diagnostic>,
    pub(crate) force_shutdown: Arc<AtomicBool>,
    pub(crate) logs: Arc<crate::logs::Store>,
}

impl DaemonState {
    /// Broadcast a shutdown signal to every running process controller and
    /// transition any still-Pending processes directly to Stopped (they have
    /// no controller of their own). Does not set `shutdown_requested`.
    fn broadcast_stop(&mut self) {
        let names = self.processes.keys().cloned().collect::<Vec<_>>();
        self.stop_instances(&names);
    }

    fn request_shutdown(&mut self) {
        self.shutdown_requested = true;
        self.broadcast_stop();
    }

    fn stop_instances(&mut self, names: &[String]) {
        for name in names {
            *self.stop_versions.entry(name.clone()).or_default() += 1;
        }
        for name in names {
            if let Some(r) = self.processes.get_mut(name) {
                r.initialization.initialized = false;
            }
        }
        self.stopping.extend(names.iter().cloned());
        self.advance_stops();
    }

    /// Stop dependents first, but only order services included in this stop.
    fn advance_stops(&mut self) {
        for name in &self.stopping {
            let Some(runtime) = self.processes.get(name) else {
                continue;
            };
            let blocked = !self.force_shutdown.load(Ordering::Relaxed)
                && self.stopping.iter().any(|other| {
                    self.processes.get(other).is_some_and(|r| {
                        r.spec.depends_on.contains_key(&runtime.spec.base_name)
                            && (!r.status.is_terminal() || self.controllers.contains_key(other))
                    })
                });
            if blocked {
                continue;
            }
            if let Some(tx) = self.controllers.get(name) {
                tx.send_replace(true);
            } else if let Some(runtime) = self.processes.get_mut(name)
                && matches!(runtime.status, ProcessStatus::Pending)
            {
                runtime.status = ProcessStatus::Stopped;
            }
        }
    }
}

/// Poll the shared state until every instance in `names` has reached a
/// terminal status and released its controller. Cleanup errors prevent
/// callers from replacing a generation whose descendants may still exist.
async fn wait_for_terminal(state: &SharedState, names: &[String]) -> Result<()> {
    loop {
        {
            let guard = state.lock().await;
            if names.iter().all(|name| {
                !guard.controllers.contains_key(name)
                    && guard
                        .processes
                        .get(name)
                        .is_none_or(|r| r.status.is_terminal())
            }) {
                for name in names {
                    if let Some(error) = guard.stop_errors.get(name) {
                        return Err(error.clone().into());
                    }
                }
                return Ok(());
            }
        }
        sleep(Duration::from_millis(50)).await;
    }
}

pub(crate) type SharedState = Arc<Mutex<DaemonState>>;

/// Resolve `handle` to the current name, take the state mutex, and run `f`
/// against the matching [`ProcessRuntime`] if one exists. Returns the closure's
/// result, or `None` if the runtime entry is gone (e.g. after a rename).
///
/// This is a thin wrapper over the lock→resolve→`get_mut` pattern repeated
/// throughout the daemon; it exists purely to cut down on ceremony at call
/// sites. Behaviour matches the hand-written form exactly.
pub(crate) async fn with_process_mut<F, R>(
    state: &SharedState,
    handle: &crate::model::NameHandle,
    f: F,
) -> Option<R>
where
    F: FnOnce(&mut ProcessRuntime) -> R,
{
    let mut guard = state.lock().await;
    let name = crate::model::read_name(handle);
    guard
        .processes
        .get_mut(&name)
        .filter(|r| Arc::ptr_eq(&r.name_handle, handle))
        .map(f)
}

/// Read-only counterpart to [`with_process_mut`]: resolves the name, takes the
/// lock for reading, and runs `f` against `&ProcessRuntime`. Returns `None` if
/// the entry is gone.
pub(crate) async fn with_process<F, R>(
    state: &SharedState,
    handle: &crate::model::NameHandle,
    f: F,
) -> Option<R>
where
    F: FnOnce(&ProcessRuntime) -> R,
{
    let guard = state.lock().await;
    let name = crate::model::read_name(handle);
    guard
        .processes
        .get(&name)
        .filter(|r| Arc::ptr_eq(&r.name_handle, handle))
        .map(f)
}

/// Acquire an exclusive, non-blocking advisory lock for this daemon instance.
///
/// Returns the open lock file handle — the caller must keep it alive for the
/// daemon's entire lifetime. The lock is automatically released when the
/// file descriptor is closed (including on crash).
#[cfg(unix)]
fn acquire_instance_lock(paths: &RuntimePaths) -> Result<fs::File> {
    let lock_file = open_secure_lock(&paths.lock)
        .with_context(|| format!("failed to open lock file at {}", paths.lock.display()))?;

    let ret = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if ret != 0 {
        anyhow::bail!(
            "another daemon is already running for this project (lock held on {})",
            paths.lock.display()
        );
    }
    Ok(lock_file)
}

#[cfg(not(unix))]
fn acquire_instance_lock(paths: &RuntimePaths) -> Result<fs::File> {
    // Advisory locking is Unix-only; on other platforms we skip it.
    // The socket bind below still provides some protection against duplicates.
    open_secure_lock(&paths.lock)
        .with_context(|| format!("failed to open lock file at {}", paths.lock.display()))
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_daemon_process(
    cwd: &Path,
    config_files: &[std::path::PathBuf],
    instance: &str,
    paths: &RuntimePaths,
    env_files: &[std::path::PathBuf],
    disable_dotenv: bool,
    processes: &[String],
    no_deps: bool,
    no_start: bool,
    parent_pid: Option<u32>,
) -> Result<()> {
    let exe = env::current_exe().context("failed to locate current executable")?;
    if let Some(parent) = paths.daemon_log.parent() {
        create_dir_secure(parent)?;
    }

    // Truncate any leftover log from a previous session so `decompose logs`
    // only shows output from this run. We open+drop a truncating handle here
    // rather than switching `open_secure_append` to truncate mode, because the
    // handle below is passed to the child as its stdout/stderr and must stay
    // in append mode (two `Stdio::from` clones sharing the same file).
    truncate_secure(&paths.daemon_log).with_context(|| {
        format!(
            "failed to truncate daemon log at {}",
            paths.daemon_log.display()
        )
    })?;

    let mut log_file = open_secure_append(&paths.daemon_log).with_context(|| {
        format!(
            "failed to open daemon log at {}",
            paths.daemon_log.display()
        )
    })?;
    writeln!(
        log_file,
        "\n--- daemon started at {} ---",
        humantime::format_rfc3339_seconds(std::time::SystemTime::now())
    )
    .ok();
    let log_err = log_file.try_clone()?;

    let mut cmd = std::process::Command::new(exe);
    cmd.arg("daemon").arg("--cwd").arg(cwd);

    for cf in config_files {
        cmd.arg("--config-file").arg(cf);
    }

    cmd.arg("--instance").arg(instance);

    for ef in env_files {
        cmd.arg("--env-file").arg(ef);
    }

    if disable_dotenv {
        cmd.arg("--disable-dotenv");
    }

    for proc_name in processes {
        cmd.arg("--process").arg(proc_name);
    }

    if no_start {
        cmd.arg("--no-start");
    }
    if no_deps {
        cmd.arg("--no-deps");
    }

    if let Some(pid) = parent_pid {
        cmd.arg("--parent-pid").arg(pid.to_string());
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A daemon must never receive terminal signals intended for its client.
        // SAFETY: setsid is async-signal-safe and touches no Rust state.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let _child = cmd.spawn().context("failed to spawn daemon process")?;
    Ok(())
}

pub async fn run_daemon(args: DaemonArgs) -> Result<()> {
    let mut signals = crate::shutdown::Signals::new()?;
    env::set_current_dir(&args.cwd).with_context(|| {
        format!(
            "failed to change cwd to {}",
            args.cwd.as_os_str().to_string_lossy()
        )
    })?;

    let paths = runtime_paths_for(&args.instance)?;
    if let Some(parent) = paths.socket.parent() {
        create_dir_secure(parent)?;
    }
    if let Some(parent) = paths.pid.parent() {
        create_dir_secure(parent)?;
    }

    // Acquire an exclusive advisory lock to prevent duplicate daemons.
    // The lock file descriptor must be held for the lifetime of the daemon;
    // it is automatically released when the process exits (even on crash).
    let _lock_file = acquire_instance_lock(&paths)?;

    // Now that we hold the lock, it's safe to clean up a stale socket from
    // a previously crashed daemon.
    if paths.socket.exists() {
        let _ = fs::remove_file(&paths.socket);
    }

    let loaded = load_project(&args.config_files, &args.env_files, args.disable_dotenv)?;
    let config = loaded.config;
    let dotenv = loaded.dotenv;

    // Determine which services were selected for launch. Non-selected ones
    // stay in the daemon state as NotStarted so they can be addressed later
    // by `start` or incremental `up`.
    let selected: Option<std::collections::HashSet<String>> = if !args.processes.is_empty() {
        Some(collect_process_subset(
            &config,
            &args.processes,
            !args.no_deps,
        )?)
    } else {
        None
    };

    let exit_mode = config.exit_mode;
    let mut process_map = build_process_instances(&config, &args.cwd, &dotenv);
    crate::config::validate_resolved_hooks(&process_map)?;

    if args.no_start {
        for runtime in process_map.values_mut() {
            if matches!(runtime.status, ProcessStatus::Pending) {
                runtime.status = ProcessStatus::NotStarted;
            }
        }
    }

    // Mark non-selected services as NotStarted instead of Pending so the
    // supervisor won't auto-launch them.
    if let Some(ref selected) = selected {
        for (name, runtime) in process_map.iter_mut() {
            if !selected.contains(&runtime.spec.base_name)
                && !selected.contains(name)
                && matches!(runtime.status, ProcessStatus::Pending)
            {
                runtime.status = ProcessStatus::NotStarted;
            }
        }
    }

    let _ = fs::remove_file(paths.pid.with_extension("shutdown.json"));
    write_secure(&paths.pid, std::process::id().to_string().as_bytes()).with_context(|| {
        format!(
            "failed to write pid file to {}",
            paths.pid.as_path().display()
        )
    })?;

    let socket_name = to_socket_name(&paths.socket)?;
    let listener = ListenerOptions::new()
        .name(socket_name)
        .create_tokio()
        .context("failed to create local socket listener")?;

    // Tighten the newly-created socket's file mode. The `interprocess` crate
    // binds the socket with the current umask, which could leave it world-
    // readable or world-writable. We want owner-only access on local sockets.
    #[cfg(unix)]
    if paths.socket.exists() {
        let _ = fs::set_permissions(&paths.socket, fs::Permissions::from_mode(FILE_MODE));
    }

    let state = Arc::new(Mutex::new(DaemonState {
        instance: args.instance.clone(),
        processes: process_map,
        controllers: BTreeMap::new(),
        shutdown_requested: false,
        exit_mode,
        shutdown_timeout_override: None,
        cwd: args.cwd.clone(),
        config_files: args.config_files.clone(),
        env_files: args.env_files.clone(),
        disable_dotenv: args.disable_dotenv,
        stopping: BTreeSet::new(),
        stop_versions: BTreeMap::new(),
        stop_errors: BTreeMap::new(),
        force_shutdown: Arc::new(AtomicBool::new(false)),
        logs: Arc::new(crate::logs::Store::new(&paths.daemon_log)?),
    }));

    let (stop_tx, mut stop_rx) = watch::channel(false);
    tokio::spawn(supervisor_loop(state.clone(), stop_tx));

    // Orphan watchdog: when the launching process goes away without calling
    // `down`, auto-exit after a grace period of no IPC activity. Inert when
    // no parent PID was passed (i.e. `up -d`, where the daemon is intended
    // to survive its caller).
    if let Some(parent_pid) = args.parent_pid {
        tokio::spawn(orphan_watchdog(state.clone(), parent_pid));
    }

    loop {
        tokio::select! {
            changed = stop_rx.changed() => {
                if changed.is_ok() && *stop_rx.borrow() {
                    break;
                }
            }
            _ = signals.recv() => {
                let mut guard = state.lock().await;
                if guard.shutdown_requested {
                    guard.force_shutdown.store(true, Ordering::Relaxed);
                }
                guard.request_shutdown();
            }
            incoming = listener.accept() => {
                match incoming {
                    Ok(stream) => {
                        let state = state.clone();
                        tokio::spawn(async move {
                            let _ = handle_client(stream, state).await;
                        });
                    }
                    Err(e) => {
                        // Accept errors are almost always transient (e.g.
                        // ECONNABORTED when a client hangs up between the
                        // kernel accepting the connection and us reading it,
                        // or EMFILE if we're briefly out of file descriptors).
                        // We distinguish "fatal" cases — principally EBADF,
                        // which would indicate the listening socket has been
                        // closed out from under us — and shut the daemon
                        // down. Everything else we log and retry after a
                        // short backoff.
                        #[cfg(unix)]
                        let is_fatal = matches!(e.raw_os_error(), Some(libc::EBADF) | Some(libc::ENOTSOCK) | Some(libc::EINVAL));
                        #[cfg(not(unix))]
                        let is_fatal = false;

                        if is_fatal {
                            eprintln!("socket accept failed fatally, shutting down: {e}");
                            // Trigger a graceful shutdown — supervisor will
                            // stop processes and break the outer loop.
                            let mut guard = state.lock().await;
                            guard.request_shutdown();
                            drop(guard);
                            sleep(Duration::from_millis(50)).await;
                        } else {
                            eprintln!("socket accept error (transient): {e}");
                            sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }
        }
    }

    let failures = {
        let guard = state.lock().await;
        let mut errors = guard.stop_errors.values().cloned().collect::<Vec<_>>();
        errors.extend(guard.processes.values().filter_map(|r| {
            r.initialization.failure().map(|e| {
                crate::diagnostic::Diagnostic::error("hook_failed", format!("{}: {e}", r.spec.name))
            })
        }));
        errors
    };
    let receipt = crate::shutdown::Receipt {
        pid: std::process::id(),
        errors: failures.iter().map(ToString::to_string).collect(),
        failures,
    };
    write_secure(
        &paths.pid.with_extension("shutdown.json"),
        &serde_json::to_vec(&receipt)?,
    )?;
    let _ = fs::remove_file(&paths.socket);
    let _ = fs::remove_file(&paths.pid);
    let _ = fs::remove_file(&paths.lock);
    if !receipt.errors.is_empty() {
        return Err(crate::diagnostic::Diagnostic::failures(
            "shutdown_failed",
            "shutdown cleanup failed",
            receipt.failures,
        )
        .into());
    }
    Ok(())
}

async fn supervisor_loop(state: SharedState, stop_tx: watch::Sender<bool>) {
    loop {
        let mut launchable = Vec::new();
        let mut request_shutdown = false;

        {
            let mut guard = state.lock().await;

            guard.advance_stops();
            let now = Instant::now();
            let reset_window = crate::tuning::restart_reset_after();
            for runtime in guard.processes.values_mut() {
                runtime.track_stability(now, reset_window);
            }
            if !guard.shutdown_requested {
                let triggered = match guard.exit_mode {
                    ExitMode::WaitAll => false,
                    ExitMode::ExitOnFailure => guard.processes.values().any(|p| {
                        matches!(p.status, ProcessStatus::Exited { code } if code != 0)
                            || matches!(p.status, ProcessStatus::FailedToStart { .. })
                            || p.initialization.state == crate::model::InitializationState::Failed
                    }),
                    ExitMode::ExitOnEnd => guard
                        .processes
                        .values()
                        .any(|p| matches!(p.status, ProcessStatus::Exited { .. })),
                };
                if triggered {
                    guard.request_shutdown();
                    request_shutdown = true;
                } else {
                    {
                        let by_base = index_processes_by_base(&guard.processes);
                        for (name, proc_runtime) in &guard.processes {
                            if !matches!(proc_runtime.status, ProcessStatus::Pending) {
                                continue;
                            }
                            if proc_runtime.spec.disabled {
                                continue;
                            }
                            if dependencies_met_with_index(proc_runtime, &by_base) {
                                launchable.push(name.clone());
                            }
                        }
                    }

                    if guard.shutdown_requested {
                        request_shutdown = true;
                        guard.broadcast_stop();
                    }
                }
            } else {
                request_shutdown = true;
                guard.broadcast_stop();
            }
        }

        for name in launchable {
            start_process(name, state.clone()).await;
        }

        let done = {
            let guard = state.lock().await;
            request_shutdown
                && guard.controllers.is_empty()
                && guard
                    .processes
                    .values()
                    .all(|runtime| runtime.status.is_terminal())
        };

        if done {
            let _ = stop_tx.send(true);
            break;
        }

        sleep(crate::tuning::supervisor_tick()).await;
    }
}

/// Return `true` if the given PID is still alive (or we can't tell).
/// On Unix, uses `kill(pid, 0)`: returns `Ok` if the process exists or we
/// lack permission to signal it (still alive), and `ESRCH` if the PID is
/// unused. PID 0 and 1 are treated as "alive" (PID 1 is init/launchd, which
/// `getppid()` returns on macOS after the real parent exits — we detect
/// orphan state via the caller-supplied PID, not `getppid`).
#[cfg(unix)]
pub(crate) fn parent_alive(pid: u32) -> bool {
    if pid == 0 {
        return true;
    }
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    match kill(Pid::from_raw(pid as i32), None) {
        Ok(()) => true,
        Err(Errno::ESRCH) => false,
        // EPERM means the process exists but we can't signal it.
        Err(_) => true,
    }
}

#[cfg(not(unix))]
pub(crate) fn parent_alive(_pid: u32) -> bool {
    // Best-effort: on non-Unix platforms we skip the check entirely.
    true
}

/// Stop an owned environment after its launching client disappears. Read-only
/// IPC traffic never transfers ownership or postpones cleanup.
async fn orphan_watchdog(state: SharedState, parent_pid: u32) {
    let mut gone_since = None;
    loop {
        sleep(crate::tuning::orphan_check_interval()).await;
        let mut guard = state.lock().await;
        if guard.shutdown_requested {
            return;
        }
        if parent_alive(parent_pid) {
            gone_since = None;
        } else if gone_since.get_or_insert_with(Instant::now).elapsed()
            >= crate::tuning::orphan_timeout()
        {
            eprintln!("daemon: owner pid {parent_pid} exited; initiating shutdown");
            guard.request_shutdown();
            return;
        }
    }
}

/// Bucket the live process map by `base_name` so dependency resolution can
/// look up all replicas of a service in O(1) instead of rescanning the map
/// per dependency edge. The returned map borrows from `processes`, so it
/// lives only as long as the caller holds the daemon-state guard.
pub(crate) fn index_processes_by_base(
    processes: &BTreeMap<String, ProcessRuntime>,
) -> BTreeMap<&str, Vec<&ProcessRuntime>> {
    let mut by_base: BTreeMap<&str, Vec<&ProcessRuntime>> = BTreeMap::new();
    for runtime in processes.values() {
        by_base
            .entry(runtime.spec.base_name.as_str())
            .or_default()
            .push(runtime);
    }
    by_base
}

pub(crate) fn dependencies_met_with_index(
    candidate: &ProcessRuntime,
    by_base: &BTreeMap<&str, Vec<&ProcessRuntime>>,
) -> bool {
    for (dep_base, cond) in &candidate.spec.depends_on {
        let Some(dep_instances) = by_base.get(dep_base.as_str()) else {
            return false;
        };
        if dep_instances.is_empty() {
            return false;
        }

        let satisfied = match cond {
            DependencyCondition::ProcessStarted => dep_instances.iter().all(|p| p.started_once),
            // `process_healthy` gates on readiness (the readiness probe's
            // pass/fail state). Liveness intentionally does not participate:
            // a process with no readiness probe configured can never satisfy
            // this condition — use `process_started` or `process_log_ready`
            // when that's the desired semantics. See model.rs for the
            // `ready`/`alive` split.
            DependencyCondition::ProcessHealthy => dep_instances.iter().all(|p| p.ready),
            DependencyCondition::ProcessInitialized => dep_instances.iter().all(|p| {
                matches!(p.status, ProcessStatus::Running { .. }) && p.initialization.initialized
            }),
            DependencyCondition::ProcessLogReady => dep_instances.iter().all(|p| p.log_ready),
            DependencyCondition::ProcessCompleted => dep_instances.iter().all(|p| {
                matches!(
                    p.status,
                    ProcessStatus::Exited { .. } | ProcessStatus::Stopped
                )
            }),
            DependencyCondition::ProcessCompletedSuccessfully => dep_instances
                .iter()
                .all(|p| matches!(p.status, ProcessStatus::Exited { code: 0 })),
        };

        if !satisfied {
            return false;
        }
    }

    true
}

#[cfg(test)]
pub(crate) fn dependencies_met(
    candidate: &ProcessRuntime,
    snapshot: &BTreeMap<String, ProcessRuntime>,
) -> bool {
    let by_base = index_processes_by_base(snapshot);
    dependencies_met_with_index(candidate, &by_base)
}

async fn start_process(name: String, state: SharedState) {
    // Pull the spec and the name handle for a pending process. Non-pending
    // (or missing) entries are silent no-ops — callers may fire
    // start_process opportunistically.
    let (kill_tx, kill_rx) = watch::channel(false);
    let (spec, name_handle) = {
        let mut guard = state.lock().await;
        if guard.shutdown_requested || guard.stopping.contains(&name) {
            return;
        }
        let Some(runtime) = guard.processes.get_mut(&name) else {
            return;
        };
        if !matches!(runtime.status, ProcessStatus::Pending) {
            return;
        }
        runtime.status = ProcessStatus::Initializing;
        let pair = (runtime.spec.clone(), runtime.name_handle.clone());
        guard.controllers.insert(name.clone(), kill_tx);
        pair
    };

    tokio::spawn(async move {
        let mut kill_rx = kill_rx;
        if !prepare_attempt(&name_handle, &spec, &state, &mut kill_rx).await {
            state
                .lock()
                .await
                .controllers
                .remove(&crate::model::read_name(&name_handle));
            return;
        }
        let Some(mut child) =
            spawn_process_child(&name_handle, &spec, &state, SpawnContext::Initial).await
        else {
            state
                .lock()
                .await
                .controllers
                .remove(&crate::model::read_name(&name_handle));
            return;
        };
        let pid = child.id().unwrap_or(0);
        publish_running(&state, &name_handle, &spec, pid).await;
        let pattern = spec.ready_log_line.as_deref().map(compile_ready_pattern);
        let output_tasks =
            attach_output_readers(&mut child, &name_handle, &spec, pattern, state.clone()).await;
        process_lifecycle(name_handle, spec, child, output_tasks, kill_rx, state).await;
    });
}

async fn publish_running(
    state: &SharedState,
    handle: &crate::model::NameHandle,
    spec: &crate::model::ProcessInstanceSpec,
    pid: u32,
) {
    let mut guard = state.lock().await;
    let name = crate::model::read_name(handle);
    let stopping = guard.shutdown_requested
        || guard.stopping.contains(&name)
        || guard.controllers.get(&name).is_some_and(|c| *c.borrow());
    if let Some(r) = guard.processes.get_mut(&name) {
        r.status = ProcessStatus::Running { pid };
        r.started_once = true;
        r.log_ready = false;
        r.ready = false;
        r.alive = true;
        r.stable_since = None;
        if spec.post_start.is_empty() && !stopping {
            r.initialization.state = crate::model::InitializationState::Succeeded;
            r.initialization.initialized = true;
            r.initialization.phase = None;
            r.initialization.hook = None;
        }
    }
    drop(guard);
    write_process_event(
        state,
        handle,
        &format!("started (pid {pid})"),
        crate::output_model::Lifecycle::ProcessStarted { pid },
    )
    .await;
}

pub(crate) async fn initialization_failed(state: &SharedState) {
    let mut guard = state.lock().await;
    if guard.exit_mode == ExitMode::ExitOnFailure {
        guard.request_shutdown();
    }
}

pub(crate) async fn record_hook_cleanup_error(
    state: &SharedState,
    handle: &crate::model::NameHandle,
    error: String,
) {
    let mut guard = state.lock().await;
    guard.stop_errors.insert(
        crate::model::read_name(handle),
        crate::diagnostic::Diagnostic::error("shutdown_failed", error),
    );
}

async fn prepare_attempt(
    handle: &crate::model::NameHandle,
    spec: &crate::model::ProcessInstanceSpec,
    state: &SharedState,
    cancel: &mut watch::Receiver<bool>,
) -> bool {
    crate::hooks::begin(state, handle, spec).await;
    let ok = crate::hooks::run_phase(state, handle, spec, "pre_start", cancel.clone()).await;
    let mut guard = state.lock().await;
    let name = crate::model::read_name(handle);
    let stopped = *cancel.borrow() || guard.shutdown_requested || guard.stopping.contains(&name);
    if let Some(r) = guard.processes.get_mut(&name) {
        if stopped {
            r.status = ProcessStatus::Stopped;
            r.initialization.initialized = false;
            if r.initialization.state == crate::model::InitializationState::Running {
                r.initialization.state = crate::model::InitializationState::Cancelled;
            }
        } else if !ok {
            r.status = ProcessStatus::FailedToStart {
                reason: r
                    .initialization
                    .failure()
                    .unwrap_or_else(|| "initialization cancelled".into()),
            };
        }
    }
    ok && !stopped
}

/// Identifies whether we're doing the initial spawn or a restart attempt,
/// for shaping the error-context messages emitted on spawn failure.
#[derive(Clone, Copy)]
enum SpawnContext {
    Initial,
    Restart,
}

impl SpawnContext {
    fn build_label(self) -> &'static str {
        match self {
            SpawnContext::Initial => "failed to build shell command",
            SpawnContext::Restart => "failed to build shell command on restart",
        }
    }

    fn spawn_label(self) -> &'static str {
        match self {
            SpawnContext::Initial => "failed to spawn process",
            SpawnContext::Restart => "failed to spawn process on restart",
        }
    }
}

/// Build a shell command from `spec`, apply the common stdio/env setup, and
/// spawn the child. On failure, log the error, transition the process to
/// `FailedToStart`, and return `None`. The `ctx` parameter only affects the
/// phrasing of error messages (initial spawn vs. restart).
async fn spawn_process_child(
    name_handle: &crate::model::NameHandle,
    spec: &crate::model::ProcessInstanceSpec,
    state: &SharedState,
    ctx: SpawnContext,
) -> Option<tokio::process::Child> {
    let name = crate::model::read_name(name_handle);
    let mut cmd = match build_shell_command(&spec.command)
        .with_context(|| format!("[{name}] {} for {:?}", ctx.build_label(), spec.command))
    {
        Ok(c) => c,
        Err(e) => {
            mark_failed_to_start(name_handle, state, &e).await;
            return None;
        }
    };
    cmd.current_dir(&spec.working_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .envs(&spec.environment);
    // Put each service in its own process group so that a signal sent to
    // the pgid reaches any backgrounded grandchildren too (the shell
    // forks them out, e.g. `foo & bar`). Without this, `down` only stops
    // the immediate child and leaks grandchildren.
    #[cfg(unix)]
    cmd.process_group(0);

    // Serialize the spawn with stop intent. No await occurs while the state
    // lock is held, so a cancelled pre-start cannot acquire a main PID later.
    let mut guard = state.lock().await;
    let current = crate::model::read_name(name_handle);
    if guard.shutdown_requested
        || guard.stopping.contains(&current)
        || guard.controllers.get(&current).is_some_and(|c| *c.borrow())
    {
        if let Some(r) = guard.processes.get_mut(&current) {
            r.status = ProcessStatus::Stopped;
        }
        return None;
    }
    let spawned = cmd.spawn();
    drop(guard);
    match spawned.with_context(|| {
        format!(
            "[{name}] {} (command={:?}, cwd={})",
            ctx.spawn_label(),
            spec.command,
            spec.working_dir.display()
        )
    }) {
        Ok(child) => Some(child),
        Err(e) => {
            mark_failed_to_start(name_handle, state, &e).await;
            None
        }
    }
}

/// Log the (already-contextualised) spawn error and transition the process
/// to `FailedToStart`. Does not remove the controller — the caller decides
/// what cleanup is appropriate for its phase.
async fn mark_failed_to_start(
    name_handle: &crate::model::NameHandle,
    state: &SharedState,
    err: &anyhow::Error,
) {
    write_process_event(
        state,
        name_handle,
        &format!("{err:#}"),
        crate::output_model::Lifecycle::Diagnostic {
            diagnostic: Box::new(crate::diagnostic::Diagnostic::from_error(err)),
        },
    )
    .await;
    with_process_mut(state, name_handle, |runtime| {
        let mut diagnostic = crate::diagnostic::Diagnostic::from_error(err);
        diagnostic.code = "process_spawn_failed".into();
        diagnostic.context = Some(crate::diagnostic::DiagnosticContext {
            operation: Some("start".into()),
            service: Some(runtime.spec.base_name.clone()),
            process: Some(runtime.spec.name.clone()),
            command: Some(runtime.spec.command.clone()),
            working_dir: Some(runtime.spec.working_dir.clone()),
            ..Default::default()
        });
        runtime.failure = Some(diagnostic);
        runtime.status = ProcessStatus::FailedToStart {
            reason: format!("{err:#}"),
        };
    })
    .await;
}

/// Spawn readiness and liveness probe tasks if configured on the spec.
fn spawn_health_probes(
    name_handle: &crate::model::NameHandle,
    spec: &crate::model::ProcessInstanceSpec,
    state: &SharedState,
    cancel: &watch::Receiver<bool>,
) -> Vec<tokio::task::JoinHandle<Result<()>>> {
    use crate::health_probes::{ProbeKind, run_probe};
    [
        (spec.readiness_probe.as_ref(), ProbeKind::Readiness),
        (spec.liveness_probe.as_ref(), ProbeKind::Liveness),
    ]
    .into_iter()
    .filter_map(|(probe, kind)| {
        probe.map(|probe| {
            tokio::spawn(run_probe(
                kind,
                name_handle.clone(),
                probe.clone(),
                state.clone(),
                spec.working_dir.clone(),
                spec.environment.clone(),
                cancel.clone(),
            ))
        })
    })
    .collect()
}

/// How a child process ended, carrying enough information to render a
/// human-readable restart separator. `Code` is the normal-exit path;
/// `Signal` is a Unix signal (or `-1` exit code when the platform didn't
/// provide one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitReason {
    Code(i32),
    Signal(i32),
}

impl ExitReason {
    fn describe(self) -> String {
        match self {
            ExitReason::Code(code) => format!("exit code {code}"),
            ExitReason::Signal(sig) => {
                let name = signal_name(sig);
                match name {
                    Some(n) => format!("signal {n}"),
                    None => format!("signal {sig}"),
                }
            }
        }
    }
}

/// Return the canonical `SIG*` name for a signal number, or `None` if
/// `nix` doesn't know about it. Keeps the restart separator readable
/// without requiring a full libc signal table.
fn signal_name(sig: i32) -> Option<&'static str> {
    use nix::sys::signal::Signal;
    Signal::try_from(sig).ok().map(|s| s.as_str())
}

/// Wait for either a kill signal or the child to exit, returning the
/// resulting terminal [`ProcessStatus`] along with an [`ExitReason`]
/// describing the child's outcome (used for the restart separator).
/// On kill, this also runs the spec-driven shutdown sequence (command,
/// signal, SIGKILL).
async fn wait_for_child_exit(
    name_handle: &crate::model::NameHandle,
    spec: &crate::model::ProcessInstanceSpec,
    child: &mut tokio::process::Child,
    kill_rx: &mut watch::Receiver<bool>,
    state: &SharedState,
) -> (ProcessStatus, Option<ExitReason>) {
    let (probe_stop, probe_rx) = watch::channel(false);
    let probes = spawn_health_probes(name_handle, spec, state, &probe_rx);
    let pgid = child.id().expect("live child has pid");
    let (hook_stop, hook_rx) = watch::channel(false);
    with_process_mut(state, name_handle, |r| {
        r.hook_cancel = Some(hook_stop.clone())
    })
    .await;
    let hooks = crate::hooks::run_phase(state, name_handle, spec, "post_start", hook_rx);
    tokio::pin!(hooks);
    let mut hooks_done = false;
    let outcome = loop {
        tokio::select! {
            biased;
            _ = async { if !*kill_rx.borrow() { let _ = kill_rx.changed().await; } } => break None,
            result = child.wait() => break Some(result),
            ok = &mut hooks, if !hooks_done => {
                hooks_done = true;
                if ok {
                    // Child-exit wins over completion, including short one-shot jobs.
                    match child.try_wait() {
                        Ok(Some(status)) => break Some(Ok(status)),
                        Err(e) => break Some(Err(e)),
                        Ok(None) => {}
                    }
                    let mut guard = state.lock().await;
                    let name = crate::model::read_name(name_handle);
                    let stopping = *kill_rx.borrow() || guard.stopping.contains(&name) || guard.shutdown_requested;
                    if !stopping && let Some(r) = guard.processes.get_mut(&name) {
                        r.initialization.state = crate::model::InitializationState::Succeeded;
                        r.initialization.initialized = true;
                        r.initialization.phase = None;
                        r.initialization.hook = None;
                    }
                }
            }
        }
    };
    with_process_mut(state, name_handle, |r| r.initialization.initialized = false).await;
    hook_stop.send_replace(true);
    if !hooks_done {
        hooks.await;
    }
    crate::hooks::end_incarnation(state, name_handle, outcome.is_some()).await;
    probe_stop.send_replace(true);
    let mut probe_error = None;
    for task in probes {
        match task.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => probe_error = Some(e),
            Err(e) => probe_error = Some(e.into()),
        }
    }
    let (timeout, force) = {
        let guard = state.lock().await;
        (
            guard
                .shutdown_timeout_override
                .unwrap_or(spec.shutdown_timeout_seconds),
            guard.force_shutdown.clone(),
        )
    };
    let cleanup = crate::shutdown::cleanup(
        child,
        pgid,
        spec,
        Duration::from_secs(timeout),
        outcome.is_none(),
        &force,
    )
    .await;
    if let Err(error) = cleanup.and(probe_error.map_or(Ok(()), Err)) {
        let name = crate::model::read_name(name_handle);
        let message = format!("{name}: cleanup failed: {error:#}");
        eprintln!("{message}");
        let mut diagnostic = crate::diagnostic::Diagnostic::from_error(&error);
        diagnostic.code = "shutdown_failed".into();
        state.lock().await.stop_errors.insert(name, diagnostic);
        return (ProcessStatus::FailedToStart { reason: message }, None);
    }
    match outcome {
        None => (ProcessStatus::Stopped, None),
        Some(Ok(status)) => {
            let reason = exit_reason_from_status(&status);
            let code = match reason {
                ExitReason::Code(c) => c,
                ExitReason::Signal(_) => -1,
            };
            (ProcessStatus::Exited { code }, Some(reason))
        }
        Some(Err(e)) => (
            ProcessStatus::FailedToStart {
                reason: format!("wait failed: {e}"),
            },
            None,
        ),
    }
}

/// Map a child `ExitStatus` into an [`ExitReason`], preferring the
/// numeric exit code when available and falling back to the signal
/// number on Unix.
fn exit_reason_from_status(status: &std::process::ExitStatus) -> ExitReason {
    if let Some(code) = status.code() {
        return ExitReason::Code(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return ExitReason::Signal(sig);
        }
    }
    ExitReason::Code(-1)
}

/// Format the human-readable separator between consecutive process runs.
fn format_restart_separator(
    name: &str,
    reason: ExitReason,
    attempt: u32,
    max: Option<u32>,
) -> String {
    let attempt_part = match max {
        Some(m) => format!("attempt {attempt}/{m}"),
        None => format!("attempt {attempt}"),
    };
    format!(
        "[{name}] --- restarted ({reason}, {attempt_part}) ---",
        reason = reason.describe()
    )
}

/// Given the terminal status of the most recent child instance, decide
/// whether to restart and update the shared state accordingly. Returns
/// `true` if the caller should respawn, or `false` if the lifecycle task
/// should exit.
async fn apply_restart_decision(
    name_handle: &crate::model::NameHandle,
    state: &SharedState,
    final_status: ProcessStatus,
) -> bool {
    let mut guard = state.lock().await;
    let name = crate::model::read_name(name_handle);
    let stopping = guard.shutdown_requested || guard.stopping.contains(&name);
    let failed_cleanup = guard.stop_errors.contains_key(&name);
    let Some(runtime) = guard.processes.get_mut(&name) else {
        return false;
    };
    {
        let final_status = if stopping && !failed_cleanup {
            ProcessStatus::Stopped
        } else {
            final_status
        };
        let do_restart = !failed_cleanup
            && match (&final_status, runtime.spec.restart_policy) {
                (ProcessStatus::Stopped, _) => false,
                (_, RestartPolicy::No) => false,
                (ProcessStatus::Exited { code: 0 }, RestartPolicy::OnFailure) => false,
                (_, RestartPolicy::OnFailure) | (_, RestartPolicy::Always) => {
                    match runtime.spec.max_restarts {
                        Some(max) => runtime.restart_count < max,
                        None => true,
                    }
                }
            };
        runtime.stable_since = None;
        if do_restart {
            runtime.status = ProcessStatus::Restarting;
            runtime.restart_count += 1;
            true
        } else {
            runtime.status = final_status;
            false
        }
    }
}

/// Main lifecycle loop for a running process: waits for exit, applies the
/// restart policy, backs off, and re-spawns. Runs as its own task; exits
/// when the process reaches a non-restarting terminal state.
async fn process_lifecycle(
    name_handle: crate::model::NameHandle,
    mut spec: crate::model::ProcessInstanceSpec,
    mut child: tokio::process::Child,
    mut output_tasks: Vec<tokio::task::JoinHandle<()>>,
    mut kill_rx: watch::Receiver<bool>,
    state: SharedState,
) {
    loop {
        let (final_status, exit_reason) =
            wait_for_child_exit(&name_handle, &spec, &mut child, &mut kill_rx, &state).await;

        // Descendant cleanup has closed the pipes; drain their final output
        // before restarting or marking the controller complete.
        for task in output_tasks.drain(..) {
            let _ = task.await;
        }

        let exit_code = match &final_status {
            ProcessStatus::Exited { code } => Some(*code),
            _ => None,
        };
        write_process_event(
            &state,
            &name_handle,
            &final_status.to_human(),
            crate::output_model::Lifecycle::ProcessExited { exit_code },
        )
        .await;
        let should_restart = apply_restart_decision(&name_handle, &state, final_status).await;
        if !should_restart {
            let mut guard = state.lock().await;
            let name = crate::model::read_name(&name_handle);
            guard.controllers.remove(&name);
            break;
        }

        // Persist the restart separator as a lifecycle event in this
        // replica's log, after draining the previous run's output.
        if let Some(reason) = exit_reason {
            let (attempt, max) = with_process(&state, &name_handle, |r| {
                (r.restart_count, r.spec.max_restarts)
            })
            .await
            .unwrap_or((0, None));
            let name = crate::model::read_name(&name_handle);
            let line = format_restart_separator(&name, reason, attempt, max);
            let message = line.strip_prefix(&format!("[{name}] ")).unwrap_or(&line);
            write_process_event(
                &state,
                &name_handle,
                message,
                crate::output_model::Lifecycle::ProcessRestartRequested {
                    attempt,
                    limit: max,
                },
            )
            .await;
        }

        // Backoff delay. Look up the current spec under the lock, since a
        // reload could have swapped it out while we were waiting.
        let backoff = with_process(&state, &name_handle, |r| r.spec.backoff_seconds)
            .await
            .unwrap_or(1);
        tokio::select! {
            biased;
            _ = async { if !*kill_rx.borrow() { let _ = kill_rx.changed().await; } } => {
                let mut guard = state.lock().await;
                let name = crate::model::read_name(&name_handle);
                if let Some(runtime) = guard.processes.get_mut(&name) { runtime.status = ProcessStatus::Stopped; }
                guard.controllers.remove(&name);
                break;
            }
            _ = sleep(Duration::from_secs(backoff)) => {}
        }
        {
            let mut guard = state.lock().await;
            let name = crate::model::read_name(&name_handle);
            if guard.shutdown_requested || guard.stopping.contains(&name) {
                if let Some(runtime) = guard.processes.get_mut(&name) {
                    runtime.status = ProcessStatus::Stopped;
                }
                guard.controllers.remove(&name);
                break;
            }
        }

        // Pick up any new spec the reload may have installed.
        let next_spec = with_process(&state, &name_handle, |r| r.spec.clone()).await;
        let Some(next_spec) = next_spec else { break };
        spec = next_spec;
        if !prepare_attempt(&name_handle, &spec, &state, &mut kill_rx).await {
            state
                .lock()
                .await
                .controllers
                .remove(&crate::model::read_name(&name_handle));
            break;
        }

        let Some(new_child) =
            spawn_process_child(&name_handle, &spec, &state, SpawnContext::Restart).await
        else {
            let mut guard = state.lock().await;
            let name = crate::model::read_name(&name_handle);
            guard.controllers.remove(&name);
            break;
        };
        child = new_child;
        let pid = child.id().unwrap_or(0);
        publish_running(&state, &name_handle, &spec, pid).await;

        let ready_pattern: Option<Regex> =
            spec.ready_log_line.as_deref().map(compile_ready_pattern);
        output_tasks = attach_output_readers(
            &mut child,
            &name_handle,
            &spec,
            ready_pattern,
            state.clone(),
        )
        .await;
    }
}

/// Persist process events alongside output so service filtering keeps them.
async fn write_process_event(
    state: &SharedState,
    handle: &crate::model::NameHandle,
    message: &str,
    event: crate::output_model::Lifecycle,
) {
    let (logs, identity) = {
        let guard = state.lock().await;
        let name = crate::model::read_name(handle);
        (
            guard.logs.clone(),
            guard
                .processes
                .get(&name)
                .map(|r| (r.spec.base_name.clone(), r.spec.replica)),
        )
    };
    if let Some((base, replica)) = identity {
        let name = crate::model::read_name(handle);
        let message = message.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            logs.writer(&base, replica)?
                .lock()
                .unwrap()
                .write_event(&name, &message, None, event)
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            eprintln!("failed to write service log event: {result:?}");
        }
    }
}

/// Each replica owns a writer shared only by its stdout/stderr readers.
async fn attach_output_readers(
    child: &mut tokio::process::Child,
    name_handle: &crate::model::NameHandle,
    spec: &crate::model::ProcessInstanceSpec,
    ready_pattern: Option<Regex>,
    state: SharedState,
) -> Vec<tokio::task::JoinHandle<()>> {
    let logs = state.lock().await.logs.clone();
    let writer = match logs.writer(&spec.base_name, spec.replica) {
        Ok(writer) => Some(writer),
        Err(error) => {
            eprintln!("cannot open log for {}: {error}", spec.name);
            None
        }
    };
    let flag = Arc::new(AtomicBool::new(false));
    let streams: Vec<(&str, std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>)> = child
        .stdout
        .take()
        .map(|s| {
            (
                "stdout",
                Box::pin(s) as std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
            )
        })
        .into_iter()
        .chain(child.stderr.take().map(|s| {
            (
                "stderr",
                Box::pin(s) as std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
            )
        }))
        .collect();
    streams
        .into_iter()
        .map(|(stream, pipe)| {
            let writer = writer.clone();
            let handle = name_handle.clone();
            let pattern = ready_pattern.clone();
            let flag = flag.clone();
            let state = state.clone();
            tokio::spawn(async move {
                let mut chunks = crate::logs::Chunks::new(BufReader::new(pipe));
                let mut reported_error = false;
                loop {
                    let (line, partial) = match chunks.next().await {
                        Ok(Some(chunk)) => chunk,
                        Ok(None) => break,
                        Err(error) => {
                            eprintln!("failed reading {stream}: {error}");
                            break;
                        }
                    };
                    if let Some(ref re) = pattern
                        && !flag.load(Ordering::Relaxed)
                        && re.is_match(&line)
                    {
                        flag.store(true, Ordering::Relaxed);
                        with_process_mut(&state, &handle, |r| r.log_ready = true).await;
                    }
                    if let Some(writer) = writer.clone() {
                        let name = crate::model::read_name(&handle);
                        let result = tokio::task::spawn_blocking(move || {
                            writer.lock().unwrap().write(&name, stream, &line, partial)
                        })
                        .await;
                        if !matches!(result, Ok(Ok(()))) && !reported_error {
                            eprintln!("failed writing service output: {result:?}");
                            reported_error = true;
                        }
                    }
                }
            })
        })
        .collect()
}

/// Build a shell command for executing a user-supplied command string.
///
/// Commands come from user-authored config files (trusted input), matching
/// Docker Compose semantics where `command:` is always interpreted by a shell.
/// The shell is configurable via the `COMPOSE_SHELL` env var (default: `sh`).
pub(crate) fn build_shell_command(command: &str) -> Result<TokioCommand> {
    if cfg!(windows) {
        let mut cmd = TokioCommand::new("cmd");
        cmd.arg("/C").arg(command);
        Ok(cmd)
    } else {
        let shell = env::var("COMPOSE_SHELL").unwrap_or_else(|_| "sh".to_string());

        // Validate the shell exists and is plausibly executable.
        let shell_path = Path::new(&shell);
        if shell_path.is_absolute() {
            if !shell_path.exists() {
                anyhow::bail!("shell {shell:?} (from COMPOSE_SHELL) does not exist");
            }
        } else {
            // For bare names, verify they can be found on PATH.
            if which::which(&shell).is_err() {
                anyhow::bail!("shell {shell:?} (from COMPOSE_SHELL) not found on PATH");
            }
        }

        let mut cmd = TokioCommand::new(&shell);
        cmd.arg("-c").arg(command);
        Ok(cmd)
    }
}

/// Resolve a list of service names (base names or replica-qualified names)
/// into the set of runtime instance names in the daemon's process map.
///
/// If `services` is empty, returns all runtime names (sorted).
/// If any service name doesn't match at least one runtime, returns Err with
/// the list of unknown names.
fn resolve_services(
    state: &DaemonState,
    services: &[String],
) -> std::result::Result<Vec<String>, Vec<String>> {
    if services.is_empty() {
        return Ok(state.processes.keys().cloned().collect());
    }

    let mut unknown = Vec::new();
    let mut matched = std::collections::BTreeSet::new();
    for svc in services {
        let mut found = false;
        for (name, runtime) in &state.processes {
            if runtime.spec.base_name == *svc || runtime.spec.name == *svc {
                matched.insert(name.clone());
                found = true;
            }
        }
        if !found {
            unknown.push(svc.clone());
        }
    }

    if unknown.is_empty() {
        Ok(matched.into_iter().collect())
    } else {
        Err(unknown)
    }
}

/// Resolve services and convert any unknown-name error into a
/// `Response::Error` so IPC handlers can exit early with `?`-style control
/// flow. Mirrors the check/format used by Stop/Start/Kill/Restart.
fn resolve_services_or_error(
    state: &DaemonState,
    services: &[String],
) -> std::result::Result<Vec<String>, Response> {
    resolve_services(state, services).map_err(|unknown| {
        let mut diagnostic = crate::diagnostic::Diagnostic::error(
            "unknown_service",
            format!("unknown service(s): {}", unknown.join(", ")),
        );
        diagnostic.details = Some(crate::diagnostic::DiagnosticDetails::Targets {
            requested: unknown,
            known: state.processes.keys().cloned().collect(),
        });
        Response::failure(diagnostic.into())
    })
}

/// Classification of a service across an old and new config snapshot.
///
/// A service's hash excludes `replicas` (see [`crate::config::compute_config_hash`]),
/// so a pure replica-count change lands in [`ReloadPlan::scaled`] — the daemon
/// adds or drops replica instances without disturbing the ones that remain.
/// Hash divergence always means `changed` (full recreate of every replica),
/// regardless of how the replica count moved.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ReloadPlan {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
    pub unchanged: Vec<String>,
    /// Services whose hash is identical but whose replica count changed.
    /// Maps base-name → `(old_count, new_count)`. Handled by the daemon as
    /// spawn-up / stop-highest-index rather than a full recreate.
    pub scaled: BTreeMap<String, (u16, u16)>,
    /// Services whose only change across the reload is the `disabled` flag.
    /// Maps base-name → new `disabled` value. Handled without a recreate:
    /// true → stop the running instance and park it; false → flip Disabled
    /// to Pending so the supervisor launches it.
    pub disabled_toggled: BTreeMap<String, bool>,
}

/// Summary of a single service's hash and replica count, keyed by the stable
/// base-name. Used as a simple input shape for [`compute_reload_plan`] so it
/// can be unit-tested without booting a full daemon.
#[derive(Debug, Clone)]
pub(crate) struct ServiceFingerprint {
    pub config_hash: String,
    pub replicas: u16,
    pub disabled: bool,
}

/// Diff an old set of service fingerprints against a new one. `deps` maps
/// each *new* service to the base-names it depends on; if a removed service
/// is still referenced by a service that remains, returns an error describing
/// the violation — the caller must abort without touching any running
/// processes.
///
/// `force_recreate` promotes every service present in both snapshots to
/// `changed` regardless of hash equality. `no_recreate` demotes every
/// hash-diverged service to `unchanged` (the existing instances keep
/// running). Added and removed services are unaffected by either flag.
/// The caller is expected to enforce that the two flags are mutually
/// exclusive; this function asserts it in debug builds.
///
/// Classification rules for a service present in both snapshots:
///
/// | hash      | replicas  | flags                 | category   |
/// |-----------|-----------|-----------------------|------------|
/// | equal     | equal     | —                     | unchanged  |
/// | equal     | differ    | —                     | scaled     |
/// | equal     | differ    | `force_recreate=true` | changed    |
/// | equal     | differ    | `no_recreate=true`    | scaled     |
/// | differ    | any       | —                     | changed    |
/// | differ    | any       | `no_recreate=true`    | unchanged  |
/// | any       | any       | `force_recreate=true` | changed    |
///
/// `no_recreate` intentionally does NOT block a `scaled` transition:
/// adding or dropping replicas is not a recreate of existing instances,
/// so the flag's guarantee ("don't touch running processes") holds — we
/// only spawn or kill replicas at the tail of the replica set.
pub(crate) fn compute_reload_plan(
    old: &BTreeMap<String, ServiceFingerprint>,
    new: &BTreeMap<String, ServiceFingerprint>,
    deps: &BTreeMap<String, Vec<String>>,
    force_recreate: bool,
    no_recreate: bool,
) -> std::result::Result<ReloadPlan, String> {
    debug_assert!(
        !(force_recreate && no_recreate),
        "force_recreate and no_recreate are mutually exclusive"
    );

    let mut plan = ReloadPlan::default();

    for (name, new_fp) in new {
        match old.get(name) {
            None => plan.added.push(name.clone()),
            Some(old_fp) => {
                let hash_differs = old_fp.config_hash != new_fp.config_hash;
                let replicas_differ = old_fp.replicas != new_fp.replicas;
                let disabled_toggled = old_fp.disabled != new_fp.disabled;

                if force_recreate {
                    // `--force-recreate` overrides everything: recreate all.
                    plan.changed.push(name.clone());
                } else if hash_differs {
                    // Real config change. `--no-recreate` demotes to unchanged;
                    // otherwise full recreate (which also covers any replica-
                    // count delta — the whole service is being rebuilt).
                    if no_recreate {
                        plan.unchanged.push(name.clone());
                    } else {
                        plan.changed.push(name.clone());
                    }
                } else if replicas_differ {
                    // Hash equal, replicas differ → scale. `--no-recreate`
                    // does not block this: scaling adds/drops replicas at the
                    // tail and leaves the others in place.
                    //
                    // Transitions across the `replicas == 1` boundary are
                    // still `scaled`: the daemon renames the single instance
                    // in place (`foo` ↔ `foo[1]`) so the existing process
                    // keeps its pid across a 1 → N or N → 1 reload. See
                    // `handle_reload` for the re-keying under the state lock.
                    plan.scaled
                        .insert(name.clone(), (old_fp.replicas, new_fp.replicas));
                    if disabled_toggled {
                        plan.disabled_toggled.insert(name.clone(), new_fp.disabled);
                    }
                } else if disabled_toggled {
                    // Only the disabled flag moved. Handled without a recreate:
                    // the daemon stops or un-parks existing instances in place.
                    plan.disabled_toggled.insert(name.clone(), new_fp.disabled);
                } else {
                    plan.unchanged.push(name.clone());
                }
            }
        }
    }

    for name in old.keys() {
        if !new.contains_key(name) {
            plan.removed.push(name.clone());
        }
    }

    // Reject the request if a service that's being removed is still a
    // dependency of a service that remains (or is newly added). We check the
    // *new* dep graph — i.e. what the user's updated config asks for.
    for (svc, svc_deps) in deps {
        for dep in svc_deps {
            if plan.removed.contains(dep) {
                return Err(format!(
                    "cannot reload: service {svc:?} still depends on {dep:?}, which is removed in the new config"
                ));
            }
        }
    }

    plan.added.sort();
    plan.removed.sort();
    plan.changed.sort();
    plan.unchanged.sort();
    Ok(plan)
}

async fn handle_client(stream: Stream, state: SharedState) -> Result<()> {
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let read = reader
        .read_line(&mut line)
        .await
        .context("failed to read request line")?;
    if read == 0 {
        return Ok(());
    }

    let req: Request = match serde_json::from_str(line.trim()) {
        Ok(req) => req,
        Err(err) => {
            // A newer client may send a command this daemon does not know.
            // Reply using the stable error envelope instead of dropping the
            // connection, which hides the reason from the client.
            let response = Response::error(format!("invalid request json: {err}"));
            write_half
                .write_all(format!("{}\n", serde_json::to_string(&response)?).as_bytes())
                .await?;
            write_half.flush().await?;
            return Ok(());
        }
    };

    if state.lock().await.shutdown_requested
        && matches!(
            req,
            Request::Start { .. } | Request::Restart { .. } | Request::Reload { .. }
        )
    {
        let response = Response::failure(
            crate::diagnostic::Diagnostic::error("daemon_stopping", "environment is shutting down")
                .into(),
        );
        write_half
            .write_all(format!("{}\n", serde_json::to_string(&response)?).as_bytes())
            .await?;
        return Ok(());
    }
    let response = match req {
        Request::Ping => {
            let guard = state.lock().await;
            Response::Pong {
                pid: std::process::id(),
                instance: guard.instance.clone(),
                shutting_down: guard.shutdown_requested,
                capabilities: vec!["structured_operations_v1".into()],
                project_dir: Some(guard.cwd.clone()),
                config_files: Some(guard.config_files.clone()),
                process_count: Some(guard.processes.len()),
            }
        }
        Request::ShutdownBudget { timeout_seconds } => {
            let guard = state.lock().await;
            Response::ShutdownBudget {
                seconds: guard.processes.values().fold(10u64, |total, r| {
                    total.saturating_add(
                        timeout_seconds
                            .unwrap_or(r.spec.shutdown_timeout_seconds)
                            .saturating_add(20),
                    )
                }),
            }
        }
        Request::Ps => handle_ps(&state).await,
        Request::Down { timeout_seconds } => {
            let mut guard = state.lock().await;
            if !guard.shutdown_requested {
                guard.shutdown_timeout_override = timeout_seconds;
            }
            guard.request_shutdown();
            Response::ack("shutdown requested".to_string())
        }
        Request::StopStatus { services } => {
            let guard = state.lock().await;
            match resolve_services_or_error(&guard, &services) {
                Err(r) => r,
                Ok(names) => Response::StopStatus {
                    complete: names.iter().all(|n| {
                        !guard.controllers.contains_key(n)
                            && guard
                                .processes
                                .get(n)
                                .is_none_or(|r| r.status.is_terminal())
                    }),
                    failures: names
                        .iter()
                        .filter_map(|n| guard.stop_errors.get(n).cloned())
                        .collect(),
                    errors: names
                        .iter()
                        .filter_map(|n| guard.stop_errors.get(n).map(ToString::to_string))
                        .collect(),
                },
            }
        }
        Request::ForceDown => {
            let mut guard = state.lock().await;
            guard.force_shutdown.store(true, Ordering::Relaxed);
            guard.request_shutdown();
            Response::ack("forced shutdown requested".into())
        }
        Request::Stop { services } => handle_stop(&state, services).await,
        Request::Start { services } => handle_start(&state, services).await,
        Request::Kill { services, signal } => handle_kill(&state, services, signal).await,
        Request::Restart { services } => handle_restart(&state, services).await,
        Request::RemoveOrphans { keep } => handle_remove_orphans(&state, keep).await,
        Request::Reload {
            force_recreate,
            no_recreate,
            remove_orphans,
            no_start,
        } => {
            handle_reload(
                state.clone(),
                force_recreate,
                no_recreate,
                remove_orphans,
                no_start,
            )
            .await
        }
        Request::ServiceRunState { name } => handle_service_run_state(&state, name).await,
    };

    let payload = serde_json::to_string(&response)?;
    write_half.write_all(payload.as_bytes()).await?;
    write_half.write_all(b"\n").await?;
    write_half.flush().await?;
    Ok(())
}

/// Snapshot every tracked process into a `Response::Ps`. Read-only; holds the
/// state lock just long enough to clone the runtime fields.
async fn handle_ps(state: &SharedState) -> Response {
    let guard = state.lock().await;
    let processes = guard
        .processes
        .values()
        .map(|r| {
            let mut snapshot = ProcessSnapshot::from(r);
            if matches!(r.status, ProcessStatus::Pending) {
                snapshot.initialization_blockers = guard
                    .processes
                    .values()
                    .filter(|dep| {
                        r.spec.depends_on.get(&dep.spec.base_name)
                            == Some(&DependencyCondition::ProcessInitialized)
                            && !dep.initialization.initialized
                    })
                    .map(|dep| crate::model::InitializationBlocker {
                        service: dep.spec.name.clone(),
                        initialization: dep.initialization.clone(),
                    })
                    .collect();
            }
            snapshot
        })
        .collect::<Vec<_>>();

    Response::Ps {
        shutting_down: guard.shutdown_requested,
        pid: std::process::id(),
        instance: guard.instance.clone(),
        processes,
    }
}

fn operation_ack(outcome: Outcome, mut services: Vec<ServiceResult>) -> Response {
    services.sort_by(|a, b| a.name.cmp(&b.name));
    let result = Acknowledgment {
        outcome,
        services,
        changes: None,
    };
    Response::Ack {
        message: crate::output::operation_summary(&result),
        result: Some(Box::new(result)),
    }
}

/// Stop the named services (or all services when `services` is empty).
/// Returns an error response if any name is unknown; otherwise triggers the
/// supervisor to begin shutdown and acks immediately.
async fn handle_stop(state: &SharedState, services: Vec<String>) -> Response {
    let mut guard = state.lock().await;
    match resolve_services_or_error(&guard, &services) {
        Err(resp) => resp,
        Ok(names) => {
            let results = names
                .iter()
                .map(|name| ServiceResult {
                    name: name.clone(),
                    outcome: if guard.controllers.contains_key(name) {
                        ServiceOutcome::Stopped
                    } else {
                        ServiceOutcome::AlreadyStopped
                    },
                })
                .collect();
            guard.stop_instances(&names);
            operation_ack(Outcome::Accepted, results)
        }
    }
}

/// Start the named services (or all services when `services` is empty). Walks
/// the dependency graph so transitively-depended-on services also get flipped
/// out of their terminal state, matching the behaviour `up` relies on.
async fn handle_start(state: &SharedState, services: Vec<String>) -> Response {
    let mut guard = state.lock().await;
    if guard.shutdown_requested {
        return Response::failure(
            crate::diagnostic::Diagnostic::error("daemon_stopping", "environment is shutting down")
                .into(),
        );
    }

    // Empty `services` means "start every eligible service" (e.g. the
    // implicit Start that follows `up`'s Reload). In that mode, services
    // with `disabled: true` must stay parked — they are eligible only when
    // the user names them explicitly.
    let explicit_start = !services.is_empty();
    match resolve_services_or_error(&guard, &services) {
        Err(resp) => resp,
        Ok(names) => {
            // Collect the set of services to start, including their
            // transitive dependencies that are also in a terminal state
            // (e.g. NotStarted). This ensures `start serviceB` also
            // brings up serviceB's deps if they haven't been launched.
            let mut to_start: std::collections::BTreeSet<String> = names.into_iter().collect();
            let mut queue: std::collections::VecDeque<String> = to_start.iter().cloned().collect();
            while let Some(name) = queue.pop_front() {
                if let Some(runtime) = guard.processes.get(&name) {
                    for dep_base in runtime.spec.depends_on.keys() {
                        // Find all runtime instances matching the dep base name
                        let dep_names: Vec<String> = guard
                            .processes
                            .iter()
                            .filter(|(_, r)| r.spec.base_name == *dep_base)
                            .map(|(n, _)| n.clone())
                            .collect();
                        for dep_name in dep_names {
                            if to_start.insert(dep_name.clone()) {
                                queue.push_back(dep_name);
                            }
                        }
                    }
                }
            }

            for name in &to_start {
                if let Some(error) = guard.stop_errors.get(name) {
                    return Response::failure(error.clone().into());
                }
            }
            let mut started = 0;
            let mut results = Vec::new();
            for name in &to_start {
                if let Some(error) = guard.stop_errors.get(name) {
                    return Response::failure(error.clone().into());
                }
                if guard.controllers.contains_key(name) {
                    results.push(ServiceResult {
                        name: name.clone(),
                        outcome: ServiceOutcome::AlreadyRunning,
                    });
                    continue;
                }
                guard.stopping.remove(name);
                if let Some(runtime) = guard.processes.get_mut(name)
                    && runtime.status.is_terminal()
                {
                    // Skip disabled services under a blanket start: only
                    // an explicit `start NAME` (or a transitive dep pulled
                    // in by one) overrides the disabled flag.
                    if !explicit_start && runtime.spec.disabled {
                        continue;
                    }
                    runtime.failure = None;
                    runtime.status = ProcessStatus::Pending;
                    runtime.log_ready = false;
                    runtime.ready = false;
                    // `alive` defaults to true for a fresh
                    // instance — see ProcessRuntime docs.
                    runtime.alive = true;
                    // Explicit `start` overrides the disabled flag for
                    // this instance; otherwise the supervisor filter
                    // would immediately skip the Pending runtime and
                    // the service would never launch. Transitive deps
                    // pulled in above are overridden too so `start A`
                    // can bring up a disabled dep.
                    if explicit_start {
                        runtime.spec.disabled = false;
                    }
                    started += 1;
                    results.push(ServiceResult {
                        name: name.clone(),
                        outcome: ServiceOutcome::StartRequested,
                    });
                } else if guard
                    .processes
                    .get(name)
                    .is_some_and(|r| matches!(r.status, ProcessStatus::Pending))
                {
                    started += 1;
                    results.push(ServiceResult {
                        name: name.clone(),
                        outcome: ServiceOutcome::StartRequested,
                    });
                }
            }
            operation_ack(
                if started == 0 {
                    Outcome::Unchanged
                } else {
                    Outcome::Accepted
                },
                results,
            )
        }
    }
}

/// Send `signal` to every Running instance of the named services. Unknown
/// services error out; services that aren't currently running are silently
/// skipped (the signal only has a target for actively-Running PIDs).
async fn handle_kill(state: &SharedState, services: Vec<String>, signal: i32) -> Response {
    let guard = state.lock().await;
    match resolve_services_or_error(&guard, &services) {
        Err(resp) => resp,
        Ok(names) => {
            let mut results = Vec::new();
            for name in &names {
                if guard
                    .processes
                    .get(name)
                    .is_some_and(|r| matches!(r.status, ProcessStatus::Initializing))
                    && let Some(tx) = guard.controllers.get(name)
                {
                    tx.send_replace(true);
                }
                // Signals need not terminate the child. Cancel active hooks,
                // but retain completed initialization until the child exits.
                if let Some(runtime) = guard.processes.get(name)
                    && runtime.initialization.state == crate::model::InitializationState::Running
                    && let Some(cancel) = &runtime.hook_cancel
                {
                    cancel.send_replace(true);
                }
                if let Some(runtime) = guard.processes.get(name)
                    && let ProcessStatus::Running { pid } = runtime.status
                    && let Err(e) = crate::shutdown::signal_group(pid, signal)
                {
                    let mut failure = crate::diagnostic::Diagnostic::from_error(
                        &e.context(format!("failed to signal {name}")),
                    );
                    failure.code = "process_signal_failed".into();
                    let mut error = crate::diagnostic::Diagnostic::error(
                        "process_signal_failed",
                        "failed to signal services",
                    );
                    error.details = Some(crate::diagnostic::DiagnosticDetails::PartialOperation {
                        daemon: crate::output_model::Daemon {
                            state: crate::output_model::DaemonState::Running,
                            pid: Some(std::process::id()),
                            instance: guard.instance.clone(),
                        },
                        accepted: Vec::new(),
                        completed: results,
                        failures: vec![failure],
                    });
                    return Response::failure(error.into());
                }
                let running = guard
                    .processes
                    .get(name)
                    .is_some_and(|r| matches!(r.status, ProcessStatus::Running { .. }));
                results.push(ServiceResult {
                    name: name.clone(),
                    outcome: if running {
                        ServiceOutcome::Signalled
                    } else {
                        ServiceOutcome::AlreadyStopped
                    },
                });
            }
            operation_ack(Outcome::Completed, results)
        }
    }
}

/// Restart the named services by stopping them and spawning a background task
/// that waits for each to reach a terminal state before flipping them back to
/// `Pending` so the supervisor respawns them.
async fn handle_restart(state: &SharedState, services: Vec<String>) -> Response {
    let mut guard = state.lock().await;
    if guard.shutdown_requested {
        return Response::failure(
            crate::diagnostic::Diagnostic::error("daemon_stopping", "environment is shutting down")
                .into(),
        );
    }

    match resolve_services_or_error(&guard, &services) {
        Err(resp) => resp,
        Ok(names) => {
            guard.stop_instances(&names);
            let versions = guard.stop_versions.clone();
            drop(guard);
            // Spawn a task to wait for stop then reset to Pending
            let state_clone = state.clone();
            let names_clone = names.clone();
            tokio::spawn(async move {
                if let Err(e) = wait_for_terminal(&state_clone, &names_clone).await {
                    eprintln!("restart failed: {e}");
                    return;
                }
                let mut guard = state_clone.lock().await;
                if guard.shutdown_requested {
                    return;
                }
                for name in &names_clone {
                    if guard.stop_versions.get(name) != versions.get(name) {
                        continue;
                    }
                    guard.stopping.remove(name);
                    if let Some(runtime) = guard.processes.get_mut(name) {
                        runtime.failure = None;
                        runtime.status = ProcessStatus::Pending;
                        runtime.log_ready = false;
                        runtime.ready = false;
                        runtime.alive = true;
                    }
                }
            });
            operation_ack(
                Outcome::Accepted,
                names
                    .into_iter()
                    .map(|name| ServiceResult {
                        name,
                        outcome: ServiceOutcome::RestartRequested,
                    })
                    .collect(),
            )
        }
    }
}

/// Stop and drop every process whose base-name is not in `keep`. Any orphan
/// instance is first sent a stop signal; a background task then waits for the
/// instances to go terminal before removing them from the process map.
async fn handle_remove_orphans(state: &SharedState, keep: Vec<String>) -> Response {
    let mut guard = state.lock().await;
    let keep_set: std::collections::HashSet<&str> = keep.iter().map(|s| s.as_str()).collect();
    let orphans: Vec<String> = guard
        .processes
        .keys()
        .filter(|name| {
            let base = guard.processes[name.as_str()].spec.base_name.as_str();
            !keep_set.contains(base)
        })
        .cloned()
        .collect();
    guard.stop_instances(&orphans);
    // Spawn a task to wait for orphans to stop then remove them
    if !orphans.is_empty() {
        let state_clone = state.clone();
        let orphans_clone = orphans.clone();
        tokio::spawn(async move {
            if let Err(e) = wait_for_terminal(&state_clone, &orphans_clone).await {
                eprintln!("remove failed: {e}");
                return;
            }
            let mut guard = state_clone.lock().await;
            for name in &orphans_clone {
                guard.processes.remove(name);
                guard.controllers.remove(name);
            }
        });
    }
    let msg = if orphans.is_empty() {
        "no orphan processes found".to_string()
    } else {
        format!("removing orphan(s): {}", orphans.join(", "))
    };
    Response::ack(msg)
}

/// Report whether `name` matches any tracked service (by base-name or
/// fully-qualified replica name) and whether any matching replica is Running.
/// Used by `exec` to preflight-check before spawning.
async fn handle_service_run_state(state: &SharedState, name: String) -> Response {
    let guard = state.lock().await;
    let mut known = false;
    let mut any_running = false;
    for runtime in guard.processes.values() {
        if runtime.spec.base_name == name || runtime.spec.name == name {
            known = true;
            if matches!(runtime.status, ProcessStatus::Running { .. }) {
                any_running = true;
                break;
            }
        }
    }
    Response::ServiceRunState { known, any_running }
}

/// Re-read the daemon's config from disk, compute a reload plan against the
/// currently-tracked process map, and execute the plan.
///
/// On parse/validate failure: returns `Response::Error` and leaves running
/// processes untouched. On a removed-but-still-depended-on violation: same.
/// Otherwise: stops `changed` instances (they'll be respawned with the new
/// spec by the supervisor), optionally stops+removes `removed` services
/// when `remove_orphans` is true (otherwise they're left running with a
/// warning, matching Docker Compose default behaviour), and inserts
/// `added`/`changed` entries as `Pending` — or `NotStarted` when
/// `no_start` is true — so the supervisor loop launches them in
/// dependency order (or leaves them parked for a later `start`).
async fn handle_reload(
    state: SharedState,
    force_recreate: bool,
    no_recreate: bool,
    remove_orphans: bool,
    no_start: bool,
) -> Response {
    // Defence-in-depth: clap enforces this, but if a malformed IPC request
    // slips through with both flags set, refuse rather than silently picking
    // one interpretation.
    if force_recreate && no_recreate {
        return Response::error(
            "reload: --force-recreate and --no-recreate are mutually exclusive".to_string(),
        );
    }
    // Snapshot the daemon-launch args so we don't hold the state lock across
    // disk I/O.
    let (cwd, config_files, env_files, disable_dotenv) = {
        let guard = state.lock().await;
        (
            guard.cwd.clone(),
            guard.config_files.clone(),
            guard.env_files.clone(),
            guard.disable_dotenv,
        )
    };

    // 1. Load and interpolate the new config. Any failure here aborts the
    //    reload without touching any running processes.
    let loaded = match load_project(&config_files, &env_files, disable_dotenv) {
        Ok(loaded) => loaded,
        Err(e) => {
            return Response::failure(e.context("failed to reload configuration"));
        }
    };
    let new_config = loaded.config;
    let dotenv = loaded.dotenv;

    let new_process_map = build_process_instances(&new_config, &cwd, &dotenv);
    if let Err(e) = crate::config::validate_resolved_hooks(&new_process_map) {
        return Response::failure(e);
    }

    // 2. Build fingerprints keyed by base-name. Replicas share a config_hash,
    //    so collapsing to base-name is sufficient — and replica-count changes
    //    fall out naturally in the diff because we also include `replicas`
    //    (counted by iterating the instance map).
    let new_fingerprints: BTreeMap<String, ServiceFingerprint> = {
        let mut map: BTreeMap<String, (String, u16, bool)> = BTreeMap::new();
        for runtime in new_process_map.values() {
            let entry = map
                .entry(runtime.spec.base_name.clone())
                .or_insert_with(|| (runtime.spec.config_hash.clone(), 0, runtime.spec.disabled));
            entry.1 += 1;
        }
        map.into_iter()
            .map(|(k, (hash, replicas, disabled))| {
                (
                    k,
                    ServiceFingerprint {
                        config_hash: hash,
                        replicas,
                        disabled,
                    },
                )
            })
            .collect()
    };

    let new_deps: BTreeMap<String, Vec<String>> = new_process_map
        .values()
        .map(|r| {
            (
                r.spec.base_name.clone(),
                r.spec.depends_on.keys().cloned().collect(),
            )
        })
        .collect();

    // 3. Snapshot current state under the lock.
    let old_fingerprints: BTreeMap<String, ServiceFingerprint> = {
        let guard = state.lock().await;
        let mut map: BTreeMap<String, (String, u16, bool)> = BTreeMap::new();
        for runtime in guard.processes.values() {
            let entry = map
                .entry(runtime.spec.base_name.clone())
                .or_insert_with(|| (runtime.spec.config_hash.clone(), 0, runtime.spec.disabled));
            entry.1 += 1;
        }
        map.into_iter()
            .map(|(k, (hash, replicas, disabled))| {
                (
                    k,
                    ServiceFingerprint {
                        config_hash: hash,
                        replicas,
                        disabled,
                    },
                )
            })
            .collect()
    };

    // 4. Diff. A removed-but-still-depended-on violation returns early with
    //    an error; nothing has been touched yet.
    let plan = match compute_reload_plan(
        &old_fingerprints,
        &new_fingerprints,
        &new_deps,
        force_recreate,
        no_recreate,
    ) {
        Ok(p) => p,
        Err(msg) => return Response::error(msg),
    };

    // 5. Execute the plan. We only touch running state past this point.

    // 5a. Collect the instance names whose lifecycle we're about to disrupt:
    //     the `changed` set always, plus the `removed` set when the caller
    //     asked us to clean orphans up. Both groups go through the same
    //     stop-then-wait pattern so we can splice in replacements (or drop
    //     the entries entirely, for removed orphans) without racing a
    //     still-shutting-down child.
    let changed_instances: Vec<String> = {
        let guard = state.lock().await;
        guard
            .processes
            .iter()
            .filter(|(_, r)| plan.changed.contains(&r.spec.base_name))
            .map(|(n, _)| n.clone())
            .collect()
    };

    let removed_instances: Vec<String> = if remove_orphans {
        let guard = state.lock().await;
        guard
            .processes
            .iter()
            .filter(|(_, r)| plan.removed.contains(&r.spec.base_name))
            .map(|(n, _)| n.clone())
            .collect()
    } else {
        Vec::new()
    };

    // Scale-down: for every `scaled` entry whose new count is strictly lower,
    // mark the tail replicas (indices `new+1..=old`) for stop+remove. The
    // lower-indexed replicas stay untouched.
    //
    // Special case `new_count == 1`: the surviving replica is `foo[1]`, which
    // must be renamed to the unqualified `foo` (see `rename_plan` below).
    // We still drop everything at index >= 2.
    let scaled_down_instances: Vec<String> = {
        let guard = state.lock().await;
        let mut to_drop = Vec::new();
        for (base, (old_count, new_count)) in &plan.scaled {
            if new_count < old_count {
                for (name, runtime) in &guard.processes {
                    if &runtime.spec.base_name == base && runtime.spec.replica > *new_count {
                        to_drop.push(name.clone());
                    }
                }
            }
        }
        to_drop
    };

    // Rename plan for scale transitions that cross the `replicas == 1` naming
    // boundary. See `build_process_instances`: a single-replica service uses
    // the unqualified base name (`foo`) while a multi-replica service uses
    // `foo[1]`, `foo[2]`, ….
    //
    //   1 → N: the surviving instance `foo`    → `foo[1]`; `foo[2..=N]` spawn
    //   N → 1: the surviving instance `foo[1]` → `foo`;    `foo[2..=N]` stop
    //
    // Tuples are `(old_name, new_name)`; applied atomically under the state
    // lock in the splice block below.
    let rename_plan: Vec<(String, String)> = plan
        .scaled
        .iter()
        .filter_map(|(base, (old_count, new_count))| {
            if *old_count == 1 && *new_count >= 2 {
                Some((base.clone(), format!("{base}[1]")))
            } else if *old_count >= 2 && *new_count == 1 {
                Some((format!("{base}[1]"), base.clone()))
            } else {
                None
            }
        })
        .collect();

    // Instances whose service just flipped disabled: false → true. We stop
    // them here so the splice block below can flip their status to Disabled
    // and clear their running state.
    let disabled_now_true_instances: Vec<String> = {
        let guard = state.lock().await;
        guard
            .processes
            .iter()
            .filter(|(_, r)| {
                plan.disabled_toggled
                    .get(&r.spec.base_name)
                    .copied()
                    .unwrap_or(false)
            })
            .map(|(n, _)| n.clone())
            .collect()
    };

    let to_stop: Vec<String> = changed_instances
        .iter()
        .chain(removed_instances.iter())
        .chain(scaled_down_instances.iter())
        .chain(disabled_now_true_instances.iter())
        .cloned()
        .collect();

    if !to_stop.is_empty() {
        let mut guard = state.lock().await;
        guard.stop_instances(&to_stop);
    }

    // Wait for actual cleanup, never replace a generation after an arbitrary timeout.
    if !to_stop.is_empty()
        && let Err(e) = wait_for_terminal(&state, &to_stop).await
    {
        return Response::failure(e);
    }

    // 5c. Under the lock: drop old changed + orphaned + scaled-down entries
    //     and their controllers, apply any rename transitions (1↔N boundary
    //     crossings preserve the existing pid in place), splice in new
    //     `added`/`changed` entries from `new_process_map`, and spawn any
    //     new replicas for scale-up transitions (leaving the existing
    //     replicas in place). With `no_start`, park every freshly inserted
    //     runtime in `NotStarted` so the supervisor leaves them alone;
    //     otherwise they land as `Pending` and the supervisor's next tick
    //     picks them up in dep order.
    let (n_added, n_changed, n_removed, n_scaled_services, replica_delta, n_renamed) = {
        let mut guard = state.lock().await;
        if guard.shutdown_requested {
            return Response::failure(
                crate::diagnostic::Diagnostic::error(
                    "daemon_stopping",
                    "environment is shutting down",
                )
                .into(),
            );
        }
        for name in &to_stop {
            guard.stopping.remove(name);
        }

        for name in &changed_instances {
            guard.processes.remove(name);
            guard.controllers.remove(name);
        }
        for name in &removed_instances {
            guard.processes.remove(name);
            guard.controllers.remove(name);
        }
        for name in &scaled_down_instances {
            guard.processes.remove(name);
            guard.controllers.remove(name);
        }

        // Apply in-place renames for 1↔N scale transitions. Both the map keys
        // and the shared `name_handle` inside the runtime are updated under
        // the same lock acquisition, so any daemon task that next reads the
        // handle sees the new name and looks up the correctly-keyed entry.
        let mut renamed = 0usize;
        for (old_name, new_name) in &rename_plan {
            let Some(mut runtime) = guard.processes.remove(old_name) else {
                // The surviving instance may have exited between the snapshot
                // and here; nothing to rename.
                continue;
            };
            // Update the `name` carried by the spec (visible through `ps`)
            // and the shared cell every task task consults before touching
            // `processes` / `controllers`.
            runtime.spec.name = new_name.clone();
            if let Ok(mut guard_name) = runtime.name_handle.write() {
                *guard_name = new_name.clone();
            }
            guard.processes.insert(new_name.clone(), runtime);
            if let Some(ctrl) = guard.controllers.remove(old_name) {
                guard.controllers.insert(new_name.clone(), ctrl);
            }
            renamed += 1;
        }

        let mut new_instances_added = 0usize;
        let mut new_instances_changed = 0usize;
        for (instance_name, runtime) in &new_process_map {
            let is_added = plan.added.contains(&runtime.spec.base_name);
            let is_changed = plan.changed.contains(&runtime.spec.base_name);
            // For `scaled` services, only insert replicas whose index exceeds
            // the old count — those are the newly-spawned tail entries.
            // Lower-indexed replicas already exist and must not be touched.
            //
            // For 1 → N transitions (`old_count == 1`), the `old_count` is
            // inclusive of the one existing instance (now renamed to
            // `foo[1]`), so the comparison correctly excludes replica 1 and
            // spawns only indices 2..=N. For N → 1 transitions the condition
            // `new_count > old_count` is false, so nothing is spliced in
            // here; the surviving instance is handled by `rename_plan`.
            let scaled_up_tail =
                plan.scaled
                    .get(&runtime.spec.base_name)
                    .is_some_and(|(old_count, new_count)| {
                        new_count > old_count && runtime.spec.replica > *old_count
                    });
            if !(is_added || is_changed || scaled_up_tail) {
                continue;
            }
            let mut runtime = runtime.clone();
            if no_start && matches!(runtime.status, ProcessStatus::Pending) {
                runtime.status = ProcessStatus::NotStarted;
            }
            guard.processes.insert(instance_name.clone(), runtime);
            if is_added {
                new_instances_added += 1;
            } else if is_changed {
                new_instances_changed += 1;
            }
            // scaled_up_tail contributes to `replica_delta` via plan.scaled,
            // so it doesn't need a separate counter here.
        }
        // Apply disabled-flag toggles on services that were neither recreated
        // nor scaled out of existence. For each toggled base name, walk every
        // runtime of that service:
        //   new disabled == true  → spec.disabled=true, status=Disabled.
        //   new disabled == false → spec.disabled=false, Disabled → Pending.
        let mut n_disabled_toggled = 0usize;
        for (base, new_disabled) in &plan.disabled_toggled {
            // Scaled services may have had their runtimes recreated (hash
            // diverged) or dropped entirely; nothing to toggle for those.
            if plan.changed.contains(base) {
                continue;
            }
            for runtime in guard.processes.values_mut() {
                if runtime.spec.base_name != *base {
                    continue;
                }
                if *new_disabled {
                    runtime.spec.disabled = true;
                    runtime.status = ProcessStatus::Disabled;
                    runtime.log_ready = false;
                    runtime.ready = false;
                    runtime.alive = true;
                } else {
                    runtime.spec.disabled = false;
                    if matches!(runtime.status, ProcessStatus::Disabled) {
                        runtime.failure = None;
                        runtime.status = ProcessStatus::Pending;
                        runtime.log_ready = false;
                        runtime.ready = false;
                        runtime.alive = true;
                    }
                }
                n_disabled_toggled += 1;
            }
        }
        let _ = n_disabled_toggled; // reported below via plan.disabled_toggled.len()

        let removed_count = if remove_orphans {
            removed_instances.len()
        } else {
            plan.removed.len()
        };
        // Net replica delta across all `scaled` services, positive for
        // scale-up, negative for scale-down (reported as a signed count in
        // the ack so operators can see at a glance).
        let delta: i32 = plan
            .scaled
            .values()
            .map(|(old_count, new_count)| i32::from(*new_count) - i32::from(*old_count))
            .sum();
        (
            new_instances_added,
            new_instances_changed,
            removed_count,
            plan.scaled.len(),
            delta,
            renamed,
        )
    };

    if !plan.removed.is_empty() && !remove_orphans {
        eprintln!(
            "reload: orphan service(s) no longer in config (left running): [{}]",
            plan.removed.join(", ")
        );
    }

    let removed_label = if remove_orphans { "removed" } else { "orphan" };
    let delta_sign = if replica_delta >= 0 { "+" } else { "" };
    let rename_suffix = if n_renamed > 0 {
        format!(", {n_renamed} renamed")
    } else {
        String::new()
    };
    let mut response = Response::ack(format!(
        "reloaded: +{n_added} added, {n_changed} changed, \
             {n_scaled_services} scaled ({delta_sign}{replica_delta} replicas), \
             {n_removed} {removed_label}{rename_suffix}",
    ));
    if let Response::Ack { result, .. } = &mut response {
        *result = Some(Box::new(Acknowledgment {
            outcome: Outcome::Completed,
            services: Vec::new(),
            changes: Some(Changes {
                added: plan.added.clone(),
                changed: plan.changed.clone(),
                removed: if remove_orphans {
                    plan.removed.clone()
                } else {
                    Vec::new()
                },
                orphans: if remove_orphans {
                    Vec::new()
                } else {
                    plan.removed.clone()
                },
                renamed: rename_plan
                    .iter()
                    .map(|(from, to)| Rename {
                        from: from.clone(),
                        to: to.clone(),
                    })
                    .collect(),
                scaled: plan
                    .scaled
                    .iter()
                    .map(|(service, (from, to))| Scale {
                        service: service.clone(),
                        from_replicas: *from,
                        to_replicas: *to,
                    })
                    .collect(),
            }),
        }));
    }
    response
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use super::*;
    use crate::model::{
        DependencyCondition, ProcessInstanceSpec, ProcessRuntime, ProcessStatus, RestartPolicy,
    };

    fn runtime_with(base: &str, status: ProcessStatus, started_once: bool) -> ProcessRuntime {
        ProcessRuntime {
            failure: None,
            hook_cancel: None,
            initialization: Default::default(),
            spec: ProcessInstanceSpec {
                pre_start: Vec::new(),
                post_start: Vec::new(),
                name: base.to_string(),
                base_name: base.to_string(),
                replica: 1,
                command: "echo".to_string(),
                description: None,
                working_dir: PathBuf::from("/tmp"),
                environment: BTreeMap::new(),
                depends_on: BTreeMap::new(),
                ready_log_line: None,
                restart_policy: RestartPolicy::No,
                backoff_seconds: 1,
                max_restarts: None,
                shutdown_signal: None,
                shutdown_timeout_seconds: 10,
                shutdown_command: None,
                readiness_probe: None,
                liveness_probe: None,
                disabled: false,
                config_hash: String::new(),
            },
            status,
            started_once,
            log_ready: false,
            restart_count: 0,
            stable_since: None,
            ready: false,
            alive: true,
            name_handle: crate::model::make_name_handle(base.to_string()),
        }
    }

    #[test]
    fn initialized_gate_requires_every_live_replica_but_started_is_historical() {
        let mut candidate = runtime_with("api", ProcessStatus::Pending, false);
        candidate
            .spec
            .depends_on
            .insert("db".into(), DependencyCondition::ProcessInitialized);
        let mut a = runtime_with("db", ProcessStatus::Running { pid: 1 }, true);
        a.initialization.state = crate::model::InitializationState::Succeeded;
        a.initialization.initialized = true;
        let mut b = a.clone();
        b.initialization.initialized = false;
        let mut all = BTreeMap::from([("db[1]".into(), a), ("db[2]".into(), b)]);
        assert!(!dependencies_met(&candidate, &all));
        all.get_mut("db[2]").unwrap().initialization.initialized = true;
        assert!(dependencies_met(&candidate, &all));
        all.get_mut("db[2]").unwrap().status = ProcessStatus::Exited { code: 0 };
        assert!(!dependencies_met(&candidate, &all));
        candidate
            .spec
            .depends_on
            .insert("db".into(), DependencyCondition::ProcessStarted);
        assert!(dependencies_met(&candidate, &all));
    }

    #[test]
    fn snapshots_deserialize_without_initialization_additions() {
        let runtime = runtime_with("db", ProcessStatus::Running { pid: 1 }, true);
        let mut json = serde_json::to_value(ProcessSnapshot::from(&runtime)).unwrap();
        json.as_object_mut().unwrap().remove("initialization");
        json.as_object_mut()
            .unwrap()
            .remove("initialization_blockers");
        let snapshot: ProcessSnapshot = serde_json::from_value(json).unwrap();
        assert!(!snapshot.initialization.initialized);
        assert!(snapshot.initialization.hooks.is_empty());
        assert!(snapshot.initialization_blockers.is_empty());
    }

    #[test]
    fn dependencies_require_all_replicas_to_satisfy_condition() {
        let mut snapshot = BTreeMap::new();
        snapshot.insert("db[1]".to_string(), {
            let mut r = runtime_with("db", ProcessStatus::Exited { code: 0 }, true);
            r.spec.name = "db[1]".to_string();
            r.spec.replica = 1;
            r
        });
        snapshot.insert("db[2]".to_string(), {
            let mut r = runtime_with("db", ProcessStatus::Exited { code: 1 }, true);
            r.spec.name = "db[2]".to_string();
            r.spec.replica = 2;
            r
        });

        let mut candidate = runtime_with("api", ProcessStatus::Pending, false);
        candidate.spec.depends_on.insert(
            "db".to_string(),
            DependencyCondition::ProcessCompletedSuccessfully,
        );
        assert!(!dependencies_met(&candidate, &snapshot));

        if let Some(db2) = snapshot.get_mut("db[2]") {
            db2.status = ProcessStatus::Exited { code: 0 };
        }
        assert!(dependencies_met(&candidate, &snapshot));
    }

    #[test]
    fn process_started_condition_uses_started_once() {
        let mut snapshot = BTreeMap::new();
        snapshot.insert(
            "db".to_string(),
            runtime_with("db", ProcessStatus::Pending, false),
        );

        let mut candidate = runtime_with("api", ProcessStatus::Pending, false);
        candidate
            .spec
            .depends_on
            .insert("db".to_string(), DependencyCondition::ProcessStarted);
        assert!(!dependencies_met(&candidate, &snapshot));

        if let Some(db) = snapshot.get_mut("db") {
            db.started_once = true;
            db.status = ProcessStatus::Running { pid: 42 };
        }
        assert!(dependencies_met(&candidate, &snapshot));
    }

    #[test]
    fn process_healthy_condition_uses_ready_flag_not_alive() {
        // Regression: when a service configures both readiness and liveness
        // probes, the flags must be independent. `process_healthy` gates on
        // readiness alone, so a process that is `alive` but not `ready`
        // must NOT satisfy the dependency.
        let mut snapshot = BTreeMap::new();
        let mut db = runtime_with("db", ProcessStatus::Running { pid: 42 }, true);
        db.ready = false;
        db.alive = true;
        snapshot.insert("db".to_string(), db);

        let mut candidate = runtime_with("api", ProcessStatus::Pending, false);
        candidate
            .spec
            .depends_on
            .insert("db".to_string(), DependencyCondition::ProcessHealthy);
        assert!(
            !dependencies_met(&candidate, &snapshot),
            "alive-but-not-ready must not satisfy process_healthy"
        );

        // Flip readiness on; liveness unchanged — should now satisfy.
        if let Some(db) = snapshot.get_mut("db") {
            db.ready = true;
        }
        assert!(dependencies_met(&candidate, &snapshot));

        // And the inverse: ready but not alive (liveness probe failing)
        // still satisfies `process_healthy` — liveness drives restarts, not
        // dependency gating.
        if let Some(db) = snapshot.get_mut("db") {
            db.alive = false;
        }
        assert!(
            dependencies_met(&candidate, &snapshot),
            "process_healthy must ignore alive; only readiness gates it"
        );
    }

    #[test]
    fn process_log_ready_condition_uses_log_ready_flag() {
        let mut snapshot = BTreeMap::new();
        let mut db = runtime_with("db", ProcessStatus::Running { pid: 42 }, true);
        db.log_ready = false;
        snapshot.insert("db".to_string(), db);

        let mut candidate = runtime_with("api", ProcessStatus::Pending, false);
        candidate
            .spec
            .depends_on
            .insert("db".to_string(), DependencyCondition::ProcessLogReady);
        assert!(!dependencies_met(&candidate, &snapshot));

        if let Some(db) = snapshot.get_mut("db") {
            db.log_ready = true;
        }
        assert!(dependencies_met(&candidate, &snapshot));
    }

    #[test]
    fn restart_count_resets_after_stable_window() {
        let window = Duration::from_secs(60);
        let start = Instant::now();
        let mut api = runtime_with("api", ProcessStatus::Running { pid: 42 }, true);
        api.initialization.initialized = true;
        api.spec.ready_log_line = Some("ready".into());
        api.restart_count = 3;

        // Not stable until the ready log line has matched.
        assert!(!api.track_stability(start, window));
        assert!(api.stable_since.is_none());

        api.log_ready = true;
        assert!(!api.track_stability(start, window));
        assert!(!api.track_stability(start + Duration::from_secs(59), window));
        assert_eq!(api.restart_count, 3);

        // Losing liveness restarts the clock.
        api.alive = false;
        assert!(!api.track_stability(start + Duration::from_secs(61), window));
        assert!(api.stable_since.is_none());
        api.alive = true;
        let restable = start + Duration::from_secs(62);
        assert!(!api.track_stability(restable, window));
        assert_eq!(api.restart_count, 3);

        assert!(api.track_stability(restable + window, window));
        assert_eq!(api.restart_count, 0);
    }

    #[test]
    fn restart_count_does_not_reset_while_unready_or_stopped() {
        let window = Duration::from_millis(1);
        let start = Instant::now();
        let mut api = runtime_with("api", ProcessStatus::Running { pid: 42 }, true);
        api.initialization.initialized = true;
        api.spec.readiness_probe =
            Some(serde_yaml_ng::from_str("exec: {command: 'true'}").expect("probe"));
        api.restart_count = 2;
        api.track_stability(start, window);
        api.track_stability(start + Duration::from_secs(1), window);
        assert_eq!(api.restart_count, 2, "unready runs keep the count");

        api.ready = true;
        api.status = ProcessStatus::Restarting;
        api.track_stability(start, window);
        api.track_stability(start + Duration::from_secs(1), window);
        assert_eq!(api.restart_count, 2, "non-running states keep the count");
    }

    fn fp(hash: &str, replicas: u16) -> ServiceFingerprint {
        ServiceFingerprint {
            config_hash: hash.to_string(),
            replicas,
            disabled: false,
        }
    }

    fn fp_disabled(hash: &str, replicas: u16, disabled: bool) -> ServiceFingerprint {
        ServiceFingerprint {
            config_hash: hash.to_string(),
            replicas,
            disabled,
        }
    }

    #[test]
    fn reload_plan_classifies_added_removed_changed_unchanged() {
        let mut old = BTreeMap::new();
        old.insert("api".to_string(), fp("h_api_v1", 1));
        old.insert("db".to_string(), fp("h_db", 1));
        old.insert("cache".to_string(), fp("h_cache", 1));

        let mut new = BTreeMap::new();
        // changed: hash differs
        new.insert("api".to_string(), fp("h_api_v2", 1));
        // unchanged
        new.insert("db".to_string(), fp("h_db", 1));
        // added
        new.insert("worker".to_string(), fp("h_worker", 1));
        // "cache" absent from new -> removed

        let deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let plan = compute_reload_plan(&old, &new, &deps, false, false).expect("no dep violations");

        assert_eq!(plan.added, vec!["worker".to_string()]);
        assert_eq!(plan.removed, vec!["cache".to_string()]);
        assert_eq!(plan.changed, vec!["api".to_string()]);
        assert_eq!(plan.unchanged, vec!["db".to_string()]);
    }

    #[test]
    fn reload_plan_scales_pure_replica_count_change() {
        // 2 → 3: no naming boundary crossing, hash equal → scaled.
        let mut old = BTreeMap::new();
        old.insert("worker".to_string(), fp("same_hash", 2));

        let mut new = BTreeMap::new();
        new.insert("worker".to_string(), fp("same_hash", 3));

        let plan = compute_reload_plan(&old, &new, &BTreeMap::new(), false, false)
            .expect("no dep violations");
        assert!(
            plan.changed.is_empty(),
            "pure replica change should not recreate: {plan:?}"
        );
        assert!(
            plan.unchanged.is_empty(),
            "pure replica change should not be unchanged: {plan:?}"
        );
        assert_eq!(plan.scaled.get("worker"), Some(&(2, 3)));
    }

    #[test]
    fn reload_plan_scale_down_classifies_as_scaled() {
        // 5 → 2: no naming boundary crossing.
        let mut old = BTreeMap::new();
        old.insert("worker".to_string(), fp("same_hash", 5));

        let mut new = BTreeMap::new();
        new.insert("worker".to_string(), fp("same_hash", 2));

        let plan = compute_reload_plan(&old, &new, &BTreeMap::new(), false, false)
            .expect("no dep violations");
        assert!(plan.changed.is_empty());
        assert_eq!(plan.scaled.get("worker"), Some(&(5, 2)));
    }

    #[test]
    fn reload_plan_replica_change_plus_hash_change_is_changed() {
        // Hash divergence dominates: full recreate regardless of replica delta.
        let mut old = BTreeMap::new();
        old.insert("worker".to_string(), fp("h_v1", 2));

        let mut new = BTreeMap::new();
        new.insert("worker".to_string(), fp("h_v2", 3));

        let plan = compute_reload_plan(&old, &new, &BTreeMap::new(), false, false)
            .expect("no dep violations");
        assert_eq!(plan.changed, vec!["worker".to_string()]);
        assert!(plan.scaled.is_empty());
    }

    #[test]
    fn reload_plan_force_recreate_overrides_scale() {
        let mut old = BTreeMap::new();
        old.insert("worker".to_string(), fp("same_hash", 2));

        let mut new = BTreeMap::new();
        new.insert("worker".to_string(), fp("same_hash", 3));

        let plan = compute_reload_plan(&old, &new, &BTreeMap::new(), true, false)
            .expect("force_recreate valid");
        assert_eq!(plan.changed, vec!["worker".to_string()]);
        assert!(plan.scaled.is_empty());
    }

    #[test]
    fn reload_plan_no_recreate_does_not_block_scale() {
        // `--no-recreate` is about not recreating existing instances. Scaling
        // only adds/drops tail replicas, so it should still apply.
        let mut old = BTreeMap::new();
        old.insert("worker".to_string(), fp("same_hash", 2));

        let mut new = BTreeMap::new();
        new.insert("worker".to_string(), fp("same_hash", 3));

        let plan = compute_reload_plan(&old, &new, &BTreeMap::new(), false, true)
            .expect("no_recreate valid");
        assert!(plan.changed.is_empty());
        assert_eq!(plan.scaled.get("worker"), Some(&(2, 3)));
    }

    #[test]
    fn reload_plan_replica_1_boundary_is_scaled_with_rename() {
        // 1 ↔ N transitions cross the replica-name boundary (`foo` vs `foo[1]`)
        // but are still classified as `scaled` — the daemon renames the
        // surviving instance in place rather than recreating it.
        for (old_count, new_count) in [(1u16, 2u16), (2, 1), (1, 3), (3, 1)] {
            let mut old = BTreeMap::new();
            old.insert("worker".to_string(), fp("same_hash", old_count));
            let mut new = BTreeMap::new();
            new.insert("worker".to_string(), fp("same_hash", new_count));

            let plan = compute_reload_plan(&old, &new, &BTreeMap::new(), false, false)
                .expect("valid transition");
            assert!(
                plan.changed.is_empty(),
                "{old_count}→{new_count} should not be a full recreate"
            );
            assert_eq!(
                plan.scaled.get("worker"),
                Some(&(old_count, new_count)),
                "{old_count}→{new_count} should be scaled"
            );
        }
    }

    #[test]
    fn reload_plan_rejects_removed_service_still_depended_on() {
        let mut old = BTreeMap::new();
        old.insert("api".to_string(), fp("h_api", 1));
        old.insert("db".to_string(), fp("h_db", 1));

        // "db" is gone in the new config, but "api" (which remains) still
        // lists it as a dep.
        let mut new = BTreeMap::new();
        new.insert("api".to_string(), fp("h_api", 1));

        let mut deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
        deps.insert("api".to_string(), vec!["db".to_string()]);

        let err = compute_reload_plan(&old, &new, &deps, false, false)
            .expect_err("must reject removed-but-still-depended-on");
        assert!(err.contains("api"), "error mentions dependent: {err}");
        assert!(err.contains("db"), "error mentions removed dep: {err}");
    }

    #[test]
    fn reload_plan_allows_removal_when_no_remaining_service_depends_on_it() {
        let mut old = BTreeMap::new();
        old.insert("api".to_string(), fp("h_api", 1));
        old.insert("legacy".to_string(), fp("h_legacy", 1));

        let mut new = BTreeMap::new();
        new.insert("api".to_string(), fp("h_api", 1));

        // api does not depend on legacy — removing legacy is fine.
        let deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let plan =
            compute_reload_plan(&old, &new, &deps, false, false).expect("removal is allowed");
        assert_eq!(plan.removed, vec!["legacy".to_string()]);
    }

    #[test]
    fn reload_plan_force_recreate_promotes_unchanged_to_changed() {
        let mut old = BTreeMap::new();
        old.insert("api".to_string(), fp("same_hash", 1));
        old.insert("db".to_string(), fp("h_db", 1));

        let mut new = BTreeMap::new();
        // hash-equal in both — without force_recreate this would be unchanged.
        new.insert("api".to_string(), fp("same_hash", 1));
        new.insert("db".to_string(), fp("h_db", 1));

        let deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let plan = compute_reload_plan(&old, &new, &deps, true, false)
            .expect("force_recreate is a valid option");

        assert_eq!(
            plan.changed,
            vec!["api".to_string(), "db".to_string()],
            "force_recreate promotes every still-present service to changed"
        );
        assert!(
            plan.unchanged.is_empty(),
            "force_recreate should leave nothing in unchanged"
        );
    }

    #[test]
    fn reload_plan_no_recreate_demotes_hash_diverged_to_unchanged() {
        let mut old = BTreeMap::new();
        old.insert("api".to_string(), fp("h_api_v1", 1));
        old.insert("db".to_string(), fp("h_db", 1));

        let mut new = BTreeMap::new();
        // api's hash differs — normally changed, but no_recreate keeps it.
        new.insert("api".to_string(), fp("h_api_v2", 1));
        new.insert("db".to_string(), fp("h_db", 1));
        // newly-added service should still be added regardless of no_recreate.
        new.insert("worker".to_string(), fp("h_worker", 1));

        let deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let plan = compute_reload_plan(&old, &new, &deps, false, true)
            .expect("no_recreate is a valid option");

        assert!(
            plan.changed.is_empty(),
            "no_recreate should keep every still-present service as unchanged"
        );
        assert_eq!(
            plan.unchanged,
            vec!["api".to_string(), "db".to_string()],
            "hash-diverged api was demoted to unchanged"
        );
        assert_eq!(
            plan.added,
            vec!["worker".to_string()],
            "added services aren't affected by no_recreate"
        );
    }

    #[test]
    fn reload_plan_default_flags_preserve_existing_behavior() {
        let mut old = BTreeMap::new();
        old.insert("api".to_string(), fp("h_api_v1", 1));
        old.insert("db".to_string(), fp("h_db", 1));

        let mut new = BTreeMap::new();
        new.insert("api".to_string(), fp("h_api_v2", 1));
        new.insert("db".to_string(), fp("h_db", 1));

        let deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let plan =
            compute_reload_plan(&old, &new, &deps, false, false).expect("default flags are valid");

        assert_eq!(plan.changed, vec!["api".to_string()]);
        assert_eq!(plan.unchanged, vec!["db".to_string()]);
    }

    #[test]
    fn reload_plan_records_disabled_toggle_without_recreate() {
        let mut old = BTreeMap::new();
        old.insert("api".to_string(), fp_disabled("h_api", 1, false));
        old.insert("worker".to_string(), fp_disabled("h_w", 1, true));

        let mut new = BTreeMap::new();
        new.insert("api".to_string(), fp_disabled("h_api", 1, true));
        new.insert("worker".to_string(), fp_disabled("h_w", 1, false));

        let deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let plan = compute_reload_plan(&old, &new, &deps, false, false).expect("ok");

        // Neither service hash changed, so neither is `changed` or `unchanged`.
        assert!(plan.changed.is_empty());
        assert!(plan.unchanged.is_empty());
        assert_eq!(plan.disabled_toggled.get("api"), Some(&true));
        assert_eq!(plan.disabled_toggled.get("worker"), Some(&false));
    }

    #[test]
    fn restart_separator_formats_exit_code_with_max() {
        let line = format_restart_separator("api", ExitReason::Code(1), 2, Some(5));
        assert_eq!(line, "[api] --- restarted (exit code 1, attempt 2/5) ---");
    }

    #[test]
    fn restart_separator_formats_exit_code_without_max() {
        let line = format_restart_separator("api", ExitReason::Code(1), 2, None);
        assert_eq!(line, "[api] --- restarted (exit code 1, attempt 2) ---");
    }

    #[test]
    fn restart_separator_formats_signal_with_known_name() {
        // SIGTERM is 15 on every Unix platform we care about.
        let line = format_restart_separator("api", ExitReason::Signal(15), 1, None);
        assert_eq!(line, "[api] --- restarted (signal SIGTERM, attempt 1) ---");
    }

    #[test]
    fn restart_separator_formats_unknown_signal() {
        // A signal number nix doesn't know about falls back to the number.
        let line = format_restart_separator("worker", ExitReason::Signal(999), 3, Some(10));
        assert_eq!(
            line,
            "[worker] --- restarted (signal 999, attempt 3/10) ---"
        );
    }

    #[test]
    fn restart_separator_preserves_process_name_prefix_for_filtering() {
        // The `[name]` prefix is what `decompose logs NAME` uses to filter,
        // so it must exactly match the stdout/stderr reader format.
        let line = format_restart_separator("my-service", ExitReason::Code(0), 1, None);
        assert!(
            line.starts_with("[my-service] "),
            "expected name-prefixed line, got {line:?}"
        );
    }
}
