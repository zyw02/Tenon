#!/usr/bin/env python3
"""Regenerate the offline reference using the same Markdown and UI as developer.html."""
import argparse
from pathlib import Path
import re
import runpy
from urllib.parse import unquote

from bs4 import BeautifulSoup

GUIDE = runpy.run_path(str(Path(__file__).with_name("build-developer-html.py")))
PAGES = {
    "index": ("SDK 与 ctx 接口参考", "按插件声明、服务调用和运行阶段查阅接口。", ("sdk", "ctx")),
    "sdk": ("SDK 接口参考", "声明插件、定义服务与事件契约，配置插件的装配和运行。", ("sdk", "ctx")),
    "ctx": ("ctx 接口参考", "按启动、调用与清理阶段查阅可用方法和示例。", ("ctx",)),
    "plugin-guide": ("Rust 插件开发手册", "使用同一套 SDK 开发、装配和更新插件。", ()),
}


def bookmarks(previous, targets):
    """Keep published deep links. Do not import any scripts or text from old pages."""
    if not previous.exists():
        return {}
    old = BeautifulSoup(previous.read_text(encoding="utf-8"), "html.parser")
    aliases = {}
    destination = None
    for tag in reversed(old.find_all(id=True)):
        name = tag["id"]
        if name in targets:
            destination = name
        elif name == "back":
            aliases[name] = "top"
        elif name == "handbook-host--动态库宿主":
            aliases[name] = "handbook-host--底座进程入口"
        elif tag.name == "a" and tag.get("aria-hidden") == "true" and destination:
            aliases[name] = destination
        else:
            raise ValueError(f"{previous.name}: missing destination for #{name}")
    return aliases


def reference(source, previous, title, intro, first):
    page = BeautifulSoup(source, "html.parser")
    page.title.string = page.select_one(".hero h1").string = title
    page.select_one(".hero p").string = intro
    # Reorder the articles only. The table of contents, search, code blocks
    # and ctx method filters are the same in every exported entry point.
    for name in reversed(first):
        article = page.find("article", id=name).extract()
        page.main.article.insert_before(article)
    targets = {tag["id"]: tag for tag in page.find_all(id=True)}
    for name, destination in sorted(bookmarks(previous, targets).items()):
        anchor = page.new_tag("a", attrs={"id": name, "aria-hidden": "true"})
        if destination == "top":
            page.body.insert(0, anchor)
        else:
            targets[destination].insert_before(anchor)
    ids = [tag["id"] for tag in page.find_all(id=True)]
    missing = {tag["href"][1:] for tag in page.select('a[href^="#"]')} - set(ids)
    if missing or len(ids) != len(set(ids)):
        raise ValueError(f"{previous.name}: duplicate IDs or missing links {missing}")
    return str(page)


def markdown(chapters, targets):
    def local_link(match):
        label, path = match.groups()
        if path.startswith(("https:", "http:", "#", "sdk.md", "ctx.md")):
            return match[0]
        if path.startswith("../../"):
            return f"`{path[6:]}`"
        file, _, fragment = path.partition("#")
        if file == "developer.html":
            target = unquote(fragment)
        elif file.endswith(".md"):
            target = file[:-3] + (("--" + unquote(fragment)) if fragment else "")
        else:
            raise ValueError(f"Missing offline destination for {path}")
        if target and target not in targets:
            raise ValueError(f"Missing offline bookmark for {path}")
        return f"[{label}](index.html" + (("#" + target) if target else "") + ")"

    pieces = [GUIDE["public_source"](GUIDE["DOCS"] / f"{name}.md") for name in chapters]
    return re.sub(r"\[([^\n\]]+)\]\(([^)]+)\)", local_link, "\n\n".join(pieces))


def update(current, output):
    source = GUIDE["build"]()
    if (GUIDE["DOCS"] / "developer.html").read_text(encoding="utf-8") != source:
        raise ValueError("Run verification/build-developer-html.py first")
    targets = set(re.findall(r'\bid="([^"]+)"', source))
    files = {f"{stem}.html": reference(source, current / f"{stem}.html", *values)
             for stem, values in PAGES.items()}
    for stem in ("sdk", "ctx", "plugin-guide"):
        chapters = ([key for key, _ in GUIDE["BUNDLE"][0][1]]
                    if stem == "plugin-guide" else [stem])
        files[f"{stem}.md"] = markdown(chapters, targets)
    output.mkdir(parents=True, exist_ok=True)
    for name, body in files.items():
        (output / name).write_text(body, encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("current", type=Path, help="existing reference directory for bookmark preservation")
    parser.add_argument("output", type=Path, help="directory for four offline pages and three Markdown files")
    args = parser.parse_args()
    update(args.current, args.output)
