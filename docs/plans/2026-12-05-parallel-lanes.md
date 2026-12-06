# prev 并行施工方案（2026-12-05）

**目标：** 让多条工作线同时改 prev。每条线独占一组文件，带一条能执行的验收命令，合并时不覆盖别人的改动。

**非目标：**

- 不追求同时开最多的 agent。构建机只有一台。
- 本轮不改 URL、WebSocket、配置 schema 这类共享契约。
- 不重写现有模块，只做解锁并行所需的拆分。

**状态：** 0.2.5 发布优先。I1、I2 与功能线顺延到 0.3.0。LZO 不支持（2026-12-06 决定），L1 取消。旧版 `KEY=VALUE` 配置已移除。

## 为什么改版

第一版按文件表排出五条并行线。两轮评审找到隐藏共享面：`main.rs` 里有终端渲染的取样式代码和 24 条单测，其中 10 条走 AI/反查；`chat.rs` 依赖 `main.rs` 的 `AppState`；`prevtest.py` 里写着各泳道的期望值，还在导入时读取 `utils.js`。按第一版开工，L1 到 L4 的验收会互相踩。

这一版先做基础设施，再开功能线。并行数从第一版写的 6 降到 2，基础设施合完再升到 4 条代码线。

## 现状数据

采集于 2026-12-05。

| 项目 | 值 |
|---|---|
| 受版本控制的文件 | 41（本文件提交前） |
| Rust 源文件 | 12 个，10176 行 |
| `src/main.rs` | 2147 行 |
| `src/static/utils.js` | 2190 行 |
| `tools/prevtest.py` | 2693 行 |
| `README.md` | 557 行 |
| 非合并提交 | 126 次，平均每次改 3.06 个文件 |
| 同时改两个以上 `src/` 文件的提交 | 60 次，其中只算 `src/` 下的 `.rs` 是 35 次 |
| 共变最高的三对文件 | 36 次、20 次、19 次 |
| Rust 单测 | 125 条，`main.rs` 的 `mod tests` 占 24 条，其中 10 条走 AI/反查 |
| E2E 注册用例 | 68 条，另有 `ui` 与 `aiui` 的动态步骤 |
| 构建机 | 4 核，7 GB 内存，`/data` 已用 94%，剩约 1.4 GB |
| 现有 target 目录 | 1.7 GB |
| 未提交改动 | 3 个文件，共 72 行删除 |
| 陈旧分支 | `test/e2e-contract-refresh`，落后 master 16 个提交 |

共变最高的三对是 `README.md` 与 `src/main.rs` 36 次，`README.md` 与 `src/static/utils.js` 20 次，`src/main.rs` 与 `src/static/utils.js` 19 次。

`prevtest.py list` 只打印 68 条注册用例。`ui` 与 `aiui` 在运行时按步骤生成结果，总数随版本变化。任何验收都要用 `--json` 落盘，不能写死总数。

采集命令：

```sh
git ls-files | wc -l
find src -name '*.rs' -exec cat {} + | wc -l
git rev-list --no-merges --count HEAD
git log --no-merges --name-only --pretty=format:'@@'
git diff --stat
grep -c '#\[test\]' src/*.rs | awk -F: '{s+=$2} END {print s}'
python3 tools/prevtest.py list | wc -l
ssh build 'nproc; free -g; df -h /data; du -sh /data/build/target'
git rev-list --left-right --count master...test/e2e-contract-refresh
```

平均文件数与共变数由 `git log --no-merges --name-only` 的输出按提交分组统计。

## 并行单位

一条泳道由三样东西定义。

1. 一组独占文件。泳道内可以改，泳道外只读。
2. 一条验收命令。跑完退出 0 才算完成。
3. 一个 owner。owner 对冲突负责，也负责按顺序合入。

两个任务共用一个文件时，它们就是一条泳道。多派一个 agent 只会多一次 rebase。

## 热点与隐藏共享面

