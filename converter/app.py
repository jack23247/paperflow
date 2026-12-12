#!/usr/bin/env python3
"""Paperflow converter sidecar — an internal-only HTTP wrapper around markitdown.

The project requirements define this service's security posture, and
this file exists to keep it:

* internal only — no published ports; reachable solely from the backend
  over the compose network;
* the file extension is validated against an allowlist before anything
  else runs, and the filename is never used as a filesystem path or URL;
* conversion goes through ``MarkItDown.convert_stream()`` on in-memory
  bytes — upstream's narrowest API for untrusted input — with no plugins
  and no LLM client, so there is no network egress and no model call;
* request bodies are size-capped (``MAX_CONVERT_MB``, default 50) and
  markitdown's own archive/PDF resource limits apply on top.

The service surface is deliberately tiny (stdlib ``http.server`` — the
backend serializes ingestion, so there is no concurrency to tune):

    GET  /health                      -> 200 {"status": "ok"}
    POST /convert?filename=<name>     -> 200 {"markdown", "title", "format"}
         (raw bytes in the body)        411 missing Content-Length
                                        413 body too large / resource limit
                                        415 unsupported extension
                                        422 empty body / mislabeled content /
                                            conversion failed
                                        500 unexpected error
"""

from __future__ import annotations

import io
import json
import os
import sys
import traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

from markitdown import (
    FileConversionException,
    MarkItDown,
    ResourceLimitExceeded,
    StreamInfo,
    UnsupportedFormatException,
)

# Formats the backend may send. Everything else is rejected before
# markitdown sees the bytes (.md/.txt are stored as-is by the backend and
# never reach this service).
ALLOWED_EXTENSIONS = frozenset({".pdf", ".docx", ".pptx", ".xlsx", ".epub"})

# Content signatures per extension. Office formats and EPUB are ZIP
# containers; PDFs start with the %PDF- marker. markitdown falls back to
# the other converters (and ultimately to plain text) when the extension's
# converter fails, so a mislabeled or corrupt file would otherwise be
# silently "converted" — e.g. a text file named .docx would be stored as a
# document containing its raw bytes. Checking the signature up front makes
# corrupt uploads fail deterministically (422) instead.
MAGIC_SIGNATURES = {
    ".pdf": b"%PDF-",
    ".docx": b"PK\x03\x04",
    ".pptx": b"PK\x03\x04",
    ".xlsx": b"PK\x03\x04",
    ".epub": b"PK\x03\x04",
}


def _env_int(name: str, default: int) -> int:
    raw = os.environ.get(name, "")
    if not raw:
        return default
    try:
        value = int(raw)
    except ValueError:
        raise SystemExit(f"{name} must be an integer, got {raw!r}") from None
    if value <= 0:
        raise SystemExit(f"{name} must be positive, got {value}")
    return value


MAX_BODY_BYTES = _env_int("MAX_CONVERT_MB", 50) * 1024 * 1024
PORT = _env_int("CONVERTER_PORT", 8000)

# One instance per process: constructing MarkItDown loads magika's format
# detection model, which is too heavy to redo per request. Deliberately no
# llm_client and no plugins — conversion is strictly local.
_markitdown = MarkItDown(enable_plugins=False)

_DETAIL_LIMIT = 2000


class ConvertHandler(BaseHTTPRequestHandler):
    server_version = "paperflow-converter"
    protocol_version = "HTTP/1.1"
    # A stalled client must not pin a thread forever. Conversions of large
    # PDFs are slow by nature (pure-Python pdfminer), so the read timeout
    # is generous rather than tight.
    timeout = 900

    def _json(self, status: int, payload: dict) -> None:
        body = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _detail(self, exc: BaseException) -> str:
        text = str(exc) or type(exc).__name__
        return text[:_DETAIL_LIMIT]

    def do_GET(self) -> None:
        if urlparse(self.path).path == "/health":
            self._json(200, {"status": "ok"})
        else:
            self._json(404, {"detail": "not found"})

    def do_POST(self) -> None:
        parsed = urlparse(self.path)
        if parsed.path != "/convert":
            self._json(404, {"detail": "not found"})
            return

        try:
            length = int(self.headers.get("Content-Length", ""))
        except ValueError:
            length = -1
        if length < 0:
            self._json(411, {"detail": "Content-Length header required"})
            return
        if length > MAX_BODY_BYTES:
            # Do not read an oversized body; drop the connection instead so
            # the keep-alive stream cannot desync (the backend enforces
            # MAX_UPLOAD_MB before sending, so this is a misconfiguration
            # path, not a normal rejection).
            self.close_connection = True
            self._json(
                413,
                {
                    "detail": "body exceeds the "
                    f"{MAX_BODY_BYTES // (1024 * 1024)} MB limit"
                },
            )
            return

        data = self.rfile.read(length)
        if len(data) != length:
            self._json(400, {"detail": "connection closed before the full body arrived"})
            return

        filename = (parse_qs(parsed.query).get("filename") or [""])[0]
        extension = os.path.splitext(filename)[1].lower()
        if extension not in ALLOWED_EXTENSIONS:
            # The body was drained above, so the connection stays usable.
            self._json(
                415,
                {
                    "detail": f"unsupported format {extension or '(none)'}; "
                    "allowed: " + ", ".join(sorted(ALLOWED_EXTENSIONS))
                },
            )
            return
        if not data:
            self._json(422, {"detail": "empty body"})
            return
        if not data.startswith(MAGIC_SIGNATURES[extension]):
            # Mislabeled or corrupt file: reject before markitdown's guess
            # fallback can turn it into a bogus plain-text conversion.
            self._json(
                422,
                {"detail": f"file content does not match the {extension} format"},
            )
            return

        try:
            result = _markitdown.convert_stream(
                io.BytesIO(data), stream_info=StreamInfo(extension=extension)
            )
        except ResourceLimitExceeded as exc:
            # markitdown's own archive/PDF guards tripped (zip bombs etc.).
            self._json(413, {"detail": self._detail(exc)})
            return
        except (FileConversionException, UnsupportedFormatException) as exc:
            self._json(422, {"detail": self._detail(exc)})
            return
        except Exception:
            # Unexpected errors are logged with a traceback for the operator
            # but never leaked to the client.
            traceback.print_exc(file=sys.stderr)
            self._json(500, {"detail": "internal conversion error"})
            return

        self._json(
            200,
            {
                "markdown": result.markdown,
                "title": result.title or "",
                "format": extension,
            },
        )


def main() -> None:
    server = ThreadingHTTPServer(("0.0.0.0", PORT), ConvertHandler)
    server.daemon_threads = True
    print(
        f"paperflow converter listening on :{PORT} "
        f"(allowed: {', '.join(sorted(ALLOWED_EXTENSIONS))}, "
        f"max body: {MAX_BODY_BYTES // (1024 * 1024)} MB)",
        flush=True,
    )
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
