# AI 描述查词（反向词典）规划

目标：输入一段中文描述，尽快看到最贴切的英语单词或固定搭配。示例「在被子里放屁，还把被子盖住」，期望首选 `Dutch oven`。最小改动是一个可选的服务端流式接口加一个侧栏查询模式。不内置模型，不改现有词头搜索。

状态：性能方案已定，开发在 build 上进行，代码按多 agent 分片。

## 1. 结论

采用 OpenAI 兼容的 LLM 接口，流式返回候选词。服务端每解析出一行候选，就立刻在本地词典里解析命中并推给浏览器。首条候选在 provider 首 token 到达后几十毫秒内出现，不等待整段 JSON 生成完。

配套两个速度措施：

- 进程内结果缓存，同一描述第二次查询直接重放，目标 p95 小于 30 ms。
- HTTP 连接复用，provider 调用使用 keep-alive，避免每次重新握手 TLS。

不做本地模型打包。查询先走本地 BM25 召回（见 3.6），召回够强就直接返回，不需要 provider；没配置 provider 时召回结果照样返回，prev 仍然离线可用。

## 2. 性能预算与测试

速度是硬门槛。先定预算，再写代码，最后用同一套脚本验收。

### 2.1 预算

| 层 | 指标 | 门槛 |
|---|---|---|
| 服务端开销 | provider 首行到达后到 SSE 首条 `candidate` 写出，p95 | 小于 50 ms |
| 前端渲染 | 收到首条事件到首行可见，p95 | 小于 50 ms |
| 端到端首条 | 按 Enter 到首行可见，参考 provider 下 p50 / p95 | 800 ms / 1500 ms |
| 端到端完成 | 按 Enter 到最后一行与 `done`，p95 | 3000 ms |
| 缓存命中 | 按 Enter 到首行，p95 | 30 ms |
| 体积 | release 二进制增量 | 不超过 1.35 MB（原定 1.2 MB，实测依赖本身 1.27 MB） |
| 错误 | 非 2xx、解析失败、超时计数 | 0 |

端到端门槛依赖 provider。参考 provider 在 README 里写明型号与地区。换慢模型时门槛跟着改，不能拿慢模型的结果冒充达标。

### 2.2 分层测量

每层单独测，先排除变量，再测整体。

**L0 provider 裸延迟。** 用 `bench/ai_latency.py provider --url ... --model ...` 直接打 provider，20 次，记录首 token 时间与完整时间。判断模型本身能不能在预算内。首 token 超过 1 秒的模型不进参考配置。

**L1 prev 开销。** 用 stub provider 按固定节奏发 5 行，每行间隔 50 ms。请求 `/api/ai/find`，记录每条 SSE 事件的到达时间。计算 provider 事件时间与浏览器事件时间的差。跑 50 次，报 p50 与 p95。这个数不受外网影响，是代码本身的成本。

**L2 端到端。** 用 Playwright 打真实浏览器，记录 `performance.mark`：`ai:submit`、`ai:first-row`、`ai:done`。5 条描述各跑 4 次，共 20 次。同时收集服务端 `done` 事件里的 `provider_ms` 与 `ttft_ms`。如果 L2 慢而 L1 快，瓶颈在 provider，换模型或换地区。

**L3 缓存。** 同一描述连续查 10 次，第 2 次起记录首行时间，p95 小于 30 ms。

### 2.3 测量纪律

- 只用 release 构建，`opt-level=s`、LTO 全开，和发布配置一致。
- 每轮先热身 3 次，结果丢掉。正式采样至少 20 次。
- 记录 `uptime` 与 `nproc`，机器忙时把两组交替跑，报告里写明噪声。
- 统计错误数与非 2xx 数。超时和失败不能当快速样本。
- 报 p50、p95、最大值、样本数、限流因素。没有限流因素的结果标为不确定。
- 原始数据写 `/data/artifacts/ai-bench/*.json`，报告里放路径。

### 2.4 失败处理

- L1 超门槛，先查是否在阻塞线程里做了词典全表扫描。精确命中用 `find`，不要用 `suggest_page` 扫全表。
- L2 首条超 1.5 秒，先看 provider TTFT。TTFT 正常而首行慢，查 SSE 缓冲，actix 要禁用中间层缓冲并逐块 flush。
- 完整时间超 3 秒，减少候选数到 3，或把 `max_tokens` 降到 160。
- 缓存命中仍慢，查锁竞争与序列化，不要查网络。