| 共享面 | 位置 | 为什么挡住并行 |
|---|---|---|
| `AppState` | `src/main.rs:104`，`src/chat.rs:11` | 搬走它就要改 `chat.rs` |
| 终端渲染胶水 | `src/main.rs` 的 `run_lookup`、`print_hit_header`、`style_table_for`、`drop_duplicate_headword`、`visible_text` | L2 改 CSS 渲染要进 `main.rs` |
| 单测 | `src/main.rs` 的 `mod tests`，24 条，其中 10 条走 AI/反查 | L3 改行为要改这些测试 |
| 词条模板占位符 | `src/main.rs:121`、`171-180`，`item.html:8,99,100` | L4 改模板要进 `main.rs` |
| `dist()` 白名单 | `src/main.rs:633-646` | 只服务 `site.css` 与 `utils.js`，拆前端资源要改它 |
| 测试期望值 | `tools/prevtest.py` 的 ai 轮次、工具名、DOM 选择器 | 各泳道的验收都写在这里 |
| `utils.js` 导入期读取 | `tools/prevtest.py:54` | 前端一改，测试导入就失败 |
| localStorage 键 | `preview.*`、`prev.chat.log.v1` | 前端与测试共用；`prev.chat.log.v1` 还写在 README |
| CLI 横幅与退出码 | `prevtest.py`、`README.md` | I1 搬启动代码会产生可见差异 |

## 波次

### 波次 0：文档

本文件。评审通过前不动源码。

### 波次 0.5：结清现场

由仓库 owner 完成，不派 agent。

1. 处理和提交 72 行未提交删除。它们落在 `site.css`、`utils.js`、`prevtest.py` 三个热点文件上。必须在创建 worktree 之前提交或 stash，否则新 worktree 从 HEAD 拉出，这些改动直接消失。
2. 决定 `test/e2e-contract-refresh` 的去向。合并就在拆分测试前合，丢弃就删掉对应 worktree。它改的正是 `prevtest.py`、`tests/smoke.py`、`tools/README.md`。
3. 清理 build 上不用的 target 和旧产物。`/data` 只剩约 1.4 GB。
4. 在本机安装 Playwright 的 Chromium。当前 `~/.cache/ms-playwright` 不存在，系统也没有 chromium，带 `--require-ui` 的验收会全部失败。

   ```sh
   python3 -m playwright install chromium
   python3 - <<'PY'
   from playwright.sync_api import sync_playwright
   with sync_playwright() as p:
       browser = p.chromium.launch()
       print(browser.version)
       browser.close()
   PY
   ```

   缺系统库时再跑 `python3 -m playwright install-deps chromium`。本机 `/` 剩 5.6 GB，Chromium 约占 300 MB。内存只有 3 GB，UI 套件一次只跑一组，不和别的浏览器任务并发。

### 波次 1：基础设施，最多两个 agent 并行

两条线都要先落地，功能线才有一份干净、可独占的文件集合。

两条线都会跑 UI 与 aiui。I1 第 4 步与 I2 的两次 run 串行执行，同一时刻只开一组 Chromium。

| 编号 | 任务 | 独占文件 | 验收 |
|---|---|---|---|
| I1 | 拆 `main.rs` | `src/main.rs`、`src/term_render.rs`、`src/aitools.rs`、`src/reverse.rs`、新建 `src/testutil.rs`、`cli.rs`、`http.rs`、`ws.rs`、`export.rs` | `cargo test --locked` 125 条，加完整 E2E |
| I2 | 拆 `prevtest.py` | `tools/prevtest.py`、`tools/prevtest_suites/`、`tests/`、`tools/README.md` | 拆前拆后 `--json` 的 id 与状态一致，`prevtest.py run` 入口不变 |

I1 分四个提交，每个提交跑完测试再进下一个。

1. 新建 `src/testutil.rs`，在 `main.rs` 里以 `#[cfg(test)] mod testutil;` 引入，把 `tiny()` 从测试模块搬过去，其余测试改为引用它。跑 `cargo test --locked`。
2. 终端查词胶水移到 `term_render.rs`，连同测它的 `duplicate_headword_survives_colour_codes`。跑 `cargo test --locked`，不过滤。
3. `main.rs` 里 10 条 AI/反查单测移到 `aitools.rs` 与 `reverse.rs`，连同 `tool()`、`words()`、`plan_of()` 辅助函数。跑 `cargo test --locked`。
4. 拆出 `cli.rs`、`http.rs`、`ws.rs`、`export.rs`，跑完整 E2E。

I1 的边界钉死。

