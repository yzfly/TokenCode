# TokenCode benchmarks

Measured 2026-12-04 to 2026-12-12 on one x86_64 host (8 vCPU, 15 GB, Docker) through one model gateway, one
attempt per task. The binary measured was built from an earlier commit of this port, before the interactive
terminal and the web interface were added, and was still named `mini`; benchmark runs use only the headless modes
(`-p` and `runtime`). The Harbor and Agents' Last Exam adapters used are not part of this repository. "Original" is
FreeHand 0.1.1 (Python) run on the same host, model and gateway.

TokenCode and the FreeHand original run here with the same model, and the results FreeHand published:

| Benchmark | TokenCode, run here | FreeHand, run here | FreeHand, published |
|---|---|---|---|
| Model | gpt-6.2-astra | gpt-6.2-astra | GPT-6-astra |
| Terminal-Bench 4, 63 tasks | **60.3%**, $1.30/task | 57.1%, $1.74/task | 57.1%, $3.12/task |
| Agents' Last Exam, 71 tasks | **0.760**, $0.99/task | 0.739, $0.99/task | 67.5% on 105 tasks, $1.92/task |
| AutomationBench, 600 tasks | **55.2%** (49.0% in the first run, see below) | 54.7%, $0.38/task | 49.5%, $0.56/task |
| Terminal-Bench Science, 70 tasks | **72.9%**, $3.15/task | 70.0%, $4.46/task | 63.8%, $7.71/task |

- Each task ran once, so the two run here are level on every benchmark within run-to-run variation.
- The published results used GPT-6-astra and FreeHand's price list at the time. Its Agents' Last Exam figure
  covers 105 tasks, including Windows, GPU and nested-virtualization ones, so it is not comparable with the 71 run
  here. With GPT-6-astra, TokenCode passed 55.6% of Terminal-Bench 4, one task below the published 57.1%.

TokenCode with each model (– means not run; the original was run with `gpt-6.2-astra` only). Bold marks the best
result in each row of the first table and each column of the second:

| TokenCode with | Terminal-Bench 4, 63 tasks | Agents' Last Exam, 71 tasks | AutomationBench, 600 tasks | Terminal-Bench Science, 70 tasks |
|---|---|---|---|---|
| gpt-6.3-astra | **69.8%**, about $1.75/task (converted) | **0.776**, about $1.51/task (converted) | – | – |
| gpt-6.2-astra | 60.3%, $1.30/task | 0.760, $0.99/task | **55.2%** | **72.9%**, $3.15/task |
| gpt-6-astra | 55.6%, $2.04/task | 0.680, $1.68/task | – | – |
| gpt-6.2-sol | 52.4%, $0.39/task | 0.720, $0.25/task | – | – |
| gpt-6.1-sol | 46.0%, $0.46/task | 0.664, $0.32/task | – | – |
| DeepSeek 4.1 Flash | 28.6%, about $0.24/task (converted) | 0.691, about $0.09/task (converted) | – | – |

"Converted" costs are computed from token counts because the agent's price table has no entry for that model; the
sections below give the rates used.

## Terminal-Bench 4 (Harbor 0.28, dataset 4.1.0)

| | TokenCode (Rust) | FreeHand original (Python) | FreeHand published |
|---|---|---|---|
| Model | gpt-6.2-astra | gpt-6.2-astra | GPT-6-astra |
| Tasks run | 63 | 63 | 63 |
| Valid trials | 63 | 61 | not stated |
| Passed | 38 | 36 | not stated |
| Pass rate | 60.3% | 57.1% | 57.1% |
| Total cost | $81.99 | $109.62 | not stated |
| Cost per task | $1.30 | $1.74 | $3.12 |

- The dataset has 66 tasks. The 3 that need a GPU were not run. Counting them as failures gives 57.6% for TokenCode
  and 54.5% for the original.
- On the 61 tasks valid for both, TokenCode passed 38 and the original 36. TokenCode alone passed `intrastat-meldung` and
  `react-lead-form`; the original passed no task that TokenCode failed.
- The original's 2 invalid trials are `medical-claims-processing` (declares an MCP server) and
  `cumulative-layout-shift` (declares skills). Its adapter supports neither, so Harbor refused to start them and
  they count as failures. TokenCode ran both and failed both.
