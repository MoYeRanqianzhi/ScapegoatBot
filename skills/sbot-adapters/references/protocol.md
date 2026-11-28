# 适配器协议 v1

写适配器、或者查它为什么不工作时，以这一份为准。怎么配置、属性怎么选、常见故障在
`sbot docs sbot-adapters`。

## 进程与传输

- sbot 用配置里的 `command` 与 `args` 直接启动进程（不经过 shell），环境是 sbot 自己的环境
  加上 `env`，工作目录是 sbot 的工作目录。stdin、stdout、stderr 都是管道。
- **一行一帧**：每个请求和回复都是一个 UTF-8 的 JSON 对象，占一行，以 `\n` 结尾（行尾多一个
  `\r` 也接受，Windows 上的 `print` 就是这样）。一帧连同换行最多 1,048,576 字节（1 MiB）。
- **严格一问一答**：sbot 发一个请求，等到这个请求的回复（或者超时）之后才发下一个。同一个
  适配器不会有两个请求同时在途，不需要处理并发。
- `id` 是整数，每个进程从 `1` 开始，每个请求加一。回复必须带它回答的那个请求的 `id`。
- 两边都忽略不认识的字段：将来加字段不会弄坏旧的适配器。
- **stdout 上只能有回复。** v1 没有通知或事件：sbot 读到的下一行就当作当前请求的回复，
  多出来的任何一行都会让 `id` 对不上，这个进程随即被判定为坏掉。
- **stderr** 随便写。sbot 按行记进自己的日志（`debug` 级，每行最多取前 4 KiB，按 UTF-8 解码，
  解不了的字节换成 `�`）；启动失败时把最后 20 行附在告警里。

## describe

每个进程收到的第一个请求：

```json
{"id":1,"method":"describe","protocol":1}
```

回复它提供的动作：

```json
{"id":1,"result":{"protocol":1,"actions":[
  {"name":"turn_off_lights",
   "summary":"Turn off every light in one room.",
   "params":{"room":{"type":"string","description":"Room name, for example kitchen"}},
   "returns":"{\"ok\":true,\"lights\":<number turned off>}",
   "reach":"external_write",
   "requires_owner_intent":true,
   "destructive":false,
   "examples":["{\"room\":\"kitchen\"}"]}
]}}
```

（为了好读这里分了行；实际发送时整个回复必须在一行里。）

`result` 的字段：

| 字段 | 必填 | 说明 |
|------|------|------|
| `protocol` | 是 | 必须是 `1` |
| `actions` | 是 | 动作数组，可以为空 |

每个动作：

| 字段 | 必填 | 说明 |
|------|------|------|
| `name` | 是 | `^[a-z][a-z0-9_]{0,63}$`，同一份描述里不能重复。模型看到的全名是 `<适配器名>.<name>` |
| `summary` | 是 | 一句话说明，出现在 `api.list` 里。写给模型看：做什么、什么时候用 |
| `params` | 是 | 参数表：`{参数名: 这个参数的 JSON Schema}`，没有参数写 `{}`。**不要**套一层 `{"type":"object","properties":…}` |
| `returns` | 否 | 字符串：结果长什么样，写给模型看；默认空 |
| `examples` | 否 | 字符串数组，每个是一份示例参数的 JSON 文本；默认空 |
| `reach` | 否 | `internal` / `external_read` / `external_write`；默认 `external_write` |
| `requires_owner_intent` | 否 | 默认 `true` |
| `destructive` | 否 | 默认 `false` |

三个属性的作用、默认值为什么最严、宿主机怎么收紧：`sbot docs sbot-adapters` 的“属性”一节。

`params` 里的 schema 原样出现在 `api.help` 里给模型看；sbot 自己只用它的键名，拒绝模型传入
没声明的参数名，不解释 schema 里的任何关键字（`type`、`required`、`enum`……都只是给模型看的
说明）。类型、必填、取值范围都由适配器检查；必填与否写进 `description` 和写成 `required`
效果一样。

