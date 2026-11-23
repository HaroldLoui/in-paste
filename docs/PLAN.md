# in-paste 开发计划（v3，gpui-kit）

> **状态**：gpui-kit 版 UI 阶段完成（2026-11-15），准备接真实业务。
> **基线**：视觉参考 [`ui.md`](../ui.md)、[`ui.png`](../ui.png)；当前尺寸以本文 §4 为准。
> **历史**：egui 0.37 原型已弃用，见 `REVIEW.md` §1–§7；gpui 窗口层记录见 §8–§9。
> **业务任务拆分**：见 [`DEV.md`](DEV.md)。

> **2026-11-22 实现更新**：文本/链接监听与回写、去重、正文搜索、真实预览、记录置顶/删除已接入。复制成功与 Esc 支持收起，托盘支持显示/隐藏。历史仅保存在内存，最多 1000 条，单条 UTF-16 文本上限 2 MiB。文件/图片/富文本、全局热键、单实例与持久化继续按业务任务书推进。下文 UI 阶段的功能现状保留作阶段基线。

## 1. 产品与范围

轻量级、呼出式的 Windows 剪贴板管理器（Raycast 风格），不是完整的剪贴板管理窗口。

- **窗口**：无边框、透明、圆角；**卡片 = 窗口**。当前默认 `350×530`，最小 `350×530`，最大内容区 `520×760`；空白处拖动，四边/四角缩放。
- **工具栏**两行：搜索胶囊；分类 tab（全部 / 文本 / 图片 / 文件 / 链接）+ 窗口置顶 / 设置。
- **列表**：类型图标块 + 单行截断摘要 + 相对时间；hover 或选中时显示复制 / 置顶 / 删除。
- **预览**：独立透明原生窗口（不是 Popover），在主窗左侧或右侧自动选择，带指向主窗的三角箭头；只展示，不接收交互。
- **呼出方式**：全局热键 `Ctrl + Shift + V`（模块已有，尚未接线）、系统托盘。

本期不做：云同步、跨平台、富文本编辑、完整剪贴板历史管理界面。

## 2. 已确认的决策

| # | 事项 | 结论 |
|---|---|---|
| 1 | 实现框架 | **gpui-kit 0.9.1**（gpui-pre 0.3.12 + gpui-component + assets），edition 2024 |
| 2 | 整体尺寸 | 设计 token 统一按 `UI_SCALE = 2/3` 缩放；卡片默认/最小 `350×530` |
| 3 | 窗口最大尺寸 | 内容区最大 `520×760`，由 WndProc `WM_GETMINMAXINFO` 限制 |
| 4 | 拖动 / 缩放 | 整卡 Drag + `no_drag_div`/`occlude`；`WS_THICKFRAME` + WndProc 子类 |
| 5 | 预览 | **独立透明窗口**；预创建、cloak 显隐、按屏幕空间左右自适应 |
| 6 | 字体 | `HarmonyOS Sans SC` 作 UI 主字体，`JetBrains Mono` 作等宽字体 |
| 7 | 置顶 | 工具栏/设置页的“窗口置顶”= Win32 topmost；主窗和预览窗同步 |
| 8 | 失焦隐藏 | **已移除**；避免和窗口置顶语义冲突，只保留置顶 |
| 9 | 记录置顶 | 只影响列表排序与图标，不影响窗口层级 |
| 10 | 复制语义 | 复制按钮与 Enter 一致：复制 + 隐藏面板（待接业务） |

## 3. 技术栈

- **GUI**：`gpui-kit = "=0.9.1"`（gpui-pre 0.3.12 + gpui-component + assets）。
- **窗口**：GPUI 原生 Win32 后端；`platform/windows.rs` 负责样式加固、`WS_THICKFRAME` + WndProc 子类、cloak、topmost、最小/最大尺寸。
- **透明**：`WindowBackgroundAppearance::Transparent` + 主题根背景置透明。
- **字体**：
  - `assets/fonts/HarmonyOS_Sans_SC_Regular.ttf` → family **`HarmonyOS Sans SC`**
  - `assets/fonts/JetBrainsMono-Regular.ttf` → family **`JetBrains Mono`**
  - 启动时 `TextSystem::add_fonts` 用 `include_bytes!` 加载；同时保留系统 CJK 字体作为回退。
- **热键 / 托盘**：`global-hotkey 0.9` / `tray-icon 0.26.1`；后台线程写原子标记，主循环 50ms 轮询。
- **依赖**：

```toml
gpui-kit = "=0.9.1"
global-hotkey = "0.9"
raw-window-handle = "0.6"
tray-icon = "0.26.1"
```

- Release：`opt-level = 3`、`lto = "thin"`；dev 下对 gpui 相关 crate 单独开 `opt-level = 3`。

## 4. 设计 token 与尺寸

