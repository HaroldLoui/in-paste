//! 剪贴板记录模型、分类、搜索过滤与内存历史。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

pub const MAX_ITEMS: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Link,
    Image,
    File,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "文本",
            Self::Link => "链接",
            Self::Image => "图片",
            Self::File => "文件",
        }
    }

    pub fn matches_tab(self, tab: usize) -> bool {
        match tab {
            1 => self == Self::Text,
            2 => self == Self::Image,
            3 => self == Self::File,
            4 => self == Self::Link,
            _ => true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageData {
    pub hash: u64,
    pub width: u32,
    pub height: u32,
    /// PNG 编码字节。
    pub png: Arc<[u8]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    /// 保留剪贴板原文，包含换行和首尾空白。
    Text(Arc<str>),
    Files(Vec<PathBuf>),
    Image(ImageData),
}

impl Content {
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Text(text) => text.is_empty(),
            Self::Files(files) => files.is_empty(),
            Self::Image(image) => image.png.is_empty() || image.width == 0 || image.height == 0,
        }
    }

    /// 内容在存储层占用的近似字节数（不包含行、索引和页面开销）。
    pub fn byte_size(&self) -> u64 {
        match self {
            Self::Text(text) => text.len() as u64,
            Self::Files(files) => files
                .iter()
                .map(|path| path_utf16_len(path) as u64 * 2)
                .sum(),
            Self::Image(image) => image.png.len() as u64,
        }
    }
}

fn path_utf16_len(path: &Path) -> usize {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str().encode_wide().count()
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().len()
    }
}

/// FNV-1a 64 位哈希，用于图片去重和资产标识。
pub fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub id: u64,
    pub kind: Kind,
    pub title: String,
    pub content: Content,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
    pub pinned: bool,
    /// 单调活跃序：排序只依赖它，避免同一毫秒内多次操作或时钟回拨导致顺序漂移。
    pub activity_seq: u64,
}

impl Item {
    pub fn is_pdf(&self) -> bool {
        matches!(
            &self.content,
            Content::Files(files)
                if !files.is_empty()
                    && files.iter().all(|path| {
                        path.extension()
                            .and_then(|ext| ext.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
                    })
        )
    }

    pub fn matches_query(&self, query: &str) -> bool {
        if query.is_empty()
            || self.title.to_lowercase().contains(query)
            || self.kind.label().contains(query)
        {
            return true;
        }
        match &self.content {
            Content::Text(text) => text.to_lowercase().contains(query),
            Content::Files(files) => files
                .iter()
                .any(|path| path.to_string_lossy().to_lowercase().contains(query)),
            Content::Image(image) => format!(
                "{}x{} {}×{}",
                image.width, image.height, image.width, image.height
            )
            .contains(query),
        }
    }

    pub fn meta(&self) -> String {
        let time = relative_time(self.updated_at);
        match &self.content {
            Content::Text(_) => time,
            Content::Files(files) => format!("{time} · {} 个文件", files.len()),
            Content::Image(image) => {
                format!(
                    "{time} · {}×{} · {}",
                    image.width,
                    image.height,
                    format_bytes(image.png.len())
                )
            }
        }
    }
}

#[derive(Default)]
pub struct History {
    pub items: Vec<Item>,
    next_id: u64,
    next_seq: u64,
}

impl History {
    pub fn capture(&mut self, content: Content) {
        if content.is_empty() {
            return;
        }
        let now = SystemTime::now();
        let activity_seq = self.allocate_seq();
        if let Some(item) = self.items.iter_mut().find(|item| item.content == content) {
            item.updated_at = now;
            item.activity_seq = activity_seq;
        } else {
            self.next_id += 1;
            let (kind, title) = classify_and_title(&content);
            self.items.push(Item {
                id: self.next_id,
                kind,
                title,
                content,
                created_at: now,
                updated_at: now,
                pinned: false,
                activity_seq,
            });
        }
        self.sort();
        self.items.truncate(MAX_ITEMS);
    }