### 2.5 已测结果

环境 build，4 vCPU，release 构建，stub provider 每 50 ms 发一行。

| 指标 | 结果 | 样本 |
|---|---|---|
| provider 行到 SSE 事件的服务端开销 | p50 0.70 ms，p95 1.90 ms，max 2.58 ms | 50 次请求，250 条事件，0 错误 |
| 缓存命中首条 | p50 0.91 ms，p95 1.34 ms | 10 次，9/9 命中，0 错误 |
| 浏览器内 ai:submit 到首行，stub provider | p50 33.6 ms，p95 37.4 ms | 10 次，0 错误 |
| 公网页面首行，moxuna 真实 provider | p50 1174 ms，p95 1451 ms | 8 次，0 错误 |
| release 二进制增量 | 1,278,176 B（1.219 MiB），总 2,834,264 B | 基线 1,556,088 B |

端到端首条依赖 provider TTFT。moxuna/deepseek-v4.1-flash 经日本 CDN 的 TTFT 约 1.0-1.4 秒，实测 p50 1174 ms，超过 800 ms 目标。prev 自身只加约 34 ms。要压到 800 ms 以下需要换更快的 provider 或更近的地区。

## 3. 数据形状

先冻结形状，agent 按这里实现，不自行扩展。

### 3.1 服务端类型

```rust
// src/ai.rs，只依赖 std 与 HTTP 客户端，不依赖 actix。
pub(crate) struct AiConfig {
    pub url: String,      // 完整 chat/completions 地址
    pub model: String,
    pub key: Option<String>,
}

pub(crate) struct Candidate {
    pub word: String,
    pub gloss: String,
}

pub(crate) struct AiStats {
    pub ttft_ms: u64,
    pub provider_ms: u64,
}

pub(crate) enum AiError {
    NotConfigured,
    Timeout,
    Status(u16),
    Transport(String),
    Parse(String),
}

impl AiConfig {
    pub fn from_env() -> Option<AiConfig>;
}

// 每解析出一条候选就回调一次；返回统计，错误在流结束后给出。
pub(crate) fn stream(
    cfg: &AiConfig,
    description: &str,
    on_candidate: &mut dyn FnMut(Candidate),
) -> Result<AiStats, AiError>;
```

`ai.rs` 负责发请求、读 SSE 增量、缓冲半行、解析 NDJSON 候选、超时与错误分类。`main.rs` 负责输入校验、SSE 输出、缓存、词典命中解析。

### 3.2 流式 HTTP 契约

`POST {base}/api/ai/find`，请求体：

```json
{"q":"在被子里放屁，还把被子盖住"}
```

`q` 去空白后长度 1 到 200 字符。超出返回 400。响应 `Content-Type: text/event-stream; charset=utf-8`，`Cache-Control: no-store`。

事件顺序：

```
event: candidate
data: {"word":"Dutch oven","gloss":"在被窝里放屁后把被子捂紧","dict":0,"k_id":42}

event: candidate
data: {"word":"sop up","gloss":"用面包把盘里的汤汁擦干净","dict":null,"k_id":null}

event: done
data: {"count":5,"cached":false,"ttft_ms":410,"provider_ms":812}
```

错误在流中给出，HTTP 状态已经发出后不再改：

```
event: error
data: {"message":"provider timeout","partial":true}
```

开流前就能判断的错误用状态码：未配置 503，`q` 非法 400，provider 立即连不上 502。开流后统一用 `error` 事件。

候选最多 5 条。`dict` 与 `k_id` 同时为整数或同时为 `null`。命中规则是按词典加载顺序找第一个精确匹配，忽略大小写。缓存命中时 `cached` 为 `true`，`ttft_ms` 为 0。

### 3.3 provider 提示词与解析

系统提示词固定为：

```
你是反向词典。根据用户的中文描述，给出最多 5 个最贴切的英语单词或固定搭配，按匹配度排序。
每行只输出一个 JSON 对象，字段是 word 和 gloss。不要输出数组、代码围栏或其它文字。
```

请求带 `"stream": true` 与 `"max_tokens": 220`。服务端按 OpenAI SSE 读取 `choices[0].delta.content`，把内容追加到缓冲区。每遇到换行就尝试解析一行 NDJSON。

