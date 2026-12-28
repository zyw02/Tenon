#!/usr/bin/env python3
"""Generate the standalone developer manual (requires markdown-it-py, beautifulsoup4)."""
import argparse
from collections import Counter
from html import escape
from pathlib import Path
import re
from urllib.parse import unquote, urlsplit

from bs4 import BeautifulSoup
from markdown_it import MarkdownIt

ROOT = Path(__file__).resolve().parents[1]
DOCS = ROOT / "docs/ctx-sdk"
BUNDLE = [
    ("开发手册", (("handbook-plugins", "使用 plugin-sdk 开发 Rust 插件"),
                 ("handbook-runtime", "构建、加载与更新插件"),
                 ("handbook-host", "宿主与跨进程接入"))),
    ("SDK 接口", (("sdk", "SDK 接口参考"),
                 ("ctx", "ctx 运行时上下文"),
                 ("release-api", "内置构建与接口范围"),
                 ("dylib-api", "动态库构建与接口边界"))),
    ("专题参考", (("protocol", "跨进程服务调用与错误处理"),
                 ("distributed-routing", "实例发现与定向调用"),
                 ("channels", "插件并发控制"),
                 ("compatibility", "Cordis 兼容范围"),
                 ("quickstart", "Rust 插件快速入门"),
                 ("manifest", "插件清单与运行配置"))),
]
EXAMPLES = {
    ROOT / "examples/dynamic-assembly/commands.txt": "text",
    **{ROOT / f'sdk/interop/basic/{name}.rs': 'rust'
       for name in ('api', 'echo', 'events', 'caller', 'listener', 'browser', 'builtin',
                    'memory_api', 'recall', 'scoped_reader', 'dev', 'children', 'replicas')},
    ROOT / 'sdk/interop/basic/Cargo.toml': 'toml',
    ROOT / 'sdk/interop/profiles/basic/profile.json': 'json',
    ROOT / 'sdk/interop/profiles/discovery/profile.json': 'json',
}
MARKUP = MarkdownIt("commonmark", {"html": False}).enable("table")
HEADING = re.compile(r"^h[1-6]$")
PRIVATE_PATH = re.compile(
    r'(?<![\w.\-/])/(?:root|home|Users|mnt|tmp|workspace|workspaces|var/(?:tmp|log))/'
    r'|file://|[a-z]:[\\/]Users[\\/]|(?:sdk|interop|cordis)/tests/|verification/', re.I)
INTERNAL_COPY = re.compile(r'联调|验证版|原型设计|工作区修正版|答辩|各单位|正文与核心示例|\bdefen[cs]e\b', re.I)
ANCHOR = re.compile(r'<a id="([a-zA-Z0-9_.-]+)"></a>')


def slug(title):
    return re.sub(r"[^\w\s-]", "", title.lower()).replace(" ", "-")


PHASES = {"Setup": "启动", "Call": "调用", "Cleanup": "清理"}


def ctx_overview(source):
    """Build the full method table from the six chapter indexes, never a second API list."""
    groups = {n: title for title, n in re.findall(
        r"^\| \[([^]]+)\]\(#ctx-(0[2-7])\) \| [^|]+\|$", source, re.M)}
    rows, methods = [], []
    group = None
    for line in source.splitlines():
        heading = re.match(r"^## (\d+)\s", line)
        if heading:
            group = groups.get(heading[1])
        if not line.startswith("| [`ctx."):
            continue
        method, stages, purpose = (s.strip() for s in line.strip("|").split("|"))
        link = re.fullmatch(r"\[`(ctx\.\w+)`\]\(#\1\)", method)
        if not group or not link:
            raise ValueError(f"Invalid ctx index entry: {line}")
        phase = " · ".join(PHASES[s.strip()] for s in stages.split("·"))
        methods.append(link[1])
        rows.append(f"| {len(rows)+1} | {method} | {purpose} | {group} | {phase} |")
    details = re.findall(r"^### (ctx\.\w+)$", source, re.M)
    if not methods or len(set(methods)) != len(methods) or Counter(details) != Counter(methods):
        raise ValueError("Each ctx method must have one index row and one detail heading")
    marker = '<a id="ctx-01"></a>'
    if source.count(marker) != 1:
        raise ValueError("Missing ctx chapter index")
    overview = [
        '<a id="ctx-methods"></a>', '', '## ctx 方法总表', '',
        f'共列出 **{len(rows)} 个方法**。仅限常驻 Rust 插件的方法已单独标明。点击方法名查看签名、调用条件和示例。',
        '', '| 序号 | 方法 | 用途 | 分类 | 可用阶段 |', '|---|---|---|---|---|',
        *rows, '',
        '按方法名统计，同一方法在多个阶段只计一次。`ctx.get` 由 `Get` 提供，实例发现和定向调用由 `RoutingExt` 提供。'
        '服务契约生成的专用方法不计入总数。', '', marker,
    ]
    return source.replace(marker, "\n".join(overview))


