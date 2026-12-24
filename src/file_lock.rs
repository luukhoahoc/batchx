use std::fs::{File, Metadata};
use std::io;
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

#[cfg(unix)]
pub fn open(path: &Path) -> io::Result<File> {
    use rustix::fs::{open, Mode, OFlags};
    Ok(open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?
    .into())
}

#[cfg(unix)]
pub fn info(_: &File, meta: &Metadata) -> io::Result<((u64, u64), bool)> {
    Ok(((meta.dev(), meta.ino()), meta.nlink() > 1))
}

#[cfg(unix)]
pub fn exclusive(file: &File) -> io::Result<()> {
    use rustix::fs::{flock, FlockOperation};
    Ok(flock(file, FlockOperation::NonBlockingLockExclusive)?)
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, LockFileEx, BY_HANDLE_FILE_INFORMATION,
        FILE_FLAG_OPEN_REPARSE_POINT, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::{OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0};

    pub fn open(path: &Path) -> io::Result<File> {
        let file = File::options()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a regular file",
            ));
        }
        Ok(file)
    }

    pub fn info(file: &File, _: &Metadata) -> io::Result<((u64, u64), bool)> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the handle stays owned by `file`; `info` is a live, writable output buffer.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        Ok((
            (u64::from(info.dwVolumeSerialNumber), index),
            info.nNumberOfLinks > 1,
        ))
    }

    pub fn exclusive(file: &File) -> io::Result<()> {
        // A byte at 2^62 is beyond the contents of any file batchx can load. Windows byte
        // locks are mandatory, so never lock the bytes that probe and verify need to read.
        let mut from = OVERLAPPED {
            Anonymous: OVERLAPPED_0 {
                Anonymous: OVERLAPPED_0_0 {
                    Offset: 0,
                    OffsetHigh: 1 << 30,
                },
            },
            ..Default::default()
        };
        // SAFETY: the handle stays alive for this synchronous call; `from` is a live buffer.
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle(),
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &mut from,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
            Err(io::Error::new(io::ErrorKind::WouldBlock, error))
        } else {
            Err(error)
        }
    }

    fn open_delete(path: &Path) -> io::Result<File> {
        use windows_sys::Win32::Storage::FileSystem::DELETE;
        File::options()
            .access_mode(DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    }

    pub fn remove(path: &Path) -> io::Result<()> {
        use windows_sys::Win32::Storage::FileSystem::{
            FileDispositionInfoEx, SetFileInformationByHandle, FILE_DISPOSITION_FLAG_DELETE,
            FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX,
        };
        let handle = open_delete(path)?;
        let info = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
        };
        // SAFETY: the handle and correctly sized, initialized info stay alive for the call.
        let ok = unsafe {
            SetFileInformationByHandle(
                handle.as_raw_handle(),
                FileDispositionInfoEx,
                (&info as *const FILE_DISPOSITION_INFO_EX).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn publish(tmp: tempfile::NamedTempFile, target: &Path, replace: bool) -> io::Result<File> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FileRenameInfoEx, SetFileInformationByHandle, FILE_RENAME_INFO, FILE_RENAME_INFO_0,
        };
        // Windows' default rename cannot replace a file while other handles to it are open.
        // FileRenameInfoEx's POSIX flag keeps our old inode lock alive through replacement.
        const REPLACE_IF_EXISTS: u32 = 0x1;
        const POSIX_SEMANTICS: u32 = 0x2;
        let handle = open_delete(tmp.path())?;
        let name: Vec<u16> = target.as_os_str().encode_wide().collect();
        let len = u32::try_from(name.len().saturating_mul(2)).map_err(io::Error::other)?;
        let offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
        let size = offset
            .saturating_add(len as usize)
            .saturating_add(2)
            .max(std::mem::size_of::<FILE_RENAME_INFO>());
        let mut buffer = vec![0u64; size.div_ceil(8)];
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // SAFETY: buffer is aligned and large enough for the struct and the variable-length UTF-16 tail.
        let ok = unsafe {
            info.write(FILE_RENAME_INFO {
                Anonymous: FILE_RENAME_INFO_0 {
                    Flags: if replace {
                        REPLACE_IF_EXISTS | POSIX_SEMANTICS
                    } else {
                        0
                    },
                },
                RootDirectory: std::ptr::null_mut(),
                FileNameLength: len,
                FileName: [0],
            });
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                buffer.as_mut_ptr().cast::<u8>().add(offset).cast(),
                name.len(),
            );
            SetFileInformationByHandle(
                handle.as_raw_handle(),
                FileRenameInfoEx,
                info.cast(),
                u32::try_from(size).map_err(io::Error::other)?,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(tmp.into_file())
    }
}

#[cfg(windows)]
pub use windows::{exclusive, info, open, publish, remove};

/// Renames `tmp` over `target` and returns the handle that carries its lock. The caller holds it
/// through `verify`, and Linux refuses to execute a file that any descriptor holds open for writing
/// (`ETXTBSY`), so the lock moves to a read-only descriptor and the writable one closes here.
#[cfg(unix)]
pub fn publish(tmp: tempfile::NamedTempFile, target: &Path, replace: bool) -> io::Result<File> {
    let reader = lock_read_only(&tmp)?;
    let writer = if replace {
        tmp.persist(target)
    } else {
        tmp.persist_noclobber(target)
    }
    .map_err(|e| e.error)?;
    Ok(reader.unwrap_or(writer))
}

/// `None` leaves the lock on the writable handle: the file mode denies reading, or the filesystem
/// wants write access for an exclusive lock (NFS). `tmp` still has its private name, so the moment
/// between the two locks is not visible to another apply on the target.
#[cfg(unix)]
fn lock_read_only(tmp: &tempfile::NamedTempFile) -> io::Result<Option<File>> {
    use rustix::fs::{flock, FlockOperation};
    let Ok(reader) = open(tmp.path()) else {
        return Ok(None);
    };
    flock(tmp.as_file(), FlockOperation::Unlock)?;
    if exclusive(&reader).is_ok() {
        return Ok(Some(reader));
    }
    exclusive(tmp.as_file())?;
    Ok(None)
}

#[cfg(unix)]
pub fn remove(path: &Path) -> io::Result<()> {
    std::fs::remove_file(path)
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn publish_keeps_the_lock_whether_or_not_the_file_is_readable() {
        let d = tempfile::tempdir().unwrap();
        for (name, mode) in [("readable", 0o600), ("write_only", 0o200)] {
            let tmp = tempfile::Builder::new().tempfile_in(d.path()).unwrap();
            tmp.as_file()
                .set_permissions(Permissions::from_mode(mode))
                .unwrap();
            super::exclusive(tmp.as_file()).unwrap();
            let target = d.path().join(name);
            let held = super::publish(tmp, &target, false).unwrap();
            std::fs::set_permissions(&target, Permissions::from_mode(0o600)).unwrap();
            let other = super::open(&target).unwrap();
            assert!(
                super::exclusive(&other).is_err(),
                "{name}: the lock was lost"
            );
            drop(held);
            assert!(super::exclusive(&other).is_ok(), "{name}");
        }
    }
}