唯一改样式的地方是 [`src/theme.rs`](../src/theme.rs)；所有设计 token 通过 `UI_SCALE = 2/3` 缩放，数字像素字面量用 `pxu()` 保持 1px 描边不消失。

- **卡片**：默认/最小 `350×530`，圆角约 `13.3`；窗口外沿会多出约 16×8 的不可见边框。
- **最大尺寸**：内容区 `520×760`；100% DPI 下 `WM_GETMINMAXINFO` 的 max track 约 `536×768`。
- **工具栏**：左右 padding 20、搜索行约 38.7、搜索与 tabs 间距 8、tabs 行 32；tabs 5 个约 25.3 图标。
- **列表**：起点约 97.3、首行 60、行高 54、左右 inset 6.7、底部 8.7；图标块 42.7；行内按钮 22.7。
- **预览卡**：约 `287×160`，圆角 12；预览窗约 `335×208`，透明留白固定 24px（不随 2/3 缩放）。
- **颜色**：卡片 `#F6F6FD`、选中 `#C6D9FE`、强调 `#0D6BFC`、正文 `#1F2344`、弱化 `#6A7597` 等，全部在 `theme.rs`。

> `theme::window_size` 的预览增量是旧单窗方案遗留；当前预览是独立窗口，不参与主窗尺寸推导。

## 5. 模块结构

```
src/
  main.rs        字体 / 主题 / 主窗创建 / 动作绑定 / 后台轮询
  theme.rs       设计 token（UI_SCALE、颜色、尺寸、圆角）
  core/          纯逻辑：记录模型、分类与搜索过滤
  platform/      Win32：窗口加固/缩放/cloak/topmost、全局热键、托盘
  ui/
    mod.rs       drag_zone / no_drag_div 等公共原语
    app.rs       应用状态机、选择/过滤/滚动、预览窗生命周期
    toolbar.rs   搜索胶囊 + tabs + 置顶/设置
    row.rs       单行：图标块、标题、时间、hover 三按钮
    preview.rs   预览卡 + PreviewWindow / PreviewState + 箭头
    settings.rs  设置页（gpui-component Switch / Button）
    icons.rs     图标与资产
```

## 6. 窗口层（已完成）

细节与源码依据见 `REVIEW.md` §9；这里只保留结论。

### 6.1 拖动

- 卡片子节点铺一层 `window_control_area(WindowControlArea::Drag)`：整卡在 `WM_NCHITTEST` 阶段是 `HTCAPTION`，空白处按住即可拖窗口。
- 交互组件必须挡一下，否则按下会被当成拖标题栏：
  - 点击类（行、tabs、按钮、设置页控件）用 `no_drag_div`（mouse down 停冒泡）；
  - 按住拖动类（搜索输入框、弹层）用 `.occlude()`，走正常客户区鼠标路径；
  - 不要嵌套 Drag 区。
- 组件挡板漏掉会表现为：点击没反应、行 hover 三按钮不出现。

### 6.2 缩放与尺寸上限

- 创建时 `is_resizable: false`（有意为之，让 GPUI `border_offset` 为 0）；`harden` 里加回 `WS_THICKFRAME`。
- WndProc 子类：`WM_NCCALCSIZE` 返回 0；`WM_NCHITTEST` 四边/四角 6 逻辑 px 返回 `HT*`；缩放边缘的 `WM_NCLBUTTONDOWN` 交 `DefWindowProc`。
- `WM_GETMINMAXINFO` 同时设置 min/max track，按当前 DPI 和不可见边框换算；`SetWindowPos` 强行放大也会被夹到上限。
- 用户拉窗口 → `observe_window_bounds` 把 `window.viewport_size()` 回写 `card_w/card_h`，卡片始终铺满。

### 6.3 置顶

- 主窗和预览窗都用 `SetWindowPos(HWND_TOPMOST / HWND_NOTOPMOST)` 设置。
- 直接使用主窗 hwnd；不要在当前 view 的 update 里再 update 同一个 window handle（会不执行）。
- 预览窗在选中行刷新时按 `pinned` 重新同步 topmost。

## 7. 功能现状

### 7.1 已实现

- 窗口：无边框透明圆角、卡片贴边、拖动、四边/四角缩放、最小/最大尺寸、窗口置顶（真实 topmost）、系统托盘。
- 工具栏：搜索胶囊（IME、`Ctrl+F`、`Esc` 清空）、5 个分类 tab 过滤、置顶/设置入口。
- 列表：mock 数据、搜索/分类过滤、选中/hover、行内三按钮的 UI 反馈、滚动与空态。
- 预览：独立原生窗口、左右自适应、三角箭头、预创建与 cloak 显隐。
- 设置页：返回、窗口置顶开关、退出；开关用 `Switch`，返回/退出用 `Button`。
- 字体：HarmonyOS Sans SC + JetBrains Mono 已接入；快捷键用等宽字体。
- 键盘：`↑` / `↓` / `Esc` / `Ctrl+F`。
- 托盘：左键与菜单“显示 / 隐藏”当前是聚焦窗口；菜单设置/退出可用。

