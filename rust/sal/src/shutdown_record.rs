//! `sal/shutdown_record.hpp`: whether the last read-write owner closed the store.
//!
//! The record is the 128-byte text file `shutdown`. A read-only open needs
//! `state=clean`: with anything else the control blocks may not describe the
//! objects, and only a read-write open (recovery) can repair that.

use std::fs;
use std::path::Path;

pub const FILENAME: &str = "shutdown";
const MAGIC: &str = "sal-shutdown-record-v1\n";
const RECORD_SIZE: usize = 128;

/// `sal::shutdown_state`. `process_stopped` and `system_stopped` are told apart
/// in C++ by the boot session; a reader refuses both, so they are one here.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShutdownState {
    Clean,
    /// `state=open`, or no usable record.
    NotClean,
}

/// `shutdown_record::read`.
pub fn read(dir: &Path) -> ShutdownState {
    let Ok(bytes) = fs::read(dir.join(FILENAME)) else {
        return ShutdownState::NotClean;
    };
    if bytes.len() < RECORD_SIZE {
        return ShutdownState::NotClean;
    }
    let Ok(text) = std::str::from_utf8(&bytes[..RECORD_SIZE]) else {
        return ShutdownState::NotClean;
    };
    if !text.starts_with(MAGIC) {
        return ShutdownState::NotClean;
    }
    match field(text, "state=") {
        Some("clean") => ShutdownState::Clean,
        _ => ShutdownState::NotClean,
    }
}

/// `sal::shutdown_state`, in full: what the record says about how the store's
/// last read-write owner left it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PriorShutdown {
    /// `state=clean`.
    Clean,
    /// `state=open`, written during this boot of the machine: the process
    /// stopped, the operating system went on (and with it the page cache: what
    /// the process had written to its mappings is what the files hold).
    ProcessStopped,
    /// `state=open` from another boot, or no usable record: the machine stopped.
    /// Only what was flushed can be trusted.
    SystemStopped,
}

/// `shutdown_record::read`, telling the two unclean cases apart.
pub fn read_state(dir: &Path) -> PriorShutdown {
    let Ok(bytes) = fs::read(dir.join(FILENAME)) else {
        return PriorShutdown::SystemStopped;
    };
    if bytes.len() < RECORD_SIZE {
        return PriorShutdown::SystemStopped;
    }
    let Ok(text) = std::str::from_utf8(&bytes[..RECORD_SIZE]) else {
        return PriorShutdown::SystemStopped;
    };
    if !text.starts_with(MAGIC) {
        return PriorShutdown::SystemStopped;
    }
    let state = field(text, "state=");
    if state == Some("clean") {
        return PriorShutdown::Clean;
    }
    let boot = boot_session();
    if state == Some("open") && !boot.is_empty() && field(text, "boot=") == Some(boot.as_str()) {
        return PriorShutdown::ProcessStopped;
    }
    PriorShutdown::SystemStopped
}

/// `shutdown_record::boot_session`: what tells one boot of the machine from the
/// next (a record that says "open" from this boot is a process that stopped; from
/// another boot, the system stopped).
pub fn boot_session() -> String {
    #[cfg(target_os = "macos")]
    {
        let mut buffer = [0u8; 64];
        let mut size = buffer.len() - 1;
        // SAFETY: sysctlbyname with a buffer of `size` bytes and a NUL-terminated name.
        let r = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                buffer.as_mut_ptr() as *mut _,
                &mut size,
                core::ptr::null_mut(),
                0,
            )
        };
        if r != 0 {
            return String::new();
        }
        trim(&buffer[..size.min(buffer.len())])
    }
    #[cfg(target_os = "linux")]
    {
        fs::read("/proc/sys/kernel/random/boot_id")
            .map(|b| trim(b.split(|&c| c == b'\n').next().unwrap_or(&[])))
            .unwrap_or_default()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        String::new()
    }
}
fn trim(value: &[u8]) -> String {
    let mut end = value.len();
    while end > 0 && matches!(value[end - 1], b'\n' | b' ' | 0) {
        end -= 1;
    }
    if end > 64 {
        return String::new();
    }
    String::from_utf8_lossy(&value[..end]).into_owned()
}

