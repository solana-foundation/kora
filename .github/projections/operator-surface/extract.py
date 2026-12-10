import os
import re
import sys

from projections import request, result

SRC = "crates/lib/src/"
CONFIG = SRC + "config.rs"
SERVER = SRC + "rpc_server/server.rs"
SKIP_KEYS = {"validation.fee_payer_policy"}
TYPE_DEFAULTS = {
    "bool": "false",
    "String": '""',
    "u8": "0", "u16": "0", "u32": "0", "u64": "0", "usize": "0",
    "i32": "0", "i64": "0", "f64": "0.0",
}


def fail(message):
    print(f"operator-surface: {message}", file=sys.stderr)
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
        if c in "([{<":
            depth += 1
        elif c in ")]}>":
            depth -= 1
        elif c == "," and depth == 0:
            parts.append(text[start:i].strip())
            start = i + 1
        i += 1
    tail = text[start:].strip()
    if tail:
        parts.append(tail)
    return parts


def strip_comments(text):
    out, i = [], 0
    while i < len(text):
        jump = skip_token(text, i)
        if jump is None:
            out.append(text[i])
            i += 1
            continue
        if not text.startswith(("//", "/*"), i):
            out.append(text[i:jump])
        i = jump
    return "".join(out)


def squash(text):
    return re.sub(r"\s+", " ", text).strip()


def line_of(text, index):
    return text.count("\n", 0, index) + 1


sources = {}
for path in sorted(request.files()):
    if path.startswith(SRC) and path.endswith(".rs") and "/tests" not in path and not path.endswith("tests.rs"):
        sources[path] = strip_tests(read(path))

structs, impls, consts, fns = {}, {}, {}, {}
for path in sorted(sources, key=lambda p: (p != CONFIG, p)):
    text = sources[path]
    for match in re.finditer(r"pub struct (\w+)\s*\{", text):
        name = match.group(1)
        if name in structs:
            continue
        end = balanced(text, match.end() - 1)
        head = text[max(0, match.start() - 600) : match.start()].split("}")[-1]
        fields, attrs = [], []
        for line in text[match.end() : end - 1].splitlines():
            stripped = line.strip()
            if stripped.startswith("#["):
                attrs.append(stripped)
                continue
            field = re.match(r"pub (\w+):\s*(.+?),?$", stripped)
            if field:
                fields.append((field.group(1), field.group(2).strip(), attrs))
            if not stripped.startswith("//"):
                attrs = []
        structs[name] = {
            "path": path,
            "line": line_of(text, match.start()),
            "derive_default": bool(re.search(r"#\[derive\([^)]*\bDefault\b", head)),
            "serde_default": bool(re.search(r"#\[serde\([^)]*\bdefault\b", head)),
            "fields": fields,
        }
    for match in re.finditer(r"impl Default for (\w+)\s*\{", text):
        body = strip_comments(text[match.end() : balanced(text, match.end() - 1)])
        self_match = next((m for m in re.finditer(r"(->\s*)?\bSelf\s*\{", body) if not m.group(1)), None)
        if self_match:
            inner = body[self_match.end() : balanced(body, self_match.end() - 1) - 1]
            values = {}
            for part in split_top_level(inner):
                if ":" in part:
                    key, value = part.split(":", 1)
                    values[key.strip()] = squash(value)
            impls.setdefault(match.group(1), values)
        else:
            impls.setdefault(match.group(1), {"": squash(body)})
    for match in re.finditer(r"const (\w+):\s*[^=]+=\s*([^;]+);", text):
        consts.setdefault(match.group(1), squash(match.group(2)))
    for match in re.finditer(r"fn (\w+)\(\)\s*->\s*[^{]+\{", text):
        body = text[match.end() : balanced(text, match.end() - 1) - 1]
        fns.setdefault(match.group(1), squash(body))


def resolve(value):
    value = re.sub(r"\.to_string\(\)$", "", value)
    value = re.sub(r"\.into\(\)$", "", value)
    seen = 0
    while value in consts and seen < 5:
        value = consts[value]
        seen += 1
    return value


def inner_type(kind):
    option = re.fullmatch(r"Option<(.+)>", kind)
    return (option.group(1), True) if option else (kind, False)


def type_default(kind):
    base, optional = inner_type(kind)
    if optional:
        return "None"
    if base in TYPE_DEFAULTS:
        return TYPE_DEFAULTS[base]
    if base.startswith(("Vec<", "HashMap<", "HashSet<", "BTreeMap<")):
        return "[]"
    if base in impls and "" in impls[base]:
        return impls[base][""]
    return f"{base}::default()"


def field_default(struct, name, kind, attrs):
    for attr in attrs:
        custom = re.search(r'default\s*=\s*"([^"]+)"', attr)
        if custom:
            return resolve(fns.get(custom.group(1), custom.group(1) + "()")), False
    if any(re.search(r"serde\([^)]*\bdefault\b", a) for a in attrs):
        return type_default(kind), False
    info = structs[struct]
    if info["serde_default"]:
        if struct in impls and name in impls[struct]:
            return resolve(impls[struct][name]), False
        return type_default(kind), False
    if inner_type(kind)[1]:
        return "None", False
    if struct in impls and name in impls[struct]:
        return resolve(impls[struct][name]), True
    return None, True


entities, relationships = {}, []


def add_group(key, struct, parent):
    gid = f"config:{key}"
    entities[gid] = {
        "kind": "type",
        "label": key.rsplit(".", 1)[-1],
        "data": {"signature": f"[{key}] {struct}", "name": key},
        "evidence": [{"kind": "file", "source": structs[struct]["path"], "location": {"line": structs[struct]["line"]}}],
    }
    if parent:
        relationships.append({"id": f"contains:config:{parent}->{gid}", "kind": "contains", "from": f"config:{parent}", "to": gid})


