"""Check the installed Caddy against the example site with a disposable loopback upstream."""
import gzip
import http.client
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


ASSET_BODY = b"console.log(42);\n" * 128


class Asset(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Cache-Control", "public, max-age=31536000, immutable")
        self.send_header("Content-Type", "text/javascript")
        self.send_header("Content-Length", str(len(ASSET_BODY)))
        self.end_headers()
        self.wfile.write(ASSET_BODY)

    def log_message(self, *args):
        pass


def probe(port, *, gzip_asset=False):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        headers = {"Accept-Encoding": "gzip"} if gzip_asset else {}
        connection.request("GET", "/assets/app-Abc12345.js", headers=headers)
        response = connection.getresponse()
        body = response.read()
        if gzip_asset:
            if response.getheader("Content-Encoding") != "gzip" or gzip.decompress(body) != ASSET_BODY:
                raise AssertionError("expected gzip encoding of the original asset")
        return response.status, response.headers.get_all("Cache-Control")
    finally:
        connection.close()


def loopback_caddyfile(site, port, upstream_port):
    site, sites = re.subn(
        r"^[ \t]*planner\.(?:invalid|example\.test)\s*\{(?=[ \t]*(?:#|\r?$))",
        f"http://127.0.0.1:{port} {{\n\tbind 127.0.0.1",
        site, flags=re.MULTILINE,
    )
    if sites != 1:
        raise ValueError(f"expected one planner site header, found {sites}")
    site, upstreams = re.subn(
        r"^([ \t]*reverse_proxy[ \t]+)127\.0\.0\.1:8080(?=\s|$)",
        rf"\g<1>127.0.0.1:{upstream_port}",
        site, flags=re.MULTILINE,
    )
    if not upstreams:
        raise ValueError("expected a reverse_proxy upstream at 127.0.0.1:8080")
    return "{\n\tadmin off\n\tauto_https off\n}\n" + site


def verify_loopback_listeners(adapted):
    try:
        admin_disabled = adapted["admin"]["disabled"]
        servers = adapted["apps"]["http"]["servers"]
    except (KeyError, TypeError) as error:
        raise ValueError("expected admin.disabled and apps.http.servers in adapted JSON") from error
    if admin_disabled is not True:
        raise ValueError("the Caddy admin listener must be disabled")
    if not isinstance(servers, dict) or not servers:
        raise ValueError("expected an explicit HTTP server in adapted JSON")
    for name, server in servers.items():
        addresses = server.get("listen") if isinstance(server, dict) else None
        if not isinstance(addresses, list) or not addresses:
            raise ValueError(f"HTTP server {name} must declare its listeners")
        for address in addresses:
            if not isinstance(address, str) or not address.startswith("127.0.0.1:"):
                raise ValueError(f"HTTP server {name} has an unexpected listener {address!r}")


def start_loopback_caddy(site, directory, port, upstream_port):
    config = directory / "loopback.Caddyfile"
    config.write_text(loopback_caddyfile(site, port, upstream_port), encoding="utf-8")
    env = dict(
        os.environ, XDG_CONFIG_HOME=str(directory / "config"), XDG_DATA_HOME=str(directory / "data"),
    )
    adapted = subprocess.run(
        ["caddy", "adapt", "--adapter", "caddyfile", "--config", str(config)],
        env=env, stdout=subprocess.PIPE, check=True,
    ).stdout
    verify_loopback_listeners(json.loads(adapted))
    # Pass the verified bytes through stdin so run never reopens the Caddyfile.
    with tempfile.TemporaryFile(dir=directory) as verified:
        verified.write(adapted)
        verified.seek(0)
        return subprocess.Popen(
            ["caddy", "run", "--config", "-"], stdin=verified,
            env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )


def caddy_generated_asset_error_is_no_store(example, directory):
    with ThreadingHTTPServer(("127.0.0.1", 0), Asset) as upstream:
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = reservation.getsockname()[1]
        process = start_loopback_caddy(
            example.read_text(encoding="utf-8"), directory, port, upstream.server_port,
        )
        server = threading.Thread(target=upstream.serve_forever, daemon=True)
        server.start()
        try:
            deadline = time.monotonic() + 10
            while True:
                try:
                    result = probe(port, gzip_asset=True)
                    if result != (200, ["public, max-age=31536000, immutable"]):
                        raise AssertionError(result)
                    break
                except ConnectionRefusedError:
                    if time.monotonic() >= deadline or process.poll() is not None:
                        raise
                    time.sleep(0.05)
            upstream.shutdown()
            server.join()
            upstream.server_close()
            result = probe(port)
            if result != (502, ["no-store"]):
                raise AssertionError(result)
            print("caddy-generated asset 502: Cache-Control no-store")
        finally:
            upstream.shutdown()
            server.join()
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def check_loopback_safeguards(example, configured, directory):
    from unittest import TestCase
    from unittest.mock import patch

    case = TestCase()
    template = example.read_text(encoding="utf-8")
    spaced = " \tplanner.example.test \t{\n\treverse_proxy\t127.0.0.1:8080\n}\n"
    server = {"listen": ["127.0.0.1:18080"]}
    http = {"http": {"servers": {"probe": server}}}
    safe = {"admin": {"disabled": True}, "apps": http}
    with patch.object(subprocess, "run") as adapt, patch.object(subprocess, "Popen") as launch:
        adapt.return_value.stdout = json.dumps(safe).encode()

        def check_launch(command, *, stdin, **kwargs):
            case.assertEqual(command, ["caddy", "run", "--config", "-"])
            case.assertEqual(stdin.read(), adapt.return_value.stdout)

        launch.side_effect = check_launch
        for site in (template, configured.read_text(encoding="utf-8"), spaced):
            start_loopback_caddy(site, directory, 18080, 18081)
            config = directory / "loopback.Caddyfile"
            case.assertEqual(
                adapt.call_args.args[0], ["caddy", "adapt", "--adapter", "caddyfile", "--config", str(config)],
            )
            rendered = config.read_text(encoding="utf-8")
            case.assertIn("http://127.0.0.1:18080 {\n\tbind 127.0.0.1\n", rendered)
            case.assertRegex(rendered, r"reverse_proxy[ \t]+127\.0\.0\.1:18081\b")
        case.assertEqual(launch.call_count, 3)

        launch.reset_mock()
        adapt.reset_mock()
        for site in (
            spaced.replace("planner.example.test", "unknown.invalid"),
            spaced * 2,
            spaced.replace("127.0.0.1:8080", "127.0.0.1:80801"),
        ):
            with case.assertRaises(ValueError):
                start_loopback_caddy(site, directory, 18080, 18081)
        adapt.assert_not_called()

        invalid = [
            {"apps": {**http, "admin": {"disabled": True}}},
            {**safe, "admin": {"disabled": False}},
            {**safe, "admin": {"disabled": 1}},
        ]
        for servers in (
            {},
            {"probe": {}},
            {"probe": {"listen": []}},
            {"probe": server, "second": {"listen": [":443"]}},
            {"probe": {"listen": ["127.0.0.1:18080", "0.0.0.0:443"]}},
            {"probe": {"listen": ["[::]:443"]}},
        ):
            invalid.append({**safe, "apps": {"http": {"servers": servers}}})
        for adapted in invalid:
            adapt.return_value.stdout = json.dumps(adapted).encode()
            with case.assertRaises(ValueError):
                start_loopback_caddy(template, directory, 18080, 18081)
        adapt.return_value.stdout = b"{"
        with case.assertRaises(json.JSONDecodeError):
            start_loopback_caddy(template, directory, 18080, 18081)
        launch.assert_not_called()
    print("Caddy loopback self-check: PASS")


if __name__ == "__main__":
    if sys.argv[1] == "--self-check":
        check_loopback_safeguards(Path(sys.argv[2]), Path(sys.argv[3]), Path(sys.argv[4]))
    else:
        caddy_generated_asset_error_is_no_store(Path(sys.argv[1]), Path(sys.argv[2]))
