# TokenCode

[English](README.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) · [한국어](README.ko.md) · [Español](README.es.md) · [Français](README.fr.md)

A terminal coding agent in Rust: one loop that sends the conversation to the model, runs the `bash` tool calls it
makes, and appends the results. It is the Rust implementation of Microsoft's
[FreeHand](https://github.com/microsoft/FreeHand) (MIT) and builds to one static binary of about 5 MB, so a sandbox needs
no Python to run it.

`tokencode` opens the interactive session in the terminal, `tokencode -p` runs headless, and `tokencode web` serves the
web interface in a browser. The web interface's background server for the desktop app, the `doctor`, `gc`, `update` and
`check` commands, and mid-turn steering over WebSocket are not ported yet;
`PORTING.tsv` has the status of every FreeHand module.

```
tokencode                           # the interactive session (`tokencode "task"` sends a first message; -c, --resume)
tokencode -p "task"                 # a new session; activity on stderr, the final reply on stdout
tokencode -p "task" --json          # one JSON event per line on stdout, ending with a result line
tokencode -c -p "next"              # the next message of the latest session started in this directory
tokencode --resume ID -p "next"     # ... of a session by ID prefix; add --fork to go on in a copy
tokencode runtime                   # container mode: run the session laid out in $FREEHAND_SESSION
tokencode web [--port N] [--no-open] # the sessions of this machine in a browser, served on 127.0.0.1 only
```

`--model`, `--effort`, `--provider {openai-responses,anthropic,openai-chat}`, `--api-base` and `--api-key-env` work
as in `freehand`. The commands around a session work as in `freehand` too, and each takes `--help`:

```
tokencode login [SERVICE]           # sign in with ChatGPT, or save an API key (openai, anthropic, openrouter, ...)
tokencode logout [SERVICE]          # sign out (revoking the refresh token), or forget a saved key
tokencode status                    # who is signed in, which keys there are, what new sessions use
tokencode models [--sync]           # the models the provider lists; --sync takes prices and windows from a catalog
tokencode sessions [list|export|rm] # sessions here (--all for every one); export as Markdown or --html
tokencode trace [ID] [--verify]     # a session's model calls rebuilt from its call trace
tokencode stats [--by-model]        # token use and its cost at API prices (FreeHand, Codex, Claude Code)
tokencode mcp [list|add|remove|tools|call]
tokencode skills                    # the skills a session started here is told about
```

## Compatible with FreeHand

`tokencode` keeps its sessions where FreeHand does, in `$FREEHAND_HOME/sessions/` (default `~/.freehand`), with the same
files written the same way: `prompt.md`, `config.json`, `session.json`, `transcript.json`, `log/journal.jsonl`,
`.state/meta.json`, and the call trace in `$FREEHAND_HOME/trace/`. `freehand` and `tokencode` continue each other's
sessions, and FreeHand's trace reader rebuilds every request `tokencode` recorded. Both read the same `config.json`
settings, connection profiles, trusted folders, hooks, skills and MCP server list, and share the sign-in and saved
keys in `auth.json` (a ChatGPT token is refreshed by whichever of the two finds it due). Messages that point at a
command name `tokencode` (`tokencode login`) where FreeHand's name `freehand`.

One addition of its own: when `TOKENCODE_API_KEY` is set, a session sends that key in place of the service's own
variable (such as `OPENAI_API_KEY`) or a saved key, so a key another tool put in your shell does not get in the way.

## What is ported

- The interactive terminal session: streamed replies as Markdown, each command with its output, context edits, Esc to
  stop, messages typed mid-turn delivered at the model's next step, `/` commands and `@` files, history, resume with the
  conversation replayed, a footer with the model, the context bar and the cost.
- The runtime loop with every stop condition (max turns, max cost, context full, refusal, usage limit, three empty
  replies), retries and backoff at the request, stream and connection layers, the HTTP 400 repairs (unpaired tool
  calls, rejected images, rejected reasoning, a rejected transcript edit reverted to the last accepted one), harness
  notes and the status line, the journal, the session lock, and Ctrl-C.
- The three providers over HTTP and server-sent events: OpenAI Responses, Anthropic Messages (spoken directly, the
  way the official SDK's streaming helper does) and OpenAI-compatible Chat Completions, with their vendor quirks.
- Compaction, the call trace, progress reminders, the shell environment policy, user hooks, pricing and cost.
- The context of a session's first message: environment, `AGENTS.md` files, skills, MCP servers, folder trust.
- The MCP client over stdio and streamable HTTP, with persistent stdio servers kept by a background daemon on a
  0600 Unix socket; user commands as a library.
- Sign-in with ChatGPT (PKCE with a loopback callback, refresh, revoke) and saved API keys, connection profiles,
  the model cache and catalog sync, session export to Markdown and HTML, the call-trace reader, usage stats.

- The web interface: FreeHand's page (web/, embedded in the binary) over the same HTTP API, server-sent events,
  undo snapshots, the Git and file workbench and integrated terminals. Each turn of a session runs in a
  `tokencode _turn` process of its own, so several sessions work at once and Stop interrupts only its own.

`PORTING.tsv` lists every FreeHand module with its status and what is left out.

## Verifying against FreeHand

`tests/differential/diff.py` runs FreeHand and `tokencode` against the same scripted model API (FreeHand's own fakes)
and compares every request, the transcript, `meta.json`, the journal, the exit code, stdout and the `--json`
events; it also continues sessions across the two and checks `tokencode`'s call trace with FreeHand's reader. One
scenario runs `tokencode` alone through every command family: a skill and an MCP server in the first message, a tool
call through `tokencode mcp call`, then `sessions`, `trace --verify` and `stats` on that session.

```
cargo build && cargo test      # unit tests, tokencode against fake MCP, auth and model servers, golden output, and
                               # the interactive session in a pseudo-terminal (tests/tui.rs)
python3 tests/differential/diff.py --freehand PATH/TO/FreeHand --python PATH/TO/venv/bin/python --tokencode target/debug/tokencode
FREEHAND=PATH/TO/venv/bin/freehand tests/differential/mcp_cmp.sh   # mcp and skills output, command by command
python3 tests/differential/web_cmp.py --freehand PATH/TO/FreeHand --python PATH/TO/venv/bin/python --tokencode target/debug/tokencode
                                   # `tokencode web` and `freehand web`: replies, event streams, model requests
scripts/regen_golden.sh PATH/TO/venv/bin/freehand && git diff tests/golden   # goldens still FreeHand's
python3 scripts/gen_pricing.py --check                             # the price table still FreeHand's
```

The Python must have FreeHand installed (`uv pip install -e PATH/TO/FreeHand`).

## Benchmarks

December 2026, one attempt per task. TokenCode and FreeHand 0.1.1 were run on the same host, model and gateway; the last column is what FreeHand published.

| Benchmark | TokenCode, run here | FreeHand, run here | FreeHand, published |
|---|---|---|---|
| Model | gpt-6.2-astra | gpt-6.2-astra | GPT-6-astra |
| Terminal-Bench 4, 63 tasks | **60.3%** | 57.1% | 57.1% |
| Agents' Last Exam, 71 tasks | **0.760** | 0.739 | 67.5% (105 tasks) |
| AutomationBench, 600 tasks | **55.2%** | 54.7% | 49.5% |
| Terminal-Bench Science, 70 tasks | **72.9%** | 70.0% | 63.8% |

The two run here are level on every benchmark within run-to-run variation. TokenCode with each model (– means not run):

| TokenCode with | Terminal-Bench 4 | Agents' Last Exam | AutomationBench | Terminal-Bench Science |
|---|---|---|---|---|
| gpt-6.3-astra | **69.8%** | **0.776** | – | – |
| gpt-6.2-astra | 60.3% | 0.760 | **55.2%** | **72.9%** |
| gpt-6-astra | 55.6% | 0.680 | – | – |
| gpt-6.2-sol | 52.4% | 0.720 | – | – |
| gpt-6.1-sol | 46.0% | 0.664 | – | – |
| DeepSeek 4.1 Flash | 28.6% | 0.691 | – | – |

Bold marks the best result in each row of the first table and each column of the second.

[BENCHMARKS.md](BENCHMARKS.md) has the method, costs, task-by-task differences and caveats.

## Build

```
cargo build --release
cargo zigbuild --release --target aarch64-unknown-linux-musl   # static, no OpenSSL: about 5.0 MB
cargo zigbuild --release --target x86_64-unknown-linux-musl    # about 5.6 MB
```

### macOS app

`desktop/macos/` is a native macOS app: one window around the web interface. It carries its own `tokencode` binary,
starts `tokencode web` on a free local port when it opens and stops it when it quits. It reads the same `~/.freehand`
as the command line, so sessions, sign-in and settings are shared.

Choosing a folder, saving a file and uploading use the system panels, links to other sites open in the default
browser, and a finished reply can post a notification. The menus are in English or Chinese after the system language:
⌘N new session, ⌘O open folder, ⌘, settings, ⌘K search and commands, ⌘B sidebar, ⌘F find in the session, and
TokenCode › Restart Service.

```
desktop/macos/build.sh                                            # builds build/TokenCode.app, signed ad hoc
CODESIGN_IDENTITY="Developer ID Application: NAME (TEAMID)" desktop/macos/build.sh   # signed for distribution
open desktop/macos/build/TokenCode.app
```

The build needs macOS 12 or later, the Xcode command line tools and Rust. An ad hoc signature is enough on the Mac
that built the app; an app given to other people needs a Developer ID signature and Apple notarization.

## License

MIT, see `LICENSE`. TokenCode is derived from FreeHand, © Microsoft Corporation, whose MIT license is kept in
`LICENSE-FreeHand`; `src/prompt.md` is FreeHand's system prompt, unchanged.
