use super::super::budget::{BudgetPool, CAPACITY, checked_reservation_bytes};
use super::*;
use std::sync::{Arc, Barrier};
use std::thread;

const GIB: u64 = 1024_u64.pow(3);

fn config_with_budgets(max_input_bytes: u64, max_output_bytes: u64) -> CadConfig {
    let executable = if cfg!(windows) {
        r"C:\tools\usd-convert-cad.exe"
    } else {
        "/usr/local/bin/usd-convert-cad"
    };
    let digest = "0".repeat(64);
    let json = serde_json::json!({
        "schema_version": 1,
        "platform": std::env::consts::OS,
        "executable": executable,
        "executable_blake3": digest,
        "converter_version": "1.0.0",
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
