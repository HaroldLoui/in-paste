//! 所有 SQL 与行映射。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter,
};

use crate::core::model::classify_and_title;
use crate::core::{Content, ImageData, Item, Kind, MAX_ITEMS, hash_bytes};

use super::digest::{content_digest, path_utf16_units};
use super::{CaptureChange, CaptureOutcome};

const MAX_TEXT_UTF16_BYTES: usize = 2 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_IMAGE_DIM: u32 = 16384;
const MAX_IMAGE_PIXELS: u64 = 64_000_000;
const MAX_FILES: usize = 1000;
const MAX_TOTAL_BYTES: i64 = 256 * 1024 * 1024;

const SNAPSHOT_SQL: &str = "
SELECT id, kind, title, text_body, image_width, image_height, file_count,
       created_at_ms, updated_at_ms, pinned, activity_seq
FROM clips
ORDER BY pinned DESC, activity_seq DESC
LIMIT ?1";

const CANDIDATE_SQL: &str = "
SELECT id, kind, text_body, image_width, image_height, file_count
FROM clips
WHERE content_digest = ?1";

const PRUNE_SQL: &str = "
DELETE FROM clips
WHERE id IN (
    SELECT id FROM clips
    ORDER BY pinned DESC, activity_seq DESC
    LIMIT -1 OFFSET ?1
)
RETURNING id";

/// 子表与父行 kind 不匹配的记录（例如文本行挂着图片 BLOB）。
const ORPHAN_SQL: &str = "
SELECT c.id FROM clips c
WHERE (c.kind <> 'image' AND EXISTS (SELECT 1 FROM clip_images i WHERE i.clip_id = c.id))
   OR (c.kind <> 'file' AND EXISTS (SELECT 1 FROM clip_files f WHERE f.clip_id = c.id))";

pub struct LoadResult {
    pub items: Vec<Item>,
    /// 损坏而被跳过的记录。它们留在库里不自动删除，但写路径不再命中它们。
    pub skipped_ids: Vec<i64>,
    pub image_bytes: u64,
}

struct RawRow {
    id: i64,
    kind: String,
    title: String,
    text_body: Option<String>,
    image_width: Option<i64>,
    image_height: Option<i64>,
    file_count: Option<i64>,
    created_at_ms: i64,
    updated_at_ms: i64,
    pinned: i64,
    activity_seq: i64,
}

struct Row {
    id: i64,
    kind: Kind,
    title: String,
    text_body: Option<String>,
    image_width: Option<i64>,
    image_height: Option<i64>,
    file_count: Option<i64>,
    created_at: SystemTime,
    updated_at: SystemTime,
    pinned: bool,
    activity_seq: u64,
}

struct Candidate {
    id: i64,
    kind: String,
    text_body: Option<String>,
    image_width: Option<i64>,
    image_height: Option<i64>,
    file_count: Option<i64>,
}

