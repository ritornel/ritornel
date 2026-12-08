"""Compatibility fixtures and end-to-end checks against independent Git revisions."""

import copy
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

import contract_replica as replica
import contract_schema as schemas


def fixture():
    return {"contractVersion": 12, "minContractVersion": 12,
            "$defs": {k: {"$defs": {}} for k in ("toServer", "fromServer")},
            "methods": {}, "routes": {}, "topics": {}, "capabilities": {},
            "permissions": [], "tokenRoles": {}}


def problems(old, new):
    return list(schemas.Comparison(schemas.wire(old), schemas.wire(new), 12, 13).changes())


def fieldset(**fields):
    return {"type": "object", "properties": fields}


OPEN = {"x-ritornel-enum-class": "open"}


def typed(s, side, name):
    doc = fixture()
    doc["$defs"][side]["$defs"][name] = s
    return doc


class Compatibility(unittest.TestCase):
    def check(self, a, b, *, ok, side="fromServer", name="Model"):
        diff = problems(typed(a, side, name), typed(b, side, name))
        self.assertEqual(not diff, ok, (a, b, diff))

    def test_fields(self):
        flag = {"type": "boolean", "default": False}
        old = fieldset(enabled=flag)
        for side in ("toServer", "fromServer"):
            self.check(old, fieldset(), side=side, ok=False)
            self.check(old, fieldset(renamed=flag), side=side, ok=False)
            self.check(old, {**old, "required": ["enabled"]}, side=side, ok=False)
            for replacement in ({"type": "boolean"}, {"type": "boolean", "default": True},
                                {"type": ["boolean", "null"], "default": False}, {"type": "integer"}):
                self.check(old, fieldset(enabled=replacement), side=side, ok=False)
            for stamp in (None, 11, 12, 13, 14, True, "13"):
                added = flag if stamp is None else {**flag, "x-ritornel-since": stamp}
                self.check(old, fieldset(enabled=flag, extra=added), side=side,
                           ok=side == "fromServer" or stamp == 13)
            self.check(old, {**fieldset(enabled=flag, extra=flag), "required": ["extra"]},
                       side=side, ok=False)

    def test_schema_annotations(self):
        for key, left, right in (("x-ritornel-id-prefix", "play", "player"),
                                 ("x-ritornel-enum-class", "closed", "open"),
                                 ("x-ritornel-patch", True, False)):
            self.check({"type": "string", key: left}, {"type": "string", key: right}, ok=False)
        self.check(fieldset(description={"type": "number"}), fieldset(), ok=False)
        self.check({"type": "string", "description": "Old"}, {"type": "string"}, ok=True)
        self.check({"type": "string", "default": {"description": "old"}},
                   {"type": "string", "default": {}}, ok=False)

    def test_enum_class_is_open_or_closed(self):
        for value in (True, None, 1, "clsoed", "Open", ""):
            with self.subTest(value=value):
                node = {"enum": ["a"], "x-ritornel-enum-class": value}
                with self.assertRaises(ValueError):
                    schemas.validate(typed(node, "fromServer", "Model"))
                with self.assertRaises(ValueError):
                    self.check(node, {**node, "enum": ["a", "b"]}, ok=False)
        for value in ("open", "closed"):
            schemas.validate(typed({"enum": ["a"], "x-ritornel-enum-class": value}, "fromServer", "Model"))

    def test_explicit_closed_is_the_default(self):
        implicit = {"enum": ["a"]}
        closed = {**implicit, "x-ritornel-enum-class": "closed"}
        opened = {**implicit, **OPEN}
        for side in ("fromServer", "toServer"):
            self.assertEqual(schemas.wire(typed(implicit, side, "Model")),
                             schemas.wire(typed(closed, side, "Model")))
            self.check(closed, opened, side=side, ok=False)
            self.check(opened, closed, side=side, ok=False)

    def test_enums_and_unions(self):
        a, b = {"const": "a", "type": "string"}, {"const": "b", "type": "string"}
        stamped = {**b, "x-ritornel-since": 13}
        for key in ("oneOf", "anyOf"):
            self.check({key: [a, b]}, {key: [b, a]}, ok=True)
            self.check({key: [a, b]}, {key: [b]}, ok=False)
            self.check({key: [a, b], **OPEN}, {key: [b], **OPEN}, ok=False)
            for side in ("fromServer", "toServer"):
                # Unmarked, an enum is closed: a reader refuses a value it does not know.
                self.check({key: [a]}, {key: [a, b]}, side=side, ok=False)
                self.check({key: [a]}, {key: [a, stamped]}, side=side, ok=False)
                for name in ("Model", "HealthStatus", "Frame"):
                    self.check({key: [a]}, {key: [a, b]}, side=side, name=name, ok=False)
                # Opening or closing an enum changes what an old reader accepts.
                self.check({key: [a]}, {key: [a], **OPEN}, side=side, ok=False)
                self.check({key: [a], **OPEN}, {key: [a]}, side=side, ok=False)
            self.check({key: [a], **OPEN}, {key: [a, b], **OPEN}, ok=True)
            self.check({key: [a], **OPEN}, {key: [a, b], **OPEN}, side="toServer", ok=False)
            self.check({key: [a], **OPEN}, {key: [a, stamped], **OPEN}, side="toServer", ok=True)
            self.check({key: [{"type": "integer"}], **OPEN},
                       {key: [{"type": "integer"}, {"type": "string"}], **OPEN}, ok=False)
        for side in ("fromServer", "toServer"):
            self.check({"oneOf": [a], **OPEN}, {"oneOf": [a, {"type": "string"}], **OPEN}, side=side, ok=False)
            self.check({"enum": ["a"]}, {"enum": ["a", "b"]}, side=side, ok=False)
        self.check({"enum": ["a"], **OPEN}, {"enum": ["a", "b"], **OPEN}, ok=True)
        self.check({"enum": ["a"], **OPEN}, {"enum": ["a", "b"], **OPEN}, side="toServer", ok=False)

    def test_reference_to_other_enum_class(self):
        old = fixture()
        defs = old["$defs"]["fromServer"]["$defs"]
        defs["Shut"] = {"enum": ["a"]}
        defs["Model"] = fieldset(state={"$ref": "#/$defs/fromServer/$defs/Shut"})
        new = copy.deepcopy(old)
        defs = new["$defs"]["fromServer"]["$defs"]
        defs["Ajar"] = {"enum": ["a"], **OPEN}
        defs["Model"]["properties"]["state"]["$ref"] = "#/$defs/fromServer/$defs/Ajar"
        self.assertIn("fromServer.Model.state.$ref enum class", problems(old, new))
        defs["Ajar"] = {"enum": ["a"]}
        self.assertFalse(problems(old, new))

    def test_recursive_variant(self):
        for side in ("toServer", "fromServer"):
            ref = {"$ref": f"#/$defs/{side}/$defs/Tree"}
            group = {"properties": {"kind": {"const": "group"}, "children": {"type": "array", "items": ref}},
                     "required": ["kind", "children"], "type": "object"}
            leaf = {"properties": {"kind": {"const": "leaf"}, "value": {"type": "string"}},
                    "required": ["kind", "value"], "type": "object"}
            old = typed({"oneOf": [group, leaf]}, side, "Tree")
            new = copy.deepcopy(old)
            variants = new["$defs"][side]["$defs"]["Tree"]["oneOf"]
            variants.reverse()
            self.assertFalse(problems(old, new))
            variants[0]["properties"]["value"]["type"] = "boolean"
            self.assertTrue(problems(old, new))
            new = copy.deepcopy(old)
            defs = new["$defs"][side]["$defs"]
            defs["Other"] = copy.deepcopy(defs["Tree"])
            for branch in (defs["Tree"], defs["Other"]):
                branch["oneOf"][0]["properties"]["children"]["items"]["$ref"] = ref["$ref"].replace("Tree", "Other")
            self.assertFalse(problems(old, new))
            defs["Other"]["oneOf"][1]["required"].append("extra")
            self.assertTrue(problems(old, new))

    def test_untagged_union_variance(self):
        for keyword in ("anyOf", "oneOf"):
            narrow = {keyword: [{"type": "string"}, {"type": "boolean"}], **OPEN}
            wide = {**narrow, keyword: narrow[keyword] + [{"type": "integer"}]}
            for side in ("fromServer", "toServer"):
                self.check(narrow, wide, side=side, ok=False)
                self.check(wide, narrow, side=side, ok=False)
            wide[keyword][-1]["since"] = 13
            self.check(narrow, wide, side="toServer", ok=False)
            del wide[keyword][-1]["since"]
            wide[keyword][-1]["x-ritornel-since"] = 13
            self.check(narrow, wide, side="toServer", ok=True)
            self.check(narrow, {**narrow, keyword: narrow[keyword] + [{"type": "integer", "const": 1}]}, ok=False)
            nullable = {**narrow, keyword: narrow[keyword] + [{"type": "null"}]}
            self.check(nullable, narrow, ok=False)
            self.check(narrow, nullable, side="toServer", ok=False)

    def test_external_union_tags(self):
        def variant(name):
            return {**fieldset(**{name: {"type": "integer"}}), "required": [name], "additionalProperties": False}
        self.check({"oneOf": [variant("first")]}, {"oneOf": [variant("first"), variant("second")]}, ok=False)
        old = {"oneOf": [variant("first")], **OPEN}
        new = {"oneOf": [variant("first"), variant("second")], **OPEN}
        self.check(old, new, ok=True)
        self.check(new, old, ok=False)
        self.check(old, new, side="toServer", ok=False)
        new["oneOf"][1]["x-ritornel-since"] = 13
        self.check(old, new, side="toServer", ok=True)

    def test_invalid_reference_or_stamp(self):
        for value in (13, 0, False, "12"):
            with self.assertRaises(ValueError):
                schemas.validate(typed(fieldset(flag={"type": "boolean", "x-ritornel-since": value}),
                                       "toServer", "Model"))
        with self.assertRaises(KeyError):
            schemas.validate(typed({"$ref": "#/missing"}, "fromServer", "Model"))

    def test_ref_can_make_previously_exclusive_branches_overlap(self):
        old = fixture()
        defs = old["$defs"]["toServer"]["$defs"]
        tag = lambda value: {"type": "string", "const": value}
        defs["First"] = {"oneOf": [tag("first")], **OPEN}
        defs["Second"] = {"oneOf": [tag("second")]}
        defs["Choice"] = {"oneOf": [{"$ref": "#/$defs/toServer/$defs/" + name} for name in ("First", "Second")]}
        new = copy.deepcopy(old)
        new["$defs"]["toServer"]["$defs"]["First"]["oneOf"].append({**tag("second"), "x-ritornel-since": 13})
        self.assertTrue(problems(old, new))
        new["$defs"]["toServer"]["$defs"]["First"]["oneOf"][-1]["const"] = "third"
        self.assertFalse(problems(old, new))

    def test_registries(self):
        method = {"kind": "query", "linkOnly": False, "needs": ["library:read"],
                  "onSatellite": "forward", "params": {}, "result": {}}
        for key, row in (("methods", method), ("topics", {"needsAny": [], "perPlayer": False}),
                         ("routes", {"path": "/v1/demo"})):
            for stamp in (None, 12, 13, 14):
                new = fixture()
                new[key]["demo"] = row if stamp is None else {**row, "since": stamp}
                self.assertEqual(not problems(fixture(), new), stamp == 13)
        old = fixture()
        old["methods"]["demo"] = method
        for k, v in (("kind", "command"), ("needs", []), ("linkOnly", True), ("onSatellite", "refused")):
            new = copy.deepcopy(old)
            new["methods"]["demo"][k] = v
            self.assertTrue(problems(old, new), k)
        self.assertTrue(problems(old, fixture()))
        new = fixture()
        new["routes"]["demo"] = "/v1/demo"
        self.assertTrue(problems(fixture(), new))
        old["methods"]["demo"]["onSatellite"] = "refused"
        for placement in ("forward", "local"):
            new = copy.deepcopy(old)
            new["methods"]["demo"]["onSatellite"] = placement
            self.assertTrue(problems(old, new))

    def test_swift_models_match_the_compatibility_floor(self):
        contract = pathlib.Path(__file__).resolve().parents[1] / "contract"
        doc = json.loads((contract / "contract.json").read_text(encoding="utf-8"))
        swift = (contract / "RitornelContract.swift").read_text(encoding="utf-8")
        ops_only = schemas.ops_only_refs(doc)
        definitions = {schemas.definition_ref(side, name): name
                       for side, group in doc["$defs"].items() for name in group["$defs"]}
        kept = {name for ref, name in definitions.items() if ref not in ops_only}

        # Models are top-level or directly inside a direction namespace. Enum payloads
        # nested inside models can have the same names as unrelated wire types.
        declaration = r"public (?:enum|struct|typealias) `?(\w+)"
        declared = set(re.findall("^" + declaration, swift, re.MULTILINE))
        for body in re.findall(r"^public enum (?:ToServer|FromServer) \{\n(.*?)^\}",
                               swift, re.MULTILINE | re.DOTALL):
            declared.update(re.findall("^    " + declaration, body, re.MULTILINE))
        self.assertEqual(declared.intersection(definitions.values()), kept)

    def test_inspection_types_shared_with_other_roots_keep_the_floor(self):
        nested = {"$ref": "#/$defs/fromServer/$defs/Nested"}
        outer = {"$ref": "#/$defs/fromServer/$defs/Outer"}
        old = fixture()
        defs = old["$defs"]["fromServer"]["$defs"]
        defs["Outer"] = fieldset(items={"type": "array", "items": nested})
        defs["Nested"] = {"type": "string"}
        row = {"kind": "query", "params": {}, "result": outer, "needs": []}
        old["methods"]["ops.table"] = row
        for root in ("ops only", "methods", "event", "error", "PublicDescriptor"):
            with self.subTest(root=root):
                doc = copy.deepcopy(old)
                if root == "methods":
                    doc["methods"]["library.get"] = {**row, "result": nested}
                elif root in ("event", "error"):
                    doc[root] = fieldset(value=nested)
                elif root == "PublicDescriptor":
                    # The HTTP body itself can also be referenced by inspection.
                    doc["$defs"]["fromServer"]["$defs"][root] = fieldset(value=nested)
                    ref = schemas.definition_ref("fromServer", root)
                    doc["methods"]["ops.db"] = {**row, "result": {"$ref": ref}}
                new = copy.deepcopy(doc)
                new["$defs"]["fromServer"]["$defs"]["Nested"] = {"type": "integer"}
                self.assertEqual(bool(problems(doc, new)), root != "ops only")

    def test_replica(self):
        def changes(sql):
            return list(replica.changes(replica.catalog("CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT);"),
                                        replica.catalog(sql)))
        self.assertFalse(changes("create table t (id integer primary key, a text, b text);"))
        self.assertFalse(changes("create table t(id integer primary key,a text); create table u(id int not null);"))
        for default in ("CURRENT_TIMESTAMP", "CURRENT_DATE", "CURRENT_TIME", "(1 + 2)"):
            self.assertTrue(changes(f"create table t(id integer primary key,a text,b text default {default})"))
        self.assertFalse(changes("create table t(id integer primary key,a text,b text default 'constant')"))
        trigger = "create trigger t after insert on t begin select 1; end;"
        old = replica.catalog("create table t(id integer);" + trigger)
        self.assertEqual(set(old), {("table", "t"), ("trigger", "t")})
        self.assertTrue(list(replica.changes(old, replica.catalog("create table t(id text);" + trigger))))
        for ddl in ("create table t(id integer primary key)", "create table t(id text primary key,a text)",
                    "create table t(id integer primary key,a text,b text not null default '')",
                    "create table t(id integer primary key,a text check(length(a)>1))",
                    "create table t(id integer primary key,a text default 'changed')",
                    "create table t(id integer primary key,a text) strict", "create table renamed(id integer)"):
            self.assertTrue(changes(ddl), ddl)


