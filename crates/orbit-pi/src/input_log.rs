//! A small on-disk log of Windows input problems (issue #280).
//!
//! GPUI reports a failed IME or clipboard call through the `log` facade, and
//! with no logger installed those reports vanish. This one keeps warnings from
//! the Windows platform crate, plus the `orbit_input` target (IME attach and
//! detach, a paste refused mid-composition), in `~/.orbit-pi/input.log`.
//!
//! Call sites must never pass text the user typed or pasted. Nothing here
//! leaves the machine. Lines are written on their own thread, because they are
//! logged from inside a frame.

#![cfg_attr(not(windows), allow(dead_code))]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, SyncSender};

use log::{Level, LevelFilter, Log, Metadata, Record};

/// Past this size the log moves to `input.log.old`, replacing the last one.
const MAX_BYTES: u64 = 256 * 1024;

/// Lines waiting for the writer; more than this are dropped, never waited on.
const QUEUE: usize = 256;

/// The target for Orbit's own input events, here and in the vendored platform.
const TARGET: &str = "orbit_input";

const PLATFORM_CRATE: &str = "gpui_platform_windows";

/// Whether a record belongs in the log. GPUI's `log_err` leaves the target
/// empty for a vendored crate, so the source file decides there.
fn wanted(target: &str, file: Option<&str>, level: Level) -> bool {
    if target == TARGET {
        return level <= Level::Info;
    }
    level <= Level::Warn
        && (target.starts_with(PLATFORM_CRATE)
            || (target.is_empty() && file.is_some_and(|file| file.contains(PLATFORM_CRATE))))
}

struct Writer {
    path: PathBuf,
    file: File,
    size: u64,
    max: u64,
    last: String,
}

impl Writer {
    fn open(path: &Path, max: u64) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            path: path.to_owned(),
            size: file.metadata()?.len(),
            file,
            max,
            last: String::new(),
        })
    }

    /// Append one line. A repeat of the line before it is skipped, so an error
    /// raised every frame cannot push out what led up to it.
    fn write(&mut self, time: &str, message: &str) -> io::Result<()> {
        if message == self.last {
            return Ok(());
        }
        if self.size >= self.max {
            // Windows cannot replace a file that is open without delete
            // sharing; Rust opens files with it, so the rename is allowed.
            fs::rename(&self.path, self.path.with_extension("log.old"))?;
            *self = Self::open(&self.path, self.max)?;
        }
        let line = format!("{time} {message}\n");
        self.file.write_all(line.as_bytes())?;
        self.size += line.len() as u64;
        self.last = message.to_owned();
        Ok(())
    }
}

struct InputLog {
    lines: SyncSender<(String, String)>,
}

impl Log for InputLog {
    fn enabled(&self, metadata: &Metadata) -> bool {
        wanted(metadata.target(), None, metadata.level())
    }

    fn log(&self, record: &Record) {
        if !wanted(record.target(), record.file(), record.level()) {
            return;
        }
        let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let message = format!("{} {}", record.level(), record.args());
        let _ = self.lines.try_send((time.to_string(), message));
    }

    fn flush(&self) {}
}

/// Start logging. Call once, before GPUI starts. Orbit runs the same without
/// the log, so a file that cannot be opened is not an error.
pub fn install() {
    let path = crate::platform::home_dir()
        .join(".orbit-pi")
        .join("input.log");
    let (lines, queued) = sync_channel::<(String, String)>(QUEUE);
    let spawned = std::thread::Builder::new()
        .name("input-log".into())
        .spawn(move || {
            let Ok(mut writer) = Writer::open(&path, MAX_BYTES) else {
                return;
            };
            for (time, message) in queued {
                if writer.write(&time, &message).is_err() {
                    return;
                }
            }
        });
    if spawned.is_ok() && log::set_boxed_logger(Box::new(InputLog { lines })).is_ok() {
        log::set_max_level(LevelFilter::Info);
        log::info!(target: TARGET, "Orbit {} started", env!("CARGO_PKG_VERSION"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_input_events_and_platform_warnings_only() {
        assert!(wanted(TARGET, None, Level::Info));
        assert!(!wanted(TARGET, None, Level::Debug));
        assert!(wanted(
            "gpui_platform_windows::clipboard",
            None,
            Level::Error
        ));
        assert!(!wanted("gpui_platform_windows::events", None, Level::Info));
        // What `log_err` sends from the vendored crate.
        let file = Some(r"vendor\gpui_platform_windows\src\events.rs");
        assert!(wanted("", file, Level::Error));
        assert!(!wanted("", Some("src/other.rs"), Level::Error));
        assert!(!wanted("reqwest::connect", None, Level::Error));
    }

    #[test]
    fn skips_repeats_and_keeps_one_older_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("input.log");
        let mut writer = Writer::open(&path, 20).unwrap();
        writer.write("t1", "WARN first").unwrap();
        writer.write("t2", "WARN first").unwrap();
        writer.write("t3", "WARN second").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "t1 WARN first\nt3 WARN second\n"
        );

        writer.write("t4", "WARN third").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "t4 WARN third\n");
        assert_eq!(
            fs::read_to_string(path.with_extension("log.old")).unwrap(),
            "t1 WARN first\nt3 WARN second\n"
        );

        // A restart appends.
        drop(writer);
        let mut writer = Writer::open(&path, 200).unwrap();
        writer.write("t5", "INFO started").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "t4 WARN third\nt5 INFO started\n"
        );
    }
}
