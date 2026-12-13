# TokenCode

[English](README.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) · [한국어](README.ko.md) · [Español](README.es.md) · [Français](README.fr.md)

Un agent de programmation pour le terminal, écrit en Rust : une boucle qui envoie la conversation au modèle, exécute les
appels à l'outil `bash` qu'il émet et ajoute les résultats. C'est l'implémentation en Rust de
[FreeHand](https://github.com/microsoft/FreeHand) (MIT), de Microsoft ; elle se compile en un seul binaire statique
d'environ 3 Mo, si bien qu'un bac à sable n'a pas besoin de Python pour l'exécuter.

`tokencode` ouvre la session interactive dans le terminal, `tokencode -p` fonctionne sans interface et `tokencode web`
sert l'interface web dans un navigateur. Le serveur en arrière-plan pour l'application de bureau, les commandes `doctor`,
`gc`, `update` et `check`, ainsi que l'intervention en cours de tour par WebSocket ne sont pas encore portés ;
`PORTING.tsv` donne l'état de chaque module de FreeHand.

```
tokencode                           # la session interactive (`tokencode "task"` envoie un premier message ; -c, --resume)
tokencode -p "task"                 # une nouvelle session ; l'activité sur stderr, la réponse finale sur stdout
tokencode -p "task" --json          # un événement JSON par ligne sur stdout, terminé par une ligne result
tokencode -c -p "next"              # le message suivant de la dernière session lancée dans ce répertoire
tokencode --resume ID -p "next"     # ... d'une session par préfixe d'ID ; --fork pour continuer dans une copie
tokencode runtime                   # mode conteneur : exécute la session préparée dans $FREEHAND_SESSION
```

`--model`, `--effort`, `--provider {openai-responses,anthropic,openai-chat}`, `--api-base` et `--api-key-env`
fonctionnent comme dans `freehand`. Les commandes liées aux sessions aussi, et chacune accepte `--help` :

```
tokencode login [SERVICE]           # se connecter avec ChatGPT ou enregistrer une clé d'API (openai, anthropic, openrouter, ...)
tokencode logout [SERVICE]          # se déconnecter (en révoquant le jeton d'actualisation) ou oublier une clé enregistrée
tokencode status                    # qui est connecté, quelles clés existent, ce qu'utilisent les nouvelles sessions
tokencode models [--sync]           # les modèles du fournisseur ; --sync reprend prix et fenêtres d'un catalogue
tokencode sessions [list|export|rm] # les sessions d'ici (--all pour toutes) ; export en Markdown ou --html
tokencode trace [ID] [--verify]     # les appels au modèle d'une session, reconstruits depuis sa trace
tokencode stats [--by-model]        # consommation de jetons et coût aux prix de l'API (FreeHand, Codex, Claude Code)
tokencode mcp [list|add|remove|tools|call]
tokencode skills                    # les skills signalées à une session lancée ici
```

## Compatible avec FreeHand

`tokencode` conserve ses sessions au même endroit que FreeHand, dans `$FREEHAND_HOME/sessions/` (par défaut
`~/.freehand`), avec les mêmes fichiers écrits de la même façon : `prompt.md`, `config.json`, `session.json`,
`transcript.json`, `log/journal.jsonl`, `.state/meta.json`, et la trace des appels dans `$FREEHAND_HOME/trace/`.
`freehand` et `tokencode` peuvent reprendre les sessions l'un de l'autre, et le lecteur de traces de FreeHand reconstruit
chaque requête enregistrée par `tokencode`. Tous deux lisent les mêmes réglages de `config.json`, profils de connexion,
dossiers de confiance, hooks, skills et liste de serveurs MCP, et partagent la connexion et les clés enregistrées dans
`auth.json` (le jeton ChatGPT est renouvelé par le premier des deux qui le trouve expiré). Les messages qui renvoient à
une commande nomment `tokencode` (`tokencode login`) là où FreeHand nomme `freehand`.

Un ajout propre : lorsque `TOKENCODE_API_KEY` est définie, la session envoie cette clé à la place de la variable du
service (comme `OPENAI_API_KEY`) ou d'une clé enregistrée ; une clé qu'un autre outil a placée dans votre shell ne gêne
donc pas.

## Ce qui est porté

- La boucle d'exécution avec toutes ses conditions d'arrêt (nombre maximal de tours, coût maximal, contexte plein, refus,
  limite d'utilisation, trois réponses vides), les nouvelles tentatives et l'attente aux niveaux requête, flux et
  connexion, les réparations des erreurs HTTP 400 (appels d'outil non appariés, images refusées, raisonnement refusé,
  modification de la transcription refusée et ramenée à la dernière acceptée), les notes du harnais et la ligne d'état,
  le journal, le verrou de session et Ctrl-C.
- Les trois fournisseurs en HTTP et événements envoyés par le serveur : OpenAI Responses, Anthropic Messages (parlé
  directement, comme le fait l'assistant de streaming du SDK officiel) et Chat Completions compatible OpenAI, avec les
  particularités de chaque fournisseur.
- La compaction, la trace des appels, les rappels de progression, la politique d'environnement du shell, les hooks
  utilisateur, les prix et les coûts.
- Le contexte du premier message d'une session : environnement, fichiers `AGENTS.md`, skills, serveurs MCP, confiance
  accordée aux dossiers.
- Le client MCP sur stdio et HTTP streamable, avec des serveurs stdio persistants maintenus par un démon en arrière-plan
  sur un socket Unix en 0600 ; les commandes utilisateur sous forme de bibliothèque.
- La connexion avec ChatGPT (PKCE avec retour en loopback, renouvellement, révocation) et les clés d'API enregistrées, les
  profils de connexion, le cache des modèles et la synchronisation du catalogue, l'export des sessions en Markdown et
  HTML, le lecteur de traces et les statistiques d'utilisation.

`PORTING.tsv` recense chaque module de FreeHand avec son état et ce qui est laissé de côté.

## Vérification par rapport à FreeHand

`tests/differential/diff.py` exécute FreeHand et `tokencode` face à la même API de modèle scénarisée (les faux serveurs
de FreeHand lui-même) et compare chaque requête, la transcription, `meta.json`, le journal, le code de sortie, stdout et
les événements `--json` ; il poursuit aussi des sessions en alternant entre les deux et vérifie la trace de `tokencode`
avec le lecteur de FreeHand. Un scénario fait passer `tokencode` seul par toutes les familles de commandes : une skill et
un serveur MCP dans le premier message, un appel d'outil via `tokencode mcp call`, puis `sessions`, `trace --verify` et
`stats` sur cette session.

```
cargo build && cargo test      # tests unitaires, et tokencode face à de faux serveurs MCP, d'authentification et de modèle, et aux sorties de référence
python3 tests/differential/diff.py --freehand PATH/TO/FreeHand --python PATH/TO/venv/bin/python --tokencode target/debug/tokencode
FREEHAND=PATH/TO/venv/bin/freehand tests/differential/mcp_cmp.sh   # sortie de mcp et skills, commande par commande
scripts/regen_golden.sh PATH/TO/venv/bin/freehand && git diff tests/golden   # les sorties de référence sont toujours celles de FreeHand
python3 scripts/gen_pricing.py --check                             # la table des prix est toujours celle de FreeHand
```

Le Python utilisé doit avoir FreeHand installé (`uv pip install -e PATH/TO/FreeHand`).

## Benchmarks

Décembre 2026, un essai par tâche. TokenCode et FreeHand 0.1.1 ont tourné sur la même machine, le même modèle et la même passerelle ; la dernière colonne reprend les résultats publiés par FreeHand.

| Benchmark | TokenCode, run here | FreeHand, run here | FreeHand, published |
|---|---|---|---|
| Model | gpt-6.2-astra | gpt-6.2-astra | GPT-6-astra |
| Terminal-Bench 4, 63 tasks | **60.3%** | 57.1% | 57.1% |
| Agents' Last Exam, 71 tasks | **0.760** | 0.739 | 67.5% (105 tasks) |
| AutomationBench, 600 tasks | **55.2%** | 54.7% | 49.5% |
| Terminal-Bench Science, 70 tasks | **72.9%** | 70.0% | 63.8% |

Les deux mesures faites ici restent, sur chaque benchmark, dans la variation d'une exécution à l'autre. TokenCode avec chaque modèle (– signifie non exécuté) :

| TokenCode with | Terminal-Bench 4 | Agents' Last Exam | AutomationBench | Terminal-Bench Science |
|---|---|---|---|---|
| gpt-6.3-astra | **69.8%** | **0.776** | – | – |
| gpt-6.2-astra | 60.3% | 0.760 | **55.2%** | **72.9%** |
| gpt-6-astra | 55.6% | 0.680 | – | – |
| gpt-6.2-sol | 52.4% | 0.720 | – | – |
| gpt-6.1-sol | 46.0% | 0.664 | – | – |
| DeepSeek 4.1 Flash | 28.6% | 0.691 | – | – |

En gras, le meilleur résultat de chaque ligne du premier tableau et de chaque colonne du second.

[BENCHMARKS.md](BENCHMARKS.md) (en anglais) détaille la méthode, les coûts, les écarts tâche par tâche et les réserves.

## Compilation

```
cargo build --release
cargo zigbuild --release --target aarch64-unknown-linux-musl   # statique, sans OpenSSL : environ 2,7 Mo
cargo zigbuild --release --target x86_64-unknown-linux-musl    # environ 3,1 Mo
```

### Application macOS

`desktop/macos/` est une application macOS native : une fenêtre autour de l'interface web. Elle embarque son propre
binaire `tokencode`, lance `tokencode web` sur un port local libre à l'ouverture et l'arrête à la fermeture. Elle lit le
même `~/.freehand` que la ligne de commande : sessions, connexion et réglages sont partagés.

Le choix d'un dossier, l'enregistrement d'un fichier et l'envoi de fichiers passent par les panneaux du système, les
liens vers d'autres sites s'ouvrent dans le navigateur par défaut et une réponse terminée peut envoyer une notification.
Les menus sont en anglais ou en chinois selon la langue du système : ⌘N nouvelle session, ⌘O ouvrir un dossier,
⌘, réglages, ⌘K recherche et commandes, ⌘B barre latérale, ⌘F rechercher dans la session et
TokenCode › Restart Service.

```
desktop/macos/build.sh                                            # produit build/TokenCode.app, signature ad hoc
CODESIGN_IDENTITY="Developer ID Application: NAME (TEAMID)" desktop/macos/build.sh   # signée pour la distribution
open desktop/macos/build/TokenCode.app
```

La compilation demande macOS 12 ou plus récent, les outils en ligne de commande Xcode et Rust. La signature ad hoc
suffit sur le Mac qui a compilé l'application ; une application remise à d'autres personnes demande une signature
Developer ID et la notarisation d'Apple.

## Licence

MIT, voir `LICENSE`. TokenCode est dérivé de FreeHand, © Microsoft Corporation, dont la licence MIT est conservée dans
`LICENSE-FreeHand` ; `src/prompt.md` est le prompt système de FreeHand, inchangé.
