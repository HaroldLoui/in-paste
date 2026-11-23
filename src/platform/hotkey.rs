//! 全局快捷键：Ctrl + Shift + V 呼出 / 收起面板。
//!
//! `GlobalHotKeyManager` 必须在有 win32 事件循环的线程上创建（主线程）。

use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    hotkey::{Code, HotKey, Modifiers},
};

pub const LABEL: &str = "Ctrl + Shift + V";

pub struct Hotkey {
    manager: GlobalHotKeyManager,
    binding: HotKey,
}

impl Hotkey {
    pub fn install() -> global_hotkey::Result<Self> {
        let manager = GlobalHotKeyManager::new()?;
        let binding = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyV);
        manager.register(binding)?;
        Ok(Self { manager, binding })
    }

    pub fn take_toggle(&self) -> bool {
        let presses = GlobalHotKeyEvent::receiver()
            .try_iter()
            .filter(|event| event.id == self.binding.id() && event.state == HotKeyState::Pressed)
            .count();
        presses % 2 == 1
    }
}

impl Drop for Hotkey {
    fn drop(&mut self) {
        let _ = self.manager.unregister(self.binding);
    }
}
