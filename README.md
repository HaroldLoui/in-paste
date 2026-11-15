# in-paste

一个轻量、呼出式的 Windows 剪贴板管理器，交互参考 Raycast，使用 **Rust + gpui-kit** 重写。

> **当前状态**：UI 阶段已完成，真实剪贴板监听、全局热键、持久化等业务能力尚未接入。  
> 现在可以运行并操作界面，但**还不是日常可用的剪贴板工具**。

## 已实现

- **窗口**：无边框、透明、圆角；卡片铺满窗口；空白处拖动；四边/四角缩放。
- **尺寸**：默认/最小 `350×530`，内容区最大 `520×760`，由 Win32 `WM_GETMINMAXINFO` 限制。
- **工具栏**：搜索胶囊、5 个分类 tab、窗口置顶、设置入口。
- **列表**：mock 数据、搜索与分类过滤、键盘上下选择、hover/选中显示复制/置顶/删除按钮、滚动与空态。
- **独立预览窗**：第二个透明原生窗口，预创建、cloak 显隐、按屏幕空间在主窗左侧/右侧自适应，带指向主窗的三角箭头；只展示，不接收交互。
- **设置页**：gpui-component `Switch` / `Button`；窗口置顶、返回、退出。
- **字体**：`HarmonyOS Sans SC` 主字体，`JetBrains Mono` 等宽字体；快捷键使用等宽字体。
- **窗口置顶**：主窗与预览窗同步 `HWND_TOPMOST`，真实生效。
- **托盘**：左键/菜单显示、设置、退出。

## 尚未接入

- 真实剪贴板采集、写入、去重（文本/图片/文件）。
- `Enter` / 复制按钮 / 删除 / 记录置顶的实际业务行为。
- 全局热键 `Ctrl + Shift + V` 的接线。
- 点卡片外收起、cloak 显隐、托盘显示/隐藏的真实行为。
- 持久化、开机自启、安装包。
- 快捷键录入器：gpui-component 的 `Kbd` 只能展示快捷键，不能录制。
- 150% DPI / 混合 DPI / 多屏的完整验证。

## 技术栈

- **语言**：Rust 2024
- **UI**：[gpui-kit](https://gpui-kit.com) `0.9.1`（gpui-pre 0.3.12 + gpui-component + assets）
- **窗口层**：GPUI 原生 Win32 后端 + 自定义 `WndProc`（`WM_NCCALCSIZE`、`WM_NCHITTEST`、`WM_GETMINMAXINFO`、topmost、cloak）
- **系统集成**：`global-hotkey`、`tray-icon`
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
- 当前没有接全局热键，直接运行 exe 后通过窗口/托盘操作。

## 项目结构

```text
src/
  main.rs        字体、主题、主窗创建、动作绑定、后台轮询
  theme.rs       设计 token（UI_SCALE、颜色、尺寸、圆角）
  core/          记录模型、分类与搜索过滤
  platform/      Win32 窗口层、全局热键、托盘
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
- [技术评审与窗口层记录](docs/REVIEW.md)（历史文档，§1–§7 为已弃用的 egui 原型）
- [视觉设计说明](ui.md)

## 路线图

1. **M2 剪贴板核心**：监听、去重、写入、复制后收起。
2. **M3 呼出与隐藏**：全局热键、cloak 显隐、点外部收起、托盘显示/隐藏。
3. **M4 持久化与分发**：SQLite/等价持久化、设置持久化、开机自启、打包。
4. **M5 打磨**：DPI、长列表、空态/失败态、截图验收。

> 字体文件的使用与再分发请遵循各自字体许可证。
