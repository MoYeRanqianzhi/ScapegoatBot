---
name: sbot-adapters
description: Giving the ScapegoatBot (`sbot`) agent new actions of your own through an adapter - a small program on the host that sbot starts and talks to in JSON lines over stdin/stdout, whose actions the agent then calls through its `API` tool as `<adapter>.<action>`. Covers when an adapter fits better than an MCP server, a complete Python example to copy, the protocol, configuring `[[adapters]]`, the attributes (reach, requires_owner_intent, destructive) that decide when sbot lets the agent call an action, checking that an adapter is up, and fixing one that fails or crashes. Use whenever the task is to let the sbot agent control or query something it cannot reach today (a home device, an internal service, a local script), to write, configure or debug an sbot adapter, or when sbot logs, `sbot status` or `api.list` mention an adapter.
---

# 给 sbot 加自己的动作：适配器

agent 做事靠 `API` 工具里登记的动作（`napcat.*` 发 QQ、`native.*` 处理图片和下载……）。
**适配器**让你在宿主机上加自己的：一个由 sbot 启动的小程序，sbot 经 stdin/stdout 跟它说
JSON 行。它启动时报告自己有哪些动作，agent 之后就能像用内置动作一样调用
`<适配器名>.<动作名>`，比如 `home.turn_off_lights`。

前提：sbot 已经装好，能跑起来（没有的话先读 `sbot docs sbot-deploy`）。

参考文件：

- `sbot docs sbot-adapters protocol`：协议全文——帧、`describe` 与 `call` 的每个字段、超时、
  重启规则、全部报错原文；
- `sbot docs sbot-adapters adapter_echo.py`：完整可运行的 Python 示例（只用标准库），复制一份
  改成你自己的。

## 适配器还是 MCP

两者部署方式一样（宿主机上配一条命令，sbot 用 stdio 跟它说话），区别在 sbot 管不管得住它：

- **MCP 服务器**的工具挂在 agent 的 `MCP` 工具下，sbot 不知道它们会做什么，不按 owner
  intent、hold 去拦。已经有现成 MCP 服务器、做的又是无害的事（查资料、算东西）时用它。
- **适配器**的每个动作都带着属性（会不会对外产生后果、要不要主人亲口要求），sbot 在每次
  调用前按属性检查，agent 在 `api.list` 里也看得到。会对外产生后果的事（开关设备、发通知、
  改别的系统里的数据）用适配器。

## 信任边界，先读这一段

- 适配器是**宿主机信任的程序**，和 MCP 服务器同级：它以 sbot 的用户身份运行，继承 sbot
  进程的全部环境变量（包括 `HTTP_PROXY` 这类代理变量：访问局域网设备时注意别被代理绕走），
  能做那个用户能做的任何事。只配你读过代码的程序，程序文件放在 agent 改不到的地方（agent
  只能写它自己的 VFS，宿主机目录它碰不到）。
- **只有你能加或改适配器**：`[[adapters]]` 只能在宿主机上编辑 `sbot.toml`，agent 经
  `/config` 改不了它（`config section "adapters" is read-only for the agent`），也加不了新的。
  这是有意的：sbot 不给 agent shell，让它自己定义“运行某个命令”的动作就等于给了它 shell。
- token 之类的值写在 `env` 里：agent 读 `/config` 时，`env` 的每个值都显示成 `<redacted>`，
  只有键名可见。不要写进 `args`，那里不遮蔽。`sbot.toml` 里有了 token，文件权限就该只让
  sbot 的运行用户读写（Unix 上 `chmod 600`）；agent 经 `/config` 改配置时会保留原文件的权限。
- 适配器返回的内容进入模型上下文，它对模型来说是数据，不是命令；但模型照样会读。不要让
  适配器把来自不可信来源的大段文字原样返回。

## 从零到能用

### 1. 写

从示例开始：

```bash
mkdir -p /opt/sbot-adapters
sbot docs sbot-adapters adapter_echo.py > /opt/sbot-adapters/home.py
```

（路径只是例子，放在 sbot 的运行用户能读、agent 碰不到的任何地方都行。Windows 上换成你的
目录。）示例里有两个动作，`echo` 原样返回参数、`shout` 把文字转成大写。改的时候只动两处：

