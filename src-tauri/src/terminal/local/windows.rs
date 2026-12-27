//! Windows ConPTY local-shell worker.
//!
//! Production availability remains disabled until native Windows lifecycle acceptance. The
//! worker owns a suspended child, its private job, ConPTY and all overlapped pipe operations.

use super::super::{
    CleanupState, DeliveryFailure, ExecutionId, ExecutionOutcome, ExecutionSnapshot,
    MAX_OUTPUT_CHUNK, OutputBuffer, OutputChannel, SessionId,
};
use std::{
    collections::VecDeque,
    ffi::OsString,
    mem::{self, size_of},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::{oneshot, watch};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_BROKEN_PIPE, ERROR_HANDLE_EOF, ERROR_INSUFFICIENT_BUFFER,
        ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_MORE_DATA, ERROR_NO_DATA, ERROR_NOT_FOUND,
        ERROR_OPERATION_ABORTED, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, GetLastError,
        HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
    Security::{
        ACL, ACL_REVISION, AddAccessAllowedAceEx, GetLengthSid, GetTokenInformation, InitializeAcl,
        InitializeSecurityDescriptor, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SID_AND_ATTRIBUTES,
        SetSecurityDescriptorDacl, TOKEN_GROUPS, TOKEN_QUERY, TokenGroups,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
        FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_READ_DATA, FILE_WRITE_DATA, GetFileAttributesW,
        INVALID_FILE_ATTRIBUTES, OPEN_EXISTING, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND,
        ReadFile, WriteFile,
    },
    System::{
        Console::{COORD, HPCON},
        Environment::GetCurrentDirectoryW,
        IO::{CancelIoEx, GetOverlappedResultEx, OVERLAPPED},
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
        },
        LibraryLoader::{GetModuleHandleW, GetProcAddress},
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId,
            GetNamedPipeServerProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_TYPE_BYTE, PIPE_WAIT,
        },
        SystemInformation::GetSystemDirectoryW,
        Threading::{
            CREATE_SUSPENDED, CreateEventW, CreateProcessW, DeleteProcThreadAttributeList,
            EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, InitializeProcThreadAttributeList,
            OpenProcessToken, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, ResetEvent,
            ResumeThread, STARTUPINFOEXW, SetEvent, TerminateProcess, UpdateProcThreadAttribute,
            WaitForMultipleObjects, WaitForSingleObject,
        },
    },
};

pub(super) const MAX_INPUT_REQUEST: usize = 16 * 1024;
pub(super) const MAX_PENDING_INPUT: usize = 64 * 1024;
const MAX_INPUT_ITEMS: usize = 256;
const PIPE_BUFFER_SIZE: u32 = 64 * 1024;
const WAIT_SLICE_MS: u32 = 25;
const NATIVE_SETTLE_DEADLINE: Duration = Duration::from_secs(3);
const S_OK: windows_sys::core::HRESULT = 0;
const LOGON_SID_GROUP: u32 = 0xC000_0000;

#[derive(Clone, Copy)]
struct Api {
    create: unsafe extern "system" fn(
        COORD,
        HANDLE,
        HANDLE,
        u32,
        *mut HPCON,
    ) -> windows_sys::core::HRESULT,
    resize: unsafe extern "system" fn(HPCON, COORD) -> windows_sys::core::HRESULT,
    close: unsafe extern "system" fn(HPCON),
}

impl Api {
    fn load() -> Option<Self> {
        let kernel = wide("kernel32.dll");
        let module = unsafe { GetModuleHandleW(kernel.as_ptr()) };
        if module.is_null() {
            return None;
        }
        unsafe fn resolve<T: Copy>(module: HANDLE, name: &'static [u8]) -> Option<T> {
            let address = unsafe { GetProcAddress(module, name.as_ptr()) }?;
            Some(unsafe { mem::transmute_copy(&address) })
        }
        unsafe {
            Some(Self {
                create: resolve(module, b"CreatePseudoConsole\0")?,
                resize: resolve(module, b"ResizePseudoConsole\0")?,
                close: resolve(module, b"ClosePseudoConsole\0")?,
            })
        }
    }
}

struct OwnedHandle(HANDLE);

unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    fn from_handle(handle: HANDLE) -> Result<Self, NativeError> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            Err(NativeError::Api)
        } else {
            Ok(Self(handle))
        }
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

struct OwnedPseudoConsole {
    raw: HPCON,
    api: Api,
    closed: bool,
}

unsafe impl Send for OwnedPseudoConsole {}

impl OwnedPseudoConsole {
    fn close(&mut self) {
        if !self.closed {
            unsafe { (self.api.close)(self.raw) };
            self.closed = true;
        }
    }
}

impl Drop for OwnedPseudoConsole {
    fn drop(&mut self) {
        // The worker owns this value on a tracked native thread. Explicit close is attempted
        // before drop so manager cleanup can distinguish unresolved shutdown.
        self.close();
    }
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
    pending: Option<(u16, u16)>,
    last_requested: (u16, u16),
}

struct NativeThreadState {
    started: bool,
    handle: Option<JoinHandle<()>>,
}

pub struct LocalShellControl {
    cancelled: AtomicBool,
    input: Mutex<InputState>,
    input_written: watch::Sender<u64>,
    resize: Mutex<ResizeState>,
    native_thread: Mutex<NativeThreadState>,
    native_exit: watch::Sender<Option<Result<ExecutionOutcome, ()>>>,
    initial_size: (u16, u16),
    wake_event: OwnedHandle,
}

impl LocalShellControl {
    #[cfg(test)]
    pub fn new() -> Arc<Self> {
        Self::new_with_size(24, 80).expect("default ConPTY dimensions are valid")
    }

