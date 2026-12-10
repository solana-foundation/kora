import os
import re
import sys

from projections import request, result

SRC = "crates/lib/src/"
CONFIG = SRC + "config.rs"
MACROS = SRC + "validator/macros.rs"
PROPS_DIR = SRC + "validator/transaction_validator/fee_payer_policy_props/"
SIGNER_FIELDS = {"is_2022", "multisig_signers", "extra_signers"}
INSTRUCTION_PREFIXES = ("SplToken", "System", "Alt")


def fail(message):
    print(f"fee-payer-policy: {message}", file=sys.stderr)
    sys.exit(1)


def read(path):
    with open(os.path.join(request.root, path), encoding="utf-8") as f:
        return f.read()


def blank_comments(text):
    out, i = [], 0
    while i < len(text):
        jump = skip_token(text, i)
        if jump is None:
            out.append(text[i])
            i += 1
            continue
        chunk = text[i:jump]
        if chunk.startswith(("//", "/*")):
            chunk = re.sub(r"[^\n]", " ", chunk)
        out.append(chunk)
        i = jump
    return "".join(out)


def strip_tests(text):
    text = blank_comments(text)
    while True:
        match = re.search(r"#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{", text)
        if not match:
            return text
        text = text[: match.start()] + text[balanced(text, match.end() - 1) :]


def line_of(text, index):
    return text.count("\n", 0, index) + 1


def scan_string(text, i):
    j = i + 1
    while text[j] != '"':
        j += 2 if text[j] == "\\" else 1
    return j + 1


def skip_token(text, i):
    c = text[i]
    nxt = text[i + 1] if i + 1 < len(text) else ""
    if c == "/" and nxt == "/":
        end = text.find("\n", i)
        return len(text) if end < 0 else end
    if c == "/" and nxt == "*":
        return text.index("*/", i + 2) + 2
    if c == "r" and (nxt == '"' or nxt == "#") and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
        hashes = re.match(r"r(#*)\"", text[i:])
        if hashes:
            close = '"' + hashes.group(1)
            return text.index(close, i + len(hashes.group(0))) + len(close)
    if c == "b" and nxt == '"' and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
        return scan_string(text, i + 1)
    if c == '"':
        return scan_string(text, i)
    if c == "'":
        if nxt == "\\":
            return text.index("'", i + 2) + 1
        if i + 2 < len(text) and text[i + 2] == "'":
            return i + 3
        return i + 1
    return None


def balanced(text, open_index):
    pairs = {"(": ")", "[": "]", "{": "}"}
    stack = [pairs[text[open_index]]]
    i = open_index + 1
    while stack:
        jump = skip_token(text, i)
        if jump is not None:
            i = jump
            continue
        c = text[i]
        if c in pairs:
            stack.append(pairs[c])
        elif c in ")]}":
            if c != stack.pop():
                fail(f"unbalanced delimiter at line {line_of(text, i)}")
        i += 1
    return i


def split_top_level(text):
    parts, depth, start, i = [], 0, 0, 0
    while i < len(text):
        c = text[i]
        jump = skip_token(text, i)
        if jump is not None:
            i = jump
            continue
        if c in "([{":
            depth += 1
        elif c in ")]}":
            depth -= 1
        elif c == "," and depth == 0:
            parts.append(text[start:i].strip())
            start = i + 1
        i += 1
    tail = text[start:].strip()
    if tail:
        parts.append(tail)
    return parts


def rust_string(literal):
    body = literal.strip()
    if not (body.startswith('"') and body.endswith('"')):
        return None
    body = re.sub(r"\\\n\s*", "", body[1:-1])
    return body.replace('\\"', '"').replace("\\n", "\n").replace("\\\\", "\\")


def first_string(text):
    match = re.search(r'"(?:\\.|[^"\\])*"', text, re.S)
    return rust_string(match.group(0)) if match else None


def squash(text):
    return re.sub(r"\s+", " ", text).strip()


def readable(expr):
    expr = squash(expr)
    expr = expr.replace("self.fee_payer_pubkey", "fee_payer").replace("self.", "")
    expr = re.sub(r"(?<![\w)])\*(?=\w)", "", expr)
    expr = re.sub(r"^\((.*)\)$", r"\1", expr)
    return expr


def slug(text):
    return re.sub(r"[^a-z0-9]+", "-", text.lower()).strip("-")[:80]


def source_files():
    files = [f for f in request.files() if f.startswith(SRC) and f.endswith(".rs")]
    return sorted(
        f
        for f in files
        if "fee_payer_policy_props/" not in f
        and not f.endswith(("/tests.rs", "_props.rs"))
        and "/tests/" not in f
        and "test_utils" not in f
    )


def program_of(path):
    return os.path.splitext(os.path.basename(path))[0].replace("_", "-")


