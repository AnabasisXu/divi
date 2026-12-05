# 终端渲染（CLI 查词）设计与实施计划

**目标：** `prev <词>` 把词条 HTML 按词典自带的 CSS 渲染成终端文本；输出可读、确定性、不联网。

**非目标：**

- 不做完整 CSS 引擎：不实现层叠优先级、继承、组合子求值、`@media` 条件。
- 不做布局：`margin`、`padding`、`width`、`font-size` 等一律丢弃。
- 不绘制背景色：只取前景色，背景从不写到终端。
- 不调用浏览器或任何外部进程。

**状态：** 已实现、已测（build `cargo test --bin prev` 125 passed）、未推送。

## 背景

Web 端一直由浏览器渲染词条；CLI 查词此前按行剥标签，标签一多就压成一段，词性、义项、例句的层次全丢。词典自带的 CSS 里，class 名（`sense`、`zh`、`question` 等）本就标出了结构，而终端能表达其中一部分。于是让同一份 CSS 决定终端的颜色、粗细和缩进，不再另写一套按词典特判的规则。

## 设计决策

### 1. 选择器只匹配最后一段 compound

`div.sense span.zh` 当作 `span.zh`；后代组合器不展开，`#id`、属性、伪类（`::before` / `::after` 除外）直接丢弃。

理由：渲染时 DOM 已被拉平成文本流，没有祖先可查。词典样式表普遍用后代选择器限定范围，取最后一段能命中真正承载样式的元素，又不必维护树。代价是匹配范围偏宽，但样式子集很小，误命中的上限只是颜色和粗细。

### 2. 词典级样式表按 `dict.id` 缓存，词条内联样式逐条叠加

一次查词的多条命中可能来自不同词典。`<link>` 指向的样式表只随词典变化，解析一次后复用（`style_table_for`，`HashMap<usize, Arc<StyleTable>>`）。词条自带的 `<style>` 块属于该条词条，必须在共享表之上单独叠加（`entry_style`）。

理由：此前把内联样式也放进词典级缓存，第一条词条的 `<style>` 会污染同一词典后续所有命中；本轮修复改为每条单独解析，共享表保持不变。

### 3. 颜色只写终端，管道与 JSON 永远纯文本

优先级：`--color` / `--no-color`（同时出现以最后出现者为准）> 默认判断。默认要求 `$NO_COLOR` 未设置、`$TERM` 不是 `dumb`、stdout 是 TTY，三者同时成立才着色。`--json` 的 `body` 始终不带 ANSI。

理由：脚本通过管道读 `prev`，转义序列会破坏解析；`NO_COLOR` 与 `TERM=dumb` 是终端约定。强制开关留给需要把输出重定向到文件的用户。

### 4. 没有可用 CSS 时降级为纯文本

保留链接文字，`<img>` 直接丢弃（终端画不出图，也未必有 `.mdd` 可回退）；`display:none` 之外的导航文字可能留下，例如“上一葉 类编词条索引下一葉”。

理由：不按词典名写导航文本黑名单。同一段文字在另一部词典里可能就是正文，硬编码会随词典更新失效并静默吞内容；宁可留下可辨认的噪声，也不猜。

### 5. 同一词头的多条命中逐条列出

按 `k_id` 各打印一条，不按词头去重。

理由：页面词条与分类/索引词条是两条独立记录，正文不同（证据里 `穷而后工` 有 19846、19845 两条，`守株待兔` 三条）；按词头去重会丢掉其中一条的信息。

### 6. `!important` 只去掉标记，不参与级联

`display:none !important` 与 `display:none` 等价。

理由：渲染器只有一个叠加式 cascade（flag 取或、颜色后写覆盖），没有 specificity 与来源顺序；`!important` 在这里没有可表达的优先级。若把它当成值的一部分，反而会让声明解析失败——本轮修复前 `display:none` / `font-weight` 就是这样被吞掉的。

## 被否方案

| 方案 | 否决理由 |
|---|---|
| 完整 CSS 引擎 | 选择器、层叠、布局的成本远超收益；终端没有布局，确定性也难保证 |
| headless 浏览器 | 引入进程与网络依赖，违背“确定性、不联网”，CLI 启动变慢 |
| 按词典硬编码导航文本 | 不可维护，跨词典误删正文 |
| 全局缓存内联样式 | 跨词条泄漏，正是本轮修复的 bug |

## 切片与验收

| 切片 | 可执行检查 |
|---|---|
| CSS 解析 / 渲染器 | `cargo test --bin prev term_render`：`display:none` 丢弃、`!important` 不吞值、内联样式覆盖共享表、背景不上色 |
| CLI 接入 | `cargo test --bin prev`；`prev --help` 含 `--color` / `--no-color` / `service` |
| 端到端 | `python3 tools/prevtest.py run --binary target/debug/prev --suite cli --filter 'cli\.render'`：管道纯文本、`--color` 有 ANSI、JSON body 无 ANSI、TTY 下 `NO_COLOR` 生效 |
| 文档 | README「已知限制」与本文一致；证据文件可复查 |

## 证据

真实词典记录见 `docs/plans/2026-12-05-term-render-evidence.md`。要点：

- `英语用法问答` 正常：`A and An` 渲染出 Question / Answer 与列表。
- `索引成语典` 的正文是扫描图 `CYTJ0507.tif`，且无 `.mdd`，终端只剩分页/索引文字。
- 两部词典都没有可用 CSS：一部链接的 `ate.css` 返回 404，另一部只有未被引用的 `zhcydcd.css`。因此真实证据只覆盖降级路径，样式生效路径由单测与 `tests/fixtures/tiny.mdx` 覆盖。
- 同名词头多条是数据本身的行为，不是重复渲染。

## 已知限制

- 24-bit ANSI：不支持 truecolor 的终端（部分 Windows conhost、老终端）会显示转义序列原文。
- `TERM=dumb` 自动关闭颜色；`--color` 仍可强制打开。
- 正文是图片的词条在终端不可见（不渲染图片，也常缺 `.mdd`）。
- CSS 方言覆盖有限：不认 `@media` 条件、伪类、属性选择器与布局单位，复杂样式表只取到子集。
- 同一词头的多条命中会重复出现，这是数据行为。

## 实施状态

- 源码：`src/term_render.rs`（新增），`src/main.rs` 接入 `--color` / `--no-color` / `service`，`src/gloss.rs` 与 `src/text.rs` 移除旧的按行剥标签路径。
- 测试：`cargo test --bin prev` 125 passed；`tools/prevtest.py` 新增 5 个 CLI E2E。
- 未推送。
