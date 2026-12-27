use super::*;

#[cfg(test)]
pub(super) fn history_schema_lock_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    std::path::PathBuf::from(name)
}

#[cfg(test)]
pub(super) fn history_kind_lock_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".schema.lock");
    std::path::PathBuf::from(name)
}

#[cfg(test)]
pub(super) fn history_admission_lock_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".admission.lock");
    std::path::PathBuf::from(name)
}

pub(super) fn history_attempt_lock_dir(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".attempt-locks");
    std::path::PathBuf::from(name)
}

pub(super) fn ensure_history_write_supported(
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }
}

pub(super) fn bootstrap_selected_platform_history(
    path: &std::path::Path,
) -> Result<PlatformHistoryBootstrap, bridge_core::workflow_history::LedgerError> {
    ensure_history_write_supported()?;
    // This complete read-only validation is deliberately before the first
    // namespace mutation. An absent database and parent return None.
    prevalidate_tagged_history_path(path, Some(HistoryAllocationKind::Platform), true).map_err(
        |error| {
            if error.reason == bridge_core::workflow_history::LedgerUnavailableReason::Permission
                && error.sqlite_primary_code.is_none()
                && error.sqlite_extended_code.is_none()
            {
                bridge_core::workflow_history::LedgerError::new(
                    bridge_core::workflow_history::LedgerUnavailableReason::ReadOnlyParent,
                )
            } else {
                error
            }
        },
    )?;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        bootstrap_platform_history_root(path)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = path;
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn platform_bootstrap_error(
    error: &std::io::Error,
    namespace_error: bool,
) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    if error.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(error.raw_os_error(), Some(libc::EPERM | libc::EROFS))
    {
        LedgerError::new(R::ReadOnlyParent)
    } else if namespace_error
        && matches!(
            error.raw_os_error(),
            Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
        )
    {
        LedgerError::new(R::Open)
    } else {
        LedgerError::new(R::Io)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn platform_directory_identity(
    directory: &std::fs::File,
) -> Result<(u64, u64, u32), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    use std::os::unix::fs::MetadataExt as _;

    let metadata = directory
        .metadata()
        .map_err(|error| platform_bootstrap_error(&error, false))?;
    if !metadata.is_dir() {
        return Err(LedgerError::new(R::Open));
    }
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(LedgerError::new(R::ReadOnlyParent));
    }
    Ok((metadata.dev(), metadata.ino(), metadata.mode() & 0o777))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn open_platform_directory(
    path: &std::path::Path,
) -> Result<std::fs::File, bridge_core::workflow_history::LedgerError> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    options
        .open(path)
        .map_err(|error| platform_bootstrap_error(&error, true))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(clippy::unnecessary_cast)]
pub(super) fn platform_suffix_observation(
    directory: &std::fs::File,
    name: &std::ffi::CStr,
) -> Result<PlatformSuffixObservation, bridge_core::workflow_history::LedgerError> {
    use std::os::fd::AsRawFd as _;

    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    let result = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        return Err(platform_bootstrap_error(
            &std::io::Error::last_os_error(),
            true,
        ));
    }
    let stat = unsafe { stat.assume_init() };
    Ok((
        stat.st_dev as u64,
        stat.st_ino as u64,
        stat.st_uid as u32,
        stat.st_mode as u32 & libc::S_IFMT as u32,
        stat.st_mode as u32 & 0o777,
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn platform_suffix_entry(
    directory: &std::fs::File,
    name: &std::ffi::CStr,
) -> Result<(u64, u64, u32, u32), bridge_core::workflow_history::LedgerError> {
    let (device, inode, uid, file_type, mode) = platform_suffix_observation(directory, name)?;
    if file_type != PLATFORM_DIRECTORY_FILE_TYPE {
        return Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ));
    }
    if uid != unsafe { libc::geteuid() } {
        return Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::ReadOnlyParent,
        ));
    }
    Ok((device, inode, uid, mode))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(clippy::unnecessary_cast)]
