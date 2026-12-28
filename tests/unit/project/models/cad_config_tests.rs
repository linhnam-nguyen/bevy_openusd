use super::super::budget::{BudgetPool, CAPACITY, checked_reservation_bytes};
use super::*;
use std::sync::{Arc, Barrier};
use std::thread;

const GIB: u64 = 1024_u64.pow(3);

fn direct_executable_path() -> &'static str {
    if cfg!(windows) {
        r"C:\tools\usd-convert-cad.exe"
    } else {
        "/usr/local/bin/usd-convert-cad"
    }
}

fn python_executable_path() -> &'static str {
    if cfg!(windows) {
        r"C:\tools\python\python.exe"
    } else {
        "/usr/local/bin/python3"
    }
}

fn config_json_fixture(
    executable: &str,
    invocation_mode: Option<&str>,
    converter_version: &str,
    max_input_bytes: u64,
    max_output_bytes: u64,
) -> serde_json::Value {
    let digest = "0".repeat(64);
    let mut json = serde_json::json!({
        "schema_version": 1,
        "platform": std::env::consts::OS,
        "executable": executable,
        "executable_blake3": digest,
        "converter_version": converter_version,
        "version_probe": {
            "flag": "--version",
            "output_blake3": digest,
        },
        "help_probe": {
            "flag": "--help",
            "output_blake3": digest,
        },
        "approved_offline_single_process": true,
        "timeout_seconds": 60,
        "max_input_bytes": max_input_bytes,
        "max_output_bytes": max_output_bytes,
        "formats": {
            "step": {
                "self_contained": true,
                "verified_usdc_output": true,
                "arguments": [
                    { "kind": "source", "flag": null },
                    { "kind": "output", "flag": null }
                ]
            }
        }
    });
    if let Some(mode) = invocation_mode {
        json["invocation_mode"] = serde_json::Value::String(mode.to_owned());
    }
    json
}

fn config_with_budgets(max_input_bytes: u64, max_output_bytes: u64) -> CadConfig {
    let json = config_json_fixture(
        direct_executable_path(),
        None,
        "1.0.0",
        max_input_bytes,
        max_output_bytes,
    );
    serde_json::from_value(json).expect("test CAD config JSON should deserialize")
}

#[test]
fn recipe_binds_worker_paths_as_single_arguments() {
    let profile = FormatProfile {
        self_contained: true,
        verified_usdc_output: true,
        arguments: vec![
            Argument::Source { flag: None },
            Argument::Output { flag: None },
        ],
    };
    assert!(profile.validate().is_ok());
    let source = Path::new("source with spaces;literal.step");
    let output = Path::new("output folder/model.usdc");
    assert_eq!(
        profile.arguments(source, output),
        vec![source.as_os_str().to_owned(), output.as_os_str().to_owned()]
    );
}

#[test]
fn rejects_duplicate_paths_unqualified_formats_and_injection() {
    let mut profile = FormatProfile {
        self_contained: false,
        verified_usdc_output: true,
        arguments: vec![
            Argument::Source { flag: None },
            Argument::Output { flag: None },
        ],
    };
    assert!(profile.validate().is_err());
    profile.self_contained = true;
    profile.arguments.push(Argument::Source { flag: None });
    assert!(profile.validate().is_err());
    profile.arguments.pop();
    profile.arguments.push(Argument::Option {
        flag: "--fixture".into(),
        value: "../../escape".into(),
    });
    assert!(profile.validate().is_err());
    assert!(!valid_flag("--flag;command"));
    assert!(!scalar("--another-flag"));
    assert!(!valid_extension("../step"));
    assert!(!valid_extension("_step"));
    assert!(!valid_extension("step_"));
    assert!(!valid_extension("_"));
    assert!(!valid_extension("X_T"));
    assert!(valid_extension("x_t"));
    assert!(valid_extension("x_b"));
    assert!(valid_extension("xmt_txt"));
}

