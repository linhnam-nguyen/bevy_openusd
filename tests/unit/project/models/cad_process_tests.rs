use super::*;

fn is_recovery_blocked(authority: &CadExecutionAuthority) -> bool {
    match authority.inner.lock() {
        Ok(inner) => matches!(inner.state, ExecutionState::RecoveryBlocked(_)),
        Err(_) => true,
    }
}

#[test]
fn streamed_source_hash_and_limits() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let copy = temp.path().join("copy");
    fs::write(&source, b"source").unwrap();
    let flag = Arc::new(AtomicBool::new(false));
    let cancel = Cancellation::new(flag.clone(), Instant::now() + Duration::from_secs(60));
    assert_eq!(
        stage_source(&source, &copy, 6, &cancel).unwrap(),
        fingerprint(&copy, 6, &cancel).unwrap()
    );
    assert!(fingerprint(&source, 5, &cancel).is_err());
    flag.store(true, Ordering::Release);
    assert!(fingerprint(&source, 6, &cancel).is_err());
}

fn exit_status_success() -> ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        ExitStatus::from_raw(0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        ExitStatus::from_raw(0)
    }
}

#[derive(Default)]
struct FakeProcessState {
    kill_calls: usize,
    exited: bool,
    kill_fails: bool,
    kill_exits_child: bool,
    wait_fails: bool,
}

struct FakeProcess {
    state: Arc<Mutex<FakeProcessState>>,
}

impl FakeProcess {
    fn new(state: FakeProcessState) -> (Self, Arc<Mutex<FakeProcessState>>) {
        let shared = Arc::new(Mutex::new(state));
        (
            Self {
                state: shared.clone(),
            },
            shared,
        )
    }
}

impl ManagedProcess for FakeProcess {
    fn kill(&mut self) -> io::Result<()> {
        let mut state = self.state.lock().expect("fake process lock");
        state.kill_calls += 1;
        if state.kill_fails {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "kill denied",
            ));
        }
        if state.kill_exits_child {
            state.exited = true;
        }
        Ok(())
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let state = self.state.lock().expect("fake process lock");
        if state.wait_fails {
            return Err(io::Error::other("wait failed"));
        }
        if state.exited {
            Ok(Some(exit_status_success()))
        } else {
            Ok(None)
        }
    }
}

#[test]
fn cancellation_prevents_spawn() {
    let authority = CadExecutionAuthority::new();
    let permit = authority.try_admit().expect("admit test job");
    let cancelled = Cancellation::new(
        Arc::new(AtomicBool::new(true)),
        Instant::now() + Duration::from_secs(60),
    );
    let mut missing = Command::new("missing-fixture-executable");
    let err = run(
        &permit,
        &mut missing,
        Duration::from_secs(1),
        &cancelled,
        || Ok(()),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        ProcessRunError::Terminated(ProjectWriteErrorCode::CadCancelled)
    ));
}

#[cfg(unix)]
#[test]
fn fake_test_process_reports_failure_and_timeout() {
    let authority = CadExecutionAuthority::new();
    let permit = authority.try_admit().expect("admit test job");
    let cancelled = Cancellation::fresh();
    // Test-only deterministic runner, not a production shell path.
    let mut failure = Command::new("/bin/sh");
    failure.args(["-c", "exit 7"]);
    let err = run(
        &permit,
        &mut failure,
        Duration::from_secs(2),
        &cancelled,
        || Ok(()),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        ProcessRunError::Terminated(ProjectWriteErrorCode::CadConversionFailed)
    ));
    let mut slow = Command::new("/bin/sh");
    slow.args(["-c", "while :; do :; done"]);
    let err = run(
        &permit,
        &mut slow,
        Duration::from_millis(150),
        &cancelled,
        || Ok(()),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        ProcessRunError::Terminated(ProjectWriteErrorCode::CadConversionTimeout)
    ));
}

#[test]
fn managed_process_normal_exit_skips_kill() {
    let (child, state) = FakeProcess::new(FakeProcessState {
        exited: true,
        ..FakeProcessState::default()
    });
    let result = run_managed(
        child,
        Duration::from_secs(1),
        Duration::from_millis(50),
        &Cancellation::fresh(),
        || Ok(()),
    );
    assert!(result.is_ok(), "expected clean exit, got {result:?}");
    assert_eq!(state.lock().expect("fake process lock").kill_calls, 0);
}

