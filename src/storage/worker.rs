//! 存储线程：独占连接、按 FIFO 执行命令并把结果送回 UI。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode};

use super::db;
use super::repo;
use super::schema::SCHEMA_VERSION;
use super::{
    CaptureOutcome, Command, Event, Storage, StorageClient, StorageInitError, StorageOp,
    StorageShutdown, StorageStatus,
};
use crate::core::Content;

const VACUUM_MIN_BYTES: u64 = 32 * 1024 * 1024;
/// `busy_timeout` 之后的一次退避重试。
const BUSY_RETRY_DELAY: Duration = Duration::from_millis(25);

pub fn spawn(path: PathBuf) -> Result<Storage, StorageInitError> {
    let (commands, requests) = mpsc::channel::<Command>();
    let (responses, events) = mpsc::channel::<Event>();
    let thread_path = path.clone();
    let join = thread::Builder::new()
        .name("storage".into())
        .spawn(move || run(thread_path, requests, responses))
        .map_err(StorageInitError::Spawn)?;
    Ok(Storage {
        client: StorageClient::new(commands.clone(), events),
        shutdown: StorageShutdown::new(commands, join),
    })
}

fn run(path: PathBuf, requests: Receiver<Command>, responses: Sender<Event>) {
    let started = Instant::now();
    // 打开时 SQLite 会回滚并删除热日志，所以要在打开前看。
    let unclean_shutdown = db::journal_path(&path).exists();
    let mut conn = match db::open_and_migrate(&path) {
        Ok(conn) => conn,
        Err(error) => {
            eprintln!("[in-paste] storage unavailable: {error}");
            let _ = responses.send(Event::Loaded {
                items: Vec::new(),
                status: StorageStatus::Unavailable(format!(
                    "{error}（{}）",
                    path.to_string_lossy()
                )),
            });
            return;
        }
    };

    let loaded = match repo::load_snapshot(&conn) {
        Ok(loaded) => loaded,
        Err(error) => {
            // 快照读不出来时不能继续写：裁剪、配额和清空会删掉界面上看不到的旧记录。
            eprintln!("[in-paste] storage snapshot failed: {error}");
            let _ = responses.send(Event::Loaded {
                items: Vec::new(),
                status: StorageStatus::Unavailable(format!(
                    "加载历史失败：{error}（{}）",
                    path.to_string_lossy()
                )),
            });
            return;
        }
    };
    eprintln!(
        "[in-paste] storage: sqlite {}, schema v{SCHEMA_VERSION}, {} items ({} skipped), \
         {} image bytes, loaded in {:?} from {}",
        rusqlite::version(),
        loaded.items.len(),
        loaded.skipped_ids.len(),
        loaded.image_bytes,
        started.elapsed(),
        path.to_string_lossy()
    );
    let hidden: HashSet<i64> = loaded.skipped_ids.iter().copied().collect();
    let status = if hidden.is_empty() {
        StorageStatus::Ready
    } else {
        StorageStatus::Degraded(format!("有 {} 条历史记录损坏，已跳过", hidden.len()))
    };
    if responses
        .send(Event::Loaded {
            items: loaded.items,
            status,
        })
        .is_err()
    {
        return;
    }

    if unclean_shutdown {
        let problem = match repo::health_check(&conn) {
            Ok(problem) => problem,
            Err(error) => Some(format!("健康检查失败：{error}")),
        };
        if let Some(problem) = problem {
            eprintln!("[in-paste] storage health check: {problem}");
            let reason = format!("上次非正常退出，{problem}");
            if responses.send(Event::Degraded(reason)).is_err() {
                return;
            }
        }
    }

    while let Ok(command) = requests.recv() {
        let Some((op, id)) = describe(&command) else {
            break;
        };
        let started = Instant::now();
        let result = execute(&mut conn, &hidden, command);
        if cfg!(debug_assertions) {
            log_write(op, started.elapsed(), &result);
        }
        match result {
            Ok(event) => {
                let cleared = matches!(event, Event::Cleared);
                if responses.send(event).is_err() {
                    break;
                }
                if cleared {
                    compact_after_clear(&conn, &path);
                }
            }
            Err(error) => {
                debug_assert!(
                    error.sqlite_error_code() != Some(ErrorCode::ApiMisuse),
                    "SQLite API misuse in {op:?}: {error}"
                );
                let halt = halt_reason(&error);
                if send_error(&responses, op, id, &error) {
                    break;
                }
                if let Some(reason) = halt {
                    // 损坏或只读后继续写只会制造更多错误；关闭连接，交给 UI 的内存模式。
                    eprintln!("[in-paste] storage halted: {error}");
                    let _ = responses.send(Event::Halted(reason));
                    return;
                }
            }
        }
    }

    let started = Instant::now();
    let _ = conn.execute_batch("PRAGMA optimize;");
    let optimize = started.elapsed();
    drop(conn);
    let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    eprintln!("[in-paste] storage closed: optimize {optimize:?}, {size} bytes on disk");
}

