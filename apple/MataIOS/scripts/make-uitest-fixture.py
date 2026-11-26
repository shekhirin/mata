"""Regenerates UITests/Fixtures/uitest-basic.apkg (synthetic; no personal data).

The package is exported by mata-core itself (via the e2e driver) so it carries real deck
options, like a package exported from Anki. Run from the repo root inside `nix develop`
(the driver must build with the Nix toolchain, so not via `xcode-run`):

    /Library/Developer/CommandLineTools/usr/bin/python3 apple/MataIOS/scripts/make-uitest-fixture.py
"""
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT))
from e2e.lib import driver_client  # noqa: E402

CLOCK_MS = 1_700_000_000_000
FEATURES = ("core-api",)


def core(subcommand, payload):
    return driver_client.call_json(subcommand, payload, features=FEATURES)["result"]


with tempfile.TemporaryDirectory() as work:
    work = Path(work)
    paths = {"anki_db_path": str(work / "collection.anki2"), "sidecar_db_path": str(work / "mata_state.db")}
    core("core-init-open", {**paths, "clock_ms": CLOCK_MS})
    deck = core("core-crud-note", {"op": "create_deck", **paths, "name": "iOS UI Test", "clock_ms": CLOCK_MS})
    # Not "Basic": importing a notetype whose name matches an existing notetype with a
    # different id is a separate case; this fixture covers the plain import path.
    nt = core("core-crud-note", {
        "op": "create_notetype", **paths, "name": "Mata UI Test",
        "fields": ["Front", "Back"],
        "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{FrontSide}}<hr id=answer>{{Back}}"}],
        "clock_ms": CLOCK_MS,
    })
    for i, (front, back) in enumerate([("猫", "cat"), ("犬", "dog"), ("山", "mountain")]):
        core("core-crud-note", {
            "op": "add_note", **paths, "deck_id": int(deck["id"]), "notetype_id": int(nt["id"]),
            "fields": [front, back], "tags": ["uitest"], "allow_duplicate": False,
            "clock_ms": CLOCK_MS + i, "rng_seed": 100 + i,
        })
    media = work / "media"
    media.mkdir()
    out = ROOT / "apple/MataIOS/UITests/Fixtures/uitest-basic.apkg"
    core("core-export-apkg", {
        **paths, "media_dir": str(media), "out_apkg_path": str(out), "format": "anki21", "clock_ms": CLOCK_MS,
    })
print(f"wrote {out} ({out.stat().st_size} bytes)")