#[test]
fn checked_reservation_bytes_enforces_nonzero_overflow_and_capacity() {
    assert_eq!(
        checked_reservation_bytes(GIB, 2 * GIB).expect("budget below capacity should succeed"),
        3 * GIB
    );
    assert_eq!(
        checked_reservation_bytes(64 * GIB, 64 * GIB)
            .expect("budget at exact capacity should succeed"),
        128 * GIB
    );
    assert!(
        checked_reservation_bytes(64 * GIB, 128 * GIB).is_err(),
        "combined budget exceeding capacity must be rejected"
    );
    assert!(
        checked_reservation_bytes(1, 128 * GIB).is_err(),
        "combined budget just over capacity must be rejected"
    );
    assert!(
        checked_reservation_bytes(0, 1).is_err(),
        "zero input budget must be rejected"
    );
    assert!(
        checked_reservation_bytes(1, 0).is_err(),
        "zero output budget must be rejected"
    );
    assert!(
        checked_reservation_bytes(u64::MAX, 1).is_err(),
        "input-side overflow must be rejected"
    );
    assert!(
        checked_reservation_bytes(1, u64::MAX).is_err(),
        "output-side overflow must be rejected"
    );
}

#[test]
fn cad_config_validate_enforces_combined_workspace_budget() {
    let valid_boundary = config_with_budgets(64 * GIB, 64 * GIB);
    assert!(
        valid_boundary.validate().is_ok(),
        "64 GiB input + 64 GiB output should fit workspace capacity"
    );

    let oversized = config_with_budgets(64 * GIB, 128 * GIB);
    assert!(
        oversized.validate().is_err(),
        "64 GiB input + 128 GiB output must fail validation"
    );
    assert!(
        !project_protocol::NATIVE_USD_MODEL_EXTENSIONS.is_empty(),
        "native USD extensions remain available independently of CAD config"
    );

    assert!(
        config_with_budgets(1, 128 * GIB).validate().is_err(),
        "1 byte + 128 GiB must fail validation"
    );
    assert!(
        config_with_budgets(0, 1).validate().is_err(),
        "zero input budget must fail validation"
    );
    assert!(
        config_with_budgets(1, 0).validate().is_err(),
        "zero output budget must fail validation"
    );
}

#[test]
fn workspace_budget_enforces_capacity_and_releases_on_drop() {
    let pool = BudgetPool::new(CAPACITY);
    let full = pool
        .reserve(64 * GIB + 64 * GIB)
        .expect("full capacity reservation should succeed");
    assert!(
        pool.reserve(1).is_err(),
        "second reservation must fail while full capacity is leased"
    );
    drop(full);

    let single_byte = pool
        .reserve(1)
        .expect("dropping full lease should allow reserving 1 byte");
    drop(single_byte);

    let mut full = pool
        .reserve(64 * GIB + 64 * GIB)
        .expect("full capacity should be available again after drop");
    full.shrink(64 * GIB);
    let reclaimed = pool
        .reserve(64 * GIB)
        .expect("shrinking lease should free the difference for another reservation");
    assert!(
        pool.reserve(1).is_err(),
        "no remaining capacity should exist after reclaiming shrunk bytes"
    );
    drop(reclaimed);
    drop(full);
}

#[test]
fn independent_budget_pools_do_not_contend_concurrently() {
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::with_capacity(2);
    for _ in 0..2 {
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let pool = BudgetPool::new(CAPACITY);
            let lease = pool
                .reserve(CAPACITY)
                .expect("independent pool should reserve full capacity");
            barrier.wait();
            assert!(
                pool.reserve(1).is_err(),
                "over-capacity reservation must fail on the same pool"
            );
            drop(lease);
            let reacquired = pool
                .reserve(CAPACITY)
                .expect("full capacity should be reusable after dropping lease");
            drop(reacquired);
        }));
    }
    for handle in handles {
        handle.join().expect("budget pool thread should not panic");
    }
}

