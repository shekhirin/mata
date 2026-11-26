"""Authoritative independent opaque-box oracles for Mata E2E tests."""

from __future__ import annotations

import hashlib
import html
import math
from pathlib import Path
import re
import sqlite3
from typing import Any, Dict, List, Optional, Sequence, Tuple


ANKI_SCHEMA_VERSION = 18

SCHEMA_V18_TABLES: Dict[str, Tuple[str, ...]] = {
    "cards": (
        "id",
        "nid",
        "did",
        "ord",
        "mod",
        "usn",
        "type",
        "queue",
        "due",
        "ivl",
        "factor",
        "reps",
        "lapses",
        "left",
        "odue",
        "odid",
        "flags",
        "data",
    ),
    "col": (
        "id",
        "crt",
        "mod",
        "scm",
        "ver",
        "dty",
        "usn",
        "ls",
        "conf",
        "models",
        "decks",
        "dconf",
        "tags",
    ),
    "config": ("key", "usn", "mtime_secs", "val"),
    "deck_config": ("id", "name", "mtime_secs", "usn", "config"),
    "decks": ("id", "name", "mtime_secs", "usn", "common", "kind"),
    "fields": ("ntid", "ord", "name", "config"),
    "graves": ("oid", "type", "usn"),
    "notes": (
        "id",
        "guid",
        "mid",
        "mod",
        "usn",
        "tags",
        "flds",
        "sfld",
        "csum",
        "flags",
        "data",
    ),
    "notetypes": ("id", "name", "mtime_secs", "usn", "config"),
    "revlog": (
        "id",
        "cid",
        "usn",
        "ease",
        "ivl",
        "lastIvl",
        "factor",
        "time",
        "type",
    ),
    "tags": ("tag", "usn", "collapsed", "config"),
    "templates": ("ntid", "ord", "name", "mtime_secs", "usn", "config"),
}

# Upstream Anki's Schema v18 index set: schema 11's `ix_*` indexes plus the `idx_*`
# indexes its schema 15 and 18 upgrades add. Every real Anki collection has exactly these.
SCHEMA_V18_INDEXES: Tuple[str, ...] = (
    "idx_cards_odid",
    "idx_decks_name",
    "idx_fields_name_ntid",
    "idx_graves_pending",
    "idx_notes_mid",
    "idx_notetypes_name",
    "idx_notetypes_usn",
    "idx_templates_name_ntid",
    "idx_templates_usn",
    "ix_cards_nid",
    "ix_cards_sched",
    "ix_cards_usn",
    "ix_notes_csum",
    "ix_notes_usn",
    "ix_revlog_cid",
    "ix_revlog_usn",
)

# Name columns upstream declares `COLLATE unicase`.
UNICASE_COLUMNS: Tuple[Tuple[str, str], ...] = (
    ("deck_config", "name"),
    ("decks", "name"),
    ("fields", "name"),
    ("notetypes", "name"),
    ("tags", "tag"),
    ("templates", "name"),
)


def unicase_collation(a: str, b: str) -> int:
    """Approximates upstream's `UniCase` ordering (Unicode case-insensitive)."""
    fa, fb = a.casefold(), b.casefold()
    return (fa > fb) - (fa < fb)


def register_anki_collations(conn: sqlite3.Connection) -> sqlite3.Connection:
    """Anki declares name columns `COLLATE unicase`; SQLite refuses to touch their
    indexes on a connection that has not registered it."""
    conn.create_collation("unicase", unicase_collation)
    return conn


def connect_anki(path: Any, **kwargs: Any) -> sqlite3.Connection:
    return register_anki_collations(sqlite3.connect(path, **kwargs))


SIDECAR_TABLES: Tuple[str, ...] = (
    "mata_meta",
    "rwkv_states",
    "undo_checkpoints",
)

# Exact 19-parameter FSRS-5 defaults.
FSRS5_DEFAULT_WEIGHTS: Tuple[float, ...] = (
    0.40255,
    1.18385,
    3.173,
    15.69105,
    7.1949,
    0.5345,
    1.4604,
    0.0046,
    1.54575,
    0.1192,
    1.01925,
    1.9395,
    0.11,
    0.29605,
    2.2698,
    0.2315,
    2.9898,
    0.51655,
    0.6621,
)

