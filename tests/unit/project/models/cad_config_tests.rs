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
        &["-I", "-m", "usd_convert_cad"]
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
        &["-I", "-m", "usd_convert_cad"]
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
