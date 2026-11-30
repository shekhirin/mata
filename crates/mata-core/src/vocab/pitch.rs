//! Pitch accent as notetypes store it, turned into contours over morae.

use super::dom::{self, Element, Node};
use super::model::PitchAccent;

/// Small kana and marks that extend the previous mora instead of starting one.
fn extends_mora(ch: char) -> bool {
    matches!(
        ch,
        'ゃ' | 'ゅ'
            | 'ょ'
            | 'ぁ'
            | 'ぃ'
            | 'ぅ'
            | 'ぇ'
            | 'ぉ'
            | 'ゎ'
            | 'ャ'
            | 'ュ'
            | 'ョ'
            | 'ァ'
            | 'ィ'
            | 'ゥ'
            | 'ェ'
            | 'ォ'
            | 'ヮ'
            | '°'
            | '゚'
            | '゙'
    )
}

fn starts_mora(ch: char) -> bool {
    // Any letter: pitch fields hold kana, but decks also contain lookalike kanji typed
    // for kana (厶 for ム, 二 for ニ), which still stand for one mora each. Punctuation,
    // asterisks and spaces are not morae.
    (ch.is_alphabetic() || ch == 'ー') && !extends_mora(ch)
}

/// Splits kana into morae; characters that are neither are dropped.
pub fn split_morae(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for ch in text.chars() {
        if starts_mora(ch) {
            out.push(ch.to_string());
        } else if extends_mora(ch)
            && let Some(last) = out.last_mut()
        {
            last.push(ch);
        }
    }
    out
}

/// The standard contour of a downstep over `reading`: heiban rises after the first mora
/// and stays high; atamadaka starts high and falls; otherwise low, high up to the
/// downstep, then low.
pub fn contour(reading: &str, downstep: u32) -> PitchAccent {
    let morae = split_morae(reading);
    let high = (1..=morae.len() as u32)
        .map(|position| match downstep {
            0 => position > 1,
            1 => position == 1,
            n => position > 1 && position <= n,
        })
        .collect();
    let drops = if downstep == 0 {
        Vec::new()
    } else {
        vec![downstep]
    };
    PitchAccent { morae, high, drops }
}

/// Yomitan's `{pitch-accent-positions}`: downstep numbers, optionally as `[n]` or a list.
pub fn parse_positions(html: &str, reading: &str) -> Vec<PitchAccent> {
    let text = dom::fragment(html).text();
    let mut out: Vec<PitchAccent> = Vec::new();
    for number in text
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
    {
        if let Ok(downstep) = number.parse::<u32>() {
            let accent = contour(reading, downstep);
            if !out.contains(&accent) {
                out.push(accent);
            }
        }
    }
    out
}

/// NHK-style pitch drawn with CSS (Kaishi 1.5k's Pitch Accent field): high morae sit in
/// spans with a top border (or a text overline), and a span with its right border drawn
/// ends where the pitch falls. Patterns are separated by `・`. Returns None when the
/// markup is not that shape.
pub fn parse_overline_html(html: &str) -> Option<Vec<PitchAccent>> {
    let mut patterns = Vec::new();
    let mut current = PitchAccent {
        morae: Vec::new(),
        high: Vec::new(),
        drops: Vec::new(),
    };
    for node in &dom::parse(html) {
        match node {
            Node::Text(text) => {
                for (i, part) in text.split('・').enumerate() {
                    if i > 0 {
                        patterns.push(finish(std::mem::replace(&mut current, empty()))?);
                    }
                    extend(&mut current, part, false);
                }
            }
            Node::Element(e) if e.tag == "br" => {
                patterns.push(finish(std::mem::replace(&mut current, empty()))?)
            }
            Node::Element(e) => {
                let high = is_high(e);
                extend(&mut current, &e.text(), high);
                if high && has_drop(e) {
                    current.drops.push(current.morae.len() as u32);
                }
            }
        }
    }
    patterns.push(finish(current)?);
    patterns.dedup();
    Some(patterns)
}

fn empty() -> PitchAccent {
    PitchAccent {
        morae: Vec::new(),
        high: Vec::new(),
        drops: Vec::new(),
    }
}

fn extend(accent: &mut PitchAccent, text: &str, high: bool) {
    for ch in text.chars() {
        if starts_mora(ch) {
            accent.morae.push(ch.to_string());
            accent.high.push(high);
        } else if extends_mora(ch)
            && let Some(last) = accent.morae.last_mut()
        {
            last.push(ch);
        }
    }
}

