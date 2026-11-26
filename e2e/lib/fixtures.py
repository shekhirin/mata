"""Deterministic offline fixture builders for Mata E2E tests (Python 3.9+ stdlib)."""

from __future__ import annotations

import hashlib
import io
import json
from pathlib import Path
import random
import sqlite3
import struct
from typing import Any, Callable, Dict, Iterable, List, Optional, Sequence, Tuple
import zipfile

from e2e.lib.oracles import ANKI_SCHEMA_VERSION, compute_anki_csum, connect_anki


ZSTD_MAGIC = b"\x28\xb5\x2f\xfd"
ZSTD_MAX_RAW_BLOCK = 128 * 1024  # RFC 8878 Section 3.1.1.2

# Upstream Anki's Schema v18 layout: schema11.sql plus the 14/15/17/18 upgrade
# scripts, which is how Anki itself creates a collection.
SCHEMA_V18_DDL = """
CREATE TABLE col (
  id integer PRIMARY KEY,
  crt integer NOT NULL,
  mod integer NOT NULL,
  scm integer NOT NULL,
  ver integer NOT NULL,
  dty integer NOT NULL,
  usn integer NOT NULL,
  ls integer NOT NULL,
  conf text NOT NULL,
  models text NOT NULL,
  decks text NOT NULL,
  dconf text NOT NULL,
  tags text NOT NULL
);
CREATE TABLE notes (
  id integer PRIMARY KEY,
  guid text NOT NULL,
  mid integer NOT NULL,
  mod integer NOT NULL,
  usn integer NOT NULL,
  tags text NOT NULL,
  flds text NOT NULL,
  sfld integer NOT NULL,
  csum integer NOT NULL,
  flags integer NOT NULL,
  data text NOT NULL
);
CREATE TABLE cards (
  id integer PRIMARY KEY,
  nid integer NOT NULL,
  did integer NOT NULL,
  ord integer NOT NULL,
  mod integer NOT NULL,
  usn integer NOT NULL,
  type integer NOT NULL,
  queue integer NOT NULL,
  due integer NOT NULL,
  ivl integer NOT NULL,
  factor integer NOT NULL,
  reps integer NOT NULL,
  lapses integer NOT NULL,
  left integer NOT NULL,
  odue integer NOT NULL,
  odid integer NOT NULL,
  flags integer NOT NULL,
  data text NOT NULL
);
CREATE TABLE revlog (
  id integer PRIMARY KEY,
  cid integer NOT NULL,
  usn integer NOT NULL,
  ease integer NOT NULL,
  ivl integer NOT NULL,
  lastIvl integer NOT NULL,
  factor integer NOT NULL,
  time integer NOT NULL,
  type integer NOT NULL
);
CREATE INDEX ix_notes_usn ON notes (usn);
CREATE INDEX ix_cards_usn ON cards (usn);
CREATE INDEX ix_revlog_usn ON revlog (usn);
CREATE INDEX ix_cards_nid ON cards (nid);
CREATE INDEX ix_cards_sched ON cards (did, queue, due);
CREATE INDEX ix_revlog_cid ON revlog (cid);
CREATE INDEX ix_notes_csum ON notes (csum);
CREATE TABLE deck_config (
  id integer PRIMARY KEY NOT NULL,
  name text NOT NULL COLLATE unicase,
  mtime_secs integer NOT NULL,
  usn integer NOT NULL,
  config blob NOT NULL
);
CREATE TABLE config (
  KEY text NOT NULL PRIMARY KEY,
  usn integer NOT NULL,
  mtime_secs integer NOT NULL,
  val blob NOT NULL
) without rowid;
CREATE TABLE fields (
  ntid integer NOT NULL,
  ord integer NOT NULL,
  name text NOT NULL COLLATE unicase,
  config blob NOT NULL,
  PRIMARY KEY (ntid, ord)
) without rowid;
CREATE UNIQUE INDEX idx_fields_name_ntid ON fields (name, ntid);
CREATE TABLE templates (
  ntid integer NOT NULL,
  ord integer NOT NULL,
  name text NOT NULL COLLATE unicase,
  mtime_secs integer NOT NULL,
  usn integer NOT NULL,
  config blob NOT NULL,
  PRIMARY KEY (ntid, ord)
) without rowid;
CREATE UNIQUE INDEX idx_templates_name_ntid ON templates (name, ntid);
CREATE INDEX idx_templates_usn ON templates (usn);
CREATE TABLE notetypes (
  id integer NOT NULL PRIMARY KEY,
  name text NOT NULL COLLATE unicase,
  mtime_secs integer NOT NULL,
  usn integer NOT NULL,
  config blob NOT NULL
);
CREATE UNIQUE INDEX idx_notetypes_name ON notetypes (name);
CREATE INDEX idx_notetypes_usn ON notetypes (usn);
CREATE TABLE decks (
  id integer PRIMARY KEY NOT NULL,
  name text NOT NULL COLLATE unicase,
  mtime_secs integer NOT NULL,
  usn integer NOT NULL,
  common blob NOT NULL,
  kind blob NOT NULL
);
CREATE UNIQUE INDEX idx_decks_name ON decks (name);
CREATE INDEX idx_notes_mid ON notes (mid);
CREATE INDEX idx_cards_odid ON cards (odid)
WHERE odid != 0;
CREATE TABLE tags (
  tag text NOT NULL PRIMARY KEY COLLATE unicase,
  usn integer NOT NULL,
  collapsed boolean NOT NULL,
  config blob NULL
) without rowid;
CREATE TABLE graves (
  oid integer NOT NULL,
  type integer NOT NULL,
  usn integer NOT NULL,
  PRIMARY KEY (oid, type)
) WITHOUT ROWID;
CREATE INDEX idx_graves_pending ON graves (usn);
"""

