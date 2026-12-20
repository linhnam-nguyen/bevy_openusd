use serde::{Deserialize, Serialize};

/// The product operation that requested a local Project directory.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectLocationKind {
    CreateProject,
    ImportProject,
    ImportScene,
    LinkScene,
    ImportModel,
    ExportScene,
}

/// Opaque process/session-local handle for a host-selected directory.
///
/// The host keeps the corresponding filesystem path private. This token is
/// safe to carry through the frontend without turning a machine-local path
/// into a Project identity or serialized Project DTO.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct LocalSelectionToken(String);

impl LocalSelectionToken {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The user-visible part of a host-selected local directory.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LocalSelectionView {
    pub token: LocalSelectionToken,
    pub display_name: String,
}

/// A picker result keeps cancellation out of the error channel.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectLocationResult {
    Selected(LocalSelectionView),
    Cancelled,
}

/// The two operations permitted to authorize a typed project directory.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectDirectoryKind {
    Create,
    Import,
}

/// Local native-host request only. `None` requests the native folder picker.
/// Never put this request or its path in a remote project-write message.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProjectDirectoryRequest {
    pub kind: ProjectDirectoryKind,
    pub path: Option<String>,
}

/// Local native-host reply, deliberately separate from the path-free selection DTO.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProjectDirectorySelection {
    pub selection: LocalSelectionView,
    pub display_path: String,
}

/// Local-only outcome of checking a destination after an uncertain publication.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectDirectoryReconciliation {
    Absent,
    Existing(ProjectDirectorySelection),
}

/// Why a new Project name cannot be used as a portable directory component.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ProjectNameError {
    #[error("Enter a Project name.")]
    Empty,
    #[error("Project names cannot begin or end with whitespace or end with a dot.")]
    Boundary,
    #[error("Project names are limited to 80 characters and 255 UTF-8 bytes.")]
    TooLong,
    #[error("Project names cannot contain path separators, control or reserved characters.")]
    InvalidCharacter,
    #[error("This name is reserved by Windows.")]
    Reserved,
}

/// Validate the exact displayed name. Never silently normalize a folder name.
pub fn validate_project_name(name: &str) -> Result<(), ProjectNameError> {
    if name.trim().is_empty() {
        return Err(ProjectNameError::Empty);
    }
    if name.trim() != name || name.ends_with('.') {
        return Err(ProjectNameError::Boundary);
    }
    if name.chars().count() > 80 || name.len() > 255 {
        return Err(ProjectNameError::TooLong);
    }
    if name.chars().any(|c| {
        c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
    }) {
        return Err(ProjectNameError::InvalidCharacter);
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let reserved_port = ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(*prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || reserved_port
    {
        return Err(ProjectNameError::Reserved);
    }
    Ok(())
}
