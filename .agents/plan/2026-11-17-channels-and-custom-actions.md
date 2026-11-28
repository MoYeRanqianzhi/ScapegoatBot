# 命名、自定义 action 与任意渠道：设计稿

> 状态：**用户 2026-11-17 确认，A – E 全做**（AskUserQuestion 的回答是“按设计稿全做”：采纳
> 文末六条建议，但第 1 条的范围改为连 E 一起做，不等第二个渠道）。进度记在
> [`../TODO.md`](../TODO.md) 的“进行中”。写于 2026-11-17。
>
> 用户同一天追加的要求：**自定义 action / 渠道的开发与接入都要有 skill**。设想中的使用方式是
> 用户让一个 agent 登录服务器替他部署 sbot、替他写适配器，几乎没有人手工做；所以每一步落地
> 时都要同步写进 `skills/`（步骤 C 另加一个讲适配器协议、怎么写、怎么配、怎么排错的 skill，
> 带一个能直接改的示例），写完用不带上下文的子代理按 skill 实际做一遍来验证。
> 需求原话与方向记在 [`memory/tool-surface.md`](../memory/tool-surface.md)；TODO 里的条目是
> “命名与可扩展性”。文末“要用户定的事”逐条给了建议，用户可以只回编号。

## 用户要什么

2026-11-13 的三句话：

1. 本机动作的前缀 `local.*` 改成 `native.*`。
2. 前缀**只是命名空间**，方便区分，不承载任何强制约定。
3. `API` 要可扩展：用户能自己加 action；能接任意即时通讯渠道并映射成 `API` 的 action；
   NapCat 可以禁用。

## 现状（2026-11-17 对照代码）

**策略挂在前缀上的地方**——第 2 句话要求它们全部挪走：

| 位置 | 现在怎么判断 | 实际想表达的 |
|------|--------------|--------------|
| `src/actions.rs` `ActionSpec::hold_allowed` | `namespace() != "napcat"` | hold 期间拒绝对外渠道的动作 |
| `src/actions.rs` 注册表生成处 | `starts_with("napcat.get_")` → 只读查询；`starts_with("napcat.upload_")` → 要 owner intent | 这个动作是读还是写、要不要 owner intent |
| `src/security/action_gate.rs`、`src/tools/api/outbound.rs` | `namespace() != "napcat"` 就跳过 | 门禁与发送前改写只管对外渠道的动作 |
| `src/tools/api/policy.rs` | `strip_prefix("napcat.")` 得到发给 NapCat 的动作名 | 这个动作在渠道那一侧叫什么 |
| `src/tools/api.rs` 的分派 | `match spec.namespace()`、`in_namespace("local.media")` / `("local.net")` | 谁来执行这个动作 |
| `src/tools/api.rs` 子代理限制 | `"napcat" if self.local_only`、`"agent" if ctx.subagent.is_some()` | 子代理不能碰对外渠道，也不能动主代理的状态 |

`ActionSpec` 已经有一半是属性：`category`、`requires_owner_intent`、`scope_field`、
`target_field`、`destructive`。缺的是“谁执行”和“碰不碰外部”。

`src/tools/api.rs` 分派处的注释还写着“本地工具只读写 VFS”——这正是用户纠正过的误读
（`local.net.download` 就要联网），这次一起改掉。

**写死 QQ / NapCat 的地方**——第 3 句话涉及的范围：

- 会话标识 `ChatId::{Group(u64), Private(u64)}`（24 个源文件在用）；文本形式 `group:<群号>` /
  `private:<QQ 号>` 出现在 `receive_scopes` / `send_scopes`、monitor 的 `event.chat`、
  `/messages/groups/<群号>/…` 这样的 VFS 路径、消息索引的主键 `(chat, message_id)` 里。
- 身份：`owner_qq` / `master_qq` 是 `u64`，启动时用登录账号推出来（`resolve_principals`）。
- 入站：`QqEvent`、`qq::normalize`、发送账本（认领 `message_sent` 回声）、消息段格式。
- 出站：`NapcatGateway` 只有一个方法 `call(action, params)`，本身已经是一层很薄的抽象。
- 启动：要等 NapCat 连上并登录才建 agent（`agent.state = waiting_for_napcat`，这期间
  `sbot chat` 返回 `not_ready`）。
- 配置：`[napcat].url`；monitor 的 `source = { qq = true }`。

## 设计

### 1. 属性代替前缀（不改变任何行为）

给 `ActionSpec` 补两个字段，把上表的判断全部换成读属性：

```rust
/// 谁来执行。名字不参与判断：名字只是名字。
enum Executor {
    /// 交给一个渠道；`wire` 是它在渠道那一侧的动作名。
    Channel { channel: &'static str, wire: &'static str },
    /// 本进程内置的实现（图片处理、下载、api.help、agent.resume …）。
    Builtin(Builtin),
    /// 用户接进来的外部进程（见第 3 节）。
    Adapter { adapter: String, wire: String },
}

/// 这个动作会不会离开本机、让别人看见。
enum Reach {
    /// 只读本机或 agent 自己的状态。
    Internal,
    /// 从外部读（查消息、查群成员、下载）。
    ExternalRead,
    /// 对外产生后果（发消息、群管理、上传、改资料）。
    ExternalWrite,
}
```

由属性推出策略，规则写在一处（`policy.rs`）：

- hold 拒绝：`Executor::Channel` 的全部动作（与现在“只拒绝 `napcat.*`”完全等价）。
- 门禁、发送规则、发送前改写：`Executor::Channel`。
- 子代理：`Reach::Internal` 与本机的 `ExternalRead` 可用；`Executor::Channel` 按
  `allow_send` 决定；动主代理状态的内置动作单独一个标记，子代理恒不可用。
- `api.list` / `api.help` 把 `reach`、`destructive`、`requires_owner_intent` 直接给 agent 看
  （顺带解决 TODO 里“`api.help` 不暴露 destructive”那一条）。

这一步是纯重构：现有测试一个都不该改，另加一条测试断言“注册表里每个动作的属性与改之前按
前缀推出来的结果一致”，证明等价之后再删掉旧的前缀判断。

### 2. 改名：`local.*` → `native.*`

属性化之后改名只是改字符串：注册表、system prompt、工具描述、skill、测试、CHANGELOG 的
破坏性变更。agent 自己写在 VFS 里的技能与笔记如果提到 `local.*`，改名后会调用失败——未知
动作的报错里列出 `native.*` 下的名字即可，不保留别名。

### 3. 用户自己加 action：适配器进程

一种机制同时满足“自定义 action”与“自定义渠道”：**适配器**——用户配置的一个外部进程，
用 stdio 上的 JSON 行与 sbot 说话（和 MCP 服务器同一种部署方式，所以用户已经会配）。

```toml
[[adapters]]
name = "home"                 # 也是它的命名空间：动作叫 home.<动作名>
command = "python"
args = ["/opt/sbot-adapters/home.py"]
env = { }
```

协议只有三种消息：

- `describe` → 适配器返回它提供的动作：名字、摘要、参数 schema，以及**它声明的属性**
  （`reach`、`destructive`、`requires_owner_intent`、作用域字段）。
