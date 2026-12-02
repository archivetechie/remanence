//! Checked directory handles for canonical objects supplied from the daemon's host.
//! Startup resolves the future spool without creating it, rejects overlapping or
//! differently mounted roots, and retains the exact handles that requests use.

use std::path::{Path, PathBuf};

/// Local source roots admitted before a writable daemon changes its filesystem.
/// The empty default disables local ingestion and performs no filesystem access.
#[derive(Debug, Default)]
pub struct LocalSourceRoots {
    #[cfg(target_os = "linux")]
    roots: Vec<Root>,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct Root {
    configured: PathBuf,
    canonical: PathBuf,
    handle: std::fs::File,
}

impl LocalSourceRoots {
    /// Open and check configured roots against the spool as it will exist.
    /// This reads only; it neither creates the spool nor changes permissions.
    pub fn open_and_check(roots: &[PathBuf], spool_dir: &Path) -> Result<Self, String> {
        if roots.is_empty() {
            return Ok(Self::default());
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(startup_error(
                &roots[0],
                spool_dir,
                "not supported on this operating system",
            ))
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let (spool_path, spool_handle) = resolve_future_spool(spool_dir).map_err(|error| {
                startup_error(
                    &roots[0],
                    spool_dir,
                    format!("cannot resolve the spool's path: {error}"),
                )
            })?;
            let mut checked = Self::default();
            for root in roots {
                let fail = |reason| startup_error(root, spool_dir, reason);
                let handle = open_directory(root).map_err(|error| {
                    fail(if error.raw_os_error() == Some(libc::ENOTDIR) {
                        "not a directory".to_owned()
                    } else {
                        format!("not an existing directory: {error}")
                    })
                })?;
                if paths_overlap(root, spool_dir) {
                    return Err(fail("overlaps the spool".to_owned()));
                }
                let canonical = std::fs::read_link(proc_fd(&handle))
                    .map_err(|error| fail(format!("cannot resolve its path: {error}")))?;
                if paths_overlap(&canonical, &spool_path) {
                    return Err(fail("overlaps the spool".to_owned()));
                }
                for other in &checked.roots {
                    if paths_overlap(root, &other.configured)
                        || paths_overlap(&canonical, &other.canonical)
                    {
                        return Err(fail(format!(
                            "overlaps the local source root {}",
                            other.configured.display()
                        )));
                    }
                }
                let identity = |file: &std::fs::File| -> Result<_, String> {
                    let metadata = file
                        .metadata()
                        .map_err(|error| fail(format!("cannot read its mount: {error}")))?;
                    let mount = mount_id(file)
                        .map_err(|error| fail(format!("cannot read its mount: {error}")))?;
                    Ok((metadata.dev(), Some(mount)))
                };
                if !same_mount(identity(&handle)?, identity(&spool_handle)?) {
                    return Err(fail("not on the spool's mount".to_owned()));
                }
                checked.roots.push(Root {
                    configured: root.clone(),
                    canonical,
                    handle,
                });
            }
            Ok(checked)
        }
    }
}

fn startup_error(root: &Path, spool: &Path, reason: impl std::fmt::Display) -> String {
    format!(
        "error: configure local source root {} for the spool {}: {reason}",
        root.display(),
        spool.display()
    )
}

#[cfg(target_os = "linux")]
fn paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

#[cfg(target_os = "linux")]
fn same_mount(left: (u64, Option<u64>), right: (u64, Option<u64>)) -> bool {
    left.0 == right.0 && left.1.is_some() && left.1 == right.1
}

#[cfg(target_os = "linux")]
fn proc_fd(file: &std::fs::File) -> PathBuf {
    use std::os::fd::AsRawFd;
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(target_os = "linux")]
fn open_directory(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)
}

#[cfg(target_os = "linux")]
fn mount_id(file: &std::fs::File) -> std::io::Result<u64> {
    use std::os::fd::AsRawFd;
    let text = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    text.lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .and_then(|value| value.trim().parse().ok())
        .ok_or_else(|| std::io::Error::other("mount id not reported"))
}

/// Resolve existing components, then retain the directory above an absent suffix.
/// Resolving each existing symlink matters even when the spool itself is absent.
#[cfg(target_os = "linux")]
fn resolve_future_spool(path: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    use std::path::Component;
    if !path.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path is not absolute",
        ));
    }
    let mut resolved = PathBuf::from("/");
    let mut parent_handle = None;
    for component in path.components() {
        if matches!(component, Component::RootDir | Component::CurDir) {
            continue;
        }
        if parent_handle.is_some() {
            if component == Component::ParentDir {
                return Err(std::io::Error::other("parent component"));
            }
            resolved.push(component);
            continue;
        }
        let next = resolved.join(component);
        match std::fs::symlink_metadata(&next) {
            Ok(_) => {
                resolved = std::fs::canonicalize(next)?;
                if !std::fs::metadata(&resolved)?.is_dir() {
                    return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                parent_handle = Some(open_directory(&resolved)?);
                resolved = next;
            }
            Err(error) => return Err(error),
        }
    }
    let handle = match parent_handle {
        Some(handle) => handle,
        None => open_directory(&resolved)?,
    };
    Ok((resolved, handle))
}

