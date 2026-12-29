//! Isolated DS2 shell-v2 PTY qualification probe.
//!
//! This module is compiled only for tests. It deliberately does not call the
//! production ADB connection path, TerminalManager, IPC, local PTY, or host ADB.

use std::{future::Future, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf, split},
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};

use super::interactive::{
    InteractiveShellEnd, InteractiveShellError, InteractiveShellOutput, InteractiveShellWorker,
};
use crate::adb::protocol::{read_status, write_request};

const MAX_FEATURES: usize = 16 * 1024;
const MAX_FRAME: u32 = 1024 * 1024;
const MAX_INPUT: usize = 16 * 1024;
const MAX_MARKER_LINE: usize = 16 * 1024;
const INPUT_QUEUE_ITEMS: usize = 16;
const OUTPUT_QUEUE_ITEMS: usize = 1;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const QUALIFICATION_TIMEOUT: Duration = Duration::from_secs(5);
const TERM: &str = "xterm-256color";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeError {
    Cancelled,
    CapabilityMissing,
    ServiceRejected,
    InvalidSmartSocket,
    InvalidDimensions,
    InputEmpty,
    InputTooLarge,
    InputBackpressure,
    FrameTooLarge {
        packet_id: Option<u8>,
        declared_length: u32,
        buffered_bytes: usize,
    },
    MalformedFrame {
        packet_id: Option<u8>,
        declared_length: Option<u32>,
        buffered_bytes: usize,
        reason: &'static str,
    },
    QualificationMismatch {
        phase: &'static str,
        expected: &'static str,
        observed_bytes: usize,
    },
    TerminalDimensionsMismatch {
        phase: &'static str,
        expected_rows: u16,
        expected_columns: u16,
        observed: Option<(u16, u16)>,
        observed_bytes: usize,
    },
    MissingExit,
    TimedOut,
    Io,
    Interactive(InteractiveShellError),
}