- 留在 `main.rs`：`AppState`、`routes()`、`render_shell`、`include_str!` 常量、模板占位符替换。
- 搬走：CLI 解析与主循环进 `cli.rs`，HTTP 处理器进 `http.rs`，WebSocket 与 `RPC_METHODS` 进 `ws.rs`，导出进 `export.rs`。
- 终端查词胶水进 `term_render.rs`。这样 L2 不用再碰 `main.rs`。
- AI、`aitools`、反查的单测移到各自模块。这样 L3 不用再碰 `main.rs` 的测试模块。
- 本轮不动 `dist()`，不动模板，不改任何可见行为。
- I1 合并后，`term_render.rs` 交给 L2，`aitools.rs` 与 `reverse.rs` 交给 L3，`main.rs` 交给集成 owner。所有权是分段转移，不是并发共享。

I2 的输出按泳道对齐。`tools/prevtest_suites/__init__.py`，加上 `parse`、`cli`、`ai`、`aiui`、`ui`、`http`、`ws`、`reload`、`multi`、`perf` 各一个文件。

`harness.py` 接管 `TESTS`、`test()`、`check`、`eq`、`Failure`、`Ctx`、`Server` 和语料准备。suite 文件只从 `harness` 导入。`prevtest.py` 只负责解析命令行、导入 `harness` 和各个 suite 模块。这样 `python3 tools/prevtest.py run` 仍然是唯一入口，注册表不会因为模块名变成两个。

`tools/README.md` 里“单文件 Python CLI”的描述同步改掉。

I2 的验收命令：

```sh
# 拆前，用拆前 HEAD 编出的二进制
python3 tools/prevtest.py run --binary target/lanes/I2/before-prev --corpus /data/corpus \
  --suite cli,parse,http,ws,reload,multi,ai,aiui,ui --require-ui \
  --json target/lanes/I2/before.json

# 拆后，同一条命令
python3 tools/prevtest.py run --binary target/lanes/I2/after-prev --corpus /data/corpus \
  --suite cli,parse,http,ws,reload,multi,ai,aiui,ui --require-ui \
  --json target/lanes/I2/after.json

python3 - <<'PY'
import json
a = sorted((r["id"], r["status"]) for r in json.load(open("target/lanes/I2/before.json")))
b = sorted((r["id"], r["status"]) for r in json.load(open("target/lanes/I2/after.json")))
print("same" if a == b else "diff")
PY
```

跑之前先 `mkdir -p target/lanes/I2`。拆前的 run 必须在动 `tools/prevtest.py` 之前执行并保存 `before.json`。`before-prev` 必须是拆前 HEAD 编出的二进制，不能被拆后的树覆盖。输出 `diff` 时停下修 I2，不进波次 2。

### 波次 2：功能，四条代码线加一条文档线

基础设施合入后再开。

| 编号 | 泳道 | 独占文件 | 首批任务 | 验收 |
|---|---|---|---|---|
| L1 | 解析器 | `src/mdict.rs`、`src/dict.rs`、`tools/prevtest_suites/parse.py` | LZO 解压 | `cargo test --locked`，加 `--suite parse` |
| L2 | 终端渲染 | `src/term_render.rs`、`src/text.rs`、`tools/prevtest_suites/cli.py` | CSS 选择器覆盖、颜色降级 | `cargo test --locked term_render`，加 `--suite cli` |
| L3 | AI | `src/ai.rs`、`chat.rs`、`aitools.rs`、`reverse.rs`、`gloss.rs`、`src/config.rs`、`tools/prevtest_suites/ai.py`、`aiui.py`、`tools/reverse_eval.py`、`tools/rev-cases.json`、`bench/` | 重试与超时、工具轮次 | `cargo test --locked`，加 `--suite ai,aiui --require-ui` |
| L4 | 前端 | `src/static/`、`tools/prevtest_suites/ui.py` | 每词典排序记忆 | `--suite ui --require-ui` |
| L6 | 文档 | `README.md`、`docs/plans/` | 已知限制、计划归档 | `git diff --check`，差异表非空，cli 套件通过 |

L1 的 LZO 任务同时改 `parse.lzo1x_rejected`，把它从“应当报错”改成“应当成功”。夹具已在 `/data/corpus/fixtures/lzo1x/lzo1x.mdx`。`mdict.rs` 的 62、413、982 行各有一处 LZO 拒绝分支，要一起处理。

`Encrypted=1/3` 没有夹具，本轮不进 L1。先做一个取证任务，拿到加密样本再排实现。

L3 会改 `README.md:278` 承诺的重试规则。README 由 L6 统一改，L3 只交一份差异说明。

