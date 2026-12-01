//! 应用状态机：剪贴板历史、选择/过滤、预览、窗口显隐与键盘导航。

use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::*;

use crate::core::{Content, History, Item};
use crate::platform::clipboard::{Clipboard, Event as ClipboardEvent, StartupPolicy};
use crate::platform::hotkey::Hotkey;
use crate::platform::single_instance::Instance;
use crate::platform::{self, Tray, TrayAction, windows::win};
use crate::storage::{
    CaptureChange, CaptureOutcome, Command as StorageCommand, Event as StorageEvent, StorageClient,
    StorageOp, StorageStatus,
};
use crate::theme::*;
use crate::ui::preview::{
    PREVIEW_MARGIN, PREVIEW_SCREEN_MARGIN, PREVIEW_WIN_H, PREVIEW_WIN_W, PreviewSide, PreviewState,
    PreviewWindow,
};
use crate::ui::{drag_zone, row, settings, toolbar};

actions!(
    in_paste,
    [MoveUp, MoveDown, Escape, FocusSearch, CopySelected]
);

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    List,
    Settings,
}

#[derive(Clone, Debug)]
enum HistoryStorage {
    Connecting,
    Ready,
    Degraded(String),
    Unavailable(String),
}

const MAX_PENDING_CAPTURES: usize = 64;

pub struct UiApp {
    window: AnyWindowHandle,
    history: History,
    /// 稳定记录 ID，异步采集、排序后仍指向同一条内容。
    selected: Option<u64>,
    /// 当前悬停的可见行（用于 hover 显示行内按钮）。
    pub hovered: Option<usize>,
    tab: usize,
    view: View,
    scroll: f32,
    search: Entity<InputState>,
    card_w: f32,
    card_h: f32,
    /// 工具栏/设置页「置顶」开关；true 时调 win32 topmost。
    pinned: bool,
    preview_state: Entity<PreviewState>,
    preview_window: Option<isize>,
    main_bounds: Bounds<Pixels>,
    main_scale: f32,
    main_hwnd: isize,
    _tray: Option<Tray>,
    hotkey: Option<Hotkey>,
    hotkey_error: Option<String>,
    clipboard: Option<Clipboard>,
    storage: Option<StorageClient>,
    storage_state: HistoryStorage,
    pending_captures: VecDeque<Content>,
    pin_pending: HashSet<u64>,
    last_storage_error: Option<(Instant, String)>,
    images: HashMap<u64, Arc<gpui_kit::Image>>,
    error: Option<String>,
    copying: bool,
    panel_visible: bool,
    previous_foreground: isize,
    last_time_refresh: Instant,
}

impl UiApp {
    pub fn new(
        window: &mut Window,
        previous_foreground: isize,
        storage: Option<StorageClient>,
        storage_error: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("search..."));
        let preview_state = cx.new(|_| PreviewState::default());

        cx.subscribe_in(&search, window, |this, _state, event, _, cx| match event {
            InputEvent::Change => {
                this.selected = None;
                this.hovered = None;
                this.scroll = 0.0;
                this.refresh_preview(cx);
                cx.notify();
            }
            InputEvent::PressEnter {
                secondary: false,
                shift: false,
            } => {
                if let Some(id) = this.selected {
                    this.on_row_action(id, row::RowAction::Copy, cx);
                }
            }
            _ => {}
        })
        .detach();

        let main_hwnd = win::hwnd_of(window).unwrap_or(0);
        let (hotkey, hotkey_error) = match Hotkey::install() {
            Ok(hotkey) => (Some(hotkey), None),
            Err(global_hotkey::Error::AlreadyRegistered(_)) => {
                (None, Some("全局快捷键已被占用，可通过托盘呼出面板".into()))
            }
            Err(error) => (None, Some(format!("全局快捷键注册失败：{error}"))),
        };
        let storage_state = if storage.is_some() {
            HistoryStorage::Connecting
        } else {
            HistoryStorage::Unavailable(
                storage_error.unwrap_or_else(|| "历史数据库不可用".to_owned()),
            )
        };
        let startup_policy = if storage.is_some() {
            StartupPolicy::Baseline
        } else {
            StartupPolicy::ImportCurrent
        };
        let (clipboard, error) = match Clipboard::install(main_hwnd, startup_policy) {
            Ok(clipboard) => (Some(clipboard), None),
            Err(error) => (None, Some(format!("剪贴板监听注册失败：{error}"))),
        };
        let view = Self {
            window: window.window_handle(),
            history: History::default(),
            selected: None,
            hovered: None,
            tab: 0,
            view: View::List,
            scroll: 0.0,
            search,
            card_w: DEFAULT_CARD_W,
            card_h: DEFAULT_CARD_H,
            pinned: false,
            preview_state,
            preview_window: None,
            main_bounds: window.bounds(),
            main_scale: window.scale_factor(),
            main_hwnd,
            _tray: platform::tray::install(),
            hotkey,
            hotkey_error,
            clipboard,
            storage,
            storage_state,
            pending_captures: VecDeque::new(),
            pin_pending: HashSet::new(),
            last_storage_error: None,
            images: HashMap::new(),
            error,
            copying: false,
            panel_visible: true,
            previous_foreground,
            last_time_refresh: Instant::now(),
        };