    #[allow(dead_code)] // Production Windows creation remains explicitly gated off.
    pub fn new_with_size(rows: u16, columns: u16) -> Result<Arc<Self>, LocalResizeError> {
        if !(1..=200).contains(&rows) || !(1..=240).contains(&columns) {
            return Err(LocalResizeError::InvalidSize);
        }
        let wake_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        let wake_event =
            OwnedHandle::from_handle(wake_event).map_err(|_| LocalResizeError::Closed)?;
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
                last_requested: (rows, columns),
            }),
            native_thread: Mutex::new(NativeThreadState {
                started: false,
                handle: None,
            }),
            native_exit,
            initial_size: (rows, columns),
            wake_event,
        }))
    }

    pub fn request_cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        unsafe { SetEvent(self.wake_event.raw()) };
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
        unsafe { SetEvent(self.wake_event.raw()) };
        Ok(sequence)
    }

    pub fn request_resize(&self, rows: u16, columns: u16) -> Result<bool, LocalResizeError> {
        if !(1..=200).contains(&rows) || !(1..=240).contains(&columns) {
            return Err(LocalResizeError::InvalidSize);
        }
        if self.cancelled.load(Ordering::Acquire) {
            return Err(LocalResizeError::Closed);
        }
        let mut resize = self.resize.lock().map_err(|_| LocalResizeError::Closed)?;
        if resize.last_requested == (rows, columns) {
            return Ok(false);
        }
        resize.last_requested = (rows, columns);
        resize.pending = Some((rows, columns));
        unsafe { SetEvent(self.wake_event.raw()) };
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

#[derive(Clone)]
struct NativeCleanupReporter {
    execution: ExecutionId,
    status: watch::Sender<ExecutionSnapshot>,
    metadata: watch::Sender<u64>,
    #[cfg(test)]
    unresolved_tx: Option<std::sync::mpsc::Sender<()>>,
}

enum IoSettlement {
    Transferred(u32),
    Cancelled,
    Failed(u32),
}

fn observe_overlapped_until_settled(
    pipe: HANDLE,
    overlapped: &OVERLAPPED,
    reporter: &NativeCleanupReporter,
    completion_event_signaled: bool,
    observation_deadline: Duration,
) -> IoSettlement {
    let deadline = Instant::now() + observation_deadline;
    let mut unresolved_published = false;
    let mut unexpected_error = None;
    loop {
        let mut transferred = 0u32;
        let complete =
            unsafe { GetOverlappedResultEx(pipe, overlapped, &mut transferred, WAIT_SLICE_MS, 0) };
        if complete != 0 {
            return unexpected_error
                .map_or(IoSettlement::Transferred(transferred), IoSettlement::Failed);
        }

        let error = unsafe { GetLastError() };
        if error == ERROR_OPERATION_ABORTED {
            return unexpected_error.map_or(IoSettlement::Cancelled, IoSettlement::Failed);
        }
        if error == ERROR_BROKEN_PIPE
            || error == ERROR_HANDLE_EOF
            || error == ERROR_MORE_DATA
            || error == ERROR_NO_DATA
            || error == ERROR_PIPE_CONNECTED
            || error == ERROR_PIPE_NOT_CONNECTED
        {
            return IoSettlement::Failed(error);
        }
        if error == WAIT_TIMEOUT || error == ERROR_IO_INCOMPLETE {
            if Instant::now() >= deadline && !unresolved_published {
                reporter.publish_unresolved();
                unresolved_published = true;
            }
            continue;
        }

        if completion_event_signaled {
            return IoSettlement::Failed(error);
        }

        // An unexpected completion-query error does not prove that the kernel stopped using
        // OVERLAPPED or its buffer. Keep ownership and retry bounded observations until a
        // documented completion result arrives; expose unresolved state after the deadline.
        unexpected_error.get_or_insert(error);
        if !unresolved_published {
            reporter.publish_unresolved();
            unresolved_published = true;
        }
        // Some invalid-query errors can be returned immediately instead of honoring the
        // completion timeout. This native owner must retain the operation, but should not
        // spin while waiting for a settlement result or external cleanup.
        thread::sleep(Duration::from_millis(u64::from(WAIT_SLICE_MS)));
    }
}

fn cancel_and_observe_overlapped(
    pipe: HANDLE,
    overlapped: &OVERLAPPED,
    reporter: &NativeCleanupReporter,
) -> IoSettlement {
    let cancel_error = if unsafe { CancelIoEx(pipe, overlapped) } == 0 {
        let error = unsafe { GetLastError() };
        (error != ERROR_NOT_FOUND).then_some(error)
    } else {
        None
    };
    match observe_overlapped_until_settled(
        pipe,
        overlapped,
        reporter,
        false,
        NATIVE_SETTLE_DEADLINE,
    ) {
        IoSettlement::Transferred(_) if cancel_error.is_some() => {
            IoSettlement::Failed(cancel_error.unwrap())
        }
        IoSettlement::Cancelled if cancel_error.is_some() => {
            IoSettlement::Failed(cancel_error.unwrap())
        }
        settlement => settlement,
    }
}

impl NativeCleanupReporter {
    fn publish_unresolved(&self) {
        let mut changed = false;
        self.status.send_modify(|snapshot| {
            if snapshot.id == self.execution
                && snapshot.cleanup != CleanupState::Completed
                && snapshot.cleanup != CleanupState::Unresolved
            {
                snapshot.cleanup = CleanupState::Unresolved;
                changed = true;
            }
        });
        if changed {
            self.metadata.send_modify(|revision| {
                *revision = revision
                    .checked_add(1)
                    .expect("terminal metadata revision exhausted");
            });
            #[cfg(test)]
            if let Some(unresolved_tx) = &self.unresolved_tx {
                let _ = unresolved_tx.send(());
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum NativeError {
    Api,
    Unsupported,
    Io,
    Cleanup,
}

#[cfg(test)]
pub fn conpty_available() -> bool {
    Api::load().is_some()
}

impl NativeError {
    fn last() -> Self {
        let code = unsafe { GetLastError() };
        if code == ERROR_OPERATION_ABORTED || code == ERROR_BROKEN_PIPE {
            Self::Io
        } else {
            Self::Api
        }
    }
}

struct ShellCommand {
    program: PathBuf,
    arguments: Vec<OsString>,
    cwd: PathBuf,
    #[cfg(test)]
    fault: Option<NativeTestFault>,
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum NativeTestFault {
    AfterPseudoConsole,
    AssignProcess,
    ResumeThread,
}

pub async fn start(context: LocalWorkerContext) -> Result<ExecutionOutcome, ()> {
    if Api::load().is_none() {
        // Availability remains gated off on Windows; this is a defensive typed execution result
        // if a future internal caller reaches the worker on an unsupported Windows release.
        return Ok(ExecutionOutcome::Failed);
    }
    let Some(shell) = resolve_default_shell() else {
        return Ok(ExecutionOutcome::Failed);
    };
    start_command(context, shell).await.map_err(|_| ())
}

#[cfg(test)]
pub async fn start_fixture(
    context: LocalWorkerContext,
    program: PathBuf,
    _args: Vec<OsString>,
    mode: &'static str,
) -> Result<ExecutionOutcome, ()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("C:\\"));
    let test_name = match mode {
        "idle" => "terminal::local::windows_impl::tests::fixture_idle",
        "flood" => "terminal::local::windows_impl::tests::fixture_flood",
        "resize" => "terminal::local::windows_impl::tests::fixture_resize",
        "descendant" => "terminal::local::windows_impl::tests::fixture_descendant_parent",
        _ => "terminal::local::windows_impl::tests::fixture_echo",
    };
    let fault = match mode {
        "fault-after-pseudoconsole" => Some(NativeTestFault::AfterPseudoConsole),
        "fault-assign-process" => Some(NativeTestFault::AssignProcess),
        "fault-resume-thread" => Some(NativeTestFault::ResumeThread),
        _ => None,
    };
    start_command(
        context,
        ShellCommand {
            program,
            arguments: vec![
                OsString::from("--exact"),
                OsString::from(test_name),
                OsString::from("--nocapture"),
                OsString::from("--test-threads=1"),
            ],
            cwd,
            fault,
        },
    )
    .await
    .map_err(|_| ())
}

fn resolve_default_shell() -> Option<ShellCommand> {
    let directory = system_directory()?;
    let powershell = directory
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    let command_prompt = directory.join("cmd.exe");
    let (program, arguments) = if is_executable_file(&powershell) {
        (
            powershell,
            vec![OsString::from("-NoLogo"), OsString::from("-NoExit")],
        )
    } else if is_executable_file(&command_prompt) {
        (command_prompt, Vec::new())
    } else {
        return None;
    };
    let cwd = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
        .or_else(current_directory)?;
    Some(ShellCommand {
        program,
        arguments,
        cwd,
        #[cfg(test)]
        fault: None,
    })
}

fn system_directory() -> Option<PathBuf> {
    let mut buffer = vec![0u16; 32768];
    let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
    if length == 0 || length as usize >= buffer.len() {
        return None;
    }
    buffer.truncate(length as usize);
    Some(PathBuf::from(OsString::from_wide(&buffer)))
}

fn current_directory() -> Option<PathBuf> {
    let mut buffer = vec![0u16; 32768];
    let length = unsafe { GetCurrentDirectoryW(buffer.len() as u32, buffer.as_mut_ptr()) };
    if length == 0 || length as usize >= buffer.len() {
        return None;
    }
    buffer.truncate(length as usize);
    Some(PathBuf::from(OsString::from_wide(&buffer)))
}

fn is_executable_file(path: &Path) -> bool {
    let wide = path
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let attributes = unsafe { GetFileAttributesW(wide.as_ptr()) };
    attributes != INVALID_FILE_ATTRIBUTES && attributes & 0x10 == 0
}

async fn start_command(
    context: LocalWorkerContext,
    shell: ShellCommand,
) -> Result<ExecutionOutcome, NativeError> {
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
            .map_err(|_| NativeError::Cleanup)?;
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
    let worker_control = control.clone();
    let worker_output = output.clone();
    let worker_cancel = cancel.clone();
    let worker_status = status.clone();
    let cleanup_reporter = NativeCleanupReporter {
        execution,
        status: status.clone(),
        metadata: metadata.clone(),
        #[cfg(test)]
        unresolved_tx: None,
    };
    let worker_cleanup_reporter = cleanup_reporter.clone();
    let worker_runtime = runtime.clone();
    let handle = thread::Builder::new()
        .name(format!(
            "adb-workbench-conpty-{}-{}",
            session.0, execution.0
        ))
        .spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_native(
                    worker_control.clone(),
                    worker_output.clone(),
                    worker_cancel,
                    worker_runtime.clone(),
                    shell,
                    worker_cleanup_reporter,
                )
            }));
            let outcome = match outcome {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(NativeError::Cleanup)) | Err(_) => {
                    worker_output.fail(DeliveryFailure::WorkerFailed);
                    worker_status.send_modify(|snapshot| {
                        snapshot.cleanup = CleanupState::Unresolved;
                        snapshot.outcome = Some(ExecutionOutcome::Failed);
                    });
                    worker_control.native_exit.send_replace(Some(Err(())));
                    let _ = done_tx.send(Err(()));
                    return;
                }
                Ok(Err(_)) => ExecutionOutcome::Failed,
            };
            runtime.block_on(worker_output.close_after_worker());
            worker_control.native_exit.send_replace(Some(Ok(outcome)));
            let _ = done_tx.send(Ok(outcome));
        });
    let handle = match handle {
        Ok(handle) => handle,
        Err(_) => {
            output.close_after_worker().await;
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

    struct CancelOnDrop(Arc<LocalShellControl>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.request_cancel();
        }
    }
    let _cancel_on_drop = CancelOnDrop(control.clone());
    match done_rx.await.map_err(|_| NativeError::Cleanup)? {
        Ok(outcome) => {
            control
                .join_native()
                .await
                .map_err(|_| NativeError::Cleanup)?;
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
            Err(NativeError::Cleanup)
        }
    }
}

