use std::collections::BTreeMap;

use crate::error::{MataError, MataResult};

/// Maximum conditional nesting depth in an Anki card template.
pub const TEMPLATE_DEPTH_MAX: usize = 16;

/// Maximum rendered HTML output size for a single card face (256 KiB).
pub const TEMPLATE_OUTPUT_BYTES_MAX: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub struct RenderContext<'a> {
    pub fields: &'a BTreeMap<String, String>,
    pub front_side: Option<&'a str>,
    pub cloze_ordinal: Option<u32>,
    pub reveal_cloze: bool,
}

#[derive(Debug, Clone)]
struct SectionFrame {
    name: String,
    active: bool,
}

/// Iterative, depth-bounded Anki template renderer.
/// Supports `{{Field}}`, `{{#Cond}}...{{/Cond}}`, `{{^Neg}}...{{/Neg}}`,
/// `{{FrontSide}}`, `{{furigana:Field}}`, `{{kana:Field}}`, `{{kanji:Field}}`,
/// and `{{cloze:Field}}`.
pub fn render_template(template: &str, ctx: &RenderContext<'_>) -> MataResult<String> {
    let mut output = String::with_capacity(template.len());
    let mut stack: Vec<SectionFrame> = Vec::with_capacity(TEMPLATE_DEPTH_MAX);
    let mut cursor = 0usize;
    let bytes = template.as_bytes();

    while cursor < bytes.len() {
        let Some(rel_open) = template[cursor..].find("{{") else {
            if all_active(&stack) {
                push_bounded(&mut output, &template[cursor..])?;
            }
            break;
        };

        let open_pos = cursor + rel_open;
        if open_pos > cursor && all_active(&stack) {
            push_bounded(&mut output, &template[cursor..open_pos])?;
        }

        let tag_start = open_pos + 2;
        let Some(rel_close) = template[tag_start..].find("}}") else {
            return Err(MataError::Template("unterminated '{{' tag".to_string()));
        };
        let close_pos = tag_start + rel_close;
        let raw_tag = template[tag_start..close_pos].trim();
        cursor = close_pos + 2;

        if let Some(name) = raw_tag.strip_prefix('#') {
            if stack.len() >= TEMPLATE_DEPTH_MAX {
                return Err(MataError::BoundExceeded {
                    name: "template_depth",
                    limit: TEMPLATE_DEPTH_MAX,
                });
            }
            let name = name.trim();
            let non_empty = field_non_empty(ctx.fields, name);
            stack.push(SectionFrame {
                name: name.to_string(),
                active: non_empty,
            });
        } else if let Some(name) = raw_tag.strip_prefix('^') {
            if stack.len() >= TEMPLATE_DEPTH_MAX {
                return Err(MataError::BoundExceeded {
                    name: "template_depth",
                    limit: TEMPLATE_DEPTH_MAX,
                });
            }
            let name = name.trim();
            let non_empty = field_non_empty(ctx.fields, name);
            stack.push(SectionFrame {
                name: name.to_string(),
                active: !non_empty,
            });
        } else if let Some(name) = raw_tag.strip_prefix('/') {
            let name = name.trim();
            let Some(frame) = stack.pop() else {
                return Err(MataError::Template(format!(
                    "unexpected closing tag '{{{{/{name}}}}}'"
                )));
            };
            if frame.name != name {
                return Err(MataError::Template(format!(
                    "mismatched closing tag: expected '{}', found '{name}'",
                    frame.name
                )));
            }
        } else if all_active(&stack) {
            let expanded = expand_tag(raw_tag, ctx)?;
            push_bounded(&mut output, &expanded)?;
        }
    }

    if let Some(unclosed) = stack.pop() {
        return Err(MataError::Template(format!(
            "unclosed conditional section '{}'",
            unclosed.name
        )));
    }

    Ok(output)
}

fn all_active(stack: &[SectionFrame]) -> bool {
    stack.iter().all(|frame| frame.active)
}

fn field_non_empty(fields: &BTreeMap<String, String>, name: &str) -> bool {
    fields
        .get(name)
        .is_some_and(|value| !value.trim().is_empty())
}

