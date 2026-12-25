//! Bounded local process execution and streaming source fingerprints.
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use project_protocol::ProjectWriteErrorCode;

use super::budget::WorkspaceBudget;

#[derive(Clone)]
pub(crate) struct Cancellation {
    flag: Arc<AtomicBool>,
    deadline: Instant,
}
impl Cancellation {
    pub(crate) fn new(flag: Arc<AtomicBool>, deadline: Instant) -> Self {
        Self { flag, deadline }
    }
    pub(crate) fn fresh() -> Self {
        Self::new(
            Arc::new(AtomicBool::new(false)),
            Instant::now() + Duration::from_secs(30 * 60),
        )
    }
    pub(crate) fn stopped(&self) -> bool {
        self.flag.load(Ordering::Acquire) || Instant::now() >= self.deadline
    }
}
const PROBE_LIMIT: u64 = 1024 * 1024;
const MAX_ENTRIES: usize = 100_000;
const CLEANUP_GRACE: Duration = Duration::from_secs(2);
const CLEANUP_POLL_INTERVAL: Duration = Duration::from_millis(25);

pub(super) fn stopped(cancelled: &Cancellation) -> bool {
    cancelled.stopped()
}

fn command(executable: &Path, prefix_args: &[&str], workspace: &Path) -> Command {
    let mut command = Command::new(executable);
    // No shell, inherited user configuration, credentials or arbitrary UI env.
    command
        .current_dir(workspace)
        .env_clear()
        .stdin(Stdio::null());
    for key in ["SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    for key in ["TMP", "TEMP", "TMPDIR", "HOME", "USERPROFILE"] {
        command.env(key, workspace);
    }
    if !prefix_args.is_empty() {
        command
            .args(prefix_args)
            .env("PYTHONUTF8", "1")
            .env("PYTHONNOUSERSITE", "1");
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW prevents flashing a console window when spawning
        // converter binaries or isolated Python from the desktop host.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[cfg(windows)]
struct WindowsJobObject {
    handle: windows::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
// SAFETY: A Windows Job Object kernel handle is process-wide (not thread-affine),
// and `WindowsJobObject` holds exclusive ownership of the handle until `Drop`.
unsafe impl Send for WindowsJobObject {}

#[cfg(windows)]
impl WindowsJobObject {
    fn create_kill_on_close() -> io::Result<Self> {
        use std::ffi::c_void;
        use std::mem::size_of;
        use windows::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        // SAFETY: Passing `None` for security attributes and name creates an
        // anonymous job object with default security attributes.
        let handle = unsafe { CreateJobObjectW(None, None) }.map_err(io::Error::from)?;
        let job = Self { handle };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let info_len = u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
            .expect("JOBOBJECT_EXTENDED_LIMIT_INFORMATION size fits in u32");
        // SAFETY: `job.handle` is a valid job object handle owned by `job`,
        // `info` is an initialized `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` struct
        // matching `JobObjectExtendedLimitInformation`, and `info_len` is its byte size.
        unsafe {
            SetInformationJobObject(
                job.handle,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast::<c_void>(),
                info_len,
            )
        }
        .map_err(io::Error::from)?;
        Ok(job)
    }

    fn assign_process(&self, child: &Child) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::AssignProcessToJobObject;

        let process_handle = HANDLE(child.as_raw_handle());
        // SAFETY: `self.handle` is a valid job object handle owned by `self`,
        // and `process_handle` is borrowed from a live `std::process::Child`
        // whose handle remains open for the duration of this call.
        unsafe { AssignProcessToJobObject(self.handle, process_handle) }.map_err(io::Error::from)
    }

    fn terminate(&self) -> io::Result<()> {
        use windows::Win32::System::JobObjects::TerminateJobObject;

        // SAFETY: `self.handle` is a valid job object handle owned by `self`.
        unsafe { TerminateJobObject(self.handle, 1) }.map_err(io::Error::from)
    }
}

#[cfg(windows)]
impl Drop for WindowsJobObject {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;

        // SAFETY: `self.handle` was returned by `CreateJobObjectW`, is uniquely
        // owned by `self`, and is closed exactly once on drop.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

#[cfg(windows)]
struct JobManagedChild {
    child: Child,
    job: WindowsJobObject,
}

#[cfg(windows)]
impl ManagedProcess for JobManagedChild {
    fn kill(&mut self) -> io::Result<()> {
        match self.job.terminate() {
            Ok(()) => Ok(()),
            Err(job_error) => self.child.kill().map_err(|_| job_error),
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }
}

pub(super) trait ManagedProcess: Send + 'static {
    fn kill(&mut self) -> io::Result<()>;
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>>;
}

impl ManagedProcess for Child {
    fn kill(&mut self) -> io::Result<()> {
        Child::kill(self)
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Child::try_wait(self)
    }
}

pub(super) enum ProcessRunError {
    Terminated(ProjectWriteErrorCode),
    UnconfirmedTermination {
        code: ProjectWriteErrorCode,
        child: Box<dyn ManagedProcess>,
    },
}

impl std::fmt::Debug for ProcessRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Terminated(code) => f.debug_tuple("Terminated").field(code).finish(),
            Self::UnconfirmedTermination { code, .. } => f
                .debug_struct("UnconfirmedTermination")
                .field("code", code)
                .finish_non_exhaustive(),
        }
    }
}