pub(super) fn platform_retained_suffix_observation(
    directory: &std::fs::File,
) -> Result<PlatformSuffixObservation, bridge_core::workflow_history::LedgerError> {
    use std::os::unix::fs::MetadataExt as _;

    let metadata = directory
        .metadata()
        .map_err(|error| platform_bootstrap_error(&error, false))?;
    Ok((
        metadata.dev(),
        metadata.ino(),
        metadata.uid(),
        metadata.mode() & libc::S_IFMT as u32,
        metadata.mode() & 0o777,
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn platform_handoff_observation_matches(
    observation: PlatformSuffixObservation,
    expected_identity: (u64, u64),
    require_exact_0700: bool,
) -> bool {
    let (device, inode, uid, file_type, mode) = observation;
    file_type == PLATFORM_DIRECTORY_FILE_TYPE
        && uid == unsafe { libc::geteuid() }
        && (device, inode) == expected_identity
        && (!require_exact_0700 || mode == 0o700)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn platform_handoff_retained_directory_observation(
    directory: &std::fs::File,
    expected_identity: (u64, u64),
    require_exact_0700: bool,
) -> Result<PlatformSuffixObservation, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let observation = platform_retained_suffix_observation(directory)?;
    if !platform_handoff_observation_matches(observation, expected_identity, require_exact_0700) {
        return Err(LedgerError::new(R::Open));
    }
    Ok(observation)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn platform_handoff_child_observation_error(
    child_error: bridge_core::workflow_history::LedgerError,
    current_observation: Result<
        PlatformSuffixObservation,
        bridge_core::workflow_history::LedgerError,
    >,
    current_identity: (u64, u64),
    current_requires_exact_0700: bool,
) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    match current_observation {
        Ok(observation)
            if platform_handoff_observation_matches(
                observation,
                current_identity,
                current_requires_exact_0700,
            ) =>
        {
            child_error
        }
        Ok(_) => LedgerError::new(R::Open),
        Err(error) => error,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn platform_handoff_child_observation(
    directory: &std::fs::File,
    name: &std::ffi::CStr,
    current_identity: (u64, u64),
    current_requires_exact_0700: bool,
    child_identity: (u64, u64),
    child_requires_exact_0700: bool,
) -> Result<PlatformSuffixObservation, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    match platform_suffix_observation(directory, name) {
        Ok(observation)
            if platform_handoff_observation_matches(
                observation,
                child_identity,
                child_requires_exact_0700,
            ) =>
        {
            Ok(observation)
        }
        Ok(_) => Err(LedgerError::new(R::Open)),
        Err(error) => Err(platform_handoff_child_observation_error(
            error,
            platform_retained_suffix_observation(directory),
            current_identity,
            current_requires_exact_0700,
        )),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn platform_handoff_open_error(
    error: &std::io::Error,
    observation: Result<PlatformSuffixObservation, bridge_core::workflow_history::LedgerError>,
    expected_identity: (u64, u64),
    require_exact_0700: bool,
) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    match observation {
        Ok(observation)
            if platform_handoff_observation_matches(
                observation,
                expected_identity,
                require_exact_0700,
            ) =>
        {
            platform_bootstrap_error(error, true)
        }
        Ok(_) => LedgerError::new(R::Open),
        Err(error) => error,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn platform_handoff_reopen_directory(
    path: &std::path::Path,
    retained_directory: &std::fs::File,
    expected_identity: (u64, u64),
    require_exact_0700: bool,
) -> Result<GuardedDirectory, bridge_core::workflow_history::LedgerError> {
    match open_platform_directory(path) {
        Ok(file) => {
            let (device, inode, _, _, _) = platform_handoff_retained_directory_observation(
                &file,
                expected_identity,
                require_exact_0700,
            )?;
            Ok(GuardedDirectory {
                file,
                device,
                inode,
            })
        }
        Err(error) => {
            platform_handoff_retained_directory_observation(
                retained_directory,
                expected_identity,
                require_exact_0700,
            )?;
            Err(error)
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn guarded_platform_directory(
    file: std::fs::File,
) -> Result<GuardedDirectory, bridge_core::workflow_history::LedgerError> {
    let (device, inode, _) = platform_directory_identity(&file)?;
    Ok(GuardedDirectory {
        file,
        device,
        inode,
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn bootstrap_existing_platform_root(
    selected_root: &std::path::Path,
    canonical_anchor: std::path::PathBuf,
    directory: std::fs::File,
) -> Result<PlatformHistoryBootstrap, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    use std::os::unix::fs::MetadataExt as _;

    let anchor = guarded_platform_directory(directory)?;
    let selected = std::fs::symlink_metadata(selected_root)
        .map_err(|error| platform_bootstrap_error(&error, true))?;
    if !selected.file_type().is_dir() {
        return Err(LedgerError::new(R::Open));
    }
    if selected.uid() != unsafe { libc::geteuid() } {
        return Err(LedgerError::new(R::ReadOnlyParent));
    }
    if (selected.dev(), selected.ino()) != (anchor.device, anchor.inode) {
        return Err(LedgerError::new(R::Open));
    }
    Ok(PlatformHistoryBootstrap {
        expected_root: canonical_anchor.clone(),
        canonical_anchor,
        anchor,
        suffix: Vec::new(),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn bootstrap_platform_history_root(
    path: &std::path::Path,
) -> Result<PlatformHistoryBootstrap, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;

    let database_name = path
        .file_name()
        .filter(|name| *name == std::ffi::OsStr::new("workflow-history.sqlite"))
        .ok_or_else(|| LedgerError::new(R::Open))?;
    if database_name.as_bytes().contains(&0) {
        return Err(LedgerError::new(R::Open));
    }
    let state_root = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| LedgerError::new(R::Open))?;
    if state_root
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(LedgerError::new(R::Open));
    }

    match std::fs::symlink_metadata(state_root) {
        Ok(metadata) => {
            if !metadata.file_type().is_dir() {
                return Err(LedgerError::new(R::Open));
            }
            if metadata.uid() != unsafe { libc::geteuid() } {
                return Err(LedgerError::new(R::ReadOnlyParent));
            }
            let canonical = std::fs::canonicalize(state_root)
                .map_err(|error| platform_bootstrap_error(&error, true))?;
            let directory = open_platform_directory(&canonical)?;
            return bootstrap_existing_platform_root(state_root, canonical, directory);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(platform_bootstrap_error(&error, true)),
    }

    let mut anchor = state_root.to_path_buf();
    let mut suffix = Vec::new();
    loop {
        match std::fs::symlink_metadata(&anchor) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let component = match anchor.components().next_back() {
                    Some(std::path::Component::Normal(component)) => component.to_os_string(),
                    _ => return Err(LedgerError::new(R::Open)),
                };
                std::ffi::CString::new(component.as_bytes())
                    .map_err(|_| LedgerError::new(R::Open))?;
                suffix.push(component);
                anchor = anchor
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .to_path_buf();
            }
            Err(error) => return Err(platform_bootstrap_error(&error, true)),
        }
    }

    let canonical_anchor =
        std::fs::canonicalize(&anchor).map_err(|error| platform_bootstrap_error(&error, true))?;
    let anchor_directory = guarded_platform_directory(open_platform_directory(&canonical_anchor)?)?;
    let mut directory = anchor_directory
        .file
        .try_clone()
        .map_err(|error| platform_bootstrap_error(&error, false))?;
    let mut expected_root = canonical_anchor.clone();
    let mut guarded_suffix = Vec::with_capacity(suffix.len());

    for component in suffix.iter().rev() {
        #[cfg(test)]
        let index = guarded_suffix.len();
        expected_root.push(component);
        let name =
            std::ffi::CString::new(component.as_bytes()).map_err(|_| LedgerError::new(R::Open))?;
        #[cfg(test)]
        platform_bootstrap_pause(state_root, PlatformBootstrapPausePoint::BeforeMkdir(index));
        #[cfg(test)]
        if platform_bootstrap_failpoint(PlatformBootstrapFailpoint::UnexpectedIo) {
            return Err(LedgerError::new(R::Io));
        }
        #[cfg(test)]
        if platform_bootstrap_failpoint(PlatformBootstrapFailpoint::HostileEexist) {
            let target = c".";
            let result =
                unsafe { libc::symlinkat(target.as_ptr(), directory.as_raw_fd(), name.as_ptr()) };
            if result != 0 {
                return Err(platform_bootstrap_error(
                    &std::io::Error::last_os_error(),
                    false,
                ));
            }
        }
        let created = loop {
            let result = unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o700) };
            if result == 0 {
                break true;
            }
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                break false;
            }
            return Err(platform_bootstrap_error(&error, true));
        };
        #[cfg(test)]
        platform_bootstrap_record_mkdir(state_root, created);
        #[cfg(test)]
        if created {
            platform_bootstrap_pause(state_root, PlatformBootstrapPausePoint::AfterMkdir(index));
        }

        let (entry_device, entry_inode, _, entry_mode) = platform_suffix_entry(&directory, &name)?;
        if created && entry_mode != 0o700 {
            // Owner-bit-masking umasks can leave only the empty entry observed from
            // this mkdirat success. That is residue accounting, not attribution:
            // a same-euid writer may already have substituted this pathname.
            return if entry_mode & !0o700 == 0 {
                Err(LedgerError::new(R::ReadOnlyParent))
            } else {
                Err(LedgerError::new(R::Open))
            };
        }
        #[cfg(test)]
        if platform_bootstrap_failpoint(PlatformBootstrapFailpoint::IdentityMismatch) {
            let raced_away = c".a2a-bridge-bootstrap-raced-away";
            if unsafe {
                libc::renameat(
                    directory.as_raw_fd(),
                    name.as_ptr(),
                    directory.as_raw_fd(),
                    raced_away.as_ptr(),
                )
            } != 0
                || unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o700) } != 0
            {
                return Err(platform_bootstrap_error(
                    &std::io::Error::last_os_error(),
                    false,
                ));
            }
        }
        let descriptor = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if descriptor < 0 {
            return Err(platform_bootstrap_error(
                &std::io::Error::last_os_error(),
                true,
            ));
        }
        let next = guarded_platform_directory(unsafe { std::fs::File::from_raw_fd(descriptor) })?;
        let (_, _, next_mode) = platform_directory_identity(&next.file)?;
        let (live_device, live_inode, _, live_mode) = platform_suffix_entry(&directory, &name)?;
        if (next.device, next.inode) != (entry_device, entry_inode)
            || (live_device, live_inode) != (entry_device, entry_inode)
            || (created && (next_mode != 0o700 || live_mode != 0o700))
        {
            return Err(LedgerError::new(R::Open));
        }
        directory = next
            .file
            .try_clone()
            .map_err(|error| platform_bootstrap_error(&error, false))?;
        guarded_suffix.push(GuardedSuffix {
            name: component.clone(),
            c_name: name,
            directory: next,
            require_exact_0700: created,
        });
    }

    // mkdirat success is not an inode capability. A same-euid writer can swap in
    // another already-valid owned 0700 directory before the first observation;
    // Linux/macOS primitives used here cannot distinguish that live directory.
    // The guard therefore never mutates or cleans up a suffix inode based on
    // alleged creation provenance.
    Ok(PlatformHistoryBootstrap {
        canonical_anchor,
        expected_root,
        anchor: anchor_directory,
        suffix: guarded_suffix,
    })
}

pub(super) fn canonical_history_write_path(
    path: &std::path::Path,
) -> Result<std::path::PathBuf, bridge_core::workflow_history::LedgerError> {
    canonical_history_write_path_with_namespace_guard(path, false)
}

pub(super) fn canonical_history_write_path_with_namespace_guard(
    path: &std::path::Path,
    namespace_guarded: bool,
) -> Result<std::path::PathBuf, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let file_name = path
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| LedgerError::new(R::Open))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let canonical_parent = std::fs::canonicalize(parent).map_err(|error| {
        if namespace_guarded {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                platform_bootstrap_error(&error, true)
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                LedgerError::new(R::Open)
            }
        } else if error.kind() == std::io::ErrorKind::NotFound {
            LedgerError::new(R::ReadOnlyParent)
        } else {
            history_io_error_with_permission(&error, R::Open, R::ReadOnlyParent)
        }
    })?;
    let canonical = canonical_parent.join(file_name);
    preflight_history_path(&canonical)?;
    Ok(canonical)
}

pub(super) fn canonical_history_path(
    path: &std::path::Path,
) -> Result<std::path::PathBuf, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let file_name = path
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| LedgerError::new(R::Open))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let canonical_parent = std::fs::canonicalize(parent)
        .map_err(|error| history_io_error_with_permission(&error, R::Open, R::ReadOnlyParent))?;
    let canonical = canonical_parent.join(file_name);
    preflight_history_path(&canonical)?;
    Ok(canonical)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn history_parent_permission_error(
    error: &std::io::Error,
    fallback: bridge_core::workflow_history::LedgerUnavailableReason,
) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    if error.kind() == std::io::ErrorKind::PermissionDenied
        || error.raw_os_error() == Some(libc::EROFS)
    {
        LedgerError::new(R::ReadOnlyParent)
    } else {
        LedgerError::new(fallback)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn history_parent_open_error(
    error: &std::io::Error,
) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    if error.kind() == std::io::ErrorKind::PermissionDenied
        || error.raw_os_error() == Some(libc::EROFS)
    {
        LedgerError::new(R::ReadOnlyParent)
    } else if matches!(
        error.raw_os_error(),
        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
    ) {
        LedgerError::new(R::Open)
    } else {
        LedgerError::new(R::Io)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn history_child_name(
    database_name: &std::ffi::OsStr,
    suffix: &str,
) -> Result<std::ffi::CString, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    use std::os::unix::ffi::OsStrExt as _;

    let mut name = database_name.to_os_string();
    name.push(suffix);
    let bytes = name.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.contains(&b'/') {
        return Err(LedgerError::new(R::Open));
    }
    std::ffi::CString::new(bytes).map_err(|_| LedgerError::new(R::Open))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn history_file_identity(
    file: &std::fs::File,
    require_zero: bool,
    require_mode: Option<u32>,
    require_linked: bool,
) -> Result<(u64, u64), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    use std::os::unix::fs::MetadataExt as _;

    let metadata = file
        .metadata()
        .map_err(|error| history_parent_permission_error(&error, R::Io))?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || (require_linked && metadata.nlink() != 1)
        || (!require_linked && metadata.nlink() != 0)
        || (require_zero && metadata.len() != 0)
        || require_mode.is_some_and(|mode| metadata.mode() & 0o777 != mode)
    {
        return Err(LedgerError::new(R::Open));
    }
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn history_entry_identity(
    directory: &std::fs::File,
    name: &std::ffi::CStr,
    require_directory: bool,
    missing: bridge_core::workflow_history::LedgerUnavailableReason,
) -> Result<(u64, u64, u64, u32), bridge_core::workflow_history::LedgerError> {
    history_entry_identity_if_present(directory, name, require_directory)?
        .ok_or_else(|| bridge_core::workflow_history::LedgerError::new(missing))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(clippy::unnecessary_cast)]
pub(super) fn history_entry_identity_if_present(
    directory: &std::fs::File,
    name: &std::ffi::CStr,
    require_directory: bool,
) -> Result<Option<(u64, u64, u64, u32)>, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    use std::os::fd::AsRawFd as _;

    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    let result = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(history_parent_permission_error(&error, R::Io));
    }
    let stat = unsafe { stat.assume_init() };
    let file_type = stat.st_mode & libc::S_IFMT;
    let expected = if require_directory {
        libc::S_IFDIR
    } else {
        libc::S_IFREG
    };
    if file_type != expected || stat.st_uid != unsafe { libc::geteuid() } {
        return Err(LedgerError::new(R::Open));
    }
    Ok(Some((
        stat.st_dev as u64,
        stat.st_ino as u64,
        stat.st_nlink as u64,
        stat.st_mode as u32 & 0o777,
    )))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn history_random_bytes() -> Result<[u8; 32], bridge_core::workflow_history::LedgerError>
{
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    #[cfg(test)]
    {
        let injected = HISTORY_PARENT_PROOF_TEST_HOOKS.with(|slot| {
            let mut hooks = slot.borrow_mut();
            if hooks.failpoint == Some(HistoryParentProofFailpoint::Random) {
                hooks.failpoint = None;
                return Err(LedgerError::new(R::Io));
            }
            Ok(hooks.random_names.pop_front())
        })?;
        if let Some(bytes) = injected {
            return Ok(bytes);
        }
    }

    let mut bytes = [0_u8; 32];
    #[cfg(target_os = "linux")]
    {
        let mut offset = 0;
        while offset < bytes.len() {
            let result = unsafe {
                libc::getrandom(bytes[offset..].as_mut_ptr().cast(), bytes.len() - offset, 0)
            };
            if result < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(LedgerError::new(R::Io));
            }
            if result == 0 {
                return Err(LedgerError::new(R::Io));
            }
            offset += result as usize;
        }
    }
    #[cfg(target_os = "macos")]
    loop {
        let result = unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) };
        if result == 0 {
            break;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(LedgerError::new(R::Io));
        }
    }
    Ok(bytes)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
// Ordinary returned errors explicitly run the identity-checked cleanup path,
// with Drop making one backstop attempt. SIGKILL, persistent kernel failure, or
// a concurrently mutated trusted-parent namespace can still leave the empty
// owner-only proof entry; this guard does not close that residual race.
pub(super) struct HistoryProofCleanup<'a> {
    pub(super) directory: &'a std::fs::File,
    pub(super) file: std::fs::File,
    pub(super) name: std::ffi::CString,
    pub(super) linked: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl HistoryProofCleanup<'_> {
    pub(super) fn cleanup(&mut self) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::fd::AsRawFd as _;

        if !self.linked {
            return Ok(());
        }
        if unsafe { libc::fchmod(self.file.as_raw_fd(), 0o600) } != 0 {
            return Err(history_parent_permission_error(
                &std::io::Error::last_os_error(),
                R::Io,
            ));
        }
        let fd_identity = history_file_identity(&self.file, true, Some(0o600), true)?;
        let (entry_device, entry_inode, links, mode) =
            history_entry_identity(self.directory, &self.name, false, R::Io)?;
        if links != 1 || mode != 0o600 || fd_identity != (entry_device, entry_inode) {
            return Err(LedgerError::new(R::Open));
        }
        #[cfg(test)]
        if history_parent_proof_failpoint(HistoryParentProofFailpoint::BeforeUnlink) {
            return Err(LedgerError::new(R::Io));
        }
        let result = unsafe { libc::unlinkat(self.directory.as_raw_fd(), self.name.as_ptr(), 0) };
        if result != 0 {
            return Err(history_parent_permission_error(
                &std::io::Error::last_os_error(),
                R::Io,
            ));
        }
        self.linked = false;
        history_file_identity(&self.file, true, Some(0o600), false)?;
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for HistoryProofCleanup<'_> {
    fn drop(&mut self) {
        if self.linked {
            let _ = self.cleanup();
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl PlatformHistoryBootstrap {
    pub(super) fn final_directory(&self) -> &GuardedDirectory {
        self.suffix
            .last()
            .map(|suffix| &suffix.directory)
            .unwrap_or(&self.anchor)
    }

    pub(super) fn revalidate_for_handoff(
        &self,
        parent: &HistoryParent,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::fd::{AsRawFd as _, FromRawFd as _};

        if parent.canonical_parent != self.expected_root {
            return Err(LedgerError::new(R::Open));
        }

        platform_handoff_retained_directory_observation(
            &self.anchor.file,
            (self.anchor.device, self.anchor.inode),
            false,
        )?;
        let reopened_anchor = platform_handoff_reopen_directory(
            &self.canonical_anchor,
            &self.anchor.file,
            (self.anchor.device, self.anchor.inode),
            false,
        )?;

        let mut walked_root = self.canonical_anchor.clone();
        let mut current = reopened_anchor.file;
        let mut current_identity = (self.anchor.device, self.anchor.inode);
        let mut current_requires_exact_0700 = false;
        for suffix in &self.suffix {
            walked_root.push(&suffix.name);
            #[cfg(test)]
            let index = self
                .suffix
                .iter()
                .position(|candidate| std::ptr::eq(candidate, suffix))
                .expect("the handoff suffix comes from the retained suffix list");
            #[cfg(test)]
            platform_bootstrap_pause(
                &self.expected_root,
                PlatformBootstrapPausePoint::BeforeHandoffParentCheck(index),
            );
            platform_handoff_retained_directory_observation(
                &current,
                current_identity,
                current_requires_exact_0700,
            )?;
            #[cfg(test)]
            platform_bootstrap_pause(
                &self.expected_root,
                PlatformBootstrapPausePoint::BeforeHandoffChildLookup(index),
            );
            let (entry_device, entry_inode, _, _, entry_mode) = platform_handoff_child_observation(
                &current,
                &suffix.c_name,
                current_identity,
                current_requires_exact_0700,
                (suffix.directory.device, suffix.directory.inode),
                suffix.require_exact_0700,
            )?;
            platform_handoff_retained_directory_observation(
                &suffix.directory.file,
                (suffix.directory.device, suffix.directory.inode),
                suffix.require_exact_0700,
            )?;
            let descriptor = unsafe {
                libc::openat(
                    current.as_raw_fd(),
                    suffix.c_name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if descriptor < 0 {
                let open_error = std::io::Error::last_os_error();
                return Err(platform_handoff_open_error(
                    &open_error,
                    platform_handoff_child_observation(
                        &current,
                        &suffix.c_name,
                        current_identity,
                        current_requires_exact_0700,
                        (suffix.directory.device, suffix.directory.inode),
                        suffix.require_exact_0700,
                    ),
                    (suffix.directory.device, suffix.directory.inode),
                    suffix.require_exact_0700,
                ));
            }
            let next_file = unsafe { std::fs::File::from_raw_fd(descriptor) };
            let (next_device, next_inode, _, _, next_mode) =
                platform_handoff_retained_directory_observation(
                    &next_file,
                    (suffix.directory.device, suffix.directory.inode),
                    suffix.require_exact_0700,
                )?;
            let next = GuardedDirectory {
                file: next_file,
                device: next_device,
                inode: next_inode,
            };
            #[cfg(test)]
            platform_bootstrap_pause(
                &self.expected_root,
                PlatformBootstrapPausePoint::AfterHandoffChildOpen(index),
            );
            let (live_device, live_inode, _, _, live_mode) = platform_handoff_child_observation(
                &current,
                &suffix.c_name,
                current_identity,
                current_requires_exact_0700,
                (suffix.directory.device, suffix.directory.inode),
                suffix.require_exact_0700,
            )?;
            let (retained_device, retained_inode, retained_uid, retained_type, retained_mode) =
                platform_handoff_retained_directory_observation(
                    &suffix.directory.file,
                    (suffix.directory.device, suffix.directory.inode),
                    suffix.require_exact_0700,
                )?;
            if (entry_device, entry_inode) != (suffix.directory.device, suffix.directory.inode)
                || (next.device, next.inode) != (suffix.directory.device, suffix.directory.inode)
                || (live_device, live_inode) != (suffix.directory.device, suffix.directory.inode)
                || retained_type != PLATFORM_DIRECTORY_FILE_TYPE
                || retained_uid != unsafe { libc::geteuid() }
                || (retained_device, retained_inode)
                    != (suffix.directory.device, suffix.directory.inode)
                || (suffix.require_exact_0700
                    && (entry_mode != 0o700
                        || next_mode != 0o700
                        || live_mode != 0o700
                        || retained_mode != 0o700))
            {
                return Err(LedgerError::new(R::Open));
            }
            current = next.file;
            current_identity = (suffix.directory.device, suffix.directory.inode);
            current_requires_exact_0700 = suffix.require_exact_0700;
        }
        if walked_root != self.expected_root {
            return Err(LedgerError::new(R::Open));
        }

        let final_directory = self.final_directory();
        let final_requires_exact_0700 = self
            .suffix
            .last()
            .is_some_and(|suffix| suffix.require_exact_0700);
        let (final_device, final_inode, _, _, _) = platform_handoff_retained_directory_observation(
            &current,
            (final_directory.device, final_directory.inode),
            final_requires_exact_0700,
        )?;
        if (final_device, final_inode) != (final_directory.device, final_directory.inode)
            || (parent.device, parent.inode) != (final_directory.device, final_directory.inode)
        {
            return Err(LedgerError::new(R::Open));
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl HistoryParent {
    pub(super) fn open(
        path: &std::path::Path,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

        let canonical_parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| LedgerError::new(R::Open))?
            .to_path_buf();
        let database_name = path
            .file_name()
            .filter(|name| !name.is_empty() && !name.as_bytes().contains(&b'/'))
            .ok_or_else(|| LedgerError::new(R::Open))?
            .to_os_string();
        let mut options = std::fs::OpenOptions::new();
        options
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let directory = options
            .open(&canonical_parent)
            .map_err(|error| history_parent_open_error(&error))?;
        let metadata = directory
            .metadata()
            .map_err(|error| history_parent_permission_error(&error, R::Io))?;
        if !metadata.is_dir() {
            return Err(LedgerError::new(R::Open));
        }
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(LedgerError::new(R::ReadOnlyParent));
        }
        Ok(Self {
            directory,
            canonical_parent,
            database_name,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    pub(super) fn prove(
        path: &std::path::Path,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Self::prove_with_bootstrap(path, None)
    }

    pub(super) fn prove_with_bootstrap(
        path: &std::path::Path,
        bootstrap: Option<PlatformHistoryBootstrap>,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::fmt::Write as _;
        use std::os::fd::{AsRawFd as _, FromRawFd as _};

        let parent = Self::open(path)?;
        if let Some(bootstrap) = bootstrap.as_ref() {
            #[cfg(test)]
            platform_bootstrap_pause(
                &bootstrap.expected_root,
                PlatformBootstrapPausePoint::BeforeHandoff,
            );
            bootstrap.revalidate_for_handoff(&parent)?;
        }
        for _ in 0..HISTORY_PARENT_PROOF_ATTEMPTS {
            let random = history_random_bytes()?;
            let mut encoded = String::with_capacity(64);
            for byte in random {
                write!(&mut encoded, "{byte:02x}").map_err(|_| LedgerError::new(R::Io))?;
            }
            let name = std::ffi::CString::new(format!("{HISTORY_PARENT_PROOF_PREFIX}{encoded}"))
                .map_err(|_| LedgerError::new(R::Open))?;
            let descriptor = unsafe {
                libc::openat(
                    parent.directory.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDWR
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if descriptor < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    continue;
                }
                return Err(history_parent_permission_error(&error, R::Io));
            }
            let file = unsafe { std::fs::File::from_raw_fd(descriptor) };
            let mut cleanup = HistoryProofCleanup {
                directory: &parent.directory,
                file,
                name,
                linked: true,
            };
            let validation = (|| {
                if unsafe { libc::fchmod(cleanup.file.as_raw_fd(), 0o600) } != 0 {
                    return Err(history_parent_permission_error(
                        &std::io::Error::last_os_error(),
                        R::Io,
                    ));
                }
                let fd_identity = history_file_identity(&cleanup.file, true, Some(0o600), true)?;
                let (entry_device, entry_inode, links, mode) =
                    history_entry_identity(&parent.directory, &cleanup.name, false, R::Io)?;
                if links != 1 || mode != 0o600 || fd_identity != (entry_device, entry_inode) {
                    return Err(LedgerError::new(R::Open));
                }
                #[cfg(test)]
                if history_parent_proof_failpoint(HistoryParentProofFailpoint::AfterValidatedCreate)
                {
                    return Err(LedgerError::new(R::Io));
                }
                Ok(())
            })();
            if let Err(error) = validation {
                let cleanup_result = cleanup.cleanup();
                return Err(cleanup_result.err().unwrap_or(error));
            }
            cleanup.cleanup()?;
            drop(cleanup);
            parent.revalidate()?;
            return Ok(parent);
        }
        Err(LedgerError::new(R::Collision))
    }

    pub(super) fn revalidate(&self) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

        let mut options = std::fs::OpenOptions::new();
        options
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let reopened = options
            .open(&self.canonical_parent)
            .map_err(|error| history_parent_open_error(&error))?;
        let metadata = reopened
            .metadata()
            .map_err(|error| history_parent_permission_error(&error, R::Io))?;
        if !metadata.is_dir() || metadata.dev() != self.device || metadata.ino() != self.inode {
            return Err(LedgerError::new(R::Open));
        }
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(LedgerError::new(R::ReadOnlyParent));
        }
        Ok(())
    }

    pub(super) fn open_file(
        &self,
        suffix: &str,
        create: bool,
        fallback: bridge_core::workflow_history::LedgerUnavailableReason,
        permission: bridge_core::workflow_history::LedgerUnavailableReason,
    ) -> Result<std::fs::File, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::fd::{AsRawFd as _, FromRawFd as _};

        let name = history_child_name(&self.database_name, suffix)?;
        #[cfg(test)]
        use std::os::unix::ffi::OsStrExt as _;
        #[cfg(test)]
        let test_path = self
            .canonical_parent
            .join(std::ffi::OsStr::from_bytes(name.to_bytes()));
        let mut state = HistoryFileOpenState::Existing;
        #[cfg(test)]
        let mut reopening = false;
        #[cfg(test)]
        let mut paused_after_actual_existing_not_found = false;
        let descriptor = 'open: {
            for _ordinal in 1..=HISTORY_FILE_OPEN_ATTEMPTS {
                #[cfg(test)]
                match state {
                    HistoryFileOpenState::Existing if reopening => history_file_open_pause(
                        &test_path,
                        HistoryFileOpenPausePoint::BeforeExistingReopen,
                    )?,
                    HistoryFileOpenState::ExclusiveCreate => history_file_open_pause(
                        &test_path,
                        HistoryFileOpenPausePoint::BeforeExclusiveCreate,
                    )?,
                    HistoryFileOpenState::Existing => {}
                }

                #[cfg(test)]
                let injected = history_file_open_injected_errno(&test_path, state);
                #[cfg(not(test))]
                let injected: Option<i32> = None;
                let (descriptor, error, _actual_syscall) = if let Some(errno) = injected {
                    (-1, Some(std::io::Error::from_raw_os_error(errno)), false)
                } else {
                    let flags = match state {
                        HistoryFileOpenState::Existing => {
                            libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC
                        }
                        HistoryFileOpenState::ExclusiveCreate => {
                            libc::O_RDWR
                                | libc::O_CREAT
                                | libc::O_EXCL
                                | libc::O_NOFOLLOW
                                | libc::O_CLOEXEC
                        }
                    };
                    let descriptor = unsafe {
                        libc::openat(self.directory.as_raw_fd(), name.as_ptr(), flags, 0o600)
                    };
                    let error = (descriptor < 0).then(std::io::Error::last_os_error);
                    (descriptor, error, true)
                };
                #[cfg(test)]
                history_file_open_record(
                    &test_path,
                    HistoryFileOpenObservation {
                        state,
                        ordinal: _ordinal,
                        actual_syscall: _actual_syscall,
                        outcome: error.as_ref().map_or(
                            HistoryFileOpenObservedOutcome::Opened,
                            |error| {
                                HistoryFileOpenObservedOutcome::Errno(
                                    error.raw_os_error().unwrap_or(libc::EIO),
                                )
                            },
                        ),
                    },
                );
                if descriptor >= 0 {
                    break 'open descriptor;
                }
                let error = error.expect("a failed open must retain its OS error");
                match state {
                    HistoryFileOpenState::Existing => {
                        if error.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        if error.kind() == std::io::ErrorKind::NotFound {
                            #[cfg(test)]
                            if _actual_syscall && !paused_after_actual_existing_not_found {
                                paused_after_actual_existing_not_found = true;
                                history_file_open_pause(
                                    &test_path,
                                    HistoryFileOpenPausePoint::AfterInitialExistingNotFound,
                                )?;
                            }
                            if !create {
                                return Err(history_io_error_with_permission(
                                    &error, fallback, permission,
                                ));
                            }
                            state = HistoryFileOpenState::ExclusiveCreate;
                            #[cfg(test)]
                            {
                                reopening = false;
                            }
                            continue;
                        }
                        return Err(history_io_error_with_permission(
                            &error, fallback, permission,
                        ));
                    }
                    HistoryFileOpenState::ExclusiveCreate => {
                        if error.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound
                        ) {
                            state = HistoryFileOpenState::Existing;
                            #[cfg(test)]
                            {
                                reopening = true;
                            }
                            continue;
                        }
                        return Err(history_parent_permission_error(&error, fallback));
                    }
                }
            }
            return Err(LedgerError::new(fallback));
        };
        let file = unsafe { std::fs::File::from_raw_fd(descriptor) };
        #[cfg(test)]
        history_file_open_pause(&test_path, HistoryFileOpenPausePoint::BeforeFdValidation)?;
        let fd_identity = history_file_identity(&file, false, None, true)?;
        #[cfg(test)]
        history_file_open_pause(&test_path, HistoryFileOpenPausePoint::AfterFdValidation)?;
        let (entry_device, entry_inode, links, _) =
            history_entry_identity(&self.directory, &name, false, R::Open)?;
        if links != 1 || fd_identity != (entry_device, entry_inode) {
            return Err(LedgerError::new(R::Open));
        }
        Ok(file)
    }

    pub(super) fn open_directory(
        &self,
        suffix: &str,
    ) -> Result<HistoryDirectory, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::fd::{AsRawFd as _, FromRawFd as _};
        use std::os::unix::fs::MetadataExt as _;

        let name = history_child_name(&self.database_name, suffix)?;
        let created = unsafe { libc::mkdirat(self.directory.as_raw_fd(), name.as_ptr(), 0o700) };
        if created != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(history_parent_permission_error(&error, R::Io));
            }
        }
        let descriptor = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if descriptor < 0 {
            return Err(history_parent_permission_error(
                &std::io::Error::last_os_error(),
                R::Open,
            ));
        }
        let directory = unsafe { std::fs::File::from_raw_fd(descriptor) };
        let metadata = directory
            .metadata()
            .map_err(|error| history_parent_permission_error(&error, R::Io))?;
        let (entry_device, entry_inode, _, _) =
            history_entry_identity(&self.directory, &name, true, R::Io)?;
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || (metadata.dev(), metadata.ino()) != (entry_device, entry_inode)
        {
            return Err(LedgerError::new(R::Open));
        }
        if unsafe { libc::fchmod(directory.as_raw_fd(), 0o700) } != 0 {
            return Err(history_parent_permission_error(
                &std::io::Error::last_os_error(),
                R::Io,
            ));
        }
        let current = directory
            .metadata()
            .map_err(|error| history_parent_permission_error(&error, R::Io))?;
        let (current_device, current_inode, _, mode) =
            history_entry_identity(&self.directory, &name, true, R::Io)?;
        if !current.is_dir()
            || current.uid() != unsafe { libc::geteuid() }
            || current.mode() & 0o777 != 0o700
            || mode != 0o700
            || (current.dev(), current.ino()) != (current_device, current_inode)
            || (current_device, current_inode) != (entry_device, entry_inode)
        {
            return Err(LedgerError::new(R::Open));
        }
        Ok(HistoryDirectory {
            directory,
            device: entry_device,
            inode: entry_inode,
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl HistoryDirectory {
    pub(super) fn revalidate(&self) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::unix::fs::MetadataExt as _;

        let metadata = self
            .directory
            .metadata()
            .map_err(|error| history_parent_permission_error(&error, R::Io))?;
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o777 != 0o700
            || metadata.dev() != self.device
            || metadata.ino() != self.inode
        {
            return Err(LedgerError::new(R::Open));
        }
        Ok(())
    }

    pub(super) fn lock_name(
        id: &bridge_core::ids::AttemptId,
    ) -> Result<std::ffi::CString, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        let value = format!("{}.lock", id.as_str());
        if value.as_bytes().contains(&b'/') {
            return Err(LedgerError::new(R::Open));
        }
        std::ffi::CString::new(value).map_err(|_| LedgerError::new(R::Open))
    }

    pub(super) fn open_lock(
        &self,
        id: &bridge_core::ids::AttemptId,
        create: bool,
    ) -> Result<Option<std::fs::File>, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::fd::{AsRawFd as _, FromRawFd as _};

        self.revalidate()?;
        let name = Self::lock_name(id)?;
        let mut descriptor = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if descriptor < 0 {
            let first = std::io::Error::last_os_error();
            if first.kind() != std::io::ErrorKind::NotFound {
                return Err(history_io_error_with_permission(
                    &first,
                    R::Io,
                    R::ReadOnlyLock,
                ));
            }
            if !create {
                return Ok(None);
            }
            descriptor = unsafe {
                libc::openat(
                    self.directory.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if descriptor < 0 {
                return Err(history_parent_permission_error(
                    &std::io::Error::last_os_error(),
                    R::Io,
                ));
            }
        }
        let file = unsafe { std::fs::File::from_raw_fd(descriptor) };
        let fd_identity = history_file_identity(&file, false, None, true)?;
        let (entry_device, entry_inode, links, _) =
            history_entry_identity(&self.directory, &name, false, R::Io)?;
        if links != 1 || fd_identity != (entry_device, entry_inode) {
            return Err(LedgerError::new(R::Open));
        }
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(history_io_error_with_permission(
                &std::io::Error::last_os_error(),
                R::Io,
                R::ReadOnlyLock,
            ));
        }
        let fd_identity = history_file_identity(&file, false, Some(0o600), true)?;
        let (current_device, current_inode, links, mode) =
            history_entry_identity(&self.directory, &name, false, R::Io)?;
        if links != 1
            || mode != 0o600
            || fd_identity != (current_device, current_inode)
            || (current_device, current_inode) != (entry_device, entry_inode)
        {
            return Err(LedgerError::new(R::Open));
        }
        Ok(Some(file))
    }

    pub(super) fn unlink_exact(
        &self,
        id: &bridge_core::ids::AttemptId,
        file: &std::fs::File,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::fd::AsRawFd as _;

        self.revalidate()?;
        let name = Self::lock_name(id)?;
        let fd_identity = history_file_identity(file, false, Some(0o600), true)?;
        let (entry_device, entry_inode, links, mode) =
            history_entry_identity(&self.directory, &name, false, R::Io)?;
        if links != 1 || mode != 0o600 || fd_identity != (entry_device, entry_inode) {
            return Err(LedgerError::new(R::Open));
        }
        let result = unsafe { libc::unlinkat(self.directory.as_raw_fd(), name.as_ptr(), 0) };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            return Err(history_io_error_with_permission(
                &error,
                R::Io,
                R::ReadOnlyParent,
            ));
        }
        history_file_identity(file, false, Some(0o600), false)?;
        #[cfg(test)]
        HISTORY_ATTEMPT_ZERO_LINK_PROOFS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    pub(super) fn unlink_stale(
        &self,
        id: &bridge_core::ids::AttemptId,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use fs2::FileExt as _;

        let Some(file) = self.open_lock(id, false)? else {
            return Ok(());
        };
        match file.try_lock_exclusive() {
            Ok(()) => self.unlink_exact(id, &file),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                Err(LedgerError::new(R::Locked))
            }
            Err(error) => Err(history_lock_error(&error)),
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl HistoryDirectory {
    pub(super) fn open_lock(
        &self,
        _id: &bridge_core::ids::AttemptId,
        _create: bool,
    ) -> Result<Option<std::fs::File>, bridge_core::workflow_history::LedgerError> {
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }

    pub(super) fn unlink_exact(
        &self,
        _id: &bridge_core::ids::AttemptId,
        _file: &std::fs::File,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }

    pub(super) fn unlink_stale(
        &self,
        _id: &bridge_core::ids::AttemptId,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl HistoryParent {
    pub(super) fn open(
        path: &std::path::Path,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Self::prove(path)
    }
    pub(super) fn prove(
        _path: &std::path::Path,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }

    pub(super) fn prove_with_bootstrap(
        _path: &std::path::Path,
        _bootstrap: Option<PlatformHistoryBootstrap>,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Self::prove(_path)
    }

    pub(super) fn open_file(
        &self,
        _suffix: &str,
        _create: bool,
        _fallback: bridge_core::workflow_history::LedgerUnavailableReason,
        _permission: bridge_core::workflow_history::LedgerUnavailableReason,
    ) -> Result<std::fs::File, bridge_core::workflow_history::LedgerError> {
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }

    pub(super) fn open_directory(
        &self,
        _suffix: &str,
    ) -> Result<HistoryDirectory, bridge_core::workflow_history::LedgerError> {
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }
}

pub(super) fn preflight_history_path(
    path: &std::path::Path,
) -> Result<bool, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    fn regular_single_link(
        path: &std::path::Path,
        require_effective_owner: bool,
    ) -> Result<bool, LedgerError> {
        #[cfg(not(unix))]
        let _ = require_effective_owner;
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => {
                if !metadata.file_type().is_file() {
                    return Err(LedgerError::new(R::Open));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if metadata.nlink() != 1
                        || (require_effective_owner && metadata.uid() != unsafe { libc::geteuid() })
                    {
                        return Err(LedgerError::new(R::Open));
                    }
                }
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(history_io_error_with_permission(
                &error,
                R::Open,
                R::Permission,
            )),
        }
    }

    // The canonical parent is the trust boundary: these no-follow probes reject
    // existing aliases, but cannot pin SQLite-managed sidecars against a
    // concurrently hostile writer that can replace entries in that directory.
    let database_exists = regular_single_link(path, false)?;
    for (suffix, require_effective_owner) in [
        ("-wal", true),
        ("-shm", true),
        ("-journal", false),
        (".lock", false),
        (".schema.lock", false),
        (".admission.lock", false),
    ] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        regular_single_link(std::path::Path::new(&sidecar), require_effective_owner)?;
    }
    let attempt_locks = history_attempt_lock_dir(path);
    match std::fs::symlink_metadata(&attempt_locks) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return Err(LedgerError::new(R::Open)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(history_io_error_with_permission(
                &error,
                R::Open,
                R::Permission,
            ));
        }
    }
    Ok(database_exists)
}

#[cfg(all(test, unix))]
pub(super) fn open_history_owned_file(
    path: &std::path::Path,
    fallback: bridge_core::workflow_history::LedgerUnavailableReason,
    permission: bridge_core::workflow_history::LedgerUnavailableReason,
) -> Result<std::fs::File, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(path)
        .map_err(|error| history_io_error_with_permission(&error, fallback, permission))?;
    let metadata = file
        .metadata()
        .map_err(|error| history_io_error_with_permission(&error, fallback, permission))?;
    if !metadata.is_file() {
        return Err(LedgerError::new(R::Open));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(LedgerError::new(R::Open));
        }
    }
    Ok(file)
}

pub(super) fn history_io_error_with_permission(
    error: &std::io::Error,
    fallback: bridge_core::workflow_history::LedgerUnavailableReason,
    permission: bridge_core::workflow_history::LedgerUnavailableReason,
) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    #[cfg(unix)]
    let permission_denied = error.kind() == std::io::ErrorKind::PermissionDenied
        || error.raw_os_error() == Some(libc::EROFS);
    #[cfg(not(unix))]
    let permission_denied = error.kind() == std::io::ErrorKind::PermissionDenied;
    let reason = match error.kind() {
        _ if permission_denied => permission,
        std::io::ErrorKind::WouldBlock => R::Locked,
        _ => fallback,
    };
    LedgerError::new(reason)
}

pub(super) fn history_lock_error(
    error: &std::io::Error,
) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    let reason = match error.kind() {
        std::io::ErrorKind::WouldBlock => R::Locked,
        std::io::ErrorKind::Unsupported => R::AdvisoryLockUnsupported,
        std::io::ErrorKind::PermissionDenied => R::ReadOnlyLock,
        _ => R::AdvisoryLockIo,
    };
    LedgerError::new(reason)
}

#[cfg(unix)]
pub(super) fn set_history_file_permissions(
    file: &std::fs::File,
    mode: u32,
    permission: bridge_core::workflow_history::LedgerUnavailableReason,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::PermissionsExt;

    file.set_permissions(std::fs::Permissions::from_mode(mode))
        .map_err(|error| history_io_error_with_permission(&error, R::Io, permission))
}

#[cfg(unix)]
pub(super) fn set_history_permissions(
    path: &std::path::Path,
    mode: u32,
    permission: bridge_core::workflow_history::LedgerUnavailableReason,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|error| history_io_error_with_permission(&error, R::Io, permission))
}

#[cfg(unix)]
pub(super) fn set_history_sidecar_permissions(
    path: &std::path::Path,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let sidecar = std::path::PathBuf::from(sidecar);
        if sidecar.exists() {
            set_history_permissions(&sidecar, 0o600, R::ReadOnlyDatabase)?;
        }
    }
    Ok(())
}
