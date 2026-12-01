# SQLite 剪贴板历史接入设计（详细版）

> 状态：已实现（2026-12-01，v1 schema）；本文件保留为设计与实现说明。实现与原设计的出入就地标注“实现：”；未实现的只剩缩略图/按需取图（§9.4 二期）和“重建数据库”入口（§7.3、§10.1）。
> 基线：2026-11-30 的 `main`；gpui-kit 0.9.1，剪贴板监听/回写、热键、托盘、单实例已接入，历史由 SQLite 持久化。
> 范围：把 `UiApp` 的内存历史换成 SQLite 持久化，保留现有的 1000 条上限、内容分类、搜索、置顶和清空语义。
> 关联：[PLAN.md](PLAN.md) 的 M4、[DEV.md](DEV.md) 的 P1 持久化、[REVIEW.md](REVIEW.md) 的窗口层记录。
>
> 本文在原先 103 行接入草案的基础上重写。原草案的方向和产品结论保留；实现层有几处调整（统一摘要、`byte_size`、`Item.activity_seq`、启动基线、配额），集中列在 §5.4。

## 0. 摘要

- 新增 `src/storage/`。一个后台线程独占一个 `rusqlite::Connection`，通过命令/结果通道与 GPUI 主线程通信；UI 线程不做磁盘 I/O。
- 三张表：`clips`（列表字段 + 文本正文）、`clip_files`（有序文件路径，UTF-16LE）、`clip_images`（PNG 原始字节）。全部 `STRICT`，子表外键级联删除。
- 去重统一用 SHA-256 摘要选中候选，再比较完整内容；文本保留首尾空白，图片比较尺寸与 PNG 字节，文件比较有序路径。
- 排序键是 `(pinned DESC, activity_seq DESC)`；`activity_seq` 在写事务内递增，避免同一毫秒内多次操作排序不稳定。
- 写入即事务：采集、复制回写（Touch）、置顶、删除、清空各一条命令；提交成功后才把变化应用回 UI，失败保留最后一次已提交状态。
- 启动时先迁移再加载快照；加载期间到达的新采集按顺序排在快照之后。持久化模式下**不再导入启动前就在系统剪贴板里的内容**（见 §3.5）。
- 首版用默认回滚日志（`journal_mode=DELETE`）+ `synchronous=FULL`，单连接；WAL 作为后续并发读的选项（§6.5）。
- 图片内存是最大的规模风险：一期全量加载，并设置触发条件；二期再做缩略图和按需取图（§9.4）。

## 1. 现状、目标与边界

### 1.1 代码现状

| 位置 | 现状 |
| --- | --- |
| [`core::model`](../src/core/model.rs) | `Item { id: u64, kind, title, content, created_at, updated_at, pinned }`；`History` 在内存里做去重、排序、裁剪（`MAX_ITEMS = 1000`）。排序键为 `(pinned, updated_at, id)`。 |
| [`platform::clipboard`](../src/platform/clipboard.rs) | 独立工作线程；`Event::{Captured, Copied(id), ReadError, CopyError, WorkerStopped}`；采集暂停通过 `CaptureState { revision, paused }` 过滤；用 `GetClipboardOwner` 跳过自身回写；读取 Windows 历史排除标记。 |
| [`ui::app`](../src/ui/app.rs) | `UiApp::poll` 每 50ms 消费剪贴板事件；`Captured` 直接调用 `history.capture`；`Copied` 把记录重新 `capture` 以置前；置顶/删除直接改内存；清空先 `discard_pending_captures` 再清列表。 |
| [`main`](../src/main.rs) | `Instance::start()` 选主实例后建窗口；`UiApp::new` 里安装热键、剪贴板监听和托盘；主窗关闭时 `cx.quit()`。 |

### 1.2 目标

1. 退出重启后，历史内容、类型、置顶状态和相对时间仍然正确。
2. 重启后不重复、不丢已提交记录、不出现半写入（父行有、子行缺）的记录。
3. 采集、复制回写、置顶、删除、清空的行为与当前内存版一致；清空后不会因为重启把系统剪贴板里的旧内容重新收录。
4. 存储失败不阻塞 UI，不把界面拖进不一致状态；数据库不可用时仍能以内存模式继续用。
5. 保留后续扩展点：按需取图、容量配额、设置持久化、备份/导出。

### 1.3 非目标

- 富文本（`CF_HTML`）采集与回写。
- 跨设备同步、加密数据库、多用户共享。
- 列表分页/虚拟化 UI；1000 条一次加载仍是当前前提。
- 窗口置顶、暂停状态等设置持久化；将来可以在同一个库里加表，但不属于本次范围。
- 外部程序直接读库的兼容承诺；数据库是实现细节。

### 1.4 沿用的产品语义

| 语义 | 规则 |
| --- | --- |
| 去重 | 内容完全相同只保留一条；再次复制只更新活跃时间并置前，保留原 `id`、`created_at`、`pinned` 和内容。 |
| 排序 | 置顶记录在前，同组按活跃顺序倒序；置顶/取消置顶不改变活跃顺序。 |
| 上限 | 最多 1000 条；超出时淘汰排序最末的记录。1000 条全置顶时，新来的未置顶记录会被同一次事务立即淘汰（保持当前行为）。 |
| 删除 | 只删 in-paste 的记录，不改系统剪贴板。 |
| 清空 | 只清 in-paste 的记录；系统剪贴板内容由用户继续控制。 |
| 复制回写 | 写系统剪贴板成功后，记录活跃时间更新并收回面板；写失败保留面板和原排序。 |
| 暂停 | 只影响采集；恢复后从下一次复制开始记录。 |

## 2. 选型与版本

### 2.1 依赖

```toml
[dependencies]
rusqlite = { version = "0.42", features = ["bundled", "cache"] }
sha2 = "0.10"

[dev-dependencies]
tempfile = "3"
```

- `rusqlite` 0.42.0（2026-11 发布）依赖 `libsqlite3-sys = 0.40`；0.43.0 也已发布。本文按 0.42 写，`Cargo.lock` 固定实际版本；升级时重新跑 §14 的测试。
- `bundled` 由 `libsqlite3-sys` 用 `cc` 编译并链接 SQLite 源码，产物自带 SQLite，不依赖系统 DLL，版本可复现。缺点是需要 MSVC C 工具链（Visual Studio Build Tools 的 `cl.exe`），冷构建会多花约 1–3 分钟，release 产物大约多 1 MB 量级。
- `cache` 打开 `prepare_cached` 与语句缓存；写路径的 SQL 都是固定形状，能省掉重复 `sqlite3_prepare`。
- 不启用 `load_extension`、`functions`、`trace`：本项目不需要，减少攻击面。
- `sha2` 只用于内容摘要，纯 Rust，无额外构建依赖。`tempfile` 只用于测试。
- 将来用到备份或流式读 BLOB 时，再按需加 `backup` / `blob` feature，不要为了“可能有用”提前打开。

### 2.2 为什么不用系统 SQLite

- Windows 自带的 `winsqlite3.dll` 版本跟随系统，不能保证 ≥ 3.37.0（`STRICT` 的最低版本），也不能保证包含 `RETURNING`；行为不可控。
- 用 pkg-config/vcpkg 找系统 SQLite 在 Windows 上不稳定，CI 和用户机器容易出现“能编不能跑”。
- `bundled` 的确定性和排障成本最低；将来若要减小体积，再单独评估 `winsqlite3`，前提是版本能力达标。

### 2.3 能力与最低版本

| 能力 | 最低 SQLite | 本文用途 |
| --- | --- | --- |
| `STRICT` 表 | 3.37.0（2021-11-27） | 类型和约束由数据库兜底。 |
| `RETURNING` | 3.35.0（2021-03-12） | 插入取 `id`、裁剪取被删 `id`。 |
| `WITHOUT ROWID` | 3.8.2 | `clip_files` 复合主键表。 |
| `AUTOINCREMENT` | 早期版本（3.0 时代） | 清空后不复用 `id`。 |
| 宿主参数上限 32766 | 3.32.0 | 批量 `IN (...)` 读取子表；按 500 分块更稳。 |
| WAL | 3.7.0 | 本期不用；切换前确认版本 ≥ 3.51.3（WAL-reset 修复）。 |

`bundled` 携带的 SQLite 是 3.5x 系列（以实际 `rusqlite::version()` 为准），远高于上述要求；启动诊断里记录这个值，出现“版本能力不匹配”类错误时先看它。

### 2.4 工具链

`rusqlite` 0.42 / `libsqlite3-sys` 0.40 的 MSRV 约为 Rust 1.88（以 crate 清单为准）。项目本身是 edition 2024，CI 建议固定 1.88 或更新版本，并在 Windows MSVC 目标上跑一次 `cargo build`，确认 `cc` 能找到 `cl.exe`。

## 3. 模块、线程与生命周期

### 3.1 目录

```text
src/storage/
  mod.rs      对外类型：StorageClient / StorageShutdown / Command / Event / 错误
  schema.rs   建库 DDL、SCHEMA_VERSION
  db.rs       路径解析、打开、PRAGMA、迁移、健康检查
  repo.rs     所有 SQL 语句与行映射（clips / clip_files / clip_images）
  worker.rs   线程循环、命令分发、结果发送、关闭排空
  digest.rs   SHA-256 内容摘要与 byte_size
```

`core` 不依赖 `rusqlite`；`storage` 依赖 `core` 的类型；`ui` 只依赖 `storage` 的命令/事件类型，不直接摸 `Connection`。

### 3.2 线程与通道

```text
GPUI 主线程（UiApp::poll，50ms）
   │  Command::Capture / Touch / SetPinned / Delete / Clear
   ▼  mpsc::Sender
storage 线程：独占 rusqlite::Connection
   │  Event::Loaded / Captured / Touched / PinChanged / Deleted / Cleared / Error / Stopped
   ▼  mpsc::Receiver
GPUI 主线程（同一次 poll 里消费）
```

