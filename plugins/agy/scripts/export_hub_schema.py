# /// script
# requires-python = ">=3.10"
# dependencies = ["protobuf==6.33.5"]
# ///
"""Export the embedded Hub service and its imports for offline version comparison.

uv run export_hub_schema.py PATH_TO_BINARY NEW_OUTPUT_DIRECTORY
Compare schema.json with diff -u. The descriptor set retains the original options.
"""
import argparse
import hashlib
import json
import mmap
import os
import re
import subprocess
from pathlib import Path
import tempfile

from google.protobuf import descriptor_pb2, descriptor_pool, json_format
from google.protobuf.message import DecodeError


SERVICE = "exa.language_server_pb.LanguageServerService"
ROOT = "third_party/jetski/language_server_pb/language_server.proto"


def varint(data, offset):
    value = 0
    for shift in range(0, 70, 7):
        byte = data[offset]
        value |= (byte & 127) << shift
        offset += 1
        if byte < 128:
            return value, offset
    raise ValueError("oversized varint")


def descriptor_at(data, start):
    # Go stores serialized descriptors contiguously. All currently registered
    # FileDescriptorProto fields are varints or length-delimited values.
    pos = start
    known = descriptor_pb2.FileDescriptorProto.DESCRIPTOR.fields_by_number
    while pos < len(data):
        tag, after = varint(data, pos)
        field = tag >> 3
        if field not in known or (field == 1 and pos > start):
            break
        if tag & 7 == 2:
            size, after = varint(data, after)
            after += size
        elif tag & 7 == 0:
            _, after = varint(data, after)
        else:
            break
        if after > len(data):
            break
        pos = after
        if field == 12 and data[after-6:after] in (b"proto2", b"proto3"):
            break
    return descriptor_pb2.FileDescriptorProto.FromString(data[start:pos])


def find_descriptor(data, name):
    # Serialize just the name to obtain its exact field tag and length prefix.
    needle = descriptor_pb2.FileDescriptorProto(name=name).SerializeToString()
    index = data.find(needle)
    results = {}
    while index >= 0:
        try:
            item = descriptor_at(data, index)
            if item.name == name and (item.message_type or item.enum_type or item.service
                                      or item.extension or item.dependency or item.options.ListFields()):
                results[item.SerializeToString(deterministic=True)] = item
        except (DecodeError, IndexError, ValueError):
            pass
        index = data.find(needle, index + len(needle))
    if len(results) != 1:
        raise ValueError(f"{name}: expected one distinct descriptor, found {len(results)}")
    return next(iter(results.values()))


def extract(data):
    pool = descriptor_pool.DescriptorPool()
    files = {}

    def visit(name):
        if name in files:
            return
        item = find_descriptor(data, name)
        for dep in item.dependency:
            visit(dep)
        pool.Add(item)
        files[name] = item

    visit(ROOT)
    service = pool.FindServiceByName(SERVICE)
    if not service.methods:
        raise ValueError("service descriptor has no methods")
    result = descriptor_pb2.FileDescriptorSet(file=files.values())
    return result, len(service.methods)


def go_rodata(binary, data):
    # The embedded C++ runtime can contain different revisions of the same proto.
    # Go string constants for the macOS release are in this Mach-O section.
    listing = subprocess.check_output(["otool", "-l", str(binary)], text=True)
    matches = re.findall(r"sectname __rodata\s+segname __TEXT\s+addr \S+\s+size (0x[0-9a-fA-F]+)\s+offset (\d+)", listing)
    if len(matches) != 1:
        raise ValueError("expected a single thin macOS binary with a Go __TEXT,__rodata section")
    size, offset = matches[0]
    start = int(offset)
    return data[start:start + int(size, 16)]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    if args.output.exists():
        parser.error("use a new output directory to preserve the baseline")
    with args.binary.open("rb") as f, mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) as data:
        digest = hashlib.sha256(data).hexdigest()
        descriptors, methods = extract(go_rodata(args.binary, data))
    args.output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.output.parent) as tmp:
        stage = Path(tmp) / "snapshot"
        stage.mkdir()
        (stage / "hub.protoset").write_bytes(descriptors.SerializeToString(deterministic=True))
        # Key by filename so dependency discovery order does not pollute the diff.
        readable = {item.name: json_format.MessageToDict(item, preserving_proto_field_name=True)
                    for item in descriptors.file}
        (stage / "schema.json").write_text(json.dumps(readable, sort_keys=True, indent=2) + "\n")
        info = {"binarySHA256": digest, "service": SERVICE, "methods": methods,
                "files": len(descriptors.file)}
        (stage / "manifest.json").write_text(json.dumps(info, indent=2) + "\n")
        os.rename(stage, args.output)
    print(json.dumps(info))


if __name__ == "__main__":
    main()