#[test]
fn managed_process_timeout_kills_and_confirms_exit() {
    let (child, state) = FakeProcess::new(FakeProcessState {
        kill_exits_child: true,
        ..FakeProcessState::default()
    });
    let err = run_managed(
        child,
        Duration::from_millis(20),
        Duration::from_millis(100),
        &Cancellation::fresh(),
        || Ok(()),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        ProcessRunError::Terminated(ProjectWriteErrorCode::CadConversionTimeout)
    ));
    assert_eq!(state.lock().expect("fake process lock").kill_calls, 1);
}

#[test]
fn managed_process_cancellation_kills_and_confirms_exit() {
    let (child, state) = FakeProcess::new(FakeProcessState {
        kill_exits_child: true,
        ..FakeProcessState::default()
    });
    let cancelled = Cancellation::new(
        Arc::new(AtomicBool::new(true)),
        Instant::now() + Duration::from_secs(60),
    );
    let err = run_managed(
        child,
        Duration::from_secs(1),
        Duration::from_millis(100),
        &cancelled,
        || Ok(()),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        ProcessRunError::Terminated(ProjectWriteErrorCode::CadCancelled)
    ));
    assert_eq!(state.lock().expect("fake process lock").kill_calls, 1);
}

#[test]
fn managed_process_unconfirmed_after_grace_retains_resources() {
    use super::super::budget::{BudgetPool, CAPACITY};
    let (child, state) = FakeProcess::new(FakeProcessState::default());
    let workspace = tempfile::tempdir().expect("tempdir");
    let workspace_path = workspace.path().to_owned();
    let pool = BudgetPool::new(CAPACITY);
    let budget = pool.reserve(16).expect("reserve budget");
    let authority = CadExecutionAuthority::new();
    let permit = authority.try_admit().expect("admit test job");

    let err = run_managed(
        child,
        Duration::from_millis(20),
        Duration::from_millis(50),
        &Cancellation::fresh(),
        || Ok(()),
    )
    .unwrap_err();
    match err {
        ProcessRunError::UnconfirmedTermination { code, child } => {
            assert_eq!(code, ProjectWriteErrorCode::CadConversionTimeout);
            permit.retain_and_block(child, Some(workspace), Some(budget));
        }
        other => panic!("expected unconfirmed termination, got {other:?}"),
    }

    assert_eq!(state.lock().expect("fake process lock").kill_calls, 1);
    assert!(is_recovery_blocked(&authority));
    assert!(
        workspace_path.exists(),
        "workspace must stay alive while termination is unconfirmed"
    );
    assert!(
        pool.reserve(CAPACITY).is_err(),
        "retained 16-byte lease must block full-capacity reservation"
    );
    assert!(
        pool.reserve(CAPACITY - 16).is_ok(),
        "remaining unleased capacity must still be reservable"
    );
    assert!(super::super::is_usd_extension("usda"));
}

#[test]
fn managed_process_unconfirmed_when_kill_fails_and_still_running() {
    let (child, state) = FakeProcess::new(FakeProcessState {
        kill_fails: true,
        ..FakeProcessState::default()
    });
    let err = run_managed(
        child,
        Duration::from_millis(20),
        Duration::from_secs(1),
        &Cancellation::fresh(),
        || Ok(()),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        ProcessRunError::UnconfirmedTermination {
            code: ProjectWriteErrorCode::CadConversionTimeout,
            ..
        }
    ));
    assert_eq!(state.lock().expect("fake process lock").kill_calls, 1);
}

#[test]
fn managed_process_unconfirmed_when_try_wait_errors() {
    let (child, _state) = FakeProcess::new(FakeProcessState {
        wait_fails: true,
        ..FakeProcessState::default()
    });
    let err = run_managed(
        child,
        Duration::from_secs(1),
        Duration::from_millis(50),
        &Cancellation::fresh(),
        || Ok(()),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        ProcessRunError::UnconfirmedTermination {
            code: ProjectWriteErrorCode::CadConversionFailed,
            ..
        }
    ));
}

#[test]
fn managed_process_race_kill_err_after_exit_is_terminated() {
    struct ExitOnKillProcess {
        kill_calls: usize,
    }

    impl ManagedProcess for ExitOnKillProcess {
        fn kill(&mut self) -> io::Result<()> {
            self.kill_calls += 1;
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "already exited",
            ))
        }

        fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            // The follow-up check after kill() observes that exit already completed.
            if self.kill_calls > 0 {
                Ok(Some(exit_status_success()))
            } else {
                Ok(None)
            }
        }
    }

    let child = ExitOnKillProcess { kill_calls: 0 };
    let cancelled = Cancellation::new(
        Arc::new(AtomicBool::new(true)),
        Instant::now() + Duration::from_secs(60),
    );
    let err = run_managed(
        child,
        Duration::from_secs(1),
        Duration::from_millis(50),
        &cancelled,
        || Ok(()),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        ProcessRunError::Terminated(ProjectWriteErrorCode::CadCancelled)
    ));
}

