# TokenCode

[English](README.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) · [한국어](README.ko.md) · [Español](README.es.md) · [Français](README.fr.md)

用 Rust 写的终端 Coding Agent：一个循环把对话发给模型，执行模型发起的 `bash` 工具调用，再把结果追加回对话。
它是微软 [FreeHand](https://github.com/microsoft/FreeHand)（MIT）的 Rust 实现，构建产物是一个约 5 MB 的静态二进制，
沙箱里不需要 Python 就能运行。

`tokencode` 在终端里打开交互式会话，`tokencode -p` 以无界面方式运行，`tokencode web` 在浏览器里提供网页界面。
供桌面应用使用的网页后台服务、`doctor`、`gc`、`update`、`check` 四个命令，以及通过 WebSocket 的中途插话尚未移植；
`PORTING.tsv` 记录了 FreeHand 每个模块的状态。

```
tokencode                           # 交互式会话（`tokencode "task"` 先发一条消息；可加 -c、--resume）
tokencode -p "task"                 # 新会话；过程输出到 stderr，最终回复输出到 stdout
tokencode -p "task" --json          # stdout 每行一个 JSON 事件，以 result 行结束
tokencode -c -p "next"              # 给本目录最近一次会话发下一条消息
tokencode --resume ID -p "next"     # 按 ID 前缀继续某个会话；加 --fork 则在副本里继续
tokencode runtime                   # 容器模式：运行 $FREEHAND_SESSION 里布置好的会话
```

`--model`、`--effort`、`--provider {openai-responses,anthropic,openai-chat}`、`--api-base`、`--api-key-env` 的用法
与 `freehand` 相同。围绕会话的命令也与 `freehand` 一致，每个都支持 `--help`：

```
tokencode login [SERVICE]           # 用 ChatGPT 登录，或保存 API Key（openai、anthropic、openrouter 等）
tokencode logout [SERVICE]          # 退出登录（吊销刷新令牌），或删除已保存的 Key
tokencode status                    # 当前登录身份、已有的 Key、新会话使用的配置
tokencode models [--sync]           # 服务商提供的模型；--sync 从目录同步价格和上下文窗口
tokencode sessions [list|export|rm] # 本目录的会话（--all 为全部）；可导出为 Markdown 或 --html
tokencode trace [ID] [--verify]     # 根据调用记录重建某个会话的模型调用
tokencode stats [--by-model]        # Token 用量及按 API 价格估算的费用（FreeHand、Codex、Claude Code）
tokencode mcp [list|add|remove|tools|call]
tokencode skills                    # 在此处启动的会话会被告知的 skills
```

## 与 FreeHand 兼容

`tokencode` 把会话存在与 FreeHand 相同的位置：`$FREEHAND_HOME/sessions/`（默认 `~/.freehand`），文件和写法也相同：
`prompt.md`、`config.json`、`session.json`、`transcript.json`、`log/journal.jsonl`、`.state/meta.json`，调用记录在
`$FREEHAND_HOME/trace/`。`freehand` 和 `tokencode` 可以互相接续对方的会话，FreeHand 的调用记录读取器能重建
`tokencode` 记录的每一个请求。两者读取同一份 `config.json` 设置、连接配置、受信任目录、hooks、skills 和 MCP 服务器
列表，并共用 `auth.json` 里的登录状态和已保存的 Key（ChatGPT 令牌由先发现它到期的一方刷新）。提示信息里指向命令的
地方，FreeHand 写 `freehand`，这里写 `tokencode`（如 `tokencode login`）。

一处自有的补充：设置了 `TOKENCODE_API_KEY` 时，会话用它发请求，优先于服务自己的变量（如 `OPENAI_API_KEY`）
和已保存的 Key，这样终端里其他工具设置的 Key 不会干扰。

## 已移植的部分

- 运行循环及全部停止条件（最大轮数、最大费用、上下文已满、拒答、用量上限、连续三次空回复），请求、流和连接三层的
  重试与退避，HTTP 400 修复（未配对的工具调用、被拒的图片、被拒的推理内容、被拒的对话编辑回退到上一次被接受的
  版本），框架提示与状态行，日志，会话锁，以及 Ctrl-C。
- 基于 HTTP 和 SSE 的三种服务商接口：OpenAI Responses、Anthropic Messages（直接按协议实现，行为与官方 SDK 的流式
  助手一致）以及兼容 OpenAI 的 Chat Completions，包括各厂商的特殊处理。
- 上下文压缩、调用记录、进度提醒、Shell 环境策略、用户 hooks、定价与费用。
- 会话首条消息的上下文：环境、`AGENTS.md` 文件、skills、MCP 服务器、目录信任。
- 基于 stdio 和 streamable HTTP 的 MCP 客户端，持久化的 stdio 服务器由后台守护进程通过权限为 0600 的 Unix 套接字
  维持；用户命令以库的形式提供。
- 用 ChatGPT 登录（PKCE 加本地回环回调、刷新、吊销）和保存 API Key，连接配置，模型缓存与目录同步，会话导出为
  Markdown 和 HTML，调用记录读取器，用量统计。

`PORTING.tsv` 列出了 FreeHand 的每个模块、它的状态以及未包含的内容。

## 与 FreeHand 对比验证

`tests/differential/diff.py` 让 FreeHand 和 `tokencode` 面对同一个按脚本应答的模型 API（FreeHand 自带的假服务），
比较每个请求、对话记录、`meta.json`、日志、退出码、stdout 和 `--json` 事件；它还会让两者交替接续同一个会话，并用
FreeHand 的读取器检查 `tokencode` 的调用记录。其中一个场景只运行 `tokencode`，覆盖所有命令族：首条消息里带一个 skill
和一个 MCP 服务器，通过 `tokencode mcp call` 调用工具，然后对该会话执行 `sessions`、`trace --verify` 和 `stats`。

```
cargo build && cargo test      # 单元测试，以及 tokencode 对假的 MCP、认证、模型服务和期望输出的测试
python3 tests/differential/diff.py --freehand PATH/TO/FreeHand --python PATH/TO/venv/bin/python --tokencode target/debug/tokencode
FREEHAND=PATH/TO/venv/bin/freehand tests/differential/mcp_cmp.sh   # 逐条比较 mcp 和 skills 的输出
scripts/regen_golden.sh PATH/TO/venv/bin/freehand && git diff tests/golden   # 期望输出仍与 FreeHand 一致
python3 scripts/gen_pricing.py --check                             # 价格表仍与 FreeHand 一致
```

所用的 Python 需要装有 FreeHand（`uv pip install -e PATH/TO/FreeHand`）。

## 评测

2026 年 12 月，每题跑一次。TokenCode 和 FreeHand 0.1.1 在同一台机器、同一模型、同一网关上实测；最后一列是 FreeHand 官方公布的结果。

| Benchmark | TokenCode, run here | FreeHand, run here | FreeHand, published |
|---|---|---|---|
| Model | gpt-6.2-astra | gpt-6.2-astra | GPT-6-astra |
| Terminal-Bench 4, 63 tasks | **60.3%** | 57.1% | 57.1% |
| Agents' Last Exam, 71 tasks | **0.760** | 0.739 | 67.5% (105 tasks) |
| AutomationBench, 600 tasks | **55.2%** | 54.7% | 49.5% |
| Terminal-Bench Science, 70 tasks | **72.9%** | 70.0% | 63.8% |

本地实测的两者在每个基准上的差距都在单次运行的波动范围内。TokenCode 搭配各个模型的结果（– 表示未测）：

| TokenCode with | Terminal-Bench 4 | Agents' Last Exam | AutomationBench | Terminal-Bench Science |
|---|---|---|---|---|
| gpt-6.3-astra | **69.8%** | **0.776** | – | – |
| gpt-6.2-astra | 60.3% | 0.760 | **55.2%** | **72.9%** |
| gpt-6-astra | 55.6% | 0.680 | – | – |
| gpt-6.2-sol | 52.4% | 0.720 | – | – |
| gpt-6.1-sol | 46.0% | 0.664 | – | – |
| DeepSeek 4.1 Flash | 28.6% | 0.691 | – | – |

加粗的是第一张表每行、第二张表每列的最佳结果。

测试方法、费用、逐题差异和注意事项见 [BENCHMARKS.md](BENCHMARKS.md)（英文）。

## 构建

```
cargo build --release
cargo zigbuild --release --target aarch64-unknown-linux-musl   # 静态链接，不依赖 OpenSSL：约 5.0 MB
cargo zigbuild --release --target x86_64-unknown-linux-musl    # 约 5.6 MB
```

### macOS 应用

`desktop/macos/` 是原生 macOS 应用：用一个窗口承载网页界面。应用自带 `tokencode` 二进制，打开时在本机空闲端口上启动
`tokencode web`，退出时一并关闭。它和命令行读同一个 `~/.freehand`，会话、登录和设置是共用的。

选择文件夹、保存文件和上传走系统面板，外部链接在默认浏览器里打开，回复完成时可以发系统通知。菜单随系统语言显示中文或英文：
⌘N 新建会话、⌘O 打开文件夹、⌘, 设置、⌘K 搜索与命令、⌘B 侧栏、⌘F 在会话中查找，以及 TokenCode › 重启服务。

```
desktop/macos/build.sh                                            # 生成 build/TokenCode.app，临时签名
CODESIGN_IDENTITY="Developer ID Application: NAME (TEAMID)" desktop/macos/build.sh   # 用于分发的签名
open desktop/macos/build/TokenCode.app
```

构建需要 macOS 12 或更高版本、Xcode 命令行工具和 Rust。临时签名只够在构建它的这台 Mac 上使用；
发给别人的应用需要 Developer ID 签名和 Apple 公证。

## 许可

MIT，见 `LICENSE`。TokenCode 派生自 FreeHand（© Microsoft Corporation），其 MIT 许可保留在 `LICENSE-FreeHand`；
`src/prompt.md` 是 FreeHand 的系统提示词，未作改动。