#[test]
fn admin_override_takes_precedence_over_host_managed_path() {
    let temp = tempfile::tempdir().expect("tempdir");
    let admin_dir = temp.path().join("admin");
    let managed_dir = temp.path().join("managed");
    fs::create_dir(&admin_dir).expect("create admin dir");
    fs::create_dir(&managed_dir).expect("create managed dir");

    let admin_path = admin_dir.join("importers.json");
    let managed_path = managed_dir.join("importers.json");
    fs::write(
        &admin_path,
        serde_json::to_vec(&config_json_fixture(
            direct_executable_path(),
            None,
            "2.0.0",
            GIB,
            2 * GIB,
        ))
        .expect("serialize admin config"),
    )
    .expect("write admin config");
    fs::write(
        &managed_path,
        serde_json::to_vec(&config_json_fixture(
            python_executable_path(),
            Some("python_module"),
            "1.5.0",
            GIB,
            2 * GIB,
        ))
        .expect("serialize managed config"),
    )
    .expect("write managed config");

    let resolved = resolve_config_source_from(
        Some(admin_path.as_os_str().to_owned()),
        Some(managed_path.clone()),
    );
    assert_eq!(resolved, Some(CadConfigSource::AdminOverride(admin_path)));
    let loaded = CadConfig::load_from_source(resolved)
        .expect("admin config should load")
        .expect("admin config should be present");
    assert_eq!(loaded.converter_version, "2.0.0");
    assert!(loaded.invocation_prefix().is_empty());

    let empty_env_resolved =
        resolve_config_source_from(Some(OsString::new()), Some(managed_path.clone()));
    assert_eq!(
        empty_env_resolved,
        Some(CadConfigSource::HostManaged(managed_path))
    );
    let managed_loaded = CadConfig::load_from_source(empty_env_resolved)
        .expect("managed config should load when env var is empty")
        .expect("managed config should be present");
    assert_eq!(managed_loaded.converter_version, "1.5.0");
    assert_eq!(
        managed_loaded.invocation_prefix(),
        &["-I", "-X", "utf8", "-m", "usd_convert_cad"]
    );
}

#[test]
fn invalid_or_missing_admin_override_fails_closed_without_managed_fallback() {
    let temp = tempfile::tempdir().expect("tempdir");
    let managed_dir = temp.path().join("managed");
    fs::create_dir(&managed_dir).expect("create managed dir");
    let managed_path = managed_dir.join("importers.json");
    fs::write(
        &managed_path,
        serde_json::to_vec(&config_json_fixture(
            python_executable_path(),
            Some("python_module"),
            "1.5.0",
            GIB,
            2 * GIB,
        ))
        .expect("serialize managed config"),
    )
    .expect("write managed config");

    let missing_admin = temp.path().join("missing").join("importers.json");
    let missing_source = resolve_config_source_from(
        Some(missing_admin.as_os_str().to_owned()),
        Some(managed_path.clone()),
    );
    assert_eq!(
        missing_source,
        Some(CadConfigSource::AdminOverride(missing_admin))
    );
    assert!(
        CadConfig::load_from_source(missing_source).is_err(),
        "missing admin override must fail closed instead of falling back to host-managed config"
    );

    let invalid_admin = temp.path().join("importers.json");
    fs::write(&invalid_admin, b"{ not valid json").expect("write invalid admin config");
    let invalid_source = resolve_config_source_from(
        Some(invalid_admin.as_os_str().to_owned()),
        Some(managed_path),
    );
    assert!(
        CadConfig::load_from_source(invalid_source).is_err(),
        "corrupt admin override must fail closed instead of falling back to host-managed config"
    );
}

