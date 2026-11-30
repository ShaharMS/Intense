"""Exercise named roots and legacy S3 together, including persistent API edits."""
import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
from contextlib import contextmanager
from urllib.error import HTTPError
from urllib.parse import quote, urlencode
from urllib.request import Request, urlopen

from PIL import Image

ROOT = Path(__file__).resolve().parents[2]


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


@contextmanager
def running(command, env, ready):
    with tempfile.TemporaryFile() as log:
        process = subprocess.Popen(command, cwd=ROOT, env=env, stdout=log, stderr=subprocess.STDOUT)
        try:
            for _ in range(200):
                if process.poll() is not None:
                    log.seek(0)
                    raise RuntimeError(log.read().decode())
                try:
                    with urlopen(ready, timeout=1):
                        break
                except OSError:
                    time.sleep(0.05)
            else:
                raise RuntimeError(f"Timed out waiting for {ready}")
            yield
        finally:
            process.terminate()
            process.wait(timeout=15)


def verify(exe, folder):
    api_port = port()
    origin_port = port()
    api = f"http://127.0.0.1:{api_port}"
    origin = f"http://127.0.0.1:{origin_port}"
    roots = [folder / name for name in ("east", "west")]
    for root, color in zip(roots, ["red", "blue"]):
        root.mkdir()
        Image.new("RGB", (256, 256), color).save(root / "same.jp2", irreversible=False)
    catalog = roots[0] / "maps/catalog.json"
    catalog.parent.mkdir()
    catalog.write_text(json.dumps({"layers": {"demo": {
        "title": "Fixture", "attribution": "River", "grid": "EPSG:3857",
        "bounds": [-180, -85, 180, 85], "minZoom": 0, "maxZoom": 0,
        "chunks": {"0/0": "same.jp2"},
    }}}))
    fixture = roots[0] / "same.jp2"
    manifest = folder / "manifest.json"
    manifest.write_text(json.dumps({"cases": [{"name": "same.jp2", "file": str(fixture),
        "sha256": hashlib.sha256(fixture.read_bytes()).hexdigest()}]}))
    saved = folder / "settings.json"
    env = {k: v for k, v in os.environ.items() if not k.startswith("RIVER_")}
    env.update(RIVER_BIND=f"127.0.0.1:{api_port}", RIVER_ADMIN_TOKEN="fixture-admin",
               RIVER_CONFIGURATION_FILE=str(saved), RIVER_CONFIG_MODE="json",
               RIVER_OTEL_ENABLED="false", RIVER_AUTO_ADAPTATION_MODE="no-disk",
               RIVER_MAP_SOURCE="east", RIVER_SOURCE_COUNT="1", RIVER_SOURCE_1_ID="east", RIVER_SOURCE_1_TYPE="filesystem",
               RIVER_SOURCE_1_PATH=str(roots[0]), RIVER_S3_SOURCE_COUNT="1",
               RIVER_S3_SOURCE_1_ID="legacy", RIVER_S3_SOURCE_1_BUCKET="fixture",
               RIVER_S3_SOURCE_1_ACCESS_KEY_ID="fixture", RIVER_S3_SOURCE_1_SECRET_ACCESS_KEY="fixture-secret",
               RIVER_S3_SOURCE_1_ALLOW_HTTP="true", RIVER_S3_SOURCE_1_ENDPOINT=origin + "/test")

    def call(path, body=None, method=None, status=200, admin=False):
        headers = {"Content-Type": "application/json"}
        if admin:
            headers["Authorization"] = "Bearer fixture-admin"
        req = Request(api + path, data=json.dumps(body).encode() if body is not None else None,
                      method=method, headers=headers)
        try:
            response = urlopen(req, timeout=12)
        except HTTPError as error:
            response = error
        with response:
            data = response.read()
            assert response.status == status, (path, response.status, data[:512])
            return json.loads(data) if "json" in response.headers.get("content-type", "") else data

    def info(image):
        return "/api/tiles/" + quote(image, safe="")

    def pixels(image, color):
        path = "/streamer/v1/0/0/0/tile.png?" + urlencode({"image": image, "driver": "openjpeg"})
        with Image.open(io.BytesIO(call(path))) as im:
            assert im.convert("RGB").tobytes() == bytes(color) * (256 * 256), image

    east = "source://east/same.jp2"
    west = "source://west/same.jp2"
    mount = {"type": "filesystem", "id": "west", "path": str(roots[1])}
    def server():
        return running([exe], env, api + "/health")

    with running(["python3", "tools/benchmarks/serve-fixed-native-origin.py",
                  "--port", str(origin_port), "--manifest", manifest], env, origin + "/__manifest"):
        with server():
            assert [s["id"] for s in call("/api/s3/sources")] == ["legacy"]
            assert [s["type"] for s in call("/api/sources")] == ["filesystem", "s3"]
            call("/api/sources", mount, status=401)
            call("/api/sources", mount, admin=True)
            assert "fixture-secret" not in saved.read_text()
            with Image.open(io.BytesIO(call("/api/maps/demo/0/0/0"))) as im:
                assert im.convert("RGB").getpixel((0, 0)) == (255, 0, 0)
            pixels(east, (255, 0, 0))
            pixels(west, (0, 0, 255))
            for locator in ("source://legacy/same.jp2", "s3://fixture/same.jp2"):
                pixels(locator, (255, 0, 0))
            call("/api/sources", {"type": "s3", "id": "typed", "name": "Typed S3",
                "bucket": "test", "prefix": "fixture", "endpoint": origin, "allowHttp": True,
                "accessKeyId": "fixture", "secretAccessKey": "fixture"})
            pixels("source://typed/same.jp2", (255, 0, 0))
            call("/api/sources/typed", method="DELETE", status=204)
            traffic = call("/api/throughput")
            assert traffic["tiles"]["totalTiles"] >= 6 and traffic["tiles"]["windowEncodedBytes"] > 0
            assert traffic["sampledSourceBytes"] > 0 and "legacy" in traffic["sources"]
            caching = call("/api/caching")
            assert caching["caches"] and "enabled" in caching["learning"]
            assert all("persistence_location" not in row["occupancy"] for row in caching["caches"])
            old = call(info(west))["assetId"]
            call("/api/sources", {**mount, "path": str(roots[0])}, admin=True)
            call(info(old), status=422)
            assert call(info(west))["assetId"] != call(info(east))["assetId"]
            pixels(west, (255, 0, 0))
            call("/api/sources", {**mount, "path": "relative"}, admin=True, status=400)
            changed = call("/api/settings?section=configuration", admin=True)
            changed["sources"] = [s for s in changed["sources"] if s["id"] != "west"]
            call("/api/settings?section=configuration", changed, method="PUT", status=401)
        with server():
            pixels(west, (255, 0, 0))
            call("/api/sources/west", method="DELETE", status=401)
            call("/api/sources/west", method="DELETE", admin=True, status=204)
            call(info(west), status=404)
        with server():
            assert [s["id"] for s in call("/api/sources")] == ["east", "legacy"]


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, default=ROOT / "target/debug/river-server")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        verify(args.binary.resolve(), Path(directory))
    print("Named filesystem and S3 tiles, isolation, API mutations and restart passed")
