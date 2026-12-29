#!/usr/bin/env python3
"""Trusted standalone Ed25519 release-envelope signer for SnailDock (Doc 07 §3.1, Doc 10 S01).

Security properties (S01):
  - Pure Python 3 standard-library implementation (zero third-party packages, zero Cargo/rustc
    invocations, zero candidate binary subprocesses).
  - Reads the Ed25519 PKCS#8 (v1 or v2) private key ONLY during final manifest signing and
    immediately scrubs any `--private-key-env` variable from `os.environ`.
  - Never logs private key bytes, base64 key material, file contents, or secret markers; optional
    `--existence-assertion-out` records ONLY boolean `{"key_present": true}`.
  - Re-verifies the physical `.dmg` size & SHA-256 on disk, strict no-duplicate-key payload JSON,
    `release_context.json` provenance (when provided), and trusted Ed25519 public key match before
    producing `snaildock-release.json`.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import pathlib
import sys
import tempfile
from typing import Any

ENVELOPE_FORMAT_V2 = "snaildock-release-envelope-v2"
RELEASE_SIGNING_DOMAIN_V2 = b"SnailDock.Release.v2\x00"
DEFAULT_RELEASE_KEY_ID = "release-2026"
DEFAULT_RELEASE_ED25519_PUBKEY_HEX = (
    "37b0e0d3ba95979f66883d2881ec0af1aa544cb4942faf744ae52b8f5e5fe197"
)
ED25519_OID_DER = b"\x06\x03\x2b\x65\x70"

# --- Pure RFC 8032 Ed25519 arithmetic ---
_P = 2**255 - 19
_L = 2**252 + 27742317777372353535851937790883648493
_D = (-121665 * pow(121666, _P - 2, _P)) % _P
_I = pow(2, (_P - 1) // 4, _P)


def _xrecover(y: int) -> int:
    xx = (y * y - 1) * pow(_D * y * y + 1, _P - 2, _P) % _P
    x = pow(xx, (_P + 3) // 8, _P)
    if (x * x - xx) % _P != 0:
        x = (x * _I) % _P
    if x % 2 != 0:
        x = _P - x
    return x


_BY = 4 * pow(5, _P - 2, _P) % _P
_BX = _xrecover(_BY)
_B_EXT = (_BX % _P, _BY % _P, 1, (_BX * _BY) % _P)


def _ed_add(
    pt1: tuple[int, int, int, int], pt2: tuple[int, int, int, int]
) -> tuple[int, int, int, int]:
    x1, y1, z1, t1 = pt1
    x2, y2, z2, t2 = pt2
    a = (y1 - x1) * (y2 - x2) % _P
    b = (y1 + x1) * (y2 + x2) % _P
    c = t1 * 2 * _D * t2 % _P
    dd = z1 * 2 * z2 % _P
    e = (b - a) % _P
    f = (dd - c) % _P
    g = (dd + c) % _P
    h = (b + a) % _P
    return (e * f % _P, g * h % _P, f * g % _P, e * h % _P)


def _ed_scalarmult(
    pt: tuple[int, int, int, int], scalar: int
) -> tuple[int, int, int, int]:
    res = (0, 1, 1, 0)
    cur = pt
    e = scalar
    while e > 0:
        if e & 1:
            res = _ed_add(res, cur)
        cur = _ed_add(cur, cur)
        e >>= 1
    return res


def _encode_point(pt: tuple[int, int, int, int]) -> bytes:
    x, y, z, _ = pt
    zi = pow(z, _P - 2, _P)
    xp = (x * zi) % _P
    yp = (y * zi) % _P
    raw = bytearray(yp.to_bytes(32, "little"))
    if xp & 1:
        raw[31] |= 0x80
    return bytes(raw)


def ed25519_sign_detached(seed32: bytes, msg: bytes) -> tuple[bytes, bytes]:
    if len(seed32) != 32:
        raise ValueError("Ed25519 seed must be exactly 32 bytes")
    digest = bytearray(hashlib.sha512(seed32).digest())
    digest[0] &= 248
    digest[31] &= 63
    digest[31] |= 64
    a = int.from_bytes(digest[:32], "little")
    prefix = bytes(digest[32:64])
    pub32 = _encode_point(_ed_scalarmult(_B_EXT, a))
    r = int.from_bytes(hashlib.sha512(prefix + msg).digest(), "little") % _L
    r_enc = _encode_point(_ed_scalarmult(_B_EXT, r))
    k = int.from_bytes(hashlib.sha512(r_enc + pub32 + msg).digest(), "little") % _L
    s = (r + k * a) % _L
    return r_enc + s.to_bytes(32, "little"), pub32


def _read_der_element(buf: bytes, offset: int) -> tuple[int, bytes, int]:
    if offset >= len(buf):
        raise ValueError("unexpected EOF in ASN.1 DER")
    tag = buf[offset]
    offset += 1
    if offset >= len(buf):
        raise ValueError("truncated ASN.1 DER length")
    first = buf[offset]
    offset += 1
    if first < 0x80:
        length = first
    elif first == 0x80:
        raise ValueError("indefinite ASN.1 length forbidden in DER")
    else:
        nbytes = first & 0x7F
        if nbytes > 4 or offset + nbytes > len(buf):
            raise ValueError("invalid ASN.1 DER multi-byte length")
        if buf[offset] == 0:
            raise ValueError("non-minimal ASN.1 DER length")
        length = int.from_bytes(buf[offset : offset + nbytes], "big")
        if length < 0x80:
            raise ValueError("non-minimal short ASN.1 DER length")
        offset += nbytes
    end = offset + length
    if end > len(buf):
        raise ValueError("ASN.1 DER element exceeds buffer")
    return tag, buf[offset:end], end


def extract_ed25519_seed_and_optional_pub_from_pkcs8(
    der_bytes: bytes,
) -> tuple[bytes, bytes | None]:
    tag, seq, end = _read_der_element(der_bytes, 0)
    if tag != 0x30 or end != len(der_bytes):
        raise ValueError("invalid PKCS#8 outer SEQUENCE or trailing bytes")
    v_tag, v_body, pos = _read_der_element(seq, 0)
    if v_tag != 0x02 or v_body not in (b"\x00", b"\x01"):
        raise ValueError("unsupported PKCS#8 version INTEGER (expected v1=0 or v2=1)")
    alg_tag, alg_body, pos = _read_der_element(seq, pos)
    if alg_tag != 0x30 or alg_body != ED25519_OID_DER:
        raise ValueError("PKCS#8 AlgorithmIdentifier is not Ed25519 (1.3.101.112)")
    pk_tag, pk_outer, pos = _read_der_element(seq, pos)
    if pk_tag != 0x04:
        raise ValueError("PKCS#8 privateKey field must be OCTET STRING")
    inner_tag, seed32, inner_end = _read_der_element(pk_outer, 0)
    if inner_tag != 0x04 or inner_end != len(pk_outer) or len(seed32) != 32:
        raise ValueError("Ed25519 CurvePrivateKey must be a 32-byte OCTET STRING")

    embedded_pub: bytes | None = None
    while pos < len(seq):
        opt_tag, opt_body, pos = _read_der_element(seq, pos)
        if opt_tag == 0xA0:
            continue
        if opt_tag == 0x81:
            if len(opt_body) != 33 or opt_body[0] != 0x00:
                raise ValueError("invalid PKCS#8 v2 [1] IMPLICIT publicKey BIT STRING")
            embedded_pub = opt_body[1:]
        elif opt_tag == 0xA1:
            bs_tag, bs_body, bs_end = _read_der_element(opt_body, 0)
            if (
                bs_tag != 0x03
                or bs_end != len(opt_body)
                or len(bs_body) != 33
                or bs_body[0] != 0x00
            ):
                raise ValueError("invalid PKCS#8 v2 [1] EXPLICIT publicKey BIT STRING")
            embedded_pub = bs_body[1:]
        else:
            raise ValueError(f"unexpected trailing ASN.1 tag 0x{opt_tag:02x} in PKCS#8")
    return seed32, embedded_pub


def parse_json_strict_no_duplicate_keys(raw: bytes) -> Any:
    def hook(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
        obj: dict[str, Any] = {}
        for k, v in pairs:
            if k in obj:
                raise ValueError(f"duplicate JSON key '{k}'")
            obj[k] = v
        return obj

    return json.loads(raw.decode("utf-8"), object_pairs_hook=hook)


def parse_trusted_pubkey_spec(spec: str) -> dict[str, bytes]:
    mapping: dict[str, bytes] = {}
    for part in spec.split(","):
        item = part.strip()
        if not item:
            continue
        if "=" in item:
            kid, hex_s = [x.strip() for x in item.split("=", 1)]
        else:
            kid, hex_s = DEFAULT_RELEASE_KEY_ID, item
        if not kid or len(hex_s) != 64:
            raise ValueError(f"invalid trusted public key entry for key_id '{kid}'")
        raw = bytes.fromhex(hex_s)
        if len(raw) != 32:
            raise ValueError(f"invalid 32-byte public key hex for key_id '{kid}'")
        mapping.setdefault(kid, raw)
    return mapping


def sha256_file_hex(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def write_atomic_durable(path: pathlib.Path, content: bytes, mode: int = 0o644) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(
        prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent)
    )
    tmp_path = pathlib.Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(content)
            f.flush()
            os.fsync(f.fileno())
        os.chmod(tmp_path, mode)
        os.replace(tmp_path, path)
    finally:
        if tmp_path.exists():
            try:
                tmp_path.unlink()
            except OSError:
                pass


def fail(msg: str) -> "NoReturn":  # type: ignore[name-defined]
    sys.stderr.write(f"Error: {msg}\n")
    raise SystemExit(1)


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Sign a verified SnailDock unsigned ReleasePayload into snaildock-release.json."
    )
    parser.add_argument("--unsigned-payload", required=True, type=pathlib.Path)
    parser.add_argument("--dmg", required=True, type=pathlib.Path)
    parser.add_argument("--out", required=True, type=pathlib.Path)
    parser.add_argument("--key-id", required=True)
    parser.add_argument("--private-key-file", type=pathlib.Path, default=None)
    parser.add_argument("--private-key-env", type=str, default=None)
    parser.add_argument("--release-context", type=pathlib.Path, default=None)
    parser.add_argument("--expected-pubkey-spec", type=str, default=None)
    parser.add_argument("--existence-assertion-out", type=pathlib.Path, default=None)
    args = parser.parse_args()

    if bool(args.private_key_file) == bool(args.private_key_env):
        fail("specify exactly one of --private-key-file or --private-key-env")

    key_source = ""
    pkcs8_bytes = b""
    if args.private_key_file is not None:
        key_source = "file"
        if not args.private_key_file.is_file():
            fail("Ed25519 --private-key-file does not exist or is not a regular file")
        try:
            pkcs8_bytes = args.private_key_file.read_bytes()
        except OSError as exc:
            fail(f"unable to read --private-key-file ({exc.strerror or 'io_error'})")
    else:
        key_source = "env"
        env_name = args.private_key_env or ""
        raw_env_val = os.environ.pop(env_name, None)
        if raw_env_val is None or not raw_env_val.strip():
            fail(f"required signing key environment variable '{env_name}' is missing or empty")
        try:
            pkcs8_bytes = base64.b64decode(raw_env_val.strip(), validate=True)
        except Exception:
            fail(f"invalid base64 PKCS#8 Ed25519 key in environment variable '{env_name}'")
        del raw_env_val

    if args.existence_assertion_out is not None:
        assertion = json.dumps(
            {"key_present": len(pkcs8_bytes) > 0, "source": key_source}, indent=2
        ).encode("utf-8") + b"\n"
        write_atomic_durable(args.existence_assertion_out, assertion, mode=0o600)

    try:
        seed32, embedded_pub = extract_ed25519_seed_and_optional_pub_from_pkcs8(pkcs8_bytes)
    except ValueError as exc:
        fail(f"invalid Ed25519 PKCS#8 private key: {exc}")

    if not args.unsigned_payload.is_file():
        fail(f"unsigned payload file missing: {args.unsigned_payload}")
    raw_payload = args.unsigned_payload.read_bytes()
    try:
        payload = parse_json_strict_no_duplicate_keys(raw_payload)
    except Exception as exc:
        fail(f"invalid unsigned payload JSON: {exc}")

    if not isinstance(payload, dict) or payload.get("schema") != 2:
        fail("unsigned payload schema must equal 2")
    bundle_obj = payload.get("bundle")
    comps = bundle_obj.get("components") if isinstance(bundle_obj, dict) else None
    comp_ids = [c.get("id") for c in comps if isinstance(c, dict)] if isinstance(comps, list) else []
    if len(comp_ids) != 3 or set(comp_ids) != {"app", "muxd", "hook"}:
        fail(
            f"unsigned payload bundle.components must strictly declare [app, muxd, hook], got {comp_ids}"
        )
    if payload.get("key_id") != args.key_id:
        fail(
            f"unsigned payload key_id '{payload.get('key_id')}' != signing --key-id '{args.key_id}'"
        )

    if not args.dmg.is_file() or args.dmg.is_symlink():
        fail("target DMG missing or is a symbolic link")
    actual_dmg_size = args.dmg.stat().st_size
    actual_dmg_sha = sha256_file_hex(args.dmg)
    arch = payload.get("archive") or {}
    if arch.get("asset_name") != args.dmg.name:
        fail(
            f"DMG filename '{args.dmg.name}' != payload archive.asset_name '{arch.get('asset_name')}'"
        )
    if int(arch.get("size", -1)) != actual_dmg_size:
        fail(f"DMG size {actual_dmg_size} != payload archive.size {arch.get('size')}")
    if arch.get("sha256") != actual_dmg_sha:
        fail(f"DMG sha256 {actual_dmg_sha} != payload archive.sha256 {arch.get('sha256')}")

    if args.release_context is not None:
        if not args.release_context.is_file():
            fail(f"release_context file missing: {args.release_context}")
        ctx = parse_json_strict_no_duplicate_keys(args.release_context.read_bytes())
        for field in ("channel", "version", "build", "release_tag", "commit", "bundle_id"):
            if field in ctx and payload.get(field) != ctx[field]:
                fail(
                    f"payload.{field} ('{payload.get(field)}') != release_context.{field} ('{ctx[field]}')"
                )

    signing_input = RELEASE_SIGNING_DOMAIN_V2 + raw_payload
    sig64, derived_pub = ed25519_sign_detached(seed32, signing_input)
    if embedded_pub is not None and embedded_pub != derived_pub:
        fail("PKCS#8 v2 embedded Ed25519 public key does not match private seed")

    pub_spec = args.expected_pubkey_spec
    if not pub_spec and payload.get("channel") == "stable":
        pub_spec = (
            os.environ.get("SNAILDOCK_RELEASE_ED25519_PUBKEY_HEX", "").strip()
            or DEFAULT_RELEASE_ED25519_PUBKEY_HEX
        )
    if pub_spec:
        try:
            trusted_map = parse_trusted_pubkey_spec(pub_spec)
        except ValueError as exc:
            fail(str(exc))
        exp_pub = trusted_map.get(args.key_id)
        if exp_pub is None:
            fail(f"signing key_id '{args.key_id}' not present in expected Ed25519 public key spec")
        if exp_pub != derived_pub:
            fail(
                f"Ed25519 private key public component ({derived_pub.hex()}) does not match pinned public key for '{args.key_id}'"
            )

    envelope = {
        "format": ENVELOPE_FORMAT_V2,
        "payload_b64": base64.b64encode(raw_payload).decode("ascii"),
        "signature": {
            "key_id": args.key_id,
            "algorithm": "ed25519",
            "value_b64": base64.b64encode(sig64).decode("ascii"),
        },
    }
    raw_envelope = (json.dumps(envelope, indent=2) + "\n").encode("utf-8")
    write_atomic_durable(args.out, raw_envelope, mode=0o644)

    release_id = hashlib.sha256(raw_payload).hexdigest()
    summary = {
        "ok": True,
        "format": ENVELOPE_FORMAT_V2,
        "envelope_path": str(args.out),
        "release_id": release_id,
        "version": payload["version"],
        "build": payload["build"],
        "archive_sha256": arch["sha256"],
        "archive_size": arch["size"],
        "tree_sha256": (payload.get("bundle") or {}).get("tree_sha256"),
    }
    print(json.dumps(summary, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
