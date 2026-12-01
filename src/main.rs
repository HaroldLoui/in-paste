//! in-paste —— Windows 呼出式剪贴板管理器（gpui-kit 重写版）。
//!
//! 架构：
//! - `core`     纯逻辑（记录模型 / 过滤）
//! - `platform` 平台壳（Win32 / 热键 / 托盘）
//! - `theme`    设计 token（调样式只动这里）
//! - `ui`       gpui-kit 视图
#![windows_subsystem = "windows"]

mod core;
mod platform;
mod storage;
mod theme;
mod ui;

use std::borrow::Cow;
use std::cell::RefCell;
use std::process::ExitCode;
use std::rc::Rc;

use gpui_kit::component::theme::Theme;
use gpui_kit::*;

use crate::platform::{single_instance::Instance, windows::win};
use crate::ui::icons::AppAssets;

fn main() -> ExitCode {
    let instance = match Instance::start() {
        Ok(Some(instance)) => Rc::new(instance),
        Ok(None) => return ExitCode::SUCCESS,
        Err(error) => {
            Instance::report_startup_error(error);
            return ExitCode::FAILURE;
        }
    };
    let ui_instance = Rc::clone(&instance);
    let previous_foreground = win::foreground();

    let (storage_client, storage_error, storage_shutdown) = match storage::initialize() {
        Ok(storage) => {
            let storage::Storage { client, shutdown } = storage;
            (Some(client), None, Some(shutdown))
        }
        Err(error) => {
            eprintln!("[in-paste] history storage unavailable: {error}");
            (None, Some(error.to_string()), None)
        }
    };
    // 正常退出时 `run` 返回后排空；注销/关机（WM_ENDSESSION）时 gpui 跑完 quit 回调就
    // `process::exit`，`run` 不会返回，所以 quit 回调里也要排空。两条路径只执行一次。
    let storage_shutdown = Rc::new(RefCell::new(storage_shutdown));
    let quit_storage = Rc::clone(&storage_shutdown);

    application().with_assets(AppAssets).run(move |cx| {
        init(cx);
        ui::app::bind_keys(cx);

        cx.on_app_quit(move |_| {
            // 在回调里同步排空，不受 gpui 对 quit future 的 200ms 超时限制。
            if let Some(shutdown) = quit_storage.borrow_mut().take() {
                shutdown.shutdown();
            }
            async {}
        })
        .detach();

        register_fonts(cx);
        Theme::update(cx, |theme| {
            // 字体内部 family 名：SC 版是 "HarmonyOS Sans SC"，不是文件名。
            theme.font_family = "HarmonyOS Sans SC".into();
            theme.mono_font_family = "JetBrains Mono".into();
            theme.font_size = px(16.0 * crate::theme::UI_SCALE);
            theme.mono_font_size = px(13.0 * crate::theme::UI_SCALE);
            // gpui-component RootPlugin 会给根表面刷不透明主题底色，
            // 盖住透明窗口留白 → 置为透明。
            let clear = theme.transparent;
            theme.background = clear;
            theme.tokens.background = clear.into();
        });

        // 卡片撑满窗口：窗口尺寸由卡片推导，不再留透明边。
        let (window_w, window_h) =
            theme::window_size(theme::DEFAULT_CARD_W, theme::DEFAULT_CARD_H, false);
        let opts = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(window_w), px(window_h)),
                cx,
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some("in-paste".into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            window_background: WindowBackgroundAppearance::Transparent,
            focus: true,
            show: true,
            is_movable: true,
            // 边框/缩放由 platform/windows.rs 接管：创建时不加 WS_THICKFRAME，
            // 让 GPUI 的 border_offset 按无边框算（0），harden 里再加回 thick frame
            // 并子类化 WndProc 处理 NCCALCSIZE/NCHITTEST。
            is_resizable: false,
            is_minimizable: false,
            window_min_size: Some(size(px(theme::MIN_CARD_W), px(theme::MIN_CARD_H))),
            ..Default::default()
        };

        let (main_window, main_view) = open_window(opts, cx, move |window, cx| {
            window.set_window_title("in-paste");
            // 样式与缩放接管在首帧前完成；NCCALCSIZE 改成客户区=窗口后要同步一次 viewport。
            if win::harden(window).is_some() {
                eprintln!("[in-paste] hwnd hardened");
            }
            window.bounds_changed(cx);
            let view = cx.new(move |cx| {
                ui::app::UiApp::new(
                    window,
                    previous_foreground,
                    storage_client,
                    storage_error,
                    cx,
                )
            });
            ui::app::wire_actions(&view, cx);
            ui::app::spawn_poll(&view, ui_instance, cx);
            view
        })
        .expect("failed to open window");

        // 预览窗口在主窗建立后预创建；隐藏，选中行时再 cloak 显示。
        main_view.update(cx, |this, cx| this.precreate_preview(cx));

        // 主窗是应用生命周期；它被系统关掉时把所有窗口（包括预览窗）一起退出。
        let main_id = main_window.window_id();
        cx.on_window_closed(move |cx, closed_id| {
            if closed_id == main_id {
                cx.quit();
            }
        })
        .detach();

        eprintln!("[in-paste] gpui rewrite started");
    });

    if let Some(shutdown) = storage_shutdown.borrow_mut().take() {
        shutdown.shutdown();
    }
    ExitCode::SUCCESS
}

/// 注册随应用打包的字体，系统字体交给 Windows 在运行时解析。
fn register_fonts(cx: &mut App) {
    let bundled: [&[u8]; 2] = [
        include_bytes!("../assets/fonts/HarmonyOS_Sans_SC_Regular.ttf"),
        include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf"),
    ];
    let fonts = bundled.into_iter().map(Cow::Borrowed).collect();
    if let Err(error) = cx.text_system().add_fonts(fonts) {
        eprintln!("[in-paste] failed to register bundled fonts: {error}");
    }
}