#[cfg(unix)]
#[test]
fn rejects_output_symlink() {
    let temp = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("/dev/null", temp.path().join("alias")).unwrap();
    assert!(check_tree(temp.path(), 1024).is_err());
}

#[test]
fn workspace_accounting_includes_auxiliary_files_and_expired_lease() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("output");
    fs::create_dir(&output).unwrap();
    fs::write(output.join("model.usdc"), b"1234").unwrap();
    fs::write(temp.path().join("scratch"), b"1234").unwrap();
    assert!(tree_bytes(&output, 4).is_ok());
    assert!(tree_bytes(temp.path(), 4).is_err());
    let expired = Cancellation::new(Arc::new(AtomicBool::new(false)), Instant::now());
    assert!(expired.stopped());
}

fn qualified_report_fixture() -> project_protocol::ModelImporterCapabilities {
    project_protocol::ModelImporterCapabilities {
        usd_extensions: project_protocol::NATIVE_USD_MODEL_EXTENSIONS
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        cad_extensions: vec!["step".to_owned()],
        cad_version: Some("1.0.0".to_owned()),
        cad_unavailable_reason: None,
    }
}

#[test]
fn execution_authority_serializes_sequential_jobs() {
    let authority = CadExecutionAuthority::new();
    let first = authority.try_admit().expect("first job admitted");
    assert!(first.is_active());
    assert_eq!(authority.try_admit().err(), Some(AdmissionError::Busy));
    first.finish_confirmed();

    let second = authority
        .try_admit()
        .expect("second job admitted after confirmed release");
    assert!(second.is_active());
    second.finish_confirmed();
    assert!(!is_recovery_blocked(&authority));
}

#[test]
fn active_conversion_blocks_capability_probe_with_zero_spawns() {
    use std::sync::atomic::AtomicUsize;

    let authority = CadExecutionAuthority::new();
    let cache = Arc::new(Mutex::new(Some((
        "snapshot-key".to_owned(),
        qualified_report_fixture(),
    ))));
    let spawns = Arc::new(AtomicUsize::new(0));
    let conversion_permit = authority.try_admit().expect("admit conversion");

    let authority_clone = Arc::clone(&authority);
    let cache_clone = Arc::clone(&cache);
    let spawns_clone = Arc::clone(&spawns);
    let report = std::thread::spawn(move || {
        super::super::capabilities_with_probe(
            &authority_clone,
            &cache_clone,
            "snapshot-key".to_owned(),
            |_permit| {
                spawns_clone.fetch_add(1, Ordering::SeqCst);
                super::super::ProbeOutcome::Qualified(qualified_report_fixture())
            },
        )
    })
    .join()
    .expect("probe thread should complete");

    assert_eq!(spawns.load(Ordering::SeqCst), 0);
    assert!(report.cad_extensions.is_empty());
    assert_eq!(
        report.cad_unavailable_reason.as_deref(),
        Some(super::super::CAD_BUSY_REASON)
    );
    assert!(!report.usd_extensions.is_empty());
    conversion_permit.finish_confirmed();
}

#[test]
fn active_probe_blocks_conversion_until_confirmed_release() {
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    let authority = CadExecutionAuthority::new();
    let cache = Arc::new(Mutex::new(None));
    let spawns = Arc::new(AtomicUsize::new(0));
    let probe_entered = Arc::new(Barrier::new(2));
    let (release_tx, release_rx) = mpsc::channel::<()>();

    let authority_probe = Arc::clone(&authority);
    let cache_probe = Arc::clone(&cache);
    let spawns_probe = Arc::clone(&spawns);
    let entered_probe = Arc::clone(&probe_entered);
    let probe_handle = std::thread::spawn(move || {
        super::super::capabilities_with_probe(
            &authority_probe,
            &cache_probe,
            "snapshot-key".to_owned(),
            |_permit| {
                spawns_probe.fetch_add(1, Ordering::SeqCst);
                entered_probe.wait();
                release_rx.recv().expect("release signal");
                super::super::ProbeOutcome::Qualified(qualified_report_fixture())
            },
        )
    });

    probe_entered.wait();
    assert_eq!(spawns.load(Ordering::SeqCst), 1);
    assert_eq!(authority.try_admit().err(), Some(AdmissionError::Busy));
    assert_eq!(spawns.load(Ordering::SeqCst), 1);

    release_tx.send(()).expect("send release");
    let report = probe_handle.join().expect("probe thread should complete");
    assert_eq!(report.cad_extensions, vec!["step".to_owned()]);

    let conversion_permit = authority
        .try_admit()
        .expect("conversion admitted after probe finishes");
    assert!(conversion_permit.is_active());
    conversion_permit.finish_confirmed();
}