def required_text(prefix):
    group = entities.get(f"config:{prefix}")
    if group and not group["data"].get("required"):
        return f" (required when [{prefix}] is set)"
    return " (required)"


def walk(struct, prefix, depth=0):
    if depth > 8:
        fail(f"config nesting too deep at {prefix}")
    for name, kind, attrs in structs[struct]["fields"]:
        if any("serde(skip)" in a or "skip_deserializing" in a for a in attrs):
            continue
        rename = next((re.search(r'rename\s*=\s*"([^"]+)"', a).group(1) for a in attrs if re.search(r'rename\s*=\s*"', a)), None)
        key_name = rename or name
        key = f"{prefix}.{key_name}" if prefix else key_name
        if key in SKIP_KEYS:
            continue
        default, required = field_default(struct, name, kind, attrs)
        base, optional = inner_type(kind)
        if base in structs:
            add_group(key, base, prefix)
            if required:
                entities[f"config:{key}"]["data"]["signature"] += required_text(prefix)
                entities[f"config:{key}"]["data"]["required"] = True
            walk(base, key, depth + 1)
            continue
        removed = any("deserialize_removed_method" in a for a in attrs)
        signature = f"{kind}"
        if required:
            signature += required_text(prefix)
        else:
            signature += f" = {default}"
        if removed:
            signature += " (removed, accepted and ignored)"
        kid = f"config:{key}"
        entities[kid] = {
            "kind": "property",
            "label": key_name,
            "data": {"signature": signature, "name": key, "type": kind, "required": required, **({} if required else {"default": default})},
            "evidence": [{"kind": "file", "source": structs[struct]["path"], "location": {"line": structs[struct]["line"]}}],
        }
        if prefix:
            relationships.append({"id": f"contains:config:{prefix}->{kid}", "kind": "contains", "from": f"config:{prefix}", "to": kid})


if "Config" not in structs:
    fail(f"{CONFIG}: struct Config not found")
walk("Config", "")

server = sources.get(SERVER)
if server is None:
    fail(f"{SERVER} not found")

methods = re.findall(r"register_method_if_enabled!\(\s*module,\s*enabled_methods,\s*(\w+),\s*\"(\w+)\"(\s*,\s*with_params)?\s*,?\s*\)", server)
if not methods:
    fail("no RPC methods found")
entities["rpc"] = {"kind": "type", "label": "JSON-RPC methods", "data": {"signature": "registered by build_rpc_module"}}
for flag, name, params in methods:
    mid = f"rpc:{name}"
    entities[mid] = {
        "kind": "method",
        "label": name,
        "data": {"signature": f"{name}({'params' if params else ''}) enabled by kora.enabled_methods.{flag}", "name": name, "enabledBy": f"kora.enabled_methods.{flag}"},
        "evidence": [{"kind": "file", "source": SERVER}],
    }
    relationships.append({"id": f"contains:rpc->{mid}", "kind": "contains", "from": "rpc", "to": mid})
    if f"config:kora.enabled_methods.{flag}" in entities:
        relationships.append({"id": f"enabled-by:{mid}->config:kora.enabled_methods.{flag}", "kind": "enabled-by", "from": mid, "to": f"config:kora.enabled_methods.{flag}"})

builder = re.search(r"let middleware = (?:tower::)?ServiceBuilder::new\(\)", server)
if not builder:
    fail("ServiceBuilder chain not found")
chain_end = server.index(";", builder.end())
chain = server[builder.end() : chain_end]
layers = []
for match in re.finditer(r"\.(option_layer|layer)\(", chain):
    open_index = chain.index("(", match.start())
    expr = chain[open_index + 1 : balanced(chain, open_index) - 1]
    names = re.findall(r"\b([A-Z]\w*Layer)\b", expr)
    calls = re.findall(r"\b([a-z_]+_layer)\b", expr)
    name = names[0] if names else (calls[0] if calls else squash(expr).split("(")[0])
    keys = set()
    for path, call in re.findall(r"config\.((?:kora|validation|metrics)(?:\.\w+)+)(\()?", re.sub(r"\s+", "", expr)):
        if call:
            head, _, method = path.rpartition(".")
            path = f"{head}.{method[len('resolved_'):]}" if method.startswith("resolved_") else head
        keys.add(path)
    keys = sorted(keys)
    layers.append({"name": name, "optional": match.group(1) == "option_layer", "keys": keys})

entities["middleware"] = {"kind": "type", "label": "HTTP middleware", "data": {"signature": "outermost first"}}
for index, layer in enumerate(layers):
    lid = f"layer:{layer['name']}"
    if lid in entities:
        fail(f"duplicate middleware layer {layer['name']}")
    inner = layers[index + 1]["name"] if index + 1 < len(layers) else "RPC handler"
    parts = [f"wraps {inner}"]
    if layer["optional"]:
        parts.append("optional")
    if layer["keys"]:
        parts.append("from " + ", ".join(layer["keys"]))
    entities[lid] = {
        "kind": "member",
        "label": layer["name"],
        "data": {"signature": "; ".join(parts), "name": layer["name"], "optional": layer["optional"]},
        "evidence": [{"kind": "file", "source": SERVER}],
    }
    relationships.append({"id": f"contains:middleware->{lid}", "kind": "contains", "from": "middleware", "to": lid})
    if index + 1 < len(layers):
        relationships.append({"id": f"wraps:{lid}->layer:{inner}", "kind": "wraps", "from": lid, "to": f"layer:{inner}"})

result(entities=entities, relationships=relationships, schema="api/v0")
