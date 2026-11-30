# SQLite 剪贴板历史接入设计

首版用 SQLite 恢复剪贴板历史和记录置顶状态，沿用现有的 1000 条上限、内容分类和搜索。SQLite 负责已提交的历史，`UiApp` 保留列表、搜索和预览使用的内存数据。剪贴板监听仍在现有 Win32 工作线程中运行。列表分页、虚拟化和窗口设置持久化可以独立接入。

## 接入位置

新增一个存储模块，例如 `src/storage/`。先将建库、迁移、读取和写事务实现为普通 Rust 方法，再用一条存储工作线程持有 `rusqlite::Connection`，通过命令和结果通道与 UI 通信。建库、加载、去重和提交都在该线程完成。`rusqlite` 的 `bundled` 特性适合此 Windows 项目，由 Cargo 构建并链接 SQLite。 [rusqlite 使用说明](https://github.com/rusqlite/rusqlite#usage)

| 入口 | 改动 |
| --- | --- |
| 启动 | `Instance::start()` 选出主实例后创建存储线程。存储先迁移并加载，UI 收到首批快照后刷新 `History.items`、图片缓存和预览。启动期间收到的新采集按顺序排到加载之后，避免快照覆盖新记录。 [main.rs](../src/main.rs) · [UiApp::new](../src/ui/app.rs) |
| 采集 | `UiApp::poll` 收到 `ClipboardEvent::Captured(content)` 后提交 `Capture(content)`，代替直接调用 `history.capture`。继续复用核心层的内容分类和标题生成。 [app.rs](../src/ui/app.rs) · [model.rs](../src/core/model.rs) |
| 从历史复制 | Enter 和行内复制仍调用 `clipboard.copy`。收到 `Copied(id)` 时提交 `Touch(id)`，只更新现存记录的活跃时间和排序，并按原交互收起面板。收到 `CopyError` 时保留面板和原排序。Windows 回写与数据库提交是两步，后者失败时提示历史更新失败。 [app.rs](../src/ui/app.rs) |
| 记录置顶与删除 | 将 `on_row_action` 的记录置顶和删除接到 `SetPinned(id, bool)` 和 `Delete(id)`。置顶发送目标值，便于重试。窗口置顶由 `UiApp::toggle_pin` 管理，是独立功能。 [app.rs](../src/ui/app.rs) |
| 暂停与清空 | 暂停沿用剪贴板线程的状态和事件版本过滤。清空时先调用现有的 `discard_pending_captures()`，再向同一个存储队列发送 `Clear`。已排队写入先执行，随后统一删除。收到清空提交结果后，清理列表、选中项、预览和图片缓存。 [app.rs](../src/ui/app.rs) · [clipboard.rs](../src/platform/clipboard.rs) |
| 退出 | 设置页退出、托盘退出和关闭主窗都要覆盖。让存储线程在进程结束前排空已接收的写命令并关闭连接。等待放在应用退出流程中，避免 GPUI 绘制线程同步等待磁盘操作。 [main.rs](../src/main.rs) · [app.rs](../src/ui/app.rs) |

由现有 `UiApp::poll` 消费存储结果。在事务提交成功后才应用记录变化和被淘汰的 ID，然后更新预览。首批加载返回完整快照，后续操作返回必要的变化即可。`History.next_id` 和内存去重只在内存模式使用，SQLite 模式下由存储生成 ID、排序和裁剪。列表继续调用 `Item::matches_query`，保留现有的 Unicode 大小写处理与搜索范围。

## 表结构

`clips` 存列表字段和文本正文，`clip_files` 按顺序存文件路径，`clip_images` 存 PNG 原始字节。图片尺寸留在 `clips`，列表日后可以先查元数据，按需取图。外键级联删除由同一个事务完成。SQLite `STRICT` 表需要 SQLite 3.37.0 或以上。 [SQLite STRICT 表](https://sqlite.org/stricttables.html) · [SQLite 外键](https://sqlite.org/foreignkeys.html)

```sql
CREATE TABLE clips (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL CHECK (kind IN ('text', 'link', 'image', 'file')),
    title TEXT NOT NULL,
    text_body TEXT,
    content_digest BLOB CHECK (length(content_digest) = 32),
    image_width INTEGER CHECK (image_width > 0),
    image_height INTEGER CHECK (image_height > 0),
    file_count INTEGER CHECK (file_count > 0),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    activity_seq INTEGER NOT NULL UNIQUE CHECK (activity_seq > 0),
    pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    CHECK ((text_body IS NOT NULL) = (kind IN ('text', 'link'))),
    CHECK ((content_digest IS NOT NULL) = (kind <> 'file')),
    CHECK ((image_width IS NOT NULL) = (kind = 'image')),
    CHECK ((image_height IS NOT NULL) = (kind = 'image')),
    CHECK ((file_count IS NOT NULL) = (kind = 'file'))
) STRICT;

CREATE TABLE clip_files (
    clip_id INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position >= 0),
    path_utf16le BLOB NOT NULL
        CHECK (length(path_utf16le) > 0 AND length(path_utf16le) % 2 = 0),
    PRIMARY KEY (clip_id, position)
) STRICT, WITHOUT ROWID;

CREATE TABLE clip_images (
    clip_id INTEGER PRIMARY KEY REFERENCES clips(id) ON DELETE CASCADE,
    png BLOB NOT NULL CHECK (length(png) > 0)
) STRICT;

CREATE INDEX clips_display_order ON clips(pinned DESC, activity_seq DESC);
CREATE INDEX clips_digest ON clips(content_digest);
CREATE INDEX clips_file_count ON clips(file_count) WHERE kind = 'file';

PRAGMA user_version = 1;
```

- **ID 与时间**。用 SQLite 自动生成的 `id`，从 `i64` 转成现有 `Item.id` 时检查范围。`AUTOINCREMENT` 让清空后新记录获得新 ID，避免延迟到达的 `Copied(id)` 刷新另一条记录。两列时间用 Unix 毫秒展示。用事务内的 `COALESCE(MAX(activity_seq), 0) + 1` 更新活跃顺序，同一毫秒内的两次操作也有确定的先后。列表和淘汰使用 `ORDER BY pinned DESC, activity_seq DESC`。 [SQLite AUTOINCREMENT](https://sqlite.org/autoinc.html)
- **文本和链接**。按 `Content::Text` 保存完整原文，链接只是列表分类。摘要用固定格式的 SHA-256，例如单字节类型 `1` 加原文 UTF-8。用摘要查候选后比较原文，保留首尾空白和换行。
- **图片**。保存原 PNG 字节与宽高。摘要可用单字节类型 `2`、两个小端 `u32` 宽高，再接 PNG 字节。候选命中后比较宽高和 PNG。`ImageData.hash` 在恢复时通过 `hash_bytes` 重算，继续供现有 UI 缓存使用。
- **文件**。路径按原顺序写入 `clip_files`。用 `OsStrExt::encode_wide` 和 `OsStringExt::from_wide` 往返原始 Windows 路径，`to_string_lossy()` 仅用于展示。先用 `kind` 和 `file_count` 缩小范围，再比较恢复后的 `Vec<PathBuf>`，沿用 Rust 目前的路径相等语义。资源管理器复制的图片路径仍存为文件。读取时检查子行数量和位置连续性，并校验图片有对应的 BLOB。

## 写事务与队列顺序

**采集**。复用 `Content::is_empty`，然后在同一写事务内查找重复项、分配 `activity_seq`、插入父行及子行或更新已有记录，最后执行数量裁剪。重复项保留 `id`、首次创建时间、置顶状态和原内容，只更新 `updated_at_ms` 与 `activity_seq`。裁剪使用与列表一致的排序。 [现有 History 行为](../src/core/model.rs)

```sql
DELETE FROM clips
WHERE id IN (
    SELECT id
    FROM clips
    ORDER BY pinned DESC, activity_seq DESC
    LIMIT -1 OFFSET ?1
)
RETURNING id;
```

`?1` 绑定 `MAX_ITEMS`。如果 1000 条全置顶，新进来的未置顶记录会被同一事务淘汰，保持当前行为。提交后把保留的记录变更和淘汰 ID 一并返回。若新记录已被淘汰，结果只带删除变化。 [SQLite RETURNING](https://sqlite.org/lang_returning.html)

**复制回写、置顶与删除**。`Touch(id)` 只做 `UPDATE ... WHERE id = ?`，目标已删除或淘汰时按无变化处理。置顶只更新 `pinned`，保留原活跃顺序。同一条记录的置顶按钮可以等上一条命令返回后再接受下一次点击，避免连续点击从同一个旧状态计算目标值。删除和清空直接删 `clips`，由外键删除关联数据。清空与这些写命令使用同一 FIFO 队列，清空后的旧 `Copied(id)` 只能命中零行。

**启动与恢复**。当前监听器会在安装后读取系统剪贴板。启用持久化后，建议在注册监听前记下当前序列号作为启动基线，然后在线程首次检查时处理与基线不同的序列号。这样从应用启动后发生的复制开始记录，用户清空后重启也不会重新收录系统剪贴板里遗留的内容。暂停和恢复继续沿用当前的序列号及事件版本控制。 [当前监听实现](../src/platform/clipboard.rs)

## 数据库生命周期与失败处理

- 数据库放在 `%LOCALAPPDATA%\in-paste\history.sqlite3`，以当前 Windows 用户为边界。连接创建后、开启事务前设置 `PRAGMA foreign_keys = ON`，并配置有限的 `busy_timeout`。首版单连接可以用默认回滚日志。将来需要并发读时再评估 WAL，备份时使用 SQLite Backup API 或在连接妥善关闭后复制数据库。 [SQLite PRAGMA](https://sqlite.org/pragma.html) · [SQLite WAL](https://sqlite.org/wal.html) · [SQLite Backup API](https://sqlite.org/backup.html)
- 迁移用 `PRAGMA user_version` 辨认版本。初始化 DDL 和版本号更新在同一事务内完成，逐版本迁移。遇到更高版本、打不开的文件或迁移失败时保留原数据库并显示原因。如允许降级到临时内存模式，在 UI 上明确标明。运行中写失败按本次操作失败处理，保留最后已提交的界面状态和数据。 [SQLite user_version](https://sqlite.org/pragma.html#pragma_user_version)
- 持久化入口只消费现有剪贴板工作线程发出的 `Captured`。继续沿用 Windows 历史排除标记，暂停期间的内容也通过现有事件过滤。正文、路径和图片数据避免出现在日志中。清空历史会删除 in-paste 的数据库记录，Windows 剪贴板内容由用户继续控制。SQLite 日志、旧页和外部备份仍可能留有内容，清空属于逻辑删除。 [Windows 剪贴板历史标记](https://learn.microsoft.com/en-us/windows/win32/dataxchg/clipboard-formats#cloud-clipboard-and-clipboard-history-formats) · [SQLite secure_delete](https://sqlite.org/pragma.html#pragma_secure_delete)
- 首次接线可以在存储线程还原完整 `Item`，复用当前预览和回写。当前 `sync_images` 会把 PNG 再复制到 UI 图片资产，启动时全量加载会放大常驻内存。遇到大量图片时，可以让列表先用元数据，再在预览或回写时按 ID 取 PNG，并在 UI 上保持待加载状态。图片表已经支持这条查询路径。 [当前图片缓存](../src/ui/app.rs)

## 实施顺序与验收

1. 用临时 SQLite 文件跑建库、关闭重开、三类正文往返和级联删除。样本包含多行中文文本、带首尾空白的链接、透明 PNG、按顺序排列的 Unicode Windows 路径。验证图片文件复制仍走文件分支。
2. 接入后台加载和 `Captured`，验证重复采集保留 ID 与置顶、同毫秒排序、超过 1000 条时按正确顺序淘汰。让写事务在插入子行后回滚，确认重启时只有已提交的数据。
3. 接入 `Copied`、置顶、删除、清空和退出。验证清空后迟到的复制回执、清空后立即退出并重启、暂停后恢复，以及带排除标记的内容。检查数据库忙、只读和未知版本时的界面反馈。
4. 在 Windows 上从资源管理器、浏览器和截图工具各复制一次，退出重启后分别回写到能消费对应格式的应用。用有多张大图的数据库测一次启动耗时和峰值内存，再决定何时切换到按需读图。
