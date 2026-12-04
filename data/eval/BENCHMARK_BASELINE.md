# WayLan 离线评测基准数据（Baseline）

本文档记录当前版本在 `data/eval/` 统一评测集上的实测基准指标。逐条比对基线保存在 `data/eval/baseline.tsv`，每次修改代码后运行 `eval_bench` 会自动与该文件对比提升/持平/退化情况。

---

## 一、 纯词法引擎（`waylan-algo` Fast Path）全量基准

- **运行命令**：`cargo run --release -p waylan-algo --example eval_bench --features eval-bench`
- **词库配置**：`data/base.dict.bin` + `data/bigram.table.bin` + `data/aux.dict.bin`

### 1. 总体汇总

| 评测集 | 常规用例数 | Top-1 | Top-3 | Top-10 | 生僻字召回 | 平均耗时 | P99 耗时 |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `dev_suite.tsv` | 1,251 | 64.11% (802/1251) | 74.90% (937/1251) | 79.30% (992/1251) | 100.00% (15/15) | 32.37 ms | 151.92 ms |
| `blind_holdout.tsv` | 1,009 | 47.57% (480/1009) | 56.00% (565/1009) | 59.27% (598/1009) | 100.00% (15/15) | 75.78 ms | 223.68 ms |
| `contextual_suite.tsv` | 60 | 50.00% (30/60) | 65.00% (39/60) | 91.67% (55/60) | - | 0.31 ms | 1.39 ms |

### 2. `dev_suite.tsv` 分场景明细

| 场景类别 | 用例数 | Top-1 | Top-3 |
| :--- | ---: | ---: | ---: |
| `pinyin_no_hijack` | 15 | 100.0% (15/15) | 100.0% (15/15) |
| `incremental_cross` | 10 | 100.0% (10/10) | 100.0% (10/10) |
| `full_sentence` | 20 | 90.0% (18/20) | 100.0% (20/20) |
| `hiatus_segmentation` | 81 | 87.7% (71/81) | 95.1% (77/81) |
| `code_switch` | 15 | 86.7% (13/15) | 93.3% (14/15) |
| `adaptive_context` | 5 | 80.0% (4/5) | 100.0% (5/5) |
| `daily_spoken` | 120 | 77.5% (93/120) | 88.3% (106/120) |
| `dangling_trap_adversarial` | 80 | 71.2% (57/80) | 77.5% (62/80) |
| `fuzzy_pinyin` | 74 | 70.3% (52/74) | 77.0% (57/74) |
| `idioms_proverbs_poetry` | 90 | 70.0% (63/90) | 72.2% (65/90) |
| `polyphones_heteronyms` | 90 | 68.9% (62/90) | 75.6% (68/90) |
| `context_homophones` | 110 | 68.2% (75/110) | 92.7% (102/110) |
| `copula_classifier` | 100 | 65.0% (65/100) | 75.0% (75/100) |
| `verbal_complements` | 90 | 64.4% (58/90) | 80.0% (72/90) |
| `de_di_de_zai` | 100 | 55.0% (55/100) | 69.0% (69/100) |
| `motor_typos` | 75 | 52.0% (39/75) | 70.7% (53/75) |
| `tech_prose_writing` | 90 | 51.1% (46/90) | 58.9% (53/90) |
| `skeleton_abbr` | 11 | 45.5% (5/11) | 54.5% (6/11) |
| `code_switching` | 75 | 1.3% (1/75) | 10.7% (8/75) |

### 3. `blind_holdout.tsv` 分场景明细

| 场景类别 | 用例数 | Top-1 | Top-3 |
| :--- | ---: | ---: | ---: |
| `adaptive_context` | 5 | 100.0% (5/5) | 100.0% (5/5) |
| `full_sentence` | 20 | 100.0% (20/20) | 100.0% (20/20) |
| `code_switch` | 15 | 93.3% (14/15) | 100.0% (15/15) |
| `pinyin_no_hijack` | 15 | 93.3% (14/15) | 100.0% (15/15) |
| `incremental_cross` | 10 | 80.0% (8/10) | 100.0% (10/10) |
| `contextual_dialogue` | 20 | 70.0% (14/20) | 85.0% (17/20) |
| `finance_business` | 30 | 66.7% (20/30) | 73.3% (22/30) |
| `workplace_collab` | 80 | 65.0% (52/80) | 72.5% (58/80) |
| `idioms_classics` | 47 | 63.8% (30/47) | 66.0% (31/47) |
| `qwerty_motor_typos` | 35 | 62.9% (22/35) | 80.0% (28/35) |
| `homophone_minimal_pairs` | 52 | 57.7% (30/52) | 86.5% (45/52) |
| `polyphone_context` | 50 | 54.0% (27/50) | 60.0% (30/50) |
| `science_medical_legal` | 30 | 50.0% (15/30) | 63.3% (19/30) |
| `everyday_chat` | 287 | 43.6% (125/287) | 54.0% (155/287) |
| `hiatus_boundary` | 30 | 43.3% (13/30) | 46.7% (14/30) |
| `de_di_de_grammar` | 50 | 42.0% (21/50) | 48.0% (24/50) |
| `prose_essay` | 75 | 37.3% (28/75) | 42.7% (32/75) |
| `tech_engineering` | 60 | 26.7% (16/60) | 31.7% (19/60) |
| `fuzzy_dialect` | 39 | 15.4% (6/39) | 15.4% (6/39) |
| `code_switch_mixed` | 59 | 0.0% (0/59) | 0.0% (0/59) |

### 4. `contextual_suite.tsv` 分场景明细

| 场景类别 | 用例数 | Top-1 | Top-3 |
| :--- | ---: | ---: | ---: |
| `long_context_disambig` | 20 | 70.0% (14/20) | 85.0% (17/20) |
| `contextual_single_char` | 25 | 64.0% (16/25) | 84.0% (21/25) |
| `cross_boundary_char` | 15 | 0.0% (0/15) | 6.7% (1/15) |