- `live-database-cutover` asks for 16 CPUs and ran with `--override-cpus 8` for both agents.
- Each task ran once, so a 2-task gap is within run-to-run variation. The result supports "not worse than the
  original", not "better".
- The cost gap was not analysed. The published column comes from FreeHand's README and used a different model
  version and price list, so its cost is not comparable with the two measured columns.

### TokenCode with other models

Same adapter, host and settings as the gpt-6.2-astra run. gpt-6.2-sol finished 2026-12-06, gpt-6.1-sol 2026-12-07,
gpt-6-astra 2026-12-09, gpt-6.3-astra 2026-12-12.

| | TokenCode gpt-6.3-astra | TokenCode gpt-6.2-astra | TokenCode gpt-6-astra | TokenCode gpt-6.2-sol | TokenCode gpt-6.1-sol | TokenCode deepseek-flash | Original gpt-6.2-astra | Published GPT-6-astra |
|---|---|---|---|---|---|---|---|---|
| Tasks run | 63 | 63 | 63 | 63 | 63 | 63 | 63 | 63 |
| Valid trials | 63 | 63 | 63 | 63 | 63 | 63 | 61 | not stated |
| Passed | 44 | 38 | 35 | 33 | 29 | 18 | 36 | not stated |
| Pass rate | 69.8% | 60.3% | 55.6% | 52.4% | 46.0% | 28.6% | 57.1% | 57.1% |
| Total cost | about $110 (converted) | $81.99 | $128.78 | $24.59 | $28.85 | about $15.20 (converted) | $109.62 | not stated |
| Cost per task | about $1.75 | $1.30 | $2.04 | $0.39 | $0.46 | about $0.24 | $1.74 | $3.12 |
| Agent time per task | 16 min | about 14 min | 19 min | 15 min | 21 min | 66 min | about 14 min | not stated |

- `deepseek-flash` is DeepSeek 4.1 Flash on the gateway, finished 2026-12-09. The agent's price table has no entry
  for it, so its cost is converted from token counts at $0.15 in, $0.003 cached and $0.60 out per million: 1.88
  billion input tokens, nearly all cached, and 13.9 million output tokens.
- gpt-6.3-astra was added to the gateway on 2026-12-12. Neither the agent's price table nor the gateway catalog
  lists it yet, so its cost is converted from token counts at gpt-6.2-astra's prices: 57.9 million input tokens,
  52.3 million of them cached, and 1.1 million output tokens. The same conversion gives $74.62 for the
  gpt-6.2-astra run against its recorded $81.99, so the converted figure may be about 10% low. It ran with the
  same first message as the original; the gpt-6.2-astra run was earlier and its first message also carried the
  wall-clock date.
- gpt-6.3-astra against gpt-6.2-astra. Passed with gpt-6.3-astra only (7): `atrx-vep-crispr`,
  `biped-contact-dynamics`, `cumulative-layout-shift`, `formal-crypto`, `html-js-filter`, `ks-solver-cpp`,
  `production-planning`. Passed with gpt-6.2-astra only (1): `intrastat-meldung`.
- gpt-6.2-astra against gpt-6.2-sol. Passed with gpt-6.2-astra only (9): `ctr-optimization`, `embedding-drift-monitor`, `freecad-spring-clip`,
  `heat-pump-warranty`, `legacy-utility-triage`, `payments-pipeline-fix`, `react-lead-form`, `shadow-relay`,
  `uefi-bootkit`.
- Passed with gpt-6.2-sol only (4): `batched-eval-parity`, `cumulative-layout-shift`, `html-js-filter`,
  `ks-solver-cpp`.
- Each task ran once per model, so single-task differences are within run-to-run variation.

## Agents' Last Exam (v1.1, local Docker provider)

78 of the 122 tasks support the Docker provider. Each run covers the 71 of those that need no LLM judge, at 4 CPUs
and 8 GB per container, reasoning effort `high`, one attempt per task. The original ran through its own deployer
(written for this comparison), which starts it the same way as TokenCode; the two first messages differ only in the
working directory path, the date and the path of the MCP command.

