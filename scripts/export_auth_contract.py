#!/usr/bin/env python3
"""
从 Python 版导出认证契约（工单 #27）：JWT、bcrypt、TOTP、PassKey、登录限流、MCP 个人密钥与网页凭据细节。

必须用 Python 仓的虚拟环境运行（需要 PyJWT、bcrypt、pyotp、webauthn、cryptography、cbor2），只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_auth_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/auth

所有样例都直接调用 Python 版的实现函数（``app.application.security`` 与 ``app.adapters.web.security``），
配置快照与时钟用猴子补丁固定；密钥、密码、TOTP 共享密钥都是为本契约生成的固定测试值，
与任何真实实例无关。PassKey 样例由脚本内的模拟认证器（cryptography 生成的固定私钥）产生，
再交给 Python 版 ``PassKeyHelper`` 校验并记录结果。
"""

from __future__ import annotations

import argparse
import base64
import datetime
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import types
from pathlib import Path
from typing import Any, Callable

GENERATOR = "scripts/export_auth_contract.py"

# 固定测试密钥：只用于本契约，不是任何实例的真实配置。
SECRET_KEY = "contract-secret-key-for-auth-fixtures-0001"
RESOURCE_SECRET_KEY = "contract-resource-secret-key-for-fixtures-0002"
OTHER_KEY = "contract-wrong-key"
ACCESS_TOKEN_EXPIRE_MINUTES = 11520
RESOURCE_ACCESS_TOKEN_EXPIRE_SECONDS = 1800
# 冻结时钟（2026-12-07 00:00:00 UTC）与“远未来”过期时间，保证 Python 签发的令牌长期可解码。
FROZEN_NOW = 1796601600
FAR_FUTURE_DAYS = 36500


def b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).decode().rstrip("=")