fn push_bounded(output: &mut String, chunk: &str) -> MataResult<()> {
    let next_len = output.len().saturating_add(chunk.len());
    if next_len > TEMPLATE_OUTPUT_BYTES_MAX {
        return Err(MataError::BoundExceeded {
            name: "template_output_bytes",
            limit: TEMPLATE_OUTPUT_BYTES_MAX,
        });
    }
    output.push_str(chunk);
    Ok(())
}

fn expand_tag(tag: &str, ctx: &RenderContext<'_>) -> MataResult<String> {
    if tag == "FrontSide" {
        return Ok(ctx.front_side.unwrap_or("").to_string());
    }

    if let Some((filter, field_name)) = tag.split_once(':') {
        let value = ctx
            .fields
            .get(field_name.trim())
            .map(String::as_str)
            .unwrap_or("");
        return match filter.trim() {
            "furigana" => Ok(render_furigana(value, FuriganaMode::Ruby)),
            "kana" => Ok(render_furigana(value, FuriganaMode::KanaOnly)),
            "kanji" => Ok(render_furigana(value, FuriganaMode::KanjiOnly)),
            "cloze" => Ok(render_cloze(
                value,
                ctx.cloze_ordinal.unwrap_or(1),
                ctx.reveal_cloze,
            )),
            "text" => Ok(strip_html_tags(value)),
            _ => Ok(value.to_string()),
        };
    }

    Ok(ctx.fields.get(tag).cloned().unwrap_or_default())
}

#[derive(Debug, Clone, Copy)]
enum FuriganaMode {
    Ruby,
    KanaOnly,
    KanjiOnly,
}

/// Renders Anki bracket-style furigana (`食[た]べる`, `読[どく]書[しょ]`, `十中八九[じっちゅうはっく]`).
fn render_furigana(input: &str, mode: FuriganaMode) -> String {
    let mut out = String::with_capacity(input.len());
    for (idx, token) in input.split(' ').enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        let mut cursor = 0usize;
        while cursor < token.len() {
            let rest = &token[cursor..];
            let Some(open) = rest.find('[') else {
                out.push_str(rest);
                break;
            };
            let after_open = open + 1;
            let Some(close) = rest[after_open..].find(']') else {
                out.push_str(rest);
                break;
            };
            let base = &rest[..open];
            let reading = &rest[after_open..after_open + close];
            let pair_end = after_open + close + 1;
            if base.is_empty() || reading.is_empty() {
                out.push_str(&rest[..pair_end]);
            } else {
                match mode {
                    FuriganaMode::Ruby => {
                        out.push_str("<ruby>");
                        out.push_str(base);
                        out.push_str("<rt>");
                        out.push_str(reading);
                        out.push_str("</rt></ruby>");
                    }
                    FuriganaMode::KanaOnly => {
                        out.push_str(reading);
                    }
                    FuriganaMode::KanjiOnly => {
                        out.push_str(base);
                    }
                }
            }
            cursor += pair_end;
        }
    }
    out
}

