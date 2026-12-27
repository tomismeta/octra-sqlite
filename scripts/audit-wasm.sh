#!/usr/bin/env bash
set -euo pipefail

WASM="${1:?usage: scripts/audit-wasm.sh circle/wasm/octra_sqlite_circle.wasm}"

if ! command -v wasm-objdump >/dev/null 2>&1; then
  echo "wasm-objdump is required for WASM import/export auditing" >&2
  exit 1
fi

tmp_dir="$(mktemp -d)"
trap 'rm -rf "$tmp_dir"' EXIT

wasm-objdump -x "$WASM" > "$tmp_dir/objdump.txt"

sed -n '/Import\[/,/Function\[/p' "$tmp_dir/objdump.txt" \
  | grep ' <- ' \
  | sed 's/.*<- //' \
  | sort > "$tmp_dir/imports.actual"

cat > "$tmp_dir/imports.expected" <<'EOF'
octra.host_emit_event
octra.host_kv_del
octra.host_kv_get
octra.host_kv_get_len
octra.host_kv_put
octra.host_response_finish
octra.host_response_reset
octra.host_response_write
EOF
sort "$tmp_dir/imports.expected" -o "$tmp_dir/imports.expected"

if ! diff -u "$tmp_dir/imports.expected" "$tmp_dir/imports.actual"; then
  echo "unexpected WASM imports" >&2
  exit 1
fi

sed -n '/Export\[/,/Elem\[/p' "$tmp_dir/objdump.txt" \
  | grep ' -> ' \
  | sed 's/.*-> "//; s/"$//' \
  | sort > "$tmp_dir/exports.actual"

cat > "$tmp_dir/exports.expected" <<'EOF'
memory
octra_alloc
octra_manifest
octra_query
octra_update
EOF
sort "$tmp_dir/exports.expected" -o "$tmp_dir/exports.expected"

if ! diff -u "$tmp_dir/exports.expected" "$tmp_dir/exports.actual"; then
  echo "unexpected WASM exports" >&2
  exit 1
fi

# Enforce upstream Octra circle_wasm_native code_shape.rs limits:
# FUNCTIONS<=10000, GLOBALS<=1000, SEGMENTS<=1000, TYPES<=10000,
# IMPORTS<=256, EXPORTS<=256, ARITY<=32, LOCALS<=4096, tables<=1, memories<=1.
python3 - "$WASM" <<'PY'
import sys

CAPS = {
    "types": 10_000,
    "imports": 256,
    "functions": 10_000,
    "globals": 1_000,
    "tables": 1,
    "memories": 1,
    "exports": 256,
    "elements": 1_000,
    "data_segments": 1_000,
    "arity": 32,
    "locals": 4_096,
}

data = open(sys.argv[1], "rb").read()
if len(data) < 8 or data[:4] != b"\x00asm":
    raise SystemExit("invalid wasm magic")

def read_u32(buf, pos):
    val = 0
    shift = 0
    while True:
        b = buf[pos]
        pos += 1
        val |= (b & 0x7F) << shift
        if (b & 0x80) == 0:
            return val, pos
        shift += 7
        if shift > 35:
            raise SystemExit("leb128 overflow")

def read_s33(buf, pos):
    val = 0
    shift = 0
    while True:
        b = buf[pos]
        pos += 1
        val |= (b & 0x7F) << shift
        shift += 7
        if (b & 0x80) == 0:
            if b & 0x40:
                val |= -(1 << shift)
            return val, pos

def skip_limits(buf, pos):
    flags = buf[pos]
    pos += 1
    _, pos = read_u32(buf, pos)
    if flags & 1:
        _, pos = read_u32(buf, pos)
    return pos

def skip_valtype(buf, pos):
    b = buf[pos]
    pos += 1
    if b in (0x63, 0x64):  # ref / ref null heaptype
        _, pos = read_s33(buf, pos)
    return pos

counts = {
    "types": 0,
    "imports": 0,
    "functions": 0,
    "globals": 0,
    "tables": 0,
    "memories": 0,
    "exports": 0,
    "elements": 0,
    "data_segments": 0,
    "max_arity": 0,
    "max_locals": 0,
}