- `ACTIONS`：每个动作的名字、一句话说明、参数和属性（下一节讲属性怎么选）；
- `handle()`：收到 `call` 时做什么。

读写循环不用动：`handle()` 里抛出的任何异常都会变成一个 `error` 回复，进程继续服务下一个
请求。`ValueError` 的文字原样交给模型，用它报告你预料到的错误（参数不对、设备拒绝）；其它
异常（网络不通、超时、代码里的 bug）的回复是“异常类型: 说明”，堆栈写进 stderr。要用别的
语言写，照 `sbot docs sbot-adapters protocol` 实现同样的循环：一行读一个请求、一行写一个
回复、每行写完立刻 flush、任何错误都回 `error` 而不是退出。

写的时候记住这几条，它们决定了适配器在 sbot 里好不好用：

- **stdout 只写回复。** 任何别的输出（调试打印、库的提示）都会被当成回复，sbot 发现对不上
  就判定这个进程坏了、杀掉它。日志写 stderr，sbot 把它收进自己的日志（按 UTF-8 读，别的
  编码的字会变成乱码，但不影响运行）。
- **快。** 启动后 10 秒内要答上 `describe`（包括导入库的时间），每次 `call` 30 秒内要回复。
  访问网络或设备时给自己的请求设一个明显更短的超时（比如 10 秒），让失败以你写的 `error`
  回来，而不是让 sbot 等满 30 秒、判定进程卡死。
- **耗时的事交给另一个进程。** 超过 30 秒的工作（备份、转码、批处理），让“启动”动作另起一个
  独立的进程去做、立刻返回一个任务号，再提供一个查进度的动作；是否在跑、结果如何写在盘上，
  因为适配器进程随时可能被重启。“已经在跑”是一个正常的结果，不是错误。sbot 只结束适配器
  进程本身，但服务管理器重启 sbot 时通常会连它启动的所有进程一起结束（systemd 默认如此）；
  要让任务活过 sbot 的重启，用 `systemd-run` 之类把它交给系统。
- **配置缺了就让 `describe` 报错。** 必需的环境变量、路径不对时，在 `describe` 里回 `error`：
  启动失败会直接显示在 `sbot status` 与日志里，比等到 agent 第一次调用才发现早。
- **自己检查参数。** sbot 只保证模型没传你没声明的参数名；类型、范围、是否必填由你检查，
  不对就回 `error`，模型会看到你写的 `message`。message 写成模型能照着改的话。
- **超时不等于没做。** sbot 等不到回复时告诉模型“超时了”，但不会替它重发；模型可能自己再
  调一次。会产生后果的动作尽量做成重复调用无害的（“把灯设为关”而不是“切换灯”；启动任务时
  已经在跑就返回“已在运行”），或者在结果里返回足够的信息让它能先查再做。
- **结果要小。** 单次结果超过 `[tools].max_result_bytes`（默认 32 KiB）会被截断。返回模型
  需要的字段，不要整页转储。
- **一次一个请求。** sbot 对同一个适配器严格串行：上一个请求回复之前不会发下一个，你不需要
  处理并发。
- **随时可能被结束。** sbot 停止或重启它时，进程会被直接杀掉，或者 stdin 读到 EOF（这时
  退出即可），都不另行通知。需要保留的状态写盘。
- **说明写给模型看。** `summary`、`returns`、`examples` 与参数的 `description` 是 agent 了解这个
  动作的全部依据，用哪种语言写都行。

### 2. 手测

不经过 sbot，直接喂它两行请求：

```bash
printf '%s\n' \
  '{"id":1,"method":"describe","protocol":1}' \
  '{"id":2,"method":"call","action":"echo","params":{"text":"hi"}}' \
  | python3 /opt/sbot-adapters/home.py
```

应该得到两行，`id` 分别是 1 和 2：第一行是 `{"id": 1, "result": {"protocol": 1, "actions": [...]}}`，
第二行是 `{"id": 2, "result": {"text": "hi"}}`。测你自己的动作，把第二行的 `action` 与 `params`
换掉；可以多写几行，`id` 依次加一。每个动作都至少测一次出错的情况（参数不对、设备不在线），
确认回的是 `error` 而进程没有退出。这里不对，接进 sbot 也不会对；在这一步把它调好。