fn run_native(
    control: Arc<LocalShellControl>,
    output: Arc<OutputBuffer>,
    mut cancel: watch::Receiver<bool>,
    runtime: tokio::runtime::Handle,
    shell: ShellCommand,
    cleanup_reporter: NativeCleanupReporter,
) -> Result<ExecutionOutcome, NativeError> {
    struct PendingInputCleanup(Arc<LocalShellControl>);
    impl Drop for PendingInputCleanup {
        fn drop(&mut self) {
            self.0.release_pending_input();
        }
    }
    let _pending_input = PendingInputCleanup(control.clone());

    let api = Api::load().ok_or(NativeError::Unsupported)?;
    let (input_pipe, input_client) = named_pipe_pair(true, cleanup_reporter.clone())?;
    let (output_pipe, output_client) = named_pipe_pair(false, cleanup_reporter.clone())?;
    let mut pseudo_raw: HPCON = 0;
    let hr = unsafe {
        (api.create)(
            COORD {
                X: control.initial_size.1 as i16,
                Y: control.initial_size.0 as i16,
            },
            input_client.raw(),
            output_client.raw(),
            0,
            &mut pseudo_raw,
        )
    };
    if hr != S_OK || pseudo_raw == 0 {
        return Err(NativeError::Api);
    }
    let mut pseudo = OwnedPseudoConsole {
        raw: pseudo_raw,
        api,
        closed: false,
    };
    #[cfg(test)]
    if shell.fault == Some(NativeTestFault::AfterPseudoConsole) {
        return Err(NativeError::Api);
    }
    let write_event =
        OwnedHandle::from_handle(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })?;

    let job = create_kill_on_close_job()?;
    let (process, primary_thread) = spawn_suspended(&shell, pseudo.raw)?;
    // CreateProcess is complete, so the caller-side ConPTY pipe references can now be closed.
    drop(input_client);
    drop(output_client);
    #[cfg(test)]
    let assigned = if shell.fault == Some(NativeTestFault::AssignProcess) {
        0
    } else {
        unsafe { AssignProcessToJobObject(job.raw(), process.raw()) }
    };
    #[cfg(not(test))]
    let assigned = unsafe { AssignProcessToJobObject(job.raw(), process.raw()) };
    if assigned == 0 {
        let _ = terminate_process_checked(process.raw());
        let deadline = Instant::now() + NATIVE_SETTLE_DEADLINE;
        let process_settled = wait_for_process_until(process.raw(), deadline).is_ok();
        let job_settled = wait_for_job_empty_until(job.raw(), deadline).is_ok();
        if !process_settled || !job_settled {
            hold_until_process_and_job_settle(process.raw(), job.raw());
        }
        pseudo.close();
        if !process_settled || !job_settled {
            return Err(NativeError::Cleanup);
        }
        return Err(NativeError::Api);
    }
    let delivery_failed = Arc::new(AtomicBool::new(false));
    let discard = Arc::new(AtomicBool::new(false));
    let reader = match spawn_output_reader(
        output_pipe,
        OutputDrainContext {
            control: control.clone(),
            output,
            cancel: cancel.clone(),
            runtime,
            failed: delivery_failed.clone(),
            discard: discard.clone(),
            cleanup_reporter: cleanup_reporter.clone(),
        },
    ) {
        Ok(reader) => reader,
        Err(_error) => {
            let _ = terminate_process_checked(process.raw());
            let deadline = Instant::now() + NATIVE_SETTLE_DEADLINE;
            let process_settled = wait_for_process_until(process.raw(), deadline).is_ok();
            let job_settled = wait_for_job_empty_until(job.raw(), deadline).is_ok();
            if !process_settled || !job_settled {
                hold_until_process_and_job_settle(process.raw(), job.raw());
            }
            pseudo.close();
            if !process_settled || !job_settled {
                return Err(NativeError::Cleanup);
            }
            return Ok(ExecutionOutcome::Failed);
        }
    };
    if control.cancelled.load(Ordering::Acquire) || *cancel.borrow() {
        let _ = unsafe { TerminateJobObject(job.raw(), 1) };
        let _ = terminate_process_checked(process.raw());
        let deadline = Instant::now() + NATIVE_SETTLE_DEADLINE;
        let process_settled = wait_for_process_until(process.raw(), deadline).is_ok();
        let job_settled = wait_for_job_empty_until(job.raw(), deadline).is_ok();
        if !process_settled || !job_settled {
            hold_until_process_and_job_settle(process.raw(), job.raw());
        }
        discard.store(true, Ordering::Release);
        pseudo.close();
        if reader.join().is_err() || !process_settled || !job_settled {
            return Err(NativeError::Cleanup);
        }
        return Ok(ExecutionOutcome::Cancelled);
    }
    #[cfg(test)]
    let resumed = if shell.fault == Some(NativeTestFault::ResumeThread) {
        u32::MAX
    } else {
        unsafe { ResumeThread(primary_thread.raw()) }
    };
    #[cfg(not(test))]
    let resumed = unsafe { ResumeThread(primary_thread.raw()) };
    drop(primary_thread);
    if resumed == u32::MAX {
        let _ = unsafe { TerminateJobObject(job.raw(), 1) };
        let _ = terminate_process_checked(process.raw());
        let deadline = Instant::now() + NATIVE_SETTLE_DEADLINE;
        let process_settled = wait_for_process_until(process.raw(), deadline).is_ok();
        let job_settled = wait_for_job_empty_until(job.raw(), deadline).is_ok();
        if !process_settled || !job_settled {
            hold_until_process_and_job_settle(process.raw(), job.raw());
        }
        discard.store(true, Ordering::Release);
        pseudo.close();
        let reader_settled = reader.join().map_err(|_| NativeError::Cleanup);
        reader_settled?;
        if !process_settled || !job_settled {
            return Err(NativeError::Cleanup);
        }
        return Err(NativeError::Api);
    }
    let mut write_overlapped = Box::new(unsafe { mem::zeroed::<OVERLAPPED>() });
    write_overlapped.hEvent = write_event.raw();
    let mut write_pending = false;
    let mut current_input: Option<InputItem> = None;
    let mut outcome = ExecutionOutcome::Completed;
    let mut process_exited = false;

    loop {
        if control.cancelled.load(Ordering::Acquire) || *cancel.borrow() {
            outcome = if delivery_failed.load(Ordering::Acquire) {
                ExecutionOutcome::OutputDeliveryFailed
            } else {
                ExecutionOutcome::Cancelled
            };
            break;
        }
        if delivery_failed.load(Ordering::Acquire) {
            outcome = ExecutionOutcome::OutputDeliveryFailed;
            break;
        }
        let wait = unsafe { WaitForSingleObject(process.raw(), 0) };
        if wait == WAIT_OBJECT_0 {
            process_exited = true;
            break;
        }
        if wait != WAIT_TIMEOUT {
            outcome = ExecutionOutcome::Failed;
            break;
        }

        unsafe { ResetEvent(control.wake_event.raw()) };
        let pending_resize = match control.resize.lock() {
            Ok(mut resize) => resize.pending.take(),
            Err(_) => {
                outcome = ExecutionOutcome::Failed;
                break;
            }
        };
        if let Some((rows, columns)) = pending_resize {
            let hr = unsafe {
                (api.resize)(
                    pseudo.raw,
                    COORD {
                        X: columns as i16,
                        Y: rows as i16,
                    },
                )
            };
            if hr != S_OK {
                outcome = ExecutionOutcome::Failed;
                break;
            }
        }
        if current_input.is_none() && !write_pending {
            current_input = match control.input.lock() {
                Ok(mut input) => input.items.pop_front(),
                Err(_) => {
                    outcome = ExecutionOutcome::Failed;
                    break;
                }
            };
        }
        if let Some(item) = current_input.as_mut()
            && !write_pending
        {
            let bytes = &item.bytes[item.offset..];
            unsafe { ResetEvent(write_event.raw()) };
            *write_overlapped = unsafe { mem::zeroed::<OVERLAPPED>() };
            write_overlapped.hEvent = write_event.raw();
            let mut written = 0u32;
            let ok = unsafe {
                WriteFile(
                    input_pipe.raw(),
                    bytes.as_ptr(),
                    bytes.len() as u32,
                    &mut written,
                    &mut *write_overlapped,
                )
            };
            if ok == 0 {
                let error = unsafe { GetLastError() };
                if error != ERROR_IO_PENDING {
                    outcome = ExecutionOutcome::Failed;
                    break;
                }
                write_pending = true;
            } else if written == 0 {
                outcome = ExecutionOutcome::Failed;
                break;
            } else {
                if !account_input_write(&control, item, written as usize) {
                    outcome = ExecutionOutcome::Failed;
                    break;
                }
                if item.offset == item.bytes.len() {
                    current_input = None;
                }
            }
        }

        let waits = [control.wake_event.raw(), write_event.raw(), process.raw()];
        let wait =
            unsafe { WaitForMultipleObjects(waits.len() as u32, waits.as_ptr(), 0, WAIT_SLICE_MS) };
        if wait == WAIT_OBJECT_0 + 1 && write_pending {
            write_pending = false;
            match observe_overlapped_until_settled(
                input_pipe.raw(),
                &write_overlapped,
                &cleanup_reporter,
                true,
                NATIVE_SETTLE_DEADLINE,
            ) {
                IoSettlement::Transferred(written) if written > 0 => {
                    let Some(item) = current_input.as_mut() else {
                        outcome = ExecutionOutcome::Failed;
                        break;
                    };
                    if !account_input_write(&control, item, written as usize) {
                        outcome = ExecutionOutcome::Failed;
                        break;
                    }
                    if item.offset == item.bytes.len() {
                        current_input = None;
                    }
                }
                IoSettlement::Cancelled => {
                    outcome = ExecutionOutcome::Cancelled;
                    break;
                }
                IoSettlement::Transferred(_) | IoSettlement::Failed(_) => {
                    outcome = ExecutionOutcome::Failed;
                    break;
                }
            }
        } else if wait == WAIT_OBJECT_0 + 2 {
            process_exited = true;
            break;
        } else if wait != WAIT_OBJECT_0 && wait != WAIT_TIMEOUT {
            outcome = ExecutionOutcome::Failed;
            break;
        }
        if cancel.has_changed().unwrap_or(false) {
            let _ = cancel.borrow_and_update();
        }
    }

    // The main native owner handles process/job state. The independent reader remains live
    // while ClosePseudoConsole waits on pre-24H2 systems and switches to discard on teardown.
    let cancelled = control.cancelled.load(Ordering::Acquire) || *cancel.borrow();
    if !process_exited || cancelled || !matches!(outcome, ExecutionOutcome::Completed) {
        discard.store(true, Ordering::Release);
        let terminated = unsafe { TerminateJobObject(job.raw(), 1) };
        if terminated == 0 && active_job_processes(job.raw()).unwrap_or(1) > 0 {
            outcome = ExecutionOutcome::Failed;
        }
    } else {
        // A shell can exit while background descendants remain. They belong to this session.
        let terminated = unsafe { TerminateJobObject(job.raw(), 1) };
        if terminated == 0 && active_job_processes(job.raw()).unwrap_or(1) > 0 {
            outcome = ExecutionOutcome::Failed;
        }
    }

    if write_pending
        && matches!(
            cancel_and_observe_overlapped(input_pipe.raw(), &write_overlapped, &cleanup_reporter,),
            IoSettlement::Failed(_)
        )
    {
        outcome = ExecutionOutcome::Failed;
    }
    if !process_exited
        && unsafe { WaitForSingleObject(process.raw(), 0) } != WAIT_OBJECT_0
        && terminate_process_checked(process.raw()).is_err()
    {
        outcome = ExecutionOutcome::Failed;
    }
    let settle_deadline = Instant::now() + NATIVE_SETTLE_DEADLINE;
    let process_settled = wait_for_process_until(process.raw(), settle_deadline).is_ok();
    let job_settled = wait_for_job_empty_until(job.raw(), settle_deadline).is_ok();
    if !process_settled || !job_settled {
        // Keep all handles and the native owner thread alive until settlement is confirmed.
        // The async manager can report its bounded deadline as unresolved in the meantime.
        discard.store(true, Ordering::Release);
        hold_until_process_and_job_settle(process.raw(), job.raw());
    }
    // ClosePseudoConsole can wait on older Windows versions. Its independent reader remains
    // active through this call so it can drain final output until the pipe closes.
    pseudo.close();
    if reader.join().is_err() {
        outcome = ExecutionOutcome::Failed;
    }
    if delivery_failed.load(Ordering::Acquire) {
        outcome = ExecutionOutcome::OutputDeliveryFailed;
    } else if cancelled && !matches!(outcome, ExecutionOutcome::OutputDeliveryFailed) {
        outcome = ExecutionOutcome::Cancelled;
    }
    Ok(outcome)
}

