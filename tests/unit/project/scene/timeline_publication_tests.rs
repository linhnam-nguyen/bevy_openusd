use crate::project::scene::timeline::{
    CanonicalPreimageConflict, StagedLayerWrite, capture_canonical_file_digest,
    publish_staged_layers_atomic, restore_timeline_preimage,
};
use anyhow::Result;
use std::fs;

#[test]
fn later_layer_publish_failure_restores_exact_earlier_layer_bytes() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let tx = directory.path().join("transaction");
    fs::create_dir(&tx)?;
    let first = directory.path().join("first.usda");
    let second = directory.path().join("second.usda");
    let staged_first = tx.join("first.tmp.usda");
    let staged_second = tx.join("missing.tmp.usda");
    fs::write(&first, b"old first\n")?;
    fs::write(&second, b"old second\n")?;
    fs::write(&staged_first, b"new first\n")?;
    let first_digest = capture_canonical_file_digest(&first)?;
    let second_digest = capture_canonical_file_digest(&second)?;
    let result = publish_staged_layers_atomic(
        &tx,
        &[
            StagedLayerWrite {
                key: 0,
                temp_path: staged_first,
                final_path: first.clone(),
                expected_preimage_digest: first_digest,
            },
            StagedLayerWrite {
                key: 1,
                temp_path: staged_second,
                final_path: second.clone(),
                expected_preimage_digest: second_digest,
            },
        ],
    );
    assert!(
        result.is_err(),
        "missing second candidate must fail publication"
    );
    assert_eq!(fs::read(first)?, b"old first\n");
    assert_eq!(fs::read(second)?, b"old second\n");
    Ok(())
}

#[test]
fn failed_preimage_restoration_never_consumes_the_backup() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let blocked_destination = directory.path().join("blocked");
    fs::create_dir(&blocked_destination)?;
    let backup = directory.path().join("backup.usda");
    fs::write(&backup, b"recoverable original")?;
    assert!(restore_timeline_preimage(&blocked_destination, &backup).is_err());
    assert_eq!(fs::read(&backup)?, b"recoverable original");
    assert!(blocked_destination.is_dir());
    Ok(())
}

#[test]
fn preflight_external_modification_rejects_without_modifying_any_layer() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let tx = directory.path().join("transaction");
    fs::create_dir(&tx)?;
    let first = directory.path().join("first.usda");
    let second = directory.path().join("second.usda");
    let staged_first = tx.join("first.tmp.usda");
    let staged_second = tx.join("second.tmp.usda");
    fs::write(&first, b"original first\n")?;
    fs::write(&second, b"original second\n")?;
    fs::write(&staged_first, b"updated first\n")?;
    fs::write(&staged_second, b"updated second\n")?;
    let first_digest = capture_canonical_file_digest(&first)?;
    let second_digest = capture_canonical_file_digest(&second)?;

    // External modification lands on layer 2 after preparation and before publish.
    fs::write(&second, b"external second\n")?;

    let error = publish_staged_layers_atomic(
        &tx,
        &[
            StagedLayerWrite {
                key: 0,
                temp_path: staged_first,
                final_path: first.clone(),
                expected_preimage_digest: first_digest,
            },
            StagedLayerWrite {
                key: 1,
                temp_path: staged_second,
                final_path: second.clone(),
                expected_preimage_digest: second_digest,
            },
        ],
    )
    .expect_err("external modification on second layer must fail preflight");
    let conflict = error
        .downcast_ref::<CanonicalPreimageConflict>()
        .expect("error must preserve typed CanonicalPreimageConflict");
    assert_eq!(conflict.path, second);
    assert_eq!(fs::read(&first)?, b"original first\n");
    assert_eq!(fs::read(&second)?, b"external second\n");
    Ok(())
}

#[test]
fn mid_publish_preimage_conflict_rolls_back_all_earlier_layers() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let tx = directory.path().join("transaction");
    fs::create_dir(&tx)?;
    let first = directory.path().join("first.usda");
    let second = directory.path().join("second.usda");
    let staged_first = tx.join("first.tmp.usda");
    let staged_second_a = tx.join("second-a.tmp.usda");
    let staged_second_b = tx.join("second-b.tmp.usda");
    fs::write(&first, b"original first\n")?;
    fs::write(&second, b"original second\n")?;
    fs::write(&staged_first, b"updated first\n")?;
    fs::write(&staged_second_a, b"updated second a\n")?;
    fs::write(&staged_second_b, b"updated second b\n")?;
    let first_digest = capture_canonical_file_digest(&first)?;
    let second_digest = capture_canonical_file_digest(&second)?;

    // Layer 0 and Layer 1 pass pre-flight and publish; Layer 2 targets `second`
    // expecting `second_digest`, deterministically hitting the immediate
    // pre-rename re-verification check after earlier layers already published.
    let error = publish_staged_layers_atomic(
        &tx,
        &[
            StagedLayerWrite {
                key: 0,
                temp_path: staged_first,
                final_path: first.clone(),
                expected_preimage_digest: first_digest,
            },
            StagedLayerWrite {
                key: 1,
                temp_path: staged_second_a,
                final_path: second.clone(),
                expected_preimage_digest: second_digest,
            },
            StagedLayerWrite {
                key: 2,
                temp_path: staged_second_b,
                final_path: second.clone(),
                expected_preimage_digest: second_digest,
            },
        ],
    )
    .expect_err("mid-publish preimage conflict must fail and roll back");
    let conflict = error
        .downcast_ref::<CanonicalPreimageConflict>()
        .expect("mid-publish rollback error must retain CanonicalPreimageConflict");
    assert_eq!(conflict.path, second);
    assert_eq!(
        fs::read(&first)?,
        b"original first\n",
        "earlier layer 1 must be rolled back to exact preimage bytes"
    );
    assert_eq!(
        fs::read(&second)?,
        b"original second\n",
        "earlier layer 2 must be rolled back to exact preimage bytes"
    );
    Ok(())
}
