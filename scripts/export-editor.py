#!/usr/bin/env python3
"""Export editor files and file-backed API responses from a matching EdgeLinkd release."""
import argparse
import hashlib
import json
import tempfile
import zipfile
from pathlib import Path
from urllib.parse import quote, urlencode
from urllib.request import Request, urlopen


def export(base, static, archive):
    def get(path, accept):
        request = Request(base.rstrip("/") + path, headers={"Accept": accept})
        with urlopen(request, timeout=30) as response:
            return response.headers["Content-Type"], response.read()

    def get_json(path):
        return json.loads(get(path, "application/json")[1])

    files = {}
    responses = {}
    written = set()

    def capture(path, accept, lang=None):
        url = path if lang is None else path + "?" + urlencode({"lng": lang})
        media_type, body = get(url, accept)
        digest = hashlib.sha256(body).hexdigest()
        name = "responses/" + digest
        if digest not in written:
            archive.writestr(name, body)
            written.add(digest)
        responses.setdefault(path, {}).setdefault(accept, {})[lang or ""] = [media_type, name]
        return body

    for name in ["red/red.min.js", "red/main.min.js", "vendor/vendor.js"]:
        if (static / name).read_bytes() != get("/" + name, "*/*")[1]:
            raise ValueError(f"{name} differs from the running editor")

    for path in sorted(static.rglob("*")):
        if path.is_file():
            name = path.relative_to(static).as_posix()
            data = path.read_bytes()
            files[name] = hashlib.sha256(data).hexdigest()
            archive.writestr("ui_static/" + name, data)

    settings = get_json("/settings")
    nodes = get_json("/nodes")
    for node in nodes:
        node["types"].sort()
    nodes.sort(key=lambda node: node["id"])
    palette = capture("/nodes", "text/html")
    if b"data-template-name" not in palette:
        raise ValueError("the reference server has no editor templates")

    for path in ["/", "/index.html", "/debug.js", "/debug-utils.js", "/red/about"]:
        capture(path, "*/*")
    for path in sorted((static / "core/common/lib/debug").glob("*")):
        if path.is_file():
            capture("/debug/view/" + quote(path.name), "*/*")

    capture("/library/examples", "application/json")
    examples = static / "nodes/examples"
    for path in sorted(examples.rglob("*.json")):
        capture("/library/examples/" + quote(path.relative_to(examples).as_posix()), "*/*")

    languages = set(json.loads(capture("/locales/available", "application/json"))["available"])
    primary = {lang.split("-")[0] for lang in languages}
    languages.update(primary, {lang + "-x-fallback" for lang in primary}, {"und-x-fallback", "dev"})
    routes = {"/nodes/messages", "/locales/editor", "/locales/node-red", "/locales/jsonata", "/locales/infotips"}
    for node in nodes:
        module, name = node["id"].rsplit("/", 1)
        routes.add(f"/nodes/{quote(module, safe='')}/{quote(name, safe='')}/messages")
    for lang in sorted(languages):
        catalog = json.loads(capture("/locales/nodes", "application/json", lang))
        routes.update("/locales/" + quote(key, safe="") for key in catalog)
    for route in sorted(routes - {"/locales/available", "/locales/nodes"}):
        for lang in sorted(languages):
            capture(route, "application/json", lang)

    manifest = {"format": 1, "nodeRedVersion": settings["version"], "registry": nodes,
                "api": get_json("/api/info"), "files": files, "responses": responses}
    identity = json.dumps([files, responses], sort_keys=True, separators=(",", ":")).encode()
    manifest["assetId"] = hashlib.sha256(identity).hexdigest()
    archive.writestr("manifest.json", json.dumps(manifest, sort_keys=True, indent=2))
    return manifest["assetId"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("url", help="URL of the full reference server")
    parser.add_argument("ui_static", type=Path, help="that server's packaged ui_static directory")
    parser.add_argument("output", type=Path, help="destination ZIP file")
    args = parser.parse_args()
    static = args.ui_static.resolve()
    if args.output.resolve().is_relative_to(static):
        parser.error("place the output outside ui_static")
    with tempfile.TemporaryDirectory(dir=args.output.parent) as temp:
        path = Path(temp) / "editor.zip"
        with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as archive:
            asset_id = export(args.url, static, archive)
        path.replace(args.output)
    print(asset_id)


if __name__ == "__main__":
    main()