### 7.2 未接入（业务阶段）

- 真实剪贴板采集与写入；Enter / 复制按钮 / 删除 / 记录置顶的实际行为。
- 全局热键接线（`platform/hotkey.rs` 已有，`TOGGLE` 未被轮询）。
- 主窗 cloak 显隐（热键 / 托盘 / 复制成功后的收起）。
- 持久化、开机自启、打包。
- 快捷键录入器（`Kbd` 只能展示，需自研带 focus/keydown 的录制视图）。

### 7.3 调试期保留

- 系统托盘、窗口置顶；其余业务行为等业务接线。

## 8. 里程碑

| 阶段 | 内容 | 验收 |
|---|---|---|
| **M1 UI 阶段（已完成）** | 窗口层、工具栏、列表、独立预览窗、设置页、字体、置顶 | 当前 UI 可操作、视觉验收通过 |
| **M2 剪贴板核心** | Windows 剪贴板监听（文本/图片/文件）、去重、写入、复制后收起 | 复制 → 系统剪贴板一致；面板按语义收起 |
| **M3 呼出与隐藏** | 接全局热键、cloak 显隐、托盘显示/隐藏 | 热键唤出/收起稳定，不抢前台 |
| **M4 持久化与分发** | SQLite（或等价）持久化、设置持久化、开机自启、打包 | 重启数据/设置不丢；安装包可运行 |
| **M5 打磨** | DPI 100/125/150、1000 条滚动、空态/加载失败、截图验收 | 验收清单全过，无闪烁/残影 |

## 9. 验收清单（当前阶段）

- [x] 卡片始终铺满窗口：四边贴边、四角圆角完整、无透明留白。
- [x] 空白处拖动窗口；行、按钮、输入框可正常点击；输入框可拖选文本。
- [x] 四边/四角缩放；min `350×530`、max `520×760`；不做最大化。
- [x] 工具栏顺序、搜索胶囊（中文 IME）、tabs 选中态、置顶/设置入口。
- [x] 行结构、hover/选中三按钮、滚动、空态。
- [x] 设置页返回/置顶/退出；置顶后窗口保持最前。
- [x] 托盘左键/菜单可用。
- [x] 100% DPI 实机验证。
- [ ] 150% DPI 补充验证。
- [x] `cargo fmt --check`、`cargo clippy --all-targets`、`cargo build` 全过。

## 10. 风险与取舍

| 风险 | 影响 | 对策 |
|---|---|---|
| gpui-pre 锁定 0.3.12，部分 API 是空实现 | 拖动/缩放要自己接 Win32 | 已用整卡 Drag + WndProc 子类；升级 gpui-kit 时重新验证 |
| “整卡 Drag”与“组件点击”在 WM_NCHITTEST 层互斥 | 漏挡板 → 点击变拖窗口 | `no_drag_div` / `occlude` 契约写进 `ui/mod.rs` 注释与 REVIEW §9 |
| WndProc 子类保存静态旧 proc | 多窗口会互相覆盖 | 主窗/预览窗各有独立静态；再多窗口前改成 per-hwnd |
| 预览窗内容区比窗口窄（不可见边框） | 箭头/卡片位置要用实际测量值 | 左侧卡片内缩 10px；箭头按卡片位置绘制；改动后必须截图验收 |
| 混合 DPI / 多屏 | 尺寸取整、预览定位偏差 | 100% 已验证；150% / 多屏放到 M5 实测 |
| 剪贴板格式/监听 | 漏事件或重复 | M2 用 `AddClipboardFormatListener` 或带序列号轮询 |
| 快捷键录入器 | `Kbd` 不能录制 | 自研 focus + keydown 视图，用 `Kbd` 展示结果 |

## 11. 技术债

- `theme::window_size` 仍保留旧单窗预览增量公式，当前未参与主窗 resize；可后续删除。
- `platform/windows.rs` 的 `begin_drag`、`set_cloaked`、`platform/hotkey.rs` 目前未接线。
- 系统托盘的“显示/隐藏”目前只是聚焦窗口，待 cloak 接入后修正。
- 预览窗透明留白固定 24px，不随 `UI_SCALE` 缩放；若继续缩放 UI 需重新校准箭头。
- 没有单元测试/集成测试；当前靠构建 + 截图脚本验收。

## 12. 质量门

- `cargo fmt --check` / `cargo clippy --all-targets` / `cargo build` 必须全过。
- 窗口层改动需实机验证拖动、缩放、点击/滚动/输入框拖选回归。
- 截图与调试产物放 `.tmp/`（不入库）。