- `rusqlite::Connection` 是 `Send` 但不是 `Sync`；由存储线程独占，天然串行化写入，不会出现两个写事务互相抢锁。
- 所有写操作都在存储线程完成；UI 线程只做内存操作和绘制。图片摘要（SHA-256）也在存储线程算，避免 16 MiB PNG 卡住绘制线程。
- 命令和结果各自一条 `mpsc` 通道，FIFO 顺序保证“清空之后迟到的复制回执”只能命中零行。
- 剪贴板监听仍在现有 `clipboard` 线程里，存储层只消费 `ClipboardEvent::Captured`，不改变它的采集策略。

### 3.3 命令与结果

```rust
pub enum Command {
    Capture(Content),                 // 新采集内容
    Touch(u64),                       // 复制回写成功：更新活跃时间
    SetPinned { id: u64, pinned: bool },
    Delete(u64),
    Clear,
    Shutdown,
}

pub enum Event {
    Loaded { items: Vec<Item>, status: StorageStatus },
    Captured(CaptureOutcome),
    Touched { id: u64, found: bool, updated_at: SystemTime, activity_seq: u64 },
    PinChanged { id: u64, found: bool, pinned: bool },
    Deleted { id: u64, found: bool },
    Cleared,
    Error { op: StorageOp, id: Option<u64>, message: String }, // Touch/置顶/删除带 id
    Degraded(String),  // 运行中发现可恢复问题（非正常退出后的健康检查），仍可读写
    Halted(String),    // 损坏/只读：存储线程停止写入并退出，UI 切内存模式
    Stopped,           // 通道断开（线程退出或 panic），由客户端合成
}

pub enum StorageStatus {
    Ready,
    Degraded(String),      // 只读/部分失败等，仍可看历史
    Unavailable(String),   // 打开或迁移失败，UI 进入内存模式
}

pub struct CaptureOutcome {
    pub change: Option<CaptureChange>, // None：新记录被立即淘汰
    pub evicted: Vec<u64>,             // 需要从 UI 列表移除
    pub error: Option<String>,         // 配额/校验失败，不落库
}

pub enum CaptureChange {
    Inserted(Item),                              // 存储分配了 id / 时间 / 活跃序
    Touched { id: u64, updated_at: SystemTime, activity_seq: u64 }, // 命中已有记录
}
```

`Capture(Content)` 在 UI 侧不落地：UI 收到剪贴板事件 `Captured(content)` 后发 `Command::Capture`，等存储返回 `Event::Captured(outcome)` 才改列表。这样快照不会覆盖新记录，失败也不会留下“界面有、库里没有”的条目。内容里的 `Arc<str>` / `Arc<[u8]>` 克隆成本很低。

### 3.4 启动顺序

1. `Instance::start()` 选出主实例。**只有主实例才打开数据库**，第二个进程在 `Ok(None)` 分支直接退出，不会出现第二个写连接。
2. `main` 解析数据库路径，`storage::spawn(path)` 创建线程；线程负责建目录、打开、迁移、加载，然后发送 `Loaded` 并进入命令循环。路径解析、线程创建或打开失败时，`main` 直接以 `Unavailable` 初始化 UI，走内存模式。
   实现：`storage::initialize()` 在主线程解析路径、建目录、创建线程；打开/迁移/加载在存储线程里做，失败时发 `Loaded { status: Unavailable }` 后线程退出。快照整体读不出来也是 `Unavailable`（不是 `Degraded`）：否则裁剪、配额和清空会删掉界面上看不到的旧记录。
3. GPUI 启动，`UiApp::new` 安装热键、剪贴板和托盘；此时 UI 侧状态是 `Connecting`（尚未收到 `Loaded`）。
4. 加载完成前收到的 `ClipboardEvent::Captured` 先放进 UI 的 `pending_captures`（有界队列，例如 64 条，避免异常情况下无限堆积），不直接改历史。
5. 收到 `Loaded`：用快照替换 `History.items`，把 `pending_captures` 依次转成 `Command::Capture`，然后刷新图片缓存与预览。由于存储线程先完成加载再读命令，快照和后续写入的顺序是确定的。
6. 收到 `Unavailable`：把 `pending_captures` 按顺序 `history.capture` 进内存，进入内存模式，并在列表/设置页明确显示原因；同时调用 `Clipboard::import_current()` 补上内存模式的“启动时导入当前剪贴板”（见 §3.5）。
7. 之后进入正常轮询：剪贴板事件、存储事件、热键、托盘、单实例唤起都在同一次 `poll` 里处理。

### 3.5 剪贴板启动基线

持久化模式下，用户重启应用时系统剪贴板里通常就是上次复制的内容。如果启动后照旧“首次读取当前剪贴板”，会把旧内容重新置顶，甚至在用户清空后重新收录，和直觉冲突。

做法：`Clipboard::install` 增加一个启动策略参数（例如 `StartupPolicy::{ImportCurrent, Baseline}`）。持久化模式传 `Baseline`：

1. 在 `AddClipboardFormatListener` 之前读取 `GetClipboardSequenceNumber()` 作为基线；
2. 注册监听；
3. `Listener` 初始化为 `last_sequence = Some(baseline)`、`pending = true`。

首次轮询时如果序列号没变，直接清掉 `pending`，不读内容；如果用户在启动窗口期内复制了新内容，序列号变化，照常采集。暂停、恢复、清空仍复用现有的 `reset_capture` 路径（它本来就会写 `last_sequence`）。内存模式保持现状（`ImportCurrent`），首次启动仍导入当前剪贴板。

实现：数据库打开失败要等存储线程回报才知道，此时剪贴板已经按 `Baseline` 安装。所以 `initialize()` 本身失败时用 `ImportCurrent`；收到 `Loaded(Unavailable)` 时 UI 发 `Clipboard::import_current()`，监听线程把 `last_sequence` 清空并重新读一次（暂停中不读）。两条路径的结果都是“内存模式导入当前剪贴板”。运行中才失去存储（`Halted`/`Stopped`）不导入。

> 行为变化：持久化模式下，首次安装也不会自动收录安装前剪贴板里的内容。这是有意的隐私取舍；如果产品上想保留“首次导入”，可以只在数据库为空时用 `ImportCurrent`，但这会和“清空后重启”产生不一致，不推荐。

### 3.6 退出顺序

1. 托盘退出、设置页退出、主窗关闭都走 `cx.quit()`（现有行为）。
2. gpui 的 `on_app_quit` 回调里调用 `StorageShutdown::shutdown()`：发送 `Command::Shutdown`，停止接收新命令。`application().run(...)` 返回后再检查一次（只执行一次）。
   为什么不只放在 `run` 之后：注销/关机时 gpui 处理 `WM_ENDSESSION`，跑完 quit 回调就 `std::process::exit(0)`，`run` 不会返回。排空在回调里同步完成，不受 gpui 对 quit future 的 200 ms 超时限制。
3. 存储线程把队列里已收到的写命令执行完，跑一次 `PRAGMA optimize`，关闭连接（回滚日志在提交时已清理；将来切到 WAL 时，最后一个连接关闭会自动 checkpoint 并删除 `-wal`/`-shm`），然后退出。
4. `main` 等待线程结束，最多约 2 秒；超时记录一条诊断并继续退出。未提交的事务会由 SQLite 在下次启动时回滚，不会留下半条记录。
5. `Clipboard` 随 `UiApp` 一起 drop，工作线程在通道断开后退出；它和存储线程没有 join 依赖。

### 3.7 各入口的改动

| 入口 | 改动 |
| --- | --- |
| 启动 | `main` 在选主实例后创建存储；`UiApp` 增加 `storage`、`storage_status`、`pending_captures`。加载完成后替换历史。 [main.rs](../src/main.rs) · [app.rs](../src/ui/app.rs) |
| 采集 | `poll` 收到 `Captured(content)` 后发 `Command::Capture`，不再直接 `history.capture`；`Captured` 结果回来后再更新列表、图片缓存和预览。内容分类和标题仍用 `core` 的规则。 [app.rs](../src/ui/app.rs) · [model.rs](../src/core/model.rs) |
| 从历史复制 | Enter/行内复制仍调用 `clipboard.copy`；收到 `Copied(id)` 后发 `Command::Touch(id)`，按原交互收起面板。`CopyError` 保留面板和排序。数据库更新失败只提示“历史记录更新失败”，不影响已经写入系统剪贴板的内容。 |
| 记录置顶/删除 | `on_row_action` 改为发 `SetPinned(id, target)` / `Delete(id)`；等 `PinChanged` / `Deleted` 回来再改图标和列表。同一行的置顶按钮在上一命令返回前不再接受下一次点击，避免从同一个旧状态重复计算目标值。 |
| 暂停/清空 | 暂停不动存储。清空先 `discard_pending_captures()`，再发 `Command::Clear`；收到 `Cleared` 后清列表、选中项、预览和图片缓存。 [clipboard.rs](../src/platform/clipboard.rs) |
| 退出 | 设置页/托盘/关窗都覆盖；`main` 在 `run` 返回后 drain 并关闭连接。 [main.rs](../src/main.rs) |

## 4. 数据模型与映射

### 4.1 类型映射

| Rust | SQLite | 说明 |
| --- | --- | --- |
| `Item.id: u64` | `clips.id INTEGER` | `AUTOINCREMENT`；读出时要求 `1 <= id <= i64::MAX`，越界视为损坏。 |
| `Kind` | `kind TEXT` | `text` / `link` / `image` / `file`，与现有 `Kind` 一一对应。 |
| `Item.title: String` | `title TEXT` | 仍由 `classify_and_title` 生成；文本最多 120 个 `char`。 |
| `Content::Text(Arc<str>)` | `text_body TEXT` | 保存剪贴板原文，包含首尾空白和换行。 |
| `Content::Files(Vec<PathBuf>)` | `clip_files` 子行 | 按 `position` 保序；路径以 UTF-16LE 字节保存。 |
| `Content::Image(ImageData)` | `clips.image_width/height` + `clip_images.png` | PNG 原始字节，不做二次编码。 |
| `ImageData.hash: u64` | 不存 | 加载时用现有 `hash_bytes` 重算，继续作为 UI 图片资产标识。 |
| `created_at` / `updated_at` | `created_at_ms` / `updated_at_ms` | Unix 毫秒；见 §4.5。 |
| `pinned: bool` | `pinned INTEGER` | 0/1，带 `CHECK`。 |
| — | `content_digest BLOB` | 32 字节 SHA-256，见 §4.2。 |
| — | `byte_size INTEGER` | 内容字节数，见 §4.3。 |
| — | `activity_seq INTEGER` | 排序用的单调活跃序，见 §4.5。 |

