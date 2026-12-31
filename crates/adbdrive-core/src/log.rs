//! 应用日志：内存环形缓冲（给界面用）+ 按天滚动的文本文件（给排查用）。

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::Mutex;

use chrono::{DateTime, Local, NaiveDate};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub enum LogLevel {
    Trace = 0,
    Debug = 1,
    Info = 2,
    Warn = 3,
    Error = 4,
}

impl LogLevel {
    pub fn short(self) -> &'static str {
        match self {
            LogLevel::Trace => "TRC",
            LogLevel::Debug => "DBG",
            LogLevel::Info => "INF",
            LogLevel::Warn => "WRN",
            LogLevel::Error => "ERR",
        }
    }

    fn name(self) -> &'static str {
        match self {
            LogLevel::Trace => "Trace",
            LogLevel::Debug => "Debug",
            LogLevel::Info => "Info",
            LogLevel::Warn => "Warn",
            LogLevel::Error => "Error",
        }
    }
}

#[derive(Clone, Debug)]
pub struct LogEntry {
    pub timestamp: DateTime<Local>,
    pub level: LogLevel,
    pub category: String,
    pub message: String,
}

impl LogEntry {
    /// 与 C# 版一致的落盘格式：`2026-01-02 03:04:05.678 [INF  ] 分类: 消息`
    pub fn format(&self) -> String {
        format!(
            "{} [{:<5}] {}: {}",
            self.timestamp.format("%Y-%m-%d %H:%M:%S%.3f"),
            self.level.name(),
            self.category,
            self.message
        )
    }
}

type Listener = Box<dyn Fn(&LogEntry) + Send + Sync>;

struct LogInner {
    ring: VecDeque<LogEntry>,
    writer: Option<(NaiveDate, BufWriter<File>)>,
    disposed: bool,
}

pub struct AppLog {
    capacity: usize,
    log_dir: Option<PathBuf>,
    inner: Mutex<LogInner>,
    listeners: Mutex<Vec<Listener>>,
}

impl AppLog {
    pub fn new(log_directory: Option<PathBuf>, capacity: usize) -> Self {
        let log_dir = match log_directory {
            Some(dir) => {
                if dir.as_os_str().is_empty() || std::fs::create_dir_all(&dir).is_err() {
                    None
                } else {
                    Some(dir)
                }
            }
            None => None,
        };

        Self {
            capacity,
            log_dir,
            inner: Mutex::new(LogInner {
                ring: VecDeque::with_capacity(capacity),
                writer: None,
                disposed: false,
            }),
            listeners: Mutex::new(Vec::new()),
        }
    }

    pub fn log_dir(&self) -> Option<&PathBuf> {
        self.log_dir.as_ref()
    }

    /// 日志产生时回调（可能在任意线程，界面需要自行切回 UI 线程）。
    pub fn add_listener(&self, listener: impl Fn(&LogEntry) + Send + Sync + 'static) {
        if let Ok(mut listeners) = self.listeners.lock() {
            listeners.push(Box::new(listener));
        }
    }

    pub fn trace(&self, category: &str, message: impl Into<String>) {
        self.write(LogLevel::Trace, category, message.into());
    }

    pub fn debug(&self, category: &str, message: impl Into<String>) {
        self.write(LogLevel::Debug, category, message.into());
    }

    pub fn info(&self, category: &str, message: impl Into<String>) {
        self.write(LogLevel::Info, category, message.into());
    }

    pub fn warn(&self, category: &str, message: impl Into<String>) {
        self.write(LogLevel::Warn, category, message.into());
    }

    pub fn error(&self, category: &str, message: impl Into<String>) {
        self.write(LogLevel::Error, category, message.into());
    }

    pub fn write(&self, level: LogLevel, category: &str, message: String) {
        let entry = LogEntry {
            timestamp: Local::now(),
            level,
            category: category.to_string(),
            message,
        };

        {
            let mut inner = match self.inner.lock() {
                Ok(guard) => guard,
                Err(poison) => poison.into_inner(),
            };
            if inner.disposed {
                return;
            }

            inner.ring.push_back(entry.clone());
            while inner.ring.len() > self.capacity {
                inner.ring.pop_front();
            }

            self.append_to_file(&mut inner, &entry);
        }

        let listeners = match self.listeners.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        for listener in listeners.iter() {
            listener(&entry);
        }
    }

    fn append_to_file(&self, inner: &mut LogInner, entry: &LogEntry) {
        let Some(dir) = &self.log_dir else {
            return;
        };

        let today = entry.timestamp.date_naive();
        let need_new = match &inner.writer {
            Some((date, _)) => *date != today,
            None => true,
        };

        if need_new {
            inner.writer = None;
            let path = dir.join(format!("adbdrive-{}.log", today.format("%Y%m%d")));
            match OpenOptions::new().create(true).append(true).open(&path) {
                Ok(file) => inner.writer = Some((today, BufWriter::new(file))),
                Err(_) => return,
            }
        }

        if let Some((_, writer)) = &mut inner.writer {
            if writeln!(writer, "{}", entry.format()).is_err() || writer.flush().is_err() {
                inner.writer = None;
            }
        }
    }

    pub fn snapshot(&self) -> Vec<LogEntry> {
        let inner = match self.inner.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        inner.ring.iter().cloned().collect()
    }

    pub fn dispose(&self) {
        let mut inner = match self.inner.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        inner.disposed = true;
        inner.writer = None;
    }
}
