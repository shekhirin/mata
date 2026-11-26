fn main() {
    println!(
        "mata-server v{} (Anki Sync v{}, AnkiConnect v{})",
        env!("CARGO_PKG_VERSION"),
        mata_sync::ANKI_SYNC_PROTOCOL_VERSION,
        mata_ankiconnect::ANKICONNECT_API_VERSION,
    );
}
