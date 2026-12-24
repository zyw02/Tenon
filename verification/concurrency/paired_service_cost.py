"""Paired, single-threaded public service probe. Two binaries, same workload."""
import csv
import io
from pathlib import Path
from statistics import median
import subprocess
import sys


def probe(program: Path) -> dict[tuple[str, int], float]:
    with io.StringIO(subprocess.check_output([program], text=True)) as stream:
        return {(row["operation"], int(row["size"])): float(row["ns_per_call"])
                for row in csv.DictReader(stream)}


def main() -> None:
    if len(sys.argv) != 3:
        sys.exit("expected the paths to the original and new service probes")
    old, new = map(lambda name: Path(name).resolve(), sys.argv[1:])
    samples = {}
    for i in range(12):
        if i % 2 == 0:
            left, right = probe(old), probe(new)
        else:
            right, left = probe(new), probe(old)
        if left.keys() != right.keys() or not left:
            sys.exit("mismatched or empty workload")
        if i >= 2:
            for key, value in left.items():
                samples.setdefault(key, []).append((value, right[key]))
    out = csv.writer(sys.stdout)
    out.writerow(["operation", "size", "old_ns", "new_ns", "paired_ratio", "new_faster_of_10"])
    for (name, size), rows in samples.items():
        a = median(x for x, _ in rows)
        b = median(y for _, y in rows)
        paired = median(x / y for x, y in rows)
        out.writerow([name, size, round(a, 2), round(b, 2), round(paired, 3),
                      sum(x > y for x, y in rows)])


if __name__ == "__main__":
    main()
