use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::io::{
    AsRawHandle, FromRawHandle, OwnedHandle,
};

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject,
    CreateJobObjectW,
    SetInformationJobObject,
    JobObjectExtendedLimitInformation,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
};

pub(super) struct ProcessJob {
    handle: OwnedHandle,
}

impl ProcessJob {
    pub(super) fn new() -> io::Result<Self> {
        // Create an unnamed, non-inheritable Job Object.
        let handle = unsafe {
            CreateJobObjectW(
                std::ptr::null(),
                std::ptr::null(),
            )
        };

        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }

        // SAFETY:
        // CreateJobObjectW returned a valid owned handle.
        // OwnedHandle closes it automatically when dropped.
        let handle = unsafe {
            OwnedHandle::from_raw_handle(handle)
        };

        let mut limits:
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
            unsafe { zeroed() };

        limits.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;

        let result = unsafe {
            SetInformationJobObject(
                handle.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limits as *const
                    JOBOBJECT_EXTENDED_LIMIT_INFORMATION)
                    .cast(),
                size_of::<
                    JOBOBJECT_EXTENDED_LIMIT_INFORMATION
                >() as u32,
            )
        };

        if result == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(Self { handle })
    }

    /// Assigns a process to this job.
    ///
    /// The caller must provide a valid process handle
    /// with the required access rights.
    pub(super) fn assign(
        &self,
        process: &impl AsRawHandle,
    ) -> io::Result<()> {
        let process_handle =
            process.as_raw_handle() as HANDLE;

        let result = unsafe {
            AssignProcessToJobObject(
                self.handle.as_raw_handle(),
                process_handle,
            )
        };

        if result == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(())
    }
}