# 依赖迁移

目标：用 jiff 替代停止维护的 chrono；用标准库的文件锁和 fs4 的可用空间查询替代 fs2；
保留 dirs 的主目录解析；按范围升级 HKDF/SHA-2 与 rustix。

用户决定（2026-11-28）：“既然不支持了那么这个库一定不能用，所以更换是必须的”。

第一部分兼容性要求：除下文负责人明确排除的旧负载外，旧数据仍可读，比较与排序维持现状。SQLite 和文件里的 UTC RFC 3339
保留 `+00:00`，小数秒 0/3/6/9 位，解析兼容 `Z` 与其他偏移；消息归档的 Serde 形态不变，
核对其他持久化类型；各 UTC/本地文件名和 Unix 秒/毫秒单位不变。DST 跳时推到首个有效分钟，
重复时刻取较早的 instant；保留精确的 24 小时时长和按本地日历的保留边界；兼容 HTTP 日期，
模型与用户看到的本地时间不变。用旧格式字面量验证。

## 进度与决定

- 2026-11-28 Codex：从干净的 `main`（`dd7dbe1`）建立 `codex/deps`。Cargo 镜像
  `add jiff@1 --features serde --dry-run` 退出 0，识别所需依赖、未写清单。
- 2026-11-28 Codex：基线的 `cargo-deny --offline check bans licenses sources` 退出 1，
  选项已识别，但官方 registry 缓存缺 `sqlite-wasm-rs 0.6.3`、`fontconfig-parser 0.5.8`；
  不属于不识别 `--offline` 的回退条件，没有改 registry 配置。
- 2026-11-28 Codex：`cargo tree --locked --offline -i digest` 表明已有 `digest 0.10.7` 不只来自
  HKDF/SHA-2。锁定的 `tungstenite 0.26.2` 经 `sha1 0.10.7` 依赖 `digest 0.10.7`；
  `sha2 0.11.1` 的清单要求 `digest 0.11`，即使根项目和 vendor 一同升级也不会去掉旧版本。
- 2026-11-28 Codex：用基线的 `qq::event::normalize`（`src/qq/event.rs:360`）和
  消息归档的 `MessageStore::append` / `load`（`src/storage/messages.rs:185`、`:350`）
  做临时回读测试。输入 OneBot 的 Unix 秒 `253402300800`，旧代码实际写出负载
  `"time":"+10000-01-01T00:00:00Z"`、外层 `"ts":"+10000-01-01T00:00:00+00:00"`，
  并原样读回；测试通过后恢复了源文件。这是合成样本，不表示用户归档里已有这样的行。
- 2026-11-28 Codex：独立程序用 `jiff 1.0.3`（默认特性加 `serde`）反序列化该旧时间，
  结果失败；`Timestamp::from_second(253402300800)` 也越界，上界秒为 `253402207200`。
  改字符串格式解决不了数值范围问题。第一部分要求旧归档仍可读，因此暂停；须先确认旧值的
  兼容边界与处理方式。应用源码和依赖未改，没有提交。
- 2026-11-28 Codex：同一个独立程序实测旧格式 `%Y%m%dT%H%M%S%.fZ`：整秒
  `20261128T133606Z` 早于 `20261128T133606.123Z`，字典序却相反。保持文件名逐字节
  不变并不会改变这个已有行为；会话列表实际按 `started_at` 排序（`src/session/mod.rs:249`）。
- 2026-11-28 负责人（修订 2）：OneBot 时间超出 jiff 范围，或比接收时刻晚超过一天时，
  记 debug 原值并改用接收时间；旧消息行的 `time` 或 `ts` 不能解析时沿原来的告警路径跳过该行，
  不扩展解析器。文件名格式逐字节保留，不承诺字典序，校正注释并说明实际排序键。
- 2026-11-28 负责人（修订 2）：保留 WebSocket 握手依赖的旧 RustCrypto 版本，继续升级 HKDF、
  SHA-2 和 rustix，报告并存版本；跳过离线 `cargo-deny`，由 CI 验收。留在 `codex/deps`，
  从第一部分继续。