FSRS5_DECAY = -0.5
FSRS5_FACTOR = 19.0 / 81.0

# Upstream Anki's sfld/csum normalisation (strip_html_preserving_media_filenames): media
# tags become their padded filename, then comments, style/script blocks and all other tags
# are removed, then entities are decoded. `[sound:...]` is plain text and kept.
_HTML_TAG_RE = re.compile(
    r"(<!--.*?-->)|(<style.*?>.*?</style>)|(<script.*?>.*?</script>)|(<.*?>)",
    re.S | re.I,
)
_MEDIA_TAG_RE = re.compile(
    r"<\b(?:img|audio|video|object|source)\b"
    r"(?:[^>]|\"[^\"]+?\"|'[^']+?')+?"
    r"\b(?:src|data)\b="
    r"(?:\"([^\"]+?)\"[^>]*>|'([^']+?)'[^>]*>|([^ >]+?)(?: [^>]*>|>))",
    re.S | re.I,
)


class OracleAssertionError(AssertionError):
    """Raised when an opaque-box oracle invariant fails."""


def open_sqlite_readonly(db_path: Path) -> sqlite3.Connection:
    resolved = db_path.resolve()
    if not resolved.is_file():
        raise OracleAssertionError(f"SQLite file does not exist: {resolved}")
    return connect_anki(f"file:{resolved}?mode=ro", uri=True)