#[test]
fn host_managed_config_loads_when_present_and_returns_none_when_absent() {
    let temp = tempfile::tempdir().expect("tempdir");
    let managed_path = temp.path().join("not-installed").join("importers.json");

    let absent_source = resolve_config_source_from(None, Some(managed_path.clone()));
    assert_eq!(
        absent_source,
        Some(CadConfigSource::HostManaged(managed_path.clone()))
    );
    assert!(
        CadConfig::load_from_source(absent_source)
            .expect("absent host-managed config should not error")
            .is_none(),
        "absent host-managed config should return Ok(None)"
    );
    assert!(
        !project_protocol::NATIVE_USD_MODEL_EXTENSIONS.is_empty(),
        "native USD extensions remain available when host-managed CAD config is absent"
    );
    assert!(
        CadConfig::load_from_source(resolve_config_source_from(None, None))
            .expect("no config sources should not error")
            .is_none()
    );

    fs::create_dir(managed_path.parent().expect("managed parent")).expect("create managed dir");
    fs::write(
        &managed_path,
        serde_json::to_vec(&config_json_fixture(
            python_executable_path(),
            Some("python_module"),
            "1.2.3",
            GIB,
            2 * GIB,
        ))
        .expect("serialize managed config"),
    )
    .expect("write managed config");
    let loaded = CadConfig::load_from_source(resolve_config_source_from(None, Some(managed_path)))
        .expect("present host-managed config should load")
        .expect("present host-managed config should be Some");
    assert_eq!(loaded.converter_version, "1.2.3");
}

#[test]
fn snapshot_key_invalidates_across_install_reinstall_uninstall_and_source_change() {
    let temp = tempfile::tempdir().expect("tempdir");
    let config_path = temp.path().join("importers.json");

    let key_none = CadConfig::snapshot_key_for_source(None);
    let key_managed_absent =
        CadConfig::snapshot_key_for_source(Some(CadConfigSource::HostManaged(config_path.clone())));
    assert_ne!(key_none, key_managed_absent);

    fs::write(
        &config_path,
        serde_json::to_vec(&config_json_fixture(
            python_executable_path(),
            Some("python_module"),
            "1.0.0",
            GIB,
            2 * GIB,
        ))
        .expect("serialize v1"),
    )
    .expect("write v1");
    let key_managed_v1 =
        CadConfig::snapshot_key_for_source(Some(CadConfigSource::HostManaged(config_path.clone())));
    assert_ne!(key_managed_absent, key_managed_v1);

    fs::write(
        &config_path,
        serde_json::to_vec(&config_json_fixture(
            python_executable_path(),
            Some("python_module"),
            "1.1.0",
            GIB,
            2 * GIB,
        ))
        .expect("serialize v2"),
    )
    .expect("write v2");
    let key_managed_v2 =
        CadConfig::snapshot_key_for_source(Some(CadConfigSource::HostManaged(config_path.clone())));
    assert_ne!(key_managed_v1, key_managed_v2);

    let key_admin_same_path = CadConfig::snapshot_key_for_source(Some(
        CadConfigSource::AdminOverride(config_path.clone()),
    ));
    assert_ne!(key_managed_v2, key_admin_same_path);

    fs::remove_file(&config_path).expect("remove config");
    let key_managed_removed =
        CadConfig::snapshot_key_for_source(Some(CadConfigSource::HostManaged(config_path)));
    assert_eq!(key_managed_removed, key_managed_absent);
}