impl LocalSourceRoots {
    pub(crate) fn is_empty(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.roots.is_empty()
        }
        #[cfg(not(target_os = "linux"))]
        {
            true
        }
    }

    /// Check only the request's spelling; filesystem access follows the stream's end.
    pub(crate) fn validate_path(&self, path: &str) -> Result<(), tonic::Status> {
        if !Path::new(path).is_absolute() {
            return Err(tonic::Status::invalid_argument(
                "canonical local start local_source_path must be an absolute path",
            ));
        }
        #[cfg(target_os = "linux")]
        if self
            .roots
            .iter()
            .any(|root| Path::new(path).starts_with(&root.configured))
        {
            return Ok(());
        }
        Err(tonic::Status::failed_precondition(format!(
            "local_source_path {path} is not beneath any daemon.local_source_roots directory"
        )))
    }

    /// Resolve by the held directory, then link that file handle without reading bytes.
    pub(crate) fn link_source(
        &self,
        path: &str,
        declared: u64,
        spool: &Path,
    ) -> Result<LocalSourceLink, tonic::Status> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (path, declared, spool);
            Err(tonic::Status::failed_precondition(
                "canonical local start is not enabled: daemon.local_source_roots is empty",
            ))
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
            self.validate_path(path)?;
            let root = self
                .roots
                .iter()
                .find(|root| Path::new(path).starts_with(&root.configured))
                .expect("validated path matches a held root");
            let file = open_beneath(root, path)?;
            let metadata = file
                .metadata()
                .map_err(|error| open_error(path, &root.configured, error))?;
            if !metadata.is_file() {
                return Err(tonic::Status::failed_precondition(format!(
                    "local_source_path {path} is not a regular file"
                )));
            }
            if metadata.len() != declared {
                return Err(tonic::Status::invalid_argument(format!(
                    "canonical REM object file holds {} bytes, expected {declared}",
                    metadata.len()
                )));
            }
            let link_error = |error: String| {
                tonic::Status::failed_precondition(format!(
                    "cannot link local_source_path {path} into the spool {}: {error}",
                    spool.display()
                ))
            };
            let spool_metadata =
                std::fs::metadata(spool).map_err(|error| link_error(error.to_string()))?;
            if metadata.dev() != spool_metadata.dev() {
                return Err(tonic::Status::failed_precondition(format!(
                    "local_source_path {path} is not on the spool filesystem of {}",
                    spool.display()
                )));
            }
            let destination = spool.join(format!("spool-{}.bin", uuid::Uuid::new_v4()));
            let from = std::ffi::CString::new(proc_fd(&file).as_os_str().as_bytes())
                .expect("generated proc fd has no NUL");
            let to = std::ffi::CString::new(destination.as_os_str().as_bytes()).map_err(|_| {
                link_error(std::io::Error::from_raw_os_error(libc::EINVAL).to_string())
            })?;
            // SAFETY: both NUL-terminated paths live through the syscall. The proc
            // magic link addresses our still-held O_PATH fd; no caller path is reopened.
            let result = unsafe {
                libc::linkat(
                    libc::AT_FDCWD,
                    from.as_ptr(),
                    libc::AT_FDCWD,
                    to.as_ptr(),
                    libc::AT_SYMLINK_FOLLOW,
                )
            };
            if result != 0 {
                // No guard on failure: in particular, EEXIST never owns that name.
                return Err(link_error(std::io::Error::last_os_error().to_string()));
            }
            let guard = LocalSourceLink {
                path: destination,
                armed: true,
            };
            let linked = std::fs::symlink_metadata(guard.path())
                .map_err(|error| link_error(error.to_string()))?;
            if (linked.dev(), linked.ino()) != (metadata.dev(), metadata.ino()) {
                return Err(link_error(
                    "linked file identity differs from opened file".to_owned(),
                ));
            }
            Ok(guard)
        }
    }
}

#[cfg(target_os = "linux")]
fn open_error(path: &str, root: &Path, error: std::io::Error) -> tonic::Status {
    tonic::Status::failed_precondition(format!(
        "cannot open local_source_path {path} beneath {} without following links: {error}",
        root.display()
    ))
}

/// The comparison is a snapshot; a later rename cannot redirect the held handle.
#[cfg(target_os = "linux")]
fn open_beneath(root: &Root, path: &str) -> Result<std::fs::File, tonic::Status> {
    use std::os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    };
    let replaced = || {
        tonic::Status::failed_precondition(format!(
            "local source root {} was replaced after the daemon started; restart the daemon",
            root.configured.display()
        ))
    };
    let current = std::fs::metadata(&root.configured).map_err(|_| replaced())?;
    let held = root.handle.metadata().map_err(|_| replaced())?;
    if (current.dev(), current.ino()) != (held.dev(), held.ino()) {
        return Err(replaced());
    }
    let relative = Path::new(path)
        .strip_prefix(&root.configured)
        .expect("the resolver selected this root by whole components");
    let relative = if relative.as_os_str().is_empty() {
        Path::new(".")
    } else {
        relative
    };
    let relative = std::ffi::CString::new(relative.as_os_str().as_bytes()).map_err(|_| {
        open_error(
            path,
            &root.configured,
            std::io::Error::from_raw_os_error(libc::EINVAL),
        )
    })?;
    // SAFETY: all-zero is a valid open_how; set supported fields, leaving mode zero.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_XDEV;
    // SAFETY: root fd remains held; the path and initialized how live through the syscall.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.handle.as_raw_fd(),
            relative.as_ptr(),
            &how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(open_error(
            path,
            &root.configured,
            std::io::Error::last_os_error(),
        ));
    }
    // SAFETY: successful openat2 returned a new descriptor owned only by this File.
    Ok(unsafe { std::fs::File::from_raw_fd(fd as std::os::fd::RawFd) })
}