### 4.2 内容摘要

摘要用于在写事务里快速找到候选；命中后仍然比较完整内容，摘要算法或数据异常都不会直接导致错误合并。

```text
digest = SHA-256( tag || body )

tag = 0x01（文本/链接）
      body = 原文的 UTF-8 字节（不 trim、不改换行）

tag = 0x02（图片）
      body = width.to_le_bytes() || height.to_le_bytes() || PNG 原始字节

tag = 0x03（文件）
      body = count.to_le_bytes()（u32 小端）
             || 对每个路径按顺序：
                  len.to_le_bytes()（u32 小端，UTF-16LE 字节数）
                  || 路径的 UTF-16LE 字节
```

- 类型标签避免不同 kind 之间出现相同的摘要；长度前缀避免路径拼接歧义。
- 摘要只覆盖内容，不包含 `title`、时间或置顶状态；标题和分类是从内容派生的。
- 计算放在写事务外（16 MiB PNG 的 SHA-256 约几十毫秒），事务里只做比较和写入，缩短持锁时间。
- 摘要算法将来若改变，必须以新 schema 版本重新计算全表摘要，不能混用两套算法。

### 4.3 `byte_size` 与容量

`byte_size` 是该记录在库里占用的近似内容字节数，用来做配额和诊断：

| kind | `byte_size` |
| --- | --- |
| text / link | 原文 UTF-8 字节数（`text.len()`） |
| image | PNG 字节数 |
| file | 所有路径 UTF-16LE 字节数之和 |

注意剪贴板层的文本上限 `MAX_TEXT_BYTES = 2 MiB` 量的是 UTF-16 编码后的字节数，而 `byte_size` 用 UTF-8；两者不要混用。

### 4.4 大小上限

沿用剪贴板层已有的上限，存储层再校验一次（防御性，防止将来别的入口写入）：

| 内容 | 上限 | 来源 |
| --- | --- | --- |
| 文本 | 2 MiB UTF-16 字节，且不含 NUL | `MAX_TEXT_BYTES` |
| 图片 | 16 MiB PNG | `MAX_IMAGE_BYTES` |
| 图片尺寸 | 16384 单边，64M 像素 | `MAX_IMAGE_DIM` / `MAX_IMAGE_PIXELS` |
| 文件 | 1000 个路径 | `MAX_FILES` |
| 单条记录 | 1000 条历史总量 | `MAX_ITEMS` |

超限的采集由存储层拒绝（`CaptureOutcome.error`），UI 显示一行提示，不落库。图片的原始 DIB 上限（64 MiB）只属于剪贴板解码阶段，不进数据库。

### 4.5 ID、时间和活跃序

- `id`：`INTEGER PRIMARY KEY AUTOINCREMENT`。`AUTOINCREMENT` 保证清空、重启后新记录不复用旧 id；这样清空之后迟到的 `Copied(id)` 不会误刷新一条新记录。永远不要重置 `sqlite_sequence`。
- `created_at_ms` / `updated_at_ms`：`SystemTime` 转 Unix 毫秒。早于 epoch 时记为 0，超出 `i64::MAX` 时钳到 `i64::MAX`，并记一条诊断；不拒绝内容。读数时负数视为损坏。
- `activity_seq`：写事务里的单调递增序号，用 `SELECT COALESCE(MAX(activity_seq), 0) + 1 FROM clips` 取下一个值。它解决两个问题：
  1. 同一毫秒内连续两次操作也有确定顺序；
  2. 不依赖系统时钟回拨，排序稳定。
- 为什么给 `Item` 增加 `activity_seq`（对 `core` 的必要改动）：
  - 现有内存排序用 `(pinned, updated_at, id)`。数据库排序用 `(pinned, activity_seq)`；同毫秒或时钟回拨时两者会不一致，UI 在收到写入确认后按内存规则重排，可能和库里的顺序不同。
  - 给 `Item` 增加 `activity_seq: u64`（内存模式由 `History` 自己递增），`History::sort` 改成 `(pinned, activity_seq)` 倒序。这样两种模式排序语义完全一致，`updated_at` 只负责显示“几分钟前”。
  - 这会让现有 `Item` 的构造点多一个字段；测试仍然通过 `History::capture` 构造，影响可控（§4.7）。

### 4.6 文件路径

- Windows 路径用 `OsStrExt::encode_wide` 得到 UTF-16 码元，按小端写入 `path_utf16le BLOB`；读回用 `OsStringExt::from_wide`，保留未配对代理项等原始信息。
- 展示仍用 `to_string_lossy()`；搜索仍用现有的 `matches_query`（路径的小写匹配），不要改成 SQL `LIKE`。
- 路径为空或字节数为奇数视为损坏；`clip_files.position` 从 0 开始连续，数量必须等于 `clips.file_count`。
- 资源管理器“复制图片文件”仍然保存为文件记录（`Kind::File`），不转成图片；这是现有行为。

### 4.7 对 `core` 的接口调整

除了 `Item.activity_seq`，还需要几个小接口，避免存储层复制业务规则：

```rust
impl History {
    /// 用数据库快照替换内存列表，并把 next_id / next_seq 推到最大值之后。
    pub fn replace(&mut self, items: Vec<Item>);
    /// 存储已提交的新记录：不再分配 id，只按 activity_seq 排序并裁剪。
    pub fn insert_committed(&mut self, item: Item);
    /// 存储已提交的活跃时间更新。
    pub fn apply_touch(&mut self, id: u64, seq: u64, updated_at: SystemTime);
    pub fn set_pinned(&mut self, id: u64, pinned: bool); // 已有 toggle_pin 可保留给内存 UI
}

/// 让存储层复用分类/标题规则，不再复制一份。
pub(crate) fn classify_and_title(content: &Content) -> (Kind, String);
/// 配额与诊断用。
impl Content {
    pub fn byte_size(&self) -> u64;
}
```

内存模式下 `History::capture` 仍负责分配 `id` 和 `activity_seq`；一旦进入 SQLite 模式，`capture` 不再被调用，UI 只应用 `CaptureOutcome`。若运行中降级到内存模式，`next_id` 从当前最大 id + 1 继续，避免和已加载记录撞号。

## 5. 表结构与不变量

### 5.1 完整 DDL（v1）

在 `BEGIN IMMEDIATE` 事务内执行；最后写 `user_version`。

```sql
-- 列表主表。kind / 正文列互斥由 CHECK 约束兜底。
CREATE TABLE clips (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL CHECK (kind IN ('text', 'link', 'image', 'file')),
    title TEXT NOT NULL,
    text_body TEXT,
    content_digest BLOB NOT NULL CHECK (length(content_digest) = 32),
    byte_size INTEGER NOT NULL CHECK (byte_size >= 0),
    image_width INTEGER CHECK (image_width > 0),
    image_height INTEGER CHECK (image_height > 0),
    file_count INTEGER CHECK (file_count > 0),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    activity_seq INTEGER NOT NULL UNIQUE CHECK (activity_seq > 0),
    pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    CHECK ((text_body IS NOT NULL) = (kind IN ('text', 'link'))),
    CHECK ((image_width IS NOT NULL) = (kind = 'image')),
    CHECK ((image_height IS NOT NULL) = (kind = 'image')),
    CHECK ((file_count IS NOT NULL) = (kind = 'file'))
) STRICT;

-- 文件路径：顺序敏感，用复合主键保存 position。
CREATE TABLE clip_files (
    clip_id INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position >= 0),
    path_utf16le BLOB NOT NULL
        CHECK (length(path_utf16le) > 0 AND length(path_utf16le) % 2 = 0),
    PRIMARY KEY (clip_id, position)
) STRICT, WITHOUT ROWID;

-- 图片：clip_id 是 INTEGER PRIMARY KEY，即 rowid 别名，便于将来用 blob API。
CREATE TABLE clip_images (
    clip_id INTEGER PRIMARY KEY REFERENCES clips(id) ON DELETE CASCADE,
    png BLOB NOT NULL CHECK (length(png) > 0)
) STRICT;

CREATE INDEX clips_display_order ON clips(pinned DESC, activity_seq DESC);
CREATE INDEX clips_digest ON clips(content_digest);
```

迁移事务在 DDL 之后写 `PRAGMA application_id = 1768845427`（`0x696E7073`，即 “inps”）和 `PRAGMA user_version = 1`；两者都是事务性写入，回滚后不会留下半套 schema。

### 5.2 不变量

1. `kind` 只能是四种之一；`text_body` 恰好存在于 `text`/`link`；图片宽高恰好存在于 `image`；`file_count` 恰好存在于 `file`。
2. 所有行都有 32 字节摘要；`byte_size >= 0`；`activity_seq > 0` 且唯一；`pinned ∈ {0, 1}`。
3. `clip_files`：每个 `clip_id` 的 `position` 从 0 连续到 `file_count - 1`，路径非空且字节数为偶数。
4. `clip_images`：每个 `image` 行恰好一条 PNG；非 `image` 行没有图片子行。
5. `id > 0`；`created_at_ms` / `updated_at_ms` 在合理范围内；`updated_at_ms >= created_at_ms` 不作为约束（系统时钟可能回拨，约束会让合法写入失败）。
6. 父行删除后子行由外键级联删除；这依赖连接上的 `PRAGMA foreign_keys = ON`。