- `call { action, params }` → 结果或错误。
- `event { … }`（可选，适配器主动发）→ 入站事件。只提供动作的适配器不发它。

安全上的两条：

- 适配器声明的属性**只能被配置收紧，不能被放宽**；没声明的按最严处理
  （`ExternalWrite`、要 owner intent）。写得马虎的适配器不会因此多出权限。
- 适配器由主人在宿主机上配置，和 MCP 服务器是同一个信任级别。**agent 自己不能加适配器**：
  `[[adapters]]` 不进 `/config` 的可写白名单。理由：没有 Bash 是这个 agent 的安全前提之一，
  让它自己定义“执行某个命令 / 请求某个地址”的动作，等于绕过 WebFetch 的网络策略开一条
  外传通道。

不做的：声明式的“HTTP 动作”（URL 模板 + 参数映射）。它看起来省事，但模板、鉴权、重试、
返回值裁剪会长成另一套小语言；一个二十行的适配器脚本能做同样的事。

### 4. 渠道 = 会发事件、有身份的适配器

```rust
trait Channel: Send + Sync {
    /// 命名空间，也是会话标识里的渠道名。
    fn name(&self) -> &str;
    /// 连接并取得登录身份；失败由调用方重试。
    async fn identity(&self) -> Result<Identity>;
    /// 它提供的动作（带属性）。
    fn actions(&self) -> Vec<ActionSpec>;
    async fn call(&self, wire: &str, params: Value) -> Result<Value>;
    /// 归一化之后的入站事件。
    fn events(&self) -> EventStream;
}
```

NapCat 是内置的一个 `Channel` 实现（现在的 `src/qq/` 整体搬到它后面：归一化、消息段格式、
发送账本都是它的内部细节）。外部渠道是“声明了 `channel = true` 的适配器”，由一个通用的
`AdapterChannel` 包起来。

会话标识要带上渠道：

- 内部表示改成 `ChatId { channel, kind, id: String }`。
- 文本形式：NapCat 的保持 `group:<群号>` / `private:<QQ 号>` 不变（现有配置、monitor、
  VFS 路径、消息索引都不用迁移）；其它渠道写 `<渠道名>/group:<id>`、`<渠道名>/private:<id>`。
- 主人身份按渠道配置：每个渠道各有自己的 owner / master 账号；owner intent、主人保护、
  `wake-on-owner` 都按“这条消息所在渠道的 owner”判断。

这一步改动面最大（`ChatId` 从 `Copy` 的两个整数变成带字符串的结构，24 个文件），也是唯一
需要认真做数据兼容的一步。

### 4a. 渠道抽象的细节设计（步骤 E，2026-11-29 补，动手前必须先读）

E 是唯一要改数据模型的一步。目标是**接一个非 QQ 渠道时不用碰任何存量数据**：现有部署升级后
磁盘上的东西一个字节都不用迁，所有 QQ 的写法照旧。

**会话标识。**

```rust
/// 会话标识：哪个渠道、群还是私聊、渠道里的 id。
pub struct ChatId {
    pub channel: ChannelName,   // 小写字母数字下划线，最多 32 个字符；NapCat 是 "qq"
    pub kind: ChatKind,         // Group | Private
    pub id: String,             // 渠道里的 id，原样保存；QQ 是十进制数字
}
```

- 不再是 `Copy`：164 处 `ChatId::Group/Private` 与 25 个文件要改。`ChannelName` 用一个小的
  `Arc<str>` 包装（或 interned `&'static str`），克隆便宜。
- **文本形式**：QQ 的 `group:<n>` / `private:<n>` 不变；其它渠道 `<channel>/group:<id>`、
  `<channel>/private:<id>`。`parse` 认这两种写法：没有 `/` 的就是 QQ。`<id>` 不允许含空白、`/`、
  `:`（渠道自己的 id 里有这些字符时由适配器转义；协议里写明）。
- **serde 形式**（归档负载里的 `chat` 字段）：QQ 仍写成 `{"kind":"group","id":42}`（数字 id，
  不带 `channel`）；其它渠道写 `{"channel":"x","kind":"group","id":"abc"}`。读取时没有 `channel`
  的就是 QQ，`id` 接受数字或字符串。这样旧归档原样可读，QQ 的新行与旧行逐字节相同。
- **存储**：`messages.chat` 列存的就是文本形式（QQ 照旧）。消息文件路径：QQ 照旧
  `messages/groups/<gid>/…`；其它渠道 `messages/<channel>/groups/<id>/…`（文件头多一个
  `channel` 字段，QQ 的文件头不写）。VFS 的 `/messages/...` 视图同样分出 `/messages/<channel>/`。
  不需要数据库迁移（列类型不变）；如果实现中发现要迁移，迁移只追加、并且写明。
- `receive_scopes` / `send_scopes` / monitor 的 `event.chat` 匹配的都是文本形式，QQ 的配置不用改；
  `*` 仍然匹配所有渠道。

**身份。** `owner_qq` / `master_qq` 只属于 QQ 渠道，配置键不改名（`[agent].owner_qq` 等）。
其它渠道在 `[[adapters]]` 里写自己的主人：

```toml
[[adapters]]
name = "tg"
channel = true
owner = "123456789"      # 渠道里的用户 id；不写 = 这个渠道里没有主人（没有 owner intent）
notify = "123456789"     # 可选：给主人发通知用的私聊对象；不写 = 这个渠道不发通知
```

owner intent、主人保护、`wake-on-owner` 都按“这条消息所在渠道的主人”判断：`TurnEvidence`
带上渠道；`Sender` 的 `qq: Option<u64>` 改成 `id: Option<String>`（QQ 的 serde 形式照旧写
`qq` 数字，读取兼容）。`master_qq` 的通知（hold、可疑内容上报）仍只走 QQ；没有 QQ 时走第一个
配了 `notify` 的渠道，都没有就只写日志。

**渠道适配器的协议**（在步骤 C 的 v1 协议上加，协议版本 2）：

- `describe` 的结果多 `"channel": {"name": "...", "self_id": "...", "segments": ["text","image",...]}`；
  只有配置里 `channel = true` 的适配器才会被当作渠道（describe 里声明了但配置没开的，告警后忽略）。
- 适配器主动发 `{"method":"event","params":{...}}`（没有 `id`）。`params` 是归一化后的消息：
  `{"kind":"message","chat":{"kind":"group","id":"abc"},"message_id":"...","sender":{"id":"...","name":"..."},"time":1764400000,"segments":[...]}`。
  `message_id` 是字符串；存储层的 `message_id INTEGER` 只给 QQ 用，其它渠道的消息 id 存在一列
  新的文本列里——**这是 E 唯一可能需要的迁移**，实现前先确认（也可以对外部 id 做稳定的 63 位哈希
  放进现有整数列，代价是 `get_msg` 一类按 id 反查要多一张映射表；两个方案实现时二选一并记录）。
- 发消息仍是普通 action（`<adapter>.send` 之类，由适配器自己 describe），`Executor::Adapter`
  的渠道动作在策略上等同 `Executor::Channel`：hold 拒绝、发送范围、门禁、BeforeSend 改写都适用
  （`blocked_in_hold` 对渠道适配器无意义，恒为拒绝）。
