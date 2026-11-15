# 计划评审与技术验证（2026-11-09）

> **历史文档**：§1–§7 是已弃用的 egui 0.37 原型；§8–§9 是 gpui-kit 阶段的历史记录。
> 当前实现、尺寸和功能现状以 [PLAN v3](PLAN.md) 为准。

评审对象：`docs/PLAN.md`（v1 草案）、`ui.md`、`ui.png`。
方式：逐像素测量设计稿 + 读 egui/eframe 0.37 源码 + 写 M0 spike 实机跑通（Windows，100% DPI）。
结论：**方向可行，M0 三项决策门全部通过，可以进入 M1。** 但 PLAN 有 6 处需要按实测修正，另有 3 个风险需要在 M3/M4 前解决。

## 1. M0 验证结果

| 决策门 | 结果 | 证据 |
| --- | --- | --- |
| 无边框 + 透明 + 20px 圆角 + 自绘阴影 | 通过（100% 实机；125/150% 用 zoom+resize 模拟） | `docs/m0/01-100pct.png`、`04-dpi125.png`、`05-dpi150.png` |
| 中文 IME：候选窗 / 组合输入 / 实时过滤 | 通过 | `02-ime-compose.png`、`03-ime-filter.png` |
| 第二 viewport：透明 / 无边框 / 贴主窗 / 跟随选中行 / 独立阴影 | 通过（焦点问题有解，见 §3.1） | `01-100pct.png`、`06-keyboard-preview.png` |

其他已验证：

- `ctx.copy_text` 写入系统剪贴板成功（PowerShell `Get-Clipboard` 读回一致）。
- 搜索框持有焦点时，`↑/↓` 仍先被 App 消费，选中行与浮层同步移动。
- 浮层位置由主窗 `outer_rect` 推导（`card.right + 20`，`top = 行中心 - 66`），箭头尖端与选中行中心对齐。
- 透明窗口的圆角外沿与阴影区透明正确，阴影下能看到桌面/后面窗口。

## 2. 对 PLAN 的修正（实现必须遵守）

1. **eframe 0.37 是 Ui-first App trait**：`fn ui(&mut self, ui: &mut egui::Ui, frame: &mut Frame)`（必需），`fn logic(&mut self, ctx, frame)`（可选）；旧的 `update(ctx, frame)` 不再存在。`CentralPanel::show` 也改成接收 `&mut Ui`。
2. **依赖 features 必须是 `["glow", "clipboard"]`**。`default-features = false` 时 egui-winit 的 arboard 剪贴板不启用，`copy_text` 只写进程内 fallback，系统剪贴板不更新。
3. **字体**：`default_fonts` 关闭后 `FontDefinitions::default()` 为空，必须 `ctx.set_fonts()` 手动加 msyh.ttc（face 0）+ segoeui.ttf；TTC 默认取 face 0（微软雅黑）。
4. **设计 token 修正**（实测替换 PLAN 第 5 节）：
   - window.bg `#F3F2FD`（PLAN #F4F5FD）
   - accent `#1468FD`（PLAN #1C6FFB 偏亮；设计稿实测 #176AFC / 按钮 #1066FE）
   - row.selected `#C6D9FE`（PLAN #CCDDFD）
   - preview.bg `#F6F6FD`（PLAN #F8F8FD）
   - row 底色 `#F6F6FC`，比卡片底色略亮，不能与 window.bg 混用
   - Ctrl 胶囊：**半透明深色** `rgba(30,42,70,15/255)`，不是 #E9EBF7；叠在白行 ≈ #E9EBF4，叠在选中行 ≈ #BED0F6
   - 列表：行高 88、列表起点 87（工具栏 78 + 9）、行距 89
   - 预览：430×337、圆角 16、与主窗 gap 20、左缘三角 18×40（尖端距主卡右缘 2px）
   - 底部按钮：复制 111×50 r14，footer 分隔线在卡底 -83
