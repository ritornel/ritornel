"""Compare the generated JSON Schema vocabulary and the two projection directions."""

import json


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False)


def literal(value):
    """A value as JSON Schema compares it: 1 and 1.0 are one number, and true is no number."""
    if isinstance(value, float) and value.is_integer():
        return canonical(int(value))
    if isinstance(value, list):
        return "[" + ",".join(map(literal, value)) + "]"
    if isinstance(value, dict):
        return "{" + ",".join(canonical(k) + ":" + literal(v) for k, v in sorted(value.items())) + "}"
    return canonical(value)


def literal_branches(branches):
    """A union's branches with each plain enum written as its values, as schemars writes
    them once one value is documented or stamped with x-ritornel-since. Unchanged unless
    every value is a branch of its own: a union whose values overlap means something else.
    """
    out = []
    for branch in branches:
        if isinstance(branch, dict) and "enum" in branch and branch.keys() <= {
                "type", "enum", "description", "title", "$comment", "examples"}:
            kind = {"type": branch["type"]} if "type" in branch else {}
            out.extend({"const": value, **kind} for value in branch["enum"])
        else:
            out.append(branch)
    values = [literal(b["const"]) for b in out if isinstance(b, dict) and "const" in b]
    return out if len(values) == len(set(values)) else list(branches)


def children(node):
    if not isinstance(node, dict):
        return
    for key in ("properties", "$defs", "patternProperties"):
        yield from node.get(key, {}).values()
    for key in ("oneOf", "anyOf", "allOf", "prefixItems"):
        yield from node.get(key, [])
    for key in ("items", "additionalProperties", "not", "if", "then", "else", "contains"):
        if key in node:
            yield node[key]


def references(node):
    if isinstance(node, dict) and "$ref" in node:
        yield node["$ref"]
    for child in children(node):
        yield from references(child)


ANY_WORD = {"type": "string"}
WORD_KEYS = {"const", "type", "x-ritornel-since", "description", "title", "$comment", "examples"}


def is_words(s):
    """Whether `s` is a list of string words and nothing else: a plain `enum`, or a `oneOf`
    whose every arm is one string `const`."""
    if not isinstance(s, dict) or not s.keys() <= {"type", "enum", "oneOf"} or s.get("type", "string") != "string":
        return False
    enum, arms = s.get("enum"), s.get("oneOf")
    if (enum is None) == (arms is None):
        return False
    if enum is not None:
        return isinstance(enum, list) and all(isinstance(word, str) for word in enum)
    return isinstance(arms, list) and all(
        isinstance(arm, dict) and arm.keys() <= WORD_KEYS and isinstance(arm.get("const"), str)
        and arm.get("type", "string") == "string" for arm in arms)


def named_words(s):
    """The named words of an open word list as Draft 2020-12 has it, `anyOf` a list of string
    words and any other string, with the class beside them; None for any other schema, or one
    with a sibling of the words' own keys. The comparison holds a new word to the class, and
    the catch-all stays in the wire for the overlap checks."""
    if not isinstance(s, dict) or s.get("x-ritornel-enum-class") != "open":
        return None
    branches = s.get("anyOf")
    if not isinstance(branches, list) or len(branches) != 2 or branches.count(ANY_WORD) != 1:
        return None
    words = next(branch for branch in branches if branch != ANY_WORD)
    if not is_words(words) or words.keys() & s.keys():
        return None
    return {**without(s, "anyOf"), **words}


