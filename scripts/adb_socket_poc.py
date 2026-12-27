#!/usr/bin/env python3
"""Read-only ADB protocol proof of concept with synthetic loopback mocks."""
from __future__ import annotations

import ipaddress
import os
import re
import socket
import sys
import threading

MAX_FRAME = 65_535
TIMEOUT = 3.0


class ProtocolError(Exception):
    pass


class ServiceRejected(ProtocolError):
    pass


def encode_frame(payload: bytes) -> bytes:
    if len(payload) > MAX_FRAME:
        raise ValueError("ADB frame too large")
    return f"{len(payload):04x}".encode("ascii") + payload


def read_exact(sock: socket.socket, length: int) -> bytes:
    output = bytearray()
    while len(output) < length:
        chunk = sock.recv(length - len(output))
        if not chunk:
            raise EOFError("truncated protocol response")
        output.extend(chunk)
    return bytes(output)


def parse_length(header: bytes) -> int:
    if len(header) != 4 or re.fullmatch(rb"[0-9a-fA-F]{4}", header) is None:
        raise ProtocolError("malformed frame length")
    return int(header, 16)


def read_frame(sock: socket.socket) -> bytes:
    return read_exact(sock, parse_length(read_exact(sock, 4)))


def send_request(sock: socket.socket, service: str) -> None:
    try:
        payload = service.encode("ascii", "strict")
    except UnicodeEncodeError as exc:
        raise ValueError("ADB service names must be ASCII") from exc
    if not payload or len(payload) > MAX_FRAME:
        raise ValueError("invalid ADB service request length")
    sock.sendall(encode_frame(payload))


def read_status(sock: socket.socket) -> None:
    status = read_exact(sock, 4)
    if status == b"OKAY":
        return
    if status == b"FAIL":
        read_frame(sock)  # Consume without exposing server-controlled text.
        raise ServiceRejected("service rejected")
    raise ProtocolError("malformed service status")


def loopback_addresses(host: str, port: int) -> list[tuple]:
    infos = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
    if not infos:
        raise ValueError("endpoint has no addresses")
    if any(not ipaddress.ip_address(item[4][0]).is_loopback for item in infos):
        raise ValueError("endpoint does not resolve exclusively to loopback")
    return infos


def validate_host(host: str) -> str:
    if host.lower() == "localhost":
        return "localhost"
    try:
        address = ipaddress.ip_address(host)
    except ValueError as exc:
        raise ValueError("host must be a loopback address or localhost") from exc
    if not address.is_loopback:
        raise ValueError("remote ADB endpoints are not supported")
    return host.lower()


def parse_port(value: str) -> int:
    if not value or not value.isascii() or not value.isdecimal():
        raise ValueError("invalid ADB server port")
    port = int(value)
    if not 1 <= port <= 65535:
        raise ValueError("invalid ADB server port")
    return port


def resolve_endpoint_from(adb_socket: str | None, address: str | None, port: str | None):
    if adb_socket is not None:
        if not adb_socket.startswith("tcp:"):
            raise ValueError("unsupported ADB_SERVER_SOCKET type")
        rest = adb_socket[4:]
        if rest.startswith("["):
            match = re.fullmatch(r"\[([0-9a-fA-F:]+)\]:([0-9]{1,5})", rest)
            if match is None:
                raise ValueError("malformed ADB_SERVER_SOCKET")
            host, port_text = match.groups()
        elif re.fullmatch(r"[0-9]{1,5}", rest):
            host, port_text = "127.0.0.1", rest
        else:
            host, separator, port_text = rest.rpartition(":")
            if not separator or ":" in host:
                raise ValueError("malformed ADB_SERVER_SOCKET")
        return validate_host(host), parse_port(port_text)
    return validate_host(address or "127.0.0.1"), parse_port(port or "5037")


def resolve_environment():
    if "ADB_SERVER_SOCKET" in os.environ:
        return resolve_endpoint_from(os.environ["ADB_SERVER_SOCKET"], None, None)
    return resolve_endpoint_from(
        None,
        os.environ.get("ANDROID_ADB_SERVER_ADDRESS"),
        os.environ.get("ANDROID_ADB_SERVER_PORT"),
    )


