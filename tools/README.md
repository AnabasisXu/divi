# prevtest — prev 的功能测试

单文件 Python CLI，只用标准库即可跑语料准备与全部非浏览器测试；UI 部分用 Playwright。

## 准备语料

```sh
python3 tools/prevtest.py corpus --host cloud --dest ~/divi-corpus --large
```

从 `cloud:/data/dicts` 拉两类数据：

- `mdx测试文件/*.zip`：官方边界夹具（basic、big5、gbk、utf16、utf16nonbmp、halfwidth、version12、version12utf16、lzo1x、compact），解包到 `fixtures/<name>/`
- 真实词典：`machine-translate`（872 词条）、`英语用法问答`（.mdx + .mdd）、`--large` 时加 `bigdict`（79 MB）

语料只落在 `--dest`，不进仓库。临时夹具（截断文件、随机字节、多词典、热重载目录）每次运行现生成。

## 跑测试

```sh
# 默认：cli,parse,http,ws,reload,multi
python3 tools/prevtest.py run --binary target/release/prev --corpus ~/divi-corpus

# 只跑一组，或按 id 过滤
python3 tools/prevtest.py run --suite http --filter 'resource|mdd'
python3 tools/prevtest.py run --suite cli,parse --json out.json --junit out.xml

# 含性能（需要 bigdict）
python3 tools/prevtest.py run --suite perf --corpus ~/divi-corpus

# UI：需要 playwright + Chromium
python3 tools/prevtest.py run --suite ui --artifacts ./artifacts
```

`--suite all` 会依次跑功能、perf、ui。`list` 列出全部 id。

退出码：0 全部通过，1 有失败，2 参数或环境错误。UI 在缺 Playwright 时记为 skip；`--require-ui` 把它变成失败。

## 测试分组

| suite | 覆盖 |
|---|---|
| cli | `--version`/`--help`、参数错误、端口占用、目录递归、去重、base 规范化、环境变量、损坏词典跳过 |
| parse | 官方 10 个夹具：编码（GBK/Big5/UTF-16/非 BMP）、v1.2、compact、LZO、UTF-16 正文 |
| http | 路由、`/api/parser` 契约、条目边界、lookup、`.mdd` 资源、磁盘 CSS 覆盖、Referer 兜底、路径穿越 |
| ws | 分页、倒序、load_text、random、initials、jump、错误、redirect 广播、Origin 校验 |
| reload | 保存 CSS/JS 触发 reload，写 txt 不触发 |
| multi | 词典隔离、资源基址、同一资源名各自解析 |
| perf | 启动、索引、RSS、200 次 lookup 的 p50/p95 |
| ui | 焦点、过滤高亮、键盘选词、F5、Ctrl+L/R/P、词典切换、Alt+1、历史、拖动分栏、热重载；每步截图 |

## 反向查词评测

`--gloss` 跑的是确定性内核：每个 `--gloss` 是一个概念，逗号分隔的多个词是同一概念的备选，概念之间是 AND。排序、置信和片段都由 Rust 决定，没有 provider 参与，同一条命令可以复现同一个答案。

```sh
./prev idiom.mdx --gloss 穷 --gloss 迟钝 -n 5               # 文本输出
./prev idiom.mdx --gloss 穷,困 --gloss 迟钝 --json          # 机器可读
python3 tools/reverse_eval.py --binary ./prev --dict idiom.mdx
```

`reverse_eval.py` 有两种模式：

- `--mode plan`：用例自带桥接词（穷 + 迟钝），衡量排序本身，与模型无关
- `--mode describe`：只给问题，由服务端自己选词，这是端到端路径；另跑 3 条无反例

基线（2026-12-01，`idiom.mdx` 85,812 词头，Windows release 产物）：

| 模式 | Top1 | Top3 | 备注 |
|---|---|---|---|
| plan | 13/13 | 13/13 | 桥接词由人工给出；索引 3.0 s，单次查询 < 1 ms |
| describe，DeepSeek-V4-Flash | 3/13 | 3/13 | 16 次调用无 provider 失败；反例 3/3 拒答 |
| describe，DeepSeek-V4.1-Flash | 4/13 | 4/13 | 反例 2/3，N3 误报 |

describe 的差距全部出在选词。模型给「智商/智力」，释义写「思想迟钝」；给「脾气/倔」，释义写「性格/耿直」。同一批用例换成正确桥接词就是 13/13，所以瓶颈是模型把问题翻译成释义用词的能力，不是召回和排序。

## 在 build 上运行

```sh
# 沙箱内
cd ~/prev && cargo build --release --locked
python3 tools/prevtest.py corpus --host cloud --dest ~/divi-corpus --large
~/prev-venv/bin/python tools/prevtest.py run --suite all \
  --binary target/release/prev --corpus ~/divi-corpus \
  --workdir ~/prev-work --artifacts ~/prev-artifacts
```

Playwright 走系统 Chromium（`/usr/bin/chromium`），可用 `PREV_CHROMIUM` 覆盖；不需要 `playwright install`。

产物：`artifacts/ui/*.png` 每步截图，失败时另存 `*-failed.png` 和 `*-failed.html`；`--json` / `--junit` 给 CI 用。

## 回归基线（2026-11-24）

`--suite all`：64 个用例全部通过。测试抓到并已修复的缺陷：

- v1.2 容器：头部 adler32 与 key-info 长度规则此前只按 v2 处理
- UTF-16 正文：记录曾按 UTF-8 lossy 解码
- 根绝对路径磁盘 CSS：拼接前未去掉前导斜杠
- `PREVIEW_BASE`：统一为 `--base` 优先，环境变量只作默认值