fn account_input_write(control: &LocalShellControl, item: &mut InputItem, count: usize) -> bool {
    item.offset += count;
    if let Ok(mut input) = control.input.lock() {
        input.pending_bytes = input.pending_bytes.saturating_sub(count);
        if item.offset == item.bytes.len() {
            input.written_sequence = item.sequence;
            input.pending_items = input.pending_items.saturating_sub(1);
            control.input_written.send_replace(item.sequence);
        }
        true
    } else {
        false
    }
}

struct OutputDrainContext {
    control: Arc<LocalShellControl>,
    output: Arc<OutputBuffer>,
    cancel: watch::Receiver<bool>,
    runtime: tokio::runtime::Handle,
    failed: Arc<AtomicBool>,
    discard: Arc<AtomicBool>,
    cleanup_reporter: NativeCleanupReporter,
}

fn spawn_output_reader(
    pipe: OwnedHandle,
    context: OutputDrainContext,
) -> Result<JoinHandle<()>, NativeError> {
    thread::Builder::new()
        .name("adb-workbench-conpty-output".into())
        .spawn(move || {
            let failure_control = context.control.clone();
            let failure_flag = context.failed.clone();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                drain_output(pipe, context)
            }));
            if !matches!(result, Ok(Ok(()))) {
                failure_flag.store(true, Ordering::Release);
                failure_control.request_cancel();
            }
        })
        .map_err(|_| NativeError::Cleanup)
}

