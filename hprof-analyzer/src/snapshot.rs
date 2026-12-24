//! Only private backing files may be mapped as HPROF input.
use memmap2::Mmap;
use std::fs::{File, Metadata};
use std::io::{self, Read, Seek, Write};

const CHUNK_BYTES: usize = 256 * 1024;

fn check_cancelled(cancelled: &dyn Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Loading cancelled",
        ));
    }
    Ok(())
}

// Always clone from the opened descriptor, including when the caller has
// validated a particular handle. Reopening the path could select a new file.
#[cfg(target_os = "macos")]
fn clone_snapshot(source: &File) -> io::Result<File> {
    use rustix::fs::{fclonefileat, CloneFlags};
    use std::os::unix::fs::PermissionsExt;

    // fclonefileat needs a destination name. Keep it private until unlinked.
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let parent = File::open(dir.path())?;
    fclonefileat(source, &parent, "dump", CloneFlags::empty())?;
    let copy = File::open(dir.path().join("dump"))?;
    dir.close()?;
    Ok(copy)
}

#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "sparc", target_arch = "sparc64"))
))]
fn clone_snapshot(source: &File) -> io::Result<File> {
    let copy = tempfile::tempfile()?;
    rustix::fs::ioctl_ficlone(&copy, source)?;
    Ok(copy)
}

fn copy_snapshot(source: &mut File, len: u64, cancelled: &dyn Fn() -> bool) -> io::Result<File> {
    let mut copy = tempfile::tempfile()?;
    source.rewind()?;
    let mut buffer = vec![0; CHUNK_BYTES];
    // Bound work by the initial length even if another process keeps appending.
    let mut remaining = len;
    while remaining > 0 {
        check_cancelled(cancelled)?;
        let count = remaining.min(CHUNK_BYTES as u64) as usize;
        source.read_exact(&mut buffer[..count])?;
        copy.write_all(&buffer[..count])?;
        remaining -= count as u64;
    }
    Ok(copy)
}

fn snapshot(source: &mut File, len: u64, cancelled: &dyn Fn() -> bool) -> io::Result<File> {
    #[cfg(any(
        target_os = "macos",
        all(
            target_os = "linux",
            not(any(target_arch = "sparc", target_arch = "sparc64"))
        )
    ))]
    if let Ok(copy) = clone_snapshot(source) {
        return Ok(copy);
    }
    // Cross-volume sources and filesystems without copy-on-write support.
    copy_snapshot(source, len, cancelled)
}

pub(super) fn map(
    source: &mut File,
    before: &Metadata,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<Mmap> {
    check_cancelled(cancelled)?;
    if !before.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected a regular heap dump",
        ));
    }
    let private = snapshot(source, before.len(), cancelled)?;
    check_cancelled(cancelled)?;
    let after = source.metadata()?;
    if before.len() != private.metadata()?.len()
        || before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Heap dump changed during loading",
        ));
    }

    // SAFETY: the map refers only to our private clone or anonymous copy.
    // No writable handle escapes, and changes to the source cannot affect it.
    unsafe { Mmap::map(&private) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn growing_input_is_rejected_even_when_the_original_bytes_are_available() {
        let mut source = tempfile::tempfile().unwrap();
        source.write_all(b"first chunk").unwrap();
        let before = source.metadata().unwrap();
        source.write_all(b"second chunk").unwrap();
        let error = map(&mut source, &before, &|| false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn fallback_copies_from_the_start_and_rejects_short_input() {
        let mut source = tempfile::tempfile().unwrap();
        let data = vec![0x42; CHUNK_BYTES + 1];
        source.write_all(&data).unwrap();
        let len = data.len() as u64;
        let mut copy = copy_snapshot(&mut source, len, &|| false).unwrap();
        source.set_len(0).unwrap();
        copy.rewind().unwrap();
        let mut bytes = Vec::new();
        copy.read_to_end(&mut bytes).unwrap();
        assert!(bytes == data);
        let error = copy_snapshot(&mut source, len, &|| false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn cancellation_stops_the_fallback_between_chunks() {
        let mut source = tempfile::tempfile().unwrap();
        let len = 2 * CHUNK_BYTES as u64;
        source.set_len(len).unwrap();
        let started = Cell::new(false);
        let error = copy_snapshot(&mut source, len, &|| started.replace(true)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(source.stream_position().unwrap(), CHUNK_BYTES as u64);
    }
}
