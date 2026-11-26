"""Raw HTTP/1.1 client for AnkiConnect (CORS/PNA + JSON-RPC) and Sync v11 / Media Sync."""

from __future__ import annotations

import http.client
import json
import os
from typing import Any, Callable, Dict, List, Optional, Sequence, Tuple

from e2e.lib.fixtures import ZSTD_MAGIC, encode_zstd_raw_frame
from e2e.lib.oracles import compute_anki_csum, strip_html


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


# Upstream Anki serialises sync rows positionally; these are the field orders.
NOTE_FIELDS = ("id", "guid", "mid", "mod_secs", "usn", "tags", "flds", "sfld", "csum", "flags", "data")
CARD_FIELDS = (
    "id", "nid", "did", "ord", "mod_secs", "usn", "card_type", "queue", "due", "ivl",
    "factor", "reps", "lapses", "left", "odue", "odid", "flags", "data",
)
REVLOG_FIELDS = ("id", "cid", "usn", "ease", "ivl", "last_ivl", "factor", "time_ms", "rev_type")
SANITY_FIELDS = ("due_counts", "cards", "notes", "revlog", "graves", "notetypes", "decks", "deck_config")


def _row_to_wire(row: Any, fields: Sequence[str], defaults: Dict[str, Any]) -> List[Any]:
    if isinstance(row, (list, tuple)):
        return list(row)
    return [row.get(name, defaults.get(name, 0)) for name in fields]


def chunk_to_wire(chunk: Dict[str, Any]) -> Dict[str, Any]:
    """Named row dicts -> upstream `Chunk` (empty lists omitted, as upstream does)."""
    out: Dict[str, Any] = {"done": bool(chunk.get("done", False))}
    # Upstream sends a note's sort field and checksum empty; receivers derive them.
    note_defaults = {"sfld": "", "csum": "", "flags": 0, "data": "", "tags": ""}
    for key, fields, defaults in (
        ("revlog", REVLOG_FIELDS, {"rev_type": 0}),
        ("cards", CARD_FIELDS, {"data": ""}),
        ("notes", NOTE_FIELDS, note_defaults),
    ):
        rows = chunk.get(key) or []
        if rows:
            wire_rows = [_row_to_wire(r, fields, defaults) for r in rows]
            if key == "notes":
                for r in wire_rows:
                    r[7], r[8] = "", ""
            out[key] = wire_rows
    return out


def chunk_from_wire(chunk: Dict[str, Any]) -> Dict[str, Any]:
    out: Dict[str, Any] = {"done": bool(chunk.get("done", False))}
    for key, fields in (("revlog", REVLOG_FIELDS), ("cards", CARD_FIELDS), ("notes", NOTE_FIELDS)):
        out[key] = [dict(zip(fields, row)) if isinstance(row, list) else row for row in chunk.get(key, [])]
    # Upstream sends a note's sort field and checksum empty; the receiver derives
    # them from the first field, as upstream's `prepare_for_update` does.
    for note in out["notes"]:
        first = str(note.get("flds", "")).split("\x1f")[0]
        note["sfld"] = strip_html(first)
        note["csum"] = compute_anki_csum(first)
    return out


def graves_to_wire(graves: Dict[str, Any]) -> Dict[str, Any]:
    return {k: list(graves.get(k, [])) for k in ("cards", "decks", "notes")}


def sanity_counts_to_wire(counts: Any) -> List[Any]:
    """`[[new, learn, review], cards, notes, revlog, graves, models, decks, deck_config]`."""
    if isinstance(counts, (list, tuple)):
        return list(counts)
    out = [list(counts.get("due_counts", [0, 0, 0]))]
    for name in SANITY_FIELDS[1:]:
        out.append(counts.get(name, counts.get("models", 0) if name == "notetypes" else 0))
    return out


def sanity_counts_from_wire(counts: Any) -> Dict[str, Any]:
    if isinstance(counts, list):
        return dict(zip(SANITY_FIELDS, counts))
    return counts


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

    def meta(self, client_meta: Optional[Dict[str, Any]] = None) -> Tuple[int, Any]:
        """Upstream `MetaRequest` is `{v, cv}`; extra keys are ignored by servers."""
        payload = {"v": self.protocol_ver, "cv": self.client_ver}
        payload.update(client_meta or {})
        status, _, body = self.post_json("/sync/meta", payload)
        return status, body

    def start(self, payload: Optional[Dict[str, Any]] = None) -> Tuple[int, Any]:
        """Opens a session under a fresh client-chosen key, as upstream clients do.

        Accepts the legacy `min_usn`/`usn` spellings for convenience; the wire
        request is always `{minUsn, lnewer[, graves]}`. Returns the server graves.
        """
        payload = dict(payload or {})
        self.session = os.urandom(8).hex()
        wire: Dict[str, Any] = {
            "minUsn": payload.pop("minUsn", payload.pop("min_usn", payload.pop("usn", 0))),
            "lnewer": bool(payload.pop("lnewer", False)),
        }
        if "graves" in payload:
            wire["graves"] = payload.pop("graves")
        wire.update(payload)
        status, _, body = self.post_json("/sync/start", wire)
        return status, body

    def apply_graves(self, graves: Dict[str, Any]) -> Tuple[int, Any]:
        wire = graves if "chunk" in graves else {"chunk": graves_to_wire(graves)}
        status, _, body = self.post_json("/sync/applyGraves", wire)
        return status, body

    def apply_changes(self, changes: Dict[str, Any]) -> Tuple[int, Any]:
        """`changes` is upstream's `UnchunkedChanges` (`{models, decks: [decks, dconf], tags}`)."""
        wire = changes if "changes" in changes else {"changes": changes}
        status, _, body = self.post_json("/sync/applyChanges", wire)
        return status, body

    def chunk(self, cursor: Optional[Dict[str, Any]] = None) -> Tuple[int, Any]:
        """Returns the chunk with its positional rows turned into named dicts."""
        status, _, body = self.post_json("/sync/chunk", cursor or {})
        if status == 200 and isinstance(body, dict):
            body = chunk_from_wire(body)
        return status, body

    def apply_chunk(self, chunk_data: Dict[str, Any]) -> Tuple[int, Any]:
        wire = chunk_data if "chunk" in chunk_data else {"chunk": chunk_to_wire(chunk_data)}
        status, _, body = self.post_json("/sync/applyChunk", wire)
        return status, body

    def sanity_check2(self, counts: Any) -> Tuple[int, Any]:
        wire = counts if isinstance(counts, dict) and "client" in counts else {"client": sanity_counts_to_wire(counts)}
        status, _, body = self.post_json("/sync/sanityCheck2", wire)
        return status, body

    def finish(self) -> Tuple[int, Any]:
        """Upstream answers with the new collection `mod` in milliseconds."""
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
        status, _, body = self.post_json("/msync/mediaChanges", {"lastUsn": last_usn})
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
        payload = (
            {"local": local_count_or_payload}
            if isinstance(local_count_or_payload, int)
            else local_count_or_payload
        )
        status, _, body = self.post_json("/msync/mediaSanity", payload)
        return status, body
