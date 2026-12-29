//! Conservative root-link edits selected from Markdown parser offsets.
//!
//! Only simple inline links with an exact, existing vault target are edited.
//! Ambiguous HTML, escaped destinations, references and nested links stay as
//! written. The original document is never reserialized.

use pulldown_cmark::{Event, LinkType, Parser, Tag, TagEnd};

use super::{rewrite_root_link, VaultIndex};

/// Scan one raw HTML fragment tag by tag, updating the open-tag stack.
///
/// Text between tags is ignored. A `>` inside single- or double-quoted
/// attribute values does not close a tag. Closed comments are neutral. Any
/// incomplete tag, unrecognized syntax or mismatched closing tag marks the
/// fragment as uncertain. The stack is left untouched at fragment end: an
/// HTML block may stop mid-tag while the element stays open in Markdown.
fn process_html_fragment(raw: &str, html_stack: &mut Vec<String>, html_uncertain: &mut bool) {
    let bytes = raw.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        if bytes[pos] != b'<' {
            pos += 1;
            continue;
        }
        if raw[pos..].starts_with("<!--") {
            match raw[pos + 4..].find("-->") {
                Some(end) => pos += 4 + end + 3,
                None => {
                    *html_uncertain = true;
                    return;
                }
            }
            continue;
        }
        let mut cursor = pos + 1;
        let mut in_single = false;
        let mut in_double = false;
        let mut tag_end = None;
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            if in_single {
                if byte == b'\'' {
                    in_single = false;
                }
            } else if in_double {
                if byte == b'"' {
                    in_double = false;
                }
            } else if byte == b'\'' {
                in_single = true;
            } else if byte == b'"' {
                in_double = true;
            } else if byte == b'>' {
                tag_end = Some(cursor);
                break;
            }
            cursor += 1;
        }
        let Some(end) = tag_end else {
            *html_uncertain = true;
            return;
        };
        let inner = &raw[pos + 1..end];
        let (closing, inner) = match inner.strip_prefix('/') {
            Some(rest) => (true, rest),
            None => (false, inner),
        };
        let name_len = inner
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
            .count();
        if name_len == 0 {
            *html_uncertain = true;
            return;
        }
        let name = inner[..name_len].to_ascii_lowercase();
        if closing {
            if html_stack.last() == Some(&name) {
                html_stack.pop();
            } else {
                *html_uncertain = true;
                return;
            }
        // A trailing '/' never closes a non-void tag in HTML.
        } else if !matches!(
            name.as_str(),
            "area"
                | "base"
                | "br"
                | "col"
                | "embed"
                | "hr"
                | "img"
                | "input"
                | "link"
                | "meta"
                | "param"
                | "source"
                | "track"
                | "wbr"
        ) {
            html_stack.push(name);
        }
        pos = end + 1;
    }
}

pub(super) fn rewrite_root_links(from_page: &str, body: &str, index: &VaultIndex) -> String {
    let mut edits = Vec::new();
    let mut image_depth = 0usize;
    let mut html_stack: Vec<String> = Vec::new();
    let mut html_uncertain = false;

    // Precompute each line's byte bounds and '[' count once, so the guard
    // below costs O(log lines) per candidate instead of rescanning what can
    // be a very long line. The final line is recorded with or without a
    // trailing newline.
    let mut line_starts: Vec<usize> = Vec::new();
    let mut line_ends: Vec<usize> = Vec::new();
    let mut line_open_brackets: Vec<usize> = Vec::new();
    {
        let bytes = body.as_bytes();
        let mut start = 0usize;
        for (i, byte) in bytes.iter().enumerate() {
            if *byte == b'\n' {
                line_starts.push(start);
                line_ends.push(i);
                line_open_brackets.push(bytes[start..i].iter().filter(|b| **b == b'[').count());
                start = i + 1;
            }
        }
        line_starts.push(start);
        line_ends.push(bytes.len());
        line_open_brackets.push(bytes[start..].iter().filter(|b| **b == b'[').count());
    }

    for (event, range) in Parser::new(body).into_offset_iter() {
        match event {
            Event::Start(Tag::Image { .. }) => image_depth += 1,
            Event::End(TagEnd::Image) => image_depth = image_depth.saturating_sub(1),
            // Inline tags and HTML blocks can both surround Markdown events.
            // Scan every fragment tag by tag; uncertain syntax makes the rest
            // unsafe. The stack survives fragment boundaries until the real
            // closing tag appears.
            Event::InlineHtml(raw) | Event::Html(raw) => {
                process_html_fragment(&raw, &mut html_stack, &mut html_uncertain);
            }
            Event::Start(Tag::Link {
                link_type: LinkType::Inline,
                dest_url,
                ..
            }) if image_depth == 0 && html_stack.is_empty() && !html_uncertain => {
                let Some(fragment) = body.get(range.clone()) else {
                    continue;
                };
                if fragment.contains('\n') || fragment.contains('\r') {
                    continue;
                }
                // Binary-search the line holding range.start over the
                // precomputed starts; range.end must stay inside that same
                // line and both offsets must be valid UTF-8 boundaries.
                // The line must hold exactly one '[', as before.
                if !body.is_char_boundary(range.start) || !body.is_char_boundary(range.end) {
                    continue;
                }
                let line_idx = line_starts.partition_point(|&s| s <= range.start) - 1;
                if range.end > line_ends[line_idx] || line_open_brackets[line_idx] != 1 {
                    continue;
                }
                let Some((_, tail)) = fragment.split_once("](") else {
                    continue;
                };
                let raw_dest = tail
                    .split(|c: char| c == ')' || c.is_whitespace())
                    .next()
                    .unwrap_or("");
                if raw_dest != dest_url.as_ref() {
                    continue;
                }
                let Some((replacement, consumed)) =
                    rewrite_root_link(fragment, None, from_page, index)
                else {
                    continue;
                };
                if consumed == fragment.len() {
                    edits.push((range.start, range.end, replacement));
                }
            }
            _ => {}
        }
    }

    edits.sort_unstable_by_key(|edit| edit.0);
    if edits.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return body.to_owned();
    }
    let mut out = body.to_owned();
    for (start, end, replacement) in edits.into_iter().rev() {
        out.replace_range(start..end, &replacement);
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn html_non_void_self_closing_preserved() {
        let index = super::super::VaultIndex::build(vec!["dir/page.md".into(), "log.md".into()]);
        let input = "texte <span/>[x](/log.md)";
        assert_eq!(
            super::rewrite_root_links("dir/page.md", input, &index),
            input
        );
    }
}
