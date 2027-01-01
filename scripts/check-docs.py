#!/usr/bin/env python3
"""Compare the documentation with the code, both ways: routes, event types, commands with their flags, settings with
their defaults. Prints what stands on one side only; exit code 1 if there is anything."""
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
faults = []


def read(name):
    return (ROOT / name).read_text()


def compare(what, code, docs):
    faults.extend(f"{what}: only in the code: {x}" for x in sorted(code - docs))
    faults.extend(f"{what}: only in the docs: {x}" for x in sorted(docs - code))


def commands(source, program, prefix="", enum="Commands"):
    """{command: flags}, from the clap enums of a program."""
    found = {}
    for name, fields in re.findall(r"^    (\w+)(?: \{(.*?)\}|),\n", re.search(rf"\nenum {enum} \{{\n(.*?)\n\}}", source, re.S)[1] + "\n", re.S | re.M):
        path = f"{prefix}{re.sub(r'(?<!^)(?=[A-Z])', '-', name).lower()}"
        nested = re.search(r"#\[command\(subcommand\)\]\s*\w+: (\w+)", fields)
        if nested:
            found.update(commands(source, program, path + " ", nested[1]))
            continue
        inside = r"(?:[^\[\]]|\[[^\[\]]*\])*"  # an attribute may hold a list
        flags = re.findall(rf"#\[arg\(({inside}\blong\b{inside})\)\]\s*(\w+):", fields)
        found[path] = {"--" + (re.search(r'long = "([^"]+)"', a) or [0, f.replace("_", "-")])[1] for a, f in flags}
    return found


def used(text, program):
    """The command lines of a program in a text; continued lines joined, `issue view <n> | close <n>` taken apart."""
    for line in re.findall(rf"(?:^|[`(] ?|^runuser -u \S+ -- )(?:\S*/)?{program} ([^`\n#]*)", text.replace("\\\n", " "), re.M):
        parts = re.split(r" \| (?=[a-z])(?!cut )", line)
        first = parts[0].split()
        yield parts[0]
        yield from (f"{first[0]} {part}" for part in parts[1:] if first)


def check_commands(program, source, texts, complete):
    code, everywhere = commands(source, program), {"--url", "--token", "--repo", "--json", "--idempotency-key", "--config", "--help"}
    seen = {}
    for text, line in ((t, l) for t in texts for l in used(read(t), program)):
        line = re.sub(r"^(?:(?:--json|--(?:url|token|repo|config|idempotency-key) \S+|-R \S+)\s*)+", "", line).strip()
        name = next((c for c in sorted(code, key=len, reverse=True) if (line + " ").startswith(c + " ")), None)
        if name is None:
            if re.match(r"[a-z]", line) and " " in line:
                faults.append(f"{text}: no such command: {program} {line}")
            continue
        flags = set(re.findall(r"(?<![\w-])--[a-z][a-z-]*", line))
        faults.extend(f"{text}: {program} {name} has no {f}" for f in sorted(flags - code[name] - everywhere))
        if text == complete:
            seen.setdefault(name, set()).update(flags)
    for name, flags in code.items():
        missing = sorted(flags - seen[name]) if name in seen else [""]
        faults.extend(f"{complete}: missing: {program} {name} {f}" for f in missing)


def settings(source, struct):
    """{setting: words of its default}"""
    found = {}
    for attribute, name, kind in re.findall(r"#\[serde\((default[^)]*)\)\]\s*pub (\w+): (.*),", re.search(rf"pub struct {struct} \{{(.*?)\n\}}", source, re.S)[1]):
        maker = re.search(r'"(\w+)"', attribute)
        body = re.search(rf"fn {maker[1]}\(\).*?\{{\n(.*?)\n\}}", source, re.S)[1] if maker else ""
        words = re.findall(r'"([^"]*)"|\b(true|false|\d[\d_]*)\b', body.split("//")[0])
        found[name] = {a or b.replace("_", "") for a, b in words} or {"false" if kind == "bool" else "none"}
    return found


routes = {(m.upper(), p) for p, h in re.findall(r'\.route\(\s*"([^"]+)",(.*?)\)\s*(?=\.route|\.layer|\.with_state|//)', read("crates/servegitd/src/api.rs"), re.S)
          for m in re.findall(r"\b(get|post|put|patch|delete)\(", h)}
api = read("docs/api-and-cli.md")
compare("route", routes, set(re.findall(r"^- `(GET|POST|PUT|PATCH|DELETE) +([^`?]+)", api, re.M)))

daemon = "".join(p.read_text() for p in sorted((ROOT / "crates/servegitd/src").glob("*.rs")))
subjects = "approval|branch|flaky|issue|job|member|pr|principal|push|queue|repo|token|trial"
events = set(re.findall(rf'"((?:{subjects})\.[a-z_]+)"', re.sub(r"insert_audit_tx\([^;]*;", "", daemon)))
events -= {"principal.disable", "principal.enable", "principal.pause", "principal.resume"}  # actions of the audit log
compare("event", events, set(re.findall(r"`([a-z]+\.[a-z_]+)`", re.search(r"^Key event types:.*", api, re.M)[0])))

pages = ["README.md", "SKILL.md", *(f"docs/{n}.md" for n in ("api-and-cli", "issues", "operation", "queue", "runner"))]
# "keep" is what the runner calls, "reach" what `sg server add` calls and "hook" what git calls, not a person.
check_commands("sg", re.sub(r"\n    (Keep \{.*?\n    \}|Reach \{.*?\}),", "", read("crates/sg/src/main.rs"), flags=re.S), pages, "docs/api-and-cli.md")
check_commands("servegitd", re.sub(r"\n    Hook \{.*?\n    \},", "", read("crates/servegitd/src/main.rs"), flags=re.S), pages, "docs/operation.md")

rows = dict(re.findall(r"^\| `\[?(\w+)\]?` \| (.*?) \|", read("docs/operation.md"), re.M))
core = read("crates/servegit-core/src/types.rs")
code = {**settings(read("crates/servegitd/src/config.rs"), "ServerConfig"), **settings(core, "RepoConfig"), **settings(core, "QueueConfig")}
del code["queue"]
compare("setting", set(code), set(rows))
for name in sorted(set(code) & set(rows) - {"hook_binary"}):  # its default is a sentence
    if not all(re.search(rf"(?<![\w.]){re.escape(w)}(?![\w.])", rows[name]) for w in code[name]):
        faults.append(f"setting {name}: the default is {sorted(code[name])}, the docs say {rows[name]}")

print("\n".join(faults) or f"in step: {len(routes)} routes, {len(events)} events, {len(code)} settings")
sys.exit(bool(faults))
