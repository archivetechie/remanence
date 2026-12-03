//! Reusable Layer 5 daemon process entrypoint.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;

/// Emit process diagnostics even when the controlling terminal closes.
macro_rules! stderr_message {
    ($($arg:tt)*) => {{
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

/// Keep tracing usable when stderr returns EIO or another write error.
struct BestEffortWriter<W>(W);

impl<W: Write> Write for BestEffortWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let _ = self.0.write_all(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = self.0.flush();
        Ok(())
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "rem-daemon",
    version,
    about = "Remanence Layer 5 catalog daemon"
)]
struct Args {
    /// Path to the daemon config TOML.
    #[arg(long, value_name = "PATH", default_value = "/etc/rem/config.toml")]
    config: PathBuf,

    /// Override the listen socket path (default: config [daemon] socket_path,
    /// else <state_dir>/rem.sock).
    #[arg(long, value_name = "PATH")]
    socket: Option<PathBuf>,
}

/// Install the graceful-shutdown signal handlers and return a future that
/// resolves when SIGINT, SIGTERM or SIGHUP arrives.
///
/// Graceful shutdown stops admission, checkpoints and closes every open session,
/// and leaves cartridges seated. Dismounts still rebuilding parity stop before
/// UNLOAD. After UNLOAD is issued, shutdown waits without a reservation deadline
/// for MOVE home; its magazine/door wait retains the configured readiness bound.
/// Handling SIGHUP and repeated signals keeps that work from being cut short.
///
/// The service manager's stop timeout must cover in-flight work and checkpointing
/// and closing every open session, plus a margin. SIGKILL or a failed changer
/// move can still leave a cartridge unthreaded.
fn shutdown_signal(
    state: remanence_api::ApiState,
) -> std::io::Result<impl std::future::Future<Output = ()> + Send + 'static> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    Ok(report_shutdown_signal(
        async move {
            tokio::select! {
                _ = interrupt.recv() => "SIGINT",
                _ = terminate.recv() => "SIGTERM",
                _ = hangup.recv() => "SIGHUP",
            }
        },
        state,
    ))
}

/// Complete the shutdown notification even when its diagnostic cannot be written.
async fn report_shutdown_signal(
    signal: impl std::future::Future<Output = &'static str>,
    state: remanence_api::ApiState,
) {
    let name = signal.await;
    state.begin_shutdown();
    stderr_message!(
        "rem-daemon: {name} received; closing sessions and finishing in-flight motion; cartridges stay seated"
    );
}

/// Run the daemon with the foreign formats linked by a distribution.
#[tokio::main]
pub async fn main_entry_with_registry(
    foreign_formats: remanence_format_driver::ForeignFormatRegistry,
) -> ExitCode {
    init_tracing();
    tracing::info!(
        kernel = remanence_parity::codec::encoding_kernel(),
        "parity encoding kernel"
    );
    let args = Args::parse();

    let config = match remanence_state::load_config(&args.config) {
        Ok(config) => config,
        Err(error) => {
            stderr_message!("error: load config {}: {error}", args.config.display());
            return ExitCode::from(1);
        }
    };
    // Check before the state lock or any directory creation changes the filesystem.
    let local_source_roots = if config.daemon.read_only {
        None
    } else {
        match remanence_api::LocalSourceRoots::open_and_check(
            &config.daemon.local_source_roots,
            &config.daemon.spool_dir_or_default(),
        ) {
            Ok(roots) => Some(roots),
            Err(error) => {
                stderr_message!("{error}");
                return ExitCode::from(1);
            }
        }
    };
    warn_io_memory_sanity(config.daemon.io_memory_ceiling);

    // The state lock is a process-lifetime ownership boundary, not merely an
    // offline-maintenance mutex. It prevents a second daemon on another socket
    // (or a direct state mutator) from racing SQLite, checkpoint recovery, or
    // the hash-chained audit append sequence.
    let state_paths = remanence_state::StatePaths::from_config(&args.config, &config);
    if let Err(error) =
        remanence_state::authority_manifest::AuthorityManifest::preflight(&state_paths)
    {
        stderr_message!("error: authority layout: {error}");
        return ExitCode::from(1);
    }
    let _state_lock = match remanence_state::StateLockGuard::acquire(&config.daemon.state_dir) {
        Ok(lock) => std::sync::Arc::new(lock),
        Err(error) => {
            stderr_message!(
                "error: acquire daemon state ownership {}: {error}",
                config.daemon.state_dir.display()
            );
            return ExitCode::from(1);
        }
    };

    if let Err(error) = remanence_state::authority_layout::admit_owned_config(&config) {
        stderr_message!("error: authority layout: {error}");
        return ExitCode::from(1);
    }

    let library = match remanence_state::library_runtime::LibraryRuntime::open(
        &state_paths,
        config.audit.fsync,
        _state_lock.clone(),
    ) {
        Ok(library) => library,
        Err(error) => {
            stderr_message!("{}", library_open_refusal(&state_paths, &error));
            return ExitCode::from(1);
        }
    };

    let socket_path = args
        .socket
        .unwrap_or_else(|| config.daemon.socket_path_or_default());

    let index = match remanence_state::projector::open(&config.index.sqlite_path) {
        Ok(index) => index.with_library_runtime(library.clone()),
        Err(error) => {
            stderr_message!(
                "error: open index {}: {error}",
                config.index.sqlite_path.display()
            );
            return ExitCode::from(1);
        }
    };
    if !config.daemon.read_only {
        match accept_start_configuration(&state_paths, &library, &config) {
            Ok(lines) => {
                for line in lines {
                    stderr_message!("{line}");
                }
            }
            Err(error) => {
                stderr_message!("{error}");
                return ExitCode::from(1);
            }
        }
    }
    let state = if config.daemon.read_only {
        match remanence_api::ApiState::new_with_config(index, &config) {
            Ok(state) => state,
            Err(error) => {
                stderr_message!("error: replay checkpoint journals: {error}");
                return ExitCode::from(1);
            }
        }
    } else {
        let report = match remanence_library::discover() {
            Ok(report) => report,
            Err(error) => {
                stderr_message!("error: discover libraries: {error}");
                return ExitCode::from(1);
            }
        };
        for warning in &report.warnings {
            if let Some(message) = remanence_library::drive_mapping_message(warning)
                .or_else(|| warning.informational_message())
            {
                stderr_message!("rem-daemon: {message}");
            }
        }
        let mut policy = remanence_library::StaticAllowlist::new(
            config.libraries.iter().map(|l| l.serial.clone()),
        );
        for library in &config.libraries {
            if library.allow_derived_drive_identity {
                policy = policy.with_derived_allowed(library.serial.clone());
            }
        }
        let spool_dir = config.daemon.spool_dir_or_default();
        if let Err(error) = create_private_spool_dir(&spool_dir) {
            stderr_message!("error: create spool dir {}: {error}", spool_dir.display());
            return ExitCode::from(1);
        }
        let reconciliation = match reconcile_spool_orphans(&spool_dir) {
            Ok(evidence) => evidence,
            Err(error) => {
                stderr_message!(
                    "error: reconcile append spool {} before accepting writes: {error}",
                    spool_dir.display()
                );
                return ExitCode::from(1);
            }
        };
        if !reconciliation.is_empty() {
            stderr_message!(
                "rem-daemon: append spool orphan reconciliation spool_dir={} removed_count={} removed_bytes={} evidence={}",
                spool_dir.display(),
                reconciliation.len(),
                reconciliation
                    .iter()
                    .fold(0u64, |total, item| total.saturating_add(item.size_bytes)),
                format_spool_orphan_evidence(&reconciliation),
            );
        }
        let spool_budget = match resolve_spool_budget(&config.daemon, &spool_dir) {
            Ok(budget) => budget,
            Err(error) => {
                stderr_message!(
                    "error: configure spool dir {}: {error}",
                    spool_dir.display()
                );
                return ExitCode::from(1);
            }
        };
        if spool_budget.is_tmpfs {
            stderr_message!(
                "rem-daemon: tmpfs append spool {} effective_budget_bytes={} available_ram_budget_bytes={}",
                spool_dir.display(),
                spool_budget.effective_bytes,
                spool_budget.available_bytes,
            );
        }
        let spool_kind = spool_kind(&spool_budget, config.daemon.spool_disk_reserve);
        let state = match remanence_api::ApiState::with_drive_pool(
            index,
            &config,
            report,
            policy,
            spool_dir.clone(),
            spool_budget.effective_bytes,
        ) {
            Ok(state) => state,
            Err(error) => {
                stderr_message!("error: start drive pool: {error}");
                return ExitCode::from(1);
            }
        };
        let state = state.with_local_source_roots(
            local_source_roots.expect("writable startup checked the roots"),
        );
        let state = apply_spool_kind(state, spool_kind, &spool_dir, spool_budget.available_bytes);
        if !config.daemon.local_source_roots.is_empty() {
            stderr_message!(
                "{}",
                local_source_success_line(&config.daemon.local_source_roots, &spool_dir)
            );
        }
        state
    };

    let state = state.with_foreign_formats(foreign_formats);

    let tls_listener = match (&config.daemon.listen, &config.daemon.tls) {
        (Some(listen), Some(tls)) => {
            let addr = match listen.parse() {
                Ok(addr) => addr,
                Err(error) => {
                    stderr_message!("error: parse daemon.listen {listen:?}: {error}");
                    return ExitCode::from(1);
                }
            };
            let tls = match crate::load_server_tls(tls) {
                Ok(tls) => tls,
                Err(error) => {
                    stderr_message!("error: load daemon TLS material: {error}");
                    return ExitCode::from(1);
                }
            };
            Some(crate::TlsListener { addr, tls })
        }
        _ => None,
    };

    if let Some(listener) = &tls_listener {
        stderr_message!(
            "rem-daemon: configured mTLS listener on tcp:{}",
            listener.addr
        );
    }
    stderr_message!(
        "rem-daemon: serving local Layer 5 API on unix:{}",
        socket_path.display()
    );
    let shutdown = match shutdown_signal(state.clone()) {
        Ok(shutdown) => shutdown,
        Err(error) => {
            stderr_message!("error: install shutdown signal handlers: {error}");
            return ExitCode::from(1);
        }
    };
    match crate::serve(state, &socket_path, tls_listener, shutdown).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            stderr_message!("error: serve: {error}");
            ExitCode::from(1)
        }
    }
}