def _jsonable(value: Any) -> Any:
    if isinstance(value, bytes):
        return {"bytes_b64url": b64url(value)}
    if isinstance(value, dict):
        return {str(k): _jsonable(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [_jsonable(v) for v in value]
    return value


class _FrozenDateTime(datetime.datetime):
    """``datetime.now`` 固定在 FROZEN_NOW 的替身。"""

    @classmethod
    def now(cls, tz: Any = None) -> "_FrozenDateTime":  # type: ignore[override]
        base = datetime.datetime.fromtimestamp(FROZEN_NOW, tz=datetime.UTC)
        return base if tz is not None else base.replace(tzinfo=None)  # type: ignore[return-value]


def _frozen_datetime_module() -> types.SimpleNamespace:
    return types.SimpleNamespace(datetime=_FrozenDateTime, UTC=datetime.UTC, timedelta=datetime.timedelta)


# ---------------------------------------------------------------------------
# JWT
# ---------------------------------------------------------------------------


def _decode_inputs(jwt: Any, token_module: Any) -> list[tuple[str, str | None, str]]:
    """Python 签发的长期令牌与各种非法令牌（在冻结时钟下生成，可逐字节复现）。"""
    far = datetime.timedelta(days=FAR_FUTURE_DAYS)

    def mint(purpose: str = "authentication", **kwargs: Any) -> str:
        return token_module.create_access_token(purpose=purpose, expires_delta=far, **kwargs)

    def raw(payload: dict[str, Any], key: str = SECRET_KEY, algorithm: str = "HS256", headers: dict | None = None) -> str:
        return jwt.encode(payload, key, algorithm=algorithm, headers=headers)

    far_exp = FROZEN_NOW + FAR_FUTURE_DAYS * 86400
    base = {"exp": far_exp, "iat": FROZEN_NOW, "sub": "1", "username": "admin", "super_user": True, "level": 2,
            "purpose": "authentication"}

    def tamper(token: str) -> str:
        head, body, sig = token.split(".")
        return ".".join([head, body, ("A" if sig[0] != "A" else "B") + sig[1:]])

    decode_inputs: list[tuple[str, str | None, str]] = [
        ("python_auth", mint(userid=1, username="admin", super_user=True, level=2), "authentication"),
        ("python_auth_unicode", mint(userid=9, username="管理员 ü", super_user=False, level=1), "authentication"),
        ("python_resource", mint("resource", userid=1, username="admin", super_user=True, level=2), "resource"),
        ("python_resource_as_auth", mint("resource", userid=1, username="admin", super_user=True, level=2),
         "authentication"),
        ("python_auth_as_resource", mint(userid=1, username="admin", super_user=True, level=2), "resource"),
        ("python_agent_channel", mint(userid=2, username="bob", super_user=False, level=1, agent_channel="wechat",
                                      agent_channel_user="u-1"), "authentication"),
        ("python_agent_authorization", mint(userid=5, username="member", super_user=False, level=1,
                                            agent_authorization_id="m-1", agent_operation="media.search",
                                            agent_method="GET", agent_path="/api/v1/media/search"),
         "authentication"),
        ("missing_token", None, "authentication"),
        ("empty_token", "", "resource"),
        ("garbage", "not-a-jwt", "authentication"),
        ("two_segments", "a.b", "authentication"),
        ("tampered_signature", tamper(mint(userid=1, username="admin", super_user=True, level=2)), "authentication"),
        ("wrong_key", raw(base, key=OTHER_KEY), "authentication"),
        ("hs512_rejected", raw(base, algorithm="HS512"), "authentication"),
        ("alg_none_rejected", raw(base, key="", algorithm="none"), "authentication"),
        ("expired", raw({**base, "exp": FROZEN_NOW - 10}), "authentication"),
        ("iat_in_future", raw({**base, "iat": far_exp - 1}), "authentication"),
        ("nbf_in_future", raw({**base, "nbf": far_exp - 1}), "authentication"),
        ("exp_string_number", raw({**base, "exp": str(far_exp)}), "authentication"),
        ("exp_not_number", raw({**base, "exp": "soon"}), "authentication"),
        ("exp_float", raw({**base, "exp": far_exp + 0.5}), "authentication"),
        ("no_exp", raw({k: v for k, v in base.items() if k != "exp"}), "authentication"),
        ("sub_int_rejected", raw({**base, "sub": 1}), "authentication"),
        ("sub_non_numeric", raw({**base, "sub": "abc"}), "authentication"),
        ("sub_decimal_string", raw({**base, "sub": "4.0"}), "authentication"),
        ("no_sub", raw({k: v for k, v in base.items() if k != "sub"}), "authentication"),
        ("aud_present", raw({**base, "aud": "x"}), "authentication"),
        ("aud_empty", raw({**base, "aud": ""}), "authentication"),
        ("jti_not_string", raw({**base, "jti": 5}), "authentication"),
        ("purpose_missing", raw({k: v for k, v in base.items() if k != "purpose"}), "authentication"),
        ("level_string", raw({**base, "level": "3"}), "authentication"),
        ("level_float", raw({**base, "level": 2.0}), "authentication"),
        ("level_bad_float", raw({**base, "level": 2.5}), "authentication"),
        ("super_user_string", raw({**base, "super_user": "yes"}), "authentication"),
        ("super_user_bad", raw({**base, "super_user": "maybe"}), "authentication"),
        ("username_int", raw({**base, "username": 5}), "authentication"),
        ("extra_claims_ignored", raw({**base, "foo": "bar"}), "authentication"),
        ("header_without_typ", raw(base, headers={"typ": None}), "authentication"),
        ("header_kid", raw(base, headers={"kid": "k1"}), "authentication"),
        ("payload_array", "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9." + b64url(b"[1]") + ".x", "authentication"),
    ]
    # payload_array 需要合法签名才能走到载荷校验。
    import hmac  # noqa: PLC0415

    head, body, _ = decode_inputs[-1][1].split(".")  # type: ignore[union-attr]
    sig = b64url(hmac.new(SECRET_KEY.encode(), f"{head}.{body}".encode(), hashlib.sha256).digest())
    decode_inputs[-1] = ("payload_array", f"{head}.{body}.{sig}", "authentication")

    return decode_inputs


def export_tokens() -> dict[str, Any]:
    import jwt  # noqa: PLC0415

    from app.application.configuration import TokenRuntimeConfig  # noqa: PLC0415
    from app.application.security import token as token_module  # noqa: PLC0415

    config = TokenRuntimeConfig(
        secret_key=SECRET_KEY,
        resource_secret_key=RESOURCE_SECRET_KEY,
        access_token_expire_minutes=ACCESS_TOKEN_EXPIRE_MINUTES,
        resource_access_token_expire_seconds=RESOURCE_ACCESS_TOKEN_EXPIRE_SECONDS,
    )
    token_module._token_config = lambda: config  # type: ignore[assignment]

    # 冻结时钟下的签发结果：Rust 用同一时刻签发必须逐字节一致；解码样例也在冻结时钟下签发。
    encode_cases: list[dict[str, Any]] = []
    encode_inputs = [
        {"id": "auth_default_expiry", "args": {"userid": 1, "username": "admin", "super_user": True, "level": 2}},
        {"id": "auth_custom_expiry", "args": {"userid": 7, "username": "普通用户", "super_user": False, "level": 1,
                                              "expires_delta_seconds": 3600}},
        {"id": "auth_level_none", "args": {"userid": "3", "username": "u3", "super_user": False, "level": None}},
        {"id": "resource_default_expiry", "args": {"userid": 1, "username": "admin", "super_user": True, "level": 2,
                                                   "purpose": "resource"}},
        {"id": "agent_channel_claims", "args": {"userid": 2, "username": "bob", "super_user": False, "level": 1,
                                                "agent_channel": "telegram", "agent_channel_user": "42"}},
        {"id": "agent_channel_on_resource_ignored", "args": {"userid": 2, "username": "bob", "super_user": False,
                                                             "level": 1, "purpose": "resource",
                                                             "agent_channel": "telegram",
                                                             "agent_channel_user": "42"}},
        {"id": "agent_authorization_claims", "args": {"userid": 5, "username": "member", "super_user": False,
                                                      "level": 1, "agent_authorization_id": "m-1",
                                                      "agent_operation": "media.search", "agent_method": "GET",
                                                      "agent_path": "/api/v1/media/search"}},
        {"id": "agent_authorization_incomplete", "args": {"userid": 5, "username": "member", "level": 1,
                                                          "agent_authorization_id": "m-1"}},
        {"id": "non_positive_expiry", "args": {"userid": 1, "username": "admin", "expires_delta_seconds": 0}},
    ]
    original_datetime = token_module.datetime
    token_module.datetime = _frozen_datetime_module()  # type: ignore[assignment]
    try:
        decode_inputs = _decode_inputs(jwt, token_module)
        for case in encode_inputs:
            args = dict(case["args"])
            seconds = args.pop("expires_delta_seconds", None)
            if seconds is not None:
                args["expires_delta"] = datetime.timedelta(seconds=seconds)
            try:
                encoded = token_module.create_access_token(**args)
                result = {"token": encoded, "claims": jwt.decode(encoded, options={"verify_signature": False})}
            except ValueError as error:
                result = {"error": str(error)}
            encode_cases.append({"id": case["id"], "input": case["args"], "now": FROZEN_NOW, "output": result})
    finally:
        token_module.datetime = original_datetime

    decode_cases = []
    for case_id, token, purpose in decode_inputs:
        try:
            payload = token_module.decode_access_token(token, purpose)
            output: dict[str, Any] = {"payload": payload.model_dump()}
        except token_module.TokenValidationError as error:
            output = {"error": str(error)}
        except ValueError as error:  # pydantic ValidationError
            output = {"error_kind": "validation", "error_type": error.errors()[0]["type"]}  # type: ignore[attr-defined]
        decode_cases.append({"id": case_id, "token": token, "purpose": purpose, "output": output})

    return {
        "keys": {
            "secret_key": SECRET_KEY,
            "resource_secret_key": RESOURCE_SECRET_KEY,
            "access_token_expire_minutes": ACCESS_TOKEN_EXPIRE_MINUTES,
            "resource_access_token_expire_seconds": RESOURCE_ACCESS_TOKEN_EXPIRE_SECONDS,
        },
        "encode": encode_cases,
        "decode": decode_cases,
    }


# ---------------------------------------------------------------------------
# bcrypt
# ---------------------------------------------------------------------------


def export_passwords() -> dict[str, Any]:
    import bcrypt  # noqa: PLC0415

    from app.application.security import token as token_module  # noqa: PLC0415

    long_ascii = "a" * 72
    long_cjk = "密" * 24  # 72 字节
    passwords = {
        "simple": "Passw0rd!",
        "unicode": "pässwörd-密码",
        "nul_inside": "ab\x00cd",
        "exactly_72_bytes": long_ascii,
        "73_bytes": long_ascii + "b",
        "cjk_72_bytes": long_cjk,
        "cjk_75_bytes": long_cjk + "码",
        "empty": "",
    }
    # 盐固定为由用例名派生的值（替换 bcrypt.gensalt），哈希因此可逐字节复现，Rust 用同一盐必须得到同一结果。
    alphabet = "./ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"
    original_gensalt = bcrypt.gensalt
    hashes = []
    for name, password in passwords.items():
        salt22 = "".join(alphabet[b % 64] for b in hashlib.sha256(name.encode()).digest()[:21]) + "e"
        bcrypt.gensalt = lambda rounds=12, prefix=b"2b", _s=salt22: (  # type: ignore[assignment]
            b"$" + prefix + b"$" + str(rounds).zfill(2).encode() + b"$" + _s.encode())
        try:
            hashed = token_module.get_password_hash(password)
            hash_result: dict[str, Any] = {"hash": hashed}
        except token_module.PasswordTooLongError as error:
            hash_result = {"error": str(error)}
        finally:
            bcrypt.gensalt = original_gensalt  # type: ignore[assignment]
        # 低 cost 的固定格式样例，便于 Rust 侧快速校验各种前缀。
        legacy = bcrypt.hashpw(password.encode()[:72], f"$2b$04${salt22}".encode()).decode()
        hashes.append({"id": name, "password": password, "salt": salt22, "get_password_hash": hash_result,
                       "cost4_hash": legacy})

    verify_cases = []
    for entry in hashes:
        stored = entry["get_password_hash"].get("hash") or entry["cost4_hash"]
        candidates = {
            "same": entry["password"],
            "different": entry["password"] + "x" if len(entry["password"].encode()) < 72 else "zz",
            "suffix_after_72": entry["password"] + "suffix",
        }
        for candidate_id, candidate in candidates.items():
            for hash_id, hashed in (("primary", stored), ("cost4", entry["cost4_hash"])):
                verify_cases.append({
                    "id": f"{entry['id']}/{candidate_id}/{hash_id}",
                    "password": candidate,
                    "hash": hashed,
                    "result": token_module.verify_password(candidate, hashed),
                })
    simple_cost4 = hashes[0]["cost4_hash"]
    for prefix in ("2a", "2x", "2y"):
        hashed = f"${prefix}${simple_cost4[4:]}"
        verify_cases.append({"id": f"prefix_{prefix}", "password": passwords["simple"], "hash": hashed,
                             "result": token_module.verify_password(passwords["simple"], hashed)})
    for case_id, hashed in (
        ("garbage_hash", "not-a-hash"),
        ("non_ascii_hash", "$2b$04$ü" + simple_cost4[8:]),
        ("empty_hash", ""),
        ("none_string_hash", "None"),
        ("truncated_hash", simple_cost4[:-5]),
    ):
        verify_cases.append({"id": case_id, "password": passwords["simple"], "hash": hashed,
                             "result": token_module.verify_password(passwords["simple"], hashed)})
    return {"max_bytes": token_module.BCRYPT_PASSWORD_MAX_BYTES, "rounds": token_module.BCRYPT_ROUNDS,
            "hashes": hashes, "verify": verify_cases}


# ---------------------------------------------------------------------------
# TOTP
# ---------------------------------------------------------------------------


def export_otp() -> dict[str, Any]:
    import pyotp  # noqa: PLC0415

    from app.application.security.otp import OtpUtils  # noqa: PLC0415

    secrets_list = ["JBSWY3DPEHPK3PXP", "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ", "gezdgnbvgy3tqojq", "MFRGGZDF"]
    times = [0, 59, 1111111109, 1234567890, 2000000000, FROZEN_NOW, FROZEN_NOW + 29, FROZEN_NOW + 30]
    codes = []
    for secret in secrets_list:
        totp = pyotp.TOTP(secret)
        codes.append({"secret": secret, "codes": [{"time": t, "code": totp.at(t)} for t in times]})

    verify = []
    secret = secrets_list[0]
    current = pyotp.TOTP(secret).at(FROZEN_NOW)
    previous = pyotp.TOTP(secret).at(FROZEN_NOW - 30)
    fullwidth = "".join(chr(ord(c) - ord("0") + 0xFF10) for c in current)
    for case_id, candidate in (
        ("current", current),
        ("previous_window_rejected", previous),
        ("fullwidth_digits_nfkc", fullwidth),
        ("with_space", current + " "),
        ("empty", ""),
        ("five_digits", current[:5]),
    ):
        when = datetime.datetime.fromtimestamp(FROZEN_NOW)
        verify.append({"id": case_id, "secret": secret, "code": candidate, "time": FROZEN_NOW,
                       "result": pyotp.TOTP(secret).verify(candidate, for_time=when)})
    for case_id, bad_secret in (("invalid_base32", "1!@#"), ("empty_secret", "")):
        try:
            result = pyotp.TOTP(bad_secret).verify("123456", for_time=datetime.datetime.fromtimestamp(FROZEN_NOW))
        except Exception as error:  # noqa: BLE001 - OtpUtils.check 吞掉异常返回 False
            result = f"error:{type(error).__name__}"
        verify.append({"id": case_id, "secret": bad_secret, "code": "123456", "time": FROZEN_NOW, "result": result})
    for case in verify:
        # OtpUtils.check 对异常一律返回 False。
        case["check_result"] = case["result"] if isinstance(case["result"], bool) else False

    uris = []
    original_random = pyotp.random_base32
    pyotp.random_base32 = lambda: "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP"  # type: ignore[assignment]
    try:
        for username in ("admin", "ad min", "用户/名", "a&b=c?d#e", "x:y", "%41"):
            secret_value, uri = OtpUtils.generate_secret_key(username)
            uris.append({"username": username, "secret": secret_value, "uri": uri,
                         "get_secret": OtpUtils.get_secret(uri)})
    finally:
        pyotp.random_base32 = original_random  # type: ignore[assignment]

    parse_cases = []
    for case_id, uri in (
        ("generated", uris[0]["uri"]),
        ("plain", "otpauth://totp/Label?secret=JBSWY3DPEHPK3PXP"),
        ("issuer_mismatch", "otpauth://totp/A:B?secret=JBSWY3DPEHPK3PXP&issuer=C"),
        ("issuer_match", "otpauth://totp/A:B?secret=JBSWY3DPEHPK3PXP&issuer=A"),
        ("hotp", "otpauth://hotp/Label?secret=JBSWY3DPEHPK3PXP&counter=3"),
        ("unknown_type", "otpauth://xotp/Label?secret=JBSWY3DPEHPK3PXP"),
        ("wrong_scheme", "http://totp/Label?secret=JBSWY3DPEHPK3PXP"),
        ("no_secret", "otpauth://totp/Label?issuer=A"),
        ("empty_secret", "otpauth://totp/Label?secret="),
        ("unknown_param", "otpauth://totp/Label?secret=JBSWY3DPEHPK3PXP&foo=1"),
        ("image_param_ignored", "otpauth://totp/Label?secret=JBSWY3DPEHPK3PXP&image=x"),
        ("digits_bad", "otpauth://totp/Label?secret=JBSWY3DPEHPK3PXP&digits=5"),
        ("digits_ok", "otpauth://totp/Label?secret=JBSWY3DPEHPK3PXP&digits=8"),
        ("digits_not_int", "otpauth://totp/Label?secret=JBSWY3DPEHPK3PXP&digits=x"),
        ("algorithm_bad", "otpauth://totp/Label?secret=JBSWY3DPEHPK3PXP&algorithm=MD5"),
        ("algorithm_sha256", "otpauth://totp/Label?secret=JBSWY3DPEHPK3PXP&algorithm=SHA256"),
        ("period", "otpauth://totp/Label?secret=JBSWY3DPEHPK3PXP&period=60"),
        ("steam_encoder", "otpauth://totp/Label?secret=JBSWY3DPEHPK3PXP&encoder=steam&digits=5"),
        ("percent_encoded", "otpauth%3A%2F%2Ftotp%2FLabel%3Fsecret%3DJBSWY3DPEHPK3PXP"),
        ("plus_in_secret", "otpauth://totp/Label?secret=JBSW+Y3DP"),
        ("secret_repeated", "otpauth://totp/Label?secret=AAAA&secret=JBSWY3DPEHPK3PXP"),
        ("not_a_uri", "garbage"),
    ):
        try:
            parsed = pyotp.parse_uri(uri)
            output: dict[str, Any] = {"secret": parsed.secret}
        except Exception as error:  # noqa: BLE001
            output = {"error": type(error).__name__}
        parse_cases.append({"id": case_id, "uri": uri, "output": output, "get_secret": OtpUtils.get_secret(uri)})
    return {"codes": codes, "verify": verify, "provisioning": uris, "parse_uri": parse_cases}


# ---------------------------------------------------------------------------
# PassKey（模拟认证器）
# ---------------------------------------------------------------------------


def _deterministic_prime(seed: bytes, bits: int) -> int:
    """由种子确定性地找出一个大素数（Miller-Rabin，固定底数），使 RSA 样例可逐字节复现。"""
    counter = 0
    while True:
        material = b"".join(hashlib.sha512(seed + counter.to_bytes(4, "big") + bytes([i])).digest()
                            for i in range(bits // 512 + 1))
        candidate = int.from_bytes(material, "big") >> (len(material) * 8 - bits)
        candidate |= (1 << (bits - 1)) | (1 << (bits - 2)) | 1
        counter += 1
        if all(candidate % p for p in (3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37)) and _is_probable_prime(candidate):
            return candidate


def _is_probable_prime(n: int) -> bool:
    d, r = n - 1, 0
    while d % 2 == 0:
        d //= 2
        r += 1
    for a in (2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53):
        x = pow(a, d, n)
        if x in (1, n - 1):
            continue
        for _ in range(r - 1):
            x = pow(x, 2, n)
            if x == n - 1:
                break
        else:
            return False
    return True


def _deterministic_rsa_key(seed: int) -> Any:
    from cryptography.hazmat.primitives.asymmetric import rsa  # noqa: PLC0415

    e = 65537
    p = _deterministic_prime(f"rsa-p-{seed}".encode(), 1024)
    q = _deterministic_prime(f"rsa-q-{seed}".encode(), 1024)
    d = pow(e, -1, (p - 1) * (q - 1))
    public = rsa.RSAPublicNumbers(e, p * q)
    return rsa.RSAPrivateNumbers(p, q, d, rsa.rsa_crt_dmp1(d, p), rsa.rsa_crt_dmq1(d, q),
                                 rsa.rsa_crt_iqmp(p, q), public).private_key()


class _Authenticator:
    """固定私钥的模拟 WebAuthn 认证器。"""

    def __init__(self, kind: str, seed: int) -> None:
        from cryptography.hazmat.primitives.asymmetric import ec, ed25519  # noqa: PLC0415

        self.kind = kind
        self.credential_id = hashlib.sha256(f"cred-{kind}-{seed}".encode()).digest()[:20]
        self.aaguid = hashlib.md5(f"aaguid-{kind}".encode()).digest()  # noqa: S324 - 仅生成固定样例
        if kind == "es256":
            self.key = ec.derive_private_key(int.from_bytes(hashlib.sha256(f"k{seed}".encode()).digest(), "big")
                                             % (2**255), ec.SECP256R1())
        elif kind == "es384":
            self.key = ec.derive_private_key(int.from_bytes(hashlib.sha384(f"k{seed}".encode()).digest(), "big")
                                             % (2**383), ec.SECP384R1())
        elif kind == "eddsa":
            self.key = ed25519.Ed25519PrivateKey.from_private_bytes(hashlib.sha256(f"e{seed}".encode()).digest())
        else:
            self.key = _deterministic_rsa_key(seed)

    def cose_key(self) -> bytes:
        import cbor2  # noqa: PLC0415

        if self.kind in ("es256", "es384"):
            numbers = self.key.public_key().public_numbers()
            size = 32 if self.kind == "es256" else 48
            return cbor2.dumps({1: 2, 3: -7 if self.kind == "es256" else -35, -1: 1 if self.kind == "es256" else 2,
                                -2: numbers.x.to_bytes(size, "big"), -3: numbers.y.to_bytes(size, "big")})
        if self.kind == "eddsa":
            from cryptography.hazmat.primitives import serialization  # noqa: PLC0415

            raw_key = self.key.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
            return cbor2.dumps({1: 1, 3: -8, -1: 6, -2: raw_key})
        numbers = self.key.public_key().public_numbers()
        return cbor2.dumps({1: 3, 3: -257, -1: numbers.n.to_bytes(256, "big"), -2: numbers.e.to_bytes(3, "big")})

    def sign(self, data: bytes) -> bytes:
        from cryptography.hazmat.primitives import hashes  # noqa: PLC0415
        from cryptography.hazmat.primitives.asymmetric import ec, padding  # noqa: PLC0415

        if self.kind == "es256":
            return self.key.sign(data, ec.ECDSA(hashes.SHA256(), deterministic_signing=True))
        if self.kind == "es384":
            return self.key.sign(data, ec.ECDSA(hashes.SHA384(), deterministic_signing=True))
        if self.kind == "eddsa":
            return self.key.sign(data)
        return self.key.sign(data, padding.PKCS1v15(), hashes.SHA256())


def _self_signed_cert(key: Any) -> bytes:
    from cryptography import x509  # noqa: PLC0415
    from cryptography.hazmat.primitives import hashes, serialization  # noqa: PLC0415
    from cryptography.x509.oid import NameOID  # noqa: PLC0415

    name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "MoviePilot contract attestation")])
    cert = (
        x509.CertificateBuilder()
        .subject_name(name)
        .issuer_name(name)
        .public_key(key.public_key())
        .serial_number(1)
        .not_valid_before(datetime.datetime(2020, 1, 1))
        .not_valid_after(datetime.datetime(2120, 1, 1))
        .sign(key, hashes.SHA256(), ecdsa_deterministic=True)
    )
    return cert.public_bytes(serialization.Encoding.DER)


def export_passkey() -> dict[str, Any]:
    import cbor2  # noqa: PLC0415
    from cryptography.hazmat.primitives import hashes  # noqa: PLC0415
    from cryptography.hazmat.primitives.asymmetric import ec  # noqa: PLC0415
    from webauthn import generate_authentication_options, generate_registration_options, options_to_json  # noqa: PLC0415
    from webauthn.helpers.cose import COSEAlgorithmIdentifier  # noqa: PLC0415
    from webauthn.helpers.structs import (  # noqa: PLC0415
        AuthenticatorSelectionCriteria,
        ResidentKeyRequirement,
        UserVerificationRequirement,
    )

    from app.application.security import passkey as passkey_module  # noqa: PLC0415
    from app.application.security.passkey import PassKeyHelper  # noqa: PLC0415

    def use_config(app_domain: str | None, nginx_port: int = 3000, require_uv: bool = True) -> None:
        config = types.SimpleNamespace(app_domain=app_domain, nginx_port=nginx_port, passkey_require_uv=require_uv)
        passkey_module.get_api_runtime_config_snapshot = lambda: config  # type: ignore[assignment]

    # rp_id / origin 推导
    rp_cases = []
    for domain, port in ((None, 3000), (None, 8080), ("", 3000), ("https://mp.example.com", 3000),
                         ("mp.example.com", 3000), ("http://mp.example.com:3000/", 3000),
                         ("https://mp.example.com/", 3000), ("  mp.example.com  ", 3000),
                         ("https://[::1]:8443", 3000), ("http://user@host.example:99", 3000)):
        use_config(domain, port)
        rp_cases.append({"app_domain": domain, "nginx_port": port, "rp_id": PassKeyHelper.get_rp_id(),
                         "origin": PassKeyHelper.get_origin()})

    # 选项：固定挑战值后与 Python 版逐字节对比
    fixed_challenge = hashlib.sha512(b"contract-challenge").digest()
    options_cases = []
    for require_uv in (True, False):
        use_config("https://mp.example.com", require_uv=require_uv)
        uv = PassKeyHelper._get_user_verification_requirement()
        for existing in (None, [{"credential_id": b64url(b"cred-1"), "transports": "internal,hybrid"},
                                {"credential_id": b64url(b"cred-2"), "transports": None},
                                {"credential_id": b64url(b"cred-3"), "transports": "usb,bogus"},
                                {"credential_id": "!!!", "transports": ""}]):
            parsed = PassKeyHelper._parse_credential_list(existing) if existing else None
            registration = generate_registration_options(
                rp_id=PassKeyHelper.get_rp_id(), rp_name=PassKeyHelper.get_rp_name(), user_id=b"12",
                user_name="admin", user_display_name="管理员", exclude_credentials=parsed,
                authenticator_selection=AuthenticatorSelectionCriteria(
                    authenticator_attachment=None, resident_key=ResidentKeyRequirement.REQUIRED,
                    user_verification=uv),
                supported_pub_key_algs=[COSEAlgorithmIdentifier.ECDSA_SHA_256,
                                        COSEAlgorithmIdentifier.RSASSA_PKCS1_v1_5_SHA_256],
                challenge=fixed_challenge,
            )
            authentication = generate_authentication_options(
                rp_id=PassKeyHelper.get_rp_id(), allow_credentials=parsed, user_verification=uv,
                challenge=fixed_challenge)
            options_cases.append({
                "require_uv": require_uv, "existing_credentials": existing, "user_id": 12, "username": "admin",
                "display_name": "管理员", "challenge": b64url(fixed_challenge),
                "registration_options": json.loads(options_to_json(registration)),
                "authentication_options": json.loads(options_to_json(authentication)),
            })

    rp_id = "mp.example.com"
    origin = "https://mp.example.com"
    rp_hash = hashlib.sha256(rp_id.encode()).digest()
    challenge = hashlib.sha256(b"registration-challenge").digest() * 2
    challenge_b64 = b64url(challenge)

    def client_data(kind: str, chal: str = challenge_b64, org: str = origin, extra: dict | None = None) -> bytes:
        return json.dumps({"type": kind, "challenge": chal, "origin": org, "crossOrigin": False, **(extra or {})},
                          separators=(",", ":")).encode()

    authenticators = {kind: _Authenticator(kind, i) for i, kind in enumerate(("es256", "rs256", "eddsa", "es384"))}

    def reg_auth_data(auth: _Authenticator, flags: int = 0x45, rp: bytes = rp_hash, count: int = 0,
                      aaguid: bytes | None = None, cose_key: bytes | None = None) -> bytes:
        return (rp + bytes([flags]) + count.to_bytes(4, "big") + (auth.aaguid if aaguid is None else aaguid)
                + len(auth.credential_id).to_bytes(2, "big") + auth.credential_id
                + (auth.cose_key() if cose_key is None else cose_key))

    def registration_credential(auth: _Authenticator, auth_data: bytes, cdata: bytes, fmt: str = "none",
                                att_stmt: dict | None = None, cred_id: str | None = None) -> dict:
        attestation = cbor2.dumps({"fmt": fmt, "attStmt": att_stmt or {}, "authData": auth_data})
        return {
            "id": cred_id or b64url(auth.credential_id),
            "rawId": b64url(auth.credential_id),
            "type": "public-key",
            "response": {"clientDataJSON": b64url(cdata), "attestationObject": b64url(attestation),
                         "transports": ["internal", "hybrid"]},
            "authenticatorAttachment": "platform",
            "clientExtensionResults": {},
        }

    es = authenticators["es256"]
    att_key = ec.derive_private_key(123456789, ec.SECP256R1())
    att_cert = _self_signed_cert(att_key)
    create = client_data("webauthn.create")
    es_auth_data = reg_auth_data(es)

    def packed_self(auth: _Authenticator, data: bytes, cdata: bytes, alg: int = -7) -> dict:
        return {"alg": alg, "sig": auth.sign(data + hashlib.sha256(cdata).digest())}

    def packed_x5c(data: bytes, cdata: bytes) -> dict:
        return {"alg": -7, "sig": att_key.sign(data + hashlib.sha256(cdata).digest(), ec.ECDSA(hashes.SHA256(), deterministic_signing=True)),
                "x5c": [att_cert]}

    def u2f(auth: _Authenticator, data: bytes, cdata: bytes) -> dict:
        numbers = auth.key.public_key().public_numbers()
        point = b"\x04" + numbers.x.to_bytes(32, "big") + numbers.y.to_bytes(32, "big")
        signed = b"\x00" + rp_hash + hashlib.sha256(cdata).digest() + auth.credential_id + point
        return {"sig": att_key.sign(signed, ec.ECDSA(hashes.SHA256(), deterministic_signing=True)), "x5c": [att_cert]}

    u2f_auth_data = reg_auth_data(es, aaguid=bytes(16))
    registration_inputs: list[tuple[str, dict, bool]] = []
    for kind, auth in authenticators.items():
        data = reg_auth_data(auth)
        registration_inputs.append((f"none_{kind}", registration_credential(auth, data, create), True))
    registration_inputs += [
        ("packed_self_es256", registration_credential(es, es_auth_data, create, "packed",
                                                      packed_self(es, es_auth_data, create)), True),
        ("packed_self_rs256", registration_credential(
            authenticators["rs256"], reg_auth_data(authenticators["rs256"]), create, "packed",
            packed_self(authenticators["rs256"], reg_auth_data(authenticators["rs256"]), create, -257)), True),
        ("packed_self_alg_mismatch", registration_credential(es, es_auth_data, create, "packed",
                                                             packed_self(es, es_auth_data, create, -257)), True),
        ("packed_self_bad_sig", registration_credential(es, es_auth_data, create, "packed",
                                                        {"alg": -7, "sig": b"\x30\x00"}), True),
        ("packed_x5c", registration_credential(es, es_auth_data, create, "packed",
                                               packed_x5c(es_auth_data, create)), True),
        ("fido_u2f", registration_credential(es, u2f_auth_data, create, "fido-u2f", u2f(es, u2f_auth_data, create)),
         True),
        ("fido_u2f_nonzero_aaguid", registration_credential(es, es_auth_data, create, "fido-u2f",
                                                            u2f(es, es_auth_data, create)), True),
        ("fido_u2f_bad_sig", registration_credential(es, u2f_auth_data, create, "fido-u2f",
                                                     {**u2f(es, u2f_auth_data, create), "sig": b"\x30\x00"}), True),
        ("packed_x5c_bad_sig", registration_credential(es, es_auth_data, create, "packed",
                                                       {**packed_x5c(es_auth_data, create), "sig": b"\x30\x00"}),
         True),
        ("packed_missing_alg", registration_credential(es, es_auth_data, create, "packed",
                                                       {"sig": packed_self(es, es_auth_data, create)["sig"]}), True),
        ("none_with_statement", registration_credential(es, es_auth_data, create, "none", {"alg": -7}), True),
        ("unsupported_format", registration_credential(es, es_auth_data, create, "tpm", {}), True),
        ("wrong_origin", registration_credential(es, es_auth_data, client_data("webauthn.create",
                                                                              org="https://evil.example")), True),
        ("wrong_challenge", registration_credential(es, es_auth_data, client_data("webauthn.create",
                                                                                 chal=b64url(b"x" * 32))), True),
        ("wrong_type", registration_credential(es, es_auth_data, client_data("webauthn.get")), True),
        ("wrong_rp", registration_credential(es, reg_auth_data(es, rp=hashlib.sha256(b"other").digest()), create),
         True),
        ("no_user_presence", registration_credential(es, reg_auth_data(es, flags=0x44), create), True),
        ("no_uv_required", registration_credential(es, reg_auth_data(es, flags=0x41), create), True),
        ("no_uv_not_required", registration_credential(es, reg_auth_data(es, flags=0x41), create), False),
        ("no_attested_data", registration_credential(es, rp_hash + bytes([0x05]) + b"\x00\x00\x00\x00", create),
         True),
        ("id_mismatch", registration_credential(es, es_auth_data, create, cred_id="AAAA"), True),
        ("token_binding_present", registration_credential(es, es_auth_data, client_data(
            "webauthn.create", extra={"tokenBinding": {"status": "present", "id": "x"}})), True),
        ("token_binding_bad_status", registration_credential(es, es_auth_data, client_data(
            "webauthn.create", extra={"tokenBinding": {"status": "bogus"}})), True),
        ("leftover_bytes", registration_credential(es, es_auth_data + b"\x00", create), True),
        ("with_sign_count", registration_credential(es, reg_auth_data(es, count=7), create), True),
    ]
    # EdDSA 认证器把 COSE map 写成 3 项的已知缺陷（Python 版会修正首字节后解析）。
    eddsa = authenticators["eddsa"]
    bad_eddsa = reg_auth_data(eddsa).replace(b"\xa4\x01\x01\x03\x27", b"\xa3\x01\x01\x03\x27")
    registration_inputs.append(("eddsa_bad_map_header", registration_credential(eddsa, bad_eddsa, create), True))
    known_bad = bytes.fromhex("a301634f4b500327206745643235353139") + b"\x21\x58\x20" + bytes(range(32))
    registration_inputs.append(("eddsa_known_bad_cbor", registration_credential(
        eddsa, reg_auth_data(eddsa, cose_key=known_bad), create), True))
    es512_key = cbor2.loads(es.cose_key())
    es512_key[3] = -36
    registration_inputs.append(("es512_alg_on_p256", registration_credential(
        es, reg_auth_data(es, cose_key=cbor2.dumps(es512_key)), create), True))
    ps_key = cbor2.loads(authenticators["rs256"].cose_key())
    ps_key[3] = -37
    registration_inputs.append(("ps256_alg", registration_credential(
        authenticators["rs256"], reg_auth_data(authenticators["rs256"], cose_key=cbor2.dumps(ps_key)), create), True))
    rs1_key = cbor2.loads(authenticators["rs256"].cose_key())
    rs1_key[3] = -65535
    registration_inputs.append(("rs1_alg_unsupported", registration_credential(
        authenticators["rs256"], reg_auth_data(authenticators["rs256"], cose_key=cbor2.dumps(rs1_key)), create),
        True))

    use_config(origin)
    registration_cases = []
    for case_id, credential, require_uv in registration_inputs:
        use_config(origin, require_uv=require_uv)
        try:
            cred_id, public_key, sign_count, aaguid = PassKeyHelper.verify_registration_response(
                credential=credential, expected_challenge=challenge_b64)
            output: dict[str, Any] = {"credential_id": cred_id, "public_key": public_key,
                                      "sign_count": sign_count, "aaguid": aaguid}
        except passkey_module.PassKeyRegistrationOriginMismatchError:
            output = {"error": "origin_mismatch"}
        except passkey_module.PassKeyRegistrationVerificationError:
            output = {"error": "verification"}
        except Exception as error:  # noqa: BLE001
            output = {"error": f"other:{type(error).__name__}"}
        registration_cases.append({"id": case_id, "require_uv": require_uv, "credential": credential,
                                   "expected_challenge": challenge_b64, "output": output})

    # 认证断言
    auth_challenge = b64url(hashlib.sha256(b"authentication-challenge").digest())
    get = client_data("webauthn.get", chal=auth_challenge)
    stored = {kind: b64url(auth.cose_key()) for kind, auth in authenticators.items()}

    def assertion(auth: _Authenticator, count: int, flags: int = 0x05, cdata: bytes = get,
                  rp: bytes = rp_hash, sig: bytes | None = None, user_handle: str | None = "MTI") -> dict:
        data = rp + bytes([flags]) + count.to_bytes(4, "big")
        signature = sig if sig is not None else auth.sign(data + hashlib.sha256(cdata).digest())
        response: dict[str, Any] = {"clientDataJSON": b64url(cdata), "authenticatorData": b64url(data),
                                    "signature": b64url(signature)}
        if user_handle is not None:
            response["userHandle"] = user_handle
        return {"id": b64url(auth.credential_id), "rawId": b64url(auth.credential_id), "type": "public-key",
                "response": response, "authenticatorAttachment": "platform", "clientExtensionResults": {}}

    auth_inputs: list[tuple[str, dict, str, int, bool]] = []
    for kind, auth in authenticators.items():
        auth_inputs.append((f"ok_{kind}", assertion(auth, 5), stored[kind], 4, True))
    auth_inputs += [
        ("ok_zero_counts", assertion(es, 0), stored["es256"], 0, True),
        ("counter_not_increased", assertion(es, 4), stored["es256"], 4, True),
        ("counter_zero_after_positive", assertion(es, 0), stored["es256"], 3, True),
        ("bad_signature", assertion(es, 5, sig=b"\x30\x06\x02\x01\x01\x02\x01\x01"), stored["es256"], 0, True),
        ("wrong_key", assertion(es, 5), stored["eddsa"], 0, True),
        ("wrong_origin", assertion(es, 5, cdata=client_data("webauthn.get", chal=auth_challenge,
                                                            org="https://evil.example")), stored["es256"], 0, True),
        ("wrong_challenge", assertion(es, 5, cdata=client_data("webauthn.get", chal=challenge_b64)),
         stored["es256"], 0, True),
        ("wrong_type", assertion(es, 5, cdata=client_data("webauthn.create", chal=auth_challenge)),
         stored["es256"], 0, True),
        ("wrong_rp", assertion(es, 5, rp=hashlib.sha256(b"other").digest()), stored["es256"], 0, True),
        ("no_user_presence", assertion(es, 5, flags=0x04), stored["es256"], 0, True),
        ("no_uv_required", assertion(es, 5, flags=0x01), stored["es256"], 0, True),
        ("no_uv_not_required", assertion(es, 5, flags=0x01), stored["es256"], 0, False),
        ("no_user_handle", assertion(es, 5, user_handle=None), stored["es256"], 0, True),
        ("uncompressed_point_key", assertion(es, 5), b64url(
            b"\x04" + es.key.public_key().public_numbers().x.to_bytes(32, "big")
            + es.key.public_key().public_numbers().y.to_bytes(32, "big")), 0, True),
        ("garbage_public_key", assertion(es, 5), b64url(b"\xff\x00"), 0, True),
    ]
    mismatch = assertion(es, 5)
    mismatch["id"] = "AAAA"
    auth_inputs.append(("id_mismatch", mismatch, stored["es256"], 0, True))
    bad_type = assertion(es, 5)
    bad_type["type"] = "password"
    auth_inputs.append(("credential_type_bad", bad_type, stored["es256"], 0, True))

    authentication_cases = []
    for case_id, credential, public_key, current, require_uv in auth_inputs:
        use_config(origin, require_uv=require_uv)
        success, new_count = PassKeyHelper.verify_authentication_response(
            credential=credential, expected_challenge=auth_challenge, credential_public_key=public_key,
            credential_current_sign_count=current)
        authentication_cases.append({"id": case_id, "require_uv": require_uv, "credential": credential,
                                     "expected_challenge": auth_challenge, "public_key": public_key,
                                     "current_sign_count": current,
                                     "output": {"success": success, "sign_count": new_count}})

    standardize = [{"input": value, "output": PassKeyHelper.standardize_credential_id(value)}
                   for value in ("AAAA", "AAA", "AA", "A", "abc-_", "YWJj==", "YW Jj", "+/+/", "", "!!!!", "Zg")]
    return {
        "rp": rp_cases,
        "options": options_cases,
        "registration": {"rp_id": rp_id, "origin": origin, "cases": registration_cases},
        "authentication": {"rp_id": rp_id, "origin": origin, "cases": authentication_cases},
        "standardize_credential_id": standardize,
    }


# ---------------------------------------------------------------------------
# 登录限流、MCP 个人密钥、网页凭据细节
# ---------------------------------------------------------------------------


def _clocked(sequence: list[tuple[str, float, Any]], factory: Callable[[Callable[[], float]], Any]) -> list[dict]:
    now = [0.0]
    target = factory(lambda: now[0])
    steps = []
    for op, at, arg in sequence:
        now[0] = at
        if op == "fail":
            result: Any = target.record_failure(arg)
        elif op == "retry":
            result = target.retry_after(arg)
        elif op == "success":
            result = target.record_success(arg)
        else:
            result = target.check(arg)
        steps.append({"op": op, "at": at, "key": list(arg) if isinstance(arg, tuple) else arg, "result": result})
    return steps


def export_throttle() -> dict[str, Any]:
    from app.application.security import throttle  # noqa: PLC0415

    key = ("127.0.0.1", "admin")
    other = ("127.0.0.1", "bob")
    sequence: list[tuple[str, float, Any]] = []
    t = 0.0
    for _ in range(4):
        sequence.append(("fail", t, key))
        t += 1
    sequence += [("retry", t, key), ("fail", t, key), ("retry", t, key), ("retry", t + 29.5, key),
                 ("retry", t + 30, key), ("fail", t + 31, key), ("retry", t + 31, key), ("retry", t + 90.2, key)]
    t += 100
    for _ in range(10):
        sequence.append(("fail", t, key))
        t += 0.5
    sequence += [("retry", t, key), ("retry", t, other), ("success", t, key), ("retry", t, key),
                 ("fail", t + 10, other), ("retry", t + 4000, other), ("fail", t + 4000, other)]
    keys = [
        {"client_host": " 10.0.0.1 ", "username": " Admin "},
        {"client_host": None, "username": None},
        {"client_host": "::1", "username": "İSTANBUL"},
        {"client_host": "1.2.3.4", "username": "ẞtraße"},
    ]
    capacity_seq = [("fail", float(i), (f"h{i}", "u")) for i in range(5)] + [("retry", 5.0, ("h0", "u"))]
    return {
        "constants": {"max_failures": throttle.LOGIN_MAX_FAILURES, "base_lock_seconds": throttle.LOGIN_BASE_LOCK_SECONDS,
                      "max_lock_seconds": throttle.LOGIN_MAX_LOCK_SECONDS,
                      "ttl_seconds": throttle.LOGIN_THROTTLE_TTL_SECONDS,
                      "max_items": throttle.LOGIN_THROTTLE_MAX_ITEMS},
        "sequence": _clocked(sequence, lambda clock: throttle.LoginThrottle(clock=clock)),
        "capacity": {"max_items": 3,
                     "sequence": _clocked(capacity_seq, lambda clock: throttle.LoginThrottle(clock=clock, max_items=3))},
        "keys": [{**k, "key": list(throttle.build_login_throttle_key(k["client_host"], k["username"]))} for k in keys],
    }


def export_mcpkey() -> dict[str, Any]:
    from app.api.dependencies import mcpkey as dep  # noqa: PLC0415
    from app.application.security import mcpkey  # noqa: PLC0415

    tokens = [
        "mpm_12345678-1234-1234-1234-123456789abc." + "A" * 43,
        "mpm_12345678-1234-1234-1234-123456789abc." + "A" * 42,
        "mpm_12345678123412341234123456789abc----." + "A" * 43,
        "mpm_1234-5678-1234-1234-1234123456789abc." + "a-_" * 14 + "x",
        "mpm_12345678-1234-1234-1234-123456789ABC." + "A" * 43,
        "mpm_--------------------------------0000." + "A" * 43,
        "mpm_x",
        "API_TOKEN_value",
    ]
    token_cases = []
    for token in tokens:
        match = mcpkey._TOKEN.fullmatch(token)
        key_id: Any = None
        if match:
            try:
                from uuid import UUID  # noqa: PLC0415

                key_id = str(UUID(match[1]))
            except ValueError:
                key_id = "invalid"
        token_cases.append({"token": token, "is_personal": mcpkey.is_personal_mcp_key(token),
                            "format_ok": match is not None, "key_id": key_id,
                            "digest": hashlib.sha256(token.encode()).hexdigest()})
    owners = [{"owner": o, "ok": bool(mcpkey._OWNER.fullmatch(o))}
              for o in ("0123456789abcdef0123456789abcdef", "0123456789ABCDEF0123456789abcdef", "abc", "")]

    permission_inputs = [
        (True, {}, False, None), (True, {}, True, None), (True, {"features": {"x": True}}, False, ["search"]),
        (False, {"search": True, "manage": 1, "subscribe": "yes", "features": {"a": True, "b": 1, 3: False}},
         False, None),
        (False, {"search": True, "manage": True, "features": {"a": False}}, True, None),
        (False, {"search": True, "manage": True}, False, "manage, bogus ,search"),
        (False, None, False, None), (False, {"subscribe": True}, False, ["bogus"]),
    ]
    permissions = []
    for superuser, perms, read_only, scopes in permission_inputs:
        effective_super, effective = mcpkey.effective_mcp_permissions(superuser, perms, read_only=read_only,
                                                                      scopes=scopes)
        permissions.append({"is_superuser": superuser, "permissions": _jsonable(perms), "read_only": read_only,
                            "scopes": scopes, "effective_superuser": effective_super, "effective": effective})

    rate_seq: list[tuple[str, float, Any]] = [("check", i * 0.1, "k1") for i in range(4)]
    rate_seq += [("check", 0.5, "k2"), ("check", 30.0, "k1"), ("check", 60.0, "k1"), ("check", 60.05, "k1"),
                 ("check", 60.3, "k1"), ("check", 61.0, "k1")]

    class _Req:
        def __init__(self, headers: dict[str, str], scheme: str = "http", netloc: str = "mp.local:3001") -> None:
            self.headers = {k.lower(): v for k, v in headers.items()}
            self.url = types.SimpleNamespace(scheme=scheme, netloc=netloc)

    origin_inputs = [
        ({}, None), ({"Origin": "http://mp.local:3001", "Host": "mp.local:3001"}, None),
        ({"Origin": "http://evil.example", "Host": "mp.local:3001"}, None),
        ({"Origin": "http://localhost:5173", "Host": "127.0.0.1:3001"}, None),
        ({"Origin": "http://localhost:5173", "Host": "mp.local:3001"}, None),
        ({"Origin": "https://mp.example.com", "Host": "mp.local:3001"}, "https://mp.example.com"),
        ({"Origin": "https://mp.example.com:443", "Host": "x"}, "mp.example.com"),
        ({"Origin": "https://mp.example.com", "Host": "x"}, "https://mp.example.com/path"),
        ({"Origin": "https://mp.local", "Host": "mp.local", "X-Forwarded-Proto": "https"}, None),
        ({"Origin": "https://a.example", "Host": "b", "X-Forwarded-Host": "a.example, b.example",
          "X-Forwarded-Proto": "https, http"}, None),
        ({"Origin": "null", "Host": "mp.local:3001"}, None),
        ({"Origin": "http://MP.LOCAL:3001/", "Host": "mp.local:3001"}, None),
        ({"Origin": "http://mp.local:3001/x", "Host": "mp.local:3001"}, None),
        ({"Origin": "http://mp.local:99999", "Host": "mp.local:3001"}, None),
        ({"Origin": "ftp://mp.local:3001", "Host": "mp.local:3001"}, None),
        ({"Origin": "http://[::1]:3001", "Host": "[::1]:3001"}, None),
        ({"Origin": "http://mp.local", "Host": ""}, None),
    ]
    origin_cases = []
    original_setting = dep.get_runtime_setting
    try:
        for headers, app_domain in origin_inputs:
            dep.get_runtime_setting = lambda name, _d=app_domain: _d if name == "APP_DOMAIN" else None  # type: ignore
            netloc = "" if headers.get("Host") == "" else "mp.local:3001"
            try:
                dep.validate_mcp_origin(_Req(headers, netloc=netloc))  # type: ignore[arg-type]
                allowed = True
            except Exception:  # noqa: BLE001
                allowed = False
            origin_cases.append({"headers": headers, "app_domain": app_domain, "url_netloc": netloc,
                                 "allowed": allowed})
    finally:
        dep.get_runtime_setting = original_setting

    return {
        "tokens": token_cases,
        "owners": owners,
        "effective_permissions": permissions,
        "rate_limiter": {"max_requests": 3, "window_seconds": 60.0, "sequence": _clocked(
            rate_seq, lambda clock: mcpkey.McpKeyRateLimiter(max_requests=3, window_seconds=60.0, clock=clock))},
        "constants": {"touch_interval": mcpkey.MCP_API_KEY_LAST_USED_TOUCH_INTERVAL,
                      "rate_limit_requests": mcpkey.MCP_API_KEY_RATE_LIMIT_REQUESTS,
                      "rate_limit_window": mcpkey.MCP_API_KEY_RATE_LIMIT_WINDOW_SECONDS,
                      "cache_headers": dep.MCP_KEY_CACHE_HEADERS},
        "origin": origin_cases,
    }


def export_web() -> dict[str, Any]:
    from fastapi.security.utils import get_authorization_scheme_param  # noqa: PLC0415
    from starlette.responses import Response  # noqa: PLC0415

    from app.application.security.user import UserSnapshot  # noqa: PLC0415
    from app.domain.authorization import has_web_permission  # noqa: PLC0415
    from app.schemas.token import Token  # noqa: PLC0415

    cookies = []
    for secure in (False, True):
        response = Response()
        response.set_cookie(key="MoviePilot", value="aaa.bbb.ccc", httponly=True, secure=secure, samesite="lax")
        cookies.append({"secure": secure, "set_cookie": response.headers.getlist("set-cookie")})

    projection_inputs = [
        {}, {"search": True, "subscribe": False}, {"features": {"a": "true", "b": 0}, "admin": 1},
        {"foo": True, "manage": "yes", "search": "off", "subscribe": 1.0},
        {"manage": True, "search": True, "subscribe": True, "admin": False, "features": {}},
    ]
    projections = []
    for perms in projection_inputs:
        token = Token(access_token="t", token_type="bearer", super_user=False, user_id=1, user_name="u",
                      permissions=perms)  # type: ignore[arg-type]
        projections.append({"input": perms, "output": json.loads(token.model_dump_json())["permissions"]})

    snapshot = UserSnapshot.build(user_id=1, name="u", email=None, is_active=True, is_superuser=False, avatar=None,
                                  is_otp=False, permissions={}, settings={})
    del snapshot
    web_perm = []
    for perms, category, feature in (
        ({"search": True}, "search", "search.resource"), ({"search": True, "features": {"search.resource": False}},
                                                          "search", "search.resource"),
        ({"search": 1}, "search", None), ({}, "subscribe", None), ({"manage": True}, "admin", None),
        ({"manage": True, "features": {"manage.downloading": "no"}}, "manage", "manage.downloading"),
    ):
        web_perm.append({"permissions": perms, "category": category, "feature": feature,
                         "result": has_web_permission(False, perms, category, feature)})

    schemes = [{"header": h, "result": list(get_authorization_scheme_param(h))}
               for h in ("Bearer abc", "bearer  abc ", "Basic abc", "Bearer", "Bearer ", "", "Token x y")]
    return {"cookies": cookies, "permission_projection": projections, "has_web_permission": web_perm,
            "authorization_scheme": schemes}


# ---------------------------------------------------------------------------


def _git(python_repo: str, *args: str) -> str:
    return subprocess.run(["git", "-C", python_repo, *args], capture_output=True, text=True, check=True).stdout.strip()


def _meta(python_repo: str, extra: dict[str, Any]) -> dict[str, Any]:
    from importlib import metadata  # noqa: PLC0415

    return {
        "generator": GENERATOR,
        "git": {
            "sha": _git(python_repo, "rev-parse", "HEAD"),
            "dirty": bool(_git(python_repo, "status", "--porcelain")),
        },
        "python": ".".join(map(str, sys.version_info[:3])),
        "packages": {name: metadata.version(name)
                     for name in ("PyJWT", "bcrypt", "pyotp", "webauthn", "cryptography", "cbor2", "pydantic")},
        **extra,
    }


def _write(path: Path, document: dict[str, Any]) -> None:
    path.write_text(json.dumps(document, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir", required=True)
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    output = Path(args.output_dir).resolve()
    output.mkdir(parents=True, exist_ok=True)

    tmp = tempfile.mkdtemp(prefix="mpauth-")
    try:
        # 导入 Python 版模块会读取配置并创建目录：全部指向临时目录，不碰 Python 仓。
        os.mkdir(tmp + "/config")
        os.environ.update({"HOME": tmp, "CONFIG_DIR": tmp + "/config", "MOVIEPILOT_SECRETS_DIR": "false"})
        sys.path.insert(0, python_repo)
        os.chdir(tmp)
        documents = {
            "tokens.json": export_tokens(),
            "passwords.json": export_passwords(),
            "otp.json": export_otp(),
            "passkey.json": export_passkey(),
            "throttle.json": export_throttle(),
            "mcpkey.json": export_mcpkey(),
            "web.json": export_web(),
        }
    finally:
        shutil.rmtree(tmp)
    for name, document in documents.items():
        _write(output / name, {"meta": _meta(python_repo, {}), **_jsonable(document)})
    print(f"认证契约 {len(documents)} 个文件，输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