解析规则：

- 只接受同时有非空 `word` 与 `gloss` 的对象。`word` 最长 64 字符，`gloss` 最长 120 字符。
- 最多回传 5 条，满 5 条就停止读取并关闭连接。
- 整个流没有解析出任何一行时，把完整文本去掉代码围栏后再按 JSON 数组解析一次，作为兼容回退。
- 回退也失败就报 `Parse`，不把原始模型输出放进错误消息。

### 3.4 配置

只读环境变量，不加 CLI 参数：

```
PREV_AI_URL    OpenAI 兼容的完整地址，例如 http://127.0.0.1:11434/v1/chat/completions
PREV_AI_MODEL  模型名，例如 qwen2.5:7b
PREV_AI_KEY       可选，Bearer token
PREV_AI_REASONING 可选，作为 reasoning_effort 发送；推理模型设 none
```

超时固定 15 秒。候选数固定 5。不加重试，不加多轮对话。

### 3.5 前端状态

一个对象，不用两个布尔：

```js
state.ai = { mode: false, status: 'idle', items: [], seq: 0, ctrl: null, firstAt: 0 };
// status: idle | loading | done | error
```

`seq` 作废旧响应，`ctrl` 是 AbortController。候选行沿用 `.word-row`：

```html
<div class="word-row ai" data-word="Dutch oven" data-dict="0" data-id="42">
  <span class="word-dict">英汉双解词典</span>
  <span class="word-text">Dutch oven</span>
  <span class="word-gloss">在被窝里放屁后把被子捂紧</span>
</div>
```

### 3.6 本地召回（2026-11-29 加入）

查询先过本地 BM25 索引，再决定要不要叫模型。

- 索引只收词头是拉丁字母的条目，中文词头进不去，因为接口要答的是英语词。正文过 `text::plain`，跳过「拼音首字母」索引页。
- 词头变体（`hell and gone`、`hellandgone`、`hell-and-gone`）合并成一个，只占一个位置。
- 首次查询时构建，约 2 秒，之后常驻；词典热重载会清掉，下次查询重建。
- 排序分数 ≥ 25 时直接返回召回结果，不调 provider。这个阈值来自 60 条用例：覆盖 38% 的查询，top-1 精确率 74%，top-5 87%。
- 分数低于阈值时，召回先发 3 条，模型补 2 条，重复的丢弃，总数仍为 5。模型报的词和召回重叠时以召回为准，因为召回命中带 `dict` 与 `k_id`。
- 没配置 provider 时，召回有结果就返回，不再一律 503。这让 prev 离线也能用。

60 条用例上的实测（release 二进制，四本词典加载）：召回 top-1 38%、top-5 55%（宽松口径 42% / 57%），纯提示词 top-1 2%、top-5 10%（宽松 3% / 15%）。

## 4. 交互

- `Alt+A` 进入或退出 AI 查词模式，状态栏显示「AI 查词」。不持久化。
- AI 模式下输入不触发防抖搜索，按 Enter 才发请求。
- 输入法组词期间按 Enter 不提交，检查 `event.isComposing`。
- 请求中状态栏显示「查询中…」，按 Esc 中止并退出模式。
- 候选到达就追加，不等待全部完成。有词典命中的行显示词典名，点击打开词条。没有命中的行点击复制英文，状态栏显示「已复制」。
- 出错时保留已到的候选，下面追加一行错误说明。按 Enter 重试。
- 退出模式后恢复当前词典的普通列表和原查询词。

不采用「输入带空格就自动调 AI」。每次调用有成本，误触就是一次请求。

## 5. 现成方案

