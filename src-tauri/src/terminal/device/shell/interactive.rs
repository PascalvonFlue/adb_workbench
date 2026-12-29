//! Internal interactive Android shell-v2 PTY transport.
//!
//! The worker owns one exact-transport smart-socket connection and keeps local
//! cancellation distinct from an explicit shell-v2 exit packet.

use std::{
    future::pending,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf, split},
    sync::{mpsc, watch},
    task::JoinHandle,
    time::timeout,
};

use crate::adb::server::{self, ServerEndpoint};

use super::{
    MAX_EMPTY_FRAMES, MAX_SHELL_FRAME, ShellFrameError, ShellPacketKind,
    acquire_shell_v2_capability, parse_shell_frame_header, request_service,
};

const MAX_INTERACTIVE_INPUT: usize = 16 * 1024;
const INPUT_QUEUE_ITEMS: usize = 16;
const OUTPUT_QUEUE_ITEMS: usize = 1;
const SETUP_TIMEOUT: Duration = Duration::from_secs(8);
const FRAME_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const TERM: &str = "xterm-256color";

fn encode_shell_packet(packet_id: u8, payload: &[u8]) -> Result<Vec<u8>, ShellFrameError> {
    if payload.len() > MAX_SHELL_FRAME as usize {
        return Err(ShellFrameError::TooLarge {
            packet_id,
            declared_length: payload.len() as u32,
        });
    }
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(packet_id);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InteractiveShellError {
    CancelledDuringSetup,
    UnsupportedShellV2,
    InvalidTransportId,
    CapabilityNegotiationFailed,
    ConnectionFailed,
    ServiceNegotiationFailed,
    InvalidDimensions,
    EmptyInput,
    InputTooLarge,
    InputQueueFull,
    InputQueueClosed,
    InputSequenceExhausted,
    OutputReceiverClosed,
    FrameTooLarge {
        packet_id: u8,
        declared_length: u32,
        buffered_bytes: usize,
    },
    MalformedFrame {
        packet_id: Option<u8>,
        declared_length: Option<u32>,
        buffered_bytes: usize,
        reason: &'static str,
    },
    UnexpectedEof,
    TimedOut,
    TransportFailure,
    WorkerFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InteractiveShellOutput {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InteractiveShellEnd {
    RemoteExit(u8),
    Cancelled,
    Failed(InteractiveShellError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Control {
    Stdin(Vec<u8>),
    Resize(u16, u16),
    CloseStdin,
}

pub(crate) struct InteractiveShellWorker {
    control: InteractiveShellControl,
    output: mpsc::Receiver<InteractiveShellOutput>,
    cancel: watch::Sender<bool>,
    task: Option<JoinHandle<InteractiveShellEnd>>,
    completed: Option<InteractiveShellEnd>,
}

#[derive(Clone)]
pub(crate) struct InteractiveShellControl {
    controls: mpsc::Sender<Control>,
    cancel: watch::Sender<bool>,
    next_input_sequence: Arc<StdMutex<u64>>,
}

impl InteractiveShellControl {
    pub(crate) fn stdin(&self, bytes: &[u8]) -> Result<u64, InteractiveShellError> {
        if bytes.is_empty() {
            return Err(InteractiveShellError::EmptyInput);
        }
        if bytes.len() > MAX_INTERACTIVE_INPUT {
            return Err(InteractiveShellError::InputTooLarge);
        }
        let mut next_input_sequence = self
            .next_input_sequence
            .lock()
            .expect("Android shell input sequence mutex poisoned");
        let sequence = *next_input_sequence;
        let next = sequence
            .checked_add(1)
            .ok_or(InteractiveShellError::InputSequenceExhausted)?;
        self.controls
            .try_send(Control::Stdin(bytes.to_vec()))
            .map_err(map_queue_error)?;
        *next_input_sequence = next;
        Ok(sequence)
    }

    pub(crate) fn resize(&self, rows: u16, columns: u16) -> Result<(), InteractiveShellError> {
        validate_dimensions(rows, columns)?;
        self.controls
            .try_send(Control::Resize(rows, columns))
            .map_err(map_queue_error)
    }

    pub(crate) fn cancel(&self) {
        self.cancel.send_replace(true);
    }
}

impl InteractiveShellWorker {
    /// Opens a shell-v2 PTY for exactly `transport_id`. Setup can be cancelled
    /// independently of any later stdin queue state.
    pub(crate) async fn connect(
        endpoint: &ServerEndpoint,
        transport_id: u32,
        rows: u16,
        columns: u16,
        mut setup_cancel: watch::Receiver<bool>,
    ) -> Result<Self, InteractiveShellError> {
        validate_transport_id(transport_id)?;
        validate_dimensions(rows, columns)?;
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let setup = async {
            let feature_stream = server::connect(endpoint)
                .await
                .map_err(|_| InteractiveShellError::ConnectionFailed)?;
            let supported = acquire_shell_v2_capability(feature_stream, transport_id)
                .await
                .map_err(|_| InteractiveShellError::CapabilityNegotiationFailed)?;
            if !supported {
                return Err(InteractiveShellError::UnsupportedShellV2);
            }
            let shell_stream = server::connect(endpoint)
                .await
                .map_err(|_| InteractiveShellError::ConnectionFailed)?;
            open_interactive_stream(shell_stream, transport_id, rows, columns).await
        };
        let stream = setup_with_cancel(setup, &mut setup_cancel).await?;
        Ok(Self::start_with_cancel(stream, cancel_tx, cancel_rx))
    }

    #[cfg(test)]
    pub(crate) fn start<S>(stream: S) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        Self::start_with_cancel(stream, cancel_tx, cancel_rx)
    }

    fn start_with_cancel<S>(
        stream: S,
        cancel: watch::Sender<bool>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (reader, writer) = split(stream);
        let (control_tx, control_rx) = mpsc::channel(INPUT_QUEUE_ITEMS);
        let (output_tx, output_rx) = mpsc::channel(OUTPUT_QUEUE_ITEMS);
        let next_input_sequence = Arc::new(StdMutex::new(0));
        let task = tokio::spawn(run_worker(reader, writer, control_rx, output_tx, cancel_rx));
        Self {
            control: InteractiveShellControl {
                controls: control_tx,
                cancel: cancel.clone(),
                next_input_sequence,
            },
            output: output_rx,
            cancel,
            task: Some(task),
            completed: None,
        }
    }

    /// Queues one binary stdin packet without waiting or retrying. A successful
    /// return means locally queued, not confirmed delivered to Android.
    pub(crate) fn stdin(&self, bytes: &[u8]) -> Result<u64, InteractiveShellError> {
        self.control.stdin(bytes)
    }

    pub(crate) fn resize(&self, rows: u16, columns: u16) -> Result<(), InteractiveShellError> {
        self.control.resize(rows, columns)
    }

    pub(crate) fn close_stdin(&self) -> Result<(), InteractiveShellError> {
        self.control
            .controls
            .try_send(Control::CloseStdin)
            .map_err(map_queue_error)
    }

    pub(crate) async fn recv(&mut self) -> Option<InteractiveShellOutput> {
        self.output.recv().await
    }

    #[cfg(test)]
    pub(super) fn output_capacity(&self) -> usize {
        self.output.capacity()
    }

    #[cfg(test)]
    pub(super) fn input_capacity(&self) -> usize {
        self.control.controls.capacity()
    }

    pub(crate) fn cancel(&self) {
        self.control.cancel();
    }

    pub(crate) fn control(&self) -> InteractiveShellControl {
        self.control.clone()
    }

    /// Joins the worker at most once. Repeated calls return the cached outcome.
    pub(crate) async fn wait(&mut self) -> InteractiveShellEnd {
        if let Some(completed) = self.completed {
            return completed;
        }
        let Some(task) = self.task.as_mut() else {
            return InteractiveShellEnd::Failed(InteractiveShellError::WorkerFailed);
        };
        let end = task.await.unwrap_or(InteractiveShellEnd::Failed(
            InteractiveShellError::WorkerFailed,
        ));
        // Keep the JoinHandle in `self` until the await completes. If the caller
        // cancels a wait future (for example, by applying a timeout), awaiting
        // `&mut JoinHandle` leaves the handle available for a later cleanup wait.
        self.task.take();
        self.completed = Some(end);
        end
    }
}

impl Drop for InteractiveShellWorker {
    fn drop(&mut self) {
        self.cancel.send_replace(true);
    }
}

pub(super) async fn negotiate_streams<F, S>(
    feature_stream: F,
    shell_stream: S,
    transport_id: u32,
    rows: u16,
    columns: u16,
) -> Result<S, InteractiveShellError>
where
    F: AsyncRead + AsyncWrite + Unpin,
    S: AsyncRead + AsyncWrite + Unpin,
{
    validate_transport_id(transport_id)?;
    validate_dimensions(rows, columns)?;
    let supported = acquire_shell_v2_capability(feature_stream, transport_id)
        .await
        .map_err(|_| InteractiveShellError::CapabilityNegotiationFailed)?;
    if !supported {
        return Err(InteractiveShellError::UnsupportedShellV2);
    }
    open_interactive_stream(shell_stream, transport_id, rows, columns).await
}

async fn open_interactive_stream<S>(
    mut shell_stream: S,
    transport_id: u32,
    rows: u16,
    columns: u16,
) -> Result<S, InteractiveShellError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    request_service(
        &mut shell_stream,
        &format!("host:transport-id:{transport_id}"),
        super::ShellFailure::ConnectionFailed,
    )
    .await
    .map_err(|_| InteractiveShellError::ServiceNegotiationFailed)?;
    request_service(
        &mut shell_stream,
        &format!("shell,v2,TERM={TERM},pty:"),
        super::ShellFailure::ConnectionFailed,
    )
    .await
    .map_err(|_| InteractiveShellError::ServiceNegotiationFailed)?;

    let payload = format!("{rows}x{columns},0x0\0");
    let resize = encode_shell_packet(5, payload.as_bytes())
        .map_err(|_| InteractiveShellError::InvalidDimensions)?;
    shell_stream
        .write_all(&resize)
        .await
        .map_err(|_| InteractiveShellError::TransportFailure)?;
    shell_stream
        .flush()
        .await
        .map_err(|_| InteractiveShellError::TransportFailure)?;
    Ok(shell_stream)
}

async fn wait_for_cancel(cancel: &mut watch::Receiver<bool>) {
    loop {
        if *cancel.borrow() {
            return;
        }
        if cancel.changed().await.is_err() {
            pending::<()>().await;
        }
    }
}

async fn setup_with_cancel<F, T>(
    setup: F,
    cancel: &mut watch::Receiver<bool>,
) -> Result<T, InteractiveShellError>
where
    F: std::future::Future<Output = Result<T, InteractiveShellError>>,
{
    tokio::select! {
        biased;
        _ = wait_for_cancel(cancel) => Err(InteractiveShellError::CancelledDuringSetup),
        result = timeout(SETUP_TIMEOUT, setup) => {
            result.map_err(|_| InteractiveShellError::TimedOut)?
        }
    }
}

fn validate_dimensions(rows: u16, columns: u16) -> Result<(), InteractiveShellError> {
    if !(1..=200).contains(&rows) || !(1..=240).contains(&columns) {
        return Err(InteractiveShellError::InvalidDimensions);
    }
    Ok(())
}

fn validate_transport_id(transport_id: u32) -> Result<(), InteractiveShellError> {
    if transport_id == 0 {
        return Err(InteractiveShellError::InvalidTransportId);
    }
    Ok(())
}

fn map_queue_error<T>(error: mpsc::error::TrySendError<T>) -> InteractiveShellError {
    match error {
        mpsc::error::TrySendError::Full(_) => InteractiveShellError::InputQueueFull,
        mpsc::error::TrySendError::Closed(_) => InteractiveShellError::InputQueueClosed,
    }
}

async fn next_control(
    controls: &mut mpsc::Receiver<Control>,
    pending_control: &mut Option<Control>,
) -> Option<Control> {
    if let Some(control) = pending_control.take() {
        Some(control)
    } else {
        controls.recv().await
    }
}

fn coalesce_adjacent_resizes(
    first: Control,
    controls: &mut mpsc::Receiver<Control>,
    pending_control: &mut Option<Control>,
) -> Control {
    let Control::Resize(mut rows, mut columns) = first else {
        return first;
    };
    while let Ok(control) = controls.try_recv() {
        match control {
            Control::Resize(next_rows, next_columns) => {
                rows = next_rows;
                columns = next_columns;
            }
            other => {
                *pending_control = Some(other);
                break;
            }
        }
    }
    Control::Resize(rows, columns)
}

async fn writer_loop<W>(
    mut writer: WriteHalf<W>,
    mut controls: mpsc::Receiver<Control>,
    mut cancel: watch::Receiver<bool>,
) -> Result<(), InteractiveShellError>
where
    W: AsyncRead + AsyncWrite + Unpin,
{
    let mut pending_control = None;
    loop {
        let control = tokio::select! {
            biased;
            changed = cancel.changed() => {
                let _ = changed;
                return Err(InteractiveShellError::TransportFailure);
            }
            control = next_control(&mut controls, &mut pending_control) => {
                control.ok_or(InteractiveShellError::InputQueueClosed)?
            }
        };
        let control = match control {
            Control::Resize(_, _) => {
                coalesce_adjacent_resizes(control, &mut controls, &mut pending_control)
            }
            control => control,
        };
        let frame = match control {
            Control::Stdin(bytes) => encode_shell_packet(0, &bytes),
            Control::Resize(rows, columns) => {
                let payload = format!("{rows}x{columns},0x0\0");
                encode_shell_packet(5, payload.as_bytes())
            }
            Control::CloseStdin => encode_shell_packet(4, &[]),
        }
        .map_err(map_frame_error)?;
        let write = async {
            writer
                .write_all(&frame)
                .await
                .map_err(|_| InteractiveShellError::TransportFailure)?;
            writer
                .flush()
                .await
                .map_err(|_| InteractiveShellError::TransportFailure)
        };
        tokio::select! {
            biased;
            changed = cancel.changed() => {
                let _ = changed;
                return Err(InteractiveShellError::TransportFailure);
            }
            result = timeout(WRITE_TIMEOUT, write) => {
                result.map_err(|_| InteractiveShellError::TimedOut)??;
            }
        }
    }
}

async fn reader_loop<R>(
    mut reader: ReadHalf<R>,
    output: mpsc::Sender<InteractiveShellOutput>,
    mut cancel: watch::Receiver<bool>,
) -> Result<u8, InteractiveShellError>
where
    R: AsyncRead + AsyncWrite + Unpin,
{
    let mut consecutive_empty_frames = 0usize;
    loop {
        let packet = tokio::select! {
            biased;
            changed = cancel.changed() => {
                let _ = changed;
                return Err(InteractiveShellError::TransportFailure);
            }
            packet = read_packet(&mut reader) => packet?,
        };
        match packet {
            Packet::Stdout(bytes) if bytes.is_empty() => {
                consecutive_empty_frames += 1;
                if consecutive_empty_frames > MAX_EMPTY_FRAMES {
                    return Err(InteractiveShellError::MalformedFrame {
                        packet_id: Some(1),
                        declared_length: Some(0),
                        buffered_bytes: 5,
                        reason: "too many consecutive empty output frames",
                    });
                }
            }
            Packet::Stderr(bytes) if bytes.is_empty() => {
                consecutive_empty_frames += 1;
                if consecutive_empty_frames > MAX_EMPTY_FRAMES {
                    return Err(InteractiveShellError::MalformedFrame {
                        packet_id: Some(2),
                        declared_length: Some(0),
                        buffered_bytes: 5,
                        reason: "too many consecutive empty output frames",
                    });
                }
            }
            Packet::Stdout(bytes) => {
                consecutive_empty_frames = 0;
                send_output(&output, InteractiveShellOutput::Stdout(bytes), &mut cancel).await?;
            }
            Packet::Stderr(bytes) => {
                consecutive_empty_frames = 0;
                send_output(&output, InteractiveShellOutput::Stderr(bytes), &mut cancel).await?;
            }
            Packet::Exit(code) => return Ok(code),
        }
    }
}

async fn send_output(
    output: &mpsc::Sender<InteractiveShellOutput>,
    event: InteractiveShellOutput,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), InteractiveShellError> {
    tokio::select! {
        biased;
        changed = cancel.changed() => {
            let _ = changed;
            Err(InteractiveShellError::TransportFailure)
        }
        result = output.send(event) => {
            result.map_err(|_| InteractiveShellError::OutputReceiverClosed)
        }
    }
}

enum Packet {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exit(u8),
}

async fn read_packet<R>(reader: &mut R) -> Result<Packet, InteractiveShellError>
where
    R: AsyncRead + Unpin,
{
    let mut packet_id = [0u8; 1];
    match reader.read(&mut packet_id).await {
        Ok(0) => return Err(InteractiveShellError::UnexpectedEof),
        Ok(_) => {}
        Err(_) => return Err(InteractiveShellError::TransportFailure),
    }
    let mut header = [0u8; 4];
    let mut buffered_bytes = 1usize;
    let read_header = async {
        while buffered_bytes < 5 {
            let count = reader
                .read(&mut header[buffered_bytes - 1..])
                .await
                .map_err(|_| InteractiveShellError::TransportFailure)?;
            if count == 0 {
                return Err(InteractiveShellError::MalformedFrame {
                    packet_id: Some(packet_id[0]),
                    declared_length: None,
                    buffered_bytes,
                    reason: "EOF inside packet header",
                });
            }
            buffered_bytes += count;
        }
        Ok(())
    };
    timeout(FRAME_TIMEOUT, read_header)
        .await
        .map_err(|_| InteractiveShellError::TimedOut)??;
    let declared_length = u32::from_le_bytes(header);
    let parsed =
        parse_shell_frame_header(packet_id[0], declared_length).map_err(map_frame_error)?;
    let mut payload = vec![0u8; parsed.payload_len as usize];
    let mut payload_bytes = 0usize;
    let read_payload = async {
        while payload_bytes < payload.len() {
            let count = reader
                .read(&mut payload[payload_bytes..])
                .await
                .map_err(|_| InteractiveShellError::TransportFailure)?;
            if count == 0 {
                return Err(InteractiveShellError::MalformedFrame {
                    packet_id: Some(parsed.packet_id),
                    declared_length: Some(declared_length),
                    buffered_bytes: 5 + payload_bytes,
                    reason: "EOF inside packet payload",
                });
            }
            payload_bytes += count;
        }
        Ok(())
    };
    timeout(FRAME_TIMEOUT, read_payload)
        .await
        .map_err(|_| InteractiveShellError::TimedOut)??;
    match parsed.kind {
        ShellPacketKind::Stdout => Ok(Packet::Stdout(payload)),
        ShellPacketKind::Stderr => Ok(Packet::Stderr(payload)),
        ShellPacketKind::Exit => Ok(Packet::Exit(payload[0])),
    }
}

fn map_frame_error(error: ShellFrameError) -> InteractiveShellError {
    match error {
        ShellFrameError::TooLarge {
            packet_id,
            declared_length,
        } => InteractiveShellError::FrameTooLarge {
            packet_id,
            declared_length,
            buffered_bytes: 5,
        },
        ShellFrameError::Malformed {
            packet_id,
            declared_length,
            reason,
        } => InteractiveShellError::MalformedFrame {
            packet_id: Some(packet_id),
            declared_length: Some(declared_length),
            buffered_bytes: 5,
            reason,
        },
    }
}

async fn run_worker<R, W>(
    reader: ReadHalf<R>,
    writer: WriteHalf<W>,
    controls: mpsc::Receiver<Control>,
    output: mpsc::Sender<InteractiveShellOutput>,
    mut cancel: watch::Receiver<bool>,
) -> InteractiveShellEnd
where
    R: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    W: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut reader_task = tokio::spawn(reader_loop(reader, output, cancel.clone()));
    let mut writer_task = tokio::spawn(writer_loop(writer, controls, cancel.clone()));
    let mut reader_joined = false;
    let mut writer_joined = false;
    let end = tokio::select! {
        biased;
        changed = cancel.changed() => {
            let _ = changed;
            if reader_task.is_finished() {
                reader_joined = true;
                match (&mut reader_task).await {
                    Ok(Ok(code)) => InteractiveShellEnd::RemoteExit(code),
                    _ => InteractiveShellEnd::Cancelled,
                }
            } else {
                InteractiveShellEnd::Cancelled
            }
        }
        result = &mut reader_task => {
            reader_joined = true;
            match result {
                Ok(Ok(code)) => InteractiveShellEnd::RemoteExit(code),
                Ok(Err(InteractiveShellError::UnexpectedEof)) => {
                    InteractiveShellEnd::Failed(InteractiveShellError::UnexpectedEof)
                }
                Ok(Err(error)) => InteractiveShellEnd::Failed(error),
                Err(_) => InteractiveShellEnd::Failed(InteractiveShellError::WorkerFailed),
            }
        }
        result = &mut writer_task => {
            writer_joined = true;
            match result {
                Ok(Err(error)) => InteractiveShellEnd::Failed(error),
                Ok(Ok(())) => InteractiveShellEnd::Failed(InteractiveShellError::WorkerFailed),
                Err(_) => InteractiveShellEnd::Failed(InteractiveShellError::WorkerFailed),
            }
        }
    };
    if !reader_joined {
        reader_task.abort();
        let _ = reader_task.await;
    }
    if !writer_joined {
        writer_task.abort();
        let _ = writer_task.await;
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::protocol::{encode_frame, read_frame};
    use tokio::io::duplex;

    async fn read_request<S: AsyncRead + Unpin>(stream: &mut S) -> Vec<u8> {
        read_frame(stream).await.unwrap()
    }

    async fn respond_ok<S: AsyncWrite + Unpin>(stream: &mut S) {
        stream.write_all(b"OKAY").await.unwrap();
    }

    async fn qualified_pair(
        transport_id: u32,
        rows: u16,
        columns: u16,
    ) -> (InteractiveShellWorker, tokio::io::DuplexStream) {
        let (feature_client, mut feature_peer) = duplex(2048);
        let (shell_client, mut shell_peer) = duplex(2048);
        let server = tokio::spawn(async move {
            assert_eq!(
                read_request(&mut feature_peer).await,
                format!("host-transport-id:{transport_id}:features").as_bytes()
            );
            respond_ok(&mut feature_peer).await;
            feature_peer
                .write_all(&encode_frame(b"cmd,shell_v2").unwrap())
                .await
                .unwrap();
            assert_eq!(
                read_request(&mut shell_peer).await,
                format!("host:transport-id:{transport_id}").as_bytes()
            );
            respond_ok(&mut shell_peer).await;
            assert_eq!(
                read_request(&mut shell_peer).await,
                format!("shell,v2,TERM={TERM},pty:").as_bytes()
            );
            respond_ok(&mut shell_peer).await;
            assert_eq!(
                read_wire_frame(&mut shell_peer).await,
                encode_resize(rows, columns)
            );
            shell_peer
        });
        let stream = negotiate_streams(feature_client, shell_client, transport_id, rows, columns)
            .await
            .unwrap();
        let peer = server.await.unwrap();
        (InteractiveShellWorker::start(stream), peer)
    }

    async fn read_wire_frame<S: AsyncRead + Unpin>(stream: &mut S) -> Vec<u8> {
        let mut id = [0; 1];
        stream.read_exact(&mut id).await.unwrap();
        let mut length = [0; 4];
        stream.read_exact(&mut length).await.unwrap();
        let mut frame = vec![id[0]];
        frame.extend_from_slice(&length);
        let mut payload = vec![0; u32::from_le_bytes(length) as usize];
        stream.read_exact(&mut payload).await.unwrap();
        frame.extend_from_slice(&payload);
        frame
    }

    fn encode_resize(rows: u16, columns: u16) -> Vec<u8> {
        let payload = format!("{rows}x{columns},0x0\0");
        encode_shell_packet(5, payload.as_bytes()).unwrap()
    }

    #[tokio::test]
    async fn production_worker_negotiates_exact_transport_and_preserves_initial_resize_order() {
        let (worker, mut peer) = qualified_pair(71, 24, 80).await;
        let bytes = [0, 3, 0xff, b'x'];
        worker.resize(40, 120).unwrap();
        worker.stdin(&bytes).unwrap();
        worker.close_stdin().unwrap();
        assert_eq!(read_wire_frame(&mut peer).await, encode_resize(40, 120));
        assert_eq!(
            read_wire_frame(&mut peer).await,
            encode_shell_packet(0, &bytes).unwrap()
        );
        assert_eq!(
            read_wire_frame(&mut peer).await,
            encode_shell_packet(4, &[]).unwrap()
        );
        worker.cancel();
        let mut worker = worker;
        assert_eq!(worker.wait().await, InteractiveShellEnd::Cancelled);
        assert_eq!(worker.wait().await, InteractiveShellEnd::Cancelled);
    }

    #[tokio::test]
    async fn production_worker_decodes_fragmented_binary_output_and_exit_status() {
        let (mut worker, mut peer) = qualified_pair(72, 24, 80).await;
        let stdout = encode_shell_packet(1, &[0, 0xff, 0x03]).unwrap();
        for fragment in stdout.chunks(1) {
            peer.write_all(fragment).await.unwrap();
        }
        assert_eq!(
            worker.recv().await,
            Some(InteractiveShellOutput::Stdout(vec![0, 0xff, 0x03]))
        );
        peer.write_all(&encode_shell_packet(2, b"diagnostic").unwrap())
            .await
            .unwrap();
        assert_eq!(
            worker.recv().await,
            Some(InteractiveShellOutput::Stderr(b"diagnostic".to_vec()))
        );
        peer.write_all(&encode_shell_packet(3, &[19]).unwrap())
            .await
            .unwrap();
        assert_eq!(worker.wait().await, InteractiveShellEnd::RemoteExit(19));
    }

    #[tokio::test]
    async fn production_worker_publishes_trailing_output_before_nonzero_exit() {
        let (mut worker, mut peer) = qualified_pair(101, 24, 80).await;
        peer.write_all(&encode_shell_packet(1, b"trailing stdout").unwrap())
            .await
            .unwrap();
        timeout(Duration::from_secs(1), async {
            while worker.output_capacity() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        peer.write_all(&encode_shell_packet(2, b"trailing stderr").unwrap())
            .await
            .unwrap();
        peer.write_all(&encode_shell_packet(3, &[7]).unwrap())
            .await
            .unwrap();

        assert_eq!(
            worker.recv().await,
            Some(InteractiveShellOutput::Stdout(b"trailing stdout".to_vec()))
        );
        assert_eq!(
            worker.recv().await,
            Some(InteractiveShellOutput::Stderr(b"trailing stderr".to_vec()))
        );
        assert_eq!(worker.wait().await, InteractiveShellEnd::RemoteExit(7));
    }

    #[tokio::test]
    async fn worker_wait_can_be_interrupted_then_retried_without_losing_outcome() {
        let (mut worker, mut peer) = qualified_pair(102, 24, 80).await;
        assert!(
            timeout(Duration::from_millis(10), worker.wait())
                .await
                .is_err()
        );
        peer.write_all(&encode_shell_packet(3, &[23]).unwrap())
            .await
            .unwrap();
        assert_eq!(worker.wait().await, InteractiveShellEnd::RemoteExit(23));
        assert_eq!(worker.wait().await, InteractiveShellEnd::RemoteExit(23));
    }

    #[tokio::test]
    async fn explicit_remote_exit_remains_authoritative_when_cancel_follows_completion() {
        let (mut worker, mut peer) = qualified_pair(103, 24, 80).await;
        peer.write_all(&encode_shell_packet(3, &[0]).unwrap())
            .await
            .unwrap();
        let end = timeout(Duration::from_secs(1), worker.wait())
            .await
            .unwrap();
        worker.cancel();
        assert_eq!(end, InteractiveShellEnd::RemoteExit(0));
        assert_eq!(worker.wait().await, InteractiveShellEnd::RemoteExit(0));
    }

    #[tokio::test]
    async fn remote_exit_and_local_cancellation_race_reports_one_stable_outcome() {
        let (mut worker, mut peer) = qualified_pair(104, 24, 80).await;
        let exit_frame = encode_shell_packet(3, &[9]).unwrap();
        let (write_result, ()) =
            tokio::join!(peer.write_all(&exit_frame), async { worker.cancel() },);
        write_result.unwrap();
        let end = timeout(Duration::from_secs(1), worker.wait())
            .await
            .unwrap();
        assert!(matches!(
            end,
            InteractiveShellEnd::RemoteExit(9) | InteractiveShellEnd::Cancelled
        ));
        assert_eq!(worker.wait().await, end);
    }

    #[tokio::test]
    async fn production_worker_reports_malformed_frames_and_eof_without_exit() {
        let (mut malformed, mut malformed_peer) = qualified_pair(73, 24, 80).await;
        malformed_peer.write_all(&[3, 0, 0, 0, 0]).await.unwrap();
        assert_eq!(
            malformed.wait().await,
            InteractiveShellEnd::Failed(InteractiveShellError::MalformedFrame {
                packet_id: Some(3),
                declared_length: Some(0),
                buffered_bytes: 5,
                reason: "exit packet payload must contain exactly one byte",
            })
        );

        let (mut eof, peer) = qualified_pair(74, 24, 80).await;
        drop(peer);
        assert_eq!(
            eof.wait().await,
            InteractiveShellEnd::Failed(InteractiveShellError::UnexpectedEof)
        );
    }

    #[tokio::test]
    async fn production_worker_rejects_oversized_and_wrong_direction_frames() {
        for (packet_id, length) in [(1u8, MAX_SHELL_FRAME + 1), (0, 0), (4, 0), (5, 0)] {
            let (mut worker, mut peer) = qualified_pair(90 + u32::from(packet_id), 24, 80).await;
            peer.write_all(&[packet_id]).await.unwrap();
            peer.write_all(&length.to_le_bytes()).await.unwrap();
            if length > MAX_SHELL_FRAME {
                assert_eq!(
                    worker.wait().await,
                    InteractiveShellEnd::Failed(InteractiveShellError::FrameTooLarge {
                        packet_id,
                        declared_length: length,
                        buffered_bytes: 5,
                    })
                );
            } else {
                assert_eq!(
                    worker.wait().await,
                    InteractiveShellEnd::Failed(InteractiveShellError::MalformedFrame {
                        packet_id: Some(packet_id),
                        declared_length: Some(length),
                        buffered_bytes: 5,
                        reason: "packet ID is not valid in device-to-host direction",
                    })
                );
            }
        }
    }

    #[tokio::test]
    async fn production_worker_bounds_empty_output_frame_streaks() {
        let (mut worker, mut peer) = qualified_pair(84, 24, 80).await;
        let empty = encode_shell_packet(1, &[]).unwrap();
        let frames = empty.repeat(MAX_EMPTY_FRAMES + 1);
        peer.write_all(&frames).await.unwrap();
        assert_eq!(
            worker.wait().await,
            InteractiveShellEnd::Failed(InteractiveShellError::MalformedFrame {
                packet_id: Some(1),
                declared_length: Some(0),
                buffered_bytes: 5,
                reason: "too many consecutive empty output frames",
            })
        );
    }

    #[tokio::test]
    async fn production_negotiation_rejects_missing_capability_and_service_failures() {
        let (feature_client, mut feature_peer) = duplex(256);
        let (shell_client, mut shell_peer) = duplex(256);
        let server = tokio::spawn(async move {
            assert_eq!(
                read_request(&mut feature_peer).await,
                b"host-transport-id:82:features"
            );
            respond_ok(&mut feature_peer).await;
            feature_peer
                .write_all(&encode_frame(b"shell_v1").unwrap())
                .await
                .unwrap();
            let mut byte = [0];
            assert_eq!(shell_peer.read(&mut byte).await.unwrap(), 0);
        });
        assert!(matches!(
            negotiate_streams(feature_client, shell_client, 82, 24, 80).await,
            Err(InteractiveShellError::UnsupportedShellV2)
        ));
        server.await.unwrap();

        let (feature_client, mut feature_peer) = duplex(256);
        let (shell_client, mut shell_peer) = duplex(256);
        let server = tokio::spawn(async move {
            assert_eq!(
                read_request(&mut feature_peer).await,
                b"host-transport-id:83:features"
            );
            respond_ok(&mut feature_peer).await;
            feature_peer
                .write_all(&encode_frame(b"shell_v2").unwrap())
                .await
                .unwrap();
            assert_eq!(read_request(&mut shell_peer).await, b"host:transport-id:83");
            shell_peer.write_all(b"FAIL0003bad").await.unwrap();
        });
        assert!(matches!(
            negotiate_streams(feature_client, shell_client, 83, 24, 80).await,
            Err(InteractiveShellError::ServiceNegotiationFailed)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn production_worker_cancellation_interrupts_blocked_read_and_write() {
        let (mut reading, _peer) = qualified_pair(75, 24, 80).await;
        reading.cancel();
        assert_eq!(
            timeout(Duration::from_secs(1), reading.wait())
                .await
                .unwrap(),
            InteractiveShellEnd::Cancelled
        );

        let (mut writing, _peer) = qualified_pair(76, 24, 80).await;
        writing.stdin(&vec![0xaa; MAX_INTERACTIVE_INPUT]).unwrap();
        timeout(Duration::from_secs(1), async {
            while writing.input_capacity() != INPUT_QUEUE_ITEMS {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        writing.cancel();
        assert_eq!(
            timeout(Duration::from_secs(1), writing.wait())
                .await
                .unwrap(),
            InteractiveShellEnd::Cancelled
        );
    }

    #[tokio::test]
    async fn production_input_queue_and_packet_limits_are_enforced() {
        let (mut worker, _peer) = qualified_pair(85, 24, 80).await;
        assert_eq!(worker.stdin(&[]), Err(InteractiveShellError::EmptyInput));
        assert_eq!(
            worker.stdin(&vec![0; MAX_INTERACTIVE_INPUT + 1]),
            Err(InteractiveShellError::InputTooLarge)
        );
        assert_eq!(
            worker.resize(0, 80),
            Err(InteractiveShellError::InvalidDimensions)
        );

        worker.stdin(&vec![0xaa; MAX_INTERACTIVE_INPUT]).unwrap();
        timeout(Duration::from_secs(1), async {
            while worker.input_capacity() != INPUT_QUEUE_ITEMS {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        for _ in 0..INPUT_QUEUE_ITEMS {
            worker.stdin(b"x").unwrap();
        }
        assert_eq!(
            worker.stdin(b"overflow"),
            Err(InteractiveShellError::InputQueueFull)
        );
        worker.cancel();
        assert_eq!(
            timeout(Duration::from_secs(1), worker.wait())
                .await
                .unwrap(),
            InteractiveShellEnd::Cancelled
        );
    }

    #[tokio::test]
    async fn production_worker_keeps_input_live_while_output_queue_is_full() {
        let (mut worker, mut peer) = qualified_pair(77, 24, 80).await;
        peer.write_all(&encode_shell_packet(1, b"one").unwrap())
            .await
            .unwrap();
        timeout(Duration::from_secs(1), async {
            while worker.output_capacity() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        peer.write_all(&encode_shell_packet(2, b"two").unwrap())
            .await
            .unwrap();

        let input = [0, 0xff, 3];
        worker.stdin(&input).unwrap();
        worker.resize(37, 101).unwrap();
        assert_eq!(
            read_wire_frame(&mut peer).await,
            encode_shell_packet(0, &input).unwrap()
        );
        assert_eq!(read_wire_frame(&mut peer).await, encode_resize(37, 101));

        assert_eq!(
            worker.recv().await,
            Some(InteractiveShellOutput::Stdout(b"one".to_vec()))
        );
        assert_eq!(
            worker.recv().await,
            Some(InteractiveShellOutput::Stderr(b"two".to_vec()))
        );
        worker.cancel();
        assert_eq!(
            timeout(Duration::from_secs(1), worker.wait())
                .await
                .unwrap(),
            InteractiveShellEnd::Cancelled
        );
    }

    #[test]
    fn resize_coalescing_never_moves_controls_across_input() {
        let (sender, mut receiver) = mpsc::channel(8);
        sender.try_send(Control::Resize(24, 80)).unwrap();
        sender.try_send(Control::Resize(30, 90)).unwrap();
        sender.try_send(Control::Stdin(vec![0x03])).unwrap();
        sender.try_send(Control::Resize(40, 120)).unwrap();
        let first = receiver.try_recv().unwrap();
        let mut pending = None;
        assert_eq!(
            coalesce_adjacent_resizes(first, &mut receiver, &mut pending),
            Control::Resize(30, 90)
        );
        assert_eq!(pending, Some(Control::Stdin(vec![0x03])));
        assert_eq!(
            next_pending_or_queue(&mut receiver, &mut pending),
            Control::Stdin(vec![0x03])
        );
        assert_eq!(receiver.try_recv().unwrap(), Control::Resize(40, 120));
    }

    fn next_pending_or_queue(
        receiver: &mut mpsc::Receiver<Control>,
        pending: &mut Option<Control>,
    ) -> Control {
        pending
            .take()
            .unwrap_or_else(|| receiver.try_recv().unwrap())
    }

    #[tokio::test]
    async fn production_sessions_keep_output_isolated() {
        let (mut first, mut first_peer) = qualified_pair(78, 24, 80).await;
        let (mut second, mut second_peer) = qualified_pair(79, 24, 80).await;
        first_peer
            .write_all(&encode_shell_packet(1, b"first").unwrap())
            .await
            .unwrap();
        second_peer
            .write_all(&encode_shell_packet(1, b"second").unwrap())
            .await
            .unwrap();
        assert_eq!(
            first.recv().await,
            Some(InteractiveShellOutput::Stdout(b"first".to_vec()))
        );
        assert_eq!(
            second.recv().await,
            Some(InteractiveShellOutput::Stdout(b"second".to_vec()))
        );
        first.cancel();
        second.cancel();
        assert_eq!(first.wait().await, InteractiveShellEnd::Cancelled);
        assert_eq!(second.wait().await, InteractiveShellEnd::Cancelled);
    }

    #[tokio::test]
    async fn setup_cancellation_drops_both_synthetic_connections() {
        let (feature_client, mut feature_peer) = duplex(256);
        let (shell_client, mut shell_peer) = duplex(256);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            let setup = negotiate_streams(feature_client, shell_client, 81, 24, 80);
            setup_with_cancel(setup, &mut cancel_rx).await
        });
        assert_eq!(
            read_request(&mut feature_peer).await,
            b"host-transport-id:81:features"
        );
        cancel_tx.send_replace(true);
        assert!(matches!(
            task.await.unwrap(),
            Err(InteractiveShellError::CancelledDuringSetup)
        ));
        let mut byte = [0];
        assert_eq!(feature_peer.read(&mut byte).await.unwrap(), 0);
        assert_eq!(shell_peer.read(&mut byte).await.unwrap(), 0);
    }
}