5. **列表最后一行必须画完再裁剪**。当前 spike 用 `if row.bottom() > list_rect.bottom() { break; }` 导致第 5 行完全不画；设计稿是 5 行（第 5 行被卡片底边裁掉一部分）。改为正常绘制 + `with_clip_rect(list_rect)`。
6. **字号**：列表标题 18（PLAN 未定）、时间 13、搜索占位 15–16、预览标题/正文 17–18（行高 34）、按钮 15–16、胶囊 13。spike 里 17/12 偏小。

## 3. 风险与已找到的对策

### 3.1 浮层抢键盘焦点（必须处理）

实测：`with_active(false)` 只能避免创建时激活，**用户点击浮层时 Windows 仍会激活浮层窗口**，主窗失去键盘焦点，搜索/↑↓/Enter 全部失效。

对策（已实测有效）：在浮层闭包里检测 `pointer.any_pressed()`，当浮层已获得焦点时向 ROOT 发送 `ViewportCommand::Focus`。日志顺序为 `preview refocus main → main focused = true`，随后复制按钮仍正常触发、键盘继续可用。

另有创建瞬间的 3 帧焦点抖动（浮层先 focused，主窗随后取回）。M1 若浮层改为"按需显示"，每次显示后都要执行一次回焦。

### 3.2 IME 与 Enter 的冲突

- 组合输入期间按 Enter 会被 IME 消费，不会误触发"复制并关闭"（实测组合 "rust" 后 Enter，主窗未关闭）。
- 提交后再按一次 Enter 才应触发复制关闭——M4 必须显式验证，并在组合状态下禁用 Enter 动作（egui 未暴露"正在组合"标志时，可用 `Event::Ime` 或 `TextEdit` 焦点 + 最近 IME 事件自行跟踪）。

### 3.3 未覆盖项

- 真实 125%/150% DPI：本机只有 100%，用 `set_zoom_factor` + 按比例放大窗口模拟，布局正确；混合 DPI 多显示器仍未测。→ **2026-11-11 已补测**：150% 主屏 + 100% 副屏，启动、选中展开、跨屏拖拽均正常，见 §6。
- 屏幕边缘翻转、下方空间不足的换位（M3）。
- 1000 条滚动性能、虚拟化（M5）。
- 透明区域点击穿透：阴影留白会吞点击，原型可接受；后续可用 `WM_NCHITTEST` 返回 `HTTRANSPARENT`。
- 失焦隐藏与浮层互斥：浮层获得焦点会让主窗失焦。本期原型不做失焦隐藏；若 M5 要加，需要"主窗与浮层都失焦才隐藏"或延时判定。

## 4. 架构决定

- **保留双窗口方案**（PLAN 决策 5 不变），浮层用 `show_viewport_immediate` 每帧驱动位置/尺寸，必须带 §3.1 的回焦逻辑。
- 主窗布局全部用逻辑点（points），窗口 `with_inner_size(868×608)`，由 eframe 按 DPI 自动换算物理像素。
- `window.rs` 职责明确为：主窗/浮层 builder、浮层位置计算、focus 策略；浮层尺寸常量 `18+430+28 × 337+56`。
- 模块结构沿用 PLAN 第 8 节，spike 代码按模块拆分后进入 M1；`icons.rs` 用 24×24 网格、2px 圆角描边重画（当前手绘的 link/image/pdf/pin/trash 均不达设计稿）。
- 状态仍按 PLAN：单一 AppState、`selected` 用 id、Command 枚举。

## 5. 里程碑调整

- M0 完成（0.5 天内），产出 6 张截图 + 本评审。
- M1 增加：模块拆分、`clipboard` feature、focus 回焦、最后一行裁剪、token 落地。
- M1/M2 可合并排期（2–3 天）；M3 的定位/翻转按 §3.3 补测。
- 其余里程碑与工作量维持 PLAN 第 7 节。

