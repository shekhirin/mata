//! The JSON the apps decode (`RenderedCard.vocab_json`) must match MataUI's `VocabNote`.
//! This pins the serialization of a note exercising every model type to a fixture that
//! MataUI's tests decode; regenerate with `UPDATE_VOCAB_FIXTURE=1` after a model change.

use std::path::PathBuf;

use mata_core::vocab::{VocabNotetype, parse_note};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../apple/MataUI/Tests/MataUITests/Fixtures/vocab-note.json")
}

#[test]
fn serialized_model_matches_the_app_fixture() {
    let names: Vec<String> = [
        "Expression",
        "ExpressionFurigana",
        "ExpressionReading",
        "ExpressionAudio",
        "MainDefinition",
        "Sentence",
        "SentenceFurigana",
        "SentenceAudio",
        "Picture",
        "IsClickCard",
        "PitchPosition",
        "Frequency",
        "FreqSort",
        "MiscInfo",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let glossary = r##"<ol><li data-dictionary="Jitendex.org [2025-03-31]"><i>(priority form, ★, Jitendex.org [2025-03-31])</i><span><ul lang="ja"><li><span data-sc-code="n" title="noun (common) (futsuumeishi)">noun</span><span title="valid only for these forms and/or readings">〔読書 only〕</span><ol><li data-sc-sense-number="1"><span data-sc-code="uk" title="usually kana">kana</span><ul data-sc-content="glossary"><li>reading</li><li>book reading</li></ul><div data-sc-content="extra-info"><div data-sc-content="example-sentence"><div data-sc-content="example-sentence-a"><ruby>休日<rt>きゅうじつ</rt></ruby>は<span data-sc-content="example-keyword">読書</span>する。</div><div data-sc-content="example-sentence-b">I read on holidays.<span data-sc-content="attribution-footnote">[1]</span></div></div><div data-sc-content="sense-note"><div>Note</div><div>formal</div></div><div data-sc-content="xref"><div><span>See also</span><a href="#">本</a></div><div data-sc-content="xref-glossary">book</div></div><div data-sc-content="antonym"><div><span>Antonym</span><a href="#">執筆</a></div></div></div></li></ol></li><li data-sc-content="forms"><table><tr><th></th><th>読書</th></tr><tr><th>どくしょ</th><td><div title="high priority form">△</div></td></tr></table></li></ul><div data-sc-content="attribution"><a href="https://jmdict/1">JMdict</a> | Tatoeba <a href="https://tatoeba/1">[1]</a></div></span></li></ol>"##;
    let values: Vec<String> = [
        "読書",
        "読[どく]書[しょ]",
        "どくしょ",
        "[sound:w.mp3]",
        glossary,
        "休日は<b>読書</b>する。",
        "休日[きゅうじつ]は<b>読[どく]書[しょ]</b>する。",
        "[sound:s.mp3]",
        r#"<img src="p.jpeg">"#,
        "x",
        "[1]",
        "<ul><li>JPDBv2㋕: 2336</li></ul>",
        "2336",
        r#"<a href="https://www.youtube.com/watch?v=1">link</a>"#,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let model = parse_note(VocabNotetype::Lapis, &names, &values);
    assert!(model.unparsed.is_empty(), "{:?}", model.unparsed);
    let json =
        serde_json::to_string_pretty(&model).unwrap_or_else(|e| panic!("serialize: {e}")) + "\n";
    if std::env::var_os("UPDATE_VOCAB_FIXTURE").is_some() {
        std::fs::write(fixture(), &json).unwrap_or_else(|e| panic!("write fixture: {e}"));
    }
    let expected = std::fs::read_to_string(fixture())
        .unwrap_or_else(|e| panic!("read {}: {e}", fixture().display()));
    assert_eq!(
        json, expected,
        "vocab model JSON changed; regenerate the fixture and update MataUI's VocabNote"
    );
}
