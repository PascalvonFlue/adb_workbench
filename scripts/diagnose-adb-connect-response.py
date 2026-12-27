#!/usr/bin/env python3
"""One-shot, opt-in ADB host:connect wire diagnostic.

This sends a real connection request only when --confirm-live-connect is given.
It never starts an ADB server, invokes the ADB executable, retries, or prints
server-controlled response text. No values or response bytes are persisted.
"""

from __future__ import annotations

import argparse
import ipaddress
import socket
import sys
import time

MAX_FRAME_LENGTH = 0xFFFF
TIMEOUT_SECONDS = 5.0


class DiagnosticError(Exception):
    def __init__(self, category: str) -> None:
        super().__init__(category)
        self.category = category


def normalize_host(value: str) -> str:
    if not value or len(value.encode("utf-8")) > 253:
        raise DiagnosticError("invalid_endpoint")
    if any(ord(char) <= 0x20 or ord(char) == 0x7F for char in value):
        raise DiagnosticError("invalid_endpoint")
    if any(char in value for char in "/\\@?#%[]") or "://" in value:
        raise DiagnosticError("invalid_endpoint")
    try:
        return str(ipaddress.ip_address(value))
    except ValueError:
        pass
    try:
        value.encode("ascii")
    except UnicodeEncodeError as exc:
        raise DiagnosticError("invalid_endpoint") from exc
    labels = value.split(".")
    if len(labels) == 4 and all(label.isascii() and label.isdigit() for label in labels):
        raise DiagnosticError("invalid_endpoint")
    if any(
        not label
        or len(label) > 63
        or not label[0].isalnum()
        or not label[-1].isalnum()
        or any(not (char.isascii() and (char.isalnum() or char == "-")) for char in label)
        for label in labels
    ):
        raise DiagnosticError("invalid_endpoint")
    return value.lower()


def parse_port(value: str) -> int:
    if not value or not value.isascii() or not value.isdecimal():
        raise DiagnosticError("invalid_endpoint")
    port = int(value)
    if not 1 <= port <= 65535:
        raise DiagnosticError("invalid_endpoint")
    return port


def format_endpoint(host: str, port: int) -> str:
    try:
        is_ipv6 = ipaddress.ip_address(host).version == 6
    except ValueError:
        is_ipv6 = False
    return f"[{host}]:{port}" if is_ipv6 else f"{host}:{port}"


def is_loopback_server(host: str, port: int) -> bool:
    if "%" in host:
        return False
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        if host.lower() != "localhost":
            return False
        try:
            results = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
        except OSError:
            return False
        return bool(results) and all(
            ipaddress.ip_address(result[4][0].split("%", 1)[0]).is_loopback
            for result in results
        )


def encode_frame(payload: bytes) -> bytes:
    if not payload or len(payload) > MAX_FRAME_LENGTH or not payload.isascii():
        raise DiagnosticError("invalid_request")
    return f"{len(payload):04x}".encode("ascii") + payload


def read_exact(stream: socket.socket, count: int, deadline: float) -> bytes:
    chunks = bytearray()
    while len(chunks) < count:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise DiagnosticError("response_timeout")
        stream.settimeout(remaining)
        try:
            chunk = stream.recv(count - len(chunks))
        except TimeoutError as exc:
            raise DiagnosticError("response_timeout") from exc
        except OSError as exc:
            raise DiagnosticError("transport_error") from exc
        if not chunk:
            raise DiagnosticError("truncated_response")
        chunks.extend(chunk)
    return bytes(chunks)


def read_frame(stream: socket.socket, deadline: float) -> bytes:
    header = read_exact(stream, 4, deadline)
    if any(byte not in b"0123456789abcdefABCDEF" for byte in header):
        raise DiagnosticError("malformed_frame")
    length = int(header.decode("ascii"), 16)
    if length > MAX_FRAME_LENGTH:
        raise DiagnosticError("malformed_frame")
    return read_exact(stream, length, deadline)


def matches_known_failure(target: str, host: str, port: int, text: str) -> bool:
    direct = (
        f"unable to connect to {target}",
        f"failed to authenticate to {target}",
        f"failed to connect to {target}",
    )
    if any(text == prefix or text.startswith(prefix + ": ") for prefix in direct):
        return True
    unbracketed = f"{host}:{port}"
    return text.startswith(
        f"failed to connect to '{unbracketed}': "
    ) or text.startswith(f"failed to resolve host: '{host}': ")


def classify(status: bytes, payload: bytes, target: str, host: str, port: int) -> str:
    if status == b"FAIL":
        return "service_rejected"
    if status != b"OKAY":
        return "invalid_status"
    if not payload:
        return "empty_operation_response"
    try:
        text = payload.decode("utf-8", errors="strict")
    except UnicodeDecodeError:
        return "invalid_utf8"
    if any(ord(char) < 0x20 or ord(char) == 0x7F for char in text):
        return "control_character_response"
    if text == f"connected to {target}":
        return "connected"
    if text == f"already connected to {target}":
        return "already_connected"
    if matches_known_failure(target, host, port, text):
        return "known_connection_failure"
    if text.startswith("connected to ") or text.startswith("already connected to "):
        return "success_shaped_wrong_target"
    return "unknown_operation_response"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server-host", required=True, help="Explicit existing loopback ADB server host")
    parser.add_argument("--server-port", required=True, help="Explicit existing ADB server TCP port")
    parser.add_argument("--device-host", required=True, help="Explicit device debugging host")
    parser.add_argument("--device-port", required=True, help="Explicit device debugging port")
    parser.add_argument(
        "--confirm-live-connect",
        action="store_true",
        help="confirm that one real host:connect request may be sent",
    )
    args = parser.parse_args()
    if not args.confirm_live_connect:
        parser.error("a real connection attempt requires --confirm-live-connect")

    attempted = False
    stream: socket.socket | None = None
    try:
        server_host = args.server_host
        server_port = parse_port(args.server_port)
        host = normalize_host(args.device_host)
        port = parse_port(args.device_port)
        target = format_endpoint(host, port)
        if not is_loopback_server(server_host, server_port):
            raise DiagnosticError("server_endpoint_not_loopback")
        service = f"host:connect:{target}".encode("ascii")
        request = encode_frame(service)

        stream = socket.create_connection((server_host, server_port), TIMEOUT_SECONDS)
        attempted = True
        stream.sendall(request)
        deadline = time.monotonic() + TIMEOUT_SECONDS
        status = read_exact(stream, 4, deadline)
        if status not in (b"OKAY", b"FAIL"):
            raise DiagnosticError("invalid_status")
        payload = read_frame(stream, deadline)
        result = classify(status, payload, target, host, port)
        print(f"request=host:connect:<redacted>; frame_bytes={len(request)}")
        print(f"server_status={status.decode('ascii')}; payload_bytes={len(payload)}")
        print(f"response_class={result}; raw_response=not_printed")
        return 0 if result in ("connected", "already_connected") else 2
    except DiagnosticError as exc:
        print(f"diagnostic_result={exc.category}; request_attempted={str(attempted).lower()}")
        return 3
    except (OSError, ValueError):
        print(f"diagnostic_result=connection_or_configuration_error; request_attempted={str(attempted).lower()}")
        return 3
    finally:
        if stream is not None:
            stream.close()


if __name__ == "__main__":
    sys.exit(main())