def connect_loopback(host: str, port: int) -> socket.socket:
    infos = loopback_addresses(host, port)
    last_error = None
    for family, socktype, proto, _, address in infos:
        sock = socket.socket(family, socktype, proto)
        sock.settimeout(TIMEOUT)
        try:
            sock.connect(address)
            return sock
        except OSError as exc:
            last_error = exc
            sock.close()
    raise OSError("loopback connection failed") from last_error


def live_probe(host: str, port: int) -> dict[str, int | str]:
    result: dict[str, int | str] = {}
    with connect_loopback(host, port) as sock:
        send_request(sock, "host:version")
        read_status(sock)
        version_payload = read_frame(sock)
        if re.fullmatch(rb"[0-9a-fA-F]{4}", version_payload) is None:
            raise ProtocolError("malformed server version payload")
        # The payload is the version value. The frame's 0004 header is only length.
        result["server_version"] = version_payload.decode("ascii")
    with connect_loopback(host, port) as sock:
        send_request(sock, "host:devices-l")
        read_status(sock)
        payload = read_frame(sock)
        result["listing_bytes"] = len(payload)
        result["listing_rows"] = sum(bool(line.strip()) for line in payload.splitlines())
    with connect_loopback(host, port) as sock:
        send_request(sock, "host:track-devices-l")
        read_status(sock)
        payload = read_frame(sock)
        result["initial_snapshot_bytes"] = len(payload)
        result["initial_snapshot_rows"] = sum(bool(line.strip()) for line in payload.splitlines())
        # Context close cancels only this read-only tracking request.
    return result


def mock_case(mode: str) -> str:
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        listener.settimeout(TIMEOUT)
        port = listener.getsockname()[1]
    except Exception:
        listener.close()
        raise

    request_seen = threading.Event()
    close_seen = threading.Event()
    server_errors: list[str] = []
    expected_request = b"host:track-devices-l"
    first_snapshot = b"SYNTHETIC_1 device model:Mock transport_id:1\n"
    second_snapshot = b"SYNTHETIC_1 offline transport_id:1\n"

    def serve() -> None:
        conn = None
        try:
            conn, _ = listener.accept()
            conn.settimeout(TIMEOUT)
            request = read_frame(conn)
            if request != expected_request:
                raise AssertionError("unexpected mock service request")
            request_seen.set()
            if mode == "fail":
                conn.sendall(b"FAIL" + encode_frame(b"synthetic rejection"))
            else:
                conn.sendall(b"OKAY")
                if mode == "malformed":
                    conn.sendall(b"x!00")
                elif mode != "timeout":
                    conn.sendall(encode_frame(first_snapshot))
                    if mode == "change":
                        conn.sendall(encode_frame(second_snapshot))
            closed = conn.recv(1) == b""
            close_seen.set() if closed else None
        except Exception as exc:
            server_errors.append(type(exc).__name__)
        finally:
            if conn is not None:
                conn.close()
            listener.close()

    thread = threading.Thread(target=serve, name=f"adb-mock-{mode}")
    thread.start()
    client = None
    observed = None
    failure = None
    try:
        client = connect_loopback("127.0.0.1", port)
        send_request(client, "host:track-devices-l")
        if mode == "fail":
            try:
                read_status(client)
            except ServiceRejected:
                observed = "expected rejection"
            else:
                raise AssertionError("FAIL was accepted")
        else:
            read_status(client)
            if mode == "malformed":
                try:
                    read_frame(client)
                except ProtocolError:
                    observed = "malformed frame rejected"
                else:
                    raise AssertionError("malformed frame was accepted")
            elif mode == "timeout":
                client.settimeout(0.1)
                try:
                    read_frame(client)
                except socket.timeout:
                    observed = "timeout"
                else:
                    raise AssertionError("missing frame did not time out")
            elif mode == "change":
                if read_frame(client) != first_snapshot or read_frame(client) != second_snapshot:
                    raise AssertionError("synthetic snapshots did not match")
                observed = "two snapshots"
        if not request_seen.wait(TIMEOUT):
            raise AssertionError("mock did not receive request")
    except Exception as exc:
        failure = type(exc).__name__
    finally:
        if client is not None:
            client.close()
        thread.join(TIMEOUT + 1)
        if thread.is_alive():
            failure = failure or "server thread did not stop"

    if server_errors:
        failure = failure or "mock server failed"
    if not close_seen.is_set():
        failure = failure or "mock server did not observe client closure"
    if failure:
        raise RuntimeError(f"mock {mode} failed ({failure})")
    assert observed is not None
    return observed