#[test]
fn unconfirmed_termination_blocks_retries_and_hides_cached_capabilities() {
    use std::sync::atomic::AtomicUsize;

    let authority = CadExecutionAuthority::new();
    let cache = Mutex::new(Some((
        "snapshot-key".to_owned(),
        qualified_report_fixture(),
    )));
    let spawns = AtomicUsize::new(0);

    let (child, _state) = FakeProcess::new(FakeProcessState::default());
    let permit = authority.try_admit().expect("admit conversion");
    permit.retain_and_block(Box::new(child), None, None);

    let report = super::super::capabilities_with_probe(
        &authority,
        &cache,
        "snapshot-key".to_owned(),
        |_permit| {
            spawns.fetch_add(1, Ordering::SeqCst);
            super::super::ProbeOutcome::Qualified(qualified_report_fixture())
        },
    );
    assert_eq!(spawns.load(Ordering::SeqCst), 0);
    assert!(report.cad_extensions.is_empty());
    assert_eq!(
        report.cad_unavailable_reason.as_deref(),
        Some(super::super::UNCONFIRMED_PROCESS_REASON)
    );
    assert!(is_recovery_blocked(&authority));
    assert_eq!(
        authority.try_admit().err(),
        Some(AdmissionError::RecoveryBlocked)
    );
    assert!(cache.lock().expect("cache lock").is_none());
}

#[test]
fn native_usd_importer_remains_available_when_cad_is_blocked() {
    use crate::project::models::import::{ModelImporter, UsdModelImporter};

    let temp = tempfile::tempdir().expect("tempdir");
    let usd_path = temp.path().join("native.usda");
    fs::write(
        &usd_path,
        b"#usda 1.0\n(\n    defaultPrim = \"Root\"\n)\ndef Xform \"Root\" {}\n",
    )
    .expect("write fixture usda");

    let authority = CadExecutionAuthority::new();
    let cache = Mutex::new(None);
    let active = authority.try_admit().expect("admit active job");
    let busy_report = super::super::capabilities_with_probe(
        &authority,
        &cache,
        "snapshot-key".to_owned(),
        |_permit| super::super::ProbeOutcome::Qualified(qualified_report_fixture()),
    );
    assert!(busy_report.usd_extensions.iter().any(|ext| ext == "usda"));
    let importer = UsdModelImporter;
    assert!(importer.inspect(&usd_path).is_ok());

    let (child, _state) = FakeProcess::new(FakeProcessState::default());
    active.retain_and_block(Box::new(child), None, None);
    let blocked_report = super::super::capabilities_with_probe(
        &authority,
        &cache,
        "snapshot-key".to_owned(),
        |_permit| super::super::ProbeOutcome::Qualified(qualified_report_fixture()),
    );
    assert!(
        blocked_report
            .usd_extensions
            .iter()
            .any(|ext| ext == "usda")
    );
    assert!(importer.inspect(&usd_path).is_ok());
}

#[test]
fn poisoned_execution_authority_fails_closed() {
    let authority = CadExecutionAuthority::new();
    let authority_clone = Arc::clone(&authority);
    let result = std::thread::spawn(move || {
        let _guard = authority_clone.inner.lock().expect("lock authority");
        panic!("intentional poison for test");
    })
    .join();
    assert!(
        result.is_err(),
        "helper thread should panic to poison mutex"
    );
    assert!(is_recovery_blocked(&authority));
    assert_eq!(
        authority.try_admit().err(),
        Some(AdmissionError::RecoveryBlocked)
    );
}