| | TokenCode (Rust) | FreeHand original (Python) | FreeHand published |
|---|---|---|---|
| Model | gpt-6.2-astra | gpt-6.2-astra | GPT-6-astra |
| Tasks | 71 | 71 | 105 |
| Scored | 71 (no errors, no retries) | 71 (no errors) | not stated |
| Mean score | 0.760 | 0.739 | 67.5% |
| Tasks at 1.0 | 32 | 30 | not stated |
| Tasks at 0.0 | 9 | 11 | not stated |
| Total cost | $70.05 | $70.37 | not stated |
| Cost per task | $0.99 | $0.99 | $1.92 |

- 64 of the 71 tasks differ by less than 0.1 between the two agents. TokenCode is higher by 0.1 or more on 4
  (`chisel_verilog_alignment_seq_1` 1.00 vs 0.20, `sumo_urban_am_peak_calibration` 1.00 vs 0.00,
  `legal_ma_consistency_audit_01` 0.20 vs 0.00, `healthcare_tcga_luad_survival_kras` 1.00 vs 0.84) and the
  original on 3 (`gillespie_gene_regulatory_network` 0.89 vs 0.65, `k8s_payment_api_root_cause_analysis` 0.90 vs
  0.70, `cp_test_gen_1` 0.80 vs 0.70). Each task ran once, so the 0.021 gap in the mean is within run-to-run
  variation.
- The published result covers 105 tasks, including ones that need Windows, a GPU or nested virtualization, so it
  is not directly comparable with the measured columns.
- Task cards ask for 4 to 16 CPUs and 15 to 60 GB; the host allowed 4 CPUs and 8 GB per container.

### TokenCode with other models

| TokenCode with | Mean score (71 tasks) | Total cost | Cost per task |
|---|---|---|---|
| gpt-6.3-astra | 0.776 | about $107 (converted) | about $1.51 |
| gpt-6.2-astra | 0.760 | $70.05 | $0.99 |
| gpt-6.2-sol | 0.720 | $17.86 | $0.25 |
| deepseek-flash | 0.691 | about $6.08 (converted) | about $0.09 |
| gpt-6-astra | 0.680 | $119.33 | $1.68 |
| gpt-6.1-sol | 0.664 | $23.06 | $0.32 |
| FreeHand original, gpt-6.2-astra | 0.739 | $70.37 | $0.99 |
| FreeHand published, GPT-6-astra | 67.5% on 105 tasks | not stated | $1.92 |

- The gpt-6-astra and gpt-6.1-sol runs were interrupted on 2026-12-06 when the gateway budget ran out (HTTP 402).
  The tasks that made no model call (32 and 34) were rerun on 2026-12-07 and the rows merge both parts.
- Between gpt-6.2-astra and gpt-6.2-sol, 62 of the 71 tasks differ by less than 0.1. gpt-6.2-astra is higher by
  0.1 or more on 7 and gpt-6.2-sol on 2.
- gpt-6.3-astra finished 2026-12-12: 33 tasks at 1.0 and 8 at 0.0. Cost converted as under Terminal-Bench 4
  (59.9 million input tokens, 53.5 million cached, 0.9 million output). Against gpt-6.2-astra it is higher by 0.1
  or more on 7 tasks and lower on 3 (`go_game_reconstruction_1` 0.13 vs 1.00, `tcga_brca_deg_analysis` 0.00 vs
  1.00, `healthcare_tcga_luad_survival_kras` 0.84 vs 1.00). Each task ran once, so the 0.016 gap in the mean is
  within run-to-run variation.
- deepseek-flash (DeepSeek 4.1 Flash on the gateway) finished 2026-12-10: 28 tasks at 1.0 and 10 at 0.0. Its cost
  is converted from token counts at the rates given under Terminal-Bench 4: 484.9 million input tokens, 479.2
  million of them cached, and 6.3 million output tokens. Agent and scoring time was 38.6 hours in total.

## AutomationBench (1.0.6, 600 public tasks)

Run 2026-12-06 and 2026-12-07 under Harbor 0.28 with the third-party port `Osmosis-AI/automationbench-harbor`
v1.0.1, because Zapier's own runner calls a model directly and cannot host an agent. The grading code in the port
is byte-identical to upstream. 4 tasks at a time, one attempt per task.

