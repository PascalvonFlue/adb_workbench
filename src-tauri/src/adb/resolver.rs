use std::env;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

pub(crate) fn resolve() -> io::Result<PathBuf> {
    resolve_from(env::var_os("PATH").as_deref(), cfg!(windows))
}

pub(crate) fn resolve_from(path: Option<&OsStr>, windows: bool) -> io::Result<PathBuf> {
    let path = path.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "PATH environment variable not found",
        )
    })?;
    let executable = if windows { "adb.exe" } else { "adb" };
    for directory in env::split_paths(path) {
        if !directory.is_absolute() {
            continue;
        }
        let candidate = directory.join(executable);
        if candidate.is_file() && is_executable(&candidate) {
            return candidate.canonicalize();
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "ADB executable not found in PATH",
    ))
}

pub(crate) fn canonical_executable(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Executable path must be absolute",
        ));
    }
    let metadata = path.metadata()?;
    if !metadata.is_file() || !is_executable(path) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Path is not an executable file",
        ));
    }
    path.canonicalize()
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        path.extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        path.is_file()
    }
}