pos = 8
while pos < len(data):
    sec_id = data[pos]
    pos += 1
    sec_len, pos = read_u32(data, pos)
    sec_end = pos + sec_len
    if sec_id == 1:  # Type
        n, p = read_u32(data, pos)
        counts["types"] = n
        for _ in range(n):
            form = data[p]
            p += 1
            if form != 0x60:
                raise SystemExit(f"unsupported wasm type form {form:#x}")
            np, p = read_u32(data, p)
            if np > counts["max_arity"]:
                counts["max_arity"] = np
            for _ in range(np):
                p = skip_valtype(data, p)
            nr, p = read_u32(data, p)
            if nr > counts["max_arity"]:
                counts["max_arity"] = nr
            for _ in range(nr):
                p = skip_valtype(data, p)
    elif sec_id == 2:  # Import
        n, p = read_u32(data, pos)
        counts["imports"] = n
        for _ in range(n):
            ml, p = read_u32(data, p)
            p += ml
            nl, p = read_u32(data, p)
            p += nl
            kind = data[p]
            p += 1
            if kind == 0x00:
                counts["functions"] += 1
                _, p = read_u32(data, p)
            elif kind == 0x01:
                counts["tables"] += 1
                p = skip_valtype(data, p)
                p = skip_limits(data, p)
            elif kind == 0x02:
                counts["memories"] += 1
                p = skip_limits(data, p)
            elif kind == 0x03:
                counts["globals"] += 1
                p = skip_valtype(data, p)
                p += 1  # mutability
            else:
                raise SystemExit(f"unsupported import kind {kind:#x}")
    elif sec_id == 3:  # Function
        n, _ = read_u32(data, pos)
        counts["functions"] += n
    elif sec_id == 4:  # Table
        n, _ = read_u32(data, pos)
        counts["tables"] += n
    elif sec_id == 5:  # Memory
        n, _ = read_u32(data, pos)
        counts["memories"] += n
    elif sec_id == 6:  # Global
        n, _ = read_u32(data, pos)
        counts["globals"] += n
    elif sec_id == 7:  # Export
        n, _ = read_u32(data, pos)
        counts["exports"] = n
    elif sec_id == 9:  # Element
        n, _ = read_u32(data, pos)
        counts["elements"] = n
    elif sec_id == 10:  # Code
        n, p = read_u32(data, pos)
        for _ in range(n):
            body_len, p = read_u32(data, p)
            body_end = p + body_len
            groups, bp = read_u32(data, p)
            total_locals = 0
            for _ in range(groups):
                c, bp = read_u32(data, bp)
                total_locals += c
                bp = skip_valtype(data, bp)
            if total_locals > counts["max_locals"]:
                counts["max_locals"] = total_locals
            p = body_end
    elif sec_id == 11:  # Data
        n, _ = read_u32(data, pos)
        counts["data_segments"] = max(counts["data_segments"], n)
    elif sec_id == 12:  # DataCount
        n, _ = read_u32(data, pos)
        counts["data_segments"] = max(counts["data_segments"], n)
    pos = sec_end

checks = [
    ("types", counts["types"], CAPS["types"]),
    ("imports", counts["imports"], CAPS["imports"]),
    ("functions", counts["functions"], CAPS["functions"]),
    ("globals", counts["globals"], CAPS["globals"]),
    ("tables", counts["tables"], CAPS["tables"]),
    ("memories", counts["memories"], CAPS["memories"]),
    ("exports", counts["exports"], CAPS["exports"]),
    ("elements", counts["elements"], CAPS["elements"]),
    ("data_segments", counts["data_segments"], CAPS["data_segments"]),
    ("arity", counts["max_arity"], CAPS["arity"]),
    ("locals", counts["max_locals"], CAPS["locals"]),
]
for name, actual, limit in checks:
    if actual > limit:
        raise SystemExit(f"code_shape cap exceeded: {name}={actual} > {limit}")

summary = " ".join(f"{name}={actual}/{limit}" for name, actual, limit in checks)
print(f"code_shape ok ({summary})")
PY

printf 'audit ok %s\n' "$WASM"