#[test]
fn invocation_mode_validates_executable_names_and_prefixes() {
    let omitted: CadConfig = serde_json::from_value(config_json_fixture(
        direct_executable_path(),
        None,
        "1.0.0",
        GIB,
        2 * GIB,
    ))
    .expect("omitted invocation_mode should deserialize as DirectExecutable");
    assert_eq!(omitted.invocation_mode, InvocationMode::DirectExecutable);
    assert!(omitted.validate().is_ok());
    assert!(omitted.invocation_prefix().is_empty());

    let explicit_direct: CadConfig = serde_json::from_value(config_json_fixture(
        direct_executable_path(),
        Some("direct_executable"),
        "1.0.0",
        GIB,
        2 * GIB,
    ))
    .expect("explicit direct_executable should deserialize");
    assert_eq!(
        explicit_direct.invocation_mode,
        InvocationMode::DirectExecutable
    );
    assert!(explicit_direct.validate().is_ok());

    let direct_with_python: CadConfig = serde_json::from_value(config_json_fixture(
        python_executable_path(),
        Some("direct_executable"),
        "1.0.0",
        GIB,
        2 * GIB,
    ))
    .expect("direct config with python path should deserialize before validation");
    assert!(
        direct_with_python.validate().is_err(),
        "direct_executable mode must reject python executable"
    );

    let python_mode: CadConfig = serde_json::from_value(config_json_fixture(
        python_executable_path(),
        Some("python_module"),
        "1.0.0",
        GIB,
        2 * GIB,
    ))
    .expect("python_module config should deserialize");
    assert_eq!(python_mode.invocation_mode, InvocationMode::PythonModule);
    assert!(python_mode.validate().is_ok());
    assert_eq!(
        python_mode.invocation_prefix(),
        &["-I", "-X", "utf8", "-m", "usd_convert_cad"]
    );

    let python_with_direct_bin: CadConfig = serde_json::from_value(config_json_fixture(
        direct_executable_path(),
        Some("python_module"),
        "1.0.0",
        GIB,
        2 * GIB,
    ))
    .expect("python_module config with direct binary should deserialize before validation");
    assert!(
        python_with_direct_bin.validate().is_err(),
        "python_module mode must reject usd-convert-cad executable"
    );

    let invalid_mode = serde_json::from_value::<CadConfig>(config_json_fixture(
        python_executable_path(),
        Some("arbitrary_script"),
        "1.0.0",
        GIB,
        2 * GIB,
    ));
    assert!(
        invalid_mode.is_err(),
        "unknown invocation_mode must be rejected"
    );
}

fn find_python_executable() -> PathBuf {
    let candidates: &[(&str, &[&str])] = if cfg!(windows) {
        &[("py", &["-3.12"]), ("py", &["-3"]), ("python", &[])]
    } else {
        &[("python3", &[]), ("python", &[])]
    };
    for (program, prefix) in candidates {
        let output = std::process::Command::new(program)
            .args(*prefix)
            .args(["-X", "utf8", "-c", "import sys; print(sys.executable)"])
            .output();
        if let Ok(output) = output
            && output.status.success()
            && let Ok(text) = std::str::from_utf8(&output.stdout)
        {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                let path = PathBuf::from(trimmed);
                if path.is_file() {
                    return path;
                }
            }
        }
    }
    panic!("a Python 3 interpreter is required for isolated Python CAD verification tests");
}

fn create_isolated_python_module_fixture(venv_dir: &Path, main_source: &str) -> (PathBuf, PathBuf) {
    let base_python = find_python_executable();
    let create_with_copies = std::process::Command::new(&base_python)
        .args([
            "-I",
            "-X",
            "utf8",
            "-m",
            "venv",
            "--without-pip",
            "--copies",
        ])
        .arg(venv_dir)
        .output()
        .expect("spawning python -m venv should succeed");
    if !create_with_copies.status.success() {
        let _ = fs::remove_dir_all(venv_dir);
        let fallback = std::process::Command::new(&base_python)
            .args(["-I", "-X", "utf8", "-m", "venv", "--without-pip"])
            .arg(venv_dir)
            .output()
            .expect("spawning fallback python -m venv should succeed");
        assert!(
            fallback.status.success(),
            "creating temporary test venv failed with status {:?}",
            fallback.status
        );
    }

    let venv_python = if cfg!(windows) {
        venv_dir.join("Scripts").join("python.exe")
    } else {
        let python3 = venv_dir.join("bin").join("python3");
        if python3.is_file() {
            python3
        } else {
            venv_dir.join("bin").join("python")
        }
    };
    assert!(
        venv_python.is_file(),
        "venv python executable should exist at {}",
        venv_python.display()
    );

    let purelib_output = std::process::Command::new(&venv_python)
        .args([
            "-I",
            "-X",
            "utf8",
            "-c",
            "import sysconfig; print(sysconfig.get_path('purelib'))",
        ])
        .output()
        .expect("querying venv purelib path should succeed");
    assert!(
        purelib_output.status.success(),
        "querying venv purelib path failed with status {:?}",
        purelib_output.status
    );
    let purelib = PathBuf::from(
        std::str::from_utf8(&purelib_output.stdout)
            .expect("purelib path output should be valid UTF-8")
            .trim(),
    );
    let package_dir = purelib.join("usd_convert_cad");
    fs::create_dir_all(&package_dir).expect("create usd_convert_cad fixture package");
    fs::write(package_dir.join("__init__.py"), "").expect("write __init__.py");
    let main_path = package_dir.join("__main__.py");
    fs::write(&main_path, main_source).expect("write __main__.py");
    (venv_python, main_path)
}

