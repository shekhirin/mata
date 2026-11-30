//! Parses every recognised vocab note of a real collection and requires full coverage.
//!
//! Personal collections are never committed, so this runs only when
//! `MATA_VOCAB_CORPUS` names a directory holding a `collection.anki2` copy:
//!
//! ```sh
//! MATA_VOCAB_CORPUS=output/corpus cargo test -p mata-core --test vocab_corpus -- --ignored
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;

use mata_core::vocab::{VocabNotetype, parse_note};
use mata_core::{Collection, DeterministicClock, MataResult};

#[test]
#[ignore = "needs MATA_VOCAB_CORPUS"]
fn every_vocab_note_parses_fully() -> MataResult<()> {
    let Some(dir) = std::env::var_os("MATA_VOCAB_CORPUS").map(PathBuf::from) else {
        return Ok(());
    };
    let clock = DeterministicClock::new(1_700_000_000_000);
    // A scratch sidecar keeps the corpus directory untouched.
    let sidecar = std::env::temp_dir().join(format!("mata-vocab-corpus-{}.db", std::process::id()));
    let col = Collection::open_files(&dir.join("collection.anki2"), &sidecar, &clock)?;
    let mut parsed = 0usize;
    let mut unparsed: BTreeMap<String, usize> = BTreeMap::new();
    for notetype in col.list_notetypes()? {
        let Some(kind) = VocabNotetype::recognise(&notetype.name, &notetype.fields) else {
            continue;
        };
        for id in col.find_notes(&format!("mid:{}", notetype.id), &clock)? {
            let Some(note) = col.get_note(id)? else {
                continue;
            };
            let model = parse_note(kind, &notetype.fields, &note.fields);
            // Parsing is pure: the same fields always give the same model.
            assert_eq!(model, parse_note(kind, &notetype.fields, &note.fields));
            for item in model.unparsed {
                *unparsed
                    .entry(format!(
                        "{} / {} / {}",
                        notetype.name, item.field, item.what
                    ))
                    .or_default() += 1;
            }
            parsed += 1;
        }
    }
    drop(col);
    let _ = std::fs::remove_file(&sidecar);
    eprintln!("parsed {parsed} vocab notes");
    assert!(parsed > 0, "no Kaishi or Lapis notes in the corpus");
    assert!(unparsed.is_empty(), "unparsed content: {unparsed:#?}");
    Ok(())
}