- 时间戳按 NapCat 事件时间的同一套规则校验（缺失、越界、超前一天以上 → 收到的时刻；见
  [`memory/time-handling.md`](../memory/time-handling.md)）。
- `segments` 用和 QQ 相同的类型名（`text`、`image`、`at`、`reply`、`file`…）；渠道不支持的类型
  在 describe 的 `segments` 里不列，发送前按它检查。

**不做的**：多个 QQ 账号（NapCat 仍只有一个）；渠道之间转发消息的特殊支持（按普通动作处理，
受 owner intent 约束）；已读标记在非 QQ 渠道上的对应物（适配器可以自己提供 action）。

**分步**（E 太大，拆成三个可单独合并的提交）：

1. E1 `ChatId` / `Sender` 换成带渠道的结构，只有 QQ 一个渠道。纯重构：存储、配置、VFS 路径、
   提示词全部不变；用旧归档样本与旧配置做的测试证明这一点。
2. E2 身份按渠道：`TurnEvidence` 带渠道，owner/notify 从 `[[adapters]]` 读取；QQ 行为不变。
3. E3 渠道适配器：协议 v2、事件进队列、存储路径、`api.list` 里渠道动作的属性；示例渠道适配器
   （放在 `skills/sbot-adapters/references/` 下，和动作适配器的示例一样随 `sbot docs` 发布，
   用 stdin 模拟收消息）与集成测试；skill。

每一步的验证：全部现有测试不改而通过；E1 另加“旧归档 / 旧配置逐字节不变”的测试；E3 用示例
适配器跑一个完整回合（收到消息 → 回合 → 调用它的发送动作）。

### 5. NapCat 可以禁用

`[napcat].enabled = false`（默认 `true`）。没有任何渠道时：

- 不等登录，直接建 agent；`agent.state` 不再有 `waiting_for_napcat`。
- 可用的入口是控制通道（`sbot chat`）与 monitor 的 `timer` / `stream` / `internal` 源。
- `stand_in` / `companion` 两种身份都以“有一个账号”为前提：没有渠道时用一段中性的身份
  （“你是主人的助手，目前没有接入任何聊天渠道”），`owner_qq` / `master` 不参与校验。
- 渠道动作不出现在 `api.list` 里；system prompt 里讲 QQ 发送的那几段要变成渠道提供的片段，
  而不是写死在静态前缀里——否则禁用 NapCat 之后提示词还在教它发 QQ 消息。

有多个渠道时，`agent.state` 只看“必需的渠道”是否就绪；每个渠道各自的连接状态放进
`sbot status`。

## 分步与每步的边界

| 步 | 内容 | 破坏性 | 依赖 |
|----|------|--------|------|
| A | 属性代替前缀（第 1 节） | 无 | — |
| B | `local.*` → `native.*`（第 2 节） | 有：动作名 | A |
| C | 适配器提供动作（第 3 节，不含事件） | 无（新增配置） | A |
| D | NapCat 可禁用（第 5 节） | 无（默认不变） | A |
| E | 渠道抽象、带渠道的会话标识、适配器渠道（第 4 节） | 有：内部数据模型；对外保持 QQ 的写法 | A、C、D |

A – D 各自都能独立发版、独立验证。E 值得单独再写一份设计（事件字段、消息段在不同渠道间
怎么表示、媒体、撤回这类不是每个渠道都有的能力怎么声明），等 A – D 落地、并且有一个真的要接
的第二渠道时再做——没有具体的第二个渠道，抽象多半会抽错。

## 要用户定的事

1. **范围与顺序**。建议按上表 A → B → C → D 做，E 等有具体要接的渠道时再设计。
   另一种选择是现在就把 E 一起做完（一次性的大改动，约等于重写 `src/qq/` 与存储的会话键）。
2. **自定义 action 的机制**。建议：适配器进程（第 3 节）。备选：声明式 HTTP 动作；或者把
   MCP 服务器的工具映射进 `API` 的命名空间（现在它们在单独的 `MCP` 工具里）。
3. **agent 能不能自己加 action**。建议：不能，只有主人在宿主机上能配（理由见第 3 节）。
4. **改名要不要保留旧名**。建议：不保留，`local.*` 直接失效，报错里给出新名字。项目还在
   alpha，别名会一直留在提示词与测试里。
5. **hold 对自定义动作的范围**。现在的决定是“hold 只拒绝 QQ 动作”。建议推广为：渠道的动作
   （内置的与适配器渠道的）一律拒绝；只提供动作、不是渠道的适配器不受 hold 影响（与 MCP、
   Web 现在的待遇一致），除非它在配置里标了 `blocked_in_hold = true`。
6. **非 QQ 渠道的会话写法**。建议：`<渠道名>/group:<id>`，QQ 保持现在的短写法。只有做 E 时
   才需要定。

## 验证方式（做的时候）

- A：新增“属性与旧前缀规则等价”的测试；全部现有测试不改而通过。
- B：`tests/source_hygiene.rs` 加一条——源码、提示词、skill 里不再出现 `local.` 开头的动作名。
- C：仓库里放一个示例适配器（现在是 `skills/sbot-adapters/references/adapter_echo.py`），集成测试起它、`describe`、`call`，并断言
  没声明属性的动作按最严处理、配置放宽属性会被拒绝。
- D：集成测试在 `[napcat].enabled = false` 下启动，`sbot chat` 能跑完一个回合，`api.list`
  里没有渠道动作，静态提示词里没有 QQ 发送的段落。

## 进度与决定

- 2026-11-29 Codex：从 `main` 的 `565b3d8` 建 `codex/action-attributes`。预检 A 的第 6 步时，
  原样 `rg` 还命中 `src/config/sections/monitor.rs:347` 与 `src/swarm/mod.rs:665` 的 `strip_prefix("agent:")`。
  前者校验 monitor 的投递地址，后者按标签查找子代理实例，均不读取 action 名。保持此次纯重构范围就会保留两行，
  与第 6 步“只剩注册表构建、列表过滤和等价测试”的验收条件不符。等负责人确认能否将这两处列为已知非 action 命中；
  尚未改源码或运行等价测试。`tests/napcat_api.rs:433` 仍用 `ActionSpec::namespace()` 枚举 NapCat 动作，
  按不改既有测试与“无人使用才删”的条件，应保留该方法，不能据 `src` 的搜索结果单独判断。
- 2026-11-29 负责人（修订 2）：保留第 6 步原样搜索。两个 `agent:` 投递地址解析列为非 action 命中，
  不改 monitor 与子代理的投递路径。继续步骤 A，先给注册表加属性并跑等价测试，再切换各处策略。
- 2026-11-29 Codex：注册表已声明 `Executor` 与 `Reach`。在旧 hold、分派、wire 派生和文件表规则仍原样时，
  `test --locked --lib actions::tests::attributes_agree_with_the_old_prefix_rules -- --exact` 退出 0，1 通过。
  等价测试遍历全表，核对 hold、分派、wire、Reach 和五条文件元数据；此时只有 `src/actions.rs` 和本计划有差异。