/// `shutdown_record::write`: the 128-byte record, written in place and flushed
/// (file, and directory when the file is new) when `durable`.
fn write(dir: &Path, state: &str, durable: bool, full: bool) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut record = String::from(MAGIC);
    record.push_str("state=");
    record.push_str(state);
    record.push_str("\nboot=");
    record.push_str(&boot_session());
    record.push('\n');
    while record.len() < RECORD_SIZE {
        record.push('\n');
    }
    let path = dir.join(FILENAME);
    let created = !path.exists();
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    file.write_all_at(&record.as_bytes()[..RECORD_SIZE], 0)?;
    if durable {
        crate::mapping::fsync_file(&file, &path, full).map_err(std::io::Error::other)?;
        if created {
            let d = fs::File::open(dir)?;
            crate::mapping::fsync_file(&d, dir, full).map_err(std::io::Error::other)?;
        }
    }
    Ok(())
}
/// `shutdown_record::mark_open`: from here on, a stop without the matching clean
/// record is detected by the next open.
pub fn mark_open(dir: &Path, sync: crate::config::SyncType) -> crate::Result<()> {
    use crate::config::SyncType;
    write(dir, "open", sync >= SyncType::Fsync, sync == SyncType::Full)
        .map_err(|e| crate::Error::io(&dir.join(FILENAME), e))
}
/// `shutdown_record::mark_clean`: written once the allocator has flushed and
/// closed every file.
pub fn mark_clean(dir: &Path, sync: crate::config::SyncType) -> crate::Result<()> {
    use crate::config::SyncType;
    write(
        dir,
        "clean",
        sync >= SyncType::Fsync,
        sync == SyncType::Full,
    )
    .map_err(|e| crate::Error::io(&dir.join(FILENAME), e))
}

fn field<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let begin = text.find(name)? + name.len();
    let rest = &text[begin..];
    Some(&rest[..rest.find('\n').unwrap_or(rest.len())])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn field_parsing() {
        let mut rec = String::from(MAGIC);
        rec.push_str("state=clean\nboot=abc\n");
        while rec.len() < RECORD_SIZE {
            rec.push('\n');
        }
        assert_eq!(field(&rec, "state="), Some("clean"));
        assert_eq!(field(&rec, "boot="), Some("abc"));
        assert_eq!(field(&rec, "nope="), None);
    }

    /// A record cut short, and every record that is the beginning of one
    /// write over the rest of the record before it: the store reads as
    /// closed only where the line that says so is whole.
    #[test]
    fn a_torn_record_does_not_read_as_clean() {
        use crate::config::SyncType;
        let dir = std::env::temp_dir().join(format!("sal-shutdown-torn-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILENAME);
        mark_open(&dir, SyncType::None).unwrap();
        let open = fs::read(&path).unwrap();
        assert_eq!(read(&dir), ShutdownState::NotClean);
        mark_clean(&dir, SyncType::None).unwrap();
        let clean = fs::read(&path).unwrap();
        assert_eq!(read(&dir), ShutdownState::Clean);
        assert_eq!((open.len(), clean.len()), (RECORD_SIZE, RECORD_SIZE));
        // what `read` and `read_state` make of a record, which must agree
        let reads = |bytes: &[u8], what: &str| {
            fs::write(&path, bytes).unwrap();
            let state = read(&dir);
            assert_eq!(
                state == ShutdownState::Clean,
                read_state(&dir) == PriorShutdown::Clean,
                "{what}"
            );
            state
        };

        // Cut short: the file was made and the write did not finish.
        for len in 0..RECORD_SIZE {
            let what = format!("the first {len} bytes of a clean record");
            assert_eq!(
                reads(&clean[..len], &what),
                ShutdownState::NotClean,
                "{what}"
            );
        }
        // Not a record at all.
        assert_eq!(reads(&[0u8; RECORD_SIZE], "zeros"), ShutdownState::NotClean);
        assert_eq!(
            reads(&[0xffu8; RECORD_SIZE], "ones"),
            ShutdownState::NotClean
        );

        // The close's write, stopped after `k` bytes, over the record of the
        // open. The clean record is written when everything else has been
        // flushed and closed, so one whose line is whole says what is true.
        let line_end = MAGIC.len() + "state=clean\n".len();
        for k in 0..=RECORD_SIZE {
            let mut torn = clean[..k].to_vec();
            torn.extend_from_slice(&open[k..]);
            let what = format!("{k} bytes of the clean record over the open one");
            let expected = if k >= line_end {
                ShutdownState::Clean
            } else {
                ShutdownState::NotClean
            };
            assert_eq!(reads(&torn, &what), expected, "{what}");
        }
        // The open's write, stopped after `k` bytes, over the record of the
        // last close. Until its first byte that differs is written the old
        // record stands, and the writer that is opening has changed nothing
        // yet; from that byte on the store is not clean.
        let same = MAGIC.len() + "state=".len();
        assert_eq!(open[..same], clean[..same]);
        assert_ne!(open[same], clean[same]);
        for k in 0..=RECORD_SIZE {
            let mut torn = open[..k].to_vec();
            torn.extend_from_slice(&clean[k..]);
            let what = format!("{k} bytes of the open record over the clean one");
            let expected = if k <= same {
                ShutdownState::Clean
            } else {
                ShutdownState::NotClean
            };
            assert_eq!(reads(&torn, &what), expected, "{what}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