L4 的第一批任务不拆 `utils.js`。拆资源会碰 `main.rs` 的 `dist()`，留到波次 3。每词典排序新建 `preview.descByDict` 键，不改 `preview.desc` 的含义。`ui.py` 要加一步，断言两部词典各自记住自己的顺序。

L6 的验收是一份表。对本波每个 `feat` 与 `fix` 提交，在 `docs/plans/2026-12-05-readme-diff.md` 里写一行，左边提交，右边 README 段落。

```sh
git diff --check
test -s docs/plans/2026-12-05-readme-diff.md
python3 tools/prevtest.py run --binary target/lanes/L6/prev --corpus /data/corpus \
  --suite cli --require-ui --json target/lanes/L6/cli.json
```

三条都退 0 才算过。差异表漏一条，评审退回。

### 波次 3：扩容

- 拆 `utils.js` 为状态、分页、键盘、词典切换四个文件。同时由集成 owner 把 `dist()` 改成按白名单读目录。
- 把 `http.rs`、`ws.rs`、`export.rs` 分开派工。
- 加第二台构建机，或清理出足够磁盘。
- 完成这三步后，源码线可以到 6 到 7 条。

0.3.0 还要处理 2026-12-06 的对齐检查结果：

- 网页端加离线反查入口，或 `/api/gloss` 路由。
- 终端查词的前缀上限与网页对齐，或者加 `-n` 并写进 `--help`。
- AI 输入框加 `maxlength`，把 400 的文案说清。
- 两端查词语义保留差异时，README 的「终端与网页」表要跟着改。

## 文件所有权

| 阶段 | 归属 | 文件 |
|---|---|---|
| 波次 1 | I1 | `src/main.rs`、`src/term_render.rs`、`src/aitools.rs`、`src/reverse.rs`、新建 `src/testutil.rs`、`cli.rs`、`http.rs`、`ws.rs`、`export.rs` |
| 波次 1 | I2 | `tools/prevtest.py`、`tools/prevtest_suites/`、`tests/`、`tools/README.md` |
| 波次 1 后 | 集成 owner | `src/main.rs`、`Cargo.toml`、`Cargo.lock`、`build.rs`、`.github/workflows/build.yml` |
| 波次 2 | L1 | `src/mdict.rs`、`src/dict.rs`、`tools/prevtest_suites/parse.py` |
| 波次 2 | L2 | `src/term_render.rs`、`src/text.rs`、`tools/prevtest_suites/cli.py` |
| 波次 2 | L3 | `src/ai.rs`、`src/chat.rs`、`src/aitools.rs`、`src/reverse.rs`、`src/gloss.rs`、`src/config.rs`、`tools/prevtest_suites/ai.py`、`tools/prevtest_suites/aiui.py`、`tools/reverse_eval.py`、`tools/rev-cases.json`、`bench/` |
| 波次 2 | L4 | `src/static/`、`tools/prevtest_suites/ui.py` |
| 波次 2 | L6 | `README.md`、`docs/plans/` |
| 全程冻结 | 无 | `prev.yml.example`、`src/log.rs` |

`term_render.rs` 在 I1 合并后从 I1 转给 L2。`aitools.rs` 与 `reverse.rs` 在 I1 合并后转给 L3。`main.rs` 在 I1 合并后转给集成 owner。

## 契约冻结

以下接口本轮只读。要改就单独开一波，先落契约，再放功能线。冻结的是名字与形状，不是数值。L3 可以改重试次数与超时默认值，README 由 L6 同步。

表里的 `http.py`、`ws.py`、`cli.py` 等指 `tools/prevtest_suites/` 下的文件，I2 拆完后才存在。`cli.rs`、`http.rs`、`ws.rs`、`export.rs` 由 I1 新建。

