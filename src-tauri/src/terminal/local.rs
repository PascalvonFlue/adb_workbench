//! Platform-specific local interactive shell ownership.
//!
//! A single joinable native thread owns every PTY and child handle. The master is
//! nonblocking and polled at a fixed interval, so shutdown never waits on a blocking
//! PTY read or write and the portable-pty writer destructor runs on its owner thread.

#[cfg(target_os = "linux")]
mod linux_impl {

    use super::super::{
        CleanupState, DeliveryFailure, ExecutionId, ExecutionOutcome, ExecutionSnapshot,
        MAX_OUTPUT_CHUNK, OutputBuffer, OutputChannel, SessionId,
    };
    use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
    use std::{
        collections::VecDeque,
        ffi::CStr,
        io::{self, Read, Write},
        path::{Path, PathBuf},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, JoinHandle},
        time::Duration,
    };
    use tokio::sync::{oneshot, watch};

    pub(super) const MAX_INPUT_REQUEST: usize = 16 * 1024;
    pub(super) const MAX_PENDING_INPUT: usize = 64 * 1024;
    const MAX_INPUT_ITEMS: usize = 256;
    const POLL_INTERVAL: Duration = Duration::from_millis(25);
    #[cfg(test)]
    const INITIAL_SIZE: PtySize = PtySize {
        rows: 24,
        cols: 80,
        pixel_width: 0,
        pixel_height: 0,
    };

    struct ShellCommand {
        program: PathBuf,
        args: Vec<std::ffi::OsString>,
        cwd: PathBuf,
        fixture: bool,
        fixture_mode: Option<String>,
    }

    pub struct LocalWorkerContext {
        pub session: SessionId,
        pub execution: ExecutionId,
        pub control: Arc<LocalShellControl>,
        pub output: Arc<OutputBuffer>,
        pub cancel: watch::Receiver<bool>,
        pub status: watch::Sender<ExecutionSnapshot>,
        pub worker_done: watch::Sender<bool>,
        pub metadata: watch::Sender<u64>,
        pub runtime: tokio::runtime::Handle,
    }

    struct InputItem {
        sequence: u64,
        bytes: Vec<u8>,
        offset: usize,
    }

    struct InputState {
        items: VecDeque<InputItem>,
        pending_bytes: usize,
        pending_items: usize,
        next_sequence: u64,
        written_sequence: u64,
    }

    struct ResizeState {
        pending: Option<PtySize>,
        last_requested: PtySize,
    }

    struct NativeThreadState {
        started: bool,
        handle: Option<JoinHandle<()>>,
    }

    /// Execution-scoped controls; cancellation never queues behind input or output.
    pub struct LocalShellControl {
        cancelled: AtomicBool,
        input: Mutex<InputState>,
        input_written: watch::Sender<u64>,
        resize: Mutex<ResizeState>,
        native_thread: Mutex<NativeThreadState>,
        native_exit: watch::Sender<Option<Result<ExecutionOutcome, ()>>>,
        initial_size: PtySize,
    }

    impl LocalShellControl {
        #[cfg(test)]
        pub fn new() -> Arc<Self> {
            Self::new_with_size(INITIAL_SIZE.rows, INITIAL_SIZE.cols)
                .expect("default PTY dimensions are valid")
        }

        pub fn new_with_size(rows: u16, cols: u16) -> Result<Arc<Self>, LocalResizeError> {
            if !(1..=200).contains(&rows) || !(1..=240).contains(&cols) {
                return Err(LocalResizeError::InvalidSize);
            }
            let initial_size = PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            };
            let (input_written, _) = watch::channel(0);
            let (native_exit, _) = watch::channel(None);
            Ok(Arc::new(Self {
                cancelled: AtomicBool::new(false),
                input: Mutex::new(InputState {
                    items: VecDeque::new(),
                    pending_bytes: 0,
                    pending_items: 0,
                    next_sequence: 1,
                    written_sequence: 0,
                }),
                input_written,
                resize: Mutex::new(ResizeState {
                    pending: None,
                    last_requested: initial_size,
                }),
                native_thread: Mutex::new(NativeThreadState {
                    started: false,
                    handle: None,
                }),
                native_exit,
                initial_size,
            }))
        }

        pub fn request_cancel(&self) {
            self.cancelled.store(true, Ordering::Release);
            if let Ok(state) = self.native_thread.lock()
                && !state.started
            {
                self.native_exit
                    .send_replace(Some(Ok(ExecutionOutcome::Cancelled)));
            }
        }

        pub fn enqueue_input(&self, bytes: &[u8]) -> Result<u64, LocalInputError> {
            if bytes.is_empty() {
                return Err(LocalInputError::Empty);
            }
            if bytes.len() > MAX_INPUT_REQUEST {
                return Err(LocalInputError::RequestTooLarge);
            }
            if self.cancelled.load(Ordering::Acquire) {
                return Err(LocalInputError::Closed);
            }
            let mut input = self.input.lock().map_err(|_| LocalInputError::Closed)?;
            if input.pending_bytes.saturating_add(bytes.len()) > MAX_PENDING_INPUT
                || input.pending_items >= MAX_INPUT_ITEMS
            {
                return Err(LocalInputError::Backpressure);
            }
            let sequence = input.next_sequence;
            input.next_sequence = input
                .next_sequence
                .checked_add(1)
                .ok_or(LocalInputError::Closed)?;
            input.pending_bytes += bytes.len();
            input.pending_items += 1;
            input.items.push_back(InputItem {
                sequence,
                bytes: bytes.to_vec(),
                offset: 0,
            });
            Ok(sequence)
        }

        pub fn request_resize(&self, rows: u16, cols: u16) -> Result<bool, LocalResizeError> {
            if !(1..=200).contains(&rows) || !(1..=240).contains(&cols) {
                return Err(LocalResizeError::InvalidSize);
            }
            if self.cancelled.load(Ordering::Acquire) {
                return Err(LocalResizeError::Closed);
            }
            let size = PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            };
            let mut resize = self.resize.lock().map_err(|_| LocalResizeError::Closed)?;
            if resize.last_requested == size {
                return Ok(false);
            }
            resize.last_requested = size;
            resize.pending = Some(size);
            Ok(true)
        }

        pub async fn wait_input_written(&self, sequence: u64) -> Result<(), LocalInputError> {
            let mut written = self.input_written.subscribe();
            loop {
                if *written.borrow() >= sequence {
                    return Ok(());
                }
                if self.cancelled.load(Ordering::Acquire) {
                    return Err(LocalInputError::Closed);
                }
                written
                    .changed()
                    .await
                    .map_err(|_| LocalInputError::Closed)?;
            }
        }

        pub async fn join_native(&self) -> Result<(), ()> {
            // This is called only after the native worker has published completion.
            let handle = self.native_thread.lock().map_err(|_| ())?.handle.take();
            match handle {
                Some(handle) => handle.join().map_err(|_| ()),
                None => Ok(()),
            }
        }

        pub async fn wait_native_exit(&self) -> Result<ExecutionOutcome, ()> {
            let mut exit = self.native_exit.subscribe();
            loop {
                if let Some(result) = *exit.borrow() {
                    return result;
                }
                exit.changed().await.map_err(|_| ())?;
            }
        }

        fn release_pending_input(&self) {
            if let Ok(mut input) = self.input.lock() {
                input.items.clear();
                input.pending_bytes = 0;
                input.pending_items = 0;
                self.cancelled.store(true, Ordering::Release);
                self.input_written.send_replace(input.written_sequence);
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum LocalInputError {
        Empty,
        RequestTooLarge,
        Backpressure,
        Closed,
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum LocalResizeError {
        InvalidSize,
        Closed,
    }

    pub async fn start(context: LocalWorkerContext) -> Result<ExecutionOutcome, LocalShellError> {
        let Some((program, cwd)) = resolve_default_shell() else {
            return Ok(ExecutionOutcome::Failed);
        };
        start_command(
            context,
            ShellCommand {
                program,
                args: vec!["-i".into()],
                cwd,
                fixture: false,
                fixture_mode: None,
            },
        )
        .await
    }

    #[cfg(test)]
    pub async fn start_fixture(
        context: LocalWorkerContext,
        program: PathBuf,
        args: Vec<std::ffi::OsString>,
        mode: &'static str,
    ) -> Result<ExecutionOutcome, LocalShellError> {
        start_command(
            context,
            ShellCommand {
                program,
                args,
                cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
                fixture: true,
                fixture_mode: Some(mode.into()),
            },
        )
        .await
    }

    async fn start_command(
        context: LocalWorkerContext,
        shell: ShellCommand,
    ) -> Result<ExecutionOutcome, LocalShellError> {
        let LocalWorkerContext {
            session,
            execution,
            control,
            output,
            cancel,
            status,
            worker_done,
            metadata,
            runtime,
        } = context;
        let cancelled_before_start = {
            let mut native = control
                .native_thread
                .lock()
                .map_err(|_| LocalShellError::WorkerStart)?;
            if control.cancelled.load(Ordering::Acquire) {
                true
            } else {
                native.started = true;
                false
            }
        };
        if cancelled_before_start {
            output.close_after_worker().await;
            status.send_modify(|snapshot| {
                snapshot.cleanup = CleanupState::Completed;
                snapshot.outcome = Some(ExecutionOutcome::Cancelled);
            });
            worker_done.send_replace(true);
            control
                .native_exit
                .send_replace(Some(Ok(ExecutionOutcome::Cancelled)));
            return Ok(ExecutionOutcome::Cancelled);
        }
        let (done_tx, done_rx) = oneshot::channel();
        let native_control = control.clone();
        let native_output = output.clone();
        let native_status = status.clone();
        let native_cancel = cancel.clone();
        let native_runtime = runtime.clone();
        let handle = match thread::Builder::new()
            .name(format!("adb-workbench-pty-{}-{}", session.0, execution.0))
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_native(
                        native_control.clone(),
                        native_output.clone(),
                        native_cancel,
                        native_runtime.clone(),
                        shell,
                    )
                }));
                let outcome = match outcome {
                    Ok(outcome) => outcome,
                    Err(_) => {
                        native_output.fail(DeliveryFailure::WorkerFailed);
                        native_status.send_modify(|snapshot| {
                            snapshot.cleanup = CleanupState::Unresolved;
                            snapshot.outcome = Some(ExecutionOutcome::Failed);
                        });
                        native_control.native_exit.send_replace(Some(Err(())));
                        let _ = done_tx.send(Err(()));
                        return;
                    }
                };
                if !matches!(
                    outcome,
                    ExecutionOutcome::Completed
                        | ExecutionOutcome::Failed
                        | ExecutionOutcome::Cancelled
                ) {
                    native_output.fail(DeliveryFailure::WorkerFailed);
                }
                runtime.block_on(native_output.close_after_worker());
                native_control.native_exit.send_replace(Some(Ok(outcome)));
                let _ = done_tx.send(Ok(outcome));
            }) {
            Ok(handle) => handle,
            Err(_) => {
                output.fail(DeliveryFailure::WorkerFailed);
                status.send_modify(|snapshot| {
                    snapshot.cleanup = CleanupState::Completed;
                    snapshot.outcome = Some(ExecutionOutcome::Failed);
                });
                worker_done.send_replace(true);
                control
                    .native_exit
                    .send_replace(Some(Ok(ExecutionOutcome::Failed)));
                return Ok(ExecutionOutcome::Failed);
            }
        };
        match control.native_thread.lock() {
            Ok(mut state) => state.handle = Some(handle),
            Err(poisoned) => poisoned.into_inner().handle = Some(handle),
        }
        // A task abort drops this future; its guard independently cancels the native owner.
        struct CancelOnDrop(Arc<LocalShellControl>);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.request_cancel();
            }
        }
        let _guard = CancelOnDrop(control.clone());
        match done_rx.await.map_err(|_| LocalShellError::WorkerStart)? {
            Ok(outcome) => {
                control
                    .join_native()
                    .await
                    .map_err(|_| LocalShellError::WorkerStart)?;
                status.send_modify(|snapshot| {
                    snapshot.cleanup = CleanupState::Completed;
                    snapshot.outcome = Some(outcome);
                });
                metadata.send_modify(|revision| *revision = revision.wrapping_add(1));
                worker_done.send_replace(true);
                Ok(outcome)
            }
            Err(()) => {
                let _ = control.join_native().await;
                Err(LocalShellError::WorkerStart)
            }
        }
    }

    #[derive(Debug)]
    pub enum LocalShellError {
        WorkerStart,
    }

    fn run_native(
        control: Arc<LocalShellControl>,
        output: Arc<OutputBuffer>,
        mut cancel: watch::Receiver<bool>,
        runtime: tokio::runtime::Handle,
        shell: ShellCommand,
    ) -> ExecutionOutcome {
        struct PendingInputCleanup(Arc<LocalShellControl>);
        impl Drop for PendingInputCleanup {
            fn drop(&mut self) {
                self.0.release_pending_input();
            }
        }
        let _pending_cleanup = PendingInputCleanup(control.clone());
        let system = native_pty_system();
        let pair = match system.openpty(control.initial_size) {
            Ok(pair) => pair,
            Err(_) => return ExecutionOutcome::Failed,
        };
        let portable_pty::PtyPair { slave, master } = pair;
        let Some(fd) = master.as_raw_fd() else {
            return ExecutionOutcome::Failed;
        };
        // The dup'd portable-pty reader/writer descriptors share this open-file description.
        // O_NONBLOCK also makes UnixMasterWriter::drop's canonical VEOF writes bounded.
        let old_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if old_flags < 0
            || unsafe { libc::fcntl(fd, libc::F_SETFL, old_flags | libc::O_NONBLOCK) } < 0
        {
            return ExecutionOutcome::Failed;
        }
        let mut command = CommandBuilder::new(shell.program.as_os_str());
        command.args(shell.args.iter());
        command.cwd(shell.cwd);
        if shell.fixture {
            command.env("ADB_WORKBENCH_PTY_FIXTURE", "1");
            if let Some(mode) = shell.fixture_mode {
                command.env("ADB_WORKBENCH_PTY_FIXTURE_MODE", mode);
            }
        }
        let mut child = match slave.spawn_command(command) {
            Ok(child) => child,
            Err(_) => return ExecutionOutcome::Failed,
        };
        let mut reader = match master.try_clone_reader() {
            Ok(reader) => reader,
            Err(_) => {
                terminate_child(child.as_mut(), master.as_ref());
                drop(slave);
                drop(master);
                let _ = reap_child(child.as_mut());
                return ExecutionOutcome::Failed;
            }
        };
        let mut writer = match master.take_writer() {
            Ok(writer) => writer,
            Err(_) => {
                terminate_child(child.as_mut(), master.as_ref());
                drop(reader);
                drop(slave);
                drop(master);
                let _ = reap_child(child.as_mut());
                return ExecutionOutcome::Failed;
            }
        };
        drop(slave);
        let child_pid = child.process_id();
        let mut current: Option<InputItem> = None;
        let mut scratch = [0u8; MAX_OUTPUT_CHUNK];
        let mut outcome = ExecutionOutcome::Completed;

        let mut child_exited = false;
        loop {
            if control.cancelled.load(Ordering::Acquire) || *cancel.borrow() {
                outcome = ExecutionOutcome::Cancelled;
                terminate_child(child.as_mut(), master.as_ref());
                break;
            }
            match child.try_wait() {
                Ok(Some(_)) => child_exited = true,
                Err(_) => {
                    outcome = ExecutionOutcome::Failed;
                    break;
                }
                Ok(None) => {}
            }
            if let Ok(mut resize) = control.resize.lock()
                && let Some(size) = resize.pending.take()
                && master.resize(size).is_err()
            {
                outcome = ExecutionOutcome::Failed;
                break;
            }
            if current.is_none()
                && let Ok(mut input) = control.input.lock()
            {
                current = input.items.pop_front();
            }
            let Some(master_fd) = master.as_raw_fd() else {
                outcome = ExecutionOutcome::Failed;
                break;
            };
            let mut pollfd = libc::pollfd {
                fd: master_fd,
                events: libc::POLLIN
                    | if current.is_some() && !child_exited {
                        libc::POLLOUT
                    } else {
                        0
                    },
                revents: 0,
            };
            let poll_result =
                unsafe { libc::poll(&mut pollfd, 1, POLL_INTERVAL.as_millis() as i32) };
            if poll_result < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                outcome = ExecutionOutcome::Failed;
                break;
            }
            if pollfd.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
                outcome = ExecutionOutcome::Failed;
                break;
            }
            let mut read_would_block = false;
            if pollfd.revents & (libc::POLLIN | libc::POLLHUP) != 0 {
                match reader.read(&mut scratch) {
                    Ok(0) => break,
                    Ok(count) => {
                        let bytes = scratch[..count].to_vec();
                        let result = runtime.block_on(output.push(
                            bytes,
                            OutputChannel::Terminal,
                            cancel.clone(),
                        ));
                        if result.is_err() {
                            outcome =
                                if control.cancelled.load(Ordering::Acquire) || *cancel.borrow() {
                                    ExecutionOutcome::Cancelled
                                } else {
                                    ExecutionOutcome::OutputDeliveryFailed
                                };
                            break;
                        }
                    }
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            || error.kind() == io::ErrorKind::Interrupted =>
                    {
                        read_would_block = true;
                    }
                    // Linux PTY masters commonly report EIO after the slave closes.
                    Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                    Err(_) => {
                        outcome = ExecutionOutcome::Failed;
                        break;
                    }
                }
            }
            if child_exited && (poll_result == 0 || read_would_block) {
                if let Some(pid) = child_pid {
                    terminate_owned_foreground(master.as_ref(), pid);
                }
                break;
            }
            if !child_exited
                && pollfd.revents & libc::POLLOUT != 0
                && let Some(item) = current.as_mut()
            {
                match writer.write(&item.bytes[item.offset..]) {
                    Ok(0) => {
                        outcome = ExecutionOutcome::Failed;
                        break;
                    }
                    Ok(count) => {
                        item.offset += count;
                        if let Ok(mut input) = control.input.lock() {
                            input.pending_bytes = input.pending_bytes.saturating_sub(count);
                            if item.offset == item.bytes.len() {
                                input.written_sequence = item.sequence;
                                input.pending_items = input.pending_items.saturating_sub(1);
                                control.input_written.send_replace(item.sequence);
                            }
                        }
                        if item.offset == item.bytes.len() {
                            current = None;
                        }
                    }
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            || error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        outcome = ExecutionOutcome::Failed;
                        break;
                    }
                }
            }
            if cancel.has_changed().unwrap_or(false) {
                let _ = cancel.borrow_and_update();
            }
        }

        // Closing the writer/master and waiting are done on this owning thread. Signal only
        // the verified PTY session's current foreground group, then the exact child handle.
        if !child_exited
            && let Some(pid) = child_pid
            && child.try_wait().ok().flatten().is_none()
        {
            terminate_owned_foreground(master.as_ref(), pid);
        }
        if !child_exited && !matches!(outcome, ExecutionOutcome::Cancelled) {
            let _ = child.kill();
        }
        drop(writer);
        drop(reader);
        drop(master);
        let status = reap_child(child.as_mut());
        if !matches!(outcome, ExecutionOutcome::Cancelled) && status.is_err() {
            outcome = ExecutionOutcome::Failed;
        }
        outcome
    }

    fn terminate_child(child: &mut dyn Child, master: &dyn MasterPty) {
        if let Some(pid) = child.process_id() {
            terminate_owned_foreground(master, pid);
        }
        let _ = child.kill();
    }

    fn owned_foreground_group(master: &dyn MasterPty, child_pid: u32) -> Option<libc::pid_t> {
        let fd = master.as_raw_fd()?;
        let owned_session = child_pid as libc::pid_t;
        let foreground = unsafe { libc::tcgetpgrp(fd) };
        if foreground > 0 && unsafe { libc::getsid(foreground) } == owned_session {
            Some(foreground)
        } else {
            None
        }
    }

    fn signal_owned_group(master: &dyn MasterPty, child_pid: u32, group: libc::pid_t, signal: i32) {
        // Recheck the PTY's foreground group and session before each signal. The session id
        // remains reserved while any descendant in the PTY session is still alive.
        if owned_foreground_group(master, child_pid) == Some(group) {
            unsafe {
                libc::kill(-group, signal);
            }
        }
    }

    fn terminate_owned_foreground(master: &dyn MasterPty, child_pid: u32) {
        let Some(group) = owned_foreground_group(master, child_pid) else {
            return;
        };
        signal_owned_group(master, child_pid, group, libc::SIGHUP);
        signal_owned_group(master, child_pid, group, libc::SIGTERM);
        thread::sleep(Duration::from_millis(25));
        signal_owned_group(master, child_pid, group, libc::SIGKILL);
    }

    fn reap_child(child: &mut dyn Child) -> io::Result<()> {
        loop {
            match child.try_wait()? {
                Some(_) => return Ok(()),
                None => thread::sleep(POLL_INTERVAL),
            }
        }
    }

    pub(super) fn resolve_default_shell() -> Option<(PathBuf, PathBuf)> {
        let account_shell = account_shell();
        let env_shell = std::env::var_os("SHELL").map(PathBuf::from);
        let program = select_shell(account_shell, env_shell)?;
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
            .or_else(|| std::env::current_dir().ok())?;
        Some((program, home))
    }

    fn select_shell(
        account_shell: Option<PathBuf>,
        environment_shell: Option<PathBuf>,
    ) -> Option<PathBuf> {
        account_shell
            .filter(|path| executable_absolute(path))
            .or_else(|| environment_shell.filter(|path| executable_absolute(path)))
            .or_else(|| {
                let fallback = PathBuf::from("/bin/sh");
                executable_absolute(&fallback).then_some(fallback)
            })
    }

    fn account_shell() -> Option<PathBuf> {
        let mut record = unsafe { std::mem::zeroed::<libc::passwd>() };
        let mut result = std::ptr::null_mut();
        let suggested = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
        let capacity = if suggested > 0 {
            usize::try_from(suggested)
                .ok()?
                .clamp(16 * 1024, 1024 * 1024)
        } else {
            16 * 1024
        };
        let mut buffer = vec![0u8; capacity];
        let status = unsafe {
            libc::getpwuid_r(
                libc::getuid(),
                &mut record,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if status != 0 || result.is_null() || record.pw_shell.is_null() {
            return None;
        }
        let text = unsafe { CStr::from_ptr(record.pw_shell) }.to_str().ok()?;
        Some(PathBuf::from(text))
    }

    fn executable_absolute(path: &Path) -> bool {
        path.is_absolute()
            && path.metadata().is_ok_and(|metadata| metadata.is_file())
            && unsafe {
                libc::access(
                    std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
                        .ok()
                        .as_ref()
                        .map_or(std::ptr::null(), |path| path.as_ptr()),
                    libc::X_OK,
                ) == 0
            }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn shell_policy_requires_absolute_executable_and_fallback_is_explicit() {
            assert!(executable_absolute(Path::new("/bin/sh")));
            assert!(!executable_absolute(Path::new("sh")));
            assert!(!executable_absolute(Path::new("/not/a/real/shell")));
            assert_eq!(
                select_shell(
                    Some(PathBuf::from("/not/a/shell")),
                    Some(PathBuf::from("/bin/sh"))
                ),
                Some(PathBuf::from("/bin/sh"))
            );
            assert_eq!(
                select_shell(
                    Some(PathBuf::from("/proc/self/exe")),
                    Some(PathBuf::from("/bin/sh")),
                ),
                Some(PathBuf::from("/proc/self/exe"))
            );
            assert_eq!(
                select_shell(None, Some(PathBuf::from("relative-shell"))),
                Some(PathBuf::from("/bin/sh"))
            );
        }

        #[test]
        fn input_limits_include_queued_bytes_and_resize_is_validated() {
            let control = LocalShellControl::new();
            assert_eq!(
                control
                    .enqueue_input(&vec![b'x'; MAX_INPUT_REQUEST])
                    .unwrap(),
                1
            );
            assert_eq!(
                control
                    .enqueue_input(&vec![b'y'; MAX_INPUT_REQUEST])
                    .unwrap(),
                2
            );
            assert_eq!(
                control
                    .enqueue_input(&vec![b'z'; MAX_INPUT_REQUEST])
                    .unwrap(),
                3
            );
            assert_eq!(
                control
                    .enqueue_input(&vec![b'q'; MAX_INPUT_REQUEST])
                    .unwrap(),
                4
            );
            assert_eq!(
                control.enqueue_input(b"x"),
                Err(LocalInputError::Backpressure)
            );
            assert_eq!(
                control.enqueue_input(&vec![0; MAX_INPUT_REQUEST + 1]),
                Err(LocalInputError::RequestTooLarge)
            );
            assert_eq!(
                control.request_resize(0, 80),
                Err(LocalResizeError::InvalidSize)
            );
            assert!(control.request_resize(30, 100).unwrap());
            assert!(!control.request_resize(30, 100).unwrap());
            control.request_cancel();
            assert_eq!(control.enqueue_input(b"x"), Err(LocalInputError::Closed));
        }
    }

    #[test]
    // The descendant intentionally outlives this controlled fixture process; it has both an
    // in-test exact-PID cleanup guard and a three-second alarm as independent cleanup paths.
    #[allow(clippy::zombie_processes)]
    fn pty_fixture_child() {
        if std::env::var_os("ADB_WORKBENCH_PTY_FIXTURE").is_none() {
            return;
        }
        use std::io::{Read, Write};
        let mut stdout = std::io::stdout();
        let mode = std::env::var("ADB_WORKBENCH_PTY_FIXTURE_MODE").unwrap_or_default();
        if mode == "descendant" {
            unsafe {
                libc::alarm(3);
            }
            stdout.write_all(b"PTY_FIXTURE_DESCENDANT_ALIVE\n").unwrap();
            stdout.flush().unwrap();
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        if mode == "background-group-child" {
            unsafe {
                libc::alarm(30);
            }
            let ready_fd = std::env::var("ADB_WORKBENCH_PTY_READY_FD")
                .unwrap()
                .parse::<libc::c_int>()
                .unwrap();
            let pid = unsafe { libc::getpid() };
            let process_group = unsafe { libc::getpgrp() };
            let session = unsafe { libc::getsid(0) };
            let tty_session = unsafe { libc::tcgetsid(libc::STDOUT_FILENO) };
            writeln!(
                stdout,
                "\nPTY_FIXTURE_BACKGROUND_CHILD pid={pid} pgrp={process_group} sid={session} tty_sid={tty_session}"
            )
            .unwrap();
            stdout.flush().unwrap();
            let ready = [1u8];
            assert_eq!(
                unsafe { libc::write(ready_fd, ready.as_ptr().cast(), 1) },
                1
            );
            unsafe {
                libc::close(ready_fd);
            }
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        if mode == "background-group-parent-exit" || mode == "background-group-parent-wait" {
            unsafe {
                libc::alarm(30);
            }
            use std::{
                os::fd::{AsRawFd, FromRawFd},
                os::unix::process::CommandExt,
            };

            let mut ready_pipe = [0; 2];
            assert_eq!(unsafe { libc::pipe(ready_pipe.as_mut_ptr()) }, 0);
            let ready_read = unsafe { std::fs::File::from_raw_fd(ready_pipe[0]) };
            let ready_write = unsafe { std::fs::File::from_raw_fd(ready_pipe[1]) };
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "terminal::local::linux_impl::pty_fixture_child",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("ADB_WORKBENCH_PTY_FIXTURE", "1")
                .env("ADB_WORKBENCH_PTY_FIXTURE_MODE", "background-group-child")
                .env(
                    "ADB_WORKBENCH_PTY_READY_FD",
                    ready_write.as_raw_fd().to_string(),
                );
            unsafe {
                command.pre_exec(|| {
                    if libc::setpgid(0, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = command.spawn().unwrap();
            drop(ready_write);
            let mut ready_byte = [0];
            let mut ready_read = ready_read;
            ready_read.read_exact(&mut ready_byte).unwrap();
            drop(ready_read);

            let shell_pid = unsafe { libc::getpid() };
            let shell_group = unsafe { libc::getpgrp() };
            let shell_session = unsafe { libc::getsid(0) };
            let foreground_group = unsafe { libc::tcgetpgrp(libc::STDOUT_FILENO) };
            let shell_start = std::fs::read_to_string(format!("/proc/{shell_pid}/stat"))
                .unwrap()
                .rsplit_once(") ")
                .unwrap()
                .1
                .split_whitespace()
                .nth(19)
                .unwrap()
                .parse::<u64>()
                .unwrap();
            writeln!(
                stdout,
                "\nPTY_FIXTURE_BACKGROUND_PARENT pid={shell_pid} pgrp={shell_group} sid={shell_session} fg={foreground_group} start={shell_start} child={}"
                , child.id()
            )
            .unwrap();
            stdout.flush().unwrap();
            drop(child);
            if mode == "background-group-parent-wait" {
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            return;
        }
        if mode == "descendant-parent" {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "terminal::local::linux_impl::pty_fixture_child",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("ADB_WORKBENCH_PTY_FIXTURE", "1")
                .env("ADB_WORKBENCH_PTY_FIXTURE_MODE", "descendant")
                .spawn()
                .unwrap();
            writeln!(stdout, "PTY_FIXTURE_DESCENDANT_PID={}", child.id()).unwrap();
            stdout.flush().unwrap();
            std::thread::sleep(Duration::from_millis(100));
            return;
        }
        if mode == "flood" {
            stdout.write_all(b"PTY_FIXTURE_READY\n").unwrap();
            stdout.flush().unwrap();
            let block = [b'Z'; 16 * 1024];
            for _ in 0..1024 {
                stdout.write_all(&block).unwrap();
            }
            stdout.flush().unwrap();
            return;
        }
        if mode == "resize" {
            fn write_size(stdout: &mut std::io::Stdout) -> libc::winsize {
                let mut size = unsafe { std::mem::zeroed::<libc::winsize>() };
                let result =
                    unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) };
                assert_eq!(result, 0);
                writeln!(stdout, "PTY_FIXTURE_SIZE:{}:{}", size.ws_row, size.ws_col).unwrap();
                stdout.flush().unwrap();
                size
            }
            let mut current = write_size(&mut stdout);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                let mut observed = unsafe { std::mem::zeroed::<libc::winsize>() };
                let result =
                    unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut observed) };
                assert_eq!(result, 0);
                if observed.ws_row != current.ws_row || observed.ws_col != current.ws_col {
                    current = observed;
                    writeln!(
                        stdout,
                        "PTY_FIXTURE_SIZE:{}:{}",
                        current.ws_row, current.ws_col
                    )
                    .unwrap();
                    stdout.flush().unwrap();
                    loop {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            return;
        }
        if mode == "raw" {
            let mut termios = unsafe { std::mem::zeroed::<libc::termios>() };
            assert_eq!(
                unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut termios) },
                0
            );
            unsafe {
                libc::cfmakeraw(&mut termios);
            }
            assert_eq!(
                unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &termios) },
                0
            );
        }
        stdout.write_all(b"PTY_FIXTURE_READY\n").unwrap();
        stdout.flush().unwrap();
        let mut stdin = std::io::stdin();
        let mut bytes = [0u8; 5];
        stdin.read_exact(&mut bytes).unwrap();
        stdout.write_all(b"PTY_FIXTURE_ECHO:").unwrap();
        stdout.write_all(&bytes).unwrap();
        stdout.flush().unwrap();
    }
}

#[cfg(target_os = "windows")]
#[path = "local/windows.rs"]
mod windows_impl;

#[cfg(target_os = "linux")]
pub(super) use linux_impl::{
    LocalInputError, LocalResizeError, LocalShellControl, LocalWorkerContext, start,
};

#[cfg(all(test, target_os = "linux"))]
pub(super) use linux_impl::start_fixture;

#[cfg(target_os = "windows")]
pub(super) use windows_impl::{
    LocalInputError, LocalResizeError, LocalShellControl, LocalWorkerContext, start,
};

#[cfg(all(test, target_os = "windows"))]
pub(super) use windows_impl::{conpty_available, start_fixture};

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub(super) struct LocalShellControl;

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
impl LocalShellControl {
    pub(super) fn request_cancel(&self) {}
    pub(super) async fn wait_native_exit(&self) -> Result<super::ExecutionOutcome, ()> {
        Err(())
    }
    pub(super) async fn join_native(&self) -> Result<(), ()> {
        Ok(())
    }
}