/// Format the library admission refusal for the operator at the process boundary.
fn library_open_refusal(
    paths: &remanence_state::StatePaths,
    error: &impl std::fmt::Display,
) -> String {
    let mut message = format!("error: open library authority: {error}");
    if let Some(hint) = remanence_state::ambiguity_recovery::startup_hint(paths) {
        message.push('\n');
        message.push_str(&hint);
    }
    message
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(|| BestEffortWriter(std::io::stderr()))
        .json()
        .flatten_event(true)
        .try_init();
}

#[cfg(test)]
mod signal_tests {
    use super::*;

    fn signal_state() -> (tempfile::TempDir, remanence_api::ApiState) {
        let dir = tempfile::tempdir().unwrap();
        let state = remanence_api::ApiState::new(
            remanence_state::projector::open(dir.path().join("state.sqlite")).unwrap(),
        );
        (dir, state)
    }

    /// Complete the shutdown notification with a closed pty master in a child process.
    #[test]
    fn closed_stderr_does_not_panic_shutdown() {
        const CHILD: &str = "REM_TEST_CLOSED_STDERR";
        if std::env::var_os(CHILD).is_some() {
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            runtime.block_on(async {
                // Supply the notification directly; signal delivery has separate coverage.
                let (_dir, state) = signal_state();
                let shutdown = report_shutdown_signal(std::future::ready("SIGHUP"), state);
                let (mut master, mut slave) = (-1, -1);
                // SAFETY: both output pointers are valid; null selects default pty settings.
                assert_eq!(
                    unsafe {
                        libc::openpty(
                            &mut master,
                            &mut slave,
                            std::ptr::null_mut(),
                            std::ptr::null(),
                            std::ptr::null(),
                        )
                    },
                    0,
                    "open terminal pair"
                );
                // SAFETY: this isolated child owns these descriptors. Closing the master
                // hangs up stderr's slave without changing the parent test's terminal.
                unsafe {
                    assert_eq!(libc::dup2(slave, 2), 2);
                    assert_eq!(libc::close(slave), 0);
                    assert_eq!(libc::close(master), 0);
                }
                let error = std::io::stderr()
                    .write_all(b"terminal probe")
                    .expect_err("pty is closed");
                assert_eq!(error.raw_os_error(), Some(libc::EIO));
                init_tracing();
                tracing::error!("cartridge stays unthreaded in the drive");
                stderr_message!("error: cartridge stays unthreaded in the drive");
                tokio::time::timeout(std::time::Duration::from_secs(5), shutdown)
                    .await
                    .expect("shutdown resolves with closed stderr");
            });
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "entry::signal_tests::closed_stderr_does_not_panic_shutdown",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .expect("run isolated shutdown test");
        assert!(output.status.success(), "child fails: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "child runs the shutdown test: {output:?}"
        );
    }

    /// Exercise each real termination signal in an isolated daemon test process.
    /// Admission must already be closed when notification returns, before
    /// serve() starts session closing or transport draining.
    #[test]
    fn shutdown_gate_sigterm_and_sigint_close_admission() {
        const CHILD: &str = "REM_TEST_SHUTDOWN_ADMISSION_SIGNAL";
        if let Ok(signal) = std::env::var(CHILD) {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                use remanence_api::pb::library_service_server::LibraryService;
                let (_dir, state) = signal_state();
                let signal: i32 = signal.parse().unwrap();
                // Exercise the production notification callback with an actual
                // received signal. sigwait avoids the sandbox's denied Unix
                // socket send in Tokio's notifier; SIGHUP tests that notifier.
                // SAFETY: only this isolated child's calling thread is masked;
                // raise targets it, sigwait consumes it, and its mask is restored.
                unsafe {
                    let mut signals = std::mem::zeroed();
                    let mut previous = std::mem::zeroed();
                    assert_eq!(libc::sigemptyset(&mut signals), 0);
                    assert_eq!(libc::sigaddset(&mut signals, signal), 0);
                    assert_eq!(
                        libc::pthread_sigmask(libc::SIG_BLOCK, &signals, &mut previous),
                        0
                    );
                    assert_eq!(libc::raise(signal), 0);
                    let mut received = 0;
                    assert_eq!(libc::sigwait(&signals, &mut received), 0);
                    assert_eq!(received, signal);
                    assert_eq!(
                        libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut()),
                        0
                    );
                }
                report_shutdown_signal(
                    std::future::ready(if signal == libc::SIGTERM {
                        "SIGTERM"
                    } else {
                        "SIGINT"
                    }),
                    state.clone(),
                )
                .await;
                let error = state
                    .library_service()
                    .resume_media_readiness(tonic::Request::new(
                        remanence_api::pb::ResumeMediaReadinessRequest {
                            operation_id: uuid::Uuid::new_v4().as_bytes().to_vec(),
                            timeout_seconds: 1,
                            poll_interval_seconds: 1,
                        },
                    ))
                    .await
                    .unwrap_err();
                assert_eq!(
                    error.code(),
                    tonic::Code::Unavailable,
                    "signal must close admission before returning"
                );
                assert_eq!(error.metadata().get("remanence-shutdown").unwrap(), "true");
                state.shutdown_drive_pool().await.unwrap();
            });
            return;
        }
        for signal in [libc::SIGTERM, libc::SIGINT] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "entry::signal_tests::shutdown_gate_sigterm_and_sigint_close_admission",
                    "--nocapture",
                ])
                .env(CHILD, signal.to_string())
                .output()
                .unwrap();
            assert!(output.status.success(), "signal {signal}: {output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
    }

    /// A hung-up pty reports EIO rather than a short successful write.
    #[test]
    fn tracing_writer_tolerates_terminal_eio() {
        struct HungUp;
        impl Write for HungUp {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from_raw_os_error(libc::EIO))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::from_raw_os_error(libc::EIO))
            }
        }
        let mut writer = BestEffortWriter(HungUp);
        writer.write_all(b"shutdown error").expect("ignore EIO");
        writer.flush().expect("ignore flush EIO");
        let subscriber = tracing_subscriber::fmt()
            .with_writer(|| BestEffortWriter(HungUp))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!("cartridge stays unthreaded in the drive");
        });
    }

    #[tokio::test]
    async fn sighup_requests_the_graceful_shutdown() {
        let (_dir, state) = signal_state();
        let shutdown = shutdown_signal(state).expect("install shutdown signal handlers");
        // SAFETY: raise has no memory-safety preconditions. The handlers
        // installed above replace the default SIGHUP action for the rest of
        // the process, so the signal reaches the shutdown future instead of
        // ending the test process.
        let raised = unsafe { libc::raise(libc::SIGHUP) };
        assert_eq!(raised, 0, "raise SIGHUP");
        tokio::time::timeout(std::time::Duration::from_secs(5), shutdown)
            .await
            .expect("SIGHUP resolves the graceful shutdown future");
    }
}

