//! 内容摘要：只覆盖内容本身，不包含标题、时间或置顶状态。

use std::path::Path;

use sha2::{Digest, Sha256};

use crate::core::Content;

pub fn content_digest(content: &Content) -> [u8; 32] {
    let mut hasher = Sha256::new();
    match content {
        Content::Text(text) => {
            hasher.update([0x01]);
            hasher.update(text.as_bytes());
        }
        Content::Image(image) => {
            hasher.update([0x02]);
            hasher.update(image.width.to_le_bytes());
            hasher.update(image.height.to_le_bytes());
            hasher.update(&image.png);
        }
        Content::Files(files) => {
            hasher.update([0x03]);
            hasher.update((files.len() as u32).to_le_bytes());
            for path in files {
                let units = path_utf16_units(path);
                hasher.update(((units.len() * 2) as u32).to_le_bytes());
                for unit in units {
                    hasher.update(unit.to_le_bytes());
                }
            }
        }
    }
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&hasher.finalize());
    digest
}

pub fn path_utf16_units(path: &Path) -> Vec<u16> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str().encode_wide().collect()
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().encode_utf16().collect()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;
    use crate::core::{ImageData, hash_bytes};

    fn text(value: &str) -> Content {
        Content::Text(Arc::from(value))
    }

    #[test]
    fn keeps_whitespace_and_case_significant() {
        assert_eq!(
            content_digest(&text(" a \r\n")),
            content_digest(&text(" a \r\n"))
        );
        assert_ne!(content_digest(&text("a")), content_digest(&text(" a ")));
        assert_ne!(content_digest(&text("A")), content_digest(&text("a")));
        assert_ne!(content_digest(&text("a")), content_digest(&text("b")));
    }

    #[test]
    fn image_digest_includes_dimensions_and_bytes() {
        let image = |bytes: &[u8], width, height| {
            Content::Image(ImageData {
                hash: hash_bytes(bytes),
                width,
                height,
                png: Arc::from(bytes),
            })
        };
        assert_eq!(
            content_digest(&image(&[1, 2], 2, 3)),
            content_digest(&image(&[1, 2], 2, 3))
        );
        assert_ne!(
            content_digest(&image(&[1, 2], 2, 3)),
            content_digest(&image(&[1, 2], 3, 2))
        );
        assert_ne!(
            content_digest(&image(&[1, 2], 2, 3)),
            content_digest(&image(&[1, 3], 2, 3))
        );
    }

    #[test]
    fn file_digest_is_order_sensitive() {
        let a = Content::Files(vec![PathBuf::from(r"C:\a"), PathBuf::from(r"C:\b")]);
        let b = Content::Files(vec![PathBuf::from(r"C:\b"), PathBuf::from(r"C:\a")]);
        assert_ne!(content_digest(&a), content_digest(&b));
        assert_eq!(content_digest(&a), content_digest(&a.clone()));
    }
}
