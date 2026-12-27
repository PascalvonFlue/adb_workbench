use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::error::AdbError;

pub const HEADER_LENGTH: usize = 4;
pub const MAX_FRAME_LENGTH: usize = u16::MAX as usize;

/// Reads one ADB smart-socket payload. The wire length is four ASCII hex digits.
pub async fn read_frame<R>(reader: &mut R) -> Result<Vec<u8>, AdbError>
where
    R: AsyncRead + Unpin,
{
    let mut header = [0u8; HEADER_LENGTH];
    reader
        .read_exact(&mut header)
        .await
        .map_err(map_read_error)?;
    let payload_length = parse_payload_length(&header)?;
    let mut payload = vec![0u8; payload_length];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(map_read_error)?;
    Ok(payload)
}

pub async fn write_request<W>(writer: &mut W, service: &str) -> Result<(), AdbError>
where
    W: AsyncWrite + Unpin,
{
    let payload = service.as_bytes();
    if payload.is_empty() || payload.len() > MAX_FRAME_LENGTH || !payload.is_ascii() {
        return Err(AdbError::InvalidResponse(
            "Invalid ADB service request".into(),
        ));
    }

    let frame = encode_frame(payload)?;
    writer.write_all(&frame).await.map_err(map_write_error)
}

pub fn encode_frame(payload: &[u8]) -> Result<Vec<u8>, AdbError> {
    if payload.len() > MAX_FRAME_LENGTH {
        return Err(AdbError::InvalidResponse(
            "ADB frame exceeds the protocol limit".into(),
        ));
    }

    let mut frame = format!("{:04x}", payload.len()).into_bytes();
    frame.extend_from_slice(payload);
    Ok(frame)
}

/// Reads a service status. FAIL details are consumed but never returned or logged.
pub async fn read_status<R>(reader: &mut R) -> Result<(), AdbError>
where
    R: AsyncRead + Unpin,
{
    let mut status = [0u8; 4];
    reader
        .read_exact(&mut status)
        .await
        .map_err(map_read_error)?;

    match &status {
        b"OKAY" => Ok(()),
        b"FAIL" => {
            let _ = read_frame(reader).await?;
            Err(AdbError::ServiceRejected)
        }
        _ => Err(AdbError::InvalidResponse(
            "Invalid ADB service status".into(),
        )),
    }
}

/// Reads an operation response while preserving the distinction between
/// smart-socket status and the human-readable operation payload.
pub async fn read_status_frame<R>(reader: &mut R) -> Result<(bool, Vec<u8>), AdbError>
where
    R: AsyncRead + Unpin,
{
    let mut status = [0u8; 4];
    reader
        .read_exact(&mut status)
        .await
        .map_err(map_read_error)?;
    match &status {
        b"OKAY" => Ok((true, read_frame(reader).await?)),
        b"FAIL" => Ok((false, read_frame(reader).await?)),
        _ => Err(AdbError::InvalidResponse(
            "Invalid ADB service status".into(),
        )),
    }
}

fn parse_payload_length(header: &[u8; HEADER_LENGTH]) -> Result<usize, AdbError> {
    if !header.iter().all(u8::is_ascii_hexdigit) {
        return Err(AdbError::InvalidResponse("Invalid ADB frame length".into()));
    }

    let header = std::str::from_utf8(header)
        .map_err(|_| AdbError::InvalidResponse("Invalid ADB frame header".into()))?;

    usize::from_str_radix(header, 16)
        .map_err(|_| AdbError::InvalidResponse("Invalid ADB frame length".into()))
}

fn map_read_error(error: std::io::Error) -> AdbError {
    match error.kind() {
        std::io::ErrorKind::UnexpectedEof => {
            AdbError::InvalidResponse("ADB server closed a partial response".into())
        }
        std::io::ErrorKind::TimedOut => AdbError::Timeout,
        _ => AdbError::ServerUnavailable,
    }
}