#[cfg(test)]
mod argument_tests {
    use super::*;
    use clap::error::ErrorKind;

    #[test]
    fn version_flag_exits_without_loading_configuration() {
        let error = Args::try_parse_from(["rem-daemon", "--version"])
            .expect_err("--version exits after printing the package version");
        assert_eq!(error.kind(), ErrorKind::DisplayVersion);
        assert!(
            error.to_string().contains(env!("CARGO_PKG_VERSION")),
            "version output must contain the package version: {error}"
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SpoolBudget {
    effective_bytes: u64,
    available_bytes: u64,
    is_tmpfs: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SpoolFilesystemInfo {
    is_tmpfs: bool,
    available_bytes: u64,
}

#[derive(Debug, PartialEq, Eq)]
struct SpoolOrphanEvidence {
    name: String,
    size_bytes: u64,
    modified_unix_seconds: Option<u64>,
}

/// Remove only daemon-owned UUID-named append spools left by an unclean exit.
/// This runs before budget discovery so tmpfs capacity is re-accounted after
/// orphan removal and before the API can accept a write stream.
fn reconcile_spool_orphans(path: &Path) -> std::io::Result<Vec<SpoolOrphanEvidence>> {
    let mut evidence = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(uuid_text) = name
            .strip_prefix("spool-")
            .and_then(|rest| rest.strip_suffix(".bin"))
        else {
            continue;
        };
        if !is_canonical_uuid(uuid_text) {
            continue;
        }
        let metadata = entry.metadata()?;
        let modified_unix_seconds = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs());
        evidence.push(SpoolOrphanEvidence {
            name: name.to_string(),
            size_bytes: metadata.len(),
            modified_unix_seconds,
        });
    }
    evidence.sort_by(|left, right| left.name.cmp(&right.name));
    if !evidence.is_empty() {
        stderr_message!(
            "rem-daemon: append spool orphan evidence spool_dir={} orphan_count={} orphan_bytes={} action=remove_before_budget_reaccount evidence={}",
            path.display(),
            evidence.len(),
            evidence
                .iter()
                .fold(0u64, |total, item| total.saturating_add(item.size_bytes)),
            format_spool_orphan_evidence(&evidence),
        );
    }
    for item in &evidence {
        std::fs::remove_file(path.join(&item.name))?;
    }
    Ok(evidence)
}

fn is_canonical_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'),
        })
}

