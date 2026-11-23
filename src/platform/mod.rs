//! 平台壳：Win32 窗口操作、全局热键、系统托盘。
//!
//! 剪贴板、托盘与窗口层可用；全局热键模块等待接线。

#![allow(dead_code)]

#[cfg(windows)]
pub mod clipboard;
pub mod hotkey;
pub mod tray;
pub mod windows;

pub use tray::{Action as TrayAction, Tray};