/// Renders Anki cloze deletions (`{{c1::answer::hint}}`).
fn render_cloze(input: &str, target_ord: u32, reveal: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;

    while cursor < input.len() {
        let Some(rel_open) = input[cursor..].find("{{c") else {
            out.push_str(&input[cursor..]);
            break;
        };
        let open_pos = cursor + rel_open;
        out.push_str(&input[cursor..open_pos]);

        let body_start = open_pos + 3;
        let Some(rel_close) = input[body_start..].find("}}") else {
            out.push_str(&input[open_pos..]);
            break;
        };
        let close_pos = body_start + rel_close;
        let body = &input[body_start..close_pos];

        if let Some((ord_str, rest)) = body.split_once("::")
            && let Ok(ord) = ord_str.parse::<u32>()
        {
            let (answer, hint) = match rest.split_once("::") {
                Some((a, h)) => (a, Some(h)),
                None => (rest, None),
            };
            if ord == target_ord {
                if reveal {
                    out.push_str("<span class=\"cloze\">");
                    out.push_str(answer);
                    out.push_str("</span>");
                } else {
                    out.push_str("<span class=\"cloze\">[");
                    out.push_str(hint.unwrap_or("..."));
                    out.push_str("]</span>");
                }
            } else {
                out.push_str(answer);
            }
        } else {
            out.push_str(&input[open_pos..close_pos + 2]);
        }

        cursor = close_pos + 2;
    }

    out
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_field(template: &str, value: &str) -> MataResult<String> {
        let mut fields = BTreeMap::new();
        fields.insert("Field".to_string(), value.to_string());
        let ctx = RenderContext {
            fields: &fields,
            front_side: None,
            cloze_ordinal: None,
            reveal_cloze: false,
        };
        render_template(template, &ctx)
    }

    #[test]
    fn furigana_multiple_bracket_pairs_in_single_token() -> MataResult<()> {
        let tpl = "{{furigana:Field}}|{{kana:Field}}|{{kanji:Field}}";

        assert_eq!(
            render_field(tpl, "読[どく]書[しょ]")?,
            "<ruby>読<rt>どく</rt></ruby><ruby>書<rt>しょ</rt></ruby>|どくしょ|読書"
        );
        assert_eq!(
            render_field(tpl, "見[み]上[あ]げる")?,
            "<ruby>見<rt>み</rt></ruby><ruby>上<rt>あ</rt></ruby>げる|みあげる|見上げる"
        );
        assert_eq!(
            render_field(tpl, "日本[にほん]語[ご] の 勉強[べんきょう]")?,
            "<ruby>日本<rt>にほん</rt></ruby><ruby>語<rt>ご</rt></ruby> の <ruby>勉強<rt>べんきょう</rt></ruby>|にほんご の べんきょう|日本語 の 勉強"
        );
        Ok(())
    }

    #[test]
    fn furigana_single_pair_and_space_separated_tokens() -> MataResult<()> {
        let tpl = "{{furigana:Field}}|{{kana:Field}}|{{kanji:Field}}";

        assert_eq!(
            render_field(tpl, "食[た]べる")?,
            "<ruby>食<rt>た</rt></ruby>べる|たべる|食べる"
        );
        assert_eq!(
            render_field(tpl, "日本[にほん] 語[ご]")?,
            "<ruby>日本<rt>にほん</rt></ruby> <ruby>語<rt>ご</rt></ruby>|にほん ご|日本 語"
        );
        assert_eq!(render_field(tpl, "")?, "||");
        Ok(())
    }

    #[test]
    fn furigana_edge_cases_and_utf8_safety() -> MataResult<()> {
        let tpl = "{{furigana:Field}}|{{kana:Field}}|{{kanji:Field}}";

        assert_eq!(render_field(tpl, "読[どく")?, "読[どく|読[どく|読[どく");
        assert_eq!(
            render_field(tpl, "読[どく]書[しょ")?,
            "<ruby>読<rt>どく</rt></ruby>書[しょ|どく書[しょ|読書[しょ"
        );
        assert_eq!(render_field(tpl, "漢[]")?, "漢[]|漢[]|漢[]");
        assert_eq!(
            render_field(tpl, "漢[]字[じ]")?,
            "漢[]<ruby>字<rt>じ</rt></ruby>|漢[]じ|漢[]字"
        );
        assert_eq!(render_field(tpl, "[foo]")?, "[foo]|[foo]|[foo]");
        assert_eq!(
            render_field(tpl, "[foo]読[どく]")?,
            "[foo]<ruby>読<rt>どく</rt></ruby>|[foo]どく|[foo]読"
        );
        assert_eq!(render_field(tpl, "[]")?, "[]|[]|[]");
        assert_eq!(
            render_field(tpl, "𠮷[よし]野[の]")?,
            "<ruby>𠮷<rt>よし</rt></ruby><ruby>野<rt>の</rt></ruby>|よしの|𠮷野"
        );
        assert_eq!(
            render_field(tpl, "𠮟[しか]る")?,
            "<ruby>𠮟<rt>しか</rt></ruby>る|しかる|𠮟る"
        );
        Ok(())
    }
}