pub(super) enum ProbeError {
    Failed,
    UnconfirmedTermination {
        code: ProjectWriteErrorCode,
        child: Box<dyn ManagedProcess>,
    },
}

impl From<anyhow::Error> for ProbeError {
    fn from(_: anyhow::Error) -> Self {
        Self::Failed
    }
}

impl From<io::Error> for ProbeError {
    fn from(_: io::Error) -> Self {
        Self::Failed
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AdmissionError {
    Busy,
    RecoveryBlocked,
}

struct UnconfirmedProcess {
    _child: Box<dyn ManagedProcess>,
    _workspace: Option<tempfile::TempDir>,
    _budget: Option<WorkspaceBudget>,
}

enum ExecutionState {
    Idle,
    Active { job_id: u64 },
    RecoveryBlocked(Vec<UnconfirmedProcess>),
}

struct AuthorityInner {
    next_job_id: u64,
    state: ExecutionState,
}

/// Process-wide authority serializing CAD converter probe and conversion runs
/// and retaining resources from any process whose termination is unconfirmed.
pub(super) struct CadExecutionAuthority {
    inner: Mutex<AuthorityInner>,
}

impl CadExecutionAuthority {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(AuthorityInner {
                next_job_id: 1,
                state: ExecutionState::Idle,
            }),
        })
    }

    pub(super) fn production() -> &'static Arc<Self> {
        static AUTHORITY: OnceLock<Arc<CadExecutionAuthority>> = OnceLock::new();
        AUTHORITY.get_or_init(Self::new)
    }

    pub(super) fn try_admit(self: &Arc<Self>) -> Result<CadExecutionPermit, AdmissionError> {
        let Ok(mut inner) = self.inner.lock() else {
            // Fail closed on a poisoned lock.
            return Err(AdmissionError::RecoveryBlocked);
        };
        match inner.state {
            ExecutionState::RecoveryBlocked(_) => Err(AdmissionError::RecoveryBlocked),
            ExecutionState::Active { .. } => Err(AdmissionError::Busy),
            ExecutionState::Idle => {
                let job_id = inner.next_job_id;
                inner.next_job_id = inner.next_job_id.wrapping_add(1);
                inner.state = ExecutionState::Active { job_id };
                Ok(CadExecutionPermit {
                    authority: Arc::clone(self),
                    job_id,
                    resolved: false,
                })
            }
        }
    }
}

/// Exclusive permit proving the caller holds the CAD execution slot.
pub(super) struct CadExecutionPermit {
    authority: Arc<CadExecutionAuthority>,
    job_id: u64,
    resolved: bool,
}

impl CadExecutionPermit {
    pub(super) fn is_active(&self) -> bool {
        match self.authority.inner.lock() {
            Ok(inner) => matches!(
                inner.state,
                ExecutionState::Active { job_id } if job_id == self.job_id
            ),
            Err(_) => false,
        }
    }

    pub(super) fn finish_confirmed(mut self) {
        self.resolved = true;
        if let Ok(mut inner) = self.authority.inner.lock() {
            if matches!(
                inner.state,
                ExecutionState::Active { job_id } if job_id == self.job_id
            ) {
                inner.state = ExecutionState::Idle;
            }
        }
    }

    pub(super) fn retain_and_block(
        mut self,
        child: Box<dyn ManagedProcess>,
        workspace: Option<tempfile::TempDir>,
        budget: Option<WorkspaceBudget>,
    ) {
        self.resolved = true;
        let entry = UnconfirmedProcess {
            _child: child,
            _workspace: workspace,
            _budget: budget,
        };
        if let Ok(mut inner) = self.authority.inner.lock() {
            match inner.state {
                ExecutionState::Active { job_id } if job_id == self.job_id => {
                    inner.state = ExecutionState::RecoveryBlocked(vec![entry]);
                }
                ExecutionState::RecoveryBlocked(ref mut entries) => {
                    entries.push(entry);
                }
                _ => {
                    // Leak resources rather than dropping a possibly live child,
                    // workspace directory or budget lease on an inconsistent state.
                    std::mem::forget(entry);
                }
            }
        } else {
            // Leak resources intentionally if the authority lock is poisoned so
            // neither the workspace directory nor the budget lease is freed
            // while the child may still be running.
            std::mem::forget(entry);
        }
    }
}