pub fn load_snapshot(conn: &Connection) -> Result<LoadResult, rusqlite::Error> {
    let mut stmt = conn.prepare(SNAPSHOT_SQL)?;
    let raw = stmt
        .query_map(params![MAX_ITEMS as i64], |row| {
            Ok(RawRow {
                id: row.get(0)?,
                kind: row.get(1)?,
                title: row.get(2)?,
                text_body: row.get(3)?,
                image_width: row.get(4)?,
                image_height: row.get(5)?,
                file_count: row.get(6)?,
                created_at_ms: row.get(7)?,
                updated_at_ms: row.get(8)?,
                pinned: row.get(9)?,
                activity_seq: row.get(10)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let orphaned: HashSet<i64> = conn
        .prepare(ORPHAN_SQL)?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;

    let mut skipped = Vec::new();
    let mut rows = Vec::with_capacity(raw.len());
    for raw in raw {
        let id = raw.id;
        match validate_row(raw) {
            Some(row) if !orphaned.contains(&row.id) => rows.push(row),
            _ => skipped.push(id),
        }
    }

    let file_ids: Vec<i64> = rows
        .iter()
        .filter(|row| row.kind == Kind::File)
        .map(|row| row.id)
        .collect();
    let image_ids: Vec<i64> = rows
        .iter()
        .filter(|row| row.kind == Kind::Image)
        .map(|row| row.id)
        .collect();
    let files = load_file_paths(conn, &file_ids)?;
    let mut images = load_images(conn, &image_ids)?;

    let mut image_bytes = 0u64;
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row.id;
        let Some(content) = build_content(&row, &files, &mut images) else {
            skipped.push(id);
            continue;
        };
        let Ok(item_id) = u64::try_from(id) else {
            skipped.push(id);
            continue;
        };
        if let Content::Image(image) = &content {
            image_bytes += image.png.len() as u64;
        }
        items.push(Item {
            id: item_id,
            kind: row.kind,
            title: row.title,
            content,
            created_at: row.created_at,
            updated_at: row.updated_at,
            pinned: row.pinned,
            activity_seq: row.activity_seq,
        });
    }

    // SQL 已按显示顺序返回；History::replace 会再按同一规则排序。
    Ok(LoadResult {
        items,
        skipped_ids: skipped,
        image_bytes,
    })
}

fn build_content(
    row: &Row,
    files: &HashMap<i64, Vec<(i64, PathBuf)>>,
    images: &mut HashMap<i64, Vec<u8>>,
) -> Option<Content> {
    match row.kind {
        Kind::Text | Kind::Link => row
            .text_body
            .as_deref()
            .map(|text| Content::Text(Arc::from(text))),
        Kind::File => {
            let count = row
                .file_count
                .and_then(|count| usize::try_from(count).ok())?;
            let paths = files.get(&row.id)?;
            if paths.len() != count
                || paths
                    .iter()
                    .enumerate()
                    .any(|(position, (index, _))| *index != position as i64)
            {
                return None;
            }
            Some(Content::Files(
                paths.iter().map(|(_, path)| path.clone()).collect(),
            ))
        }
        Kind::Image => {
            let width = row
                .image_width
                .and_then(|value| u32::try_from(value).ok())?;
            let height = row
                .image_height
                .and_then(|value| u32::try_from(value).ok())?;
            if width == 0
                || height == 0
                || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
                || width > MAX_IMAGE_DIM
                || height > MAX_IMAGE_DIM
            {
                return None;
            }
            // 取走所有权，避免加载时每张图多复制一份。
            let png = images.remove(&row.id)?;
            if png.len() > MAX_IMAGE_BYTES {
                return None;
            }
            Some(Content::Image(ImageData {
                hash: hash_bytes(&png),
                width,
                height,
                png: Arc::from(png),
            }))
        }
    }
}

fn validate_row(raw: RawRow) -> Option<Row> {
    if raw.id <= 0 {
        return None;
    }
    let kind = match raw.kind.as_str() {
        "text" => Kind::Text,
        "link" => Kind::Link,
        "image" => Kind::Image,
        "file" => Kind::File,
        _ => return None,
    };
    let created_at = system_time_from_ms(raw.created_at_ms)?;
    let updated_at = system_time_from_ms(raw.updated_at_ms)?;
    let activity_seq = u64::try_from(raw.activity_seq)
        .ok()
        .filter(|seq| *seq > 0)?;
    let pinned = match raw.pinned {
        0 => false,
        1 => true,
        _ => return None,
    };
    match kind {
        Kind::Text | Kind::Link if raw.text_body.is_none() => return None,
        Kind::Image if raw.image_width.is_none() || raw.image_height.is_none() => return None,
        Kind::File if raw.file_count.is_none() => return None,
        _ => {}
    }
    Some(Row {
        id: raw.id,
        kind,
        title: raw.title,
        text_body: raw.text_body,
        image_width: raw.image_width,
        image_height: raw.image_height,
        file_count: raw.file_count,
        created_at,
        updated_at,
        pinned,
        activity_seq,
    })
}

fn load_file_paths(
    conn: &Connection,
    ids: &[i64],
) -> Result<HashMap<i64, Vec<(i64, PathBuf)>>, rusqlite::Error> {
    let mut result: HashMap<i64, Vec<(i64, PathBuf)>> = HashMap::new();
    for chunk in ids.chunks(500) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT clip_id, position, path_utf16le
             FROM clip_files
             WHERE clip_id IN ({})
             ORDER BY clip_id, position",
            placeholders(chunk.len())
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })?;
        for row in rows {
            let (clip_id, position, bytes) = row?;
            let Some(path) = decode_path(&bytes) else {
                continue;
            };
            result.entry(clip_id).or_default().push((position, path));
        }
    }
    Ok(result)
}

fn load_images(conn: &Connection, ids: &[i64]) -> Result<HashMap<i64, Vec<u8>>, rusqlite::Error> {
    let mut result = HashMap::new();
    for chunk in ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT clip_id, png FROM clip_images WHERE clip_id IN ({})",
            placeholders(chunk.len())
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        for row in rows {
            let (clip_id, png) = row?;
            if !png.is_empty() {
                result.insert(clip_id, png);
            }
        }
    }
    Ok(result)
}

fn placeholders(count: usize) -> String {
    std::iter::repeat_n("?", count)
        .collect::<Vec<_>>()
        .join(",")
}

fn decode_path(bytes: &[u8]) -> Option<PathBuf> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_le_bytes(*chunk))
        .collect();
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        Some(PathBuf::from(std::ffi::OsString::from_wide(&units)))
    }
    #[cfg(not(windows))]
    {
        Some(PathBuf::from(String::from_utf16_lossy(&units)))
    }
}

