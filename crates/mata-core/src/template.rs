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

/// Renders Anki bracket-style furigana (`食[た]べる`, `十中八九[じっちゅうはっく]`).
fn render_furigana(input: &str, mode: FuriganaMode) -> String {
    let mut out = String::with_capacity(input.len());
    for (idx, token) in input.split(' ').enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        if let Some(open) = token.find('[')
            && let Some(close) = token[open + 1..].find(']')
        {
            let base = &token[..open];
            let reading = &token[open + 1..open + 1 + close];
            let suffix = &token[open + 1 + close + 1..];
            match mode {
                FuriganaMode::Ruby => {
                    out.push_str("<ruby>");
                    out.push_str(base);
                    out.push_str("<rt>");
                    out.push_str(reading);
                    out.push_str("</rt></ruby>");
                    out.push_str(suffix);
                }
                FuriganaMode::KanaOnly => {
                    out.push_str(reading);
                    out.push_str(suffix);
                }
                FuriganaMode::KanjiOnly => {
                    out.push_str(base);
                    out.push_str(suffix);
                }
            }
        } else {
            out.push_str(token);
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