        // 主窗口尺寸/位置是权威；卡片跟随 viewport，预览窗口跟随卡片和选中行。
        // 最大/最小尺寸由 platform/windows.rs 的 WM_GETMINMAXINFO 限制；
        // 这里只跟随 viewport，不做上下限 clamp（否则会和原生窗口尺寸打架）。
        cx.observe_window_bounds(window, |this, window, cx| {
            this.main_bounds = window.bounds();
            this.main_scale = window.scale_factor();
            let viewport = window.viewport_size();
            let next_w = f32::from(viewport.width).max(MIN_CARD_W);
            let next_h = f32::from(viewport.height).max(MIN_CARD_H);
            if (this.card_w - next_w).abs() > 1.0 || (this.card_h - next_h).abs() > 1.0 {
                this.card_w = next_w;
                this.card_h = next_h;
                cx.notify();
            }
            this.refresh_preview(cx);
        })
        .detach();

        view
    }

    fn query(&self, cx: &App) -> String {
        self.search.read(cx).value().to_string()
    }

    fn storage_active(&self) -> bool {
        self.storage.is_some() && !matches!(self.storage_state, HistoryStorage::Unavailable(_))
    }

    fn storage_connecting(&self) -> bool {
        matches!(self.storage_state, HistoryStorage::Connecting)
    }

    fn storage_note(&self) -> Option<String> {
        match &self.storage_state {
            HistoryStorage::Degraded(reason) => Some(format!("历史存储降级：{reason}")),
            HistoryStorage::Unavailable(reason) => {
                Some(format!("历史持久化不可用，当前为内存模式：{reason}"))
            }
            HistoryStorage::Connecting | HistoryStorage::Ready => None,
        }
    }

    fn report_storage_error(&mut self, message: String) {
        let now = Instant::now();
        if let Some((at, previous)) = &self.last_storage_error
            && *previous == message
            && now.duration_since(*at) < Duration::from_secs(30)
        {
            return;
        }
        self.last_storage_error = Some((now, message.clone()));
        self.error = Some(message);
    }

    fn on_storage_lost(&mut self, reason: String) {
        self.storage = None;
        self.storage_state = HistoryStorage::Unavailable(reason.clone());
        self.pin_pending.clear();
        self.report_storage_error(reason);
    }

    fn send_storage(&mut self, command: StorageCommand) -> bool {
        let result = self.storage.as_ref().map(|storage| storage.send(command));
        match result {
            Some(Ok(())) => true,
            Some(Err(error)) => {
                self.on_storage_lost(format!("历史存储连接已断开：{error}"));
                false
            }
            None => false,
        }
    }

    fn queue_pending_capture(&mut self, content: Content) {
        if self.pending_captures.len() >= MAX_PENDING_CAPTURES {
            self.pending_captures.pop_front();
        }
        self.pending_captures.push_back(content);
    }

    fn handle_storage_event(&mut self, event: StorageEvent, cx: &mut Context<Self>) {
        match event {
            StorageEvent::Loaded { items, status } => self.apply_loaded(items, status, cx),
            StorageEvent::Captured(outcome) => self.apply_capture_outcome(outcome, cx),
            StorageEvent::Touched {
                id,
                found,
                updated_at,
                activity_seq,
            } => {
                if found {
                    self.history.apply_touch(id, activity_seq, updated_at);
                }
                self.hovered = None;
                self.reconcile_selection(cx);
            }
            StorageEvent::PinChanged { id, found, pinned } => {
                self.pin_pending.remove(&id);
                if found {
                    self.history.set_pinned(id, pinned);
                }
                self.hovered = None;
                self.reconcile_selection(cx);
            }
            StorageEvent::Deleted { id, found } => {
                self.pin_pending.remove(&id);
                if found {
                    self.history.remove(id);
                    self.sync_images(cx);
                }
                self.reconcile_selection(cx);
            }
            StorageEvent::Cleared => self.apply_local_clear(cx),
            StorageEvent::Error { op, id, message } => {
                if op == StorageOp::SetPinned
                    && let Some(id) = id
                {
                    self.pin_pending.remove(&id);
                }
                self.report_storage_error(format!("{}失败：{message}", op.label()));
            }
            StorageEvent::Degraded(reason) => {
                if matches!(
                    self.storage_state,
                    HistoryStorage::Ready | HistoryStorage::Degraded(_)
                ) {
                    self.storage_state = HistoryStorage::Degraded(reason);
                }
            }
            StorageEvent::Halted(reason) => self.fall_back_to_memory(reason, cx),
            StorageEvent::Stopped => self.fall_back_to_memory(
                "历史存储线程已停止，后续记录只保存在内存中，请重启 in-paste".to_owned(),
                cx,
            ),
        }
        cx.notify();
    }

    /// 运行中失去存储：保留当前列表，之后的操作都在内存里完成。
    fn fall_back_to_memory(&mut self, reason: String, cx: &mut Context<Self>) {
        self.on_storage_lost(reason);
        let pending: Vec<Content> = self.pending_captures.drain(..).collect();
        if !pending.is_empty() {
            for content in pending {
                self.history.capture(content);
            }
            self.after_history_change(cx);
        }
    }

    fn apply_loaded(&mut self, items: Vec<Item>, status: StorageStatus, cx: &mut Context<Self>) {
        match status {
            StorageStatus::Unavailable(reason) => {
                self.storage = None;
                self.storage_state = HistoryStorage::Unavailable(reason);
                let pending: Vec<Content> = self.pending_captures.drain(..).collect();
                for content in pending {
                    self.history.capture(content);
                }
                // 剪贴板是按持久化模式以 Baseline 安装的；内存模式恢复“启动时导入当前剪贴板”。
                if let Some(clipboard) = &self.clipboard
                    && let Err(error) = clipboard.import_current()
                {
                    self.error = Some(format!("剪贴板采集已停止：{error}"));
                }
                self.after_history_change(cx);
            }
            StorageStatus::Ready => {
                self.apply_snapshot(items, HistoryStorage::Ready, cx);
            }
            StorageStatus::Degraded(reason) => {
                self.apply_snapshot(items, HistoryStorage::Degraded(reason), cx);
            }
        }
    }

    fn apply_snapshot(&mut self, items: Vec<Item>, state: HistoryStorage, cx: &mut Context<Self>) {
        self.history.replace(items);
        self.storage_state = state;
        let pending: Vec<Content> = self.pending_captures.drain(..).collect();
        for content in pending {
            if !self.send_storage(StorageCommand::Capture(content.clone())) {
                self.history.capture(content);
            }
        }
        self.after_history_change(cx);
    }

    fn apply_capture_outcome(&mut self, outcome: CaptureOutcome, cx: &mut Context<Self>) {
        let CaptureOutcome {
            change,
            evicted,
            error,
        } = outcome;
        if let Some(error) = error {
            self.report_storage_error(error);
        } else {
            self.error = None;
        }
        match change {
            Some(CaptureChange::Inserted(item)) => self.history.insert_committed(item),
            Some(CaptureChange::Touched {
                id,
                updated_at,
                activity_seq,
            }) => self.history.apply_touch(id, activity_seq, updated_at),
            None => {}
        }
        for id in evicted {
            self.history.remove(id);
            self.pin_pending.remove(&id);
        }
        self.hovered = None;
        self.sync_images(cx);
        self.reconcile_selection(cx);
        cx.notify();
    }

    fn after_history_change(&mut self, cx: &mut Context<Self>) {
        self.hovered = None;
        self.sync_images(cx);
        self.reconcile_selection(cx);
        cx.notify();
    }

    fn apply_local_clear(&mut self, cx: &mut Context<Self>) {
        self.history.clear();
        self.selected = None;
        self.hovered = None;
        self.scroll = 0.0;
        self.pin_pending.clear();
        self.preview_state.update(cx, |state, cx| {
            *state = PreviewState::default();
            cx.notify();
        });
        self.sync_images(cx);
        self.refresh_preview(cx);
        cx.notify();
    }

    fn visible(&self, query: &str) -> Vec<usize> {
        let query = query.trim().to_lowercase();
        (0..self.history.items.len())
            .filter(|&i| self.history.items[i].kind.matches_tab(self.tab))
            .filter(|&i| self.history.items[i].matches_query(&query))
            .collect()
    }

    fn selected_item(&self, cx: &App) -> Option<Item> {
        if self.view != View::List {
            return None;
        }
        let id = self.selected?;
        let query = self.query(cx);
        let visible = self.visible(&query);
        visible
            .iter()
            .map(|&real| &self.history.items[real])
            .find(|item| item.id == id)
            .cloned()
    }

    /// 选中行在卡片内的逻辑位置，以及预览窗口的左上角/相对主窗的位置。
    fn preview_placement(&self, pos: usize) -> (f32, f32, PreviewSide) {
        let row_h = row::height(pos) - 1.0;
        let row_top = LIST_TOP
            + if pos == 0 {
                0.0
            } else {
                (ROW0_H - 1.0) + (pos as f32 - 1.0) * (ROW_H - 1.0)
            }
            - self.scroll;

        // 主窗 window bounds 可能包含不可见的 DWM 边框；用 viewport 和卡片尺寸差
        // 估一个内容区原点，避免预览跟着边框偏移。
        let inset_x = ((f32::from(self.main_bounds.size.width) - self.card_w) / 2.0).max(0.0);
        let inset_y = ((f32::from(self.main_bounds.size.height) - self.card_h) / 2.0).max(0.0);
        let content_x = f32::from(self.main_bounds.origin.x) + inset_x;
        let content_y = f32::from(self.main_bounds.origin.y) + inset_y;

        let y = content_y + row_top + row_h / 2.0 - PREVIEW_H / 2.0 - PREVIEW_MARGIN;
        let right_x = content_x + self.card_w + PREVIEW_GAP - PREVIEW_MARGIN;
        let left_x = content_x - PREVIEW_GAP + PREVIEW_MARGIN - PREVIEW_WIN_W;

        // 右侧放得下就放右侧；放不下且左侧放得下就放左侧。
        // 两边都不够时选空间更大的一边（极端情况下仍可能压到主窗或屏幕边）。
        let mut side = PreviewSide::Right;
        if let Some((work_left, _, work_right, _)) = win::work_area(self.main_hwnd, self.main_scale)
        {
            let fits_right = right_x + PREVIEW_WIN_W + PREVIEW_SCREEN_MARGIN <= work_right;
            let fits_left = left_x >= work_left + PREVIEW_SCREEN_MARGIN;
            if !fits_right && fits_left {
                side = PreviewSide::Left;
            } else if !fits_right && !fits_left {
                let right_space = work_right - (right_x + PREVIEW_WIN_W);
                let left_space = left_x - work_left;
                if left_space > right_space {
                    side = PreviewSide::Left;
                }
            }
        }

        let x = match side {
            PreviewSide::Right => right_x,
            PreviewSide::Left => left_x,
        };
        (x, y, side)
    }

    fn create_preview_window(&mut self, cx: &mut Context<Self>, x: f32, y: f32) -> Option<isize> {
        let state = self.preview_state.clone();
        let owner = self.main_hwnd;
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(x), px(y)),
                size(px(PREVIEW_WIN_W), px(PREVIEW_WIN_H)),
            ))),
            titlebar: None,
            focus: false,
            show: true,
            kind: WindowKind::PopUp,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            window_background: WindowBackgroundAppearance::Transparent,
            ..Default::default()
        };

        let opened = open_window(options, cx, move |window, cx| {
            let view = cx.new(|cx| PreviewWindow::new(state.clone(), cx));
            if let Some(hwnd) = win::hwnd_of(window) {
                // 先藏起来；exstyle/owner 在创建阶段完成，WndProc 在创建后再补装。
                win::prepare_preview(hwnd, owner);
                win::set_cloaked(hwnd, true);
            }
            view
        });

        let (handle, _view) = match opened {
            Ok(opened) => opened,
            Err(err) => {
                eprintln!("[in-paste] preview window failed: {err:#}");
                return None;
            }
        };
        let hwnd = match handle.update(cx, |_, window, _| win::hwnd_of(window)) {
            Ok(Some(hwnd)) => hwnd,
            _ => {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
                return None;
            }
        };
        // GPUI 已经在 Windows 事件层把 WM_MOUSEACTIVATE 固定成 MA_ACTIVATE，
        // 必须在窗口创建完成后子类化，才能让点击预览不抢焦点。
        win::fix_preview_activation(hwnd);
        win::set_cloaked(hwnd, true);
        self.preview_window = Some(hwnd);
        Some(hwnd)
    }

    /// 启动时预创建预览窗口并 cloak，避免第一次选中时再走窗口创建。
    pub fn precreate_preview(&mut self, cx: &mut Context<Self>) {
        if self.preview_window.is_some_and(win::is_window) {
            return;
        }
        let (x, y, _) = self.preview_placement(0);
        let _ = self.create_preview_window(cx, x, y);
    }

    fn ensure_preview_window(&mut self, cx: &mut Context<Self>) -> Option<isize> {
        if let Some(hwnd) = self.preview_window
            && win::is_window(hwnd)
        {
            return Some(hwnd);
        }
        self.preview_window = None;
        let pos = self.selected_position(cx)?;
        let (x, y, _) = self.preview_placement(pos);
        self.create_preview_window(cx, x, y)
    }

    fn refresh_preview(&mut self, cx: &mut Context<Self>) {
        if !self.panel_visible {
            if let Some(hwnd) = self.preview_window {
                win::set_cloaked(hwnd, true);
            }
            return;
        }
        let Some(item) = self.selected_item(cx) else {
            if let Some(hwnd) = self.preview_window {
                win::set_cloaked(hwnd, true);
            }
            return;
        };
        let Some(hwnd) = self.ensure_preview_window(cx) else {
            return;
        };
        let Some(pos) = self.selected_position(cx) else {
            return;
        };
        let (x, y, side) = self.preview_placement(pos);

        let image = self.image_for(&item.content);
        self.preview_state.update(cx, |state, cx| {
            if state.item.as_ref() != Some(&item) || state.side != side || state.image != image {
                state.item = Some(item);
                state.image = image;
                state.side = side;
                cx.notify();
            }
        });
        win::move_window(hwnd, x, y, PREVIEW_WIN_W, PREVIEW_WIN_H, self.main_scale);
        win::set_cloaked(hwnd, false);
        win::set_topmost(hwnd, self.pinned);
    }

    // ---------------------------------------------------------------- 动作（供 toolbar/row/settings 调用）

    pub fn set_tab(&mut self, tab: usize, cx: &mut Context<Self>) {
        self.tab = tab;
        self.selected = None;
        self.hovered = None;
        self.scroll = 0.0;
        self.refresh_preview(cx);
    }

    /// 置顶开关：翻转 UI 状态并调 win32 topmost。
    pub fn toggle_pin(&mut self, cx: &mut Context<Self>) {
        self.pinned = !self.pinned;
        let pinned = self.pinned;
        // 直接对主窗 hwnd 设置：在当前 view 的 update 里再 update 同一个
        // window handle 不保证执行，之前置顶无效就是这个原因。
        win::set_topmost(self.main_hwnd, pinned);
        if let Some(hwnd) = self.preview_window {
            win::set_topmost(hwnd, pinned);
        }
        cx.notify();
    }

    pub fn toggle_capture_pause(&mut self, cx: &mut Context<Self>) {
        if let Some(clipboard) = &mut self.clipboard {
            if let Err(error) = clipboard.set_capture_paused(!clipboard.capture_paused()) {
                self.error = Some(format!("无法切换剪贴板采集状态：{error}"));
            }
            cx.notify();
        }
    }

    pub fn clear_history(&mut self, cx: &mut Context<Self>) {
        if let Some(clipboard) = &mut self.clipboard
            && let Err(error) = clipboard.discard_pending_captures()
        {
            self.error = Some(format!("剪贴板采集已停止：{error}"));
        }
        self.pending_captures.clear();
        self.pin_pending.clear();
        if self.storage_active() {
            if !self.send_storage(StorageCommand::Clear) {
                self.apply_local_clear(cx);
            }
        } else {
            self.apply_local_clear(cx);
        }
    }

    pub fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.view = View::Settings;
        self.selected = None;
        self.refresh_preview(cx);
    }

    pub fn back_to_list(&mut self) {
        self.view = View::List;
    }

    pub fn exit(&mut self, cx: &mut Context<Self>) {
        // 现在是两个原生窗口（主窗 + 预览窗），单独 remove 主窗会把预览窗留下；
        // 退出走应用级 quit，让 GPUI 一并关闭所有窗口。
        cx.quit();
    }

    pub fn on_row_select(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = if self.selected == Some(id) {
            None
        } else {
            Some(id)
        };
        self.refresh_preview(cx);
        // 选中行后把键盘焦点留在搜索框：预览窗口是 no-activate 的，
        // 不会抢焦点；这里保持“选中后继续输入搜索”的手感。
        self.search.update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    pub fn on_row_action(&mut self, id: u64, action: row::RowAction, cx: &mut Context<Self>) {
        match action {
            row::RowAction::Copy => {
                if self.copying {
                    return;
                }
                let Some(item) = self.history.items.iter().find(|item| item.id == id) else {
                    return;
                };
                let result = match &self.clipboard {
                    Some(clipboard) => clipboard.copy(id, item.content.clone()),
                    None => Err(std::io::Error::other("剪贴板监听未就绪")),
                };
                match result {
                    Ok(()) => {
                        self.copying = true;
                        self.error = None;
                    }
                    Err(error) => self.error = Some(format!("复制失败：{error}")),
                }
            }
            row::RowAction::Pin => {
                if self.pin_pending.contains(&id) {
                    return;
                }
                let Some(item) = self.history.items.iter().find(|item| item.id == id) else {
                    return;
                };
                let pinned = !item.pinned;
                if self.storage_active() {
                    self.pin_pending.insert(id);
                    if !self.send_storage(StorageCommand::SetPinned { id, pinned }) {
                        self.pin_pending.remove(&id);
                        self.history.set_pinned(id, pinned);
                    }
                } else {
                    self.history.set_pinned(id, pinned);
                }
            }
            row::RowAction::Delete => {
                if self.storage_active() {
                    if !self.send_storage(StorageCommand::Delete(id)) {
                        self.history.remove(id);
                        self.sync_images(cx);
                    }
                } else {
                    self.history.remove(id);
                    self.sync_images(cx);
                }
            }
        }
        self.hovered = None;
        self.reconcile_selection(cx);
        cx.notify();
    }

    fn selected_position(&self, cx: &App) -> Option<usize> {
        let id = self.selected?;
        self.visible(&self.query(cx))
            .iter()
            .position(|&real| self.history.items[real].id == id)
    }

    fn reconcile_selection(&mut self, cx: &mut Context<Self>) {
        if let Some(pos) = self.selected_position(cx) {
            self.ensure_visible(pos, cx);
        } else {
            self.selected = None;
            let count = self.visible(&self.query(cx)).len();
            let total = if count == 0 {
                0.0
            } else {
                ROW0_H + (count - 1) as f32 * ROW_H
            };
            self.scroll = self
                .scroll
                .min((total - (self.card_h - LIST_TOP - LIST_BOTTOM_PAD)).max(0.0));
        }
        self.refresh_preview(cx);
    }

    fn set_panel_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        let foreground = win::foreground();
        let panel_has_focus =
            foreground == self.main_hwnd || Some(foreground) == self.preview_window;
        self.panel_visible = visible;
        self.hovered = None;
        win::set_cloaked(self.main_hwnd, !visible);
        if visible {
            if !panel_has_focus && foreground != 0 {
                self.previous_foreground = foreground;
            }
            self.focus_search(cx);
            let _ = self
                .window
                .update(cx, |_, window, _| window.activate_window());
        }
        self.refresh_preview(cx);
        if !visible {
            let previous = std::mem::take(&mut self.previous_foreground);
            if panel_has_focus && win::is_window(previous) && previous != win::shell_window() {
                win::set_foreground(previous);
            }
        }
        cx.notify();
    }

    fn toggle_panel(&mut self, cx: &mut Context<Self>) {
        self.view = View::List;
        self.set_panel_visible(!self.panel_visible, cx);
    }

    // ---------------------------------------------------------------- 键盘

    fn move_sel(&mut self, delta: isize, cx: &mut Context<Self>) {
        let q = self.query(cx);
        let visible = self.visible(&q);
        if visible.is_empty() {
            return;
        }
        let len = visible.len() as isize;
        let next = match (self.selected_position(cx), delta > 0) {
            (Some(i), true) => (i as isize + 1).min(len - 1),
            (Some(i), false) => (i as isize - 1).max(0),
            (None, true) => 0,
            (None, false) => len - 1,
        };
        self.selected = Some(self.history.items[visible[next as usize]].id);
        self.ensure_visible(next as usize, cx);
        self.refresh_preview(cx);
        self.focus_search(cx);
        cx.notify();
    }

    fn ensure_visible(&mut self, index: usize, cx: &App) {
        let top = if index == 0 {
            LIST_TOP
        } else {
            LIST_TOP + ROW0_H + (index as f32 - 1.0) * ROW_H
        };
        let h = if index == 0 { ROW0_H } else { ROW_H };
        let list_top = LIST_TOP;
        let list_bottom = self.card_h - LIST_BOTTOM_PAD;
        let vis_top = top - self.scroll;
        let vis_bottom = top + h - self.scroll;
        if vis_top < list_top {
            self.scroll -= list_top - vis_top;
        } else if vis_bottom > list_bottom {
            self.scroll += vis_bottom - list_bottom;
        }
        let total = ROW0_H + (self.visible(&self.query(cx)).len().saturating_sub(1)) as f32 * ROW_H;
        let max_scroll = (total - (list_bottom - list_top)).max(0.0);
        self.scroll = self.scroll.clamp(0.0, max_scroll);
    }

    fn on_escape(&mut self, cx: &mut Context<Self>) {
        match self.view {
            View::Settings => {
                self.view = View::List;
                cx.notify();
            }
            View::List => {
                let q = self.query(cx);
                if !q.is_empty() {
                    let handle = self.window;
                    let search = self.search.clone();
                    let _ = handle.update(cx, |_, window, cx| {
                        search.update(cx, |s, cx| s.set_value("", window, cx));
                    });
                    self.selected = None;
                    self.scroll = 0.0;
                    cx.notify();
                } else if self.selected.take().is_some() {
                    cx.notify();
                } else {
                    self.set_panel_visible(false, cx);
                }
            }
        }
        self.refresh_preview(cx);
    }

    fn focus_search(&mut self, cx: &mut Context<Self>) {
        self.view = View::List;
        let handle = self.window;
        let search = self.search.clone();
        let _ = handle.update(cx, |_, window, cx| {
            search.update(cx, |state, cx| state.focus(window, cx));
        });
        cx.notify();
    }

    fn image_for(&self, content: &Content) -> Option<Arc<gpui_kit::Image>> {
        match content {
            Content::Image(image) => self.images.get(&image.hash).cloned(),
            _ => None,
        }
    }

    fn sync_images(&mut self, cx: &mut Context<Self>) {
        let mut active = HashSet::new();
        for item in &self.history.items {
            if let Content::Image(data) = &item.content {
                active.insert(data.hash);
                self.images.entry(data.hash).or_insert_with(|| {
                    Arc::new(gpui_kit::Image {
                        format: gpui_kit::ImageFormat::Png,
                        bytes: data.png.to_vec(),
                        id: data.hash,
                    })
                });
            }
        }
        self.images.retain(|hash, image| {
            if active.contains(hash) {
                true
            } else {
                image.clone().remove_asset(cx);
                false
            }
        });
    }

    // ---------------------------------------------------------------- 剪贴板与平台事件轮询

    /// 后台线程做剪贴板读写，UI 线程只消费结果。
    fn poll(&mut self, instance: &Instance, cx: &mut Context<Self>) {
        while let Some(event) = self.storage.as_ref().and_then(StorageClient::take_event) {
            self.handle_storage_event(event, cx);
        }

        while let Some(event) = self.clipboard.as_ref().and_then(Clipboard::take_event) {
            match event {
                ClipboardEvent::Captured(content) => {
                    self.error = None;
                    if self.storage_connecting() {
                        self.queue_pending_capture(content);
                    } else if self.storage_active() {
                        if !self.send_storage(StorageCommand::Capture(content.clone())) {
                            self.history.capture(content);
                            self.sync_images(cx);
                            self.reconcile_selection(cx);
                        }
                    } else {
                        self.history.capture(content);
                        self.sync_images(cx);
                        self.hovered = None;
                        self.reconcile_selection(cx);
                    }
                }
                ClipboardEvent::Copied(id) => {
                    self.copying = false;
                    self.error = None;
                    let mut touched = false;
                    if self.storage_active() {
                        touched = self.send_storage(StorageCommand::Touch(id));
                    }
                    if !touched
                        && let Some(item) = self.history.items.iter().find(|item| item.id == id)
                    {
                        self.history.capture(item.content.clone());
                        self.sync_images(cx);
                    }
                    self.set_panel_visible(false, cx);
                }
                ClipboardEvent::CopyError(error) => {
                    self.copying = false;
                    self.error = Some(error);
                }
                ClipboardEvent::ReadError(error) => self.error = Some(error),
                ClipboardEvent::WorkerStopped => {
                    self.clipboard = None;
                    self.copying = false;
                    self.error = Some("剪贴板后台线程已停止，请重启 in-paste".into());
                }
            }
            cx.notify();
        }
        if self.last_time_refresh.elapsed() >= Duration::from_secs(60) {
            self.last_time_refresh = Instant::now();
            cx.notify();
        }
        if self.hotkey.as_ref().is_some_and(Hotkey::take_toggle) {
            self.toggle_panel(cx);
        }
        if instance.take_show_request() {
            self.set_panel_visible(true, cx);
        }
        let Some(action) = platform::tray::take_action() else {
            return;
        };
        match action {
            TrayAction::Toggle => self.toggle_panel(cx),
            TrayAction::Settings => {
                self.set_panel_visible(true, cx);
                self.view = View::Settings;
                self.selected = None;
                self.refresh_preview(cx);
                cx.notify();
            }
            TrayAction::Quit => self.exit(cx),
        }
    }

    // ---------------------------------------------------------------- 渲染

    fn render_ui(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let q = self.query(cx);
        let visible = self.visible(&q);
        let selected = self.selected;
        let pinned = self.pinned;
        let capture_paused = self.clipboard.as_ref().map(Clipboard::capture_paused);
        let tab = self.tab;
        let scroll = self.scroll;
        let view_kind = self.view;
        let card_w = self.card_w;
        let card_h = self.card_h;
        let search = self.search.clone();
        let storage_note = self.storage_note();
        let this = cx.entity();

        let mut card = div()
            .id("card")
            .w(px(card_w))
            .h(px(card_h))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .rounded(px(CARD_R))
            .bg(c(CARD_BG))
            .overflow_hidden()
            // 整卡声明为窗口拖动区：交互组件在 mouse down 时停冒泡，
            // 只有空白处（含工具栏留白/列表空白）才会真正拖动窗口。
            .child(
                drag_zone("drag-card")
                    .absolute()
                    .top_0()
                    .left_0()
                    .w_full()
                    .h_full(),
            );

        match view_kind {
            View::List => {
                card = card.child(toolbar::render(&this, tab, pinned, &search));

                let total = ROW0_H + (visible.len().saturating_sub(1)) as f32 * ROW_H;
                let list_h = card_h - LIST_TOP - LIST_BOTTOM_PAD;
                let max_scroll = (total - list_h).max(0.0);
                let v_scroll = this.clone();

                let list_el = div()
                    .id("list")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .pt(pxu(10.))
                    .px(px(ROW_INSET))
                    .overflow_hidden()
                    .on_scroll(move |e, _, cx| {
                        let dy = match e.delta {
                            ScrollDelta::Pixels(p) => f32::from(p.y),
                            ScrollDelta::Lines(p) => p.y * 40.0,
                        };
                        v_scroll.update(cx, |this, cx| {
                            this.scroll = (this.scroll - dy).clamp(0.0, max_scroll);
                            this.refresh_preview(cx);
                            cx.notify();
                        });
                    });

                let rows = if visible.is_empty() {
                    vec![
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(pxu(17.))
                            .text_color(c(MUTED))
                            .child(
                                if self.history.items.is_empty() && self.storage_connecting() {
                                    "正在加载历史…"
                                } else if self.history.items.is_empty()
                                    && capture_paused == Some(true)
                                {
                                    "剪贴板采集已暂停"
                                } else if self.history.items.is_empty() {
                                    "复制文本、链接、图片或文件后，记录会显示在这里"
                                } else {
                                    "没有匹配的剪贴板记录"
                                },
                            )
                            .into_any_element(),
                    ]
                } else {
                    let offset = -scroll;
                    vec![
                        div()
                            .id("list-content")
                            .w_full()
                            .flex()
                            .flex_col()
                            .mt(px(offset))
                            .children(visible.iter().enumerate().map(|(pos, &real)| {
                                let item = &self.history.items[real];
                                let image = self.image_for(&item.content);
                                let is_sel = selected == Some(item.id);
                                let is_hovered = self.hovered == Some(pos);
                                row::render(&this, pos, item, image, is_sel, is_hovered)
                                    .into_any_element()
                            }))
                            .into_any_element(),
                    ]
                };

                card = card.child(list_el.children(rows));
            }
            View::Settings => {
                card = card.child(settings::render_with_state(
                    &this,
                    cx,
                    pinned,
                    self.hotkey_error.as_deref(),
                    capture_paused,
                    !self.history.items.is_empty(),
                    storage_note.as_deref(),
                ));
            }
        }

        if view_kind == View::List
            && let Some(note) = &storage_note
        {
            card = card.child(
                div()
                    .px(px(TOOLBAR_PAD_X))
                    .pb(pxu(8.))
                    .text_size(pxu(15.))
                    .text_color(c(MUTED))
                    .child(note.clone()),
            );
        }

        if let Some(error) = &self.error {
            card = card.child(
                div()
                    .px(px(TOOLBAR_PAD_X))
                    .pb(pxu(12.))
                    .text_size(pxu(16.))
                    .text_color(c(RED))
                    .child(error.clone()),
            );
        }
        // 预览是独立窗口，主窗口的尺寸/位置/内容都不再为它让路。
        div().id("root").size_full().child(card).into_any_element()
    }
}