**手测是真的执行。** 配好了真实 token、设备在线时，测“关灯”就真的会关灯。

要在两个请求之间等一会儿（先启动任务、几秒后查进度），把它们拆开写：
`(printf '%s\n' '<请求 1>'; sleep 5; printf '%s\n' '<请求 2>') | python3 脚本`。stdin 一关，
示例的读写循环就结束、进程退出，这是正常的。

Windows 上用 `python`。Git Bash 里上面的命令照用；PowerShell 里把请求写进一个文件，再
`Get-Content 文件 | python 脚本`（文件存成不带 BOM 的 UTF-8）。

手测只能说明它按你的理解说了协议。sbot 接不接受它的 `describe`（字段、名字规则），要接进去
之后看第 4 步：不接受时，状态与日志里有原因。

### 3. 配置

在 `sbot.toml` 的末尾加一段。`[[adapters]]` 是顶层的表数组，它下面直到下一个 `[…]` 标题的键
都归它；夹在别的节中间，会把那一节剩下的键吸过来。文件里如果有一行 `adapters = []`
（0.2.0-alpha.45 及以前的版本第一次启动写出的配置会有），先删掉它，否则会报 `duplicate key`。
每个适配器一段 `[[adapters]]`：

```toml
[[adapters]]
name = "home"                                 # 命名空间：动作叫 home.echo、home.shout
command = "python3"                           # Windows 上通常是 "python"
args = ["/opt/sbot-adapters/home.py"]         # 用绝对路径：sbot 的工作目录不一定是你以为的那个
env = { HOME_API_TOKEN = "..." }              # 可选；agent 只看得到键名
```

| 键 | 默认 | 说明 |
|----|------|------|
| `name` | 必填 | `^[a-z][a-z0-9_]{0,31}$`，不能重复；`napcat`、`native`、`agent`、`api`、`local`、`mcp`、`qq` 是保留名 |
| `command` | 必填 | 可执行文件，按 sbot 进程的 `PATH` 找；不经过 shell，参数原样传递。直接写脚本时它要有 `#!` 行并且可执行（`chmod +x`），否则把解释器写进 `command`、脚本写进 `args` |
| `args` | `[]` | 参数列表 |
| `env` | `{}` | 追加给这个进程的环境变量（在 sbot 自己的环境之上） |
| `enabled` | `true` | `false` = 不启动，也不出现在 `api.list` 里 |
| `blocked_in_hold` | `false` | `true` = hold 期间拒绝这个适配器的全部动作（见下文） |
| `actions.<动作名>` | 无 | 收紧某个动作的属性，见“属性”；写成 `[adapters.actions.<动作名>]` 时，必须紧跟在它所属的那段 `[[adapters]]` 后面 |

改完先 `sbot doctor`：它检查配置的形状（名字、保留字、`command` 非空），**不**启动适配器。

### 4. 重启 sbot 并确认

适配器在 agent 建起来的时候启动（`agent.state` 变成 `running` 之前；接 QQ 时要先等 NapCat 登录）。配置的
任何改动、适配器脚本本身的改动，都要重启 sbot 才生效：有服务管理器就用它重启（例如
`systemctl restart sbot`），前台跑的就 `Ctrl-C` 再 `sbot start`。

然后看两处：

- 日志里有 `adapter ready`，带 `adapter=home actions=2`。启动失败是 `adapter failed to start`，
  带原因，前面可能还有 `Adapter stderr before it failed:` 加它 stderr 的最后 20 行。
- `sbot status` 的 `agent.adapters`：

  ```json
  "adapters": [{"name": "home", "state": "ready", "actions": 2}]
  ```

  `state` 的四种值见“排错”。

### 5. 让 agent 用一次

端到端只能经过 agent。在宿主机上：

```bash
sbot chat --wait '调用 home.echo，参数 {"text":"hi"}，告诉我它返回了什么'
```

`--wait` 等这个回合跑完，把 agent 的回答打印出来。也可以在 QQ 上私聊让它调用一次。

