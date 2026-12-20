use project_protocol::{
    LocalSelectionToken, LocalSelectionView, ProjectDirectoryKind, ProjectDirectoryRequest,
    ProjectDirectorySelection, ProjectNameError, ProjectWriteRequest, validate_project_name,
};

#[test]
fn native_directory_request_and_reply_are_distinct_from_remote_write() {
    let request = ProjectDirectoryRequest {
        kind: ProjectDirectoryKind::Import,
        path: Some("/private/project".into()),
    };
    let json = serde_json::to_string(&request).unwrap();
    assert_eq!(
        serde_json::from_str::<ProjectDirectoryRequest>(&json).unwrap(),
        request
    );
    assert!(serde_json::from_str::<ProjectWriteRequest>(&json).is_err());
    assert!(serde_json::from_str::<ProjectDirectoryKind>("\"import_scene\"").is_err());
    let selection = ProjectDirectorySelection {
        selection: LocalSelectionView {
            token: LocalSelectionToken::new("opaque"),
            display_name: "project".into(),
        },
        display_path: "/private/project".into(),
    };
    let token_view = serde_json::to_string(&selection.selection).unwrap();
    assert!(!token_view.contains("/private/"));
}

#[test]
fn new_project_name_cannot_change_the_selected_parent() {
    for name in ["Museum Extension", "Projet Énergie", "Unit 12.3"] {
        assert!(
            validate_project_name(name).is_ok(),
            "valid name rejected: {name}"
        );
    }
    for name in [
        "",
        ".",
        "..",
        "../escape",
        "a/b",
        r"a\b",
        "C:escape",
        "CON.txt",
        "LPT1",
        "COM¹",
        "name.",
        "name ",
        " leading",
        "a\0b",
    ] {
        assert!(
            validate_project_name(name).is_err(),
            "unsafe name accepted: {name:?}"
        );
    }
    assert!(validate_project_name(&"a".repeat(81)).is_err());
}

#[test]
fn name_errors_are_specific_and_no_normalization_is_performed() {
    assert_eq!(validate_project_name("  "), Err(ProjectNameError::Empty));
    assert_eq!(
        validate_project_name(" Project "),
        Err(ProjectNameError::Boundary)
    );
    assert_eq!(
        validate_project_name("a/b"),
        Err(ProjectNameError::InvalidCharacter)
    );
    assert_eq!(
        validate_project_name("COM1.txt"),
        Err(ProjectNameError::Reserved)
    );
    assert_eq!(
        validate_project_name(&"a".repeat(81)),
        Err(ProjectNameError::TooLong)
    );
}