_BASE91_CHARS = (
    "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"
    "!#$%&()*+,-./:;<=>?@[]^_`{|}~"
)


def encode_zstd_raw_frame(data: bytes) -> bytes:
    """Pure-Python RFC 8878 Zstandard raw-block frame encoder (0..4GiB payloads)."""
    out = bytearray()
    out.extend(ZSTD_MAGIC)
    # Single_Segment_flag=1 (0x20) + Frame_Content_Size_flag=2 (0x80) => 4-byte FCS
    out.append(0xA0)
    out.extend(struct.pack("<I", len(data)))

    if not data:
        # Last_Block=1, Block_Type=0 (Raw), Block_Size=0
        header = 1
        out.extend(struct.pack("<I", header)[:3])
        return bytes(out)

    offset = 0
    total = len(data)
    while offset < total:
        end = min(offset + ZSTD_MAX_RAW_BLOCK, total)
        chunk = data[offset:end]
        is_last = 1 if end == total else 0
        header = (len(chunk) << 3) | (0 << 1) | is_last
        out.extend(struct.pack("<I", header)[:3])
        out.extend(chunk)
        offset = end

    return bytes(out)


def encode_varint(value: int) -> bytes:
    if value < 0:
        raise ValueError(f"proto3 unsigned varint requires >= 0, got {value}")
    buf = bytearray()
    v = value
    while True:
        byte = v & 0x7F
        v >>= 7
        if v:
            buf.append(byte | 0x80)
        else:
            buf.append(byte)
            break
    return bytes(buf)


def decode_varint(buf: bytes, offset: int = 0) -> Tuple[int, int]:
    result = 0
    shift = 0
    pos = offset
    while pos < len(buf):
        b = buf[pos]
        pos += 1
        result |= (b & 0x7F) << shift
        if not (b & 0x80):
            return result, pos
        shift += 7
        if shift > 63:
            raise ValueError("varint overflow (> 64 bits)")
    raise ValueError("truncated varint")


def _encode_proto_bytes_field(field_num: int, payload: bytes) -> bytes:
    tag = encode_varint((field_num << 3) | 2)
    return tag + encode_varint(len(payload)) + payload


def _encode_proto_string_field(field_num: int, value: str) -> bytes:
    return _encode_proto_bytes_field(field_num, value.encode("utf-8")) if value else b""


def encode_template_config(qfmt: str, afmt: str) -> bytes:
    """`Notetype.Template.Config` with q_format (1) and a_format (2)."""
    return _encode_proto_string_field(1, qfmt) + _encode_proto_string_field(2, afmt)


