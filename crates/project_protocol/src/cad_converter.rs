//! Shared protocol DTOs for managed CAD converter installation status,
//! license review, and installation requests.

use serde::{Deserialize, Serialize};

/// Active phase while installing or verifying the managed CAD converter.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CadConverterInstallPhase {
    PreparingRuntime,
    FetchingWheels,
    Installing,
    ProbingConverter,
}

/// Installation and verification state of the optional CAD converter.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CadConverterInstallState {
    NotInstalled,
    Installed,
    OutdatedLicenseOrVersion,
    AdminOverrideActive,
    Installing { phase: CadConverterInstallPhase },
    CorruptOrUnverified,
    PlatformUnsupported,
}

/// Recorded user acceptance of a specific CAD converter license version.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CadEulaReceipt {
    pub converter_version: String,
    pub license_sha256: String,
    pub accepted_at_utc: String,
}

/// Authoritative status snapshot for the optional CAD converter installation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CadConverterStatus {
    pub platform_supported: bool,
    pub platform_unsupported_reason: Option<String>,
    pub state: CadConverterInstallState,
    pub target_version: String,
    pub installed_version: Option<String>,
    pub license_sha256: String,
    pub notices_sha256: String,
    pub eula_accepted: bool,
    pub acceptance_receipt: Option<CadEulaReceipt>,
    pub archive_source_active: bool,
    pub admin_override_active: bool,
    pub cad_extensions: Vec<String>,
    pub last_error: Option<String>,
}

/// License and third-party notices bundled for the target CAD converter release.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CadConverterLicenseDocuments {
    pub converter_version: String,
    pub license_sha256: String,
    pub license_text: String,
    pub notices_sha256: String,
    pub notices_text: String,
}

/// User request to install or repair the managed CAD converter after reviewing its EULA.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CadConverterInstallRequest {
    pub accept_eula: bool,
    pub expected_version: String,
    pub expected_license_sha256: String,
}
