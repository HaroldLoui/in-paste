//! SQLite 持久化：一个后台线程独占连接，UI 线程只收命令结果。
//!
//! `core` 不依赖 `rusqlite`；本模块依赖 `core` 的类型，向 UI 暴露命令/事件。

use std::cell::Cell;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime};

use crate::core::{Content, Item};

mod db;
mod digest;
mod repo;
mod schema;
mod worker;

pub use db::default_path;

/// 数据库文件为本应用所有；`0x696E7073` 即 ASCII “inps”。
pub const APP_ID: i64 = 0x696E_7073;

pub struct Storage {
    pub client: StorageClient,
    pub shutdown: StorageShutdown,
}

/// 解析路径、创建目录并在后台打开数据库。
pub fn initialize() -> Result<Storage, StorageInitError> {
    let path = default_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| StorageInitError::CreateDir {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    worker::spawn(path)
}

#[derive(Debug)]
pub enum StorageInitError {
    LocalAppDataUnavailable,
    PathNotRepresentable(PathBuf),
    CreateDir {
        path: PathBuf,
        source: io::Error,
    },
    Open {
        path: PathBuf,
        source: rusqlite::Error,
    },
    Sqlite(rusqlite::Error),
    /// 文件头或页面损坏，或者根本不是 SQLite 文件。原文件保留不动。
    Corrupt(rusqlite::Error),
    /// 文件或目录只读；SQLite 会静默退回只读打开，这里显式拒绝。
    ReadOnly,
    VersionTooNew {
        found: i64,
    },
    NotOurs {
        found: i64,
    },
    /// `application_id` / `user_version` 都是 0，但文件里已经有别的表。
    ForeignSchema,
    JournalMode(String),
    Invariant(String),
    Spawn(io::Error),
}

impl fmt::Display for StorageInitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalAppDataUnavailable => write!(f, "无法定位 %LOCALAPPDATA%"),
            Self::PathNotRepresentable(path) => write!(
                f,
                "数据库路径无法表示为 Windows 路径：{}",
                path.to_string_lossy()
            ),
            Self::CreateDir { path, source } => {
                write!(f, "无法创建数据库目录 {}：{source}", path.to_string_lossy())
            }
            Self::Open { path, source } => {
                write!(f, "无法打开历史数据库 {}：{source}", path.to_string_lossy())
            }
            Self::Sqlite(source) => write!(f, "历史数据库操作失败：{source}"),
            Self::Corrupt(source) => {
                write!(
                    f,
                    "历史数据库已损坏或不是 SQLite 文件（{source}），原文件已保留"
                )
            }
            Self::ReadOnly => write!(f, "历史数据库只读，请检查文件和目录权限"),
            Self::VersionTooNew { found } => write!(
                f,
                "历史数据库由更新版本的 in-paste 创建（schema v{found}），请升级 in-paste"
            ),
            Self::NotOurs { found } => write!(
                f,
                "该文件不是 in-paste 的历史数据库（application_id = {found}）"
            ),
            Self::ForeignSchema => {
                write!(f, "该文件已包含其他数据表，不是 in-paste 的历史数据库")
            }
            Self::JournalMode(mode) => write!(f, "无法切换到回滚日志模式：{mode}"),
            Self::Invariant(table) => write!(f, "历史数据库不变量检查失败：{table}"),
            Self::Spawn(source) => write!(f, "无法启动历史存储线程：{source}"),
        }
    }
}

impl std::error::Error for StorageInitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CreateDir { source, .. } | Self::Spawn(source) => Some(source),
            Self::Open { source, .. } | Self::Sqlite(source) | Self::Corrupt(source) => {
                Some(source)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageOp {
    Capture,
    Touch,
    SetPinned,
    Delete,
    Clear,
}

impl StorageOp {
    pub fn label(self) -> &'static str {
        match self {
            Self::Capture => "保存历史",
            Self::Touch => "更新历史",
            Self::SetPinned => "置顶历史",
            Self::Delete => "删除历史",
            Self::Clear => "清空历史",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageStatus {
    Ready,
    /// 历史可读/可写，但加载时跳过了损坏记录，或运行中遇到可恢复问题。
    Degraded(String),
    /// 打开或迁移失败，UI 进入内存模式。
    Unavailable(String),
}

#[derive(Debug)]
pub enum Command {
    Capture(Content),
    Touch(u64),
    SetPinned { id: u64, pinned: bool },
    Delete(u64),
    Clear,
    Shutdown,
}

#[derive(Debug)]
pub enum Event {
    Loaded {
        items: Vec<Item>,
        status: StorageStatus,
    },
    Captured(CaptureOutcome),
    Touched {
        id: u64,
        found: bool,
        updated_at: SystemTime,
        activity_seq: u64,
    },
    PinChanged {
        id: u64,
        found: bool,
        pinned: bool,
    },
    Deleted {
        id: u64,
        found: bool,
    },
    Cleared,
    Error {
        op: StorageOp,
        /// 针对单条记录的命令（Touch / SetPinned / Delete）带上目标 id。
        id: Option<u64>,
        message: String,
    },
    /// 运行中发现可恢复的问题（例如非正常退出后的健康检查失败），仍可读写。
    Degraded(String),
    /// 数据库损坏或变为只读：存储线程已停止写入并退出，UI 切到内存模式。
    Halted(String),
    Stopped,
}

#[derive(Debug)]
pub struct CaptureOutcome {
    /// `None`：新记录被立即淘汰，或采集失败。
    pub change: Option<CaptureChange>,
    /// 需要从 UI 列表移除的记录（配额或 1000 条上限淘汰）。
    pub evicted: Vec<u64>,
    /// 配额/校验失败，不落库。
    pub error: Option<String>,
}

#[derive(Debug)]
pub enum CaptureChange {
    Inserted(Item),
    Touched {
        id: u64,
        updated_at: SystemTime,
        activity_seq: u64,
    },
}

pub struct StorageClient {
    commands: Sender<Command>,
    events: Receiver<Event>,
    stopped: Cell<bool>,
}

impl StorageClient {
    pub(crate) fn new(commands: Sender<Command>, events: Receiver<Event>) -> Self {
        Self {
            commands,
            events,
            stopped: Cell::new(false),
        }
    }

    pub fn send(&self, command: Command) -> io::Result<()> {
        self.commands
            .send(command)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "历史存储线程已退出"))
    }

    /// 每次只返回一条事件；通道断开时合成一次 `Stopped`。
    pub fn take_event(&self) -> Option<Event> {
        match self.events.try_recv() {
            Ok(event) => Some(event),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                if self.stopped.replace(true) {
                    None
                } else {
                    Some(Event::Stopped)
                }
            }
        }
    }
}

pub struct StorageShutdown {
    commands: Sender<Command>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl StorageShutdown {
    pub(crate) fn new(commands: Sender<Command>, join: std::thread::JoinHandle<()>) -> Self {
        Self {
            commands,
            join: Some(join),
        }
    }

    /// 排空已入队命令并关闭连接；最多等待约 2 秒。
    pub fn shutdown(mut self) {
        let _ = self.commands.send(Command::Shutdown);
        let Some(join) = self.join.take() else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !join.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if join.is_finished() {
            if join.join().is_err() {
                eprintln!("[in-paste] storage thread panicked while shutting down");
            }
        } else {
            eprintln!("[in-paste] storage shutdown timed out; exiting anyway");
        }
    }
}

impl Drop for StorageShutdown {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        let Some(join) = self.join.take() else {
            return;
        };
        let deadline = Instant::now() + Duration::from_millis(500);
        while !join.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if join.is_finished() {
            let _ = join.join();
        }
    }
}