def assert_schema_v18_pure(
    db_path: Path,
    *,
    require_defaults: bool = False,
    check_indexes: bool = True,
    check_ddl: bool = True,
) -> Dict[str, Any]:
    """Independently inspects SQLite DB and asserts strict Anki Schema v18 purity."""
    conn = open_sqlite_readonly(db_path)
    try:
        tables_rows = conn.execute(
            "SELECT name, sql FROM sqlite_master "
            "WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name"
        ).fetchall()
        actual_tables = [r[0] for r in tables_rows]
        expected_tables = sorted(SCHEMA_V18_TABLES.keys())
        if actual_tables != expected_tables:
            extra = sorted(set(actual_tables) - set(expected_tables))
            missing = sorted(set(expected_tables) - set(actual_tables))
            raise OracleAssertionError(
                f"Schema v18 table mismatch in {db_path}: extra={extra}, missing={missing}"
            )

        if check_ddl:
            ddl_by_table = {name: (sql or "") for name, sql in tables_rows}
            for tbl_name, ddl in ddl_by_table.items():
                # Upstream never declares STRICT; official clients built against older
                # SQLite versions cannot open STRICT tables.
                if re.search(r"\)\s*(WITHOUT\s+ROWID\s*,\s*)?STRICT", ddl, re.IGNORECASE):
                    raise OracleAssertionError(
                        f"Table `{tbl_name}` in {db_path} is declared STRICT, unlike upstream: {ddl!r}"
                    )
            for tbl_name, column in UNICASE_COLUMNS:
                ddl = ddl_by_table.get(tbl_name, "")
                if not re.search(rf"\b{column}\b[^,]*COLLATE\s+unicase", ddl, re.IGNORECASE):
                    raise OracleAssertionError(
                        f"`{tbl_name}.{column}` in {db_path} lacks upstream's COLLATE unicase: {ddl!r}"
                    )

        for tbl_name, expected_cols in SCHEMA_V18_TABLES.items():
            info_rows = conn.execute(f"PRAGMA table_info({tbl_name})").fetchall()
            # SQLite identifiers are case-insensitive; upstream declares `config.KEY`.
            actual_cols = tuple(r[1] for r in info_rows)
            if tuple(c.lower() for c in actual_cols) != tuple(c.lower() for c in expected_cols):
                raise OracleAssertionError(
                    f"Column mismatch on `{tbl_name}` in {db_path}: "
                    f"actual={actual_cols}, expected={expected_cols}"
                )

        if check_indexes:
            idx_rows = conn.execute(
                "SELECT name FROM sqlite_master "
                "WHERE type = 'index' AND name NOT LIKE 'sqlite_autoindex_%' ORDER BY name"
            ).fetchall()
            actual_indexes = tuple(r[0] for r in idx_rows)
            if actual_indexes != SCHEMA_V18_INDEXES:
                raise OracleAssertionError(
                    f"Index mismatch in {db_path}: "
                    f"actual={actual_indexes}, expected={SCHEMA_V18_INDEXES}"
                )

        col_rows = conn.execute("SELECT id, crt, mod, scm, ver, dty, usn, ls FROM col").fetchall()
        if len(col_rows) != 1:
            raise OracleAssertionError(
                f"Expected exactly 1 row in `col` of {db_path}, found {len(col_rows)}"
            )
        col_id, crt, mod_ts, scm, ver, dty, usn, ls = col_rows[0]
        if ver != ANKI_SCHEMA_VERSION:
            raise OracleAssertionError(
                f"Expected col.ver == {ANKI_SCHEMA_VERSION} in {db_path}, got {ver}"
            )

        orphan_cards = conn.execute(
            "SELECT COUNT(*) FROM cards WHERE nid NOT IN (SELECT id FROM notes)"
        ).fetchone()[0]
        if orphan_cards != 0:
            raise OracleAssertionError(
                f"Found {orphan_cards} orphan cards (missing note) in {db_path}"
            )

        missing_deck_cards = conn.execute(
            "SELECT COUNT(*) FROM cards WHERE did NOT IN (SELECT id FROM decks)"
        ).fetchone()[0]
        if missing_deck_cards != 0:
            raise OracleAssertionError(
                f"Found {missing_deck_cards} cards referencing missing deck in {db_path}"
            )

        if require_defaults:
            default_deck = conn.execute(
                "SELECT id, name FROM decks WHERE id = 1"
            ).fetchone()
            if default_deck is None or default_deck[1] != "Default":
                raise OracleAssertionError(
                    f"Missing default deck (id=1, name='Default') in {db_path}: {default_deck!r}"
                )
            default_dconf = conn.execute(
                "SELECT id FROM deck_config WHERE id = 1"
            ).fetchone()
            if default_dconf is None:
                raise OracleAssertionError(
                    f"Missing default deck_config (id=1) in {db_path}"
                )

        note_count = conn.execute("SELECT COUNT(*) FROM notes").fetchone()[0]
        card_count = conn.execute("SELECT COUNT(*) FROM cards").fetchone()[0]
        revlog_count = conn.execute("SELECT COUNT(*) FROM revlog").fetchone()[0]
        grave_count = conn.execute("SELECT COUNT(*) FROM graves").fetchone()[0]

        return {
            "col_id": col_id,
            "crt": crt,
            "mod": mod_ts,
            "scm": scm,
            "ver": ver,
            "dty": dty,
            "usn": usn,
            "ls": ls,
            "notes": note_count,
            "cards": card_count,
            "revlog": revlog_count,
            "graves": grave_count,
        }
    finally:
        conn.close()


def assert_sidecar_isolated(anki_db_path: Path, sidecar_db_path: Path) -> Dict[str, int]:
    """Verifies Anki DB is Schema v18 pure and `mata_state.db` is strictly isolated."""
    if anki_db_path.resolve() == sidecar_db_path.resolve():
        raise OracleAssertionError(
            f"Anki DB and sidecar DB point to same file: {anki_db_path}"
        )

    assert_schema_v18_pure(anki_db_path)

    conn = open_sqlite_readonly(sidecar_db_path)
    try:
        rows = conn.execute(
            "SELECT name FROM sqlite_master "
            "WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name"
        ).fetchall()
        actual = tuple(r[0] for r in rows)
        for required in SIDECAR_TABLES:
            if required not in actual:
                raise OracleAssertionError(
                    f"Sidecar {sidecar_db_path} missing required table `{required}` (found {actual})"
                )
        for forbidden in SCHEMA_V18_TABLES:
            if forbidden in actual:
                raise OracleAssertionError(
                    f"Sidecar {sidecar_db_path} must not contain Anki table `{forbidden}`"
                )
        rwkv_count = conn.execute("SELECT COUNT(*) FROM rwkv_states").fetchone()[0]
        undo_count = conn.execute("SELECT COUNT(*) FROM undo_checkpoints").fetchone()[0]
        meta_count = conn.execute("SELECT COUNT(*) FROM mata_meta").fetchone()[0]
        return {
            "rwkv_states": rwkv_count,
            "undo_checkpoints": undo_count,
            "mata_meta": meta_count,
        }
    finally:
        conn.close()