def schema(s):
    """Strip documentation only at schema nodes. Property names and defaults are data.

    A plain enum is a union of its values (`literal_branches`).
    """
    if not isinstance(s, dict):
        return s
    out = dict(s)
    if out.get("x-ritornel-enum-class") == "closed":
        del out["x-ritornel-enum-class"]  # Closed is the default.
    if "enum" in out:
        unique, seen_lit = [], set()
        for value in out["enum"]:
            key = literal(value)
            if key not in seen_lit:
                seen_lit.add(key)
                unique.append(json.loads(key))
        if not out.keys() & {"oneOf", "anyOf", "allOf", "const"}:
            kind = {"type": out.pop("type")} if "type" in out else {}
            out.pop("enum")
            out["oneOf"] = [{"enum": unique, **kind}]
        else:
            out["enum"] = sorted(unique, key=literal)
    if "oneOf" in out:
        out["oneOf"] = literal_branches(out["oneOf"])
    for key in ("description", "title", "$comment", "examples"):
        out.pop(key, None)
    for key in ("properties", "$defs", "patternProperties"):
        if key in out:
            out[key] = {name: schema(v) for name, v in out[key].items()}
    for key in ("oneOf", "anyOf", "allOf", "prefixItems"):
        if key in out:
            out[key] = [schema(v) for v in out[key]]
            if key != "prefixItems":
                out[key].sort(key=canonical)
    for key in ("items", "additionalProperties", "not", "if", "then", "else", "contains"):
        if key in out:
            out[key] = schema(out[key])
    for key in ("type", "required"):
        if isinstance(out.get(key), list):
            out[key] = sorted(out[key], key=canonical)
    return out


def wire(doc):
    out = dict(doc)
    for key in ("contractVersion", "minContractVersion", "description"):
        out.pop(key, None)
    out["$defs"] = {
        side: schema(group) for side, group in doc["$defs"].items()
    }
    for key in ("event", "error"):
        if key in out:
            out[key] = schema(out[key])
    out["methods"] = {
        name: {**row, "params": schema(row["params"]), "result": schema(row["result"]),
               "needs": sorted(row["needs"])}
        for name, row in doc["methods"].items()
    }
    out["permissions"] = sorted(doc["permissions"])
    out["topics"] = {k: {**r, "needsAny": sorted(r["needsAny"])} for k, r in doc["topics"].items()}
    out["tokenRoles"] = {k: sorted(v) for k, v in doc["tokenRoles"].items()}
    return out


def without(mapping, *keys):
    return {k: v for k, v in mapping.items() if k not in keys}


ENUM_CLASSES = ("open", "closed")


def enum_class(node):
    """An enum or union is closed unless annotated open: readers refuse an unknown value."""
    value = node.get("x-ritornel-enum-class", "closed")
    if not isinstance(value, str) or value not in ENUM_CLASSES:
        raise ValueError(f"invalid x-ritornel-enum-class {value!r}")
    return value


def validate(doc):
    version = doc["contractVersion"]

    def stamp(node, key):
        if key in node and (type(node[key]) is not int or not 0 < node[key] <= version):
            raise ValueError(f"invalid {key} {node[key]!r} at version {version}")

    def visit(node):
        if isinstance(node, bool):
            return
        stamp(node, "x-ritornel-since")
        enum_class(node)
        if "$ref" in node:
            resolve(doc, node["$ref"])
        for child in children(node):
            visit(child)

    for group in doc["$defs"].values():
        visit(group)
    for key in ("event", "error"):
        if key in doc:
            visit(doc[key])
    for key in ("methods", "topics", "routes"):
        for row in doc[key].values():
            if isinstance(row, dict):
                stamp(row, "since")
                if key == "routes" and not isinstance(row.get("path"), str):
                    raise ValueError("route descriptor requires a string path")
                if key == "methods":
                    visit(row["params"])
                    visit(row["result"])


def resolve(doc, ref):
    if not ref.startswith("#/"):
        raise ValueError(f"unsupported schema reference {ref}")
    for key in ref[2:].split("/"):
        doc = doc[key.replace("~1", "/").replace("~0", "~")]
    return doc


def definition_ref(side, name):
    token = name.replace("~", "~0").replace("/", "~1")
    return f"#/$defs/{side}/$defs/{token}"


# The support and HTTP bodies json_schema.rs registers apart from any RPC: each is a root of
# its own, whatever else names it. Keep in sync with `SUPPORT_ROOTS` there.
SUPPORT = {
    "toServer": {"LinkRequest"},
    "fromServer": {"Receipt", "Topic", "Permission", "TokenRole", "PublicDescriptor",
                   "Health", "SocketTicket", "LinkGranted"},
}


def is_ops(name):
    return name.startswith("ops.")


