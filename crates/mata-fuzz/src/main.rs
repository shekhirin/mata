fn main() {
    println!(
        "mata-fuzz harness ready (schema v{}, sync v{})",
        mata_core::ANKI_SCHEMA_VERSION,
        mata_sync::ANKI_SYNC_PROTOCOL_VERSION,
    );
}