# `Deck.KindContainer { normal: Normal { config_id: 1 } }`.
NORMAL_DECK_KIND_DEFAULT_CONF = b"\x0a\x02\x08\x01"


def native_deck_name(human: str) -> str:
    """Schema v18 stores deck names with \x1f between components."""
    return "\x1f".join(part.strip() or "blank" for part in human.split("::"))


def encode_package_metadata(version: int = 3, extra_bytes: bytes = b"") -> bytes:
    """Encodes proto3 `PackageMetadata { Version version = 1; }`."""
    out = encode_varint((1 << 3) | 0) + encode_varint(version)
    return out + extra_bytes


def decode_package_metadata(data: bytes) -> Dict[str, Any]:
    pos = 0
    version = 0
    unknown_fields: List[int] = []
    while pos < len(data):
        tag, pos = decode_varint(data, pos)
        field_num = tag >> 3
        wire_type = tag & 0x7
        if field_num == 1:
            if wire_type != 0:
                raise ValueError(f"PackageMetadata.version expected wire_type 0, got {wire_type}")
            version, pos = decode_varint(data, pos)
        else:
            unknown_fields.append(field_num)
            if wire_type == 0:
                _, pos = decode_varint(data, pos)
            elif wire_type == 1:
                pos += 8
            elif wire_type == 2:
                length, pos = decode_varint(data, pos)
                pos += length
            elif wire_type == 5:
                pos += 4
            else:
                raise ValueError(f"unsupported wire_type {wire_type}")
            if pos > len(data):
                raise ValueError("truncated unknown field")
    return {"version": version, "unknown_fields": unknown_fields}


def encode_media_entry(
    name: str,
    size: int,
    sha1: bytes,
    legacy_zip_filename: Optional[str] = None,
) -> bytes:
    buf = bytearray()
    buf.extend(_encode_proto_bytes_field(1, name.encode("utf-8")))
    buf.extend(encode_varint((2 << 3) | 0))
    buf.extend(encode_varint(size))
    buf.extend(_encode_proto_bytes_field(3, sha1))
    if legacy_zip_filename is not None:
        buf.extend(_encode_proto_bytes_field(4, legacy_zip_filename.encode("utf-8")))
    return bytes(buf)


def encode_media_entries(entries: Sequence[Dict[str, Any]]) -> bytes:
    """Encodes proto3 `MediaEntries { repeated MediaEntry entries = 1; }`."""
    buf = bytearray()
    for item in entries:
        data = item.get("data")
        sha1 = item.get("sha1")
        size = item.get("size")
        if data is not None:
            if sha1 is None:
                sha1 = hashlib.sha1(data).digest()
            if size is None:
                size = len(data)
        entry_bytes = encode_media_entry(
            name=item["name"],
            size=int(size),
            sha1=sha1,
            legacy_zip_filename=item.get("legacy_zip_filename"),
        )
        buf.extend(_encode_proto_bytes_field(1, entry_bytes))
    return bytes(buf)


def decode_media_entries(data: bytes) -> List[Dict[str, Any]]:
    pos = 0
    out: List[Dict[str, Any]] = []
    while pos < len(data):
        tag, pos = decode_varint(data, pos)
        field_num = tag >> 3
        wire_type = tag & 0x7
        if field_num == 1:
            if wire_type != 2:
                raise ValueError(f"MediaEntries.entries expected wire_type 2, got {wire_type}")
            length, pos = decode_varint(data, pos)
            if pos + length > len(data):
                raise ValueError("truncated MediaEntry")
            entry_buf = data[pos : pos + length]
            pos += length
            out.append(_decode_single_media_entry(entry_buf))
        else:
            raise ValueError(f"unexpected field {field_num} in MediaEntries")
    return out