fn python_module_config(
    venv_python: &Path,
    version_blake3: &str,
    help_blake3: &str,
    arguments: serde_json::Value,
) -> CadConfig {
    let exe_bytes = fs::read(venv_python).expect("read venv python executable");
    let exe_blake3 = blake3::hash(&exe_bytes).to_hex().to_string();
    let json = serde_json::json!({
        "schema_version": 1,
        "platform": std::env::consts::OS,
        "invocation_mode": "python_module",
        "executable": venv_python,
        "executable_blake3": exe_blake3,
        "converter_version": "0.4.0",
        "version_probe": {
            "flag": "--version",
            "output_blake3": version_blake3,
        },
        "help_probe": {
            "flag": "--help",
            "output_blake3": help_blake3,
        },
        "approved_offline_single_process": true,
        "timeout_seconds": 60,
        "max_input_bytes": GIB,
        "max_output_bytes": 2 * GIB,
        "formats": {
            "step": {
                "self_contained": true,
                "verified_usdc_output": true,
                "arguments": arguments
            }
        }
    });
    serde_json::from_value(json).expect("python_module test CadConfig should deserialize")
}

#[test]
fn python_module_probe_and_verify_handle_utf8_em_dashes_and_fail_closed_on_tampering() {
    let temp = tempfile::tempdir().expect("tempdir");
    let venv_dir = temp.path().join("venv");
    let probe_workspace = temp.path().join("probe_ws");
    fs::create_dir(&probe_workspace).expect("create probe workspace");

    let valid_main = r#"import sys

if "--version" in sys.argv:
    sys.stdout.write("usd-convert-cad 0.4.0\n")
elif "--help" in sys.argv:
    sys.stdout.write(
        "usage: usd_convert_cad --input PATH \u2014 source "
        "--output PATH \u2014 target --convert-metadata "
        f"(isolated={sys.flags.isolated}, utf8_mode={sys.flags.utf8_mode})\n"
    )
else:
    sys.exit(2)
"#;
    let (venv_python, main_path) = create_isolated_python_module_fixture(&venv_dir, valid_main);

    let line_ending = if cfg!(windows) { "\r\n" } else { "\n" };
    let mut expected_version = format!("usd-convert-cad 0.4.0{line_ending}").into_bytes();
    expected_version.push(0);
    let mut expected_help = format!(
        "usage: usd_convert_cad --input PATH \u{2014} source \
         --output PATH \u{2014} target --convert-metadata \
         (isolated=1, utf8_mode=1){line_ending}"
    )
    .into_bytes();
    expected_help.push(0);

    let version_blake3 = blake3::hash(&expected_version).to_hex().to_string();
    let help_blake3 = blake3::hash(&expected_help).to_hex().to_string();

    let authority = super::super::process::CadExecutionAuthority::new();
    let permit = authority.try_admit().expect("admit test verification job");
    let cancelled = Cancellation::fresh();

    let Ok(probed_help) = probe(
        &permit,
        &venv_python,
        PYTHON_MODULE_PREFIX,
        "--help",
        &probe_workspace,
        &cancelled,
    ) else {
        panic!("isolated Python --help probe with em-dashes should succeed");
    };
    assert!(
        probed_help
            .windows(3)
            .any(|window| window == b"\xe2\x80\x94"),
        "redirected --help output must contain UTF-8 encoded em-dash bytes (0xe2 0x80 0x94)"
    );
    assert_eq!(
        probed_help, expected_help,
        "isolated Python --help output bytes must match expected UTF-8 payload"
    );

    let valid_args = serde_json::json!([
        { "kind": "source", "flag": "--input" },
        { "kind": "output", "flag": "--output" },
        { "kind": "switch", "flag": "--convert-metadata" }
    ]);
    let valid_config = python_module_config(
        &venv_python,
        &version_blake3,
        &help_blake3,
        valid_args.clone(),
    );
    assert!(
        valid_config.validate().is_ok(),
        "valid isolated Python CAD config should pass validation"
    );
    assert!(
        valid_config
            .verify(&permit, &probe_workspace, &cancelled)
            .is_ok(),
        "CadConfig::verify must pass for isolated Python emitting UTF-8 em-dashes"
    );

    // BLAKE3 mismatch on --help must fail closed.
    let mut wrong_help_hash = valid_config.clone();
    wrong_help_hash.help_probe.output_blake3 = "f".repeat(64);
    assert!(
        matches!(
            wrong_help_hash.verify(&permit, &probe_workspace, &cancelled),
            Err(ProbeError::Failed)
        ),
        "CadConfig::verify must fail closed on --help BLAKE3 mismatch"
    );

    // Missing configured CLI flag must fail closed.
    let missing_flag_config = python_module_config(
        &venv_python,
        &version_blake3,
        &help_blake3,
        serde_json::json!([
            { "kind": "source", "flag": "--input" },
            { "kind": "output", "flag": "--output" },
            { "kind": "switch", "flag": "--unadvertised-flag" }
        ]),
    );
    assert!(
        matches!(
            missing_flag_config.verify(&permit, &probe_workspace, &cancelled),
            Err(ProbeError::Failed)
        ),
        "CadConfig::verify must fail closed when a configured CLI flag is absent from --help"
    );

    // Genuine invalid UTF-8 bytes (raw 0x97) must fail closed even when BLAKE3 matches.
    let invalid_utf8_main = r#"import sys

if "--version" in sys.argv:
    sys.stdout.write("usd-convert-cad 0.4.0\n")
elif "--help" in sys.argv:
    sys.stdout.buffer.write(
        b"usage: usd_convert_cad --input PATH \x97 --output PATH --convert-metadata\n"
    )
    sys.stdout.buffer.flush()
else:
    sys.exit(2)
"#;
    fs::write(&main_path, invalid_utf8_main).expect("overwrite __main__.py with raw 0x97 emitter");
    let pycache_dir = main_path
        .parent()
        .expect("__main__.py fixture should reside in a package directory")
        .join("__pycache__");
    match fs::remove_dir_all(&pycache_dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => panic!(
            "removing stale fixture __pycache__ at {} failed: {err}",
            pycache_dir.display()
        ),
    }

    let mut invalid_utf8_payload =
        b"usage: usd_convert_cad --input PATH \x97 --output PATH --convert-metadata\n".to_vec();
    invalid_utf8_payload.push(0);
    let Ok(probed_invalid) = probe(
        &permit,
        &venv_python,
        PYTHON_MODULE_PREFIX,
        "--help",
        &probe_workspace,
        &cancelled,
    ) else {
        panic!("isolated Python --help probe with raw 0x97 bytes should return raw payload");
    };
    assert_eq!(
        probed_invalid, invalid_utf8_payload,
        "probed raw 0x97 payload must match expected bytes so verification rejects on strict UTF-8 rather than BLAKE3 mismatch"
    );
    let matching_invalid_utf8_blake3 = blake3::hash(&invalid_utf8_payload).to_hex().to_string();
    let invalid_utf8_config = python_module_config(
        &venv_python,
        &version_blake3,
        &matching_invalid_utf8_blake3,
        valid_args,
    );
    assert!(
        matches!(
            invalid_utf8_config.verify(&permit, &probe_workspace, &cancelled),
            Err(ProbeError::Failed)
        ),
        "CadConfig::verify must fail closed on non-UTF-8 --help bytes even when BLAKE3 matches"
    );

    permit.finish_confirmed();
}