def ops_only_refs(doc):
    """Find the definitions an inspection call alone can put on the wire."""
    def reachable(roots):
        pending = list(roots)
        seen = set()
        while pending:
            for ref in references(pending.pop()):
                if ref not in seen:
                    seen.add(ref)
                    pending.append(resolve(doc, ref))
        return seen

    ops, listener = [], [doc.get("event"), doc.get("error")]
    for name, row in doc["methods"].items():
        roots = ops if is_ops(name) else listener
        roots.extend((row["params"], row["result"]))
    inspection = reachable(ops)
    # A reference from ops cannot make a support or HTTP body inspection-only.
    for side, group in doc["$defs"].items():
        for name, node in group["$defs"].items():
            ref = definition_ref(side, name)
            if name in SUPPORT.get(side, ()):
                listener.append({"$ref": ref})
            elif ref not in inspection:
                listener.append(node)
    return inspection - reachable(listener)


def open_value(node):
    """The reference an OpenValue position holds: `anyOf` it or any object, marked open."""
    if not isinstance(node, dict) or node.get("x-ritornel-enum-class") != "open":
        return None
    branches = node.get("anyOf")
    if not isinstance(branches, list) or len(branches) != 2 or {"type": "object"} not in branches:
        return None
    held = next((b for b in branches if b != {"type": "object"}), None)
    return held["$ref"] if isinstance(held, dict) and held.keys() == {"$ref"} else None


def open_only_refs(doc):
    """Find the fromServer definitions an answer reaches only through an OpenValue position.

    An older client keeps a value it cannot read there whole, so such a definition takes
    an added branch or word as an open one does. One an answer also reaches elsewhere
    stays as it is marked.
    """
    defs = doc["$defs"].get("fromServer", {}).get("$defs", {})
    roots = [row["result"] for row in doc["methods"].values()] + [doc.get("event"), doc.get("error")]
    referenced = {ref for node in [*defs.values(), *roots] for ref in references(node)}
    # A support or HTTP body is a root, and so is every definition nothing names.
    roots += [{"$ref": definition_ref("fromServer", name)} for name in defs
              if name in SUPPORT["fromServer"] or definition_ref("fromServer", name) not in referenced]

    def held(node, found):
        ref = open_value(node)
        if ref:
            found.append((ref, True))
            return
        if isinstance(node, dict) and "$ref" in node:
            found.append((node["$ref"], False))
        for child in children(node):
            held(child, found)

    outside, through = set(), set()
    pending = [(root, False) for root in roots]
    while pending:
        node, opened = pending.pop()
        found = []
        held(node, found)
        for ref, wrapped in found:
            seen = through if opened or wrapped else outside
            if ref not in seen:
                seen.add(ref)
                pending.append((resolve(doc, ref), opened or wrapped))
    return through - outside


