/*
 * Copyright 2025 Security Union LLC
 *
 * Licensed under either of
 *
 * * Apache License, Version 2.0
 *   (http://www.apache.org/licenses/LICENSE-2.0)
 * * MIT license
 *   (http://opensource.org/licenses/MIT)
 *
 * at your option.
 *
 * Unless you explicitly state otherwise, any contribution intentionally
 * submitted for inclusion in the work by you, as defined in the Apache-2.0
 * license, shall be dual licensed as above, without any additional terms or
 * conditions.
 */

//! Where log lines go.
//!
//! Every command logs to stderr, so stdout stays for output people read or
//! pipe. `meeting join` owns the terminal, so it logs to a file instead, and while
//! the TUI is up it also points fd 2 at that file: a stray write to stderr
//! from a dependency would otherwise land on top of the picture.

use std::fs::File;
use std::path::{Path, PathBuf};

use tracing::level_filters::LevelFilter;
use tracing_subscriber::EnvFilter;

fn filter() -> EnvFilter {
    EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy()
}

/// Logs to stderr. Also captures `log` records from dependencies.
pub fn init_stderr() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter())
        .with_writer(std::io::stderr)
        .try_init();
}

/// The default `meeting join` log file: `~/Library/Logs/videocall-cli/meeting.log` on
/// macOS, `$XDG_STATE_HOME/videocall-cli/meeting.log` (default
/// `~/.local/state`) elsewhere.
pub fn default_call_log() -> Option<PathBuf> {
    call_log_path(
        cfg!(target_os = "macos"),
        std::env::var_os("HOME").map(PathBuf::from),
        std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
    )
}

/// [`default_call_log`] with the environment passed in.
pub fn call_log_path(
    macos: bool,
    home: Option<PathBuf>,
    xdg_state: Option<PathBuf>,
) -> Option<PathBuf> {
    let base = if macos {
        home?.join("Library").join("Logs")
    } else {
        // XDG says to ignore a relative path.
        match xdg_state.filter(|p| p.is_absolute()) {
            Some(state) => state,
            None => home?.join(".local").join("state"),
        }
    };
    Some(base.join("videocall-cli").join("meeting.log"))
}

/// Opens (appending) the log file, creating its directory. On unix the log
/// names the people in the call, so: new directories are 0700, a symlink at
/// the path is refused (`O_NOFOLLOW`), the file must be a regular file we
/// own, and it is made 0600 even if an older run left it wider.
pub fn open_log(path: &Path) -> std::io::Result<File> {
    if let Some(dir) = path.parent() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // `File::metadata` is fstat on the open descriptor: no race with
        // the path.
        let meta = file.metadata()?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let me = unsafe { libc::geteuid() };
        if !meta.is_file() || meta.uid() != me {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} is not a regular file owned by you", path.display()),
            ));
        }
        if meta.permissions().mode() & 0o777 != 0o600 {
            // fchmod on the descriptor.
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(file)
}

/// Logs to `file`, without colors.
pub fn init_file(file: &File) -> std::io::Result<()> {
    let writer = file.try_clone()?;
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter())
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(writer))
        .try_init();
    Ok(())
}

/// While alive, fd 2 writes to a file; dropping it puts the real stderr
/// back. A no-op where that is not supported.
pub struct StderrRedirect {
    #[cfg(unix)]
    saved: Option<std::os::fd::OwnedFd>,
}

impl StderrRedirect {
    /// Points fd 2 at `file`.
    pub fn to(file: &File) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
            // SAFETY: dup(2) returns a new descriptor we then own exclusively;
            // dup2 only rebinds fd 2, which no Rust object owns.
            let saved = unsafe { libc::dup(2) };
            if saved < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let saved = unsafe { OwnedFd::from_raw_fd(saved) };
            if unsafe { libc::dup2(file.as_raw_fd(), 2) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self { saved: Some(saved) })
        }
        #[cfg(not(unix))]
        {
            let _ = file;
            Ok(Self {})
        }
    }
}

impl Drop for StderrRedirect {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(saved) = self.saved.take() {
            use std::os::fd::AsRawFd;
            // SAFETY: rebinding fd 2 to the descriptor we saved; `saved` is
            // closed when it drops right after.
            unsafe {
                libc::dup2(saved.as_raw_fd(), 2);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_paths() {
        let home = Some(PathBuf::from("/home/me"));
        assert_eq!(
            call_log_path(true, home.clone(), None).unwrap(),
            PathBuf::from("/home/me/Library/Logs/videocall-cli/meeting.log")
        );
        assert_eq!(
            call_log_path(false, home.clone(), None).unwrap(),
            PathBuf::from("/home/me/.local/state/videocall-cli/meeting.log")
        );
        assert_eq!(
            call_log_path(false, home.clone(), Some("/var/state".into())).unwrap(),
            PathBuf::from("/var/state/videocall-cli/meeting.log")
        );
        assert_eq!(
            call_log_path(false, home, Some("relative".into())).unwrap(),
            PathBuf::from("/home/me/.local/state/videocall-cli/meeting.log")
        );
        assert!(call_log_path(true, None, None).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn open_log_is_private_and_appends() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("meeting.log");
        writeln!(open_log(&path).unwrap(), "one").unwrap();
        writeln!(open_log(&path).unwrap(), "two").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn open_log_refuses_symlinks_and_tightens_old_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere");
        std::fs::write(&target, "keep").unwrap();
        let link = dir.path().join("link.log");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(
            open_log(&link).is_err(),
            "a planted symlink must not be followed"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        // A directory where the log should be is refused too.
        let not_a_file = dir.path().join("dir.log");
        std::fs::create_dir(&not_a_file).unwrap();
        assert!(open_log(&not_a_file).is_err());
        // A log left world-readable by an older version is made private.
        let old = dir.path().join("old.log");
        std::fs::write(&old, "").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();
        open_log(&old).unwrap();
        let mode = std::fs::metadata(&old).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // New directories are owner-only.
        let fresh = dir.path().join("a").join("b").join("x.log");
        open_log(&fresh).unwrap();
        for d in [dir.path().join("a"), dir.path().join("a").join("b")] {
            let mode = std::fs::metadata(&d).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", d.display());
        }
    }
}