fn format_spool_orphan_evidence(evidence: &[SpoolOrphanEvidence]) -> String {
    evidence
        .iter()
        .map(|item| {
            format!(
                "{}:{}:{}",
                item.name,
                item.size_bytes,
                item.modified_unix_seconds
                    .map(|seconds| seconds.to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn create_private_spool_dir(path: &Path) -> std::io::Result<()> {
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() {
            let target = std::fs::read_link(path)?;
            let resolved = resolve_symlink_target(path, &target);
            let target_metadata = std::fs::metadata(&resolved).map_err(|err| {
                std::io::Error::new(
                    err.kind(),
                    format!(
                        "spool dir symlink {} -> {} is dangling or inaccessible: {err}",
                        path.display(),
                        target.display()
                    ),
                )
            })?;
            if !target_metadata.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "spool dir symlink {} -> {} targets a non-directory",
                        path.display(),
                        target.display()
                    ),
                ));
            }
        }
    }
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn resolve_symlink_target(link: &Path, target: &Path) -> PathBuf {
    if target.is_absolute() {
        target.to_path_buf()
    } else {
        link.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join(target)
    }
}

/// How the append spool is limited, decided once from the kind of its filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpoolKind {
    /// tmpfs or ramfs: a budget and the I/O memory ceiling, as before.
    Memory,
    /// Any other filesystem: its free space less the configured reserve.
    Disk { reserve_bytes: u64 },
}

fn spool_kind(budget: &SpoolBudget, spool_disk_reserve: u64) -> SpoolKind {
    if budget.is_tmpfs {
        SpoolKind::Memory
    } else {
        SpoolKind::Disk {
            reserve_bytes: spool_disk_reserve,
        }
    }
}

/// Tell the state its spool is on a disk, where the kind of the filesystem is read.
fn apply_spool_kind(
    state: remanence_api::ApiState,
    kind: SpoolKind,
    spool_dir: &Path,
    available_bytes: u64,
) -> remanence_api::ApiState {
    let SpoolKind::Disk { reserve_bytes } = kind else {
        return state;
    };
    #[cfg(target_os = "linux")]
    {
        stderr_message!(
            "rem-daemon: disk append spool {} free_bytes={} spool_disk_reserve_bytes={}",
            spool_dir.display(),
            available_bytes,
            reserve_bytes,
        );
        state.with_disk_spool(reserve_bytes, spool_free_bytes)
    }
    // Off Linux `spool_filesystem_info` reads nothing and reports "not tmpfs" for every
    // spool, so the kind is unknown there and the spool keeps the memory rules.
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (reserve_bytes, spool_dir, available_bytes);
        state
    }
}

/// Free space of the filesystem that holds the spool directory, for a disk spool's admission.
#[cfg(target_os = "linux")]
fn spool_free_bytes(spool_dir: &Path) -> std::io::Result<u64> {
    spool_filesystem_info(spool_dir).map(|info| info.available_bytes)
}

fn resolve_spool_budget(
    config: &remanence_state::DaemonConfig,
    spool_dir: &Path,
) -> std::io::Result<SpoolBudget> {
    let info = spool_filesystem_info(spool_dir)?;
    effective_spool_budget(
        remanence_api::APPEND_SPOOL_MAX_BYTES,
        config.spool_tmpfs_ram_budget,
        config.io_memory_ceiling,
        info,
    )
    .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))
}

fn effective_spool_budget(
    default_bytes: u64,
    configured_tmpfs_budget: Option<u64>,
    io_memory_ceiling: u64,
    info: SpoolFilesystemInfo,
) -> Result<SpoolBudget, String> {
    if !info.is_tmpfs {
        return Ok(SpoolBudget {
            effective_bytes: default_bytes.min(io_memory_ceiling),
            available_bytes: info.available_bytes,
            is_tmpfs: false,
        });
    }
    let acknowledged = configured_tmpfs_budget.ok_or_else(|| {
        "daemon.spool_tmpfs_ram_budget is required when daemon.spool_dir resolves to tmpfs"
            .to_string()
    })?;
    let effective = default_bytes.min(acknowledged).min(io_memory_ceiling);
    if effective == 0 {
        return Err(
            "daemon.spool_dir resolves to tmpfs but no RAM budget is currently available"
                .to_string(),
        );
    }
    Ok(SpoolBudget {
        effective_bytes: effective,
        available_bytes: info.available_bytes,
        is_tmpfs: true,
    })
}

#[cfg(target_os = "linux")]
fn spool_filesystem_info(path: &Path) -> std::io::Result<SpoolFilesystemInfo> {
    let stats = nix::sys::statfs::statfs(path).map_err(std::io::Error::from)?;
    let fs_type = stats.filesystem_type().0 as u64;
    const TMPFS_MAGIC: u64 = 0x0102_1994;
    const RAMFS_MAGIC: u64 = 0x8584_58F6;
    let is_tmpfs = matches!(fs_type, TMPFS_MAGIC | RAMFS_MAGIC);
    let fs_available = (stats.blocks_available() as u128)
        .saturating_mul(stats.block_size() as u128)
        .min(u128::from(u64::MAX)) as u64;
    let available_bytes = if is_tmpfs {
        read_mem_available_bytes()
            .map(|mem_available| mem_available.min(fs_available))
            .unwrap_or(fs_available)
    } else {
        fs_available
    };
    Ok(SpoolFilesystemInfo {
        is_tmpfs,
        available_bytes,
    })
}

#[cfg(not(target_os = "linux"))]
fn spool_filesystem_info(_path: &Path) -> std::io::Result<SpoolFilesystemInfo> {
    Ok(SpoolFilesystemInfo {
        is_tmpfs: false,
        available_bytes: remanence_api::APPEND_SPOOL_MAX_BYTES,
    })
}

