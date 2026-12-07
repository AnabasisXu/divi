# divi

[![build](https://github.com/AnabasisXu/divi/actions/workflows/build.yml/badge.svg)](https://github.com/AnabasisXu/divi/actions/workflows/build.yml)
[![release](https://img.shields.io/github/v/release/AnabasisXu/divi?display_name=tag)](https://github.com/AnabasisXu/divi/releases)
[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#许可证)

单文件 MDict（`.mdx` / `.mdd`）浏览器。一个程序，离线打开词典：浏览器里看词条，终端里查词、按意思找词。

```sh
divi dictionary.mdx          # 浏览器：词表、词条、多词典
divi 穷而后工                 # 终端：按词典自带 CSS 排版
divi -s 穷 --gloss 迟钝 -n 5  # 终端：按概念找词，离线
```

只有一本词典时，用 `divi dictionary.mdx` 起网页。多本词典和终端命令读取 `divi.yml`，见[配置](#配置)。

<img src="docs/screenshot.png" width="900" alt="divi 界面截图">

## 快速开始

```sh
divi dictionary.mdx
# divi: 68584 headwords from dictionary.mdx
# listening on http://127.0.0.1:3030/divi/
```

```sh
divi ~/Dictionaries            # 递归加载目录下所有 .mdx
# divi: 12 dictionaries, 2843100 entries
# listening on http://127.0.0.1:3030/divi/
```

打开打印出的地址即可。放在 GoldenDict 词典目录里运行时，每部词典自动加载同名的 `dictionary.mdd`、`dictionary.1.mdd`、`dictionary.2.mdd`。

### 参数

```
divi <path>... [-g GROUP]... [--port N] [--base PATH]
divi service [<path>...] [-g GROUP]... [--port N] [--base PATH]

  service         起服务；后续参数都按服务处理，单词不会被当成查询
  <path>          .mdx 文件，或目录（递归查找 *.mdx，含子目录）
  -g, --group NAME 追加 NAME.txt 里列出的路径（可重复）
  --port N        监听端口，默认 3030（只绑定 127.0.0.1）
  --base PATH     公开挂载前缀，默认 /divi
  -h, --help      输出版本与用法后退出
  -V, --version   输出程序版本
```

- `--base ""` 表示挂在站点根路径（`http://127.0.0.1:3030/`）
- 前缀可以写 `divi`、`/divi/`，自动规范化；环境变量 `DIVI_BASE` 提供默认值
- 目录递归不跟随符号链接目录；同一文件重复给出只加载一次；解析失败的词典跳过并打印原因

## 配置

配置文件只有一个，`divi` 按固定顺序查找，不需要软链。从 0.2.x 升级时把 `prev.yml` 改名为 `divi.yml`，环境变量前缀从 `PREV_` 改为 `DIVI_`：

| 平台 | 路径 |
|---|---|
| Linux | `$XDG_CONFIG_HOME/divi/divi.yml` |
| Windows | `%APPDATA%\divi\divi.yml` |

词典组和 AI provider 写在同一份文件里，模板见仓库根目录 `divi.yml.example`：

```yaml
# 去哪找：目录会递归加载所有子目录里的 .mdx
dicts:
  - /usr/share/divi/dicts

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
divi                          # 加载 group: 指定的那一组
divi -g eng                   # 临时换组
divi -g eng hello             # 在 eng 组里查词
divi 穷而后工                 # 按 group: 加载的组查词
divi service -g eng           # 只起服务，不做查词（service 必须是第一个参数）
```

`groups:` 的键就是组名，值可以是文件，也可以是目录。没写 `dicts:` 时默认读 `/usr/share/divi/dicts`。环境变量 `DIVI_DICTS`、`DIVI_GROUP` 覆盖文件里的值。

### 路径写法

组里的路径不必写全：

- 相对路径按配置文件所在目录解析
- 只写文件名或中间一段路径时，`divi` 在每个 `dicts:` 根目录下递归查找第一个匹配
- Windows 的反斜杠和正斜杠都能用：`D:\dicts\10 百科\金融` 与 `D:/dicts/10 百科/金融` 等价
- 开头的 `~` 展开为当前用户主目录

例如 `dicts:` 指向 `D:/dicts`，下面这组配置就能加载两本不同目录里的词典：

```yaml
dicts:
  - D:/dicts
  - D:/dicts-extra/workspace

groups:
  反查:
    - 7 成语典故/00 反查/反查成语典/反查成语典
    - divi/idiom
```

显式给出的路径永远优先；同名取排序后的第一个。

组名还可以来自组文件：`$DIVI_GROUP_DIR/NAME.txt` 一行一个路径，`#` 起注释，相对路径按组文件所在目录解析；`-g ./path/file.txt` 也可直接给文件；`-g 成语词典` 直接选中词典名。判断顺序是配置里的 `groups:`、已存在的文件、`NAME.txt`、词典名。`-g` 可重复，与位置参数叠加；未知组会列出可用的组名并以退出码 2 结束。

### 索引缓存

第一次用某本词典时，`divi` 会解压词头、排序并写一份索引缓存；之后再打开同一本词典、切换词典或在多词典里联合查询，直接读缓存，不再重算。

- 位置：Windows `%LOCALAPPDATA%\divi\cache\keys`；Linux `$XDG_CACHE_HOME/divi/keys`（默认 `~/.cache/divi/keys`）
- 词典文件的大小或修改时间变了，旧缓存自动作废重建
- 单本词典的缓存超过 256 MB 不写；缓存总量超过 2 GB 时按最旧删除
- `DIVI_CACHE_DIR` 指定缓存根目录（默认 `%LOCALAPPDATA%\divi\cache`，键索引在其下的 `keys`），`DIVI_NO_CACHE=1` 关闭缓存

实测 437 MB 的词典首次查词 181 ms，命中缓存后 79 ms；33 本共 2.7 GB 的词典组 9.1 s 降到 3.1 s（Windows，NVMe，release）。

## 命令行：查词、问答、按意思找词

没有子命令词，参数决定行为。

### 直接查词

不联网、不建索引：

```sh
divi 穷而后工
# 1. 穷而后工  [成语词典]
#    【拼音】：qióng ér hòu gōng
#    解释  工：精巧，精彩。旧时认为文人越是穷困不得志，诗文就写得越好。
#    出处  宋·欧阳修《梅圣俞诗集序》：“然则非诗之能穷人，殆穷者而后工也。”
```

也可以随手指定词典，不动配置文件：

```sh
divi alpha "D:/dicts/10 百科/金融"
divi alpha D:/dicts/idiom.mdx
divi alpha ~/Dictionaries
```

第一个参数是词，后面的参数是 `.mdx` 文件或目录；仍然读取配置里的 `groups:` 和 `-g`。

词条按词典自带的 CSS 渲染。`display:none` 的节点整段丢弃，`::before` / `::after` 的文本保留，class 标出的词头、词性、义项、例句决定缩进，`解释` 这类标签和后面的正文合成一行。样式表从词条里的 `<link href>` 取，先找 `.mdx` 同目录的文件，再找 `.mdd` 里的资源；`<style>` 内联块也会读。

CSS 只读终端能表达的部分：前景色、粗体、斜体、下划线、删除线、隐藏、块级。浅色页面用的深色字会按亮度提亮。背景色不画到终端上；彩色背景上的白字改成加粗默认色。

颜色只在 stdout 是终端时输出，管道和 `--json` 一律纯文本。`--color` 强制开，`--no-color` 或 `$NO_COLOR` 强制关。命中标题「序号. 词头 [词典]」在终端上带颜色：词头加粗高亮，序号和词典名用暗灰。

查不到退 1，命中退 0；`--json` 输出 `{query, items:[{dict,dict_name,k_id,word,body}]}`，`body` 是同一份纯文本。

### 一句话问答

和网页面板同一条循环，答案走 stdout，工具行与引用走 stderr：

```sh
divi -d "穷诗人写得更好"
# stdout: …最贴切的成语是 **穷而后工**…
# stderr: reverse_lookup · 反查（3 组）：2 条，最贴近 穷而后工…
```

`-d` 需要 provider，最多 2000 字；`--json` 输出 `{answer,citations,rounds,tool_calls,ttft_ms,total_ms}`。

### 按意思找词

确定性内核，不联网、不需要 provider：

```sh
divi -s 穷 --gloss 迟钝 -n 5
# divi: 3 hit(s) after reading 3 bodies, 2 groups, 0 ms
# 1. 人穷智短  [成语词典]
#    match: 穷 / 迟钝 of 2
#    …穷：困厄；短：短小。指人一到无路可走的时候，思想迟钝，办法也就不多了。…
```

- `--gloss A,B` 可重复；每个 `--gloss` 是一个概念，逗号分隔的多个词是同一概念的备选，概念之间是 AND
- `--head WORD` 表示用户直接说出的词，词头含它的条目优先
- `-n N` 输出条数（默认 5）；`--json` 输出含 `complete`、`verified`、`ms`
- 排序键依次是「覆盖了几个概念 → 命中的词有多长 → 词头是否重复该词 → 正文长度 → 词典与 k_id」，全部确定性
- 没有条目满足全部概念时退回最窄的那个概念，并标记 `partial`（`complete=false`）

### 选词典

`-g` 对三种模式都生效，覆盖配置里的 `DIVI_GROUP`：

```sh
divi -g 成语词典 穷而后工
divi -g 成语词典 -d "穷诗人写得更好"
divi -g idioms --gloss 穷 --gloss 迟钝
```

`-g` 可以是组文件路径、`$DIVI_GROUP_DIR/NAME.txt`，或 `DIVI_DICTS` 下的一本词典名。

## 网页界面与快捷键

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
| Alt+V | 浏览模式开关：开启后 ↑/↓、PgUp/PgDn、Home/End 移到哪条就打开哪条；状态栏显示“浏览模式”，开关会记住 |
| Alt+M | 联合查词开关：左栏把全部词典的命中合并在一个列表里（行尾标出词典名）；点选后按该行所属词典打开，左栏保持合并；再按退出，开关会记住。联合模式下 `Home/End` 与跳转条不生效 |
| Alt+A | 打开右侧 AI 对话面板，从一条新对话开始，并把焦点放进输入框 |
| Alt+Shift+A | 新建对话：清空当前消息和引用，保留面板并聚焦输入框 |
| Alt+E | 导出当前左栏的命中条目为一个 HTML 文件（单部词典或联合查词，按当前查询与排序）。文件自包含，正文保留原词条 HTML；超过 32 MB 时只写入前面的条目，并在文件开头注明截断 |
| 搜索框右侧按钮 | `↑` 正序 / `↓` 倒序（词典文件原序的正向或反向），刷新后保持 |
| 搜索框下方跳转条 | 均匀覆盖全部词头：第一个按钮对应第 1 条、最后一个对应最后一条，中间等距；按钮数量随左栏宽度自适应，不横向滚动 |
| 左栏分隔条 | 拖动调整宽度（存 localStorage），双击复位 260 px |

状态栏显示当前词典的词条总数与名称；有关键字时在名称后显示「命中N条」，正则写错时显示「正则表达式有误」。多部词典时附带 `(当前/总数)`。每部词典的搜索词、翻页位置和选中行在切换时各自保留，刷新后按词典名恢复上次使用的词典。

### 与 Surfingkeys 的配合

- Surfingkeys 默认开启 `stealFocusOnLoad`，会撤销页面发起的聚焦：表现为打开页面或切换词典后光标不在搜索框。在 Surfingkeys 设置里关闭该项（或对本页禁用扩展）即可恢复。
- 普通点击词条正文后，键盘焦点交回左栏：顶层文档的快捷键（本页的 F5、Alt+←/→、Ctrl+L，以及 Surfingkeys 的映射）继续可用。
- 拖选文本时焦点留在词条内，Ctrl+C 复制的仍是词条内容。
- 若焦点确实在词条 iframe 里（例如用 Surfingkeys 的 `w` 选择 frame），按键由该 frame 内的 Surfingkeys 实例处理。用 `w` 回到顶层即可恢复。

## AI 对话

右侧面板和 `divi -d` 走同一个工具循环。服务端把词典做成只读工具交给模型，模型先查词头、再读正文，最后给出带引用的回答。网页端引用可点击，在中栏打开原词条；命令行端答案写 stdout，工具行与引用写 stderr。

这个功能**默认关闭**：不设 `DIVI_AI_URL` 与 `DIVI_AI_MODEL` 时 `divi` 完全不联网。没有内置模型。

```yaml
ai:
  url: https://api.example.com/v1/chat/completions
  model: deepseek-chat
  key: ${MOXUNA_API_KEY}
  reasoning: none
```

密钥用 `${NAME}` 引用，`divi` 自己从环境变量展开，变量不存在时按空值处理，因此密钥可以不写进文件。`--ai-config FILE` 可临时换一份 YAML 配置。

任何 OpenAI 兼容的 `chat/completions` 端点都行（本地 Ollama、vLLM、各家云服务），端点必须同时支持 `tools`（函数调用）和 SSE 流式输出。单次调用默认 120 秒超时，`DIVI_AI_TIMEOUT` 可设 5–600 秒；只有传输失败会重试一次。

不写 `reasoning` 时请求里不带 `reasoning_effort`，模型直接回答。写成 `none` / `low` / `medium` / `high` 才会开启。部分推理模型开思考后只返回 `reasoning_content`，正文为空，`divi` 会当成空回答；遇到这种情况把 `reasoning` 设为 `none`。

对话记录保存在浏览器 `localStorage`。启动时不打开 AI 面板；每次打开面板都从一条新对话开始，面板「历史」列全部会话。输入框按 `↑` 取上一条输入、`↓` 回退。右侧面板的「新对话」按钮或 `Alt+Shift+A` 只开新会话，不删历史。

公开部署时建议在反向代理加鉴权。**隐私**：对话历史、当前词条摘要和工具读到的词典正文都会发给配置的 provider，README 不替你做这个决定。

## 反查词典

`反查成语典` 这类词典的条目按概念列成语。把它和主词典一起启动：

```sh
divi main.mdx "00 反查/反查成语典/反查成语典.mdx"
```

也可在 `divi.yml` 里写成一个组：

```yaml
groups:
  反查:
    - main.mdx
    - 7 成语典故/00 反查/反查成语典/反查成语典
```

AI 用 `lookup_concept` 查它：`concept=贫穷`、`also=文学`，先按原词取条目求交，为空时再按「共享一个字的关键词」扩展，返回成语名和一句释义。

## 已知限制

- LZO 压缩的词典不支持（v1 老词典偶见），会给出明确错误
- `Encrypted=1/3`（需要用户识别码）的词典拒绝加载；对应的 `.mdd` 会被跳过
- `entry://` 只在本词典内跳转，不跨词典
- `@@@LINK=` 只在本词典内跳转
- 热更新只覆盖与 `.mdx` 同目录的 `.css` / `.js`；`.mdx` / `.mdd` 本身改动需要重启
- 根绝对路径资源在多词典下可能有歧义：先按 `Referer` 找所属词典，找不到再按加载顺序取第一个命中
- 终端渲染依赖词典自带的 CSS；没有可用 CSS 时按纯文本降级，图片不显示
- 颜色是 24-bit ANSI；不支持 truecolor 的终端可能显示转义序列，`TERM=dumb` 自动关闭

## 构建

```sh
cargo build --release
# 产物：target/release/divi
```

Windows 交叉编译（Linux 上）：

```sh
cargo install cargo-zigbuild
cargo zigbuild --release --target x86_64-pc-windows-gnu
# 产物：target/x86_64-pc-windows-gnu/release/divi.exe
```

仓库自带 GitHub Actions：Linux 构建 `divi`（含静态 musl 产物），Windows 用 zig 交叉编译 GNU 版 `divi.exe`。

## 更新记录

- **0.3.0**：更名为 `divi`；`divi 词 路径...` 可直接指定词典查词；组配置支持文件名简写、递归查找、反斜杠路径和 `~`；默认挂载前缀改为 `/divi`。
- **0.2.5**：CLI 查词按词典自带 CSS 渲染终端文本；`-d` 与网页共用 AI 工具循环；`--gloss` 离线按意思找词；配置文件合并为 YAML，支持 `groups:`；补 `--json`、`-g`、`--color` 与导出。
- **0.2.0**：一次加载多部词典；接口按词典命名空间化；词表索引惰性构建；同目录 CSS/JS 覆盖与热重载。
- **0.1.0**：首个版本，单文件 MDX/MDD 预览器。

## 许可证

MIT OR Apache-2.0 双许可，任选其一：[LICENSE-MIT](LICENSE-MIT)、[LICENSE-APACHE](LICENSE-APACHE)。
