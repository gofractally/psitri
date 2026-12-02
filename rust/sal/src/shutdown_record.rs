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
}
