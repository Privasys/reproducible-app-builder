#!/usr/bin/env python3
# Copyright (c) Privasys. All rights reserved.
# Licensed under the GNU Affero General Public License v3.0. See LICENSE file for details.
"""Take a WASM component's usage-insights block out before AOT compilation.

A .cwasm keeps no custom sections, so the enclave cannot read the app's
`privasys:insights` section from what it loads. This step reads it from the
.wasm that is compiled, writes its raw bytes beside the .cwasm, and prints the
digest the enclave attests (OID 1.3.6.1.4.1.65230.4.4) and the owner's version
approval names:

  - with a section (non-empty raw payload B, never re-serialised):
    SHA-256("privasys-insights-block/v1\n" || B), the \n being one 0x0A byte;
  - without one, or with an empty one: SHA-256("privasys-insights-off/v1").

Only the component's own top-level sections are read (a core module nested in
the component is a section's payload, not walked). A component with more than
one such section is refused, so what is attested is what runs. The JSON inside
is checked by the enclave at load, not here.

Usage: extract-insights.py <app.wasm> <out-dir>
  writes <out-dir>/insights.bin (only when there is a block) and prints
  INSIGHTS_DIGEST=<hex> and INSIGHTS_SIZE=<bytes> on stdout.
"""

import hashlib
import os
import sys

SECTION_NAME = "privasys:insights"
OFF_MARKER = b"privasys-insights-off/v1"
BLOCK_DOMAIN = b"privasys-insights-block/v1\n"
# A block is a short JSON document (section 3 of the usage-insights plan).
MAX_BLOCK = 64 * 1024


class Refused(Exception):
    pass


def _uleb(data, pos):
    result = shift = 0
    while True:
        if pos >= len(data):
            raise Refused("truncated LEB128")
        b = data[pos]
        pos += 1
        result |= (b & 0x7F) << shift
        if not b & 0x80:
            return result, pos
        shift += 7
        if shift > 35:
            raise Refused("LEB128 too long")


def find_blocks(data):
    """Return the payloads of every top-level `privasys:insights` section."""
    if len(data) < 8 or data[:4] != b"\x00asm":
        raise Refused("not a WebAssembly binary")
    pos, found = 8, []
    while pos < len(data):
        section_id = data[pos]
        size, pos = _uleb(data, pos + 1)
        end = pos + size
        if end > len(data):
            raise Refused("a section runs past the end of the file")
        if section_id == 0:
            name_len, name_pos = _uleb(data, pos)
            name_end = name_pos + name_len
            if name_end > end:
                raise Refused("a custom section name runs past its section")
            if data[name_pos:name_end] == SECTION_NAME.encode():
                found.append(data[name_end:end])
        pos = end
    return found


def insights_of(data):
    """Return (payload or None, hex hash) for a component's bytes."""
    blocks = find_blocks(data)
    if len(blocks) > 1:
        raise Refused(f"the component has {len(blocks)} {SECTION_NAME} sections; it may have one")
    block = bytes(blocks[0]) if blocks else b""
    if not block:
        return None, hashlib.sha256(OFF_MARKER).hexdigest()
    if len(block) > MAX_BLOCK:
        raise Refused(f"the {SECTION_NAME} section is {len(block)} bytes; at most {MAX_BLOCK}")
    return block, hashlib.sha256(BLOCK_DOMAIN + block).hexdigest()


def _section(section_id, payload):
    out, n = bytearray(), len(payload)
    while True:
        b = n & 0x7F
        n >>= 7
        out.append(b | (0x80 if n else 0))
        if not n:
            break
    return bytes([section_id]) + bytes(out) + payload


def _custom(name, payload):
    return _section(0, bytes([len(name)]) + name.encode() + payload)


def self_test():
    head = b"\x00asm\x0d\x00\x01\x00"  # component preamble
    block = b'{"vocabulary":1,"routes":["/"]}'
    other = _custom("component-type", b"x" * 200)  # a two-byte LEB128 size
    core = _section(1, b"\x00asm\x01\x00\x00\x00" + _custom(SECTION_NAME, b"nested"))
    assert insights_of(head + core) == (None, hashlib.sha256(OFF_MARKER).hexdigest())
    payload, digest = insights_of(head + other + _custom(SECTION_NAME, block) + core)
    assert payload == block and digest == hashlib.sha256(BLOCK_DOMAIN + block).hexdigest()
    # The vectors agreed with Mini (insights-core).
    assert hashlib.sha256(OFF_MARKER).hexdigest() == "1a617790286a4e4fe113ba862b092fa975e01b818bd6584ee53c227b9cd025bf"
    assert insights_of(head + _custom(SECTION_NAME, b"{}"))[1] == "cc492b71a569952bafff14504f0605860785eb9e47457b3288383cd7146b40d8"
    assert insights_of(head + _custom(SECTION_NAME, b"")) == (None, hashlib.sha256(OFF_MARKER).hexdigest())
    for bad in (
        head + _custom(SECTION_NAME, block) + _custom(SECTION_NAME, block),  # two
        b"\x7fELF" + head[4:],  # not wasm
        head + b"\x00\x10abc",  # truncated
    ):
        try:
            insights_of(bad)
        except Refused:
            continue
        raise AssertionError(f"accepted {bad!r}")
    print("extract-insights: self-test passed")


def main(argv):
    if argv[1:] == ["--self-test"]:
        self_test()
        return 0
    if len(argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    with open(argv[1], "rb") as f:
        data = f.read()
    try:
        block, digest = insights_of(data)
    except Refused as e:
        print(f"::error::usage insights: {e}", file=sys.stderr)
        return 1
    if block is not None:
        with open(os.path.join(argv[2], "insights.bin"), "wb") as f:
            f.write(block)
    print(f"INSIGHTS_DIGEST={digest}")
    print(f"INSIGHTS_SIZE={0 if block is None else len(block)}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