def public_source(path):
    lines = []
    internal = False
    for line in path.read_text(encoding="utf-8").splitlines(keepends=True):
        if line.strip() == '<!-- repository-only -->' and not internal:
            internal = True
        elif line.strip() == '<!-- /repository-only -->' and internal:
            internal = False
        elif 'repository-only -->' in line:
            raise ValueError(f'Invalid publication marker in {path.name}')
        elif not internal:
            lines.append(line)
    if internal:
        raise ValueError(f'Unclosed publication marker in {path.name}')
    source = ''.join(lines)
    return ctx_overview(source) if path.name == 'ctx.md' else source


def decorate_ctx(body):
    table = body.find(id="ctx--ctx-methods").find_next("table")
    table["id"] = "ctx-method-table"
    table["aria-label"] = "ctx 方法总表"
    rows = table.select("tbody tr")
    categories = Counter()
    for row in rows:
        cells = row.find_all("td")
        categories[cells[3].get_text()] += 1
        stages = cells[4].get_text().split(" · ")
        row["data-phases"] = " ".join(k for k, v in PHASES.items() if v in stages)
        dest = body.find(id=cells[1].a["href"][1:])
        detail = dest.find_next(HEADING)
        if detail.get_text(strip=True) != cells[1].get_text(strip=True):
            raise ValueError(f"Wrong ctx method destination: {cells[1]}")
        back = body.new_tag("a", attrs={"class": "ctx-back", "href": "#ctx--ctx-methods"})
        back.string = "返回方法总表"
        detail.insert_before(back)
    for th in table.find_all("th"):
        th["scope"] = "col"
    opts = "".join(f'<option value="{escape(g)}">{escape(g)}（{n}）</option>'
                   for g, n in categories.items())
    phases = "".join(f'<option value="{k}">{v} {k}</option>' for k, v in PHASES.items())
    controls = BeautifulSoup(f"""
<div id="ctx-filters" role="search" aria-label="筛选 ctx 方法" hidden>
 <input type="search" aria-label="查找方法名或用途" placeholder="查找方法名或用途" aria-controls="ctx-method-table">
 <select aria-label="方法分类" aria-controls="ctx-method-table"><option value="">全部分类</option>{opts}</select>
 <select aria-label="可用阶段" aria-controls="ctx-method-table"><option value="">全部阶段</option>{phases}</select>
 <button type="button">重置</button><span role="status" aria-live="polite"></span>
</div>""", "html.parser")
    table.parent["class"].append("ctx-overview")
    table.parent.insert_before(controls.div)
    return len(rows)


