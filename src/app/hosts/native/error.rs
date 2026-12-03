//! Errors at the public Native renderer and control boundary.

use std::{error::Error, fmt};

/// Stable semantic classification, independent of user-facing diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NativeErrorKind {
    InvalidConfiguration,
    SessionRejected,
    AdmissionFailed,
    Initialization,
    Presentation,
    RecoveryBlocked,
    TerminalDeviceLoss,
    Retirement,
    Internal,
}

/// Native failure with diagnostic context and an optional original typed cause.
#[derive(Debug)]
pub struct NativeError {
    kind: NativeErrorKind,
    message: String,
    source: Option<Box<dyn Error + Send + Sync>>,
}

impl NativeError {
    pub fn new(kind: NativeErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into(), source: None }
    }

    pub fn caused_by<E: Error + Send + Sync + 'static>(
        kind: NativeErrorKind, context: impl Into<String>, source: E,
    ) -> Self {
        Self { kind, message: context.into(), source: Some(Box::new(source)) }
    }

    /// Accept an already-owned source without boxing it a second time.
    pub(super) fn boxed_cause(
        kind: NativeErrorKind,
        context: impl Into<String>,
        source: Box<dyn Error + Send + Sync>,
    ) -> Self {
        Self { kind, message: context.into(), source: Some(source) }
    }

    pub fn kind(&self) -> NativeErrorKind { self.kind }
}

impl fmt::Display for NativeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)?;
        if let Some(source) = &self.source { write!(f, ": {source}")?; }
        Ok(())
    }
}

impl Error for NativeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source.as_deref().map(|cause| cause as &(dyn Error + 'static))
    }
}

// Compatibility for internal helpers which already return text. New code
// should use a semantic kind and preserve typed causes at their origin.
impl From<String> for NativeError {
    fn from(message: String) -> Self { Self::new(NativeErrorKind::Internal, message) }
}
impl From<&str> for NativeError {
    fn from(message: &str) -> Self { Self::new(NativeErrorKind::Internal, message) }
}