impl Drop for CadExecutionPermit {
    fn drop(&mut self) {
        if self.resolved {
            return;
        }
        if let Ok(mut inner) = self.authority.inner.lock() {
            if matches!(
                inner.state,
                ExecutionState::Active { job_id } if job_id == self.job_id
            ) {
                if std::thread::panicking() {
                    // Fail closed if the holder unwound without confirming exit.
                    inner.state = ExecutionState::RecoveryBlocked(Vec::new());
                } else {
                    inner.state = ExecutionState::Idle;
                }
            }
        }
    }
}

pub(super) fn run_conversion(
    permit: &CadExecutionPermit,
    executable: &Path,
    prefix_args: &[&str],
    workspace: &Path,
    output_directory: &Path,
    arguments: &[OsString],
    timeout: Duration,
    workspace_limit: u64,
    output_limit: u64,
    cancelled: &Cancellation,
) -> Result<(), ProcessRunError> {
    let mut command = command(executable, prefix_args, workspace);
    command
        .args(arguments)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    run(permit, &mut command, timeout, cancelled, || {
        tree_bytes(workspace, workspace_limit)?;
        tree_bytes(output_directory, output_limit)?;
        Ok(())
    })
}

fn finalize_child<P: ManagedProcess>(
    mut child: P,
    code: ProjectWriteErrorCode,
    grace: Duration,
) -> ProcessRunError {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return ProcessRunError::Terminated(code);
    }
    if child.kill().is_err() {
        return match child.try_wait() {
            Ok(Some(_)) => ProcessRunError::Terminated(code),
            Ok(None) | Err(_) => ProcessRunError::UnconfirmedTermination {
                code,
                child: Box::new(child),
            },
        };
    }
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return ProcessRunError::Terminated(code),
            Err(_) => {
                return ProcessRunError::UnconfirmedTermination {
                    code,
                    child: Box::new(child),
                };
            }
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    return ProcessRunError::UnconfirmedTermination {
                        code,
                        child: Box::new(child),
                    };
                }
                std::thread::sleep(CLEANUP_POLL_INTERVAL.min(deadline - now));
            }
        }
    }
}

fn run_managed<P: ManagedProcess>(
    mut child: P,
    timeout: Duration,
    grace: Duration,
    cancelled: &Cancellation,
    mut check: impl FnMut() -> Result<()>,
) -> Result<(), ProcessRunError> {
    use ProjectWriteErrorCode::*;
    let start = Instant::now();
    loop {
        if stopped(cancelled) {
            return Err(finalize_child(child, CadCancelled, grace));
        }
        if start.elapsed() >= timeout {
            return Err(finalize_child(child, CadConversionTimeout, grace));
        }
        if check().is_err() {
            return Err(finalize_child(child, CadInvalidOutput, grace));
        }
        match child.try_wait() {
            Err(_) => return Err(finalize_child(child, CadConversionFailed, grace)),
            Ok(Some(status)) if status.success() => {
                return check().map_err(|_| ProcessRunError::Terminated(CadInvalidOutput));
            }
            Ok(Some(_)) => return Err(ProcessRunError::Terminated(CadConversionFailed)),
            Ok(None) => {
                let remaining = timeout.saturating_sub(start.elapsed());
                std::thread::sleep(Duration::from_millis(250).min(remaining));
            }
        }
    }
}

#[cfg(windows)]
fn spawn_managed_child(command: &mut Command) -> Result<JobManagedChild, ProcessRunError> {
    use ProjectWriteErrorCode::*;
    let job = WindowsJobObject::create_kill_on_close()
        .map_err(|_| ProcessRunError::Terminated(CadConversionFailed))?;
    let child = command
        .spawn()
        .map_err(|_| ProcessRunError::Terminated(CadConversionFailed))?;
    if job.assign_process(&child).is_err() {
        return Err(finalize_child(child, CadConversionFailed, CLEANUP_GRACE));
    }
    Ok(JobManagedChild { child, job })
}

#[cfg(not(windows))]
fn spawn_managed_child(command: &mut Command) -> Result<Child, ProcessRunError> {
    command
        .spawn()
        .map_err(|_| ProcessRunError::Terminated(ProjectWriteErrorCode::CadConversionFailed))
}

fn run(
    permit: &CadExecutionPermit,
    command: &mut Command,
    timeout: Duration,
    cancelled: &Cancellation,
    check: impl FnMut() -> Result<()>,
) -> Result<(), ProcessRunError> {
    use ProjectWriteErrorCode::*;
    if !permit.is_active() {
        return Err(ProcessRunError::Terminated(CadImporterUnavailable));
    }
    if stopped(cancelled) {
        return Err(ProcessRunError::Terminated(CadCancelled));
    }
    let child = spawn_managed_child(command)?;
    run_managed(child, timeout, CLEANUP_GRACE, cancelled, check)
}