/// `None` 表示 `Shutdown`。
fn describe(command: &Command) -> Option<(StorageOp, Option<u64>)> {
    Some(match command {
        Command::Capture(_) => (StorageOp::Capture, None),
        Command::Touch(id) => (StorageOp::Touch, Some(*id)),
        Command::SetPinned { id, .. } => (StorageOp::SetPinned, Some(*id)),
        Command::Delete(id) => (StorageOp::Delete, Some(*id)),
        Command::Clear => (StorageOp::Clear, None),
        Command::Shutdown => return None,
    })
}

fn execute(
    conn: &mut Connection,
    hidden: &HashSet<i64>,
    command: Command,
) -> rusqlite::Result<Event> {
    match command {
        Command::Capture(content) => capture(conn, &content, hidden).map(Event::Captured),
        Command::Touch(id) => retry_busy(|| repo::touch(conn, id)).map(|touched| Event::Touched {
            id,
            found: touched.found,
            updated_at: touched.updated_at,
            activity_seq: touched.activity_seq,
        }),
        Command::SetPinned { id, pinned } => retry_busy(|| repo::set_pinned(conn, id, pinned))
            .map(|found| Event::PinChanged { id, found, pinned }),
        Command::Delete(id) => {
            retry_busy(|| repo::delete(conn, id)).map(|found| Event::Deleted { id, found })
        }
        Command::Clear => retry_busy(|| repo::clear(conn)).map(|()| Event::Cleared),
        Command::Shutdown => unreachable!("handled by the command loop"),
    }
}

/// 采集：磁盘写满时先淘汰最旧的未置顶记录再重试一次。
fn capture(
    conn: &mut Connection,
    content: &Content,
    hidden: &HashSet<i64>,
) -> rusqlite::Result<CaptureOutcome> {
    let digest = match repo::prepare_capture(content) {
        Ok(digest) => digest,
        Err(message) => return Ok(repo::rejected(message)),
    };
    let error = match retry_busy(|| repo::capture(conn, content, &digest, hidden)) {
        Err(error) if error.sqlite_error_code() == Some(ErrorCode::DiskFull) => error,
        other => return other,
    };

    let freed = retry_busy(|| repo::evict_for_space(conn, content.byte_size()))?;
    if freed.is_empty() {
        return Err(error);
    }
    match retry_busy(|| repo::capture(conn, content, &digest, hidden)) {
        Ok(mut outcome) => {
            let mut evicted = freed;
            evicted.append(&mut outcome.evicted);
            outcome.evicted = evicted;
            Ok(outcome)
        }
        // 淘汰已经提交，必须告诉 UI，否则界面上会留着库里已经没有的记录。
        Err(error) => Ok(CaptureOutcome {
            evicted: freed,
            ..repo::rejected(format!(
                "已淘汰部分旧记录，仍无法保存：{}",
                describe_error(&error)
            ))
        }),
    }
}

fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// `busy_timeout` 已经等过一轮；仍然忙时退避一次再试，不在 UI 线程重试。
fn retry_busy<T>(mut op: impl FnMut() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    match op() {
        Err(error) if is_busy(&error) => {
            thread::sleep(BUSY_RETRY_DELAY);
            op()
        }
        other => other,
    }
}

/// 需要停止写入的错误。
fn halt_reason(error: &rusqlite::Error) -> Option<String> {
    match error.sqlite_error_code()? {
        ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => Some(
            "历史数据库已损坏，已停止写入；当前列表仍可使用，重启或重建数据库后恢复持久化"
                .to_owned(),
        ),
        ErrorCode::ReadOnly => {
            Some("历史数据库变为只读，已停止写入；请检查文件权限后重启 in-paste".to_owned())
        }
        _ => None,
    }
}

fn describe_error(error: &rusqlite::Error) -> String {
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => "历史数据库被占用".to_owned(),
        Some(ErrorCode::DiskFull) => "磁盘空间不足".to_owned(),
        Some(ErrorCode::ConstraintViolation) => format!("数据不一致（{error}）"),
        _ => error.to_string(),
    }
}