/// Own only the daemon's new name, from successful linkat until append_finish takes it.
#[derive(Debug)]
pub(crate) struct LocalSourceLink {
    path: PathBuf,
    armed: bool,
}

impl LocalSourceLink {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
    pub(crate) fn remove(&self) {
        if let Err(error) = std::fs::remove_file(&self.path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %self.path.display(), %error, "remove canonical local spool link failed");
            }
        }
    }
}
impl Drop for LocalSourceLink {
    fn drop(&mut self) {
        if self.armed {
            self.remove();
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
impl LocalSourceRoots {
    /// Tests of request-time boundaries deliberately bypass startup admission.
    fn unchecked(roots: &[PathBuf]) -> Self {
        Self {
            roots: roots
                .iter()
                .map(|root| {
                    let handle = open_directory(root).unwrap();
                    Root {
                        configured: root.clone(),
                        canonical: std::fs::read_link(proc_fd(&handle)).unwrap(),
                        handle,
                    }
                })
                .collect(),
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn local_source_t7_refuses_a_file_on_another_device() {
        use std::os::unix::fs::MetadataExt;
        let spool = tempfile::tempdir().unwrap();
        let root = match tempfile::Builder::new()
            .prefix("swr2ip-t7-")
            .tempdir_in("/dev/shm")
        {
            Ok(root) => root,
            Err(error) => {
                println!("SKIP T7 /dev/shm: cannot create test directory: {error}");
                return;
            }
        };
        if std::fs::metadata(root.path()).unwrap().dev()
            == std::fs::metadata(spool.path()).unwrap().dev()
        {
            println!("SKIP T7 /dev/shm: on the spool's device");
            return;
        }
        let path = root.path().join("object");
        let bytes = b"device-boundary";
        if let Err(error) = std::fs::write(&path, bytes) {
            println!("SKIP T7 /dev/shm: cannot create test file: {error}");
            return;
        }
        let before = std::fs::metadata(&path).unwrap();
        let roots = LocalSourceRoots::unchecked(&[root.path().to_path_buf()]);
        let error = roots
            .link_source(path.to_str().unwrap(), bytes.len() as u64, spool.path())
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            error.message(),
            format!(
                "local_source_path {} is not on the spool filesystem of {}",
                path.display(),
                spool.path().display()
            )
        );
        println!("T7 {:?}: {}", error.code(), error.message());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(
            (after.dev(), after.ino(), after.nlink()),
            (before.dev(), before.ino(), before.nlink())
        );
        assert_eq!(std::fs::read_dir(spool.path()).unwrap().count(), 0);
    }

    /// T9 isolates RESOLVE_NO_XDEV from the later device check.
    #[test]
    fn local_source_t9_refuses_a_mount_below_the_held_root() {
        let temp = match tempfile::Builder::new()
            .prefix("swr2ip-t9-")
            .tempdir_in("/dev/shm")
        {
            Ok(temp) => temp,
            Err(error) => {
                println!("SKIP T9 /dev/shm: cannot create test directory: {error}");
                return;
            }
        };
        let root = open_directory(Path::new("/dev")).unwrap();
        let child = open_directory(temp.path()).unwrap();
        if mount_id(&root).unwrap() == mount_id(&child).unwrap() {
            println!("SKIP T9 /dev/shm: not a separate mount");
            return;
        }
        let path = temp.path().join("object");
        if let Err(error) = std::fs::write(&path, b"mount-boundary") {
            println!("SKIP T9 /dev/shm: cannot create test file: {error}");
            return;
        }
        let roots = LocalSourceRoots::unchecked(&[PathBuf::from("/dev")]);
        let error = open_beneath(&roots.roots[0], path.to_str().unwrap()).unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            error.message(),
            format!(
                "cannot open local_source_path {} beneath /dev without following links: {}",
                path.display(),
                std::io::Error::from_raw_os_error(libc::EXDEV)
            )
        );
        println!("T9 {:?}: {}", error.code(), error.message());
    }

    #[test]
    fn local_source_mount_comparison_requires_both_device_and_mount() {
        assert!(same_mount((7, Some(11)), (7, Some(11))));
        assert!(!same_mount((7, Some(11)), (7, Some(12))));
        assert!(!same_mount((7, None), (7, Some(11))));
        assert!(!same_mount((7, None), (7, None)));
        assert!(!same_mount((8, Some(11)), (7, Some(11))));
    }
}
