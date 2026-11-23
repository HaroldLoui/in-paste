//! 平台壳：Win32 窗口操作、剪贴板、全局热键、单实例与系统托盘。

#![allow(dead_code)]

#[cfg(windows)]
pub mod clipboard;
pub mod hotkey;
#[cfg(windows)]
pub mod single_instance;
pub mod tray;
pub mod windows;

pub use tray::{Action as TrayAction, Tray};