/// 返回 `true` 表示结果通道已断开。
fn send_error(
    responses: &Sender<Event>,
    op: StorageOp,
    id: Option<u64>,
    error: &rusqlite::Error,
) -> bool {
    responses
        .send(Event::Error {
            op,
            id,
            message: describe_error(error),
        })
        .is_err()
}

/// debug 构建的写入观测：只记录操作、耗时和结果形状，不记录内容。
fn log_write(op: StorageOp, elapsed: Duration, result: &rusqlite::Result<Event>) {
    let summary = match result {
        Ok(Event::Captured(outcome)) => format!(
            "{}, evicted {}{}",
            match &outcome.change {
                Some(super::CaptureChange::Inserted(_)) => "inserted",
                Some(super::CaptureChange::Touched { .. }) => "hit",
                None => "not stored",
            },
            outcome.evicted.len(),
            if outcome.error.is_some() {
                ", rejected"
            } else {
                ""
            }
        ),
        Ok(Event::Touched { found, .. })
        | Ok(Event::PinChanged { found, .. })
        | Ok(Event::Deleted { found, .. }) => format!("found {found}"),
        Ok(_) => "ok".to_owned(),
        Err(error) => format!("error {:?}", error.sqlite_error_code()),
    };
    eprintln!("[in-paste] storage {op:?} {elapsed:?}: {summary}");
}

