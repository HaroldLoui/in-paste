//! 文本记录、分类、搜索与内存历史。

use std::sync::Arc;
use std::time::SystemTime;

pub const MAX_ITEMS: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Link,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "文本",
            Self::Link => "链接",
        }
    }

    pub fn matches_tab(self, tab: usize) -> bool {
        match tab {
            1 => self == Self::Text,
            2 | 3 => false,
            4 => self == Self::Link,
            _ => true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub id: u64,
    pub kind: Kind,
    pub title: String,
    /// 保留剪贴板原文，包含换行和首尾空白。
    pub text: Arc<str>,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
    pub pinned: bool,
}

impl Item {
    pub fn matches_query(&self, query: &str) -> bool {
        query.is_empty()
            || self.text.to_lowercase().contains(query)
            || self.kind.label().contains(query)
    }

    pub fn meta(&self) -> String {
        let seconds = self.updated_at.elapsed().unwrap_or_default().as_secs();
        match seconds {
            0..60 => "刚刚".into(),
            60..3600 => format!("{} 分钟前", seconds / 60),
            3600..86400 => format!("{} 小时前", seconds / 3600),
            _ => format!("{} 天前", seconds / 86400),
        }
    }
}

#[derive(Default)]
pub struct History {
    pub items: Vec<Item>,
    next_id: u64,
}

impl History {
    pub fn capture(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        let now = SystemTime::now();
        // 最多 1000 条，直接比较正文可避免 hash 碰撞和额外索引。
        if let Some(item) = self.items.iter_mut().find(|item| *item.text == text) {
            item.updated_at = now;
        } else {
            self.next_id += 1;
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
            self.items.push(Item {
                id: self.next_id,
                kind,
                title,
                text: text.into(),
                created_at: now,
                updated_at: now,
                pinned: false,
            });
        }
        self.sort();
        self.items.truncate(MAX_ITEMS);
    }

    pub fn toggle_pin(&mut self, id: u64) {
        if let Some(item) = self.items.iter_mut().find(|item| item.id == id) {
            item.pinned = !item.pinned;
        }
        self.sort();
    }

    pub fn remove(&mut self, id: u64) {
        self.items.retain(|item| item.id != id);
    }

    fn sort(&mut self) {
        self.items.sort_by_key(|item| {
            (
                std::cmp::Reverse(item.pinned),
                std::cmp::Reverse(item.updated_at),
                std::cmp::Reverse(item.id),
            )
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_preserves_id_pin_and_original_whitespace() {
        let mut history = History::default();
        history.capture("  第一行\r\n第二行  ".into());
        let id = history.items[0].id;
        history.toggle_pin(id);
        history.capture("other".into());
        history.capture("  第一行\r\n第二行  ".into());
        assert_eq!(history.items.len(), 2);
        assert_eq!(history.items[0].id, id);
        assert!(history.items[0].pinned);
        assert_eq!(&*history.items[0].text, "  第一行\r\n第二行  ");
        assert!(history.items[0].matches_query("第二行"));
    }

    #[test]
    fn classifies_only_single_http_urls_as_links() {
        let mut history = History::default();
        for (text, expected) in [
            ("https://rust-lang.org/", Kind::Link),
            (" HTTPS://example.com/ ", Kind::Link),
            ("https://example.com/ and text", Kind::Text),
            ("中文😀", Kind::Text),
        ] {
            history.capture(text.into());
            assert_eq!(history.items[0].kind, expected);
        }
    }

    #[test]
    fn recapture_moves_record_to_front_and_delete_removes_it() {
        let mut history = History::default();
        history.capture("first".into());
        let id = history.items[0].id;
        history.capture("second".into());
        history.capture("first".into());
        assert_eq!(history.items[0].id, id);
        history.remove(id);
        assert_eq!(&*history.items[0].text, "second");
    }

    #[test]
    fn capacity_retains_pinned_records() {
        let mut history = History::default();
        history.capture("pinned".into());
        let id = history.items[0].id;
        history.toggle_pin(id);
        for i in 0..MAX_ITEMS {
            history.capture(i.to_string());
        }
        assert_eq!(history.items.len(), MAX_ITEMS);
        assert_eq!(history.items[0].id, id);
    }
}
