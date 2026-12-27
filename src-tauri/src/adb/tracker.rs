use std::{future::Future, time::Duration};

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep_until, timeout_at};

use super::devices::{AdbDevice, parse_device_payload};
use super::error::AdbError;
use super::protocol::read_frame;
use super::server::{self, ServerContinuityContext, ServerSupervisor, request_service};

const INITIAL_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn track_devices<F>(
    mut cancellation: oneshot::Receiver<()>,
    server_supervisor: std::sync::Arc<ServerSupervisor>,
    server_context: ServerContinuityContext,
    mut on_snapshot: F,
) -> Result<(), AdbError>
where
    F: FnMut(Vec<AdbDevice>, Option<ServerContinuityContext>) + Send,
{
    match cancellation.try_recv() {
        Ok(()) | Err(oneshot::error::TryRecvError::Closed) => return Ok(()),
        Err(oneshot::error::TryRecvError::Empty) => {}
    }

    let deadline = Instant::now() + INITIAL_SNAPSHOT_TIMEOUT;
    let endpoint = server::resolve_endpoint()?;
    if endpoint.display() != server_context.endpoint
        || server_supervisor.correlation_context().as_ref() != Some(&server_context)
    {
        return Err(AdbError::ServerUnavailable);
    }
    let stream =
        match connect_cancellable(server::connect(&endpoint), &mut cancellation, deadline).await? {
            Some(stream) => stream,
            None => return Ok(()),
        };

    let expected_context = server_context.clone();
    track_stream(
        stream,
        cancellation,
        move |devices| {
            let current_context = server_supervisor.correlation_context();
            let context = (current_context.as_ref() == Some(&expected_context))
                .then(|| expected_context.clone());
            on_snapshot(devices, context);
        },
        deadline,
    )
    .await
}

async fn connect_cancellable<F>(
    connection: F,
    cancellation: &mut oneshot::Receiver<()>,
    deadline: Instant,
) -> Result<Option<TcpStream>, AdbError>
where
    F: Future<Output = Result<TcpStream, AdbError>>,
{
    tokio::select! {
        biased;
        _ = cancellation => Ok(None),
        result = timeout_at(deadline, connection) => result.map_err(|_| AdbError::Timeout)?.map(Some),
    }
}

