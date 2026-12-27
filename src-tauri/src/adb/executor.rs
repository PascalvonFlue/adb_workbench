use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::timeout;

use super::error::AdbError;
const MAX_STDOUT: usize = 1024 * 1024;
const MAX_STDERR: usize = 256 * 1024;

#[derive(Debug)]
pub struct AdbOutput {
    pub executable: PathBuf,
    pub success: bool,
    pub stdout: String,
}

pub(crate) async fn execute_path_with_timeout(
    executable: PathBuf,
    args: &[&str],
    execution_timeout: Duration,
) -> Result<AdbOutput, AdbError> {
    let mut child = Command::new(&executable)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AdbError::ExecutionFailed("Failed to capture ADB stdout".into()))?;

    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| AdbError::ExecutionFailed("Failed to capture ADB stderr".into()))?;

    let result = timeout(execution_timeout, async {
        tokio::try_join!(
            async { child.wait().await.map_err(AdbError::from) },
            read_bounded(stdout, MAX_STDOUT),
            read_bounded(stderr, MAX_STDERR),
        )
    })
    .await;

    let (status, stdout, _stderr) = match result {
        Ok(Ok(output)) => output,

        Ok(Err(error)) => {
            let _ = child.kill().await;
            return Err(error);
        }

        Err(_) => {
            let _ = child.kill().await;
            return Err(AdbError::Timeout);
        }
    };

    Ok(AdbOutput {
        executable,
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
    })
}

async fn read_bounded<R>(mut reader: R, limit: usize) -> Result<Vec<u8>, AdbError>
where
    R: AsyncRead + Unpin,
{
    let mut output = Vec::new();
    let mut buffer = [0u8; 8192];

    loop {
        let bytes_read = reader.read(&mut buffer).await?;

        if bytes_read == 0 {
            break;
        }

        if bytes_read > limit.saturating_sub(output.len()) {
            return Err(AdbError::OutputLimitExceeded);
        }

        output.extend_from_slice(&buffer[..bytes_read]);
    }

    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn reads_output_within_limit() {
        let input = &b"hello adb"[..];

        let output = read_bounded(input, 1024).await.unwrap();

        assert_eq!(output, b"hello adb");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn accepts_exact_output_limit() {
        let input = &b"12345"[..];

        let output = read_bounded(input, 5).await.unwrap();

        assert_eq!(output.len(), 5);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rejects_output_above_limit() {
        let input = &b"123456"[..];

        let result = read_bounded(input, 5).await;

        assert!(matches!(result, Err(AdbError::OutputLimitExceeded)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn accepts_empty_output() {
        let input = &b""[..];

        let output = read_bounded(input, 0).await.unwrap();

        assert!(output.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn enforces_limit_across_multiple_reads() {
        let input = vec![b'a'; 16_384];

        let result = read_bounded(input.as_slice(), 10_000).await;

        assert!(matches!(result, Err(AdbError::OutputLimitExceeded)));
    }
}