impl From<InteractiveShellError> for ProbeError {
    fn from(error: InteractiveShellError) -> Self {
        Self::Interactive(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OutputFrame {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exit(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MarkerObservation {
    observed_bytes: usize,
    terminal_dimensions: Option<(u16, u16)>,
}

enum Control {
    Stdin(Vec<u8>),
    Resize(u16, u16),
    CloseStdin,
}

struct RemoteShellSession {
    control: mpsc::Sender<Control>,
    output: mpsc::Receiver<OutputFrame>,
    cancel: watch::Sender<bool>,
    failure: watch::Receiver<Option<ProbeError>>,
    task: JoinHandle<Result<u8, ProbeError>>,
}

impl RemoteShellSession {
    fn start<S>(stream: S) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (reader, writer) = split(stream);
        let (control_tx, control_rx) = mpsc::channel(INPUT_QUEUE_ITEMS);
        let (output_tx, output_rx) = mpsc::channel(OUTPUT_QUEUE_ITEMS);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (failure_tx, failure_rx) = watch::channel(None);
        let task = tokio::spawn(async move {
            let result = run_session(reader, writer, control_rx, output_tx, cancel_rx).await;
            if let Err(error) = result {
                failure_tx.send_replace(Some(error));
            }
            result
        });
        Self {
            control: control_tx,
            output: output_rx,
            cancel: cancel_tx,
            failure: failure_rx,
            task,
        }
    }

    fn stdin(&self, bytes: &[u8]) -> Result<(), ProbeError> {
        if bytes.is_empty() {
            return Err(ProbeError::InputEmpty);
        }
        if bytes.len() > MAX_INPUT {
            return Err(ProbeError::InputTooLarge);
        }
        self.control
            .try_send(Control::Stdin(bytes.to_vec()))
            .map_err(|_| ProbeError::InputBackpressure)
    }

    fn resize(&self, rows: u16, columns: u16) -> Result<(), ProbeError> {
        validate_dimensions(rows, columns)?;
        self.control
            .try_send(Control::Resize(rows, columns))
            .map_err(|_| ProbeError::InputBackpressure)
    }

    fn close_stdin(&self) -> Result<(), ProbeError> {
        self.control
            .try_send(Control::CloseStdin)
            .map_err(|_| ProbeError::InputBackpressure)
    }

    fn cancel(&self) {
        self.cancel.send_replace(true);
    }
}

impl Drop for RemoteShellSession {
    fn drop(&mut self) {
        // A dropped harness handle must still ask its owned I/O worker to close
        // the stream; the task handle itself may be detached by unwinding.
        self.cancel.send_replace(true);
    }
}

async fn negotiate<F, S>(
    mut feature_stream: F,
    mut shell_stream: S,
    transport_id: u32,
    rows: u16,
    columns: u16,
) -> Result<S, ProbeError>
where
    F: AsyncRead + AsyncWrite + Unpin,
    S: AsyncRead + AsyncWrite + Unpin,
{
    validate_dimensions(rows, columns)?;
    query_shell_v2(&mut feature_stream, transport_id).await?;
    open_interactive_pty(&mut shell_stream, transport_id, rows, columns).await?;
    Ok(shell_stream)
}

async fn query_shell_v2<S>(stream: &mut S, transport_id: u32) -> Result<(), ProbeError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_request(
        stream,
        &format!("host-transport-id:{transport_id}:features"),
    )
    .await
    .map_err(|_| ProbeError::Io)?;
    read_status(stream)
        .await
        .map_err(|_| ProbeError::ServiceRejected)?;
    let features = read_smart_payload(stream, MAX_FEATURES).await?;
    if !features
        .split(|byte| *byte == b',')
        .any(|feature| feature == b"shell_v2")
    {
        return Err(ProbeError::CapabilityMissing);
    }
    Ok(())
}

async fn open_interactive_pty<S>(
    stream: &mut S,
    transport_id: u32,
    rows: u16,
    columns: u16,
) -> Result<(), ProbeError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_request(stream, &format!("host:transport-id:{transport_id}"))
        .await
        .map_err(|_| ProbeError::Io)?;
    read_status(stream)
        .await
        .map_err(|_| ProbeError::ServiceRejected)?;

    // AOSP's ShellServiceString appends v2, TERM (when present), then pty.
    // Empty command after ':' requests an interactive remote PTY.
    let service = format!("shell,v2,TERM={TERM},pty:");
    write_request(stream, &service)
        .await
        .map_err(|_| ProbeError::Io)?;
    read_status(stream)
        .await
        .map_err(|_| ProbeError::ServiceRejected)?;

    // AOSP sends the initial winsize immediately after the service is opened.
    let initial_resize = encode_resize(rows, columns)?;
    stream
        .write_all(&initial_resize)
        .await
        .map_err(|_| ProbeError::Io)?;
    stream.flush().await.map_err(|_| ProbeError::Io)?;
    Ok(())
}

async fn negotiate_cancelled<S, F>(
    future: F,
    cancel: &mut watch::Receiver<bool>,
) -> Result<S, ProbeError>
where
    F: Future<Output = Result<S, ProbeError>>,
{
    tokio::select! {
        biased;
        changed = cancel.changed() => {
            let _ = changed;
            Err(ProbeError::Cancelled)
        }
        result = future => result,
    }
}

async fn read_smart_payload<R>(reader: &mut R, max: usize) -> Result<Vec<u8>, ProbeError>
where
    R: AsyncRead + Unpin,
{
    let mut header = [0u8; 4];
    reader
        .read_exact(&mut header)
        .await
        .map_err(|_| ProbeError::InvalidSmartSocket)?;
    if !header.iter().all(u8::is_ascii_hexdigit) {
        return Err(ProbeError::InvalidSmartSocket);
    }
    let length = usize::from_str_radix(
        std::str::from_utf8(&header).map_err(|_| ProbeError::InvalidSmartSocket)?,
        16,
    )
    .map_err(|_| ProbeError::InvalidSmartSocket)?;
    if length > max {
        return Err(ProbeError::InvalidSmartSocket);
    }
    let mut payload = vec![0; length];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(|_| ProbeError::InvalidSmartSocket)?;
    Ok(payload)
}

fn validate_dimensions(rows: u16, columns: u16) -> Result<(), ProbeError> {
    if !(1..=200).contains(&rows) || !(1..=240).contains(&columns) {
        return Err(ProbeError::InvalidDimensions);
    }
    Ok(())
}

fn encode_shell_frame(id: u8, payload: &[u8]) -> Result<Vec<u8>, ProbeError> {
    if payload.len() > MAX_FRAME as usize {
        return Err(ProbeError::FrameTooLarge {
            packet_id: None,
            declared_length: payload.len() as u32,
            buffered_bytes: 0,
        });
    }
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(id);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

fn append_marker_printf(command: &mut Vec<u8>, marker: &[u8]) {
    let split_at = marker.len() / 2;
    command.extend_from_slice(b"printf '%s%s\\n' '");
    command.extend_from_slice(&marker[..split_at]);
    command.extend_from_slice(b"' '");
    command.extend_from_slice(&marker[split_at..]);
    command.extend_from_slice(b"'\n");
}

fn marker_command(marker: &[u8]) -> Vec<u8> {
    let mut command = Vec::new();
    append_marker_printf(&mut command, marker);
    command
}

fn foreground_sleep_command(marker: &[u8]) -> Vec<u8> {
    let mut command = marker_command(marker);
    command.extend_from_slice(b"sleep 20\n");
    command
}

fn size_check_command(marker: &[u8]) -> Vec<u8> {
    let mut command = b"printf 'DS2_SIZE:'; stty size; ".to_vec();
    append_marker_printf(&mut command, marker);
    command
}

fn parse_terminal_dimensions(line: &[u8]) -> Option<(u16, u16)> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let line = line.strip_prefix(b"DS2_SIZE:")?;
    let line = std::str::from_utf8(line).ok()?;
    let mut fields = line.split_ascii_whitespace();
    let rows = fields.next()?.parse::<u16>().ok()?;
    let columns = fields.next()?.parse::<u16>().ok()?;
    if rows == 0 || columns == 0 || fields.next().is_some() {
        return None;
    }
    Some((rows, columns))
}

fn dimensions_mismatch(
    phase: &'static str,
    expected_rows: u16,
    expected_columns: u16,
    observation: MarkerObservation,
) -> ProbeError {
    ProbeError::TerminalDimensionsMismatch {
        phase,
        expected_rows,
        expected_columns,
        observed: observation.terminal_dimensions,
        observed_bytes: observation.observed_bytes,
    }
}

fn qualification_mismatch(
    phase: &'static str,
    expected: &'static str,
    observed_bytes: usize,
) -> ProbeError {
    ProbeError::QualificationMismatch {
        phase,
        expected,
        observed_bytes,
    }
}

fn encode_stdin(bytes: &[u8]) -> Result<Vec<u8>, ProbeError> {
    if bytes.is_empty() {
        return Err(ProbeError::InputEmpty);
    }
    if bytes.len() > MAX_INPUT {
        return Err(ProbeError::InputTooLarge);
    }
    encode_shell_frame(0, bytes)
}

fn encode_resize(rows: u16, columns: u16) -> Result<Vec<u8>, ProbeError> {
    validate_dimensions(rows, columns)?;
    let mut payload = format!("{rows}x{columns},0x0").into_bytes();
    // AOSP sends the terminating NUL as part of the ASCII winsize payload.
    payload.push(0);
    encode_shell_frame(5, &payload)
}

fn encode_close_stdin() -> Vec<u8> {
    vec![4, 0, 0, 0, 0]
}

async fn write_control<W>(writer: &mut W, control: Control) -> Result<bool, ProbeError>
where
    W: AsyncWrite + Unpin,
{
    let (frame, keep_open) = match control {
        Control::Stdin(bytes) => (encode_stdin(&bytes)?, true),
        Control::Resize(rows, columns) => (encode_resize(rows, columns)?, true),
        Control::CloseStdin => (encode_close_stdin(), false),
    };
    timeout(IO_TIMEOUT, writer.write_all(&frame))
        .await
        .map_err(|_| ProbeError::Io)?
        .map_err(|_| ProbeError::Io)?;
    writer.flush().await.map_err(|_| ProbeError::Io)?;
    Ok(keep_open)
}

async fn writer_loop<W>(
    mut writer: WriteHalf<W>,
    mut controls: mpsc::Receiver<Control>,
) -> Result<(), ProbeError>
where
    W: AsyncRead + AsyncWrite + Unpin,
{
    while let Some(control) = controls.recv().await {
        if !write_control(&mut writer, control).await? {
            return Ok(());
        }
    }
    writer
        .write_all(&encode_close_stdin())
        .await
        .map_err(|_| ProbeError::Io)?;
    writer.flush().await.map_err(|_| ProbeError::Io)?;
    Ok(())
}

async fn read_output_frame<R>(reader: &mut R) -> Result<Option<OutputFrame>, ProbeError>
where
    R: AsyncRead + Unpin,
{
    let mut id = [0u8; 1];
    match reader.read(&mut id).await {
        Ok(0) => return Err(ProbeError::MissingExit),
        Ok(_) => {}
        Err(_) => return Err(ProbeError::Io),
    }
    let mut rest = [0u8; 4];
    let mut header_bytes = 1;
    while header_bytes < 5 {
        let count = reader
            .read(&mut rest[header_bytes - 1..])
            .await
            .map_err(|_| ProbeError::Io)?;
        if count == 0 {
            return Err(ProbeError::MalformedFrame {
                packet_id: Some(id[0]),
                declared_length: None,
                buffered_bytes: header_bytes,
                reason: "EOF inside packet header",
            });
        }
        header_bytes += count;
    }
    let length = u32::from_le_bytes(rest);
    if length > MAX_FRAME {
        return Err(ProbeError::FrameTooLarge {
            packet_id: Some(id[0]),
            declared_length: length,
            buffered_bytes: header_bytes,
        });
    }
    if !matches!(id[0], 1..=3) {
        return Err(ProbeError::MalformedFrame {
            packet_id: Some(id[0]),
            declared_length: Some(length),
            buffered_bytes: header_bytes,
            reason: "packet ID is not valid in device-to-host direction",
        });
    }
    if id[0] == 3 && length != 1 {
        return Err(ProbeError::MalformedFrame {
            packet_id: Some(id[0]),
            declared_length: Some(length),
            buffered_bytes: header_bytes,
            reason: "exit packet payload must contain exactly one byte",
        });
    }
    let mut payload = vec![0; length as usize];
    let mut payload_bytes = 0;
    while payload_bytes < payload.len() {
        let count = reader
            .read(&mut payload[payload_bytes..])
            .await
            .map_err(|_| ProbeError::Io)?;
        if count == 0 {
            return Err(ProbeError::MalformedFrame {
                packet_id: Some(id[0]),
                declared_length: Some(length),
                buffered_bytes: header_bytes + payload_bytes,
                reason: "EOF inside packet payload",
            });
        }
        payload_bytes += count;
    }
    match id[0] {
        1 => Ok(Some(OutputFrame::Stdout(payload))),
        2 => Ok(Some(OutputFrame::Stderr(payload))),
        3 => Ok(Some(OutputFrame::Exit(payload[0]))),
        _ => unreachable!("packet IDs validated above"),
    }
}

async fn reader_loop<R>(
    mut reader: ReadHalf<R>,
    output: mpsc::Sender<OutputFrame>,
    mut cancel: watch::Receiver<bool>,
) -> Result<u8, ProbeError>
where
    R: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let frame = tokio::select! {
            biased;
            changed = cancel.changed() => {
                let _ = changed;
                return Err(ProbeError::Cancelled);
            }
            result = timeout(IO_TIMEOUT, read_output_frame(&mut reader)) => {
                result.map_err(|_| ProbeError::Io)??
            }
        };
        if let Some(OutputFrame::Exit(code)) = frame {
            tokio::select! {
                biased;
                changed = cancel.changed() => {
                    let _ = changed;
                    return Err(ProbeError::Cancelled);
                }
                result = output.send(OutputFrame::Exit(code)) => {
                    result.map_err(|_| ProbeError::Io)?;
                }
            }
            return Ok(code);
        }
        if let Some(frame) = frame {
            tokio::select! {
                biased;
                changed = cancel.changed() => {
                    let _ = changed;
                    return Err(ProbeError::Cancelled);
                }
                result = output.send(frame) => {
                    result.map_err(|_| ProbeError::Io)?;
                }
            }
        }
    }
}