async fn track_stream<S, F>(
    mut stream: S,
    mut cancellation: oneshot::Receiver<()>,
    mut on_snapshot: F,
    startup_deadline: Instant,
) -> Result<(), AdbError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut(Vec<AdbDevice>) + Send,
{
    let initial_payload = tokio::select! {
        biased;
        _ = &mut cancellation => return Ok(()),
        _ = sleep_until(startup_deadline) => return Err(AdbError::Timeout),
        result = timeout_at(startup_deadline, async {
            request_service(&mut stream, "host:track-devices-l").await?;
            read_frame(&mut stream).await
        }) => result.map_err(|_| AdbError::Timeout)??,
    };

    on_snapshot(parse_device_payload(&initial_payload)?);

    loop {
        let payload = tokio::select! {
            biased;
            _ = &mut cancellation => return Ok(()),
            result = read_frame(&mut stream) => result?,
        };

        on_snapshot(parse_device_payload(&payload)?);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::protocol::{encode_frame, read_frame};
    use crate::adb::server::{connect, resolve_endpoint_from};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio::time::{Duration, advance};

    async fn receive_request(stream: &mut (impl AsyncRead + Unpin)) -> Vec<u8> {
        read_frame(stream).await.unwrap()
    }

    #[tokio::test]
    async fn publishes_initial_and_repeated_snapshots() {
        let (client, mut server) = duplex(256);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let (snapshot_tx, mut snapshot_rx) = mpsc::unbounded_channel();
        let tracker = tokio::spawn(async move {
            track_stream(
                client,
                cancel_rx,
                move |devices| {
                    let _ = snapshot_tx.send(devices);
                },
                Instant::now() + Duration::from_secs(10),
            )
            .await
        });

        assert_eq!(receive_request(&mut server).await, b"host:track-devices-l");
        server.write_all(b"OKAY").await.unwrap();
        server
            .write_all(&encode_frame(b"SYNTHETIC_1 device model:Mock transport_id:1\n").unwrap())
            .await
            .unwrap();
        server
            .write_all(&encode_frame(b"SYNTHETIC_1 offline transport_id:1\n").unwrap())
            .await
            .unwrap();
        let first = snapshot_rx.recv().await.unwrap();
        let second = snapshot_rx.recv().await.unwrap();
        cancel_tx.send(()).unwrap();

        let result = tracker.await.unwrap();
        assert!(result.is_ok());
        assert_eq!(first[0].serial, "SYNTHETIC_1");
        assert_eq!(first[0].model.as_deref(), Some("Mock"));
        assert_eq!(second[0].state, "offline");
    }

    #[tokio::test]
    async fn publishes_empty_snapshot_as_initialized_data() {
        let (client, mut server) = duplex(64);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let (snapshot_tx, mut snapshot_rx) = mpsc::unbounded_channel();
        let tracker = tokio::spawn(async move {
            track_stream(
                client,
                cancel_rx,
                move |devices| {
                    let _ = snapshot_tx.send(devices);
                },
                Instant::now() + Duration::from_secs(10),
            )
            .await
        });

        assert_eq!(receive_request(&mut server).await, b"host:track-devices-l");
        server.write_all(b"OKAY0000").await.unwrap();
        let observed = snapshot_rx.recv().await.unwrap();
        cancel_tx.send(()).unwrap();

        let result = tracker.await.unwrap();
        assert!(result.is_ok());
        assert!(observed.is_empty());
    }

    #[tokio::test]
    async fn cancellation_before_start_does_not_send_a_request() {
        let (client, mut server) = duplex(32);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        cancel_tx.send(()).unwrap();

        let result = track_stream(
            client,
            cancel_rx,
            |_| panic!("cancelled tracker emitted a snapshot"),
            Instant::now() + Duration::from_secs(10),
        )
        .await;
        assert!(result.is_ok());
        assert!(server.read_u8().await.is_err());
    }

    #[tokio::test]
    async fn cancellation_during_connection_drops_connection_future() {
        struct DropSignal(Option<oneshot::Sender<()>>);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                if let Some(sender) = self.0.take() {
                    let _ = sender.send(());
                }
            }
        }

        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let (dropped_tx, dropped_rx) = oneshot::channel();
        let (started_tx, started_rx) = oneshot::channel();
        let connection = async move {
            let _guard = DropSignal(Some(dropped_tx));
            let _ = started_tx.send(());
            std::future::pending::<Result<TcpStream, AdbError>>().await
        };
        let connecting = tokio::spawn(async move {
            connect_cancellable(
                connection,
                &mut cancel_rx,
                Instant::now() + Duration::from_secs(10),
            )
            .await
        });

        started_rx.await.expect("connection attempt did not start");
        cancel_tx.send(()).unwrap();
        assert!(matches!(connecting.await.unwrap(), Ok(None)));
        dropped_rx.await.expect("connection future was not dropped");
    }

    #[tokio::test(start_paused = true)]
    async fn connection_deadline_returns_timeout() {
        let (_cancel, mut cancellation) = oneshot::channel();
        let connecting = tokio::spawn(async move {
            connect_cancellable(
                std::future::pending::<Result<TcpStream, AdbError>>(),
                &mut cancellation,
                Instant::now() + Duration::from_secs(5),
            )
            .await
        });
        tokio::task::yield_now().await;
        advance(Duration::from_secs(6)).await;
        assert!(matches!(connecting.await.unwrap(), Err(AdbError::Timeout)));
    }

    #[tokio::test]
    async fn cancellation_while_waiting_for_status_closes_stream() {
        let (client, mut server) = duplex(64);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let tracker = tokio::spawn(async move {
            track_stream(
                client,
                cancel_rx,
                |_| panic!("no status was sent"),
                Instant::now() + Duration::from_secs(10),
            )
            .await
        });

        assert_eq!(receive_request(&mut server).await, b"host:track-devices-l");
        cancel_tx.send(()).unwrap();
        assert!(tracker.await.unwrap().is_ok());
        assert!(server.read_u8().await.is_err());
    }

    #[tokio::test]
    async fn cancellation_during_request_transmission_closes_stream() {
        let (client, mut server) = duplex(1);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let tracker = tokio::spawn(async move {
            track_stream(
                client,
                cancel_rx,
                |_| panic!("cancelled request emitted a snapshot"),
                Instant::now() + Duration::from_secs(10),
            )
            .await
        });

        tokio::task::yield_now().await;
        cancel_tx.send(()).unwrap();
        assert!(tracker.await.unwrap().is_ok());
        assert!(server.read_u8().await.is_ok());
        assert!(server.read_u8().await.is_err());
    }

    #[tokio::test]
    async fn cancellation_during_partial_initial_frame_closes_stream() {
        let (client, mut server) = duplex(64);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let tracker = tokio::spawn(async move {
            track_stream(
                client,
                cancel_rx,
                |_| panic!("partial frame produced a snapshot"),
                Instant::now() + Duration::from_secs(10),
            )
            .await
        });

        let _ = receive_request(&mut server).await;
        server.write_all(b"OKAY0005ab").await.unwrap();
        tokio::task::yield_now().await;
        cancel_tx.send(()).unwrap();
        assert!(tracker.await.unwrap().is_ok());
        assert!(server.read_u8().await.is_err());
    }

    #[tokio::test]
    async fn cancellation_while_idle_closes_stream() {
        let (client, mut server) = duplex(64);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let tracker = tokio::spawn(async move {
            track_stream(
                client,
                cancel_rx,
                |_| {},
                Instant::now() + Duration::from_secs(10),
            )
            .await
        });

        let _ = receive_request(&mut server).await;
        server.write_all(b"OKAY0000").await.unwrap();
        tokio::task::yield_now().await;
        cancel_tx.send(()).unwrap();
        assert!(tracker.await.unwrap().is_ok());
        assert!(server.read_u8().await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn startup_deadline_covers_fragmented_handshake_and_snapshot() {
        let (client, mut server) = duplex(64);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let deadline = Instant::now() + Duration::from_secs(10);
        let tracker =
            tokio::spawn(async move { track_stream(client, cancel_rx, |_| {}, deadline).await });

        let _ = receive_request(&mut server).await;
        server.write_all(b"OKAY0").await.unwrap();
        tokio::task::yield_now().await;
        advance(Duration::from_secs(11)).await;

        assert!(matches!(tracker.await.unwrap(), Err(AdbError::Timeout)));
        drop(cancel_tx);
    }

    #[tokio::test]
    async fn service_rejection_does_not_expose_server_text() {
        let (client, mut server) = duplex(128);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let tracker = tokio::spawn(async move {
            track_stream(
                client,
                cancel_rx,
                |_| panic!("rejected service produced snapshot"),
                Instant::now() + Duration::from_secs(10),
            )
            .await
        });

        let _ = receive_request(&mut server).await;
        server
            .write_all(b"FAIL0006secret")
            .await
            .expect("write synthetic FAIL");
        assert!(matches!(
            tracker.await.unwrap(),
            Err(AdbError::ServiceRejected)
        ));
        drop(cancel_tx);
    }

    #[tokio::test]
    async fn rejects_invalid_utf8_snapshot() {
        let (client, mut server) = duplex(64);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let tracker = tokio::spawn(async move {
            track_stream(
                client,
                cancel_rx,
                |_| panic!("invalid data produced snapshot"),
                Instant::now() + Duration::from_secs(10),
            )
            .await
        });

        let _ = receive_request(&mut server).await;
        server.write_all(b"OKAY0001\xff").await.unwrap();
        assert!(matches!(
            tracker.await.unwrap(),
            Err(AdbError::InvalidResponse(_))
        ));
        drop(cancel_tx);
    }

    #[tokio::test]
    async fn tcp_tracker_cancellation_is_observed_by_mock_server() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let host = address.ip().to_string();
        let port = address.port().to_string();
        let endpoint = resolve_endpoint_from(None, Some(&host), Some(&port)).unwrap();
        let (closed_tx, closed_rx) = oneshot::channel();
        let mock = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(
                read_frame(&mut stream).await.unwrap(),
                b"host:track-devices-l"
            );
            stream.write_all(b"OKAY").await.unwrap();
            stream
                .write_all(&encode_frame(b"SYNTHETIC_TCP device model:Mock\n").unwrap())
                .await
                .unwrap();
            let mut byte = [0u8; 1];
            let result = stream.read(&mut byte).await.unwrap();
            let _ = closed_tx.send(result == 0);
        });

        let stream = connect(&endpoint).await.unwrap();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let (snapshot_tx, mut snapshot_rx) = mpsc::unbounded_channel();
        let tracker = tokio::spawn(async move {
            track_stream(
                stream,
                cancel_rx,
                move |devices| {
                    let _ = snapshot_tx.send(devices);
                },
                Instant::now() + Duration::from_secs(10),
            )
            .await
        });

        let snapshot = snapshot_rx.recv().await.expect("initial snapshot missing");
        assert_eq!(snapshot[0].serial, "SYNTHETIC_TCP");
        cancel_tx.send(()).unwrap();
        assert!(tracker.await.unwrap().is_ok());
        assert!(closed_rx.await.unwrap(), "mock server did not observe EOF");
        mock.await.unwrap();
    }
}