fn encode_path(path: &std::path::Path) -> Vec<u8> {
    path_utf16_units(path)
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// 校验上限并在事务外计算摘要；失败时返回给用户看的原因。
/// 先校验再算摘要，超限内容不会白算一次 SHA-256。
pub fn prepare_capture(content: &Content) -> Result<[u8; 32], String> {
    validate_content(content)?;
    Ok(content_digest(content))
}

/// 不落库的采集结果。
pub fn rejected(message: String) -> CaptureOutcome {
    CaptureOutcome {
        change: None,
        evicted: Vec::new(),
        error: Some(message),
    }
}

/// 写入已经通过 [`prepare_capture`] 的内容。
///
/// `hidden` 是加载时因损坏被跳过的记录：界面上没有它们，命中它们会让新复制的内容“消失”，
/// 所以去重时忽略，改为插入一条新记录。
pub fn capture(
    conn: &mut Connection,
    content: &Content,
    digest: &[u8; 32],
    hidden: &HashSet<i64>,
) -> Result<CaptureOutcome, rusqlite::Error> {
    let byte_size = i64::try_from(content.byte_size()).unwrap_or(i64::MAX);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    for candidate in candidates(&tx, digest)? {
        if hidden.contains(&candidate.id) {
            continue;
        }
        if matches_candidate(&tx, &candidate, content)? {
            let activity_seq = next_activity_seq(&tx)?;
            let now = unix_ms_now();
            tx.execute(
                "UPDATE clips SET updated_at_ms = ?2, activity_seq = ?3 WHERE id = ?1",
                params![candidate.id, now, activity_seq],
            )?;
            tx.commit()?;
            return Ok(CaptureOutcome {
                change: Some(CaptureChange::Touched {
                    id: u64::try_from(candidate.id).unwrap_or(0),
                    updated_at: system_time_from_ms(now).unwrap_or(UNIX_EPOCH),
                    activity_seq: u64::try_from(activity_seq).unwrap_or(0),
                }),
                evicted: Vec::new(),
                error: None,
            });
        }
    }

    let mut evicted = Vec::new();
    if !evict_for_quota(&tx, byte_size, &mut evicted)? {
        drop(tx);
        return Ok(CaptureOutcome {
            change: None,
            evicted: Vec::new(),
            error: Some("历史记录已超过 256 MiB 配额，且没有可淘汰的未置顶记录".to_owned()),
        });
    }

    let activity_seq = next_activity_seq(&tx)?;
    let now = unix_ms_now();
    let (kind, title) = classify_and_title(content);
    let id = insert_clip(
        &tx,
        NewClip {
            content,
            digest,
            kind,
            title: &title,
            byte_size,
            now,
            activity_seq,
        },
    )?;

    let pruned = prune_over_limit(&tx)?;
    evicted.extend(pruned);

    let inserted_id = u64::try_from(id).unwrap_or(0);
    let change = if evicted.contains(&inserted_id) {
        None
    } else {
        Some(CaptureChange::Inserted(Item {
            id: inserted_id,
            kind,
            title,
            content: content.clone(),
            created_at: system_time_from_ms(now).unwrap_or(UNIX_EPOCH),
            updated_at: system_time_from_ms(now).unwrap_or(UNIX_EPOCH),
            pinned: false,
            activity_seq: u64::try_from(activity_seq).unwrap_or(0),
        }))
    };
    tx.commit()?;
    Ok(CaptureOutcome {
        change,
        evicted,
        error: None,
    })
}

fn validate_content(content: &Content) -> Result<(), String> {
    if content.is_empty() {
        return Err("内容为空，未保存".to_owned());
    }
    match content {
        Content::Text(text) => {
            if text.contains('\0') {
                return Err("文本含有空字符，未保存".to_owned());
            }
            // 与回写剪贴板时一致：CF_UNICODETEXT 带结尾 NUL。
            if (text.encode_utf16().count() + 1) * 2 > MAX_TEXT_UTF16_BYTES {
                return Err("文本超过 2 MiB，未保存".to_owned());
            }
        }
        Content::Image(image) => {
            if image.png.len() > MAX_IMAGE_BYTES {
                return Err("图片超过 16 MiB，未保存".to_owned());
            }
            if image.width == 0
                || image.height == 0
                || image.width > MAX_IMAGE_DIM
                || image.height > MAX_IMAGE_DIM
                || u64::from(image.width) * u64::from(image.height) > MAX_IMAGE_PIXELS
            {
                return Err("图片尺寸无效或过大，未保存".to_owned());
            }
        }
        Content::Files(files) => {
            if files.len() > MAX_FILES {
                return Err(format!("文件超过 {MAX_FILES} 个，未保存"));
            }
            if files.iter().any(|path| path.as_os_str().is_empty()) {
                return Err("文件路径为空，未保存".to_owned());
            }
        }
    }
    Ok(())
}

fn candidates(tx: &Transaction<'_>, digest: &[u8; 32]) -> Result<Vec<Candidate>, rusqlite::Error> {
    let mut stmt = tx.prepare_cached(CANDIDATE_SQL)?;
    let rows = stmt.query_map(params![digest.as_slice()], |row| {
        Ok(Candidate {
            id: row.get(0)?,
            kind: row.get(1)?,
            text_body: row.get(2)?,
            image_width: row.get(3)?,
            image_height: row.get(4)?,
            file_count: row.get(5)?,
        })
    })?;
    rows.collect()
}

fn matches_candidate(
    tx: &Transaction<'_>,
    candidate: &Candidate,
    content: &Content,
) -> Result<bool, rusqlite::Error> {
    match content {
        Content::Text(text) => Ok(matches!(candidate.kind.as_str(), "text" | "link")
            && candidate.text_body.as_deref() == Some(text.as_ref())),
        Content::Image(image) => {
            if candidate.kind != "image"
                || candidate.image_width != Some(i64::from(image.width))
                || candidate.image_height != Some(i64::from(image.height))
            {
                return Ok(false);
            }
            let png: Option<Vec<u8>> = tx
                .query_row(
                    "SELECT png FROM clip_images WHERE clip_id = ?1",
                    params![candidate.id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(png.as_deref() == Some(image.png.as_ref()))
        }
        Content::Files(files) => {
            if candidate.kind != "file" || candidate.file_count != i64::try_from(files.len()).ok() {
                return Ok(false);
            }
            let mut stmt = tx.prepare_cached(
                "SELECT path_utf16le FROM clip_files WHERE clip_id = ?1 ORDER BY position",
            )?;
            let rows = stmt.query_map(params![candidate.id], |row| row.get::<_, Vec<u8>>(0))?;
            let mut index = 0usize;
            for row in rows {
                let bytes = row?;
                let Some(path) = decode_path(&bytes) else {
                    return Ok(false);
                };
                if files.get(index) != Some(&path) {
                    return Ok(false);
                }
                index += 1;
            }
            Ok(index == files.len())
        }
    }
}

fn total_bytes(tx: &Transaction<'_>) -> Result<i64, rusqlite::Error> {
    tx.query_row("SELECT COALESCE(SUM(byte_size), 0) FROM clips", [], |row| {
        row.get(0)
    })
}

/// 返回 `false` 表示即便淘汰全部未置顶记录也不够，调用方应回滚并拒绝采集。
fn evict_for_quota(
    tx: &Transaction<'_>,
    incoming: i64,
    evicted: &mut Vec<u64>,
) -> Result<bool, rusqlite::Error> {
    let total = total_bytes(tx)?;
    if total.saturating_add(incoming) <= MAX_TOTAL_BYTES {
        return Ok(true);
    }

    let mut stmt = tx.prepare_cached(
        "SELECT id, byte_size FROM clips WHERE pinned = 0 ORDER BY activity_seq ASC",
    )?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let unpinned_total: i64 = rows.iter().map(|(_, size)| *size).sum();
    if total
        .saturating_sub(unpinned_total)
        .saturating_add(incoming)
        > MAX_TOTAL_BYTES
    {
        // 全部未置顶记录都淘汰也不够时，拒绝本次采集；事务随 drop 回滚。
        return Ok(false);
    }

    let mut remaining = total;
    for (id, size) in rows {
        if remaining.saturating_add(incoming) <= MAX_TOTAL_BYTES {
            break;
        }
        tx.execute("DELETE FROM clips WHERE id = ?1", params![id])?;
        remaining = remaining.saturating_sub(size);
        if let Ok(id) = u64::try_from(id) {
            evicted.push(id);
        }
    }
    Ok(true)
}

fn next_activity_seq(tx: &Transaction<'_>) -> Result<i64, rusqlite::Error> {
    tx.query_row(
        "SELECT COALESCE(MAX(activity_seq), 0) + 1 FROM clips",
        [],
        |row| row.get(0),
    )
}

struct NewClip<'a> {
    content: &'a Content,
    digest: &'a [u8; 32],
    kind: Kind,
    title: &'a str,
    byte_size: i64,
    now: i64,
    activity_seq: i64,
}

fn insert_clip(tx: &Transaction<'_>, clip: NewClip<'_>) -> Result<i64, rusqlite::Error> {
    let NewClip {
        content,
        digest,
        kind,
        title,
        byte_size,
        now,
        activity_seq,
    } = clip;
    let digest = digest.as_slice();
    match content {
        Content::Text(text) => {
            let kind = if kind == Kind::Link { "link" } else { "text" };
            tx.query_row(
                "INSERT INTO clips
                    (kind, title, text_body, content_digest, byte_size,
                     created_at_ms, updated_at_ms, activity_seq)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7)
                 RETURNING id",
                params![
                    kind,
                    title,
                    text.as_ref(),
                    digest,
                    byte_size,
                    now,
                    activity_seq
                ],
                |row| row.get(0),
            )
        }
        Content::Image(image) => {
            let id: i64 = tx.query_row(
                "INSERT INTO clips
                    (kind, title, content_digest, byte_size, image_width, image_height,
                     created_at_ms, updated_at_ms, activity_seq)
                 VALUES ('image', ?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7)
                 RETURNING id",
                params![
                    title,
                    digest,
                    byte_size,
                    image.width,
                    image.height,
                    now,
                    activity_seq
                ],
                |row| row.get(0),
            )?;
            tx.execute(
                "INSERT INTO clip_images (clip_id, png) VALUES (?1, ?2)",
                params![id, image.png.as_ref()],
            )?;
            Ok(id)
        }
        Content::Files(files) => {
            let id: i64 = tx.query_row(
                "INSERT INTO clips
                    (kind, title, content_digest, byte_size, file_count,
                     created_at_ms, updated_at_ms, activity_seq)
                 VALUES ('file', ?1, ?2, ?3, ?4, ?5, ?5, ?6)
                 RETURNING id",
                params![
                    title,
                    digest,
                    byte_size,
                    files.len() as i64,
                    now,
                    activity_seq
                ],
                |row| row.get(0),
            )?;
            let mut stmt = tx.prepare_cached(
                "INSERT INTO clip_files (clip_id, position, path_utf16le) VALUES (?1, ?2, ?3)",
            )?;
            for (position, path) in files.iter().enumerate() {
                stmt.execute(params![id, position as i64, encode_path(path)])?;
            }
            Ok(id)
        }
    }
}

fn prune_over_limit(tx: &Transaction<'_>) -> Result<Vec<u64>, rusqlite::Error> {
    let mut stmt = tx.prepare_cached(PRUNE_SQL)?;
    let ids = stmt
        .query_map(params![MAX_ITEMS as i64], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids
        .into_iter()
        .filter_map(|id| u64::try_from(id).ok())
        .collect())
}

#[derive(Debug)]
pub struct TouchResult {
    pub found: bool,
    pub updated_at: SystemTime,
    pub activity_seq: u64,
}

pub fn touch(conn: &mut Connection, id: u64) -> Result<TouchResult, rusqlite::Error> {
    let ok_id = i64::try_from(id).ok();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let activity_seq = next_activity_seq(&tx)?;
    let now = unix_ms_now();
    let changed = match ok_id {
        Some(id) => tx.execute(
            "UPDATE clips SET updated_at_ms = ?2, activity_seq = ?3 WHERE id = ?1",
            params![id, now, activity_seq],
        )?,
        None => 0,
    };
    tx.commit()?;
    Ok(TouchResult {
        found: changed > 0,
        updated_at: system_time_from_ms(now).unwrap_or(UNIX_EPOCH),
        activity_seq: if changed > 0 {
            u64::try_from(activity_seq).unwrap_or(0)
        } else {
            0
        },
    })
}

pub fn set_pinned(conn: &Connection, id: u64, pinned: bool) -> Result<bool, rusqlite::Error> {
    let Ok(id) = i64::try_from(id) else {
        return Ok(false);
    };
    let changed = conn.execute(
        "UPDATE clips SET pinned = ?2 WHERE id = ?1",
        params![id, if pinned { 1i64 } else { 0i64 }],
    )?;
    Ok(changed > 0)
}

pub fn delete(conn: &Connection, id: u64) -> Result<bool, rusqlite::Error> {
    let Ok(id) = i64::try_from(id) else {
        return Ok(false);
    };
    let changed = conn.execute("DELETE FROM clips WHERE id = ?1", params![id])?;
    Ok(changed > 0)
}

pub fn clear(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute("DELETE FROM clips", [])?;
    Ok(())
}

/// 磁盘写满时腾地方：从最旧的未置顶记录开始删，直到释放 `at_least` 字节（至少一条）。
/// 删除后的页面进入 freelist，紧接着的重试可以复用它们。
pub fn evict_for_space(conn: &mut Connection, at_least: u64) -> Result<Vec<u64>, rusqlite::Error> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let rows = tx
        .prepare_cached(
            "SELECT id, byte_size FROM clips WHERE pinned = 0 ORDER BY activity_seq ASC",
        )?
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut freed = 0u64;
    let mut evicted = Vec::new();
    for (id, size) in rows {
        if !evicted.is_empty() && freed >= at_least {
            break;
        }
        tx.execute("DELETE FROM clips WHERE id = ?1", params![id])?;
        freed = freed.saturating_add(u64::try_from(size).unwrap_or(0));
        if let Ok(id) = u64::try_from(id) {
            evicted.push(id);
        }
    }
    tx.commit()?;
    Ok(evicted)
}

