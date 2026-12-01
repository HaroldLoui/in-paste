//! 数据库路径、打开、PRAGMA 与迁移。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, ErrorCode, MAIN_DB, OpenFlags, OptionalExtension, TransactionBehavior};

use super::schema::{SCHEMA_V1, SCHEMA_VERSION};
use super::{APP_ID, StorageInitError};

const DB_FILE_NAME: &str = "history.sqlite3";
const APP_DIR_NAME: &str = "in-paste";

/// `%LOCALAPPDATA%\in-paste\history.sqlite3`。
pub fn default_path() -> Result<PathBuf, StorageInitError> {
    let local = local_app_data().ok_or(StorageInitError::LocalAppDataUnavailable)?;
    Ok(local.join(APP_DIR_NAME).join(DB_FILE_NAME))
}

/// 回滚日志文件；打开前存在说明上次可能非正常退出。
pub fn journal_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-journal");
    PathBuf::from(name)
}

fn local_app_data() -> Option<PathBuf> {
    if let Some(value) = std::env::var_os("LOCALAPPDATA")
        && !value.is_empty()
    {
        return Some(PathBuf::from(value));
    }
    #[cfg(windows)]
    if let Some(path) = known_folder_local_app_data() {
        return Some(path);
    }
    std::env::var_os("USERPROFILE")
        .filter(|value| !value.is_empty())
        .map(|profile| PathBuf::from(profile).join("AppData").join("Local"))
}

#[cfg(windows)]
fn known_folder_local_app_data() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;

    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath};

    let mut raw = std::ptr::null_mut();
    let result =
        unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, 0, std::ptr::null_mut(), &mut raw) };
    if result < 0 || raw.is_null() {
        return None;
    }
    let len = unsafe {
        let mut len = 0usize;
        while *raw.add(len) != 0 {
            len += 1;
        }
        len
    };
    let path = PathBuf::from(OsString::from_wide(unsafe {
        std::slice::from_raw_parts(raw, len)
    }));
    unsafe { CoTaskMemFree(raw.cast()) };
    Some(path)
}

fn flags() -> OpenFlags {
    OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
}

/// 把 SQLite 错误归类：损坏和只读需要不同的提示。
fn sql_error(error: rusqlite::Error) -> StorageInitError {
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => {
            StorageInitError::Corrupt(error)
        }
        Some(ErrorCode::ReadOnly) => StorageInitError::ReadOnly,
        _ => StorageInitError::Sqlite(error),
    }
}

/// 打开、检查版本并迁移到当前 schema。
pub fn open_and_migrate(path: &Path) -> Result<Connection, StorageInitError> {
    // rusqlite 通过 UTF-8 字符串打开文件；无法表示的路径必须明确拒绝，
    // 不能截断或替换成另一个路径。
    if path.to_str().is_none() {
        return Err(StorageInitError::PathNotRepresentable(path.to_path_buf()));
    }
    let mut conn =
        Connection::open_with_flags(path, flags()).map_err(|source| StorageInitError::Open {
            path: path.to_path_buf(),
            source,
        })?;
    // 文件只读时 SQLite 会静默退回只读打开，等到第一次写才报错；启动时就拒绝。
    if conn.is_readonly(MAIN_DB).map_err(sql_error)? {
        return Err(StorageInitError::ReadOnly);
    }

    conn.busy_timeout(Duration::from_millis(2000))
        .map_err(sql_error)?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .map_err(sql_error)?;
    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .map_err(sql_error)?;
    if foreign_keys != 1 {
        return Err(StorageInitError::Invariant(
            "foreign_keys 未生效".to_owned(),
        ));
    }

    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(sql_error)?;
    if version > SCHEMA_VERSION {
        return Err(StorageInitError::VersionTooNew { found: version });
    }
    if version < 0 {
        return Err(StorageInitError::Invariant(format!(
            "user_version 无效：{version}"
        )));
    }
    let app_id: i64 = conn
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .map_err(sql_error)?;
    if app_id != 0 && app_id != APP_ID {
        return Err(StorageInitError::NotOurs { found: app_id });
    }
    if version == 0 {
        // 迁移是事务性的，v0 的本应用文件一定是空库；有表说明是别人的 SQLite 文件。
        let objects: i64 = conn
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |row| row.get(0))
            .map_err(sql_error)?;
        if objects > 0 {
            return Err(StorageInitError::ForeignSchema);
        }
    }

    // 版本检查之后再切日志模式，避免把陌生文件改成我们的配置。
    let mode: String = conn
        .query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
        .map_err(sql_error)?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err(StorageInitError::JournalMode(mode));
    }
    conn.execute_batch(
        "PRAGMA synchronous = FULL;
         PRAGMA secure_delete = ON;
         PRAGMA trusted_schema = OFF;
         PRAGMA cache_size = -8192;
         PRAGMA max_page_count = 262144;",
    )
    .map_err(sql_error)?;

    if version < SCHEMA_VERSION {
        if version != 0 {
            return Err(StorageInitError::Invariant(format!(
                "没有从 v{version} 到 v{SCHEMA_VERSION} 的迁移路径"
            )));
        }
        migrate(&mut conn, SCHEMA_V1)?;
    }

    // 长期连接用 optimize=0x10002；失败不影响可用性。
    let _ = conn.execute_batch("PRAGMA optimize=0x10002;");
    Ok(conn)
}