## 6. 实现偏差与更新（2026-11-11）

M1 起按实机观感调整了布局与窗口策略，与上文（M0 阶段的计划）存在以下差异：

1. **预览浮层改为单窗口横向扩展**（原计划：第二个 viewport）。选中行后发送 `ViewportCommand::InnerSize(1171×920 设计点)` 把同一个透明窗口加宽，预览卡画在右侧透明区。视觉上保留了 gap 20、左缘三角和独立阴影，但不再是真正的顶层窗口：预览无法超出主窗矩形，也不能独立置顶。M0 验证过的浮层回焦方案（§3.1）仍保留，将来切回双窗口时可直接复用。
2. **工具栏拆成两行**：卡片收窄后单行放不下「5 个分类图标 + 搜索 + 置顶 + 关闭」，按外部反馈改为第一行搜索 + 窗口按钮、第二行分类图标 + 下划线。
3. **尺寸整体缩小 1/3**：设计坐标改为窗口 720×920、主卡 672×816，并新增 `theme::UI_SCALE = 2/3`——布局仍按设计点计算，由 `ctx.set_zoom_factor` 与窗口原生尺寸一起缩到实际界面大小。改一处即可整体缩放。
4. **DPI 修复（本次重点）**：150% 缩放下窗口首帧只绘制左上角、点击列表后才完整。原因：`SetWindowPos` 单位是物理像素，代码却传了 `BASE_W/BASE_H` 逻辑点，窗口只有预期的 2/3。修复：首帧用 `GetDpiForWindow` 换算物理像素（再乘 `UI_SCALE`），并把 `strip_system_frame` 改为返回「本帧是否动过窗口」，动过就 `request_repaint()`。
5. **设计 token 以 `src/theme.rs` 为准**（与 PLAN 第 4 节同步）：图标块 64（设计稿实测，非 ui.md 的 56）、行高 81/首行 90、列表起点 146、搜索胶囊 58 高 r29、Ctrl 胶囊 110×42 r11、预览 431×338 r18。
6. **混合 DPI 实测**：150% 主屏窗口 720×920 物理（=设计点×2/3×1.5），展开 1171×920；拖到 100% 副屏为 781×613，展开后 781×613；拖回 150% 恢复 1172×920（±1px 取整）。截图与取证见 `.tmp/`（未入库）。
7. **仍未实现**：真实剪贴板数据、搜索过滤、键盘导航、复制/置顶/删除动作、托盘与持久化——当前原型只有「点击行 → 选中并展开预览」这一条交互。

## 7. 交互重构与窗口修复（2026-11-11）

按外部反馈重做了交互模型，并修掉两个窗口层问题。§6 中「只有点击选中一条交互」「预览底部按钮组」「Ctrl 胶囊」等描述已过期，以本节为准。

### 7.1 交互模型

1. **删除 `Ctrl + N` 胶囊**：行内不再显示快捷键提示。键盘操作已补齐：`↑`/`↓` 切换选中（自动滚动到可见），`Enter` 复制当前项并收起，`Ctrl + 1..9` 复制对应行，`Delete` 删除当前项，`Esc` 返回/收起。
2. **行内三按钮**：行被 hover **或选中**时，右侧显示「复制 / 置顶 / 删除」三个 34×34 图标按钮；复制 = 复制内容并收起面板。
3. **预览去页脚**：去掉底部按钮组与分隔线，`PREVIEW_H` 338 → 240；操作统一在行内完成。
4. **关闭按钮换成设置齿轮**：工具栏右侧为「窗口置顶」+「设置」；设置页含呼出快捷键、失焦自动隐藏开关、窗口置顶开关、退出、返回。
5. **收起方式**：点卡片/预览外、`Esc`（设置页先返回列表）、失焦自动隐藏（可关）、全局热键 `Ctrl + Shift + V`。
6. **置顶语义**：工具栏置顶 = 窗口 `AlwaysOnTop` + 失焦不隐藏；记录置顶只影响排序与图标。
7. **搜索与键盘**：搜索胶囊是真实 `TextEdit`（支持 IME、`Ctrl+F`、`Esc` 清空），按标题/正文/类型过滤；`↑`/`↓`、`Enter`、`Ctrl+1..9`、`Delete` 已接入。
8. **系统托盘**：左键显示/隐藏；右键菜单含显示/隐藏、设置、退出；托盘事件在后台线程接收后 `request_repaint`，动作统一在 `App::logic` 执行。