| 契约 | 位置 |
|---|---|
| URL 形状 `{base}/api/d/{id}/{kind}/` | `main.rs`、`utils.js`、`http.py`、`README.md` |
| `/api/parser` 返回的 `dicts` 形状 | `main.rs:318-334`、`http.py`、`README.md` |
| WebSocket 方法与参数 | `main.rs`、`utils.js`、`ws.py` |
| AI 对话 SSE 事件 `status`、`tool`、`delta`、`citation`、`done`、`error` | `src/chat.rs:558-582`、`utils.js:1294-1323`、`ai.py` |
| CLI 参数、退出码、启动横幅 | `cli.rs`（I1 后）、`cli.py`、`README.md` |
| 词条模板 `{res}`、`{title}`、`{attributes}`、`{{MOUNT}}` | `main.rs`、`item.html`、`index.html`、`http.py` |
| localStorage 键 `preview.dict`、`preview.desc` 等 | `utils.js`、`ui.py` |
| localStorage 键 `prev.chat.log.v1` | `utils.js:683`、`ui.py`、`README.md:310` |
| UI 测试使用的 DOM id 与 class | `utils.js`、`ui.py` |
| 工具名字符串 | `aitools.rs`、`utils.js:699-703`、`ai.py` |
| `prevtest.py run` 入口、suite 名、JSON 字段 | `tools/prevtest.py`、`README.md`、`tools/README.md` |
| 配置 YAML 键 | `config.rs`、`README.md`、两个 example 文件 |
| 测试夹具路径 | `tests/fixtures/tiny.mdx`、`/data/corpus/fixtures/<name>/`、`prevtest.py` 的 `CORPUS_FILES` |
| CI 命令 | `.github/workflows/build.yml` |

新增工具会同时碰 `aitools.rs`、`utils.js` 和 `ai.py`，属于契约变更，不在本轮。

## 构建与验收协议

源码在本机编辑。cargo 一律在 build 上跑，本机不装工具链。

每个泳道有自己的 worktree。build 只有一个构建目录，同步、构建、拷出整段串行。

```sh
tar -cf - --exclude=target --exclude=.git . \
  | ssh build 'flock /data/build/.build.lock sh -c "
      tar -C /data/build -xf - &&
      cd /data/build &&
      cargo test --locked &&
      cargo build --release &&
      mkdir -p out &&
      cp target/release/prev out/L1"'
```

```sh
mkdir -p target/lanes/L1
scp build:/data/build/out/L1 target/lanes/L1/prev

python3 tools/prevtest.py run \
  --binary target/lanes/L1/prev \
  --corpus /data/corpus \
  --suite parse \
  --require-ui \
  --json target/lanes/L1/parse.json
```

规则：

- 构建完成后仍在锁内把二进制复制到 build 的 `out/<编号>`。锁外用 `scp` 取回。不要用共享的 `target/release/prev`，下一棵 worktree 会覆盖它。
- `mkdir -p target/lanes/<编号>` 要在 `scp` 和 `--json` 之前执行，否则 `scp` 与结果写入都会失败。
- UI 与 aiui 验收必须加 `--require-ui`，否则缺 Chromium 时整组记成 skip，进程仍然退 0。
- 每条验收用 `--json` 落盘，记录真实条数。
- 完整回归用 `--suite cli,parse,http,ws,reload,multi,ai,aiui,ui --require-ui`。`perf` 需要 `--large` 语料，单独跑。
- 整波合并后再跑一次 `--release` 构建和完整回归。

## 合并规则

- 每条泳道一个 worktree，分支名 `lane/<编号>-<名字>`。
- 合并顺序：I1、I2、L1、L2、L3、L4、L6。
- 每合一条，先跑该泳道的验收，再合下一条。
- 契约只由集成 owner 改。功能泳道要改契约，先停下来开契约波次。
- 全部合完跑一次完整回归，产出 JSON 留档。

## 风险

- `main.rs` 拆分是机械移动，风险在路由漂移和测试引用断裂。验收必须跑 125 条单测和完整 E2E，不能只看编译通过。
- L1 若用现成 crate 做 LZO，会动 `Cargo.toml` 与 `Cargo.lock`。CI 用 `cargo test --locked`，锁文件没更新会直接失败。依赖提交由集成 owner 先落。若写在仓库内，则不动清单。
- I2 拆测试后要保住 `prevtest.py run` 入口。README 和 `tools/README.md` 里的命令不能改。
- build 上一次只跑一个 cargo。四核机器同时跑多个 release 构建会互相拖慢。
- 同步用 tar 覆盖，不删除 build 上已删掉的文件。拆分后残留的旧模块不会参与编译，但会占磁盘。
- 磁盘只剩约 1.4 GB。开工前清一次，构建期间不建多份 target。
- `--suite ui` 与 `aiui` 不加 `--require-ui` 会静默跳过。所有相关验收命令已经带上。

## 开放问题

- 72 行未提交删除由谁提交或 stash。
- `test/e2e-contract-refresh` 合并还是丢弃。
- LZO 用现成 crate 还是写在仓库内。
- 本文件评审通过后，先开 I1 与 I2。