第 3、4 条无法用单表 CHECK 表达，由写入路径保证，并在加载时做一次廉价校验（§9.3）。

### 5.3 索引与查询计划

在 SQLite 3.53.1 上实测：

```text
-- 列表加载
SCAN clips USING INDEX clips_display_order

-- 摘要查找
SEARCH clips USING COVERING INDEX clips_digest (content_digest=?)

-- 裁剪（DELETE ... WHERE id IN (子查询)）
SEARCH clips USING INTEGER PRIMARY KEY (rowid=?)
LIST SUBQUERY 1
SCAN clips USING COVERING INDEX clips_display_order

-- 子表按 clip_id 读取
SEARCH clip_files USING PRIMARY KEY (clip_id=?)
```

- `clips_display_order` 同时服务列表和裁剪的 `ORDER BY pinned DESC, activity_seq DESC`。
- `clips_digest` 是候选查找；`UNIQUE` 不必要：理论上摘要碰撞时仍应比较内容，加唯一约束反而会把碰撞变成写入失败。
- `activity_seq` 上的 `UNIQUE` 会额外建一个自动索引，用来兜住逻辑 bug；1000 行的成本可以忽略。
- 不需要 `kind` / `file_count` 索引：分类过滤在内存里做，文件比较走摘要候选。

### 5.4 与首版草案的差异

| 项 | 首版草案 | 本文 | 理由 |
| --- | --- | --- | --- |
| 文件摘要 | `content_digest` 对文件为 `NULL` | 统一计算文件摘要 | 去重查询统一走 `clips_digest`，去掉特殊分支；完整性校验更直接。 |
| `byte_size` | 无 | 新增列 | 配额、诊断、将来设置页展示；避免每次 `SUM(length(...))` 扫子表。 |
| 文件计数索引 | 有 `clips_file_count` 部分索引 | 去掉 | 统一摘要后不再用它筛候选。 |
| `application_id` | 无 | 设为 `0x696E7073` | 帮助 `file`/工具识别数据库，避免误开别的 SQLite 文件。 |
| 图片加载 | 一期全量，二期按需 | 保留，补触发条件和迁移方案 | 图片仍是最大的内存风险，见 §9.4。 |
| 启动采集 | 建议持久化后不导入旧剪贴板 | 明确为 `Baseline` 策略，并说明内存模式保留 `ImportCurrent` | 行为可测、隐私更好。 |
| `Item` | 无活跃序字段 | 增加 `activity_seq` | 内存排序和 SQL 排序保持一致。 |
| 容量 | 只有 1000 条 | 增加软配额（默认 256 MiB） | 16 MiB 图片 × 1000 的最坏情况会撑爆磁盘。 |

### 5.5 为什么不用触发器

文件数量、图片存在性这类跨表不变量用触发器可以强制，但会带来两个问题：级联删除时触发器对“正在删除的父行”做更新，语义容易绕；迁移和批量清空时触发器成本不可控。当前只有一个写入口（存储线程），把不变量放在写入路径 + 加载校验里更直观。将来如果出现第二个写入者，再考虑加触发器或把校验下推到 SQL。

## 6. 打开、PRAGMA 与路径

### 6.1 数据库路径

- 位置：`%LOCALAPPDATA%\in-paste\history.sqlite3`，以 Windows 用户为边界；同一台机器的不同用户各有一份。
- 解析顺序：
  1. 环境变量 `LOCALAPPDATA`；
  2. `SHGetKnownFolderPath(FOLDERID_LocalAppData)`（项目已启用 `Win32_UI_Shell`）；
  3. `%USERPROFILE%\AppData\Local`。
- 目录不存在时 `create_dir_all`；创建失败直接 `Unavailable`，不要静默换位置。
- 路径必须能被 `rusqlite` 转成 C 字符串；无法表示时返回 `PathNotRepresentable`，显示 `to_string_lossy()` 后的路径并进入内存模式，绝不截断或替换路径去打开别的文件。
- 不要把库放到安装目录或漫游目录：安装目录可能无写权限，`%APPDATA%` 可能被企业策略重定向到网络盘（见 §6.5）。

### 6.2 打开参数

```rust
let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
    | OpenFlags::SQLITE_OPEN_CREATE
    | OpenFlags::SQLITE_OPEN_NO_MUTEX;
let conn = Connection::open_with_flags(&path, flags)?;
```

- 不用 `Connection::open`：它的默认 flags 含 `SQLITE_OPEN_URI`，路径里的 `?`、`#` 可能被解释成 URI 参数；数据库路径来自环境变量，没必要引入这层语义。
- `NO_MUTEX` 关闭每连接互斥：连接只属于存储线程，`rusqlite` 的类型系统已经保证不跨线程共享。
- 打开失败按 §10 分类；`SQLITE_CANTOPEN` 不自动改路径。

### 6.3 PRAGMA 顺序

连接创建后、任何事务之前：

```text
0. is_readonly(main)                   -- 文件只读时 SQLite 会静默只读打开；直接拒绝
1. busy_timeout = 2000                 -- 毫秒；外部工具短暂占用时等待
2. foreign_keys = ON                   -- 每连接生效；事务内设置是 no-op，必须在外层
3. 读 user_version 和 application_id；版本过新或不是本应用的文件时关闭，不写文件
   v0 且 sqlite_master 非空 → 别人的 SQLite 文件，拒绝（迁移是事务性的，本应用的 v0 一定是空库）
4. journal_mode = DELETE               -- 持久化设置；放在版本检查之后
5. synchronous = FULL                  -- 回滚日志模式下的默认安全档位
6. secure_delete = ON                  -- 删除/更新时覆盖内容（尽力而为，见 §11.2）
7. trusted_schema = OFF                -- 本项目没有依赖自定义函数的视图/触发器
8. cache_size = -8192                  -- 约 8 MiB 页缓存；可再调
9. max_page_count = 262144             -- 硬上限约 1 GiB（4 KiB 页），见 §11.5
10. PRAGMA optimize（长期连接可用 optimize=0x10002） -- 打开后做一次廉价优化
```

逐条说明：

- `busy_timeout`：rusqlite 新连接默认可能带 5 秒忙等（随版本变化），这里显式设成 2 秒，避免外部程序长期占用时 UI 侧的“存储错误”来得太晚。
- `foreign_keys`：SQLite 默认关闭，且只能在事务外切换；打开后读回值确认是 1，否则级联删除不生效。
- `journal_mode`：首版用默认回滚日志，减少常驻的 `-wal`/`-shm` 文件和明文残留；见 §6.5 的切换条件。
- `synchronous=FULL`：回滚日志下 FULL 保证库一致（断电后最坏丢最后若干已提交事务，不会损坏；EXTRA 才提供完整 ACID）。剪贴板丢最后一条可接受，库损坏不可接受。若 fsync 造成可见延迟，再评估 EXTRA/WAL，不要直接降 OFF。
- `secure_delete`：让删除/更新的旧页尽量被零覆盖；代价是写放大，1000 条规模可接受。
- `trusted_schema=OFF`：SQLite 官方建议所有连接都关闭；我们没有任何依赖应用自定义函数的 CHECK/视图/触发器。
- `cache_size`：默认约 2 MiB，读 16 MiB 图片时页缓存频繁换出；8 MiB 是个保守起点，按 §12 实测调整。
- `optimize`：长期连接在打开时跑 `PRAGMA optimize=0x10002`，退出前再跑一次（§3.6 已包含退出前）。

### 6.4 版本过新 / 文件不属于本应用

- 读到 `user_version > SCHEMA_VERSION`：关闭连接，返回 `Unavailable("历史数据库由更新版本的 in-paste 创建")`。**不要**降级写、不要覆盖。
- `application_id` 非 0 且不等于 `0x696E7073`：说明这个文件不是 in-paste 建的（或用户放错了文件）。返回 `Unavailable`，保留原文件，提示路径；不要自动改名。
- 全新文件 `application_id = 0`、`user_version = 0`：按 v1 迁移，设置应用标识和版本号。

### 6.5 WAL 的取舍

本期不用 WAL，原因：

- 只有一个写连接、没有并发读，WAL 的主要收益（读写不互斥）用不上；回滚日志已经够快。
- `-wal` 文件会在一段时间内保留明文剪贴板内容，清空语义更难解释。
- WAL 需要同机文件系统；`%LOCALAPPDATA%` 被重定向到 UNC 路径时不可用，必须降级。

什么时候切到 WAL：

- 需要第二个只读连接（导出、诊断、未来设置页统计）；
- 实测文本采集的提交延迟中位数超过约 20 ms，且确认瓶颈是日志 fsync；
- 需要在线备份/快照。

切换步骤（写入本文，避免将来踩坑）：在事务外执行 `PRAGMA journal_mode = WAL` 并检查返回值；`synchronous = NORMAL`（WAL 下 NORMAL 可能丢最后若干事务，但库保持一致）；清空/退出时 `PRAGMA wal_checkpoint(TRUNCATE)`；确认捆绑的 SQLite ≥ 3.51.3（WAL-reset 修复）；备份改用 Backup API 或 `VACUUM INTO`，不能只复制主文件。

## 7. 迁移

### 7.1 版本流程

```text
SCHEMA_VERSION = 1

open
  └─ user_version
       ├─ 0           → 迁移到 1（建表、索引、application_id、user_version）
       ├─ 1           → 直接使用
       └─ > 1         → Unavailable（版本过新）
```

- 每一版迁移在一个 `BEGIN IMMEDIATE` 事务里完成，DDL、数据修正和 `PRAGMA user_version = N` 一起提交；失败整体回滚，旧文件保持可用。`user_version` 和 `application_id` 的写入是事务性的（已用 SQLite 3.53.1 验证：`BEGIN ... ROLLBACK` 后版本号恢复为 0）。
- 迁移前可选用 `VACUUM INTO 'history.sqlite3.bak'` 或 Backup API 做一份快照；对 v1 建库没必要，从 v2 起在破坏性迁移前做。
- 迁移 SQL 里不要使用依赖 `trusted_schema` 的自定义函数；`foreign_keys` 在迁移期间如需关闭，必须在事务外关闭，迁移后跑 `PRAGMA foreign_key_check` 再打开。

