#!/usr/bin/env python3
"""Writes the copyright notices of everything that is compiled into the programs; the release puts the file beside them.

    python3 scripts/third-party.py <target> <file>

The texts are those that each crate brings along. A crate without one is named with its licence and its authors, and the
standard text stands at the end once. A licence that is not in ALLOWED ends it with an error: read it, then decide.
"""
import json, pathlib, re, subprocess, sys

ALLOWED = {"MIT", "Apache-2.0", "BSD-1-Clause", "BSD-2-Clause", "BSD-3-Clause", "ISC", "Zlib", "Unicode-3.0", "0BSD", "MIT-0",
           "CC0-1.0", "Unlicense", "BSL-1.0", "CDLA-Permissive-2.0", "Apache-2.0 WITH LLVM-exception"}
STANDARD = {"MIT": "LICENSE-MIT", "Apache-2.0": "LICENSE-APACHE"}
TEXT = re.compile(r"^(licen[sc]e|copying|copyright|notice|unlicense)", re.I)


def run(*command):
    return subprocess.run(command, check=True, capture_output=True, text=True).stdout


def allowed(expression):
    """`A OR B`: one of them is enough; `A AND B`: both. Brackets inside out."""
    expression = expression.replace("/", " OR ")
    while m := re.search(r"\(([^()]*)\)", expression):
        expression = expression[: m.start()] + ("MIT" if allowed(m[1]) else "refused") + expression[m.end():]
    return any(all(part.strip() in ALLOWED for part in choice.split(" AND ")) for choice in expression.split(" OR "))


def main(target, out):
    linked = set(run("cargo", "tree", "--workspace", "--locked", "--target", target, "-e", "normal", "--prefix", "none", "-f", "{p}").splitlines())
    linked = {tuple(line.split()[:2]) for line in linked if line.strip()}
    packages = json.loads(run("cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", target))["packages"]
    parts, bare, refused, used, seen = [], [], [], 0, {}

    def text(f, crate):
        words = f.read_text(errors="replace").strip()
        first = seen.setdefault(" ".join(words.split()), crate)
        return words if first == crate else f"The same text, word for word, as that of {first}."

    for p in sorted(packages, key=lambda p: (p["name"], p["version"])):
        if p["source"] is None or (p["name"], "v" + p["version"]) not in linked:
            continue
        used += 1
        licence = p["license"] or "none named"
        if not allowed(licence):
            refused.append(f"{p['name']} {p['version']}: {licence}")
        folder = pathlib.Path(p["manifest_path"]).parent
        texts = sorted(f for f in folder.rglob("*") if f.is_file() and TEXT.match(f.name) and f.suffix.lower() in ("", ".md", ".txt", ".html")
                       or f.is_file() and f.parent.name.upper() == "LICENSES")
        head = f"{'=' * 100}\n{p['name']} {p['version']}   {licence}\n{p['repository'] or ''}\n"
        if not texts:
            bare.append(f"{p['name']} {p['version']}: {licence}")
            head += "Authors: " + (", ".join(re.sub(r"\s*<[^>]*>", "", a) for a in p["authors"]) or "not named") + "\nNo text of its own; see the end.\n"
        parts.append(head + "".join(f"\n--- {f.relative_to(folder)}\n\n{text(f, p['name'] + ' ' + p['version'])}\n" for f in texts))
    if refused:
        sys.exit("not in ALLOWED:\n  " + "\n  ".join(refused))
    if not used:
        sys.exit("no crate found")
    for name, file in STANDARD.items():
        parts.append(f"{'=' * 100}\nThe standard text of {name}\n\n{pathlib.Path(file).read_text().strip()}\n")
    pathlib.Path(out).write_text(
        f"servegit is made with these {used} libraries. The notices of Rust's own library are in RUST-LIBRARY-NOTICES.html.\n\n" + "\n".join(parts))
    print(f"{used} libraries; without a text of their own: {len(bare)}")
    for line in bare:
        print("  " + line)


if __name__ == "__main__":
    main(*sys.argv[1:])
