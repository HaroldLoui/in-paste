//! Win32 剪贴板监听、多格式读写（文本/文件/图片）及自写事件过滤。
//!
//! WndProc 仅调用 `mark_changed`。读取失败会留在待处理状态，在下次轮询重试。

use std::ffi::OsString;
use std::io::{self, Cursor};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use image::codecs::bmp::BmpDecoder;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_BUSY, GlobalFree, HGLOBAL, HWND, POINT,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_BITFIELDS, BI_JPEG, BI_PNG, BI_RGB, BI_RLE4, BI_RLE8, BITMAPV5HEADER, LCS_GM_IMAGES,
};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardOwner, GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
use windows_sys::Win32::UI::ColorSystem::LCS_sRGB;
use windows_sys::Win32::UI::Shell::{DROPFILES, DragQueryFileW, HDROP};

use crate::core::{Content, ImageData, hash_bytes};

const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_RAW_DIB_BYTES: usize = 64 * 1024 * 1024;
const MAX_IMAGE_DIM: u32 = 16384;
const MAX_IMAGE_PIXELS: u64 = 64_000_000;
const MAX_FILES: usize = 1000;
const DROPEFFECT_COPY: u32 = 1;
const RETRY_DELAY: Duration = Duration::from_millis(100);
const RETRY_TIMEOUT: Duration = Duration::from_secs(2);

static CHANGED: AtomicBool = AtomicBool::new(false);

pub fn mark_changed() {
    CHANGED.store(true, Ordering::Release);
}

#[derive(Debug)]
pub enum Event {
    Captured(Content),
    Copied(u64),
    ReadError(String),
    CopyError(String),
    WorkerStopped,
}

/// 启动时是否导入当前系统剪贴板。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupPolicy {
    /// 内存模式保持旧行为：首次轮询把当前剪贴板收进历史。
    ImportCurrent,
    /// 持久化模式：只记录启动后新复制的内容，不复活清空前的旧内容。
    Baseline,
}

#[derive(Clone, Copy, Default)]
struct CaptureState {
    revision: u64,
    paused: bool,
}

enum Command {
    Copy(u64, Content),
    ResetCapture(CaptureState, u32),
    ImportCurrent,
}

struct WorkerEvent {
    event: Event,
    capture_revision: Option<u64>,
}

pub struct Clipboard {
    commands: Sender<Command>,
    events: Receiver<WorkerEvent>,
    capture: CaptureState,
}

