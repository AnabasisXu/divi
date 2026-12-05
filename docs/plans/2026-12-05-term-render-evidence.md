# 终端渲染真实词典证据（2026-12-05）

对象：`/root/GitHub/divi` 工作树（含未提交的 `src/term_render.rs` 等改动）。
执行机：build；二进制 `prev 0.2.5 (built 2026-12-05 14:05 UTC)`。
词典：`索引成语典.mdx`（26971 词头）、`英语用法问答.mdx`（2459 词头），均在 `/data/dicts/`。

临时配置（写在 build `/tmp/prev-render-evidence.yml`，未改 `~/.config/prev/prev.yml`）：

```yaml
dicts: /data/dicts
group: cy
groups:
  cy: [索引成语典.mdx]
  ate: [英语用法问答.mdx]
```

## 运行命令

```sh
B=/data/build/target/debug/prev
C=/tmp/prev-render-evidence.yml
$B --ai-config $C -g cy  穷而后工 --no-color   > cy.nocolor.txt 2> cy.nocolor.err   # exit 0
$B --ai-config $C -g cy  穷而后工 --color      > cy.color.txt   2> cy.color.err     # exit 0
$B --ai-config $C -g cy  穷而后工 --json --color > cy.json.txt  2> cy.json.err      # exit 0
$B --ai-config $C -g ate "A and An" --no-color   > ate3.nocolor.txt 2> ate3.nocolor.err # exit 0
$B --ai-config $C -g ate "A and An" --color      > ate3.color.txt   2> ate3.color.err   # exit 0
$B --ai-config $C -g ate "A and An" --json --color > ate3.json.txt  2> ate3.json.err    # exit 0
```

判定方式：`python3` 读字节判 `b'\x1b'` 是否存在；`json.load()` 判可解析；对 `body` 再查 `<` 与 ESC。`cat -v` 仅用于显示 ESC。

## 汇总

| 词典 | 查询 | 模式 | 退出码 | stdout ESC | JSON | 结果 |
|---|---|---|---|---|---|---|
| 成语通检 | 穷而后工 | `--no-color` | 0 | 无 | — | 2 命中，均为导航/交叉引用文本 |
| 成语通检 | 穷而后工 | `--color` | 0 | 有（12 个 ANSI） | — | 仅命中标题着色，正文无样式 |
| 成语通检 | 穷而后工 | `--json --color` | 0 | 无 | 可解析，2 项 | body 纯文本 |
| 英语用法问答 | A and An | `--no-color` | 0 | 无 | — | 1 命中，正常问答正文 |
| 英语用法问答 | A and An | `--color` | 0 | 有（6 个 ANSI） | — | 仅命中标题着色 |
| 英语用法问答 | A and An | `--json --color` | 0 | 无 | 可解析，1 项 | body 纯文本，795 B |
| 英语用法问答 | hello | `--no-color` | 1 | 无 | — | stdout 报无匹配，无条目 |
| 英语用法问答 | hello | `--json --color` | 0 | 无 | 可解析，0 项 | 空输出 |
| — | 组 `nosuch` | `--no-color` | 2 | — | — | stderr 报错 |

`--color` 输出剥离 ANSI 后与 `--no-color` 逐字节相同（cy、ate 均 `True`），说明当前词典下颜色只作用于命中标题（序号/词头/词典名）。

## 索引成语典：穷而后工

`--no-color` 退出 0，无 ESC，146 B，完整 5 行：

```text
1. 穷而后工  [索引成语典]
   上一葉 类编词条索引下一葉

2. 穷而后工  [索引成语典]
   →（六）文学艺术
```

`--color` 退出 0，有 ESC（286 B），首行 `cat -v`：

```text
^[[38;2;130;140;155m1.^[[0m ^[[1;38;2;255;200;40m穷而后工^[[0m  ^[[38;2;130;140;155m[索引成语典]^[[0m
```

`--json --color` 退出 0，无 ESC，`json.load` 成功（2 项），关键字段：

```json
{"items":[{"body":"上一葉 类编词条索引下一葉","dict":0,"dict_name":"索引成语典","k_id":19846,"word":"穷而后工"},{"body":"→（六）文学艺术","dict":0,"dict_name":"索引成语典","k_id":19845,"word":"穷而后工"}],"query":"穷而后工"}
```

原始 HTML（服务 `/api/d/0/item/19846`）：

```html
<img src="/CYTJ0507.tif" width="100%"><br><center> <a href="/mdx-preview/api/d/0/item/506">上一葉</a> &nbsp;&nbsp;<a href="/mdx-preview/api/d/0/item/20140">类编词条索引</a>&nbsp;&nbsp;<a href="/mdx-preview/api/d/0/item/508">下一葉</a></center>
```

