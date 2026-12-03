use super::*;

#[test]
fn workspace_renderer_lock_is_exclusive_and_released() {
    let root = std::env::temp_dir().join(format!("usdview-owner-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let registry = root.join("workspace.json");
    let lease = RenderOwnerLease::acquire(&registry).unwrap();
    assert!(matches!(RenderOwnerLease::acquire(&registry),
        Err(RenderOwnerLeaseError::AcquireLock(TryLockError::WouldBlock))));
    drop(lease);
    drop(RenderOwnerLease::acquire(&registry).unwrap());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn workspace_owner_errors_preserve_io_source() {
    let root = std::env::temp_dir().join(format!("usdview-owner-{}", uuid::Uuid::new_v4()));
    let registry = root.join("workspace.json");
    let error = RenderOwnerLease::acquire(&registry).err().expect("missing parent must fail");
    assert!(matches!(&error, RenderOwnerLeaseError::ResolveWorkspace(_)));
    let source = error.source().and_then(|e| e.downcast_ref::<std::io::Error>())
        .expect("canonicalization error retains its original I/O source");
    assert_eq!(source.kind(), std::io::ErrorKind::NotFound);

    std::fs::create_dir(&root).unwrap();
    // Opening the lock path as a read-write file must fail when it is a directory.
    std::fs::create_dir(root.join(".usdview-render-owner.lock")).unwrap();
    let error = RenderOwnerLease::acquire(&registry).err().expect("directory cannot be a lock file");
    assert!(matches!(&error, RenderOwnerLeaseError::OpenLock(_)));
    assert!(error.source().and_then(|e| e.downcast_ref::<std::io::Error>()).is_some());
    std::fs::remove_dir_all(root).unwrap();
}