### 7.2 窗口层问题与修复

1. **尺寸漂移（+22×+56/次）**：`decorations(true)` 时 winit 在 visible / 尺寸等 flag 变化后会按「有装饰」重贴 `WS_CAPTION` 等样式，而每帧剥样式没有补偿客户区 → 客户区变大 → 卡片自适应把窗口再撑大 → 死循环。改为 `with_decorations(false)` 创建。
2. **顶部 1px 亮线**：winit 无装饰窗口的客户区原点比窗口低 1px（实测 `window=(920,340)` / `client=(920,341)`），透明窗口下露成一条亮线；换 DWM 边框色、cloak 隐藏都只是绕开表象（用红色 clear_color 验证过第 0 行不由 egui 绘制）。修复：首帧 `SetWindowSubclass` 接管 `WM_NCCALCSIZE`，wParam=TRUE 时直接返回 0，让客户区 = 整窗。DPI 变化与 cloak 往返后仍有效（顶部第 0 行像素由 `#D0DEEC` 变为桌面底色）。
3. **隐藏方式**：`ViewportCommand::Visible(false)` 走 `ShowWindow`，重新显示后顶部会留 1px 条带；改用 DWM cloak（`DWMWA_CLOAK`），并按需把前台还给唤出前的窗口。
4. **样式拉锯收尾（2026-11-11 晚）**：winit 的样式重写无法靠「每帧剥掉」彻底解决，改为首帧子类化后在 `WM_STYLECHANGING` 里过滤即将写入的装饰位（并把 `WS_EX_TOOLWINDOW` 固定、清 `WS_EX_APPWINDOW`）；同时关掉 DWM 非客户区渲染并 `RedrawWindow` 清缓存帧。置顶不再发 `ViewportCommand::WindowLevel`（它同样会触发整写样式），改为直接 `SetWindowPos(HWND_TOPMOST / HWND_NOTOPMOST)`。
5. **“标题栏闪烁”主因是控制台窗口（2026-11-11 晚修正）**：抓帧 + 窗口枚举确认，闪的那条标题栏属于 **debug 构建的控制台窗口**（`class=CASCADIA_HOSTING_WINDOW_CLASS`，标题是 exe 路径），它被置顶面板挡住大半，只从面板的**透明留白**里透出来；焦点切换时控制台标题栏在激活/非激活配色间切换，看起来像我们的窗口装饰闪了一下。用 `-WindowStyle Hidden/Minimized` 消掉控制台后闪帧为 0。修复：`src/main.rs` 始终 `windows_subsystem = "windows"`（debug 也是），不再创建控制台窗口。

### 7.3 拖动与缩放

- 拖动：工具栏留白 / 卡片上下留白 → `ViewportCommand::StartDrag`。
- 缩放：四边四角 7px 热区，最小卡片 460×420（窗口 508×484）。位移用 `GetCursorPos` 的**屏幕绝对坐标** + 固定对边计算；早期用窗口内相对坐标会把「窗口移动」重复计入，出现越拉越大的正反馈。
- 首帧兜底：Ui-first 首帧的 `content_rect` 可能是 `15000×15000`，尺寸同步逻辑跳过 > 8000 的值。

### 7.4 验证

