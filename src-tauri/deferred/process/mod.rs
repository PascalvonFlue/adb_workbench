use std::io;

use tokio::process::{Child, ChildStdout, Command};

#[cfg(target_os = "linux")]
mod linux;

pub struct OwnedChild {
    child: Child,
}

impl OwnedChild {
    pub fn spawn(mut command: Command) -> io::Result<Self> {
        command.kill_on_drop(true);

        #[cfg(target_os = "linux")]
        linux::configure_parent_death(&mut command);

        let child = command.spawn()?;

        Ok(Self { child })
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub async fn kill(&mut self) -> io::Result<()> {
        self.child.kill().await
    }
}
