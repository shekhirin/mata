"""Raw HTTP/1.1 client for AnkiConnect (CORS/PNA + JSON-RPC) and Sync v11 / Media Sync."""

from __future__ import annotations

import http.client
import json
from typing import Any, Callable, Dict, Optional, Tuple

from e2e.lib.fixtures import ZSTD_MAGIC, encode_zstd_raw_frame


def raw_http_request(
    host: str,
    port: int,
    method: str,
    path: str = "/",
    *,
    headers: Optional[Dict[str, str]] = None,
    body: Optional[bytes] = None,
    timeout: float = 15.0,
) -> Tuple[int, Dict[str, str], bytes]:
    conn = http.client.HTTPConnection(host, port, timeout=timeout)
    try:
        conn.request(method, path, body=body, headers=headers or {})
        resp = conn.getresponse()
        resp_body = resp.read()
        resp_headers = {k: v for k, v in resp.getheaders()}
        return resp.status, resp_headers, resp_body
    finally:
        conn.close()


def ankiconnect_options(
    host: str,
    port: int,
    *,
    origin: str = "chrome-extension://yomitan",
    request_pna: bool = True,
    request_method: str = "POST",
    request_headers: str = "Content-Type",
) -> Tuple[int, Dict[str, str], bytes]:
    headers = {
        "Origin": origin,
        "Access-Control-Request-Method": request_method,
        "Access-Control-Request-Headers": request_headers,
    }
    if request_pna:
        headers["Access-Control-Request-Private-Network"] = "true"
    return raw_http_request(host, port, "OPTIONS", "/", headers=headers)


def ankiconnect_post(
    host: str,
    port: int,
    action: str,
    params: Optional[Dict[str, Any]] = None,
    *,
    version: Optional[int] = 6,
    origin: Optional[str] = None,
    api_key: Optional[str] = None,
    include_params_when_none: bool = False,
) -> Tuple[int, Dict[str, str], Any]:
    payload: Dict[str, Any] = {"action": action}
    if version is not None:
        payload["version"] = version
    if params is not None or include_params_when_none:
        payload["params"] = params
    if api_key is not None:
        payload["key"] = api_key
    raw = json.dumps(payload).encode("utf-8")
    return ankiconnect_post_raw(host, port, raw, origin=origin)


def ankiconnect_post_raw(
    host: str,
    port: int,
    raw_body: bytes,
    *,
    origin: Optional[str] = None,
    content_type: str = "application/json",
) -> Tuple[int, Dict[str, str], Any]:
    headers = {"Content-Type": content_type}
    if origin is not None:
        headers["Origin"] = origin
    status, resp_headers, body_bytes = raw_http_request(
        host, port, "POST", "/", headers=headers, body=raw_body
    )
    text = body_bytes.decode("utf-8", "replace")
    try:
        parsed = json.loads(text)
    except json.JSONDecodeError:
        parsed = text
    return status, resp_headers, parsed