不认识请求里的 `protocol` 时（将来的版本），回一个 `error`。`describe` 回 `error`、缺字段、
类型不对、`name` 不合规或重复，都让这次启动失败。

## call

```json
{"id":2,"method":"call","action":"turn_off_lights","params":{"room":"kitchen"}}
```

- `action` 是短名，不带适配器名前缀；
- `params` 总是对象，只含声明过的参数名（模型没传参数时是 `{}`）。sbot 已经在发出之前检查
  过属性（owner intent、hold、子代理权限），被拒的调用根本不会到达适配器。

回复二选一，不能两个都有：

```json
{"id":2,"result":{"ok":true,"lights":3}}
{"id":2,"error":{"message":"no room called \"garage\"; rooms: kitchen, bedroom"}}
```

- `result` 可以是任何 JSON，包括 `null`，但这个键必须出现（JavaScript 里值为 `undefined` 的键
  会被 `JSON.stringify` 丢掉，要写成 `null`）。sbot 把它序列化成 JSON 文本交给模型（字符串结果
  会带着引号）。超过 `[tools].max_result_bytes`（默认 32 KiB）的部分被截断。
- `error.message` 必须是字符串。模型看到的是
  `adapter "<适配器名>" call failed: <message>`。这是正常的应用错误，进程继续使用。
- 处理请求时出的任何错（参数不对、网络不通、自己的 bug）都应该回 `error`，而不是让进程退出：
  退出会让这次调用以传输错误失败，下次使用时还要重启一遍。

## 时限

从 sbot 写请求到读完整个回复行：

| 请求 | 时限 |
|------|------|
| `describe` | 10 秒（包括进程启动、导入库的时间） |
| `call` | 30 秒 |

## 出错、重启与重放

| 情况 | 这一次 | 之后 |
|------|--------|------|
| 回复 `error` | 调用失败，模型看到 message | 进程照常使用 |
| 超时、stdout 关闭、回复不是一行合法 JSON 对象、`id` 不对、`result` 与 `error` 不是恰好一个、回复超过 1 MiB | 调用失败；sbot 结束这个进程 | 下次使用时重启 |
| 进程在两次调用之间自己退出了 | — | 下次使用时重启 |
| 启动失败（启动不了、`describe` 失败或超时） | — | 不再尝试，直到 sbot 重启 |
| 重启失败 | 那次使用报错 | 不再尝试，直到 sbot 重启 |

- “使用”指 agent 的 `api.list`、`api.help` 或一次调用；重启就是重新启动进程、重新
  `describe`。重启只在被用到时发生，不会在后台反复拉起一个一直崩溃的进程。
- **sbot 从不重放调用。** 请求一旦写出去，之后无论超时还是崩溃，sbot 都不知道动作有没有
  生效，所以只报告失败，不替模型再发一次。适配器要能承受模型自己的重试（见
  `sbot docs sbot-adapters` 的写作要点）。
- 重启后用**新的**描述授权：动作的属性变了，按新属性检查；动作没了，调用就是
  `unknown_action`。描述有变化时日志里有一条 `adapter description changed after restart`。
- sbot 停止时直接结束适配器进程（不发任何通知，最多等它 2 秒退出）；sbot 自己异常退出时，
  适配器的 stdin 会读到 EOF，这时应当退出。sbot 只结束适配器进程本身，它另起的进程不归 sbot
  管（服务管理器可能会一并结束它们）。

## 模型看到什么

`api.list`（可以按 `namespace`、`category`、`query` 过滤；适配器的动作 `category` 都是
`adapter`）：

```json
{
  "total": 2, "offset": 0, "next_offset": null,
  "items": [
    {"action": "home.echo", "category": "adapter", "reach": "internal", "summary": "Return the supplied params.",
     "hold_allowed": true, "requires_owner_intent": true, "destructive": false}
  ],
  "adapters": [{"name": "home", "state": "ready"}]
}
```

