import json
import os
import sys

MARKER = "<!-- projections-diff -->"
TITLES = {"fee-payer-policy": "Fee payer policy", "operator-surface": "Operator surface"}
MAX_TEXT = 240
MAX_LINES = 40
SKIP_FIELDS = {"signature"}


def code(value):
    text = " ".join(str(value).split())
    if len(text) > MAX_TEXT:
        text = text[: MAX_TEXT - 1] + "…"
    return "`" + text.replace("`", "'") + "`"


def index(extraction):
    entities = {e["id"]: e for e in extraction.get("entities", [])}
    parents = {}
    for rel in extraction.get("relationships", []):
        if rel["kind"] == "contains":
            parents[rel["to"]] = entities.get(rel["from"], {}).get("label", rel["from"])
    return entities, parents


def name(entity, parents):
    parent = parents.get(entity["id"])
    return f"{parent} › {entity['label']}" if parent else entity["label"]


def describe(document):
    before, before_parents = index(document["before"]["extraction"])
    after, after_parents = index(document["after"]["extraction"])
    removed, added, modified = [], [], []
    for change in document["comparison"]["changes"]:
        if change["collection"] != "entities":
            continue
        status = change["status"]
        if status == "removed":
            entity = before[change["before"][0]]
            removed.append(f"- ➖ {code(name(entity, before_parents))}: {code(entity['data'].get('signature', entity['kind']))}")
        elif status == "added":
            entity = after[change["after"][0]]
            added.append(f"- ➕ {code(name(entity, after_parents))}: {code(entity['data'].get('signature', entity['kind']))}")
        elif status == "modified":
            old, new = before[change["before"][0]], after[change["after"][0]]
            if old["kind"] == "type" and old["data"].get("signature") == new["data"].get("signature"):
                continue
            line = f"- ✏️ {code(name(new, after_parents))}"
            if old["data"].get("signature") != new["data"].get("signature"):
                line += f": {code(old['data'].get('signature'))} → {code(new['data'].get('signature'))}"
            fields = sorted(
                k for k in set(old["data"]) | set(new["data"])
                if k not in SKIP_FIELDS and old["data"].get(k) != new["data"].get(k)
            )
            for field in fields:
                if field in ("when", "gate", "roles") and old["data"].get("signature") != new["data"].get("signature"):
                    continue
                line += f"\n  - {field}: {code(old['data'].get(field, '(none)'))} → {code(new['data'].get(field, '(none)'))}"
            modified.append(line)
    return removed + modified + added


def main():
    out_dir, pr, base, head, touches = sys.argv[1:6]
    sections, failures = [], []
    for status_file in sorted(f for f in os.listdir(out_dir) if f.endswith(".status")):
        projection = status_file[: -len(".status")]
        title = TITLES.get(projection, projection)
        with open(os.path.join(out_dir, status_file)) as f:
            status = f.read().strip()
        path = os.path.join(out_dir, projection + ".json")
        document = None
        if status == "0" and os.path.getsize(path):
            with open(path) as f:
                document = json.load(f)
        if document is None:
            failures.append(f"- ⚠️ could not project {code(title)}, see the workflow run log")
            continue
        lines = describe(document)
        if not lines:
            continue
        shown = lines[:MAX_LINES]
        if len(lines) > MAX_LINES:
            shown.append(f"- …and {len(lines) - MAX_LINES} more")
        sections.append(f"#### {title}\n\n" + "\n".join(shown))

    body = [MARKER, "### Projections: fee payer and operator changes", ""]
    body.append(f"PR #{pr} at `{head[:12]}` compared with its merge base `{base[:12]}`, using `main`'s projection definitions.")
    if touches == "true":
        body += ["", "⚠️ This PR changes projection definitions, extractors or their workflows. They are not used here: review those files by hand."]
    body.append("")
    body += failures + ([""] if failures else [])
    if sections:
        body.append("\n\n".join(sections))
    elif not failures:
        body.append("No changes to the fee payer policy or the operator surface.")
    print("\n".join(body).rstrip() + "\n")


main()