fn map_write_error(_: std::io::Error) -> AdbError {
    AdbError::ServerUnavailable
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[test]
    fn parses_hexadecimal_length() {
        assert_eq!(parse_payload_length(b"0062").unwrap(), 98);
    }

    #[test]
    fn parses_empty_and_maximum_lengths() {
        assert_eq!(parse_payload_length(b"0000").unwrap(), 0);
        assert_eq!(parse_payload_length(b"ffff").unwrap(), MAX_FRAME_LENGTH);
    }

    #[test]
    fn rejects_invalid_hex_headers() {
        for header in [b"zzzz", b"+001", b" 001", b"00\xff1"] {
            assert!(matches!(
                parse_payload_length(header),
                Err(AdbError::InvalidResponse(_))
            ));
        }
    }

    #[test]
    fn encodes_exact_request_and_boundaries() {
        assert_eq!(
            encode_frame(b"host:devices-l").unwrap(),
            b"000ehost:devices-l"
        );
        assert_eq!(
            encode_frame(&vec![0; MAX_FRAME_LENGTH]).unwrap().len(),
            4 + MAX_FRAME_LENGTH
        );
        assert!(matches!(
            encode_frame(&vec![0; MAX_FRAME_LENGTH + 1]),
            Err(AdbError::InvalidResponse(_))
        ));
    }

    #[tokio::test]
    async fn reads_fragmented_frame_and_empty_frame() {
        let (mut client, mut server) = duplex(32);
        let writer = tokio::spawn(async move {
            for part in [b"00".as_slice(), b"05", b"he", b"llo", b"0000"] {
                server.write_all(part).await.unwrap();
                tokio::task::yield_now().await;
            }
        });

        assert_eq!(read_frame(&mut client).await.unwrap(), b"hello");
        assert!(read_frame(&mut client).await.unwrap().is_empty());
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn writes_framed_request() {
        let (mut writer, mut reader) = duplex(64);
        write_request(&mut writer, "host:track-devices-l")
            .await
            .unwrap();
        assert_eq!(
            read_frame(&mut reader).await.unwrap(),
            b"host:track-devices-l"
        );
    }

    #[tokio::test]
    async fn reads_okay_status() {
        let mut input = &b"OKAY"[..];
        assert!(read_status(&mut input).await.is_ok());
    }

    #[tokio::test]
    async fn reads_operation_payload_for_okay_and_fail_statuses() {
        assert_eq!(
            read_status_frame(&mut &b"OKAY0005hello"[..]).await.unwrap(),
            (true, b"hello".to_vec())
        );
        assert_eq!(
            read_status_frame(&mut &b"FAIL0003bad"[..]).await.unwrap(),
            (false, b"bad".to_vec())
        );
    }

    #[tokio::test]
    async fn reads_fragmented_operation_status_and_payload() {
        let (mut client, mut server) = duplex(16);
        let writer = tokio::spawn(async move {
            for part in [b"OK".as_slice(), b"AY00", b"04", b"done"] {
                server.write_all(part).await.unwrap();
                tokio::task::yield_now().await;
            }
        });
        assert_eq!(
            read_status_frame(&mut client).await.unwrap(),
            (true, b"done".to_vec())
        );
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn reads_fragmented_status() {
        let (mut client, mut server) = duplex(8);
        let writer = tokio::spawn(async move {
            for byte in b"OKAY" {
                server.write_all(&[*byte]).await.unwrap();
                tokio::task::yield_now().await;
            }
        });
        assert!(read_status(&mut client).await.is_ok());
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn consumes_fail_payload_without_exposing_it() {
        let mut input = &b"FAIL0006secret"[..];
        assert!(matches!(
            read_status(&mut input).await,
            Err(AdbError::ServiceRejected)
        ));
        assert!(input.is_empty());
    }

    #[tokio::test]
    async fn rejects_empty_malformed_and_truncated_status() {
        for response in [&b"NOPE"[..], &b""[..], &b"OK"[..]] {
            assert!(read_status(&mut &response[..]).await.is_err());
        }
        assert!(matches!(
            read_status(&mut &b"FAIL0005no"[..]).await,
            Err(AdbError::InvalidResponse(_))
        ));
    }

    #[tokio::test]
    async fn rejects_truncated_and_invalid_frames() {
        assert!(read_frame(&mut &b"0005abc"[..]).await.is_err());
        assert!(matches!(
            read_frame(&mut &b"nope"[..]).await,
            Err(AdbError::InvalidResponse(_))
        ));
    }
}