/// 非正常退出后的廉价检查；`None` 表示正常。不验证唯一约束和索引内容。
pub fn health_check(conn: &Connection) -> Result<Option<String>, rusqlite::Error> {
    let problems = conn
        .prepare("PRAGMA quick_check")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if problems.len() != 1 || problems[0] != "ok" {
        return Ok(Some(format!(
            "quick_check 报告 {} 个问题：{}",
            problems.len(),
            problems.first().map(String::as_str).unwrap_or("未知")
        )));
    }
    let foreign: Option<String> = conn
        .query_row("PRAGMA foreign_key_check", [], |row| row.get(0))
        .optional()?;
    Ok(foreign.map(|table| format!("外键检查失败：{table}")))
}

fn system_time_from_ms(ms: i64) -> Option<SystemTime> {
    let ms = u64::try_from(ms).ok()?;
    UNIX_EPOCH.checked_add(Duration::from_millis(ms))
}

fn unix_ms_now() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::db;

    fn text(value: &str) -> Content {
        Content::Text(Arc::from(value))
    }

    fn open() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let conn = db::open_and_migrate(&path).unwrap();
        (dir, conn)
    }

    fn capture(conn: &mut Connection, content: &Content) -> CaptureOutcome {
        capture_hiding(conn, content, &HashSet::new())
    }

    fn capture_hiding(
        conn: &mut Connection,
        content: &Content,
        hidden: &HashSet<i64>,
    ) -> CaptureOutcome {
        match prepare_capture(content) {
            Ok(digest) => super::capture(conn, content, &digest, hidden).unwrap(),
            Err(message) => rejected(message),
        }
    }

    fn inserted_id(outcome: CaptureOutcome) -> u64 {
        match outcome.change {
            Some(CaptureChange::Inserted(item)) => item.id,
            other => panic!("expected insert, got {other:?}"),
        }
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn round_trips_text_files_and_images() {
        let (_dir, mut conn) = open();
        let text_content = text("  第一行\r\n第二行  ");
        let files = Content::Files(vec![
            PathBuf::from(r"C:\docs\报告.txt"),
            PathBuf::from(r"C:\docs\a.rs"),
        ]);
        let png = vec![1u8, 2, 3, 4, 5];
        let image = Content::Image(ImageData {
            hash: hash_bytes(&png),
            width: 2,
            height: 2,
            png: Arc::from(png.clone()),
        });

        let text_outcome = capture(&mut conn, &text_content);
        let files_outcome = capture(&mut conn, &files);
        let image_outcome = capture(&mut conn, &image);
        assert!(text_outcome.change.is_some());
        assert!(files_outcome.change.is_some());
        assert!(image_outcome.change.is_some());

        let loaded = load_snapshot(&conn).unwrap();
        assert!(loaded.skipped_ids.is_empty());
        assert_eq!(loaded.image_bytes, 5);
        assert_eq!(loaded.items.len(), 3);
        let kinds: Vec<Kind> = loaded.items.iter().map(|item| item.kind).collect();
        assert!(kinds.contains(&Kind::Text));
        assert!(kinds.contains(&Kind::File));
        assert!(kinds.contains(&Kind::Image));
        let loaded_text = loaded
            .items
            .iter()
            .find(|item| item.kind == Kind::Text)
            .unwrap();
        assert_eq!(loaded_text.content, text_content);
        let loaded_files = loaded
            .items
            .iter()
            .find(|item| item.kind == Kind::File)
            .unwrap();
        assert_eq!(loaded_files.content, files);
        let loaded_image = loaded
            .items
            .iter()
            .find(|item| item.kind == Kind::Image)
            .unwrap();
        assert_eq!(loaded_image.content, image);
    }

    #[test]
    fn dedup_updates_activity_and_preserves_id_created_and_pin() {
        let (_dir, mut conn) = open();
        let content = text("same");
        let outcome = capture(&mut conn, &content);
        let id = match outcome.change.unwrap() {
            CaptureChange::Inserted(item) => item.id,
            _ => panic!("expected insert"),
        };
        let created: i64 = conn
            .query_row(
                "SELECT created_at_ms FROM clips WHERE id = ?1",
                params![id as i64],
                |row| row.get(0),
            )
            .unwrap();
        assert!(set_pinned(&conn, id, true).unwrap());
        let first_seq: i64 = conn
            .query_row(
                "SELECT activity_seq FROM clips WHERE id = ?1",
                params![id as i64],
                |row| row.get(0),
            )
            .unwrap();

        let outcome = capture(&mut conn, &content);
        assert!(matches!(
            outcome.change,
            Some(CaptureChange::Touched { id: touched, .. }) if touched == id
        ));
        let (second_seq, pinned, created_after): (i64, i64, i64) = conn
            .query_row(
                "SELECT activity_seq, pinned, created_at_ms FROM clips WHERE id = ?1",
                params![id as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert!(second_seq > first_seq);
        assert_eq!(pinned, 1);
        assert_eq!(created_after, created);
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM clips", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn prunes_to_max_items_and_keeps_pins() {
        let (_dir, mut conn) = open();
        let pinned = capture(&mut conn, &text("pinned"));
        let pinned_id = match pinned.change.unwrap() {
            CaptureChange::Inserted(item) => item.id,
            _ => panic!("expected insert"),
        };
        assert!(set_pinned(&conn, pinned_id, true).unwrap());
        for i in 0..MAX_ITEMS {
            capture(&mut conn, &text(&i.to_string()));
        }
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM clips", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count as usize, MAX_ITEMS);
        let pinned_still: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM clips WHERE id = ?1 AND pinned = 1",
                params![pinned_id as i64],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pinned_still, 1);

        // 全部置顶时，新来的未置顶记录会被同一次事务立即淘汰。
        assert!(clear(&conn).is_ok());
        for i in 0..MAX_ITEMS {
            capture(&mut conn, &text(&format!("pinned-{i}")));
        }
        conn.execute("UPDATE clips SET pinned = 1", []).unwrap();
        let outcome = capture(&mut conn, &text("new-unpinned"));
        assert!(outcome.change.is_none());
        assert_eq!(outcome.evicted.len(), 1);
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM clips", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count as usize, MAX_ITEMS);
    }

    #[test]
    fn touch_set_pin_delete_and_clear_are_idempotent() {
        let (_dir, mut conn) = open();
        let outcome = capture(&mut conn, &text("one"));
        let id = match outcome.change.unwrap() {
            CaptureChange::Inserted(item) => item.id,
            _ => panic!("expected insert"),
        };
        assert!(touch(&mut conn, id).unwrap().found);
        assert!(!touch(&mut conn, u64::MAX).unwrap().found);
        assert!(set_pinned(&conn, id, true).unwrap());
        assert!(!set_pinned(&conn, u64::MAX, true).unwrap());
        assert!(delete(&conn, id).unwrap());
        assert!(!delete(&conn, id).unwrap());
        clear(&conn).unwrap();
    }

    #[test]
    fn cascade_and_sequence_survive_clear() {
        let (_dir, mut conn) = open();
        let files = Content::Files(vec![PathBuf::from(r"C:\a.txt")]);
        let outcome = capture(&mut conn, &files);
        let id = match outcome.change.unwrap() {
            CaptureChange::Inserted(item) => item.id,
            _ => panic!("expected insert"),
        };
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM clip_files", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert!(delete(&conn, id).unwrap());
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM clip_files", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );

        clear(&conn).unwrap();
        let outcome = capture(&mut conn, &text("after clear"));
        let new_id = match outcome.change.unwrap() {
            CaptureChange::Inserted(item) => item.id,
            _ => panic!("expected insert"),
        };
        assert!(new_id > id);
    }

    #[test]
    fn rejects_oversized_content_without_writing() {
        let (_dir, mut conn) = open();
        let oversized = text(&"a".repeat(MAX_TEXT_UTF16_BYTES / 2 + 1));
        let outcome = capture(&mut conn, &oversized);
        assert!(outcome.error.is_some());
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM clips", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn quota_evicts_unpinned_but_rejects_when_everything_is_pinned() {
        let (_dir, mut conn) = open();
        conn.execute(
            "INSERT INTO clips
                (kind, title, text_body, content_digest, byte_size,
                 created_at_ms, updated_at_ms, activity_seq, pinned)
             VALUES ('text', 'huge', 'huge', zeroblob(32), ?1, 1, 1, 1, 0)",
            params![MAX_TOTAL_BYTES],
        )
        .unwrap();
        let outcome = capture(&mut conn, &text("new"));
        assert!(outcome.error.is_none());
        assert_eq!(outcome.evicted, vec![1]);

        clear(&conn).unwrap();
        conn.execute(
            "INSERT INTO clips
                (kind, title, text_body, content_digest, byte_size,
                 created_at_ms, updated_at_ms, activity_seq, pinned)
             VALUES ('text', 'huge', 'huge', zeroblob(32), ?1, 1, 1, 2, 1)",
            params![MAX_TOTAL_BYTES],
        )
        .unwrap();
        let outcome = capture(&mut conn, &text("rejected"));
        assert!(outcome.error.is_some());
        assert!(outcome.change.is_none());
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM clips", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn loads_and_skips_a_missing_image_blob() {
        let (_dir, mut conn) = open();
        let png = vec![1u8, 2, 3];
        let image = Content::Image(ImageData {
            hash: hash_bytes(&png),
            width: 1,
            height: 1,
            png: Arc::from(png),
        });
        let outcome = capture(&mut conn, &image);
        let id = match outcome.change.unwrap() {
            CaptureChange::Inserted(item) => item.id,
            _ => panic!("expected insert"),
        };
        conn.execute(
            "DELETE FROM clip_images WHERE clip_id = ?1",
            params![id as i64],
        )
        .unwrap();
        let loaded = load_snapshot(&conn).unwrap();
        assert_eq!(loaded.items.len(), 0);
        assert_eq!(loaded.skipped_ids, vec![id as i64]);
    }

    #[test]
    fn rapid_operations_are_ordered_by_activity_seq() {
        let (_dir, mut conn) = open();
        // 同一毫秒内连续写入：顺序只能由 activity_seq 决定。
        let a = inserted_id(capture(&mut conn, &text("a")));
        let b = inserted_id(capture(&mut conn, &text("b")));
        let c = inserted_id(capture(&mut conn, &text("c")));
        let order = |conn: &Connection| -> Vec<u64> {
            load_snapshot(conn)
                .unwrap()
                .items
                .iter()
                .map(|item| item.id)
                .collect()
        };
        assert_eq!(order(&conn), vec![c, b, a]);

        assert!(touch(&mut conn, a).unwrap().found);
        assert_eq!(order(&conn), vec![a, c, b]);

        // 置顶 b 后它在最前；取消置顶回到原来的活跃位置。
        assert!(set_pinned(&conn, b, true).unwrap());
        assert_eq!(order(&conn), vec![b, a, c]);
        assert!(set_pinned(&conn, b, false).unwrap());
        assert_eq!(order(&conn), vec![a, c, b]);

        let seqs: Vec<u64> = load_snapshot(&conn)
            .unwrap()
            .items
            .iter()
            .map(|item| item.activity_seq)
            .collect();
        assert!(seqs.windows(2).all(|pair| pair[0] > pair[1]));
    }

    #[test]
    fn skips_files_with_missing_positions_and_rows_with_foreign_blobs() {
        let (_dir, mut conn) = open();
        let files = Content::Files(vec![PathBuf::from(r"C:\a"), PathBuf::from(r"C:\b")]);
        let file_id = inserted_id(capture(&mut conn, &files));
        conn.execute(
            "UPDATE clip_files SET position = 2 WHERE clip_id = ?1 AND position = 1",
            params![file_id as i64],
        )
        .unwrap();

        let text_id = inserted_id(capture(&mut conn, &text("plain")));
        conn.execute(
            "INSERT INTO clip_images (clip_id, png) VALUES (?1, x'01')",
            params![text_id as i64],
        )
        .unwrap();

        let good_id = inserted_id(capture(&mut conn, &text("good")));
        let loaded = load_snapshot(&conn).unwrap();
        assert_eq!(
            loaded.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            vec![good_id]
        );
        let mut skipped = loaded.skipped_ids.clone();
        skipped.sort_unstable();
        assert_eq!(skipped, vec![file_id as i64, text_id as i64]);
    }

    #[test]
    fn capture_ignores_hidden_duplicates_and_inserts_a_visible_record() {
        let (_dir, mut conn) = open();
        let content = text("same");
        let broken = inserted_id(capture(&mut conn, &content));
        conn.execute(
            "UPDATE clips SET created_at_ms = -1 WHERE id = ?1",
            params![broken as i64],
        )
        .unwrap();
        let loaded = load_snapshot(&conn).unwrap();
        assert_eq!(loaded.skipped_ids, vec![broken as i64]);
        let hidden: HashSet<i64> = loaded.skipped_ids.into_iter().collect();

        let fresh = inserted_id(capture_hiding(&mut conn, &content, &hidden));
        assert_ne!(fresh, broken);
        let visible = load_snapshot(&conn).unwrap();
        assert_eq!(visible.items.len(), 1);
        assert_eq!(visible.items[0].id, fresh);
    }

    #[test]
    fn text_limit_counts_the_clipboard_terminator() {
        let (_dir, mut conn) = open();
        let max_units = MAX_TEXT_UTF16_BYTES / 2 - 1;
        assert!(
            capture(&mut conn, &text(&"a".repeat(max_units)))
                .error
                .is_none()
        );
        assert!(
            capture(&mut conn, &text(&"b".repeat(max_units + 1)))
                .error
                .is_some()
        );
    }

    #[test]
    fn evict_for_space_removes_oldest_unpinned_until_enough_is_freed() {
        let (_dir, mut conn) = open();
        let pinned = inserted_id(capture(&mut conn, &text("pinned")));
        assert!(set_pinned(&conn, pinned, true).unwrap());
        let old = inserted_id(capture(&mut conn, &text("1234")));
        let middle = inserted_id(capture(&mut conn, &text("5678")));
        let newest = inserted_id(capture(&mut conn, &text("newest")));

        assert_eq!(evict_for_space(&mut conn, 0).unwrap(), vec![old]);
        assert_eq!(evict_for_space(&mut conn, 5).unwrap(), vec![middle, newest]);
        assert!(evict_for_space(&mut conn, 1).unwrap().is_empty());
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM clips"), 1);
    }

    #[test]
    fn health_check_passes_on_a_fresh_database() {
        let (_dir, mut conn) = open();
        capture(&mut conn, &text("ok"));
        assert_eq!(health_check(&conn).unwrap(), None);
    }
}