impl Clipboard {
    pub fn install(hwnd: isize, policy: StartupPolicy) -> io::Result<Self> {
        let mut listener = Listener::install(hwnd, policy)?;
        let (commands, requests) = mpsc::channel();
        let (responses, events) = mpsc::channel();
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                loop {
                    match requests.recv_timeout(Duration::from_millis(50)) {
                        Ok(Command::Copy(id, content)) => {
                            let event = match listener.write_content(&content) {
                                Ok(()) => Event::Copied(id),
                                Err(error) => Event::CopyError(format!("复制失败：{error}")),
                            };
                            if responses
                                .send(WorkerEvent {
                                    event,
                                    capture_revision: None,
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(Command::ResetCapture(state, sequence)) => {
                            listener.reset_capture(state, sequence);
                        }
                        Ok(Command::ImportCurrent) => listener.import_current(),
                        Err(RecvTimeoutError::Disconnected) => break,
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                    let event = match listener.poll() {
                        Ok(Some(content)) => Some(Event::Captured(content)),
                        Ok(None) => None,
                        Err(error) => Some(Event::ReadError(format!("读取剪贴板失败：{error}"))),
                    };
                    if let Some(event) = event
                        && responses
                            .send(WorkerEvent {
                                event,
                                capture_revision: Some(listener.capture.revision),
                            })
                            .is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok(Self {
            commands,
            events,
            capture: CaptureState::default(),
        })
    }

    pub fn copy(&self, id: u64, content: Content) -> io::Result<()> {
        self.send(Command::Copy(id, content))
    }

    pub fn capture_paused(&self) -> bool {
        self.capture.paused
    }

    pub fn set_capture_paused(&mut self, paused: bool) -> io::Result<()> {
        self.reset_capture(paused)
    }

    pub fn discard_pending_captures(&mut self) -> io::Result<()> {
        self.reset_capture(self.capture.paused)
    }

    /// 以 `Baseline` 安装后才发现数据库不可用时调用：退回内存模式的旧行为，
    /// 把当前剪贴板收进历史。暂停中不导入。
    pub fn import_current(&self) -> io::Result<()> {
        self.send(Command::ImportCurrent)
    }

    fn reset_capture(&mut self, paused: bool) -> io::Result<()> {
        let sequence = unsafe { GetClipboardSequenceNumber() };
        self.capture = CaptureState {
            revision: self.capture.revision + 1,
            paused,
        };
        self.send(Command::ResetCapture(self.capture, sequence))
    }

    fn send(&self, command: Command) -> io::Result<()> {
        self.commands
            .send(command)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "剪贴板工作线程已退出"))
    }

    pub fn take_event(&self) -> Option<Event> {
        loop {
            match self.events.try_recv() {
                Ok(message) => {
                    if message.capture_revision.is_none_or(|revision| {
                        revision == self.capture.revision && !self.capture.paused
                    }) {
                        return Some(message.event);
                    }
                }
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => return Some(Event::WorkerStopped),
            }
        }
    }
}

struct Listener {
    hwnd: isize,
    capture: CaptureState,
    pending: bool,
    last_sequence: Option<u32>,
    retry_started: Option<Instant>,
    retry_at: Instant,
}

impl Listener {
    pub fn install(hwnd: isize, policy: StartupPolicy) -> io::Result<Self> {
        if hwnd == 0 {
            return Err(io::Error::other("剪贴板监听窗口无效"));
        }
        // Baseline 必须在注册监听前取值：注册之后复制的新内容会让序列号变化。
        let baseline = match policy {
            StartupPolicy::ImportCurrent => None,
            StartupPolicy::Baseline => Some(unsafe { GetClipboardSequenceNumber() }),
        };
        if unsafe { AddClipboardFormatListener(hwnd as HWND) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            hwnd,
            capture: CaptureState::default(),
            pending: true,
            last_sequence: baseline,
            retry_started: None,
            retry_at: Instant::now(),
        })
    }

    fn import_current(&mut self) {
        self.last_sequence = None;
        self.pending = !self.capture.paused;
        self.retry_started = None;
        self.retry_at = Instant::now();
    }

    fn reset_capture(&mut self, state: CaptureState, sequence: u32) {
        self.capture = state;
        // 暂停期间或清空当时的剪贴板不进历史，随后复制的新内容可正常采集。
        self.last_sequence = Some(sequence);
        self.pending = !state.paused;
        self.retry_started = None;
        self.retry_at = Instant::now();
    }

    /// `None` 表示没有新内容。调用者每 50ms 轮询，不在此处 sleep。
    pub fn poll(&mut self) -> io::Result<Option<Content>> {
        if self.capture.paused {
            return Ok(None);
        }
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

        match read_clipboard(self.hwnd) {
            Ok((sequence, content)) => {
                self.last_sequence = Some(sequence);
                self.pending = false;
                self.retry_started = None;
                Ok(content)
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

    pub fn write_content(&self, content: &Content) -> io::Result<()> {
        let entries = match content {
            Content::Text(text) => prepare_text_entries(text)?,
            Content::Files(paths) => prepare_file_entries(paths)?,
            Content::Image(image) => prepare_image_entries(image)?,
        };
        let _opened = OpenedClipboard::open_for_write(self.hwnd)?;
        if unsafe { EmptyClipboard() } == 0 {
            return Err(io::Error::last_os_error());
        }
        entries.publish(|(format, memory)| memory.publish(format))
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

    fn open_for_write(hwnd: isize) -> io::Result<Self> {
        let started = Instant::now();
        loop {
            match Self::open(hwnd) {
                Err(error)
                    if error.raw_os_error().is_some_and(|code| {
                        matches!(code as u32, ERROR_ACCESS_DENIED | ERROR_BUSY)
                    }) && started.elapsed() < RETRY_TIMEOUT =>
                {
                    std::thread::sleep(RETRY_DELAY);
                }
                result => return result,
            }
        }
    }
}

impl Drop for OpenedClipboard {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

struct GlobalMemory(HGLOBAL);

impl GlobalMemory {
    fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        let memory = Self(unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) });
        if memory.0.is_null() {
            return Err(io::Error::last_os_error());
        }
        let destination = unsafe { GlobalLock(memory.0) };
        if destination.is_null() {
            return Err(io::Error::last_os_error());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), destination.cast::<u8>(), bytes.len());
            GlobalUnlock(memory.0);
        }
        Ok(memory)
    }

    fn publish(mut self, format: u32) -> io::Result<()> {
        if unsafe { SetClipboardData(format, self.0) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        // 成功后系统接管 HGLOBAL。
        self.0 = std::ptr::null_mut();
        Ok(())
    }
}

impl Drop for GlobalMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { GlobalFree(self.0) };
        }
    }
}

fn png_clipboard_format() -> u32 {
    static FORMAT: OnceLock<u32> = OnceLock::new();
    registered_format(&FORMAT, "PNG").unwrap_or(0)
}

fn preferred_drop_effect_format() -> u32 {
    static FORMAT: OnceLock<u32> = OnceLock::new();
    registered_format(&FORMAT, "Preferred DropEffect").unwrap_or(0)
}

fn registered_format(cache: &OnceLock<u32>, name: &str) -> io::Result<u32> {
    if let Some(&format) = cache.get() {
        return Ok(format);
    }
    let wide_name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let format = unsafe { RegisterClipboardFormatW(wide_name.as_ptr()) };
    if format == 0 {
        return Err(io::Error::last_os_error());
    }
    let _ = cache.set(format);
    Ok(format)
}

fn excludes_clipboard_history() -> io::Result<bool> {
    static EXCLUDE: OnceLock<u32> = OnceLock::new();
    static CAN_INCLUDE: OnceLock<u32> = OnceLock::new();
    let exclude = registered_format(&EXCLUDE, "ExcludeClipboardContentFromMonitorProcessing")?;
    if unsafe { IsClipboardFormatAvailable(exclude) } != 0 {
        return Ok(true);
    }

    let can_include = registered_format(&CAN_INCLUDE, "CanIncludeInClipboardHistory")?;
    if unsafe { IsClipboardFormatAvailable(can_include) } == 0 {
        return Ok(false);
    }

    let memory = unsafe { GetClipboardData(can_include) };
    Ok(!history_marker_allows_capture(memory))
}

