#!/usr/bin/env python3
"""Optional offline fuel audit against a separately built LiteNode native host.

Requires Python 3, Node (Ed25519 fixture signing), a C compiler, and the native
host shared library. Never reads wallets or contacts a network.
"""
import argparse
import base64
import ctypes
import hashlib
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile


def frame(method, params):
    method = method.encode()
    result = b"OCWR1" + struct.pack(">H", len(method)) + method + struct.pack(">H", len(params))
    for param in params:
        param = param.encode()
        result += b"\x04" + struct.pack(">I", len(param)) + param
    return result


def decode_raw_string(result):
    value = base64.b64decode(result["response_b64"])
    assert value[:6] == b"OCWS1\x04" and len(value) == 10 + struct.unpack(">I", value[6:10])[0]
    return value[10:].decode()


def decode(result):
    return json.loads(decode_raw_string(result))


def sign_osw1(db_id, sequence, method, sql):
    encoded_method = method.encode()
    encoded_sql = sql.encode()
    message = (
        b"octra-sqlite.osw1.v1\0"
        + db_id
        + struct.pack(">QH", sequence, len(encoded_method))
        + encoded_method
        + struct.pack(">I", len(encoded_sql))
        + encoded_sql
    )
    # Public, never-funded deterministic test seed; no user key material.
    signer = """const c = require('node:crypto');
const input = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));
const key = c.createPrivateKey({key:Buffer.concat([Buffer.from('302e020100300506032b657004220420','hex'),Buffer.alloc(32,7)]),format:'der',type:'pkcs8'});
const publicKey = c.createPublicKey(key).export({format:'der',type:'spki'}).subarray(-32);
console.log(JSON.stringify({public_key:publicKey.toString('hex'),signature:c.sign(null,Buffer.from(input.message,'base64'),key).toString('hex')}));"""
    return json.loads(
        subprocess.check_output(
            ["node", "-e", signer],
            input=json.dumps({"message": base64.b64encode(message).decode()}).encode(),
        )
    )