- 2026-11-28 Codex：修订 2 对缺失 `time` 的基线描述与普通消息不符。`parse_message`
  （`src/qq/event.rs:360`）先把缺失值设为 `0`，有效 Unix 秒 `0` 不走 `Utc::now`；notice
  转 inbox 消息（同文件 `:490`）才用当前时刻。经真实 `normalize` 的两个事件路径验证：
  普通消息为 `1970-01-01T00:00:00Z`，notice 落在接收时刻的测试区间。普通消息的分区
  按消息的本地日期（`src/storage/messages.rs:208`），改用接收时间会改变这类消息的归档日期。
  修订同时要求原样兼容与“与缺失时完全相同”；未替负责人选择普通消息缺 `time` 时的含义，
  按停止规则暂停第一部分。临时测试已恢复，无源码或依赖改动，无提交。
- 2026-11-28 Codex：同次实测只篡改归档外层 `ts`、保留一个有效的负载时间和相邻行；基线
  `recent` / `rebuild_index` 均接受两行。`decode_message_at` 仅解析负载、没有读取 `ts`
  （`src/storage/messages/codec.rs:92`、`:146`）；修订要求的外层失败须在解码时显式判定，
  再走列表/重建的已有告警。消息列表按 SQL `ts`，分区和清理按本地 `day` / `month`；
  消息文件头的 `file_id` 用于 AAD，不参与这些排序。
- 2026-11-28 负责人（修订 3）：缺失或非整数的 OneBot `time` 也改用接收时刻；普通消息与通知
  共用规则，并为所有回退分支记录 debug 原值。补普通消息缺字段的测试，由负责人写归档日期变更的
  CHANGELOG。归档外层 `ts` 继续照旧写，不在读取时解析；修订 2 的跳过和告警只针对解不开的消息负载。
- 2026-11-28 Codex：先在旧依赖上跑 `test --locked --lib unusable_time -- --nocapture`，
  退出 101：四种不合用的 OneBot 秒值都没用接收时刻，旧索引读取还返回越界年那一行
  （`[1, 2, 3]`，应为 `[1, 3]`）。旧归档样本已取自真实写入输出，不用新格式伪造。
- 2026-11-28 Codex：jiff 的 `as_second` / `as_millisecond` 会把纪元前的零头向零截断；
  统一写入入口保留向下取整的 Unix 整数含义。固定精度打印分别保留 SQL / 信封的 `+00:00`
  和消息负载的 `Z`，以及 0/3/6/9 位小数。
- 2026-11-28 Codex：Part 1 的 `cargo test --locked --lib -- --nocapture` 退出 0，613 条通过，
  原样的旧消息信封回读后重写逐字节相同；两个批量读取路径确实分别记
  `cannot read message`、`cannot decode a message line; skipped`，坏行前后消息均可读。
  固定纽约时区验证 `at` 跨缺口到 03:00、`cron` 回拨只取较早一次；`every` 跨 DST 仍是 24 小时。
  归档只按本地月批量淘汰：回退 N×24 小时后取其本地月份，只清理严格更早的完整月份，
  不删当前月。超长的年龄下限落在可表示范围之前时，不会溢出或提前删除有效月。
- 2026-11-28 Codex：第一部分在 `5978888` 提交。该提交的格式检查、`clippy --locked --all-targets
  -- -D warnings`、OneBot 一天边界测试通过；`fn_len.py 100` 仅列原有 `build_agent`。
  `chrono` 的全词搜索无匹配；普通子串搜索留下 `synchronous` / `chronological`，与依赖无关。
- 2026-11-28 Codex：第二部分开始前核对 home 目录。在 Windows，锁定的 dirs 6.0.0
  `src/win.rs:5` 经 dirs-sys 0.5.0 `src/lib.rs:150–173` 读系统 `FOLDERID_Profile`，不跟随
  `USERPROFILE`。临时测试只覆盖子进程的 `USERPROFILE`、不设 `SBOT_HOME`；`dirs::home_dir()`
  忽略覆盖，`std::env::home_dir()` 使用覆盖，现有 `SbotPaths::discover`（`src/paths.rs:33`）
  仍选系统 profile 下的 `.sbot`，两个 `~` 展开分支（`:117`、`:119`）也走系统 profile。
  直接替换会让这些 Windows 环境选择不同的用户数据目录，和 brief 的等价前提不符。按规则在第二
  部分写码前停止，源码探针已逐字节恢复，清单和锁文件仍是第一部分提交；待负责人明确是否接受。
- 2026-11-28 Codex：核对第一部分锁文件全部 314 个 registry 包的清单，只有 `option-ext 0.2.0`
  标为 `MPL-2.0`。它仍在当前依赖树里；第二部分完成前不需要更新许可证注释。
