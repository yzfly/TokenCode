# TokenCode

[English](README.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) · [한국어](README.ko.md) · [Español](README.es.md) · [Français](README.fr.md)

Rust로 작성한 터미널 코딩 에이전트입니다. 대화를 모델에 보내고, 모델이 요청한 `bash` 도구 호출을 실행하고, 결과를
대화에 덧붙이는 하나의 루프로 동작합니다. Microsoft [FreeHand](https://github.com/microsoft/FreeHand)(MIT)의 Rust
구현이며 약 5 MB의 정적 바이너리 하나로 빌드되므로, 샌드박스에 Python이 없어도 실행됩니다.

`tokencode`는 터미널에서 대화형 세션을 열고, `tokencode -p`는 헤드리스로 실행되며, `tokencode web`은 브라우저에서 웹
인터페이스를 제공합니다. 데스크톱 앱용 백그라운드 서버, `doctor`·`gc`·`update`·`check` 명령, WebSocket을 통한 실행 중
개입은 아직 이식되지 않았습니다. FreeHand 각 모듈의 상태는 `PORTING.tsv`에 있습니다.

```
tokencode                           # 대화형 세션 (`tokencode "task"`는 첫 메시지를 보냄. -c, --resume도 가능)
tokencode -p "task"                 # 새 세션. 진행 상황은 stderr, 최종 답변은 stdout
tokencode -p "task" --json          # stdout에 한 줄당 JSON 이벤트 하나, 마지막은 result 줄
tokencode -c -p "next"              # 이 디렉터리에서 가장 최근에 시작한 세션의 다음 메시지
tokencode --resume ID -p "next"     # ID 접두사로 세션 지정. --fork를 붙이면 복사본에서 계속
tokencode runtime                   # 컨테이너 모드: $FREEHAND_SESSION에 준비된 세션 실행
```

`--model`, `--effort`, `--provider {openai-responses,anthropic,openai-chat}`, `--api-base`, `--api-key-env`는
`freehand`와 같은 방식으로 동작합니다. 세션 관련 명령도 `freehand`와 같으며 모두 `--help`를 지원합니다.

```
tokencode login [SERVICE]           # ChatGPT로 로그인하거나 API 키 저장(openai, anthropic, openrouter 등)
tokencode logout [SERVICE]          # 로그아웃(리프레시 토큰 폐기) 또는 저장된 키 삭제
tokencode status                    # 로그인 상태, 보유한 키, 새 세션이 사용하는 설정
tokencode models [--sync]           # 제공자의 모델 목록. --sync는 카탈로그에서 가격과 윈도를 가져옴
tokencode sessions [list|export|rm] # 이 디렉터리의 세션(--all은 전체). Markdown 또는 --html로 내보내기
tokencode trace [ID] [--verify]     # 호출 트레이스로 세션의 모델 호출을 재구성
tokencode stats [--by-model]        # 토큰 사용량과 API 가격 기준 비용(FreeHand, Codex, Claude Code)
tokencode mcp [list|add|remove|tools|call]
tokencode skills                    # 여기서 시작한 세션에 안내되는 skills
```

## FreeHand와의 호환

`tokencode`는 세션을 FreeHand와 같은 위치인 `$FREEHAND_HOME/sessions/`(기본값 `~/.freehand`)에 같은 파일을 같은
방식으로 저장합니다: `prompt.md`, `config.json`, `session.json`, `transcript.json`, `log/journal.jsonl`,
`.state/meta.json`, 그리고 `$FREEHAND_HOME/trace/`의 호출 트레이스. `freehand`와 `tokencode`는 서로의 세션을 이어갈
수 있고, FreeHand의 트레이스 리더는 `tokencode`가 기록한 모든 요청을 재구성합니다. 둘은 같은 `config.json` 설정,
연결 프로필, 신뢰 폴더, hooks, skills, MCP 서버 목록을 읽고 `auth.json`의 로그인 정보와 저장된 키를 공유합니다
(ChatGPT 토큰은 만료를 먼저 발견한 쪽이 갱신합니다). 명령을 안내하는 메시지에서 FreeHand가 `freehand`라고 쓰는
곳에는 `tokencode`(예: `tokencode login`)가 쓰입니다.

자체 추가 사항이 하나 있습니다. `TOKENCODE_API_KEY`를 설정하면 세션은 서비스 고유 변수(`OPENAI_API_KEY` 등)나
저장된 키 대신 이 키를 보내므로, 다른 도구가 셸에 설정한 키가 방해하지 않습니다.

## 이식된 기능

- 실행 루프와 모든 중단 조건(최대 턴, 최대 비용, 컨텍스트 가득 참, 거부, 사용량 한도, 세 번 연속 빈 응답), 요청·스트림·
  연결 계층의 재시도와 백오프, HTTP 400 복구(짝이 맞지 않는 도구 호출, 거부된 이미지, 거부된 추론, 거부된 대화
  편집을 마지막으로 수락된 상태로 되돌리기), 하니스 노트와 상태 줄, 저널, 세션 잠금, Ctrl-C.
- HTTP와 SSE 기반의 세 가지 제공자: OpenAI Responses, Anthropic Messages(공식 SDK의 스트리밍 헬퍼와 같은 방식으로
  직접 구현), OpenAI 호환 Chat Completions. 벤더별 차이도 처리합니다.
- 컴팩션, 호출 트레이스, 진행 알림, 셸 환경 정책, 사용자 hooks, 가격과 비용.
- 세션 첫 메시지의 컨텍스트: 환경, `AGENTS.md` 파일, skills, MCP 서버, 폴더 신뢰.
- stdio와 streamable HTTP MCP 클라이언트. 지속형 stdio 서버는 0600 권한의 Unix 소켓을 쓰는 백그라운드 데몬이
  유지합니다. 사용자 명령은 라이브러리로 제공됩니다.
- ChatGPT 로그인(루프백 콜백을 쓰는 PKCE, 갱신, 폐기)과 API 키 저장, 연결 프로필, 모델 캐시와 카탈로그 동기화,
  세션의 Markdown·HTML 내보내기, 트레이스 리더, 사용량 통계.

`PORTING.tsv`에는 FreeHand의 모든 모듈과 그 상태, 빠진 내용이 정리되어 있습니다.

## FreeHand와 대조 검증

`tests/differential/diff.py`는 스크립트대로 응답하는 같은 모델 API(FreeHand 자체의 페이크)에 FreeHand와 `tokencode`를
실행하고 모든 요청, 트랜스크립트, `meta.json`, 저널, 종료 코드, stdout, `--json` 이벤트를 비교합니다. 두 구현이
세션을 번갈아 이어가는지도 확인하고, `tokencode`의 호출 트레이스를 FreeHand의 리더로 검사합니다. 한 시나리오는
`tokencode`만으로 모든 명령군을 거칩니다: 첫 메시지의 skill과 MCP 서버, `tokencode mcp call`을 통한 도구 호출, 이어서
그 세션에 대한 `sessions`, `trace --verify`, `stats`.

```
cargo build && cargo test      # 단위 테스트, 그리고 페이크 MCP·인증·모델 서버와 골든 출력에 대한 테스트
python3 tests/differential/diff.py --freehand PATH/TO/FreeHand --python PATH/TO/venv/bin/python --tokencode target/debug/tokencode
FREEHAND=PATH/TO/venv/bin/freehand tests/differential/mcp_cmp.sh   # mcp와 skills 출력을 명령별로 비교
scripts/regen_golden.sh PATH/TO/venv/bin/freehand && git diff tests/golden   # 골든이 여전히 FreeHand와 일치
python3 scripts/gen_pricing.py --check                             # 가격표가 여전히 FreeHand와 일치
```

사용하는 Python에는 FreeHand가 설치되어 있어야 합니다(`uv pip install -e PATH/TO/FreeHand`).

## 벤치마크

2026년 12월, 작업당 1회 실행. TokenCode와 FreeHand 0.1.1은 같은 호스트, 같은 모델, 같은 게이트웨이에서 측정했고, 마지막 열은 FreeHand가 공개한 결과입니다.

| Benchmark | TokenCode, run here | FreeHand, run here | FreeHand, published |
|---|---|---|---|
| Model | gpt-6.2-astra | gpt-6.2-astra | GPT-6-astra |
| Terminal-Bench 4, 63 tasks | **60.3%** | 57.1% | 57.1% |
| Agents' Last Exam, 71 tasks | **0.760** | 0.739 | 67.5% (105 tasks) |
| AutomationBench, 600 tasks | **55.2%** | 54.7% | 49.5% |
| Terminal-Bench Science, 70 tasks | **72.9%** | 70.0% | 63.8% |

여기서 측정한 두 결과의 차이는 모든 벤치마크에서 실행 간 편차 범위 안에 있습니다. 모델별 TokenCode 결과(–는 실행하지 않음):

| TokenCode with | Terminal-Bench 4 | Agents' Last Exam | AutomationBench | Terminal-Bench Science |
|---|---|---|---|---|
| gpt-6.3-astra | **69.8%** | **0.776** | – | – |
| gpt-6.2-astra | 60.3% | 0.760 | **55.2%** | **72.9%** |
| gpt-6-astra | 55.6% | 0.680 | – | – |
| gpt-6.2-sol | 52.4% | 0.720 | – | – |
| gpt-6.1-sol | 46.0% | 0.664 | – | – |
| DeepSeek 4.1 Flash | 28.6% | 0.691 | – | – |

굵은 글씨는 첫 번째 표에서는 각 행, 두 번째 표에서는 각 열의 최고 결과입니다.

방법, 비용, 작업별 차이와 주의 사항은 [BENCHMARKS.md](BENCHMARKS.md)(영어)에 있습니다.

## 빌드

```
cargo build --release
cargo zigbuild --release --target aarch64-unknown-linux-musl   # 정적 링크, OpenSSL 없음: 약 5.0 MB
cargo zigbuild --release --target x86_64-unknown-linux-musl    # 약 5.6 MB
```

### macOS 앱

`desktop/macos/`는 네이티브 macOS 앱으로, 웹 인터페이스를 창 하나에 담습니다. `tokencode` 바이너리를 함께 담고 있으며,
열릴 때 비어 있는 로컬 포트에서 `tokencode web`을 시작하고 종료할 때 함께 끕니다. 명령줄과 같은 `~/.freehand`를
읽으므로 세션, 로그인, 설정을 공유합니다.

폴더 선택, 파일 저장, 업로드는 시스템 패널을 쓰고, 외부 링크는 기본 브라우저에서 열리며, 응답이 끝나면 알림을
보낼 수 있습니다. 메뉴는 시스템 언어에 따라 영어 또는 중국어입니다: ⌘N 새 세션, ⌘O 폴더 열기, ⌘, 설정,
⌘K 검색과 명령, ⌘B 사이드바, ⌘F 세션에서 찾기, TokenCode › Restart Service.

```
desktop/macos/build.sh                                            # build/TokenCode.app 생성, 임시 서명
CODESIGN_IDENTITY="Developer ID Application: NAME (TEAMID)" desktop/macos/build.sh   # 배포용 서명
open desktop/macos/build/TokenCode.app
```

빌드에는 macOS 12 이상, Xcode 명령줄 도구, Rust가 필요합니다. 임시 서명은 앱을 빌드한 Mac에서만 충분합니다.
다른 사람에게 주는 앱에는 Developer ID 서명과 Apple 공증이 필요합니다.

## 라이선스

MIT이며 `LICENSE`를 참고하세요. TokenCode는 FreeHand(© Microsoft Corporation)에서 파생되었고, 그 MIT 라이선스는
`LICENSE-FreeHand`에 보관되어 있습니다. `src/prompt.md`는 FreeHand의 시스템 프롬프트 그대로입니다.
