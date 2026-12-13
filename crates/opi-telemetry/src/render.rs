//! Plain-text rendering of settled span records.

use crate::clock::round_ms;
use crate::store::StoredSpan;
use crate::{AttributeValue, Attributes, SpanStatus};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write;

/// Render a chronological forest. Spans with absent parents are roots, and
/// each link is printed on the span where it was recorded.
pub fn render_trace(spans: &[StoredSpan]) -> String {
    let mut by_id = HashMap::new();
    let mut ordered = Vec::new();
    for span in spans {
        let index = *by_id.entry(span.id.as_str()).or_insert(ordered.len());
        if index == ordered.len() {
            ordered.push(span);
        } else {
            ordered[index] = span;
        }
    }
    ordered.sort_by(|a, b| {
        if a.started_ms == b.started_ms {
            Ordering::Equal
        } else {
            a.started_ms.total_cmp(&b.started_ms)
        }
    });
    let mut roots = Vec::new();
    let mut children: HashMap<&str, Vec<&StoredSpan>> = HashMap::new();
    for span in ordered {
        match span.parent_id.as_deref() {
            Some(id) if by_id.contains_key(id) => children.entry(id).or_default().push(span),
            _ => roots.push(span),
        }
    }

    let mut text = String::new();
    let mut pending: Vec<_> = roots.into_iter().rev().map(|span| (span, 0)).collect();
    while let Some((span, depth)) = pending.pop() {
        if !text.is_empty() {
            text.push('\n');
        }
        let indent = "  ".repeat(depth);
        text.push_str(&indent);
        escape(&mut text, &span.name);
        attributes(&mut text, &span.attributes);
        write!(
            text,
            " ({}ms)",
            ryu_js::Buffer::new().format(round_ms(span.ended_ms - span.started_ms))
        )
        .unwrap();
        if let SpanStatus::Error { error } = &span.status {
            text.push_str(" error");
            if let Some(error) = error {
                text.push(' ');
                escape(&mut text, &error.name);
                text.push_str(": ");
                escape(&mut text, &error.message);
            }
        }
        for event in &span.events {
            write!(text, "\n{indent}  · ").unwrap();
            escape(&mut text, &event.name);
            attributes(&mut text, &event.attributes);
            write!(
                text,
                " (+{}ms)",
                ryu_js::Buffer::new().format(round_ms(event.time_ms))
            )
            .unwrap();
        }
        for link in &span.links {
            write!(text, "\n{indent}  → link trace ").unwrap();
            escape(&mut text, &link.trace_id);
            text.push_str(" span ");
            escape(&mut text, &link.span_id);
            attributes(&mut text, &link.attributes);
        }
        if let Some(descendants) = children.get(span.id.as_str()) {
            pending.extend(descendants.iter().rev().map(|child| (*child, depth + 1)));
        }
    }
    text
}

fn escape(text: &mut String, value: &str) {
    for ch in value.chars() {
        if matches!(ch, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}') {
            write!(text, "\\u{:04x}", u32::from(ch)).unwrap();
        } else {
            text.push(ch);
        }
    }
}

fn attributes(text: &mut String, values: &Attributes) {
    for (key, value) in values {
        text.push(' ');
        escape(text, key);
        text.push('=');
        match value {
            AttributeValue::Number(value) => write_json_number(text, *value),
            AttributeValue::Numbers(values) => {
                text.push('[');
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        text.push(',');
                    }
                    write_json_number(text, *value);
                }
                text.push(']');
            }
            value => text.push_str(&serde_json::to_string(value).expect("attribute serializes")),
        }
    }
}

fn write_json_number(text: &mut String, value: f64) {
    if value.is_finite() {
        text.push_str(ryu_js::Buffer::new().format_finite(value));
    } else {
        text.push_str("null");
    }
}
