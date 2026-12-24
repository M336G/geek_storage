//! Copy-on-write file copy, replacing the abandoned `reflink` crate (v0.1.3,
//! last release in 2019) which fails to build against modern `libc` on musl:
//! `libc::ioctl` takes a typed request (`c_int` on musl, `c_ulong` on gnu)
//! while the crate passes a plain `u64` constant. See nicokoch/reflink
//! issues #4 ("Build fails against musl"), #8 ("Release a new version") and
//! #11 ("Incompatible with musl").
//!
//! On Linux/Android this uses the `FICLONE` ioctl (supported by btrfs, XFS,
//! ...), on macOS the `clonefile` syscall. Everywhere else - and as a
//! fallback whenever the filesystem does not support CoW - it falls back to
//! a regular copy, exactly like `reflink::reflink_or_copy` did.

use std::fs;
use std::io;
use std::path::Path;

/// Copies `from` to `to`, using copy-on-write when the platform and
/// filesystem support it, falling back to a regular copy otherwise.
pub fn reflink_or_copy(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if reflink(from, to).is_ok() {
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    if clonefile(from, to).is_ok() {
        return Ok(());
    }

    fs::copy(from, to).map(|_| ())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn reflink(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;

    // `_IOW(0x94, 9, int)` from the Linux kernel headers (include/uapi/linux/fs.h):
    // (1 << 30) | (sizeof(int) << 16) | (0x94 << 8) | 9 = 0x40049409.
    // The ioctl encoding is architecture independent.
    const IOCTL_FICLONE: u64 = 0x40049409;

    let src = fs::File::open(from)?;

    // create_new mimics the macOS clonefile behaviour.
    let dest = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;

    let ret = unsafe {
        // http://man7.org/linux/man-pages/man2/ioctl_ficlone.2.html
        // The `as _` cast is required: libc types the ioctl request as
        // `c_int` on musl and `c_ulong` on gnu.
        libc::ioctl(dest.as_raw_fd(), IOCTL_FICLONE as _, src.as_raw_fd())
    };

    if ret == -1 {
        let err = io::Error::last_os_error();
        // Remove the empty file that was created.
        let _ = fs::remove_file(to);
        Err(err)
    } else {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn clonefile(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    fn cstr(path: &Path) -> io::Result<CString> {
        Ok(CString::new(path.as_os_str().as_bytes())?)
    }

    const CLONE_NOOWNERCOPY: libc::c_int = 0x0002;

    extern "C" {
        // http://www.manpagez.com/man/2/clonefileat/
        // https://github.com/apple/darwin-xnu/blob/main/bsd/sys/clonefile.h
        fn clonefile(
            src: *const libc::c_char,
            dest: *const libc::c_char,
            flags: libc::c_int,
        ) -> libc::c_int;
    }

    let src = cstr(from)?;
    let dest = cstr(to)?;

    let ret = unsafe { clonefile(src.as_ptr(), dest.as_ptr(), CLONE_NOOWNERCOPY) };

    if ret == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_file_contents() {
        let dir = std::env::temp_dir().join(format!(
            "geek_storage_reflink_test_{}_{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        fs::create_dir_all(&dir).unwrap();

        let from = dir.join("from.bin");
        let to = dir.join("to.bin");
        let contents = b"hello copy on write";

        fs::write(&from, contents).unwrap();
        reflink_or_copy(&from, &to).unwrap();

        assert_eq!(fs::read(&to).unwrap(), contents);

        fs::remove_file(&from).unwrap();
        fs::remove_file(&to).unwrap();
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn fails_on_missing_source() {
        let dir = std::env::temp_dir().join(format!(
            "geek_storage_reflink_test_missing_{}_{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        fs::create_dir_all(&dir).unwrap();

        let from = dir.join("nope.bin");
        let to = dir.join("to.bin");

        assert!(reflink_or_copy(&from, &to).is_err());

        fs::remove_dir(&dir).unwrap();
    }
}