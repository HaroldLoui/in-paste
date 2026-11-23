//! 在同一 Windows 会话中用命名互斥量选出主实例，用事件唤起它。

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;

use windows_sys::Win32::Foundation::{HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, ReleaseMutex, SetEvent, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

const MUTEX_NAME: &str = "Local\\in-paste.8b2b96ed-352c-4f4c-a9d9-485b531aa541.instance\0";
const EVENT_NAME: &str = "Local\\in-paste.8b2b96ed-352c-4f4c-a9d9-485b531aa541.show\0";

pub struct Instance {
    mutex: OwnedHandle,
    show: OwnedHandle,
}

impl Instance {
    /// 在启动窗口、注册热键和监听剪贴板之前调用。
    pub fn start() -> io::Result<Option<Self>> {
        let event_name: Vec<u16> = EVENT_NAME.encode_utf16().collect();
        let mutex_name: Vec<u16> = MUTEX_NAME.encode_utf16().collect();
        // 先创建自动重置事件，确保主实例初始化期间也能收到唤起请求。
        let show = owned_handle(unsafe { CreateEventW(ptr::null(), 0, 0, event_name.as_ptr()) })?;
        let mutex = owned_handle(unsafe { CreateMutexW(ptr::null(), 0, mutex_name.as_ptr()) })?;

        match unsafe { WaitForSingleObject(mutex.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(Self { mutex, show })),
            WAIT_TIMEOUT => {
                if unsafe { SetEvent(show.as_raw_handle()) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(None)
            }
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub fn take_show_request(&self) -> bool {
        unsafe { WaitForSingleObject(self.show.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }

    pub fn report_startup_error(error: io::Error) {
        let message: Vec<u16> = format!("无法初始化 in-paste 单实例：{error}\0")
            .encode_utf16()
            .collect();
        let title: Vec<u16> = "in-paste\0".encode_utf16().collect();
        unsafe {
            MessageBoxW(
                ptr::null_mut(),
                message.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe { ReleaseMutex(self.mutex.as_raw_handle()) };
    }
}

fn owned_handle(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}
