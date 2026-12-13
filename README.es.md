# TokenCode

[English](README.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) · [한국어](README.ko.md) · [Español](README.es.md) · [Français](README.fr.md)

Un agente de programación para la terminal escrito en Rust: un bucle que envía la conversación al modelo, ejecuta las
llamadas a la herramienta `bash` que este hace y añade los resultados. Es la implementación en Rust de
[FreeHand](https://github.com/microsoft/FreeHand) (MIT), de Microsoft, y se compila en un único binario estático de unos
5 MB, de modo que un sandbox no necesita Python para ejecutarlo.

`tokencode` abre la sesión interactiva en la terminal, `tokencode -p` funciona sin interfaz y `tokencode web` sirve la
interfaz web en un navegador. El servidor en segundo plano para la aplicación de escritorio, los comandos `doctor`, `gc`,
`update` y `check`, y la intervención a mitad de turno por WebSocket aún no están portados; `PORTING.tsv` recoge el estado
de cada módulo de FreeHand.

```
tokencode                           # la sesión interactiva (`tokencode "task"` envía un primer mensaje; -c, --resume)
tokencode -p "task"                 # una sesión nueva; la actividad va a stderr y la respuesta final a stdout
tokencode -p "task" --json          # un evento JSON por línea en stdout, terminando con una línea result
tokencode -c -p "next"              # el siguiente mensaje de la última sesión iniciada en este directorio
tokencode --resume ID -p "next"     # ... de una sesión por prefijo de ID; con --fork continúa en una copia
tokencode runtime                   # modo contenedor: ejecuta la sesión preparada en $FREEHAND_SESSION
```

`--model`, `--effort`, `--provider {openai-responses,anthropic,openai-chat}`, `--api-base` y `--api-key-env` funcionan
como en `freehand`. Los comandos relacionados con las sesiones también, y todos aceptan `--help`:

```
tokencode login [SERVICE]           # iniciar sesión con ChatGPT o guardar una clave de API (openai, anthropic, openrouter, ...)
tokencode logout [SERVICE]          # cerrar sesión (revocando el token de actualización) u olvidar una clave guardada
tokencode status                    # quién ha iniciado sesión, qué claves hay y qué usan las sesiones nuevas
tokencode models [--sync]           # los modelos del proveedor; --sync toma precios y ventanas de un catálogo
tokencode sessions [list|export|rm] # las sesiones de aquí (--all para todas); exporta a Markdown o --html
tokencode trace [ID] [--verify]     # las llamadas al modelo de una sesión, reconstruidas desde su traza
tokencode stats [--by-model]        # uso de tokens y su coste a precios de API (FreeHand, Codex, Claude Code)
tokencode mcp [list|add|remove|tools|call]
tokencode skills                    # las skills de las que se informa a una sesión iniciada aquí
```

## Compatible con FreeHand

`tokencode` guarda sus sesiones donde lo hace FreeHand, en `$FREEHAND_HOME/sessions/` (por defecto `~/.freehand`), con los
mismos archivos escritos del mismo modo: `prompt.md`, `config.json`, `session.json`, `transcript.json`,
`log/journal.jsonl`, `.state/meta.json` y la traza de llamadas en `$FREEHAND_HOME/trace/`. `freehand` y `tokencode` pueden
continuar las sesiones del otro, y el lector de trazas de FreeHand reconstruye cada petición que `tokencode` registró.
Ambos leen los mismos ajustes de `config.json`, perfiles de conexión, carpetas de confianza, hooks, skills y lista de
servidores MCP, y comparten el inicio de sesión y las claves guardadas en `auth.json` (el token de ChatGPT lo renueva el
primero de los dos que lo encuentra caducado). Los mensajes que remiten a un comando nombran `tokencode`
(`tokencode login`) donde FreeHand nombra `freehand`.

Una adición propia: si `TOKENCODE_API_KEY` está definida, la sesión envía esa clave en lugar de la variable propia del
servicio (como `OPENAI_API_KEY`) o de una clave guardada, de modo que una clave que otra herramienta dejó en tu shell no
estorba.

## Qué está portado

- El bucle de ejecución con todas las condiciones de parada (turnos máximos, coste máximo, contexto lleno, negativa,
  límite de uso, tres respuestas vacías), reintentos y espera en las capas de petición, flujo y conexión, las reparaciones
  de HTTP 400 (llamadas a herramientas sin pareja, imágenes rechazadas, razonamiento rechazado, una edición de la
  transcripción rechazada que se revierte a la última aceptada), las notas del arnés y la línea de estado, el diario, el
  bloqueo de sesión y Ctrl-C.
- Los tres proveedores sobre HTTP y eventos enviados por el servidor: OpenAI Responses, Anthropic Messages (hablado
  directamente, como lo hace el ayudante de streaming del SDK oficial) y Chat Completions compatible con OpenAI, con las
  particularidades de cada proveedor.
- Compactación, traza de llamadas, recordatorios de progreso, política de entorno del shell, hooks de usuario, precios y
  costes.
- El contexto del primer mensaje de una sesión: entorno, archivos `AGENTS.md`, skills, servidores MCP, confianza en carpetas.
- El cliente MCP sobre stdio y HTTP streamable, con servidores stdio persistentes mantenidos por un demonio en segundo
  plano sobre un socket Unix con permisos 0600; los comandos de usuario, como biblioteca.
- Inicio de sesión con ChatGPT (PKCE con retorno por loopback, renovación, revocación) y claves de API guardadas, perfiles
  de conexión, caché de modelos y sincronización con el catálogo, exportación de sesiones a Markdown y HTML, lector de
  trazas y estadísticas de uso.

`PORTING.tsv` enumera cada módulo de FreeHand con su estado y lo que queda fuera.

## Verificación frente a FreeHand

`tests/differential/diff.py` ejecuta FreeHand y `tokencode` contra la misma API de modelo guionizada (los servidores
falsos del propio FreeHand) y compara cada petición, la transcripción, `meta.json`, el diario, el código de salida, stdout
y los eventos de `--json`; además continúa sesiones alternando entre ambos y comprueba la traza de `tokencode` con el
lector de FreeHand. Un escenario ejecuta solo `tokencode` por todas las familias de comandos: una skill y un servidor MCP
en el primer mensaje, una llamada a herramienta con `tokencode mcp call`, y después `sessions`, `trace --verify` y `stats`
sobre esa sesión.

```
cargo build && cargo test      # pruebas unitarias, y tokencode contra servidores falsos de MCP, autenticación y modelo, y salidas de referencia
python3 tests/differential/diff.py --freehand PATH/TO/FreeHand --python PATH/TO/venv/bin/python --tokencode target/debug/tokencode
FREEHAND=PATH/TO/venv/bin/freehand tests/differential/mcp_cmp.sh   # salida de mcp y skills, comando a comando
scripts/regen_golden.sh PATH/TO/venv/bin/freehand && git diff tests/golden   # las salidas de referencia siguen siendo las de FreeHand
python3 scripts/gen_pricing.py --check                             # la tabla de precios sigue siendo la de FreeHand
```

El Python debe tener FreeHand instalado (`uv pip install -e PATH/TO/FreeHand`).

## Benchmarks

Diciembre de 2026, un intento por tarea. TokenCode y FreeHand 0.1.1 se ejecutaron en el mismo equipo, modelo y gateway; la última columna es lo que publicó FreeHand.

| Benchmark | TokenCode, run here | FreeHand, run here | FreeHand, published |
|---|---|---|---|
| Model | gpt-6.2-astra | gpt-6.2-astra | GPT-6-astra |
| Terminal-Bench 4, 63 tasks | **60.3%** | 57.1% | 57.1% |
| Agents' Last Exam, 71 tasks | **0.760** | 0.739 | 67.5% (105 tasks) |
| AutomationBench, 600 tasks | **55.2%** | 54.7% | 49.5% |
| Terminal-Bench Science, 70 tasks | **72.9%** | 70.0% | 63.8% |

Las dos ejecuciones propias quedan dentro de la variación entre ejecuciones en todos los benchmarks. TokenCode con cada modelo (– significa no ejecutado):

| TokenCode with | Terminal-Bench 4 | Agents' Last Exam | AutomationBench | Terminal-Bench Science |
|---|---|---|---|---|
| gpt-6.3-astra | **69.8%** | **0.776** | – | – |
| gpt-6.2-astra | 60.3% | 0.760 | **55.2%** | **72.9%** |
| gpt-6-astra | 55.6% | 0.680 | – | – |
| gpt-6.2-sol | 52.4% | 0.720 | – | – |
| gpt-6.1-sol | 46.0% | 0.664 | – | – |
| DeepSeek 4.1 Flash | 28.6% | 0.691 | – | – |

En negrita, el mejor resultado de cada fila de la primera tabla y de cada columna de la segunda.

[BENCHMARKS.md](BENCHMARKS.md) (en inglés) describe el método, los costes, las diferencias por tarea y las salvedades.

## Compilación

```
cargo build --release
cargo zigbuild --release --target aarch64-unknown-linux-musl   # estático, sin OpenSSL: unos 5,0 MB
cargo zigbuild --release --target x86_64-unknown-linux-musl    # unos 5,6 MB
```

### Aplicación para macOS

`desktop/macos/` es una aplicación nativa de macOS: una ventana alrededor de la interfaz web. Lleva su propio binario
`tokencode`, inicia `tokencode web` en un puerto local libre al abrirse y lo detiene al salir. Lee el mismo `~/.freehand`
que la línea de comandos, así que las sesiones, el inicio de sesión y los ajustes son compartidos.

Elegir una carpeta, guardar un archivo y subir archivos usan los paneles del sistema, los enlaces a otros sitios se
abren en el navegador predeterminado y una respuesta terminada puede enviar una notificación. Los menús están en inglés
o en chino según el idioma del sistema: ⌘N nueva sesión, ⌘O abrir carpeta, ⌘, ajustes, ⌘K búsqueda y comandos,
⌘B barra lateral, ⌘F buscar en la sesión y TokenCode › Restart Service.

```
desktop/macos/build.sh                                            # genera build/TokenCode.app, firma ad hoc
CODESIGN_IDENTITY="Developer ID Application: NAME (TEAMID)" desktop/macos/build.sh   # firmada para distribuir
open desktop/macos/build/TokenCode.app
```

La compilación necesita macOS 12 o posterior, las herramientas de línea de comandos de Xcode y Rust. La firma ad hoc
basta en el Mac que compiló la aplicación; una aplicación que se entrega a otras personas necesita una firma
Developer ID y la notarización de Apple.

## Licencia

MIT, véase `LICENSE`. TokenCode deriva de FreeHand, © Microsoft Corporation, cuya licencia MIT se conserva en
`LICENSE-FreeHand`; `src/prompt.md` es el prompt de sistema de FreeHand, sin cambios.