class GitChecks(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="ritornel-contract-")
        self.addCleanup(self.scratch.cleanup)
        self.root = pathlib.Path(self.scratch.name)
        (self.root / "contract").mkdir()
        (self.root / "crates/ritornel-contract/src").mkdir(parents=True)
        scripts = self.root / "scripts"
        scripts.mkdir()
        for name in ("check-contract.py", "contract_schema.py", "contract_replica.py"):
            shutil.copy(pathlib.Path(__file__).with_name(name), scripts)
        self.git("init", "--quiet")
        self.snapshot(12, 12)
        self.git("add", ".")
        self.git("commit", "-qm", "release")
        self.git("tag", "release")

    def git(self, *args):
        return subprocess.check_output(["git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
                                        "-c", "commit.gpgsign=false", *args], cwd=self.root, text=True)

    def write(self, name, value):
        (self.root / name).write_text(value, encoding="utf-8")

    def check(self, ok, *args, base="release"):
        env = os.environ.copy()
        env.pop("RITORNEL_CONTRACT_BASE", None)
        if base is not None:
            env["RITORNEL_CONTRACT_BASE"] = base
        result = subprocess.run([sys.executable, "scripts/check-contract.py", *args], cwd=self.root,
                                env=env, capture_output=True, text=True)
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        return result.stderr

    def snapshot(self, version, floor, **updates):
        doc = dict(fixture(), contractVersion=version, minContractVersion=floor, **updates)
        self.write("contract/contract.json", json.dumps(doc))
        self.write("contract/contract.version", f"version {version}\ndigest aaaa\n")
        self.write(
            "contract/contract.ts",
            f"export const CONTRACT_VERSION = {version};\nexport const MIN_CONTRACT_VERSION = {floor};\n",
        )
        self.write(
            "crates/ritornel-contract/src/lib.rs",
            f"pub const CONTRACT_VERSION: u32 = {version};\npub const MIN_CONTRACT_VERSION: u32 = {floor};\n",
        )
        self.write("contract/RitornelContract.swift",
                   f"public let CONTRACT_VERSION = {version}\npublic let MIN_CONTRACT_VERSION = {floor}\n")
        self.write("contract/version.toml", f'min_contract_version = {floor}\nfloor_commit = ""\n')

    def test_single_bump_and_floor(self):
        self.check(True)
        self.check(False, base="missing")
        self.snapshot(12, 12, permissions=["read"])
        self.check(False)
        self.snapshot(13, 12, permissions=["read"])
        self.check(True)
        self.snapshot(14, 12, permissions=["read"])
        self.check(False)
        self.snapshot(13, 12, eventMethod="other")
        self.check(False)
        self.snapshot(13, 13, eventMethod="other")
        self.check(True)
        self.write("contract/contract.ts", "export const CONTRACT_VERSION = 14;\n")
        self.check(False)

    def commit(self, tag, version, floor, **updates):
        self.snapshot(version, floor, **updates)
        self.git("add", ".")
        self.git("commit", "-qm", f"{version}, floor {floor}")
        self.git("tag", "-f", tag)

    def released(self, ref):
        self.git("update-ref", "refs/remotes/origin/main", ref)

    def test_inspection_changes_require_a_version_bump_only(self):
        defs = fixture()["$defs"]
        defs["toServer"]["$defs"]["Inspect"] = {"type": "string"}
        params = {"$ref": "#/$defs/toServer/$defs/Inspect"}
        method = {"kind": "query", "needs": [], "params": params, "result": {}, "since": 12}
        self.commit("inspection", 12, 12, methods={"ops.table": method}, **{"$defs": defs})
        changed = copy.deepcopy(defs)
        changed["toServer"]["$defs"]["Inspect"] = {"type": "integer"}
        for methods, models in (({"ops.table": method}, changed),
                                ({"ops.table": {**method, "result": {"type": "integer"}}}, defs),
                                ({}, fixture()["$defs"])):
            for version in (12, 13):
                self.snapshot(version, 12, methods=methods, **{"$defs": models})
                self.check(version == 13, base="inspection")

        shared = {"ops.table": method, "library.get": method}
        self.commit("shared", 12, 12, methods=shared, **{"$defs": defs})
        self.snapshot(13, 12, methods=shared, **{"$defs": changed})
        self.assertIn("breaks supported version 12", self.check(False, base="shared"))
        self.snapshot(13, 13, methods=shared, **{"$defs": changed})
        self.check(True, base="shared")

    def test_unreleased_v18_is_amended_in_place(self):
        self.commit("v18", 18, 18, permissions=["read"])
        self.snapshot(18, 18, permissions=["read", "write"])
        # Without a release branch to read, a change raises the version.
        self.check(False, base="v18")
        self.released("release")
        self.check(True, base="v18")
        # No peer holds an unreleased version, so even a removal amends it.
        self.snapshot(18, 18, permissions=[])
        self.check(True, base="v18")
        self.snapshot(19, 18, permissions=["read", "write"])
        self.check(True, base="v18")
        # Once the release branch carries 18, it is not amended again.
        self.released("v18")
        self.snapshot(18, 18, permissions=["read", "write"])
        self.check(False, base="v18")

    def test_only_v18_at_floor_18_is_amended(self):
        self.commit("v18", 18, 18)
        for version, floor in ((18, 17), (17, 17), (19, 19), (19, 18)):
            with self.subTest(version=version, floor=floor):
                self.commit("base", version, floor, permissions=["read"])
                self.snapshot(version, floor, permissions=[])
                for released in ("release", "v18"):
                    self.released(released)
                    self.check(False, base="base")
        # Raising the floor to 18 in place would drop peers at 17 unseen.
        self.commit("base", 18, 17, permissions=["read"])
        self.snapshot(18, 18, permissions=["read", "write"])
        self.released("release")
        self.check(False, base="base")

    def test_real_wire_version_bump_preserves_owner_floor(self):
        path = "contract/contract.json"
        real = json.loads((pathlib.Path(__file__).resolve().parents[1] / path).read_text())
        version = real["contractVersion"]
        floor = real.get("minContractVersion", version)
        self.snapshot(version, floor)
        self.write(path, json.dumps(real))
        self.git("add", path)
        self.git("commit", "-qam", "real schema")
        self.snapshot(version + 1, floor)
        real["contractVersion"] = version + 1
        method = next(name for name in ("album.get", "albums.get") if name in real["methods"])
        for change in ("removed", "permissions", "required"):
            with self.subTest(change=change):
                doc = copy.deepcopy(real)
                row = doc["methods"][method]
                if change == "removed":
                    del doc["methods"][method]
                elif change == "permissions":
                    row["needs"].append("new:permission")
                else:
                    name = row["result"]["$ref"].rsplit("/", 1)[-1]
                    result = doc["$defs"]["fromServer"]["$defs"][name]
                    result["properties"]["newField"] = {"type": "string"}
                    result["required"].append("newField")
                self.write(path, json.dumps(doc))
                self.assertIn(f"breaks supported version {version}", self.check(False, base="HEAD"))

    def test_floor_policy_required_only_in_current_checkout(self):
        path = "contract/version.toml"
        self.git("checkout", "--quiet", "--orphan", "historical")
        (self.root / path).unlink()
        self.git("add", "-u")
        self.git("commit", "-qm", "historical release without floor policy")
        self.assertIn(path, self.check(False, base="HEAD"))
        self.write(path, 'min_contract_version = 12\nfloor_commit = ""\n')
        self.check(True, base="HEAD")

    def test_floor_independent_of_trunk(self):
        # An already committed trunk mistakenly removed a released feature.
        self.snapshot(12, 12, eventMethod="old")
        self.git("add", ".")
        self.git("commit", "-qm", "supported floor")
        self.git("tag", "floor")
        self.snapshot(13, 12, eventMethod="changed")
        self.git("add", ".")
        self.git("commit", "-qm", "trunk")
        self.check(True, base="HEAD")
        path = self.root / "contract/version.toml"
        path.write_text(path.read_text().replace('floor_commit = ""', 'floor_commit = "floor"'))
        self.check(False, base="HEAD")

    def test_disjoint_trunks(self):
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")
        self.git("checkout", "--quiet", "--orphan", "v0.2")
        self.git("add", ".")
        self.git("commit", "-qm", "v0.2")
        self.git("update-ref", "refs/remotes/origin/v0.2", "HEAD")
        self.check(True, base=None)


if __name__ == "__main__":
    unittest.main()