def strip_html(text: str) -> str:
    """Upstream Anki's field text for `sfld`/`csum`: keeps media filenames and `[sound:]`.

    Entities decode with Python's lenient `html.unescape`; upstream's decoder leaves text
    with a malformed entity untouched, so oracle inputs must only use valid entities.
    """
    with_names = _MEDIA_TAG_RE.sub(lambda m: f" {m.group(1) or m.group(2) or m.group(3)} ", text)
    no_tags = _HTML_TAG_RE.sub("", with_names)
    if "&" not in no_tags:
        return no_tags
    return html.unescape(no_tags).replace("\xa0", " ")


def compute_anki_csum(sfld: str) -> int:
    """Official Anki `csum`: unsigned 32-bit int of first 8 hex chars of SHA-1(strip_html(sfld))."""
    cleaned = strip_html(sfld)
    digest = hashlib.sha1(cleaned.encode("utf-8")).hexdigest()
    return int(digest[:8], 16)


def fsrs5_retrievability(elapsed_days: float, stability: float) -> float:
    """FSRS-5 power-law forgetting curve: R(t, S) = (1 + (19/81)*(t/S))^(-0.5)."""
    if stability <= 0.0:
        raise ValueError(f"stability must be positive, got {stability}")
    if elapsed_days <= 0.0:
        return 1.0
    return (1.0 + FSRS5_FACTOR * (elapsed_days / stability)) ** FSRS5_DECAY


def _clamp(val: float, lo: float, hi: float) -> float:
    return max(lo, min(hi, val))


def fsrs5_init_stability(rating: int, weights: Sequence[float] = FSRS5_DEFAULT_WEIGHTS) -> float:
    if rating not in (1, 2, 3, 4):
        raise ValueError(f"rating must be 1..4, got {rating}")
    return max(0.01, float(weights[rating - 1]))


def fsrs5_init_difficulty(rating: int, weights: Sequence[float] = FSRS5_DEFAULT_WEIGHTS) -> float:
    if rating not in (1, 2, 3, 4):
        raise ValueError(f"rating must be 1..4, got {rating}")
    raw = weights[4] - math.exp(weights[5] * (rating - 1)) + 1.0
    return _clamp(raw, 1.0, 10.0)


def fsrs5_next_difficulty(
    difficulty: float,
    rating: int,
    weights: Sequence[float] = FSRS5_DEFAULT_WEIGHTS,
) -> float:
    delta_d = -weights[6] * (rating - 3.0)
    d_next = difficulty + delta_d * ((10.0 - difficulty) / 9.0)
    d0_easy = fsrs5_init_difficulty(4, weights)
    mean_rev = weights[7] * d0_easy + (1.0 - weights[7]) * d_next
    return _clamp(mean_rev, 1.0, 10.0)