def pad_osqlvfs4_to_pages(pairs, target_pages):
    """Expand a committed OSQLVFS4 storage snapshot to `target_pages` pages for scaling benchmarks."""
    kv = {
        base64.b64decode(p["key_b64"]).decode(): base64.b64decode(p["value_b64"])
        for p in pairs
    }
    meta = bytearray(kv["octra.sqlite.vfs.v1.meta"])
    assert meta[:8] == b"OSQLVFS4" and len(meta) == 36
    cur_bytes = struct.unpack(">Q", meta[12:20])[0]
    cur_gen = struct.unpack(">Q", meta[20:28])[0]
    cur_pages = (cur_bytes + 4095) // 4096
    assert target_pages >= cur_pages
    if target_pages == cur_pages:
        return pairs

    manifest_key = f"octra.sqlite.vfs.v1.gen.{cur_gen:016x}.manifest"
    manifest = bytearray(kv[manifest_key])
    assert len(manifest) == cur_pages * 8

    # Update SQLite header database size in pages (offset 28..32 on page 1) to stay SQLite-valid.
    p1_gen = struct.unpack(">Q", manifest[0:8])[0]
    p1_key = f"octra.sqlite.vfs.v1.gen.{p1_gen:016x}.page.00000001"
    p1 = bytearray(kv[p1_key])
    struct.pack_into(">I", p1, 28, target_pages)
    kv[p1_key] = bytes(p1)

    # Append zero-generation sparse page slots for the remaining pages.
    manifest.extend(b"\x00" * ((target_pages - cur_pages) * 8))
    kv[manifest_key] = bytes(manifest)
    struct.pack_into(">Q", meta, 12, target_pages * 4096)
    kv["octra.sqlite.vfs.v1.meta"] = bytes(meta)
    return [
        {
            "key_b64": base64.b64encode(k.encode()).decode(),
            "value_b64": base64.b64encode(v).decode(),
        }
        for k, v in sorted(kv.items())
    ]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--native-library", type=Path, required=True)
    parser.add_argument(
        "--wasm",
        type=Path,
        default=Path(__file__).resolve().parents[1] / "circle/wasm/octra_sqlite_circle.wasm",
    )
    parser.add_argument("--fuel", type=int, default=20_000_000)
    parser.add_argument("--active-update-fuel", type=int, default=154_000_000)
    parser.add_argument("--matrix", action="store_true", help="Run full active_update, backup_chunk, CTE, and page-scaling matrix")
    args = parser.parse_args()
    if sys.flags.optimize:
        parser.error("run without -O: this audit requires assertions")
    if not 1 <= args.fuel <= 20_000_000:
        parser.error("standard-profile fuel must be between 1 and 20,000,000")
    if not 1 <= args.active_update_fuel <= 154_000_000:
        parser.error("active_update fuel must be between 1 and 154,000,000")

    # The standalone host lacks OCaml's HFHE service. Abort if it is ever called:
    # this audit exercises only SQLite's non-HFHE imports, never a fake response.
    with tempfile.TemporaryDirectory(prefix="octra-native-fuel-") as temporary:
        temporary = Path(temporary)
        guard_source = temporary / "guard.c"
        guard_source.write_text(
            "#include <stdint.h>\n#include <stddef.h>\n#include <stdlib.h>\n"
            "int32_t octra_circle_wasm_host_hfhe_call_json(const uint8_t *i, size_t n, uint8_t **o, size_t *ol, uint8_t **e, size_t *el) "
            "{ (void)i; (void)n; (void)o; (void)ol; (void)e; (void)el; abort(); }\n"
        )
        guard_path = temporary / ("guard.dylib" if sys.platform == "darwin" else "guard.so")
        flags = ["-dynamiclib"] if sys.platform == "darwin" else ["-shared", "-fPIC"]
        subprocess.run([os.environ.get("CC", "cc"), *flags, str(guard_source), "-o", str(guard_path)], check=True)
        guard = ctypes.CDLL(str(guard_path), mode=ctypes.RTLD_GLOBAL)
        native = ctypes.CDLL(str(args.native_library.resolve()))
        execute = native.octra_circle_wasm_host_run_json
        execute.argtypes = [
            ctypes.c_char_p,
            ctypes.c_size_t,
            ctypes.POINTER(ctypes.c_void_p),
            ctypes.POINTER(ctypes.c_size_t),
            ctypes.POINTER(ctypes.c_void_p),
            ctypes.POINTER(ctypes.c_size_t),
            ctypes.POINTER(ctypes.c_void_p),
        ]
        execute.restype = ctypes.c_int32
        native.octra_circle_wasm_host_free_bytes.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
        native.octra_circle_wasm_host_free_bytes.restype = None
        native.octra_compute_input_drop.argtypes = [ctypes.c_void_p]
        native.octra_compute_input_drop.restype = None

        original = args.wasm.read_bytes()
        code_b64_len = len(base64.b64encode(original))
        scalar_entry_work = 16 * code_b64_len
        db_id = hashlib.sha256(b"octra-sqlite-native-fuel-fixture-v1").digest()
        sql = (
            "create table compat(id integer primary key, body text default (lower('HELLO')));\n"
            "insert into compat default values;\n"
            "insert into compat(body) values ('héllo ✓');\n"
        )
        signed = sign_osw1(db_id, 1, "exec", sql)
        wasm = original
        for marker, replacement in [
            (b"OSQL_OWNER_PUBKEY_V1_PLACEHOLDER", bytes.fromhex(signed["public_key"])),
            (b"OSQL_DATABASE_ID_V1_PLACEHOLDER0", db_id),
        ]:
            marker = marker.ljust(32, b"\0")
            assert wasm.count(marker) == 1, "personalization marker must be unique"
            wasm = wasm.replace(marker, replacement)

        def invoke(method, params, pairs=None, meter_guest_writes=False, fuel_limit=None):
            is_view = method not in ("exec", "exec_trace", "reset")
            limit = fuel_limit if fuel_limit is not None else (
                args.active_update_fuel if (meter_guest_writes and not is_view) else args.fuel
            )
            payload = dict(
                action="execute",
                execution_profile="standard",
                code_b64=base64.b64encode(wasm).decode(),
                request_b64=base64.b64encode(frame(method, params)).decode(),
                export_name="octra_query" if is_view else "octra_update",
                is_view=is_view,
                storage_pairs=pairs or [],
                hfhe_strict=False,
                fuel_limit=limit,
                meter_guest_writes=meter_guest_writes,
            )
            raw = json.dumps(payload).encode()
            out, error, owner = ctypes.c_void_p(), ctypes.c_void_p(), ctypes.c_void_p()
            out_len, error_len = ctypes.c_size_t(), ctypes.c_size_t()
            rc = execute(
                raw,
                len(raw),
                ctypes.byref(out),
                ctypes.byref(out_len),
                ctypes.byref(error),
                ctypes.byref(error_len),
                ctypes.byref(owner),
            )
            try:
                if rc != 0:
                    raise RuntimeError(ctypes.string_at(error, error_len.value).decode())
                return json.loads(ctypes.string_at(out, out_len.value))
            finally:
                if out.value:
                    native.octra_circle_wasm_host_free_bytes(out, out_len.value)
                if error.value:
                    native.octra_circle_wasm_host_free_bytes(error, error_len.value)
                if owner.value:
                    native.octra_compute_input_drop(owner)

        params = [sql, signed["public_key"], "1", signed["signature"]]
        written_std = invoke("exec", params, meter_guest_writes=False)
        assert written_std["success"], written_std.get("error")
        assert decode(written_std)["ok"] is True
        pairs = written_std["storage_pairs"]

        written_active = invoke("exec", params, meter_guest_writes=True)
        assert written_active["success"], written_active.get("error")
        assert decode(written_active)["ok"] is True

        queried = invoke("query", ["select id, body from compat order by id;"], pairs)
        assert queried["success"], queried.get("error")
        assert decode(queried)["rows"] == [[1, "hello"], [2, "héllo ✓"]]

        queried_typed = invoke("query_typed", ["select id, body from compat order by id;"], pairs)
        assert queried_typed["success"], queried_typed.get("error")
        assert decode_raw_string(queried_typed).startswith("OSR1:")

        bad_params = params.copy()
        bad_signature = bytearray.fromhex(bad_params[3])
        bad_signature[0] ^= 1
        bad_params[3] = bad_signature.hex()
        denied = invoke("exec", bad_params)
        assert decode(denied)["error"] == "auth_bad_signature"
        assert denied["storage_pairs"] == []
        replay = invoke("exec", params, pairs)
        assert decode(replay)["error"] == "auth_replay"
        assert replay["storage_pairs"] == pairs

        report = {
            "wasm_bytes": len(original),
            "code_b64_bytes": code_b64_len,
            "scalar_entry_work": scalar_entry_work,
            "wasm_sha256": hashlib.sha256(original).hexdigest(),
            "native_library_sha256": hashlib.sha256(args.native_library.read_bytes()).hexdigest(),
            "standard_fuel_limit": args.fuel,
            "active_update_fuel_limit": args.active_update_fuel,
            "write_effort_standard": written_std["effort_used"],
            "write_total_consensus_standard": scalar_entry_work + written_std["effort_used"],
            "write_fits_standard_20m": (scalar_entry_work + written_std["effort_used"]) <= 20_000_000,
            "write_effort_active_update": written_active["effort_used"],
            "write_total_consensus_active_update": scalar_entry_work + written_active["effort_used"],
            "query_effort": queried["effort_used"],
            "query_total_consensus": scalar_entry_work + queried["effort_used"],
            "query_typed_effort": queried_typed["effort_used"],
            "query_typed_total_consensus": scalar_entry_work + queried_typed["effort_used"],
            "bad_signature_effort": denied["effort_used"],
            "bad_signature_total_consensus": scalar_entry_work + denied["effort_used"],
            "replay_effort": replay["effort_used"],
            "replay_total_consensus": scalar_entry_work + replay["effort_used"],
            "rows": decode(queried)["rows"],
            "bad_signature": "rejected_without_storage",
            "replay": "rejected_without_changes",
        }
        assert report["write_fits_standard_20m"], (
            f"full consensus write effort {report['write_total_consensus_standard']} exceeds 20M standard cap"
        )
        assert report["query_total_consensus"] <= 20_000_000, (
            f"full consensus query effort {report['query_total_consensus']} exceeds 20M view cap"
        )

        if args.matrix:
            # 1. CTE bomb rejection under standard view fuel (full consensus budget).
            ctes = ["c1(x) as (select 1)"] + [
                f"c{i}(x) as (select a.x + b.x from c{i - 1} a, c{i - 1} b)"
                for i in range(2, 11)
            ]
            cte_sql = f"with {', '.join(ctes)} select x from c10;"
            cte_res = invoke("query", [cte_sql], pairs)
            assert cte_res["success"], cte_res.get("error")
            cte_body = decode(cte_res)
            assert cte_body["ok"] is False and "too many CTEs" in cte_body["detail"]
            report["cte_limit_rejection"] = {
                "effort": cte_res["effort_used"],
                "total_consensus_effort": scalar_entry_work + cte_res["effort_used"],
                "fits_view_20m": (scalar_entry_work + cte_res["effort_used"]) <= 20_000_000,
                "error": cte_body["error"],
                "detail": cte_body["detail"],
            }
            assert report["cte_limit_rejection"]["fits_view_20m"]

            # 2. Multi-statement restore batch write under full 20M consensus budget.
            batch_lines = [
                f"insert into compat(body) values ('batch-row-{i:02d}-" + ("x" * 200) + "');"
                for i in range(1, 21)
            ]
            batch_sql = "\n".join(batch_lines)
            batch_signed = sign_osw1(db_id, 2, "exec", batch_sql)
            batch_params = [batch_sql, batch_signed["public_key"], "2", batch_signed["signature"]]
            batch_std = invoke("exec", batch_params, pairs, meter_guest_writes=False)
            assert batch_std["success"], batch_std.get("error")
            assert decode(batch_std)["ok"] is True
            report["multi_statement_batch_20_rows"] = {
                "sql_bytes": len(batch_sql.encode()),
                "effort": batch_std["effort_used"],
                "total_consensus_effort": scalar_entry_work + batch_std["effort_used"],
                "fits_standard_20m": (scalar_entry_work + batch_std["effort_used"]) <= 20_000_000,
            }
            assert report["multi_statement_batch_20_rows"]["fits_standard_20m"]

            # 3. backup_chunk full-consensus view sweep on a 128-page snapshot.
            pairs_128 = pad_osqlvfs4_to_pages(pairs, 128)
            backup_report = {}
            for chunk_pages in (8, 16, 24, 32):
                bk = invoke("backup_chunk", ["1", "1", str(chunk_pages)], pairs_128)
                assert bk["success"], f"backup_chunk({chunk_pages}) failed host execution: {bk.get('error')}"
                bk_body = decode(bk)
                assert bk_body.get("ok") is True, f"backup_chunk({chunk_pages}) returned error: {bk_body}"
                assert bk_body["chunk_pages"] == chunk_pages
                assert len(base64.b64decode(bk_body["data_b64"])) == chunk_pages * 4096
                tot = scalar_entry_work + bk["effort_used"]
                assert tot <= 20_000_000, (
                    f"backup_chunk({chunk_pages}) exceeded 20M full-consensus view ceiling: {tot}"
                )
                backup_report[f"pages_{chunk_pages}"] = {
                    "effort": bk["effort_used"],
                    "total_consensus_effort": tot,
                    "fits_view_20m": True,
                    "response_bytes": len(base64.b64decode(bk["response_b64"])),
                }
            for over_cap_pages in (48, 64):
                bk = invoke("backup_chunk", ["1", "1", str(over_cap_pages)], pairs_128)
                err = bk.get("error") or decode(bk).get("error")
                assert (not bk["success"]) or decode(bk).get("ok") is False, (
                    f"backup_chunk({over_cap_pages}) unexpectedly succeeded above 32-page cap"
                )
                assert err == "backup_bad_range", (
                    f"backup_chunk({over_cap_pages}) expected backup_bad_range, got {err}"
                )
                backup_report[f"pages_{over_cap_pages}"] = {
                    "rejected": True,
                    "error": err,
                }
            report["backup_chunk"] = backup_report

            # 4. Sparse single-row write scaling under active_update (full consensus budget).
            sparse_sql = "insert into compat(body) values ('sparse-scale-row');"
            sparse_signed = sign_osw1(db_id, 2, "exec", sparse_sql)
            sparse_params = [sparse_sql, sparse_signed["public_key"], "2", sparse_signed["signature"]]
            scaling = {}
            for page_target in (2, 128, 1024, 4096, 8069):
                seeded = pad_osqlvfs4_to_pages(pairs, page_target)
                res_active = invoke("exec", sparse_params, seeded, meter_guest_writes=True)
                assert res_active["success"], f"active_update failed at {page_target} pages: {res_active.get('error')}"
                body = decode(res_active)
                assert body["ok"] is True
                tot = scalar_entry_work + res_active["effort_used"]
                scaling[str(page_target)] = {
                    "active_update_effort": res_active["effort_used"],
                    "total_consensus_effort": tot,
                    "fits_standard_20m": tot <= 20_000_000,
                    "fits_active_update_154m": tot <= 154_000_000,
                    "dirty_pages": body["dirty_pages"],
                    "file_bytes": body["file_bytes"],
                }
            report["sparse_write_scaling"] = scaling

        print(json.dumps(report, indent=2))
        del native, guard


if __name__ == "__main__":
    main()