`adapters` 列出全部启用的适配器，不受过滤与分页影响；坏掉的是
`{"name": "home", "state": "failed", "error": "…"}`，它的动作不出现在 `items` 里。
`api.help` 给出一个动作的全部字段：`params`、`returns`、`examples`，以及 `hold`
（`available` 或 `Disabled during hold`）。

## 报错原文

`{name}` 是适配器名，`{action}` 是全名（`home.echo`），带引号的位置实际输出也带双引号。

调用与启动：

| 原文 | 含义 |
|------|------|
| `cannot start adapter "{name}": {系统错误}` | 进程起不来 |
| `adapter "{name}" exited: {退出状态}` | 进程在两次调用之间退出了 |
| `adapter "{name}" {describe\|call} timed out after {10\|30} s` | 超时 |
| `adapter "{name}" {describe\|call} failed: {细节}` | 见下 |
| `adapter "{name}" call request line exceeds 1 MiB` | 这次调用的参数太大，没有发出 |
| `adapter "{name}" call was cancelled` | 调用进行中，回合被取消了；下次使用时重启 |
| `adapter "{name}" restart failed: {原因}; restart sbot to retry` | 自动重启失败 |

`failed:` 后面的细节：适配器回的 `error.message` 原样；或者是下面的传输错误：
`cannot write request: …`、`cannot flush request: …`、`cannot read response: …`
（`cannot read response: response line exceeds 1 MiB`）、`process closed stdout before replying`、
`response is not newline-terminated`、`response is not UTF-8: …`、
`response must be a JSON object: …`、`response id does not match request id {id}`、
`response error must contain a string message`、
`response must contain exactly one of result or error`；`describe` 另有
`invalid describe result: …`、`unsupported protocol version {n}; expected 1`、
`invalid action name "{name}": must match ^[a-z][a-z0-9_]{0,63}$`、
`duplicate action name "{name}"`。

调用被 sbot 拒绝（没有到达适配器）：

| 原文 | 含义 |
|------|------|
| `unknown_action: "{action}" is not registered. Try api.list.` | 适配器在，但没有这个动作 |
| `{action} params must be a JSON object` | `params` 不是对象 |
| `{action} does not accept [...]; allowed params: [...] (see api.help)` | 传了没声明的参数名 |
| `This subagent cannot perform adapter action "{action}": allow_send is required for external actions.` | 没有发送权限的子代理只能用 `internal` 动作 |
| `Disabled during hold` | 适配器设了 `blocked_in_hold = true`，此刻在 hold |
| `owner_intent_required: {action} requires verified owner intent in this turn. Ask the owner to repeat the request privately or use the control channel.` | 这个回合没有 owner intent |

## 日志

都带 `adapter` 字段（适配器名）。

| 级别 | 原文 | 其它字段 |
|------|------|----------|
| info | `adapter ready` | `actions`（动作数）；启动与每次重启成功时 |
| info | `adapter description changed after restart` | |
| warn | `adapter failed to start` | `error` |
| warn | `adapter restart failed` | `error` |
| warn | `Adapter stderr before it failed:` 加 stderr 最后 20 行 | |
| warn | `ignored adapter override that would loosen an attribute` | `action`、`attribute` |
| warn | `adapter override names an action that was not described` | `action` |
| debug | `Adapter stderr: {一行}` | |

配置写错时 sbot 不启动，`sbot doctor` 也会报：`adapters[{i}].name: must match ^[a-z][a-z0-9_]{0,31}$`、
`adapters[{i}].name: "{name}" is a reserved namespace`、`adapters[{i}].name: "{name}" is listed more than once`、
`adapters[{i}].command: must not be empty`、`adapters[{i}].actions.{动作名}: must match ^[a-z][a-z0-9_]{0,63}$`。