| | TokenCode (Rust) | FreeHand original (Python) | FreeHand published |
|---|---|---|---|
| Model | gpt-6.2-astra | gpt-6.2-astra | GPT-6-astra |
| Tasks | 600 (no errors) | 600 (no errors) | 600 |
| Passed (all assertions) | 294 | 328 | not stated |
| Pass rate | 49.0% | 54.7% | 49.5% |
| Mean partial credit | 0.805 | 0.870 | not stated |
| Total cost | $167.84 | $230.67 | not stated |
| Cost per task | $0.28 | $0.38 | $0.56 |

| Domain (100 tasks each) | TokenCode passed | Original passed |
|---|---|---|
| finance | 55 | 70 |
| hr | 46 | 61 |
| marketing | 42 | 48 |
| operations | 61 | 63 |
| sales | 51 | 50 |
| support | 39 | 36 |

- The original is ahead here. Both passed 263 tasks, the original alone 65 and TokenCode alone 31 (McNemar
  chi-square 12.0, p < 0.001).
- The gap comes from the two Harbor adapters, not from the agent loop. `tokencode -p` puts the interactive context
  block in the first message, including `date: <container wall clock>`. The original's Harbor integration writes
  its own short environment note with no date. 297 of the 600 tasks run on a simulated clock set in early 2026
  (all of finance and hr), and there the model trusted the wall date:

  | Task set | Tasks | TokenCode passed | Original passed |
  |---|---|---|---|
  | Fixed simulated clock | 297 | 145 | 183 |
  | Clock equals wall clock | 303 | 149 | 145 |

  The adapter was changed to lay out the session and run `tokencode runtime`, the way the original's integration
  starts FreeHand, so both send the same first message.
- Rerun of the 297 fixed-clock tasks with the same first message as the original (2026-12-08, $80.03): TokenCode
  passed 182, against 145 before and the original's 183. With the other 303 tasks taken from the first run,
  TokenCode stands at 331 of 600 (55.2%) against the original's 328 (54.7%), which is level. The table at the top
  of this section still shows the first run. The 303 tasks were not rerun in the new mode.
- In the TokenCode run, 47 `support` trials first hit an exhausted gateway budget (HTTP 402) and made no model
  call. They were rerun on 2026-12-07 and the numbers above use the reruns.
- How FreeHand produced its published number is not documented, so that column may differ in runner, task set
  (public or private) and model version.
- The 50-step cap of Zapier's runner is only stated in the task instruction here; the hard limit is Harbor's
  30-minute timeout.

## Terminal-Bench Science (0.1.0, 70 tasks)

Run 2026-12-10 to 2026-12-12 under Harbor 0.28: 58 tasks 2 at a time, then the 12 that
ask for 15 to 16 GB 1 at a time. One attempt per task.

| | TokenCode (Rust) | FreeHand original (Python) | FreeHand published |
|---|---|---|---|
| Model | gpt-6.2-astra | gpt-6.2-astra | GPT-6-astra |
| Tasks | 70 | 70 | 70 |
| Valid trials | 69 | 69 | not stated |
| Passed | 51 | 49 | not stated |
| Pass rate (the failed build counts as a failure) | 72.9% | 70.0% | 63.8% |
| Total cost | $220.21 | $312.00 | not stated |
| Cost per task | $3.15 | $4.46 | $7.71 |

- 7 trials first had no result because an image build lost its network connection (GitHub, ghcr.io, the Ubuntu
  archive, PyPI or Hugging Face), so the agent never started. They were rerun on 2026-12-12. `animal-reid` failed
  to build again for both agents (its `uv pip install` could not reach the package index) and counts as a failure
  for both.
- On the 69 tasks valid for both, TokenCode passed 51 and the original 49. Both passed 46. TokenCode alone passed
  `cilia-segmentation`, `cmb-cross-inference`, `ont-tn-qc`, `supraglacial-lake-classification` and
  `xrd-multiphase-qpa`; the original alone passed `dna-storage-codec`, `stereo-dem-icesat2` and
  `tess-transit-vetting`. Each task ran once, so this is level.
- The first TokenCode launch of the 58 tasks on 2026-12-10 stopped before any trial when the dataset download was
  interrupted; it was relaunched on 2026-12-11.

## Not run

- OSWorld 2.1 is not planned.