def _decode_single_media_entry(buf: bytes) -> Dict[str, Any]:
    pos = 0
    name = ""
    size = 0
    sha1 = b""
    legacy_zip_filename: Optional[str] = None
    while pos < len(buf):
        tag, pos = decode_varint(buf, pos)
        field_num = tag >> 3
        wire_type = tag & 0x7
        if field_num == 1 and wire_type == 2:
            length, pos = decode_varint(buf, pos)
            if pos + length > len(buf):
                raise ValueError("truncated MediaEntry.name")
            name = buf[pos : pos + length].decode("utf-8")
            pos += length
        elif field_num == 2 and wire_type == 0:
            size, pos = decode_varint(buf, pos)
        elif field_num == 3 and wire_type == 2:
            length, pos = decode_varint(buf, pos)
            if pos + length > len(buf):
                raise ValueError("truncated MediaEntry.sha1")
            sha1 = buf[pos : pos + length]
            pos += length
        elif field_num == 4 and wire_type == 2:
            length, pos = decode_varint(buf, pos)
            if pos + length > len(buf):
                raise ValueError("truncated MediaEntry.legacy_zip_filename")
            legacy_zip_filename = buf[pos : pos + length].decode("utf-8")
            pos += length
        else:
            raise ValueError(f"unexpected field={field_num} wire_type={wire_type} in MediaEntry")
    return {
        "name": name,
        "size": size,
        "sha1": sha1,
        "legacy_zip_filename": legacy_zip_filename,
    }


def deterministic_guid(rng: random.Random) -> str:
    return "".join(rng.choice(_BASE91_CHARS) for _ in range(10))


def default_kaishi_notetype(notetype_id: int = 1700000001001) -> Dict[str, Any]:
    return {
        "id": notetype_id,
        "name": "Kaishi 1.5k",
        "fields": [
            "Word",
            "WordReading",
            "WordMeaning",
            "Sentence",
            "SentenceReading",
            "SentenceMeaning",
            "WordAudio",
            "SentenceAudio",
            "Image",
        ],
        "templates": [
            {
                "name": "Recognition",
                "qfmt": "{{Word}}<br>{{furigana:WordReading}}",
                "afmt": "{{FrontSide}}<hr id=answer>{{WordMeaning}}<br>{{Sentence}}{{WordAudio}}{{Image}}",
            }
        ],
    }


def default_lapis_notetype(notetype_id: int = 1700000002001) -> Dict[str, Any]:
    return {
        "id": notetype_id,
        "name": "Lapis",
        "fields": [
            "Expression",
            "ExpressionReading",
            "ExpressionFurigana",
            "Sentence",
            "SentenceAudio",
            "WordAudio",
            "Picture",
            "Glossary",
        ],
        "templates": [
            {
                "name": "Lapis Card",
                "qfmt": "{{Expression}}<br>{{furigana:ExpressionFurigana}}",
                "afmt": "{{FrontSide}}<hr id=answer>{{Glossary}}<br>{{Sentence}}{{SentenceAudio}}{{WordAudio}}{{Picture}}",
            }
        ],
    }


def default_basic_notetype(notetype_id: int = 1700000003001) -> Dict[str, Any]:
    return {
        "id": notetype_id,
        "name": "Basic",
        "fields": ["Front", "Back"],
        "templates": [
            {
                "name": "Card 1",
                "qfmt": "{{Front}}",
                "afmt": "{{FrontSide}}<hr id=answer>{{Back}}",
            }
        ],
    }


def default_cloze_notetype(notetype_id: int = 1700000004001) -> Dict[str, Any]:
    return {
        "id": notetype_id,
        "name": "Cloze",
        "fields": ["Text", "Back Extra"],
        "templates": [
            {
                "name": "Cloze",
                "qfmt": "{{cloze:Text}}",
                "afmt": "{{cloze:Text}}<br>{{Back Extra}}",
            }
        ],
    }