- 2026-11-28 Codex：恢复临时 Windows 路径探针后，对 `5978888` 的代码跑完整 Windows
  `cargo test --locked --all-targets`，退出 0：按目标 614、0、6、0、7、4、2、0 条通过；
  合计 633 通过、0 失败、2 忽略。未运行未提交的第二、三部分，也未跑离线 `cargo-deny`。
- 2026-11-28 负责人（修订 4）：保留 `dirs` 及 `src/paths.rs` 原样，不升版本。上面的子进程探针证明，
  只改 `USERPROFILE` 且未设 `SBOT_HOME` 时，标准库会换目录，而 `dirs` 仍使用已注册的 Windows profile；
  无人值守进程升级时不能误用一套空的 `~/.sbot`。`dirs` 仍在维护，体积不足以成为改变解析方式的理由。
  第二部分只把文件锁移入标准库、磁盘可用空间改用 fs4；锁文件只检查移除 `fs2`、`winapi`。
- 2026-11-28 Codex：`fs4 1.1.0` 的 `src/lib.rs:212` 导出顶层 `available_space<P: AsRef<Path>>`
  （返回 `std::io::Result<u64>`），Unix 和 Windows 都不需要 `sync` 或其他特性。只更换两个磁盘查询符号，
  查询失败仍是未知、放行写入。锁文件新增 fs4，移除 fs2 和整个 winapi 分支，其他包版本不变；
  `dirs` 链上的 `option-ext` 仍是原来的 MPL-2.0 包。fs4 在 Unix 也依赖 rustix，第三部分更新的不再只是测试依赖。
- 2026-11-28 Codex：第二部分 Windows 全目标测试 635 通过、0 失败、2 忽略；两个新测试分别验证
  同一文件锁的冲突/PID 提示与释放，以及查到磁盘空间不足时拒绝写入。格式和 Clippy 通过，函数长度
  检查仍只列原有 `build_agent`。`src/paths.rs` 与基线无差异，`dirs` 清单及锁定版本不变。
- 2026-11-28 Codex：第二部分提交于 `1856e98`。第三部分同时更新主包的 hkdf / sha2 和 vendored
  `napcat-link` 的 sha2（该清单没有 hkdf）。包装器 `cargo update -p rustix` 退出 0，锁定
  HKDF 0.13.0 / SHA-2 0.11.2 / rustix 1.1.6。`Hkdf<H>` 别名仍以摘要类型为参数，
  因此 `Hkdf<Sha256>` 及 `new` / `expand` 调用不必改，也不更改 salt、info 或测试向量。
- 2026-11-28 Codex：第三部分锁定的两组依赖为 `digest` 0.10.7 / 0.11.3、`crypto-common`
  0.1.7 / 0.2.2、`block-buffer` 0.10.4 / 0.12.1。`cargo tree --locked --offline -i digest@0.10.7`
  显示旧族仅由 `tokio-tungstenite 0.26.2 → tungstenite 0.26.2 → sha1 0.10.7` 保留；不升 WebSocket 依赖。
- 2026-11-28 Codex：`storage::crypto::tests::data_sealed_by_an_older_build_still_opens` 单测通过，
  解开旧密文且拒绝错误的 AAD；`src/storage/crypto.rs` 无差异，没有编译错误或需要修改的测试向量。
  Linux 目标反向依赖树确认 fs4 和 tempfile 都指向 rustix 1.1.6；这是依赖解析检查，不是 Linux 实测。
  最终锁文件的 313 个 registry 包清单中，只有 `option-ext 0.2.0` 声明 MPL-2.0，许可证注释不变。
- 2026-11-28 Codex：第三部分 Windows `cargo fmt --all -- --check`、锁定的全目标 Clippy、
  全目标测试和函数长度检查均退出 0。各目标通过数 616、0、6、0、7、4、2、0，合计 635 通过、
  0 失败、2 忽略。未升级其他已有包，`chrono` 全词、`fs2` / `winapi` 锁文件检查均无匹配；
  按修订 2 不跑离线 `cargo-deny`，Linux/macOS 运行与 `deny` 留给 CI。
- 2026-11-28 Codex：第三部分提交于 `b24bfe3`。时间类型、持久化格式、文件命名与调度取舍已归入
  `.agents/memory/time-handling.md` 并登记索引。`storage-invariants.md` 无时间格式说明，未修改。
  保留本计划及各轮已验证的证据；此任务无剩余实现项。