- 2026-11-29 Codex：执行属性取代前缀分派、hold、子代理权限与 `[gate]` 的渠道判断；OneBot 动作名直接取
  `Channel.wire`。五条文件动作的门禁元数据改为逐项声明。渠道的读取范围用 `ExternalRead`，发送范围与门禁的
  变更判定用 `ExternalWrite`；等价测试已逐项核对这和旧查询类别 / `is_outbound()` 一致，策略链顺序不变。
  `api.list` 仍用 `in_namespace` 做用户请求的过滤；保留集成测试所用的 `namespace()`，不再用于生产策略。
- 2026-11-29 Codex：`api.list` 和 `api.help` 只新增 `reach` 字段，三个值是 `internal`、`external_read`、
  `external_write`。`api_list_and_help_report_reach` 同时测渠道读、渠道写、主代理状态和进程内置下载；
  加字段前该测试退出 101，`api.help` 的 `napcat.send_group_msg` 返回 `Null` 而非 `"external_write"`。
- 2026-11-29 Codex：原样前缀核查退出 0，共六处：NapCat 构表一处、等价测试三处、修订 2 批准的两个
  `agent:` 地址解析。`api.list` 的过滤传变量给 `in_namespace`，原命令限定字符串字面量，因此另查
  `rg -n '\.in_namespace\(' src` 核对。`git diff --exit-code 565b3d8 -- src/config/sections/monitor.rs
  src/swarm/mod.rs tests` 退出 0；两个地址解析及 `tests/` 未改。
- 2026-11-29 Codex：A 的代码提交 `4d2a7b3`。动作名、可达错误和原有测试断言不变；`reach` 定向测试通过。
  Windows 上 `cargo fmt --all -- --check`、`clippy --locked --all-targets -- -D warnings` 退出 0，
  `test --locked --all-targets` 通过 637、失败 0、忽略 2（在线提供商测试），函数长度检查仍只列出
  原有 `build_agent`。`local.*` 改名与其余扩展步骤未做，技能说明交由负责人同步。
- 2026-11-29 Codex：B 从 `main` 的 `b981d42` 建 `codex/native-namespace`。注册表的五个图片动作和一个下载动作改用
  `native.*`；分派及属性不变。A 的等价测试与发现测试相应更换命名空间样例。对照基线检查，主提示词仅三行名称变化，
  `API` 已准确说明自执行和公网下载，描述中只替换四处名称或名称示例；`local_only` 与提供商名字不改。
- 2026-11-29 Codex：只有旧前缀替换后确有注册的名称才返回专门的拒绝提示，不作别名；不存在的旧名仍走普通候选逻辑。
  加提示前 `test --locked --lib tools::api::tests::legacy_` 退出 101：图片和下载得到普通候选而不是指定提示（2 失败），
  不存在的旧名不变（1 通过）。卫生测试按相对路径与行内语句仅豁免这两条真实旧名测试输入；运行时只匹配旧前缀，
  不包含被扫描的完整旧动作名。技能仍由负责人修改，卫生测试不能跳过技能。
- 2026-11-29 Codex：加拒绝提示后，三个定向测试通过。单独运行
  `test --locked --test source_hygiene no_local_action_names_remain -- --exact` 退出 101，报告 12 条技能里的旧名，
  `src/` 和 `assets/` 无未豁免命中；`skills/` 与基线相同，保留该测试对技能的检查。
- 2026-11-29 Codex：B 的代码提交 `70ea7bc`。Windows 的格式、Clippy 与函数长度检查通过；全量测试退出 101，
  640 通过、2 个在线测试忽略，唯一失败是 `no_local_action_names_remain`，12 条与单跑相同、均在 `skills/`。
  全量遇到失败时未运行最后的 `mock_onebot` 示例，单跑该目标退出 0。技能、README 与变更日志留给负责人；
  需同步文字的位置已列出，不放宽卫生测试。
- 2026-11-29 Codex：C 从干净的 `main`（`919db66`）建 `codex/adapters`。核对 `src/tools/views/config.rs:264` 的
  节与键白名单以及整文件只读键比较，已有机制覆盖新增表数组，无需给适配器另开写入口。
  `src/tools/views/config/redact.rs` 原先只遮蔽 MCP；适配器 `env` 同样可放凭据，两个读视图及整文件
  写回的占位符恢复都必须覆盖它，且不能把 MCP 和适配器两组占位符串起来恢复。
- 2026-11-29 Codex：`src/actions.rs` 保留 `specs()` 与原有内置条目，`ActionSpec` 的文本类型默认仍是
  `&'static str`，动态表使用自有 `String`。统一转换成借用视图做列表与帮助；适配器用 `adapter` 分类，
  按现有的命名空间、分类、查询与分页规则排序和筛选。没有把所有内置项改成自有字符串，也不把发现结果
  泄漏成 `'static`（重启会替换描述）；适配器与渠道的分派和策略不混用。
- 2026-11-29 Codex：`src/mcp/mod.rs:433` 的响应读行器保留换行、允许 EOF 结束的末行并按 lossy UTF-8
  转字符串。共享其有界字节读入部分，MCP 保留原转换和限额；适配器单独要求有效 UTF-8 与换行，按帧计
  1 MiB。stderr 沿用同样的逐行 debug 转发与失败尾部日志，诊断输出不进入 agent 可读的失败详情。
- 2026-11-29 Codex：主代理和无发送权限副本共享同一适配器实例。每个进程的锁内串行做发现/策略/调用，
  重启后用新的属性和参数表校验，不能先用旧表授权。如果已知子进程退出，下一次调用直接重开；如果
  已发出请求才发现退出、协议中断或超时，不重发这一请求。调用取消也丢掉未完成的进程流；重启失败
  则只留错误。禁用项不启动、不列出；失效而待重启的项列为 failed，不把旧描述当就绪项公开。
- 2026-11-29 Codex：先在旧实现上跑 `test --locked --lib adapter_`（`task-06-red.log`，退出 101）：
  `adapters` 被 schema 判为未知字段、原文视图暴露适配器 env 测试值；写保护测试已通过，说明白名单原已
  阻止整节、键、整文件新增和修改，继续保留，不用依赖解析遇到未知字段来挡住写入。
- 2026-11-29 Codex：配置、协议与策略接通。`src/adapters/protocol.rs` 逐项取更严属性；保留发现到的
  原始属性供重启比较，即使被覆盖吸收也能识别声明改变。正常的适配器 `error.message` 不拆进程；出错的是
  传输/帧则报出适配器名，丢掉旧流。重启用 `describe` 刷新；任何拒绝都不发送 `call`。
  `task-06-targeted-lib.log` 的 8 条定向测试通过，含 10/30 秒暂停时钟及两种配置视图的验证。
  `examples/adapter_echo.py` 单独 stdin/stdout 试送 3 条请求，原样返回 id 1/2/3。
- 2026-11-29 Codex：`task-06-integration.log` 两个 Python 真进程测试通过（Windows `python` 在 PATH）。
  同一进程收到的原始请求序列证明拒绝不下发调用、应用错误不重启、进程退出后只重新发现一次；改程序后的
  新属性在第一次调用就生效，重启协议不匹配成为终止状态。Clippy 首轮指出 Windows 的就绪态装内联进程
  句柄至少 448 B，待重启态仅 32 B；只 box 就绪时的进程、保留描述的独立所有权，不关闭该 lint。