fn history_marker_allows_capture(memory: HGLOBAL) -> bool {
    // 标记存在时只有有效的 DWORD 1 明确允许保存，读不到标记也跳过内容。
    if memory.is_null() || unsafe { GlobalSize(memory) } < size_of::<u32>() {
        return false;
    }
    let pointer = unsafe { GlobalLock(memory) };
    if pointer.is_null() {
        return false;
    }
    let value = u32::from_le(unsafe { pointer.cast::<u32>().read_unaligned() });
    unsafe { GlobalUnlock(memory) };
    value == 1
}

type ClipboardEntry = (u32, GlobalMemory);

struct WriteFormats<T> {
    primary: T,
    alternate: Option<T>,
    metadata: Option<T>,
}

impl<T> WriteFormats<T> {
    fn publish(self, mut publish: impl FnMut(T) -> io::Result<()>) -> io::Result<()> {
        let primary = publish(self.primary);
        let alternate = self.alternate.map(&mut publish);
        // PNG 和 DIBV5 都能独立用于粘贴。文件操作标记本身不承载内容。
        if !alternate.is_some_and(|result| result.is_ok()) {
            primary?;
        }
        if let Some(metadata) = self.metadata {
            let _ = publish(metadata);
        }
        Ok(())
    }
}

fn prepare_text_entries(text: &str) -> io::Result<WriteFormats<ClipboardEntry>> {
    let encoded: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let byte_len = encoded.len() * size_of::<u16>();
    if byte_len > MAX_TEXT_BYTES || text.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "文本过大或含有空字符",
        ));
    }
    let memory = GlobalMemory(unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) });
    if memory.0.is_null() {
        return Err(io::Error::last_os_error());
    }
    let destination = unsafe { GlobalLock(memory.0) };
    if destination.is_null() {
        return Err(io::Error::last_os_error());
    }
    unsafe {
        std::ptr::copy_nonoverlapping(encoded.as_ptr(), destination.cast::<u16>(), encoded.len());
        GlobalUnlock(memory.0);
    }
    Ok(WriteFormats {
        primary: (CF_UNICODETEXT as u32, memory),
        alternate: None,
        metadata: None,
    })
}

fn prepare_file_entries(paths: &[PathBuf]) -> io::Result<WriteFormats<ClipboardEntry>> {
    if paths.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "文件列表为空"));
    }
    let mut wide_paths = Vec::new();
    for path in paths {
        let start = wide_paths.len();
        wide_paths.extend(path.as_os_str().encode_wide());
        if wide_paths[start..].contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "文件路径含有空字符",
            ));
        }
        wide_paths.push(0);
    }
    wide_paths.push(0);

    let total_bytes = size_of::<DROPFILES>() + wide_paths.len() * size_of::<u16>();
    let memory = GlobalMemory(unsafe { GlobalAlloc(GMEM_MOVEABLE, total_bytes) });
    if memory.0.is_null() {
        return Err(io::Error::last_os_error());
    }
    let destination = unsafe { GlobalLock(memory.0) };
    if destination.is_null() {
        return Err(io::Error::last_os_error());
    }
    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: 0,
        fWide: 1,
    };
    unsafe {
        std::ptr::write_unaligned(destination.cast::<DROPFILES>(), header);
        std::ptr::copy_nonoverlapping(
            wide_paths.as_ptr(),
            destination
                .cast::<u8>()
                .add(size_of::<DROPFILES>())
                .cast::<u16>(),
            wide_paths.len(),
        );
        GlobalUnlock(memory.0);
    }

    let drop_effect_fmt = preferred_drop_effect_format();
    let metadata = (drop_effect_fmt != 0)
        .then(|| GlobalMemory::from_bytes(&DROPEFFECT_COPY.to_le_bytes()).ok())
        .flatten()
        .map(|effect| (drop_effect_fmt, effect));
    Ok(WriteFormats {
        primary: (CF_HDROP as u32, memory),
        alternate: None,
        metadata,
    })
}

fn prepare_image_entries(image_data: &ImageData) -> io::Result<WriteFormats<ClipboardEntry>> {
    if image_data.png.len() > MAX_IMAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "图片超过 16 MiB，无法写入剪贴板",
        ));
    }
    let decoded = decode_image(&image_data.png, ImageFormat::Png)?;
    let dib = GlobalMemory::from_bytes(&rgba_to_dibv5(&decoded.into_rgba8()))
        .map(|memory| (CF_DIBV5 as u32, memory));
    let png_fmt = png_clipboard_format();
    let png = (png_fmt != 0)
        .then(|| GlobalMemory::from_bytes(&image_data.png).ok())
        .flatten();
    let (primary, alternate) = match png {
        Some(memory) => ((png_fmt, memory), dib.ok()),
        None => (dib?, None),
    };
    Ok(WriteFormats {
        primary,
        alternate,
        metadata: None,
    })
}

enum RawClipboard {
    Files(Vec<PathBuf>),
    Text(String),
    Png(Vec<u8>),
    Dib(Vec<u8>),
}

#[derive(Clone, Copy)]
enum CaptureFormat {
    Png,
    DibV5,
    Dib,
    Files,
    Text,
}

enum Candidate {
    Current(io::Result<Option<RawClipboard>>),
    Superseded,
}