fn compact_after_clear(conn: &Connection, path: &Path) {
    let _ = conn.execute_batch("PRAGMA shrink_memory;");
    let too_large = std::fs::metadata(path)
        .map(|metadata| metadata.len() > VACUUM_MIN_BYTES)
        .unwrap_or(false);
    if too_large && let Err(error) = conn.execute_batch("VACUUM;") {
        // 空间不足等失败只记录，不影响清空结果。
        eprintln!("[in-paste] vacuum after clear failed: {error}");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rusqlite::params;

    use super::*;
    use crate::storage::CaptureChange;

    fn text(value: &str) -> Content {
        Content::Text(Arc::from(value))
    }

    fn wait_event(client: &StorageClient) -> Event {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(event) = client.take_event() {
                return event;
            }
            assert!(Instant::now() < deadline, "timed out waiting for storage");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_loaded(client: &StorageClient) -> (Vec<crate::core::Item>, StorageStatus) {
        match wait_event(client) {
            Event::Loaded { items, status } => (items, status),
            other => panic!("expected loaded, got {other:?}"),
        }
    }

    #[test]
    fn worker_round_trip_survives_restart_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let Storage { client, shutdown } = spawn(path.clone()).unwrap();
        let (items, status) = wait_loaded(&client);
        assert!(items.is_empty());
        assert_eq!(status, StorageStatus::Ready);

        client.send(Command::Capture(text("hello"))).unwrap();
        let id = match wait_event(&client) {
            Event::Captured(outcome) => match outcome.change.unwrap() {
                CaptureChange::Inserted(item) => item.id,
                _ => panic!("expected insert"),
            },
            _ => panic!("expected captured"),
        };
        client.send(Command::Touch(id)).unwrap();
        assert!(matches!(
            wait_event(&client),
            Event::Touched { id: touched, found: true, .. } if touched == id
        ));
        client
            .send(Command::SetPinned { id, pinned: true })
            .unwrap();
        assert!(matches!(
            wait_event(&client),
            Event::PinChanged {
                found: true,
                pinned: true,
                ..
            }
        ));
        shutdown.shutdown();

        let Storage { client, shutdown } = spawn(path.clone()).unwrap();
        let (items, status) = wait_loaded(&client);
        assert_eq!(status, StorageStatus::Ready);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, id);
        assert!(items[0].pinned);
        client.send(Command::Clear).unwrap();
        assert!(matches!(wait_event(&client), Event::Cleared));
        shutdown.shutdown();

        let Storage { client, shutdown } = spawn(path).unwrap();
        let (items, status) = wait_loaded(&client);
        assert!(items.is_empty());
        assert_eq!(status, StorageStatus::Ready);
        shutdown.shutdown();
    }

    #[test]
    fn snapshot_failure_is_unavailable_and_leaves_rows_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        {
            let conn = db::open_and_migrate(&path).unwrap();
            conn.execute(
                "INSERT INTO clips
                    (kind, title, content_digest, byte_size, file_count,
                     created_at_ms, updated_at_ms, activity_seq)
                 VALUES ('file', 'a.txt', zeroblob(32), 2, 1, 1, 1, 1)",
                [],
            )
            .unwrap();
            // 让子表查询失败，模拟整份快照读不出来。
            conn.execute_batch("DROP TABLE clip_files;").unwrap();
        }

        let Storage { client, shutdown } = spawn(path.clone()).unwrap();
        let (items, status) = wait_loaded(&client);
        assert!(items.is_empty());
        assert!(matches!(status, StorageStatus::Unavailable(_)));
        // 线程已退出，不再接受写命令。
        assert!(matches!(wait_event(&client), Event::Stopped));
        shutdown.shutdown();

        let conn = Connection::open(&path).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM clips", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn shutdown_drains_queued_commands() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let Storage { client, shutdown } = spawn(path.clone()).unwrap();
        for i in 0..20 {
            client
                .send(Command::Capture(text(&format!("queued-{i}"))))
                .unwrap();
        }
        // 不等任何回执就关闭：Shutdown 排在这些命令之后。
        shutdown.shutdown();

        let Storage { client, shutdown } = spawn(path).unwrap();
        let (items, status) = wait_loaded(&client);
        assert_eq!(status, StorageStatus::Ready);
        assert_eq!(items.len(), 20);
        assert_eq!(
            &*match &items[0].content {
                Content::Text(text) => text.clone(),
                _ => panic!("expected text"),
            },
            "queued-19"
        );
        shutdown.shutdown();
    }

    #[test]
    fn busy_retry_fails_while_locked_and_succeeds_after_release() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let mut conn = db::open_and_migrate(&path).unwrap();
        let id = match repo::capture(
            &mut conn,
            &text("x"),
            &repo::prepare_capture(&text("x")).unwrap(),
            &HashSet::new(),
        )
        .unwrap()
        .change
        {
            Some(CaptureChange::Inserted(item)) => item.id,
            other => panic!("expected insert, got {other:?}"),
        };
        conn.busy_timeout(Duration::from_millis(10)).unwrap();

        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let error = retry_busy(|| repo::set_pinned(&conn, id, true)).unwrap_err();
        assert!(is_busy(&error));
        assert_eq!(describe_error(&error), "历史数据库被占用");
        assert!(halt_reason(&error).is_none());

        other.execute_batch("COMMIT;").unwrap();
        assert!(retry_busy(|| repo::set_pinned(&conn, id, true)).unwrap());
    }

    #[test]
    fn retry_busy_retries_exactly_once() {
        let busy = || {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            )
        };
        let mut calls = 0;
        let result = retry_busy(|| {
            calls += 1;
            if calls == 1 { Err(busy()) } else { Ok(calls) }
        });
        assert_eq!(result.unwrap(), 2);

        let mut calls = 0;
        let result: rusqlite::Result<()> = retry_busy(|| {
            calls += 1;
            Err(busy())
        });
        assert!(result.is_err());
        assert_eq!(calls, 2);
    }

    #[test]
    fn disk_full_capture_evicts_old_records_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let mut conn = db::open_and_migrate(&path).unwrap();
        let hidden = HashSet::new();
        let mut old_ids = Vec::new();
        for i in 0..3 {
            let content = text(&format!("{i}{}", "x".repeat(100 * 1024)));
            match capture(&mut conn, &content, &hidden).unwrap().change {
                Some(CaptureChange::Inserted(item)) => old_ids.push(item.id),
                other => panic!("expected insert, got {other:?}"),
            }
        }
        // 用页数上限模拟磁盘写满。
        let pages: i64 = conn
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        conn.execute_batch(&format!("PRAGMA max_page_count = {pages};"))
            .unwrap();

        let incoming = text(&"y".repeat(50 * 1024));
        let outcome = capture(&mut conn, &incoming, &hidden).unwrap();
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(matches!(outcome.change, Some(CaptureChange::Inserted(_))));
        assert_eq!(outcome.evicted, vec![old_ids[0]]);
        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM clips WHERE id = ?1",
                params![old_ids[0] as i64],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn corruption_and_read_only_errors_halt_writes() {
        let failure = |code| rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
        assert!(halt_reason(&failure(rusqlite::ffi::SQLITE_CORRUPT)).is_some());
        assert!(halt_reason(&failure(rusqlite::ffi::SQLITE_NOTADB)).is_some());
        assert!(halt_reason(&failure(rusqlite::ffi::SQLITE_READONLY)).is_some());
        assert!(halt_reason(&failure(rusqlite::ffi::SQLITE_IOERR)).is_none());
        assert!(halt_reason(&failure(rusqlite::ffi::SQLITE_FULL)).is_none());
    }
}
