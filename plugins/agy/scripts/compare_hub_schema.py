# /// script
# requires-python = ">=3.10"
# dependencies = ["protobuf==6.33.5"]
# ///
"""Compare RPCs and their reachable message/enum definitions in two Hub snapshots.

uv run compare_hub_schema.py OLD_DIRECTORY NEW_DIRECTORY [RPC ...]
Exit 0 for equal, 1 for differences, 2 for invalid input. Additions are reported
for review as well. This compares structural contracts, not runtime behavior.
"""
import argparse
import json
from pathlib import Path
import sys

from google.protobuf import descriptor_pb2
from google.protobuf.message import DecodeError


SERVICE = "exa.language_server_pb.LanguageServerService"


def options(descriptor):
    return descriptor.options.SerializeToString(deterministic=True).hex()


class Contract:
    def __init__(self, path):
        image = descriptor_pb2.FileDescriptorSet.FromString((path / "hub.protoset").read_bytes())
        self.methods = {}
        self.messages = {}
        self.enums = {}
        self.file_semantics = {}
        for file in image.file:
            prefix = "." + file.package + "." if file.package else "."
            self.index(prefix, file.message_type, file.enum_type,
                       (file.syntax or "proto2", file.edition, file.options.features.SerializeToString(deterministic=True).hex()))
            for service in file.service:
                if (prefix + service.name).lstrip(".") == SERVICE:
                    self.methods = {method.name: method for method in service.method}
        if not self.methods:
            raise ValueError(f"{path}: missing {SERVICE}")

    def index(self, prefix, messages, enums, semantics):
        for enum in enums:
            self.enums[prefix + enum.name] = enum
            self.file_semantics[prefix + enum.name] = semantics
        for message in messages:
            name = prefix + message.name
            self.messages[name] = message
            self.file_semantics[name] = semantics
            self.index(name + ".", message.nested_type, message.enum_type, semantics)

    def surface(self, selected):
        rows = {}
        pending = set()
        for name in selected:
            method = self.methods.get(name)
            if method:
                rows["rpc " + name] = [method.input_type, method.output_type,
                                       method.client_streaming, method.server_streaming, options(method)]
                pending.update([method.input_type, method.output_type])
        visited = set()
        while pending:
            name = pending.pop()
            if name in visited:
                continue
            visited.add(name)
            if name in self.enums:
                enum = self.enums[name]
                rows["enum " + name] = [options(enum), enum.value[0].name, self.file_semantics[name]]
                for value in enum.value:
                    rows[f"{name}.{value.name}"] = [value.number, options(value)]
                continue
            msg = self.messages[name]
            rows["message " + name] = [options(msg), self.file_semantics[name]]
            for field in msg.field:
                group = msg.oneof_decl[field.oneof_index] if field.HasField("oneof_index") else None
                record = {
                    "name": field.name, "json": field.json_name,
                    "type": field.type_name or field.Type.Name(field.type),
                    "label": field.Label.Name(field.label),
                }
                if field.type == field.TYPE_GROUP:
                    record["group"] = True
                if group is not None:
                    record["oneof"] = group.name
                    if group.HasField("options"):
                        record["oneofOptions"] = options(group)
                if field.proto3_optional:
                    record["explicitOptional"] = True
                if field.HasField("default_value"):
                    record["default"] = field.default_value
                if field.HasField("options"):
                    record["options"] = options(field)
                if field.type_name:
                    pending.add(field.type_name)
                rows[f"{name} field {field.number}"] = record
        return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("old", type=Path)
    parser.add_argument("new", type=Path)
    parser.add_argument("rpc", nargs="*")
    args = parser.parse_args()
    try:
        old, new = Contract(args.old), Contract(args.new)
        known = old.methods.keys() | new.methods.keys()
        missing = set(args.rpc) - known
        if missing:
            parser.error("RPC absent in both snapshots: " + ", ".join(sorted(missing)))
        left = old.surface(args.rpc or known)
        right = new.surface(args.rpc or known)
    except (DecodeError, OSError, ValueError, KeyError) as exc:
        parser.error(str(exc))
    changes = 0
    for key in sorted(left.keys() | right.keys()):
        if key in left and key in right and left[key] == right[key]:
            continue
        changes += 1
        for sign, table in [("-", left), ("+", right)]:
            if key in table:
                print(sign, key, json.dumps(table[key], sort_keys=True, ensure_ascii=False))
    print(f"{changes} structural differences", file=sys.stderr)
    return int(bool(changes))


if __name__ == "__main__":
    sys.exit(main())