def sample_japanese_notes(profile: str = "kaishi") -> List[Dict[str, Any]]:
    if profile == "kaishi":
        return [
            {
                "fields": [
                    "食べる",
                    "たべる",
                    "to eat",
                    "毎朝パンを食べる。",
                    "まいあさパンをたべる。",
                    "I eat bread every morning.",
                    "[sound:kaishi_taberu.mp3]",
                    "[sound:kaishi_taberu_sent.mp3]",
                    '<img src="kaishi_bread.png">',
                ],
                "tags": ["Kaishi", "JLPT::N5", "verb"],
            },
            {
                "fields": [
                    "飲む",
                    "のむ",
                    "to drink",
                    "水を飲む。",
                    "みずをのむ。",
                    "I drink water.",
                    "[sound:kaishi_nomu.mp3]",
                    "",
                    "",
                ],
                "tags": ["Kaishi", "JLPT::N5", "verb"],
            },
            {
                "fields": [
                    "本",
                    "ほん",
                    "book",
                    "図書館で本を読む。",
                    "としょかんでほんをよむ。",
                    "I read a book at the library.",
                    "",
                    "",
                    "",
                ],
                "tags": ["Kaishi", "JLPT::N5", "noun"],
            },
        ]
    if profile == "lapis":
        return [
            {
                "fields": [
                    "読書",
                    "どくしょ",
                    "読[どく]書[しょ]",
                    "休日は静かなカフェで読書をする。",
                    "[sound:lapis_dokusho_sent.mp3]",
                    "[sound:lapis_dokusho.mp3]",
                    '<img src="lapis_cafe.webp">',
                    "reading (a book)",
                ],
                "tags": ["Lapis", "HoshiReader", "JLPT::N3"],
            },
            {
                "fields": [
                    "曖昧",
                    "あいまい",
                    "曖[あい]昧[まい]",
                    "返事が曖昧だった。",
                    "",
                    "[sound:lapis_aimai.mp3]",
                    "",
                    "vague; ambiguous",
                ],
                "tags": ["Lapis", "Yomitan", "JLPT::N1"],
            },
        ]
    raise ValueError(f"unknown sample profile: {profile}")


