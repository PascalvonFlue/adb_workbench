use std::io;
use tokio::process::Command;

pub(super) fn configure_parent_death(command: &mut Command) {
    let parent_pid = std::process::id();

    // SAFETY:
    // The pre-exec callback only performs system calls
    // and constructs OS errors. It does not allocate
    // memory or acquire application locks.
    unsafe {
        command.pre_exec(move || {
            let result = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);

            if result == -1 {
                return Err(io::Error::last_os_error());
            }

            // Handle the race where the parent exits
            // before the death signal is configured.
            if libc::getppid() as u32 != parent_pid {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }

            Ok(())
        });
    }
}