### 7.2 骨架

```rust
fn open_and_migrate(path: &Path) -> Result<Connection, StorageInitError> {
    let mut conn = Connection::open_with_flags(path, flags())?;
    conn.busy_timeout(Duration::from_millis(2000))?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;

    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(StorageInitError::VersionTooNew { found: version });
    }
    let app_id: i64 = conn.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    if app_id != 0 && app_id != APP_ID {
        return Err(StorageInitError::NotOurs { found: app_id });
    }

    // journal_mode 会返回切换后的模式；不要用 execute_batch 丢掉这个结果。
    let mode: String = conn.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err(StorageInitError::JournalMode(mode));
    }
    conn.execute_batch("PRAGMA synchronous = FULL;")?;
    conn.execute_batch("PRAGMA secure_delete = ON;")?;
    conn.execute_batch("PRAGMA trusted_schema = OFF;")?;

    if version < SCHEMA_VERSION {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(SCHEMA_V1)?;
        tx.pragma_update(None, "application_id", APP_ID)?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        let bad: Option<String> = conn
            .query_row("PRAGMA foreign_key_check", [], |row| row.get(0))
            .optional()?;
        if let Some(table) = bad {
            return Err(StorageInitError::Invariant(table));
        }
    }
    Ok(conn)
}
```

`SCHEMA_V1` 就是 §5.1 的 DDL 和索引；`application_id` 与 `user_version` 由同一个迁移事务里的 `pragma_update` 写入（`APP_ID = 1768845427`）。

### 7.3 迁移失败与更高版本

| 情况 | 处理 |
| --- | --- |
| 迁移 SQL 失败 | 回滚，关闭连接，返回 `Unavailable` 并带上 SQLite 错误码；保留原库，不删除、不改名。 |
| 版本号高于当前 | `Unavailable("请升级 in-paste")`；以内存模式运行，原库保持只读不变。 |
| 文件损坏/不是 SQLite | `Unavailable("历史数据库损坏")` + 路径；提供“重建数据库”作为显式操作（先改名备份，再建新库），不自动执行。 |
| 迁移后不变量检查失败 | 视为迁移失败，保留原库；报告具体表名。 |

### 7.4 后续迁移注意

- 加列/加索引：直接在同一事务里 `ALTER TABLE` + `CREATE INDEX`，然后 `PRAGMA optimize`。
- 改摘要算法：先加新列（如 `digest_v2`），分批回填，再切索引和读写路径，最后删旧列；不要在一个事务里回填 1000 条 16 MiB 图片（会长时间持锁）。回填时按 `id` 分块，每块一个事务。
- 改分类/标题规则：`title` 和 `kind` 是派生数据，可以在迁移里根据 `text_body`/文件/图片重新计算；图片标题依赖宽高，文件标题依赖路径，都能从存库数据恢复。
- 改 `byte_size` 语义：必须同时重算，否则配额会漂移。

## 8. 写路径

所有写操作都在存储线程、单个事务内完成。下面 `?1` 等是 rusqlite 的编号参数。

### 8.1 采集

```text
1. 校验内容非空（复用 `Content::is_empty`）、大小/数量上限（§4.4）；超限直接拒绝，不算摘要
2. 计算 digest（事务外；busy 重试时复用，不重复计算）
3. BEGIN IMMEDIATE
4. 摘要查候选：
   SELECT id, pinned, text_body, image_width, image_height, file_count
   FROM clips WHERE content_digest = ?1
   跳过加载时因损坏被隐藏的 id（§9.3），否则会命中界面上不存在的记录
5. 对每个候选按 kind 读完整内容并比较（文本、图片 PNG、文件路径）
6. 命中：更新活跃序和 updated_at；未命中：配额检查 → 插入父行 → 插入子行
7. 裁剪到 1000 条，收集被删 id
8. COMMIT
```

命中时：

```sql
UPDATE clips
SET updated_at_ms = ?2,
    activity_seq = (SELECT COALESCE(MAX(activity_seq), 0) + 1 FROM clips)
WHERE id = ?1;
```

保留 `id`、`created_at_ms`、`pinned`、`title`、内容和 `byte_size`，只改这两列。返回 `CaptureChange::Touched { id, updated_at }`。

未命中时（以图片为例，文本/文件换列和子表）：

```sql
INSERT INTO clips
    (kind, title, content_digest, byte_size, image_width, image_height,
     created_at_ms, updated_at_ms, activity_seq)
VALUES
    ('image', ?1, ?2, ?3, ?4, ?5, ?6, ?6,
     (SELECT COALESCE(MAX(activity_seq), 0) + 1 FROM clips))
RETURNING id;

INSERT INTO clip_images (clip_id, png) VALUES (?1, ?2);
```

文本/链接写 `text_body`；文件写 `file_count`，再按 `position` 逐条插入 `clip_files`。父行 `id` 来自 `RETURNING id`（也可用 `last_insert_rowid`，但 `RETURNING` 更直接）。

裁剪：

```sql
DELETE FROM clips
WHERE id IN (
    SELECT id FROM clips
    ORDER BY pinned DESC, activity_seq DESC
    LIMIT -1 OFFSET ?1   -- ?1 = MAX_ITEMS
)
RETURNING id;
```

- `?1 = 1000`。`LIMIT -1 OFFSET 1000` 表示“跳过前 1000 条，删除其余”。
- `RETURNING` 的行顺序不保证，但这里只需要 id 集合。
- 如果新记录自己就被淘汰（1000 条全置顶），`change = None`，`evicted` 包含它的 id；UI 不添加任何条目，保持现有行为。

### 8.2 复制回写（Touch）

```sql
UPDATE clips
SET updated_at_ms = ?2,
    activity_seq = (SELECT COALESCE(MAX(activity_seq), 0) + 1 FROM clips)
WHERE id = ?1;
```

`changes() == 0` 表示记录已被删除或淘汰；返回 `found = false`，UI 不做任何事。成功时返回新的 `updated_at` 和 `activity_seq`，UI 用它们重排。系统剪贴板已经写成功，面板照常收起；数据库失败只额外提示一行错误，不回滚系统剪贴板。

### 8.3 置顶与删除

```sql
-- 置顶：发目标值，便于重试和避免“从旧状态取反”的竞态
UPDATE clips SET pinned = ?2 WHERE id = ?1;

-- 删除：子表由 ON DELETE CASCADE 清理
DELETE FROM clips WHERE id = ?1;
```

两者都用 `changes()` 判断是否命中。置顶不改变 `activity_seq`：取消置顶后记录回到原来的活跃位置。

### 8.4 清空

```sql
BEGIN IMMEDIATE;
DELETE FROM clips;
COMMIT;
```

- 外键级联删除子表；`AUTOINCREMENT` 的 `sqlite_sequence` 保留，新 id 继续增长。
- 清空后如果将来切到 WAL，跑一次 `PRAGMA wal_checkpoint(TRUNCATE)`；无论日志模式都可以 `PRAGMA shrink_memory` 释放页缓存。库文件大于约 32 MiB 时，再在后台 `VACUUM` 收缩并清除空闲页（失败只记录，不影响清空结果）。
- `VACUUM` 需要约等于当前库大小的临时磁盘空间；空间不足会失败，此时保留逻辑删除后的库即可。退出时如果 `VACUUM` 还没跑完，可以直接结束进程，SQLite 不会因此破坏原库。
- 清空和采集/置顶/删除共用同一条 FIFO 队列：先排队的写先执行，清空之后到达的 `Touch(id)` 只能命中零行；迟到的 `Captured(content)` 如果是在清空命令之后才入队，会作为新记录出现——这符合“清空后用户又复制了东西”的直觉。

### 8.5 队列顺序与幂等

- 单条命令各自一个事务；命令之间不合并、不 debounce。用户操作频率远低于 SQLite 能力，合并只会增加延迟和状态复杂度。
- 重复的 `Touch`/`SetPinned`/`Delete` 天然幂等：目标不存在就是 `found = false`。
- 采集重试：如果内容已经在库里，重试会变成一次 `Touch`，不会产生重复行。
- `SQLITE_BUSY`/`SQLITE_LOCKED` 先由 `busy_timeout` 等待；超时后最多再重试一次（25 ms 退避），仍失败则返回错误（UI 提示“历史数据库被占用”）。不要在 UI 线程重试。
- 写事务用 `BEGIN IMMEDIATE`：单连接时不是必需，但能避免将来有第二个连接时“先读后升级写锁”导致的 `SQLITE_BUSY`，也让失败点更早。

### 8.6 提交后返回什么

- 新增：完整 `Item`（存储侧用同一份 `Content` 构造，`Arc` 克隆便宜），包含存储分配的 `id`、`activity_seq`、`created_at/updated_at`。
- 命中：`id` + 新的 `updated_at`（`activity_seq` 也返回，便于 UI 排序）。
- 裁剪/配额淘汰：被删 id 列表，可能包含刚插入的新记录。
- UI 先应用变化，再移除 `evicted`；顺序反了会出现“刚插入又被删”的闪烁。

## 9. 读路径

### 9.1 启动快照

```sql
SELECT id, kind, title, text_body, byte_size,
       image_width, image_height, file_count,
       created_at_ms, updated_at_ms, pinned, activity_seq
FROM clips
ORDER BY pinned DESC, activity_seq DESC
LIMIT 1000;
```

- 列表排序和内存过滤都依赖这个顺序；加载后不要再按时间重排。
- `LIMIT` 用 `MAX_ITEMS`，和写路径保持一致。理论上库不会超过 1000 条，这里是防御。

### 9.2 子表批量读取

```sql
-- 文件路径：按 clip_id 批量取，按 position 保序
SELECT clip_id, position, path_utf16le
FROM clip_files
WHERE clip_id IN (?, ?, ...)
ORDER BY clip_id, position;

-- 图片：分块取，避免一次把 1000 张图全读进内存
SELECT clip_id, png
FROM clip_images
WHERE clip_id IN (?, ?, ...);
```