def build_schema_v18_sqlite_bytes(
    db_path: Path,
    *,
    seed: int = 1001,
    clock_ms: int = 1_700_000_000_000,
    decks: Optional[Sequence[Tuple[int, str]]] = None,
    notetypes: Optional[Sequence[Dict[str, Any]]] = None,
    notes: Optional[Sequence[Dict[str, Any]]] = None,
    include_revlog: bool = False,
    include_graves: bool = False,
) -> bytes:
    """Builds a deterministic Schema v18 SQLite database at `db_path` and returns its bytes."""
    if db_path.exists():
        db_path.unlink()
    db_path.parent.mkdir(parents=True, exist_ok=True)

    rng = random.Random(seed)
    clock_secs = clock_ms // 1000
    next_id = clock_ms

    def alloc_id() -> int:
        nonlocal next_id
        next_id += 1
        return next_id

    deck_list = list(decks) if decks is not None else [(1, "Default"), (1700000000101, "Japanese::Kaishi")]
    if not any(d[0] == 1 for d in deck_list):
        deck_list.insert(0, (1, "Default"))

    nt_list = list(notetypes) if notetypes is not None else [default_kaishi_notetype()]
    default_nt = nt_list[0]

    if notes is None:
        raw_notes = sample_japanese_notes("kaishi")
        note_specs = [
            {
                "deck_id": deck_list[-1][0],
                "notetype_id": default_nt["id"],
                "fields": item["fields"],
                "tags": item["tags"],
            }
            for item in raw_notes
        ]
    else:
        note_specs = list(notes)

    conn = connect_anki(str(db_path))
    try:
        conn.executescript(SCHEMA_V18_DDL)
        conn.execute(
            "INSERT INTO col (id, crt, mod, scm, ver, dty, usn, ls, conf, models, decks, dconf, tags) "
            "VALUES (1, ?, ?, ?, ?, 0, 0, 0, '', '', '', '', '')",
            (clock_secs, clock_ms, clock_ms, ANKI_SCHEMA_VERSION),
        )
        conn.execute(
            "INSERT INTO deck_config (id, name, mtime_secs, usn, config) VALUES (1, 'Default', ?, 0, X'')",
            (clock_secs,),
        )
        for did, dname in deck_list:
            # Native names separate components with \x1f; an empty kind container is invalid.
            conn.execute(
                "INSERT INTO decks (id, name, mtime_secs, usn, common, kind) VALUES (?, ?, ?, 0, X'', ?)",
                (did, native_deck_name(dname), clock_secs, NORMAL_DECK_KIND_DEFAULT_CONF),
            )

        nt_map: Dict[int, Dict[str, Any]] = {}
        for nt in nt_list:
            ntid = int(nt["id"])
            nt_map[ntid] = nt
            conn.execute(
                "INSERT INTO notetypes (id, name, mtime_secs, usn, config) VALUES (?, ?, ?, 0, X'')",
                (ntid, nt["name"], clock_secs),
            )
            for ord_idx, fname in enumerate(nt["fields"]):
                conn.execute(
                    "INSERT INTO fields (ntid, ord, name, config) VALUES (?, ?, ?, X'')",
                    (ntid, ord_idx, fname),
                )
            for ord_idx, tpl in enumerate(nt["templates"]):
                tpl_blob = encode_template_config(tpl.get("qfmt", ""), tpl.get("afmt", ""))
                conn.execute(
                    "INSERT INTO templates (ntid, ord, name, mtime_secs, usn, config) "
                    "VALUES (?, ?, ?, ?, 0, ?)",
                    (ntid, ord_idx, tpl["name"], clock_secs, tpl_blob),
                )

        created_cards: List[int] = []
        for spec in note_specs:
            ntid = int(spec.get("notetype_id", default_nt["id"]))
            did = int(spec.get("deck_id", deck_list[0][0]))
            nt = nt_map[ntid]
            fields = list(spec["fields"])
            if len(fields) != len(nt["fields"]):
                raise ValueError(
                    f"note field count {len(fields)} != notetype `{nt['name']}` ({len(nt['fields'])})"
                )
            tags = [t.strip() for t in spec.get("tags", []) if t.strip()]
            formatted_tags = f" {' '.join(tags)} " if tags else ""
            joined_flds = "\x1f".join(fields)
            sfld = fields[0]
            csum = compute_anki_csum(sfld)
            nid = int(spec.get("id") or alloc_id())
            guid = spec.get("guid") or deterministic_guid(rng)

            conn.execute(
                "INSERT INTO notes (id, guid, mid, mod, usn, tags, flds, sfld, csum, flags, data) "
                "VALUES (?, ?, ?, ?, 0, ?, ?, ?, ?, 0, '')",
                (nid, guid, ntid, clock_secs, formatted_tags, joined_flds, sfld, csum),
            )

            for ord_idx in range(len(nt["templates"])):
                cid = alloc_id()
                created_cards.append(cid)
                card_type = int(spec.get("card_type", 0))
                queue = int(spec.get("queue", 0))
                due = int(spec.get("due", cid))
                ivl = int(spec.get("ivl", 0))
                factor = int(spec.get("factor", 0))
                reps = int(spec.get("reps", 0))
                lapses = int(spec.get("lapses", 0))
                conn.execute(
                    "INSERT INTO cards "
                    "(id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, "
                    "left, odue, odid, flags, data) "
                    "VALUES (?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?, 0, 0, 0, 0, '')",
                    (cid, nid, did, ord_idx, clock_secs, card_type, queue, due, ivl, factor, reps, lapses),
                )

        if include_revlog and created_cards:
            rev_id = alloc_id()
            conn.execute(
                "INSERT INTO revlog (id, cid, usn, ease, ivl, lastIvl, factor, time, type) "
                "VALUES (?, ?, 0, 3, 1, 0, 2500, 4200, 0)",
                (rev_id, created_cards[0]),
            )

        if include_graves:
            conn.execute(
                "INSERT INTO graves (oid, type, usn) VALUES (?, 1, -1)",
                (alloc_id(),),
            )

        conn.commit()
    finally:
        conn.close()

    return db_path.read_bytes()


