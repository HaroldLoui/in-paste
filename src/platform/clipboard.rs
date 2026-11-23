//! Win32 格式通知、Unicode 文本读写及自写事件过滤。
//!
//! WndProc 仅调用 `mark_changed`。读取失败会留在待处理状态，在下次轮询重试。

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{GlobalFree, HGLOBAL, HWND};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardOwner, GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RemoveClipboardFormatListener, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;

const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
const RETRY_DELAY: Duration = Duration::from_millis(100);
const RETRY_TIMEOUT: Duration = Duration::from_secs(2);

static CHANGED: AtomicBool = AtomicBool::new(false);

pub fn mark_changed() {
    CHANGED.store(true, Ordering::Release);
}

#[derive(Debug)]
pub enum Event {
    Text(String),
    Copied(u64),
    ReadError(String),
    CopyError(String),
}

pub struct Clipboard {
    commands: Sender<(u64, Arc<str>)>,
    events: Receiver<Event>,
}

impl Clipboard {
    pub fn install(hwnd: isize) -> io::Result<Self> {
        let mut listener = Listener::install(hwnd)?;
        let (commands, requests) = mpsc::channel::<(u64, Arc<str>)>();
        let (responses, events) = mpsc::channel();
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                loop {
                    match requests.recv_timeout(Duration::from_millis(50)) {
                        Ok((id, text)) => {
                            let started = Instant::now();
                            let result = loop {
                                match listener.write_text(&text) {
                                    Err(error)
                                        if error.kind() != io::ErrorKind::InvalidInput
                                            && started.elapsed() < RETRY_TIMEOUT =>
                                    {
                                        std::thread::sleep(RETRY_DELAY);
                                    }
                                    result => break result,
                                }
                            };
                            let event = match result {
                                Ok(()) => Event::Copied(id),
                                Err(error) => Event::CopyError(format!("复制失败：{error}")),
                            };
                            if responses.send(event).is_err() {
                                break;
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                    let event = match listener.poll() {
                        Ok(Some(text)) => Some(Event::Text(text)),
                        Ok(None) => None,
                        Err(error) => Some(Event::ReadError(format!("读取剪贴板失败：{error}"))),
                    };
                    if let Some(event) = event
                        && responses.send(event).is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok(Self { commands, events })
    }

    pub fn copy(&self, id: u64, text: Arc<str>) -> io::Result<()> {
        self.commands
            .send((id, text))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "剪贴板工作线程已退出"))
    }

    pub fn take_event(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }
}

struct Listener {
    hwnd: isize,
    pending: bool,
    last_sequence: Option<u32>,
    retry_started: Option<Instant>,
    retry_at: Instant,
    last_written: Option<Arc<str>>,
}

impl Listener {
    pub fn install(hwnd: isize) -> io::Result<Self> {
        if hwnd == 0 || unsafe { AddClipboardFormatListener(hwnd as HWND) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            hwnd,
            pending: true,
            last_sequence: None,
            retry_started: None,
            retry_at: Instant::now(),
            last_written: None,
        })
    }

    /// `None` 表示没有新文本。调用者每 50ms 轮询，不在此处 sleep。
    pub fn poll(&mut self) -> io::Result<Option<String>> {
        if CHANGED.swap(false, Ordering::AcqRel) {
            self.pending = true;
        }
        if !self.pending || Instant::now() < self.retry_at {
            return Ok(None);
        }
        let sequence = unsafe { GetClipboardSequenceNumber() };
        if self.last_sequence == Some(sequence) {
            self.pending = false;
            self.retry_started = None;
            return Ok(None);
        }

        match read_text(self.hwnd) {
            Ok((sequence, owner, text)) => {
                self.last_sequence = Some(sequence);
                self.pending = false;
                self.retry_started = None;
                if owner == self.hwnd && text.as_deref() == self.last_written.as_deref() {
                    Ok(None)
                } else {
                    Ok(text)
                }
            }
            Err(error) => {
                let now = Instant::now();
                let started = *self.retry_started.get_or_insert(now);
                if error.kind() == io::ErrorKind::InvalidData
                    || now.duration_since(started) >= RETRY_TIMEOUT
                {
                    self.pending = false;
                    self.retry_started = None;
                    return Err(error);
                }
                self.retry_at = now + RETRY_DELAY;
                Ok(None)
            }
        }
    }

    pub fn write_text(&mut self, text: &str) -> io::Result<()> {
        let encoded: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        if encoded.len() * size_of::<u16>() > MAX_TEXT_BYTES || text.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "文本过大或含有空字符",
            ));
        }
        // 分配和填充都放在 EmptyClipboard 前，尽量缩短剪贴板占用。
        let mut memory =
            GlobalMemory(unsafe { GlobalAlloc(GMEM_MOVEABLE, encoded.len() * size_of::<u16>()) });
        if memory.0.is_null() {
            return Err(io::Error::last_os_error());
        }
        let destination = unsafe { GlobalLock(memory.0) };
        if destination.is_null() {
            return Err(io::Error::last_os_error());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(
                encoded.as_ptr(),
                destination.cast::<u16>(),
                encoded.len(),
            );
            GlobalUnlock(memory.0);
        }

        let opened = OpenedClipboard::open(self.hwnd)?;
        if unsafe { EmptyClipboard() } == 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { SetClipboardData(CF_UNICODETEXT as u32, memory.0) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        // 成功后系统接管 HGLOBAL，Drop 只释放仍归本应用所有的内存。
        memory.0 = std::ptr::null_mut();
        self.last_sequence = Some(unsafe { GetClipboardSequenceNumber() });
        drop(opened);
        self.pending = false;
        self.retry_started = None;
        self.last_written = Some(Arc::from(text));
        Ok(())
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        unsafe { RemoveClipboardFormatListener(self.hwnd as HWND) };
    }
}

