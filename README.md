<h1 align="center">Mata</h1>

<p align="center">
  <a href="apple/README.md">Apps</a> · <a href="#the-server">Server</a> · <a href="docs/design.md">Design</a> · <a href="docs/engineering.md">How it's built</a>
</p>

Spaced repetition for iPhone and Mac on your existing Anki collection. Native SwiftUI apps, a self-hostable sync server, and AnkiConnect for Yomitan, on one Rust core.

<p align="center">
  <img src="docs/screenshots/ios-today.png" width="19%" alt="Today: cards due across decks, and the decks under it">
  <img src="docs/screenshots/ios-deck.png" width="19%" alt="A deck page with what is due and its Study button">
  <img src="docs/screenshots/ios-stats.png" width="19%" alt="A deck's statistics: today's due cards against Good answers, and its review heatmap and streak">
  <img src="docs/screenshots/ios-answer.png" width="19%" alt="A Kaishi vocabulary card answered, with furigana and an example sentence">
  <img src="docs/screenshots/ios-answer-dark.png" width="19%" alt="The same card in dark mode">
</p>
<p align="center">
  <img src="docs/screenshots/macos-deck.png" width="49%" alt="The Mac app: deck sidebar and deck overview, scheduler running on Metal">
  <img src="docs/screenshots/macos-study.png" width="49%" alt="Studying on the Mac, with keyboard hints under the answer buttons">
</p>

- **Still Anki.** `collection.anki2` stays plain Schema v18 and syncs with AnkiWeb, `anki-sync-server` or `mata-server`. Anki desktop, AnkiDroid and AnkiMobile share it the whole time. What Mata adds lives next to it: note history, sync-conflict records, field schema ops, a search index and more in `collection.mata`, and RWKV states and undo in `mata_state.db`. Against Anki servers, Mata syncs in Anki's format, merging concurrent edits field by field instead of dropping the older one. Against `mata-server` it also exchanges the Mata layer, so history and study days sync and adding a field needs no full sync.
- **Native cards.** Kaishi 1.5k, Lapis, Basic and Cloze draw furigana, pitch and frequency in SwiftUI. Any other note type renders its own template in a sandboxed web view.
- **Neural scheduling.** `anki-rwkv`'s RWKV-Instant puts the cards you are most likely to have forgotten first, scored on the GPU with Metal. Every answer still writes an FSRS-5 due date for other Anki clients.
- **Yomitan.** The Mac app serves AnkiConnect on `127.0.0.1:8765`, and the server can serve one headless, so a browser mines into the collection with no app open.
- **Checked against the real thing.** Sync, `.apkg`, templates, search and AnkiConnect are differentially tested against upstream Anki and the AnkiConnect add-on, and every invariant has a seeded simulation with a canary that proves it can fail.

## The apps

Mata is on internal TestFlight for now. To build the iPhone and Mac apps yourself, see [`apple/README.md`](apple/README.md).

## The server

```sh
nix build .#mata-server    # or: cargo build --release -p mata-server
echo 'a password' | mata-server user add alice --data-dir /var/lib/mata
mata-server --bind 0.0.0.0:8080 --data-dir /var/lib/mata
```

Point Anki at it under *Preferences → Syncing → Self-hosted sync server*, and the Mata apps in their sync settings. `--ankiconnect` (with `--ankiconnect-user`, optionally `--ankiconnect-api-key`) serves a headless AnkiConnect next to it, and `nix build .#mata-server-image` builds the same binary as an OCI image.

To back a user up to AnkiWeb, give the server that account once. Only its login token is kept:

```sh
printf '%s\n%s\n' you@example.com 'ankiweb password' | mata-server backup set alice --data-dir /var/lib/mata
```

The server then uploads the collection and mirrors media one way, daily by default (`--backup-interval SECS`), and keeps dated local snapshots (the collection and its Mata layer) under `users/alice/backups`; with the server stopped, `mata-server backup restore alice SNAPSHOT` puts one back and has every device full sync. A snapshot that empties the collection, loses reviews, or drops more than `--backup-max-shrink` percent (default 10) of its notes or cards waits for `mata-server backup resolve`, or for approval in the apps.

Logs go to stderr, filtered by `RUST_LOG` (default `info`); `--log-format json` writes one object per line with the trace and span ids. `--metrics-bind ADDR` serves Prometheus metrics (requests, durations, sync worker queueing, AnkiConnect actions, backups) at `/metrics` on a separate listener, and setting `OTEL_EXPORTER_OTLP_ENDPOINT` exports traces over OTLP/HTTP. `mata-server --help` lists the rest.

## Development

Tooling is pinned in `flake.nix`:

```sh
nix develop
scripts/fetch-oracles      # once, with network: upstream Anki, AnkiConnect and the anki-rwkv model
scripts/check              # build and test what you touched; ends in GREEN or RED
```

The RWKV model is compiled in from the oracle checkout, so `fetch-oracles` runs before anything that builds the scheduler. [Design](docs/design.md) covers the scheduler and the crate layout, and [How it's built](docs/engineering.md) covers the simulation, differential testing and the agents that write most of the code.

## License

MIT or Apache-2.0, at your option.