def parse_rules(path, text):
    rules = []
    calls = [m.start() for m in re.finditer(r"deny_fee_payer!\s*\(", text)]
    for start in calls:
        open_index = text.index("(", start)
        end = balanced(text, open_index)
        args = split_top_level(text[open_index + 1 : end - 1])
        if len(args) not in (4, 5) or "=>" not in args[2]:
            fail(f"{path}:{line_of(text, start)}: unrecognised deny_fee_payer! call")
        variant = args[1].rsplit("::", 1)[-1]
        pattern, used = args[2].split("=>", 1)
        fields_match = re.search(r"\{(.*)\}", pattern, re.S)
        fields = []
        if fields_match:
            for field in split_top_level(fields_match.group(1)):
                name = field.split(":", 1)[0].strip()
                if name and name != "..":
                    fields.append(name)
        roles = sorted(f for f in fields if f not in SIGNER_FIELDS)
        message = rust_string(args[-1])
        if message is None:
            fail(f"{path}:{line_of(text, start)}: message is not a string literal")
        gates = [None]
        programs = [program_of(path)]
        if len(args) == 5:
            unless = squash(args[3])
            if not unless.startswith("unless "):
                fail(f"{path}:{line_of(text, start)}: expected an unless clause")
            unless = unless[len("unless ") :]
            token = re.fullmatch(r"token_policy\(.*\)\.(\w+)", unless)
            if token:
                programs = ["spl-token", "token-2022"]
                gates = [f"spl_token.{token.group(1)}", f"token_2022.{token.group(1)}"]
            else:
                policy = re.fullmatch(r"self\.fee_payer_policy\.([\w.]+)", unless)
                gates = [policy.group(1) if policy else readable(unless)]
        for program, gate in zip(programs, gates):
            label = variant
            for prefix in INSTRUCTION_PREFIXES:
                if label.startswith(prefix) and label != prefix:
                    label = label[len(prefix) :]
                    break
            text_message = message
            if len(programs) == 2:
                family = "SPL Token" if gate.startswith("spl_token.") else "Token2022 Token"
                text_message = f"Fee payer cannot be used for '{family} {message}'"
            rule_id = f"rule:{program}:{label}:" + (gate if gate else f"always:{'+'.join(roles)}")
            when = readable(used)
            rules.append(
                {
                    "id": rule_id,
                    "program": program,
                    "label": label,
                    "gate": gate,
                    "roles": roles,
                    "when": when,
                    "message": text_message,
                    "path": path,
                    "line": line_of(text, start),
                }
            )
    return rules, len(calls)


def parse_rejections(path, text):
    found = []
    for match in re.finditer(r"KoraError::InvalidTransaction\s*\(", text):
        open_index = text.index("(", match.start())
        end = balanced(text, open_index)
        message = first_string(text[open_index + 1 : end - 1])
        if not message or "fee payer" not in message.lower():
            continue
        functions = re.findall(r"\bfn\s+(\w+)", text[: match.start()])
        found.append(
            {
                "function": functions[-1] if functions else "",
                "message": squash(message),
                "line": line_of(text, match.start()),
            }
        )
    return found


def parse_structs(text):
    structs = {}
    for match in re.finditer(r"pub struct (\w+)\s*\{", text):
        name = match.group(1)
        end = balanced(text, match.end() - 1)
        head = text[max(0, match.start() - 400) : match.start()]
        head = head.split("}")[-1]
        derive = re.findall(r"#\[derive\(([^)]*)\)\]", head)
        fields = []
        body = text[match.end() : end - 1]
        attrs = []
        for line in body.splitlines():
            stripped = line.strip()
            if stripped.startswith("#["):
                attrs.append(stripped)
                continue
            field = re.match(r"pub (\w+):\s*([\w<>:, ]+?),?$", stripped)
            if field:
                fields.append((field.group(1), field.group(2).strip(), attrs))
            if not stripped.startswith("///") and not stripped.startswith("//"):
                attrs = []
        structs[name] = {
            "derive_default": any("Default" in d for d in derive),
            "serde_default": "#[serde(default" in head,
            "fields": fields,
        }
    return structs


def manual_defaults(text, struct):
    match = re.search(r"impl Default for " + struct + r"\b[^{]*\{", text)
    if not match:
        return None
    body = text[match.end() : balanced(text, match.end() - 1)]
    return dict(re.findall(r"(\w+):\s*(true|false)\b", body))


def parse_flags(config):
    structs = parse_structs(config)
    if "FeePayerPolicy" not in structs:
        fail(f"{CONFIG}: FeePayerPolicy not found")
    groups, flags = {}, {}

    def walk(struct, prefix):
        info = structs[struct]
        manual = manual_defaults(config, struct)
        for name, kind, attrs in info["fields"]:
            path = f"{prefix}.{name}" if prefix else name
            if kind in structs:
                groups[path] = kind
                walk(kind, path)
                continue
            custom = next((a for a in attrs if re.search(r'serde\(.*default\s*=', a)), None)
            if custom:
                default = "custom: " + re.search(r'default\s*=\s*"([^"]+)"', custom).group(1)
            elif manual is not None:
                default = manual.get(name, "unknown")
            elif info["derive_default"] and kind == "bool":
                default = "false"
            else:
                default = "unknown"
            flags[path] = {
                "type": kind,
                "default": default,
                "serdeDefault": info["serde_default"] or any("serde(default" in a for a in attrs),
                "group": prefix,
            }

    walk("FeePayerPolicy", "")
    return groups, flags


