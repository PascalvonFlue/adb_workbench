//! Direct, fixed-command Android shell v2 execution.
//!
//! Smart-socket framing is used only for service negotiation. Shell payload framing is
//! decoded separately and incrementally so remote lengths never drive allocations.

use std::{sync::Arc, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::watch,
    time::timeout,
};

use crate::adb::{
    protocol::{read_status, write_request},
    server,
};

use super::{
    BindingCheck, DeviceAdbOperation, DeviceAvailabilityReason, DeviceBinding,
    DeviceInvalidationReason, refresh_binding,
};
use crate::terminal::{DeliveryFailure, OutputBuffer, OutputChannel};

const MAX_FEATURE_RESPONSE: usize = 16 * 1024;
// AOSP's current shell service MAX_PAYLOAD; payloads are still consumed in 16 KiB pieces.
pub(super) const MAX_SHELL_FRAME: u32 = 1024 * 1024;
const MAX_BOUNDED_OUTPUT: usize = 256 * 1024;
const BOUNDED_DEADLINE: Duration = Duration::from_secs(30);
const SETUP_DEADLINE: Duration = Duration::from_secs(8);
const FRAME_DEADLINE: Duration = Duration::from_secs(30);
// Some servers keep a shell socket open briefly after the exit packet. Bound the
// admission lifetime while allowing promptly delivered trailing protocol errors.
const POST_EXIT_DRAIN_GRACE: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_millis(250)
};
pub(super) const MAX_EMPTY_FRAMES: usize = 1024;

// DS2 remains an isolated qualification probe. It is compiled only with tests and
// is not reachable from TerminalManager or production IPC.
#[cfg(test)]
#[path = "shell_pty_probe.rs"]
mod pty_probe;