- 2026-11-29 Codex：暂存审查发现 stderr 函数迁移会改变 tracing 默认 target；在共享代码保留 MCP 的
  `scapegoat_bot::mcp`，使原 `RUST_LOG` 过滤规则继续有效。适配器的 stderr 用 `scapegoat_bot::adapters`。
- 2026-11-29 Codex：C 实现 `0f0a1e2`，示例与真进程测试 `9074a80`。最终 Windows 格式、Clippy 和长度检查
  通过（只报原 `build_agent`）；`test --locked --all-targets` 退出 0，共 651 通过、0 失败、2 个真实端点
  测试维持忽略，含 C 的 2 个集成测试与 3 个 hygiene 测试。调用中崩溃的测试同时证明出错的调用不会重放。
  用户文档与新 skill 交给负责人；协议、日志、错误与配置键列在回执。未部署、未推送。
- 2026-11-29 Codex：从干净的 `main`（`b2d092b`）建 `codex/adapter-restart`。
  旧 `src/adapters/mod.rs:103` 的快照不处理待重启，导致只能看见失败、发现不到可调用的动作；
  `:130` 又在等待启动前写入终止错误，取消等待就失去重试机会。把快照与调用的状态推进放在同一把锁下，
  等 `Process::launch` 返回才改写状态；保留原错误，用于快照中不可达状态的诊断，不混进对外错误或日志。
  真进程退出的发现测试用 `describe` 记录确定重启，不用固定休眠猜进程退出时间。取消测试先让已发出的
  调用崩溃以确定待重启，再暂停应答、等到收到 `describe` 才丢弃等待；这样也能单独检验旧调用路径的取消错误。
- 2026-11-29 Codex：只修改测试、生产代码仍为 `b2d092b` 时，`test --locked --test adapters -- --nocapture`
  退出 101（`task-08-red.log`，1 通过、4 失败）：退出后的列表没有新的 `describe`，帮助返回退出错误；
  无效版本还没握手就列出旧调用错误；握手中取消的测试则读到 `restart was cancelled` 终止错误。
  原调用不重放的用例通过；属性收紧的用例已走完拒绝检查才在列表断言处失败。
- 2026-11-29 Codex：`bfcdf45` 让 `api.list` / `api.help` 与直接调用用同一个锁内重启流程。
  `src/adapters/mod.rs:109` 的快照只有就绪的新描述或终止错误，不再把待重启项直接列为 failed（取代上文 C 初版）。
  列表按适配器逐个等待，需重启的每项可能等满 10 秒的 `describe` 超时。取消握手只丢弃半启动的进程，
  不清除待重启原因；启动或发现返回错误才结束自动重试。已下发的请求仍不重放，新描述仍在锁内用于授权。
  Windows 真进程集成测试 5 通过；全量 `test --locked --all-targets` 退出 0，654 通过、0 失败、2 个在线测试忽略。
  格式、Clippy 和长度检查通过（长度只报原 `build_agent`）。工具表与安全闸记忆对照代码无过时内容。
- 2026-11-29 Codex：从干净的 `main`（`099a2fd`）建 `codex/adapter-status`。`src/app/assembly/tools.rs:112`
  已为主代理和子代理的 API 建共享进程表；状态沿 `ToolSet` → `AgentRuntime` 取同一 `Arc`，不再启一组进程。
  `src/app/mod.rs:474` 已在同一次阶段读锁中取得运行态，非运行态可沿用 `Option` 输出 `null`。宿主机状态不能用
  会等锁或重启的动作快照；只尝试取锁并确认子进程是否已退出。仓库没有现成的 `status_payload` 形状测试，
  用真进程直接核对适配器部分；沿用请求记录及应答标记，在确认调用已入管道后读取 busy，不猜调用耗时。
  先保留 `qq` 给步骤 E 的 NapCat 渠道，避免以后使已发布的配置失效。
- 2026-11-29 Codex：仅改测试（生产代码仍为 `099a2fd`）时，配置定向测试对 `qq` 取到 `Ok(())` 而失败，
  列表重启用例在启动与重启后的 `adapter ready` 数量实测 `(0, 0)`（预期 `(1, 2)`）。两条命令均退出 101，
  见 `task-09-red-config.log`、`task-09-red-log.log`。
- 2026-11-29 Codex：旧状态没有查询适配器的方法；为运行四个新状态断言，仅临时接入返回 `null` 的签名，模拟
  旧 JSON 缺少该字段。`test --locked --test adapters -- --nocapture` 退出 101，3 通过、5 失败
  （`task-09-red-status.log`）；四个状态均因取不到对应项而失败，busy 用例中的调用放行后照常返回，
  另一处是预期的日志断言失败。临时签名的空实现不提交。
- 2026-11-29 Codex：`77cb86e` 交付宿主机健康检查。`src/app/mod.rs:510` 的 `agent.adapters` 在 agent 未运行时
  为 `null`，运行时为启用项的有序数组。`src/adapters/mod.rs:83` 用 `try_lock`，占用即报 `busy`；已退出报
  `restart_pending`，保留原退出原因但不发出 `describe`。终止失败带原错误，就绪项带动作数。启动和成功重启
  均以 `info` 记录 `adapter ready`（`adapter`、`actions`），保留描述改变的日志。配置现在拒绝 `qq`。
  Windows 定向测试 8 通过，含收到调用后暂停应答时的忙态；全量 657 通过、0 失败、2 个在线测试忽略，
  格式、Clippy、长度检查通过（只报原 `build_agent`）。`skills/` 的字段表与日志校验交给负责人。
- 2026-11-29 Codex：从干净的 `main`（`904d370`）建 `codex/chat-wait`，预检时发现等待应答的停止原因有冲突。
  `src/agent/loop.rs:444` 只在有工具调用时报告 `MaxTokens`；纯文本截断走 `Idle`，在同文件第 415 行变成
  `EndTurn`。直接回传 `LoopOutcome.stop_reason` 会漏掉任务要求的提前结束提示；全局改原因又会改变
  `src/app/mod.rs:736` 的原有日志字段与 `src/agent/runner.rs:936` 的子代理补跑条件。等待确认 CLI
  应沿用循环报告的值，还是另取最后一条助手消息的停止原因（内部超限等仍用循环的原因）。未改源码、未跑验收。
- 2026-11-29 Codex：按修订 1，保留循环原有原因与日志，结束时只从本次新增历史找最后一条通过输出闸的
  助手消息；`src/transcript.rs:114` 已有不带分隔符的纯文本拼接。控制回合等待应答时，仅在 `EndTurn`
  下采用该消息的停止原因；循环的超限等仍优先。`src/cli/mod.rs:264` 原来把连接、收发和守护进程错误
  汇入同一重试路径；等待模式只尝试后续连接，不在连上并开始收发后重发。等待类型也不参与幂等读写，
  即使另一个客户端主动附了键，否则明文应答会由 `src/app/mod.rs:935` 保存。
- 2026-11-29 Codex：Windows 和 Unix 的 IPC 各自为每条连接开任务（`src/ipc/windows.rs:122`、
  `src/ipc/unix.rs:108`），连接内仍串行；并发测试用两条本地连接。取消测试直接丢弃处理请求的 future，
  不只断开连接（连接任务在等 Handler 时不会读到 EOF）；脚本 provider 用信号控制放行，不依赖网络。