def flag_reads(path, text):
    reads = set()
    for match in re.finditer(r"fee_payer_policy\.([a-z_0-9]+(?:\.[a-z_0-9]+)+)", text):
        functions = re.findall(r"\bfn\s+(\w+)", text[: match.start()])
        reads.add((match.group(1), f"{path}::{functions[-1] if functions else ''}"))
    for match in re.finditer(r"token_policy\([^)]*\)\.(\w+)", text):
        functions = re.findall(r"\bfn\s+(\w+)", text[: match.start()])
        where = f"{path}::{functions[-1] if functions else ''}"
        reads.add((f"spl_token.{match.group(1)}", where))
        reads.add((f"token_2022.{match.group(1)}", where))
    return reads


if not request.subject_exists(CONFIG):
    result(entities={}, missing_inputs=[CONFIG])
    sys.exit(0)

config_text = strip_tests(read(CONFIG))
groups, flags = parse_flags(config_text)
files = set(request.files())

entities, relationships = {}, []
all_rules, call_count, reads = [], 0, set()
rejections = {}

for path in source_files():
    text = strip_tests(read(path))
    reads |= flag_reads(path, text)
    if path == MACROS:
        continue
    rules, calls = parse_rules(path, text)
    all_rules += rules
    call_count += calls
    for found in parse_rejections(path, text):
        rejections.setdefault(path, []).append(found)

calls_parsed = len({(r["path"], r["line"]) for r in all_rules})
if calls_parsed != call_count:
    fail(f"parsed {calls_parsed} deny_fee_payer! calls, found {call_count}")

for group, struct in groups.items():
    gid = f"policy:{group}"
    entities[gid] = {
        "kind": "type",
        "label": group.rsplit(".", 1)[-1],
        "data": {"signature": f"struct {struct}"},
        "evidence": [{"kind": "file", "source": CONFIG}],
    }
    parent = group.rsplit(".", 1)[0] if "." in group else None
    if parent:
        relationships.append({"id": f"contains:policy:{parent}->{gid}", "kind": "contains", "from": f"policy:{parent}", "to": gid})

readers = {}
for flag, where in reads:
    readers.setdefault(flag, set()).add(where)

for path, info in flags.items():
    fid = f"flag:{path}"
    entities[fid] = {
        "kind": "property",
        "label": path.rsplit(".", 1)[-1],
        "data": {
            "signature": f"{info['type']} = {info['default']}",
            "default": info["default"],
            "serdeDefault": info["serdeDefault"],
            "readIn": sorted(readers.get(path, [])),
        },
        "evidence": [{"kind": "file", "source": CONFIG}],
    }
    if info["group"]:
        relationships.append({"id": f"contains:policy:{info['group']}->{fid}", "kind": "contains", "from": f"policy:{info['group']}", "to": fid})

for rule in all_rules:
    pid = f"program:{rule['program']}"
    if pid not in entities:
        stem = rule["program"].replace("-", "_")
        data = {"signature": f"program {rule['program']}"}
        props = PROPS_DIR + stem + ".rs"
        if props in files:
            data["propsFile"] = props
        entities[pid] = {"kind": "type", "label": rule["program"], "data": data}
    if rule["id"] in entities:
        fail(f"duplicate rule id {rule['id']}")
    gate = rule["gate"]
    signature = f"deny when {rule['when']}" + (f" unless {gate}" if gate else " (always)")
    entities[rule["id"]] = {
        "kind": "member",
        "label": rule["label"],
        "data": {
            "signature": signature,
            "gate": gate or "always",
            "roles": rule["roles"],
            "when": rule["when"],
            "message": rule["message"],
        },
        "evidence": [{"kind": "file", "source": rule["path"], "location": {"line": rule["line"]}}],
    }
    relationships.append({"id": f"contains:{pid}->{rule['id']}", "kind": "contains", "from": pid, "to": rule["id"]})
    if gate and f"flag:{gate}" in entities:
        relationships.append({"id": f"gated-by:{rule['id']}->flag:{gate}", "kind": "gated-by", "from": rule["id"], "to": f"flag:{gate}"})

for path, found in rejections.items():
    file_id = f"file:{path}"
    entities[file_id] = {
        "kind": "type",
        "label": path[len(SRC) :],
        "data": {"signature": "hand-written fee payer rejections"},
        "evidence": [{"kind": "file", "source": path}],
    }
    seen = {}
    for item in found:
        base = f"reject:{path[len(SRC):]}:{item['function']}:{slug(item['message'])}"
        seen[base] = seen.get(base, 0) + 1
        rid = base if seen[base] == 1 else f"{base}#{seen[base]}"
        entities[rid] = {
            "kind": "function",
            "label": item["function"],
            "data": {"signature": item["message"], "function": item["function"]},
            "evidence": [{"kind": "file", "source": path, "location": {"line": item["line"]}}],
        }
        relationships.append({"id": f"contains:{file_id}->{rid}", "kind": "contains", "from": file_id, "to": rid})

result(entities=entities, relationships=relationships, schema="api/v0")
