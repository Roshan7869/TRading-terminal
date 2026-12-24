use std::{
    backtrace::Backtrace,
    fs,
    io::{self, Write},
    panic::PanicHookInfo,
    path::{Path, PathBuf},
    sync::{Once, mpsc},
    thread::{self, JoinHandle},
};

const MAX_LOG_FILE_SIZE: u64 = 50 * 1024 * 1024; // 50 MB
const PREVIOUS_LOG_FILE_NAME: &str = "flowsurface-previous.log";

enum LogMessage {
    Content(Vec<u8>),
    Flush,
    Shutdown,
}

pub fn setup(is_debug: bool) -> Result<(), data::log::Error> {
    let default_level = if is_debug {
        log::Level::Debug
    } else {
        log::Level::Info
    };

    let level_filter = std::env::var("RUST_LOG")
        .ok()
        .as_deref()
        .map(str::parse::<log::Level>)
        .transpose()?
        .unwrap_or(default_level)
        .to_level_filter();

    let mut io_sink = fern::Dispatch::new().format(|out, message, record| {
        out.finish(format_args!(
            "{}:{} -- {}",
            chrono::Local::now().format("%H:%M:%S%.3f"),
            record.level(),
            message
        ));
    });

    if is_debug {
        io_sink = io_sink.chain(std::io::stdout());
    } else {
        let log_path = data::log::path()?;
        initial_rotation(&log_path)?;

        let logger: Box<dyn Write + Send> = Box::new(BackgroundLogger::new(log_path)?);

        io_sink = io_sink.chain(logger);
    }

    fern::Dispatch::new()
        .level(log::LevelFilter::Off)
        .level_for("panic", log::LevelFilter::Error)
        .level_for("iced_wgpu", log::LevelFilter::Info)
        .level_for("flowsurface_exchange", level_filter)
        .level_for("flowsurface_data", level_filter)
        .level_for("flowsurface", level_filter)
        .chain(io_sink)
        .apply()?;

    Ok(())
}

fn initial_rotation(log_path: &PathBuf) -> io::Result<()> {
    let dir = log_path.parent().unwrap_or(std::path::Path::new("."));
    let previous = dir.join(PREVIOUS_LOG_FILE_NAME);

    if let Err(e) = fs::remove_file(&previous)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(e);
    }
    if let Err(e) = fs::rename(log_path, &previous)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(e);
    }
    Ok(())
}

struct BackgroundLogger {
    sender: mpsc::Sender<LogMessage>,
    thread_handle: Option<JoinHandle<()>>,
}

impl BackgroundLogger {
    fn new(path: PathBuf) -> io::Result<Self> {
        let (sender, receiver) = mpsc::channel();

        let thread_handle = thread::Builder::new()
            .name("logger-thread".to_string())
            .spawn(move || {
                let mut logger = match Logger::new(&path, MAX_LOG_FILE_SIZE) {
                    Ok(logger) => logger,
                    Err(e) => {
                        eprintln!("Failed to initialize logger: {}", e);
                        return;
                    }
                };

                loop {
                    match receiver.recv() {
                        Ok(LogMessage::Content(data)) => {
                            if let Err(e) = logger.write_all(&data) {
                                eprintln!("Logging error: {}", e);
                            }
                        }
                        Ok(LogMessage::Flush) => {
                            if let Err(e) = logger.flush() {
                                eprintln!("Error flushing logs: {}", e);
                            }
                        }
                        Ok(LogMessage::Shutdown) | Err(_) => break,
                    }
                }
            })?;

        Ok(BackgroundLogger {
            sender,
            thread_handle: Some(thread_handle),
        })
    }
}

impl Write for BackgroundLogger {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = buf.len();
        self.sender
            .send(LogMessage::Content(buf.to_vec()))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "Logger thread disconnected"))?;
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sender
            .send(LogMessage::Flush)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "Logger thread disconnected"))?;
        Ok(())
    }
}

impl Drop for BackgroundLogger {
    fn drop(&mut self) {
        let _ = self.sender.send(LogMessage::Shutdown);
        if let Some(handle) = self.thread_handle.take()
            && let Err(err) = handle.join()
        {
            eprintln!("Background logger thread panicked: {err:?}");
        }
    }
}

struct Logger {
    path: PathBuf,
    file: Option<fs::File>,
    current_size: u64,
    max_size: u64,
}

impl Logger {
    fn new(path: &Path, max_size: u64) -> io::Result<Self> {
        let file = open_append(path)?;
        let current_size = file.metadata()?.len();

        Ok(Logger {
            path: path.to_path_buf(),
            file: Some(file),
            current_size,
            max_size,
        })
    }

    /// Moves the full file aside and starts a new one. If that fails the current
    /// file is truncated instead; if that fails too, `file` stays `None`.
    fn rotate(&mut self) {
        if let Some(file) = self.file.as_mut() {
            let _ = file.flush();
        }
        // Windows cannot rename a file while it is open.
        self.file = None;

        let previous = self.path.with_file_name(PREVIOUS_LOG_FILE_NAME);

        match fs::rename(&self.path, &previous).and_then(|()| open_append(&self.path)) {
            Ok(file) => {
                self.file = Some(file);
                self.current_size = 0;
            }
            Err(err) => {
                eprintln!("Log rotation failed, truncating current log: {err}");
                self.truncate();
            }
        }
    }