- 2026-11-29 Codex：仅加可选 IPC 字段和测试、仍走原 `accept_chat` 时，`test --locked --lib app::tests::chat::`
  退出 101（`task-10-red-chat.log`，1 通过、6 失败）。等待回包缺文本与原因，写入 transcript 失败仍回接受；
  时序用例发现 chat 在模型放行前已结束，取消用例也根本没有待取消的请求。旧的立即接受与幂等记录用例通过。
- 2026-11-29 Codex：第一轮 `--lib chat` 实测 37 通过、1 失败（`task-10-chat.log`）：截断回复和原因都正确，
  但并行时截断用例的日志为空；单跑同用例通过（`task-10-truncation-alone.log`）。锁定版本 `tracing-core` 的
  `callsite.rs` 在只有一个订阅者时可能用当前线程订阅者注册日志点；所有实际跑控制回合的测试现在都从同一夹具
  获得线程内的订阅者，避免无订阅者的并行测试抢先注册同一个日志点；没有设置全局订阅者。
- 2026-11-29 Codex：统一订阅者后 `--lib chat` 全部 38 通过（`task-10-chat-verified.log`）。临时恢复旧幂等、
  重试及几处错误输出规则，测试实测发现回复被存入表、断线回退端点收到重发、截断得 `end_turn`、请求多出
  `"wait":false`，以及换行和 stderr 不符（`task-10-red-regressions.log`）。同时发现纯连接探测会占据 Windows
  唯一待接入的管道实例；为让守护进程错误用例实际数到重试而不是失败在 `ERROR_PIPE_BUSY`，就绪探测改为等一条
  `Status` 应答，聊天计数不含探测。改动限于测试夹具，临时退化均已还原。
- 2026-11-29 Codex：就绪探测修正后再退化验证，`--lib chat` 退出 101（`task-10-red-boundaries.log`，
  33 通过、5 失败）：旧客户端路径对 `turn_failed` 实发 2 次、断线后拿到回退端点的成功响应；从全历史
  取回复会回显上回合；取消内联的回合 future 后等不到完成日志，无等待路径也不再启动回合。三处临时改动
  已还原，保留针对正确边界的测试。`dispatch` 合并原本重复的 AI 开关分支以保持函数长度，两个布尔值与输出不变。
- 2026-11-29 Codex：`a4a2c04` 交付 `sbot chat --wait`，作为第 5 节无 NapCat 时能读到回复的前置能力。
  `src/app/mod.rs:690` 保留检查、加密输入和独立回合；等待请求只在原有循环正常收尾时取最后助手的停止原因，
  纯文本截断现在提示 `max_tokens`、原 `stop=EndTurn` 日志不变。`src/cli/mod.rs:302` 在连接成功后只发一次，
  `src/ipc/mod.rs:186` 不为等待请求保存明文响应。无等待的请求字节与立即回包不变。取消等待方后仍提交 transcript；
  两条实际使用 Windows 命名管道的连接证实等待期间 `Status` 能完成。Windows 全量 671 通过、0 失败、2 个在线测试
  忽略；格式、Clippy、长度检查通过（只报原 `build_agent`）。`control` / `ipc` 记忆中的本地传输与旧验收命令仍正确，
  不改；README、skills 需说明新的等待模式，交给负责人。不在本步改 NapCat 启动条件。
- 2026-11-29 负责人：C 收尾。复审时发现两处 C 初版的问题，交给 Codex 修：崩溃后的适配器在
  `api.list` / `api.help` 里只显示 failed、动作消失，模型按发现流程永远走不到“下次调用时重启”
  （`bfcdf45`）；宿主机上没有任何办法确认适配器起来了（`77cb86e`：`sbot status` 的
  `agent.adapters` 与 `adapter ready` 日志，同时保留 `qq` 给 E 的 NapCat 渠道名）。
- 2026-11-29 负责人：适配器 skill `sbot-adapters`（`26742d8`）。示例从 `examples/` 挪进
  `skills/sbot-adapters/references/adapter_echo.py`：只有放在 skill 里，`sbot docs --export` 才会把它
  一起带走，而 `tests/adapters.rs` 直接 `include_str!` 这一份，示例与测试不会分叉。示例的读写循环
  改成任何异常都回 `error`：第一次盲测里子代理照示例写网络请求，设备一离线进程就崩。skill 用两个
  不带上下文的子代理按文档实际做了一遍（Python 控制智能插座、Node.js 触发耗时备份），两次都写出了
  能用的适配器并手测通过；它们指出的 20 多处含糊或缺失按条改进了 skill（耗时任务、手测间隔、
  owner intent 的边界、hold 的粒度、定时调用、env 遮蔽范围、进程怎样被结束）。
- 2026-11-29 负责人：步骤 D 的前提问题。`sbot chat` 不在终端上打印回答，没有 NapCat 时主人就完全
  看不到 agent 说了什么，所以 D 之前先做了 `sbot chat --wait`（`a4a2c04`）。D 的任务书已按适配器与
  `--wait` 修订（无渠道的 API 描述带适配器段落，无渠道提示词说明回答在控制通道上读、monitor 回合
  的发现怎么交给主人）。复审 `--wait` 时发现连上一个端点后遇到 `wrong_instance`（另一个实例，什么都
  没执行）不再试下一个端点，Unix 上多实例共用 `XDG_RUNTIME_DIR` 时会失败；并入 D 的第一个提交修。
- 2026-11-29 负责人：E 的细节设计补进上面的第 4a 节（原稿写于 C 合并前，改了两处：时间戳规则的
  出处，示例渠道适配器放进 skill）。
- 2026-11-29 步骤 D 从 `30d9eaa` 开 `codex/napcat-optional`；先单独修 `--wait`。`Runtime::handle`
  在查幂等表与分派命令前就核对实例目录，所以 `wrong_instance` 是未执行的回执，可换下一个端点；其它回执
  或开始传输后的错误都不能重发。只有整轮完全未连上时才保留一次 200 ms 后的连接重试。旧守护进程
  （`904d370:src/ipc/mod.rs`）协议仍是 v1，`Chat` 未禁止未知字段；旧 `accept_chat` 成功即回
  `accepted` / `control_id`，不含 `reply`，所以缺 `reply` 时提示已接收且正在后台运行，不能当作没送达。
- 2026-11-29 `--wait` 先红：旧逻辑用两个真实 IPC 端点收到 `[wrong_instance]` 就返回，未到正确实例；缺正文仍报
  `chat response is missing reply text`。用 `904d370` 的原 `Request`/`RequestBody` 类型临时反序列化现版等待帧，
  确认旧端接受 `wait: true` 并读成旧 `Chat`（11 通过含旧协议探针、2 预期失败；探针已撤），见本地验收回执。
