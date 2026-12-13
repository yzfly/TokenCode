# TokenCode

[English](README.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) · [한국어](README.ko.md) · [Español](README.es.md) · [Français](README.fr.md)

Rust 製のターミナル向けコーディングエージェントです。会話をモデルに送り、モデルが発行した `bash` ツール呼び出しを実行し、
結果を会話に追記する、というループだけで動きます。Microsoft の [FreeHand](https://github.com/microsoft/FreeHand)（MIT）の
Rust 実装で、約 5 MB の静的バイナリ 1 つにビルドされるため、サンドボックスに Python は不要です。

`tokencode` はターミナルで対話型セッションを開き、`tokencode -p` はヘッドレスで動作し、`tokencode web` はブラウザーで
Web UI を提供します。デスクトップアプリ用のバックグラウンドサーバー、`doctor`・`gc`・`update`・`check` コマンド、
WebSocket による実行中の割り込みは未移植です。FreeHand の各モジュールの状況は `PORTING.tsv` にあります。

```
tokencode                           # 対話型セッション（`tokencode "task"` で最初のメッセージを送信。-c、--resume も可）
tokencode -p "task"                 # 新しいセッション。経過は stderr、最終回答は stdout
tokencode -p "task" --json          # stdout に 1 行 1 JSON イベント、最後に result 行
tokencode -c -p "next"              # このディレクトリで最後に開始したセッションへの次のメッセージ
tokencode --resume ID -p "next"     # ID の前方一致でセッションを指定。--fork でコピー上で続行
tokencode runtime                   # コンテナモード：$FREEHAND_SESSION に配置されたセッションを実行
```

`--model`、`--effort`、`--provider {openai-responses,anthropic,openai-chat}`、`--api-base`、`--api-key-env` は
`freehand` と同じように使えます。セッション関連のコマンドも `freehand` と同じで、いずれも `--help` を受け付けます。

```
tokencode login [SERVICE]           # ChatGPT でサインイン、または API キーを保存（openai、anthropic、openrouter など）
tokencode logout [SERVICE]          # サインアウト（リフレッシュトークンを失効）、または保存済みキーを削除
tokencode status                    # サインイン状態、保存済みキー、新しいセッションが使う設定
tokencode models [--sync]           # プロバイダーのモデル一覧。--sync でカタログから価格とウィンドウを取得
tokencode sessions [list|export|rm] # このディレクトリのセッション（--all で全件）。Markdown または --html で書き出し
tokencode trace [ID] [--verify]     # 呼び出しトレースからセッションのモデル呼び出しを再構築
tokencode stats [--by-model]        # トークン使用量と API 価格での費用（FreeHand、Codex、Claude Code）
tokencode mcp [list|add|remove|tools|call]
tokencode skills                    # ここで開始したセッションに通知される skills
```

## FreeHand との互換性

`tokencode` はセッションを FreeHand と同じ場所、`$FREEHAND_HOME/sessions/`（既定は `~/.freehand`）に、同じファイルを
同じ形式で保存します：`prompt.md`、`config.json`、`session.json`、`transcript.json`、`log/journal.jsonl`、
`.state/meta.json`、そして `$FREEHAND_HOME/trace/` の呼び出しトレース。`freehand` と `tokencode` は互いのセッションを
引き継げ、FreeHand のトレースリーダーは `tokencode` が記録したすべてのリクエストを再構築できます。両者は同じ
`config.json` の設定、接続プロファイル、信頼済みフォルダー、hooks、skills、MCP サーバー一覧を読み、`auth.json` の
サインイン情報と保存済みキーを共有します（ChatGPT トークンは期限切れに先に気づいた側が更新します）。コマンドを案内する
メッセージでは、FreeHand が `freehand` と書くところを `tokencode`（例：`tokencode login`）と書きます。

独自の追加が 1 つあります。`TOKENCODE_API_KEY` を設定すると、セッションはサービス固有の変数（`OPENAI_API_KEY` など）や
保存済みのキーよりもこのキーを優先して送信するため、他のツールがシェルに設定したキーに邪魔されません。

## 移植済みの機能

- 実行ループとすべての停止条件（最大ターン数、最大費用、コンテキスト満杯、拒否、使用量上限、3 回連続の空応答）、
  リクエスト・ストリーム・接続の各層でのリトライとバックオフ、HTTP 400 の修復（対になっていないツール呼び出し、
  拒否された画像、拒否された推論、拒否されたトランスクリプト編集を最後に受理された状態へ戻す）、ハーネスノートと
  ステータス行、ジャーナル、セッションロック、Ctrl-C。
- HTTP と SSE による 3 つのプロバイダー：OpenAI Responses、Anthropic Messages（公式 SDK のストリーミングヘルパーと
  同じ挙動で直接実装）、OpenAI 互換の Chat Completions。各ベンダー固有の差異にも対応。
- コンパクション、呼び出しトレース、進捗リマインダー、シェル環境ポリシー、ユーザー hooks、価格と費用。
- セッション最初のメッセージのコンテキスト：環境、`AGENTS.md`、skills、MCP サーバー、フォルダーの信頼。
- stdio と streamable HTTP の MCP クライアント。永続的な stdio サーバーは、0600 の Unix ソケット上のバックグラウンド
  デーモンが保持します。ユーザーコマンドはライブラリとして提供。
- ChatGPT サインイン（ループバックコールバック付き PKCE、更新、失効）と API キーの保存、接続プロファイル、
  モデルキャッシュとカタログ同期、セッションの Markdown / HTML 書き出し、トレースリーダー、使用量統計。

`PORTING.tsv` には FreeHand の全モジュールについて、状況と未対応の内容を記載しています。

## FreeHand との照合

`tests/differential/diff.py` は、スクリプトどおりに応答する同じモデル API（FreeHand 自身のフェイク）に対して FreeHand と
`tokencode` を実行し、すべてのリクエスト、トランスクリプト、`meta.json`、ジャーナル、終了コード、stdout、`--json`
イベントを比較します。両者でセッションを交互に引き継ぐことや、`tokencode` のトレースを FreeHand のリーダーで検査する
ことも行います。1 つのシナリオは `tokencode` 単体ですべてのコマンド群を通します：最初のメッセージに skill と MCP
サーバー、`tokencode mcp call` によるツール呼び出し、続いてそのセッションに対する `sessions`、`trace --verify`、`stats`。

```
cargo build && cargo test      # 単体テスト、およびフェイクの MCP・認証・モデルサーバーとゴールデン出力に対するテスト
python3 tests/differential/diff.py --freehand PATH/TO/FreeHand --python PATH/TO/venv/bin/python --tokencode target/debug/tokencode
FREEHAND=PATH/TO/venv/bin/freehand tests/differential/mcp_cmp.sh   # mcp と skills の出力をコマンドごとに比較
scripts/regen_golden.sh PATH/TO/venv/bin/freehand && git diff tests/golden   # ゴールデンが FreeHand と一致したまま
python3 scripts/gen_pricing.py --check                             # 価格表が FreeHand と一致したまま
```

Python には FreeHand がインストールされている必要があります（`uv pip install -e PATH/TO/FreeHand`）。

## ベンチマーク

2026 年 12 月、各タスク 1 回。TokenCode と FreeHand 0.1.1 は同じホスト・同じモデル・同じゲートウェイで計測し、最後の列は FreeHand が公表した結果です。

| Benchmark | TokenCode, run here | FreeHand, run here | FreeHand, published |
|---|---|---|---|
| Model | gpt-6.2-astra | gpt-6.2-astra | GPT-6-astra |
| Terminal-Bench 4, 63 tasks | **60.3%** | 57.1% | 57.1% |
| Agents' Last Exam, 71 tasks | **0.760** | 0.739 | 67.5% (105 tasks) |
| AutomationBench, 600 tasks | **55.2%** | 54.7% | 49.5% |
| Terminal-Bench Science, 70 tasks | **72.9%** | 70.0% | 63.8% |

ここで計測した 2 つの差は、どのベンチマークでも実行ごとのばらつきの範囲内です。モデルごとの TokenCode の結果（– は未実施）：

| TokenCode with | Terminal-Bench 4 | Agents' Last Exam | AutomationBench | Terminal-Bench Science |
|---|---|---|---|---|
| gpt-6.3-astra | **69.8%** | **0.776** | – | – |
| gpt-6.2-astra | 60.3% | 0.760 | **55.2%** | **72.9%** |
| gpt-6-astra | 55.6% | 0.680 | – | – |
| gpt-6.2-sol | 52.4% | 0.720 | – | – |
| gpt-6.1-sol | 46.0% | 0.664 | – | – |
| DeepSeek 4.1 Flash | 28.6% | 0.691 | – | – |

太字は、1 つ目の表では各行、2 つ目の表では各列の最良の結果です。

手法、コスト、タスクごとの差、注意点は [BENCHMARKS.md](BENCHMARKS.md)（英語）にあります。

## ビルド

```
cargo build --release
cargo zigbuild --release --target aarch64-unknown-linux-musl   # 静的リンク、OpenSSL 不要：約 5.0 MB
cargo zigbuild --release --target x86_64-unknown-linux-musl    # 約 5.6 MB
```

### macOS アプリ

`desktop/macos/` はネイティブの macOS アプリで、Web UI を 1 つのウィンドウに収めます。`tokencode` バイナリを同梱し、
起動時に空いているローカルポートで `tokencode web` を開始し、終了時に停止します。コマンドラインと同じ `~/.freehand`
を読むため、セッション、サインイン、設定は共通です。

フォルダーの選択、ファイルの保存、アップロードはシステムのパネルを使い、外部リンクは既定のブラウザーで開き、
返信の完了時に通知を出せます。メニューはシステムの言語に応じて英語または中国語です：⌘N 新規セッション、
⌘O フォルダーを開く、⌘, 設定、⌘K 検索とコマンド、⌘B サイドバー、⌘F セッション内検索、TokenCode › Restart Service。

```
desktop/macos/build.sh                                            # build/TokenCode.app を生成、アドホック署名
CODESIGN_IDENTITY="Developer ID Application: NAME (TEAMID)" desktop/macos/build.sh   # 配布用の署名
open desktop/macos/build/TokenCode.app
```

ビルドには macOS 12 以降、Xcode コマンドラインツール、Rust が必要です。アドホック署名はビルドした Mac でのみ
使えます。他の人に渡すアプリには Developer ID 署名と Apple の公証が必要です。

## ライセンス

MIT（`LICENSE` を参照）。TokenCode は FreeHand（© Microsoft Corporation）から派生しており、その MIT ライセンスは
`LICENSE-FreeHand` に収めています。`src/prompt.md` は FreeHand のシステムプロンプトそのままです。
