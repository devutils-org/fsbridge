//! Human / JSON output and structured diagnostics.

use serde::Serialize;
use std::io::Write;

pub struct Out {
    pub json: bool,
    pub quiet: bool,
    pub log_json: bool,
}

#[derive(Debug)]
pub struct CliError {
    pub code: String,
    pub message: String,
}

impl From<fsbridge_core::FsError> for CliError {
    fn from(e: fsbridge_core::FsError) -> Self {
        Self {
            code: e.code().into(),
            message: e.to_string(),
        }
    }
}
impl From<std::io::Error> for CliError {
    fn from(e: std::io::Error) -> Self {
        Self {
            code: "io_error".into(),
            message: e.to_string(),
        }
    }
}
impl From<String> for CliError {
    fn from(message: String) -> Self {
        Self {
            code: "error".into(),
            message,
        }
    }
}
impl From<&str> for CliError {
    fn from(message: &str) -> Self {
        Self {
            code: "error".into(),
            message: message.into(),
        }
    }
}

impl Out {
    pub fn new(json: bool, quiet: bool, log_json: bool) -> Self {
        Self {
            json,
            quiet,
            log_json,
        }
    }
    pub fn emit<T: Serialize>(&self, v: &T) {
        let mut so = std::io::stdout().lock();
        let _ = serde_json::to_writer_pretty(&mut so, v);
        let _ = writeln!(so);
    }
    pub fn line(&self, s: impl AsRef<str>) {
        let mut so = std::io::stdout().lock();
        let _ = writeln!(so, "{}", s.as_ref());
    }
    pub fn log(&self, level: &str, msg: impl AsRef<str>) {
        if self.log_json {
            let ts = fsbridge_core::Timestamp::from_system_time(std::time::SystemTime::now())
                .to_rfc3339();
            eprintln!(
                "{}",
                serde_json::json!({"ts": ts, "level": level, "msg": msg.as_ref()})
            );
        } else if !(self.quiet && level == "info") {
            eprintln!("{level}: {}", msg.as_ref());
        }
    }
    pub fn error(&self, e: &CliError) {
        if self.json {
            self.emit(&serde_json::json!({"error": {"code": e.code, "message": e.message}}));
        }
        self.log("error", format!("[{}] {}", e.code, e.message));
    }
}

pub fn human_size(n: u64) -> String {
    const U: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}