- 2026-11-29 `88084bb`：CLI 12 个测试通过，普通 daemon 错误与写出后的传输失败仍不换端点。
- 2026-11-29 D 的启动边界：`sbot status` 保留 `napcat.connected`，新增 `napcat.enabled` 来区分禁用和断线。
  挂接时只在启用分支建客户端、解析登录账号和起事件管线；无渠道从 `starting` 开始，装配句柄为 `None`。
  `companion` 缺 `owner_qq` 现有的拒绝点是 `doctor::check_settings` 和登录后 `resolve_principals`
  （`SbotConfig::validate_shape` 不验账号），保留启用时的边界；禁用时不执行两处身份判断。
  `mark_read`、图片回退、SessionEnd 通知已判空，发送账本对账只访问存储、要继续处理此前遗留的 pending。
- 2026-11-29 无渠道工具表：`api.list`、`api.help`、调用和未知动作的候选提示读同一个实例视图；否则候选
  来自全局表会重新暴露不可用的渠道动作。子代理的限制与适配器的 `blocked_in_hold` 保留原规则。
- 2026-11-29 `api.list` 的无网关测试在旧逻辑上仍返回渠道动作（0 通过、1 预期失败）。实例化查表后，
  原来查 QQ 动作的测试接入假网关；其中两个直接调用静态 `ApiTool::spec` 的位置改用实例/静态注册表，
  首次编译的两个 E0061 消除，相关库测试 158 通过、0 失败。
- 2026-11-29 无渠道用 `mode: no_channel` 渲染运行块，三项 QQ 号为 0、scope 字段按原配置保留。
  原后缀让模型默认在唤醒会话回复、没有私聊就独自留下报告，这与无渠道静态前缀冲突；只在有渠道时
  渲染这一段，不动 QQ 提示词文本和各字段。`/system/context` 的 token 估算跟同一套静态前缀选择。
- 2026-11-29 守护进程集成改为调用真正的 `sbot`（`ipc`、`paths` 是 crate-private，外部测试直接导入
  会得到 E0603，不为测试扩大公开接口）。模型是 127.0.0.1 的三条 SSE 应答，Python 可用时读 skill 的示例
  适配器。Windows 上到达 `running`，适配器 ready/2 个动作，两种 chat、scope 拒绝、无 QQ 工具及 prompt 断言
  均通过。停止时出现新发现：`sbot stop` 成功、两回合完成，守护进程报 `sbot stopped` 后仍不退出，等 20 s
  超时（复现两次，带日志的结果见本地验收回执）。先定位适配器是否为必要条件，不改适配器退出策略。
- 2026-11-29 D 停在集成验收：同一测试临时不配置示例适配器后通过（1/0，约 0.82 秒），探针已撤回；
  保留带真实适配器的失败测试与 D 的未提交代码，不让测试绕过现象。`RuntimeOps` 和 monitor sink 都反向强持有
  runner；runner 的工具表握着这批对象与适配器，可能阻止退出时释放子进程和管道。这里只确认 Windows 上
  有无适配器的差异，未在旧 main 上复现，也未确认具体持有路径。待负责人决定是否先独立修退出，再验收 D。
- 2026-11-29 修订 3：Windows 独立探针分别启动一个适配器、一个 MCP 服务（`task-07-stderr-probe-verified.log`）；
  `sbot stop` 均返回 0 并记 `sbot stopped`，2 秒后守护与子进程均仍活着。只关闭子进程 stderr，保持子进程
  活着，两种守护进程都立即以 0 退出。锁定的 Tokio 1.54.1 `process/windows.rs` 把子进程管道包进 `Blocking`，
  `io/blocking.rs` / `io/mod.rs` 的 read 在阻塞线程池执行；`runtime/blocking/pool.rs` 在 drop 时无超时等待。
  两种进程的 stderr 都由 `src/stdio.rs` 持续读，所以撤掉异步读取任务不能取消已经阻塞的读。
  `Runner → tools → API → RuntimeOps → Runner`（还有 `Monitor → MonitorManager → RunnerSink → Runner`）
  都是强引用；工具表持有两个进程管理器，回收不到 `kill_on_drop` / `McpClient::drop`。`30d9eaa` 的相同装配
  和子进程管理代码已经存在；不把根因归到 D。按修订先验收 D 的启动/回合，测试用 EOF 回收示例适配器；再在
  独立提交里显式结束两类子进程并加入真正的 `sbot stop` 回归。
- 2026-11-29 `77d6758` 交付 D：Windows fmt、Clippy、全量测试（681 通过、0 失败、2 忽略）、长度检查
  （只报 `build_agent`）通过。实际守护进程跑已装入示例适配器的无渠道回合；本提交不要求带子进程的
  `sbot stop`。两段新模型文本均与任务书逐字相同（静态前缀 5344 字节，结尾恰好一个 LF）。
- 2026-11-29 `77d6758` 上只加结束回归，`--test no_napcat daemon_stops_with_a_running` 退出 101：
  分别 `adapter ready`、`MCP server ready`，随后 `sbot stopped`，但两次等守护进程退出均超时（0 通过、2 失败）。
  两个管理器在装配完成各自进程后即由 `Runtime` 保存，不等 `AgentPhase::Running`；否则 startup 被取消时
  已装入的进程也可能被强引用留住。先用持久关闭信号撤掉持锁的协议 I/O、拒绝后续重启，再显式终结并回收
  子进程；MCP 写管道没有读阶段的 30 秒超时，不能先无条件等锁。不改 runner 所有权，也不设 Tokio 全局退出超时。
- 2026-11-29 显式回收后 `--test no_napcat` 三条全通过。独立探针持有测试子进程的 Windows 等待句柄，
  不主动关它的 stderr：空闲与正等工具回复的两种情况下，守护退出时检查到适配器或 MCP 已经结束
  （`task-07-process-exit.log`、`task-07-process-exit-busy.log`）。关闭它们不需要等原协议超时。
- 2026-11-29 `31f31e8` 独立修复 stdio 退出；Windows 全量 683 通过、0 失败、2 个在线测试忽略。
  `cargo fmt --all -- --check`、Clippy、长度检查通过（只报 125 行的 `build_agent`）。适配器协议仍承诺
  进程被结束或 stdin 到 EOF；修改限于直接子进程，未给 Tokio 加全局退出超时。D 代码及验收完成；
  README 和 skills 的用户面说明仍交负责人，待合并后更新。
- 2026-11-29 `chat --wait` 首次运行排错：合成 403 走 `src/logging.rs` 的写入器时，`Bearer ` 和
  `access_token=` 已遮蔽、裸 key 仍在（本地探针 `task-12-provider-redaction-probe.log` 退出 101）。
  负责人确定在 `src/providers/mod.rs` 的非成功 HTTP 分支先替换实际请求 key，再截断到 800 字符，避免
  截掉 key 尾部之后无法识别整串；不足 8 字符的本地占位值不替换，以免破坏正文。保留诊断正文，
  让日志和 IPC 都能看到原因。IPC 只在回合停止原因为 `error` 时，取本回合最后的 `AgentEvent::Error`
  再走 `logging::redact`；已有日志格式和 `turn_failed` 路径不变。成功 HTTP 响应中的 SSE 错误文案
  直接来自上游（`src/providers/anthropic.rs:289`、`src/providers/openai.rs:234`、`src/providers/chat.rs:211`），
  不在这次 HTTP 正文遮蔽范围内。
  `Progress` 用同一条字符串发事件、保存本回合最后的错误；没有事件的错误停止不伪造正文。CLI 写完诊断后
  返回失败退出码，不再抛出入口会重复打印的错误；真正的 `Err` 不走这条路径。在旧实现先加回归测试，
  `--lib -- http_403 waiting_chat chat_reply` 退出 101（10 通过、5 失败，`task-12-item1-red.log`）：
  HTTP 错误包含裸 key 或被截断的前缀，等待回包缺错误字段，CLI 只报提前停止并返回成功。
  `a54ed6f` 验收：Windows 全量 688 通过、0 失败、2 个在线测试忽略；格式、Clippy、长度检查通过
  （只报原 `build_agent`）。合成 403 保留诊断、遮蔽两处完整 key 与截断边界的 key，短占位值不变；
  等待回包也遮蔽了 `Bearer ` 和 `access_token=`。有详情和无详情的 CLI 错误都写 stderr 并返回失败。