判断：该词条正文主体是一张扫描图 `CYTJ0507.tif`；词典无 `.mdd`，资源路由返回 404，终端只剩分页/索引文本，属**导航文本残留**，且正文图片静默丢失。

## 英语用法问答：A and An

`hello` 不在 2459 个词头中；经服务 `/api/d/0/lookup/a` 取真实词头，命中 `A and An`（k_id 15）。`--no-color` 退出 0，无 ESC，前 10 行（第 5 行尾部截断）：

```text
1. A and An  [英语用法问答]
   Question
   Should it be "a eucharistic minister" or "an eucharistic minister"? — Lesley, United States
   Answer
   When choosing between the articles 'a' and 'an,' you must listen to the sound at the beginning …（截断）
   • a dog [/d/ is a consonant sound]
   • an apple [/æ/ is a vowel sound]
   • a barnacle
   • an epidose
   • a chubby baby
```

`--color` 退出 0，有 ESC（958 B），首行 `cat -v`：

```text
^[[38;2;130;140;155m1.^[[0m ^[[1;38;2;255;200;40mA and An^[[0m  ^[[38;2;130;140;155m[英语用法问答]^[[0m
```

`--json --color` 退出 0，无 ESC，`json.load` 成功（1 项），body 795 B、无 `<`、无 ESC；开头：

```json
{"items":[{"body":"Question\nShould it be \"a eucharistic minister\" or \"an eucharistic minister\"? — Lesley, United States\nAnswer\n…","dict":0,"dict_name":"英语用法问答","k_id":15,"word":"A and An"}],"query":"A and An"}
```

原始 HTML：`<link rel="stylesheet" type="text/css" href="ate.css"/>`，正文用 `div.header / div.question / div.answer` 等 class。另有 `able`（k_id 20）仅含链接列表，渲染为 `• "Was able to" and "Have been able to"`，是纯链接型词条的导航残留。

## CSS / 资源检查

```sh
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:3131/mdx-preview/api/d/0/res/ate.css      # 404
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:3132/mdx-preview/api/d/0/res/CYTJ0507.tif # 404
curl -s http://127.0.0.1:3131/mdx-preview/api/d/0/lookup/a   # items 含 ["A and An",15]
find /data/dicts -maxdepth 2 -type f \( -iname '*.mdd' -o -iname '*.css' \) -printf '%f %s\n'
```

（服务分别以 `-g ate --port 3131`、`-g cy --port 3132` 启动。）

- 代码只从词条 HTML 的 `<link ... .css>` 取样式表，再经 `dict.resource()` 取内容（`src/main.rs:1114-1126`）；不会扫描词典同目录的 `.css`。
- `A and An` 链接 `ate.css`，但 `/api/d/0/res/ate.css` 返回 **404 NOT_FOUND**，词典目录无 `.mdd`。
- 同目录有 `zhcydcd.css`（628 B，`chengyu/biaoti/neirong/pingyi` 等 class），但两部词典的词条都没有引用它；旁边的 `成语词典.mdx` 为 0 B，未加载。
- 降级表现：无可用 CSS 时不生成样式表，HTML 被折成纯文本；`img` 丢失、链接保留文字、分页/索引文字残留，正文不套用 CSS 颜色/缩进/字体，`--color` 只影响命中标题。

## 分类覆盖

| 类别 | 证据 |
|---|---|
| 正常 | `A and An`：exit 0，1 命中，Question/Answer/列表完整，JSON 可解析 |
| 导航文本残留 | `穷而后工` k_id 19846：只剩“上一葉 类编词条索引下一葉”；`able` 只剩链接文字 |
| 重复命中 | `穷而后工` 同名词头 2 条（19846 页面 + 19845 分类）；`守株待兔` 3 条（9511 页面 + 9509/9510 分类） |
| 空输出 | `hello --json`：exit 0，`{"items":[],"query":"hello"}`；文本模式 exit 1，stdout 仅 `prev: no entry matches "hello"` |
| 报错 | `-g nosuch`：exit 2，stdout 空，stderr `prev: unknown group "nosuch": available: ate, cy, 中华…` |

## 限制

- 这两部词典都无法提供实际可解析的 CSS（一个未链接，一个资源 404），因此本证据只能证明“无 CSS 降级路径”，CSS 生效路径未由真实词典覆盖。
- 成语通检的释义主体是图片，缺少 `.mdd` 时终端无法呈现；本文件如实记录该缺口，未用合成词条替代。
