#!/usr/bin/env python3
"""Refresh the developer guide in the existing offline API reference."""
import json
import re
import sys
from html import escape
from pathlib import Path

from bs4 import BeautifulSoup
from markdown_it import MarkdownIt
from pygments import highlight
from pygments.formatters import HtmlFormatter
from pygments.lexers import get_lexer_by_name

ROOT = Path(__file__).resolve().parents[1]
SECTION = '<a id="sdk-13"></a>'
TITLE = "Rust 动态库插件开发手册"
MARKUP = MarkdownIt("commonmark", {"html": True}).enable("table")


def parse(html):
    return BeautifulSoup(html, "html.parser")


def anchor(label, href, **attrs):
    extra = "".join(f' {key}="{escape(value)}"' for key, value in attrs.items())
    return parse(f'<a href="{escape(href)}"{extra}>{escape(label)}</a>').a


def render(body):
    section = parse(MARKUP.render(body))
    headings = []
    for entry in section.select("a[id]"):
        heading = entry.find_next(re.compile(r"^h[23]$"))
        heading["id"] = entry["id"]
        headings.append((heading.name, heading["id"], heading.get_text()))
        heading.append(anchor("#", f'#{heading["id"]}', **{"class": "perma", "aria-label": "本节链接"}))
        entry.decompose()
    for node in section.select("pre"):
        code = node.code
        language = code.get("class", ["language-text"])[0].removeprefix("language-")
        raw = code.get_text()
        content = (
            highlight(raw, get_lexer_by_name(language), HtmlFormatter(nowrap=True))
            if language in {"rust", "sh", "json"}
            else escape(raw)
        )
        block = (
            f'<div class="block"><div class="caption">{language.upper()}'
            f'<button type="button">复制</button></div><pre class="highlight">'
            f'<code class="language-{language}">{content}</code></pre></div>'
        )
        node.replace_with(parse(block).div)
    for table in section.select("table"):
        table.wrap(parse('<div style="overflow-x:auto"></div>').div)
    return section, headings


def install_section(document, guide, manual=False):
    # In the API reference the guide is the last chapter. The standalone
    # manual reuses only the surrounding header, sidebar and reader controls.
    if manual:
        document.article.clear()
        heading = document.new_tag("h1")
        heading.string = "AIOS 插件开发手册"
        document.article.append(heading)
        document.nav.clear()
        document.title.string = "AIOS · 插件开发手册"
        document.header.find("b").string = "AIOS 插件开发"
        document.header.find(href="sdk.md")["href"] = "plugin-guide.md"
    else:
        old = document.find(id="sdk-13")
        for sibling in list(old.next_siblings):
            sibling.extract()
        old.decompose()
        for entry in document.nav.select('[data-group="sdk-13"]'):
            entry.decompose()
    block, headings = render(guide)
    for node in list(block.contents):
        document.article.append(node)
    for tag, identifier, title in headings:
        document.nav.append(anchor(title, "#" + identifier, **{"data-group": "sdk-13", "class": tag}))
    if not document.header.find(href="plugin-guide.html"):
        document.header.find(href="sdk.html").insert_before(anchor("插件开发手册", "plugin-guide.html"))
    return headings


def update(current, output):
    guide = (ROOT / "docs/ctx-sdk/dylib.md").read_text().split("\n", 2)[2].lstrip()
    # Source paths remain meaningful after extracting the manual on its own.
    guide = re.sub(r'\[([^\]]+)\]\(\.\./\.\./([^\)]+)\)', r'\1（`\2`）', guide)
    guide = re.sub(r"^### ", "#### ", guide, flags=re.M)
    guide = re.sub(r"^## ", "### ", guide, flags=re.M)
    guide = f"{SECTION}\n\n## {TITLE}\n\n{guide}"
    output.mkdir(parents=True, exist_ok=True)
    sdk_md = (current / "sdk.md").read_text().split(SECTION, 1)[0].rstrip()
    sdk_raw = (current / "sdk.html").read_text()
    sdk = parse(sdk_raw)
    headings = install_section(sdk, guide)
    manual = parse(sdk_raw)
    install_section(manual, guide, manual=True)
    ctx = parse((current / "ctx.html").read_text())
    if not ctx.header.find(href="plugin-guide.html"):
        ctx.header.find(href="sdk.html").insert_before(anchor("插件开发手册", "plugin-guide.html"))

    index_raw = (current / "index.html").read_text()
    start = index_raw.index("const docs = ")
    end = index_raw.index("\nconst $=s=>", start)
    placeholder = "AIOS_EMBEDDED_DOCS_PLACEHOLDER"
    index = parse(index_raw[:start] + "const docs = " + placeholder + ";" + index_raw[end:])
    intro = index.select_one("#top > p")
    entry = intro.find("a", href="plugin-guide.html") or intro.find("a", attrs={"data-api": "sdk-13"})
    entry.replace_with(anchor("从这里开始编写插件 →", "plugin-guide.html"))
    bucket = index.select_one("#sdk-13")
    bucket.select_one(".title a").replace_with(anchor("打开开发手册 →", "plugin-guide.html"))
    bucket.select_one(".lead").string = "使用 AIOS 原生 SDK 定义契约、编写和交付插件，在运行时装配服务、替换实现并挂接 Hook。"
    labels = {
        "sdk-13-layout": ("源码目录", "contracts/src/lib.rs", "查找共享契约及插件的开发入口。"),
        "sdk-13-profile": ("产品 profile", "profile.json", "统一配置插件选用、启动制品和运行预算。"),
        "sdk-13-scheduling": ("并发与副本", "scheduling", "声明单实例能力，配置宿主配额。"),
        "sdk-13-bridge": ("跨进程部署", "aios-bridge", "在提供方宿主装载动态库，按授权发布服务。"),
    }
    table = bucket.tbody
    for obsolete in table.select('a[data-api="sdk-13-incremental"]'):
        obsolete.find_parent("tr").decompose()
    for _, identifier, _ in headings:
        if identifier not in labels or table.find(href="#api/" + identifier):
            continue
        label, api, purpose = labels[identifier]
        table.append(parse(
            f'<tr><td><a data-api="{identifier}" href="#api/{identifier}">{label}</a></td>'
            f'<td><span class="tokens"><code>{api}</code></span></td><td>{purpose}</td></tr>'
        ).tr)

    html = {"sdk": str(sdk), "ctx": str(ctx)}
    embedded = json.dumps(html, ensure_ascii=False).replace("<", "\\u003c")
    files = {
        "index.html": str(index).replace(placeholder, embedded),
        "sdk.html": html["sdk"],
        "ctx.html": html["ctx"],
        "plugin-guide.html": str(manual),
        "sdk.md": sdk_md + "\n\n" + guide,
        "ctx.md": (current / "ctx.md").read_text(),
        "plugin-guide.md": "# AIOS 插件开发手册\n\n" + guide,
    }
    for name, body in files.items():
        (output / name).write_text(body, encoding="utf-8")


if __name__ == "__main__":
    update(*map(Path, sys.argv[1:]))