- 2026-11-29：墙钟与 token 预算用已用量和上限解释 `--wait` 的失败；保留原告警，不另发 `Error` 事件，以免重复记日志。无详情时不再误指模型请求。
  回合计时改用与请求超时相同的 Tokio 单调钟：暂停时钟下，旧时钟仍发第二次请求而走请求超时（`waiting_chat_names_the_wall_clock_budget`）。
- 2026-11-29 负责人：D 收尾。代码、文档都已合进 main。盲测 3（无上下文的 agent 只凭 `sbot docs` 装一个
  不接 QQ 的实例）暴露的问题分两类：代码上的交给 Codex 做成 task 12（`--wait` 失败时说原因并退出 1、
  第一次启动写带注释的样例、重定向的日志不带颜色码）；文档上的负责人改（不接 QQ 的实例、定时器例子、
  宿主机文件只能经适配器或 MCP、已有的节改值而不是再写一个同名表头）。`tests/config_example.rs` 的
  `merge_into` 按“同名的表改值、新的表追加”检查部署文档里的片段，与文档的说法一致。用真实二进制端到端
  看过一次：本地假 provider 回 403 并在正文里回显 key，`sbot chat --wait` 输出
  `turn failed: Auth (HTTP 403): …<redacted>…`、退出 1，日志里也是 `<redacted>`；日志重定向进文件后没有
  ESC 字节；第一次启动生成的 `sbot.toml` 与样例逐字节相同。终端里仍带颜色这一侧没有实测。
- 2026-11-29 负责人：两个没做的想法，等用户定要不要做。一是 `sbot status` 列出已加载的 monitor 和下次
  触发时间（盲测 3 的部署者在宿主机上没法确认定时器已经装上，只能等它触发）；二是 provider 自己报出
  error 类停止原因（Anthropic 的 `aborted`、Responses 的 `status = failed`）时 `--wait` 只有兜底的
  `the turn ended with an error (see the daemon log)`，日志里也只有 `stop=Error`。下一步是 E1。
- 2026-11-29 负责人：E1 开工前定的三处，细化第 4a 节。一、`Sender` 的 `qq: Option<u64>` 不在 E1 改，
  挪到 E2 和按渠道的身份一起做：发送者的 id 属于“谁是主人”那一层，E1 只动会话标识，纯重构的范围
  更小。二、`ChatId::parse` 认两种写法（没有 `/` 的是 QQ），但外部输入（`sbot chat --scope`、VFS 的
  `/inbox/<会话>`、工具参数、IPC、hook 文件）只接受已知的渠道，E1 里只有 `qq`，别的报
  `unknown channel "<名字>"`；存储里读回的行不受这个限制（那是 sbot 自己写的）。这样 E3 加渠道时
  只需要扩充“已知渠道”，不必再改解析。三、做法是先钉住再重构：第一个提交在旧代码上用字面量钉住 QQ
  会话标识的每一种对外形式（文本、serde、文件路径、索引列、VFS 路径与 `/inbox` 的排序），第二个提交
  重构时这些测试的期望值一个字都不改。
- 2026-11-29 E1 预检暂停：旧文本解析拒绝 `group:0`，但显式群事件的 `group_id = 0` 仍可归档并回读。
  合成事件经 `normalize`、`append`、`load` 实测：`messages/groups/0/…`、索引 `group:0`、负载
  `{"kind":"group","id":0}`（`src/qq/event.rs:325`、`src/storage/messages.rs:207`、
  `src/storage/messages/codec.rs:146`）。无 NapCat 的控制回合也构造 `Private(0)`（`src/app/mod.rs:427`、
  `src/agent/runner/injected.rs:63`）。负责人确认：QQ 值用规范十进制保存任意 `u64`（含零），数值构造和
  serde 读回都保留零；`parse` 及 QQ 的 `new` 共用旧文本规则，仍拒绝零，`group:01`、`group:+1` 都归一为
  `group:1`。旧文本输入规则与新值的规范写法是两个层面。
- 2026-11-29 E1 兼容检查：`/inbox` 根目录沿用 `unread_counts` 中的 SQL 文本顺序（`group:10` 在
  `group:9` 前）；批量标记已读则按 `group_by_chat` 的 `BTreeMap` 键顺序（`group:9` 在 `group:10` 前）。
  两个顺序分别钉住。VFS 按 `/` 切分路径（`src/vfs/path.rs:78`），因此 E1 只在 `parse_chat_segment`
  检查未知渠道并做单元测试；E3 要定 `/inbox` 和 `/messages` 下的渠道路径，§4a 提议的后者为
  `/messages/<channel>/…`。
- 2026-11-29 E1 兼容测试先提交 `a3f8222`（旧类型下通过，Windows 701 通过、2 个实端点测试按原设置忽略）。
  归档测试独立用旧 AAD 解密以免读写一起漂移。
  类型放 `src/chat.rs`，`ChannelName` 用无分配的 QQ 表示和共享的其他名字，id 用 `Arc<str>`。
  QQ 比较规范数字串的长度再比较字符串；队列只在插入键或跨任务持有时克隆，存储查找和过滤借用 chat。
- 2026-11-29 E1 已知渠道检查在 IPC `--scope` 与 VFS `parse_chat_segment`，不进 `ChatId::parse`：
  索引与账本的读回要能解带渠道的字符串。OneBot 与工具的数值目标仍只能构造 QQ；配置范围与 monitor
  条件仍比较字符串。归档写入仍只用 QQ 的路径、行头与 AAD；其他渠道的文本与 serde 已能往返，
  但先不让它们入站或写归档（路径设计见 §4a）。无数据库迁移，也不改 `Sender`。
- 2026-11-29 负责人：E1 审查后把 `ChatId` 的 `Hash` 改回派生，删掉钉住 `std::hash` 输入字节的测试。
  `std::hash` 的结果只在进程内的 `HashMap` / `HashSet` 里用，代码里没有 `DefaultHasher` 之类把它落盘
  或跨进程比较的地方（`git grep -n DefaultHasher -- src` 为空），所以它的输入字节不是兼容面；原先的
  手写实现每次哈希都要把 id 字符串重新解析成数字，只为复刻旧枚举的字节。派生实现与派生的 `Eq`
  用同一组字段，天然一致。`Debug` 的形式仍保留旧枚举的样子：`src/hooks.rs` 的 `event hook matched`
  日志用 `?chat` 打印它。