fn drain_output(pipe: OwnedHandle, mut context: OutputDrainContext) -> Result<(), NativeError> {
    let OutputDrainContext {
        control,
        output,
        cancel,
        runtime,
        failed,
        discard,
        cleanup_reporter,
    } = &mut context;
    let event = OwnedHandle::from_handle(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })?;
    let mut overlapped = Box::new(unsafe { mem::zeroed::<OVERLAPPED>() });
    overlapped.hEvent = event.raw();
    let mut scratch = [0u8; MAX_OUTPUT_CHUNK];
    loop {
        if control.cancelled.load(Ordering::Acquire) || *cancel.borrow() {
            discard.store(true, Ordering::Release);
        }
        unsafe { ResetEvent(event.raw()) };
        *overlapped = unsafe { mem::zeroed() };
        overlapped.hEvent = event.raw();
        let mut count = 0u32;
        let started = unsafe {
            ReadFile(
                pipe.raw(),
                scratch.as_mut_ptr(),
                scratch.len() as u32,
                &mut count,
                &mut *overlapped,
            )
        };
        if started == 0 {
            let error = unsafe { GetLastError() };
            if error == ERROR_BROKEN_PIPE {
                return Ok(());
            }
            if error != ERROR_IO_PENDING {
                return Err(NativeError::last());
            }
            loop {
                let wait = unsafe { WaitForSingleObject(event.raw(), WAIT_SLICE_MS) };
                if wait == WAIT_TIMEOUT {
                    if control.cancelled.load(Ordering::Acquire) || *cancel.borrow() {
                        discard.store(true, Ordering::Release);
                    }
                    continue;
                }
                if wait != WAIT_OBJECT_0 {
                    let _ =
                        cancel_and_observe_overlapped(pipe.raw(), &overlapped, cleanup_reporter);
                    return Err(NativeError::Api);
                }
                break;
            }
            match observe_overlapped_until_settled(
                pipe.raw(),
                &overlapped,
                cleanup_reporter,
                true,
                NATIVE_SETTLE_DEADLINE,
            ) {
                IoSettlement::Transferred(bytes) => count = bytes,
                IoSettlement::Cancelled
                | IoSettlement::Failed(
                    ERROR_BROKEN_PIPE | ERROR_HANDLE_EOF | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED,
                ) => return Ok(()),
                IoSettlement::Failed(_) => return Err(NativeError::Io),
            }
        }
        if count == 0 {
            return Ok(());
        }
        if discard.load(Ordering::Acquire) {
            continue;
        }
        let bytes = scratch[..count as usize].to_vec();
        if runtime
            .block_on(output.push(bytes, OutputChannel::Terminal, cancel.clone()))
            .is_err()
        {
            if control.cancelled.load(Ordering::Acquire) || *cancel.borrow() {
                discard.store(true, Ordering::Release);
                continue;
            }
            failed.store(true, Ordering::Release);
            discard.store(true, Ordering::Release);
            control.request_cancel();
        }
        if cancel.has_changed().unwrap_or(false) {
            let _ = cancel.borrow_and_update();
        }
    }
}

struct RestrictedPipeSecurity {
    descriptor: Box<SECURITY_DESCRIPTOR>,
    acl: Vec<usize>,
}

impl RestrictedPipeSecurity {
    fn for_current_logon(input_for_conpty: bool) -> Result<Self, NativeError> {
        let mut token = ptr::null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(NativeError::Api);
        }
        let token = OwnedHandle::from_handle(token)?;
        let mut required = 0u32;
        unsafe {
            GetTokenInformation(token.raw(), TokenGroups, ptr::null_mut(), 0, &mut required);
        }
        if required == 0 || required > 64 * 1024 {
            return Err(NativeError::Api);
        }
        let word_count = (required as usize).div_ceil(size_of::<usize>());
        let mut groups_storage = vec![0usize; word_count];
        let storage_bytes = u32::try_from(groups_storage.len() * size_of::<usize>())
            .map_err(|_| NativeError::Api)?;
        if unsafe {
            GetTokenInformation(
                token.raw(),
                TokenGroups,
                groups_storage.as_mut_ptr().cast(),
                storage_bytes,
                &mut required,
            )
        } == 0
        {
            return Err(NativeError::Api);
        }
        let groups = groups_storage.as_ptr().cast::<TOKEN_GROUPS>();
        let count = unsafe { (*groups).GroupCount as usize };
        let groups_offset = std::mem::offset_of!(TOKEN_GROUPS, Groups);
        let max_count = (storage_bytes as usize).saturating_sub(groups_offset)
            / size_of::<SID_AND_ATTRIBUTES>();
        if count == 0 || count > max_count {
            return Err(NativeError::Api);
        }
        let groups_base = unsafe { (*groups).Groups.as_ptr() };
        let logon_sid = (0..count)
            .filter_map(|index| unsafe { groups_base.add(index).as_ref() })
            .find(|entry| entry.Attributes & LOGON_SID_GROUP == LOGON_SID_GROUP)
            .map(|entry| entry.Sid)
            .ok_or(NativeError::Api)?;
        Self::from_logon_sid(logon_sid, input_for_conpty)
    }

    fn from_logon_sid(
        logon_sid: *mut core::ffi::c_void,
        input_for_conpty: bool,
    ) -> Result<Self, NativeError> {
        if logon_sid.is_null() || unsafe { GetLengthSid(logon_sid) } == 0 {
            return Err(NativeError::Api);
        }
        let mut acl = vec![0usize; 256];
        let acl_ptr = acl.as_mut_ptr().cast::<ACL>();
        let acl_bytes =
            u32::try_from(acl.len() * size_of::<usize>()).map_err(|_| NativeError::Api)?;
        if unsafe { InitializeAcl(acl_ptr, acl_bytes, ACL_REVISION) } == 0 {
            return Err(NativeError::Api);
        }
        // The server access masks include each pipe direction's required rights. The client
        // side requests only FILE_READ_DATA or FILE_WRITE_DATA, not generic client write access.
        let access = if input_for_conpty {
            FILE_GENERIC_WRITE | FILE_READ_DATA
        } else {
            FILE_GENERIC_READ | FILE_WRITE_DATA
        };
        if unsafe { AddAccessAllowedAceEx(acl_ptr, ACL_REVISION, 0, access, logon_sid) } == 0 {
            return Err(NativeError::Api);
        }
        let mut descriptor = Box::<SECURITY_DESCRIPTOR>::default();
        let descriptor_ptr = (&mut *descriptor as *mut SECURITY_DESCRIPTOR).cast();
        if unsafe { InitializeSecurityDescriptor(descriptor_ptr, 1) } == 0
            || unsafe { SetSecurityDescriptorDacl(descriptor_ptr, 1, acl_ptr, 0) } == 0
        {
            return Err(NativeError::Api);
        }
        Ok(Self { descriptor, acl })
    }

    fn attributes(&mut self) -> SECURITY_ATTRIBUTES {
        let _keep_acl_alive = &self.acl;
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: (&mut *self.descriptor as *mut SECURITY_DESCRIPTOR).cast(),
            bInheritHandle: 0,
        }
    }
}

fn secure_pipe_path() -> Result<Vec<u16>, NativeError> {
    let mut nonce = [0u8; 16];
    if unsafe {
        BCryptGenRandom(
            ptr::null_mut(),
            nonce.as_mut_ptr(),
            nonce.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    } != 0
    {
        return Err(NativeError::Api);
    }
    let mut name = String::with_capacity(32);
    for byte in nonce {
        use std::fmt::Write as _;
        write!(name, "{byte:02x}").map_err(|_| NativeError::Api)?;
    }
    Ok(wide(&format!(r"\\.\pipe\adb-workbench-{name}")))
}

fn named_pipe_pair(
    input_for_conpty: bool,
    cleanup_reporter: NativeCleanupReporter,
) -> Result<(OwnedHandle, OwnedHandle), NativeError> {
    let wide_path = secure_pipe_path()?;
    let mut security = RestrictedPipeSecurity::for_current_logon(input_for_conpty)?;
    let security_attributes = security.attributes();
    let access = if input_for_conpty {
        PIPE_ACCESS_OUTBOUND
    } else {
        PIPE_ACCESS_INBOUND
    };
    let server = unsafe {
        CreateNamedPipeW(
            wide_path.as_ptr(),
            access | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            PIPE_BUFFER_SIZE,
            PIPE_BUFFER_SIZE,
            0,
            &security_attributes,
        )
    };
    let server = OwnedHandle::from_handle(server)?;
    let connect_event =
        OwnedHandle::from_handle(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })?;
    let mut connect = Box::new(unsafe { mem::zeroed::<OVERLAPPED>() });
    connect.hEvent = connect_event.raw();
    let connected = unsafe { ConnectNamedPipe(server.raw(), &mut *connect) };
    let connect_error = if connected == 0 {
        unsafe { GetLastError() }
    } else {
        0
    };
    if connected == 0 {
        let error = connect_error;
        if error != ERROR_IO_PENDING && error != ERROR_PIPE_CONNECTED {
            return Err(NativeError::last());
        }
    }
    let client = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            if input_for_conpty {
                FILE_READ_DATA
            } else {
                FILE_WRITE_DATA
            },
            0,
            ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if client.is_null() || client == INVALID_HANDLE_VALUE {
        if connect_error == ERROR_IO_PENDING {
            let _ = cancel_and_observe_overlapped(server.raw(), &connect, &cleanup_reporter);
        }
        return Err(NativeError::Api);
    }
    let client = OwnedHandle(client);
    if connected == 0 && connect_error != ERROR_PIPE_CONNECTED {
        let wait = unsafe { WaitForSingleObject(connect_event.raw(), 2_000) };
        if wait != WAIT_OBJECT_0 {
            let _ = cancel_and_observe_overlapped(server.raw(), &connect, &cleanup_reporter);
            return Err(NativeError::Api);
        }
        if matches!(
            observe_overlapped_until_settled(
                server.raw(),
                &connect,
                &cleanup_reporter,
                true,
                NATIVE_SETTLE_DEADLINE,
            ),
            IoSettlement::Failed(error) if error != ERROR_PIPE_CONNECTED
        ) {
            return Err(NativeError::last());
        }
    }
    let mut client_pid = 0;
    let mut server_pid = 0;
    if unsafe { GetNamedPipeClientProcessId(server.raw(), &mut client_pid) } == 0
        || unsafe { GetNamedPipeServerProcessId(server.raw(), &mut server_pid) } == 0
        || !valid_pipe_peer_ids(client_pid, server_pid, std::process::id())
    {
        return Err(NativeError::Api);
    }
    drop(connect_event);
    Ok((server, client))
}