def fsrs5_reference_step(
    state: Optional[Tuple[float, float]],
    rating: int,
    elapsed_days: float,
    desired_retention: float = 0.9,
    weights: Sequence[float] = FSRS5_DEFAULT_WEIGHTS,
) -> Dict[str, float]:
    """Exact 19-parameter FSRS-5 transition returning {stability, difficulty, retrievability, interval_days}."""
    if len(weights) != 19:
        raise ValueError(f"FSRS-5 requires 19 weights, got {len(weights)}")
    if rating not in (1, 2, 3, 4):
        raise ValueError(f"rating must be 1..4, got {rating}")
    if not (0.0 < desired_retention < 1.0):
        raise ValueError(f"desired_retention must be in (0, 1), got {desired_retention}")

    if state is None:
        new_s = fsrs5_init_stability(rating, weights)
        new_d = fsrs5_init_difficulty(rating, weights)
        r_now = 1.0
    else:
        s_prev, d_prev = state
        r_now = fsrs5_retrievability(elapsed_days, s_prev)
        new_d = fsrs5_next_difficulty(d_prev, rating, weights)
        if elapsed_days <= 0.0:
            new_s = s_prev * math.exp(weights[17] * (rating - 3.0 + weights[18]))
        elif rating == 1:
            forget_s = (
                weights[11]
                * (d_prev ** (-weights[12]))
                * (((s_prev + 1.0) ** weights[13]) - 1.0)
                * math.exp(weights[14] * (1.0 - r_now))
            )
            new_s = min(s_prev, forget_s)
        else:
            hard_penalty = weights[15] if rating == 2 else 1.0
            easy_bonus = weights[16] if rating == 4 else 1.0
            growth = (
                math.exp(weights[8])
                * (11.0 - d_prev)
                * (s_prev ** (-weights[9]))
                * (math.exp(weights[10] * (1.0 - r_now)) - 1.0)
                * hard_penalty
                * easy_bonus
            )
            new_s = s_prev * (1.0 + growth)
        new_s = max(0.01, new_s)

    interval_days = (new_s / FSRS5_FACTOR) * (
        (desired_retention ** (1.0 / FSRS5_DECAY)) - 1.0
    )
    return {
        "stability": new_s,
        "difficulty": new_d,
        "retrievability": r_now,
        "interval_days": max(1.0, float(round(interval_days))),
        "raw_interval_days": interval_days,
    }


def assert_ankiconnect_ok(status: int, body: Any) -> Any:
    if status != 200:
        raise OracleAssertionError(f"Expected HTTP 200 from AnkiConnect, got {status}: {body!r}")
    if not isinstance(body, dict) or "result" not in body or "error" not in body:
        raise OracleAssertionError(f"Invalid AnkiConnect response envelope: {body!r}")
    if body["error"] is not None:
        raise OracleAssertionError(f"Expected error=null, got error={body['error']!r}")
    return body["result"]


def assert_ankiconnect_error(
    status: int,
    body: Any,
    expected_substr: Optional[str] = None,
) -> str:
    if status != 200:
        raise OracleAssertionError(f"Expected HTTP 200 error envelope from AnkiConnect, got {status}: {body!r}")
    if not isinstance(body, dict) or "result" not in body or "error" not in body:
        raise OracleAssertionError(f"Invalid AnkiConnect error envelope: {body!r}")
    if body["result"] is not None:
        raise OracleAssertionError(f"Expected result=null on error, got {body['result']!r}")
    err = body["error"]
    if not isinstance(err, str) or not err.strip():
        raise OracleAssertionError(f"Expected non-empty error string, got {err!r}")
    if expected_substr and expected_substr.lower() not in err.lower():
        raise OracleAssertionError(
            f"Expected substring {expected_substr!r} in error {err!r}"
        )
    return err


def assert_cors_pna_headers(
    headers: Dict[str, str],
    expected_origin: Optional[str] = None,
) -> None:
    lower = {k.lower(): v for k, v in headers.items()}
    allow_origin = lower.get("access-control-allow-origin")
    if not allow_origin:
        raise OracleAssertionError(f"Missing Access-Control-Allow-Origin in {headers!r}")
    if expected_origin is not None and allow_origin not in ("*", expected_origin):
        raise OracleAssertionError(
            f"Access-Control-Allow-Origin {allow_origin!r} does not allow {expected_origin!r}"
        )
    allow_methods = lower.get("access-control-allow-methods", "")
    for required_method in ("POST", "OPTIONS"):
        if required_method not in allow_methods.upper():
            raise OracleAssertionError(
                f"Access-Control-Allow-Methods missing {required_method}: {allow_methods!r}"
            )
    allow_headers = lower.get("access-control-allow-headers", "")
    if "content-type" not in allow_headers.lower() and "*" not in allow_headers:
        raise OracleAssertionError(
            f"Access-Control-Allow-Headers missing Content-Type: {allow_headers!r}"
        )
    pna = lower.get("access-control-allow-private-network", "").lower()
    if pna != "true":
        raise OracleAssertionError(
            f"Expected Access-Control-Allow-Private-Network: true, got {pna!r}"
        )
