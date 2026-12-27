use serde::Serialize;
use std::io;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StartupFailureKind {
    MissingExecutable,
    ProcessLaunchFailed,
    ProcessExited,
    ProcessTerminated,
    ReadinessTimeout,
    IncompatibleServer,
    ServerUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StartupDiagnostic {
    BindConflict,
    BindFailure,
    ResourceLimit,
    FatalAbort,
    UnsupportedListenerHostname,
    ServerInitializationFailure,
    Unclassified,
}

impl StartupDiagnostic {
    pub fn safe_message(self) -> &'static str {
        match self {
            Self::BindConflict => "ADB reported that the server endpoint is already in use.",
            Self::BindFailure => "ADB could not bind its configured server endpoint.",
            Self::ResourceLimit => "ADB reported a local resource limit during startup.",
            Self::FatalAbort => "ADB terminated during startup after a fatal error.",
            Self::UnsupportedListenerHostname => {
                "ADB does not support the selected hostname in its server listener specification."
            }
            Self::ServerInitializationFailure => "ADB reported a server initialization failure.",
            Self::Unclassified => "ADB exited before server readiness was verified.",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartupFailure {
    pub kind: StartupFailureKind,
    pub message: String,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub diagnostic: Option<StartupDiagnostic>,
}

impl StartupFailure {
    pub fn new(kind: StartupFailureKind) -> Self {
        let message = match kind {
            StartupFailureKind::MissingExecutable => "ADB executable was not found.",
            StartupFailureKind::ProcessLaunchFailed => "ADB process could not be started.",
            StartupFailureKind::ProcessExited => {
                "ADB process exited before server readiness was verified."
            }
            StartupFailureKind::ProcessTerminated => {
                "ADB process was terminated before server readiness was verified."
            }
            StartupFailureKind::ReadinessTimeout => {
                "ADB did not become ready before the startup deadline."
            }
            StartupFailureKind::IncompatibleServer => {
                "The endpoint is occupied by an incompatible ADB server."
            }
            StartupFailureKind::ServerUnavailable => {
                "ADB exited and no compatible server is available."
            }
        };
        Self {
            kind,
            message: message.into(),
            exit_code: None,
            signal: None,
            diagnostic: None,
        }
    }
}

#[derive(Debug, Clone, Error, Serialize)]
#[serde(tag = "code", content = "message", rename_all = "camelCase")]
pub enum AdbError {
    #[error("ADB runtime unavailable: {message}")]
    RuntimeUnavailable { kind: String, message: String },
    #[error("ADB executable not found")]
    NotFound,

    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    #[error("ADB operation timed out")]
    Timeout,

    #[error("Invalid ADB server endpoint configuration: {0}")]
    InvalidConfiguration(String),

    #[error("ADB server is unavailable")]
    ServerUnavailable,

    #[error("An ADB operation or lifecycle change is already in progress")]
    OperationInProgress,

    #[error("ADB server connection failed")]
    ConnectionFailed,

    #[error("ADB server rejected the discovery service")]
    ServiceRejected,

    #[error("The selected device identity is no longer current")]
    InvalidDeviceIdentity,

    #[error("ADB command exceeded its output limit")]
    OutputLimitExceeded,

    #[error("ADB process execution failed: {0}")]
    ExecutionFailed(String),

    #[error("Unexpected ADB response: {0}")]
    InvalidResponse(String),

    #[error("{message}")]
    ServerStartupFailed {
        kind: StartupFailureKind,
        message: String,
        exit_code: Option<i32>,
        signal: Option<i32>,
        diagnostic: Option<StartupDiagnostic>,
    },
}

impl From<StartupFailure> for AdbError {
    fn from(failure: StartupFailure) -> Self {
        Self::ServerStartupFailed {
            kind: failure.kind,
            message: failure.message,
            exit_code: failure.exit_code,
            signal: failure.signal,
            diagnostic: failure.diagnostic,
        }
    }
}

impl From<io::Error> for AdbError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::PermissionDenied => Self::PermissionDenied(error.to_string()),

            io::ErrorKind::TimedOut => Self::Timeout,

            _ => Self::ExecutionFailed(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn serializes_timeout_error() {
        let value = serde_json::to_value(AdbError::Timeout).unwrap();

        assert_eq!(
            value,
            json!({
                "code": "timeout"
            })
        );
    }

    #[test]
    fn serializes_error_with_message() {
        let value = serde_json::to_value(AdbError::ExecutionFailed("Test failure".into())).unwrap();

        assert_eq!(
            value,
            json!({
                "code": "executionFailed",
                "message": "Test failure"
            })
        );
    }

    #[test]
    fn serializes_startup_failure_as_a_structured_safe_error() {
        let mut failure = StartupFailure::new(StartupFailureKind::ProcessTerminated);
        failure.signal = Some(6);
        failure.diagnostic = Some(StartupDiagnostic::FatalAbort);
        let value = serde_json::to_value(AdbError::from(failure)).unwrap();

        assert_eq!(value["code"], "serverStartupFailed");
        assert_eq!(value["message"]["kind"], "processTerminated");
        assert_eq!(value["message"]["signal"], 6);
        assert_eq!(value["message"]["diagnostic"], "fatalAbort");
        assert_eq!(
            value["message"]["message"],
            "ADB process was terminated before server readiness was verified."
        );
    }

    #[test]
    fn converts_permission_denied_error() {
        let error = io::Error::new(io::ErrorKind::PermissionDenied, "Access denied");

        assert!(matches!(
            AdbError::from(error),
            AdbError::PermissionDenied(_)
        ));
    }

    #[test]
    fn converts_timeout_error() {
        let error = io::Error::new(io::ErrorKind::TimedOut, "Timed out");

        assert!(matches!(AdbError::from(error), AdbError::Timeout));
    }
}