def section(path, key):
    source = public_source(path)
    # Preserve explicit heading aliases without interpreting other raw HTML.
    aliases = []
    def remember(match):
        aliases.append((source.count("\n", 0, match.start()), match[1]))
        return ""
    cleaned = ANCHOR.sub(remember, source)
    env = {}
    tokens = MARKUP.parse(cleaned, env)
    chunks = []
    for token in tokens:
        if token.type == "heading_open":
            chunks.append([])
            while aliases and aliases[0][0] <= token.map[0]:
                chunks[-1].append(aliases.pop(0)[1])
    body = BeautifulSoup(MARKUP.renderer.render(tokens, MARKUP.options, env), "html.parser")
    headings = body.find_all(HEADING)
    for h, names in zip(headings, chunks, strict=True):
        for name in names:
            h.insert_before(body.new_tag("a", attrs={"id": name}))
    first = body.find("h1")
    anchors = {"": key}
    if first:
        anchors[slug(first.get_text("", strip=True))] = key
        first.decompose()
    seen = Counter()
    sidebar = []
    for h in body.find_all(HEADING):
        level = int(h.name[1])
        label = h.get_text().strip()
        base = slug(label)
        number = seen[base]
        seen[base] += 1
        name = f"{base}-{number}" if number else base
        h["id"] = f"{key}--{name}"
        anchors[name] = h["id"]
        h.name = f"h{min(level + 1, 6)}"
        if level == 2:
            sidebar.append((h["id"], label))
    for a in body.select("a[id]"):
        name = a["id"]
        a["id"] = anchors[name] = f"{key}--{name}"
    return body, anchors, sidebar


def decorate(body, source, pages):
    for link in body.select("a[href]"):
        url = urlsplit(link["href"])
        if url.scheme or url.netloc:
            continue
        target = (source.parent / unquote(url.path)).resolve() if url.path else source
        frag = unquote(url.fragment)
        if target in pages:
            if frag not in pages[target]:
                raise ValueError(f'Broken section link in {source.name}: {target.name}#{frag}')
            link["href"] = "#" + pages[target][frag]
        elif target in EXAMPLES:
            paragraph = link.parent
            label = body.new_tag('strong')
            label.string = str(target.relative_to(ROOT))
            link.replace_with(label)
            pre = body.new_tag('pre')
            code = body.new_tag('code', attrs={'class': 'language-' + EXAMPLES[target]})
            code.string = target.read_text(encoding='utf-8')
            pre.append(code)
            paragraph.insert_after(pre)
        else:
            reference = str(target.relative_to(ROOT)) + (f"#{frag}" if frag else "")
            del link["href"]
            link.name = "span"
            link["class"] = "repo-ref"
            code = body.new_tag("code")
            code.string = reference
            link.append("（")
            link.append(code)
            link.append("）")
    for table in body.select("table"):
        wrap = body.new_tag("div", attrs={"class": "table-wrap", "tabindex": "0"})
        table.wrap(wrap)
    for pre in body.select("pre"):
        code = pre.find("code")
        lang = next((c.removeprefix("language-") for c in code.get("class", [])
                     if c.startswith("language-")), "text") if code else "text"
        wrap = body.new_tag("div", attrs={"class": "snippet"})
        pre.wrap(wrap)
        head = body.new_tag("div", attrs={"class": "code-head"})
        head.append(lang.upper())
        button = body.new_tag("button", attrs={"type": "button", "class": "copy", "hidden": ""})
        button.string = "复制代码"
        head.append(button)
        pre.insert_before(head)


def build():
    pages = {}
    groups = []
    for group, chapters in BUNDLE:
        entries = []
        for key, title in chapters:
            source = DOCS / f"{key}.md"
            body, pages[source], sidebar = section(source, key)
            entries.append((source, key, title, body, sidebar))
        groups.append((group, entries))
    pages[DOCS / "developer.html"] = {
        ident: ident for anchors in pages.values() for ident in anchors.values()
    }
    nav, content = [], []
    for group, entries in groups:
        nav.append(f'<div class="nav-group"><p>{escape(group)}</p>')
        for source, key, title, body, sidebar in entries:
            decorate(body, source, pages)
            if key == "ctx":
                method_count = decorate_ctx(body)
            link = f'<a href="#{key}">{escape(title)}</a>'
            if sidebar:
                subs = "".join(f'<li><a href="#{ident}">{escape(label)}</a></li>'
                               for ident, label in sidebar)
                nav.append(f'<details open><summary>{link}</summary><ul>{subs}</ul></details>')
            else:
                nav.append(f'<div class="nav-item">{link}</div>')
            content.append(f'<article id="{key}" aria-labelledby="{key}-title">'
                           f'<p class="eyebrow">{escape(group)}</p>'
                           f'<h2 id="{key}-title">{escape(title)}</h2>{body}</article>')
        nav.append("</div>")
    rendered = (TEMPLATE.replace("@@NAV@@", "".join(nav)).replace("@@BODY@@", "\n".join(content))
                .replace("@@METHODS@@", str(method_count)))
    # Navigation and hand-written shortcuts must point at real fragments too.
    targets = re.findall(r'\bid="([^"]+)"', rendered)
    if len(targets) != len(set(targets)):
        raise ValueError("Developer HTML contains duplicate anchors")
    missing = set(re.findall(r'href="#([^"]+)"', rendered)) - set(targets)
    if missing:
        raise ValueError(f"Unresolved developer HTML links: {sorted(missing)}")
    if PRIVATE_PATH.search(rendered) or INTERNAL_COPY.search(rendered):
        raise ValueError("Developer HTML contains an internal reference or environment path")
    if re.search(r'\bSDK\s+v?\d+\.\d+\.\d+\b', rendered, re.I):
        raise ValueError('Developer HTML must not advertise an SDK release')
    return rendered