impl Render for UiApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_ui(cx).into_any_element()
    }
}

/// 注册键盘动作（main 调用一次）。
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("up", MoveUp, None),
        KeyBinding::new("down", MoveDown, None),
        KeyBinding::new("escape", Escape, None),
        KeyBinding::new("ctrl-f", FocusSearch, None),
        // 输入框也会发 PressEnter，copying 标志避免两条路径重复写入。
        KeyBinding::new("enter", CopySelected, None),
    ]);
}

/// 把动作接到 view（open_window 后调用）。
pub fn wire_actions(view: &Entity<UiApp>, cx: &mut App) {
    let v = view.clone();
    cx.on_action(move |_: &MoveUp, cx| {
        v.update(cx, |this, cx| this.move_sel(-1, cx));
    });
    let v = view.clone();
    cx.on_action(move |_: &MoveDown, cx| {
        v.update(cx, |this, cx| this.move_sel(1, cx));
    });
    let v = view.clone();
    cx.on_action(move |_: &Escape, cx| {
        v.update(cx, |this, cx| this.on_escape(cx));
    });
    let v = view.clone();
    cx.on_action(move |_: &FocusSearch, cx| {
        v.update(cx, |this, cx| this.focus_search(cx));
    });
    let v = view.clone();
    cx.on_action(move |_: &CopySelected, cx| {
        v.update(cx, |this, cx| {
            if let Some(id) = this.selected {
                this.on_row_action(id, row::RowAction::Copy, cx);
            }
        });
    });
}

/// 在 UI 线程轮询剪贴板结果及平台事件。
pub fn spawn_poll(view: &Entity<UiApp>, instance: Rc<Instance>, cx: &mut App) {
    let weak = view.downgrade();
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(50))
                .await;
            let Some(view) = weak.upgrade() else {
                break;
            };
            view.update(cx, |this, cx| {
                this.poll(&instance, cx);
            });
        }
    })
    .detach();
}