struct OpenedClipboard;

impl OpenedClipboard {
    fn open(hwnd: isize) -> io::Result<Self> {
        if unsafe { OpenClipboard(hwnd as HWND) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self)
    }
}

impl Drop for OpenedClipboard {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

struct GlobalMemory(HGLOBAL);

impl Drop for GlobalMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { GlobalFree(self.0) };
        }
    }
}

fn read_text(hwnd: isize) -> io::Result<(u32, isize, Option<String>)> {
    let _opened = OpenedClipboard::open(hwnd)?;
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT as u32) } == 0 {
        return Ok((
            unsafe { GetClipboardSequenceNumber() },
            unsafe { GetClipboardOwner() } as isize,
            None,
        ));
    }
    let memory = unsafe { GetClipboardData(CF_UNICODETEXT as u32) };
    if memory.is_null() {
        return Err(io::Error::last_os_error());
    }
    let bytes = unsafe { GlobalSize(memory) };
    if bytes > MAX_TEXT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "文本超过 2 MiB，未保存",
        ));
    }
    if bytes < size_of::<u16>() || !bytes.is_multiple_of(size_of::<u16>()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "剪贴板文本长度无效",
        ));
    }
    let pointer = unsafe { GlobalLock(memory) };
    if pointer.is_null() {
        return Err(io::Error::last_os_error());
    }
    // 在锁定内存和剪贴板期间复制出 owned 文本，返回后不持有系统内存。
    let units = unsafe { std::slice::from_raw_parts(pointer.cast::<u16>(), bytes / 2) };
    let result = match units.iter().position(|unit| *unit == 0) {
        Some(end) => String::from_utf16(&units[..end])
            .map(Some)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "剪贴板文本不是有效的 UTF-16")),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "剪贴板文本缺少结束符",
        )),
    };
    unsafe { GlobalUnlock(memory) };
    // 在 CloseClipboard 前取序列号，避免把随后发生的外部写入当作本次内容。
    result.map(|text| {
        (
            unsafe { GetClipboardSequenceNumber() },
            unsafe { GetClipboardOwner() } as isize,
            text,
        )
    })
}
