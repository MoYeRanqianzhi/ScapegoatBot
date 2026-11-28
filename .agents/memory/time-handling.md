---
name: time-handling
description: 时间类型、落盘格式和本地调度的兼容约束；改时间写入、解析、命名或定时器前读
metadata:
  type: project
  scope: 消息归档、SQLite 与 JSONL 时间、文件命名、本地调度与保留
  status: active
  last_verified: 2026-11-28
---

- 绝对时刻、消息时间和时间线上的比较用 `jiff::Timestamp`；本地显示和日/月分区用
  `ZonedDateTime`（生产取系统时区），日期筛选用 `civil::Date`，定时器解析墙上时刻用
  `civil::DateTime` 配合 `TimeZone`。经过时长用 `SignedDuration`；一天的经过时长是 24 小时，
  不是跨一个日历日。已有整数 Unix 秒/毫秒继续向下取整，包括纪元之前；`monitor.last:<name>` 存秒。
- SQLite 和 JSONL 信封的 UTC 字段用 `storage::format_rfc3339`（或 `now_rfc3339`），
  写 `+00:00`，不写 `Z`；小数秒沿用 0/3/6/9 位。读取绝对时刻时接受 `+00:00`、`Z` 和其他偏移。
  归档里的 `QqMessage.time` 是负载，不是信封：它仍写 `Z`，小数精度相同。
  读取不解析外层 `ts`；负载时间无法解析时，批量读取和重建索引告警并跳过该行。
- 外部 OneBot `time` 缺失、非整数、超出 `Timestamp` 范围或比接收时刻晚超过 24 小时，
  就以接收时刻替代并记 debug 原值。显式、有效的 Unix 秒 `0` 仍是纪元时刻。
- 保留原有文件命名的时间前缀：消息与会话文件 ID 是 UTC `%Y%m%dT%H%M%S%.fZ`
  （0/3/6/9 位小数）；实际 transcript 分段文件名前缀只到 UTC 秒 `%Y%m%dT%H%M%SZ`。
  回合缓冲与隔离文件是 UTC `%Y%m%dT%H%M%S%.3fZ`（整秒写 `.000`）；
  VFS 回收站是 UTC `%Y%m%d-%H%M%S`；默认备份目录用本地 `%Y%m%dT%H%M%S`。
  文件 ID 绑定进加密 AAD，不是排序键；同秒的 `Z` 字典序在小数点之后。
- `at` / `cron` 遇 DST 缺口推进到首个有效分钟（02:30 → 03:00，不是 03:30），遇重复时刻只取较早一次；
  `every` 使用固定经过时长。消息按龄保留先在时间线上回退 N×24 小时，再取本地月；
  只删严格早于截点的整月。配额先清理最旧的非当前月；两条规则都不删当前月。

**Evidence:** `src/storage/mod.rs:656` 的时间助手及测试 `rfc3339_retains_offsets_and_precision_in_storage`、
`filenames_keep_legacy_date_and_fraction_shapes`、`persisted_unix_seconds_and_millis_floor_fractional_instants`；
`src/qq/event.rs:382` 的外部时间边界测试，及 `src/storage/messages.rs:721` 的 `old_archive_timestamp_line_roundtrips`、
`unusable_time_in_archive_skips_only_its_line`。本地调度见 `src/monitor/timer.rs:164` 的 `resolve_local` 与固定纽约时区的
`daily_timer_advances_gap_to_first_valid_minute`、`cron_timer_runs_once_at_earlier_fold_instant`、
`every_uses_fixed_hours_across_dst`；消息按月保留见 `src/storage/messages/retention.rs:5`。
HTTP 日期见 `src/providers/mod.rs:698` 的定值 GMT `Retry-After` 测试。

**Recheck when:** 更换时间库、改时间写入或解析、引入新的时间字段、改归档命名/索引/保留或调度规则。

**Why:** SQLite 会按文本比较旧行和新行（如 outbox 的 `created_at`、会话的 `started_at`、VFS 的
`trashed_at`）；混写 `Z` 或不同的小数精度会改变比较结果。归档负载与文件命名保留旧格式，是为了和既有数据
共存；会话/消息列表读的是 SQL `started_at` / `ts`，不能改用文件名字排序。日历分区与定时又必须尊重本地时区，
不能用 UTC 日期代替。相关归档约束见 [[storage-invariants]]。

**How to apply:** 按需要选择绝对时刻、本地日期或经过时长；落盘使用相应的现有格式助手。改读写时用固定旧字面量
验证回读与新输出；改调度时用固定时区验证缺口和回拨，不依赖机器时区或 Jiff 默认的缺口消歧行为。