async fn run_session<R, W>(
    reader: ReadHalf<R>,
    writer: WriteHalf<W>,
    controls: mpsc::Receiver<Control>,
    output: mpsc::Sender<OutputFrame>,
    mut cancel: watch::Receiver<bool>,
) -> Result<u8, ProbeError>
where
    R: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    W: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut reader_task = tokio::spawn(reader_loop(reader, output, cancel.clone()));
    let mut writer_task = Some(tokio::spawn(writer_loop(writer, controls)));
    let mut reader_joined = false;
    let result = loop {
        tokio::select! {
            biased;
            changed = cancel.changed() => {
                let _ = changed;
                break Err(ProbeError::Cancelled);
            }
            result = &mut reader_task => {
                reader_joined = true;
                break result.unwrap_or(Err(ProbeError::Io));
            }
            result = async {
                match writer_task.as_mut() {
                    Some(task) => Some(task.await),
                    None => std::future::pending().await,
                }
            } => {
                if let Some(joined) = result {
                    writer_task = None;
                    match joined {
                        Ok(Ok(())) => {},
                        _ => break Err(ProbeError::Io),
                    }
                }
            }
        }
    };
    if !reader_joined {
        reader_task.abort();
        let _ = reader_task.await;
    }
    if let Some(task) = writer_task {
        task.abort();
        let _ = task.await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::protocol::{encode_frame, read_frame};
    use std::net::SocketAddr;
    use tokio::{
        io::duplex,
        net::{TcpListener, TcpStream},
    };

    async fn respond_ok<S: AsyncWrite + Unpin>(stream: &mut S) {
        stream.write_all(b"OKAY").await.unwrap();
    }

    async fn respond_features<S: AsyncWrite + Unpin>(stream: &mut S, features: &[u8]) {
        respond_ok(stream).await;
        stream
            .write_all(&encode_frame(features).unwrap())
            .await
            .unwrap();
    }

    async fn read_request<S: AsyncRead + Unpin>(stream: &mut S) -> Vec<u8> {
        read_frame(stream).await.unwrap()
    }

    async fn qualified_pair(transport: u32) -> (RemoteShellSession, tokio::io::DuplexStream) {
        let (feature_client, mut feature_peer) = duplex(4096);
        let (shell_client, mut shell_peer) = duplex(4096);
        let server = tokio::spawn(async move {
            assert_eq!(
                read_request(&mut feature_peer).await,
                format!("host-transport-id:{transport}:features").as_bytes()
            );
            respond_features(&mut feature_peer, b"shell_v2").await;
            assert_eq!(
                read_request(&mut shell_peer).await,
                format!("host:transport-id:{transport}").as_bytes()
            );
            respond_ok(&mut shell_peer).await;
            assert_eq!(
                read_request(&mut shell_peer).await,
                format!("shell,v2,TERM={TERM},pty:").as_bytes()
            );
            respond_ok(&mut shell_peer).await;
            let initial = read_wire_frame(&mut shell_peer).await;
            assert_eq!(initial, encode_resize(24, 80).unwrap());
            shell_peer
        });
        let shell = negotiate(feature_client, shell_client, transport, 24, 80)
            .await
            .unwrap();
        let peer = server.await.unwrap();
        (RemoteShellSession::start(shell), peer)
    }

    async fn read_wire_frame<S: AsyncRead + Unpin>(stream: &mut S) -> Vec<u8> {
        let mut id = [0];
        stream.read_exact(&mut id).await.unwrap();
        let mut len = [0; 4];
        stream.read_exact(&mut len).await.unwrap();
        let size = u32::from_le_bytes(len) as usize;
        let mut payload = vec![0; size];
        stream.read_exact(&mut payload).await.unwrap();
        [id.to_vec(), len.to_vec(), payload].concat()
    }

    async fn read_wire_frame_before<S: AsyncRead + Unpin>(
        stream: &mut S,
        deadline: Instant,
    ) -> Result<Vec<u8>, ProbeError> {
        timeout_at(deadline, read_wire_frame(stream))
            .await
            .map_err(|_| ProbeError::TimedOut)
    }

    async fn connect_tcp(endpoint: SocketAddr) -> Result<TcpStream, ProbeError> {
        timeout(QUALIFICATION_TIMEOUT, TcpStream::connect(endpoint))
            .await
            .map_err(|_| ProbeError::TimedOut)?
            .map_err(|_| ProbeError::Io)
    }

    async fn open_configured_device_shell(
        endpoint: SocketAddr,
        transport_id: u32,
        rows: u16,
        columns: u16,
    ) -> Result<InteractiveShellWorker, ProbeError> {
        // This opt-in fixture supplies only the socket endpoint. Production
        // negotiation and worker framing handle the exact transport and PTY.
        eprintln!("DS2 live: phase: shell-v2 feature negotiation for supplied transport ID");
        let features = connect_tcp(endpoint).await?;

        eprintln!("DS2 live: phase: exact-transport interactive PTY service negotiation");
        let shell = connect_tcp(endpoint).await?;
        let stream = timeout(
            QUALIFICATION_TIMEOUT,
            super::super::interactive::negotiate_streams(
                features,
                shell,
                transport_id,
                rows,
                columns,
            ),
        )
        .await
        .map_err(|_| ProbeError::TimedOut)?
        .map_err(ProbeError::Interactive)?;
        Ok(InteractiveShellWorker::start(stream))
    }

    async fn read_until_marker(
        session: &mut InteractiveShellWorker,
        marker: &[u8],
    ) -> Result<MarkerObservation, ProbeError> {
        let read = async {
            let mut line = Vec::new();
            let mut discarding_long_line = false;
            let mut observed_bytes = 0usize;
            let mut terminal_dimensions = None;
            loop {
                match session.recv().await {
                    Some(
                        InteractiveShellOutput::Stdout(bytes)
                        | InteractiveShellOutput::Stderr(bytes),
                    ) => {
                        for byte in bytes {
                            observed_bytes = observed_bytes.saturating_add(1);
                            if byte == b'\n' {
                                if !discarding_long_line {
                                    if line.last() == Some(&b'\r') {
                                        line.pop();
                                    }
                                    if line == marker {
                                        return Ok(MarkerObservation {
                                            observed_bytes,
                                            terminal_dimensions,
                                        });
                                    }
                                    if terminal_dimensions.is_none() {
                                        terminal_dimensions = parse_terminal_dimensions(&line);
                                    }
                                }
                                line.clear();
                                discarding_long_line = false;
                            } else if !discarding_long_line {
                                if line.len() < MAX_MARKER_LINE {
                                    line.push(byte);
                                } else {
                                    line.clear();
                                    discarding_long_line = true;
                                }
                            }
                        }
                    }
                    None => {
                        return match session.wait().await {
                            InteractiveShellEnd::RemoteExit(_) => Err(ProbeError::MissingExit),
                            InteractiveShellEnd::Cancelled => Err(ProbeError::Cancelled),
                            InteractiveShellEnd::Failed(error) => {
                                Err(ProbeError::Interactive(error))
                            }
                        };
                    }
                }
            }
        };
        timeout(QUALIFICATION_TIMEOUT, read)
            .await
            .map_err(|_| ProbeError::TimedOut)?
    }

    async fn read_remote_exit(session: &mut InteractiveShellWorker) -> Result<u8, ProbeError> {
        eprintln!("DS2 live: draining trailing terminal output while awaiting shell exit");
        timeout(QUALIFICATION_TIMEOUT, async {
            let mut drained_frames = 0usize;
            while session.recv().await.is_some() {
                drained_frames = drained_frames.saturating_add(1);
            }
            eprintln!(
                "DS2 live: output stream closed after draining {drained_frames} trailing frame(s)"
            );
            match session.wait().await {
                InteractiveShellEnd::RemoteExit(code) => {
                    eprintln!("DS2 live: production worker published explicit exit status {code}");
                    Ok(code)
                }
                InteractiveShellEnd::Cancelled => {
                    eprintln!("DS2 live: worker outcome was local cancellation");
                    Err(ProbeError::Cancelled)
                }
                InteractiveShellEnd::Failed(error) => {
                    eprintln!("DS2 live: worker outcome was failure {error:?}");
                    Err(ProbeError::Interactive(error))
                }
            }
        })
        .await
        .map_err(|_| ProbeError::TimedOut)?
    }

    async fn next_probe_output(
        session: &mut RemoteShellSession,
    ) -> Result<Option<OutputFrame>, ProbeError> {
        if let Some(error) = *session.failure.borrow() {
            return Err(error);
        }
        match session.output.recv().await {
            Some(frame) => Ok(Some(frame)),
            None => {
                let _ = session.failure.changed().await;
                if let Some(error) = *session.failure.borrow() {
                    Err(error)
                } else {
                    Ok(None)
                }
            }
        }
    }

    async fn synthetic_tcp_pair(
        send_buffer_size: Option<u32>,
        deadline: Instant,
    ) -> Result<(TcpStream, TcpStream), ProbeError> {
        eprintln!("DS2b kernel TCP: binding synthetic loopback listener");
        let listener = timeout_at(deadline, TcpListener::bind("127.0.0.1:0"))
            .await
            .map_err(|_| ProbeError::TimedOut)?
            .map_err(|_| ProbeError::Io)?;
        let endpoint = listener.local_addr().unwrap();
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        if let Some(size) = send_buffer_size {
            socket.set_send_buffer_size(size).unwrap();
        }
        eprintln!("DS2b kernel TCP: connecting and accepting loopback peer");
        let (client, (server, _)) = timeout_at(deadline, async {
            tokio::try_join!(socket.connect(endpoint), listener.accept())
        })
        .await
        .map_err(|_| ProbeError::TimedOut)?
        .map_err(|_| ProbeError::Io)?;
        Ok((client, server))
    }

    #[tokio::test]
    async fn negotiates_exact_transport_and_interactive_pty_service() {
        let (mut session, mut peer) = qualified_pair(41).await;
        let command = b"printf ok\n";
        session.stdin(command).unwrap();
        assert_eq!(
            read_wire_frame(&mut peer).await,
            encode_stdin(command).unwrap()
        );
        session.cancel();
        assert_eq!(
            timeout(IO_TIMEOUT, &mut session.task)
                .await
                .unwrap()
                .unwrap(),
            Err(ProbeError::Cancelled)
        );
    }

    #[tokio::test]
    async fn rejects_missing_shell_v2_capability_without_opening_shell_service() {
        let (client, mut peer) = duplex(1024);
        let server = tokio::spawn(async move {
            assert_eq!(
                read_request(&mut peer).await,
                b"host-transport-id:7:features"
            );
            respond_features(&mut peer, b"cmd,shell_v1").await;
        });
        let (shell_client, mut shell_peer) = duplex(1024);
        assert!(matches!(
            negotiate(client, shell_client, 7, 24, 80).await,
            Err(ProbeError::CapabilityMissing)
        ));
        server.await.unwrap();
        let mut byte = [0];
        assert_eq!(shell_peer.read(&mut byte).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn rejects_feature_and_shell_service_failures() {
        let (client, mut peer) = duplex(1024);
        let server = tokio::spawn(async move {
            assert_eq!(
                read_request(&mut peer).await,
                b"host-transport-id:8:features"
            );
            peer.write_all(b"FAIL0003bad").await.unwrap();
        });
        let (shell_client, _shell_peer) = duplex(1024);
        assert!(matches!(
            negotiate(client, shell_client, 8, 24, 80).await,
            Err(ProbeError::ServiceRejected)
        ));
        server.await.unwrap();

        let (features, mut feature_peer) = duplex(1024);
        let (shell, mut shell_peer) = duplex(1024);
        let server = tokio::spawn(async move {
            assert_eq!(
                read_request(&mut feature_peer).await,
                b"host-transport-id:9:features"
            );
            respond_features(&mut feature_peer, b"shell_v2").await;
            assert_eq!(read_request(&mut shell_peer).await, b"host:transport-id:9");
            respond_ok(&mut shell_peer).await;
            assert_eq!(
                read_request(&mut shell_peer).await,
                format!("shell,v2,TERM={TERM},pty:").as_bytes()
            );
            shell_peer.write_all(b"FAIL0003bad").await.unwrap();
        });
        assert!(matches!(
            negotiate(features, shell, 9, 24, 80).await,
            Err(ProbeError::ServiceRejected)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_wrong_transport_selection() {
        let (features, mut feature_peer) = duplex(1024);
        let (shell, mut shell_peer) = duplex(1024);
        let server = tokio::spawn(async move {
            assert_eq!(
                read_request(&mut feature_peer).await,
                b"host-transport-id:10:features"
            );
            respond_features(&mut feature_peer, b"shell_v2").await;
            assert_eq!(read_request(&mut shell_peer).await, b"host:transport-id:10");
            shell_peer.write_all(b"FAIL000cwrong target").await.unwrap();
        });
        assert!(matches!(
            negotiate(features, shell, 10, 24, 80).await,
            Err(ProbeError::ServiceRejected)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn encodes_binary_stdin_resize_and_close_stdin() {
        let bytes = [0, 3, 0x1b, 0xff, b'a'];
        let encoded = encode_stdin(&bytes).unwrap();
        assert_eq!(encoded, [vec![0, 5, 0, 0, 0], bytes.to_vec()].concat());
        assert_eq!(encode_close_stdin(), [4, 0, 0, 0, 0]);
        assert_eq!(encode_resize(31, 101).unwrap(), {
            let payload = b"31x101,0x0\0";
            [vec![5, payload.len() as u8, 0, 0, 0], payload.to_vec()].concat()
        });
        assert_eq!(encode_resize(0, 80), Err(ProbeError::InvalidDimensions));
        assert_eq!(encode_resize(24, 241), Err(ProbeError::InvalidDimensions));
        assert_eq!(encode_stdin(&[]), Err(ProbeError::InputEmpty));
        assert_eq!(
            encode_stdin(&vec![0; MAX_INPUT + 1]),
            Err(ProbeError::InputTooLarge)
        );
    }

    #[test]
    fn initial_size_command_observes_size_before_terminating_marker() {
        let command = size_check_command(b"__DS2_START__");
        let size = command
            .windows(b"stty size".len())
            .position(|w| w == b"stty size")
            .unwrap();
        let marker_printf = command
            .windows(b"'%s%s\\n'".len())
            .position(|w| w == b"'%s%s\\n'")
            .unwrap();
        assert!(size < marker_printf);
        assert!(
            !command
                .windows(b"__DS2_START__".len())
                .any(|window| window == b"__DS2_START__")
        );
    }

    #[test]
    fn parses_only_numeric_terminal_dimension_lines_with_crlf() {
        assert_eq!(
            parse_terminal_dimensions(b"DS2_SIZE:24 80\r"),
            Some((24, 80))
        );
        assert_eq!(
            parse_terminal_dimensions(b"DS2_SIZE:  37\t101  "),
            Some((37, 101))
        );
        assert_eq!(parse_terminal_dimensions(b"$ stty size"), None);
        assert_eq!(parse_terminal_dimensions(b"DS2_SIZE:24 80 cols"), None);
        assert_eq!(parse_terminal_dimensions(b"DS2_SIZE:0 80"), None);
    }

    #[tokio::test]
    async fn marker_reader_ignores_echo_and_substrings_across_fragmented_crlf_output() {
        let marker = b"__DS2_START__";
        let command = size_check_command(marker);
        assert!(!command.windows(marker.len()).any(|window| window == marker));

        let (client, mut peer) = duplex(256);
        let mut session = InteractiveShellWorker::start(client);
        let mut output = command.clone(); // PTY command echo.
        output.extend_from_slice(b"notice __DS2_START__ suffix\r\nDS2_SIZE:24 80\r\n");
        output.extend_from_slice(marker);
        output.extend_from_slice(b"\r\n");
        let writer = tokio::spawn(async move {
            let mut offset = 0;
            for size in [1usize, 2, 5, 3, 7, 4, 9, 1, 6, 2, 8, 5, 11, 3] {
                if offset == output.len() {
                    break;
                }
                let end = (offset + size).min(output.len());
                peer.write_all(&encode_shell_frame(1, &output[offset..end]).unwrap())
                    .await
                    .unwrap();
                offset = end;
            }
            if offset < output.len() {
                peer.write_all(&encode_shell_frame(1, &output[offset..]).unwrap())
                    .await
                    .unwrap();
            }
            peer
        });
        let observation = read_until_marker(&mut session, marker).await.unwrap();
        assert_eq!(observation.terminal_dimensions, Some((24, 80)));
        assert!(observation.observed_bytes >= command.len());
        let _peer = writer.await.unwrap();
        session.cancel();
        assert_eq!(session.wait().await, InteractiveShellEnd::Cancelled);
    }

    #[tokio::test]
    async fn decodes_fragmented_and_coalesced_binary_output_and_exit() {
        let (mut client, mut peer) = duplex(64);
        let frames = [
            encode_shell_frame(1, &[0, 0xff, b'x']).unwrap(),
            encode_shell_frame(2, b"stderr").unwrap(),
            encode_shell_frame(3, &[17]).unwrap(),
        ]
        .concat();
        let writer = tokio::spawn(async move {
            for fragment in frames.chunks(2) {
                peer.write_all(fragment).await.unwrap();
            }
        });
        assert_eq!(
            read_output_frame(&mut client).await.unwrap(),
            Some(OutputFrame::Stdout(vec![0, 0xff, b'x']))
        );
        assert_eq!(
            read_output_frame(&mut client).await.unwrap(),
            Some(OutputFrame::Stderr(b"stderr".to_vec()))
        );
        assert_eq!(
            read_output_frame(&mut client).await.unwrap(),
            Some(OutputFrame::Exit(17))
        );
        writer.await.unwrap();

        let mut coalesced = &[
            encode_shell_frame(1, b"one").unwrap(),
            encode_shell_frame(3, &[0]).unwrap(),
        ]
        .concat()[..];
        assert_eq!(
            read_output_frame(&mut coalesced).await.unwrap(),
            Some(OutputFrame::Stdout(b"one".to_vec()))
        );
        assert_eq!(
            read_output_frame(&mut coalesced).await.unwrap(),
            Some(OutputFrame::Exit(0))
        );

        assert_eq!(
            read_output_frame(&mut &encode_shell_frame(1, b"").unwrap()[..])
                .await
                .unwrap(),
            Some(OutputFrame::Stdout(Vec::new()))
        );
    }

    #[tokio::test]
    async fn rejects_malformed_oversized_and_unconfirmed_exit_frames() {
        assert_eq!(
            read_output_frame(&mut &b"\x03\x00\x00\x00\x00"[..]).await,
            Err(ProbeError::MalformedFrame {
                packet_id: Some(3),
                declared_length: Some(0),
                buffered_bytes: 5,
                reason: "exit packet payload must contain exactly one byte",
            })
        );
        assert_eq!(
            read_output_frame(&mut &b"\x03\x02\x00\x00\x00xx"[..]).await,
            Err(ProbeError::MalformedFrame {
                packet_id: Some(3),
                declared_length: Some(2),
                buffered_bytes: 5,
                reason: "exit packet payload must contain exactly one byte",
            })
        );
        for id in [0u8, 4, 5, 0xff] {
            let packet = [id, 0, 0, 0, 0];
            assert_eq!(
                read_output_frame(&mut &packet[..]).await,
                Err(ProbeError::MalformedFrame {
                    packet_id: Some(id),
                    declared_length: Some(0),
                    buffered_bytes: 5,
                    reason: "packet ID is not valid in device-to-host direction",
                })
            );
        }
        assert_eq!(
            read_output_frame(&mut &b"\x01\x02\x00"[..]).await,
            Err(ProbeError::MalformedFrame {
                packet_id: Some(1),
                declared_length: None,
                buffered_bytes: 3,
                reason: "EOF inside packet header",
            })
        );
        assert_eq!(
            read_output_frame(&mut &b"\x02\x03\x00\x00\x00x"[..]).await,
            Err(ProbeError::MalformedFrame {
                packet_id: Some(2),
                declared_length: Some(3),
                buffered_bytes: 6,
                reason: "EOF inside packet payload",
            })
        );
        let oversized = [vec![1], (MAX_FRAME + 1).to_le_bytes().to_vec()].concat();
        assert_eq!(
            read_output_frame(&mut &oversized[..]).await,
            Err(ProbeError::FrameTooLarge {
                packet_id: Some(1),
                declared_length: MAX_FRAME + 1,
                buffered_bytes: 5,
            })
        );
        assert_eq!(
            read_output_frame(&mut &b""[..]).await,
            Err(ProbeError::MissingExit)
        );
        assert_eq!(
            encode_shell_frame(1, &vec![0; MAX_FRAME as usize + 1]),
            Err(ProbeError::FrameTooLarge {
                packet_id: None,
                declared_length: MAX_FRAME + 1,
                buffered_bytes: 0,
            })
        );
    }

    #[tokio::test]
    async fn exposes_structural_decoder_failure_to_live_qualification_reader() {
        let (client, mut peer) = duplex(64);
        let mut session = RemoteShellSession::start(client);
        peer.write_all(b"\x05\x00\x00\x00\x00").await.unwrap();
        assert_eq!(
            next_probe_output(&mut session).await,
            Err(ProbeError::MalformedFrame {
                packet_id: Some(5),
                declared_length: Some(0),
                buffered_bytes: 5,
                reason: "packet ID is not valid in device-to-host direction",
            })
        );
        assert_eq!(
            (&mut session.task).await.unwrap(),
            Err(ProbeError::MalformedFrame {
                packet_id: Some(5),
                declared_length: Some(0),
                buffered_bytes: 5,
                reason: "packet ID is not valid in device-to-host direction",
            })
        );
    }

    #[tokio::test]
    async fn cancellation_during_setup_drops_synthetic_connection() {
        let (features, mut peer) = duplex(1024);
        let (shell, _shell_peer) = duplex(1024);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            negotiate_cancelled(negotiate(features, shell, 22, 24, 80), &mut cancel_rx).await
        });
        assert_eq!(
            read_request(&mut peer).await,
            b"host-transport-id:22:features"
        );
        cancel_tx.send_replace(true);
        assert!(matches!(task.await.unwrap(), Err(ProbeError::Cancelled)));
        let mut byte = [0];
        assert_eq!(peer.read(&mut byte).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn cancellation_during_blocked_read_and_write_closes_local_stream() {
        let (mut session, mut peer) = qualified_pair(23).await;
        session.stdin(&vec![0xaa; MAX_INPUT]).unwrap();
        // Leave the peer unread so the 16 KiB stdin write blocks on the small duplex socket.
        tokio::time::sleep(Duration::from_millis(10)).await;
        session.cancel();
        assert_eq!(
            timeout(IO_TIMEOUT, &mut session.task)
                .await
                .unwrap()
                .unwrap(),
            Err(ProbeError::Cancelled)
        );
        assert!(session.output.try_recv().is_err());
        let mut remaining = [0; 4096];
        loop {
            let count = timeout(IO_TIMEOUT, peer.read(&mut remaining))
                .await
                .unwrap()
                .unwrap();
            if count == 0 {
                break;
            }
        }
    }

    #[tokio::test]
    async fn output_backpressure_does_not_starve_input_or_resize() {
        let (mut session, mut peer) = qualified_pair(24).await;
        peer.write_all(&encode_shell_frame(1, b"first").unwrap())
            .await
            .unwrap();
        peer.write_all(&encode_shell_frame(2, b"second").unwrap())
            .await
            .unwrap();
        tokio::task::yield_now().await;
        session.stdin(&[0x03, 0, 0xff]).unwrap();
        session.resize(40, 120).unwrap();
        assert_eq!(
            read_wire_frame(&mut peer).await,
            encode_stdin(&[0x03, 0, 0xff]).unwrap()
        );
        assert_eq!(
            read_wire_frame(&mut peer).await,
            encode_resize(40, 120).unwrap()
        );
        assert_eq!(
            session.output.recv().await,
            Some(OutputFrame::Stdout(b"first".to_vec()))
        );
        assert_eq!(
            session.output.recv().await,
            Some(OutputFrame::Stderr(b"second".to_vec()))
        );
        session.cancel();
        assert_eq!(
            (&mut session.task).await.unwrap(),
            Err(ProbeError::Cancelled)
        );
    }

    #[tokio::test]
    async fn concurrent_sessions_keep_transport_and_output_isolated() {
        let (mut first, mut first_peer) = qualified_pair(25).await;
        let (mut second, mut second_peer) = qualified_pair(26).await;
        first.stdin(b"A\0\xff").unwrap();
        second.stdin(b"B\x03").unwrap();
        assert_eq!(
            read_wire_frame(&mut first_peer).await,
            encode_stdin(b"A\0\xff").unwrap()
        );
        assert_eq!(
            read_wire_frame(&mut second_peer).await,
            encode_stdin(b"B\x03").unwrap()
        );
        first_peer
            .write_all(&encode_shell_frame(1, b"first").unwrap())
            .await
            .unwrap();
        second_peer
            .write_all(&encode_shell_frame(1, b"second").unwrap())
            .await
            .unwrap();
        assert_eq!(
            first.output.recv().await,
            Some(OutputFrame::Stdout(b"first".to_vec()))
        );
        assert_eq!(
            second.output.recv().await,
            Some(OutputFrame::Stdout(b"second".to_vec()))
        );
        first.cancel();
        second.cancel();
        assert_eq!((&mut first.task).await.unwrap(), Err(ProbeError::Cancelled));
        assert_eq!(
            (&mut second.task).await.unwrap(),
            Err(ProbeError::Cancelled)
        );
    }

    #[tokio::test]
    async fn bounded_control_queue_reports_backpressure_and_close_stdin() {
        let (mut session, _peer) = qualified_pair(27).await;
        for _ in 0..INPUT_QUEUE_ITEMS {
            session.stdin(b"x").unwrap();
        }
        assert_eq!(
            session.stdin(b"overflow"),
            Err(ProbeError::InputBackpressure)
        );
        session.cancel();
        assert_eq!(
            (&mut session.task).await.unwrap(),
            Err(ProbeError::Cancelled)
        );

        let (mut session, mut peer) = qualified_pair(28).await;
        session.close_stdin().unwrap();
        assert_eq!(read_wire_frame(&mut peer).await, encode_close_stdin());
        session.cancel();
        assert_eq!(
            (&mut session.task).await.unwrap(),
            Err(ProbeError::Cancelled)
        );
    }

    #[tokio::test]
    #[ignore = "opt-in loopback TCP qualification; run only where localhost bind is permitted"]
    async fn opt_in_kernel_tcp_qualification() {
        let deadline = Instant::now() + QUALIFICATION_TIMEOUT;
        eprintln!("DS2b kernel TCP: starting five-second end-to-end qualification");

        // First prove a full output channel does not block the independent TCP writer.
        let (client, mut peer) = synthetic_tcp_pair(None, deadline)
            .await
            .expect("loopback pair setup must complete within the total deadline");
        let mut session = InteractiveShellWorker::start(client);
        eprintln!("DS2b kernel TCP: phase 1, output backpressure and independent controls");
        let backpressure = async {
            timeout_at(
                deadline,
                peer.write_all(&encode_shell_frame(1, b"first").unwrap()),
            )
            .await
            .map_err(|_| ProbeError::TimedOut)?
            .map_err(|_| ProbeError::Io)?;
            timeout_at(
                deadline,
                peer.write_all(&encode_shell_frame(2, b"second").unwrap()),
            )
            .await
            .map_err(|_| ProbeError::TimedOut)?
            .map_err(|_| ProbeError::Io)?;
            timeout_at(deadline, async {
                while session.output_capacity() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .map_err(|_| ProbeError::TimedOut)?;
            session.stdin(&[0x03, 0, 0xff])?;
            session.resize(40, 120)?;
            if read_wire_frame_before(&mut peer, deadline).await?
                != encode_stdin(&[0x03, 0, 0xff]).unwrap()
            {
                return Err(qualification_mismatch(
                    "kernel stdin packet",
                    "encoded stdin frame",
                    0,
                ));
            }
            if read_wire_frame_before(&mut peer, deadline).await? != encode_resize(40, 120).unwrap()
            {
                return Err(qualification_mismatch(
                    "kernel resize packet",
                    "encoded resize frame",
                    0,
                ));
            }
            for expected in [
                InteractiveShellOutput::Stdout(b"first".to_vec()),
                InteractiveShellOutput::Stderr(b"second".to_vec()),
            ] {
                let frame = timeout_at(deadline, session.recv())
                    .await
                    .map_err(|_| ProbeError::TimedOut)?
                    .ok_or(ProbeError::Io)?;
                if frame != expected {
                    return Err(qualification_mismatch(
                        "kernel output frame",
                        "fixture frame",
                        0,
                    ));
                }
            }
            Ok::<(), ProbeError>(())
        }
        .await;

        eprintln!("DS2b kernel TCP: phase 1, cancelling and joining session worker");
        session.cancel();
        let worker = timeout_at(deadline, session.wait()).await;
        if let Err(error) = backpressure {
            panic!("DS2b kernel TCP phase 1 failed: {error:?}");
        }
        assert_eq!(worker.unwrap(), InteractiveShellEnd::Cancelled);
        eprintln!("DS2b kernel TCP: phase 1, verifying peer EOF");
        let mut byte = [0];
        assert_eq!(
            timeout_at(deadline, peer.read(&mut byte))
                .await
                .expect("peer EOF must occur within total deadline")
                .expect("peer read failed"),
            0
        );

        // A tiny send buffer plus an unread peer blocks stdin writes while the
        // reader is also blocked. Cancellation must settle both halves and close TCP.
        eprintln!("DS2b kernel TCP: phase 2, establishing small-buffer socket");
        let (client, mut peer) = synthetic_tcp_pair(Some(1024), deadline)
            .await
            .expect("second loopback pair setup must complete within total deadline");
        let mut blocked = InteractiveShellWorker::start(client);
        eprintln!("DS2b kernel TCP: phase 2, blocking writer and cancelling reader/writer");
        blocked.stdin(&vec![0xaa; MAX_INPUT]).unwrap();
        timeout_at(deadline, async {
            while blocked.input_capacity() != 16 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("writer did not take the bounded stdin packet before deadline");
        blocked.cancel();
        assert_eq!(
            timeout_at(deadline, blocked.wait())
                .await
                .expect("worker cleanup exceeded total deadline"),
            InteractiveShellEnd::Cancelled
        );
        eprintln!("DS2b kernel TCP: phase 2, draining peer until EOF");
        let mut drain = [0; 4096];
        loop {
            let count = timeout_at(deadline, peer.read(&mut drain))
                .await
                .expect("peer drain/EOF exceeded total deadline")
                .expect("peer read failed");
            if count == 0 {
                break;
            }
        }
        eprintln!("DS2b kernel TCP: qualification passed within five-second deadline");
    }

    #[tokio::test]
    #[ignore = "explicit live-device qualification; requires maintainer-supplied endpoint and transport ID"]
    async fn opt_in_live_android_device_qualification() {
        let endpoint_text = std::env::var("ADB_WORKBENCH_DS2_ENDPOINT")
            .expect("set ADB_WORKBENCH_DS2_ENDPOINT to the intended numeric IP:port");
        let endpoint: SocketAddr = endpoint_text
            .parse()
            .expect("ADB_WORKBENCH_DS2_ENDPOINT must be a numeric SocketAddr");
        let transport_id: u32 = std::env::var("ADB_WORKBENCH_DS2_TRANSPORT_ID")
            .expect("set ADB_WORKBENCH_DS2_TRANSPORT_ID to the exact current transport ID")
            .parse()
            .expect("ADB_WORKBENCH_DS2_TRANSPORT_ID must be a positive decimal integer");
        assert!(transport_id > 0, "transport ID must be positive");

        let mut session = open_configured_device_shell(endpoint, transport_id, 24, 80)
            .await
            .unwrap_or_else(|error| {
                panic!("live negotiation failed before shell-v2 frame decoding: {error:?}")
            });
        let interaction = async {
            eprintln!("DS2 live: phase: initial PTY dimensions");
            session
                .stdin(&size_check_command(b"__DS2_START__"))
                .map_err(|_| ProbeError::InputBackpressure)?;
            let initial = read_until_marker(&mut session, b"__DS2_START__").await?;
            if initial.terminal_dimensions != Some((24, 80)) {
                eprintln!(
                    "DS2 live: initial size check parsed dimensions {:?} across {} output bytes{}",
                    initial.terminal_dimensions,
                    initial.observed_bytes,
                    if initial.terminal_dimensions.is_none() {
                        "; no numeric dimension line observed"
                    } else {
                        ""
                    }
                );
                return Err(dimensions_mismatch(
                    "initial terminal dimensions",
                    24,
                    80,
                    initial,
                ));
            }

            eprintln!("DS2 live: phase: remote terminal resize");
            session.resize(37, 101)?;
            session
                .stdin(&size_check_command(b"__DS2_RESIZED__"))
                .map_err(|_| ProbeError::InputBackpressure)?;
            let resized = read_until_marker(&mut session, b"__DS2_RESIZED__").await?;
            if resized.terminal_dimensions != Some((37, 101)) {
                eprintln!(
                    "DS2 live: resized size check parsed dimensions {:?} across {} output bytes{}",
                    resized.terminal_dimensions,
                    resized.observed_bytes,
                    if resized.terminal_dimensions.is_none() {
                        "; no numeric dimension line observed"
                    } else {
                        ""
                    }
                );
                return Err(dimensions_mismatch(
                    "resized terminal dimensions",
                    37,
                    101,
                    resized,
                ));
            }

            eprintln!("DS2 live: phase: controlled foreground command interruption");
            session
                .stdin(&foreground_sleep_command(b"__DS2_SLEEPING__"))
                .map_err(|_| ProbeError::InputBackpressure)?;
            let _ = read_until_marker(&mut session, b"__DS2_SLEEPING__").await?;
            session.stdin(&[0x03])?;
            session
                .stdin(&marker_command(b"__DS2_INTERRUPTED__"))
                .map_err(|_| ProbeError::InputBackpressure)?;
            read_until_marker(&mut session, b"__DS2_INTERRUPTED__").await?;

            eprintln!("DS2 live: phase: explicit shell exit and exit-status packet");
            session
                .stdin(b"exit 7\n")
                .map_err(|_| ProbeError::InputBackpressure)?;
            let code = read_remote_exit(&mut session).await?;
            if code != 7 {
                return Err(qualification_mismatch("remote exit status", "7", 1));
            }
            let worker_end = timeout(QUALIFICATION_TIMEOUT, session.wait())
                .await
                .map_err(|_| ProbeError::TimedOut)?;
            if worker_end != InteractiveShellEnd::RemoteExit(7) {
                return Err(qualification_mismatch("session worker exit status", "7", 1));
            }
            Ok(())
        }
        .await;

        if interaction.is_err() {
            eprintln!(
                "DS2 live: interaction failed (no payload logged): {interaction:?}; cancelling local session"
            );
            session.cancel();
            match timeout(QUALIFICATION_TIMEOUT, session.wait()).await {
                Ok(InteractiveShellEnd::Cancelled) => {
                    eprintln!("DS2 live: local session worker settled after cancellation")
                }
                Ok(end) => {
                    eprintln!("DS2 live: local session ended during cancellation cleanup: {end:?}")
                }
                Err(_) => eprintln!(
                    "DS2 live: local session worker did not settle within five-second cleanup bound"
                ),
            }
        }
        interaction
            .unwrap_or_else(|error| panic!("interactive PTY qualification failed: {error:?}"));

        // This is a second, explicit qualification session to check local cancel
        // cleanup. It does not reconnect after failure or infer remote termination.
        eprintln!("DS2 live: phase: open separate session for local cancellation cleanup");
        let mut cancellation_session = open_configured_device_shell(endpoint, transport_id, 24, 80)
            .await
            .unwrap_or_else(|error| {
                panic!("local-cancel session negotiation failed before frame decoding: {error:?}")
            });
        cancellation_session.cancel();
        assert_eq!(
            timeout(QUALIFICATION_TIMEOUT, cancellation_session.wait())
                .await
                .expect("local worker did not settle after socket cancellation"),
            InteractiveShellEnd::Cancelled
        );
    }
}