/// Capture a small, bounded probe. The digest covers stdout, a NUL delimiter,
/// and stderr in that order. Never log the native tool's raw diagnostics.
pub(super) fn probe(
    permit: &CadExecutionPermit,
    executable: &Path,
    prefix_args: &[&str],
    flag: &str,
    workspace: &Path,
    cancelled: &Cancellation,
) -> Result<Vec<u8>, ProbeError> {
    let out = workspace.join("probe.stdout");
    let err = workspace.join("probe.stderr");
    let mut command = command(executable, prefix_args, workspace);
    command
        .arg(flag)
        .stdout(File::create(&out)?)
        .stderr(File::create(&err)?);
    if let Err(error) = run(
        permit,
        &mut command,
        Duration::from_secs(10),
        cancelled,
        || {
            tree_bytes(workspace, PROBE_LIMIT)?;
            ensure!(
                fs::metadata(&out)?
                    .len()
                    .saturating_add(fs::metadata(&err)?.len())
                    <= PROBE_LIMIT,
                "converter probe exceeded output limit"
            );
            Ok(())
        },
    ) {
        return Err(match error {
            ProcessRunError::Terminated(_) => ProbeError::Failed,
            ProcessRunError::UnconfirmedTermination { code, child } => {
                ProbeError::UnconfirmedTermination { code, child }
            }
        });
    }
    let mut bytes = fs::read(&out)?;
    bytes.push(0);
    bytes.extend(fs::read(&err)?);
    if bytes.len() as u64 > PROBE_LIMIT + 1 {
        return Err(ProbeError::Failed);
    }
    fs::remove_file(out)?;
    fs::remove_file(err)?;
    Ok(bytes)
}

pub(super) fn fingerprint(
    source: &Path,
    max_bytes: u64,
    cancelled: &Cancellation,
) -> Result<String> {
    stream(source, max_bytes, cancelled, None)
}

pub(super) fn stage_source(
    source: &Path,
    target: &Path,
    max_bytes: u64,
    cancelled: &Cancellation,
) -> Result<String> {
    let mut target = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    let hash = stream(source, max_bytes, cancelled, Some(&mut target))?;
    target.sync_all()?;
    Ok(hash)
}

fn stream(
    source: &Path,
    max_bytes: u64,
    cancelled: &Cancellation,
    mut copy: Option<&mut File>,
) -> Result<String> {
    let metadata = fs::symlink_metadata(source)?;
    ensure!(
        metadata.is_file() && metadata.len() <= max_bytes,
        "invalid or oversized source"
    );
    let mut file = File::open(source)?;
    let mut hash = blake3::Hasher::new();
    let mut count = 0_u64;
    let mut buffer = vec![0_u8; 256 * 1024];
    loop {
        ensure!(!stopped(cancelled), "conversion cancelled");
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        count = count
            .checked_add(n as u64)
            .context("source length overflow")?;
        ensure!(count <= max_bytes, "source exceeded limit");
        hash.update(&buffer[..n]);
        if let Some(destination) = copy.as_deref_mut() {
            destination.write_all(&buffer[..n])?;
        }
    }
    ensure!(count == metadata.len(), "source changed while reading");
    Ok(hash.finalize().to_hex().to_string())
}

/// Reject links, special files, oversized output and unbounded file counts.
pub(super) fn check_tree(root: &Path, max_bytes: u64) -> Result<Vec<std::path::PathBuf>> {
    let mut files = Vec::new();
    scan_tree(root, max_bytes, |path| files.push(path))?;
    Ok(files)
}

pub(super) fn tree_bytes(root: &Path, max_bytes: u64) -> Result<u64> {
    scan_tree(root, max_bytes, |_| {})
}

fn scan_tree(root: &Path, max_bytes: u64, mut file: impl FnMut(std::path::PathBuf)) -> Result<u64> {
    let mut directories = vec![root.to_owned()];
    let mut bytes = 0_u64;
    let mut count = 0;
    while let Some(directory) = directories.pop() {
        ensure!(
            fs::symlink_metadata(&directory)?.is_dir(),
            "output directory is not regular"
        );
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            let metadata = fs::symlink_metadata(&path)?;
            count += 1;
            ensure!(count <= MAX_ENTRIES, "output entry limit exceeded");
            if metadata.is_dir() {
                directories.push(path);
            } else {
                ensure!(metadata.is_file(), "unexpected output link or special file");
                bytes = bytes
                    .checked_add(metadata.len())
                    .context("output size overflow")?;
                ensure!(bytes <= max_bytes, "output byte limit exceeded");
                file(path);
            }
        }
    }
    Ok(bytes)
}

#[cfg(test)]
#[path = "../../../../tests/unit/project/models/cad_process_tests.rs"]
mod tests;