fn read_clipboard(hwnd: isize) -> io::Result<(u32, Option<Content>)> {
    let mut opened = Some(OpenedClipboard::open(hwnd)?);
    let mut sequence = unsafe { GetClipboardSequenceNumber() };
    // 历史回写使用主窗作为 owner，跳过自身写入，包括仅写入了兼容格式的情况。
    if unsafe { GetClipboardOwner() } as isize == hwnd {
        return Ok((sequence, None));
    }
    if excludes_clipboard_history()? {
        return Ok((unsafe { GetClipboardSequenceNumber() }, None));
    }

    let content = capture_content(|format| {
        if opened.is_none() {
            let next = OpenedClipboard::open(hwnd)?;
            if unsafe { GetClipboardSequenceNumber() } != sequence {
                mark_changed();
                return Ok(Candidate::Superseded);
            }
            opened = Some(next);
        }
        let raw = read_raw_format(format);
        // 延迟渲染可能改变序列号。关锁前取值，回退时只处理同一份内容。
        sequence = unsafe { GetClipboardSequenceNumber() };
        if matches!(&raw, Ok(Some(_))) {
            drop(opened.take());
        }
        Ok(Candidate::Current(raw))
    })?;
    Ok((sequence, content))
}

fn capture_content(
    mut read: impl FnMut(CaptureFormat) -> io::Result<Candidate>,
) -> io::Result<Option<Content>> {
    use CaptureFormat::*;

    // 一些应用复制图片时也提供临时文件路径或文本，优先保留实际的像素。
    let mut failure: Option<io::Error> = None;
    for format in [Png, DibV5, Dib, Files, Text] {
        let Candidate::Current(raw) = read(format)? else {
            return Ok(None);
        };
        match raw.and_then(|raw| raw.map(decode_content).transpose()) {
            Ok(Some(content)) => return Ok(Some(content)),
            Ok(None) => {}
            Err(error) => {
                if failure.as_ref().is_none_or(|previous| {
                    previous.kind() == io::ErrorKind::InvalidData
                        && error.kind() != io::ErrorKind::InvalidData
                }) {
                    failure = Some(error);
                }
            }
        }
    }
    failure.map_or(Ok(None), Err)
}

fn decode_content(raw: RawClipboard) -> io::Result<Content> {
    let content = match raw {
        RawClipboard::Files(files) => Content::Files(files),
        RawClipboard::Text(text) => Content::Text(Arc::from(text)),
        RawClipboard::Png(bytes) => {
            let image = decode_image(&bytes, ImageFormat::Png)?;
            Content::Image(ImageData {
                hash: hash_bytes(&bytes),
                width: image.width(),
                height: image.height(),
                png: Arc::from(bytes),
            })
        }
        RawClipboard::Dib(dib) => {
            let (png, width, height) = dib_to_png(&dib)?;
            if png.len() > MAX_IMAGE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "图片超过 16 MiB，未保存",
                ));
            }
            Content::Image(ImageData {
                hash: hash_bytes(&png),
                width,
                height,
                png: Arc::from(png),
            })
        }
    };
    Ok(content)
}

fn read_raw_format(format: CaptureFormat) -> io::Result<Option<RawClipboard>> {
    let id = match format {
        CaptureFormat::Png => png_clipboard_format(),
        CaptureFormat::DibV5 => CF_DIBV5 as u32,
        CaptureFormat::Dib => CF_DIB as u32,
        CaptureFormat::Files => CF_HDROP as u32,
        CaptureFormat::Text => CF_UNICODETEXT as u32,
    };
    if id == 0 || unsafe { IsClipboardFormatAvailable(id) } == 0 {
        return Ok(None);
    }

    match format {
        CaptureFormat::Png => {
            let bytes = read_clipboard_bytes(id, MAX_IMAGE_BYTES, "图片超过 16 MiB，未保存")?;
            Ok(Some(RawClipboard::Png(bytes)))
        }
        CaptureFormat::DibV5 | CaptureFormat::Dib => {
            let bytes = read_clipboard_bytes(id, MAX_RAW_DIB_BYTES, "图片超过上限，未保存")?;
            Ok(Some(RawClipboard::Dib(bytes)))
        }
        CaptureFormat::Files => Ok(read_hdrop()?.map(RawClipboard::Files)),
        CaptureFormat::Text => {
            let text = read_unicode_text()?;
            Ok((!text.is_empty()).then_some(RawClipboard::Text(text)))
        }
    }
}

fn read_hdrop() -> io::Result<Option<Vec<PathBuf>>> {
    let memory = unsafe { GetClipboardData(CF_HDROP as u32) };
    if memory.is_null() {
        return Err(io::Error::last_os_error());
    }
    let hdrop = memory as HDROP;
    let count = unsafe { DragQueryFileW(hdrop, u32::MAX, std::ptr::null_mut(), 0) };
    if count == 0 {
        return Ok(None);
    }
    if count as usize > MAX_FILES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("文件超过 {MAX_FILES} 个，未保存"),
        ));
    }
    let mut files = Vec::with_capacity(count as usize);
    for index in 0..count {
        let len = unsafe { DragQueryFileW(hdrop, index, std::ptr::null_mut(), 0) };
        if len == 0 {
            continue;
        }
        let mut buffer = vec![0u16; len as usize + 1];
        let written =
            unsafe { DragQueryFileW(hdrop, index, buffer.as_mut_ptr(), buffer.len() as u32) };
        if written == 0 {
            return Err(io::Error::last_os_error());
        }
        files.push(PathBuf::from(OsString::from_wide(
            &buffer[..written as usize],
        )));
    }
    Ok((!files.is_empty()).then_some(files))
}

fn read_unicode_text() -> io::Result<String> {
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
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "剪贴板文本不是有效的 UTF-16")),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "剪贴板文本缺少结束符",
        )),
    };
    unsafe { GlobalUnlock(memory) };
    result
}