- 参数上限 32766，但按 500 个 id 分块更稳，也让 SQL 长度可控。
- 图片按“块内 id 数 ≤ 200 且累计字节 ≤ 32 MiB”切块；一期为了简单可以先全量，二期按块。
- 重建 `Item`：`ImageData { hash: hash_bytes(&png), width, height, png: Arc::from(png) }`；文件路径 `String::from_utf16_lossy` 只用于展示，保存仍用 `OsString`。

### 9.3 加载校验

加载后跑一次廉价校验，不跑全库 `integrity_check`：

```sql
-- 文件数量/位置不连续
SELECT c.id, c.file_count, COUNT(f.clip_id) AS actual,
       MIN(f.position), MAX(f.position)
FROM clips c
LEFT JOIN clip_files f ON f.clip_id = c.id
WHERE c.kind = 'file'
GROUP BY c.id
HAVING actual <> c.file_count
    OR MIN(f.position) <> 0
    OR MAX(f.position) <> c.file_count - 1;

-- 图片缺 BLOB / 非图片有 BLOB
SELECT c.id FROM clips c
LEFT JOIN clip_images i ON i.clip_id = c.id
WHERE c.kind = 'image' AND i.clip_id IS NULL;

SELECT i.clip_id FROM clip_images i
JOIN clips c ON c.id = i.clip_id
WHERE c.kind <> 'image';
```

- 命中损坏记录时：跳过该条、计数、继续加载；UI 显示“有 N 条历史记录损坏，已跳过”。不要因为一条坏记录让整个历史打不开。
- 实现：文件数量/位置、图片缺 BLOB 在重建 `Item` 时逐条判断；“非图片挂图片 BLOB”和“非文件挂路径子行”用一条 `EXISTS` 查询找出父行一并跳过。被跳过的 id 留在库里（不自动删除用户数据），存储线程把它们记为隐藏：去重不再命中它们（否则返回的 `Touched { id }` 在界面上找不到，新复制的内容会“消失”），它们照常参与裁剪和配额，最终被淘汰或随清空删除。
- `PRAGMA integrity_check` 只在用户主动诊断时跑；`quick_check` 在检测到上次非正常关闭（打开时存在 `-journal`）时后台跑一次。

### 9.4 图片内存策略

一期（本次）：

- 启动全量把 PNG 读进 `Item.content`；`UiApp::sync_images` 为每张图创建 `gpui_kit::Image`，会把字节再复制一份。1000 张 16 MiB 图的极端情况是几十 GB 级别，必须设门槛。
- 门槛：启动加载 > 200 ms、或 `sync_images` 后常驻内存增量 > 150 MiB、或图片记录 > 200 条时，记录诊断并进入二期的决策。

二期（迁移 v2）：

- `clip_images` 增加 `thumb_png BLOB`（约 256 px 长边）；采集时顺带生成，列表和行内缩略图用 thumb。
- `Item` 的图片正文改为“可缺省”的表示（例如 `ImageData { png: Option<Arc<[u8]>>, thumb: Option<...>, png_len: u64 }`），或者 UI 侧单独维护 `images: HashMap<u64, Arc<Image>>` 与 `thumbs`，`Content::Image` 只保留元数据。
- 选中行预览、复制回写前发 `LoadImage(id)`，存储线程按 id 读 `clip_images`（`clip_id` 是 rowid 别名，将来可用 `blob_open` + `Read` 流式读）。
- 读取失败给占位图；不要阻塞列表渲染。
- 决策后再改 `ImageData`，会牵动 `Content::is_empty`、`matches_query`、`meta()`、`sync_images` 和回写路径，提前在 PR 里列清单。

### 9.5 搜索

- 继续用 `Item::matches_query`：标题、类型名、正文/路径/尺寸，Unicode 小写匹配。SQLite 的 `lower()` 只处理 ASCII，`LIKE` 也不做 Unicode 大小写折叠；不要为了“省内存”把搜索下推到 SQL，会改变现有行为。
- 1000 条全量过滤在毫秒级；如果将来上限提高，再评估 FTS5（捆绑版是否启用 FTS5 需先确认）或用 `instr()` + 预计算小写列。
- 搜索状态、tab、选中项仍在 UI；数据库不参与过滤。

### 9.6 加载中的 UI 状态

- 尚未收到 `Loaded`（UI 侧状态 `Connecting`）：列表显示“正在加载历史…”；搜索框可用，输入只影响空列表。
- `Ready`：正常显示。
- `Degraded(reason)`：历史可读写，顶部一行弱提示“部分记录已跳过”或“上次非正常退出，健康检查发现问题”。本期没有只读加载：只读文件在启动时就是 `Unavailable`。
- `Unavailable(reason)`：内存模式，列表为空或包含启动期间采集的内容；设置页显示原因和数据库路径，方便用户处理权限/损坏。

## 10. 失败处理与降级

### 10.1 启动失败

| 失败 | 判定 | 行为 |
| --- | --- | --- |
| 目录创建失败 | `create_dir_all` 错误 | `Unavailable`，内存模式，显示路径 |
| 打开失败 `CANTOPEN` | 权限/路径/文件被占用 | `Unavailable`；不换路径、不新建第二份库 |
| `NOTADB` / `CORRUPT` | 文件头或页损坏 | `Unavailable`，保留文件，提示“已损坏”；“重建数据库”（显式确认后改名备份再建）尚未提供入口 |
| `READONLY` | 文件/目录只读；打开后用 `is_readonly(main)` 判定（SQLite 会静默只读打开） | `Unavailable`，提示权限；本期不做只读加载 |
| 别人的 SQLite 文件 | `application_id` 非本应用，或 v0 但已有表 | `Unavailable`，不建表、不改文件 |
| 版本过新 | `user_version > 1` | `Unavailable`，提示升级 in-paste |
| 迁移失败 | 事务回滚 | `Unavailable`，显示 SQLite 错误码和库路径 |
| 路径不可表示 | 转换失败 | `Unavailable`，显示 `to_string_lossy()` |

统一原则：**不删除、不覆盖、不静默改名用户数据**；内存模式必须让用户看得出来。

### 10.2 运行中写失败

- 采集失败：不插入条目，UI 显示一行“无法保存到历史”（同类错误 30 秒内只提示一次）；用户复制的系统剪贴板内容不受影响。
- Touch/置顶/删除失败：操作未提交，UI 保持旧状态；置顶图标回退，删除条目保留；下一次操作可以重试。
- `SQLITE_FULL`（采集）：从最旧的未置顶记录开始删，直到释放不少于新内容的字节（至少一条），再重试一次；淘汰已提交，所以无论重试成败都把被删 id 回传给 UI。仍失败则提示磁盘空间不足。
- `SQLITE_CORRUPT`/`NOTADB`/`READONLY`：存储线程发 `Error` 后再发 `Halted(reason)`，关闭连接退出，停止写入。UI 保留当前列表，之后的采集、置顶、删除都在内存里完成（与 §10.4 相同），并持续显示原因，提示重启或重建。
  实现：原设计写的是“标记 `Degraded`”。停止写入后 `Degraded` 只会让每次操作都报错，用户新复制的内容也丢了；切到内存模式更有用，语义上仍是“不写坏库”。
- 存储线程 panic：结果通道断开，UI 收到 `Stopped`，切换内存模式并提示重启。线程循环里对单条命令 `catch_unwind` 不是必须，但至少保证断开可被感知。

### 10.3 崩溃恢复

- 回滚日志模式下，SQLite 在下次打开时自动回滚未提交事务；不需要应用写恢复代码。
- 打开时如果发现同目录有 `history.sqlite3-journal`，说明上次可能非正常退出：加载完成后在后台跑 `PRAGMA quick_check`（O(N)）和 `foreign_key_check`，有问题才提示。
  实现：必须在打开前检查文件是否存在，因为打开后的第一次读取就会回滚并删除热日志。`Loaded` 发出后在存储线程里检查（会推迟第一条命令，但不阻塞 UI）；有问题发 `Event::Degraded`，历史仍可读写。
- `quick_check` 不验证唯一约束和索引内容；诊断页可提供完整 `integrity_check`。

### 10.4 降级到内存模式

内存模式不是残废状态：采集、去重、置顶、删除、复制、清空都按现有 `History` 工作，只是退出后丢失。切换时：

- 用 `History::replace` 装入已加载的记录（如果存储是在运行中挂掉）；
- `next_id` 从当前最大值 + 1 继续；
- 列表/设置页持续显示降级原因，避免用户误以为已经持久化。

### 10.5 备份与恢复

- 应用运行中不要直接复制 `history.sqlite3`：回滚日志模式下还有 `-journal`，未来切 WAL 后还有 `-wal`/`-shm`；只复制主文件可能得到不完整的历史。
- 运行中备份用 SQLite Backup API（rusqlite 的 `backup` feature）或 `VACUUM INTO 'history-backup.sqlite3'`；后者要求目标文件不存在，输出是一个干净的单文件库。
- 应用关闭后可以直接复制 `history.sqlite3`；确认同目录没有遗留日志文件。
- 恢复时替换文件再启动；如果 `user_version` 比当前应用新，应用会拒绝打开并保留文件，不会自动降级覆盖。
- 从 v2 起，破坏性迁移前自动做一次备份（失败则中止迁移），备份文件放在同目录并带版本号。

## 11. 安全与隐私

### 11.1 存储边界

- 数据库在用户自己的 `%LOCALAPPDATA%`，ACL 默认只给当前用户；同一用户下运行的其他程序仍然可以读，这是桌面应用的现实边界。
- 不加密。剪贴板里可能有密码、令牌、私钥；如果产品要求更高，后续用 DPAPI 加密 `text_body`/`png` 或整库加密（SQLCipher），这会影响 `STRICT`、迁移和性能，不在本期。
- 错误信息和日志不写剪贴板正文、文件路径、图片字节；只写记录 id、kind、数量、错误码和数据库路径。

