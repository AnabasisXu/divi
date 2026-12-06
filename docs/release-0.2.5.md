# prev 0.2.5

不联网，终端按意思找词。

## 亮点

- `prev 穷而后工`：终端直接读词条，按词典自带 CSS 排版，保留颜色、缩进和标签。
- `prev -s 穷 --gloss 迟钝 -n 5`：离线按意思找词。第一次建正文索引约 3 秒，之后单次不到 1 毫秒。
- `prev -d "..."`：把词典作为只读工具交给模型，答案带引用。需要 OpenAI 兼容端点，默认关闭；不配置时其余功能完全离线。
- 一个二进制，没有 Node，没有 CDN，运行时不下载资源。

反查是终端命令。网页端目前只有 AI 面板的 `reverse_lookup`，需要 provider。两端的查词规则也不同，见 README 的「终端与网页」。

## 安装

从 [Releases](https://github.com/AnabasisXu/prev/releases) 下载对应平台的二进制，或者自己构建：

```sh
cargo build --release
prev dictionary.mdx
```

## 破坏性变更

- 配置只读 `prev.yml`。旧版 `KEY=VALUE` 文件和 `prev.env` 默认回退不再读取。

## 0.2.2 之后

- CLI 查词、`-d` 问答、`-s --gloss` 反查。
- 终端 CSS 渲染与颜色策略。
- `prev.yml` 单配置文件、`groups:`、`-g`、`PREV_DICTS`。
- AI 对话面板、会话记录、引用跳转。
- `--json`、日志、导出、正则搜索。

## 已知限制

- LZO 压缩的词典不支持。词头能列出，打开词条返回 `INDEX_ERROR: LZO compression is not supported`。
- `Encrypted=1/3` 的词典拒绝加载。
- 终端只读 CSS 的前景色、粗体、斜体、下划线、删除线、隐藏和块级。不画背景色，不做布局。
- AI 需要 OpenAI 兼容端点，默认关闭。
- 网页端没有离线反查入口。同一查询在终端与网页的匹配规则不同：终端精确命中，再每本最多 3 条前缀；网页按子串过滤，可分页和切正则。
