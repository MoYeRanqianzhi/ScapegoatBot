---
name: tool-surface
description: agent 的工具表由用户决定：没有 Memory / Download 工具；API 的前缀只是命名空间（本机动作用 native），宿主机可配置动作适配器；新增工具、改 action 命名或策略前先读
metadata:
  type: feedback
  scope: src/tools 的工具表、子代理工具表、system prompt 里的工具说明
  status: active
  last_verified: 2026-11-29
---

用户 2026-11-10 明确：**从未同意过 `Memory` 与 `Download` 这两个工具**，它们是 agent 私自
加进设计文档与代码的。

- **记忆文件由文件工具直接读写**：`/MEMORY.md`、`/USER.md`、`/memory/**` 用 `Read` /
  `Write` / `Edit`，没有专门的记忆工具。
- **下载是非必要功能，放进 `API`**（`native.*` 下的 action），不占一个顶层工具。
- 推论：顶层工具表只放 agent 时刻都要用的基本能力；其余功能做成 `API` 的 action（命名
  要体现完整归属，见 [[design-decisions]] 的“工具命名分层”）。**新增顶层工具必须先得到用户
  同意**，设计文档里写了不等于用户同意。

用户 2026-11-13 对 `API` 的 action 命名与扩展方向的要求：

- 本机动作的前缀要从 `local.*` 改成 **`native.*`**（用户更喜欢这个词）。
- **前缀只是命名空间，方便区分，不承载策略**（比如“`local.*` 只能碰 VFS”是 agent 自己的
  误读，用户纠正过）。
- `API` 要**可扩展**：用户能自己增加工具（action）；能接**任意即时通讯渠道**并映射成 `API`
  的 action；**NapCat 可以禁用**。目标是更高的自由度，而不是写死 QQ。

设计稿在 `.agents/plan/2026-11-17-channels-and-custom-actions.md`，**用户 2026-11-17 确认，五步
全做**：属性代替前缀 → 改名 → 适配器进程提供自定义动作 → NapCat 可禁用 → 渠道抽象。后续事项见
`.agents/TODO.md`。自定义 action / 渠道的开发与接入必须配 skill，见 [[docs-layout]]。

步骤 A 的属性、步骤 B 的改名和步骤 C 的动作适配器均已实现；本机动作用 `native.*`，不保留旧名（见 [[image-tools]]）。
`ActionSpec.executor` 决定分派、hold 与子代理的执行限制；
`ActionSpec.reach` 区分本机、外部读取与对外写入，用于渠道的读写范围与变更确认；`api.list` 的每项与
`api.help` 都公开这个字段。比如 `native.net.download` 是进程内置的 `ExternalRead`，不因访问网络而
被 hold 拦截；`api.list` 的 `namespace` 仍按名称分层过滤，只为找动作，不参与门禁。

- 宿主机在 `sbot.toml` 配置 `[[adapters]]` 来提供 `<适配器名>.<动作>`；它们通过 stdio JSON 行
  发现，和内置表一起进入 `api.list`、`api.help` 和普通调用。当前只提供动作，不提供入站事件或渠道。
- 宿主机用 `sbot status` 的 `agent.adapters` 查看健康；读取不等待、启动或重启适配器（`src/adapters/mod.rs:83`）。
- `[[adapters]]` 和 MCP 同信任级别：配置可启动宿主机进程，**agent 不能通过 `/config` 或
  `/config.toml` 新增或修改**，两个读视图均遮蔽 `env` 的值。让 agent 自己定义这种动作会给它
  打开命令执行和绕开 WebFetch 网络策略的路径。动作属性和 hold 的边界见 [[security-gate-semantics]]。

**Evidence:** 用户 2026-11-10 原话：“我从来没有同意有工具Memory和Download，这都是私自
加入的，记忆文件直接文件工具读写，下载这种非必要功能明显要放在API工具中”。用户 2026-11-13：
“我感觉这个本地工具，当前叫local，是local.xxx.xxx，但是我更倾向用native这个单词”；“之前对
命名空间理解有误，这只是命名空间方便区分，并没有什么只能碰VFS什么的强制约定。还需要考虑API
的可扩展性，用户可自行增加工具。对更多即时通讯的支持性，用户可自定义任意渠道并映射为API工具，
也可以选择禁用napcat，更高自由度”。

`src/actions.rs:122` 定义这两个属性，`src/tools/api.rs:314` 从注册表分派；`src/actions.rs:951`
的等价测试逐项核对旧规则，随 `4d2a7b3` 的全量验证通过。适配器发现与进程状态见
`src/adapters/mod.rs`，`src/tools/views/config.rs` 的写白名单与 `src/tools/views/config/redact.rs`
的两个读路径共守宿主机信任边界；`tests/adapters.rs` 与 `adapter_config_writes_are_read_only`、
`adapter_env_is_redacted_and_restored_separately_from_mcp` 覆盖（`0f0a1e2`、`9074a80`，2026-11-29 Windows）。

**Recheck when:** 顶层工具表、配置写入入口、记忆文件的写入方式、动作的命名、注册或门禁属性改变。

**Why:** 工具表越大，每个请求的 schema 越长，模型选错工具的机会越多；专门的记忆工具把
“写一个文件”包成了一套参数与预算规则，用户不要这层包装。

**How to apply:** 评估新能力时先问“能不能是 `API` 的一个 action”；不能时把理由讲给用户，
等同意再加。给动作明确声明执行者和影响范围，不从前缀推断权限。`.agents/plan/2026-10-28-rebuild-design.md`
里关于 `Memory` / `Download` 工具的段落是被否决的旧设计，不要照着恢复。