### 11.2 清空的真实语义

`DELETE FROM clips` 是逻辑删除：页面进入 freelist，内容可能残留在空闲页、日志文件、备份或 SSD 预留区。`secure_delete = ON` 会在删除/更新时尽量把旧内容覆盖为零；清空后再 `VACUUM` 可以重建文件、丢掉空闲页。仍然不能保证：

- 回滚日志或 WAL 文件里尚未被 checkpoint/清空掉的旧内容；
- 文件系统快照、备份工具、云盘同步副本；
- SSD 磨损均衡、磁盘固件缓存；
- 系统剪贴板本身和其他剪贴板管理器。

界面上应写“清除 in-paste 的历史记录”，不要承诺“不可恢复”。如果要提供“彻底清除”，至少执行：`DELETE` → `VACUUM` → 关闭连接；并提示外部备份仍需用户自行处理。

### 11.3 Windows 历史排除标记

继续沿用剪贴板层的排除逻辑：`ExcludeClipboardContentFromMonitorProcessing` 存在即跳过；`CanIncludeInClipboardHistory` 存在时只有 DWORD 1 才保存，读不到标记也跳过。持久化入口只消费已经过滤过的 `Captured`，不再重复判断。 [Windows 剪贴板历史标记](https://learn.microsoft.com/en-us/windows/win32/dataxchg/clipboard-formats#cloud-clipboard-and-clipboard-history-formats)

### 11.4 启动不导入旧剪贴板

§3.5 的 `Baseline` 策略同时是隐私和一致性选择：用户清空历史后重启，不会因为系统剪贴板里还留着内容而“复活”记录。

### 11.5 容量与拒绝服务

- 软配额默认 256 MiB（`SUM(byte_size)`）。采集新内容前检查；超出时淘汰最旧的未置顶记录，全部置顶则拒绝本次采集并提示。
- `byte_size` 不含索引和页开销；实际文件大小用 `PRAGMA page_count * page_size` 展示。
- 硬上限（已启用）：`PRAGMA max_page_count = 262144`（4 KiB 页下约 1 GiB），防止异常情况下写满磁盘；触发 `SQLITE_FULL` 时按 §10.2 处理。已有库超过该值时 SQLite 忽略设置，不会截断。

## 12. 容量、性能与观测

### 12.1 目标

| 指标 | 目标 | 说明 |
| --- | --- | --- |
| 启动加载（1000 条文本） | < 100 ms | release 构建，SSD |
| 单次文本采集提交 | < 20 ms | 不含 UI 轮询的 50 ms 粒度 |
| 单次 16 MiB 图片采集 | < 200 ms | SHA-256 + 写入；在存储线程，不卡 UI |
| 退出排空 | < 2 s | 队列为空时通常 < 50 ms |
| 常驻内存增量 | < 150 MiB | 1000 条文本 + 少量图片；图片多时触发二期 |
| 数据库体积 | < 512 MiB | 软配额 256 MiB + 空闲页/索引余量 |

### 12.2 观测点

- 启动时记录：SQLite 版本、库路径、`user_version`、记录数、加载耗时、图片总字节。
- 每次写：debug 构建记录命令类型、耗时、是否命中、是否淘汰；不要记录内容。
- 每次退出：`PRAGMA optimize` 耗时、关闭耗时、库文件大小。
- 实现：以上都写到 stderr（`[in-paste] storage...`）。启动行包含 SQLite 版本、schema 版本、记录数/跳过数、图片总字节、加载耗时和库路径；写入日志只在 debug 构建输出。
- 失败：错误码、操作类型、重试次数。

### 12.3 调优

- `PRAGMA optimize`：长期连接在打开时跑 `PRAGMA optimize=0x10002`，退出时再跑一次；也可以每天一次。不建议手动 `ANALYZE`，1000 行用不上。
- `cache_size` 从 -8192 起调；如果读图频繁再加大。
- 批量读取子表用分块；不要在一次查询里 `IN (1000 个 id)` 的同时读 16 MiB 图片。
- 裁剪 SQL 使用 `LIMIT -1 OFFSET 1000` + 索引扫描；不要 `DELETE ... ORDER BY ... LIMIT`（那需要 `SQLITE_ENABLE_UPDATE_DELETE_LIMIT` 编译选项，bundled 默认没有）。

### 12.4 图片决策门

满足任一条件就启动二期设计：

- 图片记录 > 200 条，或图片总字节 > 100 MiB；
- 启动加载或 `sync_images` 超过 200 ms；
- 常驻内存增量超过 150 MiB；
- 用户反馈滚动/预览卡顿。

## 13. 实施拆分

| PR | 内容 | 主要文件 | 完成标准 |
| --- | --- | --- | --- |
| 1 | 存储骨架：DDL、迁移、打开/PRAGMA、repo 行映射、摘要/大小校验、线程循环；只做存储层测试 | `src/storage/*`、`Cargo.toml` | 临时文件建库/重开/迁移/级联删除/去重/裁剪测试通过；`cargo clippy` 干净 |
| 2 | 启动接线：`main` 创建存储，`UiApp` 加载快照、`Connecting/Degraded/Unavailable` 状态、`pending_captures`、`Baseline` 启动策略 | `main.rs`、`app.rs`、`clipboard.rs`、`core/model.rs` | 重启后历史/置顶保留；首次启动不导入旧剪贴板；存储不可用时内存模式可采集 |
| 3 | 写路径接线：Capture/Touch/Pin/Delete 的 ack 应用、置顶按钮防重、复制回写提示 | `app.rs`、`storage/*` | 三类内容 + 文件往返正确；重复采集保留 id/置顶；复制后排序更新；删除级联 |
| 4 | 清空/退出/配额/诊断：Clear + VACUUM、退出 drain、配额淘汰、错误展示、加载校验 | `app.rs`、`storage/*`、`settings.rs` | 清空后迟到回执无效；退出不丢已提交；超限有提示；损坏记录跳过 |

建议顺序：1 → 2 → 3 → 4；PR1 不接 UI，便于先把 SQL 行为测透。

## 14. 测试计划

### 14.1 单元

- 摘要：文本首尾空白、换行、Unicode、链接；图片尺寸/字节变化；文件顺序/数量变化；同内容摘要稳定。
- `byte_size`：三类内容与上限边界。
- 行映射：`SystemTime ↔ ms`、`PathBuf ↔ UTF-16LE`、`Item.id ↔ i64` 越界。
- 内存 `History`：新增 `activity_seq` 后，现有去重/置顶/裁剪/清空测试仍通过。

### 14.2 集成（临时文件）

- 建库 → 关闭 → 重开：三类内容、置顶、排序、`user_version`、`application_id`。
- 去重：同内容采集两次只更新 `updated_at`/`activity_seq`，保留 `id`、`created_at`、`pinned`。
- 同毫秒：连续两次采集/置顶+复制，排序由 `activity_seq` 决定。
- 裁剪：1001 条时淘汰最旧；1000 条全置顶时新记录被淘汰；`RETURNING` 的 id 集合正确。
- 级联：删除/清空后 `clip_files`/`clip_images` 为空；`sqlite_sequence` 继续增长。
- Touch/置顶/删除不存在的 id：`changes() == 0`，不报错。
- 迁移：空库 → v1；v1 重开不重复建表；`user_version = 2` 被拒绝。
- 不变量：手工插入缺图片/坏路径，加载校验能发现并跳过。

### 14.3 故障注入

- 第二个连接持有写锁：采集在 `busy_timeout` 后失败并提示；释放后下一次成功。
- 文件只读/目录只读：启动进入 `Unavailable`，不修改文件。
- 截断数据库文件：启动报损坏，原文件保留。
- 迁移中途失败（临时 SQL 错误）：回滚，`user_version` 不变。
- 关闭前塞入多条命令：全部按顺序提交或明确失败，重启后只有已提交数据。

### 14.4 手工验收

| 场景 | 预期 |
| --- | --- |
| 文本/链接/图片/文件各复制一次，重启 | 类型、内容、预览、置顶、时间正确 |
| 重复复制同一内容 | 不新增，移到最前，置顶保留 |
| 复制回写 | 系统剪贴板内容一致，记录置顶到最前，面板收起 |
| 删除/清空后重启 | 不复活；清空后系统剪贴板里的旧内容不被收录 |
| 暂停/恢复 | 暂停期间不记录，恢复后下一次复制开始记录 |
| 数据库被占用/只读/损坏 | 有明确提示，不卡死，内存模式仍可用 |
| 1000 条 + 多张图片启动 | 耗时可接受；超过门槛记录诊断 |
| 退出时正在写入 | 不出现半条记录；重启库可打开 |

### 14.5 已验证的 SQL 行为

设计阶段，本文的 DDL、约束、去重/裁剪/级联/清空/排序查询在 SQLite 3.53.1 上用一次性脚本（49 项断言，未入库）跑过，包括：

- `STRICT` 类型拒绝、各 `CHECK` 约束、`UNIQUE(activity_seq)`；
- 同摘要命中、首尾空白不折叠、文件顺序/Unicode 路径往返；
- 1001 条裁剪只删最旧 2 条、全置顶时新记录被淘汰；
- 置顶/取消置顶不改活跃序、Touch 不存在 id 为 no-op；
- 级联删除、清空后 `AUTOINCREMENT` 不复用；
- 三条查询（列表、摘要、裁剪）都走预期索引；
- `user_version`/`application_id` 在事务回滚后恢复、`foreign_keys` 在事务内是 no-op；
- WAL 开关与关闭后 `-wal`/`-shm` 的清理行为。

实现落地时把上述用例改写成 Rust 集成测试（`tempfile` + `Connection`），不要只依赖手工验收；一次性核对脚本不入库。

当前入库的存储测试（`cargo test storage::`）：

| 模块 | 覆盖 |
| --- | --- |
| `storage::db` | 空库迁移到 v1 并重开；拒绝过新版本、别的 `application_id`、v0 但已有表的文件；迁移失败后 `user_version`/`application_id`/DDL 全部回滚；只读文件被拒绝且字节不变；截断文件报损坏且原样保留 |
| `storage::repo` | 三类内容往返；去重保留 id/`created_at`/置顶；同毫秒连续写入、Touch、置顶/取消置顶的顺序由 `activity_seq` 决定；1000 条裁剪与全置顶淘汰；级联与清空后 id 不复用；超限拒绝与文本上限含结尾 NUL；配额淘汰与全置顶拒绝；缺图片 BLOB、文件位置不连续、文本挂图片 BLOB 被跳过；去重忽略隐藏记录；磁盘写满时的淘汰顺序；健康检查 |
| `storage::worker` | 线程往返 + 重启 + 清空；快照失败为 `Unavailable` 且不改库；关闭时排空已入队命令；另一连接持写锁时 busy 失败、释放后成功；busy 只重试一次；`max_page_count` 模拟磁盘写满后淘汰并重试成功；损坏/只读错误停止写入 |
| `storage::digest` | 空白/大小写敏感；图片尺寸和字节参与摘要；文件顺序敏感 |

未自动化：§3.5 的启动基线和 `import_current`（需要真实剪贴板）、注销时的排空（需要 `WM_ENDSESSION`），留在 §14.4 手工验收。

### 14.6 质量门

`cargo fmt --check`、`cargo clippy --all-targets`、`cargo test`、`cargo build --release` 全过；存储模块的单测在 Windows 上跑（路径/UTF-16 语义和 Linux 不同）。

## 15. 风险与开放问题

| 风险/问题 | 影响 | 当前决定 | 触发后 |
| --- | --- | --- | --- |
| 图片全量加载 | 启动慢、内存高 | 一期全量 + 门槛 | 二期缩略图/按需（§9.4） |
| 16 MiB × 1000 的极端体积 | 磁盘占用大 | 软配额 256 MiB + 淘汰 | 可调配额/压缩/存文件 |
| 回滚日志每次提交 fsync | 写延迟 | 存储线程异步，UI 无感 | 实测超标再评估 WAL |
| 清空/VACUUM 耗时 | 卡存储线程、退出变慢 | 清空事务 + 后台 VACUUM，退出有超时 | 分块删除/取消 VACUUM |
| `secure_delete` 写放大 | 删除/更新变慢 | 开启，1000 条规模可接受 | 改成 `FAST` |
| 数据库损坏 | 历史丢失 | 不自动删；显式重建 | 备份/导出功能 |
| `%LOCALAPPDATA%` 重定向到网络盘 | 文件锁不可靠、可能频繁 `SQLITE_BUSY` | 打开失败则内存模式 | 提示更换本机目录；WAL 不适用于网络盘 |
| 其他剪贴板管理器/安全软件锁库 | `SQLITE_BUSY` | busy_timeout + 一次重试 | 提示“数据库被占用” |
| 摘要算法升级 | 需要全表重算 | 版本化迁移，分批回填 | 引入 `digest_v2` 列 |
| 内存模式与持久化模式行为漂移 | 用户困惑 | `History` 共用排序/分类规则；启动策略显式 | 补一致性测试 |

开放问题（不影响本期落地，但需要在 PR 描述里记录结论）：

1. 首次安装是否导入当前剪贴板？本文选择“不导入”；如果要导入，需要单独设计“空库首次启动”的一次性策略。
2. 配额是否暴露到设置页？本期只做默认值和提示。
3. 图片最终存库还是存文件？本期存库；当库文件 > 1 GiB 或清空/VACUUM 明显变慢时重新评估。
4. 是否需要“导出历史”（JSON/HTML）？需要时用 Backup API 或只读连接，不要在 UI 线程读库。

## 16. 参考资料

- [rusqlite（crates.io）](https://crates.io/crates/rusqlite) · [rusqlite 仓库](https://github.com/rusqlite/rusqlite) · [`Connection` API](https://docs.rs/rusqlite/latest/rusqlite/struct.Connection.html)
- [SQLite STRICT 表](https://sqlite.org/stricttables.html)（3.37.0）
- [SQLite RETURNING](https://sqlite.org/lang_returning.html)（3.35.0）
- [SQLite WAL](https://sqlite.org/wal.html)（含 WAL-reset bug；修复版本 3.51.3）
- [SQLite PRAGMA](https://sqlite.org/pragma.html)：`busy_timeout`、`foreign_keys`、`journal_mode`、`synchronous`、`secure_delete`、`trusted_schema`、`user_version`、`application_id`、`optimize`、`wal_checkpoint`
- [SQLite 限制](https://sqlite.org/limits.html)：宿主参数 32766、BLOB/行上限、`max_page_count`
- [AUTOINCREMENT](https://sqlite.org/autoinc.html) · [外键](https://sqlite.org/foreignkeys.html) · [WITHOUT ROWID](https://sqlite.org/lang_createtable.html#the_without_rowid_clause)
- [VACUUM](https://sqlite.org/lang_vacuum.html) · [备份 API](https://sqlite.org/backup.html) · [ANALYZE](https://sqlite.org/lang_analyze.html) · [PRAGMA optimize](https://sqlite.org/pragma.html#pragma_optimize)
- [Windows 剪贴板格式与历史标记](https://learn.microsoft.com/en-us/windows/win32/dataxchg/clipboard-formats#cloud-clipboard-and-clipboard-history-formats)
- [已知文件夹 `FOLDERID_LocalAppData`](https://learn.microsoft.com/en-us/windows/win32/shell/knownfolderid)

## 附录 A：PRAGMA 速查

| PRAGMA | 值 | 作用域 | 说明 |
| --- | --- | --- | --- |
| `busy_timeout` | 2000 | 连接 | 外部占用时等待 2 s |
| `foreign_keys` | ON | 连接 | 必须事务外设置；级联删除依赖它 |
| `journal_mode` | DELETE | 数据库（持久） | 首版回滚日志 |
| `synchronous` | FULL | 连接 | 回滚日志下的安全档 |
| `secure_delete` | ON | 连接 | 删除/更新尽量覆盖旧内容 |
| `trusted_schema` | OFF | 连接 | 官方推荐的加固 |
| `cache_size` | -8192 | 连接 | 约 8 MiB 页缓存 |
| `max_page_count` | 262144 | 连接 | 约 1 GiB 硬上限 |
| `user_version` | 1 | 数据库（持久） | 迁移版本 |
| `application_id` | 1768845427 | 数据库（持久） | `0x696E7073` = “inps” |
| `wal_checkpoint` | TRUNCATE | 连接 | 切 WAL 后清空/退出时用 |
| `optimize` | — | 连接 | 打开（`0x10002`）、退出各一次 |

## 附录 B：错误码与界面反馈

| SQLite/rusqlite | 分类 | UI 行为 |
| --- | --- | --- |
| `SQLITE_BUSY` / `SQLITE_LOCKED` | 暂时不可用 | 等待/重试一次；仍失败提示“历史数据库被占用” |
| `SQLITE_READONLY` | 无写权限 | 启动 `Unavailable`；运行中 `Halted`，停止写入，切内存模式 |
| `SQLITE_CORRUPT` / `SQLITE_NOTADB` | 损坏/格式不符 | 启动 `Unavailable`；运行中 `Halted`，停止写入，保留文件，切内存模式并提示重建 |
| `SQLITE_FULL` | 磁盘满/配额 | 采集时先淘汰最旧的未置顶记录再重试一次；仍失败提示“磁盘空间不足” |
| `SQLITE_IOERR` | I/O 错误 | 本次操作失败，保留已提交状态 |
| `SQLITE_CANTOPEN` | 无法打开 | 启动 `Unavailable`，内存模式 |
| `SQLITE_CONSTRAINT` | 不变量/bug | 记录操作与 id，提示“历史保存失败”；不重试 |
| `SQLITE_MISUSE` | 代码错误 | 同上，debug 构建直接断言 |
| 线程 panic/通道断开 | 存储停止 | `Stopped`，切内存模式，提示重启 |

## 附录 C：storage 线程骨架

```rust
pub fn spawn(path: PathBuf) -> (StorageClient, StorageShutdown) {
    let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();
    let (evt_tx, evt_rx) = mpsc::channel::<Event>();
    let join = thread::Builder::new()
        .name("storage".into())
        .spawn(move || run(path, cmd_rx, evt_tx))
        .expect("spawn storage thread");

    (StorageClient { commands: cmd_tx.clone(), events: evt_rx },
     StorageShutdown { commands: cmd_tx, join })
}

fn run(path: PathBuf, rx: Receiver<Command>, tx: Sender<Event>) {
    let mut conn = match open_and_migrate(&path) {
        Ok(conn) => conn,
        Err(error) => {
            let _ = tx.send(Event::Loaded {
                items: Vec::new(),
                status: StorageStatus::Unavailable(error.to_string()),
            });
            return;
        }
    };

    match load_snapshot(&conn) {
        Ok(items) => {
            let _ = tx.send(Event::Loaded { items, status: StorageStatus::Ready });
        }
        Err(error) => {
            // 读不出快照就不能写：写路径会删掉界面上看不到的旧记录。
            let _ = tx.send(Event::Loaded {
                items: Vec::new(),
                status: StorageStatus::Unavailable(error.to_string()),
            });
            return;
        }
    }

    while let Ok(command) = rx.recv() {
        match command {
            Command::Shutdown => break,
            command => {
                if let Err(error) = handle(&mut conn, command, &tx) {
                    let _ = tx.send(Event::Error {
                        op: error.op,
                        id: error.id,
                        message: error.message,
                    });
                    // 损坏/只读：再发 Event::Halted 并 return（实际实现见 worker.rs）。
                }
            }
        }
    }

    let _ = conn.execute_batch("PRAGMA optimize;");
    // Connection drop 关闭句柄；已提交的事务都已落盘，未提交的由 SQLite 回滚。
}
```