class Comparison:
    def __init__(self, old, new, base_version, version):
        self.old = old
        self.new = new
        self.base_version = base_version
        self.version = version
        self.open_only = open_only_refs(old)

    def unchanged(self, a, b):
        if canonical(a) != canonical(b):
            return False
        # An unchanged oneOf can acquire overlapping branches through a
        # change to a referenced definition, including a recursive one.
        pending = list(references(a))
        visited = set()
        while pending:
            ref = pending.pop()
            if ref in visited:
                continue
            visited.add(ref)
            old, new = resolve(self.old, ref), resolve(self.new, ref)
            if canonical(old) != canonical(new):
                return False
            pending.extend(references(old))
        return True

    def stamped(self, row, key):
        if not isinstance(row, dict):
            return False
        stamp = row.get(key)
        return type(stamp) is int and self.base_version < stamp <= self.version

    def compare(self, a, b, side, path, seen=frozenset(), opened=False):
        """Compare old `a` with new `b`. `opened` holds for a definition an answer reaches
        only through an OpenValue position (`open_only_refs`)."""
        if self.unchanged(a, b):
            return None
        if not isinstance(a, dict) or not isinstance(b, dict):
            return path
        pair = (id(a), id(b), side)
        if pair in seen:
            return None
        seen = seen | {pair}
        # An open word list is compared as its words, and keeps taking any other string.
        named_a, named_b = named_words(a), named_words(b)
        if named_a is not None and named_b is None:
            return path + " (no longer takes any other word)"
        if named_b is not None:
            a, b = named_a or a, named_b
        if "$ref" in a and "$ref" in b:
            left = resolve(self.old, a["$ref"])
            right = resolve(self.new, b["$ref"])
            if a["$ref"] != b["$ref"]:
                if isinstance(left, dict) and isinstance(right, dict) and enum_class(left) != enum_class(right):
                    return path + ".$ref enum class"
                issue = self.compare(left, right, side, path + "." + b["$ref"].rsplit("/", 1)[-1], seen,
                                     a["$ref"] in self.open_only)
                if issue:
                    return issue
            # Draft 2020-12 applies siblings of $ref as constraints too.
            a, b = without(a, "$ref"), without(b, "$ref")
        if a.get("required", []) != b.get("required", []):
            return path + ".required"
        props, new_props = a.get("properties", {}), b.get("properties", {})
        for key in props:
            if key not in new_props:
                return f"{path}.{key} removed"
            issue = self.compare(props[key], new_props[key], side, f"{path}.{key}", seen, opened)
            if issue:
                return issue
        if side == "toServer":
            for key in new_props.keys() - props.keys():
                if not self.stamped(new_props[key], "x-ritornel-since"):
                    return f"{path}.{key} needs x-ritornel-since"
        closed = enum_class(b) != "open" and not opened
        for keyword in ("oneOf", "anyOf"):
            if keyword in a or keyword in b:
                issue = self.union(a.get(keyword, []), b.get(keyword, []), side, path, seen, closed, keyword,
                                   opened)
                if issue:
                    return issue
        for key in ("items", "additionalProperties"):
            if key in a and key in b:
                issue = self.compare(a[key], b[key], side, f"{path}.{key}", seen, opened)
                if issue:
                    return issue
        handled = ["properties", "required", "anyOf", "oneOf"]
        handled += [k for k in ("items", "additionalProperties") if k in a and k in b]
        if canonical(without(a, *handled)) != canonical(without(b, *handled)):
            return path
        return None

    def union(self, old, new, side, path, seen, closed, keyword, opened=False):
        """Match alternatives independent of order. Preserve tag and payload."""
        if not old or not new:
            return path + "." + keyword
        remaining = list(new)
        for branch in old:
            for i, candidate in enumerate(remaining):
                if not self.compare(branch, candidate, side, path + "." + keyword, seen, opened):
                    if keyword == "oneOf" and not self.unchanged(branch, candidate):
                        doc, choices, match = ((self.new, new, candidate) if side == "toServer"
                                               else (self.old, old, branch))
                        shape = variant_shape(doc, match)
                        if any(other is not match and not disjoint(shape, variant_shape(doc, other))
                               for other in choices):
                            return path + ".oneOf (changed branches may overlap)"
                    remaining.pop(i)
                    break
            else:
                return path + "." + keyword
        for branch in remaining:
            shape = variant_shape(self.new, branch)
            if shape.get("type") == "null":
                return path + "." + keyword
            # An old client receives a new branch only through an open enum. An
            # old server never does, open or closed: a stamp keeps it from one.
            tag = discriminator(shape)
            old_tags = [discriminator(variant_shape(self.old, other)) for other in old]
            if side == "fromServer":
                if closed or not tag or not all(
                        t and t[0] == tag[0] and value_kind(t[1]) == value_kind(tag[1])
                        and literal(t[1]) != literal(tag[1]) for t in old_tags):
                    return path + "." + keyword
            # A reader keeps a value it does not know only as the kind its values are.
            if tag and tag[0] is not None:
                kinds = {value_kind(t[1]) for t in old_tags if t and t[0] == tag[0]}
                if kinds - {value_kind(tag[1])}:
                    return path + "." + keyword + " (a value of another kind)"
            # For oneOf, an overlapping addition can invalidate *old* inputs.
            if keyword == "oneOf" and not all(disjoint(shape, variant_shape(self.old, other)) for other in old):
                return path + ".oneOf (overlapping branches)"
            if side == "toServer" and not self.stamped(branch, "x-ritornel-since"):
                return path + " variant needs x-ritornel-since"
        return None

    def changes(self):
        a, b = self.old, self.new
        ops_only = ops_only_refs(a)
        for side, group in a["$defs"].items():
            defs = group["$defs"]
            current = b["$defs"].get(side, {}).get("$defs", {})
            for name, definition in defs.items():
                if definition_ref(side, name) in ops_only:
                    continue
                path = f"{side}.{name}"
                if name not in current:
                    yield path + " removed"
                else:
                    opened = definition_ref(side, name) in self.open_only
                    issue = self.compare(definition, current[name], side, path, opened=opened)
                    if issue:
                        yield issue
        for key in ("methods", "topics", "routes", "capabilities", "capabilityInfo", "tokenRoles"):
            for name, row in a.get(key, {}).items():
                if key == "methods" and is_ops(name):
                    continue
                path = f"{key}.{name}"
                if name not in b.get(key, {}):
                    yield path + " removed"
                    continue
                current = b[key][name]
                if key == "methods":
                    for field, side in (("params", "toServer"), ("result", "fromServer")):
                        issue = self.compare(row[field], current[field], side, path + "." + field)
                        if issue:
                            yield issue
                    row, current = without(row, "params", "result"), without(current, "params", "result")
                if row != current:
                    yield path
            if key in ("methods", "topics", "routes", "capabilityInfo"):
                for name in b.get(key, {}).keys() - a.get(key, {}).keys():
                    if not self.stamped(b[key][name], "since"):
                        yield f"{key}.{name} needs since"
        if not set(a["permissions"]) <= set(b["permissions"]):
            yield "permissions"
        for key in ("event", "error"):
            issue = self.compare(a.get(key), b.get(key), "fromServer", key)
            if issue:
                yield issue
        # A server says which sizes it serves, so one that serves another as well breaks nobody.
        if not set(a.get("imageSizes", [])) <= set(b.get("imageSizes", [])):
            yield "imageSizes"
        rest = ("$defs", "methods", "topics", "routes", "capabilities", "capabilityInfo", "tokenRoles", "permissions", "event", "error", "imageSizes")
        if canonical(without(a, *rest)) != canonical(without(b, *rest)):
            yield "contract constants"


