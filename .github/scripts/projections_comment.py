import json
import os
import sys
import unicodedata

MARKER = "<!-- projections-diff -->"
TITLES = {"fee-payer-policy": "Fee payer policy", "operator-surface": "Operator surface"}
MAX_TEXT = 240
MAX_LINES = 40
MAX_BODY = 60000
SKIP_FIELDS = {"signature"}
GATE_MARKER = "fork-external-live-pass"
KIND_ORDER = {"member": 0, "property": 1, "method": 2, "function": 3}
STATUS_ORDER = {"removed": 0, "modified": 1, "added": 2}


def visible(text):
    return "".join(
        f"\\u{{{ord(c):04x}}}" if unicodedata.category(c) in ("Cc", "Cf", "Co", "Cs", "Cn") else c for c in text
    )


def clip(text):
    return text if len(text) <= MAX_TEXT else text[: MAX_TEXT - 1] + "…"


def code(value, clipped=True):
    text = visible(" ".join(str(value).split()))
    if clipped:
        text = clip(text)
    return "`" + text.replace("`", "'") + "`"


def change(old, new):
    old, new = (visible(" ".join(str(v).split())) for v in (old, new))
    if len(old) <= MAX_TEXT and len(new) <= MAX_TEXT:
        return f"{code(old)} → {code(new)}"
    start = next((i for i, (a, b) in enumerate(zip(old, new)) if a != b), min(len(old), len(new)))
    start = max(0, start - 60)
    window = lambda text: ("…" if start else "") + clip(text[start:])
    return f"{code(window(old), False)} → {code(window(new), False)}"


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
    lines = []
    for item in document["comparison"]["changes"]:
        if item["collection"] != "entities":
            continue
        status = item["status"]
        if status == "removed":
            entity = before[item["before"][0]]
            line = f"- ➖ {code(name(entity, before_parents))}: {code(entity['data'].get('signature', entity['kind']))}"
        elif status == "added":
            entity = after[item["after"][0]]
            line = f"- ➕ {code(name(entity, after_parents))}: {code(entity['data'].get('signature', entity['kind']))}"
        elif status == "modified":
            old, new = before[item["before"][0]], after[item["after"][0]]
            entity = new
            if old["kind"] == "type" and old["data"].get("signature") == new["data"].get("signature"):
                continue
            line = f"- ✏️ {code(name(new, after_parents))}"
            if old["data"].get("signature") != new["data"].get("signature"):
                line += f": {change(old['data'].get('signature'), new['data'].get('signature'))}"
            fields = sorted(
                k for k in set(old["data"]) | set(new["data"])
                if k not in SKIP_FIELDS and old["data"].get(k) != new["data"].get(k)
            )
            for field in fields:
                if field in ("when", "gate", "roles") and old["data"].get("signature") != new["data"].get("signature"):
                    continue
                line += f"\n  - {field}: {change(old['data'].get(field, '(none)'), new['data'].get(field, '(none)'))}"
        else:
            continue
        lines.append((KIND_ORDER.get(entity["kind"], 9), STATUS_ORDER[status], line))
    lines.sort(key=lambda entry: entry[:2])
    counts = {status: sum(1 for entry in lines if entry[1] == order) for status, order in STATUS_ORDER.items()}
    return [entry[2] for entry in lines], counts


def main():
    full = os.environ.get("PROJECTIONS_FULL") == "1"
    max_lines = None if full else MAX_LINES
    out_dir, pr, base, head, touches, macros = sys.argv[1:7]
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
        lines, counts = describe(document)
        notices = [f"- ℹ️ {code(n)}" for n in document.get("notices", []) if "extracted with" not in n]
        if not lines and not notices:
            continue
        shown = notices + lines[:max_lines]
        if max_lines and len(lines) > max_lines:
            shown.append(f"- …and {len(lines) - max_lines} more, see the workflow run summary")
        summary = ", ".join(f"{n} {status}" for status, n in counts.items() if n)
        sections.append(f"#### {title}" + (f" ({summary})" if summary else "") + "\n\n" + "\n".join(shown))

    body = [MARKER, "### Projections: fee payer and operator changes", ""]
    body.append(f"PR #{pr} at `{head[:12]}` compared with its merge base `{base[:12]}`, using `main`'s projection definitions.")
    if touches == "true":
        body += ["", "⚠️ This PR changes projection definitions, extractors or their workflows. They are not used here: review those files by hand."]
    if macros == "true":
        body += ["", "⚠️ This PR changes `crates/lib/src/validator/macros.rs`, which enforces every `deny_fee_payer!` rule and is not projected: review it by hand."]
    body.append("")
    body += failures + ([""] if failures else [])
    if sections:
        body.append("\n\n".join(sections))
    elif not failures:
        body.append("No changes detected in the fee payer policy or the operator surface. This is a structural summary, not a review.")
    text = "\n".join(body).rstrip() + "\n"
    if not full and len(text) > MAX_BODY:
        text = text[:MAX_BODY].rsplit("\n", 1)[0] + "\n\n…truncated, see the workflow run summary for the full list.\n"
    while GATE_MARKER in text:
        text = text.replace(GATE_MARKER, "fork-external-live-(marker removed)")
    print(text)


main()
