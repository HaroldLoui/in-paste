# in-paste

一个轻量、呼出式的 Windows 剪贴板管理器，交互参考 Raycast，使用 **Rust + gpui-kit** 重写。

> 支持文本、链接、图片和文件剪贴板历史，以及全局热键和单实例启动。
>
> 首版最多保留 1000 条，单条 UTF-16 文本上限 2 MiB。历史通过 SQLite 持久化，退出后保留。

## 已实现

- **窗口**：无边框、透明、圆角；卡片铺满窗口；空白处拖动；四边/四角缩放。
- **尺寸**：默认/最小 `350×530`，内容区最大 `520×760`，由 Win32 `WM_GETMINMAXINFO` 限制。
- **工具栏**：搜索胶囊、5 个分类 tab、窗口置顶、设置入口。
- **列表**：文本、链接、图片和文件记录，支持搜索、分类过滤、键盘上下选择以及记录置顶和删除。
- **剪贴板**：用 `AddClipboardFormatListener` 监听变更，后台读写并在剪贴板被占用时重试。保留文本原文。一次复制同时提供图片像素和文件路径或文本时，优先保存图片。资源管理器仅提供路径的复制会保存为文件记录。
- **复制与收起**：Enter/复制按钮写回系统剪贴板，成功后主窗与预览窗一起收起。Esc 依次清搜索、清选中、收起。
- **独立预览窗**：第二个透明原生窗口，预创建、cloak 显隐、按屏幕空间在主窗左侧/右侧自适应，带指向主窗的三角箭头；只展示，不接收交互。
- **设置页**：窗口置顶、暂停剪贴板采集、清空历史、返回和退出。恢复采集时从下一次复制开始记录。清空历史只清除 in-paste 的记录。
- **隐私**：跳过标记为禁止保存到 Windows 剪贴板历史的内容。历史保存在 `%LOCALAPPDATA%\in-paste\history.sqlite3`，清空后不会因重启复活。
- **字体**：`HarmonyOS Sans SC` 主字体，`JetBrains Mono` 等宽字体；快捷键使用等宽字体。
- **窗口置顶**：主窗与预览窗同步 `HWND_TOPMOST`，真实生效。
- **托盘**：左键/菜单显示或隐藏、设置、退出。
- **全局热键** `Ctrl + Shift + V` 显示或收起面板。热键被占用时，设置页会显示提示，也可通过托盘操作。
- **单实例** 在同一 Windows 会话中生效。再次运行会显示已有面板。

## 尚未接入

- 富文本采集与回写。
- 设置持久化、开机自启、安装包。
- 快捷键录入器：gpui-component 的 `Kbd` 只能展示快捷键，不能录制。
- 150% DPI / 混合 DPI / 多屏的完整验证。

## 技术栈

- **语言**：Rust 2024
- **UI**：[gpui-kit](https://gpui-kit.com) `0.9.1`（gpui-pre 0.3.12 + gpui-component + assets）
- **窗口层**：GPUI 原生 Win32 后端 + 自定义 `WndProc`（`WM_NCCALCSIZE`、`WM_NCHITTEST`、`WM_GETMINMAXINFO`、topmost、cloak）
- **系统集成**：`windows-sys` Win32 绑定、`global-hotkey`、`tray-icon`
- **字体**：
  - `assets/fonts/HarmonyOS_Sans_SC_Regular.ttf`
  - `assets/fonts/JetBrainsMono-Regular.ttf`

## 运行

环境：Windows 10/11、支持 edition 2024 的 Rust 工具链。

```powershell
cargo run
```

或构建发布版：

```powershell
cargo build --release
```

说明：

- 项目使用 `#![windows_subsystem = "windows"]`，debug 构建也不会弹出控制台。
- 主窗启动后居中显示；预览窗在启动时预创建并 cloak，选中列表行后显示。
- 可以用 `Ctrl + Shift + V` 或托盘显示和收起面板。

## 项目结构

```text
src/
  main.rs        字体、主题、主窗创建、动作绑定、后台轮询
  theme.rs       设计 token（UI_SCALE、颜色、尺寸、圆角）
  core/          记录模型、分类与搜索过滤
  platform/      Win32 窗口层、剪贴板、全局热键、单实例、托盘
  ui/
    app.rs       应用状态机、选择/过滤/滚动、预览窗生命周期
    toolbar.rs   搜索胶囊、tabs、置顶/设置
    row.rs       列表行
    preview.rs   预览卡 + PreviewWindow / PreviewState + 箭头
    settings.rs  设置页
    icons.rs     图标与资产
```

## 文档

- [开发计划（当前实现、尺寸、里程碑）](docs/PLAN.md)
- [后续开发任务书（业务阶段）](docs/DEV.md)
- [SQLite 剪贴板历史接入设计（详细版）](docs/SQLITE.md)
- [技术评审与窗口层记录](docs/REVIEW.md)（历史文档，§1–§7 为已弃用的 egui 原型）
- [界面示意图](ui.png)

## 路线图

1. **M2 剪贴板核心**：监听、去重、写入、复制后收起。
2. **M3 呼出与隐藏（已实现）**。全局热键、cloak 显隐、托盘显示/隐藏、单实例。
3. **M4 持久化与分发**：SQLite 历史持久化、设置持久化、开机自启、打包。
4. **M5 打磨**：DPI、列表分页或虚拟化、空态和失败态、截图验收。

> 字体文件的使用与再分发请遵循各自字体许可证。