fn read_clipboard_bytes(format: u32, max_bytes: usize, too_large_msg: &str) -> io::Result<Vec<u8>> {
    let memory = unsafe { GetClipboardData(format) };
    if memory.is_null() {
        return Err(io::Error::last_os_error());
    }
    let bytes = unsafe { GlobalSize(memory) };
    if bytes == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "剪贴板数据为空"));
    }
    if bytes > max_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, too_large_msg));
    }
    let pointer = unsafe { GlobalLock(memory) };
    if pointer.is_null() {
        return Err(io::Error::last_os_error());
    }
    let slice = unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), bytes) };
    let copied = slice.to_vec();
    unsafe { GlobalUnlock(memory) };
    Ok(copied)
}

fn dib_to_png(dib: &[u8]) -> io::Result<(Vec<u8>, u32, u32)> {
    if dib.len() < 12 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "剪贴板 DIB 数据过短",
        ));
    }
    let bi_size = u32::from_le_bytes(dib[0..4].try_into().unwrap());
    if bi_size == 12 {
        return decode_bmp_dib_fallback(dib);
    }
    if bi_size < 40 || bi_size as usize > dib.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "剪贴板 DIB 头无效",
        ));
    }

    let width_i32 = i32::from_le_bytes(dib[4..8].try_into().unwrap());
    let height_i32 = i32::from_le_bytes(dib[8..12].try_into().unwrap());
    if width_i32 <= 0 || height_i32 == 0 || height_i32 == i32::MIN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "剪贴板图片尺寸无效",
        ));
    }
    let width = width_i32 as u32;
    let height = height_i32.unsigned_abs();
    let top_down = height_i32 < 0;
    check_image_dimensions((width, height))?;

    let planes = u16::from_le_bytes(dib[12..14].try_into().unwrap());
    if planes != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "剪贴板 DIB 平面数无效",
        ));
    }
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().unwrap());
    let compression = u32::from_le_bytes(dib[16..20].try_into().unwrap());
    let clr_used = u32::from_le_bytes(dib[32..36].try_into().unwrap());

    if compression == BI_PNG || compression == BI_JPEG {
        let format = if compression == BI_PNG {
            ImageFormat::Png
        } else {
            ImageFormat::Jpeg
        };
        let image = decode_image(&dib[bi_size as usize..], format)?;
        return encode_png(image);
    }

    if compression == BI_RLE8 || compression == BI_RLE4 || bit_count <= 8 {
        return decode_bmp_dib_fallback(dib);
    }

    if (compression != BI_RGB && compression != BI_BITFIELDS)
        || !matches!(bit_count, 16 | 24 | 32)
        || (compression == BI_BITFIELDS && bit_count == 24)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "不支持的剪贴板 DIB 格式",
        ));
    }

    let (r_mask, g_mask, b_mask, a_mask, extra_masks) = if compression == BI_BITFIELDS {
        if bi_size == 40 {
            if dib.len() < 52 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "剪贴板 DIB 掩码缺失",
                ));
            }
            (
                read_u32_le(dib, 40),
                read_u32_le(dib, 44),
                read_u32_le(dib, 48),
                0u32,
                12usize,
            )
        } else if bi_size >= 52 {
            (
                read_u32_le(dib, 40),
                read_u32_le(dib, 44),
                read_u32_le(dib, 48),
                if bi_size >= 56 {
                    read_u32_le(dib, 52)
                } else {
                    0
                },
                0usize,
            )
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "剪贴板 DIB 头过短",
            ));
        }
    } else if bit_count == 16 {
        (0x7C00, 0x03E0, 0x001F, 0, 0)
    } else {
        let a_mask = if bit_count == 32 && bi_size >= 56 {
            read_u32_le(dib, 52)
        } else {
            0
        };
        (0x00FF_0000, 0x0000_FF00, 0x0000_00FF, a_mask, 0)
    };
    validate_color_masks(bit_count, [r_mask, g_mask, b_mask, a_mask])?;

    let invalid_offset = || io::Error::new(io::ErrorKind::InvalidData, "剪贴板 DIB 偏移溢出");
    let palette_bytes = (clr_used as usize)
        .checked_mul(4)
        .ok_or_else(invalid_offset)?;
    let stride = (width as usize * bit_count as usize).div_ceil(32) * 4;
    let pixel_bytes = stride
        .checked_mul(height as usize)
        .ok_or_else(invalid_offset)?;
    let mut pixel_offset = (bi_size as usize + extra_masks)
        .checked_add(palette_bytes)
        .ok_or_else(invalid_offset)?;
    let mut pixels_end = pixel_offset
        .checked_add(pixel_bytes)
        .ok_or_else(invalid_offset)?;
    if bi_size >= 52
        && compression == BI_BITFIELDS
        && dib.len().checked_sub(pixels_end) == Some(12)
        && dib.get(bi_size as usize..bi_size as usize + 12) == dib.get(40..52)
    {
        // 仅在头后确实重复了三个掩码时跳过，普通内存对齐尾部留白不算。
        pixel_offset += 12;
        pixels_end = dib.len();
    }

    let pixels = dib
        .get(pixel_offset..pixels_end)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "剪贴板 DIB 像素数据不完整"))?;
    let mut rgba = RgbaImage::new(width, height);
    let mut any_nonzero_alpha = false;
    let check_implicit_alpha = bit_count == 32 && compression == BI_RGB && a_mask == 0;

    for y in 0..height {
        let src_y = if top_down { y } else { height - 1 - y };
        let row = &pixels[src_y as usize * stride..(src_y as usize + 1) * stride];
        for x in 0..width {
            let pixel = match bit_count {
                24 => {
                    let i = x as usize * 3;
                    [row[i + 2], row[i + 1], row[i], 255]
                }
                16 => {
                    let i = x as usize * 2;
                    let val = u32::from(u16::from_le_bytes([row[i], row[i + 1]]));
                    let a = if a_mask == 0 {
                        255
                    } else {
                        extract_channel(val, a_mask)
                    };
                    [
                        extract_channel(val, r_mask),
                        extract_channel(val, g_mask),
                        extract_channel(val, b_mask),
                        a,
                    ]
                }
                32 => {
                    let i = x as usize * 4;
                    let val = u32::from_le_bytes([row[i], row[i + 1], row[i + 2], row[i + 3]]);
                    let a = if a_mask != 0 {
                        extract_channel(val, a_mask)
                    } else if check_implicit_alpha {
                        let raw_a = row[i + 3];
                        if raw_a != 0 {
                            any_nonzero_alpha = true;
                        }
                        raw_a
                    } else {
                        255
                    };
                    [
                        extract_channel(val, r_mask),
                        extract_channel(val, g_mask),
                        extract_channel(val, b_mask),
                        a,
                    ]
                }
                _ => unreachable!(),
            };
            rgba.put_pixel(x, y, image::Rgba(pixel));
        }
    }

    if check_implicit_alpha && !any_nonzero_alpha {
        for pixel in rgba.pixels_mut() {
            pixel.0[3] = 255;
        }
    }

    encode_png(DynamicImage::ImageRgba8(rgba))
}