def build_apkg_bytes(
    work_dir: Path,
    *,
    fmt: str = "anki21b",
    seed: int = 1001,
    clock_ms: Optional[int] = None,
    media_files: Optional[Dict[str, bytes]] = None,
    sparse_media_keys: bool = False,
    raw_media_in_v3: bool = False,
    include_dummy_anki2: bool = True,
    zstd_compressor: Optional[Callable[[bytes], bytes]] = None,
    decks: Optional[Sequence[Tuple[int, str]]] = None,
    notetypes: Optional[Sequence[Dict[str, Any]]] = None,
    notes: Optional[Sequence[Dict[str, Any]]] = None,
    include_revlog: bool = False,
    include_graves: bool = False,
) -> bytes:
    """Builds a deterministic `.apkg`/`.colpkg` ZIP archive in `anki2`, `anki21`, or `anki21b` (v3)."""
    effective_clock_ms = (
        clock_ms
        if clock_ms is not None
        else 1_700_000_000_000 + ((abs(seed) % 100_000) * 1_000)
    )
    sqlite_path = work_dir / f"_fixture_{seed}_{fmt}.sqlite"
    db_bytes = build_schema_v18_sqlite_bytes(
        sqlite_path,
        seed=seed,
        clock_ms=effective_clock_ms,
        decks=decks,
        notetypes=notetypes,
        notes=notes,
        include_revlog=include_revlog,
        include_graves=include_graves,
    )

    dummy_path = work_dir / f"_dummy_{seed}.sqlite"
    dummy_bytes = b""
    if include_dummy_anki2 and fmt in ("anki21", "anki21b"):
        dummy_bytes = build_schema_v18_sqlite_bytes(
            dummy_path,
            seed=seed + 99999,
            clock_ms=effective_clock_ms + 500,
            decks=[(1, "Default")],
            notetypes=[default_basic_notetype(1700000099001)],
            notes=[
                {
                    "deck_id": 1,
                    "notetype_id": 1700000099001,
                    "fields": ["Please update Anki", "Legacy stub"],
                    "tags": [],
                }
            ],
        )

    compress = zstd_compressor if zstd_compressor is not None else encode_zstd_raw_frame
    media_map = media_files if media_files is not None else {
        "kaishi_taberu.mp3": b"ID3\x03\x00dummy-mp3-taberu",
        "kaishi_bread.png": b"\x89PNG\r\n\x1a\ndummy-png-bread",
    }

    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        if fmt == "anki2":
            zf.writestr("collection.anki2", db_bytes)
            json_map: Dict[str, str] = {}
            for idx, (fname, raw_bytes) in enumerate(sorted(media_map.items())):
                key = str(idx * 3) if sparse_media_keys else str(idx)
                json_map[key] = fname
                zf.writestr(key, raw_bytes)
            zf.writestr("media", json.dumps(json_map, sort_keys=True))
        elif fmt == "anki21":
            zf.writestr("collection.anki21", db_bytes)
            if include_dummy_anki2:
                zf.writestr("collection.anki2", dummy_bytes)
            json_map = {}
            for idx, (fname, raw_bytes) in enumerate(sorted(media_map.items())):
                key = str(idx * 5) if sparse_media_keys else str(idx)
                json_map[key] = fname
                zf.writestr(key, raw_bytes)
            zf.writestr("media", json.dumps(json_map, sort_keys=True))
        elif fmt == "anki21b":
            zf.writestr("meta", encode_package_metadata(3))
            zf.writestr("collection.anki21b", compress(db_bytes))
            if include_dummy_anki2:
                zf.writestr("collection.anki2", dummy_bytes)
            entries_spec: List[Dict[str, Any]] = []
            for idx, (fname, raw_bytes) in enumerate(sorted(media_map.items())):
                zip_key = str(idx)
                entries_spec.append(
                    {
                        "name": fname,
                        "size": len(raw_bytes),
                        "sha1": hashlib.sha1(raw_bytes).digest(),
                        "legacy_zip_filename": zip_key,
                    }
                )
                payload = raw_bytes if raw_media_in_v3 else compress(raw_bytes)
                zf.writestr(zip_key, payload)
            proto_media = encode_media_entries(entries_spec)
            zf.writestr("media", compress(proto_media))
        else:
            raise ValueError(f"unsupported apkg format: {fmt}")

    return buf.getvalue()