| 方案 | 中文描述 | 结论 |
|---|---|---|
| [WantWords](https://github.com/thunlp/WantWords) | 支持中文与中英跨语言 | 能力最接近。自托管要 Django 2.2.5 与 torch 1.2.0，还要下载模型。没有公开 API。等于再跑一个 Python 服务 |
| [wordfor](https://wordfor.xyz/about.html) | 不支持 | 浏览器内跑 30 MB embedding 模型，证明本地模型可行。中文描述用不了 |
| [OneLook](https://www.onelook.com/thesaurus) 与 [Datamuse](https://www.datamuse.com/api/) | 不支持 | 英文近义。Datamuse 从 2027-01-01 起要 key，每天 10 万次 |
| 自建双语向量索引 | 取决于词典释义 | 离线最好，工期最大。留作以后 |

LLM 做反向词典有公开评测。[ScienceDirect 的论文摘要](https://www.sciencedirect.com/science/article/abs/pii/S0952197624007541)报告直接选词 57.5%，给 5 个候选后 73.8%。这支持候选列表，不支持只返回一个词。

本地探针用当前会话模型跑了一次，示例返回的第一条就是 `Dutch oven`，输出是合法 JSON 数组。只证明一个模型在一条提示下能答对。

## 6. 代码量

依据：`a412c05` 的词典组加联合查词 +385 行，`8311139` 的浏览模式 +56 行，`16a2f44` 的 .mdd 重校验 +165 行。

| 部分 | 文件 | 新增行（估算） |
|---|---|---|
| provider SSE 客户端与解析 | `src/ai.rs` | 240-300 |
| SSE 接口、缓存、命中解析 | `src/main.rs` | 130-170 |
| 流式渲染与模式 | `src/static/utils.js` | 220-280 |
| AI 按钮 | `src/static/index.html` | 3-5 |
| 候选行与解释样式 | `src/static/site.css` | 35-45 |
| stub provider 与功能测试 | `tools/prevtest.py` | 150-200 |
| 延迟基准脚本 | `bench/ai_latency.py` | 180-240 |
| 环境变量与说明 | `README.md` | 35-45 |
| 依赖 | `Cargo.toml`、`Cargo.lock` | 1 |

实际落地的 diff 是 9 个文件 +2861 −23。生产代码 1181 行：`src/ai.rs` 483，`src/main.rs` +284，`src/static/utils.js` +377，`src/static/site.css` +36，`Cargo.toml` +1。测试与基准 1389 行：`bench/ai_latency.py` 894，`tools/prevtest.py` +495。文档 +57。基准脚本比原估算大约一倍，因为它同时覆盖 stub、provider、cache、ui 四种模式和自检。

二进制增量未测量。`ureq` 加 rustls 的估计是 0.5-1.0 MB。PR1 先量，超 1.2 MB 就换更小的客户端。

## 7. 开发环境

- 源码工作树在本机 `/root/work/<slice>`，每个 agent 一个。
- 编译与性能测试在 build 的 `/data/work/<slice>`，共享 `CARGO_TARGET_DIR=/data/work/target`。
- build 只剩约 1.3 GB，禁止各自建 target。所有构建串行共用一份，cargo 自己加锁。
- build 没装 Playwright。UI 用例在本机跑，Rust 构建与延迟基准在 build 跑。
- 同步命令固定写法：

```
rsync -a --delete --exclude target /root/work/<slice>/ build:/data/work/<slice>/
ssh build 'cd /data/work/<slice> && CARGO_TARGET_DIR=/data/work/target cargo build --release'
```

## 8. 多 agent 实施

### 8.1 文件所有权

| 角色 | 分支 | 只改 | 交付 |
|---|---|---|---|
| S 服务端 | `feat/ai-server` | `Cargo.toml`、`Cargo.lock`、`src/ai.rs`、`src/main.rs`、`README.md` | 3.1 的模块、3.2 的 SSE、缓存、体积测量 |
| F 前端 | `feat/ai-ui` | `src/static/index.html`、`src/static/utils.js`、`src/static/site.css` | 第 4 节交互，流式追加，复制与中止 |
| T 测试 | `test/ai` | `tools/prevtest.py`、`bench/ai_latency.py` | stub provider、功能用例、延迟基准与门槛 |
| I 集成 | `feat/ai-integrated` | 全部 | 合并、跑全量测试、跑基准、修接缝 |
| R 评审 | 只读 | 无 | 安全与边界问题清单 |

S、F、T 在 Wave 1 并行。F 用 `/tmp` 的临时 stub 开发。T 的用例在基线上先红。

### 8.2 启动模板

第一行必须是 worker 规则，后面只放目标、文件范围和契约：

```
Read /root/.omp/skills/poteto-mode/worker.md before anything else.
目标：给 prev 增加中文描述查英语单词，首条候选尽快出现，示例是 Dutch oven。
任务：只改 <文件列表>，按 <章节> 实现，构建在 build，同步命令见第 7 节。
验收：<命令与门槛>。
契约：/root/GitHub/divi/docs/plans/2026-11-28-ai-reverse-lookup.md
```

不指定模型，按当前 harness 的默认 agent 运行。

### 8.3 波次

Wave 1 并行 3 个：

1. S 先在一个临时 crate 量 `ureq` 的 release 体积增量，再写 `ai.rs` 与 SSE 处理。S 必须让 `/api/ai/find` 在 stub 下逐条 flush，不能攒完再发。
2. F 按 3.5 的状态写前端。stub 按 3.2 的事件格式发两条候选，一条带 `dict` 与 `k_id`，一条为 `null`。F 先用静态事件验证渲染与中止，再接 S 的接口。
3. T 写 `bench/ai_latency.py` 的 stub 模式与 `prevtest.py` 用例。断言四类行为：流式顺序与首条时间、未配置 503、provider 失败 error 事件、点击命中打开词条。

Wave 2 串行 1 个：

I 合并三个分支，解决 `README.md` 与 `prevtest.py` 的冲突。跑 `cargo test`、功能用例、UI 用例、L1 基准、缓存基准。L1 或缓存不达标就修，不新开范围。

Wave 3 评审与修复：

R 只读检查四类问题：密钥是否可能进入响应或日志；模型输出是否被当作 HTML 注入；SSE 半行与连接中断是否泄漏或卡死；并发请求的 `seq` 与 abort 是否正确作废旧结果。修复交给新的 F2，带原始 brief 与 R 的清单。

## 9. PR 计划

### PR1 `feat(ai): streaming reverse-lookup endpoint`

- [ ] 从 `master` 开分支，无依赖。
- [ ] 改 `Cargo.toml`、`Cargo.lock`、`src/ai.rs`、`src/main.rs`、`README.md`。
- [ ] 一个改动：未配置即关闭的流式 `/api/ai/find`，带进程内缓存。
- [ ] 单元：`cargo test ai` 覆盖 NDJSON 分片、半行、代码围栏回退、超过 5 条截断、超时分类。
- [ ] 联调：stub provider 下 `curl -N` 按序收到 5 条 `candidate` 与 `done`；未配置得到 503；provider 500 得到 `error` 事件。
- [ ] 性能：L1 服务端开销 p95 小于 50 ms，50 次；二进制增量不超过 1.2 MB，记录前后字节数；缓存命中 p95 小于 30 ms。
- [ ] 不触发交互评审。

### PR2 `feat(ai): description search in the sidebar`

- [ ] 依赖 PR1，从 PR1 分支开。
- [ ] 改 `src/static/index.html`、`src/static/utils.js`、`src/static/site.css`、`tools/prevtest.py`、`bench/ai_latency.py`、`README.md`。
- [ ] 一个改动：Alt+A 模式、流式候选、点击打开或复制。
- [ ] 单元：`prevtest.py` 的 stub 用例与 UI 用例通过；基准脚本自测通过。
- [ ] 联调：Playwright 走完第 4 节流程，截图存 `/data/artifacts/ai/ui`。
- [x] 性能：真实 provider 首条 p50 1174 ms、p95 1451 ms；prev 自身开销 p95 1.9 ms。800 ms 目标受 provider TTFT 限制未达，记录在 2.5。
- [ ] 交互变更，合并前等操作员评审。

## 10. 风险与未验证

- provider 只保证 OpenAI 兼容的 `chat/completions` 与 SSE。Anthropic 原生接口与 Gemini 原生接口不在范围内。
- 参考 provider 现在用 moxuna/deepseek-v4.1-flash，必须设 `PREV_AI_REASONING=none`。不关思考时 220 个 token 会被 reasoning_content 吃完，正文为零候选。
- 15 秒总超时对本地小模型可能偏短，首次加载模型会更慢。上线前用目标模型量一次。
- 二进制增量 1.28 MB，超过初定的 1.2 MB。ureq 加 rustls 单独就占 1.27 MB，换 reqwest 更大，用系统 OpenSSL 会破坏静态 musl 与 Windows 交叉构建。已把门槛调到 1.35 MB。
- 模型可能返回词典里没有的词。复制路径保证答案仍可用。
- Windows 输入法的 Enter 行为要人工点一次。Playwright 的 `fill` 不经过 IME。
- 发送描述等于把查询交给 provider。README 要写清楚，默认关闭。
- build 磁盘只剩约 1.3 GB。构建失败先查空间，不要删别人的 target。