class SyncHttpClient:
    """Client for Anki Sync v11 (`/sync/*`) and Media Sync (`/msync/*`) over HTTP."""

    def __init__(
        self,
        host: str,
        port: int,
        *,
        client_ver: str = "mata-e2e-1.0",
        protocol_ver: int = 11,
        compress_fn: Optional[Callable[[bytes], bytes]] = None,
        decompress_fn: Optional[Callable[[bytes], bytes]] = None,
    ) -> None:
        self.host = host
        self.port = port
        self.client_ver = client_ver
        self.protocol_ver = protocol_ver
        self.hkey = ""
        self.session = ""
        self._compress = compress_fn or encode_zstd_raw_frame
        self._decompress = decompress_fn

    def _anki_sync_header(
        self,
        *,
        v: Optional[int] = None,
        k: Optional[str] = None,
        s: Optional[str] = None,
    ) -> str:
        return json.dumps(
            {
                "v": self.protocol_ver if v is None else v,
                "k": self.hkey if k is None else k,
                "c": self.client_ver,
                "s": self.session if s is None else s,
            }
        )

    def _decode_response(self, body: bytes) -> bytes:
        if body.startswith(ZSTD_MAGIC) and self._decompress is not None:
            return self._decompress(body)
        return body

    def post_raw(
        self,
        endpoint: str,
        payload_bytes: bytes,
        *,
        compress: bool = True,
        header_override: Optional[str] = None,
        include_header: bool = True,
        content_type: str = "application/octet-stream",
    ) -> Tuple[int, Dict[str, str], bytes]:
        wire = self._compress(payload_bytes) if compress else payload_bytes
        headers: Dict[str, str] = {"Content-Type": content_type}
        if include_header:
            headers["anki-sync"] = (
                header_override if header_override is not None else self._anki_sync_header()
            )
        status, resp_headers, raw_resp = raw_http_request(
            self.host, self.port, "POST", endpoint, headers=headers, body=wire
        )
        return status, resp_headers, self._decode_response(raw_resp)

    def post_json(
        self,
        endpoint: str,
        payload: Any,
        *,
        compress: bool = True,
        header_override: Optional[str] = None,
        include_header: bool = True,
    ) -> Tuple[int, Dict[str, str], Any]:
        raw = json.dumps(payload).encode("utf-8")
        status, resp_headers, decoded = self.post_raw(
            endpoint,
            raw,
            compress=compress,
            header_override=header_override,
            include_header=include_header,
        )
        text = decoded.decode("utf-8", "replace")
        try:
            parsed = json.loads(text)
        except json.JSONDecodeError:
            parsed = text
        return status, resp_headers, parsed

    def host_key(self, username: str, password: str, *, compress: bool = True) -> Tuple[int, Any]:
        status, _, body = self.post_json(
            "/sync/hostKey",
            {"u": username, "p": password},
            compress=compress,
        )
        if status == 200 and isinstance(body, dict) and isinstance(body.get("key"), str):
            self.hkey = body["key"]
        return status, body

    def meta(self, client_meta: Dict[str, Any]) -> Tuple[int, Any]:
        status, _, body = self.post_json("/sync/meta", client_meta)
        return status, body

    def start(self, payload: Optional[Dict[str, Any]] = None) -> Tuple[int, Any]:
        status, _, body = self.post_json("/sync/start", payload or {})
        if status == 200 and isinstance(body, dict) and isinstance(body.get("s"), str):
            self.session = body["s"]
        return status, body

    def apply_graves(self, graves: Dict[str, Any]) -> Tuple[int, Any]:
        status, _, body = self.post_json("/sync/applyGraves", graves)
        return status, body

    def apply_changes(self, changes: Dict[str, Any]) -> Tuple[int, Any]:
        status, _, body = self.post_json("/sync/applyChanges", changes)
        return status, body

    def chunk(self, cursor: Optional[Dict[str, Any]] = None) -> Tuple[int, Any]:
        status, _, body = self.post_json("/sync/chunk", cursor or {})
        return status, body

    def apply_chunk(self, chunk_data: Dict[str, Any]) -> Tuple[int, Any]:
        status, _, body = self.post_json("/sync/applyChunk", chunk_data)
        return status, body

    def sanity_check2(self, counts: Dict[str, Any]) -> Tuple[int, Any]:
        status, _, body = self.post_json("/sync/sanityCheck2", counts)
        return status, body

    def finish(self) -> Tuple[int, Any]:
        status, _, body = self.post_json("/sync/finish", {})
        return status, body

    def abort(self) -> Tuple[int, Any]:
        status, _, body = self.post_json("/sync/abort", {})
        return status, body

    def download(self) -> Tuple[int, bytes]:
        status, _, body = self.post_raw("/sync/download", b"{}")
        return status, body

    def upload(self, sqlite_bytes: bytes) -> Tuple[int, bytes]:
        status, _, body = self.post_raw("/sync/upload", sqlite_bytes)
        return status, body

    def msync_begin(self) -> Tuple[int, Any]:
        status, _, body = self.post_json("/msync/begin", {})
        return status, body

    def msync_media_changes(self, last_usn: int) -> Tuple[int, Any]:
        status, _, body = self.post_json("/msync/mediaChanges", {"last_usn": last_usn})
        return status, body

    def msync_upload_changes(self, zip_bytes: bytes) -> Tuple[int, Any]:
        status, _, body = self.post_raw("/msync/uploadChanges", zip_bytes, compress=False)
        text = body.decode("utf-8", "replace")
        try:
            return status, json.loads(text)
        except json.JSONDecodeError:
            return status, text

    def msync_download_files(self, filenames: Sequence[str]) -> Tuple[int, bytes]:
        status, _, body = self.post_raw(
            "/msync/downloadFiles",
            json.dumps({"files": list(filenames)}).encode("utf-8"),
            compress=True,
        )
        return status, body

    def msync_media_sanity(self, local_count_or_payload: Any) -> Tuple[int, Any]:
        status, _, body = self.post_json("/msync/mediaSanity", local_count_or_payload)
        return status, body