- 150% 主屏：启动 720×920；选中 1171×920；复制后 cloak 隐藏；热键唤回 720×920；失焦隐藏；置顶后失焦保持；关自动隐藏后失焦保持。
- 缩放：东边 +80 → 797×920；北边外拉 → 高度增加、位置同步；右下角内收 → 尺寸按位移减少；最小尺寸生效。
- 100% 副屏：收起 480×613、展开 781×613；cloak 往返与顶部均无亮线。
- 抓帧验证：GUI 子系统构建下，pin 点击 / 失焦 / 获焦 / 设置页来回均为 0 闪帧（修复前同一脚本稳定抓出 4–6 帧）。
- 质量门：`cargo build` / `clippy --all-targets` 0 warning，`fmt --check` 通过。

### 7.5 已知缺陷（2026-11-11）

- **标题残影（已修复）**：抓帧确认残影只有窗口标题文字（没有标题栏底板），在激活、点击置顶、焦点切换时会出现。窗口始终是工具窗、不需要标题，因此首帧初始化时用 `SetWindowTextW(hwnd, L"")` 清空标题后，激活/置顶/焦点切换均不再出现 `in-paste` 残影（2026-11-11 补丁）。


## 8. gpui-kit 重写（2026-11-12）

### 8.1 决策背景

- 标题残影在 egui/winit 路线上反复修补仍存在（§7.5 标"已修复"与实际不符）。
- 评估 gpui-kit（Longbridge，非 Zed 官方）与 windows-reactor（微软实验品，lib.rs 标 not recommended）。
- 结论：**推倒重写，分支 `feat/gpui-rewrite`**；windows-reactor 太早且锁死 Windows。

### 8.2 阶段 0 spike（`spike/`，7/7 通过）

| 项 | 结果 |
|---|---|
| 标题残影 | GPUI 原生 Win32 + harden 后未复现 |
| IME / 置顶 / cloak / hwnd | 全部可用 |
| 样式 | token 可迁移；白底灰晕来自 BoxShadow，按反馈去掉阴影/描边 |
| CJK 字体 | YaHei 正常 |

新坑（已写入重写代码规避）：
1. gpui-component RootPlugin 给根表面刷不透明主题底色 → `Theme::update` 置透明；
2. 卡片 `BoxShadow` 白底显灰 → 按需求去掉，只留卡片本体。

### 8.3 重写架构

```
src/
  core/       纯逻辑（model，无 Ctrl+数字）
  platform/   windows.rs（hwnd/样式/缩放 WndProc 子类/cloak/置顶）+ hotkey + tray
  theme.rs    设计 token（唯一改样式处）
  ui/         app / toolbar / row / preview / settings / icons
  main.rs     字体 / 主题 / 窗口 / 动作绑定 / 轮询任务
```

- 质量门：`cargo build` / `clippy --all-targets` / `fmt --check` 全过。
- 与 egui 版差异：无 Ctrl+数字；无卡片阴影/描边；图标换 Lucide；预览改单窗 resize 展开。

### 8.4 待办（阶段 2+）

- ~~窗口边缘自定义缩放~~ ✅ 2026-11-13，见 §9.3
- ~~拖动热区~~ ✅ 2026-11-13，见 §9.2
- 预览卡：已改为独立透明窗口（`945a4fe`），保留左右箭头；不再用 Popover / 单窗横向扩展
- 真实剪贴板 / 持久化 / 自启（原 M3–M5）

## 9. 窗口层收尾：拖动与缩放（2026-11-13，gpui-kit）

本节覆盖 §8.4 里"拖动/缩放未完成"的两项，最终形态以本节为准；§7.3 是 egui 版方案，已不适用。

### 9.1 布局：卡片 = 窗口

