pub mod error_logger;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use std::io::Write;
use std::path::{Path, PathBuf};

use log::LevelFilter;

use crate::config::global::LogConfig;

/// Secure file permissions: 600 (owner read/write only)
#[cfg(unix)]
const SECURE_FILE_MODE: u32 = 0o600;

/// Secure directory permissions: 700 (owner read/write/execute only)
#[cfg(unix)]
const SECURE_DIR_MODE: u32 = 0o700;

/// Size-rotated log file with numbered backups (`app.log.1`, `app.log.2`, …).
///
/// Honours `log.max_log_size_mb` and `log.max_log_files`: the file is rotated on
/// write once it would exceed the limit, keeping only the newest `max_files`
/// backups. `max_size_mb == 0` disables rotation.
struct RotatingFile {
    path: PathBuf,
    file: Option<std::fs::File>,
    size: u64,
    max_size_bytes: u64,
    max_files: u32,
}

impl RotatingFile {
    fn open(path: PathBuf, max_size_mb: u64, max_files: u32) -> std::io::Result<Self> {
        let file = Self::open_append(&path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path,
            file: Some(file),
            size,
            max_size_bytes: max_size_mb.saturating_mul(1024 * 1024),
            max_files: max_files.max(1),
        })
    }

    fn open_append(path: &Path) -> std::io::Result<std::fs::File> {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        options.mode(SECURE_FILE_MODE);
        options.open(path)
    }

    fn rotated(&self, n: u32) -> PathBuf {
        let mut name = self
            .path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        name.push(format!(".{}", n));
        self.path.with_file_name(name)
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        if let Some(file) = self.file.as_mut() {
            file.flush()?;
        }
        // Close the handle before renaming so rotation also works on platforms
        // that cannot rename open files (Windows).
        drop(self.file.take());

        for n in (1..self.max_files).rev() {
            let _ = std::fs::rename(self.rotated(n), self.rotated(n + 1));
        }
        let _ = std::fs::rename(&self.path, self.rotated(1));

        self.file = Some(Self::open_append(&self.path)?);
        self.size = 0;
        Ok(())
    }
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.max_size_bytes > 0 && self.size + buf.len() as u64 > self.max_size_bytes {
            self.rotate()?;
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| std::io::Error::other("log file handle is closed"))?;
        let written = file.write(buf)?;
        self.size += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.file.as_mut() {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

fn open_log_file(path: &str, config: &LogConfig) -> std::io::Result<RotatingFile> {
    RotatingFile::open(
        PathBuf::from(path),
        config.max_log_size_mb,
        config.max_log_files,
    )
}

/// Setup logging for ConvWatcher.
pub fn setup_logging(
    cli_level: &str,
    log_config: &LogConfig,
    daemon: bool,
    no_daemon: bool,
) -> anyhow::Result<()> {
    let log_file_path = log_config.app_log_file.as_str();

    // Ensure the configured log directory exists with owner-only permissions.
    // Do not touch an unrelated "./logs" in the working directory.
    if let Some(parent) = Path::new(log_file_path).parent() {
        let _ = std::fs::create_dir_all(parent);
        #[cfg(unix)]
        {
            let perms = std::fs::Permissions::from_mode(SECURE_DIR_MODE);
            let _ = std::fs::set_permissions(parent, perms);
        }
    }

    let level: LevelFilter = cli_level.parse().unwrap_or(LevelFilter::Info);

    let mut dispatch = fern::Dispatch::new()
        .level(level)
        .format(|out, message, record| {
            out.finish(format_args!(
                "{} [{}] {}",
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                record.level(),
                message
            ))
        });

    // `--daemon` only redirects logs to a file (it does NOT fork/detach the
    // process). `--no_daemon` forces console logging even if `--daemon` is set.
    if daemon && !no_daemon {
        match open_log_file(log_file_path, log_config) {
            Ok(file) => dispatch = dispatch.chain(Box::new(file) as Box<dyn Write + Send>),
            Err(e) => eprintln!("Warning: cannot open log file {}: {}", log_file_path, e),
        }
    } else {
        dispatch = dispatch.chain(
            fern::Dispatch::new()
                .level(level)
                .filter(|meta| meta.level() <= log::Level::Warn)
                .chain(std::io::stderr()),
        );
        dispatch = dispatch.chain(fern::Dispatch::new().level(level).chain(std::io::stdout()));
        match open_log_file(log_file_path, log_config) {
            Ok(file) => {
                dispatch = dispatch.chain(
                    fern::Dispatch::new()
                        .level(level)
                        .chain(Box::new(file) as Box<dyn Write + Send>),
                );
            }
            Err(e) => eprintln!("Warning: cannot open log file {}: {}", log_file_path, e),
        }
    }

    dispatch.apply()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cw-rotate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rotating_file_rotates_and_keeps_backups() {
        let dir = temp_dir();
        let path = dir.join("app.log");
        {
            let mut file = RotatingFile::open(path.clone(), 1, 2).unwrap();
            let chunk = vec![b'x'; 600 * 1024];
            file.write_all(&chunk).unwrap();
            file.write_all(&chunk).unwrap(); // crosses 1 MiB -> rotate
            file.write_all(b"tail").unwrap();
        }
        assert!(path.exists());
        assert!(dir.join("app.log.1").exists());
        let current = std::fs::read_to_string(&path).unwrap();
        assert!(current.ends_with("tail"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotating_file_zero_size_disables_rotation() {
        let dir = temp_dir();
        let path = dir.join("app.log");
        {
            let mut file = RotatingFile::open(path.clone(), 0, 3).unwrap();
            file.write_all(&vec![b'y'; 2 * 1024 * 1024]).unwrap();
        }
        assert!(!dir.join("app.log.1").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