    fn truncate(&mut self) {
        // Windows refuses to truncate through an append-only handle.
        let cleared = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&self.path);
        if cleared.is_ok()
            && let Ok(file) = open_append(&self.path)
        {
            self.file = Some(file);
            self.current_size = 0;
        }
    }
}

fn open_append(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new().create(true).append(true).open(path)
}

impl Write for Logger {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let buf_len = buf.len() as u64;

        // A failed rotation leaves no handle open, so it is retried on the next write.
        if self.file.is_none()
            || (self.current_size > 0 && self.current_size + buf_len > self.max_size)
        {
            self.rotate();
        }

        let Some(file) = self.file.as_mut() else {
            eprintln!("Log message dropped, log file unavailable");
            return Ok(buf.len());
        };

        let bytes = file.write(buf)?;
        self.current_size += bytes as u64;

        Ok(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.file.as_mut() {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

pub fn install_panic_hook() {
    static PANIC_HOOK: Once = Once::new();

    PANIC_HOOK.call_once(|| {
        let previous = std::panic::take_hook();

        std::panic::set_hook(Box::new(move |panic_info| {
            let report = format_panic_report(panic_info);

            log::error!(target: "panic", "{report}");
            log::logger().flush();

            if let Err(err) = append_stderr_log_line(&report) {
                eprintln!("Failed to persist panic report: {err}");
            }

            previous(panic_info);
        }));
    });
}

pub fn report_stderr(message: &str) {
    if let Err(err) = append_stderr_log_line(message) {
        eprintln!("Failed to persist std log entry: {err}");
    }

    eprintln!("{message}");
}

fn format_panic_report(info: &PanicHookInfo<'_>) -> String {
    let current_thread = thread::current();
    let thread_name = current_thread.name().unwrap_or("unnamed");
    let location = info
        .location()
        .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
        .unwrap_or_else(|| "unknown location".to_string());

    let payload = info
        .payload()
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| info.payload().downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".to_string());

    let backtrace = Backtrace::force_capture();

    format!("panic in thread '{thread_name}' at {location}: {payload}\nBacktrace:\n{backtrace}")
}

fn append_stderr_log_line(message: &str) -> io::Result<()> {
    let log_path = data::log::path().map_err(|err| io::Error::other(err.to_string()))?;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;

    writeln!(
        file,
        "{}:FATAL -- {message}",
        chrono::Local::now().format("%H:%M:%S%.3f"),
    )?;

    file.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("flowsurface-logger-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn write_past_limit_rotates() {
        let dir = TempDir::new("rotate");
        let path = dir.0.join("flowsurface.log");
        let previous = dir.0.join(PREVIOUS_LOG_FILE_NAME);
        let mut logger = Logger::new(&path, 16).expect("open logger");

        logger.write_all(b"0123456789").expect("first write");
        logger.write_all(b"abcdefghij").expect("second write");

        assert_eq!(fs::read(&previous).expect("read previous"), b"0123456789");
        assert_eq!(fs::read(&path).expect("read current"), b"abcdefghij");
        assert_eq!(logger.current_size, 10);
    }

    #[test]
    fn repeated_rotation_keeps_two_files_under_limit() {
        let dir = TempDir::new("repeat");
        let path = dir.0.join("flowsurface.log");
        let limit = 64;
        let mut logger = Logger::new(&path, limit).expect("open logger");

        for _ in 0..50 {
            logger
                .write_all(b"0123456789abcdefghij\n")
                .expect("write line");

            let mut count = 0;
            for entry in fs::read_dir(&dir.0).expect("read dir") {
                let entry = entry.expect("dir entry");
                assert!(entry.metadata().expect("metadata").len() <= limit);
                count += 1;
            }
            assert!(count <= 2, "found {count} log files");
        }
    }

    #[test]
    fn oversized_buffer_is_written_whole() {
        let dir = TempDir::new("oversized");
        let path = dir.0.join("flowsurface.log");
        let previous = dir.0.join(PREVIOUS_LOG_FILE_NAME);
        let mut logger = Logger::new(&path, 8).expect("open logger");
        let big = vec![b'z'; 100];

        logger.write_all(&big).expect("oversized write");
        assert_eq!(fs::read(&path).expect("read current"), big);
        assert_eq!(logger.current_size, 100);

        logger.write_all(b"next").expect("write after oversized");
        assert_eq!(fs::read(&previous).expect("read previous"), big);
        assert_eq!(fs::read(&path).expect("read current"), b"next");
    }

    #[test]
    fn failed_rename_clears_the_log_and_keeps_writing() {
        let dir = TempDir::new("fallback");
        let path = dir.0.join("flowsurface.log");
        // A directory in the way makes the rename fail.
        fs::create_dir(dir.0.join(PREVIOUS_LOG_FILE_NAME)).expect("block the rename");
        let mut logger = Logger::new(&path, 16).expect("open logger");

        logger.write_all(b"0123456789").expect("first write");
        logger.write_all(b"abcdefghij").expect("second write");

        assert_eq!(fs::read(&path).expect("read current"), b"abcdefghij");
    }
}