    /// 用数据库快照替换内存列表，并把 id / 活跃序游标推到已有最大值之后。
    pub fn replace(&mut self, mut items: Vec<Item>) {
        self.next_id = self
            .next_id
            .max(items.iter().map(|item| item.id).max().unwrap_or(0));
        self.next_seq = self.next_seq.max(
            items
                .iter()
                .map(|item| item.activity_seq)
                .max()
                .unwrap_or(0),
        );
        items.sort_by_key(sort_key);
        self.items = items;
    }

    /// 应用存储线程已经提交的新记录；id 和活跃序由存储分配。
    pub fn insert_committed(&mut self, item: Item) {
        self.next_id = self.next_id.max(item.id);
        self.next_seq = self.next_seq.max(item.activity_seq);
        self.items.push(item);
        self.sort();
        self.items.truncate(MAX_ITEMS);
    }

    /// 应用存储线程已经提交的活跃时间更新。
    pub fn apply_touch(&mut self, id: u64, activity_seq: u64, updated_at: SystemTime) {
        if let Some(item) = self.items.iter_mut().find(|item| item.id == id) {
            item.activity_seq = activity_seq;
            item.updated_at = updated_at;
        }
        self.next_seq = self.next_seq.max(activity_seq);
        self.sort();
    }

    pub fn set_pinned(&mut self, id: u64, pinned: bool) {
        if let Some(item) = self.items.iter_mut().find(|item| item.id == id) {
            item.pinned = pinned;
        }
        self.sort();
    }

    pub fn remove(&mut self, id: u64) {
        self.items.retain(|item| item.id != id);
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    fn allocate_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }

