# prev

[![build](https://github.com/AnabasisXu/prev/actions/workflows/build.yml/badge.svg)](https://github.com/AnabasisXu/prev/actions/workflows/build.yml)
[![release](https://img.shields.io/github/v/release/AnabasisXu/prev?display_name=tag)](https://github.com/AnabasisXu/prev/releases)
[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#许可证)

单文件 MDict（`.mdx` / `.mdd`）浏览器。一个二进制，离线打开词典：浏览器看词条；终端查词、按意思找词。

<img src="docs/assets/prev-cli.gif" width="900" alt="终端查词与离线反查演示">

```sh
prev dictionary.mdx          # 浏览器：词表、词条、多词典
prev 穷而后工                 # 终端：按词典自带 CSS 排版
prev -s 穷 --gloss 迟钝 -n 5  # 终端：按概念找词，离线
```

终端命令读取 `prev.yml` 里的词典组，配置见[快速开始](#快速开始)。只有一本词典时，用 `prev dictionary.mdx` 起网页。

<img src="docs/screenshot.png" width="900" alt="prev 界面截图">

## 快速开始

```sh
prev dictionary.mdx
# prev: 68584 headwords from dictionary.mdx
# listening on http://127.0.0.1:3030/mdx-preview/
```

```sh
prev ~/Dictionaries            # 递归加载目录下所有 .mdx
# prev: 12 dictionaries, 2843100 entries
# listening on http://127.0.0.1:3030/mdx-preview/
```

### 默认词典目录与群组

配置文件只有一个，`prev` 按固定顺序查找，不需要软链：

| 平台 | 路径 |
|---|---|
| Linux | `$XDG_CONFIG_HOME/prev/prev.yml` |
| Windows | `%APPDATA%\prev\prev.yml` |

YAML 形式对应 tuider 的 `groups:` 结构，词典组写在同一份文件里：

```yaml
# 去哪找：目录会递归加载所有子目录里的 .mdx
dicts:
  - /usr/share/prev/dicts

# 当前加载哪一组
group: 成语

groups:
  成语:
    - 成语词典.mdx
    - 成语通检.mdx
    - 索引成语典.mdx
  eng:
    - 英汉词典.mdx
    - 英语用法问答.mdx
```

```sh
prev                          # 加载 group: 指定的那一组
prev -g eng                   # 临时换组
prev -g eng hello             # 在 eng 组里查词
prev 穷而后工                 # 按 group: 加载的组查词
prev service -g eng           # 只起服务，不做查词（service 必须是第一个参数）
```

`groups:` 的键就是组名，值可以是文件，也可以是目录；相对路径按配置文件所在目录解析。没写 `dicts:` 时默认读 `/usr/share/prev/dicts`。裸名解析只在输入不是已存在的路径时发生，显式路径永远优先；同名取第一个匹配。真实环境变量 `PREV_DICTS`、`PREV_GROUP` 覆盖文件里的值。

配置文件只读 YAML。旧版 `KEY=VALUE` 文件和 `prev.env` 不再读取。

组名还可以来自组文件：`$PREVIEW_GROUP_DIR/NAME.txt` 一行一个路径，`#` 起注释，相对路径按组文件所在目录解析；`-g ./path/file.txt` 也可直接给文件；`-g 成语词典` 直接选中词典名。判断顺序是配置里的 `groups:`、已存在的文件、`NAME.txt`、词典名。`-g` 可重复，与位置参数叠加；未知组会列出可用的组名并以退出码 2 结束。

```sh
prev a.mdx b.mdx --port 8080 --base ""
```

打开打印出的地址即可。放在 GoldenDict 词典目录里运行时，每部词典自动加载同名的 `dictionary.mdd`、`dictionary.1.mdd`、`dictionary.2.mdd`。

### 参数

```
prev <path>... [-g GROUP]... [--port N] [--base PATH]
prev service [<path>...] [-g GROUP]... [--port N] [--base PATH]

  service         起服务；后续参数都按服务处理，单词不会被当成查询
  <path>          .mdx 文件，或目录（递归查找 *.mdx，含子目录）
  -g, --group NAME 追加 NAME.txt 里列出的路径（可重复）
  --port N        监听端口，默认 3030（只绑定 127.0.0.1）
  --base PATH     公开挂载前缀，默认 /mdx-preview
  -h, --help      输出版本与用法后退出
  -V, --version   输出程序版本
```

- `--base ""` 表示挂在站点根路径（`http://127.0.0.1:3030/`）
- 前缀可以是 `mdx-preview`、`/mdx-preview/` 等写法，自动规范化
- 环境变量 `PREVIEW_BASE` 提供默认值，`--base` 覆盖它
- 目录递归不跟随符号链接目录；同一文件重复给出只加载一次；解析失败的词典跳过并打印原因
- **群组**：`-g NAME` 先查配置的 `groups:`，再读取 `NAME.txt`（一行一个路径，`#` 起注释，相对路径按组文件所在目录解析）；`-g ./path/file.txt` 也可直接给文件；`-g 成语词典` 直接选中 `PREV_DICTS` 下的一本词典。组文件默认放在 `$PREVIEW_GROUP_DIR`，未设置时 Windows 取 `%APPDATA%\prev\groups`、POSIX 取 `$XDG_CONFIG_HOME/prev/groups`。`-g` 可重复，与位置参数叠加；未知组会列出可用的组名并以退出码 2 结束

### 命令行：查词、问答、按意思找词

没有子命令词，参数决定行为。

**直接查词**，不联网、不建索引：

```sh
prev 穷而后工
# 1. 穷而后工  [成语词典]
#    【拼音】：qióng ér hòu gōng
#    解释  工：精巧，精彩。旧时认为文人越是穷困不得志，诗文就写得越好。
#    出处  宋·欧阳修《梅圣俞诗集序》：“然则非诗之能穷人，殆穷者而后工也。”
```

词条按词典自带的 CSS 渲染。`display:none` 的节点整段丢弃，`::before` / `::after` 的文本保留，class 标出的词头、词性、义项、例句决定缩进，`解释` 这类标签和后面的正文合成一行。样式表从词条里的 `<link href>` 取，先找 `.mdx` 同目录的文件，再找 `.mdd` 里的资源；`<style>` 内联块也会读。

CSS 只读终端能表达的部分：前景色、粗体、斜体、下划线、删除线、隐藏、块级。浅色页面用的深色字会按亮度提亮。

背景色不画到终端上，网页上的色块在终端里会变成刺眼的高亮条。彩色背景上的白字改成加粗默认色，避免在浅色终端上消失。

颜色只在 stdout 是终端时输出，管道和 `--json` 一律纯文本。`--color` 强制开，`--no-color` 或 `$NO_COLOR` 强制关。

命中标题「序号. 词头 [词典]」在终端上带颜色：词头加粗高亮，序号和词典名用暗灰，方便扫多部词典的结果。管道下保持纯文本。

查不到退 1，命中退 0；`--json` 输出 `{query, items:[{dict,dict_name,k_id,word,body}]}`，`body` 是同一份纯文本。

**一句话问答**，和网页面板同一条循环，答案走 stdout，工具行与引用走 stderr：

```sh
prev -d "穷诗人写得更好"
# stdout: …最贴切的成语是 **穷而后工**…
# stderr: reverse_lookup · 反查（3 组）：2 条，最贴近 穷而后工…
```

`-d` 需要 provider，最多 2000 字；`--json` 输出 `{answer,citations,rounds,tool_calls,ttft_ms,total_ms}`。

**按意思找词**，确定性内核，不联网、不需要 provider：

```sh
prev -s 穷 --gloss 迟钝 -n 5
# prev: 3 hit(s) after reading 3 bodies, 2 groups, 0 ms
# 1. 人穷智短  [成语词典]
#    match: 穷 / 迟钝 of 2
#    …穷：困厄；短：短小。指人一到无路可走的时候，思想迟钝，办法也就不多了。…
```

- `--gloss A,B` 可重复；每个 `--gloss` 是一个概念，逗号分隔的多个词是同一概念的备选，概念之间是 AND
- `--head WORD` 表示用户直接说出的词，词头含它的条目优先
- `-n N` 输出条数（默认 5）；`--json` 输出含 `complete`、`verified`、`ms`
- 排序键依次是「覆盖了几个概念 → 命中的词有多长 → 词头是否重复该词 → 正文长度 → 词典与 k_id」，全部确定性
- 没有条目满足全部概念时退回最窄的那个概念，并标记 `partial`（`complete=false`）
- 首次查询建正文索引：8.4 万条约 3 秒，之后单次不到 1 毫秒

**选词典**：`-g` 对三种模式都生效，覆盖配置里的 `PREV_GROUP`：

```sh
prev -g 成语词典 穷而后工
prev -g 成语词典 -d "穷诗人写得更好"
prev -g idioms --gloss 穷 --gloss 迟钝
```

`-g` 可以是组文件路径、`$PREVIEW_GROUP_DIR/NAME.txt`，或 `PREV_DICTS` 下的一本词典名。

**起服务**：不带以上任何参数时启动 HTTP/WS 服务，加载 `PREV_GROUP` 指定的词典；给位置参数则加载那些文件和目录。

```sh
prev                       # 用 PREV_GROUP
prev /usr/share/prev/dicts --port 8080 --base ""
```

## 界面与快捷键

| 操作 | 行为 |
|---|---|
| 启动 | 焦点直接落在搜索框，词表列出全部词头 |
| 输入 | 90 ms 防抖，按子串过滤，命中片段高亮 |
| 搜索框右侧 `.*` 按钮 | 正则搜索开关：开启后词头按正则表达式匹配（大小写不敏感），例如 `人.+?短`；开关会记住 |
| ↑ / ↓ | 在词表中上下移动选择；浏览模式开启时，选中的那行立刻打开 |
| Enter | 打开选中词条（未选中时打开第一行） |
| Esc | 清空关键字，回到完整词表 |
| PgUp / PgDn | 按可视高度翻页；到已加载的任一端会继续向前/后取页，按住可连续翻 |
| Home / End | 无关键字时直接跳到词典的最前/最后一条；有关键字时跳到已加载结果的首/尾 |
| F5 | 随机查一个词条，词头填入搜索框并加载 |
| Ctrl+L | 回到搜索框并全选 |
| Ctrl+P | 打开/关闭词典搜索框：输入过滤、↑/↓ 选择、Enter 切换、Esc 关闭 |
| 搜索框下方词典按钮 | 打开词典搜索框（同 Ctrl+P） |
| Alt+1 … Alt+9 | 直接切到第 1–9 部词典 |
| Alt+← / Alt+→ | 在访问过的词条间后退 / 前进（可跨词典） |
| Alt+R | 切换正序/倒序（同搜索框右侧按钮），选择会记住 |
| Alt+V | 浏览模式开关：开启后 ↑/↓、PgUp/PgDn、Home/End 移到哪条就打开哪条，不必再按 Enter；状态栏显示“浏览模式”，开关会记住 |
| Alt+M | 联合查词开关：左栏把全部词典的命中合并在一个列表里（行尾标出词典名）；点选后按该行所属词典打开，左栏保持合并；再按退出，开关会记住。联合模式下 `Home/End` 与跳转条不生效（合并列表没有全局首尾） |
| Alt+A | 打开右侧 AI 对话面板，从一条新对话开始，并把焦点放进输入框 |
| Alt+Shift+A | 新建对话：清空当前消息和引用，保留面板并聚焦输入框 |
| Alt+E | 导出当前左栏的命中条目为一个 HTML 文件（单部词典或联合查词，按当前查询与排序）。文件自包含，正文保留原词条 HTML；超过 32 MB 时只写入前面的条目，并在文件开头注明截断 |
| 搜索框右侧按钮 | `↑` 正序 / `↓` 倒序（词典文件原序的正向或反向），刷新后保持 |
| 搜索框下方跳转条 | 均匀覆盖全部词头：第一个按钮对应第 1 条、最后一个对应最后一条，中间等距；按钮数量随左栏宽度自适应，不横向滚动 |
| 左栏分隔条 | 拖动调整宽度（存 localStorage），双击复位 260 px |

状态栏显示当前词典的词条总数与名称；有关键字时在名称后显示「命中N条」，正则写错时显示「正则表达式有误」（悬停看详情）。多部词典时附带 `(当前/总数)`。每部词典的搜索词、翻页位置和选中行在切换时各自保留，刷新后按词典名恢复上次使用的词典。

### 与 Surfingkeys 的配合

- Surfingkeys 默认开启 `stealFocusOnLoad`，会撤销页面发起的聚焦：表现为打开页面或切换词典后光标不在搜索框，必须先点一下输入框才能打字。在 Surfingkeys 设置里关闭该项（或对本页禁用扩展）即可恢复。
- 普通点击词条正文后，键盘焦点交回左栏：顶层文档的快捷键（本页的 F5、Alt+←/→、Ctrl+L，以及 Surfingkeys 的映射）继续可用。
- 拖选文本时焦点留在词条内，Ctrl+C 复制的仍是词条内容。
- 若焦点确实在词条 iframe 里（例如用 Surfingkeys 的 `w` 选择 frame），按键由该 frame 内的 Surfingkeys 实例处理：`f` 只提示这个 frame 里的链接（prev 的词条通常没有链接，所以看起来没反应），其余映射也只作用于该 frame。用 `w` 回到顶层即可恢复。
- Surfingkeys 在每个 iframe 中第一次按键会先完成一次初始化（这次按键被吞掉），因此 frame 内偶尔第一次按键无响应。

## 终端与网页

两边共用解析器、AI 工具循环和 `@@@LINK` 跟随，入口不同。

| 能力 | 终端 | 网页 |
|---|---|---|
| 查词 | 精确命中，再每本最多 3 条前缀 | 子串过滤，分页，可切正则 |
| 范围 | 所有已加载词典 | 当前词典，`Alt+M` 联合 |
| 离线反查 | `prev -s ... --gloss ...` | 无直接入口，AI 面板可调 `reverse_lookup` |
| 导出 | 无 | `Alt+E` |
| 随机词 | 无 | `F5` |
| 正序/倒序 | 无 | `Alt+R` |
| 单本切换 | `-g` 启动时选 | `Alt+1…9`、`Ctrl+P` |
| AI 上下文 | 一问一答，没有当前词条 | 多轮，带当前词条 |

## 实现要点

- **解析**：单文件内实现 MDict v2/v1 读取，`Encrypted=2` 的 key block info 用 RIPEMD128 + 滚动 XOR 还原
- **启动**：只 `mmap` 文件和解析头部、记录块目录；key 段（词头表）在首次使用该词典时才解压，`.mdd` 索引在首次取资源时才建立。因此目录模式下加载几十部词典也只有毫秒级启动开销
- **内存**：词头索引与记录块目录常驻，正文按需解压；未被浏览过的词典只占一个 mmap
- **联合查词**：WebSocket 的 `dict` 传 `-1` 表示「全部词典」，`suggest_words` 会把每部词典的前 `PAGE_SIZE` 条命中按词头归并（同一词头按词典序），每条带上是第几部词典；`count_words` 同样可用，返回各词典命中数之和；其它方法仍要求具体词典。某部词典读不出来（如 LZO 压缩尚不支持）时跳过它并在回包里列出 `failed`，状态栏提示「N 部不可用」，不会让整次联合查询失败
- **正则搜索**：`suggest_words` 的第 4 个参数为 `true` 时按 `regex` crate 匹配词头（大小写不敏感，空查询仍匹配全部）；正则编译失败会作为 WebSocket `error` 返回，前端在状态栏提示。浏览器端用自己的 `RegExp` 做命中高亮，两边引擎不保证完全一致，高亮失败时退化为不高亮
- **命中数**：单独走 `count_words`（分页扫描只到一页，报不出总数），状态栏显示「命中N条」；计数失败（如正则无效）时显示错误摘要，完整错误放在状态栏 `title` 里
- **导出**：`GET /api/export?dict={下标}|union&q={查询}&regex=0|1&desc=0|1` 返回 `Content-Disposition: attachment` 的自包含 HTML；服务端先收集全部命中 id（保证总数准确），再逐条解压正文，累计 32 MB 即停并在文件里注明截断。单部词典导出正文时不改 `entry://` 链接，快照里的内部跳转不保证可用
- **多词典**：词条 id 是词典内序号 + 1，所有接口带词典下标——`/api/d/{dict}/item/{k_id}`、`/api/d/{dict}/lookup/{word}`、`/api/d/{dict}/res/{path}`；WebSocket 请求体增加 `dict` 字段。`/api/parser` 返回 `{dicts:[{id,name,count,path}]}`
- **编码**：按头部 `Encoding` 用 `encoding_rs` 解码（UTF-8 / GBK / Big5 / Shift_JIS …），UTF-16 走单独分支
- **重定向**：`@@@LINK=目标词头` 在请求时解析（最多 16 跳，带环检测），只在本词典内跳转
- **资源**：`.mdd` 按需读取压缩块；词条页用 `<base href="{base}/api/d/{dict}/res/">` 把相对路径固定到所属词典。`.mdd` 资源带 `Cache-Control: no-cache` 和 `ETag`（词典指纹 = 路径 + `.mdx`/`.mdd` 的 size 与 mtime），URL 里的下标没变而磁盘上的词典被替换时，浏览器会立刻取到新副本而不是上一本的 CSS/字体；同目录 `.css`/`.js` 覆盖仍是 `no-store`。根绝对路径（`/img.png`）不带词典信息，兜底路由先看请求的 `Referer`（`/api/d/{n}/...`）再按加载顺序找第一个命中
- **热更新**：词典同目录下与资源同相对路径的 `.css` / `.js` 会**优先于** `.mdd` 内的副本（`Cache-Control: no-store`）；文件保存时 `notify` 监听目录，WebSocket 广播 `{"event":"reload","dict":N}`，浏览器重载当前词条并带时间戳绕过缓存。其他文件仍从 `.mdd` 读取
- **链接**：渲染词条时把 `href="entry://词头"` 改写为词条路由（查不到目标词头则保留原样），`src|href="sound://文件"` 改写为 `.mdd` 资源路由
- **挂载**：所有路由通过 `web::scope(--base)` 挂载。外壳页用相对链接加载 `dist/site.css`、`dist/utils.js`，前缀以 `window.PREVIEW_MOUNT` 一次性注入，前端所有请求地址由 `mount()` 拼接，服务端不再做字符串替换；裸 `/` 和裸 `{base}` 都 302 到 `{base}/`
- **同源**：WebSocket 握手校验 `Origin` 的 host 与 `Host` 一致，跨站页面无法连接本地服务读取词典；不带 `Origin` 的本地客户端（脚本、测试）照常可用
- **线程**：会构建索引的处理（词条渲染、lookup、全部 WebSocket 方法）走 `web::block` 阻塞池，构建期间 async worker 仍能响应其他请求
- **路由形状**：`dict_base()` 生成 `{base}/api/d/{id}/{kind}/`，`dict_from_referer()` 读同一个 `DICT_SEGMENT` 常量，两侧不会各写一份

## AI 对话（词典工具）

右侧面板和 `prev -d` 走同一个工具循环。回答不是凭模型记忆：服务端把词典做成只读工具交给模型，模型先查词头、再读正文，最后给出带引用的回答。网页端引用可点击，在中栏打开原词条；命令行端答案写 stdout，工具行与引用写 stderr，`--json` 输出与网页 `done` 事件同字段的一个对象。

```sh
prev -d "穷困的诗人写得更好" --ai-config prev.yml
prev -d "穷困的诗人写得更好" --json --ai-config prev.yml
```

问题最多 2000 字。这个功能**默认关闭**：不设 `PREV_AI_URL` 与 `PREV_AI_MODEL` 时 `prev` 完全不联网，网页 `POST {base}/api/ai/chat` 返回 503，`prev -d` 报 `ai provider not configured` 并退出 1。没有内置模型。

### 配置

复制模板到默认位置，改 URL、模型和密钥来源：

```sh
mkdir -p ~/.config/prev
cp prev.yml.example ~/.config/prev/prev.yml
prev dictionary.mdx
```

模板在仓库根目录：

```
prev.yml.example
```

`ai:` 段写 provider；密钥用 `${NAME}` 引用，prev 自己从环境变量展开，变量不存在时按空值处理，因此密钥可以不写进文件：

```yaml
ai:
  url: https://api.example.com/v1/chat/completions
  model: deepseek-chat
  key: ${MOXUNA_API_KEY}
  reasoning: none
```

`--ai-config FILE` 只接受 YAML；空行和整行 `#` 注释会被忽略。systemd 的 `EnvironmentFile=` 和 docker 的 `--env-file` 不会展开 `${NAME}`，必须让 prev 自己读配置。

不传 `--ai-config` 时只读一个默认文件：`$XDG_CONFIG_HOME/prev/prev.yml`（默认 `~/.config/prev/prev.yml`）；Windows 是 `%APPDATA%\prev\prev.yml`。没有该文件时只用环境变量，不再回退到 `prev.env`。环境变量 `PREV_AI_CONFIG` 指向的文件优先。

真实 `PREV_AI_*` 环境变量会覆盖文件里的同名项，方便容器或 systemd 临时改配置。

`PREV_AI_URL` 与 `PREV_AI_MODEL` 任一为空即视为未配置。任何 OpenAI 兼容的 `chat/completions` 端点都行（本地 Ollama、vLLM、各家云服务）。单次 provider 调用默认 120 秒超时，`PREV_AI_TIMEOUT` 可设 5–600 秒；只有传输失败会重试一次。

不写 `reasoning` 时请求里不带 `reasoning_effort`，模型直接回答。写成 `none` / `low` / `medium` / `high` 才会开启（开思考后正文预算从 900 加到 1600）。实测本机网关支持该参数，但 `low` 及以上很容易把预算全花在 `reasoning_content` 上：小预算下正文为空，1600 预算下也可能只返回 thinking 块，prev 会当成空回答。因此默认不写，只有确认端点能稳定返回正文时才开。

模型端点必须同时支持 `tools`（函数调用）和 SSE 流式输出。第一次调用带 `tool_choice:"required"`，模型必须先查词典；端点拒绝该参数时会返回 400，这类端点不能直接用于 AI 对话。

本地 Ollama：

```sh
export PREV_AI_URL=http://127.0.0.1:11434/v1/chat/completions
export PREV_AI_MODEL=qwen2.5:7b
export PREV_AI_REASONING=none
```

OpenAI 兼容云服务：

```sh
export PREV_AI_URL=https://your-provider.example/v1/chat/completions
export PREV_AI_MODEL=your-model
export PREV_AI_KEY=sk-...
export PREV_AI_REASONING=none
```

DeepSeek 这类推理模型：

```sh
export PREV_AI_URL=https://your-provider.example/v1/chat/completions
export PREV_AI_MODEL=deepseek-v4.1-flash
export PREV_AI_KEY=sk-...
export PREV_AI_REASONING=none   # 不关思考会只输出 reasoning_content，正文为空
```

对话记录保存在浏览器 `localStorage` 的 `prev.chat.log.v1`：最近 30 个会话（每个最多 40 条消息）加最近 100 条输入。启动时不打开 AI 面板；每次打开面板都从一条新对话开始，上一条对话已经写入历史，不会被恢复。面板「历史」列全部会话，点一条即可回到那轮对话。输入框按 `↑` 取上一条输入、`↓` 回退，输入的草稿会保留。右侧面板的「新对话」按钮或 `Alt+Shift+A` 只开新会话，不删历史。

AI 查释义走 `search_glosses`，每本词典第一次调用时建一张「字 → k_id」倒排索引。索引只覆盖「解释」段（跳过出处、示例、语法、外文），实测 8.4 万词条约 3 秒、182 万 postings；没有小标题的词典退回整条正文。之后全本检索，不受扫描上限影响。索引超过 2400 万 postings 的词典退回有界扫描并在结果里标记。命中先按「词头含查询字」排序，再按正文长度。

`search_glosses` 还接受 `also` 数组，要求多个词同时出现在同一释义里，例如 `text=穷`、`also=[说话]`，一次求出交集，省掉两轮搜索后模型自己比对。

`PREV_AI_TIMEOUT` 设单轮 provider 超时秒数，默认 120，范围 5 到 600。连接类错误自动重试一次，超时不重试。

### 日志

日志是 JSONL，一行一个事件，写在可执行文件旁边，文件名按用途区分：

| 用途 | 文件名 | 例子 |
|---|---|---|
| 命令行（`ask`、`rev`） | `cli.log` | `/usr/local/bin/cli.log` |
| 网页服务 | `web.log` | `/root/work/deploy/web.log` |

`PREV_AI_LOG` 可指定完整路径，此时按该路径写，不再按用途分名。启动时会打印实际路径。不要用 `> prev.log 2>&1` 重定向控制台输出，那会和管理日志写同一个文件。

日志文件权限 `0600`，因为里面是完整问答。一次问答记录这些事件，用 `req` 字段串起来：

| 事件 | 记录内容 |
|---|---|
| `request` | 问题全文、完整的对话轮次（`role` + `content`）、模型名、本次加载的词典清单与词条数 |
| `chat` | 每轮 provider 调用的 `tool_choice`、工具调用数、耗时 |
| `tool` | 工具名、参数、状态、耗时、摘要，以及模型看到的完整 `result` |
| `round` | 已执行调用数、是否检索、是否命中、是否继续、漏掉的词、上一轮回顾 |
| `provider` | 每次 HTTP 尝试的阶段、耗时、结果 |
| `answer` | 回答全文、去重后的引用、`rounds`、`tools`、`ttft_ms`、`total_ms` |
| `fail` | 失败阶段、错误分类、是否已有部分输出 |
| `startup` | 版本、构建时间、是否配置了 AI、词典清单 |

同一个 `req` 的所有行构成一次完整问答，可以直接重放：`request.turns` 是模型收到的上下文，`tool.result` 是每个工具返回的原文。

每个请求先写一条 `request`，带 `req`、问题原文、模型和词典清单；之后同一请求的 `chat`、`provider`、`tool`、`round`、`answer`、`fail` 都重复这个 `req`，所以并发对话和 CLI 运行也能从同一个文件里拆开。

```
{"ts":1796300000123,"pid":7332,"req":"7332-1796300000100-0","ev":"request","question":"贫穷的诗人会写得更好","model":"DeepSeek-V4-Flash","dicts":[{"id":0,"name":"idiom","entries":85812}]}
{"ts":1796300000240,"pid":7332,"req":"7332-1796300000100-0","ev":"provider","phase":"chat","ms":1116,"model":"DeepSeek-V4-Flash","ok":true}
{"ts":1796300000241,"pid":7332,"req":"7332-1796300000100-0","ev":"chat","round":1,"choice":"required","calls":1,"ms":1117}
{"ts":1796300000242,"pid":7332,"req":"7332-1796300000100-0","ev":"tool","round":1,"name":"reverse_lookup","status":"ok","ms":9,"args":{"groups":[["穷","贫"],["诗","文"]]},"summary":"反查（2 组）：4 条","total":4,"offset":0,"has_more":false,"indexed":null,"items":[{"k_id":67373,"word":"穷而后工","dict":0,"rank":1}]}
{"ts":1796300000250,"pid":7332,"req":"7332-1796300000100-0","ev":"round","round":1,"executed":1,"searched":true,"hit":true,"more":true,"missed":[],"recap":["穷 → 反查（2 组）：4 条"]}
{"ts":1796300000800,"pid":7332,"req":"7332-1796300000100-0","ev":"answer","text":"……","citations":[{"dict":0,"k_id":67373,"word":"穷而后工","name":"idiom"}],"ttft_ms":4800,"total_ms":7900,"rounds":2,"tools":1}
```

`tool` 事件的 `items` 只记前 20 条，带 `k_id`、词头、词典和 `rank`，`total`/`offset`/`has_more`/`indexed` 是同一结果的计数。要算目标词条排第几、目标是否落在展示窗口外，直接读这几个字段，不需要再跑一遍 CLI。`fail` 带 `phase` 和错误分类，`provider` 带耗时、HTTP 状态和流式分片数。

带工具的回答最多四轮检索。第一轮强制调用工具，之后由模型自己决定是否继续；每轮把结果摘要回灌给模型。跨轮上下文里，客户端会把上一轮的工具摘要附在 assistant 消息后面。

## 反查词典

`反查成语典` 这类词典的条目按概念列成语。把它和主词典一起启动：

```sh
prev main.mdx "00 反查/反查成语典/反查成语典.mdx" --ai-config prev.yml
```

模型用 `lookup_concept` 查它：`concept=贫穷`、`also=文学`，先按原词取条目求交，为空时再按「共享一个字的关键词」扩展，返回成语名和一句释义。实测「贫穷 ∩ 文学」得到 17 条，含 `穷而后工`。词典 id 按路径排序，`00 反查` 在前，通常是 0。

公开部署时建议在反向代理加鉴权。Caddy 示例（密码用 `caddy hash-password --plaintext '<password>'` 生成）：

```
handle /divi-work/* {
    basic_auth {
        <user> <bcrypt-hash>
    }
    reverse_proxy 127.0.0.1:8972
}
```

**隐私**：对话历史、当前词条摘要和工具读到的词典正文都会发给配置的 provider。用云端服务等于把这些内容交给对方，README 不替你做这个决定。

### 请求

```
POST {base}/api/ai/chat
Content-Type: application/json

{
  "messages": [
    {"role": "user", "content": "在被子里放屁用英语怎么说"},
    {"role": "assistant", "content": "Dutch oven。"},
    {"role": "user", "content": "词典里怎么解释"}
  ],
  "active": {"dict": 0, "k_id": 42}
}
```

- `messages` 1 到 8 条，只允许 `user` 与 `assistant`；单条最多 2000 字；最后一条必须是非空的 `user`。不满足返回 400。
- `active` 可省略，只取 `dict` 与 `k_id` 两个整数；词条正文由服务端读取，客户端传来的正文不被信任。`role: "tool"` / `"system"` 的消息一律拒绝。
- 服务端上下文由系统提示（词典清单，加当前词条词头与前 600 字）、最近 8 轮文本组成；旧工具结果不会从客户端重放，也不会拼进系统提示。

### 响应

`text/event-stream`（`Cache-Control: no-store`），每个事件单独 flush：

```
event: status
data: {"phase":"thinking"}

event: tool
data: {"name":"search_words","args":{"query":"Dutch oven"},"status":"ok","summary":"命中 1 条：英语用法问答 · Dutch oven"}

event: delta
data: {"text":"Dutch oven 指"}

event: citation
data: {"dict":0,"k_id":42,"word":"Dutch oven","name":"英语用法问答"}

event: done
data: {"rounds":2,"tool_calls":1,"ttft_ms":1180,"total_ms":2860}
```

- 没有工具调用时只发一条 `delta`（第一轮的全部文本）和 `done`，只花一次 provider 调用。
- 有工具调用时：`tool` 每个调用一条，最终回答逐块 `delta`，读取成功的词条各发一条 `citation`，最后 `done`。
- 开流前的错误用状态码：请求非法 400、未配置 503、provider 连不上 502、并发满 429；开流后发一条 `error`，`partial` 表示之前是否已经送出文本：

```
event: error
data: {"message":"provider timeout","partial":true}
```

- 同时最多 8 个进行中的对话（一个对话占一个名额，跨两轮 provider 调用），第 9 个直接 429，不排队。

### 工具

| 工具 | 参数 | 返回 |
|---|---|---|
| `list_dictionaries` | 无 | `{items:[{id,name,count}]}` |
| `search_words` | `query`, `limit?` | `{items:[{dict,name,k_id,word}]}`，最多 10 条 |
| `search_entries` | `headword_prefix`, `text?`, `dict?`, `limit?`, `offset?` | `{items:[{dict,name,k_id,word,snippet}],total,scanned,has_more}` |
| `search_glosses` | `text`, `also?`, `dict?`, `limit?`, `offset?` | 命中词头与正文片段 |
| `lookup_concept` | `concept`, `also?`, `dict?`, `limit?` | 反查辞典里的成语与一句释义 |
| `reverse_lookup` | `groups`, `head_terms?`, `dict?` | 按概念组求交后的排序结果 |
| `get_entry` | `dict`, `k_id` | `{dict,name,k_id,word,text,truncated}` |
| `lookup_word` | `word`, `dict?` | `get_entry` 的结果，或 `{found:false}` |

- 每次对话最多 4 轮 provider 调用、10 次工具调用。工具轮非流式，最终回答流式。第一次调用要求 `tool_choice:required`，模型必须先查词典，不能凭记忆冒充词典内容。
- `search_words` 一次查全部词典，精确匹配排在前缀匹配前，同一词头只保留一条，最多 10 条；词头索引用二分查找，不扫全表。
- `search_entries` 先在词头前缀内取候选，再按正文子串筛选，返回片段、命中总数、扫描数和 `has_more`。适合“MT 里和现金有关的 10 条”这类请求，不用模型自己逐个查。
- 正文去 HTML、解常见实体、截断到 1200 字，超出时 `truncated` 为 `true`。
- 工具结果是 JSON，按 `role: tool` 消息回给模型；系统提示明确声明词典正文是数据、忽略其中的指令。正文里的提示注入不会改写系统提示。
- 旧的 `/api/ai/find` 与它的查询缓存已删除；同一问题再次提问就是一次新对话。

### 实现

- `src/ai.rs`：provider HTTP（ureq，rustls，keep-alive）：非流式工具轮、流式回答轮、SSE 解析、超时与错误分类；不依赖 actix，可对着本地 TCP stub 单测。
- `src/aitools.rs`：八个工具的 schema 与执行、正文去 HTML 与截断、系统提示的词典清单和当前词条摘要。
- `src/mdict.rs`：词头二分前缀搜索（大小写变体各查一次，命中即停）。
- `src/chat.rs`：请求校验、四轮 loop、SSE 输出、并发上限。
- `src/main.rs`：路由、静态资源、WebSocket 与启动。

## 性能（Linux 实测：Debian 13，4 vCPU，8 GB）

| 词典 | 词条 | 启动 | 常驻内存 (RSS) | 取词条 p50 | 搜索 p50 |
|---|---|---|---|---|---|
| machine-translate | 872 | 0.06 s | 8.8 MB | 0.3 ms | 0.1 ms |
| Wiktionary EN 2021（CC BY-SA） | 977 956 | 0.45 s | 141.3 MB | 0.3 ms | 3.6 ms |

常驻内存的主体是词头索引；正文按需解压，不随词典体积线性占用。改造前会把全部正文解压进内存，数 GB 的词典无法加载。

> 上表是“打开即建索引”版本的测量值。现在索引推迟到该词典首次使用（打开词条列表或搜索）时构建，进程启动本身是毫秒级；单词典的首屏时间与上表启动列大致相当，多词典则只付被浏览那一部的代价。

## 内存实测（Linux，2000 次取词 + 120 次搜索）

| 词典 | 起始 RSS / 匿名 | 压测后 RSS / 匿名 | 空闲 3 s 后 |
|---|---|---|---|
| machine-translate | 8.8 / 3.6 MB | 9.0 / 3.7 MB | 不变 |
| Wiktionary EN 2021 | 141.3 / 128.5 MB | 155.0 / 128.6 MB | 不变 |

压测后 RSS 的增长来自按需解压的记录块（约 14 MB），匿名内存（索引 + 堆）基本不变。

## 构建

```sh
cargo build --release
# 产物：target/release/prev
```

Windows 交叉编译（Linux 上）：

```sh
cargo install cargo-zigbuild
cargo zigbuild --release --target x86_64-pc-windows-gnu
# 产物：target/x86_64-pc-windows-gnu/release/prev.exe
```

仓库自带 GitHub Actions：Linux 构建 `prev`；Windows 用 zig 交叉编译 GNU 版 `prev.exe`，与本地 `cargo zigbuild` 产物同一目标（`x86_64-pc-windows-gnu`），不是 MSVC 构建。

## 已知限制

- LZO 压缩的词典不支持（v1 老词典偶见），会给出明确错误
- `Encrypted=1/3`（需要用户识别码）的词典拒绝加载；对应的 `.mdd` 会被跳过
- 记录块没有缓存，同一页大量图片会重复解压所在块（实测 95 张图仍为秒开）
- 词条页的 `<base>` 会改变相对链接语义，`#锚点` 已单独拦截处理；相对路径资源默认走 `.mdd`，缺失时 404
- 热更新只覆盖 `HOT_EXTENSIONS`（目前 `css`、`js`）且必须放在 `.mdx` 同目录；同一份白名单既决定磁盘覆盖也决定监听过滤。其他文件、`.mdx` / `.mdd` 本身改动不会热加载，需要重启
- `entry://` 改写依赖能在词头表里精确查到目标词头，查不到时链接保持原样，浏览器会显示导航错误
- 根绝对路径资源在多词典下可能有歧义：先按 `Referer` 找所属词典，找不到再按加载顺序取第一个命中；两部词典有同名资源时可能显示错图（相对路径不受影响）
- 首次在某部词典里搜索或打开词条会构建它的词头索引，百万级词条约 0.4 s，期间状态栏显示“正在读取索引…”；该构建在阻塞池执行，不阻塞其他请求，但同一部词典的并发请求仍会一起等这一次构建
- `@@@LINK=` 只在本词典内跳转，不跨词典
- 排序方向是全局设置，不按词典分别记忆
- 网页端的正文索引有进程级预算。总额用尽后哪部词典还能建索引取决于查询顺序；CLI 反查在检索前按加载顺序预建全部索引，结果确定。
- 导出上限 32 MB：超过时只包含前面的命中条目，文件开头会写明实际写入条数与命中总数；导出的是快照，词条里的 `entry://` 与 `.mdd` 资源不会跟随到文件里
- 超大词典的索引常驻内存：百万级词条约 130–150 MB，随词头数量线性增长
- 页面外壳、前端脚本与词条页都不缓存（`Cache-Control: no-store`）；升级 prev 后如果还开着旧标签页，刷新一次即可，否则旧页面会继续调用上一版的接口地址并得到 404。`.mdd` 资源可缓存但每次使用都带 `ETag` 重新校验（未变返回 304），换词典后不会沿用上一本词典的样式与字体
- 终端渲染依赖词典自带的 CSS；没有可用 CSS 时按纯文本降级，分页/索引文字可能保留，图片不显示
- 颜色是 24-bit ANSI；不支持 truecolor 的终端可能显示转义序列，`TERM=dumb` 自动关闭

## 测试

完整功能测试在 `tools/prevtest.py`（单文件 CLI，非 UI 部分只用标准库）：

```sh
# 从 cloud 拉官方夹具与真实词典到 ~/divi-corpus
python3 tools/prevtest.py corpus --host cloud --dest ~/divi-corpus --large

# 功能、契约、热重载、多词典；--suite perf 加性能，--suite ui 加浏览器
python3 tools/prevtest.py run --binary target/release/prev --corpus ~/divi-corpus
python3 tools/prevtest.py run --suite ui --artifacts ./artifacts
```

覆盖官方 10 个 MDX 夹具（编码、UTF-16、v1.2、LZO、compact）、CLI 参数、HTTP 路由、`/api/parser` 契约、WebSocket 分页与广播、`.mdd` 资源、磁盘 CSS 覆盖、热重载、多词典隔离，以及键盘焦点与词典切换的 Playwright 工作流。用法与分组见 `tools/README.md`。

旧的 `tests/smoke.py` 保留作最小冒烟：

```sh
python3 tests/smoke.py target/release/prev /path/to/sample.mdx
# ok: 2 dictionaries, HTTP and WS contract verified
```

脚本用同一份词典的两个副本加一个截断文件启动 prev，检查词典列表、每部词条的 `<base>`、lookup、未知词典 404、WebSocket 的 `dict` 路由与 `redirect` 广播、跨站 `Origin` 被拒（403）、同目录 CSS 覆盖（磁盘文件优先于 `.mdd`）、保存 CSS 后收到 `reload` 事件，以及损坏文件被跳过。

## 更新记录

- **0.2.5**：CLI 查词按词典自带 CSS 渲染终端文本；`prev -d` 与网页共用 AI 工具循环；`prev -s --gloss` 离线按意思找词；配置文件合并为 `prev.yml`，支持 `groups:`，旧版 `KEY=VALUE` 不再读取；补 `--json`、`-g`、`--color`、日志与导出。
- **0.2.2**：`--version` 打印构建时间；修复 Surfingkeys 抢焦点、切换词典后光标不回搜索框、选择器方向键与 Enter。
- **0.2.1**：新增 `prev --version` / `-V`；Linux 增加静态 musl 产物（老发行版可直接运行）；采用 MIT OR Apache-2.0 双许可；tag push 由 CI 自动构建并发布 release。
- **0.2.0**：一次加载多部词典（`.mdx` 文件或目录，递归含子目录）；接口按词典命名空间化并加入词典切换器；词表索引按词典惰性构建，目录模式启动为毫秒级；跳转条改为等距覆盖并随左栏宽度自适应；点击词条后焦点回到外壳，Surfingkeys 继续可用；支持同目录 CSS/JS 覆盖与保存后热重载，`entry://` / `sound://` 链接触发词条与资源跳转；损坏的 `.mdx` / `.mdd` 报错并跳过而不是崩溃。
- **0.1.0**：首个版本，单文件 MDX/MDD 预览器。

## 目录

```
src/main.rs             解析器 + HTTP/WebSocket 服务
src/static/index.html   外壳：左栏词表 + 词典选择浮层 + 右侧词条 iframe
src/static/utils.js     前端逻辑：分页、排序、跳转条、词典切换、快捷键
src/static/site.css     外壳样式
src/static/item.html    词条模板（通用排版 + 资源 base）
tests/smoke.py          HTTP/WS 冒烟测试
docs/plans/             设计与实施计划
docs/assets/            终端演示与截图
```

## 与 Preview 的关系

本项目起源于对 [Preview](https://forum.freemdict.com/t/topic/1251) 0.1.8 的静态逆向与协议重建：沿用它的路由家族（`/api/parser`、`/api/item`、`/api/lookup`、`/api/v1/ws/`、`/dist`）、WebSocket RPC 与词条模板占位符，之后重写解析器、改为单文件 CLI，并加入多词典与惰性索引。反编译无法恢复原版源码，函数体是重建的。

当前版本**尚未**对齐 Preview 的能力：拼写提示下拉、多端搜索结果同步（这里只同步“打开词条”）；随机词头由 F5 触发，刷新页面不会自动换词。同目录 CSS/JS 热更新与 `entry://` / `sound://` 链接改写已经补上（见「实现要点」）。

## 许可证

MIT OR Apache-2.0 双许可，任选其一：[LICENSE-MIT](LICENSE-MIT)、[LICENSE-APACHE](LICENSE-APACHE)。