def mock_version_case() -> str:
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        listener.settimeout(TIMEOUT)
        port = listener.getsockname()[1]
    except Exception:
        listener.close()
        raise
    errors: list[str] = []

    def serve() -> None:
        conn = None
        try:
            conn, _ = listener.accept()
            if read_frame(conn) != b"host:version":
                raise AssertionError("unexpected version request")
            conn.sendall(b"OKAY" + encode_frame(b"0029"))
            conn.recv(1)
        except Exception as exc:
            errors.append(type(exc).__name__)
        finally:
            if conn is not None:
                conn.close()
            listener.close()

    thread = threading.Thread(target=serve, name="adb-mock-version")
    thread.start()
    client = None
    try:
        client = connect_loopback("127.0.0.1", port)
        send_request(client, "host:version")
        read_status(client)
        payload = read_frame(client)
        if payload != b"0029" or int(payload, 16) != 41:
            raise AssertionError("version payload parsing failed")
    finally:
        if client is not None:
            client.close()
        thread.join(TIMEOUT + 1)
    if thread.is_alive() or errors:
        raise RuntimeError("version mock failed")
    return "OKAY + length 0004 + version value 0029"


def verify_protocol_pure_functions() -> None:
    assert encode_frame(b"") == b"0000"
    assert encode_frame(b"x" * MAX_FRAME)[:4] == b"ffff"
    try:
        encode_frame(b"x" * (MAX_FRAME + 1))
    except ValueError:
        pass
    else:
        raise AssertionError("oversized outgoing payload accepted")
    for bad in (b"zzzz", b"+001", b"00 1", b"\xff001"):
        try:
            parse_length(bad)
        except ProtocolError:
            continue
        raise AssertionError("malformed hex header accepted")
    for settings in (
        ("npipe:adb", "127.0.0.1", "5037"),
        (None, "192.0.2.1", "5037"),
        (None, "localhost", "65536"),
    ):
        try:
            resolve_endpoint_from(*settings)
        except ValueError:
            continue
        raise AssertionError("unsupported endpoint accepted")
    assert resolve_endpoint_from("tcp:[::1]:5042", None, None) == ("::1", 5042)
    assert resolve_endpoint_from("tcp:5039", "192.0.2.1", "bad") == ("127.0.0.1", 5039)


def main() -> int:
    failed = False
    try:
        verify_protocol_pure_functions()
        print("POC pure protocol/endpoint checks: PASS")
    except Exception as exc:
        print("POC pure protocol/endpoint checks: FAIL", type(exc).__name__)
        failed = True

    for mode in ("change", "fail", "malformed", "timeout"):
        try:
            print(f"MOCK {mode}: PASS ({mock_case(mode)})")
        except Exception as exc:
            print(f"MOCK {mode}: FAIL ({type(exc).__name__})")
            failed = True
    try:
        print(f"MOCK version: PASS ({mock_version_case()})")
    except Exception as exc:
        print(f"MOCK version: FAIL ({type(exc).__name__})")
        failed = True

    try:
        host, port = resolve_environment()
        result = live_probe(host, port)
        print("LIVE read-only host protocol: PASS", result)
    except Exception as exc:
        # No endpoint, payload, device line, exception text or FAIL contents printed.
        print("LIVE read-only host protocol: FAIL", type(exc).__name__)
        failed = True
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
