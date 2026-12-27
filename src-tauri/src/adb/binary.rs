use serde::Serialize;
use std::path::Path;

use super::error::AdbError;
use super::executor;
use std::time::Duration;

const VERSION_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdbInfo {
    pub available: bool,
    pub path: Option<String>,
    pub protocol_version: Option<String>,
    pub version: Option<String>,
}

pub(crate) async fn inspect(executable: &Path) -> Result<AdbInfo, AdbError> {
    let output = executor::execute_path_with_timeout(
        executable.to_path_buf(),
        &["version"],
        VERSION_TIMEOUT,
    )
    .await?;
    if !output.success {
        return Err(AdbError::ExecutionFailed(
            "The selected executable rejected version inspection.".into(),
        ));
    }

    parse_version(&output.stdout, &output.executable)
}

fn parse_version(stdout: &str, executable: &Path) -> Result<AdbInfo, AdbError> {
    let mut info = AdbInfo {
        available: true,
        path: Some(executable.to_string_lossy().into_owned()),
        protocol_version: None,
        version: None,
    };

    for line in stdout.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("Android Debug Bridge version ") {
            let value = value.trim();

            if valid_protocol_version(value) {
                info.protocol_version = Some(value.to_string());
            }
        } else if let Some(value) = line.strip_prefix("Version ") {
            let value = value.trim();

            if !value.is_empty() {
                info.version = Some(value.to_string());
            }
        }
    }

    if info.protocol_version.is_none() {
        return Err(AdbError::InvalidResponse(
            "Missing ADB protocol version".into(),
        ));
    }

    Ok(info)
}

fn valid_protocol_version(value: &str) -> bool {
    let mut components = value.split('.');
    let Some(major) = components.next() else {
        return false;
    };
    let Some(minor) = components.next() else {
        return false;
    };
    let Some(patch) = components.next() else {
        return false;
    };
    components.next().is_none()
        && [major, minor, patch]
            .iter()
            .all(|component| !component.is_empty() && component.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_version_response() {
        let stdout = concat!(
            "Android Debug Bridge version 1.0.41\n",
            "Version 34.0.4-debian\n",
            "Installed as /usr/bin/adb\n",
        );

        let path = Path::new("test-adb");
        let info = parse_version(stdout, path).unwrap();

        assert!(info.available);
        assert_eq!(info.protocol_version.as_deref(), Some("1.0.41"));
        assert_eq!(info.version.as_deref(), Some("34.0.4-debian"));
        assert_eq!(info.path.as_deref(), Some("test-adb"));
    }

    #[test]
    fn rejects_invalid_response() {
        let result = parse_version("Unexpected output", Path::new("test-adb"));

        assert!(matches!(result, Err(AdbError::InvalidResponse(_))));
    }

    #[test]
    fn supports_missing_package_version() {
        let result =
            parse_version("Android Debug Bridge version 1.0.41", Path::new("test-adb")).unwrap();

        assert!(result.version.is_none());
    }

    #[test]
    fn rejects_empty_protocol_version() {
        let result = parse_version("Android Debug Bridge version ", Path::new("test-adb"));

        assert!(matches!(result, Err(AdbError::InvalidResponse(_))));
    }

    #[test]
    fn rejects_malformed_protocol_version() {
        for value in ["abc", "1.0", "1..41", "1.0.41-beta", "1.0.41.2"] {
            let output = format!("Android Debug Bridge version {value}\n");
            assert!(matches!(
                parse_version(&output, Path::new("adb")),
                Err(AdbError::InvalidResponse(_))
            ));
        }
    }

    #[test]
    fn supports_windows_line_endings() {
        let stdout = "\
            Android Debug Bridge version 1.0.41\r\n\
            Version 35.0.2\r\n
        ";

        let result = parse_version(stdout, Path::new("test-adb.exe")).unwrap();

        assert_eq!(result.protocol_version.as_deref(), Some("1.0.41"));
        assert_eq!(result.version.as_deref(), Some("35.0.2"));
    }
}