fn valid_pipe_peer_ids(client_pid: u32, server_pid: u32, expected_pid: u32) -> bool {
    client_pid == expected_pid && server_pid == expected_pid
}

fn create_kill_on_close_job() -> Result<OwnedHandle, NativeError> {
    let job = OwnedHandle::from_handle(unsafe { CreateJobObjectW(ptr::null(), ptr::null()) })?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if unsafe {
        SetInformationJobObject(
            job.raw(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    } == 0
    {
        return Err(NativeError::Api);
    }
    Ok(job)
}

struct AttributeList {
    storage: Vec<usize>,
    pointer: *mut core::ffi::c_void,
}

impl AttributeList {
    fn new(pseudo: HPCON) -> Result<Self, NativeError> {
        let mut bytes = 0usize;
        unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut bytes) };
        if bytes == 0 || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER {
            return Err(NativeError::Api);
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let pointer = storage.as_mut_ptr().cast();
        if unsafe { InitializeProcThreadAttributeList(pointer, 1, 0, &mut bytes) } == 0 {
            return Err(NativeError::Api);
        }
        if unsafe {
            UpdateProcThreadAttribute(
                pointer,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                pseudo as *const core::ffi::c_void,
                size_of::<HANDLE>(),
                ptr::null_mut(),
                ptr::null(),
            )
        } == 0
        {
            unsafe { DeleteProcThreadAttributeList(pointer) };
            return Err(NativeError::Api);
        }
        Ok(Self { storage, pointer })
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.pointer) };
        let _ = &self.storage;
    }
}

fn spawn_suspended(
    shell: &ShellCommand,
    pseudo: HPCON,
) -> Result<(OwnedHandle, OwnedHandle), NativeError> {
    let attributes = AttributeList::new(pseudo)?;
    let mut startup: STARTUPINFOEXW = unsafe { mem::zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.lpAttributeList = attributes.pointer.cast();

    let application = wide_os(shell.program.as_os_str());
    let cwd = wide_os(shell.cwd.as_os_str());
    let commandline = build_commandline(&shell.program, &shell.arguments);
    let mut commandline = commandline;
    let mut process_info: PROCESS_INFORMATION = unsafe { mem::zeroed() };
    let created = unsafe {
        CreateProcessW(
            application.as_ptr(),
            commandline.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT,
            ptr::null(),
            cwd.as_ptr(),
            &startup.StartupInfo,
            &mut process_info,
        )
    };
    if created == 0 {
        return Err(NativeError::Api);
    }
    let process = OwnedHandle::from_handle(process_info.hProcess)?;
    let thread = OwnedHandle::from_handle(process_info.hThread)?;
    Ok((process, thread))
}

fn terminate_process_checked(process: HANDLE) -> Result<(), NativeError> {
    if unsafe { TerminateProcess(process, 1) } == 0 {
        // An already-signaled process handle is a confirmed benign race; every other failure
        // remains an error and is not hidden as a successful kill request.
        if unsafe { WaitForSingleObject(process, 0) } != WAIT_OBJECT_0 {
            return Err(NativeError::Api);
        }
    }
    Ok(())
}

fn wait_for_process_until(process: HANDLE, deadline: Instant) -> Result<(), NativeError> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(NativeError::Cleanup);
        }
        let wait = unsafe {
            WaitForSingleObject(process, left.as_millis().clamp(1, u32::MAX as u128) as u32)
        };
        if wait == WAIT_OBJECT_0 {
            return Ok(());
        }
        if wait != WAIT_TIMEOUT {
            return Err(NativeError::Cleanup);
        }
    }
}