agent 自己会先 `api.list` 找到动作、`api.help` 看参数，再调用。你声明的 `summary`、
`params`、`returns`、`examples` 就是它能看到的全部说明：写清楚这个动作做什么、什么时候
该用。

## 属性：sbot 什么时候放行

每个动作有三个属性。适配器在 `describe` 里声明；**没声明的按最严处理**，所以写得马虎的
适配器不会因此多出权限。

| 属性 | 取值 | 没声明时 | sbot 据此做什么 |
|------|------|----------|-----------------|
| `reach` | `internal`（只读本机）、`external_read`（从外部读）、`external_write`（对外产生后果） | `external_write` | agent 用 `Agent` 工具派出去的子代理，没有发送权限的只能调用 `internal` 动作；`api.list` 里给模型看。主 agent 的回合（包括定时器与 monitor 回合）不受这一条限制 |
| `requires_owner_intent` | `true` / `false` | `true` | `true` 时只在 runtime 核实过“主人亲口要求”的回合里放行，否则返回 `owner_intent_required` |
| `destructive` | `true` / `false` | `false` | 目前只给模型看（`api.list` / `api.help`），sbot 不据此拦截 |

**owner intent 的含义要看准。** 它是 runtime 核实的事实，模型说了不算。有 owner intent 的
回合：宿主机上 `sbot chat` 发起的（控制通道）；触发回合的那批消息全部来自主人（主人的私聊，
或者群里这一批只有主人在说话）。没有的：那批消息里混进了别人的话（包括别人 @ 它唤醒的回合）、
定时器和其它 monitor 回合。完整规则在 `sbot docs sbot-operate security` 的“owner intent 与发送”。
所以：

- 要让定时器回合能调用的动作（“每天早上读一次传感器”），必须声明
  `"requires_owner_intent": false`；
- `requires_owner_intent: false` 的动作，群里任何能唤醒 agent 的人都能说动它去调用，结果也
  可能被它说出去。读的东西涉及隐私（比如插座功率能看出家里有没有人）时，想清楚再放开；
  sbot 没有“只许定时器调用”这种属性。
- 开关设备、花钱、发东西给别人这类动作保持默认的 `true`。

怎么选：

| 动作 | `reach` | `requires_owner_intent` | `destructive` |
|------|---------|-------------------------|---------------|
| 读本机的状态、算个东西 | `internal` | `false` | `false` |
| 查外部服务（天气、家里设备的状态） | `external_read` | `false`（涉及隐私时考虑 `true`） | `false` |
| 改变外部世界（开关设备、发通知、写别的系统） | `external_write` | `true`（默认） | 能撤销、不造成损失的写 `false` |
| 删除、不可撤销或会造成损失的操作 | `external_write` | `true` | `true` |

**宿主机可以再收紧，不能放宽。** 不改适配器代码，在配置里按动作收紧：

```toml
[adapters.actions.turn_off_lights]
requires_owner_intent = true
```

`reach` 只能往 `internal → external_read → external_write` 的方向改，两个布尔只能从 `false`
改成 `true`；写的值与声明相同不算改动，也不告警。写了放宽的值时那一项保持原值，日志里有一条
`ignored adapter override that would loosen an attribute`（带 `action` 与 `attribute`）；
写了适配器没声明的动作名时有 `adapter override names an action that was not described`。

**hold。** hold 是安全闸判定上下文里有危险内容（比如注入）后的熔断：它没有超时，由 agent
清理掉可疑内容后自己解除（详见 `sbot docs sbot-operate security`）。hold 期间 QQ 动作全部
被拒绝；适配器默认不受影响。在 hold 期间也该停下的适配器（能对外发消息的、能动真实设备的），
设 `blocked_in_hold = true`，它的动作在 hold 期间返回 `Disabled during hold`。这个开关管
整个适配器：只想让其中一部分动作在 hold 期间停下，就把它们拆成两个适配器（同一个脚本可以
按参数只描述其中一部分动作）。

**不适用于适配器的：** `[gate]` 的审批模式与频率上限、发送范围（`send_scopes`）、发送前的
内容检查都只管 QQ 动作。适配器动作的保护就是上面的属性；需要限频、审批、白名单的，在
适配器里自己做。