// DS3a prepares this isolated worker; a later lifecycle milestone will call it.
#[allow(dead_code)]
pub(crate) mod interactive;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ShellPacketKind {
    Stdout,
    Stderr,
    Exit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ShellFrameHeader {
    pub packet_id: u8,
    pub payload_len: u32,
    pub kind: ShellPacketKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ShellFrameError {
    TooLarge {
        packet_id: u8,
        declared_length: u32,
    },
    Malformed {
        packet_id: u8,
        declared_length: u32,
        reason: &'static str,
    },
}

pub(super) fn parse_shell_frame_header(
    packet_id: u8,
    declared_length: u32,
) -> Result<ShellFrameHeader, ShellFrameError> {
    if declared_length > MAX_SHELL_FRAME {
        return Err(ShellFrameError::TooLarge {
            packet_id,
            declared_length,
        });
    }
    let kind = match packet_id {
        1 => ShellPacketKind::Stdout,
        2 => ShellPacketKind::Stderr,
        3 if declared_length == 1 => ShellPacketKind::Exit,
        3 => {
            return Err(ShellFrameError::Malformed {
                packet_id,
                declared_length,
                reason: "exit packet payload must contain exactly one byte",
            });
        }
        _ => {
            return Err(ShellFrameError::Malformed {
                packet_id,
                declared_length,
                reason: "packet ID is not valid in device-to-host direction",
            });
        }
    };
    Ok(ShellFrameHeader {
        packet_id,
        payload_len: declared_length,
        kind,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ShellFailure {
    UnsupportedCapability,
    CapabilityFailed,
    ConnectionFailed,
    ProtocolFailed,
    MissingExitStatus,
    TimedOut,
    OutputLimitExceeded,
    DeliveryFailed,
    BindingInvalidated,
    TemporarilyUnavailable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunPolicy {
    Bounded,
    Continuous,
}

pub(super) async fn execute(
    operation: DeviceAdbOperation,
    binding: &DeviceBinding,
    output: Arc<OutputBuffer>,
    cancel: watch::Receiver<bool>,
) -> Result<u8, ShellFailure> {
    let policy = match operation {
        DeviceAdbOperation::GetProp | DeviceAdbOperation::WindowSize => RunPolicy::Bounded,
        DeviceAdbOperation::Logcat => RunPolicy::Continuous,
        _ => return Err(ShellFailure::ProtocolFailed),
    };
    let execution = execute_inner(operation, binding, output, cancel);
    match policy {
        RunPolicy::Bounded => timeout(BOUNDED_DEADLINE, execution)
            .await
            .map_err(|_| ShellFailure::TimedOut)?,
        RunPolicy::Continuous => execution.await,
    }
}

async fn execute_inner(
    operation: DeviceAdbOperation,
    binding: &DeviceBinding,
    output: Arc<OutputBuffer>,
    cancel: watch::Receiver<bool>,
) -> Result<u8, ShellFailure> {
    check_binding(binding)?;
    let endpoint = server::resolve_endpoint().map_err(|_| ShellFailure::ConnectionFailed)?;

    let supported = timeout(SETUP_DEADLINE, async {
        let stream = server::connect(&endpoint)
            .await
            .map_err(|_| ShellFailure::ConnectionFailed)?;
        acquire_shell_v2_capability(stream, binding.transport_id).await
    })
    .await
    .map_err(|_| ShellFailure::TimedOut)??;
    if !supported {
        return Err(ShellFailure::UnsupportedCapability);
    }

    check_binding(binding)?;
    let mut stream = timeout(SETUP_DEADLINE, async {
        let stream = server::connect(&endpoint)
            .await
            .map_err(|_| ShellFailure::ConnectionFailed)?;
        open_remote_shell(stream, binding.transport_id, operation, || {
            check_binding(binding)
        })
        .await
    })
    .await
    .map_err(|_| ShellFailure::TimedOut)??;

    check_binding(binding)?;
    read_shell_stream(&mut stream, &output, cancel, policy_for(operation)).await
}

async fn acquire_shell_v2_capability<S>(
    mut stream: S,
    transport_id: u32,
) -> Result<bool, ShellFailure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    request_service(
        &mut stream,
        &format!("host-transport-id:{transport_id}:features"),
        ShellFailure::CapabilityFailed,
    )
    .await?;
    // Smart-socket status framing is only used for this bounded feature payload.
    let mut header = [0u8; 4];
    stream
        .read_exact(&mut header)
        .await
        .map_err(|_| ShellFailure::CapabilityFailed)?;
    if !header.iter().all(u8::is_ascii_hexdigit) {
        return Err(ShellFailure::CapabilityFailed);
    }
    let length = usize::from_str_radix(
        std::str::from_utf8(&header).map_err(|_| ShellFailure::CapabilityFailed)?,
        16,
    )
    .map_err(|_| ShellFailure::CapabilityFailed)?;
    if length > MAX_FEATURE_RESPONSE {
        return Err(ShellFailure::CapabilityFailed);
    }
    let mut payload = vec![0; length];
    stream
        .read_exact(&mut payload)
        .await
        .map_err(|_| ShellFailure::CapabilityFailed)?;
    let supported = has_shell_v2_feature(&payload);
    payload.fill(0);
    Ok(supported)
}

async fn open_remote_shell<S>(
    mut stream: S,
    transport_id: u32,
    operation: DeviceAdbOperation,
    revalidate_binding: impl FnOnce() -> Result<(), ShellFailure>,
) -> Result<S, ShellFailure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    request_service(
        &mut stream,
        &format!("host:transport-id:{transport_id}"),
        ShellFailure::ConnectionFailed,
    )
    .await?;
    // Revalidate after selecting the explicit transport and immediately before starting it.
    revalidate_binding()?;
    let command = match operation {
        DeviceAdbOperation::GetProp => "getprop",
        DeviceAdbOperation::WindowSize => "wm size",
        DeviceAdbOperation::Logcat => "logcat",
        _ => return Err(ShellFailure::ProtocolFailed),
    };
    request_service(
        &mut stream,
        &format!("shell,v2,raw:{command}"),
        ShellFailure::ConnectionFailed,
    )
    .await?;
    // Client-to-device shell v2 packet: ID=CLOSE_STDIN (4), length=0 closes remote stdin.
    stream
        .write_all(&[4, 0, 0, 0, 0])
        .await
        .map_err(|_| ShellFailure::ConnectionFailed)?;
    stream
        .flush()
        .await
        .map_err(|_| ShellFailure::ConnectionFailed)?;
    Ok(stream)
}

async fn request_service<S>(
    stream: &mut S,
    service: &str,
    failure: ShellFailure,
) -> Result<(), ShellFailure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_request(stream, service).await.map_err(|_| failure)?;
    read_status(stream).await.map_err(|_| failure)
}

fn has_shell_v2_feature(features: &[u8]) -> bool {
    features
        .split(|byte| *byte == b',')
        .any(|feature| feature == b"shell_v2")
}

fn check_binding(binding: &DeviceBinding) -> Result<(), ShellFailure> {
    match refresh_binding(binding) {
        BindingCheck::Valid(_) => Ok(()),
        BindingCheck::TemporarilyUnavailable(DeviceAvailabilityReason::TrackerUnavailable)
        | BindingCheck::TemporarilyUnavailable(DeviceAvailabilityReason::ServerUnavailable)
        | BindingCheck::TemporarilyUnavailable(DeviceAvailabilityReason::ServerIncompatible) => {
            Err(ShellFailure::TemporarilyUnavailable)
        }
        BindingCheck::Invalidated(
            DeviceInvalidationReason::DeviceRemoved
            | DeviceInvalidationReason::TransportChanged
            | DeviceInvalidationReason::AuthorizationLost
            | DeviceInvalidationReason::DeviceNotReady
            | DeviceInvalidationReason::AmbiguousIdentity
            | DeviceInvalidationReason::DeviceContinuityLost
            | DeviceInvalidationReason::TrackerContinuityLost
            | DeviceInvalidationReason::ServerRestarted
            | DeviceInvalidationReason::ServerContinuityLost,
        ) => Err(ShellFailure::BindingInvalidated),
    }
}

fn policy_for(operation: DeviceAdbOperation) -> RunPolicy {
    match operation {
        DeviceAdbOperation::Logcat => RunPolicy::Continuous,
        _ => RunPolicy::Bounded,
    }
}

/// Incrementally consumes shell v2 frames. It never allocates based on a remote length.
async fn read_shell_stream<R>(
    reader: &mut R,
    output: &Arc<OutputBuffer>,
    mut cancel: watch::Receiver<bool>,
    policy: RunPolicy,
) -> Result<u8, ShellFailure>
where
    R: AsyncRead + Unpin,
{
    let mut aggregate = 0usize;
    let mut exit_code = None;
    let mut empty_frames = 0usize;
    loop {
        if let Some(code) = exit_code {
            let mut trailing = [0u8; 1];
            let drain = async {
                tokio::select! {
                    biased;
                    changed = cancel.changed() => {
                        let _ = changed;
                        Err(ShellFailure::DeliveryFailed)
                    }
                    result = reader.read(&mut trailing) => {
                        match result {
                            Ok(0) => Ok(()),
                            Ok(_) => Err(ShellFailure::ProtocolFailed),
                            Err(_) => Err(ShellFailure::ConnectionFailed),
                        }
                    }
                }
            };
            return match timeout(POST_EXIT_DRAIN_GRACE, drain).await {
                Ok(Ok(())) | Err(_) => Ok(code),
                Ok(Err(error)) => Err(error),
            };
        }
        let mut first = [0u8; 1];
        let read = tokio::select! {
            biased;
            changed = cancel.changed() => {
                let _ = changed;
                return Err(ShellFailure::DeliveryFailed);
            }
            read = reader.read(&mut first) => read.map_err(|_| ShellFailure::ConnectionFailed)?,
        };
        if read == 0 {
            return exit_code.ok_or(ShellFailure::MissingExitStatus);
        }
        let mut tail = [0u8; 4];
        let header_read = timeout(FRAME_DEADLINE, reader.read_exact(&mut tail)).await;
        if header_read.is_err() {
            return Err(ShellFailure::TimedOut);
        }
        header_read
            .expect("checked timeout")
            .map_err(|_| ShellFailure::ProtocolFailed)?;
        let header = parse_shell_frame_header(first[0], u32::from_le_bytes(tail))
            .map_err(|_| ShellFailure::ProtocolFailed)?;
        let length = header.payload_len;
        match header.kind {
            ShellPacketKind::Stdout | ShellPacketKind::Stderr => {
                if length == 0 {
                    empty_frames += 1;
                    if empty_frames > MAX_EMPTY_FRAMES {
                        return Err(ShellFailure::ProtocolFailed);
                    }
                    continue;
                }
                empty_frames = 0;
                if policy == RunPolicy::Bounded {
                    aggregate = aggregate
                        .checked_add(length as usize)
                        .ok_or(ShellFailure::OutputLimitExceeded)?;
                    if aggregate > MAX_BOUNDED_OUTPUT {
                        return Err(ShellFailure::OutputLimitExceeded);
                    }
                }
                let channel = if header.kind == ShellPacketKind::Stdout {
                    OutputChannel::Stdout
                } else {
                    OutputChannel::Stderr
                };
                let mut remaining = length as usize;
                while remaining > 0 {
                    let count = remaining.min(super::super::MAX_OUTPUT_CHUNK);
                    let mut bytes = vec![0; count];
                    let read = tokio::select! {
                        biased;
                        changed = cancel.changed() => {
                            let _ = changed;
                            return Err(ShellFailure::DeliveryFailed);
                        }
                        read = timeout(FRAME_DEADLINE, reader.read_exact(&mut bytes)) => {
                            read.map_err(|_| ShellFailure::TimedOut)?
                                .map_err(|_| ShellFailure::ProtocolFailed)?
                        }
                    };
                    let _ = read;
                    output
                        .push(bytes, channel, cancel.clone())
                        .await
                        .map_err(map_delivery)?;
                    remaining -= count;
                }
            }
            ShellPacketKind::Exit => {
                let mut code = [0u8; 1];
                timeout(FRAME_DEADLINE, reader.read_exact(&mut code))
                    .await
                    .map_err(|_| ShellFailure::TimedOut)?
                    .map_err(|_| ShellFailure::ProtocolFailed)?;
                exit_code = Some(code[0]);
            }
        }
    }
}

fn map_delivery(failure: DeliveryFailure) -> ShellFailure {
    match failure {
        DeliveryFailure::OutputLimitExceeded => ShellFailure::OutputLimitExceeded,
        DeliveryFailure::ConsumerAbandoned
        | DeliveryFailure::ConsumerStalled
        | DeliveryFailure::ManagerShutdown
        | DeliveryFailure::WorkerFailed => ShellFailure::DeliveryFailed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::protocol::read_frame;
    use crate::terminal::{DeliveryOutcome, OutputBuffer};
    use tokio::sync::watch;

    fn frame(id: u8, payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![id];
        bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    #[test]
    fn capability_requires_exact_shell_v2_feature_token() {
        assert!(has_shell_v2_feature(b"cmd,stat_v2,shell_v2"));
        assert!(!has_shell_v2_feature(b"cmd,shell_v2x"));
        assert!(!has_shell_v2_feature(b"shell_v1"));
    }

    #[tokio::test]
    async fn capability_and_shell_negotiation_use_explicit_transport_and_fixed_service() {
        let (mut client, mut server) = tokio::io::duplex(256);
        let feature_server = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut server).await.unwrap(),
                b"host-transport-id:37:features"
            );
            server.write_all(b"OKAY").await.unwrap();
            server
                .write_all(&crate::adb::protocol::encode_frame(b"cmd,shell_v2").unwrap())
                .await
                .unwrap();
        });
        assert!(acquire_shell_v2_capability(&mut client, 37).await.unwrap());
        feature_server.await.unwrap();

        let (mut client, mut server) = tokio::io::duplex(64);
        let oversized_feature_server = tokio::spawn(async move {
            let _ = read_frame(&mut server).await.unwrap();
            server.write_all(b"OKAY4001").await.unwrap();
        });
        assert_eq!(
            acquire_shell_v2_capability(&mut client, 37).await,
            Err(ShellFailure::CapabilityFailed)
        );
        oversized_feature_server.await.unwrap();

        let (mut client, mut server) = tokio::io::duplex(256);
        let revalidated = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_validation = revalidated.clone();
        let command_server = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut server).await.unwrap(),
                b"host:transport-id:37"
            );
            server.write_all(b"OKAY").await.unwrap();
            let shell_service = read_frame(&mut server).await.unwrap();
            assert!(server_validation.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(shell_service, b"shell,v2,raw:wm size");
            server.write_all(b"OKAY").await.unwrap();
            let mut close_stdin = [0; 5];
            server.read_exact(&mut close_stdin).await.unwrap();
            assert_eq!(close_stdin, [4, 0, 0, 0, 0]);
        });
        let shell = open_remote_shell(&mut client, 37, DeviceAdbOperation::WindowSize, || {
            revalidated.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            shell.read_u8().await.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        command_server.await.unwrap();
    }

    fn output() -> (Arc<OutputBuffer>, watch::Receiver<DeliveryOutcome>) {
        let (delivery, receiver) = watch::channel(DeliveryOutcome::Pending);
        (OutputBuffer::new(delivery), receiver)
    }

    fn stream(buffer: Arc<OutputBuffer>) -> crate::terminal::OutputStream {
        crate::terminal::OutputStream {
            closed: buffer.closed.subscribe(),
            delivery: buffer.delivery.subscribe(),
            buffer,
            terminal: false,
        }
    }

    #[tokio::test]
    async fn decodes_ordered_binary_stdout_stderr_and_exit() {
        let mut bytes = frame(1, &[0, 0xff, b'a']);
        bytes.extend(frame(2, b"err"));
        bytes.extend(frame(3, &[0]));
        let mut reader = std::io::Cursor::new(bytes);
        let (output, _) = output();
        let (_cancel_sender, cancel) = watch::channel(false);
        assert_eq!(
            read_shell_stream(&mut reader, &output, cancel, RunPolicy::Bounded).await,
            Ok(0)
        );
        let mut stream = stream(output);
        let first = stream.next().await.unwrap();
        assert_eq!(first.channel(), Some(OutputChannel::Stdout));
        assert_eq!(first.bytes(), &[0, 0xff, b'a']);
        first.ack();
        let second = stream.next().await.unwrap();
        assert_eq!(second.channel(), Some(OutputChannel::Stderr));
        assert_eq!(second.bytes(), b"err");
    }

    #[tokio::test]
    async fn rejects_missing_exit_status_and_malformed_frames() {
        let mut reader = std::io::Cursor::new(frame(1, b"x"));
        let (output, _) = output();
        let (_cancel_sender, cancel) = watch::channel(false);
        assert_eq!(
            read_shell_stream(&mut reader, &output, cancel, RunPolicy::Bounded).await,
            Err(ShellFailure::MissingExitStatus)
        );
        let mut reader = std::io::Cursor::new(vec![1, 0xff, 0xff, 0xff, 0xff]);
        let (_cancel_sender, cancel) = watch::channel(false);
        assert_eq!(
            read_shell_stream(&mut reader, &output, cancel, RunPolicy::Bounded).await,
            Err(ShellFailure::ProtocolFailed)
        );
        let mut reader = std::io::Cursor::new(frame(3, &[23]));
        let (_cancel_sender, cancel) = watch::channel(false);
        assert_eq!(
            read_shell_stream(&mut reader, &output, cancel, RunPolicy::Bounded).await,
            Ok(23)
        );
        let mut reader = std::io::Cursor::new(frame(3, &[0, 1]));
        let (_cancel_sender, cancel) = watch::channel(false);
        assert_eq!(
            read_shell_stream(&mut reader, &output, cancel, RunPolicy::Bounded).await,
            Err(ShellFailure::ProtocolFailed)
        );
        let mut reader = std::io::Cursor::new(vec![1, 2, 0, 0, 0, b'x']);
        let (_cancel_sender, cancel) = watch::channel(false);
        assert_eq!(
            read_shell_stream(&mut reader, &output, cancel, RunPolicy::Bounded).await,
            Err(ShellFailure::ProtocolFailed)
        );
    }

    #[tokio::test]
    async fn exit_status_bounds_connection_lifetime_and_rejects_prompt_trailing_data() {
        let (buffer, _) = output();
        let (mut writer, mut reader) = tokio::io::duplex(32);
        writer.write_all(&frame(3, &[7])).await.unwrap();
        let (_cancel_sender, cancel) = watch::channel(false);
        assert_eq!(
            tokio::time::timeout(
                Duration::from_millis(250),
                read_shell_stream(&mut reader, &buffer, cancel, RunPolicy::Continuous),
            )
            .await
            .expect("exit status must bound connection lifetime"),
            Ok(7),
        );
        drop(writer);

        let (buffer, _) = output();
        let (mut writer, mut reader) = tokio::io::duplex(32);
        writer.write_all(&frame(3, &[0])).await.unwrap();
        let (_cancel_sender, cancel) = watch::channel(false);
        let decode = read_shell_stream(&mut reader, &buffer, cancel, RunPolicy::Continuous);
        let trailing = async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            writer.write_all(&frame(3, &[1])).await.unwrap();
        };
        let (result, ()) = tokio::join!(decode, trailing);
        assert_eq!(result, Err(ShellFailure::ProtocolFailed));
    }

    #[tokio::test]
    async fn rejects_unknown_packet_and_limits_bounded_output() {
        let mut reader = std::io::Cursor::new(frame(9, b"x"));
        let (output, _) = output();
        let (_cancel_sender, cancel) = watch::channel(false);
        assert_eq!(
            read_shell_stream(&mut reader, &output, cancel, RunPolicy::Bounded).await,
            Err(ShellFailure::ProtocolFailed)
        );
        let too_large = vec![0u8; MAX_BOUNDED_OUTPUT + 1];
        let mut reader = std::io::Cursor::new(frame(1, &too_large));
        let (_cancel_sender, cancel) = watch::channel(false);
        assert_eq!(
            read_shell_stream(&mut reader, &output, cancel, RunPolicy::Bounded).await,
            Err(ShellFailure::OutputLimitExceeded)
        );
        let mut empty_flood = Vec::new();
        for _ in 0..=MAX_EMPTY_FRAMES {
            empty_flood.extend_from_slice(&[1, 0, 0, 0, 0]);
        }
        let mut reader = std::io::Cursor::new(empty_flood);
        let (_cancel_sender, cancel) = watch::channel(false);
        assert_eq!(
            read_shell_stream(&mut reader, &output, cancel, RunPolicy::Continuous).await,
            Err(ShellFailure::ProtocolFailed)
        );
    }

    #[tokio::test]
    async fn accepts_fragmented_frames_and_splits_large_payloads() {
        let (buffer, _) = output();
        let mut output_stream = stream(buffer.clone());
        let (mut writer, mut reader) = tokio::io::duplex(8);
        let mut wire = frame(1, &vec![0x7b; 20 * 1024]);
        wire.extend(frame(3, &[0]));
        let producer = tokio::spawn(async move {
            for byte in wire {
                writer.write_all(&[byte]).await.unwrap();
            }
        });
        let (_cancel_sender, cancel) = watch::channel(false);
        let decode = read_shell_stream(&mut reader, &buffer, cancel, RunPolicy::Bounded);
        let (result, producer_result) = tokio::join!(decode, producer);
        producer_result.unwrap();
        assert_eq!(result, Ok(0));
        let first = output_stream.next().await.unwrap();
        assert_eq!(first.bytes().len(), 16 * 1024);
        assert_eq!(first.bytes()[0], 0x7b);
        first.ack();
        let second = output_stream.next().await.unwrap();
        assert_eq!(second.bytes().len(), 4 * 1024);
        second.ack();
    }

    #[tokio::test]
    async fn continuous_stream_processes_sixteen_mib_with_bounded_delivery() {
        const FRAME_COUNT: usize = 1024;
        const FRAME_BYTES: usize = 16 * 1024;
        let (buffer, _) = output();
        let consumer_buffer = buffer.clone();
        let consumer = tokio::spawn(async move {
            let mut output_stream = stream(consumer_buffer.clone());
            let mut total = 0usize;
            let mut max_outstanding = 0usize;
            while let Some(chunk) = output_stream.next().await {
                assert!(chunk.bytes().len() <= super::super::super::MAX_OUTPUT_CHUNK);
                total += chunk.bytes().len();
                max_outstanding = max_outstanding.max(
                    super::super::super::OUTPUT_BUDGET - consumer_buffer.budget.available_permits(),
                );
                chunk.ack();
            }
            (total, max_outstanding)
        });

        let (mut writer, mut reader) = tokio::io::duplex(32 * 1024);
        let producer = tokio::spawn(async move {
            let payload = vec![0xa5; FRAME_BYTES];
            for _ in 0..FRAME_COUNT {
                writer.write_all(&frame(1, &payload)).await.unwrap();
            }
            writer.write_all(&frame(3, &[0])).await.unwrap();
        });
        let (_cancel_sender, cancel) = watch::channel(false);
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            read_shell_stream(&mut reader, &buffer, cancel, RunPolicy::Continuous),
        )
        .await
        .expect("continuous fixture must finish")
        .unwrap();
        producer.await.unwrap();
        buffer.close_after_worker().await;
        let (total, max_outstanding) = consumer.await.unwrap();
        assert_eq!(outcome, 0);
        assert_eq!(total, FRAME_COUNT * FRAME_BYTES);
        assert!(max_outstanding <= MAX_BOUNDED_OUTPUT);
    }

    #[tokio::test]
    async fn continuous_stream_accepts_slow_but_progressing_consumers() {
        let (buffer, _) = output();
        let consumer_buffer = buffer.clone();
        let consumer = tokio::spawn(async move {
            let mut output_stream = stream(consumer_buffer);
            let mut total = 0usize;
            while let Some(chunk) = output_stream.next().await {
                total += chunk.bytes().len();
                chunk.ack();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            total
        });
        let (mut writer, mut reader) = tokio::io::duplex(32 * 1024);
        let producer = tokio::spawn(async move {
            let payload = vec![0x5a; super::super::super::MAX_OUTPUT_CHUNK];
            for _ in 0..20 {
                writer.write_all(&frame(1, &payload)).await.unwrap();
            }
            writer.write_all(&frame(3, &[0])).await.unwrap();
        });
        let (_cancel_sender, cancel) = watch::channel(false);
        let outcome = tokio::time::timeout(
            Duration::from_secs(3),
            read_shell_stream(&mut reader, &buffer, cancel, RunPolicy::Continuous),
        )
        .await
        .expect("consumer makes regular progress")
        .unwrap();
        producer.await.unwrap();
        buffer.close_after_worker().await;
        assert_eq!(outcome, 0);
        assert_eq!(
            consumer.await.unwrap(),
            20 * super::super::super::MAX_OUTPUT_CHUNK
        );
    }

    #[tokio::test]
    async fn concurrent_continuous_streams_are_isolated_and_cancel_independently() {
        const CHUNK: usize = super::super::super::MAX_OUTPUT_CHUNK;
        let (stalled_buffer, _) = output();
        let (healthy_buffer, _) = output();
        let (mut stalled_writer, mut stalled_reader) = tokio::io::duplex(32 * 1024);
        let (mut healthy_writer, mut healthy_reader) = tokio::io::duplex(32 * 1024);
        let stalled_producer = tokio::spawn(async move {
            let payload = vec![0x11; CHUNK];
            for _ in 0..24 {
                if stalled_writer.write_all(&frame(1, &payload)).await.is_err() {
                    break;
                }
            }
        });
        let healthy_producer = tokio::spawn(async move {
            let payload = vec![0x22; CHUNK];
            for _ in 0..32 {
                healthy_writer.write_all(&frame(1, &payload)).await.unwrap();
            }
            healthy_writer.write_all(&frame(3, &[0])).await.unwrap();
        });
        let (stalled_sender, stalled_cancel) = watch::channel(false);
        let stalled_output = stalled_buffer.clone();
        let stalled_decoder = tokio::spawn(async move {
            let result = read_shell_stream(
                &mut stalled_reader,
                &stalled_output,
                stalled_cancel,
                RunPolicy::Continuous,
            )
            .await;
            stalled_output.close_after_worker().await;
            result
        });
        let healthy_consumer_buffer = healthy_buffer.clone();
        let healthy_consumer = tokio::spawn(async move {
            let mut stream = stream(healthy_consumer_buffer);
            let mut total = 0usize;
            while let Some(chunk) = stream.next().await {
                assert!(chunk.bytes().iter().all(|byte| *byte == 0x22));
                total += chunk.bytes().len();
                chunk.ack();
            }
            total
        });
        let healthy_output = healthy_buffer.clone();
        let (_healthy_sender, healthy_cancel) = watch::channel(false);
        let healthy_decoder = tokio::spawn(async move {
            let result = read_shell_stream(
                &mut healthy_reader,
                &healthy_output,
                healthy_cancel,
                RunPolicy::Continuous,
            )
            .await;
            healthy_output.close_after_worker().await;
            result
        });

        tokio::time::timeout(Duration::from_secs(2), async {
            while stalled_buffer.budget.available_permits() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("one stream reaches its own bounded delivery capacity");
        stalled_sender.send(true).unwrap();
        assert_eq!(
            stalled_decoder.await.unwrap(),
            Err(ShellFailure::DeliveryFailed)
        );
        assert_eq!(healthy_decoder.await.unwrap(), Ok(0));
        healthy_producer.await.unwrap();
        stalled_producer.await.unwrap();
        assert_eq!(healthy_consumer.await.unwrap(), 32 * CHUNK);
        stalled_buffer.clear_for_shutdown().await;
    }

    #[tokio::test]
    async fn cancellation_interrupts_an_idle_remote_read() {
        let (buffer, _) = output();
        let (_peer, mut reader) = tokio::io::duplex(8);
        let (cancel_sender, cancel) = watch::channel(false);
        let worker = tokio::spawn(async move {
            read_shell_stream(&mut reader, &buffer, cancel, RunPolicy::Continuous).await
        });
        cancel_sender.send(true).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), worker)
                .await
                .unwrap()
                .unwrap(),
            Err(ShellFailure::DeliveryFailed)
        );
    }

    #[tokio::test]
    async fn cancellation_remains_responsive_when_output_budget_is_saturated() {
        let (buffer, _) = output();
        let mut wire = Vec::new();
        for _ in 0..20 {
            wire.extend(frame(1, &vec![0x55; 16 * 1024]));
        }
        let mut reader = std::io::Cursor::new(wire);
        let worker_buffer = buffer.clone();
        let (cancel_sender, cancel) = watch::channel(false);
        let worker = tokio::spawn(async move {
            read_shell_stream(&mut reader, &worker_buffer, cancel, RunPolicy::Continuous).await
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while buffer.budget.available_permits() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fixture should saturate output budget");
        cancel_sender.send(true).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), worker)
                .await
                .unwrap()
                .unwrap(),
            Err(ShellFailure::DeliveryFailed)
        );
    }
}