fn decode_bmp_dib_fallback(dib: &[u8]) -> io::Result<(Vec<u8>, u32, u32)> {
    let mut decoder = BmpDecoder::new_without_file_header(Cursor::new(dib)).map_err(image_error)?;
    decoder.set_limits(image_limits()).map_err(image_error)?;
    encode_png(decode_pixels(decoder)?)
}

fn image_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits
}

fn check_image_dimensions((width, height): (u32, u32)) -> io::Result<()> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "剪贴板图片尺寸无效或过大",
        ));
    }
    image_limits()
        .check_dimensions(width, height)
        .map_err(image_error)
}

fn decode_image(bytes: &[u8], format: ImageFormat) -> io::Result<DynamicImage> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(image_limits());
    decode_pixels(reader.into_decoder().map_err(image_error)?)
}

fn decode_pixels(decoder: impl ImageDecoder) -> io::Result<DynamicImage> {
    check_image_dimensions(decoder.dimensions())?;
    DynamicImage::from_decoder(decoder).map_err(image_error)
}

fn image_error(error: image::ImageError) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("剪贴板图片无效：{error}"),
    )
}

fn encode_png(image: DynamicImage) -> io::Result<(Vec<u8>, u32, u32)> {
    let width = image.width();
    let height = image.height();
    let mut png = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("编码 PNG 失败：{error}"),
            )
        })?;
    Ok((png, width, height))
}

fn rgba_to_dibv5(rgba: &RgbaImage) -> Vec<u8> {
    let width = rgba.width();
    let height = rgba.height();
    let pixel_bytes = (width as usize) * (height as usize) * 4;
    let header_size = size_of::<BITMAPV5HEADER>();
    let mut dib = Vec::with_capacity(header_size + pixel_bytes);
    dib.resize(header_size, 0);

    // Bottom-up 32bpp BGRA，显式声明 alpha，兼容整张透明的图片。
    for (offset, value) in [
        (0, header_size as u32),
        (4, width),
        (8, height),
        (16, BI_BITFIELDS),
        (20, pixel_bytes as u32),
        (40, 0x00FF_0000),
        (44, 0x0000_FF00),
        (48, 0x0000_00FF),
        (52, 0xFF00_0000),
        (56, LCS_sRGB as u32),
        (108, LCS_GM_IMAGES as u32),
    ] {
        dib[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());

    for y in (0..height).rev() {
        for x in 0..width {
            let [r, g, b, a] = rgba.get_pixel(x, y).0;
            dib.extend_from_slice(&[b, g, r, a]);
        }
    }
    dib
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn validate_color_masks(bit_count: u16, masks: [u32; 4]) -> io::Result<()> {
    let valid_bits = u32::MAX >> (32 - bit_count);
    let mut used = 0;
    for (channel, mask) in masks.into_iter().enumerate() {
        if channel == 3 && mask == 0 {
            continue;
        }
        if mask == 0 || mask & !valid_bits != 0 || mask & used != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "剪贴板 DIB 颜色掩码无效",
            ));
        }
        let normalized = mask >> mask.trailing_zeros();
        if normalized & normalized.wrapping_add(1) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "剪贴板 DIB 颜色掩码不连续",
            ));
        }
        used |= mask;
    }
    Ok(())
}

