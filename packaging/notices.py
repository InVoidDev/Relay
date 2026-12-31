"""Lists the libraries inside a build of Relay, with their licence texts.

Usage: notices.py TARGET... > THIRD-PARTY.txt
"""
import json, pathlib, subprocess, sys

packages, used = {}, set()
for target in sys.argv[1:]:
    m = json.loads(subprocess.check_output(["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target]).decode())
    packages.update((p["id"], p) for p in m["packages"])
    nodes = {n["id"]: n for n in m["resolve"]["nodes"]}
    todo = [p["id"] for p in m["packages"] if p["name"] == "relay" and p["source"] is None]
    while todo:
        i = todo.pop()
        if i in used: continue
        used.add(i)
        # Without what only builds or tests it.
        todo += [d["pkg"] for d in nodes[i]["deps"] if any(k["kind"] is None for k in d["dep_kinds"])]

libs = sorted((packages[i] for i in used if packages[i]["source"]), key=lambda p: (p["name"], p["version"]))
texts, missing = {}, []
for p in libs:
    found = False
    root = pathlib.Path(p["manifest_path"]).parent
    for f in sorted(root.rglob("*")):
        name = f.name.lower()
        if f.is_file() and f.stat().st_size < 200000 and (name.startswith(("license", "licence", "copying", "notice", "copyright", "unlicense", "ofl")) or "acknowledg" in name) and f.suffix.lower() not in (".rs", ".py", ".html", ".json", ".toml"):
            t = "\n".join(l.rstrip() for l in f.read_bytes().decode("utf-8", "replace").strip().splitlines())
            texts.setdefault(t, []).append(p["name"] + " " + p["version"])
            found = True
    if not found: missing.append(p)

out = ["Relay contains the following libraries, which their authors have released", "under the licences named here. The texts follow below.", ""]
out += ["{} {} - {} - {}".format(p["name"], p["version"], p["license"] or "see its licence file", p["repository"] or p["homepage"] or "https://crates.io/crates/" + p["name"]) for p in libs]
if missing: out += ["", "Published without a licence text of its own:", ""] + ["{} {} - {}{}".format(p["name"], p["version"], p["license"], " - " + ", ".join(p["authors"]) if p["authors"] else "") for p in missing]
for t, names in sorted(texts.items(), key=lambda x: (-len(x[1]), x[1])): out += ["", "=" * 78, ", ".join(sorted(set(names))), "=" * 78, "", t]
sys.stdout.buffer.write(("\n".join(out) + "\n").encode())
