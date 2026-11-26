"""Regenerates the MataMac UI-test fixture deck (synthetic, deterministic).

Run from the repository root:
    python3 apple/MataMac/UITests/Fixtures/make_fixture_apkg.py
"""

from __future__ import annotations

import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT))

from e2e.lib import fixtures  # noqa: E402

DECK_ID = 1_700_000_900_001
OUT = Path(__file__).with_name("uitest-basic.apkg")


def main() -> None:
    # A distinct name: importing a package whose notetype is named like a stock one
    # ("Basic") into a fresh collection currently fails in mata-core (orphaned fields).
    notetype = {**fixtures.default_basic_notetype(), "name": "UITest Basic"}
    notes = [
        {"deck_id": DECK_ID, "notetype_id": notetype["id"], "fields": [front, back], "tags": ["uitest"]}
        for front, back in [("山", "mountain"), ("川", "river"), ("空", "sky")]
    ]
    with tempfile.TemporaryDirectory() as tmp:
        data = fixtures.build_apkg_bytes(
            Path(tmp),
            fmt="anki21",
            seed=4242,
            decks=[(1, "Default"), (DECK_ID, "UITest")],
            notetypes=[notetype],
            notes=notes,
        )
    OUT.write_bytes(data)
    print(f"wrote {OUT} ({len(data)} bytes)")


if __name__ == "__main__":
    main()