def build_corrupt_apkg(kind: str, work_dir: Path) -> bytes:
    """Builds negative/corrupt `.apkg` payloads for Tier 2 boundary tests."""
    if kind == "empty":
        return b""
    if kind == "truncated_zip":
        return b"PK\x03\x04\x14\x00\x00\x00truncated"
    if kind == "missing_collection":
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("media", "{}")
        return buf.getvalue()
    if kind == "traversal_media_json":
        db_bytes = build_schema_v18_sqlite_bytes(work_dir / "_corrupt_trav.sqlite", seed=7)
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("collection.anki21", db_bytes)
            zf.writestr("media", json.dumps({"0": "../../etc/passwd"}))
            zf.writestr("0", b"evil")
        return buf.getvalue()
    if kind == "malformed_media_json":
        db_bytes = build_schema_v18_sqlite_bytes(work_dir / "_corrupt_mjson.sqlite", seed=8)
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("collection.anki21", db_bytes)
            zf.writestr("media", "{not valid json")
        return buf.getvalue()
    if kind == "corrupt_sqlite_header":
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("collection.anki21", b"NOT A SQLITE FILE\x00" * 16)
            zf.writestr("media", "{}")
        return buf.getvalue()
    if kind == "v3_bad_zstd_magic":
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("meta", encode_package_metadata(3))
            zf.writestr("collection.anki21b", b"\x00\x01\x02\x03bad-zstd-frame")
            zf.writestr("media", encode_zstd_raw_frame(b""))
        return buf.getvalue()
    if kind == "v3_missing_anki21b":
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("meta", encode_package_metadata(3))
            zf.writestr("media", encode_zstd_raw_frame(b""))
        return buf.getvalue()
    if kind == "v3_bad_media_sha1":
        db_bytes = build_schema_v18_sqlite_bytes(work_dir / "_corrupt_sha1.sqlite", seed=9)
        raw_media = b"actual-audio-bytes"
        bad_entries = encode_media_entries(
            [
                {
                    "name": "bad.mp3",
                    "size": len(raw_media),
                    "sha1": b"\xaa" * 20,
                    "legacy_zip_filename": "0",
                }
            ]
        )
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("meta", encode_package_metadata(3))
            zf.writestr("collection.anki21b", encode_zstd_raw_frame(db_bytes))
            zf.writestr("media", encode_zstd_raw_frame(bad_entries))
            zf.writestr("0", encode_zstd_raw_frame(raw_media))
        return buf.getvalue()
    raise ValueError(f"unknown corrupt apkg kind: {kind}")


# ---------------------------------------------------------------------------
# Upstream schema 11 JSON, the shape notetypes and decks take in /sync/applyChanges
# ---------------------------------------------------------------------------


def legacy_deck_json(deck_id: int, name: str, *, mtime: int, usn: int = -1, conf: int = 1) -> Dict[str, Any]:
    return {
        "id": deck_id,
        "mod": mtime,
        "name": name,
        "usn": usn,
        "lrnToday": [0, 0],
        "revToday": [0, 0],
        "newToday": [0, 0],
        "timeToday": [0, 0],
        "collapsed": False,
        "browserCollapsed": False,
        "desc": "",
        "dyn": 0,
        "conf": conf,
        "extendNew": 0,
        "extendRev": 0,
    }


def legacy_notetype_json(
    notetype_id: int,
    name: str,
    fields: Sequence[str],
    templates: Sequence[Tuple[str, str, str]],
    *,
    mtime: int,
    usn: int = -1,
    css: str = "",
) -> Dict[str, Any]:
    return {
        "id": notetype_id,
        "name": name,
        "type": 0,
        "mod": mtime,
        "usn": usn,
        "sortf": 0,
        "did": None,
        "tmpls": [
            {"name": tname, "ord": ord_, "qfmt": qfmt, "afmt": afmt, "bqfmt": "", "bafmt": "", "did": None, "bfont": "", "bsize": 0}
            for ord_, (tname, qfmt, afmt) in enumerate(templates)
        ],
        "flds": [
            {"name": fname, "ord": ord_, "sticky": False, "rtl": False, "font": "Arial", "size": 20}
            for ord_, fname in enumerate(fields)
        ],
        "css": css,
        "latexPre": "",
        "latexPost": "",
        "latexsvg": False,
        "req": [],
    }


def legacy_changes(
    *,
    notetypes: Sequence[Dict[str, Any]] = (),
    decks: Sequence[Dict[str, Any]] = (),
    deck_configs: Sequence[Dict[str, Any]] = (),
    tags: Sequence[str] = (),
    config: Optional[Dict[str, Any]] = None,
) -> Dict[str, Any]:
    """Upstream `UnchunkedChanges`: `{models, decks: [decks, dconf], tags[, conf]}`."""
    out: Dict[str, Any] = {"models": list(notetypes), "decks": [list(decks), list(deck_configs)], "tags": list(tags)}
    if config is not None:
        out["conf"] = config
    return out