TEMPLATE = """<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>插件开发手册</title>
<style>
:root{color-scheme:light;--paper:#f5f6f2;--panel:#fff;--ink:#152723;--dim:#4d615b;--edge:#d2dbd4;--accent:#0d634c;--dark:#102921;--code:#102720;--soft:#e9f3ed}
*{box-sizing:border-box}body{margin:0;background:var(--paper);color:var(--ink);font:16px/1.68 system-ui,sans-serif}a{color:var(--accent);text-underline-offset:.2em;overflow-wrap:anywhere}button,input{font:inherit}button,a,input,summary{touch-action:manipulation}:focus-visible{outline:3px solid #b45117;outline-offset:3px}[hidden]{display:none!important}
header{background:var(--dark);color:#f2faf4;border-bottom:4px solid #73c6a4}header .bar{padding:.8rem 1.5rem;max-width:1320px;margin:auto;display:flex;align-items:center;justify-content:space-between;gap:1rem}header a{color:#fff}.brand{font-weight:750;letter-spacing:.05em}
.frame{max-width:1320px;margin:auto;display:grid;grid-template-columns:17rem minmax(0,1fr);gap:2rem;padding:1.5rem}.rail{position:sticky;top:1rem;max-height:calc(100vh - 2rem);overflow:auto;align-self:start;padding:.3rem .8rem .8rem .1rem}.rail>summary{cursor:pointer;font-weight:700}.rail ul{margin:0;padding:0 0 .25rem 1.2rem;list-style:none}.rail li a,.nav-item a{display:block;padding:.12rem 0}.rail a{text-decoration:none}.rail a:is(:hover,:focus-visible){text-decoration:underline}.nav-group{padding:.5rem 0;border-bottom:1px solid var(--edge);font-size:.87rem}.nav-group p{color:var(--dim);margin:0 0 .25em;font-weight:750}.nav-group summary{padding:.14em 0;cursor:pointer}.nav-group summary a,.nav-item>a{font-weight:650}.nav-item{padding-left:1em}.rail li{margin:.14rem 0}
.hero,article,.search{background:var(--panel);border:1px solid var(--edge);border-radius:12px}.hero{padding:clamp(1.15rem,4vw,2.9rem);background:linear-gradient(120deg,#edf5ed 0%,#fff 85%)}h1{font-size:clamp(2rem,4vw,3.15rem);line-height:1.15;margin:.2em 0 .45em;letter-spacing:-.035em}.hero p:not(.eyebrow){max-width:42rem;color:var(--dim)}.eyebrow{font-size:.78rem;font-weight:750;color:var(--accent);letter-spacing:.12em;margin:0 0 .5em}.quicklinks{display:flex;gap:.55rem;flex-wrap:wrap}.quicklinks a{border:1px solid #a2c6b5;border-radius:6px;background:#fff;padding:.33em .75em;font-size:.9rem;text-decoration:none}.quicklinks a:hover{background:var(--soft)}.search{margin:1rem 0;padding:1rem 1.25rem}.search label{display:block;font-weight:700;margin-bottom:.25rem}.search input{width:min(100%,40rem);padding:.46rem .72rem;border:1px solid #8b9e94;border-radius:6px;background:#fff;color:var(--ink)}.results{padding-left:1.3rem}.results li{margin:.35rem 0}.note,#search-status{color:var(--dim);font-size:.86rem}.note{margin:.8rem 0}.repo-ref code{white-space:normal;overflow-wrap:anywhere}
article{margin:1rem 0;padding:clamp(1rem,3vw,2.1rem)}[id]{scroll-margin-top:1rem}article:target,h3:target,h4:target{outline:2px solid #528d76;outline-offset:3px}article h2{line-height:1.28;font-size:1.7rem;margin:.1em 0 .65em}article h3{font-size:1.24rem;margin:1.65em 0 .5em;border-bottom:1px solid var(--edge);padding-bottom:.26em}article h4{margin:1.35em 0 .45em}article :is(p,li){overflow-wrap:anywhere}article p{margin:.65em 0}article .eyebrow{margin:0}hr{border:0;border-top:1px solid var(--edge)}blockquote{border-left:3px solid #83b9a1;padding-left:1em;margin:1em 0;color:var(--dim)}code,pre{font-family:ui-monospace,Consolas,monospace}code{font-size:.88em}p code,li code,td code{padding:.1em .22em;background:#edf1ee;border-radius:3px}.snippet{margin:1em 0;border-radius:7px;overflow:hidden;background:var(--code);color:#effbf2}.code-head{padding:.25rem .85rem;background:#244039;color:#e1f0e8;font-size:.77rem;display:flex;align-items:center;justify-content:space-between;min-height:2rem}.copy{background:transparent;border:1px solid #99b8ab;border-radius:4px;color:#fff;font-size:.76rem;padding:0 .45rem;cursor:pointer}pre{margin:0;padding:.95rem;overflow:auto;font-size:.94rem;tab-size:4}.table-wrap{overflow:auto;margin:.9em 0}.table-wrap table{border-collapse:collapse;width:100%;font-size:.91rem}.table-wrap :is(th,td){border:1px solid var(--edge);padding:.47rem .65rem;vertical-align:top}.table-wrap th{text-align:left;background:var(--soft)}.table-wrap tr:nth-child(even){background:#fafbf9}footer{border-top:1px solid var(--edge);margin:1.25rem 0;padding:1rem 0;color:var(--dim);font-size:.87rem}
@media(max-width:780px){.frame{display:block;padding:1rem}.rail{position:static;max-height:none;margin-bottom:1rem;background:var(--panel);border:1px solid var(--edge);border-radius:8px;padding:.55rem .85rem}header .bar{padding:.75rem 1rem}.table-wrap table{min-width:32rem}article{margin:.8rem 0}}
@media print{body,.hero,article{background:white}.frame{display:block;padding:0}.rail,.search,.copy,.quicklinks,header,footer{display:none!important}article,.hero{border:0;padding:0}.snippet,.code-head{background:#eee;color:#000}pre{white-space:pre-wrap;overflow-wrap:anywhere}a{color:#222}.table-wrap{overflow:visible}}
.ctx-shortcut{display:block;margin:.7rem 0 .2rem;padding:.42rem .7rem;background:var(--soft);border-left:3px solid var(--accent);font-size:.9rem;font-weight:650}
#ctx--ctx-methods{display:block}#ctx--ctx-methods+h3{margin-top:.35em}
.ctx-back{float:right;margin-top:.1em;font-size:.83rem;text-decoration:none}.ctx-back:hover{text-decoration:underline}
#ctx-filters{display:flex;align-items:center;gap:.55rem;flex-wrap:wrap;margin:1rem 0 .55rem}
#ctx-filters :is(input,select,button){height:2.35rem;min-width:0;padding:.26rem .6rem;background:white;color:var(--ink);font:inherit;font-size:.9rem;border:1px solid #92aa9e;border-radius:6px}
#ctx-filters input{flex:1 1 12rem}#ctx-filters button{cursor:pointer;color:var(--accent);border-color:var(--edge)}#ctx-filters button:hover{background:var(--soft)}
#ctx-filters span{font-size:.88rem;color:var(--dim);font-variant-numeric:tabular-nums}
.ctx-overview{margin-top:.4rem;overflow:visible}
#ctx-method-table{border-collapse:separate;border-spacing:0;border-bottom:1px solid var(--edge);border-right:1px solid var(--edge)}
#ctx-method-table :is(th,td){border-right:0;border-bottom:0;vertical-align:middle;line-height:1.5}
#ctx-method-table th{position:sticky;top:0;z-index:1;box-shadow:0 1px var(--edge)}
#ctx-method-table :is(th,td):first-child{width:3.4rem;text-align:center;font-variant-numeric:tabular-nums;color:var(--dim)}
#ctx-method-table td:nth-child(2) code{font-size:.84rem;font-weight:600;background:transparent;padding:0}
@media screen and (min-width:1091px){#ctx-method-table th:nth-child(2){width:16.5rem}}
#ctx-method-table :is(th,td):nth-child(n+4){white-space:nowrap;font-size:.85rem}
#ctx-method-table tr:is(:hover,:focus-within){background:#edf6f0}
@media screen and (min-width:1091px) and (max-width:1230px){
  #ctx-method-table :is(th,td){padding:.42rem .32rem}
  #ctx-method-table :is(th,td):first-child{width:2.8rem}
  #ctx-method-table th:nth-child(2){width:15.6rem}
}
@media screen and (max-width:1090px){
  #ctx-method-table{display:block;min-width:0;border:0}
  #ctx-method-table thead{position:absolute;clip-path:inset(50%);width:1px;height:1px;overflow:hidden}
  #ctx-method-table tbody{display:block}
  #ctx-method-table tr{display:grid;grid-template-columns:2rem auto 1fr;align-items:baseline;gap:.18rem .7rem;padding:.6rem .3rem;border-top:1px solid var(--edge)}
  #ctx-method-table tr td,#ctx-method-table tr td:first-child{border:0;padding:0;width:auto;font-size:.88rem}
  #ctx-method-table td:nth-child(2),#ctx-method-table td:nth-child(3){grid-column:2/-1}
  #ctx-method-table td:nth-child(4){grid-column:2}
  #ctx-method-table td:nth-child(n+4){color:var(--dim);font-size:.79rem}
}
@media screen and (max-width:540px){
  #ctx-filters input{flex-basis:100%}#ctx-filters select{flex:1 1 45%}
  #ctx-method-table tr{grid-template-columns:1.5rem auto 1fr;column-gap:.45rem}
  #ctx-method-table td:nth-child(n+4){white-space:normal}
  .ctx-back{display:block;float:none;margin-top:1rem}.ctx-back+h4{margin-top:.15rem}
}
@media print{#ctx-filters,.ctx-back{display:none!important}#ctx-method-table tr[hidden]{display:table-row!important}#ctx-method-table tr{break-inside:avoid}#ctx-method-table th{position:static}#ctx-method-table td:nth-child(n+4){white-space:normal}}
</style>
</head>
<body id="top">
<header><div class="bar"><span class="brand">Kernel</span></div></header>
<div class="frame">
<details class="rail" open><summary>文档目录</summary><nav aria-label="文档目录"><a class="ctx-shortcut" href="#ctx--ctx-methods">ctx 方法总表（@@METHODS@@）</a>@@NAV@@</nav></details>
<main>
<div class="hero"><h1>插件开发手册</h1>
<p>使用 plugin-sdk 声明服务、事件和 Hook。插件可随宿主编译，也可独立构建为动态库，运行期间按需装入。</p>
<div class="quicklinks"><a href="#handbook-plugins">插件开发</a><a href="#handbook-plugins--运行随附示例">运行示例</a><a href="#handbook-runtime">构建、加载与更新</a><a href="#handbook-runtime--已运行的插件如何调用新服务">运行时发现新服务</a><a href="#handbook-host--底座进程入口">启动底座</a><a href="#handbook-host--在应用中嵌入宿主">嵌入宿主</a><a href="#handbook-host--跨进程装配">跨进程接入</a><a href="#sdk">SDK 接口</a><a href="#ctx--ctx-methods">ctx 方法总表（@@METHODS@@）</a></div></div>
<div class="search" hidden><label for="search">全文搜索</label><input id="search" type="search" placeholder="例如：ctx.provide、scheduling、waterfall" aria-controls="results"><p id="search-status" role="status"></p><ol class="results" id="results" hidden></ol></div>
@@BODY@@
<footer><a href="#top">返回顶部</a></footer>
</main>
</div>
<script>
(() => {
  const search = document.querySelector('#search');
  const status = document.querySelector('#search-status');
  const results = document.querySelector('#results');
  const index = [];
  const normalize = text => text.replace(/\\s+/g, ' ').toLowerCase();
  for (const article of document.querySelectorAll('main article')) {
    const chapter = article.querySelector('h2').textContent;
    let row = null;
    for (const node of article.children) {
      if (/^H[2-6]$/.test(node.tagName)) {
        row = { title: node.textContent, chapter, id: node.id, text: '' };
        index.push(row);
      } else if (row) row.text += ' ' + node.textContent;
    }
  }
  index.forEach(row => { row.text = normalize(row.text); row.label = normalize(row.title + ' ' + row.chapter); });
  search.addEventListener('input', () => {
    const query = normalize(search.value).trim();
    results.replaceChildren();
    results.hidden = true;
    status.textContent = '';
    if (!query) return;
    const terms = query.split(' ');
    const matches = index.filter(row => terms.every(term => row.label.includes(term) || row.text.includes(term)));
    matches.sort((a, b) => Number(b.label.includes(query)) - Number(a.label.includes(query)));
    status.textContent = matches.length ? `找到 ${matches.length} 个章节，显示前 ${Math.min(20, matches.length)} 个。` : '未找到匹配章节。';
    for (const row of matches.slice(0, 20)) {
      const item = document.createElement('li'), link = document.createElement('a');
      link.href = '#' + row.id;
      link.textContent = row.title === row.chapter ? row.title : row.chapter + ' › ' + row.title;
      item.append(link);
      results.append(item);
    }
    results.hidden = !matches.length;
  });
  document.querySelector('.search').hidden = false;
  const filters = document.querySelector('#ctx-filters');
  const keyword = filters.querySelector('input');
  const [category, phase] = filters.querySelectorAll('select');
  const count = filters.querySelector('[role=status]');
  const methods = Array.from(document.querySelectorAll('#ctx-method-table tbody tr'), tr => ({
    tr, category: tr.cells[3].textContent, phases: tr.dataset.phases.split(' '),
    text: normalize(tr.cells[1].textContent + '() ' + tr.textContent + ' ' + tr.dataset.phases)
  }));
  function filterMethods() {
    const terms = normalize(keyword.value).trim().split(' ');
    let found = 0;
    for (const item of methods) {
      item.tr.hidden = !!((category.value && item.category !== category.value)
        || (phase.value && !item.phases.includes(phase.value))
        || !terms.every(term => item.text.includes(term)));
      if (!item.tr.hidden) found++;
    }
    count.textContent = found ? found + ' / ' + methods.length + ' 个方法' : '无匹配方法，请调整筛选条件';
  }
  filters.addEventListener('input', filterMethods);
  filters.querySelector('button').addEventListener('click', () => {
    category.value = phase.value = keyword.value = '';
    filterMethods();
    keyword.focus();
  });
  filterMethods();
  filters.hidden = false;
  for (const button of document.querySelectorAll('.copy')) {
    button.hidden = false;
    button.addEventListener('click', async () => {
      const code = button.closest('.snippet').querySelector('code');
      try {
        await navigator.clipboard.writeText(code.textContent);
        button.textContent = '已复制';
      } catch {
        const range = document.createRange(), selection = window.getSelection();
        range.selectNodeContents(code);
        selection.removeAllRanges();
        selection.addRange(range);
        button.textContent = document.execCommand('copy') ? '已复制' : '已选中，请手动复制';
      }
      window.setTimeout(() => { button.textContent = '复制代码'; }, 2200);
    });
  }
  if (window.matchMedia('(max-width:780px)').matches) document.querySelector('.rail').open = false;
})();
</script>
</body>
</html>
"""


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=DOCS / "developer.html")
    args = parser.parse_args()
    args.output.write_text(build(), encoding="utf-8")
    print(args.output)