- 去掉窗口四周的 24/40/64 透明留白；root 不再有 padding，卡片直接铺满窗口。
- `theme::window_size` 只负责卡片（预览增量保留但暂不参与）；该节记录时的最小尺寸是 `500×420`，后来统一 `UI_SCALE=2/3` 并调整为当前 `350×530`，最大内容区 `520×760`（以 PLAN v3 为准）。
- 用户拖窗口 → `observe_window_bounds` 把 `window.viewport_size()` 回写 `card_w/card_h`；主卡加 `flex_shrink_0`，选行渲染预览元素时不会压缩主卡。

### 9.2 拖动：整卡 Drag + 交互组件挡板

- 卡片子节点铺一层 `window_control_area(WindowControlArea::Drag)`：整卡在 `WM_NCHITTEST` 阶段是 `HTCAPTION`，空白处按住即可拖窗口。
- 交互组件必须"挡一下"，否则按下会被当成拖标题栏：
  - **点击类**（行、tabs、置顶/设置、设置页返回/开关/退出）用 `no_drag_div`（`on_any_mouse_down` 停冒泡）。不停会让 NC MouseDown 交给 `DefWindowProc` 进入移动循环：click 永远完不成，`pending_mouse_down` 卡住还会抑制 hover——表现就是"行选中/悬停时三个 action 按钮不出现"。
  - **按住拖动类**（搜索输入框，以后滑杆/拖拽手柄/弹层）用 `.occlude()`。整卡 Drag 下鼠标移动走 NC 通道，`pressed_button` 恒为 `None`；停冒泡只能保住 click，保不住拖动手势。
- 不要嵌套 Drag 区：控制区回调只判断"命中栈里有没有"，父级会先命中。
- 源码位置：`ui/mod.rs` 的 `drag_zone` / `no_drag_div`，`ui/row.rs`、`ui/toolbar.rs`、`ui/settings.rs`。

### 9.3 缩放：WS_THICKFRAME + WndProc 子类

- 创建时 `is_resizable: false` 是**有意为之**：GPUI 的 `border_offset` 按无边框算 0，避免客户区/窗口尺寸换算偏差；`harden` 里再加回 `WS_THICKFRAME`。
- `harden` 用 `SetWindowLongPtrW(GWLP_WNDPROC)` 子类化，保存旧 proc：
  - `WM_NCCALCSIZE`（wParam=TRUE）返回 0：客户区 = 整窗，卡片贴边；最大化时放行。
  - `WM_NCHITTEST`：距四边/四角 6 逻辑 px（按 DPI 缩放）返回 `HTLEFT/.../HTBOTTOMRIGHT`；其余转发 GPUI（整卡 Drag）。
  - 缩放边缘的 `WM_NCLBUTTONDOWN` **直接交 `DefWindowProc`**，不能转给 GPUI——边缘压在行上时会被 `no_drag_div` 的 `stop_propagation` 吞掉，系统 sizing loop 起不来。
  - 其余消息 `CallWindowProcW` 转发给 GPUI。
- DWM 非客户区渲染仍关闭（不画边框）；光标由 `WM_SETCURSOR` 给出缩放形状。顶部最外 6px 归 resize，18px 拖拽带实际剩 12px。
- 已知取舍：不做最大化/最小化；边缘热区优先于拖拽和组件点击；如果以后要"按住组件也能拖"，不能靠 `window_control_area`，要在事件层做阈值拖动（`begin_drag` + post 消息/子类化，避免 `SendMessage` 重入 GPUI 借用）。

### 9.4 验证与质量门

- 实机验证（100% / 150%）：四边/四角缩放、最小尺寸、放大后卡片铺满、缩小后底部圆角完整、整卡拖拽、行点击/hover/三按钮、tabs/置顶/设置、搜索框聚焦与拖选、列表滚轮、设置页控件。
- `cargo fmt --check` / `cargo clippy --all-targets` / `cargo build` 全过。
- 相关提交：`198c3a7` 整卡拖拽、`26a6684` 缩放平台层、`7f1301b` 卡片跟随窗口、`74c31fe` 挡板边界注释。
