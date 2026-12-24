"""Create a repeatable inventory, price list and independent expected answers."""

import argparse
import hashlib
import json
from pathlib import Path


def amount(ticket, index):
    digest = hashlib.sha256(f"stock-v1/{ticket}/{index}".encode()).digest()
    return int.from_bytes(digest[:2], "big") % 1000


def generate(root, sessions, parts=10):
    if not 1 <= sessions <= 20000 or not 1 <= parts <= 32:
        raise ValueError("unsupported fixture size")
    root.mkdir(parents=True, exist_ok=False)
    prices = []
    cases = []
    for ticket in range(sessions):
        prices.append(amount(ticket, "price") + 1)
        amounts = [amount(ticket, i) for i in range(parts)]
        for i, units in enumerate(amounts):
            name = f"stock-{ticket}-{i}.txt"
            (root / name).write_text(f"{name}\n{units}\n", encoding="utf-8")
        cases.append(amounts)
    (root / "prices.json").write_text(json.dumps(prices), encoding="utf-8")
    (root / "expected.json").write_text(json.dumps(cases), encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--sessions", type=int, default=1000)
    parser.add_argument("--parts", type=int, default=10)
    args = parser.parse_args()
    generate(args.directory, args.sessions, args.parts)