def variant_shape(doc, branch):
    """Find a branch's discriminator through local references without unfolding a cycle."""
    seen = set()
    while isinstance(branch, dict) and "$ref" in branch and branch["$ref"] not in seen:
        if discriminator(branch):
            break
        seen.add(branch["$ref"])
        branch = resolve(doc, branch["$ref"])
    return branch if isinstance(branch, dict) else {}


def discriminator(branch):
    if "const" in branch:
        return ("", branch["const"])
    for key in branch.get("required", []):
        field = branch.get("properties", {}).get(key)
        if isinstance(field, dict) and "const" in field:
            return (key, field["const"])
    required = branch.get("required", [])
    if (branch.get("type") == "object" and branch.get("additionalProperties") is False and len(required) == 1
            and set(branch.get("properties", {})) == set(required)):
        return (None, required[0])  # Externally tagged object keyed by the variant name.
    return None


def value_kind(value):
    return "number" if type(value) in (int, float) else type(value).__name__


def literal_values(schema):
    if "const" in schema:
        return {literal(schema["const"])}
    for key in ("oneOf", "anyOf"):
        if key in schema:
            parts = [literal_values(branch) if isinstance(branch, dict) else None for branch in schema[key]]
            if all(part is not None for part in parts):
                return set().union(*parts)
    return None


def disjoint(a, b):
    values, other = literal_values(a), literal_values(b)
    if values is not None and other is not None:
        return values.isdisjoint(other)
    left, right = discriminator(a), discriminator(b)
    if left and right and left[0] == right[0] and literal(left[1]) != literal(right[1]):
        return True
    x, y = a.get("type"), b.get("type")
    return isinstance(x, str) and isinstance(y, str) and x != y and {x, y} != {"integer", "number"}