#[cfg(target_os = "linux")]
fn read_mem_available_bytes() -> Option<u64> {
    parse_mem_available_bytes(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

#[cfg(target_os = "linux")]
fn parse_mem_available_bytes(text: &str) -> Option<u64> {
    let line = text
        .lines()
        .find(|line| line.trim_start().starts_with("MemAvailable:"))?;
    let mut parts = line.split_whitespace();
    let _label = parts.next()?;
    let kb = parts.next()?.parse::<u64>().ok()?;
    kb.checked_mul(1024)
}

fn warn_io_memory_sanity(ceiling: u64) {
    #[cfg(target_os = "linux")]
    {
        if let Some(available) = read_mem_available_bytes() {
            if ceiling > available {
                stderr_message!(
                    "rem-daemon: warning daemon.io_memory_ceiling={ceiling} exceeds startup MemAvailable={available}; the fixed ceiling remains authoritative"
                );
            }
        }
    }
    #[cfg(unix)]
    {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` points to writable storage of the exact type required
        // by `getrlimit`; the call does not retain the pointer.
        if unsafe { libc::getrlimit(libc::RLIMIT_MEMLOCK, &mut limit) } == 0
            && limit.rlim_cur != libc::RLIM_INFINITY
            && ceiling > limit.rlim_cur
        {
            stderr_message!(
                "rem-daemon: warning daemon.io_memory_ceiling={ceiling} exceeds LimitMEMLOCK={}; reads fall back to unlocked buffers when minimum read reservoirs cannot be locked",
                limit.rlim_cur
            );
        }
    }
}

/// Describe the configured roots only after the spool kind has been applied.
fn local_source_success_line(roots: &[std::path::PathBuf], spool: &Path) -> String {
    format!(
        "rem-daemon: local source roots {} on the spool filesystem of {}",
        roots
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join(","),
        spool.display(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T5 checks whole startup messages without invoking any mutating startup step.
    #[cfg(target_os = "linux")]
    #[test]
    fn local_source_startup_refusals_preserve_the_filesystem() {
        use remanence_api::LocalSourceRoots;
        use std::os::unix::fs::{symlink, PermissionsExt};
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let spool = base.join("spool");
        let root = base.join("source");
        std::fs::create_dir(&spool).unwrap();
        std::fs::create_dir(&root).unwrap();
        let refuse = |roots: &[std::path::PathBuf], spool: &Path, blamed: &Path, reason: &str| {
            let error = LocalSourceRoots::open_and_check(roots, spool).unwrap_err();
            assert_eq!(
                error,
                format!(
                    "error: configure local source root {} for the spool {}: {reason}",
                    blamed.display(),
                    spool.display()
                )
            );
            println!("T5 {error}");
        };
        let regular = base.join("regular");
        std::fs::write(&regular, b"unchanged").unwrap();
        LocalSourceRoots::open_and_check(&[], &regular.join("unresolvable")).unwrap();
        refuse(
            std::slice::from_ref(&regular),
            &spool,
            &regular,
            "not a directory",
        );
        let absent = base.join("absent");
        let missing_error = std::fs::metadata(&absent).unwrap_err();
        refuse(
            std::slice::from_ref(&absent),
            &spool,
            &absent,
            &format!("not an existing directory: {missing_error}"),
        );
        refuse(
            std::slice::from_ref(&spool),
            &spool,
            &spool,
            "overlaps the spool",
        );
        refuse(&[base.to_path_buf()], &spool, base, "overlaps the spool");
        let inside = spool.join("inside");
        std::fs::create_dir(&inside).unwrap();
        refuse(
            std::slice::from_ref(&inside),
            &spool,
            &inside,
            "overlaps the spool",
        );

        let other = base.join("other");
        std::fs::create_dir(&other).unwrap();
        let lexical_other = root.join("../other");
        refuse(
            &[root.clone(), lexical_other.clone()],
            &spool,
            &lexical_other,
            &format!("overlaps the local source root {}", root.display()),
        );
        let alias = base.join("alias");
        symlink(&root, &alias).unwrap();
        refuse(
            &[root.clone(), alias.clone()],
            &spool,
            &alias,
            &format!("overlaps the local source root {}", root.display()),
        );

        // The configured spool path is disjoint; its existing symlink ancestor
        // resolves beneath the root, and the still absent suffix must stay absent.
        let sentinel = root.join("sentinel");
        std::fs::write(&sentinel, b"root content").unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o750)).unwrap();
        let before_mode = std::fs::metadata(&root).unwrap().permissions().mode();
        let before_entries = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        let future_spool = alias.join("absent/spool");
        refuse(
            std::slice::from_ref(&root),
            &future_spool,
            &root,
            "overlaps the spool",
        );
        assert!(!root.join("absent").exists());
        assert_eq!(
            std::fs::metadata(&root).unwrap().permissions().mode(),
            before_mode
        );
        assert_eq!(
            std::fs::read_dir(&root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>(),
            before_entries
        );
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"root content");

        let owned = spool.join("spool-01234567-89ab-cdef-0123-456789abcdef.bin");
        std::fs::write(&owned, b"caller content").unwrap();
        std::fs::set_permissions(&spool, std::fs::Permissions::from_mode(0o750)).unwrap();
        let before_mode = std::fs::metadata(&spool).unwrap().permissions().mode();
        refuse(
            std::slice::from_ref(&spool),
            &spool,
            &spool,
            "overlaps the spool",
        );
        assert_eq!(
            std::fs::metadata(&spool).unwrap().permissions().mode(),
            before_mode
        );
        assert_eq!(std::fs::read(&owned).unwrap(), b"caller content");

        LocalSourceRoots::open_and_check(std::slice::from_ref(&root), &spool).unwrap();
        LocalSourceRoots::open_and_check(std::slice::from_ref(&root), &base.join("new/spool"))
            .unwrap();
        assert!(!base.join("new").exists());
        assert_eq!(
            local_source_success_line(&[root.clone(), other.clone()], &spool),
            format!(
                "rem-daemon: local source roots {},{} on the spool filesystem of {}",
                root.display(),
                other.display(),
                spool.display()
            )
        );
        refuse(
            std::slice::from_ref(&root),
            &base.join("missing/../spool"),
            &root,
            "cannot resolve the spool's path: parent component",
        );
        let dangling = base.join("dangling");
        symlink(base.join("nowhere"), &dangling).unwrap();
        let error = std::fs::canonicalize(&dangling).unwrap_err();
        refuse(
            std::slice::from_ref(&root),
            &dangling,
            &root,
            &format!("cannot resolve the spool's path: {error}"),
        );
        // FR1: a symlinked ancestor gives the spool a second spelling. These
        // production calls preserve full diagnostics and every fixture endpoint.
        {
            use std::os::unix::fs::MetadataExt;
            let tree = base.join("fr1-tree");
            let nested = tree.join("nested");
            std::fs::create_dir_all(&nested).unwrap();
            let alias = base.join("fr1-alias");
            symlink(&tree, &alias).unwrap();
            let sentinel = tree.join("spool-11234567-89ab-cdef-0123-456789abcdef.bin");
            std::fs::write(&sentinel, b"FR1 caller sentinel").unwrap();
            std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o750)).unwrap();
            let identity = |path: &Path| {
                let m = std::fs::metadata(path).unwrap();
                (m.dev(), m.ino())
            };
            let snapshot = || {
                let m = std::fs::metadata(&tree).unwrap();
                let mut entries = std::fs::read_dir(&tree)
                    .unwrap()
                    .map(|e| e.unwrap().file_name())
                    .collect::<Vec<_>>();
                entries.sort();
                (
                    identity(&tree),
                    identity(&sentinel),
                    m.mode(),
                    entries,
                    std::fs::read(&sentinel).unwrap(),
                )
            };
            assert_eq!(identity(&tree), identity(&alias));
            assert_eq!(identity(&tree), identity(&alias.join("nested/..")));
            let before = snapshot();
            for (root, spool) in [
                (tree.clone(), alias.clone()),
                (tree.clone(), alias.join("nested")),
                (nested.clone(), alias.clone()),
                (tree.clone(), alias.join("missing/spool")),
            ] {
                println!(
                    "FR1 T5 root={} spool={} root_identity={:?} existing_spool_identity={:?}",
                    root.display(),
                    spool.display(),
                    identity(&root),
                    std::fs::metadata(&spool).ok().map(|m| (m.dev(), m.ino()))
                );
                refuse(
                    std::slice::from_ref(&root),
                    &spool,
                    &root,
                    "overlaps the spool",
                );
                assert_eq!(snapshot(), before);
            }
            // The held existing spool parent contains the root, but an absent
            // spool suffix cannot itself contain that existing sibling root.
            LocalSourceRoots::open_and_check(
                std::slice::from_ref(&nested),
                &alias.join("missing/spool"),
            )
            .unwrap();
            assert!(!tree.join("missing").exists());
            assert_eq!(snapshot(), before);
            refuse(
                &[tree.clone(), alias.clone()],
                &spool,
                &alias,
                &format!("overlaps the local source root {}", tree.display()),
            );
            assert_eq!(snapshot(), before);
            let folded = base.join("FR1-CaseFold");
            let folded_alias = base.join("fr1-casefold");
            std::fs::create_dir(&folded).unwrap();
            if folded_alias.is_dir() {
                assert_eq!(identity(&folded), identity(&folded_alias));
                let a = std::fs::canonicalize(&folded).unwrap();
                let b = std::fs::canonicalize(&folded_alias).unwrap();
                if !a.starts_with(&b) && !b.starts_with(&a) {
                    refuse(
                        std::slice::from_ref(&folded),
                        &folded_alias,
                        &folded,
                        "overlaps the spool",
                    );
                } else {
                    println!("SKIP FR1 genuine disjoint resolved alias: filesystem resolves case to the same spelling");
                }
            } else {
                println!("SKIP FR1 genuine case-fold alias: fixture filesystem is case-sensitive; use isolated real-handle controlled-spelling witness");
            }
        }
    }

    /// T5's real cross-device case is optional when the sandbox cannot create there.
    #[cfg(target_os = "linux")]
    #[test]
    fn local_source_startup_refuses_another_filesystem() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().unwrap();
        let spool = temp.path().join("spool");
        std::fs::create_dir(&spool).unwrap();
        let other = match tempfile::Builder::new()
            .prefix("swr2ip-t5-")
            .tempdir_in("/dev/shm")
        {
            Ok(other) => other,
            Err(error) => {
                println!("SKIP T5 /dev/shm: absent or not writable: {error}");
                return;
            }
        };
        if std::fs::metadata(other.path()).unwrap().dev()
            == std::fs::metadata(&spool).unwrap().dev()
        {
            println!("SKIP T5 /dev/shm: on the spool's device");
            return;
        }
        let error =
            remanence_api::LocalSourceRoots::open_and_check(&[other.path().to_path_buf()], &spool)
                .unwrap_err();
        assert_eq!(
            error,
            format!(
                "error: configure local source root {} for the spool {}: not on the spool's mount",
                other.path().display(),
                spool.display()
            )
        );
        println!("T5 {error}");
    }

    #[test]
    fn startup_reconciliation_removes_owned_orphans_and_preserves_foreign_files() {
        let temp = tempfile::Builder::new()
            .prefix("rem-daemon-spool-reconcile")
            .tempdir()
            .expect("tempdir");
        let owned_name = "spool-01234567-89ab-cdef-0123-456789abcdef.bin";
        let owned = temp.path().join(owned_name);
        std::fs::write(&owned, b"orphan payload").expect("write owned orphan");
        let foreign_names = [
            "spool-not-a-uuid.bin",
            "spool-01234567-89AB-CDEF-0123-456789ABCDEF.bin",
            "spool-01234567-89ab-cdef-0123-456789abcdef.bin.keep",
            "operator-notes.txt",
        ];
        for name in foreign_names {
            std::fs::write(temp.path().join(name), b"foreign").expect("write foreign file");
        }

        let evidence = reconcile_spool_orphans(temp.path()).expect("reconcile orphans");

        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0].name, owned_name);
        assert_eq!(evidence[0].size_bytes, 14);
        assert!(!owned.exists(), "owned orphan must be removed");
        for name in foreign_names {
            assert!(
                temp.path().join(name).exists(),
                "foreign file {name} must be preserved"
            );
        }
        let formatted = format_spool_orphan_evidence(&evidence);
        assert!(formatted.contains(owned_name));
        assert!(formatted.contains(":14:"));
    }

    #[cfg(unix)]
    #[test]
    fn startup_reconciliation_does_not_follow_owned_named_symlinks() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::Builder::new()
            .prefix("rem-daemon-spool-reconcile-link")
            .tempdir()
            .expect("tempdir");
        let target = temp.path().join("foreign-target");
        std::fs::write(&target, b"foreign").expect("write target");
        let link = temp
            .path()
            .join("spool-01234567-89ab-cdef-0123-456789abcdef.bin");
        symlink(&target, &link).expect("create symlink");

        let evidence = reconcile_spool_orphans(temp.path()).expect("reconcile orphans");

        assert!(evidence.is_empty());
        assert!(link.exists(), "foreign symlink must be untouched");
        assert_eq!(std::fs::read(target).expect("read target"), b"foreign");
    }

    #[cfg(unix)]
    #[test]
    fn create_private_spool_dir_reports_dangling_symlink_target() {
        let temp = tempfile::Builder::new()
            .prefix("rem-daemon-spool-link")
            .tempdir()
            .expect("tempdir");
        let link = temp.path().join("spool");
        let target = Path::new("missing-target");
        std::os::unix::fs::symlink(target, &link).expect("symlink");

        let err = create_private_spool_dir(&link).expect_err("dangling symlink must fail");
        let message = err.to_string();
        assert!(message.contains("dangling"), "{message}");
        assert!(message.contains(&link.display().to_string()), "{message}");
        assert!(message.contains(&target.display().to_string()), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn create_private_spool_dir_accepts_valid_symlink_target() {
        let temp = tempfile::Builder::new()
            .prefix("rem-daemon-spool-link-ok")
            .tempdir()
            .expect("tempdir");
        let target = temp.path().join("ram-spool");
        std::fs::create_dir(&target).expect("target dir");
        let link = temp.path().join("spool");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");

        create_private_spool_dir(&link).expect("valid symlink target works");
        assert!(target.is_dir());
    }

    #[test]
    fn tmpfs_spool_budget_requires_acknowledgment_but_not_memavailable_authority() {
        let info = SpoolFilesystemInfo {
            is_tmpfs: true,
            available_bytes: 2 * 1024 * 1024,
        };
        let err = effective_spool_budget(64 * 1024 * 1024, None, 32 * 1024 * 1024, info)
            .expect_err("tmpfs budget ack required");
        assert!(err.contains("daemon.spool_tmpfs_ram_budget"), "{err}");

        let budget = effective_spool_budget(
            64 * 1024 * 1024,
            Some(8 * 1024 * 1024),
            32 * 1024 * 1024,
            info,
        )
        .expect("budget");
        assert_eq!(budget.effective_bytes, 8 * 1024 * 1024);
        assert_eq!(budget.available_bytes, 2 * 1024 * 1024);
        assert!(budget.is_tmpfs);
    }

    #[test]
    fn non_tmpfs_spool_budget_uses_default_without_acknowledgment() {
        let budget = effective_spool_budget(
            64 * 1024 * 1024,
            None,
            32 * 1024 * 1024,
            SpoolFilesystemInfo {
                is_tmpfs: false,
                available_bytes: 512,
            },
        )
        .expect("non-tmpfs budget");
        assert_eq!(budget.effective_bytes, 32 * 1024 * 1024);
        assert!(!budget.is_tmpfs);
    }

    #[test]
    fn spool_kind_is_memory_on_tmpfs_and_disk_with_the_configured_reserve_elsewhere() {
        let tmpfs = SpoolBudget {
            effective_bytes: 64 * 1024 * 1024,
            available_bytes: 512,
            is_tmpfs: true,
        };
        assert_eq!(spool_kind(&tmpfs, 7 * 1024 * 1024), SpoolKind::Memory);

        let disk = SpoolBudget {
            is_tmpfs: false,
            ..tmpfs
        };
        assert_eq!(
            spool_kind(&disk, 7 * 1024 * 1024),
            SpoolKind::Disk {
                reserve_bytes: 7 * 1024 * 1024
            }
        );
        assert_eq!(spool_kind(&disk, 0), SpoolKind::Disk { reserve_bytes: 0 });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parses_mem_available_from_proc_meminfo() {
        let text = "MemTotal: 1000 kB\nMemAvailable: 12345 kB\n";
        assert_eq!(parse_mem_available_bytes(text), Some(12_641_280));
    }
}

#[cfg(test)]
mod ambiguity_recovery_tests {
    use super::*;
    #[test]
    fn fx1_t10_daemon_refusal_carries_recovery_guidance() {
        for damaged in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let config = root.path().join("config.toml");
            std::fs::write(&config,format!("[daemon]\ndefault_idle_timeout_seconds = 1800\nread_only = false\nstate_dir = \"{0}/state\"\n[journal]\ndir = \"{0}/journals\"\nrequire_trusted_volume = false\n[audit]\ndir = \"{0}/audit\"\n[index]\nsqlite_path = \"{0}/index.sqlite\"\n[cache]\ntape_catalog_dir = \"{0}/cache\"\n",root.path().display())).unwrap();
            let state = remanence_state::StateHandle::open_from_config_file(&config).unwrap();
            let paths = state.paths().clone();
            drop(state);
            let damage_location = if damaged {
                let segment = std::fs::read_dir(&paths.audit_dir)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .find(|p| p.extension().is_some_and(|e| e == "remlib"))
                    .unwrap();
                let mut bytes = std::fs::read(&segment).unwrap();
                let end = bytes.len() - 1;
                bytes[end] ^= 1;
                std::fs::write(&segment, bytes).unwrap();
                let inspection = remanence_state::ambiguity_recovery::inspect(&config).unwrap();
                let refusal = &inspection["library_replay"]["refusal"];
                Some((
                    segment.file_name().unwrap().to_str().unwrap().to_string(),
                    refusal["offset"].as_u64().unwrap(),
                    refusal["sequence"].as_u64().unwrap(),
                ))
            } else {
                std::fs::write(paths.audit_dir.join("library-log.ambiguous"), b"").unwrap();
                None
            };
            let lease = std::sync::Arc::new(
                remanence_state::StateLockGuard::acquire(&paths.state_dir).unwrap(),
            );
            let error =
                remanence_state::library_runtime::LibraryRuntime::open(&paths, true, lease.clone())
                    .unwrap_err();
            let message = library_open_refusal(&paths, &error);
            if let Some((segment, offset, sequence)) = damage_location {
                assert!(message.contains("no repair in this release; reset-catalog refuses too; keep the state directory"),"{message}");
                assert!(
                    message
                        .contains(remanence_state::ambiguity_recovery::LIBRARY_LOG_REPAIR_DEFERRED),
                    "{message}"
                );
                assert!(message.contains(&segment), "{message}");
                assert!(message.contains(&format!("offset {offset}")), "{message}");
                assert!(
                    message.contains(&format!("sequence {sequence}")),
                    "{message}"
                );
            } else {
                assert!(
                    message.contains("rem-debug library-log recover --config"),
                    "{message}"
                );
                assert!(message.contains("library-log.ambiguous"), "{message}");
            }
        }
    }
}

/// Accept startup pool rules before constructing API state or admitting tape work.
fn accept_start_configuration(
    paths: &remanence_state::StatePaths,
    library: &remanence_state::library_runtime::LibraryRuntime,
    config: &remanence_state::RemConfig,
) -> Result<Vec<String>, String> {
    remanence_state::accept_configuration(
        paths,
        library,
        config,
        remanence_state::ConfigurationPass::Apply,
    )
    .map(|warnings| {
        warnings
            .into_iter()
            .filter_map(|warning| match warning {
                remanence_state::StateConfigWarning::TapePoolMoved {
                    tape,
                    barcode,
                    from,
                    to,
                    rule,
                } => Some(format!(
                    "rem-daemon: pool rules moved tape {tape} ({barcode}) from {} to {} (rule {})",
                    from.as_deref().unwrap_or("<unassigned>"),
                    to.as_deref().unwrap_or("<unassigned>"),
                    rule.as_deref().unwrap_or("<none>"),
                )),
                remanence_state::StateConfigWarning::TapePoolsWithoutRules { .. } => None,
            })
            .collect()
    })
    .map_err(|e| format!("error: pool rules: {e}"))
}

#[cfg(test)]
mod pool_rule_start_tests {
    use super::*;
    use remanence_state::{
        library_runtime::LibraryRuntime, StateHandle, StateLockGuard, StatePaths,
    };
    use std::sync::Arc;

    /// Service-start fixtures use only host logs and catalogue state, never a library device.
    fn service_pool_config(root: &Path, changed: bool) -> String {
        let pools = if changed {
            "[[tape_pools]]\nid = \"camera.copy-b\"\n"
        } else {
            "[[tape_pools]]\nid = \"camera.copy-a\"\n\n[[tape_pools]]\nid = \"camera.copy-b\"\n"
        };
        let rule = if changed {
            "camera.copy-b"
        } else {
            "camera.copy-a"
        };
        format!(
            r#"[daemon]
default_idle_timeout_seconds = 1800
read_only = false
state_dir = "{0}/state"
[journal]
dir = "{0}/journals"
require_trusted_volume = false
[audit]
dir = "{0}/audit"
[index]
sqlite_path = "{0}/index.sqlite"
[cache]
tape_catalog_dir = "{0}/cache"
{pools}
[[tape_pool_rules]]
prefix = "ACM"
pool_id = "{rule}"
"#,
            root.display()
        )
    }

    /// Provision a blank barcode-derived identity without publishing a native tape log.
    fn seed_service_pool_tape(root: &Path, config_path: &Path) -> (StatePaths, [u8; 16]) {
        std::fs::write(config_path, service_pool_config(root, false)).unwrap();
        let mut state = StateHandle::open_from_config_file(config_path).unwrap();
        let tape = [0x71; 16];
        state
            .provision_tape(remanence_state::ProvisionTapeInput {
                tape_uuid: tape,
                voltag: "ACM001L9".into(),
                block_size: 262144,
                parity: remanence_parity::ParityConfig::None,
                force: false,
            })
            .unwrap();
        (state.paths().clone(), tape)
    }

    /// Measure only library authority bytes, excluding lock and projection files.
    fn service_library_bytes(paths: &StatePaths) -> u64 {
        std::fs::read_dir(&paths.audit_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "remlib"))
            .map(|p| std::fs::metadata(p).unwrap().len())
            .sum()
    }

    /// D1: the service accepts the new configuration and moves blank tapes before selection.
    #[test]
    fn service_start_moves_blank_tape_and_removes_old_pool() {
        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("config.toml");
        let (paths, tape) = seed_service_pool_tape(root.path(), &config_path);
        std::fs::write(&config_path, service_pool_config(root.path(), true)).unwrap();
        let config = remanence_state::load_config(&config_path).unwrap();
        let lock = Arc::new(StateLockGuard::acquire(&paths.state_dir).unwrap());
        let library = LibraryRuntime::open(&paths, config.audit.fsync, lock).unwrap();
        let index = remanence_state::projector::open(&paths.sqlite_path)
            .unwrap()
            .with_library_runtime(library.clone());
        assert_eq!(accept_start_configuration(&paths, &library, &config).unwrap(), vec![format!(
            "rem-daemon: pool rules moved tape {} (ACM001L9) from camera.copy-a to camera.copy-b (rule ACM)", uuid::Uuid::from_bytes(tape))]);
        assert_eq!(
            library
                .tape_state(tape)
                .unwrap()
                .pool
                .as_ref()
                .map(|p| p.as_str()),
            Some("camera.copy-b")
        );
        let writer = index.write_handle();
        assert!(writer.get_tape_pool("camera.copy-a").unwrap().is_none());
        let tapes = writer
            .list_tapes(Some("camera.copy-b"), remanence_state::TapeKindFilter::Data)
            .unwrap();
        assert_eq!(tapes.len(), 1);
        assert_eq!(tapes[0].tape_uuid, tape.to_vec());
    }

    /// D2: unreadable native evidence refuses without appending; restoring the rule allows startup.
    #[test]
    fn service_start_refuses_dropped_log_until_rule_restored() {
        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("config.toml");
        let (paths, tape) = seed_service_pool_tape(root.path(), &config_path);
        std::fs::write(
            paths
                .journal_dir
                .join("tapes")
                .join(format!("{}.remtape", uuid::Uuid::from_bytes(tape).simple())),
            [0u8; 64],
        )
        .unwrap();
        std::fs::write(&config_path, service_pool_config(root.path(), true)).unwrap();
        let config = remanence_state::load_config(&config_path).unwrap();
        let lock = Arc::new(StateLockGuard::acquire(&paths.state_dir).unwrap());
        let library = LibraryRuntime::open(&paths, config.audit.fsync, lock)
            .expect("D2 premise: runtime must accept dropped native log fixture");
        let _index = remanence_state::projector::open(&paths.sqlite_path)
            .unwrap()
            .with_library_runtime(library.clone());
        let before = service_library_bytes(&paths);
        assert_eq!(accept_start_configuration(&paths, &library, &config).unwrap_err(), format!(
            "error: pool rules: tape pool assignment conflict: the barcode pool rules would move tapes that may hold data: tape {} (ACM001L9) recorded camera.copy-a derived camera.copy-b, unpinnable: tape log unreadable; restore the rule (and its pool, for \"recorded pool not configured\"), or pin each pinnable tape to its recorded pool with `rem tape assign-pool --tape UUID --pool RECORDED` (`--unassign` for <unassigned>) and start again", uuid::Uuid::from_bytes(tape)));
        assert_eq!(service_library_bytes(&paths), before);
        std::fs::write(&config_path, service_pool_config(root.path(), false)).unwrap();
        let restored = remanence_state::load_config(&config_path).unwrap();
        assert!(accept_start_configuration(&paths, &library, &restored)
            .unwrap()
            .is_empty());
        assert_eq!(service_library_bytes(&paths), before);
    }
}
