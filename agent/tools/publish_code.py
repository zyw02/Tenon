"""Publish a verified dependency manifest after building the selected code files."""

import argparse
import hashlib
import json
import os
from pathlib import Path
from tempfile import NamedTemporaryFile


def unique(items):
    result = dict(items)
    if len(items) != len(result):
        raise ValueError("duplicate module")
    return result


def merge_imports(graph, metadata):
    """Add edges esbuild resolved under the release directory.

    These are inputs to the analysis build, i.e. the runnable files being
    shipped. Refuse unresolved external files instead of promising a backup.
    """
    for name, module in metadata["inputs"].items():
        imports = graph.setdefault(name, [])
        for edge in module["imports"]:
            target = edge["path"]
            if edge.get("external"):
                if target.startswith("node:"):
                    continue
                raise ValueError(f"unversioned import {target} in {name}")
            if target not in imports:
                imports.append(target)


def publish(graph, output):
    if not isinstance(graph, dict) or not 0 < len(graph) <= 4096:
        raise ValueError("expected a nonempty object of module paths and imports")
    entries = []
    edges = 0
    for name, imports in sorted(graph.items()):
        path = Path(name)
        if not name or path.is_absolute() or ".." in path.parts or str(path) != name:
            raise ValueError(f"invalid module path {name}")
        if not isinstance(imports, list) or not all(isinstance(item, str) for item in imports):
            raise ValueError(f"expected an import list for {name}")
        edges += len(imports)
        if (edges > 16384 or len(set(imports)) != len(imports)
                or any(item not in graph for item in imports)):
            raise ValueError(f"invalid imports for {name}")
        source = output.parent / name
        if source == output or source.resolve(strict=True) != source or not source.is_file():
            raise ValueError(f"expected a regular file under the release directory: {name}")
        digest = hashlib.sha256()
        with source.open("rb") as stream:
            for block in iter(lambda: stream.read(65536), b""):
                digest.update(block)
        entries.append({"path": name, "sha256": digest.hexdigest(), "imports": sorted(imports)})
    data = json.dumps({"version": 1, "files": entries}, separators=(",", ":")).encode()
    if len(data) > 1024 * 1024:
        raise ValueError("manifest exceeds 1 MiB")
    candidate = NamedTemporaryFile(dir=output.parent, delete=False)
    temporary = Path(candidate.name)
    try:
        with candidate:
            candidate.write(data)
            candidate.flush()
            os.fsync(candidate.fileno())
        os.replace(temporary, output)
    finally:
        temporary.unlink(missing_ok=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("graph", type=Path, help="JSON mapping each relative path to its direct imports")
    parser.add_argument("manifest", type=Path, help="output JSON beside release files")
    parser.add_argument("--esbuild-metafile", type=Path, help="merge esbuild inputs for runnable JS modules")
    args = parser.parse_args()
    if any(path and path.resolve() == args.manifest.resolve() for path in (args.graph, args.esbuild_metafile)):
        parser.error("the manifest must be separate from the input files")
    try:
        graph = json.loads(args.graph.read_text(encoding="utf-8"), object_pairs_hook=unique)
        if args.esbuild_metafile:
            merge_imports(graph, json.loads(args.esbuild_metafile.read_text(encoding="utf-8"),
                                            object_pairs_hook=unique))
        publish(graph, args.manifest.absolute())
    except (ValueError, KeyError, TypeError, AttributeError, OSError) as error:
        parser.error(str(error))