fn extract_channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max = u64::from(mask >> shift);
    let value = u64::from((pixel & mask) >> shift);
    ((value * 255 + max / 2) / max) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_permission_requires_an_explicit_allow_dword() {
        for (value, allowed) in [(0u32, false), (1, true), (2, false)] {
            let memory = GlobalMemory::from_bytes(&value.to_le_bytes()).unwrap();
            assert_eq!(history_marker_allows_capture(memory.0), allowed);
        }
        assert!(!history_marker_allows_capture(std::ptr::null_mut()));
    }

    #[test]
    fn clipboard_write_succeeds_when_one_image_format_is_published() {
        for failing in ["png", "dib"] {
            let formats = WriteFormats {
                primary: "png",
                alternate: Some("dib"),
                metadata: None,
            };
            let mut written = Vec::new();
            formats
                .publish(|format| {
                    if format == failing {
                        return Err(io::Error::other("format failed"));
                    }
                    written.push(format);
                    Ok(())
                })
                .unwrap();
            assert_eq!(written, [if failing == "png" { "dib" } else { "png" }]);
        }
    }

    #[test]
    fn clipboard_write_does_not_publish_only_file_metadata() {
        let formats = WriteFormats {
            primary: "files",
            alternate: None,
            metadata: Some("effect"),
        };
        let mut attempted = Vec::new();
        let result = formats.publish(|format| {
            attempted.push(format);
            Err(io::Error::other("format failed"))
        });
        assert!(result.is_err());
        assert_eq!(attempted, ["files"]);
    }

    #[test]
    fn clipboard_write_retains_files_when_optional_metadata_fails() {
        let formats = WriteFormats {
            primary: "files",
            alternate: None,
            metadata: Some("effect"),
        };
        let mut attempted = Vec::new();
        formats
            .publish(|format| {
                attempted.push(format);
                if format == "files" {
                    Ok(())
                } else {
                    Err(io::Error::other("format failed"))
                }
            })
            .unwrap();
        assert_eq!(attempted, ["files", "effect"]);
    }

    #[test]
    fn worker_disconnect_is_distinct_from_an_empty_event_queue() {
        let (commands, _requests) = mpsc::channel();
        let (response, events) = mpsc::channel();
        let clipboard = Clipboard {
            commands,
            events,
            capture: CaptureState::default(),
        };
        assert!(clipboard.take_event().is_none());
        drop(response);
        assert!(matches!(clipboard.take_event(), Some(Event::WorkerStopped)));
    }

    #[test]
    fn pause_resume_and_clear_discard_queued_captures() {
        let (commands, requests) = mpsc::channel();
        let (responses, events) = mpsc::channel();
        let mut clipboard = Clipboard {
            commands,
            events,
            capture: CaptureState::default(),
        };
        let send_capture = |revision, text| {
            responses
                .send(WorkerEvent {
                    event: Event::Captured(Content::Text(Arc::from(text))),
                    capture_revision: Some(revision),
                })
                .unwrap();
        };

        send_capture(0, "before pause");
        clipboard.set_capture_paused(true).unwrap();
        assert!(clipboard.take_event().is_none());
        clipboard.set_capture_paused(false).unwrap();
        send_capture(0, "late capture");
        send_capture(2, "before clear");
        clipboard.discard_pending_captures().unwrap();
        send_capture(3, "after clear");
        responses
            .send(WorkerEvent {
                event: Event::Copied(7),
                capture_revision: None,
            })
            .unwrap();

        assert!(matches!(
            requests.recv().unwrap(),
            Command::ResetCapture(
                CaptureState {
                    revision: 1,
                    paused: true
                },
                _
            )
        ));
        assert!(matches!(
            requests.recv().unwrap(),
            Command::ResetCapture(
                CaptureState {
                    revision: 2,
                    paused: false
                },
                _
            )
        ));
        assert!(matches!(
            requests.recv().unwrap(),
            Command::ResetCapture(
                CaptureState {
                    revision: 3,
                    paused: false
                },
                _
            )
        ));
        assert!(
            matches!(clipboard.take_event(), Some(Event::Captured(Content::Text(text))) if &*text == "after clear")
        );
        assert!(matches!(clipboard.take_event(), Some(Event::Copied(7))));
    }

    #[test]
    fn png_and_dib_share_the_clipboard_dimension_limits() {
        let too_wide = RgbaImage::new(MAX_IMAGE_DIM + 1, 1);
        let (png, _, _) = encode_png(DynamicImage::ImageRgba8(too_wide.clone())).unwrap();
        let png_error = decode_image(&png, ImageFormat::Png).unwrap_err();
        let dib_error = dib_to_png(&rgba_to_dibv5(&too_wide)).unwrap_err();
        assert_eq!(png_error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(dib_error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn validates_color_masks_for_bit_depth_and_channel_layout() {
        assert!(validate_color_masks(16, [0xF800, 0x07E0, 0x001F, 0]).is_ok());
        assert!(validate_color_masks(16, [0x1_F800, 0x07E0, 0x001F, 0]).is_err());
        assert!(validate_color_masks(16, [0xF800, 0xF800, 0x001F, 0]).is_err());
        assert!(validate_color_masks(16, [0xA800, 0x07E0, 0x001F, 0]).is_err());
        assert_eq!(extract_channel(0xF800, 0xF800), 255);
        assert_eq!(extract_channel(0x0200, 0x03FF), 128);
    }

    #[test]
    fn prefers_image_over_file_paths_and_text() {
        let (png, _, _) = encode_png(DynamicImage::ImageRgba8(RgbaImage::new(1, 1))).unwrap();
        let content = capture_content(|format| {
            let raw = match format {
                CaptureFormat::Png => RawClipboard::Png(png.clone()),
                CaptureFormat::Files => RawClipboard::Files(vec![PathBuf::from("image.png")]),
                CaptureFormat::Text => RawClipboard::Text("image.png".into()),
                _ => return Ok(Candidate::Current(Ok(None))),
            };
            Ok(Candidate::Current(Ok(Some(raw))))
        })
        .unwrap();

        assert!(matches!(content, Some(Content::Image(_))));
    }

    #[test]
    fn falls_back_to_dib_when_png_cannot_be_decoded() {
        let dib = rgba_to_dibv5(&RgbaImage::new(2, 1));
        let content = capture_content(|format| {
            let raw = match format {
                CaptureFormat::Png => Some(RawClipboard::Png(vec![0])),
                CaptureFormat::Dib => Some(RawClipboard::Dib(dib.clone())),
                _ => None,
            };
            Ok(Candidate::Current(Ok(raw)))
        })
        .unwrap();

        assert!(matches!(
            content,
            Some(Content::Image(ImageData {
                width: 2,
                height: 1,
                ..
            }))
        ));
    }

    #[test]
    fn image_path_without_pixels_is_a_file() {
        let image_path = PathBuf::from("image.png");
        let content = capture_content(|format| {
            let raw = match format {
                CaptureFormat::Files => Some(RawClipboard::Files(vec![image_path.clone()])),
                CaptureFormat::Text => Some(RawClipboard::Text("image.png".into())),
                _ => None,
            };
            Ok(Candidate::Current(Ok(raw)))
        })
        .unwrap();

        assert_eq!(content, Some(Content::Files(vec![image_path])));
    }

    #[test]
    fn rgba_dib_roundtrip_preserves_pixels_and_alpha() {
        let mut src = RgbaImage::new(2, 2);
        src.put_pixel(0, 0, image::Rgba([255, 10, 20, 255]));
        src.put_pixel(1, 0, image::Rgba([30, 200, 40, 128]));
        src.put_pixel(0, 1, image::Rgba([50, 60, 220, 64]));
        src.put_pixel(1, 1, image::Rgba([0, 0, 0, 255]));

        let dib = rgba_to_dibv5(&src);
        let (png, width, height) = dib_to_png(&dib).unwrap();
        assert_eq!((width, height), (2, 2));

        let decoded = image::load_from_memory_with_format(&png, ImageFormat::Png)
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded, src);
    }

    #[test]
    fn dibv5_preserves_a_fully_transparent_image() {
        let src = RgbaImage::from_pixel(2, 1, image::Rgba([40, 50, 60, 0]));
        let (png, _, _) = dib_to_png(&rgba_to_dibv5(&src)).unwrap();
        assert_eq!(
            decode_image(&png, ImageFormat::Png).unwrap().into_rgba8(),
            src
        );
    }

    #[test]
    fn dibv5_ignores_trailing_allocation_padding() {
        let src = RgbaImage::from_pixel(1, 1, image::Rgba([40, 50, 60, 128]));
        let mut dib = rgba_to_dibv5(&src);
        dib.extend_from_slice(&[0; 12]);
        let (png, _, _) = dib_to_png(&dib).unwrap();
        assert_eq!(
            decode_image(&png, ImageFormat::Png).unwrap().into_rgba8(),
            src
        );
    }

    #[test]
    fn dib32_bi_rgb_all_zero_alpha_defaults_to_opaque() {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&1i32.to_le_bytes());
        dib.extend_from_slice(&1i32.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&BI_RGB.to_le_bytes());
        dib.extend_from_slice(&4u32.to_le_bytes());
        dib.extend_from_slice(&[0u8; 16]);
        // BGRA = [10, 20, 30, 0]
        dib.extend_from_slice(&[10, 20, 30, 0]);

        let (png, width, height) = dib_to_png(&dib).unwrap();
        assert_eq!((width, height), (1, 1));
        let decoded = image::load_from_memory_with_format(&png, ImageFormat::Png)
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [30, 20, 10, 255]);
    }

    #[test]
    fn dibv5_bitfields_top_down_decodes_without_extra_mask_offset() {
        let mut dib = vec![0u8; 124];
        dib[0..4].copy_from_slice(&124u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib[8..12].copy_from_slice(&(-2i32).to_le_bytes()); // top-down, height = 2
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[16..20].copy_from_slice(&BI_BITFIELDS.to_le_bytes());
        dib[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // R
        dib[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // G
        dib[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // B
        dib[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // A
        // Row 0 (top): red semi-transparent
        dib.extend_from_slice(&0x80FF_0010u32.to_le_bytes());
        // Row 1 (bottom): blue opaque
        dib.extend_from_slice(&0xFF00_20FFu32.to_le_bytes());

        let (png, width, height) = dib_to_png(&dib).unwrap();
        assert_eq!((width, height), (1, 2));
        let decoded = image::load_from_memory_with_format(&png, ImageFormat::Png)
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [0xFF, 0x00, 0x10, 0x80]);
        assert_eq!(decoded.get_pixel(0, 1).0, [0x00, 0x20, 0xFF, 0xFF]);
    }

    #[test]
    fn dib24_respects_4_byte_row_padding() {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&1i32.to_le_bytes());
        dib.extend_from_slice(&1i32.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&BI_RGB.to_le_bytes());
        dib.extend_from_slice(&4u32.to_le_bytes());
        dib.extend_from_slice(&[0u8; 16]);
        // BGR + 1 byte row padding
        dib.extend_from_slice(&[5, 6, 7, 0]);

        let (png, width, height) = dib_to_png(&dib).unwrap();
        assert_eq!((width, height), (1, 1));
        let decoded = image::load_from_memory_with_format(&png, ImageFormat::Png)
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [7, 6, 5, 255]);
    }
}