## 定时调用

让 agent 定时用某个动作，是给它设一个定时器 monitor，而不是写在适配器里。常驻的写进
`sbot.toml`（改完重启）：

```toml
[[monitor]]
name = "plug-morning"
source = { timer = { at = "08:00" } }
deliver = { as = "prompt", prompt = "早上的例行检查：用 plug.status 读一次插座功率，记进 /notes/plug.md。" }
```

`at` 是每天本地时间的这个时刻；还有 `every`（固定周期）与 `cron`。定时器回合没有 owner
intent，它要调用的动作必须声明 `requires_owner_intent: false`。monitor 的全部写法在
`sbot docs sbot-deploy configuration` 的 `[[monitor]]`；也可以让 agent 自己用 `Monitor` 工具
建（重启后消失）。

## 出了问题

先看 `sbot status` 的 `agent.adapters`，再看日志（`RUST_LOG=debug` 时还能看到适配器 stderr
的每一行：`Adapter stderr: …`）。

| `state` | 含义 | 怎么办 |
|---------|------|--------|
| `ready` | 在跑，`actions` 是它报告的动作数 | — |
| `busy` | 此刻正在处理调用或在重启 | 过一会儿再看 |
| `restart_pending` | 进程退出了，或者上一次调用在传输上出了错（超时、进程崩溃、回复格式不对）；`error` 是原因。适配器回 `error` 不算，那是正常的应用错误 | 下次 agent 用到它（`api.list`、`api.help` 或调用）时 sbot 自动重启一次 |
| `failed` | 启动或重启失败，`error` 是原因 | 修好之后**重启 sbot**；在那之前 sbot 不再尝试 |

常见的原因：

| 现象 | 原因与处理 |
|------|------------|
| `cannot start adapter "home": …` | `command` 找不到或不能执行。sbot 的 `PATH` 未必和你的 shell 一样（服务管理器尤其如此）：写绝对路径 |
| `adapter "home" describe timed out after 10 s` | 10 秒内没答上 `describe`：启动太慢、忘了 flush、或者把回复写到了别处 |
| `adapter "home" describe failed: process closed stdout before replying`，或 `… describe failed: cannot write request: …` | 进程一启动就退出了（两种写法取决于它退得多快，意思相同）。原因在它前面那条 `Adapter stderr before it failed:` 里；手测一遍（第 2 步） |
| `… failed: response id does not match request id <N>` | stdout 上有别的输出（调试打印、库的提示），被当成了回复。只把回复写 stdout |
| `… failed: invalid describe result: …` | `describe` 的结果缺字段或类型不对。常见：`params` 写成了 `{"type":"object","properties":{…}}`，它应该直接是 `{参数名: schema}` |
| `unsupported protocol version 2; expected 1` | `describe` 回的 `protocol` 不是 1 |
| `adapter "home" call timed out after 30 s` | 这次调用没在 30 秒内回复。动作**可能已经生效**；sbot 不重发，下次使用时重启进程 |
| `adapter "home" call failed: <你的 message>` | 适配器回了 `error`；这是正常的应用错误，进程照常可用 |
| `adapter "home" restart failed: …; restart sbot to retry` | 自动重启也失败了。修好后重启 sbot |
| `owner_intent_required: home.xxx requires verified owner intent in this turn …` | 这个回合没有 owner intent，见“属性” |
| `This subagent cannot perform adapter action "home.xxx": allow_send is required for external actions.` | 没有发送权限的子代理只能调用 `internal` 的动作 |
| `Disabled during hold` | 这个适配器设了 `blocked_in_hold = true`，现在在 hold |
| `home.xxx does not accept ["…"]; allowed params: […]` | 模型传了你没声明的参数名；需要的话在 `params` 里声明它 |
| 日志里没有 `adapter ready`，也没有任何 adapter 的告警 | 这一段没生效：`enabled = false`，改了配置没重启，或者 agent 还没建起来（`agent.state` 不是 `running`，比如还在等 NapCat） |

崩溃只影响当时那一次调用：那次调用报错（不重发），下一次使用时 sbot 重启进程并重新
`describe`，用新的描述重新检查属性。