    fn sort(&mut self) {
        self.items.sort_by_key(sort_key);
    }
}

fn sort_key(item: &Item) -> (std::cmp::Reverse<bool>, std::cmp::Reverse<u64>) {
    (
        std::cmp::Reverse(item.pinned),
        std::cmp::Reverse(item.activity_seq),
    )
}

pub(crate) fn classify_and_title(content: &Content) -> (Kind, String) {
    match content {
        Content::Text(text) => {
            let trimmed = text.trim();
            let is_url = trimmed
                .get(..8)
                .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
                || trimmed
                    .get(..7)
                    .is_some_and(|s| s.eq_ignore_ascii_case("http://"));
            let kind = if is_url && !trimmed.chars().any(char::is_whitespace) {
                Kind::Link
            } else {
                Kind::Text
            };
            let title: String = text
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("空白文本")
                .chars()
                .take(120)
                .collect();
            (kind, title)
        }
        Content::Files(files) => {
            let first = files
                .first()
                .map(|path| file_name_or_path(path))
                .unwrap_or_else(|| "文件".into());
            let title = if files.len() <= 1 {
                first
            } else {
                format!("{first} 等 {} 个文件", files.len())
            };
            (Kind::File, title)
        }
        Content::Image(image) => (
            Kind::Image,
            format!("图片 {}×{}", image.width, image.height),
        ),
    }
}

pub fn file_name_or_path(path: &Path) -> String {
    path.file_name()
        .and_then(|name| (!name.is_empty()).then(|| name.to_string_lossy().into_owned()))
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn relative_time(updated_at: SystemTime) -> String {
    let seconds = updated_at.elapsed().unwrap_or_default().as_secs();
    match seconds {
        0..60 => "刚刚".into(),
        60..3600 => format!("{} 分钟前", seconds / 60),
        3600..86400 => format!("{} 小时前", seconds / 3600),
        _ => format!("{} 天前", seconds / 86400),
    }
}

pub fn format_bytes(bytes: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = 1024 * 1024;
    if bytes >= MIB {
        format!("{:.1} MB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{} KB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Content {
        Content::Text(Arc::from(s))
    }

    fn image(bytes: &[u8], width: u32, height: u32) -> Content {
        Content::Image(ImageData {
            hash: hash_bytes(bytes),
            width,
            height,
            png: Arc::from(bytes),
        })
    }

    #[test]
    fn dedup_preserves_id_pin_and_original_whitespace() {
        let mut history = History::default();
        history.capture(text("  第一行\r\n第二行  "));
        let id = history.items[0].id;
        history.set_pinned(id, true);
        history.capture(text("other"));
        history.capture(text("  第一行\r\n第二行  "));
        assert_eq!(history.items.len(), 2);
        assert_eq!(history.items[0].id, id);
        assert!(history.items[0].pinned);
        assert_eq!(history.items[0].content, text("  第一行\r\n第二行  "));
        assert!(history.items[0].matches_query("第二行"));
    }

    #[test]
    fn classifies_only_single_http_urls_as_links() {
        let mut history = History::default();
        for (input, expected) in [
            ("https://rust-lang.org/", Kind::Link),
            (" HTTPS://example.com/ ", Kind::Link),
            ("https://example.com/ and text", Kind::Text),
            ("中文😀", Kind::Text),
        ] {
            history.capture(text(input));
            assert_eq!(history.items[0].kind, expected);
        }
    }

    #[test]
    fn recapture_moves_record_to_front_and_delete_removes_it() {
        let mut history = History::default();
        history.capture(text("first"));
        let id = history.items[0].id;
        history.capture(text("second"));
        history.capture(text("first"));
        assert_eq!(history.items[0].id, id);
        history.remove(id);
        assert_eq!(history.items[0].content, text("second"));
    }

    #[test]
    fn clearing_history_removes_pins_and_keeps_record_ids_unique() {
        let mut history = History::default();
        history.capture(text("pinned"));
        let id = history.items[0].id;
        history.set_pinned(id, true);
        history.clear();
        assert!(history.items.is_empty());
        history.capture(text("new"));
        assert_ne!(history.items[0].id, id);
    }

    #[test]
    fn capacity_retains_pinned_records() {
        let mut history = History::default();
        history.capture(text("pinned"));
        let id = history.items[0].id;
        history.set_pinned(id, true);
        for i in 0..MAX_ITEMS {
            history.capture(text(&i.to_string()));
        }
        assert_eq!(history.items.len(), MAX_ITEMS);
        assert_eq!(history.items[0].id, id);
    }

    #[test]
    fn files_capture_formats_title_pdf_and_dedups() {
        let mut history = History::default();
        let single_pdf = vec![PathBuf::from(r"C:\docs\Report.PDF")];
        history.capture(Content::Files(single_pdf.clone()));
        assert_eq!(history.items[0].kind, Kind::File);
        assert_eq!(history.items[0].title, "Report.PDF");
        assert!(history.items[0].is_pdf());
        assert!(history.items[0].kind.matches_tab(3));
        assert!(history.items[0].matches_query("pdf"));
        assert!(history.items[0].matches_query("report"));

        let multi = vec![
            PathBuf::from(r"C:\a\main.rs"),
            PathBuf::from(r"C:\a\lib.rs"),
        ];
        history.capture(Content::Files(multi));
        assert_eq!(history.items[0].title, "main.rs 等 2 个文件");
        assert!(!history.items[0].is_pdf());
        assert!(history.items[0].meta().contains("2 个文件"));

        let pdf_id = history.items[1].id;
        history.capture(Content::Files(single_pdf));
        assert_eq!(history.items.len(), 2);
        assert_eq!(history.items[0].id, pdf_id);
    }

    #[test]
    fn images_capture_formats_meta_tabs_and_dedups() {
        let mut history = History::default();
        let bytes = [1u8, 2, 3, 4];
        history.capture(image(&bytes, 1920, 1080));
        assert_eq!(history.items[0].kind, Kind::Image);
        assert_eq!(history.items[0].title, "图片 1920×1080");
        assert!(history.items[0].kind.matches_tab(2));
        assert!(history.items[0].matches_query("1920x1080"));
        assert!(history.items[0].matches_query("图片"));
        assert!(history.items[0].meta().contains("1920×1080"));

        let id = history.items[0].id;
        history.capture(text("text"));
        history.capture(image(&bytes, 1920, 1080));
        assert_eq!(history.items.len(), 2);
        assert_eq!(history.items[0].id, id);
    }
}