/// A drawn pattern needs morae; a one-mora word drawn without any overline is heiban (its
/// particle carries the high pitch), so an all-low contour is valid.
fn finish(accent: PitchAccent) -> Option<PitchAccent> {
    (!accent.morae.is_empty()).then_some(accent)
}

fn style_has(e: &Element, needle: &str) -> bool {
    e.attr("style")
        .is_some_and(|s| s.replace(' ', "").contains(needle))
}

fn any_descendant(e: &Element, pred: &dyn Fn(&Element) -> bool) -> bool {
    e.elements().any(|c| pred(c) || any_descendant(c, pred))
}

fn is_high(e: &Element) -> bool {
    // Two drawings exist: an absolutely positioned top border, or a plain text overline.
    let drawn = |c: &Element| {
        style_has(c, "border-top-style:solid") || style_has(c, "text-decoration:overline")
    };
    drawn(e) || any_descendant(e, &drawn)
}

fn has_drop(e: &Element) -> bool {
    any_descendant(e, &|c| style_has(c, "border-right-style:solid"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HIGH: &str = r#"<span style="display:inline-block;position:relative;"><span style="display:inline;">{}</span><span style="display:block;border-top-width:0.1em;border-top-style:solid;"></span></span>"#;
    const DROP: &str = r#"<span style="display:inline-block;position:relative;"><span style="display:inline;">{}</span><span style="display:block;border-top-style:solid;border-right-width:0.1em;border-right-style:solid;"></span></span>"#;

    fn high(kana: &str) -> String {
        HIGH.replace("{}", kana)
    }

    fn drop(kana: &str) -> String {
        DROP.replace("{}", kana)
    }

    fn drops(html: &str) -> Option<Vec<Vec<u32>>> {
        parse_overline_html(html).map(|p| p.into_iter().map(|a| a.drops).collect())
    }

    #[test]
    fn overline_patterns() {
        let Some(heiban) = parse_overline_html(&format!("ワ{}", high("タシ"))) else {
            panic!("expected a pattern")
        };
        assert_eq!(heiban[0].morae, vec!["ワ", "タ", "シ"]);
        assert_eq!(heiban[0].high, vec![false, true, true]);
        assert!(heiban[0].drops.is_empty());
        assert_eq!(drops(&format!("ア{}タ", drop("ナ"))), Some(vec![vec![2]]));
        assert_eq!(drops(&format!("{}ン*", drop("サ"))), Some(vec![vec![1]]));
        assert_eq!(
            drops(&format!("ヒ{}・ヒ{}", high("ト"), drop("ト"))),
            Some(vec![vec![], vec![2]])
        );
        // Small kana and the nasal mark extend a mora.
        let Some(nasal) = parse_overline_html(&format!("キ{}", drop("ョーカ°"))) else {
            panic!("expected a pattern")
        };
        assert_eq!(nasal[0].morae, vec!["キョ", "ー", "カ°"]);
        assert_eq!(nasal[0].drops, vec![3]);
        // Two accent units in one phrase.
        assert_eq!(
            drops(&format!("ア{}ガトウゴ{}ス*", drop("リ"), drop("ザイマ"))),
            Some(vec![vec![2, 9]])
        );
        // A one-mora heiban word is drawn without an overline.
        assert_eq!(drops("コ"), Some(vec![vec![]]));
        // Plain overline styling, and lookalike kanji typed for kana.
        assert_eq!(
            drops(r#"ベ<span style="text-decoration:overline;">ンキョー</span>"#),
            Some(vec![vec![]])
        );
        assert_eq!(
            drops(&format!("厶{}イ", drop("ズカシ"))),
            Some(vec![vec![4]])
        );
        assert_eq!(parse_overline_html(""), None);
    }

    #[test]
    fn positions_become_contours() {
        let accents = parse_positions("<ol><li>[0]</li><li>[2]</li></ol>", "どくしょ");
        assert_eq!(
            accents
                .iter()
                .map(PitchAccent::downstep)
                .collect::<Vec<_>>(),
            vec![0, 2]
        );
        assert_eq!(accents[0].morae, vec!["ど", "く", "しょ"]);
        assert_eq!(accents[0].high, vec![false, true, true]);
        assert_eq!(accents[1].high, vec![false, true, false]);
        assert_eq!(contour("さん", 1).high, vec![true, false]);
        assert!(parse_positions("", "x").is_empty());
    }
}