#[test]
fn command_applies_python_isolation_env_only_when_prefix_present() {
    let temp = tempfile::tempdir().expect("tempdir");
    let direct = command(Path::new("usd-convert-cad"), &[], temp.path());
    assert_eq!(direct.get_args().count(), 0);
    let direct_envs: Vec<_> = direct.get_envs().collect();
    assert!(
        !direct_envs
            .iter()
            .any(|(key, _)| *key == "PYTHONUTF8" || *key == "PYTHONNOUSERSITE")
    );

    let python = command(
        Path::new("python"),
        &["-I", "-X", "utf8", "-m", "usd_convert_cad"],
        temp.path(),
    );
    let args: Vec<_> = python.get_args().collect();
    assert_eq!(args, vec!["-I", "-X", "utf8", "-m", "usd_convert_cad"]);
    let python_envs: Vec<_> = python.get_envs().collect();
    assert!(
        python_envs
            .iter()
            .any(|(key, value)| *key == "PYTHONUTF8" && *value == Some(std::ffi::OsStr::new("1")))
    );
    assert!(python_envs.iter().any(|(key, value)| {
        *key == "PYTHONNOUSERSITE" && *value == Some(std::ffi::OsStr::new("1"))
    }));
}

#[cfg(windows)]
#[test]
fn windows_job_object_terminates_child_and_grandchild_process_tree() {
    use std::io::{BufRead, BufReader};
    use std::os::windows::process::CommandExt;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, STILL_ACTIVE, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        WaitForSingleObject,
    };

    struct OwnedProcessHandle(HANDLE);
    impl Drop for OwnedProcessHandle {
        fn drop(&mut self) {
            // SAFETY: `self.0` was opened by `OpenProcess` and is closed once here.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "Start-Sleep -Milliseconds 100; $p = Start-Process -FilePath ping.exe -ArgumentList '-n','60','127.0.0.1' -WindowStyle Hidden -PassThru; Write-Output $p.Id; [Console]::Out.Flush(); Start-Sleep -Seconds 60",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .creation_flags(CREATE_NO_WINDOW);

    let mut managed = spawn_managed_child(&mut cmd).expect("spawn job-managed powershell child");
    let stdout = managed
        .child
        .stdout
        .take()
        .expect("child stdout must be piped");
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .expect("read grandchild PID line from child stdout");
    let grandchild_pid: u32 = line
        .trim()
        .parse()
        .expect("child stdout should contain numeric grandchild PID");

    // Open a handle to the grandchild before terminating the job so Windows
    // cannot recycle the PID while we verify termination.
    // SAFETY: Standard Win32 call opening a query/wait handle for a live PID.
    let grandchild_handle = OwnedProcessHandle(
        unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                grandchild_pid,
            )
        }
        .expect("grandchild process should be alive and openable before termination"),
    );

    assert!(
        managed
            .try_wait()
            .expect("poll parent before kill")
            .is_none(),
        "parent process should still be running before job termination"
    );
    let mut pre_exit_code = 0_u32;
    // SAFETY: `grandchild_handle.0` is a valid handle with PROCESS_QUERY_LIMITED_INFORMATION.
    unsafe { GetExitCodeProcess(grandchild_handle.0, &mut pre_exit_code) }
        .expect("query grandchild exit code before termination");
    assert_eq!(
        pre_exit_code, STILL_ACTIVE.0 as u32,
        "grandchild process should still be running before job termination"
    );

    managed.kill().expect("job termination should succeed");

    let parent_deadline = Instant::now() + Duration::from_secs(5);
    let mut parent_exited = false;
    while Instant::now() < parent_deadline {
        if managed
            .try_wait()
            .expect("poll parent after kill")
            .is_some()
        {
            parent_exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        parent_exited,
        "parent process must exit promptly after job termination"
    );

    // SAFETY: `grandchild_handle.0` is a valid handle with PROCESS_SYNCHRONIZE.
    let wait_result = unsafe { WaitForSingleObject(grandchild_handle.0, 5_000) };
    assert_eq!(
        wait_result, WAIT_OBJECT_0,
        "grandchild process must exit promptly after job termination"
    );
    let mut post_exit_code = 0_u32;
    // SAFETY: `grandchild_handle.0` is a valid handle with PROCESS_QUERY_LIMITED_INFORMATION.
    unsafe { GetExitCodeProcess(grandchild_handle.0, &mut post_exit_code) }
        .expect("query grandchild exit code after termination");
    assert_ne!(
        post_exit_code, STILL_ACTIVE.0 as u32,
        "grandchild exit code must no longer be STILL_ACTIVE after job termination"
    );
}
