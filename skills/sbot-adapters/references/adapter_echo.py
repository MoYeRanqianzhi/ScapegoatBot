#!/usr/bin/env python3
# sbot 动作适配器示例（协议 v1，只用标准库）：提供 echo 与 shout 两个动作。
#
# 复制一份改成你自己的：改 ACTIONS 里的描述和 handle() 里的实现，底部的读写循环不用动。
# stdout 只能写回复，一行一个 JSON；日志写 stderr，sbot 会把它收进自己的日志。
# 协议全文：sbot docs sbot-adapters protocol

import json
import sys
import traceback

# 参数表：键是参数名，值是这个参数的 JSON Schema，原样显示给模型。sbot 只拒绝没声明的
# 参数名；类型与取值由适配器自己检查（见 shout）。
TEXT = {"text": {"type": "string"}}
ACTIONS = [
    # 只读本机、不对外产生后果，所以声明 reach 为 internal。没写 requires_owner_intent，
    # sbot 按 true 处理：只在主人亲口要求的回合里放行。
    {"name": "echo", "summary": "Return the supplied params.", "params": TEXT,
     "returns": "The same JSON object.", "reach": "internal",
     "examples": ['{"text":"hello"}']},
    # 一个属性都没写：sbot 按最严处理，即 external_write、要 owner intent。
    {"name": "shout", "summary": "Uppercase text.", "params": TEXT},
]


def handle(request):
    # describe 是每个进程收到的第一个请求：回答协议版本与动作清单。
    if request["method"] == "describe":
        if request.get("protocol") != 1:
            raise ValueError("unsupported protocol version; expected 1")
        return {"protocol": 1, "actions": ACTIONS}
    # call 里的 action 是短名（echo），不带配置里的适配器名前缀（home.）。
    if request["method"] != "call":
        raise ValueError(f"unknown method: {request['method']!r}")
    action, params = request["action"], request["params"]
    if action == "echo":
        return params
    if action == "shout":
        text = params.get("text")
        if not isinstance(text, str):
            raise ValueError("shout requires a string text parameter")
        return text.upper()
    raise ValueError(f"unknown action: {action!r}")


# 逐行读 UTF-8 的 JSON 请求，回复带同一个 id。每行都要 flush：留在缓冲区里的回复 sbot 收不到，
# 只能等到超时。handle() 里的任何异常都变成协议里的 error 回复，进程继续服务下一个请求：
# ValueError 是预料到的错误，文字原样交给模型；其它异常（网络不通、超时、代码里的 bug）回
# “异常类型: 说明”，堆栈写到 stderr 进 sbot 的日志。读不懂的请求行（sbot 不会发）让进程退出。
for line in sys.stdin.buffer:
    request = json.loads(line.decode("utf-8"))
    reply = {"id": request["id"]}
    try:
        reply["result"] = handle(request)
    except ValueError as error:
        reply["error"] = {"message": str(error)}
    except Exception as error:
        traceback.print_exc()
        reply["error"] = {"message": f"{type(error).__name__}: {error}"}
    print(json.dumps(reply), flush=True)