/// DDL、`application_id` 和 `user_version` 在同一个事务里提交；失败整体回滚。
fn migrate(conn: &mut Connection, ddl: &str) -> Result<(), StorageInitError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    tx.execute_batch(ddl).map_err(sql_error)?;
    tx.pragma_update(None, "application_id", APP_ID)
        .map_err(sql_error)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(sql_error)?;
    tx.commit().map_err(sql_error)?;

    let bad: Option<String> = conn
        .query_row("PRAGMA foreign_key_check", [], |row| row.get(0))
        .optional()
        .map_err(sql_error)?;
    if let Some(table) = bad {
        return Err(StorageInitError::Invariant(table));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pragma(conn: &Connection, name: &str) -> i64 {
        conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn migrates_an_empty_file_to_v1_and_reopens_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");

        let conn = open_and_migrate(&path).unwrap();
        assert_eq!(pragma(&conn, "user_version"), SCHEMA_VERSION);
        assert_eq!(pragma(&conn, "application_id"), APP_ID);
        drop(conn);

        let conn = open_and_migrate(&path).unwrap();
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'clips'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1);
    }

    #[test]
    fn rejects_a_newer_schema_without_touching_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "user_version", 99).unwrap();
        }
        let error = open_and_migrate(&path).unwrap_err();
        assert!(matches!(
            error,
            StorageInitError::VersionTooNew { found: 99 }
        ));
        let conn = Connection::open(&path).unwrap();
        assert_eq!(pragma(&conn, "user_version"), 99);
    }

    #[test]
    fn rejects_a_foreign_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "application_id", 1234).unwrap();
        }
        let error = open_and_migrate(&path).unwrap_err();
        assert!(matches!(error, StorageInitError::NotOurs { found: 1234 }));
    }

    #[test]
    fn rejects_an_unversioned_database_that_already_has_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE notes (body TEXT);")
                .unwrap();
        }
        let error = open_and_migrate(&path).unwrap_err();
        assert!(matches!(error, StorageInitError::ForeignSchema));
        let conn = Connection::open(&path).unwrap();
        assert_eq!(pragma(&conn, "user_version"), 0);
        let clips: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'clips'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(clips, 0);
    }

    #[test]
    fn failed_migration_rolls_back_schema_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let mut conn = Connection::open(&path).unwrap();
        let error =
            migrate(&mut conn, "CREATE TABLE partial (x INTEGER); SELEC broken;").unwrap_err();
        assert!(matches!(error, StorageInitError::Sqlite(_)));
        assert_eq!(pragma(&conn, "user_version"), 0);
        assert_eq!(pragma(&conn, "application_id"), 0);
        let partial: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'partial'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(partial, 0);
    }

    #[test]
    fn rejects_a_read_only_file_without_modifying_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        drop(open_and_migrate(&path).unwrap());
        let before = std::fs::read(&path).unwrap();

        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions.clone()).unwrap();
        let result = open_and_migrate(&path);
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(&path, permissions).unwrap();

        assert!(matches!(result, Err(StorageInitError::ReadOnly)));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn reports_a_truncated_file_as_corrupt_and_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        drop(open_and_migrate(&path).unwrap());
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..512]).unwrap();

        let error = open_and_migrate(&path).unwrap_err();
        assert!(
            matches!(error, StorageInitError::Corrupt(_)),
            "unexpected error: {error}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), &bytes[..512]);
    }

    #[test]
    fn journal_path_appends_suffix() {
        assert_eq!(
            journal_path(Path::new(r"C:\data\history.sqlite3")),
            PathBuf::from(r"C:\data\history.sqlite3-journal")
        );
    }
}