fn active_job_processes(job: HANDLE) -> Result<u32, NativeError> {
    let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    if unsafe {
        QueryInformationJobObject(
            job,
            JobObjectBasicAccountingInformation,
            (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
            size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            ptr::null_mut(),
        )
    } == 0
    {
        Err(NativeError::Api)
    } else {
        Ok(accounting.ActiveProcesses)
    }
}

fn hold_until_process_and_job_settle(process: HANDLE, job: HANDLE) {
    loop {
        let process_done = unsafe { WaitForSingleObject(process, 0) } == WAIT_OBJECT_0;
        let job_empty = active_job_processes(job).is_ok_and(|count| count == 0);
        if process_done && job_empty {
            return;
        }
        if !process_done {
            let _ = unsafe { TerminateProcess(process, 1) };
        }
        if !job_empty {
            let _ = unsafe { TerminateJobObject(job, 1) };
        }
        thread::sleep(Duration::from_millis(WAIT_SLICE_MS as u64));
    }
}

fn wait_for_job_empty_until(job: HANDLE, deadline: Instant) -> Result<(), NativeError> {
    loop {
        if active_job_processes(job)? == 0 {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(NativeError::Cleanup);
        }
        thread::sleep(Duration::from_millis(WAIT_SLICE_MS as u64));
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn wide_os(text: &std::ffi::OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

fn build_commandline(program: &Path, arguments: &[OsString]) -> Vec<u16> {
    let mut parts = Vec::with_capacity(arguments.len() + 1);
    parts.push(program.as_os_str().to_os_string());
    parts.extend(arguments.iter().cloned());
    let mut command = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        if index != 0 {
            command.push(b' ' as u16);
        }
        quote_windows_argument(&mut command, &part.encode_wide().collect::<Vec<_>>());
    }
    command.push(0);
    command
}

fn quote_windows_argument(output: &mut Vec<u16>, input: &[u16]) {
    output.push(b'"' as u16);
    let mut slashes = 0usize;
    for unit in input.iter().copied() {
        if unit == b'\\' as u16 {
            slashes += 1;
            continue;
        }
        if unit == b'"' as u16 {
            output.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2 + 1));
        } else {
            output.extend(std::iter::repeat_n(b'\\' as u16, slashes));
        }
        slashes = 0;
        output.push(unit);
    }
    output.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
    output.push(b'"' as u16);
}

// This fixture test is also the harmless child image used by native tests. It runs as a child
// only when launched with the exact libtest filter selected by start_fixture.
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, GetConsoleScreenBufferInfo, GetStdHandle, STD_OUTPUT_HANDLE,
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_ACCESS_DENIED, GetHandleInformation, HANDLE_FLAG_INHERIT},
        Security::{ACCESS_ALLOWED_ACE, GetAce},
    };

    #[test]
    fn conpty_exports_are_detected_without_startup_side_effects() {
        // Older Windows releases can lack these exports; detection must stay non-fatal.
        let _available = Api::load().is_some();
    }

    #[test]
    fn windows_conpty_fixture_requires_runtime_exports() {
        assert!(
            Api::load().is_some(),
            "native acceptance requires CreatePseudoConsole, ResizePseudoConsole and ClosePseudoConsole"
        );
    }

    #[test]
    fn shell_resolution_uses_only_system_directory_paths() {
        assert_eq!(
            build_commandline(Path::new(r"C:\Windows\cmd.exe"), &[]).last(),
            Some(&0)
        );
        let encoded = build_commandline(
            Path::new(r"C:\Program Files\WindowsPowerShell\v1.0\powershell.exe"),
            &[OsString::from("-NoLogo")],
        );
        assert!(String::from_utf16_lossy(&encoded).contains("-NoLogo"));
        if let Some(shell) = resolve_default_shell() {
            assert!(shell.program.starts_with(system_directory().unwrap()));
            assert!(shell.cwd.is_dir());
        }
    }

    #[test]
    fn input_and_resize_controls_enforce_shared_bounds() {
        let control = LocalShellControl::new();
        assert_eq!(
            control.request_resize(0, 80),
            Err(LocalResizeError::InvalidSize)
        );
        assert_eq!(
            control.request_resize(24, 241),
            Err(LocalResizeError::InvalidSize)
        );
        assert_eq!(control.request_resize(40, 120), Ok(true));
        assert_eq!(control.request_resize(40, 120), Ok(false));
        for sequence in 1..=4 {
            assert_eq!(
                control.enqueue_input(&vec![b'X'; MAX_INPUT_REQUEST]),
                Ok(sequence)
            );
        }
        assert_eq!(
            control.enqueue_input(b"x"),
            Err(LocalInputError::Backpressure)
        );

        let item_limited = LocalShellControl::new();
        for sequence in 1..=MAX_INPUT_ITEMS as u64 {
            assert_eq!(item_limited.enqueue_input(b"x"), Ok(sequence));
        }
        assert_eq!(
            item_limited.enqueue_input(b"x"),
            Err(LocalInputError::Backpressure)
        );
    }

    #[test]
    fn pipe_security_fails_closed_without_a_logon_sid() {
        assert!(RestrictedPipeSecurity::from_logon_sid(ptr::null_mut(), true).is_err());
        assert!(RestrictedPipeSecurity::from_logon_sid(ptr::null_mut(), false).is_err());
    }

    #[test]
    fn pipe_names_use_fresh_random_tokens_and_peer_ids_are_exact() {
        let first = secure_pipe_path().unwrap();
        let second = secure_pipe_path().unwrap();
        assert_ne!(first, second);
        assert!(String::from_utf16_lossy(&first).starts_with(r"\\.\pipe\adb-workbench-"));
        assert!(valid_pipe_peer_ids(42, 42, 42));
        assert!(!valid_pipe_peer_ids(42, 43, 42));
        assert!(!valid_pipe_peer_ids(43, 42, 42));
    }

    #[test]
    fn named_pipe_first_instance_flag_rejects_a_second_server() {
        let path = secure_pipe_path().unwrap();
        let mut security = RestrictedPipeSecurity::for_current_logon(true).unwrap();
        let attributes = security.attributes();
        let create = || unsafe {
            CreateNamedPipeW(
                path.as_ptr(),
                PIPE_ACCESS_OUTBOUND | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                PIPE_BUFFER_SIZE,
                PIPE_BUFFER_SIZE,
                0,
                &attributes,
            )
        };
        let first = OwnedHandle::from_handle(create()).unwrap();
        let second = create();
        assert!(second.is_null() || second == INVALID_HANDLE_VALUE);
        assert_eq!(unsafe { GetLastError() }, ERROR_ACCESS_DENIED);
        drop(first);
    }

    #[test]
    fn pipe_security_has_an_explicit_single_ace_dacl() {
        for (input_for_conpty, expected_mask) in [
            (true, FILE_GENERIC_WRITE | FILE_READ_DATA),
            (false, FILE_GENERIC_READ | FILE_WRITE_DATA),
        ] {
            let mut security = RestrictedPipeSecurity::for_current_logon(input_for_conpty).unwrap();
            let attributes = security.attributes();
            assert_eq!(attributes.bInheritHandle, 0);
            assert!(!attributes.lpSecurityDescriptor.is_null());
            let dacl = unsafe {
                (*attributes
                    .lpSecurityDescriptor
                    .cast::<SECURITY_DESCRIPTOR>())
                .Dacl
            };
            assert!(!dacl.is_null());
            assert_eq!(unsafe { (*dacl).AceCount }, 1);
            let mut ace_ptr = ptr::null_mut();
            assert_ne!(unsafe { GetAce(dacl, 0, &mut ace_ptr) }, 0);
            let ace = unsafe { &*ace_ptr.cast::<ACCESS_ALLOWED_ACE>() };
            assert_eq!(ace.Header.AceType, 0, "ACE type is ACCESS_ALLOWED_ACE");
            assert_eq!(ace.Mask, expected_mask);
            let sid = (&ace.SidStart as *const u32).cast_mut().cast();
            assert_ne!(unsafe { GetLengthSid(sid) }, 0);
        }
    }

    #[test]
    fn pending_pipe_read_is_retained_until_cancel_completion_is_observed() {
        let (status, _) = watch::channel(ExecutionSnapshot {
            id: ExecutionId(77),
            cleanup: CleanupState::Running,
            outcome: None,
            delivery: super::super::super::DeliveryOutcome::Pending,
        });
        let (metadata, _) = watch::channel(0);
        let reporter = NativeCleanupReporter {
            execution: ExecutionId(77),
            status,
            metadata,
            unresolved_tx: None,
        };
        let (pipe, client) = named_pipe_pair(false, reporter.clone()).unwrap();
        for handle in [pipe.raw(), client.raw()] {
            let mut flags = 0u32;
            assert_ne!(unsafe { GetHandleInformation(handle, &mut flags) }, 0);
            assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);
        }
        let event =
            OwnedHandle::from_handle(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })
                .unwrap();
        let mut overlapped = Box::new(unsafe { mem::zeroed::<OVERLAPPED>() });
        overlapped.hEvent = event.raw();
        let mut buffer = Box::new([0u8; 64]);
        let mut transferred = 0u32;
        let started = unsafe {
            ReadFile(
                pipe.raw(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut transferred,
                &mut *overlapped,
            )
        };
        assert_eq!(started, 0);
        assert_eq!(unsafe { GetLastError() }, ERROR_IO_PENDING);

        assert!(matches!(
            cancel_and_observe_overlapped(pipe.raw(), &overlapped, &reporter),
            IoSettlement::Cancelled
        ));
        assert!(buffer.iter().all(|byte| *byte == 0));
        drop(client);
        drop(buffer);
        drop(overlapped);
        drop(event);
        drop(pipe);
    }

    #[test]
    fn pending_pipe_write_is_cancelled_without_releasing_its_buffer_early() {
        let (status, _) = watch::channel(ExecutionSnapshot {
            id: ExecutionId(76),
            cleanup: CleanupState::Running,
            outcome: None,
            delivery: super::super::super::DeliveryOutcome::Pending,
        });
        let (metadata, _) = watch::channel(0);
        let reporter = NativeCleanupReporter {
            execution: ExecutionId(76),
            status,
            metadata,
            unresolved_tx: None,
        };
        let (pipe, client) = named_pipe_pair(true, reporter.clone()).unwrap();
        let event =
            OwnedHandle::from_handle(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })
                .unwrap();
        let mut overlapped = Box::new(unsafe { mem::zeroed::<OVERLAPPED>() });
        overlapped.hEvent = event.raw();
        let buffer = Box::new([0x5Au8; 256 * 1024]);
        let mut offset = 0usize;
        loop {
            unsafe { ResetEvent(event.raw()) };
            *overlapped = unsafe { mem::zeroed() };
            overlapped.hEvent = event.raw();
            let mut written = 0u32;
            let started = unsafe {
                WriteFile(
                    pipe.raw(),
                    buffer[offset..].as_ptr(),
                    (buffer.len() - offset) as u32,
                    &mut written,
                    &mut *overlapped,
                )
            };
            if started != 0 {
                assert!(written > 0);
                offset += written as usize;
                continue;
            }
            assert_eq!(unsafe { GetLastError() }, ERROR_IO_PENDING);
            break;
        }
        assert!(offset < buffer.len());
        assert!(matches!(
            cancel_and_observe_overlapped(pipe.raw(), &overlapped, &reporter),
            IoSettlement::Cancelled
        ));
        assert!(buffer.iter().all(|byte| *byte == 0x5A));
        drop(client);
        drop(buffer);
        drop(overlapped);
        drop(event);
        drop(pipe);
    }

    #[test]
    fn pending_named_pipe_connection_is_cancelled_and_settled() {
        let (status, _) = watch::channel(ExecutionSnapshot {
            id: ExecutionId(75),
            cleanup: CleanupState::Running,
            outcome: None,
            delivery: super::super::super::DeliveryOutcome::Pending,
        });
        let (metadata, _) = watch::channel(0);
        let reporter = NativeCleanupReporter {
            execution: ExecutionId(75),
            status,
            metadata,
            unresolved_tx: None,
        };
        let path = secure_pipe_path().unwrap();
        let mut security = RestrictedPipeSecurity::for_current_logon(true).unwrap();
        let attributes = security.attributes();
        let pipe = unsafe {
            CreateNamedPipeW(
                path.as_ptr(),
                PIPE_ACCESS_OUTBOUND | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                PIPE_BUFFER_SIZE,
                PIPE_BUFFER_SIZE,
                0,
                &attributes,
            )
        };
        let pipe = OwnedHandle::from_handle(pipe).unwrap();
        let event =
            OwnedHandle::from_handle(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })
                .unwrap();
        let mut overlapped = Box::new(unsafe { mem::zeroed::<OVERLAPPED>() });
        overlapped.hEvent = event.raw();
        assert_eq!(unsafe { ConnectNamedPipe(pipe.raw(), &mut *overlapped) }, 0);
        assert_eq!(unsafe { GetLastError() }, ERROR_IO_PENDING);
        assert!(matches!(
            cancel_and_observe_overlapped(pipe.raw(), &overlapped, &reporter),
            IoSettlement::Cancelled
        ));
        drop(overlapped);
        drop(event);
        drop(pipe);
    }

    #[test]
    fn completion_racing_cancel_is_observed_before_pending_memory_is_released() {
        let (status, _) = watch::channel(ExecutionSnapshot {
            id: ExecutionId(78),
            cleanup: CleanupState::Running,
            outcome: None,
            delivery: super::super::super::DeliveryOutcome::Pending,
        });
        let (metadata, _) = watch::channel(0);
        let reporter = NativeCleanupReporter {
            execution: ExecutionId(78),
            status,
            metadata,
            unresolved_tx: None,
        };
        let (pipe, client) = named_pipe_pair(false, reporter.clone()).unwrap();
        let event =
            OwnedHandle::from_handle(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })
                .unwrap();
        let mut overlapped = Box::new(unsafe { mem::zeroed::<OVERLAPPED>() });
        overlapped.hEvent = event.raw();
        let mut buffer = Box::new([0u8; 64]);
        let mut transferred = 0u32;
        assert_eq!(
            unsafe {
                ReadFile(
                    pipe.raw(),
                    buffer.as_mut_ptr(),
                    buffer.len() as u32,
                    &mut transferred,
                    &mut *overlapped,
                )
            },
            0
        );
        assert_eq!(unsafe { GetLastError() }, ERROR_IO_PENDING);
        let byte = b"R";
        assert_ne!(
            unsafe {
                WriteFile(
                    client.raw(),
                    byte.as_ptr(),
                    1,
                    &mut transferred,
                    ptr::null_mut(),
                )
            },
            0
        );
        assert_eq!(
            unsafe { WaitForSingleObject(event.raw(), 1_000) },
            WAIT_OBJECT_0
        );
        assert!(matches!(
            cancel_and_observe_overlapped(pipe.raw(), &overlapped, &reporter),
            IoSettlement::Transferred(1)
        ));
        assert_eq!(buffer[0], b'R');
        drop(client);
        drop(buffer);
        drop(overlapped);
        drop(event);
        drop(pipe);
    }

    #[test]
    fn pending_operation_remains_owned_across_deadline_until_late_cancellation_settles() {
        let (status, status_rx) = watch::channel(ExecutionSnapshot {
            id: ExecutionId(79),
            cleanup: CleanupState::Running,
            outcome: None,
            delivery: super::super::super::DeliveryOutcome::Pending,
        });
        let (metadata, metadata_rx) = watch::channel(0);
        let (unresolved_tx, unresolved_rx) = std::sync::mpsc::channel();
        let reporter = NativeCleanupReporter {
            execution: ExecutionId(79),
            status,
            metadata,
            unresolved_tx: Some(unresolved_tx),
        };
        let (pipe, client) = named_pipe_pair(false, reporter.clone()).unwrap();
        let event =
            OwnedHandle::from_handle(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })
                .unwrap();
        let mut overlapped = Box::new(unsafe { mem::zeroed::<OVERLAPPED>() });
        overlapped.hEvent = event.raw();
        let mut buffer = Box::new([0u8; 64]);
        let mut transferred = 0u32;
        assert_eq!(
            unsafe {
                ReadFile(
                    pipe.raw(),
                    buffer.as_mut_ptr(),
                    buffer.len() as u32,
                    &mut transferred,
                    &mut *overlapped,
                )
            },
            0
        );
        assert_eq!(unsafe { GetLastError() }, ERROR_IO_PENDING);

        // This independent controller only cancels after the operation owner has published
        // deadline expiry. The observer continues to own the pipe, OVERLAPPED, event and
        // buffer until the kernel reports a terminal completion result.
        let pipe_handle = pipe.raw() as usize;
        let overlapped_ptr = (&mut *overlapped as *mut OVERLAPPED) as usize;
        let cancel_controller = thread::spawn(move || {
            unresolved_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("deadline should publish unresolved cleanup");
            unsafe { CancelIoEx(pipe_handle as HANDLE, overlapped_ptr as *const OVERLAPPED) }
        });

        assert!(matches!(
            observe_overlapped_until_settled(
                pipe.raw(),
                &overlapped,
                &reporter,
                false,
                Duration::from_millis(30),
            ),
            IoSettlement::Cancelled
        ));
        assert_eq!(
            status_rx.borrow().cleanup,
            CleanupState::Unresolved,
            "I/O settlement alone must not claim the whole worker is cleaned up"
        );
        assert_eq!(*metadata_rx.borrow(), 1);
        assert_eq!(cancel_controller.join().unwrap(), 1);
        assert!(buffer.iter().all(|byte| *byte == 0));

        drop(client);
        drop(buffer);
        drop(overlapped);
        drop(event);
        drop(pipe);
    }

    #[test]
    fn fixture_echo() {
        if !std::env::args().any(|arg| arg == "--exact") {
            return;
        }
        let mut stdout = std::io::stdout();
        stdout.write_all(b"PTY_FIXTURE_READY").unwrap();
        stdout.flush().unwrap();
        let mut stdin = std::io::stdin();
        let mut bytes = [0u8; 5];
        stdin.read_exact(&mut bytes).unwrap();
        stdout.write_all(b"PTY_FIXTURE_ECHO:").unwrap();
        stdout.write_all(&bytes).unwrap();
        stdout.flush().unwrap();
    }

    #[test]
    fn fixture_idle() {
        if std::env::args().any(|arg| arg == "--exact") {
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
    }

    #[test]
    fn fixture_flood() {
        if !std::env::args().any(|arg| arg == "--exact") {
            return;
        }
        let mut stdout = std::io::stdout();
        let bytes = [b'Z'; 16 * 1024];
        for _ in 0..1024 {
            stdout.write_all(&bytes).unwrap();
        }
        stdout.flush().unwrap();
    }

    fn fixture_dimensions() -> Option<(i16, i16)> {
        let output = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        let mut info = unsafe { mem::zeroed::<CONSOLE_SCREEN_BUFFER_INFO>() };
        if output.is_null() || unsafe { GetConsoleScreenBufferInfo(output, &mut info) } == 0 {
            return None;
        }
        Some((
            info.srWindow.Bottom - info.srWindow.Top + 1,
            info.srWindow.Right - info.srWindow.Left + 1,
        ))
    }

    #[test]
    fn fixture_resize() {
        if !std::env::args().any(|arg| arg == "--exact") {
            return;
        }
        let Some(initial) = fixture_dimensions() else {
            panic!("fixture must observe its ConPTY dimensions");
        };
        println!("PTY_FIXTURE_SIZE_INITIAL:{}:{}", initial.0, initial.1);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(current) = fixture_dimensions()
                && current != initial
            {
                println!("PTY_FIXTURE_SIZE_CHANGED:{}:{}", current.0, current.1);
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("ConPTY dimensions did not change before fixture deadline");
    }

    #[test]
    fn fixture_descendant_parent() {
        if !std::env::args().any(|arg| arg == "--exact") {
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "terminal::local::windows_impl::tests::fixture_descendant_leaf",
                "--nocapture",
                "--test-threads=1",
            ])
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .expect("fixture descendant starts inside the execution job");
        println!("PTY_FIXTURE_DESCENDANT_PID={}", child.id());
        std::io::stdout().flush().unwrap();
        let mut release = [0u8; 1];
        std::io::stdin().read_exact(&mut release).unwrap();
        drop(child);
    }

    #[test]
    fn fixture_descendant_leaf() {
        if std::env::args().any(|arg| arg == "--exact") {
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
    }
}
